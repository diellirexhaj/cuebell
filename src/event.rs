//! What happened.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The result of one condition that came true.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// For example `log.matched` or `process.ended`
    pub kind: String,
    /// False for failures, time limits and processes that ended with an error
    pub ok: bool,
    /// It was already true when the watch began, so it may be from an earlier run
    #[serde(default)]
    pub already: bool,
    /// Label from the cue
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// One sentence
    pub text: String,
    /// UTC, RFC 3339
    pub time: String,
    #[serde(default)]
    pub detail: Map<String, Value>,
}

impl Event {
    pub fn new(kind: &str, ok: bool, text: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            ok,
            already: false,
            name: None,
            text: text.into(),
            time: now(),
            detail: Map::new(),
        }
    }

    pub fn already(mut self, already: bool) -> Self {
        self.already = already;
        self
    }

    pub fn with(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.detail.insert(key.into(), value.into());
        self
    }

    /// The sentence for people and agents.
    pub fn line(&self) -> String {
        let name = self.name.as_ref().map(|n| format!("{n}: ")).unwrap_or_default();
        let already = if self.already { " (already so when the watch began)" } else { "" };
        format!("{name}{}{already}", self.text)
    }

    /// The sentence, and after a failure the end of the log.
    pub fn full(&self) -> String {
        let lines = self.detail.get("last_lines").and_then(Value::as_array);
        let lines: Vec<&str> = lines.into_iter().flatten().filter_map(Value::as_str).collect();
        if lines.is_empty() {
            return self.line();
        }
        format!("{}\nlast lines:\n{}", self.line(), lines.join("\n"))
    }
}

pub fn now() -> String {
    rfc3339(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64)
}

fn rfc3339(millis: u64) -> String {
    let (days, rest) = (millis / 86_400_000, millis % 86_400_000);
    // Howard Hinnant's days-to-date method, for dates after 1970
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    let (h, m, s, ms) = (rest / 3_600_000, rest / 60_000 % 60, rest / 1000 % 60, rest % 1000);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{ms:03}Z")
}

#[cfg(test)]
mod tests {
    use super::rfc3339;

    #[test]
    fn dates() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(rfc3339(1_798_761_599_999), "2026-12-31T23:59:59.999Z");
        assert_eq!(rfc3339(1_798_761_600_000), "2027-01-01T00:00:00.000Z");
    }
}
