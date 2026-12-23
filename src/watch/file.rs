//! Files that appear, get a new version or go away.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use tokio::sync::mpsc::Sender;

use crate::{cue::FileState, event::Event};

const TICK: Duration = Duration::from_millis(200);
/// Size and date have to stay the same for this long.
const SETTLE: Duration = Duration::from_millis(600);

type Stamp = (u64, Option<SystemTime>);

pub async fn state(path: PathBuf, wanted: FileState, tx: Sender<Event>) {
    let mut ticks = tokio::time::interval(TICK);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let start: HashMap<PathBuf, Stamp> = find(&path).into_iter().collect();
    // What was reported last, so that every version rings once
    let mut told = if wanted == FileState::Changed { start.clone() } else { HashMap::new() };
    let mut seen: HashMap<PathBuf, (Stamp, Instant)> = HashMap::new();
    let mut was_gone = false;
    let mut first = true;

    loop {
        ticks.tick().await;
        let files = find(&path);
        if wanted == FileState::Gone {
            if files.is_empty() && !was_gone {
                let event = Event::new("file.gone", true, format!("{} is gone", path.display()))
                    .already(first)
                    .with("file", path.to_string_lossy());
                if tx.send(event).await.is_err() {
                    return;
                }
            }
            was_gone = files.is_empty();
            first = false;
            continue;
        }

        seen.retain(|file, _| files.iter().any(|(f, _)| f == file));
        for (file, stamp) in files {
            if told.get(&file) == Some(&stamp) {
                continue;
            }
            let since = match seen.get(&file) {
                Some((old, since)) if *old == stamp => *since,
                _ => {
                    seen.insert(file.clone(), (stamp, Instant::now()));
                    continue;
                }
            };
            if since.elapsed() < SETTLE || being_written(&file) {
                continue;
            }
            let already = start.get(&file) == Some(&stamp);
            told.insert(file.clone(), stamp);
            let event =
                Event::new("file.ready", true, format!("{} is finished, {} bytes", file.display(), stamp.0))
                    .already(already)
                    .with("file", file.to_string_lossy())
                    .with("bytes", stamp.0);
            if tx.send(event).await.is_err() {
                return;
            }
        }
    }
}

/// The files a path means now. An empty file counts as not there yet.
fn find(path: &Path) -> Vec<(PathBuf, Stamp)> {
    let stamp = |m: fs::Metadata| (m.is_file() && m.len() > 0).then(|| (m.len(), m.modified().ok()));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if !name.contains(['*', '?']) {
        return fs::metadata(path).ok().and_then(stamp).map(|s| (path.into(), s)).into_iter().collect();
    }
    let Some(entries) = path.parent().and_then(|dir| fs::read_dir(dir).ok()) else { return Vec::new() };
    let pattern: Vec<char> = fold(&name);
    let mut files: Vec<_> = entries
        .flatten()
        .filter(|e| wildcard(&pattern, &fold(&e.file_name().to_string_lossy())))
        .filter_map(|e| Some((e.path(), stamp(fs::metadata(e.path()).ok()?)?)))
        .collect();
    files.sort();
    files
}

fn fold(name: &str) -> Vec<char> {
    if cfg!(windows) { name.to_lowercase().chars().collect() } else { name.chars().collect() }
}

fn wildcard(pattern: &[char], name: &[char]) -> bool {
    let (mut p, mut n) = (0, 0);
    let mut star = None;
    while n < name.len() {
        if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, n));
            p += 1;
        } else if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if let Some((sp, sn)) = star {
            star = Some((sp, sn + 1));
            p = sp + 1;
            n = sn + 1;
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

/// Windows says exactly whether somebody still has the file open for writing: opening it without
/// allowing writers fails then.
#[cfg(windows)]
fn being_written(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::{
        Foundation::ERROR_SHARING_VIOLATION,
        Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ},
    };
    fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(path)
        .is_err_and(|e| e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32))
}

/// Elsewhere only the pause counts.
#[cfg(not(windows))]
fn being_written(_: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcards() {
        let hit = |p: &str, n: &str| wildcard(&fold(p), &fold(n));
        for (p, n) in [
            ("*.mp4", "a.mp4"),
            ("*", "x"),
            ("a?c*", "abc"),
            ("*a*b*", "xxaxxbxx"),
            ("**", "x"),
            ("*.a.b", "x.a.a.b"),
        ] {
            assert!(hit(p, n), "{p} {n}");
        }
        for (p, n) in [("*.mp4", "a.mp3"), ("a?c", "ac"), ("*a*b", "ab.txt"), ("?", "")] {
            assert!(!hit(p, n), "{p} {n}");
        }
    }
}
