//! Exhaustive check that a walk never leaves the actor it starts in.
//!
//! A guest reaches its own actor by name and must never reach another
//! actor's files, the root's listing, or the host's mounts from there. A
//! walk is a sequence of single steps, so it suffices that one step from any
//! node inside an actor lands inside that actor; walks of every length then
//! follow by induction. One step from a directory is `.`, `..`, or one of
//! its children, so the test checks exactly those, on every node of every
//! tree built from two actors, an alias, a host mount, and up to two further
//! directories inserted in every possible place under every name that could
//! shadow an existing one.

use std::collections::BTreeMap;

use super::{Content, Tree};

const NAMES: [&str; 8] = [
    "alpha", "beta", "token", "host", "help", "tools", "skills", "extra",
];

fn base() -> Tree {
    let mut tree = Tree::new();
    tree.add_actor("alpha", "").unwrap();
    tree.add_actor("beta", "").unwrap();
    tree.link_actor("token", "beta").unwrap();
    let host = tree.insert(0, "host", Content::Directory(BTreeMap::new()));
    tree.host_mounts.insert(host);
    tree
}

fn build(inserts: &[(usize, &str)]) -> Tree {
    let mut tree = base();
    for (parent, name) in inserts {
        tree.insert(*parent, name, Content::Directory(BTreeMap::new()));
    }
    tree
}

fn children(tree: &Tree, node: usize) -> Vec<usize> {
    match &tree.node(node).content {
        Content::Directory(children) | Content::Listing { children, .. } => {
            children.values().copied().collect()
        }
        _not_a_directory => Vec::new(),
    }
}

/// Every tree reachable from `base` by up to `depth` further directories.
fn every_tree(depth: usize) -> Vec<Tree> {
    let mut trees = vec![base()];
    let mut layer = vec![Vec::new()];
    for _insert in 0..depth {
        let mut next = Vec::new();
        for inserts in &layer {
            let tree = build(inserts);
            for (parent, slot) in tree.nodes.iter().enumerate() {
                let Some(node) = slot else { continue };
                if !matches!(node.content, Content::Directory(_)) {
                    continue;
                }
                for name in NAMES {
                    let mut longer: Vec<(usize, &str)> = inserts.clone();
                    longer.push((parent, name));
                    trees.push(build(&longer));
                    next.push(longer);
                }
            }
        }
        layer = next;
    }
    trees
}

#[test]
fn one_step_never_leaves_an_actor() {
    for tree in every_tree(2) {
        for (node, slot) in tree.nodes.iter().enumerate() {
            let Some(entry) = slot else { continue };
            let Some(actor) = entry.actor else { continue };
            let mut steps = vec![tree.walk(node, "."), tree.walk(node, "..")];
            steps.extend(children(&tree, node).into_iter().map(Ok));
            for next in steps.into_iter().flatten() {
                assert_eq!(tree.node(next).actor, Some(actor), "from node {node}");
                assert_ne!(next, 0);
                assert!(!tree.host_mounts.contains(&next));
            }
        }
    }
}

#[test]
fn only_an_actors_own_directory_names_it() {
    for tree in every_tree(2) {
        for (node, slot) in tree.nodes.iter().enumerate().skip(1) {
            let Some(entry) = slot else { continue };
            assert!(tree.node(entry.parent).qid_path < entry.qid_path);
            if entry.actor != Some(node) {
                assert_eq!(entry.actor, tree.node(entry.parent).actor);
            }
        }
    }
}

#[test]
fn detached_descendant_cannot_walk_dotdot_into_reclaimed_or_reused_parent_slot() {
    let mut tree = Tree::new();
    tree.add_actor("a", "").unwrap();
    tree.add_actor("b", "").unwrap();
    let actor_a = tree.walk(0, "a").unwrap();
    let dir_a = tree.insert(actor_a, "dir", Content::Directory(BTreeMap::new()));
    let sub_a = tree.insert(dir_a, "sub", Content::Directory(BTreeMap::new()));
    tree.retain(sub_a);

    // Detach parent while child still has an active ref; parent slot is reclaimed.
    tree.detach_subtree(dir_a);
    assert!(tree.nodes[dir_a].is_none());
    assert_eq!(tree.node(sub_a).parent, sub_a);
    assert!(tree.walk(sub_a, "..").is_err());

    // Allocate a node under actor B reusing dir_a's freed slot.
    let actor_b = tree.walk(0, "b").unwrap();
    let reused = tree.insert(actor_b, "secret", Content::Directory(BTreeMap::new()));
    assert_eq!(reused, dir_a);

    // Walking ".." or applying lookups on detached sub_a must still fail with ENOENT.
    assert!(tree.walk(sub_a, "..").is_err());
    assert!(tree.apply_lookup(sub_a, "x", None).is_err());
    assert!(tree.apply_listing_entries(sub_a, Vec::new()).is_err());
    assert!(
        tree.upsert_mutable_child(sub_a, "x", Content::Directory(BTreeMap::new()))
            .is_err()
    );

    tree.release(sub_a);
    assert!(tree.nodes[sub_a].is_none());
    assert!(tree.nodes[reused].is_some());
}
