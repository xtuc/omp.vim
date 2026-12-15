use crate::approvals;
use crate::backends::{Backend, BackendEvent, Command as BackendCommand, Delta, Failure, Job, MessageKind, ReplyKind, Response, TaskUpdate, UiReply, Update};
use crate::dialog::Dialogs;
use crate::history::History;
use crate::nvim::{Event, Nvim};
use crate::render::{self, Line};
use crate::status::{Status, Task};
use crate::view::{View, map};
use anyhow::{Context, Result, anyhow};
use rmpv::Value as Msg;
use serde_json::Value as Json;
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{MissedTickBehavior, interval};

fn line(text: impl Into<String>, hl: Option<&'static str>) -> Line {
    Line { text: text.into(), hl }
}

fn clean_label(text: &str) -> String {
    let mut words = text.split_whitespace();
    let mut label = String::with_capacity(text.len());
    if let Some(first) = words.next() {
        label.push_str(first);
        for word in words { label.push(' '); label.push_str(word); }
    }
    label
}

fn printable(value: &Json) -> String {
    value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string())
}

pub struct App {
    view: View,
    backend: Option<Backend>,
    backend_tx: mpsc::Sender<BackendEvent>,
    backend_rx: mpsc::Receiver<BackendEvent>,
    dialogs: Dialogs,
    history: History,
    status: Status,
    cwd: PathBuf,
    session_dir: PathBuf,
    session_name: String,
    session_id: Option<Json>,
    displayed_session_id: Option<Json>,
    ready: bool,
    new_requested: bool,
    new_state_id: Option<String>,
    history_messages: Option<Vec<Json>>,
    history_waiting: bool,
    next_id: u64,
    active: Option<Json>,
    answer_start: Option<usize>,
    reason_pending: Option<String>,
    todo_seen: bool,
}

impl App {
    pub async fn new(nvim: Nvim) -> Result<Self> {
        let view = View::new(nvim).await?;
        let (backend_tx, backend_rx) = mpsc::channel(256);
        for (name, value) in [
            ("omp_statusline", Msg::from("Agent offline")),
            ("omp_divider", Msg::from("")),
            ("omp_history_items", Msg::Array(Vec::new())),
        ] {
            view.nvim.call("nvim_set_var", vec![Msg::from(name), value]).await?;
        }
        Ok(Self {
            view, backend: None, backend_tx, backend_rx,
            dialogs: Dialogs::default(), history: History::default(), status: Status::default(),
            cwd: PathBuf::new(), session_dir: PathBuf::new(), session_name: String::new(),
            session_id: None, displayed_session_id: None, ready: false,
            new_requested: false, new_state_id: None, history_messages: None,
            history_waiting: false, next_id: 0, active: None, answer_start: None,
            reason_pending: None, todo_seen: false,
        })
    }

    pub async fn run(&mut self, events: &mut mpsc::UnboundedReceiver<Event>) -> Result<()> {
        enum Next { Notification(String, Vec<Msg>), Backend(BackendEvent), Tick, Disconnected }
        let mut spinner = interval(Duration::from_millis(160));
        spinner.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            // Only Tokio's cancellation-safe recv/tick operations participate in
            // select; processing a frame is never cancelled by another event.
            let next = tokio::select! {
                event = events.recv() => match event {
                    Some(Event::Notification(name, arguments)) => Next::Notification(name, arguments),
                    Some(Event::Disconnected) | None => Next::Disconnected,
                },
                event = self.backend_rx.recv() => match event {
                    Some(event) => Next::Backend(event),
                    None => return Err(anyhow!("Agent event channel closed")),
                },
                _ = spinner.tick(), if self.status.activity.is_some() => Next::Tick,
            };
            let result = match next {
                Next::Notification(name, arguments) => self.notification(&name, &arguments).await,
                Next::Backend(event) => self.backend_event(event).await,
                Next::Tick => {
                    if let Err(error) = self.view.flush_stream().await {
                        Err(error)
                    } else {
                        self.status.spin = self.status.spin % 10 + 1;
                        self.publish_spinner().await
                    }
                }
                Next::Disconnected => break,
            };
            if let Err(error) = result
                && let Err(report_error) = self.view.append(vec![line(format!("Agent UI error: {error:#}"), Some("DiagnosticError"))]).await {
                eprintln!("Agent UI error: {error:#}; cannot report to Neovim: {report_error:#}");
                break;
            }
        }
        // A bounded producer may be waiting for space; closing its receiver
        // unblocks publication before we join the process monitor.
        self.backend_rx.close();
        if let Some(mut backend) = self.backend.take() {
            backend.stop().await?;
        }
        Ok(())
    }

    async fn notification(&mut self, name: &str, arguments: &[Msg]) -> Result<()> {
        if name.starts_with("dialog-") {
            let replies = self.dialogs.event(name, &mut self.view, &self.session_dir).await?;
            self.send_dialog_replies(replies).await?;
            return Ok(());
        }
        match name {
            "open" => self.open().await?,
            "submit" => self.submit().await?,
            "abort" => { self.send(BackendCommand::Abort, false).await?; },
            "edit-prompt" => { self.open().await?; self.view.nvim.command("startinsert").await?; },
            "history-picker" => self.history_picker().await?,
            "history-select" => {
                let value = arguments.first().ok_or_else(|| anyhow!("history-select needs an index"))?;
                let index = value.as_u64().ok_or_else(|| anyhow!("invalid history index: {value:?}"))?;
                let index = usize::try_from(index).context("history index does not fit usize")?;
                self.history_select(index).await?;
            }
            "resize" => { self.view.resize_tables().await?; self.publish_status().await?; },
            "prompt-enter" => self.view.scroll_to_end().await?,
            _ if name.starts_with("history-up-") || name.starts_with("history-down-") => {
                self.navigate_history(name).await?;
            }
            _ => return Err(anyhow!("unknown Agent UI event: {name}")),
        }
        Ok(())
    }

    async fn open(&mut self) -> Result<()> {
        if self.dialogs.focus(&self.view).await? { return Ok(()) }
        let previous_prompt = self.view.prompt.clone();
        self.view.open().await?;
        if self.view.prompt != previous_prompt { self.dialogs.refresh_decorations(&self.view).await?; }
        self.publish_status().await?;
        if self.backend.is_none() { self.start_backend().await?; }
        Ok(())
    }

    async fn start_backend(&mut self) -> Result<()> {
        self.dialogs.clear(&mut self.view).await?;
        self.view.flush_stream().await?;
        self.ready = false;
        self.new_requested = false;
        self.new_state_id = None;
        self.history_messages = None;
        self.history_waiting = false;
        self.status = Status::default();
        self.active = None;
        self.answer_start = None;
        self.view.answer_row = None;
        self.view.reason_row = None;
        self.reason_pending = None;
        self.todo_seen = false;
        let cwd = self.view.nvim.function("getcwd", vec![]).await?;
        let cwd = cwd.as_str().ok_or_else(|| anyhow!("getcwd returned a non-string: {cwd:?}"))?;
        self.cwd = PathBuf::from(cwd);
        let home = std::env::var_os("HOME").filter(|home| !home.is_empty()).context("HOME must be set for Agent sessions")?;
        let project = Backend::project(&self.cwd, PathBuf::from(home).as_path());
        self.session_name = project.name.clone();
        self.session_dir = project.session_dir.clone();
        self.status.branch = project.branch.clone();
        self.publish_status().await?;
        let width = self.view.transcript_width().await?;
        match Backend::start(&self.cwd, &project, width, self.backend_tx.clone()).await {
            Ok(backend) => self.backend = Some(backend),
            Err(error) => self.view.append(vec![line(format!("Could not start Agent: {error:#}"), Some("DiagnosticError"))]).await?,
        }
        self.publish_status().await
    }

    async fn finish_backend(&mut self, report: &str) -> Result<()> {
        let stop = if let Some(mut backend) = self.backend.take() { backend.stop().await } else { Ok(()) };
        self.dialogs.clear(&mut self.view).await?;
        self.view.flush_stream().await?;
        self.ready = false;
        self.new_requested = false;
        self.new_state_id = None;
        self.history_messages = None;
        self.history_waiting = false;
        self.status = Status::default();
        self.active = None;
        self.answer_start = None;
        self.view.answer_row = None;
        self.view.reason_row = None;
        self.reason_pending = None;
        self.publish_status().await?;
        self.view.append_text(report).await?;
        stop
    }

    async fn backend_event(&mut self, event: BackendEvent) -> Result<()> {
        if self.backend.is_none() { return Ok(()) }
        match event {
            BackendEvent::Update(update) => self.update(update).await,
            BackendEvent::Response(response) => self.response(response).await,
            BackendEvent::Stderr(message) => {
                if !message.is_empty() {
                    if message.starts_with("Agent protocol error:") { self.view.append_text(&message).await?; }
                    else { self.view.append_text(&format!("Agent stderr: {message}")).await?; }
                }
                Ok(())
            }
            BackendEvent::Exited(code) => self.finish_backend(&format!("Agent exited ({code}). Reopen pane to restart.")).await,
            BackendEvent::Failed(message) => self.finish_backend(&format!("Agent process error: {message}. Reopen pane to restart.")).await,
        }
    }

    async fn send(&mut self, command: BackendCommand, initializing: bool) -> Result<bool> {
        if self.backend.is_none() || (!self.ready && !initializing) {
            self.view.append_text(if self.backend.is_some() { "Agent connecting" } else { "Agent not connected" }).await?;
            return Ok(false);
        }
        if matches!(command, BackendCommand::NewSession) {
            self.dialogs.clear(&mut self.view).await?;
        }
        self.backend.as_mut().context("Agent disconnected while sending")?.send(command).await?;
        Ok(true)
    }

    async fn send_dialog_replies(&mut self, replies: Vec<UiReply>) -> Result<()> {
        for reply in replies { self.send(BackendCommand::UiReply(reply), true).await?; }
        Ok(())
    }

    async fn refresh_state(&mut self) -> Result<()> {
        self.send(BackendCommand::GetState { id: None }, false).await?;
        self.send(BackendCommand::GetStats, false).await?;
        Ok(())
    }

    async fn request_history(&mut self) -> Result<()> {
        self.history_messages = Some(Vec::new());
        self.history_waiting = false;
        self.send(BackendCommand::GetHistoryPage { cursor: None }, true).await?;
        Ok(())
    }

    async fn finish_history(&mut self, messages: &[Json]) -> Result<()> {
        let width = self.view.transcript_width().await?;
        let (lines, prompts, sections) = render::history(messages, &self.session_name, width);
        self.view.replace(lines, &sections).await?;
        self.history.restore(&prompts);
        self.publish_history().await?;
        self.history_messages = None;
        self.displayed_session_id = self.session_id.clone();
        self.ready = true;
        self.view.append_text(&format!("Agent connected: {}", self.session_name)).await?;
        self.refresh_state().await?;
        Ok(())
    }

    async fn finish_session_open(&mut self) -> Result<()> {
        if self.session_id.is_some() && self.displayed_session_id == self.session_id {
            self.ready = true;
            self.view.append_text(&format!("Agent reconnected: {}", self.session_name)).await?;
            self.refresh_state().await?;
        } else {
            self.request_history().await?;
        }
        Ok(())
    }

    async fn finish_answer(&mut self) -> Result<()> {
        self.view.flush_stream().await?;
        if let (Some(start), Some(end)) = (self.answer_start, self.view.answer_row) {
            self.view.render_tables(start, end).await?;
        }
        self.answer_start = None;
        self.view.answer_row = None;
        Ok(())
    }

    fn set_activity(&mut self, activity: Option<&str>) -> bool {
        if self.status.activity.as_deref() == activity { return false }
        if self.status.activity.is_none() && activity.is_some() { self.status.spin = 1; }
        self.status.activity = activity.map(str::to_owned);
        true
    }

    async fn statusline_text(&self) -> Result<String> {
        let statusline = if self.view.window_displays(&self.view.prompt_win, &self.view.prompt).await? {
            if !self.ready {
                format!("%#Comment# Agent {}", if self.backend.is_some() { "connecting…" } else { "offline" })
            } else {
                let laststatus = self.view.nvim.call("nvim_get_option_value", vec![Msg::from("laststatus"), map(vec![])]).await?;
                let width = if laststatus.as_i64() == Some(3) {
                    self.view.nvim.call("nvim_get_option_value", vec![Msg::from("columns"), map(vec![])]).await?
                } else {
                    self.view.nvim.call("nvim_win_get_width", vec![self.view.prompt_win.as_ref().context("prompt window missing")?.clone()]).await?
                };
                let width = width.as_u64().ok_or_else(|| anyhow!("invalid statusline width: {width:?}"))?;
                self.status.statusline(usize::try_from(width).context("statusline width does not fit usize")?)
            }
        } else { String::new() };
        Ok(statusline)
    }

    async fn publish_spinner(&self) -> Result<()> {
        self.view.nvim.call("nvim_set_var", vec![Msg::from("omp_statusline"), Msg::from(self.statusline_text().await?)]).await?;
        self.view.nvim.command("redrawstatus").await
    }

    async fn publish_status(&self) -> Result<()> {
        let statusline = self.statusline_text().await?;
        let divider = if self.view.window_displays(&self.view.transcript_win, &self.view.transcript).await? {
            self.status.divider(self.view.transcript_width().await?)
        } else { String::new() };
        self.view.nvim.call("nvim_set_var", vec![Msg::from("omp_statusline"), Msg::from(statusline)]).await?;
        self.view.nvim.call("nvim_set_var", vec![Msg::from("omp_divider"), Msg::from(divider)]).await?;
        self.view.nvim.command("redrawstatus").await
    }

    async fn publish_history(&self) -> Result<()> {
        self.view.nvim.call("nvim_set_var", vec![Msg::from("omp_history_items"),
            Msg::Array(self.history.items().into_iter().map(Msg::from).collect())]).await?;
        Ok(())
    }

    async fn append_markdown(&mut self, text: &str, title: &str, group: &'static str) -> Result<()> {
        self.view.flush_stream().await?;
        let first = self.view.line_count().await?;
        let lines = render::markdown(text, title, group, self.view.transcript_width().await?);
        let body_first = first + 2;
        self.view.append(lines).await?;
        let last = self.view.line_count().await?.saturating_sub(1);
        if body_first <= last { self.view.render_tables(body_first, last).await?; }
        Ok(())
    }

    async fn replace_prompt(&mut self, text: &str) -> Result<()> {
        self.view.set_prompt(text).await?;
        self.dialogs.refresh_decorations(&self.view).await
    }

    async fn submit(&mut self) -> Result<()> {
        let Some(prompt) = &self.view.prompt else { return Ok(()) };
        if self.view.nvim.call("nvim_buf_is_valid", vec![prompt.clone()]).await?.as_bool() != Some(true) { return Ok(()) }
        let message = self.view.prompt_text().await?;
        let command = message.trim();
        if command.is_empty() || self.new_requested { return Ok(()) }
        if command == "/new" {
            if !self.send(BackendCommand::NewSession, false).await? { return Ok(()) }
            self.new_requested = true;
            self.view.append_text("Agent creating new session...").await?;
            self.replace_prompt("").await?;
            return Ok(());
        }
        if command == "/high" {
            if !self.send(BackendCommand::SetThinkingLevel("high"), false).await? { return Ok(()) }
        } else if command.eq_ignore_ascii_case("/deepseek") {
            if !self.send(BackendCommand::SetModel { provider: "opencode-cf", model: "@cf/deepseek-ai/deepseek-v4.1-flash-1017" }, false).await? { return Ok(()) }
            if !self.send(BackendCommand::SetThinkingLevel("high"), false).await? { return Ok(()) }
        } else if command.eq_ignore_ascii_case("/sol") {
            if !self.send(BackendCommand::SetModel { provider: "opencode-cf", model: "gpt-6-sol" }, false).await? { return Ok(()) }
        } else if command == "/approvals" {
            match approvals::list(&self.session_dir) {
                Ok(commands) => {
                    let mut output = vec![line(format!("Approved tools: {}", self.session_dir.join("approvals.json").display()), None)];
                    for title in commands {
                        for (index, part) in title.split('\n').enumerate() {
                            output.push(line(if index == 0 { part.to_owned() } else { format!("    {part}") }, None));
                        }
                    }
                    if output.len() == 1 { output.push(line("(none)", None)); }
                    self.view.append(output).await?;
                }
                Err(error) => self.view.append_text(&format!("Approval list error: {error:#}")).await?,
            }
            self.replace_prompt("").await?;
            return Ok(());
        } else {
            self.next_id = self.next_id.checked_add(1).context("Agent request ID exhausted")?;
            if !self.send(BackendCommand::Prompt { id: self.next_id.to_string(), message: message.clone() }, false).await? { return Ok(()) }
            self.history.add(&message);
            self.publish_history().await?;
            self.set_activity(Some("Working"));
            self.append_markdown(&message, "You", "Question").await?;
            if self.view.window_displays(&self.view.transcript_win, &self.view.transcript).await? {
                self.view.scroll_to_end().await?;
                let win = self.view.transcript_win.as_ref().context("transcript window missing")?;
                self.view.nvim.function("win_execute", vec![win.clone(), Msg::from("normal! zb")]).await?;
            }
            self.replace_prompt("").await?;
            self.publish_status().await?;
            return Ok(());
        }
        self.history.add(&message);
        self.publish_history().await?;
        self.replace_prompt("").await
    }

    async fn history_picker(&mut self) -> Result<()> {
        if self.history.entries().is_empty() { return Ok(()) }
        let exists = self.view.nvim.function("exists", vec![Msg::from(":CtrlP")]).await?;
        if exists.as_i64() != Some(2) {
            self.view.nvim.call("nvim_notify", vec![Msg::from("Prompt history picker requires CtrlP"),
                Msg::from(3), map(vec![])]).await?;
            return Ok(());
        }
        self.publish_history().await?;
        let id = self.view.nvim.function("ctrlp#omp_history#id", vec![]).await?;
        self.view.nvim.function("ctrlp#init", vec![id]).await?;
        Ok(())
    }

    async fn history_select(&mut self, index: usize) -> Result<()> {
        if !self.view.window_displays(&self.view.prompt_win, &self.view.prompt).await? { return Ok(()) }
        let draft = self.view.prompt_text().await?;
        if let Some(text) = self.history.select_with_draft(index, &draft) {
            self.replace_prompt(&text).await?;
            let win = self.view.prompt_win.as_ref().context("prompt window missing")?.clone();
            self.view.nvim.call("nvim_set_current_win", vec![win]).await?;
            let row = text.split('\n').count();
            let col = text.rsplit('\n').next().map(str::len).context("selected history is empty")?;
            self.view.set_prompt_cursor(row, col).await?;
        }
        Ok(())
    }

    async fn navigate_history(&mut self, action: &str) -> Result<()> {
        let (direction, key) = if let Some(key) = action.strip_prefix("history-up-") { (-1, key) }
            else if let Some(key) = action.strip_prefix("history-down-") { (1, key) }
            else { return Err(anyhow!("invalid history navigation: {action}")) };
        let key = match (direction, key) {
            (-1, "Up") => "<Up>",
            (1, "Down") => "<Down>",
            (-1, "k") => "k",
            (1, "j") => "j",
            _ => return Err(anyhow!("unknown history navigation key: {action}")),
        };
        let prompt = self.view.prompt_text().await?;
        let (row, _) = self.view.prompt_cursor().await?;
        if let Some((replacement, target, column)) = self.history.navigate(direction, &prompt, row, prompt.split('\n').count()) {
            if replacement != prompt || target != row || column != 0 {
                self.replace_prompt(&replacement).await?;
                self.view.set_prompt_cursor(target, column).await?;
            }
        } else {
            let keys = self.view.nvim.call("nvim_replace_termcodes", vec![Msg::from(key), Msg::from(true), Msg::from(false), Msg::from(true)]).await?;
            self.view.nvim.call("nvim_feedkeys", vec![keys, Msg::from("n"), Msg::from(false)]).await?;
        }
        Ok(())
    }

    fn add_cost(&mut self, usage: Option<&Json>) -> bool {
        let Some(cost) = usage.and_then(|usage| usage.get("cost")).and_then(|cost| cost.get("total")).and_then(Json::as_f64)
            .filter(|cost| *cost > 0.0) else { return false };
        self.status.live_cost = Some(self.status.live_cost.or_else(|| self.status.stats.get("cost").and_then(Json::as_f64))
            .unwrap_or(0.0) + cost);
        true
    }

    fn track_task_cost(&mut self, task: &TaskUpdate) {
        if !self.ready { return }
        let Some(cost) = task.cost else { return };
        match self.status.task_costs.get_mut(&task.id) {
            Some((previous, _)) if cost > *previous => {
                self.status.pending_task_cost += cost - *previous;
                *previous = cost;
            }
            Some(_) => {},
            None => {
                self.status.task_costs.insert(task.id.clone(), (cost, task.parent_tool_call_id.clone()));
                self.status.pending_task_cost += cost;
            }
        }
    }

    fn update_task(&mut self, task: TaskUpdate) {
        if task.running {
            let previous = self.status.running_tasks.get(&task.id);
            let (label, named) = if let Some(previous) = previous.filter(|previous| previous.named) {
                (previous.label.clone(), true)
            } else { (clean_label(&task.label), task.named) };
            self.status.running_tasks.insert(task.id, Task { index: task.index, label, named });
        } else {
            self.status.running_tasks.remove(&task.id);
        }
    }

    fn subagent_label(&self, id: &str) -> String {
        self.status.running_tasks.get(id).map(|task| format!("Subagent #{} ({})", task.index, task.label))
            .unwrap_or_else(|| format!("Subagent {id}"))
    }

    fn update_jobs(&mut self, jobs: Vec<Job>, delivered: bool) {
        for job in jobs {
            if delivered || !job.running {
                self.status.running_jobs.remove(&job.id);
            } else if job.command {
                if let Some(label) = job.label {
                    self.status.running_jobs.insert(job.id, clean_label(&label));
                }
            }
        }
    }

    async fn update(&mut self, update: Update) -> Result<()> {
        let streaming = matches!(&update, Update::SubagentToolStart { .. } | Update::SubagentToolEnd { .. }
            | Update::MessageDelta { delta: Delta::Text(_) | Delta::Thinking(_), .. });
        if !streaming { self.view.flush_stream().await?; }
        let mut changed = false;
        match update {
            Update::Ready => {
                self.send(BackendCommand::Subscribe, true).await?;
                self.send(BackendCommand::OpenSession(self.session_dir.clone()), true).await?;
            }
            Update::Task(task) => {
                self.track_task_cost(&task);
                self.update_task(task);
                changed = true;
            }
            Update::SubagentToolStart { agent_id, call } => {
                let intent = call.intent.as_deref().or_else(|| call.args.get("i").and_then(Json::as_str));
                let label = format!("{}{}", self.subagent_label(&agent_id), intent.map(|intent| format!(" · {intent}")).unwrap_or_default());
                self.view.append(render::call(&call.name, &call.args, Some(&label))).await?;
            }
            Update::SubagentToolEnd { agent_id, result } => {
                let source = self.subagent_label(&agent_id);
                if result.name != "edit" && result.name != "write" {
                    self.view.append(vec![line(format!("- {source}: {}", result.name), Some("Comment"))]).await?;
                }
                if result.failed { self.view.append(vec![line(format!("✗ {source} {}", result.name), Some("DiagnosticError"))]).await?; }
                self.view.append(render::result(&result.content, &result.name, result.failed, Some(&source), self.view.transcript_width().await?)).await?;
                self.view.nvim.command("checktime").await?;
            }
            Update::PromptFinished { status, error, settled } => {
                changed |= self.set_activity((!settled).then_some("Working"));
                match status.as_deref() {
                    Some("error") => self.view.append(vec![line(format!("Agent error: {}", error.as_deref().unwrap_or("prompt failed")), Some("DiagnosticError"))]).await?,
                    Some("aborted") => self.view.append(vec![line("Agent aborted", Some("DiagnosticWarn"))]).await?,
                    _ => {},
                }
                self.refresh_state().await?;
            }
            Update::SessionSettled => {
                self.status.has_pending_async = false;
                self.status.task_costs.clear();
                self.status.pending_task_cost = 0.0;
                self.status.running_jobs.clear();
                self.status.running_commands.clear();
                self.set_activity(None);
                changed = true;
                if self.history_waiting { self.request_history().await?; }
                if self.ready { self.send(BackendCommand::GetStats, false).await?; }
            }
            Update::AgentStarted => {
                self.status.live_cost = Some(self.status.live_cost.unwrap_or(0.0)
                    .max(self.status.stats.get("cost").and_then(Json::as_f64).unwrap_or(0.0)));
                self.set_activity(Some("Working"));
                changed = true;
            }
            Update::CompactionStarted { action, reason } => {
                changed |= self.set_activity(Some("Compacting"));
                self.view.append(render::compaction(&format!("Auto-compaction started ({action}, {reason})"), &Json::Null, "Identifier", None)).await?;
            }
            Update::CompactionFinished { action, aborted, skipped, error, result, retry } => {
                let outcome = if aborted { "cancelled" } else if skipped { "skipped" } else if error.is_some() { "failed" } else { "completed" };
                let group = if error.is_some() { "DiagnosticError" } else if aborted { "DiagnosticWarn" } else { "Identifier" };
                self.view.append(render::compaction(&format!("Auto-compaction {outcome} ({action})"), &result, group, error.as_deref())).await?;
                changed |= self.set_activity(retry.then_some("Working"));
                if !result.is_null() || (!aborted && !skipped && error.is_none()) { self.refresh_state().await?; }
            }
            Update::CommandOutput(output) => {
                self.view.append(render::block("Output", &output.split('\n').map(str::to_owned).collect::<Vec<_>>(), "String", false)).await?;
            }
            Update::AsyncJobsDelivered(jobs) => {
                self.update_jobs(jobs, true);
                changed = true;
            }
            Update::AssistantStarted(id) => {
                changed |= self.set_activity(Some("Working"));
                self.active = Some(id);
                self.view.answer_row = None;
                self.answer_start = None;
                self.view.reason_row = None;
                self.reason_pending = None;
            }
            Update::MessageDelta { id, delta } => {
                if self.active.is_some() && self.active == id {
                    changed |= self.message_update(delta).await?;
                }
            }
            Update::MessageEnded { id, kind, usage } => {
                if self.active.is_some() && self.active == id {
                    self.finish_answer().await?;
                    self.active = None;
                    self.view.reason_row = None;
                    self.reason_pending = None;
                }
                if self.ready {
                    match kind {
                        MessageKind::Assistant => {
                            changed |= self.add_cost(usage.as_ref());
                            self.send(BackendCommand::GetStats, false).await?;
                        }
                        MessageKind::TaskResult { parent_call_id } => {
                            if let Some(parent) = parent_call_id {
                                self.status.task_costs.retain(|_, (cost, tool)| {
                                    if tool.as_deref() == Some(&parent) { self.status.pending_task_cost -= *cost; false } else { true }
                                });
                                changed = true;
                            }
                            changed |= self.add_cost(usage.as_ref());
                            self.send(BackendCommand::GetStats, false).await?;
                        }
                        MessageKind::Other => {},
                    }
                }
            }
            Update::ToolStarted(call) => {
                changed |= self.set_activity(Some("Working"));
                self.finish_answer().await?;
                if matches!(call.name.as_str(), "bash" | "eval") {
                    if let Some(id) = call.id.as_ref() {
                        let label = call.intent.as_deref()
                            .or_else(|| call.args.get("i").and_then(Json::as_str))
                            .or_else(|| call.args.get("title").and_then(Json::as_str))
                            .or_else(|| call.args.get("command").and_then(Json::as_str)).unwrap_or(&call.name);
                        self.status.running_commands.insert(id.clone(), clean_label(label));
                        changed = true;
                    }
                }
                self.view.append(render::call(&call.name, &call.args, call.intent.as_deref())).await?;
            }
            Update::ToolFinished(result) => {
                if result.failed { self.view.append(vec![line(format!("✗ {}", result.name), Some("DiagnosticError"))]).await?; }
                let label = result.id.as_ref().and_then(|id| self.status.running_commands.remove(id));
                if let Some(id) = result.started_job {
                    self.status.running_jobs.insert(id, label.unwrap_or_else(|| result.name.clone()));
                    self.status.has_pending_async = true;
                } else {
                    self.update_jobs(result.jobs, false);
                }
                changed = true;
                if let Some(phases) = result.todos.as_ref() {
                    self.view.append(render::todos(phases)).await?;
                    self.todo_seen = true;
                } else if result.failed || result.name != "todo" {
                    self.view.append(render::result(&result.content, &result.name, result.failed, None, self.view.transcript_width().await?)).await?;
                }
                self.view.nvim.command("checktime").await?;
            }
            Update::StateChanged => self.refresh_state().await?,
            Update::UiRequest(request) => {
                let replies = self.dialogs.handle(&request, &mut self.view, &self.session_dir).await?;
                self.send_dialog_replies(replies).await?;
            }
        }
        if changed { self.publish_status().await?; }
        Ok(())
    }

    async fn message_update(&mut self, delta: Delta) -> Result<bool> {
        let mut changed = false;
        match delta {
            Delta::ThinkingStart => {
                changed |= self.set_activity(Some("Thinking"));
                self.reason_pending = Some(String::new());
            }
            Delta::Thinking(delta) if !delta.is_empty() => {
                changed |= self.set_activity(Some("Thinking"));
                if self.view.reason_row.is_none() {
                    let mut content = self.reason_pending.take().unwrap_or_default();
                    content.push_str(&delta);
                    if content.trim().is_empty() { self.reason_pending = Some(content); }
                    else {
                        self.view.append(vec![line("", None), line("", None)]).await?;
                        self.view.reason_row = Some(self.view.line_count().await? - 1);
                        self.view.queue_delta(true, &content).await?;
                    }
                } else { self.view.queue_delta(true, &delta).await?; }
            }
            Delta::ThinkingEnd(content) => {
                if self.view.reason_row.is_none() {
                    if let Some(content) = content.as_deref().filter(|text| !text.trim().is_empty()) {
                        self.view.append(render::reasoning(content)).await?;
                    }
                }
                self.view.reason_row = None;
                self.reason_pending = None;
                changed |= self.set_activity(Some("Working"));
            }
            Delta::Text(delta) if !delta.is_empty() => {
                if self.view.answer_row.is_none() {
                    changed |= self.set_activity(Some("Working"));
                    self.view.append(vec![line("", None), line("Agent", Some("Title")), line("", None)]).await?;
                    let start = self.view.line_count().await? - 1;
                    self.answer_start = Some(start);
                    self.view.answer_row = Some(start);
                }
                self.view.queue_delta(false, &delta).await?;
            }
            Delta::TextEnd => self.finish_answer().await?,
            Delta::Text(_) | Delta::Thinking(_) => {},
        }
        Ok(changed)
    }

    async fn response(&mut self, response: Response) -> Result<()> {
        let changed = matches!(&response, Response::State { .. } | Response::Stats(_) | Response::Subagents(_)
            | Response::NewSession { .. } | Response::SessionNamed | Response::History(_))
            || matches!(&response, Response::HistoryPage { cursor: None, .. } if self.history_messages.is_some())
            || matches!(&response, Response::Error { kind: ReplyKind::State | ReplyKind::Stats | ReplyKind::Subagents
                | ReplyKind::NewSession | ReplyKind::SetSessionName | ReplyKind::History, .. });
        match response {
            Response::Error { kind, failure, message, request_id } => {
                if kind == ReplyKind::HistoryPage {
                    match failure {
                        Failure::StaleHistory => return self.request_history().await,
                        Failure::SessionBusy => {
                            self.history_messages = None;
                            self.history_waiting = true;
                            return Ok(());
                        }
                        Failure::HistoryPagingUnsupported => {
                            self.history_messages = None;
                            self.send(BackendCommand::GetHistory, true).await?;
                            return Ok(());
                        }
                        Failure::Other => {},
                    }
                }
                if kind == ReplyKind::State && self.new_state_id.as_deref().is_some_and(|id| request_id.as_deref() != Some(id)) {
                    return self.publish_status().await;
                }
                self.view.append(vec![line(format!("Agent error: {}", printable(&message)), Some("DiagnosticError"))]).await?;
                if kind == ReplyKind::NewSession && self.new_requested {
                    self.new_requested = false;
                } else if matches!(kind, ReplyKind::OpenSession | ReplyKind::NewSession | ReplyKind::SetSessionName)
                    || kind == ReplyKind::State && !self.ready || matches!(kind, ReplyKind::HistoryPage | ReplyKind::History) {
                    if matches!(kind, ReplyKind::HistoryPage | ReplyKind::History) { self.ready = false; }
                    if let Some(backend) = self.backend.as_mut() { backend.request_stop()?; }
                }
            }
            Response::OpenSession { resumed, cancelled } => {
                if cancelled {
                    self.view.append(vec![line("Agent session open cancelled", Some("DiagnosticError"))]).await?;
                    if let Some(backend) = self.backend.as_mut() { backend.request_stop()?; }
                } else if !resumed {
                    self.send(BackendCommand::NewSession, true).await?;
                } else { self.send(BackendCommand::GetState { id: None }, true).await?; }
            }
            Response::NewSession { cancelled } => {
                if cancelled {
                    self.view.append(vec![line("Agent session creation cancelled", Some("DiagnosticError"))]).await?;
                    if self.new_requested { self.new_requested = false; }
                    else if let Some(backend) = self.backend.as_mut() { backend.request_stop()?; }
                } else {
                    if self.new_requested {
                        self.history.restore(&[]);
                        self.publish_history().await?;
                        self.new_requested = false;
                        self.ready = false;
                        self.displayed_session_id = None;
                        self.status = Status { branch: self.status.branch.take(), ..Status::default() };
                        self.todo_seen = false;
                        self.active = None;
                        self.answer_start = None;
                        self.view.answer_row = None;
                        self.view.reason_row = None;
                        self.reason_pending = None;
                    }
                    if !self.ready {
                        self.next_id = self.next_id.checked_add(1).context("Agent request ID exhausted")?;
                        let id = self.next_id.to_string();
                        self.new_state_id = Some(id.clone());
                        self.send(BackendCommand::GetState { id: Some(id) }, true).await?;
                    } else { self.send(BackendCommand::GetState { id: None }, true).await?; }
                }
            }
            Response::SessionNamed => self.finish_session_open().await?,
            Response::HistoryPage { mut messages, cursor } => {
                if let Some(accumulated) = self.history_messages.as_mut() {
                    accumulated.append(&mut messages);
                    if let Some(cursor) = cursor {
                        self.send(BackendCommand::GetHistoryPage { cursor: Some(cursor) }, true).await?;
                    } else {
                        let messages = self.history_messages.take().context("history pages disappeared")?;
                        self.finish_history(&messages).await?;
                    }
                }
            }
            Response::History(messages) => self.finish_history(&messages).await?,
            Response::Subscribed => { self.send(BackendCommand::GetSubagents, true).await?; }
            Response::Subagents(tasks) => {
                self.status.running_tasks.clear();
                for task in tasks {
                    self.status.running_tasks.insert(task.id, Task { index: task.index, label: clean_label(&task.label), named: task.named });
                }
            }
            Response::State { request_id, state } => {
                if self.new_state_id.as_deref().is_none_or(|id| request_id.as_deref() == Some(id)) {
                    self.new_state_id = None;
                    self.status.session = state.display;
                    self.status.has_pending_async = state.has_pending_async;
                    if state.is_compacting {
                        self.set_activity(Some("Compacting"));
                    } else if state.is_settled == Some(false) && self.status.activity.is_none() {
                        self.set_activity(Some("Working"));
                    }
                    if !self.ready {
                        self.session_id = Some(state.id.context("Agent state missing sessionId")?);
                        if state.name.as_deref() == Some(self.session_name.as_str()) {
                            self.finish_session_open().await?;
                        } else { self.send(BackendCommand::SetSessionName(self.session_name.clone()), true).await?; }
                    } else if !self.todo_seen {
                        if let Some(phases) = state.todos.as_ref().filter(|phases| phases.as_array().is_some_and(|phases| !phases.is_empty())) {
                            self.view.append(render::todos(phases)).await?;
                            self.todo_seen = true;
                        }
                    }
                }
            }
            Response::Stats(stats) => self.status.stats = stats,
            Response::ConfigurationChanged => self.refresh_state().await?,
            Response::Other => {},
        }
        if changed { self.publish_status().await?; }
        Ok(())
    }
}
