use crate::CaptureError;
use ashpd::desktop::{
    PersistMode,
    camera::Camera,
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
};
use std::os::fd::OwnedFd;

/// One portal-authorized PipeWire stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortalStream {
    /// Stable PipeWire object serial, when supported by the portal backend.
    pub pipewire_serial: Option<u64>,
    /// Compatibility node ID. Node IDs can be reused after topology changes.
    pub node_id: u32,
    pub position: Option<(i32, i32)>,
    pub size: Option<(i32, i32)>,
}

/// Live XDG ScreenCast session. Keep this object alive for the entire capture;
/// closing the portal session revokes the PipeWire remote.
pub struct PortalDisplaySession {
    _portal: Screencast,
    _session: ashpd::desktop::Session<Screencast>,
    remote: Option<OwnedFd>,
    streams: Vec<PortalStream>,
    restore_token: Option<String>,
}

/// Permission-scoped camera portal session. The returned FD is restricted to
/// camera sources selected and approved by the desktop portal.
pub struct PortalCameraSession {
    _camera: Camera,
    remote: Option<OwnedFd>,
}

impl PortalCameraSession {
    pub async fn request_access() -> Result<Self, CaptureError> {
        let camera = Camera::new()
            .await
            .map_err(|error| map_portal_error(error.to_string()))?;
        if !camera
            .is_present()
            .await
            .map_err(|error| map_portal_error(error.to_string()))?
        {
            return Err(CaptureError::SourceUnavailable(
                "no camera is available through the camera portal".into(),
            ));
        }
        camera
            .request_access(Default::default())
            .await
            .map_err(|error| map_portal_error(error.to_string()))?;
        let remote = camera
            .open_pipe_wire_remote(Default::default())
            .await
            .map_err(|error| map_portal_error(error.to_string()))?;
        Ok(Self {
            _camera: camera,
            remote: Some(remote),
        })
    }

    pub fn take_pipewire_remote(&mut self) -> Result<OwnedFd, CaptureError> {
        self.remote.take().ok_or_else(|| {
            CaptureError::Backend("camera PipeWire remote FD was already transferred".into())
        })
    }
}

impl PortalDisplaySession {
    /// Opens a multi-monitor ScreenCast session and prompts for the user's
    /// consent. `multiple=true` allows the portal UI to select up to all
    /// available displays; the caller must verify the selected set against the
    /// session's capture policy before recording.
    pub async fn request_monitors() -> Result<Self, CaptureError> {
        Self::select_monitors(false, None).await
    }

    /// Ask the portal to renew its own previous grant. The compositor remains
    /// free to prompt again, return no token, or refuse permission.
    pub async fn managed_monitors(token: Option<&str>) -> Result<Self, CaptureError> {
        Self::select_monitors(true, token).await
    }

    pub fn restore_token(&self) -> Option<&str> {
        self.restore_token.as_deref()
    }

    async fn select_monitors(managed: bool, token: Option<&str>) -> Result<Self, CaptureError> {
        let portal = Screencast::new()
            .await
            .map_err(|error| map_portal_error(error.to_string()))?;
        let session = portal
            .create_session(Default::default())
            .await
            .map_err(|error| map_portal_error(error.to_string()))?;
        portal
            .select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_cursor_mode(CursorMode::METADATA)
                    .set_sources(SourceType::MONITOR)
                    .set_multiple(true)
                    .set_restore_token(token)
                    .set_persist_mode(if managed {
                        PersistMode::ExplicitlyRevoked
                    } else {
                        PersistMode::DoNot
                    }),
            )
            .await
            .map_err(|error| map_portal_error(error.to_string()))?;

        let streams = portal
            .start(&session, None, Default::default())
            .await
            .map_err(|error| map_portal_error(error.to_string()))?
            .response()
            .map_err(|error| map_portal_error(error.to_string()))?;
        if streams.streams().is_empty() {
            return Err(CaptureError::SourceUnavailable(
                "the portal returned no display streams".into(),
            ));
        }

        let stream_descriptors = streams
            .streams()
            .iter()
            .map(|stream| PortalStream {
                pipewire_serial: stream.pipewire_serial(),
                node_id: stream.pipe_wire_node_id(),
                position: stream.position(),
                size: stream.size(),
            })
            .collect();
        let remote = portal
            .open_pipe_wire_remote(&session, Default::default())
            .await
            .map_err(|error| map_portal_error(error.to_string()))?;

        Ok(Self {
            _portal: portal,
            _session: session,
            remote: Some(remote),
            restore_token: streams.restore_token().map(str::to_owned),
            streams: stream_descriptors,
        })
    }

    pub fn streams(&self) -> &[PortalStream] {
        &self.streams
    }

    /// Start a bounded raw-video ingest worker on this permission-scoped
    /// portal session. One PipeWire stream is connected for each monitor the
    /// user selected. The session itself must stay alive while ingest runs.
    pub fn start_video_capture(
        &mut self,
        clock: crate::SessionClock,
    ) -> Result<crate::VideoCapture, CaptureError> {
        let remote = self.take_pipewire_remote()?;
        crate::VideoCapture::start(remote, self.streams.clone(), clock)
    }

    /// Transfer the portal FD to the PipeWire ingest worker. It can be taken
    /// once; the session itself remains alive until this struct is dropped.
    pub fn take_pipewire_remote(&mut self) -> Result<OwnedFd, CaptureError> {
        self.remote.take().ok_or_else(|| {
            CaptureError::Backend("PipeWire remote FD was already transferred".into())
        })
    }
}

fn map_portal_error(message: String) -> CaptureError {
    let normalized = message.to_ascii_lowercase();
    if normalized.contains("cancel") || normalized.contains("denied") {
        CaptureError::PermissionDenied
    } else {
        CaptureError::Backend(message)
    }
}
