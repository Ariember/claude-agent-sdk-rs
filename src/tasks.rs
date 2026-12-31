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
    matches!(task_type, Some("local_agent" | "local_workflow"))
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
        .origin
        .as_ref()
        .is_none_or(|origin| origin.kind == crate::MessageOriginKind::Human)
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

/// The reader and interrupt control reply can run in either order. Only an
/// idle consumed since the request, with no intervening answer or new input,
/// can finish that interrupted response.
#[derive(Clone, Copy, Default)]
pub(crate) struct InterruptPoint {
    prompts: u64,
    answers: u64,
    idles: u64,
}

struct Interrupted {
    point: InterruptPoint,
    prompts: HashSet<String>,
}

/// Tracks outgoing user prompts and matches them against consumed results and
/// `command_lifecycle` frames.
#[derive(Default)]
pub(crate) struct PromptLedger {
    pending: VecDeque<PendingPrompt>,
    progress: InterruptPoint,
    interrupted: Option<Interrupted>,
    interrupted_result: bool,
    // A late ack can outlive the response stream. Unlike its read boundary,
    // cleanup must survive a subsequent send until the inbox is polled again.
    retire_agents: bool,
    idle: bool,
    written_at_last_answer: u64,
    results_list_prompts: bool,
}

impl PromptLedger {
    pub fn record(&mut self, uuid: String) {
        self.finish_interrupt();
        self.interrupted_result = false;
        self.pending.push_back(PendingPrompt {
            uuid,
            finished: false,
        });
        self.progress.prompts += 1;
    }

    pub fn unrecord(&mut self, uuid: &str) {
        if let Some(pos) = self.pending.iter().rposition(|p| p.uuid == uuid) {
            self.pending.remove(pos);
            self.progress.prompts = self.progress.prompts.saturating_sub(1);
        }
    }

    pub fn contains(&self, uuid: &str) -> bool {
        self.pending.iter().any(|p| p.uuid == uuid)
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn interrupt_point(&self) -> InterruptPoint {
        self.progress
    }

    pub fn confirm_interrupt(
        &mut self,
        point: InterruptPoint,
        receipt: Option<&crate::InterruptReceipt>,
    ) {
        if let Some(cancelled) = receipt.and_then(|r| r.cancelled.as_ref()) {
            self.pending
                .retain(|entry| !cancelled.contains(&entry.uuid));
        }
        // The consumer can have received the interrupted result already,
        // before the control request was acknowledged.
        self.interrupted_result = point.prompts == self.progress.prompts
            && self.progress.answers > point.answers
            && self.pending.is_empty();
        if point.prompts == self.progress.prompts && point.answers == self.progress.answers {
            // A legacy peer says nothing about the queue. Only the prompt
            // at its head can be retired by an idle without a result.
            let prompts: HashSet<_> = self
                .pending
                .iter()
                .enumerate()
                .filter(|(index, entry)| {
                    receipt.map_or(*index == 0, |reply| {
                        !reply.still_queued.contains(&entry.uuid)
                    })
                })
                .map(|(_, entry)| entry.uuid.clone())
                .collect();
            self.interrupted = (self.pending.is_empty() || !prompts.is_empty())
                .then_some(Interrupted { point, prompts });
        }
        self.retire_agents |= self.interrupted_result || self.interrupted_idle();
    }

    pub fn interrupted_idle(&self) -> bool {
        self.idle
            && self
                .interrupted
                .as_ref()
                .is_some_and(|interrupt| self.progress.idles > interrupt.point.idles)
    }

    pub fn interrupted_result(&self) -> bool {
        self.interrupted_result
    }

    pub fn finish_interrupt(&mut self) {
        if self.interrupted_idle()
            && let Some(interrupt) = self.interrupted.take()
        {
            self.pending
                .retain(|entry| !interrupt.prompts.contains(&entry.uuid));
        }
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
            self.written_at_last_answer = self.progress.prompts;
        }
        self.drop_finished();
        // A background result naming no pending prompt cannot consume the
        // interrupt intended for the foreground turn.
        if answered || self.pending.is_empty() {
            self.progress.answers += 1;
            let interrupted = self.interrupted.take();
            self.interrupted_result = interrupted.as_ref().is_some_and(|i| {
                i.point.prompts == self.progress.prompts && self.pending.is_empty()
            });
            self.retire_agents |= interrupted.is_some();
        }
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

    /// Returns true when this idle follows a confirmed interrupt.
    pub fn on_idle(&mut self) -> bool {
        self.idle = true;
        self.progress.idles += 1;
        self.drop_finished();
        if !self.results_list_prompts && self.progress.prompts == self.written_at_last_answer {
            self.pending.clear();
        }
        if !self.interrupted_idle() {
            return false;
        }
        // A new prompt sent before this idle was read must not inherit the
        // response boundary of the interrupted turn.
        if self
            .interrupted
            .as_ref()
            .is_some_and(|i| i.point.prompts < self.progress.prompts)
        {
            self.finish_interrupt();
        }
        true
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
    preserve_agents_on_interrupt: bool,
    active_agents: HashSet<String>,
    active_all: HashSet<String>,
    bg_snapshot_ids: HashSet<String>,
    bg_agent_ids: HashSet<String>,
    session_state: Option<SessionStateKind>,
}

impl TaskState {
    pub fn new(preserve_agents_on_interrupt: bool) -> Self {
        Self {
            preserve_agents_on_interrupt,
            ..Self::default()
        }
    }

    pub fn session_state(&self) -> Option<SessionStateKind> {
        self.session_state
    }

    pub fn observe(&mut self, message: &Message, ledger: &mut PromptLedger) -> FrameEffect {
        self.apply_interrupt(ledger);
        let mut effect = FrameEffect::default();
        match message {
            Message::System(event) => {
                let fields = &event.extra;
                match event.subtype.as_str() {
                    "init" => effect.starts_main_turn = true,
                    "session_state_changed" => {
                        self.session_state =
                            parse_session_state(fields.get("state").and_then(Value::as_str));
                        if self.session_state == Some(SessionStateKind::Idle) && ledger.on_idle() {
                            self.finish_interrupted_agents();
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
                self.apply_interrupt(ledger);
                effect.queued_turns = queued_turn_count(result);
            }
            _ => {
                if let Some((uuid, state)) = command_lifecycle(message) {
                    ledger.on_command_lifecycle(uuid, state);
                    effect.prompt_lifecycle = true;
                }
            }
        }
        if effect.starts_main_turn
            || (effect.session_state_changed && self.session_state != Some(SessionStateKind::Idle))
        {
            ledger.idle = false;
        }
        effect
    }

    pub fn agents_running(&self) -> bool {
        // A snapshot can include observers with neither a start nor a terminal
        // frame. Only a paired lifecycle can suspend the between-turn ceiling.
        // Wait::All still considers snapshots, subject to that ceiling.
        !self.active_agents.is_empty()
    }

    pub fn apply_interrupt(&mut self, ledger: &mut PromptLedger) {
        if std::mem::take(&mut ledger.retire_agents) {
            self.finish_interrupted_agents();
        }
    }

    /// The CLI can stop agents at interrupt without sending their terminal
    /// notifications. Do not carry those waits into the next user turn.
    /// The public snapshot still reflects exactly what the CLI last reported.
    fn finish_interrupted_agents(&mut self) {
        if self.preserve_agents_on_interrupt {
            return;
        }
        for id in self.active_agents.drain() {
            self.active_all.remove(&id);
        }
        for id in self.bg_agent_ids.drain() {
            self.bg_snapshot_ids.remove(&id);
        }
    }

    pub fn background_busy(&self, wait: Wait) -> bool {
        let state_busy = matches!(
            self.session_state,
            Some(SessionStateKind::Running | SessionStateKind::RequiresAction)
        );
        match wait {
            Wait::FirstResult => false,
            Wait::Agents => self.agents_running() || state_busy,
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
    fn unrelated_result_does_not_consume_a_foreground_interrupt() {
        for early_ack in [true, false] {
            let mut ledger = PromptLedger::default();
            ledger.record("active".into());
            let point = ledger.interrupt_point();
            if early_ack {
                ledger.confirm_interrupt(point, None);
            }
            let result = serde_json::from_value(json!({
                "is_error":false,"subtype":"success","session_id":"s",
                "origin":{"kind":"task-notification"},"user_message_uuids":[]
            }))
            .unwrap();
            assert!(!ledger.account_result(&result));
            if !early_ack {
                ledger.confirm_interrupt(point, None);
            }
            assert!(ledger.on_idle());
            ledger.finish_interrupt();
            assert_eq!(ledger.len(), 0);
        }
    }

    #[test]
    fn finishing_an_interrupt_keeps_surviving_and_new_prompts() {
        let mut ledger = PromptLedger::default();
        ledger.record("active".into());
        ledger.record("survivor".into());
        ledger.record("cancelled".into());
        let point = ledger.interrupt_point();
        ledger.on_idle();
        let receipt = crate::InterruptReceipt {
            still_queued: vec!["survivor".into()],
            cancelled: Some(vec!["cancelled".into()]),
            extra: Map::new(),
        };
        ledger.confirm_interrupt(point, Some(&receipt));
        assert!(!ledger.contains("cancelled"));
        assert!(ledger.interrupted_idle());
        ledger.record("later".into());
        assert!(!ledger.interrupted_idle());
        assert!(!ledger.contains("active"));
        assert!(ledger.contains("survivor"));
        assert!(ledger.contains("later"));
        let next = ledger.interrupt_point();
        ledger.confirm_interrupt(next, None);
        assert!(!ledger.interrupted_idle(), "must see a new idle");
        ledger.on_idle();
        ledger.finish_interrupt();
        assert!(ledger.contains("later"));
    }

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

        // Restored tasks are visible to Wait::All, but a snapshot alone
        // cannot establish a lifecycle or pause the wait ceiling.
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
            assert_eq!(state.background_busy(Wait::All), busy);
            assert!(!state.background_busy(Wait::Agents));
            assert!(!state.agents_running());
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
            origin: None,
            terminal_reason: None,
            stop_reason: None,
            api_error_status: None,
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
