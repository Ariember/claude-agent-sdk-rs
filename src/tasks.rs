//! Track background task snapshots, session state, and prompt turn accounting.
use std::collections::{HashSet, VecDeque};

use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::sync::watch;

use crate::{Error, Message, Result, ResultMessage, options::Wait};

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

fn is_agent_type(task_type: Option<&str>) -> bool {
    matches!(task_type, Some("local_agent" | "local_workflow") | None)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionStateKind {
    Idle,
    Running,
    RequiresAction,
}

fn parse_session_state(state: Option<&str>) -> Option<SessionStateKind> {
    match state? {
        "idle" => Some(SessionStateKind::Idle),
        "running" => Some(SessionStateKind::Running),
        "requires_action" => Some(SessionStateKind::RequiresAction),
        _ => Some(SessionStateKind::Running),
    }
}

pub(crate) fn is_host_only_session_state(message: &Message) -> bool {
    matches!(
        message,
        Message::System(event)
            if event.subtype == "session_state_changed"
                && event.extra.get("sdk_host_only") == Some(&Value::Bool(true))
    )
}

pub(crate) fn is_idle_state(message: &Message) -> bool {
    matches!(
        message,
        Message::System(event)
            if event.subtype == "session_state_changed"
                && event.extra.get("state").and_then(Value::as_str) == Some("idle")
    )
}

fn result_prompt_uuids(result: &ResultMessage) -> Option<Vec<&str>> {
    if let Some(ids) = &result.user_message_uuids {
        return Some(ids.iter().map(String::as_str).collect());
    }
    if let Some(id) = result
        .extra
        .get("user_message_uuid")
        .and_then(Value::as_str)
    {
        return Some(vec![id]);
    }
    None
}

fn is_prompted_result(result: &ResultMessage) -> bool {
    result
        .extra
        .get("origin")
        .and_then(|origin| origin.get("kind"))
        .and_then(Value::as_str)
        .is_none_or(|kind| kind == "human")
}

fn queued_turn_count(result: &ResultMessage) -> u64 {
    result
        .extra
        .get("queued_turn_count")
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

fn command_lifecycle(message: &Message) -> Option<(&str, &str)> {
    let Message::Unknown(value) = message else {
        return None;
    };
    if value.get("type").and_then(Value::as_str) != Some("command_lifecycle") {
        return None;
    }
    let id = value.get("command_uuid").and_then(Value::as_str)?;
    let state = value.get("state").and_then(Value::as_str)?;
    Some((id, state))
}

pub(crate) struct Output {
    pub message: Message,
    pub hidden: bool,
}

/// Wire-order tracker maintained by the router. Keeps the official
/// `background_tasks_changed` snapshot separate from foreground task lifecycle
/// frames so foreground `task_started` events do not pollute `list_background_tasks`.
pub(crate) struct TaskTracker {
    snapshot: watch::Sender<Vec<BackgroundTask>>,
}

impl TaskTracker {
    pub fn new() -> (Self, watch::Receiver<Vec<BackgroundTask>>) {
        let (snapshot, rx) = watch::channel(Vec::new());
        (Self { snapshot }, rx)
    }

    pub fn track(&mut self, message: Message) -> Result<Output> {
        let hidden = is_host_only_session_state(&message);
        if let Message::System(event) = &message {
            let fields = &event.extra;
            match event.subtype.as_str() {
                "background_tasks_changed" => {
                    let tasks: Vec<BackgroundTask> =
                        serde_json::from_value(fields.get("tasks").cloned().unwrap_or(Value::Null))
                            .map_err(|_| Error::Protocol("invalid background task snapshot"))?;
                    self.snapshot.send_replace(tasks);
                }
                "task_started" => {
                    // Validate payload without writing into the background snapshot.
                    let _: BackgroundTask = serde_json::from_value(Value::Object(fields.clone()))
                        .map_err(|_| Error::Protocol("invalid task_started"))?;
                }
                _ => {}
            }
        }
        Ok(Output { message, hidden })
    }
}

struct PendingPrompt {
    uuid: String,
    finished: bool,
}

/// Tracks outgoing user prompts and matches them against consumed results and
/// `command_lifecycle` frames.
#[derive(Default)]
pub(crate) struct PromptLedger {
    pending: VecDeque<PendingPrompt>,
    prompts_written: u64,
    written_at_last_answer: u64,
    results_list_prompts: bool,
}

impl PromptLedger {
    pub fn record(&mut self, uuid: String) {
        self.pending.push_back(PendingPrompt {
            uuid,
            finished: false,
        });
        self.prompts_written += 1;
    }

    pub fn unrecord(&mut self, uuid: &str) {
        if let Some(pos) = self.pending.iter().rposition(|p| p.uuid == uuid) {
            self.pending.remove(pos);
            self.prompts_written = self.prompts_written.saturating_sub(1);
        }
    }

    pub fn contains(&self, uuid: &str) -> bool {
        self.pending.iter().any(|p| p.uuid == uuid)
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn account_result(&mut self, result: &ResultMessage) -> bool {
        let answered = if let Some(ids) = result_prompt_uuids(result) {
            self.results_list_prompts = true;
            let before = self.pending.len();
            self.pending
                .retain(|entry| !ids.iter().any(|id| *id == entry.uuid));
            self.pending.len() < before
        } else if self.results_list_prompts {
            false
        } else {
            let prompted = is_prompted_result(result);
            if prompted {
                self.pending.pop_front();
            }
            prompted
        };
        if answered {
            self.written_at_last_answer = self.prompts_written;
        }
        self.drop_finished();
        answered
    }

    pub fn on_command_lifecycle(&mut self, uuid: &str, state: &str) {
        match state {
            "discarded" | "cancelled" => {
                self.pending.retain(|entry| entry.uuid != uuid);
            }
            "completed" => {
                for entry in &mut self.pending {
                    if entry.uuid == uuid {
                        entry.finished = true;
                    }
                }
            }
            _ => {}
        }
    }

    pub fn on_idle(&mut self) {
        self.drop_finished();
        if !self.results_list_prompts && self.prompts_written == self.written_at_last_answer {
            self.pending.clear();
        }
    }

    fn drop_finished(&mut self) {
        self.pending.retain(|entry| !entry.finished);
    }
}

#[derive(Default)]
pub(crate) struct FrameEffect {
    pub is_result: bool,
    pub result_answered: bool,
    pub queued_turns: u64,
    pub starts_main_turn: bool,
    pub session_state_changed: bool,
    pub task_settled: bool,
    pub prompt_lifecycle: bool,
}

/// Consumer-side task and session state updated strictly as frames are pulled
/// from the inbox so turn boundaries stay aligned with consumer progress.
#[derive(Default)]
pub(crate) struct TaskState {
    active_agents: HashSet<String>,
    active_all: HashSet<String>,
    bg_snapshot_ids: HashSet<String>,
    bg_agent_ids: HashSet<String>,
    session_state: Option<SessionStateKind>,
}

impl TaskState {
    pub fn session_state(&self) -> Option<SessionStateKind> {
        self.session_state
    }

    pub fn observe(&mut self, message: &Message, ledger: &mut PromptLedger) -> FrameEffect {
        let mut effect = FrameEffect::default();
        match message {
            Message::System(event) => {
                let fields = &event.extra;
                match event.subtype.as_str() {
                    "init" => effect.starts_main_turn = true,
                    "session_state_changed" => {
                        self.session_state =
                            parse_session_state(fields.get("state").and_then(Value::as_str));
                        if self.session_state == Some(SessionStateKind::Idle) {
                            ledger.on_idle();
                        }
                        effect.session_state_changed = true;
                    }
                    "background_tasks_changed" => {
                        self.bg_snapshot_ids.clear();
                        self.bg_agent_ids.clear();
                        if let Some(tasks) = fields.get("tasks").and_then(Value::as_array) {
                            for task in tasks {
                                if task.get("ambient") != Some(&Value::Bool(true))
                                    && let Some(id) = task.get("task_id").and_then(Value::as_str)
                                    && !id.trim().is_empty()
                                {
                                    self.bg_snapshot_ids.insert(id.to_owned());
                                    if is_agent_type(task.get("task_type").and_then(Value::as_str))
                                    {
                                        self.bg_agent_ids.insert(id.to_owned());
                                    }
                                }
                            }
                        }
                        effect.task_settled = true;
                    }
                    "task_started" => {
                        if let Some(id) = event.task_id() {
                            self.active_all.insert(id.to_owned());
                            if is_agent_type(fields.get("task_type").and_then(Value::as_str)) {
                                self.active_agents.insert(id.to_owned());
                            }
                        }
                    }
                    "task_notification" | "task_updated" => {
                        let status = fields
                            .get("patch")
                            .and_then(|patch| patch.get("status"))
                            .and_then(Value::as_str);
                        if (event.subtype == "task_notification"
                            || matches!(
                                status,
                                Some("completed" | "failed" | "stopped" | "killed")
                            ))
                            && let Some(id) = event.task_id()
                        {
                            self.active_agents.remove(id);
                            self.active_all.remove(id);
                            self.bg_snapshot_ids.remove(id);
                            self.bg_agent_ids.remove(id);
                            effect.task_settled = true;
                        }
                    }
                    _ => {}
                }
            }
            Message::Assistant(m) if m.parent_tool_use_id.is_none() => {
                effect.starts_main_turn = true;
            }
            Message::StreamEvent(m) if m.parent_tool_use_id.is_none() => {
                effect.starts_main_turn = true;
            }
            Message::Result(result) => {
                effect.is_result = true;
                effect.result_answered = ledger.account_result(result);
                effect.queued_turns = queued_turn_count(result);
            }
            _ => {
                if let Some((uuid, state)) = command_lifecycle(message) {
                    ledger.on_command_lifecycle(uuid, state);
                    effect.prompt_lifecycle = true;
                }
            }
        }
        effect
    }

    pub fn background_busy(&self, wait: Wait) -> bool {
        let state_busy = matches!(
            self.session_state,
            Some(SessionStateKind::Running | SessionStateKind::RequiresAction)
        );
        match wait {
            Wait::FirstResult => false,
            Wait::Agents => {
                !self.active_agents.is_empty() || !self.bg_agent_ids.is_empty() || state_busy
            }
            Wait::All => {
                !self.active_all.is_empty() || !self.bg_snapshot_ids.is_empty() || state_busy
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn background_snapshot_ignores_foreground_task_started_and_replaces_on_snapshot() {
        let (mut tracker, tasks) = TaskTracker::new();
        tracker
            .track(
                Message::try_from(json!({
                    "type": "system",
                    "subtype": "background_tasks_changed",
                    "tasks": [{"task_id": "bg-1", "task_type": "local_bash"}]
                }))
                .unwrap(),
            )
            .unwrap();
        assert_eq!(tasks.borrow().len(), 1);
        assert_eq!(tasks.borrow()[0].task_id, "bg-1");

        // Foreground task_started must not appear in list_background_tasks.
        tracker
            .track(
                Message::try_from(json!({
                    "type": "system",
                    "subtype": "task_started",
                    "task_id": "fg-agent",
                    "task_type": "local_agent"
                }))
                .unwrap(),
            )
            .unwrap();
        assert_eq!(tasks.borrow().len(), 1);
        assert_eq!(tasks.borrow()[0].task_id, "bg-1");

        // Terminal task events do not mutate the level snapshot; replacement does.
        tracker
            .track(
                Message::try_from(json!({
                    "type": "system",
                    "subtype": "task_notification",
                    "task_id": "bg-1",
                    "status": "completed"
                }))
                .unwrap(),
            )
            .unwrap();
        assert_eq!(tasks.borrow().len(), 1);

        tracker
            .track(
                Message::try_from(json!({
                    "type": "system",
                    "subtype": "background_tasks_changed",
                    "tasks": []
                }))
                .unwrap(),
            )
            .unwrap();
        assert!(tasks.borrow().is_empty());
    }

    #[test]
    fn consumer_task_state_separates_agents_shells_and_session_state() {
        let mut state = TaskState::default();
        let mut ledger = PromptLedger::default();

        for frame in [
            json!({"type":"system","subtype":"task_started","task_id":"agent","task_type":"local_agent"}),
            json!({"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"shell","task_type":"local_bash"}]}),
            json!({"type":"system","subtype":"session_state_changed","state":"running","sdk_host_only":true}),
        ] {
            state.observe(&Message::try_from(frame).unwrap(), &mut ledger);
        }
        assert!(state.background_busy(Wait::Agents));
        assert!(state.background_busy(Wait::All));
        assert!(!state.background_busy(Wait::FirstResult));

        state.observe(
            &Message::try_from(json!({"type":"system","subtype":"task_notification","task_id":"agent","status":"completed"})).unwrap(),
            &mut ledger,
        );
        // Still running according to session_state_changed.
        assert!(state.background_busy(Wait::Agents));

        state.observe(
            &Message::try_from(json!({"type":"system","subtype":"session_state_changed","state":"idle","sdk_host_only":true})).unwrap(),
            &mut ledger,
        );
        assert!(!state.background_busy(Wait::Agents));
        // Background shell still holds Wait::All until settled.
        assert!(state.background_busy(Wait::All));

        state.observe(
            &Message::try_from(json!({"type":"system","subtype":"task_updated","task_id":"shell","patch":{"status":"completed"}})).unwrap(),
            &mut ledger,
        );
        assert!(!state.background_busy(Wait::All));

        // Restored sessions can report an agent without its task_started frame.
        for (tasks, busy) in [
            (json!([{"task_id":"agent","task_type":"local_agent"}]), true),
            (json!([]), false),
        ] {
            state.observe(
                &Message::try_from(
                    json!({"type":"system","subtype":"background_tasks_changed","tasks":tasks}),
                )
                .unwrap(),
                &mut ledger,
            );
            assert_eq!(state.background_busy(Wait::Agents), busy);
        }
    }

    #[test]
    fn prompt_ledger_handles_discarded_completed_and_follow_up_results() {
        let mut ledger = PromptLedger::default();
        ledger.record("a".into());
        ledger.record("b".into());
        ledger.on_command_lifecycle("b", "discarded");
        assert_eq!(ledger.len(), 1);
        assert!(ledger.contains("a"));

        let res_a = ResultMessage {
            subtype: "success".into(),
            is_error: false,
            session_id: "s".into(),
            duration_ms: None,
            duration_api_ms: None,
            num_turns: None,
            total_cost_usd: None,
            usage: None,
            result: None,
            errors: None,
            structured_output: None,
            model_usage: None,
            uuid: None,
            user_message_uuids: Some(vec!["a".into()]),
            extra: Map::new(),
        };
        assert!(ledger.account_result(&res_a));
        assert_eq!(ledger.len(), 0);

        // Once results list prompts, a follow-up result naming none does not consume a new prompt.
        ledger.record("c".into());
        let follow_up = ResultMessage {
            user_message_uuids: None,
            ..res_a
        };
        assert!(!ledger.account_result(&follow_up));
        assert_eq!(ledger.len(), 1);
        assert!(ledger.contains("c"));

        // Completed lifecycle stays until next result or idle.
        ledger.on_command_lifecycle("c", "completed");
        assert_eq!(ledger.len(), 1);
        ledger.on_idle();
        assert_eq!(ledger.len(), 0);
    }
}
