//! Authenticated application-frame framing over Noise transport messages: a
//! port of `packages/relay/src/protected-records.ts`.
//!
//! ```text
//! chunk plaintext = kind(1) || flags(1) || totalLength(u32 BE) || data
//! wire record     = for each chunk: ciphertextLength(u16 BE) || ciphertext
//! ```

use crate::noise::{NOISE_MAX_MESSAGE_BYTES, NOISE_TAG_BYTES, NoiseProtocolError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    Text,
    Binary,
}

const KIND_TEXT: u8 = 0x00;
const KIND_BINARY: u8 = 0x01;
const FLAG_FIRST: u8 = 0x01;
const FLAG_FINAL: u8 = 0x02;
const HEADER_BYTES: usize = 6;
const LENGTH_PREFIX_BYTES: usize = 2;

/// Largest data payload a single chunk carries.
pub const MAX_CHUNK_DATA_BYTES: usize = NOISE_MAX_MESSAGE_BYTES - NOISE_TAG_BYTES - HEADER_BYTES;
const CHUNK_OVERHEAD_BYTES: usize = LENGTH_PREFIX_BYTES + HEADER_BYTES + NOISE_TAG_BYTES;

pub fn chunk_count(frame_bytes: u32) -> u64 {
    u64::from(frame_bytes)
        .div_ceil(MAX_CHUNK_DATA_BYTES as u64)
        .max(1)
}

/// Wire bytes a frame of `frame_bytes` occupies once protected.
pub fn protected_record_byte_length(frame_bytes: u32) -> u64 {
    u64::from(frame_bytes) + chunk_count(frame_bytes) * CHUNK_OVERHEAD_BYTES as u64
}

/// Encodes one frame as one wire record. `encrypt` seals the chunks in order.
pub fn encode_protected_record(
    kind: FrameKind,
    frame: &[u8],
    mut encrypt: impl FnMut(&[u8]) -> Result<Vec<u8>, NoiseProtocolError>,
) -> Result<Vec<u8>, NoiseProtocolError> {
    let total_length =
        u32::try_from(frame.len()).map_err(|_| NoiseProtocolError("frame too large"))?;
    let chunks = frame.len().div_ceil(MAX_CHUNK_DATA_BYTES).max(1);
    let mut out = Vec::with_capacity(frame.len() + chunks * CHUNK_OVERHEAD_BYTES);
    let mut plaintext = Vec::with_capacity(HEADER_BYTES + frame.len().min(MAX_CHUNK_DATA_BYTES));
    for index in 0..chunks {
        let start = index * MAX_CHUNK_DATA_BYTES;
        let end = frame.len().min(start + MAX_CHUNK_DATA_BYTES);
        let mut flags = 0;
        if index == 0 {
            flags |= FLAG_FIRST;
        }
        if index == chunks - 1 {
            flags |= FLAG_FINAL;
        }
        plaintext.clear();
        plaintext.push(match kind {
            FrameKind::Text => KIND_TEXT,
            FrameKind::Binary => KIND_BINARY,
        });
        plaintext.push(flags);
        plaintext.extend_from_slice(&total_length.to_be_bytes());
        plaintext.extend_from_slice(&frame[start..end]);
        let ciphertext = encrypt(&plaintext)?;
        let length = u16::try_from(ciphertext.len())
            .map_err(|_| NoiseProtocolError("transport message too large"))?;
        out.extend_from_slice(&length.to_be_bytes());
        out.extend_from_slice(&ciphertext);
    }
    Ok(out)
}

#[derive(Debug, PartialEq, Eq)]
pub struct DecodedFrame {
    pub kind: FrameKind,
    pub data: Vec<u8>,
}

/// Decodes one wire record. `decrypt` authenticates the chunks in order. Any
/// framing violation is an error and nothing partial is returned; the caller
/// must close the channel.
pub fn decode_protected_record(
    record: &[u8],
    mut decrypt: impl FnMut(&[u8]) -> Result<Vec<u8>, NoiseProtocolError>,
) -> Result<DecodedFrame, NoiseProtocolError> {
    let mut rest = record;
    let mut assembly: Option<RecordAssembly> = None;
    while !rest.is_empty() {
        if assembly.as_ref().is_some_and(RecordAssembly::is_complete) {
            return Err(NoiseProtocolError("unexpected chunk after final"));
        }
        let (ciphertext, next) = split_chunk(rest)?;
        rest = next;
        let plaintext = decrypt(ciphertext)?;
        let chunk = parse_chunk(&plaintext)?;
        match &mut assembly {
            None => assembly = Some(RecordAssembly::start(&chunk, record.len())?),
            Some(assembly) => assembly.push(&chunk)?,
        }
    }
    let assembly = assembly.ok_or(NoiseProtocolError("empty record"))?;
    if !assembly.is_complete() || assembly.frame.len() != assembly.total_length as usize {
        return Err(NoiseProtocolError("record incomplete"));
    }
    Ok(DecodedFrame {
        kind: assembly.kind,
        data: assembly.frame,
    })
}

struct Chunk<'a> {
    kind: FrameKind,
    is_first: bool,
    is_final: bool,
    total_length: u32,
    data: &'a [u8],
}

/// Splits the next chunk's ciphertext off `rest`.
fn split_chunk(rest: &[u8]) -> Result<(&[u8], &[u8]), NoiseProtocolError> {
    let Some((prefix, rest)) = rest.split_first_chunk::<LENGTH_PREFIX_BYTES>() else {
        return Err(NoiseProtocolError("record truncated"));
    };
    let length = usize::from(u16::from_be_bytes(*prefix));
    // The upper bound, 65535, is what a u16 holds.
    if length < NOISE_TAG_BYTES + HEADER_BYTES {
        return Err(NoiseProtocolError("invalid chunk length"));
    }
    rest.split_at_checked(length)
        .ok_or(NoiseProtocolError("record truncated"))
}

fn parse_chunk(plaintext: &[u8]) -> Result<Chunk<'_>, NoiseProtocolError> {
    let Some((&[kind, flags, a, b, c, d], data)) = plaintext.split_first_chunk::<HEADER_BYTES>()
    else {
        return Err(NoiseProtocolError("invalid chunk length"));
    };
    if flags & !(FLAG_FIRST | FLAG_FINAL) != 0 {
        return Err(NoiseProtocolError("reserved flag set"));
    }
    Ok(Chunk {
        kind: decode_kind(kind)?,
        is_first: flags & FLAG_FIRST != 0,
        is_final: flags & FLAG_FINAL != 0,
        total_length: u32::from_be_bytes([a, b, c, d]),
        data,
    })
}

struct RecordAssembly {
    kind: FrameKind,
    total_length: u32,
    expected_chunks: u64,
    index: u64,
    frame: Vec<u8>,
}

impl RecordAssembly {
    fn start(chunk: &Chunk<'_>, record_byte_length: usize) -> Result<Self, NoiseProtocolError> {
        if !chunk.is_first {
            return Err(NoiseProtocolError("record does not start with FIRST"));
        }
        // The claimed frame length fixes the record's exact wire length. Check it
        // before allocating so a tiny authenticated header cannot demand gigabytes.
        if protected_record_byte_length(chunk.total_length) != record_byte_length as u64 {
            return Err(NoiseProtocolError("record length mismatch"));
        }
        let mut assembly = Self {
            kind: chunk.kind,
            total_length: chunk.total_length,
            expected_chunks: chunk_count(chunk.total_length),
            index: 0,
            frame: Vec::with_capacity(chunk.total_length as usize),
        };
        assembly.append(chunk)?;
        Ok(assembly)
    }

    fn push(&mut self, chunk: &Chunk<'_>) -> Result<(), NoiseProtocolError> {
        if chunk.is_first {
            return Err(NoiseProtocolError("FIRST repeated inside record"));
        }
        if chunk.kind != self.kind {
            return Err(NoiseProtocolError("frame kind changed inside record"));
        }
        if chunk.total_length != self.total_length {
            return Err(NoiseProtocolError("frame length changed inside record"));
        }
        self.append(chunk)
    }

    fn append(&mut self, chunk: &Chunk<'_>) -> Result<(), NoiseProtocolError> {
        let is_last_expected = self.index == self.expected_chunks - 1;
        if chunk.is_final != is_last_expected {
            return Err(NoiseProtocolError("FINAL flag mismatch"));
        }
        let expected_data = if is_last_expected {
            self.total_length as usize - self.frame.len()
        } else {
            MAX_CHUNK_DATA_BYTES
        };
        if chunk.data.len() != expected_data {
            return Err(NoiseProtocolError("chunk size mismatch"));
        }
        self.frame.extend_from_slice(chunk.data);
        self.index += 1;
        Ok(())
    }

    fn is_complete(&self) -> bool {
        self.index >= self.expected_chunks
    }
}

fn decode_kind(byte: u8) -> Result<FrameKind, NoiseProtocolError> {
    match byte {
        KIND_TEXT => Ok(FrameKind::Text),
        KIND_BINARY => Ok(FrameKind::Binary),
        _ => Err(NoiseProtocolError("invalid frame kind")),
    }
}
