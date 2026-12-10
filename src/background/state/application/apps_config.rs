use std::path::{Path, PathBuf};

use seelen_core::state::{AppConfig, AppsConfigurationList};

use crate::{
    error::Result,
    platform::window::Window,
    state::application::{BUNDLED_SETTINGS_BY_APP, FULL_STATE},
    utils::constants::SEELEN_COMMON,
};

use super::AppSettings;

const CORE_TEMPLATE_FILE: &str = "core.yml";

impl Window {
    /// Category assigned to the app of this window by its app config.
    pub fn slu_category(&self) -> Option<String> {
        self.get_app_config()
            .ok()?
            .and_then(|config| config.category.clone())
    }

    pub fn get_app_config(&self) -> Result<Option<AppConfig>> {
        let path = self.exe_path()?;

        let exe = path.file_name().ok_or("Invalid path")?.to_string_lossy();
        let path = path.to_string_lossy();
        let title = self.title();
        let class = self.class();

        if let Some(app) = FULL_STATE
            .load()
            .settings
            .by_app
            .search(&title, &class, &exe, &path)
        {
            return Ok(Some(app.clone()));
        }

        Ok(BUNDLED_SETTINGS_BY_APP
            .search(&title, &class, &exe, &path)
            .cloned())
    }
}

impl AppSettings {
    pub(super) fn load_bundled_settings_by_app() -> Result<AppsConfigurationList> {
        load_bundled_settings_by_app_from_dir(SEELEN_COMMON.bundled_app_configs_path())
    }
}

/// Loads every bundled template in deterministic order, placing `core.yml` last so its generic
/// catch-all title regex (`Base`) never shadows app- or system-specific templates such as
/// `system.yml`'s `System Background Apps` (`no-interactive`).
fn load_bundled_settings_by_app_from_dir(
    apps_templates_path: &Path,
) -> Result<AppsConfigurationList> {
    let mut template_paths: Vec<PathBuf> = apps_templates_path
        .read_dir()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path.extension().is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("yml") || ext.eq_ignore_ascii_case("yaml")
                })
        })
        .collect();

    template_paths.sort_by(|a, b| {
        let a_is_core = is_core_template(a);
        let b_is_core = is_core_template(b);
        a_is_core.cmp(&b_is_core).then_with(|| {
            let a_name = a
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase());
            let b_name = b
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase());
            a_name.cmp(&b_name)
        })
    });

    let mut configs = AppsConfigurationList::default();
    for path in template_paths {
        let file = std::fs::File::open(&path)?;
        let mut apps: Vec<AppConfig> = serde_yaml::from_reader(&file)?;
        for app in apps.iter_mut() {
            app.is_bundled = true;
        }
        configs.extend(apps);
    }

    configs.prepare();
    Ok(configs)
}

fn is_core_template(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(CORE_TEMPLATE_FILE))
}

#[cfg(test)]
mod tests {
    use seelen_core::state::AppExtraFlag;

    use super::*;

    fn bundled_templates_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("static")
            .join("apps_templates")
    }

    #[test]
    fn system_background_apps_precedes_core_base_for_new_notification() {
        let configs = load_bundled_settings_by_app_from_dir(&bundled_templates_dir())
            .expect("bundled templates should load");

        let toast = configs
            .search(
                "New notification",
                "Windows.UI.Core.CoreWindow",
                "ShellExperienceHost.exe",
                r"C:\Windows\SystemApps\ShellExperienceHost_cw5n1h2txyewy\ShellExperienceHost.exe",
            )
            .expect("toast window should match a bundled config");

        assert_eq!(toast.name, "System Background Apps");
        assert!(toast.options.contains(&AppExtraFlag::NoInteractive));
        assert!(toast.options.contains(&AppExtraFlag::WmUnmanage));

        let start_menu = configs
            .search(
                "Start menu",
                "Windows.UI.Core.CoreWindow",
                "StartMenuExperienceHost.exe",
                r"C:\Windows\SystemApps\Microsoft.Windows.StartMenuExperienceHost_cw5n1h2txyewy\StartMenuExperienceHost.exe",
            )
            .expect("start menu should match a bundled config");

        assert_eq!(start_menu.name, "System Background Apps");
        assert!(start_menu.options.contains(&AppExtraFlag::NoInteractive));
    }

    #[test]
    fn core_base_still_matches_regular_app_dialogs_without_no_interactive() {
        let configs = load_bundled_settings_by_app_from_dir(&bundled_templates_dir())
            .expect("bundled templates should load");

        let dialog = configs
            .search(
                "Example App Setup",
                "#32770",
                "installer.exe",
                r"C:\Users\Alice\Downloads\installer.exe",
            )
            .expect("setup dialog should match Base");

        assert_eq!(dialog.name, "Base");
        assert!(dialog.options.contains(&AppExtraFlag::WmUnmanage));
        assert!(!dialog.options.contains(&AppExtraFlag::NoInteractive));
    }
}
