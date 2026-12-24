use super::*;
use hbb_common::sodiumoxide::crypto::sign;

struct Keys {
    public: [u8; 32],
    secret: sign::SecretKey,
}

fn keys() -> Keys {
    hbb_common::sodiumoxide::init().unwrap();
    let (public, secret) = sign::gen_keypair();
    Keys { public: public.0, secret }
}

fn signature(manifest: &[u8], secret: &sign::SecretKey) -> Vec<u8> {
    let sig = sign::sign_detached(manifest, secret);
    format!("{}\n", STANDARD.encode(sig.to_bytes())).into_bytes()
}

const HASH: &str = "4a8b06043346d016e43d6e8e4777c07aa1790c36fc7faa0749f17db8b4fd9037";

/// A generic release manifest as the release workflow writes it (no
/// version field, as releases up to companion-v0.0.14 have).
fn generic_manifest(version: &str) -> Vec<u8> {
    json!({
        "schema_version": 1,
        "sku": "neodesk-companion",
        "generic": true,
        "source_commit": "04a6175b96b9e3c19b2483d2a0b67ac27e668ba1",
        "external_config": false,
        "assets": [
            {"name": format!("NeoDesk-Companion-{version}-Linux-x64.tar.gz"), "platform": "linux", "arch": "x86_64", "format": "portable", "sha256": HASH, "size": 3},
            {"name": format!("NeoDesk-Companion-{version}-arm64.exe"), "platform": "windows", "arch": "aarch64", "format": "exe", "sha256": HASH, "size": 4},
            {"name": format!("NeoDesk-Companion-{version}-x64.exe"), "platform": "windows", "arch": "x86_64", "format": "exe", "sha256": HASH, "size": 5},
            {"name": format!("NeoDesk-Companion-{version}-x64.msi"), "platform": "windows", "arch": "x86_64", "format": "msi", "sha256": HASH.to_uppercase(), "size": 6},
        ]
    })
    .to_string()
    .into_bytes()
}

fn embedded_manifest(version: &str, bundle: &str) -> Vec<u8> {
    json!({
        "schema_version": 1,
        "sku": "neodesk-companion-embedded",
        "kind": "embedded",
        "version": version,
        "bundle": bundle,
        "generation": "abc",
        "assets": [
            {"name": "neodesk-companion-0123456789ab-windows-x64.zip", "platform": "windows", "arch": "x64", "format": "portable", "sha256": HASH, "size": 7},
            {"name": "neodesk-companion-0123456789ab-linux-x64.tar.gz", "platform": "linux", "arch": "x64", "format": "portable", "sha256": HASH, "size": 8},
        ]
    })
    .to_string()
    .into_bytes()
}

fn edited(manifest: Vec<u8>, change: impl FnOnce(&mut Value)) -> Vec<u8> {
    let mut value: Value = hbb_common::serde_json::from_slice(&manifest).unwrap();
    change(&mut value);
    value.to_string().into_bytes()
}

#[test]
fn only_installed_companions_of_both_kinds_update() {
    assert_eq!(kind_for(true, false, true, false, None), Some(Kind::Generic));
    assert_eq!(kind_for(true, false, false, true, Some("prof1")), Some(Kind::Embedded));
    // a quick support run, a copy that isn't installed
    assert_eq!(kind_for(true, true, true, false, None), None);
    assert_eq!(kind_for(false, false, true, false, None), None);
    assert_eq!(kind_for(false, false, false, true, Some("prof1")), None);
    // an embedded build from before the profile key, a download-mode
    // Companion (custom.txt, nothing compiled in), Desktop
    assert_eq!(kind_for(true, false, false, true, None), None);
    assert_eq!(kind_for(true, false, false, true, Some("  ")), None);
    assert_eq!(kind_for(true, false, false, false, Some("prof1")), None);
    assert_eq!(kind_for(true, false, false, false, None), None);
}

#[test]
fn a_generic_release_gives_the_installed_format() {
    let k = keys();
    let manifest = generic_manifest("0.0.15");
    let sig = signature(&manifest, &k.secret);
    let exe = verified_package(Kind::Generic, &manifest, &sig, &k.public, "0.0.14", None, "x86_64", "exe").unwrap();
    assert_eq!(
        exe,
        Package {
            name: "NeoDesk-Companion-0.0.15-x64.exe".to_owned(),
            version: "0.0.15".to_owned(),
            sha256: HASH.to_owned(),
            size: 5,
            format: "exe".to_owned(),
        }
    );
    let msi = verified_package(Kind::Generic, &manifest, &sig, &k.public, "0.0.14", None, "x86_64", "msi").unwrap();
    assert_eq!((msi.name.as_str(), msi.size, msi.sha256.as_str()), ("NeoDesk-Companion-0.0.15-x64.msi", 6, HASH));
    let arm = verified_package(Kind::Generic, &manifest, &sig, &k.public, "0.0.14", None, "aarch64", "exe").unwrap();
    assert_eq!(arm.name, "NeoDesk-Companion-0.0.15-arm64.exe");
}

#[test]
fn a_manifest_version_wins_over_the_name() {
    let k = keys();
    let manifest = edited(generic_manifest("0.0.15"), |m| m["version"] = json!("0.1.0"));
    let sig = signature(&manifest, &k.secret);
    let package = verified_package(Kind::Generic, &manifest, &sig, &k.public, "0.0.20", None, "x86_64", "exe").unwrap();
    assert_eq!(package.version, "0.1.0");
}

#[test]
fn a_tampered_manifest_is_refused() {
    let k = keys();
    let manifest = generic_manifest("0.0.15");
    let sig = signature(&manifest, &k.secret);
    let tampered = String::from_utf8(manifest).unwrap().replace(HASH, &"0".repeat(64)).into_bytes();
    let err = verified_package(Kind::Generic, &tampered, &sig, &k.public, "0.0.14", None, "x86_64", "exe").unwrap_err();
    assert!(err.to_string().contains("signature"), "{err}");
}

#[test]
fn a_manifest_signed_with_another_key_is_refused() {
    let (signer, other) = (keys(), keys());
    let manifest = generic_manifest("0.0.15");
    let sig = signature(&manifest, &signer.secret);
    assert!(verified_package(Kind::Generic, &manifest, &sig, &other.public, "0.0.14", None, "x86_64", "exe").is_err());
    assert!(verified_package(Kind::Generic, &manifest, b"not base64", &signer.public, "0.0.14", None, "x86_64", "exe").is_err());
}

#[test]
fn an_older_or_the_same_version_is_refused() {
    let k = keys();
    let manifest = generic_manifest("0.0.15");
    let sig = signature(&manifest, &k.secret);
    for running in ["0.0.15", "0.0.16", "1.0.0"] {
        let err = verified_package(Kind::Generic, &manifest, &sig, &k.public, running, None, "x86_64", "exe").unwrap_err();
        assert!(err.to_string().contains("not newer"), "{running}: {err}");
    }
    // a build that doesn't know its version takes a valid one
    assert!(verified_package(Kind::Generic, &manifest, &sig, &k.public, "", None, "x86_64", "exe").is_ok());
}

#[test]
fn a_missing_package_is_refused() {
    let k = keys();
    let manifest = generic_manifest("0.0.15");
    let sig = signature(&manifest, &k.secret);
    for (arch, format) in [("aarch64", "msi"), ("x86_64", "portable"), ("x86", "exe")] {
        assert!(
            verified_package(Kind::Generic, &manifest, &sig, &k.public, "0.0.14", None, arch, format).is_err(),
            "{arch} {format}"
        );
    }
}

#[test]
fn a_manifest_of_another_product_is_refused() {
    let k = keys();
    for (key, value) in [("sku", json!("neodesk-desktop")), ("generic", json!(false)), ("external_config", json!(true))] {
        let manifest = edited(generic_manifest("0.0.15"), |m| m[key] = value);
        let sig = signature(&manifest, &k.secret);
        assert!(
            verified_package(Kind::Generic, &manifest, &sig, &k.public, "0.0.14", None, "x86_64", "exe").is_err(),
            "{key}"
        );
    }
    // an embedded manifest is no generic release, and the other way round
    let manifest = embedded_manifest("0.0.15", "prof1");
    let sig = signature(&manifest, &k.secret);
    assert!(verified_package(Kind::Generic, &manifest, &sig, &k.public, "0.0.14", None, "x86_64", "portable").is_err());
    let manifest = generic_manifest("0.0.15");
    let sig = signature(&manifest, &k.secret);
    assert!(verified_package(Kind::Embedded, &manifest, &sig, &k.public, "0.0.14", Some("prof1"), "x86_64", "exe").is_err());
}

#[test]
fn a_package_entry_without_a_valid_hash_or_name_is_refused() {
    let k = keys();
    for (field, value) in [("sha256", json!("abc")), ("name", json!("../evil.exe")), ("size", json!(0))] {
        let manifest = edited(generic_manifest("0.0.15"), |m| m["assets"][2][field] = value);
        let sig = signature(&manifest, &k.secret);
        assert!(
            verified_package(Kind::Generic, &manifest, &sig, &k.public, "0.0.14", None, "x86_64", "exe").is_err(),
            "{field}"
        );
    }
}

#[test]
fn an_embedded_build_of_the_own_profile_is_taken() {
    let k = keys();
    let manifest = embedded_manifest("0.0.15", "prof1");
    let sig = signature(&manifest, &k.secret);
    let package =
        verified_package(Kind::Embedded, &manifest, &sig, &k.public, "0.0.14", Some("prof1"), "x86_64", "portable").unwrap();
    assert_eq!(package.name, "neodesk-companion-0123456789ab-windows-x64.zip");
    assert_eq!((package.version.as_str(), package.size), ("0.0.15", 7));
}

#[test]
fn an_embedded_build_of_another_profile_is_refused() {
    let k = keys();
    let manifest = embedded_manifest("0.0.15", "prof2");
    let sig = signature(&manifest, &k.secret);
    let err = verified_package(Kind::Embedded, &manifest, &sig, &k.public, "0.0.14", Some("prof1"), "x86_64", "portable")
        .unwrap_err();
    assert!(err.to_string().contains("another profile"), "{err}");
    assert!(verified_package(Kind::Embedded, &manifest, &sig, &k.public, "0.0.14", None, "x86_64", "portable").is_err());
    assert!(verified_package(Kind::Embedded, &manifest, &sig, &k.public, "0.0.14", Some(""), "x86_64", "portable").is_err());
}

#[test]
fn an_embedded_build_needs_a_newer_version() {
    let k = keys();
    let manifest = edited(embedded_manifest("0.0.15", "prof1"), |m| {
        m.as_object_mut().unwrap().remove("version");
    });
    let sig = signature(&manifest, &k.secret);
    assert!(verified_package(Kind::Embedded, &manifest, &sig, &k.public, "0.0.14", Some("prof1"), "x86_64", "portable").is_err());
    let manifest = embedded_manifest("0.0.14", "prof1");
    let sig = signature(&manifest, &k.secret);
    assert!(verified_package(Kind::Embedded, &manifest, &sig, &k.public, "0.0.14", Some("prof1"), "x86_64", "portable").is_err());
}

#[test]
fn rollback_requires_the_exact_signed_transition() {
    use sha2::{Digest, Sha256};
    let k = keys();
    let manifest = embedded_manifest("0.0.14", "prof1");
    let sig = signature(&manifest, &k.secret);
    let hint = Hint {
        kind: "embedded".into(),
        version: "0.0.14".into(),
        base: "/api/companion-update/embedded/prof1.generation/".into(),
        from: "0.0.15".into(),
        manifest_sha256: format!("{:x}", Sha256::digest(&manifest)),
        rollback: true,
    };
    let package = |hint: &Hint, running: &str, profile: &str, sig: &[u8]| {
        package_for_hint(
            hint, "windows", Kind::Embedded, &manifest, sig, &k.public,
            running, Some(profile), "x86_64", "portable",
        )
    };
    {
        // A server that no administrator allowed gets no older version in
        let _open = crate::server_rights::test_granted(false);
        assert!(package(&hint, "0.0.15", "prof1", &sig).is_err());
    }
    let _allowed = crate::server_rights::test_granted(true);
    assert_eq!(package(&hint, "0.0.15", "prof1", &sig).unwrap().version, "0.0.14");
    assert!(package(&hint, "0.0.16", "prof1", &sig).is_err());
    assert!(package(&hint, "0.0.15", "prof2", &sig).is_err());
    assert!(package(&hint, "0.0.15", "prof1", b"invalid").is_err());
    for bad in [
        Hint { rollback: false, ..hint.clone() },
        Hint { manifest_sha256: String::new(), ..hint.clone() },
        Hint { manifest_sha256: "wrong digest".into(), ..hint.clone() },
        Hint { version: "0.0.13".into(), ..hint },
    ] {
        assert!(package(&bad, "0.0.15", "prof1", &sig).is_err());
    }
}

#[test]
fn the_compiled_in_keys_are_the_servers() {
    // the console's companionreleases.DefaultPublicKey
    assert_eq!(COMPANION_RELEASE_PUBLIC_KEY, "q/rt2VD4w5uQuSMp4C02Q+dHKfICxbEvsDPHYFPqV34=");
    assert_eq!(key_for(Kind::Generic).unwrap().len(), 32);
    assert_eq!(key_for(Kind::Embedded).unwrap(), decode_key(CUSTOM_CLIENT_PUBLIC_KEY).unwrap());
    assert_ne!(key_for(Kind::Generic).unwrap(), key_for(Kind::Embedded).unwrap());
    assert!(decode_key("short").is_err());
}

#[test]
fn a_hint_names_a_path_of_the_kind() {
    let hint = |v: Value, kind| parse_hint(Some(&v), kind);
    let good = json!({"kind": "generic", "version": "0.0.15", "base": "/api/companion-update/generic/companion-v0.0.15/"});
    assert_eq!(
        hint(good.clone(), Kind::Generic),
        Some(Hint {
            kind: "generic".into(),
            version: "0.0.15".into(),
            base: "/api/companion-update/generic/companion-v0.0.15/".into(),
            from: String::new(),
            manifest_sha256: String::new(),
            rollback: false,
        })
    );
    assert!(hint(
        json!({"kind": "embedded", "version": "0.0.15", "base": "/api/companion-update/embedded/prof1/"}),
        Kind::Embedded
    )
    .is_some());
    assert_eq!(hint(good, Kind::Embedded), None);
    for base in [
        "/api/companion-update/embedded/companion-v0.0.15/",
        "https://evil.example/api/companion-update/generic/x/",
        "/api/companion-update/generic/../",
        "/api/companion-update/generic/a/b/",
        "/api/companion-update/generic/x",
        "/api/companion-update/generic//",
        "/api/companion-update/generic/.x/",
        "/downloads/companion/x/",
    ] {
        assert_eq!(hint(json!({"kind": "generic", "version": "0.0.15", "base": base}), Kind::Generic), None, "{base}");
    }
    assert_eq!(
        hint(json!({"kind": "generic", "version": "latest", "base": "/api/companion-update/generic/x/"}), Kind::Generic),
        None
    );
    assert_eq!(parse_hint(None, Kind::Generic), None);
}

#[test]
fn update_urls_go_to_the_server_that_answered() {
    assert_eq!(
        update_url(
            "https://desk.example.com/client-api/",
            "/api/companion-update/generic/companion-v0.0.15/",
            "manifest.json"
        ),
        "https://desk.example.com/client-api/api/companion-update/generic/companion-v0.0.15/manifest.json"
    );
}

#[test]
fn generic_package_names_carry_the_version() {
    assert_eq!(version_in_name("NeoDesk-Companion-0.0.15-x64.msi").as_deref(), Some("0.0.15"));
    assert_eq!(version_in_name("NeoDesk-Support-0.0.12-arm64.exe").as_deref(), Some("0.0.12"));
    assert_eq!(version_in_name("NeoDesk-Companion-1.0.0-rc.1-x64.exe").as_deref(), Some("1.0.0-rc.1"));
    assert_eq!(version_in_name("NeoDesk-Companion-0.0.15-macOS-arm64.dmg").as_deref(), Some("0.0.15"));
    assert_eq!(version_in_name("NeoDesk-Companion-1.0.0-rc.1-macOS-x64.tar.gz").as_deref(), Some("1.0.0-rc.1"));
    assert_eq!(version_in_name("NeoDesk-Companion-0.0.15-Linux-x64.tar.gz").as_deref(), Some("0.0.15"));
    assert_eq!(version_in_name("NeoDesk-Companion-x64.exe"), None);
    assert_eq!(version_in_name("neodesk-1.6.0-x86_64.exe"), None);
}

fn with_macos(manifest: Vec<u8>, assets: Value) -> Vec<u8> {
    edited(manifest, |m| {
        for asset in assets.as_array().unwrap() {
            m["assets"].as_array_mut().unwrap().push(asset.clone());
        }
    })
}

#[test]
fn a_macos_companion_takes_the_dmg_of_its_arch() {
    let k = keys();
    let manifest = with_macos(
        generic_manifest("0.0.15"),
        json!([
            {"name": "NeoDesk-Companion-0.0.15-macOS-arm64.dmg", "platform": "macos", "arch": "aarch64", "format": "dmg", "sha256": HASH, "size": 9},
            {"name": "NeoDesk-Companion-0.0.15-macOS-x64.dmg", "platform": "macos", "arch": "x86_64", "format": "dmg", "sha256": HASH, "size": 10},
            {"name": "NeoDesk-Companion-0.0.15-macOS-arm64.tar.gz", "platform": "macos", "arch": "aarch64", "format": "portable", "sha256": HASH, "size": 11},
        ]),
    );
    let sig = signature(&manifest, &k.secret);
    let take = |arch: &str| {
        verified_package_on("macos", Kind::Generic, &manifest, &sig, &k.public, "0.0.14", None, arch, macos_format(Kind::Generic))
    };
    let arm = take("aarch64").unwrap().unwrap();
    assert_eq!((arm.name.as_str(), arm.size, arm.version.as_str()), ("NeoDesk-Companion-0.0.15-macOS-arm64.dmg", 9, "0.0.15"));
    assert_eq!(take("x86_64").unwrap().unwrap().size, 10);
    // Windows takes none of them, and a release without macOS packages has none
    assert_eq!(verified_package(Kind::Generic, &manifest, &sig, &k.public, "0.0.14", None, "x86_64", "exe").unwrap().size, 5);
    let windows_only = generic_manifest("0.0.15");
    let sig2 = signature(&windows_only, &k.secret);
    assert!(verified_package_on("macos", Kind::Generic, &windows_only, &sig2, &k.public, "0.0.14", None, "x86_64", "exe").is_err());
}

#[test]
fn a_macos_embedded_build_takes_the_tar_gz_of_its_own_profile() {
    let k = keys();
    let manifest = with_macos(
        embedded_manifest("0.0.15", "prof1"),
        json!([{"name": "neodesk-companion-0123456789ab-macos-arm64.tar.gz", "platform": "macos", "arch": "arm64", "format": "portable", "sha256": HASH, "size": 12}]),
    );
    let sig = signature(&manifest, &k.secret);
    let package = verified_package_on("macos", Kind::Embedded, &manifest, &sig, &k.public, "0.0.14", Some("prof1"), "aarch64", macos_format(Kind::Embedded))
        .unwrap()
        .unwrap();
    assert_eq!(package.name, "neodesk-companion-0123456789ab-macos-arm64.tar.gz");
    assert!(verified_package_on("macos", Kind::Embedded, &manifest, &sig, &k.public, "0.0.14", Some("prof2"), "aarch64", "portable").is_err());
    assert!(verified_package_on("macos", Kind::Embedded, &manifest, &sig, &k.public, "0.0.14", Some("prof1"), "x86_64", "portable").is_err());
}

#[test]
fn the_root_service_sees_no_update_in_the_same_or_an_older_version() {
    let k = keys();
    let manifest = with_macos(
        generic_manifest("0.0.15"),
        json!([{"name": "NeoDesk-Companion-0.0.15-macOS-arm64.dmg", "platform": "macos", "arch": "aarch64", "format": "dmg", "sha256": HASH, "size": 9}]),
    );
    let sig = signature(&manifest, &k.secret);
    for running in ["0.0.15", "0.0.16"] {
        let got = verified_package_on("macos", Kind::Generic, &manifest, &sig, &k.public, running, None, "aarch64", "dmg").unwrap();
        assert!(got.is_none(), "{running}");
    }
    // A bad signature is still an error, not "no update"
    let other = keys();
    assert!(verified_package_on("macos", Kind::Generic, &manifest, &sig, &other.public, "0.0.15", None, "aarch64", "dmg").is_err());
}

#[test]
fn the_root_service_loads_from_its_kinds_path() {
    assert_eq!(root_update_base(Kind::Generic, None).as_deref(), Some("/api/companion-update/generic/latest/"));
    assert_eq!(root_update_base(Kind::Generic, Some("prof1")).as_deref(), Some("/api/companion-update/generic/latest/"));
    assert_eq!(root_update_base(Kind::Embedded, Some(" prof1 ")).as_deref(), Some("/api/companion-update/embedded/prof1/"));
    for bad in [None, Some(""), Some(".."), Some("a/b"), Some(".hidden"), Some("a b")] {
        assert_eq!(root_update_base(Kind::Embedded, bad), None, "{bad:?}");
    }
    assert_eq!(update_url("https://desk.example.com/", &root_update_base(Kind::Generic, None).unwrap(), "manifest.json"),
        "https://desk.example.com/api/companion-update/generic/latest/manifest.json");
}

#[test]
fn the_app_of_an_embedded_build_is_found_at_the_top_or_one_folder_down() {
    let make = |paths: &[&str]| {
        let dir = std::env::temp_dir().join(format!("nd-app-{}", hbb_common::rand::random::<u64>()));
        for p in paths {
            std::fs::create_dir_all(dir.join(p)).unwrap();
        }
        dir
    };
    let nested = make(&["macos-aarch64/Acme Support.app/Contents/MacOS"]);
    assert_eq!(app_in_unpacked(&nested, "Acme Support"), Some(nested.join("macos-aarch64/Acme Support.app")));
    let top = make(&["Acme Support.app/Contents"]);
    assert_eq!(app_in_unpacked(&top, "Acme Support"), Some(top.join("Acme Support.app")));
    let other = make(&["macos-aarch64/NeoDesk Companion.app"]);
    assert_eq!(app_in_unpacked(&other, "Acme Support"), None);
    let two = make(&["a/Acme Support.app", "b/Acme Support.app"]);
    assert_eq!(app_in_unpacked(&two, "Acme Support"), None);
    let deeper = make(&["x/y/Acme Support.app"]);
    assert_eq!(app_in_unpacked(&deeper, "Acme Support"), None);
    #[cfg(unix)]
    {
        let linked = make(&["real/Acme Support.app"]);
        std::os::unix::fs::symlink(linked.join("real/Acme Support.app"), linked.join("Acme Support.app")).unwrap();
        std::fs::remove_dir_all(linked.join("real")).ok();
        std::fs::create_dir_all(linked.join("real")).unwrap();
        std::os::unix::fs::symlink(&top, linked.join("real/Acme Support.app")).unwrap();
        assert_eq!(app_in_unpacked(&linked, "Acme Support"), None);
    }
    for d in [nested, top, other, two, deeper] {
        std::fs::remove_dir_all(d).ok();
    }
}
