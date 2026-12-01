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

#[tokio::test]
async fn writable_control_anchors_reply_reads_at_first_nonzero_offset() {
    struct EchoShort;
    impl Control for EchoShort {
        fn write(&self, _line: &[u8]) -> io::Result<Vec<u8>> {
            Ok(b"{\"ok\":true}\n".to_vec())
        }
    }

    let mut tree = Tree::new();
    tree.add_actor("a", "help\n").unwrap();
    tree.mount("a", "ctl", Entry::Control(Arc::new(EchoShort)))
        .unwrap();
    let actor = tree.walk(0, "a").unwrap();
    let node = tree.walk(actor, "ctl").unwrap();

    let fs = ActorFilesystem {
        tree: Arc::new(Mutex::new(tree)),
        admissions: Arc::new(tokio::sync::Semaphore::new(4)),
        resolver: None,
    };
    let fid = Arc::new(Handle::default());
    fid.state.lock().unwrap().node = node;
    fs.rlopen(&fid, 2).await.unwrap();

    // Write a request much longer than the 12-byte reply (simulating Linux v9fs
    // advancing the fd offset to `request.len()` before reading back on `exec 3<>`).
    let request = format!(
        "{{\"op\":\"compact\",\"summary\":\"{}\"}}\n",
        "x".repeat(200)
    );
    fs.rwrite(Arc::clone(&fid), Data(request.as_bytes().to_vec()))
        .await
        .unwrap();

    let base_offset = request.len() as u64;
    let first = match fs.rread(&fid, base_offset, 6).await.unwrap() {
        FCall::RRead { data } => data.0,
        other => panic!("unexpected FCall: {other:?}"),
    };
    let second = match fs.rread(&fid, base_offset + 6, 64).await.unwrap() {
        FCall::RRead { data } => data.0,
        other => panic!("unexpected FCall: {other:?}"),
    };
    let eof = match fs.rread(&fid, base_offset + 12, 64).await.unwrap() {
        FCall::RRead { data } => data.0,
        other => panic!("unexpected FCall: {other:?}"),
    };
    assert_eq!([first, second].concat(), b"{\"ok\":true}\n");
    assert!(eof.is_empty());
}
