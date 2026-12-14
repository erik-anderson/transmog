use crate::{CaseManifest, Error, PreparedCase, case_prepare::check_cancel, decimal, invalid};
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};
#[path = "working_fs.rs"]
mod fs;

/// An explicit plaintext working directory and an independently owned read snapshot.
#[derive(Debug)]
pub struct WorkingCase {
    root: PathBuf,
    prepared: PreparedCase,
    token: String,
    history: Vec<String>,
    recovery_artifacts: usize,
}
impl WorkingCase {
    /// Opens and verifies current metadata/objects without changing the directory.
    /// # Errors
    /// Rejects incomplete directories, unsafe members, corrupt bytes and cancellation.
    pub fn open(path: &Path, staging: &Path, canceled: &AtomicBool) -> Result<Self, Error> {
        check_cancel(canceled)?;
        let root = fs::root(path)?;
        let mut recovery_artifacts = fs::layout(&root, canceled)?;
        let bytes = fs::bytes(&root.join("manifest.json"), canceled)?;
        let prepared = PreparedCase::prepare(
            &bytes,
            staging,
            |sha| Ok(Box::new(fs::open(&root.join("objects/sha256").join(sha))?)),
            canceled,
        )?;
        let history = history(&root, prepared.manifest(), canceled)?;
        recovery_artifacts += history.recovery_count();
        check_cancel(canceled)?;
        Ok(Self {
            root,
            prepared,
            token: crate::sha256(&bytes),
            history: history.revisions,
            recovery_artifacts,
        })
    }
    /// Creates a new directory; an existing destination is never overwritten.
    /// # Errors
    /// Failure/cancellation leaves no valid partial case and preserves existing paths.
    pub fn create(
        prepared: PreparedCase,
        path: &Path,
        canceled: &AtomicBool,
    ) -> Result<Self, Error> {
        check_cancel(canceled)?;
        let destination = std::path::absolute(path)?;
        let path = destination.as_path();
        let parent = path
            .parent()
            .ok_or_else(|| invalid("Choose a case directory"))?;
        fs::root(parent)?;
        std::fs::create_dir(path)?;
        let result = (|| {
            std::fs::create_dir(path.join("objects"))?;
            std::fs::create_dir(path.join("objects/sha256"))?;
            std::fs::create_dir(path.join("history"))?;
            copy_objects(&[&prepared], path, canceled)?;
            let bytes = prepared.manifest().encode()?;
            let temporary = manifest_temp(path, &bytes)?;
            check_cancel(canceled)?;
            temporary
                .persist_noclobber(path.join("manifest.json"))
                .map_err(|e| Error::Io(e.error))?;
            Ok(Self {
                root: destination.clone(),
                prepared,
                token: crate::sha256(&bytes),
                history: vec![],
                recovery_artifacts: 0,
            })
        })();
        if result.is_err() {
            let _ = std::fs::remove_dir_all(path);
        } // Only this operation's create-new directory.
        result
    }
    /// Current verified snapshot survives source movement/deletion until dropped.
    pub fn prepared(&self) -> &PreparedCase {
        &self.prepared
    }
    /// Previously committed manifest revisions; the current revision is separate.
    pub fn history(&self) -> &[String] {
        &self.history
    }
    /// Opens a retained historical revision with the same full object verification as current.
    /// # Errors
    /// Rejects stale readers, unknown revisions and missing/corrupt historical objects.
    pub fn open_revision(
        &self,
        revision: &str,
        staging: &Path,
        canceled: &AtomicBool,
    ) -> Result<PreparedCase, Error> {
        self.current(canceled)?;
        if !self.history.contains(&revision.to_owned()) {
            return Err(invalid("Historical revision is not retained"));
        }
        let directory = self.root.join("history").join(revision);
        fs::plain(&directory, true)?;
        let bytes = fs::bytes(&directory.join("manifest.json"), canceled)?;
        let case = PreparedCase::prepare(
            &bytes,
            staging,
            |sha| {
                Ok(Box::new(fs::open(
                    &self.root.join("objects/sha256").join(sha),
                )?))
            },
            canceled,
        )?;
        if case.manifest().id != self.prepared.manifest().id || case.manifest().revision != revision
        {
            return Err(invalid("Historical identity changed"));
        }
        Ok(case)
    }
    /// Owned staging remnants are reported as recovery candidates, never loaded as current.
    pub const fn recovery_artifacts(&self) -> usize {
        self.recovery_artifacts
    }
    /// Commits the next revision with immutable objects and an atomic current manifest.
    /// # Errors
    /// Rejects stale writers, changed case identity, corruption or cancellation.
    pub fn save(&mut self, next: PreparedCase, canceled: &AtomicBool) -> Result<(), Error> {
        check_cancel(canceled)?;
        let encoded = next.manifest().encode()?;
        let _lock = fs::lock(&self.root)?;
        let (bytes, layout_recovery) = self.current(canceled)?;
        let previous = self.prepared.manifest();
        if next.manifest().id != previous.id
            || decimal(&next.manifest().revision, false)?
                != decimal(&previous.revision, false)?
                    .checked_add(1)
                    .ok_or_else(|| invalid("Case revision exhausted"))?
        {
            return Err(invalid(
                "Save requires the same case and the next exact revision",
            ));
        }
        let prior_history = history(&self.root, previous, canceled)?;
        self.recovery_artifacts = layout_recovery + prior_history.recovery_count();
        // The previous snapshot must still be readable after it becomes history,
        // including evidence that the new revision deliberately omits.
        copy_objects(&[&self.prepared, &next], &self.root, canceled)?;
        let directory = self.root.join("history").join(&previous.revision);
        if !prior_history.pending {
            std::fs::create_dir(&directory)?;
            self.recovery_artifacts += 1;
        }
        fs::plain(&directory, true)?;
        let history_file = directory.join("manifest.json");
        if history_file.exists() {
            if fs::bytes(&history_file, canceled)? != bytes {
                return Err(invalid("Conflicting interrupted history save"));
            }
        } else {
            manifest_temp(&directory, &bytes)?
                .persist_noclobber(&history_file)
                .map_err(|e| Error::Io(e.error))?;
        }
        drop(bytes);
        let temporary = manifest_temp(&self.root, &encoded)?;
        self.current(canceled)?;
        check_cancel(canceled)?;
        temporary
            .persist(self.root.join("manifest.json"))
            .map_err(|e| Error::Io(e.error))?;
        self.token = crate::sha256(&encoded);
        // The staged history directory is now committed. Keep unrelated remnants.
        self.recovery_artifacts = layout_recovery + prior_history.remnants;
        self.history = prior_history.revisions;
        self.history.push(previous.revision.clone());
        self.prepared = next;
        Ok(())
    }
    /// Explicitly removes selected historical manifests; objects are retained for recovery.
    /// # Errors
    /// Rejects stale writers or unknown/current revisions. I/O failure preserves the current case.
    pub fn prune_history(&mut self, revisions: &[String]) -> Result<(), Error> {
        let _lock = fs::lock(&self.root)?;
        let canceled = &AtomicBool::new(false);
        let (_, layout_recovery) = self.current(canceled)?;
        let inventory = history(&self.root, self.prepared.manifest(), canceled)?;
        self.recovery_artifacts = layout_recovery + inventory.recovery_count();
        let available = inventory.revisions;
        let unique = revisions.iter().collect::<std::collections::BTreeSet<_>>();
        if unique.len() != revisions.len()
            || available.iter().filter(|r| unique.contains(r)).count() != unique.len()
        {
            return Err(invalid("Choose distinct historical revisions"));
        }
        // Validate the whole selection before removing any committed manifest.
        for revision in revisions {
            let directory = self.root.join("history").join(revision);
            let children = fs::children(&directory, canceled)?;
            if children.len() != 1 || children[0].file_name() != "manifest.json" {
                return Err(invalid(
                    "Historical revision contains recovery data; inspect it before pruning",
                ));
            }
        }
        self.history = available;
        let mut removed = std::collections::BTreeSet::new();
        let result = revisions
            .iter()
            .try_for_each(|revision| -> Result<(), Error> {
                let directory = self.root.join("history").join(revision);
                std::fs::remove_file(directory.join("manifest.json"))?;
                removed.insert(revision);
                if let Err(error) = std::fs::remove_dir(directory) {
                    self.recovery_artifacts += 1;
                    return Err(error.into());
                }
                Ok(())
            });
        self.history.retain(|revision| !removed.contains(revision));
        result
    }
    fn current(&self, canceled: &AtomicBool) -> Result<(Vec<u8>, usize), Error> {
        check_cancel(canceled)?;
        fs::root(&self.root)?;
        let recovery = fs::layout(&self.root, canceled)?;
        let bytes = fs::bytes(&self.root.join("manifest.json"), canceled)?;
        if crate::sha256(&bytes) != self.token {
            return Err(invalid("Case changed after opening; reopen before saving"));
        }
        Ok((bytes, recovery))
    }
}
fn manifest_temp(parent: &Path, bytes: &[u8]) -> Result<tempfile::NamedTempFile, Error> {
    let mut file = tempfile::Builder::new()
        .prefix(".case-manifest-")
        .tempfile_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    Ok(file)
}
fn copy_objects(
    snapshots: &[&PreparedCase],
    root: &Path,
    canceled: &AtomicBool,
) -> Result<(), Error> {
    let parent = root.join("objects/sha256");
    let mut verified = std::collections::BTreeSet::new();
    for prepared in snapshots {
        for object in &prepared.manifest().objects {
            check_cancel(canceled)?;
            if snapshots.len() > 1 && !verified.insert(&object.sha256) {
                continue;
            }
            fs::plain(&parent, true)?;
            let path = parent.join(&object.sha256);
            if path.exists() {
                let input = fs::open(&path)?;
                // Rehash existing immutable bytes; a digest filename is not integrity authority.
                let mut sink = std::io::sink();
                crate::prepare::copy_object(Box::new(input), &mut sink, object, canceled)?;
            } else {
                let mut file = tempfile::Builder::new()
                    .prefix(".case-object-")
                    .tempfile_in(&parent)?;
                crate::prepare::copy_object(
                    Box::new(prepared.open_object(&object.sha256)?),
                    file.as_file_mut(),
                    object,
                    canceled,
                )?;
                file.as_file().sync_all()?;
                file.persist_noclobber(path)
                    .map_err(|e| Error::Io(e.error))?;
            }
        }
    }
    Ok(())
}
#[derive(Default)]
struct History {
    revisions: Vec<String>,
    remnants: usize,
    // An interrupted save may have already staged the current manifest.
    pending: bool,
}
impl History {
    fn recovery_count(&self) -> usize {
        self.remnants + usize::from(self.pending)
    }
}
fn history(root: &Path, current: &CaseManifest, canceled: &AtomicBool) -> Result<History, Error> {
    let mut result = History::default();
    let current_number = decimal(&current.revision, false)?;
    for entry in std::fs::read_dir(root.join("history"))? {
        check_cancel(canceled)?;
        let entry = entry?;
        fs::plain(&entry.path(), true)?;
        let revision = entry
            .file_name()
            .into_string()
            .map_err(|_| invalid("Invalid history revision"))?;
        let number = decimal(&revision, false)?;
        let children = fs::children(&entry.path(), canceled)?;
        let mut has_manifest = false;
        for child in &children {
            fs::plain(&child.path(), false)?;
            let name = child.file_name();
            let name = name
                .to_str()
                .ok_or_else(|| invalid("Invalid historical member name"))?;
            if name == "manifest.json" {
                has_manifest = true;
            } else if name.starts_with(".case-manifest-") {
                result.remnants += 1;
            } else {
                return Err(invalid("Unexpected historical member"));
            }
        }
        // Interrupted prune and current/future staging are never committed history.
        if number == current_number {
            result.pending = true;
            continue;
        }
        if !has_manifest || number > current_number {
            result.remnants += usize::from(children.is_empty() || number > current_number);
            continue;
        }
        let bytes = fs::bytes(&entry.path().join("manifest.json"), canceled)?;
        let manifest = CaseManifest::parse(&bytes)?;
        if manifest.id != current.id || manifest.revision != revision {
            return Err(invalid("Invalid historical manifest"));
        }
        result.revisions.push(revision);
    }
    result
        .revisions
        .sort_by_key(|r| decimal(r, false).unwrap_or(0));
    Ok(result)
}
