//! Routes authenticated MCP operations to one immutable workspace attachment.
use super::{DesktopProxy, DesktopState};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, atomic::Ordering},
};
use transmog_mcp::{AccessManager, AgentApplication, CallFuture, Error, Grant, Handler};

#[path = "mcp_workspace_captures.rs"]
mod captures;

#[derive(Clone)]
struct Attachment {
    workspace_id: String,
    grant_id: String,
    revision: u64,
    writes: Arc<tokio::sync::Mutex<()>>,
}

struct Adapter {
    application: Arc<AgentApplication>,
    maintenance: tokio::task::JoinHandle<()>,
}

impl Drop for Adapter {
    fn drop(&mut self) {
        self.maintenance.abort();
    }
}

pub(super) struct WorkspaceSessions {
    desktop: DesktopState,
    root: PathBuf,
    base: Arc<AgentApplication>,
    adapters: Mutex<BTreeMap<String, Adapter>>,
    loading: tokio::sync::Mutex<()>,
    attachment_changes: tokio::sync::Mutex<()>,
    attachments: Mutex<BTreeMap<String, Attachment>>,
}

impl WorkspaceSessions {
    pub fn new(desktop: DesktopState, root: PathBuf, base: Arc<AgentApplication>) -> Self {
        base.bind_workspace("unnamed".into());
        Self {
            desktop,
            root,
            base,
            adapters: Mutex::default(),
            loading: tokio::sync::Mutex::new(()),
            attachment_changes: tokio::sync::Mutex::new(()),
            attachments: Mutex::default(),
        }
    }

    fn adapters(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Adapter>> {
        self.adapters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn active_adapters(&self) -> Vec<Arc<AgentApplication>> {
        let mut result = vec![self.base.clone()];
        result.extend(
            self.adapters()
                .values()
                .map(|adapter| adapter.application.clone()),
        );
        result
    }

    pub fn review_adapter(&self, session: &str) -> Result<Arc<AgentApplication>, Error> {
        self.active_adapters()
            .into_iter()
            .find(|app| app.review_session(session).is_ok())
            .ok_or_else(|| Error {
                code: "session_unavailable",
                message: "The private inspection session is unavailable.".into(),
            })
    }

    pub(super) fn capture_password_adapter(
        &self,
        session: &str,
        operation: &str,
    ) -> Result<Arc<AgentApplication>, Error> {
        self.active_adapters()
            .into_iter()
            .find(|app| app.has_capture_password_prompt(session, operation))
            .ok_or_else(|| invalid("This password request ended."))
    }

    fn attachments(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Attachment>> {
        self.attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) async fn adapter(&self, id: &str) -> Result<Arc<AgentApplication>, Error> {
        if id == "unnamed" {
            self.desktop
                .named
                .get_or_load(id, &self.desktop)
                .await
                .map_err(|message| Error {
                    code: "workspace_unavailable",
                    message,
                })?;
            return Ok(self.base.clone());
        }
        let _loading = self.loading.lock().await;
        if let Some(adapter) = self.adapters().get(id) {
            return Ok(adapter.application.clone());
        }
        let application = self
            .desktop
            .named
            .get_or_load(id, &self.desktop)
            .await
            .map_err(|message| Error {
                code: "workspace_unavailable",
                message,
            })?;
        let state = self.desktop.for_application(application.clone());
        let application = self.base.for_workspace(
            application,
            self.root.join("agent-workspaces").join(id),
            Arc::new(DesktopProxy(state)),
            id.to_owned(),
        )?;
        let maintenance = application.start_maintenance();
        self.adapters().insert(
            id.into(),
            Adapter {
                application: application.clone(),
                maintenance,
            },
        );
        Ok(application)
    }

    fn require_instance(&self, input: &Value) -> Result<(), Error> {
        if input["instanceId"].as_str() != Some(self.base.instance_id()) {
            return Err(Error {
                code: "stale_instance",
                message: "Reconnect to the current Transmog instance.".into(),
            });
        }
        Ok(())
    }

    async fn attach(
        &self,
        grant: &Grant,
        workspace_id: &str,
        reason: &str,
    ) -> Result<Value, Error> {
        if !grant.workspace_ids.contains(workspace_id) {
            return Err(unavailable());
        }
        let _transition = self.attachment_changes.lock().await;
        self.base.check_current_grant(grant)?;
        self.adapter(workspace_id).await?;
        self.base.check_current_grant(grant)?;
        let mut attachments = self.attachments();
        attachments.retain(|_, item| item.grant_id != grant.id || item.revision >= grant.revision);
        let session = if let Some((id, _)) = attachments.iter().find(|(_, item)| {
            item.grant_id == grant.id
                && item.revision == grant.revision
                && item.workspace_id == workspace_id
        }) {
            id.clone()
        } else {
            let mut nonce = [0u8; 16];
            getrandom::fill(&mut nonce).map_err(|_| Error {
                code: "internal",
                message: "Attachment identity is unavailable.".into(),
            })?;
            let id = format!("ws-{}", hex::encode(nonce));
            attachments.insert(
                id.clone(),
                Attachment {
                    workspace_id: workspace_id.into(),
                    grant_id: grant.id.clone(),
                    revision: grant.revision,
                    writes: Arc::default(),
                },
            );
            id
        };
        Ok(json!({"workspaceId":workspace_id,"sessionId":session,"selectionReason":reason}))
    }

    fn attachment(&self, grant: &Grant, id: &str) -> Result<Attachment, Error> {
        self.attachments()
            .get(id)
            .filter(|item| {
                item.grant_id == grant.id
                    && item.revision == grant.revision
                    && grant.workspace_ids.contains(&item.workspace_id)
            })
            .cloned()
            .ok_or_else(unavailable)
    }

    async fn lock_attachment(
        &self,
        grant: &Grant,
        id: &str,
    ) -> Result<(Attachment, tokio::sync::OwnedMutexGuard<()>), Error> {
        let guard = self.attachment(grant, id)?.writes.lock_owned().await;
        // A detach or grant update may have removed the handle while this call waited.
        self.base.check_current_grant(grant)?;
        Ok((self.attachment(grant, id)?, guard))
    }

    fn collection_generation(&self, workspace: &str) -> Result<u64, Error> {
        if self.desktop.closing.load(Ordering::Acquire) {
            return Err(Error {
                code: "workspace_unavailable",
                message: "Transmog is closing for an update.".into(),
            });
        }
        self.desktop
            .named
            .collection_generation(workspace)
            .map_err(|message| Error {
                code: "workspace_unavailable",
                message: message.into(),
            })
    }

    fn private_adapter(
        &self,
        grant: &Grant,
        session: &str,
        operation_id: Option<&str>,
    ) -> Option<(String, Arc<AgentApplication>)> {
        let matches = |adapter: &AgentApplication| {
            adapter.has_private_session(grant, session)
                || operation_id.is_some_and(|id| {
                    adapter.has_listener_operation_for_session(grant, session, id)
                        || adapter.has_workspace_capture_operation(grant, session, id)
                })
        };
        if matches(&self.base) {
            return Some(("unnamed".into(), self.base.clone()));
        }
        self.adapters().iter().find_map(|(id, adapter)| {
            (grant.workspace_ids.contains(id) && matches(&adapter.application))
                .then(|| (id.clone(), adapter.application.clone()))
        })
    }

    pub async fn end_all(&self) -> Result<(), Error> {
        let _transition = self.attachment_changes.lock().await;
        let attachments = std::mem::take(&mut *self.attachments());
        for attachment in attachments.into_values() {
            let _write = attachment.writes.lock().await;
        }
        let _loading = self.loading.lock().await;
        let mut result = Ok(());
        for adapter in self.active_adapters() {
            result = adapter.end_all().await.and(result);
        }
        result
    }

    pub fn open_session_registries(&self) {
        for adapter in self.active_adapters() {
            adapter.open_session_registry();
        }
    }

    pub async fn reconcile(&self, access: &AccessManager) -> Result<(), Error> {
        {
            let _transition = self.attachment_changes.lock().await;
            let revisions = access
                .status()
                .grants
                .into_iter()
                .filter(|grant| !grant.revoked)
                .map(|grant| (grant.id, grant.revision))
                .collect::<BTreeMap<_, _>>();
            self.attachments().retain(|_, attachment| {
                revisions.get(&attachment.grant_id) == Some(&attachment.revision)
            });
        }
        let mut result = Ok(());
        for adapter in self.active_adapters() {
            result = adapter.reconcile().await.and(result);
        }
        result
    }

    async fn detach(&self, grant: &Grant, session: &str, input: &Value) -> Result<Value, Error> {
        self.require_instance(input)?;
        let _transition = self.attachment_changes.lock().await;
        let attachment = self.attachment(grant, session)?;
        let _write = attachment.writes.lock().await;
        self.adapter(&attachment.workspace_id)
            .await?
            .detach(grant)
            .await?;
        self.attachments().remove(session);
        Ok(json!({"closed":true}))
    }

    fn inventory(
        &self,
        grant: &Grant,
    ) -> (Option<String>, Vec<super::super::named_workspaces::Summary>) {
        let (active, mut rows) = self.desktop.named.summaries();
        rows.retain(|row| grant.workspace_ids.contains(&row.workspace_id));
        (active.filter(|id| grant.workspace_ids.contains(id)), rows)
    }

    fn page(
        instance_id: &str,
        mut rows: Vec<super::super::named_workspaces::Summary>,
        active: Option<&str>,
        attached: Option<&str>,
        input: &Value,
    ) -> Result<Value, Error> {
        // Retain the initial attachment and active workspace in the paging order.
        let cursor = input["cursor"].as_str();
        let query = input["query"].as_str();
        if cursor.is_some() && query.is_some() {
            return Err(invalid(
                "Specify a workspace query or a continuation cursor.",
            ));
        }
        let mut skip = 0;
        let mut first = attached.unwrap_or_default().to_owned();
        let mut second = active.unwrap_or_default().to_owned();
        let mut expected_order = None;
        if let Some(cursor) = cursor {
            let parts = cursor.splitn(4, '|').collect::<Vec<_>>();
            if let [offset, a, b, order] = parts.as_slice() {
                skip = offset
                    .parse::<usize>()
                    .map_err(|_| invalid("Invalid workspace cursor."))?;
                first = (*a).into();
                second = (*b).into();
                expected_order = Some(*order);
            } else {
                return Err(invalid("Invalid workspace cursor."));
            }
        }
        if let Some(query) = query {
            let query = query.to_lowercase();
            rows.retain(|row| label(&row.name).to_lowercase().contains(&query));
        }
        rows.sort_by_key(|row| {
            let priority = if row.workspace_id == first {
                0
            } else if row.workspace_id == second {
                1
            } else if row.state != "closed" {
                2
            } else if row.pinned {
                3
            } else {
                4
            };
            (priority, row.workspace_id.clone())
        });
        let count = rows.len();
        let order = if query.is_none() {
            let mut digest = Sha256::new();
            digest.update(instance_id.as_bytes());
            digest.update([0]);
            for row in &rows {
                digest.update(row.workspace_id.as_bytes());
                digest.update([0]);
            }
            hex::encode(&digest.finalize()[..12])
        } else {
            String::new()
        };
        if expected_order.is_some_and(|expected| expected != order) {
            return Err(Error {
                code: "stale_cursor",
                message: "The workspace list changed. Request its first page again.".into(),
            });
        }
        if query.is_some() {
            // Search over the full authorized inventory in one bounded response.
            rows.truncate(128);
        } else {
            rows = rows.into_iter().skip(skip).take(12).collect();
        }
        let next = (query.is_none() && skip.saturating_add(rows.len()) < count)
            .then(|| format!("{}|{first}|{second}|{order}", skip + rows.len()));
        let rows = rows
            .into_iter()
            .map(|row| {
                json!({
                    "workspaceId":row.workspace_id,"name":label(&row.name),"state":row.state,
                    "routing":row.routing,"recording":row.recording,"archived":row.archived,
                })
            })
            .collect::<Vec<_>>();
        Ok(
            json!({"activeWorkspaceId":active,"availableCount":count,"workspaces":rows,"nextCursor":next}),
        )
    }

    async fn connect(&self, grant: Grant, input: &Value, connect: bool) -> Result<Value, Error> {
        let (active, rows) = self.inventory(&grant);
        let requested_id = input["workspaceId"].as_str();
        let requested_name = input["workspaceName"].as_str();
        let selected = if connect {
            match (requested_id, requested_name) {
                (Some(_), Some(_)) => return Err(invalid("Specify a workspace ID or name.")),
                (Some(id), None) => Some(id.into()),
                (None, Some(name)) => {
                    let matches = rows
                        .iter()
                        .filter(|row| label(&row.name) == name)
                        .collect::<Vec<_>>();
                    match matches.as_slice() {
                        [row] => Some(row.workspace_id.clone()),
                        [] => return Err(unavailable()),
                        _ => {
                            return Err(Error {
                                code: "ambiguous_workspace",
                                message: format!(
                                    "Use one of these workspace IDs: {}",
                                    matches
                                        .iter()
                                        .map(|row| row.workspace_id.as_str())
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                ),
                            });
                        }
                    }
                }
                (None, None) => active.clone(),
            }
        } else {
            input["sessionId"]
                .as_str()
                .map(|id| self.attachment(&grant, id))
                .transpose()?
                .map(|item| item.workspace_id)
        };
        let mut context = Self::page(
            self.base.instance_id(),
            rows,
            active.as_deref(),
            selected.as_deref(),
            &json!({}),
        )?;
        let reason = if requested_id.is_some() || requested_name.is_some() {
            "requested"
        } else {
            "desktopActive"
        };
        context["attached"] = match (connect, selected.as_deref(), input["sessionId"].as_str()) {
            (true, Some(id), _) => self.attach(&grant, id, reason).await?,
            (false, Some(id), Some(session)) => json!({"workspaceId":id,"sessionId":session}),
            _ => Value::Null,
        };
        let adapter = if let Some(id) = selected.as_deref() {
            self.adapter(id).await?
        } else {
            self.base.clone()
        };
        let workspace_ids = grant.workspace_ids.clone();
        let mut result = adapter
            .call(grant, "transmog_status".into(), json!({}))
            .await?;
        if selected.is_none() {
            result["proxy"] = Value::Null;
            result["recordingActive"] = Value::Null;
        }
        result["grant"]["workspaceIds"] = json!(workspace_ids);
        result["workspaceContext"] = context;
        Ok(result)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Keep workspace authorization and tool routing together."
    )]
    async fn route(&self, grant: Grant, name: &str, mut input: Value) -> Result<Value, Error> {
        transmog_mcp::validate_tool_input(name, &input)?;
        self.base.check_current_grant(&grant)?;
        match name {
            "transmog_connect" | "transmog_status" => {
                return self
                    .connect(grant, &input, name == "transmog_connect")
                    .await;
            }
            "transmog_workspace_list" => {
                let (active, rows) = self.inventory(&grant);
                return Self::page(
                    self.base.instance_id(),
                    rows,
                    active.as_deref(),
                    None,
                    &input,
                );
            }
            "transmog_workspace_attach" => {
                self.require_instance(&input)?;
                return self
                    .attach(
                        &grant,
                        input["workspaceId"].as_str().unwrap_or_default(),
                        "requested",
                    )
                    .await;
            }
            "transmog_workspace_capture_list" | "transmog_workspace_capture_open" => {
                return self.workspace_capture(&grant, name, &input).await;
            }
            "transmog_session_list" => {
                let mut result = self
                    .base
                    .call(grant.clone(), name.into(), input.clone())
                    .await?;
                let adapters: Vec<_> = self
                    .adapters()
                    .iter()
                    .filter(|(id, _)| grant.workspace_ids.contains(*id))
                    .map(|(_, adapter)| adapter.application.clone())
                    .collect();
                for adapter in adapters {
                    let result_for_workspace = adapter
                        .call(grant.clone(), name.into(), input.clone())
                        .await?;
                    if let (Some(all), Some(more)) = (
                        result["sessions"].as_array_mut(),
                        result_for_workspace["sessions"].as_array(),
                    ) {
                        all.extend(more.iter().cloned());
                    }
                }
                if let Some(object) = result.as_object_mut() {
                    object.remove("mainSessionId");
                }
                return Ok(result);
            }
            _ => {}
        }
        let session = input["sessionId"].as_str().map(str::to_owned);
        let workspace_session = input["workspaceSessionId"].as_str().map(str::to_owned);
        let _private_write;
        let private_workspace = if let Some(id) = workspace_session.as_deref() {
            let (attachment, guard) = self.lock_attachment(&grant, id).await?;
            _private_write = guard;
            // The adapter already identifies the workspace. Keep request retries
            // identical if the key later obtains a new attachment to it.
            input["workspaceSessionId"] = json!("main");
            Some(attachment)
        } else {
            None
        };
        let retained_operation = match name {
            "transmog_session_listener_stop"
            | "transmog_operation_status"
            | "transmog_operation_cancel" => input["operationId"].as_str(),
            _ => None,
        };
        let mut workspace_id = None;
        let mut attachment_id = None;
        let mut parent_id = None;
        let mut substituted_session = false;
        let mut collection_write = None;
        let _write;
        let adapter = if let Some(session) = session.as_deref() {
            if session.starts_with("ws-") {
                if name == "transmog_session_close" {
                    return self.detach(&grant, session, &input).await;
                }
                let collection = if matches!(
                    name,
                    "transmog_proxy_start"
                        | "transmog_proxy_stop"
                        | "transmog_recording_start"
                        | "transmog_recording_stop"
                ) {
                    let workspace = self.attachment(&grant, session)?.workspace_id;
                    let generation = self.collection_generation(&workspace)?;
                    // Close drains attachment writes while holding this lock.
                    // Acquire it first to preserve that ordering.
                    Some((
                        generation,
                        self.desktop.named.opening.clone().lock_owned().await,
                    ))
                } else {
                    None
                };
                let attachment = if collection.is_some()
                    || transmog_mcp::workspace_control_tool(name)
                    || matches!(name, "transmog_rule_prepare" | "transmog_rule_update")
                {
                    let (attachment, guard) = self.lock_attachment(&grant, session).await?;
                    if let Some((generation, opening)) = collection {
                        if generation != self.collection_generation(&attachment.workspace_id)? {
                            return Err(Error {
                                code: "workspace_unavailable",
                                message: "The workspace began closing while this command was waiting. Retry if you still want to change collection.".into(),
                            });
                        }
                        collection_write = Some((opening, guard));
                    } else {
                        _write = guard;
                    }
                    attachment
                } else {
                    self.attachment(&grant, session)?
                };
                let adapter = self.adapter(&attachment.workspace_id).await?;
                workspace_id = Some(attachment.workspace_id);
                attachment_id = Some(session);
                if matches!(
                    name,
                    "transmog_operation_status" | "transmog_operation_cancel"
                ) {
                    input
                        .as_object_mut()
                        .expect("tool arguments")
                        .remove("sessionId");
                } else {
                    input["sessionId"] = json!("main");
                    substituted_session = true;
                }
                adapter
            } else if let Some((id, adapter)) =
                self.private_adapter(&grant, session, retained_operation)
            {
                parent_id = Some(id.clone());
                if matches!(
                    name,
                    "transmog_session_live_subscribe"
                        | "transmog_session_live_unsubscribe"
                        | "transmog_rule_publish"
                ) && private_workspace
                    .as_ref()
                    .is_none_or(|workspace| workspace.workspace_id != id)
                {
                    return Err(invalid(
                        "Specify the workspace attachment this private session was created for.",
                    ));
                }
                adapter
            } else {
                return Err(unavailable());
            }
        } else if let Some(workspace) = private_workspace {
            workspace_id = Some(workspace.workspace_id.clone());
            self.adapter(&workspace.workspace_id).await?
        } else if matches!(
            name,
            "transmog_session_create"
                | "transmog_session_listen"
                | "transmog_sensitive_access_request"
                | "transmog_sensitive_access_status"
                | "transmog_operation_status"
                | "transmog_operation_cancel"
        ) {
            self.base.clone()
        } else {
            return Err(invalid(
                "Pass the sessionId returned by connect or workspace attach.",
            ));
        };
        // Private session IDs serve only the private operations. Calls without a
        // workspace target cannot fall through to the adapter's live controls.
        if attachment_id.is_none() && transmog_mcp::workspace_control_tool(name) {
            return Err(invalid("This operation requires a workspace attachment."));
        }
        if name == "transmog_recording_start" && session.is_none() {
            return Err(invalid("Pass a workspace or private listener sessionId."));
        }
        let mut result = if let Some(guards) = collection_write {
            let grant = grant.clone();
            let operation = name.to_owned();
            // Collection can finish after the MCP connection drops. Keep both
            // close and detach behind the admitted operation until it settles.
            tokio::spawn(async move {
                let _guards = guards;
                adapter.call(grant, operation, input).await
            })
            .await
            .map_err(|_| Error {
                code: "unavailable",
                message: "The workspace collection command ended unexpectedly.".into(),
            })?
        } else {
            adapter.call(grant.clone(), name.into(), input).await
        }?;
        let root_session = attachment_id.map(str::to_owned).or_else(|| {
            let parent = parent_id.as_deref()?;
            self.attachments().iter().find_map(|(handle, attachment)| {
                (attachment.workspace_id == parent
                    && attachment.grant_id == grant.id
                    && attachment.revision == grant.revision)
                    .then(|| handle.clone())
            })
        });
        rewrite_session_ids(name, &mut result, root_session.as_deref());
        if let Some(id) = workspace_id
            && let Some(object) = result.as_object_mut()
        {
            object.insert("workspaceId".into(), json!(id));
            if substituted_session {
                object.insert("sessionId".into(), json!(attachment_id));
            }
        }
        Ok(result)
    }
}

impl Handler for WorkspaceSessions {
    fn call(&self, grant: Grant, operation: String, input: Value) -> CallFuture<'_> {
        Box::pin(async move { self.route(grant, &operation, input).await })
    }
}

fn label(name: &str) -> &str {
    if name.is_empty() {
        "Unnamed workspace"
    } else {
        name
    }
}

fn rewrite_session_ids(tool: &str, result: &mut Value, root_session: Option<&str>) {
    let translate = |record: &mut Value| {
        if let Some(object) = record.as_object_mut()
            && object.get("sessionId").is_some_and(|id| id == "main")
        {
            if let Some(id) = root_session {
                object.insert("sessionId".into(), json!(id));
            } else {
                object.remove("sessionId");
            }
        }
    };
    translate(result);
    // These nested records carry MCP session identities. Evidence and authored
    // values can contain an identically named JSON field with unrelated meaning.
    match tool {
        "transmog_rules_list" => {
            if let Some(rules) = result.get_mut("rules").and_then(Value::as_array_mut) {
                rules.iter_mut().for_each(translate);
            }
        }
        "transmog_rule_get" => {
            if let Some(summary) = result.get_mut("summary") {
                translate(summary);
            }
        }
        "transmog_operation_status" | "transmog_operation_cancel" | "transmog_request_status" => {
            if let Some(summary) = result.get_mut("result") {
                translate(summary);
            }
        }
        _ => {}
    }
}

fn unavailable() -> Error {
    Error {
        code: "workspace_unavailable",
        message: "That workspace or attachment is unavailable.".into(),
    }
}

fn invalid(message: &str) -> Error {
    Error {
        code: "invalid_input",
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_mcp_metadata_uses_the_attachment_without_changing_evidence() {
        for (tool, mut reply, pointer) in [
            (
                "transmog_rules_list",
                json!({"rules":[{"sessionId":"main"}]}),
                "/rules/0",
            ),
            (
                "transmog_rule_get",
                json!({"summary":{"sessionId":"main"}}),
                "/summary",
            ),
            (
                "transmog_request_status",
                json!({"result":{"sessionId":"main"}}),
                "/result",
            ),
            (
                "transmog_operation_status",
                json!({"result":{"sessionId":"main"}}),
                "/result",
            ),
        ] {
            let original = json!({"sessionId":"main"});
            reply.pointer_mut(pointer).unwrap()["data"] = original.clone();
            let mut detached = reply.clone();
            rewrite_session_ids(tool, &mut reply, Some("ws-current"));
            rewrite_session_ids(tool, &mut detached, None);
            assert_eq!(reply.pointer(pointer).unwrap()["sessionId"], "ws-current");
            assert!(
                detached
                    .pointer(pointer)
                    .unwrap()
                    .get("sessionId")
                    .is_none()
            );
            assert_eq!(reply.pointer(pointer).unwrap()["data"], original);
            assert_eq!(detached.pointer(pointer).unwrap()["data"], original);
        }
    }

    #[tokio::test]
    async fn queued_collection_commands_cannot_cross_a_workbench_close() {
        use std::time::Duration;
        use tokio::sync::Notify;
        use transmog_mcp::ProxyHost;

        #[derive(Default)]
        struct PausedProxy {
            entered: Notify,
            resume: Notify,
        }
        impl ProxyHost for PausedProxy {
            fn start(&self) -> CallFuture<'_> {
                Box::pin(async {
                    self.entered.notify_one();
                    self.resume.notified().await;
                    Ok(json!({}))
                })
            }
        }

        let root = tempfile::tempdir().unwrap();
        let desktop = super::super::super::tests::isolated_proxy_desktop(root.path()).await;
        desktop.named.bind("unnamed", "main").unwrap();
        let access = AccessManager::open(None).unwrap();
        access.set_enabled(true).unwrap();
        let (grant, _) = access
            .create(
                serde_json::from_value(json!({
                    "name":"Collection", "permissions":["collect"],
                    "scope":{"kind":"all"}, "workspaceIds":["unnamed"]
                }))
                .unwrap(),
            )
            .unwrap();
        let host = Arc::new(PausedProxy::default());
        let base = AgentApplication::new(
            desktop.application.clone(),
            access,
            root.path().into(),
            host.clone(),
        )
        .unwrap();
        let services = WorkspaceSessions::new(desktop.clone(), root.path().into(), base.clone());
        let attachment = services
            .attach(&grant, "unnamed", "requested")
            .await
            .unwrap();
        let input = json!({"sessionId":attachment["sessionId"]});
        let invoke = |name: &str| services.call(grant.clone(), name.to_owned(), input.clone());

        let opening = desktop.named.opening.lock().await;
        let mut queued_start = invoke("transmog_proxy_start");
        std::future::poll_fn(|cx| {
            let result = queued_start.as_mut().poll(cx);
            assert!(
                result.is_pending(),
                "The start must queue behind close: {result:?}"
            );
            std::task::Poll::Ready(())
        })
        .await;
        assert!(desktop.named.begin_close("main"));
        let during_close = invoke("transmog_recording_start").await.unwrap_err();
        assert_eq!(during_close.code, "workspace_unavailable");
        desktop.named.unbind("main");
        drop(opening);
        assert_eq!(
            queued_start.await.unwrap_err().code,
            "workspace_unavailable"
        );
        assert_eq!(
            desktop.application.status().lifecycle,
            transmog_app::AppLifecycle::Stopped
        );

        // A fresh command can target the saved workspace. Its guards must stay
        // held if the connection closes after the operation has been admitted.
        let mut fresh_start = invoke("transmog_proxy_start");
        tokio::select! {
            result = &mut fresh_start => panic!("The command must reach the proxy host: {result:?}"),
            ready = tokio::time::timeout(Duration::from_secs(5), host.entered.notified()) => ready.unwrap(),
        }
        drop(fresh_start);
        assert!(desktop.named.opening.try_lock().is_err());
        host.resume.notify_one();
        let opening = tokio::time::timeout(Duration::from_secs(5), desktop.named.opening.lock())
            .await
            .unwrap();
        drop(opening);
    }

    #[tokio::test]
    async fn queued_workspace_operations_recheck_attachment_and_grant() {
        let root = tempfile::tempdir().unwrap();
        let desktop = super::super::super::tests::isolated_proxy_desktop(root.path()).await;
        let access = AccessManager::open(None).unwrap();
        access.set_enabled(true).unwrap();
        let (grant, _) = access
            .create(
                serde_json::from_value(json!({
                    "name":"Workspace control", "permissions":["modify","collect","inspect"],
                    "scope":{"kind":"all"}, "workspaceIds":["unnamed"]
                }))
                .unwrap(),
            )
            .unwrap();
        let base = AgentApplication::new(
            desktop.application.clone(),
            access.clone(),
            root.path().into(),
            Arc::new(DesktopProxy(desktop.clone())),
        )
        .unwrap();
        let services = WorkspaceSessions::new(desktop, root.path().into(), base.clone());
        let attached = services
            .attach(&grant, "unnamed", "requested")
            .await
            .unwrap();
        let session = attached["sessionId"].as_str().unwrap();
        let attachment = services.attachment(&grant, session).unwrap();
        let guard = attachment.writes.lock().await;
        let input = json!({"instanceId":base.instance_id(),"sessionId":session});
        let mut detach = std::pin::pin!(services.detach(&grant, session, &input));
        let mut begin = services.call(
            grant.clone(),
            "transmog_control_begin".into(),
            input.clone(),
        );
        let mut record = services.call(
            grant.clone(),
            "transmog_recording_start".into(),
            input.clone(),
        );
        let mut create = services.call(
            grant.clone(),
            "transmog_session_create".into(),
            json!({"instanceId":base.instance_id(),"workspaceSessionId":session}),
        );
        std::future::poll_fn(|cx| {
            assert!(detach.as_mut().poll(cx).is_pending());
            assert!(begin.as_mut().poll(cx).is_pending());
            assert!(record.as_mut().poll(cx).is_pending());
            assert!(create.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(guard);
        detach.await.unwrap();
        assert_eq!(begin.await.unwrap_err().code, "workspace_unavailable");
        assert_eq!(record.await.unwrap_err().code, "workspace_unavailable");
        assert_eq!(create.await.unwrap_err().code, "workspace_unavailable");
        assert_eq!(base.active_control_count(), 0);

        let transition = services.attachment_changes.lock().await;
        let mut attach = services.call(
            grant.clone(),
            "transmog_workspace_attach".into(),
            json!({"instanceId":base.instance_id(),"workspaceId":"unnamed"}),
        );
        std::future::poll_fn(|cx| {
            assert!(attach.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        access.revoke(Some((&grant.id, grant.revision))).unwrap();
        drop(transition);
        assert_eq!(attach.await.unwrap_err().code, "permission_denied");
        assert!(services.attachments().is_empty());
    }
    #[test]
    fn inventory_pages_and_search_cover_all_authorized_rows() {
        use super::super::super::named_workspaces::Summary;
        let rows: Vec<_> = (0..40)
            .map(|index| Summary {
                workspace_id: format!("workspace-{index:02}"),
                name: format!("Checkout {index:02}"),
                pinned: false,
                folder_name: format!("Checkout {index:02}"),
                recent_order: 0,
                archived: index == 38,
                state: "closed",
                routing: None,
                port: None,
                recording: false,
            })
            .collect();
        let first = WorkspaceSessions::page(
            "first-run",
            rows.clone(),
            Some("workspace-39"),
            Some("workspace-38"),
            &json!({}),
        )
        .unwrap();
        let first_rows = first["workspaces"].as_array().unwrap();
        assert_eq!(first_rows[0]["workspaceId"], "workspace-38");
        assert_eq!(first_rows[0]["archived"], true);
        assert_eq!(first_rows[1]["workspaceId"], "workspace-39");
        assert_eq!(first["availableCount"], 40);
        let next = WorkspaceSessions::page(
            "first-run",
            rows.clone(),
            Some("workspace-12"),
            None,
            &json!({"cursor":first["nextCursor"]}),
        )
        .unwrap();
        assert!(
            next["workspaces"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| !first_rows.contains(row))
        );
        let mut reordered = rows.clone();
        reordered[30].pinned = true;
        assert_eq!(
            WorkspaceSessions::page(
                "first-run",
                reordered,
                None,
                None,
                &json!({"cursor":first["nextCursor"]})
            )
            .unwrap_err()
            .code,
            "stale_cursor"
        );
        assert_eq!(
            WorkspaceSessions::page(
                "another-run",
                rows.clone(),
                None,
                None,
                &json!({"cursor":first["nextCursor"]})
            )
            .unwrap_err()
            .code,
            "stale_cursor"
        );
        let search = WorkspaceSessions::page(
            "first-run",
            rows,
            None,
            None,
            &json!({"query":"checkout 39"}),
        )
        .unwrap();
        assert_eq!(search["availableCount"], 1);
        assert_eq!(search["workspaces"][0]["workspaceId"], "workspace-39");
    }

    #[tokio::test]
    async fn named_private_reviews_survive_mcp_disable() {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        let desktop = super::super::super::tests::isolated_proxy_desktop(root).await;
        let workspace = desktop.named.create("Billing".into()).unwrap();
        let access = AccessManager::open(None).unwrap();
        access.set_enabled(true).unwrap();
        let (grant, _) = access
            .create(
                serde_json::from_value(json!({
                    "name":"Billing inspector","permissions":["inspect"],"scope":{"kind":"all"},
                    "workspaceIds":[workspace]
                }))
                .unwrap(),
            )
            .unwrap();
        let base = AgentApplication::new(
            desktop.application.clone(),
            access.clone(),
            root.to_owned(),
            Arc::new(DesktopProxy(desktop.clone())),
        )
        .unwrap();
        let changes = base.subscribe_changes();
        let services = WorkspaceSessions::new(desktop, root.to_owned(), base.clone());
        let attach = || {
            services.call(
                grant.clone(),
                "transmog_workspace_attach".into(),
                json!({"instanceId":base.instance_id(),"workspaceId":workspace}),
            )
        };
        let create = |handle: Value| {
            services.call(
                grant.clone(),
                "transmog_session_create".into(),
                json!({"instanceId":base.instance_id(),"workspaceSessionId":handle}),
            )
        };
        let first = attach().await.unwrap();
        let private = create(first["sessionId"].clone()).await.unwrap();
        let id = private["sessionId"].as_str().unwrap();
        let review = services
            .review_adapter(id)
            .unwrap()
            .review_session(id)
            .unwrap();
        review.set_dirty(true);

        access.set_enabled(false).unwrap();
        services.end_all().await.unwrap();
        assert!(changes.has_changed().unwrap());
        assert!(review.access_ended());
        assert_eq!(review.workspace_id().as_deref(), Some(workspace.as_str()));
        assert!(services.review_adapter(id).is_ok());

        access.set_enabled(true).unwrap();
        services.open_session_registries();
        let replacement = attach().await.unwrap();
        assert_ne!(replacement["sessionId"], first["sessionId"]);
        assert!(create(first["sessionId"].clone()).await.is_err());
        assert!(create(replacement["sessionId"].clone()).await.is_ok());
    }

    #[tokio::test]
    async fn archived_private_listener_receipts_stay_routed_to_their_workspace() {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        let desktop = super::super::super::tests::isolated_proxy_desktop(root).await;
        let workspace = desktop.named.create("Billing".into()).unwrap();
        let access = AccessManager::open(None).unwrap();
        access.set_enabled(true).unwrap();
        let permission = json!({
            "name":"Billing listener", "permissions":["collect-private"],
            "scope":{"kind":"all"}, "workspaceIds":[workspace]
        });
        let (grant, key) = access
            .create(serde_json::from_value(permission.clone()).unwrap())
            .unwrap();
        let (other_key, _) = access
            .create(serde_json::from_value(permission).unwrap())
            .unwrap();
        let base = AgentApplication::new(
            desktop.application.clone(),
            access.clone(),
            root.to_owned(),
            Arc::new(DesktopProxy(desktop.clone())),
        )
        .unwrap();
        let services = WorkspaceSessions::new(desktop, root.to_owned(), base.clone());
        let invoke = |name: &str, input: Value| services.call(grant.clone(), name.into(), input);
        let instance = base.instance_id();
        let attached = invoke(
            "transmog_workspace_attach",
            json!({"instanceId":instance,"workspaceId":workspace}),
        )
        .await
        .unwrap();
        let listener = invoke(
            "transmog_session_listen",
            json!({
                "instanceId":instance,"workspaceSessionId":attached["sessionId"],
                "operationId":"start","decryptHttps":false,
            }),
        )
        .await
        .unwrap();
        let session = &listener["sessionId"];
        let stop = json!({"instanceId":instance,"sessionId":session,"operationId":"stop"});
        invoke("transmog_session_listener_stop", stop.clone())
            .await
            .unwrap();
        invoke(
            "transmog_session_close",
            json!({"instanceId":instance,"sessionId":session}),
        )
        .await
        .unwrap();

        for operation in ["start", "stop"] {
            let poll = json!({"instanceId":instance,"sessionId":session,"operationId":operation});
            let outcome = invoke("transmog_operation_status", poll.clone())
                .await
                .unwrap();
            assert_eq!(outcome["state"], "completed");
            assert_eq!(&outcome["sessionId"], session);
            assert_eq!(outcome["result"]["agentAccessEnded"], true);
            assert!(outcome["result"]["listener"]["proxyUrl"].is_null());
            assert!(
                services
                    .call(
                        other_key.clone(),
                        "transmog_operation_status".into(),
                        poll.clone()
                    )
                    .await
                    .is_err()
            );
        }
        let retried = invoke("transmog_session_listener_stop", stop)
            .await
            .unwrap();
        assert_eq!(retried["agentAccessEnded"], true);

        access
            .update(
                &grant.id,
                grant.revision,
                serde_json::from_value(json!({
                    "name":"Billing listener", "permissions":["collect-private"],
                    "scope":{"kind":"all"}, "workspaceIds":["unnamed"]
                }))
                .unwrap(),
            )
            .unwrap();
        let updated_grant = access.authenticate(key.expose()).unwrap();
        assert!(
            services
                .call(
                    updated_grant,
                    "transmog_operation_status".into(),
                    json!({"instanceId":instance,"sessionId":session,"operationId":"stop"})
                )
                .await
                .is_err()
        );
        services.reconcile(&access).await.unwrap();
        assert!(services.attachments().is_empty());
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "Exercise one complete attachment lifecycle."
    )]
    async fn connect_follows_desktop_once_and_scopes_later_calls_to_the_attached_workspace() {
        let root = tempfile::tempdir().unwrap();
        let desktop = super::super::super::tests::isolated_proxy_desktop(root.path()).await;
        let access = AccessManager::open(None).unwrap();
        access.set_enabled(true).unwrap();
        let base = AgentApplication::new(
            desktop.application.clone(),
            access.clone(),
            root.path().to_path_buf(),
            Arc::new(DesktopProxy(desktop.clone())),
        )
        .unwrap();
        let services =
            WorkspaceSessions::new(desktop.clone(), root.path().to_path_buf(), base.clone());
        let second = desktop.named.create("Billing".into()).unwrap();
        desktop.named.bind("unnamed", "main").unwrap();
        desktop.named.focused("main");
        let (only_base, _) = access
            .create(
                serde_json::from_value(json!({
                    "name":"Base inspector","permissions":["inspect"],"scope":{"kind":"all"},
                    "workspaceIds":["unnamed"]
                }))
                .unwrap(),
            )
            .unwrap();
        let (both, _) = access
            .create(
                serde_json::from_value(json!({
                    "name":"Both workspaces",
                    "permissions":["inspect","collect","read-bodies","read-credentials"],
                    "scope":{"kind":"all"},"omitSensitiveValues":false,
                    "workspaceIds":["unnamed",second]
                }))
                .unwrap(),
            )
            .unwrap();
        let run = |grant: Grant, name: &str, input: Value| services.call(grant, name.into(), input);
        let initial = run(both.clone(), "transmog_connect", json!({}))
            .await
            .unwrap();
        assert_eq!(
            initial["workspaceContext"]["attached"]["workspaceId"],
            "unnamed"
        );
        let handle_a = initial["workspaceContext"]["attached"]["sessionId"].clone();
        let target_a = json!({"instanceId":base.instance_id(),"sessionId":handle_a});
        let evidence = json!({"sessionId":"main","records":[{"sessionId":"main"}]});
        let path = root.path().join("record.har");
        let har = json!({"log":{"version":"1.2","entries":[{
            "startedDateTime":"2026-01-01T00:00:00Z","time":1,
            "request":{"method":"GET","url":"https://example.test/record","headers":[]},
            "response":{"status":200,"headers":[],"content":{"mimeType":"application/json","text":evidence.to_string()}}
        }]}});
        std::fs::write(&path, serde_json::to_vec(&har).unwrap()).unwrap();
        desktop
            .application
            .import_trace(
                transmog_app::TraceImportRequest {
                    path,
                    operation_id: "record".into(),
                    password: None,
                    max_file_bytes: u64::MAX,
                },
                Arc::new(|_| {}),
            )
            .await
            .unwrap();
        let rows = desktop
            .application
            .query_sessions(transmog_app::SessionQueryInput::default())
            .unwrap();
        let extracted = run(
            both.clone(),
            "transmog_body_extract",
            json!({
                "instanceId":base.instance_id(),"sessionId":handle_a,"id":rows.sessions[0].id,
                "boundary":"client-response","pointers":[""]
            }),
        )
        .await
        .unwrap();
        assert_eq!(extracted["sessionId"], handle_a);
        assert_eq!(extracted["values"][0]["value"], evidence);
        let recording = run(both.clone(), "transmog_recording_start", target_a.clone())
            .await
            .unwrap();
        assert_eq!(recording["workspaceId"], "unnamed");
        assert_eq!(recording["recording"], true);
        desktop.named.bind(&second, "workspace-test").unwrap();
        desktop.named.focused("workspace-test");
        let limited = run(only_base.clone(), "transmog_connect", json!({}))
            .await
            .unwrap();
        assert!(limited["workspaceContext"]["attached"].is_null());
        assert!(limited["workspaceContext"]["activeWorkspaceId"].is_null());
        assert_eq!(limited["workspaceContext"]["availableCount"], 1);
        let denied = run(
            only_base.clone(),
            "transmog_connect",
            json!({"workspaceId":second}),
        )
        .await
        .unwrap_err();
        assert_eq!(denied.code, "workspace_unavailable");
        let selected = run(
            both.clone(),
            "transmog_connect",
            json!({"workspaceName":"Billing"}),
        )
        .await
        .unwrap();
        assert_eq!(
            selected["workspaceContext"]["attached"]["workspaceId"],
            second
        );
        assert_eq!(selected["workspaceContext"]["activeWorkspaceId"], second);
        assert_eq!(selected["recordingActive"], false);
        let original_status = run(
            both.clone(),
            "transmog_status",
            json!({"sessionId":handle_a}),
        )
        .await
        .unwrap();
        assert_eq!(original_status["recordingActive"], true);
        let old = run(both.clone(), "transmog_traffic_list", target_a.clone())
            .await
            .unwrap();
        assert_eq!(old["workspaceId"], "unnamed");
        assert_eq!(old["sessionId"], handle_a);
        let foreign = run(only_base, "transmog_traffic_list", target_a.clone())
            .await
            .unwrap_err();
        assert_eq!(foreign.code, "workspace_unavailable");
        run(both.clone(), "transmog_session_close", target_a.clone())
            .await
            .unwrap();
        assert!(run(both, "transmog_traffic_list", target_a).await.is_err());
        assert!(matches!(
            desktop.application.capture_status(),
            transmog_app::CaptureReadModel::Active { .. }
        ));
        desktop.application.stop_capture().await.unwrap();
    }
}
