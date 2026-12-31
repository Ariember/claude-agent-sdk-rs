//! Claude Code transcript metadata, active message chain and offline branching.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
    time::UNIX_EPOCH,
};

use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{SessionInfo, SessionMessage, SessionMessageKind};
use crate::{Error, Result};

pub(super) const METADATA_WINDOW: usize = 64 * 1024;
const MAX_FIRST_PROMPT_CHARS: usize = 200;

// Metadata needs only the beginning and end of large transcripts. Read through
// the line boundary so UTF-8 text and individual messages are never split.
fn read_entries(
    path: &Path,
    metadata_size: Option<u64>,
    mut visit: impl FnMut(Value),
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
            visit(entry);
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

pub(super) fn info(path: &Path, meta: &fs::Metadata, id: &str) -> Result<Option<SessionInfo>> {
    let mut first = true;
    let mut sidechain = false;
    let mut cwd = None;
    let mut git_branch = None;
    let mut first_prompt = None;
    let mut command = None;
    let mut custom_title = None;
    let mut auto_title = None;
    let mut last_prompt = None;
    let mut tag = None;
    let mut created_at = None;
    read_entries(path, Some(meta.len()), |row| {
        if first {
            sidechain = row["isSidechain"] == true;
            first = false;
        }
        if cwd.is_none() {
            cwd = field(&row, "cwd");
        }
        if created_at.is_none() {
            let ts = &row["timestamp"];
            created_at = ts
                .as_u64()
                .or_else(|| ts.as_str().and_then(parse_iso8601_millis));
        }
        if let Some(branch) = field(&row, "gitBranch") {
            git_branch = Some(branch);
        }
        match row["type"].as_str() {
            Some("summary") => auto_title = field(&row, "summary"),
            Some("ai-title") => auto_title = field(&row, "aiTitle"),
            Some("custom-title") => custom_title = field(&row, "customTitle"),
            Some("last-prompt") => last_prompt = field(&row, "lastPrompt"),
            Some("tag") => tag = field(&row, "tag"),
            Some("user")
                if first_prompt.is_none()
                    && visible(&row)
                    && row.get("toolUseResult").is_none() =>
            {
                if let Some(text) = message_text(&row["message"]).map(str::trim) {
                    if let Some(command_name) = text
                        .strip_prefix("<command-name>")
                        .and_then(|s| s.split_once("</command-name>"))
                        .map(|(name, _)| name)
                        && command.is_none()
                    {
                        command = Some(truncate_prompt(command_name));
                    }
                    if !text.is_empty() && !is_skipped_first_prompt(text) {
                        first_prompt = Some(truncate_prompt(text));
                    }
                }
            }
            _ => {}
        }
    })?;
    let first_prompt = first_prompt.or(command);
    let Some(summary) = custom_title
        .clone()
        .or(auto_title)
        .or(last_prompt)
        .or_else(|| first_prompt.clone())
    else {
        return Ok(None);
    };
    if sidechain {
        return Ok(None);
    }
    let last_modified = meta
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Protocol("session timestamp predates Unix epoch"))?
        .as_millis();
    Ok(Some(SessionInfo {
        session_id: id.to_owned(),
        summary,
        last_modified: last_modified
            .try_into()
            .map_err(|_| Error::Protocol("session timestamp outside supported range"))?,
        file_size: meta.len(),
        custom_title,
        first_prompt,
        git_branch,
        cwd,
        tag,
        created_at,
    }))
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

fn main_conversation(entry: &Value) -> bool {
    matches!(entry["type"].as_str(), Some("user" | "assistant"))
        && in_main_session(entry)
        && entry["isMeta"] != true
        && entry["isVisibleInTranscriptOnly"] != true
}

fn visible(entry: &Value) -> bool {
    main_conversation(entry) && entry["isCompactSummary"] != true
}

pub(super) fn message(mut entry: Value, session_id: &str) -> Option<SessionMessage> {
    if !visible(&entry) {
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
pub(super) fn chain(path: &Path, cutoff: Option<Uuid>) -> Result<Vec<Value>> {
    let mut entries = Vec::new();
    let mut positions = HashMap::new();
    read_entries(path, None, |row| {
        if let Some(id) = row["uuid"].as_str()
            && matches!(
                row["type"].as_str(),
                Some("user" | "assistant" | "system" | "progress" | "attachment")
            )
        {
            positions.insert(id.to_ascii_lowercase(), entries.len());
            entries.push(row);
        }
    })?;
    let leaf = if let Some(id) = cutoff {
        let &idx = positions.get(&id.to_string()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "target message not found in session",
            )
        })?;
        if !visible(&entries[idx]) {
            return Err(Error::InvalidOption(
                "fork cutoff must reference a conversation message",
            ));
        }
        idx
    } else {
        let Some(idx) = entries.iter().rposition(main_conversation) else {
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
    add_parallel_tools(&entries[..length], &mut selected);
    let mut chain = Vec::new();
    for (index, row) in entries.into_iter().enumerate() {
        // Keep traversing hidden parents for continuity, but never copy team
        // or subagent data into a fork that will resume as a main session.
        if !selected.contains(&index) || row["type"] == "progress" || !in_main_session(&row) {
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
fn add_parallel_tools(entries: &[Value], selected: &mut HashSet<usize>) {
    let assistant_ids: HashSet<_> = selected
        .iter()
        .filter_map(|&i| {
            let row = entries.get(i)?;
            if row["type"] == "assistant" && visible(row) {
                row["message"]["id"].as_str()
            } else {
                None
            }
        })
        .collect();
    let mut tools = HashSet::new();
    for (i, row) in entries.iter().enumerate() {
        if !visible(row) || row["type"] != "assistant" {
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
        if visible(row)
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

pub(super) fn write_fork(
    file: &mut File,
    chain: Vec<Value>,
    source: &str,
    id: &str,
    title: Option<String>,
) -> Result<()> {
    if chain.is_empty() {
        return Err(Error::InvalidOption("no resumable messages to fork"));
    }
    let mut out = BufWriter::new(file);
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
        writeln!(out, "{entry}")?;
    }
    if let Some(title) = title {
        let entry = json!({"type":"custom-title","sessionId":id,"customTitle":title});
        writeln!(out, "{entry}")?;
    }
    out.flush()?;
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CustomTitleEntry<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    custom_title: &'a str,
    session_id: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TagEntry<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    tag: &'a str,
    session_id: &'a str,
}

pub(super) fn append_custom_title(path: &Path, session_id: &str, title: &str) -> Result<()> {
    append_entry(
        path,
        &CustomTitleEntry {
            kind: "custom-title",
            custom_title: title,
            session_id,
        },
    )
}

pub(super) fn append_tag(path: &Path, session_id: &str, tag: &str) -> Result<()> {
    append_entry(
        path,
        &TagEntry {
            kind: "tag",
            tag,
            session_id,
        },
    )
}

fn append_entry(path: &Path, entry: &impl Serialize) -> Result<()> {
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
