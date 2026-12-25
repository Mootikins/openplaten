//! Live Rex terminal agent monitor (`rex.*` bindings + `ButtonAction::FocusRexWaiting`).
//!
//! Safely polls local Rex sessions via direct `Command::new("rex")` (zero shell, `CREATE_NO_WINDOW`
//! on Windows, bounded 1.5 s per-CLI timeout, graceful `None` when `rex` is unavailable) and
//! aggregates blocked/working/done/error terminal agent states into ASCII strings suitable for
//! LVGL Montserrat display.

use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::session::HubState;

/// Default polling interval for the background Rex agent status monitor.
pub const REX_POLL_INTERVAL: Duration = Duration::from_secs(3);

/// Hard per-invocation wall-clock timeout for any `rex` CLI subprocess call.
pub const REX_CLI_TIMEOUT: Duration = Duration::from_millis(1_500);

/// Hard overall wall-clock deadline across an entire [`poll_rex_state`] cycle.
pub const REX_POLL_OVERALL_TIMEOUT: Duration = Duration::from_secs(3);

/// Rex block `creator_name` identifying terminal panes capable of `program_status`.
const REX_TERMINAL_CREATOR: &str = "com.superlogical.terminal";

/// Maximum Rex sessions inspected per poll cycle to bound worst-case poll time.
const MAX_REX_SESSIONS: usize = 16;

/// Maximum terminal blocks inspected per session per poll cycle.
const MAX_REX_BLOCKS_PER_SESSION: usize = 32;

/// Hard upper bound on `rex` CLI stdout bytes accepted by the parser (512 KiB).
const MAX_REX_STDOUT_BYTES: usize = 512 * 1024;

/// Maximum length of a Rex identifier suffix after `block:` or `session:`.
const MAX_REX_ID_SUFFIX_LEN: usize = 64;

/// Windows process creation flag preventing console window flashes during background polling.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Single parsed Rex terminal agent status record bound to a validated `(session_id, block_id)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RexAgentPane {
    pub session_id: String,
    pub block_id: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub app: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// Aggregated live Rex agent status exposed on [`crate::session::LiveStateSnapshot`] and pushed
/// to `rex.*` bound deck widgets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveRexState {
    pub blocked_count: usize,
    pub working_count: usize,
    pub done_count: usize,
    pub error_count: usize,
    pub waiting_label: String,
    pub summary: String,
    #[serde(default)]
    pub blocked_panes: Vec<RexAgentPane>,
    #[serde(default)]
    pub actionable_panes: Vec<RexAgentPane>,
}

/// Returns `true` if `id` strictly matches `^block:[a-zA-Z0-9_-]{1,64}$`.
#[must_use]
pub fn is_valid_rex_block_id(id: &str) -> bool {
    id.strip_prefix("block:").is_some_and(|rest| {
        !rest.is_empty()
            && rest.len() <= MAX_REX_ID_SUFFIX_LEN
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

/// Returns `true` if `id` strictly matches `^session:[a-zA-Z0-9_-]{1,64}$`.
#[must_use]
pub fn is_valid_rex_session_id(id: &str) -> bool {
    id.strip_prefix("session:").is_some_and(|rest| {
        !rest.is_empty()
            && rest.len() <= MAX_REX_ID_SUFFIX_LEN
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

/// Keeps only printable ASCII (`0x20..=0x7E`), trims whitespace, and truncates to `max_len` bytes
/// so rendered text is always safe for LVGL's ASCII Montserrat fonts.
#[must_use]
fn sanitize_ascii(raw: &str, max_len: usize) -> String {
    let mut cleaned: String = raw
        .chars()
        .filter(|&c| c.is_ascii() && (0x20..=0x7E).contains(&(c as u32)))
        .collect::<String>()
        .trim()
        .to_owned();
    if cleaned.len() > max_len {
        cleaned.truncate(max_len);
        cleaned = cleaned.trim_end().to_owned();
    }
    cleaned
}

#[derive(Debug, Deserialize)]
struct RexLsOutput {
    #[serde(default)]
    sessions: Vec<RexSessionEntry>,
}

#[derive(Debug, Deserialize)]
struct RexSessionEntry {
    #[serde(default)]
    session_id: String,
}

#[derive(Debug, Deserialize)]
struct RexBlockLsOutput {
    #[serde(default)]
    blocks: Vec<RexBlockEntry>,
}

#[derive(Debug, Deserialize)]
struct RexBlockEntry {
    #[serde(default)]
    block_id: String,
    #[serde(default)]
    creator_name: String,
}

#[derive(Debug, Deserialize)]
struct ProgramStatusOutput {
    #[serde(default)]
    records: Vec<ProgramStatusRecord>,
}

#[derive(Debug, Deserialize)]
struct ProgramStatusRecord {
    #[serde(default)]
    state: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    app: Option<String>,
    #[serde(default)]
    effective_app: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

/// Parses `rex ls --json` output into validated session IDs (capped at [`MAX_REX_SESSIONS`]).
#[must_use]
pub fn parse_rex_sessions_json(raw: &str) -> Vec<String> {
    let Ok(parsed) = serde_json::from_str::<RexLsOutput>(raw) else {
        return Vec::new();
    };
    parsed
        .sessions
        .into_iter()
        .map(|s| s.session_id)
        .filter(|sid| is_valid_rex_session_id(sid))
        .take(MAX_REX_SESSIONS)
        .collect()
}

/// Parses `rex block ls -s <sid> --json` output into validated terminal block IDs
/// (`creator_name == "com.superlogical.terminal"`, capped at [`MAX_REX_BLOCKS_PER_SESSION`]).
#[must_use]
pub fn parse_rex_terminal_blocks_json(raw: &str) -> Vec<String> {
    let Ok(parsed) = serde_json::from_str::<RexBlockLsOutput>(raw) else {
        return Vec::new();
    };
    parsed
        .blocks
        .into_iter()
        .filter(|b| b.creator_name == REX_TERMINAL_CREATOR && is_valid_rex_block_id(&b.block_id))
        .map(|b| b.block_id)
        .take(MAX_REX_BLOCKS_PER_SESSION)
        .collect()
}

/// Parses `rex block call -b <bid> program_status` JSON output into sanitized [`RexAgentPane`]
/// records. Gracefully returns an empty `Vec` on malformed JSON or invalid block IDs.
#[must_use]
pub fn parse_program_status_records(
    raw: &str,
    session_id: &str,
    block_id: &str,
) -> Vec<RexAgentPane> {
    if !is_valid_rex_block_id(block_id) {
        return Vec::new();
    }
    let Ok(parsed) = serde_json::from_str::<ProgramStatusOutput>(raw) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(parsed.records.len());
    for rec in parsed.records {
        let state = rec.state.trim().to_ascii_lowercase();
        if !matches!(
            state.as_str(),
            "blocked" | "working" | "done" | "error" | "idle"
        ) {
            continue;
        }
        let kind = rec
            .kind
            .as_deref()
            .map(|k| sanitize_ascii(k, 24))
            .filter(|k| !k.is_empty());
        let app = rec
            .effective_app
            .as_deref()
            .map(|a| sanitize_ascii(a, 24))
            .filter(|a| !a.is_empty())
            .or_else(|| {
                rec.app
                    .as_deref()
                    .map(|a| sanitize_ascii(a, 24))
                    .filter(|a| !a.is_empty())
            })
            .unwrap_or_else(|| "agent".to_owned());
        let title = rec
            .title
            .as_deref()
            .map(|t| sanitize_ascii(t, 48))
            .filter(|t| !t.is_empty());

        out.push(RexAgentPane {
            session_id: session_id.to_owned(),
            block_id: block_id.to_owned(),
            state,
            kind,
            app,
            title,
        });
    }
    out
}

/// Aggregates parsed [`RexAgentPane`] records into a [`LiveRexState`] with prioritized
/// `actionable_panes` (`blocked` -> `done` -> `working`) and strictly ASCII `waiting_label` /
/// `summary` strings for LVGL Montserrat rendering.
#[must_use]
pub fn aggregate_rex_state(records: Vec<RexAgentPane>) -> LiveRexState {
    let mut blocked_panes = Vec::new();
    let mut done_panes = Vec::new();
    let mut working_panes = Vec::new();
    let mut error_count = 0usize;

    for pane in records {
        match pane.state.as_str() {
            "blocked" => blocked_panes.push(pane),
            "working" => working_panes.push(pane),
            "done" => done_panes.push(pane),
            "error" => error_count += 1,
            _ => {}
        }
    }

    let blocked_count = blocked_panes.len();
    let working_count = working_panes.len();
    let done_count = done_panes.len();

    let waiting_label = if blocked_count > 0 {
        let mut unique_apps: Vec<&str> = Vec::new();
        for pane in &blocked_panes {
            if !unique_apps.contains(&pane.app.as_str()) {
                unique_apps.push(pane.app.as_str());
                if unique_apps.len() >= 3 {
                    break;
                }
            }
        }
        sanitize_ascii(
            &format!("{blocked_count} waiting: {}", unique_apps.join(", ")),
            48,
        )
    } else if working_count > 0 {
        format!("{working_count} working")
    } else if done_count > 0 {
        format!("{done_count} done")
    } else if error_count > 0 {
        format!("{error_count} error")
    } else {
        "All clear".to_owned()
    };

    let summary = format!("{blocked_count} wait, {working_count} run, {done_count} done");

    let mut actionable_panes =
        Vec::with_capacity(blocked_panes.len() + done_panes.len() + working_panes.len());
    actionable_panes.extend(blocked_panes.iter().cloned());
    actionable_panes.extend(done_panes);
    actionable_panes.extend(working_panes);

    LiveRexState {
        blocked_count,
        working_count,
        done_count,
        error_count,
        waiting_label,
        summary,
        blocked_panes,
        actionable_panes,
    }
}

async fn run_rex_cli(args: &[&str], timeout: Duration) -> Option<String> {
    let effective_timeout = timeout.min(REX_CLI_TIMEOUT);
    if effective_timeout.is_zero() {
        return None;
    }

    let mut cmd = Command::new("rex");
    cmd.arg("--autostart=false")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = tokio::time::timeout(effective_timeout, cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() || output.stdout.len() > MAX_REX_STDOUT_BYTES {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

/// Polls all local Rex sessions and terminal blocks for `program_status` records under a hard
/// [`REX_POLL_OVERALL_TIMEOUT`] (3 s) overall wall-clock deadline.
///
/// Returns `None` gracefully when `rex` is not installed, not running, or `rex ls` times out;
/// returns partial aggregated results cleanly if the 3 s overall deadline expires mid-poll.
pub async fn poll_rex_state() -> Option<LiveRexState> {
    let deadline = tokio::time::Instant::now() + REX_POLL_OVERALL_TIMEOUT;
    let remaining = || {
        deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(REX_CLI_TIMEOUT)
    };

    let ls_json = run_rex_cli(&["ls", "--json"], remaining()).await?;
    let sessions = parse_rex_sessions_json(&ls_json);
    let mut all_records = Vec::new();

    'sessions: for sid in sessions {
        let rem = remaining();
        if rem.is_zero() {
            break;
        }
        let Some(blocks_json) = run_rex_cli(&["block", "ls", "-s", &sid, "--json"], rem).await
        else {
            continue;
        };
        let block_ids = parse_rex_terminal_blocks_json(&blocks_json);
        for bid in block_ids {
            let rem = remaining();
            if rem.is_zero() {
                break 'sessions;
            }
            let Some(status_json) = run_rex_cli(
                &["block", "call", "-s", &sid, "-b", &bid, "program_status"],
                rem,
            )
            .await
            else {
                continue;
            };
            all_records.extend(parse_program_status_records(&status_json, &sid, &bid));
        }
    }

    Some(aggregate_rex_state(all_records))
}

/// Focuses the next waiting/actionable Rex terminal agent pane from the Hub's cached
/// [`LiveRexState`] via `rex focus <block_id>` (direct process spawn, zero shell, bounded 1.5 s
/// timeout) and returns a short ASCII toast message (e.g. `"Focused codex (permission)"` or
/// `"All Rex agents idle"`).
///
/// Uses cached background-polled state directly so button presses never trigger overlapping
/// unguarded `poll_rex_state()` sweeps.
pub async fn focus_next_rex_agent(state: &HubState) -> String {
    let Some(rex) = state.live_state_snapshot().rex else {
        return "All Rex agents idle".to_owned();
    };

    let candidates = if !rex.blocked_panes.is_empty() {
        &rex.blocked_panes
    } else if !rex.actionable_panes.is_empty() {
        &rex.actionable_panes
    } else {
        return "All Rex agents idle".to_owned();
    };

    let idx = state.next_rex_focus_index() % candidates.len();
    let pane = &candidates[idx];

    if !is_valid_rex_block_id(&pane.block_id) {
        return "Rex focus rejected: invalid block".to_owned();
    }

    let focus_ok = if is_valid_rex_session_id(&pane.session_id) {
        run_rex_cli(
            &["focus", "-s", &pane.session_id, &pane.block_id],
            REX_CLI_TIMEOUT,
        )
        .await
        .is_some()
    } else {
        run_rex_cli(&["focus", &pane.block_id], REX_CLI_TIMEOUT)
            .await
            .is_some()
    };

    if focus_ok {
        let detail = pane.kind.as_deref().unwrap_or(pane.state.as_str());
        sanitize_ascii(&format!("Focused {} ({detail})", pane.app), 64)
    } else {
        "Rex focus failed".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_rex_block_and_session_ids_strictly() {
        assert!(is_valid_rex_block_id(
            "block:01a28101-6887-7715-bd9c-25eccedfab66"
        ));
        assert!(is_valid_rex_block_id("block:abc_123-XYZ"));
        assert!(!is_valid_rex_block_id(""));
        assert!(!is_valid_rex_block_id("block:"));
        assert!(!is_valid_rex_block_id("window:123"));
        assert!(!is_valid_rex_block_id("block:abc;calc.exe"));
        assert!(!is_valid_rex_block_id("block:abc\0def"));
        assert!(!is_valid_rex_block_id("block:../evil"));
        assert!(!is_valid_rex_block_id(&format!("block:{}", "a".repeat(65))));

        assert!(is_valid_rex_session_id(
            "session:01a28101-6887-7714-81e4-1b7b38b07c80"
        ));
        assert!(!is_valid_rex_session_id("session:"));
        assert!(!is_valid_rex_session_id("session:bad space"));
        assert!(!is_valid_rex_session_id("block:123"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn parses_program_status_json_and_formats_ascii_summary_and_waiting_label() {
        let sid = "session:01a28101-6887-7714-81e4-1b7b38b07c80";
        let bid1 = "block:01a28101-6887-7715-bd9c-25eccedfab66";
        let bid2 = "block:01a2a785-61c0-74f5-a926-82d537c5ab29";
        let bid3 = "block:01a2a785-61c0-74f5-a926-82d537c5ab30";

        let raw1 = r#"{
            "records": [
                {
                    "state": "blocked",
                    "kind": "permission",
                    "app": "codex-cli",
                    "effective_app": "codex",
                    "title": "Run cargo test 🚀"
                },
                {
                    "state": "working",
                    "app": "claude",
                    "title": "Refactoring hub"
                }
            ]
        }"#;
        let raw2 = r#"{
            "records": [
                {
                    "state": "done",
                    "app": "antigravity",
                    "effective_app": "antigravity",
                    "title": "Completed deploy"
                },
                {
                    "state": "idle",
                    "app": "shell"
                }
            ]
        }"#;
        let raw3 = r#"{
            "records": [
                {
                    "state": "blocked",
                    "kind": "question",
                    "app": "claude",
                    "title": "Confirm schema?"
                }
            ]
        }"#;

        let mut records = parse_program_status_records(raw1, sid, bid1);
        records.extend(parse_program_status_records(raw2, sid, bid2));

        // 1 blocked (codex), 1 working, 1 done, 1 idle (ignored)
        let single = aggregate_rex_state(records.clone());
        assert_eq!(single.blocked_count, 1);
        assert_eq!(single.working_count, 1);
        assert_eq!(single.done_count, 1);
        assert_eq!(single.error_count, 0);
        assert_eq!(single.waiting_label, "1 waiting: codex");
        assert_eq!(single.summary, "1 wait, 1 run, 1 done");
        assert!(single.waiting_label.is_ascii());
        assert!(single.summary.is_ascii());
        assert_eq!(single.blocked_panes[0].kind.as_deref(), Some("permission"));
        assert_eq!(
            single.blocked_panes[0].title.as_deref(),
            Some("Run cargo test")
        );
        // Priority order: blocked -> done -> working
        assert_eq!(single.actionable_panes.len(), 3);
        assert_eq!(single.actionable_panes[0].state, "blocked");
        assert_eq!(single.actionable_panes[1].state, "done");
        assert_eq!(single.actionable_panes[2].state, "working");

        // Add second blocked pane (`claude`) -> "2 waiting: codex, claude"
        records.extend(parse_program_status_records(raw3, sid, bid3));
        let dual = aggregate_rex_state(records);
        assert_eq!(dual.blocked_count, 2);
        assert_eq!(dual.waiting_label, "2 waiting: codex, claude");
        assert_eq!(dual.summary, "2 wait, 1 run, 1 done");

        // Working only -> "1 working"
        let working_only = aggregate_rex_state(vec![RexAgentPane {
            session_id: sid.to_owned(),
            block_id: bid1.to_owned(),
            state: "working".to_owned(),
            kind: None,
            app: "claude".to_owned(),
            title: None,
        }]);
        assert_eq!(working_only.waiting_label, "1 working");
        assert_eq!(working_only.summary, "0 wait, 1 run, 0 done");

        // Done only -> "2 done"
        let done_only = aggregate_rex_state(vec![
            RexAgentPane {
                session_id: sid.to_owned(),
                block_id: bid1.to_owned(),
                state: "done".to_owned(),
                kind: None,
                app: "codex".to_owned(),
                title: None,
            },
            RexAgentPane {
                session_id: sid.to_owned(),
                block_id: bid2.to_owned(),
                state: "done".to_owned(),
                kind: None,
                app: "claude".to_owned(),
                title: None,
            },
        ]);
        assert_eq!(done_only.waiting_label, "2 done");
        assert_eq!(done_only.summary, "0 wait, 0 run, 2 done");

        // All clear (empty or idle only)
        let idle_only = aggregate_rex_state(parse_program_status_records(
            r#"{"records":[{"state":"idle","app":"pwsh"}]}"#,
            sid,
            bid1,
        ));
        assert_eq!(idle_only.blocked_count, 0);
        assert_eq!(idle_only.waiting_label, "All clear");
        assert_eq!(idle_only.summary, "0 wait, 0 run, 0 done");
        assert_eq!(idle_only.actionable_panes.len(), 0);
    }
}
