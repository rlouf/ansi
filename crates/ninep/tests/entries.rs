//! Dynamic entries: a listing whose children appear and vanish with host
//! state, views read fresh on every open, and control files that answer.

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};

use ansi_ninep::{Client, Control, Entry, Listing, Server, View};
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
