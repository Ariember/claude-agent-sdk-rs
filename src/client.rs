mod spare;
pub use spare::{ClaimOptions, SpareProcess, prewarm_spare};

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use futures_util::{
    Stream, StreamExt,
    stream::{self, BoxStream},
};
use serde_json::Value;
use tokio::sync::{Mutex, Notify, mpsc};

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
    prompt_notify: Notify,
    init: Value,
    wait: Wait,
    idle_timeout: Option<Duration>,
}

struct ObservedOutput {
    output: Output,
    effect: FrameEffect,
    bg_busy: bool,
    unanswered: usize,
    session_state: Option<SessionStateKind>,
}

enum NextOrPrompt {
    PromptArrived,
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
    pub async fn connect(options: ClaudeOptions) -> Result<Self> {
        let idle_timeout = options.idle_timeout;
        let wait = options.wait;
        let (control, messages, init) = Control::connect(options).await?;
        Ok(Self(Arc::new(Session {
            control,
            inbox: Mutex::new(Inbox {
                messages,
                buffered: VecDeque::new(),
                tasks: TaskState::default(),
                ended: false,
            }),
            ledger: StdMutex::new(PromptLedger::default()),
            prompt_notify: Notify::new(),
            init,
            wait,
            idle_timeout,
        })))
    }

    /// Raw initialization metadata, including CLI capabilities. May include account data.
    pub fn initialize_response(&self) -> &Value {
        &self.0.init
    }

    /// Refresh capabilities and redispatch pending approvals after a transport gap.
    /// The original initialize_response remains the startup snapshot.
    pub async fn reinitialize(&self) -> Result<Value> {
        self.control().initialize(false).await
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
            let mut ledger = self.0.ledger.lock().expect("prompt ledger poisoned");
            if reject_duplicate && ledger.contains(&id) {
                return Err(Error::InvalidOption("duplicate pending user message UUID"));
            }
            ledger.record(id.clone());
        }
        // Wake any active receive_response() waiting between turns before the
        // peer can receive this prompt and emit its init frame.
        self.0.prompt_notify.notify_waiters();
        if let Err(err) = self.0.control.send_user(message).await {
            self.0
                .ledger
                .lock()
                .expect("prompt ledger poisoned")
                .unrecord(&id);
            return Err(err);
        }
        Ok(())
    }

    fn unanswered_prompts(&self) -> usize {
        self.0.ledger.lock().expect("prompt ledger poisoned").len()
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
            let mut ledger = self.0.ledger.lock().expect("prompt ledger poisoned");
            let effect = inbox.tasks.observe(&output.message, &mut ledger);
            let unanswered = ledger.len();
            drop(ledger);
            let bg_busy = inbox.tasks.background_busy(wait);
            let session_state = inbox.tasks.session_state();
            return Some(Ok(ObservedOutput {
                output,
                effect,
                bg_busy,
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

    async fn next_observed_with_timeout(&self, wait: Wait) -> Result<Option<ObservedOutput>> {
        let read = async {
            match self.next_observed(wait).await {
                Some(Ok(item)) => Ok(Some(item)),
                Some(Err(err)) => Err(err),
                None => Ok(None),
            }
        };
        match self.0.idle_timeout {
            Some(timeout) => deadline("receive_response", timeout, read).await,
            None => read.await,
        }
    }

    async fn next_observed_or_prompt(
        &self,
        wait: Wait,
        stop: impl Fn() -> bool,
    ) -> Result<NextOrPrompt> {
        let read = async {
            let mut inbox = self.0.inbox.lock().await;
            loop {
                let notified = self.0.prompt_notify.notified();
                tokio::pin!(notified);
                // Register before checking stop() so a concurrent send cannot miss wakeup.
                notified.as_mut().enable();
                if stop() {
                    return Ok(NextOrPrompt::PromptArrived);
                }
                tokio::select! {
                    biased;
                    _ = &mut notified => {
                        if stop() {
                            return Ok(NextOrPrompt::PromptArrived);
                        }
                    }
                    item = self.recv_observed(&mut inbox, wait) => {
                        return match item {
                            Some(Ok(item)) => Ok(NextOrPrompt::Item(Box::new(item))),
                            Some(Err(err)) => Err(err),
                            None => Ok(NextOrPrompt::Eof),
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
            done: false,
        };
        stream::try_unfold(state, |mut state| async move {
            Ok(state.next().await?.map(|message| (message, state)))
        })
        .boxed()
    }

    /// Ask the running turn to stop. The turn's final messages remain in the inbox.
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
        let reply = self
            .control()
            .request(Request::Interrupt { cancel_queued })
            .await?;
        if reply.is_null() || reply.as_object().is_some_and(|m| m.is_empty()) {
            return Ok(None);
        }
        serde_json::from_value(reply)
            .map(Some)
            .map_err(|_| Error::Protocol("invalid interrupt receipt"))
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

struct ResponseState<'a> {
    client: &'a ClaudeClient,
    waiting: bool,
    turn_open: bool,
    answered: bool,
    had_own_prompt: bool,
    done: bool,
}

impl ResponseState<'_> {
    fn later_prompt_pending(&self) -> bool {
        (self.answered || !self.had_own_prompt) && self.client.unanswered_prompts() > 0
    }

    async fn next(&mut self) -> Result<Option<Message>> {
        let wait = self.client.0.wait;
        loop {
            if self.done {
                return Ok(None);
            }
            if wait != Wait::FirstResult
                && self.waiting
                && !self.turn_open
                && self.later_prompt_pending()
            {
                self.done = true;
                return Ok(None);
            }

            let item = if wait != Wait::FirstResult && self.waiting && !self.turn_open {
                match self
                    .client
                    .next_observed_or_prompt(wait, || self.later_prompt_pending())
                    .await?
                {
                    NextOrPrompt::PromptArrived => {
                        self.done = true;
                        return Ok(None);
                    }
                    NextOrPrompt::Eof => {
                        self.done = true;
                        if self.answered || !self.had_own_prompt {
                            return Ok(None);
                        }
                        return Err(Error::MissingResult);
                    }
                    NextOrPrompt::Item(item) => *item,
                }
            } else {
                match self.client.next_observed_with_timeout(wait).await? {
                    Some(item) => item,
                    None => {
                        self.done = true;
                        return Err(Error::MissingResult);
                    }
                }
            };

            if wait == Wait::FirstResult {
                if item.effect.is_result {
                    self.done = true;
                }
                if !item.output.hidden {
                    return Ok(Some(item.output.message));
                }
                continue;
            }

            if item.effect.is_result {
                self.answered = self.answered || item.effect.result_answered;
                self.turn_open = false;
                let more_prompts = item.unanswered > 0 || item.effect.queued_turns > 0;
                if (self.answered && more_prompts) || (!item.bg_busy && !more_prompts) {
                    self.done = true;
                } else {
                    self.waiting = true;
                }
            } else if item.effect.starts_main_turn {
                if self.waiting {
                    self.turn_open = true;
                }
            } else if (item.effect.session_state_changed
                || item.effect.task_settled
                || item.effect.prompt_lifecycle)
                && self.waiting
                && !self.turn_open
                && !item.bg_busy
                && (self.answered || item.unanswered == 0)
            {
                self.done = true;
            }

            if !item.output.hidden {
                return Ok(Some(item.output.message));
            }
            if self.done {
                return Ok(None);
            }
        }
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
    pub fn process_id(&self) -> u32 {
        self.0.process_id()
    }

    pub fn into_client(self) -> ClaudeClient {
        self.0
    }

    pub async fn query(self, input: impl Into<QueryInput>) -> Result<MessageStream<'static>> {
        let mut state = Query {
            client: self.0,
            input: None,
            started: false,
            waits_without_prompt: false,
            saw_result: false,
            turn_open: false,
            bg_busy: false,
            queued_turns: 0,
            session_state: None,
            closing: false,
            drain_on_close: false,
        };
        match input.into() {
            QueryInput::Single(message) => state.send(message).await?,
            QueryInput::Stream(stream) => state.input = Some(stream),
        }
        Ok(stream::try_unfold(state, |mut state| async move {
            Ok(state.next().await?.map(|message| (message, state)))
        })
        .boxed())
    }
}

// One CLI result names at most 64 prompts, even if more are ready.
// Wait for acknowledgments before polling any further input.
const MAX_PENDING_PROMPTS: usize = 64;

struct Query {
    client: ClaudeClient,
    input: Option<BoxStream<'static, Result<UserMessage>>>,
    started: bool,
    waits_without_prompt: bool,
    saw_result: bool,
    turn_open: bool,
    bg_busy: bool,
    queued_turns: u64,
    session_state: Option<SessionStateKind>,
    closing: bool,
    drain_on_close: bool,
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
            && !self.turn_open
            && !self.bg_busy
            && self.queued_turns == 0
            && (self.started
                || !self.waits_without_prompt
                || self.saw_result
                || self.session_state == Some(SessionStateKind::Idle))
    }

    async fn read_next(
        client: &ClaudeClient,
        wait: Wait,
        with_timeout: bool,
    ) -> Result<Option<ObservedOutput>> {
        if with_timeout {
            client.next_observed_with_timeout(wait).await
        } else {
            match client.next_observed(wait).await {
                Some(Ok(item)) => Ok(Some(item)),
                Some(Err(err)) => Err(err),
                None => Ok(None),
            }
        }
    }

    async fn next(&mut self) -> Result<Option<Message>> {
        loop {
            if self.closing {
                self.client.close().await?;
                return Ok(None);
            }
            let wait = self.effective_wait();
            if self.drain_on_close {
                match self.client.next_observed(wait).await {
                    Some(Ok(item)) => {
                        if !item.output.hidden {
                            return Ok(Some(item.output.message));
                        }
                        continue;
                    }
                    Some(Err(err)) => return Err(err),
                    None => return Ok(None),
                }
            }

            let expecting = self.expecting_output();
            let item = if let Some(input) = &mut self.input {
                let can_send = self.client.unanswered_prompts() < MAX_PENDING_PROMPTS;
                tokio::select! {
                    item = input.next(), if can_send => {
                        match item {
                            Some(item) => self.send(item?).await?,
                            None => {
                                self.input = None;
                                if !self.started {
                                    if self.cli_has_run_under_way(wait).await {
                                        self.waits_without_prompt = true;
                                    } else {
                                        self.client.control().transport.begin_close();
                                        self.drain_on_close = true;
                                    }
                                } else if self.can_close() {
                                    self.client.control().transport.begin_close();
                                    self.closing = true;
                                }
                            }
                        }
                        continue;
                    }
                    received = Self::read_next(&self.client, wait, expecting) => match received? {
                        Some(item) => item,
                        None => {
                            if expecting {
                                return Err(Error::MissingResult);
                            }
                            return Ok(None);
                        }
                    },
                }
            } else {
                match Self::read_next(&self.client, wait, true).await? {
                    Some(item) => item,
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
                self.turn_open = false;
                self.queued_turns = item.effect.queued_turns;
            } else if item.effect.starts_main_turn {
                self.turn_open = true;
            } else if item.effect.session_state_changed
                && self.session_state == Some(SessionStateKind::Idle)
            {
                self.queued_turns = 0;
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
