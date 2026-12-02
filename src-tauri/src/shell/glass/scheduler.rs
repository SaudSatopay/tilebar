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
    /// [`HOLD_STILL`], or every [`HOLD_MAX_INTERVAL`] while it never settles; and never two
    /// renders closer than [`HOLD_MAX_INTERVAL`], the settle render included (controller ruling,
    /// fix round 1: a caret blinking near the dock settles every 530 ms).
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
/// [`Policy::Hold`]: the shortest gap between two renders, whether the backdrop settles or not.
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
        self.dirty_since.get_or_insert(now);
        self.last_change = Some(now);
        match self.policy {
            Policy::Live => match self.last_render {
                Some(t) if now.saturating_duration_since(t) < LIVE_CAP => {
                    Action::ArmTimer(LIVE_CAP - now.saturating_duration_since(t))
                }
                _ => self.render(now),
            },
            Policy::Hold => self.hold(now),
        }
    }

    /// [`Policy::Hold`]: when the pending change is due. The settle render comes [`HOLD_STILL`]
    /// after the last change; while the backdrop never settles, one comes every
    /// [`HOLD_MAX_INTERVAL`] from the last render (or from the start of the change, if later);
    /// and no render comes within [`HOLD_MAX_INTERVAL`] of the last one.
    fn hold_due(&self) -> Option<Instant> {
        let since = self.dirty_since?;
        let last_change = self.last_change.unwrap_or(since);
        let never_settles = self.last_render.map_or(since, |t| t.max(since)) + HOLD_MAX_INTERVAL;
        let settled = last_change + HOLD_STILL;
        let settled = self.last_render.map_or(settled, |t| settled.max(t + HOLD_MAX_INTERVAL));
        Some(settled.min(never_settles))
    }

    fn hold(&mut self, now: Instant) -> Action {
        match self.hold_due() {
            None => Action::Nothing,
            Some(due) if now >= due => self.render(now),
            Some(due) => Action::ArmTimer(due - now),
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
            Policy::Hold => self.hold(now),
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

    /// A render done outside this policy (a build's first frame, a dock resize). It counts toward
    /// the cap, but the backdrop change it didn't show stays pending.
    pub fn note_render(&mut self, now: Instant) {
        self.last_render = Some(now);
    }

    fn render(&mut self, now: Instant) -> Action {
        self.last_render = Some(now);
        self.dirty_since = None;
        Action::Render
    }
}

/// Why the glass failed, for [`Recovery`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The GPU went away (device removed or reset, a TDR).
    DeviceLost,
    /// The capture can't report dirty regions on this Windows build. The glass would render on
    /// every change, so it never runs.
    Unsupported,
    /// Anything else: a call failed, or the capture's size doesn't match the monitor.
    Other,
}

/// How long the glass must run after presenting before a failure counts as a new episode.
pub const STABLE_RUN: Duration = Duration::from_secs(30);
/// The waits before the 1st, 2nd and 3rd rebuild of an episode; after that it gives up.
pub const RETRY_LADDER: [Duration; 3] = [Duration::from_secs(1), Duration::from_secs(5), Duration::from_secs(30)];

/// When the glass rebuilds after failures (fix round 1, I4): after [`RETRY_LADDER`]'s waits, then
/// it gives up and stays on the tint until a display, style, lock or power change. A rebuild that
/// presents doesn't reset the ladder (a persistent fault would loop); only running for
/// [`STABLE_RUN`] does. [`Failure::Unsupported`] gives up at once, for good.
#[derive(Debug, Default)]
pub struct Recovery {
    failures: u32,
    presented_at: Option<Instant>,
    gave_up: bool,
    unsupported: bool,
}

impl Recovery {
    pub fn new() -> Self {
        Recovery::default()
    }

    /// The current build presented its first frame at `now`.
    pub fn on_presented(&mut self, now: Instant) {
        self.presented_at = Some(now);
    }

    /// The glass failed at `now`. Returns how long to wait before rebuilding, or `None`: stay on
    /// the tint until [`on_external`](Self::on_external) says otherwise.
    pub fn on_failure(&mut self, now: Instant, kind: Failure) -> Option<Duration> {
        if kind == Failure::Unsupported {
            self.unsupported = true;
            self.gave_up = true;
            return None;
        }
        if self.presented_at.take().is_some_and(|t| now.saturating_duration_since(t) >= STABLE_RUN) {
            self.failures = 0;
        }
        self.failures += 1;
        let delay = RETRY_LADDER.get(self.failures as usize - 1).copied();
        self.gave_up = delay.is_none();
        delay
    }

    /// A display, style, lock or power change: whether to rebuild now.
    pub fn on_external(&mut self) -> bool {
        if self.unsupported {
            return false;
        }
        if self.gave_up {
            self.gave_up = false;
            self.failures = 0;
        }
        true
    }

    pub fn gave_up(&self) -> bool {
        self.gave_up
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
        // Once it stops: one more, 150 ms after the last change but never within 1 s of the last
        // render (the cap holds for the settle render too).
        assert_eq!(settled, vec![(last_frame + HOLD_STILL).max(*moving.last().unwrap() + HOLD_MAX_INTERVAL)]);
    }

    #[test]
    fn hold_caps_settled_renders_at_one_per_second() {
        let mut s = GlassScheduler::new(Policy::Hold);
        let t0 = Instant::now();
        // A caret blinking near the dock: a change every 530 ms, each followed by 150 ms of
        // stillness. Uncapped, that rendered every 530 ms (~0.4 % of total CPU).
        let renders = drive(&mut s, t0, 530 * MS, 10_000 * MS);
        for pair in renders.windows(2) {
            assert!(pair[1] - pair[0] >= HOLD_MAX_INTERVAL, "renders closer than 1 s: {renders:?}");
        }
        assert!(renders.len() <= 10, "{} renders in 10 s: {renders:?}", renders.len());
        // The last change (at 9540 ms) is shown by the last render.
        assert!(*renders.last().unwrap() >= 9540 * MS + HOLD_STILL, "{renders:?}");
    }

    #[test]
    fn hold_trailing_render_after_last_change() {
        let mut s = GlassScheduler::new(Policy::Hold);
        let t0 = Instant::now();
        assert_eq!(s.on_frame(t0, true), Action::ArmTimer(HOLD_STILL));
        assert_eq!(s.on_tick(t0 + 150 * MS), Action::Render);
        // Another change 400 ms in: still after 150 ms, but the cap holds it to 1 s after the
        // last render.
        assert_eq!(s.on_frame(t0 + 400 * MS, true), Action::ArmTimer(750 * MS));
        assert_eq!(s.on_tick(t0 + 1150 * MS), Action::Render);
        // Truly settled: nothing more.
        assert_eq!(s.on_tick(t0 + 3000 * MS), Action::Nothing);
        // A change long after the last render renders 150 ms after it, as before.
        assert_eq!(s.on_frame(t0 + 5000 * MS, true), Action::ArmTimer(HOLD_STILL));
        assert_eq!(s.on_tick(t0 + 5150 * MS), Action::Render);
    }

    #[test]
    fn an_out_of_band_render_counts_toward_the_cap() {
        let mut s = GlassScheduler::new(Policy::Hold);
        let t0 = Instant::now();
        // A dock resize rendered the last crop at t0; a change right after waits for the cap.
        s.note_render(t0);
        assert_eq!(s.on_frame(t0 + 100 * MS, true), Action::ArmTimer(900 * MS));
        assert_eq!(s.on_tick(t0 + 1000 * MS), Action::Render);
    }

    #[test]
    fn device_removed_signal_falls_back_then_recreates() {
        let mut s = GlassScheduler::new(POLICY);
        let mut r = Recovery::new();
        let t0 = Instant::now();
        // Running and presented; then a TDR at rest signals device removal, with no render.
        r.on_presented(t0);
        assert!(matches!(s.on_frame(t0 + 10 * MS, true), Action::ArmTimer(_)));
        assert_eq!(s.on_failure(), Action::FallBackToTint, "the tint comes back at once");
        assert_eq!(r.on_failure(t0 + 20 * MS, Failure::DeviceLost), Some(RETRY_LADDER[0]));
        assert_eq!(s.on_tick(t0 + 500 * MS), Action::Nothing, "nothing renders while failed");
        // The rebuild after the backoff resumes the glass.
        assert_eq!(s.on_recreated(), Action::Resume);
        let t1 = t0 + 20 * MS + RETRY_LADDER[0];
        let mut a = s.on_frame(t1, true);
        if let Action::ArmTimer(d) = a {
            a = s.on_tick(t1 + d);
        }
        assert_eq!(a, Action::Render);
    }

    #[test]
    fn recreate_loop_backs_off_and_gives_up() {
        let mut r = Recovery::new();
        let mut t = Instant::now();
        // Each rebuild presents, then fails again 2 s later (a persistent size mismatch, a
        // flapping device): a successful rebuild does not reset the ladder.
        for expected in [Some(RETRY_LADDER[0]), Some(RETRY_LADDER[1]), Some(RETRY_LADDER[2]), None] {
            r.on_presented(t);
            t += 2000 * MS;
            assert_eq!(r.on_failure(t, Failure::Other), expected);
            t += expected.unwrap_or(Duration::ZERO);
        }
        assert!(r.gave_up());
        // Given up: stays on the tint until a display, style or lock change starts a new ladder.
        assert!(r.on_external());
        assert!(!r.gave_up());
        assert_eq!(r.on_failure(t, Failure::Other), Some(RETRY_LADDER[0]));
        // A stable run starts a new episode.
        r.on_presented(t + RETRY_LADDER[0]);
        let later = t + RETRY_LADDER[0] + STABLE_RUN;
        assert_eq!(r.on_failure(later, Failure::DeviceLost), Some(RETRY_LADDER[0]));
        // Mid-ladder, an external change rebuilds at once without resetting the ladder.
        assert!(r.on_external());
        assert_eq!(r.on_failure(later + 100 * MS, Failure::Other), Some(RETRY_LADDER[1]));
    }

    #[test]
    fn no_dirty_regions_means_tint() {
        use super::super::capture::{require_dirty_regions, NoDirtyRegions};
        // The capture refuses to start without dirty regions …
        assert!(require_dirty_regions(Ok(())).is_ok());
        let refused = windows::core::Error::from(windows::core::HRESULT(0x8000_4001_u32 as i32));
        assert!(matches!(require_dirty_regions(Err(refused)), Err(NoDirtyRegions)));
        // … and the glass gives up at once, with no retries, and no external change revives it:
        // it would render on every change.
        let mut r = Recovery::new();
        let t0 = Instant::now();
        assert_eq!(r.on_failure(t0, Failure::Unsupported), None);
        assert!(r.gave_up());
        assert!(!r.on_external());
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
