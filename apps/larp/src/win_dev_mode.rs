//! `larp windows-dev-mode`: enables Windows Developer Mode in HKLM so D3D12
//! allows `SetBackgroundProcessingMode(DISABLE_BACKGROUND_WORK)`.
//! Exit codes: `0` on, `1` failed, `2` needs administrator rights.

const DEV_MODE_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock";
const DEV_MODE_VALUE: &str = "AllowDevelopmentWithoutDevLicense";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn developer_mode() -> Option<bool> {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
    let (key, name) = (wide(DEV_MODE_KEY), wide(DEV_MODE_VALUE));
    let mut value = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: NUL-terminated names and valid DWORD output pointer.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut value).cast(),
            &mut size,
        )
    };
    match status {
        ERROR_SUCCESS => Some(value != 0),
        ERROR_FILE_NOT_FOUND => Some(false),
        _ => None,
    }
}

pub fn command() -> i32 {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, REG_DWORD, RegSetKeyValueW};
    if developer_mode() == Some(true) {
        println!("Windows Developer Mode: on already");
        return 0;
    }
    let (key, name) = (wide(DEV_MODE_KEY), wide(DEV_MODE_VALUE));
    let one = 1u32;
    // SAFETY: NUL-terminated names and valid DWORD byte pointer.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            REG_DWORD,
            (&raw const one).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    match status {
        ERROR_SUCCESS if developer_mode() == Some(true) => {
            println!("Windows Developer Mode: turned on");
            0
        }
        ERROR_ACCESS_DENIED => {
            println!("Windows Developer Mode: turning it on needs administrator rights");
            2
        }
        code => {
            println!("Windows Developer Mode: could not be turned on (registry error {code})");
            1
        }
    }
}
