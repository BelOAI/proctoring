use crate::{CaptureError, SessionClock};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, StreamConfig};
use crossbeam_channel::{Receiver, Sender, bounded};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

const DEFAULT_QUEUE_DEPTH: usize = 48;
const MAX_CALLBACK_FRAMES: usize = 48_000;

/// The operator must choose the role explicitly. In particular, a PipeWire
/// monitor source is a separate system-audio track; it must never be inferred
/// from a device's display name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioRole {
    Microphone,
    SystemAudio,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub label: String,
    pub role: Option<AudioRole>,
    pub default_monitor: bool,
}

#[derive(Debug)]
pub enum AudioMessage {
    Samples {
        role: AudioRole,
        timestamp_ns: u64,
        sample_rate: u32,
        channels: u16,
        samples_f32: Vec<f32>,
    },
    Discontinuity {
        role: AudioRole,
        timestamp_ns: u64,
        reason: String,
    },
}

pub fn enumerate_audio_devices() -> Result<Vec<AudioDevice>, CaptureError> {
    let host = cpal::default_host();
    let devices = host
        .input_devices()
        .map_err(CaptureError::from_cpal)?
        .filter_map(|device| {
            let id = device.id().ok()?.to_string();
            let description = device.description().ok()?;
            let default_monitor = description.extended().any(|line| line == "PipeWire input: default monitor");
            let role = description.extended().find_map(|line| match line {
                "PipeWire input: source" => Some(AudioRole::Microphone),
                "PipeWire input: monitor" | "PipeWire input: default monitor" => Some(AudioRole::SystemAudio),
                _ => None,
            });
            let label = if default_monitor { "Default system audio".to_owned() } else { description.name().to_owned() };
            Some(AudioDevice { id, label, role, default_monitor })
        })
        .collect();
    Ok(devices)
}

/// Running input stream. The backend callback performs only conversion into a
/// bounded packet and a nonblocking enqueue. Full queues become an explicit
/// discontinuity count, never an unbounded allocation or callback stall.
pub struct AudioCapture {
    _stream: cpal::Stream,
    receiver: Receiver<AudioMessage>,
    dropped_callbacks: Arc<AtomicU64>,
}

impl AudioCapture {
    pub fn start(
        device_id: &str,
        role: AudioRole,
        clock: SessionClock,
    ) -> Result<Self, CaptureError> {
        Self::start_with_capacity(device_id, role, clock, DEFAULT_QUEUE_DEPTH)
    }

    pub fn start_with_capacity(
        device_id: &str,
        role: AudioRole,
        clock: SessionClock,
        queue_depth: usize,
    ) -> Result<Self, CaptureError> {
        if queue_depth == 0 {
            return Err(CaptureError::Unsupported(
                "audio queue depth must be at least one".into(),
            ));
        }
        let host = cpal::default_host();
        let device = host
            .input_devices()
            .map_err(CaptureError::from_cpal)?
            .find(|candidate| candidate.id().is_ok_and(|id| id.to_string() == device_id))
            .ok_or_else(|| CaptureError::SourceUnavailable(device_id.to_owned()))?;
        let supported = device
            .default_input_config()
            .map_err(CaptureError::from_cpal)?;
        let sample_format = supported.sample_format();
        let config = StreamConfig {
            channels: supported.channels(),
            sample_rate: supported.sample_rate(),
            buffer_size: cpal::BufferSize::Default,
        };
        let sample_rate = config.sample_rate;
        let channels = config.channels;

        let (sender, receiver) = bounded(queue_depth);
        let dropped_callbacks = Arc::new(AtomicU64::new(0));
        let stream = build_input_stream(
            &device,
            config,
            sample_format,
            role,
            clock,
            sender,
            Arc::clone(&dropped_callbacks),
            sample_rate,
            channels,
        )?;
        stream.play().map_err(CaptureError::from_cpal)?;
        Ok(Self {
            _stream: stream,
            receiver,
            dropped_callbacks,
        })
    }

    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<AudioMessage, crossbeam_channel::RecvTimeoutError> {
        self.receiver.recv_timeout(timeout)
    }

    /// Stop the backend stream, then synchronously pass all already queued
    /// blocks to `consume`. The queue is bounded by its configured capacity.
    pub fn stop_and_drain<F>(self, mut consume: F)
    where
        F: FnMut(AudioMessage),
    {
        let Self {
            _stream,
            receiver,
            dropped_callbacks: _,
        } = self;
        drop(_stream);
        for message in receiver.try_iter() {
            consume(message);
        }
    }

    /// Callback count dropped because the bounded worker queue filled or a
    /// callback exceeded the configured maximum. The recorder must turn a
    /// nonzero delta into a coverage-gap event.
    pub fn dropped_callbacks(&self) -> u64 {
        self.dropped_callbacks.load(Ordering::Relaxed)
    }
}

fn build_input_stream(
    device: &Device,
    config: StreamConfig,
    format: SampleFormat,
    role: AudioRole,
    clock: SessionClock,
    sender: Sender<AudioMessage>,
    dropped: Arc<AtomicU64>,
    sample_rate: u32,
    channels: u16,
) -> Result<cpal::Stream, CaptureError> {
    macro_rules! stream_for {
        ($sample:ty, $convert:expr) => {{
            let data_sender = sender.clone();
            let data_dropped = Arc::clone(&dropped);
            let data_clock = clock.clone();
            device
                .build_input_stream::<$sample, _, _>(
                    config,
                    move |samples, _info| {
                        if samples.len() > MAX_CALLBACK_FRAMES * 2 {
                            data_dropped.fetch_add(1, Ordering::Relaxed);
                            return;
                        }
                        let samples_f32 = samples.iter().copied().map($convert).collect();
                        let packet = AudioMessage::Samples {
                            role,
                            timestamp_ns: data_clock.now_ns(),
                            sample_rate,
                            channels,
                            samples_f32,
                        };
                        if data_sender.try_send(packet).is_err() {
                            data_dropped.fetch_add(1, Ordering::Relaxed);
                        }
                    },
                    {
                        let error_sender = sender.clone();
                        let error_dropped = Arc::clone(&dropped);
                        let error_clock = clock.clone();
                        move |error| {
                            let message = AudioMessage::Discontinuity {
                                role,
                                timestamp_ns: error_clock.now_ns(),
                                reason: error.to_string(),
                            };
                            if error_sender.try_send(message).is_err() {
                                error_dropped.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    },
                    Some(Duration::from_secs(3)),
                )
                .map_err(CaptureError::from_cpal)
        }};
    }

    match format {
        SampleFormat::F32 => stream_for!(f32, |value: f32| value),
        SampleFormat::I16 => stream_for!(i16, |value: i16| value as f32 / i16::MAX as f32),
        SampleFormat::U16 => stream_for!(u16, |value: u16| (value as f32 - 32768.0) / 32768.0),
        _ => Err(CaptureError::Unsupported(format!(
            "audio sample format {format:?} is not supported by this backend"
        ))),
    }
}
