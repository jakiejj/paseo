use bytes::{BufMut, Bytes, BytesMut};

pub const CONTROL_CHANNEL: u16 = 0;

pub mod flags {
    pub const COMPRESSED: u8 = 0b0000_0001;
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
