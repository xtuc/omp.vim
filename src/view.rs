use crate::nvim::Nvim;
use crate::render::Line;
use crate::tables;
use anyhow::{Result, anyhow};
use rmpv::Value;

pub fn map(fields: Vec<(&str, Value)>) -> Value {
    Value::Map(fields.into_iter().map(|(key, value)| (Value::from(key), value)).collect())
}
fn array(items: impl IntoIterator<Item = Value>) -> Value {
    Value::Array(items.into_iter().collect())
}
fn number(value: &Value) -> Result<usize> {
    value.as_u64().map(|n| n as usize).ok_or_else(|| anyhow!("expected numeric Neovim RPC response: {value:?}"))
}
fn string(value: &Value) -> Result<String> {
    value.as_str().map(str::to_owned).ok_or_else(|| anyhow!("expected string Neovim RPC response: {value:?}"))
}

struct TableBlock {
    mark: usize,
    raw: Vec<String>,
    count: usize,
}
struct Stream {
    row: usize,
    reason: bool,
    text: String,
}

pub struct View {
    pub nvim: Nvim,
    pub transcript: Option<Value>,
    pub prompt: Option<Value>,
    pub transcript_win: Option<Value>,
    pub prompt_win: Option<Value>,
    highlight_ns: usize,
    reason_ns: usize,
    table_ns: usize,
    tables: Vec<TableBlock>,
    pending: Option<Stream>,
    reason_mark_end: Option<usize>,
    pub answer_row: Option<usize>,
    pub reason_row: Option<usize>,
}

impl View {
    pub async fn new(nvim: Nvim) -> Result<Self> {
        let highlight_ns = number(&nvim.call("nvim_create_namespace", vec![Value::from("omp_transcript")]).await?)?;
        let reason_ns = number(&nvim.call("nvim_create_namespace", vec![Value::from("omp_reasoning")]).await?)?;
        let table_ns = number(&nvim.call("nvim_create_namespace", vec![Value::from("omp_tables")]).await?)?;
        Ok(Self { nvim, transcript: None, prompt: None, transcript_win: None, prompt_win: None,
            highlight_ns, reason_ns, table_ns, tables: Vec::new(), pending: None,
            reason_mark_end: None, answer_row: None, reason_row: None })
    }

    async fn buffer_valid(&self, buf: &Value) -> Result<bool> {
        Ok(self.nvim.call("nvim_buf_is_valid", vec![buf.clone()]).await?.as_bool() == Some(true))
    }
    async fn window_valid(&self, win: &Value) -> Result<bool> {
        Ok(self.nvim.call("nvim_win_is_valid", vec![win.clone()]).await?.as_bool() == Some(true))
    }
    pub async fn window_displays(&self, win: &Option<Value>, buf: &Option<Value>) -> Result<bool> {
        let (Some(win), Some(buf)) = (win, buf) else { return Ok(false) };
        Ok(self.window_valid(win).await? && self.nvim.call("nvim_win_get_buf", vec![win.clone()]).await? == *buf)
    }
    async fn buf_option(&self, buf: &Value, name: &str, value: Value) -> Result<()> {
        self.nvim.call("nvim_set_option_value", vec![Value::from(name), value,
            map(vec![("buf", buf.clone())])]).await?;
        Ok(())
    }
    async fn win_option(&self, win: &Value, name: &str, value: Value) -> Result<()> {
        self.nvim.call("nvim_set_option_value", vec![Value::from(name), value,
            map(vec![("win", win.clone())])]).await?;
        Ok(())
    }
    async fn key(&self, buf: &Value, mode: &str, lhs: &str, action: &str) -> Result<()> {
        self.nvim.call("nvim_buf_set_keymap", vec![buf.clone(), Value::from(mode),
            Value::from(lhs), Value::from(format!("<Cmd>call omp#event('{action}')<CR>")),
            map(vec![("silent", Value::from(true)), ("noremap", Value::from(true))])]).await?;
        Ok(())
    }
    async fn key_rhs(&self, buf: &Value, mode: &str, lhs: &str, rhs: &str) -> Result<()> {
        self.nvim.call("nvim_buf_set_keymap", vec![buf.clone(), Value::from(mode), Value::from(lhs),
            Value::from(rhs), map(vec![("silent", Value::from(true)), ("noremap", Value::from(true))])]).await?;
        Ok(())
    }
    async fn current_window(&self) -> Result<Value> {
        self.nvim.call("nvim_get_current_win", vec![]).await
    }
    pub async fn transcript_width(&self) -> Result<usize> {
        let win = self.transcript_win.as_ref().ok_or_else(|| anyhow!("transcript window is not open"))?;
        number(&self.nvim.call("nvim_win_get_width", vec![win.clone()]).await?)
    }
    pub async fn open(&mut self) -> Result<()> {
        if self.window_displays(&self.prompt_win, &self.prompt).await?
            && self.window_displays(&self.transcript_win, &self.transcript).await? {
            let prompt_win = self.prompt_win.as_ref().ok_or_else(|| anyhow!("prompt window missing"))?.clone();
            if let Some(transcript_win) = self.transcript_win.as_ref() {
                self.win_option(transcript_win, "statusline", Value::from("%#Normal#%{repeat(' ',winwidth(0))}")).await?;
            }
            self.win_option(&prompt_win, "statusline", Value::from("%!omp#statusline()")).await?;
            self.win_option(&prompt_win, "winbar", Value::from("%!omp#divider()")).await?;
            self.nvim.call("nvim_set_current_win", vec![prompt_win]).await?;
            self.scroll_to_end().await?;
            return Ok(());
        }
        for (win, buf) in [(&self.prompt_win, &self.prompt), (&self.transcript_win, &self.transcript)] {
            if self.window_displays(win, buf).await? {
                if let Some(win) = win {
                    self.nvim.call("nvim_win_close", vec![win.clone(), Value::from(true)]).await?;
                }
            }
        }
        let transcript = match self.transcript.as_ref() {
            Some(buf) if self.buffer_valid(buf).await? => buf.clone(),
            _ => {
                let buf = self.nvim.call("nvim_create_buf", vec![Value::from(false), Value::from(true)]).await?;
                self.buf_option(&buf, "bufhidden", Value::from("hide")).await?;
                self.buf_option(&buf, "filetype", Value::from("omp")).await?;
                self.buf_option(&buf, "syntax", Value::from("omp")).await?;
                self.nvim.call("nvim_buf_set_var", vec![buf.clone(), Value::from("airline_disable_statusline"), Value::from(1)]).await?;
                self.nvim.call("nvim_buf_set_lines", vec![buf.clone(), Value::from(0), Value::from(-1), Value::from(false), array([Value::from("Agent starting...")])]).await?;
                self.buf_option(&buf, "modifiable", Value::from(false)).await?;
                for key in ["i", "I", "a", "A", "o", "O", "s", "S", "R", "C", "gi", "gI"] {
                    self.key(&buf, "n", key, "edit-prompt").await?;
                }
                self.transcript = Some(buf.clone());
                buf
            }
        };
        let prompt = match self.prompt.as_ref() {
            Some(buf) if self.buffer_valid(buf).await? => buf.clone(),
            _ => {
                let buf = self.nvim.call("nvim_create_buf", vec![Value::from(false), Value::from(true)]).await?;
                self.buf_option(&buf, "bufhidden", Value::from("hide")).await?;
                self.buf_option(&buf, "filetype", Value::from("omp")).await?;
                self.buf_option(&buf, "syntax", Value::from("omp")).await?;
                self.nvim.call("nvim_buf_set_var", vec![buf.clone(), Value::from("airline_disable_statusline"), Value::from(1)]).await?;
                self.key(&buf, "n", "<CR>", "submit").await?;
                self.key(&buf, "n", "<C-c>", "abort").await?;
                self.key(&buf, "n", "<C-r>", "history-picker").await?;
                self.key_rhs(&buf, "i", "<C-r>", "<Esc><Cmd>call omp#event('history-picker')<CR>").await?;
                for (key, direction, event_key) in [("<Up>", "up", "Up"), ("k", "up", "k"),
                    ("<Down>", "down", "Down"), ("j", "down", "j")] {
                    self.key(&buf, "n", key, &format!("history-{direction}-{event_key}")).await?;
                    if key.starts_with('<') {
                        self.key(&buf, "i", key, &format!("history-{direction}-{event_key}")).await?;
                    }
                }
                self.nvim.call("nvim_create_autocmd", vec![Value::from("WinEnter"), map(vec![
                    ("buffer", buf.clone()),
                    ("command", Value::from("call omp#event('prompt-enter')")),
                ])]).await?;
                self.prompt = Some(buf.clone());
                buf
            }
        };
        let columns = number(&self.nvim.call("nvim_get_option_value", vec![Value::from("columns"), map(vec![])]).await?)?;
        self.nvim.command(&format!("botright {}vnew", (columns as f64 * 0.45).floor() as usize)).await?;
        let tw = self.current_window().await?;
        self.nvim.call("nvim_win_set_buf", vec![tw.clone(), transcript]).await?;
        for (name, value) in [("wrap", Value::from(true)), ("linebreak", Value::from(true)),
            ("number", Value::from(false)), ("relativenumber", Value::from(false)),
            ("signcolumn", Value::from("no"))] {
            self.win_option(&tw, name, value).await?;
        }
        self.win_option(&tw, "statusline", Value::from("%#Normal#%{repeat(' ',winwidth(0))}")).await?;
        self.nvim.command("belowright split").await?;
        let pw = self.current_window().await?;
        self.nvim.call("nvim_win_set_buf", vec![pw.clone(), prompt]).await?;
        for (name, value) in [("wrap", Value::from(true)), ("linebreak", Value::from(true)),
            ("number", Value::from(false)), ("relativenumber", Value::from(false)),
            ("signcolumn", Value::from("no"))] {
            self.win_option(&pw, name, value).await?;
        }
        self.win_option(&pw, "statusline", Value::from("%!omp#statusline()")).await?;
        self.win_option(&pw, "winbar", Value::from("%!omp#divider()")).await?;
        self.nvim.call("nvim_win_set_height", vec![pw.clone(), Value::from(10)]).await?;
        self.win_option(&pw, "winfixheight", Value::from(true)).await?;
        self.transcript_win = Some(tw);
        self.prompt_win = Some(pw.clone());
        self.nvim.call("nvim_set_current_win", vec![pw]).await?;
        self.resize_tables().await?;
        Ok(())
    }

    pub async fn line_count(&self) -> Result<usize> {
        let buf = self.transcript.as_ref().ok_or_else(|| anyhow!("transcript buffer missing"))?;
        number(&self.nvim.call("nvim_buf_line_count", vec![buf.clone()]).await?)
    }
    pub async fn lines(&self, buf: &Value, first: i64, last: i64) -> Result<Vec<String>> {
        let result = self.nvim.call("nvim_buf_get_lines", vec![buf.clone(), Value::from(first), Value::from(last), Value::from(false)]).await?;
        let Value::Array(rows) = result else { return Err(anyhow!("Neovim returned invalid buffer lines")) };
        rows.iter().map(string).collect()
    }
    pub async fn set_lines(&self, buf: &Value, first: i64, last: i64, lines: &[String]) -> Result<()> {
        self.set_text(buf, first, last, lines.iter().map(String::as_str)).await
    }
    async fn set_text<'a>(&self, buf: &Value, first: i64, last: i64, lines: impl IntoIterator<Item = &'a str>) -> Result<()> {
        let readonly = self.transcript.as_ref() == Some(buf);
        if readonly { self.buf_option(buf, "modifiable", Value::from(true)).await?; }
        let result = self.nvim.call("nvim_buf_set_lines", vec![buf.clone(), Value::from(first), Value::from(last),
            Value::from(false), array(lines.into_iter().map(Value::from))]).await;
        if readonly { self.buf_option(buf, "modifiable", Value::from(false)).await?; }
        result?;
        Ok(())
    }
    async fn insert_text(&self, buf: &Value, row: usize, col: usize, text: &str) -> Result<()> {
        self.buf_option(buf, "modifiable", Value::from(true)).await?;
        let result = self.nvim.call("nvim_buf_set_text", vec![buf.clone(), Value::from(row), Value::from(col),
            Value::from(row), Value::from(col), array(text.split('\n').map(Value::from))]).await;
        self.buf_option(buf, "modifiable", Value::from(false)).await?;
        result?;
        Ok(())
    }
    async fn should_follow(&self) -> Result<bool> {
        if !self.window_displays(&self.transcript_win, &self.transcript).await? { return Ok(false) }
        if self.current_window().await? == *self.prompt_win.as_ref().ok_or_else(|| anyhow!("prompt window missing"))? {
            return Ok(true);
        }
        let win = self.transcript_win.as_ref().ok_or_else(|| anyhow!("transcript window missing"))?;
        let cursor = self.nvim.call("nvim_win_get_cursor", vec![win.clone()]).await?;
        let Value::Array(pos) = cursor else { return Ok(false) };
        Ok(pos.first().and_then(Value::as_u64) == Some(self.line_count().await? as u64))
    }
    pub async fn scroll_to_end(&self) -> Result<()> {
        if !self.window_displays(&self.transcript_win, &self.transcript).await? { return Ok(()) }
        let win = self.transcript_win.as_ref().ok_or_else(|| anyhow!("transcript window missing"))?;
        let buf = self.transcript.as_ref().ok_or_else(|| anyhow!("transcript buffer missing"))?;
        let count = self.line_count().await?;
        let last = self.lines(buf, count as i64 - 1, count as i64).await?.into_iter().next().ok_or_else(|| anyhow!("transcript has no last line"))?;
        self.nvim.call("nvim_win_set_cursor", vec![win.clone(), array([Value::from(count), Value::from(last.len())])]).await?;
        Ok(())
    }
    pub async fn append(&mut self, lines: Vec<Line>) -> Result<()> {
        self.flush_stream().await?;
        let Some(buf) = self.transcript.clone() else { return Ok(()) };
        let mut normalized = Vec::new();
        for line in lines {
            if line.text.contains('\n') {
                for part in line.text.split('\n') {
                    normalized.push(Line { text: part.to_owned(), hl: line.hl });
                }
            } else {
                normalized.push(line);
            }
        }
        if normalized.is_empty() { return Ok(()) }
        let old_count = self.line_count().await?;
        let follow = self.should_follow().await?;
        self.set_text(&buf, -1, -1, normalized.iter().map(|line| line.text.as_str())).await?;
        for (index, line) in normalized.iter().enumerate() {
            if let Some(group) = line.hl.filter(|_| !line.text.is_empty()) {
                self.nvim.call("nvim_buf_set_extmark", vec![buf.clone(), Value::from(self.highlight_ns),
                    Value::from(old_count + index), Value::from(0), map(vec![("end_col", Value::from(line.text.len())),
                        ("hl_group", Value::from(group)), ("priority", Value::from(150))])]).await?;
            }
        }
        if follow { self.scroll_to_end().await? }
        Ok(())
    }
    pub async fn append_text(&mut self, text: &str) -> Result<()> {
        self.append(vec![Line { text: text.to_owned(), hl: None }]).await
    }
    pub async fn replace(&mut self, lines: Vec<Line>, sections: &[(usize, usize)]) -> Result<()> {
        self.flush_stream().await?;
        let buf = self.transcript.as_ref().ok_or_else(|| anyhow!("transcript buffer missing"))?.clone();
        self.set_text(&buf, 0, -1, lines.iter().map(|line| line.text.as_str())).await?;
        for ns in [self.highlight_ns, self.reason_ns, self.table_ns] {
            self.nvim.call("nvim_buf_clear_namespace", vec![buf.clone(), Value::from(ns), Value::from(0), Value::from(-1)]).await?;
        }
        self.reason_mark_end = None;
        self.tables.clear();
        for (index, line) in lines.iter().enumerate() {
            if let Some(group) = line.hl.filter(|_| !line.text.is_empty()) {
                self.nvim.call("nvim_buf_set_extmark", vec![buf.clone(), Value::from(self.highlight_ns), Value::from(index), Value::from(0),
                    map(vec![("end_col", Value::from(line.text.len())), ("hl_group", Value::from(group)), ("priority", Value::from(150))])]).await?;
            }
        }
        for &(first, last) in sections.iter().rev() { self.render_tables(first, last).await?; }
        Ok(())
    }
    pub async fn prompt_text(&self) -> Result<String> {
        let buf = self.prompt.as_ref().ok_or_else(|| anyhow!("prompt buffer missing"))?;
        Ok(self.lines(buf, 0, -1).await?.join("\n"))
    }
    pub async fn set_prompt(&self, text: &str) -> Result<()> {
        let buf = self.prompt.as_ref().ok_or_else(|| anyhow!("prompt buffer missing"))?;
        self.set_text(buf, 0, -1, text.split('\n')).await
    }
    pub async fn prompt_cursor(&self) -> Result<(usize, usize)> {
        let cursor = self.nvim.call("nvim_win_get_cursor", vec![self.prompt_win.as_ref().ok_or_else(|| anyhow!("prompt window missing"))?.clone()]).await?;
        let Value::Array(pos) = cursor else { return Err(anyhow!("invalid prompt cursor")) };
        let row = number(pos.first().ok_or_else(|| anyhow!("missing cursor row"))?)?;
        let col = number(pos.get(1).ok_or_else(|| anyhow!("missing cursor column"))?)?;
        Ok((row, col))
    }
    pub async fn set_prompt_cursor(&self, row: usize, col: usize) -> Result<()> {
        self.nvim.call("nvim_win_set_cursor", vec![self.prompt_win.as_ref().ok_or_else(|| anyhow!("prompt window missing"))?.clone(),
            array([Value::from(row), Value::from(col)])]).await?;
        Ok(())
    }
    pub async fn queue_delta(&mut self, reason: bool, delta: &str) -> Result<()> {
        let row = (if reason { self.reason_row } else { self.answer_row })
            .ok_or_else(|| anyhow!("stream row not initialized"))?;
        if self.pending.as_ref().is_some_and(|stream| stream.row != row || stream.reason != reason) {
            self.flush_stream().await?;
        }
        let row = (if reason { self.reason_row } else { self.answer_row })
            .ok_or_else(|| anyhow!("stream row lost"))?;
        match &mut self.pending {
            Some(stream) => stream.text.push_str(delta),
            None => self.pending = Some(Stream { row, reason, text: delta.to_owned() }),
        }
        Ok(())
    }
    pub async fn flush_stream(&mut self) -> Result<()> {
        let Some(stream) = self.pending.take() else { return Ok(()) };
        let Some(buf) = self.transcript.as_ref() else { return Ok(()) };
        let row = stream.row;
        let old = self.lines(buf, row as i64, row as i64 + 1).await?.into_iter().next().ok_or_else(|| anyhow!("stream row missing"))?;
        let follow = self.should_follow().await?;
        if stream.reason && self.reason_mark_end != Some(row) {
            self.nvim.call("nvim_buf_set_extmark", vec![buf.clone(), Value::from(self.reason_ns), Value::from(row), Value::from(0),
                map(vec![("end_col", Value::from(old.len())), ("hl_group", Value::from("Comment")),
                    ("priority", Value::from(150)), ("right_gravity", Value::from(false)),
                    ("end_right_gravity", Value::from(true))])]).await?;
        }
        self.insert_text(buf, row, old.len(), &stream.text).await?;
        let end = row + stream.text.bytes().filter(|&byte| byte == b'\n').count();
        if stream.reason {
            self.reason_mark_end = Some(end);
            self.reason_row = Some(end);
        } else { self.answer_row = Some(end) }
        if follow { self.scroll_to_end().await? }
        Ok(())
    }
    async fn table_width(&self) -> Result<usize> {
        let win = self.transcript_win.as_ref().ok_or_else(|| anyhow!("transcript window missing"))?;
        let width = self.transcript_width().await?;
        let number = self.nvim.call("nvim_win_get_number", vec![win.clone()]).await?;
        let tab = self.nvim.call("nvim_win_get_tabpage", vec![win.clone()]).await?;
        let tab_number = self.nvim.call("nvim_tabpage_get_number", vec![tab]).await?;
        let id = self.nvim.function("win_getid", vec![number, tab_number]).await?;
        let info = self.nvim.function("getwininfo", vec![id]).await?;
        let textoff = match info {
            Value::Array(items) => items.first().and_then(|entry| match entry {
                Value::Map(fields) => fields.iter().find(|(key, _)| key.as_str() == Some("textoff")).and_then(|(_, value)| value.as_u64()),
                _ => None,
            }).unwrap_or(0) as usize,
            _ => 0,
        };
        Ok(width.saturating_sub(textoff))
    }
    async fn table_display(&self, buf: &Value) -> Result<tables::Display> {
        let tabstop = number(&self.nvim.call("nvim_get_option_value", vec![Value::from("tabstop"),
            map(vec![("buf", buf.clone())])]).await?)?;
        if tabstop == 0 { return Err(anyhow!("Neovim tabstop must be positive")) }
        let ambiwidth = self.nvim.call("nvim_get_option_value", vec![Value::from("ambiwidth"), map(vec![])]).await?;
        let wide = ambiwidth.as_str().ok_or_else(|| anyhow!("invalid Neovim ambiwidth: {ambiwidth:?}"))? == "double";
        Ok(tables::Display { tabstop, wide })
    }

    pub async fn render_tables(&mut self, first: usize, last: usize) -> Result<()> {
        if first > last { return Ok(()) }
        let buf = self.transcript.as_ref().ok_or_else(|| anyhow!("transcript buffer missing"))?.clone();
        let raw = self.lines(&buf, first as i64, (last + 1) as i64).await?;
        let ranges = tables::ranges(&raw);
        if ranges.is_empty() { return Ok(()) }
        let width = self.table_width().await?;
        let display = self.table_display(&buf).await?;
        let follow = self.should_follow().await?;
        for (start, end) in ranges.into_iter().rev() {
            let original = raw.get(start..=end).ok_or_else(|| anyhow!("invalid table range"))?.to_vec();
            let (formatted, _) = tables::render(&original, width, display);
            let position = first + start;
            let mark = number(&self.nvim.call("nvim_buf_set_extmark", vec![buf.clone(), Value::from(self.table_ns),
                Value::from(position), Value::from(0), map(vec![("right_gravity", Value::from(false))])]).await?)?;
            if formatted != original {
                self.set_lines(&buf, position as i64, (first + end + 1) as i64, &formatted).await?;
            }
            self.tables.push(TableBlock { mark, raw: original, count: formatted.len() });
        }
        if follow { self.scroll_to_end().await? }
        Ok(())
    }
    pub async fn resize_tables(&mut self) -> Result<()> {
        if self.tables.is_empty() || self.transcript.is_none() { return Ok(()) }
        let width = self.table_width().await?;
        let buf = self.transcript.as_ref().ok_or_else(|| anyhow!("transcript buffer missing"))?.clone();
        let display = self.table_display(&buf).await?;
        let follow = self.should_follow().await?;
        for index in (0..self.tables.len()).rev() {
            let block = self.tables.get(index).ok_or_else(|| anyhow!("missing table block"))?;
            let mark = self.nvim.call("nvim_buf_get_extmark_by_id", vec![buf.clone(), Value::from(self.table_ns),
                Value::from(block.mark), map(vec![])]).await?;
            let Value::Array(pos) = mark else { continue };
            let Some(start) = pos.first().and_then(Value::as_u64).map(|row| row as i64) else { continue };
            let (formatted, _) = tables::render(&block.raw, width, display);
            self.set_lines(&buf, start, start + block.count as i64, &formatted).await?;
            if let Some(block) = self.tables.get_mut(index) { block.count = formatted.len(); }
        }
        if follow { self.scroll_to_end().await? }
        Ok(())
    }
}
