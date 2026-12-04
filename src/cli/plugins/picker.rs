//! Lightweight `crossterm` interactive prompts and tool/permission picker
//! for `ansi plugins add`, `configure`, and `connect`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, IsTerminal as _, Write as _};

use ansi_plugin::Permission;
use crossterm::cursor;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::style::{Color, ResetColor, SetForegroundColor};
use crossterm::terminal::{self, Clear, ClearType};

use super::super::{CliError, usage_error};
use super::cache::{first_line, suggest_permission, truncate_text};
use crate::host::McpToolDescriptor;

/// One selectable MCP tool in the interactive picker.
#[derive(Clone, Debug)]
pub(super) struct PickerItem {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) enabled: bool,
    pub(super) permission: Permission,
    pub(super) suggested: Permission,
    pub(super) stale: bool,
}

pub(super) fn build_picker_items(
    descriptors: &[McpToolDescriptor],
    existing: &BTreeMap<String, Permission>,
    default_enable_read: bool,
) -> Vec<PickerItem> {
    let mut items = Vec::new();
    let mut seen_remote = BTreeSet::new();
    for tool in descriptors {
        let name = tool.name.clone();
        if name == "help" {
            continue;
        }
        seen_remote.insert(name.clone());
        let suggested = suggest_permission(&name, tool.read_only_hint, tool.destructive_hint);
        let (enabled, permission) = match existing.get(&name) {
            Some(&perm) => (true, perm),
            None => (
                default_enable_read && suggested == Permission::Read,
                suggested,
            ),
        };
        items.push(PickerItem {
            name,
            description: first_line(tool.description.as_deref().unwrap_or_default()).to_owned(),
            enabled,
            permission,
            suggested,
            stale: false,
        });
    }
    for (name, &perm) in existing {
        if !seen_remote.contains(name) {
            items.push(PickerItem {
                name: name.clone(),
                description: "(not present on remote MCP server)".to_owned(),
                enabled: true,
                permission: perm,
                suggested: perm,
                stale: true,
            });
        }
    }
    items.sort_by(|a, b| a.stale.cmp(&b.stale).then_with(|| a.name.cmp(&b.name)));
    items
}

struct RawModeGuard;

impl RawModeGuard {
    fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
    }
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

/// Returns whether stdin and stderr are attached to an interactive terminal.
pub(super) fn is_interactive_tty() -> bool {
    io::stdin().is_terminal()
        && io::stderr().is_terminal()
        && std::env::var("TERM").ok().as_deref() != Some("dumb")
}

/// Prompts for a secret (token or API key) on a TTY with masked `*` echo.
pub(super) fn read_secret_prompt(prompt: &str) -> Result<String, CliError> {
    if !is_interactive_tty() {
        return Err(usage_error(
            "cannot prompt for secret without a terminal; pass --token or --token-stdin",
        ));
    }
    let mut stderr = io::stderr();
    write!(stderr, "{prompt}")?;
    stderr.flush()?;
    let _guard = RawModeGuard::enter()?;
    let mut value = String::new();
    loop {
        if let Event::Key(KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            ..
        }) = event::read()?
        {
            match code {
                KeyCode::Enter => {
                    write!(stderr, "\r\n")?;
                    stderr.flush()?;
                    break;
                }
                KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => {
                    write!(stderr, "\r\n")?;
                    stderr.flush()?;
                    return Err(usage_error("cancelled"));
                }
                KeyCode::Esc => {
                    write!(stderr, "\r\n")?;
                    stderr.flush()?;
                    return Err(usage_error("cancelled"));
                }
                KeyCode::Backspace => {
                    if value.pop().is_some() {
                        write!(stderr, "\x08 \x08")?;
                        stderr.flush()?;
                    }
                }
                KeyCode::Char(ch)
                    if !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    value.push(ch);
                    write!(stderr, "*")?;
                    stderr.flush()?;
                }
                _ => {}
            }
        }
    }
    let trimmed = value.trim().to_owned();
    if trimmed.is_empty() {
        return Err(usage_error("secret must not be empty"));
    }
    Ok(trimmed)
}

/// Simple interactive yes/no prompt on stderr.
pub(super) fn prompt_yes_no(prompt: &str, default_yes: bool) -> Result<bool, CliError> {
    if !is_interactive_tty() {
        return Ok(default_yes);
    }
    let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
    let mut stderr = io::stderr();
    write!(stderr, "{prompt} {hint}: ")?;
    stderr.flush()?;
    let mut line = String::new();
    if io::stdin().read_line(&mut line)? == 0 {
        return Ok(false);
    }
    let answer = line.trim().to_ascii_lowercase();
    match answer.as_str() {
        "" => Ok(default_yes),
        "y" | "yes" => Ok(true),
        "n" | "no" => Ok(false),
        _ => Ok(default_yes),
    }
}

/// Applies a read-only, read+write, or all-tools preset to `items`.
pub(super) fn apply_preset(items: &mut [PickerItem], preset: ToolPreset) {
    for item in items.iter_mut() {
        if item.stale {
            item.enabled = false;
            continue;
        }
        item.permission = item.suggested;
        item.enabled = match preset {
            ToolPreset::ReadOnly => item.suggested == Permission::Read,
            ToolPreset::ReadWrite => {
                matches!(item.suggested, Permission::Read | Permission::Write)
            }
            ToolPreset::All => true,
        };
    }
}

/// Quick preset modes for selecting discovered MCP tools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ToolPreset {
    ReadOnly,
    ReadWrite,
    All,
}

/// Runs the preset prompt (optional) followed by the interactive `crossterm`
/// tool/permission picker. Returns `Ok(true)` if the user confirmed, `Ok(false)` if cancelled.
pub(super) fn run_tool_picker(
    title: &str,
    items: &mut [PickerItem],
    offer_preset: bool,
) -> Result<bool, CliError> {
    if !is_interactive_tty() {
        return Err(usage_error(
            "interactive picker requires a terminal; pass --read-only, --read-write, --all, or --allow",
        ));
    }
    if offer_preset && !items.is_empty() {
        let read_count = items
            .iter()
            .filter(|i| !i.stale && i.suggested == Permission::Read)
            .count();
        let rw_count = items
            .iter()
            .filter(|i| !i.stale && matches!(i.suggested, Permission::Read | Permission::Write))
            .count();
        let total = items.iter().filter(|i| !i.stale).count();
        let mut stderr = io::stderr();
        writeln!(stderr, "\n{title} — {total} tool(s) discovered")?;
        if read_count > 0 {
            writeln!(stderr, "  [r] Read-only ({read_count} tools)")?;
        }
        if rw_count > 0 {
            writeln!(stderr, "  [w] Read + Write ({rw_count} tools)")?;
        }
        writeln!(stderr, "  [a] All ({total} tools)")?;
        writeln!(stderr, "  [p] Pick individually")?;
        let default_key = if read_count > 0 { "r" } else { "p" };
        write!(stderr, "Select preset [r/w/a/p] (default: {default_key}): ")?;
        stderr.flush()?;
        let mut line = String::new();
        if io::stdin().read_line(&mut line)? == 0 {
            return Ok(false);
        }
        let choice = line.trim().to_ascii_lowercase();
        let choice = if choice.is_empty() {
            default_key
        } else {
            choice.as_str()
        };
        match choice {
            "r" | "read" if read_count > 0 => {
                apply_preset(items, ToolPreset::ReadOnly);
                return Ok(true);
            }
            "w" | "rw" | "write" if rw_count > 0 => {
                apply_preset(items, ToolPreset::ReadWrite);
                return Ok(true);
            }
            "a" | "all" => {
                apply_preset(items, ToolPreset::All);
                return Ok(true);
            }
            "q" | "quit" | "cancel" => return Ok(false),
            _ => {}
        }
    }

    run_interactive_list(title, items)
}

fn cycle_permission(permission: Permission) -> Permission {
    match permission {
        Permission::Read => Permission::Write,
        Permission::Write => Permission::Sensitive,
        Permission::Sensitive => Permission::Destructive,
        Permission::Destructive => Permission::Read,
    }
}

fn run_interactive_list(title: &str, items: &mut [PickerItem]) -> Result<bool, CliError> {
    let _guard = AltScreenGuard::enter()?;
    let mut cursor_pos: usize = 0;
    let mut scroll_offset: usize = 0;
    let mut filter = String::new();
    let mut filtering = false;
    let mut notice: Option<String> = None;

    loop {
        let visible: Vec<usize> = items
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

        let (cols, rows) = terminal::size().unwrap_or((100, 24));
        let width = usize::from(cols.max(40));
        let reserved = if notice.is_some() { 7 } else { 6 };
        let list_height = usize::from(rows).saturating_sub(reserved).max(3);
        if cursor_pos < scroll_offset {
            scroll_offset = cursor_pos;
        } else if cursor_pos >= scroll_offset + list_height {
            scroll_offset = cursor_pos + 1 - list_height;
        }

        render_picker(
            title,
            items,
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
                        items[idx].enabled = !items[idx].enabled;
                    }
                }
                KeyCode::Char('p') => {
                    if let Some(&idx) = visible.get(cursor_pos) {
                        items[idx].permission = cycle_permission(items[idx].permission);
                        items[idx].enabled = true;
                    }
                }
                KeyCode::Char('a') => {
                    for &idx in &visible {
                        if !items[idx].stale {
                            items[idx].enabled = true;
                        }
                    }
                }
                KeyCode::Char('n') => {
                    for &idx in &visible {
                        items[idx].enabled = false;
                    }
                }
                KeyCode::Char('r') => {
                    for &idx in &visible {
                        if !items[idx].stale && items[idx].suggested == Permission::Read {
                            items[idx].enabled = true;
                            items[idx].permission = Permission::Read;
                        } else {
                            items[idx].enabled = false;
                        }
                    }
                }
                KeyCode::Char('/') => {
                    filtering = true;
                }
                KeyCode::Enter => {
                    if items.iter().any(|item| item.enabled) {
                        return Ok(true);
                    }
                    notice = Some("Select at least one tool (or press q to cancel)".to_owned());
                }
                _ => {}
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_picker(
    title: &str,
    items: &[PickerItem],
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
        write!(stderr, "  (no tools match filter)\r\n")?;
    } else {
        let end = (scroll_offset + list_height).min(visible.len());
        for (row_idx, &item_idx) in visible[scroll_offset..end].iter().enumerate() {
            let abs_pos = scroll_offset + row_idx;
            let item = &items[item_idx];
            let pointer = if abs_pos == cursor_pos { ">" } else { " " };
            let mark = if item.enabled { "x" } else { " " };
            let perm_label = if item.stale {
                "missing"
            } else {
                item.permission.name()
            };
            let perm_color = if item.stale {
                Color::Red
            } else {
                match item.permission {
                    Permission::Read => Color::Cyan,
                    Permission::Write => Color::Yellow,
                    Permission::Sensitive => Color::Magenta,
                    Permission::Destructive => Color::Red,
                }
            };
            let prefix_len = 2 + 4 + name_width + 2 + 12 + 2;
            let desc_budget = width.saturating_sub(prefix_len);
            let desc = truncate_text(&item.description, desc_budget);
            let name_display = truncate_text(&item.name, name_width);

            write!(stderr, "{pointer} [{mark}] {name_display:<name_width$}  ")?;
            execute!(stderr, SetForegroundColor(perm_color))?;
            write!(stderr, "{perm_label:<11}")?;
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
    write!(
        stderr,
        "↑/↓ move · space toggle · p perm · r read-only · a all · n none · / filter · enter save · q cancel"
    )?;
    stderr.flush()
}
