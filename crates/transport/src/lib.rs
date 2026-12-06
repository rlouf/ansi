//! Native 9P client and typed action records shared by all transports.
pub mod action;
mod client;
#[cfg(feature = "invoke")]
pub mod invoke;
pub use action::*;
pub use client::{Client, Endpoint, Fid, Interrupter};

/// Encodes a complete 9P frame so TCP never has to acknowledge a standalone
/// length prefix before the sender can transmit the message body.
pub fn encode_frame(tag: u16, body: rs9p::FCall) -> std::io::Result<Vec<u8>> {
    let mut bytes = vec![0; 4];
    rs9p::serialize::write_msg(&mut bytes, &rs9p::Msg { tag, body })
        .map_err(std::io::Error::other)?;
    let size = u32::try_from(bytes.len()).map_err(std::io::Error::other)?;
    bytes[..4].copy_from_slice(&size.to_le_bytes());
    Ok(bytes)
}
