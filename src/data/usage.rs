//! What the driver reports about the cards.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use nom::{
    Parser,
    bytes::complete::{tag, take_till},
    character::complete::{line_ending, u8, u32, usize},
    combinator::{all_consuming, map, opt},
    multi::separated_list1,
    sequence::{separated_pair, terminated},
};
use serde::{Deserialize, Serialize};

use super::apps::{AppCount, count_apps};

/// What is known about one card.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct UsageInfo {
    pub memory_total_mib: f64,
    pub memory_free_mib: f64,
    pub memory_used_mib: f64,
    pub utilization_percent: f64,
    /// Compute apps at the time of the last probe.
    pub apps: AppCount,
    /// How many probes in a row this sums up.
    pub probes: u16,
}

/// What is known about all cards.
#[derive(Clone)]
pub struct AllUsage {
    cards: BTreeMap<usize, UsageInfo>,
}

/// What one probe says about one card.
pub(super) struct Reading {
    pub uuid: String,
    pub stats: UsageInfo,
    /// The process ids of its compute apps.
    pub programs: BTreeSet<u32>,
}

/// The UUID column of a usage row: everything up to the next comma.
fn uuid_field(input: &str) -> nom::IResult<&str, &str> {
    take_till(|ch: char| ch == ',').parse(input)
}

/// Parses `--query-gpu` output into one reading of each card.
pub(super) fn parse_readings(input: &str) -> Result<BTreeMap<usize, Reading>> {
    let (_, rows) = all_consuming(terminated(
        separated_list1(
            line_ending::<&str, nom::error::Error<&str>>,
            separated_pair(
                usize,
                tag(", "),
                map(
                    (
                        terminated(uuid_field, tag(", ")),
                        terminated(u32, tag(" MiB, ")),
                        terminated(u32, tag(" MiB, ")),
                        terminated(u32, tag(" MiB, ")),
                        terminated(u8, tag(" %")),
                    ),
                    |(uuid, mem_tot, mem_free, mem_used, util)| Reading {
                        uuid: uuid.trim().to_owned(),
                        stats: UsageInfo {
                            memory_total_mib: f64::from(mem_tot),
                            memory_free_mib: f64::from(mem_free),
                            memory_used_mib: f64::from(mem_used),
                            utilization_percent: f64::from(util),
                            apps: AppCount::default(),
                            probes: 0,
                        },
                        programs: BTreeSet::new(),
                    },
                ),
            ),
        ),
        opt(line_ending),
    ))
    .parse_complete(input)
    .map_err(|err| anyhow::anyhow!("{err}"))?;
    let mut readings = BTreeMap::new();
    for (index, reading) in rows {
        if readings.insert(index, reading).is_some() {
            anyhow::bail!("duplicate GPU index {index} in nvidia-smi output");
        }
    }
    Ok(readings)
}

/// Attaches the compute apps of the same probe to the `readings`.
pub(super) fn attach_apps(
    readings: &mut BTreeMap<usize, Reading>,
    rows: &[(String, u32)],
    current_uid: u32,
    uid_of: impl Fn(u32) -> Option<u32>,
) {
    let cards = readings
        .iter()
        .map(|(&index, reading)| (reading.uuid.clone(), index))
        .collect();
    let counts = count_apps(rows, &cards, current_uid, uid_of);
    for (index, reading) in readings {
        reading.stats.apps = counts.get(index).copied().unwrap_or_default();
        let here = rows.iter().filter(|(uuid, _)| *uuid == reading.uuid);
        reading.programs = here.map(|(_, pid)| *pid).collect();
    }
}

impl AllUsage {
    pub fn new(cards: impl IntoIterator<Item = (usize, UsageInfo)>) -> Self {
        Self {
            cards: cards.into_iter().collect(),
        }
    }

    /// Drops the cards for which `keep`, which can also adjust them, is false.
    pub fn retain(&mut self, mut keep: impl FnMut(usize, &mut UsageInfo) -> bool) {
        self.cards.retain(|&card, stats| keep(card, stats));
    }

    pub fn iter(&self) -> impl Iterator<Item = (usize, UsageInfo)> + '_ {
        self.cards.iter().map(|(&index, &usage)| (index, usage))
    }

    /// Builds `cards` cards that are in use, except for the `idle` ones.
    #[cfg(test)]
    pub fn sample_for_tests(cards: usize, idle: &[usize]) -> Self {
        Self::new((0..cards).map(|index| {
            let used = if idle.contains(&index) { 5.0 } else { 1024.0 };
            let info = UsageInfo {
                memory_total_mib: 49_140.0,
                memory_free_mib: 49_140.0 - used,
                memory_used_mib: used,
                utilization_percent: 0.0,
                apps: AppCount::default(),
                probes: 1,
            };
            (index, info)
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const USAGE_EXAMPLE: &str =
        "0, GPU-00000000-0000-0000-0000-000000000000, 49140 MiB, 48536 MiB, 5 MiB, 0 %
1, GPU-00000001-0000-0000-0000-000000000000, 49140 MiB, 43612 MiB, 4928 MiB, 53 %
2, GPU-00000002-0000-0000-0000-000000000000, 49140 MiB, 43612 MiB, 4928 MiB, 72 %
3, GPU-00000003-0000-0000-0000-000000000000, 49140 MiB, 44621 MiB, 3920 MiB, 96 %
4, GPU-00000004-0000-0000-0000-000000000000, 49140 MiB, 48536 MiB, 5 MiB, 0 %
5, GPU-00000005-0000-0000-0000-000000000000, 49140 MiB, 42548 MiB, 5992 MiB, 61 %
6, GPU-00000006-0000-0000-0000-000000000000, 49140 MiB, 42644 MiB, 5896 MiB, 44 %
7, GPU-00000007-0000-0000-0000-000000000000, 49140 MiB, 46844 MiB, 1696 MiB, 37 %
";

    fn parse(output: &str) -> BTreeMap<usize, Reading> {
        parse_readings(output).unwrap_or_else(|error| panic!("valid output failed: {error}"))
    }

    #[test]
    fn parses_an_example_of_the_command_output() {
        let readings = parse(USAGE_EXAMPLE);
        assert_eq!(
            readings.keys().copied().collect::<Vec<_>>(),
            [0, 1, 2, 3, 4, 5, 6, 7]
        );
        let gpu0 = &readings[&0];
        assert_eq!(gpu0.uuid, "GPU-00000000-0000-0000-0000-000000000000");
        assert_eq!(gpu0.stats.memory_total_mib, 49_140.0);
        assert_eq!(gpu0.stats.memory_free_mib, 48_536.0);
        assert_eq!(gpu0.stats.memory_used_mib, 5.0);
        assert_eq!(gpu0.stats.utilization_percent, 0.0);
        assert_eq!(gpu0.stats.apps, AppCount::default());
        assert_eq!(readings[&1].stats.memory_free_mib, 43_612.0);
        assert_eq!(readings[&1].stats.utilization_percent, 53.0);
    }

    #[test]
    fn rejects_a_duplicate_index() {
        let duplicate = "0, GPU-a, 1000 MiB, 900 MiB, 100 MiB, 10 %\n\
                         0, GPU-b, 1000 MiB, 900 MiB, 100 MiB, 10 %\n";
        let error = parse_readings(duplicate)
            .err()
            .unwrap_or_else(|| panic!("expected duplicate-index error"));
        assert!(error.to_string().contains("duplicate GPU index 0"));
    }

    #[test]
    fn rejects_invalid_or_empty_output() {
        assert!(parse_readings("0, invalid").is_err());
        assert!(parse_readings("").is_err());
    }

    #[test]
    fn attaches_the_apps_by_the_uuid_of_the_card() {
        let mut readings = parse(
            "0, GPU-a, 1000 MiB, 900 MiB, 100 MiB, 10 %\n\
             2, GPU-b, 1000 MiB, 900 MiB, 100 MiB, 10 %\n",
        );
        let rows = vec![("GPU-b".to_owned(), 10), ("GPU-b".to_owned(), 11)];

        attach_apps(&mut readings, &rows, 1000, |_| Some(1000));

        assert_eq!(readings[&0].stats.apps, AppCount::default());
        assert_eq!(readings[&0].programs, BTreeSet::new());
        assert_eq!(readings[&2].stats.apps, AppCount { any: 2, foreign: 0 });
        assert_eq!(readings[&2].programs, BTreeSet::from([10, 11]));
    }
}
