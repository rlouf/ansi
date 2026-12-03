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
fn file_entries_report_read_only_mode_and_exact_size() {
    let mut tree = Tree::new();
    tree.add_actor("a", "help\n").unwrap();
    let doc: Arc<[u8]> = Arc::from(b"skill body\n".as_slice());
    tree.mount("a", "doc", Entry::File(Arc::clone(&doc)))
        .unwrap();
    let actor = tree.walk(0, "a").unwrap();
    let node = tree.walk(actor, "doc").unwrap();
    let stat = tree.stat(node);
    assert_eq!(stat.mode, 0o100444);
    assert_eq!(stat.size, doc.len() as u64);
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
    fs.rwrite(Arc::clone(&fid), 0, Data(request.as_bytes().to_vec()))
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

#[tokio::test]
async fn mutable_files_and_directories_support_create_write_fsync_mkdir_and_unlink() {
    struct MemFile {
        bytes: Arc<Mutex<Vec<u8>>>,
        mode: Arc<Mutex<u32>>,
    }
    impl MutableFile for MemFile {
        fn read(&self) -> io::Result<Vec<u8>> {
            Ok(self.bytes.lock().unwrap().clone())
        }
        fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
            *self.bytes.lock().unwrap() = bytes.to_vec();
            Ok(())
        }
        fn mode(&self) -> u32 {
            *self.mode.lock().unwrap()
        }
        fn set_mode(&self, mode: u32) -> io::Result<()> {
            *self.mode.lock().unwrap() = mode;
            Ok(())
        }
    }

    #[derive(Default)]
    struct MemDir {
        files: Mutex<BTreeMap<String, Arc<MemFile>>>,
        dirs: Mutex<BTreeMap<String, Arc<MemDir>>>,
    }
    impl Listing for MemDir {
        fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
            let mut out = Vec::new();
            for (k, v) in self.files.lock().unwrap().iter() {
                out.push((
                    k.clone(),
                    Entry::MutableFile(Arc::clone(v) as Arc<dyn MutableFile>),
                ));
            }
            for (k, v) in self.dirs.lock().unwrap().iter() {
                out.push((
                    k.clone(),
                    Entry::MutableDirectory(Arc::clone(v) as Arc<dyn MutableDirectory>),
                ));
            }
            Ok(out)
        }
        fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
            if let Some(f) = self.files.lock().unwrap().get(name) {
                return Ok(Some(Entry::MutableFile(
                    Arc::clone(f) as Arc<dyn MutableFile>
                )));
            }
            if let Some(d) = self.dirs.lock().unwrap().get(name) {
                return Ok(Some(Entry::MutableDirectory(
                    Arc::clone(d) as Arc<dyn MutableDirectory>
                )));
            }
            Ok(None)
        }
    }
    impl MutableDirectory for MemDir {
        fn create_file(&self, name: &str, mode: u32) -> io::Result<Arc<dyn MutableFile>> {
            let file = Arc::new(MemFile {
                bytes: Arc::new(Mutex::new(Vec::new())),
                mode: Arc::new(Mutex::new(mode)),
            });
            self.files
                .lock()
                .unwrap()
                .insert(name.to_owned(), Arc::clone(&file));
            Ok(file)
        }
        fn create_dir(&self, name: &str) -> io::Result<Arc<dyn MutableDirectory>> {
            let sub = Arc::new(MemDir::default());
            self.dirs
                .lock()
                .unwrap()
                .insert(name.to_owned(), Arc::clone(&sub));
            Ok(sub)
        }
        fn unlink(&self, name: &str, is_dir: bool) -> io::Result<()> {
            if is_dir {
                self.dirs
                    .lock()
                    .unwrap()
                    .remove(name)
                    .map(|_| ())
                    .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
            } else {
                self.files
                    .lock()
                    .unwrap()
                    .remove(name)
                    .map(|_| ())
                    .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
            }
        }
    }

    let mut tree = Tree::new();
    tree.add_actor("a", "help\n").unwrap();
    let dir = Arc::new(MemDir::default());
    tree.mount(
        "a",
        "work",
        Entry::MutableDirectory(Arc::clone(&dir) as Arc<dyn MutableDirectory>),
    )
    .unwrap();
    let fs = ActorFilesystem {
        tree: Arc::new(Mutex::new(tree)),
        admissions: Arc::new(tokio::sync::Semaphore::new(4)),
        resolver: None,
    };

    let root = Handle::default();
    let work = Arc::new(Handle::default());
    fs.rwalk(&root, &work, &["a".into(), "work".into()])
        .await
        .unwrap();

    // Create file via TlCreate, write in two chunks, fsync, clunk.
    let created = Arc::new(Handle::default());
    fs.rwalk(&work, &created, &[]).await.unwrap();
    fs.rlcreate(Arc::clone(&created), "note.txt".into(), 2, 0o644)
        .await
        .unwrap();
    fs.rwrite(Arc::clone(&created), 0, Data(b"hello ".to_vec()))
        .await
        .unwrap();
    fs.rwrite(Arc::clone(&created), 6, Data(b"plan9\n".to_vec()))
        .await
        .unwrap();
    fs.rfsync(Arc::clone(&created)).await.unwrap();
    fs.rclunk(created).await.unwrap();

    // Read back via fresh walk.
    let reader = Arc::new(Handle::default());
    fs.rwalk(&work, &reader, &["note.txt".into()])
        .await
        .unwrap();
    fs.rlopen(&reader, 0).await.unwrap();
    match fs.rread(&reader, 0, 64).await.unwrap() {
        FCall::RRead { data } => assert_eq!(data.0, b"hello plan9\n"),
        _ => panic!("expected RRead"),
    }

    // Create subdir and unlink both file and dir.
    fs.rmkdir(Arc::clone(&work), "sub".into()).await.unwrap();
    assert!(dir.dirs.lock().unwrap().contains_key("sub"));
    fs.runlinkat(Arc::clone(&work), "note.txt".into(), 0)
        .await
        .unwrap();
    fs.runlinkat(Arc::clone(&work), "sub".into(), 0x200)
        .await
        .unwrap();
    assert!(dir.files.lock().unwrap().is_empty());
    assert!(dir.dirs.lock().unwrap().is_empty());
}
