//! Waiting for a job's turn on the cards.

use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use super::{
    exec, join_cards, name_cards,
    signals::{Signals, Wakeup},
};
use crate::{
    commands::{Exit, TEMPORARY_FAILURE, USAGE_ERROR, notice},
    data::{AllUsage, LinkProfile, Topology},
    options::cli::Request,
    queue::{Job, Links, Queue, Waiting, blocker, claim, decide},
    writer::duration,
};

/// The first pause between two looks at the cards. Each later one is twice as
/// long, up to `--poll`, and a change in the queue starts over: the driver
/// frees the memory of a job only some time after it ends.
const FIRST_PAUSE: Duration = Duration::from_secs(1);

/// Outcome of one look at the cards.
enum Look {
    /// The cards are reserved for the job.
    Start,
    /// The job will never start.
    GiveUp(Exit),
    /// The job cannot start now. Without a reason, the user knows already.
    Wait(Option<String>),
}

/// Finds cards for one request.
pub struct Turn<'a> {
    request: &'a Request,
    signals: &'a Signals,
    /// Give up instead of waiting.
    no_wait: bool,
    started: Instant,
    /// The timeout is a wall-clock budget, so it bounds every `nvidia-smi`
    /// call too.
    deadline: Option<Instant>,
    /// Known once this request, or one ahead of it, depends on them.
    links: Option<Links>,
    /// Whether the request was checked against the present cards.
    checked: bool,
    /// A job ahead that leaves nothing for this one while it waits.
    blocker: Option<u32>,
    /// The last reported reason for waiting.
    reason: Option<String>,
}

impl<'a> Turn<'a> {
    pub fn new(request: &'a Request, signals: &'a Signals, no_wait: bool) -> Self {
        let started = Instant::now();
        let timeout = Duration::from_secs(request.wait.timeout);
        Self {
            request,
            signals,
            no_wait,
            started,
            deadline: started
                .checked_add(timeout)
                .filter(|_| request.wait.timeout > 0),
            links: None,
            checked: false,
            blocker: None,
            reason: None,
        }
    }

    /// Reserves cards for `job` when it is its turn. Returns an exit when the
    /// job gives up before that.
    pub fn wait(&mut self, job: &mut Job) -> Result<Option<Exit>> {
        if let Some(exit) = self.query_links()? {
            return Ok(Some(exit));
        }
        let mut queued = false;
        let mut pause = FIRST_PAUSE;
        loop {
            let reason = match self.look(job)? {
                Look::Start => break,
                Look::GiveUp(exit) => return Ok(Some(exit)),
                Look::Wait(reason) => reason,
            };
            if self.no_wait {
                return Ok(Some(reason.map_or_else(
                    || Exit::code(TEMPORARY_FAILURE),
                    |reason| {
                        Exit::because(
                            TEMPORARY_FAILURE,
                            format!(
                                "no matching GPUs available after one attempt: {reason}; \
                                 --no-wait is set"
                            ),
                        )
                    },
                )));
            }
            if let Some(reason) = reason {
                if !self.is_news(&reason) {
                    log::debug!("still waiting: {reason}");
                } else if queued {
                    log::info!("still waiting: {reason}");
                } else {
                    notice!("job {} is queued: {reason}", job.id());
                    queued = true;
                }
            }
            let sleep = self.next_sleep(pause);
            log::debug!(
                "next look in {:.1}s{}",
                sleep.as_secs_f64(),
                self.remaining_note()
            );
            match self.signals.sleep(sleep) {
                Wakeup::Stop(signal) => return Ok(Some(exec::signal_exit(signal))),
                Wakeup::Queue => pause = FIRST_PAUSE,
                Wakeup::Elapsed => pause = pause.saturating_mul(2),
            }
            if let Some(exit) = self.interrupted() {
                return Ok(Some(exit));
            }
        }
        let cards = name_cards(job.gpus());
        if queued {
            let waited = duration::render(self.started.elapsed());
            notice!("job {} starts on {cards} after {waited}", job.id());
        } else {
            log::info!("starting on {cards}");
        }
        Ok(None)
    }

    /// Prints what would happen to a new job right now.
    pub fn preview(&mut self, queue: &Queue) -> Result<Exit> {
        if let Some(exit) = self.query_links()? {
            return Ok(exit);
        }
        let probed = AllUsage::query_with_deadline(self.request.filter.probe_count, self.deadline);
        if let Some(exit) = self.interrupted() {
            return Ok(exit);
        }
        let usage = probed?;
        if let Some(Look::GiveUp(exit)) = self.check(&usage)? {
            return Ok(exit);
        }
        let jobs = queue.jobs()?;
        self.query_links_for(&jobs.waiting);
        let links = self.links.get_or_insert_default();
        let mut claims = jobs.reserved;
        for job in &jobs.waiting {
            claim(&mut claims, job.id, &job.request, &usage, links);
        }
        let exit = match decide(self.request, &usage, links, &claims) {
            Ok(cards) => {
                println!("would run on GPUs {}", join_cards(&cards));
                Exit::OK
            }
            Err(shortage) => {
                log::info!("{}", with_advice(shortage));
                println!("no GPUs match the current constraints");
                Exit::code(TEMPORARY_FAILURE)
            }
        };
        if !log::log_enabled!(log::Level::Info) {
            eprintln!("(add -v for more details)");
        }
        Ok(exit)
    }

    /// Looks at the queue and the cards once, and reserves cards if possible.
    fn look(&mut self, job: &mut Job) -> Result<Look> {
        let queue = job.queue().clone();
        if self.checked {
            self.blocker = match self.blocker.filter(|&id| queue.is_waiting(id)) {
                Some(id) => Some(id),
                None => blocker(queue.jobs()?.ahead_of(job.id()), self.request),
            };
            if let Some(id) = self.blocker {
                return Ok(Look::Wait(Some(format!("behind job {id}"))));
            }
        }
        let probed = AllUsage::query_with_deadline(self.request.filter.probe_count, self.deadline);
        // A signal beats both the timeout and the probe result: a caller that
        // cancelled must not see a retryable code or a decision.
        if let Some(exit) = self.interrupted() {
            return Ok(Look::GiveUp(exit));
        }
        let usage = match probed {
            Ok(usage) => usage,
            Err(error) if self.no_wait => {
                return Ok(Look::GiveUp(Exit::because(
                    TEMPORARY_FAILURE,
                    format!(
                        "probe failed: {error:#}; --no-wait is set, so no GPU decision was made"
                    ),
                )));
            }
            Err(error) => {
                log::warn!("probe failed: {error:#}; retrying");
                return Ok(Look::Wait(None));
            }
        };
        if let Some(look) = self.check(&usage)? {
            return Ok(look);
        }
        self.query_links_for(queue.jobs()?.ahead_of(job.id()));
        let links = self.links.get_or_insert_default();

        // The probe only sees jobs that already use their cards. A job that is
        // still loading shows up in the queue alone, so look there and reserve
        // before any other gq process can.
        let locked = queue.lock()?;
        let jobs = queue.jobs()?;
        let mut claims = jobs.reserved.clone();
        for ahead in jobs.ahead_of(job.id()) {
            claim(&mut claims, ahead.id, &ahead.request, &usage, links);
        }
        match decide(self.request, &usage, links, &claims) {
            Ok(cards) => {
                if let Some(signal) = self.signals.take() {
                    return Ok(Look::GiveUp(exec::signal_exit(signal)));
                }
                locked.start(job, cards)?;
                Ok(Look::Start)
            }
            Err(shortage) => Ok(Look::Wait(Some(with_advice(shortage)))),
        }
    }

    /// Checks the request against the present cards. Returns `None` when they
    /// can satisfy it.
    fn check(&mut self, usage: &AllUsage) -> Result<Option<Look>> {
        let filter = &self.request.filter;
        let present = usage.iter().map(|(index, _)| index).collect::<Vec<_>>();
        if present.is_empty() {
            bail!("nvidia-smi reported no cards");
        }
        let candidates = filter.candidates(usage);
        let indices = candidates
            .iter()
            .map(|(index, _)| *index)
            .collect::<Vec<_>>();
        let first = !self.checked;
        self.checked = true;
        if first {
            filter.warn_absent(&present);
            filter.log_candidates(&present, &indices);
            filter.log_idle_rule();
        }
        if self.request.select.needs_topology()
            && let Some(topology) = self
                .links
                .as_ref()
                .and_then(|links| links.topology.as_ref())
        {
            let dimensions = topology.dimensions();
            if let Some(index) = indices.iter().find(|&&index| index >= dimensions) {
                bail!(
                    "GPU index {index} is outside the {dimensions}x{dimensions} topology matrix; \
                     `nvidia-smi topo -m` disagrees with `nvidia-smi --query-gpu`"
                );
            }
        }
        if let Some(problem) = self.shortfall(indices.len(), &present) {
            if first {
                return Ok(Some(Look::GiveUp(Exit::because(USAGE_ERROR, problem))));
            }
            // The set of cards can change, so a card may come back.
            if self.is_news(&problem) {
                log::warn!("{problem}; waiting");
            }
            return Ok(Some(Look::Wait(None)));
        }
        for (index, stats) in &candidates {
            filter.log_idle(*index, *stats);
        }
        Ok(None)
    }

    /// Describes why the present cards can never satisfy the request.
    fn shortfall(&self, candidates: usize, present: &[usize]) -> Option<String> {
        let count = self.request.select.count();
        if candidates == 0 {
            return Some(format!(
                "no GPUs match the filter; present: {present:?}; check --include/--exclude"
            ));
        }
        if candidates >= count {
            return None;
        }
        let hint = if self.request.filter.has_index_filter() {
            "lower -k or widen --include/--exclude"
        } else {
            "lower -k"
        };
        Some(format!(
            "requested {count} GPUs but only {candidates} candidates are available; {hint} \
             (present: {present:?})"
        ))
    }

    /// Reads the links between the cards if this request depends on them.
    fn query_links(&mut self) -> Result<Option<Exit>> {
        if !self.request.select.needs_topology() {
            return Ok(None);
        }
        let profile = LinkProfile::load()?;
        let topology = Topology::query_with_deadline(self.deadline);
        if let Some(exit) = self.interrupted() {
            return Ok(Some(exit));
        }
        let topology = topology
            .map_err(|error| error.context("cannot read GPU topology from `nvidia-smi topo -m`"))?;
        self.links = Some(Links {
            topology: Some(topology),
            profile,
        });
        Ok(None)
    }

    /// Reads the links between the cards if one of `jobs` depends on them, to
    /// know which cards it can use.
    fn query_links_for(&mut self, jobs: &[Waiting]) {
        if self.links.is_some() || !jobs.iter().any(|job| job.request.select.needs_topology()) {
            return;
        }
        let topology = Topology::query_with_deadline(self.deadline)
            .inspect_err(|error| log::debug!("cannot plan with the topology: {error:#}"));
        self.links = Some(Links {
            topology: topology.ok(),
            profile: LinkProfile::load().unwrap_or_default(),
        });
    }

    /// Returns the exit for a pending signal or an expired timeout.
    fn interrupted(&self) -> Option<Exit> {
        if let Some(signal) = self.signals.take() {
            return Some(exec::signal_exit(signal));
        }
        if self
            .deadline
            .is_none_or(|deadline| Instant::now() < deadline)
        {
            return None;
        }
        Some(Exit::because(
            TEMPORARY_FAILURE,
            format!(
                "timed out after {}s waiting for available GPUs",
                self.request.wait.timeout
            ),
        ))
    }

    /// Remembers `reason`; returns whether it differs from the last one.
    fn is_news(&mut self, reason: &str) -> bool {
        let news = self.reason.as_deref() != Some(reason);
        if news {
            self.reason = Some(reason.to_owned());
        }
        news
    }

    /// Caps `pause` by the poll interval and the remaining timeout.
    fn next_sleep(&self, pause: Duration) -> Duration {
        let pause = pause.min(Duration::from_secs(self.request.wait.poll));
        self.deadline.map_or(pause, |deadline| {
            pause.min(deadline.saturating_duration_since(Instant::now()))
        })
    }

    /// Describes the remaining timeout budget.
    fn remaining_note(&self) -> String {
        self.deadline.map_or_else(
            || " (no timeout)".to_owned(),
            |deadline| {
                let left = deadline.saturating_duration_since(Instant::now());
                format!(" ({:.1}s left)", left.as_secs_f64())
            },
        )
    }
}

/// Describes a shortage, and the way out of a self-made one.
fn with_advice(shortage: crate::queue::Shortage) -> String {
    if shortage.is_topology_miss() {
        format!("{shortage}; `--strategy first` accepts any group")
    } else {
        shortage.to_string()
    }
}
