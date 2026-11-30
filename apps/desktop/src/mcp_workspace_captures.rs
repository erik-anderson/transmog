//! Saved evidence exposed through authorized workspace attachments.
use super::{Error, Grant, Sha256, Value, WorkspaceSessions, invalid, json};
use crate::windows::named_workspaces::SavedCapture;
use sha2::Digest;

const PAGE_SIZE: usize = 50;

impl WorkspaceSessions {
    pub(super) async fn workspace_capture(
        &self,
        grant: &Grant,
        operation: &str,
        input: &Value,
    ) -> Result<Value, Error> {
        self.require_instance(input)?;
        grant.require_saved_workspace_captures()?;
        let session = input["sessionId"]
            .as_str()
            .expect("validated attachment ID");
        let named = self.desktop.named.clone();
        if operation == "transmog_workspace_capture_open" {
            let (attachment, _write) = self.lock_attachment(grant, session).await?;
            let workspace = attachment.workspace_id;
            let adapter = self.adapter(&workspace).await?;
            let capture_id = input["captureId"]
                .as_str()
                .expect("validated capture ID")
                .to_owned();
            let source_workspace = workspace.clone();
            let mut result = adapter.open_workspace_capture(grant, input, move || {
                let capture = named
                    .saved_captures(&source_workspace)
                    .map_err(|_| storage_unavailable())?
                    .into_iter()
                    .find(|capture| saved_capture_id(&source_workspace, capture) == capture_id)
                    .ok_or_else(capture_unavailable)?;
                let file = named
                    .open_saved_capture(&source_workspace, &capture)
                    .map_err(|_| capture_unavailable())?;
                Ok((capture.name, file))
            })?;
            result["workspaceId"] = json!(workspace);
            return Ok(result);
        }

        let workspace = self.attachment(grant, session)?.workspace_id;
        let source_workspace = workspace.clone();
        let captures = tokio::task::spawn_blocking(move || named.saved_captures(&source_workspace))
            .await
            .map_err(|_| storage_unavailable())?
            .map_err(|_| storage_unavailable())?;
        self.base.check_current_grant(grant)?;
        self.attachment(grant, session)?;
        capture_page(&workspace, session, captures, input["cursor"].as_str())
    }
}

fn saved_capture_id(workspace: &str, capture: &SavedCapture) -> String {
    let mut digest = Sha256::new();
    digest.update(workspace.as_bytes());
    digest.update([0]);
    digest.update(capture.name.as_bytes());
    digest.update([0]);
    for time in capture.file_times {
        digest.update(time.to_le_bytes());
    }
    digest.update(capture.size_bytes.to_le_bytes());
    format!("saved-{}", hex::encode(&digest.finalize()[..16]))
}

fn capture_page(
    workspace: &str,
    session: &str,
    captures: Vec<SavedCapture>,
    cursor: Option<&str>,
) -> Result<Value, Error> {
    let mut order = Sha256::new();
    order.update(session.as_bytes());
    order.update([0]);
    let rows: Vec<_> = captures
        .into_iter()
        .map(|capture| {
            let id = saved_capture_id(workspace, &capture);
            order.update(id.as_bytes());
            (id, capture)
        })
        .collect();
    let order = hex::encode(&order.finalize()[..12]);
    let mut offset = 0;
    if let Some(cursor) = cursor {
        let (position, expected_order) = cursor
            .split_once('|')
            .ok_or_else(|| invalid("Invalid saved capture cursor."))?;
        offset = position
            .parse::<usize>()
            .map_err(|_| invalid("Invalid saved capture cursor."))?;
        if expected_order != order {
            return Err(Error {
                code: "stale_cursor",
                message: "The saved capture list changed. Request its first page again.".into(),
            });
        }
        if offset == 0 || !offset.is_multiple_of(PAGE_SIZE) || offset >= rows.len() {
            return Err(invalid("Invalid saved capture cursor."));
        }
    }
    let next = offset + PAGE_SIZE;
    let next_cursor = (next < rows.len()).then(|| format!("{next}|{order}"));
    let captures: Vec<_> = rows
        .into_iter()
        .skip(offset)
        .take(PAGE_SIZE)
        .map(|(id, capture)| {
            json!({
                "captureId":id, "name":capture.name, "format":"native",
                "savedAtMs":capture.saved_at_ms, "sizeBytes":capture.size_bytes,
            })
        })
        .collect();
    Ok(json!({
        "workspaceId":workspace, "sessionId":session, "captures":captures, "nextCursor":next_cursor,
    }))
}

fn storage_unavailable() -> Error {
    Error {
        code: "capture_unavailable",
        message: "Saved workspace captures could not be read.".into(),
    }
}

fn capture_unavailable() -> Error {
    Error {
        code: "capture_unavailable",
        message: "This saved capture is unavailable in the workspace.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::{mcp::DesktopProxy, tests::isolated_proxy_desktop};
    use std::{fs, time::Duration};
    use transmog_capture::{CaptureEncoding, CaptureLimits, CapturePassword, CaptureWriter};
    use transmog_mcp::{AccessManager, AgentApplication, Handler};

    #[test]
    fn capture_pages_are_bounded_and_attachment_specific() {
        let captures = || {
            (0..=PAGE_SIZE)
                .map(|number| SavedCapture {
                    name: format!("Run {number}.tmcap"),
                    saved_at_ms: None,
                    size_bytes: 100,
                    file_times: [0; 2],
                })
                .collect::<Vec<_>>()
        };
        let first = capture_page("billing", "ws-first", captures(), None).unwrap();
        assert_eq!(first["captures"].as_array().unwrap().len(), PAGE_SIZE);
        let cursor = first["nextCursor"].as_str();
        let last = capture_page("billing", "ws-first", captures(), cursor).unwrap();
        assert_eq!(last["captures"].as_array().unwrap().len(), 1);
        assert!(last["nextCursor"].is_null());
        assert_eq!(
            capture_page("billing", "ws-other", captures(), cursor)
                .unwrap_err()
                .code,
            "stale_cursor"
        );
        let mut added = captures();
        added[0].file_times[1] += 1;
        assert_eq!(
            capture_page("billing", "ws-first", added, cursor)
                .unwrap_err()
                .code,
            "stale_cursor"
        );
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "Exercise the public MCP tool sequence and its authorization boundaries."
    )]
    async fn granted_saved_captures_open_privately_and_retries_use_the_same_session() {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        let desktop = isolated_proxy_desktop(root).await;
        desktop.named.bind("unnamed", "main").unwrap();
        desktop.named.focused("main");
        let workspace = desktop.named.create("Billing".into()).unwrap();
        let other = desktop.named.create("Checkout".into()).unwrap();
        for id in [&workspace, &other] {
            let folder = desktop
                .named
                .summaries()
                .1
                .into_iter()
                .find(|row| &row.workspace_id == id)
                .unwrap()
                .folder_name;
            let file =
                fs::File::create(root.join("Workspaces").join(folder).join("Existing.tmcap"))
                    .unwrap();
            let password = (id == &other).then(|| CapturePassword::new("fixture password".into()));
            CaptureWriter::with_encoding(
                file,
                CaptureLimits::default(),
                &CaptureEncoding { password },
            )
            .unwrap()
            .seal()
            .unwrap();
        }
        let access = AccessManager::open(None).unwrap();
        access.set_enabled(true).unwrap();
        let key = |permissions: Value, scope: Value, workspace_ids: Value| {
            access
                .create(
                    serde_json::from_value(json!({
                        "name":"Test inspector", "permissions":permissions,
                        "scope":scope, "workspaceIds":workspace_ids,
                    }))
                    .unwrap(),
                )
                .unwrap()
                .0
        };
        let all = json!({"kind":"all"});
        let permissions = json!(["inspect", "load-captures"]);
        let allowed = key(permissions.clone(), all.clone(), json!([workspace, other]));
        let outsider = key(permissions.clone(), all.clone(), json!([other]));
        let inspect_only = key(json!(["inspect"]), all, json!([workspace]));
        let hosts = key(
            permissions,
            json!({"kind":"hosts","hosts":["example.test"]}),
            json!([workspace]),
        );
        let base = AgentApplication::new(
            desktop.application.clone(),
            access,
            root.to_owned(),
            std::sync::Arc::new(DesktopProxy(desktop.clone())),
        )
        .unwrap();
        let services = WorkspaceSessions::new(desktop.clone(), root.to_owned(), base.clone());
        let invoke = |grant: &Grant, tool: &str, input: Value| {
            services.call(grant.clone(), tool.to_owned(), input)
        };
        let instance = base.instance_id();
        let attach = |grant: &Grant, id: &str| {
            invoke(
                grant,
                "transmog_workspace_attach",
                json!({
                    "instanceId":instance,"workspaceId":id,
                }),
            )
        };
        let billing = attach(&allowed, &workspace).await.unwrap()["sessionId"].clone();
        let checkout = attach(&allowed, &other).await.unwrap()["sessionId"].clone();
        let list = |grant: &Grant, session_id: Value| {
            invoke(
                grant,
                "transmog_workspace_capture_list",
                json!({
                    "instanceId":instance,"sessionId":session_id,
                }),
            )
        };
        let entries = list(&allowed, billing.clone()).await.unwrap();
        let id = entries["captures"][0]["captureId"].clone();
        assert_eq!(entries["captures"][0]["name"], "Existing.tmcap");
        assert!(entries["captures"][0].get("path").is_none());
        let encrypted_id =
            list(&allowed, checkout.clone()).await.unwrap()["captures"][0]["captureId"].clone();
        assert_ne!(encrypted_id, id);
        assert_eq!(
            list(&outsider, billing.clone()).await.unwrap_err().code,
            "workspace_unavailable"
        );
        for restricted in [&inspect_only, &hosts] {
            let attachment = attach(restricted, &workspace).await.unwrap();
            assert_eq!(
                list(restricted, attachment["sessionId"].clone())
                    .await
                    .unwrap_err()
                    .code,
                "permission_denied"
            );
        }
        let open = |attachment: Value, capture: Value, operation_id: &str| {
            invoke(
                &allowed,
                "transmog_workspace_capture_open",
                json!({
                    "instanceId":instance,"sessionId":attachment,"captureId":capture,"operationId":operation_id,
                }),
            )
        };
        assert_eq!(
            open(billing.clone(), json!("../Existing.tmcap"), "filename")
                .await
                .unwrap_err()
                .code,
            "invalid_input"
        );
        let wait = |operation: Value| {
            let grant = &allowed;
            async move {
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let status = invoke(grant, "transmog_operation_status", json!({
                            "instanceId":instance,"sessionId":operation["sessionId"],"operationId":operation["operationId"],
                        })).await.unwrap();
                        if status["state"] != "pending" {
                            break status;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }).await.unwrap()
            }
        };
        let opened = open(billing.clone(), id.clone(), "open").await.unwrap();
        assert_ne!(opened["sessionId"], billing);
        let completed = wait(opened).await;
        assert_eq!(completed["state"], "completed", "{completed}");
        assert_eq!(completed["result"]["name"], "Existing.tmcap");
        assert_eq!(
            open(billing, id.clone(), "open").await.unwrap()["sessionId"],
            completed["sessionId"]
        );
        let rejected = wait(open(checkout.clone(), id, "foreign-capture").await.unwrap()).await;
        assert_eq!(rejected["state"], "failed");
        assert_eq!(rejected["error"]["code"], "capture_unavailable");
        let sessions = invoke(
            &allowed,
            "transmog_session_list",
            json!({"instanceId":instance}),
        )
        .await
        .unwrap();
        assert_eq!(sessions["sessions"].as_array().unwrap().len(), 1);
        let encrypted = wait(open(checkout, encrypted_id, "encrypted").await.unwrap()).await;
        assert_eq!(encrypted["state"], "waiting-password", "{encrypted}");
        let encrypted_session = encrypted["sessionId"].as_str().unwrap();
        assert!(services.review_adapter(encrypted_session).is_err());
        let password = services
            .capture_password_adapter(encrypted_session, "encrypted")
            .unwrap();
        password
            .supply_capture_password(encrypted_session, "encrypted", "fixture password".into())
            .unwrap();
        assert_eq!(wait(encrypted).await["state"], "completed");
        assert_eq!(desktop.named.summaries().0.as_deref(), Some("unnamed"));
        assert_eq!(
            desktop.application.loaded_capture_ids(),
            Vec::<String>::new()
        );
        assert_eq!(
            desktop
                .named
                .get_or_load(&workspace, &desktop)
                .await
                .unwrap()
                .loaded_capture_ids(),
            Vec::<String>::new()
        );
    }
}
