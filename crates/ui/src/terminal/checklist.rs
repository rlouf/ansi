//! Alternate-screen multi-select checklist widget rendered to `stderr`.

use std::io::{self, Write as _};

use crossterm::cursor;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::style::{Color, ResetColor, SetForegroundColor};
use crossterm::terminal::{self, Clear, ClearType};

/// Color tone for an item's status or permission badge in a checklist picker.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BadgeTone {
    /// Cyan highlight (for read-only items).
    Cyan,
    /// Yellow highlight (for write items).
    Yellow,
    /// Magenta highlight (for sensitive items).
    Magenta,
    /// Red highlight (for destructive or missing items).
    Red,
}

impl BadgeTone {
    const fn color(self) -> Color {
        match self {
            Self::Cyan => Color::Cyan,
            Self::Yellow => Color::Yellow,
            Self::Magenta => Color::Magenta,
            Self::Red => Color::Red,
        }
    }
}

/// Display view of one item in an interactive multi-select checklist.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChecklistRow {
    /// Primary item name shown in the first column.
    pub name: String,
    /// Short one-line description shown on the right.
    pub description: String,
    /// Whether the item is currently selected.
    pub enabled: bool,
    /// Short badge label shown in the second column.
    pub badge: String,
    /// Foreground color tone applied to `badge`.
    pub badge_tone: BadgeTone,
    /// Whether the item is stale/missing from its backing source.
    pub stale: bool,
}

/// Interactive key commands dispatched to the caller's domain state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChecklistCommand {
    /// Toggle selection on the item at the given index.
    Toggle(usize),
    /// Cycle the badge/permission state on the item at the given index.
    Cycle(usize),
    /// Select all non-stale visible items.
    SelectAll,
    /// Clear all visible items.
    SelectNone,
    /// Apply the read-only preset across visible items.
    SelectReadOnly,
}

struct AltScreenGuard;

impl AltScreenGuard {
    fn enter() -> io::Result<Self> {
        let mut stderr = io::stderr();
        execute!(stderr, terminal::EnterAlternateScreen, cursor::Hide)?;
        terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for AltScreenGuard {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
        let mut stderr = io::stderr();
        let _ = execute!(stderr, cursor::Show, terminal::LeaveAlternateScreen);
    }
}

/// Runs a filterable, scrollable multi-select checklist in the terminal's
/// alternate screen.
///
/// Returns `Ok(true)` when the user confirms with at least one enabled item, or
/// `Ok(false)` when the user cancels (`q`, `Esc`, or `Ctrl-C`).
///
/// # Errors
///
/// Returns an I/O error if terminal control or keyboard reads fail.
pub fn run_checklist<T>(
    title: &str,
    footer: &str,
    empty_notice: &str,
    items: &mut [T],
    row: impl Fn(&T) -> ChecklistRow,
    mut apply: impl FnMut(&mut [T], &[usize], ChecklistCommand),
) -> io::Result<bool> {
    let _guard = AltScreenGuard::enter()?;
    let mut cursor_pos: usize = 0;
    let mut scroll_offset: usize = 0;
    let mut filter = String::new();
    let mut filtering = false;
    let mut notice: Option<String> = None;

    loop {
        let rows: Vec<ChecklistRow> = items.iter().map(&row).collect();
        let visible: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                if filter.is_empty() {
                    return true;
                }
                let q = filter.to_ascii_lowercase();
                item.name.to_ascii_lowercase().contains(&q)
                    || item.description.to_ascii_lowercase().contains(&q)
            })
            .map(|(idx, _)| idx)
            .collect();

        if visible.is_empty() {
            cursor_pos = 0;
            scroll_offset = 0;
        } else if cursor_pos >= visible.len() {
            cursor_pos = visible.len() - 1;
        }

        let (cols, term_rows) = terminal::size().unwrap_or((100, 24));
        let width = usize::from(cols.max(40));
        let reserved = if notice.is_some() { 7 } else { 6 };
        let list_height = usize::from(term_rows).saturating_sub(reserved).max(3);
        if cursor_pos < scroll_offset {
            scroll_offset = cursor_pos;
        } else if cursor_pos >= scroll_offset + list_height {
            scroll_offset = cursor_pos + 1 - list_height;
        }

        render_checklist(
            title,
            footer,
            &rows,
            &visible,
            cursor_pos,
            scroll_offset,
            list_height,
            width,
            &filter,
            filtering,
            notice.as_deref(),
        )?;
        notice = None;

        if let Event::Key(KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            ..
        }) = event::read()?
        {
            if filtering {
                match code {
                    KeyCode::Enter => filtering = false,
                    KeyCode::Esc => {
                        filter.clear();
                        filtering = false;
                    }
                    KeyCode::Backspace => {
                        filter.pop();
                    }
                    KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => {
                        return Ok(false);
                    }
                    KeyCode::Char(ch)
                        if !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        filter.push(ch);
                    }
                    _ => {}
                }
                continue;
            }

            match code {
                KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(false);
                }
                KeyCode::Char('q') => return Ok(false),
                KeyCode::Esc => {
                    if !filter.is_empty() {
                        filter.clear();
                    } else {
                        return Ok(false);
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    cursor_pos = cursor_pos.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if !visible.is_empty() && cursor_pos + 1 < visible.len() {
                        cursor_pos += 1;
                    }
                }
                KeyCode::PageUp => {
                    cursor_pos = cursor_pos.saturating_sub(list_height);
                }
                KeyCode::PageDown => {
                    if !visible.is_empty() {
                        cursor_pos = (cursor_pos + list_height).min(visible.len() - 1);
                    }
                }
                KeyCode::Char(' ') => {
                    if let Some(&idx) = visible.get(cursor_pos) {
                        apply(items, &visible, ChecklistCommand::Toggle(idx));
                    }
                }
                KeyCode::Char('p') => {
                    if let Some(&idx) = visible.get(cursor_pos) {
                        apply(items, &visible, ChecklistCommand::Cycle(idx));
                    }
                }
                KeyCode::Char('a') => apply(items, &visible, ChecklistCommand::SelectAll),
                KeyCode::Char('n') => apply(items, &visible, ChecklistCommand::SelectNone),
                KeyCode::Char('r') => apply(items, &visible, ChecklistCommand::SelectReadOnly),
                KeyCode::Char('/') => {
                    filtering = true;
                }
                KeyCode::Enter => {
                    if rows.iter().any(|item| item.enabled) {
                        return Ok(true);
                    }
                    notice = Some(empty_notice.to_owned());
                }
                _ => {}
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_checklist(
    title: &str,
    footer: &str,
    items: &[ChecklistRow],
    visible: &[usize],
    cursor_pos: usize,
    scroll_offset: usize,
    list_height: usize,
    width: usize,
    filter: &str,
    filtering: bool,
    notice: Option<&str>,
) -> io::Result<()> {
    let mut stderr = io::stderr();
    execute!(stderr, cursor::MoveTo(0, 0), Clear(ClearType::All))?;

    let selected_count = items.iter().filter(|i| i.enabled).count();
    let stale_count = items.iter().filter(|i| i.stale && i.enabled).count();
    let stale_note = if stale_count > 0 {
        format!(" · {stale_count} stale")
    } else {
        String::new()
    };
    write!(
        stderr,
        "{title}  ({selected_count}/{} enabled{stale_note})\r\n",
        items.len()
    )?;
    if filtering {
        write!(stderr, "Filter: /{filter}_\r\n")?;
    } else if !filter.is_empty() {
        write!(
            stderr,
            "Filter: /{filter}  (showing {} matches; Esc clears)\r\n",
            visible.len()
        )?;
    } else {
        write!(stderr, "\r\n")?;
    }

    let name_width = visible
        .iter()
        .map(|&idx| items[idx].name.len())
        .max()
        .unwrap_or(12)
        .clamp(12, 32);

    if visible.is_empty() {
        write!(stderr, "  (no items match filter)\r\n")?;
    } else {
        let end = (scroll_offset + list_height).min(visible.len());
        for (row_idx, &item_idx) in visible[scroll_offset..end].iter().enumerate() {
            let abs_pos = scroll_offset + row_idx;
            let item = &items[item_idx];
            let pointer = if abs_pos == cursor_pos { ">" } else { " " };
            let mark = if item.enabled { "x" } else { " " };
            let prefix_len = 2 + 4 + name_width + 2 + 12 + 2;
            let desc_budget = width.saturating_sub(prefix_len);
            let desc = truncate_text(&item.description, desc_budget);
            let name_display = truncate_text(&item.name, name_width);

            write!(stderr, "{pointer} [{mark}] {name_display:<name_width$}  ")?;
            execute!(stderr, SetForegroundColor(item.badge_tone.color()))?;
            write!(stderr, "{:<11}", item.badge)?;
            execute!(stderr, ResetColor)?;
            write!(stderr, "  {desc}\r\n")?;
        }
    }

    write!(stderr, "\r\n")?;
    if let Some(msg) = notice {
        execute!(stderr, SetForegroundColor(Color::Yellow))?;
        write!(stderr, "{msg}\r\n")?;
        execute!(stderr, ResetColor)?;
    }
    write!(stderr, "{footer}")?;
    stderr.flush()
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let prefix: String = text.chars().take(max_chars - 1).collect();
    format!("{}…", prefix.trim_end())
}
