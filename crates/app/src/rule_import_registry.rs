//! Review/publish shares the registry's lock and one persisted document boundary.
use super::{ActiveAutomation, AutomationRegistry};
use crate::rule_interchange::{
    CURRENT_RESPONSE_SET_ID, ImportedCollection, PreparedRuleImport, RuleImportItem,
    RuleImportReview, collection_rules, fresh_id, imported_assets, invalid, portable_error,
};
use crate::{
    AppError, AutomationStatus, ResponseSet, ResponseSetVersion,
    response_assets::ResponseAssetStore,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

impl AutomationRegistry {
    #[allow(clippy::too_many_lines)] // Keep the three reviewed identity domains in one nonmutating pass.
    pub(crate) fn review_portable(
        &self,
        prepared: transmog_portable::PreparedCollection,
        canceled: &AtomicBool,
    ) -> Result<PreparedRuleImport, AppError> {
        let snapshot = self
            .active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let current = &snapshot.document;
        let mut prior_assets = BTreeMap::new();
        let mut prior_rules = BTreeMap::new();
        let mut prior_sets = BTreeMap::new();
        for import in &current.portable_imports {
            check_import(canceled)?;
            for asset in &import.source.assets {
                prior_assets
                    .entry((&asset.id, &asset.revision))
                    .or_insert_with(Vec::new)
                    .push(asset);
            }
            for rule in collection_rules(&import.source) {
                prior_rules
                    .entry((&rule.id, &rule.revision))
                    .or_insert_with(Vec::new)
                    .push(rule);
            }
            for set in &import.source.experiments {
                prior_sets.entry(&set.id).or_insert_with(Vec::new).push(set);
            }
        }
        let local_rules = current.rules.iter().map(|r| &r.id).collect::<BTreeSet<_>>();
        let local_sets = current
            .response_sets
            .iter()
            .map(|e| &e.id)
            .collect::<BTreeSet<_>>();
        let source = prepared.manifest().clone();
        let mut mapping = ImportedCollection {
            source: source.clone(),
            assets: Vec::new(),
            asset_refs: BTreeMap::new(),
            rule_ids: BTreeMap::new(),
            experiment_ids: BTreeMap::new(),
        };
        let mut items = Vec::new();
        for asset in &source.assets {
            check_import(canceled)?;
            let reference = format!("{}@{}", asset.id, asset.revision);
            let local = format!("{}@{}", fresh_id("asset")?, asset.revision);
            let prior = prior_assets.get(&(&asset.id, &asset.revision));
            let state = classify(
                prior.is_some_and(|values| values.contains(&asset)),
                prior.is_some()
                    || snapshot.imported_assets.contains_key(&reference)
                    || self.assets.has_local_asset(&reference),
            );
            items.push(item("asset", &asset.id, &asset.revision, state, &local));
            mapping.asset_refs.insert(reference, local);
        }
        let mut rules = BTreeMap::new();
        for rule in collection_rules(&source) {
            rules.insert((&rule.id, &rule.revision), rule);
        }
        for rule in rules.into_values() {
            check_import(canceled)?;
            let local = match mapping.rule_ids.get(&rule.id) {
                Some(id) => id.clone(),
                None => fresh_id("rule")?,
            };
            let prior = prior_rules.get(&(&rule.id, &rule.revision));
            let state = classify(
                prior.is_some_and(|values| values.contains(&rule)),
                prior.is_some() || local_rules.contains(&rule.id),
            );
            items.push(item("rule", &rule.id, &rule.revision, state, &local));
            mapping.rule_ids.insert(rule.id.clone(), local);
        }
        for experiment in &source.experiments {
            check_import(canceled)?;
            let local = fresh_id("experiment")?;
            let prior = prior_sets.get(&experiment.id);
            items.push(item(
                "experiment",
                &experiment.id,
                "1",
                classify(
                    prior.is_some_and(|values| values.contains(&experiment)),
                    prior.is_some() || local_sets.contains(&experiment.id),
                ),
                &local,
            ));
            mapping.experiment_ids.insert(experiment.id.clone(), local);
        }
        let review = RuleImportReview {
            generation: current.generation,
            title: source.title.clone(),
            source,
            items,
            activation: "disabled",
        };
        Ok(PreparedRuleImport {
            prepared,
            review,
            mapping,
            owner: Arc::downgrade(&self.mutation),
        })
    }
    #[allow(clippy::too_many_lines)] // Keep validation, persistence and one publication boundary together.
    pub(crate) fn import_portable(
        &self,
        mut prepared: PreparedRuleImport,
        canceled: &AtomicBool,
    ) -> Result<AutomationStatus, AppError> {
        if !std::sync::Weak::ptr_eq(&prepared.owner, &Arc::downgrade(&self.mutation)) {
            return Err(invalid(
                "This import review belongs to another workspace. Review it here before importing.",
            ));
        }
        let _mutation = self
            .mutation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _assets = self.assets.portable_lock();
        let current = self
            .active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if current.document.generation != prepared.review.generation {
            return Err(AppError::new(
                crate::ErrorCategory::Conflict,
                "Automation changed after import review. Review again; existing work is preserved.",
                true,
            ));
        }
        check_import(canceled)?;
        let source = prepared.prepared.manifest();
        for object in &source.objects {
            let file = prepared
                .prepared
                .open_object(&object.sha256)
                .map_err(portable_error)?;
            self.assets.stage_portable_body(file, object, canceled)?;
        }
        for asset in &source.assets {
            check_import(canceled)?;
            let reference =
                &prepared.mapping.asset_refs[&format!("{}@{}", asset.id, asset.revision)];
            let id = reference
                .rsplit_once('@')
                .ok_or_else(|| invalid("Invalid mapped asset"))?
                .0;
            prepared
                .mapping
                .assets
                .push(ResponseAssetStore::portable_metadata(asset, id.into())?);
        }
        let mut document = current.document.clone();
        let mut ids = document
            .rules
            .iter()
            .map(|r| r.id.clone())
            .collect::<BTreeSet<_>>();
        for (position, rule) in source.rules.iter().enumerate() {
            let mut rule = mapped_rule(rule, position, &prepared.mapping)?;
            if !ids.insert(rule.id.clone()) {
                return Err(invalid("Import ID collision"));
            }
            rule.enabled = false;
            document.rules.push(rule);
        }
        for experiment in &source.experiments {
            check_import(canceled)?;
            document
                .response_sets
                .push(import_experiment(experiment, &prepared.mapping)?);
        }
        document.portable_imports.push(prepared.mapping);
        document.generation = document
            .generation
            .checked_add(1)
            .ok_or_else(|| invalid("Automation generation exhausted"))?;
        super::validate_document(&document)?;
        let assets = imported_assets(&document);
        if !self.assets.import_catalog_valid(&assets) {
            return Err(invalid("Import asset identity collision"));
        }
        let resolver = Arc::new(self.assets.with_imports(&assets));
        super::compile_document(&document, self.limits, resolver.clone())?;
        for set in &document.response_sets {
            for rules in set.snapshots() {
                check_import(canceled)?;
                transmog_automation::compile_with_assets(
                    rules.to_vec(),
                    self.limits,
                    Some(resolver.clone()),
                )
                .map_err(super::compile_error)?;
            }
        }
        check_import(canceled)?;
        if let Some(path) = self.path.as_deref() {
            super::persist_checked(path, &document, || check_import(canceled))?;
        }
        self.assets.publish_imports(&assets);
        let imported_assets = crate::rule_interchange::asset_index(&document);
        // Existing registrations and admitted requests retain exactly their previous behavior.
        *self
            .active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(ActiveAutomation {
            document,
            compiled: current.compiled.clone(),
            imported_assets,
        });
        Ok(self.status())
    }
}
fn check_import(canceled: &AtomicBool) -> Result<(), AppError> {
    if canceled.load(Ordering::Acquire) {
        return Err(AppError::new(
            crate::ErrorCategory::Canceled,
            "Rule import canceled",
            false,
        ));
    }
    Ok(())
}
fn classify(identical: bool, exists: bool) -> &'static str {
    if identical {
        "identical-source-definition"
    } else if exists {
        "conflicting"
    } else {
        "new"
    }
}
fn item(kind: &str, id: &str, revision: &str, state: &str, local: &str) -> RuleImportItem {
    RuleImportItem {
        kind: kind.into(),
        portable_id: id.into(),
        revision: revision.into(),
        state: state.into(),
        local_id: local.into(),
    }
}
fn mapped_rule(
    rule: &transmog_portable::Rule,
    position: usize,
    mapping: &ImportedCollection,
) -> Result<transmog_automation::Rule, AppError> {
    let mut result = transmog_portable::to_native(
        rule,
        i32::try_from(position).map_err(|_| invalid("Rule order overflow"))?,
    )
    .map_err(portable_error)?;
    result.id.clone_from(&mapping.rule_ids[&rule.id]);
    if let Some(reference) = &result.request.response_asset {
        result.request.response_asset = Some(
            mapping
                .asset_refs
                .get(reference)
                .ok_or_else(|| invalid("Unmapped response dependency"))?
                .clone(),
        );
    }
    Ok(result)
}
fn import_experiment(
    source: &transmog_portable::Experiment,
    mapping: &ImportedCollection,
) -> Result<ResponseSet, AppError> {
    // The established interchange envelope represents selected current/named snapshots.
    // Import creates a fresh inactive workspace, never an alternative runtime model.
    let mut set = ResponseSet::new(
        mapping.experiment_ids[&source.id].clone(),
        source.label.clone(),
        mapping
            .source
            .extensions
            .get("transmog.response-set-notes")
            .and_then(|notes| notes.get(&source.id))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        Vec::new(),
    )?;
    set.paused = true;
    // Revisions are validated in strictly increasing order. Keep earlier current
    // snapshots alongside the named history. Named-only imports stay empty.
    for variant in &source.variants {
        if variant.id == "baseline" {
            continue;
        }
        for (index, snapshot) in variant.revisions.iter().enumerate() {
            let rules = snapshot
                .rules
                .iter()
                .enumerate()
                .map(|(position, rule)| mapped_rule(rule, position, mapping))
                .collect::<Result<_, _>>()?;
            if variant.id == CURRENT_RESPONSE_SET_ID && index + 1 == variant.revisions.len() {
                set.rules = rules;
                continue;
            }
            set.revision = set
                .revision
                .checked_add(1)
                .ok_or_else(|| invalid("Response set revision exhausted"))?;
            set.versions.push(ResponseSetVersion {
                id: fresh_id("version")?,
                name: variant.label.clone(),
                revision: set.revision,
                rules,
            });
        }
    }
    distinguish_reordered_rules(&mut set);
    Ok(set)
}

// Portable rules without explicit priorities take their position in each snapshot.
// Native priority belongs to the rule definition, so a single source revision can
// require several local revisions. The retained source stays unchanged.
fn distinguish_reordered_rules(set: &mut ResponseSet) {
    let mut priorities = BTreeMap::new();
    let mut remapped = BTreeMap::new();
    for rule in set.snapshots().flatten() {
        if priorities
            .insert((&rule.id, rule.revision), rule.priority)
            .is_some_and(|previous| previous != rule.priority)
        {
            remapped
                .entry(rule.id.clone())
                .or_insert_with(BTreeMap::new);
        }
    }
    if remapped.is_empty() {
        return;
    }
    // Allocate across the affected rule's entire history to avoid collisions
    // with other source revisions, even when the source uses u64::MAX.
    for rule in set
        .versions
        .iter_mut()
        .flat_map(|v| &mut v.rules)
        .chain(&mut set.rules)
    {
        if let Some(revisions) = remapped.get_mut(&rule.id) {
            let next = revisions.len() as u64 + 1;
            rule.revision = *revisions
                .entry((rule.revision, rule.priority))
                .or_insert(next);
        }
    }
}

#[path = "rule_export.rs"]
mod export;
#[cfg(test)]
#[path = "rule_interchange_tests.rs"]
mod rule_interchange_tests;
