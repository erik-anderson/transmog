//! Production case validation, bounded object snapshots and transactional working copies.
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};
use transmog_portable::{CaseManifest, PreparedCase, WorkingCase};
fn corpus() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../verification/fixtures/portable")
}
fn manifest(name: &str) -> CaseManifest {
    CaseManifest::parse(
        &std::fs::read(corpus().join("manifests").join(format!("{name}.json"))).unwrap(),
    )
    .unwrap()
}
fn prepare(value: &CaseManifest, stage: &Path) -> PreparedCase {
    PreparedCase::prepare(
        &value.encode().unwrap(),
        stage,
        |sha| {
            Ok(Box::new(File::open(
                corpus().join("objects/sha256").join(sha),
            )?))
        },
        &AtomicBool::new(false),
    )
    .unwrap()
}
fn next(case: &WorkingCase, stage: &Path) -> PreparedCase {
    let mut value = case.prepared().manifest().clone();
    value.revision = (value.revision.parse::<u64>().unwrap() + 1).to_string();
    value.notes[0].text.push_str(" Edited.");
    PreparedCase::prepare(
        &value.encode().unwrap(),
        stage,
        |sha| Ok(Box::new(case.prepared().open_object(sha)?)),
        &AtomicBool::new(false),
    )
    .unwrap()
}
#[test]
fn saved_comparisons_validate_membership_corrections_and_representation_without_trusting_findings()
{
    use transmog_portable::{
        CaseComparison, ComparisonPair, ComparisonSettings, EvidenceReference,
    };
    let mut value = manifest("source-collision");
    let refs = value
        .sources
        .iter()
        .map(|s| EvidenceReference {
            artifact_sha256: s.artifact_sha256.clone(),
            source_key: s.source_key.clone(),
            exchange_id: Some("original".into()),
            occurrence: "0".into(),
            boundary: "client-response".into(),
        })
        .collect::<Vec<_>>();
    value.comparisons = vec![CaseComparison {
        id: "saved-comparison".into(),
        label: "Working / failing".into(),
        kind: "captures".into(),
        engine: "future-engine/2".into(),
        left: vec![refs[0].clone()],
        right: vec![refs[1].clone()],
        request_boundary: "client-request".into(),
        settings: ComparisonSettings {
            excluded_headers: vec![],
            normalize_newlines: false,
            excluded_query_names: vec!["nonce".into()],
            request_headers: vec![],
            request_body_digest: false,
        },
        corrections: vec![ComparisonPair {
            left: Some(refs[0].clone()),
            right: Some(refs[1].clone()),
        }],
        recorded_summary: "Historical finding <script>inert</script>".into(),
    }];
    // Unknown engine versions remain inspectable; execution adapters must reject recomputation.
    assert_eq!(
        CaseManifest::parse(&value.encode().unwrap()).unwrap(),
        value
    );
    let mut invalid = value.clone();
    invalid.comparisons[0].left.push(refs[0].clone());
    assert!(invalid.encode().is_err());
    invalid = value.clone();
    invalid.comparisons[0].left[0].boundary = "upstream-response".into();
    assert!(invalid.encode().is_err());
    invalid = value.clone();
    invalid.comparisons[0].corrections[0].right = Some(refs[0].clone());
    assert!(invalid.encode().is_err());
    invalid = value.clone();
    let repeated = invalid.comparisons[0].corrections[0].clone();
    invalid.comparisons[0].corrections.push(repeated);
    assert!(invalid.encode().is_err());
    invalid = value.clone();
    invalid.comparisons[0].settings.normalize_newlines = true;
    assert!(invalid.encode().is_err());
    invalid = value.clone();
    invalid.comparisons[0].left[0].artifact_sha256 = "a".repeat(64);
    assert!(invalid.encode().is_err());
    invalid = value.clone();
    invalid.comparisons[0].kind = "exchange".into();
    assert!(invalid.encode().is_err());

    let template = value.comparisons[0].clone();
    for i in 1..17 {
        value.comparisons.push(CaseComparison {
            id: format!("saved-{i}"),
            ..template.clone()
        });
    }
    value.comparisons[0].label = "x".repeat(513);
    value.comparisons[0]
        .left
        .extend((1..=10_000).map(|i| EvidenceReference {
            occurrence: i.to_string(),
            ..refs[0].clone()
        }));
    assert_eq!(
        CaseManifest::parse(&value.encode().unwrap()).unwrap(),
        value
    );
}
#[test]
fn production_case_reader_verifies_the_current_corpus_and_keeps_availability_distinct() {
    let stage = tempfile::tempdir().unwrap();
    for name in [
        "simple-css",
        "source-collision",
        "coded-duplicate-headers",
        "network-context",
        "sensitive-notes",
        "encrypted-capture",
        "derived-evidence",
        "missing-asset",
        "linked-file-changed",
        "future-optional",
    ] {
        let value = manifest(name);
        let inventory = value.inventory().unwrap();
        assert!(inventory.sources > 0);
        let prepared = prepare(&value, stage.path());
        assert_eq!(prepared.manifest(), &value);
        for object in &value.objects {
            let mut bytes = Vec::new();
            prepared
                .open_object(&object.sha256)
                .unwrap()
                .read_to_end(&mut bytes)
                .unwrap();
            assert_eq!(transmog_portable::sha256(&bytes), object.sha256);
        }
    }
    assert_eq!(std::fs::read_dir(stage.path()).unwrap().count(), 0);
    let missing = manifest("missing-asset");
    let inventory = missing.inventory().unwrap();
    assert!(inventory.missing_dependencies > 0);
    assert!(inventory.experiments[0].known_variants);
    assert_eq!(inventory.experiments[0].state, "unavailable");
    assert!(
        missing
            .rules_for_import(&["experiment-css".into()], false)
            .is_err()
    );
    let future = manifest("future-optional");
    let inventory = future.inventory().unwrap();
    assert!(inventory.experiments[0].known_variants);
    assert_eq!(inventory.experiments[0].state, "ready-for-explicit-import");
    assert!(!inventory.experiments[1].known_variants);
    assert_eq!(
        future.inventory().unwrap().experiments[1].state,
        "unavailable"
    );
    assert!(
        future
            .rules_for_import(&["future-optional".into()], false)
            .is_err()
    );
    assert!(
        future
            .rules_for_import(&["experiment-css".into()], false)
            .is_ok()
    );
    let run = manifest("linked-file-changed");
    assert_ne!(
        run.runs[0].responses[0].body.sha256,
        run.assets[0].body.sha256
    );
    for name in ["future-version", "future-required"] {
        assert!(matches!(
            CaseManifest::parse(
                &std::fs::read(corpus().join("manifests").join(format!("{name}.json"))).unwrap()
            ),
            Err(transmog_portable::Error::Unsupported(_))
        ));
    }
}
#[test]
fn partial_import_keeps_only_selected_notes_and_rule_origins() {
    let mut value = manifest("simple-css");
    let mut other = value.experiments[0].clone();
    other["id"] = "other-set".into();
    other["variants"][1]["revisions"][0]["rules"][0]["id"] = "other-rule".into();
    value.experiments.push(other);
    let notes = "transmog.response-set-notes";
    let origins = "transmog.rule-origins";
    value.extensions.insert(
        notes.into(),
        serde_json::json!({
            "experiment-css": "keep", "other-set": "private".repeat(8192)
        }),
    );
    value.extensions.insert(
        origins.into(),
        serde_json::json!({
            "rule-css": {"originalRuleId":"one"}, "other-rule": {"originalRuleId":"two"}
        }),
    );
    value
        .extensions
        .insert("future.data".into(), serde_json::json!({"other-set":true}));

    let selected = value
        .rules_for_import(&["experiment-css".into()], false)
        .unwrap();
    assert_eq!(
        selected.extensions[notes],
        serde_json::json!({"experiment-css":"keep"})
    );
    assert_eq!(
        selected.extensions[origins],
        serde_json::json!({"rule-css":{"originalRuleId":"one"}})
    );
    assert_eq!(
        selected.extensions["future.data"],
        value.extensions["future.data"]
    );
    let empty = value.rules_for_import(&[], false).unwrap();
    assert!(!empty.extensions.contains_key(notes));
    assert!(!empty.extensions.contains_key(origins));
    let both = value
        .rules_for_import(&["other-set".into(), "experiment-css".into()], false)
        .unwrap();
    assert_eq!(both.extensions, value.extensions);
}

#[test]
fn source_dependency_lengths_must_match_the_included_capture() {
    for name in ["simple-css", "encrypted-capture"] {
        let mut value = manifest(name);
        let digest = &value.sources[0].artifact_sha256;
        let capture = value.objects.iter().find(|o| &o.sha256 == digest).unwrap();
        value.sources[0].dependency.bytes = Some(capture.bytes.clone());
        assert_eq!(
            CaseManifest::parse(&value.encode().unwrap()).unwrap(),
            value
        );
        value.sources[0].dependency.bytes = Some(u64::MAX.to_string());
        assert!(CaseManifest::parse(&serde_json::to_vec(&value).unwrap()).is_err());
    }
}

#[test]
fn missing_run_bodies_are_reported_separately_from_current_assets() {
    let mut value = manifest("linked-file-changed");
    let before = value.inventory().unwrap();
    let body = &mut value.runs[0].responses[0].body;
    body.state = "not-exported".into();
    body.reason = Some("Earlier bytes omitted".into());
    body.expected_sha256 = body.sha256.take();
    body.bytes = None;
    value
        .objects
        .retain(|o| Some(&o.sha256) != body.expected_sha256.as_ref());
    let reopened = CaseManifest::parse(&value.encode().unwrap()).unwrap();
    let after = reopened.inventory().unwrap();
    assert_eq!(after.missing_dependencies, before.missing_dependencies + 1);
    assert_eq!(after.experiments, before.experiments);
    assert!(
        reopened
            .rules_for_import(&["experiment-css".into()], false)
            .is_ok()
    );
}

#[test]
fn run_body_metadata_must_agree_with_its_availability() {
    let mut value = manifest("linked-file-changed");
    let body = &mut value.runs[0].responses[0].body;
    body.expected_sha256 = Some("0".repeat(64));
    assert!(value.encode().is_err());

    let body = &mut value.runs[0].responses[0].body;
    body.state = "missing".into();
    body.reason = Some("Unavailable".into());
    body.expected_sha256 = None;
    assert!(value.encode().is_err());

    let body = &mut value.runs[0].responses[0].body;
    body.sha256 = None;
    body.bytes = None;
    body.expected_sha256 = Some("invalid".into());
    assert!(value.encode().is_err());
}

#[test]
fn repeated_runs_require_the_exact_source_and_selected_revision() {
    let mut value = manifest("linked-file-changed");
    let template = value.runs[0].clone();
    for index in 1..=1024 {
        let mut run = template.clone();
        run.id = format!("repeated-{index}");
        value.runs.push(run);
    }
    assert_eq!(value.inventory().unwrap().runs, 1025);
    let last = value.runs.len() - 1;
    value.runs[last].revision = u64::MAX.to_string();
    assert!(value.inventory().is_err());
    value.runs[last].revision = template.revision;
    value.runs[last].responses[0].source.source_key = "another-source".into();
    assert!(value.inventory().is_err());
}

#[test]
fn working_copy_saves_history_rejects_stale_writers_and_pins_owned_objects() {
    let root = tempfile::tempdir().unwrap();
    let stage = tempfile::tempdir().unwrap();
    let path = root.path().join("café case");
    let mut first = WorkingCase::create(
        prepare(&manifest("network-context"), stage.path()),
        &path,
        &AtomicBool::new(false),
    )
    .unwrap();
    let mut second = WorkingCase::open(&path, stage.path(), &AtomicBool::new(false)).unwrap();
    first
        .save(next(&first, stage.path()), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(first.history(), ["1"]);
    let original = first
        .open_revision("1", stage.path(), &AtomicBool::new(false))
        .unwrap();
    assert!(!original.manifest().notes[0].text.ends_with(" Edited."));
    assert!(
        second
            .save(next(&second, stage.path()), &AtomicBool::new(false))
            .is_err()
    );
    let reopened = WorkingCase::open(&path, stage.path(), &AtomicBool::new(false)).unwrap();
    assert_eq!(reopened.prepared().manifest().revision, "2");
    let hash = std::fs::read(path.join("manifest.json")).unwrap();
    assert!(
        first
            .save(next(&first, stage.path()), &AtomicBool::new(true))
            .is_err()
    );
    assert_eq!(std::fs::read(path.join("manifest.json")).unwrap(), hash);
    first.prune_history(&["1".into()]).unwrap();
    assert_eq!(first.history(), [] as [String; 0]);
    assert!(
        WorkingCase::create(
            prepare(&manifest("simple-css"), stage.path()),
            &path,
            &AtomicBool::new(false)
        )
        .is_err()
    );
    std::fs::remove_dir_all(&path).unwrap();
    assert!(
        first
            .prepared()
            .open_object(&first.prepared().manifest().objects[0].sha256)
            .is_ok()
    );
}
#[test]
fn saving_a_revision_that_drops_an_attachment_preserves_the_previous_evidence() {
    let root = tempfile::tempdir().unwrap();
    let stage = tempfile::tempdir().unwrap();
    let path = root.path().join("case");
    let flag = AtomicBool::new(false);
    let original = manifest("network-context");
    let mut case = WorkingCase::create(prepare(&original, stage.path()), &path, &flag).unwrap();
    let digest = original.contexts[0].content.sha256.as_ref().unwrap();
    let object = path.join("objects/sha256").join(digest);
    let mut updated = original.clone();
    updated.revision = "2".into();
    updated.contexts.clear();
    updated.objects.retain(|o| o.role != "context");

    // Never overwrite a damaged copy under an existing digest.
    std::fs::write(&object, b"corrupt").unwrap();
    assert!(case.save(prepare(&updated, stage.path()), &flag).is_err());
    assert_eq!(std::fs::read(&object).unwrap(), b"corrupt");
    assert_eq!(case.prepared().manifest(), &original);
    assert!(!path.join("history/1").exists());

    // A missing object can be restored from the independent verified snapshot.
    std::fs::remove_file(&object).unwrap();
    case.save(prepare(&updated, stage.path()), &flag).unwrap();
    drop(case);
    let reopened = WorkingCase::open(&path, stage.path(), &flag).unwrap();
    assert_eq!(reopened.prepared().manifest(), &updated);
    let previous = reopened.open_revision("1", stage.path(), &flag).unwrap();
    assert_eq!(previous.manifest(), &original);
}

#[test]
fn retrying_a_save_reconciles_recovery_artifacts_with_committed_history() {
    let root = tempfile::tempdir().unwrap();
    let stage = tempfile::tempdir().unwrap();
    let path = root.path().join("case");
    let flag = AtomicBool::new(false);
    WorkingCase::create(prepare(&manifest("simple-css"), stage.path()), &path, &flag).unwrap();
    let pending = path.join("history/1");
    std::fs::create_dir(&pending).unwrap();
    std::fs::copy(path.join("manifest.json"), pending.join("manifest.json")).unwrap();
    std::fs::write(path.join(".case-manifest-interrupted"), b"partial").unwrap();
    std::fs::write(pending.join(".case-manifest-unfinished"), b"partial").unwrap();
    let mut case = WorkingCase::open(&path, stage.path(), &flag).unwrap();
    assert_eq!(case.recovery_artifacts(), 3);
    case.save(next(&case, stage.path()), &flag).unwrap();
    let reopened = WorkingCase::open(&path, stage.path(), &flag).unwrap();
    assert_eq!(reopened.recovery_artifacts(), 2);
    assert_eq!(case.recovery_artifacts(), reopened.recovery_artifacts());
    assert_eq!(case.history(), reopened.history());
}

#[test]
fn malformed_reference_and_corruption_never_publish_a_partial_case() {
    let root = tempfile::tempdir().unwrap();
    let stage = tempfile::tempdir().unwrap();
    let mut value = manifest("simple-css");
    value.notes[0].source.as_mut().unwrap().artifact_sha256 = "f".repeat(64);
    assert!(value.encode().is_err());
    let value = manifest("simple-css");
    assert!(
        PreparedCase::prepare(
            &value.encode().unwrap(),
            stage.path(),
            |_| Ok(Box::new(std::io::Cursor::new(b"bad"))),
            &AtomicBool::new(false)
        )
        .is_err()
    );
    assert_eq!(std::fs::read_dir(stage.path()).unwrap().count(), 0);
    let path = root.path().join("case");
    WorkingCase::create(
        prepare(&value, stage.path()),
        &path,
        &AtomicBool::new(false),
    )
    .unwrap();
    std::fs::write(
        path.join("objects/sha256").join(&value.objects[0].sha256),
        b"tampered",
    )
    .unwrap();
    assert!(WorkingCase::open(&path, stage.path(), &AtomicBool::new(false)).is_err());
}
#[test]
fn owned_staging_remnants_are_reported_without_becoming_a_manifest() {
    let root = tempfile::tempdir().unwrap();
    let stage = tempfile::tempdir().unwrap();
    let path = root.path().join("case");
    WorkingCase::create(
        prepare(&manifest("simple-css"), stage.path()),
        &path,
        &AtomicBool::new(false),
    )
    .unwrap();
    std::fs::write(path.join(".case-manifest-interrupted"), b"not JSON").unwrap();
    let reopened = WorkingCase::open(&path, stage.path(), &AtomicBool::new(false)).unwrap();
    assert_eq!(reopened.recovery_artifacts(), 1);
    assert_eq!(reopened.prepared().manifest().revision, "1");
    std::fs::create_dir(path.join("history/1")).unwrap();
    let recovered = WorkingCase::open(&path, stage.path(), &AtomicBool::new(false)).unwrap();
    assert_eq!(recovered.history(), [] as [String; 0]);
    assert_eq!(recovered.recovery_artifacts(), 2);
    std::fs::write(
        path.join("history/1/manifest.json"),
        b"interrupted history write",
    )
    .unwrap();
    assert!(WorkingCase::open(&path, stage.path(), &AtomicBool::new(false)).is_ok());
    std::fs::write(path.join("unexpected.txt"), b"foreign").unwrap();
    assert!(WorkingCase::open(&path, stage.path(), &AtomicBool::new(false)).is_err());
}
#[cfg(windows)]
#[test]
fn blocked_manifest_replacement_preserves_current_case_and_can_retry() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let root = tempfile::tempdir().unwrap();
    let stage = tempfile::tempdir().unwrap();
    let path = root.path().join("case");
    let mut case = WorkingCase::create(
        prepare(&manifest("simple-css"), stage.path()),
        &path,
        &AtomicBool::new(false),
    )
    .unwrap();
    let bytes = std::fs::read(path.join("manifest.json")).unwrap();
    let held = File::options()
        .read(true)
        .share_mode(3)
        .open(path.join("manifest.json"))
        .unwrap();
    assert!(
        case.save(next(&case, stage.path()), &AtomicBool::new(false))
            .is_err()
    );
    assert_eq!(std::fs::read(path.join("manifest.json")).unwrap(), bytes);
    assert_eq!(case.recovery_artifacts(), 1);
    drop(held);
    assert_eq!(
        WorkingCase::open(&path, stage.path(), &AtomicBool::new(false))
            .unwrap()
            .prepared()
            .manifest()
            .revision,
        "1"
    );
    case.save(next(&case, stage.path()), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(case.prepared().manifest().revision, "2");
    assert_eq!(case.recovery_artifacts(), 0);
}
#[test]
fn pruning_a_batch_with_recovery_data_keeps_every_revision() {
    let root = tempfile::tempdir().unwrap();
    let stage = tempfile::tempdir().unwrap();
    let path = root.path().join("case");
    let flag = AtomicBool::new(false);
    let mut case =
        WorkingCase::create(prepare(&manifest("simple-css"), stage.path()), &path, &flag).unwrap();
    for _ in 0..2 {
        case.save(next(&case, stage.path()), &flag).unwrap();
    }
    std::fs::write(path.join("history/2/.case-manifest-unfinished"), b"partial").unwrap();
    assert!(case.prune_history(&["1".into(), "2".into()]).is_err());
    assert_eq!(case.recovery_artifacts(), 1);
    let reopened = WorkingCase::open(&path, stage.path(), &flag).unwrap();
    assert_eq!(reopened.history(), ["1", "2"]);
    assert_eq!(reopened.recovery_artifacts(), 1);
}

#[test]
fn canceled_working_operations_stop_before_creating_history_or_scanning_files() {
    let root = tempfile::tempdir().unwrap();
    let stage = tempfile::tempdir().unwrap();
    let path = root.path().join("case");
    let flag = AtomicBool::new(true);
    let mut case = WorkingCase::create(
        prepare(&manifest("simple-css"), stage.path()),
        &path,
        &AtomicBool::new(false),
    )
    .unwrap();
    let updated = next(&case, stage.path());
    assert!(matches!(
        case.save(updated, &flag),
        Err(transmog_portable::Error::Canceled)
    ));
    assert!(!path.join(".case.lock").exists());
    assert_eq!(std::fs::read_dir(path.join("history")).unwrap().count(), 0);
    std::fs::write(path.join("unexpected"), b"foreign").unwrap();
    assert!(matches!(
        WorkingCase::open(&path, stage.path(), &flag),
        Err(transmog_portable::Error::Canceled)
    ));
}

#[test]
fn history_grows_past_32_revisions_and_pruning_remains_explicit() {
    let root = tempfile::tempdir().unwrap();
    let stage = tempfile::tempdir().unwrap();
    let path = root.path().join("case");
    let mut case = WorkingCase::create(
        prepare(&manifest("simple-css"), stage.path()),
        &path,
        &AtomicBool::new(false),
    )
    .unwrap();
    for _ in 0..33 {
        case.save(next(&case, stage.path()), &AtomicBool::new(false))
            .unwrap();
    }
    assert_eq!(case.history().len(), 33);
    assert_eq!(case.prepared().manifest().revision, "34");
    drop(case);
    let mut case = WorkingCase::open(&path, stage.path(), &AtomicBool::new(false)).unwrap();
    assert_eq!(case.history().len(), 33);
    case.prune_history(&["1".into()]).unwrap();
    case.save(next(&case, stage.path()), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(case.prepared().manifest().revision, "35");
    std::fs::create_dir(path.join("history/1")).unwrap();
    let reopened = WorkingCase::open(&path, stage.path(), &AtomicBool::new(false)).unwrap();
    assert_eq!(reopened.history().len(), 33);
    assert_eq!(reopened.recovery_artifacts(), 1);
}

#[test]
fn large_case_objects_stream_in_bounded_chunks() {
    use sha2::{Digest as _, Sha256};
    struct Zeros {
        remaining: usize,
    }
    impl Read for Zeros {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            assert!(buffer.len() <= 128 * 1024);
            let count = buffer.len().min(self.remaining);
            buffer[..count].fill(0);
            self.remaining -= count;
            Ok(count)
        }
    }
    let length = 17 * 1024 * 1024;
    let mut hash = Sha256::new();
    let zeros = vec![0_u8; 128 * 1024];
    for _ in 0..136 {
        hash.update(&zeros);
    }
    let digest = hex::encode(hash.finalize());
    let original = manifest("simple-css");
    let prior = &original.sources[0].artifact_sha256;
    let bytes = String::from_utf8(original.encode().unwrap())
        .unwrap()
        .replace(prior, &digest);
    let mut value: serde_json::Value = serde_json::from_str(&bytes).unwrap();
    value["objects"][0]["bytes"] = length.to_string().into();
    let value = CaseManifest::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
    let stage = tempfile::tempdir().unwrap();
    let case = PreparedCase::prepare(
        &value.encode().unwrap(),
        stage.path(),
        |sha| {
            if sha == digest {
                Ok(Box::new(Zeros { remaining: length }) as Box<dyn Read + Send>)
            } else {
                Ok(Box::new(File::open(
                    corpus().join("objects/sha256").join(sha),
                )?))
            }
        },
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(
        case.open_object(&digest).unwrap().metadata().unwrap().len(),
        length as u64
    );
}

#[cfg(unix)]
#[test]
fn object_and_directory_links_are_rejected() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let stage = tempfile::tempdir().unwrap();
    let path = root.path().join("case");
    let value = manifest("simple-css");
    WorkingCase::create(
        prepare(&value, stage.path()),
        &path,
        &AtomicBool::new(false),
    )
    .unwrap();
    let object = path.join("objects/sha256").join(&value.objects[0].sha256);
    std::fs::remove_file(&object).unwrap();
    symlink(
        corpus()
            .join("objects/sha256")
            .join(&value.objects[0].sha256),
        &object,
    )
    .unwrap();
    assert!(WorkingCase::open(&path, stage.path(), &AtomicBool::new(false)).is_err());
}
