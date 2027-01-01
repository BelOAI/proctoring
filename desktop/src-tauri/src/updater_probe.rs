//! Debug-only Linux lifecycle probe. The updater replaces the running desktop
//! ELF inside the disposable installation. The windowing runtime is headless.
use proctoring_client_core::Journal;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{env, fs, os::unix::process::CommandExt, process::Command, time::Duration};
use tauri::test::{mock_builder, mock_context, noop_assets};
use tauri_plugin_updater::{Error, UpdaterExt};
use uuid::Uuid;

fn pending_recording(seed: bool) -> Value {
    let mut journal = Journal::open_with_media_root("queue.db", "media").unwrap();
    let session = Uuid::from_u128(1);
    let object = Uuid::from_u128(2);
    let bytes = include_bytes!("../../../crates/contracts/tests/fixtures/fmp4-video.mp4");
    if seed {
        journal.admit(session, i64::MAX, i64::MAX).unwrap();
        journal
            .finalize_segment(
                session,
                object,
                "display:1",
                0,
                1_000,
                31_000,
                "video/mp4",
                &bytes[..],
            )
            .unwrap();
    }
    let pending = journal.pending_uploads(session).unwrap();
    assert_eq!(pending.len(), 1);
    let segment = &pending[0];
    assert_eq!(segment.registration.object_id, object);
    let queued = fs::read(&segment.path).unwrap();
    assert_eq!(queued, &bytes[..]);
    assert_eq!(
        segment.registration.sha256,
        hex::encode(Sha256::digest(&queued))
    );
    serde_json::to_value(&segment.registration).unwrap()
}

pub fn run() {
    let version = option_env!("PROCTORING_FIXTURE_VERSION").expect("fixture build required");
    let command = env::args().nth(2).unwrap();
    let executable = env::current_exe().unwrap();
    assert_eq!(
        executable,
        env::current_dir().unwrap().join("proctoring-desktop")
    );
    let recording = pending_recording(command == "seed");
    let status = match command.as_str() {
        "seed" | "inspect" | "relaunched" => command.as_str(),
        "update" => {
            let config: Value = serde_json::from_slice(
                &fs::read("src-tauri/tauri.updater.generated.json").unwrap(),
            )
            .unwrap();
            let policy = &config["plugins"]["updater"];
            assert_eq!(policy["allowDowngrades"], false);
            assert_eq!(policy["requireSignedVersion"], true);
            let mut context = mock_context(noop_assets());
            context.package_info_mut().version = version.parse().unwrap();
            context
                .config_mut()
                .plugins
                .0
                .insert("updater".into(), policy.clone());
            let app = mock_builder()
                .plugin(tauri_plugin_updater::Builder::new().build())
                .build(context)
                .unwrap();
            let updater = app
                .updater_builder()
                .no_proxy()
                .executable_path(&executable)
                .timeout(Duration::from_secs(60))
                .build()
                .unwrap();
            tauri::async_runtime::block_on(async {
                let update = match updater.check().await {
                    Ok(Some(update)) => update,
                    Ok(None) => return "no-offer",
                    Err(Error::Serialization(_)) => return "invalid-feed",
                    Err(err) => panic!("check failed: {err:?}"),
                };
                let mut received = 0;
                let bytes = match update.download(|n, _| received += n, || {}).await {
                    Ok(bytes) => bytes,
                    Err(Error::Reqwest(_)) if received > 0 => return "interrupted",
                    Err(Error::Minisign(_)) => return "untrusted",
                    Err(Error::SignedVersionMismatch { .. }) => return "substituted",
                    Err(err) => panic!("download failed: {err:?}"),
                };
                match update.install(bytes) {
                    Err(Error::BinaryNotFoundInArchive) => "restored",
                    Err(err) => panic!("install failed: {err}"),
                    Ok(()) => panic!(
                        "relaunch failed: {}",
                        Command::new(&executable)
                            .args(["--ci-updater-lifecycle", "relaunched"])
                            .exec()
                    ),
                }
            })
        }
        _ => panic!("unexpected updater probe command"),
    };
    println!(
        "{}",
        json!({"version": version, "status": status, "recording": recording})
    );
}
