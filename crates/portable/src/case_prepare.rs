use crate::{CaseInventory, CaseManifest, Collection, Error, Experiment, invalid};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Read,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

impl CaseManifest {
    /// Parses a revision-0 case without resolving paths or executing content.
    /// # Errors
    /// Rejects malformed structure, references and unsupported mandatory requirements.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        Self::from_value(crate::strict_json::read(bytes)?)
    }
    pub(crate) fn from_value(value: serde_json::Value) -> Result<Self, Error> {
        if value.get("format").and_then(serde_json::Value::as_str) != Some("transmog-investigation")
            || value
                .get("schemaVersion")
                .and_then(serde_json::Value::as_u64)
                != Some(0)
            || value.get("kind").and_then(serde_json::Value::as_str) != Some("case")
        {
            return Err(Error::Unsupported(
                "Expected revision-0 case manifest".into(),
            ));
        }
        let result: Self = serde_json::from_value(value)?;
        crate::case_validate::check(&result)?;
        Ok(result)
    }
    /// Serializes validated case metadata.
    /// # Errors
    /// Returns structural, semantic, capability or encoding failures.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        crate::case_validate::check(self)?;
        crate::prepare::encode_json(self)
    }
    /// Inventories availability without claiming browser execution or complete evidence.
    /// # Errors
    /// Rejects invalid metadata before reporting inventory.
    pub fn inventory(&self) -> Result<CaseInventory, Error> {
        let experiments = crate::case_validate::check(self)?;
        let object_bytes = self.objects.iter().try_fold(0_u64, |sum, o| {
            sum.checked_add(crate::decimal(&o.bytes, true)?)
                .ok_or_else(|| invalid("Case length overflow"))
        })?;
        Ok(CaseInventory {
            sources: self.sources.len(),
            notes: self.notes.len(),
            contexts: self.contexts.len(),
            runs: self.runs.len(),
            object_bytes: object_bytes.to_string(),
            experiments,
            missing_dependencies: self
                .assets
                .iter()
                .filter(|a| a.body.state != "present")
                .count()
                + self
                    .sources
                    .iter()
                    .filter(|s| s.dependency.state != "present")
                    .count()
                + self
                    .contexts
                    .iter()
                    .filter(|c| c.content.state != "present")
                    .count()
                + self
                    .runs
                    .iter()
                    .flat_map(|run| &run.responses)
                    .filter(|response| response.body.state != "present")
                    .count(),
            incomplete_sources: self
                .sources
                .iter()
                .filter(|s| s.evidence_completeness != "complete")
                .count(),
        })
    }
    /// Selects complete supported rule content for a separate reviewed disabled import.
    /// # Errors
    /// Rejects unknown selections, opaque semantics or unavailable asset dependencies.
    pub fn rules_for_import(&self, ids: &[String], ordinary: bool) -> Result<Collection, Error> {
        crate::case_validate::check(self)?;
        self.select_rules(ids, ordinary)
    }
    pub(crate) fn rule_metadata(&self) -> Collection {
        Collection {
            format: self.format.clone(),
            schema_version: self.schema_version,
            kind: "rules".into(),
            id: self.id.clone(),
            revision: self.revision.clone(),
            title: self.title.clone(),
            created_at: self.created_at.clone(),
            producer: self.producer.clone(),
            required_features: vec![],
            objects: vec![],
            assets: vec![],
            rules: vec![],
            experiments: vec![],
            extensions: serde_json::Map::new(),
        }
    }

    fn select_rules(&self, ids: &[String], ordinary: bool) -> Result<Collection, Error> {
        let mut result = self.rule_metadata();
        result.rules = if ordinary { self.rules.clone() } else { vec![] };
        let experiments = self
            .experiments
            .iter()
            .filter_map(|e| Some((e["id"].as_str()?, e)))
            .collect::<BTreeMap<_, _>>();
        let mut selected = BTreeSet::new();
        for id in ids {
            if !selected.insert(id.as_str()) {
                return Err(invalid("Duplicate selected response set"));
            }
            let value = experiments
                .get(id.as_str())
                .copied()
                .ok_or_else(|| invalid("Selected response set is not included"))?;
            if !crate::case_validate::supported(value) {
                return Err(Error::Unsupported("Opaque response set semantics".into()));
            }
            result
                .experiments
                .push(serde_json::from_value::<Experiment>(value.clone())?);
        }
        let mut rules = BTreeSet::new();
        let mut references = BTreeSet::new();
        for rule in result
            .rules
            .iter()
            .chain(result.experiments.iter().flat_map(|e| {
                e.variants
                    .iter()
                    .flat_map(|v| v.revisions.iter().flat_map(|r| &r.rules))
            }))
        {
            rules.insert(rule.id.as_str());
            if rule.kind == "auto-response" {
                references.insert((
                    rule.action["assetId"].as_str().unwrap_or(""),
                    rule.action["revision"].as_str().unwrap_or(""),
                ));
            }
        }
        // The case may include private notes for sets that were left unchecked.
        // Scope known per-identity metadata while preserving opaque extensions.
        for (key, value) in &self.extensions {
            let included = match key.as_str() {
                "transmog.response-set-notes" => &selected,
                "transmog.rule-origins" => &rules,
                _ => {
                    result.extensions.insert(key.clone(), value.clone());
                    continue;
                }
            };
            if let Some(entries) = value.as_object() {
                let filtered = entries
                    .iter()
                    .filter(|(id, _)| included.contains(id.as_str()))
                    .map(|(id, entry)| (id.clone(), entry.clone()))
                    .collect::<serde_json::Map<_, _>>();
                if !filtered.is_empty() {
                    result.extensions.insert(key.clone(), filtered.into());
                }
            }
        }
        result.assets = self
            .assets
            .iter()
            .filter(|a| references.contains(&(a.id.as_str(), a.revision.as_str())))
            .cloned()
            .collect();
        if result.assets.iter().any(|a| a.body.state != "present") {
            return Err(invalid("Selected response set has an unavailable asset"));
        }
        let digests = result
            .assets
            .iter()
            .filter_map(|a| a.body.sha256.as_ref())
            .collect::<BTreeSet<_>>();
        result.objects = self
            .objects
            .iter()
            .filter(|o| digests.contains(&o.sha256))
            .cloned()
            .collect();
        result.encode()?;
        Ok(result)
    }
}

/// Owns verified object snapshots independently of the original directory or archive.
#[derive(Debug)]
pub struct PreparedCase {
    manifest: CaseManifest,
    staging: tempfile::TempDir,
    digests: std::collections::BTreeSet<String>,
}
impl PreparedCase {
    /// Freezes all declared objects with bounded reads and exact integrity checks.
    /// # Errors
    /// Invalid metadata, missing/corrupt objects, cancellation or I/O remove owned staging.
    pub fn prepare(
        bytes: &[u8],
        parent: &Path,
        mut open: impl FnMut(&str) -> Result<Box<dyn Read + Send>, Error>,
        canceled: &AtomicBool,
    ) -> Result<Self, Error> {
        check_cancel(canceled)?;
        let manifest = CaseManifest::parse(bytes)?;
        let staging = tempfile::Builder::new()
            .prefix(".case-objects-")
            .tempdir_in(parent)?;
        for object in &manifest.objects {
            check_cancel(canceled)?;
            let mut output = File::create(staging.path().join(&object.sha256))?;
            crate::prepare::copy_object(open(&object.sha256)?, &mut output, object, canceled)?;
            output.sync_all()?;
            if object.role == "context"
                && (object.media_type == "application/json"
                    || object.media_type.starts_with("text/"))
            {
                let content =
                    read_metadata(File::open(staging.path().join(&object.sha256))?, canceled)?;
                if object.media_type == "application/json" {
                    crate::strict_json::read(&content)?;
                } else {
                    std::str::from_utf8(&content)
                        .map_err(|_| invalid("Context text is not UTF-8"))?;
                }
            }
        }
        check_cancel(canceled)?;
        let digests = manifest.objects.iter().map(|o| o.sha256.clone()).collect();
        Ok(Self {
            manifest,
            staging,
            digests,
        })
    }
    /// Validated source definitions and authored intent; inspection never activates them.
    pub fn manifest(&self) -> &CaseManifest {
        &self.manifest
    }
    /// Opens only a declared owned object, without interpreting a foreign path.
    /// # Errors
    /// Rejects undeclared objects or unavailable owned storage.
    pub fn open_object(&self, digest: &str) -> Result<File, Error> {
        if !self.digests.contains(digest) {
            return Err(invalid("Undeclared case object"));
        }
        Ok(File::open(self.staging.path().join(digest))?)
    }
}
pub(crate) fn read_metadata(mut input: File, canceled: &AtomicBool) -> Result<Vec<u8>, Error> {
    let mut result = Vec::new();
    let mut buffer = vec![0; 128 * 1024];
    loop {
        check_cancel(canceled)?;
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        result.extend_from_slice(&buffer[..count]);
    }
    Ok(result)
}
pub(crate) fn check_cancel(canceled: &AtomicBool) -> Result<(), Error> {
    if canceled.load(Ordering::Acquire) {
        Err(Error::Canceled)
    } else {
        Ok(())
    }
}
