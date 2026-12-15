use super::super::{BackendEvent, Command as BackendCommand, Delta, Failure, Job, MessageKind, ReplyKind, Response, SessionState, TaskUpdate, ToolCall, ToolResult, Update};
use anyhow::{Result, anyhow};
use serde_json::{Value, json};

pub(super) fn encode(command: BackendCommand) -> Result<Value> {
    Ok(match command {
        BackendCommand::Abort => json!({ "type": "abort" }),
        BackendCommand::NewSession => json!({ "type": "new_session" }),
        BackendCommand::SetThinkingLevel(level) => json!({ "type": "set_thinking_level", "level": level }),
        BackendCommand::SetModel { provider, model } => json!({ "type": "set_model", "provider": provider, "modelId": model }),
        BackendCommand::Prompt { id, message } => json!({ "id": id, "type": "prompt", "message": message, "streamingBehavior": "steer" }),
        BackendCommand::GetState { id: Some(id) } => json!({ "id": id, "type": "get_state" }),
        BackendCommand::GetState { id: None } => json!({ "type": "get_state" }),
        BackendCommand::GetStats => json!({ "type": "get_session_stats" }),
        BackendCommand::GetHistoryPage { cursor: Some(cursor) } => json!({ "type": "get_messages_page", "cursor": cursor }),
        BackendCommand::GetHistoryPage { cursor: None } => json!({ "type": "get_messages_page" }),
        BackendCommand::GetHistory => json!({ "type": "get_messages" }),
        BackendCommand::GetSubagents => json!({ "type": "get_subagents" }),
        BackendCommand::SetSessionName(name) => json!({ "type": "set_session_name", "name": name }),
        BackendCommand::Subscribe => json!({ "type": "set_subagent_subscription", "level": "events" }),
        BackendCommand::OpenSession(dir) => json!({ "type": "open_session", "sessionDir": dir }),
        BackendCommand::UiReply(reply) => {
            let Value::Object(mut fields) = reply.result else { return Err(anyhow!("dialog reply must be an object")) };
            fields.insert("type".to_owned(), Value::String("extension_ui_response".to_owned()));
            fields.insert("id".to_owned(), reply.id);
            Value::Object(fields)
        }
    })
}

fn required<'a>(value: &'a Value, key: &str) -> Result<&'a Value> {
    value.get(key).ok_or_else(|| anyhow!("Agent frame has no {key}: {value}"))
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value.get(key).and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Agent frame has missing or non-string field {key}: {value}"))
}

fn optional_text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn take(value: &mut Value, key: &str) -> Value {
    value.get_mut(key).map(Value::take).unwrap_or(Value::Null)
}

fn jobs(value: Option<&Value>) -> Vec<Job> {
    value.and_then(Value::as_array).into_iter().flatten().filter_map(|job| {
        let id = job.get("jobId").or_else(|| job.get("id")).and_then(Value::as_str)?.to_owned();
        Some(Job {
            id,
            running: job.get("status").and_then(Value::as_str) == Some("running"),
            command: matches!(job.get("type").and_then(Value::as_str), Some("bash" | "eval")),
            label: optional_text(job, "label"),
        })
    }).collect()
}

fn task(value: &Value, progress: bool) -> Result<TaskUpdate> {
    let detail = if progress { required(value, "progress")? } else { value };
    let index = required(value, "index")?.as_u64().ok_or_else(|| anyhow!("invalid task index: {value}"))?;
    let id = text(detail, "id")?.to_owned();
    let label = if progress {
        value.get("task").and_then(Value::as_str).or_else(|| value.get("agent").and_then(Value::as_str))
    } else {
        value.get("description").and_then(Value::as_str).or_else(|| value.get("task").and_then(Value::as_str))
            .or_else(|| value.get("agent").and_then(Value::as_str))
    }.unwrap_or(&id).to_owned();
    Ok(TaskUpdate {
        id,
        index: usize::try_from(index).map_err(|_| anyhow!("task index does not fit usize"))?,
        running: matches!(text(detail, "status")?, "started" | "running"),
        label,
        named: !progress && value.get("description").and_then(Value::as_str).is_some(),
        cost: if progress { detail.get("cost").and_then(Value::as_f64) } else { None },
        parent_tool_call_id: optional_text(value, "parentToolCallId"),
    })
}

fn tool_call(value: &mut Value) -> Result<ToolCall> {
    let name = text(value, "toolName")?.to_owned();
    let id = optional_text(value, "toolCallId");
    let intent = optional_text(value, "intent");
    let args = if value.get("args").is_some_and(Value::is_object) { take(value, "args") } else { Value::Null };
    Ok(ToolCall { id, name, args, intent })
}

fn tool_result(value: &mut Value) -> Result<ToolResult> {
    let name = text(value, "toolName")?.to_owned();
    let id = optional_text(value, "toolCallId");
    let failed = value.get("isError").and_then(Value::as_bool) == Some(true);
    let mut content = take(value, "result");
    let details = content.get("details");
    let asynchronous = details.and_then(|details| details.get("async")).filter(|value| value.is_object());
    let started_job = if !failed && asynchronous.and_then(|value| value.get("state")).and_then(Value::as_str) == Some("running")
        && matches!(asynchronous.and_then(|value| value.get("type")).and_then(Value::as_str), Some("bash" | "eval")) {
        asynchronous.and_then(|value| optional_text(value, "jobId"))
    } else { None };
    let active_jobs = if details.and_then(|details| details.get("op")).is_some() {
        jobs(details.and_then(|details| details.get("jobs")))
    } else { Vec::new() };
    let todos = if name == "todo" && !failed && details.and_then(|details| details.get("phases")).is_some_and(Value::is_array) {
        content.get_mut("details").map(|details| take(details, "phases"))
    } else { None };
    Ok(ToolResult { id, name, failed, content, started_job, jobs: active_jobs, todos })
}

fn reply_kind(command: &str) -> ReplyKind {
    match command {
        "open_session" => ReplyKind::OpenSession,
        "new_session" => ReplyKind::NewSession,
        "set_session_name" => ReplyKind::SetSessionName,
        "get_state" => ReplyKind::State,
        "get_session_stats" => ReplyKind::Stats,
        "get_messages_page" => ReplyKind::HistoryPage,
        "get_messages" => ReplyKind::History,
        "get_subagents" => ReplyKind::Subagents,
        "set_subagent_subscription" => ReplyKind::Subscribe,
        "set_model" => ReplyKind::SetModel,
        "set_thinking_level" => ReplyKind::SetThinkingLevel,
        _ => ReplyKind::Other,
    }
}

fn response(frame: &mut Value) -> Result<Response> {
    let kind = reply_kind(text(frame, "command")?);
    let request_id = optional_text(frame, "id");
    if frame.get("success").and_then(Value::as_bool) != Some(true) {
        let error = frame.get("error");
        let failure = if kind == ReplyKind::HistoryPage {
            match frame.get("code").and_then(Value::as_str) {
                Some("stale_cursor") => Failure::StaleHistory,
                Some("session_busy") => Failure::SessionBusy,
                _ if error.and_then(Value::as_str) == Some("Unknown command: get_messages_page") => Failure::HistoryPagingUnsupported,
                _ => Failure::Other,
            }
        } else { Failure::Other };
        if failure == Failure::Other { required(frame, "error")?; }
        return Ok(Response::Error { kind, failure, message: take(frame, "error"), request_id });
    }
    let mut data = take(frame, "data");
    Ok(match kind {
        ReplyKind::OpenSession => Response::OpenSession {
            resumed: data.get("resumed").and_then(Value::as_bool) == Some(true),
            cancelled: data.get("cancelled").and_then(Value::as_bool) == Some(true),
        },
        ReplyKind::NewSession => Response::NewSession { cancelled: data.get("cancelled").and_then(Value::as_bool) == Some(true) },
        ReplyKind::SetSessionName => Response::SessionNamed,
        ReplyKind::State => {
            let session_id = data.get_mut("sessionId").map(Value::take);
            let name = optional_text(&data, "sessionName");
            let has_pending_async = data.get("hasPendingAsyncWork").and_then(Value::as_bool) == Some(true);
            let is_compacting = data.get("isCompacting").and_then(Value::as_bool) == Some(true);
            let is_settled = data.get("isSettled").and_then(Value::as_bool);
            let todos = data.get_mut("todoPhases").map(Value::take).filter(|value| value.is_array());
            Response::State { request_id, state: SessionState {
                id: session_id, name, has_pending_async, is_compacting, is_settled, todos, display: data,
            } }
        }
        ReplyKind::Stats => Response::Stats(data),
        ReplyKind::HistoryPage => {
            let Value::Array(messages) = take(&mut data, "messages") else { return Err(anyhow!("invalid history messages")) };
            let cursor = data.get_mut("nextCursor").map(Value::take).filter(|value| !value.is_null());
            Response::HistoryPage { messages, cursor }
        }
        ReplyKind::History => {
            let messages = take(&mut data, "messages");
            let Value::Array(messages) = messages else { return Err(anyhow!("invalid history messages: {data}")) };
            Response::History(messages)
        }
        ReplyKind::Subagents => {
            let subagents = take(&mut data, "subagents");
            let Value::Array(subagents) = subagents else { return Err(anyhow!("invalid subagents response: {data}")) };
            let active = subagents.iter().filter(|value| value.get("status").and_then(Value::as_str) == Some("running"))
                .map(|value| task(value, false)).collect::<Result<Vec<_>>>()?;
            Response::Subagents(active)
        }
        ReplyKind::Subscribe => Response::Subscribed,
        ReplyKind::SetModel | ReplyKind::SetThinkingLevel => Response::ConfigurationChanged,
        ReplyKind::Other => Response::Other,
    })
}

pub(super) fn decode(mut frame: Value) -> Result<Option<BackendEvent>> {
    let kind = take(&mut frame, "type");
    let kind = kind.as_str().ok_or_else(|| anyhow!("Agent frame has missing or non-string type"))?;
    let update = match kind {
        "ready" => Update::Ready,
        "subagent_lifecycle" | "subagent_progress" => {
            Update::Task(task(required(&frame, "payload")?, kind == "subagent_progress")?)
        }
        "subagent_event" => {
            let mut payload = take(&mut frame, "payload");
            let agent_id = text(&payload, "id")?.to_owned();
            let mut event = take(&mut payload, "event");
            let child_kind = text(&event, "type")?;
            if child_kind == "tool_execution_start" && matches!(event.get("toolName").and_then(Value::as_str), Some("edit" | "write")) {
                Update::SubagentToolStart { agent_id, call: tool_call(&mut event)? }
            } else if child_kind == "tool_execution_end" {
                let name = text(&event, "toolName")?;
                let details = event.get("result").and_then(|result| result.get("details"));
                let has_diff = details.is_some_and(|details| details.get("diff").and_then(Value::as_str).is_some()
                    || details.get("perFileResults").and_then(Value::as_array).is_some_and(|files| !files.is_empty()));
                if name != "edit" && name != "write" && !has_diff { return Ok(None) }
                Update::SubagentToolEnd { agent_id, result: tool_result(&mut event)? }
            } else { return Ok(None) }
        }
        "response" => return Ok(Some(BackendEvent::Response(response(&mut frame)?))),
        "prompt_result" => Update::PromptFinished {
            status: optional_text(&frame, "status"),
            error: frame.get("error").and_then(|error| error.get("message")).and_then(Value::as_str).map(str::to_owned),
            settled: frame.get("sessionSettled").and_then(Value::as_bool) != Some(false),
        },
        "session_settled" => Update::SessionSettled,
        "agent_start" => Update::AgentStarted,
        "auto_compaction_start" => Update::CompactionStarted {
            action: text(&frame, "action")?.to_owned(), reason: text(&frame, "reason")?.to_owned(),
        },
        "auto_compaction_end" => Update::CompactionFinished {
            action: text(&frame, "action")?.to_owned(),
            aborted: frame.get("aborted").and_then(Value::as_bool) == Some(true),
            skipped: frame.get("skipped").and_then(Value::as_bool) == Some(true),
            error: optional_text(&frame, "errorMessage"),
            retry: frame.get("willRetry").and_then(Value::as_bool) == Some(true),
            result: take(&mut frame, "result"),
        },
        "command_output" => {
            let Some(output) = optional_text(&frame, "text").filter(|text| !text.trim().is_empty()) else { return Ok(None) };
            Update::CommandOutput(output)
        }
        "message_start" => {
            let message = take(&mut frame, "message");
            if message.get("customType").and_then(Value::as_str) == Some("async-result") {
                Update::AsyncJobsDelivered(jobs(message.get("details").and_then(|details| details.get("jobs"))))
            } else if message.get("role").and_then(Value::as_str) == Some("assistant") {
                Update::AssistantStarted(frame.get_mut("messageId").map(Value::take).ok_or_else(|| anyhow!("Agent message_start has no messageId"))?)
            } else { return Ok(None) }
        }
        "message_update" => {
            let event = take(&mut frame, "assistantMessageEvent");
            if event.is_null() { return Ok(None) }
            let delta = match text(&event, "type")? {
                "thinking_start" => Delta::ThinkingStart,
                "thinking_delta" => Delta::Thinking(optional_text(&event, "delta").unwrap_or_default()),
                "thinking_end" => Delta::ThinkingEnd(optional_text(&event, "content")),
                "text_delta" => Delta::Text(optional_text(&event, "delta").unwrap_or_default()),
                "text_end" => Delta::TextEnd,
                _ => return Ok(None),
            };
            Update::MessageDelta { id: frame.get_mut("messageId").map(Value::take), delta }
        }
        "message_end" => {
            let id = frame.get_mut("messageId").map(Value::take);
            let mut message = take(&mut frame, "message");
            let kind = match message.get("role").and_then(Value::as_str) {
                Some("assistant") => MessageKind::Assistant,
                Some("toolResult") if message.get("toolName").and_then(Value::as_str) == Some("task") => {
                    MessageKind::TaskResult { parent_call_id: optional_text(&message, "toolCallId") }
                }
                _ => MessageKind::Other,
            };
            let usage = if matches!(kind, MessageKind::TaskResult { .. }) {
                message.get_mut("details").map(|details| take(details, "usage"))
            } else { message.get_mut("usage").map(Value::take) }.filter(|value| !value.is_null());
            Update::MessageEnded { id, kind, usage }
        }
        "tool_execution_start" => Update::ToolStarted(tool_call(&mut frame)?),
        "tool_execution_end" => Update::ToolFinished(tool_result(&mut frame)?),
        "model_changed" | "thinking_level_changed" => Update::StateChanged,
        "extension_ui_request" => Update::UiRequest(frame),
        _ => return Ok(None),
    };
    Ok(Some(BackendEvent::Update(update)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(frame: Value) -> Response {
        let Some(BackendEvent::Response(response)) = decode(frame).unwrap() else { panic!("expected backend response") };
        response
    }

    #[test]
    fn history_recovery_does_not_require_error_text() {
        for (code, expected) in [("stale_cursor", Failure::StaleHistory), ("session_busy", Failure::SessionBusy)] {
            let response = reply(json!({ "type": "response", "command": "get_messages_page", "success": false, "code": code }));
            assert!(matches!(response, Response::Error { kind: ReplyKind::HistoryPage, failure, .. } if failure == expected));
        }
        let response = reply(json!({ "type": "response", "command": "get_messages_page", "success": false,
            "error": "Unknown command: get_messages_page" }));
        assert!(matches!(response, Response::Error { failure: Failure::HistoryPagingUnsupported, .. }));
        let response = reply(json!({ "type": "response", "command": "get_messages_page", "success": true,
            "data": { "messages": [{ "role": "user", "content": "first" }], "nextCursor": { "offset": 1 } } }));
        let Response::HistoryPage { messages, cursor } = response else { panic!("expected history page") };
        assert_eq!(messages[0]["content"], "first");
        assert_eq!(cursor.as_ref().and_then(|cursor| cursor.get("offset")), Some(&json!(1)));
    }

    #[test]
    fn task_snapshot_and_progress_preserve_labels_and_costs() {
        let response = reply(json!({ "type": "response", "command": "get_subagents", "success": true,
            "data": { "subagents": [
                { "id": "active", "index": 2, "status": "running", "task": "Inspect files", "agent": "task" },
                { "id": "finished", "index": 1, "status": "completed", "agent": "task" }
            ] } }));
        let Response::Subagents(tasks) = response else { panic!("expected task snapshot") };
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].label, "Inspect files");
        assert_eq!(tasks[0].index, 2);
        let event = decode(json!({ "type": "subagent_progress", "payload": {
            "index": 2, "task": "Inspect files", "parentToolCallId": "call-1",
            "progress": { "id": "active", "status": "running", "cost": 0.25 }
        } })).unwrap();
        let Some(BackendEvent::Update(Update::Task(task))) = event else { panic!("expected task progress") };
        assert_eq!(task.cost, Some(0.25));
        assert_eq!(task.parent_tool_call_id.as_deref(), Some("call-1"));
        assert!(task.running);
    }

    #[test]
    fn background_job_remains_identifiable_until_delivered() {
        let started = decode(json!({ "type": "tool_execution_end", "toolName": "bash", "toolCallId": "call-1",
            "result": { "details": { "async": { "state": "running", "type": "bash", "jobId": "bg_1" } } }
        })).unwrap();
        let Some(BackendEvent::Update(Update::ToolFinished(started))) = started else { panic!("expected started job") };
        assert_eq!(started.started_job.as_deref(), Some("bg_1"));
        assert_eq!(started.id.as_deref(), Some("call-1"));
        let delivered = decode(json!({ "type": "message_start", "message": { "customType": "async-result",
            "details": { "jobs": [{ "jobId": "bg_1", "status": "completed", "type": "bash" }] }
        } })).unwrap();
        let Some(BackendEvent::Update(Update::AsyncJobsDelivered(jobs))) = delivered else { panic!("expected delivered job") };
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "bg_1");
        assert!(!jobs[0].running);
    }
}
