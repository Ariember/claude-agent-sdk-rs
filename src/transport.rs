//! Subprocess ownership, NDJSON framing and shutdown. Only the writer owns stdin.

use std::{
    env, io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader, Split},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command},
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time::{Instant, sleep_until},
};

use crate::{ClaudeOptions, Error, Result, error::deadline, options::StderrCallback};

fn executable(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    metadata.is_file()
}

fn find_in(dir: &Path, name: &Path) -> Option<PathBuf> {
    let path = dir.join(name);
    #[cfg(windows)]
    if path.extension().is_none() {
        return ["exe", "cmd"]
            .into_iter()
            .map(|ext| path.with_extension(ext))
            .find(|p| executable(p));
    }
    executable(&path).then_some(path)
}

fn discover(options: &ClaudeOptions) -> Result<PathBuf> {
    let name = options
        .cli_path
        .as_deref()
        .unwrap_or_else(|| Path::new("claude"));
    if options.cli_path.is_some()
        && (name.is_absolute() || name.components().count() > 1 || name.is_file())
    {
        // Resolve before changing the child's working directory.
        let path = std::path::absolute(name)?;
        return find_in(Path::new(""), &path).ok_or_else(|| Error::CliNotFound(name.to_owned()));
    }
    let custom_path = options.env_override("PATH");
    let path = match custom_path {
        Some(value) => value.clone(),
        None => env::var_os("PATH"),
    };
    if let Some(path) = path {
        for dir in env::split_paths(&path) {
            if !dir.as_os_str().is_empty()
                && let Some(found) = find_in(&dir, name)
            {
                return Ok(std::path::absolute(found)?);
            }
        }
    }
    // Native installer and npm locations for GUI apps with a reduced PATH.
    // A caller-provided PATH is authoritative.
    if options.cli_path.is_none() && custom_path.is_none() {
        let mut dirs = Vec::new();
        if let Some(home) = env::home_dir() {
            dirs.push(home.join(".local/bin"));
            dirs.push(home.join(".claude/local"));
        }
        #[cfg(windows)]
        if let Some(app_data) = env::var_os("APPDATA") {
            dirs.push(PathBuf::from(app_data).join("npm"));
        }
        for dir in dirs {
            if let Some(found) = find_in(&dir, name) {
                return Ok(found);
            }
        }
    }
    Err(Error::CliNotFound(name.to_owned()))
}

pub(crate) struct Frames<R>(Split<BufReader<R>>);

impl<R: AsyncRead + Unpin> Frames<R> {
    fn new(input: R) -> Self {
        // Split grows its buffer and preserves partial reads across select! cancellation.
        Self(BufReader::new(input).split(b'\n'))
    }

    pub async fn next(&mut self) -> Result<Option<Value>> {
        while let Some(line) = self.0.next_segment().await? {
            if !line.iter().all(u8::is_ascii_whitespace) {
                return Ok(Some(serde_json::from_slice(&line)?));
            }
        }
        Ok(None)
    }
}

struct Write {
    frame: Vec<u8>,
    ack: oneshot::Sender<Result<()>>,
}

#[derive(Clone)]
pub(crate) struct Writer(mpsc::Sender<Write>);

impl Writer {
    pub async fn send(&self, value: &Value) -> Result<()> {
        let mut frame = serde_json::to_vec(value)?;
        frame.push(b'\n');
        let (ack, flushed) = oneshot::channel();
        self.0
            .send(Write { frame, ack })
            .await
            .map_err(|_| Error::Closed)?;
        flushed.await.map_err(|_| Error::Closed)?
    }
}

async fn write_loop(
    mut stdin: ChildStdin,
    mut queue: mpsc::Receiver<Write>,
    mut finish: oneshot::Receiver<()>,
) -> Result<Pipe> {
    loop {
        let next = tokio::select! {
            biased;
            _ = &mut finish => break,
            item = queue.recv() => item,
        };
        let Some(Write { frame, ack }) = next else {
            break;
        };
        if ack.is_closed() {
            continue;
        }
        // Once started, finish a whole frame even if its caller gets cancelled.
        let result: Result<()> = async {
            stdin.write_all(&frame).await?;
            stdin.flush().await?;
            Ok(())
        }
        .await;
        let _ = ack.send(result.clone());
        result?;
    }
    stdin.shutdown().await?;
    Ok(Pipe::Stdin)
}

async fn read_stderr(mut stderr: ChildStderr, callback: Option<StderrCallback>) -> Result<Pipe> {
    if let Some(callback) = callback {
        let mut lines = BufReader::new(stderr).split(b'\n');
        while let Some(bytes) = lines.next_segment().await? {
            let bytes = bytes.strip_suffix(b"\r").unwrap_or(&bytes);
            callback(&String::from_utf8_lossy(bytes));
        }
    } else {
        tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await?;
    }
    Ok(Pipe::Stderr)
}

enum Pipe {
    Stdin,
    Stdout,
    Stderr,
}

/// The last owner dropping the shutdown sender wakes the supervisor even when
/// a pipe is blocked. Worker tasks never hold a strong reference to this handle.
pub(crate) struct Transport {
    writer: Writer,
    pub pid: u32,
    shutdown: watch::Sender<bool>,
    status: watch::Receiver<Option<Result<()>>>,
}

impl Transport {
    pub fn spawn<F, Fut>(options: &ClaudeOptions, read: F) -> Result<Self>
    where
        F: FnOnce(Frames<ChildStdout>, Writer) -> Fut,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        let path = discover(options)?;
        let args = options.args();
        let mut command = Command::new(&path);
        #[cfg(windows)]
        {
            // Rust invokes .cmd files through cmd.exe. Reject arguments that are
            // ambiguous after a batch shim forwards them using %*.
            if is_batch(&path)
                && args
                    .iter()
                    .any(|s| s.contains(['\r', '\n', '"', '%', '!', '&', '|', '<', '>', '^']))
            {
                return Err(Error::InvalidOption(
                    "unsafe batch-file argument, specify the native claude.exe",
                ));
            }
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = &options.cwd {
            command.current_dir(dir);
        }
        if !options.inherit_env {
            command.env_clear();
        }
        for (key, value) in &options.env {
            match value {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }

        let mut child = command.spawn().map_err(|source| Error::Spawn {
            path: path.clone(),
            source: source.into(),
        })?;
        let pid = child.id().ok_or(Error::Closed)?;
        let stdin = child.stdin.take().ok_or(Error::Closed)?;
        let stdout = child.stdout.take().ok_or(Error::Closed)?;
        let stderr = child.stderr.take().ok_or(Error::Closed)?;
        let (tx, queue) = mpsc::channel(32);
        let writer = Writer(tx);
        let (shutdown, stop) = watch::channel(false);
        let (finished, status) = watch::channel(None);
        let (finish, eof) = oneshot::channel();
        let mut workers = JoinSet::new();
        workers.spawn(write_loop(stdin, queue, eof));
        workers.spawn(read_stderr(stderr, options.stderr.clone()));
        let reader = read(Frames::new(stdout), writer.clone());
        workers.spawn(async move { reader.await.map(|()| Pipe::Stdout) });
        let grace = options.shutdown_timeout;
        tokio::spawn(async move {
            let outcome = supervise(child, workers, stop, finish, grace, &path).await;
            finished.send_replace(Some(outcome));
        });
        Ok(Self {
            writer,
            pid,
            shutdown,
            status,
        })
    }

    pub async fn send(&self, frame: &Value) -> Result<()> {
        if let Some(exit) = self.status.borrow().as_ref() {
            exit.clone()?;
            return Err(Error::Closed);
        }
        if *self.shutdown.borrow() {
            return Err(Error::Closed);
        }
        let error = match self.writer.send(frame).await {
            Err(Error::Closed) => Error::Closed,
            Err(Error::Io(e)) if e.kind() == io::ErrorKind::BrokenPipe => Error::Io(e),
            result => return result,
        };
        // The writer can notice a dead child before wait() returns. Prefer its
        // exit code or the reader's protocol error to a secondary pipe error.
        self.finished().await?;
        Err(error)
    }

    pub fn begin_close(&self) {
        self.shutdown.send_if_modified(|closing| {
            if *closing {
                false
            } else {
                *closing = true;
                true
            }
        });
    }

    pub async fn finished(&self) -> Result<()> {
        let mut status = self.status.clone();
        let outcome = status
            .wait_for(Option::is_some)
            .await
            .map_err(|_| Error::TaskFailed)?;
        outcome.clone().ok_or(Error::TaskFailed)?
    }
}

#[cfg(windows)]
fn is_batch(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
}

async fn terminate(child: &mut Child, _path: &Path) -> Result<()> {
    #[cfg(windows)]
    if is_batch(_path)
        && let (Some(root), Some(pid)) = (env::var_os("SystemRoot"), child.id())
    {
        // Killing cmd.exe alone can leave the process run by a .cmd shim alive.
        let mut kill_tree = Command::new(PathBuf::from(root).join("System32/taskkill.exe"));
        kill_tree
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .creation_flags(0x0800_0000)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Ok(Ok(status)) =
            tokio::time::timeout(Duration::from_secs(2), kill_tree.status()).await
            && status.success()
        {
            child.wait().await?;
            return Ok(());
        }
    }
    child.kill().await?;
    Ok(())
}

// Reap the process exactly once. On normal exit, drain the pipes before publishing
// its status so a final result cannot race the exit notification.
async fn supervise(
    mut child: Child,
    mut workers: JoinSet<Result<Pipe>>,
    mut stop: watch::Receiver<bool>,
    finish: oneshot::Sender<()>,
    grace: Duration,
    path: &Path,
) -> Result<()> {
    let mut finish = Some(finish);
    let mut until = Instant::now();
    let mut broken_pipe = None;
    let status = loop {
        tokio::select! {
            signal = stop.changed(), if finish.is_some() => {
                if signal.is_err() && !*stop.borrow() {
                    terminate(&mut child, path).await?;
                    return Ok(());
                }
            }
            status = child.wait() => break status?,
            Some(joined) = workers.join_next(), if !workers.is_empty() => {
                match joined.unwrap_or(Err(Error::TaskFailed)) {
                    Ok(Pipe::Stdout) => {}
                    Ok(_) => continue,
                    Err(Error::Io(e)) if e.kind() == io::ErrorKind::BrokenPipe => {
                        broken_pipe = Some(Error::Io(e));
                    }
                    Err(error) => {
                        terminate(&mut child, path).await?;
                        return Err(error);
                    }
                }
            }
            _ = sleep_until(until), if finish.is_none() => {
                terminate(&mut child, path).await?;
                return Err(broken_pipe.unwrap_or(Error::Timeout { operation: "shutdown", duration: grace }));
            }
        }
        if let Some(tx) = finish.take() {
            let _ = tx.send(());
            until = Instant::now()
                .checked_add(grace)
                .ok_or(Error::InvalidOption("shutdown timeout is too large"))?;
        }
    };
    drop(finish);
    let drained = deadline("drain CLI pipes", grace, async {
        while let Some(joined) = workers.join_next().await {
            joined.map_err(|_| Error::TaskFailed)??;
        }
        Ok(())
    })
    .await;
    if !status.success() {
        return Err(Error::ProcessExited {
            code: status.code(),
        });
    }
    if let Some(error) = broken_pipe {
        return Err(error);
    }
    drained
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn frames_handle_crlf_blank_lines_and_unterminated_tail() {
        let mut frames = Frames::new(&b" \r\n{\"n\":1}\r\n{\"n\":2}"[..]);
        assert_eq!(frames.next().await.unwrap(), Some(json!({"n":1})));
        assert_eq!(frames.next().await.unwrap(), Some(json!({"n":2})));
        assert_eq!(frames.next().await.unwrap(), None);
    }

    #[tokio::test]
    async fn malformed_json_is_not_echoed() {
        let mut frames = Frames::new(&b"{\"private\":\"secret\",}\n"[..]);
        let error = frames.next().await.unwrap_err();
        assert!(matches!(error, Error::Json { .. }));
        assert!(!format!("{error:?}").contains("secret"));
    }

    #[test]
    fn explicit_missing_cli_does_not_fall_back_to_a_real_installation() {
        let opts = ClaudeOptions::builder()
            .cli_path("./nonexistent/mock-claude")
            .build();
        assert!(matches!(discover(&opts), Err(Error::CliNotFound(_))));
    }
}
