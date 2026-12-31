//! Windows-specific CLI discovery, official npm shim bypass, batch safety,
//! and long-argument spilling to temporary files.

use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read, Write},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::Arc,
};

use tempfile::TempPath;

use crate::{ClaudeOptions, Error, Result};

/// Maximum size of a `.cmd` file we will inspect as a potential standard npm shim.
const MAX_SHIM_BYTES: u64 = 4096;

/// Win32 `CreateProcessW` allows 32,767 UTF-16 code units including the trailing NUL.
/// Keep a small safety margin for path quoting differences.
const MAX_NATIVE_CMDLINE_UTF16: usize = 32_000;

/// `cmd.exe` limits command lines to 8,191 characters. Reserve room for
/// `cmd.exe /d /c`, escaping overhead, and expansion inside the batch file.
const MAX_BATCH_CMDLINE_UTF16: usize = 7_500;

const ENDLOCAL_CMD_SHIM_PREFIX: &str = "endlocal & goto #_undefined_# 2>nul || title %comspec% &";

pub(super) struct PreparedLaunch {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub temp_files: Vec<TempPath>,
}

#[derive(Debug, PartialEq, Eq)]
enum ShimTarget<'a> {
    Node {
        target: &'a str,
        check_adjacent_node: bool,
    },
    Native {
        target: &'a str,
    },
}

struct ResolvedShim {
    program: PathBuf,
    prefix_args: Vec<OsString>,
}

pub(super) fn is_batch(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));
    };
    let trimmed = name.trim_end_matches(['.', ' ']);
    Path::new(trimmed)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
}

fn is_cmd(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd"))
}

fn has_executable_extension(path: &Path) -> bool {
    path.extension().is_some_and(|ext| {
        ext.eq_ignore_ascii_case("exe")
            || ext.eq_ignore_ascii_case("cmd")
            || ext.eq_ignore_ascii_case("bat")
            || ext.eq_ignore_ascii_case("com")
    })
}

fn append_extension(path: &Path, ext: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".");
    os.push(ext);
    PathBuf::from(os)
}

pub(super) fn find_in(dir: &Path, name: &Path) -> Option<PathBuf> {
    let path = if dir.as_os_str().is_empty() {
        name.to_path_buf()
    } else {
        dir.join(name)
    };
    if has_executable_extension(&path) {
        return super::executable(&path).then_some(path);
    }
    for ext in ["exe", "cmd", "bat"] {
        let candidate = append_extension(&path, ext);
        if super::executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

pub(super) fn prepare_launch(
    discovered: &Path,
    args: Vec<String>,
    options: &ClaudeOptions,
) -> Result<PreparedLaunch> {
    let (program, prefix_args, batch) = if is_batch(discovered) {
        if is_cmd(discovered)
            && let Some(resolved) = resolve_npm_claude_shim(discovered, options)?
        {
            (resolved.program, resolved.prefix_args, false)
        } else {
            (discovered.to_path_buf(), Vec::new(), true)
        }
    } else {
        (discovered.to_path_buf(), Vec::new(), false)
    };

    if batch && args.iter().any(|arg| has_unsafe_batch_char(arg)) {
        return Err(Error::InvalidOption(
            "unsafe batch-file argument, specify the native claude.exe",
        ));
    }

    let limit = if batch {
        MAX_BATCH_CMDLINE_UTF16
    } else {
        MAX_NATIVE_CMDLINE_UTF16
    };

    let (final_args, temp_files) = spill_long_args(&program, &prefix_args, args, limit, batch)?;

    let mut all_args = prefix_args;
    all_args.extend(final_args);

    Ok(PreparedLaunch {
        program,
        args: all_args,
        temp_files,
    })
}

fn has_unsafe_batch_char(s: &str) -> bool {
    s.contains(['\0', '\r', '\n', '"', '%', '!', '&', '|', '<', '>', '^'])
}

fn os_has_unsafe_batch_char(s: &OsStr) -> bool {
    s.encode_wide().any(|u| {
        matches!(
            u,
            0 | 0x0d | 0x0a | 0x22 | 0x25 | 0x21 | 0x26 | 0x7c | 0x3c | 0x3e | 0x5e
        )
    })
}

fn resolve_npm_claude_shim(
    shim_path: &Path,
    options: &ClaudeOptions,
) -> Result<Option<ResolvedShim>> {
    let Ok(metadata) = fs::metadata(shim_path) else {
        return Ok(None);
    };
    if !metadata.is_file() || metadata.len() > MAX_SHIM_BYTES {
        return Ok(None);
    }
    let Ok(file) = fs::File::open(shim_path) else {
        return Ok(None);
    };
    let mut raw = Vec::new();
    if file.take(MAX_SHIM_BYTES + 1).read_to_end(&mut raw).is_err()
        || raw.len() as u64 > MAX_SHIM_BYTES
    {
        return Ok(None);
    }
    let Ok(contents) = std::str::from_utf8(&raw) else {
        return Ok(None);
    };
    let Some(shim_dir) = shim_path.parent() else {
        return Ok(None);
    };
    let Some(target) = parse_standard_cmd_shim(contents) else {
        return Ok(None);
    };

    match target {
        ShimTarget::Native { target } => {
            let Some(exe) = validate_official_target(shim_dir, target, false) else {
                return Ok(None);
            };
            Ok(Some(ResolvedShim {
                program: exe,
                prefix_args: Vec::new(),
            }))
        }
        ShimTarget::Node {
            target,
            check_adjacent_node,
        } => {
            let Some(script) = validate_official_target(shim_dir, target, true) else {
                return Ok(None);
            };
            let Some(node) = find_node_exe(shim_dir, check_adjacent_node, options) else {
                return Err(Error::Spawn {
                    path: PathBuf::from("node.exe"),
                    source: Arc::new(io::Error::new(
                        io::ErrorKind::NotFound,
                        "node.exe not found on PATH for npm claude.cmd shim",
                    )),
                });
            };
            Ok(Some(ResolvedShim {
                program: node,
                prefix_args: vec![script.into_os_string()],
            }))
        }
    }
}

fn find_node_exe(
    shim_dir: &Path,
    check_adjacent: bool,
    options: &ClaudeOptions,
) -> Option<PathBuf> {
    if check_adjacent {
        let adjacent = shim_dir.join("node.exe");
        if super::executable(&adjacent) {
            return std::path::absolute(adjacent).ok();
        }
    }
    let path_var = match options.env_override("PATH") {
        Some(value) => value.clone(),
        None => env::var_os("PATH"),
    };
    if let Some(path_var) = path_var {
        for dir in env::split_paths(&path_var) {
            if !dir.as_os_str().is_empty() {
                let candidate = dir.join("node.exe");
                if super::executable(&candidate) {
                    return std::path::absolute(candidate).ok();
                }
            }
        }
    }
    None
}

/// Strictly parse standard npm / pnpm `cmd-shim` templates.
/// Any extra commands, comments, environment assignments, or unknown flags
/// cause `None` so custom `.cmd` wrappers stay on the strict batch guard.
fn parse_standard_cmd_shim(contents: &str) -> Option<ShimTarget<'_>> {
    let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    let mut lines: Vec<&str> = contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    if lines[0].eq_ignore_ascii_case("@echo off") {
        lines.remove(0);
    }
    if lines.is_empty() {
        return None;
    }

    if let Some(target) = parse_dp0_shim(&lines) {
        return Some(target);
    }
    if let Some(target) = parse_classic_node_shim(&lines) {
        return Some(target);
    }
    parse_classic_native_shim(&lines)
}

fn parse_dp0_shim<'a>(lines: &[&'a str]) -> Option<ShimTarget<'a>> {
    // Either top `:find_dp0` (npm cmd-shim v3-v7) or bottom `:find_dp0` (pnpm cmd-shim).
    let body = if lines.len() >= 8
        && lines[0].eq_ignore_ascii_case("goto start")
        && lines[1].eq_ignore_ascii_case(":find_dp0")
        && (lines[2].eq_ignore_ascii_case("set dp0=%~dp0")
            || lines[2].eq_ignore_ascii_case(r#"set "dp0=%~dp0""#))
        && lines[3].eq_ignore_ascii_case("exit /b")
        && lines[4].eq_ignore_ascii_case(":start")
        && lines[5].eq_ignore_ascii_case("setlocal")
        && lines[6].eq_ignore_ascii_case("call :find_dp0")
    {
        &lines[7..]
    } else if lines.len() >= 7
        && lines[0].eq_ignore_ascii_case("setlocal")
        && lines[1].eq_ignore_ascii_case("call :find_dp0")
        && lines[lines.len() - 4].eq_ignore_ascii_case("exit /b %errorlevel%")
        && lines[lines.len() - 3].eq_ignore_ascii_case(":find_dp0")
        && (lines[lines.len() - 2].eq_ignore_ascii_case("set dp0=%~dp0")
            || lines[lines.len() - 2].eq_ignore_ascii_case(r#"set "dp0=%~dp0""#))
        && lines[lines.len() - 1].eq_ignore_ascii_case("exit /b")
    {
        &lines[2..lines.len() - 4]
    } else {
        return None;
    };

    // Node selector + invoke line.
    if body.len() == 7
        && is_dp0_node_if_exist(body[0])
        && is_dp0_node_set_prog(body[1])
        && body[2].eq_ignore_ascii_case(") else (")
        && body[3].eq_ignore_ascii_case(r#"set "_prog=node""#)
        && is_pathext_strip(body[4])
        && body[5] == ")"
    {
        let invoke = strip_endlocal_prefix(body[6]);
        let target = parse_prog_invoke(invoke, r#""%_prog%""#)?;
        return Some(ShimTarget::Node {
            target,
            check_adjacent_node: true,
        });
    }

    // Direct native exe invoke line.
    if body.len() == 1 {
        let invoke = strip_endlocal_prefix(body[0]);
        let target = parse_direct_invoke(invoke)?;
        return Some(ShimTarget::Native { target });
    }

    None
}

fn parse_classic_node_shim<'a>(lines: &[&'a str]) -> Option<ShimTarget<'a>> {
    if lines.len() != 7 {
        return None;
    }
    let if_line = lines[0].strip_prefix('@').unwrap_or(lines[0]);
    if !(if_line.eq_ignore_ascii_case(r#"if exist "%~dp0\node.exe" ("#)
        || if_line.eq_ignore_ascii_case(r#"if exist "%~dp0node.exe" ("#))
    {
        return None;
    }
    let target_a = parse_prog_invoke(lines[1], r#""%~dp0\node.exe""#)
        .or_else(|| parse_prog_invoke(lines[1], r#""%~dp0node.exe""#))?;
    if !lines[2].eq_ignore_ascii_case(") else (") {
        return None;
    }
    let setlocal = lines[3].strip_prefix('@').unwrap_or(lines[3]);
    let pathext = lines[4].strip_prefix('@').unwrap_or(lines[4]);
    if !setlocal.eq_ignore_ascii_case("setlocal") || !is_pathext_strip(pathext) {
        return None;
    }
    let target_b = parse_prog_invoke(lines[5], "node")?;
    if lines[6] != ")" || target_a != target_b {
        return None;
    }
    Some(ShimTarget::Node {
        target: target_a,
        check_adjacent_node: true,
    })
}

fn parse_classic_native_shim<'a>(lines: &[&'a str]) -> Option<ShimTarget<'a>> {
    if lines.len() != 1 {
        return None;
    }
    let invoke = lines[0].strip_prefix('@').unwrap_or(lines[0]);
    let target = parse_direct_invoke(invoke)?;
    // Classic native shim has no `:find_dp0`, so require `%~dp0`.
    if !starts_with_ascii_ignore_case(target, "%~dp0") {
        return None;
    }
    Some(ShimTarget::Native { target })
}

fn is_dp0_node_if_exist(line: &str) -> bool {
    line.eq_ignore_ascii_case(r#"if exist "%dp0%\node.exe" ("#)
        || line.eq_ignore_ascii_case(r#"if exist "%dp0%node.exe" ("#)
}

fn is_dp0_node_set_prog(line: &str) -> bool {
    line.eq_ignore_ascii_case(r#"set "_prog=%dp0%\node.exe""#)
        || line.eq_ignore_ascii_case(r#"set "_prog=%dp0%node.exe""#)
}

fn is_pathext_strip(line: &str) -> bool {
    line.eq_ignore_ascii_case("set pathext=%pathext:;.js;=;%")
        || line.eq_ignore_ascii_case(r#"set "pathext=%pathext:;.js;=;%""#)
}

fn strip_endlocal_prefix(line: &str) -> &str {
    if line.len() > ENDLOCAL_CMD_SHIM_PREFIX.len()
        && starts_with_ascii_ignore_case(line, ENDLOCAL_CMD_SHIM_PREFIX)
    {
        line[ENDLOCAL_CMD_SHIM_PREFIX.len()..].trim_start()
    } else {
        line
    }
}

fn parse_prog_invoke<'a>(line: &'a str, expected_prog: &str) -> Option<&'a str> {
    if !starts_with_ascii_ignore_case(line, expected_prog) {
        return None;
    }
    let rest = &line[expected_prog.len()..];
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    parse_direct_invoke(rest.trim_start())
}

fn parse_direct_invoke(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('"')?;
    let end_quote = rest.find('"')?;
    let target = &rest[..end_quote];
    let after = &rest[end_quote + 1..];
    if !after.starts_with(char::is_whitespace) || after.trim() != "%*" {
        return None;
    }
    Some(target)
}

fn starts_with_ascii_ignore_case(haystack: &str, prefix: &str) -> bool {
    haystack
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// Validate that `raw_target` is a clean relative path under `shim_dir` pointing
/// to the official `@anthropic-ai/claude-code` package (`cli.js` or `claude.exe`).
fn validate_official_target(shim_dir: &Path, raw_target: &str, is_node: bool) -> Option<PathBuf> {
    let remainder = if starts_with_ascii_ignore_case(raw_target, "%dp0%")
        || starts_with_ascii_ignore_case(raw_target, "%~dp0")
    {
        &raw_target[5..]
    } else {
        return None;
    };

    if has_unsafe_batch_char(remainder) || remainder.contains(':') {
        return None;
    }

    let remainder = remainder
        .strip_prefix('\\')
        .or_else(|| remainder.strip_prefix('/'))
        .unwrap_or(remainder);
    if remainder.is_empty() {
        return None;
    }

    let segments: Vec<&str> = remainder.split(['\\', '/']).collect();
    if segments.iter().any(|seg| seg.is_empty() || *seg == ".") {
        return None;
    }

    let (base_dir, pkg, tail) = if segments.first() == Some(&"..") {
        // Local npm/pnpm `.bin` shim: `<prefix>/node_modules/.bin/claude.cmd` -> `../...`
        let in_node_modules_bin = shim_dir
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(".bin"))
            && shim_dir
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|n| n.eq_ignore_ascii_case("node_modules"));
        if !in_node_modules_bin {
            return None;
        }
        let rest = &segments[1..];
        if rest.contains(&"..") {
            return None;
        }
        let (pkg, tail) = match_inside_node_modules(rest)?;
        (shim_dir.parent()?, pkg, tail)
    } else {
        if segments.contains(&"..") {
            return None;
        }
        let (pkg, tail) = match_global_node_modules(&segments)?;
        (shim_dir, pkg, tail)
    };

    if is_node {
        if !pkg.eq_ignore_ascii_case("claude-code") {
            return None;
        }
        let valid_tail = match tail {
            [file] => file.eq_ignore_ascii_case("cli.js"),
            [dir, file] => {
                (dir.eq_ignore_ascii_case("bin") || dir.eq_ignore_ascii_case("dist"))
                    && file.eq_ignore_ascii_case("cli.js")
            }
            _ => false,
        };
        if !valid_tail {
            return None;
        }
    } else {
        let valid_pkg = pkg.eq_ignore_ascii_case("claude-code")
            || pkg.eq_ignore_ascii_case("claude-code-win32-x64")
            || pkg.eq_ignore_ascii_case("claude-code-win32-arm64");
        let valid_tail = match tail {
            [file] => file.eq_ignore_ascii_case("claude.exe"),
            [dir, file] => {
                (dir.eq_ignore_ascii_case("bin") || dir.eq_ignore_ascii_case("vendor"))
                    && file.eq_ignore_ascii_case("claude.exe")
            }
            _ => false,
        };
        if !valid_pkg || !valid_tail {
            return None;
        }
    }

    let rel_segments = if segments.first() == Some(&"..") {
        &segments[1..]
    } else {
        &segments[..]
    };
    let mut resolved = base_dir.to_path_buf();
    for seg in rel_segments {
        resolved.push(seg);
    }
    let resolved = std::path::absolute(resolved).ok()?;
    super::executable(&resolved).then_some(resolved)
}

fn match_inside_node_modules<'a>(segments: &'a [&'a str]) -> Option<(&'a str, &'a [&'a str])> {
    if segments.len() >= 3 && segments[0].eq_ignore_ascii_case("@anthropic-ai") {
        return Some((segments[1], &segments[2..]));
    }
    if segments.len() >= 6
        && segments[0].eq_ignore_ascii_case(".pnpm")
        && starts_with_ascii_ignore_case(segments[1], "@anthropic-ai+claude-code")
        && segments[2].eq_ignore_ascii_case("node_modules")
        && segments[3].eq_ignore_ascii_case("@anthropic-ai")
    {
        return Some((segments[4], &segments[5..]));
    }
    None
}

fn match_global_node_modules<'a>(segments: &'a [&'a str]) -> Option<(&'a str, &'a [&'a str])> {
    if segments.len() >= 4
        && segments[0].eq_ignore_ascii_case("node_modules")
        && segments[1].eq_ignore_ascii_case("@anthropic-ai")
    {
        return Some((segments[2], &segments[3..]));
    }
    // pnpm global store layout: `global/<ver>/.pnpm/@anthropic-ai+claude-code.../node_modules/@anthropic-ai/...`
    if segments.len() >= 7 && segments[0].eq_ignore_ascii_case("global") {
        let pnpm_pos = segments
            .iter()
            .position(|seg| seg.eq_ignore_ascii_case(".pnpm"))?;
        return match_inside_node_modules(&segments[pnpm_pos..]);
    }
    None
}

#[derive(Clone, Copy)]
enum SpillKind {
    SystemPrompt,
    AppendSystemPrompt,
    McpConfig,
    Settings,
}

impl SpillKind {
    fn file_flag(self) -> &'static str {
        match self {
            Self::SystemPrompt => "--system-prompt-file",
            Self::AppendSystemPrompt => "--append-system-prompt-file",
            Self::McpConfig => "--mcp-config",
            Self::Settings => "--settings",
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::SystemPrompt | Self::AppendSystemPrompt => ".txt",
            Self::McpConfig | Self::Settings => ".json",
        }
    }
}

struct SpillSlot {
    index: usize,
    two_arg: bool,
    kind: SpillKind,
    encoded_len: usize,
}

fn spill_long_args(
    program: &Path,
    prefix_args: &[OsString],
    args: Vec<String>,
    limit: usize,
    batch: bool,
) -> Result<(Vec<OsString>, Vec<TempPath>)> {
    let mut os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
    if command_line_utf16_len(program, prefix_args, &os_args) <= limit {
        return Ok((os_args, Vec::new()));
    }

    let mut slots = find_spill_slots(&args);
    slots.sort_by_key(|slot| std::cmp::Reverse(slot.encoded_len));

    let temp_dir = std::path::absolute(env::temp_dir())?;
    let mut temp_files = Vec::new();

    for slot in slots {
        let current_len = command_line_utf16_len(program, prefix_args, &os_args);
        if current_len <= limit {
            break;
        }
        let value = extract_slot_value(&args, &slot);
        let temp_path = write_temp_arg_file(&temp_dir, slot.kind.suffix(), value)?;
        let abs_path = std::path::absolute(&temp_path)?;

        if batch && os_has_unsafe_batch_char(abs_path.as_os_str()) {
            return Err(Error::InvalidOption(
                "unsafe batch-file argument, specify the native claude.exe",
            ));
        }

        let (orig_first, orig_second) = if slot.two_arg {
            (
                os_args[slot.index].clone(),
                Some(os_args[slot.index + 1].clone()),
            )
        } else {
            (os_args[slot.index].clone(), None)
        };

        if slot.two_arg {
            os_args[slot.index] = OsString::from(slot.kind.file_flag());
            os_args[slot.index + 1] = abs_path.into_os_string();
        } else {
            let mut replacement = OsString::from(slot.kind.file_flag());
            replacement.push("=");
            replacement.push(abs_path.as_os_str());
            os_args[slot.index] = replacement;
        }

        let new_len = command_line_utf16_len(program, prefix_args, &os_args);
        if new_len < current_len {
            temp_files.push(temp_path);
        } else {
            // Spilling this short argument would not shorten the command line; restore it
            // and drop the temporary file immediately.
            os_args[slot.index] = orig_first;
            if let Some(second) = orig_second {
                os_args[slot.index + 1] = second;
            }
        }
    }

    if command_line_utf16_len(program, prefix_args, &os_args) > limit {
        return Err(Error::InvalidOption(if batch {
            "command line exceeds Windows batch length limit"
        } else {
            "command line exceeds Windows length limit"
        }));
    }

    Ok((os_args, temp_files))
}

fn find_spill_slots(args: &[String]) -> Vec<SpillSlot> {
    let mut slots = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if let Some((kind, inline_json_only)) = match_attached_flag(arg) {
            let value = arg.split_once('=').map_or("", |(_, v)| v);
            if !inline_json_only || is_inline_json_object(value) {
                slots.push(SpillSlot {
                    index: i,
                    two_arg: false,
                    kind,
                    encoded_len: encoded_arg_utf16_len(OsStr::new(arg)),
                });
            }
            i += 1;
        } else if let Some((kind, inline_json_only)) = match_separate_flag(arg)
            && i + 1 < args.len()
        {
            let value = &args[i + 1];
            if !inline_json_only || is_inline_json_object(value) {
                let encoded_len = encoded_arg_utf16_len(OsStr::new(arg))
                    + 1
                    + encoded_arg_utf16_len(OsStr::new(value));
                slots.push(SpillSlot {
                    index: i,
                    two_arg: true,
                    kind,
                    encoded_len,
                });
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    slots
}

fn match_attached_flag(arg: &str) -> Option<(SpillKind, bool)> {
    if arg.starts_with("--system-prompt=") {
        Some((SpillKind::SystemPrompt, false))
    } else if arg.starts_with("--append-system-prompt=") {
        Some((SpillKind::AppendSystemPrompt, false))
    } else if arg.starts_with("--mcp-config=") {
        Some((SpillKind::McpConfig, true))
    } else if arg.starts_with("--settings=") {
        Some((SpillKind::Settings, true))
    } else {
        None
    }
}

fn match_separate_flag(arg: &str) -> Option<(SpillKind, bool)> {
    match arg {
        "--system-prompt" => Some((SpillKind::SystemPrompt, false)),
        "--append-system-prompt" => Some((SpillKind::AppendSystemPrompt, false)),
        "--mcp-config" => Some((SpillKind::McpConfig, true)),
        "--settings" => Some((SpillKind::Settings, true)),
        _ => None,
    }
}

fn is_inline_json_object(value: &str) -> bool {
    value.trim_start().starts_with('{')
}

fn extract_slot_value<'a>(args: &'a [String], slot: &SpillSlot) -> &'a str {
    if slot.two_arg {
        &args[slot.index + 1]
    } else {
        args[slot.index].split_once('=').map_or("", |(_, v)| v)
    }
}

fn write_temp_arg_file(dir: &Path, suffix: &str, content: &str) -> Result<TempPath> {
    let mut file = tempfile::Builder::new()
        .prefix("claude-sdk-")
        .suffix(suffix)
        .tempfile_in(dir)?;
    file.write_all(content.as_bytes())?;
    file.flush()?;
    Ok(file.into_temp_path())
}

fn command_line_utf16_len(program: &Path, prefix_args: &[OsString], args: &[OsString]) -> usize {
    // Rust quotes argv[0] unconditionally when building the Win32 command line.
    let mut total = program.as_os_str().encode_wide().count() + 2;
    for arg in prefix_args.iter().chain(args.iter()) {
        total += 1 + encoded_arg_utf16_len(arg);
    }
    // Trailing NUL code unit.
    total + 1
}

/// Computes the UTF-16 code unit length of one argument after Win32 CRT quoting.
fn encoded_arg_utf16_len(arg: &OsStr) -> usize {
    const SPACE: u16 = b' ' as u16;
    const TAB: u16 = b'\t' as u16;
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;

    let mut is_empty = true;
    let mut quote = false;
    for u in arg.encode_wide() {
        is_empty = false;
        if u == SPACE || u == TAB || u == QUOTE {
            quote = true;
            break;
        }
    }
    if is_empty {
        return 2;
    }

    let mut len = usize::from(quote) * 2;
    let mut backslashes = 0usize;
    for u in arg.encode_wide() {
        if u == BACKSLASH {
            backslashes += 1;
        } else if u == QUOTE {
            len += backslashes * 2 + 2;
            backslashes = 0;
        } else {
            len += backslashes + 1;
            backslashes = 0;
        }
    }
    len += if quote { backslashes * 2 } else { backslashes };
    len
}

#[cfg(test)]
mod tests {
    use super::*;

    const NPM_V10_SHIM: &str = "\
@ECHO off\r\n\
GOTO start\r\n\
:find_dp0\r\n\
SET dp0=%~dp0\r\n\
EXIT /b\r\n\
:start\r\n\
SETLOCAL\r\n\
CALL :find_dp0\r\n\
\r\n\
IF EXIST \"%dp0%\\node.exe\" (\r\n\
  SET \"_prog=%dp0%\\node.exe\"\r\n\
) ELSE (\r\n\
  SET \"_prog=node\"\r\n\
  SET PATHEXT=%PATHEXT:;.JS;=;%\r\n\
)\r\n\
\r\n\
endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \"%dp0%\\node_modules\\@anthropic-ai\\claude-code\\cli.js\" %*\r\n";

    const NPM_V6_SHIM: &str = "\
@IF EXIST \"%~dp0\\node.exe\" (\r\n\
  \"%~dp0\\node.exe\"  \"%~dp0\\node_modules\\@anthropic-ai\\claude-code\\cli.js\" %*\r\n\
) ELSE (\r\n\
  @SETLOCAL\r\n\
  @SET PATHEXT=%PATHEXT:;.JS;=;%\r\n\
  node  \"%~dp0\\node_modules\\@anthropic-ai\\claude-code\\cli.js\" %*\r\n\
)\r\n";

    const PNPM_LOCAL_SHIM: &str = "\
@ECHO off\r\n\
SETLOCAL\r\n\
CALL :find_dp0\r\n\
IF EXIST \"%dp0%\\node.exe\" (\r\n\
  SET \"_prog=%dp0%\\node.exe\"\r\n\
) ELSE (\r\n\
  SET \"_prog=node\"\r\n\
  SET PATHEXT=%PATHEXT:;.JS;=;%\r\n\
)\r\n\
\"%_prog%\" \"%dp0%\\..\\.pnpm\\@anthropic-ai+claude-code@2.1.0\\node_modules\\@anthropic-ai\\claude-code\\cli.js\" %*\r\n\
EXIT /b %errorlevel%\r\n\
:find_dp0\r\n\
SET dp0=%~dp0\r\n\
EXIT /b\r\n";

    const NPM_NATIVE_SHIM: &str = "\
@ECHO off\r\n\
GOTO start\r\n\
:find_dp0\r\n\
SET dp0=%~dp0\r\n\
EXIT /b\r\n\
:start\r\n\
SETLOCAL\r\n\
CALL :find_dp0\r\n\
endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%dp0%\\node_modules\\@anthropic-ai\\claude-code\\claude.exe\" %*\r\n";

    #[test]
    fn parses_standard_npm_and_pnpm_shims() {
        assert_eq!(
            parse_standard_cmd_shim(NPM_V10_SHIM),
            Some(ShimTarget::Node {
                target: r"%dp0%\node_modules\@anthropic-ai\claude-code\cli.js",
                check_adjacent_node: true,
            })
        );
        assert_eq!(
            parse_standard_cmd_shim(NPM_V6_SHIM),
            Some(ShimTarget::Node {
                target: r"%~dp0\node_modules\@anthropic-ai\claude-code\cli.js",
                check_adjacent_node: true,
            })
        );
        assert_eq!(
            parse_standard_cmd_shim(PNPM_LOCAL_SHIM),
            Some(ShimTarget::Node {
                target: r"%dp0%\..\.pnpm\@anthropic-ai+claude-code@2.1.0\node_modules\@anthropic-ai\claude-code\cli.js",
                check_adjacent_node: true,
            })
        );
        assert_eq!(
            parse_standard_cmd_shim(NPM_NATIVE_SHIM),
            Some(ShimTarget::Native {
                target: r"%dp0%\node_modules\@anthropic-ai\claude-code\claude.exe",
            })
        );
    }

    #[test]
    fn rejects_modified_or_arbitrary_cmd_files() {
        let cases = [
            "@echo off\r\n\"C:\\mock.exe\" %*\r\n",
            "@echo off\r\nrem %dp0%\\node_modules\\@anthropic-ai\\claude-code\\cli.js\r\nevil.exe %*\r\n",
            &format!("SET EXTRA=1\r\n{NPM_V10_SHIM}"),
            &NPM_V10_SHIM.replace("cli.js\" %*", "cli.js\" --extra %*"),
            &NPM_V6_SHIM.replace("node  \"%~dp0\\", "node  \"%~dp0\\other\\"),
            // Classic single-line native shim with `%dp0%` instead of `%~dp0` is not valid without `:find_dp0`.
            "\"%dp0%\\node_modules\\@anthropic-ai\\claude-code\\claude.exe\" %*\r\n",
        ];
        for case in cases {
            assert_eq!(parse_standard_cmd_shim(case), None, "should reject: {case}");
        }
    }

    #[test]
    fn validates_official_package_targets_and_blocks_traversal_or_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // Global npm layout.
        let cli_js = root.join(r"node_modules\@anthropic-ai\claude-code\cli.js");
        fs::create_dir_all(cli_js.parent().unwrap()).unwrap();
        fs::write(&cli_js, "console.log('ok');").unwrap();

        let sibling_exe = root.join("claude.exe");
        fs::write(&sibling_exe, b"fake").unwrap();

        let other_pkg = root.join(r"node_modules\other\cli.js");
        fs::create_dir_all(other_pkg.parent().unwrap()).unwrap();
        fs::write(&other_pkg, "console.log('evil');").unwrap();

        assert_eq!(
            validate_official_target(
                root,
                r"%dp0%\node_modules\@anthropic-ai\claude-code\cli.js",
                true
            ),
            Some(std::path::absolute(&cli_js).unwrap())
        );
        // Never allow adjacent exe, other packages, or path traversal.
        assert_eq!(
            validate_official_target(root, r"%dp0%\claude.exe", false),
            None
        );
        assert_eq!(
            validate_official_target(root, r"%dp0%\node_modules\other\cli.js", true),
            None
        );
        assert_eq!(
            validate_official_target(
                root,
                r"%dp0%\node_modules\@anthropic-ai\claude-code\..\..\..\claude.exe",
                false
            ),
            None
        );
        assert_eq!(
            validate_official_target(root, r"%dp0%\..\@anthropic-ai\claude-code\cli.js", true),
            None
        );

        // Local node_modules/.bin layout allows a single leading `..`.
        let bin_dir = root.join(r"node_modules\.bin");
        fs::create_dir_all(&bin_dir).unwrap();
        assert_eq!(
            validate_official_target(&bin_dir, r"%dp0%\..\@anthropic-ai\claude-code\cli.js", true),
            Some(std::path::absolute(&cli_js).unwrap())
        );
    }

    #[test]
    fn find_in_supports_exe_cmd_bat_and_dotted_names_without_picking_posix_script() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // Extensionless POSIX script next to claude.bat: must pick claude.bat.
        fs::write(root.join("claude"), "#!/bin/sh\n").unwrap();
        assert_eq!(find_in(root, Path::new("claude")), None);

        fs::write(root.join("claude.bat"), "@echo off\r\n").unwrap();
        assert_eq!(
            find_in(root, Path::new("claude")),
            Some(root.join("claude.bat"))
        );

        fs::write(root.join("claude.cmd"), "@echo off\r\n").unwrap();
        assert_eq!(
            find_in(root, Path::new("claude")),
            Some(root.join("claude.cmd"))
        );

        fs::write(root.join("claude.exe"), b"mz").unwrap();
        assert_eq!(
            find_in(root, Path::new("claude")),
            Some(root.join("claude.exe"))
        );

        // Dotted stem must append `.bat`, not replace after the dot.
        fs::write(root.join("claude-2.1.bat"), "@echo off\r\n").unwrap();
        assert_eq!(
            find_in(root, Path::new("claude-2.1")),
            Some(root.join("claude-2.1.bat"))
        );

        // Trailing dot or space must never sneak past extension / batch checks.
        assert_eq!(find_in(root, Path::new("claude.bat.")), None);
        assert_eq!(find_in(root, Path::new("claude.cmd ")), None);
    }

    #[test]
    fn encoded_arg_length_accounts_for_quotes_spaces_and_backslashes() {
        assert_eq!(encoded_arg_utf16_len(OsStr::new("")), 2);
        assert_eq!(encoded_arg_utf16_len(OsStr::new("plain")), 5);
        assert_eq!(encoded_arg_utf16_len(OsStr::new("a b")), 5); // "a b"
        assert_eq!(encoded_arg_utf16_len(OsStr::new(r#"a"b"#)), 6); // "a\"b"
        assert_eq!(encoded_arg_utf16_len(OsStr::new(r"a b\")), 7); // "a b\\"
        assert_eq!(encoded_arg_utf16_len(OsStr::new(r#"\"#)), 1); // unquoted \
    }

    #[test]
    fn spills_long_prompt_mcp_and_settings_and_errors_on_unspillable_args() {
        let exe = PathBuf::from(r"C:\claude\claude.exe");
        let long_prompt = "p".repeat(33_000);
        let long_append = "a".repeat(33_000);
        let long_settings = format!(r#"{{"env":{{"BIG":"{}"}}}}"#, "s".repeat(33_000));
        let long_mcp = format!(
            r#"{{"mcpServers":{{"d":{{"n":"{}"}}}}}}"#,
            "m".repeat(33_000)
        );

        let (args, temps) = spill_long_args(
            &exe,
            &[],
            vec![
                "--print".into(),
                format!("--system-prompt={long_prompt}"),
                format!("--append-system-prompt={long_append}"),
                "--mcp-config".into(),
                long_mcp.clone(),
                format!("--settings={long_settings}"),
            ],
            MAX_NATIVE_CMDLINE_UTF16,
            false,
        )
        .unwrap();

        assert!(command_line_utf16_len(&exe, &[], &args) <= MAX_NATIVE_CMDLINE_UTF16);
        assert_eq!(temps.len(), 4);

        // Check that spilled files hold exact original contents.
        let sp = args
            .iter()
            .find_map(|a| a.to_str()?.strip_prefix("--system-prompt-file="))
            .expect("system prompt spilled");
        assert_eq!(fs::read_to_string(sp).unwrap(), long_prompt);

        let ap = args
            .iter()
            .find_map(|a| a.to_str()?.strip_prefix("--append-system-prompt-file="))
            .expect("append system prompt spilled");
        assert_eq!(fs::read_to_string(ap).unwrap(), long_append);

        let settings = args
            .iter()
            .find_map(|a| a.to_str()?.strip_prefix("--settings="))
            .expect("settings present");
        assert_eq!(fs::read_to_string(settings).unwrap(), long_settings);

        let mcp_pos = args.iter().position(|a| a == "--mcp-config").unwrap();
        let mcp_path = args[mcp_pos + 1].to_str().unwrap();
        assert_eq!(fs::read_to_string(mcp_path).unwrap(), long_mcp);

        let paths: Vec<PathBuf> = temps.iter().map(|t| t.to_path_buf()).collect();
        drop(temps);
        for p in paths {
            assert!(!p.exists(), "temp file leaked: {}", p.display());
        }

        // Only spill the largest argument(s) needed to fit; keep short ones inline.
        let (partial_args, partial_temps) = spill_long_args(
            &exe,
            &[],
            vec![
                "--print".into(),
                "--system-prompt=short".into(),
                format!("--append-system-prompt={long_append}"),
            ],
            MAX_NATIVE_CMDLINE_UTF16,
            false,
        )
        .unwrap();
        assert_eq!(partial_temps.len(), 1);
        assert!(partial_args.iter().any(|a| a == "--system-prompt=short"));
        assert!(partial_args.iter().any(|a| {
            a.to_str()
                .is_some_and(|s| s.starts_with("--append-system-prompt-file="))
        }));

        // Unspillable huge `--json-schema` must fail cleanly and not leak temp files.
        let huge_schema = format!(
            r#"--json-schema={{"type":"object","d":"{}"}}"#,
            "x".repeat(40_000)
        );
        let err = spill_long_args(
            &exe,
            &[],
            vec!["--print".into(), huge_schema],
            MAX_NATIVE_CMDLINE_UTF16,
            false,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            Error::InvalidOption("command line exceeds Windows length limit")
        ));

        // Inline file path passed to `--settings` must not be rewritten to a temp file.
        let path_setting = format!("--settings={}", "c:\\a\\".repeat(8_000));
        let err = spill_long_args(
            &exe,
            &[],
            vec!["--print".into(), path_setting],
            MAX_NATIVE_CMDLINE_UTF16,
            false,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            Error::InvalidOption("command line exceeds Windows length limit")
        ));
    }

    #[test]
    fn adjacent_node_exe_is_used_only_for_parsed_npm_node_shim() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let cli_js = root.join(r"node_modules\@anthropic-ai\claude-code\cli.js");
        fs::create_dir_all(cli_js.parent().unwrap()).unwrap();
        fs::write(&cli_js, "console.log('ok');").unwrap();

        let shim = root.join("claude.cmd");
        fs::write(&shim, NPM_V10_SHIM).unwrap();

        let adjacent_node = root.join("node.exe");
        fs::write(&adjacent_node, b"fake-node").unwrap();

        let opts = ClaudeOptions::builder().env_remove("PATH").build();
        let prepared = prepare_launch(&shim, vec!["--print".into()], &opts).unwrap();
        assert_eq!(
            prepared.program,
            std::path::absolute(&adjacent_node).unwrap()
        );
        assert_eq!(prepared.args[0], std::path::absolute(&cli_js).unwrap());
    }

    #[test]
    fn batch_rejects_unsafe_args_before_spilling() {
        let dir = tempfile::tempdir().unwrap();
        let bat = dir.path().join("custom.bat");
        fs::write(&bat, "@echo off\r\n\"mock.exe\" %*\r\n").unwrap();

        let opts = ClaudeOptions::default();
        let err = prepare_launch(
            &bat,
            vec![format!("--system-prompt={}&calc", "a".repeat(10_000))],
            &opts,
        )
        .err()
        .expect("unsafe batch arg must be rejected");
        assert!(matches!(err, Error::InvalidOption(_)));
    }
}
