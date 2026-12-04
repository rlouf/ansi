use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use rs9p::{FCall, Msg};

fn exchange(stream: &mut UnixStream, body: FCall) -> FCall {
    let mut bytes = Vec::new();
    rs9p::serialize::write_msg(&mut bytes, &Msg { tag: 1, body }).unwrap();
    stream
        .write_all(&(bytes.len() as u32 + 4).to_le_bytes())
        .unwrap();
    stream.write_all(&bytes).unwrap();
    let mut size = [0; 4];
    stream.read_exact(&mut size).unwrap();
    let mut bytes = vec![0; u32::from_le_bytes(size) as usize - 4];
    stream.read_exact(&mut bytes).unwrap();
    rs9p::serialize::read_msg(&mut bytes.as_slice())
        .unwrap()
        .body
}

#[test]
fn serves_actor_added_after_attachment_and_rejects_writes() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let path = directory.path().join("view.sock");
    let server = ansi_ninep::Server::bind(&path).unwrap();
    let mut client = UnixStream::connect(&path).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let FCall::RVersion { version, .. } = exchange(
        &mut client,
        FCall::TVersion {
            msize: 8192,
            version: "9P2000.L".into(),
        },
    ) else {
        panic!("version");
    };
    assert_eq!(version, "9P2000.L");
    let FCall::RAttach { .. } = exchange(
        &mut client,
        FCall::TAttach {
            fid: 0,
            afid: u32::MAX,
            uname: "agent".into(),
            aname: "".into(),
            n_uname: 501,
        },
    ) else {
        panic!("attach");
    };
    server.add_actor("p-42", "hello\n").unwrap();
    let FCall::RWalk { wqids } = exchange(
        &mut client,
        FCall::TWalk {
            fid: 0,
            newfid: 1,
            wnames: vec!["p-42".into(), "help".into()],
        },
    ) else {
        panic!("walk");
    };
    assert_eq!(wqids.len(), 2);
    let FCall::RlError { ecode } = exchange(&mut client, FCall::TlOpen { fid: 1, flags: 2 }) else {
        panic!("read only");
    };
    assert_eq!(ecode, rs9p::errno::EROFS as u32);
    let FCall::RlOpen { .. } = exchange(&mut client, FCall::TlOpen { fid: 1, flags: 0 }) else {
        panic!("open");
    };
    let FCall::RRead { data } = exchange(
        &mut client,
        FCall::TRead {
            fid: 1,
            offset: 1,
            count: 3,
        },
    ) else {
        panic!("read");
    };
    assert_eq!(data.0, b"ell");
    drop(client);
    drop(server);
    assert!(!path.exists());
}
use ansi_ninep::{
    ACTION_SPEC_VERSION, Action, ActionError, ActionId, ActionOutcome, ActionReply, ActionSpec,
    Entry, Invocation, Listing, action_entry,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

struct StaticDir(BTreeMap<String, Entry>);
impl Listing for StaticDir {
    fn entries(&self) -> std::io::Result<Vec<(String, Entry)>> {
        Ok(self.0.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    }
    fn lookup(&self, name: &str) -> std::io::Result<Option<Entry>> {
        Ok(self.0.get(name).cloned())
    }
}

fn mount_action(
    server: &ansi_ninep::Server,
    actor: &str,
    group: &str,
    name: &str,
    action: Arc<dyn Action>,
) {
    let mut group_dir = BTreeMap::new();
    group_dir.insert(
        name.to_owned(),
        action_entry(action, format!("/.actions/{group}/{name}")),
    );
    let mut actions = BTreeMap::new();
    actions.insert(
        group.to_owned(),
        Entry::Directory(Arc::new(StaticDir(group_dir))),
    );
    server
        .mount(
            actor,
            ".actions",
            Entry::Directory(Arc::new(StaticDir(actions))),
        )
        .unwrap();
}

#[derive(Default)]
struct Deferred {
    calls: AtomicUsize,
    invocations: Mutex<BTreeMap<String, Arc<Invocation>>>,
}
impl Action for Deferred {
    fn spec(&self) -> ActionSpec {
        ActionSpec {
            schema_version: ACTION_SPEC_VERSION,
            id: "web.search".parse().unwrap(),
            description: "Search help".into(),
            input_schema: json!({"type":"object"}),
            command_path: None,
            permission: None,
            synchronous: false,
        }
    }
    fn invoke(&self, key: Option<&str>, input: Value) -> std::io::Result<ActionOutcome> {
        let key = key.unwrap_or("default");
        let mut calls = self.invocations.lock().unwrap();
        if let Some(call) = calls.get(key) {
            return Ok(ActionOutcome::Admitted {
                invocation: Arc::clone(call),
                resource_path: None,
            });
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        let call = Arc::new(Invocation::new(key, input));
        calls.insert(key.into(), Arc::clone(&call));
        Ok(ActionOutcome::Admitted {
            invocation: call,
            resource_path: None,
        })
    }
    fn invocation(&self, id: &str) -> Option<Arc<Invocation>> {
        self.invocations.lock().unwrap().get(id).cloned()
    }
    fn invocations(&self) -> Vec<Arc<Invocation>> {
        self.invocations.lock().unwrap().values().cloned().collect()
    }
}

fn send(stream: &mut UnixStream, tag: u16, body: FCall) {
    let mut bytes = Vec::new();
    rs9p::serialize::write_msg(&mut bytes, &Msg { tag, body }).unwrap();
    stream
        .write_all(&(bytes.len() as u32 + 4).to_le_bytes())
        .unwrap();
    stream.write_all(&bytes).unwrap();
}
fn receive(stream: &mut UnixStream) -> Msg {
    let mut size = [0; 4];
    stream.read_exact(&mut size).unwrap();
    let mut bytes = vec![0; u32::from_le_bytes(size) as usize - 4];
    stream.read_exact(&mut bytes).unwrap();
    rs9p::serialize::read_msg(&mut bytes.as_slice()).unwrap()
}
fn connect(path: &std::path::Path) -> UnixStream {
    let mut stream = UnixStream::connect(path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    exchange(
        &mut stream,
        FCall::TVersion {
            msize: 8192,
            version: "9P2000.L".into(),
        },
    );
    exchange(
        &mut stream,
        FCall::TAttach {
            fid: 0,
            afid: u32::MAX,
            uname: "untrusted-name".into(),
            aname: "".into(),
            n_uname: 0,
        },
    );
    stream
}
fn open(stream: &mut UnixStream, fid: u32, path: &str, flags: u32) {
    let mut names = Vec::new();
    for name in path.split('/') {
        names.push(name.into());
    }
    let reply = exchange(
        stream,
        FCall::TWalk {
            fid: 0,
            newfid: fid,
            wnames: names.clone(),
        },
    );
    let FCall::RWalk { wqids } = reply else {
        panic!("walk: {reply:?}");
    };
    assert_eq!(wqids.len(), names.len());
    let reply = exchange(stream, FCall::TlOpen { fid, flags });
    let FCall::RlOpen { qid: _, iounit: _ } = reply else {
        panic!("{reply:?}");
    };
}
fn write(stream: &mut UnixStream, fid: u32, bytes: &[u8]) -> FCall {
    exchange(
        stream,
        FCall::TWrite {
            fid,
            offset: 0,
            data: rs9p::Data(bytes.to_vec()),
        },
    )
}
fn read(stream: &mut UnixStream, fid: u32, offset: u64) -> Vec<u8> {
    let reply = exchange(
        stream,
        FCall::TRead {
            fid,
            offset,
            count: 4096,
        },
    );
    let FCall::RRead { data } = reply else {
        panic!("read: {reply:?}");
    };
    data.0
}

#[test]
fn complete_writes_admit_and_blocked_reads_can_be_flushed_independently() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let server = ansi_ninep::Server::bind(directory.path().join("view.sock")).unwrap();
    server.add_actor("a", "Actor A\n").unwrap();
    server.add_actor("b", "Actor B\n").unwrap();
    let service = Arc::new(Deferred::default());
    mount_action(&server, "a", "web", "search", service.clone());
    let mut stream = connect(server.socket());
    open(&mut stream, 1, "a/.actions/web/search/action.json", 0);
    let spec: ActionSpec = serde_json::from_slice(&read(&mut stream, 1, 0)).unwrap();
    assert_eq!(spec.description, "Search help");
    assert_eq!(service.calls.load(Ordering::SeqCst), 0);
    open(&mut stream, 2, "a/.actions/web/search/call", 2);
    write(&mut stream, 2, b"{\"id\":\"42\",");
    assert_eq!(service.calls.load(Ordering::SeqCst), 0);
    write(&mut stream, 2, b"\"input\":{\"query\":\"9P\"}}\n");
    let reply_bytes = read(&mut stream, 2, 47);
    let reply: ActionReply = serde_json::from_slice(&reply_bytes).unwrap();
    match reply {
        ActionReply::Async { resource_path, .. } => {
            assert_eq!(resource_path, "/.actions/web/search/42");
        }
        other => panic!("expected async reply: {other:?}"),
    }
    assert_eq!(read(&mut stream, 2, 47 + reply_bytes.len() as u64), b"");
    assert_eq!(service.calls.load(Ordering::SeqCst), 1);
    open(&mut stream, 3, "a/.actions/web/search/call", 2);
    write(
        &mut stream,
        3,
        b"{\"id\":\"42\",\"input\":{\"query\":\"9P\"}}\n",
    );
    assert_eq!(service.calls.load(Ordering::SeqCst), 1);
    open(&mut stream, 4, "a/.actions/web/search/42/result", 0);
    open(&mut stream, 5, "b/help", 0);
    send(
        &mut stream,
        50,
        FCall::TRead {
            fid: 4,
            offset: 0,
            count: 4096,
        },
    );
    send(
        &mut stream,
        51,
        FCall::TRead {
            fid: 5,
            offset: 0,
            count: 4096,
        },
    );
    let response = receive(&mut stream);
    assert_eq!(response.tag, 51);
    send(&mut stream, 52, FCall::TFlush { oldtag: 50 });
    assert_eq!(receive(&mut stream).tag, 52);
    let call = Arc::clone(service.invocations.lock().unwrap().get("42").unwrap());
    assert!(!call.cancellation().load(Ordering::SeqCst));
    call.finish(json!({"ok":true}), "succeeded");
    send(
        &mut stream,
        50,
        FCall::TRead {
            fid: 4,
            offset: 0,
            count: 4096,
        },
    );
    let response = receive(&mut stream);
    assert_eq!(response.tag, 50);
    let FCall::RRead { data } = response.body else {
        panic!("result");
    };
    assert_eq!(
        serde_json::from_slice::<Value>(&data.0).unwrap(),
        json!({"ok":true})
    );
    assert!(read(&mut stream, 4, data.0.len() as u64).is_empty());
    let reply = exchange(
        &mut stream,
        FCall::TWalk {
            fid: 0,
            newfid: 8,
            wnames: vec!["a".into(), "..".into(), "b".into()],
        },
    );
    let FCall::RWalk { wqids } = reply else {
        panic!("walk");
    };
    assert_eq!(
        wqids.len(),
        2,
        "actor-root parent must not expose another actor"
    );
}

#[test]
fn incomplete_and_multiple_requests_do_not_admit_work() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let server = ansi_ninep::Server::bind(directory.path().join("view.sock")).unwrap();
    server.add_actor("a", "help").unwrap();
    let service = Arc::new(Deferred::default());
    mount_action(&server, "a", "web", "search", service.clone());
    let mut stream = connect(server.socket());
    open(&mut stream, 1, "a/.actions/web/search/call", 2);
    write(&mut stream, 1, b"{\"id\":\"lost\"");
    exchange(&mut stream, FCall::TClunk { fid: 1 });
    open(&mut stream, 2, "a/.actions/web/search/call", 2);
    let response = write(&mut stream, 2, b"{}\n{}\n");
    let FCall::RlError { ecode: _ } = response else {
        panic!("expected rejection");
    };
    assert_eq!(service.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn slow_admission_does_not_block_reads_or_flush_and_keeps_its_receipt() {
    struct Slow {
        inner: Deferred,
        entered: std::sync::mpsc::Sender<()>,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        first: std::sync::atomic::AtomicBool,
    }
    impl Action for Slow {
        fn spec(&self) -> ActionSpec {
            self.inner.spec()
        }
        fn invoke(
            &self,
            key: Option<&str>,
            input: serde_json::Value,
        ) -> std::io::Result<ActionOutcome> {
            if self.first.swap(false, Ordering::SeqCst) {
                self.entered.send(()).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
            }
            self.inner.invoke(key, input)
        }
        fn invocation(&self, id: &str) -> Option<Arc<Invocation>> {
            self.inner.invocation(id)
        }
        fn invocations(&self) -> Vec<Arc<Invocation>> {
            self.inner.invocations()
        }
    }
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let server = ansi_ninep::Server::bind(directory.path().join("view.sock")).unwrap();
    server.add_actor("a", "Actor A\n").unwrap();
    server.add_actor("b", "Actor B\n").unwrap();
    let (entered, entry) = std::sync::mpsc::channel();
    let (release, receiver) = std::sync::mpsc::channel();
    let service = Arc::new(Slow {
        inner: Deferred::default(),
        entered,
        release: std::sync::Mutex::new(receiver),
        first: std::sync::atomic::AtomicBool::new(true),
    });
    mount_action(&server, "a", "web", "search", service.clone());
    let mut stream = connect(server.socket());
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(1)))
        .unwrap();
    open(&mut stream, 1, "a/.actions/web/search/call", 2);
    open(&mut stream, 2, "b/help", 0);
    send(
        &mut stream,
        50,
        FCall::TWrite {
            fid: 1,
            offset: 0,
            data: rs9p::Data(b"{\"id\":\"slow\",\"input\":{}}\n".to_vec()),
        },
    );
    entry
        .recv_timeout(std::time::Duration::from_secs(1))
        .unwrap();
    assert_eq!(read(&mut stream, 2, 0), b"Actor B\n");
    send(&mut stream, 51, FCall::TFlush { oldtag: 50 });
    let reply = receive(&mut stream);
    assert_eq!(reply.tag, 51);
    let FCall::RFlush = reply.body else {
        panic!("flush failed");
    };
    release.send(()).unwrap();
    open(&mut stream, 3, "a/.actions/web/search/call", 2);
    write(&mut stream, 3, b"{\"id\":\"slow\",\"input\":{}}\n");
    assert_eq!(read(&mut stream, 1, 0), read(&mut stream, 3, 0));
    assert_eq!(service.inner.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn action_discovery_refreshes_on_reopen_and_accepts_dotted_tool_names() {
    struct Mutable(std::sync::atomic::AtomicBool);
    impl Action for Mutable {
        fn spec(&self) -> ActionSpec {
            let unavailable = self.0.load(Ordering::SeqCst);
            ActionSpec {
                schema_version: ACTION_SPEC_VERSION,
                id: "example.tools.search".parse().unwrap(),
                description: if unavailable {
                    "Unavailable".into()
                } else {
                    "Available".into()
                },
                input_schema: json!(!unavailable),
                command_path: None,
                permission: None,
                synchronous: false,
            }
        }
        fn invoke(&self, _key: Option<&str>, _input: Value) -> std::io::Result<ActionOutcome> {
            Ok(ActionOutcome::Refused(ActionError::validation(
                "unavailable",
                None,
            )))
        }
        fn invocation(&self, _id: &str) -> Option<Arc<Invocation>> {
            None
        }
        fn invocations(&self) -> Vec<Arc<Invocation>> {
            Vec::new()
        }
    }
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let server = ansi_ninep::Server::bind(directory.path().join("view.sock")).unwrap();
    server.add_actor("a", "help").unwrap();
    let service = Arc::new(Mutable(std::sync::atomic::AtomicBool::new(false)));
    mount_action(&server, "a", "example", "tools.search", service.clone());
    assert!(ActionId::new("example", "..").is_err());
    let mut stream = connect(server.socket());
    open(
        &mut stream,
        1,
        "a/.actions/example/tools.search/action.json",
        0,
    );
    let first: ActionSpec = serde_json::from_slice(&read(&mut stream, 1, 0)).unwrap();
    assert_eq!(first.description, "Available");
    assert_eq!(first.input_schema, json!(true));
    service.0.store(true, Ordering::SeqCst);
    open(
        &mut stream,
        2,
        "a/.actions/example/tools.search/action.json",
        0,
    );
    let second: ActionSpec = serde_json::from_slice(&read(&mut stream, 2, 0)).unwrap();
    assert_eq!(second.description, "Unavailable");
    assert_eq!(second.input_schema, json!(false));
}

/// A stream that never has anything: every read parks.
struct Silent(ansi_ninep::Wake);
struct SilentReader(ansi_ninep::Wake);
impl ansi_ninep::Stream for Silent {
    fn open(&self) -> std::io::Result<Box<dyn ansi_ninep::Reader>> {
        Ok(Box::new(SilentReader(self.0.clone())))
    }
}
impl ansi_ninep::Reader for SilentReader {
    fn read(&mut self, _offset: u64, _count: u32) -> std::io::Result<Option<Vec<u8>>> {
        Ok(None)
    }
    fn wake(&self) -> ansi_ninep::Wake {
        self.0.clone()
    }
}

#[test]
fn a_flush_cancels_a_parked_stream_read_and_the_fid_stays_usable() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let path = directory.path().join("view.sock");
    let server = ansi_ninep::Server::bind(&path).unwrap();
    server.add_actor("p-7", "hello\n").unwrap();
    server
        .mount(
            "p-7",
            "quiet",
            ansi_ninep::Entry::Stream(Arc::new(Silent(ansi_ninep::Wake::new()))),
        )
        .unwrap();
    let mut client = connect(&path);
    let FCall::RWalk { .. } = exchange(
        &mut client,
        FCall::TWalk {
            fid: 0,
            newfid: 1,
            wnames: vec!["p-7".into(), "quiet".into()],
        },
    ) else {
        panic!("walk");
    };
    let FCall::RlOpen { .. } = exchange(&mut client, FCall::TlOpen { fid: 1, flags: 0 }) else {
        panic!("open");
    };
    send(
        &mut client,
        5,
        FCall::TRead {
            fid: 1,
            offset: 0,
            count: 100,
        },
    );
    send(&mut client, 6, FCall::TFlush { oldtag: 5 });
    let reply = receive(&mut client);
    assert_eq!(
        reply.tag, 6,
        "the flush is answered, the parked read never is"
    );
    assert!(matches!(reply.body, FCall::RFlush));
    let FCall::RGetAttr { .. } = exchange(
        &mut client,
        FCall::TGetAttr {
            fid: 1,
            req_mask: rs9p::GetAttrMask::BASIC,
        },
    ) else {
        panic!("the fid survives the flush");
    };
}

/// A plain 9P2000 attach: fid, afid, uname, aname, and no numeric user.
fn plain_attach(stream: &mut UnixStream, tag: u16, aname: &str) -> Msg {
    let mut bytes = vec![104_u8];
    bytes.extend_from_slice(&tag.to_le_bytes());
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    bytes.extend_from_slice(&u32::MAX.to_le_bytes());
    for text in ["plan9", aname] {
        bytes.extend_from_slice(&(text.len() as u16).to_le_bytes());
        bytes.extend_from_slice(text.as_bytes());
    }
    stream
        .write_all(&(bytes.len() as u32 + 4).to_le_bytes())
        .unwrap();
    stream.write_all(&bytes).unwrap();
    receive(stream)
}

#[test]
fn a_plain_9p2000_client_reads_the_same_tree() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let path = directory.path().join("view.sock");
    let server = ansi_ninep::Server::bind(&path).unwrap();
    server.add_actor("p-2000", "old school\n").unwrap();
    let named = directory.path().join("named.sock");
    let _listener = server
        .serve_named(&named, Arc::new(|name: &str| Ok(name.to_owned())))
        .unwrap();

    let mut client = UnixStream::connect(&named).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let FCall::RVersion { version, .. } = exchange(
        &mut client,
        FCall::TVersion {
            msize: 8192,
            version: "9P2000".into(),
        },
    ) else {
        panic!("version");
    };
    assert_eq!(version, "9P2000", "the plain dialect is agreed to");
    let attached = plain_attach(&mut client, 1, "p-2000");
    assert!(
        matches!(attached.body, FCall::RAttach { .. }),
        "{attached:?}"
    );

    // Stat the actor itself, then its help file, in Plan 9's record.
    let FCall::RStat { stat } = exchange(&mut client, FCall::TStat { fid: 0 }) else {
        panic!("stat");
    };
    assert_ne!(stat.mode & rs9p::Dir::DMDIR, 0, "the actor is a directory");
    assert_eq!(stat.name, "p-2000");
    let FCall::RWalk { .. } = exchange(
        &mut client,
        FCall::TWalk {
            fid: 0,
            newfid: 1,
            wnames: vec!["help".into()],
        },
    ) else {
        panic!("walk");
    };
    let FCall::RStat { stat } = exchange(&mut client, FCall::TStat { fid: 1 }) else {
        panic!("stat");
    };
    assert_eq!((stat.name.as_str(), stat.length), ("help", 11));

    // Open with a mode byte, read with an offset.
    let FCall::ROpen { .. } = exchange(&mut client, FCall::TOpen { fid: 1, mode: 0 }) else {
        panic!("open");
    };
    let FCall::RRead { data } = exchange(
        &mut client,
        FCall::TRead {
            fid: 1,
            offset: 4,
            count: 100,
        },
    ) else {
        panic!("read");
    };
    assert_eq!(data.0, b"school\n");

    // A write to a read-only file is refused in words.
    let FCall::RError { ename } = exchange(&mut client, FCall::TOpen { fid: 1, mode: 1 }) else {
        panic!("a plain client hears errors as text");
    };
    assert!(ename.contains("ead-only"), "{ename}");

    // Reading the actor directory yields whole stat records.
    let FCall::ROpen { .. } = exchange(&mut client, FCall::TOpen { fid: 0, mode: 0 }) else {
        panic!("open directory");
    };
    let FCall::RRead { data } = exchange(
        &mut client,
        FCall::TRead {
            fid: 0,
            offset: 0,
            count: 8000,
        },
    ) else {
        panic!("read directory");
    };
    let mut names = Vec::new();
    let mut cursor = data.0.as_slice();
    while !cursor.is_empty() {
        let entry: rs9p::Dir = rs9p::serialize::Decodable::decode(&mut cursor).unwrap();
        names.push(entry.name);
    }
    assert_eq!(names, ["help", "self", "skills", "tools"]);
    let FCall::RRead { data } = exchange(
        &mut client,
        FCall::TRead {
            fid: 0,
            offset: data.0.len() as u64,
            count: 8000,
        },
    ) else {
        panic!("read directory end");
    };
    assert!(
        data.0.is_empty(),
        "the directory ends where the records end"
    );
    drop(client);

    // The Linux dialect on the same server is untouched.
    let mut linux = connect(&path);
    let FCall::RWalk { wqids } = exchange(
        &mut linux,
        FCall::TWalk {
            fid: 0,
            newfid: 1,
            wnames: vec!["p-2000".into(), "help".into()],
        },
    ) else {
        panic!("walk");
    };
    assert_eq!(wqids.len(), 2);
}
