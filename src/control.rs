//! Multiplex SDK requests, reverse callbacks and application frames on one pipe.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::FutureExt;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::{AbortHandle, JoinSet},
    time::{Instant, timeout_at},
};

use crate::{
    ClaudeOptions, ContextUsageDetail, ControlError, ElicitationRequest, Error, HookEvent,
    HookRequest, McpPermissionMode, Message, PermissionMode, ReadFileEncoding, ReloadPluginConfig,
    Result, ToolPermissionRequest, UpdateSettingsSource, UserDialogRequest, UserMessage,
    error::deadline,
    options::{Handlers, PermissionPrompts},
    sessions::{SessionMirror, SessionMirrorError},
    tasks::{Output, TaskTracker},
    transport::{FrameReader, Transport, Writer},
};

#[derive(Serialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
pub(crate) enum Request<'a> {
    Initialize {
        hooks: Value,
        #[serde(rename = "sdkMcpServers", skip_serializing_if = "Vec::is_empty")]
        sdk_mcp_servers: Vec<&'a str>,
        #[serde(
            rename = "sdkMcpServerConfigs",
            skip_serializing_if = "BTreeMap::is_empty"
        )]
        sdk_mcp_server_configs: BTreeMap<&'a str, Value>,
        #[serde(flatten)]
        fields: &'a Map<String, Value>,
    },
    ClaimSession {
        cwd: &'a std::path::Path,
        include_initialize: bool,
        sdk_mcp_servers: Vec<String>,
        #[serde(flatten)]
        options: &'a crate::ClaimOptions,
    },
    Interrupt {
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        cancel_queued: bool,
    },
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
    UpdateSettings {
        source: UpdateSettingsSource,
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
    McpReadResource {
        #[serde(rename = "serverName")]
        server_name: &'a str,
        uri: &'a str,
    },
    StopTask {
        task_id: &'a str,
    },
    RewindFiles {
        user_message_id: &'a str,
        dry_run: bool,
    },
    GetContextUsage {
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<ContextUsageDetail>,
    },
    ReloadPlugins {
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        hold_on_cache_impact: bool,
        #[serde(skip_serializing_if = "<[_]>::is_empty")]
        add_plugins: &'a [ReloadPluginConfig],
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        refuse_if_busy: bool,
    },
    ReloadSkills,
    ReloadOutputStyles,
    ReadFile {
        path: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        encoding: Option<ReadFileEncoding>,
    },
    SeedReadState {
        path: &'a str,
        mtime: u64,
    },
    SetMaxThinkingTokens {
        #[serde(skip_serializing_if = "Option::is_none")]
        max_thinking_tokens: Option<Option<u32>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        thinking_display: Option<Option<crate::ThinkingDisplay>>,
    },
}

impl Request<'_> {
    fn operation(&self) -> &'static str {
        match self {
            Self::Initialize { .. } => "initialize",
            Self::ClaimSession { .. } => "claim_session",
            Self::Interrupt { .. } => "interrupt",
            Self::SetPermissionMode { .. } => "set_permission_mode",
            Self::SetModel { .. } => "set_model",
            Self::McpStatus => "mcp_status",
            Self::GetSettings => "get_settings",
            Self::ApplyFlagSettings { .. } => "apply_flag_settings",
            Self::UpdateSettings { .. } => "update_settings",
            Self::BackgroundTasks { .. } => "background_tasks",
            Self::SetMcpPermissionModeOverride { .. } => "set_mcp_permission_mode_override",
            Self::McpSetServers { .. } => "mcp_set_servers",
            Self::McpReconnect { .. } => "mcp_reconnect",
            Self::McpToggle { .. } => "mcp_toggle",
            Self::McpReadResource { .. } => "mcp_read_resource",
            Self::StopTask { .. } => "stop_task",
            Self::RewindFiles { .. } => "rewind_files",
            Self::GetContextUsage { .. } => "get_context_usage",
            Self::ReloadPlugins { .. } => "reload_plugins",
            Self::ReloadSkills => "reload_skills",
            Self::ReloadOutputStyles => "reload_output_styles",
            Self::ReadFile { .. } => "read_file",
            Self::SeedReadState { .. } => "seed_read_state",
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

// Validate initialization before dispatching any replayed callbacks.
struct InitializeChecks {
    require_hooks: bool,
    block_on_failure: bool,
    settings: bool,
    managed_settings: bool,
    mcp_servers: bool,
}

impl InitializeChecks {
    fn check(&self, info: &Value) -> Result<()> {
        if self.require_hooks && info["hooks_applied"] == false {
            return Err(Error::Protocol("CLI did not register the requested hooks"));
        }
        if self.block_on_failure && info["hook_on_failure_supported"] != true {
            return Err(Error::Protocol(
                "CLI does not support blocking on hook failure",
            ));
        }
        if (self.settings && info["settings_applied"] != true)
            || (self.managed_settings && info["managed_settings_applied"] != true)
        {
            return Err(Error::Protocol("CLI did not confirm initialize settings"));
        }
        if self.mcp_servers && info["mcp_servers_applied"] != true {
            return Err(Error::Protocol(
                "CLI did not confirm initialize MCP servers",
            ));
        }
        Ok(())
    }
}

struct ReplyTarget {
    tx: oneshot::Sender<Result<ReplyBody>>,
    initialize: Option<InitializeChecks>,
}

type Replies = Mutex<HashMap<String, ReplyTarget>>;

/// Registration lives exactly as long as the request future. Its Drop runs on
/// timeout and external cancellation too. A late response cannot wake a new call.
struct Registration<'a> {
    table: &'a Replies,
    id: String,
}

impl<'a> Registration<'a> {
    fn new(
        table: &'a Replies,
        id: String,
        initialize: Option<InitializeChecks>,
    ) -> (Self, oneshot::Receiver<Result<ReplyBody>>) {
        let (tx, rx) = oneshot::channel();
        table
            .lock()
            .expect("reply table poisoned")
            .insert(id.clone(), ReplyTarget { tx, initialize });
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

const PENDING_REQUESTS: [(&str, &str); 3] = [
    ("pending_permission_requests", "can_use_tool"),
    ("pending_user_dialog_requests", "request_user_dialog"),
    ("pending_elicitation_requests", "elicitation"),
];

fn dispatch_reply(table: &Replies, mut frame: Value) -> Result<Vec<Value>> {
    // Pending requests are siblings of the payload, and are authoritative
    // only on a successful reply to a live initialize request.
    let pending = PENDING_REQUESTS
        .map(|(key, kind)| (kind, frame.as_object_mut().and_then(|m| m.remove(key))));
    let reply: Reply =
        serde_json::from_value(frame).map_err(|_| Error::Protocol("malformed control_response"))?;
    let sender = table
        .lock()
        .expect("reply table poisoned")
        .remove(&reply.request_id);
    if let Some(target) = sender {
        let mut replay = Vec::new();
        if let (Some(checks), ReplyBody::Success { response }) = (target.initialize, &reply.body) {
            let checked = checks.check(response).and_then(|()| {
                // Validate all lists before dispatching any callback. Never
                // replay an arbitrary tool call from an initialization reply.
                for (kind, requests) in pending {
                    let Some(requests) = requests else { continue };
                    let Value::Array(requests) = requests else {
                        return Err(Error::Protocol("invalid pending control request list"));
                    };
                    for request in requests {
                        if request["type"] != "control_request"
                            || request["request"]["subtype"] != kind
                            || request_id(&request).is_err()
                        {
                            return Err(Error::Protocol("invalid pending control request"));
                        }
                        replay.push(request);
                    }
                }
                Ok(())
            });
            if let Err(err) = checked {
                let _ = target.tx.send(Err(err.clone()));
                return Err(err);
            }
        }
        if target.tx.send(Ok(reply.body)).is_ok() {
            return Ok(replay);
        }
    }
    Ok(Vec::new())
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
        if let Some(policy) = hook.on_failure {
            matcher["onFailure"] = json!(policy);
        }
        events.entry(hook.event.as_str()).or_default().push(matcher);
    }
    json!(events)
}

fn sdk_mcp_init_config(handlers: &Handlers) -> (Vec<&str>, BTreeMap<&str, Value>) {
    let names: Vec<&str> = handlers.servers.keys().map(String::as_str).collect();
    let mut configs = BTreeMap::new();
    for (name, tools) in &handlers.server_tools {
        if !tools.is_empty() && handlers.servers.contains_key(name) {
            configs.insert(name.as_str(), json!({ "tools": tools }));
        }
    }
    (names, configs)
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
            let permission: ToolPermissionRequest =
                serde_json::from_value(request).map_err(|_| "invalid can_use_tool request")?;
            let tool_use_id = permission.tool_use_id.clone();
            let mut reply = if handlers.permission_prompts == Some(PermissionPrompts::None) {
                // A custom transport or replay can still send a pending approval.
                crate::PermissionDecision::deny(
                    "No permission prompts are available in this session",
                )
                .with_classification(crate::PermissionDecisionClassification::Config)
                .into_wire(permission.input)?
            } else {
                let callback = handlers
                    .permission
                    .as_ref()
                    .ok_or("no permission handler registered")?;
                let original = permission.input.clone();
                run_callback(handlers.timeout, callback(permission))
                    .await?
                    .into_wire(original)?
            };
            if let Some(id) = tool_use_id {
                reply["toolUseID"] = Value::String(id);
            }
            Ok(reply)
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
                if matches!(
                    hook.event,
                    HookEvent::Elicitation | HookEvent::ElicitationResult
                ) && let Some(content) = specific.extra.get("content")
                {
                    if specific.extra.get("action").and_then(Value::as_str) != Some("accept") {
                        return Err(
                            "elicitation hook content is only allowed when action is accept",
                        );
                    }
                    if !content.is_object() {
                        return Err("elicitation hook content must be a JSON object");
                    }
                }
            }
            serde_json::to_value(output).map_err(|_| "invalid hook output")
        }
        Some("request_user_dialog") => {
            let req: UserDialogRequest =
                serde_json::from_value(request).map_err(|_| "invalid user dialog request")?;
            let callback = handlers.dialog.as_ref().ok_or("no user dialog handler")?;
            let result = run_callback(handlers.timeout, callback(req)).await?;
            serde_json::to_value(result).map_err(|_| "invalid user dialog result")
        }
        Some("elicitation") => {
            let req: ElicitationRequest =
                serde_json::from_value(request).map_err(|_| "invalid elicitation request")?;
            if req.mcp_server_name.trim().is_empty() {
                return Err("missing MCP server name in elicitation request");
            }
            let Some(callback) = handlers.elicitation.as_ref() else {
                // Per official TS SDK: unhandled elicitation requests decline automatically.
                return Ok(json!({ "action": "decline" }));
            };
            run_callback(handlers.timeout, callback(req))
                .await?
                .into_wire()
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

/// Deliver mirror failures before the associated frame without taking the
/// last inbox slot away from that frame.
pub(crate) type Packet = (VecDeque<Output>, Output);

/// A single pending delivery lets control traffic pass a saturated inbox.
/// A second application frame stops pipe reads until the consumer catches up.
/// The absolute deadline survives cancellation of flush() by select!.
struct Delivery {
    sender: mpsc::Sender<Packet>,
    diagnostics: VecDeque<Output>,
    timeout: Option<Duration>,
    waiting: Option<(Packet, Instant)>,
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

    async fn mirror_errors(&mut self, errors: Vec<SessionMirrorError>) -> Result<()> {
        for event in errors {
            for message in event.into_system_messages() {
                self.diagnostics.push_back(Output {
                    message,
                    hidden: false,
                });
            }
        }
        // Bound diagnostics even if the CLI only emits mirror frames.
        if self.diagnostics.len() >= 64 {
            self.flush_diagnostics().await?;
        }
        Ok(())
    }

    async fn flush_diagnostics(&mut self) -> Result<()> {
        if let Some(last) = self.diagnostics.pop_back() {
            self.push(last).await?;
        }
        Ok(())
    }

    async fn push(&mut self, message: Output) -> Result<()> {
        self.flush().await?;
        let message = (std::mem::take(&mut self.diagnostics), message);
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

struct ActiveCallback {
    task: AbortHandle,
    replay_kind: Option<&'static str>,
    mcp: Option<ActiveMcpRequest>,
}

struct ActiveMcpRequest {
    server: String,
    id: Value,
    cancel: watch::Sender<()>,
}

enum Dispatch {
    Ordinary,
    McpRequest(Value, watch::Receiver<()>),
    DuplicateMcpRequest(Value),
}

impl Dispatch {
    // Register in wire order, before spawning. A cancellation or duplicate
    // may arrive before the original callback is polled even once.
    fn prepare(
        request: &Value,
        active: &HashMap<String, ActiveCallback>,
    ) -> (Self, Option<ActiveMcpRequest>) {
        let message = &request["message"];
        let (Some(server), Some(method)) =
            (request["server_name"].as_str(), message["method"].as_str())
        else {
            return (Self::Ordinary, None);
        };
        if request["subtype"] != "mcp_message" || message["jsonrpc"] != "2.0" || method.is_empty() {
            return (Self::Ordinary, None);
        }
        // The receiver closes when the callback completes. Its outer job may
        // still be flushing the response or awaiting JoinSet cleanup.
        let find = |id: &Value| {
            active
                .values()
                .filter_map(|job| job.mcp.as_ref())
                .find(|call| call.server == server && call.id == *id && !call.cancel.is_closed())
        };
        let Some(id) = message.get("id") else {
            if method == "notifications/cancelled"
                && let Some(call) = find(&message["params"]["requestId"])
            {
                call.cancel.send_replace(());
            }
            // Raw servers still receive notifications and the outer control
            // request still requires its own acknowledgement.
            return (Self::Ordinary, None);
        };
        if !crate::mcp::valid_request_id(id) {
            return (Self::Ordinary, None);
        }
        if find(id).is_some() {
            return (Self::DuplicateMcpRequest(id.clone()), None);
        }
        let (cancel, rx) = watch::channel(());
        let call = ActiveMcpRequest {
            server: server.to_owned(),
            id: id.clone(),
            cancel,
        };
        (Self::McpRequest(id.clone(), rx), Some(call))
    }

    async fn run(self, handlers: &Handlers, request: Value) -> CallbackResult {
        let error = match self {
            Self::Ordinary => return answer(handlers, request).await,
            Self::DuplicateMcpRequest(id) => crate::mcp::duplicate_request(id),
            Self::McpRequest(id, mut cancel) => tokio::select! {
                biased;
                Ok(()) = cancel.changed() => crate::mcp::cancelled_request(id),
                reply = answer(handlers, request) => return reply,
            },
        };
        Ok(json!({"mcp_response":error}))
    }
}

struct Router {
    tasks: TaskTracker,
    callbacks_active: watch::Sender<bool>,
    session_id: watch::Sender<Option<String>>,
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
        let mut active = HashMap::<String, ActiveCallback>::new();
        let mut replay = Vec::<Value>::new().into_iter();
        loop {
            let mut frame = if let Some(request) = replay.next() {
                request
            } else {
                tokio::select! {
                    write = async {
                        self.mirror
                            .as_mut()
                            .expect("active mirror")
                            .drive_background()
                            .await
                    },
                        if self.mirror.as_ref().is_some_and(SessionMirror::has_background_work) => {
                        self.messages.mirror_errors(write?).await?;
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
                                let errors = mirror.flush().await?;
                                self.messages.mirror_errors(errors).await?;
                            }
                            self.messages.flush_diagnostics().await?;
                            return self.messages.flush().await;
                        }
                    },
                    Some(done) = jobs.join_next_with_id(), if !jobs.is_empty() => {
                        match done {
                            Ok((job_id, (id, result))) => {
                                // A cancelled request may already have been
                                // redelivered with the same control ID.
                                if active.get(&id).is_some_and(|job| job.task.id() == job_id) {
                                    active.remove(&id);
                                    if active.is_empty() {
                                        self.callbacks_active.send_replace(false);
                                    }
                                }
                                result?;
                            }
                            Err(err) if err.is_cancelled() => {}
                            Err(_) => return Err(Error::TaskFailed),
                        }
                        continue;
                    }
                }
            };
            match frame.get("type").and_then(Value::as_str) {
                Some("control_response") => {
                    replay = dispatch_reply(&self.pending, frame["response"].take())?.into_iter();
                }
                Some("control_cancel_request") => {
                    if let Some(job) = active.remove(request_id(&frame)?) {
                        job.task.abort();
                        if active.is_empty() {
                            self.callbacks_active.send_replace(false);
                        }
                    }
                }
                Some("control_request") => {
                    let id = request_id(&frame)?.to_owned();
                    let mut request = frame["request"].take();
                    let replay_kind = PENDING_REQUESTS
                        .iter()
                        .find_map(|&(_, kind)| (request["subtype"] == kind).then_some(kind));
                    if let Some(running) = active.get(&id) {
                        if replay_kind.is_some() && running.replay_kind == replay_kind {
                            continue;
                        }
                        return Err(Error::Protocol("duplicate control request_id"));
                    }
                    if replay_kind.is_some() {
                        request["request_id"] = json!(id);
                    }
                    // Snapshot at dispatch so a server update never changes an
                    // in-flight call or holds the registry lock over an await.
                    let handlers = self.handlers.borrow().clone();
                    if request["subtype"] == "request_user_dialog"
                        && !handlers
                            .dialog_kinds
                            .iter()
                            .any(|kind| request["dialog_kind"] == *kind)
                    {
                        // Another attached host may own this dialog. Even a
                        // cancellation here would settle it for every client.
                        continue;
                    }
                    let writer = writer.clone();
                    let timeout = self.timeout;
                    let key = id.clone();
                    if active.is_empty() {
                        self.callbacks_active.send_replace(true);
                    }
                    let (dispatch, mcp) = Dispatch::prepare(&request, &active);
                    let task = jobs.spawn(async move {
                        let decision = AssertUnwindSafe(dispatch.run(&handlers, request))
                            .catch_unwind()
                            .await
                            .unwrap_or(Err("SDK callback panicked"));
                        let reply = response(&id, decision);
                        let sent =
                            deadline("callback response", timeout, writer.send(&reply)).await;
                        (id, sent)
                    });
                    active.insert(
                        key,
                        ActiveCallback {
                            task,
                            replay_kind,
                            mcp,
                        },
                    );
                }
                Some("transcript_mirror") if self.mirror.is_some() => {
                    let errors = self
                        .mirror
                        .as_mut()
                        .expect("active mirror")
                        .enqueue(frame)
                        .await?;
                    self.messages.mirror_errors(errors).await?;
                }
                Some(_) => {
                    let message = Message::try_from(frame)
                        .map_err(|_| Error::Protocol("malformed message payload"))?;
                    if (matches!(&message, Message::System(event) if event.subtype == "init")
                        || matches!(message, Message::Result(_) | Message::ConversationReset(_)))
                        && let Some(id) = message.session_id()
                    {
                        self.session_id.send_replace(Some(id.to_owned()));
                    }
                    let output = self.tasks.track(message)?;
                    if (output.message.is_result() || crate::tasks::is_idle_state(&output.message))
                        && let Some(mirror) = &mut self.mirror
                    {
                        let errors = mirror.flush().await?;
                        self.messages.mirror_errors(errors).await?;
                    }
                    self.messages.push(output).await?;
                }
                None => return Err(Error::Protocol("expected a frame with a string type")),
            }
        }
    }
}

pub(crate) struct Control {
    pub tasks: watch::Receiver<Vec<crate::BackgroundTask>>,
    pub callbacks_active: watch::Receiver<bool>,
    verbatim_prompts: bool,
    _mcp_file: Option<tempfile::NamedTempFile>,
    pub transport: Transport,
    pub handlers: watch::Sender<Arc<Handlers>>,
    pub mcp_update: tokio::sync::Mutex<()>,
    pending: Arc<Replies>,
    session_id: watch::Receiver<Option<String>>,
    reopen: tokio::sync::Mutex<Option<Box<ClaudeOptions>>>,
    pub timeout: Duration,
    initialize_timeout: Duration,
    initialize_fields: Map<String, Value>,
}

impl Control {
    pub async fn connect(
        mut options: ClaudeOptions,
    ) -> Result<(Self, mpsc::Receiver<Packet>, Value)> {
        options.validate()?;
        options.prepare_settings()?;
        // Keep the original configuration, never the paths of temporary MCP
        // files or a materialized transcript. Ordinary launches can move it.
        let original = (options.can_reconnect() && options.has_temporary_launch_files())
            .then(|| Box::new(options.clone()));
        let mcp_file = options.prepare_mcp()?;
        let mirror = SessionMirror::prepare(&mut options).await?;
        let (messages, rx) = mpsc::channel(options.message_capacity);
        let pending = Arc::new(Replies::default());
        let timeout = options.request_timeout;
        let mut initialize_fields = options.extensions.initialize_fields(&options)?;
        if !options.handlers.dialog_kinds.is_empty() {
            initialize_fields.insert(
                "supportedDialogKinds".into(),
                json!(options.handlers.dialog_kinds),
            );
        }
        if options.ask_when_auto_mode_cannot_check {
            initialize_fields.insert("askWhenAutoModeCannotCheck".into(), true.into());
        }
        let (handlers, routes) = watch::channel(Arc::new(options.handlers.clone()));
        let (tracker, tasks) = TaskTracker::new();
        let (callback_tx, callbacks_active) = watch::channel(false);
        let (session_tx, session_id) = watch::channel(None);
        let router = Router {
            tasks: tracker,
            callbacks_active: callback_tx,
            session_id: session_tx,
            mirror,
            pending: pending.clone(),
            handlers: routes,
            messages: Delivery {
                sender: messages,
                timeout: options.backpressure_timeout,
                waiting: None,
                diagnostics: VecDeque::new(),
            },
            timeout,
        };
        let transport = Transport::spawn(&options, |frames, writer| router.run(frames, writer))?;
        let control = Self {
            tasks,
            callbacks_active,
            verbatim_prompts: options.verbatim_prompts,
            _mcp_file: mcp_file,
            transport,
            handlers,
            mcp_update: tokio::sync::Mutex::new(()),
            pending,
            session_id,
            timeout,
            initialize_timeout: options.initialize_timeout.unwrap_or(timeout),
            initialize_fields,
            reopen: tokio::sync::Mutex::new(options.can_reconnect().then(|| {
                let mut saved = original.unwrap_or_else(|| Box::new(options));
                // Dynamic server registration can supersede the initial routes.
                saved.handlers = Handlers::default();
                saved
            })),
        };
        let info = control.initialize(true).await?;
        Ok((control, rx, info))
    }

    pub async fn reconnect(&self) -> Result<crate::ClaudeClient> {
        if !self.transport.is_finished() {
            return Err(Error::InvalidOption("connection is still active"));
        }
        let mut saved = self
            .reopen
            .try_lock()
            .map_err(|_| Error::InvalidOption("reconnect already in progress"))?;
        let mut options = saved
            .as_deref()
            .ok_or(Error::InvalidOption(
                "connection is not resumable or already replaced",
            ))?
            .clone();
        {
            // Do not snapshot a transient registry while set_mcp_servers is
            // rolling back a failed or cancelled request on the old transport.
            let _update = self
                .mcp_update
                .try_lock()
                .map_err(|_| Error::InvalidOption("MCP server update still in progress"))?;
            options.handlers = self.handlers.borrow().as_ref().clone();
        }
        let options = options.resume_after_disconnect(self.session_id.borrow().as_deref())?;
        let client = crate::ClaudeClient::connect(options).await?;
        *saved = None;
        Ok(client)
    }

    pub async fn initialize(&self, first: bool) -> Result<Value> {
        let handlers = self.handlers.borrow().clone();
        let (sdk_mcp_servers, sdk_mcp_server_configs) = sdk_mcp_init_config(&handlers);
        let request = Request::Initialize {
            sdk_mcp_servers,
            sdk_mcp_server_configs,
            hooks: hook_config(&handlers),
            fields: &self.initialize_fields,
        };
        let block_on_failure = handlers
            .hooks
            .iter()
            .any(|h| h.on_failure == Some(crate::HookFailure::Block));
        let checks = InitializeChecks {
            // A remote peer can ignore re-sent hooks but still replay approvals.
            // Never relax a host's explicit fail-closed policy.
            require_hooks: (first && !handlers.hooks.is_empty()) || block_on_failure,
            block_on_failure,
            settings: first && self.initialize_fields.contains_key("settings"),
            managed_settings: first && self.initialize_fields.contains_key("managedSettings"),
            mcp_servers: first && self.initialize_fields.contains_key("mcpServers"),
        };
        self.request_with_timeout(request, self.initialize_timeout, Some(checks))
            .await
    }

    pub fn has_bidirectional_needs(&self) -> bool {
        let handlers = self.handlers.borrow();
        handlers.needs_bidirectional_input()
    }

    pub async fn request(&self, request: Request<'_>) -> Result<Value> {
        self.request_with_timeout(request, self.timeout, None).await
    }

    async fn request_with_timeout(
        &self,
        request: Request<'_>,
        timeout: Duration,
        checks: Option<InitializeChecks>,
    ) -> Result<Value> {
        let operation = request.operation();
        // Reattaching to a remote peer can replay the previous connection's
        // replies. Never let an old initialize receipt complete a new request.
        let id = format!("req_{}", uuid::Uuid::new_v4());
        let (registration, reply) = Registration::new(&self.pending, id, checks);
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
                    match reply.await.map_err(|_| Error::Closed)?? {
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
        let (_a, mut a) = Registration::new(&table, "a".into(), None);
        let (_b, mut b) = Registration::new(&table, "b".into(), None);
        let (expired, _) = Registration::new(&table, "c".into(), None);
        drop(expired);
        assert_eq!(table.lock().unwrap().len(), 2);
        dispatch_reply(&table, json!({"subtype":"success","request_id":"c"})).unwrap();
        dispatch_reply(
            &table,
            json!({"subtype":"error","request_id":"b","error":"denied"}),
        )
        .unwrap();
        assert!(matches!(b.try_recv(), Ok(Ok(ReplyBody::Error {error})) if error == "denied"));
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
            matches!(a.try_recv(), Ok(Ok(ReplyBody::Success {response})) if response["ok"] == true)
        );
        assert!(table.lock().unwrap().is_empty());
    }

    #[test]
    fn requests_follow_the_sdk_wire_format() {
        assert_eq!(
            json!(Request::Interrupt {
                cancel_queued: false
            }),
            json!({"subtype":"interrupt"})
        );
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
                sdk_mcp_servers: Vec::new(),
                sdk_mcp_server_configs: BTreeMap::new(),
                fields: &Map::new(),
            }),
            json!({"subtype":"initialize","hooks":null})
        );
        let settings = json!({"outputStyle": "concise"});
        assert_eq!(
            json!(Request::UpdateSettings {
                source: UpdateSettingsSource::LocalSettings,
                settings: &settings,
            }),
            json!({"subtype":"update_settings","source":"localSettings","settings":{"outputStyle":"concise"}})
        );
        assert_eq!(
            json!(Request::GetContextUsage { detail: None }),
            json!({"subtype":"get_context_usage"})
        );
        assert_eq!(
            json!(Request::GetContextUsage {
                detail: Some(ContextUsageDetail::Summary)
            }),
            json!({"subtype":"get_context_usage","detail":"summary"})
        );
        assert_eq!(
            json!(Request::ReloadPlugins {
                hold_on_cache_impact: false,
                add_plugins: &[],
                refuse_if_busy: false,
            }),
            json!({"subtype":"reload_plugins"})
        );
        let plugins = [ReloadPluginConfig::local("/plugins/demo").skip_mcp_discovery(true)];
        assert_eq!(
            json!(Request::ReloadPlugins {
                hold_on_cache_impact: true,
                add_plugins: &plugins,
                refuse_if_busy: true,
            }),
            json!({
                "subtype":"reload_plugins",
                "hold_on_cache_impact":true,
                "add_plugins":[{"type":"local","path":"/plugins/demo","skipMcpDiscovery":true}],
                "refuse_if_busy":true
            })
        );
        assert_eq!(
            json!(Request::ReloadSkills),
            json!({"subtype":"reload_skills"})
        );
        assert_eq!(
            json!(Request::ReloadOutputStyles),
            json!({"subtype":"reload_output_styles"})
        );
        assert_eq!(
            json!(Request::ReadFile {
                path: "src/lib.rs",
                max_bytes: None,
                encoding: None,
            }),
            json!({"subtype":"read_file","path":"src/lib.rs"})
        );
        assert_eq!(
            json!(Request::ReadFile {
                path: "logo.png",
                max_bytes: Some(1024),
                encoding: Some(ReadFileEncoding::Base64),
            }),
            json!({"subtype":"read_file","path":"logo.png","max_bytes":1024,"encoding":"base64"})
        );
        assert_eq!(
            json!(Request::SeedReadState {
                path: "src/lib.rs",
                mtime: 1710000000000,
            }),
            json!({"subtype":"seed_read_state","path":"src/lib.rs","mtime":1710000000000_u64})
        );
        assert_eq!(
            json!(Request::McpReadResource {
                server_name: "widgets",
                uri: "ui://widgets/chart",
            }),
            json!({"subtype":"mcp_read_resource","serverName":"widgets","uri":"ui://widgets/chart"})
        );

        let server = crate::McpServer::new("vault", "1.0.0")
            .unwrap()
            .always_ask_tool("rotate")
            .unwrap()
            .always_deny_tool("wipe")
            .unwrap();
        let options = ClaudeOptions::builder()
            .sdk_mcp_server(server)
            .ask_when_auto_mode_cannot_check(true)
            .build();
        let (sdk_mcp_servers, sdk_mcp_server_configs) = sdk_mcp_init_config(&options.handlers);
        assert_eq!(
            json!(Request::Initialize {
                hooks: hook_config(&options.handlers),
                sdk_mcp_servers,
                sdk_mcp_server_configs,
                fields: &Map::from_iter([(
                    "askWhenAutoModeCannotCheck".into(),
                    options.ask_when_auto_mode_cannot_check.into()
                )]),
            }),
            json!({
                "subtype": "initialize",
                "hooks": null,
                "sdkMcpServers": ["vault"],
                "sdkMcpServerConfigs": {
                    "vault": {
                        "tools": [
                            { "name": "rotate", "permission_policy": "always_ask" },
                            { "name": "wipe", "permission_policy": "always_deny" }
                        ]
                    }
                },
                "askWhenAutoModeCannotCheck": true
            })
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

    #[tokio::test]
    async fn elicitation_callback_and_auto_decline_follow_official_protocol() {
        let form_request = json!({
            "subtype": "elicitation",
            "mcp_server_name": "billing",
            "message": "Enter workspace slug",
            "mode": "form",
            "requested_schema": {
                "type": "object",
                "properties": { "slug": { "type": "string" } },
                "required": ["slug"]
            },
            "property_order": ["slug"],
            "title": "Workspace required",
            "display_name": "Billing",
            "description": "Confirm target workspace"
        });

        // Without on_elicitation, unhandled requests decline automatically.
        let default_reply = answer(&Handlers::default(), form_request.clone())
            .await
            .unwrap();
        assert_eq!(default_reply, json!({ "action": "decline" }));

        // With on_elicitation, the callback receives typed fields and returns its result.
        let handlers = ClaudeOptions::builder()
            .on_elicitation(|req| async move {
                assert_eq!(req.server_name(), "billing");
                assert_eq!(req.mode, Some(crate::ElicitationMode::Form));
                assert_eq!(req.property_order, Some(vec!["slug".to_owned()]));
                assert_eq!(req.title.as_deref(), Some("Workspace required"));
                assert_eq!(req.display_name.as_deref(), Some("Billing"));
                assert_eq!(req.description.as_deref(), Some("Confirm target workspace"));
                crate::ElicitationResult::accept_with_content(json!({ "slug": "acme" }))
            })
            .build()
            .handlers;
        let accepted = answer(&handlers, form_request).await.unwrap();
        assert_eq!(
            accepted,
            json!({ "action": "accept", "content": { "slug": "acme" } })
        );

        // Malformed requests and invalid callback payloads fail cleanly without echoing data.
        let malformed = json!({
            "subtype": "elicitation",
            "mcp_server_name": " ",
            "message": "secret-token"
        });
        let err = answer(&handlers, malformed).await.unwrap_err();
        assert!(!err.contains("secret-token"));

        let bad_handler = ClaudeOptions::builder()
            .on_elicitation(|_| async {
                crate::ElicitationResult::accept_with_content(json!("not-an-object"))
            })
            .build()
            .handlers;
        let url_request = json!({
            "subtype": "elicitation",
            "mcp_server_name": "auth",
            "message": "Sign in",
            "mode": "url",
            "url": "https://example.invalid/login",
            "elicitation_id": "el_1"
        });
        assert!(answer(&bad_handler, url_request).await.is_err());

        // Elicitation hook returning non-object content or content on decline is rejected.
        let bad_hook = ClaudeOptions::builder()
            .hook(HookEvent::Elicitation, None, |_| async {
                HookOutput::elicitation(crate::ElicitationResult {
                    action: crate::ElicitationAction::Decline,
                    content: Some(json!({"x": 1})),
                })
            })
            .build()
            .handlers;
        let hook_req = json!({
            "subtype": "hook_callback",
            "callback_id": "hook_0",
            "input": { "hook_event_name": "Elicitation" }
        });
        assert!(answer(&bad_hook, hook_req).await.is_err());
    }
}
