//! Pure Canonical IR & WAL helper algorithms: closed-tail closure, fold alignment,
//! and RFC §5.1 context token watermark estimation.

use alloc::collections::{BTreeMap, BTreeSet};

use anix_proto::ir::IrMessage;
use anix_proto::provider::TokenUsage;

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
