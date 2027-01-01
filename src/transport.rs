//! Subprocess ownership, pluggable I/O, NDJSON framing and shutdown.

use std::{
    env, io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    process::{Child, ChildStderr, Command},
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time::{Instant, sleep_until},
};

use crate::{ClaudeOptions, Error, Result, error::deadline, options::StderrCallback};

#[cfg(windows)]
mod windows;

type Input = Box<dyn AsyncRead + Unpin + Send>;
type Output = Box<dyn AsyncWrite + Unpin + Send>;
type Factory = dyn Fn(Vec<String>) -> Result<(Input, Output)> + Send + Sync;
pub(crate) type FrameReader = Frames<Input>;

/// A reusable factory for connections to a Claude stream-json endpoint.
/// The SDK handles the initialize exchange, framing, routing and shutdown.
/// No local child is started. The provider owns any remote process lifecycle.
#[derive(Clone)]
pub struct CustomTransport(Arc<Factory>);

impl CustomTransport {
    /// Supply a nonblocking factory returning a fresh reader and writer for
    /// each connection. The arguments are the CLI flags before OS-specific
    /// processing and may contain private data. Do not log them.
    ///
    /// For a duplex stream use `tokio::io::split`. The peer must finish its
    /// output after the SDK shuts down the writer, within the shutdown timeout.
    pub fn new<R, W>(open: impl Fn(Vec<String>) -> Result<(R, W)> + Send + Sync + 'static) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self(Arc::new(move |args| {
            let (reader, writer) = open(args)?;
            Ok((Box::new(reader), Box::new(writer)))
        }))
    }
}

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

#[cfg(windows)]
fn find_in(dir: &Path, name: &Path) -> Option<PathBuf> {
    windows::find_in(dir, name)
}

#[cfg(not(windows))]
fn find_in(dir: &Path, name: &Path) -> Option<PathBuf> {
    let path = dir.join(name);
    executable(&path).then_some(path)
}

fn discover(options: &ClaudeOptions) -> Result<PathBuf> {
    let name = options
        .cli_path
        .as_deref()
        .unwrap_or_else(|| Path::new("claude"));
    if name.as_os_str().is_empty() {
        return Err(Error::CliNotFound(name.to_owned()));
    }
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
                return Ok(std::path::absolute(found)?);
            }
        }
    }
    Err(Error::CliNotFound(name.to_owned()))
}

pub(crate) struct Frames<R> {
    input: BufReader<R>,
    line: Vec<u8>,
    limit: Option<usize>,
}

impl<R: AsyncRead + Unpin> Frames<R> {
    fn new(input: R, limit: Option<usize>) -> Self {
        Self {
            input: BufReader::new(input),
            line: Vec::new(),
            limit,
        }
    }

    pub async fn next(&mut self) -> Result<Option<Value>> {
        // Keep partial lines on self so select! can cancel next() safely.
        loop {
            let buf = self.input.fill_buf().await?;
            let eof = buf.is_empty();
            let end = buf.iter().position(|&b| b == b'\n');
            let chunk = &buf[..end.unwrap_or(buf.len())];
            // A CR may be the first half of a CRLF split across reads.
            let cr = !eof && chunk.last().or(self.line.last()) == Some(&b'\r');
            if let Some(limit) = self.limit
                && self.line.len() + chunk.len() - usize::from(cr) > limit
            {
                return Err(Error::MessageTooLarge { limit });
            }
            self.line.extend_from_slice(chunk);
            let consumed = chunk.len() + usize::from(end.is_some());
            self.input.consume(consumed);
            if !eof && end.is_none() {
                continue;
            }
            if !self.line.iter().all(u8::is_ascii_whitespace) {
                let frame = serde_json::from_slice(&self.line)?;
                self.line.clear();
                return Ok(Some(frame));
            }
            self.line.clear();
            if eof {
                return Ok(None);
            }
        }
    }
}

// Fail during serialization, before allocating or queueing an oversized frame.
struct LimitedBuffer {
    bytes: Vec<u8>,
    limit: usize,
}

impl io::Write for LimitedBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Write {
    frame: Vec<u8>,
    ack: oneshot::Sender<Result<()>>,
}

#[derive(Clone)]
pub(crate) struct Writer {
    queue: mpsc::Sender<Write>,
    limit: Option<usize>,
}

impl Writer {
    pub async fn send(&self, value: &Value) -> Result<()> {
        let mut frame = if let Some(limit) = self.limit {
            let mut buf = LimitedBuffer {
                bytes: Vec::new(),
                limit,
            };
            serde_json::to_writer(&mut buf, value).map_err(|error| {
                if error.io_error_kind() == Some(io::ErrorKind::WriteZero) {
                    Error::MessageTooLarge { limit }
                } else {
                    error.into()
                }
            })?;
            buf.bytes
        } else {
            serde_json::to_vec(value)?
        };
        frame.push(b'\n');
        let (ack, flushed) = oneshot::channel();
        self.queue
            .send(Write { frame, ack })
            .await
            .map_err(|_| Error::Closed)?;
        flushed.await.map_err(|_| Error::Closed)?
    }
}

async fn write_loop(
    mut stdin: Output,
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

struct Cli {
    child: Child,
    program: PathBuf,
    #[cfg(windows)]
    _temp_files: Vec<tempfile::TempPath>,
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
    fn start_cli(options: &ClaudeOptions) -> Result<Cli> {
        let path = discover(options)?;
        let args = options.args();
        #[cfg(windows)]
        let windows::PreparedLaunch {
            program,
            args,
            temp_files,
        } = windows::prepare_launch(&path, args, options)?;
        #[cfg(not(windows))]
        let program = path;

        let mut command = Command::new(&program);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = &options.cwd {
            command.current_dir(dir);
        }
        Self::configure_cli_env(&mut command, options);

        let child = command.spawn().map_err(|source| Error::Spawn {
            path: program.clone(),
            source: source.into(),
        })?;
        Ok(Cli {
            child,
            program,
            #[cfg(windows)]
            _temp_files: temp_files,
        })
    }

    fn configure_cli_env(command: &mut Command, options: &ClaudeOptions) {
        if !options.inherit_env {
            command.env_clear();
        }
        // Use the generic SDK entrypoint recognized by local session readers.
        // An explicit child override (including removal) wins over this default.
        command.env("CLAUDE_CODE_ENTRYPOINT", "sdk-cli");
        for (key, value) in &options.env {
            match value {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
        // This SDK launches an external CLI. Never forward a derived app label
        // from an outer session to a CLI whose isolation guarantees are unknown.
        command
            .env("CLAUDE_AGENT_SDK_VERSION", env!("CARGO_PKG_VERSION"))
            .env_remove("CLAUDE_AGENT_SDK_DERIVED_CLIENT_APP");
    }

    pub fn spawn<F, Fut>(options: &ClaudeOptions, read: F) -> Result<Self>
    where
        F: FnOnce(FrameReader, Writer) -> Fut,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        let mut workers = JoinSet::new();
        let (stdout, stdin, pid, cli): (Input, Output, _, _) =
            if let Some(custom) = &options.custom_transport {
                let (input, output) = (custom.0)(options.args())?;
                (input, output, 0, None)
            } else {
                let mut cli = Self::start_cli(options)?;
                let child = &mut cli.child;
                let pid = child.id().ok_or(Error::Closed)?;
                let stdin = child.stdin.take().ok_or(Error::Closed)?;
                let stdout = child.stdout.take().ok_or(Error::Closed)?;
                let stderr = child.stderr.take().ok_or(Error::Closed)?;
                workers.spawn(read_stderr(stderr, options.stderr.clone()));
                (Box::new(stdout), Box::new(stdin), pid, Some(cli))
            };
        let (tx, queue) = mpsc::channel(32);
        let limit = options.max_message_bytes;
        let writer = Writer { queue: tx, limit };
        let (shutdown, stop) = watch::channel(false);
        let (finished, status) = watch::channel(None);
        let (finish, eof) = oneshot::channel();
        workers.spawn(write_loop(stdin, queue, eof));
        let reader = read(Frames::new(stdout, limit), writer.clone());
        workers.spawn(async move { reader.await.map(|()| Pipe::Stdout) });
        let grace = options.shutdown_timeout;
        let restore_dir = options.restore_dir.clone();
        tokio::spawn(async move {
            let outcome = match cli {
                Some(cli) => supervise(cli, workers, stop, finish, grace).await,
                None => supervise_custom(workers, stop, finish, grace).await,
            };
            drop(restore_dir);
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

    pub fn is_finished(&self) -> bool {
        self.status.borrow().is_some()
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

    /// Subscribe without retaining a writer or preventing shutdown on drop.
    pub fn finished(&self) -> impl Future<Output = Result<()>> + Send + 'static {
        let mut status = self.status.clone();
        async move {
            let outcome = status
                .wait_for(Option::is_some)
                .await
                .map_err(|_| Error::TaskFailed)?;
            outcome.clone().ok_or(Error::TaskFailed)?
        }
    }
}

async fn drain(mut workers: JoinSet<Result<Pipe>>) -> Result<()> {
    while let Some(joined) = workers.join_next().await {
        joined.map_err(|_| Error::TaskFailed)??;
    }
    Ok(())
}

async fn supervise_custom(
    mut workers: JoinSet<Result<Pipe>>,
    mut stop: watch::Receiver<bool>,
    finish: oneshot::Sender<()>,
    grace: Duration,
) -> Result<()> {
    tokio::select! {
        signal = stop.changed() => {
            if signal.is_err() && !*stop.borrow() {
                // Last handle dropped without close(). Abort both halves.
                return Ok(());
            }
        }
        Some(joined) = workers.join_next() => {
            joined.map_err(|_| Error::TaskFailed)??;
        }
    }
    let _ = finish.send(());
    deadline("shutdown", grace, drain(workers)).await
}

async fn terminate(child: &mut Child, _path: &Path) -> Result<()> {
    #[cfg(windows)]
    if windows::is_batch(_path)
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
    cli: Cli,
    mut workers: JoinSet<Result<Pipe>>,
    mut stop: watch::Receiver<bool>,
    finish: oneshot::Sender<()>,
    grace: Duration,
) -> Result<()> {
    let mut child = cli.child;
    let path = cli.program.as_path();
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
    let drained = deadline("drain CLI pipes", grace, drain(workers)).await;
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

    #[test]
    fn cli_identity_overrides_ambient_values_and_respects_entrypoint_overrides() {
        const ENTRY: &str = "CLAUDE_CODE_ENTRYPOINT";
        const VERSION: &str = "CLAUDE_AGENT_SDK_VERSION";
        const DERIVED: &str = "CLAUDE_AGENT_SDK_DERIVED_CLIENT_APP";
        let base = ClaudeOptions::builder().env_clear();
        for (options, entry) in [
            (ClaudeOptions::default(), Some("sdk-cli")),
            (
                base.clone()
                    .env(VERSION, "other")
                    .env(DERIVED, "outer")
                    .build(),
                Some("sdk-cli"),
            ),
            (
                base.clone()
                    .env(ENTRY, "custom")
                    .env_remove(VERSION)
                    .build(),
                Some("custom"),
            ),
            (base.env_remove(ENTRY).build(), None),
        ] {
            let mut command = Command::new("claude");
            command.env(ENTRY, "outer").env(DERIVED, "outer");
            Transport::configure_cli_env(&mut command, &options);
            let value = |key: &str| {
                command
                    .as_std()
                    .get_envs()
                    .find(|(name, _)| *name == key)
                    .and_then(|(_, value)| value?.to_str())
            };
            assert_eq!(value(ENTRY), entry);
            assert_eq!(value(VERSION), Some(env!("CARGO_PKG_VERSION")));
            assert_eq!(value(DERIVED), None);
        }
    }

    #[tokio::test]
    async fn frames_handle_crlf_blank_lines_and_unterminated_tail() {
        let mut frames = Frames::new(&b" \r\n{\"n\":1}\r\n{\"n\":2}"[..], None);
        assert_eq!(frames.next().await.unwrap(), Some(json!({"n":1})));
        assert_eq!(frames.next().await.unwrap(), Some(json!({"n":2})));
        assert_eq!(frames.next().await.unwrap(), None);
    }

    #[tokio::test]
    async fn byte_limit_survives_cancelled_reads_and_split_crlf() {
        use futures_util::FutureExt;

        let (mut peer, input) = tokio::io::duplex(32);
        let mut frames = Frames::new(input, Some(4));
        peer.write_all("\"é\"\r".as_bytes()).await.unwrap();
        assert!(frames.next().now_or_never().is_none());
        peer.write_all(b"\n123").await.unwrap();
        assert_eq!(frames.next().await.unwrap(), Some(json!("é")));
        assert!(frames.next().now_or_never().is_none());
        // Reject an oversize line immediately, even without a newline or EOF.
        peer.write_all(b"45").await.unwrap();
        assert!(matches!(
            frames.next().now_or_never(),
            Some(Err(Error::MessageTooLarge { limit: 4 }))
        ));
    }

    #[tokio::test]
    async fn custom_io_routes_initialization_and_rejects_large_writes_atomically() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let transport = CustomTransport::new(move |args| {
            assert!(args.iter().any(|arg| arg == "--model=demo"));
            let (sdk, peer) = tokio::io::duplex(1024);
            tx.send(peer).unwrap();
            Ok(tokio::io::split(sdk))
        });
        let options = ClaudeOptions::builder()
            .custom_transport(transport)
            .max_message_bytes(512)
            .model("demo")
            .build();
        let remote = async {
            let (reader, mut writer) = tokio::io::split(rx.recv().await.unwrap());
            let mut frames = Frames::new(reader, None);
            let init = frames.next().await.unwrap().unwrap();
            assert_eq!(init["request"]["subtype"], "initialize");
            let response = json!({
                "type": "control_response",
                "response": {"subtype":"success", "request_id":init["request_id"], "response":{}}
            });
            writer
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
            let prompt = frames.next().await.unwrap().unwrap();
            assert_eq!(prompt["message"]["content"], "ok");
            writer
                .write_all(b"{\"type\":\"system\",\"subtype\":\"ready\"}\n")
                .await
                .unwrap();
            assert_eq!(frames.next().await.unwrap(), None);
        };
        let local = async {
            let client = crate::ClaudeClient::connect(options).await.unwrap();
            assert_eq!(client.process_id(), 0);
            assert!(matches!(
                client.send_message("é".repeat(256)).await,
                Err(Error::MessageTooLarge { limit: 512 })
            ));
            client.send_message("ok").await.unwrap();
            assert!(matches!(
                client.next_message().await,
                Some(Ok(crate::Message::System(m))) if m.subtype == "ready"
            ));
            client.close().await.unwrap();
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(remote, local)
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn custom_peer_that_does_not_close_times_out() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let transport = CustomTransport::new(move |_| {
            let (sdk, peer) = tokio::io::duplex(32);
            tx.send(peer).unwrap();
            Ok(tokio::io::split(sdk))
        });
        let options = ClaudeOptions::builder()
            .custom_transport(transport)
            .shutdown_timeout(Duration::from_millis(10))
            .build();
        let connection = Transport::spawn(&options, |mut frames, _| async move {
            frames.next().await.map(|_| ())
        })
        .unwrap();
        let _peer = rx.recv().await.unwrap();
        connection.begin_close();
        assert!(matches!(
            connection.finished().await,
            Err(Error::Timeout {
                operation: "shutdown",
                ..
            })
        ));
    }

    #[tokio::test]
    async fn malformed_json_is_not_echoed() {
        let mut frames = Frames::new(&b"{\"private\":\"secret\",}\n"[..], None);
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
