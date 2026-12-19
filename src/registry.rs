//! Minimal HKEY_CURRENT_USER helper (removing the legacy autostart value).

use anyhow::{bail, Result};
use windows::core::HSTRING;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{RegDeleteKeyValueW, HKEY_CURRENT_USER};

/// Delete a value under HKCU\`subkey`. Missing values are not an error.
pub fn delete_value(subkey: &str, name: &str) -> Result<()> {
    // SAFETY: null-terminated strings owned by HSTRINGs.
    let rc = unsafe {
        RegDeleteKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(subkey), &HSTRING::from(name))
    };
    if rc != ERROR_SUCCESS && rc != ERROR_FILE_NOT_FOUND {
        bail!("RegDeleteKeyValueW({subkey}\\{name}) failed: {rc:?}");
    }
    Ok(())
}
