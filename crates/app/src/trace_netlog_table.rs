//! Fixed-width rows for a single capture. Disk writers and merge passes have
//! fixed buffers, even when all rows belong to the same source.

use super::{AppError, AtomicBool, TempDir, check, disk, unavailable};
use std::{
    cmp::Ordering,
    fs::File,
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    sync::Arc,
};
use tempfile::NamedTempFile;

const BUFFER: usize = 64 * 1024;
const SORT_BYTES: usize = 512 * 1024;
const MEMORY_SORT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug)]
pub(in crate::traces::json) enum Table<const N: usize> {
    Memory(Vec<[u8; N]>),
    Disk(NamedTempFile, usize),
}

impl<const N: usize> Default for Table<N> {
    fn default() -> Self {
        Self::Memory(Vec::new())
    }
}

impl<const N: usize> Table<N> {
    pub(in crate::traces::json) fn len(&self) -> usize {
        match self {
            Self::Memory(rows) => rows.len(),
            Self::Disk(_, count) => *count,
        }
    }

    pub(in crate::traces::json) fn bytes(&self) -> u64 {
        (match self {
            Self::Memory(rows) => rows.capacity(),
            Self::Disk(_, count) => *count,
        } * N) as u64
    }

    pub(in crate::traces::json) fn reader(&self) -> Result<Rows<'_, N>, AppError> {
        match self {
            Self::Memory(rows) => Ok(Rows::Memory(rows)),
            Self::Disk(file, _) => Ok(Rows::Disk(
                BufReader::with_capacity(BUFFER, file.reopen().map_err(disk)?),
                0,
            )),
        }
    }
}

pub(in crate::traces::json) enum Rows<'a, const N: usize> {
    Memory(&'a [[u8; N]]),
    Disk(BufReader<File>, usize),
}

impl<const N: usize> Rows<'_, N> {
    pub(in crate::traces::json) fn get(&mut self, index: usize) -> Result<[u8; N], AppError> {
        match self {
            Self::Memory(rows) => Ok(rows[index]),
            Self::Disk(input, position) => {
                let byte = index * N;
                let relative = i64::try_from(byte).expect("index file offset fits i64")
                    - i64::try_from(*position).expect("index file position fits i64");
                if relative != 0 {
                    input.seek_relative(relative).map_err(disk)?;
                }
                let mut row = [0; N];
                input.read_exact(&mut row).map_err(disk)?;
                *position = byte + N;
                Ok(row)
            }
        }
    }
}

pub(in crate::traces::json) enum Writer<const N: usize> {
    Memory(Vec<[u8; N]>),
    Disk(BufWriter<NamedTempFile>, usize),
}

impl<const N: usize> Writer<N> {
    pub(in crate::traces::json) fn new(
        directory: Option<&Arc<TempDir>>,
        reserve: usize,
    ) -> Result<Self, AppError> {
        if let Some(directory) = directory {
            let file = NamedTempFile::new_in(directory.path()).map_err(disk)?;
            return Ok(Self::Disk(BufWriter::with_capacity(BUFFER, file), 0));
        }
        let mut rows = Vec::new();
        rows.try_reserve_exact(reserve).map_err(allocation)?;
        Ok(Self::Memory(rows))
    }

    pub(in crate::traces::json) fn push(&mut self, row: [u8; N]) -> Result<(), AppError> {
        match self {
            Self::Memory(rows) => {
                rows.try_reserve(1).map_err(allocation)?;
                rows.push(row);
            }
            Self::Disk(output, count) => {
                output.write_all(&row).map_err(disk)?;
                *count += 1;
            }
        }
        Ok(())
    }

    pub(in crate::traces::json) fn finish(self) -> Result<Table<N>, AppError> {
        match self {
            Self::Memory(rows) => Ok(Table::Memory(rows)),
            Self::Disk(output, count) => Ok(Table::Disk(
                output
                    .into_inner()
                    .map_err(|error| disk(error.into_error()))?,
                count,
            )),
        }
    }
}

pub(in crate::traces::json) enum Scratch<const N: usize> {
    Memory(Vec<[u8; N]>),
    Disk(NamedTempFile),
}

impl<const N: usize> Scratch<N> {
    pub(in crate::traces::json) fn new(
        directory: Option<&Arc<TempDir>>,
        count: usize,
    ) -> Result<Self, AppError> {
        if let Some(directory) = directory {
            let file = NamedTempFile::new_in(directory.path()).map_err(disk)?;
            file.as_file().set_len((count * N) as u64).map_err(disk)?;
            return Ok(Self::Disk(file));
        }
        let mut rows = Vec::new();
        rows.try_reserve_exact(count).map_err(allocation)?;
        rows.resize(count, [0; N]);
        Ok(Self::Memory(rows))
    }

    pub(in crate::traces::json) fn get(&mut self, index: usize) -> Result<[u8; N], AppError> {
        match self {
            Self::Memory(rows) => Ok(rows[index]),
            Self::Disk(file) => {
                file.seek(SeekFrom::Start((index * N) as u64))
                    .map_err(disk)?;
                let mut row = [0; N];
                file.read_exact(&mut row).map_err(disk)?;
                Ok(row)
            }
        }
    }

    pub(in crate::traces::json) fn set(
        &mut self,
        index: usize,
        row: [u8; N],
    ) -> Result<(), AppError> {
        match self {
            Self::Memory(rows) => rows[index] = row,
            Self::Disk(file) => {
                file.seek(SeekFrom::Start((index * N) as u64))
                    .map_err(disk)?;
                file.write_all(&row).map_err(disk)?;
            }
        }
        Ok(())
    }
}

pub(super) fn allocation(_: std::collections::TryReserveError) -> AppError {
    unavailable("The browser log index could not be allocated")
}

pub(in crate::traces::json) fn lower_bound(
    mut range: std::ops::Range<usize>,
    mut less: impl FnMut(usize) -> Result<bool, AppError>,
) -> Result<usize, AppError> {
    while range.start < range.end {
        let middle = range.start + (range.end - range.start) / 2;
        if less(middle)? {
            range.start = middle + 1;
        } else {
            range.end = middle;
        }
    }
    Ok(range.start)
}

pub(in crate::traces::json) fn sort<const N: usize>(
    input: Table<N>,
    directory: Option<&Arc<TempDir>>,
    canceled: &AtomicBool,
    compare: impl Fn(&[u8; N], &[u8; N]) -> Ordering,
) -> Result<Table<N>, AppError> {
    check(canceled)?;
    if let Table::Memory(mut rows) = input {
        sort_memory(&mut rows, canceled, compare)?;
        return Ok(Table::Memory(rows));
    }
    let count = input.len();
    let block_size = SORT_BYTES / N;
    if count < 2 {
        return Ok(input);
    }
    let mut block = Vec::with_capacity(block_size);
    let mut output = Writer::new(directory, 0)?;
    {
        let mut rows = input.reader()?;
        for start in (0..count).step_by(block_size) {
            check(canceled)?;
            block.clear();
            for index in start..count.min(start + block_size) {
                block.push(rows.get(index)?);
            }
            block.sort_unstable_by(&compare);
            for row in &block {
                output.push(*row)?;
            }
        }
    }
    drop(block);
    drop(input);
    let mut input = output.finish()?;
    let mut width = block_size;
    while width < count {
        let mut output = Writer::new(directory, 0)?;
        {
            let mut left = input.reader()?;
            let mut right = input.reader()?;
            for start in (0..count).step_by(width * 2) {
                let middle = count.min(start + width);
                let end = count.min(middle + width);
                let mut a = start..middle;
                let mut b = middle..end;
                let mut first = a.next().map(|index| left.get(index)).transpose()?;
                let mut second = b.next().map(|index| right.get(index)).transpose()?;
                for index in start..end {
                    if index.is_multiple_of(4096) {
                        check(canceled)?;
                    }
                    if second.is_none()
                        || first
                            .as_ref()
                            .zip(second.as_ref())
                            .is_some_and(|(a, b)| compare(a, b).is_le())
                    {
                        output.push(first.expect("the left run has a row"))?;
                        first = a.next().map(|index| left.get(index)).transpose()?;
                    } else {
                        output.push(second.expect("the right run has a row"))?;
                        second = b.next().map(|index| right.get(index)).transpose()?;
                    }
                }
            }
        }
        input = output.finish()?;
        width *= 2;
    }
    Ok(input)
}

pub(in crate::traces::json) fn sort_memory<T: Copy>(
    rows: &mut [T],
    canceled: &AtomicBool,
    compare: impl Fn(&T, &T) -> Ordering,
) -> Result<(), AppError> {
    let block_size = (MEMORY_SORT_BYTES / size_of::<T>().max(1)).max(1);
    let mut width = block_size;
    for run in rows.chunks_mut(width) {
        check(canceled)?;
        run.sort_unstable_by(&compare);
    }
    check(canceled)?;
    if rows.len() <= width {
        return Ok(());
    }
    let mut merged = Vec::new();
    merged.try_reserve_exact(rows.len()).map_err(allocation)?;
    while width < rows.len() {
        let next_width = width.saturating_mul(2);
        merged.clear();
        for runs in rows.chunks(next_width) {
            let (left, right) = runs.split_at(width.min(runs.len()));
            let mut left = left.iter().peekable();
            let mut right = right.iter().peekable();
            for row in 0..runs.len() {
                if row.is_multiple_of(4096) {
                    check(canceled)?;
                }
                let next = if right.peek().is_none()
                    || left
                        .peek()
                        .zip(right.peek())
                        .is_some_and(|(a, b)| compare(a, b).is_le())
                {
                    left.next()
                } else {
                    right.next()
                };
                merged.push(*next.expect("a sorted run has a row"));
            }
        }
        for (target, source) in rows.chunks_mut(block_size).zip(merged.chunks(block_size)) {
            check(canceled)?;
            target.copy_from_slice(source);
        }
        width = next_width;
    }
    check(canceled)
}

pub(in crate::traces::json) fn word<const N: usize>(row: &[u8], byte: usize) -> [u8; N] {
    row[byte..byte + N]
        .try_into()
        .expect("fixed-width index row")
}

pub(in crate::traces::json) fn u64_at(row: &[u8], byte: usize) -> u64 {
    u64::from_le_bytes(word(row, byte))
}

pub(in crate::traces::json) fn usize_at(row: &[u8], byte: usize) -> usize {
    usize::try_from(u64_at(row, byte)).expect("stored browser index was encoded from usize")
}

pub(in crate::traces::json) fn f64_at(row: &[u8], byte: usize) -> f64 {
    f64::from_le_bytes(word(row, byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn netlog_memory_sort_merges_an_uneven_final_run() {
        let count = MEMORY_SORT_BYTES / size_of::<[usize; 32]>() + 7;
        let mut rows = (0..count)
            .rev()
            .map(|index| [index; 32])
            .collect::<Vec<_>>();
        sort_memory(&mut rows, &AtomicBool::default(), Ord::cmp).unwrap();
        assert!(rows.iter().enumerate().all(|(index, row)| row[0] == index));
    }

    #[test]
    fn netlog_index_merges_an_uneven_final_run() {
        let directory = Arc::new(tempfile::tempdir().unwrap());
        let count = SORT_BYTES / 8 * 2 + 17;
        let mut input = Writer::new(Some(&directory), 0).unwrap();
        for index in (0..count as u64).rev() {
            input.push(index.to_be_bytes()).unwrap();
        }
        let sorted = sort(
            input.finish().unwrap(),
            Some(&directory),
            &AtomicBool::default(),
            Ord::cmp,
        )
        .unwrap();
        let mut rows = sorted.reader().unwrap();
        for index in 0..count {
            assert_eq!(u64::from_be_bytes(rows.get(index).unwrap()), index as u64);
        }
    }
}
