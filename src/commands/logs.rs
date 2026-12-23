//! Shows the output of background jobs.

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write, stdout},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};

use super::{Exit, notice, status};
use crate::{
    options::cli::Log,
    queue::{Entry, Queue, State},
};

/// How often to look for new output.
const INTERVAL: Duration = Duration::from_millis(100);

/// How long a new job can take to start before it is worth a message.
const PATIENCE: Duration = Duration::from_secs(1);

/// How much to read at once when looking for the last lines.
const CHUNK: u64 = 64 * 1024;

impl Log {
    pub fn execute(&self) -> Result<Exit> {
        let queue = Queue::find()?;
        let entry = self.entry(&queue)?;
        let id = entry.record.id;
        let Some(path) = entry.log.clone() else {
            bail!("job {id} was started with `gq run`, so its output went to that terminal");
        };
        let context = || format!("cannot print the log of job {id}, {}", path.display());
        let mut log = File::open(&path).with_context(context)?;
        if let Some(lines) = self.lines {
            seek_last(&mut log, lines).with_context(context)?;
        }
        let printed = if self.follow {
            follow(&queue, id, &mut log)
        } else {
            if entry.state == State::Waiting {
                notice!("{}", status::sentence(&queue, &entry));
            }
            io::copy(&mut log, &mut stdout()).and_then(|_| stdout().flush())
        };
        match printed {
            // The reader has seen enough, as in `gq log | head`.
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {}
            result => result.with_context(context)?,
        }
        Ok(Exit::OK)
    }

    /// The given job, or else the newest one with a log.
    fn entry(&self, queue: &Queue) -> Result<Entry> {
        if let Some(id) = self.job {
            return queue
                .get(id)?
                .with_context(|| format!("there is no job {id}"));
        }
        let mut jobs = queue.all()?;
        jobs.retain(|entry| entry.log.is_some());
        jobs.pop()
            .context("there are no background jobs; `gq add -- COMMAND` adds one")
    }
}

/// Prints what is in `log` and what the job `id` adds to it until it ends.
fn follow(queue: &Queue, id: u32, log: &mut File) -> io::Result<()> {
    let describe = || match queue.get(id) {
        Ok(Some(entry)) => notice!("{}", status::sentence(queue, &entry)),
        _ => notice!("job {id} is gone"),
    };
    let start = Instant::now();
    let mut waits = true;
    let mut told = false;
    loop {
        // Look before reading: the job can write until the moment it ends.
        let alive = queue.is_alive(id);
        waits = waits && queue.is_waiting(id);
        if alive && waits != told && (told || start.elapsed() >= PATIENCE) {
            describe();
            told = waits;
        }
        io::copy(log, &mut stdout())?;
        stdout().flush()?;
        if !alive {
            describe();
            return Ok(());
        }
        thread::sleep(INTERVAL);
    }
}

/// Moves to the start of the last `lines` lines of `file`.
fn seek_last(file: &mut File, lines: usize) -> io::Result<()> {
    let size = file.seek(SeekFrom::End(0))?;
    // The last byte belongs to the last line, even if it is a newline.
    let mut end = size.saturating_sub(1);
    let mut left = lines;
    let mut chunk = Vec::new();
    while end > 0 && left > 0 {
        let start = end.saturating_sub(CHUNK);
        file.seek(SeekFrom::Start(start))?;
        chunk.clear();
        file.take(end - start).read_to_end(&mut chunk)?;
        let bytes = (start..end).rev().zip(chunk.iter().rev());
        for (position, _) in bytes.filter(|(_, byte)| **byte == b'\n') {
            left -= 1;
            if left == 0 {
                file.seek(SeekFrom::Start(position + 1))?;
                return Ok(());
            }
        }
        end = start;
    }
    file.seek(SeekFrom::Start(if lines == 0 { size } else { 0 }))?;
    Ok(())
}
