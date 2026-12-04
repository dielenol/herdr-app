//! Local Korean macOS bundle and its independent source updater.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};

static ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

fn updater(executable: &Path) -> Option<PathBuf> {
    let contents = executable.parent()?.parent()?;
    if executable.file_name()? != "Herdr" || contents.parent()?.file_name()? != "Herdr 한국어.app" {
        return None;
    }
    let script = contents.join("Resources/herdr-ko.py");
    script.is_file().then_some(script)
}

/// Startup only, before any thread can read the environment.
pub unsafe fn prepare() -> Option<PathBuf> {
    let script = updater(&std::env::current_exe().ok()?)?;
    let home = std::env::home_dir()?;
    let app_home = home.join(".config/herdr-app-ko");
    let bin = app_home.join("bin");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = [bin.clone(), home.join(".local/bin")];
    // SAFETY: main calls this before any threads are initialized.
    unsafe {
        std::env::set_var("HERDR_APP_HOME", &app_home);
        std::env::set_var("HERDR_APP_ID", "dev.herdr.app.ko");
        std::env::set_var("HC_SESSION", "herdr-ko");
        std::env::set_var("HC_SOCKET", app_home.join("hc.sock"));
        std::env::set_var("HC_INSTALL_DIR", bin);
        std::env::remove_var("HERDR_RELEASES_URL");
        if let Ok(path) = std::env::join_paths(dirs.into_iter().chain(std::env::split_paths(&path))) {
            std::env::set_var("PATH", path);
        }
    }
    ACTIVE.store(true, Ordering::Relaxed);
    Some(script)
}

pub fn start(script: &Path) {
    match crate::spawn::detached_command("/usr/bin/python3")
        .arg(script)
        .arg("auto")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(error) => {
            tracing::warn!("Korean edition: cannot start the local updater: {error}");
        }
    }
}

/// The installer calls this without opening a window or touching a core.
pub fn smoke() -> bool {
    crate::i18n::set_language("ko");
    option_env!("HERDR_APP_RELEASE").is_none()
        && crate::i18n::translate("Try again").as_deref() == Some("다시 시도")
}
