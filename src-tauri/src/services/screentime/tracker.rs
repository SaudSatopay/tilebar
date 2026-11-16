//! Attributes time to the foreground app. Pure: callers say what happened and when.

use chrono::{DateTime, Duration, Local};

/// Idle means no keyboard or mouse input for longer than this (spec §5.5).
pub const IDLE_THRESHOLD_MS: u64 = 180_000;

/// One stretch of active time in one app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub app: String,
    pub start: DateTime<Local>,
    pub end: DateTime<Local>,
}

/// Whether the user counts as away: no input for over three minutes, and nothing playing (a
/// video or a call is active use without input).
pub fn is_idle(idle_ms: u64, media_playing: bool) -> bool {
    idle_ms > IDLE_THRESHOLD_MS && !media_playing
}

/// The start of the local hour containing `t`.
fn hour_floor(t: DateTime<Local>) -> DateTime<Local> {
    use chrono::Timelike;
    t - Duration::seconds(i64::from(t.minute() * 60 + t.second())) - Duration::nanoseconds(i64::from(t.nanosecond()))
}

/// Splits `start..end` at local hour boundaries: `(hour start, whole seconds in that hour)`,
/// pieces that round to zero seconds dropped.
pub fn split_by_hour(start: DateTime<Local>, end: DateTime<Local>) -> Vec<(DateTime<Local>, u32)> {
    let mut out = Vec::new();
    let mut from = start;
    while from < end {
        let hour = hour_floor(from);
        let to = end.min(hour + Duration::hours(1));
        let secs = (to - from).num_milliseconds().saturating_add(500) / 1000;
        if secs > 0 {
            out.push((hour, u32::try_from(secs).unwrap_or(u32::MAX)));
        }
        from = to;
    }
    out
}

/// Which app is in front and since when, minus the time the user was away.
#[derive(Default)]
pub struct Tracker {
    /// The app in front, running or not.
    app: Option<String>,
    /// When the running segment began; none while nothing is in front or the user is away.
    since: Option<DateTime<Local>>,
    inactive: bool,
    done: Vec<Segment>,
    /// End of the last closed segment: a back-dated event never reaches before it.
    closed_at: Option<DateTime<Local>>,
}

impl Tracker {
    pub fn on_foreground(&mut self, app: &str, at: DateTime<Local>) {
        if self.app.as_deref() == Some(app) {
            return;
        }
        self.close(at);
        self.app = Some(app.to_owned());
        if !self.inactive {
            self.since = Some(self.not_before_closed(at));
        }
    }

    /// The user went away (idle, locked, asleep): time stops counting.
    pub fn on_inactive(&mut self, at: DateTime<Local>) {
        if self.inactive {
            return;
        }
        self.close(at);
        self.inactive = true;
    }

    /// The user is back; the app that was in front counts again from `at`.
    pub fn on_active(&mut self, at: DateTime<Local>) {
        if !self.inactive {
            return;
        }
        self.inactive = false;
        if self.app.is_some() {
            self.since = Some(self.not_before_closed(at));
        }
    }

    /// Closes the running segment at `at` (it restarts there) and returns everything finished.
    pub fn take_segments(&mut self, at: DateTime<Local>) -> Vec<Segment> {
        self.close(at);
        if self.app.is_some() && !self.inactive {
            self.since = Some(self.not_before_closed(at));
        }
        std::mem::take(&mut self.done)
    }

    /// Time from `from` to `to` is not counted (the clock jumped, or the machine slept unseen):
    /// the running segment ends at `from` and, if the user is present, restarts at `to`. Unlike
    /// the back-dating guard, `to` may be earlier than `from` (clock set back).
    pub fn skip(&mut self, from: DateTime<Local>, to: DateTime<Local>) {
        self.close(from);
        self.closed_at = None;
        if self.app.is_some() && !self.inactive {
            self.since = Some(to);
        }
    }

    fn not_before_closed(&self, at: DateTime<Local>) -> DateTime<Local> {
        self.closed_at.map_or(at, |c| c.max(at))
    }

    fn close(&mut self, at: DateTime<Local>) {
        let (Some(app), Some(start)) = (self.app.clone(), self.since.take()) else { return };
        if at > start {
            self.done.push(Segment { app, start, end: at });
            self.closed_at = Some(at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t(h: u32, m: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 11, 16, h, m, 0).unwrap()
    }

    fn secs(segs: &[Segment], app: &str) -> i64 {
        segs.iter().filter(|s| s.app == app).map(|s| (s.end - s.start).num_seconds()).sum()
    }

    #[test]
    fn split_within_hour() {
        assert_eq!(split_by_hour(t(10, 10), t(10, 40)), vec![(t(10, 0), 1800)]);
    }

    #[test]
    fn split_across_hours() {
        assert_eq!(split_by_hour(t(10, 50), t(11, 5)), vec![(t(10, 0), 600), (t(11, 0), 300)]);
    }

    #[test]
    fn split_across_many_hours_and_empty_ranges() {
        let got = split_by_hour(t(9, 30), t(12, 15));
        assert_eq!(got, vec![(t(9, 0), 1800), (t(10, 0), 3600), (t(11, 0), 3600), (t(12, 0), 900)]);
        assert!(split_by_hour(t(10, 0), t(10, 0)).is_empty());
        assert!(split_by_hour(t(11, 0), t(10, 0)).is_empty());
    }

    #[test]
    fn idle_threshold_is_three_minutes() {
        assert!(!is_idle(180_000, false));
        assert!(is_idle(180_001, false));
    }

    #[test]
    fn media_playback_counts_as_active() {
        assert!(!is_idle(600_000, true));
    }

    #[test]
    fn inactive_time_is_not_counted() {
        let mut tr = Tracker::default();
        tr.on_foreground("A", t(10, 0));
        tr.on_inactive(t(10, 10));
        tr.on_active(t(10, 20));
        let segs = tr.take_segments(t(10, 30));
        assert_eq!(secs(&segs, "A"), 1200);
    }

    #[test]
    fn switching_apps_splits_the_time() {
        let mut tr = Tracker::default();
        tr.on_foreground("A", t(10, 0));
        tr.on_foreground("B", t(10, 5));
        tr.on_foreground("A", t(10, 8));
        let segs = tr.take_segments(t(10, 10));
        assert_eq!((secs(&segs, "A"), secs(&segs, "B")), ((300 + 120) as i64, 180));
    }

    #[test]
    fn same_app_again_does_not_restart_it() {
        let mut tr = Tracker::default();
        tr.on_foreground("A", t(10, 0));
        tr.on_foreground("A", t(10, 5));
        let segs = tr.take_segments(t(10, 10));
        assert_eq!(segs.len(), 1);
        assert_eq!(secs(&segs, "A"), 600);
    }

    #[test]
    fn take_keeps_the_running_segment_going() {
        let mut tr = Tracker::default();
        tr.on_foreground("A", t(10, 0));
        assert_eq!(secs(&tr.take_segments(t(10, 10)), "A"), 600);
        assert_eq!(secs(&tr.take_segments(t(10, 25)), "A"), 900);
    }

    #[test]
    fn foreground_while_inactive_starts_counting_on_return() {
        let mut tr = Tracker::default();
        tr.on_foreground("A", t(10, 0));
        tr.on_inactive(t(10, 10));
        tr.on_foreground("B", t(10, 15));
        tr.on_active(t(10, 20));
        let segs = tr.take_segments(t(10, 30));
        assert_eq!((secs(&segs, "A"), secs(&segs, "B")), (600, 600));
    }

    #[test]
    fn nothing_in_front_counts_nothing_and_repeats_are_harmless() {
        let mut tr = Tracker::default();
        tr.on_active(t(9, 0));
        assert!(tr.take_segments(t(9, 30)).is_empty());
        tr.on_foreground("A", t(10, 0));
        tr.on_inactive(t(10, 10));
        tr.on_inactive(t(10, 12));
        tr.on_active(t(10, 20));
        tr.on_active(t(10, 21));
        assert_eq!(secs(&tr.take_segments(t(10, 30)), "A"), 1200);
    }

    #[test]
    fn a_back_dated_event_never_overlaps_time_already_closed() {
        let mut tr = Tracker::default();
        tr.on_foreground("A", t(10, 0));
        tr.on_inactive(t(10, 10));
        // Resumed "at 10:05", before the inactive point: counts from 10:10, not 10:05.
        tr.on_active(t(10, 5));
        assert_eq!(secs(&tr.take_segments(t(10, 20)), "A"), 600 + 600);
    }

    #[test]
    fn skip_ends_the_segment_at_the_last_good_time_and_restarts_at_the_new_one() {
        let mut tr = Tracker::default();
        tr.on_foreground("A", t(10, 0));
        tr.skip(t(10, 10), t(11, 0));
        assert_eq!(secs(&tr.take_segments(t(11, 5)), "A"), 600 + 300);
    }

    #[test]
    fn skip_backwards_restarts_at_the_earlier_time() {
        let mut tr = Tracker::default();
        tr.on_foreground("A", t(10, 0));
        tr.skip(t(10, 10), t(9, 0));
        assert_eq!(secs(&tr.take_segments(t(9, 5)), "A"), 600 + 300);
    }

    #[test]
    fn skip_while_inactive_stays_inactive() {
        let mut tr = Tracker::default();
        tr.on_foreground("A", t(10, 0));
        tr.on_inactive(t(10, 10));
        tr.skip(t(10, 20), t(11, 0));
        assert_eq!(secs(&tr.take_segments(t(11, 5)), "A"), 600);
    }

    #[test]
    fn an_inactive_point_before_the_segment_start_drops_it() {
        let mut tr = Tracker::default();
        tr.on_foreground("A", t(10, 10));
        tr.on_inactive(t(10, 5));
        tr.on_active(t(10, 20));
        assert_eq!(secs(&tr.take_segments(t(10, 30)), "A"), 600);
    }
}
