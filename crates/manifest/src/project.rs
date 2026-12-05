//! Validates authored agent declarations and inter-agent mount graphs.

use std::collections::{BTreeMap, BTreeSet};

use crate::error::{ManifestError, ManifestErrorKind};
use crate::spec::{AgentSpec, MountMode};

/// Validates one authored agent declaration for unsupported extensions.
///
/// # Errors
///
/// Returns [`ManifestError`] when the agent declares unknown frontmatter
/// extension fields.
pub fn validate_agent(spec: &AgentSpec) -> Result<(), ManifestError> {
    if let Some((extension, _value)) = spec.extensions.iter().next() {
        return Err(ManifestError::new(
            ManifestErrorKind::UnknownExtension,
            Some(&spec.slug),
            Some(extension),
            format!("unknown authored extension {extension:?}"),
        ));
    }
    Ok(())
}

/// Validates that every `mounts:` declaration targets a declared agent and that
/// read-write mounts across agents form an acyclic graph.
///
/// # Errors
///
/// Returns [`ManifestError`] when a mount references an unknown agent or when
/// read-write mounts form a cycle.
pub fn validate_mount_graph(agents: &BTreeMap<String, AgentSpec>) -> Result<(), ManifestError> {
    let mut edges: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (slug, spec) in agents {
        for mount in &spec.mounts {
            if !agents.contains_key(&mount.agent) {
                return Err(ManifestError::new(
                    ManifestErrorKind::InvalidAgent,
                    Some(&spec.slug),
                    Some("mounts"),
                    format!(
                        "mount {:?} references unknown agent {:?}",
                        mount.path(),
                        mount.agent
                    ),
                ));
            }
            if mount.mode == MountMode::Rw {
                edges
                    .entry(slug.as_str())
                    .or_default()
                    .insert(mount.agent.as_str());
            }
        }
    }

    let mut state: BTreeMap<&str, u8> = BTreeMap::new();
    let mut stack: Vec<&str> = Vec::new();
    for &start in edges.keys() {
        if state.get(start).copied().unwrap_or(0) != 0 {
            continue;
        }
        check_mount_cycle(start, &edges, &mut state, &mut stack)?;
    }
    Ok(())
}

fn check_mount_cycle<'a>(
    node: &'a str,
    edges: &BTreeMap<&'a str, BTreeSet<&'a str>>,
    state: &mut BTreeMap<&'a str, u8>,
    stack: &mut Vec<&'a str>,
) -> Result<(), ManifestError> {
    state.insert(node, 1);
    stack.push(node);
    if let Some(neighbors) = edges.get(node) {
        for &next in neighbors {
            match state.get(next).copied().unwrap_or(0) {
                1 => {
                    let pos = stack.iter().position(|&n| n == next).unwrap_or(0);
                    let mut cycle: Vec<&str> = stack[pos..].to_vec();
                    cycle.push(next);
                    return Err(ManifestError::new(
                        ManifestErrorKind::InvalidAgent,
                        Some(node),
                        Some("mounts"),
                        format!("read-write mount cycle detected: {}", cycle.join(" -> ")),
                    ));
                }
                0 => check_mount_cycle(next, edges, state, stack)?,
                _ => {}
            }
        }
    }
    stack.pop();
    state.insert(node, 2);
    Ok(())
}
