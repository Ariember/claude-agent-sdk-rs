//! Claude Code transcript metadata, active message chain and offline branching.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{SessionInfo, SessionMessage, SessionMessageKind, validate_agent_id};
use crate::{Error, Result};

pub(super) const METADATA_WINDOW: usize = 64 * 1024;
const MAX_FIRST_PROMPT_CHARS: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChainMode {
    Main,
    Subagent,
    Fork,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct SubagentParent {
    pub(super) parent_tool_use_id: Option<String>,
    pub(super) parent_agent_id: Option<String>,
}

pub(super) struct ExtractedMetadata {
    pub(super) info: Option<SessionInfo>,
    pub(super) cwd: Option<String>,
}

struct MetadataGap {
    start: u64,
    len: u64,
    lines_read: usize,
}

// Metadata needs only the beginning and end of large transcripts. Read through
// the line boundary so UTF-8 text and individual messages are never split.
fn read_entries(
    path: &Path,
    metadata_size: Option<u64>,
    mut visit: impl FnMut(Value) -> Result<()>,
) -> Result<Option<MetadataGap>> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut line = String::new();
    let mut offset = 0;
    let mut line_no = 0;
    let mut gap = None;
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        offset += n as u64;
        line_no += 1;
        if let Some((entry, _)) = parse_entry(&line, line_no, gap.is_some())? {
            visit(entry)?;
        }
        if let Some(size) = metadata_size
            && gap.is_none()
            && offset >= METADATA_WINDOW as u64
            && size.saturating_sub(offset) > METADATA_WINDOW as u64
        {
            let tail = reader.seek(SeekFrom::Start(size - METADATA_WINDOW as u64 - 1))?;
            let end = tail + reader.skip_until(b'\n')? as u64;
            gap = Some(MetadataGap {
                start: offset,
                len: end - offset,
                lines_read: line_no,
            });
        }
    }
    Ok(gap)
}

pub(super) fn parse_entry(
    line: &str,
    line_no: usize,
    skipped: bool,
) -> Result<Option<(Value, usize)>> {
    let row = line.trim_start_matches('\u{feff}').trim();
    if row.is_empty() {
        return Ok(None);
    }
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
    Ok(Some((entry, row.len())))
}

#[derive(Default)]
struct InfoBuilder {
    seen_any: bool,
    sidechain: bool,
    cwd: Option<String>,
    git_branch: Option<String>,
    first_prompt: Option<String>,
    command: Option<String>,
    media_fallback: Option<String>,
    custom_title: Option<String>,
    ai_title: Option<String>,
    summary_hint: Option<String>,
    last_prompt: Option<String>,
    tag: Option<String>,
    created_at: Option<u64>,
    latest_timestamp: Option<u64>,
    file_size: u64,
}

impl InfoBuilder {
    fn from_summary_data(value: &Value) -> Result<Self> {
        let map = value
            .as_object()
            .ok_or(Error::Protocol("invalid session summary data"))?;
        let opt_str = |key: &str| -> Result<Option<String>> {
            match map.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) => Ok((!s.trim().is_empty()).then(|| s.clone())),
                _ => Err(Error::Protocol("invalid session summary data")),
            }
        };
        let opt_u64 = |key: &str| -> Result<Option<u64>> {
            match map.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(v) => v
                    .as_u64()
                    .map(Some)
                    .ok_or(Error::Protocol("invalid session summary data")),
            }
        };
        let seen_any = match map.get("seen_any") {
            None => map.contains_key("is_sidechain"),
            Some(Value::Bool(v)) => *v,
            _ => return Err(Error::Protocol("invalid session summary data")),
        };
        let sidechain = match map.get("is_sidechain") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(v)) => *v,
            _ => return Err(Error::Protocol("invalid session summary data")),
        };
        Ok(Self {
            seen_any,
            sidechain,
            cwd: opt_str("cwd")?,
            git_branch: opt_str("git_branch")?,
            first_prompt: opt_str("first_prompt")?,
            command: opt_str("command_fallback")?,
            media_fallback: opt_str("media_fallback")?,
            custom_title: opt_str("custom_title")?,
            // Older Rust sidecars combined AI titles and summary hints.
            ai_title: opt_str("ai_title")?.or(opt_str("auto_title")?),
            summary_hint: opt_str("summary_hint")?,
            last_prompt: opt_str("last_prompt")?,
            tag: opt_str("tag")?,
            created_at: opt_u64("created_at")?,
            latest_timestamp: opt_u64("latest_timestamp")?,
            file_size: opt_u64("file_size")?.unwrap_or(0),
        })
    }

    fn into_summary_data(self) -> Value {
        let mut map = Map::new();
        map.insert("seen_any".into(), Value::Bool(self.seen_any));
        map.insert("is_sidechain".into(), Value::Bool(self.sidechain));
        map.insert("file_size".into(), json!(self.file_size));
        if let Some(v) = self.cwd {
            map.insert("cwd".into(), Value::String(v));
        }
        if let Some(v) = self.git_branch {
            map.insert("git_branch".into(), Value::String(v));
        }
        let has_prompt = self.first_prompt.is_some() || self.command.is_some();
        if let Some(v) = self.first_prompt {
            map.insert("first_prompt".into(), Value::String(v));
            map.insert("first_prompt_locked".into(), Value::Bool(true));
        }
        if let Some(v) = self.command {
            map.insert("command_fallback".into(), Value::String(v));
        }
        if !has_prompt
            && let Some(v) = self.media_fallback
        {
            map.insert("media_fallback".into(), Value::String(v));
        }
        if let Some(v) = self.custom_title {
            map.insert("custom_title".into(), Value::String(v));
        }
        if let Some(v) = self.ai_title {
            map.insert("ai_title".into(), Value::String(v));
        }
        if let Some(v) = self.summary_hint {
            map.insert("summary_hint".into(), Value::String(v));
        }
        if let Some(v) = self.last_prompt {
            map.insert("last_prompt".into(), Value::String(v));
        }
        if let Some(v) = self.tag {
            map.insert("tag".into(), Value::String(v));
        }
        if let Some(v) = self.created_at {
            map.insert("created_at".into(), json!(v));
        }
        if let Some(v) = self.latest_timestamp {
            map.insert("latest_timestamp".into(), json!(v));
        }
        Value::Object(map)
    }

    fn observe(&mut self, row: &Value) -> Result<Option<u64>> {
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
        let parsed_ts = timestamp_millis(row);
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
            Some("summary") => self.summary_hint = field(row, "summary"),
            Some("ai-title") => self.ai_title = field(row, "aiTitle"),
            Some("custom-title") => self.custom_title = field(row, "customTitle"),
            Some("last-prompt") => self.last_prompt = field(row, "lastPrompt"),
            Some("tag") => self.tag = field(row, "tag"),
            Some("user")
                if self.first_prompt.is_none()
                    && conversation(row, ChainMode::Main)
                    && row["isCompactSummary"] != true
                    && row["toolUseResult"].is_null()
                    && !has_tool_result_block(&row["message"]) =>
            {
                self.observe_prompt(&row["message"]["content"], row["origin"]["kind"] == "human");
            }
            Some("attachment")
                if self.first_prompt.is_none() && conversation(row, ChainMode::Main) =>
            {
                if let Some(prompt) = queued_prompt(row)
                    && !content_has_tool_result(prompt)
                {
                    self.observe_prompt(prompt, row["attachment"]["origin"]["kind"] == "human");
                }
            }
            _ => {}
        }
        Ok(parsed_ts)
    }

    fn observe_gap(&mut self, row: &Value) -> Result<()> {
        if !row.is_object() {
            return Err(Error::Protocol("invalid stored transcript entry"));
        }
        if self.cwd.is_none() {
            self.cwd = field(row, "cwd");
        }
        if self.created_at.is_none() {
            self.created_at = timestamp_millis(row);
        }
        match row["type"].as_str() {
            Some("user")
                if self.first_prompt.is_none()
                    && conversation(row, ChainMode::Main)
                    && row["isCompactSummary"] != true
                    && row["toolUseResult"].is_null()
                    && !has_tool_result_block(&row["message"]) =>
            {
                self.observe_prompt(&row["message"]["content"], row["origin"]["kind"] == "human");
            }
            Some("attachment")
                if self.first_prompt.is_none() && conversation(row, ChainMode::Main) =>
            {
                if let Some(prompt) = queued_prompt(row)
                    && !content_has_tool_result(prompt)
                {
                    self.observe_prompt(prompt, row["attachment"]["origin"]["kind"] == "human");
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn observe_prompt(&mut self, content: &Value, human_origin: bool) {
        if self.first_prompt.is_some() {
            return;
        }
        let mut command_message = None;
        let mut human_fallback = None;
        for text in content_texts(content).map(str::trim) {
            if text.is_empty() {
                continue;
            }
            let cleaned = strip_leading_harness_tags(text);
            if !cleaned.is_empty() {
                self.first_prompt = Some(truncate_prompt(cleaned));
                return;
            }
            if self.command.is_none()
                && let Some(command_name) = extract_command_name(text)
            {
                self.command = Some(command_name);
            }
            if self.command.is_none()
                && command_message.is_none()
                && let Some(message) = extract_command_message(text)
            {
                command_message = Some(message);
            }
            if human_origin
                && human_fallback.is_none()
                && !is_non_prompt_human_wrapper(text)
            {
                human_fallback = Some(text);
            }
        }
        if self.command.is_none()
            && let Some(message) = command_message
        {
            self.command = Some(message);
        }
        if let Some(text) = human_fallback {
            self.first_prompt = Some(truncate_prompt(text));
            return;
        }
        if self.media_fallback.is_none()
            && let Some(blocks) = content.as_array()
        {
            for block in blocks {
                match block["type"].as_str() {
                    Some("image") => {
                        self.media_fallback = Some("[image]".into());
                        break;
                    }
                    Some("document") => {
                        self.media_fallback = Some("[document]".into());
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    fn has_summary(&self) -> bool {
        self.custom_title.is_some()
            || self.ai_title.is_some()
            || self.last_prompt.is_some()
            || self.summary_hint.is_some()
            || self.first_prompt.is_some()
            || self.command.is_some()
            || self.media_fallback.is_some()
    }

    fn observe_serialized(&mut self, row: &Value) -> Result<()> {
        self.observe(row)?;
        let mut counter = ByteCounter(0);
        serde_json::to_writer(&mut counter, row)?;
        self.file_size = self.file_size.saturating_add(counter.0).saturating_add(1);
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
            .or(self.ai_title)
            .or(self.last_prompt)
            .or(self.summary_hint)
            .or_else(|| first_prompt.clone())
            .or(self.media_fallback)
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
                archived: None,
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

/// Local-only flags do not belong in a shared store's summary sidecar.
#[derive(Default)]
pub(super) struct LocalMetadata {
    sdk_entrypoint: Option<bool>,
    daemon: bool,
    first_nested: Option<bool>,
    last_nested: bool,
    latest_prompt: Option<u64>,
    gap: Option<MetadataGap>,
}

impl LocalMetadata {
    fn observe(&mut self, row: &Value, timestamp: Option<u64>) {
        if self.sdk_entrypoint.is_none()
            && let Some(source) = row["entrypoint"].as_str()
        {
            self.sdk_entrypoint = Some(matches!(source, "sdk-cli" | "sdk-ts" | "sdk-py"));
        }
        if row.get("parentUuid").is_some() {
            self.last_nested = row["nestedSession"] == true;
            if self.first_nested.is_none() {
                self.first_nested = Some(self.last_nested);
                self.daemon = matches!(
                    row["sessionKind"].as_str(),
                    Some("daemon" | "daemon-worker")
                );
            }
        }
        if timestamp > self.latest_prompt && is_new_prompt(row) {
            self.latest_prompt = timestamp;
        }
    }

    pub(super) fn programmatic(&self) -> bool {
        // A nested terminal session may later be resumed interactively.
        self.sdk_entrypoint == Some(true)
            || self.daemon
            || (self.first_nested == Some(true) && self.last_nested)
    }

    pub(super) fn prompted_since(&self, path: &Path, modified: u64, at: u64) -> Result<bool> {
        if self.latest_prompt.is_some_and(|ts| ts > at) {
            return Ok(true);
        }
        // A large tool result can push a new prompt out of both metadata
        // windows. Only scan the omitted region if the transcript changed.
        let Some(gap) = self.gap.as_ref().filter(|_| modified >= at) else {
            return Ok(false);
        };
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(gap.start))?;
        let reader = BufReader::new(file.take(gap.len));
        for (i, line) in reader.lines().enumerate() {
            if let Some((row, _)) = parse_entry(&line?, gap.lines_read + i + 1, false)?
                && timestamp_millis(&row).is_some_and(|ts| ts > at)
                && is_new_prompt(&row)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn is_new_prompt(row: &Value) -> bool {
    if !conversation(row, ChainMode::Main) {
        return false;
    }
    let (content, origin) = if let Some(prompt) = queued_prompt(row) {
        (prompt, &row["attachment"]["origin"])
    } else if row["type"] == "user"
        && ![
            "isCompactSummary",
            "isVirtual",
            "textNotTyped",
            "handedOff",
            "queueSkipAttachments",
        ]
        .iter()
        .any(|key| row[*key] == true)
        && row["toolUseResult"].is_null()
        && row["wakeupSource"].is_null()
        && row["scheduledTaskId"].is_null()
    {
        (&row["message"]["content"], &row["origin"])
    } else {
        return false;
    };
    if !origin.is_null() && origin["kind"] != "human" {
        return false;
    }
    let is_prompt_text = |text: &str| {
        let text = text.trim();
        !text.is_empty()
            && (if origin["kind"] == "human" {
                !text.starts_with("<command-name>")
            } else {
                !is_skipped_first_prompt(text) || text.starts_with("<command-message>")
            })
    };
    if let Some(text) = content.as_str() {
        return is_prompt_text(text);
    }
    let mut prompt = false;
    for block in content.as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("tool_result") => return false,
            Some("image" | "document") => prompt = true,
            Some("text") => prompt |= block["text"].as_str().is_some_and(is_prompt_text),
            _ => {}
        }
    }
    prompt
}

pub(super) fn info(
    path: &Path,
    meta: &fs::Metadata,
    id: &str,
) -> Result<(ExtractedMetadata, LocalMetadata)> {
    let mut builder = InfoBuilder::default();
    let mut local = LocalMetadata::default();
    local.gap = read_entries(path, Some(meta.len()), |row| {
        local.observe(&row, builder.observe(&row)?);
        Ok(())
    })?;
    if !builder.sidechain
        && !builder.has_summary()
        && let Some(gap) = local.gap.as_ref()
    {
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(gap.start))?;
        let reader = BufReader::new(file.take(gap.len));
        for (i, line) in reader.lines().enumerate() {
            if let Some((row, _)) = parse_entry(&line?, gap.lines_read + i + 1, false)? {
                builder.observe_gap(&row)?;
                if builder.first_prompt.is_some() && builder.cwd.is_some() {
                    break;
                }
            }
        }
    }
    let metadata = builder.finish(id, meta.len(), |_| {
        let last_modified = meta
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Protocol("session timestamp predates Unix epoch"))?
            .as_millis();
        last_modified
            .try_into()
            .map_err(|_| Error::Protocol("session timestamp outside supported range"))
    })?;
    Ok((metadata, local))
}

pub(super) fn metadata_from_entries(
    entries: &[Value],
    id: &str,
    last_modified: Option<u64>,
) -> Result<ExtractedMetadata> {
    let mut builder = InfoBuilder::default();
    for row in entries {
        builder.observe_serialized(row)?;
    }
    let file_size = builder.file_size;
    builder.finish(id, file_size, |latest| {
        Ok(last_modified.or(latest).unwrap_or(0))
    })
}

pub(super) fn fold_summary_data(prev: Option<&Value>, entries: &[Value]) -> Result<Value> {
    let mut builder = match prev {
        Some(data) => InfoBuilder::from_summary_data(data)?,
        None => InfoBuilder::default(),
    };
    for row in entries {
        builder.observe_serialized(row)?;
    }
    Ok(builder.into_summary_data())
}

pub(super) fn metadata_from_summary_data(
    data: &Value,
    id: &str,
    mtime: u64,
) -> Result<ExtractedMetadata> {
    let builder = InfoBuilder::from_summary_data(data)?;
    let file_size = builder.file_size;
    builder.finish(id, file_size, |latest| {
        Ok(if mtime > 0 {
            mtime
        } else {
            latest.unwrap_or(0)
        })
    })
}

fn timestamp_millis(row: &Value) -> Option<u64> {
    let ts = &row["timestamp"];
    ts.as_u64()
        .or_else(|| ts.as_str().and_then(parse_iso8601_millis))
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
    message_texts(message).next()
}

fn message_texts(message: &Value) -> impl DoubleEndedIterator<Item = &str> {
    content_texts(&message["content"])
}

fn content_texts(content: &Value) -> impl DoubleEndedIterator<Item = &str> {
    content.as_str().into_iter().chain(
        content
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str()),
    )
}

fn has_tool_result_block(message: &Value) -> bool {
    content_has_tool_result(&message["content"])
}

fn content_has_tool_result(content: &Value) -> bool {
    content.as_array().is_some_and(|blocks| {
        blocks
            .iter()
            .any(|block| block["type"].as_str() == Some("tool_result"))
    })
}

fn leading_xml_tag(trimmed: &str) -> Option<(&str, usize)> {
    let bytes = trimmed.as_bytes();
    if bytes.first() != Some(&b'<') || !bytes.get(1).is_some_and(u8::is_ascii_lowercase) {
        return None;
    }
    let mut i = 2;
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'_')
    {
        i += 1;
    }
    bytes
        .get(i)
        .is_some_and(|&b| b == b'>' || b.is_ascii_whitespace())
        .then_some((&trimmed[1..i], i))
}

fn is_harness_tag(tag: &str) -> bool {
    tag.starts_with("ide_")
        || matches!(
            tag,
            "local-command-caveat"
                | "local-command-stdout"
                | "local-command-stderr"
                | "command-name"
                | "command-message"
                | "command-args"
                | "bash-input"
                | "bash-stdout"
                | "bash-stderr"
                | "system-reminder"
                | "task-notification"
                | "teammate-message"
                | "user-prompt-submit-hook"
                | "fast_mode_info"
                | "tick"
                | "channel"
        )
}

fn is_non_prompt_human_wrapper(trimmed: &str) -> bool {
    leading_xml_tag(trimmed).is_some_and(|(tag, _)| {
        tag.starts_with("ide_")
            || matches!(
                tag,
                "local-command-caveat"
                    | "local-command-stdout"
                    | "local-command-stderr"
                    | "command-name"
                    | "command-message"
                    | "command-args"
                    | "bash-input"
                    | "bash-stdout"
                    | "bash-stderr"
            )
    })
}

fn strip_leading_harness_tags(mut text: &str) -> &str {
    loop {
        text = text.trim();
        if text.starts_with("[Request interrupted by user") {
            return "";
        }
        let Some((tag, end_name)) = leading_xml_tag(text) else {
            return text;
        };
        if !is_harness_tag(tag) {
            return text;
        }
        let Some(open_end) = text[end_name..].find('>') else {
            return "";
        };
        let body_start = end_name + open_end + 1;
        let close = format!("</{tag}>");
        let Some(close_pos) = text[body_start..].find(&close) else {
            return "";
        };
        text = &text[body_start + close_pos + close.len()..];
    }
}

fn extract_command_name(text: &str) -> Option<String> {
    if let Some((_, rest)) = text.split_once("<command-name>")
        && let Some((name, _)) = rest.split_once("</command-name>")
    {
        let name = name.trim();
        if !name.is_empty() {
            return Some(truncate_prompt(name));
        }
    }
    if let Some((_, rest)) = text.split_once("<bash-input>")
        && let Some((cmd, _)) = rest.split_once("</bash-input>")
    {
        let cmd = cmd.trim();
        if !cmd.is_empty() {
            return Some(truncate_prompt(&format!("!{cmd}")));
        }
    }
    None
}

fn extract_command_message(text: &str) -> Option<String> {
    let (_, rest) = text.split_once("<command-message>")?;
    let (message, _) = rest.split_once("</command-message>")?;
    let message = message.trim();
    (!message.is_empty()).then(|| truncate_prompt(message))
}

fn is_skipped_first_prompt(trimmed: &str) -> bool {
    strip_leading_harness_tags(trimmed).is_empty()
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

fn queued_prompt(row: &Value) -> Option<&Value> {
    let attachment = &row["attachment"];
    let prompt = &attachment["prompt"];
    (row["type"] == "attachment"
        && attachment["type"] == "queued_command"
        && attachment["isMeta"] != true
        && attachment["forwardedIntent"]["lineage"]
            .as_str()
            .is_none_or(str::is_empty)
        && (prompt.is_string() || prompt.is_array()))
    .then_some(prompt)
}

fn conversation(entry: &Value, mode: ChainMode) -> bool {
    // Compact summaries are intentionally visible because compact_boundary
    // severs earlier parentUuid links and the summary carries prior context.
    (matches!(entry["type"].as_str(), Some("user" | "assistant")) || queued_prompt(entry).is_some())
        && (mode == ChainMode::Subagent || in_main_session(entry))
        && entry["isMeta"] != true
        && entry["isVisibleInTranscriptOnly"] != true
}

pub(super) fn split_agent_metadata(entries: Vec<Value>) -> Result<(Option<Value>, Vec<Value>)> {
    let mut metadata = None;
    let mut transcript = Vec::with_capacity(entries.len());
    for entry in entries {
        if !entry.is_object() {
            return Err(Error::Protocol("invalid stored transcript entry"));
        }
        if entry["type"].as_str() == Some("agent_metadata") {
            metadata = Some(entry);
        } else {
            transcript.push(entry);
        }
    }
    Ok((metadata, transcript))
}

pub(super) fn parse_subagent_parent(meta: &Value) -> Result<SubagentParent> {
    let obj = meta
        .as_object()
        .ok_or(Error::Protocol("invalid subagent metadata"))?;
    let parent_tool_use_id = match obj.get("toolUseId") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.bytes().any(|b| b == b'\0' || b.is_ascii_control()) {
                return Err(Error::Protocol("invalid subagent metadata"));
            } else {
                Some(trimmed.to_owned())
            }
        }
        _ => return Err(Error::Protocol("invalid subagent metadata")),
    };
    let parent_agent_id = match obj.get("parentAgentId") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                validate_agent_id(trimmed)
                    .map_err(|_| Error::Protocol("invalid subagent metadata"))?;
                Some(trimmed.to_owned())
            }
        }
        _ => return Err(Error::Protocol("invalid subagent metadata")),
    };
    Ok(SubagentParent {
        parent_tool_use_id,
        parent_agent_id,
    })
}

pub(super) fn message(
    mut entry: Value,
    session_id: &str,
    mode: ChainMode,
    subagent_parent: Option<&SubagentParent>,
    include_system_messages: bool,
) -> Option<SessionMessage> {
    let kind = match entry["type"].as_str() {
        Some("system")
            if include_system_messages
                && entry["isMeta"] != true
                && entry["isVisibleInTranscriptOnly"] != true
                && (mode == ChainMode::Subagent || in_main_session(&entry)) =>
        {
            SessionMessageKind::System
        }
        Some("user") if conversation(&entry, mode) => SessionMessageKind::User,
        Some("assistant") if conversation(&entry, mode) => SessionMessageKind::Assistant,
        _ => return None,
    };
    let parent_tool_use_id = subagent_parent
        .and_then(|parent| parent.parent_tool_use_id.clone())
        .or_else(|| field(&entry, "parentToolUseId"));
    let parent_agent_id = subagent_parent.and_then(|parent| parent.parent_agent_id.clone());
    Some(SessionMessage {
        kind,
        session_id: session_id.to_owned(),
        uuid: field(&entry, "uuid")?,
        parent_uuid: field(&entry, "parentUuid"),
        timestamp: field(&entry, "timestamp"),
        parent_tool_use_id,
        parent_agent_id,
        message: if kind == SessionMessageKind::System && entry.get("message").is_none() {
            entry
        } else {
            entry["message"].take()
        },
    })
}

/// Compact boundaries sever parentUuid. Only explicitly preserved messages
/// rejoin the active conversation after the summary.
pub(super) fn chain(path: &Path, cutoff: Option<Uuid>, mode: ChainMode) -> Result<Vec<Value>> {
    let mut entries = Vec::new();
    let mut positions = HashMap::new();
    read_entries(path, None, |row| {
        collect_chain_entry(row, &mut entries, &mut positions, mode)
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
        collect_chain_entry(row, &mut entries, &mut positions, mode)?;
    }
    build_chain(entries, positions, cutoff, mode)
}

fn collect_chain_entry(
    row: Value,
    entries: &mut Vec<Value>,
    positions: &mut HashMap<String, usize>,
    mode: ChainMode,
) -> Result<()> {
    if !row.is_object() {
        return Err(Error::Protocol("invalid stored transcript entry"));
    }
    if row["uuid"].is_string()
        && matches!(
            row["type"].as_str(),
            Some("user" | "assistant" | "system" | "progress" | "attachment")
        )
    {
        index_entry(&row, entries.len(), positions);
        entries.push(row);
    } else if mode == ChainMode::Fork
        && row["type"] == "content-replacement"
        && in_main_session(&row)
    {
        entries.push(row);
    }
    Ok(())
}

fn index_entry(row: &Value, index: usize, positions: &mut HashMap<String, usize>) {
    if let Some(uuid) = row["uuid"].as_str() {
        positions.insert(uuid.to_ascii_lowercase(), index);
    }
    // A queued prompt can be addressed by either ID. A real message with
    // that ID takes precedence over an attachment alias.
    if row["type"] == "attachment"
        && row["attachment"]["type"] == "queued_command"
        && let Some(id) = field(&row["attachment"], "source_uuid")
    {
        positions.entry(id.to_ascii_lowercase()).or_insert(index);
    }
}

// A mirror can fill a missing parent after writing its descendants. Move
// such parents immediately before their first child, preserving the on-disk
// order of competing leaves and siblings. active_path still checks cycles.
fn restore_parent_order(
    entries: &mut Vec<Value>,
    positions: &mut HashMap<String, usize>,
) -> Option<Vec<usize>> {
    if !entries
        .iter()
        .enumerate()
        .any(|(i, row)| lookup(positions, &row["parentUuid"]).is_some_and(|parent| parent > i))
    {
        return None;
    }
    let mut ordered = Vec::with_capacity(entries.len());
    let mut physical = Vec::with_capacity(entries.len());
    let mut pending = Vec::new();
    for i in 0..entries.len() {
        let mut cursor = Some(i);
        while let Some(index) = cursor {
            let row = entries[index].take();
            if row.is_null() {
                break;
            }
            cursor = lookup(positions, &row["parentUuid"]);
            pending.push((index, row));
        }
        while let Some((index, row)) = pending.pop() {
            physical.push(index);
            ordered.push(row);
        }
    }
    positions.clear();
    for (i, row) in ordered.iter().enumerate() {
        if row["type"] != "content-replacement" {
            index_entry(row, i, positions);
        }
    }
    *entries = ordered;
    Some(physical)
}

fn compact_boundary(row: &Value) -> bool {
    row["type"] == "system" && row["subtype"] == "compact_boundary"
}

fn anchor(row: &Value) -> Option<&str> {
    let metadata = &row["compactMetadata"];
    metadata["preservedMessages"]["anchorUuid"]
        .as_str()
        .or_else(|| metadata["preservedSegment"]["anchorUuid"].as_str())
}

fn rewind_boundary(row: &Value) -> bool {
    row["compactMetadata"]["durationMs"] == 0 && anchor(row).is_some_and(|id| row["uuid"] == id)
}

fn lookup(positions: &HashMap<String, usize>, id: &Value) -> Option<usize> {
    positions.get(&id.as_str()?.to_ascii_lowercase()).copied()
}

fn command(row: &Value) -> Option<(&str, &str)> {
    message_texts(row.get("message").unwrap_or(row))
        .rev()
        .find_map(|text| {
            let (_, name) = text.split_once("<command-name>")?;
            let (name, _) = name.split_once("</command-name>")?;
            let args = text
                .split_once("<command-args>")
                .and_then(|(_, s)| s.rsplit_once("</command-args>"))
                .map_or("", |(s, _)| s.trim());
            Some((name.trim(), args))
        })
}

fn is_compact_output(entries: &[Value], index: usize) -> bool {
    index > 0 && matches!(command(&entries[index - 1]), Some(("/compact", _)))
}

// A manual /compact can finish by restoring the active skills and goal.
// Stop at the first unrelated row so the following turn stays out of the fork.
fn include_compact_attachments(entries: &mut [Value], leaf: usize, selected: &mut HashSet<usize>) {
    let mut end = leaf + 1;
    while let Some(row) = entries.get(end)
        && in_main_session(row)
        && row["parentUuid"] == entries[end - 1]["uuid"]
        && (row["type"] == "attachment" || row["pluginRow"]["name"] == "state:kept")
    {
        end += 1;
    }
    // The next /goal can write its status before the command itself.
    if entries[end - 1]["attachment"]["type"] == "goal_status"
        && let Some(("/goal", args)) = entries[end..]
            .iter()
            .take(2)
            .filter(|row| in_main_session(row))
            .find_map(command)
        && !args.is_empty()
    {
        end -= 1;
    }
    let mut parent = leaf;
    for i in leaf + 1..end {
        if matches!(
            entries[i]["attachment"]["type"].as_str(),
            Some("invoked_skills" | "command_permissions" | "goal_status")
        ) {
            entries[i]["parentUuid"] = entries[parent]["uuid"].clone();
            selected.insert(i);
            parent = i;
        }
    }
}

fn fork_cutoff(
    entries: &[Value],
    positions: &HashMap<String, usize>,
    id: Uuid,
) -> Result<Option<usize>> {
    let id = id.to_string();
    let idx = positions.get(&id).copied().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "target message not found in session",
        )
    })?;
    if in_main_session(&entries[idx]) {
        let visible = conversation(&entries[idx], ChainMode::Fork);
        if (visible && entries[idx]["type"] != "attachment") || is_compact_output(entries, idx) {
            return Ok(Some(idx));
        }
        // A boundary and its summary form an indivisible unit. A queued
        // command or other intervening row cannot leave a partial compaction.
        for (i, row) in entries[..=idx].iter().enumerate().rev() {
            if !in_main_session(row) {
                continue;
            }
            if compact_boundary(row) {
                if rewind_boundary(row) {
                    return Ok(Some(i));
                }
                return Ok(lookup(positions, &row["logicalParentUuid"])
                    .filter(|&p| p < i && in_main_session(&entries[p]))
                    .or_else(|| {
                        entries[..i]
                            .iter()
                            .rposition(|e| conversation(e, ChainMode::Fork))
                    }));
            }
            if matches!(row["type"].as_str(), Some("user" | "assistant")) {
                break;
            }
        }
        if visible {
            return Ok(Some(idx));
        }
    }
    Err(Error::InvalidOption(
        "fork cutoff must reference a conversation message or compaction",
    ))
}

// Current transcripts list kept UUIDs in replay order. Older transcripts
// record just the two ends of a contiguous parent chain.
fn kept_messages(
    entries: &[Value],
    positions: &HashMap<String, usize>,
    boundary: usize,
    mode: ChainMode,
) -> Result<Vec<usize>> {
    let metadata = &entries[boundary]["compactMetadata"];
    let resolve = |id: &Value| {
        lookup(positions, id)
            .filter(|&i| {
                i < boundary && (mode == ChainMode::Subagent || in_main_session(&entries[i]))
            })
            .ok_or(Error::Protocol("invalid compact message reference"))
    };
    if let Some(ids) = metadata["preservedMessages"]["uuids"].as_array() {
        return ids.iter().map(resolve).collect();
    }
    let segment = &metadata["preservedSegment"];
    let head = resolve(&segment["headUuid"])?;
    let mut current = resolve(&segment["tailUuid"])?;
    let mut kept = vec![current];
    while current != head {
        if kept.len() >= boundary {
            return Err(Error::Protocol("cyclic compact segment"));
        }
        current = resolve(&entries[current]["parentUuid"])?;
        kept.push(current);
    }
    kept.reverse();
    Ok(kept)
}

fn active_path(
    entries: &[Value],
    positions: &HashMap<String, usize>,
    leaf: usize,
    mode: ChainMode,
) -> Result<HashSet<usize>> {
    let latest = entries[..=leaf].iter().rposition(|row| {
        compact_boundary(row) && (mode == ChainMode::Subagent || in_main_session(row))
    });
    let mut selected = HashSet::new();
    let mut cursor = Some(leaf);
    while let Some(index) = cursor {
        if !selected.insert(index) {
            return Err(Error::Protocol("cyclic session parent chain"));
        }
        cursor = lookup(positions, &entries[index]["parentUuid"]);
        // A continuation may point directly to the kept tail. Rejoin
        // the summary here, then replay its kept rows exactly once.
        if let (Some(boundary), Some(parent)) = (latest, cursor)
            && parent < boundary
            && boundary < index
            && let Some(anchor) = anchor(&entries[boundary])
            && let Some(&target) = positions.get(&anchor.to_ascii_lowercase())
            && target < index
            && kept_messages(entries, positions, boundary, mode)?.contains(&parent)
        {
            cursor = Some(target);
        }
    }
    Ok(selected)
}

fn relink_fork(
    entries: &mut [Value],
    positions: &HashMap<String, usize>,
    selected: &HashSet<usize>,
    order: &[usize],
) -> Result<()> {
    // Contract UI-only, hidden, and unselected intermediate links without
    // turning siblings into each other's parents. Preserve disconnected roots
    // across compaction.
    for &index in order {
        if entries[index]["type"] == "content-replacement" {
            continue;
        }
        let mut parent = lookup(positions, &entries[index]["parentUuid"]);
        let mut remaining = entries.len();
        while let Some(p) = parent {
            if selected.contains(&p)
                && in_main_session(&entries[p])
                && entries[p]["type"] != "progress"
            {
                break;
            }
            if remaining == 0 {
                return Err(Error::Protocol("cyclic session parent chain"));
            }
            remaining -= 1;
            parent = lookup(positions, &entries[p]["parentUuid"]);
        }
        entries[index]["parentUuid"] = parent.map_or(Value::Null, |i| entries[i]["uuid"].clone());
    }
    Ok(())
}

fn build_chain(
    mut entries: Vec<Value>,
    mut positions: HashMap<String, usize>,
    cutoff: Option<Uuid>,
    mode: ChainMode,
) -> Result<Vec<Value>> {
    let physical = restore_parent_order(&mut entries, &mut positions);
    let leaf = if let Some(id) = cutoff {
        let Some(idx) = fork_cutoff(&entries, &positions, id)? else {
            // Cutting before an initial compaction yields an empty fork.
            return Ok(Vec::new());
        };
        idx
    } else {
        let Some(idx) = entries.iter().rposition(|row| {
            conversation(row, mode)
                || (compact_boundary(row)
                    && rewind_boundary(row)
                    && (mode == ChainMode::Subagent || in_main_session(row)))
        }) else {
            if mode == ChainMode::Fork {
                return Err(Error::InvalidOption("no resumable messages to fork"));
            }
            return Ok(Vec::new());
        };
        idx
    };

    let mut selected = active_path(&entries, &positions, leaf, mode)?;
    if mode == ChainMode::Fork && is_compact_output(&entries, leaf) {
        include_compact_attachments(&mut entries, leaf, &mut selected);
    }
    let mut replay = None;
    for i in (0..=leaf).rev() {
        if !selected.contains(&i) || !compact_boundary(&entries[i]) {
            continue;
        }
        let Some(anchor_id) = anchor(&entries[i]) else {
            continue;
        };
        let anchor = positions
            .get(&anchor_id.to_ascii_lowercase())
            .copied()
            .filter(|idx| selected.contains(idx))
            .ok_or(Error::Protocol("missing compact anchor"))?;
        if cutoff.is_some_and(|id| id.to_string() == anchor_id.to_ascii_lowercase())
            && !rewind_boundary(&entries[i])
        {
            if let Some(meta) = entries[i]["compactMetadata"].as_object_mut() {
                meta.remove("preservedMessages");
                meta.remove("preservedSegment");
                meta.remove("postTokens");
            }
            continue;
        }
        let kept = kept_messages(&entries, &positions, i, mode)?;
        if mode == ChainMode::Fork {
            // Kept rows remain in their original file positions. The CLI
            // reconstructs replay order on resume from the remapped metadata.
            let extra = entries[i]["compactMetadata"]["preservedMessages"]["allUuids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|id| lookup(&positions, id));
            for index in kept.into_iter().chain(extra) {
                let mut cursor = Some(index);
                while let Some(parent) = cursor {
                    if parent >= i || !in_main_session(&entries[parent]) || !selected.insert(parent)
                    {
                        break;
                    }
                    cursor = lookup(&positions, &entries[parent]["parentUuid"]);
                }
            }
        } else {
            replay = Some((anchor, kept));
            break;
        }
    }
    let length = if cutoff.is_some() {
        leaf + 1
    } else {
        entries.len()
    };
    if let Some((_, kept)) = &replay {
        selected.extend(kept);
    }
    add_parallel_tools(&mut entries[..length], &positions, &mut selected, mode);
    if let Some((_, kept)) = &mut replay {
        // A row can occur in both the active path and a replay list, or
        // repeatedly in a list. Emit it only at the first replay position.
        kept.retain(|index| selected.remove(index));
    }
    let mut order: Vec<_> = (0..entries.len())
        .filter(|&i| selected.contains(&i) || entries[i]["type"] == "content-replacement")
        .collect();
    if let Some((anchor, kept)) = replay {
        let at = order.partition_point(|&i| i <= anchor);
        order.splice(at..at, kept);
    }
    if mode == ChainMode::Fork {
        relink_fork(&mut entries, &positions, &selected, &order)?;
        // Selecting the logical path must not reorder the underlying log,
        // including sibling calls written before their assistant parent.
        if let Some(physical) = physical {
            order.sort_unstable_by_key(|&i| physical[i]);
        }
    } else {
        order_parallel_calls(&entries, &mut order);
    }
    let mut chain = Vec::new();
    let mut prompt_ids = HashMap::<String, String>::new();
    for index in order {
        let mut row = entries[index].take();
        // Keep traversing hidden parents for continuity, but never copy team
        // or subagent data into a fork that will resume as a main session.
        if row["type"] == "progress" || (mode != ChainMode::Subagent && !in_main_session(&row)) {
            continue;
        }
        if mode != ChainMode::Fork {
            // Keep the attachment intact for CLI resume, but expose the
            // original prompt UUID and its children as one continuous history.
            if !prompt_ids.is_empty()
                && let Some(parent) = row["parentUuid"].as_str()
                && let Some(id) = prompt_ids.get(&parent.to_ascii_lowercase())
            {
                row["parentUuid"] = Value::String(id.clone());
            }
            if queued_prompt(&row).is_some() && conversation(&row, mode) {
                if let Some(id) = field(&row["attachment"], "source_uuid") {
                    if positions.get(&id.to_ascii_lowercase()) != Some(&index) {
                        continue;
                    }
                    if let Some(uuid) = row["uuid"].as_str() {
                        prompt_ids.insert(uuid.to_ascii_lowercase(), id.clone());
                    }
                    row["uuid"] = Value::String(id);
                }
                row["type"] = json!("user");
                row["message"] =
                    json!({"role":"user","content":row["attachment"]["prompt"].take()});
            }
        }
        if matches!(row["type"].as_str(), Some("user" | "assistant")) && !row["message"].is_object()
        {
            return Err(Error::Protocol("missing session message payload"));
        }
        chain.push(row);
    }
    Ok(chain)
}

// Order parallel response entries by emission time for display only. The file
// order of unrelated messages, undated entries and equal timestamps remains unchanged.
fn order_parallel_calls(entries: &[Value], order: &mut [usize]) {
    let mut calls = HashMap::<_, Vec<_>>::new();
    for (slot, &index) in order.iter().enumerate() {
        let row = &entries[index];
        if row["type"] == "assistant"
            && let Some(id) = row["message"]["id"].as_str().filter(|id| !id.is_empty())
            && let Some(time) = timestamp_millis(row)
        {
            calls.entry(id).or_default().push((slot, time));
        }
    }
    for group in calls.values().filter(|group| group.len() > 1) {
        let mut by_time = group
            .iter()
            .map(|&(slot, time)| (time, order[slot]))
            .collect::<Vec<_>>();
        by_time.sort_by_key(|&(time, _)| time);
        for (&(slot, _), (_, index)) in group.iter().zip(by_time) {
            order[slot] = index;
        }
    }
}

// The CLI can store multiple assistant entries with the same API message ID,
// followed by sibling tool results. Retain all visible entries from the
// selected API response (including text or thinking between parallel tool
// calls) and recover results only from the selected calls.
fn add_parallel_tools(
    entries: &mut [Value],
    positions: &HashMap<String, usize>,
    selected: &mut HashSet<usize>,
    mode: ChainMode,
) {
    let assistant_ids: HashSet<_> = selected
        .iter()
        .filter_map(|&i| {
            let row = entries.get(i)?;
            if row["type"] == "assistant" && conversation(row, mode) {
                row["message"]["id"].as_str().filter(|id| !id.is_empty())
            } else {
                None
            }
        })
        .collect();
    let mut tools = HashMap::new();
    let mut added_assistants = Vec::new();
    for (i, row) in entries.iter().enumerate() {
        if !conversation(row, mode) || row["type"] != "assistant" {
            continue;
        }
        let msg = &row["message"];
        if !selected.contains(&i) {
            if !msg["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .is_some_and(|id| assistant_ids.contains(id))
            {
                continue;
            }
            selected.insert(i);
            added_assistants.push(i);
        }
        for block in msg["content"].as_array().into_iter().flatten() {
            if block["type"] == "tool_use"
                && let Some(id) = block["id"].as_str()
            {
                tools.insert(id.to_owned(), (i, None));
            }
        }
    }
    // Also retain any visible assistant entries (even without message.id) on
    // the parentUuid chain linking a recovered parallel entry back to selected.
    for start in added_assistants {
        let mut path = Vec::new();
        let mut cursor = lookup(positions, &entries[start]["parentUuid"]);
        let mut remaining = entries.len();
        while let Some(p) = cursor.filter(|&p| p < entries.len()) {
            if selected.contains(&p) {
                selected.extend(path);
                break;
            }
            if entries[p]["type"] != "assistant" || !conversation(&entries[p], mode) {
                break;
            }
            if remaining == 0 {
                break;
            }
            remaining -= 1;
            path.push(p);
            cursor = lookup(positions, &entries[p]["parentUuid"]);
        }
    }
    // A result on the parent chain wins even if a stale result for the
    // same call was written first on a different branch.
    for &index in selected.iter() {
        if let Some(row) = entries.get(index)
            && row["type"] == "user"
            && conversation(row, mode)
        {
            for id in result_ids(row) {
                tools.remove(id);
            }
        }
    }
    // Prefer a direct child of this response to a stray result with the
    // same call ID. Only use the latter when no direct answer was recorded.
    if tools.is_empty() {
        return;
    }
    for (i, row) in entries.iter().enumerate() {
        if row["type"] != "user" || !conversation(row, mode) || selected.contains(&i) {
            continue;
        }
        let Some(parent) = lookup(positions, &row["parentUuid"]).filter(|&p| p < entries.len())
        else {
            continue;
        };
        for id in result_ids(row) {
            if let Some((owner, preferred)) = tools.get_mut(id)
                && preferred.is_none()
                && (parent == *owner
                    || (entries[parent]["type"] == "assistant"
                        && entries[*owner]["message"]["id"]
                            .as_str()
                            .is_some_and(|mid| !mid.is_empty())
                        && entries[parent]["message"]["id"] == entries[*owner]["message"]["id"]))
            {
                *preferred = Some(i);
            }
        }
    }
    for (i, row) in entries.iter_mut().enumerate() {
        if tools.is_empty() {
            break;
        }
        if row["type"] == "user"
            && conversation(row, mode)
            && !selected.contains(&i)
            && let Some(blocks) = row
                .pointer_mut("/message/content")
                .and_then(Value::as_array_mut)
        {
            // A sibling row can answer several calls, including ones already
            // answered on the selected branch. Only recover missing blocks;
            // keep companion blocks (such as text) when no duplicate tool
            // result had to be stripped from this row.
            let mut recovered = false;
            let mut dropped_tool_result = false;
            let mut keep = Vec::with_capacity(blocks.len());
            for block in blocks.iter() {
                if block["type"] == "tool_result" {
                    let take = block["tool_use_id"].as_str().is_some_and(|id| {
                        tools
                            .get(id)
                            .is_some_and(|(_, preferred)| preferred.is_none_or(|p| p == i))
                            && tools.remove(id).is_some()
                    });
                    if take {
                        recovered = true;
                    } else {
                        dropped_tool_result = true;
                    }
                    keep.push(take);
                } else {
                    keep.push(true);
                }
            }
            if recovered {
                let mut iter = keep.into_iter();
                blocks.retain(|block| {
                    let take = iter.next().unwrap_or(false);
                    take && (!dropped_tool_result || block["type"] == "tool_result")
                });
                selected.insert(i);
            }
        }
    }
}

fn result_ids(row: &Value) -> impl Iterator<Item = &str> {
    row["message"]["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "tool_result")
        .filter_map(|block| block["tool_use_id"].as_str())
}

fn remap_compact_metadata(entry: &mut Value, remapped: &HashMap<String, String>) -> Result<()> {
    let Some(meta) = entry
        .get_mut("compactMetadata")
        .and_then(Value::as_object_mut)
    else {
        return Ok(());
    };
    meta.remove("runningTurnSends");
    for name in ["preservedMessages", "preservedSegment"] {
        if let Some(refs) = meta.get_mut(name).and_then(Value::as_object_mut) {
            for key in ["anchorUuid", "headUuid", "tailUuid", "uuids", "allUuids"] {
                let Some(value) = refs.get_mut(key) else {
                    continue;
                };
                let map_uuid = |id: &mut Value| -> Result<()> {
                    let mapped = id
                        .as_str()
                        .and_then(|id| remapped.get(&id.to_ascii_lowercase()))
                        .ok_or(Error::Protocol("invalid compact message reference"))?;
                    *id = Value::String(mapped.clone());
                    Ok(())
                };
                if let Some(ids) = value.as_array_mut() {
                    let mut seen = HashSet::new();
                    for id in ids.iter_mut() {
                        map_uuid(id)?;
                    }
                    // Duplicate replay UUIDs would turn into self-parent links
                    // when the CLI reconstructs its active path.
                    ids.retain(|id| seen.insert(id.clone()));
                } else {
                    map_uuid(value)?;
                }
            }
        }
    }
    Ok(())
}

pub(super) fn timestamp_now() -> Result<String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Protocol("storage clock predates Unix epoch"))?;
    jiff::Timestamp::from_duration(
        jiff::SignedDuration::try_from(now)
            .map_err(|_| Error::Protocol("storage timestamp outside supported range"))?,
    )
    .map_err(|_| Error::Protocol("storage timestamp outside supported range"))
    .map(|timestamp| timestamp.to_string())
}

pub(super) fn build_fork_entries(
    chain: Vec<Value>,
    source: &str,
    id: &str,
    title: Option<String>,
) -> Result<Vec<Value>> {
    let timestamp = timestamp_now()?;
    let mut out = Vec::with_capacity(chain.len() + usize::from(title.is_some()));
    // A boundary refers forward to its summary and backward to the rows it
    // keeps. Allocate every UUID before rewriting either direction.
    let remapped: HashMap<_, _> = chain
        .iter()
        .filter(|row| row["type"] != "content-replacement")
        .filter_map(|row| row["uuid"].as_str())
        .map(|uuid| (uuid.to_ascii_lowercase(), Uuid::new_v4().to_string()))
        .collect();
    let map_id = |old: &str| remapped.get(&old.to_ascii_lowercase());
    let mut replacements = Vec::new();
    for mut entry in chain {
        if entry["type"] == "content-replacement" {
            if entry["sessionId"] == source {
                let Value::Array(mut items) = entry["replacements"].take() else {
                    return Err(Error::Protocol("invalid content replacements"));
                };
                replacements.append(&mut items);
            }
            continue;
        }
        let original =
            field(&entry, "uuid").ok_or(Error::Protocol("missing session message UUID"))?;
        let uuid = map_id(&original).ok_or(Error::Protocol("missing session message UUID"))?;
        let parent = entry["parentUuid"].as_str().and_then(map_id);
        if entry["attachment"]["type"] == "queued_command"
            && let Some(mapped) = entry["attachment"]["source_uuid"].as_str().and_then(map_id)
        {
            entry["attachment"]["source_uuid"] = Value::String(mapped.clone());
        }
        remap_compact_metadata(&mut entry, &remapped)?;
        let object = entry
            .as_object_mut()
            .ok_or(Error::Protocol("invalid session entry"))?;
        if let Some(logical) = object.remove("logicalParentUuid")
            && let Some(mapped) = logical.as_str().and_then(map_id)
        {
            object.insert("logicalParentUuid".into(), Value::String(mapped.clone()));
        }
        object.remove("teamName");
        object.remove("agentName");
        object.remove("sourceToolAssistantUUID");
        object.remove("slug");
        entry["sessionId"] = json!(id);
        entry["uuid"] = json!(uuid);
        entry["parentUuid"] = json!(parent);
        entry["forkedFrom"] = json!({"sessionId":source,"messageUuid":original});
        out.push(entry);
    }
    if !replacements.is_empty() {
        out.push(json!({"type":"content-replacement","sessionId":id,
            "replacements":replacements,"uuid":Uuid::new_v4().to_string(),"timestamp":timestamp}));
    }
    if let Some(title) =
        title.or_else(|| out.is_empty().then(|| "Forked session (fork)".to_owned()))
    {
        let mut row = custom_title_entry(id, &title);
        row["uuid"] = json!(Uuid::new_v4().to_string());
        row["timestamp"] = json!(timestamp);
        out.push(row);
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
