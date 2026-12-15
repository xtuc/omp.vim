use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy)]
pub struct Display {
    pub tabstop: usize,
    pub wide: bool,
}

fn plain_width(text: &str, display: Display) -> usize {
    if display.wide { UnicodeWidthStr::width_cjk(text) } else { UnicodeWidthStr::width(text) }
}

fn display_width(text: &str, display: Display) -> usize {
    if !text.contains('\t') { return plain_width(text, display) }
    let mut segments = text.split('\t');
    let mut width = plain_width(segments.next().unwrap_or(""), display);
    for segment in segments {
        width += display.tabstop - width % display.tabstop;
        width += plain_width(segment, display);
    }
    width
}

fn cells(line: &str) -> Option<Vec<&str>> {
    if !line.contains('|') {
        return None;
    }

    let bytes = line.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut index = 0;
    let mut code = None;
    let mut last_was_delimiter = false;
    while let Some(&byte) = bytes.get(index) {
        match byte {
            b'\\' if matches!(bytes.get(index + 1).copied(), Some(b'|' | b'\\')) => index += 2,
            b'`' => {
                let beginning = index;
                while bytes.get(index) == Some(&b'`') {
                    index += 1;
                }
                let length = index - beginning;
                if code.is_none() {
                    code = Some(length);
                } else if code == Some(length) {
                    code = None;
                }
            }
            b'|' if code.is_none() => {
                parts.push(line.get(start..index)?.trim());
                index += 1;
                start = index;
                last_was_delimiter = true;
            }
            _ => index += 1,
        }
    }
    parts.push(line.get(start..)?.trim());
    if line.trim_start().starts_with('|') {
        parts.remove(0);
    }
    if last_was_delimiter && parts.last() == Some(&"") {
        parts.pop();
    }
    Some(parts)
}

// Only fences with up to three spaces of indentation are Markdown code fences.
fn fence(line: &str) -> Option<(u8, usize)> {
    let bytes = line.as_bytes();
    let mut index = 0;
    while bytes.get(index) == Some(&b' ') {
        index += 1;
    }
    if index > 3 {
        return None;
    }
    let marker = *bytes.get(index)?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let beginning = index;
    while bytes.get(index) == Some(&marker) {
        index += 1;
    }
    if matches!(bytes.get(index).copied(), Some(b'`' | b'~')) || index - beginning < 3 {
        return None;
    }
    Some((marker, index - beginning))
}

fn separator(cell: &str) -> bool {
    let middle = cell.strip_prefix(':').unwrap_or(cell);
    let middle = middle.strip_suffix(':').unwrap_or(middle);
    cell.len() >= 3 && !middle.is_empty() && middle.bytes().all(|byte| byte == b'-')
}

struct Table<'a> {
    end: usize, // exclusive
    header: Vec<&'a str>,
    separator: Vec<&'a str>,
    rows: Vec<Vec<&'a str>>,
}

fn table_at<'a>(lines: &'a [String], index: usize) -> Option<Table<'a>> {
    let header = cells(lines.get(index)?)?;
    let separator = cells(lines.get(index + 1)?)?;
    if header.is_empty() || header.len() != separator.len() || !separator.iter().all(|cell| self::separator(cell)) {
        return None;
    }
    let mut next = index + 2;
    let mut rows = Vec::new();
    while let Some(line) = lines.get(next) {
        if fence(line).is_some() {
            break;
        }
        let Some(row) = cells(line) else { break };
        if row.len() > header.len() {
            break;
        }
        rows.push(row);
        next += 1;
    }
    Some(Table { end: next, header, separator, rows })
}

fn visit_tables<'a>(lines: &'a [String], mut found: impl FnMut(usize, Table<'a>)) {
    let mut index = 0;
    let mut marker = None;
    while let Some(line) = lines.get(index) {
        if let Some((kind, length)) = fence(line) {
            match marker {
                None => marker = Some((kind, length)),
                Some((open, minimum)) if kind == open && length >= minimum
                    && line.trim().bytes().all(|byte| byte == kind) => marker = None,
                _ => {}
            }
        }
        if marker.is_none() {
            if let Some(table) = table_at(lines, index) {
                let end = table.end;
                found(index, table);
                index = end;
                continue;
            }
        }
        index += 1;
    }
}

/// Return the raw, non-fenced Markdown table spans in zero-based, inclusive line coordinates.
/// Store these raw spans when laying out a transcript so a resize can re-render the source text.
pub fn ranges(lines: &[String]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    visit_tables(lines, |start, table| spans.push((start, table.end - 1)));
    spans
}

fn wrap(text: &str, width: usize, display: Display) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let joined_width = display_width(line.as_str(), display)
            + if line.is_empty() { 0 } else { 1 }
            + display_width(word, display);
        if joined_width <= width {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
            continue;
        }
        if !line.is_empty() {
            lines.push(std::mem::take(&mut line));
        }
        for character in word.chars() {
            let has_content = !line.is_empty();
            line.push(character);
            if has_content && display_width(line.as_str(), display) > width {
                line.pop();
                lines.push(std::mem::take(&mut line));
                line.push(character);
            }
        }
    }
    lines.push(line);
    lines
}

fn format_row<T: AsRef<str>>(row: &[T], widths: &[usize], align: &[Alignment], display: Display) -> Vec<String> {
    let wrapped: Vec<_> = widths.iter().enumerate().map(|(col, width)| wrap(row.get(col).map(AsRef::as_ref).unwrap_or(""), *width, display)).collect();
    let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
    let mut output = Vec::with_capacity(height);
    for line in 0..height {
        let mut text = String::from("| ");
        for (col, width) in widths.iter().enumerate() {
            if col > 0 {
                text.push_str(" | ");
            }
            let cell = wrapped.get(col).and_then(|lines| lines.get(line)).map(String::as_str).unwrap_or("");
            let padding = width.saturating_sub(display_width(cell, display));
            let left = match align.get(col) {
                Some(Alignment::Right) => padding,
                Some(Alignment::Center) => padding / 2,
                _ => 0,
            };
            text.extend(std::iter::repeat_n(' ', left));
            text.push_str(cell);
            text.extend(std::iter::repeat_n(' ', padding - left));
        }
        text.push_str(" |");
        output.push(text);
    }
    output
}

#[derive(Clone, Copy)]
enum Alignment { Left, Center, Right }

fn layout(table: &Table<'_>, width: usize, display: Display) -> Vec<String> {
    let count = table.header.len();
    let budget = width.saturating_sub(count.saturating_mul(3).saturating_add(1));
    let mut used = 0usize;
    let mut widths = Vec::with_capacity(count);
    let mut natural = Vec::with_capacity(count);
    let mut align = Vec::with_capacity(count);
    for (col, header) in table.header.iter().enumerate() {
        let mark = table.separator.get(col).copied().unwrap_or("");
        align.push(match (mark.starts_with(':'), mark.ends_with(':')) {
            (true, true) => Alignment::Center,
            (_, true) => Alignment::Right,
            _ => Alignment::Left,
        });
        let minimum = display_width(header, display).max(3);
        let desired = table.rows.iter().map(|row| display_width(row.get(col).copied().unwrap_or(""), display)).max().unwrap_or(0).max(minimum);
        widths.push(minimum);
        natural.push(desired);
        used += minimum;
    }
    if used > budget {
        let mut stacked = Vec::new();
        if table.rows.is_empty() {
            for header in &table.header {
                stacked.push(format!("{header}: "));
            }
        } else {
            for row in &table.rows {
                if !stacked.is_empty() {
                    stacked.push(String::new());
                }
                for (col, header) in table.header.iter().enumerate() {
                    stacked.push(format!("{header}: {}", row.get(col).copied().unwrap_or("")));
                }
            }
        }
        return stacked;
    }
    while used < budget {
        let best = natural.iter().zip(&widths).enumerate().map(|(col, (want, have))| (col, want.saturating_sub(*have))).max_by_key(|&(col, gap)| (gap, std::cmp::Reverse(col)));
        let Some((col, gap)) = best else { break };
        if gap == 0 {
            break;
        }
        if let Some(current) = widths.get_mut(col) {
            *current += 1;
        }
        used += 1;
    }

    let mut output = format_row(&table.header, &widths, &align, display);
    let rules: Vec<_> = widths.iter().enumerate().map(|(col, size)| {
        let mark = table.separator.get(col).copied().unwrap_or("");
        let left = mark.starts_with(':');
        let right = mark.ends_with(':');
        format!("{}{}{}", if left { ":" } else { "" }, "-".repeat(size - usize::from(left) - usize::from(right)), if right { ":" } else { "" })
    }).collect();
    output.extend(format_row(&rules, &widths, &align, display));
    for row in &table.rows {
        output.extend(format_row(row, &widths, &align, display));
    }
    output
}

/// Format unfenced Markdown tables for `width` terminal columns. `changed` means a
/// table was found, including when its layout happens to match its raw source.
pub fn render(lines: &[String], width: usize, display: Display) -> (Vec<String>, bool) {
    let mut output = Vec::new();
    let mut previous = 0;
    let mut changed = false;
    visit_tables(lines, |start, table| {
        output.extend(lines.get(previous..start).into_iter().flatten().cloned());
        output.extend(layout(&table, width, display));
        previous = table.end;
        changed = true;
    });
    output.extend(lines.get(previous..).into_iter().flatten().cloned());
    (output, changed)
}

#[cfg(test)]
mod tests {
    use super::{Display, ranges, render};

    fn source(text: &str) -> Vec<String> { text.lines().map(str::to_owned).collect() }
    const DEFAULT: Display = Display { tabstop: 8, wide: false };

    #[test]
    fn handles_escaped_pipes_code_spans_and_fences() {
        let lines = source("```md\n| Ignore | this |\n| --- | --- |\n```\n| Name | Value |\n| --- | --- |\n| `a|b` | x\\|y |\n| `c|d` | q\\|r |");
        assert_eq!(ranges(&lines), vec![(4, 7)]);
        let (rendered, changed) = render(&lines, 40, DEFAULT);
        assert!(changed);
        assert_eq!(rendered.get(1).map(String::as_str), Some("| Ignore | this |"));
        assert!(rendered.iter().any(|line| line.contains("q\\|r")));
    }

    #[test]
    fn stacks_narrow_tables_and_restores_alignment_at_wider_width() {
        let lines = source("| Feature | Description | Default |\n| --- | :---: | ---: |\n| Search | Searches over all open files | enabled |");
        let (narrow, _) = render(&lines, 20, DEFAULT);
        assert!(narrow.contains(&"Feature: Search".to_owned()));
        assert!(narrow.contains(&"Description: Searches over all open files".to_owned()));
        let (wide, _) = render(&lines, 60, DEFAULT);
        assert!(wide.contains(&"| Search  | Searches over all open files | enabled |".to_owned()));
        assert!(wide.iter().all(|line| unicode_width::UnicodeWidthStr::width(line.as_str()) <= 60));
    }

    #[test]
    fn preserves_even_backslashes_and_wide_characters() {
        let escaped = source("| A | B |\n| --- | --- |\n| x\\\\|y | z |");
        let (rendered, changed) = render(&escaped, 40, DEFAULT);
        assert!(changed);
        assert_eq!(rendered.last(), Some(&"| x\\\\|y | z |".to_owned()));
        let unicode = source("| C | D |\n| --- | --- |\n| 字 | emoji |");
        let (rendered, _) = render(&unicode, 30, DEFAULT);
        assert!(rendered.iter().all(|line| unicode_width::UnicodeWidthStr::width(line.as_str()) <= 30));
    }

    #[test]
    fn ambiguous_characters_align_with_double_ambiwidth() {
        let lines = source("| A | B |\n| --- | --- |\n| ·· | x |");
        let (formatted, changed) = render(&lines, 40, Display { wide: true, ..DEFAULT });
        assert!(changed);
        assert_eq!(formatted.iter().map(|line| unicode_width::UnicodeWidthStr::width_cjk(line.as_str()))
            .collect::<Vec<_>>(), vec![14, 14, 14]);
    }

}
