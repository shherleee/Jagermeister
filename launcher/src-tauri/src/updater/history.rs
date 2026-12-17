//! Release selection is repeated at install time. The UI supplies a tag, never URLs.
use super::*;
use serde::de::DeserializeOwned;

// v1.1 is the initial jägermeister fork release with paired builds.
const FIRST_PAIRED_BUILD: &str = "1.1";

fn canonical_tag(tag: &str) -> Option<ParsedVersion> {
    let rest = tag.strip_prefix('v')?;
    if rest.is_empty()
        || rest.contains(['-', '+'])
        || rest.bytes().any(|b| b.is_ascii_whitespace())
        || rest.contains(['/', '\\'])
    {
        return None;
    }
    let parts: Vec<&str> = rest.split('.').collect();
    if parts.len() < 2
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) || (p.len() > 1 && p.starts_with('0')))
    {
        return None;
    }
    parse_version(tag)
}

fn rollback_version_against(tag: &str, current: &str) -> Result<ParsedVersion> {
    let version = canonical_tag(tag).context("Choose a stable release tag such as v1.1")?;
    ensure!(
        version >= parse_version(FIRST_PAIRED_BUILD).unwrap()
            && version < parse_version(current).context("Invalid launcher version")?,
        "Choose an older jägermeister release from v{FIRST_PAIRED_BUILD} onward"
    );
    Ok(version)
}

fn rollback_version(tag: &str) -> Result<ParsedVersion> {
    rollback_version_against(tag, CURRENT_VERSION)
}

pub(super) fn response_text(response: reqwest::blocking::Response, limit: u64) -> Result<String> {
    ensure!(
        allowed_update_url(response.url().as_str()),
        "Unexpected release host"
    );
    let mut text = String::new();
    response.take(limit + 1).read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= limit,
        "Release response exceeds size limit"
    );
    Ok(text)
}

fn fetch<T: DeserializeOwned>(url: &str) -> Result<T> {
    let client = http_client(Duration::from_secs(20))?;
    let response = client
        .get(url)
        .header("Accept", "application/json")
        .send()
        .with_context(|| format!("Checking {SOURCE_NAME} for releases"))?;
    ensure!(
        response.status().is_success(),
        "{SOURCE_NAME} returned HTTP {}",
        response.status()
    );
    serde_json::from_str(&response_text(response, 8 * 1024 * 1024)?)
        .with_context(|| format!("Parsing {SOURCE_NAME} release metadata"))
}

pub(super) fn select_release_asset(assets: &[GitHubAsset]) -> Result<&GitHubAsset> {
    let valid_asset = |asset: &&GitHubAsset| {
        allowed_update_url(&asset.browser_download_url) && asset.size <= MAX_RELEASE_ZIP
    };
    if let Some(exact) = assets
        .iter()
        .filter(valid_asset)
        .find(|asset| asset.name.eq_ignore_ascii_case(ASSET_NAME))
    {
        return Ok(exact);
    }
    assets
        .iter()
        .filter(valid_asset)
        .find(|asset| {
            let lower = asset.name.to_ascii_lowercase();
            lower.ends_with(".zip") && !asset.name.eq_ignore_ascii_case(EXCLUDED_ASSET_NAME)
        })
        .with_context(|| format!("Release is missing {ASSET_NAME}"))
}

fn release_info(release: GitHubRelease, requested: Option<&str>) -> Result<UpdateInfo> {
    let tag = release.tag_name.as_str();
    ensure!(
        !release.draft && !release.prerelease,
        "Expected a stable release"
    );
    parse_version(tag).context("Invalid release version tag")?;
    if let Some(expected) = requested {
        ensure!(
            tag == expected,
            "Requested {expected}, but {SOURCE_NAME} returned {tag}"
        );
    }
    let release_url = if release.html_url.trim().is_empty() {
        format!("{RELEASES_PAGE}/tag/{tag}")
    } else {
        ensure!(
            allowed_update_url(&release.html_url),
            "Unexpected release page"
        );
        release.html_url
    };
    let zip = select_release_asset(&release.assets)?;
    let checksums_url = release
        .assets
        .iter()
        .find(|asset| {
            asset.name.eq_ignore_ascii_case(CHECKSUMS_NAME)
                && allowed_update_url(&asset.browser_download_url)
                && asset.size <= 65536
        })
        .map(|asset| asset.browser_download_url.clone());

    let latest_version = tag
        .strip_prefix('v')
        .or_else(|| tag.strip_prefix('V'))
        .unwrap_or(tag)
        .to_owned();
    Ok(UpdateInfo {
        current_version: FORK_VERSION.to_owned(),
        update_available: is_newer(FORK_VERSION, &latest_version),
        latest_version,
        release_name: release
            .name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| tag.to_owned()),
        release_url,
        notes: release.body.unwrap_or_default(),
        asset_name: Some(zip.name.clone()),
        asset_url: Some(zip.browser_download_url.clone()),
        asset_size: (zip.size > 0).then_some(zip.size),
        checksums_url,
        source: SOURCE_NAME.to_owned(),
    })
}

fn select_latest_release(releases: Vec<GitHubRelease>) -> UpdateInfo {
    let mut best: Option<(ParsedVersion, UpdateInfo)> = None;
    for release in releases {
        if release.draft || release.prerelease {
            continue;
        }
        let Some(version) = parse_version(&release.tag_name) else {
            continue;
        };
        let Ok(info) = release_info(release, None) else {
            continue;
        };
        if best
            .as_ref()
            .is_none_or(|(best_version, _)| version > *best_version)
        {
            best = Some((version, info));
        }
    }
    best.map(|(_, info)| info).unwrap_or_else(|| UpdateInfo {
        current_version: FORK_VERSION.to_owned(),
        latest_version: FORK_VERSION.to_owned(),
        update_available: false,
        release_name: format!("v{FORK_VERSION}"),
        release_url: RELEASES_PAGE.to_owned(),
        notes: String::new(),
        asset_name: None,
        asset_url: None,
        asset_size: None,
        checksums_url: None,
        source: SOURCE_NAME.to_owned(),
    })
}

pub(super) fn latest_release() -> Result<UpdateInfo> {
    let releases: Vec<GitHubRelease> = fetch(RELEASES_CHECK_URL)?;
    Ok(select_latest_release(releases))
}

pub(super) fn rollback(tag: &str) -> Result<UpdateInfo> {
    rollback_version(tag)?;
    let url = format!("{RELEASES_API}/tags/{tag}");
    let release: GitHubRelease = fetch(&url)?;
    release_info(release, Some(tag))
}

fn eligible(releases: Vec<GitHubRelease>) -> Vec<UpdateInfo> {
    eligible_against(releases, CURRENT_VERSION)
}

fn eligible_against(releases: Vec<GitHubRelease>, current: &str) -> Vec<UpdateInfo> {
    let mut versions = std::collections::BTreeMap::new();
    for release in releases {
        if let Ok(version) = rollback_version_against(&release.tag_name, current)
            && let Ok(info) = release_info(release, None)
        {
            versions.entry(version).or_insert(info);
        }
    }
    versions.into_values().rev().collect()
}

pub fn previous_releases() -> Result<Vec<UpdateInfo>> {
    let releases: Vec<GitHubRelease> = fetch(&format!("{RELEASES_API}?limit=100"))?;
    Ok(eligible(releases))
}

// The checksum authenticates the ZIP against the release metadata. Check the
// actual payload as well to catch mislabelled or mixed release artifacts.
pub(super) fn build_stamp(exe: &[u8]) -> Result<&[u8]> {
    ensure!(exe.starts_with(b"MZ"), "Not a VODKA executable");
    let mut stamp = None;
    for (offset, _) in exe.iter().enumerate().filter(|(_, b)| **b == b'V') {
        let Some(id) = exe[offset..]
            .strip_prefix(b"VODKA-BUILD-ID:")
            .and_then(|tail| tail.get(..28))
        else {
            continue;
        };
        if id[..12].iter().all(u8::is_ascii_hexdigit)
            && id[12] == b'-'
            && id[13..27].iter().all(u8::is_ascii_digit)
            && id[27] == b';'
        {
            ensure!(
                stamp.is_none_or(|prev| prev == id),
                "Conflicting VODKA build IDs"
            );
            stamp = Some(id);
        }
    }
    stamp.context("Missing VODKA build ID")
}

// A suffix alone does not prove this is a self-update artifact. The runner
// also carries a build ID, so require the launcher's config filename as well.
pub(super) fn launcher_backup(bytes: &[u8]) -> bool {
    const CONFIG: &[u8] = b"launcher-config.json";
    build_stamp(bytes).is_ok() && bytes.windows(CONFIG.len()).any(|word| word == CONFIG)
}

pub(super) fn verify_pair(tag: &str, core: &[u8], launcher: &[u8]) -> Result<()> {
    verify_pair_against(tag, CURRENT_VERSION, core, launcher)
}

fn verify_pair_against(tag: &str, current: &str, core: &[u8], launcher: &[u8]) -> Result<()> {
    let version = rollback_version_against(tag, current)?;
    ensure!(
        build_stamp(core)? == build_stamp(launcher)?,
        "Launcher and runner builds do not match"
    );
    // Tauri writes both file and product versions in VS_FIXEDFILEINFO.
    // Include its resource key and padding to avoid matching a stray DWORD.
    let ms =
        u32::from(u16::try_from(version.major())?) << 16 | u32::from(u16::try_from(version.minor())?);
    let ls = u32::from(u16::try_from(version.patch())?) << 16;
    let fixed: Vec<u8> = [0xfeef04bd, 0x10000, ms, ls, ms, ls]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let key = b"V\0S\0_\0V\0E\0R\0S\0I\0O\0N\0_\0I\0N\0F\0O\0\0\0\0\0";
    ensure!(
        launcher.iter().enumerate().any(|(i, byte)| *byte == 0xbd
            && launcher[..i].ends_with(key)
            && launcher[i..].starts_with(&fixed)),
        "Downloaded launcher does not report version {tag}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str) -> GitHubRelease {
        GitHubRelease {
            tag_name: tag.into(),
            name: None,
            body: None,
            html_url: format!("{RELEASES_PAGE}/tag/{tag}"),
            draft: false,
            prerelease: false,
            assets: vec![GitHubAsset {
                name: ASSET_NAME.into(),
                size: 42,
                browser_download_url: format!("{RELEASES_PAGE}/download/{tag}/{ASSET_NAME}"),
            }],
        }
    }

    #[test]
    fn selects_jagermeister_zip_and_ignores_shader_replace_zip() {
        let mut release = fixture("v1.2");
        release.assets = vec![
            GitHubAsset {
                name: EXCLUDED_ASSET_NAME.into(),
                size: 100,
                browser_download_url: format!(
                    "{RELEASES_PAGE}/download/v1.2/{EXCLUDED_ASSET_NAME}"
                ),
            },
            GitHubAsset {
                name: "other-archive.zip".into(),
                size: 200,
                browser_download_url: format!("{RELEASES_PAGE}/download/v1.2/other-archive.zip"),
            },
            GitHubAsset {
                name: ASSET_NAME.into(),
                size: 300,
                browser_download_url: format!("{RELEASES_PAGE}/download/v1.2/{ASSET_NAME}"),
            },
        ];
        let picked = select_release_asset(&release.assets).unwrap();
        assert_eq!(picked.name, ASSET_NAME);
        assert_eq!(picked.size, 300);

        // Without jagermeister-by-sher1y.zip, falls back to any other .zip except shader-replace.zip.
        release.assets.pop();
        let fallback = select_release_asset(&release.assets).unwrap();
        assert_eq!(fallback.name, "other-archive.zip");

        // With only shader-replace.zip, rejects the release.
        release.assets.pop();
        assert!(select_release_asset(&release.assets).is_err());
    }

    #[test]
    fn rejects_assets_from_untrusted_hosts() {
        let mut release = fixture("v1.2");
        release.assets[0].browser_download_url =
            "https://github.com/skuza-oss/vodka/releases/download/v1.2/jagermeister-by-sher1y.zip"
                .into();
        assert!(release_info(release, None).is_err());
    }

    #[test]
    fn latest_release_selection_respects_fork_version_1_4() {
        let current_only = select_latest_release(vec![
            fixture("v1.4"),
            fixture("v1.3.1"),
            fixture("v1.3"),
            fixture("v1.2"),
            fixture("v1.1"),
            fixture("v0.7.3-jagermeister.1"),
        ]);
        assert!(!current_only.update_available);
        assert_eq!(current_only.current_version, "1.4");
        assert_eq!(current_only.latest_version, "1.4");

        let legacy_only = select_latest_release(vec![fixture("v0.7.3-jagermeister.1")]);
        assert!(!legacy_only.update_available);
        assert_eq!(legacy_only.latest_version, "0.7.3-jagermeister.1");

        let empty = select_latest_release(vec![]);
        assert!(!empty.update_available);
        assert_eq!(empty.latest_version, "1.4");
        assert_eq!(empty.release_url, RELEASES_PAGE);

        let mut newer = fixture("v1.5");
        newer.assets.push(GitHubAsset {
            name: CHECKSUMS_NAME.into(),
            size: 128,
            browser_download_url: format!("{RELEASES_PAGE}/download/v1.5/{CHECKSUMS_NAME}"),
        });
        let updated = select_latest_release(vec![
            fixture("v1.4"),
            newer,
            fixture("v1.3.1"),
            fixture("v1.3"),
            fixture("v1.2"),
            fixture("v1.1"),
            fixture("v0.7.3-jagermeister.1"),
        ]);
        assert!(updated.update_available);
        assert_eq!(updated.latest_version, "1.5");
        assert_eq!(updated.asset_name.as_deref(), Some(ASSET_NAME));
        assert!(updated.asset_url.as_deref().unwrap().starts_with("https://git.gtahub.st/"));
        assert!(updated.checksums_url.is_some());
    }

    #[test]
    fn accepts_only_canonical_paired_older_versions() {
        for tag in [
            "1.1",
            "v01.1",
            "V1.1",
            "v1.1 ",
            "v1.1/../",
            "v1.1+local",
            "v1.1-beta",
            "v0.7.3",
            "v999.0",
            "v1.4",
        ] {
            assert!(rollback_version_against(tag, "1.4").is_err(), "{tag}");
        }
        assert!(rollback_version(&format!("v{CURRENT_VERSION}")).is_err());
        assert!(rollback_version_against("v1.1", "1.4").is_ok());
        assert!(rollback_version_against("v1.2.1", "1.4").is_ok());
        assert!(rollback_version_against("v1.3", "1.4").is_ok());
        assert!(rollback_version_against("v1.3.1", "1.4").is_ok());
    }

    #[test]
    fn history_excludes_incomplete_drafts_and_duplicates_and_sorts_numerically() {
        let mut input: Vec<_> = [
            "v1.1", "v1.2", "v1.1", "v0.7.3", "v1.2.1", "v1.2.2", "v1.2.3",
        ]
        .map(fixture)
        .into();
        input[4].draft = true;
        input[5].prerelease = true;
        input[6].assets.clear();
        assert_eq!(
            eligible_against(input, "1.5")
                .into_iter()
                .map(|i| i.latest_version)
                .collect::<Vec<_>>(),
            ["1.2", "1.1"]
        );
    }

    #[test]
    fn release_must_match_requested_tag_and_host() {
        let tag = "v1.2";
        assert!(release_info(fixture(tag), Some(tag)).is_ok());
        assert!(release_info(fixture(tag), Some("v1.3")).is_err());
        let mut bad_page = fixture(tag);
        bad_page.html_url = "https://github.com/skuza-oss/vodka/releases/tag/v1.2".into();
        assert!(release_info(bad_page, Some(tag)).is_err());
    }

    #[test]
    fn launcher_must_match_tag_and_core_stamp() {
        let core = b"MZ...VODKA-BUILD-ID:123456789abc-20261212000000;";
        let mut exe = core.to_vec();
        for c in "VS_VERSION_INFO\0\0".encode_utf16() {
            exe.extend(c.to_le_bytes());
        }
        // v1.1 -> major=1, minor=1 -> (1 << 16) | 1 = 0x0001_0001, patch=0
        for word in [0xfeef04bdu32, 0x10000, 0x0001_0001, 0, 0x0001_0001, 0] {
            exe.extend(word.to_le_bytes());
        }
        verify_pair_against("v1.1", "1.2", core, &exe).unwrap();
        assert!(verify_pair_against("v1.1.1", "1.2", core, &exe).is_err());
        exe[20] = b'f';
        assert!(verify_pair_against("v1.1", "1.2", core, &exe).is_err());
        assert!(build_stamp(b"MZ...VODKA-BUILD-ID:dev;").is_err());
    }

    #[test]
    fn missing_or_null_title_and_notes_use_the_release_tag() {
        for nullable in [false, true] {
            let mut json = serde_json::json!({
                "tag_name": "v1.2",
                "draft": false,
                "prerelease": false,
                "html_url": format!("{RELEASES_PAGE}/tag/v1.2")
            });
            if nullable {
                json["name"] = serde_json::Value::Null;
                json["body"] = serde_json::Value::Null;
            }
            let mut release: GitHubRelease = serde_json::from_value(json).unwrap();
            release.assets = fixture("v1.2").assets;
            let result = release_info(release, None).unwrap();
            assert_eq!(result.release_name, "v1.2");
            assert_eq!(result.notes, "");
            assert_eq!(result.source, "git.gtahub.st");
            assert!(result.checksums_url.is_none());
        }
    }

    #[test]
    #[ignore = "Live read-only request to fork Forgejo releases"]
    fn fork_releases_are_usable() {
        let info = latest_release().expect("Forgejo answers");
        assert_eq!(info.source, "git.gtahub.st");
        println!("fork latest v{} (update_available={})", info.latest_version, info.update_available);
    }
}
