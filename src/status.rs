use std::collections::HashMap;
use std::fmt::Write as _;

use serde_json::Value;
use unicode_width::UnicodeWidthStr;

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub struct Task {
    pub index: usize,
    pub label: String,
    pub named: bool,
}

pub struct Status {
    pub session: Value,
    pub stats: Value,
    pub activity: Option<String>,
    pub has_pending_async: bool,
    pub running_tasks: HashMap<String, Task>,
    pub running_jobs: HashMap<String, String>,
    pub running_commands: HashMap<String, String>,
    pub live_cost: Option<f64>,
    pub task_costs: HashMap<String, (f64, Option<String>)>,
    pub pending_task_cost: f64,
    pub branch: Option<String>,
    pub spin: usize,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            session: Value::Null,
            stats: Value::Null,
            activity: None,
            has_pending_async: false,
            running_tasks: HashMap::new(),
            running_jobs: HashMap::new(),
            running_commands: HashMap::new(),
            live_cost: None,
            task_costs: HashMap::new(),
            pending_task_cost: 0.0,
            branch: None,
            spin: 1,
        }
    }
}

impl Status {
    /// Render the ready-state statusline for a window of `width` display cells.
    /// As in the Vimscript statusline, the two outer padding cells are reserved.
    pub fn statusline(&self, width: usize) -> String {
        let width = width.saturating_sub(2);
        let activity = if let Some(label) = &self.activity {
            let mut text = String::with_capacity(label.len() + 6);
            let index = self.spin.saturating_sub(1) % SPINNER.len();
            if let Some(glyph) = SPINNER.get(index) {
                text.push_str(glyph);
            }
            text.push(' ');
            text.push_str(label);
            text.push('…');
            std::borrow::Cow::Owned(text)
        } else {
            std::borrow::Cow::Borrowed("Ready")
        };
        let activity_width = display_width(&activity);
        if width < activity_width + 2 {
            let mut fitted = String::new();
            push_fit(&mut fitted, &activity, width);
            let mut output = String::from("%#Comment# ");
            append_escaped(&mut output, &fitted);
            output.push(' ');
            return output;
        }

        let model = self.session.get("model").filter(|value| value.is_object());
        let usage = self
            .session
            .get("contextUsage")
            .filter(|value| value.is_object());
        let window = usage
            .and_then(|value| value.get("contextWindow"))
            .and_then(Value::as_f64)
            .or_else(|| {
                model
                    .and_then(|value| value.get("contextWindow"))
                    .and_then(Value::as_f64)
            })
            .filter(|window| *window > 0.0);

        let mut context = String::with_capacity(24);
        if let (Some(usage), Some(_)) = (usage, window) {
            if let Some(percent) = usage.get("percent").and_then(Value::as_f64) {
                let _ = write!(context, "{percent:.1}%");
            } else {
                context.push('?');
            }
        } else {
            context.push('?');
        }
        context.push('/');
        if window.is_some() {
            let window_value = usage
                .and_then(|value| value.get("contextWindow"))
                .filter(|value| value.as_f64().is_some())
                .or_else(|| model.and_then(|value| value.get("contextWindow")));
            if let Some(value) = window_value {
                append_short_number(&mut context, value);
            } else {
                context.push('?');
            }
        } else {
            context.push('?');
        }

        let mut essential = context.clone();
        let cost = self
            .stats
            .get("cost")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .max(self.live_cost.unwrap_or(0.0))
            + self.pending_task_cost;
        let _ = write!(essential, " ${cost:.3}");

        let mut left = String::with_capacity(essential.len() + 6);
        left.push_str("Agent ");
        left.push_str(&essential);
        if display_width(&left) + activity_width + 2 > width {
            left.clear();
            left.push_str(&essential);
        }
        if display_width(&left) + activity_width + 2 > width {
            left.clear();
            push_fit(&mut left, &context, width.saturating_sub(activity_width + 2));
        }

        let model_label = model
            .and_then(|value| value.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("no-model");
        let effort = if model
            .and_then(|value| value.get("thinking"))
            .is_some_and(|value| !value.is_null() && value.as_bool() != Some(false))
        {
            self.session.get("thinkingLevel").and_then(Value::as_str)
        } else {
            None
        };
        let mut right = String::with_capacity(model_label.len() + effort.map_or(0, |text| text.len() + 5) + activity.len() + 2);
        right.push_str(model_label);
        if let Some(text) = effort {
            right.push_str(" • ");
            right.push_str(text);
        }
        let model_budget = width.saturating_sub(display_width(&left) + activity_width + 4);
        if display_width(&right) > model_budget {
            right.clear();
            if let Some(text) = effort.filter(|text| display_width(text) <= model_budget) {
                right.push_str(text);
            } else if display_width(model_label) <= model_budget {
                right.push_str(model_label);
            }
        }
        if !right.is_empty() {
            right.push_str("  ");
        }
        right.push_str(&activity);

        let mut token_text = String::new();
        if let Some(tokens) = self.stats.get("tokens") {
            for (label, key) in [("↑", "input"), ("↓", "output"), ("R", "cacheRead"), ("W", "cacheWrite")] {
                if let Some(value) = tokens.get(key).filter(|value| value.as_f64().is_some_and(|n| n > 0.0)) {
                    if !token_text.is_empty() {
                        token_text.push(' ');
                    }
                    token_text.push_str(label);
                    append_short_number(&mut token_text, value);
                }
            }
        }
        if !token_text.is_empty() && display_width(&token_text) + 1 + display_width(&left) + 2 + display_width(&right) <= width {
            token_text.push(' ');
            token_text.push_str(&left);
            left = token_text;
        }

        if let Some(branch) = &self.branch {
            let branch_width = display_width(branch) + 2;
            if branch_width + 2 + display_width(&left) + 2 + display_width(&right) <= width {
                let mut prefixed = String::with_capacity(branch.len() + left.len() + 4);
                prefixed.push('(');
                prefixed.push_str(branch);
                prefixed.push_str(")  ");
                prefixed.push_str(&left);
                left = prefixed;
            }
        }

        let gap = width.saturating_sub(display_width(&left) + display_width(&right)).max(2);
        let mut output = String::with_capacity(left.len() + right.len() + gap + 16);
        output.push_str("%#Comment# ");
        append_escaped(&mut output, &left);
        output.extend(std::iter::repeat_n(' ', gap));
        append_escaped(&mut output, &right);
        output.push(' ');
        output
    }

    /// Render the transcript divider at its full window width.
    pub fn divider(&self, width: usize) -> String {
        if (self.running_tasks.is_empty()
            && self.running_jobs.is_empty()
            && self.running_commands.is_empty()
            && !self.has_pending_async)
            || width < 3
        {
            return separator(width);
        }

        let mut summary = String::new();
        if !self.running_tasks.is_empty() {
            summary.push_str("Tasks: ");
            let mut tasks: Vec<_> = self.running_tasks.iter().collect();
            tasks.sort_unstable_by(|(id_a, a), (id_b, b)| a.index.cmp(&b.index).then_with(|| id_a.cmp(id_b)));
            for (index, (_, task)) in tasks.iter().enumerate() {
                if index != 0 {
                    summary.push_str(", ");
                }
                summary.push_str(&task.label);
            }
        }
        if !self.running_jobs.is_empty() {
            if !summary.is_empty() {
                summary.push_str(" · ");
            }
            summary.push_str("Jobs: ");
            let mut jobs: Vec<_> = self.running_jobs.iter().collect();
            jobs.sort_unstable_by(|(id_a, _), (id_b, _)| id_a.cmp(id_b));
            for (index, (id, label)) in jobs.iter().enumerate() {
                if index != 0 {
                    summary.push_str(", ");
                }
                summary.push_str(id);
                summary.push(' ');
                summary.push_str(label);
            }
        }
        if !self.running_commands.is_empty() {
            if !summary.is_empty() {
                summary.push_str(" · ");
            }
            summary.push_str("Commands: ");
            let mut commands: Vec<_> = self.running_commands.values().collect();
            commands.sort_unstable();
            for (index, label) in commands.iter().enumerate() {
                if index != 0 {
                    summary.push_str(", ");
                }
                summary.push_str(label);
            }
        }
        if summary.is_empty() {
            summary.push_str("Background work");
        }
        let mut text = String::with_capacity(summary.len() + 5);
        text.push(' ');
        push_fit(&mut text, &summary, width - 2);
        text.push(' ');
        let remainder = width.saturating_sub(display_width(&text));
        let mut output = String::with_capacity(text.len() + remainder * '─'.len_utf8() + 32);
        output.push_str("%#Comment#");
        append_escaped(&mut output, &text);
        output.push_str("%#WinSeparator#");
        output.extend(std::iter::repeat_n('─', remainder));
        output
    }
}

fn display_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

// Vim's fit() always removes the last character once before fitting an ellipsis.
fn push_fit(output: &mut String, text: &str, width: usize) {
    if width == 0 {
        return;
    }
    if display_width(text) <= width {
        output.push_str(text);
        return;
    }
    let mut chars = text.char_indices().rev();
    let mut end = chars.next().map_or(0, |(index, _)| index);
    while let Some(prefix) = text.get(..end) {
        if display_width(prefix) < width {
            output.push_str(prefix);
            break;
        }
        end = chars.next().map_or(0, |(index, _)| index);
    }
    output.push('…');
}

fn append_escaped(output: &mut String, text: &str) {
    let mut parts = text.split('%');
    if let Some(first) = parts.next() {
        output.push_str(first);
    }
    for part in parts {
        output.push_str("%%");
        output.push_str(part);
    }
}

fn separator(width: usize) -> String {
    let mut output = String::with_capacity(16 + width * '─'.len_utf8());
    output.push_str("%#WinSeparator#");
    output.extend(std::iter::repeat_n('─', width));
    output
}

fn append_short_number(output: &mut String, value: &Value) {
    let Some(number) = value.as_f64() else {
        output.push('?');
        return;
    };
    if number < 1000.0 {
        let _ = write!(output, "{value}");
    } else if number < 10_000.0 {
        append_decimal_suffix(output, number / 1_000.0, 'K');
    } else if number < 1_000_000.0 {
        let _ = write!(output, "{}K", (number / 1_000.0 + 0.5).floor());
    } else if number < 10_000_000.0 {
        append_decimal_suffix(output, number / 1_000_000.0, 'M');
    } else {
        let _ = write!(output, "{}M", (number / 1_000_000.0 + 0.5).floor());
    }
}

fn append_decimal_suffix(output: &mut String, value: f64, suffix: char) {
    let _ = write!(output, "{value:.1}");
    if output.ends_with(".0") {
        output.truncate(output.len() - 2);
    }
    output.push(suffix);
}

#[cfg(test)]
mod tests {
    use super::{Status, Task, display_width};
    use serde_json::json;

    #[test]
    fn statusline_formats_live_cost_counters_effort_branch_and_activity() {
        let mut status = Status::default();
        status.session = json!({
            "model": { "id": "claude", "contextWindow": 64_000, "thinking": true },
            "contextUsage": { "contextWindow": 128_000, "percent": 20.04 },
            "thinkingLevel": "high"
        });
        status.stats = json!({
            "cost": 1.25,
            "tokens": { "input": 999, "output": 1250, "cacheRead": 12345, "cacheWrite": 1_000_000 }
        });
        status.live_cost = Some(1.5);
        status.pending_task_cost = 0.125;
        status.branch = Some("feature%".into());
        status.activity = Some("Work".into());
        status.spin = 2;

        let line = status.statusline(120);
        assert!(line.contains("(feature%%)  ↑999 ↓1.2K R12K W1M Agent 20.0%%/128K $1.625"), "{line}");
        assert!(line.ends_with("claude • high  ⠙ Work… "), "{line}");
    }

    #[test]
    fn narrow_statusline_fits_wide_characters_and_escapes_percent() {
        let status = Status {
            activity: Some("A%界".into()),
            ..Status::default()
        };
        assert_eq!(status.statusline(7), "%#Comment# ⠋ A%%… ");
        assert_eq!(status.statusline(2), "%#Comment#  ");
    }

    #[test]
    fn divider_orders_tasks_jobs_commands_and_fills_exact_visual_width() {
        let mut status = Status::default();
        status.running_tasks.insert("later".into(), Task {
            index: 2, label: "界%".into(), named: true,
        });
        status.running_tasks.insert("earlier".into(), Task {
            index: 1, label: "First".into(), named: true,
        });
        status.running_jobs.insert("2".into(), "fetch".into());
        status.running_jobs.insert("10".into(), "wait".into());
        status.running_commands.insert("b".into(), "copy".into());
        status.running_commands.insert("a".into(), "build".into());

        let line = status.divider(100);
        let body = line.strip_prefix("%#Comment#").expect("comment highlight");
        let (text, rules) = body.split_once("%#WinSeparator#").expect("rule highlight");
        assert_eq!(text, " Tasks: First, 界%% · Jobs: 10 wait, 2 fetch · Commands: build, copy ");
        assert_eq!(display_width(&text.replace("%%", "%")) + display_width(rules), 100);

        let idle = Status::default();
        assert_eq!(idle.divider(3), "%#WinSeparator#───");
        let pending = Status { has_pending_async: true, ..Status::default() };
        assert!(pending.divider(20).starts_with("%#Comment# Background work "));
    }
}
