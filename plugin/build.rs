// Explicit native callback permissions; no wildcard or business command grant.
const COMMANDS: &[&str] = &[
    "push_dom",
    "push_logs",
    "set_pointed_element",
    "push_ipc_event",
    "push_capture_events",
    "capture_self_test",
    "push_event",
    "push_runtime",
    "page_ready",
];

// objc2-core-media (via xcap) links CoreMedia. The macOS 27 SDK redirects
// the *whole framework* to @rpath/libswiftCoreMedia.dylib for deployment
// targets below 10.14.4, including rustc's x86_64 default of 10.12.
// Cargo forwards framework search paths to consumers, unlike rustc-link-arg.
fn macos_core_media() {
    use std::{env, fs, path::PathBuf, process::Command};

    println!("cargo:rerun-if-env-changed=SDKROOT");
    println!("cargo:rerun-if-env-changed=DEVELOPER_DIR");
    let sdk = env::var_os("SDKROOT")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.parent().is_some())
        .unwrap_or_else(|| {
            let output = Command::new("xcrun")
                .args(["--sdk", "macosx", "--show-sdk-path"])
                .output()
                .expect("locate the macOS SDK");
            assert!(
                output.status.success(),
                "xcrun could not locate the macOS SDK"
            );
            PathBuf::from(String::from_utf8(output.stdout).unwrap().trim())
        });
    let stub = sdk.join("System/Library/Frameworks/CoreMedia.framework/CoreMedia.tbd");
    println!("cargo:rerun-if-changed={}", stub.display());
    let contents = fs::read_to_string(stub).expect("read the CoreMedia SDK stub");
    // Keep the SDK's symbol-specific redirects and other platforms intact.
    const REDIRECT: &str = "'$ld$previous$@rpath/libswiftCoreMedia.dylib$$1$10.9$10.14.4$$',";
    if contents.contains(REDIRECT) {
        let search = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("frameworks");
        let framework = search.join("CoreMedia.framework");
        fs::create_dir_all(&framework).unwrap();
        fs::write(
            framework.join("CoreMedia.tbd"),
            contents.replace(REDIRECT, ""),
        )
        .unwrap();
        println!("cargo:rustc-link-search=framework={}", search.display());
    }
}

fn main() {
    if std::env::var("TARGET").as_deref() == Ok("x86_64-apple-darwin")
        && std::env::var_os("CARGO_FEATURE_XCAP").is_some()
    {
        macos_core_media();
    }

    // Tauri enables Common Controls v6, but tauri-plugin's builder does not
    // embed an application manifest into this crate's Windows test harness.
    // Without activation, the loader selects comctl32 v5 and can fail before
    // any test runs (STATUS_ENTRYPOINT_NOT_FOUND). Match Tauri's own test fix:
    // https://github.com/tauri-apps/tauri/issues/11028
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        let manifest = std::path::PathBuf::from(
            std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo sets the package directory"),
        )
        .join("windows-test-manifest.xml");
        println!("cargo:rerun-if-changed={}", manifest.display());
        // These arguments apply to this package's link targets, including its
        // lib-test executable; they are not propagated as consumer rustflags.
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", manifest.display());
    }

    tauri_plugin::Builder::new(COMMANDS)
        .global_api_script_path("./js/bridge.js")
        .build();
}
