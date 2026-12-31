use std::{sync::Arc, time::Duration};

use futures_util::{
    StreamExt,
    stream::{self, BoxStream},
};
use serde_json::Value;
use tokio::sync::{Mutex, mpsc};

use crate::{
    ClaudeOptions, Error, Message, PermissionMode, Result, UserContent,
    control::{Control, Request},
    error::deadline,
};

/// A sendable, unpin stream. Use `futures_util::StreamExt::next` to poll it.
pub type MessageStream<'a> = BoxStream<'a, Result<Message>>;

struct Inbox {
    messages: mpsc::Receiver<Message>,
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

    /// OS process ID at spawn time. The OS can reuse it after exit.
    pub fn process_id(&self) -> u32 {
        self.0.control.transport.pid
    }

    /// Send one prompt or a vector of content blocks. Resolves when stdin is flushed.
    pub async fn send_message(&self, content: impl Into<UserContent>) -> Result<()> {
        self.0.control.send_user(content.into(), "default").await
    }

    /// Receive the next application frame. EOF yields the process error once
    /// (if any), then None. Waiting for an idle session has no implicit timeout.
    pub async fn next_message(&self) -> Option<Result<Message>> {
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

    async fn turn_item(&self) -> Result<Message> {
        let read = async {
            self.next_message()
                .await
                .unwrap_or(Err(Error::MissingResult))
        };
        match self.0.idle_timeout {
            Some(timeout) => deadline("receive_response", timeout, read).await,
            None => read.await,
        }
    }

    /// Read through the next result, inclusive. A CLI-reported turn failure is
    /// a Result message with is_error set.
    pub fn receive_response(&self) -> MessageStream<'_> {
        stream::unfold(Some(self), |state| async move {
            let client = state?;
            let item = client.turn_item().await;
            let more = matches!(&item, Ok(message) if !message.is_result());
            Some((item, more.then_some(client)))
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

enum QueryState {
    Reading(ClaudeClient),
    Closing(ClaudeClient),
}

/// Run a single turn in a dedicated process. The stream owns the client.
/// It starts shutdown on the first result and reports any exit error on the
/// following poll. Dropping an unfinished stream also releases the child.
pub async fn query(
    prompt: impl Into<UserContent>,
    options: ClaudeOptions,
) -> Result<MessageStream<'static>> {
    let client = ClaudeClient::connect(options).await?;
    client.send_message(prompt).await?;
    Ok(
        stream::try_unfold(QueryState::Reading(client), |state| async move {
            match state {
                QueryState::Reading(client) => {
                    let message = client.turn_item().await?;
                    let next = if message.is_result() {
                        client.0.control.transport.begin_close();
                        QueryState::Closing(client)
                    } else {
                        QueryState::Reading(client)
                    };
                    Ok(Some((message, next)))
                }
                QueryState::Closing(client) => {
                    client.close().await?;
                    Ok(None)
                }
            }
        })
        .boxed(),
    )
}
