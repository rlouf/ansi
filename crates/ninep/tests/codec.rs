//! Decoding a frame never allocates what its length prefixes claim, and a
//! write's payload reads back exactly as written.
//!
//! The server decodes every frame a guest sends inside the host process. A
//! decoder that allocated a claimed length before reading it let a 19-byte
//! `Twrite` claiming a 4 GiB payload allocate 4 GiB, which aborts the host
//! wherever memory is capped. The check runs the decode in a child process
//! under a 1 GiB address-space limit, so the old behavior fails instead of
//! merely succeeding on a machine with memory to spare.

#![cfg(target_os = "linux")]

use std::process::Command;

use rs9p::Data;
use rs9p::serialize::{Decodable, Encodable};

const CHILD: &str = "ANSI_NINEP_CODEC_CHILD";
const TWRITE: u8 = 118;

fn oversized_write() -> Vec<u8> {
    let mut body = vec![TWRITE, 1, 0];
    body.extend(1_u32.to_le_bytes());
    body.extend(0_u64.to_le_bytes());
    body.extend(u32::MAX.to_le_bytes());
    body
}

#[test]
fn oversized_length_claims_fail_without_allocating_them() {
    if std::env::var_os(CHILD).is_some() {
        let error = rs9p::serialize::read_msg(&mut oversized_write().as_slice()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
        return;
    }
    let status = Command::new("sh")
        .arg("-c")
        .arg("ulimit -v 1048576 && exec \"$0\" --exact oversized_length_claims_fail_without_allocating_them --test-threads=1")
        .arg(std::env::current_exe().unwrap())
        .env(CHILD, "1")
        .status()
        .unwrap();
    assert!(
        status.success(),
        "decoding under a 1 GiB limit failed: {status}"
    );
}

/// Every payload of up to two bytes, 65,793 in all, reads back exactly and
/// consumes exactly the bytes it was written as.
#[test]
fn every_short_payload_round_trips() {
    let mut payloads = vec![Vec::new()];
    for first in 0..=u8::MAX {
        payloads.push(vec![first]);
        for second in 0..=u8::MAX {
            payloads.push(vec![first, second]);
        }
    }
    for payload in payloads {
        let data = Data(payload);
        let mut bytes = Vec::new();
        let written = data.encode(&mut bytes).unwrap();
        assert_eq!(written, bytes.len());
        let mut input = bytes.as_slice();
        assert_eq!(Data::decode(&mut input).unwrap(), data);
        assert!(input.is_empty());
    }
}
