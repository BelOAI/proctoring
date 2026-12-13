fn main() {
    for name in [
        "PROCTORING_OIDC_ISSUER",
        "PROCTORING_OIDC_CLIENT_ID",
        "PROCTORING_OIDC_AUDIENCE",
        "PROCTORING_API_BASE",
        "PROCTORING_EVIDENCE_HOST",
        "PROCTORING_KEYRING_SERVICE",
        "PROCTORING_UPDATE_CHANNEL",
    ] {
        println!("cargo:rerun-if-env-changed={name}");
    }
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    #[cfg(target_os = "macos")]
    if target_os == "macos" {
        swift_rs::SwiftLinker::new("13.0")
            .with_package("ProctoringMacCapture", "../native/macos")
            .link();
        for framework in [
            "AVFoundation",
            "ScreenCaptureKit",
            "CoreMedia",
            "CoreVideo",
            "CoreGraphics",
            "AppKit",
            "Foundation",
            "AudioToolbox",
            "CoreAudio",
        ] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
        println!("cargo:rerun-if-changed=../native/macos");
    }
    #[cfg(not(target_os = "macos"))]
    let _ = target_os;
    let capabilities_pattern =
        if std::env::var_os("CARGO_FEATURE_CI_INSTALLED_QUALIFICATION").is_some() {
            "./capabilities/*.json"
        } else {
            "./capabilities/default.json"
        };
    println!("cargo:rerun-if-changed=capabilities");
    tauri_build::try_build(
        tauri_build::Attributes::new().capabilities_path_pattern(capabilities_pattern),
    )
    .expect("failed to build Tauri application metadata");
}
