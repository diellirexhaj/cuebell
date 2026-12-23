//! Runs the conditions of a cue side by side and reports the ones that come true.

mod file;
mod log;
mod port;
mod process;
#[cfg(windows)]
mod window;

use std::{path::PathBuf, time::Duration};

use anyhow::Result;
use regex::Regex;
use tokio::{sync::mpsc, task::JoinSet};

pub use log::last_lines;
pub use port::listener;

use crate::{cue::Cue, event::Event};

/// The running conditions of one cue. Dropping it stops them.
pub struct Watch {
    events: mpsc::Receiver<Event>,
    name: Option<String>,
    log: Option<PathBuf>,
    /// A log or a file can still come true just after the process ended
    last_word: Option<Duration>,
    /// There is something better to wait for than the end of the process
    goal: bool,
    held: Option<Event>,
    _tasks: JoinSet<()>,
}

impl Watch {
    /// Has to be called inside a Tokio runtime. The cue must have gone through [`Cue::prepare`].
    pub fn start(cue: &Cue) -> Result<Self> {
        let (tx, events) = mpsc::channel(64);
        let mut tasks = JoinSet::new();
        let regex = |p: &Option<String>| p.as_deref().map(Regex::new).transpose();

        if let Some(path) = &cue.log {
            let rules = log::Rules {
                matches: regex(&cue.matches)?,
                fail: regex(&cue.fail)?,
                quiet: cue.quiet.and_then(|q| q.get()),
            };
            tasks.spawn(log::follow(path.clone(), rules, cue.from, tx.clone()));
        }
        if let Some(pid) = cue.pid {
            tasks.spawn(process::ended(pid, tx.clone()));
        }
        if let Some(name) = &cue.process {
            tasks.spawn(process::all_ended(name.clone(), tx.clone()));
        }
        if let Some(port) = cue.port {
            tasks.spawn(port::state(port, cue.port_state, tx.clone()));
        }
        if let Some(path) = &cue.file {
            tasks.spawn(file::state(path.clone(), cue.file_state, tx.clone()));
        }
        #[cfg(windows)]
        if let Some(title) = regex(&cue.window)? {
            tasks.spawn(window::state(title, cue.window_state, tx.clone()));
        }
        if let Some(limit) = cue.limit() {
            let what = cue.describe();
            tasks.spawn(async move {
                tokio::time::sleep(limit).await;
                let text = format!("gave up after {}, still waiting for: {what}", short(limit));
                let _ = tx.send(Event::new("timeout", false, text)).await;
            });
        }
        // Long enough to read the log to its end once more, or to see that a file stays the same
        let last_word = match (&cue.file, cue.matches.is_some() || cue.fail.is_some()) {
            (Some(_), _) => Some(Duration::from_millis(2000)),
            (None, true) => Some(Duration::from_millis(600)),
            _ => None,
        };
        let goal = cue.matches.is_some() || cue.port.is_some() || cue.file.is_some() || cue.window.is_some();
        Ok(Self {
            events,
            name: cue.name.clone(),
            log: cue.log.clone(),
            last_word,
            goal,
            held: None,
            _tasks: tasks,
        })
    }

    /// The next event. `None` when no condition can come true any more.
    pub async fn next(&mut self) -> Option<Event> {
        let mut event = match self.held.take() {
            Some(event) => event,
            None => self.events.recv().await?,
        };
        // A program that prints an error and ends does both at once, and the reason is worth more than the end
        if event.kind == "process.ended" {
            if let Some(wait) = self.last_word
                && let Ok(Some(late)) = tokio::time::timeout(wait, self.events.recv()).await
            {
                self.held = Some(event);
                event = late;
            } else if self.goal {
                event.ok = false;
                event.text += ", and what you waited for did not happen";
            }
        }
        // The reason is usually there, and it saves the agent from looking for it
        if let Some(log) = self.log.as_ref().filter(|_| !event.ok) {
            let lines = last_lines(log, 10, 200);
            if !lines.is_empty() {
                event = event.with("last_lines", lines);
            }
        }
        event.name.clone_from(&self.name);
        Some(event)
    }
}

/// Waits for the first condition of a cue that comes true.
pub async fn first(cue: &Cue) -> Result<Event> {
    let mut watch = Watch::start(cue)?;
    Ok(watch.next().await.unwrap_or_else(|| Event::new("watch.lost", false, "the watch stopped by itself")))
}

pub(crate) fn short(d: Duration) -> String {
    match d.as_secs_f64() {
        s if s < 10.0 => format!("{s:.1} s"),
        s if s < 120.0 => format!("{s:.0} s"),
        s if s < 7200.0 => format!("{:.0} min", s / 60.0),
        s => format!("{:.1} h", s / 3600.0),
    }
}
