//! Local per-plugin tool metadata cache (`~/.ansi/cache/plugins/<name>.json`)
//! and MCP annotation -> permission heuristics.
//!
//! Storing discovered tool descriptions under `~/.ansi/cache/plugins/` keeps
//! both `~/.ansi/plugins/` and project-scoped `<workspace>/plugins/` clean of
//! runtime cache artifacts while making `ansi plugins show` instant offline.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use ansi_plugin::Permission;
use serde::{Deserialize, Serialize};

use ansi_frontend::McpToolDescriptor;

/// Cached metadata for a single MCP tool.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CachedToolMeta {
    #[serde(default)]
    pub(super) description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) destructive_hint: Option<bool>,
}

/// Cached remote tool catalogue for one plugin.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PluginToolCache {
    #[serde(default)]
    pub(super) tools: BTreeMap<String, CachedToolMeta>,
}

fn cache_path(plugin_name: &str) -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(
        PathBuf::from(home)
            .join(".ansi")
            .join("cache")
            .join("plugins")
            .join(format!("{plugin_name}.json")),
    )
}

/// Loads cached tool metadata for `plugin_name`, returning an empty cache on miss or error.
pub(super) fn load_tool_cache(plugin_name: &str) -> PluginToolCache {
    let Some(path) = cache_path(plugin_name) else {
        return PluginToolCache::default();
    };
    let Ok(bytes) = fs::read(path) else {
        return PluginToolCache::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

/// Builds and persists discovered MCP tool metadata for `plugin_name` (best-effort),
/// returning the in-memory cache so callers do not need to re-read disk.
pub(super) fn save_tool_cache(
    plugin_name: &str,
    descriptors: &[McpToolDescriptor],
) -> PluginToolCache {
    let mut cache = PluginToolCache::default();
    for tool in descriptors {
        cache.tools.insert(
            tool.name.clone(),
            CachedToolMeta {
                description: tool.description.as_deref().unwrap_or_default().to_owned(),
                read_only_hint: tool.read_only_hint,
                destructive_hint: tool.destructive_hint,
            },
        );
    }
    if let Some(path) = cache_path(plugin_name)
        && let Some(parent) = path.parent()
        && fs::create_dir_all(parent).is_ok()
        && let Ok(bytes) = serde_json::to_vec_pretty(&cache)
    {
        let tmp = parent.join(format!(".{plugin_name}.json.tmp"));
        if fs::write(&tmp, bytes).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
    cache
}

/// Removes any cached tool metadata for `plugin_name` (best-effort).
pub(super) fn remove_tool_cache(plugin_name: &str) {
    if let Some(path) = cache_path(plugin_name) {
        let _ = fs::remove_file(path);
    }
}

/// Extracts the first non-empty line of a multi-line description for compact table display.
pub(super) fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

/// Truncates `text` to at most `max_chars` characters, appending `…` when clipped.
pub(super) fn truncate_text(text: &str, max_chars: usize) -> String {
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

/// Suggests an ANSI permission class for a remote MCP tool from its MCP
/// `ToolAnnotations`, falling back to conservative name heuristics when
/// annotations are absent.
pub(super) fn suggest_permission(
    tool_name: &str,
    read_only_hint: Option<bool>,
    destructive_hint: Option<bool>,
) -> Permission {
    if read_only_hint == Some(true) {
        return Permission::Read;
    }
    if read_only_hint == Some(false) {
        if destructive_hint == Some(true) {
            return Permission::Destructive;
        }
        return Permission::Write;
    }
    if destructive_hint == Some(true) {
        return Permission::Destructive;
    }

    let lower = tool_name.to_ascii_lowercase();
    let read_prefixes = [
        "list_",
        "get_",
        "read_",
        "search_",
        "find_",
        "query_",
        "fetch_",
        "describe_",
        "show_",
        "inspect_",
        "check_",
        "count_",
        "lookup_",
        "view_",
        "download_",
        "export_",
    ];
    let read_exact = ["whoami", "ping", "status", "health", "version", "info"];
    if read_exact.contains(&lower.as_str())
        || read_prefixes.iter().any(|prefix| lower.starts_with(prefix))
    {
        return Permission::Read;
    }

    let destructive_prefixes = [
        "delete_", "remove_", "destroy_", "drop_", "purge_", "revoke_", "erase_", "wipe_",
    ];
    if destructive_prefixes
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return Permission::Destructive;
    }

    let sensitive_prefixes = [
        "send_",
        "email_",
        "publish_",
        "share_",
        "reply_",
        "post_message",
        "notify_",
        "invite_",
    ];
    if sensitive_prefixes
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return Permission::Sensitive;
    }

    Permission::Write
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggest_permission_honors_annotations_before_name_heuristics() {
        // Explicit readOnlyHint wins even if the name looks like a write/delete.
        assert_eq!(
            suggest_permission("delete_preview", Some(true), Some(true)),
            Permission::Read
        );
        // Explicit non-read + destructive hint maps to Destructive.
        assert_eq!(
            suggest_permission("run_cleanup", Some(false), Some(true)),
            Permission::Destructive
        );
        // Explicit non-read without destructive hint maps to Write.
        assert_eq!(
            suggest_permission("get_and_mutate", Some(false), Some(false)),
            Permission::Write
        );
    }

    #[test]
    fn suggest_permission_falls_back_to_name_prefixes() {
        assert_eq!(
            suggest_permission("list_issues", None, None),
            Permission::Read
        );
        assert_eq!(suggest_permission("whoami", None, None), Permission::Read);
        assert_eq!(
            suggest_permission("delete_issue", None, None),
            Permission::Destructive
        );
        assert_eq!(
            suggest_permission("send_email", None, None),
            Permission::Sensitive
        );
        assert_eq!(
            suggest_permission("create_issue", None, None),
            Permission::Write
        );
    }

    #[test]
    fn first_line_skips_leading_blank_lines() {
        assert_eq!(
            first_line("\n  \n  First real line.  \nSecond line."),
            "First real line."
        );
        assert_eq!(first_line("   \n\t "), "");
    }
}
