//! Hold the same transition lock as every local and managed recording start.
//! A webview check alone leaves a race while the signed update downloads.
use crate::{participant_error::ParticipantError, portable, recording_active, DesktopState};
use proctoring_client_core::FailureReason;
use std::{sync::Arc, time::Duration};
use tauri::{ipc::Channel, Manager, ResourceId, Webview};
use tauri_plugin_updater::Update;
use tokio::sync::{Mutex, OwnedMutexGuard};

fn reserve_update(
    transition: Arc<Mutex<()>>,
    active: impl FnOnce() -> Result<bool, String>,
) -> Result<OwnedMutexGuard<()>, ParticipantError> {
    let blocked = || {
        ParticipantError::new(
            FailureReason::UpdateBlocked,
            "Finish the current session activity before installing the update.",
        )
    };
    let guard = transition.try_lock_owned().map_err(|_| blocked())?;
    if active()? {
        return Err(blocked());
    }
    Ok(guard)
}

#[tauri::command]
pub(crate) async fn install_signed_update(
    webview: Webview,
    rid: ResourceId,
    progress: Channel<String>,
) -> Result<(), ParticipantError> {
    if portable::enabled() {
        return Err(ParticipantError::new(
            FailureReason::UpdateBlocked,
            "Use the organizer's portable package to update this copy.",
        ));
    }
    let update = webview
        .resources_table()
        .get::<Update>(rid)
        .map_err(|_| "Check for updates again before installing.")?;
    let app = webview.app_handle();
    let transition = app.state::<DesktopState>().recording_transition.clone();
    let _guard = reserve_update(transition, || recording_active(app))?;

    // The native future owns the guard. Failure, timeout, or cancellation
    // releases it even if the webview cannot send a follow-up command.
    let _ = progress.send("downloading".into());
    let bytes = tokio::time::timeout(Duration::from_secs(300), update.download(|_, _| {}, || {}))
        .await
        .map_err(|_| "The update download timed out.")?
        .map_err(|_| "Could not download and verify the signed update.")?;
    let _ = progress.send("verified".into());
    update
        .install(bytes)
        .map_err(|_| "Could not install the signed update.")?;
    // Windows exits on installer handoff. Elsewhere keep the guard until exit.
    #[cfg(not(target_os = "windows"))]
    app.restart();
    #[cfg(target_os = "windows")]
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // The hosted fixture supplies a generated staging policy and signatures.
    // Exercise the same verifier used by Update::download without installing
    // anything or connecting to an updater endpoint.
    #[cfg(feature = "ci-updater-qualification")]
    #[test]
    fn signed_update_accepts_only_the_trusted_payload_and_version() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        use serde_json::{json, Value};
        use tauri::test::{mock_builder, mock_context, noop_assets};
        use tauri_plugin_updater::{Error, UpdaterExt};

        let root = std::path::PathBuf::from(std::env::var_os("UPDATER_FIXTURES").unwrap());
        let read = |name: &str| std::fs::read(root.join(name)).unwrap();
        let config: Value =
            serde_json::from_slice(&read("src-tauri/tauri.updater.generated.json")).unwrap();
        let policy = &config["plugins"]["updater"];
        assert_eq!(policy["requireSignedVersion"], true);
        assert_eq!(policy["allowDowngrades"], false);
        assert_eq!(policy["pubkey"], STANDARD.encode(read("trusted.pub")));

        let mut context = mock_context(noop_assets());
        context.package_info_mut().version = "1.0.0".parse().unwrap();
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
            .configure_client(|_| panic!("offline updater fixture attempted a network request"))
            .build()
            .unwrap();
        let restore = |version: &str, signature: &str| {
            updater
                .restore_update(json!({
                    "version": version,
                    "url": "https://updates.invalid/fixture",
                    "signature": STANDARD.encode(read(signature)),
                }))
                .unwrap()
        };
        let payload = read("payload");
        let valid = restore("2.0.0", "valid.sig").unwrap();
        valid.verify(&payload).unwrap();
        let mut tampered = payload.clone();
        tampered[0] ^= 1;
        assert!(matches!(valid.verify(&tampered), Err(Error::Minisign(_))));
        assert!(matches!(
            restore("2.0.0", "foreign.sig").unwrap().verify(&payload),
            Err(Error::Minisign(_))
        ));
        assert!(matches!(
            restore("2.0.0", "unversioned.sig")
                .unwrap()
                .verify(&payload),
            Err(Error::MissingSignedVersion)
        ));
        assert!(matches!(
            restore("3.0.0", "valid.sig").unwrap().verify(&payload),
            Err(Error::SignedVersionMismatch { .. })
        ));
        assert!(restore("1.0.0", "valid.sig").is_none());
        assert!(restore("0.9.0", "valid.sig").is_none());
    }

    #[test]
    fn update_checks_capture_under_the_start_lock_and_releases_it_on_failure() {
        let transition = Arc::new(Mutex::new(()));
        let start = transition.try_lock().unwrap();
        let failed = reserve_update(transition.clone(), || panic!("start owns lock"));
        assert_eq!(failed.unwrap_err().reason, FailureReason::UpdateBlocked);
        drop(start);
        let active = reserve_update(transition.clone(), || {
            assert!(transition.try_lock().is_err());
            Ok(true)
        });
        assert_eq!(active.unwrap_err().reason, FailureReason::UpdateBlocked);
        assert!(reserve_update(transition.clone(), || Err("unknown state".into())).is_err());
        assert!(transition.try_lock().is_ok());
    }

    #[tokio::test]
    async fn delayed_install_blocks_managed_start_until_cancellation() {
        let transition = Arc::new(Mutex::new(()));
        let shared = transition.clone();
        let (ready, started) = tokio::sync::oneshot::channel();
        let download = tokio::spawn(async move {
            let _guard = reserve_update(shared, || Ok(false)).unwrap();
            ready.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        started.await.unwrap();
        assert!(transition.clone().try_lock_owned().is_err());
        assert!(reserve_update(transition.clone(), || Ok(false)).is_err());
        download.abort();
        assert!(download.await.unwrap_err().is_cancelled());
        assert!(transition.try_lock_owned().is_ok());
    }
}
