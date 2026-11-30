use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use crate::error::Result;

/// A taskbar that had to be hidden this many times within [`STUCK_WINDOW`] is considered stuck.
/// Explorer re-shows a stuck taskbar about every 400 ms, so a stuck one reaches this in ~2 s.
const STUCK_HIDES: usize = 5;
const STUCK_WINDOW: Duration = Duration::from_secs(3);
/// Hides closer together than this belong to the same show (the hide is async).
const MIN_HIDE_GAP: Duration = Duration::from_millis(150);
/// The recovery briefly takes the foreground, so never run it more often than this per taskbar.
const RECOVERY_COOLDOWN: Duration = Duration::from_secs(10);

/// OS contract of the taskbar module.
pub trait TaskbarSystem: Sized + Send + Sync {
    /// Builds the native struct. Never fails: no OS calls here.
    fn create() -> Self;

    /// Hides the native taskbars that are shown right now (one check of a hide pass).
    ///
    /// - `may_move_focus`: whether it may move the focus out of a focused taskbar, which keeps
    ///   it shown. Expensive, so it is only allowed until it was done once in the pass.
    /// - `still_hidden`: re-checked after slow steps, nothing is hidden once it returns `false`
    ///   (a restore arrived meanwhile).
    fn hide<F>(&self, may_move_focus: bool, still_hidden: F) -> Result<HideCheckOutcome>
    where
        F: Fn() -> bool;

    /// Shows the native taskbars again with their default behavior.
    fn restore(&self) -> Result<()>;
}

/// Result of a single hide check.
#[derive(Debug, Default, Clone, Copy)]
pub struct HideCheckOutcome {
    /// Whether the foreground focus had to be moved out of a focused taskbar.
    pub focus_moved: bool,
    /// Whether a stuck auto-hide taskbar was recovered, so the caller should restart the pass.
    pub recovered: bool,
}

/// Detects an auto-hide taskbar that the OS shell keeps re-showing.
///
/// When explorer reveals an auto-hide taskbar without activating it, it only hides it again
/// by sliding it away once the reveal is over. We hide the window with `SW_HIDE` before that
/// happens, so explorer can get stuck in its "revealed" state and show the taskbar again on
/// every auto-hide timer tick, which flickers behind Seelen UI forever.
#[derive(Debug, Default)]
pub struct ReshowTracker {
    hides: VecDeque<Instant>,
    last_recovery: Option<Instant>,
}

impl ReshowTracker {
    /// Records that the taskbar had to be hidden again. Returns true when it is stuck and a
    /// recovery is due.
    pub fn record_hide(&mut self, now: Instant) -> bool {
        if self
            .hides
            .back()
            .is_some_and(|last| now.duration_since(*last) < MIN_HIDE_GAP)
        {
            return false;
        }
        self.hides.push_back(now);
        while self
            .hides
            .front()
            .is_some_and(|first| now.duration_since(*first) > STUCK_WINDOW)
        {
            self.hides.pop_front();
        }

        if self.hides.len() < STUCK_HIDES
            || self
                .last_recovery
                .is_some_and(|last| now.duration_since(last) < RECOVERY_COOLDOWN)
        {
            return false;
        }
        self.hides.clear();
        self.last_recovery = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESHOW_PERIOD: Duration = Duration::from_millis(400);

    #[test]
    fn occasional_shows_are_not_stuck() {
        let mut tracker = ReshowTracker::default();
        let start = Instant::now();
        for i in 0..20 {
            assert!(!tracker.record_hide(start + Duration::from_secs(i)));
        }
    }

    #[test]
    fn repeated_hides_of_the_same_show_count_once() {
        // the async hide can take a couple of 50 ms attempts to land for one show
        let mut tracker = ReshowTracker::default();
        let start = Instant::now();
        for show in 0..10u64 {
            for attempt in 0..3u64 {
                let at = start + Duration::from_millis(show * 1000 + attempt * 50);
                assert!(!tracker.record_hide(at));
            }
        }
    }

    #[test]
    fn explorer_reshow_loop_is_stuck_and_recovery_has_cooldown() {
        let mut tracker = ReshowTracker::default();
        let start = Instant::now();
        let at = |n: u32| start + RESHOW_PERIOD * n;

        for n in 0..(STUCK_HIDES as u32 - 1) {
            assert!(!tracker.record_hide(at(n)));
        }
        assert!(tracker.record_hide(at(STUCK_HIDES as u32 - 1)));

        // still looping right after the recovery: wait for the cooldown
        let cooldown_hides = (RECOVERY_COOLDOWN.as_millis() / RESHOW_PERIOD.as_millis()) as u32;
        let mut recovered_again = None;
        for n in STUCK_HIDES as u32..STUCK_HIDES as u32 + cooldown_hides + STUCK_HIDES as u32 {
            if tracker.record_hide(at(n)) {
                recovered_again = Some(n);
                break;
            }
        }
        let n = recovered_again.expect("a still stuck taskbar must be recovered again");
        assert!(RESHOW_PERIOD * (n - (STUCK_HIDES as u32 - 1)) >= RECOVERY_COOLDOWN);
    }
}
