//! Local, root-peer-only bridge to the visible managed desktop.
//! The device secret and OAuth access token never enter this process.
use crate::{auth, installation, linux_capture as capture, live_policy};
use proctoring_contracts::AdmissionResponse;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    io,
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tauri::{AppHandle, Manager};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::Mutex,
};
use uuid::Uuid;
use zeroize::Zeroizing;

#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Status {
        id: Option<Uuid>,
    },
    Start {
        id: Uuid,
        api_base: String,
        admission: AdmissionResponse,
    },
    Stop {
        id: Uuid,
    },
    Submit {
        id: Uuid,
    },
}

type Reply = Result<Value, &'static str>;

pub fn listen(app: AppHandle) -> io::Result<()> {
    if !installation::get().is_some_and(|profile| profile.managed_linux) {
        return Err(io::Error::other(
            "Missing managed Linux installation profile",
        ));
    }
    let dir = PathBuf::from(
        std::env::var_os("XDG_RUNTIME_DIR")
            .ok_or_else(|| io::Error::other("Missing session runtime directory"))?,
    );
    let path = dir.join("proctoring-recorder.sock");
    if let Err(error) = std::fs::remove_file(&path) {
        if error.kind() != io::ErrorKind::NotFound {
            return Err(error);
        }
    }
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    tauri::async_runtime::spawn(async move {
        let Ok(listener) = tokio::net::UnixListener::from_std(listener) else {
            return;
        };
        let operation = Arc::new(Mutex::new(None));
        while let Ok((mut stream, _)) = listener.accept().await {
            if !stream.peer_cred().is_ok_and(|peer| peer.uid() == 0) {
                continue;
            }
            let app = app.clone();
            let operation = operation.clone();
            tauri::async_runtime::spawn(async move {
                let result =
                    match tokio::time::timeout(Duration::from_secs(5), read(&mut stream)).await {
                        Ok(Some(command)) => match operation.try_lock() {
                            Ok(mut current) => execute(&app, command, &mut current).await,
                            Err(_) => Err("busy"),
                        },
                        _ => Err("invalid_message"),
                    };
                let reply = result.unwrap_or_else(|error| json!({"ok":false,"error":error}));
                let _ = stream.write_all(format!("{reply}\n").as_bytes()).await;
            });
        }
    });
    Ok(())
}

async fn read(stream: &mut UnixStream) -> Option<Command> {
    let mut line = Zeroizing::new(Vec::new());
    let mut reader = BufReader::new(stream.take(131073));
    reader.read_until(b'\n', &mut line).await.ok()?;
    if line.len() > 131072 || line.last() != Some(&b'\n') {
        return None;
    }
    serde_json::from_slice(&line).ok()
}

// A repeated stop is harmless only while it refers to the same recording.
// The capture adapter checks the identifier again when it takes the task.
fn should_stop(requested: Uuid, current: Option<&str>, state: &str) -> Result<bool, &'static str> {
    if current != Some(requested.to_string().as_str()) {
        return Err("recording_changed");
    }
    Ok(state == "recording")
}

async fn execute(app: &AppHandle, command: Command, operation: &mut Option<Uuid>) -> Reply {
    match command {
        Command::Start {
            id,
            api_base,
            admission,
        } => {
            if installation::api_base() != Some(api_base.as_str()) {
                return Err("installation_mismatch");
            }
            if crate::recording_active(app).map_err(|_| "not_ready")? {
                if *operation == Some(id) {
                    return status(app, *operation, None);
                }
                return Err("busy");
            }
            let window = app.get_webview_window("main").ok_or("not_ready")?;
            window.show().map_err(|_| "not_ready")?;
            window.unminimize().map_err(|_| "not_ready")?;
            let session =
                auth::admit_machine(app, admission).map_err(|_| "local_admission_failed")?;
            let policy = live_policy::recording_policy(session)
                .await
                .map_err(|_| "policy_unavailable")?
                .policy;
            let cameras = capture::linux_camera_devices()
                .await
                .map_err(|_| "camera_unavailable")?;
            let audio = capture::linux_audio_devices().map_err(|_| "audio_unavailable")?;
            let selected = audio
                .into_iter()
                .filter(|item| {
                    item.role == Some("microphone")
                        || (item.role == Some("systemAudio") && item.default_monitor)
                })
                .map(|item| capture::AudioSelection {
                    device_id: item.id,
                    role: item.role.unwrap().into(),
                })
                .collect();
            let result = capture::start_durable(
                app.clone(),
                app.state(),
                app.state(),
                session.to_string(),
                selected,
                None,
                Some(cameras.into_iter().map(|item| item.id).collect()),
                Some(policy.required),
                Some(policy),
            )
            .await
            .map_err(|_| "capture_failed")?;
            *operation = Some(id);
            if !result.recording_ready {
                return Err("capture_failed");
            }
        }
        Command::Stop { id } => {
            let current = capture::linux_recording_status(app.state()).map_err(|_| "not_ready")?;
            if should_stop(id, current.recording_id.as_deref(), &current.state)? {
                let window = app.get_webview_window("main").ok_or("not_ready")?;
                capture::linux_stop_recording(
                    window.as_ref().window(),
                    app.state(),
                    id.to_string(),
                )
                .await
                .map_err(|_| "stop_failed")?;
            }
        }
        Command::Submit { id } => {
            let before = status(app, *operation, Some(id))?;
            if before["session_state"] == "completed" || before["submission_requested"] == true {
                return Ok(before);
            }
            auth::set_submission_requested(app.clone(), id, true)
                .map_err(|_| "submission_failed")?;
            return status(app, *operation, Some(id));
        }
        Command::Status { id } => return status(app, *operation, id),
    }
    status(app, *operation, None)
}

fn status(app: &AppHandle, operation: Option<Uuid>, session: Option<Uuid>) -> Reply {
    let recorder = capture::linux_recording_status(app.state()).map_err(|_| "not_ready")?;
    let inputs = capture::linux_capture_status(app.state()).map_err(|_| "not_ready")?;
    let expected = inputs.display_streams.len() + inputs.active_audio.len() + inputs.cameras.len();
    let mut response = json!({
        "ok":true,"api_base":installation::api_base(),"operation_id":operation,
        "state":recorder.state,"active":crate::recording_active(app).map_err(|_|"not_ready")?,
        "recording_id":recorder.recording_id,"session_id":recorder.session_id,
        "sampled_sources":recorder.sampled_sources,"expected_sources":expected,
        "finalized_segments":recorder.finalized_segments,"capture_error":recorder.last_error.is_some()
    });
    if let Some(id) = session {
        let local = app
            .state::<crate::DesktopState>()
            .journal
            .lock()
            .map_err(|_| "journal_unavailable")?
            .local_session(id)
            .map_err(|_| "journal_unavailable")?
            .ok_or("unknown_session")?;
        response["requested_session_id"] = json!(id);
        response["session_state"] = json!(local.status);
        response["pending_segments"] = json!(local.pending_segments);
        response["confirmed_segments"] = json!(local.confirmed_segments);
        response["submission_requested"] = json!(local.submission_requested);
        response["upload_error"] = json!(local.last_upload_error.is_some());
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_is_idempotent_but_never_targets_a_replacement_recording() {
        let id = Uuid::new_v4();
        let current = id.to_string();
        assert_eq!(should_stop(id, Some(&current), "recording"), Ok(true));
        assert_eq!(should_stop(id, Some(&current), "stopped"), Ok(false));
        assert_eq!(should_stop(id, None, "idle"), Err("recording_changed"));
        assert_eq!(
            should_stop(Uuid::new_v4(), Some(&current), "recording"),
            Err("recording_changed")
        );
    }

    #[tokio::test]
    async fn accepts_only_one_bounded_frame_and_known_commands() {
        for (raw, valid) in [
            (br#"{"command":"status"}"#.to_vec(), true),
            (br#"{"command":"stop"}"#.to_vec(), false),
            (br#"{"command":"start","id":"wrong"}"#.to_vec(), false),
            (
                br#"{"command":"status","issuer":"https://wrong.example"}"#.to_vec(),
                false,
            ),
            (vec![b' '; 131073], false),
        ] {
            let (mut a, mut b) = UnixStream::pair().unwrap();
            let task = tokio::spawn(async move {
                let _ = a.write_all(&raw).await;
                let _ = a.write_all(b"\n").await;
            });
            assert_eq!(read(&mut b).await.is_some(), valid);
            drop(b);
            task.await.unwrap();
        }
    }
}
