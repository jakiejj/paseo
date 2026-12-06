//! Binary frame layout: `[flags u8][channel u16 big-endian][payload]`.
//!
//! Channel 0 is control JSON (only used as a binary frame when a codec is
//! negotiated). Channels 1.. are assigned by the daemon to byte-stream
//! subscriptions (terminal output) and uploads (dictation audio, files).

use bytes::{BufMut, Bytes, BytesMut};

pub const CONTROL_CHANNEL: u16 = 0;

pub mod flags {
    /// Payload is compressed with the channel's streaming codec.
    pub const COMPRESSED: u8 = 0b0000_0001;
    /// Last frame of a finite stream (upload end).
    pub const END: u8 = 0b0000_0010;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub flags: u8,
    pub channel: u16,
    pub payload: Bytes,
}

impl Frame {
    pub fn encode(&self) -> Bytes {
        let mut b = BytesMut::with_capacity(3 + self.payload.len());
        b.put_u8(self.flags);
        b.put_u16(self.channel);
        b.put_slice(&self.payload);
        b.freeze()
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < 3 {
            return None;
        }
        Some(Self {
            flags: data[0],
            channel: u16::from_be_bytes([data[1], data[2]]),
            payload: Bytes::copy_from_slice(&data[3..]),
        })
    }

    pub fn is_compressed(&self) -> bool {
        self.flags & flags::COMPRESSED != 0
    }

    pub fn is_end(&self) -> bool {
        self.flags & flags::END != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let f = Frame {
            flags: flags::COMPRESSED,
            channel: 513,
            payload: Bytes::from_static(b"hi"),
        };
        assert_eq!(Frame::decode(&f.encode()), Some(f));
        assert_eq!(Frame::decode(&[1, 2]), None);
    }
}
