// Copyright (C) 2026 the Kelvaroq contributors.
// SPDX-License-Identifier: GPL-3.0-or-later

#[path = "guard/rules.rs"]
mod rules;

use std::cell::Cell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock, RwLock};

use windows::Win32::Foundation::E_FAIL;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Fault {
    pub(crate) code: u32,
    pub(crate) at: u64,
    pub(crate) access: u64,
    pub(crate) address: u64,
}

thread_local! {
    static FAULT: Cell<Option<(Fault, bool)>> = const { Cell::new(None) };
    static STOPPED: Cell<bool> = const { Cell::new(false) };
}

static SET_ASIDE: AtomicU64 = AtomicU64::new(0);
static PASSED_OVER: AtomicU64 = AtomicU64::new(0);

#[allow(dead_code)]
pub(crate) fn counts() -> (u64, u64) {
    (SET_ASIDE.load(Relaxed), PASSED_OVER.load(Relaxed))
}

/// Records a SEH-caught compiler fault on the current thread so the enclosing
/// `pipeline` attempt marks the PSO as set aside in `pipelines-set-aside.txt`.
#[cfg_attr(not(all(windows, target_env = "msvc", target_arch = "x86_64")), allow(dead_code))]
pub(crate) fn note_fault(code: u32, at: u64, access: u64, address: u64) {
    FAULT.set(Some((Fault { code, at, access, address }, false)));
}

fn described(f: &Fault) -> String {
    rules::fault_words(f.code, &module_offset(f.at), f.access, f.address)
}

fn module_offset(at: u64) -> String {
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW,
        GetModuleHandleExW,
    };
    let mut module = std::ptr::null_mut();
    // SAFETY: `at` is an instruction pointer reported by Windows SEH; `module` receives a borrowed handle.
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            at as usize as *const u16,
            &mut module,
        )
    } != 0;
    if !found {
        return format!("{at:#x}");
    }
    let mut path = [0u16; 512];
    // SAFETY: `module` is valid and `path` has `path.len()` u16 elements.
    let n = unsafe { GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) } as usize;
    let path = String::from_utf16_lossy(&path[..n.min(path.len())]);
    let file = path.rsplit(['\\', '/']).next().unwrap_or("?");
    format!("{file}+{:#x}", at.wrapping_sub(module as usize as u64))
}

#[cfg(not(test))]
const LIST_FILE: &str = "pipelines-set-aside.txt";
const IN_FLIGHT_FILE: &str = "pipelines-in-flight.txt";
const SUSPECT_FILE: &str = "pipelines-suspect.txt";

fn list() -> &'static Mutex<rules::List> {
    static LIST: OnceLock<Mutex<rules::List>> = OnceLock::new();
    LIST.get_or_init(|| {
        #[cfg(test)]
        let (driver, path) = ("test".to_owned(), None);
        #[cfg(not(test))]
        let (driver, path) = (
            crate::host::adapter_identity().unwrap_or_else(|| "unknown".to_owned()),
            beside_blobs(LIST_FILE),
        );
        let list = rules::List::load(path, &driver, false);
        if !list.is_empty() {
            tracing::warn!(
                pipelines = list.len(),
                file = ?list.path(),
                driver = list.driver(),
                "compiler guard: pipelines the driver's compiler faulted on, set aside by earlier runs on this card \
                 and driver, are passed over (their draws or dispatches are dropped)"
            );
        }
        Mutex::new(list)
    })
}

static SUSPECTS: Mutex<Option<HashSet<String>>> = Mutex::new(None);
static JOURNAL: AtomicBool = AtomicBool::new(false);
static ALONE: RwLock<()> = RwLock::new(());
static READY_ONCE: Mutex<bool> = Mutex::new(false);

fn beside_blobs(file: &str) -> Option<PathBuf> {
    super::blobs::dir().map(|dir| dir.join(file))
}

fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("txt.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

/// Settles any abnormal termination from the previous run and opens the
/// in-flight journal once both the pipeline cache directory and host adapter are ready.
pub(crate) fn on_host_ready() {
    if super::blobs::dir().is_none() || crate::host::adapter_identity().is_none() {
        return;
    }
    let mut done = READY_ONCE.lock().unwrap_or_else(|e| e.into_inner());
    if *done {
        return;
    }
    *done = true;
    drop(done);
    settle_last_end();
    journal_start();
}

pub(crate) fn settle_last_end() {
    let Some(dir) = super::blobs::dir() else { return };
    settle_last_end_in(dir, list(), &SUSPECTS);
}

fn settle_last_end_in(dir: &Path, list: &Mutex<rules::List>, suspects: &Mutex<Option<HashSet<String>>>) {
    let flight = dir.join(IN_FLIGHT_FILE);
    let suspect = dir.join(SUSPECT_FILE);
    let read_hex32 = |p: &Path| -> Vec<String> {
        std::fs::read_to_string(p)
            .unwrap_or_default()
            .lines()
            .map(str::trim)
            .filter(|l| l.len() == 32 && l.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(str::to_owned)
            .collect()
    };
    let in_flight = rules::in_flight(&std::fs::read_to_string(&flight).unwrap_or_default());
    let before: HashSet<String> = read_hex32(&suspect).into_iter().collect();
    let (confirmed, after) = rules::settle(&in_flight, &before);
    for name in &in_flight {
        if !confirmed.contains(name) && !before.contains(name) {
            tracing::warn!(
                pipeline = %name,
                "compiler guard: pipeline in flight at the last abnormal end: {name} (suspect: made again alone)"
            );
        }
    }
    if !confirmed.is_empty() {
        let mut list = list.lock().unwrap_or_else(|e| e.into_inner());
        for name in &confirmed {
            let entry = rules::Entry {
                name: name.clone(),
                driver: list.driver().to_owned(),
                kind: "in-flight".to_owned(),
                code: 0,
                time: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs()),
                injected: false,
                shaders: String::new(),
            };
            let written = list.add(&entry);
            SET_ASIDE.fetch_add(1, Relaxed);
            tracing::warn!(
                pipeline = %name,
                driver = list.driver(),
                not_written = ?written.err(),
                "compiler guard: pipeline in flight at two abnormal ends: {name} set aside for this driver (its draws or \
                 dispatches are dropped; a new driver makes it again)"
            );
        }
    }
    if after != before {
        let mut text: Vec<&String> = after.iter().collect();
        text.sort();
        let text: String = text.into_iter().map(|n| format!("{n}\n")).collect();
        if let Err(e) = write_whole(&suspect, &text) {
            tracing::warn!(error = %e, "compiler guard: the suspects not written");
        }
    }
    let _ = std::fs::remove_file(&flight);
    *suspects.lock().unwrap_or_else(|e| e.into_inner()) = Some(after);
}

static JOURNAL_FILE: Mutex<Option<std::fs::File>> = Mutex::new(None);
static JOURNAL_KEPT: AtomicBool = AtomicBool::new(false);
static ALONE_NAME: Mutex<Option<String>> = Mutex::new(None);

pub(crate) fn journal_start() {
    if JOURNAL.load(Relaxed) {
        return;
    }
    let Some(flight) = beside_blobs(IN_FLIGHT_FILE) else { return };
    if let Some(dir) = flight.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    match std::fs::File::create(&flight) {
        Ok(file) => {
            *JOURNAL_FILE.lock().unwrap_or_else(|e| e.into_inner()) = Some(file);
            JOURNAL_KEPT.store(false, Relaxed);
            JOURNAL.store(true, Relaxed);
        }
        Err(e) => tracing::warn!(error = %e, "compiler guard: no journal of the pipelines in flight"),
    }
}

pub(crate) fn journal_line(name: &str, begin: bool) {
    if !JOURNAL.load(Relaxed) {
        return;
    }
    use std::io::Write;
    if let Some(file) = JOURNAL_FILE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        let _ = file.write_all(format!("{}{name}\n", if begin { '+' } else { '-' }).as_bytes());
    }
}

pub(crate) fn journal_freeze(failed: Option<&str>) {
    if !JOURNAL.load(Relaxed) {
        return;
    }
    if let Some(name) = failed {
        journal_line(name, true);
    }
    JOURNAL_KEPT.store(true, Relaxed);
    let alone = ALONE_NAME.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(name) = alone {
        drop_suspect(&name);
        let mut list = list().lock().unwrap_or_else(|e| e.into_inner());
        let entry = rules::Entry {
            name: name.clone(),
            driver: list.driver().to_owned(),
            kind: "removed".to_owned(),
            code: 0,
            time: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            injected: false,
            shaders: String::new(),
        };
        let written = list.add(&entry);
        SET_ASIDE.fetch_add(1, Relaxed);
        tracing::warn!(
            pipeline = %name,
            driver = list.driver(),
            not_written = ?written.err(),
            "compiler guard: the host device was removed again while a suspect was made alone: {name} set aside for \
             this driver"
        );
    }
}

pub(crate) fn journal_stop() {
    if JOURNAL.swap(false, Relaxed) {
        JOURNAL_FILE.lock().unwrap_or_else(|e| e.into_inner()).take();
        if !JOURNAL_KEPT.load(Relaxed)
            && let Some(flight) = beside_blobs(IN_FLIGHT_FILE)
        {
            let _ = std::fs::remove_file(flight);
        }
    }
}

fn drop_suspect(name: &str) {
    let mut suspects = SUSPECTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = suspects.as_mut()
        && s.remove(name)
        && let Some(path) = beside_blobs(SUSPECT_FILE)
    {
        let mut left: Vec<&String> = s.iter().collect();
        left.sort();
        let text: String = left.into_iter().map(|n| format!("{n}\n")).collect();
        let _ = write_whole(&path, &text);
    }
}

fn is_suspect(name: &str) -> bool {
    SUSPECTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|s| s.contains(name))
}

pub(crate) enum Gate {
    Shared(#[allow(dead_code)] std::sync::RwLockReadGuard<'static, ()>),
    Alone(#[allow(dead_code)] std::sync::RwLockWriteGuard<'static, ()>, String),
    None,
}

pub(crate) fn gate(name: &str) -> Gate {
    if !JOURNAL.load(Relaxed) {
        return Gate::None;
    }
    if is_suspect(name) {
        let alone = ALONE.write().unwrap_or_else(|e| e.into_inner());
        *ALONE_NAME.lock().unwrap_or_else(|e| e.into_inner()) = Some(name.to_owned());
        tracing::info!(
            pipeline = name,
            "compiler guard: a suspect made again alone, the other creations waiting"
        );
        return Gate::Alone(alone, name.to_owned());
    }
    Gate::Shared(ALONE.read().unwrap_or_else(|e| e.into_inner()))
}

impl Drop for Gate {
    fn drop(&mut self) {
        if let Gate::Alone(_, name) = self {
            // SAFETY: `GetDeviceRemovedReason` is a read-only D3D12 query on the live host device.
            let removed = crate::host::host()
                .is_some_and(|h| unsafe { h.device.GetDeviceRemovedReason() }.is_err());
            if rules::clears_suspect(removed) {
                ALONE_NAME.lock().unwrap_or_else(|e| e.into_inner()).take();
                drop_suspect(name);
            }
        }
    }
}

pub(crate) fn begin() {
    STOPPED.set(false);
    FAULT.set(None);
}

pub(crate) fn listed(name: &str) -> Option<windows::core::Error> {
    let list = list().lock().unwrap_or_else(|e| e.into_inner());
    if !list.holds(name) {
        return None;
    }
    PASSED_OVER.fetch_add(1, Relaxed);
    STOPPED.set(true);
    static SAID: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    if SAID
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(Default::default)
        .insert(name.to_owned())
    {
        tracing::warn!(
            "pipeline set aside for this driver: {name} (set aside by an earlier run on this card and driver ({}); passed over)",
            list.driver()
        );
    }
    Some(windows::core::Error::new(
        E_FAIL,
        format!(
            "set aside: the driver's compiler faulted on this pipeline on this card and driver ({}; {})",
            list.driver(),
            list.path().map_or_else(|| "this run".to_owned(), |p| p.display().to_string())
        ),
    ))
}

pub(crate) fn faulted(name: &str, kind: &str, shaders: &str) -> Option<windows::core::Error> {
    let (fault, injected) = FAULT.take()?;
    STOPPED.set(true);
    SET_ASIDE.fetch_add(1, Relaxed);
    let said = described(&fault);
    {
        let mut list = list().lock().unwrap_or_else(|e| e.into_inner());
        let entry = rules::Entry {
            name: name.to_owned(),
            driver: list.driver().to_owned(),
            kind: kind.to_owned(),
            code: fault.code,
            time: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            injected,
            shaders: shaders.to_owned(),
        };
        let written = list.add(&entry);
        tracing::warn!(
            pipeline = name,
            kind,
            shaders,
            fault = %said,
            injected,
            driver = list.driver(),
            list = %list.path().map_or_else(|| "none (no cache folder: this run only)".to_owned(), |p| p.display().to_string()),
            not_written = ?written.err(),
            "compiler guard: the driver's compiler faulted making a pipeline; the run goes on without it (its draws \
             or dispatches are dropped), and no run on this card and driver makes it again"
        );
        tracing::warn!(
            "pipeline set aside for this driver: {name} ({kind}; the driver's compiler faulted: {said}; {})",
            list.driver()
        );
    }
    watch();
    Some(windows::core::Error::new(
        E_FAIL,
        format!("the driver's compiler faulted ({said}); set aside"),
    ))
}

pub(crate) fn stopped() -> bool {
    STOPPED.get()
}

#[allow(dead_code)]
pub(crate) fn stop() {
    STOPPED.set(true);
}

fn watch() {
    #[cfg(not(test))]
    {
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            let spawned = std::thread::Builder::new()
                .name("larp-compiler-guard".into())
                .spawn(|| {
                    loop {
                        std::thread::sleep(std::time::Duration::from_secs(5));
                        if let Some((us, what)) = super::blobs::longest_call()
                            && rules::stuck(us / 1000)
                        {
                            crate::host::fail(format_args!(
                                "pipelines: {what} has run for {} s since the driver's compiler faulted (compiler guard): \
                                 the driver is taken as stuck where the fault left it; the pipeline that faulted is set \
                                 aside, the next run passes over it",
                                us / 1_000_000
                            ));
                        }
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!(error = %e, "compiler guard: no watcher for a driver stuck after a fault");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_roundtrip_and_driver_matching() {
        let entry = rules::Entry {
            name: "0123456789abcdef0123456789abcdef".to_owned(),
            driver: "1002-744c-32.0.12033.1030".to_owned(),
            kind: "graphics".to_owned(),
            code: 0xC000_0005,
            time: 1_700_000_000,
            injected: false,
            shaders: "vertex a\npixel b".to_owned(),
        };
        let line = entry.line();
        let parsed = rules::Entry::parse(&line).unwrap();
        assert_eq!(parsed.name, entry.name);
        assert_eq!(parsed.driver, entry.driver);
        assert_eq!(parsed.kind, entry.kind);
        assert_eq!(parsed.code, entry.code);
        assert_eq!(parsed.time, entry.time);
        assert!(!parsed.injected);
        assert_eq!(parsed.shaders, "vertex a pixel b");
        assert!(parsed.holds("1002-744c-32.0.12033.1030", false));
        assert!(!parsed.holds("1002-744c-other", false));
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("larp_guard_test_{}_{}", std::process::id(), n));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn in_flight_and_settle_promote_only_twice_crashed_pipelines_to_set_aside() {
        let p1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let p2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let journal = format!("+{p1}\n-{p1}\n+{p2}\n+{p1}\n");
        assert_eq!(rules::in_flight(&journal), vec![p1.to_owned(), p2.to_owned()]);

        let dir = TestDir::new();
        let set_aside_path = dir.path().join("pipelines-set-aside.txt");
        let list = Mutex::new(rules::List::load(Some(set_aside_path.clone()), "drv1", false));
        let suspects = Mutex::new(None);

        // First abnormal end: p1 and p2 are still in flight -> both become suspects, not set aside.
        std::fs::write(dir.path().join(IN_FLIGHT_FILE), format!("+{p1}\n+{p2}\n-{p2}\n")).unwrap();
        settle_last_end_in(dir.path(), &list, &suspects);
        assert!(!dir.path().join(IN_FLIGHT_FILE).exists());
        assert!(!list.lock().unwrap().holds(p1));
        assert_eq!(suspects.lock().unwrap().as_ref().unwrap().len(), 1);
        assert!(suspects.lock().unwrap().as_ref().unwrap().contains(p1));

        // Second abnormal end with p1 still in flight -> p1 is confirmed and written to pipelines-set-aside.txt.
        std::fs::write(dir.path().join(IN_FLIGHT_FILE), format!("+{p1}\n+{p2}\n")).unwrap();
        settle_last_end_in(dir.path(), &list, &suspects);
        assert!(list.lock().unwrap().holds(p1));
        assert!(!list.lock().unwrap().holds(p2));
        assert!(suspects.lock().unwrap().as_ref().unwrap().contains(p2));
        assert!(!suspects.lock().unwrap().as_ref().unwrap().contains(p1));

        let reloaded = rules::List::load(Some(set_aside_path), "drv1", false);
        assert!(reloaded.holds(p1));
        assert!(!reloaded.holds(p2));
    }

    #[test]
    fn fault_words_and_stall_threshold_match_rules() {
        assert!(rules::fault_words(0xC000_0005, "amdxc64.dll+0x10", 0, 8).contains("reading 0x8"));
        assert!(!rules::stuck(rules::STALL_MS - 1));
        assert!(rules::stuck(rules::STALL_MS));
        assert!(rules::clears_suspect(false));
        assert!(!rules::clears_suspect(true));
    }
}
