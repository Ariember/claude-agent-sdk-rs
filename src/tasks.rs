//! Compute response boundaries in wire order. The latest task snapshot may
//! already be several frames ahead of a slow consumer.
use std::collections::HashSet;

use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::sync::watch;

use crate::{Error, Message, Result, options::Wait};

/// A task currently reported by the CLI. Descriptions can contain prompt data.
#[derive(Clone, Deserialize)]
pub struct BackgroundTask {
    pub task_id: String,
    pub task_type: Option<String>,
    pub description: Option<String>,
    pub run_id: Option<String>,
    pub subagent_type: Option<String>,
    pub parent_task_id: Option<String>,
    pub ambient: Option<bool>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl BackgroundTask {
    fn agent(&self) -> bool {
        matches!(
            self.task_type.as_deref(),
            Some("local_agent" | "local_workflow") | None
        )
    }
}

pub(crate) struct Output {
    pub message: Message,
    pub complete: bool,
    pub hidden: bool,
}

pub(crate) struct TaskTracker {
    wait: Wait,
    active: HashSet<String>,
    snapshot: watch::Sender<Vec<BackgroundTask>>,
    idle: Option<bool>,
    after_result: bool,
}

impl TaskTracker {
    pub fn new(wait: Wait) -> (Self, watch::Receiver<Vec<BackgroundTask>>) {
        let (snapshot, rx) = watch::channel(Vec::new());
        (
            Self {
                wait,
                active: HashSet::new(),
                snapshot,
                idle: None,
                after_result: false,
            },
            rx,
        )
    }

    fn add(&mut self, task: &BackgroundTask) {
        if self.wait == Wait::All || (self.wait == Wait::Agents && task.agent()) {
            self.active.insert(task.task_id.clone());
        }
    }

    pub fn track(&mut self, message: Message) -> Result<Output> {
        let mut hidden = false;
        match &message {
            Message::System(event) => {
                let fields = &event.extra;
                match event.subtype.as_str() {
                    "init" => self.after_result = false,
                    "session_state_changed" => {
                        hidden = fields.get("sdk_host_only") == Some(&Value::Bool(true));
                        self.idle = fields
                            .get("state")
                            .and_then(Value::as_str)
                            .map(|s| s == "idle");
                    }
                    "background_tasks_changed" => {
                        let tasks: Vec<BackgroundTask> = serde_json::from_value(
                            fields.get("tasks").cloned().unwrap_or(Value::Null),
                        )
                        .map_err(|_| Error::Protocol("invalid background task snapshot"))?;
                        // A newly started foreground agent may not be in the
                        // snapshot yet. Only terminal events settle its start.
                        self.snapshot.send_replace(tasks);
                    }
                    "task_started" => {
                        let task: BackgroundTask =
                            serde_json::from_value(Value::Object(fields.clone()))
                                .map_err(|_| Error::Protocol("invalid task_started"))?;
                        self.add(&task);
                        self.snapshot.send_modify(|tasks| {
                            tasks.retain(|t| t.task_id != task.task_id);
                            tasks.push(task);
                        });
                    }
                    "task_notification" | "task_updated" => {
                        let status = fields.get("patch").and_then(|p| p["status"].as_str());
                        if (event.subtype == "task_notification"
                            || matches!(
                                status,
                                Some("completed" | "failed" | "stopped" | "killed")
                            ))
                            && let Some(id) = event.task_id()
                        {
                            self.active.remove(id);
                            self.snapshot
                                .send_modify(|tasks| tasks.retain(|t| t.task_id != id));
                        }
                    }
                    _ => {}
                }
            }
            Message::Assistant(m) if m.parent_tool_use_id.is_none() => self.after_result = false,
            Message::StreamEvent(m) if m.parent_tool_use_id.is_none() => self.after_result = false,
            Message::Result(_) => self.after_result = true,
            _ => {}
        }
        let complete = self.after_result
            && (self.wait == Wait::FirstResult
                || (self.idle != Some(false)
                    && self.active.is_empty()
                    && !self
                        .snapshot
                        .borrow()
                        .iter()
                        .any(|t| self.wait == Wait::All || t.agent())));
        if complete {
            self.after_result = false;
        }
        Ok(Output {
            message,
            complete,
            hidden,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn complete(tracker: &mut TaskTracker, value: Value) -> bool {
        tracker
            .track(Message::try_from(value).unwrap())
            .unwrap()
            .complete
    }

    #[test]
    fn all_tasks_hold_the_response_until_the_last_terminal_patch() {
        let (mut tracker, tasks) = TaskTracker::new(Wait::All);
        for id in ["one", "two"] {
            assert!(!complete(
                &mut tracker,
                json!({"type":"system","subtype":"task_started","task_id":id,"task_type":"local_bash"})
            ));
        }
        assert_eq!(tasks.borrow().len(), 2);
        assert!(!complete(
            &mut tracker,
            json!({"type":"result","subtype":"success","is_error":false,"session_id":"s"})
        ));
        assert!(!complete(
            &mut tracker,
            json!({"type":"system","subtype":"task_notification","task_id":"two","status":"failed"})
        ));
        assert_eq!(tasks.borrow()[0].task_id, "one");
        assert!(complete(
            &mut tracker,
            json!({"type":"system","subtype":"task_updated","task_id":"one","patch":{"status":"completed"}})
        ));
        assert!(tasks.borrow().is_empty());
    }

    #[test]
    fn snapshots_do_not_erase_running_agents_or_force_waiting_for_shells() {
        let (mut tracker, tasks) = TaskTracker::new(Wait::Agents);
        for item in [
            json!({"type":"system","subtype":"task_started","task_id":"agent","task_type":"local_agent"}),
            json!({"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"shell","task_type":"local_bash"}]}),
            json!({"type":"system","subtype":"session_state_changed","state":"running"}),
            json!({"type":"result","subtype":"success","is_error":false,"session_id":"s"}),
            json!({"type":"system","subtype":"task_notification","task_id":"agent","status":"completed"}),
        ] {
            assert!(!complete(&mut tracker, item));
        }
        assert_eq!(tasks.borrow()[0].task_id, "shell");
        let end = tracker.track(Message::try_from(json!({"type":"system","subtype":"session_state_changed","state":"idle","sdk_host_only":true})).unwrap()).unwrap();
        assert!(end.hidden && end.complete);
    }
}
