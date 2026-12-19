//! Bounded, read-only projection of established upstream connections.
use super::{Budget, ClassificationColumn, ColumnInputs, TrafficClassification, ca_keys};
use crate::tls_negotiation::record_algorithms;
use std::collections::BTreeSet;
use transmog_core::{observe::ExchangeBoundary, performance::TransportOutcome};
use transmog_extensions::TlsAlgorithm;
use transmog_session::SessionHeads;

#[derive(Default)]
pub(super) struct Inputs {
    pub ca: bool,
    pub algorithms: bool,
}

#[derive(Default)]
pub(super) struct Evidence {
    ca: ca_keys::Evidence,
    algorithms: BTreeSet<TlsAlgorithm>,
}

impl Inputs {
    pub(super) fn project(&self, heads: &SessionHeads<'_>, budget: &Budget) -> Option<Evidence> {
        let mut result = Evidence::default();
        let mut missing = false;
        if heads.transports.len() > 16 {
            return None;
        }
        let request = heads
            .request_heads
            .iter()
            .rev()
            .find(|head| head.boundary == ExchangeBoundary::UpstreamRequest)
            .or_else(|| heads.request_heads.first());
        let scheme = request.map_or_else(
            || heads.metadata.original_target.as_target().scheme.as_str(),
            |head| head.head.target.scheme.as_str(),
        );
        let cleartext = matches!(scheme, "http" | "ws")
            && request.is_none_or(|head| head.head.method != "CONNECT");
        let mut observed = false;
        for transport in heads.transports.iter().filter(|t| t.leg == "upstream") {
            observed = true;
            if cleartext
                && transport.tunnel_destination.is_none()
                && transport.tls_version.is_none()
                && transport.tls.is_none()
            {
                continue;
            }
            if transport.outcome != TransportOutcome::Connected {
                missing |= transport.outcome == TransportOutcome::Unavailable;
                continue;
            }
            if self.algorithms {
                budget.work.set(budget.work.get().checked_sub(1)?);
                record_algorithms(transport, &mut result.algorithms);
            }
            if self.ca {
                result.ca.add(transport, budget)?;
            }
        }
        if missing || (!observed && !cleartext) {
            result.ca.unknown = true;
            if self.algorithms {
                result.algorithms.insert(TlsAlgorithm::Unknown);
            }
        }
        if self.algorithms && result.algorithms.is_empty() {
            result.algorithms.insert(TlsAlgorithm::NotApplicable);
        }
        Some(result)
    }
}

impl Evidence {
    pub(super) fn apply(
        self,
        cache: &ca_keys::CurveCache,
        columns: &[(String, ClassificationColumn)],
        row: &mut TrafficClassification,
        budget: &mut Budget,
    ) -> bool {
        if !self.algorithms.is_empty() {
            for (key, column) in columns {
                if !matches!(column.inputs, ColumnInputs::Negotiation { .. }) {
                    continue;
                }
                if !store_labels(row, key, column, budget, |label| {
                    label
                        .algorithm
                        .is_some_and(|value| self.algorithms.contains(&value))
                }) {
                    return false;
                }
            }
        }
        self.ca.apply(cache, columns, row, budget)
    }
}

pub(super) fn store_labels(
    row: &mut TrafficClassification,
    key: &str,
    column: &ClassificationColumn,
    budget: &mut Budget,
    matches: impl Fn(&transmog_extensions::ClassificationValue) -> bool,
) -> bool {
    let mut labels = Vec::new();
    for label in &column.values {
        if matches(label) {
            let Some(remaining) = budget.output.checked_sub(label.value.len()) else {
                return false;
            };
            budget.output = remaining;
            labels.push(label.value.clone());
        }
    }
    row.values.insert(key.into(), labels);
    true
}
