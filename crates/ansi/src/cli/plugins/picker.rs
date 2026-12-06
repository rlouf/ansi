//! Interactive prompts and MCP tool/permission picker adapter for
//! `ansi plugins add`, `configure`, and `connect`.
//!
//! All terminal control and raw-mode rendering lives in [`crate::ui::terminal`];
//! this module owns only the MCP tool/permission domain mapping and presets.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write as _};

use ansi_plugin::Permission;

use super::super::{CliError, usage_error};
use super::cache::{first_line, suggest_permission};
use crate::ui::terminal::{
    self, BadgeTone, ChecklistCommand, ChecklistRow, PromptOutcome, run_checklist,
};
use ansi_frontend::McpToolDescriptor;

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

/// Returns whether stdin and stderr are attached to an interactive terminal.
pub(super) fn is_interactive_tty() -> bool {
    terminal::is_interactive_tty()
}

/// Prompts for a secret (token or API key) on a TTY with masked echo.
pub(super) fn read_secret_prompt(prompt: &str) -> Result<String, CliError> {
    if !is_interactive_tty() {
        return Err(usage_error(
            "cannot prompt for secret without a terminal; pass --token or --token-stdin",
        ));
    }
    let label = prompt.trim_end().trim_end_matches(':');
    let value = match terminal::prompt_secret(label)? {
        PromptOutcome::Value(value) => value,
        PromptOutcome::Cancelled => return Err(usage_error("cancelled")),
    };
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
    match terminal::prompt_confirm(prompt, default_yes)? {
        PromptOutcome::Value(answer) => Ok(answer),
        PromptOutcome::Cancelled => Ok(false),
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

/// Runs the preset prompt (optional) followed by the interactive tool/permission
/// picker. Returns `Ok(true)` if the user confirmed, `Ok(false)` if cancelled.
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

    let confirmed = run_checklist(
        title,
        "↑/↓ move · space toggle · p perm · r read-only · a all · n none · / filter · enter save · q cancel",
        "Select at least one tool (or press q to cancel)",
        items,
        picker_row,
        apply_command,
    )?;
    Ok(confirmed)
}

fn cycle_permission(permission: Permission) -> Permission {
    match permission {
        Permission::Read => Permission::Write,
        Permission::Write => Permission::Sensitive,
        Permission::Sensitive => Permission::Destructive,
        Permission::Destructive => Permission::Read,
    }
}

fn picker_row(item: &PickerItem) -> ChecklistRow {
    let (badge, badge_tone) = if item.stale {
        ("missing", BadgeTone::Red)
    } else {
        let tone = match item.permission {
            Permission::Read => BadgeTone::Cyan,
            Permission::Write => BadgeTone::Yellow,
            Permission::Sensitive => BadgeTone::Magenta,
            Permission::Destructive => BadgeTone::Red,
        };
        (item.permission.name(), tone)
    };
    ChecklistRow {
        name: item.name.clone(),
        description: item.description.clone(),
        enabled: item.enabled,
        badge: badge.to_owned(),
        badge_tone,
        stale: item.stale,
    }
}

fn apply_command(items: &mut [PickerItem], visible: &[usize], command: ChecklistCommand) {
    match command {
        ChecklistCommand::Toggle(idx) => {
            items[idx].enabled = !items[idx].enabled;
        }
        ChecklistCommand::Cycle(idx) => {
            items[idx].permission = cycle_permission(items[idx].permission);
            items[idx].enabled = true;
        }
        ChecklistCommand::SelectAll => {
            for &idx in visible {
                if !items[idx].stale {
                    items[idx].enabled = true;
                }
            }
        }
        ChecklistCommand::SelectNone => {
            for &idx in visible {
                items[idx].enabled = false;
            }
        }
        ChecklistCommand::SelectReadOnly => {
            for &idx in visible {
                if !items[idx].stale && items[idx].suggested == Permission::Read {
                    items[idx].enabled = true;
                    items[idx].permission = Permission::Read;
                } else {
                    items[idx].enabled = false;
                }
            }
        }
    }
}
