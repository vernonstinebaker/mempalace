use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::db::Database;
use crate::embed::Embedder;
use crate::log::log;

/// A normalized session ready for the shared import pipeline.
#[derive(Clone)]
pub struct RawSession {
    pub id: String,
    pub title: String,
    /// Unix milliseconds of last update; drives incremental sync and `filed_at`.
    pub updated_at_ms: i64,
    /// Fully composed drawer body text.
    pub content: String,
}

/// Configuration for [`import_raw_sessions`].
pub struct ImportConfig<'a> {
    pub source_key: &'a str,
    pub wing: &'a str,
    pub id_prefix: &'a str,
    pub full: bool,
}

/// Per-source imported session counts returned by [`import_auto`].
pub type ImportCounts = Vec<(String, usize)>;

/// Shared session→drawer pipeline used by every source adapter.
///
/// - Incremental: skips sessions with `updated_at_ms <= sync_state` unless `cfg.full`.
/// - Dedup: skips upsert when an existing drawer has byte-identical content.
/// - Stable IDs: drawer id = `{id_prefix}{session.id}`.
/// - Records max `updated_at_ms` in `sync_state` for the next run.
pub fn import_raw_sessions(
    db: &Database,
    cfg: &ImportConfig<'_>,
    sessions: Vec<RawSession>,
    embedder: Option<&Embedder>,
) -> Result<usize> {
    let since = if cfg.full {
        None
    } else {
        Some(db.get_sync_state(cfg.source_key)).filter(|&ts| ts > 0)
    };

    let mut count = 0usize;
    let mut max_ts = since.unwrap_or(0);

    for session in sessions {
        if since.is_some_and(|cut| session.updated_at_ms <= cut) {
            continue;
        }
        if upsert_if_changed(db, cfg, &session, embedder)? {
            count += 1;
        }
        max_ts = max_ts.max(session.updated_at_ms);
    }

    if max_ts > since.unwrap_or(0) {
        db.set_sync_state(cfg.source_key, max_ts)?;
    }

    Ok(count)
}

fn upsert_if_changed(
    db: &Database,
    cfg: &ImportConfig<'_>,
    session: &RawSession,
    embedder: Option<&Embedder>,
) -> Result<bool> {
    let drawer_id = format!("{}{}", cfg.id_prefix, session.id);
    if db.get_drawer_content(&drawer_id)?.as_deref() == Some(session.content.as_str()) {
        return Ok(false);
    }

    let room = if session.title.is_empty() {
        format!("session-{}", &session.id[..session.id.len().min(8)])
    } else {
        slugify(&session.title)
    };
    let filed_at = millis_to_dt(session.updated_at_ms);

    match db.upsert_drawer(
        &drawer_id,
        cfg.wing,
        &room,
        &session.content,
        None,
        "import-sessions",
        Some(&filed_at),
        embedder,
    ) {
        Ok(()) => Ok(true),
        Err(e) => {
            log!("warn", "skipping session {}: {e}", session.id);
            Ok(false)
        }
    }
}

/// Collapse git worktree paths (`<project>/.worktrees/<wt>` and
/// `<project>/.claude/worktrees/<wt>`) into `<project>`.
pub fn normalize_worktree_path(path: &str) -> String {
    for marker in ["/.claude/worktrees/", "/.worktrees/"] {
        if let Some((prefix, _)) = path.split_once(marker) {
            if !prefix.is_empty() {
                return prefix.to_string();
            }
        }
    }
    path.to_string()
}

struct SessionDraft<'a> {
    id: &'a str,
    title: &'a str,
    updated_at_ms: i64,
    cwd: &'a str,
    tool_line: &'a str,
    first_user: Option<&'a str>,
    summary: &'a str,
    body: &'a str,
}

fn format_session_content(draft: &SessionDraft<'_>) -> String {
    let mut content = String::new();
    if draft.title.is_empty() {
        let short = &draft.id[..draft.id.len().min(16)];
        let _ = writeln!(content, "Session: {short}");
    } else {
        let _ = writeln!(content, "Session: {}", draft.title);
    }
    let _ = write!(content, "Date: {}", millis_to_dt(draft.updated_at_ms));
    if !draft.cwd.is_empty() {
        let dir = normalize_worktree_path(draft.cwd);
        let _ = write!(content, "\nDirectory: {dir}");
    }
    if !draft.tool_line.is_empty() {
        let _ = write!(content, "\n{}", draft.tool_line);
    }
    if let Some(first) = draft.first_user {
        let truncated: String = first.chars().take(200).collect();
        let _ = write!(content, "\nFirst message: {truncated}");
    }
    if !draft.summary.is_empty() {
        let _ = write!(content, "\n{}", draft.summary);
    }
    if !draft.body.is_empty() {
        let _ = write!(content, "\n{}", draft.body);
    }
    content
}

/// Import `OpenCode` sessions from `opencode.db` into the palace.
/// Each session becomes one drawer: wing="opencode", room=slugified title.
/// Content = timestamp + title + directory + tool summary + first message + assistant text.
/// Pass full=true to re-import all sessions; default is incremental (only new/changed).
pub fn import_sessions(
    db: &Database,
    oc_db_path: &str,
    embedder: Option<&Embedder>,
    full: bool,
) -> Result<usize> {
    let oc = open_readonly(oc_db_path)?;
    let sessions = collect_opencode_style(&oc)?;
    let cfg = ImportConfig {
        source_key: "opencode_sessions",
        wing: "opencode",
        id_prefix: "oc_session_",
        full,
    };
    import_raw_sessions(db, &cfg, sessions, embedder)
}

/// Open another tool's `SQLite` database strictly read-only — never mutate it.
pub(crate) fn open_readonly(path: &str) -> Result<Connection> {
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    Ok(Connection::open_with_flags(path, flags)?)
}

// ── Shared JSONL message types ────────────────────────────────────────────────

#[derive(Default)]
struct ChatTurns {
    user: Vec<String>,
    assistant: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MessageContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

#[derive(Deserialize)]
struct ContentBlock {
    #[serde(rename = "type")]
    block_type: Option<String>,
    text: Option<String>,
}

fn push_content_texts(
    content: Option<MessageContent>,
    allow_io_types: bool,
    out: &mut Vec<String>,
) {
    let Some(content) = content else {
        return;
    };
    match content {
        MessageContent::Text(s) => push_trimmed(out, &s),
        MessageContent::Blocks(blocks) => {
            for block in blocks {
                let kind_ok = match block.block_type.as_deref() {
                    Some("text") => true,
                    Some("input_text" | "output_text") | None => allow_io_types,
                    Some(_) => false,
                };
                if kind_ok {
                    if let Some(t) = block.text {
                        push_trimmed(out, &t);
                    }
                }
            }
        }
    }
}

fn push_trimmed(out: &mut Vec<String>, text: &str) {
    let trimmed = text.trim();
    if !trimmed.is_empty() {
        out.push(trimmed.to_string());
    }
}

// ── Codex adapter ─────────────────────────────────────────────────────────────

type CodexIndex = HashMap<String, (String, Option<i64>)>;

#[derive(Deserialize)]
struct CodexIndexEntry {
    id: String,
    #[serde(default)]
    thread_name: String,
    updated_at: Option<String>,
}

#[derive(Deserialize)]
struct CodexRolloutLine {
    #[serde(rename = "type", default)]
    record_type: String,
    #[serde(default)]
    role: String,
    content: Option<MessageContent>,
    payload: Option<CodexPayload>,
}

#[derive(Deserialize, Default)]
struct CodexPayload {
    #[serde(rename = "type", default)]
    payload_type: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    cwd: String,
    timestamp: Option<String>,
    #[serde(default)]
    role: String,
    content: Option<MessageContent>,
    message: Option<String>,
}

#[derive(Default)]
struct CodexRolloutState {
    id: String,
    cwd: String,
    meta_ts_ms: Option<i64>,
    primary_user: Vec<String>,
    primary_assistant: Vec<String>,
    fallback_user: Vec<String>,
    fallback_assistant: Vec<String>,
}

/// Import Codex CLI sessions (`~/.codex`) into the palace.
/// Wing="codex", stable drawer IDs `codex_{session_id}`.
pub fn import_codex(
    db: &Database,
    codex_home: &Path,
    embedder: Option<&Embedder>,
    full: bool,
) -> Result<usize> {
    let sessions = collect_codex_sessions(codex_home);
    let cfg = ImportConfig {
        source_key: "codex_sessions",
        wing: "codex",
        id_prefix: "codex_",
        full,
    };
    import_raw_sessions(db, &cfg, sessions, embedder)
}

/// Collect normalized sessions from a Codex home directory.
///
/// Layout: `sessions/YYYY/MM/DD/rollout-*.jsonl` where line 1 is
/// `session_meta` (`payload.id` / `payload.cwd` / `payload.timestamp`) followed by
/// `response_item` or legacy `event_msg`/`message` payloads. Titles and last-update
/// times come from `session_index.jsonl` when available.
pub fn collect_codex_sessions(codex_home: &Path) -> Vec<RawSession> {
    let index = load_codex_index(codex_home);
    let rollouts = find_codex_rollouts(codex_home);
    let max_chars = session_max_chars();

    rollouts
        .into_iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .filter_map(|text| parse_codex_rollout(&text, &index, max_chars))
        .collect()
}

fn load_codex_index(codex_home: &Path) -> CodexIndex {
    let mut index = CodexIndex::new();
    let Ok(text) = std::fs::read_to_string(codex_home.join("session_index.jsonl")) else {
        return index;
    };
    for line in text.lines() {
        let Ok(entry) = serde_json::from_str::<CodexIndexEntry>(line) else {
            continue;
        };
        let updated = entry.updated_at.as_deref().and_then(parse_rfc3339_ms);
        index.insert(entry.id, (entry.thread_name, updated));
    }
    index
}

fn find_codex_rollouts(codex_home: &Path) -> Vec<PathBuf> {
    let mut rollouts = Vec::new();
    let mut stack = vec![codex_home.join("sessions")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                rollouts.push(p);
            }
        }
    }
    rollouts.sort();
    rollouts
}

fn parse_codex_rollout(text: &str, index: &CodexIndex, max_chars: usize) -> Option<RawSession> {
    let mut state = CodexRolloutState::default();
    for line in text.lines() {
        if let Ok(rec) = serde_json::from_str::<CodexRolloutLine>(line) {
            apply_codex_record(rec, &mut state);
        }
    }
    if state.id.is_empty() {
        return None;
    }

    let user_texts = if state.primary_user.is_empty() {
        state.fallback_user
    } else {
        state.primary_user
    };
    let assistant_texts = if state.primary_assistant.is_empty() {
        state.fallback_assistant
    } else {
        state.primary_assistant
    };

    let (title, index_updated) = index.get(&state.id).cloned().unwrap_or_default();
    let updated_at_ms = index_updated.or(state.meta_ts_ms).unwrap_or(0);
    let body = head_tail_texts(&assistant_texts, max_chars);
    let content = format_session_content(&SessionDraft {
        id: &state.id,
        title: &title,
        updated_at_ms,
        cwd: &state.cwd,
        tool_line: "",
        first_user: user_texts.first().map(String::as_str),
        summary: "",
        body: &body,
    });

    Some(RawSession {
        id: state.id,
        title,
        updated_at_ms,
        content,
    })
}

fn apply_codex_record(rec: CodexRolloutLine, state: &mut CodexRolloutState) {
    match rec.record_type.as_str() {
        "session_meta" => {
            if let Some(payload) = rec.payload {
                state.id = payload.id;
                state.cwd = payload.cwd;
                state.meta_ts_ms = payload.timestamp.as_deref().and_then(parse_rfc3339_ms);
            }
        }
        "response_item" => apply_codex_response_item(rec.payload, state),
        "event_msg" => apply_codex_event_msg(rec.payload, state),
        "message" => {
            let bucket = match rec.role.as_str() {
                "user" => &mut state.fallback_user,
                "assistant" => &mut state.fallback_assistant,
                _ => return,
            };
            push_content_texts(rec.content, true, bucket);
        }
        _ => {}
    }
}

fn apply_codex_response_item(payload: Option<CodexPayload>, state: &mut CodexRolloutState) {
    let Some(payload) = payload else {
        return;
    };
    if payload.payload_type != "message" {
        return;
    }
    // Only real conversation turns; never developer/system boilerplate.
    let bucket = match payload.role.as_str() {
        "user" => &mut state.primary_user,
        "assistant" => &mut state.primary_assistant,
        _ => return,
    };
    push_content_texts(payload.content, true, bucket);
}

fn apply_codex_event_msg(payload: Option<CodexPayload>, state: &mut CodexRolloutState) {
    let Some(payload) = payload else {
        return;
    };
    let Some(msg) = payload.message else {
        return;
    };
    match payload.payload_type.as_str() {
        "user_message" => push_trimmed(&mut state.fallback_user, &msg),
        "agent_message" => push_trimmed(&mut state.fallback_assistant, &msg),
        _ => {}
    }
}

/// Parse an RFC3339 timestamp ("2026-08-04T09:59:24.241258Z") to unix millis.
/// Fractional seconds of any precision are accepted (truncated to ms).
pub(crate) fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, time) = s.split_once('T')?;
    let mut dp = date.split('-');
    let year: i64 = dp.next()?.parse().ok()?;
    let month: u32 = dp.next()?.parse().ok()?;
    let day: u32 = dp.next()?.parse().ok()?;

    let time = time.trim_end_matches('Z').trim_end_matches("+00:00");
    let (hms, frac) = time.split_once('.').unwrap_or((time, ""));
    let mut tp = hms.split(':');
    let hour: i64 = tp.next()?.parse().ok()?;
    let min: i64 = tp.next()?.parse().ok()?;
    let sec: i64 = tp.next()?.parse().ok()?;

    let frac_ms: i64 = if frac.is_empty() {
        0
    } else {
        let digits: String = frac.chars().take(3).collect();
        format!("{digits:0<3}").parse().unwrap_or(0)
    };

    let days = days_from_civil(year, month, day);
    Some((days * 86_400 + hour * 3_600 + min * 60 + sec) * 1_000 + frac_ms)
}

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (i64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Civil date `(year, month, day)` from days since 1970-01-01 (Howard Hinnant).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

// ── Grok Build adapter ────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct GrokSummary {
    info: Option<GrokSessionInfo>,
    #[serde(default)]
    num_chat_messages: i64,
    updated_at: Option<String>,
}

#[derive(Deserialize)]
struct GrokSessionInfo {
    #[serde(default)]
    id: String,
    #[serde(default)]
    cwd: String,
}

#[derive(Deserialize)]
struct GrokChatLine {
    #[serde(rename = "type", default)]
    role: String,
    content: Option<MessageContent>,
}

/// Import Grok Build sessions (`~/.grok`) into the palace.
/// Wing="grok", stable drawer IDs `grok_{session_id}`.
pub fn import_grok(
    db: &Database,
    grok_home: &Path,
    embedder: Option<&Embedder>,
    full: bool,
) -> Result<usize> {
    let sessions = collect_grok_sessions(grok_home);
    let cfg = ImportConfig {
        source_key: "grok_sessions",
        wing: "grok",
        id_prefix: "grok_",
        full,
    };
    import_raw_sessions(db, &cfg, sessions, embedder)
}

/// Collect normalized sessions from a Grok home directory.
///
/// Layout: `sessions/<url-encoded-cwd>/<uuid>/` with `summary.json`
/// (`info.id`, `info.cwd`, `updated_at`, `num_chat_messages`) and
/// `chat_history.jsonl` lines of
/// `{type: system|user|assistant, content: string | [{type:"text",text}]}`.
pub fn collect_grok_sessions(grok_home: &Path) -> Vec<RawSession> {
    let dirs = find_grok_session_dirs(grok_home);
    let max_chars = session_max_chars();
    dirs.into_iter()
        .filter_map(|dir| parse_grok_session(&dir, max_chars))
        .collect()
}

fn find_grok_session_dirs(grok_home: &Path) -> Vec<PathBuf> {
    let mut session_dirs = Vec::new();
    let mut stack = vec![grok_home.join("sessions")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                if p.join("summary.json").is_file() {
                    session_dirs.push(p);
                } else {
                    stack.push(p);
                }
            }
        }
    }
    session_dirs.sort();
    session_dirs
}

fn parse_grok_session(dir: &Path, max_chars: usize) -> Option<RawSession> {
    let summary_text = std::fs::read_to_string(dir.join("summary.json")).ok()?;
    let summary: GrokSummary = serde_json::from_str(&summary_text).ok()?;
    if summary.num_chat_messages == 0 {
        return None;
    }
    let info = summary.info?;
    if info.id.is_empty() {
        return None;
    }

    let updated_at_ms = summary
        .updated_at
        .as_deref()
        .and_then(parse_rfc3339_ms)
        .unwrap_or(0);
    let turns = parse_grok_chat_history(dir);
    let body = head_tail_texts(&turns.assistant, max_chars);
    let content = format_session_content(&SessionDraft {
        id: &info.id,
        title: "",
        updated_at_ms,
        cwd: &info.cwd,
        tool_line: "",
        first_user: turns.user.first().map(String::as_str),
        summary: "",
        body: &body,
    });

    Some(RawSession {
        id: info.id,
        title: String::new(),
        updated_at_ms,
        content,
    })
}

fn parse_grok_chat_history(dir: &Path) -> ChatTurns {
    let mut turns = ChatTurns::default();
    let Ok(text) = std::fs::read_to_string(dir.join("chat_history.jsonl")) else {
        return turns;
    };
    for line in text.lines() {
        let Ok(msg) = serde_json::from_str::<GrokChatLine>(line) else {
            continue;
        };
        let bucket = match msg.role.as_str() {
            "user" => &mut turns.user,
            "assistant" => &mut turns.assistant,
            _ => continue, // system boilerplate never imported
        };
        push_content_texts(msg.content, false, bucket);
    }
    turns
}

// ── Zcode adapter ─────────────────────────────────────────────────────────────

/// Import Zcode CLI sessions (`~/.zcode/cli/db/db.sqlite`) into the palace.
/// Wing="zcode", stable drawer IDs `zc_{session_id}`.
pub fn import_zcode(
    db: &Database,
    zcode_db_path: &str,
    embedder: Option<&Embedder>,
    full: bool,
) -> Result<usize> {
    let sessions = collect_zcode_sessions(zcode_db_path)?;
    let cfg = ImportConfig {
        source_key: "zcode_sessions",
        wing: "zcode",
        id_prefix: "zc_",
        full,
    };
    import_raw_sessions(db, &cfg, sessions, embedder)
}

/// Collect normalized sessions from a Zcode database. The schema
/// (`session`/`message`/`part` with JSON `data`) matches `OpenCode`'s, so the
/// same extraction path is reused. The source DB is opened read-only.
pub fn collect_zcode_sessions(zcode_db_path: &str) -> Result<Vec<RawSession>> {
    let conn = open_readonly(zcode_db_path)?;
    collect_opencode_style(&conn)
}

// ── Antigravity adapter ───────────────────────────────────────────────────────

#[derive(Deserialize)]
struct AntigravityLine {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    content: Option<String>,
}

/// Import Antigravity sessions (`~/.gemini/antigravity/brain`) into the palace.
/// Wing="antigravity", stable drawer IDs `ag_{conversation_id}`.
pub fn import_antigravity(
    db: &Database,
    antigravity_home: &Path,
    embedder: Option<&Embedder>,
    full: bool,
) -> Result<usize> {
    let sessions = collect_antigravity_sessions(antigravity_home);
    let cfg = ImportConfig {
        source_key: "antigravity_sessions",
        wing: "antigravity",
        id_prefix: "ag_",
        full,
    };
    import_raw_sessions(db, &cfg, sessions, embedder)
}

/// Collect normalized user-facing sessions from an Antigravity `brain/` root.
///
/// Layout: `<brain>/<conversation-id>/.system_generated/logs/transcript.jsonl`.
/// Transcripts with no `USER_INPUT` lines (internal subagents) are skipped.
pub fn collect_antigravity_sessions(antigravity_home: &Path) -> Vec<RawSession> {
    let Ok(entries) = std::fs::read_dir(antigravity_home) else {
        return Vec::new();
    };
    let mut conv_dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    conv_dirs.sort();
    let max_chars = session_max_chars();
    conv_dirs
        .into_iter()
        .filter_map(|dir| parse_antigravity_session(&dir, max_chars))
        .collect()
}

fn parse_antigravity_session(conv_dir: &Path, max_chars: usize) -> Option<RawSession> {
    let conv_id = conv_dir.file_name()?.to_str()?.to_string();
    let transcript = conv_dir
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    let text = std::fs::read_to_string(&transcript).ok()?;
    let (turns, max_ts) = parse_antigravity_lines(&text);
    let first_user = turns.user.first()?;
    let updated_at_ms = if max_ts > 0 {
        max_ts
    } else {
        file_mtime_ms(&transcript)
    };
    let title = first_user
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(80)
        .collect::<String>();
    let body = head_tail_texts(&turns.assistant, max_chars);
    let content = format_session_content(&SessionDraft {
        id: &conv_id,
        title: &title,
        updated_at_ms,
        cwd: "",
        tool_line: "",
        first_user: Some(first_user.as_str()),
        summary: "",
        body: &body,
    });
    Some(RawSession {
        id: conv_id,
        title,
        updated_at_ms,
        content,
    })
}

fn parse_antigravity_lines(text: &str) -> (ChatTurns, i64) {
    let mut turns = ChatTurns::default();
    let mut max_ts = 0i64;
    for line in text.lines() {
        let Ok(entry) = serde_json::from_str::<AntigravityLine>(line) else {
            continue;
        };
        if let Some(ts) = entry.created_at.as_deref().and_then(parse_rfc3339_ms) {
            max_ts = max_ts.max(ts);
        }
        let Some(raw) = entry.content else {
            continue;
        };
        match entry.kind.as_str() {
            "USER_INPUT" => {
                let cleaned = strip_user_request_wrappers(&raw);
                if !cleaned.is_empty() {
                    turns.user.push(cleaned);
                }
            }
            "PLANNER_RESPONSE" => {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    turns.assistant.push(trimmed.to_string());
                }
            }
            _ => {}
        }
    }
    (turns, max_ts)
}

fn strip_user_request_wrappers(raw: &str) -> String {
    let without_meta = raw
        .split_once("<ADDITIONAL_METADATA>")
        .map_or(raw, |(head, _)| head);
    let inner = without_meta
        .replace("<USER_REQUEST>", "")
        .replace("</USER_REQUEST>", "");
    inner.trim().to_string()
}

fn file_mtime_ms(path: &Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

// ── Multi-source routing ──────────────────────────────────────────────────────

pub const SOURCE_NAMES: &[&str] = &["opencode", "codex", "grok", "zcode", "antigravity"];

/// Typed session source selector for CLI and MCP routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionSource {
    Auto,
    OpenCode,
    Codex,
    Grok,
    Zcode,
    Antigravity,
}

impl SessionSource {
    /// All concrete (non-`Auto`) session sources in canonical import order.
    pub const CONCRETE: [Self; 5] = [
        Self::OpenCode,
        Self::Codex,
        Self::Grok,
        Self::Zcode,
        Self::Antigravity,
    ];

    /// Parse a CLI or MCP source string into a typed [`SessionSource`].
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "auto" => Ok(Self::Auto),
            "opencode" => Ok(Self::OpenCode),
            "codex" => Ok(Self::Codex),
            "grok" => Ok(Self::Grok),
            "zcode" => Ok(Self::Zcode),
            "antigravity" => Ok(Self::Antigravity),
            other => anyhow::bail!(
                "InvalidSource: unknown session source '{other}' (expected one of: auto, {})",
                SOURCE_NAMES.join(", ")
            ),
        }
    }

    /// Canonical lowercase identifier for this source.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::OpenCode => "opencode",
            Self::Codex => "codex",
            Self::Grok => "grok",
            Self::Zcode => "zcode",
            Self::Antigravity => "antigravity",
        }
    }
}

/// Filesystem locations of every known session store, env-overridable.
pub struct SourcePaths {
    pub opencode_db: PathBuf,
    pub codex_home: PathBuf,
    pub grok_home: PathBuf,
    pub zcode_db: PathBuf,
    pub antigravity_home: PathBuf,
}

impl SourcePaths {
    /// Resolve store locations from env overrides or HOME defaults.
    pub fn resolve() -> Self {
        let home = std::env::var("HOME").unwrap_or_default();
        let env_path = |key: &str, default: PathBuf| -> PathBuf {
            std::env::var(key)
                .ok()
                .filter(|v| !v.is_empty())
                .map_or(default, PathBuf::from)
        };
        Self {
            opencode_db: env_path(
                "MEMPALACE_OPENCODE_DB",
                PathBuf::from(format!("{home}/.local/share/opencode/opencode.db")),
            ),
            codex_home: env_path(
                "MEMPALACE_CODEX_HOME",
                PathBuf::from(format!("{home}/.codex")),
            ),
            grok_home: env_path(
                "MEMPALACE_GROK_HOME",
                PathBuf::from(format!("{home}/.grok")),
            ),
            zcode_db: env_path(
                "MEMPALACE_ZCODE_DB",
                PathBuf::from(format!("{home}/.zcode/cli/db/db.sqlite")),
            ),
            antigravity_home: env_path(
                "MEMPALACE_ANTIGRAVITY_HOME",
                PathBuf::from(format!("{home}/.gemini/antigravity/brain")),
            ),
        }
    }

    fn exists(&self, source: SessionSource) -> bool {
        match source {
            SessionSource::Auto => false,
            SessionSource::OpenCode => self.opencode_db.is_file(),
            SessionSource::Codex => self.codex_home.join("sessions").is_dir(),
            SessionSource::Grok => self.grok_home.join("sessions").is_dir(),
            SessionSource::Zcode => self.zcode_db.is_file(),
            SessionSource::Antigravity => self.antigravity_home.is_dir(),
        }
    }
}

/// Import from one named source. Errors with `SourceNotFound` when the
/// store does not exist on disk.
pub fn import_one(
    db: &Database,
    source: &str,
    paths: &SourcePaths,
    embedder: Option<&Embedder>,
    full: bool,
) -> Result<(String, usize)> {
    let parsed = SessionSource::parse(source)?;
    import_source(db, parsed, paths, embedder, full)
}

fn import_source(
    db: &Database,
    source: SessionSource,
    paths: &SourcePaths,
    embedder: Option<&Embedder>,
    full: bool,
) -> Result<(String, usize)> {
    if source == SessionSource::Auto {
        anyhow::bail!(
            "InvalidSource: 'auto' is not a concrete source (expected one of: {})",
            SOURCE_NAMES.join(", ")
        );
    }
    let name = source.as_str();
    if !paths.exists(source) {
        anyhow::bail!("SourceNotFound: no '{name}' session store found on this machine");
    }
    let n = match source {
        SessionSource::Auto => unreachable!("handled above"),
        SessionSource::OpenCode => {
            import_sessions(db, &paths.opencode_db.to_string_lossy(), embedder, full)?
        }
        SessionSource::Codex => import_codex(db, &paths.codex_home, embedder, full)?,
        SessionSource::Grok => import_grok(db, &paths.grok_home, embedder, full)?,
        SessionSource::Zcode => {
            import_zcode(db, &paths.zcode_db.to_string_lossy(), embedder, full)?
        }
        SessionSource::Antigravity => {
            import_antigravity(db, &paths.antigravity_home, embedder, full)?
        }
    };
    Ok((name.to_string(), n))
}

/// Import from every store that exists. Missing stores are silently
/// skipped (auto mode must never fail just because a tool isn't installed).
/// Returns per-source imported counts in `SOURCE_NAMES` order.
#[allow(clippy::unnecessary_wraps)] // Public signature returns Result for caller compatibility with main.rs/mcp.rs.
pub fn import_auto(
    db: &Database,
    paths: &SourcePaths,
    embedder: Option<&Embedder>,
    full: bool,
) -> Result<ImportCounts> {
    let mut results = Vec::new();
    for source in SessionSource::CONCRETE {
        if paths.exists(source) {
            // A broken individual store shouldn't sink the whole auto run.
            match import_source(db, source, paths, embedder, full) {
                Ok((name, n)) => results.push((name, n)),
                Err(e) => log!("warn", "import from {} failed: {e}", source.as_str()),
            }
        }
    }
    Ok(results)
}

/// Validate/normalize an `index-sessions --source` CLI value.
/// Absent flag means "auto".
pub fn normalize_source_arg(raw: Option<&str>) -> Result<String> {
    SessionSource::parse(raw.unwrap_or("auto")).map(|s| s.as_str().to_string())
}

struct SessionRow {
    id: String,
    title: String,
    directory: String,
    time_updated: i64,
}

#[derive(Deserialize)]
struct TextPart {
    text: Option<String>,
}

/// Collect normalized sessions from an OpenCode/Zcode-style schema
/// (`session` + `message` + `part` tables, JSON `data` columns).
fn collect_opencode_style(conn: &Connection) -> Result<Vec<RawSession>> {
    let max_chars = session_max_chars();
    let mut stmt = conn.prepare(
        "SELECT id, title, directory, time_updated FROM session ORDER BY time_updated DESC",
    )?;
    let sessions: Vec<SessionRow> = stmt
        .query_map([], |row| {
            Ok(SessionRow {
                id: row.get(0)?,
                title: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                directory: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                time_updated: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok(sessions
        .into_iter()
        .map(|row| build_opencode_session(conn, row, max_chars))
        .collect())
}

fn build_opencode_session(conn: &Connection, session: SessionRow, max_chars: usize) -> RawSession {
    let tool_line = collect_tool_names(conn, &session.id);
    let first_msg = collect_first_user_message(conn, &session.id);
    let summary = session_summary(conn, &session.id);
    let body = collect_assistant_text(conn, &session.id, max_chars);

    let content = format_session_content(&SessionDraft {
        id: &session.id,
        title: &session.title,
        updated_at_ms: session.time_updated,
        cwd: &session.directory,
        tool_line: &tool_line,
        first_user: first_msg.as_deref(),
        summary: &summary,
        body: &body,
    });

    RawSession {
        id: session.id,
        title: session.title,
        updated_at_ms: session.time_updated,
        content,
    }
}

/// Convert millisecond unix timestamp to "YYYY-MM-DD HH:MM:SS".
fn millis_to_dt(millis: i64) -> String {
    let secs = millis.div_euclid(1_000);
    let days = secs.div_euclid(86_400);
    let time = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = time / 3_600;
    let min = (time % 3_600) / 60;
    let sec = time % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02}")
}

fn session_max_chars() -> usize {
    std::env::var("MEMPALACE_SESSION_MAX_CHARS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000)
}

/// Collect tool names used in the session.
fn collect_tool_names(conn: &Connection, session_id: &str) -> String {
    let sql = "SELECT DISTINCT json_extract(p.data, '$.name') FROM part p
               JOIN message m ON p.message_id = m.id
               WHERE p.session_id = ?1
               AND json_extract(m.data, '$.role') = 'assistant'
               AND json_extract(p.data, '$.type') = 'tool_use'
               AND json_extract(p.data, '$.name') IS NOT NULL
               ORDER BY 1";

    let names: Vec<String> = match conn.prepare(sql) {
        Ok(mut stmt) => stmt
            .query_map(params![session_id], |r| r.get::<_, Option<String>>(0))
            .ok()
            .map(|iter| iter.filter_map(|r| r.ok().flatten()).collect())
            .unwrap_or_default(),
        Err(_) => return String::new(),
    };

    if names.is_empty() {
        return String::new();
    }
    format!("Used tools: {}", names.join(", "))
}

/// Get the first user message text for session context.
fn collect_first_user_message(conn: &Connection, session_id: &str) -> Option<String> {
    let sql = "SELECT p.data FROM part p
               JOIN message m ON p.message_id = m.id
               WHERE p.session_id = ?1
               AND json_extract(m.data, '$.role') = 'user'
               AND json_extract(p.data, '$.type') = 'text'
               ORDER BY p.rowid ASC LIMIT 1";

    let data: Option<String> = conn
        .prepare(sql)
        .ok()
        .and_then(|mut s| s.query_row(params![session_id], |r| r.get(0)).ok());

    data.and_then(|part_json| {
        let part: TextPart = serde_json::from_str(&part_json).ok()?;
        let trimmed = part.text?.trim().to_string();
        (!trimmed.is_empty()).then_some(trimmed)
    })
}

/// Build a summary line with message and part counts.
fn session_summary(conn: &Connection, session_id: &str) -> String {
    let msg_count: i64 = conn
        .prepare("SELECT COUNT(*) FROM message WHERE session_id = ?1")
        .ok()
        .and_then(|mut s| s.query_row(params![session_id], |r| r.get(0)).ok())
        .unwrap_or(0);

    let part_count: i64 = conn
        .prepare("SELECT COUNT(*) FROM part WHERE session_id = ?1")
        .ok()
        .and_then(|mut s| s.query_row(params![session_id], |r| r.get(0)).ok())
        .unwrap_or(0);

    if msg_count == 0 && part_count == 0 {
        return String::new();
    }
    format!("Messages: {msg_count}, Parts: {part_count}")
}

/// Collect text snippets from a session: first ~half from the start (establishes topic),
/// last ~half from the end (shows outcome). This way even long sessions that drifted
/// topic have both context represented.
fn collect_assistant_text(conn: &Connection, session_id: &str, max_chars: usize) -> String {
    let sql = "SELECT p.data FROM part p
               JOIN message m ON p.message_id = m.id
               WHERE p.session_id = ?1
               AND json_extract(m.data, '$.role') = 'assistant'
               AND json_extract(p.data, '$.type') = 'text'
               ORDER BY p.rowid ASC";

    let all_parts: Vec<String> = match conn.prepare(sql) {
        Ok(mut stmt) => stmt
            .query_map(params![session_id], |r| r.get::<_, String>(0))
            .ok()
            .map(|iter| iter.filter_map(Result::ok).collect())
            .unwrap_or_default(),
        Err(e) => {
            log!("warn", "prepare failed for session {session_id}: {e}");
            return String::new();
        }
    };

    let texts: Vec<String> = all_parts
        .iter()
        .filter_map(|part_json| {
            let part: TextPart = serde_json::from_str(part_json).ok()?;
            let trimmed = part.text?.trim().to_string();
            (!trimmed.is_empty()).then_some(trimmed)
        })
        .collect();

    head_tail_texts(&texts, max_chars)
}

/// Compose a bounded body from ordered text snippets: first ~half of the
/// budget from the head, last ~half from the tail, joined by an ellipsis
/// when both are present. Shared by every source adapter.
pub(crate) fn head_tail_texts(texts: &[String], max_chars: usize) -> String {
    if texts.is_empty() {
        return String::new();
    }

    let half = max_chars / 2;
    let mut head = String::new();
    for t in texts {
        if head.len() >= half {
            break;
        }
        if !head.is_empty() {
            head.push('\n');
        }
        let remaining = half - head.len();
        head.push_str(&t.chars().take(remaining).collect::<String>());
    }

    let mut tail = String::new();
    for t in texts.iter().rev() {
        if tail.len() >= half {
            break;
        }
        let remaining = half - tail.len();
        let chunk: String = t.chars().take(remaining).collect();
        if !tail.is_empty() {
            tail.insert(0, '\n');
        }
        tail.insert_str(0, &chunk);
    }

    if head.len() + tail.len() <= max_chars && (tail.trim() == head.trim() || tail.is_empty()) {
        head
    } else {
        format!("{head}\n...\n{tail}")
    }
}

pub(crate) fn slugify(s: &str) -> String {
    let slug: String = s
        .chars()
        .map(|c| match c {
            'a'..='z' | '0'..='9' => c,
            'A'..='Z' => c.to_ascii_lowercase(),
            _ => '-',
        })
        .collect();

    let mut result = String::new();
    let mut last_dash = true;
    for c in slug.chars() {
        if c == '-' {
            if !last_dash {
                result.push('-');
                last_dash = true;
            }
        } else {
            result.push(c);
            last_dash = false;
        }
    }
    let result = result.trim_matches('-');
    if result.is_empty() {
        "session".to_string()
    } else {
        result.chars().take(64).collect()
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_slugify_replaces_spaces_with_dashes() {
        assert_eq!(slugify("Hello World"), "hello-world");
    }

    #[test]
    fn test_slugify_collapses_multiple_dashes() {
        assert_eq!(slugify("a--b"), "a-b");
    }

    #[test]
    fn test_slugify_max_64_chars() {
        let long = "a".repeat(100);
        let result = slugify(&long);
        assert!(result.len() <= 64);
        assert!(result.chars().all(|c| c == 'a'));
    }

    #[test]
    fn test_slugify_empty_string() {
        assert_eq!(slugify(""), "session");
    }

    #[test]
    fn test_slugify_special_chars() {
        // "Session: Memory?" → each char mapped:
        // S→s, e→e, s→s, s→s, i→i, o→o, n→n, :→-, space→-, M→m, e→e, m→m, o→o, r→r, y→y, ?→-
        // → "session--memory-" → collapse dashes → "session-memory-" → trim → "session-memory"
        assert_eq!(slugify("Session: Memory?"), "session-memory");
    }

    #[test]
    fn test_slugify_dots_become_dashes() {
        assert_eq!(
            slugify("2026-04-07T16:08:41.328Z"),
            "2026-04-07t16-08-41-328z"
        );
    }

    #[test]
    fn test_slugify_leading_trailing_dashes_trimmed() {
        assert_eq!(slugify("-hello-"), "hello");
    }

    #[test]
    fn test_slugify_mixed_case_and_numbers() {
        assert_eq!(slugify("TestRoom42"), "testroom42");
    }

    #[test]
    fn test_millis_to_dt_basic() {
        // 2026-05-05 18:08:06 UTC is approximately 1777975686000 ms
        let dt = millis_to_dt(1777975686000);
        assert!(dt.starts_with("2026-05-"));
        assert!(dt.contains(":"));
    }

    #[test]
    fn test_millis_to_dt_epoch() {
        let dt = millis_to_dt(0);
        assert_eq!(dt, "1970-01-01 00:00:00");
    }

    #[test]
    fn test_session_max_chars() {
        std::env::remove_var("MEMPALACE_SESSION_MAX_CHARS");
        assert_eq!(session_max_chars(), 3000);
        std::env::set_var("MEMPALACE_SESSION_MAX_CHARS", "1000");
        assert_eq!(session_max_chars(), 1000);
        std::env::remove_var("MEMPALACE_SESSION_MAX_CHARS");
    }

    // ── shared pipeline tests (26.1) ───────────────────────────────────────────

    fn test_db() -> (tempfile::TempDir, Database) {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Database::open(dir.path().to_str().unwrap()).unwrap();
        (dir, db)
    }

    fn raw(id: &str, title: &str, updated_ms: i64, content: &str) -> RawSession {
        RawSession {
            id: id.to_string(),
            title: title.to_string(),
            updated_at_ms: updated_ms,
            content: content.to_string(),
        }
    }

    #[test]
    fn test_import_pipeline_dedups_by_stable_id() {
        let (_dir, db) = test_db();
        let sessions = vec![raw(
            "abc123",
            "My Session",
            1_770_000_000_000,
            "hello world",
        )];
        let cfg = ImportConfig {
            source_key: "test_src",
            wing: "testwing",
            id_prefix: "tw_",
            full: false,
        };
        let n1 = import_raw_sessions(&db, &cfg, sessions.clone(), None).unwrap();
        assert_eq!(n1, 1);
        // Re-import identical content → skipped, not counted again.
        let full_cfg = ImportConfig { full: true, ..cfg };
        let n2 = import_raw_sessions(&db, &full_cfg, sessions, None).unwrap();
        assert_eq!(n2, 0);
        // Changed content with same stable ID → re-imported (updated), still one drawer.
        let changed = vec![raw(
            "abc123",
            "My Session",
            1_770_000_001_000,
            "changed body",
        )];
        let n3 = import_raw_sessions(&db, &full_cfg, changed, None).unwrap();
        assert_eq!(n3, 1);
        assert_eq!(db.get_drawer_count(), 1);
        assert!(db.get_drawer_content("tw_abc123").unwrap().is_some());
    }

    #[test]
    fn test_import_pipeline_updates_sync_state_to_max_ts() {
        let (_dir, db) = test_db();
        let cfg = ImportConfig {
            source_key: "sync_src",
            wing: "w",
            id_prefix: "p_",
            full: false,
        };
        let sessions = vec![
            raw("a", "A", 1_000, "content a"),
            raw("b", "B", 5_000, "content b"),
            raw("c", "C", 3_000, "content c"),
        ];
        import_raw_sessions(&db, &cfg, sessions, None).unwrap();
        assert_eq!(db.get_sync_state("sync_src"), 5_000);

        // Incremental run: only sessions strictly newer than cutoff are imported.
        let newer = vec![
            raw("d", "D", 5_000, "content d2"),
            raw("e", "E", 9_000, "content e"),
        ];
        let n = import_raw_sessions(&db, &cfg, newer, None).unwrap();
        assert_eq!(n, 1); // only "e" (d is at/below cutoff)
        assert_eq!(db.get_sync_state("sync_src"), 9_000);
    }

    /// Build a minimal OpenCode/Zcode-style source database for adapter tests.
    /// Returns the path to the created SQLite file.
    pub(crate) fn make_session_db(dir: &std::path::Path, file_name: &str) -> String {
        let path = dir.join(file_name);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (
                id text primary key,
                project_id text not null default '',
                directory text not null default '',
                title text not null default '',
                time_created integer not null,
                time_updated integer not null
            );
            CREATE TABLE message (
                id text primary key,
                session_id text not null,
                time_created integer not null,
                time_updated integer not null,
                data text not null
            );
            CREATE TABLE part (
                id text primary key,
                message_id text not null,
                session_id text not null,
                data text not null
            );",
        )
        .unwrap();
        path.to_str().unwrap().to_string()
    }

    pub(crate) fn insert_session(
        conn: &Connection,
        id: &str,
        title: &str,
        directory: &str,
        updated_ms: i64,
        user_text: &str,
        assistant_texts: &[&str],
    ) {
        conn.execute(
            "INSERT INTO session (id, title, directory, time_created, time_updated)
             VALUES (?1, ?2, ?3, ?4, ?4)",
            params![id, title, directory, updated_ms],
        )
        .unwrap();
        let msg_id = format!("msg_{id}");
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?3, ?4)",
            params![msg_id, id, updated_ms, format!(r#"{{"role":"user"}}"#)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, data) VALUES (?1, ?2, ?3, ?4)",
            params![format!("p1_{id}"), msg_id, id, json_part(user_text)],
        )
        .unwrap();
        for (i, t) in assistant_texts.iter().enumerate() {
            let mid = format!("msg_{id}_a{i}");
            conn.execute(
                "INSERT INTO message (id, session_id, time_created, time_updated, data)
                 VALUES (?1, ?2, ?3, ?3, ?4)",
                params![mid, id, updated_ms, format!(r#"{{"role":"assistant"}}"#)],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO part (id, message_id, session_id, data) VALUES (?1, ?2, ?3, ?4)",
                params![format!("pa{i}_{id}"), mid, id, json_part(t)],
            )
            .unwrap();
        }
    }

    fn json_part(text: &str) -> String {
        format!(
            r#"{{"type":"text","text":{}}}"#,
            serde_json::to_string(text).unwrap()
        )
    }

    // ── Codex adapter tests (26.2) ─────────────────────────────────────────────

    /// Create a fake ~/.codex layout: sessions/YYYY/MM/DD/rollout-*.jsonl
    /// plus session_index.jsonl. Returns the codex home path.
    fn make_codex_home(dir: &std::path::Path) -> String {
        let home = dir.join("codex");
        std::fs::create_dir_all(home.join("sessions/2026/08/01")).unwrap();
        home.to_str().unwrap().to_string()
    }

    fn write_rollout(home: &std::path::Path, name: &str, lines: &[String]) {
        let p = home.join("sessions/2026/08/01").join(name);
        std::fs::write(p, lines.join("\n") + "\n").unwrap();
    }

    fn meta_line(id: &str, cwd: &str, ts: &str) -> String {
        format!(
            r#"{{"timestamp":"{ts}","type":"session_meta","payload":{{"id":"{id}","timestamp":"{ts}","cwd":"{cwd}"}}}}"#
        )
    }

    fn msg_line(role: &str, text: &str, ts: &str) -> String {
        format!(
            r#"{{"timestamp":"{ts}","type":"response_item","payload":{{"type":"message","role":"{role}","content":[{{"type":"input_text","text":{}}}]}}}}"#,
            serde_json::to_string(text).unwrap()
        )
    }

    fn write_index(home: &std::path::Path, entries: &[String]) {
        let p = home.join("session_index.jsonl");
        std::fs::write(p, entries.join("\n") + "\n").unwrap();
    }

    #[test]
    fn test_codex_parse_rollout_yields_session() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home_s = make_codex_home(tmp.path());
        let home = std::path::Path::new(&home_s);
        write_rollout(
            home,
            "rollout-2026-08-01T10-00-00-11111111-2222-3333-4444-555555555555.jsonl",
            &[
                meta_line(
                    "11111111-2222-3333-4444-555555555555",
                    "/proj/api",
                    "2026-08-01T10:00:00.000Z",
                ),
                msg_line("user", "fix the login bug", "2026-08-01T10:00:05.000Z"),
                msg_line(
                    "assistant",
                    "I traced it to the token refresh path.",
                    "2026-08-01T10:00:20.000Z",
                ),
            ],
        );
        write_index(
            home,
            &[r#"{"id":"11111111-2222-3333-4444-555555555555","thread_name":"Fix login bug","updated_at":"2026-08-01T10:05:00.000000Z"}"#.to_string()],
        );

        let sessions = collect_codex_sessions(home);
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.id, "11111111-2222-3333-4444-555555555555");
        assert_eq!(s.title, "Fix login bug");
        assert!(s.content.contains("Directory: /proj/api"));
        assert!(s.content.contains("Session: Fix login bug"));
        assert!(s.content.contains("First message: fix the login bug"));
        assert!(s.content.contains("token refresh path"));
        // updated_at from index: 2026-08-01T10:05:00Z
        assert_eq!(s.updated_at_ms, 1_785_578_700_000);
    }

    #[test]
    fn test_codex_skips_malformed_lines() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home_s = make_codex_home(tmp.path());
        let home = std::path::Path::new(&home_s);
        write_rollout(
            home,
            "rollout-2026-08-01T10-00-00-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl",
            &[
                "this is not json".to_string(),
                r#"{"unexpected":"shape"}"#.to_string(),
                meta_line(
                    "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
                    "/x",
                    "2026-08-01T09:00:00.000Z",
                ),
                r#"{"timestamp":"x","type":"response_item","payload":{"type":"function_call"}}"#
                    .to_string(),
                msg_line("user", "still works", "2026-08-01T09:00:10.000Z"),
            ],
        );
        let sessions = collect_codex_sessions(home);
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].content.contains("still works"));
    }

    #[test]
    fn test_codex_developer_role_excluded() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home_s = make_codex_home(tmp.path());
        let home = std::path::Path::new(&home_s);
        write_rollout(
            home,
            "rollout-2026-08-01T10-00-00-11112222-3333-4444-5555-666666666666.jsonl",
            &[
                meta_line(
                    "11112222-3333-4444-5555-666666666666",
                    "/p",
                    "2026-08-01T10:00:00.000Z",
                ),
                msg_line(
                    "developer",
                    "<permissions instructions> SECRET BOILERPLATE",
                    "2026-08-01T10:00:01.000Z",
                ),
                msg_line(
                    "system",
                    "You are Codex SECRET BOILERPLATE",
                    "2026-08-01T10:00:02.000Z",
                ),
                msg_line("user", "real question", "2026-08-01T10:00:03.000Z"),
            ],
        );
        let sessions = collect_codex_sessions(home);
        assert_eq!(sessions.len(), 1);
        assert!(!sessions[0].content.contains("BOILERPLATE"));
        assert!(sessions[0].content.contains("real question"));
    }

    #[test]
    fn test_codex_incremental_sync_uses_index_updated_at() {
        let (_dir, db) = test_db();
        let tmp = tempfile::TempDir::new().unwrap();
        let home_s = make_codex_home(tmp.path());
        let home = std::path::Path::new(&home_s);
        write_rollout(
            home,
            "rollout-2026-08-01T10-00-00-aaaa1111-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl",
            &[
                meta_line(
                    "aaaa1111-bbbb-cccc-dddd-eeeeeeeeeeee",
                    "/p",
                    "2026-08-01T10:00:00.000Z",
                ),
                msg_line("user", "q1", "2026-08-01T10:00:03.000Z"),
            ],
        );
        write_index(
            home,
            &[r#"{"id":"aaaa1111-bbbb-cccc-dddd-eeeeeeeeeeee","thread_name":"t1","updated_at":"2026-08-01T10:30:00.000000Z"}"#.to_string()],
        );

        let n1 = import_codex(&db, home, None, false).unwrap();
        assert_eq!(n1, 1);

        // Re-run without changes → nothing new.
        let n2 = import_codex(&db, home, None, false).unwrap();
        assert_eq!(n2, 0);

        // Index reports a newer update for the same session → re-imported (updated).
        write_index(
            home,
            &[r#"{"id":"aaaa1111-bbbb-cccc-dddd-eeeeeeeeeeee","thread_name":"t1 renamed","updated_at":"2026-08-02T10:30:00.000000Z"}"#.to_string()],
        );
        let n3 = import_codex(&db, home, None, false).unwrap();
        assert_eq!(n3, 1);
        assert_eq!(db.get_drawer_count(), 1); // stable ID, no duplicate
    }

    #[test]
    fn test_codex_stable_id_dedup() {
        let (_dir, db) = test_db();
        let tmp = tempfile::TempDir::new().unwrap();
        let home_s = make_codex_home(tmp.path());
        let home = std::path::Path::new(&home_s);
        write_rollout(
            home,
            "rollout-2026-08-01T10-00-00-dddd1111-2222-3333-4444-555555555555.jsonl",
            &[
                meta_line(
                    "dddd1111-2222-3333-4444-555555555555",
                    "/p",
                    "2026-08-01T10:00:00.000Z",
                ),
                msg_line("user", "dedup me", "2026-08-01T10:00:03.000Z"),
            ],
        );
        let n1 = import_codex(&db, home, None, true).unwrap();
        let n2 = import_codex(&db, home, None, true).unwrap();
        assert_eq!(n1, 1);
        assert_eq!(n2, 0);
        assert_eq!(db.get_drawer_count(), 1);
        assert!(db
            .get_drawer_content("codex_dddd1111-2222-3333-4444-555555555555")
            .unwrap()
            .is_some());
    }

    // ── Grok Build adapter tests (26.3) ────────────────────────────────────────

    /// Create a fake ~/.grok/sessions/<encoded-cwd>/<uuid>/ session dir.
    fn make_grok_session(
        grok_home: &std::path::Path,
        uuid: &str,
        summary_json: &str,
        chat_lines: &[String],
    ) {
        let dir = grok_home.join("sessions/%2FUsers%2Fvds").join(uuid);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("summary.json"), summary_json).unwrap();
        if !chat_lines.is_empty() {
            let mut body = String::new();
            for l in chat_lines {
                let _ = writeln!(body, "{l}");
            }
            std::fs::write(dir.join("chat_history.jsonl"), body).unwrap();
        }
    }

    fn grok_summary(id: &str, num_msgs: i64) -> String {
        format!(
            r#"{{"info":{{"id":"{id}","cwd":"/Users/vds"}},"session_summary":"","created_at":"2026-08-08T12:29:50.440630Z","updated_at":"2026-08-08T12:31:00.000000Z","num_messages":0,"num_chat_messages":{num_msgs}}}"#
        )
    }

    fn grok_chat(role: &str, content: serde_json::Value) -> String {
        format!(
            r#"{{"type":"{role}","content":{}}}"#,
            serde_json::to_string(&content).unwrap()
        )
    }

    #[test]
    fn test_grok_parse_summary_and_chat_history() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("grok");
        make_grok_session(
            &home,
            "019fe159-db8e-7f82-a5cc-c7c1ba2786c9",
            &grok_summary("019fe159-db8e-7f82-a5cc-c7c1ba2786c9", 2),
            &[
                grok_chat(
                    "user",
                    serde_json::json!([{"type":"text","text":"profile the rust binary"}]),
                ),
                grok_chat(
                    "assistant",
                    serde_json::json!([{"type":"text","text":"Used instruments for sampling."}]),
                ),
            ],
        );
        let sessions = collect_grok_sessions(&home);
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.id, "019fe159-db8e-7f82-a5cc-c7c1ba2786c9");
        assert!(s.content.contains("Directory: /Users/vds"));
        // updated_at 2026-08-08T12:31:00Z
        assert_eq!(s.updated_at_ms, 1_786_192_260_000);
        assert!(s.content.contains("First message: profile the rust binary"));
        assert!(s.content.contains("instruments for sampling"));
    }

    #[test]
    fn test_grok_handles_string_and_array_content() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("grok");
        make_grok_session(
            &home,
            "aaaa0000-0000-0000-0000-000000000001",
            &grok_summary("aaaa0000-0000-0000-0000-000000000001", 2),
            &[
                grok_chat("user", serde_json::json!("plain string question")),
                grok_chat("assistant", serde_json::json!("plain string answer")),
            ],
        );
        let sessions = collect_grok_sessions(&home);
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].content.contains("plain string answer"));
        assert!(sessions[0].content.contains("plain string question"));
    }

    #[test]
    fn test_grok_system_role_excluded() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("grok");
        make_grok_session(
            &home,
            "bbbb0000-0000-0000-0000-000000000002",
            &grok_summary("bbbb0000-0000-0000-0000-000000000002", 2),
            &[
                grok_chat(
                    "system",
                    serde_json::json!("You are Grok SECRET BOILERPLATE"),
                ),
                grok_chat("user", serde_json::json!("visible question")),
            ],
        );
        let sessions = collect_grok_sessions(&home);
        assert_eq!(sessions.len(), 1);
        assert!(!sessions[0].content.contains("BOILERPLATE"));
        assert!(sessions[0].content.contains("visible question"));
    }

    #[test]
    fn test_grok_skips_zero_message_sessions() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("grok");
        make_grok_session(
            &home,
            "cccc0000-0000-0000-0000-000000000003",
            &grok_summary("cccc0000-0000-0000-0000-000000000003", 0),
            &[],
        );
        let sessions = collect_grok_sessions(&home);
        assert!(sessions.is_empty());
    }

    #[test]
    fn test_grok_stable_id_dedup() {
        let (_dir, db) = test_db();
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("grok");
        make_grok_session(
            &home,
            "dddd0000-0000-0000-0000-000000000004",
            &grok_summary("dddd0000-0000-0000-0000-000000000004", 2),
            &[grok_chat("user", serde_json::json!("grok dedup"))],
        );
        let n1 = import_grok(&db, &home, None, true).unwrap();
        let n2 = import_grok(&db, &home, None, true).unwrap();
        assert_eq!(n1, 1);
        assert_eq!(n2, 0);
        assert_eq!(db.get_drawer_count(), 1);
        assert!(db
            .get_drawer_content("grok_dddd0000-0000-0000-0000-000000000004")
            .unwrap()
            .is_some());
    }

    // ── Zcode adapter tests (26.4) ─────────────────────────────────────────────

    #[test]
    fn test_zcode_parse_sessions_from_sqlite() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = make_session_db(tmp.path(), "zcode.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            insert_session(
                &conn,
                "sess-1",
                "Explore the Rust codebase",
                "/Users/vds/ZCodeProject",
                1_786_200_000_000,
                "what does the importer do?",
                &["It normalizes sessions into drawers."],
            );
        }
        let sessions = collect_zcode_sessions(&db_path).unwrap();
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.id, "sess-1");
        assert_eq!(s.title, "Explore the Rust codebase");
        assert!(s.content.contains("Directory: /Users/vds/ZCodeProject"));
        assert_eq!(s.updated_at_ms, 1_786_200_000_000);
        assert!(s.content.contains("Session: Explore the Rust codebase"));
        assert!(s.content.contains("normalizes sessions"));
    }

    #[test]
    fn test_zcode_message_data_json_extraction() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = make_session_db(tmp.path(), "zcode.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            insert_session(
                &conn,
                "sess-2",
                "T",
                "/d",
                1_000,
                "user text here",
                &["assistant text here"],
            );
            // Malformed JSON in a part must not break extraction.
            conn.execute(
                "INSERT INTO message (id, session_id, time_created, time_updated, data)
                 VALUES ('msg_sess-2_x', 'sess-2', 1000, 1000, '{\"role\":\"assistant\"}')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO part (id, message_id, session_id, data)
                 VALUES ('bad1', 'msg_sess-2_x', 'sess-2', 'not json at all')",
                [],
            )
            .unwrap();
        }
        let sessions = collect_zcode_sessions(&db_path).unwrap();
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].content.contains("assistant text here"));
        assert!(!sessions[0].content.contains("not json"));
    }

    #[test]
    fn test_zcode_incremental_sync() {
        let (_dir, db) = test_db();
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = make_session_db(tmp.path(), "zcode.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            insert_session(&conn, "s1", "Old", "/d", 1_000, "q", &["a"]);
        }
        let n1 = import_zcode(&db, &db_path, None, false).unwrap();
        assert_eq!(n1, 1);

        {
            let conn = Connection::open(&db_path).unwrap();
            insert_session(&conn, "s2", "Newer", "/d", 5_000, "q2", &["a2"]);
        }
        let n2 = import_zcode(&db, &db_path, None, false).unwrap();
        assert_eq!(n2, 1); // only s2
        assert_eq!(db.get_sync_state("zcode_sessions"), 5_000);
    }

    #[test]
    fn test_zcode_stable_id_dedup() {
        let (_dir, db) = test_db();
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = make_session_db(tmp.path(), "zcode.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            insert_session(&conn, "s9", "Same", "/d", 1_000, "q", &["a"]);
        }
        let n1 = import_zcode(&db, &db_path, None, true).unwrap();
        let n2 = import_zcode(&db, &db_path, None, true).unwrap();
        assert_eq!(n1, 1);
        assert_eq!(n2, 0);
        assert_eq!(db.get_drawer_count(), 1);
        assert!(db.get_drawer_content("zc_s9").unwrap().is_some());
    }

    // ── Multi-source routing tests (26.5) ──────────────────────────────────────

    fn fixture_paths(tmp: &tempfile::TempDir, with_stores: &[&str]) -> SourcePaths {
        let root = tmp.path();
        // Build a codex store when requested.
        if with_stores.contains(&"codex") {
            let home = make_codex_home(root);
            write_rollout(
                std::path::Path::new(&home),
                "rollout-2026-08-01T10-00-00-99990000-1111-2222-3333-444444444444.jsonl",
                &[
                    meta_line(
                        "99990000-1111-2222-3333-444444444444",
                        "/p",
                        "2026-08-01T10:00:00.000Z",
                    ),
                    msg_line("user", "route codex", "2026-08-01T10:00:03.000Z"),
                ],
            );
        }
        if with_stores.contains(&"grok") {
            let home = root.join("grok");
            make_grok_session(
                &home,
                "88880000-0000-0000-0000-000000000005",
                &grok_summary("88880000-0000-0000-0000-000000000005", 2),
                &[grok_chat("user", serde_json::json!("route grok"))],
            );
        }
        let zcode_db: PathBuf = if with_stores.contains(&"zcode") {
            let p = make_session_db(root, "routing-zcode.db");
            {
                let conn = Connection::open(&p).unwrap();
                insert_session(&conn, "route-1", "Route Zcode", "/d", 1_000, "q", &["a"]);
            }
            PathBuf::from(p)
        } else {
            root.join("no-zcode.db")
        };
        let opencode_db: PathBuf = if with_stores.contains(&"opencode") {
            let p = make_session_db(root, "routing-opencode.db");
            {
                let conn = Connection::open(&p).unwrap();
                insert_session(
                    &conn,
                    "oc-route-1",
                    "Route OpenCode",
                    "/d",
                    1_000,
                    "q",
                    &["a"],
                );
            }
            PathBuf::from(p)
        } else {
            root.join("no-opencode.db")
        };
        if with_stores.contains(&"antigravity") {
            let ag_home = root.join("antigravity");
            write_antigravity_transcript(
                &ag_home,
                "ag-route-1",
                &[
                    r#"{"type":"USER_INPUT","created_at":"2026-08-01T10:00:00Z","content":"<USER_REQUEST>\nroute antigravity\n</USER_REQUEST>"}"#,
                    r#"{"type":"PLANNER_RESPONSE","created_at":"2026-08-01T10:00:02Z","content":"routed ok"}"#,
                ],
            );
        }
        SourcePaths {
            opencode_db,
            codex_home: if with_stores.contains(&"codex") {
                root.join("codex")
            } else {
                root.join("no-codex")
            },
            grok_home: if with_stores.contains(&"grok") {
                root.join("grok")
            } else {
                root.join("no-grok")
            },
            zcode_db,
            antigravity_home: if with_stores.contains(&"antigravity") {
                root.join("antigravity")
            } else {
                root.join("no-antigravity")
            },
        }
    }

    #[test]
    fn test_mcp_import_source_param_routes() {
        for source in SOURCE_NAMES {
            let (_dir, db) = test_db();
            let tmp = tempfile::TempDir::new().unwrap();
            let paths = fixture_paths(&tmp, &[source]);
            let (name, n) = import_one(&db, source, &paths, None, true).unwrap();
            assert_eq!(name.as_str(), *source);
            assert_eq!(n, 1, "source {source} should import its fixture session");
        }
    }

    #[test]
    fn test_mcp_import_auto_skips_missing_stores() {
        let (_dir, db) = test_db();
        let tmp = tempfile::TempDir::new().unwrap();
        // No stores exist at all → auto succeeds with zero results.
        let empty = fixture_paths(&tmp, &[]);
        let results = import_auto(&db, &empty, None, false).unwrap();
        assert!(results.is_empty());

        // Only two of four stores exist → only those appear.
        let tmp2 = tempfile::TempDir::new().unwrap();
        let partial = fixture_paths(&tmp2, &["codex", "zcode"]);
        let mut results = import_auto(&db, &partial, None, false).unwrap();
        results.sort();
        assert_eq!(
            results,
            vec![("codex".to_string(), 1), ("zcode".to_string(), 1),]
        );
    }

    #[test]
    fn test_mcp_import_explicit_missing_store_errors() {
        let (_dir, db) = test_db();
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = fixture_paths(&tmp, &[]);
        let err = import_one(&db, "codex", &paths, None, false).unwrap_err();
        assert!(err.to_string().contains("SourceNotFound"), "got: {err}");
        let err = import_one(&db, "bogus", &paths, None, false).unwrap_err();
        assert!(err.to_string().contains("InvalidSource"), "got: {err}");
    }

    #[test]
    fn test_tools_json_import_sessions_documents_sources() {
        let tools = crate::mcp::TOOLS_JSON;
        assert!(tools.contains("\"mempalace_import_sessions\""));
        assert!(tools.contains("\"source\""));
        for s in SOURCE_NAMES {
            assert!(tools.contains(s), "TOOLS_JSON missing source name {s}");
        }
        assert!(tools.contains("\"auto\""));
    }

    // ── CLI flag tests (26.6) ──────────────────────────────────────────────────

    #[test]
    fn test_cli_index_sessions_source_flag() {
        assert_eq!(normalize_source_arg(None).unwrap(), "auto");
        for s in SOURCE_NAMES {
            assert_eq!(normalize_source_arg(Some(s)).unwrap(), *s);
        }
        let err = normalize_source_arg(Some("claude")).unwrap_err();
        assert!(err.to_string().contains("InvalidSource"), "got: {err}");
    }

    // ── Track 32A TDD tests ────────────────────────────────────────────────────

    #[test]
    fn codex_response_item_messages_parsed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home_s = make_codex_home(tmp.path());
        let home = std::path::Path::new(&home_s);

        // Rollout 1: newer Codex response_item (input_text, output_text, text)
        // plus duplicate event_msg records and excluded developer/system roles.
        write_rollout(
            home,
            "rollout-2026-08-01T10-00-00-aaaa0001-0000-0000-0000-000000000001.jsonl",
            &[
                meta_line(
                    "aaaa0001-0000-0000-0000-000000000001",
                    "/proj/codex-new",
                    "2026-08-01T10:00:00.000Z",
                ),
                msg_line(
                    "developer",
                    "DEVELOPER_SECRET_PROMPT",
                    "2026-08-01T10:00:01.000Z",
                ),
                msg_line(
                    "system",
                    "SYSTEM_SECRET_PROMPT",
                    "2026-08-01T10:00:02.000Z",
                ),
                r#"{"timestamp":"2026-08-01T10:00:03.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"refactor parser"}]}}"#.to_string(),
                r#"{"timestamp":"2026-08-01T10:00:04.000Z","type":"event_msg","payload":{"type":"user_message","message":"refactor parser"}}"#.to_string(),
                r#"{"timestamp":"2026-08-01T10:00:05.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Replaced Value traversal."},{"type":"text","text":"All tests pass."}]}}"#.to_string(),
                r#"{"timestamp":"2026-08-01T10:00:06.000Z","type":"event_msg","payload":{"type":"agent_message","message":"Replaced Value traversal."}}"#.to_string(),
            ],
        );

        // Rollout 2: legacy event_msg-only rollout still parses cleanly.
        write_rollout(
            home,
            "rollout-2026-08-01T11-00-00-bbbb0002-0000-0000-0000-000000000002.jsonl",
            &[
                meta_line(
                    "bbbb0002-0000-0000-0000-000000000002",
                    "/proj/codex-legacy",
                    "2026-08-01T11:00:00.000Z",
                ),
                r#"{"timestamp":"2026-08-01T11:00:01.000Z","type":"event_msg","payload":{"type":"user_message","message":"legacy question"}}"#.to_string(),
                r#"{"timestamp":"2026-08-01T11:00:02.000Z","type":"event_msg","payload":{"type":"agent_message","message":"legacy answer"}}"#.to_string(),
            ],
        );

        let sessions = collect_codex_sessions(home);
        assert_eq!(sessions.len(), 2);

        let s1 = sessions
            .iter()
            .find(|s| s.id == "aaaa0001-0000-0000-0000-000000000001")
            .unwrap();
        assert!(!s1.content.contains("DEVELOPER_SECRET_PROMPT"));
        assert!(!s1.content.contains("SYSTEM_SECRET_PROMPT"));
        assert!(s1.content.contains("First message: refactor parser"));
        assert!(s1.content.contains("Replaced Value traversal."));
        assert!(s1.content.contains("All tests pass."));
        assert_eq!(
            s1.content.matches("Replaced Value traversal.").count(),
            1,
            "response_item and event_msg must not duplicate text"
        );

        let s2 = sessions
            .iter()
            .find(|s| s.id == "bbbb0002-0000-0000-0000-000000000002")
            .unwrap();
        assert!(s2.content.contains("First message: legacy question"));
        assert!(s2.content.contains("legacy answer"));
    }

    #[test]
    fn worktree_path_collapses_to_parent_wing() {
        assert_eq!(
            normalize_worktree_path("/Users/vds/proj/.worktrees/feat-a"),
            "/Users/vds/proj"
        );
        assert_eq!(
            normalize_worktree_path("/Users/vds/proj/.claude/worktrees/agent-1"),
            "/Users/vds/proj"
        );
        assert_eq!(
            normalize_worktree_path("/Users/vds/proj/.claude/worktrees/agent-1/src"),
            "/Users/vds/proj"
        );
        assert_eq!(
            normalize_worktree_path("/Users/vds/proj"),
            "/Users/vds/proj"
        );

        // End-to-end: Codex rollout with worktree cwd collapses Directory line.
        let tmp = tempfile::TempDir::new().unwrap();
        let home_s = make_codex_home(tmp.path());
        let home = std::path::Path::new(&home_s);
        write_rollout(
            home,
            "rollout-2026-08-01T10-00-00-cccc0003-0000-0000-0000-000000000003.jsonl",
            &[
                meta_line(
                    "cccc0003-0000-0000-0000-000000000003",
                    "/Users/vds/mempalace/.claude/worktrees/track-32a",
                    "2026-08-01T10:00:00.000Z",
                ),
                msg_line("user", "worktree test", "2026-08-01T10:00:01.000Z"),
            ],
        );
        let codex = collect_codex_sessions(home);
        assert_eq!(codex.len(), 1);
        assert!(codex[0]
            .content
            .contains("Directory: /Users/vds/mempalace\n"));
        assert!(!codex[0].content.contains(".claude/worktrees"));

        // End-to-end: Zcode/OpenCode session with .worktrees directory collapses.
        let db_path = make_session_db(tmp.path(), "wt-zcode.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            insert_session(
                &conn,
                "wt-1",
                "Worktree Session",
                "/Users/vds/mempalace/.worktrees/branch-1",
                1_000,
                "hi",
                &["hello"],
            );
        }
        let zc = collect_zcode_sessions(&db_path).unwrap();
        assert_eq!(zc.len(), 1);
        assert!(zc[0].content.contains("Directory: /Users/vds/mempalace\n"));
        assert!(!zc[0].content.contains(".worktrees"));
    }

    #[test]
    fn session_source_enum_routing() {
        assert_eq!(SessionSource::parse("auto").unwrap(), SessionSource::Auto);
        assert_eq!(
            SessionSource::parse("opencode").unwrap(),
            SessionSource::OpenCode
        );
        assert_eq!(SessionSource::parse("codex").unwrap(), SessionSource::Codex);
        assert_eq!(SessionSource::parse("grok").unwrap(), SessionSource::Grok);
        assert_eq!(SessionSource::parse("zcode").unwrap(), SessionSource::Zcode);
        assert_eq!(
            SessionSource::parse("antigravity").unwrap(),
            SessionSource::Antigravity
        );
        assert!(SessionSource::parse("unknown")
            .unwrap_err()
            .to_string()
            .contains("InvalidSource"));

        // Serde lowercase round-trip.
        for src in [
            SessionSource::Auto,
            SessionSource::OpenCode,
            SessionSource::Codex,
            SessionSource::Grok,
            SessionSource::Zcode,
            SessionSource::Antigravity,
        ] {
            let json = serde_json::to_string(&src).unwrap();
            assert_eq!(json, format!("\"{}\"", src.as_str()));
            let back: SessionSource = serde_json::from_str(&json).unwrap();
            assert_eq!(back, src);
        }

        // Exhaustive routing via import_one rejects "auto" and routes all concrete sources.
        let (_dir, db) = test_db();
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = fixture_paths(&tmp, &["codex"]);
        assert!(import_one(&db, "auto", &paths, None, false)
            .unwrap_err()
            .to_string()
            .contains("InvalidSource"));
        let (name, count) = import_one(&db, "codex", &paths, None, true).unwrap();
        assert_eq!(name, "codex");
        assert_eq!(count, 1);
    }

    // ── Antigravity adapter tests ─────────────────────────────────────────────

    fn write_antigravity_transcript(home: &std::path::Path, conv_id: &str, lines: &[&str]) {
        let dir = home.join(conv_id).join(".system_generated").join("logs");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("transcript.jsonl"), lines.join("\n")).unwrap();
    }

    #[test]
    fn antigravity_parses_user_and_planner_and_strips_tags() {
        let (_dir, db) = test_db();
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("brain");
        write_antigravity_transcript(
            &home,
            "conv-1111-aaaa",
            &[
                r#"{"type":"USER_INPUT","created_at":"2026-12-10T10:00:00Z","content":"<USER_REQUEST>\nFix clippy rules in mempalace\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time: 2026\n</ADDITIONAL_METADATA>"}"#,
                r#"{"type":"SYSTEM_MESSAGE","created_at":"2026-12-10T10:00:01Z","content":"HIDDEN_SYSTEM_BOILERPLATE"}"#,
                r#"{"type":"GENERIC","created_at":"2026-12-10T10:00:02Z","content":"HIDDEN_GENERIC_TOOL_LOG"}"#,
                r#"{"type":"PLANNER_RESPONSE","created_at":"2026-12-10T10:00:05Z","thinking":"HIDDEN_THINKING","content":"Added clippy.toml and updated Cargo.toml."}"#,
                "not valid json",
            ],
        );

        let n = import_antigravity(&db, &home, None, false).unwrap();
        assert_eq!(n, 1);

        let drawer = db.get_drawer("ag_conv-1111-aaaa").unwrap();
        assert_eq!(drawer.wing, "antigravity");
        assert!(drawer
            .content
            .contains("First message: Fix clippy rules in mempalace"));
        assert!(drawer
            .content
            .contains("Added clippy.toml and updated Cargo.toml."));
        assert!(!drawer.content.contains("<USER_REQUEST>"));
        assert!(!drawer.content.contains("ADDITIONAL_METADATA"));
        assert!(!drawer.content.contains("HIDDEN_SYSTEM_BOILERPLATE"));
        assert!(!drawer.content.contains("HIDDEN_GENERIC_TOOL_LOG"));
        assert!(!drawer.content.contains("HIDDEN_THINKING"));
    }

    #[test]
    fn antigravity_skips_subagent_transcripts_without_user_input() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("brain");
        write_antigravity_transcript(
            &home,
            "subagent-only-1",
            &[
                r#"{"type":"SYSTEM_MESSAGE","created_at":"2026-12-10T10:00:00Z","content":"subagent prompt"}"#,
                r#"{"type":"PLANNER_RESPONSE","created_at":"2026-12-10T10:00:05Z","content":"Subagent report."}"#,
            ],
        );

        let sessions = collect_antigravity_sessions(&home);
        assert!(
            sessions.is_empty(),
            "subagent runs without USER_INPUT should be skipped"
        );
    }

    #[test]
    fn antigravity_incremental_and_dedup() {
        let (_dir, db) = test_db();
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("brain");
        write_antigravity_transcript(
            &home,
            "conv-inc-1",
            &[
                r#"{"type":"USER_INPUT","created_at":"2026-12-10T10:00:00Z","content":"<USER_REQUEST>\nHello\n</USER_REQUEST>"}"#,
                r#"{"type":"PLANNER_RESPONSE","created_at":"2026-12-10T10:00:05Z","content":"Hi there."}"#,
            ],
        );

        assert_eq!(import_antigravity(&db, &home, None, false).unwrap(), 1);
        assert_eq!(import_antigravity(&db, &home, None, false).unwrap(), 0);
        // Full re-run with identical content still deduplicates to 0.
        assert_eq!(import_antigravity(&db, &home, None, true).unwrap(), 0);

        // New message bumps timestamp -> incremental import picks it up.
        write_antigravity_transcript(
            &home,
            "conv-inc-1",
            &[
                r#"{"type":"USER_INPUT","created_at":"2026-12-10T10:00:00Z","content":"<USER_REQUEST>\nHello\n</USER_REQUEST>"}"#,
                r#"{"type":"PLANNER_RESPONSE","created_at":"2026-12-10T10:00:05Z","content":"Hi there."}"#,
                r#"{"type":"PLANNER_RESPONSE","created_at":"2026-12-10T10:01:00Z","content":"Follow-up reply."}"#,
            ],
        );
        assert_eq!(import_antigravity(&db, &home, None, false).unwrap(), 1);
    }
}
