//! Decoding a frame never allocates what its length prefixes claim.
//!
//! The server decodes every frame a guest sends inside the host process. A
//! decoder that allocated a claimed length before reading it let a 19-byte
//! `Twrite` claiming a 4 GiB payload allocate 4 GiB, which aborts the host
//! wherever memory is capped. The check runs the decode in a child process
//! under a 1 GiB address-space limit, so the old behavior fails instead of
//! merely succeeding on a machine with memory to spare.

#![cfg(target_os = "linux")]

use std::process::Command;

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
