//! The signed files of a release for an update from a disk image without a
//! network (`--update <dmg>`, manual_update.rs). They lie next to the image
//! under the names they have on the release page.

use super::release::{MANIFEST_FILE, SUMS_FILE, SUMS_SIGNATURE_FILE};
use hbb_common::{anyhow::Context, bail, ResultType};
use std::{io::Read, path::Path};

const UPDATE_SIDECAR_MAX_BYTES: u64 = 1024 * 1024;

/// The signed files of a release that belong next to its disk image: the
/// Companion's when `companion` is set, else Desktop's.
pub(crate) fn release_sidecars(companion: bool) -> &'static [&'static str] {
    if companion {
        &["manifest.json", "manifest.sig"]
    } else {
        &[SUMS_FILE, SUMS_SIGNATURE_FILE, MANIFEST_FILE]
    }
}

/// Reads `names` from the folder of `dmg_path`. The error names every file
/// that isn't there.
pub(crate) fn read_release_sidecars(dmg_path: &str, names: &[&str]) -> ResultType<Vec<Vec<u8>>> {
    let folder = match Path::new(dmg_path).parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder,
        _ => Path::new("."),
    };
    let missing = names
        .iter()
        .copied()
        .filter(|name| {
            std::fs::symlink_metadata(folder.join(name))
                .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
        })
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        bail!(
            "The update was not installed: its signature can't be checked. Missing in {}: {}. Download them from the release of the disk image and put them next to it.",
            folder.display(),
            missing.join(", ")
        );
    }
    names
        .iter()
        .map(|name| read_update_sidecar(&folder.join(name).to_string_lossy()))
        .collect()
}

pub(crate) fn read_update_sidecar(path: &str) -> ResultType<Vec<u8>> {
    let path_metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("failed to inspect update sidecar {path}"))?;
    if !path_metadata.file_type().is_file() {
        bail!("update sidecar is not a regular file: {path}");
    }
    if path_metadata.len() > UPDATE_SIDECAR_MAX_BYTES {
        bail!("update sidecar exceeds maximum size: {path}");
    }
    let file = std::fs::File::open(path)
        .with_context(|| format!("failed to open update sidecar {path}"))?;
    let mut bytes = Vec::new();
    file.take(UPDATE_SIDECAR_MAX_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > UPDATE_SIDECAR_MAX_BYTES {
        bail!("update sidecar exceeds maximum size: {path}");
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_dmg_needs_every_signed_file_next_to_it() {
        let dir = std::env::temp_dir().join(format!("nd-offline-dmg-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let dmg = dir.join("neodesk-1.7.0-macos-aarch64.dmg");
        let dmg = dmg.to_str().unwrap();
        for companion in [false, true] {
            let names = release_sidecars(companion);
            let error = read_release_sidecars(dmg, names).unwrap_err().to_string();
            for name in names {
                assert!(error.contains(name), "{error}");
            }
            for name in &names[1..] {
                std::fs::write(dir.join(name), name).unwrap();
            }
            let error = read_release_sidecars(dmg, names).unwrap_err().to_string();
            assert!(error.contains(&format!(": {}. ", names[0])), "{error}");
            std::fs::write(dir.join(names[0]), names[0]).unwrap();
            let files = read_release_sidecars(dmg, names).unwrap();
            assert!(files.iter().zip(names).all(|(file, name)| file == name.as_bytes()));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
