use crate::config::{Config, GAME_EXE, Paths};
use std::{
    env,
    path::{Path, PathBuf},
};
/// Use the Windows display language, which may differ from the regional format.
pub fn system_language() -> Option<String> {
    #[cfg(windows)]
    {
        use windows::Win32::Globalization::{GetUserDefaultUILanguage, LCIDToLocaleName};
        let mut name = [0u16; 85];
        // SAFETY: the default sort ID is zero. The binding supplies the buffer length.
        let n =
            unsafe { LCIDToLocaleName(u32::from(GetUserDefaultUILanguage()), Some(&mut name), 0) };
        if n > 1 {
            return String::from_utf16(&name[..n as usize - 1]).ok();
        }
    }
    None
}

pub fn initial(base: &Path) -> Config {
    let from_env = |key| {
        env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let cwd = env::current_dir().ok();
    let launcher = env::current_exe().ok();
    let beside = launcher.as_deref().and_then(Path::parent);
    let game_dir = from_env("LARP_GAME_DIR")
        .or_else(|| {
            [cwd.as_deref(), beside, beside.and_then(Path::parent)]
                .into_iter()
                .flatten()
                .find(|dir| dir.join(GAME_EXE).is_file())
                .map(Path::to_owned)
        })
        .unwrap_or_default();
    let larp_exe = [beside, cwd.as_deref(), Some(game_dir.as_path())]
        .into_iter()
        .flatten()
        .filter(|dir| !dir.as_os_str().is_empty())
        .flat_map(|dir| {
            [
                dir.join("vodka.exe"),
                dir.join("bin").join("vodka.exe"),
                dir.join("larp.exe"),
                dir.join("bin").join("larp.exe"),
            ]
        })
        .find(|file| file.is_file())
        .unwrap_or_default();
    let portable_beside = beside.filter(|dir| !crate::config::is_in_source_tree(dir));
    let bindings = from_env("LARP_MNK_BINDINGS").unwrap_or_else(|| {
        portable_beside
            .map(|dir| dir.join("bindings.ini"))
            .filter(|file| file.is_absolute() && file.is_file())
            .unwrap_or_default()
    });
    let data_dir = from_env("LARP_DATA_DIR")
        .or_else(|| portable_beside.map(|dir| dir.join("data")))
        .unwrap_or_else(|| base.join("data"));
    // A portable install keeps its cache beside the launcher (#709).
    let cache_dir = from_env("LARP_CACHE_DIR")
        .or_else(|| portable_beside.map(|dir| dir.join("cache")))
        .unwrap_or_else(|| base.join("cache"));
    Config {
        paths: Paths {
            game_dir,
            larp_exe,
            data_dir,
            bindings,
            cache_dir,
            shader_replace: from_env("LARP_SHADER_REPLACE").unwrap_or_default(),
            mods_dir: PathBuf::new(),
        },
        ..Config::default()
    }
}
/// `<dir>/<name>` when `dir` is absolute and already holds that folder:
/// the `data` and `cache` folders of a packaged or portable install.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn existing_subdir(dir: &Path, name: &str) -> Option<PathBuf> {
    let sub = dir.join(name);
    (sub.is_absolute() && sub.is_dir()).then_some(sub)
}

pub(crate) fn save_candidates() -> Vec<(PathBuf, String)> {
    use std::fs;
    let mut candidates: Vec<(PathBuf, String)> = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        candidates.push((local.join("larp").join("data"), "LarpCity (AppData)".into()));
        for entry in fs::read_dir(&local).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if !(name.contains("larp") || name.contains("americas") || name.contains("gta")) {
                continue;
            }
            for sub in fs::read_dir(entry.path()).into_iter().flatten().flatten() {
                candidates.push((
                    sub.path().join("data"),
                    entry.file_name().to_string_lossy().into_owned(),
                ));
                for deeper in fs::read_dir(sub.path()).into_iter().flatten().flatten() {
                    candidates.push((
                        deeper.path().join("data"),
                        entry.file_name().to_string_lossy().into_owned(),
                    ));
                }
            }
        }
    }
    candidates
}

fn can_write_dir(dir: &Path) -> bool {
    dir.is_dir() && tempfile::NamedTempFile::new_in(dir).is_ok()
}

pub(crate) fn resolve_base_dir(
    launcher: &Path,
    env_override: Option<PathBuf>,
    fallback: impl FnOnce() -> anyhow::Result<PathBuf>,
) -> anyhow::Result<PathBuf> {
    if let Some(dir) = env_override {
        return Ok(dir);
    }
    if let Some(dir) = launcher.parent()
        && !crate::config::is_in_source_tree(dir)
        && can_write_dir(dir)
    {
        return Ok(dir.to_owned());
    }
    let legacy = Path::new("F:/UserData/larp-launcher");
    if crate::use_legacy_directory(legacy, cfg!(debug_assertions)) {
        Ok(legacy.to_owned())
    } else {
        fallback()
    }
}

pub(crate) fn base_dir(
    launcher: &Path,
    fallback: impl FnOnce() -> anyhow::Result<PathBuf>,
) -> anyhow::Result<PathBuf> {
    let env_override = env::var_os("LARP_LAUNCHER_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    resolve_base_dir(launcher, env_override, fallback)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn resolve_base_dir_defaults_to_exe_dir_without_marker() {
        let temp = tempfile::tempdir().unwrap();
        let install = temp.path().join("install");
        fs::create_dir(&install).unwrap();
        let launcher = install.join("vodka-launcher.exe");
        let fallback_dir = temp.path().join("appdata");
        let resolved = resolve_base_dir(&launcher, None, || Ok(fallback_dir.clone())).unwrap();
        assert_eq!(resolved, install);
    }

    #[test]
    fn resolve_base_dir_respects_env_override_without_calling_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let install = temp.path().join("install");
        fs::create_dir(&install).unwrap();
        let launcher = install.join("vodka-launcher.exe");
        let custom = temp.path().join("custom");
        let resolved = resolve_base_dir(&launcher, Some(custom.clone()), || {
            panic!("fallback should not run when env override is set");
        })
        .unwrap();
        assert_eq!(resolved, custom);
    }

    #[test]
    fn resolve_base_dir_does_not_import_legacy_appdata_config() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let temp = tempfile::tempdir().unwrap();
        let install = temp.path().join("install");
        let appdata = temp.path().join("appdata");
        fs::create_dir_all(&install).unwrap();
        fs::create_dir_all(&appdata).unwrap();
        let launcher = install.join("vodka-launcher.exe");
        fs::write(
            appdata.join("launcher-config.json"),
            b"{\"language\":\"ru\",\"launch\":{\"console\":\"ps5\",\"vramGovernorPct\":70,\"driverCacheTrim\":true}}",
        )
        .unwrap();

        let resolved = resolve_base_dir(&launcher, None, || Ok(appdata.clone())).unwrap();
        assert_eq!(resolved, install);
        assert!(!install.join("launcher-config.json").exists());

        let loaded = Config::load(&resolved).unwrap();
        assert_eq!(loaded.language, "auto");
        assert_eq!(loaded.launch.console, "series-x");

        let hw = Config::initial_with_hardware(&resolved, Some(16 * GIB), Some(16 * GIB));
        assert_eq!(hw.launch.vram_governor_pct, crate::pcsetup::recommended_vram_governor_pct(16 * GIB));
        assert_eq!(hw.launch.driver_cache_trim, crate::pcsetup::recommended_driver_cache_trim(16 * GIB));
        assert_eq!(hw.paths.data_dir, resolved.join("data"));

        fs::write(install.join("launcher-config.json"), b"{\"language\":\"en\"}").unwrap();
        let resolved_again = resolve_base_dir(&launcher, None, || {
            panic!("fallback should not run for writable portable folder");
        })
        .unwrap();
        assert_eq!(resolved_again, install);
        assert_eq!(Config::read_saved(&resolved_again).unwrap().unwrap().language, "en");
    }

    #[test]
    fn resolve_base_dir_falls_back_inside_source_tree() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let target = repo.join("target").join("debug");
        fs::create_dir_all(&target).unwrap();
        fs::write(repo.join(".larp-root"), b"").unwrap();
        let launcher = target.join("larp-launcher.exe");
        let fallback_dir = temp.path().join("appdata");
        let resolved = resolve_base_dir(&launcher, None, || Ok(fallback_dir.clone())).unwrap();
        let legacy = Path::new("F:/UserData/larp-launcher");
        if crate::use_legacy_directory(legacy, cfg!(debug_assertions)) {
            assert_eq!(resolved, legacy);
        } else {
            assert_eq!(resolved, fallback_dir);
        }
    }
}

pub(crate) fn shader_dir(root: &Path) -> Option<PathBuf> {
    let source_shaders = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../shaders/replace");
    [root.join("shader-replace"), source_shaders]
        .into_iter()
        .find(|p| p.is_dir())
}

pub(crate) use crate::config::validate_path as check_path;

pub(crate) use crate::config::migrate_core_exe as migrate_core;
