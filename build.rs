#[cfg(windows)]
fn build_windows() {
    let file = "src/platform/windows.cc";
    let file2 = "src/platform/windows_delete_test_cert.cc";
    cc::Build::new().file(file).file(file2).compile("windows");
    println!("cargo:rustc-link-lib=WtsApi32");
    println!("cargo:rerun-if-changed={}", file);
    println!("cargo:rerun-if-changed={}", file2);
}

#[cfg(target_os = "macos")]
fn build_mac() {
    let file = "src/platform/macos.mm";
    let mut b = cc::Build::new();
    if let Ok(os_version::OsVersion::MacOS(v)) = os_version::detect() {
        let v = v.version;
        if v.contains("10.14") {
            b.flag("-DNO_InputMonitoringAuthStatus=1");
        }
    }
    let resource_control = "src/resource_control/macos.mm";
    b.flag("-std=c++17")
        .file(file)
        .file(resource_control)
        .compile("macos");
    println!("cargo:rerun-if-changed={file}");
    println!("cargo:rerun-if-changed={resource_control}");
    for framework in [
        "CoreFoundation",
        "DiskArbitration",
        "IOKit",
        "UserNotifications",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}

#[cfg(all(windows, feature = "inline"))]
fn build_manifest() {
    use std::io::Write;
    if std::env::var("PROFILE").unwrap() == "release" {
        let mut res = winres::WindowsResource::new();
        res.set_icon("res/icon.ico")
            .set_language(winapi::um::winnt::MAKELANGID(
                winapi::um::winnt::LANG_ENGLISH,
                winapi::um::winnt::SUBLANG_ENGLISH_US,
            ))
            .set_manifest_file("res/manifest.xml");
        match res.compile() {
            Err(e) => {
                write!(std::io::stderr(), "{}", e).unwrap();
                std::process::exit(1);
            }
            Ok(_) => {}
        }
    }
}

fn install_android_deps() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap();
    if target_os != "android" {
        return;
    }
    let mut target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    if target_arch == "x86_64" {
        target_arch = "x64".to_owned();
    } else if target_arch == "x86" {
        target_arch = "x86".to_owned();
    } else if target_arch == "aarch64" {
        target_arch = "arm64".to_owned();
    } else {
        target_arch = "arm".to_owned();
    }
    let target = format!("{}-android", target_arch);
    let vcpkg_root = std::env::var("VCPKG_ROOT").unwrap();
    let mut path: std::path::PathBuf = vcpkg_root.into();
    if let Ok(vcpkg_root) = std::env::var("VCPKG_INSTALLED_ROOT") {
        path = vcpkg_root.into();
    } else {
        path.push("installed");
    }
    path.push(target);
    println!(
        "cargo:rustc-link-search={}",
        path.join("lib").to_str().unwrap()
    );
    println!("cargo:rustc-link-lib=ndk_compat");
    println!("cargo:rustc-link-lib=c++");
    println!("cargo:rustc-link-lib=OpenSLES");
}

fn validate_embedded_support_config() {
    println!("cargo:rerun-if-env-changed=NEODESK_SUPPORT_CONFIG_B64");
    println!("cargo:rerun-if-env-changed=NEODESK_GENERIC_SUPPORT");
    println!("cargo:rerun-if-env-changed=NEODESK_COMPANION_VERSION");

    // A Companion build (generic support or an embedded config), from the same
    // two variables common.rs reads. common.rs compiles a build-kind marker
    // from this cfg so a workflow check can tell the kinds apart and catch a
    // Companion build that silently came out as Desktop.
    println!("cargo:rustc-check-cfg=cfg(companion_build)");
    let generic = std::env::var("NEODESK_GENERIC_SUPPORT")
        .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
        .unwrap_or(false);
    let embedded = std::env::var("NEODESK_SUPPORT_CONFIG_B64")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    if generic || embedded {
        println!("cargo:rustc-cfg=companion_build");
    }

    let Ok(value) = std::env::var("NEODESK_SUPPORT_CONFIG_B64") else {
        return;
    };
    let value = value.trim();
    if value.is_empty() {
        return;
    }
    if value.len() < 128
        || value.len() % 4 != 0
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
    {
        panic!("NEODESK_SUPPORT_CONFIG_B64 is not a valid signed base64 payload");
    }
}

fn main() {
    hbb_common::gen_version();
    validate_embedded_support_config();
    install_android_deps();
    #[cfg(all(windows, feature = "inline"))]
    build_manifest();
    #[cfg(windows)]
    build_windows();
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap();
    if target_os == "macos" {
        #[cfg(target_os = "macos")]
        build_mac();
        println!("cargo:rustc-link-lib=framework=ApplicationServices");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
