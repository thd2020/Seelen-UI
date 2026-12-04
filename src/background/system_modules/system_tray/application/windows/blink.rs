//! Tracks system tray icons that blink to request attention (e.g. WeChat, WeCom
//! alternating `hIcon` between a real icon and `0`, or rapidly toggling two icon handles).

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::utils::spawn_named_thread;

use super::TrayState;

/// Silence after which a blinking tray icon is considered no longer blinking.
const BLINK_END_GRACE: Duration = Duration::from_millis(1800);
/// Maximum gap between two handle swaps to treat them as part of an active blink cycle.
const TOGGLE_MAX_GAP: Duration = Duration::from_millis(1200);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BlinkChange {
    pub session_id: String,
    pub blinking: bool,
    /// True when this blink session used `icon_cleared` (`hIcon == NULL`), the pattern
    /// used by IM apps like WeChat/WeCom rather than animated status spinners.
    pub from_clear: bool,
    /// True when the blink ended due to an explicit user click on the tray icon.
    pub by_user_action: bool,
}

pub(super) enum BlinkMsg {
    Cleared(String),
    Handle(String, isize),
    Stop { id: String, by_user_action: bool },
}

/// Pure state machine tracking tray icon blinking over time.
#[derive(Default)]
struct TrayBlinkTracker {
    entries: HashMap<String, BlinkEntry>,
}

impl TrayBlinkTracker {
    fn on_cleared(&mut self, id: String, now: Instant) -> Option<BlinkChange> {
        let entry = self.entries.entry(id.clone()).or_insert(BlinkEntry {
            blinking: false,
            cleared_blink: false,
            last_activity: now,
            prev_handle: None,
            last_handle: None,
            last_handle_change: None,
        });
        entry.last_activity = now;
        entry.prev_handle = entry.last_handle;
        entry.last_handle = None;
        entry.last_handle_change = Some(now);
        let was_cleared = entry.cleared_blink;
        entry.cleared_blink = true;

        if !entry.blinking {
            entry.blinking = true;
            Some(BlinkChange {
                session_id: id,
                blinking: true,
                from_clear: true,
                by_user_action: false,
            })
        } else if !was_cleared {
            // Upgrade an active handle-swap session if the icon starts clearing its handle.
            Some(BlinkChange {
                session_id: id,
                blinking: true,
                from_clear: true,
                by_user_action: false,
            })
        } else {
            None
        }
    }

    fn on_handle(&mut self, id: String, handle: isize, now: Instant) -> Option<BlinkChange> {
        let Some(entry) = self.entries.get_mut(&id) else {
            self.entries.insert(
                id,
                BlinkEntry {
                    blinking: false,
                    cleared_blink: false,
                    last_activity: now,
                    prev_handle: None,
                    last_handle: Some(handle),
                    last_handle_change: None,
                },
            );
            return None;
        };

        if entry.last_handle == Some(handle) {
            return None;
        }

        let returning_from_clear = entry.last_handle.is_none();
        let within_gap = entry
            .last_handle_change
            .is_some_and(|prev| now.saturating_duration_since(prev) <= TOGGLE_MAX_GAP);
        let is_alternation = within_gap && entry.prev_handle == Some(handle);

        entry.prev_handle = entry.last_handle;
        entry.last_handle = Some(handle);
        entry.last_handle_change = Some(now);

        if entry.blinking {
            if (returning_from_clear && within_gap) || is_alternation {
                entry.last_activity = now;
            }
            return None;
        }

        if is_alternation {
            entry.blinking = true;
            entry.last_activity = now;
            return Some(BlinkChange {
                session_id: id,
                blinking: true,
                from_clear: entry.cleared_blink,
                by_user_action: false,
            });
        }

        None
    }

    fn on_stop(&mut self, id: &str, by_user_action: bool) -> Option<BlinkChange> {
        self.entries
            .remove(id)
            .filter(|entry| entry.blinking)
            .map(|entry| BlinkChange {
                session_id: id.to_string(),
                blinking: false,
                from_clear: entry.cleared_blink,
                by_user_action,
            })
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.entries
            .values()
            .filter(|entry| entry.blinking)
            .map(BlinkEntry::ends_at)
            .min()
    }

    fn on_timeout(&mut self, now: Instant) -> Vec<BlinkChange> {
        let mut stopped = Vec::new();
        self.entries.retain(|id, entry| {
            if entry.blinking && entry.ends_at() <= now {
                stopped.push(BlinkChange {
                    session_id: id.clone(),
                    blinking: false,
                    from_clear: entry.cleared_blink,
                    by_user_action: false,
                });
                false
            } else {
                true
            }
        });
        stopped
    }
}

struct BlinkEntry {
    blinking: bool,
    cleared_blink: bool,
    last_activity: Instant,
    prev_handle: Option<isize>,
    last_handle: Option<isize>,
    last_handle_change: Option<Instant>,
}

impl BlinkEntry {
    fn ends_at(&self) -> Instant {
        self.last_activity + BLINK_END_GRACE
    }
}

/// Spawns the background deadline thread that updates `is_blinking` on tray icons.
pub(super) fn spawn_blink_tracking(state: Arc<TrayState>) -> crossbeam_channel::Sender<BlinkMsg> {
    let (tx, rx) = crossbeam_channel::unbounded::<BlinkMsg>();

    spawn_named_thread("TrayBlinkTracker", move || {
        let mut tracker = TrayBlinkTracker::default();
        loop {
            let received = match tracker.next_deadline() {
                Some(deadline) => rx.recv_deadline(deadline),
                None => rx.recv().map_err(Into::into),
            };

            let now = Instant::now();
            match received {
                Ok(BlinkMsg::Cleared(id)) => {
                    if let Some(change) = tracker.on_cleared(id, now) {
                        state.on_blink_change(&change);
                    }
                }
                Ok(BlinkMsg::Handle(id, handle)) => {
                    if let Some(change) = tracker.on_handle(id, handle, now) {
                        state.on_blink_change(&change);
                    }
                }
                Ok(BlinkMsg::Stop { id, by_user_action }) => {
                    if let Some(change) = tracker.on_stop(&id, by_user_action) {
                        state.on_blink_change(&change);
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    for change in tracker.on_timeout(now) {
                        state.on_blink_change(&change);
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            }
        }
    });

    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> String {
        "1234_1".to_string()
    }

    fn started(from_clear: bool) -> Option<BlinkChange> {
        Some(BlinkChange {
            session_id: id(),
            blinking: true,
            from_clear,
            by_user_action: false,
        })
    }

    fn stopped(from_clear: bool, by_user_action: bool) -> Option<BlinkChange> {
        Some(BlinkChange {
            session_id: id(),
            blinking: false,
            from_clear,
            by_user_action,
        })
    }

    #[test]
    fn cleared_starts_and_times_out() {
        let mut tracker = TrayBlinkTracker::default();
        let t0 = Instant::now();

        assert_eq!(tracker.on_cleared(id(), t0), started(true));
        assert_eq!(
            tracker.on_cleared(id(), t0 + Duration::from_millis(500)),
            None
        );
        assert_eq!(
            tracker.on_timeout(t0 + Duration::from_millis(2000)),
            Vec::<BlinkChange>::new()
        );
        assert_eq!(
            tracker.on_timeout(t0 + Duration::from_millis(500) + BLINK_END_GRACE),
            vec![stopped(true, false).unwrap()]
        );
        assert_eq!(tracker.next_deadline(), None);
    }

    #[test]
    fn alternating_cleared_and_handle_stays_blinking() {
        let mut tracker = TrayBlinkTracker::default();
        let t0 = Instant::now();

        assert_eq!(tracker.on_handle(id(), 100, t0), None);
        assert_eq!(
            tracker.on_cleared(id(), t0 + Duration::from_millis(500)),
            started(true)
        );
        assert_eq!(
            tracker.on_handle(id(), 100, t0 + Duration::from_millis(1000)),
            None
        );
        // Handle returning after a clear extends the deadline without losing `from_clear`.
        assert_eq!(
            tracker.on_timeout(t0 + Duration::from_millis(2400)),
            Vec::<BlinkChange>::new()
        );
        // Repeated identical handle does not keep extending once stable.
        assert_eq!(
            tracker.on_handle(id(), 100, t0 + Duration::from_millis(2500)),
            None
        );
        assert_eq!(
            tracker.on_timeout(t0 + Duration::from_millis(1000) + BLINK_END_GRACE),
            vec![stopped(true, false).unwrap()]
        );
    }

    #[test]
    fn two_handle_alternation_triggers_blinking() {
        let mut tracker = TrayBlinkTracker::default();
        let t0 = Instant::now();

        assert_eq!(tracker.on_handle(id(), 10, t0), None);
        assert_eq!(
            tracker.on_handle(id(), 20, t0 + Duration::from_millis(500)),
            None
        );
        assert_eq!(
            tracker.on_handle(id(), 10, t0 + Duration::from_millis(1000)),
            started(false)
        );
    }

    #[test]
    fn handle_blink_upgrades_when_cleared_arrives() {
        let mut tracker = TrayBlinkTracker::default();
        let t0 = Instant::now();

        assert_eq!(tracker.on_handle(id(), 10, t0), None);
        assert_eq!(
            tracker.on_handle(id(), 20, t0 + Duration::from_millis(200)),
            None
        );
        assert_eq!(
            tracker.on_handle(id(), 10, t0 + Duration::from_millis(400)),
            started(false)
        );
        // Now the app clears its icon handle: should upgrade and emit `from_clear: true`.
        assert_eq!(
            tracker.on_cleared(id(), t0 + Duration::from_millis(600)),
            started(true)
        );
        assert_eq!(
            tracker.on_cleared(id(), t0 + Duration::from_millis(800)),
            None
        );
        assert_eq!(tracker.on_stop(&id(), true), stopped(true, true));
    }

    #[test]
    fn single_handle_change_does_not_blink() {
        let mut tracker = TrayBlinkTracker::default();
        let t0 = Instant::now();

        assert_eq!(tracker.on_handle(id(), 10, t0), None);
        assert_eq!(
            tracker.on_handle(id(), 20, t0 + Duration::from_millis(500)),
            None
        );
        assert_eq!(
            tracker.on_timeout(t0 + Duration::from_millis(5000)),
            Vec::<BlinkChange>::new()
        );
    }

    #[test]
    fn slow_handle_changes_do_not_blink() {
        let mut tracker = TrayBlinkTracker::default();
        let t0 = Instant::now();

        assert_eq!(tracker.on_handle(id(), 10, t0), None);
        assert_eq!(
            tracker.on_handle(id(), 20, t0 + Duration::from_millis(500)),
            None
        );
        assert_eq!(
            tracker.on_handle(id(), 10, t0 + Duration::from_millis(2000)),
            None
        );
    }

    #[test]
    fn distinct_handle_updates_do_not_blink_or_extend() {
        let mut tracker = TrayBlinkTracker::default();
        let t0 = Instant::now();

        // Three+ distinct handles at 500ms intervals (routine status icon refreshes) must not blink.
        assert_eq!(tracker.on_handle(id(), 10, t0), None);
        assert_eq!(
            tracker.on_handle(id(), 20, t0 + Duration::from_millis(500)),
            None
        );
        assert_eq!(
            tracker.on_handle(id(), 30, t0 + Duration::from_millis(1000)),
            None
        );
        assert_eq!(
            tracker.on_handle(id(), 40, t0 + Duration::from_millis(1500)),
            None
        );
        assert_eq!(tracker.next_deadline(), None);

        // Once blinking via a real alternation (40 -> 50 -> 40), subsequent distinct handles
        // must not keep extending the blink deadline indefinitely.
        assert_eq!(
            tracker.on_handle(id(), 50, t0 + Duration::from_millis(2000)),
            None
        );
        assert_eq!(
            tracker.on_handle(id(), 40, t0 + Duration::from_millis(2500)),
            started(false)
        );
        assert_eq!(
            tracker.on_handle(id(), 60, t0 + Duration::from_millis(3000)),
            None
        );
        assert_eq!(
            tracker.on_handle(id(), 70, t0 + Duration::from_millis(3500)),
            None
        );
        assert_eq!(
            tracker.on_timeout(t0 + Duration::from_millis(2500) + BLINK_END_GRACE),
            vec![stopped(false, false).unwrap()]
        );
    }

    #[test]
    fn stop_clears_blinking_and_tracks_user_action() {
        let mut tracker = TrayBlinkTracker::default();
        let t0 = Instant::now();

        assert_eq!(tracker.on_cleared(id(), t0), started(true));
        assert_eq!(tracker.on_stop(&id(), true), stopped(true, true));
        assert_eq!(tracker.on_stop(&id(), false), None);
        assert_eq!(tracker.next_deadline(), None);
    }
}
