use crate::approvals;
use crate::view::{View, map};
use anyhow::{Context, Result, anyhow};
use rmpv::Value as RpcValue;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use tokio::process::Command;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Choice,
    Input,
    Editor,
}

struct InlineWindow {
    height: RpcValue,
    winfixheight: RpcValue,
    linebreak: RpcValue,
    cursorline: RpcValue,
    previous_win: RpcValue,
    was_insert: bool,
}

struct Pending {
    request: Value,
    kind: Kind,
    buf: Option<RpcValue>,
    win: Option<RpcValue>,
    closed_autocmd: Option<RpcValue>,
    moved_autocmd: Option<RpcValue>,
    inline_window: Option<InlineWindow>,
    notification_id: Option<u32>,
}

struct Widget {
    lines: Vec<String>,
    below_editor: bool,
}

#[derive(Default)]
pub struct Dialogs {
    next_token: u64,
    pending: HashMap<u64, Pending>,
    choices: VecDeque<u64>,
    active_choice: Option<u64>,
    selection_ns: Option<RpcValue>,
    status: BTreeMap<String, String>,
    widgets: BTreeMap<String, Widget>,
    widget_ns: Option<RpcValue>,
}

fn rpc_array(values: impl IntoIterator<Item = RpcValue>) -> RpcValue {
    RpcValue::Array(values.into_iter().collect())
}

fn rpc_number(value: &RpcValue) -> Result<usize> {
    value.as_u64().map(|number| number as usize)
        .ok_or_else(|| anyhow!("expected numeric Neovim RPC response: {value:?}"))
}

fn rpc_bool(value: &RpcValue) -> Result<bool> {
    value.as_bool().ok_or_else(|| anyhow!("expected boolean Neovim RPC response: {value:?}"))
}

fn request_id(request: &Value) -> Result<Value> {
    request.get("id").cloned().ok_or_else(|| anyhow!("dialog request is missing id"))
}

fn field<'a>(request: &'a Value, name: &str) -> Result<&'a str> {
    request.get(name).and_then(Value::as_str)
        .ok_or_else(|| anyhow!("dialog request is missing string field {name}"))
}

fn dismissal(request: &Value) -> Value {
    if request.get("method").and_then(Value::as_str) == Some("confirm") {
        json!({ "confirmed": false })
    } else {
        json!({ "cancelled": true })
    }
}

fn tool_choice(request: &Value) -> bool {
    matches!(request.get("options").and_then(Value::as_array).map(Vec::as_slice),
        Some([approve, deny]) if approve.as_str() == Some("Approve") && deny.as_str() == Some("Deny"))
}

fn response(request: &Value, result: Value) -> Result<Value> {
    let mut answer = json!({ "type": "extension_ui_response", "id": request_id(request)? });
    let Value::Object(fields) = result else { return Err(anyhow!("dialog response is not an object")) };
    let answer_fields = answer.as_object_mut().ok_or_else(|| anyhow!("dialog response is not an object"))?;
    answer_fields.extend(fields);
    Ok(answer)
}

async fn window_option(view: &View, win: &RpcValue, name: &str) -> Result<RpcValue> {
    view.nvim.call("nvim_get_option_value", vec![RpcValue::from(name), map(vec![("win", win.clone())])]).await
}

async fn set_window_option(view: &View, win: &RpcValue, name: &str, value: RpcValue) -> Result<()> {
    view.nvim.call("nvim_set_option_value", vec![RpcValue::from(name), value, map(vec![("win", win.clone())])]).await?;
    Ok(())
}

async fn set_buffer_option(view: &View, buf: &RpcValue, name: &str, value: RpcValue) -> Result<()> {
    view.nvim.call("nvim_set_option_value", vec![RpcValue::from(name), value, map(vec![("buf", buf.clone())])]).await?;
    Ok(())
}

async fn valid_window(view: &View, win: &RpcValue) -> Result<bool> {
    rpc_bool(&view.nvim.call("nvim_win_is_valid", vec![win.clone()]).await?)
}

async fn window_id(view: &View, win: &RpcValue) -> Result<String> {
    let number = view.nvim.call("nvim_win_get_number", vec![win.clone()]).await?;
    let tab = view.nvim.call("nvim_win_get_tabpage", vec![win.clone()]).await?;
    let tab_number = view.nvim.call("nvim_tabpage_get_number", vec![tab]).await?;
    let id = view.nvim.function("win_getid", vec![number, tab_number]).await?;
    let id = rpc_number(&id)?;
    if id == 0 { return Err(anyhow!("window ID not found")) }
    Ok(id.to_string())
}

async fn valid_buffer(view: &View, buf: &RpcValue) -> Result<bool> {
    rpc_bool(&view.nvim.call("nvim_buf_is_valid", vec![buf.clone()]).await?)
}

async fn key(view: &View, buf: &RpcValue, mode: &str, lhs: &str, action: &str, token: u64) -> Result<()> {
    let rhs = format!("<Cmd>call omp#event('dialog-{action}-{token}')<CR>");
    view.nvim.call("nvim_buf_set_keymap", vec![buf.clone(), RpcValue::from(mode), RpcValue::from(lhs),
        RpcValue::from(rhs), map(vec![("silent", RpcValue::from(true)), ("noremap", RpcValue::from(true))])]).await?;
    Ok(())
}

async fn autocmd(view: &View, event: &str, pattern: (&str, RpcValue), action: &str, token: u64) -> Result<RpcValue> {
    view.nvim.call("nvim_create_autocmd", vec![RpcValue::from(event), map(vec![
        pattern,
        ("command", RpcValue::from(format!("call omp#event('dialog-{action}-{token}')"))),
    ])]).await
}

async fn stop_autocmd(view: &View, id: Option<RpcValue>) -> Result<()> {
    if let Some(id) = id {
        view.nvim.call("nvim_del_autocmd", vec![id]).await?;
    }
    Ok(())
}

async fn notify(view: &View, pending: &mut Pending, approval: bool) -> Result<()> {
    if !cfg!(target_os = "linux") { return Ok(()) }
    for executable in ["notify-send", "gdbus"] {
        let available = view.nvim.function("executable", vec![RpcValue::from(executable)]).await?;
        if rpc_number(&available)? == 0 { return Ok(()) }
    }
    let cwd = view.nvim.function("getcwd", vec![]).await?;
    let cwd = cwd.as_str().ok_or_else(|| anyhow!("Neovim returned invalid working directory"))?;
    let project = Path::new(cwd).file_name().and_then(|name| name.to_str()).filter(|name| !name.is_empty()).unwrap_or("root");
    let mut title = String::from(if approval { "Agent Approval · " } else { "OMP question · " });
    for character in project.chars() {
        match character {
            '&' => title.push_str("&amp;"),
            '<' => title.push_str("&lt;"),
            '>' => title.push_str("&gt;"),
            c if c.is_control() => title.push(' '),
            c => title.push(c),
        }
    }
    match Command::new("notify-send")
        .args(["--app-name=omp", "--expire-time=0", "--print-id", "--hint=string:frcolor:#d55e00"])
        .arg(title).arg("Review and respond in Neovim.").output().await {
        Ok(output) if output.status.success() => {
            match String::from_utf8_lossy(&output.stdout).trim().parse::<u32>() {
                Ok(id) => pending.notification_id = Some(id),
                Err(error) => eprintln!("Desktop notification did not return an id: {error}"),
            }
        }
        Ok(output) => eprintln!("Desktop notification failed: {}", String::from_utf8_lossy(&output.stderr).trim()),
        Err(error) => eprintln!("Desktop notification failed: {error}"),
    }
    Ok(())
}

async fn close_notification(pending: &mut Pending) {
    let Some(id) = pending.notification_id.take() else { return };
    match Command::new("gdbus").args(["call", "--session", "--dest=org.freedesktop.Notifications",
        "--object-path=/org/freedesktop/Notifications", "--method=org.freedesktop.Notifications.CloseNotification"])
        .arg(format!("uint32 {id}")).output().await {
        Ok(output) if output.status.success() => {},
        Ok(output) => eprintln!("Could not dismiss desktop notification: {}", String::from_utf8_lossy(&output.stderr).trim()),
        Err(error) => eprintln!("Could not dismiss desktop notification: {error}"),
    }
}

fn virtual_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> RpcValue {
    rpc_array(lines.into_iter().map(|line| rpc_array([rpc_array([
        RpcValue::from(line), RpcValue::from("Comment"),
    ])])))
}

impl Dialogs {
    pub async fn refresh_decorations(&self, view: &View) -> Result<()> {
        let (Some(buf), Some(namespace)) = (&view.prompt, &self.widget_ns) else { return Ok(()) };
        if !valid_buffer(view, buf).await? { return Ok(()) }
        view.nvim.call("nvim_buf_clear_namespace", vec![buf.clone(), namespace.clone(),
            RpcValue::from(0), RpcValue::from(-1)]).await?;
        let above = self.status.values().map(String::as_str).chain(self.widgets.values()
            .filter(|widget| !widget.below_editor).flat_map(|widget| widget.lines.iter().map(String::as_str)));
        let above: Vec<&str> = above.collect();
        if !above.is_empty() {
            view.nvim.call("nvim_buf_set_extmark", vec![buf.clone(), namespace.clone(), RpcValue::from(0), RpcValue::from(0),
                map(vec![("virt_lines", virtual_lines(above)), ("virt_lines_above", RpcValue::from(true)),
                    ("virt_lines_leftcol", RpcValue::from(true)), ("right_gravity", RpcValue::from(false))])]).await?;
        }
        let below: Vec<&str> = self.widgets.values().filter(|widget| widget.below_editor)
            .flat_map(|widget| widget.lines.iter().map(String::as_str)).collect();
        if !below.is_empty() {
            let count = view.nvim.call("nvim_buf_line_count", vec![buf.clone()]).await?;
            let row = rpc_number(&count)?.saturating_sub(1);
            let row = i64::try_from(row).context("prompt row exceeds supported range")?;
            let column = view.lines(buf, row, row + 1).await?.first().context("prompt final line missing")?.len();
            // Right gravity follows Enter onto the new final line.
            view.nvim.call("nvim_buf_set_extmark", vec![buf.clone(), namespace.clone(), RpcValue::from(row), RpcValue::from(column),
                map(vec![("virt_lines", virtual_lines(below)), ("virt_lines_above", RpcValue::from(false)),
                    ("virt_lines_leftcol", RpcValue::from(true))])]).await?;
        }
        Ok(())
    }

    async fn update_decorations(&mut self, view: &View) -> Result<()> {
        if self.widget_ns.is_none() {
            self.widget_ns = Some(view.nvim.call("nvim_create_namespace", vec![RpcValue::from("omp_extension_widgets")]).await?);
        }
        self.refresh_decorations(view).await
    }

    fn insert(&mut self, request: &Value, kind: Kind) -> Result<u64> {
        request_id(request)?;
        let token = self.next_token.checked_add(1).ok_or_else(|| anyhow!("dialog token overflow"))?;
        self.next_token = token;
        self.pending.insert(token, Pending { request: request.clone(), kind, buf: None, win: None,
            closed_autocmd: None, moved_autocmd: None, inline_window: None, notification_id: None });
        Ok(token)
    }

    fn token_for_id(&self, id: &Value) -> Option<u64> {
        self.pending.iter().find(|(_, pending)| pending.request.get("id") == Some(id)).map(|(token, _)| *token)
    }

    async fn dismiss(view: &View, pending: &mut Pending) -> Result<()> {
        close_notification(pending).await;
        stop_autocmd(view, pending.closed_autocmd.take()).await?;
        stop_autocmd(view, pending.moved_autocmd.take()).await?;
        if let (Some(win), Some(buf), Some(inline)) = (&pending.win, &pending.buf, &pending.inline_window) {
            if valid_window(view, win).await?
                && view.nvim.call("nvim_win_get_buf", vec![win.clone()]).await? == *buf {
                let prompt = view.prompt.as_ref().ok_or_else(|| anyhow!("prompt buffer missing"))?;
                view.nvim.call("nvim_win_set_buf", vec![win.clone(), prompt.clone()]).await?;
                set_window_option(view, win, "cursorline", inline.cursorline.clone()).await?;
                set_window_option(view, win, "linebreak", inline.linebreak.clone()).await?;
                set_window_option(view, win, "winfixheight", RpcValue::from(false)).await?;
                view.nvim.call("nvim_win_set_height", vec![win.clone(), inline.height.clone()]).await?;
                set_window_option(view, win, "winfixheight", inline.winfixheight.clone()).await?;
                if view.nvim.call("nvim_get_current_win", vec![]).await? == *win
                    && valid_window(view, &inline.previous_win).await? {
                    view.nvim.call("nvim_set_current_win", vec![inline.previous_win.clone()]).await?;
                    if inline.was_insert { view.nvim.command("startinsert").await?; }
                }
            }
        } else if let Some(win) = pending.win.as_ref() {
            if valid_window(view, win).await? {
                view.nvim.call("nvim_win_close", vec![win.clone(), RpcValue::from(true)]).await?;
            }
        }
        if let Some(buf) = pending.buf.as_ref() {
            if valid_buffer(view, buf).await? {
                view.nvim.call("nvim_buf_delete", vec![buf.clone(), map(vec![("force", RpcValue::from(true))])]).await?;
            }
        }
        Ok(())
    }

    async fn cancel_token(&mut self, token: u64, view: &View) -> Result<bool> {
        let Some(mut pending) = self.pending.remove(&token) else { return Ok(false) };
        let was_active = self.active_choice == Some(token);
        if was_active { self.active_choice = None; }
        self.choices.retain(|queued| *queued != token);
        Self::dismiss(view, &mut pending).await?;
        Ok(was_active)
    }

    async fn cancel_id(&mut self, id: &Value, view: &mut View) -> Result<()> {
        if let Some(token) = self.token_for_id(id) {
            if self.cancel_token(token, view).await? { self.show_next(view).await?; }
        }
        Ok(())
    }

    async fn reply(&mut self, token: u64, result: Value, view: &mut View, session_dir: &Path) -> Result<Vec<Value>> {
        let Some(pending) = self.pending.get(&token) else { return Ok(Vec::new()) };
        if result.get("value").and_then(Value::as_str) == Some("Approve") && approvals::eligible(&pending.request) {
            if let Err(error) = approvals::remember(session_dir, &pending.request) {
                view.append_text(&format!("Approved once; could not save project grant: {error:#}")).await?;
            }
        }
        let answer = response(&pending.request, result)?;
        let active = self.cancel_token(token, view).await?;
        if active { self.show_next(view).await?; }
        Ok(vec![answer])
    }

    async fn selection_namespace(&mut self, view: &View) -> Result<RpcValue> {
        if let Some(namespace) = &self.selection_ns { return Ok(namespace.clone()) }
        let namespace = view.nvim.call("nvim_create_namespace", vec![RpcValue::from("omp_dialog_selection")]).await?;
        self.selection_ns = Some(namespace.clone());
        Ok(namespace)
    }

    async fn mark_selection(&mut self, token: u64, view: &View) -> Result<()> {
        if self.active_choice != Some(token) { return Ok(()) }
        let Some(pending) = self.pending.get(&token) else { return Ok(()) };
        let (Some(buf), Some(win)) = (&pending.buf, &pending.win) else { return Ok(()) };
        let (buf, win) = (buf.clone(), win.clone());
        if !valid_window(view, &win).await? || view.nvim.call("nvim_win_get_buf", vec![win.clone()]).await? != buf {
            return Ok(())
        }
        let count = if pending.request.get("method").and_then(Value::as_str) == Some("confirm") { 2 } else {
            pending.request.get("options").and_then(Value::as_array).map(Vec::len)
                .ok_or_else(|| anyhow!("selection request has no options"))?
        };
        let cursor = view.nvim.call("nvim_win_get_cursor", vec![win.clone()]).await?;
        let row = cursor.as_array().and_then(|parts| parts.first()).ok_or_else(|| anyhow!("invalid selection cursor"))?;
        let row = rpc_number(row)?;
        let namespace = self.selection_namespace(view).await?;
        view.nvim.call("nvim_buf_clear_namespace", vec![buf.clone(), namespace.clone(), RpcValue::from(0), RpcValue::from(-1)]).await?;
        if (2..count + 2).contains(&row) {
            view.nvim.call("nvim_buf_set_extmark", vec![buf.clone(), namespace, RpcValue::from(row - 1), RpcValue::from(0),
                map(vec![("virt_text", rpc_array([rpc_array([RpcValue::from("> "), RpcValue::from("WarningMsg")])])),
                    ("virt_text_pos", RpcValue::from("inline"))])]).await?;
        }
        Ok(())
    }

    async fn show_next(&mut self, view: &mut View) -> Result<()> {
        if self.active_choice.is_some() { return Ok(()) }
        while let Some(token) = self.choices.pop_front() {
            if !self.pending.contains_key(&token) { continue }
            self.show_choice(token, view).await?;
            return Ok(())
        }
        Ok(())
    }

    async fn show_choice(&mut self, token: u64, view: &mut View) -> Result<()> {
        if !view.window_displays(&view.prompt_win, &view.prompt).await? {
            let previous_prompt = view.prompt.clone();
            view.open().await?;
            if view.prompt != previous_prompt { self.refresh_decorations(view).await?; }
        }
        let win = view.prompt_win.as_ref().ok_or_else(|| anyhow!("prompt window missing"))?.clone();
        let pending = self.pending.get(&token).ok_or_else(|| anyhow!("queued dialog missing"))?;
        let request = &pending.request;
        let confirm = request.get("method").and_then(Value::as_str) == Some("confirm");
        let title = request.get("title").and_then(Value::as_str).unwrap_or("");
        let mut title_lines = title.split('\n');
        let mut lines = vec![title_lines.next().ok_or_else(|| anyhow!("dialog title missing first line"))?.to_owned()];
        let options = if confirm { None } else {
            Some(request.get("options").and_then(Value::as_array)
                .ok_or_else(|| anyhow!("selection request has no options"))?)
        };
        let tool_approval = !confirm && tool_choice(request);
        if confirm {
            lines.extend(["Reject".to_owned(), "Approve".to_owned()]);
        } else if let Some(options) = options {
            for (index, option) in options.iter().enumerate() {
                let option = option.as_str().ok_or_else(|| anyhow!("selection option must be text"))?;
                let detail = request.get("optionDetails").and_then(Value::as_array)
                    .and_then(|details| details.get(index))
                    .and_then(|detail| detail.get("description"))
                    .and_then(Value::as_str);
                let label = if tool_approval && index == 1 { "Reject" } else { option };
                let shortcut = if tool_approval { if index == 0 { " [a]" } else { " [r]" } } else { "" };
                let mut line = String::from(label);
                line.push_str(shortcut);
                if let Some(description) = detail {
                    line.push_str(" — ");
                    line.push_str(description);
                }
                lines.push(line);
            }
        }
        lines.push(String::new());
        lines.extend(title_lines.map(str::to_owned));
        if confirm { lines.extend(request.get("message").and_then(Value::as_str).unwrap_or("").split('\n').map(str::to_owned)); }
        let buf = view.nvim.call("nvim_create_buf", vec![RpcValue::from(false), RpcValue::from(true)]).await?;
        view.set_lines(&buf, 0, -1, &lines).await?;
        set_buffer_option(view, &buf, "modifiable", RpcValue::from(false)).await?;
        view.nvim.call("nvim_buf_set_var", vec![buf.clone(), RpcValue::from("airline_disable_statusline"), RpcValue::from(1)]).await?;
        let mode = view.nvim.call("nvim_get_mode", vec![]).await?;
        let was_insert = match mode {
            RpcValue::Map(fields) => fields.iter().find(|(key, _)| key.as_str() == Some("mode"))
                .and_then(|(_, value)| value.as_str()).ok_or_else(|| anyhow!("invalid Neovim mode"))?.starts_with('i'),
            _ => return Err(anyhow!("invalid Neovim mode")),
        };
        let inline = InlineWindow {
            height: view.nvim.call("nvim_win_get_height", vec![win.clone()]).await?,
            winfixheight: window_option(view, &win, "winfixheight").await?,
            linebreak: window_option(view, &win, "linebreak").await?,
            cursorline: window_option(view, &win, "cursorline").await?,
            previous_win: view.nvim.call("nvim_get_current_win", vec![]).await?,
            was_insert,
        };
        let pending = self.pending.get_mut(&token).ok_or_else(|| anyhow!("queued dialog missing"))?;
        pending.buf = Some(buf.clone());
        pending.win = Some(win.clone());
        pending.inline_window = Some(inline);
        self.active_choice = Some(token);
        set_window_option(view, &win, "winfixheight", RpcValue::from(false)).await?;
        view.nvim.call("nvim_win_set_buf", vec![win.clone(), buf.clone()]).await?;
        set_window_option(view, &win, "linebreak", RpcValue::from(true)).await?;
        let width = rpc_number(&view.nvim.call("nvim_win_get_width", vec![win.clone()]).await?)?.max(1);
        let mut rows = 0usize;
        for line in &lines {
            let displayed = rpc_number(&view.nvim.function("strdisplaywidth", vec![RpcValue::from(line.as_str())]).await?)?;
            rows = rows.saturating_add(displayed.max(1).div_ceil(width));
        }
        let editor_lines = rpc_number(&view.nvim.call("nvim_get_option_value", vec![RpcValue::from("lines"), map(vec![])]).await?)?;
        view.nvim.call("nvim_win_set_height", vec![win.clone(), RpcValue::from(rows.min(editor_lines.saturating_sub(6).max(4)))]).await?;
        set_window_option(view, &win, "cursorline", RpcValue::from(true)).await?;
        view.nvim.call("nvim_set_current_win", vec![win.clone()]).await?;
        let selected = if tool_approval { 2 } else { 1 };
        view.nvim.call("nvim_win_set_cursor", vec![win.clone(), rpc_array([RpcValue::from(selected + 1), RpcValue::from(0)])]).await?;
        if was_insert { view.nvim.command("stopinsert").await?; }
        self.mark_selection(token, view).await?;
        let moved = autocmd(view, "CursorMoved", ("buffer", buf.clone()), "move", token).await?;
        let closed = autocmd(view, "WinClosed", ("pattern", RpcValue::from(window_id(view, &win).await?)), "closed", token).await?;
        let pending = self.pending.get_mut(&token).ok_or_else(|| anyhow!("queued dialog missing"))?;
        pending.moved_autocmd = Some(moved);
        pending.closed_autocmd = Some(closed);
        for (lhs, action) in [("<CR>", "enter"), ("q", "cancel"), ("<Esc>", "cancel")] {
            key(view, &buf, "n", lhs, action, token).await?;
        }
        if tool_approval || confirm {
            key(view, &buf, "n", "a", "approve", token).await?;
            key(view, &buf, "n", "r", "reject", token).await?;
        }
        let pending = self.pending.get_mut(&token).ok_or_else(|| anyhow!("queued dialog missing"))?;
        notify(view, pending, tool_approval || confirm).await
    }

    async fn open_float(&mut self, token: u64, view: &View, title: &str, lines: &[String], editor: bool) -> Result<RpcValue> {
        let buf = view.nvim.call("nvim_create_buf", vec![RpcValue::from(false), RpcValue::from(true)]).await?;
        view.set_lines(&buf, 0, -1, lines).await?;
        let columns = rpc_number(&view.nvim.call("nvim_get_option_value", vec![RpcValue::from("columns"), map(vec![])]).await?)?;
        let editor_lines = rpc_number(&view.nvim.call("nvim_get_option_value", vec![RpcValue::from("lines"), map(vec![])]).await?)?;
        let width = columns.saturating_sub(4).clamp(1, 80);
        let height = (if editor { 12 } else { lines.len() }).min(editor_lines.saturating_sub(4)).max(1);
        let win = view.nvim.call("nvim_open_win", vec![buf.clone(), RpcValue::from(true), map(vec![
            ("relative", RpcValue::from("editor")), ("row", RpcValue::from(editor_lines.saturating_sub(height) / 2)),
            ("col", RpcValue::from(columns.saturating_sub(width) / 2)),
            ("width", RpcValue::from(width)), ("height", RpcValue::from(height)),
            ("border", RpcValue::from("single")), ("title", RpcValue::from(title)),
        ])]).await?;
        set_window_option(view, &win, "wrap", RpcValue::from(true)).await?;
        set_window_option(view, &win, "linebreak", RpcValue::from(true)).await?;
        if !editor { set_window_option(view, &win, "cursorline", RpcValue::from(false)).await?; }
        let closed = autocmd(view, "WinClosed", ("pattern", RpcValue::from(window_id(view, &win).await?)), "closed", token).await?;
        let pending = self.pending.get_mut(&token).ok_or_else(|| anyhow!("new floating dialog missing"))?;
        pending.buf = Some(buf.clone());
        pending.win = Some(win);
        pending.closed_autocmd = Some(closed);
        key(view, &buf, "n", "q", "cancel", token).await?;
        key(view, &buf, "n", "<Esc>", "cancel", token).await?;
        Ok(buf)
    }

    pub async fn handle(&mut self, request: &Value, view: &mut View, session_dir: &Path) -> Result<Vec<Value>> {
        let method = field(request, "method")?;
        match method {
            "cancel" => {
                let target = request.get("targetId").ok_or_else(|| anyhow!("cancel request missing targetId"))?;
                self.cancel_id(target, view).await?;
            }
            "notify" => view.append_text(&format!("Agent: {}", field(request, "message")?)).await?,
            "set_editor_text" => {
                view.set_prompt(field(request, "text")?).await?;
                self.refresh_decorations(view).await?;
            }
            "setStatus" => {
                let key = field(request, "statusKey")?.to_owned();
                match request.get("statusText") {
                    Some(Value::String(text)) => { self.status.insert(key, text.clone()); }
                    Some(Value::Null) | None => { self.status.remove(&key); }
                    _ => return Err(anyhow!("extension statusText must be text or absent")),
                }
                self.update_decorations(view).await?;
            }
            "setWidget" => {
                let key = field(request, "widgetKey")?.to_owned();
                match request.get("widgetLines") {
                    Some(Value::Array(lines)) => {
                        let lines = lines.iter().map(|line| line.as_str()
                            .map(str::to_owned).ok_or_else(|| anyhow!("extension widget line is not text")))
                            .collect::<Result<Vec<_>>>()?;
                        let below_editor = match request.get("widgetPlacement").and_then(Value::as_str) {
                            Some("belowEditor") => true,
                            Some("aboveEditor") | None => false,
                            Some(other) => return Err(anyhow!("unsupported widget placement: {other}")),
                        };
                        self.widgets.insert(key, Widget { lines, below_editor });
                    }
                    Some(Value::Null) | None => { self.widgets.remove(&key); }
                    _ => return Err(anyhow!("extension widgetLines must be text lines or absent")),
                }
                self.update_decorations(view).await?;
            }
            "setTitle" => {
                view.nvim.call("nvim_set_option_value", vec![RpcValue::from("titlestring"),
                    RpcValue::from(field(request, "title")?), map(vec![])]).await?;
                view.nvim.call("nvim_set_option_value", vec![RpcValue::from("title"),
                    RpcValue::from(true), map(vec![])]).await?;
            }
            "select" | "confirm" => {
                let id = request_id(request)?;
                self.cancel_id(&id, view).await?;
                if approvals::eligible(request) {
                    match approvals::matches(session_dir, request) {
                        Ok(true) => {
                            view.append_text(&format!("Reused project approval: {}", field(request, "title")?)).await?;
                            return Ok(vec![response(request, json!({ "value": "Approve" }))?]);
                        }
                        Ok(false) => {},
                        Err(error) => view.append_text(&format!("Approval list unreadable: {error:#}")).await?,
                    }
                }
                let token = self.insert(request, Kind::Choice)?;
                self.choices.push_back(token);
                self.show_next(view).await?;
            }
            "input" => {
                let id = request_id(request)?;
                self.cancel_id(&id, view).await?;
                let token = self.insert(request, Kind::Input)?;
                let title = field(request, "title")?;
                let placeholder = request.get("placeholder").and_then(Value::as_str)
                    .map(|placeholder| format!(" ({placeholder})")).unwrap_or(String::new());
                let buf = self.open_float(token, view, &format!("{title}{placeholder}:"), &[String::new()], false).await?;
                for mode in ["n", "i"] { key(view, &buf, mode, "<CR>", "enter", token).await?; }
                key(view, &buf, "i", "<Esc>", "cancel", token).await?;
                view.nvim.command("startinsert").await?;
                let pending = self.pending.get_mut(&token).ok_or_else(|| anyhow!("new input dialog missing"))?;
                notify(view, pending, false).await?;
            }
            "editor" => {
                let id = request_id(request)?;
                self.cancel_id(&id, view).await?;
                let token = self.insert(request, Kind::Editor)?;
                let lines: Vec<String> = request.get("prefill").and_then(Value::as_str).unwrap_or("").split('\n').map(str::to_owned).collect();
                let buf = self.open_float(token, view, field(request, "title")?, &lines, true).await?;
                key(view, &buf, "n", "<CR>", "enter", token).await?;
                let pending = self.pending.get_mut(&token).ok_or_else(|| anyhow!("new editor dialog missing"))?;
                notify(view, pending, false).await?;
            }
            "open_url" => {
                view.append_text(request.get("instructions").and_then(Value::as_str).unwrap_or("Open URL:")).await?;
                let url = request.get("launchUrl").and_then(Value::as_str)
                    .or_else(|| request.get("url").and_then(Value::as_str))
                    .ok_or_else(|| anyhow!("open_url request missing URL"))?;
                view.append_text(url).await?;
            }
            _ => return Err(anyhow!("unsupported extension UI method: {method}")),
        }
        Ok(Vec::new())
    }

    pub async fn event(&mut self, action: &str, view: &mut View, session_dir: &Path) -> Result<Vec<Value>> {
        let Some((name, raw_token)) = action.strip_prefix("dialog-").and_then(|event| event.rsplit_once('-')) else {
            return Err(anyhow!("unrecognized dialog event: {action}"));
        };
        let token = raw_token.parse::<u64>().with_context(|| format!("invalid dialog event token: {action}"))?;
        let Some(pending) = self.pending.get(&token) else { return Ok(Vec::new()) };
        let kind = pending.kind;
        let buf = pending.buf.clone();
        let win = pending.win.clone();
        match name {
            "move" if kind == Kind::Choice => { self.mark_selection(token, view).await?; Ok(Vec::new()) }
            "closed" => {
                let cancelled = dismissal(&pending.request);
                self.reply(token, cancelled, view, session_dir).await
            },
            "cancel" | "enter" | "approve" | "reject" => {
                let (Some(buf), Some(win)) = (buf, win) else { return Ok(Vec::new()) };
                if !valid_window(view, &win).await? || view.nvim.call("nvim_win_get_buf", vec![win.clone()]).await? != buf {
                    return Ok(Vec::new());
                }
                let result = match name {
                    "cancel" => {
                        if kind == Kind::Input { view.nvim.command("stopinsert").await?; }
                        dismissal(&pending.request)
                    },
                    "approve" if kind == Kind::Choice && self.active_choice == Some(token) => {
                        if pending.request.get("method").and_then(Value::as_str) == Some("confirm") {
                            json!({ "confirmed": true })
                        } else if tool_choice(&pending.request) { json!({ "value": "Approve" }) }
                        else { return Ok(Vec::new()) }
                    }
                    "reject" if kind == Kind::Choice && self.active_choice == Some(token) => {
                        if pending.request.get("method").and_then(Value::as_str) == Some("confirm") {
                            json!({ "confirmed": false })
                        } else if tool_choice(&pending.request) { json!({ "value": "Deny" }) }
                        else { return Ok(Vec::new()) }
                    }
                    "enter" if kind == Kind::Choice && self.active_choice == Some(token) => {
                        let cursor = view.nvim.call("nvim_win_get_cursor", vec![win]).await?;
                        let row = cursor.as_array().and_then(|parts| parts.first()).ok_or_else(|| anyhow!("invalid selection cursor"))?;
                        let row = rpc_number(row)?;
                        let Some(index) = row.checked_sub(2) else { return Ok(Vec::new()) };
                        if pending.request.get("method").and_then(Value::as_str) == Some("confirm") {
                            if index > 1 { return Ok(Vec::new()) }
                            json!({ "confirmed": index == 1 })
                        } else {
                            let Some(value) = pending.request.get("options").and_then(Value::as_array)
                                .and_then(|options| options.get(index)) else { return Ok(Vec::new()) };
                            json!({ "value": value })
                        }
                    }
                    "enter" if kind == Kind::Input => {
                        let value = view.lines(&buf, 0, 1).await?.into_iter().next()
                            .ok_or_else(|| anyhow!("input dialog has no first line"))?;
                        view.nvim.command("stopinsert").await?;
                        json!({ "value": value })
                    }
                    "enter" if kind == Kind::Editor => json!({ "value": view.lines(&buf, 0, -1).await?.join("\n") }),
                    _ => return Ok(Vec::new()),
                };
                self.reply(token, result, view, session_dir).await
            }
            _ => Err(anyhow!("unrecognized dialog event: {action}")),
        }
    }

    pub async fn clear(&mut self, view: &mut View) -> Result<()> {
        self.active_choice = None;
        self.choices.clear();
        let mut pending = std::mem::take(&mut self.pending);
        self.status.clear();
        self.widgets.clear();
        self.refresh_decorations(view).await?;
        let mut failure = None;
        for dialog in pending.values_mut() {
            if let Err(error) = Self::dismiss(view, dialog).await {
                if failure.is_none() { failure = Some(error); }
                else { eprintln!("Could not dismiss dialog: {error:#}"); }
            }
        }
        if let Some(error) = failure { return Err(error) }
        Ok(())
    }

    pub async fn focus(&self, view: &View) -> Result<bool> {
        let Some(pending) = self.active_choice.and_then(|token| self.pending.get(&token)) else { return Ok(false) };
        let (Some(win), Some(buf)) = (&pending.win, &pending.buf) else { return Ok(false) };
        if !valid_window(view, win).await? || view.nvim.call("nvim_win_get_buf", vec![win.clone()]).await? != *buf {
            return Ok(false);
        }
        view.nvim.call("nvim_set_current_win", vec![win.clone()]).await?;
        Ok(true)
    }
}
