use anyhow::{Context, Result, ensure};

use crate::mp4::atom::{
    Atom, FullAtom, HEADER_LENGTH as ATOM_HEADER_LENGTH, atoms, full_atom, read_u32, read_u64,
    strict_atoms,
};

const TFHD_BASE_DATA_OFFSET: u32 = 0x01;
const TFHD_SAMPLE_DESCRIPTION_INDEX: u32 = 0x02;
const TFHD_DEFAULT_SAMPLE_DURATION: u32 = 0x08;
const TFHD_DEFAULT_SAMPLE_SIZE: u32 = 0x10;
const TFHD_DEFAULT_SAMPLE_FLAGS: u32 = 0x20;
const TRUN_DATA_OFFSET: u32 = 0x0001;
const TRUN_FIRST_SAMPLE_FLAGS: u32 = 0x0004;
const TRUN_SAMPLE_DURATION: u32 = 0x0100;
const TRUN_SAMPLE_SIZE: u32 = 0x0200;
const TRUN_SAMPLE_FLAGS: u32 = 0x0400;
const TRUN_COMPOSITION_OFFSET: u32 = 0x0800;
const SAMPLE_IS_NON_SYNC: u32 = 0x0001_0000;

/// trun states the offset of its samples from the start of the enclosing moof,
/// so the fragment remembers how far the moof reached into the stream.
pub(super) struct Fragment {
    pub(super) runs: Vec<Run>,
    pub(super) media_data_offset: usize,
}

pub(super) struct Run {
    pub(super) track_id: u32,
    pub(super) data_offset: usize,
    pub(super) decode_time: u64,
    pub(super) samples: Vec<SampleEntry>,
}

pub(super) struct SampleEntry {
    pub(super) size: usize,
    pub(super) duration: u64,
    pub(super) composition_offset: i64,
    pub(super) is_sync: bool,
}

pub(super) fn read_fragment(
    payload: &[u8],
    moof_size: usize,
    media_data_length: usize,
) -> Result<Fragment> {
    read_fragment_with(payload, moof_size, media_data_length, false)
}

pub(super) fn read_fragment_strict(
    payload: &[u8],
    moof_size: usize,
    media_data_length: usize,
) -> Result<Fragment> {
    read_fragment_with(payload, moof_size, media_data_length, true)
}

fn read_fragment_with(
    payload: &[u8],
    moof_size: usize,
    media_data_length: usize,
    strict: bool,
) -> Result<Fragment> {
    // Every sample of a supported codec holds at least one byte, so the runs
    // of a fragment hold at most as many samples as its mdat has bytes.
    let mut sample_budget = media_data_length;
    let mut runs = Vec::new();
    let children = child_atoms(payload, strict)?;
    for traf in children.iter().filter(|atom| atom.kind == b"traf") {
        runs.extend(read_track_fragment(
            traf.payload,
            &mut sample_budget,
            strict,
        )?);
    }
    Ok(Fragment {
        runs,
        media_data_offset: moof_size + ATOM_HEADER_LENGTH,
    })
}

fn child_atoms(payload: &[u8], strict: bool) -> Result<Vec<Atom<'_>>> {
    if strict {
        strict_atoms(payload)
    } else {
        Ok(atoms(payload).collect())
    }
}

fn find_full_child<'a>(children: &[Atom<'a>], kind: &str) -> Result<Option<FullAtom<'a>>> {
    children
        .iter()
        .find(|atom| atom.kind == kind.as_bytes())
        .map(|atom| full_atom(atom.payload, kind))
        .transpose()
}

fn read_track_fragment(
    payload: &[u8],
    sample_budget: &mut usize,
    strict: bool,
) -> Result<Vec<Run>> {
    let children = child_atoms(payload, strict)?;
    let header = find_full_child(&children, "tfhd")?.context("traf has no tfhd")?;
    let track_id = read_u32(header.body, 0)?;
    let mut offset = 4;
    ensure!(
        header.flags & TFHD_BASE_DATA_OFFSET == 0,
        "absolute fragment base data offsets are unsupported"
    );
    if header.flags & TFHD_SAMPLE_DESCRIPTION_INDEX != 0 {
        offset += 4;
    }
    let mut field = |flag| optional_u32(header.body, &mut offset, header.flags, flag);
    let defaults = RunDefaults {
        track_id,
        duration: field(TFHD_DEFAULT_SAMPLE_DURATION)?,
        size: field(TFHD_DEFAULT_SAMPLE_SIZE)?,
        flags: field(TFHD_DEFAULT_SAMPLE_FLAGS)?,
    };
    if strict {
        ensure!(
            offset == header.body.len(),
            "tfhd has {} leftover bytes",
            header.body.len().saturating_sub(offset)
        );
    }

    let mut decode_time = match find_full_child(&children, "tfdt")? {
        Some(header) => {
            if strict {
                let expected = if header.is_version_one() { 8 } else { 4 };
                ensure!(
                    header.body.len() == expected,
                    "tfdt has {} bytes instead of {expected}",
                    header.body.len()
                );
            }
            if header.is_version_one() {
                read_u64(header.body, 0)?
            } else {
                read_u32(header.body, 0)? as u64
            }
        }
        None => {
            ensure!(!strict, "traf has no tfdt");
            0
        }
    };

    let mut runs = Vec::new();
    let mut has_sample = false;
    for trun in children.iter().filter(|atom| atom.kind == b"trun") {
        let run = read_run(trun.payload, &defaults, decode_time, sample_budget, strict)?;
        if !run.samples.is_empty() {
            has_sample = true;
        }
        for sample in &run.samples {
            decode_time = decode_time
                .checked_add(sample.duration)
                .context("decode time overflow")?;
        }
        runs.push(run);
    }
    if strict {
        ensure!(has_sample, "traf has no trun with samples");
    }
    Ok(runs)
}

struct RunDefaults {
    track_id: u32,
    duration: Option<u32>,
    size: Option<u32>,
    flags: Option<u32>,
}

fn read_run(
    payload: &[u8],
    defaults: &RunDefaults,
    decode_time: u64,
    sample_budget: &mut usize,
    strict: bool,
) -> Result<Run> {
    let header = full_atom(payload, "trun")?;
    let sample_count = read_u32(header.body, 0)? as usize;
    *sample_budget = sample_budget
        .checked_sub(sample_count)
        .context("trun lists more samples than its mdat has bytes")?;
    let mut offset = 4;
    let mut field = |flag| optional_u32(header.body, &mut offset, header.flags, flag);
    let data_offset = field(TRUN_DATA_OFFSET)?;
    let first_sample_flags = field(TRUN_FIRST_SAMPLE_FLAGS)?;

    let mut samples = Vec::new();
    for index in 0..sample_count {
        let duration = field(TRUN_SAMPLE_DURATION)?
            .or(defaults.duration)
            .unwrap_or(0);
        let size = field(TRUN_SAMPLE_SIZE)?
            .or(defaults.size)
            .context("trun states no sample size")?;
        let flags = field(TRUN_SAMPLE_FLAGS)?
            .or_else(|| (index == 0).then_some(first_sample_flags).flatten())
            .or(defaults.flags)
            .unwrap_or(0);
        let composition_offset = field(TRUN_COMPOSITION_OFFSET)?.map_or(0, |value| {
            if header.is_version_one() {
                value as i32 as i64
            } else {
                value as i64
            }
        });
        samples.push(SampleEntry {
            size: size as usize,
            duration: duration as u64,
            composition_offset,
            is_sync: flags & SAMPLE_IS_NON_SYNC == 0,
        });
    }
    if strict {
        ensure!(
            offset == header.body.len(),
            "trun has {} leftover bytes",
            header.body.len().saturating_sub(offset)
        );
    }

    Ok(Run {
        track_id: defaults.track_id,
        data_offset: usize::try_from(data_offset.context("trun has no data offset")? as i32)
            .context("negative trun data offsets are unsupported")?,
        decode_time,
        samples,
    })
}

fn optional_u32(body: &[u8], offset: &mut usize, flags: u32, wanted: u32) -> Result<Option<u32>> {
    if flags & wanted == 0 {
        return Ok(None);
    }
    let value = read_u32(body, *offset)?;
    *offset += 4;
    Ok(Some(value))
}
