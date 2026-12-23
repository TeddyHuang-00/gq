//! Watching the cards for as long as it takes to judge them.

use std::{
    collections::{BTreeMap, btree_map::Entry},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use rustix::process::getuid;

use super::{
    AllUsage, UsageInfo,
    apps::{parse_compute_apps, proc_uid},
    probe::{smi, smi_allow_empty},
    usage::{Reading, attach_apps, parse_readings},
};

/// Time between two probes that count.
pub const INTERVAL: Duration = Duration::from_secs(1);

/// Probes the cards, and sums up what several probes in a row say about each.
#[derive(Default)]
pub struct Watcher {
    cards: BTreeMap<usize, Series>,
}

/// The readings of one card that belong together.
struct Series {
    uuid: String,
    /// What the readings amount to.
    summary: UsageInfo,
    /// Number of readings. Those that came early do not count as probes.
    readings: u32,
    /// Sum of the utilization in all of them.
    utilization: f64,
    /// When the next reading counts.
    due: Instant,
}

impl Watcher {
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
        Ok(self.add(readings, Instant::now()))
    }

    /// Forgets all readings, so that the next probe is the first one again.
    pub fn restart(&mut self) {
        self.cards.clear();
    }

    /// How long to wait until another probe counts for all of `cards`.
    pub fn until_next(&self, cards: &[usize]) -> Duration {
        let due = self.due(cards);
        due.map_or(INTERVAL, |due| {
            due.saturating_duration_since(Instant::now())
        })
    }

    /// When another probe counts for all of `cards`.
    fn due(&self, cards: &[usize]) -> Option<Instant> {
        let series = cards.iter().filter_map(|card| self.cards.get(card));
        series.map(|series| series.due).max()
    }

    fn add(&mut self, readings: BTreeMap<usize, Reading>, now: Instant) -> AllUsage {
        // A card may be gone, and another one may have taken its index.
        self.cards.retain(|index, series| {
            readings
                .get(index)
                .is_some_and(|reading| reading.uuid == series.uuid)
        });
        for (index, Reading { uuid, stats }) in readings {
            match self.cards.entry(index) {
                Entry::Vacant(entry) => {
                    entry.insert(Series {
                        uuid,
                        summary: stats,
                        readings: 1,
                        utilization: stats.utilization_percent,
                        due: now + INTERVAL,
                    });
                }
                Entry::Occupied(entry) => entry.into_mut().add(stats, now),
            }
        }
        let summaries = self.cards.iter();
        AllUsage::new(summaries.map(|(&index, series)| (index, series.summary)))
    }
}

impl Series {
    fn add(&mut self, reading: UsageInfo, now: Instant) {
        self.readings += 1;
        self.utilization += reading.utilization_percent;
        let mut probes = self.summary.probes;
        if now >= self.due {
            probes = probes.saturating_add(1);
            self.due = now + INTERVAL;
        }
        self.summary = UsageInfo {
            memory_used_mib: self.summary.memory_used_mib.max(reading.memory_used_mib),
            memory_free_mib: self.summary.memory_free_mib.min(reading.memory_free_mib),
            utilization_percent: self.utilization / f64::from(self.readings),
            probes,
            ..reading
        };
    }
}

impl AllUsage {
    /// Probes the cards `count` times in a row.
    pub fn query(count: u16) -> Result<Self> {
        let mut watcher = Watcher::default();
        let mut usage = watcher.probe(None)?;
        for _ in 1..count {
            thread::sleep(INTERVAL);
            usage = watcher.probe(None)?;
        }
        Ok(usage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The used and free memory, the utilization, and the number of probes.
    type Summary = (f64, f64, f64, u16);

    struct Watch {
        watcher: Watcher,
        start: Instant,
    }

    impl Watch {
        fn new() -> Self {
            Self {
                watcher: Watcher::default(),
                start: Instant::now(),
            }
        }

        /// What is known about every card after a probe with this `output`,
        /// `millis` after the start.
        fn probe(&mut self, millis: u64, output: &str) -> Vec<Summary> {
            let readings = parse_readings(output)
                .unwrap_or_else(|error| panic!("cannot parse {output:?}: {error}"));
            let now = self.start + Duration::from_millis(millis);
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
            Some(due.duration_since(self.start).as_millis())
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
        // Without the first one, the driver counts the other one as card 0.
        let seen = watch.probe(4000, &card(0, "GPU-b", 200, 0));
        assert_eq!(seen, [(200.0, 800.0, 0.0, 1)]);
    }
}
