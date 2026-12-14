use crate::{
    CaseManifest, Collection, Error, Experiment, ExperimentAvailability, Object, decimal, invalid,
    valid_digest, valid_id,
};
use std::collections::{BTreeMap, BTreeSet};

type Sources<'a> = BTreeSet<(&'a str, &'a str)>;

pub(crate) fn check(value: &CaseManifest) -> Result<Vec<ExperimentAvailability>, Error> {
    if value.format != "transmog-investigation" || value.schema_version != 0 || value.kind != "case"
    {
        return Err(Error::Unsupported("Expected revision-0 case".into()));
    }
    for feature in &value.required_features {
        if !matches!(
            feature.as_str(),
            "native-evidence/1"
                | "response-assets/1"
                | "header-edits/1"
                | "literal-response/1"
                | "context-objects/1"
                | "comparisons/1"
        ) {
            return Err(Error::Unsupported(feature.clone()));
        }
    }
    unique(value.sources.iter().map(|s| s.id.as_str()))?;
    unique(value.notes.iter().map(|n| n.id.as_str()))?;
    unique(value.markers.iter().map(|n| n.id.as_str()))?;
    unique(value.contexts.iter().map(|n| n.id.as_str()))?;
    unique(value.runs.iter().map(|n| n.id.as_str()))?;
    let mut objects = BTreeMap::new();
    let mut total = 0_u64;
    for object in &value.objects {
        let bytes = decimal(&object.bytes, true)?;
        total = total
            .checked_add(bytes)
            .ok_or_else(|| invalid("Case object lengths overflow"))?;
        if !matches!(
            object.role.as_str(),
            "capture" | "response-body" | "context" | "script-source"
        ) {
            return Err(Error::Unsupported("Unknown object role".into()));
        }
        if !valid_digest(&object.sha256) || objects.insert(object.sha256.as_str(), object).is_some()
        {
            return Err(invalid("Invalid/duplicate case object"));
        }
    }
    let sources = source_inventory(value, &objects)?;
    note_inventory(value, &sources)?;
    context_inventory(value, &objects, &sources)?;
    for asset in &value.assets {
        if let Some(reference) = &asset.provenance.captured_source {
            evidence(&sources, reference)?;
        }
    }
    // Validate native rules against declared assets even when the evidence is missing.
    let base = validation_collection(value, &objects)?;
    let availability = experiments(value, base)?;
    run_inventory(value, &objects, &sources)?;
    comparison_inventory(value, &sources)?;
    Ok(availability)
}

fn comparison_inventory(value: &CaseManifest, sources: &Sources<'_>) -> Result<(), Error> {
    unique(value.comparisons.iter().map(|c| c.id.as_str()))?;
    for c in &value.comparisons {
        if !matches!(c.kind.as_str(), "exchange" | "captures")
            || c.engine.is_empty()
            || (c.kind == "exchange"
                && (c.left.len() != 1 || c.right.len() != 1 || !c.corrections.is_empty()))
            || !matches!(
                c.request_boundary.as_str(),
                "client-request" | "upstream-request"
            )
        {
            return Err(invalid("Invalid saved comparison"));
        }
        let settings = &c.settings;
        if (c.kind == "captures"
            && (c.request_boundary != "client-request"
                || !settings.excluded_headers.is_empty()
                || settings.normalize_newlines
                || c.left
                    .iter()
                    .chain(&c.right)
                    .any(|r| r.boundary != "client-response")))
            || (c.kind == "exchange"
                && (!settings.excluded_query_names.is_empty()
                    || !settings.request_headers.is_empty()
                    || settings.request_body_digest))
            || settings
                .excluded_headers
                .iter()
                .chain(&settings.request_headers)
                .any(|name| !name.is_ascii())
        {
            return Err(invalid("Unsupported comparison representation/settings"));
        }
        for names in [
            &settings.excluded_headers,
            &settings.excluded_query_names,
            &settings.request_headers,
        ] {
            if names
                .iter()
                .any(|s| s.is_empty() || s.contains(['\r', '\n', '\0']))
            {
                return Err(invalid("Invalid saved comparison settings"));
            }
        }
        let mut sides = [BTreeSet::new(), BTreeSet::new()];
        for (refs, seen) in [&c.left, &c.right].into_iter().zip(&mut sides) {
            for r in refs {
                evidence(sources, r)?;
                if !matches!(r.boundary.as_str(), "client-response" | "upstream-response")
                    || !seen.insert(serde_json::to_string(r)?)
                {
                    return Err(invalid("Duplicate or invalid comparison subject"));
                }
            }
        }
        let mut used_left = BTreeSet::new();
        let mut used_right = BTreeSet::new();
        for pair in &c.corrections {
            if pair.left.is_none() && pair.right.is_none() {
                return Err(invalid("Empty pairing correction"));
            }
            if let Some(r) = &pair.left
                && (!sides[0].contains(&serde_json::to_string(r)?)
                    || !used_left.insert(serde_json::to_string(r)?))
            {
                return Err(invalid("Invalid left pairing correction"));
            }
            if let Some(r) = &pair.right
                && (!sides[1].contains(&serde_json::to_string(r)?)
                    || !used_right.insert(serde_json::to_string(r)?))
            {
                return Err(invalid("Invalid right pairing correction"));
            }
        }
    }
    Ok(())
}

fn experiments(
    value: &CaseManifest,
    mut base: Collection,
) -> Result<Vec<ExperimentAvailability>, Error> {
    unique(value.experiments.iter().map(|e| {
        e.get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
    }))?;
    // Validate the asset catalog once. Rebuilding a complete import for each
    // inventory row repeatedly copied and encoded unrelated assets and extensions.
    let resolver = crate::validate::collection(&base)?;
    let missing = value
        .assets
        .iter()
        .filter(|a| a.body.state != "present")
        .map(|a| (a.id.as_str(), a.revision.as_str()))
        .collect::<BTreeSet<_>>();
    let mut inventory = Vec::with_capacity(value.experiments.len());
    let ordinary = std::mem::take(&mut base.rules);
    let mut supported_sets = Vec::new();
    for experiment in &value.experiments {
        let kind = experiment
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| invalid("Response set kind is required"))?;
        if kind.is_empty()
            || !experiment
                .get("requiredFeatures")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|features| {
                    features
                        .iter()
                        .all(|f| f.as_str().is_some_and(|s| !s.is_empty()))
                })
        {
            return Err(invalid("Invalid response set capability declaration"));
        }
        let id = experiment["id"]
            .as_str()
            .ok_or_else(|| invalid("Missing response set ID"))?
            .to_owned();
        let mut known_variants = false;
        let reason = if supported(experiment) {
            let typed: Experiment = serde_json::from_value(experiment.clone())?;
            let unavailable = typed
                .variants
                .iter()
                .flat_map(|v| &v.revisions)
                .flat_map(|r| &r.rules)
                .any(|r| {
                    missing.contains(&(
                        r.action["assetId"].as_str().unwrap_or(""),
                        r.action["revision"].as_str().unwrap_or(""),
                    ))
                });
            base.experiments.push(typed);
            match crate::validate::groups(&base, &resolver) {
                Ok(()) => {
                    known_variants = true;
                    supported_sets.append(&mut base.experiments);
                    unavailable.then(|| "Selected response set has an unavailable asset".to_owned())
                }
                Err(error @ Error::Unsupported(_)) => {
                    base.experiments.clear();
                    Some(error.to_string())
                }
                Err(error) => return Err(error),
            }
        } else {
            Some(Error::Unsupported("Opaque response set semantics".into()).to_string())
        };
        inventory.push(ExperimentAvailability {
            id,
            known_variants,
            state: if reason.is_none() {
                "ready-for-explicit-import"
            } else {
                "unavailable"
            }
            .into(),
            reason,
        });
    }
    // Check ownership and revision conflicts across all supported definitions.
    if supported_sets.len() > 1 || (!ordinary.is_empty() && !supported_sets.is_empty()) {
        base.rules = ordinary;
        base.experiments = supported_sets;
        crate::validate::groups(&base, &resolver)?;
    }
    Ok(inventory)
}
pub(crate) fn supported(value: &serde_json::Value) -> bool {
    value.get("kind").and_then(serde_json::Value::as_str) == Some("response-variants")
        && value
            .get("requiredFeatures")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|features| {
                features.iter().all(|f| {
                    matches!(
                        f.as_str(),
                        Some("response-assets/1" | "header-edits/1" | "literal-response/1")
                    )
                })
            })
}
// An omitted historical body may carry an expected digest, but cannot
// simultaneously claim to provide a stored object.
fn body_reference(body: &crate::Dependency) -> Result<Option<(&str, &str)>, Error> {
    availability(&body.state, body.reason.as_deref())?;
    if body.representation != "encoded-entity" {
        return Err(invalid("Invalid response body representation"));
    }
    if body.state == "present" {
        return match (&body.sha256, &body.bytes, &body.expected_sha256) {
            (Some(sha), Some(bytes), None) => Ok(Some((sha, bytes))),
            _ => Err(invalid(
                "Included response bodies require an exact digest and length",
            )),
        };
    }
    if body.sha256.is_some() || body.bytes.is_some() {
        return Err(invalid(
            "Unavailable response bodies cannot reference stored objects",
        ));
    }
    if body
        .expected_sha256
        .as_deref()
        .is_some_and(|s| !valid_digest(s))
    {
        return Err(invalid("Invalid expected response body digest"));
    }
    Ok(None)
}

fn validation_collection(
    value: &CaseManifest,
    declared: &BTreeMap<&str, &Object>,
) -> Result<Collection, Error> {
    let mut assets = value.assets.clone();
    let mut objects = BTreeMap::new();
    for asset in &mut assets {
        if let Some((sha, _)) = body_reference(&asset.body)? {
            let actual = declared
                .get(sha)
                .copied()
                .filter(|object| object.role == "response-body")
                .ok_or_else(|| invalid("Asset object is not declared"))?;
            objects.insert(actual.sha256.clone(), actual.clone());
        } else {
            let sha = "0".repeat(64);
            asset.body = crate::Dependency {
                state: "present".into(),
                sha256: Some(sha.clone()),
                bytes: Some("0".into()),
                reason: None,
                expected_sha256: None,
                representation: "encoded-entity".into(),
            };
            objects.insert(
                sha.clone(),
                Object {
                    sha256: sha,
                    bytes: "0".into(),
                    role: "response-body".into(),
                    media_type: "application/octet-stream".into(),
                },
            );
        }
    }
    Ok(Collection {
        objects: objects.into_values().collect(),
        assets,
        rules: value.rules.clone(),
        extensions: value.extensions.clone(),
        ..value.rule_metadata()
    })
}
fn evidence(sources: &Sources<'_>, reference: &crate::EvidenceReference) -> Result<(), Error> {
    source(sources, &reference.artifact_sha256, &reference.source_key)?;
    decimal(&reference.occurrence, true)?;
    if !matches!(
        reference.boundary.as_str(),
        "client-request" | "upstream-request" | "upstream-response" | "client-response"
    ) {
        return Err(invalid("Invalid evidence boundary/original identity"));
    }
    Ok(())
}
fn source(sources: &Sources<'_>, digest: &str, key: &str) -> Result<(), Error> {
    association(digest, key)?;
    if !sources.contains(&(digest, key)) {
        return Err(invalid("Unknown evidence source association"));
    }
    Ok(())
}
fn association(digest: &str, key: &str) -> Result<(), Error> {
    if !valid_digest(digest) || key.is_empty() {
        return Err(invalid("Invalid artifact/source identity"));
    }
    Ok(())
}
pub(crate) fn availability(state: &str, reason: Option<&str>) -> Result<(), Error> {
    match state {
        "present" if reason.is_none() => Ok(()),
        "missing" | "not-exported" | "unsupported" | "locked"
            if reason.is_some_and(|r| !r.is_empty()) =>
        {
            Ok(())
        }
        _ => Err(invalid(
            "Unavailable content requires an explicit state/reason",
        )),
    }
}
fn object(
    objects: &BTreeMap<&str, &Object>,
    digest: &str,
    role: &str,
    bytes: Option<&str>,
) -> Result<(), Error> {
    if !objects
        .get(digest)
        .is_some_and(|o| o.role == role && bytes.is_none_or(|b| b == o.bytes))
    {
        return Err(invalid("Missing/mismatched object dependency"));
    }
    Ok(())
}
fn unique<'a>(values: impl Iterator<Item = &'a str>) -> Result<(), Error> {
    let mut seen = BTreeSet::new();
    for value in values {
        if !valid_id(value) || !seen.insert(value) {
            return Err(invalid("Invalid/duplicate case identity"));
        }
    }
    Ok(())
}

fn source_inventory<'a>(
    value: &'a CaseManifest,
    objects: &BTreeMap<&str, &Object>,
) -> Result<Sources<'a>, Error> {
    let mut sources = BTreeSet::new();
    for source in &value.sources {
        association(&source.artifact_sha256, &source.source_key)?;
        if let Some(count) = &source.request_count {
            decimal(count, true)?;
        }
        if !sources.insert((source.artifact_sha256.as_str(), source.source_key.as_str())) {
            return Err(invalid("Duplicate source association"));
        }
        availability(
            &source.dependency.state,
            source.dependency.reason.as_deref(),
        )?;
        if source
            .dependency
            .sha256
            .as_ref()
            .is_some_and(|sha| sha != &source.artifact_sha256)
        {
            return Err(invalid(
                "Source dependency digest disagrees with its artifact",
            ));
        }
        if let Some(bytes) = &source.dependency.bytes {
            decimal(bytes, true)?;
        }
        if matches!(source.dependency.state.as_str(), "present" | "locked") {
            object(
                objects,
                &source.artifact_sha256,
                "capture",
                source.dependency.bytes.as_deref(),
            )?;
        }
        if !matches!(
            source.evidence_completeness.as_str(),
            "complete"
                | "incomplete"
                | "truncated"
                | "redacted"
                | "evicted"
                | "not-retained"
                | "unknown"
        ) || !matches!(source.lineage.kind.as_str(), "original" | "derived")
        {
            return Err(invalid("Invalid source completeness/lineage"));
        }
        if source.lineage.kind == "derived" && source.lineage.operations.is_empty() {
            return Err(invalid(
                "Derived evidence requires its derivation operation",
            ));
        }
        for parent in &source.lineage.parents {
            if !valid_digest(&parent.artifact_sha256) {
                return Err(invalid("Invalid parent digest"));
            }
            availability(&parent.state, parent.reason.as_deref())?;
            if parent.source_key.as_ref().is_some_and(String::is_empty) {
                return Err(invalid("Invalid parent source key"));
            }
        }
        lineage(&source.lineage)?;
    }
    Ok(sources)
}

fn lineage(value: &crate::Lineage) -> Result<(), Error> {
    let parents = value
        .parents
        .iter()
        .filter_map(|p| Some((&p.artifact_sha256, p.source_key.as_ref()?)))
        .collect::<BTreeSet<_>>();
    let mut identities = BTreeSet::new();
    for entry in &value.entry_mappings {
        decimal(&entry.occurrence, true)?;
        decimal(&entry.original.occurrence, true)?;
        if !identities.insert((&entry.exchange_id, &entry.occurrence))
            || !matches!(
                entry.original.boundary.as_str(),
                "client-request" | "upstream-request" | "upstream-response" | "client-response"
            )
            || !parents.contains(&(&entry.original.artifact_sha256, &entry.original.source_key))
        {
            return Err(invalid("Invalid original-entry lineage mapping"));
        }
    }
    Ok(())
}
fn note_inventory(value: &CaseManifest, sources: &Sources<'_>) -> Result<(), Error> {
    for note in &value.notes {
        if let Some(reference) = &note.source {
            evidence(sources, reference)?;
        }
    }
    for marker in &value.markers {
        source(
            sources,
            &marker.source.artifact_sha256,
            &marker.source.source_key,
        )?;
        if let Some(elapsed) = &marker.elapsed_millis {
            decimal(elapsed, true)?;
        }
    }
    Ok(())
}

fn context_inventory(
    value: &CaseManifest,
    objects: &BTreeMap<&str, &Object>,
    sources: &Sources<'_>,
) -> Result<(), Error> {
    for context in &value.contexts {
        availability(&context.content.state, context.content.reason.as_deref())?;
        if context
            .content
            .sha256
            .as_ref()
            .is_some_and(|sha| !valid_digest(sha))
        {
            return Err(invalid("Invalid context object digest"));
        }
        if let Some(bytes) = &context.content.bytes {
            decimal(bytes, true)?;
        }
        if context.content.state == "present" {
            object(
                objects,
                context.content.sha256.as_deref().unwrap_or(""),
                "context",
                context.content.bytes.as_deref(),
            )?;
            if context.content.bytes.is_none() {
                return Err(invalid("Context object length is required"));
            }
        }
        if !matches!(
            context.completeness.as_str(),
            "complete" | "partial" | "unknown"
        ) {
            return Err(invalid("Invalid context completeness/issues"));
        }
        if let Some(at) = &context.origin.collected_at {
            time::OffsetDateTime::parse(at, &time::format_description::well_known::Rfc3339)
                .map_err(|_| invalid("Invalid context collection time"))?;
        } else if context.origin.kind == "collected-for-case" {
            return Err(invalid(
                "New context collection requires its collection time",
            ));
        }
        match context.origin.kind.as_str() {
            "captured-source" => {
                let reference = context
                    .origin
                    .source
                    .as_ref()
                    .ok_or_else(|| invalid("Captured context requires a source"))?;
                source(sources, &reference.artifact_sha256, &reference.source_key)?;
            }
            "collected-for-case" if context.origin.source.is_none() => {}
            _ => return Err(invalid("Invalid context collection origin")),
        }
    }
    Ok(())
}

fn run_inventory(
    value: &CaseManifest,
    objects: &BTreeMap<&str, &Object>,
    sources: &Sources<'_>,
) -> Result<(), Error> {
    // Resolve all runs against a frozen revision in one pass over the selected sets.
    let mut requested = BTreeMap::new();
    for run in &value.runs {
        decimal(&run.revision, false)?;
        requested
            .entry(run.experiment_id.as_str())
            .or_insert_with(BTreeSet::new)
            .insert((run.variant_id.clone(), run.revision.clone()));
    }
    for raw in &value.experiments {
        let Some(revisions) = raw["id"].as_str().and_then(|id| requested.get_mut(id)) else {
            continue;
        };
        if let Ok(set) = serde_json::from_value::<Experiment>(raw.clone()) {
            for variant in set.variants {
                for revision in variant.revisions {
                    revisions.remove(&(variant.id.clone(), revision.revision));
                }
            }
        }
    }
    if requested.values().any(|revisions| !revisions.is_empty()) {
        return Err(invalid(
            "Run references an unselected frozen response set revision",
        ));
    }
    for run in &value.runs {
        if run.outcome.origin != "authored" {
            return Err(invalid("Run outcomes are authored observations"));
        }
        for response in &run.responses {
            evidence(sources, &response.source)?;
            if response.source.boundary != "client-response"
                || response.provenance != "retained-client-response"
            {
                return Err(invalid(
                    "Run responses require retained client-response evidence",
                ));
            }
            if let Some((sha, bytes)) = body_reference(&response.body)? {
                object(objects, sha, "response-body", Some(bytes))?;
            }
        }
    }
    Ok(())
}
