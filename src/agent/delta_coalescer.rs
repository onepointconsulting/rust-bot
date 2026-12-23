//! Batches small streamed text deltas into fewer, larger chunks.
//!
//! Providers stream reasoning a few tokens at a time, and every chunk used to become its own
//! WebSocket frame. At several hundred tokens per second the browser re-renders the whole
//! transcript for each frame, falls minutes behind, and a `turn_aborted` frame queued behind
//! that backlog makes Stop look broken. [`DeltaCoalescer`] holds text back until enough has
//! built up or enough time has passed, so a client sees tens of updates a second instead of
//! hundreds, with no text lost.
//!
//! The coalescer is a plain state machine with the clock passed in, so it is easy to test;
//! it has no timer, so text held back is released by the next delta or by [`flush`].
//!
//! [`flush`]: DeltaCoalescer::flush

use std::time::{Duration, Instant};

/// Held-back text is released once it reaches this many bytes.
pub const DEFAULT_MAX_PENDING_BYTES: usize = 512;

/// Held-back text is released once this long has passed since the previous release.
pub const DEFAULT_MAX_HOLD: Duration = Duration::from_millis(75);

/// Buffers streamed deltas and releases them in batches.
#[derive(Debug)]
pub struct DeltaCoalescer {
    pending_text: String,
    last_release_at: Option<Instant>,
    max_pending_bytes: usize,
    max_hold: Duration,
}

impl Default for DeltaCoalescer {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_PENDING_BYTES, DEFAULT_MAX_HOLD)
    }
}

impl DeltaCoalescer {
    /// A coalescer that releases at `max_pending_bytes` of text or after `max_hold`.
    pub fn new(max_pending_bytes: usize, max_hold: Duration) -> Self {
        Self {
            pending_text: String::new(),
            last_release_at: None,
            max_pending_bytes,
            max_hold,
        }
    }

    /// Add `delta`, received at `now`. Returns the text to send now, if any.
    ///
    /// The first delta of a stream is released at once so the client shows activity
    /// straight away; later deltas are batched.
    pub fn push(&mut self, delta: &str, now: Instant) -> Option<String> {
        if delta.is_empty() {
            return None;
        }
        self.pending_text.push_str(delta);
        let held_long_enough = self
            .last_release_at
            .is_none_or(|released_at| now.saturating_duration_since(released_at) >= self.max_hold);
        let large_enough = self.pending_text.len() >= self.max_pending_bytes;
        if !(held_long_enough || large_enough) {
            return None;
        }
        self.last_release_at = Some(now);
        Some(std::mem::take(&mut self.pending_text))
    }

    /// Release whatever is held back and start afresh, so the next stream's first delta
    /// is again sent at once.
    pub fn flush(&mut self) -> Option<String> {
        self.last_release_at = None;
        (!self.pending_text.is_empty()).then(|| std::mem::take(&mut self.pending_text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coalescer() -> DeltaCoalescer {
        DeltaCoalescer::new(16, Duration::from_millis(100))
    }

    #[test]
    fn the_first_delta_is_released_at_once() {
        let mut coalescer = coalescer();
        assert_eq!(coalescer.push("Hi", Instant::now()).as_deref(), Some("Hi"));
    }

    #[test]
    fn later_deltas_are_held_until_the_hold_time_passes() {
        let mut coalescer = coalescer();
        let start = Instant::now();
        coalescer.push("a", start);
        assert_eq!(coalescer.push("b", start + Duration::from_millis(10)), None);
        assert_eq!(coalescer.push("c", start + Duration::from_millis(50)), None);
        assert_eq!(
            coalescer
                .push("d", start + Duration::from_millis(100))
                .as_deref(),
            Some("bcd")
        );
    }

    #[test]
    fn held_text_is_released_once_it_is_large_enough() {
        let mut coalescer = coalescer();
        let start = Instant::now();
        coalescer.push("first", start);
        assert_eq!(coalescer.push("0123456789", start), None);
        assert_eq!(
            coalescer.push("abcdef", start).as_deref(),
            Some("0123456789abcdef")
        );
    }

    #[test]
    fn flush_returns_what_is_held_and_restarts_the_stream() {
        let mut coalescer = coalescer();
        let start = Instant::now();
        coalescer.push("a", start);
        coalescer.push("b", start);
        assert_eq!(coalescer.flush().as_deref(), Some("b"));
        assert_eq!(coalescer.flush(), None);
        // A new stream's first delta goes out at once again.
        assert_eq!(coalescer.push("c", start).as_deref(), Some("c"));
    }

    #[test]
    fn empty_deltas_release_nothing() {
        let mut coalescer = coalescer();
        assert_eq!(coalescer.push("", Instant::now()), None);
        assert_eq!(coalescer.flush(), None);
    }

    #[test]
    fn no_text_is_lost_or_reordered() {
        let mut coalescer = DeltaCoalescer::default();
        let start = Instant::now();
        let mut sent = String::new();
        let mut expected = String::new();
        for index in 0..2_000u64 {
            let delta = format!("token{index} ");
            expected.push_str(&delta);
            let now = start + Duration::from_millis(index);
            sent.extend(coalescer.push(&delta, now));
        }
        sent.extend(coalescer.flush());
        assert_eq!(sent, expected);
    }

    #[test]
    fn a_fast_stream_is_sent_in_far_fewer_chunks() {
        // ~400 deltas a second, the rate of the DeepSeek loop that froze the web UI.
        let mut coalescer = DeltaCoalescer::default();
        let start = Instant::now();
        let released_chunks = (0..4_000u64)
            .filter_map(|index| {
                coalescer.push("word ", start + Duration::from_micros(index * 2_500))
            })
            .count();
        assert!(
            released_chunks <= 4_000 / 10,
            "expected at least a tenfold reduction, got {released_chunks} chunks"
        );
    }
}
