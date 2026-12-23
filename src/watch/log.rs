//! Follows a log file like `tail -F`.
//!
//! Windows reports a write to an open file only when it feels like it, often not before the file is closed.
//! So this asks the open file for its length ten times a second, which costs next to nothing and never misses.

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use regex::Regex;
use tokio::sync::mpsc::Sender;

use super::short;
use crate::{cue::From, event::Event};

const TICK: Duration = Duration::from_millis(100);
/// A line without an end, such as `Password:`, counts after this pause.
const PARTIAL: Duration = Duration::from_millis(300);
const LINE_LIMIT: usize = 64 * 1024;
const SHOWN: usize = 500;

pub struct Rules {
    pub matches: Option<Regex>,
    pub fail: Option<Regex>,
    pub quiet: Option<Duration>,
}

impl Rules {
    /// A failure wins when a line matches both.
    fn check(&self, line: &str) -> Option<(&'static str, bool)> {
        if self.fail.as_ref().is_some_and(|r| r.is_match(line)) {
            Some(("log.failed", false))
        } else if self.matches.as_ref().is_some_and(|r| r.is_match(line)) {
            Some(("log.matched", true))
        } else {
            None
        }
    }
}

struct Tail {
    file: File,
    id: Option<(u64, u64)>,
    read: u64,
    /// Everything before this was there when the watch began
    old: u64,
    lines: Lines,
}

impl Tail {
    fn open(path: &Path, from: From, first: bool) -> Option<Self> {
        let mut file = File::open(path).ok()?;
        let len = file.metadata().ok().filter(|m| m.is_file())?.len();
        let mut bom = [0; 3];
        let n = file.read(&mut bom).ok()?;
        let (encoding, skip) = Encoding::detect(&bom[..n]);
        let old = if first { len } else { 0 };
        let mut start = if first && from == From::Now { len.max(skip) } else { skip };
        if encoding != Encoding::Utf8 {
            start -= start % 2;
        }
        file.seek(SeekFrom::Start(start)).ok()?;
        Some(Self { id: id(&file), file, read: start, old, lines: Lines::new(encoding) })
    }
}

pub async fn follow(path: PathBuf, rules: Rules, from: From, tx: Sender<Event>) {
    let mut tail = Tail::open(&path, from, true);
    let mut buffer = vec![0; 64 * 1024];
    let mut grew = Instant::now();
    let mut silent = false;
    let mut looked = Instant::now();
    let mut ticks = tokio::time::interval(TICK);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        ticks.tick().await;
        if let Some(t) = &mut tail {
            if t.file.metadata().is_ok_and(|m| m.len() < t.read) {
                // The program cut the file and starts over
                let _ = t.file.seek(SeekFrom::Start(0));
                (t.read, t.old) = (0, 0);
                t.lines.clear();
            }
            loop {
                // Stop at the end of the old part, so that `already` is right for every line
                let old = t.old.saturating_sub(t.read) as usize;
                let room = if old == 0 { buffer.len() } else { old.min(buffer.len()) };
                let n = match t.file.read(&mut buffer[..room]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let already = old > 0;
                t.read += n as u64;
                (grew, silent) = (Instant::now(), false);
                for line in t.lines.push(&buffer[..n]) {
                    if report(&rules, &line, &path, already, &tx).await.is_err() {
                        return;
                    }
                }
                tokio::task::yield_now().await;
            }
            if grew.elapsed() >= PARTIAL
                && let Some(line) = t.lines.partial()
            {
                match report(&rules, &line, &path, t.read <= t.old, &tx).await {
                    Ok(told) => t.lines.told = told,
                    Err(Closed) => return,
                }
            }
        }
        // Once a second: is this still the file at that path, or did the program start a new one?
        if tail.is_none() || looked.elapsed() >= Duration::from_secs(1) {
            looked = Instant::now();
            let changed = tail.as_ref().is_none_or(|t| File::open(&path).is_ok_and(|f| id(&f) != t.id));
            if changed && let Some(new) = Tail::open(&path, From::Start, false) {
                tail = Some(new);
            }
        }
        if let Some(limit) = rules.quiet
            && !silent
            && grew.elapsed() >= limit
        {
            silent = true;
            let text = match &tail {
                Some(_) => format!("{} has been silent for {}", path.display(), short(limit)),
                None => format!("{} has not appeared for {}", path.display(), short(limit)),
            };
            let event = Event::new("log.quiet", false, text).with("log", path.to_string_lossy());
            if tx.send(event).await.is_err() {
                return;
            }
        }
    }
}

/// Nobody listens any more.
struct Closed;

/// Says whether the line was worth an event.
async fn report(
    rules: &Rules,
    line: &str,
    path: &Path,
    already: bool,
    tx: &Sender<Event>,
) -> Result<bool, Closed> {
    let Some((kind, ok)) = rules.check(line) else { return Ok(false) };
    let mut shown: String = line.trim().chars().take(SHOWN).collect();
    if shown.len() < line.trim().len() {
        shown.push('…');
    }
    let event = Event::new(kind, ok, format!("log line: {shown}"))
        .already(already)
        .with("log", path.to_string_lossy())
        .with("line", shown);
    tx.send(event).await.map(|()| true).map_err(|_| Closed)
}

/// The end of a log, to explain a failure. Empty when the file cannot be read.
pub fn last_lines(path: &Path, count: usize, width: usize) -> Vec<String> {
    let read = || -> std::io::Result<Vec<String>> {
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        let mut bom = [0; 3];
        let n = file.read(&mut bom)?;
        let (encoding, skip) = Encoding::detect(&bom[..n]);
        let mut lines = Lines::new(encoding);
        // An even distance, or UTF-16 would be read from the middle of a letter
        let from = skip.max(skip + (len.saturating_sub(skip + 32 * 1024) & !1));
        file.seek(SeekFrom::Start(from))?;
        let mut bytes = Vec::new();
        file.take(64 * 1024).read_to_end(&mut bytes)?;
        let mut all = lines.push(&bytes);
        all.extend(lines.partial());
        if from > skip && all.len() > 1 {
            all.remove(0); // begins in the middle
        }
        Ok(all)
    };
    let mut lines = read().unwrap_or_default();
    lines.retain(|l| !l.trim().is_empty());
    lines.drain(..lines.len().saturating_sub(count));
    lines.iter().map(|l| l.trim_end().chars().take(width).collect()).collect()
}

#[derive(Clone, Copy, PartialEq)]
enum Encoding {
    Utf8,
    /// What `>` writes in Windows PowerShell
    Utf16Le,
    Utf16Be,
}

impl Encoding {
    fn detect(start: &[u8]) -> (Self, u64) {
        match start {
            [0xEF, 0xBB, 0xBF, ..] => (Self::Utf8, 3),
            [0xFF, 0xFE, ..] => (Self::Utf16Le, 2),
            [0xFE, 0xFF, ..] => (Self::Utf16Be, 2),
            _ => (Self::Utf8, 0),
        }
    }
}

/// Cuts bytes into lines. A carriage return ends a line too, because progress bars use it.
struct Lines {
    encoding: Encoding,
    rest: Vec<u8>,
    /// How much of the unfinished line was looked at already
    looked: usize,
    /// The unfinished line rang the bell already
    told: bool,
}

impl Lines {
    fn new(encoding: Encoding) -> Self {
        Self { encoding, rest: Vec::new(), looked: 0, told: false }
    }

    fn clear(&mut self) {
        self.rest.clear();
        (self.looked, self.told) = (0, false);
    }

    fn width(&self) -> usize {
        if self.encoding == Encoding::Utf8 { 1 } else { 2 }
    }

    fn unit(&self, bytes: &[u8]) -> u16 {
        match self.encoding {
            Encoding::Utf8 => bytes[0].into(),
            Encoding::Utf16Le => u16::from_le_bytes([bytes[0], bytes[1]]),
            Encoding::Utf16Be => u16::from_be_bytes([bytes[0], bytes[1]]),
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        let width = self.width();
        // Only the new bytes can contain the end of a line
        let mut at = self.rest.len() - self.rest.len() % width;
        self.rest.extend_from_slice(bytes);
        let mut lines = Vec::new();
        let mut start = 0;
        while at + width <= self.rest.len() {
            let unit = self.unit(&self.rest[at..]);
            let end = unit == u16::from(b'\n') || unit == u16::from(b'\r');
            if end || at - start >= LINE_LIMIT {
                let stop = if end { at } else { at + width };
                if stop > start && !std::mem::take(&mut self.told) {
                    lines.push(self.text(&self.rest[start..stop]));
                }
                start = at + width;
            }
            at += width;
        }
        if start > 0 {
            self.rest.drain(..start);
            self.looked = 0;
        }
        lines
    }

    /// The unfinished line, if it grew since the last look.
    fn partial(&mut self) -> Option<String> {
        if self.told || self.rest.len() < self.width() || self.rest.len() == self.looked {
            return None;
        }
        self.looked = self.rest.len();
        Some(self.text(&self.rest))
    }

    fn text(&self, bytes: &[u8]) -> String {
        let text = match self.encoding {
            Encoding::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
            _ => {
                let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|b| self.unit(b)).collect();
                String::from_utf16_lossy(&units)
            }
        };
        without_colours(&text)
    }
}

/// Removes terminal codes, so that `ready in \x1b[1m320` matches `ready in 3`.
fn without_colours(text: &str) -> String {
    if !text.contains('\x1b') {
        return text.into();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(unix)]
fn id(file: &File) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    file.metadata().ok().map(|m| (m.dev(), m.ino()))
}

#[cfg(windows)]
fn id(file: &File) -> Option<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};
    // SAFETY: the handle is open as long as `file`, and the struct is plain data.
    unsafe {
        let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        (GetFileInformationByHandle(file.as_raw_handle().cast(), &mut info) != 0).then(|| {
            (
                info.dwVolumeSerialNumber.into(),
                (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(encoding: Encoding, chunks: &[&[u8]]) -> Vec<String> {
        let mut l = Lines::new(encoding);
        chunks.iter().flat_map(|c| l.push(c)).collect()
    }

    #[test]
    fn cuts_lines_wherever_the_chunks_end() {
        assert_eq!(lines(Encoding::Utf8, &[b"one\ntw", b"o\r", b"\nthree"]), ["one", "two"]);
        assert_eq!(lines(Encoding::Utf8, &[b"10%\r50%\r", b"100%\n"]), ["10%", "50%", "100%"]);
        let utf16: Vec<u8> = "grün\r\nready\r\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
        for cut in 0..utf16.len() {
            assert_eq!(lines(Encoding::Utf16Le, &[&utf16[..cut], &utf16[cut..]]), ["grün", "ready"], "{cut}");
        }
        let utf8 = "grün\nready\n".as_bytes();
        for cut in 0..utf8.len() {
            assert_eq!(lines(Encoding::Utf8, &[&utf8[..cut], &utf8[cut..]]), ["grün", "ready"], "{cut}");
        }
    }

    #[test]
    fn an_unfinished_line_rings_once() {
        let mut l = Lines::new(Encoding::Utf8);
        assert!(l.push(b"Password:").is_empty());
        assert_eq!(l.partial().as_deref(), Some("Password:"));
        assert_eq!(l.partial(), None);
        l.told = true;
        assert_eq!(l.push(b" ok\nnext\n"), ["next"]);
        assert!(l.push(b"Building").is_empty());
        assert_eq!(l.partial().as_deref(), Some("Building"));
        assert_eq!(l.push(b" done\n"), ["Building done"], "it did not ring yet, so the whole line counts");
    }

    #[test]
    fn a_line_without_an_end_does_not_fill_the_memory() {
        let mut l = Lines::new(Encoding::Utf8);
        for _ in 0..100 {
            l.push(&[b'x'; 64 * 1024]);
        }
        assert!(l.rest.len() <= 2 * LINE_LIMIT, "{}", l.rest.len());
    }

    #[test]
    fn the_end_of_a_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        assert!(last_lines(&path, 3, 9).is_empty());
        std::fs::write(&path, "one\r\n\n\x1b[31mtwo\x1b[0m\nthree is long\nfour").unwrap();
        assert_eq!(last_lines(&path, 3, 9), ["two", "three is ", "four"]);

        let text: String = (0..9000).map(|i| format!("line {i} ä\n")).collect();
        std::fs::write(&path, &text).unwrap();
        assert_eq!(last_lines(&path, 2, 99), ["line 8998 ä", "line 8999 ä"]);
        let wide = std::iter::once(0xFEFF).chain(text.encode_utf16()).flat_map(u16::to_le_bytes);
        std::fs::write(&path, wide.collect::<Vec<u8>>()).unwrap();
        assert_eq!(last_lines(&path, 2, 99), ["line 8998 ä", "line 8999 ä"]);
        assert!(last_lines(&path, 99999, 99).iter().all(|l| l.starts_with("line ") && l.ends_with('ä')));
    }

    #[test]
    fn colours() {
        assert_eq!(without_colours("ready in \x1b[1;32m320\x1b[22m ms"), "ready in 320 ms");
        assert_eq!(without_colours("\x1b]8;;http://x\x1b\\link\x1b]8;;\x07 ok"), "link ok");
        assert_eq!(without_colours("cut \x1b["), "cut ");
    }
}
