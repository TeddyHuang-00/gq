//! Decides which cards a job gets.
//!
//! Jobs take turns in the order of the queue. A job may start before others
//! ahead of it, but only on cards that none of them can use right now. So a job
//! that needs many cards is not starved by a stream of small ones, and a job
//! that waits for one particular card does not keep the others idle.
//!
//! A job with `--share` only claims a part of a card. While others can join, a
//! shared card may never be free again. So a job that has to wait keeps them
//! from joining the cards that it still lacks.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use crate::{
    data::{AllUsage, LinkProfile, Topology, UsageInfo},
    options::cli::Request,
    units::quantity::Vram,
};

/// What topology-aware selection knows about the links between cards.
#[derive(Default)]
pub struct Links {
    pub topology: Option<Topology>,
    pub profile: LinkProfile,
}

impl Links {
    /// The link matrix, if it covers all `candidates`.
    fn topology(&self, candidates: &[(usize, UsageInfo)]) -> Option<&Topology> {
        self.topology.as_ref().filter(|topology| {
            candidates
                .iter()
                .all(|(card, _)| *card < topology.dimensions())
        })
    }
}

/// Who a card is spoken for by.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Claim {
    /// The card is reserved for this running job.
    Running(u32),
    /// This job is ahead in the queue and can use the card.
    Waiting(u32),
}

/// A claim to a card, or to a part of its memory.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stake {
    pub claim: Claim,
    /// The memory that the claim is about, unless it is the whole card.
    share: Option<Vram>,
}

/// All claims to the cards.
#[derive(Clone, Debug, Default)]
pub struct Claims(BTreeMap<usize, Vec<Stake>>);

impl Claims {
    /// Adds a claim to `share` of `card`, or to all of it.
    pub fn add(&mut self, card: usize, claim: Claim, share: Option<Vram>) {
        self.0.entry(card).or_default().push(Stake { claim, share });
    }

    /// The claims to `card`.
    pub fn on(&self, card: usize) -> &[Stake] {
        self.0.get(&card).map_or(&[], Vec::as_slice)
    }

    /// Whether `card` belongs to jobs that all leave a part of it to others.
    pub fn is_shared(&self, card: usize) -> bool {
        let stakes = self.on(card);
        !stakes.is_empty() && stakes.iter().all(|stake| stake.share.is_some())
    }
}

/// By how many MiB shares may exceed a card: ten times 10% can be more than
/// 100%.
const ROUNDING: f64 = 0.1;

/// What there is for one job to choose from.
struct Choice<'a> {
    request: &'a Request,
    /// The cards that the job may use at some time. Memory counts as used if
    /// it is reserved, too.
    candidates: Vec<(usize, UsageInfo)>,
    /// Those with room for it, the preferred ones first. Memory that others
    /// have reserved does not count as used here.
    open: Vec<(usize, UsageInfo)>,
}

impl<'a> Choice<'a> {
    fn new(request: &'a Request, usage: &AllUsage, claims: &Claims) -> Self {
        let mut candidates = request.candidates(usage);
        // To fill up shared cards leaves others to jobs that need all of one.
        let (mut shared, mut unclaimed) = (Vec::new(), Vec::new());
        for (card, stats) in &mut candidates {
            let total = stats.memory_total_mib;
            let part = |stake: &Stake| stake.share.map_or(total, |share| share.mib(total));
            let stakes = claims.on(*card);
            let claimed = stakes.iter().map(part).sum::<f64>();
            if stakes.is_empty() {
                unclaimed.push((*card, *stats));
            } else if let Some(share) = request.select.share
                && claims.is_shared(*card)
                && claimed + share.mib(total) <= total + ROUNDING
            {
                // What running jobs have reserved is no sign of a busy card.
                let running = |stake: &&Stake| matches!(stake.claim, Claim::Running(_));
                let expected = stakes.iter().filter(running).map(part).sum::<f64>();
                let unexpected = UsageInfo {
                    memory_used_mib: (stats.memory_used_mib - expected).max(0.0),
                    ..*stats
                };
                shared.push((*card, unexpected));
            }
            stats.memory_used_mib = stats.memory_used_mib.max(claimed);
        }
        shared.append(&mut unclaimed);
        Self {
            request,
            candidates,
            open: shared,
        }
    }

    /// The cards that the job could use if it had to start now.
    fn free(&self) -> Vec<usize> {
        let free = |(_, stats): &&(usize, UsageInfo)| self.request.filter.accepts_usage(*stats);
        self.open
            .iter()
            .filter(free)
            .map(|(card, _)| *card)
            .collect()
    }

    /// The cards to start on, or those to watch until it is sure that the job
    /// can start on them.
    fn decide(&self, links: &Links) -> Option<Decision> {
        let filter = &self.request.filter;
        let probes = |stats: UsageInfo| stats.probes.min(filter.probe_count);
        let cards = self.open.iter().copied();
        let cards = cards.filter(|(_, stats)| filter.may_accept_usage(*stats));
        // Those that were watched for the longest time are sure first.
        let counts = cards.clone().map(|(_, stats)| probes(stats));
        counts
            .collect::<BTreeSet<_>>()
            .into_iter()
            .rev()
            .find_map(|count| {
                let cards = cards.clone().filter(|(_, stats)| probes(*stats) >= count);
                let cards = self.select(&cards.map(|(card, _)| card).collect::<Vec<_>>(), links)?;
                Some(if count < filter.probe_count {
                    Decision::Watch(cards)
                } else {
                    Decision::Start(cards)
                })
            })
    }

    /// The cards to start on, if there are enough of them among `free`.
    fn select(&self, free: &[usize], links: &Links) -> Option<Vec<usize>> {
        let topology = links.topology(&self.candidates);
        self.request
            .select
            .select(&self.candidates, free, topology, &links.profile)
    }

    /// Those of `cards` that could be among the cards to start on.
    fn usable(&self, cards: &[usize], links: &Links) -> Vec<usize> {
        let topology = links.topology(&self.candidates);
        self.request
            .select
            .usable(&self.candidates, cards, topology, &links.profile)
    }
}

/// What a job should do.
#[derive(Debug, Eq, PartialEq)]
pub enum Decision {
    /// Start on these cards.
    Start(Vec<usize>),
    /// Probe these cards again. It takes more probes to be sure of them.
    Watch(Vec<usize>),
    /// Wait until something has changed.
    Wait(Shortage),
}

/// Why a job cannot start now.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Shortage {
    needed: usize,
    candidates: usize,
    /// Idle candidates that nobody else claims.
    free: usize,
    /// Candidates reserved for running jobs.
    reserved: usize,
    /// Candidates kept for jobs ahead in the queue.
    held: usize,
}

impl Shortage {
    /// Whether enough cards are free, but no group of them has the best links.
    pub const fn is_topology_miss(self) -> bool {
        self.free >= self.needed
    }
}

impl fmt::Display for Shortage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_topology_miss() {
            f.write_str("no free group matches the topology target; ")?;
        }
        write!(
            f,
            "needs {} of {} GPUs, {} free",
            self.needed, self.candidates, self.free
        )?;
        let busy = self.candidates - self.free - self.reserved - self.held;
        let mut separator = " (";
        for (count, what) in [
            (self.reserved, "reserved"),
            (self.held, "kept for jobs ahead"),
            (busy, "in use"),
        ] {
            if count > 0 {
                write!(f, "{separator}{count} {what}")?;
                separator = ", ";
            }
        }
        f.write_str(if separator == ", " { ")" } else { "" })
    }
}

/// Adds the claims of the job `id`, which is waiting ahead: the cards it can
/// start on, or else those it is collecting.
pub fn claim(claims: &mut Claims, id: u32, request: &Request, usage: &AllUsage, links: &Links) {
    log::debug!("planning for job {id}, which is ahead");
    let count = request.select.count();
    let choice = Choice::new(request, usage, claims);
    if choice.candidates.len() < count {
        // It cannot start before a missing card is back.
        return;
    }
    let free = choice.free();
    let cards = choice.select(&free, links).unwrap_or_else(|| {
        let mut cards = choice.usable(&free, links);
        let shared = choice.candidates.iter().map(|(card, _)| *card);
        let shared = shared
            .filter(|card| claims.is_shared(*card) && !free.contains(card))
            .collect::<Vec<_>>();
        let missing = count.saturating_sub(cards.len());
        cards.extend(choice.usable(&shared, links).into_iter().take(missing));
        cards
    });
    for card in cards {
        claims.add(card, Claim::Waiting(id), request.select.share);
    }
}

/// Selects cards that are idle and that nobody else claims, or that have room
/// for one more job that shares them.
pub fn decide(request: &Request, usage: &AllUsage, links: &Links, claims: &Claims) -> Decision {
    let choice = Choice::new(request, usage, claims);
    let free = choice.free();
    let mut shortage = Shortage {
        needed: request.select.count(),
        candidates: choice.candidates.len(),
        free: free.len(),
        ..Shortage::default()
    };
    for (card, stats) in &choice.candidates {
        let stakes = claims.on(*card);
        for Stake { claim, share } in stakes {
            let part = share.map_or_else(String::new, |share| {
                format!("{:.0} MiB ", share.mib(stats.memory_total_mib))
            });
            match claim {
                Claim::Running(job) => log::debug!("GPU{card}: {part}reserved for job {job}"),
                Claim::Waiting(job) => {
                    log::debug!("GPU{card}: {part}kept for job {job}, which is ahead");
                }
            }
        }
        let is_waiting = |stake: &Stake| matches!(stake.claim, Claim::Waiting(_));
        if stakes.is_empty() || free.contains(card) {
        } else if stakes.iter().all(is_waiting) {
            shortage.held += 1;
        } else {
            shortage.reserved += 1;
        }
    }
    choice.decide(links).unwrap_or(Decision::Wait(shortage))
}

/// Whether `ahead` leaves nothing for `behind` for as long as it waits.
///
/// Such a job behind need not look at the cards at all. In a queue of similar
/// jobs, only the first one runs `nvidia-smi`.
pub fn blocks(ahead: &Request, behind: &Request) -> bool {
    let (first, second) = (&ahead.select, &behind.select);
    let needs_no_more_room = match (first.share, second.share) {
        (None, None) => true,
        (Some(Vram::Bytes(share)), Some(Vram::Bytes(other))) => share <= other,
        (Some(Vram::Percent(share)), Some(Vram::Percent(other))) => share.0 <= other.0,
        // That depends on the sizes of the cards.
        _ => false,
    };
    // If a card has failed since, there may be too few of them for the job
    // ahead, but still enough for one that needs less.
    let needs_no_more_cards = first.count <= second.count;
    needs_no_more_room
        && needs_no_more_cards
        // Such a job only claims cards of its best-connected groups.
        && !first.needs_topology()
        && ahead.filter == behind.filter
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::{
        data::LinkType,
        options::cli::{Cli, Commands},
    };

    /// Parses the options of `gq run`.
    fn request(options: &str) -> Request {
        let args = ["gq", "run"].into_iter().chain(options.split_whitespace());
        match Cli::try_parse_from(args).map(|cli| cli.command) {
            Ok(Some(Commands::Run(run))) => run.request,
            other => panic!("cannot parse {options:?}: {other:?}"),
        }
    }

    /// Four cards, of which the listed ones are idle.
    fn usage(idle: &[usize]) -> AllUsage {
        AllUsage::sample_for_tests(4, idle)
    }

    /// The outcome for the last of `jobs`, with the others waiting ahead.
    fn outcome(
        jobs: &[&str],
        idle: &[usize],
        running: &[usize],
        links: &Links,
    ) -> Result<Vec<usize>, Shortage> {
        let mut claims = Claims::default();
        for &card in running {
            claims.add(card, Claim::Running(100), None);
        }
        outcome_with(claims, jobs, idle, links)
    }

    fn outcome_with(
        mut claims: Claims,
        jobs: &[&str],
        idle: &[usize],
        links: &Links,
    ) -> Result<Vec<usize>, Shortage> {
        let usage = usage(idle);
        let [ahead @ .., last] = jobs else {
            panic!("no jobs");
        };
        for (id, job) in (1..).zip(ahead) {
            claim(&mut claims, id, &request(job), &usage, links);
        }
        match decide(&request(last), &usage, links, &claims) {
            Decision::Start(cards) => Ok(cards),
            Decision::Watch(cards) => panic!("{last:?} would watch {cards:?}"),
            Decision::Wait(shortage) => Err(shortage),
        }
    }

    fn plan(jobs: &[&str], idle: &[usize]) -> Option<Vec<usize>> {
        outcome(jobs, idle, &[], &Links::default()).ok()
    }

    #[test]
    fn a_reserved_card_is_taken_however_idle_it_looks() {
        let links = Links::default();
        assert_eq!(outcome(&[""], &[0, 1], &[0], &links), Ok(vec![1]));
        assert!(outcome(&["-k 2"], &[0, 1], &[0], &links).is_err());
        assert!(outcome(&["--min-vram 1M"], &[0], &[0, 1, 2, 3], &links).is_err());
    }

    #[test]
    fn jobs_behind_get_what_the_jobs_ahead_leave() {
        assert_eq!(plan(&["", ""], &[1, 2]), Some(vec![2]));
        assert_eq!(plan(&["", "", ""], &[1, 2]), None);
        assert_eq!(plan(&["-k 2", "-k 2"], &[0, 1, 2, 3]), Some(vec![2, 3]));
    }

    #[test]
    fn a_wide_job_collects_cards_instead_of_starving() {
        assert_eq!(plan(&["-k 4", ""], &[0, 1, 2]), None);
        assert_eq!(plan(&["-k 4", ""], &[0, 1, 2, 3]), None);
    }

    #[test]
    fn a_job_only_claims_cards_it_can_use() {
        // It waits for card 0, or for a card that it accepts under load.
        assert_eq!(plan(&["-i 0", ""], &[1]), Some(vec![1]));
        assert_eq!(plan(&["-k 3 -i 0-2", ""], &[2, 3]), Some(vec![3]));
        // Cards 0 and 1 are not idle enough for the job ahead.
        assert_eq!(plan(&["-k 3 -i 0-2", "--min-vram 1M"], &[2]), Some(vec![0]));
        // The job ahead cannot start whatever happens to the present cards.
        assert_eq!(plan(&["-k 5", ""], &[0]), Some(vec![0]));
    }

    #[test]
    fn a_topology_aware_job_only_claims_its_best_groups() {
        let mut rows = vec![vec![LinkType::System; 4]; 4];
        for (card, row) in rows.iter_mut().enumerate() {
            row[card] = LinkType::X;
        }
        rows[0][1] = LinkType::NVLink(4);
        rows[1][0] = LinkType::NVLink(4);
        let links = Links {
            topology: Some(Topology::from_rows(rows)),
            ..Links::default()
        };
        let pair = "-k 2 --strategy topology-aware";
        // Only cards 0 and 1 are linked, and card 1 is busy.
        assert_eq!(outcome(&[pair, ""], &[0, 2, 3], &[], &links), Ok(vec![2]));
        let miss = outcome(&[pair], &[0, 2, 3], &[], &links);
        assert!(miss.is_err_and(Shortage::is_topology_miss));
        // Without the matrix, any idle card could be part of a group.
        assert_eq!(plan(&[pair, ""], &[0, 2, 3]), None);
    }

    /// The outcome for the last of `jobs` while others run on card 0, which
    /// has 48 GiB, and which reserve `shares` of it.
    fn shared(shares: &[&str], jobs: &[&str], idle: &[usize]) -> Option<Vec<usize>> {
        let mut claims = Claims::default();
        for share in shares {
            let share = request(&format!("--share {share}")).select.share;
            claims.add(0, Claim::Running(100), share);
        }
        outcome_with(claims, jobs, idle, &Links::default()).ok()
    }

    #[test]
    fn a_shared_card_takes_jobs_until_it_is_full() {
        // It is filled up before the next one is used.
        assert_eq!(shared(&["20G"], &["--share 20G"], &[0, 1]), Some(vec![0]));
        assert_eq!(
            shared(&["20G"; 2], &["--share 20G"], &[0, 1]),
            Some(vec![1])
        );
        assert_eq!(shared(&["25%"; 3], &["--share 25%"], &[0]), Some(vec![0]));
        assert_eq!(shared(&["25%"; 4], &["--share 1G"], &[0]), None);
        // Fractions do not add up to exactly 1.
        for (count, percent) in [(9, "10%"), (19, "5%"), (39, "2.5%"), (99, "1%")] {
            let options = format!("--share {percent}");
            let jobs = vec![percent; count];
            assert_eq!(shared(&jobs, &[&options], &[0]), Some(vec![0]), "{percent}");
        }
        assert_eq!(
            shared(&["1G"], &["-k 2 --share 1G"], &[0, 3]),
            Some(vec![0, 3])
        );
        // Jobs that wait ahead need their part, too.
        let jobs = ["--share 30G", "--share 20G", "--share 18G", "--share 1G"];
        assert_eq!(shared(&[], &jobs, &[0, 1]), Some(vec![0]));
        assert_eq!(shared(&[], &jobs[..3], &[0]), None);
        // The others have not used their memory yet, but they will.
        let jobs = ["--share 1G --strategy min-used"];
        assert_eq!(shared(&["1G"], &jobs, &[0, 1]), Some(vec![1]));
    }

    #[test]
    fn only_jobs_that_share_get_a_shared_card() {
        assert_eq!(shared(&["1G"], &[""], &[0]), None);
        assert_eq!(shared(&["1G"], &["-i 0 --min-vram 1G"], &[0]), None);
        assert!(outcome(&["--share 1G"], &[0], &[0], &Links::default()).is_err());
    }

    #[test]
    fn a_shared_card_is_busy_if_more_is_used_than_reserved() {
        // Card 0 is not idle: 1 GiB is in use.
        assert_eq!(shared(&["1G"], &["--share 1G"], &[]), Some(vec![0]));
        assert_eq!(shared(&["512M"], &["--share 1G"], &[]), None);
        assert_eq!(shared(&["1G"], &["--share 1G --min-vram 47G"], &[]), None);
        // A job that has not started yet does not explain it.
        assert_eq!(shared(&["1M"], &["--share 1G", "--share 1G"], &[]), None);
    }

    #[test]
    fn sharing_does_not_starve_a_job_that_needs_more() {
        let small = "--share 1G";
        assert_eq!(shared(&["20G"], &["", small], &[0]), None);
        assert_eq!(shared(&["20G"], &["--share 30G", small], &[0]), None);
        assert_eq!(shared(&["20G"], &["-k 2", small], &[0, 1]), None);
        // It has found all it needs, or it does not want this card.
        assert_eq!(shared(&["20G"], &["", small], &[0, 1]), Some(vec![0]));
        assert_eq!(shared(&["20G"], &["-i 1", small], &[0]), Some(vec![0]));
    }

    #[test]
    fn a_share_has_to_fit_on_a_card() {
        let candidates = |options: &str| request(options).candidates(&usage(&[0])).len();
        assert_eq!(candidates("--share 47G"), 4);
        assert_eq!(candidates("--share 49G"), 0);
        assert_eq!(candidates("--share 100% -i 1-2"), 2);
    }

    #[test]
    fn a_job_watches_its_cards_before_it_starts() {
        let idle = AllUsage::sample_for_tests(4, &[0, 1, 2, 3]);
        let next = |options: &str, probes: [u16; 4], utilization: f64| {
            let mut usage = idle.clone();
            usage.retain(|card, stats| {
                stats.probes = probes[card];
                stats.utilization_percent = utilization;
                true
            });
            decide(
                &request(options),
                &usage,
                &Links::default(),
                &Claims::default(),
            )
        };
        assert_eq!(next("", [1; 4], 0.0), Decision::Start(vec![0]));
        let three = "--probe-count 3";
        assert_eq!(next(three, [1; 4], 0.0), Decision::Watch(vec![0]));
        // It takes the cards that are sure first.
        assert_eq!(next(three, [1, 2, 1, 0], 0.0), Decision::Watch(vec![1]));
        assert_eq!(next(three, [2, 2, 4, 3], 0.0), Decision::Start(vec![2]));
        let two_of = "-k 2 --probe-count 3";
        assert_eq!(next(two_of, [2, 1, 3, 1], 0.0), Decision::Watch(vec![0, 2]));

        // The mean may still drop, but only until there are enough probes.
        let quiet = "-k 4 --probe-count 3 --max-utilization 50";
        assert_eq!(next(quiet, [2; 4], 90.0), Decision::Watch(vec![0, 1, 2, 3]));
        assert!(matches!(next(quiet, [3; 4], 90.0), Decision::Wait(_)));
        assert_eq!(next(quiet, [3; 4], 50.0), Decision::Start(vec![0, 1, 2, 3]));
        // Memory that was in use once decides at once.
        let next = |idle: &[usize]| {
            let usage = usage(idle);
            decide(
                &request(three),
                &usage,
                &Links::default(),
                &Claims::default(),
            )
        };
        assert_eq!(next(&[1]), Decision::Watch(vec![1]));
        assert!(matches!(next(&[]), Decision::Wait(_)));
    }

    #[test]
    fn nobody_overtakes_a_job_that_still_watches_its_cards() {
        let usage = usage(&[0, 1]);
        let mut claims = Claims::default();
        let links = Links::default();
        claim(&mut claims, 1, &request("--probe-count 9"), &usage, &links);
        let next = |options: &str| decide(&request(options), &usage, &links, &claims);
        assert_eq!(next(""), Decision::Start(vec![1]));
        assert!(matches!(next("-i 0"), Decision::Wait(_)));
    }

    #[test]
    fn only_a_similar_job_ahead_blocks() {
        let blocks = |ahead: &str, behind: &str| blocks(&request(ahead), &request(behind));
        assert!(blocks("", ""));
        assert!(blocks("", "-k 2"));
        assert!(!blocks("-k 2", ""), "a card may have failed");
        assert!(blocks("-k 2 --min-vram 8G", "-k 2 --min-vram 8192M"));
        assert!(blocks("--poll 5 --strategy min-used", "--timeout 9"));
        assert!(!blocks("-i 0", ""));
        assert!(!blocks("", "--min-vram 8G"));
        assert!(!blocks("-k 2 --strategy topology-aware", "-k 2"));
        assert!(blocks("--share 1G", "--share 1024M"));
        assert!(blocks("--share 10%", "-k 2 --share 20%"));
        assert!(!blocks("--share 1G", ""), "it may not fit on all cards");
        assert!(!blocks("", "--share 1G"));
        assert!(!blocks("--share 2G", "--share 1G"));
        assert!(!blocks("-k 2 --share 1G", "--share 1G"));
        assert!(!blocks("--share 1%", "--share 40G"));
    }

    #[test]
    fn a_shortage_accounts_for_every_card() {
        let links = Links::default();
        let text = |jobs: &[&str], idle: &[usize], running: &[usize]| {
            outcome(jobs, idle, running, &links).map_or_else(
                |shortage| shortage.to_string(),
                |cards| format!("{cards:?}"),
            )
        };
        assert_eq!(
            text(&["-k 2", "-k 3"], &[0, 1, 2], &[1]),
            "needs 3 of 4 GPUs, 0 free (1 reserved, 2 kept for jobs ahead, 1 in use)"
        );
        assert_eq!(
            text(&["-k 2 -i 1-3"], &[1], &[0]),
            "needs 2 of 3 GPUs, 1 free (2 in use)"
        );
    }
}
