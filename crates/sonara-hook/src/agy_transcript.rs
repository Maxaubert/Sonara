//! Antigravity CLI (`agy`) transcript reader.
//!
//! Unlike Claude Code, AGY's `Stop` hook payload does not carry
//! `last_assistant_message`; it provides `transcriptPath` pointing to the
//! conversation's compact `transcript.jsonl` (with a sibling
//! `transcript_full.jsonl` holding unclipped fields whenever a row sets
//! `truncated_fields`).
//!
//! Each turn starts at the latest `USER_INPUT` (or `CHECKPOINT`) row, or at
//! the first response after a `SYSTEM_MESSAGE` that follows the final reply
//! (it wakes the agent).
//! Within that turn, `PLANNER_RESPONSE` rows carry optional visible `content`,
//! optional internal `thinking` (never spoken as a reply), and optional
//! `tool_calls`. This module reads the tail of `transcript.jsonl` statelessly
//! and extracts:
//! - `StopText { reply, before_reply }` for `Stop`
//! - optional question lead-in text for `PreToolUse` `ask_question`.
use crate::transcript::{read_tail, Lead};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Visible text extracted from the current turn of an AGY transcript at `Stop`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StopText {
    /// Final visible reply of the turn.
    pub reply: Option<String>,
    /// Earlier visible prose in the same turn paired with non-question tool calls.
    pub before_reply: Option<String>,
}

#[derive(Debug, Clone)]
struct Candidate {
    step_index: Option<i64>,
    content: String,
    truncated: bool,
}

fn has_truncated_content(row: &Value) -> bool {
    row.get("truncated_fields")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("content")))
}

fn tool_calls(row: &Value) -> &[Value] {
    row.get("tool_calls")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn is_ask_question(calls: &[Value]) -> bool {
    calls
        .iter()
        .any(|c| c.get("name").and_then(Value::as_str) == Some("ask_question"))
}

/// Resolve a candidate's full content from `transcript_full.jsonl` when the
/// compact row marked `"content"` as truncated.
fn resolve_candidate(c: Candidate, full_path: Option<&Path>) -> Option<String> {
    if c.truncated {
        if let (Some(idx), Some(fp)) = (c.step_index, full_path) {
            if let Some(full) = full_content_for_step(fp, idx) {
                let trimmed = full.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    let trimmed = c.content.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Sibling `transcript_full.jsonl` beside a compact `transcript.jsonl`.
fn sibling_full(path: &Path) -> Option<PathBuf> {
    if path.file_name().and_then(|n| n.to_str()) != Some("transcript.jsonl") {
        return None;
    }
    let full = path.with_file_name("transcript_full.jsonl");
    full.is_file().then_some(full)
}

fn full_content_for_step(full_path: &Path, step_index: i64) -> Option<String> {
    let tail = read_tail(full_path)?;
    full_content_from(&tail, step_index)
}

fn full_content_from(tail: &str, step_index: i64) -> Option<String> {
    tail.lines().rev().find_map(|line| {
        let row: Value = serde_json::from_str(line).ok()?;
        if row.get("step_index").and_then(Value::as_i64) != Some(step_index) {
            return None;
        }
        row.get("content")
            .and_then(Value::as_str)
            .map(str::to_string)
    })
}

fn extract_stop_candidates(tail: &str) -> (Option<Candidate>, Option<Candidate>) {
    let mut final_prose: Option<Candidate> = None;
    let mut last_with_tools: Option<Candidate> = None;
    let mut last_any: Option<Candidate> = None;
    // A system message came after the final reply.
    let mut woken = false;

    for line in tail.lines() {
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let kind = row.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "USER_INPUT" | "CHECKPOINT" => {
                woken = false;
                final_prose = None;
                last_with_tools = None;
                last_any = None;
            }
            // One after the final reply (a background task ended) wakes the
            // agent. The reply counts until the agent goes on: its own
            // `Stop` may read the file only now.
            "SYSTEM_MESSAGE" => woken = final_prose.is_some(),
            "PLANNER_RESPONSE" => {
                if std::mem::take(&mut woken) {
                    final_prose = None;
                    last_with_tools = None;
                    last_any = None;
                }
                let content = row.get("content").and_then(Value::as_str).unwrap_or("");
                let truncated = has_truncated_content(&row);
                if content.trim().is_empty() && !truncated {
                    continue;
                }
                let cand = Candidate {
                    step_index: row.get("step_index").and_then(Value::as_i64),
                    content: content.to_string(),
                    truncated,
                };
                let calls = tool_calls(&row);
                if calls.is_empty() {
                    final_prose = Some(cand.clone());
                } else if !is_ask_question(calls) {
                    last_with_tools = Some(cand.clone());
                }
                last_any = Some(cand);
            }
            _ => {}
        }
    }

    match final_prose {
        Some(reply) => (Some(reply), last_with_tools),
        None => (last_any, None),
    }
}

/// Pure stop-text extraction from compact `tail` and optional full-transcript `full_tail`.
pub fn stop_text_from(tail: &str, full_tail: Option<&str>) -> StopText {
    let (reply_cand, before_cand) = extract_stop_candidates(tail);
    let resolve = |c: Candidate| -> Option<String> {
        if c.truncated {
            if let (Some(idx), Some(ft)) = (c.step_index, full_tail) {
                if let Some(full) = full_content_from(ft, idx) {
                    let t = full.trim();
                    if !t.is_empty() {
                        return Some(t.to_string());
                    }
                }
            }
        }
        let t = c.content.trim();
        (!t.is_empty()).then(|| t.to_string())
    };
    let reply = reply_cand.and_then(resolve);
    let before_reply = if reply.is_some() {
        before_cand.and_then(resolve)
    } else {
        None
    };
    StopText {
        reply,
        before_reply,
    }
}

/// Extract the current turn's visible reply (and optional earlier prose before
/// tools) from an AGY transcript on disk.
pub fn stop_text(path: &Path) -> StopText {
    let Some(tail) = read_tail(path) else {
        return StopText::default();
    };
    let (reply_cand, before_cand) = extract_stop_candidates(&tail);
    let needs_full = reply_cand.as_ref().is_some_and(|c| c.truncated)
        || before_cand.as_ref().is_some_and(|c| c.truncated);
    let full = needs_full.then(|| sibling_full(path)).flatten();
    let reply = reply_cand.and_then(|c| resolve_candidate(c, full.as_deref()));
    let before_reply = if reply.is_some() {
        before_cand.and_then(|c| resolve_candidate(c, full.as_deref()))
    } else {
        None
    };
    StopText {
        reply,
        before_reply,
    }
}

fn extract_question_lead_candidate(tail: &str) -> Option<Candidate> {
    let mut lead: Option<Candidate> = None;
    for line in tail.lines() {
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let kind = row.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "USER_INPUT" | "CHECKPOINT" => {
                lead = None;
            }
            "PLANNER_RESPONSE" => {
                let calls = tool_calls(&row);
                if !is_ask_question(calls) {
                    continue;
                }
                let content = row.get("content").and_then(Value::as_str).unwrap_or("");
                let truncated = has_truncated_content(&row);
                if content.trim().is_empty() && !truncated {
                    lead = None;
                } else {
                    lead = Some(Candidate {
                        step_index: row.get("step_index").and_then(Value::as_i64),
                        content: content.to_string(),
                        truncated,
                    });
                }
            }
            _ => {}
        }
    }
    lead
}

/// Pure lead-in lookup for `ask_question` from an AGY transcript tail.
pub fn lead_in_from(tail: &str, full_tail: Option<&str>) -> Lead {
    let Some(c) = extract_question_lead_candidate(tail) else {
        return Lead::None;
    };
    if c.truncated {
        if let (Some(idx), Some(ft)) = (c.step_index, full_tail) {
            if let Some(full) = full_content_from(ft, idx) {
                let t = full.trim();
                if !t.is_empty() {
                    return Lead::Text(t.to_string());
                }
            }
        }
    }
    let t = c.content.trim();
    if t.is_empty() {
        Lead::None
    } else {
        Lead::Text(t.to_string())
    }
}

/// Look up optional visible prose paired with the current turn's `ask_question`.
pub fn look_question_lead_in(path: &Path) -> Lead {
    let Some(tail) = read_tail(path) else {
        return Lead::None;
    };
    let Some(c) = extract_question_lead_candidate(&tail) else {
        return Lead::None;
    };
    let full = c.truncated.then(|| sibling_full(path)).flatten();
    match resolve_candidate(c, full.as_deref()) {
        Some(text) => Lead::Text(text),
        None => Lead::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lines(rows: &[Value]) -> String {
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn extracts_final_planner_content_and_ignores_thinking() {
        let tail = lines(&[
            json!({"step_index": 1, "type": "USER_INPUT", "content": "hi"}),
            json!({"step_index": 2, "type": "PLANNER_RESPONSE", "thinking": "internal thoughts only"}),
            json!({"step_index": 3, "type": "PLANNER_RESPONSE", "thinking": "more thought", "content": "Done."}),
        ]);
        let st = stop_text_from(&tail, None);
        assert_eq!(st.reply.as_deref(), Some("Done."));
        assert_eq!(st.before_reply, None);
    }

    #[test]
    fn ignores_thinking_only_turn() {
        let tail = lines(&[
            json!({"step_index": 1, "type": "USER_INPUT", "content": "hi"}),
            json!({"step_index": 2, "type": "PLANNER_RESPONSE", "thinking": "secret reasoning"}),
        ]);
        let st = stop_text_from(&tail, None);
        assert_eq!(st.reply, None);
        assert_eq!(st.before_reply, None);
    }

    #[test]
    fn resets_on_new_user_input_and_captures_before_reply() {
        let tail = lines(&[
            json!({"step_index": 1, "type": "USER_INPUT", "content": "first"}),
            json!({"step_index": 2, "type": "PLANNER_RESPONSE", "content": "old reply"}),
            json!({"step_index": 3, "type": "USER_INPUT", "content": "second"}),
            json!({
                "step_index": 4,
                "type": "PLANNER_RESPONSE",
                "content": "Checking the tests now.",
                "tool_calls": [{"name": "run_command", "args": {"CommandLine": "cargo test"}}]
            }),
            json!({"step_index": 5, "type": "GENERIC", "content": "ok"}),
            json!({"step_index": 6, "type": "PLANNER_RESPONSE", "content": "All tests pass."}),
        ]);
        let st = stop_text_from(&tail, None);
        assert_eq!(st.reply.as_deref(), Some("All tests pass."));
        assert_eq!(st.before_reply.as_deref(), Some("Checking the tests now."));
    }

    #[test]
    fn a_woken_run_without_prose_does_not_send_the_reply_before_it() {
        let call = json!([{"name": "run_command", "args": {}}]);
        let mut rows = vec![
            json!({"step_index": 1, "type": "USER_INPUT", "content": "go"}),
            json!({"step_index": 2, "type": "PLANNER_RESPONSE", "content": "Starting.", "tool_calls": call}),
            json!({"step_index": 3, "type": "SYSTEM_MESSAGE", "content": "in the run"}),
            json!({"step_index": 4, "type": "PLANNER_RESPONSE", "content": "Old reply."}),
        ];
        // A system message in the middle of a run changes nothing.
        let st = stop_text_from(&lines(&rows), None);
        assert_eq!(st.reply.as_deref(), Some("Old reply."));
        assert_eq!(st.before_reply.as_deref(), Some("Starting."));
        // One after the reply wakes the agent: what follows is a new run.
        // Until then it may have come before the reply's own Stop hook read
        // the file, which must not lose the reply.
        rows.push(json!({"step_index": 5, "type": "SYSTEM_MESSAGE", "content": "task done"}));
        let st = stop_text_from(&lines(&rows), None);
        assert_eq!(st.reply.as_deref(), Some("Old reply."));
        assert_eq!(st.before_reply.as_deref(), Some("Starting."));
        rows.push(json!({"step_index": 6, "type": "PLANNER_RESPONSE", "tool_calls": call}));
        assert_eq!(stop_text_from(&lines(&rows), None), StopText::default());
        rows.pop();
        rows.push(json!({"step_index": 6, "type": "PLANNER_RESPONSE", "content": "New text.", "tool_calls": call}));
        let st = stop_text_from(&lines(&rows), None);
        assert_eq!(st.reply.as_deref(), Some("New text."));
        assert_eq!(st.before_reply, None);
    }

    #[test]
    fn resolves_truncated_content_from_full_transcript() {
        let compact = lines(&[
            json!({"step_index": 10, "type": "USER_INPUT", "content": "explain"}),
            json!({
                "step_index": 11,
                "type": "PLANNER_RESPONSE",
                "content": "Shortened...",
                "truncated_fields": ["content"]
            }),
        ]);
        let full = lines(&[
            json!({"step_index": 10, "type": "USER_INPUT", "content": "explain"}),
            json!({"step_index": 11, "type": "PLANNER_RESPONSE", "content": "Full untruncated answer."}),
        ]);
        let st = stop_text_from(&compact, Some(&full));
        assert_eq!(st.reply.as_deref(), Some("Full untruncated answer."));
    }

    #[test]
    fn reads_sibling_transcript_full_from_disk() {
        let dir = std::env::temp_dir().join(format!("sonara-agy-t-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let compact = dir.join("transcript.jsonl");
        let full = dir.join("transcript_full.jsonl");
        std::fs::write(
            &compact,
            lines(&[
                json!({"step_index": 1, "type": "USER_INPUT", "content": "q"}),
                json!({"step_index": 2, "type": "PLANNER_RESPONSE", "content": "clip", "truncated_fields": ["content"]}),
            ]),
        )
        .unwrap();
        std::fs::write(
            &full,
            lines(&[
                json!({"step_index": 2, "type": "PLANNER_RESPONSE", "content": "Complete text from full log."}),
            ]),
        )
        .unwrap();
        let st = stop_text(&compact);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(st.reply.as_deref(), Some("Complete text from full log."));
    }

    #[test]
    fn extracts_lead_in_paired_with_ask_question() {
        let tail = lines(&[
            json!({"step_index": 1, "type": "USER_INPUT", "content": "plan"}),
            json!({
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "content": "Here is the plan before we proceed.",
                "tool_calls": [{"name": "ask_question", "args": {"questions": "[]"}}]
            }),
        ]);
        assert_eq!(
            lead_in_from(&tail, None),
            Lead::Text("Here is the plan before we proceed.".into())
        );
    }
}
