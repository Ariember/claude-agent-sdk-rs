//! Multiplex SDK requests, reverse callbacks and application frames on one pipe.

use std::{
    collections::{BTreeMap, HashMap},
    panic::AssertUnwindSafe,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use futures_util::FutureExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::{AbortHandle, JoinSet},
    time::{Instant, timeout_at},
};

use crate::{
    ClaudeOptions, ControlError, Error, HookRequest, McpPermissionMode, Message, PermissionMode,
    Result, ToolPermissionRequest, UserMessage,
    error::deadline,
    options::Handlers,
    sessions::SessionMirror,
    tasks::{Output, TaskTracker},
    transport::{FrameReader, Transport, Writer},
};

#[derive(Serialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
pub(crate) enum Request<'a> {
    Initialize {
        hooks: Value,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        agents: &'a BTreeMap<String, crate::AgentDefinition>,
    },
    Interrupt,
    SetPermissionMode {
        mode: PermissionMode,
    },
    SetModel {
        model: Option<&'a str>,
    },
    McpStatus,
    GetSettings,
    ApplyFlagSettings {
        settings: &'a Value,
    },
    BackgroundTasks {
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_use_id: Option<&'a str>,
    },
    SetMcpPermissionModeOverride {
        #[serde(rename = "serverName")]
        server_name: &'a str,
        mode: Option<McpPermissionMode>,
    },
    McpSetServers {
        servers: BTreeMap<String, Value>,
    },
    McpReconnect {
        #[serde(rename = "serverName")]
        server_name: &'a str,
    },
    McpToggle {
        #[serde(rename = "serverName")]
        server_name: &'a str,
        enabled: bool,
    },
    StopTask {
        task_id: &'a str,
    },
    RewindFiles {
        user_message_id: &'a str,
        dry_run: bool,
    },
    GetContextUsage,
    SetMaxThinkingTokens {
        max_thinking_tokens: Option<u32>,
    },
}

impl Request<'_> {
    fn operation(&self) -> &'static str {
        match self {
            Self::Initialize { .. } => "initialize",
            Self::Interrupt => "interrupt",
            Self::SetPermissionMode { .. } => "set_permission_mode",
            Self::SetModel { .. } => "set_model",
            Self::McpStatus => "mcp_status",
            Self::GetSettings => "get_settings",
            Self::ApplyFlagSettings { .. } => "apply_flag_settings",
            Self::BackgroundTasks { .. } => "background_tasks",
            Self::SetMcpPermissionModeOverride { .. } => "set_mcp_permission_mode_override",
            Self::McpSetServers { .. } => "mcp_set_servers",
            Self::McpReconnect { .. } => "mcp_reconnect",
            Self::McpToggle { .. } => "mcp_toggle",
            Self::StopTask { .. } => "stop_task",
            Self::RewindFiles { .. } => "rewind_files",
            Self::GetContextUsage => "get_context_usage",
            Self::SetMaxThinkingTokens { .. } => "set_max_thinking_tokens",
        }
    }
}

#[derive(Deserialize)]
struct Reply {
    request_id: String,
    #[serde(flatten)]
    body: ReplyBody,
}

#[derive(Deserialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
enum ReplyBody {
    Success {
        #[serde(default)]
        response: Value,
    },
    Error {
        error: String,
    },
}

type Replies = Mutex<HashMap<String, oneshot::Sender<ReplyBody>>>;

/// Registration lives exactly as long as the request future. Its Drop runs on
/// timeout and external cancellation too. A late response cannot wake a new call.
struct Registration<'a> {
    table: &'a Replies,
    id: String,
}

impl<'a> Registration<'a> {
    fn new(table: &'a Replies, id: String) -> (Self, oneshot::Receiver<ReplyBody>) {
        let (tx, rx) = oneshot::channel();
        table
            .lock()
            .expect("reply table poisoned")
            .insert(id.clone(), tx);
        (Self { table, id }, rx)
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.table
            .lock()
            .expect("reply table poisoned")
            .remove(&self.id);
    }
}

fn dispatch_reply(table: &Replies, frame: Value) -> Result<()> {
    let reply: Reply =
        serde_json::from_value(frame).map_err(|_| Error::Protocol("malformed control_response"))?;
    let sender = table
        .lock()
        .expect("reply table poisoned")
        .remove(&reply.request_id);
    if let Some(tx) = sender {
        // The caller may have cancelled after the lookup.
        let _ = tx.send(reply.body);
    }
    Ok(())
}

fn hook_id(index: usize) -> String {
    format!("hook_{index}")
}

fn hook_config(handlers: &Handlers) -> Value {
    if handlers.hooks.is_empty() {
        return Value::Null;
    }
    let mut events = BTreeMap::<&str, Vec<Value>>::new();
    for (i, hook) in handlers.hooks.iter().enumerate() {
        let mut matcher = json!({
            "matcher": hook.matcher,
            "hookCallbackIds": [hook_id(i)],
        });
        if let Some(timeout) = hook.timeout.or(handlers.timeout) {
            matcher["timeout"] = json!(timeout.as_secs_f64());
        }
        events.entry(hook.event.as_str()).or_default().push(matcher);
    }
    json!(events)
}

type CallbackResult = std::result::Result<Value, &'static str>;

async fn run_callback<T>(
    timeout: Option<Duration>,
    callback: impl Future<Output = T>,
) -> std::result::Result<T, &'static str> {
    match timeout {
        Some(limit) => tokio::time::timeout(limit, callback)
            .await
            .map_err(|_| "SDK callback timed out"),
        None => Ok(callback.await),
    }
}

async fn answer(handlers: &Handlers, mut request: Value) -> CallbackResult {
    match request.get("subtype").and_then(Value::as_str) {
        Some("can_use_tool") => {
            let callback = handlers
                .permission
                .as_ref()
                .ok_or("no permission handler registered")?;
            let permission: ToolPermissionRequest =
                serde_json::from_value(request).map_err(|_| "invalid can_use_tool request")?;
            let original = permission.input.clone();
            run_callback(handlers.timeout, callback(permission))
                .await?
                .into_wire(original)
        }
        Some("hook_callback") => {
            let req: HookRequest =
                serde_json::from_value(request).map_err(|_| "invalid hook_callback request")?;
            let index = req
                .callback_id
                .strip_prefix("hook_")
                .and_then(|s| s.parse::<usize>().ok())
                .filter(|&i| hook_id(i) == req.callback_id)
                .ok_or("invalid hook callback ID")?;
            let hook = handlers
                .hooks
                .get(index)
                .ok_or("unknown hook callback ID")?;
            if req
                .hook_event_name()
                .is_some_and(|name| name != hook.event.as_str())
            {
                return Err("hook event does not match callback");
            }
            let output =
                run_callback(hook.timeout.or(handlers.timeout), (hook.callback)(req)).await??;
            if let Some(specific) = &output.hook_specific_output {
                if specific.hook_event_name != hook.event.as_str() {
                    return Err("hook output does not match the registered event");
                }
                if specific
                    .updated_input
                    .as_ref()
                    .is_some_and(|input| !input.is_object())
                {
                    return Err("hook updatedInput must be a JSON object");
                }
            }
            serde_json::to_value(output).map_err(|_| "invalid hook output")
        }
        Some("mcp_message") => {
            let name = request["server_name"]
                .as_str()
                .ok_or("missing MCP server name")?;
            let callback = handlers.servers.get(name).ok_or("unknown MCP server")?;
            let message = request["message"].take();
            if !message.is_object() {
                return Err("invalid MCP message");
            }
            let notification = message.get("id").is_none();
            let reply = run_callback(handlers.timeout, callback(message)).await?;
            let response = match reply.map_err(|_| "MCP handler failed")? {
                Some(reply) if reply.is_object() => reply,
                None if notification => json!({"jsonrpc":"2.0", "result":{}}),
                _ => return Err("invalid MCP response"),
            };
            Ok(json!({"mcp_response":response}))
        }
        _ => Err("unsupported control request"),
    }
}

fn response(id: &str, result: CallbackResult) -> Value {
    let body = match result {
        Ok(payload) => json!({"subtype":"success", "request_id":id, "response":payload}),
        Err(error) => json!({"subtype":"error", "request_id":id, "error":error}),
    };
    json!({"type":"control_response", "response":body})
}

fn request_id(frame: &Value) -> Result<&str> {
    frame
        .get("request_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or(Error::Protocol("missing control request_id"))
}

/// A single pending delivery lets control traffic pass a saturated inbox.
/// A second application frame stops pipe reads until the consumer catches up.
/// The absolute deadline survives cancellation of flush() by select!.
struct Delivery {
    sender: mpsc::Sender<Output>,
    timeout: Option<Duration>,
    waiting: Option<(Output, Instant)>,
}

impl Delivery {
    async fn flush(&mut self) -> Result<()> {
        if let Some((_, until)) = self.waiting.as_ref() {
            let permit = timeout_at(*until, self.sender.reserve())
                .await
                .map_err(|_| Error::Timeout {
                    operation: "message backpressure",
                    duration: self.timeout.expect("pending delivery has a timeout"),
                })?
                .map_err(|_| Error::Closed)?;
            let (message, _) = self.waiting.take().expect("delivery pending");
            permit.send(message);
        }
        Ok(())
    }

    async fn push(&mut self, message: Output) -> Result<()> {
        self.flush().await?;
        match self.sender.try_send(message) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(Error::Closed),
            Err(mpsc::error::TrySendError::Full(message)) => {
                let Some(timeout) = self.timeout else {
                    return Err(Error::BufferFull {
                        capacity: self.sender.max_capacity(),
                    });
                };
                self.waiting = Some((message, Instant::now() + timeout));
                Ok(())
            }
        }
    }
}

struct Router {
    tasks: TaskTracker,
    pending: Arc<Replies>,
    handlers: watch::Receiver<Arc<Handlers>>,
    messages: Delivery,
    mirror: Option<SessionMirror>,
    timeout: Duration,
}

impl Router {
    async fn run(mut self, mut frames: FrameReader, writer: Writer) -> Result<()> {
        // Callbacks can wait on other SDK requests, including interrupt. The
        // stdout reader must never await a callback or a blocked stdin write.
        let mut jobs = JoinSet::<(String, Result<()>)>::new();
        let mut active = HashMap::<String, AbortHandle>::new();
        loop {
            let mut frame = tokio::select! {
                write = async { self.mirror.as_mut().expect("active mirror").flush().await },
                    if self.mirror.as_ref().is_some_and(SessionMirror::busy) => {
                    write?;
                    continue;
                }
                delivery = self.messages.flush(), if self.messages.waiting.is_some() => {
                    delivery?;
                    continue;
                }
                frame = frames.next() => match frame? {
                    Some(frame) => frame,
                    None => {
                        if let Some(mirror) = &mut self.mirror {
                            mirror.flush().await?;
                        }
                        return self.messages.flush().await;
                    }
                },
                Some(done) = jobs.join_next(), if !jobs.is_empty() => {
                    match done {
                        Ok((id, result)) => {
                            active.remove(&id);
                            result?;
                        }
                        Err(err) if err.is_cancelled() => {}
                        Err(_) => return Err(Error::TaskFailed),
                    }
                    continue;
                }
            };
            match frame.get("type").and_then(Value::as_str) {
                Some("control_response") => {
                    dispatch_reply(&self.pending, frame["response"].take())?
                }
                Some("control_cancel_request") => {
                    if let Some(job) = active.remove(request_id(&frame)?) {
                        job.abort();
                    }
                }
                Some("control_request") => {
                    let id = request_id(&frame)?.to_owned();
                    if active.contains_key(&id) {
                        return Err(Error::Protocol("duplicate control request_id"));
                    }
                    let request = frame["request"].take();
                    // Snapshot at dispatch so a server update never changes an
                    // in-flight call or holds the registry lock over an await.
                    let handlers = self.handlers.borrow().clone();
                    let writer = writer.clone();
                    let timeout = self.timeout;
                    let key = id.clone();
                    let task = jobs.spawn(async move {
                        let decision = AssertUnwindSafe(answer(&handlers, request))
                            .catch_unwind()
                            .await
                            .unwrap_or(Err("SDK callback panicked"));
                        let reply = response(&id, decision);
                        let sent =
                            deadline("callback response", timeout, writer.send(&reply)).await;
                        (id, sent)
                    });
                    active.insert(key, task);
                }
                Some("transcript_mirror") if self.mirror.is_some() => {
                    self.mirror
                        .as_mut()
                        .expect("active mirror")
                        .enqueue(frame)
                        .await?;
                }
                Some(_) => {
                    let message = Message::try_from(frame)
                        .map_err(|_| Error::Protocol("malformed message payload"))?;
                    let output = self.tasks.track(message)?;
                    if (output.complete || output.message.is_result())
                        && let Some(mirror) = &mut self.mirror
                    {
                        mirror.flush().await?;
                    }
                    if !output.hidden || output.complete {
                        self.messages.push(output).await?;
                    }
                }
                None => return Err(Error::Protocol("expected a frame with a string type")),
            }
        }
    }
}

pub(crate) struct Control {
    pub tasks: watch::Receiver<Vec<crate::BackgroundTask>>,
    verbatim_prompts: bool,
    _mcp_file: Option<tempfile::NamedTempFile>,
    pub transport: Transport,
    pub handlers: watch::Sender<Arc<Handlers>>,
    pub mcp_update: tokio::sync::Mutex<()>,
    pending: Arc<Replies>,
    counter: AtomicU64,
    pub timeout: Duration,
}

impl Control {
    pub async fn connect(
        mut options: ClaudeOptions,
    ) -> Result<(Self, mpsc::Receiver<Output>, Value)> {
        options.validate()?;
        let mcp_file = options.prepare_mcp()?;
        let mirror = SessionMirror::prepare(&mut options).await?;
        let (messages, rx) = mpsc::channel(options.message_capacity);
        let pending = Arc::new(Replies::default());
        let timeout = options.request_timeout;
        let init = Request::Initialize {
            hooks: hook_config(&options.handlers),
            agents: &options.extensions.agents,
        };
        let (handlers, routes) = watch::channel(Arc::new(options.handlers.clone()));
        let (tracker, tasks) = TaskTracker::new(options.wait);
        let router = Router {
            tasks: tracker,
            mirror,
            pending: pending.clone(),
            handlers: routes,
            messages: Delivery {
                sender: messages,
                timeout: options.backpressure_timeout,
                waiting: None,
            },
            timeout,
        };
        let transport = Transport::spawn(&options, |frames, writer| router.run(frames, writer))?;
        let control = Self {
            tasks,
            verbatim_prompts: options.verbatim_prompts,
            _mcp_file: mcp_file,
            transport,
            handlers,
            mcp_update: tokio::sync::Mutex::new(()),
            pending,
            counter: AtomicU64::new(1),
            timeout,
        };
        let info = control
            .request_with_timeout(init, options.initialize_timeout.unwrap_or(timeout))
            .await?;
        if !options.handlers.hooks.is_empty() && info["hooks_applied"] == false {
            return Err(Error::Protocol("CLI did not register the requested hooks"));
        }
        Ok((control, rx, info))
    }

    pub async fn request(&self, request: Request<'_>) -> Result<Value> {
        self.request_with_timeout(request, self.timeout).await
    }

    async fn request_with_timeout(&self, request: Request<'_>, timeout: Duration) -> Result<Value> {
        let operation = request.operation();
        let id = format!("req_{}", self.counter.fetch_add(1, Ordering::Relaxed));
        let (registration, reply) = Registration::new(&self.pending, id);
        let frame = json!({
            "type":"control_request",
            "request_id":registration.id,
            "request":request,
        });
        deadline(operation, timeout, async {
            tokio::select! {
                biased;
                result = async {
                    self.transport.send(&frame).await?;
                    match reply.await.map_err(|_| Error::Closed)? {
                        ReplyBody::Success { response } => Ok(response),
                        ReplyBody::Error { error } => Err(Error::ControlRejected {
                            operation, detail: ControlError(error),
                        }),
                    }
                } => result,
                exit = self.transport.finished() => Err(exit.err().unwrap_or(Error::Closed)),
            }
        })
        .await
    }

    pub async fn send_user(&self, mut message: UserMessage) -> Result<()> {
        if message.message.role != "user" || message.parent_tool_use_id.is_some() {
            return Err(Error::InvalidOption("expected a top-level user prompt"));
        }
        if self.verbatim_prompts {
            message
                .extra
                .insert("client_composed".into(), Value::Bool(true));
        }
        message.session_id.get_or_insert_with(|| "default".into());
        let mut frame = serde_json::to_value(message)?;
        frame["type"] = json!("user");
        frame["parent_tool_use_id"] = Value::Null;
        deadline("send_message", self.timeout, self.transport.send(&frame)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HookEvent, HookOutput};

    #[test]
    fn reverse_order_replies_and_cancellation_are_isolated() {
        let table = Replies::default();
        let (_a, mut a) = Registration::new(&table, "a".into());
        let (_b, mut b) = Registration::new(&table, "b".into());
        let (expired, _) = Registration::new(&table, "c".into());
        drop(expired);
        assert_eq!(table.lock().unwrap().len(), 2);
        dispatch_reply(&table, json!({"subtype":"success","request_id":"c"})).unwrap();
        dispatch_reply(
            &table,
            json!({"subtype":"error","request_id":"b","error":"denied"}),
        )
        .unwrap();
        assert!(matches!(b.try_recv(), Ok(ReplyBody::Error {error}) if error == "denied"));
        assert!(matches!(
            a.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        dispatch_reply(
            &table,
            json!({"subtype":"success","request_id":"a","response":{"ok":true}}),
        )
        .unwrap();
        assert!(
            matches!(a.try_recv(), Ok(ReplyBody::Success {response}) if response["ok"] == true)
        );
        assert!(table.lock().unwrap().is_empty());
    }

    #[test]
    fn requests_follow_the_sdk_wire_format() {
        assert_eq!(json!(Request::Interrupt), json!({"subtype":"interrupt"}));
        assert_eq!(
            json!(Request::SetModel { model: None }),
            json!({"subtype":"set_model", "model":null})
        );
        assert_eq!(
            json!(Request::SetPermissionMode {
                mode: PermissionMode::AcceptEdits
            }),
            json!({"subtype":"set_permission_mode", "mode":"acceptEdits"})
        );
        assert_eq!(
            json!(Request::Initialize {
                hooks: hook_config(&Handlers::default()),
                agents: &BTreeMap::new(),
            }),
            json!({"subtype":"initialize","hooks":null})
        );
    }

    #[tokio::test]
    async fn callback_ids_are_stable_and_bound_to_their_events() {
        let h = ClaudeOptions::builder()
            .hook(HookEvent::PreToolUse, Some("Bash"), |_| async {
                HookOutput::deny("blocked")
            })
            .hook(HookEvent::PreToolUse, None, |_| async {
                HookOutput::default()
            })
            .build()
            .handlers;
        let config = hook_config(&h);
        assert_eq!(
            config["PreToolUse"][0],
            json!({"matcher":"Bash","hookCallbackIds":["hook_0"]})
        );
        assert_eq!(
            config["PreToolUse"][1]["hookCallbackIds"],
            json!(["hook_1"])
        );
        let mut request = json!({"subtype":"hook_callback","callback_id":"hook_0","input":{"hook_event_name":"PreToolUse"}});
        let reply = response("cb", answer(&h, request.clone()).await);
        assert_eq!(reply["response"]["request_id"], "cb");
        assert_eq!(
            reply["response"]["response"]["hookSpecificOutput"]["permissionDecision"],
            "deny"
        );
        request["input"]["hook_event_name"] = json!("PostToolUse");
        assert!(answer(&h, request).await.is_err());
    }

    #[tokio::test]
    async fn invalid_hook_output_and_missing_mcp_replies_are_rejected() {
        let h = ClaudeOptions::builder()
            .hook(HookEvent::PreToolUse, None, |_| async {
                HookOutput::allow_with_input(json!("not an object"))
            })
            .mcp_server("demo", |_| async { Ok(None) })
            .build()
            .handlers;
        let request = json!({"subtype":"hook_callback","callback_id":"hook_0","input":{"hook_event_name":"PreToolUse"}});
        assert!(answer(&h, request).await.is_err());

        let mut notification = json!({"subtype":"mcp_message","server_name":"demo",
            "message":{"jsonrpc":"2.0","method":"notifications/initialized"}});
        let ack = answer(&h, notification.clone()).await.unwrap();
        assert_eq!(ack, json!({"mcp_response":{"jsonrpc":"2.0","result":{}}}));
        notification["message"] = json!({"jsonrpc":"2.0","id":7,"method":"ping"});
        assert!(answer(&h, notification).await.is_err());
    }

    #[tokio::test]
    async fn unsupported_callbacks_fail_explicitly_without_echoing_data() {
        let h = Handlers::default();
        for request in [
            json!({"subtype":"unknown", "input":"private"}),
            json!({"subtype":"can_use_tool"}),
        ] {
            let reply = response("req", answer(&h, request).await);
            assert_eq!(reply["response"]["subtype"], "error");
            assert!(!reply.to_string().contains("private"));
        }
    }
}
