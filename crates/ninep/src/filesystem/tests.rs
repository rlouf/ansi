//! Tests for the tree.

use super::*;

#[test]
fn actors_have_distinct_identity_and_stable_partial_reads() {
    let mut tree = Tree::new();
    tree.add_actor("a", "first\n").unwrap();
    tree.add_actor("b", "second\n").unwrap();
    let a = tree.walk(0, "a").unwrap();
    let b = tree.walk(0, "b").unwrap();
    let help = tree.walk(a, "help").unwrap();
    assert_eq!(tree.read(help, 2, 2).unwrap().0, b"rs");
    assert_eq!(tree.read(help, 2, 2).unwrap().0, b"rs");
    assert!(tree.read(help, u64::MAX, 10).unwrap().0.is_empty());
    assert_eq!(
        tree.read(tree.walk(b, "self").unwrap(), 0, 10).unwrap().0,
        b"b\n"
    );
    assert!(tree.add_actor("a", "replacement").is_err());
    assert!(tree.add_actor("../escape", "bad").is_err());
    assert!(tree.walk(help, "..").is_err());
}

#[test]
fn executable_entries_report_read_execute_mode_and_exact_size() {
    let mut tree = Tree::new();
    tree.add_actor("a", "help\n").unwrap();
    let script: Arc<[u8]> = Arc::from(b"#!/bin/sh\necho hi\n".as_slice());
    tree.mount("a", "run", Entry::Executable(Arc::clone(&script)))
        .unwrap();
    let actor = tree.walk(0, "a").unwrap();
    let node = tree.walk(actor, "run").unwrap();
    let stat = tree.stat(node);
    assert_eq!(stat.mode, 0o100555);
    assert_eq!(stat.size, script.len() as u64);
}
