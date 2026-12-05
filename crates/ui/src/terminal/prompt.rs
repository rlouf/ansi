//! Interactive terminal prompt primitives rendered to `stderr`.
//!
//! Uses `crossterm` raw mode when `stdin` and `stderr` are attached to an
//! interactive terminal and `TERM` is not `"dumb"`, falling back to plain
//! line-oriented prompts otherwise so `stdout` stays clean.

use std::io::{self, BufRead as _, IsTerminal as _, Write as _};

use crossterm::cursor::{Hide, MoveToColumn, MoveUp, Show};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{self, Clear, ClearType};
use crossterm::{execute, queue};

const MAX_VISIBLE_ROWS: usize = 10;

/// Result of an interactive terminal prompt.
#[derive(Debug, Eq, PartialEq)]
pub enum PromptOutcome<T> {
    /// User completed the prompt with a value.
    Value(T),
    /// User cancelled with Ctrl-C, Esc, or EOF.
    Cancelled,
}

/// One selectable item in a single-choice list or filterable menu.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectItem {
    /// Primary label shown on the row.
    pub label: String,
    /// Optional secondary muted description or badge.
    pub detail: Option<String>,
}

impl SelectItem {
    /// Constructs one selectable row with an optional secondary detail.
    #[must_use]
    pub fn new(label: impl Into<String>, detail: Option<String>) -> Self {
        Self {
            label: label.into(),
            detail,
        }
    }
}

/// Reports whether `stdin` and `stderr` are attached to an interactive terminal.
#[must_use]
pub fn is_interactive_tty() -> bool {
    io::stdin().is_terminal()
        && io::stderr().is_terminal()
        && std::env::var("TERM").ok().as_deref() != Some("dumb")
}

/// Returns the current terminal dimensions as `(columns, rows)`, when known.
#[must_use]
pub fn terminal_size() -> Option<(u16, u16)> {
    terminal::size().ok()
}

fn use_color() -> bool {
    std::env::var_os("NO_COLOR").is_none_or(|val| val.is_empty()) && is_interactive_tty()
}

struct RawModeGuard;

impl RawModeGuard {
    fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let _ = execute!(io::stderr(), Hide);
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stderr(), Show);
        let _ = terminal::disable_raw_mode();
    }
}

/// Presents a single-choice selector on `stderr` and returns the chosen index.
///
/// # Errors
///
/// Returns an I/O error if reading terminal input or writing to `stderr` fails.
pub fn select_option(
    title: &str,
    items: &[SelectItem],
    default_index: usize,
) -> io::Result<PromptOutcome<usize>> {
    if items.is_empty() {
        return Ok(PromptOutcome::Cancelled);
    }
    if !is_interactive_tty() {
        return select_option_plain(title, items, default_index);
    }
    let _guard = RawModeGuard::enter()?;
    let mut selected = default_index.min(items.len() - 1);
    let mut drawn_lines = 0usize;

    loop {
        drawn_lines = render_list(title, items, selected, None, drawn_lines)?;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
            clear_drawn(drawn_lines)?;
            return Ok(PromptOutcome::Cancelled);
        }
        match key.code {
            KeyCode::Esc => {
                clear_drawn(drawn_lines)?;
                return Ok(PromptOutcome::Cancelled);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                selected = selected.checked_sub(1).unwrap_or(items.len() - 1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                selected = (selected + 1) % items.len();
            }
            KeyCode::Enter => {
                clear_drawn(drawn_lines)?;
                drop(_guard);
                print_confirmed(title, &items[selected].label)?;
                return Ok(PromptOutcome::Value(selected));
            }
            KeyCode::Char(ch) if ch.is_ascii_digit() && ch != '0' => {
                let idx = (ch as usize) - ('1' as usize);
                if idx < items.len() {
                    clear_drawn(drawn_lines)?;
                    drop(_guard);
                    print_confirmed(title, &items[idx].label)?;
                    return Ok(PromptOutcome::Value(idx));
                }
            }
            _ => {}
        }
    }
}

/// Presents a filterable single-choice selector on `stderr`, returning the
/// original index into `items`.
///
/// # Errors
///
/// Returns an I/O error if reading terminal input or writing to `stderr` fails.
pub fn select_filterable(title: &str, items: &[SelectItem]) -> io::Result<PromptOutcome<usize>> {
    if items.is_empty() {
        return Ok(PromptOutcome::Cancelled);
    }
    if !is_interactive_tty() {
        return select_option_plain(title, items, 0);
    }
    let _guard = RawModeGuard::enter()?;
    let mut filter = String::new();
    let mut cursor = 0usize;
    let mut drawn_lines = 0usize;

    loop {
        let filtered = filter_indices(items, &filter);
        if cursor >= filtered.len() {
            cursor = filtered.len().saturating_sub(1);
        }
        let view_items: Vec<SelectItem> = filtered.iter().map(|&idx| items[idx].clone()).collect();
        drawn_lines = render_list(title, &view_items, cursor, Some(&filter), drawn_lines)?;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
            clear_drawn(drawn_lines)?;
            return Ok(PromptOutcome::Cancelled);
        }
        match key.code {
            KeyCode::Esc => {
                if filter.is_empty() {
                    clear_drawn(drawn_lines)?;
                    return Ok(PromptOutcome::Cancelled);
                }
                filter.clear();
                cursor = 0;
            }
            KeyCode::Up => {
                if !filtered.is_empty() {
                    cursor = cursor.checked_sub(1).unwrap_or(filtered.len() - 1);
                }
            }
            KeyCode::Down => {
                if !filtered.is_empty() {
                    cursor = (cursor + 1) % filtered.len();
                }
            }
            KeyCode::Backspace => {
                filter.pop();
                cursor = 0;
            }
            KeyCode::Enter => {
                if let Some(&actual_index) = filtered.get(cursor) {
                    clear_drawn(drawn_lines)?;
                    drop(_guard);
                    print_confirmed(title, &items[actual_index].label)?;
                    return Ok(PromptOutcome::Value(actual_index));
                }
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                filter.clear();
                cursor = 0;
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                filter.push(ch);
                cursor = 0;
            }
            _ => {}
        }
    }
}

/// Reads a single line of text from `stdin` (prompting on `stderr`), returning
/// `default` on an empty line.
///
/// # Errors
///
/// Returns an I/O error if reading `stdin` or writing `stderr` fails.
pub fn prompt_text(label: &str, default: Option<&str>) -> io::Result<PromptOutcome<String>> {
    let mut stderr = io::stderr().lock();
    match default {
        Some(value) if !value.is_empty() => write!(stderr, "{label} [{value}]: ")?,
        _ => write!(stderr, "{label}: ")?,
    }
    stderr.flush()?;
    drop(stderr);

    let mut line = String::new();
    let bytes = io::stdin().lock().read_line(&mut line)?;
    if bytes == 0 {
        return Ok(PromptOutcome::Cancelled);
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        if let Some(value) = default {
            return Ok(PromptOutcome::Value(value.to_owned()));
        }
        return Ok(PromptOutcome::Value(String::new()));
    }
    Ok(PromptOutcome::Value(trimmed.to_owned()))
}

/// Reads a secret string with masked `•` feedback so credentials are never echoed.
///
/// # Errors
///
/// Returns an I/O error if reading terminal input or writing to `stderr` fails.
pub fn prompt_secret(label: &str) -> io::Result<PromptOutcome<String>> {
    if !is_interactive_tty() {
        return prompt_text(label, None);
    }
    let mut stderr = io::stderr();
    write!(stderr, "{label}: ")?;
    stderr.flush()?;

    let _guard = RawModeGuard::enter()?;
    let mut value = String::new();
    loop {
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
            write!(stderr, "\r\n")?;
            stderr.flush()?;
            return Ok(PromptOutcome::Cancelled);
        }
        match key.code {
            KeyCode::Esc => {
                write!(stderr, "\r\n")?;
                stderr.flush()?;
                return Ok(PromptOutcome::Cancelled);
            }
            KeyCode::Enter => {
                write!(stderr, "\r\n")?;
                stderr.flush()?;
                return Ok(PromptOutcome::Value(value.trim().to_owned()));
            }
            KeyCode::Backspace => {
                if value.pop().is_some() {
                    write!(stderr, "\x08 \x08")?;
                    stderr.flush()?;
                }
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let len = value.chars().count();
                value.clear();
                for _ in 0..len {
                    write!(stderr, "\x08 \x08")?;
                }
                stderr.flush()?;
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                value.push(ch);
                write!(stderr, "•")?;
                stderr.flush()?;
            }
            _ => {}
        }
    }
}

/// Prompts for a yes/no confirmation on `stderr` with an explicit default.
///
/// # Errors
///
/// Returns an I/O error if reading `stdin` or writing `stderr` fails.
pub fn prompt_confirm(label: &str, default_yes: bool) -> io::Result<PromptOutcome<bool>> {
    let hint = if default_yes { "Y/n" } else { "y/N" };
    loop {
        match prompt_text(&format!("{label} [{hint}]"), None)? {
            PromptOutcome::Cancelled => return Ok(PromptOutcome::Cancelled),
            PromptOutcome::Value(raw) => {
                let lower = raw.trim().to_ascii_lowercase();
                if lower.is_empty() {
                    return Ok(PromptOutcome::Value(default_yes));
                }
                if matches!(lower.as_str(), "y" | "yes") {
                    return Ok(PromptOutcome::Value(true));
                }
                if matches!(lower.as_str(), "n" | "no") {
                    return Ok(PromptOutcome::Value(false));
                }
            }
        }
    }
}

fn select_option_plain(
    title: &str,
    items: &[SelectItem],
    default_index: usize,
) -> io::Result<PromptOutcome<usize>> {
    let mut stderr = io::stderr().lock();
    writeln!(stderr, "{title}")?;
    for (index, item) in items.iter().enumerate() {
        let num = index + 1;
        match &item.detail {
            Some(detail) => writeln!(stderr, "  {num}. {}  — {detail}", item.label)?,
            None => writeln!(stderr, "  {num}. {}", item.label)?,
        }
    }
    let default_num = default_index.min(items.len() - 1) + 1;
    write!(
        stderr,
        "Select [1-{}] (default {default_num}): ",
        items.len()
    )?;
    stderr.flush()?;
    drop(stderr);

    let mut line = String::new();
    let bytes = io::stdin().lock().read_line(&mut line)?;
    if bytes == 0 {
        return Ok(PromptOutcome::Cancelled);
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(PromptOutcome::Value(default_num - 1));
    }
    if let Ok(parsed) = trimmed.parse::<usize>()
        && (1..=items.len()).contains(&parsed)
    {
        return Ok(PromptOutcome::Value(parsed - 1));
    }
    Ok(PromptOutcome::Value(default_num - 1))
}

fn filter_indices(items: &[SelectItem], filter: &str) -> Vec<usize> {
    let needle = filter.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return (0..items.len()).collect();
    }
    let mut matched: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            item.label.to_ascii_lowercase().contains(&needle)
                || item
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.to_ascii_lowercase().contains(&needle))
        })
        .map(|(index, _)| index)
        .collect();
    // Always keep the final "Custom..." fallback visible when present.
    if let Some(last) = items.len().checked_sub(1)
        && items[last].label.starts_with("Custom ")
        && !matched.contains(&last)
    {
        matched.push(last);
    }
    matched
}

fn render_list(
    title: &str,
    items: &[SelectItem],
    selected: usize,
    filter: Option<&str>,
    prev_lines: usize,
) -> io::Result<usize> {
    let mut stderr = io::stderr();
    clear_drawn_on(&mut stderr, prev_lines)?;

    let color = use_color();
    let max_cols = terminal::size()
        .map(|(cols, _)| usize::from(cols))
        .unwrap_or(80)
        .saturating_sub(1)
        .max(20);
    let mut lines = 0usize;

    let heading = truncate_line(title, max_cols);
    if color {
        write!(stderr, "\x1b[1m{heading}\x1b[0m\r\n")?;
    } else {
        write!(stderr, "{heading}\r\n")?;
    }
    lines += 1;

    if let Some(query) = filter {
        if color {
            let prompt_prefix = "Filter (type to search, ↑/↓ move, Enter select): ";
            let avail = max_cols.saturating_sub(prompt_prefix.chars().count());
            let shown_query = truncate_line(query, avail);
            write!(stderr, "\x1b[2m{prompt_prefix}\x1b[0m{shown_query}\r\n")?;
        } else {
            let line = truncate_line(&format!("Filter: {query}"), max_cols);
            write!(stderr, "{line}\r\n")?;
        }
        lines += 1;
    }

    if items.is_empty() {
        write!(stderr, "  (no matches)\r\n")?;
        lines += 1;
    } else {
        let total = items.len();
        let window = MAX_VISIBLE_ROWS.min(total);
        let start = if selected + 1 > window {
            (selected + 1 - window).min(total.saturating_sub(window))
        } else {
            0
        };
        let end = (start + window).min(total);

        if start > 0 {
            if color {
                write!(stderr, "  \x1b[2m↑ {start} more above\x1b[0m\r\n")?;
            } else {
                write!(stderr, "  ^ {start} more above\r\n")?;
            }
            lines += 1;
        }

        for (offset, item) in items[start..end].iter().enumerate() {
            let idx = start + offset;
            let active = idx == selected;
            let prefix = if active { "› " } else { "  " };
            let prefix_len = 2usize;
            let label = truncate_line(&item.label, max_cols.saturating_sub(prefix_len));
            let label_len = label.chars().count();
            let detail_sep = if color { "  " } else { "  — " };
            let remaining =
                max_cols.saturating_sub(prefix_len + label_len + detail_sep.chars().count());
            let detail = item
                .detail
                .as_deref()
                .filter(|_| remaining >= 4)
                .map(|text| truncate_line(text, remaining));
            match (detail, active, color) {
                (Some(detail), true, true) => {
                    write!(
                        stderr,
                        "\x1b[36;1m{prefix}{label}\x1b[0m{detail_sep}\x1b[2m{detail}\x1b[0m\r\n"
                    )?;
                }
                (None, true, true) => {
                    write!(stderr, "\x1b[36;1m{prefix}{label}\x1b[0m\r\n")?;
                }
                (Some(detail), false, true) => {
                    write!(
                        stderr,
                        "{prefix}{label}{detail_sep}\x1b[2m{detail}\x1b[0m\r\n"
                    )?;
                }
                (None, false, true) => {
                    write!(stderr, "{prefix}{label}\r\n")?;
                }
                (Some(detail), _, false) => {
                    write!(stderr, "{prefix}{label}{detail_sep}{detail}\r\n")?;
                }
                (None, _, false) => {
                    write!(stderr, "{prefix}{label}\r\n")?;
                }
            }
            lines += 1;
        }

        if end < total {
            let remaining = total - end;
            if color {
                write!(stderr, "  \x1b[2m↓ {remaining} more below\x1b[0m\r\n")?;
            } else {
                write!(stderr, "  v {remaining} more below\r\n")?;
            }
            lines += 1;
        }
    }

    stderr.flush()?;
    Ok(lines)
}

fn truncate_line(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let clean: String = text
        .chars()
        .map(|ch| {
            if ch == '\n' || ch == '\r' || ch == '\t' {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let count = clean.chars().count();
    if count <= max_chars {
        return clean;
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let mut out: String = clean.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn clear_drawn(lines: usize) -> io::Result<()> {
    let mut stderr = io::stderr();
    clear_drawn_on(&mut stderr, lines)?;
    stderr.flush()
}

fn clear_drawn_on(stderr: &mut impl io::Write, lines: usize) -> io::Result<()> {
    if lines == 0 {
        return Ok(());
    }
    if let Ok(up) = u16::try_from(lines) {
        queue!(
            stderr,
            MoveUp(up),
            MoveToColumn(0),
            Clear(ClearType::FromCursorDown)
        )?;
    }
    Ok(())
}

fn print_confirmed(title: &str, choice: &str) -> io::Result<()> {
    let mut stderr = io::stderr().lock();
    if use_color() {
        writeln!(stderr, "\x1b[32m✓\x1b[0m {title}: \x1b[1m{choice}\x1b[0m")
    } else {
        writeln!(stderr, "✓ {title}: {choice}")
    }
}

#[cfg(test)]
mod tests {
    use super::{SelectItem, filter_indices, truncate_line};

    #[test]
    fn filter_indices_matches_substring_and_keeps_custom_fallback() {
        let items = vec![
            SelectItem::new("claude-sonnet-4-6", Some("Claude Sonnet 4.6".to_owned())),
            SelectItem::new("gpt-5.3-codex", None),
            SelectItem::new("Custom model ID...", None),
        ];
        assert_eq!(filter_indices(&items, ""), vec![0, 1, 2]);
        assert_eq!(filter_indices(&items, "sonnet"), vec![0, 2]);
        assert_eq!(filter_indices(&items, "nonexistent"), vec![2]);
    }

    #[test]
    fn truncate_line_clamps_long_rows_with_ellipsis() {
        assert_eq!(truncate_line("short", 10), "short");
        assert_eq!(truncate_line("abcdefghij", 5), "abcd…");
        assert_eq!(truncate_line("line1\nline2", 20), "line1 line2");
    }
}
