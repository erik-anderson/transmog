//! Same-directory replacement for saves that may overwrite an existing file.

use std::io::{self, Write};
use std::path::Path;
use tempfile::NamedTempFile;

/// A complete, synchronized file. Dropping it before replacement abandons the save.
pub(super) struct StagedFile(NamedTempFile);

impl StagedFile {
    pub(super) fn write_in(parent: &Path, bytes: &[u8]) -> io::Result<Self> {
        Self::write(NamedTempFile::new_in(parent)?, bytes)
    }

    pub(super) fn write(mut file: NamedTempFile, bytes: &[u8]) -> io::Result<Self> {
        file.write_all(bytes)?;
        Self::finish(file)
    }

    pub(super) fn finish(mut file: NamedTempFile) -> io::Result<Self> {
        file.flush()?;
        file.as_file().sync_all()?;
        Ok(Self(file))
    }

    pub(super) fn replace(self, destination: &Path) -> Result<(), tempfile::PersistError> {
        self.0.persist(destination).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_is_explicit_and_failed_publication_cleans_up() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("saved");
        std::fs::write(&path, b"original").unwrap();
        let stage = || StagedFile::write_in(root.path(), b"new").unwrap();
        let pending = stage();
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        pending.replace(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");

        let directory = root.path().join("directory");
        std::fs::create_dir(&directory).unwrap();
        assert!(stage().replace(&directory).is_err());
        assert!(directory.is_dir());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
    }
}
