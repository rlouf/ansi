//! Tests for synchronous [`ansi_ninep::Client`] operations over a live server.

use std::io;
use std::sync::{Arc, Mutex};

use ansi_ninep::{Client, Entry, MutableFile, Server};
use tempfile::TempDir;

struct ValidatedBuffer {
    bytes: Mutex<Vec<u8>>,
}

impl MutableFile for ValidatedBuffer {
    fn read(&self) -> io::Result<Vec<u8>> {
        Ok(self.bytes.lock().expect("buffer").clone())
    }

    fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.starts_with(b"INVALID") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "rejected by validator",
            ));
        }
        *self.bytes.lock().expect("buffer") = bytes.to_vec();
        Ok(())
    }
}

#[test]
fn client_write_truncates_mutable_file_and_surfaces_clunk_errors() {
    let directory = TempDir::new().expect("socket directory");
    let server = Server::bind(directory.path().join("view.sock")).expect("server binds");
    server.add_actor("p-6", "help\n").expect("actor");
    let buffer = Arc::new(ValidatedBuffer {
        bytes: Mutex::new(b"initial long contents\n".to_vec()),
    });
    server
        .mount("p-6", "note", Entry::MutableFile(buffer))
        .expect("mount");

    let mut client = Client::connect(server.socket(), "p-6").expect("client");
    client.write("note", b"short\n").expect("truncate write");
    assert_eq!(client.read("note").expect("read back"), b"short\n");

    assert!(
        client.write("note", b"INVALID payload\n").is_err(),
        "validation error on clunk must propagate to Client::write"
    );
    assert_eq!(
        client.read("note").expect("unchanged after rejection"),
        b"short\n"
    );
}
