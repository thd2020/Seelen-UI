#[cfg(windows)]
mod windows;

use std::{
    sync::{
        LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use slu_ipc::{AppIpc, IPC};

use crate::{error::Result, exit, log_error};

use super::domain::AppManagementSystem;

#[cfg(windows)]
type Platform = windows::WindowsAppManagement;

/// How long to wait for the app to establish its IPC connection after each launch attempt.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

/// How long to wait for the app to restore its IPC pipe after a system resume.
/// Tauri's async runtime can take several seconds to fully re-initialize.
const RESUME_GRACE: Duration = Duration::from_secs(10);

/// How long the app must stay continuously reachable before the crash counter resets.
/// Prevents startup crash loops (where `SelfPipe` listens briefly before `setup()` fails) from
/// resetting `crash_count` on every attempt.
const STABLE_UPTIME: Duration = Duration::from_secs(30);

/// Max consecutive failures before giving up and stopping the service.
/// In debug builds we stop immediately after the first failure.
const MAX_CRASHES: u32 = if cfg!(debug_assertions) { 0 } else { 5 };

pub struct AppManager {
    platform: Platform,
    /// Set to `true` while the system is suspended; cleared on resume.
    /// Written by the lifecycle listener, read by the app monitoring thread.
    system_suspended: AtomicBool,
}

impl AppManager {
    pub fn instance() -> &'static Self {
        static MANAGER: LazyLock<AppManager> = LazyLock::new(AppManager::create);
        &MANAGER
    }

    fn create() -> Self {
        Self {
            platform: Platform::create(),
            system_suspended: AtomicBool::new(false),
        }
    }

    /// will start the app on the interactive session
    pub fn launch_app(&self) -> Result<()> {
        self.platform.launch_app()
    }

    pub fn kill_app_instances(&self) -> Result<()> {
        log::info!("Killing all Seelen UI processes in current session");
        self.platform.kill_app_instances()
    }

    pub fn on_system_suspend(&self) {
        log::info!("System suspending — pausing app health checks.");
        self.system_suspended.store(true, Ordering::SeqCst);
    }

    pub fn on_system_resume(&self) {
        log::info!("System resuming — will restore app health checks after grace window.");
        self.system_suspended.store(false, Ordering::SeqCst);
    }

    /// Starts monitoring the Seelen UI app for the current session and restarts it automatically
    /// when it crashes or fails to start.
    ///
    /// `app_just_launched` should be `true` when the caller already launched the app so that the
    /// monitor gives it a startup grace window before counting a failure.
    pub fn start_monitoring(&'static self, app_just_launched: bool) {
        std::thread::spawn(move || self.monitoring_loop(app_just_launched));
    }

    fn monitoring_loop(&self, app_just_launched: bool) {
        let mut monitor = CrashMonitor::new(Instant::now(), app_just_launched, MAX_CRASHES);
        let mut was_suspended = false;

        loop {
            std::thread::sleep(Duration::from_secs(1));

            if crate::EXITING.load(Ordering::SeqCst) {
                return;
            }

            // ── Suspend / resume handling ─────────────────────────────────────────────

            if self.system_suspended.load(Ordering::SeqCst) {
                was_suspended = true;
                continue;
            }

            let now = Instant::now();
            if was_suspended {
                // First iteration after waking up: reset failure state and grant a generous
                // grace window so the app has time to restore its IPC pipe.
                was_suspended = false;
                monitor.on_resume(now);
                log::info!(
                    "Resumed from sleep — crash counter reset, granting {}s grace window.",
                    RESUME_GRACE.as_secs()
                );
                continue;
            }

            // ── Normal health check ───────────────────────────────────────────────────

            match monitor.poll(now, AppIpc::can_stablish_connection()) {
                MonitorAction::Healthy { reconnected, reset } => {
                    if reconnected {
                        log::info!("Seelen UI reconnected successfully.");
                    }
                    if reset {
                        log::info!(
                            "Seelen UI stayed healthy for {}s, resetting crash counter.",
                            STABLE_UPTIME.as_secs()
                        );
                    }
                }
                MonitorAction::WaitGrace => {}
                MonitorAction::Restart {
                    crash_count,
                    backoff,
                } => {
                    log::warn!("Seelen UI is not running (failure #{crash_count}/{MAX_CRASHES}).");
                    log_error!(self.kill_app_instances());
                    log::info!("Restarting Seelen UI in {}ms…", backoff.as_millis());
                    std::thread::sleep(backoff);
                    log_error!(self.launch_app());
                    monitor.mark_launched(Instant::now());
                }
                MonitorAction::GiveUp { crash_count } => {
                    log::warn!("Seelen UI is not running (failure #{crash_count}/{MAX_CRASHES}).");
                    log::error!("Seelen UI failed {crash_count} times in a row, stopping service.");
                    break;
                }
            }
        }

        log::error!("Seelen UI monitoring stopped after repeated failures.");
        exit(1);
    }
}

/// Tracks connection health, startup grace windows, and consecutive crash limits.
struct CrashMonitor {
    crash_count: u32,
    max_crashes: u32,
    connected_since: Option<Instant>,
    grace_until: Option<Instant>,
}

impl CrashMonitor {
    fn new(now: Instant, app_just_launched: bool, max_crashes: u32) -> Self {
        Self {
            crash_count: 0,
            max_crashes,
            connected_since: (!app_just_launched).then_some(now),
            grace_until: app_just_launched.then(|| now + STARTUP_TIMEOUT),
        }
    }

    fn on_resume(&mut self, now: Instant) {
        self.crash_count = 0;
        self.connected_since = Some(now);
        self.grace_until = Some(now + RESUME_GRACE);
    }

    fn mark_launched(&mut self, now: Instant) {
        self.grace_until = Some(now + STARTUP_TIMEOUT);
    }

    fn poll(&mut self, now: Instant, is_connected: bool) -> MonitorAction {
        if is_connected {
            self.grace_until = None;
            let reconnected = self.connected_since.is_none();
            let since = *self.connected_since.get_or_insert(now);
            let reset = self.crash_count > 0 && now.duration_since(since) >= STABLE_UPTIME;
            if reset {
                self.crash_count = 0;
            }
            return MonitorAction::Healthy { reconnected, reset };
        }

        self.connected_since = None;
        if matches!(self.grace_until, Some(deadline) if now < deadline) {
            return MonitorAction::WaitGrace;
        }

        self.crash_count += 1;
        if self.crash_count > self.max_crashes {
            return MonitorAction::GiveUp {
                crash_count: self.crash_count,
            };
        }

        MonitorAction::Restart {
            crash_count: self.crash_count,
            backoff: Duration::from_millis(500 * u64::from(self.crash_count)),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum MonitorAction {
    Healthy { reconnected: bool, reset: bool },
    WaitGrace,
    Restart { crash_count: u32, backoff: Duration },
    GiveUp { crash_count: u32 },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_crash_loop_does_not_reset_counter_before_stable_uptime() {
        let start = Instant::now();
        let mut monitor = CrashMonitor::new(start, true, 2);

        // Within startup grace: do not count as crash.
        assert_eq!(
            monitor.poll(start + Duration::from_secs(2), false),
            MonitorAction::WaitGrace
        );

        // App connects briefly during setup, then exits 3s later (< STABLE_UPTIME).
        let t1 = start + Duration::from_secs(3);
        assert_eq!(
            monitor.poll(t1, true),
            MonitorAction::Healthy {
                reconnected: true,
                reset: false,
            }
        );
        let t2 = t1 + Duration::from_secs(3);
        assert_eq!(
            monitor.poll(t2, false),
            MonitorAction::Restart {
                crash_count: 1,
                backoff: Duration::from_millis(500),
            }
        );
        monitor.mark_launched(t2);

        // Second attempt connects for 3s then crashes again: counter must reach 2, not reset.
        let t3 = t2 + Duration::from_secs(1);
        assert_eq!(
            monitor.poll(t3, true),
            MonitorAction::Healthy {
                reconnected: true,
                reset: false,
            }
        );
        let t4 = t3 + Duration::from_secs(3);
        assert_eq!(
            monitor.poll(t4, false),
            MonitorAction::Restart {
                crash_count: 2,
                backoff: Duration::from_millis(1000),
            }
        );
        monitor.mark_launched(t4);

        // Third crash exceeds max_crashes (2) and stops the loop.
        let t5 = t4 + Duration::from_secs(1);
        assert_eq!(
            monitor.poll(t5, true),
            MonitorAction::Healthy {
                reconnected: true,
                reset: false,
            }
        );
        assert_eq!(
            monitor.poll(t5 + Duration::from_secs(3), false),
            MonitorAction::GiveUp { crash_count: 3 }
        );
    }

    #[test]
    fn stable_uptime_resets_crash_counter_and_resume_grants_grace() {
        let start = Instant::now();
        let mut monitor = CrashMonitor::new(start, false, 2);

        let t1 = start + Duration::from_secs(1);
        assert_eq!(
            monitor.poll(t1, false),
            MonitorAction::Restart {
                crash_count: 1,
                backoff: Duration::from_millis(500),
            }
        );
        monitor.mark_launched(t1);

        let t2 = t1 + Duration::from_secs(1);
        assert_eq!(
            monitor.poll(t2, true),
            MonitorAction::Healthy {
                reconnected: true,
                reset: false,
            }
        );
        // Still healthy after STABLE_UPTIME -> crash_count resets to 0.
        assert_eq!(
            monitor.poll(t2 + STABLE_UPTIME, true),
            MonitorAction::Healthy {
                reconnected: false,
                reset: true,
            }
        );
        assert_eq!(monitor.crash_count, 0);

        // Resume grants RESUME_GRACE without counting a crash.
        let t3 = t2 + STABLE_UPTIME + Duration::from_secs(5);
        monitor.on_resume(t3);
        assert_eq!(
            monitor.poll(t3 + Duration::from_secs(5), false),
            MonitorAction::WaitGrace
        );
    }
}
