#[cfg(target_os = "macos")]
use crate::cluster::MacOsDynamicStoreWatcher;
use crate::{
    admission::{AdmissionSnapshot, AdmissionState, DrainError},
    canary::{CanaryExecutor, CanaryPolicy, CanaryReason},
    cluster::{
        AdminAction, AdminController, AdminExecutor, AdminFuture, ChildDiagnostics,
        ChildrenDiagnostics, ClusterHandle, ControlMode, ControlRole, ControlSessionDiagnostics,
        DistributedControlPhase, FingerprintProfile, LeaseDiagnostics, ModeRuntime,
        OperationPolicy, OperatorReconcileOutcome, PERSISTENT_STATE_SCHEMA_VERSION,
        PeerDiagnostics, PersistentChild, PersistentClusterState, PersistentMode,
        PersistentOperationPhase, PersistentProxyTarget, PolicyStart, PolicyStartError,
        ProcessControlError, ProductionClusterRuntime, RestartDecision, StandaloneManifest,
        StandaloneSupervisor, StateStore, StateStoreError, build_standalone_command,
        detect_cluster_role, fingerprint_file, platform_process_controller, reconcile_restart,
        required_port_available, spawn_network_event_monitor,
    },
    config::{ModeAwareConfig, Quantization, RecoveryConfig, Residency, SpeculativeSupport},
    diagnostics::{DiagnosticSnapshot, DiagnosticSnapshotStore},
    metrics::{MetricSnapshot, Metrics},
    notify::{DesktopNotificationService, NotifyPlatform, build_notifier},
    proxy::{
        ModeAwareProxyOptions, ModeAwareProxyState, PeerProxyToken, mode_aware_proxy_handler,
        peer_ingress_handler,
    },
    recovery::{
        RECOVERY_HISTORY_LIMIT, RECOVERY_WINDOW_MILLIS, RecoveryDetector, RecoveryDetectorPolicy,
        RecoveryFailureReason, RecoveryGate, RecoveryJob, RecoveryObservation, RecoveryPhase,
        RecoveryPolicy, RecoveryReason, RecoveryRequest, RecoveryService, RecoveryStart,
        RecoveryTrigger,
    },
    target::{LocalRole, ProxyTarget, StableMode, UnavailableReason},
};

use anyhow::Context;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, Response, StatusCode, header::CONTENT_TYPE},
    routing::{any, get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{Arc, RwLock},
};
use tracing::info;

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub public_listen: SocketAddr,
    pub admin_listen: SocketAddr,
    pub node_id: String,
    pub cluster_enabled: bool,
    pub interface: String,
    pub standalone_profile_id: String,
    pub standalone_quantization: Quantization,
    pub standalone_speculative_support: SpeculativeSupport,
    pub standalone_residency: Residency,
}

pub struct AppState {
    pub config: Arc<AppConfig>,
    pub proxy: Arc<ModeAwareProxyState>,
    pub metrics: Arc<Metrics>,
    /// DS4 Manager の job journal（M10 / C04）。manager API が観測する。M10。
    pub jobs: std::sync::Mutex<crate::manager::jobs::JobJournal>,
    cluster: RwLock<Option<ClusterHandle>>,
    admin: RwLock<Option<AdminController>>,
    production: RwLock<Option<ProductionClusterRuntime>>,
    supervisor: RwLock<Option<Arc<StandaloneSupervisor>>>,
    notification_service: RwLock<Option<Arc<std::sync::Mutex<DesktopNotificationService>>>>,
    recovery: RecoveryService,
    recovery_config: RecoveryConfig,
    graceful_restart_in_progress: std::sync::atomic::AtomicBool,
    /// Signal a graceful restart to the server loop after the HTTP response has been sent.
    /// The server loop then performs the same cleanup as SIGTERM instead of calling
    /// `std::process::exit` from an HTTP task.
    restart_requested: Arc<tokio::sync::Notify>,
    cleanup_retry_requested: tokio::sync::Notify,
    shutdown_phase: std::sync::atomic::AtomicU8,
    server_shutting_down: std::sync::atomic::AtomicBool,
    shutdown_phase_lock: std::sync::Mutex<()>,
    shutdown_gate: tokio::sync::RwLock<()>,
    /// Default in-flight drain timeout for `/admin/restart` when the request
    /// omits `drain_timeout_ms` (C-04a). Taken from the cluster stop timeout.
    default_drain_timeout: std::time::Duration,
}

impl AppState {
    pub fn from_config(config: ModeAwareConfig) -> anyhow::Result<Arc<Self>> {
        let recovery_config = config.recovery.clone();
        let metrics = Arc::new(Metrics::default());
        let local_address = SocketAddr::new(config.ds4.http_host, config.ds4.http_port);
        let coordinator_address = SocketAddr::new(
            config.cluster.coordinator_address,
            config.cluster.peer_ingress_port,
        );
        let local_upstream = url::Url::parse(&format!("http://{local_address}"))?;
        let coordinator_upstream = url::Url::parse(&format!("http://{coordinator_address}"))?;
        let proxy = Arc::new(ModeAwareProxyState::new(
            local_upstream,
            coordinator_upstream,
            ModeAwareProxyOptions {
                max_in_flight: config.proxy.max_in_flight,
                request_body_limit_bytes: config.proxy.request_body_limit_bytes,
                response_header_timeout: config.proxy.timeouts.response_headers,
                first_body_byte_timeout: config.proxy.timeouts.first_body_byte,
                stream_idle_timeout: config.proxy.timeouts.stream_idle,
                connect_timeout: config.proxy.timeouts.connect,
            },
        )?);
        proxy.configure_metrics(metrics.clone());
        if config.cluster.enabled {
            let token = std::fs::read(&config.cluster.security.peer_proxy_token_file)?;
            proxy.configure_peer_proxy(
                PeerProxyToken::new(token)
                    .map_err(|_| anyhow::anyhow!("peer proxy token must contain 32 bytes"))?,
                config.cluster.worker_address,
            );
        }

        // Cluster lifecycle/supervisor接続前のP1 baseline。P2で実DS4 readinessに置換する。
        if !config.cluster.enabled {
            proxy.set_target(ProxyTarget::LocalStandalone, true);
            proxy.admission().start_serving();
        }

        Ok(Arc::new(Self {
            config: Arc::new(AppConfig {
                public_listen: config.proxy.public_listen,
                admin_listen: config.proxy.admin_listen,
                node_id: config.cluster.node_id,
                cluster_enabled: config.cluster.enabled,
                interface: config.cluster.interface,
                standalone_profile_id: config.ds4.standalone.profile_id,
                standalone_quantization: config.ds4.standalone.quantization,
                standalone_speculative_support: if config.ds4.dspark.enabled {
                    SpeculativeSupport::Dspark
                } else {
                    SpeculativeSupport::None
                },
                standalone_residency: config.ds4.standalone.residency,
            }),
            proxy,
            metrics,
            jobs: std::sync::Mutex::new(crate::manager::jobs::JobJournal::new()),
            cluster: RwLock::new(None),
            admin: RwLock::new(None),
            production: RwLock::new(None),
            supervisor: RwLock::new(None),
            notification_service: RwLock::new(None),
            recovery: RecoveryService::with_policy(RecoveryPolicy {
                history_limit: RECOVERY_HISTORY_LIMIT,
                cooldown: duration_millis(recovery_config.cooldown),
                window: RECOVERY_WINDOW_MILLIS,
                max_attempts: recovery_config.max_attempts_12h,
            }),
            recovery_config,
            graceful_restart_in_progress: std::sync::atomic::AtomicBool::new(false),
            restart_requested: Arc::new(tokio::sync::Notify::new()),
            cleanup_retry_requested: tokio::sync::Notify::new(),
            shutdown_phase: std::sync::atomic::AtomicU8::new(0),
            server_shutting_down: std::sync::atomic::AtomicBool::new(false),
            shutdown_phase_lock: std::sync::Mutex::new(()),
            shutdown_gate: tokio::sync::RwLock::new(()),
            default_drain_timeout: config.cluster.timeouts.stop,
        }))
    }

    fn attach_cluster(&self, cluster: ClusterHandle) {
        *self
            .cluster
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(cluster);
    }

    fn cluster_snapshot(&self) -> Option<crate::cluster::ClusterSnapshot> {
        self.cluster
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(ClusterHandle::snapshot)
    }

    fn attach_production(&self, production: ProductionClusterRuntime) {
        *self
            .production
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(production);
    }

    async fn production_diagnostics(&self) -> Option<crate::cluster::ProductionDiagnostics> {
        let production = self
            .production
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        match production {
            Some(production) => Some(production.diagnostics().await),
            None => None,
        }
    }

    fn production_runtime(&self) -> Option<ProductionClusterRuntime> {
        self.production
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Capture a redaction-safe diagnostic snapshot without changing cluster,
    /// admission, or child state. Recovery orchestration owns the decision to
    /// persist this snapshot before any mutation.
    pub(crate) async fn diagnostic_snapshot(
        &self,
        recovery_id: uuid::Uuid,
    ) -> anyhow::Result<DiagnosticSnapshot> {
        Ok(DiagnosticSnapshot::from_runtime(
            recovery_id,
            crate::diagnostics::now_millis()?,
            &self.config.node_id,
            &self.config.interface,
            self.cluster_snapshot(),
            self.proxy.target_snapshot(),
            self.proxy.admission().snapshot(),
            self.production_diagnostics().await.as_ref(),
            self.metrics.diagnostic_snapshot(),
        ))
    }

    /// Persist a diagnostic snapshot through the user-scoped private store.
    /// H-06 recovery orchestration will call this before admission mutation.
    #[allow(dead_code)]
    pub(crate) async fn write_diagnostic_snapshot(
        &self,
        recovery_id: uuid::Uuid,
    ) -> anyhow::Result<std::path::PathBuf> {
        let snapshot = self.diagnostic_snapshot(recovery_id).await?;
        self.write_diagnostic_snapshot_to(&DiagnosticSnapshotStore::for_current_user()?, &snapshot)
            .await
    }

    pub(crate) async fn write_diagnostic_snapshot_to(
        &self,
        store: &DiagnosticSnapshotStore,
        snapshot: &DiagnosticSnapshot,
    ) -> anyhow::Result<std::path::PathBuf> {
        store.write(snapshot)
    }

    fn attach_admin(&self, admin: AdminController) {
        *self
            .admin
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(admin);
    }

    fn admin_controller(&self) -> Option<AdminController> {
        self.admin
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn attach_supervisor(&self, supervisor: Arc<StandaloneSupervisor>) {
        *self
            .supervisor
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(supervisor);
    }

    fn attach_notification_service(
        &self,
        service: Arc<std::sync::Mutex<DesktopNotificationService>>,
    ) {
        *self
            .notification_service
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(service);
    }

    fn notification_service(&self) -> Option<Arc<std::sync::Mutex<DesktopNotificationService>>> {
        self.notification_service
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn supervisor(&self) -> Option<Arc<StandaloneSupervisor>> {
        self.supervisor
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Try to claim the single in-flight graceful restart slot. Returns `true`
    /// when this caller is the first to claim it (C-04a duplicate guard).
    fn try_claim_graceful_restart(&self) -> bool {
        !self
            .graceful_restart_in_progress
            .swap(true, std::sync::atomic::Ordering::SeqCst)
    }

    /// Release the graceful restart slot. The process usually exits right after
    /// a successful restart, but a drain-timeout or identity-mismatch failure
    /// must release it so an operator can retry (C-04b).
    fn release_graceful_restart(&self) {
        self.graceful_restart_in_progress
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    fn set_manual_shutdown_phase(&self, phase: u8) {
        let _lock = self
            .shutdown_phase_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !self
            .server_shutting_down
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.shutdown_phase
                .store(phase, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn begin_server_shutdown(&self) {
        let _lock = self
            .shutdown_phase_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.server_shutting_down
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.mark_shutdown_draining();
    }

    fn mark_shutdown_draining(&self) {
        let order = std::sync::atomic::Ordering::SeqCst;
        let mut phase = self.shutdown_phase.load(order);
        while phase == 0 || phase == 3 {
            match self
                .shutdown_phase
                .compare_exchange_weak(phase, 1, order, order)
            {
                Ok(_) => break,
                Err(actual) => phase = actual,
            }
        }
    }

    fn request_graceful_restart(&self) {
        let _lock = self
            .shutdown_phase_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self
            .server_shutting_down
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            if self
                .shutdown_phase
                .compare_exchange(
                    3,
                    1,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                )
                .is_ok()
            {
                self.cleanup_retry_requested.notify_one();
            }
            return;
        }
        self.proxy.interrupt_in_flight();
        self.mark_shutdown_draining();
        self.restart_requested.notify_one();
    }
}

struct RuntimeAdminExecutor {
    runtime: Arc<ModeRuntime>,
    proxy: Arc<ModeAwareProxyState>,
    supervisor: Arc<StandaloneSupervisor>,
    standalone_model: PathBuf,
    distributed_model: PathBuf,
    production: Option<ProductionClusterRuntime>,
    interface: String,
    coordinator_address: IpAddr,
    worker_address: IpAddr,
    restart_requested: Arc<tokio::sync::Notify>,
}

impl AdminExecutor for RuntimeAdminExecutor {
    fn execute(&self, action: AdminAction) -> AdminFuture {
        let runtime = self.runtime.clone();
        let proxy = self.proxy.clone();
        let supervisor = self.supervisor.clone();
        let standalone_model = self.standalone_model.clone();
        let distributed_model = self.distributed_model.clone();
        let production = self.production.clone();
        let interface = self.interface.clone();
        let coordinator_address = self.coordinator_address;
        let worker_address = self.worker_address;
        let restart_requested = self.restart_requested.clone();
        Box::pin(async move {
            match action {
                AdminAction::Reconcile => {
                    // B-03: route through the coordinator runtime so the promotion tracker reset
                    // and the OperatorReconcile state event are one atomic operation, instead of
                    // applying the event directly to the state machine. Worker / role-unknown /
                    // non-manual states are reported explicitly in the response.
                    let note = if let Some(production) = &production {
                        match production.operator_reconcile().await? {
                            OperatorReconcileOutcome::Coordinator { manual_cleared } => {
                                if manual_cleared {
                                    "coordinator promotion tracker reset; manual intervention cleared"
                                } else {
                                    "coordinator promotion tracker reset"
                                }
                            }
                            OperatorReconcileOutcome::NotCoordinator { manual_cleared } => {
                                if manual_cleared {
                                    "no coordinator promotion tracker; local manual state cleared"
                                } else {
                                    "no coordinator promotion tracker on this node"
                                }
                            }
                        }
                    } else {
                        "cluster disabled; no coordinator promotion tracker"
                    };
                    let snapshot = if let Some(production) = &production {
                        production.reconcile().await?
                    } else {
                        runtime.reconcile_local().await?
                    };
                    let mut value = snapshot_json(snapshot);
                    value["reconcile"] = json!(note);
                    Ok(value)
                }
                AdminAction::Restart => {
                    let new_role =
                        detect_cluster_role(&interface, coordinator_address, worker_address)?;
                    let current_role = production
                        .as_ref()
                        .map(ProductionClusterRuntime::role)
                        .unwrap_or(LocalRole::Unknown);
                    if new_role != current_role {
                        tracing::warn!(from = ?current_role, to = ?new_role, "cluster role changed on restart; restarting process to apply new role");
                        proxy.interrupt_in_flight();
                        spawn_process_restart(restart_requested);
                        return Ok(json!({
                            "restart": "process",
                            "role": new_role.name(),
                            "reason": "role-change",
                        }));
                    }
                    anyhow::ensure!(
                        runtime.snapshot().stable_mode == StableMode::SoloStandalone,
                        "restart of a distributed profile requires its active lifecycle owner"
                    );
                    crate::cluster::LocalStandaloneLifecycle::stop(supervisor.as_ref()).await?;
                    let snapshot = runtime.reconcile_local().await?;
                    Ok(snapshot_json(snapshot))
                }
                AdminAction::Fingerprint { profile } => {
                    let path = match profile {
                        FingerprintProfile::Standalone => standalone_model,
                        FingerprintProfile::Distributed => distributed_model,
                    };
                    let fingerprint = fingerprint_file(&path).await?;
                    Ok(serde_json::to_value(fingerprint)?)
                }
                AdminAction::Pair => Ok(snapshot_json(
                    production
                        .context("cluster runtime is disabled")?
                        .pair()
                        .await?,
                )),
                AdminAction::Promote => Ok(snapshot_json(
                    production
                        .context("cluster runtime is disabled")?
                        .promote()
                        .await?,
                )),
                AdminAction::Demote { .. } => Ok(snapshot_json(
                    production
                        .context("cluster runtime is disabled")?
                        .demote()
                        .await?,
                )),
                AdminAction::SetPolicy {
                    desired,
                    expected_generation,
                    request_id,
                } => {
                    let Some(production) = production else {
                        return Ok(serde_json::json!({
                            "desired": desired,
                            "applied": "automatic",
                            "nodes": [],
                            "error": "cluster runtime is disabled",
                        }));
                    };
                    production
                        .apply_policy_transaction(desired, expected_generation, request_id)
                        .await
                }
            }
        })
    }
}

fn spawn_process_restart(restart_requested: Arc<tokio::sync::Notify>) {
    // Allow the admin response to be sent before the server loop drains and stops children.
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        restart_requested.notify_one();
    });
}

fn spawn_graceful_server_restart(state: Arc<AppState>) {
    // HTTP 202 を返す猶予を確保した後、server loop に cleanup-aware restart を通知する。
    // process exit は run_servers の production/standalone cleanup を飛ばすため、ここでは
    // 直接呼ばない。
    tokio::task::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        state.request_graceful_restart();
    });
}

/// macOS のネットワーク変更（Thunderbolt bridge0 の IPv4 付与・除去）を監視し、
/// role が初期値から変化したらプロセス全体を再起動する。起動時に一度だけ判定される
/// role を、ケーブル抜き差し後も LaunchAgent 再起動を介して更新するための配線。
#[cfg(target_os = "macos")]
fn spawn_role_change_monitor(
    config: &ModeAwareConfig,
    initial_role: LocalRole,
    restart_requested: Arc<tokio::sync::Notify>,
    proxy: Arc<ModeAwareProxyState>,
) -> (
    Option<tokio::task::JoinHandle<()>>,
    Option<MacOsDynamicStoreWatcher>,
) {
    let (rescans, mut rescan_receiver) = tokio::sync::mpsc::channel(16);
    let (handle, monitor_task) = match spawn_network_event_monitor(
        0,
        config.cluster.discovery.event_debounce,
        config.cluster.discovery.reconcile_interval,
        64,
        rescans,
    ) {
        Ok(pair) => pair,
        Err(error) => {
            tracing::warn!(error = %error, "network event monitor unavailable");
            return (None, None);
        }
    };
    let watcher = match MacOsDynamicStoreWatcher::start(&config.cluster.interface, handle) {
        Ok(watcher) => watcher,
        Err(error) => {
            tracing::warn!(error = %error, "dynamic store watcher unavailable");
            return (Some(monitor_task), None);
        }
    };
    let interface = config.cluster.interface.clone();
    let coordinator = config.cluster.coordinator_address;
    let worker = config.cluster.worker_address;
    let task = tokio::spawn(async move {
        while let Some(request) = rescan_receiver.recv().await {
            match detect_cluster_role(&interface, coordinator, worker) {
                Ok(new_role) if new_role != initial_role => {
                    tracing::warn!(
                        from = ?initial_role,
                        to = ?new_role,
                        reason = ?request.reason,
                        "cluster role changed; restarting process to apply new role"
                    );
                    proxy.interrupt_in_flight();
                    spawn_process_restart(restart_requested);
                    return;
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(error = %error, "cluster role re-detection failed");
                }
            }
        }
    });
    (Some(task), Some(watcher))
}

#[cfg(not(target_os = "macos"))]
fn spawn_role_change_monitor(
    _config: &ModeAwareConfig,
    _initial_role: LocalRole,
    _restart_requested: Arc<tokio::sync::Notify>,
    _proxy: Arc<ModeAwareProxyState>,
) -> (Option<tokio::task::JoinHandle<()>>, Option<()>) {
    (None, None)
}

fn snapshot_json(snapshot: crate::cluster::ClusterSnapshot) -> Value {
    json!({
        "generation": snapshot.generation,
        "role": snapshot.role.name(),
        "mode": snapshot.stable_mode.name(),
        "state": snapshot.state.name(),
        "target": target_name(snapshot.target),
    })
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ServeOptions {
    pub decline_startup_cleanup: bool,
    /// Exercise clustering only: never start/stop/restart a real ds4-server process, never
    /// touch startup cleanup, restart reconcile, or the persistent state store.
    pub dry_run: bool,
}

pub async fn serve(config: ModeAwareConfig) -> anyhow::Result<()> {
    serve_with_options(config, ServeOptions::default()).await
}

pub async fn serve_with_options(
    config: ModeAwareConfig,
    options: ServeOptions,
) -> anyhow::Result<()> {
    let dry_run = options.dry_run;
    // dry-run は standalone child を起動しないため、DSpark バインド検証（実 model の
    // fingerprint を読む）はスキップする。control plane の HMAC に必要な secret /
    // manifest の読み込みは BootInputs 側で引き続き行う。
    if !dry_run {
        validate_dspark_binding(&config).await?;
    }
    let boot = BootInputs::load(&config, dry_run).await?;
    // dry-run は実プロセスに一切触れない: startup cleanup と restart reconcile をスキップし、
    // 実 StateStore の読み書きもしない。クラスタリング本体（state machine / control plane /
    // discovery / pairing / promotion / demotion / recovery）は production と同一の経路を動かす。
    if dry_run {
        tracing::info!(
            "dry-run: skipping startup cleanup, restart reconcile, and state persistence"
        );
    } else {
        let standalone_executable = build_standalone_command(&config.ds4)?.executable;
        match crate::startup_cleanup::cleanup_startup_processes(
            std::process::id(),
            &standalone_executable,
            &platform_process_controller(),
            config.cluster.timeouts.stop,
            crate::startup_cleanup::StartupCleanupOptions {
                decline: options.decline_startup_cleanup,
                auto_restart: config.startup_cleanup.auto_restart,
                notifications_enabled: config.notifications.enabled,
                notification_sound: config.notifications.sound,
            },
        )
        .await?
        {
            crate::startup_cleanup::StartupCleanupOutcome::NoCandidates
            | crate::startup_cleanup::StartupCleanupOutcome::Approved { .. } => {}
            crate::startup_cleanup::StartupCleanupOutcome::Declined { count } => {
                anyhow::bail!(
                    "startup cleanup was declined for {count} existing siderostat/ds4 process(es); refusing to start"
                );
            }
        }
    }
    let state_store = if dry_run {
        None
    } else {
        Some(Arc::new(StateStore::acquire(&config.cluster.state_path)?))
    };
    let persisted = match &state_store {
        Some(store) => load_persisted_state(store)?,
        None => None,
    };
    let local_address = SocketAddr::new(config.ds4.http_host, config.ds4.http_port);
    let restart = if dry_run {
        // dry-run は過去の永続状態を無視し、常に solo から開始する。
        RestartDecision::StartSolo {
            baseline_generation: 0,
        }
    } else {
        reconcile_restart(
            persisted.as_ref(),
            &platform_process_controller(),
            config.cluster.timeouts.stop,
            config.ds4.allow_sigkill,
            || required_port_available(local_address),
        )
        .await?
    };
    let state = AppState::from_config(config.clone())?;
    state.proxy.admission().block();
    state.proxy.set_target(
        ProxyTarget::Unavailable {
            reason: UnavailableReason::Transition,
        },
        false,
    );
    let supervisor = build_standalone_supervisor(&config, &state, dry_run)?;
    // C-04a: graceful restart の fallback owner として supervisor への参照を保持する。
    // cluster 有効時は ProductionClusterRuntime が優先され、distributed child を所有する。
    state.attach_supervisor(supervisor.clone());
    let role = boot.role;
    let runtime = spawn_runtime(&config, role, &state, &supervisor, restart).await?;
    let control_session_generation = persisted
        .as_ref()
        .map(|persisted| persisted.control_session_generation);
    let production = attach_control_plane(
        &config,
        boot,
        &state,
        &runtime,
        &supervisor,
        control_session_generation,
        dry_run,
    )?;
    if let (Some(production), Some(persisted)) = (production.as_ref(), persisted.as_ref()) {
        let pending = persisted
            .pending_operation
            .as_ref()
            .is_some_and(|operation| operation.phase != PersistentOperationPhase::Applied);
        production.restore_policy(
            persisted.operator_policy,
            persisted.applied_policy,
            persisted.policy_epoch,
            pending,
        );
    }
    if let (Some(production), Some(store)) = (production.as_ref(), state_store.as_ref()) {
        production.attach_policy_store(store.clone());
    }
    let notifier = build_notifier(
        config.notifications.enabled,
        config.notifications.sound,
        NotifyPlatform::detect(),
    );
    let notification_service =
        DesktopNotificationService::with_metrics(notifier, state.metrics.clone());
    if config.notifications.enabled {
        notification_service.log_session_status().await;
    }
    let notification_service = Arc::new(std::sync::Mutex::new(notification_service));
    state.attach_notification_service(notification_service.clone());
    let transition_monitor = spawn_transition_monitor(
        &state,
        state_store.clone(),
        &runtime,
        &supervisor,
        production.as_ref(),
        &config.ds4.standalone.profile_id,
    );
    if let Some(store) = &state_store {
        persist_runtime_state(
            store,
            &runtime,
            &supervisor,
            production.as_ref(),
            &config.ds4.standalone.profile_id,
        )
        .await?;
    }
    let desktop_notifier = spawn_desktop_notifier(&runtime, notification_service.clone());
    let local_monitor = spawn_local_monitor(
        &state,
        state_store.clone(),
        &runtime,
        &supervisor,
        &config.ds4.standalone.profile_id,
        notification_service.clone(),
    );
    // ネットワーク変更（Thunderbolt bridge0 の IPv4 付与・除去）を監視し、
    // role が起動時の初期値から変化したらプロセス全体を再起動する。
    // dry-run は実プロセス再起動を伴うためこの監視は起動しない。
    let (_role_change_task, _role_change_watcher) = if dry_run {
        (None, None)
    } else {
        spawn_role_change_monitor(
            &config,
            role,
            state.restart_requested.clone(),
            state.proxy.clone(),
        )
    };
    run_servers(
        &config,
        state,
        production,
        role,
        supervisor,
        runtime,
        transition_monitor,
        local_monitor,
        desktop_notifier,
    )
    .await
}

/// Child起動前にmutation認証材料を確定し、起動途中のorphanを防ぐDSparkバインド検証。
async fn validate_dspark_binding(config: &ModeAwareConfig) -> anyhow::Result<()> {
    if config.ds4.dspark.enabled {
        let manifest_bytes = std::fs::read(&config.ds4.standalone.model_manifest)?;
        let manifest = serde_json::from_slice::<StandaloneManifest>(&manifest_bytes)?;
        let support_model = config
            .ds4
            .dspark
            .support_model
            .as_deref()
            .context("DSpark support model is unavailable")?;
        let fingerprint = fingerprint_file(support_model).await?;
        manifest.validate_dspark_binding(
            &fingerprint,
            config.ds4.dspark.confidence,
            config.ds4.dspark.strict,
        )?;
    }
    Ok(())
}

/// 起動前に一度だけ読み取る認証材料と役割のまとまり。
struct BootInputs {
    admin_token: Vec<u8>,
    control_secret: Option<Vec<u8>>,
    distributed_manifest: Option<crate::cluster::RuntimeDeployment>,
    role: LocalRole,
}

impl BootInputs {
    async fn load(config: &ModeAwareConfig, dry_run: bool) -> anyhow::Result<Self> {
        let admin_token = std::fs::read(&config.cluster.security.admin_token_file)?;
        let control_secret = if config.cluster.enabled {
            Some(std::fs::read(&config.cluster.security.control_secret_file)?)
        } else {
            None
        };
        let mut distributed_manifest = if config.cluster.enabled {
            let bytes = std::fs::read(&config.ds4.distributed.model_manifest)?;
            Some(crate::cluster::RuntimeDeployment::parse(
                &bytes,
                config.ds4.distributed.topology,
            )?)
        } else {
            None
        };
        let role = if config.cluster.enabled {
            detect_cluster_role(
                &config.cluster.interface,
                config.cluster.coordinator_address,
                config.cluster.worker_address,
            )?
        } else {
            LocalRole::Unknown
        };
        if let Some(manifest) = &mut distributed_manifest {
            if !dry_run {
                manifest.resolve_local_artifact(config, role).await?;
                manifest.verify_tp(config, role).await?;
            }
        }
        Ok(Self {
            admin_token,
            control_secret,
            distributed_manifest,
            role,
        })
    }
}

fn load_persisted_state(
    state_store: &StateStore,
) -> anyhow::Result<Option<PersistentClusterState>> {
    match state_store.load() {
        Ok(state) => Ok(state),
        Err(StateStoreError::CorruptPreserved { path, reason }) => {
            tracing::warn!(preserved = %path.display(), reason, "corrupt cluster state preserved");
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

fn build_standalone_supervisor(
    config: &ModeAwareConfig,
    state: &Arc<AppState>,
    dry_run: bool,
) -> anyhow::Result<Arc<StandaloneSupervisor>> {
    let command = build_standalone_command(&config.ds4)?;
    let models_url = url::Url::parse(&format!(
        "http://{}:{}/v1/models",
        config.ds4.http_host, config.ds4.http_port
    ))?;
    Ok(Arc::new(if dry_run {
        StandaloneSupervisor::new_dry_run(
            command,
            models_url,
            config.cluster.timeouts.standalone_startup,
            std::time::Duration::from_millis(250),
            config.cluster.timeouts.stop,
            config.ds4.allow_sigkill,
            state.metrics.clone(),
        )
    } else {
        StandaloneSupervisor::new(
            command,
            models_url,
            config.cluster.timeouts.standalone_startup,
            std::time::Duration::from_millis(250),
            config.cluster.timeouts.stop,
            config.ds4.allow_sigkill,
            state.metrics.clone(),
        )
    }))
}

async fn spawn_runtime(
    config: &ModeAwareConfig,
    role: LocalRole,
    state: &Arc<AppState>,
    supervisor: &Arc<StandaloneSupervisor>,
    restart: RestartDecision,
) -> anyhow::Result<Arc<ModeRuntime>> {
    Ok(Arc::new(match restart {
        RestartDecision::StartSolo {
            baseline_generation,
        } => {
            ModeRuntime::spawn_ready_at(
                role,
                state.proxy.clone(),
                supervisor.clone(),
                config.cluster.timeouts.drain,
                baseline_generation,
            )
            .await?
        }
        RestartDecision::ManualIntervention {
            baseline_generation,
            reason,
        } => {
            tracing::error!(?reason, "restart reconcile requires manual intervention");
            ModeRuntime::spawn_manual_at(
                role,
                state.proxy.clone(),
                supervisor.clone(),
                config.cluster.timeouts.drain,
                baseline_generation,
            )
            .await?
        }
    }))
}

fn attach_control_plane(
    config: &ModeAwareConfig,
    boot: BootInputs,
    state: &Arc<AppState>,
    runtime: &Arc<ModeRuntime>,
    supervisor: &Arc<StandaloneSupervisor>,
    control_session_generation: Option<u64>,
    dry_run: bool,
) -> anyhow::Result<Option<ProductionClusterRuntime>> {
    // detect_cluster_role は対象 interface に IPv4 が無い場合などに
    // LocalRole::Unknown を返す。Unknown は standalone 運用として想定済み
    // なので、production を生成せず起動を継続する。
    let production = if config.cluster.enabled && boot.role != LocalRole::Unknown {
        if dry_run {
            Some(ProductionClusterRuntime::new_dry_run(
                config.clone(),
                boot.role,
                runtime.clone(),
                state.proxy.clone(),
                supervisor.clone(),
                state.metrics.clone(),
                boot.distributed_manifest
                    .context("distributed manifest is unavailable")?,
                boot.control_secret
                    .context("control secret is unavailable")?,
                config.cluster.control_port,
                control_session_generation,
            )?)
        } else {
            Some(ProductionClusterRuntime::new(
                config.clone(),
                boot.role,
                runtime.clone(),
                state.proxy.clone(),
                supervisor.clone(),
                state.metrics.clone(),
                boot.distributed_manifest
                    .context("distributed manifest is unavailable")?,
                boot.control_secret
                    .context("control secret is unavailable")?,
                control_session_generation,
            )?)
        }
    } else {
        None
    };
    state.attach_cluster(runtime.cluster_handle());
    if let Some(production) = &production {
        state.attach_production(production.clone());
    }
    state.attach_admin(AdminController::new(
        boot.admin_token,
        Arc::new(RuntimeAdminExecutor {
            runtime: runtime.clone(),
            proxy: state.proxy.clone(),
            supervisor: supervisor.clone(),
            standalone_model: config.ds4.standalone.model.clone(),
            distributed_model: config.ds4.distributed.model.clone(),
            production: production.clone(),
            interface: config.cluster.interface.clone(),
            coordinator_address: config.cluster.coordinator_address,
            worker_address: config.cluster.worker_address,
            restart_requested: state.restart_requested.clone(),
        }),
    )?);
    Ok(production)
}

#[cfg(feature = "test-support")]
/// Run one admin `/cluster/reconcile` HTTP request against a production-backed
/// `RuntimeAdminExecutor` and return the completed job result (test-support only). Builds an
/// `AppState` from `config` (writing the peer-proxy token file the harness config omits), wires
/// the same executor construction as `attach_control_plane`, POSTs `/cluster/reconcile` with
/// `admin_token`, and polls the async admin job to completion. Lets an integration test drive
/// the real admin HTTP endpoint against an already-built `ProductionClusterRuntime` from the
/// two-node harness without needing `axum` in the integration crate.
pub async fn admin_http_reconcile(
    config: &ModeAwareConfig,
    runtime: &Arc<ModeRuntime>,
    production: Option<Arc<ProductionClusterRuntime>>,
    admin_token: Vec<u8>,
) -> anyhow::Result<Value> {
    use axum::{body::to_bytes, http::Request};
    use tower::ServiceExt;

    std::fs::write(
        &config.cluster.security.peer_proxy_token_file,
        vec![0x42; 32],
    )?;
    let state = AppState::from_config(config.clone())?;
    let supervisor = build_standalone_supervisor(config, &state, false)?;
    state.attach_cluster(runtime.cluster_handle());
    if let Some(production) = &production {
        state.attach_production((**production).clone());
    }
    state.attach_admin(AdminController::new(
        admin_token.clone(),
        Arc::new(RuntimeAdminExecutor {
            runtime: runtime.clone(),
            proxy: state.proxy.clone(),
            supervisor,
            standalone_model: config.ds4.standalone.model.clone(),
            distributed_model: config.ds4.distributed.model.clone(),
            production: production.as_ref().map(|p| (**p).clone()),
            interface: config.cluster.interface.clone(),
            coordinator_address: config.cluster.coordinator_address,
            worker_address: config.cluster.worker_address,
            restart_requested: state.restart_requested.clone(),
        }),
    )?);

    let bearer = format!("Bearer {}", crate::cluster::encode_token(&admin_token));
    let request = Request::post("/cluster/reconcile")
        .header("content-type", "application/json")
        .header("authorization", bearer)
        .body(Body::from("{}"))
        .context("build admin reconcile request")?;
    let response = admin_router(state.clone())
        .oneshot(request)
        .await
        .context("admin reconcile HTTP request")?;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let body = to_bytes(response.into_body(), 64 * 1024).await?;
    let job: Value = serde_json::from_slice(&body)?;
    let job_id = job["job_id"]
        .as_str()
        .context("reconcile job id")?
        .to_string();

    let admin = state.admin_controller().context("admin controller")?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let job = admin.job(&job_id).context("admin job lookup")?;
        match job.state {
            crate::cluster::AdminJobState::Complete => {
                return job.result.context("reconcile job result missing");
            }
            crate::cluster::AdminJobState::Failed => {
                anyhow::bail!("admin reconcile failed: {:?}", job.error)
            }
            crate::cluster::AdminJobState::Running => {
                anyhow::ensure!(
                    std::time::Instant::now() < deadline,
                    "admin reconcile timed out"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
    }
}

fn spawn_transition_monitor(
    state: &Arc<AppState>,
    state_store: Option<Arc<StateStore>>,
    runtime: &Arc<ModeRuntime>,
    supervisor: &Arc<StandaloneSupervisor>,
    production: Option<&ProductionClusterRuntime>,
    profile: &str,
) -> tokio::task::JoinHandle<()> {
    let mut transition_snapshots = runtime.cluster_handle().subscribe();
    let transition_metrics = state.metrics.clone();
    let transition_store = state_store.clone();
    let transition_runtime = runtime.clone();
    let transition_supervisor = supervisor.clone();
    let transition_production = production.cloned();
    let transition_profile = profile.to_string();
    tokio::spawn(async move {
        let mut previous = *transition_snapshots.borrow_and_update();
        let mut transition_started = std::time::Instant::now();
        while transition_snapshots.changed().await.is_ok() {
            let current = *transition_snapshots.borrow_and_update();
            transition_metrics.transition(
                previous.state,
                current.state,
                "success",
                "state-change",
                transition_started.elapsed().as_secs_f64(),
            );
            previous = current;
            transition_started = std::time::Instant::now();
            // dry-run では永続化先が無いためスキップする（実 state を汚染しない）。
            if let Some(store) = &transition_store {
                if let Err(error) = persist_runtime_state(
                    store,
                    &transition_runtime,
                    &transition_supervisor,
                    transition_production.as_ref(),
                    &transition_profile,
                )
                .await
                {
                    tracing::error!(error = %error, "persistent cluster transition write failed");
                }
            }
        }
    })
}

/// Subscribe to the cluster state watch channel and forward important
/// transitions to the desktop notification service. Runs until the channel
/// closes; failures are non-fatal and never affect the cluster.
fn spawn_desktop_notifier(
    runtime: &Arc<ModeRuntime>,
    service: Arc<std::sync::Mutex<DesktopNotificationService>>,
) -> tokio::task::JoinHandle<()> {
    let mut snapshots = runtime.cluster_handle().subscribe();
    let startup_state = runtime.snapshot().state;
    {
        let mut service = service
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        service.observe_startup(startup_state);
    }
    tokio::spawn(async move {
        let mut previous = *snapshots.borrow_and_update();
        while snapshots.changed().await.is_ok() {
            let current = *snapshots.borrow_and_update();
            let mut service = service
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            service.observe_snapshot_transition(previous, current);
            drop(service);
            previous = current;
        }
    })
}

fn spawn_local_monitor(
    state: &Arc<AppState>,
    state_store: Option<Arc<StateStore>>,
    runtime: &Arc<ModeRuntime>,
    supervisor: &Arc<StandaloneSupervisor>,
    profile: &str,
    notifier: Arc<std::sync::Mutex<DesktopNotificationService>>,
) -> tokio::task::JoinHandle<()> {
    let local_monitor_runtime = runtime.clone();
    let local_monitor_supervisor = supervisor.clone();
    let local_monitor_store = state_store.clone();
    let local_monitor_profile = profile.to_string();
    let local_monitor_metrics = state.metrics.clone();
    let local_monitor_notifier = notifier;
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let before = local_monitor_runtime.snapshot().generation;
            match local_monitor_runtime.reconcile_local().await {
                Ok(snapshot) if snapshot.generation != before => {
                    local_monitor_metrics.child_restart("standalone", "unexpected-exit");
                    local_monitor_notifier
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .observe_child_restart();
                    // dry-run では永続化先が無いためスキップする。
                    if let Some(store) = &local_monitor_store {
                        if let Err(error) = persist_runtime_state(
                            store,
                            &local_monitor_runtime,
                            &local_monitor_supervisor,
                            None,
                            &local_monitor_profile,
                        )
                        .await
                        {
                            tracing::error!(error = %error, "persistent cluster state write failed");
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::error!(error = %error, "local standalone reconcile failed");
                }
            }
        }
    })
}

fn spawn_recovery_detector(state: Arc<AppState>) -> tokio::task::JoinHandle<()> {
    let policy = recovery_detector_policy(&state.recovery_config);
    tokio::spawn(async move {
        let mut detector = match RecoveryDetector::new(policy) {
            Ok(detector) => detector,
            Err(error) => {
                tracing::error!(error = %error, "recovery detector configuration is invalid");
                return;
            }
        };
        let detector_clock_start = std::time::Instant::now();
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let snapshot = state.metrics.diagnostic_snapshot();
            let observation = if snapshot.generation_in_flight == 0 {
                RecoveryObservation::Idle
            } else {
                RecoveryObservation::Active {
                    first_progress_observed: snapshot.generation.progress_observed,
                    active_age_millis: state
                        .metrics
                        .generation_active_age_secs()
                        .and_then(seconds_to_millis)
                        .unwrap_or(0),
                    progress_age_millis: snapshot.generation.age_secs.and_then(seconds_to_millis),
                    chunk_tps: snapshot
                        .generation
                        .progress_observed
                        .then_some(snapshot.generation.chunk_tps),
                }
            };
            let now_millis = duration_millis(detector_clock_start.elapsed());
            if let Some(trigger) = detector.observe_at(now_millis, observation) {
                let request = match RecoveryRequest::new(
                    RecoveryReason::ThroughputDegraded,
                    trigger,
                    format!("automatic-{}", uuid::Uuid::new_v4()),
                ) {
                    Ok(request) => request,
                    Err(error) => {
                        tracing::error!(error = %error, "automatic recovery request construction failed");
                        continue;
                    }
                };
                let started = begin_recovery(state.clone(), request);
                if let RecoveryStart::Suppressed(job) = started {
                    tracing::info!(
                        event = "recovery-suppressed",
                        reason = job
                            .failure_reason
                            .map(RecoveryFailureReason::as_str)
                            .unwrap_or("suppressed"),
                        "automatic recovery was suppressed by a start gate"
                    );
                }
            }
        }
    })
}

fn seconds_to_millis(seconds: f64) -> Option<u64> {
    seconds
        .is_finite()
        .then_some(seconds.max(0.0) * 1_000.0)
        .and_then(|millis| (millis <= u64::MAX as f64).then_some(millis as u64))
}

#[allow(clippy::too_many_arguments)]
async fn run_servers(
    config: &ModeAwareConfig,
    state: Arc<AppState>,
    production: Option<ProductionClusterRuntime>,
    role: LocalRole,
    supervisor: Arc<StandaloneSupervisor>,
    runtime: Arc<ModeRuntime>,
    transition_monitor: tokio::task::JoinHandle<()>,
    local_monitor: tokio::task::JoinHandle<()>,
    desktop_notifier: tokio::task::JoinHandle<()>,
) -> anyhow::Result<()> {
    let public_addr = state.config.public_listen;
    let admin_addr = state.config.admin_listen;
    let public = public_router(state.clone());
    let admin = admin_router(state.clone());
    let public_listener = tokio::net::TcpListener::bind(public_addr).await?;
    let admin_listener = tokio::net::TcpListener::bind(admin_addr).await?;
    let control_listener = if let Some(production) = &production {
        Some(tokio::net::TcpListener::bind(production.listen_addr()).await?)
    } else {
        None
    };
    let peer_listener = if role == LocalRole::Coordinator {
        Some(
            tokio::net::TcpListener::bind(SocketAddr::new(
                config.cluster.coordinator_address,
                config.cluster.peer_ingress_port,
            ))
            .await?,
        )
    } else {
        None
    };
    info!(addr = %public_addr, "public listener started");
    info!(addr = %admin_addr, "admin listener started");

    let (shutdown_sender, shutdown_receiver) = tokio::sync::watch::channel(false);
    let reconcile_task = production
        .as_ref()
        .map(ProductionClusterRuntime::start_reconcile_task);
    let recovery_detector_task = config
        .recovery
        .enabled
        .then(|| spawn_recovery_detector(state.clone()));
    let control_task = control_listener
        .zip(production.clone())
        .map(|(listener, production)| {
            let shutdown = shutdown_receiver.clone();
            tokio::spawn(async move {
                axum::serve(
                    listener,
                    production
                        .router()
                        .into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(shutdown_requested(shutdown))
                .await
            })
        });
    let peer_task = peer_listener.map(|listener| {
        let shutdown = shutdown_receiver.clone();
        let router = peer_ingress_router(state.clone());
        tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown_requested(shutdown))
            .await
        })
    });
    let public_server = async move {
        axum::serve(
            public_listener,
            public.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown_requested(shutdown_receiver))
        .await
    };
    tokio::pin!(public_server);
    // Keep the local read-only admin endpoints alive while request and child cleanup runs.
    let (admin_shutdown_sender, admin_shutdown_receiver) = tokio::sync::watch::channel(false);
    let mut admin_server = tokio::spawn(async move {
        axum::serve(admin_listener, admin)
            .with_graceful_shutdown(shutdown_requested(admin_shutdown_receiver))
            .await
    });
    let mut admin_completed = false;
    let mut late_admin_result: anyhow::Result<()> = Ok(());
    let mut public_completed = false;
    let serve_result: anyhow::Result<()> = tokio::select! {
        result = &mut public_server => {
            public_completed = true;
            result.map_err(Into::into)
        },
        result = &mut admin_server => {
            admin_completed = true;
            match result {
                Ok(result) => result.map_err(Into::into),
                Err(error) => Err(error.into()),
            }
        },
        signal = termination_signal() => {
            signal.map_err(Into::into)
        }
        _ = state.restart_requested.notified() => Ok(()),
    };
    state.begin_server_shutdown();
    state.proxy.interrupt_in_flight();
    shutdown_sender.send_replace(true);
    // A failing admin listener or signal source must not bypass the public drain.
    let public_result: anyhow::Result<()> = if public_completed {
        Ok(())
    } else {
        (&mut public_server).await.map_err(Into::into)
    };
    local_monitor.abort();
    transition_monitor.abort();
    desktop_notifier.abort();
    let _ = local_monitor.await;
    let _ = transition_monitor.await;
    let _ = desktop_notifier.await;
    if let Some(task) = reconcile_task {
        task.abort();
        let _ = task.await;
    }
    if let Some(task) = recovery_detector_task {
        task.abort();
        let _ = task.await;
    }
    // Always attempt owned-child cleanup, even if an auxiliary listener failed.
    let control_result: anyhow::Result<()> = match control_task {
        Some(task) => task
            .await
            .context("control listener task failed")
            .and_then(|r| r.map_err(Into::into)),
        None => Ok(()),
    };
    let peer_result: anyhow::Result<()> = match peer_task {
        Some(task) => task
            .await
            .context("peer listener task failed")
            .and_then(|r| r.map_err(Into::into)),
        None => Ok(()),
    };
    let child_result = loop {
        let result = finish_child_cleanup(
            &state,
            async {
                let distributed_result = match &production {
                    Some(production) => production.stop_distributed().await,
                    None => Ok(()),
                };
                let standalone_result =
                    crate::cluster::LocalStandaloneLifecycle::stop(supervisor.as_ref()).await;
                distributed_result.and(standalone_result)
            },
            &admin_shutdown_sender,
        )
        .await;
        if result.is_ok() {
            break result;
        }
        if admin_completed {
            // Preserve the supervisor even if the admin listener has failed. Retry
            // through the same identity-checked owner rather than orphaning its child.
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            state.mark_shutdown_draining();
            continue;
        }
        tracing::error!(error = ?result.as_ref().err(), "child cleanup failed; preserving supervisor and waiting for explicit retry");
        tokio::select! {
            _ = state.cleanup_retry_requested.notified() => state.mark_shutdown_draining(),
            result_admin = &mut admin_server => {
                admin_completed = true;
                late_admin_result = match result_admin {
                    Ok(result) => result.map_err(Into::into),
                    Err(error) => Err(error.into()),
                };
                if let Err(error) = &late_admin_result { tracing::error!(%error, "admin task failed during cleanup recovery"); }
                state.mark_shutdown_draining();
            }
        }
    };
    drop(runtime);
    let admin_result: anyhow::Result<()> = if admin_completed {
        late_admin_result
    } else {
        match admin_server.await {
            Ok(result) => result.map_err(Into::into),
            Err(error) => Err(error.into()),
        }
    };
    serve_result?;
    public_result?;
    control_result?;
    peer_result?;
    child_result?;
    admin_result?;
    Ok(())
}

async fn finish_child_cleanup<F>(
    state: &AppState,
    cleanup: F,
    admin_shutdown: &tokio::sync::watch::Sender<bool>,
) -> anyhow::Result<()>
where
    F: std::future::Future<Output = anyhow::Result<()>>,
{
    // Wait until earlier POSTs have registered their jobs and lifecycle jobs have finished.
    // On timeout retain the supervisors and the admin API; do not signal a child while a job
    // may still mutate it. A later explicit retry can resume cleanup.
    let ready = tokio::time::timeout(state.default_drain_timeout, async {
        {
            let _gate = state.shutdown_gate.write().await;
        }
        while state
            .admin_controller()
            .is_some_and(|admin| admin.has_running_mutation())
            || state.recovery.has_active_job()
        {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await;
    if ready.is_err() {
        state
            .shutdown_phase
            .store(3, std::sync::atomic::Ordering::SeqCst);
        anyhow::bail!("timed out waiting for previously accepted management operations");
    }
    state
        .shutdown_phase
        .store(2, std::sync::atomic::Ordering::SeqCst);
    let result = cleanup.await;
    if result.is_err() {
        state
            .shutdown_phase
            .store(3, std::sync::atomic::Ordering::SeqCst);
    } else {
        admin_shutdown.send_replace(true);
    }
    result
}

async fn shutdown_requested(mut receiver: tokio::sync::watch::Receiver<bool>) {
    while !*receiver.borrow_and_update() {
        if receiver.changed().await.is_err() {
            break;
        }
    }
}

#[cfg(unix)]
async fn termination_signal() -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::select! {
        _ = terminate.recv() => {},
        _ = interrupt.recv() => {},
    }
    Ok(())
}

#[cfg(not(unix))]
async fn termination_signal() -> std::io::Result<()> {
    tokio::signal::ctrl_c().await
}

async fn persist_runtime_state(
    store: &StateStore,
    runtime: &ModeRuntime,
    supervisor: &StandaloneSupervisor,
    production: Option<&ProductionClusterRuntime>,
    active_profile: &str,
) -> anyhow::Result<()> {
    let snapshot = runtime.snapshot();
    let distributed = if matches!(
        snapshot.stable_mode,
        StableMode::DistributedLayerParallel | StableMode::DistributedTensorParallel
    ) {
        match production {
            Some(production) => production.distributed_child_identity().await,
            None => None,
        }
    } else {
        None
    };
    let child = match distributed {
        Some(child) => Some(child),
        None => supervisor.child_identity().await,
    }
    .map(|identity| PersistentChild {
        pid: identity.pid,
        executable: identity.executable,
        argv_sha256: identity
            .argv_sha256
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        spawned_at_millis: identity.spawned_at_millis,
        process_start_micros: identity.process_start_micros,
    });
    let control_session_generation = match production {
        Some(production) => production.control_session_generation().await,
        None => snapshot.generation,
    };
    // P01 / C03: policy journal（operator_policy / applied_policy / policy_epoch /
    // pending_operation）は runtime の再保存で自動に戻さない。既存 state から引き継ぐ。
    // Policy transitions hold the same critical section while updating the journal. This prevents
    // a background mode snapshot from reading IntentSaved and overwriting a concurrently
    // committed Applied record.
    let _policy_persistence_guard =
        production.map(|production| production.policy_persistence_guard());
    let prior = store.load()?;
    let operator_policy = prior
        .as_ref()
        .map(|state| state.operator_policy)
        .unwrap_or_default();
    let applied_policy = prior
        .as_ref()
        .map(|state| state.applied_policy)
        .unwrap_or_default();
    let policy_epoch = prior.as_ref().map(|state| state.policy_epoch).unwrap_or(0);
    let tp = prior.as_ref().and_then(|state| state.tp.clone());
    let pending_operation = prior.and_then(|state| state.pending_operation);
    store.save(&PersistentClusterState {
        tp,
        schema_version: PERSISTENT_STATE_SCHEMA_VERSION,
        generation: snapshot.generation,
        control_session_generation,
        desired_mode: persistent_mode(snapshot.stable_mode),
        last_stable_mode: persistent_mode(snapshot.stable_mode),
        cluster_state: snapshot.state.name().into(),
        proxy_target: match snapshot.target {
            ProxyTarget::LocalStandalone => PersistentProxyTarget::LocalStandalone,
            ProxyTarget::Coordinator => PersistentProxyTarget::Coordinator,
            ProxyTarget::Unavailable { .. } => PersistentProxyTarget::Unavailable,
        },
        active_profile: Some(
            if matches!(
                snapshot.stable_mode,
                StableMode::DistributedLayerParallel | StableMode::DistributedTensorParallel
            ) {
                snapshot.stable_mode.name().into()
            } else {
                active_profile.into()
            },
        ),
        child,
        last_failure: None,
        operator_policy,
        applied_policy,
        policy_epoch,
        pending_operation,
    })?;
    Ok(())
}

fn persistent_mode(mode: StableMode) -> PersistentMode {
    match mode {
        StableMode::SoloStandalone => PersistentMode::SoloStandalone,
        StableMode::PairedStandalone => PersistentMode::PairedStandalone,
        StableMode::DistributedLayerParallel => PersistentMode::DistributedLayerParallel,
        StableMode::DistributedTensorParallel => PersistentMode::DistributedTensorParallel,
    }
}

pub fn public_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", any(mode_aware_proxy_handler))
        .route("/{*path}", any(mode_aware_proxy_handler))
        .with_state(state.proxy.clone())
}

pub fn peer_ingress_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", any(peer_ingress_handler))
        .route("/{*path}", any(peer_ingress_handler))
        .with_state(state.proxy.clone())
}

pub async fn serve_peer_ingress(
    state: Arc<AppState>,
    role: LocalRole,
    listen: SocketAddr,
    coordinator_address: std::net::IpAddr,
) -> anyhow::Result<()> {
    validate_peer_ingress_bind(role, listen, coordinator_address)?;
    let listener = tokio::net::TcpListener::bind(listen).await?;
    info!(addr = %listen, "peer ingress listener started");
    axum::serve(
        listener,
        peer_ingress_router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

fn validate_peer_ingress_bind(
    role: LocalRole,
    listen: SocketAddr,
    coordinator_address: std::net::IpAddr,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        role == LocalRole::Coordinator,
        "peer ingress may only be started by the coordinator"
    );
    anyhow::ensure!(
        listen.ip() == coordinator_address,
        "peer ingress must bind the fixed coordinator address"
    );
    Ok(())
}

pub fn admin_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(health))
        .route("/readyz", get(ready))
        .route("/cluster", get(cluster))
        .route("/metrics", get(metrics))
        .route("/metrics/coordinator", get(coordinator_metrics))
        .route("/cluster/reconcile", post(reconcile))
        .route("/cluster/pair", post(pair))
        .route("/cluster/promote", post(promote))
        .route("/cluster/demote", post(demote))
        .route("/cluster/restart", post(restart))
        .route("/cluster/fingerprint", post(fingerprint))
        .route("/cluster/operation-policy", post(operation_policy))
        .route("/cluster/jobs/{id}", get(operation_policy_job))
        .route("/cluster/recover-degraded", post(recover_degraded))
        .route(
            "/cluster/recover-degraded/{recovery_id}",
            get(recover_degraded_status),
        )
        .route("/admin/restart", post(graceful_restart))
        // DS4 Manager API (M10 / C04)。admin port 専用。public proxy の
        // wildcard には落ちず、DS4 へ転送されない。M10。
        .route("/manager/status", get(manager_status))
        .route("/manager/jobs", post(manager_jobs_submit))
        .route("/manager/jobs/{id}", get(manager_job_get))
        .route("/manager/jobs/{id}/cancel", post(manager_job_cancel))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            reject_shutdown_mutations,
        ))
        .with_state(state)
}

async fn reject_shutdown_mutations(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response<Body> {
    if request.method() == axum::http::Method::GET || request.method() == axum::http::Method::HEAD {
        return next.run(request).await;
    }
    let _gate = state.shutdown_gate.read().await;
    let phase = state
        .shutdown_phase
        .load(std::sync::atomic::Ordering::SeqCst);
    let cleanup_retry = phase == 3 && request.uri().path() == "/admin/restart";
    if !cleanup_retry
        && (state
            .server_shutting_down
            .load(std::sync::atomic::Ordering::SeqCst)
            || matches!(phase, 1 | 2))
    {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "runtime_shutting_down"}),
        );
    }
    next.run(request).await
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DemoteRequest {
    reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FingerprintRequest {
    profile: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryStartRequest {
    reason: String,
    trigger: String,
    idempotency_key: String,
}

async fn recover_degraded(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Response<Body> {
    if let Err(response) = authorized_admin(&headers, &state) {
        return *response;
    }
    let request = match parse_recovery_request(&body) {
        Ok(request) => request,
        Err(error) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"error": format!("invalid recovery request: {error}")}),
            );
        }
    };
    let started = begin_recovery(state, request);
    let status = match &started {
        RecoveryStart::Suppressed(_) => StatusCode::CONFLICT,
        RecoveryStart::Existing(job)
            if job.failure_reason == Some(RecoveryFailureReason::RecoveryOwnerBusy) =>
        {
            StatusCode::CONFLICT
        }
        RecoveryStart::Created(_) | RecoveryStart::Existing(_) => StatusCode::ACCEPTED,
    };
    recovery_response(status, recovery_job(&started))
}

async fn recover_degraded_status(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    axum::extract::Path(recovery_id): axum::extract::Path<String>,
) -> Response<Body> {
    if let Err(response) = authorized_admin(&headers, &state) {
        return *response;
    }
    if uuid::Uuid::parse_str(&recovery_id).is_err() {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "recovery_id must be a UUID"}),
        );
    }
    match state.recovery.status(&recovery_id) {
        Some(job) => recovery_response(StatusCode::OK, job),
        None => json_response(
            StatusCode::NOT_FOUND,
            json!({
                "error": "recovery_not_found",
                "failure_reason": RecoveryFailureReason::UnknownRecoveryId,
            }),
        ),
    }
}

fn parse_recovery_request(body: &Bytes) -> anyhow::Result<RecoveryRequest> {
    let request: RecoveryStartRequest = serde_json::from_slice(body)?;
    let reason = match request.reason.as_str() {
        "throughput-degraded" => RecoveryReason::ThroughputDegraded,
        _ => anyhow::bail!("reason must be throughput-degraded"),
    };
    let trigger = match request.trigger.as_str() {
        "manual-canary-failure" => RecoveryTrigger::ManualCanaryFailure,
        "progress-stall" => RecoveryTrigger::ProgressStall,
        "low-decode-tps" => RecoveryTrigger::LowDecodeTps,
        "first-token-timeout" => RecoveryTrigger::FirstTokenTimeout,
        _ => anyhow::bail!("trigger is not supported"),
    };
    RecoveryRequest::new(reason, trigger, request.idempotency_key)
}

fn duration_millis(duration: std::time::Duration) -> u64 {
    duration.as_millis().min(u64::MAX as u128) as u64
}

fn recovery_detector_policy(config: &RecoveryConfig) -> RecoveryDetectorPolicy {
    RecoveryDetectorPolicy {
        low_decode_tps: config.low_decode_tps,
        low_decode_duration_millis: duration_millis(config.low_decode_duration),
        progress_stall_millis: duration_millis(config.progress_stall),
        first_token_timeout_millis: duration_millis(config.canary_deadline),
    }
}

fn recovery_gate(state: &AppState) -> RecoveryGate {
    state
        .cluster_snapshot()
        .map(|snapshot| RecoveryGate {
            role: snapshot.role,
            mode: snapshot.stable_mode,
            state: snapshot.state,
            generation: snapshot.generation,
        })
        .unwrap_or(RecoveryGate {
            role: LocalRole::Unknown,
            mode: StableMode::SoloStandalone,
            state: crate::target::ClusterState::Booting,
            generation: 0,
        })
}

fn spawn_recovery_snapshot(state: Arc<AppState>, recovery_id: String) {
    let service = state.recovery.clone();
    tokio::spawn(async move {
        let uuid = match uuid::Uuid::parse_str(&recovery_id) {
            Ok(uuid) => uuid,
            Err(error) => {
                tracing::error!(recovery_id = %recovery_id, error = %error, "invalid recovery ID in snapshot task");
                let _ = service.mark_snapshot_failed(
                    &recovery_id,
                    RecoveryFailureReason::SnapshotWrite,
                    crate::recovery::now_millis(),
                );
                if let Some(production) = state.production_runtime() {
                    production.release_recovery_owner();
                }
                return;
            }
        };
        match state.diagnostic_snapshot(uuid).await {
            Ok(snapshot) => match DiagnosticSnapshotStore::for_current_user()
                .and_then(|store| store.write(&snapshot))
            {
                Ok(_path) => {
                    let redacted_path = format!("recovery/snapshots/{recovery_id}/snapshot.json");
                    let _ = service.mark_snapshot_succeeded(&recovery_id, redacted_path);
                    if let Err((reason, error)) =
                        run_recovery_lifecycle(state.clone(), recovery_id.clone()).await
                    {
                        tracing::error!(
                            recovery_id = %recovery_id,
                            reason = ?reason,
                            error = %error,
                            "degraded recovery lifecycle failed"
                        );
                        state.metrics.recovery_failed(reason.as_str());
                        let _ = service.mark_failed(
                            &recovery_id,
                            crate::recovery::now_millis(),
                            reason,
                        );
                        notify_recovery_failed(&state, &recovery_id, reason.as_str());
                    }
                }
                Err(error) => {
                    tracing::error!(recovery_id = %recovery_id, error = %error, "recovery snapshot write failed");
                    state
                        .metrics
                        .recovery_failed(RecoveryFailureReason::SnapshotWrite.as_str());
                    let _ = service.mark_snapshot_failed(
                        &recovery_id,
                        RecoveryFailureReason::SnapshotWrite,
                        crate::recovery::now_millis(),
                    );
                    notify_recovery_failed(
                        &state,
                        &recovery_id,
                        RecoveryFailureReason::SnapshotWrite.as_str(),
                    );
                    if let Some(production) = state.production_runtime() {
                        production.release_recovery_owner();
                    }
                }
            },
            Err(error) => {
                tracing::error!(recovery_id = %recovery_id, error = %error, "recovery snapshot capture failed");
                state
                    .metrics
                    .recovery_failed(RecoveryFailureReason::SnapshotWrite.as_str());
                let _ = service.mark_snapshot_failed(
                    &recovery_id,
                    RecoveryFailureReason::SnapshotWrite,
                    crate::recovery::now_millis(),
                );
                notify_recovery_failed(
                    &state,
                    &recovery_id,
                    RecoveryFailureReason::SnapshotWrite.as_str(),
                );
                if let Some(production) = state.production_runtime() {
                    production.release_recovery_owner();
                }
            }
        }
    });
}

async fn run_recovery_lifecycle(
    state: Arc<AppState>,
    recovery_id: String,
) -> Result<(), (RecoveryFailureReason, anyhow::Error)> {
    let service = state.recovery.clone();
    let production = state.production_runtime().ok_or_else(|| {
        (
            RecoveryFailureReason::RecoveryOwnerBusy,
            anyhow::anyhow!("production cluster runtime is unavailable"),
        )
    })?;
    let old_generation = service
        .status(&recovery_id)
        .map(|job| job.cluster_generation)
        .ok_or_else(|| {
            (
                RecoveryFailureReason::UnknownRecoveryId,
                anyhow::anyhow!("recovery job disappeared before lifecycle execution"),
            )
        })?;
    let old_diagnostics = production.diagnostics().await;
    let old_target = state.proxy.target_snapshot();
    let old_admission = state.proxy.admission().snapshot();

    let result = async {
        service
            .mark_phase(
                &recovery_id,
                RecoveryPhase::AdmissionBlocked,
                Some("blocked".into()),
            )
            .ok_or_else(|| anyhow::anyhow!("recovery job is no longer active"))?;
        service
            .mark_phase(
                &recovery_id,
                RecoveryPhase::Draining,
                Some("blocked".into()),
            )
            .ok_or_else(|| anyhow::anyhow!("recovery job left the active owner"))?;
        service
            .mark_phase(
                &recovery_id,
                RecoveryPhase::Demoting,
                Some("blocked".into()),
            )
            .ok_or_else(|| anyhow::anyhow!("recovery job left the active owner"))?;
        let paired = production
            .demote_for_recovery(state.recovery_config.admission_drain_timeout)
            .await
            .map_err(|error| anyhow::anyhow!(error))?;
        service
            .mark_phase(
                &recovery_id,
                RecoveryPhase::PairedStandalone,
                Some("blocked".into()),
            )
            .ok_or_else(|| anyhow::anyhow!("recovery job left the active owner"))?;

        service
            .mark_phase(
                &recovery_id,
                RecoveryPhase::Promoting,
                Some("blocked".into()),
            )
            .ok_or_else(|| anyhow::anyhow!("recovery job left the active owner"))?;
        let distributed = production
            .promote_for_recovery()
            .await
            .map_err(|error| anyhow::anyhow!(error))?;
        anyhow::ensure!(
            distributed.generation > old_generation,
            "recovery promotion did not create a new cluster generation"
        );
        let new_diagnostics = production.diagnostics().await;
        anyhow::ensure!(
            recovery_children_replaced(&old_diagnostics, &new_diagnostics),
            "recovery child identity/generation did not change on both nodes"
        );
        service
            .mark_phase(
                &recovery_id,
                RecoveryPhase::PostRecoveryCanary,
                Some("blocked".into()),
            )
            .ok_or_else(|| anyhow::anyhow!("recovery job left the active owner"))?;
        let permit = state
            .proxy
            .issue_recovery_canary_permit(&recovery_id, state.recovery_config.canary_deadline);
        let canary = CanaryExecutor::new(
            state.config.public_listen,
            CanaryPolicy {
                deadline: state.recovery_config.canary_deadline,
                progress_stall: state.recovery_config.progress_stall,
                low_decode_tps: state.recovery_config.low_decode_tps,
            },
        )
        .map_err(|error| anyhow::anyhow!(error))?
        .execute_with_recovery_permit(&permit)
        .await;
        service
            .mark_post_recovery_canary(&recovery_id, canary.reason)
            .ok_or_else(|| anyhow::anyhow!("recovery job left the active owner"))?;
        anyhow::ensure!(
            canary.reason == CanaryReason::Healthy,
            "post-recovery canary failed: {:?}",
            canary.reason
        );
        state.proxy.admission().start_serving();
        service
            .mark_phase(&recovery_id, RecoveryPhase::Serving, Some("serving".into()))
            .ok_or_else(|| anyhow::anyhow!("recovery job left the active owner"))?;
        service
            .mark_succeeded(
                &recovery_id,
                crate::recovery::now_millis(),
                distributed.generation,
            )
            .ok_or_else(|| anyhow::anyhow!("recovery job could not be completed"))?;
        state.metrics.recovery_completed(
            service
                .status(&recovery_id)
                .map(|job| job.trigger.as_str())
                .unwrap_or("throughput-degraded"),
        );
        notify_recovery_completed(&state, &recovery_id, distributed.generation);
        production.start_route_loss_monitor();
        let _ = paired;
        Ok::<(), anyhow::Error>(())
    }
    .await;

    production.release_recovery_owner();
    if result.is_err() {
        if restore_recovery_admission_if_unchanged(
            &state,
            old_generation,
            old_target,
            old_admission.state,
        ) {
            tracing::info!(
                event = "recovery-admission-restored",
                reason = "generation-and-target-unchanged",
                "recovery failure restored the pre-recovery admission state"
            );
        } else {
            tracing::warn!(
                event = "recovery-manual-intervention-needed",
                reason = "generation-or-target-changed",
                "recovery failure left admission blocked for manual intervention"
            );
        }
    }
    result.map_err(|error| {
        let error_text = error.to_string();
        let reason = if error_text.contains("drain") {
            RecoveryFailureReason::DrainTimeout
        } else if error_text.contains("child identity") {
            RecoveryFailureReason::ChildIdentityMismatch
        } else if error_text.contains("promotion") {
            RecoveryFailureReason::PromotionFailed
        } else if error_text.contains("canary") {
            RecoveryFailureReason::CanaryFailed
        } else {
            RecoveryFailureReason::DemotionFailed
        };
        (reason, error)
    })
}

fn restore_recovery_admission_if_unchanged(
    state: &AppState,
    old_generation: u64,
    old_target: crate::proxy::ModeAwareTargetSnapshot,
    old_admission_state: AdmissionState,
) -> bool {
    let generation_unchanged = state
        .cluster_snapshot()
        .is_some_and(|snapshot| snapshot.generation == old_generation);
    let target_unchanged = state.proxy.target_snapshot() == old_target;
    if generation_unchanged && target_unchanged && old_admission_state == AdmissionState::Serving {
        state.proxy.admission().start_serving();
        true
    } else {
        false
    }
}

fn notify_recovery_started(state: &Arc<AppState>, recovery_id: &str, generation: u64) {
    if let Some(service) = state.notification_service() {
        service
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .observe_recovery_started(recovery_id, generation);
    }
}

fn notify_recovery_completed(state: &Arc<AppState>, recovery_id: &str, generation: u64) {
    if let Some(service) = state.notification_service() {
        service
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .observe_recovery_completed(recovery_id, generation);
    }
}

fn notify_recovery_failed(state: &Arc<AppState>, recovery_id: &str, reason: &str) {
    if let Some(service) = state.notification_service() {
        let generation = state
            .recovery
            .status(recovery_id)
            .map(|job| job.cluster_generation)
            .unwrap_or_default();
        service
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .observe_recovery_failed(recovery_id, generation, reason);
    }
}

fn begin_recovery(state: Arc<AppState>, request: RecoveryRequest) -> RecoveryStart {
    let started = state.recovery.begin(recovery_gate(&state), request);
    match &started {
        RecoveryStart::Created(job) => {
            state.metrics.recovery_started(job.trigger.as_str());
            notify_recovery_started(&state, &job.recovery_id, job.cluster_generation);
            tracing::info!(
                event = "recovery-started",
                trigger = job.trigger.as_str(),
                "automatic or manual degraded recovery accepted"
            );
            if let Some(production) = state.production_runtime()
                && !production.try_claim_recovery_owner()
            {
                let _ = state.recovery.mark_failed(
                    &job.recovery_id,
                    crate::recovery::now_millis(),
                    RecoveryFailureReason::RecoveryOwnerBusy,
                );
                state
                    .metrics
                    .recovery_failed(RecoveryFailureReason::RecoveryOwnerBusy.as_str());
                notify_recovery_failed(
                    &state,
                    &job.recovery_id,
                    RecoveryFailureReason::RecoveryOwnerBusy.as_str(),
                );
                tracing::warn!(
                    event = "recovery-failed",
                    reason = RecoveryFailureReason::RecoveryOwnerBusy.as_str(),
                    "degraded recovery owner was busy"
                );
                return RecoveryStart::Existing(
                    state
                        .recovery
                        .status(&job.recovery_id)
                        .unwrap_or_else(|| job.clone()),
                );
            }
            spawn_recovery_snapshot(state, job.recovery_id.clone());
        }
        RecoveryStart::Suppressed(job) => {
            let reason = job
                .failure_reason
                .map(RecoveryFailureReason::as_str)
                .unwrap_or("suppressed");
            state.metrics.recovery_suppressed(reason);
            tracing::info!(
                event = "recovery-suppressed",
                reason,
                "degraded recovery start gate suppressed the request"
            );
        }
        RecoveryStart::Existing(_) => {}
    }
    started
}

fn recovery_children_replaced(
    before: &crate::cluster::ProductionDiagnostics,
    after: &crate::cluster::ProductionDiagnostics,
) -> bool {
    let local_child_replaced = before
        .children
        .distributed_coordinator
        .as_ref()
        .zip(after.children.distributed_coordinator.as_ref())
        .is_some_and(|(old, new)| old.generation != new.generation || old.pid != new.pid);
    let peer_child_generation_replaced = before
        .control_session
        .peer_distributed_child_generation
        .zip(after.control_session.peer_distributed_child_generation)
        .is_some_and(|(old, new)| old != new);
    local_child_replaced && peer_child_generation_replaced
}

fn recovery_job(start: &RecoveryStart) -> RecoveryJob {
    match start {
        RecoveryStart::Created(job)
        | RecoveryStart::Existing(job)
        | RecoveryStart::Suppressed(job) => job.clone(),
    }
}

fn recovery_response(status: StatusCode, job: RecoveryJob) -> Response<Body> {
    match serde_json::to_value(job) {
        Ok(value) => json_response(status, value),
        Err(error) => {
            tracing::error!(error = %error, "failed to serialize recovery job");
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "failed to serialize recovery job"}),
            )
        }
    }
}

async fn reconcile(headers: HeaderMap, State(state): State<Arc<AppState>>) -> Response<Body> {
    start_admin_job(&headers, &state, AdminAction::Reconcile)
}

async fn pair(headers: HeaderMap, State(state): State<Arc<AppState>>) -> Response<Body> {
    start_admin_job(&headers, &state, AdminAction::Pair)
}

async fn promote(headers: HeaderMap, State(state): State<Arc<AppState>>) -> Response<Body> {
    start_admin_job(&headers, &state, AdminAction::Promote)
}

async fn demote(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Response<Body> {
    let admin = match authorized_admin(&headers, &state) {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let body = if body.is_empty() {
        DemoteRequest::default()
    } else {
        match serde_json::from_slice::<DemoteRequest>(&body) {
            Ok(body) => body,
            Err(error) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"error": format!("invalid demote request: {error}")}),
                );
            }
        }
    };
    start_job(
        admin,
        AdminAction::Demote {
            reason: body.reason,
        },
    )
}

async fn restart(headers: HeaderMap, State(state): State<Arc<AppState>>) -> Response<Body> {
    start_admin_job(&headers, &state, AdminAction::Restart)
}

async fn fingerprint(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Response<Body> {
    let admin = match authorized_admin(&headers, &state) {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let body = match serde_json::from_slice::<FingerprintRequest>(&body) {
        Ok(body) => body,
        Err(error) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"error": format!("invalid fingerprint request: {error}")}),
            );
        }
    };
    let profile = match body.profile.as_str() {
        "standalone" => FingerprintProfile::Standalone,
        "distributed" => FingerprintProfile::Distributed,
        _ => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"error": "profile must be standalone or distributed"}),
            );
        }
    };
    start_job(admin, AdminAction::Fingerprint { profile })
}

/// `POST /cluster/operation-policy` — 操作方針の適用（P06 / C03）。
///
/// 認証（401）、payload 検証（400）、冪等性（同 ID 同 body → 既存 job、別 body → 409）、
/// policy lease 進行中（409）、未知 request_id の GET（404）を契約通りに返す。
/// 適用自体は非同期 job として実行し、202 + job を返す。。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OperationPolicyRequest {
    #[serde(rename = "policy")]
    policy: String,
    #[serde(rename = "expected_generation")]
    expected_generation: u64,
    #[serde(rename = "request_id")]
    request_id: uuid::Uuid,
}

async fn operation_policy(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Response<Body> {
    let admin = match authorized_admin(&headers, &state) {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let body = match serde_json::from_slice::<OperationPolicyRequest>(&body) {
        Ok(body) => body,
        Err(error) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"error": format!("invalid operation-policy request: {error}")}),
            );
        }
    };
    let desired = match body.policy.as_str() {
        "automatic" => OperationPolicy::Automatic,
        "forced-standalone" => OperationPolicy::ForcedStandalone,
        other => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"error": format!("policy must be automatic or forced-standalone, got {other}")}),
            );
        }
    };
    let body_hash = crate::cluster::policy_body_hash(desired, body.expected_generation);
    let local_node_id = "local".to_string();
    match admin.start_policy(
        body.request_id,
        body_hash,
        desired,
        body.expected_generation,
        local_node_id,
    ) {
        Ok(PolicyStart::Created(job)) => match serde_json::to_value(job) {
            Ok(value) => json_response(StatusCode::ACCEPTED, value),
            Err(error) => {
                tracing::error!(error = %error, "failed to serialize policy job");
                json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": "failed to serialize policy job"}),
                )
            }
        },
        Ok(PolicyStart::Existing(job)) => match serde_json::to_value(job) {
            Ok(value) => json_response(StatusCode::ACCEPTED, value),
            Err(error) => {
                tracing::error!(error = %error, "failed to serialize policy job");
                json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": "failed to serialize policy job"}),
                )
            }
        },
        Err(PolicyStartError::IdempotencyConflict) => json_response(
            StatusCode::CONFLICT,
            json!({"error": "request_id already used with a different body"}),
        ),
        Err(PolicyStartError::LeaseBusy(error)) => json_response(
            StatusCode::CONFLICT,
            json!({"error": format!("another lifecycle operation is in progress: {error}")}),
        ),
    }
}

/// `GET /cluster/jobs/{id}` — policy 適用 job の状態照会（P06 / C03）。
/// kind / state / desired / applied / node 別結果 / error を返す。未知・期限切れは 404。。
async fn operation_policy_job(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    axum::extract::Path(request_id): axum::extract::Path<uuid::Uuid>,
) -> Response<Body> {
    let admin = match authorized_admin(&headers, &state) {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    match admin.policy_job(&request_id) {
        Some(job) => match serde_json::to_value(job) {
            Ok(value) => json_response(StatusCode::OK, value),
            Err(error) => {
                tracing::error!(error = %error, "failed to serialize policy job");
                json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": "failed to serialize policy job"}),
                )
            }
        },
        None => json_response(
            StatusCode::NOT_FOUND,
            json!({"error": "unknown or expired policy job"}),
        ),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GracefulRestartRequest {
    /// Optional in-flight drain timeout in milliseconds (C-04a). When omitted,
    /// the cluster stop timeout is used as the default.
    drain_timeout_ms: Option<u64>,
}

// ---- DS4 Manager API (M10 / C04) -----------------------------------------
// `GET /manager/status`, `POST /manager/jobs`,
// `GET /manager/jobs/{id}`, `POST /manager/jobs/{id}/cancel`。
// 認証は admin bearer（C03 同等）。secret / raw build log は公開しない。M10。

/// ManagerApiError を HTTP レスポンスへ写像する。M10。
fn manager_api_error_response(error: &crate::manager::api::ManagerApiError) -> Response<Body> {
    let (status, message) = match error {
        crate::manager::api::ManagerApiError::BadRequest(msg) => {
            (StatusCode::BAD_REQUEST, msg.clone())
        }
        crate::manager::api::ManagerApiError::NotFound => {
            (StatusCode::NOT_FOUND, "job not found".to_string())
        }
        crate::manager::api::ManagerApiError::Conflict(msg) => (StatusCode::CONFLICT, msg.clone()),
    };
    json_response(status, json!({"error": message}))
}

/// `GET /manager/status`。M10。job 進捗と旧 active 維持を観測できる。
async fn manager_status(headers: HeaderMap, State(state): State<Arc<AppState>>) -> Response<Body> {
    if let Err(response) = authorized_admin(&headers, &state) {
        return *response;
    }
    let journal = state.jobs.lock().unwrap();
    let response = crate::manager::api::status(&journal, None);
    json_response(
        StatusCode::OK,
        serde_json::to_value(response).unwrap_or_else(|_| json!({})),
    )
}

/// `POST /manager/jobs`。M10。kind の厳密 payload を受けて job を登録する。
async fn manager_jobs_submit(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Response<Body> {
    if let Err(response) = authorized_admin(&headers, &state) {
        return *response;
    }
    let body = String::from_utf8_lossy(&body).into_owned();
    let mut journal = state.jobs.lock().unwrap();
    match crate::manager::api::submit_json(&mut journal, &body) {
        Ok(response) => json_response(
            StatusCode::ACCEPTED,
            serde_json::to_value(response).unwrap_or_else(|_| json!({})),
        ),
        Err(error) => manager_api_error_response(&error),
    }
}

/// `GET /manager/jobs/{id}`。M10。M10。
async fn manager_job_get(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response<Body> {
    if let Err(response) = authorized_admin(&headers, &state) {
        return *response;
    }
    let journal = state.jobs.lock().unwrap();
    match crate::manager::api::get(&journal, &id) {
        Ok(job) => json_response(
            StatusCode::OK,
            serde_json::to_value(job).unwrap_or_else(|_| json!({})),
        ),
        Err(error) => manager_api_error_response(&error),
    }
}

/// `POST /manager/jobs/{id}/cancel`。M10。job を Cancelling にし terminal 保持。
async fn manager_job_cancel(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response<Body> {
    if let Err(response) = authorized_admin(&headers, &state) {
        return *response;
    }
    let mut journal = state.jobs.lock().unwrap();
    match crate::manager::api::cancel(&mut journal, &id) {
        Ok(()) => json_response(StatusCode::OK, json!({"ok": true})),
        Err(error) => manager_api_error_response(&error),
    }
}

/// `/admin/restart` — authenticated graceful runtime restart (A-01 contract).
///
/// The handler authenticates with the shared admin bearer token, parses the
/// optional `drain_timeout_ms`, rejects overlapping requests, and then hands
/// the validated request to `perform_graceful_restart`. The actual
/// admission-block → drain → child-stop → process-exit sequence is
/// implemented in C-04b.
async fn graceful_restart(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Response<Body> {
    let admin = match authorized_admin(&headers, &state) {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    let drain_timeout = match resolve_drain_timeout(&body, state.default_drain_timeout) {
        Ok(timeout) => timeout,
        Err(error) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"error": format!("invalid restart request: {error}")}),
            );
        }
    };

    // A failed shutdown is retried by its existing owner. A concurrent retry must
    // never fall through to the ordinary restart sequence.
    if state
        .server_shutting_down
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        if state
            .shutdown_phase
            .compare_exchange(
                3,
                1,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_ok()
        {
            state.cleanup_retry_requested.notify_one();
            return json_response(StatusCode::ACCEPTED, json!({"restart": "cleanup-retry"}));
        }
        return json_response(
            StatusCode::CONFLICT,
            json!({"error": "restart_in_progress"}),
        );
    }

    // 進行中の graceful restart と重複しない。drain timeout / identity
    // mismatch で失敗した場合は C-04b がフラグを解放する。
    if !state.try_claim_graceful_restart() {
        return json_response(
            StatusCode::CONFLICT,
            json!({"error": "restart_in_progress"}),
        );
    }

    // distributed は ProductionClusterRuntime、standalone は StandaloneSupervisor が
    // child の lifecycle owner になる。どちらも無い場合だけ graceful restart を拒否する。
    let supervisor = state.supervisor();
    let production = state.production_runtime();
    if supervisor.is_none() && production.is_none() {
        state.release_graceful_restart();
        return json_response(
            StatusCode::CONFLICT,
            json!({"error": "graceful_restart_unavailable"}),
        );
    }
    let _ = admin;
    perform_graceful_restart(
        &state,
        supervisor.as_ref(),
        production.as_ref(),
        drain_timeout,
    )
    .await
}

/// Resolve the drain timeout for `/admin/restart`: use the request's
/// `drain_timeout_ms` when present, otherwise the cluster stop timeout default.
/// Empty body uses the default. Malformed JSON is an error. Pure so it can be
/// unit-tested without HTTP / exit side effects (C-04a/C-04b).
fn resolve_drain_timeout(
    body: &Bytes,
    default: std::time::Duration,
) -> Result<std::time::Duration, String> {
    if body.is_empty() {
        return Ok(default);
    }
    let request = serde_json::from_slice::<GracefulRestartRequest>(body)
        .map_err(|error| error.to_string())?;
    Ok(request
        .drain_timeout_ms
        .map_or(default, std::time::Duration::from_millis))
}

/// Outcome of the graceful restart sequence. Deliberately free of HTTP / exit
/// side effects so the sequence is unit-testable without killing the process.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GracefulRestartOutcome {
    /// Drain completed and the owned DS4 child was stopped.
    Ready { drain_timeout_ms: u128 },
    /// In-flight requests did not drain within the timeout.
    DrainTimeout {
        in_flight: usize,
        drain_timeout_ms: u128,
    },
    /// The owned child's identity no longer matches; do not force-kill.
    ChildIdentityMismatch,
    /// The owned child could not be stopped.
    ChildStopFailed,
    /// Distributed peer could not enter the planned-restart gate.
    PeerPreparationFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GracefulRestartOwner {
    Standalone,
    Distributed,
}

fn graceful_restart_owner(has_production_runtime: bool) -> GracefulRestartOwner {
    if has_production_runtime {
        GracefulRestartOwner::Distributed
    } else {
        GracefulRestartOwner::Standalone
    }
}

/// C-04b: admission block → in-flight drain → owned DS4 child stop を実行する。
///
/// - drain timeout 時は強制 kill せず `DrainTimeout` を返す。
/// - owned child identity mismatch 時は強制 kill せず `ChildIdentityMismatch` を返す。
/// - process exit は行わない（`perform_graceful_restart` が成功時に server signal を予約する）。
///
/// テストはこの sequence を直接呼び、exit 副作用なしで drain / timeout /
/// identity mismatch を検証できる。
async fn graceful_restart_sequence(
    state: &Arc<AppState>,
    supervisor: Option<&Arc<StandaloneSupervisor>>,
    production: Option<&ProductionClusterRuntime>,
    drain_timeout: std::time::Duration,
) -> GracefulRestartOutcome {
    if let Some(production) = production {
        production.begin_planned_restart();
    }

    // 1. admission block: 新規リクエストを受け付けない。
    state.proxy.admission().block();

    // 2. in-flight drain: 進行中のリクエストが 0 になるまで待つ。timeout 時は
    //    強制 kill せず、進行中フラグを解放して再試行可能にする（呼び出し側）。
    if matches!(
        state.proxy.admission().drain(0, drain_timeout).await,
        Err(DrainError::Timeout)
    ) {
        if let Some(production) = production {
            let _ = production.cancel_planned_restart().await;
        }
        let in_flight = state.proxy.admission().snapshot().in_flight;
        return GracefulRestartOutcome::DrainTimeout {
            in_flight,
            drain_timeout_ms: drain_timeout.as_millis(),
        };
    }

    // 3. owned DS4 child stop: distributed runtime がある場合は production lifecycle owner
    //    を使い、standalone の場合だけ standalone supervisor を使う。identity mismatch
    //    時は強制 kill せず error を返す。cluster lifecycle owner を迂回した signal や
    //    unknown PID の kill は行わない。
    let mut peer_prepared = false;
    if let Some(production) = production {
        match production.prepare_peer_for_planned_restart().await {
            Ok(prepared) => peer_prepared = prepared,
            Err(error) => {
                tracing::warn!(error = %error, "planned restart peer preparation failed");
                let _ = production.cancel_peer_planned_restart().await;
                let _ = production.cancel_planned_restart().await;
                return GracefulRestartOutcome::PeerPreparationFailed;
            }
        }
    }

    state.set_manual_shutdown_phase(2);
    let stop_result: anyhow::Result<()> = match graceful_restart_owner(production.is_some()) {
        GracefulRestartOwner::Distributed => match production {
            Some(production) => production.stop_for_planned_restart(drain_timeout).await,
            None => Err(anyhow::anyhow!("distributed restart owner is unavailable")),
        },
        GracefulRestartOwner::Standalone => match supervisor {
            Some(supervisor) => {
                crate::cluster::LocalStandaloneLifecycle::stop(supervisor.as_ref()).await
            }
            None => Err(anyhow::anyhow!("standalone restart owner is unavailable")),
        },
    };
    match stop_result {
        Ok(()) => {
            // Worker demotion may make admission serving again as part of its lifecycle
            // transition. Keep the process unavailable until the server loop has completed
            // listener cleanup and exited for LaunchAgent restart.
            state.proxy.admission().block();
            GracefulRestartOutcome::Ready {
                drain_timeout_ms: drain_timeout.as_millis(),
            }
        }
        Err(error) if is_graceful_identity_mismatch(&error) => {
            if peer_prepared {
                if let Some(production) = production {
                    let _ = production.cancel_peer_planned_restart().await;
                }
            }
            if let Some(production) = production {
                let _ = production.cancel_planned_restart().await;
            }
            GracefulRestartOutcome::ChildIdentityMismatch
        }
        Err(error) => {
            if peer_prepared {
                if let Some(production) = production {
                    let _ = production.cancel_peer_planned_restart().await;
                }
            }
            if let Some(production) = production {
                let _ = production.cancel_planned_restart().await;
            }
            tracing::warn!(error = %error, "graceful restart child stop failed");
            GracefulRestartOutcome::ChildStopFailed
        }
    }
}

/// `ProcessControlError::IdentityMismatch` を検出する。強制 kill を避け、
/// unknown PID の kill を行わないため、owned child の identity が期待と
/// 一致しない場合は `ChildIdentityMismatch` へ写像する。
fn is_graceful_identity_mismatch(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<ProcessControlError>(),
        Some(ProcessControlError::IdentityMismatch)
    )
}

/// `/admin/restart` の graceful restart 処理。`graceful_restart_sequence` の
/// 結果を HTTP response へ写像し、`Ready` 時のみ server loop へ restart signal を予約する。
/// signal は 100ms 後に送信され、run_servers が通常の child cleanup を行ってから戻る。
/// response 返却前に server loop を止めないことで、client へ曖昧な
/// transport error を見せない。失敗時は進行中フラグを解放して再試行可能にする。
async fn perform_graceful_restart(
    state: &Arc<AppState>,
    supervisor: Option<&Arc<StandaloneSupervisor>>,
    production: Option<&ProductionClusterRuntime>,
    drain_timeout: std::time::Duration,
) -> Response<Body> {
    state.set_manual_shutdown_phase(1);
    let outcome = graceful_restart_sequence(state, supervisor, production, drain_timeout).await;
    if !matches!(outcome, GracefulRestartOutcome::Ready { .. }) {
        state.set_manual_shutdown_phase(3);
    }
    match outcome {
        GracefulRestartOutcome::Ready { drain_timeout_ms } => {
            let response = json_response(
                StatusCode::ACCEPTED,
                json!({
                    "restart": "accepted",
                    "drain_timeout_ms": drain_timeout_ms,
                }),
            );
            spawn_graceful_server_restart(state.clone());
            response
        }
        GracefulRestartOutcome::DrainTimeout {
            in_flight,
            drain_timeout_ms,
        } => {
            state.release_graceful_restart();
            json_response(
                StatusCode::CONFLICT,
                json!({
                    "error": "drain_timeout",
                    "in_flight": in_flight,
                    "drain_timeout_ms": drain_timeout_ms,
                }),
            )
        }
        GracefulRestartOutcome::ChildIdentityMismatch => {
            state.release_graceful_restart();
            json_response(
                StatusCode::CONFLICT,
                json!({"error": "child_identity_mismatch"}),
            )
        }
        GracefulRestartOutcome::ChildStopFailed => {
            state.release_graceful_restart();
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "child_stop_failed"}),
            )
        }
        GracefulRestartOutcome::PeerPreparationFailed => {
            state.release_graceful_restart();
            json_response(
                StatusCode::CONFLICT,
                json!({"error": "peer_prepare_restart_failed"}),
            )
        }
    }
}

fn start_admin_job(headers: &HeaderMap, state: &AppState, action: AdminAction) -> Response<Body> {
    let admin = match authorized_admin(headers, state) {
        Ok(admin) => admin,
        Err(response) => return *response,
    };
    start_job(admin, action)
}

fn authorized_admin(
    headers: &HeaderMap,
    state: &AppState,
) -> Result<AdminController, Box<Response<Body>>> {
    let admin = state.admin_controller().ok_or_else(|| {
        Box::new(json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "admin lifecycle unavailable"}),
        ))
    })?;
    let authorization = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if !admin.authorize(authorization) {
        return Err(Box::new(json_response(
            StatusCode::UNAUTHORIZED,
            json!({"error": "unauthorized"}),
        )));
    }
    Ok(admin)
}

fn start_job(admin: AdminController, action: AdminAction) -> Response<Body> {
    match admin.start(action) {
        Ok(job) => match serde_json::to_value(job) {
            Ok(value) => json_response(StatusCode::ACCEPTED, value),
            Err(error) => {
                tracing::error!(error = %error, "failed to serialize admin job");
                json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": "failed to serialize admin job"}),
                )
            }
        },
        Err(crate::cluster::AdminStartError::FingerprintBusy(profile)) => json_response(
            StatusCode::CONFLICT,
            json!({"error": format!("fingerprint job already running for {}", profile.as_str())}),
        ),
        Err(crate::cluster::AdminStartError::LeaseBusy(error)) => json_response(
            StatusCode::CONFLICT,
            json!({"error": format!("another lifecycle operation is in progress: {error}")}),
        ),
    }
}

async fn health() -> Json<Value> {
    Json(json!({
        "status": "ok",
        "version": runtime_version(),
        "git_commit": runtime_git_commit(),
        "build_number": runtime_build_number(),
    }))
}

/// runtime version。配布 bundle の build では `SIDEROSTAT_VERSION` を注入し、
/// 通常の Cargo 開発 build では crate version にフォールバックする。git commit と build
/// number もビルド時に環境変数から注入され、未設定時は "unknown" を返す（B-01/D-03）。
fn runtime_version() -> &'static str {
    option_env!("SIDEROSTAT_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
}

fn runtime_git_commit() -> &'static str {
    option_env!("SIDEROSTAT_GIT_COMMIT").unwrap_or("unknown")
}

fn runtime_build_number() -> &'static str {
    option_env!("SIDEROSTAT_BUILD_NUMBER").unwrap_or("unknown")
}

async fn ready(State(state): State<Arc<AppState>>) -> Response<Body> {
    let target = state.proxy.target_snapshot();
    let admission = state.proxy.admission().snapshot();
    let ready = target.ready && admission.state == AdmissionState::Serving;
    json_response(
        if ready {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        json!({
            "status": if ready { "ready" } else { "not_ready" },
            "target": target_name(target.target),
            "target_ready": target.ready,
            "admission": admission_state_name(admission.state),
        }),
    )
}

async fn cluster(State(state): State<Arc<AppState>>) -> Json<Value> {
    let target = state.proxy.target_snapshot();
    let admission = state.proxy.admission().snapshot();
    let solo = !state.config.cluster_enabled;
    let snapshot = state.cluster_snapshot();
    let generation = snapshot.map_or(0, |snapshot| snapshot.generation);
    let diagnostics = state.production_diagnostics().await;
    // v0.4.0 操作方針（P06 / C03）: desired / applied / epoch を GET /cluster に公開する。。
    let (desired_policy, applied_policy, policy_epoch) =
        match state.production_runtime() {
            Some(production) => {
                let policy = production.operator_policy();
                let name = serde_json::to_value(policy)
                    .and_then(|value| {
                        value.as_str().map(|s| s.to_string()).ok_or_else(|| {
                            serde_json::Error::io(std::io::Error::other("not a string"))
                        })
                    })
                    .unwrap_or_else(|_| "automatic".to_string());
                let applied = serde_json::to_value(production.applied_policy())
                    .and_then(|value| {
                        value.as_str().map(|s| s.to_string()).ok_or_else(|| {
                            serde_json::Error::io(std::io::Error::other("not a string"))
                        })
                    })
                    .unwrap_or_else(|_| "automatic".to_string());
                (name, applied, production.policy_epoch())
            }
            None => ("automatic".to_string(), "automatic".to_string(), 0),
        };
    let (control_session, children) = match &diagnostics {
        Some(diagnostics) => (
            control_session_json(&diagnostics.control_session),
            children_json(&diagnostics.children),
        ),
        None => (Value::Null, Value::Null),
    };
    Json(json!({
        "node_id": state.config.node_id,
        "role": snapshot.map_or("unknown", |snapshot| snapshot.role.name()),
        "mode": snapshot.map_or(if solo { "solo-standalone" } else { "unknown" }, |snapshot| snapshot.stable_mode.name()),
        "state": snapshot.map_or(if solo { "solo-standalone-ready" } else { "booting" }, |snapshot| snapshot.state.name()),
        "generation": generation,
        "cluster_generation": generation,
        "operation_policy": {
            "desired": desired_policy,
            "applied": applied_policy,
            "epoch": policy_epoch,
        },
        "target": target_name(target.target),
        "target_ready": target.ready,
        "admission": admission_json(admission),
        "control_session": control_session,
        "children": children,
        "peer_ingress_ready": false,
        "interface": state.config.interface,
        "active_standalone_profile": {
            "profile_id": state.config.standalone_profile_id,
            "quantization": state.config.standalone_quantization.name(),
            "speculative_support": state.config.standalone_speculative_support.name(),
            "residency": state.config.standalone_residency.name(),
        },
        "child": Value::Null,
    }))
}

async fn metrics(State(state): State<Arc<AppState>>) -> Response<Body> {
    let mut body = state.metrics.render_mode_aware(MetricSnapshot {
        node_id: &state.config.node_id,
        interface: &state.config.interface,
        target: state.proxy.target_snapshot(),
        admission: state.proxy.admission().snapshot(),
        cluster: state.cluster_snapshot(),
        peer_lease_seconds: 0.0,
        thunderbolt_ip_state: "unknown",
        discovery_results: 0,
        quantization: state.config.standalone_quantization,
        speculative_support: state.config.standalone_speculative_support,
        residency: state.config.standalone_residency,
    });
    let phase = match state
        .shutdown_phase
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        1 => Some("draining"),
        2 => Some("stopping-child"),
        3 => Some("failed"),
        _ => None,
    };
    if let Some(phase) = phase {
        body.push_str(&format!("# TYPE ds4_proxy_shutdown_phase gauge\nds4_proxy_shutdown_phase{{phase=\"{phase}\"}} 1\n"));
    }
    response_with_body(
        StatusCode::OK,
        "text/plain; version=0.0.4",
        Body::from(body),
    )
}

/// Return coordinator metrics for the worker-side monitor without exposing the coordinator's
/// loopback-only admin listener. The production runtime performs the authenticated control-plane
/// request to the coordinator and returns the Prometheus text unchanged.
async fn coordinator_metrics(State(state): State<Arc<AppState>>) -> Response<Body> {
    let production = state
        .production
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let Some(production) = production else {
        return response_with_body(
            StatusCode::SERVICE_UNAVAILABLE,
            "text/plain; charset=utf-8",
            Body::from("coordinator metrics unavailable"),
        );
    };
    if production.role() != LocalRole::Worker {
        return response_with_body(
            StatusCode::NOT_FOUND,
            "text/plain; charset=utf-8",
            Body::from("coordinator metrics are only available on a worker"),
        );
    }
    match production.fetch_coordinator_metrics().await {
        Ok(body) => response_with_body(
            StatusCode::OK,
            "text/plain; version=0.0.4",
            Body::from(body),
        ),
        Err(error) => {
            tracing::warn!(error = %error, "coordinator metrics fetch failed");
            response_with_body(
                StatusCode::SERVICE_UNAVAILABLE,
                "text/plain; charset=utf-8",
                Body::from("coordinator metrics unavailable"),
            )
        }
    }
}

fn json_response(status: StatusCode, value: Value) -> Response<Body> {
    let body = match serde_json::to_vec(&value) {
        Ok(body) => body,
        Err(error) => {
            tracing::error!(error = %error, "failed to serialize JSON response");
            br#"{"error":"failed to serialize JSON response"}"#.to_vec()
        }
    };
    response_with_body(status, "application/json", body)
}

fn response_with_body(
    status: StatusCode,
    content_type: &'static str,
    body: impl Into<Body>,
) -> Response<Body> {
    let mut response = Response::new(body.into());
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

fn admission_json(snapshot: AdmissionSnapshot) -> Value {
    json!({
        "state": admission_state_name(snapshot.state),
        "in_flight": snapshot.in_flight,
        "max_in_flight": snapshot.max_in_flight,
        "drain_generation": snapshot.drain_generation,
    })
}

fn admission_state_name(state: AdmissionState) -> &'static str {
    match state {
        AdmissionState::Serving => "serving",
        AdmissionState::Draining => "draining",
        AdmissionState::Blocked => "blocked",
    }
}

fn control_session_json(session: &ControlSessionDiagnostics) -> Value {
    json!({
        "generation": session.generation,
        "phase": distributed_phase_name(session.phase),
        "role": control_role_json(session.role),
        "peer-distributed-child-generation": session.peer_distributed_child_generation,
        "lease": lease_json(&session.lease),
    })
}

fn lease_json(lease: &LeaseDiagnostics) -> Value {
    json!({
        "valid": lease.valid,
        "expires-at-millis": lease.expires_at_millis,
        "route-scoped": lease.route_scoped,
        "peer-present": lease.peer_present,
        "peer": lease.peer.as_ref().map(peer_json).unwrap_or(Value::Null),
    })
}

fn peer_json(peer: &PeerDiagnostics) -> Value {
    json!({
        "node-id": peer.node_id,
        "role": control_role_json(peer.role),
        "generation": peer.generation,
        "mode": control_mode_json(peer.mode),
    })
}

fn children_json(children: &ChildrenDiagnostics) -> Value {
    json!({
        "standalone": children.standalone.as_ref().map(child_json).unwrap_or(Value::Null),
        "distributed-coordinator": children.distributed_coordinator.as_ref().map(child_json).unwrap_or(Value::Null),
        "distributed-worker": children.distributed_worker.as_ref().map(child_json).unwrap_or(Value::Null),
    })
}

fn child_json(child: &ChildDiagnostics) -> Value {
    json!({
        "pid": child.pid,
        "profile": child.profile,
        "generation": child.generation,
        "running": child.running,
        "ready": child.ready,
    })
}

fn control_role_json(role: ControlRole) -> Value {
    serde_json::to_value(role).unwrap_or(Value::Null)
}

fn control_mode_json(mode: ControlMode) -> Value {
    serde_json::to_value(mode).unwrap_or(Value::Null)
}

fn distributed_phase_name(phase: DistributedControlPhase) -> &'static str {
    match phase {
        DistributedControlPhase::Unpaired => "unpaired",
        DistributedControlPhase::Paired => "paired",
        DistributedControlPhase::WorkerPreparing => "worker-preparing",
        DistributedControlPhase::WorkerReady => "worker-ready",
        DistributedControlPhase::Draining => "draining",
        DistributedControlPhase::Drained => "drained",
    }
}

pub(crate) fn target_name(target: ProxyTarget) -> &'static str {
    match target {
        ProxyTarget::LocalStandalone => "local-standalone",
        ProxyTarget::Coordinator => "coordinator",
        ProxyTarget::Unavailable {
            reason: UnavailableReason::Transition,
        } => "unavailable-transition",
        ProxyTarget::Unavailable {
            reason: UnavailableReason::InconsistentStableState,
        } => "unavailable-inconsistent-state",
        ProxyTarget::Unavailable {
            reason: UnavailableReason::UnknownRoleWithoutLocalStandalone,
        } => "unavailable-unknown-role",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::to_bytes, http::Request};
    use tower::ServiceExt;

    #[cfg(target_os = "macos")]
    #[test]
    fn sigterm_interrupts_stream_and_reaps_owned_child() {
        const CHILD: &str = "SIDEROSTAT_SIGTERM_ISOLATED_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                use futures::{StreamExt, stream};
                use std::{ffi::OsString, time::Duration};

                let backend_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let backend_addr = backend_listener.local_addr().unwrap();
                let backend = tokio::spawn(async move {
                    let router = Router::new()
                        .route(
                            "/v1/models",
                            axum::routing::get(|| async { axum::Json(json!({"data":[]})) }),
                        )
                        .route(
                            "/v1/chat/completions",
                            axum::routing::any(|| async {
                                let chunks = stream::once(async {
                                    Ok::<_, std::io::Error>(bytes::Bytes::from_static(
                                        b"data: {\"choices\":[]}\n\n",
                                    ))
                                })
                                .chain(stream::pending());
                                axum::http::Response::builder()
                                    .header("content-type", "text/event-stream")
                                    .body(Body::from_stream(chunks))
                                    .unwrap()
                            }),
                        );
                    axum::serve(backend_listener, router).await.unwrap();
                });
                async fn free_port() -> std::net::SocketAddr {
                    tokio::net::TcpListener::bind("127.0.0.1:0")
                        .await
                        .unwrap()
                        .local_addr()
                        .unwrap()
                }
                let mut config = ModeAwareConfig::parse(include_str!(
                    "../contrib/macos/Resources/default-config.toml"
                ))
                .unwrap();
                config.cluster.enabled = false;
                config.cluster.node_id = format!("sigterm-test-{}", uuid::Uuid::new_v4());
                config.recovery.enabled = false;
                config.proxy.public_listen = free_port().await;
                loop {
                    config.proxy.admin_listen = free_port().await;
                    if config.proxy.admin_listen != config.proxy.public_listen
                        && config.proxy.admin_listen != backend_addr
                    {
                        break;
                    }
                }
                assert_ne!(config.proxy.public_listen, backend_addr);
                config.proxy.timeouts.stream_idle = Duration::from_secs(60);
                config.ds4.http_host = backend_addr.ip();
                config.ds4.http_port = backend_addr.port();
                let public_addr = config.proxy.public_listen;
                let admin_addr = config.proxy.admin_listen;
                let node_id = config.cluster.node_id.clone();
                let state = AppState::from_config(config.clone()).unwrap();
                let command = crate::cluster::Ds4Command {
                    executable: "/bin/sleep".into(),
                    working_directory: "/".into(),
                    argv: vec![OsString::from("10")],
                    profile: crate::cluster::Ds4Profile {
                        profile_id: "isolated-test".into(),
                        quantization: Quantization::Q2,
                        residency: Residency::Resident,
                        speculative_support: SpeculativeSupport::None,
                    },
                };
                let supervisor = Arc::new(StandaloneSupervisor::new(
                    command,
                    url::Url::parse(&format!("http://{backend_addr}/v1/models")).unwrap(),
                    Duration::from_secs(5),
                    Duration::from_millis(20),
                    Duration::from_secs(2),
                    true,
                    Arc::new(Metrics::default()),
                ));
                let mode = Arc::new(
                    ModeRuntime::spawn_ready(
                        LocalRole::Unknown,
                        state.proxy.clone(),
                        supervisor.clone(),
                        Duration::from_secs(2),
                    )
                    .await
                    .unwrap(),
                );
                let child_pid = supervisor.child_identity().await.unwrap().pid;
                state.attach_cluster(mode.cluster_handle());
                state.attach_supervisor(supervisor.clone());
                let dummy = || tokio::spawn(std::future::pending::<()>());
                let server_state = state.clone();
                let server_supervisor = supervisor.clone();
                let server = tokio::spawn(async move {
                    run_servers(
                        &config,
                        server_state,
                        None,
                        LocalRole::Unknown,
                        server_supervisor,
                        mode,
                        dummy(),
                        dummy(),
                        dummy(),
                    )
                    .await
                });
                let client = reqwest::Client::new();
                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        assert!(!server.is_finished(), "isolated server failed to bind");
                        if let Ok(response) = client
                            .get(format!("http://{admin_addr}/cluster"))
                            .send()
                            .await
                            && let Ok(snapshot) = response.json::<serde_json::Value>().await
                            && snapshot["node_id"] == node_id
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
                .unwrap();
                let response = tokio::time::timeout(
                    Duration::from_secs(3),
                    client
                        .post(format!("http://{public_addr}/v1/chat/completions"))
                        .body("{}")
                        .send(),
                )
                .await
                .unwrap()
                .unwrap();
                let mut body = response.bytes_stream();
                assert!(
                    tokio::time::timeout(Duration::from_secs(3), body.next())
                        .await
                        .unwrap()
                        .unwrap()
                        .is_ok()
                );
                assert_eq!(state.proxy.admission().snapshot().in_flight, 1);
                assert_eq!(
                    unsafe { libc::kill(child_pid as i32, 0) },
                    0,
                    "owned test child must be alive before SIGTERM"
                );
                // The signal targets only this isolated test process, never an installed service.
                let stopped_at = tokio::time::Instant::now();
                assert_eq!(
                    unsafe { libc::kill(std::process::id() as i32, libc::SIGTERM) },
                    0
                );
                let event = tokio::time::timeout(Duration::from_secs(3), body.next())
                    .await
                    .expect("SIGTERM must interrupt the stalled request")
                    .unwrap()
                    .unwrap();
                assert!(
                    String::from_utf8_lossy(&event).contains("\"code\":\"stream_interrupted\"")
                );
                assert!(
                    tokio::time::timeout(Duration::from_secs(3), body.next())
                        .await
                        .unwrap()
                        .is_none()
                );
                tokio::time::timeout(Duration::from_secs(4), server)
                    .await
                    .expect("SIGTERM must finish cleanup")
                    .unwrap()
                    .unwrap();
                assert!(supervisor.child_identity().await.is_none());
                assert_eq!(unsafe { libc::kill(child_pid as i32, 0) }, -1);
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::ESRCH)
                );
                assert!(stopped_at.elapsed() < Duration::from_secs(5));
                backend.abort();
                println!("sigterm-stream-interrupted-and-owned-child-reaped");
            });
            return;
        }
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::tests::sigterm_interrupts_stream_and_reaps_owned_child",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("isolated SIGTERM test exceeded 30 seconds");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "isolated test failed: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout)
                .contains("sigterm-stream-interrupted-and-owned-child-reaped")
        );
    }

    struct TestAdminExecutor;

    impl AdminExecutor for TestAdminExecutor {
        fn execute(&self, action: AdminAction) -> AdminFuture {
            Box::pin(async move {
                if matches!(action, AdminAction::Fingerprint { .. }) {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Ok(json!({"executed": true}))
            })
        }
    }

    #[tokio::test]
    async fn restart_interrupts_stalled_sse_before_waiting_for_public_drain() {
        use futures::{StreamExt, stream};
        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = backend.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let router = Router::new().route(
                "/v1/chat/completions",
                axum::routing::any(|| async {
                    let chunks = stream::once(async {
                        Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"data: first\n\n"))
                    })
                    .chain(stream::pending());
                    let mut response = axum::http::Response::new(Body::from_stream(chunks));
                    response.headers_mut().insert(
                        "content-type",
                        axum::http::HeaderValue::from_static("text/event-stream"),
                    );
                    response
                }),
            );
            axum::serve(backend, router).await.unwrap();
        });
        let mut state = test_state(false);
        let upstream = url::Url::parse(&format!("http://{addr}")).unwrap();
        let proxy = Arc::new(
            ModeAwareProxyState::new(
                upstream.clone(),
                upstream,
                ModeAwareProxyOptions {
                    max_in_flight: 1,
                    request_body_limit_bytes: 4096,
                    response_header_timeout: std::time::Duration::from_secs(1),
                    first_body_byte_timeout: std::time::Duration::from_secs(1),
                    stream_idle_timeout: std::time::Duration::from_secs(30),
                    connect_timeout: std::time::Duration::from_secs(1),
                },
            )
            .unwrap(),
        );
        proxy.set_target(ProxyTarget::LocalStandalone, true);
        proxy.admission().start_serving();
        Arc::get_mut(&mut state).unwrap().proxy = proxy.clone();
        let response = crate::proxy::forward_mode_aware(
            proxy.clone(),
            crate::proxy::ProxyRequestContext {
                ingress: crate::proxy::ProxyIngress::Public,
                peer: "127.0.0.1:1234".parse().unwrap(),
                hop: 0,
            },
            Request::get("/v1/chat/completions")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let mut body = response.into_body().into_data_stream();
        assert_eq!(body.next().await.unwrap().unwrap(), "data: first\n\n");
        state.request_graceful_restart();
        let next = tokio::time::timeout(std::time::Duration::from_secs(1), body.next())
            .await
            .expect("restart must interrupt the stalled stream")
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&next).contains("\"error\""));
        assert!(body.next().await.is_none());
        assert_eq!(proxy.admission().snapshot().in_flight, 0);
        server.abort();
    }

    #[tokio::test]
    async fn shutdown_notification_reaches_both_listeners() {
        let (sender, receiver) = tokio::sync::watch::channel(false);
        let public = tokio::spawn(shutdown_requested(receiver.clone()));
        let admin = tokio::spawn(shutdown_requested(receiver));
        tokio::task::yield_now().await;

        sender.send_replace(true);

        tokio::time::timeout(std::time::Duration::from_secs(1), public)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), admin)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn graceful_restart_owner_is_distributed_when_production_runtime_exists() {
        assert_eq!(
            graceful_restart_owner(true),
            GracefulRestartOwner::Distributed
        );
        assert_eq!(
            graceful_restart_owner(false),
            GracefulRestartOwner::Standalone
        );
    }

    #[test]
    fn role_change_restart_does_not_exit_before_cleanup() {
        const CHILD: &str = "SIDEROSTAT_ROLE_RESTART_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                let notification = Arc::new(tokio::sync::Notify::new());
                let notified = notification.notified();
                spawn_process_restart(notification.clone());
                tokio::time::timeout(std::time::Duration::from_secs(1), notified)
                    .await
                    .unwrap();
                println!("role-restart-cleanup-can-run");
            });
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::tests::role_change_restart_does_not_exit_before_cleanup",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("role-restart-cleanup-can-run"),
            "role change exited before cleanup: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[test]
    fn new_shutdown_clears_previous_failure_phase() {
        let state = test_state(true);
        state
            .shutdown_phase
            .store(3, std::sync::atomic::Ordering::SeqCst);
        state.request_graceful_restart();
        assert_eq!(
            state
                .shutdown_phase
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[tokio::test]
    async fn failure_phase_does_not_reopen_mutations_during_server_shutdown() {
        let state = test_state(true);
        state
            .shutdown_phase
            .store(3, std::sync::atomic::Ordering::SeqCst);
        state
            .server_shutting_down
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let request = Request::post("/cluster/reconcile")
            .header("authorization", format!("Bearer {}", "03".repeat(32)))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            admin_router(state).oneshot(request).await.unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn failed_manual_restart_exposes_failure_without_disabling_retry() {
        let state = test_state(true);
        let response =
            perform_graceful_restart(&state, None, None, std::time::Duration::from_millis(50))
                .await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let router = admin_router(state.clone());
        let response = router
            .clone()
            .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        assert!(
            String::from_utf8_lossy(&body).contains("ds4_proxy_shutdown_phase{phase=\"failed\"} 1")
        );
        let request = Request::post("/cluster/reconcile")
            .header("authorization", format!("Bearer {}", "03".repeat(32)))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router.oneshot(request).await.unwrap().status(),
            StatusCode::ACCEPTED
        );
    }

    #[tokio::test]
    async fn child_cleanup_waits_for_previously_accepted_admin_handler() {
        let state = test_state(true);
        let entered = Arc::new(tokio::sync::Notify::new());
        let finish = Arc::new(tokio::sync::Notify::new());
        let router = Router::new()
            .route(
                "/held",
                axum::routing::post({
                    let entered = entered.clone();
                    let finish = finish.clone();
                    move || async move {
                        entered.notify_one();
                        finish.notified().await;
                        StatusCode::OK
                    }
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                reject_shutdown_mutations,
            ));
        let entered_future = entered.notified();
        let request = tokio::spawn(async move {
            router
                .oneshot(Request::post("/held").body(Body::empty()).unwrap())
                .await
                .unwrap()
        });
        entered_future.await;
        state.request_graceful_restart();
        let (admin_shutdown, _) = tokio::sync::watch::channel(false);
        let (cleanup_tx, mut cleanup_rx) = tokio::sync::oneshot::channel();
        let state2 = state.clone();
        let cleanup = tokio::spawn(async move {
            finish_child_cleanup(
                &state2,
                async move {
                    let _ = cleanup_tx.send(());
                    Ok(())
                },
                &admin_shutdown,
            )
            .await
            .unwrap();
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut cleanup_rx)
                .await
                .is_err()
        );
        finish.notify_one();
        assert_eq!(request.await.unwrap().status(), StatusCode::OK);
        tokio::time::timeout(std::time::Duration::from_secs(2), cleanup_rx)
            .await
            .unwrap()
            .unwrap();
        cleanup.await.unwrap();
    }

    #[tokio::test]
    async fn stalled_admin_job_reports_shutdown_failure_without_stopping_child() {
        struct NeverFinishes;
        impl AdminExecutor for NeverFinishes {
            fn execute(&self, _: AdminAction) -> AdminFuture {
                Box::pin(async {
                    std::future::pending::<()>().await;
                    Ok(json!({}))
                })
            }
        }
        let mut state = test_state(true);
        Arc::get_mut(&mut state).unwrap().default_drain_timeout =
            std::time::Duration::from_millis(50);
        let admin = AdminController::new(vec![3; 32], Arc::new(NeverFinishes)).unwrap();
        state.attach_admin(admin.clone());
        admin.start(AdminAction::Promote).unwrap();
        state.request_graceful_restart();
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let called2 = called.clone();
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            finish_child_cleanup(
                &state,
                async move {
                    called2.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                },
                &shutdown,
            ),
        )
        .await;
        assert!(result.is_ok(), "cleanup wait must be bounded");
        assert!(result.unwrap().is_err());
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!*receiver.borrow());
        assert_eq!(
            state
                .shutdown_phase
                .load(std::sync::atomic::Ordering::SeqCst),
            3
        );
    }

    #[tokio::test]
    async fn child_cleanup_waits_for_previously_accepted_admin_job() {
        struct BlockingExecutor {
            started: Arc<tokio::sync::Notify>,
            finish: Arc<tokio::sync::Notify>,
        }
        impl AdminExecutor for BlockingExecutor {
            fn execute(&self, _: AdminAction) -> AdminFuture {
                let started = self.started.clone();
                let finish = self.finish.clone();
                Box::pin(async move {
                    started.notify_one();
                    finish.notified().await;
                    Ok(json!({}))
                })
            }
        }
        let state = test_state(true);
        let started = Arc::new(tokio::sync::Notify::new());
        let finish = Arc::new(tokio::sync::Notify::new());
        let admin = AdminController::new(
            vec![3; 32],
            Arc::new(BlockingExecutor {
                started: started.clone(),
                finish: finish.clone(),
            }),
        )
        .unwrap();
        state.attach_admin(admin.clone());
        let started_future = started.notified();
        admin.start(AdminAction::Promote).unwrap();
        started_future.await;
        state.request_graceful_restart();
        let (admin_shutdown, _) = tokio::sync::watch::channel(false);
        let (cleanup_started_tx, mut cleanup_started_rx) = tokio::sync::oneshot::channel();
        let state2 = state.clone();
        let cleanup = tokio::spawn(async move {
            finish_child_cleanup(
                &state2,
                async move {
                    let _ = cleanup_started_tx.send(());
                    Ok(())
                },
                &admin_shutdown,
            )
            .await
            .unwrap();
        });
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                &mut cleanup_started_rx
            )
            .await
            .is_err()
        );
        finish.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(2), cleanup_started_rx)
            .await
            .unwrap()
            .unwrap();
        cleanup.await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_cleanup_retries_have_one_owner() {
        let state = test_state(true);
        state
            .server_shutting_down
            .store(true, std::sync::atomic::Ordering::SeqCst);
        state
            .shutdown_phase
            .store(3, std::sync::atomic::Ordering::SeqCst);
        let router = admin_router(state.clone());
        let request = || {
            Request::post("/admin/restart")
                .header("authorization", format!("Bearer {}", "03".repeat(32)))
                .body(Body::empty())
                .unwrap()
        };
        let (a, b) = tokio::join!(router.clone().oneshot(request()), router.oneshot(request()));
        let statuses = [a.unwrap().status(), b.unwrap().status()];
        assert_eq!(
            statuses
                .iter()
                .filter(|&&status| status == StatusCode::ACCEPTED)
                .count(),
            1
        );
        assert!(
            statuses.iter().any(|&status| status == StatusCode::CONFLICT
                || status == StatusCode::SERVICE_UNAVAILABLE)
        );
        assert_eq!(
            state
                .shutdown_phase
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[test]
    fn restart_notification_and_server_shutdown_are_serialized() {
        let state = test_state(true);
        let gate = state.shutdown_phase_lock.lock().unwrap();
        let worker_state = state.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            worker_state.request_graceful_restart();
            done_tx.send(()).unwrap();
        });
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err()
        );
        state
            .server_shutting_down
            .store(true, std::sync::atomic::Ordering::SeqCst);
        state
            .shutdown_phase
            .store(3, std::sync::atomic::Ordering::SeqCst);
        drop(gate);
        done_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        worker.join().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                state.cleanup_retry_requested.notified(),
            )
            .await
            .unwrap();
        });
        assert_eq!(
            state
                .shutdown_phase
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[tokio::test]
    async fn late_manual_restart_preserves_failed_owner_phase() {
        let state = test_state(true);
        state
            .server_shutting_down
            .store(true, std::sync::atomic::Ordering::SeqCst);
        state
            .shutdown_phase
            .store(3, std::sync::atomic::Ordering::SeqCst);
        let outcome =
            graceful_restart_sequence(&state, None, None, std::time::Duration::from_millis(100))
                .await;
        assert!(matches!(outcome, GracefulRestartOutcome::ChildStopFailed));
        assert_eq!(
            state
                .shutdown_phase
                .load(std::sync::atomic::Ordering::SeqCst),
            3
        );
    }

    #[tokio::test]
    async fn late_manual_restart_success_wakes_failed_shutdown_owner() {
        let state = test_state(true);
        state
            .server_shutting_down
            .store(true, std::sync::atomic::Ordering::SeqCst);
        state
            .shutdown_phase
            .store(3, std::sync::atomic::Ordering::SeqCst);
        let retry = state.cleanup_retry_requested.notified();
        state.request_graceful_restart();
        tokio::time::timeout(std::time::Duration::from_millis(100), retry)
            .await
            .expect("cleanup owner must wake");
        assert_eq!(
            state
                .shutdown_phase
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[tokio::test]
    async fn old_restart_notification_does_not_trigger_cleanup_retry() {
        let state = test_state(true);
        state.restart_requested.notify_one();
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(50),
                state.cleanup_retry_requested.notified()
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn cleanup_retry_only_signals_the_shutdown_owner() {
        let state = test_state(true);
        state
            .server_shutting_down
            .store(true, std::sync::atomic::Ordering::SeqCst);
        state
            .shutdown_phase
            .store(3, std::sync::atomic::Ordering::SeqCst);
        let notified = state.cleanup_retry_requested.notified();
        let request = Request::post("/admin/restart")
            .header("authorization", format!("Bearer {}", "03".repeat(32)))
            .body(Body::empty())
            .unwrap();
        let response = admin_router(state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        tokio::time::timeout(std::time::Duration::from_secs(1), notified)
            .await
            .unwrap();
        assert_eq!(
            state
                .shutdown_phase
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[tokio::test]
    async fn failed_child_cleanup_keeps_admin_available_for_recovery() {
        let state = test_state(true);
        let (admin_shutdown, admin_rx) = tokio::sync::watch::channel(false);
        let error = finish_child_cleanup(
            &state,
            async { anyhow::bail!("child stop failed") },
            &admin_shutdown,
        )
        .await;
        assert!(error.is_err());
        assert!(!*admin_rx.borrow());
        let response = admin_router(state.clone())
            .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        assert!(
            String::from_utf8_lossy(&body).contains("ds4_proxy_shutdown_phase{phase=\"failed\"} 1")
        );
    }

    #[tokio::test]
    async fn admin_metrics_remain_available_until_child_cleanup_finishes() {
        let state = test_state(true);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (admin_shutdown, admin_rx) = tokio::sync::watch::channel(false);
        let router = admin_router(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(shutdown_requested(admin_rx))
                .await
                .unwrap();
        });
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        let cleanup_state = state.clone();
        let cleanup = tokio::spawn(async move {
            finish_child_cleanup(
                &cleanup_state,
                async move {
                    started_tx.send(()).unwrap();
                    finish_rx.await.unwrap();
                    Ok(())
                },
                &admin_shutdown,
            )
            .await
            .unwrap();
        });
        started_rx.await.unwrap();
        let client = reqwest::Client::new();
        let body = client
            .get(format!("http://{address}/metrics"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(body.contains("ds4_proxy_shutdown_phase{phase=\"stopping-child\"} 1"));
        assert!(!server.is_finished());
        finish_tx.send(()).unwrap();
        cleanup.await.unwrap();
        server.await.unwrap();
        assert!(
            client
                .get(format!("http://{address}/metrics"))
                .send()
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn shutdown_rejects_new_admin_mutations_but_preserves_metrics() {
        let state = test_state(true);
        state.request_graceful_restart();
        let router = admin_router(state);
        let request = Request::post("/cluster/reconcile")
            .header("authorization", format!("Bearer {}", "03".repeat(32)))
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let response = router
            .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn restart_request_exposes_shutdown_progress_in_local_metrics() {
        let state = test_state(true);
        state.request_graceful_restart();
        let response = metrics(State(state)).await;
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("ds4_proxy_shutdown_phase{phase=\"draining\"} 1"));
    }

    #[tokio::test]
    async fn graceful_restart_can_signal_server_shutdown_without_process_exit() {
        let state = test_state(true);
        let notified = state.restart_requested.notified();

        state.request_graceful_restart();

        tokio::time::timeout(std::time::Duration::from_secs(1), notified)
            .await
            .expect("graceful restart signal should reach the server loop");
    }

    fn test_state(serving: bool) -> Arc<AppState> {
        let proxy = Arc::new(
            ModeAwareProxyState::new(
                url::Url::parse("http://127.0.0.1:8000").unwrap(),
                url::Url::parse("http://10.99.0.1:18082").unwrap(),
                ModeAwareProxyOptions {
                    max_in_flight: 1,
                    request_body_limit_bytes: 4096,
                    response_header_timeout: std::time::Duration::from_secs(1),
                    first_body_byte_timeout: std::time::Duration::from_secs(1),
                    stream_idle_timeout: std::time::Duration::from_secs(1),
                    connect_timeout: std::time::Duration::from_secs(1),
                },
            )
            .unwrap(),
        );
        if serving {
            proxy.set_target(ProxyTarget::LocalStandalone, true);
            proxy.admission().start_serving();
        }
        let state = Arc::new(AppState {
            config: Arc::new(AppConfig {
                public_listen: "127.0.0.1:18080".parse().unwrap(),
                admin_listen: "127.0.0.1:18081".parse().unwrap(),
                node_id: "test-node".into(),
                cluster_enabled: false,
                interface: "bridge0".into(),
                standalone_profile_id: "test-profile".into(),
                standalone_quantization: Quantization::Q2Q4,
                standalone_speculative_support: SpeculativeSupport::None,
                standalone_residency: Residency::SsdStreaming,
            }),
            proxy,
            metrics: Arc::new(Metrics::default()),
            jobs: std::sync::Mutex::new(crate::manager::jobs::JobJournal::new()),
            cluster: RwLock::new(None),
            admin: RwLock::new(None),
            production: RwLock::new(None),
            supervisor: RwLock::new(None),
            notification_service: RwLock::new(None),
            recovery: RecoveryService::new(),
            recovery_config: RecoveryConfig::default(),
            graceful_restart_in_progress: std::sync::atomic::AtomicBool::new(false),
            restart_requested: Arc::new(tokio::sync::Notify::new()),
            cleanup_retry_requested: tokio::sync::Notify::new(),
            shutdown_phase: std::sync::atomic::AtomicU8::new(0),
            server_shutting_down: std::sync::atomic::AtomicBool::new(false),
            shutdown_phase_lock: std::sync::Mutex::new(()),
            shutdown_gate: tokio::sync::RwLock::new(()),
            default_drain_timeout: std::time::Duration::from_millis(5000),
        });
        state.attach_admin(AdminController::new(vec![3; 32], Arc::new(TestAdminExecutor)).unwrap());
        state
    }

    #[derive(Clone, Default)]
    struct NotificationLog(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for NotificationLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn recovery_notification_helpers_use_the_attached_service() {
        let state = test_state(true);
        state.attach_notification_service(Arc::new(std::sync::Mutex::new(
            DesktopNotificationService::new(Arc::new(crate::notify::NoopNotifier)),
        )));
        let log = NotificationLog::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer({
                let log = log.clone();
                move || log.clone()
            })
            .with_max_level(tracing::Level::INFO)
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            notify_recovery_started(&state, "recovery-42", 101);
            notify_recovery_completed(&state, "recovery-42", 102);
            notify_recovery_failed(&state, "recovery-42", "canary-failed");
        });

        let output = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(output.contains("notification-recovery-epoch-started"));
        assert!(output.contains("notification-recovery-epoch-completed"));
        assert!(output.contains("notification-recovery-epoch-failed"));
    }

    /// Attach a standalone supervisor so `/admin/restart` sees an owned DS4
    /// child owner (C-04a). The command is never spawned by these tests; it
    /// only needs to satisfy `StandaloneSupervisor::new`'s construction.
    fn attach_test_supervisor(state: &Arc<AppState>) {
        use crate::cluster::Ds4Command;
        use std::ffi::OsString;
        let command = Ds4Command {
            executable: std::path::PathBuf::from("/bin/sleep"),
            working_directory: std::path::PathBuf::from("/"),
            argv: vec![OsString::from("3600")],
            profile: crate::cluster::Ds4Profile {
                profile_id: "test-profile".into(),
                quantization: Quantization::Q2Q4,
                residency: Residency::SsdStreaming,
                speculative_support: crate::config::SpeculativeSupport::None,
            },
        };
        let supervisor = Arc::new(StandaloneSupervisor::new(
            command,
            url::Url::parse("http://127.0.0.1:8000/v1/models").unwrap(),
            std::time::Duration::from_secs(30),
            std::time::Duration::from_millis(250),
            std::time::Duration::from_secs(5),
            false,
            Arc::new(Metrics::default()),
        ));
        state.attach_supervisor(supervisor);
    }

    async fn get(state: Arc<AppState>, path: &'static str) -> (StatusCode, String) {
        let response = admin_router(state)
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    async fn post(
        state: Arc<AppState>,
        path: &'static str,
        token: Option<&str>,
        body: &'static str,
    ) -> (StatusCode, String) {
        let mut request = Request::post(path).header("content-type", "application/json");
        if let Some(token) = token {
            request = request.header("authorization", token);
        }
        let response = admin_router(state)
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    async fn get_with_token(
        state: Arc<AppState>,
        path: &'static str,
        token: &str,
    ) -> (StatusCode, String) {
        let response = admin_router(state)
            .oneshot(
                Request::get(path)
                    .header("authorization", token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    fn test_admin_token() -> String {
        format!("Bearer {}", crate::cluster::encode_token(&[3; 32]))
    }

    #[tokio::test]
    async fn recovery_endpoint_authenticates_and_applies_role_gate_read_only() {
        let state = test_state(true);
        let body = r#"{
            "reason":"throughput-degraded",
            "trigger":"manual-canary-failure",
            "idempotency_key":"app-test"
        }"#;
        let (unauthorized, _) = post(state.clone(), "/cluster/recover-degraded", None, body).await;
        assert_eq!(unauthorized, StatusCode::UNAUTHORIZED);

        let token = test_admin_token();
        let (suppressed, response) = post(
            state.clone(),
            "/cluster/recover-degraded",
            Some(&token),
            body,
        )
        .await;
        assert_eq!(suppressed, StatusCode::CONFLICT);
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["state"], "suppressed");
        assert_eq!(response["failure_reason"], "not_coordinator");
        assert!(!state.recovery.has_active_job());
    }

    #[tokio::test]
    async fn recovery_endpoint_rejects_unknown_fields_and_stale_ids() {
        let state = test_state(true);
        let token = test_admin_token();
        let (bad_request, _) = post(
            state.clone(),
            "/cluster/recover-degraded",
            Some(&token),
            r#"{
                "reason":"throughput-degraded",
                "trigger":"manual-canary-failure",
                "idempotency_key":"app-test",
                "prompt":"must-not-be-accepted"
            }"#,
        )
        .await;
        assert_eq!(bad_request, StatusCode::BAD_REQUEST);

        let (stale, response) = get_with_token(
            state.clone(),
            "/cluster/recover-degraded/00000000-0000-4000-8000-000000000000",
            &token,
        )
        .await;
        assert_eq!(stale, StatusCode::NOT_FOUND);
        assert_eq!(
            serde_json::from_str::<Value>(&response).unwrap()["error"],
            "recovery_not_found"
        );

        let (invalid, _) =
            get_with_token(state, "/cluster/recover-degraded/not-a-uuid", &token).await;
        assert_eq!(invalid, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn basic_admin_endpoints_report_serving_solo_state() {
        let state = test_state(true);
        let (health_status, health_body) = get(state.clone(), "/healthz").await;
        let (ready_status, ready_body) = get(state.clone(), "/readyz").await;
        let (cluster_status, cluster_body) = get(state.clone(), "/cluster").await;
        let (metrics_status, metrics_body) = get(state, "/metrics").await;

        assert_eq!(health_status, StatusCode::OK);
        let health: Value = serde_json::from_str(&health_body).unwrap();
        assert_eq!(health["status"], "ok");
        assert_eq!(health["version"], runtime_version());
        assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
        assert!(health["git_commit"].is_string());
        assert!(health["build_number"].is_string());
        assert_eq!(ready_status, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<Value>(&ready_body).unwrap()["target"],
            "local-standalone"
        );
        assert_eq!(cluster_status, StatusCode::OK);
        let cluster: Value = serde_json::from_str(&cluster_body).unwrap();
        assert_eq!(cluster["mode"], "solo-standalone");
        assert_eq!(
            cluster["active_standalone_profile"]["profile_id"],
            "test-profile"
        );
        assert_eq!(metrics_status, StatusCode::OK);
        assert!(metrics_body.contains("ds4_proxy_target_ready{target=\"local-standalone\"} 1"));
    }

    #[tokio::test]
    async fn diagnostic_snapshot_capture_is_read_only_and_redaction_safe() {
        let state = test_state(true);
        let recovery_id = uuid::Uuid::new_v4();
        let snapshot = state.diagnostic_snapshot(recovery_id).await.unwrap();
        let value = serde_json::to_value(&snapshot).unwrap();

        assert_eq!(value["recovery_id"], recovery_id.to_string());
        assert_eq!(value["cluster"]["state"], "booting");
        assert_eq!(value["admission"]["state"], "serving");
        assert_eq!(value["network"]["interface"], "bridge0");
        assert!(value.get("prompt").is_none());
        assert!(value.get("response").is_none());
        assert!(value.get("deployment_id").is_none());
    }

    #[tokio::test]
    async fn readyz_returns_503_when_target_is_blocked() {
        let (status, body) = get(test_state(false), "/readyz").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["status"], "not_ready");
        assert_eq!(body["admission"], "blocked");
    }

    #[tokio::test]
    async fn cluster_endpoint_reports_manual_restart_state() {
        let state = test_state(false);
        let (handle, task) = crate::cluster::spawn_state_machine(
            crate::cluster::ClusterSnapshot::booting_at(LocalRole::Unknown, 12),
            2,
        );
        handle
            .apply(crate::cluster::ClusterEvent {
                expected_generation: 12,
                kind: crate::cluster::ClusterEventKind::RequireManualIntervention,
                tp_session: None,
            })
            .await
            .unwrap();
        state.attach_cluster(handle);
        let (_, body) = get(state, "/cluster").await;
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["state"], "manual-intervention-required");
        assert_eq!(body["generation"], 13);
        task.abort();
    }

    #[tokio::test]
    async fn cluster_endpoint_exposes_diagnostic_fields_without_production_runtime() {
        let state = test_state(true);
        let (_, body) = get(state, "/cluster").await;
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["generation"], body["cluster_generation"]);
        assert_eq!(body["control_session"], Value::Null);
        assert_eq!(body["children"], Value::Null);
    }

    #[test]
    fn diagnostics_serialize_to_contract_shape() {
        let diagnostics = crate::cluster::ProductionDiagnostics {
            control_session: ControlSessionDiagnostics {
                generation: 7,
                phase: DistributedControlPhase::WorkerPreparing,
                role: ControlRole::Coordinator,
                lease: LeaseDiagnostics {
                    valid: true,
                    expires_at_millis: Some(1_770_000_000_000_u64),
                    route_scoped: true,
                    peer_present: true,
                    peer: Some(PeerDiagnostics {
                        node_id: "worker-node".into(),
                        role: ControlRole::Worker,
                        generation: 7,
                        mode: ControlMode::DistributedLayerParallel,
                    }),
                },
                peer_distributed_child_generation: Some(12),
            },
            children: ChildrenDiagnostics {
                standalone: Some(ChildDiagnostics {
                    pid: Some(1234),
                    profile: Some("standalone".into()),
                    generation: Some(12),
                    running: true,
                    ready: Some(true),
                }),
                distributed_coordinator: Some(ChildDiagnostics {
                    pid: Some(5678),
                    profile: Some("distributed".into()),
                    generation: Some(12),
                    running: true,
                    ready: None,
                }),
                distributed_worker: None,
            },
        };

        let session = control_session_json(&diagnostics.control_session);
        assert_eq!(session["generation"], 7);
        assert_eq!(session["phase"], "worker-preparing");
        assert_eq!(session["role"], "coordinator");
        assert_eq!(session["lease"]["valid"], true);
        assert_eq!(session["lease"]["expires-at-millis"], 1_770_000_000_000_i64);
        assert_eq!(session["lease"]["route-scoped"], true);
        assert_eq!(session["lease"]["peer-present"], true);
        assert_eq!(session["lease"]["peer"]["node-id"], "worker-node");
        assert_eq!(session["lease"]["peer"]["role"], "worker");
        assert_eq!(session["lease"]["peer"]["generation"], 7);
        assert_eq!(session["peer-distributed-child-generation"], 12);
        assert_eq!(
            session["lease"]["peer"]["mode"],
            "distributed-layer-parallel"
        );

        let children = children_json(&diagnostics.children);
        assert_eq!(children["standalone"]["pid"], 1234);
        assert_eq!(children["standalone"]["profile"], "standalone");
        assert_eq!(children["standalone"]["generation"], 12);
        assert_eq!(children["standalone"]["running"], true);
        assert_eq!(children["standalone"]["ready"], true);
        assert_eq!(children["distributed-coordinator"]["pid"], 5678);
        assert_eq!(children["distributed-coordinator"]["running"], true);
        // Distributed children omit the `ready` field.
        assert!(children["distributed-coordinator"]["ready"].is_null());
        assert_eq!(children["distributed-worker"], Value::Null);
    }

    #[tokio::test]
    async fn mutations_require_bearer_token_and_return_async_job() {
        let state = test_state(true);
        let (missing, _) = post(state.clone(), "/cluster/reconcile", None, "{}").await;
        let (wrong, _) = post(
            state.clone(),
            "/cluster/reconcile",
            Some("Bearer deadbeef"),
            "{}",
        )
        .await;
        let token = format!("Bearer {}", crate::cluster::encode_token(&[3; 32]));
        for (path, body) in [
            ("/cluster/reconcile", "{}"),
            ("/cluster/pair", "{}"),
            ("/cluster/promote", "{}"),
            ("/cluster/demote", r#"{"reason":"operator"}"#),
            ("/cluster/restart", "{}"),
        ] {
            let (status, body) = post(state.clone(), path, Some(&token), body).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{path}: {body}");
            let body: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["state"], "running");
            let job_id = body["job_id"].as_str().unwrap().to_string();
            // P02 / C03: lifecycle 操作は単一オーナー lease で排他される。次の操作を
            // 投げる前に現在の job が terminal になるのを待つ（各 job の認証+非同期形状を検証）。。
            wait_for_job(&state, &job_id).await;
        }
        assert_eq!(missing, StatusCode::UNAUTHORIZED);
        assert_eq!(wrong, StatusCode::UNAUTHORIZED);

        let (malformed_unauthorized, _) =
            post(state, "/cluster/fingerprint", None, "not-json").await;
        assert_eq!(malformed_unauthorized, StatusCode::UNAUTHORIZED);
    }

    /// job が terminal（complete/failed）になるのを待つ。P02 の lease 解放を確認するために
    /// 用いる。。。
    async fn wait_for_job(state: &Arc<AppState>, job_id: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let done = state
                .admin_controller()
                .and_then(|admin| admin.job(job_id))
                .map(|job| {
                    matches!(
                        job.state,
                        crate::cluster::AdminJobState::Complete
                            | crate::cluster::AdminJobState::Failed
                    )
                })
                .unwrap_or(false);
            if done {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "job {job_id} did not reach terminal state in time"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn duplicate_fingerprint_for_same_profile_is_rejected() {
        let state = test_state(true);
        let token = format!("Bearer {}", crate::cluster::encode_token(&[3; 32]));
        let (first, _) = post(
            state.clone(),
            "/cluster/fingerprint",
            Some(&token),
            r#"{"profile":"standalone"}"#,
        )
        .await;
        let (duplicate, _) = post(
            state,
            "/cluster/fingerprint",
            Some(&token),
            r#"{"profile":"standalone"}"#,
        )
        .await;
        assert_eq!(first, StatusCode::ACCEPTED);
        assert_eq!(duplicate, StatusCode::CONFLICT);
    }

    #[test]
    fn peer_ingress_bind_is_coordinator_only_and_address_scoped() {
        let coordinator = std::net::IpAddr::from([10, 99, 0, 1]);
        let listen = SocketAddr::new(coordinator, 18082);
        assert!(validate_peer_ingress_bind(LocalRole::Coordinator, listen, coordinator).is_ok());
        assert!(validate_peer_ingress_bind(LocalRole::Worker, listen, coordinator).is_err());
        assert!(
            validate_peer_ingress_bind(
                LocalRole::Coordinator,
                "0.0.0.0:18082".parse().unwrap(),
                coordinator,
            )
            .is_err()
        );
    }

    fn recovery_test_diagnostics(
        local_child_generation: u64,
        peer_child_generation: Option<u64>,
    ) -> crate::cluster::ProductionDiagnostics {
        crate::cluster::ProductionDiagnostics {
            control_session: ControlSessionDiagnostics {
                generation: 1112,
                phase: DistributedControlPhase::WorkerReady,
                role: ControlRole::Coordinator,
                lease: LeaseDiagnostics {
                    valid: true,
                    expires_at_millis: Some(1_770_000_000_000_u64),
                    route_scoped: true,
                    peer_present: true,
                    peer: Some(PeerDiagnostics {
                        node_id: "worker-node".into(),
                        role: ControlRole::Worker,
                        // The control-session generation remains stable across a
                        // recovery and must not stand in for the worker child generation.
                        generation: 1112,
                        mode: ControlMode::DistributedLayerParallel,
                    }),
                },
                peer_distributed_child_generation: peer_child_generation,
            },
            children: ChildrenDiagnostics {
                standalone: None,
                distributed_coordinator: Some(ChildDiagnostics {
                    pid: Some(local_child_generation as u32),
                    profile: Some("distributed-layer-parallel-coordinator".into()),
                    generation: Some(local_child_generation),
                    running: true,
                    ready: None,
                }),
                distributed_worker: None,
            },
        }
    }

    #[test]
    fn recovery_children_replaced_uses_peer_child_generation_not_control_generation() {
        let before = recovery_test_diagnostics(1124, Some(592));
        let after = recovery_test_diagnostics(1130, Some(598));

        assert!(recovery_children_replaced(&before, &after));
    }

    // ---- C-04a: `/admin/restart` route, auth, body parse, duplicate guard ----

    async fn post_admin_restart(
        state: Arc<AppState>,
        token: Option<&str>,
        body: &str,
    ) -> (StatusCode, String) {
        let mut request =
            Request::post("/admin/restart").header("content-type", "application/json");
        if let Some(token) = token {
            request = request.header("authorization", token);
        }
        let response = admin_router(state)
            .oneshot(request.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn graceful_restart_requires_bearer_token() {
        let state = test_state(true);
        attach_test_supervisor(&state);
        let (missing, missing_body) = post_admin_restart(state.clone(), None, "").await;
        let (wrong, _) = post_admin_restart(state.clone(), Some("Bearer deadbeef"), "").await;
        assert_eq!(missing, StatusCode::UNAUTHORIZED);
        assert!(missing_body.contains("unauthorized"));
        assert_eq!(wrong, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn resolve_drain_timeout_uses_default_when_body_omitted() {
        let default = std::time::Duration::from_millis(5000);
        // body 省略時は cluster stop timeout (test では 5000ms) を既定値にする。
        let timeout = resolve_drain_timeout(&Bytes::new(), default).unwrap();
        assert_eq!(timeout, default);
    }

    #[test]
    fn resolve_drain_timeout_uses_requested_value_when_present() {
        let default = std::time::Duration::from_millis(5000);
        let body = Bytes::from(r#"{"drain_timeout_ms": 12000}"#);
        let timeout = resolve_drain_timeout(&body, default).unwrap();
        assert_eq!(timeout, std::time::Duration::from_millis(12000));
    }

    #[test]
    fn resolve_drain_timeout_rejects_malformed_or_unknown_body_fields() {
        let default = std::time::Duration::from_millis(5000);
        let malformed = resolve_drain_timeout(&Bytes::from("not-json"), default);
        let unknown = resolve_drain_timeout(
            &Bytes::from(r#"{"drain_timeout_ms": 1000, "surprise": true}"#),
            default,
        );
        assert!(malformed.is_err());
        assert!(unknown.is_err());
    }

    #[tokio::test]
    async fn duplicate_graceful_restart_is_rejected_while_one_is_in_progress() {
        let state = test_state(true);
        attach_test_supervisor(&state);
        // 進行中フラグを直接立てて、handler が重複を 409 で拒否することを確認する。
        // （成功 path は exit を伴うため handler 経由では実行しない。）
        assert!(state.try_claim_graceful_restart());
        let token = format!("Bearer {}", crate::cluster::encode_token(&[3; 32]));
        let (duplicate, body) = post_admin_restart(state.clone(), Some(&token), "").await;
        assert_eq!(duplicate, StatusCode::CONFLICT);
        assert!(body.contains("restart_in_progress"));
    }

    #[tokio::test]
    async fn graceful_restart_rejected_without_standalone_supervisor() {
        // cluster 有効・distributed 等で supervisor 不在の場合は graceful restart を拒否する。
        let state = test_state(true);
        let token = format!("Bearer {}", crate::cluster::encode_token(&[3; 32]));
        let (status, body) = post_admin_restart(state, Some(&token), "").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(body.contains("graceful_restart_unavailable"));
    }

    // ---- C-04b: graceful restart sequence (block → drain → child stop) ----
    // 成功 path は exit を伴うため、HTTP 応答を直接検証せず、exit 副作用のない
    // `graceful_restart_sequence` で drain / timeout / identity mismatch を検証する。

    #[tokio::test]
    async fn graceful_restart_sequence_blocks_admission_and_readies_without_child() {
        let state = test_state(true);
        attach_test_supervisor(&state);
        let supervisor = state.supervisor().unwrap();
        let outcome = graceful_restart_sequence(
            &state,
            Some(&supervisor),
            None,
            std::time::Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            outcome,
            GracefulRestartOutcome::Ready {
                drain_timeout_ms: 5000
            }
        );
        // admission は drain 完了後に Blocked になる。
        assert_eq!(
            state.proxy.admission().snapshot().state,
            AdmissionState::Blocked
        );
        assert_eq!(state.proxy.admission().snapshot().in_flight, 0);
    }

    #[tokio::test]
    async fn graceful_restart_sequence_returns_drain_timeout_with_in_flight() {
        let state = test_state(true);
        attach_test_supervisor(&state);
        // 進行中リクエストを 1 つ保持し、drain を timeout させる。
        state.proxy.admission().start_serving();
        let _permit = state
            .proxy
            .admission()
            .try_acquire(true)
            .expect("permit should be acquirable");
        let supervisor = state.supervisor().unwrap();
        let outcome = graceful_restart_sequence(
            &state,
            Some(&supervisor),
            None,
            std::time::Duration::from_millis(10),
        )
        .await;
        assert_eq!(
            outcome,
            GracefulRestartOutcome::DrainTimeout {
                in_flight: 1,
                drain_timeout_ms: 10,
            }
        );
        // timeout 時は in-flight permit を drop せず、強制 kill しない。
        assert_eq!(state.proxy.admission().snapshot().in_flight, 1);
    }

    #[test]
    fn graceful_identity_mismatch_is_detected_without_force_kill() {
        // owned child の identity が期待と一致しない場合、ChildIdentityMismatch
        // へ写像され、強制 kill や unknown PID の kill を行わない。
        let error = anyhow::anyhow!(crate::cluster::ProcessControlError::IdentityMismatch);
        assert!(is_graceful_identity_mismatch(&error));
        let other = anyhow::anyhow!("generic failure");
        assert!(!is_graceful_identity_mismatch(&other));
    }
}
