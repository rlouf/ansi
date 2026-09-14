use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};

use ansi_filesystem::{Exchange, Limits, Namespace, Request, RequestId, Service};

#[derive(Default)]
struct Backend {
    inputs: Mutex<Vec<Vec<u8>>>,
    outcome: Arc<Mutex<Option<io::Result<Vec<u8>>>>>,
}

struct Observer {
    id: RequestId,
    outcome: Arc<Mutex<Option<io::Result<Vec<u8>>>>>,
}

impl Request for Observer {
    fn id(&self) -> &RequestId {
        &self.id
    }

    fn poll(&mut self) -> io::Result<Option<Arc<[u8]>>> {
        match &*self.outcome.lock().unwrap() {
            Some(Ok(bytes)) => Ok(Some(Arc::from(bytes.as_slice()))),
            Some(Err(error)) => Err(io::Error::new(error.kind(), error.to_string())),
            None => Ok(None),
        }
    }
}

impl Service for Backend {
    fn help(&self) -> &str {
        "test operation\n"
    }

    fn submit(&self, input: &[u8]) -> io::Result<Box<dyn Request>> {
        let mut inputs = self.inputs.lock().unwrap();
        inputs.push(input.to_vec());
        Ok(Box::new(Observer {
            id: RequestId(format!("request-{}", inputs.len())),
            outcome: Arc::clone(&self.outcome),
        }))
    }
}

fn open(backend: &Arc<Backend>) -> Exchange {
    Exchange::new(backend.clone(), Limits::default())
}

#[test]
fn writes_flush_zero_read_and_abandon_do_not_submit() {
    let backend = Arc::new(Backend::default());
    let mut file = open(&backend);
    file.write_all(b"request").unwrap();
    file.flush().unwrap();
    assert_eq!(file.read(&mut []).unwrap(), 0);
    drop(file);
    assert!(backend.inputs.lock().unwrap().is_empty());
}

#[test]
fn first_read_submits_once_and_waiting_does_not_resubmit() {
    let backend = Arc::new(Backend::default());
    let mut file = open(&backend);
    file.write_all(b"one ").unwrap();
    file.write_all(b"two").unwrap();
    for _ in 0..3 {
        assert_eq!(
            file.read(&mut [0; 8]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
    assert_eq!(*backend.inputs.lock().unwrap(), [b"one two"]);
    assert_eq!(file.request_id().unwrap().0, "request-1");
    assert_eq!(
        file.write(b"more").unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    *backend.outcome.lock().unwrap() = Some(Ok(b"reply".to_vec()));
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"reply");
}

#[test]
fn reply_starts_at_zero_is_immutable_and_reuses_only_after_observed_eof() {
    let backend = Arc::new(Backend::default());
    *backend.outcome.lock().unwrap() = Some(Ok(b"abc".to_vec()));
    let mut file = open(&backend);
    file.write_all(b"a longer request than the reply").unwrap();
    let mut byte = [0];
    assert_eq!(file.read(&mut byte).unwrap(), 1);
    assert_eq!(byte, *b"a");
    *backend.outcome.lock().unwrap() = Some(Ok(b"changed".to_vec()));
    let mut tail = [0; 2];
    assert_eq!(file.read(&mut tail).unwrap(), 2);
    assert_eq!(tail, *b"bc");
    assert!(file.write(b"premature").is_err());
    assert_eq!(file.read(&mut byte).unwrap(), 0);
    assert_eq!(file.read(&mut byte).unwrap(), 0);
    file.write_all(b"next").unwrap();
    assert!(file.request_id().is_none());
    let mut reply = Vec::new();
    file.read_to_end(&mut reply).unwrap();
    assert_eq!(reply, b"changed");
    assert_eq!(backend.inputs.lock().unwrap().len(), 2);
}

#[test]
fn empty_request_and_reply_are_valid_and_allow_reuse() {
    let backend = Arc::new(Backend::default());
    *backend.outcome.lock().unwrap() = Some(Ok(Vec::new()));
    let mut file = open(&backend);
    assert_eq!(file.read(&mut [0]).unwrap(), 0);
    assert_eq!(*backend.inputs.lock().unwrap(), [Vec::<u8>::new()]);
    file.write_all(b"next").unwrap();
    assert_eq!(file.read(&mut [0]).unwrap(), 0);
    assert_eq!(backend.inputs.lock().unwrap().len(), 2);
}

#[test]
fn separate_opens_have_private_buffers_and_drop_does_not_own_work() {
    let backend = Arc::new(Backend::default());
    let mut a = open(&backend);
    let mut b = open(&backend);
    a.write_all(b"a").unwrap();
    b.write_all(b"b").unwrap();
    assert!(a.read(&mut [0]).is_err());
    let id = a.request_id().unwrap().clone();
    drop(a);
    assert!(b.read(&mut [0]).is_err());
    assert_ne!(b.request_id(), Some(&id));
    assert_eq!(*backend.inputs.lock().unwrap(), [b"a", b"b"]);
    *backend.outcome.lock().unwrap() = Some(Ok(b"completed".to_vec()));
    let mut bytes = Vec::new();
    b.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"completed");
}

#[test]
fn failures_are_sticky_and_never_become_successful_reply_bytes() {
    let backend = Arc::new(Backend::default());
    *backend.outcome.lock().unwrap() = Some(Err(io::ErrorKind::PermissionDenied.into()));
    let mut file = open(&backend);
    assert_eq!(
        file.read(&mut [0]).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    *backend.outcome.lock().unwrap() = Some(Ok(b"later".to_vec()));
    assert_eq!(
        file.read(&mut [0]).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        file.write(b"retry").unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(backend.inputs.lock().unwrap().len(), 1);
}

#[test]
fn oversized_writes_are_atomic_and_reply_limit_preserves_request_identity() {
    let backend = Arc::new(Backend::default());
    let mut file = Exchange::new(
        backend.clone(),
        Limits {
            request_bytes: 3,
            reply_bytes: 2,
        },
    );
    file.write_all(b"a").unwrap();
    assert_eq!(
        file.write(b"bcd").unwrap_err().kind(),
        io::ErrorKind::FileTooLarge
    );
    file.write_all(b"bc").unwrap();
    *backend.outcome.lock().unwrap() = Some(Ok(b"large".to_vec()));
    assert_eq!(
        file.read(&mut [0; 8]).unwrap_err().kind(),
        io::ErrorKind::FileTooLarge
    );
    assert_eq!(*backend.inputs.lock().unwrap(), [b"abc"]);
    assert!(file.request_id().is_some());
}

#[test]
fn namespace_exposes_only_mounted_operations_and_readonly_help() {
    let backend = Arc::new(Backend::default());
    let mut namespace = Namespace::default();
    namespace.mount("/tools/exec", backend.clone()).unwrap();
    assert_eq!(namespace.list("/").unwrap(), ["tools"]);
    assert_eq!(namespace.list("/tools").unwrap(), ["exec"]);
    assert_eq!(namespace.list("/tools/exec").unwrap(), ["help", "rpc"]);
    for path in [
        "tools/exec",
        "/tools/../exec",
        "/tools//exec",
        "/tools/exec/",
        "/tools/./exec",
        "/tools/exec\0",
    ] {
        assert!(namespace.open(path, Limits::default()).is_err());
    }
    assert!(
        namespace
            .open("/tools/mail/rpc", Limits::default())
            .is_err()
    );
    assert!(namespace.mount("/tools", backend.clone()).is_err());
    assert!(namespace.mount("/tools/exec/run", backend.clone()).is_err());
    assert!(namespace.mount("/tools/exec", backend.clone()).is_err());
    let mut help = namespace
        .open("/tools/exec/help", Limits::default())
        .unwrap();
    assert_eq!(
        help.write(b"replace").unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    let mut text = String::new();
    help.read_to_string(&mut text).unwrap();
    assert_eq!(text, "test operation\n");
    assert!(backend.inputs.lock().unwrap().is_empty());
}
