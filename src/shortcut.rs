//! Start-menu shortcut that gives the app its own notification identity.
//!
//! Windows only displays toasts from a desktop (unpackaged) app when it knows
//! the app's AppUserModelID. The documented way to declare it is a Start-menu
//! shortcut to the executable carrying `System.AppUserModel.ID`. Windows then
//! labels the toasts with the shortcut's name and icon, and lists the app
//! under Settings → System → Notifications.

use crate::icon;
use anyhow::{anyhow, Context, Result};
use std::path::PathBuf;
use windows::core::{Interface, HSTRING};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

/// The AppUserModelID toasts are sent under.
pub const APP_ID: &str = "SsdWriteMon.Monitor";
/// Shortcut name; Windows shows it as the notification's sender.
const NAME: &str = "SSD Write Monitor";

pub fn link_path() -> Result<PathBuf> {
    let appdata = std::env::var_os("APPDATA").context("APPDATA not set")?;
    Ok(PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs").join(format!("{NAME}.lnk")))
}

/// Kept in the default settings folder even when `--config` points elsewhere,
/// so the shortcut never refers to a temporary location.
fn icon_path() -> Result<PathBuf> {
    let appdata = std::env::var_os("APPDATA").context("APPDATA not set")?;
    Ok(PathBuf::from(appdata).join("SsdWriteMon").join("SsdWriteMon.ico"))
}

/// The shortcut the MSI installs for all users (same name and AppUserModelID).
fn installed_link_path() -> Option<PathBuf> {
    let data = std::env::var_os("ProgramData")?;
    Some(PathBuf::from(data).join(r"Microsoft\Windows\Start Menu\Programs").join(format!("{NAME}.lnk")))
}

/// Create or refresh the shortcut so it points at the running executable.
/// When the app is installed, the installer's shortcut already declares the
/// identity, so the per-user one is removed to avoid two Start-menu entries.
pub fn ensure() -> Result<()> {
    if installed_link_path().is_some_and(|p| p.exists()) {
        return remove();
    }
    let exe = std::env::current_exe().context("locating own executable")?;
    let lnk = link_path()?;
    let ico = icon_path()?;
    if let Some(dir) = ico.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(&ico, icon::ICO).with_context(|| format!("writing {}", ico.display()))?;

    // COM work on its own thread, so the apartment it needs cannot clash with
    // whatever the calling (UI) thread has set up.
    std::thread::spawn(move || {
        // SAFETY: COM initialised for this thread; every interface used is
        // released before CoUninitialize at the end of the closure.
        unsafe {
            let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let result = (|| -> windows::core::Result<()> {
                let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
                link.SetPath(&HSTRING::from(exe.as_os_str()))?;
                if let Some(dir) = exe.parent() {
                    link.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))?;
                }
                link.SetDescription(&HSTRING::from("Warns about excessive SSD writes"))?;
                link.SetIconLocation(&HSTRING::from(ico.as_os_str()), 0)?;
                let store: IPropertyStore = link.cast()?;
                store.SetValue(&PKEY_AppUserModel_ID, &PROPVARIANT::from(APP_ID))?;
                store.Commit()?;
                let file: IPersistFile = link.cast()?;
                file.Save(&HSTRING::from(lnk.as_os_str()), true)?;
                Ok(())
            })();
            if init.is_ok() {
                CoUninitialize();
            }
            result.with_context(|| format!("creating {}", lnk.display()))
        }
    })
    .join()
    .map_err(|_| anyhow!("shortcut thread panicked"))?
}

/// Remove the shortcut and its icon (used by `--uninstall`).
pub fn remove() -> Result<()> {
    for path in [link_path()?, icon_path()?] {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
        }
    }
    Ok(())
}
