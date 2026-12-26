use super::release::{
    find_newest_release, manifest_file, release_download_url, release_list_file_url,
    releases_page_url, verified_package, version_of_tag, NewRelease, UpdateChannel,
    RELEASE_PUBLIC_KEY, RELEASE_REPO, SUMS_FILE, SUMS_SIGNATURE_FILE,
};
#[cfg(any(target_os = "linux", windows))]
use super::{
    download::ensure_verified_update_artifact,
    release::{package_file_name, RELEASE_LIST_FILE},
};
use super::download::Source;
use crate::update_metadata::{UpdateArtifactQuery, UpdateProduct, VerifiedUpdateArtifact};
use hbb_common::{bail, ResultType};
use std::{
    io::Read,
    path::{Component, Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

const UPDATE_SIDECAR_HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const UPDATE_METADATA_SIDECAR_MAX_BYTES: u64 = 1024 * 1024;
const RELEASE_LIST_MAX_BYTES: u64 = 4 * 1024 * 1024;

lazy_static::lazy_static! {
    static ref VERIFIED_UPDATE_ARTIFACT: Mutex<Option<VerifiedUpdateArtifact>> = Mutex::new(None);
}

pub(crate) fn current_update_platform() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "windows"
    }
    #[cfg(target_os = "macos")]
    {
        "macos"
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        std::env::consts::OS
    }
}

pub(crate) fn current_update_arch() -> &'static str {
    #[cfg(all(target_os = "windows", not(feature = "flutter")))]
    {
        "x86"
    }
    #[cfg(not(all(target_os = "windows", not(feature = "flutter"))))]
    {
        std::env::consts::ARCH
    }
}

pub(crate) fn current_update_format(update_msi: bool) -> &'static str {
    #[cfg(any(
        not(target_os = "windows"),
        all(target_os = "windows", not(feature = "flutter"))
    ))]
    let _ = update_msi;
    #[cfg(all(target_os = "windows", feature = "flutter"))]
    {
        if update_msi {
            return "msi";
        }
        "exe"
    }
    #[cfg(all(target_os = "windows", not(feature = "flutter")))]
    {
        "exe"
    }
    #[cfg(target_os = "macos")]
    {
        "dmg"
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        "unknown"
    }
}

pub fn current_update_artifact_query(update_msi: bool) -> UpdateArtifactQuery<'static> {
    UpdateArtifactQuery {
        product: UpdateProduct::Desktop,
        platform: current_update_platform(),
        arch: current_update_arch(),
        format: current_update_format(update_msi),
    }
}

pub fn verified_update_artifact_for_release_page_url(
    release_page_url: &str,
    query: UpdateArtifactQuery<'_>,
) -> ResultType<VerifiedUpdateArtifact> {
    let artifact = verified_update_artifact_from_release_page_url(release_page_url, &query)?;
    *VERIFIED_UPDATE_ARTIFACT.lock().unwrap() = Some(artifact.clone());
    Ok(artifact)
}

pub fn verified_update_artifact_for_download_url(
    download_url: &str,
) -> ResultType<VerifiedUpdateArtifact> {
    VERIFIED_UPDATE_ARTIFACT
        .lock()
        .unwrap()
        .as_ref()
        .filter(|artifact| artifact.url == download_url)
        .cloned()
        .ok_or_else(|| hbb_common::anyhow::anyhow!("update artifact was not verified"))
}

pub(super) fn verified_update_artifact_from_release_page_url(
    update_url: &str,
    query: &UpdateArtifactQuery<'_>,
) -> ResultType<VerifiedUpdateArtifact> {
    let tag = release_tag_from_page_url(update_url)?;
    let sums = fetch_update_sidecar_bytes(Source::GitHub, &release_download_url(&tag, SUMS_FILE))?;
    let signature =
        fetch_update_sidecar_bytes(Source::GitHub, &release_download_url(&tag, SUMS_SIGNATURE_FILE))?;
    let manifest = fetch_update_sidecar_bytes(
        Source::GitHub,
        &release_download_url(&tag, manifest_file(query.product)),
    )?;
    verified_package(
        &tag,
        &sums,
        &signature,
        &manifest,
        query,
        &RELEASE_PUBLIC_KEY,
        crate::VERSION,
    )
}

/// The desktop release tag of a release page URL
/// (https://github.com/neodeskapp/neodesk-client/releases/tag/desktop-v1.5.0-rc.9).
pub(super) fn release_tag_from_page_url(update_url: &str) -> ResultType<String> {
    let prefix = format!("https://github.com/{RELEASE_REPO}/releases/tag/");
    let Some(tag) = update_url
        .strip_prefix(&prefix)
        .map(|tag| tag.trim_end_matches('/'))
    else {
        bail!("Update URL is not a NeoDesk Desktop release page: {}", update_url);
    };
    if version_of_tag(tag).is_none() {
        bail!("Update URL is not a desktop release: {}", update_url);
    }
    Ok(tag.to_owned())
}

/// The newest release on `channel` newer than the running build, from the
/// release list file on the latest release, or else GitHub's release list.
pub(super) fn fetch_newest_release(channel: UpdateChannel) -> ResultType<Option<NewRelease>> {
    find_newest_release(
        crate::VERSION,
        channel,
        || fetch_update_sidecar_bytes(Source::GitHub, &release_list_file_url()),
        fetch_release_list_page,
    )
}

/// Where NeoDesk Headless gets a release from. Both are only the transport:
/// what comes from either is checked with the release key.
#[cfg(any(target_os = "linux", windows))]
pub(super) enum HeadlessSource {
    GitHub,
    /// The API address of the server the computer is joined to
    Server(String),
}

/// A package that was downloaded and checked.
#[cfg(any(target_os = "linux", windows))]
pub(super) struct VerifiedRelease {
    pub version: String,
}

/// Where the joined server keeps the files of a release, by tag, and of the
/// newest one under "latest", with the names they have on GitHub.
#[cfg(any(target_os = "linux", windows))]
const HEADLESS_SERVER_PATH: &str = "/api/headless-update";

#[cfg(any(target_os = "linux", windows))]
impl std::fmt::Display for HeadlessSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HeadlessSource::GitHub => f.write_str("GitHub"),
            HeadlessSource::Server(api) => write!(f, "the server {api}"),
        }
    }
}

#[cfg(any(target_os = "linux", windows))]
impl HeadlessSource {
    pub fn github() -> Self {
        HeadlessSource::GitHub
    }

    pub fn server(api: &str) -> Self {
        HeadlessSource::Server(api.to_owned())
    }

    /// GitHub only over trusted HTTPS, the joined server the way the
    /// Companion's updates reach theirs.
    fn transport(&self) -> Source {
        match self {
            HeadlessSource::GitHub => Source::GitHub,
            HeadlessSource::Server(_) => Source::Server,
        }
    }

    fn list_url(&self) -> ResultType<String> {
        match self {
            #[cfg(feature = "update-test")]
            HeadlessSource::GitHub => {
                Ok(format!("{}/latest/download/{RELEASE_LIST_FILE}", test_releases()?))
            }
            #[cfg(not(feature = "update-test"))]
            HeadlessSource::GitHub => Ok(release_list_file_url()),
            HeadlessSource::Server(api) if api.is_empty() => bail!("no server is set"),
            HeadlessSource::Server(api) => {
                Ok(format!("{api}{HEADLESS_SERVER_PATH}/latest/{RELEASE_LIST_FILE}"))
            }
        }
    }

    fn file_url(&self, tag: &str, name: &str) -> ResultType<String> {
        match self {
            #[cfg(feature = "update-test")]
            HeadlessSource::GitHub => Ok(format!("{}/download/{tag}/{name}", test_releases()?)),
            #[cfg(not(feature = "update-test"))]
            HeadlessSource::GitHub => Ok(release_download_url(tag, name)),
            HeadlessSource::Server(api) => {
                Ok(format!("{api}{HEADLESS_SERVER_PATH}/{tag}/{name}"))
            }
        }
    }

    /// The newest release on `channel` that is newer than the running build.
    pub fn newest(&self, channel: UpdateChannel) -> ResultType<Option<NewRelease>> {
        let list = self
            .list_url()
            .and_then(|url| fetch_update_sidecar_bytes(self.transport(), &url));
        #[cfg(not(feature = "update-test"))]
        if matches!(self, HeadlessSource::GitHub) {
            return find_newest_release(crate::VERSION, channel, || list, fetch_release_list_page);
        }
        let list = list?;
        find_newest_release(crate::VERSION, channel, || Ok(list), |_| bail!("the list doesn't read"))
    }

    /// Downloads this computer's portable package of release `tag` to
    /// `path`, checked against the release's signature.
    pub fn package(&self, tag: &str, path: &Path) -> ResultType<VerifiedRelease> {
        let query = UpdateArtifactQuery {
            product: UpdateProduct::Headless,
            platform: current_update_platform(),
            // Not Desktop's word for it, which is x86 without Flutter
            arch: std::env::consts::ARCH,
            format: if cfg!(windows) { "zip" } else { "tar.gz" },
        };
        let file = |name: &str| {
            fetch_update_sidecar_bytes(self.transport(), &self.file_url(tag, name)?)
        };
        let package = verified_package(
            tag,
            &file(SUMS_FILE)?,
            &file(SUMS_SIGNATURE_FILE)?,
            &file(manifest_file(query.product))?,
            &query,
            &RELEASE_PUBLIC_KEY,
            crate::VERSION,
        )?;
        let name = package_file_name(&package.version, &query)?;
        ensure_verified_update_artifact(
            self.transport(),
            &self.file_url(tag, &name)?,
            path,
            package.size,
            &package.sha256,
        )?;
        Ok(VerifiedRelease {
            version: package.version,
        })
    }
}

/// A test build never asks GitHub, also when nobody told it where else.
#[cfg(all(any(target_os = "linux", windows), feature = "update-test"))]
fn test_releases() -> ResultType<String> {
    let base = super::headless::releases_base();
    if base.is_empty() || base.contains("github.com") {
        bail!("an update-test build has no address for its releases");
    }
    Ok(base)
}

fn fetch_release_list_page(page: u32) -> ResultType<Vec<u8>> {
    let url = releases_page_url(page);
    let client = Source::GitHub.client(&url)?;
    let mut response = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "NeoDesk-Client-Updater")
        .timeout(UPDATE_SIDECAR_HTTP_REQUEST_TIMEOUT)
        .send()?;
    if !response.status().is_success() {
        bail!("Failed to read the release list: {}", response.status());
    }
    read_limited_response_bytes(&mut response, RELEASE_LIST_MAX_BYTES, "Release list")
}

/// A small file of a Companion update on its server (a manifest or its
/// signature), at most 1 MB.
pub(super) fn fetch_update_file(url: &str) -> ResultType<Vec<u8>> {
    fetch_update_sidecar_bytes(Source::Server, url)
}

/// [`fetch_update_file`], with None when the server answers 404 (it has no
/// such update).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn fetch_update_file_if_there(url: &str) -> ResultType<Option<Vec<u8>>> {
    let client = Source::Server.client(url)?;
    let mut response = client
        .get(url)
        .timeout(UPDATE_SIDECAR_HTTP_REQUEST_TIMEOUT)
        .send()?;
    if response.status().as_u16() == 404 {
        return Ok(None);
    }
    if !response.status().is_success() {
        bail!("Failed to download update metadata sidecar: {}", response.status());
    }
    read_limited_response_bytes(
        &mut response,
        UPDATE_METADATA_SIDECAR_MAX_BYTES,
        "Update metadata sidecar",
    )
    .map(Some)
}

fn fetch_update_sidecar_bytes(source: Source, url: &str) -> ResultType<Vec<u8>> {
    let client = source.client(url)?;
    let mut response = client
        .get(url)
        .timeout(UPDATE_SIDECAR_HTTP_REQUEST_TIMEOUT)
        .send()?;
    if !response.status().is_success() {
        bail!(
            "Failed to download update metadata sidecar: {}",
            response.status()
        );
    }
    read_limited_response_bytes(
        &mut response,
        UPDATE_METADATA_SIDECAR_MAX_BYTES,
        "Update metadata sidecar",
    )
}

fn read_limited_response_bytes<R: Read>(
    reader: &mut R,
    limit: u64,
    what: &str,
) -> ResultType<Vec<u8>> {
    let mut limited_reader = reader.take(limit.saturating_add(1));
    let mut bytes = Vec::new();
    limited_reader.read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        bail!("{what} exceeds maximum allowed size of {limit} bytes");
    }
    Ok(bytes)
}

pub fn get_update_download_file_from_url(url: &str) -> Option<PathBuf> {
    let parsed = url::Url::parse(url).ok()?;
    // Check the raw prefix before Url normalizes default ports.
    if !url.starts_with("https://github.com/")
        || parsed.scheme() != "https"
        || parsed.host_str() != Some("github.com")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }

    let mut segments = parsed.path_segments()?;
    let owner = segments.next()?;
    let repo = segments.next()?;
    let releases = segments.next()?;
    let download = segments.next()?;
    let tag = segments.next()?;
    let filename = segments.next()?;

    if owner != "neodeskapp"
        || repo != "neodesk-client"
        || releases != "releases"
        || download != "download"
        || tag.is_empty()
        || segments.next().is_some()
        || !is_plain_update_filename(filename)
    {
        return None;
    }

    Some(std::env::temp_dir().join(filename))
}

fn is_plain_update_filename(filename: &str) -> bool {
    if filename.is_empty()
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains(':')
    {
        return false;
    }

    let mut components = Path::new(filename).components();
    matches!(
        components.next(),
        Some(Component::Normal(name)) if name.to_str() == Some(filename)
    ) && components.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_download_file_accepts_expected_github_asset_urls() {
        let file = get_update_download_file_from_url(
            "https://github.com/neodeskapp/neodesk-client/releases/download/desktop-v1.5.0/neodesk-1.5.0-x86_64.dmg",
        )
        .expect("valid GitHub release asset URL");

        assert_eq!(
            file.file_name().and_then(|name| name.to_str()),
            Some("neodesk-1.5.0-x86_64.dmg")
        );
    }

    #[test]
    fn update_download_file_rejects_untrusted_or_malformed_urls() {
        for url in [
            "http://github.com/neodeskapp/neodesk-client/releases/download/1/rustdesk.exe",
            "https://example.com/rustdesk.exe",
            "https://github.com/other/project/releases/download/1/rustdesk.exe",
            "https://github.com/rustdesk/rustdesk/releases/download/1.4.0/rustdesk-1.4.0-x86_64.exe",
            "https://github.com/neodeskapp/neodesk/releases/download/v3.6.0/neodesk.exe",
            "https://github.com/neodeskapp/neodesk-client/releases/download/1/",
            "https://github.com/neodeskapp/neodesk-client/releases/download/1/nested/rustdesk.exe",
            "https://github.com/neodeskapp/neodesk-client/releases/download/1/C:rustdesk.exe",
            "https://user@github.com/neodeskapp/neodesk-client/releases/download/1/rustdesk.exe",
            "https://github.com:443/neodeskapp/neodesk-client/releases/download/1/rustdesk.exe",
            "https://github.com/neodeskapp/neodesk-client/releases/download/1/rustdesk.exe?download=1",
            "https://github.com/neodeskapp/neodesk-client/releases/download/1/rustdesk.exe#download",
            "not a url",
        ] {
            assert!(get_update_download_file_from_url(url).is_none(), "{url}");
        }
    }

    #[test]
    fn release_page_urls_name_a_desktop_tag() {
        assert_eq!(
            release_tag_from_page_url(
                "https://github.com/neodeskapp/neodesk-client/releases/tag/desktop-v1.5.0-rc.9"
            )
            .unwrap(),
            "desktop-v1.5.0-rc.9"
        );
        for url in [
            "https://github.com/neodeskapp/neodesk-client/releases/tag/support-v1.5.0",
            "https://github.com/neodeskapp/neodesk-client/releases/tag/desktop-v1.5.0/../x",
            "https://github.com/rustdesk/rustdesk/releases/tag/1.4.6",
            "https://github.com/neodeskapp/neodesk/releases/tag/desktop-v1.5.0",
            "http://github.com/neodeskapp/neodesk-client/releases/tag/desktop-v1.5.0",
            "https://github.com:443/neodeskapp/neodesk-client/releases/tag/desktop-v1.5.0",
            "https://user@github.com/neodeskapp/neodesk-client/releases/tag/desktop-v1.5.0",
            "https://github.com/neodeskapp/neodesk-client/releases/tag/desktop-v1.5.0?x=1",
            "https://github.com/neodeskapp/neodesk-client/releases/tag/desktop-v1.5.0#a",
            "https://github.com/neodeskapp/neodesk-client/releases/tag/desktop-v1.5.0%2F..",
            "https://github.com/neodeskapp/neodesk-client/releases/download/desktop-v1.5.0/x.exe",
        ] {
            assert!(release_tag_from_page_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn release_files_come_only_over_trusted_https() {
        let url = format!("{}/SHA256SUMS", super::super::download::serve_plain_http(b"sums"));
        assert!(fetch_update_sidecar_bytes(Source::GitHub, &url).is_err());
        // A Companion's server may run on plain HTTP
        assert_eq!(fetch_update_file(&url).unwrap(), b"sums");
    }

    #[test]
    fn limited_sidecar_reader_rejects_oversized_payloads() {
        let mut payload: &[u8] = b"rustdesk";
        assert_eq!(
            read_limited_response_bytes(&mut payload, 8, "sidecar")
                .unwrap()
                .len(),
            8
        );

        let mut oversized: &[u8] = b"too-large";
        assert!(read_limited_response_bytes(&mut oversized, 4, "sidecar").is_err());
    }
}
