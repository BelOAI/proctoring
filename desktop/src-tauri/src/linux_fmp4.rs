//! In-process Linux fMP4 encoder using libavcodec/libavformat.
use ffmpeg::{codec, format, frame, software, Dictionary, Packet};
use ffmpeg_next as ffmpeg;
use std::{path::Path, sync::OnceLock};

static INIT: OnceLock<Result<(), String>> = OnceLock::new();
const MAX_RESAMPLER_FLUSH_SAMPLES: usize = 16 * 1024;

pub enum SourceFormat {
    Video {
        width: u32,
        height: u32,
        pixel_format: &'static str,
    },
    Audio {
        sample_rate: u32,
        channels: u16,
    },
}

pub struct Fmp4Encoder {
    output: format::context::Output,
    encoder: Encoder,
}

// This encoder is moved as an exclusively owned value between its startup
// blocking task and the dedicated recorder thread. It is never shared or used
// concurrently; FFmpeg's contexts are independent of the Rust thread that owns
// them, so moving their owned pointers (including SwsContext) is safe.
unsafe impl Send for Fmp4Encoder {}

enum Encoder {
    Video {
        context: ffmpeg::encoder::Video,
        stream: usize,
        scaler: software::scaling::Context,
        input_format: format::Pixel,
        input_width: u32,
        input_height: u32,
        pts: i64,
    },
    Audio {
        context: ffmpeg::encoder::Audio,
        stream: usize,
        resampler: software::resampling::Context,
        input_rate: u32,
        input_channels: u16,
        channel_layout: ffmpeg::ChannelLayout,
        pending: Vec<Vec<f32>>,
        pts: i64,
    },
}

impl Fmp4Encoder {
    pub fn create(path: &Path, source: SourceFormat) -> Result<Self, String> {
        INIT.get_or_init(|| ffmpeg::init().map_err(|e| e.to_string()))
            .as_ref()
            .map_err(Clone::clone)?;
        let mut output = format::output_as(&path, "mp4").map_err(err)?;
        let mut options = Dictionary::new();
        // Fragment on elapsed media time so audio-only tracks need no video
        // keyframes and each packet does not force a tiny fragment of its own.
        // The index written by av_write_trailer is optional for this sequential
        // fMP4 contract; omitting it avoids a trailer-only MOV index error.
        options.set("movflags", "empty_moov+default_base_moof+skip_trailer");
        options.set("frag_duration", "1000000");
        let encoder = match source {
            SourceFormat::Video {
                width,
                height,
                pixel_format,
            } => {
                let input_format = pixel(pixel_format).ok_or("unsupported video pixel format")?;
                let out_width = width.saturating_add(width % 2);
                let out_height = height.saturating_add(height % 2);
                let codec =
                    ffmpeg::encoder::find(codec::Id::H264).ok_or("H.264 encoder is unavailable")?;
                let global = output
                    .format()
                    .flags()
                    .contains(format::Flags::GLOBAL_HEADER);
                let mut stream = output.add_stream(codec).map_err(err)?;
                let mut context = codec::context::Context::new()
                    .encoder()
                    .video()
                    .map_err(err)?;
                context.set_width(out_width);
                context.set_height(out_height);
                context.set_format(format::Pixel::YUV420P);
                context.set_time_base((1, 30));
                context.set_frame_rate(Some((30, 1)));
                context.set_gop(30);
                context.set_max_b_frames(0);
                // Avoid FFmpeg's legacy generic defaults that libx264 rejects,
                // even when its private preset option is provided.
                context.set_me_range(16);
                context.set_qmin(10);
                context.set_qmax(51);
                context.set_i_quant_factor(1.4);
                context.set_b_quant_factor(1.3);
                if global {
                    context.set_flags(codec::flag::Flags::GLOBAL_HEADER);
                }
                let mut opts = Dictionary::new();
                opts.set("preset", "ultrafast");
                opts.set("tune", "zerolatency");
                opts.set(
                    "x264-params",
                    "keyint=30:min-keyint=30:scenecut=0:bframes=0",
                );
                let context = context.open_as_with(codec, opts).map_err(err)?;
                stream.set_parameters(&context);
                stream.set_time_base((1, 30));
                let scaler = software::scaling::Context::get(
                    input_format,
                    width,
                    height,
                    format::Pixel::YUV420P,
                    out_width,
                    out_height,
                    software::scaling::flag::Flags::BILINEAR,
                )
                .map_err(err)?;
                Encoder::Video {
                    context,
                    stream: stream.index(),
                    scaler,
                    input_format,
                    input_width: width,
                    input_height: height,
                    pts: 0,
                }
            }
            SourceFormat::Audio {
                sample_rate,
                channels,
            } => {
                if sample_rate == 0 || channels == 0 || channels > 8 {
                    return Err("unsupported AAC sample rate or channel count".into());
                }
                let count = i32::from(channels);
                let channel_layout = match count {
                    1 => ffmpeg::ChannelLayout::MONO,
                    2 => ffmpeg::ChannelLayout::STEREO,
                    _ => ffmpeg::ChannelLayout::default(count),
                };
                let codec =
                    ffmpeg::encoder::find(codec::Id::AAC).ok_or("AAC encoder is unavailable")?;
                let rate = sample_rate;
                let channels_out = channel_layout;
                let global = output
                    .format()
                    .flags()
                    .contains(format::Flags::GLOBAL_HEADER);
                let mut stream = output.add_stream(codec).map_err(err)?;
                let mut context = codec::context::Context::new()
                    .encoder()
                    .audio()
                    .map_err(err)?;
                context.set_rate(rate as i32);
                context.set_channel_layout(channels_out);
                context.set_channels(channels_out.channels() as i32);
                let formats = codec.audio().map_err(err)?.formats();
                let float_planar = format::Sample::F32(format::sample::Type::Planar);
                let float_packed = format::Sample::F32(format::sample::Type::Packed);
                let sample_format = formats
                    .map(|formats| {
                        let supported: Vec<_> = formats.collect();
                        if supported.contains(&float_planar) {
                            Some(float_planar)
                        } else if supported.contains(&float_packed) {
                            Some(float_packed)
                        } else {
                            None
                        }
                    })
                    .unwrap_or(Some(float_planar))
                    .ok_or("AAC encoder has no supported float sample format")?;
                context.set_format(sample_format);
                context.set_bit_rate(128_000);
                context.set_time_base((1, rate as i32));
                if global {
                    context.set_flags(codec::flag::Flags::GLOBAL_HEADER);
                }
                let context = context.open_as(codec).map_err(err)?;
                stream.set_parameters(&context);
                stream.set_time_base((1, rate as i32));
                let resampler = software::resampling::Context::get(
                    format::Sample::F32(format::sample::Type::Packed),
                    channel_layout,
                    sample_rate,
                    context.format(),
                    context.channel_layout(),
                    rate,
                )
                .map_err(err)?;
                let channels_out = context.channels() as usize;
                Encoder::Audio {
                    context,
                    stream: stream.index(),
                    resampler,
                    input_rate: sample_rate,
                    input_channels: channels,
                    channel_layout: channels_out_layout(channels_out),
                    pending: vec![Vec::new(); channels_out],
                    pts: 0,
                }
            }
        };
        output.write_header_with(options).map_err(err)?;
        Ok(Self { output, encoder })
    }

    pub fn write_video(&mut self, bytes: &[u8]) -> Result<(), String> {
        let Encoder::Video {
            context,
            stream,
            scaler,
            input_format,
            input_width,
            input_height,
            pts,
        } = &mut self.encoder
        else {
            return Err("video frame sent to audio encoder".into());
        };
        let row_bytes = *input_width as usize
            * pixel_bytes(*input_format).ok_or("unsupported input pixel format")?;
        let mut input = frame::Video::new(*input_format, *input_width, *input_height);
        let stride = input.stride(0);
        let plane = input.data_mut(0);
        if bytes.len() < row_bytes * *input_height as usize {
            return Err("video frame is truncated".into());
        }
        for row in 0..*input_height as usize {
            plane[row * stride..row * stride + row_bytes]
                .copy_from_slice(&bytes[row * row_bytes..(row + 1) * row_bytes]);
        }
        let mut converted = frame::Video::empty();
        scaler.run(&input, &mut converted).map_err(err)?;
        converted.set_pts(Some(*pts));
        *pts += 1;
        context.send_frame(&converted).map_err(err)?;
        drain_video(context, *stream, &mut self.output)
    }

    pub fn write_audio(&mut self, samples: &[f32]) -> Result<(), String> {
        let Encoder::Audio {
            context,
            stream,
            resampler,
            input_rate,
            input_channels,
            channel_layout,
            pending,
            pts,
        } = &mut self.encoder
        else {
            return Err("audio samples sent to video encoder".into());
        };
        let channels = usize::from(*input_channels);
        if channels == 0 {
            return Err("audio encoder has no input channels".into());
        }
        if samples.len() % channels != 0 {
            return Err("audio samples are not channel aligned".into());
        }
        let mut input = frame::Audio::new(
            format::Sample::F32(format::sample::Type::Packed),
            samples.len() / channels,
            *channel_layout,
        );
        input.set_rate(*input_rate);
        for (dst, sample) in input.data_mut(0).chunks_exact_mut(4).zip(samples) {
            dst.copy_from_slice(&sample.to_ne_bytes());
        }
        let mut converted = frame::Audio::empty();
        resampler.run(&input, &mut converted).map_err(err)?;
        append_converted_audio(&converted, pending)?;
        encode_complete_audio_frames(context, *stream, pending, pts, &mut self.output)
    }

    pub fn finish(mut self) -> Result<(), String> {
        match &mut self.encoder {
            Encoder::Video {
                context, stream, ..
            } => {
                context
                    .send_eof()
                    .map_err(|error| format!("could not send video encoder EOF: {}", err(error)))?;
                drain_video(context, *stream, &mut self.output)
                    .map_err(|error| format!("could not drain video packets: {error}"))?;
            }
            Encoder::Audio {
                context,
                stream,
                resampler,
                pending,
                pts,
                ..
            } => {
                flush_resampler(
                    resampler,
                    context.format(),
                    context.channel_layout(),
                    context.rate(),
                    |converted| {
                        append_converted_audio(converted, pending)?;
                        encode_complete_audio_frames(
                            context,
                            *stream,
                            pending,
                            pts,
                            &mut self.output,
                        )
                    },
                )
                .map_err(|error| format!("could not flush audio resampler: {error}"))?;
                if let Some(n) = pending.first().map(Vec::len).filter(|n| *n > 0) {
                    let size = context.frame_size().max(1024) as usize;
                    let mut frame =
                        frame::Audio::new(context.format(), size, context.channel_layout());
                    frame.set_rate(context.rate());
                    if frame.format().is_planar() {
                        for (channel, samples) in pending.iter_mut().enumerate() {
                            let mut padded = vec![0.0_f32; size];
                            for (dst, sample) in padded.iter_mut().zip(samples.drain(..n)) {
                                *dst = sample;
                            }
                            frame.plane_mut::<f32>(channel).copy_from_slice(&padded);
                        }
                    } else {
                        let packed = frame.data_mut(0);
                        let channels = pending.len();
                        for sample_index in 0..size {
                            for (channel, samples) in pending.iter_mut().enumerate() {
                                let value = if sample_index < n {
                                    samples[sample_index]
                                } else {
                                    0.0
                                };
                                let offset = (sample_index * channels + channel)
                                    * std::mem::size_of::<f32>();
                                packed[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
                            }
                        }
                        for samples in pending.iter_mut() {
                            samples.drain(..n);
                        }
                    }
                    frame.set_pts(Some(*pts));
                    context.send_frame(&frame).map_err(|error| {
                        format!("could not send padded audio frame: {}", err(error))
                    })?;
                    drain_audio(context, *stream, &mut self.output).map_err(|error| {
                        format!("could not drain padded audio packets: {error}")
                    })?;
                }
                context
                    .send_eof()
                    .map_err(|error| format!("could not send audio encoder EOF: {}", err(error)))?;
                drain_audio(context, *stream, &mut self.output)
                    .map_err(|error| format!("could not drain final audio packets: {error}"))?;
            }
        }
        self.output
            .write_trailer()
            .map_err(|error| format!("could not write fragmented MP4 trailer: {}", err(error)))
    }
}

fn append_converted_audio(
    converted: &frame::Audio,
    pending: &mut [Vec<f32>],
) -> Result<(), String> {
    let channels = pending.len();
    let sample_count = converted.samples();
    if channels == 0 {
        return Err("audio encoder has no output channels".into());
    }
    if converted.format().is_planar() {
        for (channel, output) in pending.iter_mut().enumerate() {
            output.extend_from_slice(converted.plane::<f32>(channel));
        }
    } else {
        let packed = converted.data(0);
        let bytes = sample_count * channels * std::mem::size_of::<f32>();
        for chunk in packed
            .get(..bytes)
            .ok_or("converted packed audio plane is truncated")?
            .chunks_exact(channels * std::mem::size_of::<f32>())
        {
            for (channel, sample) in chunk.chunks_exact(std::mem::size_of::<f32>()).enumerate() {
                pending[channel].push(f32::from_ne_bytes(sample.try_into().unwrap()));
            }
        }
    }
    Ok(())
}

fn encode_complete_audio_frames(
    context: &mut ffmpeg::encoder::Audio,
    stream: usize,
    pending: &mut [Vec<f32>],
    pts: &mut i64,
    output: &mut format::context::Output,
) -> Result<(), String> {
    let channels = pending.len();
    let frame_size = context.frame_size().max(1024) as usize;
    while pending
        .first()
        .is_some_and(|channel| channel.len() >= frame_size)
    {
        let mut encoded = frame::Audio::new(context.format(), frame_size, context.channel_layout());
        encoded.set_rate(context.rate());
        if encoded.format().is_planar() {
            for (channel, samples) in pending.iter_mut().enumerate() {
                encoded
                    .plane_mut::<f32>(channel)
                    .copy_from_slice(&samples.drain(..frame_size).collect::<Vec<_>>());
            }
        } else {
            let packed = encoded.data_mut(0);
            for sample_index in 0..frame_size {
                for (channel, samples) in pending.iter().enumerate() {
                    let offset = (sample_index * channels + channel) * 4;
                    packed[offset..offset + 4]
                        .copy_from_slice(&samples[sample_index].to_ne_bytes());
                }
            }
            for samples in pending.iter_mut() {
                samples.drain(..frame_size);
            }
        }
        encoded.set_pts(Some(*pts));
        *pts += frame_size as i64;
        context
            .send_frame(&encoded)
            .map_err(|error| format!("could not send complete audio frame: {}", err(error)))?;
        drain_audio(context, stream, output)
            .map_err(|error| format!("could not mux encoded audio packets: {error}"))?;
    }
    Ok(())
}

/// Drain libswresample's bounded filter delay in fixed-size output chunks.
/// Complete encoder frames are consumed as we go, while each flush allocation
/// and the resulting pending samples stay within fixed bounds.
fn flush_resampler(
    resampler: &mut software::resampling::Context,
    output_format: format::Sample,
    output_layout: ffmpeg::ChannelLayout,
    output_rate: u32,
    mut consume: impl FnMut(&frame::Audio) -> Result<(), String>,
) -> Result<usize, String> {
    let mut total_samples = 0_usize;
    loop {
        let mut converted =
            frame::Audio::new(output_format, MAX_RESAMPLER_FLUSH_SAMPLES, output_layout);
        converted.set_rate(output_rate);
        resampler
            .flush(&mut converted)
            .map_err(|error| format!("could not flush resampler output: {}", err(error)))?;
        let samples = converted.samples();
        if samples > 0 {
            consume(&converted)?;
            total_samples = total_samples.saturating_add(samples);
        }
        if samples == 0 {
            break;
        }
    }
    Ok(total_samples)
}

fn drain_video(
    context: &mut ffmpeg::encoder::Video,
    stream: usize,
    output: &mut format::context::Output,
) -> Result<(), String> {
    drain(&mut *context.0, ffmpeg::Rational(1, 30), stream, output)
}
fn drain_audio(
    context: &mut ffmpeg::encoder::Audio,
    stream: usize,
    output: &mut format::context::Output,
) -> Result<(), String> {
    let encoder_time_base = ffmpeg::Rational(1, context.rate() as i32);
    drain(&mut *context.0, encoder_time_base, stream, output)
}
fn drain(
    context: &mut ffmpeg::codec::encoder::Encoder,
    encoder_time_base: ffmpeg::Rational,
    stream: usize,
    output: &mut format::context::Output,
) -> Result<(), String> {
    let mut packet = Packet::empty();
    loop {
        match context.receive_packet(&mut packet) {
            Ok(()) => {
                packet.set_stream(stream);
                packet.rescale_ts(
                    encoder_time_base,
                    output
                        .stream(stream)
                        .ok_or("missing mux stream")?
                        .time_base(),
                );
                packet
                    .write_interleaved(output)
                    .map_err(|error| format!("could not mux encoded packet: {}", err(error)))?;
            }
            Err(ffmpeg::Error::Eof)
            | Err(ffmpeg::Error::Other {
                errno: ffmpeg::error::EAGAIN,
            }) => break,
            Err(error) => return Err(format!("could not receive encoded packet: {}", err(error))),
        }
    }
    Ok(())
}
fn pixel(name: &str) -> Option<format::Pixel> {
    Some(match name {
        "bgr0" => format::Pixel::BGRZ,
        "rgb0" => format::Pixel::RGBZ,
        "bgra" => format::Pixel::BGRA,
        "rgba" => format::Pixel::RGBA,
        "bgr24" => format::Pixel::BGR24,
        "rgb24" => format::Pixel::RGB24,
        _ => return None,
    })
}
fn pixel_bytes(pixel: format::Pixel) -> Option<usize> {
    Some(match pixel {
        format::Pixel::BGRZ | format::Pixel::RGBZ | format::Pixel::BGRA | format::Pixel::RGBA => 4,
        format::Pixel::BGR24 | format::Pixel::RGB24 => 3,
        _ => return None,
    })
}
fn channels_out_layout(channels: usize) -> ffmpeg::ChannelLayout {
    match channels {
        1 => ffmpeg::ChannelLayout::MONO,
        2 => ffmpeg::ChannelLayout::STEREO,
        n => ffmpeg::ChannelLayout::default(n as i32),
    }
}
fn err(error: ffmpeg::Error) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proctoring_contracts::fmp4::{validate, TrackKind};
    use std::{fs, time::SystemTime};

    fn output_path(label: &str) -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("proctoring-linux-{label}-{nonce}.mp4"))
    }

    #[test]
    fn writes_independently_valid_fragmented_video() {
        let path = output_path("video");
        let mut encoder = Fmp4Encoder::create(
            &path,
            SourceFormat::Video {
                width: 16,
                height: 16,
                pixel_format: "rgb24",
            },
        )
        .unwrap();
        for frame in 0..3 {
            encoder.write_video(&vec![frame * 24; 16 * 16 * 3]).unwrap();
        }
        encoder.finish().unwrap();
        let bytes = fs::read(&path).unwrap();
        fs::remove_file(path).unwrap();
        assert_eq!(validate(&bytes, TrackKind::Video), Ok(()));
    }

    #[test]
    fn writes_independently_valid_fragmented_audio() {
        let path = output_path("audio");
        let mut encoder = Fmp4Encoder::create(
            &path,
            SourceFormat::Audio {
                sample_rate: 48_000,
                channels: 1,
            },
        )
        .unwrap();
        encoder.write_audio(&vec![0.0; 2_500]).unwrap();
        encoder.finish().unwrap();
        let bytes = fs::read(&path).unwrap();
        fs::remove_file(path).unwrap();
        assert_eq!(validate(&bytes, TrackKind::Audio), Ok(()));
    }

    #[test]
    fn resampler_flush_preserves_delayed_samples_across_rates() {
        INIT.get_or_init(|| ffmpeg::init().map_err(|error| error.to_string()))
            .as_ref()
            .unwrap();
        let rates = [(44_100, 48_000), (48_000, 44_100), (96_000, 48_000)];
        for (input_rate, output_rate) in rates {
            let input_samples = input_rate as usize / 10;
            let expected_samples = input_samples * output_rate as usize / input_rate as usize;
            let mut resampler = software::resampling::Context::get(
                format::Sample::F32(format::sample::Type::Packed),
                ffmpeg::ChannelLayout::MONO,
                input_rate,
                format::Sample::F32(format::sample::Type::Planar),
                ffmpeg::ChannelLayout::MONO,
                output_rate,
            )
            .unwrap();
            let mut input = frame::Audio::new(
                format::Sample::F32(format::sample::Type::Packed),
                input_samples,
                ffmpeg::ChannelLayout::MONO,
            );
            input.set_rate(input_rate);
            for sample in input.data_mut(0).chunks_exact_mut(4) {
                sample.copy_from_slice(&0.25_f32.to_ne_bytes());
            }

            let mut converted = frame::Audio::new(
                format::Sample::F32(format::sample::Type::Planar),
                expected_samples + 1_024,
                ffmpeg::ChannelLayout::MONO,
            );
            converted.set_rate(output_rate);
            resampler.run(&input, &mut converted).unwrap();
            let emitted_before_flush = converted.samples();
            let flushed = flush_resampler(
                &mut resampler,
                format::Sample::F32(format::sample::Type::Planar),
                ffmpeg::ChannelLayout::MONO,
                output_rate,
                |_| Ok(()),
            )
            .unwrap();

            assert_eq!(emitted_before_flush + flushed, expected_samples);
        }
    }
}
