//! Thread event buffering and replay state for the TUI app.
//!
//! This module owns the per-thread event store used when the TUI switches between the main
//! conversation, subagents, and side conversations. It keeps buffered app-server notifications,
//! pending interactive request replay state, active-turn tracking, and saved composer state close
//! together with the replay behavior that consumes them.

use super::*;
use std::borrow::Cow;

#[derive(Debug, Clone)]
pub(super) struct ThreadEventSnapshot {
    pub(super) session: Option<ThreadSessionState>,
    pub(super) delegated_turns: Vec<String>,
    pub(super) turns: Vec<Turn>,
    pub(super) events: Vec<ThreadBufferedEvent>,
    pub(super) active_reasoning_item: Option<codex_app_server_protocol::ItemStartedNotification>,
    pub(super) input_state: Option<ThreadInputState>,
}

#[derive(Debug, Clone)]
pub(super) enum ThreadBufferedEvent {
    Notification(Box<ServerNotification>),
    Request(Box<ServerRequest>),
    HistoryEntryResponse(HistoryLookupResponse),
    FeedbackSubmission(FeedbackThreadEvent),
}

pub(super) fn confirmed_user_message_ids<'a>(
    turns: &'a [Turn],
    events: impl Iterator<Item = &'a ThreadBufferedEvent>,
) -> Vec<String> {
    turns
        .iter()
        .flat_map(Turn::item_payloads)
        .chain(events.filter_map(|event| {
            let ThreadBufferedEvent::Notification(notification) = event else {
                return None;
            };
            if let ServerNotification::ItemStarted(notification) = notification.as_ref() {
                Some(&notification.item.payload)
            } else if let ServerNotification::ItemCompleted(notification) = notification.as_ref() {
                Some(&notification.item.payload)
            } else {
                None
            }
        }))
        .filter_map(|item| {
            if let ThreadItemPayload::UserMessage { client_id, .. } = item {
                client_id.clone()
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
}

fn is_voice_handoff_item(item: &ThreadItemPayload) -> bool {
    matches!(item, ThreadItemPayload::UserMessage { content, .. }
        if crate::chatwidget::realtime_delegation_input(content).is_some())
}

fn hide_private_items_after_voice_handoff(
    items: &mut Vec<codex_app_server_protocol::ThreadItem>,
    delegated: bool,
) {
    let has_marker = items
        .iter()
        .any(|entry| is_voice_handoff_item(&entry.payload));
    // An evicted marker leaves no reliable order, so hide private items
    // conservatively. A present marker lets earlier typed output survive.
    let mut voice_started = delegated && !has_marker;
    items.retain(|entry| {
        let item = &entry.payload;
        if is_voice_handoff_item(item) {
            voice_started = true;
        }
        !voice_started || !crate::chatwidget::is_private_realtime_agent_item(item)
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FeedbackThreadEvent {
    pub(super) category: FeedbackCategory,
    pub(super) include_logs: bool,
    pub(super) feedback_audience: FeedbackAudience,
    pub(super) result: Result<crate::app_event::FeedbackReceipt, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ThreadEventAttachment {
    Live,
    ReplayOnly,
    ExternalWriter,
}

#[derive(Debug)]
pub(super) struct ThreadEventStore {
    pub(super) session: Option<ThreadSessionState>,
    pub(super) turns: Vec<Turn>,
    pub(super) buffer: VecDeque<ThreadBufferedEvent>,
    pub(super) attachment_prefix: Option<usize>,
    pub(super) pending_interactive_replay: PendingInteractiveReplayState,
    pub(super) active_turn_id: Option<String>,
    // Replay still needs the current turn's start after it falls out of the event buffer.
    pub(super) evicted_active_turn: Option<Box<Turn>>,
    // Retain the active item even if its start falls out of the bounded replay buffer.
    pub(super) active_reasoning_item: Option<codex_app_server_protocol::ItemStartedNotification>,
    // Lifecycle identity must survive bounded replay-buffer eviction.
    pub(super) latest_turn_id: Option<String>,
    pub(super) pending_interrupt_turn_id: Option<String>,
    pub(super) input_state: Option<ThreadInputState>,
    pub(super) capacity: usize,
    pub(super) active: bool,
    /// Output received since deactivation can change the transcript rebuilt on replay.
    pub(super) replay_may_have_output: bool,
    pub(super) buffered_agent_message_delta_bytes: usize,
    delegated_turns: VecDeque<String>,
    recap_progress: recap::RecapProgress,
}

impl ThreadEventStore {
    pub(super) fn event_survives_session_refresh(event: &mut ThreadBufferedEvent) -> bool {
        if let ThreadBufferedEvent::Notification(notification) = event
            && let ServerNotification::ItemCompleted(notification) = notification.as_mut()
            && let ThreadItemPayload::AgentMessage {
                questions: Some(_),
                text,
                ..
            } = &mut notification.item.payload
        {
            // Refreshed turns contain the text; retain only the live question state.
            text.clear();
            return true;
        }
        match event {
            ThreadBufferedEvent::Request(_) | ThreadBufferedEvent::FeedbackSubmission(_) => true,
            ThreadBufferedEvent::Notification(notification) => matches!(
                notification.as_ref(),
                ServerNotification::HookStarted(_)
                    | ServerNotification::HookCompleted(_)
                    | ServerNotification::McpServerStatusUpdated(_)
                    | ServerNotification::McpServerOauthLoginCompleted(_)
            ),
            ThreadBufferedEvent::HistoryEntryResponse(_) => false,
        }
    }

    pub(super) fn new(capacity: usize) -> Self {
        Self {
            session: None,
            turns: Vec::new(),
            buffer: VecDeque::new(),
            attachment_prefix: None,
            pending_interactive_replay: PendingInteractiveReplayState::default(),
            active_turn_id: None,
            evicted_active_turn: None,
            active_reasoning_item: None,
            latest_turn_id: None,
            pending_interrupt_turn_id: None,
            input_state: None,
            capacity,
            active: false,
            replay_may_have_output: false,
            buffered_agent_message_delta_bytes: 0,
            delegated_turns: VecDeque::new(),
            recap_progress: recap::RecapProgress::default(),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn new_with_session(
        capacity: usize,
        session: ThreadSessionState,
        turns: Vec<Turn>,
    ) -> Self {
        let mut store = Self::new(capacity);
        store.session = Some(session);
        store.set_turns(turns);
        store
    }

    pub(super) fn set_session(&mut self, session: ThreadSessionState, turns: Vec<Turn>) {
        self.session = Some(session);
        self.set_turns(turns);
    }

    pub(super) fn rebase_buffer_after_session_refresh(&mut self) {
        let tail = self
            .attachment_prefix
            .take()
            .map(|prefix| self.buffer.split_off(prefix.min(self.buffer.len())));
        self.buffer.retain_mut(Self::event_survives_session_refresh);
        self.buffered_agent_message_delta_bytes = 0;
        if let Some(tail) = tail {
            // Status broadcasts can predate the subscription. Only replay the latest
            // status against the snapshot, even if we missed the newer TurnStarted.
            let is_status = |event: &ThreadBufferedEvent| {
                matches!(event, ThreadBufferedEvent::Notification(n)
                    if matches!(n.as_ref(), ServerNotification::ThreadStatusChanged(_)))
            };
            let latest = tail.iter().rposition(is_status);
            for (index, event) in tail.into_iter().enumerate() {
                if Some(index) == latest || !is_status(&event) {
                    self.push_buffered_event(event);
                }
            }
        }
    }

    pub(super) fn set_turns(&mut self, turns: Vec<Turn>) {
        self.evicted_active_turn = None;
        if self.active_reasoning_item.as_ref().is_some_and(|started| {
            turns.iter().any(|turn| {
                (turn.id == started.turn_id && turn.status != TurnStatus::InProgress)
                    || (turn.id != started.turn_id && turn.status == TurnStatus::InProgress)
            })
        }) {
            self.active_reasoning_item = None;
        }
        self.recap_progress
            .merge(recap::RecapProgress::from_turns(&turns));
        self.active_turn_id = turns
            .iter()
            .rev()
            .find(|turn| matches!(turn.status, TurnStatus::InProgress))
            .map(|turn| turn.id.clone());
        self.latest_turn_id = turns.last().map(|turn| turn.id.clone());
        self.turns = turns;
    }

    pub(super) fn set_active_turn_id(&mut self, turn_id: String) {
        self.latest_turn_id = Some(turn_id.clone());
        self.active_turn_id = Some(turn_id);
    }

    pub(super) fn push_notification(&mut self, notification: ServerNotification) {
        self.push_notification_inner(Cow::Owned(notification));
    }

    pub(super) fn push_notification_ref(&mut self, notification: &ServerNotification) {
        self.push_notification_inner(Cow::Borrowed(notification));
    }

    pub(super) fn is_realtime_delegated_turn(&self, turn_id: &str) -> bool {
        self.delegated_turns.iter().any(|id| id == turn_id)
            || self.turns.iter().any(|turn| {
                turn.id == turn_id
                    && turn
                        .items
                        .iter()
                        .any(|entry| is_voice_handoff_item(&entry.payload))
            })
    }

    fn push_notification_inner(&mut self, notification: Cow<'_, ServerNotification>) {
        let user_item = match notification.as_ref() {
            ServerNotification::ItemStarted(n) => Some((&n.turn_id, &n.item.payload)),
            ServerNotification::ItemCompleted(n) => Some((&n.turn_id, &n.item.payload)),
            _ => None,
        };
        if let Some((turn_id, ThreadItemPayload::UserMessage { content, .. })) = user_item
            && turn_id.len() <= 512
            && crate::chatwidget::realtime_delegation_input(content).is_some()
            && !self.delegated_turns.contains(turn_id)
        {
            self.delegated_turns.push_back(turn_id.clone());
        }
        self.pending_interactive_replay
            .note_server_notification(notification.as_ref());
        match notification.as_ref() {
            ServerNotification::TurnStarted(turn) => {
                self.set_active_turn_id(turn.turn.id.clone());
                if self
                    .active_reasoning_item
                    .as_ref()
                    .is_some_and(|started| started.turn_id != turn.turn.id)
                {
                    self.active_reasoning_item = None;
                }
            }
            ServerNotification::TurnCompleted(turn) => {
                if self
                    .active_reasoning_item
                    .as_ref()
                    .is_some_and(|started| started.turn_id == turn.turn.id)
                {
                    self.active_reasoning_item = None;
                }
                if self.active_turn_id.is_none() {
                    self.latest_turn_id = Some(turn.turn.id.clone());
                }
                if matches!(turn.turn.status, TurnStatus::Completed) {
                    self.recap_progress.completed_turns += 1;
                }
                if self.active_turn_id.as_deref() == Some(turn.turn.id.as_str()) {
                    self.clear_active_turn_id();
                }
                if self.pending_interrupt_turn_id.as_deref() == Some(turn.turn.id.as_str()) {
                    self.pending_interrupt_turn_id = None;
                }
            }
            ServerNotification::Error(n)
                if self.active_turn_id.is_none()
                    && !n.will_retry
                    && n.error.codex_error_info
                        == Some(AppServerCodexErrorInfo::MisalignmentPolicyViolation) =>
            {
                self.latest_turn_id = Some(n.turn_id.clone());
            }
            ServerNotification::ThreadClosed(_) => {
                self.clear_active_turn_id();
                self.active_reasoning_item = None;
                self.pending_interrupt_turn_id = None;
            }
            ServerNotification::ItemStarted(
                started @ codex_app_server_protocol::ItemStartedNotification {
                    item:
                        codex_app_server_protocol::ThreadItem {
                            payload: ThreadItemPayload::Reasoning { .. },
                            ..
                        },
                    ..
                },
            ) => {
                // Only typed reasoning starts belong in the replay buffer. Decide while
                // the handoff order is known, before bounded eviction can obscure it.
                if self.is_realtime_delegated_turn(&started.turn_id) {
                    return;
                }
                self.active_reasoning_item = Some(started.clone());
            }
            ServerNotification::ItemCompleted(completed)
                if matches!(&completed.item.payload, ThreadItemPayload::Reasoning { .. })
                    && self.active_reasoning_item.as_ref().is_some_and(|started| {
                        started.turn_id == completed.turn_id
                            && started.item.id() == completed.item.id()
                    }) =>
            {
                self.active_reasoning_item = None;
            }
            _ => {}
        }

        // These notifications add no replayable content. Turn diffs only refresh the status
        // line, which replay_thread_snapshot already refreshes after rebuilding the widget.
        if matches!(
            notification.as_ref(),
            ServerNotification::RawResponseItemCompleted(_)
                | ServerNotification::TurnDiffUpdated(_)
                | ServerNotification::FileChangePatchUpdated(_)
                | ServerNotification::ServerRequestResolved(_)
                | ServerNotification::McpToolCallProgress(_)
                | ServerNotification::ThreadAttachmentUpdated(_)
                | ServerNotification::ThreadRealtimeItemAdded(_)
                | ServerNotification::ThreadRealtimeOutputAudioDelta(_)
                | ServerNotification::ThreadRealtimeSdp(_)
                | ServerNotification::ThreadRealtimeTranscriptDelta(_)
                | ServerNotification::ThreadRealtimeTranscriptDone(_)
                | ServerNotification::CommandExecOutputDelta(_)
                | ServerNotification::ProcessOutputDelta(_)
                | ServerNotification::ProcessExited(_)
        ) {
            return;
        }

        self.push_replay_notification(notification);
        self.trim_delegated_turns();
    }

    fn trim_delegated_turns(&mut self) {
        while self.delegated_turns.len() > self.capacity {
            // Keep an evicted user marker while this turn still has buffered output.
            let stale = self.delegated_turns.iter().position(|turn_id| {
                !self.buffer.iter().any(|event| {
                    matches!(event, ThreadBufferedEvent::Notification(n) if match n.as_ref() {
                        ServerNotification::ItemCompleted(item) => &item.turn_id == turn_id,
                        ServerNotification::AgentMessageDelta(delta) => &delta.turn_id == turn_id,
                        ServerNotification::ReasoningSummaryTextDelta(delta) => &delta.turn_id == turn_id,
                        ServerNotification::ReasoningTextDelta(delta) => &delta.turn_id == turn_id,
                        ServerNotification::ReasoningSummaryPartAdded(part) => &part.turn_id == turn_id,
                        ServerNotification::TurnCompleted(turn) => &turn.turn.id == turn_id,
                        _ => false,
                    })
                })
            });
            self.delegated_turns.remove(stale.unwrap_or(0));
        }
    }

    pub(super) fn push_request(&mut self, request: ServerRequest) {
        self.pending_interactive_replay
            .note_server_request(&request);
        self.push_buffered_event(ThreadBufferedEvent::Request(Box::new(request)));
    }

    pub(super) fn pending_replay_requests(&self) -> Vec<ServerRequest> {
        self.buffer
            .iter()
            .filter_map(|event| match event {
                ThreadBufferedEvent::Request(request)
                    if self
                        .pending_interactive_replay
                        .should_replay_snapshot_request(request.as_ref()) =>
                {
                    Some(request.as_ref().clone())
                }
                ThreadBufferedEvent::Request(_)
                | ThreadBufferedEvent::Notification(_)
                | ThreadBufferedEvent::HistoryEntryResponse(_)
                | ThreadBufferedEvent::FeedbackSubmission(_) => None,
            })
            .collect()
    }

    pub(super) fn file_change_changes(
        &self,
        turn_id: &str,
        item_id: &str,
    ) -> Option<Vec<codex_app_server_protocol::FileUpdateChange>> {
        file_change_changes(self.buffer.iter(), &self.turns, turn_id, item_id)
    }

    pub(super) fn snapshot(&self) -> ThreadEventSnapshot {
        let mut snapshot = ThreadEventSnapshot {
            session: self.session.clone(),
            delegated_turns: self.delegated_turns.iter().cloned().collect(),
            turns: self.turns.clone(),
            // Thread switches replay buffered events into a rebuilt ChatWidget. Only replay
            // interactive prompts that are still pending, or answered approvals/input will reappear.
            events: self
                .buffer
                .iter()
                .filter(|event| match event {
                    ThreadBufferedEvent::Request(request) => self
                        .pending_interactive_replay
                        .should_replay_snapshot_request(request.as_ref()),
                    ThreadBufferedEvent::Notification(_)
                    | ThreadBufferedEvent::HistoryEntryResponse(_)
                    | ThreadBufferedEvent::FeedbackSubmission(_) => true,
                })
                .cloned()
                .collect(),
            active_reasoning_item: self.active_reasoning_item.clone(),
            input_state: self.input_state.clone(),
        };
        if let Some(started) = self.evicted_active_turn.as_deref()
            && self.active_turn_id() == Some(started.id.as_str())
            && !snapshot.turns.iter().any(|turn| turn.id == started.id)
        {
            snapshot.turns.push(started.clone());
        }
        if let Some(latest_turn_id) = &self.latest_turn_id {
            replay_filter::omit_resolved_misalignment_errors(&mut snapshot, latest_turn_id);
        }
        let delegated = snapshot
            .turns
            .iter()
            .filter(|turn| {
                turn.items.iter().any(|item| {
                    matches!(&item.payload, ThreadItemPayload::UserMessage { content, .. }
                    if crate::chatwidget::realtime_delegation_input(content).is_some())
                })
            })
            .map(|turn| turn.id.clone())
            .chain(self.delegated_turns.iter().cloned())
            .collect::<std::collections::HashSet<_>>();
        for turn in &mut snapshot.turns {
            hide_private_items_after_voice_handoff(&mut turn.items, delegated.contains(&turn.id));
        }
        let buffered_markers = snapshot
            .events
            .iter()
            .filter_map(|event| match event {
                ThreadBufferedEvent::Notification(notification) => match notification.as_ref() {
                    ServerNotification::ItemStarted(n)
                        if is_voice_handoff_item(&n.item.payload) =>
                    {
                        Some(n.turn_id.clone())
                    }
                    ServerNotification::ItemCompleted(n)
                        if is_voice_handoff_item(&n.item.payload) =>
                    {
                        Some(n.turn_id.clone())
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect::<std::collections::HashSet<_>>();
        let mut voice_started = delegated
            .difference(&buffered_markers)
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        let mut typed_items = self
            .active_reasoning_item
            .iter()
            .map(|started| (started.turn_id.clone(), started.item.id().to_string()))
            .collect::<std::collections::HashSet<_>>();
        snapshot.events.retain_mut(|event| {
            let ThreadBufferedEvent::Notification(notification) = event else {
                return true;
            };
            match notification.as_ref() {
                ServerNotification::ItemStarted(n) if is_voice_handoff_item(&n.item.payload) => {
                    voice_started.insert(n.turn_id.clone());
                }
                ServerNotification::ItemCompleted(n) if is_voice_handoff_item(&n.item.payload) => {
                    voice_started.insert(n.turn_id.clone());
                }
                ServerNotification::ItemStarted(n) => {
                    if let ThreadItemPayload::AgentMessage { id, .. } | ThreadItemPayload::Reasoning { id, .. } =
                        &n.item.payload
                    {
                        let key = (n.turn_id.clone(), id.clone());
                        if voice_started.contains(&n.turn_id) {
                            typed_items.remove(&key);
                            return false;
                        } else {
                            typed_items.insert(key);
                        }
                    }
                }
                _ => {}
            }
            match notification.as_mut() {
                ServerNotification::AgentMessageDelta(n) => {
                    !voice_started.contains(&n.turn_id)
                        || typed_items.contains(&(n.turn_id.clone(), n.item_id.clone()))
                }
                ServerNotification::ReasoningSummaryTextDelta(n) => {
                    !voice_started.contains(&n.turn_id)
                        || typed_items.contains(&(n.turn_id.clone(), n.item_id.clone()))
                }
                ServerNotification::ReasoningTextDelta(n) => {
                    !voice_started.contains(&n.turn_id)
                        || typed_items.contains(&(n.turn_id.clone(), n.item_id.clone()))
                }
                ServerNotification::ReasoningSummaryPartAdded(n) => {
                    !voice_started.contains(&n.turn_id)
                        || typed_items.contains(&(n.turn_id.clone(), n.item_id.clone()))
                }
                ServerNotification::ItemCompleted(n) if voice_started.contains(&n.turn_id) => {
                    matches!(&n.item.payload, ThreadItemPayload::AgentMessage { id, .. } | ThreadItemPayload::Reasoning { id, .. }
                        if typed_items.contains(&(n.turn_id.clone(), id.clone())))
                        || !crate::chatwidget::is_private_realtime_agent_item(&n.item.payload)
                }
                ServerNotification::TurnCompleted(n) if delegated.contains(&n.turn.id) => {
                    hide_private_items_after_voice_handoff(
                        &mut n.turn.items,
                        /*delegated*/ true,
                    );
                    true
                }
                _ => true,
            }
        });
        snapshot
    }

    pub(super) fn recap_progress(&self) -> recap::RecapProgress {
        self.recap_progress
    }

    pub(super) fn merge_recap_progress(&mut self, progress: recap::RecapProgress) {
        self.recap_progress.merge(progress);
    }

    pub(super) fn note_outbound_op<T>(&mut self, op: T)
    where
        T: Into<AppCommand>,
    {
        self.pending_interactive_replay.note_outbound_op(op);
    }

    pub(super) fn op_can_change_pending_replay_state<T>(op: T) -> bool
    where
        T: Into<AppCommand>,
    {
        PendingInteractiveReplayState::op_can_change_state(op)
    }

    pub(super) fn has_pending_thread_approvals(&self) -> bool {
        self.pending_interactive_replay
            .has_pending_thread_approvals()
    }

    pub(super) fn side_parent_pending_status(&self) -> Option<SideParentStatus> {
        if self
            .pending_interactive_replay
            .has_pending_thread_user_input()
        {
            Some(SideParentStatus::NeedsInput)
        } else if self
            .pending_interactive_replay
            .has_pending_thread_approvals()
        {
            Some(SideParentStatus::NeedsApproval)
        } else {
            None
        }
    }

    pub(super) fn active_turn_id(&self) -> Option<&str> {
        self.active_turn_id.as_deref()
    }

    pub(super) fn clear_active_turn_id(&mut self) {
        self.active_turn_id = None;
        self.evicted_active_turn = None;
    }
}

fn turn_id_matches(request_turn_id: &str, candidate_turn_id: &str) -> bool {
    request_turn_id.is_empty() || request_turn_id == candidate_turn_id
}

pub(super) fn file_change_changes<'a>(
    events: impl DoubleEndedIterator<Item = &'a ThreadBufferedEvent>,
    turns: &'a [Turn],
    turn_id: &str,
    item_id: &str,
) -> Option<Vec<codex_app_server_protocol::FileUpdateChange>> {
    let event_items = events.rev().filter_map(|event| {
        let ThreadBufferedEvent::Notification(notification) = event else {
            return None;
        };
        let (candidate_turn_id, item) = match notification.as_ref() {
            ServerNotification::ItemStarted(notification) => {
                (&notification.turn_id, &notification.item.payload)
            }
            ServerNotification::ItemCompleted(notification) => {
                (&notification.turn_id, &notification.item.payload)
            }
            _ => return None,
        };
        turn_id_matches(turn_id, candidate_turn_id).then_some(item)
    });
    event_items
        .chain(
            turns
                .iter()
                .rev()
                .filter(|turn| turn_id_matches(turn_id, &turn.id))
                .flat_map(|turn| turn.item_payloads().rev()),
        )
        .find_map(|item| file_change_item_changes(item, item_id))
}

fn file_change_item_changes(
    item: &ThreadItemPayload,
    item_id: &str,
) -> Option<Vec<codex_app_server_protocol::FileUpdateChange>> {
    match item {
        ThreadItemPayload::FileChange { id, changes, .. } if id == item_id => Some(changes.clone()),
        _ => None,
    }
}

#[derive(Debug)]
pub(super) struct ThreadEventChannel {
    /// Set on backend handoff so a retained channel is detached through its owning session.
    pub(super) backend_id: Option<crate::backend_id::BackendId>,
    pub(super) sender: mpsc::Sender<ThreadBufferedEvent>,
    pub(super) receiver: mpsc::Receiver<ThreadBufferedEvent>,
    pub(super) store: Arc<Mutex<ThreadEventStore>>,
    /// Live Attach restored delivery without reading the history from the gap.
    pub(super) history_may_be_incomplete: bool,
    pub(super) recovered_cloud_history: bool,
    attachment: ThreadEventAttachment,
    pub(super) archived: bool,
}

impl ThreadEventChannel {
    pub(super) fn new(capacity: usize) -> Self {
        let (sender, receiver) = mpsc::channel(capacity);
        Self {
            sender,
            receiver,
            store: Arc::new(Mutex::new(ThreadEventStore::new(capacity))),
            backend_id: None,
            history_may_be_incomplete: false,
            recovered_cloud_history: false,
            attachment: ThreadEventAttachment::Live,
            archived: false,
        }
    }

    pub(super) fn mark_live(&mut self) {
        self.recovered_cloud_history = false;
        self.attachment = ThreadEventAttachment::Live;
    }

    pub(super) fn mark_replay_only(&mut self) {
        self.recovered_cloud_history = false;
        self.attachment = ThreadEventAttachment::ReplayOnly;
    }

    pub(super) fn mark_external_writer(&mut self) {
        self.recovered_cloud_history = false;
        self.attachment = ThreadEventAttachment::ExternalWriter;
    }

    pub(super) fn attachment(&self) -> ThreadEventAttachment {
        self.attachment
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn new_with_session(
        capacity: usize,
        session: ThreadSessionState,
        turns: Vec<Turn>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel(capacity);
        Self {
            sender,
            receiver,
            store: Arc::new(Mutex::new(ThreadEventStore::new_with_session(
                capacity, session, turns,
            ))),
            backend_id: None,
            history_may_be_incomplete: false,
            recovered_cloud_history: false,
            attachment: ThreadEventAttachment::Live,
            archived: false,
        }
    }
}
