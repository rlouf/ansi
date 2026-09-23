//! Kani proof that a walk never leaves the actor it starts in.
//!
//! A guest reaches its own actor by name and must never reach another
//! actor's files, the root's listing, or the host's mounts from there. The
//! tree enforces this in two places: `insert` gives every node its parent's
//! actor, and `walk` turns `..` at an actor's own directory into a stay.
//! The harness builds a tree with two actors, an alias, a host mount, and
//! arbitrary further directories anywhere below, then walks arbitrary names
//! from the first actor.

use std::collections::BTreeMap;

use super::{Content, Tree};

const NAMES: [&str; 9] = [
    ".", "..", "alpha", "beta", "token", "host", "help", "tools", "extra",
];
const INSERTS: usize = 2;
const STEPS: usize = 4;

fn any_name() -> &'static str {
    let index: usize = kani::any();
    kani::assume(index < NAMES.len());
    NAMES[index]
}

fn is_directory(tree: &Tree, node: usize) -> bool {
    matches!(
        tree.nodes[node].content,
        Content::Directory(_) | Content::Listing { .. }
    )
}

#[kani::proof]
#[kani::unwind(24)]
fn walks_stay_inside_their_actor() {
    let mut tree = Tree::new();
    tree.add_actor("alpha", "").unwrap();
    tree.add_actor("beta", "").unwrap();
    tree.link_actor("token", "beta").unwrap();
    let host = tree.insert(0, "host", Content::Directory(BTreeMap::new()));
    tree.host_mounts.insert(host);
    for _insert in 0..INSERTS {
        let parent: usize = kani::any();
        kani::assume(parent < tree.nodes.len() && is_directory(&tree, parent));
        tree.insert(parent, any_name(), Content::Directory(BTreeMap::new()));
    }

    // Every node below the root belongs to its parent's actor, unless it is
    // an actor's own directory.
    for (node, entry) in tree.nodes.iter().enumerate().skip(1) {
        assert!(entry.parent < node);
        if entry.actor != Some(node) {
            assert_eq!(entry.actor, tree.nodes[entry.parent].actor);
        }
    }

    let alpha = tree.walk(0, "alpha").unwrap();
    let mut node = alpha;
    for _step in 0..STEPS {
        if let Ok(next) = tree.walk(node, any_name()) {
            node = next;
        }
        assert_eq!(tree.nodes[node].actor, Some(alpha));
        assert_ne!(node, 0);
        assert!(!tree.host_mounts.contains(&node));
    }
}
