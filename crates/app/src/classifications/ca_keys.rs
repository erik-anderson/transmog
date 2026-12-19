//! Project only recorded server paths. No crypto parsing or cache lock under the catalog lock.
use super::{Budget, ClassificationColumn, ColumnInputs, TrafficClassification};
use crate::certificates::{KeyKind, key_kind, verified_server_path};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex},
};
use transmog_core::performance::TransportObservation;
use transmog_extensions::{CaKeyCurve, CaKeyOutcome};

#[derive(Default)]
pub(crate) struct CurveCache(Mutex<HashMap<String, KeyKind>>);

impl CurveCache {
    fn get(&self, digest: String, der: &[u8], budget: &mut Budget) -> Option<KeyKind> {
        if der.is_empty() {
            return Some(KeyKind::Unknown);
        }
        let lock = || {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        // Capture readers verify certificate references against the shared DER definition.
        if let Some(kind) = lock().get(&digest) {
            return Some(*kind);
        }
        budget.parses = budget.parses.checked_sub(1)?;
        budget.bytes = budget.bytes.checked_sub(der.len())?;
        let kind = boring::x509::X509::from_der(der)
            .ok()
            .map_or(KeyKind::Unknown, |cert| key_kind(&cert));
        let mut cache = lock();
        if cache.len() >= 4096 {
            cache.clear();
        }
        cache.insert(digest, kind);
        Some(kind)
    }
}

struct Path {
    membership: CaKeyOutcome,
    certificates: Vec<(String, Arc<[u8]>)>,
}

#[derive(Default)]
pub(super) struct Evidence {
    paths: Vec<Path>,
    pub(super) unknown: bool,
}

impl Evidence {
    pub(super) fn add(&mut self, transport: &TransportObservation, budget: &Budget) -> Option<()> {
        // Bound the path before checking references under the catalog lock.
        if transport
            .tls
            .as_ref()
            .is_some_and(|tls| tls.server_chain.len() > 32)
        {
            return None;
        }
        let Some(tls) = verified_server_path(transport) else {
            self.unknown = true;
            return Some(());
        };
        budget.work.set(
            budget
                .work
                .get()
                .checked_sub(tls.server_chain.len().max(1))?,
        );
        if tls.server_chain.len() < 2 {
            self.unknown = true;
            return Some(());
        }
        self.paths.push(Path {
            membership: match tls.known_public_root() {
                Some(true) => CaKeyOutcome::Public,
                Some(false) => CaKeyOutcome::Other,
                None => CaKeyOutcome::TrustUnknown,
            },
            certificates: tls
                .server_chain
                .iter()
                .skip(1)
                .map(|c| (c.sha256.clone(), c.der.clone()))
                .collect(),
        });

        Some(())
    }

    pub(super) fn apply(
        self,
        cache: &CurveCache,
        columns: &[(String, ClassificationColumn)],
        row: &mut TrafficClassification,
        budget: &mut Budget,
    ) -> bool {
        let Some(paths) = self
            .paths
            .into_iter()
            .map(|path| {
                let kinds = path
                    .certificates
                    .into_iter()
                    .map(|(digest, der)| cache.get(digest, &der, budget))
                    .collect::<Option<Vec<_>>>()?;
                Some((path.membership, kinds))
            })
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        for (key, column) in columns {
            let ColumnInputs::ServerCa {
                upstream_server_ca_key: curve,
            } = column.inputs
            else {
                continue;
            };
            let outcomes = outcomes(&paths, self.unknown, curve);
            if !super::tls::store_labels(row, key, column, budget, |label| {
                label.outcome.is_some_and(|value| outcomes.contains(&value))
            }) {
                return false;
            }
        }
        true
    }
}

fn outcomes(
    paths: &[(CaKeyOutcome, Vec<KeyKind>)],
    unknown: bool,
    curve: CaKeyCurve,
) -> BTreeSet<CaKeyOutcome> {
    let mut result = BTreeSet::new();
    if unknown {
        result.insert(CaKeyOutcome::Unknown);
    } else if paths.is_empty() {
        result.insert(CaKeyOutcome::NotApplicable);
    }
    for (membership, keys) in paths {
        if keys.contains(&KeyKind::Curve(curve)) {
            result.insert(*membership);
        } else if keys.contains(&KeyKind::Unknown) {
            result.insert(CaKeyOutcome::Unknown);
        }
    }
    result
}
