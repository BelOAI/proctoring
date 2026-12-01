//! Normalizes finalized Media Foundation fragments to the fmp4-v1 timing
//! profile. The rewrite is deliberately limited to a single track and one
//! `traf` per `moof`; unsupported layouts fail closed.

use proctoring_contracts::fmp4::{self, TrackKind};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

const MAX_BYTES: usize = fmp4::MAX_OBJECT_BYTES;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy, Debug)]
struct BoxRef {
    kind: [u8; 4],
    start: usize,
    size: usize,
    header: usize,
}

impl BoxRef {
    fn body_start(self) -> usize {
        self.start + self.header
    }

    fn end(self) -> usize {
        self.start + self.size
    }

    fn body(self) -> std::ops::Range<usize> {
        self.body_start()..self.end()
    }
}

fn boxes(data: &[u8], range: std::ops::Range<usize>) -> Result<Vec<BoxRef>> {
    if range.start > range.end || range.end > data.len() {
        return Err("MP4 box range is outside the file".into());
    }
    let mut result = Vec::new();
    let mut offset = range.start;
    while offset < range.end {
        let remain = range.end - offset;
        if remain < 8 {
            return Err("truncated MP4 box header".into());
        }
        let short = read_u32(data, offset)?;
        let (size, header) = match short {
            0 => return Err("unbounded MP4 box is unsupported".into()),
            1 => (
                usize::try_from(read_u64(data, offset + 8)?).map_err(|_| "MP4 box too large")?,
                16,
            ),
            n => (n as usize, 8),
        };
        if size < header || size > remain {
            return Err("truncated or invalid MP4 box".into());
        }
        let mut kind = [0_u8; 4];
        kind.copy_from_slice(&data[offset + 4..offset + 8]);
        result.push(BoxRef {
            kind,
            start: offset,
            size,
            header,
        });
        offset += size;
    }
    if offset != range.end {
        return Err("MP4 boxes do not fill their container".into());
    }
    Ok(result)
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32> {
    let bytes = data
        .get(offset..offset.checked_add(4).ok_or("MP4 offset overflow")?)
        .ok_or("truncated MP4 field")?;
    Ok(u32::from_be_bytes(bytes.try_into().unwrap()))
}

fn read_u64(data: &[u8], offset: usize) -> Result<u64> {
    let bytes = data
        .get(offset..offset.checked_add(8).ok_or("MP4 offset overflow")?)
        .ok_or("truncated MP4 field")?;
    Ok(u64::from_be_bytes(bytes.try_into().unwrap()))
}

fn mark_default_sample_flags_present(data: &mut [u8], fullbox_offset: usize) -> Result<()> {
    let full = read_u32(data, fullbox_offset)?;
    write_u32(data, fullbox_offset, full | 0x20)
}

fn write_u32(data: &mut [u8], offset: usize, value: u32) -> Result<()> {
    let out = data
        .get_mut(offset..offset.checked_add(4).ok_or("MP4 offset overflow")?)
        .ok_or("truncated output MP4 field")?;
    out.copy_from_slice(&value.to_be_bytes());
    Ok(())
}

fn write_u64(data: &mut [u8], offset: usize, value: u64) -> Result<()> {
    let out = data
        .get_mut(offset..offset.checked_add(8).ok_or("MP4 offset overflow")?)
        .ok_or("truncated output MP4 field")?;
    out.copy_from_slice(&value.to_be_bytes());
    Ok(())
}

fn child(data: &[u8], parent: BoxRef, kind: &[u8; 4]) -> Result<BoxRef> {
    let mut found = None;
    for item in boxes(data, parent.body())? {
        if &item.kind == kind {
            if found.replace(item).is_some() {
                return Err("duplicate MP4 child box".into());
            }
        }
    }
    found.ok_or_else(|| "missing required MP4 child box".into())
}

fn required_child(data: &[u8], parent: BoxRef, kind: &[u8; 4]) -> Result<BoxRef> {
    child(data, parent, kind)
}

fn update_box_size(data: &mut [u8], old: BoxRef, new_start: usize, new_size: usize) -> Result<()> {
    let size = u32::try_from(new_size).map_err(|_| "normalized MP4 box exceeds 32-bit size")?;
    if old.header == 16 {
        write_u32(data, new_start, 1)?;
        write_u64(data, new_start + 8, new_size as u64)
    } else {
        write_u32(data, new_start, size)
    }
}

#[derive(Debug)]
struct Run {
    data_offset_field: Option<usize>,
    data_start: usize,
    data_end: usize,
}

#[derive(Debug)]
struct Fragment {
    moof: BoxRef,
    traf: BoxRef,
    tfhd_base_field: Option<usize>,
    tfhd_base: usize,
    tfhd_flags_field: usize,
    add_default_sample_flags: bool,
    insertion_at: usize,
    tfdt_ticks: u64,
    tfdt_len: usize,
    runs: Vec<Run>,
}

fn parse_track_defaults(data: &[u8], moov: BoxRef) -> Result<(u32, u32, u32)> {
    let trak = required_child(data, moov, b"trak")?;
    let tkhd = required_child(data, trak, b"tkhd")?;
    let tkhd_body = tkhd.body();
    let tkhd_version = *data.get(tkhd_body.start).ok_or("truncated track header")?;
    let track_id_offset = match tkhd_version {
        0 => tkhd_body.start + 12,
        1 => tkhd_body.start + 20,
        _ => return Err("unsupported track header version".into()),
    };
    let track_id = read_u32(data, track_id_offset)?;
    if track_id == 0 {
        return Err("invalid zero track id".into());
    }
    let mvex = required_child(data, moov, b"mvex")?;
    let trex_boxes = boxes(data, mvex.body())?
        .into_iter()
        .filter(|item| item.kind == *b"trex")
        .collect::<Vec<_>>();
    if trex_boxes.len() != 1 {
        return Err("expected exactly one track default box".into());
    }
    let trex = trex_boxes[0];
    let body = trex.body();
    if read_u32(data, body.start + 4)? != track_id || read_u32(data, body.start + 8)? != 1 {
        return Err("track defaults do not identify the sole sample description".into());
    }
    Ok((
        track_id,
        read_u32(data, body.start + 12)?,
        read_u32(data, body.start + 16)?,
    ))
}

fn parse_tfhd(
    data: &[u8],
    tfhd: BoxRef,
    track_id: u32,
) -> Result<(u32, u32, Option<usize>, Option<u64>, bool)> {
    let body = tfhd.body();
    let full = read_u32(data, body.start)?;
    let flags = full & 0x00ff_ffff;
    let known = 0x000001 | 0x000002 | 0x000008 | 0x000010 | 0x000020 | 0x020000;
    if full >> 24 != 0 || flags & !known != 0 || read_u32(data, body.start + 4)? != track_id {
        return Err("unsupported track fragment header".into());
    }
    let mut cursor = body.start + 8;
    let base_field = if flags & 1 != 0 {
        let field = cursor;
        cursor += 8;
        Some(field)
    } else {
        None
    };
    if flags & 2 != 0 {
        cursor += 4;
    }
    let default_duration = if flags & 8 != 0 {
        let value = read_u32(data, cursor)?;
        cursor += 4;
        value
    } else {
        0
    };
    let default_size = if flags & 16 != 0 {
        let value = read_u32(data, cursor)?;
        cursor += 4;
        value
    } else {
        0
    };
    let mut add_default_sample_flags = false;
    if flags & 32 != 0 {
        cursor += 4;
    } else if body.end.saturating_sub(cursor) == 4 && read_u32(data, cursor)? == 0 {
        // Some Media Foundation audio fragments append a zero-valued default
        // sample-flags word without setting the corresponding tfhd flag. It is
        // unambiguous only in this exact zero-word form; canonicalize by
        // advertising the already-present field in the rewritten header.
        cursor += 4;
        add_default_sample_flags = true;
    }
    if cursor != body.end {
        return Err("unexpected track fragment header bytes".into());
    }
    let base = base_field
        .map(|offset| read_u64(data, offset))
        .transpose()?;
    let default_base_is_moof = flags & 0x020000 != 0;
    if base.is_some() && default_base_is_moof {
        // ISO says the explicit base-data-offset takes precedence, but rejecting
        // the redundant flag keeps the rewritten addressing unambiguous.
        return Err("conflicting fragment base-address flags".into());
    }
    Ok((
        default_duration,
        default_size,
        base_field,
        base,
        add_default_sample_flags,
    ))
}

fn parse_runs(
    data: &[u8],
    traf: BoxRef,
    tfhd: BoxRef,
    moof: BoxRef,
    track_id: u32,
    trex_duration: u32,
    trex_size: u32,
) -> Result<(Vec<Run>, u64, Option<usize>, Option<u64>, bool)> {
    let (tfhd_duration, tfhd_size, base_field, explicit_base, add_default_sample_flags) =
        parse_tfhd(data, tfhd, track_id)?;
    let base = match explicit_base {
        Some(value) => usize::try_from(value).map_err(|_| "fragment base is out of range")?,
        None => moof.start,
    };
    let mut runs = Vec::new();
    let mut previous_end = None;
    let mut total_duration = 0_u64;
    for item in boxes(data, traf.body())? {
        if item.kind != *b"trun" {
            continue;
        }
        let body = item.body();
        let full = read_u32(data, body.start)?;
        let version = full >> 24;
        let flags = full & 0x00ff_ffff;
        if version > 1 || flags & !0x00000f05 != 0 {
            return Err("unsupported track run".into());
        }
        let count = read_u32(data, body.start + 4)?;
        if count == 0 || count > 100_000 {
            return Err("empty or oversized track run".into());
        }
        let mut cursor = body.start + 8;
        let data_offset_field = if flags & 1 != 0 {
            let field = cursor;
            cursor += 4;
            Some(field)
        } else {
            None
        };
        if flags & 4 != 0 {
            cursor += 4;
        }
        let signed_offset = data_offset_field
            .map(|field| read_u32(data, field).map(|value| value as i32))
            .transpose()?;
        let start = match signed_offset {
            Some(value) => base
                .checked_add_signed(value as isize)
                .ok_or("invalid track-run data offset")?,
            None => previous_end.unwrap_or(base),
        };
        let mut bytes_total = 0_usize;
        let mut run_duration = 0_u64;
        for _ in 0..count {
            let duration = if flags & 0x100 != 0 {
                let value = read_u32(data, cursor)?;
                cursor += 4;
                value
            } else if tfhd_duration != 0 {
                tfhd_duration
            } else {
                trex_duration
            };
            let size = if flags & 0x200 != 0 {
                let value = read_u32(data, cursor)?;
                cursor += 4;
                value
            } else if tfhd_size != 0 {
                tfhd_size
            } else {
                trex_size
            };
            if flags & 0x400 != 0 {
                let _ = read_u32(data, cursor)?;
                cursor += 4;
            }
            if flags & 0x800 != 0 {
                let _ = read_u32(data, cursor)?;
                cursor += 4;
            }
            if duration == 0 || size == 0 {
                return Err("track run lacks usable sample duration or size".into());
            }
            run_duration = run_duration
                .checked_add(u64::from(duration))
                .ok_or("track duration overflow")?;
            bytes_total = bytes_total
                .checked_add(size as usize)
                .ok_or("track sample byte count overflow")?;
        }
        if cursor != body.end {
            return Err("unexpected track run bytes".into());
        }
        let end = start
            .checked_add(bytes_total)
            .ok_or("track sample range overflow")?;
        previous_end = Some(end);
        total_duration = total_duration
            .checked_add(run_duration)
            .ok_or("fragment duration overflow")?;
        runs.push(Run {
            data_offset_field,
            data_start: start,
            data_end: end,
        });
    }
    if runs.is_empty() {
        return Err("fragment has no sample runs".into());
    }
    Ok((
        runs,
        total_duration,
        base_field,
        explicit_base,
        add_default_sample_flags,
    ))
}

fn decode_tick(value: u64) -> (u8, usize) {
    if value <= u64::from(u32::MAX) {
        (0, 16)
    } else {
        (1, 20)
    }
}

fn make_tfdt(ticks: u64) -> Vec<u8> {
    let (version, size) = decode_tick(ticks);
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(&(size as u32).to_be_bytes());
    out.extend_from_slice(b"tfdt");
    out.push(version);
    out.extend_from_slice(&[0, 0, 0]);
    if version == 0 {
        out.extend_from_slice(&(ticks as u32).to_be_bytes());
    } else {
        out.extend_from_slice(&ticks.to_be_bytes());
    }
    out
}

#[derive(Clone, Copy)]
struct Insertion {
    at: usize,
    len: usize,
}

#[derive(Clone)]
struct Removal {
    range: std::ops::Range<usize>,
}

fn map_offset(old: usize, insertions: &[Insertion], removals: &[Removal]) -> Result<usize> {
    if removals
        .iter()
        .any(|removal| old > removal.range.start && old < removal.range.end)
    {
        return Err(format!(
            "fragment pointer {old} lies in a removed index range {:?}",
            removals.iter().map(|item| &item.range).collect::<Vec<_>>()
        ));
    }
    let mut mapped = i128::try_from(old).map_err(|_| "MP4 offset is too large")?;
    for insertion in insertions {
        if insertion.at <= old {
            mapped += insertion.len as i128;
        }
    }
    for removal in removals {
        if removal.range.end <= old {
            mapped -= (removal.range.end - removal.range.start) as i128;
        }
    }
    usize::try_from(mapped).map_err(|_| "normalized MP4 offset is out of range".into())
}

fn validate_ranges_in_mdat(runs: &[Run], mdats: &[BoxRef]) -> Result<()> {
    for run in runs {
        if !mdats
            .iter()
            .any(|mdat| run.data_start >= mdat.body_start() && run.data_end <= mdat.end())
        {
            return Err(format!(
                "track run bytes {}..{} do not resolve inside media data {:?}",
                run.data_start,
                run.data_end,
                mdats
                    .iter()
                    .map(|mdat| mdat.body_start()..mdat.end())
                    .collect::<Vec<_>>()
            ));
        }
    }
    Ok(())
}

fn normalize_bytes(input: &[u8], kind: TrackKind) -> Result<Vec<u8>> {
    if input.len() > MAX_BYTES {
        return Err("fMP4 object exceeds the 64-MiB limit".into());
    }
    if fmp4::validate(input, kind).is_ok() {
        return Ok(input.to_vec());
    }
    let top = boxes(input, 0..input.len())?;
    if top.len() < 3 || top[0].kind != *b"ftyp" {
        return Err("finalized media has no valid fMP4 initialization".into());
    }
    let moov = top
        .iter()
        .find(|item| item.kind == *b"moov")
        .copied()
        .ok_or("finalized media has no movie metadata")?;
    let (track_id, trex_duration, trex_size) = parse_track_defaults(input, moov)?;
    let moofs = top
        .iter()
        .filter(|item| item.kind == *b"moof")
        .copied()
        .collect::<Vec<_>>();
    if moofs.is_empty() {
        return Err("finalized media has no movie fragments".into());
    }
    let removed = top
        .iter()
        .filter(|item| item.kind == *b"sidx" || item.kind == *b"mfra")
        .map(|item| Removal {
            range: item.start..item.end(),
        })
        .collect::<Vec<_>>();

    let mut fragments = Vec::with_capacity(moofs.len());
    let mut next_ticks = 0_u64;
    let mut insertions = Vec::with_capacity(moofs.len());
    for moof in moofs {
        let trafs = boxes(input, moof.body())?
            .into_iter()
            .filter(|item| item.kind == *b"traf")
            .collect::<Vec<_>>();
        if trafs.len() != 1 {
            return Err("Media Foundation output must have exactly one traf per moof".into());
        }
        let traf = trafs[0];
        let tfhd = required_child(input, traf, b"tfhd")?;
        if boxes(input, traf.body())?
            .iter()
            .any(|item| item.kind == *b"tfdt")
        {
            return Err("partially timed fragments are unsupported".into());
        }
        let (runs, duration, base_field, explicit_base, add_default_sample_flags) =
            parse_runs(input, traf, tfhd, moof, track_id, trex_duration, trex_size)?;
        // The profile and this patcher support one traf, so the implicit base
        // for a first track fragment is the enclosing moof start.
        let mdats = top
            .iter()
            .filter(|item| item.kind == *b"mdat" && item.start > moof.start)
            .take_while(|item| {
                !top.iter().any(|candidate| {
                    candidate.kind == *b"moof"
                        && candidate.start > moof.start
                        && candidate.start < item.start
                })
            })
            .copied()
            .collect::<Vec<_>>();
        validate_ranges_in_mdat(&runs, &mdats)?;
        let tfdt_len = decode_tick(next_ticks).1;
        insertions.push(Insertion {
            at: tfhd.end(),
            len: tfdt_len,
        });
        fragments.push(Fragment {
            moof,
            traf,
            tfhd_base_field: base_field,
            tfhd_base: explicit_base
                .map(|value| usize::try_from(value).map_err(|_| "fragment base out of range"))
                .transpose()?
                .unwrap_or(moof.start),
            tfhd_flags_field: tfhd.body_start(),
            add_default_sample_flags,
            insertion_at: tfhd.end(),
            tfdt_ticks: next_ticks,
            tfdt_len,
            runs,
        });
        next_ticks = next_ticks
            .checked_add(duration)
            .ok_or("total decode duration overflow")?;
    }

    let mut output = Vec::with_capacity(
        input
            .len()
            .saturating_add(insertions.iter().map(|i| i.len).sum::<usize>()),
    );
    let mut cursor = 0;
    for item in &top {
        if removed
            .iter()
            .any(|removal| removal.range.start == item.start)
        {
            cursor = item.end();
            continue;
        }
        if item.kind == *b"moof" {
            let fragment = fragments
                .iter()
                .find(|fragment| fragment.moof.start == item.start)
                .ok_or("fragment rewrite plan is incomplete")?;
            output.extend_from_slice(&input[cursor..fragment.insertion_at]);
            output.extend_from_slice(&make_tfdt(fragment.tfdt_ticks));
            output.extend_from_slice(&input[fragment.insertion_at..item.end()]);
            cursor = item.end();
        } else {
            output.extend_from_slice(&input[cursor..item.end()]);
            cursor = item.end();
        }
    }
    if cursor < input.len() {
        output.extend_from_slice(&input[cursor..]);
    }
    if output.len() > MAX_BYTES {
        return Err("normalized fMP4 exceeds the 64-MiB limit".into());
    }

    for fragment in &fragments {
        let delta = fragment.tfdt_len;
        let moof_start = map_offset(fragment.moof.start, &insertions, &removed)?;
        let traf_start = map_offset(fragment.traf.start, &insertions, &removed)?;
        update_box_size(
            &mut output,
            fragment.traf,
            traf_start,
            fragment.traf.size + delta,
        )?;
        update_box_size(
            &mut output,
            fragment.moof,
            moof_start,
            fragment.moof.size + delta,
        )?;
        if let Some(field) = fragment.tfhd_base_field {
            let new_field = map_offset(field, &insertions, &removed)?;
            let mapped_base = map_offset(fragment.tfhd_base, &insertions, &removed)?;
            write_u64(&mut output, new_field, mapped_base as u64)?;
        }
        if fragment.add_default_sample_flags {
            let flags_field = map_offset(fragment.tfhd_flags_field, &insertions, &removed)?;
            mark_default_sample_flags_present(&mut output, flags_field)?;
        }
        let old_base = fragment.tfhd_base;
        let new_base = map_offset(old_base, &insertions, &removed)?;
        let mut previous_end = None;
        for run in &fragment.runs {
            let mapped_start = map_offset(run.data_start, &insertions, &removed)?;
            let mapped_end = map_offset(run.data_end, &insertions, &removed)?;
            if let Some(field) = run.data_offset_field {
                let difference =
                    i128::try_from(mapped_start).unwrap() - i128::try_from(new_base).unwrap();
                let value = i32::try_from(difference)
                    .map_err(|_| "rewritten track-run offset exceeds signed 32-bit range")?;
                let new_field = map_offset(field, &insertions, &removed)?;
                write_u32(&mut output, new_field, value as u32)?;
            } else {
                let expected = previous_end.unwrap_or(new_base);
                if mapped_start != expected {
                    return Err("implicit track-run data address changed during rewrite".into());
                }
            }
            previous_end = Some(mapped_end);
        }
    }
    fmp4::validate(&output, kind).map_err(|error| {
        format!("normalized Media Foundation output failed fmp4 validation: {error}")
    })?;
    Ok(output)
}

/// Add profile-required decode timestamps and atomically replace a finalized
/// Media Foundation file. Existing valid objects are left byte-for-byte intact.
pub(crate) fn normalize_file(path: &Path, kind: TrackKind) -> Result<()> {
    let metadata = fs::metadata(path)
        .map_err(|error| format!("could not inspect finalized media: {error}"))?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_BYTES as u64 {
        return Err("finalized media is empty or exceeds the 64-MiB limit".into());
    }
    let input =
        fs::read(path).map_err(|error| format!("could not read finalized media: {error}"))?;
    let output = normalize_bytes(&input, kind)?;
    if output == input {
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or("finalized media has no parent directory")?;
    let name = path
        .file_name()
        .ok_or("finalized media has no file name")?
        .to_string_lossy();
    let mut temporary = None;
    for _ in 0..32 {
        let suffix = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{name}.normalize-{}-{suffix}.tmp",
            std::process::id()
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                file.write_all(&output)
                    .map_err(|error| format!("could not write normalized media: {error}"))?;
                file.sync_all()
                    .map_err(|error| format!("could not sync normalized media: {error}"))?;
                temporary = Some(candidate);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("could not create normalized media temp: {error}")),
        }
    }
    let temporary = temporary.ok_or("could not reserve a normalized media temp path")?;
    if let Err(error) = replace_file(path, &temporary) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    if let Some(parent) = path.parent() {
        if let Ok(directory) = OpenOptions::new().read(true).open(parent) {
            let _ = directory.sync_all();
        }
    }
    Ok(())
}

#[cfg(windows)]
fn replace_file(destination: &Path, replacement: &Path) -> Result<()> {
    use std::{ffi::c_void, os::windows::ffi::OsStrExt};
    let destination: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let replacement: Vec<u16> = replacement
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    #[link(name = "Kernel32")]
    unsafe extern "system" {
        fn ReplaceFileW(
            replaced_file_name: *const u16,
            replacement_file_name: *const u16,
            backup_file_name: *const u16,
            replace_flags: u32,
            exclude: *mut c_void,
            reserved: *mut c_void,
        ) -> i32;
    }
    // SAFETY: both paths are nul-terminated UTF-16 buffers that live through
    // the call; optional pointers are null as permitted by ReplaceFileW.
    let result = unsafe {
        ReplaceFileW(
            destination.as_ptr(),
            replacement.as_ptr(),
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if result == 0 {
        return Err(format!(
            "could not atomically replace finalized media: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn replace_file(destination: &Path, replacement: &Path) -> Result<()> {
    fs::rename(replacement, destination)
        .map_err(|error| format!("could not atomically replace finalized media: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIDEO: &[u8] =
        include_bytes!("../../../../crates/contracts/tests/fixtures/fmp4-video.mp4");

    fn top(data: &[u8]) -> Vec<BoxRef> {
        boxes(data, 0..data.len()).unwrap()
    }

    fn children(data: &[u8], parent: BoxRef) -> Vec<BoxRef> {
        boxes(data, parent.body()).unwrap()
    }

    fn rewrite_box_size(data: &mut [u8], item: BoxRef, size: usize) {
        update_box_size(data, item, item.start, size).unwrap();
    }

    fn strip_tfdt(data: &[u8]) -> Vec<u8> {
        let mut out = data.to_vec();
        for moof in top(data)
            .into_iter()
            .filter(|item| item.kind == *b"moof")
            .rev()
        {
            let traf = children(data, moof)
                .into_iter()
                .find(|item| item.kind == *b"traf")
                .unwrap();
            let tfdt = children(data, traf)
                .into_iter()
                .find(|item| item.kind == *b"tfdt")
                .unwrap();
            let removed = tfdt.size;
            out.drain(tfdt.start..tfdt.end());
            let mut updated_traf = traf;
            updated_traf.size -= removed;
            rewrite_box_size(&mut out, updated_traf, updated_traf.size);
            let mut updated_moof = moof;
            updated_moof.size -= removed;
            rewrite_box_size(&mut out, updated_moof, updated_moof.size);
            for trun in children(data, traf)
                .into_iter()
                .filter(|item| item.kind == *b"trun")
            {
                let body = trun.body();
                let full = read_u32(data, body.start).unwrap();
                if full & 1 != 0 {
                    let field = trun.body_start() + 8;
                    let old = read_u32(data, field).unwrap() as i32;
                    let adjusted = old - removed as i32;
                    let field_after_drain = if field >= tfdt.end() {
                        field - removed
                    } else {
                        field
                    };
                    write_u32(&mut out, field_after_drain, adjusted as u32).unwrap();
                }
            }
        }
        out
    }

    fn explicit_base_mode(data: &[u8]) -> Vec<u8> {
        let mut out = data.to_vec();
        for moof in top(data)
            .into_iter()
            .filter(|item| item.kind == *b"moof")
            .rev()
        {
            let traf = children(data, moof)
                .into_iter()
                .find(|item| item.kind == *b"traf")
                .unwrap();
            let tfhd = children(data, traf)
                .into_iter()
                .find(|item| item.kind == *b"tfhd")
                .unwrap();
            let body = tfhd.body();
            let flags = read_u32(data, body.start).unwrap();
            assert_eq!(flags & 1, 0);
            let mut new_tfhd = Vec::new();
            new_tfhd.extend_from_slice(&(tfhd.size as u32 + 8).to_be_bytes());
            new_tfhd.extend_from_slice(b"tfhd");
            new_tfhd.extend_from_slice(&((flags & !0x020000) | 1).to_be_bytes());
            new_tfhd.extend_from_slice(&data[body.start + 4..body.start + 8]);
            new_tfhd.extend_from_slice(&(moof.start as u64).to_be_bytes());
            new_tfhd.extend_from_slice(&data[body.start + 8..body.end]);
            out.splice(tfhd.start..tfhd.end(), new_tfhd);
            let field_delta = tfhd.start + tfhd.size;
            // Existing trun offsets were relative to moof; the added 8-byte
            // absolute base field shifts mdat by eight bytes within this moof.
            for trun in children(data, traf)
                .into_iter()
                .filter(|item| item.kind == *b"trun")
            {
                let flags = read_u32(data, trun.body_start()).unwrap();
                if flags & 1 != 0 {
                    let field = trun.body_start() + 8;
                    let old = read_u32(data, field).unwrap() as i32;
                    let new_field = field + 8;
                    write_u32(&mut out, new_field, (old + 8) as u32).unwrap();
                }
            }
            let mut updated_traf = traf;
            updated_traf.size += 8;
            rewrite_box_size(&mut out, updated_traf, updated_traf.size);
            let mut updated_moof = moof;
            updated_moof.size += 8;
            rewrite_box_size(&mut out, updated_moof, updated_moof.size);
            let mapped_moof_start = moof.start;
            let _ = field_delta;
            write_u64(&mut out, tfhd.body_start() + 8, mapped_moof_start as u64).unwrap();
        }
        // Earlier insertions move later fragments. Re-anchor each absolute
        // base after all edits have settled.
        for moof in top(&out).into_iter().filter(|item| item.kind == *b"moof") {
            let traf = children(&out, moof)
                .into_iter()
                .find(|item| item.kind == *b"traf")
                .unwrap();
            let tfhd = children(&out, traf)
                .into_iter()
                .find(|item| item.kind == *b"tfhd")
                .unwrap();
            write_u64(&mut out, tfhd.body_start() + 8, moof.start as u64).unwrap();
        }
        out
    }

    fn mdat_payloads(data: &[u8]) -> Vec<Vec<u8>> {
        top(data)
            .into_iter()
            .filter(|item| item.kind == *b"mdat")
            .map(|item| data[item.body()].to_vec())
            .collect()
    }

    fn tfdt_values(data: &[u8]) -> Vec<u64> {
        let mut out = Vec::new();
        for moof in top(data).into_iter().filter(|item| item.kind == *b"moof") {
            let traf = children(data, moof)
                .into_iter()
                .find(|item| item.kind == *b"traf")
                .unwrap();
            let tfdt = children(data, traf)
                .into_iter()
                .find(|item| item.kind == *b"tfdt")
                .unwrap();
            let body = tfdt.body();
            let full = read_u32(data, body.start).unwrap();
            let ticks = if full >> 24 == 0 {
                u64::from(read_u32(data, body.start + 4).unwrap())
            } else {
                read_u64(data, body.start + 4).unwrap()
            };
            out.push(ticks);
        }
        out
    }

    #[test]
    fn canonicalizes_zero_default_sample_flags_trailer() {
        let mut header = Vec::new();
        header.extend_from_slice(&28_u32.to_be_bytes());
        header.extend_from_slice(b"tfhd");
        header.extend_from_slice(&1_u32.to_be_bytes()); // base-data-offset-present
        header.extend_from_slice(&7_u32.to_be_bytes()); // track id
        header.extend_from_slice(&0_u64.to_be_bytes());
        header.extend_from_slice(&0_u32.to_be_bytes()); // implicit default sample flags

        let tfhd = boxes(&header, 0..header.len()).unwrap()[0];
        let (_, _, _, _, repair_needed) = parse_tfhd(&header, tfhd, 7).unwrap();
        assert!(repair_needed);
        mark_default_sample_flags_present(&mut header, tfhd.body_start()).unwrap();
        assert_ne!(read_u32(&header, tfhd.body_start()).unwrap() & 0x20, 0);
        let repaired = boxes(&header, 0..header.len()).unwrap()[0];
        let (_, _, _, _, repair_needed) = parse_tfhd(&header, repaired, 7).unwrap();
        assert!(!repair_needed);

        write_u32(&mut header, tfhd.body_start(), 1).unwrap();
        *header.last_mut().unwrap() = 1;
        let malformed = boxes(&header, 0..header.len()).unwrap()[0];
        assert!(parse_tfhd(&header, malformed, 7).is_err());
    }

    #[test]
    fn inserts_zero_based_cumulative_tfdt_for_one_and_multiple_moofs() {
        let moofs = top(VIDEO)
            .into_iter()
            .filter(|item| item.kind == *b"moof")
            .collect::<Vec<_>>();
        assert!(moofs.len() >= 2);
        let first_mdat = top(VIDEO)
            .into_iter()
            .find(|item| item.kind == *b"mdat" && item.start > moofs[0].start)
            .unwrap();
        let one_moof_len = first_mdat.end();
        let one_fragment = &VIDEO[..one_moof_len];
        let single_without_tfdt = strip_tfdt(one_fragment);
        let single = normalize_bytes(&single_without_tfdt, TrackKind::Video).unwrap();
        assert_eq!(fmp4::validate(&single, TrackKind::Video), Ok(()));
        assert_eq!(tfdt_values(&single), vec![0]);
        assert_eq!(mdat_payloads(&single), mdat_payloads(&single_without_tfdt));

        let multi_without_tfdt = strip_tfdt(VIDEO);
        let multi = normalize_bytes(&multi_without_tfdt, TrackKind::Video).unwrap();
        assert_eq!(fmp4::validate(&multi, TrackKind::Video), Ok(()));
        let times = tfdt_values(&multi);
        assert_eq!(times.len(), moofs.len());
        assert_eq!(times[0], 0);
        assert!(times.windows(2).all(|pair| pair[1] > pair[0]));
        assert_eq!(mdat_payloads(&multi), mdat_payloads(&multi_without_tfdt));
    }

    #[test]
    fn drops_stale_optional_indexes_before_atomic_import() {
        let without_tfdt = strip_tfdt(VIDEO);
        let boxes = top(&without_tfdt);
        let first_moof = boxes.iter().find(|item| item.kind == *b"moof").unwrap();
        let mut input = without_tfdt.clone();
        let sidx = [16_u32.to_be_bytes().as_slice(), b"sidx", &[0; 8]].concat();
        input.splice(first_moof.start..first_moof.start, sidx);
        let mfra = [12_u32.to_be_bytes().as_slice(), b"mfra", &[0; 4]].concat();
        input.extend_from_slice(&mfra);
        let normalized = normalize_bytes(&input, TrackKind::Video).unwrap();
        assert_eq!(fmp4::validate(&normalized, TrackKind::Video), Ok(()));
        assert!(!top(&normalized)
            .iter()
            .any(|item| item.kind == *b"sidx" || item.kind == *b"mfra"));
        assert_eq!(mdat_payloads(&normalized), mdat_payloads(&input));
    }

    #[test]
    fn repairs_absolute_tfhd_bases_without_changing_sample_payloads() {
        let without_tfdt = strip_tfdt(VIDEO);
        let mf_offsets = explicit_base_mode(&without_tfdt);
        let normalized = normalize_bytes(&mf_offsets, TrackKind::Video).unwrap();
        assert_eq!(fmp4::validate(&normalized, TrackKind::Video), Ok(()));
        assert_eq!(tfdt_values(&normalized).first(), Some(&0));
        assert_eq!(mdat_payloads(&normalized), mdat_payloads(&mf_offsets));
    }
}
