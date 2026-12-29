//! NeoDesk Desktop releases on GitHub: which one is newer than the running
//! build on the chosen channel, and which package of it to install.
//!
//! A desktop release is tagged `desktop-v<version>` on neodeskapp/neodesk-client
//! and carries `SHA256SUMS`, its ed25519 signature `SHA256SUMS.sig` (the
//! release key, the same the console checks) and `neodesk-desktop-manifest.json`
//! with each package's size. A package is installed only when the signature
//! holds, the manifest's hash is in the signed list, and the package's hash
//! in the manifest matches the signed list.
//!
//! The same release carries NeoDesk Headless, with a manifest of its own
//! (`neodesk-headless-manifest.json`) in the same signed list. A query names
//! the product, and gets a package of that product or none.

use crate::update_metadata::{UpdateArtifactQuery, UpdateProduct, VerifiedUpdateArtifact};
use hbb_common::{
    anyhow::{anyhow, Context},
    base64::{engine::general_purpose::STANDARD, Engine as _},
    bail,
    sodiumoxide::crypto::sign::{verify_detached, PublicKey, Signature},
    ResultType,
};
use serde_derive::Deserialize;
use std::{cmp::Ordering, collections::HashMap};

pub(crate) const RELEASE_REPO: &str = "neodeskapp/neodesk-client";
pub(crate) const RELEASE_TAG_PREFIX: &str = "desktop-v";
/// Releases on one page of the GitHub API's release list.
pub(crate) const RELEASES_PER_PAGE: usize = 30;
/// Pages of the release list a check reads at most.
pub(crate) const RELEASE_LIST_MAX_PAGES: u32 = 10;
pub(crate) const SUMS_FILE: &str = "SHA256SUMS";
pub(crate) const SUMS_SIGNATURE_FILE: &str = "SHA256SUMS.sig";
pub(crate) const MANIFEST_FILE: &str = "neodesk-desktop-manifest.json";
/// The manifest of the release's NeoDesk Headless packages
/// (scripts/write_headless_manifest.py).
pub(crate) const HEADLESS_MANIFEST_FILE: &str = "neodesk-headless-manifest.json";
/// The newest Stable and the newest Beta desktop release, in the form of the
/// GitHub API's release list. The release workflow puts it on the latest
/// release, where a check reads it without the API's limit of 60 requests
/// an hour per address (neodeskapp/neodesk#442).
pub(crate) const RELEASE_LIST_FILE: &str = "neodesk-desktop-releases.json";

/// Config option with the update channel: "beta", "stable", or empty for the
/// default, Stable. A server may set it through its strategy
/// (hbbs_http::sync::SERVER_MANAGED_OPTIONS).
pub(crate) const OPTION_UPDATE_CHANNEL: &str = crate::hbbs_http::sync::OPTION_UPDATE_CHANNEL;

/// Public half of the release key (base64 iwissiXvSjeFFsG8SdKEZq11uAtRLWCrD7Ky1vfY2n4=),
/// as in scripts/collect_desktop_dist.sh and the console's clientrelease keys.
pub(crate) const RELEASE_PUBLIC_KEY: [u8; 32] = [
    139, 8, 172, 178, 37, 239, 74, 55, 133, 22, 193, 188, 73, 210, 132, 102, 173, 117, 184, 11,
    81, 45, 96, 171, 15, 178, 178, 214, 247, 216, 218, 126,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateChannel {
    /// Only releases without a pre-release suffix (1.5.0).
    Stable,
    /// Release candidates and betas as well (1.5.0-rc.9).
    Beta,
}

impl UpdateChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            UpdateChannel::Stable => "stable",
            UpdateChannel::Beta => "beta",
        }
    }

    /// The channel the option `value` names. Without a choice every build
    /// is on Stable, a release candidate too: only the Beta versions switch
    /// (or the server's strategy) puts a computer on Beta.
    pub fn from_option(value: &str) -> Self {
        match value.trim() {
            "beta" => UpdateChannel::Beta,
            _ => UpdateChannel::Stable,
        }
    }
}

/// The channel this computer follows. The window reads the service's
/// options as it keeps them (the switch writes them through the service);
/// the service reads its own config.
pub fn update_channel() -> UpdateChannel {
    let value = if crate::common::is_main() {
        crate::ui_interface::get_option(OPTION_UPDATE_CHANNEL)
    } else {
        hbb_common::config::Config::get_option(OPTION_UPDATE_CHANNEL)
    };
    UpdateChannel::from_option(&value)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PreIdent {
    Number(u64),
    Text(String),
}

impl Ord for PreIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (PreIdent::Number(a), PreIdent::Number(b)) => a.cmp(b),
            (PreIdent::Number(_), PreIdent::Text(_)) => Ordering::Less,
            (PreIdent::Text(_), PreIdent::Number(_)) => Ordering::Greater,
            (PreIdent::Text(a), PreIdent::Text(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A version as NeoDesk tags them, ordered by semver precedence:
/// 1.5.0-beta.2 < 1.5.0-rc.1 < 1.5.0-rc.10 < 1.5.0 < 1.5.1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    core: [u64; 3],
    pre: Vec<PreIdent>,
}

impl Version {
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        let value = value.split_once('+').map_or(value, |(version, _)| version);
        let (core, pre) = match value.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (value, None),
        };
        let parts = core.split('.').collect::<Vec<_>>();
        if parts.len() != 3 {
            return None;
        }
        let mut numbers = [0u64; 3];
        for (number, part) in numbers.iter_mut().zip(parts) {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            *number = part.parse().ok()?;
        }
        let pre = match pre {
            None => Vec::new(),
            Some(pre) => {
                let mut idents = Vec::new();
                for ident in pre.split('.') {
                    if ident.is_empty()
                        || !ident.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    {
                        return None;
                    }
                    idents.push(if ident.bytes().all(|b| b.is_ascii_digit()) {
                        PreIdent::Number(ident.parse().ok()?)
                    } else {
                        PreIdent::Text(ident.to_owned())
                    });
                }
                idents
            }
        };
        Some(Version {
            core: numbers,
            pre,
        })
    }

    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core.cmp(&other.core).then_with(|| {
            match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            }
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The version in a desktop release tag (desktop-v1.5.0-rc.9 is 1.5.0-rc.9).
pub fn version_of_tag(tag: &str) -> Option<String> {
    let version = tag.strip_prefix(RELEASE_TAG_PREFIX)?;
    Version::parse(version)?;
    if version.contains('+') {
        return None;
    }
    Some(version.to_owned())
}

/// Whether a macOS app bundle whose CFBundleShortVersionString is
/// `bundle_version` is the build of release `release_version`. Bundle
/// versions have no pre-release suffix (Flutter takes 1.6.0 from the
/// pubspec), so the app of 1.6.0-rc.1 says 1.6.0.
pub fn bundle_version_matches(bundle_version: &str, release_version: &str) -> bool {
    let bundle_version = bundle_version.trim();
    bundle_version == release_version
        || release_version
            .split_once('-')
            .is_some_and(|(core, _)| bundle_version == core)
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewRelease {
    pub tag: String,
    pub version: String,
}

impl NewRelease {
    pub fn page_url(&self) -> String {
        release_page_url(&self.tag)
    }
}

pub fn release_page_url(tag: &str) -> String {
    format!("https://github.com/{RELEASE_REPO}/releases/tag/{tag}")
}

pub fn release_download_url(tag: &str, file_name: &str) -> String {
    format!("https://github.com/{RELEASE_REPO}/releases/download/{tag}/{file_name}")
}

/// [`RELEASE_LIST_FILE`] on the latest release. GitHub serves release
/// downloads without the API's rate limit.
pub fn release_list_file_url() -> String {
    format!("https://github.com/{RELEASE_REPO}/releases/latest/download/{RELEASE_LIST_FILE}")
}

/// Page `page` (from 1) of the GitHub API's release list, newest first.
pub fn releases_page_url(page: u32) -> String {
    format!("https://api.github.com/repos/{RELEASE_REPO}/releases?per_page={RELEASES_PER_PAGE}&page={page}")
}

/// The newest desktop release in the GitHub API's release list that is newer
/// than `running_version` and belongs to `channel`, or None when there is
/// none. Drafts, other products' tags (support-v*) and tags that are not a
/// version are skipped. A release GitHub marks as pre-release counts as one
/// even when its version has no suffix.
#[cfg(test)]
pub fn newest_release(
    releases_json: &[u8],
    running_version: &str,
    channel: UpdateChannel,
) -> ResultType<Option<NewRelease>> {
    let mut search = ReleaseSearch::new(running_version, channel)?;
    search.page(releases_json)?;
    Ok(search.newest())
}

/// [`newest_release`] over the release list page by page. The list is
/// newest first, and Companion releases and release candidates push a
/// stable release down it, so one page may not reach it.
pub struct ReleaseSearch {
    running: Version,
    channel: UpdateChannel,
    newest: Option<(Version, NewRelease)>,
}

impl ReleaseSearch {
    pub fn new(running_version: &str, channel: UpdateChannel) -> ResultType<Self> {
        let running = Version::parse(running_version)
            .ok_or_else(|| anyhow!("the running version {running_version} is not a version"))?;
        Ok(ReleaseSearch {
            running,
            channel,
            newest: None,
        })
    }

    /// Takes the next page of the list and returns whether the page after
    /// it is needed: the page is full and none of its desktop releases on
    /// the channel is as old as the running build yet.
    pub fn page(&mut self, releases_json: &[u8]) -> ResultType<bool> {
        let releases: Vec<GithubRelease> =
            serde_json::from_slice(releases_json).context("invalid release list")?;
        let full = releases.len() >= RELEASES_PER_PAGE;
        let mut reached_running = false;
        for release in releases {
            if release.draft {
                continue;
            }
            let Some(version_text) = version_of_tag(&release.tag_name) else {
                continue;
            };
            let Some(version) = Version::parse(&version_text) else {
                continue;
            };
            if self.channel == UpdateChannel::Stable
                && (release.prerelease || version.is_prerelease())
            {
                continue;
            }
            if version <= self.running {
                reached_running = true;
                continue;
            }
            if self.newest.as_ref().map_or(true, |(best, _)| version > *best) {
                self.newest = Some((
                    version,
                    NewRelease {
                        tag: release.tag_name,
                        version: version_text,
                    },
                ));
            }
        }
        Ok(full && !reached_running)
    }

    pub fn newest(self) -> Option<NewRelease> {
        self.newest.map(|(_, release)| release)
    }
}

/// The newest release on `channel` newer than `running_version`, from the
/// release list file when `list_file` gives one that reads, else from the
/// API's list, page by page through `api_page`. The file only says which
/// release to look at: what gets installed is still checked against the
/// release's signed SHA256SUMS.
pub fn find_newest_release(
    running_version: &str,
    channel: UpdateChannel,
    list_file: impl FnOnce() -> ResultType<Vec<u8>>,
    mut api_page: impl FnMut(u32) -> ResultType<Vec<u8>>,
) -> ResultType<Option<NewRelease>> {
    match list_file() {
        Ok(list) => {
            let mut search = ReleaseSearch::new(running_version, channel)?;
            match search.page(&list) {
                Ok(_) => return Ok(search.newest()),
                Err(err) => hbb_common::log::warn!(
                    "The release list file doesn't read, asking GitHub's API: {err}"
                ),
            }
        }
        Err(err) => hbb_common::log::info!("No release list file, asking GitHub's API: {err}"),
    }
    let mut search = ReleaseSearch::new(running_version, channel)?;
    for page in 1..=RELEASE_LIST_MAX_PAGES {
        if !search.page(&api_page(page)?)? {
            break;
        }
    }
    Ok(search.newest())
}

/// Checks `signature` (base64, as SHA256SUMS.sig holds it) over `sums` with
/// `public_key` and returns the list as file name to lowercase hash.
pub fn verify_signed_sums(
    sums: &[u8],
    signature: &[u8],
    public_key: &[u8; 32],
) -> ResultType<HashMap<String, String>> {
    let encoded = std::str::from_utf8(signature)
        .map_err(|_| anyhow!("the release signature is not text"))?
        .trim();
    let decoded = STANDARD
        .decode(encoded)
        .map_err(|_| anyhow!("the release signature is not base64"))?;
    if decoded.len() != 64 {
        bail!("the release signature has the wrong length");
    }
    let mut bytes = [0u8; 64];
    bytes.copy_from_slice(&decoded);
    let signature =
        Signature::from_bytes(&bytes).map_err(|_| anyhow!("the release signature is invalid"))?;
    hbb_common::sodiumoxide::init().map_err(|_| anyhow!("failed to initialize sodiumoxide"))?;
    if !verify_detached(&signature, sums, &PublicKey(*public_key)) {
        bail!("the release signature does not match SHA256SUMS");
    }
    parse_sums(sums)
}

fn parse_sums(sums: &[u8]) -> ResultType<HashMap<String, String>> {
    let text = std::str::from_utf8(sums).map_err(|_| anyhow!("SHA256SUMS is not text"))?;
    let mut hashes = HashMap::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let (hash, name) = line
            .split_once("  ")
            .or_else(|| line.split_once(" *"))
            .ok_or_else(|| anyhow!("SHA256SUMS has a line without a file name"))?;
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("SHA256SUMS has a line without a hash");
        }
        if name.is_empty() || name.contains(['/', '\\', ':']) {
            bail!("SHA256SUMS names a file that is not a plain name");
        }
        if hashes
            .insert(name.to_owned(), hash.to_ascii_lowercase())
            .is_some()
        {
            bail!("SHA256SUMS lists {name} twice");
        }
    }
    Ok(hashes)
}

#[derive(Deserialize)]
struct Manifest {
    version: String,
    assets: Vec<ManifestAsset>,
}

#[derive(Deserialize)]
struct ManifestAsset {
    name: String,
    sha256: String,
    size: u64,
}

/// The release file with the names, hashes and sizes of `product`'s packages.
pub(crate) fn manifest_file(product: UpdateProduct) -> &'static str {
    match product {
        UpdateProduct::Desktop => MANIFEST_FILE,
        UpdateProduct::Headless => HEADLESS_MANIFEST_FILE,
    }
}

/// The package file of `version` for a platform, as the release workflow
/// names them (neodesk-1.5.0-rc.9-windows-x86_64.msi). Fails when the
/// product has no such package.
pub fn package_file_name(version: &str, query: &UpdateArtifactQuery<'_>) -> ResultType<String> {
    match query.product {
        UpdateProduct::Desktop => Ok(format!(
            "{}-{version}-{}-{}.{}",
            hbb_common::config::EXE_NAME,
            query.platform,
            query.arch,
            query.format
        )),
        UpdateProduct::Headless => headless_package_file_name(version, query),
    }
}

/// NeoDesk Headless's packages have the names of their package formats
/// (packaging/headless/build-packages.sh), the one for Windows the zip's.
fn headless_package_file_name(
    version: &str,
    query: &UpdateArtifactQuery<'_>,
) -> ResultType<String> {
    let UpdateArtifactQuery {
        platform,
        arch,
        format,
        ..
    } = *query;
    let deb_arch = match (platform, arch) {
        // Only the zip of neodesk-headless.yml
        ("windows", "x86_64") if format == "zip" => {
            return Ok(format!("neodesk-headless-{version}-windows-{arch}.zip"));
        }
        ("linux", "x86_64") => "amd64",
        ("linux", "aarch64") => "arm64",
        _ => bail!("NeoDesk Headless has no update package for {platform} {arch}"),
    };
    Ok(match format {
        "deb" => format!("neodesk-headless_{version}_{deb_arch}.deb"),
        "rpm" => format!("neodesk-headless-{version}.{arch}.rpm"),
        "tar.gz" => format!("neodesk-headless-{version}-linux-{arch}.tar.gz"),
        _ => bail!("NeoDesk Headless has no {format} package"),
    })
}

/// The package of release `tag` for `query`, checked against the release's
/// signed SHA256SUMS: the release is newer than `running_version` (an older
/// signed release handed in by its address is no update), the signature, the
/// hash and version of the product's manifest, and the package's hash in both
/// lists.
pub fn verified_package(
    tag: &str,
    sums: &[u8],
    signature: &[u8],
    manifest: &[u8],
    query: &UpdateArtifactQuery<'_>,
    public_key: &[u8; 32],
    running_version: &str,
) -> ResultType<VerifiedUpdateArtifact> {
    let version = version_of_tag(tag).ok_or_else(|| anyhow!("{tag} is not a desktop release"))?;
    let running = Version::parse(running_version)
        .ok_or_else(|| anyhow!("the running version {running_version} is not a version"))?;
    if Version::parse(&version).map_or(true, |release| release <= running) {
        bail!("release {version} is not newer than the running {running_version}");
    }
    let hashes = verify_signed_sums(sums, signature, public_key)?;
    let manifest_hash = crate::update_hash::sha256_reader_hex(&mut &manifest[..])?;
    if hashes.get(manifest_file(query.product)) != Some(&manifest_hash) {
        bail!("the release manifest is not the one SHA256SUMS lists");
    }
    let manifest: Manifest =
        serde_json::from_slice(manifest).context("invalid release manifest")?;
    if manifest.version != version {
        bail!(
            "the release manifest is for {}, not {version}",
            manifest.version
        );
    }
    let file_name = package_file_name(&version, query)?;
    let sha256 = hashes
        .get(&file_name)
        .ok_or_else(|| anyhow!("release {version} has no {file_name}"))?;
    let asset = manifest
        .assets
        .iter()
        .find(|asset| asset.name == file_name)
        .ok_or_else(|| anyhow!("the release manifest has no {file_name}"))?;
    if !asset.sha256.eq_ignore_ascii_case(sha256) {
        bail!("the release manifest and SHA256SUMS disagree on {file_name}");
    }
    if asset.size == 0 {
        bail!("the release manifest gives {file_name} no size");
    }
    Ok(VerifiedUpdateArtifact {
        version,
        url: release_download_url(tag, &file_name),
        #[cfg(target_os = "macos")]
        file_name: file_name.clone(),
        size: asset.size,
        sha256: sha256.clone(),
    })
}

/// [`verified_package`] for a release that lies in a folder instead of on
/// GitHub: its signed manifest names the version.
#[cfg(any(target_os = "macos", test))]
pub fn verified_offline_package(
    sums: &[u8],
    signature: &[u8],
    manifest: &[u8],
    query: &UpdateArtifactQuery<'_>,
    public_key: &[u8; 32],
    running_version: &str,
) -> ResultType<VerifiedUpdateArtifact> {
    let version = serde_json::from_slice::<Manifest>(manifest)
        .context("invalid release manifest")?
        .version;
    let tag = format!("{RELEASE_TAG_PREFIX}{version}");
    verified_package(&tag, sums, signature, manifest, query, public_key, running_version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::sodiumoxide::crypto::sign;

    fn v(value: &str) -> Version {
        Version::parse(value).unwrap()
    }

    #[test]
    fn versions_follow_semver_precedence() {
        let ordered = [
            "1.4.9",
            "1.5.0-beta.2",
            "1.5.0-dev.42",
            "1.5.0-rc.1",
            "1.5.0-rc.2",
            "1.5.0-rc.10",
            "1.5.0",
            "1.5.1",
            "1.10.0",
        ];
        for pair in ordered.windows(2) {
            assert!(v(pair[0]) < v(pair[1]), "{} < {}", pair[0], pair[1]);
        }
        assert_eq!(v("1.5.0+build.7"), v("1.5.0"));
        for bad in ["", "1.5", "1.5.0.1", "v1.5.0", "1.5.x", "1.5.0-", "1.5.0-rc..1", "1.5.0-rc_1"] {
            assert!(Version::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn channel_is_stable_unless_beta_is_chosen() {
        // No build picks Beta by itself, a release candidate neither (A267)
        assert_eq!(UpdateChannel::from_option(""), UpdateChannel::Stable);
        assert_eq!(UpdateChannel::from_option("stable"), UpdateChannel::Stable);
        assert_eq!(UpdateChannel::from_option("other"), UpdateChannel::Stable);
        assert_eq!(UpdateChannel::from_option("beta"), UpdateChannel::Beta);
        assert_eq!(UpdateChannel::from_option(" beta "), UpdateChannel::Beta);
    }

    #[test]
    fn a_release_candidates_app_says_its_version_without_the_suffix() {
        // The app in desktop-v1.6.0-rc.1's dmg has CFBundleShortVersionString 1.6.0
        assert!(bundle_version_matches("1.6.0", "1.6.0-rc.1"));
        assert!(bundle_version_matches("1.6.0", "1.6.0"));
        assert!(bundle_version_matches("1.6.0-rc.1", "1.6.0-rc.1"));
        assert!(!bundle_version_matches("1.5.0", "1.6.0-rc.1"));
        assert!(!bundle_version_matches("1.6.1", "1.6.0-rc.1"));
        assert!(!bundle_version_matches("1.6.0", "1.6.1"));
        assert!(!bundle_version_matches("1.6.0-rc.1", "1.6.0"));
        assert!(!bundle_version_matches("", "1.6.0-rc.1"));
    }

    fn release(tag: &str, prerelease: bool, draft: bool) -> String {
        format!(r#"{{"tag_name":"{tag}","prerelease":{prerelease},"draft":{draft},"assets":[]}}"#)
    }

    fn list(releases: &[String]) -> Vec<u8> {
        format!("[{}]", releases.join(",")).into_bytes()
    }

    /// The list file as the release workflow writes it
    /// (scripts/write_desktop_release_list.py).
    fn list_file() -> Vec<u8> {
        br#"[{"tag_name":"desktop-v1.6.0-rc.1","prerelease":true,"draft":false},{"tag_name":"desktop-v1.5.0","prerelease":false,"draft":false}]"#.to_vec()
    }

    #[test]
    fn the_release_list_file_spares_the_api() {
        for (channel, tag) in [
            (UpdateChannel::Stable, "desktop-v1.5.0"),
            (UpdateChannel::Beta, "desktop-v1.6.0-rc.1"),
        ] {
            let found = find_newest_release("1.4.0", channel, || Ok(list_file()), |page| {
                panic!("asked the API for page {page}")
            })
            .unwrap();
            assert_eq!(found.map(|r| r.tag).as_deref(), Some(tag));
        }
        // Nothing newer in the file is no update, without asking the API
        let found = find_newest_release("1.5.0", UpdateChannel::Stable, || Ok(list_file()), |page| {
            panic!("asked the API for page {page}")
        })
        .unwrap();
        assert_eq!(found, None);
    }

    #[test]
    fn without_the_release_list_file_the_api_answers() {
        let api = list(&[release("desktop-v1.5.1", false, false)]);
        for file in [
            Err(anyhow!("404 Not Found")),
            Ok(b"<html>not a list</html>".to_vec()),
        ] {
            let mut pages = Vec::new();
            let found = find_newest_release("1.5.0", UpdateChannel::Stable, || file, |page| {
                pages.push(page);
                Ok(api.clone())
            })
            .unwrap();
            assert_eq!(found.map(|r| r.tag).as_deref(), Some("desktop-v1.5.1"));
            assert_eq!(pages, vec![1u32]);
        }
    }

    #[test]
    fn the_release_list_file_is_on_the_latest_release() {
        assert_eq!(
            release_list_file_url(),
            "https://github.com/neodeskapp/neodesk-client/releases/latest/download/neodesk-desktop-releases.json"
        );
    }

    #[test]
    fn beta_gets_the_newest_release_candidate() {
        let releases = list(&[
            release("desktop-v1.5.0-rc.9", true, false),
            release("desktop-v1.5.0-rc.10", true, false),
            release("desktop-v1.5.0-rc.8", true, false),
            release("support-v1.6.0", false, false),
            release("desktop-v1.7.0", false, true),
            release("desktop/1.6.0", false, false),
            release("desktop-vnext", false, false),
        ]);
        let newest = newest_release(&releases, "1.5.0-rc.8", UpdateChannel::Beta)
            .unwrap()
            .unwrap();
        assert_eq!(newest.tag, "desktop-v1.5.0-rc.10");
        assert_eq!(newest.version, "1.5.0-rc.10");
        assert_eq!(
            newest.page_url(),
            "https://github.com/neodeskapp/neodesk-client/releases/tag/desktop-v1.5.0-rc.10"
        );
    }

    #[test]
    fn stable_skips_prereleases() {
        let releases = list(&[
            release("desktop-v1.5.0-rc.9", true, false),
            release("desktop-v1.5.1", true, false),
        ]);
        assert_eq!(
            newest_release(&releases, "1.4.9", UpdateChannel::Stable).unwrap(),
            None
        );
        let releases = list(&[
            release("desktop-v1.5.0-rc.9", true, false),
            release("desktop-v1.5.0", false, false),
        ]);
        let newest = newest_release(&releases, "1.4.9", UpdateChannel::Stable)
            .unwrap()
            .unwrap();
        assert_eq!(newest.version, "1.5.0");
        // Beta takes the stable release too once it is the newest.
        let newest = newest_release(&releases, "1.5.0-rc.8", UpdateChannel::Beta)
            .unwrap()
            .unwrap();
        assert_eq!(newest.version, "1.5.0");
    }

    #[test]
    fn nothing_newer_is_no_update() {
        let releases = list(&[
            release("desktop-v1.5.0-rc.8", true, false),
            release("desktop-v1.5.0-rc.7", true, false),
        ]);
        assert_eq!(
            newest_release(&releases, "1.5.0-rc.8", UpdateChannel::Beta).unwrap(),
            None
        );
        assert_eq!(
            newest_release(&releases, "1.5.0", UpdateChannel::Beta).unwrap(),
            None
        );
        assert!(newest_release(b"{}", "1.5.0", UpdateChannel::Beta).is_err());
        assert!(newest_release(&releases, "dev", UpdateChannel::Beta).is_err());
    }

    #[test]
    fn a_stable_release_further_down_the_list_is_found() {
        // A full first page of release candidates and Companion releases
        // after desktop-v1.6.0, which is on the second page.
        let mut first = Vec::new();
        for n in 1..=RELEASES_PER_PAGE / 2 {
            first.push(release(&format!("desktop-v1.7.0-rc.{n}"), true, false));
            first.push(release(&format!("companion-v0.1.{n}"), false, false));
        }
        let first = list(&first);
        let second = list(&[
            release("desktop-v1.6.0", false, false),
            release("desktop-v1.6.0-rc.3", true, false),
            release("desktop-v1.5.0", false, false),
        ]);
        let mut search = ReleaseSearch::new("1.5.0", UpdateChannel::Stable).unwrap();
        assert!(search.page(&first).unwrap(), "stopped after the first page");
        assert!(!search.page(&second).unwrap(), "read on past 1.5.0");
        assert_eq!(search.newest().unwrap().tag, "desktop-v1.6.0");
        // Beta finds the newest candidate on the first page and stops there
        // once the page reaches the running build.
        let mut search = ReleaseSearch::new("1.7.0-rc.14", UpdateChannel::Beta).unwrap();
        assert!(!search.page(&first).unwrap());
        assert_eq!(search.newest().unwrap().tag, "desktop-v1.7.0-rc.15");
        // A short page is the end of the list.
        let mut search = ReleaseSearch::new("1.4.0", UpdateChannel::Stable).unwrap();
        assert!(!search.page(&list(&[release("companion-v0.1.1", false, false)])).unwrap());
        assert_eq!(
            releases_page_url(2),
            "https://api.github.com/repos/neodeskapp/neodesk-client/releases?per_page=30&page=2"
        );
    }

    struct Fixture {
        public: [u8; 32],
        secret: sign::SecretKey,
        sums: Vec<u8>,
        manifest: Vec<u8>,
    }

    const EXE: &str = "neodesk-1.5.0-rc.9-windows-x86_64.exe";
    const EXE_HASH: &str = "6bf93803e7bd6e42c9a57a6b7fbeb5824b364418fb060541d8738368e18595ec";
    const TAG: &str = "desktop-v1.5.0-rc.9";
    const RUNNING: &str = "1.5.0-rc.8";
    const QUERY: UpdateArtifactQuery<'static> = UpdateArtifactQuery {
        product: UpdateProduct::Desktop,
        platform: "windows",
        arch: "x86_64",
        format: "exe",
    };

    fn manifest(version: &str, hash: &str, size: u64) -> Vec<u8> {
        format!(
            r#"{{"schema_version":1,"version":"{version}","assets":[{{"name":"{EXE}","sha256":"{hash}","size":{size}}}]}}"#
        )
        .into_bytes()
    }

    fn sums_for(manifest: &[u8], exe_hash: &str) -> Vec<u8> {
        let manifest_hash = crate::update_hash::sha256_reader_hex(&mut &manifest[..]).unwrap();
        format!("{exe_hash}  {EXE}\n{manifest_hash}  {MANIFEST_FILE}\n").into_bytes()
    }

    fn fixture() -> Fixture {
        hbb_common::sodiumoxide::init().unwrap();
        let (public, secret) = sign::gen_keypair();
        let manifest = manifest("1.5.0-rc.9", EXE_HASH, 25586064);
        let sums = sums_for(&manifest, EXE_HASH);
        Fixture {
            public: public.0,
            secret,
            sums,
            manifest,
        }
    }

    fn sign_sums(sums: &[u8], secret: &sign::SecretKey) -> Vec<u8> {
        let signature = sign::sign_detached(sums, secret);
        format!("{}\n", STANDARD.encode(signature.to_bytes())).into_bytes()
    }

    #[test]
    fn a_signed_release_gives_the_package_with_hash_and_size() {
        let f = fixture();
        let signature = sign_sums(&f.sums, &f.secret);
        let package =
            verified_package(TAG, &f.sums, &signature, &f.manifest, &QUERY, &f.public, RUNNING).unwrap();
        assert_eq!(package.version, "1.5.0-rc.9");
        assert_eq!(
            package.url,
            "https://github.com/neodeskapp/neodesk-client/releases/download/desktop-v1.5.0-rc.9/neodesk-1.5.0-rc.9-windows-x86_64.exe"
        );
        assert_eq!(package.sha256, EXE_HASH);
        assert_eq!(package.size, 25586064);
        let offline = verified_offline_package(
            &f.sums, &signature, &f.manifest, &QUERY, &f.public, RUNNING,
        )
        .unwrap();
        assert_eq!((offline.sha256, offline.size), (package.sha256.clone(), package.size));
        // The download URL passes the updater's own check of asset URLs.
        assert!(crate::updater::get_update_download_file_from_url(&package.url).is_some());
    }

    #[test]
    fn a_release_signed_with_another_key_is_refused() {
        let f = fixture();
        let (_, other_secret) = sign::gen_keypair();
        let signature = sign_sums(&f.sums, &other_secret);
        let err = verified_package(TAG, &f.sums, &signature, &f.manifest, &QUERY, &f.public, RUNNING)
            .err().expect("refused");
        assert!(err.to_string().contains("signature"), "{err}");
    }

    #[test]
    fn a_changed_hash_list_is_refused() {
        let f = fixture();
        let signature = sign_sums(&f.sums, &f.secret);
        let other = "0".repeat(64);
        let tampered = String::from_utf8(f.sums.clone())
            .unwrap()
            .replace(EXE_HASH, &other)
            .into_bytes();
        assert!(
            verified_package(TAG, &tampered, &signature, &f.manifest, &QUERY, &f.public, RUNNING).is_err()
        );
    }

    #[test]
    fn a_manifest_outside_the_signed_list_is_refused() {
        let f = fixture();
        let signature = sign_sums(&f.sums, &f.secret);
        // Same package hash, but a bigger size: the manifest's own hash changes.
        let bigger = manifest("1.5.0-rc.9", EXE_HASH, 99999999);
        let err = verified_package(TAG, &f.sums, &signature, &bigger, &QUERY, &f.public, RUNNING)
            .err().expect("refused");
        assert!(err.to_string().contains("manifest"), "{err}");
    }

    #[test]
    fn an_older_release_under_a_newer_tag_is_refused() {
        let f = fixture();
        let signature = sign_sums(&f.sums, &f.secret);
        let err = verified_package(
            "desktop-v1.5.0-rc.10",
            &f.sums,
            &signature,
            &f.manifest,
            &QUERY,
            &f.public,
            RUNNING,
        )
        .err().expect("refused");
        assert!(err.to_string().contains("1.5.0-rc.10"), "{err}");
    }

    #[test]
    fn a_signed_release_not_newer_than_the_running_build_is_refused() {
        // A release page handed in by address (About, the notice, update-me)
        // skips the release list: the package check refuses a downgrade too.
        let f = fixture();
        let signature = sign_sums(&f.sums, &f.secret);
        for running in ["1.5.0-rc.9", "1.5.0-rc.10", "1.5.0", "1.6.0"] {
            let err = verified_package(TAG, &f.sums, &signature, &f.manifest, &QUERY, &f.public, running)
                .err()
                .unwrap_or_else(|| panic!("rc.9 accepted on {running}"));
            assert!(err.to_string().contains("not newer"), "{running}: {err}");
        }
        assert!(
            verified_package(TAG, &f.sums, &signature, &f.manifest, &QUERY, &f.public, "dev").is_err()
        );
        assert!(
            verified_package(TAG, &f.sums, &signature, &f.manifest, &QUERY, &f.public, "1.5.0-rc.8").is_ok()
        );
    }

    #[test]
    fn manifest_and_list_must_agree_on_the_package() {
        hbb_common::sodiumoxide::init().unwrap();
        let (public, secret) = sign::gen_keypair();
        let other = "1".repeat(64);
        let manifest = manifest("1.5.0-rc.9", &other, 25586064);
        let sums = sums_for(&manifest, EXE_HASH);
        let signature = sign_sums(&sums, &secret);
        let err = verified_package(TAG, &sums, &signature, &manifest, &QUERY, &public.0, RUNNING)
            .err().expect("refused");
        assert!(err.to_string().contains("disagree"), "{err}");
    }

    #[test]
    fn a_platform_without_a_package_is_refused() {
        let f = fixture();
        let signature = sign_sums(&f.sums, &f.secret);
        let msi = UpdateArtifactQuery {
            format: "msi",
            ..QUERY
        };
        assert!(verified_package(TAG, &f.sums, &signature, &f.manifest, &msi, &f.public, RUNNING).is_err());
    }

    const HEADLESS_TAG: &str = "desktop-v1.7.2";
    const HEADLESS_RUNNING: &str = "1.7.1";

    fn headless(arch: &'static str, format: &'static str) -> UpdateArtifactQuery<'static> {
        UpdateArtifactQuery {
            product: UpdateProduct::Headless,
            platform: "linux",
            arch,
            format,
        }
    }

    /// A different hash for each package.
    fn hash_of(name: &str) -> String {
        crate::update_hash::sha256_reader_hex(&mut name.as_bytes()).unwrap()
    }

    /// A manifest of `names`, as the release scripts write them.
    fn manifest_of(version: &str, names: &[&str]) -> Vec<u8> {
        let assets = names
            .iter()
            .map(|name| {
                format!(r#"{{"name":"{name}","sha256":"{}","size":{}}}"#, hash_of(name), name.len())
            })
            .collect::<Vec<_>>();
        format!(
            r#"{{"schema_version":1,"version":"{version}","assets":[{}]}}"#,
            assets.join(",")
        )
        .into_bytes()
    }

    const HEADLESS_NAMES: [&str; 6] = [
        "neodesk-headless_1.7.2_amd64.deb",
        "neodesk-headless_1.7.2_arm64.deb",
        "neodesk-headless-1.7.2.x86_64.rpm",
        "neodesk-headless-1.7.2.aarch64.rpm",
        "neodesk-headless-1.7.2-linux-x86_64.tar.gz",
        "neodesk-headless-1.7.2-linux-aarch64.tar.gz",
    ];
    const DESKTOP_NAMES: [&str; 3] = [
        "neodesk-1.7.2-linux-x86_64.deb",
        "neodesk-1.7.2-linux-x86_64.rpm",
        "neodesk-1.7.2-windows-x86_64.msi",
    ];

    /// Release 1.7.2 with both products, signed.
    struct BothProducts {
        public: [u8; 32],
        secret: sign::SecretKey,
        desktop: Vec<u8>,
        headless: Vec<u8>,
        sums: Vec<u8>,
    }

    /// SHA256SUMS over `packages` and both manifests.
    fn sums_of(packages: &[&str], desktop: &[u8], headless: &[u8]) -> Vec<u8> {
        let mut sums = String::new();
        for name in packages {
            sums += &format!("{}  {name}\n", hash_of(name));
        }
        for (name, manifest) in [
            ("neodesk-desktop-manifest.json", desktop),
            ("neodesk-headless-manifest.json", headless),
        ] {
            let hash = crate::update_hash::sha256_reader_hex(&mut &manifest[..]).unwrap();
            sums += &format!("{hash}  {name}\n");
        }
        sums.into_bytes()
    }

    fn both_products() -> BothProducts {
        hbb_common::sodiumoxide::init().unwrap();
        let (public, secret) = sign::gen_keypair();
        let desktop = manifest_of("1.7.2", &DESKTOP_NAMES);
        let headless = manifest_of("1.7.2", &HEADLESS_NAMES);
        let sums = sums_of(&[&DESKTOP_NAMES[..], &HEADLESS_NAMES[..]].concat(), &desktop, &headless);
        BothProducts {
            public: public.0,
            secret,
            desktop,
            headless,
            sums,
        }
    }

    impl BothProducts {
        /// What `query` gets from the release with `sums`, signed with the
        /// release's key, and `manifest`.
        fn check(
            &self,
            sums: &[u8],
            manifest: &[u8],
            query: &UpdateArtifactQuery<'_>,
            running: &str,
        ) -> ResultType<VerifiedUpdateArtifact> {
            let signature = sign_sums(sums, &self.secret);
            verified_package(HEADLESS_TAG, sums, &signature, manifest, query, &self.public, running)
        }
    }

    #[test]
    fn headless_gets_its_own_package_of_the_signed_release() {
        let r = both_products();
        for (arch, format, name) in [
            ("x86_64", "deb", HEADLESS_NAMES[0]),
            ("aarch64", "deb", HEADLESS_NAMES[1]),
            ("x86_64", "rpm", HEADLESS_NAMES[2]),
            ("aarch64", "rpm", HEADLESS_NAMES[3]),
            ("x86_64", "tar.gz", HEADLESS_NAMES[4]),
            ("aarch64", "tar.gz", HEADLESS_NAMES[5]),
        ] {
            let package = r
                .check(&r.sums, &r.headless, &headless(arch, format), HEADLESS_RUNNING)
                .unwrap_or_else(|err| panic!("{name}: {err}"));
            assert_eq!(package.version, "1.7.2");
            assert_eq!(
                package.url,
                format!("https://github.com/neodeskapp/neodesk-client/releases/download/desktop-v1.7.2/{name}")
            );
            assert_eq!(package.sha256, hash_of(name));
            assert_eq!(package.size, name.len() as u64);
        }
    }

    #[test]
    fn headless_refuses_a_release_that_is_not_newer() {
        let r = both_products();
        for running in ["1.7.2", "1.7.3", "1.8.0-rc.1", "27.1.0"] {
            let err = r
                .check(&r.sums, &r.headless, &headless("x86_64", "tar.gz"), running)
                .err()
                .unwrap_or_else(|| panic!("1.7.2 accepted on {running}"));
            assert!(err.to_string().contains("not newer"), "{running}: {err}");
        }
    }

    #[test]
    fn headless_refuses_a_release_signed_with_another_key() {
        let r = both_products();
        let (_, other_secret) = sign::gen_keypair();
        let signature = sign_sums(&r.sums, &other_secret);
        let query = headless("x86_64", "deb");
        let err = verified_package(
            HEADLESS_TAG, &r.sums, &signature, &r.headless, &query, &r.public, HEADLESS_RUNNING,
        )
        .err().expect("refused");
        assert!(err.to_string().contains("signature"), "{err}");
    }

    #[test]
    fn a_product_never_takes_the_other_ones_manifest_or_package() {
        let r = both_products();
        let desktop_deb = UpdateArtifactQuery {
            product: UpdateProduct::Desktop,
            ..headless("x86_64", "deb")
        };
        // Both signed, but each only for its own product
        for (query, manifest) in [
            (headless("x86_64", "deb"), &r.desktop),
            (desktop_deb, &r.headless),
        ] {
            let err = r.check(&r.sums, manifest, &query, HEADLESS_RUNNING).err().expect("refused");
            assert!(err.to_string().contains("manifest is not the one"), "{err}");
        }
        assert_eq!(
            r.check(&r.sums, &r.desktop, &desktop_deb, HEADLESS_RUNNING).unwrap().sha256,
            hash_of("neodesk-1.7.2-linux-x86_64.deb")
        );
        // A signed Headless manifest that lists only Desktop's packages has
        // nothing for Headless
        let mixed = manifest_of("1.7.2", &DESKTOP_NAMES);
        let sums = sums_of(&DESKTOP_NAMES, &r.desktop, &mixed);
        for format in ["deb", "rpm"] {
            let err = r
                .check(&sums, &mixed, &headless("x86_64", format), HEADLESS_RUNNING)
                .err().expect("refused");
            assert!(err.to_string().contains("has no neodesk-headless"), "{err}");
        }
    }

    #[test]
    fn headless_needs_the_same_hash_in_both_lists() {
        let r = both_products();
        let query = headless("x86_64", "deb");
        let name = HEADLESS_NAMES[0];
        let sums = String::from_utf8(r.sums.clone()).unwrap();
        let refused = |sums: &str, manifest: &[u8]| {
            r.check(sums.as_bytes(), manifest, &query, HEADLESS_RUNNING)
                .err().expect("refused").to_string()
        };

        // Another hash in the signed list than in the manifest
        let err = refused(&sums.replace(&hash_of(name), &"0".repeat(64)), &r.headless);
        assert!(err.contains("disagree"), "{err}");
        // Not in the signed list
        let err = refused(&sums.replace(&format!("{}  {name}\n", hash_of(name)), ""), &r.headless);
        assert!(err.contains("has no neodesk-headless_1.7.2_amd64.deb"), "{err}");
        // Not in the manifest
        let short = manifest_of("1.7.2", &HEADLESS_NAMES[1..]);
        let list = sums_of(&HEADLESS_NAMES, &r.desktop, &short);
        let err = refused(std::str::from_utf8(&list).unwrap(), &short);
        assert!(err.contains("manifest has no neodesk-headless_1.7.2_amd64.deb"), "{err}");
        // A manifest changed after the signature
        let changed = String::from_utf8(r.headless.clone())
            .unwrap()
            .replace(&hash_of(name), &"0".repeat(64));
        let err = refused(&sums, changed.as_bytes());
        assert!(err.contains("manifest is not the one"), "{err}");
        // The list changed after the signature
        let signature = sign_sums(&r.sums, &r.secret);
        let tampered = sums.replace(&hash_of(name), &"0".repeat(64));
        let err = verified_package(
            HEADLESS_TAG, tampered.as_bytes(), &signature, &r.headless, &query, &r.public, HEADLESS_RUNNING,
        )
        .err().expect("refused");
        assert!(err.to_string().contains("signature"), "{err}");
    }

    #[test]
    fn headless_has_its_linux_packages_and_the_zip_for_windows() {
        let zip = UpdateArtifactQuery {
            platform: "windows",
            ..headless("x86_64", "zip")
        };
        assert_eq!(package_file_name("1.7.2", &zip).unwrap(), "neodesk-headless-1.7.2-windows-x86_64.zip");
        for (platform, arch, format) in [
            ("windows", "x86_64", "exe"),
            ("windows", "x86_64", "tar.gz"),
            ("windows", "aarch64", "zip"),
            ("linux", "x86_64", "zip"),
            ("macos", "aarch64", "dmg"),
            ("linux", "arm", "deb"),
            ("linux", "x86_64", "exe"),
            ("linux", "x86_64", "unknown"),
        ] {
            let query = UpdateArtifactQuery {
                product: UpdateProduct::Headless,
                platform,
                arch,
                format,
            };
            assert!(package_file_name("1.7.2", &query).is_err(), "{platform} {arch} {format}");
        }
    }

    #[test]
    fn the_release_key_checks_the_published_rc8_list() {
        // SHA256SUMS and SHA256SUMS.sig as published with desktop-v1.5.0-rc.8.
        let sums = include_bytes!("release_tests/SHA256SUMS");
        let signature = include_bytes!("release_tests/SHA256SUMS.sig");
        let hashes = verify_signed_sums(sums, signature, &RELEASE_PUBLIC_KEY).unwrap();
        assert_eq!(
            hashes["neodesk-1.5.0-rc.8-windows-x86_64.msi"],
            "8ccf08e09cc61b3fc39ef0559e79b4139eb63fffbae4359328ae7e64beaae8e8"
        );
        assert!(verify_signed_sums(&sums[1..], signature, &RELEASE_PUBLIC_KEY).is_err());
    }

    #[test]
    fn sums_lines_must_be_hash_and_plain_name() {
        let hash = "a".repeat(64);
        assert!(parse_sums(format!("{hash}  a.exe\n{hash} *b.msi\n").as_bytes()).is_ok());
        for bad in [
            format!("{hash} a.exe"),
            format!("abc  a.exe"),
            format!("{hash}  ../a.exe"),
            format!("{hash}  a.exe\n{hash}  a.exe"),
        ] {
            assert!(parse_sums(bad.as_bytes()).is_err(), "{bad}");
        }
    }
}
