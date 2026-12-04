//! Bounded header cells and whole-view correlation for the desktop traffic list.

use crate::{AppError, ErrorCategory, SessionQueryInput, SessionSummary};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use transmog_core::{HeaderField, observe::ExchangeBoundary};
use transmog_session::{ApplicationSessionService, SessionHeads};

const MAX_COLUMNS: usize = 8;
const MAX_HEADER_NAME: usize = 128;
const MAX_PREVIEW_VALUES: usize = 4;
const MAX_PREVIEW_BYTES: usize = 256;
const MAX_TRACKED_VALUES: usize = 200_000;
type ValueKey = [u8; 32];

/// Direction of a header displayed in Traffic.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HeaderColumnSide {
    /// Request as received from the client.
    Request,
    /// Final response sent to the client.
    Response,
}

/// A case-insensitive header name and the message where it is observed.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HeaderColumn {
    /// Which side of the exchange supplies the header.
    pub side: HeaderColumnSide,
    /// Canonical lowercase HTTP field name.
    pub name: String,
}

impl HeaderColumn {
    fn valid(&self) -> bool {
        self.name.len() <= MAX_HEADER_NAME
            && !self.name.bytes().any(|byte| byte.is_ascii_uppercase())
            && http::HeaderName::from_bytes(self.name.as_bytes()).is_ok()
    }
}

pub(crate) fn valid_columns(columns: &[HeaderColumn]) -> bool {
    columns.len() <= MAX_COLUMNS
        && columns.iter().all(HeaderColumn::valid)
        && columns.iter().collect::<HashSet<_>>().len() == columns.len()
}

/// Case-insensitive substring search in one recorded request or response header.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HeaderColumnSearch {
    /// The field to search.
    pub column: HeaderColumn,
    /// Literal substring, up to 255 characters.
    pub value: String,
}

impl HeaderColumnSearch {
    pub(crate) fn validate(&self) -> Result<(), AppError> {
        if !self.column.valid()
            || self.value.is_empty()
            || self.value.chars().count() > 255
            || self.value.chars().any(char::is_control)
        {
            return Err(AppError::new(
                ErrorCategory::InvalidInput,
                "Choose a valid header and enter up to 255 characters to search.",
                false,
            ));
        }
        Ok(())
    }
}

/// One retained field value rendered in a traffic column.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TrafficHeaderValue {
    /// Display-safe, bounded preview, or an explicit empty/redacted label.
    pub text: String,
    /// At least one other matching Traffic row has the same complete value.
    pub repeated: bool,
}

/// Bounded values in one virtual Traffic cell, in original field order.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TrafficHeaderCell {
    /// Configured column identity.
    pub column: HeaderColumn,
    /// Preview of the first matching field occurrences.
    pub values: Vec<TrafficHeaderValue>,
    /// More occurrences were recorded than fit in the cell.
    pub limited: bool,
}

fn fields<'a>(heads: &SessionHeads<'a>, side: HeaderColumnSide) -> &'a [HeaderField] {
    match side {
        HeaderColumnSide::Request => heads
            .request_heads
            .iter()
            .find(|head| head.boundary == ExchangeBoundary::ClientRequest)
            .map(|head| head.head.headers.fields()),
        HeaderColumnSide::Response => heads
            .response_heads
            .iter()
            .rev()
            .find(|head| {
                head.boundary == ExchangeBoundary::ClientResponse
                    && (head.head.status >= 200 || head.head.status == 101)
            })
            .map(|head| head.head.headers.fields()),
    }
    .unwrap_or_default()
}

fn limit() -> AppError {
    AppError::new(
        ErrorCategory::Limit,
        "Header columns exceeded the search limit. Narrow Traffic with another filter and try again.",
        false,
    )
}

struct ScanBudget {
    fields: usize,
    bytes: usize,
}

fn value_preview(bytes: &[u8]) -> String {
    let preview = bytes.get(..MAX_PREVIEW_BYTES).unwrap_or(bytes);
    let truncated = bytes.len() > preview.len();
    let preview = match std::str::from_utf8(preview) {
        Err(error) if truncated && error.error_len().is_none() => &preview[..error.valid_up_to()],
        _ => preview,
    };
    let mut text = String::from_utf8_lossy(preview).into_owned();
    if truncated {
        text.push('…');
    }
    text
}

impl Default for ScanBudget {
    fn default() -> Self {
        Self {
            fields: 8 * 1024 * 1024,
            bytes: 64 * 1024 * 1024,
        }
    }
}

impl ScanBudget {
    fn read(&mut self, fields: &[HeaderField]) -> Result<(), AppError> {
        self.fields = self.fields.checked_sub(fields.len()).ok_or_else(limit)?;
        Ok(())
    }

    fn value(&mut self, value: &[u8]) -> Result<(), AppError> {
        self.bytes = self.bytes.checked_sub(value.len()).ok_or_else(limit)?;
        Ok(())
    }
}

pub(crate) fn search_rows(
    service: &ApplicationSessionService,
    search: &HeaderColumnSearch,
    rows: Vec<SessionSummary>,
) -> Result<Vec<SessionSummary>, AppError> {
    let needle = search.value.to_lowercase();
    let mut budget = ScanBudget::default();
    let mut selected = Vec::new();
    for row in rows {
        let exchange = crate::response_assets::parse_exchange_id(&row.id)?;
        let found = service
            .catalog()
            .with_heads(exchange, |heads| -> Result<bool, AppError> {
                let fields = fields(&heads, search.column.side);
                budget.read(fields)?;
                for field in fields
                    .iter()
                    .filter(|field| field.name_eq(&search.column.name) && !field.is_redacted())
                {
                    budget.value(field.value())?;
                    if String::from_utf8_lossy(field.value())
                        .to_lowercase()
                        .contains(&needle)
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            });
        if found.transpose()?.unwrap_or(false) {
            selected.push(row);
        }
    }
    Ok(selected)
}

#[derive(Default)]
pub(crate) struct HeaderColumnView {
    columns: Vec<HeaderColumn>,
    repeated: HashMap<HeaderColumn, HashSet<ValueKey>>,
    pub(crate) highlight_limited: bool,
}

impl HeaderColumnView {
    pub(crate) fn new(
        service: &ApplicationSessionService,
        query: &SessionQueryInput,
        ids: &[String],
    ) -> Result<Self, AppError> {
        Self::with_budget(service, query, ids, ScanBudget::default())
    }

    fn with_budget(
        service: &ApplicationSessionService,
        query: &SessionQueryInput,
        ids: &[String],
        budget: ScanBudget,
    ) -> Result<Self, AppError> {
        if !valid_columns(&query.header_columns)
            || !valid_columns(&query.header_highlights)
            || query
                .header_highlights
                .iter()
                .any(|column| !query.header_columns.contains(column))
        {
            return Err(AppError::new(
                ErrorCategory::InvalidInput,
                "Choose up to eight different header columns.",
                false,
            ));
        }
        let (repeated, highlight_limited) = match Self::find_repeated(service, query, ids, budget) {
            Ok(repeated) => (repeated, false),
            Err(error) if error.category == ErrorCategory::Limit => (HashMap::new(), true),
            Err(error) => return Err(error),
        };
        Ok(Self {
            columns: query.header_columns.clone(),
            repeated,
            highlight_limited,
        })
    }

    fn find_repeated(
        service: &ApplicationSessionService,
        query: &SessionQueryInput,
        ids: &[String],
        mut budget: ScanBudget,
    ) -> Result<HashMap<HeaderColumn, HashSet<ValueKey>>, AppError> {
        let mut repeated = HashMap::new();
        let mut retained = 0;
        for column in &query.header_highlights {
            let mut first_rows = HashMap::<ValueKey, usize>::new();
            let mut duplicates = HashSet::new();
            for (row, id) in ids.iter().enumerate() {
                let exchange = crate::response_assets::parse_exchange_id(id)?;
                service
                    .catalog()
                    .with_heads(exchange, |heads| {
                        let fields = fields(&heads, column.side);
                        budget.read(fields)?;
                        for field in fields.iter().filter(|field| {
                            field.name_eq(&column.name)
                                && !field.is_redacted()
                                && !field.value().is_empty()
                        }) {
                            budget.value(field.value())?;
                            let key: ValueKey = Sha256::digest(field.value()).into();
                            let first = *first_rows.entry(key).or_insert(row);
                            if first != row {
                                duplicates.insert(key);
                            }
                            if retained + first_rows.len() > MAX_TRACKED_VALUES {
                                return Err(limit());
                            }
                        }
                        Ok(())
                    })
                    .transpose()?;
            }
            retained += duplicates.len();
            repeated.insert(column.clone(), duplicates);
        }
        Ok(repeated)
    }

    pub(crate) fn project(&self, row: &mut SessionSummary, heads: &SessionHeads<'_>) {
        row.header_cells = self
            .columns
            .iter()
            .map(|column| {
                let mut matches = fields(heads, column.side)
                    .iter()
                    .filter(|field| field.name_eq(&column.name));
                let repeated = self.repeated.get(column);
                let values = matches
                    .by_ref()
                    .take(MAX_PREVIEW_VALUES)
                    .map(|field| {
                        let bytes = field.value();
                        let (text, repeated) = if field.is_redacted() {
                            ("Redacted".into(), false)
                        } else if bytes.is_empty() {
                            ("Empty".into(), false)
                        } else {
                            let repeated = repeated.is_some_and(|values| {
                                let key: ValueKey = Sha256::digest(bytes).into();
                                values.contains(&key)
                            });
                            (value_preview(bytes), repeated)
                        };
                        TrafficHeaderValue { text, repeated }
                    })
                    .collect();
                TrafficHeaderCell {
                    column: column.clone(),
                    values,
                    limited: matches.next().is_some(),
                }
            })
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AppConfig, Application, BodyStoreConfig, SessionSort, SortDirection, TraceImportRequest,
        TrafficColumn, TrafficDimension, TrafficFacetInput,
    };
    use serde_json::json;
    use std::{path::Path, sync::Arc};

    async fn import_header_fixture(directory: &Path) -> Application {
        let app = Application::new(AppConfig {
            body_store: Some(BodyStoreConfig::product_default(directory.join("cache"))),
            ..AppConfig::default()
        })
        .unwrap();
        let path = directory.join("headers.har");
        let long_value = format!("{}éfull-search-tail", "a".repeat(255));
        let entries: Vec<_> = (0..103)
            .map(|index| {
                let values = match index {
                    0 | 102 => vec!["Repeat"],
                    1 => vec!["unique", "unique", ""],
                    2 => vec!["repeat"],
                    3 => vec![long_value.as_str(), "two", "three", "four", "fifth"],
                    _ => vec![],
                };
                let headers: Vec<_> = values
                    .into_iter()
                    .map(|value| json!({"name":"X-Correlation-ID", "value":value}))
                    .collect();
                json!({
                    "startedDateTime":"2026-10-10T12:00:00Z", "time":1,
                    "request":{
                        "method":"GET", "url":format!("https://fixture.invalid/{index:03}"),
                        "httpVersion":"HTTP/2", "headers":headers
                    },
                    "response":{
                        "status":200, "httpVersion":"HTTP/2", "content":{"text":""},
                        "headers":[{"name":"X-Correlation-ID","value":"response-only"}]
                    }
                })
            })
            .collect();
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({"log":{"version":"1.2","entries":entries}})).unwrap(),
        )
        .unwrap();
        app.import_trace(
            TraceImportRequest {
                path,
                operation_id: "header-columns".into(),
                password: None,
                max_file_bytes: u64::MAX,
            },
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
        app
    }

    #[tokio::test]
    async fn header_search_and_highlighting_span_the_filtered_traffic_view() {
        let directory = tempfile::tempdir().unwrap();
        let app = import_header_fixture(directory.path()).await;
        let request = HeaderColumn {
            side: HeaderColumnSide::Request,
            name: "x-correlation-id".into(),
        };
        let response = HeaderColumn {
            side: HeaderColumnSide::Response,
            ..request.clone()
        };
        let mut query = SessionQueryInput {
            limit: Some(100),
            header_columns: vec![request.clone(), response],
            header_highlights: vec![request.clone()],
            ..SessionQueryInput::default()
        };
        let view = app.query_traffic_view(&query).unwrap();
        assert_eq!(view.page.total_matched, 103);
        let next = app.traffic_view_rows(&view.id, 100, 3).unwrap();
        assert_eq!(next.len(), 3);
        assert!(next.iter().any(|row| {
            row.header_cells[0]
                .values
                .iter()
                .any(|value| value.repeated)
        }));
        let rows: HashMap<_, _> = view
            .page
            .sessions
            .iter()
            .chain(&next)
            .map(|row| (row.url.rsplit('/').next().unwrap(), row))
            .collect();
        assert!(rows["000"].header_cells[0].values[0].repeated);
        assert!(rows["102"].header_cells[0].values[0].repeated);
        let unique = &rows["001"].header_cells[0].values;
        assert_eq!(
            unique
                .iter()
                .map(|value| value.text.as_str())
                .collect::<Vec<_>>(),
            ["unique", "unique", "Empty"]
        );
        assert!(unique.iter().all(|value| !value.repeated));
        assert!(!rows["002"].header_cells[0].values[0].repeated);
        assert_eq!(rows["000"].header_cells[1].values[0].text, "response-only");
        assert!(rows["003"].header_cells[0].limited);
        assert_eq!(
            rows["003"].header_cells[0].values[0].text,
            format!("{}…", "a".repeat(255))
        );

        query.header_search = Some(HeaderColumnSearch {
            column: request,
            value: "REPEAT".into(),
        });
        query.sort = Some(SessionSort {
            column: TrafficColumn::Path,
            direction: SortDirection::Descending,
        });
        let filtered = app.query_traffic_view(&query).unwrap();
        assert_eq!(filtered.page.total_matched, 3);
        assert_eq!(
            app.matching_traffic_ids(&query).unwrap(),
            [&rows["102"].id, &rows["002"].id, &rows["000"].id].map(String::clone)
        );
        query.search = Some("fixture.invalid/000".into());
        let narrowed = app.query_traffic_view(&query).unwrap();
        assert_eq!(narrowed.page.total_matched, 1);
        assert!(!narrowed.page.sessions[0].header_cells[0].values[0].repeated);
        query.search = None;
        let search = query.header_search.as_mut().unwrap();
        search.value = "full-search-tail".into();
        assert_eq!(
            app.matching_traffic_ids(&query).unwrap(),
            [rows["003"].id.clone()]
        );
        query.header_search.as_mut().unwrap().value = "response-only".into();
        assert_eq!(
            app.matching_traffic_ids(&query).unwrap(),
            Vec::<String>::new()
        );
    }

    #[tokio::test]
    async fn header_search_restricts_metadata_pages_and_contextual_counts() {
        let directory = tempfile::tempdir().unwrap();
        let app = import_header_fixture(directory.path()).await;
        let mut query = SessionQueryInput {
            header_search: Some(HeaderColumnSearch {
                column: HeaderColumn {
                    side: HeaderColumnSide::Request,
                    name: "x-correlation-id".into(),
                },
                value: "REPEAT".into(),
            }),
            ..Default::default()
        };
        assert_eq!(app.query_sessions(query.clone()).unwrap().total_matched, 3);
        query.method = Some("POST".into());
        assert_eq!(app.query_sessions(query.clone()).unwrap().total_matched, 0);
        let facet = app
            .traffic_facets(&TrafficFacetInput {
                dimension: TrafficDimension::Column(TrafficColumn::Method),
                query,
                search: None,
                include_values: vec![],
                offset: 0,
                limit: None,
            })
            .unwrap();
        assert_eq!(facet.matching_entries, 3);
        assert_eq!(
            facet
                .options
                .iter()
                .map(|option| option.count)
                .collect::<Vec<_>>(),
            [3]
        );
    }

    #[tokio::test]
    async fn a_highlight_limit_keeps_the_header_values_available() {
        let directory = tempfile::tempdir().unwrap();
        let app = import_header_fixture(directory.path()).await;
        let column = HeaderColumn {
            side: HeaderColumnSide::Response,
            name: "x-correlation-id".into(),
        };
        let query = SessionQueryInput {
            header_columns: vec![column.clone()],
            header_highlights: vec![column],
            ..Default::default()
        };
        let view = app.query_traffic_view(&query).unwrap();
        assert!(!view.header_highlight_limited);
        let mut row = view.page.sessions.into_iter().next().unwrap();
        assert!(row.header_cells[0].values[0].repeated);

        let service = app.session_service();
        let limited = HeaderColumnView::with_budget(
            service,
            &query,
            &view.ids,
            ScanBudget {
                fields: 1,
                bytes: 0,
            },
        )
        .unwrap();
        assert!(limited.highlight_limited);
        let exchange = crate::response_assets::parse_exchange_id(&row.id).unwrap();
        service
            .catalog()
            .with_heads(exchange, |heads| limited.project(&mut row, &heads))
            .unwrap();
        assert_eq!(row.header_cells[0].values[0].text, "response-only");
        assert!(!row.header_cells[0].values[0].repeated);
    }
}
