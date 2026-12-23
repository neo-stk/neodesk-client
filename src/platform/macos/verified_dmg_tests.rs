use super::{
    verified_dmg::{
        attach_dmg, copy_and_verify_dmg_file, create_dmg_mount_point, extract_dmg_inner,
        extract_dmg_with_detach, verified_dmg_path, verify_stored_dmg, VerifiedDmg,
        HDIUTIL_DEPRECATED_MACOS_VERSION,
    },
    install_legacy_dmg_app, verified_dmg_update_source, ResultType, UpdateStagingDir,
};
use std::{
    cell::Cell,
    os::unix::fs::MetadataExt,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
};

const TEST_BUNDLE_ID: &str = "sk.neode.neodesk.desktop";
const TEST_DMG_MARKER: &[u8] = b"verified DMG";

fn create_test_dmg(test_dir: &Path) -> PathBuf {
    let source_dir = test_dir.join("source");
    let app_dir = source_dir
        .join(format!("{}.app", crate::get_app_name()))
        .join("Contents");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(app_dir.join("marker"), TEST_DMG_MARKER).unwrap();
    write_bundle_id(app_dir.parent().unwrap(), TEST_BUNDLE_ID);
    let dmg_path = test_dir.join("update.dmg");
    let (program, args): (&str, &[&str]) =
        if super::major_version() >= HDIUTIL_DEPRECATED_MACOS_VERSION
            && Path::new("/usr/sbin/diskutil").exists()
        {
            (
                "/usr/sbin/diskutil",
                &["image", "create", "from", "--format", "UDZO"],
            )
        } else {
            (
                "/usr/bin/hdiutil",
                &["create", "-quiet", "-format", "UDZO", "-srcfolder"],
            )
        };
    let output = Command::new(program)
        .args(args)
        .arg(&source_dir)
        .arg(&dmg_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    dmg_path
}

fn write_bundle_id(app: &Path, id: &str) {
    std::fs::create_dir_all(app.join("Contents")).unwrap();
    std::fs::write(
        app.join("Contents/Info.plist"),
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n             <dict><key>CFBundleIdentifier</key><string>{id}</string></dict>\n</plist>"
        ),
    )
    .unwrap();
}

fn extract_verified_dmg(verified_dmg: &VerifiedDmg, target_dir: &str) -> ResultType<()> {
    let target_path = Path::new(target_dir);
    if target_path.exists() {
        std::fs::remove_dir_all(target_path)?;
    }
    std::fs::create_dir_all(target_path)?;
    verify_stored_dmg(verified_dmg)?;
    let installed = target_path.join("installed.app");
    write_bundle_id(&installed, TEST_BUNDLE_ID);
    extract_dmg_inner(verified_dmg_path(verified_dmg)?, target_dir, &installed)
}

#[test]
fn update_dmg_mount_points_are_unique() {
    let first = create_dmg_mount_point().unwrap();
    let second = create_dmg_mount_point().unwrap();
    let are_unique = first != second;
    for mount_point in [&first, &second] {
        if mount_point.starts_with("/tmp/.rustdeskmount-") {
            std::fs::remove_dir(mount_point).unwrap();
        }
    }

    assert!(are_unique);
}

#[test]
fn verified_dmg_extracts_from_named_copy() {
    let test_dir = std::env::temp_dir().join(format!(
        "rustdesk-verified-dmg-extract-test-{}-{}",
        std::process::id(),
        hbb_common::rand::random::<u64>()
    ));
    std::fs::create_dir_all(&test_dir).unwrap();
    let dmg_path = create_test_dmg(&test_dir);
    let mut dmg_file = std::fs::File::open(&dmg_path).unwrap();
    let sha256 = crate::update_hash::sha256_reader_hex(&mut dmg_file).unwrap();
    let size = dmg_file.metadata().unwrap().len();
    let verified_dmg =
        copy_and_verify_dmg_file(&dmg_path.to_string_lossy(), &sha256, Some(size)).unwrap();
    let target_dir = test_dir.join("target");

    let result = extract_verified_dmg(&verified_dmg, &target_dir.to_string_lossy());
    let marker = std::fs::read(
        target_dir
            .join(format!("{}.app", crate::get_app_name()))
            .join("Contents/marker"),
    );
    std::fs::remove_dir_all(test_dir).unwrap();

    assert!(result.is_ok(), "{result:?}");
    assert_eq!(marker.unwrap(), TEST_DMG_MARKER);
}

#[test]
fn verified_dmg_rejects_replaced_path() {
    let test_dir = std::env::temp_dir().join(format!(
        "rustdesk-verified-dmg-replacement-test-{}-{}",
        std::process::id(),
        hbb_common::rand::random::<u64>()
    ));
    let dmg_path = create_test_dmg(&test_dir.join("trusted"));
    let mut dmg_file = std::fs::File::open(&dmg_path).unwrap();
    let sha256 = crate::update_hash::sha256_reader_hex(&mut dmg_file).unwrap();
    let size = dmg_file.metadata().unwrap().len();
    let verified_dmg =
        copy_and_verify_dmg_file(&dmg_path.to_string_lossy(), &sha256, Some(size)).unwrap();
    let replacement_dmg = create_test_dmg(&test_dir.join("replacement"));
    std::fs::remove_file(&verified_dmg.path).unwrap();
    std::fs::rename(replacement_dmg, &verified_dmg.path).unwrap();

    let result = verified_dmg_update_source(&verified_dmg);
    drop(verified_dmg);
    std::fs::remove_dir_all(test_dir).unwrap();

    assert!(result.is_err());
}

#[test]
fn verified_dmg_rejects_in_place_mutation() {
    let test_dir = std::env::temp_dir().join(format!(
        "rustdesk-verified-dmg-mutation-test-{}-{}",
        std::process::id(),
        hbb_common::rand::random::<u64>()
    ));
    let dmg_path = create_test_dmg(&test_dir);
    let mut dmg_file = std::fs::File::open(&dmg_path).unwrap();
    let sha256 = crate::update_hash::sha256_reader_hex(&mut dmg_file).unwrap();
    let size = dmg_file.metadata().unwrap().len();
    let verified_dmg =
        copy_and_verify_dmg_file(&dmg_path.to_string_lossy(), &sha256, Some(size)).unwrap();
    std::fs::write(&verified_dmg.path, b"tampered").unwrap();

    let result = verified_dmg_update_source(&verified_dmg);
    drop(verified_dmg);
    std::fs::remove_dir_all(test_dir).unwrap();

    assert!(result
        .err()
        .unwrap()
        .to_string()
        .contains("SHA256 mismatch"));
}

#[test]
fn verified_dmg_rejects_sha256_mismatch() {
    let file_path =
        std::env::temp_dir().join(format!("rustdesk-verified-dmg-test-{}", std::process::id()));
    std::fs::write(&file_path, b"rustdesk").unwrap();
    let result = copy_and_verify_dmg_file(
        &file_path.to_string_lossy(),
        "0000000000000000000000000000000000000000000000000000000000000000",
        Some(8),
    );

    std::fs::remove_file(file_path).unwrap();
    assert!(result.is_err());
}

#[test]
fn verified_dmg_rejects_symlink() {
    let test_dir = std::env::temp_dir().join(format!(
        "rustdesk-verified-dmg-symlink-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&test_dir);
    std::fs::create_dir_all(&test_dir).unwrap();
    let target_path = test_dir.join("target.dmg");
    let link_path = test_dir.join("update.dmg");
    std::fs::write(&target_path, b"rustdesk").unwrap();
    std::os::unix::fs::symlink(&target_path, &link_path).unwrap();
    let result = copy_and_verify_dmg_file(
        &link_path.to_string_lossy(),
        "304ca1638c5effa6832e0e15b958a8f74847efe4df9c3f3187216e921c168fed",
        Some(8),
    );

    std::fs::remove_dir_all(test_dir).unwrap();
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("not a regular file"));
}

#[test]
fn verified_dmg_handle_survives_path_replacement() {
    use std::io::{Read as _, Seek as _};

    let test_dir = std::env::temp_dir().join(format!(
        "rustdesk-verified-dmg-handle-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&test_dir);
    std::fs::create_dir_all(&test_dir).unwrap();
    let file_path = test_dir.join("update.dmg");
    let original_path = test_dir.join("original.dmg");
    std::fs::write(&file_path, b"rustdesk").unwrap();

    let mut verified_dmg = copy_and_verify_dmg_file(
        &file_path.to_string_lossy(),
        "304ca1638c5effa6832e0e15b958a8f74847efe4df9c3f3187216e921c168fed",
        Some(8),
    )
    .unwrap();
    std::fs::rename(&file_path, &original_path).unwrap();
    std::fs::write(&file_path, b"tampered").unwrap();

    verified_dmg.file.seek(std::io::SeekFrom::Start(0)).unwrap();
    let mut contents = Vec::new();
    verified_dmg.file.read_to_end(&mut contents).unwrap();

    std::fs::remove_dir_all(test_dir).unwrap();
    assert_eq!(contents, b"rustdesk");
}

#[test]
fn verified_dmg_guard_ejects_on_drop() {
    let test_dir = std::env::temp_dir().join(format!(
        "neodesk-verified-dmg-eject-test-{}-{}",
        std::process::id(),
        hbb_common::rand::random::<u64>()
    ));
    let dmg_path = create_test_dmg(&test_dir);
    let guard = attach_dmg(&dmg_path.to_string_lossy()).unwrap();
    let mount_point = PathBuf::from(guard.mount_point());
    assert_ne!(
        std::fs::metadata(&mount_point).unwrap().dev(),
        std::fs::metadata(mount_point.parent().unwrap())
            .unwrap()
            .dev(),
        "DMG must be mounted before dropping its guard"
    );

    drop(guard);
    let mount_metadata = std::fs::symlink_metadata(&mount_point);
    std::fs::remove_dir_all(test_dir).unwrap();

    assert!(
        matches!(mount_metadata, Err(ref err) if err.kind() == std::io::ErrorKind::NotFound),
        "DMG mount was not removed: {mount_metadata:?}"
    );
}

#[test]
fn mount_guard_keeps_ownership_when_explicit_eject_fails() {
    let test_dir = std::env::temp_dir().join(format!("neodesk-failed-eject-{}", hbb_common::rand::random::<u64>()));
    let dmg_path = create_test_dmg(&test_dir);
    let mut guard = attach_dmg(&dmg_path.to_string_lossy()).unwrap();
    let mount = PathBuf::from(guard.mount_point());
    let error = guard
        .eject_with(|_| Ok(std::process::ExitStatus::from_raw(1 << 8)))
        .unwrap_err();
    assert!(error.to_string().contains(mount.to_str().unwrap()));
    assert!(mount.exists());
    drop(guard);
    assert!(!mount.exists());
    std::fs::remove_dir_all(test_dir).unwrap();
}

#[test]
fn legacy_dmg_update_succeeds_when_eject_fails_after_install() {
    let test_dir = std::env::temp_dir().join(format!(
        "neodesk-legacy-dmg-eject-{}",
        hbb_common::rand::random::<u64>()
    ));
    let dmg_path = create_test_dmg(&test_dir);
    let guard = attach_dmg(&dmg_path.to_string_lossy()).unwrap();
    let mount = PathBuf::from(guard.mount_point());
    let installed = Cell::new(false);
    let eject_attempted = Cell::new(false);
    let result = install_legacy_dmg_app(
        guard,
        |path| {
            assert!(Path::new(&path).join("Contents/marker").is_file());
            installed.set(true);
            Ok(())
        },
        |guard| {
            assert!(installed.get());
            eject_attempted.set(true);
            guard.eject_with(|_| Ok(ExitStatus::from_raw(1 << 8)))
        },
    );
    assert!(eject_attempted.get());
    assert!(
        result.is_ok(),
        "a completed install must report success: {result:?}"
    );
    assert!(!mount.exists(), "the guard must retry the eject");
    std::fs::remove_dir_all(test_dir).unwrap();
}

#[test]
fn extraction_returns_eject_failure_and_cleans_up_mount_and_staging() {
    let test_dir = std::env::temp_dir().join(format!(
        "neodesk-extract-dmg-eject-{}",
        hbb_common::rand::random::<u64>()
    ));
    let dmg_path = create_test_dmg(&test_dir);
    let installed = test_dir.join("installed.app");
    write_bundle_id(&installed, TEST_BUNDLE_ID);
    let staging = test_dir.join("staging");
    std::fs::create_dir(&staging).unwrap();
    let mut mount = None;
    let result = {
        let staging = UpdateStagingDir(staging.to_str().unwrap().to_owned());
        extract_dmg_with_detach(
            &dmg_path.to_string_lossy(),
            &staging.0,
            &installed,
            |mount_point| {
                mount = Some(PathBuf::from(mount_point));
                assert!(Path::new(&staging.0)
                    .join(format!("{}.app/Contents/marker", crate::get_app_name()))
                    .is_file());
                Ok(ExitStatus::from_raw(1 << 8))
            },
        )
    };
    let error = result.expect_err("an eject error must fail extraction");
    let mount = mount.expect("explicit eject must be attempted");
    assert!(error.to_string().contains(mount.to_str().unwrap()));
    assert!(!mount.exists(), "the guard must retry the eject");
    assert!(!staging.exists(), "failed extraction must remove staging");
    std::fs::remove_dir_all(test_dir).unwrap();
}

#[test]
fn root_extraction_refuses_a_mismatched_mounted_bundle_before_copy() {
    let test_dir = std::env::temp_dir().join(format!("neodesk-wrong-dmg-bundle-{}", hbb_common::rand::random::<u64>()));
    let dmg_path = create_test_dmg(&test_dir);
    let installed = test_dir.join("installed.app");
    write_bundle_id(&installed, "sk.neode.neodesk.companion");
    let staging = test_dir.join("staging");
    std::fs::create_dir(&staging).unwrap();
    let error = extract_dmg_inner(
        &dmg_path.to_string_lossy(),
        &staging.to_string_lossy(),
        &installed,
    )
    .unwrap_err();
    assert!(error.to_string().contains("candidate bundle identifier mismatch"));
    assert_eq!(std::fs::read_dir(staging).unwrap().count(), 0);
    std::fs::remove_dir_all(test_dir).unwrap();
}
