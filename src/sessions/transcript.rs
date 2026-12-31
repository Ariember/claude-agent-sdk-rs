//! Claude Code transcript metadata, active message chain and offline branching.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
    time::UNIX_EPOCH,
};

use serde_json::{Value, json};
use uuid::Uuid;

use super::{SessionInfo, SessionMessage, SessionMessageKind};
use crate::{Error, Result};

pub(super) const METADATA_WINDOW: usize = 64 * 1024;
const MAX_FIRST_PROMPT_CHARS: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChainMode {
    Main,
    Subagent,
}

pub(super) struct ExtractedMetadata {
    pub(super) info: Option<SessionInfo>,
    pub(super) cwd: Option<String>,
}

// Metadata needs only the beginning and end of large transcripts. Read through
// the line boundary so UTF-8 text and individual messages are never split.
fn read_entries(
    path: &Path,
    metadata_size: Option<u64>,
    mut visit: impl FnMut(Value) -> Result<()>,
) -> Result<()> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut line = String::new();
    let mut offset = 0;
    let mut line_no = 0;
    let mut skipped = false;
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        offset += n as u64;
        line_no += 1;
        let row = line.trim_start_matches('\u{feff}').trim();
        if !row.is_empty() {
            let entry = serde_json::from_str(row).map_err(|error| {
                if skipped {
                    Error::Protocol("invalid JSON in session transcript tail")
                } else {
                    Error::Json {
                        line: line_no,
                        column: error.column(),
                        category: error.classify(),
                    }
                }
            })?;
            visit(entry)?;
        }
        if let Some(size) = metadata_size
            && !skipped
            && offset >= METADATA_WINDOW as u64
            && size.saturating_sub(offset) > METADATA_WINDOW as u64
        {
            reader.seek(SeekFrom::Start(size - METADATA_WINDOW as u64 - 1))?;
            reader.skip_until(b'\n')?;
            skipped = true;
        }
    }
    Ok(())
}

#[derive(Default)]
struct InfoBuilder {
    seen_any: bool,
    sidechain: bool,
    cwd: Option<String>,
    git_branch: Option<String>,
    first_prompt: Option<String>,
    command: Option<String>,
    custom_title: Option<String>,
    auto_title: Option<String>,
    last_prompt: Option<String>,
    tag: Option<String>,
    created_at: Option<u64>,
    latest_timestamp: Option<u64>,
}

impl InfoBuilder {
    fn observe(&mut self, row: &Value) -> Result<()> {
        if !row.is_object() {
            return Err(Error::Protocol("invalid stored transcript entry"));
        }
        if !self.seen_any {
            self.sidechain = row["isSidechain"] == true;
            self.seen_any = true;
        }
        if self.cwd.is_none() {
            self.cwd = field(row, "cwd");
        }
        let ts = &row["timestamp"];
        let parsed_ts = ts
            .as_u64()
            .or_else(|| ts.as_str().and_then(parse_iso8601_millis));
        if self.created_at.is_none() {
            self.created_at = parsed_ts;
        }
        if let Some(millis) = parsed_ts {
            self.latest_timestamp = Some(
                self.latest_timestamp
                    .map_or(millis, |prev| prev.max(millis)),
            );
        }
        if let Some(branch) = field(row, "gitBranch") {
            self.git_branch = Some(branch);
        }
        match row["type"].as_str() {
            Some("summary") => self.auto_title = field(row, "summary"),
            Some("ai-title") => self.auto_title = field(row, "aiTitle"),
            Some("custom-title") => self.custom_title = field(row, "customTitle"),
            Some("last-prompt") => self.last_prompt = field(row, "lastPrompt"),
            Some("tag") => self.tag = field(row, "tag"),
            Some("user")
                if self.first_prompt.is_none()
                    && visible(row, ChainMode::Main)
                    && row.get("toolUseResult").is_none() =>
            {
                if let Some(text) = message_text(&row["message"]).map(str::trim) {
                    if let Some(command_name) = text
                        .strip_prefix("<command-name>")
                        .and_then(|s| s.split_once("</command-name>"))
                        .map(|(name, _)| name)
                        && self.command.is_none()
                    {
                        self.command = Some(truncate_prompt(command_name));
                    }
                    if !text.is_empty() && !is_skipped_first_prompt(text) {
                        self.first_prompt = Some(truncate_prompt(text));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(
        self,
        id: &str,
        file_size: u64,
        last_modified: impl FnOnce(Option<u64>) -> Result<u64>,
    ) -> Result<ExtractedMetadata> {
        let cwd = self.cwd.clone();
        let first_prompt = self.first_prompt.or(self.command);
        let Some(summary) = self
            .custom_title
            .clone()
            .or(self.auto_title)
            .or(self.last_prompt)
            .or_else(|| first_prompt.clone())
        else {
            return Ok(ExtractedMetadata { info: None, cwd });
        };
        if self.sidechain {
            return Ok(ExtractedMetadata { info: None, cwd });
        }
        let last_modified = last_modified(self.latest_timestamp)?;
        Ok(ExtractedMetadata {
            info: Some(SessionInfo {
                session_id: id.to_owned(),
                summary,
                last_modified,
                file_size,
                custom_title: self.custom_title,
                first_prompt,
                git_branch: self.git_branch,
                cwd: self.cwd,
                tag: self.tag,
                created_at: self.created_at,
            }),
            cwd,
        })
    }
}

struct ByteCounter(u64);

impl Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len() as u64);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn info(path: &Path, meta: &fs::Metadata, id: &str) -> Result<Option<SessionInfo>> {
    let mut builder = InfoBuilder::default();
    read_entries(path, Some(meta.len()), |row| builder.observe(&row))?;
    let extracted = builder.finish(id, meta.len(), |_| {
        let last_modified = meta
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Protocol("session timestamp predates Unix epoch"))?
            .as_millis();
        last_modified
            .try_into()
            .map_err(|_| Error::Protocol("session timestamp outside supported range"))
    })?;
    Ok(extracted.info)
}

pub(super) fn metadata_from_entries(
    entries: &[Value],
    id: &str,
    last_modified: Option<u64>,
) -> Result<ExtractedMetadata> {
    let mut builder = InfoBuilder::default();
    let mut counter = ByteCounter(0);
    for row in entries {
        builder.observe(row)?;
        serde_json::to_writer(&mut counter, row)?;
        counter.0 = counter.0.saturating_add(1);
    }
    builder.finish(id, counter.0, |latest| {
        Ok(last_modified.or(latest).unwrap_or(0))
    })
}

pub(super) fn parse_iso8601_millis(text: &str) -> Option<u64> {
    text.parse::<jiff::Timestamp>()
        .ok()?
        .as_millisecond()
        .try_into()
        .ok()
}

fn field(entry: &Value, key: &str) -> Option<String> {
    entry[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(super) fn message_text(message: &Value) -> Option<&str> {
    let content = &message["content"];
    content.as_str().or_else(|| {
        content.as_array()?.iter().find_map(|block| {
            if block["type"] == "text" {
                block["text"].as_str()
            } else {
                None
            }
        })
    })
}

fn is_skipped_first_prompt(trimmed: &str) -> bool {
    if trimmed.starts_with("[Request interrupted by user") {
        return true;
    }
    let bytes = trimmed.as_bytes();
    if bytes.first() == Some(&b'<') && bytes.get(1).is_some_and(u8::is_ascii_lowercase) {
        let mut i = 2;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'_')
        {
            i += 1;
        }
        if bytes
            .get(i)
            .is_some_and(|&b| b == b'>' || b.is_ascii_whitespace())
        {
            return true;
        }
    }
    false
}

fn truncate_prompt(text: &str) -> String {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let truncated: String = chars.by_ref().take(MAX_FIRST_PROMPT_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

fn in_main_session(entry: &Value) -> bool {
    entry["isSidechain"] != true && entry["teamName"].as_str().is_none_or(str::is_empty)
}

fn conversation(entry: &Value, mode: ChainMode) -> bool {
    matches!(entry["type"].as_str(), Some("user" | "assistant"))
        && (mode == ChainMode::Subagent || in_main_session(entry))
        && entry["isMeta"] != true
        && entry["isVisibleInTranscriptOnly"] != true
}

fn visible(entry: &Value, mode: ChainMode) -> bool {
    conversation(entry, mode) && entry["isCompactSummary"] != true
}

pub(super) fn message(
    mut entry: Value,
    session_id: &str,
    mode: ChainMode,
) -> Option<SessionMessage> {
    if !visible(&entry, mode) {
        return None;
    }
    Some(SessionMessage {
        kind: if entry["type"] == "user" {
            SessionMessageKind::User
        } else {
            SessionMessageKind::Assistant
        },
        session_id: session_id.to_owned(),
        uuid: field(&entry, "uuid")?,
        parent_uuid: field(&entry, "parentUuid"),
        timestamp: field(&entry, "timestamp"),
        parent_tool_use_id: field(&entry, "parentToolUseId"),
        message: entry["message"].take(),
    })
}

/// Follow parentUuid, never logicalParentUuid. Compact boundaries deliberately
/// sever the conversation and the summary carries the earlier context.
pub(super) fn chain(path: &Path, cutoff: Option<Uuid>, mode: ChainMode) -> Result<Vec<Value>> {
    let mut entries = Vec::new();
    let mut positions = HashMap::new();
    read_entries(path, None, |row| {
        collect_chain_entry(row, &mut entries, &mut positions)
    })?;
    build_chain(entries, positions, cutoff, mode)
}

pub(super) fn chain_from_entries(
    rows: Vec<Value>,
    cutoff: Option<Uuid>,
    mode: ChainMode,
) -> Result<Vec<Value>> {
    let mut entries = Vec::new();
    let mut positions = HashMap::new();
    for row in rows {
        collect_chain_entry(row, &mut entries, &mut positions)?;
    }
    build_chain(entries, positions, cutoff, mode)
}

fn collect_chain_entry(
    row: Value,
    entries: &mut Vec<Value>,
    positions: &mut HashMap<String, usize>,
) -> Result<()> {
    if !row.is_object() {
        return Err(Error::Protocol("invalid stored transcript entry"));
    }
    if let Some(id) = row["uuid"].as_str()
        && matches!(
            row["type"].as_str(),
            Some("user" | "assistant" | "system" | "progress" | "attachment")
        )
    {
        positions.insert(id.to_ascii_lowercase(), entries.len());
        entries.push(row);
    }
    Ok(())
}

fn build_chain(
    entries: Vec<Value>,
    positions: HashMap<String, usize>,
    cutoff: Option<Uuid>,
    mode: ChainMode,
) -> Result<Vec<Value>> {
    let leaf = if let Some(id) = cutoff {
        let &idx = positions.get(&id.to_string()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "target message not found in session",
            )
        })?;
        if !visible(&entries[idx], mode) {
            return Err(Error::InvalidOption(
                "fork cutoff must reference a conversation message",
            ));
        }
        idx
    } else {
        let Some(idx) = entries.iter().rposition(|row| conversation(row, mode)) else {
            return Ok(Vec::new());
        };
        idx
    };

    let mut selected = HashSet::new();
    let mut cursor = Some(leaf);
    while let Some(index) = cursor {
        if !selected.insert(index) {
            return Err(Error::Protocol("cyclic session parent chain"));
        }
        cursor = entries[index]["parentUuid"]
            .as_str()
            .and_then(|id| positions.get(&id.to_ascii_lowercase()).copied());
    }
    let length = if cutoff.is_some() {
        leaf + 1
    } else {
        entries.len()
    };
    add_parallel_tools(&entries[..length], &mut selected, mode);
    let mut chain = Vec::new();
    for (index, row) in entries.into_iter().enumerate() {
        // Keep traversing hidden parents for continuity, but never copy team
        // or subagent data into a fork that will resume as a main session.
        if !selected.contains(&index)
            || row["type"] == "progress"
            || (mode == ChainMode::Main && !in_main_session(&row))
        {
            continue;
        }
        if matches!(row["type"].as_str(), Some("user" | "assistant")) && !row["message"].is_object()
        {
            return Err(Error::Protocol("missing session message payload"));
        }
        chain.push(row);
    }
    Ok(chain)
}

// The CLI can store multiple assistant entries with the same API message ID,
// followed by sibling tool results. Only recover results from the selected calls.
fn add_parallel_tools(entries: &[Value], selected: &mut HashSet<usize>, mode: ChainMode) {
    let assistant_ids: HashSet<_> = selected
        .iter()
        .filter_map(|&i| {
            let row = entries.get(i)?;
            if row["type"] == "assistant" && visible(row, mode) {
                row["message"]["id"].as_str()
            } else {
                None
            }
        })
        .collect();
    let mut tools = HashSet::new();
    for (i, row) in entries.iter().enumerate() {
        if !visible(row, mode) || row["type"] != "assistant" {
            continue;
        }
        let msg = &row["message"];
        if !selected.contains(&i)
            && !msg["id"]
                .as_str()
                .is_some_and(|id| assistant_ids.contains(id))
        {
            continue;
        }
        for block in msg["content"].as_array().into_iter().flatten() {
            if block["type"] == "tool_use"
                && let Some(id) = block["id"].as_str()
            {
                selected.insert(i);
                tools.insert(id);
            }
        }
    }
    if tools.is_empty() {
        return;
    }
    for (i, row) in entries.iter().enumerate() {
        if visible(row, mode)
            && row["type"] == "user"
            && row["message"]["content"].as_array().is_some_and(|blocks| {
                blocks.iter().any(|b| {
                    b["type"] == "tool_result"
                        && b["tool_use_id"]
                            .as_str()
                            .is_some_and(|id| tools.contains(id))
                })
            })
        {
            selected.insert(i);
        }
    }
}

pub(super) fn build_fork_entries(
    chain: Vec<Value>,
    source: &str,
    id: &str,
    title: Option<String>,
) -> Result<Vec<Value>> {
    if chain.is_empty() {
        return Err(Error::InvalidOption("no resumable messages to fork"));
    }
    let mut out = Vec::with_capacity(chain.len() + usize::from(title.is_some()));
    let mut remapped = HashMap::<String, String>::new();
    let mut parent: Option<String> = None;
    for mut entry in chain {
        let original =
            field(&entry, "uuid").ok_or(Error::Protocol("missing session message UUID"))?;
        let uuid = Uuid::new_v4().to_string();
        let object = entry
            .as_object_mut()
            .ok_or(Error::Protocol("invalid session entry"))?;
        if let Some(logical) = object.remove("logicalParentUuid")
            && let Some(mapped) = logical.as_str().and_then(|old| remapped.get(old))
        {
            object.insert("logicalParentUuid".into(), Value::String(mapped.clone()));
        }
        object.remove("teamName");
        object.remove("agentName");
        entry["sessionId"] = json!(id);
        entry["uuid"] = json!(uuid);
        entry["parentUuid"] = json!(parent);
        entry["forkedFrom"] = json!({"sessionId":source,"messageUuid":original});
        remapped.insert(original, uuid.clone());
        parent = Some(uuid);
        out.push(entry);
    }
    if let Some(title) = title {
        out.push(custom_title_entry(id, &title));
    }
    Ok(out)
}

pub(super) fn write_fork(
    file: &mut File,
    chain: Vec<Value>,
    source: &str,
    id: &str,
    title: Option<String>,
) -> Result<()> {
    let entries = build_fork_entries(chain, source, id, title)?;
    let mut out = BufWriter::new(file);
    for entry in entries {
        writeln!(out, "{entry}")?;
    }
    out.flush()?;
    Ok(())
}

pub(super) fn custom_title_entry(session_id: &str, title: &str) -> Value {
    json!({
        "type": "custom-title",
        "customTitle": title,
        "sessionId": session_id,
    })
}

pub(super) fn tag_entry(session_id: &str, tag: &str) -> Value {
    json!({
        "type": "tag",
        "tag": tag,
        "sessionId": session_id,
    })
}

pub(super) fn append_custom_title(path: &Path, session_id: &str, title: &str) -> Result<()> {
    append_entry(path, &custom_title_entry(session_id, title))
}

pub(super) fn append_tag(path: &Path, session_id: &str, tag: &str) -> Result<()> {
    append_entry(path, &tag_entry(session_id, tag))
}

fn append_entry(path: &Path, entry: &Value) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.read(true).append(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT avoids following a reparse point if swapped in.
        options.custom_flags(0x0020_0000);
    }
    let mut file = options.open(path)?;
    let meta = file.metadata()?;
    if super::is_link(&meta) || !meta.is_file() {
        return Err(super::symlink_or_invalid_error());
    }
    if meta.len() == 0 {
        return Err(super::session_not_found());
    }

    let mut last_byte = [0u8; 1];
    file.seek(SeekFrom::End(-1))?;
    file.read_exact(&mut last_byte)?;

    let mut payload = Vec::new();
    if last_byte[0] != b'\n' {
        payload.push(b'\n');
    }
    serde_json::to_writer(&mut payload, entry)?;
    payload.push(b'\n');

    file.write_all(&payload)?;
    file.flush()?;
    Ok(())
}
