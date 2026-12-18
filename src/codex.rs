//! Codex — OpenAI's Codex CLI — and its rate limits.
//!
//! Signed in with ChatGPT, Codex has two windows, five hours and a week, and
//! the server reports both on every turn. Codex writes that report into the
//! session's rollout file, `$CODEX_HOME/sessions/YYYY/MM/DD/rollout-*.jsonl`,
//! as a `token_count` event:
//!
//! ```json
//! {"timestamp":"…","type":"event_msg","payload":{"type":"token_count",
//!  "rate_limits":{"limit_id":"codex","plan_type":"plus",
//!   "primary":{"used_percent":12.0,"window_minutes":300,"resets_at":1797579538},
//!   "secondary":{"used_percent":41.0,"window_minutes":10080,"resets_at":…}}}}
//! ```
//!
//! So Cota reads that, and asks no server anything: no token is read and no
//! host is contacted for Codex. The price is freshness — the numbers are as of
//! Codex's last turn on this machine. Two things keep that honest: a window
//! whose `resets_at` has passed is shown empty, which is what it is, and the
//! card says how old the reading is once that is worth saying.
//!
//! Rollout files get big (hundreds of MB for a long session), so only the tail
//! is read.

use crate::config::Config;
use crate::timefmt;
use crate::usage::{Limit, Severity, Source};
use serde::Deserialize;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use traykit::ldebug;

/// How far back from the end of a rollout to look. Codex reports limits on
/// every turn, so the last report is almost always in the last few KB; a turn
/// that dumped a large tool output can push it further.
const TAILS: [u64; 3] = [256 * 1024, 4 * 1024 * 1024, 32 * 1024 * 1024];

/// Day folders to look through for the newest rollout. A session keeps
/// writing to the file it started in, so a long-lived one can sit in an older
/// folder than today's; a fortnight covers any session still worth reading.
const DAYS: usize = 14;

/// Codex's limits, read from its own session log.
#[derive(Debug)]
pub struct Reading {
    pub limits: Vec<Limit>,
    /// "plus", "pro", … as the server names it.
    pub plan: Option<String>,
    /// When Codex wrote the report, epoch seconds.
    pub as_of: u64,
}

#[derive(Debug)]
pub enum CodexError {
    /// Rollouts exist but none carries a rate-limit report — an API-key
    /// sign-in, which has no windows, or a Codex that no longer writes them.
    NoReport,
    Unreadable(String),
}

impl std::fmt::Display for CodexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoReport => write!(f, "no limits yet \u{2014} run Codex once"),
            Self::Unreadable(_) => write!(f, "session log unreadable"),
        }
    }
}

impl CodexError {
    pub fn detail(&self) -> String {
        match self {
            Self::Unreadable(e) => format!("session log unreadable: {e}"),
            other => other.to_string(),
        }
    }
}

// ---------------------------------------------------------------------------
// Wire shapes. Every field optional; unknown fields ignored.
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct Line {
    timestamp: Option<String>,
    payload: Option<Payload>,
}

#[derive(Deserialize)]
struct Payload {
    rate_limits: Option<RawLimits>,
}

#[derive(Deserialize)]
struct RawLimits {
    primary: Option<RawWindow>,
    secondary: Option<RawWindow>,
    plan_type: Option<String>,
}

#[derive(Deserialize)]
struct RawWindow {
    used_percent: Option<f64>,
    window_minutes: Option<u64>,
    resets_at: Option<u64>,
}

// ---------------------------------------------------------------------------
// Fetch
// ---------------------------------------------------------------------------

/// `None` when Codex is switched off or has never run here.
pub fn fetch(cfg: &Config) -> Option<Result<Reading, CodexError>> {
    if !cfg.codex {
        return None;
    }
    let sessions = home()?.join("sessions");
    let file = newest_rollout(&sessions)?;
    ldebug!("codex rollout: {}", file.display());
    Some(read_rollout(&file, crate::util::now_unix()))
}

fn home() -> Option<PathBuf> {
    if let Some(h) = std::env::var_os("CODEX_HOME").filter(|h| !h.is_empty()) {
        return Some(PathBuf::from(h));
    }
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(|h| PathBuf::from(h).join(".codex"))
}

/// The rollout written to most recently, from the newest day folders.
fn newest_rollout(sessions: &Path) -> Option<PathBuf> {
    // sessions/YYYY/MM/DD: the names sort as dates, so the newest folders are
    // the last ones, without parsing a date.
    let mut days = Vec::new();
    for year in sorted_dirs(sessions).into_iter().rev() {
        for month in sorted_dirs(&year).into_iter().rev() {
            for day in sorted_dirs(&month).into_iter().rev() {
                days.push(day);
                if days.len() == DAYS {
                    break;
                }
            }
            if days.len() == DAYS {
                break;
            }
        }
        if days.len() == DAYS {
            break;
        }
    }

    let mut best: Option<(SystemTime, PathBuf)> = None;
    for day in days {
        let Ok(entries) = std::fs::read_dir(&day) else {
            continue;
        };
        for e in entries.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if !(name.starts_with("rollout-") && name.ends_with(".jsonl")) {
                continue;
            }
            let Ok(modified) = e.metadata().and_then(|m| m.modified()) else {
                continue;
            };
            if best.as_ref().is_none_or(|(t, _)| modified > *t) {
                best = Some((modified, e.path()));
            }
        }
    }
    best.map(|(_, p)| p)
}

fn sorted_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|it| {
            it.flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

fn read_rollout(path: &Path, now: u64) -> Result<Reading, CodexError> {
    let mut f = File::open(path).map_err(|e| CodexError::Unreadable(e.to_string()))?;
    let len = f
        .metadata()
        .map_err(|e| CodexError::Unreadable(e.to_string()))?
        .len();

    for tail in TAILS {
        let start = len.saturating_sub(tail);
        f.seek(SeekFrom::Start(start))
            .map_err(|e| CodexError::Unreadable(e.to_string()))?;
        let mut buf = Vec::with_capacity((len - start) as usize);
        f.by_ref()
            .take(len - start)
            .read_to_end(&mut buf)
            .map_err(|e| CodexError::Unreadable(e.to_string()))?;
        let text = String::from_utf8_lossy(&buf);
        // Reading from mid-file, the first line is almost certainly a
        // fragment; it fails to parse and is skipped like any other.
        if let Some(r) = last_report(&text, now) {
            return Ok(r);
        }
        if start == 0 {
            break;
        }
    }
    Err(CodexError::NoReport)
}

/// The newest report in `text` that has a window to show.
///
/// Codex also writes reports for other buckets (`limit_id: "premium"`) with
/// both windows null; those say nothing and are passed over.
pub fn last_report(text: &str, now: u64) -> Option<Reading> {
    for line in text.lines().rev() {
        // Cheap filter first: most lines are messages and tool output.
        if !line.contains("\"rate_limits\"") {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Line>(line) else {
            continue;
        };
        let Some(raw) = parsed.payload.and_then(|p| p.rate_limits) else {
            continue;
        };
        let limits: Vec<Limit> = [raw.primary, raw.secondary]
            .into_iter()
            .flatten()
            .filter_map(|w| convert(w, now))
            .collect();
        if limits.is_empty() {
            continue;
        }
        let as_of = parsed
            .timestamp
            .as_deref()
            .and_then(timefmt::parse_rfc3339)
            .unwrap_or(now);
        return Some(Reading {
            limits,
            plan: raw.plan_type.filter(|p| !p.is_empty()),
            as_of,
        });
    }
    None
}

fn convert(w: RawWindow, now: u64) -> Option<Limit> {
    let reported = w.used_percent?.clamp(0.0, 100.0);
    // The report is as of Codex's last turn. A window that has reset since is
    // empty now, whatever it said then — and its next reset is unknown until
    // Codex runs again.
    let (percent, resets_at) = match w.resets_at {
        Some(t) if t <= now => (0.0, None),
        other => (reported, other),
    };
    Some(Limit {
        label: label_for(w.window_minutes),
        percent,
        severity: Severity::effective(None, percent),
        resets_at,
        is_active: false,
        source: Source::Codex,
    })
}

/// Named for the window, as Claude Code's are: five hours is the session,
/// seven days the week. The "Codex " prefix keeps toasts and state keys apart
/// from Claude Code's own Session and Weekly; the panel drops it in Codex's
/// card.
fn label_for(minutes: Option<u64>) -> String {
    match minutes {
        Some(300) => "Codex Session".into(),
        Some(10080) => "Codex Weekly".into(),
        // A window is a round span, so "1d" rather than humanize's "1d 0h".
        Some(m) if m > 0 && m % 1440 == 0 => format!("Codex {}d", m / 1440),
        Some(m) if m > 0 && m % 60 == 0 => format!("Codex {}h", m / 60),
        Some(m) if m > 0 => format!("Codex {m}m"),
        _ => "Codex Limit".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_797_570_000;

    /// Shaped like a real rollout's tail: a message, a report, then a
    /// windowless report for another bucket.
    fn sample() -> String {
        [
            r#"{"timestamp":"2026-12-18T05:27:40.000Z","type":"response_item","payload":{"type":"message"}}"#,
            r#"{"timestamp":"2026-12-18T05:27:44.271Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"limit_id":"codex","limit_name":null,"primary":{"used_percent":99.0,"window_minutes":300,"resets_at":1797579538},"secondary":{"used_percent":41.0,"window_minutes":10080,"resets_at":1798092688},"credits":{"has_credits":false},"plan_type":"plus"}}}"#,
            r#"{"timestamp":"2026-12-18T05:28:09.843Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"premium","primary":null,"secondary":null,"plan_type":"plus"}}}"#,
        ]
        .join("\n")
    }

    #[test]
    fn reads_both_windows_from_the_newest_report() {
        let r = last_report(&sample(), NOW).unwrap();
        assert_eq!(r.plan.as_deref(), Some("plus"));
        assert_eq!(
            r.as_of,
            timefmt::parse_rfc3339("2026-12-18T05:27:44Z").unwrap()
        );
        let session = r
            .limits
            .iter()
            .find(|l| l.label == "Codex Session")
            .unwrap();
        assert_eq!(session.percent, 99.0);
        assert_eq!(session.severity, Severity::Critical);
        assert_eq!(session.resets_at, Some(1797579538));
        let weekly = r.limits.iter().find(|l| l.label == "Codex Weekly").unwrap();
        assert_eq!(weekly.percent, 41.0);
    }

    #[test]
    fn a_window_that_has_reset_since_is_empty() {
        let later = 1797579538 + 60;
        let r = last_report(&sample(), later).unwrap();
        let session = r
            .limits
            .iter()
            .find(|l| l.label == "Codex Session")
            .unwrap();
        assert_eq!(session.percent, 0.0);
        assert_eq!(session.resets_at, None);
        let weekly = r.limits.iter().find(|l| l.label == "Codex Weekly").unwrap();
        assert_eq!(weekly.percent, 41.0);
    }

    #[test]
    fn a_fragment_and_no_report_are_nothing() {
        assert!(last_report("ion\":1}}\n{\"type\":\"message\"}", NOW).is_none());
        let windowless = sample().lines().last().unwrap().to_string();
        assert!(last_report(&windowless, NOW).is_none());
    }

    #[test]
    fn unfamiliar_windows_still_get_a_name() {
        assert_eq!(label_for(Some(60)), "Codex 1h");
        assert_eq!(label_for(None), "Codex Limit");
    }

    #[test]
    fn reads_the_tail_of_a_file_and_finds_the_newest_rollout() {
        let root = std::env::temp_dir().join(format!("cota-codex-{}", std::process::id()));
        let day = root.join("2026/12/18");
        std::fs::create_dir_all(&day).unwrap();
        let older = root.join("2026/12/17");
        std::fs::create_dir_all(&older).unwrap();
        std::fs::write(older.join("rollout-a.jsonl"), "{}\n").unwrap();
        // Padding past the first tail, so the report is only found by
        // widening the read.
        let mut body = sample();
        body.push('\n');
        body.push_str(&"x".repeat(300 * 1024));
        body.push('\n');
        let file = day.join("rollout-b.jsonl");
        std::fs::write(&file, body).unwrap();

        assert_eq!(newest_rollout(&root).unwrap(), file);
        let r = read_rollout(&file, NOW).unwrap();
        assert_eq!(r.limits.len(), 2);
        std::fs::remove_dir_all(&root).ok();
    }
}
