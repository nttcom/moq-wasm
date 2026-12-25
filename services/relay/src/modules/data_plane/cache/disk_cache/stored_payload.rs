use std::{
    io::SeekFrom,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

#[derive(Debug)]
pub(crate) struct Segment {
    pub(super) path: PathBuf,
    deleted: AtomicBool,
}

impl Segment {
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path,
            deleted: AtomicBool::new(false),
        }
    }

    pub(super) fn mark_deleted(&self) {
        self.deleted.store(true, Ordering::Release);
    }

    fn is_deleted(&self) -> bool {
        self.deleted.load(Ordering::Acquire)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct StoredPayload {
    pub(super) segment: Arc<Segment>,
    pub(super) offset: u64,
    pub(crate) len: usize,
}

impl StoredPayload {
    /// `len` bytes of a segment no file backs.
    #[cfg(test)]
    pub(crate) fn unwritten(len: usize) -> Self {
        Self {
            segment: Arc::new(Segment::new(PathBuf::new())),
            offset: 0,
            len,
        }
    }

    pub(crate) fn is_lost(&self) -> bool {
        self.segment.is_deleted()
    }

    pub(crate) fn is_in_segment_of(&self, other: &StoredPayload) -> bool {
        Arc::ptr_eq(&self.segment, &other.segment)
    }

    pub(crate) async fn read(&self) -> anyhow::Result<Bytes> {
        if self.is_lost() {
            anyhow::bail!("segment {} was deleted", self.segment.path.display());
        }
        let mut file = tokio::fs::File::open(&self.segment.path).await?;
        file.seek(SeekFrom::Start(self.offset)).await?;
        let mut payload = vec![0; self.len];
        file.read_exact(&mut payload).await?;
        Ok(Bytes::from(payload))
    }
}
