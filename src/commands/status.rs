//! Shows the jobs, and why they wait.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    io::{IsTerminal, stdout},
    path::PathBuf,
    time::Duration,
};

use anyhow::Result;
use clap::Parser;
use itertools::Itertools;
use rustix::termios::tcgetwinsize;
use serde::Serialize;
use tabled::{
    Table,
    builder::Builder,
    settings::{Color, Style},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{
    Exit, notice,
    run::{
        name_cards,
        turn::{self, Outlook},
    },
};
use crate::{
    data::AllUsage,
    options::{
        cli::{List, Status},
        output::OutputMode,
    },
    queue::{Entry, Queue, State, now},
    writer::{self, duration},
};

/// How many waiting jobs to show, and how many that have ended.
const SHOWN: usize = 10;

/// Pretty table headers, in column order.
const HEADERS: [&str; 5] = ["Job", "State", "GPUs", "Time", "Command"];

/// CSV headers, in column order.
const CSV_HEADERS: [&str; 14] = [
    "id",
    "state",
    "priority",
    "inside",
    "gpus",
    "exit_code",
    "note",
    "submitted",
    "started",
    "ended",
    "options",
    "command",
    "directory",
    "log",
];

/// What there is to say about one job.
#[derive(Debug, Serialize)]
struct Row {
    id: u32,
    state: State,
    priority: i32,
    /// The job that this one was started in, and whose cards it uses.
    inside: Option<u32>,
    /// The cards that are, or were, reserved for the job.
    gpus: Vec<usize>,
    /// The exit code of the command, or that of gq if the command never ran.
    exit_code: Option<u8>,
    /// Why the job waits, or what went wrong.
    note: Option<String>,
    /// Times are in seconds since the epoch.
    submitted: u64,
    started: Option<u64>,
    ended: Option<u64>,
    /// What the job asked for.
    options: Vec<String>,
    command: Vec<String>,
    directory: Option<String>,
    /// The file with the output of a background job.
    log: Option<PathBuf>,
}

impl Row {
    fn new(entry: &Entry, reasons: &BTreeMap<u32, String>) -> Self {
        let Entry { record, state, log } = entry;
        let note = match state {
            State::Waiting if record.gq.is_stopped() => Some("suspended".to_owned()),
            State::Waiting => reasons.get(&record.id).cloned(),
            State::Running if record.cancelled => Some("being cancelled".to_owned()),
            State::Running if !record.gq.is_running() => {
                Some("gq was killed, so the exit code will be unknown".to_owned())
            }
            State::Lost => Some("killed together with gq, or the host went down".to_owned()),
            _ => None,
        };
        let ended = record.ended.as_ref();
        let request = record.request();
        Self {
            id: record.id,
            state: *state,
            priority: request.as_ref().map_or(0, |request| request.wait.priority),
            inside: record.inside,
            gpus: record.gpus.clone().unwrap_or_default(),
            exit_code: ended.map(|ending| ending.code),
            note: note.or_else(|| ended?.note.clone()),
            submitted: record.submitted,
            started: record.started,
            ended: ended.map(|ending| ending.at),
            options: request
                .as_ref()
                .map_or_else(Vec::new, |request| record.options(request)),
            // If it is not clear what to run, show everything that is known.
            command: request.map_or_else(|| record.args.clone(), |request| request.execute.command),
            directory: record.dir.clone(),
            log: log.clone(),
        }
    }

    /// The fields of a CSV record, which has no lists.
    fn csv(&self) -> impl Serialize {
        (
            self.id,
            self.state,
            self.priority,
            self.inside,
            self.gpus.iter().join(" "),
            self.exit_code,
            &self.note,
            self.submitted,
            self.started,
            self.ended,
            shell(&self.options),
            shell(&self.command),
            &self.directory,
            &self.log,
        )
    }

    /// How long the job has been waiting or running, or how long it ran.
    fn time(&self) -> Option<String> {
        let (from, to) = match self.state {
            State::Waiting => (self.submitted, now()),
            State::Running => (self.started?, now()),
            _ => (self.started?, self.ended?),
        };
        Some(duration::render(Duration::from_secs(
            to.saturating_sub(from),
        )))
    }

    fn state_cell(&self, color: bool) -> String {
        let text = match self.exit_code {
            Some(code) if self.state == State::Failed => format!("{} ({code})", self.state),
            _ => self.state.to_string(),
        };
        let paint = match self.state {
            State::Waiting => Color::FG_BRIGHT_YELLOW,
            State::Running => Color::FG_BRIGHT_GREEN,
            State::Failed | State::Lost => Color::FG_BRIGHT_RED,
            State::Done | State::Cancelled => return text,
        };
        if color { paint.colorize(text) } else { text }
    }

    /// The state with the cards and the time, such as `running on GPU 0 for
    /// 5s`.
    fn summary(&self) -> String {
        let mut parts = vec![match self.exit_code {
            Some(code) if self.state == State::Failed => {
                format!("{} with exit code {code}", self.state)
            }
            _ => self.state.to_string(),
        }];
        if !self.gpus.is_empty() {
            parts.push(format!("on {}", name_cards(&self.gpus)));
        }
        if let Some(time) = self.time() {
            let preposition = if self.ended.is_some() { "after" } else { "for" };
            parts.push(format!("{preposition} {time}"));
        }
        parts.join(" ")
    }

    /// What a table should say about the job besides its command.
    fn notes(&self) -> String {
        let mut notes = Vec::new();
        if self.state == State::Waiting && self.priority != 0 {
            notes.push(format!("priority {}", self.priority));
        }
        if let Some(outer) = self.inside
            && matches!(self.state, State::Waiting | State::Running)
        {
            notes.push(format!("inside job {outer}"));
        }
        notes.extend(self.note.clone());
        notes.join("; ")
    }

    fn sentence(&self) -> String {
        let verb = match self.state {
            State::Failed => "",
            State::Cancelled => "was ",
            _ => "is ",
        };
        let note = self.note.as_ref().map(|note| format!(": {note}"));
        let summary = self.summary();
        format!(
            "job {} {verb}{summary}{}",
            self.id,
            note.unwrap_or_default()
        )
    }

    /// Everything about the job, for a closer look.
    fn details(&self) -> String {
        let ago = self.ended.map_or_else(String::new, |ended| {
            let ago = Duration::from_secs(now().saturating_sub(ended));
            format!(", {} ago", duration::render(ago))
        });
        let mut lines = vec![("State", self.summary() + &ago)];
        lines.extend(self.note.clone().map(|note| ("Note", note)));
        lines.extend(self.inside.map(|outer| ("Inside", format!("job {outer}"))));
        if !self.options.is_empty() {
            lines.push(("Options", shell(&self.options)));
        }
        lines.push(("Command", shell(&self.command)));
        lines.extend(self.directory.clone().map(|dir| ("Directory", dir)));
        let log = self.log.as_ref().map(|log| log.display().to_string());
        lines.extend(log.map(|log| ("Log", log)));
        lines
            .iter()
            .map(|(key, value)| format!("  {key:<9}  {value}\n"))
            .fold(format!("Job {}\n", self.id), |text, line| text + &line)
    }
}

/// Tells how the job in `entry` is doing.
pub fn sentence(queue: &Queue, entry: &Entry) -> String {
    let rows = describe(queue, std::slice::from_ref(entry));
    rows.first().map_or_else(String::new, Row::sentence)
}

/// Takes the jobs that have ended out of `jobs`, and tells how each one did. A
/// run that never started its command leaves nothing to look at.
pub fn take_ended(queue: &Queue, jobs: &mut Vec<u32>) -> Vec<Option<Entry>> {
    jobs.extract_if(.., |&mut id| !queue.is_alive(id))
        .map(|id| {
            let entry = queue.get(id).ok().flatten();
            match &entry {
                Some(entry) => notice!("{}", Row::new(entry, &BTreeMap::new()).sentence()),
                None => notice!("job {id} has left the queue"),
            }
            entry
        })
        .collect()
}

/// Describes `entries`. This takes a look at the cards if one of them waits.
fn describe(queue: &Queue, entries: &[Entry]) -> Vec<Row> {
    let mut outlook = Outlook::default();
    if entries.iter().any(|entry| entry.state == State::Waiting) {
        outlook = AllUsage::query(1)
            .and_then(|usage| turn::outlook(queue, &usage))
            .unwrap_or_else(|err| {
                log::warn!("cannot tell why jobs wait: {err:#}");
                outlook
            });
    }
    rows(entries, &outlook)
}

fn rows(entries: &[Entry], outlook: &Outlook) -> Vec<Row> {
    entries
        .iter()
        .map(|entry| Row::new(entry, &outlook.reasons))
        .collect()
}

impl Status {
    pub fn execute(&self) -> Result<Exit> {
        let queue = Queue::find()?;
        let entries = if self.jobs.is_empty() {
            queue.all()?
        } else {
            queue.select(&self.jobs)?
        };
        let rows = describe(&queue, &entries);
        match self.format {
            OutputMode::Json => println!("{}", writer::json::render(&rows)?),
            OutputMode::Csv => {
                let records = rows.iter().map(Row::csv).collect::<Vec<_>>();
                print!("{}", writer::csv::render(CSV_HEADERS, &records)?);
            }
            OutputMode::Pretty if !self.jobs.is_empty() => {
                print!("{}", rows.iter().map(Row::details).join("\n"));
            }
            OutputMode::Pretty if rows.is_empty() => {
                notice!("there are no jobs; `gq add -- COMMAND` adds one");
            }
            OutputMode::Pretty => print_table(rows, self.all),
        }
        Ok(Exit::OK)
    }
}

/// The options of a command that is not on the command line.
#[derive(Parser)]
struct Defaults {
    #[command(flatten)]
    list: List,
}

/// Shows the cards and the jobs, like `gq list` and `gq status` together.
pub fn overview() -> Result<Exit> {
    let list = Defaults::parse_from(["gq"]).list;
    let usage = AllUsage::query(list.filter.probe_count);
    let queue = Queue::find()?;
    let outlook = match &usage {
        Ok(usage) => {
            let outlook = turn::outlook(&queue, usage)?;
            list.show(usage, &outlook.claims)?;
            outlook
        }
        Err(_) => Outlook::default(),
    };
    let rows = rows(&queue.all()?, &outlook);
    if rows.is_empty() {
        notice!("there are no jobs; `gq --help` shows what gq can do");
    } else {
        print_table(rows, false);
    }
    // A broken driver is no reason to hide the jobs.
    usage.map(|_| Exit::OK)
}

/// Prints the running jobs, and the closest of the others unless `all` is set.
fn print_table(rows: Vec<Row>, all: bool) {
    let distant = if all { BTreeSet::new() } else { distant(&rows) };
    let (hidden, shown): (Vec<_>, Vec<_>) =
        rows.into_iter().partition(|row| distant.contains(&row.id));
    let color = stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let width = tcgetwinsize(stdout())
        .ok()
        .map(|size| usize::from(size.ws_col))
        .filter(|&width| width > 0);
    println!("{}", render_pretty(&shown, width, color));
    let count = |state: State| hidden.iter().filter(|row| row.state == state).count();
    let counts = State::ALL
        .into_iter()
        .filter(|&state| count(state) > 0)
        .map(|state| format!("{} {state}", count(state)))
        .join(", ");
    if !counts.is_empty() {
        notice!("not shown: {counts}; `gq status --all` shows every job");
    }
}

/// The jobs far back in the queue, and those that ended before many others.
fn distant(rows: &[Row]) -> BTreeSet<u32> {
    let waiting = rows
        .iter()
        .filter(|row| row.state == State::Waiting)
        .sorted_by_key(|row| (Reverse(row.priority), row.id))
        .skip(SHOWN);
    let ended = rows
        .iter()
        .filter(|row| !matches!(row.state, State::Waiting | State::Running))
        .sorted_by_key(|row| Reverse(row.ended.or(row.started).unwrap_or(row.submitted)))
        .skip(SHOWN);
    waiting.chain(ended).map(|row| row.id).collect()
}

/// Renders a table that is at most `width` columns wide, if that is possible.
fn render_pretty(rows: &[Row], width: Option<usize>, color: bool) -> String {
    /// The command stays recognizable in a narrow terminal.
    const NARROWEST: usize = 20;

    let mut table = vec![HEADERS.map(str::to_owned)];
    table.extend(rows.iter().map(|row| {
        [
            row.id.to_string(),
            row.state_cell(false),
            row.gpus.iter().join(","),
            row.time().unwrap_or_default(),
            String::new(),
        ]
    }));
    // Each column has a border and a space on both sides, and the table has
    // one more border.
    let taken = (0..HEADERS.len() - 1)
        .map(|column| table.iter().map(|cells| cells[column].width()).max())
        .map(|widest| widest.unwrap_or(0) + 3)
        .sum::<usize>()
        + 4;
    let room = width.map_or(usize::MAX, |width| {
        width.saturating_sub(taken).max(NARROWEST)
    });
    for (cells, row) in table[1..].iter_mut().zip(rows) {
        cells[1] = row.state_cell(color);
        cells[4] = fit(&shell(&row.command), room);
        let notes = row.notes();
        if !notes.is_empty() {
            let note = fit(&notes, room);
            cells[4].push('\n');
            cells[4].push_str(&if color {
                Color::FG_BRIGHT_BLACK.colorize(note)
            } else {
                note
            });
        }
    }
    let mut table = Table::from(Builder::from_iter(table));
    table.with(Style::sharp());
    table.to_string()
}

/// Joins the words of a command the way a user would type them.
fn shell(command: &[String]) -> String {
    shlex::try_join(command.iter().map(String::as_str)).unwrap_or_else(|_| command.join(" "))
}

/// Fits `text` into one line of at most `room` columns. The middle goes, as
/// similar commands often differ at the end.
fn fit(text: &str, room: usize) -> String {
    let text = text.split_whitespace().join(" ");
    if text.width() <= room {
        return text;
    }
    let room = room.saturating_sub(1);
    let end = keep(text.chars().rev(), room / 2);
    let start = keep(text.chars(), room - room / 2);
    format!("{start}…{}", end.chars().rev().collect::<String>())
}

/// The first `room` columns of `chars`.
fn keep(chars: impl Iterator<Item = char>, room: usize) -> String {
    let mut used = 0;
    chars
        .take_while(|char| {
            used += char.width().unwrap_or(0);
            used <= room
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: u32, state: State) -> Row {
        Row {
            id,
            state,
            priority: 0,
            inside: None,
            gpus: Vec::new(),
            exit_code: None,
            note: None,
            submitted: 0,
            started: None,
            ended: None,
            options: Vec::new(),
            command: vec!["python".to_owned(), "train.py".to_owned()],
            directory: None,
            log: None,
        }
    }

    #[test]
    fn a_table_fits_into_the_terminal() {
        let command = "python train.py --config configs/large.yaml --lr 1e-3";
        let rows = [
            Row {
                gpus: vec![0, 1],
                command: command.split(' ').map(str::to_owned).collect(),
                ..row(9, State::Done)
            },
            Row {
                exit_code: Some(1),
                command: vec!["sh".to_owned(), "-c".to_owned(), "a &&\n  b".to_owned()],
                note: Some("cannot start `sh`".to_owned()),
                ..row(10, State::Failed)
            },
        ];
        assert_eq!(
            render_pretty(&rows, Some(60), false),
            "\
┌─────┬────────────┬──────┬──────┬─────────────────────────┐
│ Job │ State      │ GPUs │ Time │ Command                 │
├─────┼────────────┼──────┼──────┼─────────────────────────┤
│ 9   │ done       │ 0,1  │      │ python trai…l --lr 1e-3 │
│ 10  │ failed (1) │      │      │ sh -c 'a && b'          │
│     │            │      │      │ cannot start `sh`       │
└─────┴────────────┴──────┴──────┴─────────────────────────┘"
        );
        // Without a terminal, nothing is cut.
        assert!(render_pretty(&rows, None, false).contains(command));
    }

    #[test]
    fn color_does_not_change_the_layout() {
        let rows = [Row {
            note: Some("behind job 1".to_owned()),
            ..row(2, State::Running)
        }];
        let plain = render_pretty(&rows, Some(80), false);
        let colored = render_pretty(&rows, Some(80), true);
        assert_ne!(plain, colored);
        let mut stripped = colored;
        while let Some(start) = stripped.find('\u{1b}') {
            let end = stripped[start..].find('m').unwrap_or(0);
            stripped.replace_range(start..=start + end, "");
        }
        assert_eq!(plain, stripped);
    }

    #[test]
    fn fit_counts_columns_instead_of_characters() {
        assert_eq!(fit("short", 5), "short");
        assert_eq!(fit("a  b\n\tc", 5), "a b c");
        assert_eq!(fit("abcdefgh", 5), "ab…gh");
        assert_eq!(fit("训练模型训练", 12), "训练模型训练");
        assert_eq!(fit("训练模型训练", 11), "训练…训练");
    }

    #[test]
    fn only_the_closest_jobs_are_shown() {
        let mut rows = (0..15)
            .map(|id| Row {
                // The first job has ended last.
                ended: Some(100 - u64::from(id)),
                ..row(id, State::Done)
            })
            .collect::<Vec<_>>();
        rows.push(row(20, State::Running));
        rows.extend((30..42).map(|id| Row {
            // The last job goes first.
            priority: i32::from(id == 41),
            ..row(id, State::Waiting)
        }));
        assert_eq!(
            distant(&rows).into_iter().collect::<Vec<_>>(),
            [10, 11, 12, 13, 14, 39, 40]
        );
    }
}
