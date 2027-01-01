mod info;
mod spare;
pub use info::{AccountInfo, ModelInfo};
pub use spare::{ClaimOptions, ClaimReceipt, SpareProcess, prewarm_spare};

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex as StdMutex, RwLock},
    time::Duration,
};

use futures_util::{
    Stream, StreamExt,
    stream::{self, BoxStream},
};
use serde_json::Value;
use tokio::{
    sync::{Mutex, Notify, mpsc},
    time::{Instant, timeout_at},
};

use crate::{
    ClaudeOptions, Error, Message, PermissionMode, Result, UserContent, UserMessage,
    UserMessageBody,
    control::{Control, Request},
    error::deadline,
    options::Wait,
    tasks::{FrameEffect, Output, PromptLedger, SessionStateKind, TaskState},
};

/// A sendable, unpin stream. Use `futures_util::StreamExt::next` to poll it.
pub type MessageStream<'a> = BoxStream<'a, Result<Message>>;

/// Snapshot of UUID-stamped main-thread prompts at the time of an interrupt.
#[derive(Clone, serde::Deserialize)]
pub struct InterruptReceipt {
    pub still_queued: Vec<String>,
    pub cancelled: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

struct Inbox {
    messages: mpsc::Receiver<crate::control::Packet>,
    buffered: VecDeque<Output>,
    tasks: TaskState,
    ended: bool,
}

struct Session {
    control: Control,
    inbox: Mutex<Inbox>,
    ledger: StdMutex<PromptLedger>,
    response_notify: Notify,
    init: Value,
    latest_init: RwLock<Option<Value>>,
    wait: Wait,
    background_ceiling: Option<Duration>,
    idle_timeout: Option<Duration>,
}

struct ObservedOutput {
    output: Output,
    effect: FrameEffect,
    bg_busy: bool,
    agents_running: bool,
    unanswered: usize,
    session_state: Option<SessionStateKind>,
}

enum ResponseRead {
    End,
    InterruptGrace,
    Eof,
    Item(Box<ObservedOutput>),
}

/// A live Claude Code connection. Clones share the child, its conversation and
/// one ordered inbox. Use a single consumer and await a result between turns.
/// Control methods stay usable while a stream or approval is pending.
#[derive(Clone)]
pub struct ClaudeClient(Arc<Session>);

impl ClaudeClient {
    pub(crate) fn control(&self) -> &Control {
        &self.0.control
    }

    /// Spawn the local CLI, start the readers and wait for the initialize response.
    pub async fn connect(mut options: ClaudeOptions) -> Result<Self> {
        // Even first-result clients need an idle frame after an interrupt.
        const STATE_ENV: &str = "CLAUDE_CODE_SDK_READS_SESSION_STATE";
        if options.custom_transport.is_none()
            && options.env_override(STATE_ENV).is_none()
            && options.child_env(STATE_ENV).is_none()
        {
            options.set_env(STATE_ENV.into(), Some("1".into()));
        }
        let idle_timeout = options.idle_timeout;
        let background_ceiling = options.background_wait_ceiling();
        let wait = options.wait;
        let tasks = TaskState::new(options.extensions.per_task_stop_affordance);
        let (control, messages, init) = Control::connect(options).await?;
        Ok(Self(Arc::new(Session {
            control,
            inbox: Mutex::new(Inbox {
                messages,
                buffered: VecDeque::new(),
                tasks,
                ended: false,
            }),
            ledger: StdMutex::new(PromptLedger::default()),
            response_notify: Notify::new(),
            init,
            latest_init: RwLock::new(None),
            wait,
            background_ceiling,
            idle_timeout,
        })))
    }

    /// Raw initialization metadata, including CLI capabilities. May include account data.
    pub fn initialize_response(&self) -> &Value {
        &self.0.init
    }

    /// Refresh capabilities and redispatch pending control requests after a transport gap.
    /// The original initialize_response remains the startup snapshot.
    /// A remote peer may ignore ordinary hooks. Check [`Self::hooks_applied`] after refresh.
    pub async fn reinitialize(&self) -> Result<Value> {
        let init = self.control().initialize(false).await?;
        *self.0.latest_init.write().expect("initialization poisoned") = Some(init.clone());
        Ok(init)
    }

    /// Open and initialize a replacement after EOF or completed shutdown.
    /// The old client and its clones stay disconnected. A failed attempt can
    /// be retried. Only one replacement can succeed per connection.
    ///
    /// A custom transport must reconnect to the same peer. A local CLI resumes
    /// the persisted session by UUID. Claimed spare processes are unsupported.
    /// Startup options and current SDK callbacks are retained. User messages
    /// and runtime controls are never automatically resent.
    pub async fn reconnect(&self) -> Result<Self> {
        self.control().reconnect().await
    }

    /// OS process ID at spawn time, or zero for custom transports.
    pub fn process_id(&self) -> u32 {
        self.0.control.transport.pid
    }

    /// Send one prompt or a vector of content blocks. Resolves when stdin is flushed.
    pub async fn send_message(&self, content: impl Into<UserContent>) -> Result<()> {
        self.send_user_message(UserMessage::from(content.into()))
            .await
    }

    /// Send a complete top-level prompt, preserving caller-supplied IDs.
    pub async fn send_user_message(&self, message: UserMessage) -> Result<()> {
        self.send_user_inner(message, false).await
    }

    async fn send_user_inner(
        &self,
        mut message: UserMessage,
        reject_duplicate: bool,
    ) -> Result<()> {
        if message.message.role != "user" || message.parent_tool_use_id.is_some() {
            return Err(Error::InvalidOption("expected a top-level user prompt"));
        }
        let id = stamp(&mut message);
        {
            let mut ledger = self.ledger();
            if reject_duplicate && ledger.contains(&id) {
                return Err(Error::InvalidOption("duplicate pending user message UUID"));
            }
            ledger.record(id.clone());
        }
        // Wake any active receive_response() or query() waiting between turns
        // before the peer can receive this prompt and emit its init frame.
        self.0.response_notify.notify_waiters();
        if let Err(err) = self.0.control.send_user(message).await {
            self.ledger().unrecord(&id);
            self.0.response_notify.notify_waiters();
            return Err(err);
        }
        Ok(())
    }

    fn ledger(&self) -> std::sync::MutexGuard<'_, PromptLedger> {
        self.0.ledger.lock().expect("prompt ledger poisoned")
    }

    fn unanswered_prompts(&self) -> usize {
        self.ledger().len()
    }

    /// Receive the next application frame. EOF yields the process error once
    /// (if any), then None. Waiting for an idle session has no implicit timeout.
    pub async fn next_message(&self) -> Option<Result<Message>> {
        loop {
            let item = match self.next_observed(self.0.wait).await? {
                Ok(item) => item,
                Err(err) => return Some(Err(err)),
            };
            if !item.output.hidden {
                return Some(Ok(item.output.message));
            }
        }
    }

    async fn recv_observed(&self, inbox: &mut Inbox, wait: Wait) -> Option<Result<ObservedOutput>> {
        if inbox.ended {
            return None;
        }
        let output = if let Some(item) = inbox.buffered.pop_front() {
            Some(item)
        } else {
            inbox.messages.recv().await.map(|(mut diagnostics, frame)| {
                if let Some(first) = diagnostics.pop_front() {
                    diagnostics.push_back(frame);
                    inbox.buffered = diagnostics;
                    first
                } else {
                    frame
                }
            })
        };
        if let Some(output) = output {
            let mut ledger = self.ledger();
            let effect = inbox.tasks.observe(&output.message, &mut ledger);
            let unanswered = ledger.len();
            drop(ledger);
            let bg_busy = inbox.tasks.background_busy(wait);
            let agents_running = inbox.tasks.agents_running();
            let session_state = inbox.tasks.session_state();
            return Some(Ok(ObservedOutput {
                output,
                effect,
                bg_busy,
                agents_running,
                unanswered,
                session_state,
            }));
        }
        let exit = self.0.control.transport.finished().await;
        inbox.ended = true;
        exit.err().map(Err)
    }

    async fn next_observed(&self, wait: Wait) -> Option<Result<ObservedOutput>> {
        let mut inbox = self.0.inbox.lock().await;
        self.recv_observed(&mut inbox, wait).await
    }

    async fn next_observed_until(
        &self,
        wait: Wait,
        until: Option<Instant>,
    ) -> Result<Option<ObservedOutput>> {
        let read = async {
            match self.next_observed(wait).await {
                Some(Ok(item)) => Ok(Some(item)),
                Some(Err(err)) => Err(err),
                None => Ok(None),
            }
        };
        match (until, self.0.idle_timeout) {
            (Some(until), Some(duration)) => timeout_at(until, read)
                .await
                .map_err(|_| Error::Timeout {
                    operation: "receive_response",
                    duration,
                })?,
            _ => read.await,
        }
    }

    async fn read_response(
        &self,
        wait: Wait,
        boundary: impl Fn(&mut TaskState) -> Option<ResponseRead>,
    ) -> Result<ResponseRead> {
        let read = async {
            let mut inbox = self.0.inbox.lock().await;
            loop {
                let notified = self.0.response_notify.notified();
                tokio::pin!(notified);
                // Register before checking for an interrupt or a concurrent send.
                notified.as_mut().enable();
                if let Some(end) = boundary(&mut inbox.tasks) {
                    return Ok(end);
                }
                tokio::select! {
                    biased;
                    _ = &mut notified => continue,
                    item = self.recv_observed(&mut inbox, wait) => {
                        return match item {
                            Some(Ok(item)) => Ok(ResponseRead::Item(Box::new(item))),
                            Some(Err(err)) => Err(err),
                            None => Ok(ResponseRead::Eof),
                        };
                    }
                }
            }
        };
        match self.0.idle_timeout {
            Some(timeout) => deadline("receive_response", timeout, read).await,
            None => read.await,
        }
    }

    /// Read continuously across turns until the connection closes.
    pub fn receive_messages(&self) -> MessageStream<'_> {
        stream::unfold(self, |client| async move {
            client.next_message().await.map(|item| (item, client))
        })
        .boxed()
    }

    /// Read one response, including any requested background follow-up turns.
    pub fn receive_response(&self) -> MessageStream<'_> {
        let state = ResponseState {
            client: self,
            waiting: false,
            turn_open: false,
            answered: false,
            had_own_prompt: self.unanswered_prompts() > 0,
            clock: BackgroundWait::new(self.0.background_ceiling),
            interrupt_grace: false,
            done: false,
        };
        stream::try_unfold(state, |mut state| async move {
            Ok(state.next().await?.map(|message| (message, state)))
        })
        .boxed()
    }

    /// Ask the running turn to stop. The turn's final messages remain in the inbox.
    /// With `per_task_stop_affordance(true)` on an interactive session, use
    /// [`Self::stop_task`] to stop individual background agents.
    pub async fn interrupt(&self) -> Result<()> {
        self.interrupt_with_receipt(false).await?;
        Ok(())
    }

    /// Ask to cancel queued prompts too when requested. A legacy CLI may
    /// return no receipt. Never infer cancellation from a missing receipt.
    pub async fn interrupt_with_receipt(
        &self,
        cancel_queued: bool,
    ) -> Result<Option<InterruptReceipt>> {
        let point = self.ledger().interrupt_point();
        let reply = self
            .control()
            .request(Request::Interrupt { cancel_queued })
            .await?;
        let receipt = if reply.is_null() || reply.as_object().is_some_and(|m| m.is_empty()) {
            None
        } else {
            Some(
                serde_json::from_value(reply)
                    .map_err(|_| Error::Protocol("invalid interrupt receipt"))?,
            )
        };
        self.ledger().confirm_interrupt(point, receipt.as_ref());
        self.0.response_notify.notify_waiters();
        Ok(receipt)
    }

    /// Switch the model for subsequent generation on this connection.
    pub async fn set_model(&self, model: impl AsRef<str>) -> Result<()> {
        let model = model.as_ref();
        if model.trim().is_empty() {
            return Err(Error::InvalidOption("model cannot be empty"));
        }
        self.0
            .control
            .request(Request::SetModel { model: Some(model) })
            .await?;
        Ok(())
    }

    /// Send a null model selection to restore the CLI default.
    pub async fn reset_model(&self) -> Result<()> {
        self.0
            .control
            .request(Request::SetModel { model: None })
            .await?;
        Ok(())
    }

    /// Return the effective mode when reported by the CLI. Older versions
    /// can acknowledge the change without returning a mode.
    pub async fn set_permission_mode(
        &self,
        mode: PermissionMode,
    ) -> Result<Option<PermissionMode>> {
        let reply = self
            .0
            .control
            .request(Request::SetPermissionMode { mode })
            .await?;
        match reply.get("mode") {
            None | Some(Value::Null) => Ok(None),
            Some(value) => serde_json::from_value(value.clone())
                .map(Some)
                .map_err(|_| Error::Protocol("unrecognized permission mode in response")),
        }
    }

    /// Stop accepting writes, send EOF and wait for the child and its pipes.
    /// All clones observe the same outcome. If the grace period expires the
    /// child is killed and a shutdown timeout is returned.
    pub async fn close(&self) -> Result<()> {
        self.0.control.transport.begin_close();
        self.0.control.transport.finished().await
    }
}

// This deadline bounds gaps between turns, independently of the optional
// per-read timeout. An unrelated progress frame must not extend it.
struct BackgroundWait {
    ceiling: Option<Duration>,
    until: Option<Instant>,
    held_for_agent: bool,
}

impl BackgroundWait {
    fn new(ceiling: Option<Duration>) -> Self {
        Self {
            ceiling,
            until: None,
            held_for_agent: false,
        }
    }

    fn allow_late_result(&mut self) {
        const GRACE: Duration = Duration::from_secs(5);
        self.until = Some(Instant::now() + self.ceiling.map_or(GRACE, |limit| limit.min(GRACE)));
    }

    fn observe(&mut self, item: &ObservedOutput, turn_open: bool) {
        let agent_change = self.held_for_agent != item.agents_running;
        self.held_for_agent = item.agents_running;
        if item.agents_running
            || item.session_state == Some(SessionStateKind::RequiresAction)
            || item.effect.starts_main_turn
        {
            self.until = None;
        } else if item.effect.is_result || item.effect.session_state_changed || agent_change {
            if item.session_state == Some(SessionStateKind::Idle)
                && (turn_open || item.unanswered > 0)
            {
                // Some versions emit idle just before the result. It may also
                // belong to the previous turn while our prompt is queued.
                self.allow_late_result();
            } else if turn_open {
                self.until = None;
            } else {
                self.until = self.ceiling.map(|limit| Instant::now() + limit);
            }
        }
    }

    async fn read<T>(&self, read: impl Future<Output = Result<T>>) -> Result<Option<T>> {
        match self.until {
            Some(until) => timeout_at(until, read).await.ok().transpose(),
            None => read.await.map(Some),
        }
    }

    // Peers without session state cannot signal requires_action. Do not
    // close their input while a callback is still computing or flushing its
    // reply. Keep polling the same read so its idle timeout and EOF still win.
    async fn read_query<T>(
        &mut self,
        control: &Control,
        turn_open: bool,
        read: impl Future<Output = Result<T>>,
    ) -> Result<Option<T>> {
        tokio::pin!(read);
        loop {
            if let Some(item) = self.read(&mut read).await? {
                return Ok(Some(item));
            }
            if !*control.callbacks_active.borrow() {
                return Ok(None);
            }
            let mut active = control.callbacks_active.clone();
            tokio::select! {
                item = &mut read => return item.map(Some),
                drained = async { active.wait_for(|busy| !busy).await.is_ok() } => {
                    if !drained {
                        return read.await.map(Some);
                    }
                    if turn_open {
                        self.allow_late_result();
                    } else {
                        self.until = self.ceiling.map(|limit| Instant::now() + limit);
                    }
                }
            }
        }
    }
}

struct ResponseState<'a> {
    client: &'a ClaudeClient,
    waiting: bool,
    turn_open: bool,
    answered: bool,
    had_own_prompt: bool,
    clock: BackgroundWait,
    interrupt_grace: bool,
    done: bool,
}

impl ResponseState<'_> {
    fn boundary(&self, tasks: &mut TaskState) -> Option<ResponseRead> {
        let mut ledger = self.client.ledger();
        tasks.apply_interrupt(&mut ledger);
        if self.waiting && !self.turn_open && ledger.interrupted_result() {
            // The ack can arrive after the result. End this read in either
            // order, retaining agents only when individual stops were requested.
            return Some(ResponseRead::End);
        }
        if ledger.interrupted_idle() {
            if ledger.len() == 0 {
                ledger.finish_interrupt();
                return Some(ResponseRead::End);
            }
            if !self.interrupt_grace {
                return Some(ResponseRead::InterruptGrace);
            }
        } else if self.interrupt_grace && ledger.len() > 0 {
            // A new prompt was sent during the late-result window.
            return Some(ResponseRead::End);
        }
        (self.waiting
            && !self.turn_open
            && (self.answered || !self.had_own_prompt)
            && ledger.len() > 0)
            .then_some(ResponseRead::End)
    }

    async fn next(&mut self) -> Result<Option<Message>> {
        let wait = self.client.0.wait;
        while !self.done {
            let read = self
                .client
                .read_response(wait, |tasks| self.boundary(tasks));
            let item = match self.clock.read(read).await? {
                None | Some(ResponseRead::Eof) if self.interrupt_grace => {
                    self.client.ledger().finish_interrupt();
                    return Ok(None);
                }
                None | Some(ResponseRead::End) => return Ok(None),
                Some(ResponseRead::InterruptGrace) => {
                    self.interrupt_grace = true;
                    self.clock.allow_late_result();
                    continue;
                }
                Some(ResponseRead::Eof) => {
                    if self.waiting && !self.turn_open && (self.answered || !self.had_own_prompt) {
                        return Ok(None);
                    }
                    return Err(Error::MissingResult);
                }
                Some(ResponseRead::Item(item)) => *item,
            };

            if self.interrupt_grace
                && (item.effect.is_result
                    || item.effect.starts_main_turn
                    || (item.effect.session_state_changed
                        && item.session_state != Some(SessionStateKind::Idle)))
            {
                self.interrupt_grace = false;
                self.clock.until = None;
            }
            if wait == Wait::FirstResult {
                self.done = item.effect.is_result;
            } else {
                if item.effect.is_result {
                    self.answered |= item.effect.result_answered;
                    self.turn_open = false;
                    let more_prompts = item.unanswered > 0 || item.effect.queued_turns > 0;
                    self.done = (self.answered && more_prompts) || (!item.bg_busy && !more_prompts);
                    self.waiting = !self.done;
                } else if item.effect.starts_main_turn {
                    self.turn_open = self.waiting;
                } else if (item.effect.session_state_changed
                    || item.effect.task_settled
                    || item.effect.prompt_lifecycle)
                    && self.waiting
                    && !self.turn_open
                    && !item.bg_busy
                    && (self.answered || item.unanswered == 0)
                {
                    self.done = true;
                    self.client.ledger().finish_interrupt();
                }
                if self.waiting && !self.interrupt_grace {
                    self.clock.observe(&item, self.turn_open);
                }
            }
            if !item.output.hidden {
                return Ok(Some(item.output.message));
            }
        }
        Ok(None)
    }
}

impl<T: Into<UserContent>> From<T> for UserMessage {
    fn from(content: T) -> Self {
        Self {
            message: UserMessageBody {
                role: "user".into(),
                content: content.into(),
                extra: Default::default(),
            },
            parent_tool_use_id: None,
            session_id: None,
            uuid: None,
            tool_use_result: None,
            extra: Default::default(),
        }
    }
}

fn stamp(message: &mut UserMessage) -> String {
    if let Some(id) = &message.uuid
        && !id.is_empty()
    {
        return id.clone();
    }
    let id = uuid::Uuid::new_v4().to_string();
    message.uuid = Some(id.clone());
    id
}

/// Input can arrive while the CLI is producing output. A finite stream is
/// drained through the last acknowledged prompt before closing the connection.
pub enum QueryInput {
    Single(UserMessage),
    Stream(BoxStream<'static, Result<UserMessage>>),
}

impl<T: Into<UserMessage>> From<T> for QueryInput {
    fn from(value: T) -> Self {
        Self::Single(value.into())
    }
}

impl QueryInput {
    pub fn stream<T: Into<UserMessage>>(input: impl Stream<Item = T> + Send + 'static) -> Self {
        Self::Stream(input.map(|item| Ok(item.into())).boxed())
    }

    pub fn try_stream<T: Into<UserMessage>>(
        input: impl Stream<Item = Result<T>> + Send + 'static,
    ) -> Self {
        Self::Stream(input.map(|item| item.map(Into::into)).boxed())
    }
}

/// An initialized, unused connection. Consuming it avoids a second spawn or
/// handshake. Drop releases an unused connection just like a ClaudeClient.
pub struct PrewarmedClient(ClaudeClient);

pub async fn prewarm(options: ClaudeOptions) -> Result<PrewarmedClient> {
    ClaudeClient::connect(options).await.map(PrewarmedClient)
}

impl PrewarmedClient {
    /// Wait for termination without preventing the connection from closing.
    pub fn exited(&self) -> impl Future<Output = Result<()>> + Send + 'static {
        self.0.control().transport.finished()
    }

    pub fn process_id(&self) -> u32 {
        self.0.process_id()
    }

    pub fn into_client(self) -> ClaudeClient {
        self.0
    }

    pub async fn query(self, input: impl Into<QueryInput>) -> Result<MessageStream<'static>> {
        self.start_query(input.into(), false).await
    }

    /// Keep the input open after the initial prompts for interactive control.
    pub async fn query_controlled(self, input: impl Into<QueryInput>) -> Result<ControlledQuery> {
        let client = self.0.clone();
        let messages = self.start_query(input.into(), true).await?;
        Ok(ControlledQuery { client, messages })
    }

    async fn start_query(
        self,
        input: QueryInput,
        keep_open: bool,
    ) -> Result<MessageStream<'static>> {
        let client = self.0;
        let mut state = Query {
            clock: BackgroundWait::new(client.0.background_ceiling),
            client,
            input: None,
            started: false,
            waits_without_prompt: false,
            saw_result: false,
            awaiting_agent_follow_up: false,
            turn_open: false,
            bg_busy: false,
            queued_turns: 0,
            session_state: None,
            closing: false,
        };
        match input {
            QueryInput::Single(message) => state.send(message).await?,
            QueryInput::Stream(stream) => state.input = Some(stream),
        }
        if keep_open {
            // A live handle can supply more input even after the initial
            // stream ends. Preserve the normal inbox and backpressure rules.
            let pending = stream::pending();
            state.input = Some(match state.input.take() {
                Some(input) => input.chain(pending).boxed(),
                None => pending.boxed(),
            });
        }
        Ok(stream::try_unfold(state, |mut state| async move {
            Ok(state.next().await?.map(|message| (message, state)))
        })
        .boxed())
    }
}

/// An interactive message stream with the controls of a [`ClaudeClient`].
/// It stays open across results. Use one reader and close when finished.
pub struct ControlledQuery {
    client: ClaudeClient,
    messages: MessageStream<'static>,
}

impl ControlledQuery {
    /// A handle for sending input or controls while another task polls the stream.
    pub fn client(&self) -> ClaudeClient {
        self.client.clone()
    }

    /// Stop consuming the input stream and wait for CLI shutdown.
    pub async fn close(self) -> Result<()> {
        drop(self.messages);
        self.client.close().await
    }
}

impl std::ops::Deref for ControlledQuery {
    type Target = ClaudeClient;
    fn deref(&self) -> &Self::Target {
        &self.client
    }
}

impl Stream for ControlledQuery {
    type Item = Result<Message>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.messages.as_mut().poll_next(cx)
    }
}

// One CLI result names at most 64 prompts, even if more are ready.
// Wait for acknowledgments before polling any further input.
const MAX_PENDING_PROMPTS: usize = 64;

struct Query {
    clock: BackgroundWait,
    client: ClaudeClient,
    input: Option<BoxStream<'static, Result<UserMessage>>>,
    started: bool,
    waits_without_prompt: bool,
    saw_result: bool,
    awaiting_agent_follow_up: bool,
    turn_open: bool,
    bg_busy: bool,
    queued_turns: u64,
    session_state: Option<SessionStateKind>,
    closing: bool,
}

impl Query {
    fn effective_wait(&self) -> Wait {
        match (
            self.client.0.wait,
            self.client.control().has_bidirectional_needs(),
        ) {
            (Wait::FirstResult, true) => Wait::Agents,
            (wait, _) => wait,
        }
    }

    async fn send(&mut self, message: UserMessage) -> Result<()> {
        self.client.send_user_inner(message, true).await?;
        self.started = true;
        Ok(())
    }

    async fn cli_has_run_under_way(&mut self, wait: Wait) -> bool {
        if self.turn_open {
            return true;
        }
        let inbox = self.client.0.inbox.lock().await;
        if inbox.tasks.background_busy(wait) {
            return true;
        }
        if let Some(state) = inbox.tasks.session_state() {
            return matches!(
                state,
                SessionStateKind::Running | SessionStateKind::RequiresAction
            );
        }
        drop(inbox);
        let init = self.client.initialize_response();
        init.get("resumes_deferred_tool") == Some(&Value::Bool(true))
            || matches!(
                init.get("session_state").and_then(Value::as_str),
                Some("running" | "requires_action")
            )
    }

    fn expecting_output(&self) -> bool {
        self.client.unanswered_prompts() > 0
            || self.turn_open
            || self.bg_busy
            || self.queued_turns > 0
            || (self.waits_without_prompt
                && !self.saw_result
                && self.session_state != Some(SessionStateKind::Idle))
    }

    fn can_close(&self) -> bool {
        self.input.is_none()
            && self.client.unanswered_prompts() == 0
            && !self.awaiting_agent_follow_up
            && !self.turn_open
            && !self.bg_busy
            && self.queued_turns == 0
            && (self.started
                || !self.waits_without_prompt
                || self.saw_result
                || self.session_state == Some(SessionStateKind::Idle))
    }

    fn arm_idle_deadline(&self, deadline: &mut Option<Instant>) {
        if deadline.is_none()
            && let Some(timeout) = self.client.0.idle_timeout
        {
            *deadline = Instant::now().checked_add(timeout);
        }
    }

    async fn next(&mut self) -> Result<Option<Message>> {
        let mut idle_deadline = None;
        loop {
            if self.closing {
                // EOF can still flush mirror diagnostics or a final CLI error.
                return self.client.next_message().await.transpose();
            }
            let wait = self.effective_wait();

            let item = if self.input.is_some() {
                enum Step {
                    Notify,
                    Send(Result<UserMessage>),
                    InputClosed,
                    Item(Box<ObservedOutput>),
                    Eof,
                }
                let step = {
                    let notified = self.client.0.response_notify.notified();
                    tokio::pin!(notified);
                    // Register before inspecting the ledger so a concurrent
                    // send_message() or interrupt() cannot slip past without waking us.
                    notified.as_mut().enable();

                    if self.expecting_output() {
                        self.arm_idle_deadline(&mut idle_deadline);
                    } else {
                        idle_deadline = None;
                    }
                    let can_send = self.client.unanswered_prompts() < MAX_PENDING_PROMPTS
                        && idle_deadline.is_none_or(|until| Instant::now() < until);
                    let input = self.input.as_mut().expect("checked input");
                    let client = &self.client;
                    tokio::select! {
                        _ = &mut notified => Step::Notify,
                        item = input.next(), if can_send => match item {
                            Some(item) => Step::Send(item),
                            None => Step::InputClosed,
                        },
                        received = client.next_observed_until(wait, idle_deadline) => match received? {
                            Some(item) => Step::Item(Box::new(item)),
                            None => Step::Eof,
                        },
                    }
                };
                match step {
                    Step::Notify => continue,
                    Step::Send(item) => {
                        self.send(item?).await?;
                        continue;
                    }
                    Step::InputClosed => {
                        self.input = None;
                        if !self.started {
                            if self.cli_has_run_under_way(wait).await {
                                self.waits_without_prompt = true;
                            } else {
                                self.client.control().transport.begin_close();
                                self.closing = true;
                            }
                        } else if self.can_close() {
                            self.client.control().transport.begin_close();
                            self.closing = true;
                        }
                        continue;
                    }
                    Step::Item(item) => {
                        idle_deadline = None;
                        *item
                    }
                    Step::Eof => {
                        if self.expecting_output() {
                            return Err(Error::MissingResult);
                        }
                        return Ok(None);
                    }
                }
            } else {
                self.arm_idle_deadline(&mut idle_deadline);
                let read = self.client.next_observed_until(wait, idle_deadline);
                let next = if self.client.unanswered_prompts() == 0 {
                    let Some(next) = self
                        .clock
                        .read_query(self.client.control(), self.turn_open, read)
                        .await?
                    else {
                        // No further input or outstanding prompt. Drain any
                        // final frames and propagate errors during shutdown.
                        self.client.control().transport.begin_close();
                        self.closing = true;
                        continue;
                    };
                    next
                } else {
                    read.await?
                };
                match next {
                    Some(item) => {
                        idle_deadline = None;
                        item
                    }
                    None => {
                        if self.client.unanswered_prompts() == 0
                            && !self.turn_open
                            && self.queued_turns == 0
                            && (self.saw_result || !self.started)
                        {
                            return Ok(None);
                        }
                        return Err(Error::MissingResult);
                    }
                }
            };

            self.bg_busy = item.bg_busy;
            self.session_state = item.session_state;
            if item.effect.is_result {
                self.saw_result = true;
                // Older peers report idle at every turn or not at all. A
                // terminal agent event can still wake the parent for a turn.
                self.awaiting_agent_follow_up = wait != Wait::FirstResult && item.agents_running;
                self.turn_open = false;
                self.queued_turns = item.effect.queued_turns;
            } else if item.effect.starts_main_turn {
                self.turn_open = true;
            } else if item.effect.session_state_changed
                && self.session_state == Some(SessionStateKind::Idle)
            {
                if !item.agents_running {
                    self.awaiting_agent_follow_up = false;
                }
                self.queued_turns = 0;
            }
            if self.saw_result && wait != Wait::FirstResult {
                self.clock.observe(&item, self.turn_open);
            }

            if self.can_close() {
                self.client.control().transport.begin_close();
                self.closing = true;
            }
            if !item.output.hidden {
                return Ok(Some(item.output.message));
            }
        }
    }
}

/// Run a prompt or a stream of prompts on a dedicated connection. Read to
/// EOF to observe shutdown errors. Dropping the stream cancels the query.
pub async fn query(
    prompt: impl Into<QueryInput>,
    options: ClaudeOptions,
) -> Result<MessageStream<'static>> {
    prewarm(options).await?.query(prompt).await
}

/// Shorthand for calling query with QueryInput::stream.
pub async fn query_stream<T: Into<UserMessage>>(
    prompts: impl Stream<Item = T> + Send + 'static,
    options: ClaudeOptions,
) -> Result<MessageStream<'static>> {
    query(QueryInput::stream(prompts), options).await
}

/// Open an interactive stream. Send further prompts with `send_message` or
/// `send_user_message` and call [`ControlledQuery::close`] after the final turn.
pub async fn query_controlled(
    prompt: impl Into<QueryInput>,
    options: ClaudeOptions,
) -> Result<ControlledQuery> {
    prewarm(options).await?.query_controlled(prompt).await
}
