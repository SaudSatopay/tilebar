//! When the glass renders (v2 spec §5.1 step 5): a pure policy over `Instant`s, so the rules are
//! unit-tested. The glass thread feeds it capture frames, timer ticks and device events, and does
//! what the returned [`Action`] says. It never renders at rest: a static backdrop delivers no
//! touching frames, so nothing ever asks for a render.

use std::time::{Duration, Instant};

/// How the glass follows a backdrop that keeps changing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    /// Re-render while the backdrop moves, at most every [`LIVE_CAP`], plus one trailing render
    /// after the last change. Kept, with its tests, for when the `Present` stall is solved.
    #[cfg_attr(not(test), expect(dead_code, reason = "Task B1 chose Hold; Live waits for a fix of the Present stall"))]
    Live,
    /// Hold the last image while the backdrop moves. Render once it has been still for
    /// [`HOLD_STILL`], and at most every [`HOLD_MAX_INTERVAL`] while it never settles.
    Hold,
}

/// The shipped policy. Task B1 (2026-12-01) found that every render costs ≈ 25 ms of CPU while a
/// capture session runs, whatever presents it (swap chain or DComp surface, one device or two),
/// so live redraws at 30 fps cost ≈ 3.4–4.2 % of total CPU: **HOLD**.
pub const POLICY: Policy = Policy::Hold;

/// [`Policy::Live`]: the shortest gap between two renders (30 fps).
pub const LIVE_CAP: Duration = Duration::from_millis(33);
/// [`Policy::Hold`]: how long the backdrop must stay unchanged before the glass re-renders.
pub const HOLD_STILL: Duration = Duration::from_millis(150);
/// [`Policy::Hold`]: the most often it renders while the backdrop never settles.
pub const HOLD_MAX_INTERVAL: Duration = Duration::from_secs(1);

/// What the glass thread does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Nothing,
    /// Render the latest crop now.
    Render,
    /// Call [`GlassScheduler::on_tick`] after this long (replaces any earlier timer).
    ArmTimer(Duration),
    /// Stop rendering and show the v1 CSS tint (`dock:glass {active:false}`).
    FallBackToTint,
    /// The device and capture are back: render again from the next touching frame.
    Resume,
}

#[derive(Debug)]
pub struct GlassScheduler {
    policy: Policy,
    /// After [`on_failure`](Self::on_failure), until [`on_recreated`](Self::on_recreated).
    failed: bool,
    last_render: Option<Instant>,
    /// The first touching frame not rendered yet: `Some` while the glass is out of date.
    dirty_since: Option<Instant>,
    /// The latest touching frame.
    last_change: Option<Instant>,
}

impl GlassScheduler {
    pub fn new(policy: Policy) -> Self {
        GlassScheduler { policy, failed: false, last_render: None, dirty_since: None, last_change: None }
    }

    /// A capture frame arrived at `now`; `touches` says whether it changed what is behind the dock
    /// (`capture::frame_touches_dock`).
    pub fn on_frame(&mut self, now: Instant, touches: bool) -> Action {
        if self.failed || !touches {
            return Action::Nothing;
        }
        let since = *self.dirty_since.get_or_insert(now);
        self.last_change = Some(now);
        match self.policy {
            Policy::Live => match self.last_render {
                Some(t) if now.saturating_duration_since(t) < LIVE_CAP => {
                    Action::ArmTimer(LIVE_CAP - now.saturating_duration_since(t))
                }
                _ => self.render(now),
            },
            Policy::Hold => {
                // Never settling: one render per interval, counted from the last render, or from
                // the start of this change if that came later.
                let from = self.last_render.map_or(since, |t| t.max(since));
                if now.saturating_duration_since(from) >= HOLD_MAX_INTERVAL {
                    self.render(now)
                } else {
                    Action::ArmTimer(HOLD_STILL)
                }
            }
        }
    }

    /// The timer armed by an earlier [`Action::ArmTimer`] fired at `now`.
    pub fn on_tick(&mut self, now: Instant) -> Action {
        if self.failed || self.dirty_since.is_none() {
            return Action::Nothing;
        }
        match self.policy {
            Policy::Live => {
                let gap = self.last_render.map_or(LIVE_CAP, |t| now.saturating_duration_since(t));
                if gap >= LIVE_CAP { self.render(now) } else { Action::ArmTimer(LIVE_CAP - gap) }
            }
            Policy::Hold => {
                let still = self.last_change.map_or(HOLD_STILL, |t| now.saturating_duration_since(t));
                if still >= HOLD_STILL { self.render(now) } else { Action::ArmTimer(HOLD_STILL - still) }
            }
        }
    }

    /// Capture or rendering failed (device removed, session lost, a GPU call failed).
    pub fn on_failure(&mut self) -> Action {
        self.failed = true;
        self.dirty_since = None;
        self.last_change = None;
        Action::FallBackToTint
    }

    /// The device, surface and capture were rebuilt after a failure or a display change.
    pub fn on_recreated(&mut self) -> Action {
        *self = GlassScheduler::new(self.policy);
        Action::Resume
    }

    fn render(&mut self, now: Instant) -> Action {
        self.last_render = Some(now);
        self.dirty_since = None;
        Action::Render
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// Touching frames every `step` from `t0` for `total`; returns the times it rendered.
    fn drive(s: &mut GlassScheduler, t0: Instant, step: Duration, total: Duration) -> Vec<Duration> {
        let mut renders = Vec::new();
        let mut timer: Option<Instant> = None;
        let mut t = Duration::ZERO;
        while t <= total {
            let now = t0 + t;
            // A due timer fires before the frame at the same instant.
            if let Some(at) = timer.filter(|at| *at <= now) {
                timer = None;
                match s.on_tick(at) {
                    Action::Render => renders.push(at - t0),
                    Action::ArmTimer(d) => timer = Some(at + d),
                    _ => {}
                }
            }
            match s.on_frame(now, true) {
                Action::Render => renders.push(t),
                Action::ArmTimer(d) => timer = Some(now + d),
                _ => {}
            }
            t += step;
        }
        // The backdrop is still from here on: let the timer run out.
        while let Some(at) = timer.take() {
            match s.on_tick(at) {
                Action::Render => renders.push(at - t0),
                Action::ArmTimer(d) => timer = Some(at + d),
                _ => {}
            }
        }
        renders
    }

    #[test]
    fn static_backdrop_never_renders() {
        for policy in [Policy::Hold, Policy::Live] {
            let mut s = GlassScheduler::new(policy);
            let t0 = Instant::now();
            for i in 0..100 {
                assert_eq!(s.on_tick(t0 + i * 10 * MS), Action::Nothing);
            }
            // Frames that don't touch the dock are the same as no frames.
            for i in 0..100 {
                assert_eq!(s.on_frame(t0 + i * 10 * MS, false), Action::Nothing);
                assert_eq!(s.on_tick(t0 + i * 10 * MS + 5 * MS), Action::Nothing);
            }
        }
    }

    #[test]
    fn hold_renders_after_150ms_still() {
        let mut s = GlassScheduler::new(Policy::Hold);
        let t0 = Instant::now();
        assert_eq!(s.on_frame(t0, true), Action::ArmTimer(HOLD_STILL));
        // Another change 40 ms later restarts the wait.
        assert_eq!(s.on_frame(t0 + 40 * MS, true), Action::ArmTimer(HOLD_STILL));
        // A stale timer from the first frame: only 110 ms still, wait the rest.
        assert_eq!(s.on_tick(t0 + 150 * MS), Action::ArmTimer(40 * MS));
        assert_eq!(s.on_tick(t0 + 190 * MS), Action::Render);
        // Nothing new since: no more renders.
        assert_eq!(s.on_tick(t0 + 400 * MS), Action::Nothing);
    }

    #[test]
    fn hold_renders_at_most_once_per_second_when_never_still() {
        let mut s = GlassScheduler::new(Policy::Hold);
        let t0 = Instant::now();
        // An animated wallpaper: a touching frame every 16 ms for 3.5 s (the last at 3488 ms), then still.
        let renders = drive(&mut s, t0, 16 * MS, 3500 * MS);
        let last_frame = 3488 * MS;
        let (moving, settled): (Vec<Duration>, Vec<Duration>) = renders.iter().partition(|t| **t <= last_frame);
        // While it moves: about one per second, never closer.
        assert_eq!(moving.len(), 3, "{renders:?}");
        assert!(moving[0] >= HOLD_MAX_INTERVAL, "{renders:?}");
        for pair in moving.windows(2) {
            assert!(pair[1] - pair[0] >= HOLD_MAX_INTERVAL, "renders too close: {renders:?}");
        }
        // Once it stops: one more, 150 ms after the last change.
        assert_eq!(settled, vec![last_frame + HOLD_STILL]);
    }

    #[test]
    fn live_caps_at_33ms_with_trailing_render() {
        let mut s = GlassScheduler::new(Policy::Live);
        let t0 = Instant::now();
        // A window dragged behind the dock at 100 Hz for 200 ms.
        let renders = drive(&mut s, t0, 10 * MS, 200 * MS);
        assert_eq!(renders[0], Duration::ZERO, "the first change renders at once");
        for pair in renders.windows(2) {
            assert!(pair[1] - pair[0] >= LIVE_CAP, "renders closer than the cap: {renders:?}");
        }
        // The last change (200 ms) is rendered after it, within one cap.
        let last = *renders.last().unwrap();
        assert!(last >= 200 * MS && last <= 200 * MS + LIVE_CAP, "{renders:?}");
        assert!(renders.len() >= 6 && renders.len() <= 8, "{renders:?}");
    }

    #[test]
    fn the_shipped_policy_is_hold_not_live() {
        assert_eq!(POLICY, Policy::Hold);
        // Live would render the first change at once; the shipped policy waits for stillness.
        let mut s = GlassScheduler::new(POLICY);
        let t0 = Instant::now();
        assert_eq!(s.on_frame(t0, true), Action::ArmTimer(HOLD_STILL));
        assert_ne!(s.on_frame(t0 + 34 * MS, true), Action::Render);
    }

    #[test]
    fn scheduler_failure_falls_back_to_tint() {
        let mut s = GlassScheduler::new(POLICY);
        let t0 = Instant::now();
        assert!(matches!(s.on_frame(t0, true), Action::ArmTimer(_)));
        assert_eq!(s.on_failure(), Action::FallBackToTint);
        // Failed: nothing renders, not even the change that was waiting.
        assert_eq!(s.on_tick(t0 + 500 * MS), Action::Nothing);
        assert_eq!(s.on_frame(t0 + 600 * MS, true), Action::Nothing);
        assert_eq!(s.on_tick(t0 + 2000 * MS), Action::Nothing);
    }

    #[test]
    fn scheduler_recovers_after_recreate() {
        for policy in [Policy::Hold, Policy::Live] {
            let mut s = GlassScheduler::new(policy);
            let t0 = Instant::now();
            s.on_failure();
            assert_eq!(s.on_recreated(), Action::Resume);
            // The next touching frame leads to a render again.
            let mut action = s.on_frame(t0 + 10 * MS, true);
            if let Action::ArmTimer(d) = action {
                action = s.on_tick(t0 + 10 * MS + d);
            }
            assert_eq!(action, Action::Render, "{policy:?}");
        }
    }
}
