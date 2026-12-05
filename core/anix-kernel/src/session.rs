//! Pure Tree WAL & Canonical IR session state (`#![no_std]` + `alloc`).
//!
//! Uses a Struct-of-Arrays layout (`messages: Vec<IrMessage>` parallel to `meta: Vec<EntryMeta>`)
//! so zero-copy request serialization (`ProviderRequestRef`), invariant validation, and token
//! estimation operate directly on `&[IrMessage]` without ever cloning the active history.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::{format, string::String, vec::Vec};

use anix_proto::IR_VERSION;
use anix_proto::ir::{
    ALLOWED_MEDIA_MIMES, IrHeader, IrMessage, MediaAttachment, ToolCall, validate_ir_messages,
};
use anix_proto::provider::{ProviderEvent, ProviderRequestRef, TokenUsage};
use anix_proto::wal::{WalConfigSnapshot, WalEvent, WalRole, ir_message_to_wal_event};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Per-entry metadata stored parallel to [`SessionState::messages`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct EntryMeta {
    pub node_id: Option<u64>,
    pub entry_usage: TokenUsage,
}

/// Canonical provider events collected during one model inference call.
#[derive(Debug, Default, Clone)]
pub struct ProviderTurn {
    pub text: String,
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Option<TokenUsage>,
    pub provider_opaque: Option<Value>,
    pub finish_reason: Option<String>,
    pub last_error: Option<(String, String, bool)>,
}

impl ProviderTurn {
    /// Apply one [`ProviderEvent`] and return `true` when it terminates the model call.
    pub fn ingest(&mut self, event: ProviderEvent) -> bool {
        match event {
            ProviderEvent::TextDelta { text } => self.text.push_str(&text),
            ProviderEvent::ReasoningDelta { text } => self.reasoning.push_str(&text),
            ProviderEvent::ToolCall {
                id,
                name,
                arguments,
            } => {
                if !id.is_empty() && !self.tool_calls.iter().any(|call| call.id == id) {
                    self.tool_calls.push(ToolCall {
                        id,
                        name,
                        arguments,
                    });
                }
            }
            ProviderEvent::Usage {
                input_tokens,
                output_tokens,
                cached_tokens,
                cache_write_tokens,
                reasoning_tokens,
                cost,
            } => {
                self.usage = Some(TokenUsage {
                    input_tokens,
                    output_tokens,
                    cached_tokens,
                    cache_write_tokens,
                    reasoning_tokens,
                    cost,
                });
            }
            ProviderEvent::Opaque { data } => self.provider_opaque = Some(data),
            ProviderEvent::Heartbeat => {}
            ProviderEvent::Error {
                code,
                message,
                retryable,
            } => {
                self.last_error = Some((code, message, retryable));
                return true;
            }
            ProviderEvent::Done { finish_reason } => {
                self.finish_reason = Some(finish_reason);
                return true;
            }
        }
        false
    }

    pub fn has_output(&self) -> bool {
        !self.text.is_empty() || !self.tool_calls.is_empty()
    }

    pub fn into_result(self) -> ProviderTurnResult {
        ProviderTurnResult {
            text: self.text,
            reasoning: self.reasoning,
            tool_calls: self.tool_calls,
            usage: self.usage,
            provider_opaque: self.provider_opaque,
            finish_reason: self.finish_reason.unwrap_or_else(|| "stop".into()),
        }
    }
}

/// Aggregated result of a completed Provider inference turn.
#[derive(Debug, Clone)]
pub struct ProviderTurnResult {
    pub text: String,
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Option<TokenUsage>,
    pub provider_opaque: Option<Value>,
    pub finish_reason: String,
}

impl ProviderTurnResult {
    pub fn assistant_message(&self, turn_id: u64) -> IrMessage {
        IrMessage::Assistant {
            turn_id,
            text: (!self.text.is_empty() || self.tool_calls.is_empty()).then(|| self.text.clone()),
            reasoning: (!self.reasoning.is_empty()).then(|| self.reasoning.clone()),
            tool_calls: self.tool_calls.clone(),
            provider_opaque: self.provider_opaque.clone(),
            extra: BTreeMap::new(),
        }
    }
}

/// Format a completed tool execution into its canonical [`IrMessage::Tool`].
pub fn format_tool_message(
    turn_id: u64,
    tool_call_id: &str,
    exit_code: i32,
    is_error: bool,
    output: &str,
    media: Vec<MediaAttachment>,
) -> IrMessage {
    IrMessage::Tool {
        turn_id,
        tool_call_id: tool_call_id.into(),
        is_error,
        text: format!("[t{turn_id}] exit={exit_code}\n{output}"),
        media,
        extra: BTreeMap::new(),
    }
}

/// Pure in-memory session & Tree WAL lineage state.
#[derive(Debug, Clone)]
pub struct SessionState {
    pub session_id: String,
    pub header: IrHeader,
    messages: Vec<IrMessage>,
    meta: Vec<EntryMeta>,
    pub assistant_usages: BTreeMap<u64, TokenUsage>,
    pub last_checkpoint_turn: u64,
    pub next_turn_id: u64,
    pub tree_mode: bool,
    pub head_id: Option<u64>,
    pub next_node_id: u64,
    pub run_usage: TokenUsage,
    pub session_usage: TokenUsage,
    pub committed_message_ids: BTreeSet<String>,
}

/// Details returned after committing a tail fold (`aclr -t`).
#[derive(Debug, Clone)]
pub struct FoldCommit {
    pub wal_event: WalEvent,
    pub from_turn: u64,
    pub to_turn: u64,
    pub node_id: Option<u64>,
    pub parent_id: Option<u64>,
    pub fold_usage: Option<TokenUsage>,
}

impl SessionState {
    /// Start a brand-new session with an initial system prompt (or pre-processed seed messages).
    /// Returns the initialized state plus the ordered [`WalEvent`]s to persist.
    pub fn start_fresh(
        session_id: String,
        header: IrHeader,
        initial_messages: Vec<IrMessage>,
        config: WalConfigSnapshot,
        tree_mode: bool,
        ts: &str,
    ) -> (Self, Vec<WalEvent>) {
        let mut next_node_id = 1u64;
        let init_node_id = if tree_mode {
            let id = next_node_id;
            next_node_id = next_node_id.saturating_add(1);
            Some(id)
        } else {
            None
        };
        let mut head_id = init_node_id;
        let mut wal_events = Vec::with_capacity(1 + initial_messages.len());
        wal_events.push(WalEvent::SessionInit {
            id: init_node_id,
            ir_version: IR_VERSION,
            ts: ts.into(),
            session_id: Some(session_id.clone()),
            config,
        });

        let mut max_tid = 0u64;
        let mut messages = Vec::with_capacity(initial_messages.len());
        let mut meta = Vec::with_capacity(initial_messages.len());
        for msg in initial_messages {
            max_tid = max_tid.max(msg.turn_id());
            let node_id = if tree_mode {
                let id = next_node_id;
                next_node_id = next_node_id.saturating_add(1);
                Some(id)
            } else {
                None
            };
            let parent_id = if tree_mode { head_id } else { None };
            wal_events.push(ir_message_to_wal_event(
                node_id,
                parent_id,
                &msg,
                ts.into(),
                None,
                Vec::new(),
            ));
            if tree_mode {
                head_id = node_id;
            }
            messages.push(msg);
            meta.push(EntryMeta {
                node_id,
                entry_usage: TokenUsage::default(),
            });
        }

        let state = Self {
            session_id,
            header,
            messages,
            meta,
            assistant_usages: BTreeMap::new(),
            last_checkpoint_turn: 0,
            next_turn_id: max_tid.saturating_add(1).max(1),
            tree_mode,
            head_id,
            next_node_id,
            run_usage: TokenUsage::default(),
            session_usage: TokenUsage::default(),
            committed_message_ids: BTreeSet::new(),
        };
        (state, wal_events)
    }

    /// Reconstruct a [`SessionState`] from already-replayed active entries (e.g., from `anix-core`'s
    /// cross-file Tree WAL loader).
    #[allow(clippy::too_many_arguments)]
    pub fn from_replayed(
        session_id: String,
        header: IrHeader,
        entries: Vec<(IrMessage, EntryMeta)>,
        assistant_usages: BTreeMap<u64, TokenUsage>,
        last_checkpoint_turn: u64,
        next_turn_id: u64,
        tree_mode: bool,
        head_id: Option<u64>,
        next_node_id: u64,
        session_usage: TokenUsage,
        committed_message_ids: BTreeSet<String>,
    ) -> Self {
        let mut messages = Vec::with_capacity(entries.len());
        let mut meta = Vec::with_capacity(entries.len());
        for (m, em) in entries {
            messages.push(m);
            meta.push(em);
        }
        Self {
            session_id,
            header,
            messages,
            meta,
            assistant_usages,
            last_checkpoint_turn,
            next_turn_id,
            tree_mode,
            head_id,
            next_node_id,
            run_usage: TokenUsage::default(),
            session_usage,
            committed_message_ids,
        }
    }

    /// Lightweight single-file WAL replay for constrained / embedded / browser targets.
    ///
    /// Replays a linear sequence of [`WalEvent`]s, honoring `Checkpoint` resets, `Fold` segments,
    /// `RuntimeUpdate`, `message_ids` dedup, and pruning any unclosed trailing `tool_calls`.
    pub fn replay_events(
        header: IrHeader,
        events: impl IntoIterator<Item = WalEvent>,
        fallback_session_id: String,
    ) -> Self {
        let mut session_id = fallback_session_id;
        let mut messages: Vec<IrMessage> = Vec::new();
        let mut meta: Vec<EntryMeta> = Vec::new();
        let mut assistant_usages: BTreeMap<u64, TokenUsage> = BTreeMap::new();
        let mut last_checkpoint_turn = 0u64;
        let mut max_turn_id = 0u64;
        let mut max_node_id = 0u64;
        let mut tree_mode = false;
        let mut head_id: Option<u64> = None;
        let mut session_usage = TokenUsage::default();
        let mut committed_message_ids = BTreeSet::new();

        for event in events {
            if let Some(id) = event.id() {
                tree_mode = true;
                max_node_id = max_node_id.max(id);
                head_id = Some(id);
            }
            match event {
                WalEvent::SessionInit {
                    session_id: sid, ..
                }
                | WalEvent::BranchBase {
                    session_id: sid, ..
                } => {
                    if let Some(s) = sid {
                        session_id = s;
                    }
                }
                WalEvent::Checkpoint {
                    turn_id,
                    session_id: sid,
                    compact_usage,
                    cumulative_usage,
                    ..
                } => {
                    if let Some(s) = sid {
                        session_id = s;
                    }
                    messages.clear();
                    meta.clear();
                    assistant_usages.clear();
                    last_checkpoint_turn = turn_id;
                    max_turn_id = max_turn_id.max(turn_id);
                    if let Some(cum) = cumulative_usage {
                        session_usage = cum;
                    } else if let Some(cu) = compact_usage {
                        session_usage.add_assign(&cu);
                    }
                }
                WalEvent::RuntimeUpdate {
                    id,
                    turn_id,
                    content,
                    ..
                } => {
                    max_turn_id = max_turn_id.max(turn_id);
                    messages.push(IrMessage::system(
                        turn_id,
                        format!("<runtime_update>{content}</runtime_update>"),
                    ));
                    meta.push(EntryMeta {
                        node_id: id,
                        entry_usage: TokenUsage::default(),
                    });
                }
                WalEvent::Fold {
                    id,
                    from_turn,
                    to_turn,
                    summary,
                    fold_usage,
                    ..
                } => {
                    let mut kept_msgs = Vec::with_capacity(messages.len());
                    let mut kept_meta = Vec::with_capacity(meta.len());
                    let mut pruned = TokenUsage::default();
                    for (m, em) in messages.drain(..).zip(meta.drain(..)) {
                        if m.turn_id() < from_turn {
                            kept_msgs.push(m);
                            kept_meta.push(em);
                        } else {
                            pruned.add_assign(&em.entry_usage);
                        }
                    }
                    assistant_usages.retain(|&tid, _| tid < from_turn);
                    if let Some(fu) = fold_usage {
                        session_usage.add_assign(&fu);
                        pruned.add_assign(&fu);
                    }
                    kept_msgs.push(IrMessage::user(
                        from_turn,
                        format!("<folded turns=\"{from_turn}..{to_turn}\">{summary}</folded>"),
                    ));
                    kept_meta.push(EntryMeta {
                        node_id: id,
                        entry_usage: pruned,
                    });
                    messages = kept_msgs;
                    meta = kept_meta;
                    max_turn_id = max_turn_id.max(to_turn);
                }
                WalEvent::Message {
                    id,
                    turn_id,
                    role,
                    text,
                    reasoning,
                    tool_calls,
                    tool_call_id,
                    is_error,
                    media,
                    provider_opaque,
                    usage,
                    message_ids,
                    ..
                } => {
                    max_turn_id = max_turn_id.max(turn_id);
                    for mid in message_ids {
                        if !mid.is_empty() {
                            committed_message_ids.insert(mid);
                        }
                    }
                    if let Some(u) = usage {
                        session_usage.add_assign(&u);
                        if role == WalRole::Assistant {
                            assistant_usages.insert(turn_id, u);
                        }
                    }
                    let msg = match role {
                        WalRole::System => IrMessage::System {
                            turn_id,
                            text: text.unwrap_or_default(),
                            extra: BTreeMap::new(),
                        },
                        WalRole::User => IrMessage::User {
                            turn_id,
                            text: text.unwrap_or_default(),
                            media,
                            extra: BTreeMap::new(),
                        },
                        WalRole::Assistant => {
                            let has_text = text.as_deref().is_some_and(|t| !t.is_empty());
                            if !has_text && tool_calls.is_empty() {
                                continue;
                            }
                            IrMessage::Assistant {
                                turn_id,
                                text,
                                reasoning,
                                tool_calls,
                                provider_opaque,
                                extra: BTreeMap::new(),
                            }
                        }
                        WalRole::Tool => IrMessage::Tool {
                            turn_id,
                            tool_call_id: tool_call_id.unwrap_or_default(),
                            is_error,
                            text: text.unwrap_or_default(),
                            media,
                            extra: BTreeMap::new(),
                        },
                    };
                    messages.push(msg);
                    meta.push(EntryMeta {
                        node_id: id,
                        entry_usage: usage.unwrap_or_default(),
                    });
                }
            }
        }

        let mut state = Self {
            session_id,
            header,
            messages,
            meta,
            assistant_usages,
            last_checkpoint_turn,
            next_turn_id: max_turn_id.saturating_add(1).max(1),
            tree_mode,
            head_id,
            next_node_id: max_node_id.saturating_add(1).max(1),
            run_usage: TokenUsage::default(),
            session_usage,
            committed_message_ids,
        };
        state.rollback_unclosed_tail();
        state
    }

    /// Borrow the active Canonical IR message slice with **zero cloning**.
    pub fn messages(&self) -> &[IrMessage] {
        &self.messages
    }

    /// Borrow the parallel entry metadata slice.
    pub fn entry_meta(&self) -> &[EntryMeta] {
        &self.meta
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// Construct a zero-copy [`ProviderRequestRef`] borrowing the current header and messages.
    pub fn request_ref<'a>(
        &'a self,
        request_id: Option<&'a str>,
        model: Option<&'a str>,
        timeout_sec: Option<u64>,
    ) -> ProviderRequestRef<'a> {
        ProviderRequestRef::new(
            &self.header,
            &self.messages,
            request_id,
            Some(&self.session_id),
            model,
            timeout_sec,
        )
    }

    /// Validate Canonical IR structural invariants directly on the active slice (zero clone).
    pub fn validate_invariants(&self) -> Result<(), anix_proto::ir::IrError> {
        if self.header.ir_version != IR_VERSION {
            return Err(anix_proto::ir::IrError::UnsupportedVersion(
                self.header.ir_version,
            ));
        }
        validate_ir_messages(&self.messages)
    }

    /// Estimate current context window tokens (`T_cur`, RFC §5.1).
    pub fn current_context_tokens(&self) -> u64 {
        estimate_context_tokens(&self.messages, &self.assistant_usages)
    }

    pub fn alloc_turn_id(&mut self) -> u64 {
        let tid = self.next_turn_id;
        self.next_turn_id = self.next_turn_id.saturating_add(1);
        tid
    }

    pub fn alloc_node_id(&mut self) -> Option<u64> {
        if self.tree_mode {
            let id = self.next_node_id;
            self.next_node_id = self.next_node_id.saturating_add(1);
            Some(id)
        } else {
            None
        }
    }

    pub fn current_parent_id(&self) -> Option<u64> {
        if self.tree_mode { self.head_id } else { None }
    }

    /// Return the latest closed, resumable WAL node ID on the active lineage.
    pub fn last_closed_leaf_id(&self) -> Option<u64> {
        if !self.tree_mode {
            return None;
        }
        if self.messages.is_empty() {
            return self.head_id;
        }
        let closed_len = last_closed_message_len(&self.messages);
        if closed_len == 0 {
            None
        } else {
            self.meta[closed_len - 1].node_id
        }
    }

    /// Prune any unclosed `assistant(tool_calls)` or partial `tool` tail so the active messages
    /// always satisfy Canonical IR invariants (prevents permanent session corruption after errors).
    pub fn rollback_unclosed_tail(&mut self) -> usize {
        let closed_len = last_closed_message_len(&self.messages);
        let removed = self.messages.len().saturating_sub(closed_len);
        if removed > 0 {
            self.messages.truncate(closed_len);
            self.meta.truncate(closed_len);
            if self.tree_mode {
                self.head_id = self.meta.last().and_then(|m| m.node_id);
            }
            let max_tid = self.messages.iter().map(IrMessage::turn_id).max();
            if let Some(max_tid) = max_tid {
                self.assistant_usages.retain(|&tid, _| tid <= max_tid);
            } else {
                self.assistant_usages.clear();
            }
        }
        removed
    }

    /// Append a message to the active lineage and produce the corresponding [`WalEvent`].
    pub fn push_message(
        &mut self,
        msg: IrMessage,
        usage: Option<TokenUsage>,
        message_ids: Vec<String>,
        ts: &str,
    ) -> WalEvent {
        let node_id = self.alloc_node_id();
        let parent_id = self.current_parent_id();
        let wal_event = ir_message_to_wal_event(
            node_id,
            parent_id,
            &msg,
            ts.into(),
            usage,
            message_ids.clone(),
        );
        for mid in message_ids {
            if !mid.is_empty() {
                self.committed_message_ids.insert(mid);
            }
        }
        if let Some(u) = usage {
            self.run_usage.add_assign(&u);
            self.session_usage.add_assign(&u);
            if let IrMessage::Assistant { turn_id, .. } = &msg {
                self.assistant_usages.insert(*turn_id, u);
            }
        }
        if self.tree_mode {
            self.head_id = node_id;
        }
        self.messages.push(msg);
        self.meta.push(EntryMeta {
            node_id,
            entry_usage: usage.unwrap_or_default(),
        });
        wal_event
    }

    /// Append a user turn (filtering media attachments by [`ALLOWED_MEDIA_MIMES`]).
    pub fn push_user_message(
        &mut self,
        text: String,
        media: Vec<MediaAttachment>,
        message_ids: Vec<String>,
        ts: &str,
    ) -> WalEvent {
        let turn_id = self.alloc_turn_id();
        let valid_media: Vec<MediaAttachment> = media
            .into_iter()
            .filter(|m| ALLOWED_MEDIA_MIMES.contains(&m.mime.as_str()))
            .collect();
        let msg = IrMessage::User {
            turn_id,
            text,
            media: valid_media,
            extra: BTreeMap::new(),
        };
        self.push_message(msg, None, message_ids, ts)
    }

    /// Append a `RuntimeUpdate` system notice and produce its [`WalEvent`].
    pub fn push_runtime_update(
        &mut self,
        content: String,
        config: WalConfigSnapshot,
        ts: &str,
    ) -> WalEvent {
        let turn_id = self.alloc_turn_id();
        let node_id = self.alloc_node_id();
        let parent_id = self.current_parent_id();
        let wal_event = WalEvent::RuntimeUpdate {
            id: node_id,
            parent_id,
            turn_id,
            ts: ts.into(),
            content: content.clone(),
            config,
        };
        if self.tree_mode {
            self.head_id = node_id;
        }
        self.messages.push(IrMessage::system(
            turn_id,
            format!("<runtime_update>{content}</runtime_update>"),
        ));
        self.meta.push(EntryMeta {
            node_id,
            entry_usage: TokenUsage::default(),
        });
        wal_event
    }

    /// Commit a validated tail fold (`aclr -t`) onto the active lineage and return the [`FoldCommit`].
    pub fn commit_fold(
        &mut self,
        aligned_from: u64,
        to_turn: u64,
        summary: String,
        fold_usage: Option<TokenUsage>,
        ts: &str,
    ) -> FoldCommit {
        let normalized_fold_usage = fold_usage.map(|u| u.normalized_5());
        if let Some(ref fu) = normalized_fold_usage {
            self.run_usage.add_assign(fu);
            self.session_usage.add_assign(fu);
        }

        let mut kept_msgs = Vec::with_capacity(self.messages.len());
        let mut kept_meta = Vec::with_capacity(self.meta.len());
        let mut pruned_total = TokenUsage::default();
        for (msg, em) in self.messages.drain(..).zip(self.meta.drain(..)) {
            if msg.turn_id() < aligned_from {
                kept_msgs.push(msg);
                kept_meta.push(em);
            } else {
                pruned_total.add_assign(&em.entry_usage);
            }
        }
        self.assistant_usages.retain(|&tid, _| tid < aligned_from);

        let pruned_usage = if self.tree_mode && !pruned_total.is_zero() {
            Some(pruned_total.normalized_5())
        } else {
            None
        };
        let anchor_parent_id = if self.tree_mode {
            kept_meta.last().and_then(|e| e.node_id)
        } else {
            None
        };
        let fold_node_id = self.alloc_node_id();
        let wal_event = WalEvent::Fold {
            id: fold_node_id,
            parent_id: anchor_parent_id,
            ts: ts.into(),
            from_turn: aligned_from,
            to_turn,
            summary: summary.clone(),
            fold_usage: normalized_fold_usage,
            pruned_usage,
        };
        if self.tree_mode {
            self.head_id = fold_node_id;
        }
        let mut fold_entry_usage = pruned_total;
        if let Some(ref fu) = normalized_fold_usage {
            fold_entry_usage.add_assign(fu);
        }
        kept_msgs.push(IrMessage::user(
            aligned_from,
            format!("<folded turns=\"{aligned_from}..{to_turn}\">{summary}</folded>"),
        ));
        kept_meta.push(EntryMeta {
            node_id: fold_node_id,
            entry_usage: fold_entry_usage,
        });
        self.messages = kept_msgs;
        self.meta = kept_meta;

        FoldCommit {
            wal_event,
            from_turn: aligned_from,
            to_turn,
            node_id: fold_node_id,
            parent_id: anchor_parent_id,
            fold_usage: normalized_fold_usage,
        }
    }

    /// Replace the active window with a completed full compaction checkpoint.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_compaction(
        &mut self,
        new_entries: Vec<(IrMessage, EntryMeta)>,
        checkpoint_turn_id: u64,
        next_turn_id: u64,
        head_id: Option<u64>,
        next_node_id: u64,
        compact_usage: Option<TokenUsage>,
        cumulative_usage: TokenUsage,
    ) {
        self.messages.clear();
        self.meta.clear();
        for (m, em) in new_entries {
            self.messages.push(m);
            self.meta.push(em);
        }
        self.assistant_usages.clear();
        self.last_checkpoint_turn = checkpoint_turn_id;
        self.next_turn_id = next_turn_id;
        if self.tree_mode {
            self.head_id = head_id;
            self.next_node_id = next_node_id;
        }
        if let Some(ref cu) = compact_usage {
            self.run_usage.add_assign(cu);
        }
        self.session_usage = cumulative_usage;
    }
}

/// Compute the longest prefix length of `messages` whose tail is strictly closed
/// (no dangling `assistant(tool_calls)`, empty assistant turn, or partial/orphan `tool` run).
pub fn last_closed_message_len(messages: &[IrMessage]) -> usize {
    let mut end = messages.len();
    while end > 0 {
        match &messages[end - 1] {
            IrMessage::Assistant {
                text, tool_calls, ..
            } => {
                let has_text = text.as_deref().is_some_and(|t| !t.is_empty());
                if !tool_calls.is_empty() || !has_text {
                    end -= 1;
                    continue;
                }
                return end;
            }
            IrMessage::Tool { .. } => {
                let mut tool_start = end;
                while tool_start > 0 && matches!(messages[tool_start - 1], IrMessage::Tool { .. }) {
                    tool_start -= 1;
                }
                if tool_start > 0
                    && let IrMessage::Assistant { tool_calls, .. } = &messages[tool_start - 1]
                    && !tool_calls.is_empty()
                {
                    let expected: BTreeSet<&str> =
                        tool_calls.iter().map(|tc| tc.id.as_str()).collect();
                    let mut seen = BTreeSet::new();
                    let mut has_orphan = false;
                    for msg in &messages[tool_start..end] {
                        if let IrMessage::Tool { tool_call_id, .. } = msg {
                            if expected.contains(tool_call_id.as_str()) {
                                seen.insert(tool_call_id.as_str());
                            } else {
                                has_orphan = true;
                                break;
                            }
                        }
                    }
                    if !has_orphan && seen.len() == expected.len() {
                        return end;
                    }
                    end = tool_start - 1;
                    continue;
                }
                end = tool_start;
                continue;
            }
            _ => return end,
        }
    }
    0
}

/// Align `requested_from_turn` downward to satisfy Tool-Pair Closure (RFC §5.1).
pub fn align_fold_from_turn(messages: &[IrMessage], requested_from_turn: u64) -> u64 {
    let mut aligned = requested_from_turn;

    if let Some(idx) = messages.iter().position(|m| m.turn_id() >= aligned)
        && matches!(messages[idx], IrMessage::Tool { .. })
    {
        let mut j = idx;
        while j > 0 {
            j -= 1;
            match &messages[j] {
                IrMessage::Tool { .. } => continue,
                IrMessage::Assistant {
                    turn_id,
                    tool_calls,
                    ..
                } if !tool_calls.is_empty() => {
                    aligned = aligned.min(*turn_id);
                    break;
                }
                _ => break,
            }
        }
    }

    if let Some(last_kept) = messages.iter().rev().find(|m| m.turn_id() < aligned)
        && let IrMessage::Assistant {
            turn_id,
            tool_calls,
            ..
        } = last_kept
        && !tool_calls.is_empty()
    {
        aligned = aligned.min(*turn_id);
    }

    aligned
}

/// Compute current effective context watermark `T_cur` per RFC §5.1.
pub fn estimate_context_tokens(
    messages: &[IrMessage],
    assistant_usages: &BTreeMap<u64, TokenUsage>,
) -> u64 {
    if let Some((idx, base_usage)) = messages.iter().enumerate().rev().find_map(|(i, m)| {
        if let IrMessage::Assistant { turn_id, .. } = m {
            assistant_usages.get(turn_id).map(|u| (i, *u))
        } else {
            None
        }
    }) {
        let base = base_usage
            .input_tokens
            .saturating_add(base_usage.output_tokens);
        let tail_bytes: u64 = messages[idx + 1..]
            .iter()
            .filter_map(|m| serde_json::to_string(m).ok())
            .map(|s| s.len() as u64)
            .sum();
        base.saturating_add(tail_bytes.div_ceil(3))
    } else {
        let total_bytes: u64 = messages
            .iter()
            .filter_map(|m| serde_json::to_string(m).ok())
            .map(|s| s.len() as u64)
            .sum();
        total_bytes.div_ceil(3)
    }
}
