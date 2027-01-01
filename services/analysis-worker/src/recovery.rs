//! Single-sample, bounded recovery. The only file is the original encoded
//! object in private media staging. Decoded frames and OCR text stay in memory.
use super::timing;
use super::*;
use ffmpeg_next as av;
use proctoring_analysis_runtime::{
    face_presence::{FacePresenceAnalyzer, YuNetNativeBackend},
    ocr::{self, NativeOcrBackend, OcrRequest, OcrStatus, TesseractOcrBackend},
};
use proctoring_contracts::{
    fmp4,
    recovery::{Detector, Observation, RecoveryTask, UnavailableReason as Reason},
};
use std::time::Instant;

pub fn run(api: &Api, config: &Config, session: Uuid, deadline: i64) -> Result<(), String> {
    if api.heartbeat.is_none() {
        return Err("Recovery requires a queue lease".into());
    }
    let path = format!("/internal/v1/analysis/sessions/{session}/recovery");
    let mut previous = 0;
    let mut backends = Backends::default();
    while let Some(task) = timing::measure("recovery_page", || {
        api.get_json::<Option<RecoveryTask>>(&path)
    })? {
        let item = &task.media;
        if task.version != 1
            || task.id <= previous
            || now_seconds() >= deadline
            || item.content_type != "video/mp4"
            || item.media_profile.as_deref() != Some(fmp4::PROFILE)
            || item.media_validation_status != "valid"
            || !(1..=fmp4::MAX_OBJECT_BYTES as i64).contains(&item.size_bytes)
            || item.started_at_ms < 1
            || item.started_at_ms > task.start_ms
            || item.ended_at_ms < task.end_ms
            || task.start_ms >= task.end_ms
            || task.end_ms - task.start_ms > 10000
            || item.ended_at_ms - item.started_at_ms > fmp4::MAX_OBJECT_DURATION_MS
            || !matches_source(task.detector, &item.source_id)
        {
            return Err("Invalid recovery task binding".into());
        }
        previous = task.id;
        let bytes = timing::measure("video_get", || download_media(&api.client, item))?;
        fmp4::validate(&bytes, fmp4::TrackKind::Video)
            .map_err(|_| "Rejected invalid recovery object")?;
        let input = write_temp_file(&config.temp_dir, "recovery", &bytes)?;
        drop(bytes);
        let frame = decode(
            &input.0,
            task.start_ms - item.started_at_ms,
            task.end_ms - item.started_at_ms,
            task.detector,
        );
        drop(input);
        api.check_heartbeat()?;
        if now_seconds() >= deadline {
            return Err("Retention expired".into());
        }
        let result = frame
            .and_then(|(offset, pixels)| {
                let phase = match task.detector {
                    Detector::ScreenOcr => "ocr",
                    _ => "face_presence",
                };
                timing::measure(phase, || {
                    backends.run(
                        task.detector,
                        &item.source_id,
                        item.started_at_ms + offset,
                        &pixels,
                    )
                })
            })
            .unwrap_or_else(|reason| Observation::Unavailable { reason });
        if !result.valid_for(task.detector, task.start_ms, task.end_ms) || now_seconds() >= deadline
        {
            return Err("Recovery result outside authorized bounds".into());
        }
        let saved: bool = timing::measure("recovery_submit", || {
            api.post_json(&format!("{path}/{}", task.id), &result)
        })?;
        if !saved {
            return Err("Recovery result was not acknowledged".into());
        }
    }
    Ok(())
}

fn matches_source(detector: Detector, source: &str) -> bool {
    match detector {
        Detector::ScreenOcr => {
            source.starts_with("display:") || source.starts_with("display-node:")
        }
        Detector::FacePresence => source.starts_with("camera:"),
    }
}

#[derive(Default)]
struct Backends {
    face: Option<Option<YuNetNativeBackend>>,
    ocr: Option<Option<TesseractOcrBackend>>,
}
impl Backends {
    fn run(
        &mut self,
        detector: Detector,
        source: &str,
        at_ms: i64,
        pixels: &[u8],
    ) -> Result<Observation, Reason> {
        match detector {
            Detector::FacePresence => {
                let backend = self
                    .face
                    .get_or_insert_with(|| YuNetNativeBackend::discover_from_env().ok())
                    .as_ref()
                    .ok_or(Reason::Model)?;
                let mut analyzer =
                    FacePresenceAnalyzer::new(source).map_err(|_| Reason::Inference)?;
                let result = analyzer
                    .analyze((at_ms as u64).saturating_mul(1_000_000), pixels, backend)
                    .map_err(|_| Reason::Inference)?;
                Ok(Observation::Face {
                    at_ms,
                    count: result.face_count.ok_or(Reason::Inference)?,
                    model_sha256: result.provenance.model_sha256.ok_or(Reason::Model)?,
                })
            }
            Detector::ScreenOcr => {
                let backend = self
                    .ocr
                    .get_or_insert_with(|| {
                        let langs = env::var("PROCTORING_RECOVERY_OCR_LANGUAGES")
                            .unwrap_or_else(|_| "eng".into());
                        TesseractOcrBackend::discover(&langs.split('+').collect::<Vec<_>>()).ok()
                    })
                    .as_ref()
                    .ok_or(Reason::Model)?;
                let out = backend.recognize(OcrRequest {
                    source_id: source,
                    captured_at_ms: at_ms,
                    image: pixels,
                });
                if !matches!(out.status, OcrStatus::Complete | OcrStatus::Partial) {
                    return Err(Reason::Inference);
                }
                Ok(Observation::Ocr {
                    at_ms,
                    word_count: out.words.len().min(10000) as u16,
                    rule_ids: out.rule_ids(),
                    partial: out.status == OcrStatus::Partial,
                    model_sha256: out.provenance.model_sha256.ok_or(Reason::Model)?,
                })
            }
        }
    }
}

// Decode dependencies from the beginning of a single validated segment.
// Never send a pre-roll frame to a detector. Compare rational timestamps
// before flooring so even short windows use half-open boundaries.
fn decode(path: &Path, start: i64, end: i64, detector: Detector) -> Result<(i64, Vec<u8>), Reason> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut input = av::format::input_with_interrupt(path, move || Instant::now() >= deadline)
        .map_err(|_| Reason::Decoder)?;
    let stream = input
        .streams()
        .best(av::media::Type::Video)
        .ok_or(Reason::Decoder)?;
    let index = stream.index();
    let base = stream.time_base();
    let origin = stream.start_time();
    if base.numerator() <= 0 || base.denominator() <= 0 || origin == i64::MIN {
        return Err(Reason::Decoder);
    }
    let mut decoder = av::codec::context::Context::from_parameters(stream.parameters())
        .map_err(|_| Reason::Decoder)?
        .decoder()
        .video()
        .map_err(|_| Reason::Decoder)?;
    if !bounded(decoder.width(), decoder.height()) {
        return Err(Reason::Decoder);
    }
    let mut frame = av::frame::Video::empty();
    let mut packets = input.packets().filter(|(s, _)| s.index() == index);
    for _ in 0..=4000 {
        if Instant::now() >= deadline {
            return Err(Reason::Decoder);
        }
        let eof = match packets.next() {
            Some((_, packet)) => {
                decoder.send_packet(&packet).map_err(|_| Reason::Decoder)?;
                false
            }
            None => {
                decoder.send_eof().map_err(|_| Reason::Decoder)?;
                true
            }
        };
        while decoder.receive_frame(&mut frame).is_ok() {
            let pts = frame
                .timestamp()
                .or_else(|| frame.pts())
                .ok_or(Reason::Decoder)?;
            let ticks = i128::from(pts) - i128::from(origin);
            let ms = (ticks * 1000 * i128::from(base.numerator()))
                .div_euclid(i128::from(base.denominator()));
            if ms < i128::from(start) {
                continue;
            }
            if ms >= i128::from(end) {
                return Err(Reason::NoFrame);
            }
            return Ok((ms as i64, convert(&frame, detector)?));
        }
        if eof {
            return Err(Reason::NoFrame);
        }
    }
    Err(Reason::Decoder)
}

fn bounded(w: u32, h: u32) -> bool {
    (1..=8192).contains(&w) && (1..=8192).contains(&h) && u64::from(w) * u64::from(h) <= 33_554_432
}

fn convert(frame: &av::frame::Video, detector: Detector) -> Result<Vec<u8>, Reason> {
    let (width, height) = (frame.width(), frame.height());
    if !bounded(width, height) {
        return Err(Reason::Decoder);
    }
    let (w, h) = match detector {
        Detector::FacePresence => (320, 320),
        Detector::ScreenOcr => {
            let scale = (1920. / f64::from(width))
                .min(1080. / f64::from(height))
                .min(1.);
            (
                (f64::from(width) * scale).max(1.) as u32,
                (f64::from(height) * scale).max(1.) as u32,
            )
        }
    };
    let mut scaler = av::software::scaling::Context::get(
        frame.format(),
        width,
        height,
        av::format::Pixel::BGR24,
        w,
        h,
        av::software::scaling::flag::Flags::BILINEAR,
    )
    .map_err(|_| Reason::Decoder)?;
    let mut scaled = av::frame::Video::empty();
    scaler
        .run(frame, &mut scaled)
        .map_err(|_| Reason::Decoder)?;
    let stride = scaled.stride(0);
    if stride < (w * 3) as usize {
        return Err(Reason::Decoder);
    }
    match detector {
        Detector::FacePresence => Ok(scaled
            .data(0)
            .chunks_exact(stride)
            .take(h as usize)
            .flat_map(|row| row[..(w * 3) as usize].iter().copied())
            .collect()),
        Detector::ScreenOcr => {
            ocr::rgb_frame_to_ppm(w, h, stride, "bgr", scaled.data(0)).map_err(|_| Reason::Decoder)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decode_validated_in_range_frames_only() {
        audio_decode::initialize().unwrap();
        let video = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/contracts/tests/fixtures/fmp4-video.mp4");
        let (at, face) = decode(&video, 100, 500, Detector::FacePresence).unwrap();
        assert!((100..500).contains(&at));
        assert_eq!(face.len(), 320 * 320 * 3);
        let (at, ppm) = decode(&video, 0, 1000, Detector::ScreenOcr).unwrap();
        assert!(at < 1000 && ppm.starts_with(b"P6\n"));
        assert_eq!(
            decode(&video, 29000, 30000, Detector::FacePresence),
            Err(Reason::NoFrame)
        );
        assert!(!matches_source(Detector::ScreenOcr, "camera:1"));
        assert!(!matches_source(Detector::FacePresence, "display:1"));
        assert!(!matches_source(Detector::FacePresence, "microphone:1"));
        assert!(matches_source(Detector::ScreenOcr, "display-node:1"));
    }

    #[test]
    #[ignore = "requires a synthetic test frame and a deliberately absent language pack"]
    fn missing_recovery_models_emit_no_observations() {
        let ppm = std::fs::read(env::var("PROCTORING_TEST_PPM").unwrap()).unwrap();
        let mut backends = Backends::default();
        assert!(matches!(
            backends.run(Detector::ScreenOcr, "display:1", 100, &ppm),
            Err(Reason::Model)
        ));
        assert!(matches!(
            backends.run(
                Detector::FacePresence,
                "camera:1",
                100,
                &vec![0; 320 * 320 * 3]
            ),
            Err(Reason::Model)
        ));
    }

    #[test]
    #[ignore = "requires native Tesseract and a synthetic test frame"]
    fn native_ocr_returns_only_approved_ids() {
        let ppm = std::fs::read(env::var("PROCTORING_TEST_PPM").unwrap()).unwrap();
        let result = Backends::default()
            .run(Detector::ScreenOcr, "display:1", 100, &ppm)
            .unwrap();
        assert!(matches!(&result,Observation::Ocr{rule_ids,..} if rule_ids==&[41]));
        let wire = serde_json::to_string(&result).unwrap().to_lowercase();
        assert!(!wire.contains("synthetic") && !wire.contains("private"));
    }
}
