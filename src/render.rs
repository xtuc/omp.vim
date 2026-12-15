use serde_json::Value;
use similar::{ChangeTag, TextDiff};
use std::borrow::Cow;
use std::fmt::Write as FmtWrite;
use std::io::Write;
use std::path::Path;
use std::process::Command;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub text: String,
    pub hl: Option<&'static str>,
}

fn line(text: impl Into<String>, hl: Option<&'static str>) -> Line {
    Line { text: text.into(), hl }
}

fn append_split(output: &mut Vec<Line>, text: &str, hl: Option<&'static str>) {
    output.extend(text.split('\n').map(|part| line(part, hl)));
}

fn append_owned(output: &mut Vec<Line>, text: String, hl: Option<&'static str>) {
    if text.contains('\n') {
        append_split(output, &text, hl);
    } else {
        output.push(line(text, hl));
    }
}

fn render_block<'a>(title: &str, body: impl IntoIterator<Item = &'a str>, highlight: &'static str, diff: bool) -> Vec<Line> {
    let mut output = vec![line("", None), line(format!("── {title} ──"), Some(highlight))];
    for text in body {
        let hl = if diff { Some(diff_highlight(text)) } else { (highlight == "Comment").then_some("Comment") };
        append_split(&mut output, text, hl);
    }
    output
}

/// The Markdown remains raw: the view records/reflows its table spans after append
/// (and again on resize). `width` is retained for the caller's formatting contract.
pub fn markdown(text: &str, title: &str, highlight: &'static str, _width: usize) -> Vec<Line> {
    let mut output = vec![line("", None), line(title, Some(highlight))];
    append_split(&mut output, text, None);
    output
}

fn diff_highlight(text: &str) -> &'static str {
    if text.starts_with('+') && !text.starts_with("+++") {
        "DiffAdd"
    } else if text.starts_with('-') && !text.starts_with("---") {
        "DiffDelete"
    } else if text.starts_with("@@") {
        "DiffChange"
    } else {
        "Comment"
    }
}

pub fn block(title: &str, body: &[String], highlight: &'static str, diff: bool) -> Vec<Line> {
    render_block(title, body.iter().map(String::as_str), highlight, diff)
}

pub fn reasoning(text: &str) -> Vec<Line> {
    let mut output = vec![line("", None)];
    append_split(&mut output, text, Some("Comment"));
    output
}

pub fn todos(phases: &Value) -> Vec<Line> {
    let mut output = vec![line("", None), line("Todo", Some("Title"))];
    for phase in phases.as_array().into_iter().flatten() {
        let Some(name) = phase.get("name").and_then(Value::as_str) else { continue };
        output.push(line(name, Some("Identifier")));
        for task in phase.get("tasks").and_then(Value::as_array).into_iter().flatten() {
            let Some(content) = task.get("content").and_then(Value::as_str) else { continue };
            let (symbol, hl) = match task.get("status").and_then(Value::as_str) {
                Some("in_progress") => ("●", "Statement"),
                Some("completed") => ("✓", "String"),
                Some("blocked") => ("!", "DiagnosticWarn"),
                Some("abandoned") => ("×", "Comment"),
                _ => ("○", "Comment"),
            };
            let mut text = format!("  {symbol} {content}");
            if let Some(blocker) = task.get("blocker").and_then(Value::as_str) {
                text.push_str(" — ");
                text.push_str(blocker);
            }
            append_owned(&mut output, text, Some(hl));
        }
    }
    output
}

pub fn compaction(title: &str, details: &Value, highlight: &'static str, note: Option<&str>) -> Vec<Line> {
    let mut output = vec![line("", None), line(format!("── {title} ──"), Some(highlight))];
    let body_hl = (highlight == "Comment").then_some("Comment");
    if let Some(before) = details.get("tokensBefore").and_then(Value::as_number) {
        let mut tokens = format!("Tokens before: {before}");
        if let Some(after) = details.get("tokensAfter").and_then(Value::as_number) {
            write!(tokens, ", after: {after}").expect("formatting into a String cannot fail");
        }
        output.push(line(tokens, body_hl));
    }
    for key in ["shortSummary", "warning"] {
        if let Some(text) = details.get(key).and_then(Value::as_str).filter(|text| !text.is_empty()) {
            append_split(&mut output, text, body_hl);
        }
    }
    if let Some(note) = note.filter(|note| !note.is_empty()) {
        append_split(&mut output, note, body_hl);
    }
    output
}

pub fn call(tool: &str, args: &Value, intent: Option<&str>) -> Vec<Line> {
    if tool == "bash" {
        if let Some(command) = args.get("command").and_then(Value::as_str).filter(|command| !command.is_empty()) {
            return render_block("Command", command.split('\n'), "Comment", false);
        }
    } else if tool == "read" {
        if let Some(path) = args.get("path").and_then(Value::as_str) {
            return vec![line(format!("- read: {path}"), Some("Comment"))];
        }
    } else if tool == "grep" {
        if let Some(pattern) = args.get("pattern").and_then(Value::as_str) {
            let mut text = String::from("- grep: ");
            if pattern.contains('\n') { text.push_str(&pattern.replace('\n', "\\n")); }
            else { text.push_str(pattern); }
            if let Some(path) = args.get("path").and_then(Value::as_str) {
                text.push_str("  ");
                text.push_str(path);
            }
            return vec![line(text, Some("Comment"))];
        }
    }
    let summary = match intent {
        Some(intent) => Cow::Borrowed(intent),
        None if tool == "todo" => Cow::Borrowed(""),
        None if args.is_null() => Cow::Borrowed("{}"),
        None => Cow::Owned(args.to_string()),
    };
    let mut text = String::with_capacity(tool.len() + summary.len() + 4);
    text.push_str("- ");
    text.push_str(tool);
    if !summary.is_empty() {
        text.push_str(": ");
        text.push_str(&summary);
    }
    vec![line(text, Some("Comment"))]
}

fn empty_bash_seconds(result: &Value) -> Option<&str> {
    let content = result.get("content")?.as_array()?;
    let [only] = content.as_slice() else { return None };
    if only.get("type").and_then(Value::as_str) != Some("text") { return None }
    let text = only.get("text")?.as_str()?;
    let after_prefix = text.strip_prefix("(no output)\n\nWall time: ")?;
    let seconds = after_prefix.strip_suffix('\n').unwrap_or(after_prefix).strip_suffix(" seconds")?;
    let (whole, fraction) = seconds.split_once('.')?;
    if !whole.is_empty() && whole.bytes().all(|byte| byte.is_ascii_digit())
        && fraction.len() == 2 && fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        Some(seconds)
    } else {
        None
    }
}

fn content_lines(result: &Value) -> Vec<&str> {
    let mut lines = Vec::new();
    for content in result.get("content").and_then(Value::as_array).into_iter().flatten() {
        if content.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(text) = content.get("text").and_then(Value::as_str) {
                lines.extend(text.split('\n'));
            }
        }
    }
    lines
}

fn hunk_start(header: &str, side: char) -> Option<(usize, usize)> {
    let field = header.split_whitespace().find(|field| field.starts_with(side))?;
    let location = field.strip_prefix(side)?;
    let (first, count) = match location.split_once(',') {
        Some((first, count)) => (first.parse::<usize>().ok()?, count.parse::<usize>().ok()?),
        None => (location.parse::<usize>().ok()?, 1),
    };
    Some((if count == 0 { first } else { first.checked_sub(1)? }, count))
}

// A tool may supply snapshots of only a portion of a file. Check the actual
// unified hunks against them before substituting an inline difft preview: a
// missing/out-of-range hunk must retain the authoritative unified diff.
fn snapshots_cover_diff(diff: &str, old: &str, new: &str) -> bool {
    let old_lines: Vec<_> = old.split_terminator('\n').collect();
    let new_lines: Vec<_> = new.split_terminator('\n').collect();
    let mut active = false;
    let mut found = false;
    let mut old_pos = 0usize;
    let mut new_pos = 0usize;
    let mut old_end = 0usize;
    let mut new_end = 0usize;
    for text in diff.lines() {
        if text.starts_with("@@ ") {
            if active && (old_pos != old_end || new_pos != new_end) {
                return false;
            }
            let Some((old_first, old_count)) = hunk_start(text, '-') else { return false };
            let Some((new_first, new_count)) = hunk_start(text, '+') else { return false };
            let (Some(last_old), Some(last_new)) = (old_first.checked_add(old_count), new_first.checked_add(new_count)) else { return false };
            if last_old > old_lines.len() || last_new > new_lines.len() {
                return false;
            }
            old_pos = old_first;
            new_pos = new_first;
            old_end = last_old;
            new_end = last_new;
            active = true;
            found = true;
            continue;
        }
        if !active || text.starts_with("\\ No newline at end of file") {
            continue;
        }
        let (Some(marker), Some(content)) = (text.chars().next(), text.get(1..)) else { return false };
        match marker {
            ' ' => {
                if old_lines.get(old_pos) != Some(&content) || new_lines.get(new_pos) != Some(&content) { return false }
                old_pos += 1;
                new_pos += 1;
            }
            '-' => {
                if old_lines.get(old_pos) != Some(&content) { return false }
                old_pos += 1;
            }
            '+' => {
                if new_lines.get(new_pos) != Some(&content) { return false }
                new_pos += 1;
            }
            _ if old_pos == old_end && new_pos == new_end => active = false,
            _ => return false,
        }
        if old_pos > old_end || new_pos > new_end {
            return false;
        }
    }
    found && old_pos == old_end && new_pos == new_end
}

fn display_number(text: &str, new: bool) -> Option<usize> {
    let text = if new {
        let skipped = text.len() - text.trim_start_matches(char::is_whitespace).len();
        if skipped == 0 { return None }
        text.get(skipped..)?
    } else {
        text
    };
    let end = text.bytes().take_while(u8::is_ascii_digit).count();
    let (digits, remainder) = (text.get(..end)?, text.get(end..)?);
    if digits.is_empty() || !remainder.chars().next().is_some_and(char::is_whitespace) { return None }
    digits.parse().ok()
}

fn difft_preview(file: &Value, width: usize) -> Option<Vec<Line>> {
    let diff = file.get("diff")?.as_str()?;
    let old = file.get("oldText")?.as_str()?;
    let new = file.get("newText")?.as_str()?;
    if !snapshots_cover_diff(diff, old, new) {
        return None;
    }
    let suffix = file.get("path").and_then(Value::as_str)
        .and_then(|path| Path::new(path).extension()?.to_str())
        .map(|ext| format!(".{ext}")).unwrap_or_else(String::new);
    let mut old_file = tempfile::Builder::new().suffix(suffix.as_str()).tempfile().ok()?;
    let mut new_file = tempfile::Builder::new().suffix(suffix.as_str()).tempfile().ok()?;
    old_file.write_all(old.as_bytes()).ok()?;
    new_file.write_all(new.as_bytes()).ok()?;
    old_file.flush().ok()?;
    new_file.flush().ok()?;
    let output = Command::new("difft")
        .args(["--color=never", "--display=inline", &format!("--width={}", width.max(1))])
        .arg(old_file.path()).arg(new_file.path()).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let (_, body) = text.split_once('\n')?;
    let body = body.trim_end_matches('\n');
    if body.is_empty() {
        return None;
    }
    let differences = TextDiff::from_lines(old, new);
    let mut old_changed = std::collections::HashSet::new();
    let mut new_changed = std::collections::HashSet::new();
    for change in differences.iter_all_changes() {
        match change.tag() {
            ChangeTag::Delete => { if let Some(index) = change.old_index() { old_changed.insert(index + 1); } }
            ChangeTag::Insert => { if let Some(index) = change.new_index() { new_changed.insert(index + 1); } }
            ChangeTag::Equal => {},
        }
    }
    Some(body.split('\n').map(|text| {
        let hl = if display_number(text, false).is_some_and(|number| old_changed.contains(&number)) {
            Some("DiffDelete")
        } else {
            display_number(text, true).is_some_and(|number| new_changed.contains(&number)).then_some("DiffAdd")
        };
        line(text, hl)
    }).collect())
}

fn append_diff(output: &mut Vec<Line>, file: &Value, tool: &str, source: Option<&str>, width: usize) {
    let Some(diff) = file.get("diff").and_then(Value::as_str).filter(|diff| !diff.is_empty()) else { return };
    let label = file.get("path").and_then(Value::as_str).unwrap_or(tool);
    let title = match source { Some(source) => format!("Diff: {source} · {label}"), None => format!("Diff: {label}") };
    if let Some(preview) = difft_preview(file, width) {
        output.push(line("", None));
        output.push(line(format!("── {title} ──"), Some("Identifier")));
        output.extend(preview);
    } else {
        output.extend(render_block(&title, diff.split('\n'), "Identifier", true));
    }
}

pub fn result(result: &Value, tool: &str, is_error: bool, source: Option<&str>, width: usize) -> Vec<Line> {
    if !result.is_object() && !result.is_array() {
        return Vec::new();
    }
    let mut output = Vec::new();
    let errored = is_error || result.get("isError").and_then(Value::as_bool) == Some(true);
    let empty_seconds = if tool == "bash" && !errored { empty_bash_seconds(result) } else { None };
    if let Some(seconds) = empty_seconds {
        output.push(line(format!("- bash wall time: {seconds} seconds"), Some("Comment")));
    }
    let hidden = empty_seconds.is_some() || (!errored && matches!(tool, "read" | "grep" | "edit" | "eval"));
    if !hidden {
        let lines = content_lines(result);
        if lines.iter().any(|line| line.chars().any(|character| !character.is_whitespace())) {
            let mut hl = if matches!(tool, "eval" | "bash" | "glob" | "write" | "wait" | "task" | "grep") { "Comment" } else { "String" };
            if errored && (matches!(tool, "glob" | "write" | "wait") || hl == "String") {
                hl = "DiagnosticError";
            }
            let title = match source { Some(source) => format!("Output: {source} · {tool}"), None => format!("Output: {tool}") };
            output.extend(render_block(&title, lines, hl, false));
        }
    }
    let Some(details) = result.get("details").filter(|value| value.is_object() || value.is_array()) else { return output };
    if let Some(files) = details.get("perFileResults").and_then(Value::as_array).filter(|files| !files.is_empty()) {
        for file in files {
            append_diff(&mut output, file, tool, source, width);
        }
    } else {
        append_diff(&mut output, details, tool, source, width);
    }
    output
}

fn content_text(content: Option<&Value>) -> String {
    let Some(content) = content else { return String::new() };
    if let Some(text) = content.as_str() {
        return text.to_owned();
    }
    let mut output = String::new();
    let mut seen = false;
    for block in content.as_array().into_iter().flatten() {
        if block.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                if seen { output.push('\n'); }
                seen = true;
                output.push_str(text);
            }
        }
    }
    output
}

/// Replays messages in their original order, preserving user prompt history.
/// Markdown tables stay raw; returned sections keep each message's fences isolated.
pub fn history(messages: &[Value], session_name: &str, width: usize) -> (Vec<Line>, Vec<String>, Vec<(usize, usize)>) {
    let mut output = vec![line(format!("Agent session: {session_name}"), None)];
    let mut prompts = Vec::new();
    let mut sections = Vec::new();
    for message in messages {
        let start = output.len();
        match message.get("role").and_then(Value::as_str) {
            Some("user") => {
                let text = content_text(message.get("content"));
                if !text.is_empty() {
                    output.extend(markdown(&text, "You", "Question", width));
                    prompts.push(text);
                }
            }
            Some("assistant") => {
                for block in message.get("content").and_then(Value::as_array).into_iter().flatten() {
                    let start = output.len();
                    match block.get("type").and_then(Value::as_str) {
                        Some("thinking") => {
                            if let Some(text) = block.get("thinking").and_then(Value::as_str).filter(|text| !text.trim().is_empty()) {
                                output.extend(reasoning(text));
                            }
                        }
                        Some("text") => {
                            if let Some(text) = block.get("text").and_then(Value::as_str).filter(|text| !text.is_empty()) {
                                output.extend(markdown(text, "Agent", "Title", width));
                            }
                        }
                        Some("toolCall") => {
                            if let Some(name) = block.get("name").and_then(Value::as_str) {
                                output.extend(call(name, block.get("arguments").unwrap_or(&Value::Null), block.get("intent").and_then(Value::as_str)));
                            }
                        }
                        _ => {}
                    }
                    if output.len() > start { sections.push((start, output.len() - 1)); }
                }
                continue;
            }
            Some("compactionSummary") => {
                let title = message.get("method").and_then(Value::as_str).map(|method| format!("Compaction ({method})")).unwrap_or_else(|| "Compaction".to_owned());
                output.extend(compaction(&title, message, "Identifier", None));
            }
            Some("toolResult") => {
                let tool = message.get("toolName").and_then(Value::as_str).unwrap_or("");
                if tool == "todo"
                    && let Some(phases) = message.get("details").and_then(|details| details.get("phases")).filter(|phases| phases.is_array()) {
                    output.extend(todos(phases));
                    if output.len() > start { sections.push((start, output.len() - 1)); }
                    continue;
                }
                output.extend(result(message, tool, false, None, width));
            }
            _ => {}
        }
        if output.len() > start { sections.push((start, output.len() - 1)); }
    }
    (output, prompts, sections)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn history_preserves_prompts_and_output_sequence_without_reformatting_markdown() {
        let messages = [
            json!({"role":"user", "content":"| A | B |\n| --- | --- |\n| x | y |"}),
            json!({"role":"assistant", "content":[{"type":"thinking", "thinking":"working"}, {"type":"text", "text":"| A | B |\n| --- | --- |\n| x | y |"}]}),
            json!({"role":"toolResult", "toolName":"todo", "details":{"phases":[{"name":"Implement", "tasks":[{"content":"Layout", "status":"completed"}]}]}}),
        ];
        let (lines, prompts, _) = history(&messages, "layout", 20);
        assert_eq!(prompts, vec!["| A | B |\n| --- | --- |\n| x | y |".to_owned()]);
        assert_eq!(lines.first().map(|line| line.text.as_str()), Some("Agent session: layout"));
        assert!(lines.iter().any(|line| line.text == "| x | y |"));
        assert!(lines.iter().any(|line| line.text == "  ✓ Layout" && line.hl == Some("String")));
    }

    #[test]
    fn restored_tables_survive_unclosed_fences_in_earlier_messages() {
        let table = "| A | B |\n| --- | --- |\n| x | y |";
        let messages = [
            json!({"role":"user", "content":"```md\nnever closed"}),
            json!({"role":"assistant", "content":[{"type":"text", "text":table}]}),
            json!({"role":"assistant", "content":[{"type":"text", "text":"```md\nstill open"}, {"type":"text", "text":table}]}),
        ];
        let (lines, _, sections) = history(&messages, "fences", 40);
        let lines: Vec<_> = lines.into_iter().map(|line| line.text).collect();
        let table_spans: Vec<_> = sections.iter().map(|&(first, last)| {
            let section = lines.get(first..=last).expect("rendered section exists");
            crate::tables::ranges(section)
        }).collect();
        assert_eq!(table_spans, vec![vec![], vec![(2, 4)], vec![], vec![(2, 4)]]);
    }

    #[test]
    fn hidden_success_outputs_still_show_diffs_and_errors() {
        let response = json!({"content":[{"type":"text", "text":"edited"}], "details":{"perFileResults":[{"path":"file.txt", "diff":"--- a/file\n+++ b/file\n@@ -1 +1 @@\n-before\n+after"}]}});
        let success = result(&response, "edit", false, None, 80);
        assert!(success.iter().any(|line| line.text.contains("Diff: file.txt")));
        assert!(!success.iter().any(|line| line.text == "edited"));
        assert!(success.iter().any(|line| line.text == "+after" && line.hl == Some("DiffAdd")));
        let failure = result(&response, "edit", true, None, 80);
        assert!(failure.iter().any(|line| line.text == "edited"));
        assert!(failure.iter().any(|line| line.hl == Some("DiagnosticError")));
    }

    #[test]
    fn partial_snapshots_do_not_replace_authoritative_diff() {
        let diff = "--- a/example.txt\n+++ b/example.txt\n@@ -50 +50 @@\n-before\n+after";
        assert!(!snapshots_cover_diff(diff, "before\n", "after\n"));
        let full_diff = "--- a/file\n+++ b/file\n@@ -1,2 +1,2 @@\n same\n-before\n+after";
        assert!(snapshots_cover_diff(full_diff, "same\nbefore\n", "same\nafter\n"));
        let missing_later_hunk = "--- a/file\n+++ b/file\n@@ -1 +1 @@\n-before\n+after\n@@ -50 +50 @@\n-later\n+newer";
        assert!(!snapshots_cover_diff(missing_later_hunk, "before\n", "after\n"));
        let file = json!({"path":"example.txt", "diff":diff, "oldText":"before\n", "newText":"after\n"});
        let lines = result(&json!({"details":{"perFileResults":[file]}}), "edit", false, None, 80);
        assert!(lines.iter().any(|line| line.text == "@@ -50 +50 @@" && line.hl == Some("DiffChange")));
    }

    #[test]
    fn empty_bash_output_and_compaction_preserve_status_without_noise() {
        let bash = json!({"content":[{"type":"text", "text":"(no output)\n\nWall time: 0.32 seconds\n"}]});
        assert_eq!(result(&bash, "bash", false, None, 80), vec![line("- bash wall time: 0.32 seconds", Some("Comment"))]);
        let details = json!({"tokensBefore": 5000, "tokensAfter": 2800, "shortSummary": "Important context", "warning": "Truncated"});
        let summary = compaction("Compaction (automatic)", &details, "Identifier", Some("Retained"));
        assert!(summary.iter().any(|line| line.text == "Tokens before: 5000, after: 2800"));
        assert!(summary.iter().any(|line| line.text == "Truncated"));
        assert_eq!(summary.last().map(|line| line.text.as_str()), Some("Retained"));
    }

    #[test]
    fn history_joins_empty_content_blocks_without_erasing_separators() {
        let messages = [json!({"role":"user", "content":[{"type":"text", "text":""}, {"type":"text", "text":"second"}]})];
        let (lines, prompts, _) = history(&messages, "s", 40);
        assert_eq!(prompts, vec!["\nsecond".to_owned()]);
        assert!(lines.windows(2).any(|pair| pair.first().is_some_and(|line| line.text.is_empty())
            && pair.get(1).is_some_and(|line| line.text == "second")));
    }

}
