// SPDX-License-Identifier: AGPL-3.0-only
//! Animation clocks, easing, and glide distances.
//!
//! This module owns *when* a value changes: elapsed time, easing, and how far a
//! glide still has to travel. It knows nothing about windows, textures, pages,
//! or the document. The UI samples it once per frame and applies the result to
//! geometry; `gpu` then composites the draw list that comes out.
//!
//! Keeping the clock here keeps the two concerns from leaking into each other:
//! a rendering change never has to reason about timing, and a timing change
//! never has to touch the compositor.

use std::time::{Duration, Instant};

/// The shared ease-in-out curve: a gentle start, a short glide, and a gentle
/// landing. Both the page turn and the outline re-centering use it so motion
/// in the window feels like one system.
pub fn ease_in_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t.powi(3)
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
    }
}

/// A running animation clock.
///
/// `progress` returns `None` once the duration is spent, so the caller can land
/// the animation on its exact end value instead of sampling a value that is
/// already past the end.
#[derive(Clone, Copy, Debug)]
pub struct Timeline {
    started: Instant,
    duration: Duration,
}

impl Timeline {
    pub fn new(duration: Duration) -> Self {
        Self {
            started: Instant::now(),
            duration,
        }
    }

    /// Eased progress in `[0, 1)`, or `None` when the timeline is done.
    pub fn progress(&self, now: Instant) -> Option<f32> {
        let elapsed = now.saturating_duration_since(self.started);
        if elapsed >= self.duration {
            return None;
        }
        let t = elapsed.as_secs_f32() / self.duration.as_secs_f32();
        Some(ease_in_out(t))
    }
}

/// A critically damped spring for following a moving UI target.
///
/// Retargeting only changes the destination: position and velocity are kept,
/// so repeated key presses extend one motion instead of restarting a curve.
/// That is what keeps a held arrow key from pumping the whole panel back and
/// forth. The exact critically damped solution is frame-rate independent, so a
/// dropped frame does not change the feel.
#[derive(Clone, Copy, Debug)]
pub struct Spring {
    position: f32,
    velocity: f32,
    target: f32,
    last: Instant,
    omega: f32,
}

impl Spring {
    pub fn new(position: f32, target: f32, omega: f32) -> Self {
        Self {
            position,
            velocity: 0.0,
            target,
            last: Instant::now(),
            omega: omega.max(0.001),
        }
    }

    /// Move the destination without disturbing the current motion.
    pub fn retarget(&mut self, target: f32) {
        self.target = target;
    }

    pub fn target(&self) -> f32 {
        self.target
    }

    pub fn is_settled(&self) -> bool {
        (self.target - self.position).abs() <= SPRING_SETTLE_DISTANCE
            && self.velocity.abs() <= SPRING_SETTLE_SPEED
    }

    /// Advance to `now` and return the new position.
    pub fn advance(&mut self, now: Instant) -> f32 {
        let dt = now
            .saturating_duration_since(self.last)
            .as_secs_f32()
            .clamp(0.0, MAX_FRAME_SECONDS);
        self.last = now;
        if dt <= 0.0 {
            return self.position;
        }
        // Exact critically damped step: `x` is the offset from the target.
        let x = self.position - self.target;
        let decay = (-self.omega * dt).exp();
        let temp = (self.velocity + self.omega * x) * dt;
        self.position = self.target + (x + temp) * decay;
        self.velocity = (self.velocity - self.omega * temp) * decay;
        self.position
    }
}

/// CSSOM View leaves the smooth-scroll curve to the user agent (`scroll-behavior:
/// smooth`). The tail is a deformed Torricelli trumpet rather than an
/// exponential: the remaining distance is the horn's finite "volume", so it
/// falls as `1 / (1 + t/tau)^2`. The first pixels appear immediately, but the
/// long, thin tail keeps the moving text inside the eye's tracking range and
/// avoids the abrupt stop that would pull attention away from the page. The
/// time constant is shorter than the old exponential one because the horn's
/// tail is longer, keeping the felt duration similar.
const SCROLL_GLIDE_TAU: f32 = 0.02;
/// Cap the glide speed so a full-screen step glides instead of teleporting.
/// Keeping this below a fast flick also keeps moving glyphs legible.
const SCROLL_GLIDE_MAX_SPEED: f32 = 2400.0;
/// Finish a glide once less than this many bitmap pixels remain.
const SCROLL_GLIDE_SNAP: f32 = 0.5;
/// Ignore a stalled frame's elapsed time beyond this, so a compositor hitch
/// cannot turn into one huge jump.
const MAX_FRAME_SECONDS: f32 = 0.05;
/// A spring closer than this to its target and slower than this speed counts
/// as settled; the caller can then snap the last fraction of a pixel.
const SPRING_SETTLE_DISTANCE: f32 = 0.25;
const SPRING_SETTLE_SPEED: f32 = 1.0;

/// In-flight smooth scroll for key and wheel steps.
///
/// Only the distance left to travel is stored, not absolute coordinates: a
/// recenter may slide the rendered window and rebase its offsets mid-glide,
/// while each frame still applies a relative delta to the current position.
/// `total` is the starting distance of the current horn curve; the next
/// remainder is derived from `remaining / total`, so the curve stays
/// incremental and needs no elapsed-time clock.
pub struct ScrollGlide {
    remaining: f32,
    total: f32,
    last: Instant,
}

impl ScrollGlide {
    pub fn new(distance: f32) -> Self {
        Self {
            remaining: distance,
            total: distance.abs(),
            last: Instant::now(),
        }
    }

    /// Extend the running curve without rebasing its clock: the distance added
    /// now is consumed by the next frame over that frame's real elapsed time,
    /// so key auto-repeat keeps a steady rate.
    pub fn add(&mut self, delta: f32) {
        self.remaining += delta;
        self.total = self.total.max(self.remaining.abs());
    }

    /// Direction of travel: `1` forward, `-1` backward, `0` at rest.
    pub fn direction(&self) -> f32 {
        self.remaining.signum()
    }

    /// Advance by one frame.
    ///
    /// `available` is the distance the preloaded strip can still move and
    /// `viewport` is one screen; inertia never spends more than the rendered
    /// window or one viewport, whichever is smaller. A spent glide may still
    /// carry a final step, so the caller applies `delta` before dropping it.
    pub fn advance(&mut self, now: Instant, available: f32, viewport: f32) -> GlideFrame {
        if self.remaining == 0.0 || available <= 0.0 {
            return GlideFrame::DONE;
        }
        let dt = now
            .saturating_duration_since(self.last)
            .as_secs_f32()
            .clamp(0.0, MAX_FRAME_SECONDS);
        self.last = now;
        if dt <= 0.0 {
            return GlideFrame::IDLE;
        }
        let (remaining, total) =
            clamp_glide_to_window(self.remaining, self.total, available, viewport);
        if remaining == 0.0 {
            return GlideFrame::DONE;
        }
        self.remaining = remaining;
        self.total = total;
        let (delta, rest) = glide_frame(self.remaining, self.total, dt);
        self.remaining = rest;
        GlideFrame {
            delta,
            done: rest == 0.0,
        }
    }
}

/// One frame's worth of a scroll glide.
#[derive(Clone, Copy, Debug)]
pub struct GlideFrame {
    /// Distance to apply to the document this frame.
    pub delta: f32,
    /// Whether the glide is spent and should be dropped after applying
    /// `delta`.
    pub done: bool,
}

impl GlideFrame {
    const DONE: Self = Self {
        delta: 0.0,
        done: true,
    };
    const IDLE: Self = Self {
        delta: 0.0,
        done: false,
    };
}

/// Keep an in-flight glide inside the rendered window.
///
/// `available` is the distance the preloaded strip can still move and
/// `viewport` is one screen; the smaller of the two is the inertial budget.
/// A glide that asks for more is restarted from the budget so its first frame
/// still responds immediately instead of arriving pre-aged.
fn clamp_glide_to_window(remaining: f32, total: f32, available: f32, viewport: f32) -> (f32, f32) {
    let limit = available.max(0.0).min(viewport.max(0.0));
    if limit <= 0.0 {
        return (0.0, 0.0);
    }
    if remaining.abs() > limit {
        (remaining.signum() * limit, limit)
    } else {
        (remaining, total.abs().max(remaining.abs()))
    }
}

/// One frame of the Torricelli-like scroll glide.
///
/// The remaining distance is the finite "volume" of a deformed Gabriel's horn:
/// `remaining(t) = total / (1 + t / tau)^2`, whose cross-section (the velocity)
/// falls as `1 / (1 + t / tau)^2`. This keeps the old ease-out's immediate
/// first pixels and adds a longer, thinner tail, so the eye can follow the
/// moving text instead of being caught by a hard stop. `total` is the
/// starting distance of the current curve; deriving the next remainder from
/// `remaining / total` keeps the frame computation incremental.
///
/// Returns the distance to apply this frame and the distance left afterwards.
/// A speed cap keeps a large step (a screen or a page) from looking like a
/// teleport on a slow frame, and the remainder snaps to zero so the glide
/// always terminates.
fn glide_frame(remaining: f32, total: f32, dt: f32) -> (f32, f32) {
    if remaining == 0.0 || dt <= 0.0 {
        return (0.0, remaining);
    }
    let direction = remaining.signum();
    let distance = remaining.abs();
    let total = total.abs().max(distance);
    let elapsed = (total / distance).sqrt();
    let next = total / (elapsed + dt / SCROLL_GLIDE_TAU).powi(2);
    let max_step = SCROLL_GLIDE_MAX_SPEED * dt;
    let mut step = (direction * (distance - next)).clamp(-max_step, max_step);
    let mut rest = remaining - step;
    if rest.abs() <= SCROLL_GLIDE_SNAP || rest.signum() != direction {
        step += rest;
        rest = 0.0;
    }
    (step, rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() <= 1.0e-3
    }

    #[test]
    fn ease_in_out_is_symmetric_and_monotonic() {
        assert!(close(ease_in_out(0.0), 0.0));
        assert!(close(ease_in_out(1.0), 1.0));
        assert!(close(ease_in_out(0.5), 0.5));
        let mut previous = 0.0;
        for step in 0..=20 {
            let value = ease_in_out(step as f32 / 20.0);
            assert!(value >= previous);
            previous = value;
        }
    }

    #[test]
    fn timeline_finishes_instead_of_sampling_past_the_end() {
        let timeline = Timeline::new(Duration::from_millis(10));
        let started = Instant::now();
        // A freshly created timeline is at the start.
        let progress = timeline.progress(started).unwrap();
        assert!(progress <= 0.01);
        // A zero-length timeline is already spent.
        assert!(Timeline::new(Duration::ZERO).progress(started).is_none());
    }

    #[test]
    fn spring_retargets_without_restarting_the_motion() {
        let mut spring = Spring::new(0.0, 100.0, 20.0);
        let mut now = Instant::now();
        let mut moving = 0.0;
        for _ in 0..6 {
            now += Duration::from_millis(16);
            moving = spring.advance(now);
        }
        assert!(moving > 0.0);

        // A new key press moves the destination further; the current position
        // and velocity continue, so the panel never lurches back to a stop.
        spring.retarget(200.0);
        now += Duration::from_millis(16);
        let next = spring.advance(now);
        assert!(next > moving);

        let mut position = next;
        let mut frames = 0;
        while !spring.is_settled() {
            now += Duration::from_millis(16);
            position = spring.advance(now);
            frames += 1;
            assert!(frames < 1_000, "spring did not settle");
        }
        assert!((position - 200.0).abs() <= SPRING_SETTLE_DISTANCE);
    }

    #[test]
    fn spring_is_frame_rate_independent() {
        let start = Instant::now();
        let mut slow = Spring::new(0.0, 100.0, 18.0);
        let mut fast = Spring::new(0.0, 100.0, 18.0);
        // Both springs must begin at the same instant; otherwise a scheduling
        // pause before the first frame is measured as part of the step, and a
        // long pause can hit the per-frame clamp differently.
        slow.last = start;
        fast.last = start;
        let mut slow_position = 0.0;
        for step in 1..=6 {
            slow_position = slow.advance(start + Duration::from_millis(16 * step));
        }
        let mut fast_position = 0.0;
        for step in 1..=24 {
            fast_position = fast.advance(start + Duration::from_millis(4 * step));
        }
        assert!(close(slow_position, fast_position));
    }

    #[test]
    fn scroll_glide_moves_toward_the_target_and_snaps_to_rest() {
        // A frame never overshoots and never reverses direction.
        let (step, rest) = glide_frame(120.0, 120.0, 1.0 / 120.0);
        assert!(step > 0.0 && step < 120.0);
        assert!(rest > 0.0 && rest < 120.0);
        assert!(close(step + rest, 120.0));

        let (up, _) = glide_frame(-120.0, 120.0, 1.0 / 120.0);
        assert!(close(up, -step));

        // Torricelli tail: after one tau the horn's volume is 1/4, after two
        // tau it is 1/9, and the thin tail outlives an exponential's. Keep the
        // step below the speed cap so this measures the curve itself.
        let (_, rest) = glide_frame(20.0, 20.0, SCROLL_GLIDE_TAU);
        assert!(close(rest, 5.0));
        let (_, rest) = glide_frame(20.0, 20.0, 2.0 * SCROLL_GLIDE_TAU);
        assert!(close(rest, 20.0 / 9.0));
        let (_, rest) = glide_frame(20.0, 20.0, 4.0 * SCROLL_GLIDE_TAU);
        assert!(rest > 20.0 * (-4.0f32).exp());
        // The speed cap keeps a big step from teleporting on a slow frame.
        let (step, rest) = glide_frame(10_000.0, 10_000.0, 0.05);
        assert!(step <= SCROLL_GLIDE_MAX_SPEED * 0.05 + 1.0e-3);
        assert!(rest > 0.0);
        // Repeated frames always terminate at exactly zero.
        let mut remaining = 60.0;
        for _ in 0..600 {
            let (_, rest) = glide_frame(remaining, 60.0, 1.0 / 60.0);
            remaining = rest;
            if remaining == 0.0 {
                break;
            }
        }
        assert_eq!(remaining, 0.0);
    }

    #[test]
    fn scroll_glide_is_spent_inside_the_preloaded_window() {
        // A flick cannot leave the rendered strip or travel more than one
        // screen, whichever is smaller.
        let (remaining, total) = clamp_glide_to_window(3_000.0, 3_000.0, 5_000.0, 900.0);
        assert!(close(remaining, 900.0));
        assert!(close(total, 900.0));

        let (remaining, total) = clamp_glide_to_window(3_000.0, 3_000.0, 400.0, 900.0);
        assert!(close(remaining, 400.0));
        assert!(close(total, 400.0));

        // A glide already inside the budget keeps its curve and direction.
        let (remaining, total) = clamp_glide_to_window(-300.0, 300.0, 400.0, 900.0);
        assert!(close(remaining, -300.0));
        assert!(close(total, 300.0));

        // No rendered lookahead means no inertia.
        let (remaining, total) = clamp_glide_to_window(300.0, 300.0, 0.0, 900.0);
        assert_eq!(remaining, 0.0);
        assert_eq!(total, 0.0);
    }

    #[test]
    fn scroll_glide_advances_and_then_stops() {
        let mut glide = ScrollGlide::new(120.0);
        assert_eq!(glide.direction(), 1.0);
        let mut now = Instant::now();
        let mut moved = 0.0;
        let mut frames = 0;
        loop {
            now += Duration::from_millis(16);
            let frame = glide.advance(now, 10_000.0, 900.0);
            moved += frame.delta;
            frames += 1;
            assert!(frames < 1_000, "glide did not terminate");
            if frame.done {
                break;
            }
        }
        assert!(close(moved, 120.0));

        // A glide with no rendered lookahead stops immediately.
        let mut glide = ScrollGlide::new(120.0);
        assert!(glide.advance(now, 0.0, 900.0).done);
    }
}
