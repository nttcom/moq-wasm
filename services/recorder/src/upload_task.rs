use std::{
    io::{Read, Seek, SeekFrom},
    path::{Path as LocalPath, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use mediapack::mp4::{AtomHeader, ProgressiveMp4, ProgressivePlan, parse_atom_header};
use object_store::{ObjectStore, buffered::BufWriter, path::Path};
use telemetry_otlp::{Dependency, Outcome, count_dependency_call, counted_dependency_call};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::mpsc,
    task::JoinHandle,
};

const SKIP_GAP_LIMIT: u64 = 64 * 1024;

pub(crate) enum UploadFormat {
    FragmentedMp4,
    ProgressiveMp4,
}

/// Objects carry no attributes, since a `file://` store cannot hold them.
pub(crate) struct Upload {
    pub(crate) path: PathBuf,
    pub(crate) key: Path,
    pub(crate) format: UploadFormat,
}

pub(crate) struct UploadTask {
    handle: JoinHandle<Vec<Upload>>,
    upload_sender: Option<mpsc::UnboundedSender<Upload>>,
    /// The recording the uploads belong to, for the logs; a single
    /// `recorder record` has none.
    recording_id: Option<Arc<str>>,
}

impl UploadTask {
    pub(crate) fn run(store: Arc<dyn ObjectStore>, recording_id: Option<&str>) -> Self {
        let (upload_sender, mut upload_receiver) = mpsc::unbounded_channel::<Upload>();
        let recording_id: Option<Arc<str>> = recording_id.map(Into::into);
        let task_recording_id = recording_id.clone();
        let handle = tokio::spawn(async move {
            let recording_id = task_recording_id.as_deref();
            let mut failed = Vec::new();
            while let Some(upload) = upload_receiver.recv().await {
                if let Err(error) = try_upload(&store, &upload, recording_id).await {
                    failed.push((upload, error));
                }
            }
            let mut retry = failed.into_iter();
            let mut still_failed = Vec::new();
            while let Some((upload, _)) = retry.next() {
                if let Err(error) = try_upload(&store, &upload, recording_id).await {
                    still_failed.push((upload, error));
                    still_failed.extend(retry);
                    break;
                }
            }
            still_failed
                .into_iter()
                .map(|(upload, error)| {
                    count_failed_upload(&error);
                    upload
                })
                .collect()
        });
        Self {
            handle,
            upload_sender: Some(upload_sender),
            recording_id,
        }
    }

    pub(crate) fn queue(&self) -> UploadQueue {
        let Some(sender) = &self.upload_sender else {
            unreachable!("only `finish` clears the sender, and it consumes the task");
        };
        UploadQueue {
            sender: sender.downgrade(),
            recording_id: self.recording_id.clone(),
        }
    }

    pub(crate) async fn finish(mut self) -> Vec<Upload> {
        self.upload_sender = None;
        let recording_id = self.recording_id.as_deref();
        (&mut self.handle).await.unwrap_or_else(|error| {
            tracing::error!(recording_id, %error, "upload task failed");
            Vec::new()
        })
    }
}

#[derive(Clone)]
pub(crate) struct UploadQueue {
    sender: mpsc::WeakUnboundedSender<Upload>,
    recording_id: Option<Arc<str>>,
}

impl UploadQueue {
    pub(crate) fn upload(&self, upload: Upload) {
        let queued = match self.sender.upgrade() {
            Some(sender) => sender.send(upload).map_err(|error| error.0),
            None => Err(upload),
        };
        if let Err(upload) = queued {
            tracing::error!(
                recording_id = self.recording_id.as_deref(),
                file_path = %upload.path.display(),
                "upload task gone; the file stays on disk"
            );
        }
    }
}

/// Writes one recording object and counts it by how the store answered.
pub(crate) async fn counted_store_call<T>(
    write: impl Future<Output = object_store::Result<T>>,
) -> object_store::Result<T> {
    counted_dependency_call(Dependency::ObjectStore, write, |written| {
        written.as_ref().err().map_or(Outcome::Ok, store_outcome)
    })
    .await
}

/// Counts a file that was not uploaded, unless it failed short of the store,
/// such as on reading the local file.
fn count_failed_upload(error: &anyhow::Error) {
    let store_error = error.chain().find_map(|cause| {
        let cause = match cause.downcast_ref::<std::io::Error>() {
            Some(error) => error.get_ref()? as &(dyn std::error::Error + 'static),
            None => cause,
        };
        cause.downcast_ref::<object_store::Error>()
    });
    if let Some(error) = store_error {
        count_dependency_call(Dependency::ObjectStore, store_outcome(error));
    }
}

fn store_outcome(error: &object_store::Error) -> Outcome {
    match error {
        object_store::Error::PermissionDenied { .. }
        | object_store::Error::Unauthenticated { .. } => Outcome::Refused,
        _ => Outcome::Error,
    }
}

/// Uploads the file and deletes it, logging a failure.
async fn try_upload(
    store: &Arc<dyn ObjectStore>,
    upload: &Upload,
    recording_id: Option<&str>,
) -> Result<()> {
    upload_file(store, upload)
        .await
        .inspect(|()| tracing::info!(object_key = %upload.key, "uploaded"))
        .inspect_err(|error| {
            tracing::error!(
                recording_id,
                file_path = %upload.path.display(),
                object_key = %upload.key,
                error = format!("{error:#}"),
                "upload failed; the file stays on disk"
            );
        })
}

async fn upload_file(store: &Arc<dyn ObjectStore>, upload: &Upload) -> Result<()> {
    let plan = match upload.format {
        UploadFormat::ProgressiveMp4 => None,
        UploadFormat::FragmentedMp4 => {
            let path = upload.path.clone();
            match tokio::task::spawn_blocking(move || scan_fragmented_mp4(&path)).await? {
                Ok(plan) => Some(plan),
                Err(error) => {
                    tracing::warn!(
                        file_path = %upload.path.display(),
                        error = format!("{error:#}"),
                        "cannot convert the recording to progressive MP4; uploading it unchanged"
                    );
                    None
                }
            }
        }
    };
    let mut file = tokio::fs::File::open(&upload.path)
        .await
        .with_context(|| format!("cannot open {}", upload.path.display()))?;
    let mut writer = BufWriter::new(Arc::clone(store), upload.key.clone());
    let written: std::io::Result<()> = async {
        if let Some(plan) = plan {
            write_progressive(&mut writer, &mut file, &plan).await?;
        } else {
            tokio::io::copy(&mut file, &mut writer).await?;
        }
        Ok(())
    }
    .await;
    if let Err(error) = written {
        if let Err(abort) = writer.abort().await {
            tracing::warn!(object_key = %upload.key, error = %abort, "cannot abort the partial upload");
        }
        return Err(error).with_context(|| format!("cannot upload {}", upload.key));
    }
    writer
        .shutdown()
        .await
        .with_context(|| format!("cannot upload {}", upload.key))?;
    count_dependency_call(Dependency::ObjectStore, Outcome::Ok);
    tokio::fs::remove_file(&upload.path)
        .await
        .with_context(|| format!("uploaded, but cannot delete {}", upload.path.display()))
}

pub(crate) fn scan_fragmented_mp4(path: &LocalPath) -> Result<ProgressivePlan> {
    let mut file =
        std::fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let file_len = file.metadata()?.len();
    let mut offset = 0_u64;

    let ftyp = read_atom_header(&mut file, offset, file_len)?;
    ensure!(
        ftyp.kind == *b"ftyp",
        "expected ftyp, found {}",
        ftyp.kind.escape_ascii()
    );
    offset = atom_end(offset, ftyp)?;
    let moov_header = read_atom_header(&mut file, offset, file_len)?;
    ensure!(
        moov_header.kind == *b"moov",
        "expected moov, found {}",
        moov_header.kind.escape_ascii()
    );
    let moov = read_atom_bytes(&mut file, offset, moov_header.size)?;
    let mut builder = ProgressiveMp4::new(&moov)?;
    offset = atom_end(offset, moov_header)?;

    while offset < file_len {
        let moof_header = read_atom_header(&mut file, offset, file_len)?;
        ensure!(
            moof_header.kind == *b"moof",
            "expected moof at offset {offset}, found {}",
            moof_header.kind.escape_ascii()
        );
        let moof_end = atom_end(offset, moof_header)?;
        let moof = read_atom_bytes(&mut file, offset, moof_header.size)?;
        ensure!(moof_end < file_len, "moof at offset {offset} has no mdat");
        let mdat_header = read_atom_header(&mut file, moof_end, file_len)?;
        ensure!(
            mdat_header.kind == *b"mdat",
            "expected mdat after moof at offset {moof_end}, found {}",
            mdat_header.kind.escape_ascii()
        );
        ensure!(
            mdat_header.header_length == 8,
            "mdat at offset {moof_end} has an extended size header"
        );
        let mdat_end = atom_end(moof_end, mdat_header)?;
        builder.push_fragment(&moof, offset, mdat_header.size)?;
        offset = mdat_end;
    }
    builder.finish()
}

fn atom_end(offset: u64, header: AtomHeader) -> Result<u64> {
    offset
        .checked_add(header.size)
        .context("atom offset overflow")
}

fn read_atom_header(file: &mut std::fs::File, offset: u64, file_len: u64) -> Result<AtomHeader> {
    let remaining = file_len
        .checked_sub(offset)
        .context("atom offset passes the file end")?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = [0_u8; 16];
    let read = remaining.min(16) as usize;
    file.read_exact(&mut bytes[..read])?;
    let header = parse_atom_header(&bytes[..read], remaining)?;
    ensure!(
        bytes[..4] != [0; 4],
        "atom {} has invalid size 0",
        header.kind.escape_ascii()
    );
    Ok(header)
}

fn read_atom_bytes(file: &mut std::fs::File, offset: u64, size: u64) -> Result<Vec<u8>> {
    let size = usize::try_from(size).context("atom size does not fit in memory")?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![0; size];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub(crate) async fn write_progressive<R, W>(
    writer: &mut W,
    reader: &mut R,
    plan: &ProgressivePlan,
) -> std::io::Result<()>
where
    R: tokio::io::AsyncRead + tokio::io::AsyncSeek + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    writer.write_all(&plan.header).await?;
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut position = 0_u64;
    for range in &plan.ranges {
        let gap = range.start.saturating_sub(position);
        if range.start < position || gap > SKIP_GAP_LIMIT {
            reader.seek(SeekFrom::Start(range.start)).await?;
            position = range.start;
        }
        while position < range.start {
            let want = (range.start - position).min(buffer.len() as u64) as usize;
            reader.read_exact(&mut buffer[..want]).await?;
            position += want as u64;
        }
        let mut remaining = range.end - range.start;
        while remaining > 0 {
            let want = remaining.min(buffer.len() as u64) as usize;
            reader.read_exact(&mut buffer[..want]).await?;
            writer.write_all(&buffer[..want]).await?;
            remaining -= want as u64;
            position += want as u64;
        }
    }
    Ok(())
}

impl Drop for UploadTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::{
        ops::Range,
        pin::Pin,
        sync::{
            OnceLock,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Context, Poll},
        time::Duration,
    };

    use object_store::{ObjectStoreExt, local::LocalFileSystem, memory::InMemory};
    use proptest::{collection::vec, prelude::*, sample::Index};
    use telemetry_otlp::testing::take_dependency_calls;
    use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};

    use super::*;
    use crate::test_support::{
        ErrorLogs, FailingStore, assert_events_equivalent, demux, fixture_fmp4_bytes, scratch_dir,
        write_fixture_fmp4,
    };

    fn fixture_fmp4() -> &'static [u8] {
        static FIXTURE: OnceLock<Vec<u8>> = OnceLock::new();
        FIXTURE.get_or_init(fixture_fmp4_bytes)
    }

    fn top_level_kinds(file: &[u8]) -> Vec<[u8; 4]> {
        let mut kinds = Vec::new();
        let mut offset = 0;
        while offset < file.len() {
            let header = parse_atom_header(&file[offset..], (file.len() - offset) as u64).unwrap();
            kinds.push(header.kind);
            offset += header.size as usize;
        }
        kinds
    }

    #[derive(Debug, Clone)]
    struct TopAtom {
        start: usize,
        end: usize,
        header_len: usize,
        kind: [u8; 4],
    }

    fn parse_top_atoms(bytes: &[u8]) -> Vec<TopAtom> {
        let mut atoms = Vec::new();
        let mut offset = 0_usize;
        while offset < bytes.len() {
            let Ok(header) = parse_atom_header(&bytes[offset..], (bytes.len() - offset) as u64)
            else {
                break;
            };
            let Ok(size) = usize::try_from(header.size) else {
                break;
            };
            let Some(end) = offset.checked_add(size) else {
                break;
            };
            if end > bytes.len() {
                break;
            }
            atoms.push(TopAtom {
                start: offset,
                end,
                header_len: header.header_length as usize,
                kind: header.kind,
            });
            offset = end;
        }
        atoms
    }

    fn box_offsets(bytes: &[u8], kind: &[u8; 4]) -> Vec<usize> {
        fn walk(data: &[u8], base: usize, kind: &[u8; 4], found: &mut Vec<usize>) {
            let mut offset = 0_usize;
            while offset < data.len() {
                let Ok(header) = parse_atom_header(&data[offset..], (data.len() - offset) as u64)
                else {
                    break;
                };
                let Ok(size) = usize::try_from(header.size) else {
                    break;
                };
                let Some(end) = offset.checked_add(size) else {
                    break;
                };
                if end > data.len() {
                    break;
                }
                if header.kind == *kind {
                    found.push(base + offset);
                }
                if matches!(
                    &header.kind,
                    b"moov"
                        | b"trak"
                        | b"mdia"
                        | b"minf"
                        | b"stbl"
                        | b"moof"
                        | b"traf"
                        | b"edts"
                        | b"mvex"
                ) {
                    let payload_start = offset + header.header_length as usize;
                    walk(&data[payload_start..end], base + payload_start, kind, found);
                }
                offset = end;
            }
        }
        let mut found = Vec::new();
        walk(bytes, 0, kind, &mut found);
        found
    }

    fn payload_ranges(bytes: &[u8]) -> Vec<Range<usize>> {
        parse_top_atoms(bytes)
            .into_iter()
            .filter(|atom| atom.kind == *b"mdat")
            .map(|atom| atom.start + atom.header_len..atom.end)
            .collect()
    }

    fn mutable_ranges(bytes: &[u8]) -> Vec<Range<usize>> {
        let payloads = payload_ranges(bytes);
        let mut ranges = Vec::new();
        let mut cursor = 0_usize;
        for payload in payloads {
            if cursor < payload.start {
                ranges.push(cursor..payload.start);
            }
            cursor = cursor.max(payload.end);
        }
        if cursor < bytes.len() {
            ranges.push(cursor..bytes.len());
        }
        ranges
    }

    fn pick_in_ranges(ranges: &[Range<usize>], index: &Index) -> Option<usize> {
        let total: usize = ranges.iter().map(Range::len).sum();
        if total == 0 {
            return None;
        }
        let mut offset = index.index(total);
        for range in ranges {
            if offset < range.len() {
                return Some(range.start + offset);
            }
            offset -= range.len();
        }
        None
    }

    fn pick_word(ranges: &[Range<usize>], index: &Index, width: usize) -> Option<usize> {
        let mut spans = Vec::new();
        let mut total = 0_usize;
        for range in ranges {
            let first = (range.start + 3) & !3;
            if range.end >= first.saturating_add(width) {
                let count = (range.end - first - width) / 4 + 1;
                spans.push((first, count));
                total += count;
            }
        }
        if total == 0 {
            return None;
        }
        let mut offset = index.index(total);
        for (first, count) in spans {
            if offset < count {
                return Some(first + offset * 4);
            }
            offset -= count;
        }
        None
    }

    fn pick_span(ranges: &[Range<usize>], index: &Index, len: usize) -> Option<Range<usize>> {
        let mut spans = Vec::new();
        let mut total = 0_usize;
        for range in ranges {
            if range.len() >= len {
                let count = range.len() - len + 1;
                spans.push((range.start, count));
                total += count;
            }
        }
        if total == 0 {
            return None;
        }
        let mut offset = index.index(total);
        for (start, count) in spans {
            if offset < count {
                return Some(start + offset..start + offset + len);
            }
            offset -= count;
        }
        None
    }

    fn pick_indexed<T: Clone>(items: &[T], index: &Index) -> Option<T> {
        if items.is_empty() {
            None
        } else {
            Some(items[index.index(items.len())].clone())
        }
    }

    fn fragment_ranges(bytes: &[u8]) -> Vec<Range<usize>> {
        parse_top_atoms(bytes)
            .windows(2)
            .filter(|pair| pair[0].kind == *b"moof" && pair[1].kind == *b"mdat")
            .map(|pair| pair[0].start..pair[1].end)
            .collect()
    }

    #[derive(Debug, Clone)]
    enum Mutation {
        Byte(Index, u8),
        Word(Index, u32),
        Eight(Index, i64),
        Insert(Index, Vec<u8>),
        Delete(Index, usize),
        Duplicate(Index, usize),
        DuplicateFragment(Index),
        RemoveFragment(Index),
        DuplicateAtom(Index),
        RemoveAtom(Index),
        Concatenate,
    }

    fn mutation() -> impl Strategy<Value = Mutation> {
        let word = prop_oneof![
            Just(0u32),
            Just(1),
            Just(2),
            Just(0x7fff_ffff),
            Just(0x8000_0000),
            Just(u32::MAX - 1),
            Just(u32::MAX),
            any::<u32>(),
            Just(u32::from_be_bytes(*b"moov")),
            Just(u32::from_be_bytes(*b"moof")),
            Just(u32::from_be_bytes(*b"mdat")),
            Just(u32::from_be_bytes(*b"ftyp")),
            Just(u32::from_be_bytes(*b"traf")),
            Just(u32::from_be_bytes(*b"trun")),
            Just(u32::from_be_bytes(*b"tfdt")),
            Just(u32::from_be_bytes(*b"tfhd")),
            Just(u32::from_be_bytes(*b"free")),
        ];
        let eight = prop_oneof![
            Just(i64::MIN),
            Just(i64::MAX),
            Just(-1),
            Just(0),
            any::<i64>(),
        ];
        prop_oneof![
            (
                any::<Index>(),
                prop_oneof![Just(0u8), Just(0x7f), Just(0x80), Just(0xff), any::<u8>()]
            )
                .prop_map(|(index, value)| Mutation::Byte(index, value)),
            (any::<Index>(), word).prop_map(|(index, value)| Mutation::Word(index, value)),
            (any::<Index>(), eight).prop_map(|(index, value)| Mutation::Eight(index, value)),
            (any::<Index>(), vec(any::<u8>(), 1..=8))
                .prop_map(|(index, bytes)| Mutation::Insert(index, bytes)),
            (any::<Index>(), 1..=16_usize).prop_map(|(index, len)| Mutation::Delete(index, len)),
            (any::<Index>(), 1..=16_usize).prop_map(|(index, len)| Mutation::Duplicate(index, len)),
            any::<Index>().prop_map(Mutation::DuplicateFragment),
            any::<Index>().prop_map(Mutation::RemoveFragment),
            any::<Index>().prop_map(Mutation::DuplicateAtom),
            any::<Index>().prop_map(Mutation::RemoveAtom),
            Just(Mutation::Concatenate),
        ]
    }

    fn apply_mutation(bytes: &mut Vec<u8>, mutation: &Mutation) {
        match mutation {
            Mutation::Byte(index, value) => {
                let ranges = mutable_ranges(bytes);
                if let Some(position) = pick_in_ranges(&ranges, index) {
                    bytes[position] = *value;
                }
            }
            Mutation::Word(index, value) => {
                let ranges = mutable_ranges(bytes);
                if let Some(position) = pick_word(&ranges, index, 4) {
                    bytes[position..position + 4].copy_from_slice(&value.to_be_bytes());
                }
            }
            Mutation::Eight(index, value) => {
                let ranges = mutable_ranges(bytes);
                if let Some(position) = pick_word(&ranges, index, 8) {
                    bytes[position..position + 8].copy_from_slice(&value.to_be_bytes());
                }
            }
            Mutation::Insert(index, value) => {
                let ranges = mutable_ranges(bytes);
                if let Some(position) = pick_in_ranges(&ranges, index) {
                    bytes.splice(position..position, value.iter().copied());
                }
            }
            Mutation::Delete(index, len) => {
                let ranges = mutable_ranges(bytes);
                if let Some(span) = pick_span(&ranges, index, *len) {
                    bytes.drain(span);
                }
            }
            Mutation::Duplicate(index, len) => {
                let ranges = mutable_ranges(bytes);
                if let Some(span) = pick_span(&ranges, index, *len) {
                    let copy = bytes[span.clone()].to_vec();
                    bytes.splice(span.end..span.end, copy);
                }
            }
            Mutation::DuplicateFragment(index) => {
                let ranges = fragment_ranges(bytes);
                if let Some(range) = pick_indexed(&ranges, index) {
                    let copy = bytes[range.clone()].to_vec();
                    bytes.splice(range.end..range.end, copy);
                }
            }
            Mutation::RemoveFragment(index) => {
                let ranges = fragment_ranges(bytes);
                if let Some(range) = pick_indexed(&ranges, index) {
                    bytes.drain(range);
                }
            }
            Mutation::DuplicateAtom(index) => {
                let ranges: Vec<_> = parse_top_atoms(bytes)
                    .into_iter()
                    .map(|atom| atom.start..atom.end)
                    .collect();
                if let Some(range) = pick_indexed(&ranges, index) {
                    let copy = bytes[range.clone()].to_vec();
                    bytes.splice(range.end..range.end, copy);
                }
            }
            Mutation::RemoveAtom(index) => {
                let ranges: Vec<_> = parse_top_atoms(bytes)
                    .into_iter()
                    .map(|atom| atom.start..atom.end)
                    .collect();
                if let Some(range) = pick_indexed(&ranges, index) {
                    bytes.drain(range);
                }
            }
            Mutation::Concatenate => {
                let copy = bytes.clone();
                bytes.extend_from_slice(&copy);
            }
        }
    }

    fn mutate_fixture(mutations: &[Mutation]) -> Vec<u8> {
        let mut bytes = fixture_fmp4().to_vec();
        for mutation in mutations {
            apply_mutation(&mut bytes, mutation);
        }
        bytes
    }

    fn mdat_payloads(bytes: &[u8]) -> Vec<u8> {
        let mut payloads = Vec::new();
        for atom in parse_top_atoms(bytes) {
            if atom.kind == *b"mdat" {
                payloads.extend_from_slice(&bytes[atom.start + atom.header_len..atom.end]);
            }
        }
        payloads
    }

    fn demux_events(data: &[u8]) -> Result<Vec<mediapack::MediaEvent>, String> {
        let mut demuxer = mediapack::mp4::Demuxer::new();
        let mut events = demuxer.push(data).map_err(|error| error.to_string())?;
        events.extend(demuxer.finish().map_err(|error| error.to_string())?);
        Ok(events)
    }

    fn runtime() -> &'static tokio::runtime::Runtime {
        static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
        RUNTIME.get_or_init(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        })
    }

    async fn upload_fragmented(name: &str, bytes: &[u8]) -> (Vec<u8>, bool) {
        let dir = scratch_dir();
        let path = dir.join(name);
        tokio::fs::write(&path, bytes).await.unwrap();
        let store = Arc::new(InMemory::new());
        let task = UploadTask::run(store.clone(), None);
        let key = Path::from("recordings/anon/live/1700000000000-1.mp4");
        task.queue().upload(Upload {
            path: path.clone(),
            key: key.clone(),
            format: UploadFormat::FragmentedMp4,
        });
        let failed = task.finish().await;
        assert!(failed.is_empty());
        let uploaded = store
            .get(&key)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .to_vec();
        let exists = path.exists();
        tokio::fs::remove_dir_all(&dir).await.unwrap();
        (uploaded, exists)
    }

    fn scan_error(bytes: &[u8]) -> String {
        let dir = scratch_dir();
        let path = dir.join("rec.mp4");
        std::fs::write(&path, bytes).unwrap();
        let error = scan_fragmented_mp4(&path).unwrap_err().to_string();
        std::fs::remove_dir_all(&dir).unwrap();
        error
    }

    #[tokio::test]
    async fn keeps_uploading_after_a_failed_upload_completion() {
        // Arrange
        let dir = scratch_dir();
        let failed_path = dir.join("rec-1.mp4");
        let next_path = dir.join("rec-2.mp4");
        tokio::fs::write(&failed_path, b"first").await.unwrap();
        tokio::fs::write(&next_path, b"second").await.unwrap();
        let failed_key = Path::from("recordings/anon/live/1.mp4");
        let next_key = Path::from("recordings/anon/live/2.mp4");
        let store = Arc::new(FailingStore::new(failed_key.clone(), usize::MAX));
        let task = UploadTask::run(store.clone(), None);
        let queue = task.queue();

        // Act
        queue.upload(Upload {
            path: failed_path.clone(),
            key: failed_key,
            format: UploadFormat::ProgressiveMp4,
        });
        queue.upload(Upload {
            path: next_path.clone(),
            key: next_key.clone(),
            format: UploadFormat::ProgressiveMp4,
        });
        let failed = task.finish().await;

        // Assert: the failed upload is reported, the next one succeeds
        assert_eq!(
            failed
                .iter()
                .map(|upload| upload.path.clone())
                .collect::<Vec<_>>(),
            vec![failed_path.clone()]
        );
        assert!(failed_path.exists());
        assert!(!next_path.exists());
        let uploaded = store.get(&next_key).await.unwrap().bytes().await.unwrap();
        assert_eq!(&uploaded[..], b"second");
        tokio::fs::remove_dir_all(&dir).await.unwrap();
    }

    #[tokio::test]
    async fn retries_a_failed_upload_once_at_the_end() {
        // Arrange: the first upload attempt fails, the next one succeeds
        let dir = scratch_dir();
        let path = dir.join("rec-1.mp4");
        tokio::fs::write(&path, b"content").await.unwrap();
        let key = Path::from("recordings/anon/live/1.mp4");
        let store = Arc::new(FailingStore::new(key.clone(), 1));
        let task = UploadTask::run(store.clone(), None);

        // Act
        task.queue().upload(Upload {
            path: path.clone(),
            key: key.clone(),
            format: UploadFormat::ProgressiveMp4,
        });
        let failed = task.finish().await;

        // Assert: the file was retried, uploaded, and deleted
        let uploaded = store.get(&key).await.unwrap().bytes().await.unwrap();
        let puts = store.puts();
        let exists = path.exists();
        tokio::fs::remove_dir_all(&dir).await.unwrap();
        assert!(failed.is_empty());
        assert_eq!(&uploaded[..], b"content");
        assert_eq!(puts, 2);
        assert!(!exists);
    }

    #[tokio::test]
    async fn retry_stops_at_the_first_file_that_fails_again() {
        // Arrange: two uploads fail and the store stays unreachable
        let dir = scratch_dir();
        let first = dir.join("rec-1.mp4");
        let second = dir.join("rec-2.mp4");
        tokio::fs::write(&first, b"first").await.unwrap();
        tokio::fs::write(&second, b"second").await.unwrap();
        let store = Arc::new(FailingStore::new(
            Path::from("recordings/anon/live"),
            usize::MAX,
        ));
        let task = UploadTask::run(store.clone(), None);

        // Act
        task.queue().upload(Upload {
            path: first.clone(),
            key: Path::from("recordings/anon/live/1.mp4"),
            format: UploadFormat::ProgressiveMp4,
        });
        task.queue().upload(Upload {
            path: second.clone(),
            key: Path::from("recordings/anon/live/2.mp4"),
            format: UploadFormat::ProgressiveMp4,
        });
        let failed = task.finish().await;

        // Assert: both are reported and the second file was not retried
        let puts = store.puts();
        tokio::fs::remove_dir_all(&dir).await.unwrap();
        assert_eq!(
            failed
                .iter()
                .map(|upload| upload.path.clone())
                .collect::<Vec<_>>(),
            vec![first, second]
        );
        assert_eq!(puts, 3);
    }

    #[tokio::test]
    async fn a_file_that_cannot_be_read_is_not_counted_against_the_store() {
        // Arrange: a directory, which opens but cannot be read, and a missing file
        let dir = scratch_dir();
        let task = UploadTask::run(Arc::new(InMemory::new()), None);
        for (path, name) in [(dir.clone(), "a.mp4"), (dir.join("missing.mp4"), "b.mp4")] {
            task.queue().upload(Upload {
                path,
                key: Path::from("recordings/anon/live").join(name),
                format: UploadFormat::ProgressiveMp4,
            });
        }
        take_dependency_calls();

        // Act
        let failed = task.finish().await;

        // Assert
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(failed.len(), 2);
        assert_eq!(take_dependency_calls(), []);
    }

    #[tokio::test]
    async fn each_file_is_counted_once_by_its_final_result() {
        // Arrange: one file that succeeds on its retry and two that never do
        let dir = scratch_dir();
        let retried = Path::from("recordings/anon/live/1.mp4");
        let store = Arc::new(FailingStore::new(retried.clone(), 1));
        let broken = Arc::new(FailingStore::new(
            Path::from("recordings/anon/live"),
            usize::MAX,
        ));
        let queue = |task: &UploadTask, name: &str, key: &Path| {
            let path = dir.join(name);
            std::fs::write(&path, b"content").unwrap();
            task.queue().upload(Upload {
                path,
                key: key.clone(),
                format: UploadFormat::ProgressiveMp4,
            });
        };
        take_dependency_calls();

        // Act
        let task = UploadTask::run(store, None);
        queue(&task, "a.mp4", &retried);
        task.finish().await;
        let after_a_retry = take_dependency_calls();
        let task = UploadTask::run(broken, None);
        queue(&task, "b.mp4", &retried);
        queue(&task, "c.mp4", &Path::from("recordings/anon/live/2.mp4"));
        task.finish().await;
        let after_two_failures = take_dependency_calls();

        // Assert
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(after_a_retry, [(Dependency::ObjectStore, Outcome::Ok)]);
        assert_eq!(
            after_two_failures,
            [(Dependency::ObjectStore, Outcome::Error); 2]
        );
    }

    #[test]
    fn a_store_that_denies_an_upload_refused_it() {
        // Arrange
        let denied = object_store::Error::PermissionDenied {
            path: "recordings/anon/live/1.mp4".to_string(),
            source: "403".into(),
        };

        // Act / Assert
        assert_eq!(store_outcome(&denied), Outcome::Refused);
    }

    #[tokio::test]
    async fn uploads_a_closed_file_and_deletes_it() {
        // Arrange
        let dir = scratch_dir();
        let path = dir.join("rec-1.mp4");
        tokio::fs::write(&path, b"fragmented mp4").await.unwrap();
        let store = Arc::new(InMemory::new());
        let task = UploadTask::run(store.clone(), None);
        let key = Path::from("recordings/anon/live/1700000000000-1.mp4");

        // Act
        task.queue().upload(Upload {
            path: path.clone(),
            key: key.clone(),
            format: UploadFormat::ProgressiveMp4,
        });
        let failed = task.finish().await;

        // Assert
        assert!(failed.is_empty());
        let object = store.get(&key).await.unwrap();
        assert_eq!(&object.bytes().await.unwrap()[..], b"fragmented mp4");
        assert!(!path.exists());
        tokio::fs::remove_dir_all(&dir).await.unwrap();
    }

    #[tokio::test]
    async fn uploads_a_fragmented_recording_as_progressive_mp4() {
        // Arrange
        let dir = scratch_dir();
        let path = dir.join("rec-1.mp4");
        write_fixture_fmp4(&path);
        let source = std::fs::read(&path).unwrap();
        let expected_events = demux(&source);
        let store = Arc::new(InMemory::new());
        let task = UploadTask::run(store.clone(), None);
        let key = Path::from("recordings/anon/live/1700000000000-1.mp4");

        // Act
        task.queue().upload(Upload {
            path: path.clone(),
            key: key.clone(),
            format: UploadFormat::FragmentedMp4,
        });
        let failed = task.finish().await;

        // Assert
        assert!(failed.is_empty());
        assert!(!path.exists());
        let uploaded = store.get(&key).await.unwrap().bytes().await.unwrap();
        assert_eq!(
            &top_level_kinds(&uploaded)[..3],
            &[*b"ftyp", *b"moov", *b"mdat"]
        );
        assert_events_equivalent(&expected_events, &demux(&uploaded));
        tokio::fs::remove_dir_all(&dir).await.unwrap();
    }

    #[tokio::test]
    async fn uploads_structurally_invalid_fragmented_files_unchanged() {
        // Arrange: one case for each rejected shape the review reproduced
        let complete = fixture_fmp4();
        let atoms = parse_top_atoms(complete);
        let moofs: Vec<&TopAtom> = atoms.iter().filter(|atom| atom.kind == *b"moof").collect();
        let mdats: Vec<&TopAtom> = atoms.iter().filter(|atom| atom.kind == *b"mdat").collect();
        assert!(moofs.len() >= 3 && mdats.len() >= 3);
        let truns = box_offsets(complete, b"trun");
        assert!(truns.len() >= 2);

        let mut second_mdat_zero = complete.to_vec();
        second_mdat_zero[mdats[1].start..mdats[1].start + 4].copy_from_slice(&0u32.to_be_bytes());

        let mut second_moof_type = complete.to_vec();
        second_moof_type[moofs[1].start + 4..moofs[1].start + 8].copy_from_slice(b"junk");

        let mut second_trun_size = complete.to_vec();
        second_trun_size[truns[1]..truns[1] + 4].copy_from_slice(&4u32.to_be_bytes());

        let mut second_trun_zero = complete.to_vec();
        second_trun_zero[truns[1]..truns[1] + 4].copy_from_slice(&0u32.to_be_bytes());

        let mut second_traf_zero = complete.to_vec();
        let second_traf = box_offsets(complete, b"traf")[1];
        second_traf_zero[second_traf..second_traf + 4].copy_from_slice(&0u32.to_be_bytes());

        let mut moov_swallows_fragment = complete.to_vec();
        let moov = atoms.iter().find(|atom| atom.kind == *b"moov").unwrap();
        let swallowing = u32::try_from(moofs[1].start - moov.start).unwrap();
        moov_swallows_fragment[moov.start..moov.start + 4]
            .copy_from_slice(&swallowing.to_be_bytes());

        let mut concatenated = complete.to_vec();
        concatenated.extend_from_slice(complete);

        let mut last_mdat_too_large = complete.to_vec();
        let last_mdat = mdats.last().unwrap();
        let mdat_size = u32::from_be_bytes(
            complete[last_mdat.start..last_mdat.start + 4]
                .try_into()
                .unwrap(),
        );
        last_mdat_too_large[last_mdat.start..last_mdat.start + 4]
            .copy_from_slice(&(mdat_size + 1).to_be_bytes());

        let mut last_moof_oversized = complete.to_vec();
        let last_moof = moofs.last().unwrap();
        let oversized = u32::try_from(complete.len() - last_moof.start + 1).unwrap();
        last_moof_oversized[last_moof.start..last_moof.start + 4]
            .copy_from_slice(&oversized.to_be_bytes());

        let missing_tfdt = {
            let tfdt = *box_offsets(complete, b"tfdt").last().unwrap();
            let tfdt_size = parse_atom_header(&complete[tfdt..], (complete.len() - tfdt) as u64)
                .unwrap()
                .size as usize;
            let traf = *box_offsets(complete, b"traf").last().unwrap();
            let trun = *truns.last().unwrap();
            let mut bytes = complete.to_vec();
            let traf_size = u32::from_be_bytes(bytes[traf..traf + 4].try_into().unwrap());
            bytes[traf..traf + 4].copy_from_slice(&(traf_size - tfdt_size as u32).to_be_bytes());
            let moof_size = u32::from_be_bytes(
                bytes[last_moof.start..last_moof.start + 4]
                    .try_into()
                    .unwrap(),
            );
            bytes[last_moof.start..last_moof.start + 4]
                .copy_from_slice(&(moof_size - tfdt_size as u32).to_be_bytes());
            let data_offset = u32::from_be_bytes(bytes[trun + 16..trun + 20].try_into().unwrap());
            bytes[trun + 16..trun + 20]
                .copy_from_slice(&(data_offset - tfdt_size as u32).to_be_bytes());
            bytes.drain(tfdt..tfdt + tfdt_size);
            bytes
        };

        let cases = [
            ("second-mdat-zero", second_mdat_zero, "size 0"),
            ("second-moof-type", second_moof_type, "expected moof"),
            ("second-trun-size", second_trun_size, "invalid size"),
            ("second-trun-zero", second_trun_zero, "invalid size 0"),
            ("second-traf-zero", second_traf_zero, "invalid size 0"),
            (
                "moov-swallows-fragment",
                moov_swallows_fragment,
                "unexpected atom moof in moov",
            ),
            ("concatenated", concatenated, "expected moof"),
            ("last-mdat-too-large", last_mdat_too_large, "passes the"),
            ("last-moof-oversized", last_moof_oversized, "passes the"),
            ("missing-tfdt", missing_tfdt, "tfdt"),
        ];
        for (name, corrupt, expected) in cases {
            // Act
            let error = scan_error(&corrupt);
            let (uploaded, exists) = upload_fragmented(&format!("{name}.mp4"), &corrupt).await;

            // Assert
            assert!(error.contains(expected), "{name}: {error}");
            assert_eq!(uploaded, corrupt, "{name}");
            assert!(!exists, "{name}");
        }
    }

    fn check_upload(source: &[u8]) -> Result<bool, TestCaseError> {
        let (uploaded, exists) = runtime().block_on(upload_fragmented("mutated.mp4", source));
        prop_assert!(!exists);
        let converted = uploaded != source;
        if converted {
            prop_assert_eq!(demux_events(&uploaded), demux_events(source));
            prop_assert_eq!(mdat_payloads(&uploaded), mdat_payloads(source));
        }
        Ok(converted)
    }

    #[test]
    fn mutations_found_by_proptest_are_converted_exactly_or_uploaded_unchanged() {
        // Arrange: a timescale the edit list cannot hold, and a corrupt NAL length size
        let complete = fixture_fmp4();
        let mdhd = box_offsets(complete, b"mdhd")[1];
        let mut bad_timescale = complete.to_vec();
        bad_timescale[mdhd + 21] = 127;
        let avcc = complete
            .windows(4)
            .position(|window| window == b"avcC")
            .unwrap();
        let mut bad_nal_length_size = complete.to_vec();
        bad_nal_length_size[avcc + 8] = 0xfc;

        // Act
        let converted_bad_timescale = check_upload(&bad_timescale).unwrap();
        let converted_bad_nal_length_size = check_upload(&bad_nal_length_size).unwrap();

        // Assert
        assert!(!converted_bad_timescale);
        assert!(converted_bad_nal_length_size);
    }

    proptest! {
        #[test]
        fn mutated_recordings_are_converted_exactly_or_uploaded_unchanged(
            mutations in vec(mutation(), 1..=4),
        ) {
            // Arrange
            let source = mutate_fixture(&mutations);

            // Act / Assert
            check_upload(&source)?;
        }
    }

    #[derive(Debug)]
    struct CountingReader {
        data: Vec<u8>,
        position: usize,
        seeks: Arc<AtomicUsize>,
    }

    impl AsyncRead for CountingReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let this = self.get_mut();
            let remaining = &this.data[this.position.min(this.data.len())..];
            let count = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..count]);
            this.position += count;
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncSeek for CountingReader {
        fn start_seek(self: Pin<&mut Self>, position: SeekFrom) -> std::io::Result<()> {
            let this = self.get_mut();
            this.seeks.fetch_add(1, Ordering::Relaxed);
            let next = match position {
                SeekFrom::Start(offset) => offset as i64,
                SeekFrom::End(offset) => this.data.len() as i64 + offset,
                SeekFrom::Current(offset) => this.position as i64 + offset,
            };
            if next < 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "negative seek",
                ));
            }
            this.position = next as usize;
            Ok(())
        }

        fn poll_complete(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<u64>> {
            Poll::Ready(Ok(self.position as u64))
        }
    }

    #[tokio::test]
    async fn copies_ranges_without_seeking_for_small_gaps() {
        // Arrange: three ranges separated by two-byte gaps
        let source: Vec<u8> = (0..40).collect();
        let seeks = Arc::new(AtomicUsize::new(0));
        let mut reader = CountingReader {
            data: source.clone(),
            position: 0,
            seeks: Arc::clone(&seeks),
        };
        let plan = ProgressivePlan {
            header: bytes::Bytes::from_static(b"header"),
            ranges: vec![0..10, 12..22, 24..34],
        };
        let mut output = Vec::new();

        // Act
        write_progressive(&mut output, &mut reader, &plan)
            .await
            .unwrap();

        // Assert
        let mut expected = b"header".to_vec();
        for range in &plan.ranges {
            expected.extend_from_slice(&source[range.start as usize..range.end as usize]);
        }
        assert_eq!(output, expected);
        assert_eq!(seeks.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_failed_upload_task_logs_the_recording_it_belongs_to() {
        // Arrange: a task that ends without returning
        let task = UploadTask::run(Arc::new(InMemory::new()), Some("1"));
        task.handle.abort();
        let (errors, _guard) = ErrorLogs::capture();

        // Act
        let failed = task.finish().await;

        // Assert
        assert!(failed.is_empty());
        assert_eq!(
            errors.take(),
            [("upload task failed".to_string(), Some("1".to_string()))]
        );
    }

    #[tokio::test]
    async fn the_errors_of_an_upload_log_the_recording_it_belongs_to() {
        // Arrange: a store that refuses the file and its retry
        let dir = scratch_dir();
        let path = dir.join("rec-1.mp4");
        tokio::fs::write(&path, b"recording").await.unwrap();
        let upload = || Upload {
            path: path.clone(),
            key: Path::from("1/anon/live/1700000000000-1.mp4"),
            format: UploadFormat::ProgressiveMp4,
        };
        let store = Arc::new(FailingStore::new(Path::from("1"), 2));
        let task = UploadTask::run(store, Some("1"));
        let queue = task.queue();
        let (errors, _guard) = ErrorLogs::capture();

        // Act: the upload fails twice, then one is queued after the task ended
        queue.upload(upload());
        let failed = task.finish().await;
        queue.upload(upload());

        // Assert
        assert_eq!(failed.len(), 1);
        let logged = |message: &str| (message.to_string(), Some("1".to_string()));
        assert_eq!(
            errors.take(),
            [
                logged("upload failed; the file stays on disk"),
                logged("upload failed; the file stays on disk"),
                logged("upload task gone; the file stays on disk"),
            ]
        );
        tokio::fs::remove_dir_all(&dir).await.unwrap();
    }

    #[tokio::test]
    async fn finish_returns_while_a_queue_is_still_held() {
        // Arrange
        let store = Arc::new(InMemory::new());
        let task = UploadTask::run(store, None);
        let queue = task.queue();

        // Act
        let finished = tokio::time::timeout(Duration::from_secs(5), task.finish()).await;

        // Assert
        assert!(finished.unwrap().is_empty());
        drop(queue);
    }

    #[tokio::test]
    async fn uploads_into_a_directory_store() {
        // Arrange
        let dir = scratch_dir();
        let path = dir.join("rec-1.mp4");
        tokio::fs::write(&path, b"fragmented mp4").await.unwrap();
        let store_dir = dir.join("store");
        tokio::fs::create_dir(&store_dir).await.unwrap();
        let store = Arc::new(LocalFileSystem::new_with_prefix(&store_dir).unwrap());
        let task = UploadTask::run(store, None);

        // Act
        task.queue().upload(Upload {
            path: path.clone(),
            key: Path::from("1/anon/live/1700000000000-1.mp4"),
            format: UploadFormat::ProgressiveMp4,
        });
        let failed = task.finish().await;

        // Assert
        let uploaded = std::fs::read(store_dir.join("1/anon/live/1700000000000-1.mp4")).unwrap();
        tokio::fs::remove_dir_all(&dir).await.unwrap();
        assert!(failed.is_empty());
        assert_eq!(uploaded, b"fragmented mp4");
    }
}
