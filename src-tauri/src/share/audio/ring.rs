//! Lock-free Single-Producer Single-Consumer (SPSC) ring buffer for real-time
//! audio callbacks, plus prime/underrun hysteresis (eliminating periodic 20%
//! silence chops).

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub struct SpscRing {
    buf: Box<[UnsafeCell<f32>]>,
    mask: usize,
    head: AtomicUsize, // read index (consumer)
    tail: AtomicUsize, // write index (producer)
    primed: AtomicBool,
    prime_threshold: AtomicUsize,
}

unsafe impl Send for SpscRing {}
unsafe impl Sync for SpscRing {}

impl SpscRing {
    /// Allocate a power-of-2 ring buffer of at least `min_cap` samples.
    pub fn new(min_cap: usize, prime_threshold: usize) -> Self {
        let cap = min_cap.max(64).next_power_of_two();
        let vec: Vec<UnsafeCell<f32>> = (0..cap).map(|_| UnsafeCell::new(0.0)).collect();
        Self {
            buf: vec.into_boxed_slice(),
            mask: cap - 1,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            primed: AtomicBool::new(false),
            prime_threshold: AtomicUsize::new(prime_threshold.clamp(64, cap / 2)),
        }
    }

    pub fn set_prime_threshold(&self, prime_threshold: usize) {
        let cap = self.buf.len();
        self.prime_threshold
            .store(prime_threshold.clamp(64, cap / 2), Ordering::Release);
    }

    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    pub fn len(&self) -> usize {
        let tail = self.tail.load(Ordering::Acquire);
        let head = self.head.load(Ordering::Acquire);
        tail.wrapping_sub(head)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        let tail = self.tail.load(Ordering::Acquire);
        self.head.store(tail, Ordering::Release);
        self.primed.store(false, Ordering::Release);
    }

    /// Producer-only: push interleaved samples. If buffer exceeds `max_keep`
    /// (latency cap), advances `head` safely? Note: in strict SPSC only consumer
    /// mutates `head`, so producer stops pushing when full and tracks drops.
    pub fn push_slice(&self, samples: &[f32]) -> usize {
        let cap = self.buf.len();
        let mut tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        let avail = cap.saturating_sub(tail.wrapping_sub(head));
        let n = samples.len().min(avail);
        for &s in &samples[..n] {
            unsafe {
                *self.buf[tail & self.mask].get() = s;
            }
            tail = tail.wrapping_add(1);
        }
        self.tail.store(tail, Ordering::Release);
        let prime = self.prime_threshold.load(Ordering::Relaxed);
        if !self.primed.load(Ordering::Relaxed)
            && tail.wrapping_sub(head) >= prime
        {
            self.primed.store(true, Ordering::Release);
        }
        n
    }

    /// Consumer-only: pop into `out`, applying `gain` (0.0..=1.0). Uses prime
    /// hysteresis: waits until `prime_threshold` samples are queued before
    /// starting playback, then plays continuously all the way down to 0
    /// before entering re-prime (never chopping while >0 samples remain!).
    pub fn pop_into(&self, out: &mut [f32], gain: f32) -> usize {
        let mut head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let available = tail.wrapping_sub(head);
        let prime = self.prime_threshold.load(Ordering::Relaxed);

        if !self.primed.load(Ordering::Acquire) {
            if available < prime {
                out.fill(0.0);
                return 0;
            }
            self.primed.store(true, Ordering::Release);
        }

        let n = out.len().min(available);
        for slot in &mut out[..n] {
            let s = unsafe { *self.buf[head & self.mask].get() };
            *slot = (s * gain).clamp(-1.0, 1.0);
            head = head.wrapping_add(1);
        }
        if n < out.len() {
            out[n..].fill(0.0);
            // True underrun: require re-prime on next batch.
            self.primed.store(false, Ordering::Release);
        }
        // Gentle drift trim: if latency grows > 75% capacity, drop excess oldest
        // samples from consumer side so latency stays bounded.
        let remaining = tail.wrapping_sub(head);
        let high_water = self.buf.len() * 3 / 4;
        if remaining > high_water {
            head = tail.wrapping_sub(prime);
        }
        self.head.store(head, Ordering::Release);
        n
    }
}
