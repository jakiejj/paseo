//! Per-channel streaming compression (D1 "Encoding and compression").
//!
//! Two codecs: zstd, and raw deflate as the fallback for clients without a
//! zstd decoder. Each channel keeps one compressor and flushes at every frame
//! boundary (`ZSTD_e_flush`, deflate `Z_SYNC_FLUSH`), so small frames compress
//! against everything sent before them. The zstd encoder
//! window is 128 KiB (`windowLog = 17`, level 1): about 1 MB of compressor
//! state per busy channel, against 2.6 MB at `windowLog = 20`, level 3, for
//! the same ratio on terminal output. Decoders still accept windows up to
//! 1 MiB, so a peer with a larger window is not refused.
//!
//! An encoder idle for a while is parked: [`ChannelCodecs::park_idle`] ends
//! its zstd frame and frees it, keeping the few epilogue bytes. The channel's
//! next payload is that epilogue followed by a new zstd frame. Concatenated
//! frames are plain zstd, and the decoder starts the second one after the
//! first ends. A parked deflate encoder is dropped with no epilogue: a sync
//! flush leaves the stream byte-aligned between blocks, so a fresh raw
//! deflate encoder's blocks continue the same stream for the decoder.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io;
use std::time::{Duration, Instant};

use bytes::Bytes;

use crate::frame::{Frame, flags};

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use zstd::zstd_safe::zstd_sys::ZSTD_EndDirective;
use zstd::zstd_safe::{self, CCtx, CParameter, DCtx, DParameter, InBuffer, OutBuffer};

pub const ZSTD: &str = "zstd";
pub const DEFLATE: &str = "deflate";

/// A frame compression codec, named in `hello.codecs` and `welcome.codec`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Codec {
    #[default]
    Zstd,
    /// Raw deflate (RFC 1951, no zlib header), one stream per channel.
    Deflate,
}

impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Codec::Zstd => ZSTD,
            Codec::Deflate => DEFLATE,
        }
    }

    /// The codec for a client's offer: zstd when offered, else deflate,
    /// else none (uncompressed). The offer's order does not matter.
    pub fn negotiate<S: AsRef<str>>(offered: &[S]) -> Option<Codec> {
        let has = |name: &str| offered.iter().any(|c| c.as_ref() == name);
        if has(ZSTD) {
            Some(Codec::Zstd)
        } else if has(DEFLATE) {
            Some(Codec::Deflate)
        } else {
            None
        }
    }
}

const LEVEL: i32 = 1;
const WINDOW_LOG: u32 = 17;
/// Largest window a decoder accepts (1 MiB). Wider than [`WINDOW_LOG`] so
/// peers that send larger windows still decode.
const WINDOW_LOG_MAX: u32 = 20;
/// Most bytes one frame may decompress to (matches the 64 MiB WebSocket
/// message cap). A frame that inflates past it is an error, so a small
/// compressed bomb cannot exhaust memory.
const MAX_DECOMPRESSED: usize = 64 << 20;
/// How long a channel's encoder may sit unused before
/// [`ChannelCodecs::park_idle`] frees it.
pub const ENCODER_IDLE: Duration = Duration::from_secs(30);
/// The shared scratch buffer is shrunk back to this after a large frame.
const SCRATCH_KEEP: usize = 256 << 10;

fn zerr(code: usize) -> io::Error {
    io::Error::other(zstd_safe::get_error_name(code))
}

struct StreamCompressor {
    cctx: CCtx<'static>,
}

impl StreamCompressor {
    fn new() -> io::Result<Self> {
        let mut cctx = CCtx::try_create().ok_or_else(|| io::Error::other("zstd: no memory"))?;
        cctx.set_parameter(CParameter::CompressionLevel(LEVEL))
            .map_err(zerr)?;
        cctx.set_parameter(CParameter::WindowLog(WINDOW_LOG))
            .map_err(zerr)?;
        Ok(Self { cctx })
    }

    /// Compress `data` and flush, appending to `out`; the output decodes to
    /// exactly `data`.
    fn compress_into(&mut self, data: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
        self.run(data, ZSTD_EndDirective::ZSTD_e_flush, out)
    }

    /// End the zstd frame and free the context. Returns the frame's last
    /// bytes, which must reach the decoder before any later frame.
    fn finish(mut self) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        self.run(&[], ZSTD_EndDirective::ZSTD_e_end, &mut out)?;
        Ok(out)
    }

    /// Heap bytes held by the zstd context.
    fn heap_size(&self) -> usize {
        self.cctx.sizeof()
    }

    fn run(&mut self, data: &[u8], op: ZSTD_EndDirective, out: &mut Vec<u8>) -> io::Result<()> {
        out.reserve(zstd_safe::compress_bound(data.len()) + 32);
        let mut input = InBuffer::around(data);
        loop {
            if out.len() == out.capacity() {
                out.reserve(1024);
            }
            let pos = out.len();
            let mut ob = OutBuffer::around_pos(out, pos);
            let remaining = self
                .cctx
                .compress_stream2(&mut ob, &mut input, op)
                .map_err(zerr)?;
            if remaining == 0 && input.pos() == data.len() {
                return Ok(());
            }
        }
    }
}

struct StreamDecompressor {
    dctx: DCtx<'static>,
}

impl StreamDecompressor {
    fn new() -> io::Result<Self> {
        let mut dctx = DCtx::try_create().ok_or_else(|| io::Error::other("zstd: no memory"))?;
        dctx.set_parameter(DParameter::WindowLogMax(WINDOW_LOG_MAX))
            .map_err(zerr)?;
        Ok(Self { dctx })
    }

    /// Decompress one frame, appending to `out`. Fails once the output passes
    /// `max` bytes.
    fn decompress_into(&mut self, data: &[u8], max: usize, out: &mut Vec<u8>) -> io::Result<()> {
        let start = out.len();
        let too_big = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("decompressed frame exceeds {max} bytes"),
            )
        };
        let mut input = InBuffer::around(data);
        loop {
            let used = out.len() - start;
            if out.len() == out.capacity() {
                // Grow by about the size so far, never past `max + 1`, so a
                // bomb is caught without a large allocation.
                let grow = used.max(data.len() * 4).max(4096);
                out.reserve_exact(grow.min(max + 1 - used));
            }
            let pos = out.len();
            let mut ob = OutBuffer::around_pos(out, pos);
            self.dctx
                .decompress_stream(&mut ob, &mut input)
                .map_err(zerr)?;
            let full = ob.pos() == ob.capacity();
            if out.len() - start > max {
                return Err(too_big());
            }
            if input.pos() == data.len() && !full {
                return Ok(());
            }
        }
    }

    /// Heap bytes held by the zstd context.
    fn heap_size(&self) -> usize {
        self.dctx.sizeof()
    }
}

fn deflate_err(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("deflate: {e}"))
}

/// Bytes consumed since `start` (a `total_in` reading).
fn since(total: u64, start: u64) -> usize {
    usize::try_from(total - start).unwrap_or(usize::MAX)
}

/// Compress `data` and sync-flush, appending to `out`.
fn deflate_into(c: &mut Compress, data: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
    out.reserve(data.len() + data.len() / 8 + 64);
    let start = c.total_in();
    loop {
        if out.len() == out.capacity() {
            out.reserve(1024);
        }
        let used = since(c.total_in(), start);
        c.compress_vec(&data[used..], out, FlushCompress::Sync)
            .map_err(deflate_err)?;
        if since(c.total_in(), start) == data.len() && out.len() < out.capacity() {
            return Ok(());
        }
    }
}

/// Inflate one frame, appending to `out`. Fails once the output passes `max`
/// bytes, or on data after the end of the stream.
fn inflate_into(d: &mut Decompress, data: &[u8], max: usize, out: &mut Vec<u8>) -> io::Result<()> {
    let start = out.len();
    let in0 = d.total_in();
    loop {
        let used = out.len() - start;
        if out.len() == out.capacity() {
            let grow = used.max(data.len() * 4).max(4096);
            out.reserve_exact(grow.min(max + 1 - used));
        }
        let before = (d.total_in(), out.len());
        let status = d
            .decompress_vec(
                &data[since(d.total_in(), in0)..],
                out,
                FlushDecompress::Sync,
            )
            .map_err(deflate_err)?;
        if out.len() - start > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("decompressed frame exceeds {max} bytes"),
            ));
        }
        let done = since(d.total_in(), in0) == data.len();
        let full = out.len() == out.capacity();
        if status == Status::StreamEnd && !done {
            return Err(deflate_err("data after the end of the stream"));
        }
        if done && !full {
            return Ok(());
        }
        if !full && before == (d.total_in(), out.len()) {
            return Err(deflate_err("no progress"));
        }
    }
}

enum Encoder {
    Zstd(StreamCompressor),
    Deflate(Box<Compress>),
}

impl Encoder {
    fn new(codec: Codec) -> io::Result<Self> {
        Ok(match codec {
            Codec::Zstd => Encoder::Zstd(StreamCompressor::new()?),
            Codec::Deflate => Encoder::Deflate(Box::new(Compress::new(
                Compression::new(LEVEL as u32),
                false,
            ))),
        })
    }

    fn compress_into(&mut self, data: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
        match self {
            Encoder::Zstd(z) => z.compress_into(data, out),
            Encoder::Deflate(c) => deflate_into(c, data, out),
        }
    }

    /// Free the encoder; the bytes it returns must precede the channel's
    /// next frame (none for deflate).
    fn finish(self) -> io::Result<Vec<u8>> {
        match self {
            Encoder::Zstd(z) => z.finish(),
            Encoder::Deflate(_) => Ok(Vec::new()),
        }
    }

    /// Heap bytes held by a zstd context (deflate state is not counted).
    fn heap_size(&self) -> usize {
        match self {
            Encoder::Zstd(z) => z.heap_size(),
            Encoder::Deflate(_) => 0,
        }
    }
}

enum Decoder {
    Zstd(StreamDecompressor),
    Deflate(Box<Decompress>),
}

impl Decoder {
    fn new(codec: Codec) -> io::Result<Self> {
        Ok(match codec {
            Codec::Zstd => Decoder::Zstd(StreamDecompressor::new()?),
            Codec::Deflate => Decoder::Deflate(Box::new(Decompress::new(false))),
        })
    }

    fn decompress_into(&mut self, data: &[u8], max: usize, out: &mut Vec<u8>) -> io::Result<()> {
        match self {
            Decoder::Zstd(z) => z.decompress_into(data, max, out),
            Decoder::Deflate(d) => inflate_into(d, data, max, out),
        }
    }

    fn heap_size(&self) -> usize {
        match self {
            Decoder::Zstd(z) => z.heap_size(),
            Decoder::Deflate(_) => 0,
        }
    }
}

struct EncSlot {
    enc: Encoder,
    last_used: Instant,
}

/// One codec state per channel, created lazily. Output goes through one
/// scratch buffer, and each result is copied out at its exact size.
/// `default()` uses zstd.
#[derive(Default)]
pub struct ChannelCodecs {
    codec: Codec,
    enc: HashMap<u16, EncSlot>,
    /// Epilogues of parked encoders, sent ahead of the channel's next frame.
    parked: HashMap<u16, Vec<u8>>,
    dec: HashMap<u16, Decoder>,
    scratch: Vec<u8>,
}

impl ChannelCodecs {
    pub fn new(codec: Codec) -> Self {
        Self {
            codec,
            ..Self::default()
        }
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    pub fn compress(&mut self, channel: u16, data: &[u8]) -> io::Result<Vec<u8>> {
        self.scratch.clear();
        if let Some(tail) = self.parked.remove(&channel) {
            self.scratch.extend_from_slice(&tail);
        }
        let slot = match self.enc.entry(channel) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(EncSlot {
                enc: Encoder::new(self.codec)?,
                last_used: Instant::now(),
            }),
        };
        slot.last_used = Instant::now();
        slot.enc.compress_into(data, &mut self.scratch)?;
        Ok(self.take_scratch())
    }

    pub fn decompress(&mut self, channel: u16, data: &[u8]) -> io::Result<Vec<u8>> {
        self.scratch.clear();
        let dec = match self.dec.entry(channel) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(Decoder::new(self.codec)?),
        };
        dec.decompress_into(data, MAX_DECOMPRESSED, &mut self.scratch)?;
        Ok(self.take_scratch())
    }

    fn take_scratch(&mut self) -> Vec<u8> {
        let out = self.scratch.as_slice().to_vec();
        if self.scratch.capacity() > SCRATCH_KEEP {
            self.scratch = Vec::with_capacity(SCRATCH_KEEP);
        }
        out
    }

    /// End and free every encoder unused for `idle`. Call it from a timer
    /// (the writer's ping tick) with [`ENCODER_IDLE`].
    pub fn park_idle(&mut self, idle: Duration) -> io::Result<()> {
        let now = Instant::now();
        let stale: Vec<u16> = self
            .enc
            .iter()
            .filter(|(_, s)| now.duration_since(s.last_used) >= idle)
            .map(|(ch, _)| *ch)
            .collect();
        for ch in stale {
            if let Some(slot) = self.enc.remove(&ch) {
                let tail = slot.enc.finish()?;
                if !tail.is_empty() {
                    self.parked.insert(ch, tail);
                }
            }
        }
        Ok(())
    }

    /// Live compression contexts.
    pub fn encoder_count(&self) -> usize {
        self.enc.len()
    }

    /// Heap bytes held by all zstd contexts (deflate state is not counted).
    pub fn heap_size(&self) -> usize {
        self.enc.values().map(|s| s.enc.heap_size()).sum::<usize>()
            + self.dec.values().map(|d| d.heap_size()).sum::<usize>()
    }

    /// Build one encoded binary frame for `channel`, compressing `data` with
    /// the channel's stream when `compress` is set. `extra` is OR-ed into the
    /// flags (`flags::END`).
    pub fn encode_frame(
        &mut self,
        channel: u16,
        data: &[u8],
        compress: bool,
        extra: u8,
    ) -> io::Result<Bytes> {
        let (fl, payload) = if compress {
            (
                flags::COMPRESSED,
                Bytes::from(self.compress(channel, data)?),
            )
        } else {
            (0, Bytes::copy_from_slice(data))
        };
        Ok(Frame {
            flags: fl | extra,
            channel,
            payload,
        }
        .encode())
    }

    /// A frame's payload, decompressed with its channel's stream when the
    /// frame is compressed.
    pub fn decode_payload(&mut self, f: &Frame) -> io::Result<Bytes> {
        if f.is_compressed() {
            Ok(Bytes::from(self.decompress(f.channel, &f.payload)?))
        } else {
            Ok(f.payload.clone())
        }
    }

    /// Live decompression contexts (one per channel that received a compressed frame).
    pub fn decoder_count(&self) -> usize {
        self.dec.len()
    }

    pub fn has_decoder(&self, channel: u16) -> bool {
        self.dec.contains_key(&channel)
    }

    /// Keep only the decoders whose channel passes `keep` (free ended uploads).
    pub fn retain_decoders(&mut self, mut keep: impl FnMut(u16) -> bool) {
        self.dec.retain(|ch, _| keep(*ch));
    }

    /// Drop a channel's contexts when its subscription closes.
    pub fn close(&mut self, channel: u16) {
        self.enc.remove(&channel);
        self.parked.remove(&channel);
        self.dec.remove(&channel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_roundtrip_and_context_helps() -> io::Result<()> {
        let mut c = ChannelCodecs::default();
        let mut d = ChannelCodecs::default();
        let line = b"   Compiling paseo-core v0.1.0 (/home/user/rust/crates/core)\n";
        let first = c.compress(1, line)?;
        let second = c.compress(1, line)?;
        assert!(
            second.len() < first.len() / 2,
            "second frame should reuse context"
        );
        assert_eq!(d.decompress(1, &first)?, line);
        assert_eq!(d.decompress(1, &second)?, line);
        let big = vec![b'x'; 300_000];
        let z = c.compress(2, &big)?;
        assert_eq!(d.decompress(2, &z)?, big);
        Ok(())
    }

    #[test]
    fn frame_helpers_roundtrip() -> io::Result<()> {
        let mut c = ChannelCodecs::default();
        let mut d = ChannelCodecs::default();
        for compress in [false, true] {
            let raw = c.encode_frame(3, b"hello", compress, flags::END)?;
            let f = Frame::decode(&raw).ok_or(io::ErrorKind::InvalidData)?;
            assert_eq!(f.channel, 3);
            assert!(f.is_end());
            assert_eq!(f.is_compressed(), compress);
            assert_eq!(d.decode_payload(&f)?, &b"hello"[..]);
        }
        Ok(())
    }

    #[test]
    fn decoders_are_counted_and_freed() -> io::Result<()> {
        let mut c = ChannelCodecs::default();
        let mut d = ChannelCodecs::default();
        for ch in [0, 5, 9] {
            let z = c.compress(ch, b"x")?;
            d.decompress(ch, &z)?;
        }
        assert_eq!(d.decoder_count(), 3);
        assert!(d.has_decoder(5));
        d.retain_decoders(|ch| ch != 5);
        assert!(!d.has_decoder(5));
        d.close(9);
        assert_eq!(d.decoder_count(), 1);
        Ok(())
    }

    fn terminal_line(i: usize) -> String {
        format!(
            "line {i} \x1b[32mCompiling\x1b[0m crate-{} v0.{}.0 (/home/u/p/x{})\n",
            i % 37,
            i % 5,
            i % 13
        )
    }

    /// Per-channel encoder heap for 100 busy channels. Run with `--nocapture`
    /// to see the numbers; the old setting (level 3, windowLog 20) is measured
    /// alongside for comparison.
    #[test]
    fn encoder_heap_per_channel() -> io::Result<()> {
        let mut c = ChannelCodecs::default();
        let mut d = ChannelCodecs::default();
        for ch in 0..100u16 {
            for i in 0..50 {
                let line = terminal_line(i);
                let z = c.compress(ch, line.as_bytes())?;
                assert_eq!(d.decompress(ch, &z)?, line.as_bytes());
            }
        }
        assert_eq!(c.encoder_count(), 100);
        let enc_per = c.heap_size() / 100;
        let dec_per = d.heap_size() / 100;

        let mut old = CCtx::create();
        old.set_parameter(CParameter::CompressionLevel(3))
            .map_err(zerr)?;
        old.set_parameter(CParameter::WindowLog(20)).map_err(zerr)?;
        let mut out = Vec::new();
        let mut input = InBuffer::around(b"warm up");
        let mut ob = OutBuffer::around(&mut out);
        old.compress_stream2(&mut ob, &mut input, ZSTD_EndDirective::ZSTD_e_flush)
            .map_err(zerr)?;
        println!(
            "zstd heap per channel: encoder {enc_per} B (was {} B), decoder {dec_per} B",
            old.sizeof()
        );
        assert!(enc_per < 1_100_000, "encoder {enc_per} B per channel");
        assert!(dec_per < 700_000, "decoder {dec_per} B per channel");

        c.park_idle(Duration::ZERO)?;
        assert_eq!(c.encoder_count(), 0);
        assert_eq!(c.heap_size(), 0);
        Ok(())
    }

    #[test]
    fn parked_encoder_resumes_with_a_new_zstd_frame() -> io::Result<()> {
        let mut c = ChannelCodecs::default();
        let mut d = ChannelCodecs::default();
        let a = c.compress(4, b"before park")?;
        assert_eq!(d.decompress(4, &a)?, b"before park");
        c.park_idle(Duration::from_secs(3600))?;
        assert_eq!(c.encoder_count(), 1, "recently used encoders stay");
        c.park_idle(Duration::ZERO)?;
        assert_eq!(c.encoder_count(), 0);
        for _ in 0..2 {
            let b = c.compress(4, b"after park")?;
            assert_eq!(d.decompress(4, &b)?, b"after park");
        }
        // A channel closed while parked starts clean.
        c.park_idle(Duration::ZERO)?;
        c.close(4);
        d.close(4);
        let e = c.compress(4, b"reopened")?;
        assert_eq!(d.decompress(4, &e)?, b"reopened");
        Ok(())
    }

    #[test]
    fn decoder_accepts_a_1mib_window() -> io::Result<()> {
        let mut wide = CCtx::create();
        wide.set_parameter(CParameter::WindowLog(20))
            .map_err(zerr)?;
        let data = vec![b'y'; 600_000];
        let mut z = Vec::new();
        let mut input = InBuffer::around(&data);
        loop {
            z.reserve(64 << 10);
            let pos = z.len();
            let mut ob = OutBuffer::around_pos(&mut z, pos);
            let left = wide
                .compress_stream2(&mut ob, &mut input, ZSTD_EndDirective::ZSTD_e_flush)
                .map_err(zerr)?;
            if left == 0 && input.pos() == data.len() {
                break;
            }
        }
        assert_eq!(ChannelCodecs::default().decompress(1, &z)?, data);
        Ok(())
    }

    #[test]
    fn decompress_output_is_capped() -> io::Result<()> {
        let big = vec![0u8; 4 << 20];
        let mut z = Vec::new();
        StreamCompressor::new()?.compress_into(&big, &mut z)?;
        assert!(z.len() < 64 << 10, "zeros compress well");
        let mut out = Vec::new();
        let mut d = StreamDecompressor::new()?;
        assert!(d.decompress_into(&z, 1 << 20, &mut out).is_err());
        out.clear();
        let mut d = StreamDecompressor::new()?;
        d.decompress_into(&z, 4 << 20, &mut out)?;
        assert_eq!(out.len(), big.len());
        Ok(())
    }

    #[test]
    fn negotiate_prefers_zstd() {
        assert_eq!(Codec::negotiate(&["deflate", "zstd"]), Some(Codec::Zstd));
        assert_eq!(Codec::negotiate(&["zstd"]), Some(Codec::Zstd));
        assert_eq!(Codec::negotiate(&["br", "deflate"]), Some(Codec::Deflate));
        assert_eq!(Codec::negotiate::<&str>(&[]), None);
        assert_eq!(Codec::negotiate(&["gzip"]), None);
        assert_eq!(Codec::Deflate.name(), "deflate");
    }

    #[test]
    fn deflate_streaming_roundtrip_and_context_helps() -> io::Result<()> {
        let mut c = ChannelCodecs::new(Codec::Deflate);
        let mut d = ChannelCodecs::new(Codec::Deflate);
        let line = b"   Compiling paseo-core v0.1.0 (/home/user/rust/crates/core)\n";
        let first = c.compress(1, line)?;
        let second = c.compress(1, line)?;
        assert!(
            second.len() < first.len() / 2,
            "second frame should reuse context ({} vs {})",
            second.len(),
            first.len()
        );
        // A sync flush ends every frame with an empty stored block.
        assert!(first.ends_with(&[0, 0, 0xff, 0xff]));
        assert_eq!(d.decompress(1, &first)?, line);
        assert_eq!(d.decompress(1, &second)?, line);
        let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let z = c.compress(2, &big)?;
        assert_eq!(d.decompress(2, &z)?, big);
        assert_eq!(d.decompress(1, &c.compress(1, b"")?)?, b"");
        for i in 0..200 {
            let l = terminal_line(i);
            assert_eq!(
                d.decompress(3, &c.compress(3, l.as_bytes())?)?,
                l.as_bytes()
            );
        }
        Ok(())
    }

    #[test]
    fn parked_deflate_encoder_continues_the_stream() -> io::Result<()> {
        let mut c = ChannelCodecs::new(Codec::Deflate);
        let mut d = ChannelCodecs::new(Codec::Deflate);
        let a = c.compress(4, b"before park")?;
        assert_eq!(d.decompress(4, &a)?, b"before park");
        c.park_idle(Duration::ZERO)?;
        assert_eq!(c.encoder_count(), 0);
        for _ in 0..3 {
            let b = c.compress(4, b"after park, after park")?;
            assert_eq!(d.decompress(4, &b)?, b"after park, after park");
            c.park_idle(Duration::ZERO)?;
        }
        Ok(())
    }

    #[test]
    fn deflate_output_is_capped_and_garbage_fails() -> io::Result<()> {
        let big = vec![0u8; 4 << 20];
        let mut c = ChannelCodecs::new(Codec::Deflate);
        let z = c.compress(1, &big)?;
        assert!(z.len() < 64 << 10, "zeros compress well");
        let mut out = Vec::new();
        let mut d = Decompress::new(false);
        assert!(inflate_into(&mut d, &z, 1 << 20, &mut out).is_err());
        out.clear();
        let mut d = Decompress::new(false);
        inflate_into(&mut d, &z, 4 << 20, &mut out)?;
        assert_eq!(out.len(), big.len());
        let mut d = ChannelCodecs::new(Codec::Deflate);
        assert!(d.decompress(1, &[0xff; 64]).is_err());
        Ok(())
    }
}
