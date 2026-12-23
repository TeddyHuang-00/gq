//! Watching the cards for as long as it takes to judge them.

use std::{
    collections::{BTreeMap, BTreeSet},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use rustix::{
    process::getuid,
    time::{ClockId, clock_gettime},
};
use serde::{Deserialize, Serialize};

use super::{
    AllUsage, UsageInfo,
    apps::{parse_compute_apps, proc_uid},
    probe::{smi, smi_allow_empty},
    usage::{Reading, attach_apps, parse_readings},
};

/// Probes the cards, and sums up what several probes in a row say about each.
///
/// Probes from before a program has started or ended on a card say nothing
/// about its present state, so they do not count for this card any longer.
#[derive(Clone, Deserialize, Serialize)]
pub struct Watcher {
    /// Time between two probes that count.
    interval: Duration,
    /// When the cards were probed last. All times here are [`uptime`]s.
    probed: Duration,
    cards: BTreeMap<usize, Series>,
}

/// The readings of one card since the last change.
#[derive(Clone, Deserialize, Serialize)]
struct Series {
    uuid: String,
    /// The process ids of the compute apps.
    programs: BTreeSet<u32>,
    /// What the readings amount to.
    summary: UsageInfo,
    /// Number of readings. Those that came early do not count as probes.
    readings: u32,
    /// Sum of the utilization in all of them.
    utilization: f64,
    /// When the next reading counts, unless it does so at any time.
    due: Option<Duration>,
}

impl Watcher {
    pub const fn new(interval: Duration) -> Self {
        Self {
            interval,
            probed: Duration::ZERO,
            cards: BTreeMap::new(),
        }
    }

    /// Probes the cards `count` times in a row.
    pub fn watch(&mut self, count: u16) -> Result<AllUsage> {
        for _ in 1..count {
            self.probe(None)?;
            thread::sleep(self.interval);
        }
        self.probe(None)
    }

    /// Runs `nvidia-smi` once, and tells what is known about the cards now.
    ///
    /// The programs come last. So they include any that has started since the
    /// memory was read.
    pub fn probe(&mut self, deadline: Option<Instant>) -> Result<AllUsage> {
        let output = smi(
            &[
                "--query-gpu=index,uuid,memory.total,memory.free,memory.used,utilization.gpu",
                "--format=noheader",
            ],
            deadline,
        )?;
        let mut readings = parse_readings(&output)?;
        let output = smi_allow_empty(
            &["--query-compute-apps=gpu_uuid,pid", "--format=noheader"],
            deadline,
        )
        .context("cannot read compute apps from nvidia-smi")?;
        let apps =
            parse_compute_apps(&output).context("cannot parse compute apps from nvidia-smi")?;
        attach_apps(&mut readings, &apps, getuid().as_raw(), proc_uid);
        Ok(self.add(readings, uptime()))
    }

    /// Lets the next probe be the first one again. That still tells which
    /// programs have started since the last one.
    pub fn restart(&mut self) {
        self.cards.values_mut().for_each(Series::restart);
    }

    /// Forgets what the probes say about `cards`.
    pub fn forget(&mut self, cards: &[usize]) {
        self.cards.retain(|card, _| !cards.contains(card));
    }

    /// Whether the last probe is so recent that the next one is not late.
    pub fn is_recent(&self) -> bool {
        self.is_recent_at(uptime())
    }

    fn is_recent_at(&self, now: Duration) -> bool {
        now.checked_sub(self.probed)
            .is_some_and(|age| age <= self.interval)
    }

    /// Goes on from the probes of `other`, unless they are too old, for those
    /// cards that it has watched for a longer time.
    pub fn learn(&mut self, other: Self) {
        self.learn_at(other, uptime());
    }

    fn learn_at(&mut self, other: Self, now: Duration) {
        if !other.is_recent_at(now) {
            return;
        }
        for (card, series) in other.cards {
            let own = self.cards.get(&card).map_or(0, |own| own.summary.probes);
            if own < series.summary.probes {
                self.cards.insert(card, series);
            }
        }
    }

    /// How long to wait until another probe counts for all of `cards`.
    pub fn until_next(&self, cards: &[usize]) -> Duration {
        let due = self.due(cards);
        due.map_or(self.interval, |due| due.saturating_sub(uptime()))
    }

    /// When another probe counts for all of `cards`.
    fn due(&self, cards: &[usize]) -> Option<Duration> {
        let series = cards.iter().filter_map(|card| self.cards.get(card));
        series.filter_map(|series| series.due).max()
    }

    fn add(&mut self, readings: BTreeMap<usize, Reading>, now: Duration) -> AllUsage {
        self.probed = now;
        // A card may be gone, and another one may have taken its index.
        self.cards.retain(|index, series| {
            readings
                .get(index)
                .is_some_and(|reading| reading.uuid == series.uuid)
        });
        for (index, reading) in readings {
            let series = self
                .cards
                .entry(index)
                .or_insert_with(|| Series::new(&reading));
            if series.programs != reading.programs {
                log::debug!("GPU{index}: its programs have changed, so its probes start over");
            }
            series.add(reading, now, self.interval);
        }
        let summaries = self.cards.iter();
        AllUsage::new(summaries.map(|(&index, series)| (index, series.summary)))
    }
}

impl Series {
    fn new(first: &Reading) -> Self {
        Self {
            uuid: first.uuid.clone(),
            programs: first.programs.clone(),
            summary: first.stats,
            readings: 0,
            utilization: 0.0,
            due: None,
        }
    }

    const fn restart(&mut self) {
        self.summary.probes = 0;
        self.readings = 0;
        self.utilization = 0.0;
        self.due = None;
    }

    /// Adds a `reading` that was taken `now`.
    fn add(&mut self, reading: Reading, now: Duration, interval: Duration) {
        let Reading {
            stats, programs, ..
        } = reading;
        let has_started = !programs.is_subset(&self.programs);
        if programs != self.programs {
            self.programs = programs;
            self.restart();
        }
        if has_started {
            // The new program is still loading, or even too new for its memory
            // to be in this reading.
            self.summary = stats;
            self.due = Some(now + interval);
            return;
        }
        let mut probes = self.summary.probes;
        if self.due.is_none_or(|due| now >= due) {
            probes = probes.saturating_add(1);
            self.due = Some(now + interval);
        }
        let before = if self.readings > 0 {
            self.summary
        } else {
            stats
        };
        self.readings += 1;
        self.utilization += stats.utilization_percent;
        self.summary = UsageInfo {
            memory_used_mib: before.memory_used_mib.max(stats.memory_used_mib),
            memory_free_mib: before.memory_free_mib.min(stats.memory_free_mib),
            utilization_percent: self.utilization / f64::from(self.readings),
            probes,
            ..stats
        };
    }
}

/// The time since the host was started, on which all processes agree.
fn uptime() -> Duration {
    Duration::try_from(clock_gettime(ClockId::Boottime)).unwrap_or_default()
}

impl AllUsage {
    /// Probes the cards once.
    pub fn query() -> Result<Self> {
        Watcher::new(Duration::ZERO).probe(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// When the first probe is taken.
    const START: Duration = Duration::from_secs(1000);

    /// The used and free memory, the utilization, and the number of probes.
    type Summary = (f64, f64, f64, u16);

    struct Watch {
        watcher: Watcher,
    }

    impl Watch {
        /// One second passes between two probes.
        fn new() -> Self {
            Self {
                watcher: Watcher::new(Duration::from_secs(1)),
            }
        }

        /// What is known about every card after a probe with this `output`,
        /// `millis` after the start.
        fn probe(&mut self, millis: u64, output: &str) -> Vec<Summary> {
            self.probe_with(millis, output, &[])
        }

        /// The same with `programs` on card 0.
        fn probe_with(&mut self, millis: u64, output: &str, programs: &[u32]) -> Vec<Summary> {
            let mut readings = parse_readings(output)
                .unwrap_or_else(|error| panic!("cannot parse {output:?}: {error}"));
            if let Some(reading) = readings.get_mut(&0) {
                reading.programs = programs.iter().copied().collect();
            }
            let now = START + Duration::from_millis(millis);
            let usage = self.watcher.add(readings, now);
            let summary = |(_, stats): (usize, UsageInfo)| {
                (
                    stats.memory_used_mib,
                    stats.memory_free_mib,
                    stats.utilization_percent,
                    stats.probes,
                )
            };
            usage.iter().map(summary).collect()
        }

        /// How many milliseconds after the start the next probe counts for all
        /// of `cards`.
        fn due(&self, cards: &[usize]) -> Option<u128> {
            let due = self.watcher.due(cards)?;
            Some(due.checked_sub(START)?.as_millis())
        }
    }

    /// One card with 1000 MiB.
    fn card(index: usize, uuid: &str, used: u32, utilization: u8) -> String {
        let free = 1000 - used;
        format!("{index}, {uuid}, 1000 MiB, {free} MiB, {used} MiB, {utilization} %\n")
    }

    #[test]
    fn sums_up_the_highest_memory_and_the_mean_utilization() {
        let mut watch = Watch::new();
        let seen = watch.probe(0, &card(0, "GPU-a", 100, 10));
        assert_eq!(seen, [(100.0, 900.0, 10.0, 1)]);
        let seen = watch.probe(1000, &card(0, "GPU-a", 200, 30));
        assert_eq!(seen, [(200.0, 800.0, 20.0, 2)]);
        let seen = watch.probe(2000, &card(0, "GPU-a", 50, 5));
        assert_eq!(seen, [(200.0, 800.0, 15.0, 3)]);
        watch.watcher.restart();
        let seen = watch.probe(3000, &card(0, "GPU-a", 50, 5));
        assert_eq!(seen, [(50.0, 950.0, 5.0, 1)]);
    }

    #[test]
    fn a_probe_that_comes_early_does_not_count() {
        let mut watch = Watch::new();
        watch.probe(0, &card(0, "GPU-a", 0, 0));
        // It may well tell that the card is busy, though.
        let seen = watch.probe(300, &card(0, "GPU-a", 100, 60));
        assert_eq!(seen, [(100.0, 900.0, 30.0, 1)]);
        let seen = watch.probe(999, &card(0, "GPU-a", 0, 0));
        assert_eq!(seen, [(100.0, 900.0, 20.0, 1)]);
        assert_eq!(watch.due(&[0]), Some(1000));
        let seen = watch.probe(1000, &card(0, "GPU-a", 0, 0));
        assert_eq!(seen, [(100.0, 900.0, 15.0, 2)]);
        assert_eq!(watch.due(&[0]), Some(2000));
    }

    #[test]
    fn the_interval_tells_which_probes_count() {
        let mut watch = Watch::new();
        watch.watcher.interval = Duration::from_secs(20);
        let card = card(0, "GPU-a", 0, 0);
        let probes = |watch: &mut Watch, millis| watch.probe(millis, &card)[0].3;
        assert_eq!(probes(&mut watch, 0), 1);
        assert_eq!(probes(&mut watch, 19_999), 1);
        assert_eq!(probes(&mut watch, 20_000), 2);
        assert_eq!(probes(&mut watch, 21_000), 2);
        assert_eq!(watch.due(&[0]), Some(40_000));
        assert_eq!(probes(&mut watch, 70_000), 3);
        assert_eq!(watch.due(&[0]), Some(90_000));
    }

    #[test]
    fn a_program_that_ends_starts_the_count_over() {
        let mut watch = Watch::new();
        watch.probe_with(0, &card(0, "GPU-a", 600, 90), &[7, 8]);
        let seen = watch.probe_with(1000, &card(0, "GPU-a", 600, 70), &[7, 8]);
        assert_eq!(seen, [(600.0, 400.0, 80.0, 2)]);
        // This probe already is the first one of the new state, although it
        // comes early.
        let seen = watch.probe_with(1300, &card(0, "GPU-a", 200, 20), &[7]);
        assert_eq!(seen, [(200.0, 800.0, 20.0, 1)]);
        assert_eq!(watch.due(&[0]), Some(2300));
        let seen = watch.probe_with(2300, &card(0, "GPU-a", 100, 10), &[7]);
        assert_eq!(seen, [(200.0, 800.0, 15.0, 2)]);
    }

    #[test]
    fn a_program_that_starts_gets_time_to_load() {
        let mut watch = Watch::new();
        // Nobody knows since when this one has been there.
        let seen = watch.probe_with(0, &card(0, "GPU-a", 100, 60), &[7]);
        assert_eq!(seen, [(100.0, 900.0, 60.0, 1)]);
        let seen = watch.probe_with(1000, &card(0, "GPU-a", 100, 60), &[7, 8]);
        assert_eq!(seen, [(100.0, 900.0, 60.0, 0)]);
        assert_eq!(watch.due(&[0]), Some(2000));
        // The probe that has noticed it is not even part of the mean.
        let seen = watch.probe_with(2000, &card(0, "GPU-a", 700, 90), &[7, 8]);
        assert_eq!(seen, [(700.0, 300.0, 90.0, 1)]);
        // One program replaces another.
        let seen = watch.probe_with(3000, &card(0, "GPU-a", 100, 0), &[7, 9]);
        assert_eq!(seen, [(100.0, 900.0, 0.0, 0)]);
    }

    #[test]
    fn a_program_that_starts_during_a_pause_is_noticed() {
        let mut watch = Watch::new();
        watch.probe_with(0, &card(0, "GPU-a", 900, 0), &[7]);
        watch.watcher.restart();
        let seen = watch.probe_with(400, &card(0, "GPU-a", 100, 0), &[7]);
        assert_eq!(seen, [(100.0, 900.0, 0.0, 1)]);
        watch.watcher.restart();
        let seen = watch.probe_with(9000, &card(0, "GPU-a", 100, 0), &[7, 8]);
        assert_eq!(seen, [(100.0, 900.0, 0.0, 0)]);
        watch.watcher.restart();
        let seen = watch.probe_with(9500, &card(0, "GPU-a", 100, 0), &[]);
        assert_eq!(seen, [(100.0, 900.0, 0.0, 1)]);
    }

    #[test]
    fn every_card_has_its_own_series() {
        let mut watch = Watch::new();
        let (a, b) = (card(0, "GPU-a", 100, 0), card(1, "GPU-b", 200, 0));
        watch.probe(0, &format!("{a}{b}"));
        let probes = |seen: Vec<Summary>| seen.iter().map(|card| card.3).collect::<Vec<_>>();
        assert_eq!(probes(watch.probe(1000, &format!("{a}{b}"))), [2, 2]);
        // One of them falls off the bus, and comes back.
        assert_eq!(probes(watch.probe(2000, &a)), [3]);
        assert_eq!(probes(watch.probe(2500, &format!("{a}{b}"))), [3, 1]);
        assert_eq!(watch.due(&[0]), Some(3000));
        assert_eq!(watch.due(&[0, 1]), Some(3500));
        // A program on one card does not matter to the others.
        let seen = watch.probe_with(3500, &format!("{a}{b}"), &[7]);
        assert_eq!(probes(seen), [0, 2]);
        // Without the first one, the driver counts the other one as card 0.
        let seen = watch.probe(4500, &card(0, "GPU-b", 200, 0));
        assert_eq!(seen, [(200.0, 800.0, 0.0, 1)]);
    }

    #[test]
    fn a_watcher_goes_on_from_the_probes_of_another() -> Result<()> {
        let (a, b) = (card(0, "GPU-a", 100, 0), card(1, "GPU-b", 200, 0));
        let both = format!("{a}{b}");
        let mut first = Watch::new();
        first.probe(0, &b);
        first.probe_with(1000, &both, &[7]);
        first.probe_with(2000, &both, &[7]);
        let left = serde_json::to_string(&first.watcher)?;
        let go_on = |next: &mut Watch, millis| -> Result<()> {
            let now = START + Duration::from_millis(millis);
            next.watcher.learn_at(serde_json::from_str(&left)?, now);
            Ok(())
        };
        let probes = |seen: Vec<Summary>| seen.iter().map(|card| card.3).collect::<Vec<_>>();

        let mut next = Watch::new();
        next.probe_with(1500, &both, &[7]);
        go_on(&mut next, 2100)?;
        assert_eq!(probes(next.probe_with(2100, &both, &[7])), [2, 3]);
        assert_eq!(probes(next.probe_with(3000, &both, &[7])), [3, 4]);
        // It has watched the cards for a longer time itself.
        go_on(&mut next, 3000)?;
        assert_eq!(probes(next.probe_with(4000, &both, &[7])), [4, 5]);

        // A program has started in the meantime.
        let mut next = Watch::new();
        go_on(&mut next, 2100)?;
        assert_eq!(probes(next.probe_with(2100, &both, &[7, 8])), [0, 3]);

        // Nobody knows what has happened since then, or the host was restarted.
        for now in [3001, 1999] {
            let mut next = Watch::new();
            go_on(&mut next, now)?;
            assert_eq!(probes(next.probe_with(now, &both, &[7])), [1, 1]);
        }
        Ok(())
    }
}
