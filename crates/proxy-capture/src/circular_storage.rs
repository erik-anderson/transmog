//! One temporary file per disk recording. Frame offsets are private to this run.
use crate::CaptureError;
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    ops::Range,
    path::Path,
};

pub(super) enum Storage {
    Memory(Box<[u8]>),
    Disk(Range<u64>),
    Split(Box<[Range<u64>]>),
}

impl Storage {
    fn ranges(&self) -> &[Range<u64>] {
        match self {
            Self::Memory(_) => &[],
            Self::Disk(range) => std::slice::from_ref(range),
            Self::Split(ranges) => ranges,
        }
    }

    pub fn read(
        &self,
        disk: Option<&mut Disk>,
        length: u64,
    ) -> Result<Cow<'_, [u8]>, CaptureError> {
        if let Self::Memory(bytes) = self {
            return Ok(Cow::Borrowed(bytes));
        }
        let file = &mut disk.ok_or(CaptureError::InvalidMagic)?.file;
        let mut bytes = vec![0; usize::try_from(length).map_err(|_| CaptureError::QuotaExceeded)?];
        let mut remaining = bytes.as_mut_slice();
        for range in self.ranges() {
            file.seek(SeekFrom::Start(range.start))?;
            let size = usize::try_from(range.end - range.start)
                .map_err(|_| CaptureError::QuotaExceeded)?;
            let (part, rest) = remaining
                .split_at_mut_checked(size)
                .ok_or(CaptureError::InvalidMagic)?;
            file.read_exact(part)?;
            remaining = rest;
        }
        if !remaining.is_empty() {
            return Err(CaptureError::InvalidMagic);
        }
        Ok(Cow::Owned(bytes))
    }
}

// Align allocations to bound fragmentation. Padding is smaller than the
// descriptor already charged for each frame. Only encoded bytes are read.
const ALIGNMENT: u64 = 64;
pub(super) struct Disk {
    pub(super) file: File,
    end: u64,
    // Disjoint, coalesced start -> exclusive end, ordered by file offset.
    free: BTreeMap<u64, u64>,
}

impl Disk {
    #[cfg(test)]
    pub(super) fn allocated(&self) -> u64 {
        self.end
            - self
                .free
                .iter()
                .map(|(start, end)| end - start)
                .sum::<u64>()
    }
    pub fn new(directory: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(directory)?;
        Ok(Self {
            file: tempfile::tempfile_in(directory)?,
            end: 0,
            free: BTreeMap::new(),
        })
    }

    pub fn store(&mut self, mut bytes: &[u8]) -> Result<Storage, CaptureError> {
        let mut ranges = Vec::new();
        while !bytes.is_empty() {
            // Use every hole before extending the file. A failed write can
            // consume free space but cannot overwrite any live frame.
            let (start, limit) = self.free.pop_first().unwrap_or((self.end, u64::MAX));
            let size = (limit - start).min(bytes.len() as u64);
            let end = start.checked_add(size).ok_or(CaptureError::QuotaExceeded)?;
            let next = end
                .checked_next_multiple_of(ALIGNMENT)
                .ok_or(CaptureError::QuotaExceeded)?;
            if start == self.end {
                self.end = next;
            } else if next < limit {
                self.free.insert(next, limit);
            }
            let (part, rest) =
                bytes.split_at(usize::try_from(size).map_err(|_| CaptureError::QuotaExceeded)?);
            self.file.seek(SeekFrom::Start(start))?;
            self.file.write_all(part)?;
            if ranges.is_empty() && rest.is_empty() {
                return Ok(Storage::Disk(start..end));
            }
            ranges.push(start..end);
            bytes = rest;
        }
        Ok(Storage::Split(ranges.into_boxed_slice()))
    }

    pub fn release(&mut self, storage: &Storage) {
        for range in storage.ranges() {
            let mut start = range.start;
            let mut end = range.end.next_multiple_of(ALIGNMENT);
            if let Some((&previous, &limit)) = self.free.range(..start).next_back()
                && limit == start
            {
                self.free.remove(&previous);
                start = previous;
            }
            if let Some(next) = self.free.remove(&end) {
                end = next;
            }
            self.free.insert(start, end);
        }
    }

    pub fn trim(&mut self) -> std::io::Result<()> {
        if let Some((&start, &end)) = self.free.last_key_value()
            && end == self.end
        {
            self.file.set_len(start)?;
            self.free.pop_last();
            self.end = start;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holes_are_reused_across_live_frames_and_coalesce_on_release() {
        let root = tempfile::tempdir().unwrap();
        let mut disk = Disk::new(root.path()).unwrap();
        let first = disk.store(&[1; 65]).unwrap();
        let middle = disk.store(&[2; 128]).unwrap();
        let last = disk.store(&[3; 64]).unwrap();
        let pinned = disk.store(&[4; 100]).unwrap();
        let high_water = disk.file.metadata().unwrap().len();
        disk.release(&first);
        disk.release(&last);
        let data = (0..185_u8).collect::<Vec<_>>();
        let split = disk.store(&data).unwrap();
        assert_eq!(split.ranges().len(), 2);
        assert_eq!(disk.file.metadata().unwrap().len(), high_water);
        assert_eq!(&*split.read(Some(&mut disk), 185).unwrap(), data);
        assert_eq!(&*middle.read(Some(&mut disk), 128).unwrap(), &[2; 128]);
        assert_eq!(&*pinned.read(Some(&mut disk), 100).unwrap(), &[4; 100]);
        disk.release(&middle);
        disk.release(&split);
        assert_eq!(disk.free.len(), 1);
        disk.release(&pinned);
        disk.trim().unwrap();
        assert_eq!(disk.file.metadata().unwrap().len(), 0);
        assert!(disk.free.is_empty());
    }
}
