//! A live response owns immutable bytes in memory. Only explicit exports stage a file.
use super::{STREAM_CHUNK_BYTES, unavailable};
use crate::{AppError, body_buffer::BodyBuffer};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{Read, Seek, Write},
    path::Path,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

type Version = (String, Vec<String>);

#[derive(Debug)]
pub(super) struct SnapshotPool {
    // Rules and scripts wait here before dispatching blocking file work.
    pub queue: Arc<tokio::sync::Semaphore>,
    files: Mutex<BTreeMap<Version, Weak<Snapshot>>>,
}

impl Default for SnapshotPool {
    fn default() -> Self {
        Self {
            queue: Arc::new(tokio::sync::Semaphore::new(1)),
            files: Mutex::default(),
        }
    }
}

#[derive(Debug)]
pub(super) struct Snapshot {
    pub data: Arc<BodyBuffer>,
    pub sha256: String,
}

impl Snapshot {
    pub fn encode(self, codings: &[String], canceled: &AtomicBool) -> Result<Self, AppError> {
        if codings.is_empty() {
            return Ok(self);
        }
        let mut output = Encoded::<BodyBuffer>::default();
        super::encode_reader(self.data.reader(0), codings, &mut output, canceled)?;
        Ok(Self {
            data: Arc::new(output.data),
            sha256: hex::encode(output.hash.finalize()),
        })
    }

    pub fn bytes(&self) -> u64 {
        self.data.len() as u64
    }
}

#[derive(Default)]
struct Encoded<W> {
    data: W,
    hash: Sha256,
}

impl<W: Write> Write for Encoded<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let n = self.data.write(bytes)?;
        self.hash.update(&bytes[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.data.flush()
    }
}

#[derive(Debug)]
pub(super) struct ExportSnapshot {
    pub file: tempfile::NamedTempFile,
    pub bytes: u64,
    pub sha256: String,
}

impl SnapshotPool {
    pub fn prepare(
        &self,
        path: &Path,
        codings: &[String],
        canceled: &AtomicBool,
    ) -> Result<Arc<Snapshot>, AppError> {
        let mut files = self
            .files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if canceled.load(Ordering::Acquire) {
            return Err(unavailable("Response snapshot preparation canceled"));
        }
        files.retain(|_, file| file.strong_count() > 0);
        let mut existing = None;
        let mut data = BodyBuffer::default();
        let (_, sha256) = copy_checked(
            &mut open(path)?,
            &mut data,
            u64::MAX,
            || canceled.load(Ordering::Acquire),
            |digest| {
                // Still verify the file on a hit. Its path, length and mtime
                // alone cannot tell whether it changed under this request.
                existing = files
                    .get(&(digest.to_owned(), codings.to_vec()))
                    .and_then(Weak::upgrade);
                existing.is_none()
            },
        )?;
        if let Some(existing) = existing {
            return Ok(existing);
        }
        let key = (sha256.clone(), codings.to_vec());
        let snapshot = Snapshot {
            data: Arc::new(data),
            sha256,
        }
        .encode(codings, canceled)?;
        if canceled.load(Ordering::Acquire) {
            return Err(unavailable("Response snapshot preparation canceled"));
        }
        let snapshot = Arc::new(snapshot);
        files.insert(key, Arc::downgrade(&snapshot));
        Ok(snapshot)
    }
}

pub(super) fn open(path: &Path) -> Result<File, AppError> {
    let mut options = OpenOptions::new();
    options.read(true);
    // Permit atomic replacement, but exclude in-place writers while reading.
    // An already-open writer fails this open instead of supplying mixed bytes.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1 | 4); // FILE_SHARE_READ | FILE_SHARE_DELETE
    }
    options.open(path).map_err(|_| unavailable("Response file is unavailable (missing, locked or unreadable). Finish saving it, restore access or choose another file."))
}

pub(super) fn stage_export(
    mut file: File,
    root: &Path,
    limit: u64,
    canceled: impl Fn() -> bool,
) -> Result<ExportSnapshot, AppError> {
    let mut output = tempfile::NamedTempFile::new_in(root)
        .map_err(|_| unavailable("Response snapshot storage is unavailable"))?;
    let (bytes, sha256) = copy_checked(&mut file, &mut output, limit, canceled, |_| true)?;
    output
        .rewind()
        .map_err(|_| unavailable("Response snapshot could not be read"))?;
    Ok(ExportSnapshot {
        file: output,
        bytes,
        sha256,
    })
}

impl ExportSnapshot {
    /// Hash the encoded bytes as they are written, just as for a live response.
    /// Read from the verified file that `stage_export` rewound.
    pub fn encode(
        self,
        root: &Path,
        codings: &[String],
        limit: u64,
        canceled: &AtomicBool,
    ) -> Result<Self, AppError> {
        let mut output = Encoded {
            data: tempfile::NamedTempFile::new_in(root)
                .map_err(|_| unavailable("Response compression temporary file is unavailable."))?,
            hash: Sha256::new(),
        };
        super::encode_reader(
            super::ExactFileReader::new(self.file.into_file(), self.bytes),
            codings,
            &mut output,
            canceled,
        )?;
        let mut file = output.data;
        let bytes = file
            .stream_position()
            .map_err(|_| unavailable("Snapshot metadata unavailable"))?;
        if bytes > limit {
            return Err(unavailable(
                "Encoded response exceeds the snapshot byte limit",
            ));
        }
        file.rewind()
            .map_err(|_| unavailable("Snapshot could not be read"))?;
        Ok(Self {
            file,
            bytes,
            sha256: hex::encode(output.hash.finalize()),
        })
    }
}

pub(super) fn copy_checked(
    file: &mut File,
    output: &mut impl Write,
    limit: u64,
    canceled: impl Fn() -> bool,
    needs_copy: impl FnOnce(&str) -> bool,
) -> Result<(u64, String), AppError> {
    let before = file
        .metadata()
        .map_err(|_| unavailable("Response file metadata is unavailable"))?;
    if !before.is_file() {
        return Err(unavailable("Choose a regular response file."));
    }
    if before.len() > limit {
        return Err(unavailable(
            "Response file exceeds the snapshot byte limit. Choose a smaller file.",
        ));
    }
    // A growing file can never be a coherent snapshot. Stop on the first
    // extra byte, including when preview preparation has no size limit.
    let changed = || {
        unavailable("Response file changed during preparation. Finish saving the file and retry.")
    };
    let mut buffer = vec![0; STREAM_CHUNK_BYTES];
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    loop {
        if canceled() {
            return Err(unavailable("Response snapshot preparation canceled"));
        }
        let count = file
            .read(&mut buffer)
            .map_err(|_| unavailable("Response file could not be read"))?;
        if count == 0 {
            break;
        }
        bytes = bytes.saturating_add(count as u64);
        if bytes > before.len() {
            return Err(changed());
        }
        hash.update(&buffer[..count]);
    }
    let digest = hash.finalize();
    let sha256 = hex::encode(digest);
    let copy = needs_copy(&sha256);
    file.rewind()
        .map_err(|_| unavailable("Response file could not be verified"))?;
    let mut verified = Sha256::new();
    let mut verified_bytes = 0u64;
    loop {
        if canceled() {
            return Err(unavailable("Response snapshot preparation canceled"));
        }
        let count = file
            .read(&mut buffer)
            .map_err(|_| unavailable("Response file could not be verified"))?;
        if count == 0 {
            break;
        }
        verified_bytes = verified_bytes.saturating_add(count as u64);
        if verified_bytes > bytes {
            return Err(changed());
        }
        if copy {
            output
                .write_all(&buffer[..count])
                .map_err(|_| unavailable("Response snapshot could not be written"))?;
        }
        verified.update(&buffer[..count]);
    }
    let after = file
        .metadata()
        .map_err(|_| unavailable("Response file metadata is unavailable"))?;
    if bytes != before.len()
        || verified_bytes != bytes
        || digest != verified.finalize()
        || before.len() != after.len()
        || before.modified().ok() != after.modified().ok()
    {
        return Err(changed());
    }
    Ok((bytes, sha256))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_snapshot(file: File) -> Snapshot {
        let mut data = BodyBuffer::default();
        let (_, sha256) =
            copy_checked(&mut { file }, &mut data, u64::MAX, || false, |_| true).unwrap();
        Snapshot {
            data: Arc::new(data),
            sha256,
        }
    }
    fn contents(snapshot: &Snapshot) -> Vec<u8> {
        let mut bytes = Vec::new();
        snapshot.data.reader(0).read_to_end(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn in_memory_compression_hashes_the_encoded_stream_and_honors_cancellation() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("linked");
        let original = vec![b'a'; STREAM_CHUNK_BYTES * 3 + 1];
        std::fs::write(&path, &original).unwrap();
        let acquire = || read_snapshot(open(&path).unwrap());
        let codings = ["gzip".into()];
        assert!(acquire().encode(&codings, &AtomicBool::new(true)).is_err());
        let encoded = acquire().encode(&codings, &AtomicBool::new(false)).unwrap();
        let bytes = contents(&encoded);
        assert_eq!(encoded.sha256, hex::encode(Sha256::digest(&bytes)));
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(bytes.as_slice())
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, original);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn portable_compression_honors_cancel_and_releases_staged_files() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("linked");
        let original = vec![b'x'; STREAM_CHUNK_BYTES * 3 + 1];
        std::fs::write(&path, &original).unwrap();
        let stage = || stage_export(open(&path).unwrap(), root.path(), u64::MAX, || false).unwrap();
        let codings = ["gzip".into()];
        let encode =
            |limit, cancel| stage().encode(root.path(), &codings, limit, &AtomicBool::new(cancel));

        assert!(
            encode(u64::MAX, true)
                .unwrap_err()
                .message
                .contains("canceled")
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
        assert!(encode(1, false).unwrap_err().message.contains("byte limit"));
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);

        let mut result = encode(u64::MAX, false).unwrap();
        let mut bytes = Vec::new();
        result.file.read_to_end(&mut bytes).unwrap();
        assert_eq!(result.bytes, bytes.len() as u64);
        assert_eq!(result.sha256, hex::encode(Sha256::digest(&bytes)));
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(bytes.as_slice())
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, original);
        drop(result);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn shares_verified_encodings_and_never_rejects_an_active_version_count() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("external");
        let pool = SnapshotPool::default();
        let canceled = AtomicBool::new(false);
        let gzip = ["gzip".to_owned()];
        let mut active = Vec::new();
        for i in 0..=128u8 {
            std::fs::write(&path, [i; 4]).unwrap();
            let snapshot = pool.prepare(&path, &gzip, &canceled).unwrap();
            assert!(Arc::ptr_eq(
                &snapshot,
                &pool.prepare(&path, &gzip, &canceled).unwrap()
            ));
            active.push(snapshot);
        }
        assert_ne!(active[0].sha256, active[128].sha256);
        let raw = pool.prepare(&path, &[], &canceled).unwrap();
        assert_eq!(contents(&raw), [128; 4]);
        canceled.store(true, Ordering::Release);
        assert!(
            pool.prepare(&path, &[], &canceled)
                .unwrap_err()
                .message
                .contains("canceled")
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn windows_excludes_writers_and_keeps_atomic_replacements_separate() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("external");
        std::fs::write(&path, b"old").unwrap();
        let writer = OpenOptions::new().write(true).open(&path).unwrap();
        assert!(open(&path).is_err());
        drop(writer);
        let reader = open(&path).unwrap();
        assert!(std::fs::write(&path, b"bad").is_err());
        let replacement = root.path().join("replacement");
        std::fs::write(&replacement, b"new").unwrap();
        std::fs::rename(replacement, &path).unwrap();
        let old = read_snapshot(reader);
        let new = read_snapshot(open(&path).unwrap());
        assert_eq!(contents(&old), b"old");
        assert_eq!(contents(&new), b"new");
        assert_ne!(old.sha256, new.sha256);
    }

    #[test]
    fn rejects_same_length_in_place_change_and_bounds_growth() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("external");
        std::fs::write(&path, b"first").unwrap();
        let mut file = File::open(&path).unwrap();
        let error = copy_checked(
            &mut file,
            &mut BodyBuffer::default(),
            64,
            || false,
            |_| {
                std::fs::write(&path, b"other").unwrap();
                true
            },
        )
        .unwrap_err();
        assert!(error.message.contains("changed during preparation"));
        file.rewind().unwrap();
        assert!(
            copy_checked(
                &mut file,
                &mut BodyBuffer::default(),
                u64::MAX,
                || false,
                |_| {
                    std::fs::write(&path, b"larger").unwrap();
                    true
                }
            )
            .is_err()
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn deduplicates_owned_bytes_and_releases_them_after_consumers() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("external");
        std::fs::write(&path, b"same").unwrap();
        let pool = SnapshotPool::default();
        let first = pool.prepare(&path, &[], &AtomicBool::new(false)).unwrap();
        let second = pool.prepare(&path, &[], &AtomicBool::new(false)).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(contents(&first), b"same");
        let owned = Arc::downgrade(&first.data);
        drop(first);
        assert!(owned.upgrade().is_some());
        drop(second);
        assert!(owned.upgrade().is_none());
    }
}
