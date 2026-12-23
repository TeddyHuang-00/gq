//! Waiting for a job's turn on the cards.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use anyhow::{Result, bail};

use super::{
    exec, join_cards, name_cards, name_jobs,
    signals::{Signals, Wakeup},
};
use crate::{
    commands::{Exit, TEMPORARY_FAILURE, USAGE_ERROR, notice},
    data::{AllUsage, LinkProfile, Topology, Watcher},
    options::cli::Request,
    queue::{
        Claims, Decision, Job, Jobs, Links, Queue, Shortage, State, Waiting, blocker, claim, decide,
    },
    writer::duration,
};

/// The first pause between two looks at cards that are in use. Each later one
/// is twice as long, up to `--poll`, and a change in the queue starts over: the
/// driver frees the memory of a job only some time after it ends.
const FIRST_PAUSE: Duration = Duration::from_secs(1);

/// What to do with a job that cannot start at once.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Otherwise {
    /// End with a temporary failure.
    GiveUp,
    /// Tell the user why, and wait.
    Announce,
    /// Wait. Nobody is watching.
    Wait,
}

/// Outcome of one look at the cards.
enum Look {
    /// The cards are reserved for the job.
    Start,
    /// The job will never start.
    GiveUp(Exit),
    /// These cards look free, but it takes more probes to be sure.
    Watch(Vec<usize>),
    /// The job cannot start now. Without a reason, the user knows already.
    Wait(Option<String>),
}

/// Finds cards for one request.
pub struct Turn<'a> {
    request: &'a Request,
    signals: &'a Signals,
    otherwise: Otherwise,
    started: Instant,
    /// The timeout is a wall-clock budget, so it bounds every `nvidia-smi`
    /// call too.
    deadline: Option<Instant>,
    watcher: Watcher,
    /// Known once this request, or one ahead of it, depends on them.
    links: Option<Links>,
    /// Jobs that have to succeed first, as far as they have not done so yet.
    after: Vec<u32>,
    /// Whether the request was checked against the present cards.
    checked: bool,
    /// A job ahead that leaves nothing for this one while it waits.
    blocker: Option<u32>,
    /// The last reported reason for waiting.
    reason: Option<String>,
    /// Whether the user knows that the job is queued.
    announced: bool,
}

impl<'a> Turn<'a> {
    pub fn new(request: &'a Request, signals: &'a Signals, otherwise: Otherwise) -> Self {
        let started = Instant::now();
        let timeout = Duration::from_secs(request.wait.timeout);
        Self {
            request,
            signals,
            otherwise,
            started,
            deadline: started
                .checked_add(timeout)
                .filter(|_| request.wait.timeout > 0),
            watcher: request.filter.watcher(),
            links: None,
            after: Vec::new(),
            checked: false,
            blocker: None,
            reason: None,
            announced: false,
        }
    }

    /// Reserves cards for `job` when it is its turn. Returns an exit when the
    /// job gives up before that.
    pub fn wait(&mut self, job: &mut Job) -> Result<Option<Exit>> {
        if let Some(exit) = self.query_links()? {
            return Ok(Some(exit));
        }
        self.after = job.after().to_vec();
        let mut pause = FIRST_PAUSE;
        let mut probes = 1;
        loop {
            let (reason, sleep) = match self.look(job)? {
                Look::Start => break,
                Look::GiveUp(exit) => return Ok(Some(exit)),
                Look::Watch(cards) => {
                    if self.otherwise == Otherwise::GiveUp
                        && probes >= self.request.filter.probe_count
                    {
                        let reason = format!("{} changed in the meantime", name_cards(&cards));
                        return Ok(Some(no_wait(Some(reason))));
                    }
                    pause = FIRST_PAUSE;
                    let reason = watching(self.request, &cards);
                    (Some(reason), self.watcher.until_next(&cards))
                }
                Look::Wait(reason) if self.otherwise == Otherwise::GiveUp => {
                    return Ok(Some(no_wait(reason)));
                }
                Look::Wait(reason) => {
                    self.watcher.restart();
                    let sleep = pause.min(Duration::from_secs(self.request.wait.poll));
                    pause = pause.saturating_mul(2);
                    (reason, sleep)
                }
            };
            if let Some(reason) = reason {
                self.announce(job, &reason);
            }
            job.refresh();
            let sleep = self.within_timeout(sleep);
            log::debug!(
                "next look in {:.1}s{}",
                sleep.as_secs_f64(),
                self.remaining_note()
            );
            match self.signals.sleep(sleep) {
                Wakeup::Stop(signal) => return Ok(Some(exec::signal_exit(signal))),
                Wakeup::Queue => pause = FIRST_PAUSE,
                Wakeup::Elapsed => probes = probes.saturating_add(1),
            }
            if let Some(exit) = self.interrupted() {
                return Ok(Some(exit));
            }
        }
        let cards = name_cards(job.gpus());
        if self.announced {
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
        let mut probed = self.watcher.probe(self.deadline);
        for _ in 1..self.request.filter.probe_count {
            if probed.is_err() {
                break;
            }
            let interval = Duration::from_secs(self.request.filter.probe_interval);
            if let Wakeup::Stop(signal) = self.signals.sleep(self.within_timeout(interval)) {
                return Ok(exec::signal_exit(signal));
            }
            probed = self.watcher.probe(self.deadline);
        }
        if let Some(exit) = self.interrupted() {
            return Ok(exit);
        }
        let jobs = queue.jobs(queue.outer_jobs().first().copied())?;
        let usage = jobs.limit(&probed?);
        if let Some(Look::GiveUp(exit)) = self.check(&jobs, &usage)? {
            return Ok(exit);
        }
        let ahead = jobs.ahead_of_new(self.request);
        self.query_links_for(ahead);
        let no_links = Links::default();
        let links = self.links.as_ref().unwrap_or(&no_links);
        let mut claims = jobs.reserved.clone();
        for job in ahead {
            claim(&mut claims, job.id, &job.request, &usage, links);
        }
        let reason = match decide(self.request, &usage, links, &claims) {
            Decision::Start(cards) => {
                println!("would run on GPUs {}", join_cards(&cards));
                None
            }
            Decision::Watch(cards) => Some(watching(self.request, &cards)),
            Decision::Wait(shortage) => Some(with_advice(shortage)),
        };
        let exit = reason.map_or(Exit::OK, |reason| {
            log::info!("{reason}");
            println!("no GPUs match the current constraints");
            Exit::code(TEMPORARY_FAILURE)
        });
        if !log::log_enabled!(log::Level::Info) {
            eprintln!("(add -v for more details)");
        }
        Ok(exit)
    }

    /// Looks at the queue and the cards once, and reserves cards if possible.
    fn look(&mut self, job: &mut Job) -> Result<Look> {
        let queue = job.queue().clone();
        if let Some(look) = self.look_at_dependencies(&queue)? {
            return Ok(look);
        }
        if self.checked {
            self.blocker = self.blocker.filter(|&id| queue.is_waiting(id));
            if self.blocker.is_none() {
                let jobs = queue.jobs(job.inside())?;
                self.blocker = blocker(jobs.ahead_of(job.id()), self.request);
            }
            if let Some(id) = self.blocker {
                return Ok(Look::Wait(Some(behind(id))));
            }
        }
        queue.take_probes(&self.request.filter, &mut self.watcher);
        let probed = self.watcher.probe(self.deadline);
        // A signal beats both the timeout and the probe result: a caller that
        // cancelled must not see a retryable code or a decision.
        if let Some(exit) = self.interrupted() {
            return Ok(Look::GiveUp(exit));
        }
        let usage = match probed {
            Ok(usage) => usage,
            Err(error) if self.otherwise == Otherwise::GiveUp => {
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
        let jobs = queue.jobs(job.inside())?;
        let usage = jobs.limit(&usage);
        if let Some(look) = self.check(&jobs, &usage)? {
            return Ok(look);
        }
        self.query_links_for(jobs.ahead_of(job.id()));
        let no_links = Links::default();
        let links = self.links.as_ref().unwrap_or(&no_links);

        // The probe only sees jobs that already use their cards. A job that is
        // still loading shows up in the queue alone, so look there and reserve
        // before any other gq process can.
        let locked = queue.lock()?;
        let jobs = queue.jobs(job.inside())?;
        let mut claims = jobs.reserved.clone();
        for ahead in jobs.ahead_of(job.id()) {
            claim(&mut claims, ahead.id, &ahead.request, &usage, links);
        }
        match decide(self.request, &usage, links, &claims) {
            Decision::Start(cards) => {
                if let Some(signal) = self.signals.take() {
                    return Ok(Look::GiveUp(exec::signal_exit(signal)));
                }
                if self.request.select.share.is_none() {
                    // Once the job is over, these cards are not the same.
                    self.watcher.forget(&cards);
                }
                locked.leave_probes(&self.request.filter, &self.watcher);
                locked.start(job, cards)?;
                Ok(Look::Start)
            }
            Decision::Watch(cards) => {
                locked.leave_probes(&self.request.filter, &self.watcher);
                Ok(Look::Watch(cards))
            }
            Decision::Wait(shortage) => Ok(Look::Wait(Some(with_advice(shortage)))),
        }
    }

    /// Checks the jobs that have to succeed first. Returns `None` when all of
    /// them have.
    fn look_at_dependencies(&mut self, queue: &Queue) -> Result<Option<Look>> {
        let mut left = Vec::new();
        for &id in &self.after {
            let state = queue.get(id)?.map(|entry| entry.state);
            match state {
                Some(State::Done) => {}
                Some(State::Waiting | State::Running) => left.push(id),
                _ => {
                    let problem = format!("job {id} had to succeed first, but it did not");
                    return Ok(Some(Look::GiveUp(Exit::because(1, problem))));
                }
            }
        }
        self.after = left;
        if self.after.is_empty() {
            return Ok(None);
        }
        Ok(Some(Look::Wait(Some(after(&self.after)))))
    }

    /// Checks the request against the cards that `jobs` can use. Returns `None`
    /// when they can satisfy it.
    fn check(&mut self, jobs: &Jobs, usage: &AllUsage) -> Result<Option<Look>> {
        let filter = &self.request.filter;
        let present = usage.iter().map(|(index, _)| index).collect::<Vec<_>>();
        if present.is_empty() {
            bail!("nvidia-smi reported no cards");
        }
        let candidates = self.request.candidates(usage);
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
        if let Some(problem) = self.request.shortfall(usage) {
            let outer = jobs.inside.as_ref().map(|outer| {
                format!(
                    "; a run inside job {} can only use the GPUs of that job",
                    outer.id
                )
            });
            let problem = problem + &outer.unwrap_or_default();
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

    /// Reads the links between the cards if one of `jobs` depends on them.
    fn query_links_for(&mut self, jobs: &[Waiting]) {
        if self.links.is_none() {
            self.links = links_for(jobs, self.deadline);
        }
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

    /// Tells the user once that the job has to wait, and logs new reasons.
    fn announce(&mut self, job: &Job, reason: &str) {
        if !self.is_news(reason) {
            log::debug!("still waiting: {reason}");
        } else if self.announced || self.otherwise != Otherwise::Announce {
            log::info!("waiting: {reason}");
        } else {
            let place = job.inside().map(|outer| format!(" inside job {outer}"));
            let place = place.unwrap_or_default();
            notice!("job {} is queued{place}: {reason}", job.id());
            self.announced = true;
        }
    }

    /// Caps `sleep` by the remaining timeout.
    fn within_timeout(&self, sleep: Duration) -> Duration {
        self.deadline.map_or(sleep, |deadline| {
            sleep.min(deadline.saturating_duration_since(Instant::now()))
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

/// What the queue means for the cards, and for the jobs that wait.
#[derive(Default)]
pub struct Outlook {
    /// Who speaks for which card.
    pub claims: Claims,
    /// Why each waiting job waits.
    pub reasons: BTreeMap<u32, String>,
}

/// Plans for the waiting jobs the way they do it themselves.
pub fn outlook(queue: &Queue, usage: &AllUsage) -> Result<Outlook> {
    let groups = queue.groups()?;
    let waiting = groups.values().flat_map(|jobs| &jobs.waiting);
    let links = links_for(waiting, None).unwrap_or_default();
    let mut outlook = Outlook::default();
    for jobs in groups.values() {
        let usage = jobs.limit(usage);
        let mut claims = jobs.reserved.clone();
        let held = jobs
            .held
            .iter()
            .map(|(job, others)| (job.id, after(others)));
        outlook.reasons.extend(held);
        for (position, job) in jobs.waiting.iter().enumerate() {
            let plan = || {
                let reason = match decide(&job.request, &usage, &links, &claims) {
                    Decision::Start(_) => "about to start".to_owned(),
                    Decision::Watch(cards) => watching(&job.request, &cards),
                    Decision::Wait(shortage) => return with_advice(shortage),
                };
                // The job looks at the cards only now and then.
                job.wake();
                reason
            };
            let ahead = &jobs.waiting[..position];
            let reason = blocker(ahead, &job.request).map_or_else(plan, behind);
            outlook.reasons.insert(job.id, reason);
            claim(&mut claims, job.id, &job.request, &usage, &links);
        }
        if jobs.inside.is_none() {
            outlook.claims = claims;
        }
    }
    Ok(outlook)
}

/// Reads the links between the cards if one of `jobs` depends on them, to know
/// which cards it can use.
fn links_for<'a>(
    jobs: impl IntoIterator<Item = &'a Waiting>,
    deadline: Option<Instant>,
) -> Option<Links> {
    let mut jobs = jobs.into_iter();
    if !jobs.any(|job| job.request.select.needs_topology()) {
        return None;
    }
    let topology = Topology::query_with_deadline(deadline)
        .inspect_err(|error| log::debug!("cannot plan with the topology: {error:#}"));
    Some(Links {
        topology: topology.ok(),
        profile: LinkProfile::load().unwrap_or_default(),
    })
}

/// The exit of a job that must not wait, but would have to.
fn no_wait(reason: Option<String>) -> Exit {
    reason.map_or_else(
        || Exit::code(TEMPORARY_FAILURE),
        |reason| {
            Exit::because(
                TEMPORARY_FAILURE,
                format!("no matching GPUs available after one attempt: {reason}; --no-wait is set"),
            )
        },
    )
}

/// The reason to wait although `cards` look free.
fn watching(request: &Request, cards: &[usize]) -> String {
    let filter = &request.filter;
    // A single probe is not enough if a program has just started.
    let interval = Duration::from_secs(filter.probe_interval);
    let time = duration::render(filter.probe_time().max(interval));
    format!("watching {} for {time} first", name_cards(cards))
}

/// The reason to wait for the job `id`, which leaves nothing for this one.
fn behind(id: u32) -> String {
    format!("behind job {id}")
}

/// The reason to wait for `jobs`, which have to succeed first.
fn after(jobs: &[u32]) -> String {
    format!("after {}", name_jobs(jobs))
}

/// Describes a shortage, and the way out of a self-made one.
fn with_advice(shortage: Shortage) -> String {
    if shortage.is_topology_miss() {
        format!("{shortage}; `--strategy first` accepts any group")
    } else {
        shortage.to_string()
    }
}
