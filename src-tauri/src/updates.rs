//! Auto-update from GitHub Releases (signed with the key in the TAURI_SIGNING_PRIVATE_KEY secret).
//!
//! Installed copies download and run the new installer in the background, then restart; on
//! Linux the AppImage replaces itself. Portable copies and the Linux .deb/.rpm (whose files belong
//! to the package manager) only get told that a new version exists.

use crate::{err, portable_dir, prefs};
use serde::Serialize;
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::{Update, UpdaterExt};

pub const RELEASES_URL: &str = "https://github.com/ioannismil/braintracker/releases/latest";

#[derive(Default)]
pub struct UpdateState(Mutex<Option<Update>>);

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    version: String,
    current: String,
    notes: Option<String>,
    /// Can't install itself (portable copy, Linux .deb/.rpm): show a download link instead.
    portable: bool,
    releases_url: String,
}

const OFFLINE_MSG: &str = "Offline mode is on, so BrainTracker doesn’t check for updates.";

pub async fn check(app: &AppHandle) -> Result<Option<UpdateInfo>, String> {
    if prefs::is_offline(app) {
        return Err(OFFLINE_MSG.into());
    }
    let update = app.updater().map_err(err)?.check().await.map_err(err)?;
    let info = update.as_ref().map(|u| UpdateInfo {
        version: u.version.clone(),
        current: u.current_version.clone(),
        notes: u.body.clone(),
        portable: !self_updates(),
        releases_url: RELEASES_URL.into(),
    });
    if let Ok(mut slot) = app.state::<UpdateState>().0.lock() {
        *slot = update;
    }
    Ok(info)
}

pub async fn install(app: &AppHandle) -> Result<(), String> {
    if !self_updates() {
        return Err("This copy updates by downloading the new version from GitHub.".into());
    }
    if prefs::is_offline(app) {
        return Err(OFFLINE_MSG.into());
    }
    let update = app
        .state::<UpdateState>()
        .0
        .lock()
        .map_err(err)?
        .clone()
        .ok_or("No update is pending — check again first.")?;
    let _ = app.emit("update-progress", "downloading");
    update.download_and_install(|_, _| {}, || {}).await.map_err(err)?;
    #[cfg(target_os = "linux")]
    if let (Some(appimage), Some(appdir)) = (std::env::var_os("APPIMAGE"), std::env::var("APPDIR").ok()) {
        relaunch_appimage(&appimage, &appdir);
        app.cleanup_before_exit();
        std::process::exit(0);
    }
    app.restart();
}

/// Starts the updated AppImage once this copy has quit. Not with app.restart(): the AppImage's
/// start-up script points LD_LIBRARY_PATH, PATH and GTK's settings inside the running copy,
/// and passed on, those make the system's programs load its older libraries, so the new copy
/// failed to start (e.g. "LIBSYSTEMD_254 not found" on distros newer than the build system).
#[cfg(target_os = "linux")]
fn relaunch_appimage(appimage: &std::ffi::OsStr, appdir: &str) {
    let mut cmd = std::process::Command::new("/bin/sh");
    // A moment's wait lets this copy quit first, so the new one doesn't hand over to it.
    cmd.arg("-c").arg("sleep 1; exec \"$0\"").arg(appimage);
    for (key, value) in outside_appimage(std::env::vars(), appdir) {
        match value {
            Some(v) => cmd.env(key, v),
            None => cmd.env_remove(key),
        };
    }
    if let Err(e) = cmd.spawn() {
        eprintln!("couldn't restart the updated app: {e}");
    }
}

/// Makes `cmd` run with the system's own environment instead of the AppImage's (see
/// relaunch_appimage): programs started with the AppImage's crash, e.g. LibreOffice opening an
/// attached file ("symbol lookup error … libcurl.so.4"). Changes nothing outside an AppImage.
#[cfg(target_os = "linux")]
pub(crate) fn leave_appimage(cmd: &mut std::process::Command) {
    let (Some(_), Ok(appdir)) = (std::env::var_os("APPIMAGE"), std::env::var("APPDIR")) else {
        return;
    };
    for (key, value) in outside_appimage(std::env::vars(), &appdir) {
        match value {
            Some(v) => cmd.env(key, v),
            None => cmd.env_remove(key),
        };
    }
}

/// The environment changes that undo the AppImage's start-up script: variables it set are
/// removed (None), and search paths it extended lose the entries inside `appdir`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn outside_appimage(vars: impl Iterator<Item = (String, String)>, appdir: &str) -> Vec<(String, Option<String>)> {
    const SET_BY_APPIMAGE: &[&str] = &["APPDIR", "APPIMAGE", "ARGV0", "OWD", "GTK_THEME"];
    let appdir = appdir.trim_end_matches('/');
    let inside = |p: &str| !appdir.is_empty() && (p == appdir || p.starts_with(&format!("{appdir}/")));
    vars.filter_map(|(key, value)| {
        if SET_BY_APPIMAGE.contains(&key.as_str()) {
            return Some((key, None));
        }
        if !value.contains(appdir) || appdir.is_empty() {
            return None;
        }
        let kept: Vec<&str> = value.split(':').filter(|p| !p.is_empty() && !inside(p)).collect();
        let is_list = value.contains(':');
        Some((key, (is_list && !kept.is_empty()).then(|| kept.join(":"))))
    })
    .collect()
}


/// Whether this copy can install an update by itself: not a portable copy, and on Linux only
/// the AppImage (the AppImage runtime sets APPIMAGE to its own path).
fn self_updates() -> bool {
    portable_dir().is_none() && (!cfg!(target_os = "linux") || std::env::var_os("APPIMAGE").is_some())
}

/// Checks shortly after launch, then every 6 hours, and tells the main window
/// (skipped while offline mode is on).
pub fn start_checker(app: AppHandle) {
    if cfg!(debug_assertions) {
        return; // dev builds are always "older" than the latest release
    }
    tauri::async_runtime::spawn(async move {
        tokio_sleep(Duration::from_secs(20)).await;
        loop {
            match check(&app).await {
                Ok(Some(info)) => {
                    eprintln!("BrainTracker {} is available", info.version);
                    let _ = app.emit_to("main", "update-available", info);
                }
                Ok(None) => {}
                // Shown in Settings → Updates when checked by hand; logged for the automatic check.
                Err(e) if e != OFFLINE_MSG => eprintln!("update check failed: {e}"),
                Err(_) => {}
            }
            tokio_sleep(Duration::from_secs(6 * 3600)).await;
        }
    });
}

async fn tokio_sleep(d: Duration) {
    // Avoids depending on tokio directly: sleep on a blocking thread.
    let _ = tauri::async_runtime::spawn_blocking(move || std::thread::sleep(d)).await;
}

#[cfg(test)]
mod tests {
    use super::outside_appimage;

    #[test]
    fn undoes_the_appimage_environment() {
        let d = "/tmp/.mount_BrainTabc";
        let vars = [
            ("LD_LIBRARY_PATH", format!("{d}/usr/lib/:{d}/lib/:")),
            ("PATH", format!("{d}/usr/bin/:/usr/local/bin:/usr/bin")),
            ("XDG_DATA_DIRS", format!("{d}/usr/share/:/usr/share:")),
            ("GTK_PATH", format!("{d}//usr/lib/gtk-3.0")),
            ("APPIMAGE", "/home/me/BrainTracker.AppImage".to_string()),
            ("APPIMAGE_EXTRACT_AND_RUN", "1".to_string()),
            ("HOME", "/home/me".to_string()),
        ]
        .map(|(k, v)| (k.to_string(), v));
        let mut changes = outside_appimage(vars.into_iter(), &format!("{d}/"));
        changes.sort();
        assert_eq!(
            changes,
            [
                ("APPIMAGE".to_string(), None),
                ("GTK_PATH".to_string(), None),
                ("LD_LIBRARY_PATH".to_string(), None),
                ("PATH".to_string(), Some("/usr/local/bin:/usr/bin".to_string())),
                ("XDG_DATA_DIRS".to_string(), Some("/usr/share".to_string())),
            ]
        );
    }
}
