//! The benchmark payload: a 16-byte header the subscribers decode, then
//! filler up to the requested size.
//!
//! ```text
//!   0..8    send time, nanoseconds since the benchmark clock started (u64, little endian)
//!   8..12   publisher number (u32)
//!   12..16  sequence number of that publisher's messages (u32)
//!   16..    filler (0xA5), so the broker moves realistic bytes
//! ```

use bytes::Bytes;

/// The smallest payload that still carries the header.
pub const MIN_PAYLOAD: usize = 16;

/// What the header says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    /// When the message was (or should have been) sent: ns on the benchmark clock.
    pub sent_ns: u64,
    /// Which publisher sent it.
    pub publisher: u32,
    /// Its position in that publisher's stream, from 0.
    pub seq: u32,
}

/// The filler after the header, made once and copied into every message.
#[must_use]
pub fn filler(payload_len: usize) -> Vec<u8> {
    vec![0xA5; payload_len.saturating_sub(MIN_PAYLOAD)]
}

/// Builds one message payload: one allocation, header + copy of the filler.
#[must_use]
pub fn encode(stamp: Stamp, filler: &[u8]) -> Bytes {
    let mut out = Vec::with_capacity(MIN_PAYLOAD + filler.len());
    out.extend_from_slice(&stamp.sent_ns.to_le_bytes());
    out.extend_from_slice(&stamp.publisher.to_le_bytes());
    out.extend_from_slice(&stamp.seq.to_le_bytes());
    out.extend_from_slice(filler);
    Bytes::from(out)
}

/// Reads the header; `None` if the payload is too short to have one.
#[must_use]
pub fn decode(payload: &[u8]) -> Option<Stamp> {
    let sent = payload.get(0..8)?.try_into().ok()?;
    let publisher = payload.get(8..12)?.try_into().ok()?;
    let seq = payload.get(12..16)?.try_into().ok()?;
    Some(Stamp {
        sent_ns: u64::from_le_bytes(sent),
        publisher: u32::from_le_bytes(publisher),
        seq: u32::from_le_bytes(seq),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let stamp = Stamp {
            sent_ns: 123_456_789_012,
            publisher: 7,
            seq: 4_000_000_000,
        };
        for size in [16, 17, 64, 1024] {
            let payload = encode(stamp, &filler(size));
            assert_eq!(payload.len(), size);
            assert_eq!(decode(&payload), Some(stamp));
        }
    }

    #[test]
    fn short_payloads_have_no_stamp() {
        assert_eq!(decode(&[0; 15]), None);
        assert_eq!(decode(&[]), None);
    }
}
