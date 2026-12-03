//! Dynamic entries: a listing whose children appear and vanish with host
//! state, views read fresh on every open, and control files that answer.

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};

use ansi_ninep::{Client, Control, Entry, Listing, Reader, Server, Stream, View, Wake};
use tempfile::TempDir;

type Pages = Arc<Mutex<BTreeMap<String, String>>>;

/// Pages the host can add through `new` and read back by name.
struct Notebook(Pages);

struct Page {
    pages: Pages,
    name: String,
}

impl View for Page {
    fn read(&self) -> io::Result<Vec<u8>> {
        self.pages
            .lock()
            .expect("pages")
            .get(&self.name)
            .map(|text| format!("{text}\n").into_bytes())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "page removed"))
    }
}

struct NewPage(Pages);

impl Control for NewPage {
    fn write(&self, line: &[u8]) -> io::Result<Vec<u8>> {
        let line = String::from_utf8_lossy(line);
        let (name, text) = line
            .trim_end()
            .split_once(' ')
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "NAME TEXT"))?;
        self.0
            .lock()
            .expect("pages")
            .insert(name.to_owned(), text.to_owned());
        Ok(format!("/notebook/{name}\n").into_bytes())
    }
}

impl Notebook {
    fn page(&self, name: &str) -> Entry {
        Entry::View(Arc::new(Page {
            pages: Arc::clone(&self.0),
            name: name.to_owned(),
        }))
    }
}

impl Listing for Notebook {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let mut entries = vec![(
            "new".to_owned(),
            Entry::Control(Arc::new(NewPage(Arc::clone(&self.0)))),
        )];
        for name in self.0.lock().expect("pages").keys() {
            entries.push((name.clone(), self.page(name)));
        }
        Ok(entries)
    }
    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        if name == "new" {
            return Ok(Some(Entry::Control(Arc::new(NewPage(Arc::clone(&self.0))))));
        }
        let known = self.0.lock().expect("pages").contains_key(name);
        Ok(known.then(|| self.page(name)))
    }
}

#[test]
fn listings_materialize_children_on_demand_and_forget_them_when_gone() {
    let directory = TempDir::new().expect("socket directory");
    let server = Server::bind(directory.path().join("view.sock")).expect("server binds");
    server.add_actor("p-1", "help\n").expect("actor");
    let pages: Pages = Arc::default();
    server
        .mount(
            "p-1",
            "notebook",
            Entry::Directory(Arc::new(Notebook(Arc::clone(&pages)))),
        )
        .expect("mount");

    let mut client = Client::connect(server.socket(), "p-1").expect("client");
    assert_eq!(client.list("notebook").expect("list"), ["new"]);
    assert!(client.read("notebook/first").is_err(), "no page yet");

    let receipt = client
        .call("notebook/new", b"first hello\n")
        .expect("create");
    assert_eq!(receipt, b"/notebook/first\n");
    assert_eq!(client.read("notebook/first").expect("page"), b"hello\n");
    assert_eq!(client.list("notebook").expect("list"), ["new", "first"]);

    pages
        .lock()
        .expect("pages")
        .insert("first".to_owned(), "changed".to_owned());
    assert_eq!(
        client.read("notebook/first").expect("fresh view"),
        b"changed\n"
    );

    pages.lock().expect("pages").remove("first");
    assert!(
        client.read("notebook/first").is_err(),
        "removed pages vanish"
    );
    assert_eq!(client.list("notebook").expect("list"), ["new"]);

    let refused = client.call("notebook/new", b"malformed\n");
    assert!(refused.is_err(), "a refused line fails the write");
}

#[test]
fn static_directories_list_through_the_client() {
    let directory = TempDir::new().expect("socket directory");
    let server = Server::bind(directory.path().join("view.sock")).expect("server binds");
    server.add_actor("p-2", "help\n").expect("actor");
    let mut client = Client::connect(server.socket(), "p-2").expect("client");
    assert_eq!(client.list("tools").expect("list"), ["help"]);
}

/// An append-only log: bytes at an offset never change, and a reader at
/// the end waits for the next append.
struct Log {
    bytes: Arc<Mutex<Vec<u8>>>,
    closed: Arc<Mutex<bool>>,
    wake: Wake,
}

struct LogReader {
    bytes: Arc<Mutex<Vec<u8>>>,
    closed: Arc<Mutex<bool>>,
    wake: Wake,
}

impl Stream for Log {
    fn open(&self) -> io::Result<Box<dyn Reader>> {
        Ok(Box::new(LogReader {
            bytes: Arc::clone(&self.bytes),
            closed: Arc::clone(&self.closed),
            wake: self.wake.clone(),
        }))
    }
}

impl Reader for LogReader {
    fn read(&mut self, offset: u64, count: u32) -> io::Result<Option<Vec<u8>>> {
        let bytes = self.bytes.lock().expect("log");
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        if start < bytes.len() {
            let end = start.saturating_add(count as usize).min(bytes.len());
            return Ok(Some(bytes[start..end].to_vec()));
        }
        Ok((*self.closed.lock().expect("closed")).then(Vec::new))
    }
    fn wake(&self) -> Wake {
        self.wake.clone()
    }
}

#[test]
fn streams_serve_what_exists_and_park_at_the_end_until_woken() {
    let directory = TempDir::new().expect("socket directory");
    let server = Server::bind(directory.path().join("view.sock")).expect("server binds");
    server.add_actor("p-3", "help\n").expect("actor");
    let bytes: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(b"one\n".to_vec()));
    let closed = Arc::new(Mutex::new(false));
    let wake = Wake::new();
    server
        .mount(
            "p-3",
            "log",
            Entry::Stream(Arc::new(Log {
                bytes: Arc::clone(&bytes),
                closed: Arc::clone(&closed),
                wake: wake.clone(),
            })),
        )
        .expect("mount");

    let mut client = Client::connect(server.socket(), "p-3").expect("client");
    assert_eq!(client.read_at("log", 0).expect("existing bytes"), b"one\n");
    assert_eq!(
        client.read_at("log", 2).expect("an offset into them"),
        b"e\n"
    );

    let socket = server.socket().to_path_buf();
    let parked = std::thread::spawn(move || {
        let mut client = Client::connect(&socket, "p-3").expect("client");
        client
            .read_at("log", 4)
            .expect("the read completes once woken")
    });
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(!parked.is_finished(), "a read at the end waits");
    bytes.lock().expect("log").extend_from_slice(b"two\n");
    wake.wake();
    assert_eq!(parked.join().expect("reader thread"), b"two\n");

    *closed.lock().expect("closed") = true;
    wake.wake();
    assert!(
        client.read_at("log", 8).expect("end of file").is_empty(),
        "a closed log ends instead of waiting"
    );
}

#[test]
fn named_sockets_attach_at_the_actor_a_name_resolves_to() {
    let directory = TempDir::new().expect("socket directory");
    let server = Server::bind(directory.path().join("view.sock")).expect("server binds");
    server.add_actor("p-9", "the ninth\n").expect("actor");
    let named = directory.path().join("named.sock");
    let listener = server
        .serve_named(
            &named,
            Arc::new(|name: &str| {
                (name == "alpha")
                    .then(|| "p-9".to_owned())
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such session"))
            }),
        )
        .expect("named socket");
    assert_eq!(listener.path(), named);

    let mut client = Client::attach(&named, "alpha").expect("attaches by name");
    assert_eq!(
        client.read("help").expect("the actor's help"),
        b"the ninth\n"
    );
    assert_eq!(
        client.list("tools").expect("the actor's tools"),
        ["help"],
        "the attach lands inside the actor"
    );
    assert!(
        Client::attach(&named, "beta").is_err(),
        "a name the host does not resolve is refused"
    );
    assert!(
        Client::attach(server.socket(), "alpha").is_err(),
        "the private socket takes no attach name"
    );

    drop(listener);
    assert!(!named.exists(), "dropping the listener unbinds the socket");
    assert!(Client::connect(server.socket(), "p-9").is_ok());
}

struct Note(&'static str);

impl View for Note {
    fn read(&self) -> io::Result<Vec<u8>> {
        Ok(self.0.as_bytes().to_vec())
    }
}

#[test]
fn root_mounts_are_for_named_connections_and_the_root_is_unlistable_privately() {
    let directory = TempDir::new().expect("socket directory");
    let server = Server::bind(directory.path().join("view.sock")).expect("server binds");
    server.add_actor("p-4", "help\n").expect("actor");
    server
        .mount_root("journal", Entry::View(Arc::new(Note("first\n"))))
        .expect("root mount");
    let named = directory.path().join("named.sock");
    let _listener = server
        .serve_named(&named, Arc::new(|name: &str| Ok(name.to_owned())))
        .expect("named socket");

    let mut trusted = Client::attach(&named, "p-4").expect("attaches at the actor");
    assert!(
        trusted.read("../journal").is_err(),
        "an actor cannot reach above itself"
    );
    let mut root = Client::attach(&named, "").expect("attaches at the root");
    assert_eq!(root.read("journal").expect("root mount"), b"first\n");

    let mut guest = Client::connect(server.socket(), "p-4").expect("the guest walks to its actor");
    assert!(
        guest.read("../journal").is_err(),
        "a private connection cannot reach a root mount"
    );
    assert!(
        guest.list("..").is_err(),
        "a private connection cannot list the root"
    );

    server
        .mount_root("journal", Entry::View(Arc::new(Note("second\n"))))
        .expect("a root mount is replaced, not refused");
    assert_eq!(root.read("journal").expect("replaced"), b"second\n");
    assert!(
        server
            .mount_root("p-4", Entry::View(Arc::new(Note("no\n"))))
            .is_err(),
        "an actor's name is not a mount point"
    );
}

#[test]
fn mount_replace_swaps_an_existing_actor_entry_with_a_dynamic_listing() {
    let directory = TempDir::new().expect("socket directory");
    let server = Server::bind(directory.path().join("view.sock")).expect("server binds");
    server.add_actor("p-5", "help\n").expect("actor");

    let pages: Pages = Arc::default();
    pages
        .lock()
        .expect("pages")
        .insert("guide".to_owned(), "read me".to_owned());
    server
        .mount_replace(
            "p-5",
            "skills",
            Entry::Directory(Arc::new(Notebook(Arc::clone(&pages)))),
        )
        .expect("mount_replace swaps stub skills directory");

    let mut client = Client::connect(server.socket(), "p-5").expect("client");
    assert_eq!(client.list("skills").expect("list"), ["new", "guide"]);
    assert_eq!(client.read("skills/guide").expect("read"), b"read me\n");
    assert!(
        client.read("skills/../../p-5").is_err(),
        "actor confinement holds across replaced mounts"
    );
}

#[test]
fn unmount_removes_a_mounted_actor_entry_and_allows_remounting() {
    let directory = TempDir::new().expect("socket directory");
    let server = Server::bind(directory.path().join("view.sock")).expect("server binds");
    server.add_actor("p-6", "help\n").expect("actor");
    server
        .mount("p-6", "context", Entry::View(Arc::new(Note("ready\n"))))
        .expect("mount context");

    let mut client = Client::connect(server.socket(), "p-6").expect("client");
    assert_eq!(client.read("context").expect("read"), b"ready\n");

    assert!(server.unmount("p-6", "context").expect("unmount"));
    assert!(
        !server
            .unmount("p-6", "context")
            .expect("idempotent unmount")
    );
    assert!(
        client.read("context").is_err(),
        "unmounted entry must disappear from the actor"
    );
    assert!(
        !client
            .list("")
            .expect("root list")
            .iter()
            .any(|name| name == "context"),
        "unmounted entry must not be listed"
    );

    server
        .mount_replace("p-6", "context", Entry::View(Arc::new(Note("back\n"))))
        .expect("remount");
    assert_eq!(client.read("context").expect("re-read"), b"back\n");
}
