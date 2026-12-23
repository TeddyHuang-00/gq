//! Decides which cards a job gets.
//!
//! Jobs take turns in the order of the queue. A later job may start first, but
//! only on cards that no job ahead of it can use right now. So a job that needs
//! many cards is not starved by a stream of small ones, and a job that waits
//! for one particular card does not keep the others idle.

use std::{collections::BTreeMap, fmt};

use crate::{
    data::{AllUsage, LinkProfile, Topology, UsageInfo},
    options::cli::SelectWaitAndExecute as Request,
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

pub type Claims = BTreeMap<usize, Claim>;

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
            (self.held, "kept for earlier jobs"),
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
/// start on, or else the free cards it is collecting.
pub fn claim(claims: &mut Claims, id: u32, request: &Request, usage: &AllUsage, links: &Links) {
    log::debug!("planning for job {id}, which is ahead");
    let candidates = request.filter.candidates(usage);
    if candidates.len() < request.select.count() {
        // It cannot start before a missing card is back.
        return;
    }
    let mut free = request.filter.idle_cards(&candidates);
    free.retain(|card| !claims.contains_key(card));
    let topology = links.topology(&candidates);
    let cards = request
        .select
        .select(&candidates, &free, topology, &links.profile)
        .unwrap_or_else(|| {
            request
                .select
                .usable(&candidates, &free, topology, &links.profile)
        });
    claims.extend(cards.into_iter().map(|card| (card, Claim::Waiting(id))));
}

/// Selects cards that are idle and that nobody else claims.
pub fn decide(
    request: &Request,
    usage: &AllUsage,
    links: &Links,
    claims: &Claims,
) -> Result<Vec<usize>, Shortage> {
    let candidates = request.filter.candidates(usage);
    let mut shortage = Shortage {
        needed: request.select.count(),
        candidates: candidates.len(),
        ..Shortage::default()
    };
    for (card, _) in &candidates {
        match claims.get(card) {
            Some(Claim::Running(job)) => {
                shortage.reserved += 1;
                log::debug!("GPU{card}: reserved for job {job}");
            }
            Some(Claim::Waiting(job)) => {
                shortage.held += 1;
                log::debug!("GPU{card}: kept for job {job}, which is ahead");
            }
            None => {}
        }
    }
    let mut free = request.filter.idle_cards(&candidates);
    free.retain(|card| !claims.contains_key(card));
    shortage.free = free.len();
    request
        .select
        .select(
            &candidates,
            &free,
            links.topology(&candidates),
            &links.profile,
        )
        .ok_or(shortage)
}

/// Whether `ahead` leaves nothing for `behind` for as long as it waits.
///
/// Jobs behind such a job need not look at the cards at all. In a queue of
/// similar jobs, only the first one runs `nvidia-smi`.
pub fn blocks(ahead: &Request, behind: &Request) -> bool {
    // A topology-aware job only claims cards of its best-connected groups.
    !ahead.select.needs_topology() && ahead.filter == behind.filter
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
            Ok(Commands::Run(request)) => request,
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
        let usage = usage(idle);
        let mut claims = running
            .iter()
            .map(|&card| (card, Claim::Running(100)))
            .collect::<Claims>();
        let [ahead @ .., last] = jobs else {
            panic!("no jobs");
        };
        for (id, job) in (1..).zip(ahead) {
            claim(&mut claims, id, &request(job), &usage, links);
        }
        decide(&request(last), &usage, links, &claims)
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

    #[test]
    fn only_a_similar_job_ahead_blocks() {
        let blocks = |ahead: &str, behind: &str| blocks(&request(ahead), &request(behind));
        assert!(blocks("", ""));
        assert!(blocks("-k 2 --min-vram 8G", "--min-vram 8192M"));
        assert!(blocks("--poll 5 --strategy min-used", "--timeout 9"));
        assert!(!blocks("-i 0", ""));
        assert!(!blocks("", "--min-vram 8G"));
        assert!(!blocks("-k 2 --strategy topology-aware", "-k 2"));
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
            "needs 3 of 4 GPUs, 0 free (1 reserved, 2 kept for earlier jobs, 1 in use)"
        );
        assert_eq!(
            text(&["-k 2 -i 1-3"], &[1], &[0]),
            "needs 2 of 3 GPUs, 1 free (2 in use)"
        );
    }
}
