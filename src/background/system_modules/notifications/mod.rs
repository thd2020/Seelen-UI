mod application;
mod domain;

use std::{
    collections::HashMap,
    sync::{
        Once,
        atomic::{AtomicBool, Ordering},
    },
};

use seelen_core::{
    handlers::SeelenEvent,
    system_state::{AppNotification, NotificationsMode, ToastActionActivationType},
};

use crate::{app::emit_to_webviews, error::Result, state::AppSettings};

use self::{application::NotificationManager, domain::NotificationsEvent};

static REGISTERED: AtomicBool = AtomicBool::new(false);

/// Manager instance, bridging its events to the webviews on first access.
fn get_manager() -> &'static NotificationManager {
    static REGISTER: Once = Once::new();
    REGISTER.call_once(|| {
        NotificationManager::subscribe(|event| match event {
            NotificationsEvent::ListChanged => {
                emit_to_webviews(
                    SeelenEvent::Notifications,
                    NotificationManager::instance().notifications(),
                );
            }
            NotificationsEvent::ModeChanged { mode } => {
                emit_to_webviews(SeelenEvent::NotificationsModeChanged, mode);
            }
            NotificationsEvent::BadgeCountChanged => {
                emit_to_webviews(
                    SeelenEvent::NotificationsBadgeCountChanged,
                    NotificationManager::instance().badge_count(),
                );
            }
        });
        REGISTERED.store(true, Ordering::Release);
    });
    NotificationManager::instance()
}

pub fn apply_settings(state: &AppSettings) {
    if REGISTERED.load(Ordering::Acquire) {
        NotificationManager::instance().apply_settings(state);
    }
}

pub fn current_notifications() -> Vec<AppNotification> {
    NotificationManager::instance().notifications()
}

impl crate::tauri_handlers::Handlers {
    pub fn get_notifications() -> Vec<AppNotification> {
        get_manager().notifications()
    }

    pub fn get_notifications_badge_count() -> Option<u32> {
        get_manager().badge_count()
    }

    pub fn activate_notification(
        id: u32,
        umid: String,
        args: Option<String>,
        activation_type: ToastActionActivationType,
        input_data: HashMap<String, String>,
    ) -> Result<()> {
        get_manager().activate(
            id,
            &umid,
            &args.unwrap_or_default(),
            activation_type,
            input_data,
        )
    }

    pub fn notifications_close(id: u32) -> Result<()> {
        get_manager().remove_notification(id)
    }

    pub fn notifications_close_all() -> Result<()> {
        get_manager().clear_notifications();
        Ok(())
    }

    pub fn get_notifications_mode() -> Result<NotificationsMode> {
        get_manager().mode()
    }

    pub fn set_notifications_mode(mode: NotificationsMode) -> Result<()> {
        get_manager().set_mode(mode)
    }
}
