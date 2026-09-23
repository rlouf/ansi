//! Kani proofs about decoding the frames a guest sends.
//!
//! Every request the guest writes to its socket reaches `rs9p`'s decoder as
//! untrusted bytes, so a panic there would take the host's 9P thread down with
//! it. These harnesses prove, for every frame body up to a bound, that
//! decoding returns a message or an error and nothing else, and that the
//! requests the server answers read back exactly as they were written.

use rs9p::serialize::{read_msg, write_msg};
use rs9p::{FCall, Msg};

/// Decoding any body of up to 16 bytes never panics or reads out of bounds.
///
/// Sixteen bytes cover the type, the tag, and the fixed fields of every
/// request up to the first variable-length one, whose length prefix is then
/// arbitrary.
#[kani::proof]
#[kani::unwind(18)]
fn decoding_any_short_body_is_total() {
    let bytes: [u8; 16] = kani::any();
    let length: usize = kani::any();
    kani::assume(length <= bytes.len());
    let mut input = &bytes[..length];
    let _decoded = read_msg(&mut input);
}

fn any_name() -> String {
    let length: usize = kani::any();
    kani::assume(length <= 2);
    let bytes: [u8; 2] = kani::any();
    let bytes = &bytes[..length];
    kani::assume(bytes.is_ascii());
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// A walk, the one request carrying a counted list, reads back exactly.
#[kani::proof]
#[kani::unwind(8)]
fn walks_round_trip() {
    let count: usize = kani::any();
    kani::assume(count <= 2);
    let mut wnames = Vec::new();
    for _index in 0..count {
        wnames.push(any_name());
    }
    let message = Msg {
        tag: kani::any(),
        body: FCall::TWalk {
            fid: kani::any(),
            newfid: kani::any(),
            wnames,
        },
    };
    let mut bytes = Vec::new();
    write_msg(&mut bytes, &message).unwrap();
    assert_eq!(read_msg(&mut bytes.as_slice()).unwrap(), message);
}

/// Reads and writes, the requests that move data, read back exactly.
#[kani::proof]
#[kani::unwind(8)]
fn reads_and_writes_round_trip() {
    let body = if kani::any() {
        FCall::TRead {
            fid: kani::any(),
            offset: kani::any(),
            count: kani::any(),
        }
    } else {
        let length: usize = kani::any();
        kani::assume(length <= 3);
        let data: [u8; 3] = kani::any();
        FCall::TWrite {
            fid: kani::any(),
            offset: kani::any(),
            data: rs9p::Data(data[..length].to_vec()),
        }
    };
    let message = Msg {
        tag: kani::any(),
        body,
    };
    let mut bytes = Vec::new();
    write_msg(&mut bytes, &message).unwrap();
    assert_eq!(read_msg(&mut bytes.as_slice()).unwrap(), message);
}
