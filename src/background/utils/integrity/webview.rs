use std::time::Duration;

use base64::Engine;
use tauri::webview_version;
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use crate::{app::get_app_handle, error::Result};

use super::IntegrityError;

/// Cold WebView2 startup (especially right after an update while AV scans the new binary and
/// startup scans the Start menu) routinely takes 3-5s on Windows 10.
const WEBVIEW_CHECK_TIMEOUT: Duration = Duration::from_secs(15);

pub fn validate_webview_runtime() -> std::result::Result<(), IntegrityError> {
    match webview_version() {
        Ok(version) => {
            let major: u32 = version
                .split('.')
                .next()
                .unwrap_or("0")
                .parse()
                .unwrap_or(0);
            if major < 110 {
                Err(IntegrityError::WebviewRuntimeOutdated)
            } else {
                Ok(())
            }
        }
        Err(_) => Err(IntegrityError::WebviewRuntimeNotInstalled),
    }
}

pub fn show_not_installed_dialog(app: &tauri::AppHandle) -> Result<()> {
    let ok_pressed = app
        .dialog()
        .message(t!("runtime.not_found_description"))
        .title(t!("runtime.not_found"))
        .kind(MessageDialogKind::Error)
        .buttons(MessageDialogButtons::OkCustom(
            t!("runtime.download").to_string(),
        ))
        .blocking_show();
    if ok_pressed {
        open_webview2_download()?;
    }
    Ok(())
}

pub fn show_outdated_dialog(app: &tauri::AppHandle) -> Result<()> {
    let ok_pressed = app
        .dialog()
        .message(t!("runtime.outdated_description", min_version = "110"))
        .title(t!("runtime.outdated"))
        .kind(MessageDialogKind::Error)
        .buttons(MessageDialogButtons::OkCustom(
            t!("runtime.download").to_string(),
        ))
        .blocking_show();
    if ok_pressed {
        open_webview2_download()?;
    }
    Ok(())
}

fn open_webview2_download() -> Result<()> {
    let url = "https://developer.microsoft.com/en-us/microsoft-edge/webview2/?form=MA13LH#download";
    crate::platform::shell::open(url)
}

/// Try creating a webview window, tauri for some reason could panic stopping the setup hook and for some reason
/// the panic hook is not catching this so this implementation is a workaround for that.
pub async fn check_for_webview_optimal_state() -> bool {
    log::info!("Testing webview optimal state...");

    let (tx, rx) = tokio::sync::oneshot::channel::<Result<()>>();

    std::thread::spawn(|| {
        let result = (|| -> Result<()> {
            let label =
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("@seelen/integrity");
            let window = tauri::WebviewWindowBuilder::new(
                get_app_handle(),
                &label,
                tauri::WebviewUrl::App("vanilla/integrity/index.html".into()),
            )
            .visible(false)
            .build()?;
            crate::widgets::webview::native_window(&window)?; // build could not fail so we check for the handle.
            window.destroy()?; // close the fake window
            Ok(())
        })();
        let _ = tx.send(result);
    });

    tokio::select! {
        res = rx => match res {
            Ok(Ok(())) => {
                log::info!("Webview optimal state confirmed.");
                true
            }
            Ok(Err(err)) => {
                log::error!("Webview optimal state check failed: {err}");
                false
            }
            Err(_) => {
                log::error!("Webview optimal state check thread exited unexpectedly.");
                false
            }
        },
        _ = tokio::time::sleep(WEBVIEW_CHECK_TIMEOUT) => {
            log::error!(
                "Webview optimal state check timed out after {}s.",
                WEBVIEW_CHECK_TIMEOUT.as_secs()
            );
            false
        }
    }
}
