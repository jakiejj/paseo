//! Terminal output fan-out: coalescing, bounded per-subscriber queues, and
//! the queue feeding the vt100 mirror (docs/terminal-performance.md).
//!
//! The PTY reader only queues bytes here; parsing is far slower than a busy
//! program writes (about 1 MB/s for `yes`), so the mirror parses on its own
//! thread from [`Output::take_mirror`]. That queue keeps the newest
//! [`MIRROR_BYTES`]: a mirror that falls further behind skips the oldest
//! bytes, losing some scrollback but keeping the screen current. Whoever
//! needs the mirror exact (capture, resize, a new subscriber's snapshot)
//! parses what is queued first.
//!
//! PTY reads are delivered in batches. The coalescer is a leading and
//! trailing throttle: the first chunk after a quiet [`WINDOW`] goes out at
//! once so keystroke echo is not delayed, later chunks wait for the window's
//! trailing flush or for [`FLUSH_BYTES`] to pile up.
//!
//! Each subscriber owns a queue bounded in bytes. A subscriber that falls more
//! than the bound behind (its connection is not draining) gets `Resync` and
//! its queue is dropped: it resubscribes for a fresh snapshot, and the PTY
//! never waits for it.
//!
//! The newest [`HISTORY_BYTES`] are kept, so a subscriber that knows how far
//! it got (a byte offset, the subscription's `seq`) can resume with only the
//! bytes after it instead of a screen replay.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use futures::stream::BoxStream;
use paseo_core::{ApiError, SubEvent, lock};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Coalescing window.
pub const WINDOW: Duration = Duration::from_millis(5);
/// Flush before the window ends once this much is pending.
pub const FLUSH_BYTES: usize = 64 * 1024;
/// Largest single `Bytes` event handed to a subscriber.
const EVENT_BYTES: usize = 256 * 1024;
/// Unparsed bytes kept for the mirror; it skips older ones. More than a
/// screenful, and little enough to parse at once when it must catch up.
pub const MIRROR_BYTES: usize = 64 * 1024;
/// Smallest per-subscriber bound: one flush holds up to [`FLUSH_BYTES`]
/// pending plus a 64 KiB pty read, and a bound below that would make every
/// subscriber resync on its first busy flush, again after each resubscribe.
pub const MIN_SUBSCRIBER_BYTES: usize = 2 * FLUSH_BYTES;
/// Output kept for resuming a subscription from a byte offset.
pub const HISTORY_BYTES: usize = 256 * 1024;
/// CAN: ends any escape sequence in progress, and does nothing on its own.
const CAN: u8 = 0x18;

pub struct Output {
    /// Bytes seen so far; a subscription's `seq` is this offset (D7 seam).
    pub offset: u64,
    /// Not yet parsed by the mirror, oldest first, at most [`MIRROR_BYTES`].
    mirror: VecDeque<Bytes>,
    mirror_bytes: usize,
    /// Bytes were skipped since the mirror last took some: the parser may be
    /// inside a sequence whose rest is gone.
    skipped: bool,
    /// The reader ended or the terminal was removed: the mirror thread stops
    /// once its queue is empty.
    pub closed: bool,
    /// Parsed but not yet delivered.
    pending: Vec<u8>,
    last_flush: Option<Instant>,
    /// A trailing flush is scheduled.
    trailing: bool,
    subs: Vec<Weak<Queue>>,
    /// Per-subscriber queue bound in bytes.
    limit: usize,
    /// The newest output, oldest first, at most [`HISTORY_BYTES`]; it ends
    /// at `offset`.
    history: VecDeque<Bytes>,
    history_bytes: usize,
}

#[derive(Default)]
pub struct Queue {
    state: Mutex<QueueState>,
    notify: Notify,
}

#[derive(Default)]
struct QueueState {
    chunks: VecDeque<Bytes>,
    bytes: usize,
    overflow: bool,
}

impl Queue {
    /// Queue a chunk; false once the subscriber overflowed.
    fn push(&self, b: &Bytes, limit: usize) -> bool {
        let mut s = lock(&self.state);
        if !s.overflow {
            s.bytes += b.len();
            if s.bytes > limit {
                s.chunks.clear();
                s.bytes = 0;
                s.overflow = true;
            } else {
                s.chunks.push_back(b.clone());
            }
        }
        let ok = !s.overflow;
        drop(s);
        self.notify.notify_one();
        ok
    }

    /// Everything queued as one event (up to [`EVENT_BYTES`]), or `Resync`.
    fn pop(&self) -> Option<SubEvent> {
        let mut s = lock(&self.state);
        if s.overflow {
            return Some(SubEvent::Resync);
        }
        let first = s.chunks.pop_front()?;
        let mut taken = first.len();
        let ev = if s
            .chunks
            .front()
            .is_none_or(|n| first.len() + n.len() > EVENT_BYTES)
        {
            first
        } else {
            let mut buf = BytesMut::from(&first[..]);
            while let Some(n) = s.chunks.front() {
                if buf.len() + n.len() > EVENT_BYTES {
                    break;
                }
                buf.extend_from_slice(n);
                taken += n.len();
                s.chunks.pop_front();
            }
            buf.freeze()
        };
        s.bytes -= taken;
        Some(SubEvent::Bytes(ev))
    }
}

impl Output {
    pub fn new(limit: usize) -> Self {
        Self {
            offset: 0,
            mirror: VecDeque::new(),
            mirror_bytes: 0,
            skipped: false,
            closed: false,
            pending: Vec::new(),
            last_flush: None,
            trailing: false,
            subs: Vec::new(),
            limit: limit.max(MIN_SUBSCRIBER_BYTES),
            history: VecDeque::new(),
            history_bytes: 0,
        }
    }

    /// Take a PTY chunk. Returns when to call [`Output::trailing_flush`] if a
    /// trailing flush must be scheduled.
    pub fn push(&mut self, data: &[u8], now: Instant) -> Option<Instant> {
        self.offset += data.len() as u64;
        self.pending.extend_from_slice(data);
        // One copy serves both: the history keeps more than the mirror.
        let tail = Bytes::copy_from_slice(&data[data.len().saturating_sub(HISTORY_BYTES)..]);
        let keep = tail.slice(tail.len().saturating_sub(MIRROR_BYTES)..);
        self.skipped |= keep.len() < data.len();
        self.mirror_bytes += keep.len();
        self.mirror.push_back(keep);
        self.history_bytes += tail.len();
        self.history.push_back(tail);
        trim(&mut self.history, &mut self.history_bytes, HISTORY_BYTES);
        self.skipped |= trim(&mut self.mirror, &mut self.mirror_bytes, MIRROR_BYTES);
        let due = self.last_flush.is_none_or(|t| now >= t + WINDOW);
        if due || self.pending.len() >= FLUSH_BYTES {
            self.flush(now);
            return None;
        }
        if self.trailing {
            return None;
        }
        self.trailing = true;
        Some(self.last_flush.map_or(now, |t| t + WINDOW))
    }

    pub fn mirror_idle(&self) -> bool {
        self.mirror.is_empty()
    }

    /// Up to `max` bytes (at least one chunk) for the mirror to parse,
    /// after a CAN when bytes were skipped, so a sequence cut short is not
    /// finished by unrelated bytes (and answered as a query).
    pub fn take_mirror(&mut self, max: usize) -> Vec<u8> {
        let mut buf = Vec::new();
        if std::mem::take(&mut self.skipped) {
            buf.push(CAN);
        }
        let start = buf.len();
        while let Some(c) = self.mirror.front()
            && (buf.len() == start || buf.len() - start + c.len() <= max)
        {
            buf.extend_from_slice(c);
            self.mirror_bytes -= c.len();
            self.mirror.pop_front();
        }
        buf
    }

    /// The scheduled trailing flush.
    pub fn trailing_flush(&mut self, now: Instant) {
        self.trailing = false;
        if !self.pending.is_empty() {
            self.flush(now);
        }
    }

    /// Deliver everything pending to every subscriber.
    pub fn flush(&mut self, now: Instant) {
        self.last_flush = Some(now);
        if self.pending.is_empty() {
            return;
        }
        self.subs.retain(|w| w.strong_count() > 0);
        if self.subs.is_empty() {
            self.pending.clear();
            return;
        }
        let b = Bytes::from(std::mem::take(&mut self.pending));
        let limit = self.limit;
        // An overflowed subscriber is gone: it resyncs.
        self.subs
            .retain(|w| w.upgrade().is_some_and(|q| q.push(&b, limit)));
    }

    /// A terminal recovered from its pty-holder after a daemon restart: the
    /// output so far ends at `end`, and `tail` is its newest bytes (already
    /// parsed into the mirror). Subscribers can resume from inside `tail`.
    pub fn restore(&mut self, end: u64, tail: &[u8]) {
        self.offset = end;
        let tail = &tail[tail.len().saturating_sub(HISTORY_BYTES)..];
        if !tail.is_empty() {
            self.history_bytes = tail.len();
            self.history = VecDeque::from([Bytes::copy_from_slice(tail)]);
        }
    }

    /// The holder skipped output this daemon never got (it fell behind the
    /// holder's ring): continue at `offset`. The history no longer lines up
    /// with offsets before it, so it is dropped, and the mirror resets its parser.
    pub fn skip_to(&mut self, offset: u64) {
        self.offset = offset;
        self.history.clear();
        self.history_bytes = 0;
        self.skipped = true;
    }

    /// A new subscriber. Pending bytes are delivered first, so the caller's
    /// snapshot (taken under the same lock, with the mirror caught up) and
    /// the queue line up exactly.
    pub fn subscribe(&mut self, now: Instant) -> Arc<Queue> {
        self.flush(now);
        let q = Arc::new(Queue::default());
        self.subs.push(Arc::downgrade(&q));
        q
    }
}

/// Drop the oldest bytes of `q` beyond `max`; true if any were dropped.
fn trim(q: &mut VecDeque<Bytes>, bytes: &mut usize, max: usize) -> bool {
    let trimmed = *bytes > max;
    while *bytes > max
        && let Some(front) = q.front_mut()
    {
        let excess = *bytes - max;
        if front.len() <= excess {
            *bytes -= front.len();
            q.pop_front();
        } else {
            *front = front.slice(excess..);
            *bytes -= excess;
        }
    }
    trimmed
}

impl Output {
    /// A subscriber resuming after byte `from`: its queue starts with the
    /// output since then. `None` when that is no longer kept (or `from` is
    /// ahead, or the rest would not fit the subscriber's bound): the caller
    /// sends a snapshot instead.
    pub fn resume(&mut self, from: u64, now: Instant) -> Option<Arc<Queue>> {
        let start = self.offset - self.history_bytes as u64;
        if from < start || from > self.offset || self.offset - from > self.limit as u64 {
            return None;
        }
        let q = self.subscribe(now);
        let mut skip = (from - start) as usize;
        for c in &self.history {
            if skip >= c.len() {
                skip -= c.len();
                continue;
            }
            q.push(&c.slice(skip..), self.limit);
            skip = 0;
        }
        Some(q)
    }
}

/// The subscriber's events: queued bytes, `Resync` after an overflow,
/// `Closed(not_found)` once the terminal is removed and its queue drained.
pub fn stream(q: Arc<Queue>, removed: CancellationToken) -> BoxStream<'static, SubEvent> {
    futures::stream::unfold(Some((q, removed)), |state| async move {
        let (q, removed) = state?;
        loop {
            match q.pop() {
                Some(SubEvent::Resync) => return Some((SubEvent::Resync, None)),
                Some(ev) => return Some((ev, Some((q, removed)))),
                None => {}
            }
            if removed.is_cancelled() {
                let closed = SubEvent::Closed(ApiError::not_found("terminal removed"));
                return Some((closed, None));
            }
            tokio::select! {
                _ = q.notify.notified() => {}
                _ = removed.cancelled() => {}
            }
        }
    })
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(limit: usize) -> Output {
        Output::new(limit)
    }

    fn drain(q: &Queue) -> Vec<u8> {
        let mut v = vec![];
        while let Some(SubEvent::Bytes(b)) = q.pop() {
            v.extend_from_slice(&b);
        }
        v
    }

    #[test]
    fn leading_then_trailing() {
        let t0 = Instant::now();
        let mut o = out(1 << 20);
        let q = o.subscribe(t0 - WINDOW * 2);
        // Idle: the first chunk goes out at once.
        assert_eq!(o.push(b"a", t0), None);
        assert_eq!(drain(&q), b"a");
        // Within the window: held, one trailing flush scheduled at the window's end.
        assert_eq!(o.push(b"b", t0 + WINDOW / 5), Some(t0 + WINDOW));
        assert_eq!(o.push(b"c", t0 + WINDOW / 2), None);
        assert!(drain(&q).is_empty());
        o.trailing_flush(t0 + WINDOW);
        // Both arrive as one event.
        assert!(matches!(q.pop(), Some(SubEvent::Bytes(b)) if &b[..] == b"bc"));
        // The size cap flushes without waiting.
        let big = vec![b'x'; FLUSH_BYTES];
        assert_eq!(o.push(&big, t0 + WINDOW + WINDOW / 5), None);
        assert_eq!(drain(&q).len(), FLUSH_BYTES);
        assert_eq!(o.offset, 2 + FLUSH_BYTES as u64 + 1);
    }

    #[test]
    fn resume_sends_what_followed_the_offset() {
        let t0 = Instant::now();
        let mut o = out(1 << 20);
        o.push(b"hello ", t0);
        o.push(b"world", t0 + WINDOW * 2);
        // Pending (not yet flushed) bytes count too.
        o.push(b"!", t0 + WINDOW * 2 + Duration::from_millis(1));
        let q = o.resume(3, t0 + WINDOW * 3).expect("kept");
        assert_eq!(drain(&q), b"lo world!");
        o.push(b"more", t0 + WINDOW * 5);
        assert_eq!(drain(&q), b"more");
        let at_end = o.resume(o.offset, t0 + WINDOW * 6).expect("kept");
        assert!(drain(&at_end).is_empty());
        // Ahead of the output: a snapshot.
        assert!(o.resume(o.offset + 1, t0 + WINDOW * 6).is_none());
    }

    #[test]
    fn resume_needs_the_bytes_still_kept() {
        let t0 = Instant::now();
        let mut o = out(1 << 20);
        let chunk = vec![b'x'; HISTORY_BYTES / 2];
        for i in 0..3u32 {
            o.push(&chunk, t0 + WINDOW * (2 * i));
        }
        let oldest = o.offset - HISTORY_BYTES as u64;
        assert!(o.resume(oldest - 1, t0 + WINDOW * 8).is_none());
        let q = o.resume(oldest, t0 + WINDOW * 8).expect("kept");
        assert_eq!(drain(&q).len(), HISTORY_BYTES);
        // More than the subscriber's bound behind: a snapshot, not a resync.
        let mut small = out(MIN_SUBSCRIBER_BYTES);
        small.push(&vec![b'x'; HISTORY_BYTES], t0);
        assert!(small.resume(0, t0 + WINDOW).is_none());
        assert!(small.resume(small.offset - 10, t0 + WINDOW).is_some());
    }

    #[test]
    fn subscribe_flushes_pending_into_the_snapshot_side() {
        let t0 = Instant::now();
        let mut o = out(1 << 20);
        let early = o.subscribe(t0);
        o.push(b"one", t0 + WINDOW);
        o.push(b"two", t0 + WINDOW + Duration::from_millis(1));
        // "two" is pending; a new subscriber gets it from the mirror's
        // queue (parsed into its snapshot), not its own.
        let late = o.subscribe(t0 + WINDOW + Duration::from_millis(2));
        assert!(drain(&late).is_empty());
        assert_eq!(drain(&early), b"onetwo");
        assert_eq!(o.take_mirror(usize::MAX), b"onetwo");
    }

    #[test]
    fn slow_subscriber_resyncs_without_holding_others() {
        let t0 = Instant::now();
        let mut o = out(MIN_SUBSCRIBER_BYTES);
        let slow = o.subscribe(t0);
        let fast = o.subscribe(t0);
        let chunk = vec![b'x'; FLUSH_BYTES];
        for i in 0..3u32 {
            o.push(&chunk, t0 + WINDOW * (i + 1));
            assert_eq!(drain(&fast).len(), FLUSH_BYTES);
        }
        assert!(matches!(slow.pop(), Some(SubEvent::Resync)));
    }

    #[test]
    fn a_tiny_buffer_still_holds_one_busy_flush() {
        // Pending just under the flush size, then a full pty read: one batch
        // of nearly 128 KiB, which a configured 1-byte bound must not refuse.
        let t0 = Instant::now();
        let mut o = out(1);
        let q = o.subscribe(t0);
        o.push(b"a", t0 + WINDOW);
        o.push(&vec![b'x'; FLUSH_BYTES - 1], t0 + WINDOW + WINDOW / 5);
        o.push(&vec![b'y'; 64 * 1024], t0 + WINDOW + WINDOW / 2);
        assert_eq!(drain(&q).len(), 1 + FLUSH_BYTES - 1 + 64 * 1024);
    }

    #[test]
    fn a_skip_cancels_the_sequence_the_mirror_was_in() {
        use crate::screen::Screen;
        let t0 = Instant::now();
        let mut o = out(1 << 20);
        let mut screen = Screen::new(80, 24, 0);
        // The mirror parsed up to the middle of a sequence...
        o.push(b"\x1b[", t0);
        assert!(screen.process(&o.take_mirror(usize::MAX)).reply.is_empty());
        // ...then fell behind: what is left starts with the tail of another
        // sequence, which must not complete `ESC [` into a cursor query.
        let mut flood = vec![b'z'; 10];
        flood.extend_from_slice(b"6n");
        flood.extend_from_slice(&vec![b'z'; MIRROR_BYTES - 2]);
        o.push(&flood, t0);
        let bytes = o.take_mirror(usize::MAX);
        assert!(screen.process(&bytes).reply.is_empty());
        assert_eq!(&bytes[..3], b"\x186n");
        // No skip, no CAN.
        o.push(b"ok", t0);
        assert_eq!(o.take_mirror(usize::MAX), b"ok");
    }

    #[test]
    fn mirror_queue_keeps_the_newest_bytes_in_batches() {
        let t0 = Instant::now();
        let mut o = out(1 << 20);
        o.push(b"old", t0);
        let big = vec![b'x'; MIRROR_BYTES];
        o.push(&big, t0);
        o.push(b"new", t0);
        // "old" and the oldest bytes of the big chunk were skipped (CAN
        // marks the gap).
        let first = o.take_mirror(MIRROR_BYTES - 1);
        assert_eq!(first[0], CAN);
        assert_eq!(first.len(), 1 + MIRROR_BYTES - 3);
        assert_eq!(o.take_mirror(MIRROR_BYTES), b"new");
        assert!(o.mirror_idle());
        // A chunk over the batch size still comes out whole.
        o.push(&big, t0);
        assert_eq!(o.take_mirror(10).len(), MIRROR_BYTES);
    }

    #[tokio::test]
    async fn stream_drains_then_closes_on_remove() {
        let t0 = Instant::now();
        let mut o = out(1 << 20);
        let removed = CancellationToken::new();
        let mut s = stream(o.subscribe(t0), removed.clone());
        o.push(b"bye", t0 + WINDOW);
        removed.cancel();
        assert!(matches!(s.next().await, Some(SubEvent::Bytes(b)) if &b[..] == b"bye"));
        assert!(matches!(s.next().await, Some(SubEvent::Closed(_))));
        assert!(s.next().await.is_none());
    }
}
