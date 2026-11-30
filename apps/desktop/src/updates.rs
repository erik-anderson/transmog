//! Native update checks, verified staging, and session-scoped installation consent.

use std::{
    collections::BTreeMap,
    io::Read as _,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use tauri::{AppHandle, ipc::Channel};
use tauri_plugin_updater::{Update, UpdaterExt};
use transmog_app::{AppLifecycle, AppStatus, Application, ProxyRoutingMode};

use crate::update_policy::ReminderStore;

const MAX_INSTALLER_BYTES: u64 = 512 * 1024 * 1024;
const MAX_CA_CERTIFICATE_BYTES: u64 = 1024 * 1024;
const STABLE_UPDATE_FEED: &str =
    "https://github.com/erik-anderson/transmog/releases/latest/download/latest.json";
const CANARY_UPDATE_FEED: &str =
    "https://github.com/erik-anderson/transmog/releases/download/canary/latest.json";

fn update_feed(channel: &str) -> &'static str {
    if channel == "Canary" {
        CANARY_UPDATE_FEED
    } else {
        STABLE_UPDATE_FEED
    }
}

fn update_track(channel: &str) -> &'static str {
    if channel == "Canary" {
        "Canary"
    } else {
        "Stable"
    }
}

fn checking_message(channel: &str) -> String {
    format!("Checking for {} updates…", update_track(channel))
}

fn available_message(channel: &str) -> String {
    format!("A new {} update is available.", update_track(channel))
}

fn current_message(channel: &str) -> String {
    format!("You’re up to date with {} updates.", update_track(channel))
}

fn active_proxy(status: &AppStatus) -> Option<tauri::Url> {
    if status.lifecycle != AppLifecycle::Running
        || status.routing_mode != Some(ProxyRoutingMode::System)
    {
        return None;
    }
    let mut address: SocketAddr = status.listener.as_ref()?.parse().ok()?;
    if address.ip().is_unspecified() {
        address.set_ip(if address.is_ipv4() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        });
    }
    format!("http://{address}").parse().ok()
}

fn update_client(
    client: reqwest::ClientBuilder,
    application: &Application,
    ca_certificate_path: &Path,
) -> reqwest::ClientBuilder {
    let Some(proxy) = active_proxy(&application.status()) else {
        // Retain normal system proxy discovery while Transmog is stopped.
        return client;
    };
    let proxy =
        reqwest::Proxy::all(proxy.as_str()).expect("socket address produces a valid proxy URL");
    let client = client.no_proxy().proxy(proxy);
    // Trust only this app's public interception root in addition to system roots.
    // Manual client routing can decrypt HTTPS without installing that root in Windows.
    let certificate = (|| {
        let mut pem = Vec::new();
        std::fs::File::open(ca_certificate_path)
            .ok()?
            .take(MAX_CA_CERTIFICATE_BYTES + 1)
            .read_to_end(&mut pem)
            .ok()?;
        if pem.len() as u64 > MAX_CA_CERTIFICATE_BYTES {
            return None;
        }
        reqwest::Certificate::from_pem(&pem).ok()
    })();
    if let Some(certificate) = certificate {
        client.tls_certs_merge([certificate])
    } else {
        client
    }
}

fn update_checker<R: tauri::Runtime>(
    app: &AppHandle<R>,
    application: &Application,
    ca_certificate_path: &Path,
    endpoint: tauri::Url,
) -> Result<tauri_plugin_updater::Updater, String> {
    let application = application.clone();
    let ca_certificate_path = ca_certificate_path.to_owned();
    app.updater_builder()
        .target(if cfg!(target_arch = "aarch64") {
            "windows-aarch64-nsis"
        } else {
            "windows-x86_64-nsis"
        })
        .endpoints(vec![endpoint])
        .map_err(|_| "The update feed could not be configured.".to_owned())?
        .timeout(Duration::from_secs(20))
        // The updater retains this callback for downloads. Sample the live route
        // for each operation instead of retaining a listener from the last check.
        .configure_client(move |client| update_client(client, &application, &ca_certificate_path))
        .build()
        .map_err(|_| "The update checker could not initialize.".to_owned())
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateStatus {
    pub(crate) phase: &'static str,
    pub(crate) channel: String,
    pub(crate) current_version: String,
    pub(crate) version: Option<String>,
    pub(crate) notes: String,
    pub(crate) message: String,
    pub(crate) downloaded_bytes: u64,
    pub(crate) total_bytes: Option<u64>,
    pub(crate) scheduled: bool,
    pub(crate) suppressed: bool,
    pub(crate) remind_after_unix_ms: u64,
    pub(crate) last_checked_unix_ms: u64,
    pub(crate) automatic_checks_enabled: bool,
}

struct Inner {
    status: UpdateStatus,
    candidate: Option<Update>,
    staged: Option<Vec<u8>>,
    reminder: ReminderStore,
    close_channels: BTreeMap<String, Channel<()>>,
}

pub(crate) struct UpdateCoordinator {
    inner: Mutex<Inner>,
    operation: tokio::sync::Mutex<()>,
    cancelled: AtomicBool,
    cancel: tokio::sync::watch::Sender<u64>,
}

impl UpdateCoordinator {
    pub(crate) fn new(root: PathBuf) -> Self {
        let reminder = ReminderStore::load(root);
        let release: serde_json::Value =
            serde_json::from_str(include_str!("../../../release-version.json"))
                .expect("release metadata");
        Self {
            inner: Mutex::new(Inner {
                status: UpdateStatus {
                    phase: "idle",
                    current_version: release["version"]
                        .as_str()
                        .expect("product version")
                        .to_owned(),
                    channel: release["channel"].as_str().unwrap_or("Release").to_owned(),
                    remind_after_unix_ms: reminder.reminder.remind_after_unix_ms,
                    automatic_checks_enabled: reminder.reminder.automatic_checks_enabled,
                    ..UpdateStatus::default()
                },
                candidate: None,
                staged: None,
                reminder,
                close_channels: BTreeMap::new(),
            }),
            operation: tokio::sync::Mutex::new(()),
            cancelled: AtomicBool::new(false),
            cancel: tokio::sync::watch::channel(0).0,
        }
    }

    pub(crate) fn status(&self) -> UpdateStatus {
        self.inner.lock().unwrap().status.clone()
    }

    pub(crate) fn set_automatic_checks(&self, enabled: bool) -> Result<UpdateStatus, String> {
        let mut inner = self.inner.lock().unwrap();
        inner.reminder.set_automatic_checks(enabled)?;
        inner.status.automatic_checks_enabled = enabled;
        inner.status.remind_after_unix_ms = inner.reminder.reminder.remind_after_unix_ms;
        if enabled && inner.status.message == "Automatic update checking is off." {
            inner.status.suppressed = inner.status.remind_after_unix_ms > now_ms();
            inner.status.phase = if inner.candidate.is_some() {
                "available"
            } else {
                "idle"
            };
            let message = if inner.candidate.is_some() {
                available_message(&inner.status.channel)
            } else if inner.status.last_checked_unix_ms > 0 {
                current_message(&inner.status.channel)
            } else {
                "Updates have not been checked yet.".to_owned()
            };
            inner.status.message = message;
        }
        Ok(inner.status.clone())
    }
    pub(crate) fn watch_close(&self, label: &str, channel: Channel<()>) {
        self.inner
            .lock()
            .unwrap()
            .close_channels
            .insert(label.into(), channel);
    }

    pub(crate) fn forget_close(&self, label: &str) {
        self.inner.lock().unwrap().close_channels.remove(label);
    }

    /// The frontend resolves drafts before acknowledging a normal close with a staged update.
    pub(crate) fn request_scheduled_close(&self, label: &str) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.status.scheduled
            && inner.staged.is_some()
            && inner
                .close_channels
                .get(label)
                .is_some_and(|channel| channel.send(()).is_ok())
    }

    pub(crate) async fn check(
        &self,
        app: &AppHandle,
        application: &Application,
        ca_certificate_path: &Path,
        manual: bool,
    ) -> Result<UpdateStatus, String> {
        let _operation = self
            .operation
            .try_lock()
            .map_err(|_| "An update operation is already in progress.")?;
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.staged.is_some() {
                return Ok(inner.status.clone());
            }
            if !manual
                && !crate::update_policy::automatic_check_permitted(
                    inner.reminder.reminder,
                    cfg!(debug_assertions),
                    now_ms(),
                )
            {
                inner.status.suppressed = true;
                if !inner.status.automatic_checks_enabled {
                    "Automatic update checking is off.".clone_into(&mut inner.status.message);
                }
                return Ok(inner.status.clone());
            }
            inner.status.phase = "checking";
            inner.status.suppressed = false;
            inner.status.message = checking_message(&inner.status.channel);
        }
        let result = async {
            let release: serde_json::Value =
                serde_json::from_str(include_str!("../../../release-version.json"))
                    .expect("release metadata");
            // Canary builds use their own rolling feed; every other build follows
            // GitHub's stable Latest release feed.
            let endpoint = update_feed(release["channel"].as_str().unwrap_or("Release"));
            let updater = update_checker(
                app, application, ca_certificate_path,
                endpoint.parse().map_err(|_| "The update feed URL is invalid.".to_owned())?,
            )?;
            updater.check().await.map_err(|_| "The update check could not reach GitHub or read the release manifest. Try again later.".to_owned())
        }.await;
        let mut inner = self.inner.lock().unwrap();
        if !manual && !inner.reminder.reminder.automatic_checks_enabled {
            inner.status.phase = "idle";
            inner.status.suppressed = true;
            "Automatic update checking is off.".clone_into(&mut inner.status.message);
            return Ok(inner.status.clone());
        }
        match result {
            Ok(Some(mut update)) => {
                if !valid_download(&update.version, update.download_url.as_str()) {
                    inner.status.phase = "error";
                    "The release contains an unexpected Windows installer URL."
                        .clone_into(&mut inner.status.message);
                    return Err(inner.status.message.clone());
                }
                // Checking is bounded separately from an explicitly requested installer download.
                update.timeout = Some(Duration::from_mins(15));
                inner.status.last_checked_unix_ms = now_ms();
                inner.status.phase = "available";
                inner.status.version = Some(update.version.clone());
                inner.status.notes = update
                    .body
                    .as_deref()
                    .unwrap_or_default()
                    .chars()
                    .take(8_192)
                    .collect();
                inner.status.message = available_message(&inner.status.channel);
                inner.candidate = Some(update);
                Ok(inner.status.clone())
            }
            Ok(None) => {
                inner.status.last_checked_unix_ms = now_ms();
                inner.status.phase = "idle";
                inner.status.version = None;
                inner.status.notes.clear();
                inner.status.message = current_message(&inner.status.channel);
                inner.candidate = None;
                Ok(inner.status.clone())
            }
            Err(message) => {
                inner.status.phase = "error";
                inner.status.message = message;
                Err(inner.status.message.clone())
            }
        }
    }

    pub(crate) async fn stage(
        self: &Arc<Self>,
        after_session: bool,
        progress: Channel<UpdateStatus>,
    ) -> Result<UpdateStatus, String> {
        let _operation = self
            .operation
            .try_lock()
            .map_err(|_| "An update operation is already in progress.")?;
        let (update, mut cancellation) = {
            let mut inner = self.inner.lock().unwrap();
            if inner.staged.is_some() {
                inner.status.scheduled = after_session;
                inner.status.phase = "ready";
                (if after_session { "The verified update will install when you quit Transmog. It will not reopen the app." } else { "The verified update is ready to install." }).clone_into(&mut inner.status.message);
                return Ok(inner.status.clone());
            }
            let update = inner
                .candidate
                .clone()
                .ok_or("Check for an available update first.")?;
            self.cancelled.store(false, Ordering::Release);
            inner.status.phase = "downloading";
            "Downloading and verifying the installer…".clone_into(&mut inner.status.message);
            inner.status.downloaded_bytes = 0;
            inner.status.total_bytes = None;
            (update, self.cancel.subscribe())
        };
        let too_large = AtomicBool::new(false);
        let mut last_progress = Instant::now();
        let download = update.download(
            |chunk, total| {
                let mut inner = self.inner.lock().unwrap();
                inner.status.downloaded_bytes =
                    inner.status.downloaded_bytes.saturating_add(chunk as u64);
                inner.status.total_bytes = total;
                if inner.status.downloaded_bytes > MAX_INSTALLER_BYTES
                    || total.is_some_and(|size| size > MAX_INSTALLER_BYTES)
                {
                    too_large.store(true, Ordering::Release);
                    self.cancel
                        .send_modify(|generation| *generation = generation.wrapping_add(1));
                }
                if last_progress.elapsed() >= Duration::from_millis(150) {
                    let _ = progress.send(inner.status.clone());
                    last_progress = Instant::now();
                }
            },
            || {},
        );
        let result = tokio::select! {
            result = download => Some(result),
            _ = cancellation.changed() => None,
        };
        if too_large.load(Ordering::Acquire) {
            return Err(self.fail("The installer exceeds the permitted download size."));
        }
        let mut inner = self.inner.lock().unwrap();
        if self.cancelled.load(Ordering::Acquire) || result.is_none() {
            inner.status.phase = "available";
            inner.status.scheduled = false;
            "Update cancelled. You can update later.".clone_into(&mut inner.status.message);
            return Ok(inner.status.clone());
        }
        if let Ok(bytes) = result.expect("checked download result") {
            inner.staged = Some(bytes);
            inner.status.phase = "ready";
            inner.status.scheduled = after_session;
            (if after_session { "The verified update will install when you quit Transmog. It will not reopen the app." } else { "The verified update is ready to install." }).clone_into(&mut inner.status.message);
            Ok(inner.status.clone())
        } else {
            inner.status.phase = "error";
            "The installer could not be downloaded or its signature/version could not be verified. Try again.".clone_into(&mut inner.status.message);
            Err(inner.status.message.clone())
        }
    }

    pub(crate) fn cancel(&self) -> UpdateStatus {
        let mut inner = self.inner.lock().unwrap();
        if inner.status.phase == "installing" {
            return inner.status.clone();
        }
        self.cancelled.store(true, Ordering::Release);
        if inner.status.phase == "downloading" {
            self.cancel
                .send_modify(|generation| *generation = generation.wrapping_add(1));
        }
        inner.staged = None;
        inner.status.scheduled = false;
        inner.status.phase = if inner.candidate.is_some() {
            "available"
        } else {
            "idle"
        };
        "Update cancelled. You can update later.".clone_into(&mut inner.status.message);
        inner.status.clone()
    }

    pub(crate) fn remind(&self) -> Result<UpdateStatus, String> {
        let _operation = self
            .operation
            .try_lock()
            .map_err(|_| "Cancel the pending update first.")?;
        let mut inner = self.inner.lock().unwrap();
        if inner.staged.is_some() {
            return Err("Cancel the scheduled update before setting a reminder.".to_owned());
        }
        inner.status.remind_after_unix_ms = inner.reminder.snooze(now_ms())?;
        inner.status.automatic_checks_enabled = inner.reminder.reminder.automatic_checks_enabled;
        inner.status.suppressed = true;
        "Automatic update prompts are paused for 30 days.".clone_into(&mut inner.status.message);
        Ok(inner.status.clone())
    }

    pub(crate) fn ensure_ready(&self) -> Result<(), String> {
        let mut inner = self.inner.lock().unwrap();
        if inner.staged.is_none() {
            return Err("Download and verify an update before installing it.".to_owned());
        }
        inner.status.phase = "installing";
        Ok(())
    }

    /// Releases an installation reservation when the workbench stays open.
    pub(crate) fn keep_staged(&self) {
        self.inner.lock().unwrap().status.phase = "ready";
    }

    /// Called only after asynchronous capture/proxy/host cleanup has succeeded.
    pub(crate) fn install(&self, reopen: bool) -> Result<(), String> {
        let mut inner = self.inner.lock().unwrap();
        let update = inner
            .candidate
            .as_ref()
            .ok_or("No update is available.")?
            .clone()
            .restart_after_install(reopen);
        inner.status.phase = "installing";
        let bytes = inner
            .staged
            .as_ref()
            .ok_or("No verified installer is ready.")?;
        update.install(bytes).map_err(|_| {
            "The installer could not start. Transmog remains open; try again.".to_owned()
        })
    }

    pub(crate) fn fail(&self, message: &str) -> String {
        let mut inner = self.inner.lock().unwrap();
        inner.status.phase = if inner.staged.is_some() {
            "ready"
        } else {
            "error"
        };
        message.clone_into(&mut inner.status.message);
        message.to_owned()
    }
}

fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

fn valid_download(version: &str, url: &str) -> bool {
    semver::Version::parse(version).is_ok_and(|version| {
        if !version.pre.is_empty() || !version.build.is_empty() { return false; }
        let architecture = if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" };
        url == format!("https://github.com/erik-anderson/transmog/releases/download/v{version}/Transmog_{version}_{architecture}-setup.exe")
    })
}

/// Read-only release qualification mode; no `WebView`, proxy, host, or installer is started.
pub(crate) fn artifact_verification_exit_code() -> Option<i32> {
    let arguments = std::env::args_os().skip(1).collect::<Vec<_>>();
    if arguments
        .first()
        .is_none_or(|argument| argument != "--verify-update-artifact")
    {
        return None;
    }
    let result = (|| {
        if arguments.len() != 4 {
            return Err("Expected installer, signature, and version.".to_owned());
        }
        let mut bytes = Vec::new();
        std::fs::File::open(&arguments[1])
            .map_err(|_| "Installer unavailable.")?
            .take(MAX_INSTALLER_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "Installer unreadable.")?;
        if bytes.len() as u64 > MAX_INSTALLER_BYTES {
            return Err("Installer too large.".to_owned());
        }
        let mut signature = String::new();
        std::fs::File::open(&arguments[2])
            .map_err(|_| "Signature unavailable.")?
            .take(8_193)
            .read_to_string(&mut signature)
            .map_err(|_| "Signature unreadable.")?;
        if signature.len() > 8_192 {
            return Err("Signature too large.".to_owned());
        }
        let config: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json"))
            .map_err(|_| "Updater configuration unavailable.")?;
        let public_key = config["plugins"]["updater"]["pubkey"]
            .as_str()
            .ok_or("Updater public key unavailable.")?;
        crate::update_policy::verify_artifact(
            &bytes,
            &signature,
            public_key,
            &arguments[3].to_string_lossy(),
        )
    })();
    if let Err(message) = &result {
        eprintln!("{message}");
    }
    Some(if result.is_ok() { 0 } else { 2 })
}

#[cfg(test)]
#[path = "update_traffic_tests.rs"]
mod traffic_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduled_close_only_notifies_the_registered_closing_workbench() {
        use std::sync::mpsc;

        let root = tempfile::tempdir().unwrap();
        let coordinator = UpdateCoordinator::new(root.path().to_owned());
        {
            let mut inner = coordinator.inner.lock().unwrap();
            inner.status.scheduled = true;
            inner.staged = Some(vec![1]);
        }
        let (sent, received) = mpsc::channel();
        for label in ["main", "other"] {
            let sent = sent.clone();
            coordinator.watch_close(
                label,
                tauri::ipc::Channel::new(move |_| {
                    sent.send(label).unwrap();
                    Ok(())
                }),
            );
        }
        assert!(coordinator.request_scheduled_close("main"));
        assert_eq!(received.try_recv().unwrap(), "main");
        coordinator.forget_close("main");
        assert!(!coordinator.request_scheduled_close("main"));
        assert!(coordinator.request_scheduled_close("other"));
        assert_eq!(received.try_recv().unwrap(), "other");
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn installed_channel_selects_the_matching_update_track() {
        assert_eq!(update_feed("Canary"), CANARY_UPDATE_FEED);
        assert_eq!(update_feed("Release"), STABLE_UPDATE_FEED);
        assert_eq!(update_feed("unknown"), STABLE_UPDATE_FEED);
        assert_eq!(checking_message("Canary"), "Checking for Canary updates…");
        assert_eq!(
            available_message("Canary"),
            "A new Canary update is available."
        );
        assert_eq!(
            current_message("Canary"),
            "You’re up to date with Canary updates."
        );
        assert_eq!(checking_message("Release"), "Checking for Stable updates…");
        assert_eq!(
            available_message("Release"),
            "A new Stable update is available."
        );
        assert_eq!(
            current_message("Release"),
            "You’re up to date with Stable updates."
        );
    }

    #[test]
    fn reenabling_after_a_suppressed_check_restores_accurate_status() {
        let root = tempfile::tempdir().unwrap();
        let coordinator = UpdateCoordinator::new(root.path().to_owned());
        coordinator.set_automatic_checks(false).unwrap();
        {
            let mut inner = coordinator.inner.lock().unwrap();
            inner.status.channel = "Release".into();
            inner.status.message = "Automatic update checking is off.".into();
            inner.status.suppressed = true;
        }
        let status = coordinator.set_automatic_checks(true).unwrap();
        assert!(status.automatic_checks_enabled);
        assert!(!status.suppressed);
        assert_eq!(status.message, "Updates have not been checked yet.");
        assert_eq!(status.last_checked_unix_ms, 0);
        {
            let mut inner = coordinator.inner.lock().unwrap();
            inner.status.message = "Automatic update checking is off.".into();
            inner.status.last_checked_unix_ms = 1;
        }
        assert_eq!(
            coordinator.set_automatic_checks(true).unwrap().message,
            "You’re up to date with Stable updates."
        );
    }

    #[test]
    fn installers_are_bound_to_the_repository_tag_version_and_architecture() {
        let url = if cfg!(target_arch = "aarch64") {
            "https://github.com/erik-anderson/transmog/releases/download/v1.2.3/Transmog_1.2.3_arm64-setup.exe"
        } else {
            "https://github.com/erik-anderson/transmog/releases/download/v1.2.3/Transmog_1.2.3_x64-setup.exe"
        };
        let other_architecture = if cfg!(target_arch = "aarch64") {
            url.replace("_arm64-setup", "_x64-setup")
        } else {
            url.replace("_x64-setup", "_arm64-setup")
        };
        assert!(!valid_download("1.2.3", &other_architecture));
        assert!(valid_download("1.2.3", url));
        assert!(!valid_download("1.2.4", url));
        assert!(!valid_download(
            "1.2.3",
            &url.replace("github.com", "github.com.example.test")
        ));
        assert!(!valid_download("1.2.3", &url.replace("https:", "http:")));
        assert!(!valid_download(
            "1.2.3",
            &url.replace("transmog/releases", "other/releases")
        ));
    }

    #[test]
    fn cancellation_never_leaves_installation_consent() {
        let root = tempfile::tempdir().unwrap();
        let coordinator = UpdateCoordinator::new(root.path().to_owned());
        coordinator.inner.lock().unwrap().status.scheduled = true;
        assert!(!coordinator.cancel().scheduled);
        assert!(coordinator.ensure_ready().is_err());
    }

    #[test]
    fn canceling_workbench_close_keeps_the_verified_update_ready() {
        let root = tempfile::tempdir().unwrap();
        let coordinator = UpdateCoordinator::new(root.path().to_owned());
        {
            let mut inner = coordinator.inner.lock().unwrap();
            inner.status.phase = "ready";
            inner.status.message = "The update is ready.".into();
            inner.staged = Some(vec![1, 2, 3]);
        }
        coordinator.ensure_ready().unwrap();
        assert_eq!(coordinator.status().phase, "installing");
        coordinator.keep_staged();
        let status = coordinator.status();
        assert_eq!(status.phase, "ready");
        assert_eq!(status.message, "The update is ready.");
        assert_eq!(
            coordinator.inner.lock().unwrap().staged,
            Some(vec![1, 2, 3])
        );
        coordinator.ensure_ready().unwrap();
    }
}
