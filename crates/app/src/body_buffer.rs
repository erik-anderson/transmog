//! In-memory backing for bodies that need repeated access and cannot be
//! addressed directly in the original trace.

use std::{
    io::{self, Read, Write},
    sync::Arc,
};

const BLOCK: usize = 64 * 1024;

// Only the last block can be short. Growing the buffer never reallocates
// earlier blocks, and readers need no shared seek position.
#[derive(Default)]
pub(crate) struct BodyBuffer {
    blocks: Vec<Vec<u8>>,
    len: usize,
}

impl std::fmt::Debug for BodyBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BodyBuffer")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl BodyBuffer {
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn read_at(&self, start: usize, mut dest: &mut [u8]) -> io::Result<()> {
        if start > self.len || dest.len() > self.len - start {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let mut offset = start;
        while !dest.is_empty() {
            let src = &self.blocks[offset / BLOCK][offset % BLOCK..];
            let n = src.len().min(dest.len());
            dest[..n].copy_from_slice(&src[..n]);
            dest = &mut dest[n..];
            offset += n;
        }
        Ok(())
    }

    pub(crate) fn reader(
        self: &Arc<Self>,
        offset: usize,
    ) -> impl Read + tokio::io::AsyncRead + Unpin + Send + 'static {
        Reader {
            data: self.clone(),
            offset,
        }
    }
}

impl Write for BodyBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let n = bytes.len().min(BLOCK - self.len % BLOCK);
        let len = self.len.checked_add(n).ok_or(io::ErrorKind::OutOfMemory)?;
        if self.len / BLOCK == self.blocks.len() {
            self.blocks
                .try_reserve(1)
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
            self.blocks.push(Vec::new());
        }
        let block = self.blocks.last_mut().expect("appending a block");
        block
            .try_reserve(n)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        block.extend_from_slice(&bytes[..n]);
        self.len = len;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Reader {
    data: Arc<BodyBuffer>,
    offset: usize,
}

impl tokio::io::AsyncRead for Reader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        dest: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        let n = self.read(dest.initialize_unfilled())?;
        dest.advance(n);
        std::task::Poll::Ready(Ok(()))
    }
}

impl Read for Reader {
    fn read(&mut self, dest: &mut [u8]) -> io::Result<usize> {
        let size = dest.len().min(self.data.len.saturating_sub(self.offset));
        self.data.read_at(self.offset, &mut dest[..size])?;
        self.offset += size;
        Ok(size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_ranges_span_short_writes_and_block_edges() {
        let bytes: Vec<_> = (0..=255).cycle().take(BLOCK * 3 + 1).collect();
        let mut data = BodyBuffer::default();
        for part in bytes.chunks(7919) {
            data.write_all(part).unwrap();
        }
        let data = Arc::new(data);
        let mut first = data.reader(BLOCK - 1);
        let mut tail = data.reader(data.len() - 1);
        assert!(data.read_at(data.len(), &mut [0]).is_err());
        assert!(data.read_at(usize::MAX, &mut []).is_err());
        drop(data);
        let mut range = Vec::new();
        first.read_to_end(&mut range).unwrap();
        assert_eq!(range, bytes[BLOCK - 1..]);
        assert_eq!(tail.read(&mut [0; 2]).unwrap(), 1);
        assert_eq!(tail.read(&mut [0]).unwrap(), 0);
    }
}
