//! Bounded SPSC audio queue. Each endpoint has a unique owner; a full queue
//! rejects new samples rather than overwriting unread data. No locks or
//! allocations on the sample path.
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

struct Shared {
    samples: Box<[AtomicU32]>,
    mask: usize,
    head: AtomicUsize,
    tail: AtomicUsize,
    overruns: AtomicUsize,
    underruns: AtomicUsize,
    discarded: AtomicUsize,
}

pub struct Producer(Arc<Shared>);
pub struct Consumer(Arc<Shared>);
pub struct QueueStats(Arc<Shared>);

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Counters {
    pub overruns: usize,
    pub underruns: usize,
    pub discarded: usize,
}

pub fn channel(capacity: usize) -> (Producer, Consumer, QueueStats) {
    let capacity = capacity.max(1).next_power_of_two();
    let shared = Arc::new(Shared {
        samples: (0..capacity).map(|_| AtomicU32::new(0)).collect(),
        mask: capacity - 1,
        head: AtomicUsize::new(0),
        tail: AtomicUsize::new(0),
        overruns: AtomicUsize::new(0),
        underruns: AtomicUsize::new(0),
        discarded: AtomicUsize::new(0),
    });
    (
        Producer(shared.clone()),
        Consumer(shared.clone()),
        QueueStats(shared),
    )
}

impl Producer {
    #[inline]
    pub fn push(&mut self, sample: f32) -> bool {
        let q = &self.0;
        let head = q.head.load(Ordering::Relaxed);
        let tail = q.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= q.samples.len() {
            q.overruns.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        q.samples[head & q.mask].store(sample.to_bits(), Ordering::Relaxed);
        q.head.store(head.wrapping_add(1), Ordering::Release);
        true
    }
}

impl Consumer {
    #[inline]
    pub fn pop(&mut self) -> Option<f32> {
        let q = &self.0;
        let tail = q.tail.load(Ordering::Relaxed);
        if tail == q.head.load(Ordering::Acquire) {
            q.underruns.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let sample = f32::from_bits(q.samples[tail & q.mask].load(Ordering::Relaxed));
        q.tail.store(tail.wrapping_add(1), Ordering::Release);
        Some(sample)
    }

    /// Only the consumer may discard stale backlog. Never advance past the
    /// published head; the producer cannot reuse slots until tail is released.
    pub fn trim_backlog(&mut self, limit: usize, keep: usize) {
        let q = &self.0;
        let tail = q.tail.load(Ordering::Relaxed);
        let available = q.head.load(Ordering::Acquire).wrapping_sub(tail);
        if available > limit {
            let dropped = available.saturating_sub(keep);
            q.tail.store(tail.wrapping_add(dropped), Ordering::Release);
            q.discarded.fetch_add(dropped, Ordering::Relaxed);
        }
    }
}

impl QueueStats {
    pub fn snapshot(&self) -> Counters {
        Counters {
            overruns: self.0.overruns.load(Ordering::Relaxed),
            underruns: self.0.underruns.load(Ordering::Relaxed),
            discarded: self.0.discarded.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_queue_preserves_unread_samples_and_counts_loss() {
        let (mut tx, mut rx, stats) = channel(4);
        for i in 0..4 {
            assert!(tx.push(i as f32));
        }
        assert!(!tx.push(99.0));
        for i in 0..4 {
            assert_eq!(rx.pop(), Some(i as f32));
        }
        assert_eq!(rx.pop(), None);
        assert_eq!(
            stats.snapshot(),
            Counters {
                overruns: 1,
                underruns: 1,
                discarded: 0
            }
        );
        for i in 0..100 {
            assert!(tx.push(i as f32));
            assert_eq!(rx.pop(), Some(i as f32));
        }
    }

    #[test]
    fn consumer_can_trim_stale_backlog() {
        let (mut tx, mut rx, stats) = channel(8);
        for i in 0..8 {
            assert!(tx.push(i as f32));
        }
        rx.trim_backlog(5, 3);
        assert_eq!(stats.snapshot().discarded, 5);
        assert_eq!(rx.pop(), Some(5.0));
        assert!(tx.push(8.0));
        for i in 6..9 {
            assert_eq!(rx.pop(), Some(i as f32));
        }
    }

    #[test]
    fn concurrent_transfer_preserves_order_across_wraps() {
        let (mut tx, mut rx, _) = channel(64);
        let writer = std::thread::spawn(move || {
            for i in 0..100_000 {
                while !tx.push(i as f32) {
                    std::thread::yield_now();
                }
            }
        });
        for i in 0..100_000 {
            loop {
                if let Some(v) = rx.pop() {
                    assert_eq!(v, i as f32);
                    break;
                }
                std::thread::yield_now();
            }
        }
        writer.join().unwrap();
    }
}
