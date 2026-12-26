//! Structural checks shared by capture and storage validation for fmp4-v1.
use std::ops::Range;

pub const PROFILE: &str = "fmp4-v1";
pub const MAX_OBJECT_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_OBJECT_DURATION_MS: i64 = 30_000;
const AAC_LC_FRAME_SAMPLES: u32 = 1_024;
const AAC_LC_MAX_CODEC_PADDING_SAMPLES: u32 = AAC_LC_FRAME_SAMPLES * 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackKind {
    Audio,
    Video,
}

type Result<T> = std::result::Result<T, &'static str>;

/// Rational presentation span of the one media track in an fmp4-v1 object.
/// Keep ticks and timescale together so callers can compare bounds without
/// rounding them into a guessed millisecond value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrackDuration {
    pub ticks: u64,
    pub timescale: u32,
    /// Present only after validating the AAC-LC AudioSpecificConfig and its
    /// matching sample-entry rate. The allowance covers one priming access
    /// unit plus at most one padded final access unit.
    pub aac_sample_rate: Option<u32>,
}

impl TrackDuration {
    pub fn exceeds_milliseconds(self, maximum_ms: u64) -> bool {
        u128::from(self.ticks) * 1_000 > u128::from(maximum_ms) * u128::from(self.timescale)
    }

    pub fn exceeds_milliseconds_with_aac_codec_padding(self, maximum_ms: u64) -> bool {
        let Some(sample_rate) = self.aac_sample_rate else {
            return self.exceeds_milliseconds(maximum_ms);
        };
        let actual = u128::from(self.ticks) * 1_000 * u128::from(sample_rate);
        let limit = (u128::from(maximum_ms) * u128::from(sample_rate)
            + u128::from(AAC_LC_MAX_CODEC_PADDING_SAMPLES) * 1_000)
            * u128::from(self.timescale);
        actual > limit
    }

    pub fn milliseconds_ceil(self) -> u128 {
        let numerator = u128::from(self.ticks) * 1_000;
        let denominator = u128::from(self.timescale);
        (numerator + denominator - 1) / denominator
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValidationReport {
    /// Exclusive end of the validated initialization section for HLS byte ranges.
    pub initialization_bytes: usize,
    pub duration: TrackDuration,
}

#[derive(Clone)]
struct BoxRef<'a> {
    kind: &'a [u8],
    body: &'a [u8],
    offset: usize,
    header: usize,
}

fn boxes(mut data: &[u8], mut offset: usize) -> impl Iterator<Item = Result<BoxRef<'_>>> {
    std::iter::from_fn(move || {
        if data.is_empty() {
            return None;
        }
        let parse = || {
            let short = word(data, 0)?;
            let (size, header) = match short {
                0 => return Err("unbounded MP4 box"),
                1 => (
                    usize::try_from(wide(data, 8)?).map_err(|_| "MP4 box too large")?,
                    16,
                ),
                n => (n as usize, 8),
            };
            let body = data.get(header..size).ok_or("truncated MP4 box")?;
            Ok((
                BoxRef {
                    kind: &data[4..8],
                    body,
                    offset,
                    header,
                },
                size,
            ))
        };
        Some(match parse() {
            Ok((item, size)) => {
                offset += size;
                data = &data[size..];
                Ok(item)
            }
            Err(error) => {
                data = &[];
                Err(error)
            }
        })
    })
}

fn word(data: &[u8], offset: usize) -> Result<u32> {
    let value = data.get(offset..offset + 4).ok_or("truncated MP4 field")?;
    Ok(u32::from_be_bytes(value.try_into().unwrap()))
}

fn wide(data: &[u8], offset: usize) -> Result<u64> {
    let value = data.get(offset..offset + 8).ok_or("truncated MP4 field")?;
    Ok(u64::from_be_bytes(value.try_into().unwrap()))
}

fn child<'a>(data: &'a [u8], kind: &[u8; 4]) -> Result<&'a [u8]> {
    let mut found = None;
    for item in boxes(data, 0) {
        let item = item?;
        if item.kind == kind && found.replace(item.body).is_some() {
            return Err("duplicate MP4 box");
        }
    }
    found.ok_or("missing required MP4 box")
}

fn require_one_child(data: &[u8], kind: &[u8; 4]) -> Result<()> {
    let mut count = 0;
    for item in boxes(data, 0) {
        if item?.kind == kind {
            count += 1;
            if count > 1 {
                return Err("unexpected extra MP4 box");
            }
        }
    }
    if count == 1 {
        Ok(())
    } else {
        Err("missing required MP4 box")
    }
}

struct Track {
    id: u32,
    timescale: u32,
    aac_sample_rate: Option<u32>,
    duration: u32,
    size: u32,
    flags: u32,
    nal_length: Option<usize>,
}

fn init(data: &[u8], kind: TrackKind) -> Result<Track> {
    require_one_child(data, b"trak")?;
    let trak = child(data, b"trak")?;
    let tkhd = child(trak, b"tkhd")?;
    let id = match tkhd.first() {
        Some(0) => word(tkhd, 12)?,
        Some(1) => word(tkhd, 20)?,
        _ => return Err("unsupported track header"),
    };
    let mvex = child(data, b"mvex")?;
    require_one_child(mvex, b"trex")?;
    let trex = child(mvex, b"trex")?;
    if id == 0 || word(trex, 4)? != id || word(trex, 8)? != 1 {
        return Err("invalid fragment track defaults");
    }
    let mdia = child(trak, b"mdia")?;
    let mdhd = child(mdia, b"mdhd")?;
    let timescale = match mdhd.first() {
        Some(0) => word(mdhd, 12)?,
        Some(1) => word(mdhd, 20)?,
        _ => return Err("unsupported media header"),
    };
    if timescale == 0 {
        return Err("media timescale must be nonzero");
    }
    let hdlr = child(mdia, b"hdlr")?;
    let handler = if kind == TrackKind::Video {
        b"vide"
    } else {
        b"soun"
    };
    if hdlr.get(8..12) != Some(handler) {
        return Err("track does not match declared media type");
    }
    let stbl = child(child(mdia, b"minf")?, b"stbl")?;
    if word(child(stbl, b"stsz")?, 8)? != 0 {
        return Err("initialization contains unfragmented samples");
    }
    let stsd = child(stbl, b"stsd")?;
    if word(stsd, 4)? != 1 {
        return Err("expected exactly one sample description");
    }
    let mut entries = boxes(&stsd[8..], 0);
    let entry = entries.next().ok_or("missing sample description")??;
    if entries.next().is_some() {
        return Err("unexpected extra sample description");
    }
    let (nal_length, aac_sample_rate) = match (kind, entry.kind) {
        (TrackKind::Video, b"avc1") => {
            let avcc = child(entry.body.get(78..).ok_or("truncated AVC entry")?, b"avcC")?;
            (Some(avc_configuration(avcc)?), None)
        }
        (TrackKind::Audio, b"mp4a") => {
            let esds = child(entry.body.get(28..).ok_or("truncated AAC entry")?, b"esds")?;
            let sample_rate = audio_sample_rate(entry.body)?;
            if validate_aac(esds)? != sample_rate {
                return Err("AAC sample-entry and decoder sample rates differ");
            }
            (None, Some(sample_rate))
        }
        _ => return Err("unsupported recording codec"),
    };
    Ok(Track {
        id,
        timescale,
        aac_sample_rate,
        duration: word(trex, 12)?,
        size: word(trex, 16)?,
        flags: word(trex, 20)?,
        nal_length,
    })
}

fn avc_configuration(avcc: &[u8]) -> Result<usize> {
    if avcc.len() < 7 || avcc[0] != 1 {
        return Err("invalid AVC decoder configuration");
    }
    fn consume_units(mut data: &[u8], count: u8, kind: u8) -> Result<&[u8]> {
        if count == 0 {
            return Err("AVC decoder configuration is missing parameter sets");
        }
        for _ in 0..count {
            let length = data.get(..2).ok_or("truncated AVC parameter set length")?;
            let length = usize::from(u16::from_be_bytes(length.try_into().unwrap()));
            let unit = data
                .get(2..2 + length)
                .ok_or("truncated AVC parameter set")?;
            if unit.first().map(|value| value & 0x1f) != Some(kind) {
                return Err("unexpected AVC parameter set type");
            }
            data = &data[2 + length..];
        }
        Ok(data)
    }
    let rest = consume_units(&avcc[6..], avcc[5] & 0x1f, 7)?;
    let (&count, rest) = rest
        .split_first()
        .ok_or("AVC decoder configuration has no PPS count")?;
    consume_units(rest, count, 8)?;
    Ok(usize::from(avcc[4] & 3) + 1)
}

fn descriptor(mut data: &[u8], tag: u8) -> Result<&[u8]> {
    if data.first() != Some(&tag) {
        return Err("missing AAC descriptor");
    }
    data = &data[1..];
    let mut size = 0;
    for i in 0..4 {
        let byte = *data.get(i).ok_or("truncated AAC descriptor")?;
        size = (size << 7) | usize::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            return data
                .get(i + 1..i + 1 + size)
                .ok_or("truncated AAC descriptor");
        }
    }
    Err("invalid AAC descriptor size")
}

fn audio_sample_rate(sample_entry: &[u8]) -> Result<u32> {
    let fixed = word(sample_entry, 24)?;
    let sample_rate = fixed >> 16;
    if sample_rate == 0 || fixed & 0xffff != 0 {
        return Err("invalid AAC sample-entry rate");
    }
    Ok(sample_rate)
}

fn bit_field(data: &[u8], start: usize, width: usize) -> Result<u32> {
    if width > 32
        || start
            .checked_add(width)
            .is_none_or(|end| end > data.len() * 8)
    {
        return Err("truncated AAC AudioSpecificConfig");
    }
    let mut value = 0u32;
    for bit in start..start + width {
        let byte = data[bit / 8];
        value = (value << 1) | u32::from((byte >> (7 - bit % 8)) & 1);
    }
    Ok(value)
}

fn validate_aac(esds: &[u8]) -> Result<u32> {
    let es = descriptor(esds.get(4..).ok_or("truncated ES box")?, 3)?;
    let flags = *es.get(2).ok_or("truncated ES descriptor")?;
    let mut offset = 3 + if flags & 0x80 != 0 { 2 } else { 0 };
    if flags & 0x40 != 0 {
        offset += 1 + usize::from(*es.get(offset).ok_or("truncated ES URL")?);
    }
    if flags & 0x20 != 0 {
        offset += 2;
    }
    let config = descriptor(es.get(offset..).ok_or("truncated ES descriptor")?, 4)?;
    if config.first() != Some(&0x40) {
        return Err("expected MPEG-4 AAC");
    }
    let asc = descriptor(config.get(13..).ok_or("truncated AAC configuration")?, 5)?;
    if bit_field(asc, 0, 5)? != 2 {
        return Err("expected AAC-LC");
    }
    let sample_rate_index = bit_field(asc, 5, 4)? as usize;
    let sample_rate = if sample_rate_index == 15 {
        bit_field(asc, 9, 24)?
    } else {
        const AAC_SAMPLE_RATES: [u32; 13] = [
            96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
            8_000, 7_350,
        ];
        *AAC_SAMPLE_RATES
            .get(sample_rate_index)
            .ok_or("reserved AAC sample-rate index")?
    };
    if sample_rate == 0 {
        return Err("AAC sample rate must be nonzero");
    }
    Ok(sample_rate)
}

fn next_word(data: &[u8], cursor: &mut usize) -> Result<u32> {
    let value = word(data, *cursor)?;
    *cursor += 4;
    Ok(value)
}

fn offset_word(data: &[u8], cursor: &mut usize, present: bool, fallback: u32) -> Result<u32> {
    if present {
        next_word(data, cursor)
    } else {
        Ok(fallback)
    }
}

fn is_idr(mut sample: &[u8], length_size: usize) -> Result<bool> {
    let mut idr = false;
    while !sample.is_empty() {
        let length = sample
            .get(..length_size)
            .ok_or("truncated AVC length")?
            .iter()
            .fold(0usize, |n, b| (n << 8) | usize::from(*b));
        let payload = sample.get(length_size..).ok_or("truncated AVC sample")?;
        let nal = payload
            .get(..length)
            .filter(|n| !n.is_empty())
            .ok_or("invalid AVC unit")?;
        match nal[0] & 0x1f {
            5 => idr = true,
            1..=4 => return Ok(false),
            _ => {}
        }
        sample = &payload[length..];
    }
    Ok(idr)
}

#[derive(Clone, Copy)]
struct FragmentTiming {
    decode_start: u64,
    decode_end: u64,
    presentation_start: i128,
    presentation_end: i128,
}

fn fragment(
    data: &[u8],
    moof: &BoxRef<'_>,
    media: Range<usize>,
    track: &Track,
    first: bool,
) -> Result<FragmentTiming> {
    require_one_child(moof.body, b"traf")?;
    let traf = child(moof.body, b"traf")?;
    let tfhd = child(traf, b"tfhd")?;
    let header = word(tfhd, 0)?;
    if header & 0xff00_0000 != 0 || header & 0x010000 != 0 || word(tfhd, 4)? != track.id {
        return Err("invalid fragment track header");
    }
    let tfdt = child(traf, b"tfdt")?;
    let tfdt_header = word(tfdt, 0)?;
    let tfdt_version = (tfdt_header >> 24) as u8;
    if tfdt_header & 0x00ff_ffff != 0 {
        return Err("decode-time box has unsupported flags");
    }
    let decode_start = match tfdt_version {
        0 if tfdt.len() == 8 => u64::from(word(tfdt, 4)?),
        1 if tfdt.len() == 12 => wide(tfdt, 4)?,
        0 | 1 => return Err("decode-time box has an invalid length"),
        _ => return Err("invalid decode-time box version"),
    };
    let mut decode_cursor = i128::from(decode_start);
    let mut presentation_start: Option<i128> = None;
    let mut presentation_end: Option<i128> = None;
    let mut cursor = 8;
    let base = if header & 1 != 0 {
        let n = wide(tfhd, cursor)?;
        cursor += 8;
        usize::try_from(n).map_err(|_| "fragment offset too large")?
    } else {
        moof.offset
    };
    if offset_word(tfhd, &mut cursor, header & 2 != 0, 1)? != 1 {
        return Err("fragment uses another sample description");
    }
    let duration = offset_word(tfhd, &mut cursor, header & 8 != 0, track.duration)?;
    let size = offset_word(tfhd, &mut cursor, header & 16 != 0, track.size)?;
    let default_flags = offset_word(tfhd, &mut cursor, header & 32 != 0, track.flags)?;
    let mut position = base;
    let mut first_sample = true;
    let mut samples = 0u32;
    for item in boxes(traf, 0) {
        let item = item?;
        if item.kind != b"trun" {
            continue;
        }
        let run = item.body;
        let fullbox = word(run, 0)?;
        let version = run.first().copied().ok_or("truncated track run")?;
        let run_flags = fullbox & 0x00ff_ffff;
        if version > 1 || run_flags & !0x0000_0f05 != 0 {
            return Err("unsupported track-run flags");
        }
        let count = word(run, 4)?;
        samples = samples
            .checked_add(count)
            .filter(|n| *n <= 100_000)
            .ok_or("too many samples in fragment")?;
        let mut cursor = 8;
        if run_flags & 1 != 0 {
            let offset = next_word(run, &mut cursor)? as i32;
            let start = base
                .checked_add_signed(offset as isize)
                .ok_or("invalid fragment offset")?;
            if !first_sample && start < position {
                return Err("fragment sample runs overlap");
            }
            position = start;
        }
        let first_flags = offset_word(run, &mut cursor, run_flags & 4 != 0, default_flags)?;
        for i in 0..count {
            let sample_duration = offset_word(run, &mut cursor, run_flags & 0x100 != 0, duration)?;
            let size = offset_word(run, &mut cursor, run_flags & 0x200 != 0, size)? as usize;
            let sample_flags = offset_word(
                run,
                &mut cursor,
                run_flags & 0x400 != 0,
                if i == 0 { first_flags } else { default_flags },
            )?;
            let composition_offset = if run_flags & 0x800 != 0 {
                let raw_offset = next_word(run, &mut cursor)?;
                if version == 1 {
                    i128::from(raw_offset as i32)
                } else {
                    i128::from(raw_offset)
                }
            } else {
                0
            };
            let end = position.checked_add(size).ok_or("sample offset overflow")?;
            if sample_duration == 0 || size == 0 || position < media.start || end > media.end {
                return Err("sample lies outside fragment data or has no duration");
            }
            if first && first_sample {
                if let Some(length) = track.nal_length {
                    if sample_flags & 0x10000 != 0 || !is_idr(&data[position..end], length)? {
                        return Err("first video sample is not an independent IDR");
                    }
                }
            }
            let sample_start = decode_cursor
                .checked_add(composition_offset)
                .ok_or("sample presentation time overflow")?;
            let sample_end = sample_start
                .checked_add(i128::from(sample_duration))
                .ok_or("sample presentation end overflow")?;
            presentation_start =
                Some(presentation_start.map_or(sample_start, |start| start.min(sample_start)));
            presentation_end = Some(presentation_end.map_or(sample_end, |end| end.max(sample_end)));
            decode_cursor = decode_cursor
                .checked_add(i128::from(sample_duration))
                .ok_or("track decode time overflow")?;
            position = end;
            first_sample = false;
        }
        if cursor != run.len() {
            return Err("unexpected trailing track-run data");
        }
    }
    if first_sample {
        return Err("fragment has no samples");
    }
    Ok(FragmentTiming {
        decode_start,
        decode_end: u64::try_from(decode_cursor).map_err(|_| "track decode time is too large")?,
        presentation_start: presentation_start.ok_or("fragment has no presentation samples")?,
        presentation_end: presentation_end.ok_or("fragment has no presentation samples")?,
    })
}

/// Validate one closed, self-initializing recording object.
pub fn validate(data: &[u8], kind: TrackKind) -> Result<()> {
    inspect(data, kind).map(|_| ())
}

/// Validate one closed object and return the rational presentation duration
/// derived from `mdhd`, `tfdt`, `trun` sample durations, and composition offsets.
pub fn inspect(data: &[u8], kind: TrackKind) -> Result<ValidationReport> {
    scan(data, kind, false).map(|scan| ValidationReport {
        initialization_bytes: scan.initialization_bytes,
        duration: scan.duration,
    })
}

/// Find the end of the last valid media data box in interrupted staging.
/// The caller must preserve the original and establish the timing of the
/// recovered samples from a trusted source before creating an evidence object.
pub fn recoverable_prefix(data: &[u8], kind: TrackKind) -> Result<usize> {
    scan(data, kind, true).map(|scan| scan.valid_bytes)
}

struct ScanResult {
    initialization_bytes: usize,
    valid_bytes: usize,
    duration: TrackDuration,
}

fn scan(data: &[u8], kind: TrackKind, recover: bool) -> Result<ScanResult> {
    if data.len() > MAX_OBJECT_BYTES {
        return Err("fMP4 object exceeds size limit");
    }
    let mut top = boxes(data, 0);
    let ftyp = top.next().ok_or("missing file type box")??;
    if ftyp.kind != b"ftyp" || ftyp.body.len() < 8 {
        return Err("invalid file type box");
    }
    let mut saw_pdin = false;
    let moov = loop {
        let item = top.next().ok_or("missing initialization box")??;
        match item.kind {
            b"moov" => break item,
            b"free" | b"skip" | b"wide" => continue,
            b"pdin" => {
                if saw_pdin {
                    return Err("duplicate progressive-download box");
                }
                validate_pdin(item.body)?;
                saw_pdin = true;
            }
            b"uuid" => {
                // Extended-type boxes carry a 16-byte user type after the
                // ordinary (or extended-size) box header. Their payload is
                // opaque to this media profile, but the type must be present.
                if item.body.len() < 16 {
                    return Err("truncated extended-type box");
                }
            }
            _ => return Err("unexpected data before initialization"),
        }
    };
    let track = init(moov.body, kind)?;
    let mut pending = None;
    let mut closed_end = 0;
    let mut decode_end: Option<u64> = None;
    let mut presentation_start: Option<i128> = None;
    let mut presentation_end: Option<i128> = None;
    let scan_tail = || -> Result<()> {
        for item in top {
            let item = item?;
            match item.kind {
                b"moof" if pending.is_none() => pending = Some(item),
                b"mdat" => {
                    let moof = pending.take().ok_or("media data without a fragment")?;
                    let start = item.offset + item.header;
                    let end = start + item.body.len();
                    let timing = fragment(data, &moof, start..end, &track, closed_end == 0)?;
                    match decode_end {
                        None if timing.decode_start != 0 => {
                            return Err("first media fragment does not start at object time zero");
                        }
                        Some(previous_end) if timing.decode_start != previous_end => {
                            return Err(
                                "media fragments are not continuous on the decode timeline",
                            );
                        }
                        _ => {}
                    }
                    decode_end = Some(timing.decode_end);
                    presentation_start = Some(
                        presentation_start.map_or(timing.presentation_start, |value| {
                            value.min(timing.presentation_start)
                        }),
                    );
                    presentation_end =
                        Some(presentation_end.map_or(timing.presentation_end, |value| {
                            value.max(timing.presentation_end)
                        }));
                    closed_end = end;
                }
                b"free" | b"skip" | b"styp" | b"sidx" | b"mfra" | b"prft" | b"emsg"
                    if pending.is_none() => {}
                _ => return Err("unexpected fragment box order"),
            }
        }
        if closed_end == 0 || pending.is_some() {
            return Err("missing or incomplete media fragment");
        }
        Ok(())
    };
    let tail = scan_tail();
    if !recover || closed_end == 0 {
        tail?;
    }
    let start = presentation_start.ok_or("fragment has no presentation timeline")?;
    let end = presentation_end.ok_or("fragment has no presentation timeline")?;
    if start != 0 {
        return Err("track presentation does not start at object time zero");
    }
    let ticks = u64::try_from(
        end.checked_sub(start)
            .filter(|duration| *duration > 0)
            .ok_or("invalid track presentation duration")?,
    )
    .map_err(|_| "track presentation duration is too large")?;
    Ok(ScanResult {
        initialization_bytes: moov.offset + moov.header + moov.body.len(),
        valid_bytes: closed_end,
        duration: TrackDuration {
            ticks,
            timescale: track.timescale,
            aac_sample_rate: track.aac_sample_rate,
        },
    })
}

fn validate_pdin(body: &[u8]) -> Result<()> {
    let header = word(body, 0)?;
    if header >> 24 != 0 || header & 0x00ff_ffff != 0 || (body.len() - 4) % 8 != 0 {
        return Err("invalid progressive-download box");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIDEO: &[u8] = include_bytes!("../tests/fixtures/fmp4-video.mp4");
    const AUDIO: &[u8] = include_bytes!("../tests/fixtures/fmp4-audio.mp4");

    #[test]
    fn validates_independent_audio_and_video_objects() {
        assert_eq!(validate(VIDEO, TrackKind::Video), Ok(()));
        assert_eq!(validate(AUDIO, TrackKind::Audio), Ok(()));
        assert!(validate(AUDIO, TrackKind::Video).is_err());
    }

    #[test]
    fn reports_rational_track_duration_from_timescale_and_fragment_samples() {
        let video = inspect(VIDEO, TrackKind::Video).unwrap().duration;
        assert_eq!(video.timescale, 10_240);
        assert_eq!(video.ticks, 10_240);
        assert_eq!(video.milliseconds_ceil(), 1_000);
        assert!(!video.exceeds_milliseconds(MAX_OBJECT_DURATION_MS as u64));

        let audio = inspect(AUDIO, TrackKind::Audio).unwrap().duration;
        assert_eq!(audio.timescale, 48_000);
        assert_eq!(audio.ticks, 49_024);
        assert_eq!(audio.milliseconds_ceil(), 1_022);
        assert!(!audio.exceeds_milliseconds(MAX_OBJECT_DURATION_MS as u64));
        assert!(!audio.exceeds_milliseconds_with_aac_codec_padding(MAX_OBJECT_DURATION_MS as u64));
    }

    #[test]
    fn audio_duration_allows_priming_and_one_padded_final_frame_over_window() {
        let one_frame_over = TrackDuration {
            ticks: 30 * 48_000 + 1_024,
            timescale: 48_000,
            aac_sample_rate: Some(48_000),
        };
        assert!(one_frame_over.exceeds_milliseconds(30_000));
        assert!(!one_frame_over.exceeds_milliseconds_with_aac_codec_padding(30_000));

        let priming_and_final_padding = TrackDuration {
            ticks: 30 * 48_000 + 2_048,
            ..one_frame_over
        };
        assert!(priming_and_final_padding.exceeds_milliseconds(30_000));
        assert!(!priming_and_final_padding.exceeds_milliseconds_with_aac_codec_padding(30_000));

        let beyond_codec_padding = TrackDuration {
            ticks: 30 * 48_000 + 2_049,
            ..one_frame_over
        };
        assert!(beyond_codec_padding.exceeds_milliseconds_with_aac_codec_padding(30_000));

        let video_over = TrackDuration {
            ticks: 30 * 10_240 + 1,
            timescale: 10_240,
            aac_sample_rate: None,
        };
        assert!(video_over.exceeds_milliseconds_with_aac_codec_padding(30_000));
    }

    #[test]
    fn rejects_a_nonzero_object_local_decode_start() {
        let mut bytes = VIDEO.to_vec();
        let tfdt = bytes.windows(4).position(|value| value == b"tfdt").unwrap();
        bytes[tfdt + 8..tfdt + 12].copy_from_slice(&1_u32.to_be_bytes());
        assert!(inspect(&bytes, TrackKind::Video).is_err());
    }

    #[test]
    fn rejects_decode_time_boxes_with_reserved_flags() {
        let mut bytes = VIDEO.to_vec();
        let tfdt = bytes.windows(4).position(|value| value == b"tfdt").unwrap();
        // tfdt is a FullBox whose flags field is reserved and must be zero.
        bytes[tfdt + 5] = 1;
        assert_eq!(
            inspect(&bytes, TrackKind::Video),
            Err("decode-time box has unsupported flags")
        );
    }

    fn box_bytes(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let size = u32::try_from(body.len() + 8).unwrap();
        [size.to_be_bytes().as_slice(), kind, body].concat()
    }

    fn insert_after_file_type(data: &[u8], inserted: &[u8]) -> Vec<u8> {
        let ftyp = boxes(data, 0).next().unwrap().unwrap();
        let insertion_point = ftyp.offset + ftyp.header + ftyp.body.len();
        let mut output = Vec::with_capacity(data.len() + inserted.len());
        output.extend_from_slice(&data[..insertion_point]);
        output.extend_from_slice(inserted);
        output.extend_from_slice(&data[insertion_point..]);
        output
    }

    #[test]
    fn accepts_pdin_and_extended_type_boxes_before_movie_metadata() {
        let pdin = box_bytes(b"pdin", &[0, 0, 0, 0, 0, 0, 0x13, 0x88, 0, 0, 0, 0x64]);
        let mut uuid_body = [0xA5; 20];
        uuid_body[..16].copy_from_slice(b"fmp4-test-uuid!!");
        let uuid = box_bytes(b"uuid", &uuid_body);
        let mut prefix = pdin;
        prefix.extend_from_slice(&uuid);
        let bytes = insert_after_file_type(VIDEO, &prefix);
        assert_eq!(validate(&bytes, TrackKind::Video), Ok(()));
    }

    #[test]
    fn rejects_malformed_optional_boxes_before_movie_metadata() {
        let malformed_pdin = box_bytes(b"pdin", &[0, 0, 0, 0, 0, 0, 0, 1]);
        let bytes = insert_after_file_type(VIDEO, &malformed_pdin);
        assert_eq!(
            validate(&bytes, TrackKind::Video),
            Err("invalid progressive-download box")
        );

        let truncated_uuid = box_bytes(b"uuid", &[0; 15]);
        let bytes = insert_after_file_type(VIDEO, &truncated_uuid);
        assert_eq!(
            validate(&bytes, TrackKind::Video),
            Err("truncated extended-type box")
        );
    }

    fn duplicate_child_box(data: &[u8], parent_kind: &[u8; 4], child_kind: &[u8; 4]) -> Vec<u8> {
        let parent = boxes(data, 0)
            .map(|item| item.unwrap())
            .find(|item| item.kind == parent_kind)
            .unwrap();
        let child = boxes(parent.body, 0)
            .map(|item| item.unwrap())
            .find(|item| item.kind == child_kind)
            .unwrap();
        let child_start = parent.offset + parent.header + child.offset;
        let child_len = child.header + child.body.len();
        let parent_end = parent.offset + parent.header + parent.body.len();
        let parent_len = parent_end - parent.offset;
        let mut duplicated = Vec::with_capacity(data.len() + child_len);
        duplicated.extend_from_slice(&data[..parent_end]);
        duplicated.extend_from_slice(&data[child_start..child_start + child_len]);
        duplicated.extend_from_slice(&data[parent_end..]);
        let new_parent_len = u32::try_from(parent_len + child_len).unwrap();
        duplicated[parent.offset..parent.offset + 4].copy_from_slice(&new_parent_len.to_be_bytes());
        duplicated
    }

    #[test]
    fn rejects_additional_tracks_outside_the_validated_timeline() {
        assert_eq!(validate(VIDEO, TrackKind::Video), Ok(()));
        let multi_track = duplicate_child_box(VIDEO, b"moov", b"trak");
        assert!(inspect(&multi_track, TrackKind::Video).is_err());
    }

    #[test]
    fn rejects_a_decode_gap_between_fragments() {
        let mut bytes = VIDEO.to_vec();
        let tfdt: Vec<_> = bytes
            .windows(4)
            .enumerate()
            .filter_map(|(index, value)| (value == b"tfdt").then_some(index))
            .collect();
        assert!(tfdt.len() >= 2);
        let second = tfdt[1];
        let timestamp = u32::from_be_bytes(bytes[second + 8..second + 12].try_into().unwrap());
        bytes[second + 8..second + 12].copy_from_slice(&timestamp.saturating_add(1).to_be_bytes());
        assert!(inspect(&bytes, TrackKind::Video).is_err());
    }

    #[test]
    fn validates_exported_native_macos_objects_when_requested() {
        let Some(root) = std::env::var_os("PROCTORING_FMP4_EXPORT_DIR") else {
            return;
        };
        let root = std::path::PathBuf::from(root);
        for (name, kind) in [
            ("video-0.mp4", TrackKind::Video),
            ("audio.mp4", TrackKind::Audio),
        ] {
            let path = root.join(name);
            if !path.exists() {
                continue;
            }
            let bytes = std::fs::read(&path).unwrap();
            validate(&bytes, kind).unwrap_or_else(|error| {
                panic!(
                    "native macOS object {} failed fmp4-v1: {error}",
                    path.display()
                )
            });
        }
    }

    #[test]
    fn finds_media_track_longer_than_registered_window_limit() {
        let mut bytes = VIDEO.to_vec();
        let tfhd = bytes
            .windows(4)
            .rposition(|value| value == b"tfhd")
            .unwrap();
        // tfhd default_sample_duration is at the box type plus twelve bytes:
        // full-box header, track ID, then the duration field. Change only the
        // last fragment so all earlier decode-time continuity remains intact.
        bytes[tfhd + 12..tfhd + 16].copy_from_slice(&1_000_000_000u32.to_be_bytes());
        assert_eq!(validate(&bytes, TrackKind::Video), Ok(()));
        let duration = inspect(&bytes, TrackKind::Video).unwrap().duration;
        assert!(duration.exceeds_milliseconds(MAX_OBJECT_DURATION_MS as u64));
    }

    #[test]
    fn rejects_header_only_and_torn_media() {
        let first = boxes(VIDEO, 0)
            .map(|b| b.unwrap())
            .find(|b| b.kind == b"moof")
            .unwrap();
        assert!(validate(&VIDEO[..first.offset], TrackKind::Video).is_err());
        assert!(validate(&VIDEO[..VIDEO.len() - 20], TrackKind::Video).is_err());
    }

    #[test]
    fn salvages_a_valid_pair_before_a_torn_fragment() {
        let second = boxes(VIDEO, 0)
            .map(|b| b.unwrap())
            .filter(|b| b.kind == b"moof")
            .nth(1)
            .unwrap();
        let damaged = &VIDEO[..second.offset + second.header + 2];
        assert!(validate(damaged, TrackKind::Video).is_err());
        let end = recoverable_prefix(damaged, TrackKind::Video).unwrap();
        assert_eq!(end, second.offset);
        assert_eq!(validate(&damaged[..end], TrackKind::Video), Ok(()));
    }

    #[test]
    fn rejects_avc_without_decoder_parameter_sets() {
        let mut bytes = VIDEO.to_vec();
        let configuration = bytes.windows(4).position(|b| b == b"avcC").unwrap() + 4;
        let first_sps = configuration + 8;
        bytes[first_sps] = 0;
        assert!(validate(&bytes, TrackKind::Video).is_err());
    }

    #[test]
    fn rejects_sample_offsets_outside_media() {
        let mut data = VIDEO.to_vec();
        let run = data.windows(4).position(|b| b == b"trun").unwrap();
        data[run + 12..run + 16].copy_from_slice(&i32::MAX.to_be_bytes());
        assert!(validate(&data, TrackKind::Video).is_err());
    }
}
