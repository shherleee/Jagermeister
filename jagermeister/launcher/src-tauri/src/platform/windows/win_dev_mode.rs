use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

const DEV_MODE_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock";
const DEV_MODE_VALUE: &str = "AllowDevelopmentWithoutDevLicense";
const ELEVATION_TIMEOUT_MS: u32 = 60_000;

pub(crate) fn is_dev_mode_dword(value: Option<u32>) -> bool {
    value == Some(1)
}

pub(crate) fn check_windows_dev_mode() -> bool {
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::core::w;

    let mut data = 0u32;
    let mut size = std::mem::size_of_val(&data) as u32;
    // SAFETY: NUL-terminated static key/value names and one DWORD output buffer.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock"),
            w!("AllowDevelopmentWithoutDevLicense"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut data).cast()),
            Some(&mut size),
        )
    };
    let _ = (DEV_MODE_KEY, DEV_MODE_VALUE);
    is_dev_mode_dword((status.is_ok() && size == 4).then_some(data))
}

pub(crate) fn resolve_vodka_exe(base: &Path, preferred: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = preferred.filter(|p| !p.as_os_str().is_empty()) {
        crate::config::validate_path("larpExe", p)?;
        return Ok(p.to_owned());
    }
    if let Ok(config) = crate::config::Config::load(base) {
        let p = config.paths.larp_exe;
        if !p.as_os_str().is_empty() && crate::config::validate_path("larpExe", &p).is_ok() {
            return Ok(p);
        }
    }
    let initial = crate::config::Config::initial(base).paths.larp_exe;
    if !initial.as_os_str().is_empty() && crate::config::validate_path("larpExe", &initial).is_ok()
    {
        return Ok(initial);
    }
    bail!("Check the VODKA core in Settings → Folders.")
}

struct ComGuard(bool);

impl ComGuard {
    fn init() -> Self {
        use windows::Win32::System::Com::{
            COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx,
        };
        // SAFETY: initializing COM on the current worker thread for ShellExecuteExW.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            use windows::Win32::System::Com::CoUninitialize;
            // SAFETY: matches a successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

struct HandleGuard(windows::Win32::Foundation::HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            use windows::Win32::Foundation::CloseHandle;
            // SAFETY: owns the handle returned by ShellExecuteExW.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

pub(crate) fn enable_windows_dev_mode(base: &Path, preferred: Option<&Path>) -> Result<bool> {
    use windows::Win32::Foundation::{ERROR_CANCELLED, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::WaitForSingleObject;
    use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::core::{HSTRING, PCWSTR, w};

    if check_windows_dev_mode() {
        return Ok(true);
    }
    let exe = resolve_vodka_exe(base, preferred)?;
    if let Some(reason) = crate::cpu::incompatibility(&exe) {
        bail!(reason);
    }

    let _com = ComGuard::init();
    let file = HSTRING::from(exe.as_os_str());
    let dir = exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| HSTRING::from(p.as_os_str()));

    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: w!("windows-dev-mode"),
        lpDirectory: dir.as_ref().map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
        nShow: SW_HIDE.0,
        ..Default::default()
    };

    // SAFETY: all pointers in `info` remain valid for the duration of the call.
    if let Err(err) = unsafe { ShellExecuteExW(&mut info) } {
        if err.code() == ERROR_CANCELLED.to_hresult() {
            bail!("Windows Developer Mode was not enabled (administrator approval canceled).");
        }
        return Err(err).context("Starting vodka.exe windows-dev-mode");
    }

    let _process = HandleGuard(info.hProcess);
    if !info.hProcess.is_invalid() {
        // SAFETY: `info.hProcess` is a valid process handle from ShellExecuteExW.
        let wait = unsafe { WaitForSingleObject(info.hProcess, ELEVATION_TIMEOUT_MS) };
        if wait == WAIT_TIMEOUT {
            bail!("Timed out waiting for vodka.exe windows-dev-mode.");
        }
        if wait != WAIT_OBJECT_0 {
            bail!("Failed while waiting for vodka.exe windows-dev-mode.");
        }
    }

    Ok(check_windows_dev_mode())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn dev_mode_dword_requires_exact_one() {
        assert!(is_dev_mode_dword(Some(1)));
        assert!(!is_dev_mode_dword(Some(0)));
        assert!(!is_dev_mode_dword(Some(2)));
        assert!(!is_dev_mode_dword(None));
    }

    #[test]
    fn resolve_vodka_exe_validates_explicit_and_falls_back_to_saved_config() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let vodka = base.join("vodka.exe");
        let launcher = base.join("vodka-launcher.exe");
        let game = base.join(crate::config::GAME_EXE);
        let missing = base.join("missing.exe");
        fs::write(&vodka, b"fixture").unwrap();
        fs::write(&launcher, b"fixture").unwrap();
        fs::write(&game, b"fixture").unwrap();

        assert_eq!(resolve_vodka_exe(base, Some(&vodka)).unwrap(), vodka);
        for invalid in [&launcher, &game, &missing] {
            assert!(resolve_vodka_exe(base, Some(invalid)).is_err());
        }

        let empty_dir = tempfile::tempdir().unwrap();
        assert!(resolve_vodka_exe(empty_dir.path(), None).is_err());

        let mut cfg = crate::config::Config::default();
        cfg.paths.larp_exe = vodka.clone();
        cfg.save(empty_dir.path()).unwrap();
        assert_eq!(resolve_vodka_exe(empty_dir.path(), None).unwrap(), vodka);
        assert_eq!(
            resolve_vodka_exe(empty_dir.path(), Some(Path::new(""))).unwrap(),
            vodka
        );
    }
}
