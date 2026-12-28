use agent_protocol::IdGenerator;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tracing;

use crate::application::{AgentApplication, CompletionDecision};
use crate::checkpoint::{
    repair_dangling_tool_calls, CallKey, Checkpoint, LatestCall, Progress, RepeatCount,
    CHECKPOINT_VERSION, TERMINAL_EVENT_TYPES,
};
use crate::ledger::{InMemoryLedger, LedgerEvent};
use crate::limits::Limits;
use crate::model::{
    CanonicalModelRequest, ConversationMessage, ModelAction, ModelProvider, ToolCallRecord,
    UsageRecord,
};
use crate::tools::ToolCatalog;

const UNTRUSTED_REPOSITORY_CONTENT_MARKER: &str = "[untrusted repository content]";

pub struct SessionCoordinator<A, P, I> {
    app: A,
    provider: P,
    id_gen: I,
    catalog: ToolCatalog,
    ledger: InMemoryLedger,
    limits: Limits,
    checkpoint_sink: Option<CheckpointSink>,
    resume: Option<Checkpoint>,
}

struct CheckpointSink {
    path: std::path::PathBuf,
    fingerprint: crate::checkpoint::RequestFingerprint,
}

impl<A, P, I> SessionCoordinator<A, P, I>
where
    A: AgentApplication,
    P: ModelProvider,
    I: IdGenerator,
{
    pub fn new(app: A, provider: P, id_gen: I, catalog: ToolCatalog, limits: Limits) -> Self {
        Self {
            app,
            provider,
            id_gen,
            catalog,
            ledger: InMemoryLedger::with_path(limits.ledger_path.as_ref()),
            limits,
            checkpoint_sink: None,
            resume: None,
        }
    }

    /// Persist a checkpoint to `path` after every turn and whenever the
    /// session stops early.  `fingerprint` identifies the request so a
    /// checkpoint can never be resumed against a different one.  A completed
    /// session removes its checkpoint.
    pub fn with_checkpoint(mut self, path: std::path::PathBuf, fingerprint: crate::checkpoint::RequestFingerprint) -> Self {
        self.checkpoint_sink = Some(CheckpointSink { path, fingerprint });
        self
    }

    /// Continue a previous session instead of starting over.  Limits are
    /// compared against the cumulative counters in the checkpoint, so the
    /// caller grants more room by raising them.
    pub fn resume_from(mut self, checkpoint: Checkpoint) -> Self {
        self.resume = Some(checkpoint);
        self
    }

    pub fn run(self, request: A::Request) -> A::Result {
        self.run_full(request, None).0
    }

    pub fn run_full(
        mut self,
        request: A::Request,
        cancel: Option<&AtomicBool>,
    ) -> (A::Result, Vec<LedgerEvent>) {
        self.app
            .validate_request(&request)
            .expect("request validation failed");

        let init = self
            .app
            .initialize(&request)
            .expect("initialization failed");
        let mut state = init.initial_state;

        // Resolve requested tools against the catalog
        let tool_descriptions: Vec<_> = init
            .requested_tools
            .iter()
            .filter_map(|name| self.catalog.get(name).map(|t| t.description()))
            .collect();

        let mut latest_tool_call_ids: HashMap<(String, String), String> = HashMap::new();
        let mut repeat_counts: HashMap<(String, String), u32> = HashMap::new();
        let mut unmet_feedback: Option<String> = None;

        // -- Budget counters (cumulative across resumed attempts) --
        let mut turn = 0u32;
        let mut tool_call_count = 0u32;
        let mut completion_attempt_count = 0u32;
        let mut session_id = self.id_gen.next_id();
        let mut history: Vec<ConversationMessage> = Vec::new();
        let mut usage = UsageRecord {
            input_tokens: 0,
            output_tokens: 0,
            estimated_cost_usd: None,
        };

        if let Some(cp) = self.resume.take() {
            // Rebuild application state from the ledger, skipping the events
            // that ended the earlier attempt so its terminal reason does not
            // carry over.  The full event trail is still restored.
            for event in cp
                .events
                .iter()
                .filter(|e| !TERMINAL_EVENT_TYPES.contains(&e.event_type.as_str()))
            {
                state = self.app.reduce_event(&state, event);
            }
            self.ledger.restore(cp.events);
            session_id = cp.session_id;
            turn = cp.turn;
            tool_call_count = cp.tool_call_count;
            completion_attempt_count = cp.completion_attempt_count;
            usage = cp.usage;
            history = cp.history;
            repair_dangling_tool_calls(&mut history);
            for c in cp.latest_tool_calls {
                latest_tool_call_ids.insert((c.key.tool, c.key.arguments), c.action_id);
            }
            for r in cp.repeat_counts {
                repeat_counts.insert((r.key.tool, r.key.arguments), r.count);
            }
            tracing::info!(turn, tool_call_count, "resuming session from checkpoint");
            self.append_event_with_details(
                &session_id,
                turn,
                "",
                "kernel.session_resumed",
                Some(format!(
                    "turn={} tool_calls={} completion_attempts={} (limits: turns={} tool_calls={})",
                    turn,
                    tool_call_count,
                    completion_attempt_count,
                    self.limits.max_turns,
                    self.limits.max_tool_calls
                )),
            );
        }

        // The wall-clock budget is per attempt, not cumulative.
        let session_deadline = self
            .limits
            .wall_clock_budget
            .map(|budget| Instant::now() + budget);

        // Main Loop.  Every exit is a `break 'run` carrying the event type that
        // ended the session, so checkpointing happens in exactly one place.
        let stop: &'static str = 'run: loop {
            turn += 1;

            // Check for cancellation before starting a new turn
            if let Some(token) = cancel {
                if token.load(Ordering::Relaxed) {
                    tracing::warn!(turn, "session cancelled by external request");
                    let event = self.append_event_with_details(
                        &session_id,
                        turn,
                        "",
                        "kernel.session_cancelled",
                        Some("cancelled by external request".into()),
                    );
                    state = self.app.reduce_event(&state, &event);
                    turn -= 1;
                    break 'run "kernel.session_cancelled";
                }
            }

            if turn > self.limits.max_turns {
                let event = self.append_event_with_details(
                    &session_id,
                    turn,
                    "",
                    "kernel.session_limit_exceeded",
                    Some(format!("exceeded max turns ({})", self.limits.max_turns)),
                );
                state = self.app.reduce_event(&state, &event);
                // No work was done for this turn; do not charge it.
                turn -= 1;
                break 'run "kernel.session_limit_exceeded";
            }

            // A resumed session may already be over a token/cost budget (for
            // example resumed with an unchanged or lower limit); stop before
            // paying for another generation.
            if let Some(reason) = budget_exhaustion(&self.limits, &usage) {
                let event = self.append_event_with_details(
                    &session_id,
                    turn,
                    "",
                    "kernel.session_budget_exhausted",
                    Some(reason.join("; ")),
                );
                state = self.app.reduce_event(&state, &event);
                turn -= 1;
                break 'run "kernel.session_budget_exhausted";
            }

            // Build model request from app state + available tools.
            let instructions = self.app.build_system_instructions(&state);
            let context = self.app.build_context(&state);

            // Truncate history by complete turns when exceeding budget.
            // A "turn" = one Assitant message + all following Tool/User messages
            // until next Assistant message.
            compact_history(&mut history);

            let model_request = CanonicalModelRequest {
                instructions,
                context,
                tools: tool_descriptions.clone(),
                history: history.clone(),
            };

            self.append_event(&session_id, turn, "", "kernel.model_started");
            tracing::info!(turn, "model started");

            // Call the model
            let generation = match session_deadline {
                Some(deadline) => self
                    .provider
                    .generate_with_deadline(&model_request, deadline),
                None => self.provider.generate(&model_request),
            };
            let response = match generation {
                Ok(r) => r,
                Err(e) => {
                    if session_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        let event = self.append_event(&session_id, turn, "", "kernel.session_budget_exhausted");
                        state = self.app.reduce_event(&state, &event);
                        break 'run "kernel.session_budget_exhausted";
                    }
                    tracing::warn!(turn, error = ?e, "model failed");
                    let failed = self.append_event_with_details(
                        &session_id,
                        turn,
                        "",
                        "kernel.model_failed",
                        Some(serde_json::json!({"category": match &e {
                            crate::model::ModelError::Authentication(_) => "authentication",
                            crate::model::ModelError::Network(_) | crate::model::ModelError::Timeout(_) => "network",
                            crate::model::ModelError::RateLimit(_) => "rate_limit",
                            crate::model::ModelError::PaymentRequired => "payment_required",
                            crate::model::ModelError::ApiError(_) => "provider",
                        }}).to_string()),
                    );
                    // The typed failure reason lives in the model_failed event.
                    state = self.app.reduce_event(&state, &failed);
                    let event = self.append_event(&session_id, turn, "", "kernel.session_indeterminate");
                    state = self.app.reduce_event(&state, &event);
                    break 'run "kernel.session_indeterminate";
                }
            };

            if let Some(record) = response.usage() {
                usage.input_tokens += record.input_tokens;
                usage.output_tokens += record.output_tokens;
                usage.estimated_cost_usd =
                    match (usage.estimated_cost_usd, record.estimated_cost_usd) {
                        (Some(total), Some(cost)) => Some(total + cost),
                        (None, cost) => cost,
                        (total, None) => total,
                    };
            }

            if let Some(exhausted_budgets) = budget_exhaustion(&self.limits, &usage) {
                let event = self.append_event_with_details(
                    &session_id,
                    turn,
                    "",
                    "kernel.session_budget_exhausted",
                    Some(exhausted_budgets.join("; ")),
                );
                state = self.app.reduce_event(&state, &event);
                break 'run "kernel.session_budget_exhausted";
            }

            tracing::info!(turn, "model completed");
            self.append_event_with_details(
                &session_id,
                turn,
                "",
                "kernel.model_completed",
                response.reasoning.clone(),
            );

            // Record the assistant's actions in conversation history.
            let tool_calls: Vec<ToolCallRecord> = response
                .actions
                .iter()
                .filter_map(|action| match action {
                    ModelAction::ToolCall {
                        action_id,
                        tool,
                        arguments,
                    } => Some(ToolCallRecord {
                        id: action_id.clone(),
                        name: tool.clone(),
                        arguments: arguments.clone(),
                    }),
                    _ => None,
                })
                .collect();
            let completion_content: Option<String> =
                response.actions.iter().find_map(|action| match action {
                    ModelAction::CompletionRequest { payload, .. } => {
                        Some(serde_json::to_string(payload).unwrap_or_default())
                    }
                    _ => None,
                });
            let assistant_content = completion_content.clone().or_else(|| response.reasoning.clone());
            if !tool_calls.is_empty() || completion_content.is_some() {
                history.push(ConversationMessage::Assistant {
                    content: assistant_content,
                    tool_calls,
                });
            }

            // Added after the turn's tool results, never between them.
            let mut reminder: Option<String> = None;

            // Dispatch each action sequentially
            for action in response.actions {
                match action {
                    ModelAction::ToolCall {
                        action_id,
                        tool,
                        arguments,
                    } => {
                        tool_call_count += 1;
                        if tool_call_count > self.limits.max_tool_calls {
                            let event = self.append_event_with_details(
                                &session_id,
                                turn,
                                &action_id,
                                "kernel.session_limit_exceeded",
                                Some(format!(
                                    "exceeded max tool calls ({})",
                                    self.limits.max_tool_calls
                                )),
                            );
                            state = self.app.reduce_event(&state, &event);
                            // The over-limit call never ran; do not count it.
                            tool_call_count -= 1;
                            break 'run "kernel.session_limit_exceeded";
                        }

                        // Check for cancellation before executing a tool
                        if let Some(token) = cancel {
                            if token.load(std::sync::atomic::Ordering::Relaxed) {
                                tracing::warn!(turn, "session cancelled during tool dispatch");
                                let event = self.append_event_with_details(
                                    &session_id,
                                    turn,
                                    "",
                                    "kernel.session_cancelled",
                                    Some("cancelled by external request".into()),
                                );
                                state = self.app.reduce_event(&state, &event);
                                // The call was counted above but never ran.
                                tool_call_count -= 1;
                                break 'run "kernel.session_cancelled";
                            }
                        }
                        let tool_impl = match self.catalog.get(&tool) {
                            Some(t) => t,
                            None => {
                                history.push(ConversationMessage::Tool {
                                    tool_call_id: action_id.clone(),
                                    content: format!(
                                        "{}, Tool call {} for \"{}\" was rejected: no such tool is available.",
                                        UNTRUSTED_REPOSITORY_CONTENT_MARKER, action_id, tool
                                    ),
                                });
                                tracing::warn!(turn, action_id, tool = %tool, "tool rejected: no such tool is available");
                                self.append_event(
                                    &session_id,
                                    turn,
                                    &action_id,
                                    "kernel.action_rejected",
                                );
                                continue;
                            }
                        };

                        if let Err(msg) = tool_impl.validate_arguments(&arguments) {
                            history.push(ConversationMessage::Tool {
                                tool_call_id: action_id.clone(),
                                content: format!(
                                    "{}, Tool call {} for \"{}\" was rejected: invalid arguments: {}",
                                    UNTRUSTED_REPOSITORY_CONTENT_MARKER, action_id, tool, msg
                                ),
                            });
                            tracing::warn!(turn, action_id, tool= %tool, "tool rejected: invalid arguments");
                            self.append_event_with_details(
                                &session_id,
                                turn,
                                &action_id,
                                "kernel.action_rejected",
                                Some(format!("invalid arguments: {}", msg)),
                            );
                            // Do NOT call execute
                            continue;
                        }

                        let result = tool_impl.execute(&arguments);
                        // Set when this call completes a stall; the stall is
                        // reported only after the executed call is recorded.
                        let mut stalled_after: Option<u32> = None;
                        let call_key = (
                            tool.clone(),
                            serde_json::to_string(&arguments).unwrap_or_default(),
                        );

                        // If this tool was called before with teh same arguments, compact the
                        // earlier result to a pointer.  The latest result stays in full.
                        if let Some(prev_id) = latest_tool_call_ids.get(&call_key) {
                            for msg in history.iter_mut() {
                                if let ConversationMessage::Tool {
                                    tool_call_id,
                                    content,
                                } = msg
                                {
                                    if tool_call_id == prev_id {
                                        *content = format!(
                                            "[deduplicated: superseded by a later call to \"{}\" with the same arguments.]",
                                            tool
                                        );
                                        break;
                                    }
                                }
                            }

                            let count = repeat_counts.entry(call_key.clone()).or_insert(0);
                            *count += 1;
                            if *count >= self.limits.max_repeated_actions {
                                // A refused completion buys one reminder of
                                // what is still missing before the stall.
                                match unmet_feedback.take() {
                                    Some(feedback) => {
                                        *count -= 1;
                                        reminder = Some(format!(
                                            "You already have the result of this \"{}\" call. Do not repeat it: your last completion was rejected, so address this and complete. Feedback: {}",
                                            tool, feedback
                                        ));
                                    }
                                    None => stalled_after = Some(*count),
                                }
                            }
                        }

                        latest_tool_call_ids.insert(call_key, action_id.clone());

                        history.push(ConversationMessage::Tool {
                            tool_call_id: action_id.clone(),
                            content: format!(
                                "{} Tool call {} for \"{}\" completed with status {:?} and value: {}",
                                UNTRUSTED_REPOSITORY_CONTENT_MARKER, action_id, tool, result.status, result.value
                            ),
                        });

                        tracing::info!(turn, action_id, tool= %tool, "tool completed");

                        let tool_details = build_tool_event_details(&tool, &arguments, &result);
                        let event = self.append_event_with_details(
                            &session_id,
                            turn,
                            &action_id,
                            "kernel.tool_completed",
                            tool_details,
                        );

                        state = self.app.reduce_event(&state, &event);

                        if let Some(count) = stalled_after {
                            tracing::warn!(
                                turn,
                                tool = %tool,
                                repeated = count,
                                "session stalled: repeated identical tool calls"
                            );
                            let stall_event = self.append_event_with_details(
                                &session_id,
                                turn,
                                &action_id,
                                "kernel.session_stalled",
                                Some(format!(
                                    "repeated identical call to \"{}\" {} times",
                                    tool, count,
                                )),
                            );
                            state = self.app.reduce_event(&state, &stall_event);
                            break 'run "kernel.session_stalled";
                        }
                    }
                    ModelAction::CompletionRequest { action_id, payload } => {
                        completion_attempt_count += 1;
                        if completion_attempt_count > self.limits.max_completion_attempts {
                            let event = self.append_event_with_details(
                                &session_id,
                                turn,
                                &action_id,
                                "kernel.session_limit_exceeded",
                                Some(format!(
                                    "exceeded max completion attempts ({})",
                                    self.limits.max_completion_attempts
                                )),
                            );
                            state = self.app.reduce_event(&state, &event);
                            completion_attempt_count -= 1;
                            break 'run "kernel.session_limit_exceeded";
                        }

                        let completion = match self.app.parse_completion(&payload) {
                            Ok(c) => c,
                            Err(e) => {
                                tracing::warn!(turn, action_id, "completion rejected: parse error");
                                history.push(ConversationMessage::User {
                                    content: format!("Completion rejected. Parse error: {:?}", e),
                                });
                                self.append_event_with_details(
                                    &session_id,
                                    turn,
                                    &action_id,
                                    "kernel.completion_rejected",
                                    Some(format!("{:?}", e)),
                                );
                                continue;
                            }
                        };

                        match self.app.validate_completion(&state, &completion) {
                            CompletionDecision::Accepted => {
                                tracing::info!(turn, action_id, "completion accepted");
                                self.append_event(
                                    &session_id,
                                    turn,
                                    &action_id,
                                    "kernel.completion_accepted",
                                );
                                break 'run "kernel.completion_accepted";
                            }
                            CompletionDecision::RejectedRemediable {
                                feedback_for_model, ..
                            } => {
                                unmet_feedback = Some(
                                    feedback_for_model
                                        .iter()
                                        .map(|block| block.content.as_str())
                                        .collect::<Vec<_>>()
                                        .join("\n"),
                                );
                                for block in &feedback_for_model {
                                    history.push(ConversationMessage::User {
                                        content: format!(
                                            "Completion rejected. Feedback: {}",
                                            block.content
                                        ),
                                    });
                                }
                                tracing::warn!(turn, action_id, "completion rejected: remediable");
                                self.append_event(
                                    &session_id,
                                    turn,
                                    &action_id,
                                    "kernel.completion_rejected",
                                );
                                // Loop continues - feedback_for_model would be
                                // injected into next turn's context
                                // Note: completion_attempt_count was incremented,
                                // turn and tool_call_count are NOT reset
                            }
                            CompletionDecision::RejectedTerminal { .. } => {
                                tracing::warn!(turn, action_id, "completion rejected: terminal");
                                self.append_event(
                                    &session_id,
                                    turn,
                                    &action_id,
                                    "kernel.completion_rejected",
                                );
                                break 'run "kernel.completion_rejected";
                            }
                            CompletionDecision::Paused => {
                                // V1: Not supported, end session
                                break 'run "kernel.session_paused";
                            }
                        }
                    }

                    // V1: reject unsupported action kinds
                    ModelAction::PauseRequest { action_id, .. } => {
                        self.append_event(&session_id, turn, &action_id, "kernel.action_rejected");
                    }
                    ModelAction::ApplicationAction { action_id, .. } => {
                        self.append_event(&session_id, turn, &action_id, "kernel.action_rejected");
                    }
                }
            }

            if let Some(content) = reminder {
                history.push(ConversationMessage::User { content });
            }

            // End of turn: persist progress so a crash or kill can be resumed.
            self.save_checkpoint(
                &session_id,
                turn,
                tool_call_count,
                completion_attempt_count,
                &usage,
                &history,
                &latest_tool_call_ids,
                &repeat_counts,
                None,
            );
        };

        // A session that stopped before finishing leaves a checkpoint that a
        // later invocation can resume; a finished one has nothing to resume.
        if stop == "kernel.completion_accepted" {
            self.discard_checkpoint();
        } else {
            self.save_checkpoint(
                &session_id,
                turn,
                tool_call_count,
                completion_attempt_count,
                &usage,
                &history,
                &latest_tool_call_ids,
                &repeat_counts,
                Some(stop),
            );
        }
        (
            self.app.build_terminal_result(&state, &usage),
            self.ledger.events().to_vec(),
        )
    }

    fn append_event(
        &mut self,
        session_id: &str,
        turn: u32,
        action_id: &str,
        event_type: &str,
    ) -> LedgerEvent {
        self.append_event_with_details(session_id, turn, action_id, event_type, None)
    }

    fn append_event_with_details(
        &mut self,
        session_id: &str,
        turn: u32,
        action_id: &str,
        event_type: &str,
        details: Option<String>,
    ) -> LedgerEvent {
        let execution_id = self.id_gen.next_id();
        self.ledger.append(LedgerEvent {
            event_type: event_type.into(),
            sequence: 0,
            session_id: session_id.into(),
            turn,
            action_id: action_id.into(),
            execution_id,
            details,
            prev_hash: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn save_checkpoint(
        &self,
        session_id: &str,
        turn: u32,
        tool_call_count: u32,
        completion_attempt_count: u32,
        usage: &UsageRecord,
        history: &[ConversationMessage],
        latest_tool_call_ids: &HashMap<(String, String), String>,
        repeat_counts: &HashMap<(String, String), u32>,
        stopped_by: Option<&str>,
    ) {
        let Some(sink) = &self.checkpoint_sink else {
            return;
        };
        let key = |(tool, arguments): &(String, String)| CallKey {
            tool: tool.clone(),
            arguments: arguments.clone(),
        };
        let mut history = history.to_vec();
        repair_dangling_tool_calls(&mut history);
        let checkpoint = Checkpoint {
            version: CHECKPOINT_VERSION,
            fingerprint: sink.fingerprint.value.clone(),
            fingerprint_parts: sink.fingerprint.parts.clone(),
            session_id: session_id.into(),
            turn,
            tool_call_count,
            completion_attempt_count,
            usage: usage.clone(),
            history,
            latest_tool_calls: latest_tool_call_ids
                .iter()
                .map(|(k, id)| LatestCall { key: key(k), action_id: id.clone() })
                .collect(),
            repeat_counts: repeat_counts
                .iter()
                .map(|(k, count)| RepeatCount { key: key(k), count: *count })
                .collect(),
            events: self.ledger.events().to_vec(),
            stopped_by: stopped_by.map(str::to_owned),
            progress: Progress {
                turns: turn,
                tool_calls: tool_call_count,
                distinct_tool_calls: latest_tool_call_ids.len() as u32,
                completion_attempts: completion_attempt_count,
            },
        };
        if let Err(error) = checkpoint.save(&sink.path) {
            // A failed checkpoint must never fail the review itself.
            tracing::warn!(%error, "failed to write checkpoint");
        }
    }

    fn discard_checkpoint(&self) {
        if let Some(sink) = &self.checkpoint_sink {
            let _ = std::fs::remove_file(&sink.path);
        }
    }

    // Expose the ledger for test assertions
    pub fn ledger(&self) -> &InMemoryLedger {
        &self.ledger
    }
}

fn budget_exhaustion(limits: &Limits, usage: &UsageRecord) -> Option<Vec<&'static str>> {
    let mut exhausted = Vec::new();
    if limits
        .max_input_tokens
        .is_some_and(|limit| usage.input_tokens > limit)
    {
        exhausted.push("input_tokens exceeded max_input_tokens");
    }
    if let (Some(limit), Some(cost)) = (limits.max_cost_usd, usage.estimated_cost_usd) {
        if cost > limit {
            exhausted.push("estimated_cost_usd exceeded max_cost_usd");
        }
    }
    (!exhausted.is_empty()).then_some(exhausted)
}

/// Build a JSON summary of a tall call fo rthe event details field.
/// This lets 'reduce_event` reconstruct what was inspected without access to
/// the conversation history.
fn build_tool_event_details(
    tool: &str,
    arguments: &serde_json::Value,
    result: &crate::tools::ToolResult,
) -> Option<String> {
    let mut summary = serde_json::json!({"tool": tool});
    summary["status"] = serde_json::Value::String(
        match result.status {
            crate::tools::ToolStatus::Succeeded => "Succeeded",
            crate::tools::ToolStatus::Failed => "Failed",
            crate::tools::ToolStatus::Denied => "Denied",
        }
        .into(),
    );
    if let Some(path) = arguments.get("path").and_then(|v| v.as_str()) {
        summary["path"] = serde_json::Value::String(path.into());
    }
    if let Some(query) = arguments.get("query").and_then(|v| v.as_str()) {
        summary["query"] = serde_json::Value::String(query.into());
    }
    if matches!(tool, "read_file" | "search_text") {
        for key in ["offset", "limit"] {
            if let Some(value) = arguments.get(key) {
                summary[key] = value.clone();
            }
        }
        // Validated offset 1 (including 1.0) is equivalent to the omitted default.
        let ranged = arguments.get("limit").is_some()
            || arguments.get("offset").and_then(|v| v.as_f64()).is_some_and(|n| n > 1.0);
        let file_scoped = tool == "read_file" || arguments.get("path").is_some();
        summary["scope"] = serde_json::json!(match (file_scoped, ranged) {
            (true, false) => "file",
            (true, true) => "file_range",
            (false, false) => "repository",
            (false, true) => "repository_line_ranges",
        });
        if tool == "read_file" {
            if let Some(content) = result.value.get("content").and_then(|v| v.as_str()) {
                summary["has_content"] = serde_json::json!(!content.is_empty());
            }
        }
    }
    if let Some(observed_head) = result.value.get("observed_head").and_then(|v| v.as_str()) {
        summary["observed_head"] = serde_json::json!(observed_head);
    }
    if let Some(content_id) = result.value.get("content_id").and_then(|v| v.as_str()) {
        summary["content_id"] = serde_json::Value::String(content_id.into());
    }
    if let Some(truncated) = result.value.get("truncated").and_then(|v| v.as_bool()) {
        summary["truncated"] = serde_json::Value::Bool(truncated);
    }
    if let Some(completeness) = result.value.get("completeness").and_then(|v| v.as_bool()) {
        summary["completeness"] = serde_json::Value::Bool(completeness);
    }
    if tool == "get_changed_files" || tool == "get_change_summary" {
        if let Some(changed_files) = result.value.get("files").and_then(|f| f.as_array()) {
            let paths: Vec<&str> = changed_files
                .iter()
                .filter_map(|f| f["path"].as_str())
                .collect();
            summary["changed_files"] = serde_json::json!(paths);
        }
    }
    Some(summary.to_string())
}

/// Maximum total byte count o tool result content before truncation
/// ~80KB ~= 20K tokens, leaving room for system prompt and model output,
const MAX_HISTORY_BYTES: usize = 80_000;

/// Tool results larger than this are eligibale for truncation.
const TRUNCATION_THRESHOLD_BYTES: usize = 2_000;

/// How many bytes to keep when truncating a large tool result.
const TRUNCATION_KEEP_BYTES: usize = 1_000;

/// Bytes of recent history to preserve in full (the model's working set).
const PRESERVED_RECENT_BYTES: usize = 20_000;

/// Compact conversation hustory by truncating old, large tool results.
///
/// Only Tool messages older than the preserved zone and larger than the
/// truncation threshold are truncated.  Assistant messages, User message,
/// dedupliated results, and recent results are left untouched
fn compact_history(history: &mut Vec<ConversationMessage>) {
    let total_bytes: usize = history
        .iter()
        .map(|msg| match msg {
            ConversationMessage::Tool { content, .. } => content.len(),
            _ => 0,
        })
        .sum();

    if total_bytes <= MAX_HISTORY_BYTES {
        return;
    }

    // Find the cutoff: iterate from the end, preserving the most recent
    // bytes up to PRESERVED_RECENT_BYTES.
    let mut accumulated = 0usize;
    let mut cutoff = history.len();
    for (i, msg) in history.iter().enumerate().rev() {
        if accumulated >= PRESERVED_RECENT_BYTES {
            cutoff = i + 1;
            break;
        }
        if let ConversationMessage::Tool { content, .. } = msg {
            accumulated += content.len();
        }
        cutoff = i;
    }

    // Truncate large Tool messages before the cutoff.
    for msg in history[..cutoff].iter_mut() {
        if let ConversationMessage::Tool { content, .. } = msg {
            if content.len() > TRUNCATION_THRESHOLD_BYTES && !content.starts_with("[deduplicated:")
            {
                let limit = content.len().min(TRUNCATION_KEEP_BYTES);
                let mut keep_end = limit;
                while !content.is_char_boundary(keep_end) {
                    keep_end -= 1;
                }
                let original_len = content.len();
                *content = format!(
                    "{}
[context-compacted: {} bytes trimmed from this earlier tool result to fit the context window. The full content was already received — do not re-call this tool unless you need the content again.]",
                    &content[..keep_end],
                    original_len.saturating_sub(keep_end)
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{build_tool_event_details, compact_history, TRUNCATION_KEEP_BYTES};
    use crate::tools::{ToolResult, ToolStatus};
    use serde_json::json;

    #[test]
    fn change_summary_event_details_include_changed_files() {
        let details = build_tool_event_details(
            "get_change_summary",
            &json!({}),
            &ToolResult {
                status: ToolStatus::Succeeded,
                value: json!({
                    "files": [
                        {"path": "src/main.rs"},
                        {"path": "src/lib.rs"}
                    ]
                }),
            },
        )
        .expect("tool details");

        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&details).expect("json"),
            json!({
                "status": "Succeeded",
                "tool": "get_change_summary",
                "changed_files": ["src/main.rs", "src/lib.rs"]
            })
        );
    }

    #[test]
    fn range_tool_event_details_preserve_scope_and_bounds() {
        for (tool, arguments, scope) in [
            ("read_file", json!({"path": "a"}), "file"),
            ("read_file", json!({"path": "a", "offset": 1}), "file"),
            ("read_file", json!({"path": "a", "offset": 2, "limit": 4}), "file_range"),
            ("search_text", json!({"query": "x"}), "repository"),
            ("search_text", json!({"query": "x", "offset": 1.0}), "repository"),
            ("search_text", json!({"query": "x", "limit": u64::MAX}), "repository_line_ranges"),
            ("search_text", json!({"query": "x", "offset": u64::MAX}), "repository_line_ranges"),
            ("search_text", json!({"query": "x", "path": "a"}), "file"),
            ("search_text", json!({"query": "x", "path": "a", "offset": 2.0}), "file_range"),
        ] {
            let details = build_tool_event_details(tool, &arguments, &ToolResult {
                status: ToolStatus::Succeeded,
                value: json!({"content": "line\n", "content_id": "full-id", "truncated": false, "completeness": true, "observed_head": "commit-id"}),
            }).unwrap();
            let summary: serde_json::Value = serde_json::from_str(&details).unwrap();
            assert_eq!(summary["scope"], scope);
            for key in ["path", "query", "offset", "limit"] {
                assert_eq!(summary.get(key), arguments.get(key));
            }
            assert_eq!(summary["content_id"], "full-id");
            assert_eq!(summary["observed_head"], "commit-id");
            assert_eq!(summary["completeness"], true);
            assert_eq!(summary["truncated"], false);
            assert!(summary.get("content").is_none());
            assert_eq!(summary["has_content"], if tool == "read_file" { json!(true) } else { json!(null) });
        }
    }

    #[test]
    fn range_tool_event_details_retain_empty_and_failed_evidence() {
        for status in [ToolStatus::Succeeded, ToolStatus::Denied, ToolStatus::Failed] {
            let expected_status = format!("{status:?}");
            let summary: serde_json::Value = serde_json::from_str(&build_tool_event_details(
                "read_file", &json!({"path": "a", "offset": 999}), &ToolResult {
                    status, value: json!({"content": "", "completeness": true}),
                },
            ).unwrap()).unwrap();
            assert_eq!(summary["has_content"], false);
            assert_eq!(summary["status"], expected_status);
            assert_eq!(summary["scope"], "file_range");
        }
        let summary: serde_json::Value = serde_json::from_str(&build_tool_event_details(
            "list_directory", &json!({"path": "src", "offset": 2, "limit": 5}),
            &ToolResult { status: ToolStatus::Succeeded, value: json!({}) },
        ).unwrap()).unwrap();
        assert_eq!(summary, json!({"tool": "list_directory", "status": "Succeeded", "path": "src"}));
    }

    #[test]
    fn compact_history_truncates_old_large_tool_results() {
        use crate::model::ConversationMessage;

        // 10 large old messages (10K each = 100K total) + 1 recent (5K).
        // Total = 105K > MAX_HISTORY_BYTES (80K), so truncation triggers.
        // Preserved zone (20K from end) covers the last 3 messages
        // (5K + 10K + 10K = 25K), so messages 0-7 are eligible.
        let mut history: Vec<ConversationMessage> = (0..10)
            .map(|i| ConversationMessage::Tool {
                tool_call_id: format!("old-{i}"),
                content: "x".repeat(10_000),
            })
            .collect();
        history.push(ConversationMessage::Tool {
            tool_call_id: "recent-1".into(),
            content: "z".repeat(5_000),
        });

        compact_history(&mut history);

        // Old messages (before preserved zone) should be truncated.
        assert!(
            matches!(&history[0], ConversationMessage::Tool { content, .. } if content.contains("[context-compacted:"))
        );
        assert!(
            matches!(&history[1], ConversationMessage::Tool { content, .. } if content.contains("[context-compacted:"))
        );
        // Recent message (within preserved zone) should be unchanged.
        assert!(
            matches!(&history[10], ConversationMessage::Tool { content, .. } if content.len() == 5_000 && !content.contains("[context-compacted:"))
        );
    }

    #[test]
    fn compact_history_preserves_short_results() {
        use crate::model::ConversationMessage;

        // 1 short old message + 9 large old messages (10K each) + 1 recent large.
        // Total = 100.5K > MAX_HISTORY_BYTES (80K), so truncation triggers.
        // Preserved zone (20K from end) covers the last 2 messages
        // (10K + 10K = 20K), so messages 0-9 are eligible.
        let mut history = vec![ConversationMessage::Tool {
            tool_call_id: "short-old".into(),
            content: "small result".into(),
        }];
        for i in 0..9 {
            history.push(ConversationMessage::Tool {
                tool_call_id: format!("large-old-{i}"),
                content: "x".repeat(10_000),
            });
        }
        history.push(ConversationMessage::Tool {
            tool_call_id: "recent-1".into(),
            content: "z".repeat(10_000),
        });

        compact_history(&mut history);

        // Short result should be unchanged (under TRUNCATION_THRESHOLD_BYTES).
        assert!(
            matches!(&history[0], ConversationMessage::Tool { content, .. } if content == "small result")
        );
        // Large old result should be truncated.
        assert!(
            matches!(&history[1], ConversationMessage::Tool { content, .. } if content.contains("[context-compacted:"))
        );
        // Recent message should be unchanged.
        assert!(
            matches!(&history[10], ConversationMessage::Tool { content, .. } if content.len() == 10_000 && !content.contains("[context-compacted:"))
        );
    }

    #[test]
    fn compact_history_skips_deduplicated_results() {
        use crate::model::ConversationMessage;

        let mut history = vec![
            ConversationMessage::Tool {
                tool_call_id: "dedup-1".into(),
                content: "[deduplicated: superseded by a later call]".repeat(500),
            },
            ConversationMessage::Tool {
                tool_call_id: "large-1".into(),
                content: "x".repeat(90_000),
            },
        ];

        compact_history(&mut history);

        // Deduplicated result should not be double-truncated.
        assert!(
            matches!(&history[0], ConversationMessage::Tool { content, .. } if !content.contains("[context-compacted:"))
        );
    }

    #[test]
    fn compact_history_noop_when_under_threshold() {
        use crate::model::ConversationMessage;

        let mut history = vec![ConversationMessage::Tool {
            tool_call_id: "1".into(),
            content: "small".into(),
        }];

        compact_history(&mut history);

        assert!(
            matches!(&history[0], ConversationMessage::Tool { content, .. } if content == "small")
        );
    }

    #[test]
    fn compact_history_truncates_at_byte_boundary_not_char_boundary() {
        use crate::model::ConversationMessage;

        // 4-byte UTF-8 characters (🎉 = U+1F389, 4 bytes in UTF-8).
        // 30,000 of them = 120,000 bytes. With the old char_indices().nth()
        // approach, the 1,000th character would be at byte offset 4,000,
        // keeping ~4KB instead of the intended ~1KB.
        let large_multi_byte: String = "🎉".repeat(30_000);

        // A second recent message pushes the large one outside the
        // preserved zone so it becomes eligible for truncation.
        let mut history = vec![
            ConversationMessage::Tool {
                tool_call_id: "old-multi-byte".into(),
                content: large_multi_byte,
            },
            ConversationMessage::Tool {
                tool_call_id: "recent".into(),
                content: "z".repeat(20_001),
            },
        ];

        compact_history(&mut history);

        if let ConversationMessage::Tool { content, .. } = &history[0] {
            let kept = content.split("\n[context-compacted:").next().unwrap();
            assert!(
                kept.len() <= TRUNCATION_KEEP_BYTES,
                "kept {} bytes, expected at most {}",
                kept.len(),
                TRUNCATION_KEEP_BYTES
            );
        }
    }
}
