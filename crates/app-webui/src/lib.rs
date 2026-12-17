#![deny(missing_docs)]

//! Bounded `WebUI` presentation mapping and embedded-origin renderer.

use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Serialize;
use thiserror::Error;
use transmog_app::{AppLifecycle, AppStatus, ProxyRoutingMode};
use webui_handler::plugin::webui::WebUIHydrationPlugin;
use webui_handler::{Protocol, RenderOptions, ResponseWriter, WebUIHandler};

mod assets;
const DOCUMENT_CSP_PREFIX: &str = "default-src 'none'; base-uri 'none'; object-src 'none'; frame-ancestors 'none'; form-action 'none'; script-src 'self' 'nonce-";
const DOCUMENT_CSP_SUFFIX: &str = "'; worker-src 'self'; style-src 'self' 'unsafe-inline'; font-src data:; img-src 'self' data: transmog-preview: http://transmog-preview.localhost; connect-src 'self' ipc: http://ipc.localhost; require-trusted-types-for 'script'; trusted-types webui monaco dompurify";

/// Complete bounded state used to render the application shell.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[allow(
    clippy::struct_excessive_bools,
    reason = "The bootstrap view carries independent display flags."
)]
pub struct ShellView {
    /// Dedicated debugger surface with native scoped commands.
    pub debugger_mode: bool,
    /// Independent scratch converter without traffic or proxy capabilities.
    pub converter_mode: bool,
    /// Detached read-only capture, scoped to its Traffic window.
    pub capture_mode: bool,
    /// Saved-capture window without live proxy controls.
    pub viewer_mode: bool,
    /// HTML document language.
    pub language: &'static str,
    /// Window and document title.
    pub page_title: &'static str,
    /// Product heading.
    pub heading: &'static str,
    /// Short product description.
    pub summary: &'static str,
    /// Human-readable lifecycle label.
    pub lifecycle_label: &'static str,
    /// Stable lifecycle value for styling.
    pub lifecycle_kind: &'static str,
    /// Current listener or a safe inactive placeholder.
    pub listener: String,
    /// Saved routing choice when starting a new listener.
    pub configure_system_proxy: bool,
    /// Routing used by the currently owned run.
    pub active_routing_mode: Option<ProxyRoutingMode>,
    /// Routing label shown beside the active listener.
    pub routing_label: &'static str,
    /// Compact effective process selection beside proxy lifecycle.
    pub process_scope_label: String,
    /// Effective opaque HTTPS mode, empty when no owned tunnel run exists.
    pub https_mode_label: &'static str,
    /// Aggregate unresolved caller attribution without per-caller details.
    pub unresolved_process_label: String,
}

impl From<&AppStatus> for ShellView {
    fn from(status: &AppStatus) -> Self {
        let (lifecycle_label, lifecycle_kind) = match status.lifecycle {
            AppLifecycle::Stopped => ("Stopped", "stopped"),
            AppLifecycle::Running => ("Running", "running"),
            AppLifecycle::Draining => ("Finishing requests", "draining"),
            AppLifecycle::Stopping => ("Stopping", "stopping"),
            AppLifecycle::Failed => ("Needs attention", "failed"),
        };
        Self {
            debugger_mode: false,
            converter_mode: false,
            capture_mode: false,
            viewer_mode: false,
            language: "en",
            page_title: "Transmog",
            heading: "Inspect traffic without losing the thread",
            summary: "A native, bounded workspace over the Transmog proxy core.",
            lifecycle_label,
            lifecycle_kind,
            listener: status
                .listener
                .clone()
                .unwrap_or_else(|| "Not listening".to_owned()),
            configure_system_proxy: true,
            active_routing_mode: status.routing_mode,
            routing_label: if status.routing_mode == Some(ProxyRoutingMode::Manual) {
                "Manual proxy"
            } else {
                "System proxy"
            },
            process_scope_label: match status.process_inspection.mode {
                transmog_app::ProcessInspectionMode::All => "All processes".to_owned(),
                transmog_app::ProcessInspectionMode::Only => {
                    let count = status.process_inspection.include.len();
                    format!(
                        "{count} {}",
                        if count == 1 { "process" } else { "processes" }
                    )
                }
                transmog_app::ProcessInspectionMode::Except => {
                    format!("All except {}", status.process_inspection.exclude.len())
                }
            },
            https_mode_label: if status.https_decryption == Some(false) {
                "HTTPS tunnels"
            } else {
                ""
            },
            unresolved_process_label: if status.unresolved_process_connections == 0 {
                String::new()
            } else {
                format!(
                    "{} connections bypassed: process unknown.",
                    status.unresolved_process_connections
                )
            },
        }
    }
}

/// A custom-protocol response safe to hand to the desktop host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiResponse {
    /// HTTP-compatible status.
    pub status: u16,
    /// MIME type with charset for text resources.
    pub content_type: &'static str,
    /// Cache policy.
    pub cache_control: &'static str,
    /// Document CSP, when applicable.
    pub content_security_policy: Option<String>,
    /// Fully bounded response body.
    pub body: Vec<u8>,
}

impl UiResponse {
    fn asset(status: u16, content_type: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            content_type,
            cache_control: "no-store",
            content_security_policy: None,
            body: body.into(),
        }
    }
}

/// Embedded renderer construction or rendering error.
#[derive(Debug, Error)]
pub enum UiError {
    /// An embedded resource could not be decoded within its build-recorded size.
    #[error("embedded UI asset is invalid: {0}")]
    InvalidAsset(String),
    /// The compiled `WebUI` protocol is invalid.
    #[error("embedded WebUI protocol is invalid: {0}")]
    InvalidProtocol(String),
    /// The document could not be rendered.
    #[error("WebUI document render failed: {0}")]
    Render(String),
    /// A CSP nonce could not be generated.
    #[error("CSP nonce generation failed: {0}")]
    Nonce(String),
    /// A bounded presentation state could not be serialized.
    #[error("WebUI presentation state serialization failed: {0}")]
    State(String),
}

/// Immutable renderer that loads the `WebUI` protocol exactly once.
#[derive(Clone)]
pub struct AppRenderer {
    protocol: Arc<Protocol>,
}

impl AppRenderer {
    /// Decompresses and validates the embedded protocol.
    ///
    /// # Errors
    ///
    /// Returns [`UiError::InvalidProtocol`] if build output is malformed.
    pub fn new() -> Result<Self, UiError> {
        let protocol = Protocol::from_protobuf(&assets::protocol_bytes()?)
            .map_err(|error| UiError::InvalidProtocol(error.to_string()))?;
        Ok(Self {
            protocol: Arc::new(protocol),
        })
    }

    /// Serves only allowlisted embedded-origin paths.
    ///
    /// # Errors
    ///
    /// Returns a renderer or nonce failure for the document path, or an invalid
    /// embedded resource error for an asset path.
    pub fn respond(
        &self,
        method: &str,
        path: &str,
        view: &ShellView,
    ) -> Result<UiResponse, UiError> {
        if !matches!(method, "GET" | "HEAD") {
            return Ok(UiResponse::asset(
                405,
                "text/plain; charset=utf-8",
                b"method not allowed".to_vec(),
            ));
        }
        let path = path.split_once('?').map_or(path, |(path, _)| path);
        let mut response = match path {
            "/" | "/index.html" => self.render_document(view)?,
            asset_path => assets::respond(method, asset_path)?.unwrap_or_else(|| {
                UiResponse::asset(404, "text/plain; charset=utf-8", b"not found".to_vec())
            }),
        };
        if method == "HEAD" {
            response.body.clear();
        }
        Ok(response)
    }

    fn render_document(&self, view: &ShellView) -> Result<UiResponse, UiError> {
        let nonce = generate_nonce()?;
        let mut state: serde_json::Value = serde_json::from_str(include_str!(
            "../../../apps/desktop/ui/src/initial-state.json"
        ))
        .map_err(|error| UiError::State(error.to_string()))?;
        state["cspNonce"] = serde_json::Value::String(nonce.clone());
        state["connectionUsesSystemProxy"] = serde_json::Value::Bool(
            view.active_routing_mode
                .map_or(view.configure_system_proxy, |mode| {
                    mode == ProxyRoutingMode::System
                }),
        );
        state
            .as_object_mut()
            .expect("initial client state is an object")
            .extend(
                serde_json::to_value(view)
                    .map_err(|error| UiError::State(error.to_string()))?
                    .as_object()
                    .expect("shell view is an object")
                    .clone(),
            );
        let handler = WebUIHandler::with_plugin(|| Box::new(WebUIHydrationPlugin::new()));
        let mut writer = StringWriter::default();
        handler
            .render(
                &self.protocol,
                &state,
                &RenderOptions::new("index.html", "/").with_nonce(&nonce),
                &mut writer,
            )
            .map_err(|error| UiError::Render(error.to_string()))?;
        Ok(UiResponse {
            status: 200,
            content_type: "text/html; charset=utf-8",
            cache_control: "no-store",
            content_security_policy: Some(format!(
                "{DOCUMENT_CSP_PREFIX}{nonce}{DOCUMENT_CSP_SUFFIX}"
            )),
            body: writer.output.into_bytes(),
        })
    }
}

#[derive(Default)]
struct StringWriter {
    output: String,
}

impl ResponseWriter for StringWriter {
    fn write(&mut self, content: &str) -> webui_handler::Result<()> {
        self.output.push_str(content);
        Ok(())
    }

    fn end(&mut self) -> webui_handler::Result<()> {
        Ok(())
    }
}

fn generate_nonce() -> Result<String, UiError> {
    let mut bytes = [0_u8; 18];
    getrandom::fill(&mut bytes).map_err(|error| UiError::Nonce(error.to_string()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn status() -> AppStatus {
        AppStatus {
            lifecycle: AppLifecycle::Stopped,
            listener: None,
            routing_mode: None,
            summary: "Proxy stopped".to_owned(),
            host_restore_pending: false,
            process_inspection: transmog_app::ProcessInspectionPolicy::default(),
            https_decryption: None,
            unresolved_process_connections: 0,
        }
    }

    #[test]
    fn renderer_is_tauri_free_bounded_and_secure() {
        let renderer = AppRenderer::new().unwrap();
        let response = renderer
            .respond("GET", "/", &ShellView::from(&status()))
            .unwrap();
        let html = String::from_utf8(response.body).unwrap();
        let csp = response.content_security_policy.unwrap();
        assert!(html.contains("id=\"traffic-heading\""));
        assert!(html.contains("app-shell"));
        assert!(html.contains("id=\"webui-data\""));
        assert!(html.contains("All processes"));
        assert!(html.contains("Interception certificate…"));
        assert!(html.contains("Save applies to new HTTPS connections."));
        assert!(csp.contains("require-trusted-types-for 'script'"));
        assert!(csp.contains("trusted-types webui monaco dompurify"));
        assert!(csp.contains("style-src 'self' 'unsafe-inline'"));
        assert!(csp.contains("font-src data:"));
        assert!(csp.contains("transmog-preview:"));
        assert!(csp.contains("http://transmog-preview.localhost"));
        assert!(!csp.contains("unsafe-eval"));
        assert!(csp.contains("worker-src 'self'"));
        let nonce = csp
            .split("'nonce-")
            .nth(1)
            .unwrap()
            .split('\'')
            .next()
            .unwrap();
        let entry = html
            .split("<script")
            .find(|script| {
                script
                    .split('>')
                    .next()
                    .unwrap()
                    .contains("src=\"/app.js\"")
            })
            .unwrap();
        assert!(
            entry
                .split('>')
                .next()
                .unwrap()
                .contains(&format!("nonce=\"{nonce}\""))
        );
        let next = renderer
            .respond("GET", "/", &ShellView::from(&status()))
            .unwrap();
        assert_ne!(next.content_security_policy.as_deref(), Some(csp.as_str()));
        for path in [
            "/document.css",
            "/monaco.css",
            "/monaco-editor.worker.js",
            "/monaco-ts.worker.js",
            "/transmog-icon.svg",
        ] {
            assert_eq!(
                renderer
                    .respond("GET", path, &ShellView::from(&status()))
                    .unwrap()
                    .status,
                200
            );
        }
    }

    #[test]
    fn initial_shell_reports_effective_process_scope_and_https_tunnels() {
        let mut status = status();
        status.lifecycle = AppLifecycle::Draining;
        status.process_inspection = transmog_app::ProcessInspectionPolicy {
            mode: transmog_app::ProcessInspectionMode::Only,
            include: vec!["chrome.exe".into(), "helper.exe".into()],
            exclude: vec![],
        };
        status.https_decryption = Some(false);
        status.unresolved_process_connections = 3;
        let view = ShellView::from(&status);
        assert_eq!(view.process_scope_label, "2 processes");
        assert_eq!(view.https_mode_label, "HTTPS tunnels");
        assert!(view.unresolved_process_label.starts_with("3 connections"));
        let html = String::from_utf8(
            AppRenderer::new()
                .unwrap()
                .respond("GET", "/", &view)
                .unwrap()
                .body,
        )
        .unwrap();
        assert!(html.contains("2 processes"));
        assert!(html.contains("HTTPS tunnels"));
        status.process_inspection.mode = transmog_app::ProcessInspectionMode::Except;
        status.process_inspection.exclude = vec!["service.exe".into()];
        assert_eq!(ShellView::from(&status).process_scope_label, "All except 1");
    }

    #[test]
    fn converter_windows_render_without_traffic_or_proxy_controls() {
        let mut view = ShellView::from(&status());
        view.converter_mode = true;
        let response = AppRenderer::new()
            .unwrap()
            .respond("GET", "/", &view)
            .unwrap();
        let html = String::from_utf8(response.body).unwrap();
        let start = html.find("<converter-host standalone").unwrap();
        let end = start + html[start..].find("</converter-host>").unwrap();
        let markup = &html[start..end];
        assert!(markup.contains("<converter-host"));
        assert!(markup.contains("Converter input"));
        assert!(!markup.contains("<app-shell"));
        assert!(!markup.contains("<proxy-toggle"));
        assert!(!markup.contains("traffic-heading"));
    }

    #[test]
    fn origin_does_not_expose_filesystem_paths() {
        let renderer = AppRenderer::new().unwrap();
        let view = ShellView::from(&status());
        assert_eq!(
            renderer
                .respond("GET", "/../../Cargo.toml", &view)
                .unwrap()
                .status,
            404
        );
        assert_eq!(renderer.respond("POST", "/", &view).unwrap().status, 405);
        assert_eq!(
            renderer.respond("HEAD", "/", &view).unwrap().body,
            [] as [u8; 0]
        );
    }

    #[test]
    fn origin_rejects_unknown_assets_and_build_metadata() {
        let renderer = AppRenderer::new().unwrap();
        let view = ShellView::from(&status());
        for path in [
            "/chunks/missing.js",
            "/chunks/../app.js",
            "/client-assets.json",
            "/client-metafile.json",
        ] {
            assert_eq!(renderer.respond("GET", path, &view).unwrap().status, 404);
        }
    }

    #[test]
    fn initial_document_has_reactive_defaults_without_loading_the_editor() {
        let response = AppRenderer::new()
            .unwrap()
            .respond("GET", "/", &ShellView::from(&status()))
            .unwrap();
        let html = String::from_utf8(response.body).unwrap();
        assert!(html.contains("Start the proxy to capture traffic."));
        assert!(html.contains("Process / PID"));
        assert!(html.contains("aria-label=\"Request order\""));
        assert!(html.contains("aria-sort=\"ascending\""));
        assert!(html.contains("Request order (#)"));
        assert!(html.contains("popovertarget=\"table-settings\""));
        assert!(html.contains("popovertarget=\"proxy-status-tools\""));
        assert!(!html.contains("Application facade ready."));
        assert!(html.contains("aria-current=\"page\""));
        assert!(!html.contains("<link rel=\"stylesheet\" href=\"/monaco.css\""));
        assert!(!html.contains("<script type=\"module\" src=\"/monaco.js\""));
    }

    #[test]
    fn persisted_and_hydrated_workspace_defaults_agree() {
        let initial: serde_json::Value = serde_json::from_str(include_str!(
            "../../../apps/desktop/ui/src/initial-state.json"
        ))
        .unwrap();
        let defaults = serde_json::to_value(transmog_app::WorkspacePreferences::default()).unwrap();
        assert_eq!(initial["workspace"], defaults);
        assert_eq!(initial["preferences"], defaults);
        assert_eq!(
            initial["networkProfiles"],
            serde_json::to_value(transmog_app::NetworkProfiles::default()).unwrap()
        );
    }
}
