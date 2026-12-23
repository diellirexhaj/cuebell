//! What to wait for. The same struct is the command line, the MCP arguments and the message to the service.

use std::{
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use anyhow::{Result, bail};
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// Nobody should wait forever by accident, so a cue without a time limit gets this one.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// One or more conditions. The first one that comes true rings the bell.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, clap::Args)]
#[serde(deny_unknown_fields, default)]
pub struct Cue {
    /// Short label that comes back with the event
    #[arg(long)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// Log file to follow. It may not exist yet
    #[arg(long, value_name = "FILE", help_heading = "Log")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<PathBuf>,
    /// Ring when a line matches this regular expression
    #[arg(long = "match", value_name = "REGEX", help_heading = "Log")]
    #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
    pub matches: Option<String>,
    /// Ring as a failure when a line matches this regular expression
    #[arg(long, value_name = "REGEX", help_heading = "Log")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fail: Option<String>,
    /// Ring as a failure when the log has not grown for this long, for example 90s
    #[arg(long, value_name = "TIME", help_heading = "Log")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quiet: Option<Span>,
    /// Read the log from its start, or only what is written from now on
    #[arg(long, value_enum, default_value_t, help_heading = "Log")]
    pub from: From,

    /// Ring when the process with this id ends
    #[arg(long, help_heading = "Process")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Ring when every running process with this name has ended
    #[arg(long, value_name = "NAME", help_heading = "Process")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,

    /// Local TCP port to watch
    #[arg(long, help_heading = "Port")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Ring when a program listens on the port, or when nobody does any more
    #[arg(long, value_enum, default_value_t, help_heading = "Port")]
    pub port_state: PortState,

    /// File to watch. The last part may contain * and ?
    #[arg(long, value_name = "FILE", help_heading = "File")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    /// ready: it exists and nobody writes to it. changed: the same, but only for a new version. gone: deleted
    #[arg(long, value_enum, default_value_t, help_heading = "File")]
    pub file_state: FileState,

    /// Ring when a window title matches this regular expression (Windows only)
    #[arg(long, value_name = "REGEX", help_heading = "Window")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    /// Ring when such a window opens, or when none is left
    #[arg(long, value_enum, default_value_t, help_heading = "Window")]
    pub window_state: WindowState,

    /// Give up after this long, for example 30s, 10m or 2h. "never" waits without a limit [default: 1h]
    #[arg(long, value_name = "TIME")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<Span>,
}

macro_rules! choice {
    ($name:ident { $first:ident, $($rest:ident),* }) => {
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
        #[serde(rename_all = "lowercase")]
        pub enum $name { #[default] $first, $($rest),* }
    };
}
choice!(From { Start, Now });
choice!(PortState { Open, Closed });
choice!(FileState { Ready, Changed, Gone });
choice!(WindowState { Open, Closed });

impl Cue {
    /// Checks the cue and makes its paths absolute, so that the service can use them from another folder.
    pub fn prepare(mut self) -> Result<Self> {
        let log_rule = self.matches.is_some() || self.fail.is_some() || self.quiet.is_some();
        if self.log.is_some() && !log_rule {
            bail!("log needs match, fail or quiet, to know which line you are waiting for");
        }
        if self.log.is_none() && (log_rule || self.from != From::Start) {
            bail!("match, fail, quiet and from belong to a log: name the log file too");
        }
        if self.log.is_none()
            && self.pid.is_none()
            && self.process.is_none()
            && self.port.is_none()
            && self.file.is_none()
            && self.window.is_none()
        {
            bail!("nothing to wait for: give at least one of log, pid, process, port, file or window");
        }
        if self.pid == Some(0) || self.port == Some(0) {
            bail!("pid and port must be larger than 0");
        }
        if self.window.is_some() && !cfg!(windows) {
            bail!("watching windows works on Windows only for now");
        }
        for (what, pattern) in [("match", &self.matches), ("fail", &self.fail), ("window", &self.window)] {
            if let Some(pattern) = pattern {
                check_pattern(what, pattern)?;
            }
        }
        if self.quiet.is_some_and(|q| q.get().is_none_or(|q| q.is_zero())) {
            bail!("quiet needs a time, for example 90s");
        }
        for path in [&mut self.log, &mut self.file].into_iter().flatten() {
            *path = absolute(path)?;
        }
        Ok(self)
    }

    /// `None` means no limit.
    pub fn limit(&self) -> Option<Duration> {
        self.timeout.map_or(Some(DEFAULT_TIMEOUT), |t| t.get())
    }

    /// One line for people and agents.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(log) = &self.log {
            let log = log.display();
            if let Some(m) = &self.matches {
                parts.push(format!("a line in {log} matches /{m}/"));
            }
            if let Some(f) = &self.fail {
                parts.push(format!("a line in {log} matches /{f}/ (failure)"));
            }
            if let Some(q) = &self.quiet {
                parts.push(format!("{log} is silent for {q} (failure)"));
            }
        }
        if let Some(pid) = self.pid {
            parts.push(format!("process {pid} ends"));
        }
        if let Some(name) = &self.process {
            parts.push(format!("every {name} process has ended"));
        }
        if let Some(port) = self.port {
            parts.push(match self.port_state {
                PortState::Open => format!("port {port} opens"),
                PortState::Closed => format!("port {port} closes"),
            });
        }
        if let Some(file) = &self.file {
            let file = file.display();
            parts.push(match self.file_state {
                FileState::Ready => format!("{file} is finished"),
                FileState::Changed => format!("{file} has a new version"),
                FileState::Gone => format!("{file} is gone"),
            });
        }
        if let Some(title) = &self.window {
            parts.push(match self.window_state {
                WindowState::Open => format!("a window titled /{title}/ opens"),
                WindowState::Closed => format!("no window titled /{title}/ is left"),
            });
        }
        parts.join(", or ")
    }

    /// Things that are allowed but often a typing mistake.
    pub fn warnings(&self) -> Vec<String> {
        let mut found = Vec::new();
        if let Some(log) = self.log.as_ref().filter(|p| !p.exists()) {
            found.push(format!("{} does not exist yet", log.display()));
        }
        if let Some(dir) = self.file.as_ref().and_then(|p| p.parent()).filter(|p| !p.exists()) {
            found.push(format!("the folder {} does not exist yet", dir.display()));
        }
        found
    }
}

fn check_pattern(what: &str, pattern: &str) -> Result<()> {
    // Git Bash rewrites arguments that start with a slash into Windows paths before a program sees them.
    if cfg!(windows) && pattern.starts_with("C:/Program Files/Git/") {
        bail!(
            "Git Bash turned the {what} pattern into the path {pattern}. Write [/] instead of the first /, or set MSYS_NO_PATHCONV=1"
        );
    }
    match Regex::new(pattern) {
        Ok(regex) if regex.is_match("") => {
            bail!("the {what} pattern /{pattern}/ matches everything, also an empty line")
        }
        Ok(_) => Ok(()),
        Err(error) => bail!("the {what} pattern is not a valid regular expression: {error}"),
    }
}

fn absolute(path: &Path) -> Result<PathBuf> {
    let text = path.to_string_lossy();
    if text.is_empty() {
        bail!("the path is empty");
    }
    let mut path = path.to_path_buf();
    if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\"))
        && let Some(home) = std::env::home_dir()
    {
        path = home.join(rest);
    } else if cfg!(windows)
        && let Some(found) = from_git_bash(&text)
    {
        path = found;
    }
    let path = std::path::absolute(path)?;
    // Opening \\server\share sends the user's login to that server, and a cue can come from an agent
    // that read the path somewhere.
    if cfg!(windows) {
        use std::path::{Component, Prefix};
        if let Some(Component::Prefix(prefix)) = path.components().next()
            && !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        {
            bail!("{} is not on a local drive", path.display());
        }
    }
    Ok(path)
}

/// `/c/Users/me` and `/tmp/x` are what agents see in Git Bash.
fn from_git_bash(text: &str) -> Option<PathBuf> {
    if let Some(rest) = text.strip_prefix("/tmp/") {
        return Some(std::env::temp_dir().join(rest));
    }
    let mut chars = text.strip_prefix('/')?.chars();
    let drive = chars.next().filter(char::is_ascii_alphabetic)?;
    let rest = chars.as_str();
    let drive = drive.to_ascii_uppercase();
    (rest.is_empty() || rest.starts_with('/'))
        .then(|| PathBuf::from(format!("{drive}:{}", if rest.is_empty() { "/" } else { rest })))
}

/// A length of time, written as `500ms`, `90s`, `10m`, `2h`, a number of seconds, or `never`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span(Option<Duration>);

impl Span {
    pub const fn new(duration: Duration) -> Self {
        Self(Some(duration))
    }
    pub const fn get(self) -> Option<Duration> {
        self.0
    }
}

impl FromStr for Span {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let text = text.trim();
        if text == "never" {
            return Ok(Self(None));
        }
        let digits = text.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(text.len());
        let (number, unit) = text.split_at(digits);
        let factor = match unit.trim() {
            "ms" => 0.001,
            "" | "s" | "sec" => 1.0,
            "m" | "min" => 60.0,
            "h" => 3600.0,
            _ => bail!("{text:?} is not a time. Examples: 500ms, 90s, 10m, 2h, never"),
        };
        let Ok(number) = number.parse::<f64>() else {
            bail!("{text:?} is not a time. Examples: 500ms, 90s, 10m, 2h, never");
        };
        let seconds = number * factor;
        if seconds > 366.0 * 86400.0 {
            bail!("{text} is longer than a year. Use never");
        }
        Ok(Self(Some(Duration::from_secs_f64(seconds))))
    }
}

impl fmt::Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            None => f.write_str("never"),
            Some(d) if d.subsec_millis() != 0 => write!(f, "{}ms", d.as_millis()),
            Some(d) => write!(f, "{}s", d.as_secs()),
        }
    }
}

impl Serialize for Span {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Span {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Number(f64),
            Text(String),
        }
        let text = match Raw::deserialize(deserializer)? {
            Raw::Number(seconds) => seconds.to_string(),
            Raw::Text(text) => text,
        };
        text.parse().map_err(de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(json: &str) -> Result<Cue> {
        serde_json::from_str::<Cue>(json)?.prepare()
    }

    #[test]
    fn times() {
        let secs = |t: &str| t.parse::<Span>().unwrap().get().map(|d| d.as_millis());
        assert_eq!(secs("500ms"), Some(500));
        assert_eq!(secs("90"), Some(90_000));
        assert_eq!(secs("1.5m"), Some(90_000));
        assert_eq!(secs("2h"), Some(7_200_000));
        assert_eq!(secs("never"), None);
        for bad in ["", "soon", "10 parsecs", "-5s", "1.2.3s", "99999999999h", "NaN"] {
            assert!(bad.parse::<Span>().is_err(), "{bad}");
        }
        for text in ["500ms", "90s", "never"] {
            assert_eq!(text.parse::<Span>().unwrap().to_string(), text);
        }
    }

    #[test]
    fn refuses_cues_that_can_never_ring() {
        for bad in [
            "{}",
            r#"{"log":"a.log"}"#,
            r#"{"match":"x"}"#,
            r#"{"port":0}"#,
            r#"{"pid":0}"#,
            r#"{"log":"a.log","match":"("}"#,
            r#"{"log":"a.log","match":".*"}"#,
            r#"{"log":"a.log","quiet":"never"}"#,
            r#"{"port":80,"timeout":"soon"}"#,
            r#"{"port":80,"typo":1}"#,
            r#"{"file":""}"#,
        ] {
            assert!(cue(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn numbers_and_text_are_times() {
        assert_eq!(cue(r#"{"port":80,"timeout":5}"#).unwrap().limit(), Some(Duration::from_secs(5)));
        assert_eq!(cue(r#"{"port":80,"timeout":"never"}"#).unwrap().limit(), None);
        assert_eq!(cue(r#"{"port":80}"#).unwrap().limit(), Some(DEFAULT_TIMEOUT));
    }

    #[test]
    fn survives_the_trip_to_the_service() {
        let before =
            cue(r#"{"name":"x","log":"a.log","match":"ok","quiet":"90s","port":80,"port_state":"closed"}"#)
                .unwrap();
        let after: Cue = serde_json::from_str(&serde_json::to_string(&before).unwrap()).unwrap();
        assert_eq!(before, after);
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths() {
        let path = |p: &str| absolute(Path::new(p));
        assert_eq!(path("/c/Users/me/a.log").unwrap(), Path::new(r"C:\Users\me\a.log"));
        assert_eq!(path("/tmp/a.log").unwrap(), std::env::temp_dir().join("a.log"));
        assert!(path(r"\\server\share\a.log").is_err());
        assert!(path("//server/share/a.log").is_err());
        assert!(path(r"\\?\UNC\server\share\a.log").is_err());
        assert!(path(r"\\.\pipe\x").is_err());
        assert!(path("a.log").unwrap().is_absolute());
    }
}
