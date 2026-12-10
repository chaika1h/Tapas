//! Smooth presentation of live video frames (a jitter buffer).
//!
//! The cloud relay does not deliver frames at the camera's steady rate: TCP
//! and the relay batch them, and some cameras pack a whole second of video
//! into one PES packet, so frames come in bursts followed by gaps. Showing
//! each frame the moment it is decoded made motion jerky and the frame rate
//! swing, and a burst decoded faster than the screen repaints overwrote frames
//! before they were ever shown.
//!
//! [`Pacer`] queues decoded frames and hands them out at the stream's own
//! average frame interval, after holding back just enough video to ride out
//! the largest arrival gap seen recently (the Tapo app does the same). When
//! the network calms down, playback runs a few percent fast until the extra
//! delay is gone; when it gets worse, the next stall grows the buffer.
//!
//! The pacer is pure logic driven by explicit [`Instant`]s, so it is tested
//! without a clock; [`crate::stream`] runs it on a tokio task.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How far back arrivals count towards the frame-rate estimate.
const RATE_WINDOW: Duration = Duration::from_secs(4);
/// How far back arrival gaps count towards the buffer size.
const JITTER_WINDOW: Duration = Duration::from_secs(12);
/// How far back the buffer's low point is tracked to trim excess delay.
const LOW_WINDOW: Duration = Duration::from_secs(4);
/// Buffer before the first gap has been measured.
const START_DELAY: Duration = Duration::from_millis(250);
const MIN_DELAY: Duration = Duration::from_millis(120);
const MAX_DELAY: Duration = Duration::from_millis(2500);
/// Above the target, frames older than this are dropped (a long stall that
/// suddenly flushes, or a slow PC): better a jump than ever-growing delay.
const MAX_EXCESS: Duration = Duration::from_secs(3);
/// Video kept in hand at the buffer's low point, as a margin for late
/// frames; more than this is trimmed by playing slightly fast.
const SPARE: Duration = Duration::from_millis(250);
/// Playback speed-up while trimming excess delay (5 %, not noticeable).
const CATCH_UP: f64 = 0.95;

pub struct Pacer<T> {
    queue: VecDeque<T>,
    arrivals: VecDeque<Instant>,
    /// (when, gap before that arrival)
    gaps: VecDeque<(Instant, Duration)>,
    /// (when, frames left after showing one)
    lows: VecDeque<(Instant, usize)>,
    playing_since: Option<Instant>,
    next_due: Instant,
    shown_any: bool,
}

impl<T> Default for Pacer<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Pacer<T> {
    pub fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            arrivals: VecDeque::new(),
            gaps: VecDeque::new(),
            lows: VecDeque::new(),
            playing_since: None,
            next_due: Instant::now(),
            shown_any: false,
        }
    }

    /// Forgets everything (a new connection).
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// The stream's average time between frames.
    pub fn interval(&self) -> Duration {
        let n = self.arrivals.len();
        if n >= 3
            && let (Some(first), Some(last)) = (self.arrivals.front(), self.arrivals.back())
        {
            let span = *last - *first;
            if span >= Duration::from_millis(500) {
                return (span / (n as u32 - 1)).clamp(Duration::from_micros(16_667), Duration::from_secs(1));
            }
        }
        Duration::from_micros(66_667) // 15 fps, the cameras' usual rate
    }

    /// How much video is held back before playing: enough to cover the
    /// longest recent wait between frames.
    pub fn delay(&self) -> Duration {
        match self.gaps.iter().map(|g| g.1).max() {
            Some(gap) => (gap.mul_f64(1.1) + Duration::from_millis(40)).clamp(MIN_DELAY, MAX_DELAY),
            None => START_DELAY,
        }
    }

    fn buffered(&self) -> Duration {
        self.interval() * self.queue.len() as u32
    }

    pub fn push(&mut self, now: Instant, item: T) {
        if let Some(&last) = self.arrivals.back() {
            self.gaps.push_back((now, now.saturating_duration_since(last)));
        }
        self.arrivals.push_back(now);
        while self.arrivals.front().is_some_and(|&t| now.saturating_duration_since(t) > RATE_WINDOW) {
            self.arrivals.pop_front();
        }
        while self.gaps.front().is_some_and(|g| now.saturating_duration_since(g.0) > JITTER_WINDOW) {
            self.gaps.pop_front();
        }
        self.queue.push_back(item);

        let limit = self.delay() + MAX_EXCESS;
        if self.buffered() > limit {
            let keep = (self.delay().as_secs_f64() / self.interval().as_secs_f64()).ceil() as usize;
            let drop = self.queue.len().saturating_sub(keep.max(1));
            self.queue.drain(..drop);
            log::info!("live: dropped {drop} late frames to catch up");
        }
    }

    /// Returns the frame to show now, if any, and else when to ask again
    /// (`None`: not before the next [`Pacer::push`]).
    pub fn poll(&mut self, now: Instant) -> (Option<T>, Option<Instant>) {
        // The very first picture shows at once, so a stream still opens fast.
        if !self.shown_any {
            let item = self.queue.pop_front();
            self.shown_any = item.is_some();
            return (item, None);
        }
        if self.playing_since.is_none() {
            if self.queue.is_empty() || self.buffered() < self.delay() {
                return (None, None);
            }
            self.playing_since = Some(now);
            self.lows.clear();
            self.next_due = now;
        }
        if now < self.next_due {
            return (None, Some(self.next_due));
        }
        let Some(item) = self.queue.pop_front() else {
            // Ran dry: wait for a full buffer again (now sized for the gap
            // that just happened) rather than stutter frame by frame.
            self.playing_since = None;
            return (None, None);
        };

        let left = self.queue.len();
        self.lows.push_back((now, left));
        while self.lows.front().is_some_and(|l| now.saturating_duration_since(l.0) > LOW_WINDOW) {
            self.lows.pop_front();
        }
        let settled = self.playing_since.is_some_and(|t| now.saturating_duration_since(t) >= LOW_WINDOW);
        let low = self.lows.iter().map(|l| l.1).min().unwrap_or(0);
        let mut step = self.interval();
        if settled && step * low as u32 > SPARE {
            step = step.mul_f64(CATCH_UP);
        }
        // Stay on the grid, but never schedule into the past after a hiccup.
        self.next_due = (self.next_due + step).max(now + step / 2);
        (Some(item), None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds `arrivals` (ms from start) and polls every millisecond; returns
    /// when each frame was shown (ms).
    fn simulate(arrivals: &[u64], until_ms: u64) -> Vec<(u64, u64)> {
        let t0 = Instant::now();
        let mut p = Pacer::new();
        let mut shown = Vec::new();
        let mut next = 0;
        for ms in 0..until_ms {
            let now = t0 + Duration::from_millis(ms);
            while next < arrivals.len() && arrivals[next] <= ms {
                p.push(now, next as u64);
                next += 1;
            }
            while let (Some(f), _) = p.poll(now) {
                shown.push((ms, f));
            }
        }
        shown
    }

    fn gaps(shown: &[(u64, u64)], from_ms: u64) -> Vec<u64> {
        let times: Vec<u64> = shown.iter().filter(|s| s.0 >= from_ms).map(|s| s.0).collect();
        times.windows(2).map(|w| w[1] - w[0]).collect()
    }

    #[test]
    fn first_frame_shows_immediately() {
        let shown = simulate(&[5], 10);
        assert_eq!(shown, vec![(5, 0)]);
    }

    #[test]
    fn steady_stream_plays_steadily_in_order() {
        let arrivals: Vec<u64> = (0..300).map(|i| i * 66).collect();
        let shown = simulate(&arrivals, 21_000);
        assert!(shown.windows(2).all(|w| w[1].1 == w[0].1 + 1), "frames out of order or dropped");
        let g = gaps(&shown, 2_000);
        assert!(g.iter().all(|&d| (55..=80).contains(&d)), "uneven: {g:?}");
    }

    #[test]
    fn one_second_bursts_come_out_smooth() {
        // 15 fps camera whose frames arrive all at once every second, as with
        // a whole GOP in one PES packet.
        let arrivals: Vec<u64> = (0..15 * 30).map(|i| (i / 15) * 1000 + (i % 15)).collect();
        let shown = simulate(&arrivals, 31_000);
        let g = gaps(&shown, 6_000);
        assert!(g.len() > 300, "only {} frames shown", g.len());
        assert!(g.iter().all(|&d| (50..=90).contains(&d)), "stutter after settling: {:?}", g.iter().max());
        assert!(shown.windows(2).all(|w| w[1].1 > w[0].1));
    }

    #[test]
    fn jittery_stream_does_not_stutter() {
        // 15 fps with up to ±150 ms of arrival jitter (pseudo-random).
        let mut seed = 12345u64;
        let mut arrivals: Vec<u64> = (0..450)
            .map(|i| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (i * 66 + 150 + (seed >> 33) % 300).saturating_sub(150)
            })
            .collect();
        arrivals.sort_unstable();
        let shown = simulate(&arrivals, 31_000);
        let g = gaps(&shown, 5_000);
        assert!(g.iter().all(|&d| d <= 100), "stutter: {:?}", g.iter().max());
    }

    #[test]
    fn excess_delay_is_trimmed_after_a_stall() {
        // A 2 s stall that then flushes, followed by a steady stream: the
        // added delay should shrink back over time.
        let mut arrivals: Vec<u64> = (0..30).map(|i| i * 66).collect();
        arrivals.extend((0..30).map(|i| 4000 + i));
        arrivals.extend((0..600).map(|i| 4030 + i * 66));
        let t0 = Instant::now();
        let mut p = Pacer::new();
        let mut next = 0;
        for ms in 0..44_000u64 {
            let now = t0 + Duration::from_millis(ms);
            while next < arrivals.len() && arrivals[next] <= ms {
                p.push(now, ());
                next += 1;
            }
            while p.poll(now).0.is_some() {}
        }
        assert!(p.queue.len() <= 6 + (p.delay().as_millis() / 66) as usize, "still {} queued", p.queue.len());
    }
}
