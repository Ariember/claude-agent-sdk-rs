use std::{collections::VecDeque, sync::Arc, time::Duration};

use futures_util::{
    Stream, StreamExt,
    stream::{self, BoxStream},
};
use serde_json::Value;
use tokio::sync::{Mutex, mpsc};

use crate::{
    ClaudeOptions, Error, Message, PermissionMode, Result, UserContent, UserMessage,
    UserMessageBody,
    control::{Control, Request},
    error::deadline,
    tasks::Output,
};

/// A sendable, unpin stream. Use `futures_util::StreamExt::next` to poll it.
pub type MessageStream<'a> = BoxStream<'a, Result<Message>>;

struct Inbox {
    messages: mpsc::Receiver<Output>,
    ended: bool,
}

struct Session {
    control: Control,
    inbox: Mutex<Inbox>,
    init: Value,
    idle_timeout: Option<Duration>,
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
        let (control, messages, init) = Control::connect(options).await?;
        Ok(Self(Arc::new(Session {
            control,
            inbox: Mutex::new(Inbox {
                messages,
                ended: false,
            }),
            init,
            idle_timeout,
        })))
    }

    /// Raw initialization metadata, including CLI capabilities. May include account data.
    pub fn initialize_response(&self) -> &Value {
        &self.0.init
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
    pub async fn send_user_message(&self, mut message: UserMessage) -> Result<()> {
        stamp(&mut message);
        self.0.control.send_user(message).await
    }

    /// Receive the next application frame. EOF yields the process error once
    /// (if any), then None. Waiting for an idle session has no implicit timeout.
    pub async fn next_message(&self) -> Option<Result<Message>> {
        loop {
            let output = match self.next_output().await? {
                Ok(output) => output,
                Err(err) => return Some(Err(err)),
            };
            if !output.hidden {
                return Some(Ok(output.message));
            }
        }
    }

    async fn next_output(&self) -> Option<Result<Output>> {
        let mut inbox = self.0.inbox.lock().await;
        if inbox.ended {
            return None;
        }
        if let Some(message) = inbox.messages.recv().await {
            return Some(Ok(message));
        }
        let exit = self.0.control.transport.finished().await;
        inbox.ended = true;
        exit.err().map(Err)
    }

    /// Read continuously across turns until the connection closes.
    pub fn receive_messages(&self) -> MessageStream<'_> {
        stream::unfold(self, |client| async move {
            client.next_message().await.map(|item| (item, client))
        })
        .boxed()
    }

    async fn turn_item(&self) -> Result<Output> {
        let read = async {
            self.next_output()
                .await
                .unwrap_or(Err(Error::MissingResult))
        };
        match self.0.idle_timeout {
            Some(timeout) => deadline("receive_response", timeout, read).await,
            None => read.await,
        }
    }

    /// Read one response, including any requested background follow-up turns.
    pub fn receive_response(&self) -> MessageStream<'_> {
        stream::try_unfold(Some(self), |state| async move {
            let Some(client) = state else { return Ok(None) };
            let output = client.turn_item().await?;
            if output.hidden {
                return Ok(None);
            }
            Ok(Some((output.message, (!output.complete).then_some(client))))
        })
        .boxed()
    }

    /// Ask the running turn to stop. The turn's final messages remain in the inbox.
    pub async fn interrupt(&self) -> Result<()> {
        self.0.control.request(Request::Interrupt).await?;
        Ok(())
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
            pending: VecDeque::new(),
            started: false,
            complete: false,
            closing: false,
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
    pending: VecDeque<String>,
    started: bool,
    complete: bool,
    closing: bool,
}

impl Query {
    async fn send(&mut self, mut message: UserMessage) -> Result<()> {
        let id = stamp(&mut message);
        if self.pending.contains(&id) {
            return Err(Error::InvalidOption("duplicate pending user message UUID"));
        }
        self.client.control().send_user(message).await?;
        self.started = true;
        self.pending.push_back(id);
        self.complete = false;
        Ok(())
    }

    fn account(&mut self, message: &Message) {
        let Message::Result(result) = message else {
            return;
        };
        let fields = &result.extra;
        // A CLI may combine several prompts in a single turn. Follow-up
        // results originating from tasks do not acknowledge another prompt.
        if let Some(ids) = fields.get("user_message_uuids").and_then(Value::as_array) {
            self.pending.retain(|id| !ids.iter().any(|sent| sent == id));
        } else if let Some(id) = fields.get("user_message_uuid").and_then(Value::as_str) {
            self.pending.retain(|pending| pending != id);
        } else if fields
            .get("origin")
            .and_then(|o| o["kind"].as_str())
            .is_none_or(|kind| kind == "human")
        {
            self.pending.pop_front();
        }
    }

    async fn next(&mut self) -> Result<Option<Message>> {
        loop {
            if self.closing {
                self.client.close().await?;
                return Ok(None);
            }
            let output = if let Some(input) = &mut self.input {
                tokio::select! {
                    item = input.next(), if self.pending.len() < MAX_PENDING_PROMPTS => {
                        match item {
                            Some(item) => self.send(item?).await?,
                            None => {
                                self.input = None;
                                if !self.started {
                                    return Err(Error::InvalidOption("empty query input stream"));
                                }
                                if self.complete && self.pending.is_empty() {
                                    self.closing = true;
                                }
                            }
                        }
                        continue;
                    }
                    output = self.client.turn_item(), if self.started && (!self.complete || !self.pending.is_empty()) => output?,
                }
            } else {
                self.client.turn_item().await?
            };
            self.account(&output.message);
            self.complete = output.complete;
            if self.complete && self.pending.is_empty() && self.input.is_none() {
                self.client.control().transport.begin_close();
                self.closing = true;
            }
            if !output.hidden {
                return Ok(Some(output.message));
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
