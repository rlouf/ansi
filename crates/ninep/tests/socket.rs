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
