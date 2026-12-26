use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use futures::stream::BoxStream;
use paseo_core::{ApiError, SubEvent, lock};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

pub const WINDOW: Duration = Duration::from_millis(5);
pub const FLUSH_BYTES: usize = 64 * 1024;
const EVENT_BYTES: usize = 256 * 1024;
pub const MIRROR_BYTES: usize = 64 * 1024;
pub const MIN_SUBSCRIBER_BYTES: usize = 2 * FLUSH_BYTES;
pub const HISTORY_BYTES: usize = 256 * 1024;
const CAN: u8 = 0x18;

pub struct Output {
    pub offset: u64,
    mirror: VecDeque<Bytes>,
    mirror_bytes: usize,
    skipped: bool,
    pub closed: bool,
    pending: Vec<u8>,
    last_flush: Option<Instant>,
    trailing: bool,
    subs: Vec<Weak<Queue>>,
    limit: usize,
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

    pub fn push(&mut self, data: &[u8], now: Instant) -> Option<Instant> {
        self.offset += data.len() as u64;
        self.pending.extend_from_slice(data);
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

    pub fn trailing_flush(&mut self, now: Instant) {
        self.trailing = false;
        if !self.pending.is_empty() {
            self.flush(now);
        }
    }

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
        self.subs
            .retain(|w| w.upgrade().is_some_and(|q| q.push(&b, limit)));
    }

    pub fn restore(&mut self, end: u64, tail: &[u8]) {
        self.offset = end;
        let tail = &tail[tail.len().saturating_sub(HISTORY_BYTES)..];
        if !tail.is_empty() {
            self.history_bytes = tail.len();
            self.history = VecDeque::from([Bytes::copy_from_slice(tail)]);
        }
    }

    pub fn skip_to(&mut self, offset: u64) {
        self.offset = offset;
        self.history.clear();
        self.history_bytes = 0;
        self.skipped = true;
    }

    pub fn subscribe(&mut self, now: Instant) -> Arc<Queue> {
        self.flush(now);
        let q = Arc::new(Queue::default());
        self.subs.push(Arc::downgrade(&q));
        q
    }
}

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
        assert_eq!(o.push(b"a", t0), None);
        assert_eq!(drain(&q), b"a");
        assert_eq!(o.push(b"b", t0 + WINDOW / 5), Some(t0 + WINDOW));
        assert_eq!(o.push(b"c", t0 + WINDOW / 2), None);
        assert!(drain(&q).is_empty());
        o.trailing_flush(t0 + WINDOW);
        assert!(matches!(q.pop(), Some(SubEvent::Bytes(b)) if &b[..] == b"bc"));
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
        o.push(b"!", t0 + WINDOW * 2 + Duration::from_millis(1));
        let q = o.resume(3, t0 + WINDOW * 3).expect("kept");
        assert_eq!(drain(&q), b"lo world!");
        o.push(b"more", t0 + WINDOW * 5);
        assert_eq!(drain(&q), b"more");
        let at_end = o.resume(o.offset, t0 + WINDOW * 6).expect("kept");
        assert!(drain(&at_end).is_empty());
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
        o.push(b"\x1b[", t0);
        assert!(screen.process(&o.take_mirror(usize::MAX)).reply.is_empty());
        let mut flood = vec![b'z'; 10];
        flood.extend_from_slice(b"6n");
        flood.extend_from_slice(&vec![b'z'; MIRROR_BYTES - 2]);
        o.push(&flood, t0);
        let bytes = o.take_mirror(usize::MAX);
        assert!(screen.process(&bytes).reply.is_empty());
        assert_eq!(&bytes[..3], b"\x186n");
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
        let first = o.take_mirror(MIRROR_BYTES - 1);
        assert_eq!(first[0], CAN);
        assert_eq!(first.len(), 1 + MIRROR_BYTES - 3);
        assert_eq!(o.take_mirror(MIRROR_BYTES), b"new");
        assert!(o.mirror_idle());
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
