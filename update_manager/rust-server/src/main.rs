mod auth;
mod backup;
mod bounded_output;
mod fpga_image_identity;
mod health;
mod maintenance_jobs;
mod maintenance_lock;
mod middleware;
mod monitor;
mod pages;
mod performance_lab;
mod remote_tls;
mod repair;
mod restore;
mod shutdown_controller;
mod state;
mod state_store;
mod sync_ext;
mod tailscale;
mod update;
mod util;
use crate::auth::{change_password, exit_server, kill_process};
use crate::backup::{backup_release, backup_releases, backup_settings, backup_source};
use crate::bounded_output::BoundedOutputSender;
use crate::health::{healthz, livez, readyz};
use crate::middleware::csrf_protect;
use crate::monitor::{get_system_data, network_test};
use crate::pages::{
    asset_handler, backup_handler, custom_handler, deskhpsdr_handler, fallback_handler,
    fpga_handler, monitor_handler, overview_handler, p23test_handler, pihpsdr_handler,
    remote_next_handler, root_handler, saturngo_handler, settings_handler, tailscale_handler,
    update_handler,
};
use crate::performance_lab::{
    compare_by_id, delete_run as delete_performance_benchmark,
    load_benchmark_file as load_performance_benchmarks, save_run as save_performance_benchmark,
    BenchmarkCompareRequest, BenchmarkDeleteRequest, PerformanceBenchmarkRun,
};
use crate::remote_tls::{
    dev_insecure_override_set, ensure_self_signed_cert, load_remote_tls_config,
    remote_basic_auth_configured, remote_bridge_ws_handler, remote_tls_bind_decision,
    remote_tls_router, RemoteTlsBindDecision,
};
use crate::repair::{repair_pack, verify_system_config};
use crate::restore::{
    persist_repo_root_atomic, recover_restore_transactions, restore_settings, restore_source,
    restore_status, transactional_source_restore_directory,
};
use crate::state::{
    AppState, CfgEntry, DefaultCustomScript, FlagsQuery, RemoteProfileDeleteRequest,
    RemoteProfileSaveRequest, RemoteProfileStartupRequest, RemoteProfilesFile, RemoteSettings,
    RunLogQuery, CUSTOM_SCRIPT_REQUEST_MAX_BYTES, DEFAULT_CUSTOM_SCRIPT_CLEAN_BACKUPS,
    DEFAULT_CUSTOM_SCRIPT_CLEAN_LOGS, DEFAULT_CUSTOM_SCRIPT_FIX_LED_POWER_BUTTON,
    DEFAULT_CUSTOM_SCRIPT_SETUP_ETH_FALLBACK, DEFAULT_RESTORE_MAX_UPLOAD_BYTES,
    DEFAULT_SCRIPT_DEADLINE_SECS, DEFAULT_UPDATE_SCRIPT_DEADLINE_SECS, JSON_REQUEST_MAX_BYTES,
    MAX_CUSTOM_SCRIPTS, MAX_CUSTOM_SCRIPTS_FILE_BYTES, MAX_REMOTE_PROFILES_FILE_BYTES,
    MAX_REMOTE_SETTINGS_FILE_BYTES, MAX_SCRIPT_DEADLINE_SECS, P23_ADC_PEAK_TELEMETRY_ENABLE_FILE,
    P23_ADC_PEAK_TELEMETRY_JSON_FILE, P23_APP_PERF_TELEMETRY_JSON_FILE,
    RESTORE_MULTIPART_OVERHEAD_BYTES, RUN_LOG_FETCH_MAX_LINES, RUN_LOG_MAX_BYTES,
    RUN_LOG_MAX_LINES,
};
use crate::state_store::{write_atomic, write_json_atomic, AtomicWriteOptions};
use crate::sync_ext::MutexExt;
use crate::tailscale::{
    tailscale_down, tailscale_install, tailscale_logout, tailscale_serve, tailscale_up,
};
use crate::update::{
    begin_update_activity, expected_remote_url, get_repo_root, get_update_policy, list_repo_roots,
    load_update_policy, normalize_update_policy, set_repo_root, set_update_policy,
    update_policy_repo_configured, update_rollback, update_start, update_status, UpdatePolicy,
};
use crate::util::{
    backup_home_dir, current_repo_root, is_safe_backup_name_with_prefix,
    is_safe_custom_script_filename, is_safe_repo_part, is_safe_script_name, is_saturn_repo_root,
    json_error, output_error_text, parse_boolish, pihpsdr_repo_root, sanitize_custom_flags,
    validate_pihpsdr_repo_root, validate_saturn_repo_root,
};

use axum::{
    extract::{DefaultBodyLimit, Multipart, Query, State},
    http::{header, HeaderValue, StatusCode},
    response::{
        sse::{Event, KeepAlive},
        IntoResponse, Json, Response, Sse,
    },
    routing::{get, post},
    Router,
};
use axum_server::tls_rustls::RustlsConfig;
use axum_server::Handle as AxumServerHandle;
use chrono::Local;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    io::Read,
    net::SocketAddr,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    sync::watch,
};
use tokio_stream::{wrappers::ReceiverStream, StreamExt};
use tower_http::limit::RequestBodyLimitLayer;
use tracing::{error, info, warn};

#[derive(Debug, Deserialize)]
struct P23AdcTelemetryRequest {
    enabled: bool,
}

#[derive(Debug, Deserialize)]
struct RadioBackendRequest {
    backend: String,
    action: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AppliancePowerRequest {
    action: String,
    confirmation: String,
}

fn sha256_file_hex(path: &Path) -> std::io::Result<String> {
    sha256_open_file(&mut fs::File::open(path)?)
}

fn sha256_open_file(file: &mut fs::File) -> std::io::Result<String> {
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ExecutableIdentity {
    device: u64,
    inode: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl From<fs::Metadata> for ExecutableIdentity {
    fn from(value: fs::Metadata) -> Self {
        Self {
            device: value.dev(),
            inode: value.ino(),
            len: value.len(),
            modified: (value.mtime(), value.mtime_nsec()),
            changed: (value.ctime(), value.ctime_nsec()),
        }
    }
}

#[derive(Default)]
struct ExecutableHashCache(Mutex<Option<(ExecutableIdentity, String)>>);

impl ExecutableHashCache {
    fn hash(&self, path: &Path) -> std::io::Result<String> {
        // Resolve /proc/PID/exe through this descriptor. A pathname replaced
        // on disk can refer to a different inode than the running process.
        let mut file = fs::File::open(path)?;
        let identity = ExecutableIdentity::from(file.metadata()?);
        let mut previous = self.0.lock_unpoisoned();
        if let Some((_, hash)) = previous.as_ref().filter(|(cached, _)| *cached == identity) {
            return Ok(hash.clone());
        }
        let hash = sha256_open_file(&mut file)?;
        if identity != file.metadata()?.into() {
            return Err(std::io::Error::other("executable changed while hashing"));
        }
        *previous = Some((identity, hash.clone()));
        Ok(hash)
    }
}

fn perf_service_pids(output: &str) -> [Option<u32>; 2] {
    let mut pids = [None; 2];
    for unit in output.split("\n\n") {
        let mut index = None;
        let mut pid = None;
        for line in unit.lines() {
            if let Some(name) = line.strip_prefix("Id=") {
                index = match name {
                    "p2app.service" => Some(0),
                    "saturn-bridge.service" => Some(1),
                    _ => None,
                };
            } else if let Some(value) = line.strip_prefix("MainPID=") {
                pid = value.parse::<u32>().ok().filter(|pid| *pid != 0);
            }
        }
        if let Some(index) = index {
            pids[index] = pid;
        }
    }
    pids
}

fn p23_exec_path_from_systemd(value: &str) -> Option<PathBuf> {
    let tail = value.split_once("path=")?.1;
    let end = tail
        .find(|character: char| character.is_ascii_whitespace() || matches!(character, ';' | '}'))
        .unwrap_or(tail.len());
    let path = PathBuf::from(&tail[..end]);
    if !path.is_absolute() {
        return None;
    }
    let canonical = fs::canonicalize(path).ok()?;
    let approved = [
        Path::new("/opt/saturn-radio/bin"),
        Path::new("/opt/saturn-go/p23-apps"),
    ];
    approved
        .iter()
        .any(|root| canonical.starts_with(root))
        .then_some(canonical)
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().with_env_filter("info").init();

    let addr = std::env::var("SATURN_ADDR").unwrap_or_else(|_| "127.0.0.1:8080".to_string());
    if let Err(message) = validate_saturn_bind_addr(&addr) {
        error!("{message}");
        std::process::exit(1);
    }
    let webroot =
        std::env::var("SATURN_WEBROOT").unwrap_or_else(|_| "/var/lib/saturn-web".to_string());
    let config_path = std::env::var("SATURN_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(format!("{webroot}/config.json")));
    let scripts_dir = std::env::var("SATURN_SCRIPTS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/opt/saturn-go/scripts"));
    let default_state_dir =
        std::env::var("SATURN_STATE_DIR").unwrap_or_else(|_| "/var/lib/saturn-state".to_string());
    let custom_scripts_file = std::env::var("SATURN_CUSTOM_SCRIPTS_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(format!("{default_state_dir}/custom_scripts.json")));
    let remote_settings_file = std::env::var("SATURN_REMOTE_SETTINGS_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(format!("{default_state_dir}/remote_settings.json")));
    let remote_profiles_file = std::env::var("SATURN_REMOTE_PROFILES_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(format!("{default_state_dir}/remote_profiles.json")));
    let default_repo_root = std::env::var("SATURN_REPO_ROOT").unwrap_or_else(|_| {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/home/pi".to_string());
        format!("{home}/github/Saturn")
    });
    let repo_root_file = std::env::var("SATURN_REPO_ROOT_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(format!("{default_state_dir}/repo_root.txt")));
    let update_policy_file = std::env::var("SATURN_UPDATE_POLICY_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(format!("{default_state_dir}/update_policy.json")));
    let saturngo_update_policy_file = std::env::var("SATURN_SATURNGO_UPDATE_POLICY_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(format!("{default_state_dir}/saturngo_update_policy.json"))
        });
    let saturngo_deploy_status_file = std::env::var("SATURN_SATURNGO_DEPLOY_STATUS_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(format!("{default_state_dir}/saturngo_deploy_status.json"))
        });
    let update_state_file = std::env::var("SATURN_UPDATE_STATE_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(format!("{default_state_dir}/update_state.json")));
    let snapshot_dir = std::env::var("SATURN_SNAPSHOT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(format!("{default_state_dir}/snapshots")));
    let staging_dir = std::env::var("SATURN_STAGING_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(format!("{default_state_dir}/repo-staging")));
    let restore_max_upload_bytes = match std::env::var("SATURN_RESTORE_MAX_UPLOAD_BYTES") {
        Ok(value) => match value.parse::<u64>() {
            Ok(value) if value > 0 => value,
            _ => {
                error!("SATURN_RESTORE_MAX_UPLOAD_BYTES must be a positive byte count");
                std::process::exit(1);
            }
        },
        Err(std::env::VarError::NotPresent) => DEFAULT_RESTORE_MAX_UPLOAD_BYTES,
        Err(error) => {
            error!("cannot read SATURN_RESTORE_MAX_UPLOAD_BYTES: {error}");
            std::process::exit(1);
        }
    };
    let restore_request_max_bytes = restore_max_upload_bytes
        .saturating_add(RESTORE_MULTIPART_OVERHEAD_BYTES)
        .min(usize::MAX as u64) as usize;
    let bridge_ws_url = std::env::var("SATURN_REMOTE_BRIDGE_WS")
        .unwrap_or_else(|_| "ws://127.0.0.1:50001".to_string());
    let remote_tls_config = load_remote_tls_config(&default_state_dir)
        .expect("invalid SATURN_REMOTE_TLS_ADDR/SATURN_REMOTE_TLS_CERT/SATURN_REMOTE_TLS_KEY");

    // Canonicalize both paths at startup to resolve symlinks before validation,
    // so a symlink planted in SATURN_REPO_ROOT or repo_root.txt cannot bypass
    // the is_saturn_repo_root() check.
    if let Err(error) = tokio::fs::create_dir_all(&default_state_dir).await {
        error!("failed to create mandatory Saturn state directory: {error}");
        std::process::exit(1);
    }
    match maintenance_jobs::initialize(Path::new(&default_state_dir)).await {
        Ok(summary) => {
            if !summary.orphaned.is_empty() || !summary.interrupted.is_empty() {
                warn!(
                    "maintenance job recovery: orphaned={:?} interrupted={:?}",
                    summary.orphaned, summary.interrupted
                );
            }
        }
        Err(error) => {
            error!("failed to initialize durable maintenance jobs: {error}");
            std::process::exit(1);
        }
    }
    match recover_restore_transactions(Path::new(&default_state_dir)).await {
        Ok(value) => {
            if let Some(recovered) = value.get("recovered").and_then(serde_json::Value::as_array) {
                if !recovered.is_empty() {
                    warn!("recovered incomplete restore transactions: {recovered:?}");
                }
            }
        }
        Err(error) => {
            error!("failed to recover incomplete restore transaction: {error}");
            std::process::exit(1);
        }
    }

    let mut repo_root = tokio::fs::canonicalize(&default_repo_root)
        .await
        .unwrap_or_else(|_| PathBuf::from(&default_repo_root));
    let persist_repo_pointer = match tokio::fs::read_to_string(&repo_root_file).await {
        Ok(saved) => {
            let saved = saved.trim();
            match tokio::fs::canonicalize(saved).await {
                Ok(canonical) if !saved.is_empty() && is_saturn_repo_root(&canonical) => {
                    repo_root = canonical;
                    true
                }
                _ => {
                    error!(
                        "repository pointer is malformed; preserving it and reporting not-ready: {}",
                        repo_root_file.display()
                    );
                    false
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => {
            error!(
                "repository pointer cannot be read; preserving it and reporting not-ready: {error}"
            );
            false
        }
    };
    if let Some(parent) = repo_root_file.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    if let Some(parent) = update_policy_file.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    if let Some(parent) = saturngo_update_policy_file.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    if let Some(parent) = saturngo_deploy_status_file.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    if let Some(parent) = update_state_file.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    if let Some(parent) = custom_scripts_file.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    if let Some(parent) = remote_settings_file.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    if let Some(parent) = remote_profiles_file.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    let _ = tokio::fs::create_dir_all(&scripts_dir).await;
    let _ = tokio::fs::create_dir_all(&snapshot_dir).await;
    let _ = tokio::fs::create_dir_all(&staging_dir).await;
    if persist_repo_pointer {
        if let Err(error) = persist_repo_root_atomic(&repo_root_file, &repo_root).await {
            error!("failed to persist repository root: {error}");
            std::process::exit(1);
        }
    }

    let state = AppState {
        webroot: PathBuf::from(webroot),
        config_path,
        custom_scripts_file,
        remote_settings_file,
        remote_profiles_file,
        scripts_dir,
        saturn_addr: addr.clone(),
        bridge_ws_url: bridge_ws_url.clone(),
        repo_root: Arc::new(RwLock::new(repo_root)),
        repo_root_file,
        update_policy_file,
        saturngo_update_policy_file,
        saturngo_deploy_status_file,
        update_state_file,
        snapshot_dir,
        staging_dir,
        restore_max_upload_bytes,
    };

    if let Err(e) = ensure_default_custom_scripts(&state).await {
        error!("failed to initialize default custom scripts: {e}");
    }
    if let Err(e) = load_update_policy(&state).await {
        error!("failed to initialize appliance update policy: {e}");
    }
    if let Err(e) = load_saturngo_update_policy(&state).await {
        error!("failed to initialize Saturn Go update policy: {e}");
    }

    let app = application_router(state.clone(), restore_request_max_bytes);

    let remote_tls_router = if let Some(remote_tls_addr) = remote_tls_config.addr {
        match ensure_self_signed_cert(&remote_tls_config.cert_path, &remote_tls_config.key_path)
            .await
        {
            Err(err) => {
                warn!("Saturn Remote TLS disabled (cert setup failed): {err}");
                None
            }
            Ok(()) => {
                match RustlsConfig::from_pem_file(
                    remote_tls_config.cert_path.clone(),
                    remote_tls_config.key_path.clone(),
                )
                .await
                {
                    Err(err) => {
                        warn!("Saturn Remote TLS disabled (rustls config failed): {err}");
                        None
                    }
                    Ok(rustls_config) => Some((
                        remote_tls_addr,
                        rustls_config,
                        remote_tls_router(state.clone()),
                    )),
                }
            }
        }
    } else {
        None
    };

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    shutdown_controller::initialize(shutdown_tx)
        .expect("shutdown controller must be initialized exactly once");
    let signal_shutdown_rx = shutdown_rx.clone();
    let signal_task = tokio::spawn(async move {
        tokio::select! {
            source = shutdown_signal() => {
                shutdown_controller::request_shutdown(source);
            }
            _ = wait_for_shutdown(signal_shutdown_rx) => {}
        }
    });

    info!("Saturn server listening on {addr}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("bind failed");
    let http_server = serve_http(listener, app, shutdown_rx.clone());

    if let Some((remote_tls_addr, rustls_config, remote_tls_app)) = remote_tls_router {
        let auth_configured = remote_basic_auth_configured();
        let dev_insecure = dev_insecure_override_set();
        match remote_tls_bind_decision(auth_configured, dev_insecure) {
            RemoteTlsBindDecision::Refuse => {
                error!(
                    "Saturn Remote TLS listener refusing to start: SATURN_REMOTE_BASIC_AUTH is unset or malformed."
                );
                error!(
                    "Set Environment=SATURN_REMOTE_BASIC_AUTH=username:password in saturn-go.service (e.g. via `systemctl edit saturn-go.service`) and restart, or set SATURN_REMOTE_DEV_INSECURE=1 to override (NOT FOR PRODUCTION)."
                );
                error!("Saturn Go admin (port 8080) continues to start normally.");
            }
            RemoteTlsBindDecision::BindInsecure => {
                warn!(
                    "SATURN_REMOTE_DEV_INSECURE=1 — Saturn Remote TLS is starting WITHOUT basic auth on https://{remote_tls_addr}. Do not use in production."
                );
                info!("Saturn Remote TLS listening on https://{remote_tls_addr}");
                let tls_shutdown = shutdown_rx.clone();
                tokio::spawn(async move {
                    if let Err(err) = serve_remote_tls(
                        remote_tls_addr,
                        rustls_config,
                        remote_tls_app,
                        tls_shutdown,
                    )
                    .await
                    {
                        error!("Saturn Remote TLS server error: {err}");
                    }
                });
            }
            RemoteTlsBindDecision::Bind => {
                info!("Saturn Remote TLS listening on https://{remote_tls_addr}");
                let tls_shutdown = shutdown_rx.clone();
                tokio::spawn(async move {
                    if let Err(err) = serve_remote_tls(
                        remote_tls_addr,
                        rustls_config,
                        remote_tls_app,
                        tls_shutdown,
                    )
                    .await
                    {
                        error!("Saturn Remote TLS server error: {err}");
                    }
                });
            }
        }
    }
    http_server.await.expect("server failed");

    let _ = signal_task.await;
    info!("Saturn server shut down");
}

fn with_request_limit<S>(router: Router<S>, max_bytes: usize) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router
        .layer(DefaultBodyLimit::max(max_bytes))
        .layer(RequestBodyLimitLayer::new(max_bytes))
}

fn application_router(state: AppState, restore_request_max_bytes: usize) -> Router {
    let ordinary = Router::new()
        .route("/assets/{*path}", get(asset_handler))
        .route("/", get(root_handler))
        .route("/overview", get(overview_handler))
        .route("/overview.html", get(overview_handler))
        .route("/custom", get(custom_handler))
        .route("/custom.html", get(custom_handler))
        .route("/index", get(custom_handler))
        .route("/index.html", get(custom_handler))
        .route("/backup", get(backup_handler))
        .route("/backup.html", get(backup_handler))
        .route("/update", get(update_handler))
        .route("/update.html", get(update_handler))
        .route("/saturngo", get(saturngo_handler))
        .route("/saturngo.html", get(saturngo_handler))
        .route("/saturn-go", get(saturngo_handler))
        .route("/saturn-go.html", get(saturngo_handler))
        .route("/p23test", get(p23test_handler))
        .route("/p23test.html", get(p23test_handler))
        .route("/telemetry", get(p23test_handler))
        .route("/telemetry.html", get(p23test_handler))
        .route("/fpga", get(fpga_handler))
        .route("/fpga.html", get(fpga_handler))
        .route("/pihpsdr", get(pihpsdr_handler))
        .route("/pihpsdr.html", get(pihpsdr_handler))
        .route("/deskhpsdr", get(deskhpsdr_handler))
        .route("/deskhpsdr.html", get(deskhpsdr_handler))
        .route("/remote", get(remote_next_handler))
        .route("/remote.html", get(remote_next_handler))
        .route("/remote-next", get(remote_next_handler))
        .route("/remote-next.html", get(remote_next_handler))
        .route("/saturn-remote", get(remote_next_handler))
        .route("/saturn-remote.html", get(remote_next_handler))
        .route("/tci", get(remote_bridge_ws_handler))
        .route("/monitor", get(monitor_handler))
        .route("/monitor.html", get(monitor_handler))
        .route("/settings", get(settings_handler))
        .route("/settings.html", get(settings_handler))
        .route("/tci_status", get(get_tci_status))
        .route("/tci_settings", post(set_tci_settings))
        .route(
            "/api/v1/tci/config",
            get(get_tci_status).put(set_tci_settings),
        )
        .route("/api/v1/tci/status", get(get_tci_status))
        .route("/satp_status", get(get_satp_status))
        .route("/satp_settings", post(set_satp_settings))
        .route(
            "/api/v1/satp/config",
            get(get_satp_config).put(set_satp_settings),
        )
        .route("/api/v1/satp/status", get(get_satp_status))
        .route("/livez", get(livez))
        .route("/readyz", get(readyz))
        .route("/healthz", get(healthz))
        .route("/get_versions", get(get_versions))
        .route("/get_scripts", get(get_scripts))
        .route("/get_flags", get(get_flags))
        .route("/remote_settings", get(get_remote_settings))
        .route("/remote_settings", post(set_remote_settings))
        .route("/remote_profiles", get(get_remote_profiles))
        .route("/remote_profiles/save", post(save_remote_profile))
        .route("/remote_profiles/delete", post(delete_remote_profile))
        .route("/remote_profiles/startup", post(set_remote_profile_startup))
        .route("/get_fpga_images", get(get_fpga_images))
        .route("/get_repo_root", get(get_repo_root))
        .route("/list_repo_roots", get(list_repo_roots))
        .route("/set_repo_root", post(set_repo_root))
        .route("/update_policy", get(get_update_policy))
        .route("/update_policy", post(set_update_policy))
        .route("/saturngo_policy", get(get_saturngo_policy))
        .route("/saturngo_policy", post(set_saturngo_policy))
        .route("/saturngo_deploy_status", get(get_saturngo_deploy_status))
        .route("/tailscale", get(tailscale_handler))
        .route("/tailscale.html", get(tailscale_handler))
        .route("/tailscale_status", get(get_tailscale_status))
        .route("/tailscale/install", post(tailscale_install))
        .route("/tailscale/up", post(tailscale_up))
        .route("/tailscale/down", post(tailscale_down))
        .route("/tailscale/logout", post(tailscale_logout))
        .route("/tailscale/serve", post(tailscale_serve))
        .route("/bridge_diag", get(get_bridge_diag))
        .route("/saturn/bridge_diag", get(get_bridge_diag))
        .route("/radio_backend", get(get_radio_backend))
        .route("/radio_backend", post(set_radio_backend))
        .route("/appliance_power", post(set_appliance_power))
        .route("/p23_status", get(get_p23_status))
        .route("/p23_perf", get(get_p23_perf))
        .route("/remote_fpga_identity", get(get_remote_fpga_identity))
        .route("/p23_adc_telemetry", post(set_p23_adc_telemetry))
        .route("/performance_benchmarks", get(get_performance_benchmarks))
        .route("/performance_benchmarks", post(post_performance_benchmark))
        .route(
            "/performance_benchmarks/delete",
            post(post_delete_performance_benchmark),
        )
        .route(
            "/performance_benchmarks/compare",
            post(post_compare_performance_benchmarks),
        )
        .route("/update_start", post(update_start))
        .route("/update_status", get(update_status))
        .route("/update_rollback", post(update_rollback))
        .route("/backup_settings", get(backup_settings))
        .route("/backup_source", get(backup_source))
        .route("/backup_releases", get(backup_releases))
        .route("/backup_release", get(backup_release))
        .route("/backup_full", get(backup_source))
        .route("/restore_status", get(restore_status))
        .route("/g2_backups", get(g2_backups))
        .route("/g2_restore", post(g2_restore))
        .route("/pihpsdr_backups", get(pihpsdr_backups))
        .route("/pihpsdr_restore", post(pihpsdr_restore))
        .route("/pi_image_start", post(disk_imaging_disabled))
        .route("/pi_image_status", get(disk_imaging_disabled))
        .route("/pi_image_cancel", post(disk_imaging_disabled))
        .route("/pi_image_download", get(disk_imaging_disabled))
        .route("/pi_devices", get(disk_imaging_disabled))
        .route("/pi_wipe_target", post(disk_imaging_disabled))
        .route("/pi_clone_start", post(disk_imaging_disabled))
        .route("/pi_clone_status", get(disk_imaging_disabled))
        .route("/pi_clone_cancel", post(disk_imaging_disabled))
        .route("/repair_pack", get(repair_pack))
        .route("/verify_system_config", get(verify_system_config))
        .route("/run_log", get(get_run_log))
        .route("/maintenance_jobs", get(get_maintenance_jobs))
        .route("/shutdown_status", get(get_shutdown_status))
        .route("/backup_response", post(no_content))
        .route("/change_password", post(change_password))
        .route("/exit", post(exit_server))
        .route("/get_system_data", get(get_system_data))
        .route("/network_test", get(network_test))
        .route("/kill_process/{pid}", post(kill_process))
        .fallback(get(fallback_handler));
    let ordinary = with_request_limit(ordinary, JSON_REQUEST_MAX_BYTES);

    let custom = Router::new()
        .route("/custom_scripts", get(get_custom_scripts))
        .route("/custom_scripts", post(upsert_custom_script))
        .route("/custom_scripts_delete", post(delete_custom_script))
        .route("/run", post(run_sse));
    let custom = with_request_limit(custom, CUSTOM_SCRIPT_REQUEST_MAX_BYTES);

    let restore = Router::new()
        .route("/restore_settings", post(restore_settings))
        .route("/restore_source", post(restore_source))
        .route("/restore_full", post(restore_source));
    let restore = with_request_limit(restore, restore_request_max_bytes);

    ordinary
        .merge(custom)
        .merge(restore)
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(state, csrf_protect))
}

fn validate_saturn_bind_addr(addr: &str) -> Result<(), String> {
    if parse_boolish(std::env::var("SATURN_ALLOW_NON_LOOPBACK_ADDR").ok()) {
        return Ok(());
    }
    if bind_addr_is_loopback(addr) {
        return Ok(());
    }
    Err(format!(
        "refusing non-loopback SATURN_ADDR={addr}; set SATURN_ALLOW_NON_LOOPBACK_ADDR=1 only if the backend has its own auth boundary"
    ))
}

fn bind_addr_is_loopback(addr: &str) -> bool {
    if let Ok(socket_addr) = addr.parse::<SocketAddr>() {
        return socket_addr.ip().is_loopback();
    }

    let Some((host, _port)) = addr.rsplit_once(':') else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost") || host == "::1" || host.starts_with("127.")
}

async fn shutdown_signal() -> &'static str {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };
    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {
            info!("received SIGINT, beginning graceful shutdown");
            "SIGINT"
        }
        _ = terminate => {
            info!("received SIGTERM, beginning graceful shutdown");
            "SIGTERM"
        }
    }
}

async fn serve_http(
    listener: tokio::net::TcpListener,
    app: Router,
    shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    axum::serve(listener, app)
        .with_graceful_shutdown(wait_for_shutdown(shutdown_rx))
        .await
}

async fn serve_remote_tls(
    addr: SocketAddr,
    rustls_config: RustlsConfig,
    app: Router,
    shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let handle = AxumServerHandle::new();
    let shutdown_handle = handle.clone();
    tokio::spawn(async move {
        wait_for_shutdown(shutdown_rx).await;
        shutdown_handle.graceful_shutdown(None);
    });

    axum_server::bind_rustls(addr, rustls_config)
        .handle(handle)
        .serve(app.into_make_service_with_connect_info::<SocketAddr>())
        .await
}

async fn wait_for_shutdown(mut shutdown_rx: watch::Receiver<bool>) {
    if *shutdown_rx.borrow() {
        return;
    }
    let _ = shutdown_rx.changed().await;
}

fn stdbuf_binary() -> Option<&'static str> {
    static STDBUF_BIN: OnceLock<Option<&'static str>> = OnceLock::new();
    *STDBUF_BIN.get_or_init(|| {
        if Path::new("/usr/bin/stdbuf").exists() {
            Some("/usr/bin/stdbuf")
        } else if Path::new("/bin/stdbuf").exists() {
            Some("/bin/stdbuf")
        } else {
            None
        }
    })
}

fn build_script_command(
    script_path: &Path,
    flags: &[String],
    operation: &str,
    resources: &[&str],
    job_id: &str,
    output_path: &Path,
    result_path: &Path,
    timeout_seconds: u64,
) -> Command {
    let is_python = script_path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("py"))
        .unwrap_or(false);

    let (program, arguments) = if is_python {
        if let Some(stdbuf) = stdbuf_binary() {
            let mut args = vec![
                "-oL".to_string(),
                "-eL".to_string(),
                "python3".to_string(),
                "-u".to_string(),
                script_path.display().to_string(),
            ];
            args.extend(flags.iter().cloned());
            (PathBuf::from(stdbuf), args)
        } else {
            let mut args = vec!["-u".to_string(), script_path.display().to_string()];
            args.extend(flags.iter().cloned());
            (PathBuf::from("python3"), args)
        }
    } else if let Some(stdbuf) = stdbuf_binary() {
        let mut args = vec![
            "-oL".to_string(),
            "-eL".to_string(),
            script_path.display().to_string(),
        ];
        args.extend(flags.iter().cloned());
        (PathBuf::from(stdbuf), args)
    } else {
        (script_path.to_path_buf(), flags.to_vec())
    };

    let mut cmd = maintenance_lock::wrapped_job_command(
        operation,
        resources,
        &program,
        &arguments,
        job_id,
        output_path,
        result_path,
        timeout_seconds,
    );
    if is_python {
        cmd.env("PYTHONUNBUFFERED", "1");
        cmd.env("PYTHONIOENCODING", "UTF-8");
        cmd.env("PYTHONDONTWRITEBYTECODE", "1");
        cmd.env("PYTHONPYCACHEPREFIX", "/var/cache/saturn-python");
    }

    apply_build_subprocess_env(&mut cmd);
    cmd
}

// Saturn-go runs under systemd with a clipped environment. Without an
// explicit PATH and PKG_CONFIG_PATH, spawned build scripts can fail to
// find system binaries (cmake, pkg-config) and .pc files that are on
// disk and work from a normal interactive shell. Set both to the
// standard Debian/aarch64 defaults for every script we run.
fn apply_build_subprocess_env(cmd: &mut Command) {
    cmd.env(
        "PATH",
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    );
    cmd.env(
        "PKG_CONFIG_PATH",
        "/usr/lib/aarch64-linux-gnu/pkgconfig:/usr/lib/pkgconfig:/usr/share/pkgconfig",
    );
}

type RunLineSink = Arc<dyn Fn(String) + Send + Sync>;

fn emit_process_line(tx: &BoundedOutputSender, line_sink: Option<&RunLineSink>, line: String) {
    if let Some(sink) = line_sink {
        sink(line.clone());
    }
    tx.try_send(line);
}

async fn stream_process_output<R>(
    mut reader: R,
    tx: BoundedOutputSender,
    prefix: &'static str,
    line_sink: Option<RunLineSink>,
) where
    R: AsyncRead + Unpin,
{
    let mut buf = [0u8; 2048];
    let mut pending = String::new();

    loop {
        match reader.read(&mut buf).await {
            Ok(0) => {
                if !pending.is_empty() {
                    let line = std::mem::take(&mut pending);
                    emit_process_line(&tx, line_sink.as_ref(), format!("{prefix}{line}"));
                }
                break;
            }
            Ok(n) => {
                let chunk = String::from_utf8_lossy(&buf[..n]);
                let mut ended_with_delim = false;
                for ch in chunk.chars() {
                    if ch == '\n' || ch == '\r' {
                        ended_with_delim = true;
                        if !pending.is_empty() {
                            let line = std::mem::take(&mut pending);
                            emit_process_line(&tx, line_sink.as_ref(), format!("{prefix}{line}"));
                        }
                    } else {
                        ended_with_delim = false;
                        pending.push(ch);
                    }
                }
                if !ended_with_delim && !pending.is_empty() {
                    // Flush partial chunks too, so long-running commands update in near real-time.
                    let line = std::mem::take(&mut pending);
                    emit_process_line(&tx, line_sink.as_ref(), format!("{prefix}{line}"));
                }
            }
            Err(e) => {
                if !pending.is_empty() {
                    let line = std::mem::take(&mut pending);
                    emit_process_line(&tx, line_sink.as_ref(), format!("{prefix}{line}"));
                }
                emit_process_line(
                    &tx,
                    line_sink.as_ref(),
                    format!("{prefix}stream read error: {e}"),
                );
                break;
            }
        }
    }
}

async fn read_config(state: &AppState) -> Result<Vec<CfgEntry>, String> {
    let data = tokio::fs::read_to_string(&state.config_path)
        .await
        .map_err(|e| e.to_string())?;
    let entries: Vec<CfgEntry> = serde_json::from_str(&data).map_err(|e| e.to_string())?;
    Ok(entries)
}

fn default_custom_scripts(state: &AppState) -> Vec<DefaultCustomScript> {
    let scripts_dir = state.scripts_dir.display().to_string();
    vec![
        DefaultCustomScript {
            entry: CfgEntry {
                filename: "cleanup-saturn-logs.sh".to_string(),
                name: Some("Cleanup Saturn Logs".to_string()),
                description: Some("Delete Saturn update logs (keep newer logs by default)".to_string()),
                directory: Some(scripts_dir.clone()),
                category: Some("Custom Scripts".to_string()),
                flags: Some(vec![
                    "--all".to_string(),
                    "--older-7".to_string(),
                    "--dry-run".to_string(),
                    "--verbose".to_string(),
                ]),
                version: Some("custom-default".to_string()),
            },
            content: DEFAULT_CUSTOM_SCRIPT_CLEAN_LOGS,
        },
        DefaultCustomScript {
            entry: CfgEntry {
                filename: "cleanup-saturn-backups.sh".to_string(),
                name: Some("Cleanup Saturn Backups".to_string()),
                description: Some("Prune Saturn/piHPSDR backup directories (keeps 2 newest by default)".to_string()),
                directory: Some(scripts_dir.clone()),
                category: Some("Custom Scripts".to_string()),
                flags: Some(vec![
                    "--saturn-only".to_string(),
                    "--pihpsdr-only".to_string(),
                    "--delete-all".to_string(),
                    "--dry-run".to_string(),
                    "--verbose".to_string(),
                ]),
                version: Some("custom-default".to_string()),
            },
            content: DEFAULT_CUSTOM_SCRIPT_CLEAN_BACKUPS,
        },
        DefaultCustomScript {
            entry: CfgEntry {
                filename: "fix-LED-power-button.sh".to_string(),
                name: Some("Fix LED Power Button".to_string()),
                description: Some(
                    "Install the BCM15 front-panel LED boot/shutdown handler and optional early boot default."
                        .to_string(),
                ),
                directory: Some(scripts_dir.clone()),
                category: Some("Custom Scripts".to_string()),
                flags: Some(vec![]),
                version: Some("custom-default".to_string()),
            },
            content: DEFAULT_CUSTOM_SCRIPT_FIX_LED_POWER_BUTTON,
        },
        DefaultCustomScript {
            entry: CfgEntry {
                filename: "setup-eth-fallback.sh".to_string(),
                name: Some("Setup Ethernet Fallback".to_string()),
                description: Some(
                    "Configure NetworkManager DHCP-to-APIPA fallback for direct Ethernet links."
                        .to_string(),
                ),
                directory: Some(scripts_dir),
                category: Some("Custom Scripts".to_string()),
                flags: Some(vec![]),
                version: Some("custom-default".to_string()),
            },
            content: DEFAULT_CUSTOM_SCRIPT_SETUP_ETH_FALLBACK,
        },
    ]
}

async fn ensure_default_custom_scripts(state: &AppState) -> Result<(), String> {
    let defaults = default_custom_scripts(state);
    for default in &defaults {
        let path = state.scripts_dir.join(&default.entry.filename);
        match tokio::fs::metadata(&path).await {
            Ok(meta) => {
                if !meta.is_file() {
                    return Err(format!(
                        "default script path is not a file: {}",
                        path.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                write_atomic(
                    &path,
                    default.content.as_bytes(),
                    AtomicWriteOptions::executable(),
                )
                .await
                .map_err(|err| {
                    format!("failed to write default script {}: {err}", path.display())
                })?;
                tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                    .await
                    .map_err(|err| {
                        format!("failed to chmod default script {}: {err}", path.display())
                    })?;
            }
            Err(e) => {
                return Err(format!(
                    "failed to stat default script {}: {e}",
                    path.display()
                ))
            }
        }
    }

    let mut entries = load_custom_scripts(state).await?;
    let mut changed = false;
    for default in defaults {
        if entries.iter().all(|e| e.filename != default.entry.filename) {
            entries.push(default.entry);
            changed = true;
        }
    }
    if changed {
        save_custom_scripts(state, &entries).await?;
    }
    Ok(())
}

async fn load_custom_scripts(state: &AppState) -> Result<Vec<CfgEntry>, String> {
    // Reject oversized files before deserializing to bound memory cost.
    match tokio::fs::metadata(&state.custom_scripts_file).await {
        Ok(meta) if meta.len() > MAX_CUSTOM_SCRIPTS_FILE_BYTES => {
            return Err(format!(
                "custom_scripts.json exceeds size limit ({} bytes)",
                meta.len()
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        _ => {}
    }
    let data = match tokio::fs::read_to_string(&state.custom_scripts_file).await {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("failed to read custom scripts: {e}")),
    };
    let mut entries = serde_json::from_str::<Vec<CfgEntry>>(&data)
        .map_err(|e| format!("invalid custom scripts json: {e}"))?;
    entries.truncate(MAX_CUSTOM_SCRIPTS);
    // Normalize flags on every loaded entry so oversized values already on disk
    // are clamped before they reach any handler.
    for entry in &mut entries {
        let sanitized = sanitize_custom_flags(entry.flags.take());
        entry.flags = if sanitized.is_empty() {
            None
        } else {
            Some(sanitized)
        };
    }
    Ok(entries)
}

async fn save_custom_scripts(state: &AppState, entries: &[CfgEntry]) -> Result<(), String> {
    write_json_atomic(
        &state.custom_scripts_file,
        &entries,
        AtomicWriteOptions::state_file(),
    )
    .await
    .map_err(|error| format!("failed to write custom scripts: {error}"))
}

async fn read_all_script_entries(state: &AppState) -> Result<Vec<CfgEntry>, String> {
    let mut merged = Vec::new();
    if let Ok(mut builtins) = read_config(state).await {
        merged.append(&mut builtins);
    }
    let mut custom = load_custom_scripts(state).await?;
    merged.append(&mut custom);
    Ok(merged)
}

#[derive(Debug, Clone)]
struct ScriptRunLog {
    run_id: String,
    status: String, // running|done|error
    started_at: String,
    finished_at: Option<String>,
    line_offset: usize,
    retained_bytes: usize,
    truncated_lines: usize,
    lines: VecDeque<String>,
}

static SCRIPT_RUN_LOGS: OnceLock<Mutex<BTreeMap<String, ScriptRunLog>>> = OnceLock::new();

fn script_run_log_slot() -> &'static Mutex<BTreeMap<String, ScriptRunLog>> {
    SCRIPT_RUN_LOGS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn begin_script_run_log(script: &str, flags: &[String]) -> (String, String) {
    let run_id = format!(
        "run-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let start_line = format!("Running {} {}", script, flags.join(" "));
    let entry = ScriptRunLog {
        run_id: run_id.clone(),
        status: "running".to_string(),
        started_at: Local::now().to_rfc3339(),
        finished_at: None,
        line_offset: 0,
        retained_bytes: start_line.len(),
        truncated_lines: 0,
        lines: VecDeque::from([start_line.clone()]),
    };
    script_run_log_slot()
        .lock_unpoisoned()
        .insert(script.to_string(), entry);
    (run_id, start_line)
}

fn append_script_run_log_line(script: &str, run_id: &str, line: String) {
    let mut guard = script_run_log_slot().lock_unpoisoned();
    let Some(run) = guard.get_mut(script) else {
        return;
    };
    if run.run_id != run_id {
        return;
    }
    let line = if line.len() > RUN_LOG_MAX_BYTES {
        let suffix = format!(" [line truncated at {} bytes]", RUN_LOG_MAX_BYTES);
        let mut boundary = RUN_LOG_MAX_BYTES.saturating_sub(suffix.len());
        while boundary > 0 && !line.is_char_boundary(boundary) {
            boundary -= 1;
        }
        format!("{}{}", &line[..boundary], suffix)
    } else {
        line
    };
    run.retained_bytes = run.retained_bytes.saturating_add(line.len());
    run.lines.push_back(line);
    while run.lines.len() > RUN_LOG_MAX_LINES || run.retained_bytes > RUN_LOG_MAX_BYTES {
        if run.lines.len() <= 1 {
            break;
        }
        let removed = run.lines.pop_front().unwrap_or_default();
        run.retained_bytes = run.retained_bytes.saturating_sub(removed.len());
        run.line_offset += 1;
        run.truncated_lines += 1;
    }
}

fn script_deadline_seconds(script: &str, requested: Option<u64>) -> u64 {
    let default = if is_g2_update_script(script) || is_saturngo_update_script(script) {
        DEFAULT_UPDATE_SCRIPT_DEADLINE_SECS
    } else {
        DEFAULT_SCRIPT_DEADLINE_SECS
    };
    requested
        .unwrap_or(default)
        .clamp(1, MAX_SCRIPT_DEADLINE_SECS)
}

fn finish_script_run_log(script: &str, run_id: &str, status: &str) {
    let mut guard = script_run_log_slot().lock_unpoisoned();
    let Some(run) = guard.get_mut(script) else {
        return;
    };
    if run.run_id != run_id {
        return;
    }
    run.status = status.to_string();
    run.finished_at = Some(Local::now().to_rfc3339());
}

fn is_g2_update_script(script: &str) -> bool {
    script.eq_ignore_ascii_case("update-G2.py") || script.eq_ignore_ascii_case("update-G2.sh")
}

fn is_saturngo_update_script(script: &str) -> bool {
    script.eq_ignore_ascii_case("update-saturn-go.sh")
}

fn has_flag(flags: &[String], wanted: &str) -> bool {
    flags.iter().any(|flag| flag == wanted)
}

fn parse_github_owner_repo(remote_url: &str) -> Option<(String, String)> {
    let trimmed = remote_url.trim();
    let path = if let Some(path) = trimmed.strip_prefix("git@github.com:") {
        path
    } else if let Some(path) = trimmed.strip_prefix("https://github.com/") {
        path
    } else if let Some(path) = trimmed.strip_prefix("http://github.com/") {
        path
    } else {
        return None;
    };

    let mut parts = path.trim_end_matches(".git").splitn(3, '/');
    let owner = parts.next()?.trim();
    let repo = parts.next()?.trim();
    if parts.next().is_some() || !is_safe_repo_part(owner) || !is_safe_repo_part(repo) {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

async fn infer_saturngo_policy_repo_from_active_remote(
    state: &AppState,
) -> Option<(String, String)> {
    let repo_root = current_repo_root(state);
    let output = Command::new("git")
        .arg("-C")
        .arg(&repo_root)
        .arg("remote")
        .arg("get-url")
        .arg("origin")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let remote = String::from_utf8_lossy(&output.stdout);
    parse_github_owner_repo(&remote)
}

async fn normalize_saturngo_update_policy(policy: UpdatePolicy, state: &AppState) -> UpdatePolicy {
    let mut normalized = normalize_update_policy(policy, state);
    if !update_policy_repo_configured(&normalized) {
        if let Some((owner, repo)) = infer_saturngo_policy_repo_from_active_remote(state).await {
            normalized.owner = owner;
            normalized.repo = repo;
            normalized.repo_url_configured = true;
        }
    }
    normalized
}

async fn load_saturngo_update_policy(state: &AppState) -> Result<UpdatePolicy, String> {
    let policy = match tokio::fs::read_to_string(&state.saturngo_update_policy_file).await {
        Ok(data) => serde_json::from_str::<UpdatePolicy>(&data)
            .map_err(|error| format!("invalid Saturn Go update policy: {error}"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => UpdatePolicy::default(),
        Err(error) => return Err(format!("failed to read Saturn Go update policy: {error}")),
    };
    let normalized = normalize_saturngo_update_policy(policy, state).await;
    save_saturngo_update_policy(state, normalized).await
}

async fn save_saturngo_update_policy(
    state: &AppState,
    policy: UpdatePolicy,
) -> Result<UpdatePolicy, String> {
    let normalized = normalize_saturngo_update_policy(policy, state).await;
    write_json_atomic(
        &state.saturngo_update_policy_file,
        &normalized,
        AtomicWriteOptions::state_file(),
    )
    .await?;
    Ok(normalized)
}

async fn get_saturngo_policy(State(state): State<AppState>) -> Response {
    match load_saturngo_update_policy(&state).await {
        Ok(policy) => Json(serde_json::json!({ "policy": policy })).into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

async fn set_saturngo_policy(
    State(state): State<AppState>,
    Json(policy): Json<UpdatePolicy>,
) -> Response {
    match save_saturngo_update_policy(&state, policy).await {
        Ok(policy) => Json(serde_json::json!({ "status": "ok", "policy": policy })).into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

async fn load_remote_settings_file(path: &Path) -> Result<RemoteSettings, String> {
    let metadata = match tokio::fs::metadata(path).await {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(RemoteSettings::default()),
        Err(e) => return Err(format!("failed to stat remote settings file: {e}")),
    };
    if metadata.len() > MAX_REMOTE_SETTINGS_FILE_BYTES {
        return Err(format!(
            "remote settings file exceeds {} bytes",
            MAX_REMOTE_SETTINGS_FILE_BYTES
        ));
    }
    let raw = tokio::fs::read_to_string(path)
        .await
        .map_err(|e| format!("failed to read remote settings file: {e}"))?;
    serde_json::from_str::<RemoteSettings>(&raw)
        .map_err(|e| format!("invalid remote settings file: {e}"))
}

async fn save_remote_settings_file(path: &Path, settings: &RemoteSettings) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(settings)
        .map_err(|e| format!("failed to serialize remote settings: {e}"))?;
    if bytes.len() as u64 > MAX_REMOTE_SETTINGS_FILE_BYTES {
        return Err(format!(
            "remote settings payload exceeds {} bytes",
            MAX_REMOTE_SETTINGS_FILE_BYTES
        ));
    }
    write_atomic(path, bytes, AtomicWriteOptions::state_file())
        .await
        .map_err(|e| format!("failed to write remote settings file: {e}"))?;
    Ok(())
}

async fn load_remote_profiles_file(path: &Path) -> Result<RemoteProfilesFile, String> {
    let metadata = match tokio::fs::metadata(path).await {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RemoteProfilesFile::default())
        }
        Err(e) => return Err(format!("failed to stat remote profiles file: {e}")),
    };
    if metadata.len() > MAX_REMOTE_PROFILES_FILE_BYTES {
        return Err(format!(
            "remote profiles file exceeds {} bytes",
            MAX_REMOTE_PROFILES_FILE_BYTES
        ));
    }
    let raw = tokio::fs::read_to_string(path)
        .await
        .map_err(|e| format!("failed to read remote profiles file: {e}"))?;
    serde_json::from_str::<RemoteProfilesFile>(&raw)
        .map_err(|e| format!("invalid remote profiles file: {e}"))
}

async fn save_remote_profiles_file(
    path: &Path,
    profiles: &RemoteProfilesFile,
) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(profiles)
        .map_err(|e| format!("failed to serialize remote profiles: {e}"))?;
    if bytes.len() as u64 > MAX_REMOTE_PROFILES_FILE_BYTES {
        return Err(format!(
            "remote profiles payload exceeds {} bytes",
            MAX_REMOTE_PROFILES_FILE_BYTES
        ));
    }
    write_atomic(path, bytes, AtomicWriteOptions::state_file())
        .await
        .map_err(|e| format!("failed to write remote profiles file: {e}"))?;
    Ok(())
}

fn normalize_remote_profile_name(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() > 64 {
        return None;
    }
    if trimmed
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '-' | '_' | '.'))
    {
        Some(trimmed.to_string())
    } else {
        None
    }
}

pub async fn get_remote_settings(State(state): State<AppState>) -> Response {
    match load_remote_settings_file(&state.remote_settings_file).await {
        Ok(settings) => {
            Json(serde_json::json!({ "status": "ok", "settings": settings })).into_response()
        }
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

pub async fn set_remote_settings(
    State(state): State<AppState>,
    Json(settings): Json<RemoteSettings>,
) -> Response {
    match save_remote_settings_file(&state.remote_settings_file, &settings).await {
        Ok(()) => Json(serde_json::json!({ "status": "ok", "settings": settings })).into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

pub async fn get_remote_profiles(State(state): State<AppState>) -> Response {
    match load_remote_profiles_file(&state.remote_profiles_file).await {
        Ok(profiles) => {
            Json(serde_json::json!({ "status": "ok", "profiles": profiles })).into_response()
        }
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

pub async fn save_remote_profile(
    State(state): State<AppState>,
    Json(request): Json<RemoteProfileSaveRequest>,
) -> Response {
    let Some(name) = normalize_remote_profile_name(&request.name) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid remote profile name");
    };
    let mut profiles = match load_remote_profiles_file(&state.remote_profiles_file).await {
        Ok(profiles) => profiles,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    };
    profiles.profiles.insert(name.clone(), request.settings);
    if request.make_startup {
        profiles.startup_profile = Some(name.clone());
    }
    match save_remote_profiles_file(&state.remote_profiles_file, &profiles).await {
        Ok(()) => Json(serde_json::json!({
            "status": "ok",
            "name": name,
            "profiles": profiles
        }))
        .into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

pub async fn delete_remote_profile(
    State(state): State<AppState>,
    Json(request): Json<RemoteProfileDeleteRequest>,
) -> Response {
    let Some(name) = normalize_remote_profile_name(&request.name) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid remote profile name");
    };
    let mut profiles = match load_remote_profiles_file(&state.remote_profiles_file).await {
        Ok(profiles) => profiles,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    };
    if profiles.profiles.remove(&name).is_none() {
        return json_error(StatusCode::NOT_FOUND, "remote profile not found");
    }
    if profiles.startup_profile.as_deref() == Some(name.as_str()) {
        profiles.startup_profile = None;
    }
    match save_remote_profiles_file(&state.remote_profiles_file, &profiles).await {
        Ok(()) => Json(serde_json::json!({ "status": "ok", "profiles": profiles })).into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

pub async fn set_remote_profile_startup(
    State(state): State<AppState>,
    Json(request): Json<RemoteProfileStartupRequest>,
) -> Response {
    let mut profiles = match load_remote_profiles_file(&state.remote_profiles_file).await {
        Ok(profiles) => profiles,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    };
    match request.name.as_deref() {
        Some(name) => {
            let Some(name) = normalize_remote_profile_name(name) else {
                return json_error(StatusCode::BAD_REQUEST, "invalid remote profile name");
            };
            if !profiles.profiles.contains_key(&name) {
                return json_error(StatusCode::NOT_FOUND, "remote profile not found");
            }
            profiles.startup_profile = Some(name);
        }
        None => profiles.startup_profile = None,
    }
    match save_remote_profiles_file(&state.remote_profiles_file, &profiles).await {
        Ok(()) => Json(serde_json::json!({ "status": "ok", "profiles": profiles })).into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

async fn get_saturngo_deploy_status(State(state): State<AppState>) -> Response {
    match tokio::fs::read_to_string(&state.saturngo_deploy_status_file).await {
        Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(value) => {
                Json(serde_json::json!({ "status": "ok", "deploy": value })).into_response()
            }
            Err(e) => json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("invalid Saturn Go deploy status file: {e}"),
            ),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Json(serde_json::json!({
            "status": "ok",
            "deploy": {
                "status": "idle",
                "phase": "idle",
                "message": "No Saturn Go deploy recorded yet.",
                "updated_at": Local::now().to_rfc3339(),
            }
        }))
        .into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn command_text(program: &str, args: &[&str]) -> (bool, String) {
    match Command::new(program).args(args).output().await {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if text.is_empty() {
                text = output_error_text(&out);
            }
            (out.status.success(), text)
        }
        Err(e) => (false, format!("error: {e}")),
    }
}

const XDMA_TELEMETRY_SNAPSHOT_FILE: &str = "/var/lib/saturn-state/xdma-telemetry.json";
const XDMA_OPERATIONAL_READY_FILE: &str = "/run/saturn-bridge/xdma-ready.json";

fn read_trimmed_file(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_string())
}

fn parse_xdma_interrupts_text(raw: &str) -> (u64, Vec<serde_json::Value>) {
    let mut interrupt_lines = Vec::<serde_json::Value>::new();
    let mut interrupts_total = 0u64;

    for line in raw.lines() {
        if !line.to_ascii_lowercase().contains("xdma") {
            continue;
        }
        let Some((irq, rest)) = line.split_once(':') else {
            continue;
        };
        let mut line_count = 0u64;
        for token in rest.split_whitespace() {
            match token.parse::<u64>() {
                Ok(value) => line_count = line_count.saturating_add(value),
                Err(_) => break,
            }
        }
        interrupts_total = interrupts_total.saturating_add(line_count);
        interrupt_lines.push(serde_json::json!({
            "irq": irq.trim(),
            "count": line_count,
            "raw": line.trim(),
        }));
    }

    (interrupts_total, interrupt_lines)
}

fn xdma_interrupt_telemetry() -> serde_json::Value {
    let raw = fs::read_to_string("/proc/interrupts").ok();
    let (interrupts_total, interrupt_lines) = raw
        .as_deref()
        .map(parse_xdma_interrupts_text)
        .unwrap_or_else(|| (0, Vec::new()));
    let pcie_speed = read_trimmed_file("/sys/class/xdma/xdma0_control/device/current_link_speed")
        .or_else(|| read_trimmed_file("/sys/class/xdma/xdma0_h2c_0/device/current_link_speed"));
    let pcie_width = read_trimmed_file("/sys/class/xdma/xdma0_control/device/current_link_width")
        .or_else(|| read_trimmed_file("/sys/class/xdma/xdma0_h2c_0/device/current_link_width"));
    let present = !interrupt_lines.is_empty() || pcie_speed.is_some() || pcie_width.is_some();

    serde_json::json!({
        "present": present,
        "interrupts_total": if interrupt_lines.is_empty() {
            None::<u64>
        } else {
            Some(interrupts_total)
        },
        "interrupt_lines": interrupt_lines,
        "pcie": {
            "current_link_speed": pcie_speed,
            "current_link_width": pcie_width,
        }
    })
}

fn systemd_environment_value(environment: &str, key: &str) -> Option<String> {
    environment
        .split_whitespace()
        .find_map(|entry| {
            let entry = entry.trim_matches(|character| character == '"' || character == '\'');
            let (name, value) = entry.split_once('=')?;
            (name == key).then(|| {
                value
                    .trim_matches(|character| character == '"' || character == '\'')
                    .to_string()
            })
        })
        .filter(|value| !value.is_empty())
}

fn xdma_structured_snapshot(path_text: &str) -> serde_json::Value {
    let path = Path::new(path_text);
    let metadata = fs::metadata(path).ok();
    let modified_at_ms = metadata
        .as_ref()
        .and_then(|value| value.modified().ok())
        .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
        .map(|value| value.as_millis() as u64);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0);

    match fs::read_to_string(path) {
        Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(snapshot) => serde_json::json!({
                "present": true,
                "path": path_text,
                "modified_at_ms": modified_at_ms,
                "age_ms": modified_at_ms.map(|value| now_ms.saturating_sub(value)),
                "snapshot": snapshot,
                "read_error": null,
                "parse_error": null,
            }),
            Err(error) => serde_json::json!({
                "present": true,
                "path": path_text,
                "modified_at_ms": modified_at_ms,
                "age_ms": modified_at_ms.map(|value| now_ms.saturating_sub(value)),
                "snapshot": null,
                "read_error": null,
                "parse_error": error.to_string(),
            }),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({
            "present": false,
            "path": path_text,
            "modified_at_ms": null,
            "age_ms": null,
            "snapshot": null,
            "read_error": null,
            "parse_error": null,
        }),
        Err(error) => serde_json::json!({
            "present": false,
            "path": path_text,
            "modified_at_ms": modified_at_ms,
            "age_ms": modified_at_ms.map(|value| now_ms.saturating_sub(value)),
            "snapshot": null,
            "read_error": error.to_string(),
            "parse_error": null,
        }),
    }
}

fn xdma_probe_snapshot() -> serde_json::Value {
    xdma_structured_snapshot(XDMA_TELEMETRY_SNAPSHOT_FILE)
}

fn xdma_operational_snapshot() -> serde_json::Value {
    xdma_structured_snapshot(XDMA_OPERATIONAL_READY_FILE)
}

const RADIO_BACKEND_SWITCH_HELPER: &str =
    "/usr/local/lib/saturn-go/scripts/saturn-radio-backend-switch-root.sh";
const APPLIANCE_POWER_HELPER: &str =
    "/usr/local/lib/saturn-go/scripts/saturn-appliance-power-root.sh";

async fn invoke_radio_backend_helper(_state: &AppState, args: &[&str]) -> Result<String, String> {
    // This helper is intentionally root-owned and has a matching absolute
    // sudoers entry. The mutable web-script mirror under /opt/saturn-go is not
    // an authorized privilege boundary and must never be selected here.
    let helper = PathBuf::from(RADIO_BACKEND_SWITCH_HELPER);
    if !helper.is_file() {
        return Err(format!(
            "radio backend helper is missing: {}",
            helper.display()
        ));
    }
    let mut command = Command::new("sudo");
    command.arg("-n").arg(&helper).args(args);
    command.kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(45), command.output())
        .await
        .map_err(|_| "radio backend transaction timed out after 45 seconds".to_string())?
        .map_err(|error| format!("could not run radio backend helper: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        return Err(if stderr.is_empty() {
            format!(
                "radio backend helper exited with {}: {stdout}",
                output.status
            )
        } else {
            stderr
        });
    }
    Ok(stdout)
}

async fn get_radio_backend(State(state): State<AppState>) -> Response {
    match invoke_radio_backend_helper(&state, &["status"]).await {
        Ok(stdout) => match serde_json::from_str::<serde_json::Value>(&stdout) {
            Ok(status) => {
                Json(serde_json::json!({"status": "ok", "backend": status})).into_response()
            }
            Err(error) => (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "status": "error",
                    "message": format!("backend helper returned invalid JSON: {error}")
                })),
            )
                .into_response(),
        },
        Err(message) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"status": "error", "message": message})),
        )
            .into_response(),
    }
}

async fn set_radio_backend(
    State(state): State<AppState>,
    Json(request): Json<RadioBackendRequest>,
) -> Response {
    let backend = request.backend.trim().to_ascii_lowercase();
    let action = request
        .action
        .as_deref()
        .unwrap_or("switch")
        .trim()
        .to_ascii_lowercase();
    if !matches!(backend.as_str(), "p2" | "xdma" | "bridge") {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "status": "error",
                "message": "backend must be p2, xdma, or bridge"
            })),
        )
            .into_response();
    }
    if !matches!(action.as_str(), "switch" | "start" | "stop") {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "status": "error",
                "message": "action must be switch, start, or stop"
            })),
        )
            .into_response();
    }
    if backend == "bridge" && action == "switch" {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "status": "error",
                "message": "Saturn Bridge supports only start or stop"
            })),
        )
            .into_response();
    }
    match invoke_radio_backend_helper(&state, &[&action, &backend]).await {
        Ok(output) => {
            let status = invoke_radio_backend_helper(&state, &["status"])
                .await
                .ok()
                .and_then(|value| serde_json::from_str::<serde_json::Value>(&value).ok());
            Json(serde_json::json!({
                "status": "ok",
                "action": action,
                "selected": backend,
                "message": output,
                "backend": status,
            }))
            .into_response()
        }
        Err(message) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"status": "error", "message": message})),
        )
            .into_response(),
    }
}

const TCI_BIND_HELPER: &str = "/usr/local/lib/saturn-go/scripts/saturn-tci-bind.sh";
const SATP_CONFIG_HELPER: &str = "/usr/local/lib/saturn-go/scripts/saturn-satp-config.sh";
const SATP_STATUS_FILE: &str = "/run/saturn-bridge/satp-status.json";

#[derive(serde::Deserialize)]
struct TciBindRequest {
    host: String,
    port: u16,
}

#[derive(serde::Deserialize)]
struct SatpConfigRequest {
    enabled: bool,
    host: String,
    port: u16,
    allowed_source_ip: Option<String>,
    jitter_target_frames: u32,
    jitter_capacity_frames: u32,
    audio_loss_timeout_ms: u32,
    #[serde(default = "default_tx_audio_source")]
    tx_audio_source: String,
}

fn default_tx_audio_source() -> String {
    "tci".to_string()
}

async fn invoke_tci_bind_helper(args: &[&str]) -> Result<String, String> {
    let helper = PathBuf::from(TCI_BIND_HELPER);
    if !helper.is_file() {
        return Err(format!("TCI bind helper is missing: {}", helper.display()));
    }
    let mut command = Command::new("sudo");
    command.arg("-n").arg(&helper).args(args);
    command.kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(30), command.output())
        .await
        .map_err(|_| "TCI bind helper timed out after 30 seconds".to_string())?
        .map_err(|error| format!("could not run TCI bind helper: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        return Err(if stderr.is_empty() {
            format!("TCI bind helper exited with {}: {stdout}", output.status)
        } else {
            stderr
        });
    }
    Ok(stdout)
}

async fn invoke_satp_config_helper(args: &[&str]) -> Result<String, String> {
    let helper = PathBuf::from(SATP_CONFIG_HELPER);
    if !helper.is_file() {
        return Err(format!(
            "SATP config helper is missing: {}",
            helper.display()
        ));
    }
    let mut command = Command::new("sudo");
    command.arg("-n").arg(&helper).args(args);
    command.kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(30), command.output())
        .await
        .map_err(|_| "SATP config helper timed out after 30 seconds".to_string())?
        .map_err(|error| format!("could not run SATP config helper: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        return Err(if stderr.is_empty() {
            format!("SATP config helper exited with {}: {stdout}", output.status)
        } else {
            stderr
        });
    }
    Ok(stdout)
}

fn environment_value<'a>(environment: &'a str, key: &str) -> Option<&'a str> {
    environment
        .split_whitespace()
        .filter_map(|entry| entry.strip_prefix(key))
        .last()
}

async fn get_tci_status() -> Response {
    fn strip_journal_prefix(line: &str) -> &str {
        line.split_once("saturn-bridge")
            .map(|(_, rest)| {
                rest.trim_start_matches([
                    '[', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', ']',
                ])
            })
            .and_then(|rest| rest.split_once(": ").map(|(_, msg)| msg))
            .unwrap_or(line)
    }

    let (_, environment) = command_text(
        "systemctl",
        &[
            "show",
            "saturn-bridge.service",
            "-p",
            "Environment",
            "--value",
        ],
    )
    .await;
    let host = environment_value(&environment, "SATURN_BRIDGE_TCI_HOST=")
        .unwrap_or("127.0.0.1")
        .to_string();
    let port = environment_value(&environment, "SATURN_BRIDGE_TCI_PORT=")
        .unwrap_or("50001")
        .to_string();
    let (bridge_active, _) = command_text(
        "systemctl",
        &["is-active", "--quiet", "saturn-bridge.service"],
    )
    .await;

    let (journal_ok, journal) = command_text(
        "journalctl",
        &[
            "-u",
            "saturn-bridge.service",
            "-n",
            "300",
            "--no-pager",
            "-o",
            "short-iso",
        ],
    )
    .await;
    let tci_lines: Vec<String> = journal
        .lines()
        .filter(|line| {
            line.contains("TCI websocket")
                || line.contains("TCI iq_start")
                || line.contains("TCI audio_start")
                || line.contains("TCI accept")
        })
        .rev()
        .take(40)
        .map(|line| strip_journal_prefix(line).to_string())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();

    Json(serde_json::json!({
        "status": "ok",
        "tci": {
            "host": host,
            "port": port,
            "lan_reachable": host != "127.0.0.1",
            "bridge_active": bridge_active,
            "lan_role": "viewer",
            "protocol": "TCI 2.0",
            "device": "Saturn G2",
            "max_clients": 8,
            "permissions": {
                "lan_frequency_control": false,
                "lan_mode_control": false,
                "lan_rx_control": false,
                "lan_ptt_control": false,
                "loopback_operator_control": true
            }
        },
        "journal": {
            "ok": journal_ok,
            "lines": tci_lines,
        }
    }))
    .into_response()
}

async fn bridge_environment() -> String {
    command_text(
        "systemctl",
        &[
            "show",
            "saturn-bridge.service",
            "-p",
            "Environment",
            "--value",
        ],
    )
    .await
    .1
}

fn satp_config_json(environment: &str) -> serde_json::Value {
    let value = |key: &str, default: &str| {
        environment_value(environment, key)
            .unwrap_or(default)
            .to_string()
    };
    let tx_audio_source = value("SATURN_BRIDGE_TX_AUDIO_SOURCE=", "tci");
    let rf_enabled = matches!(
        value("SATURN_REMOTE_TX_RF_ENABLED=", "0").as_str(),
        "1" | "true" | "yes" | "on"
    );
    serde_json::json!({
        "enabled": matches!(value("SATURN_BRIDGE_SATP_ENABLED=", "0").as_str(), "1" | "true" | "yes" | "on"),
        "host": value("SATURN_BRIDGE_SATP_HOST=", "127.0.0.1"),
        "port": value("SATURN_BRIDGE_SATP_PORT=", "50100").parse::<u16>().unwrap_or(50100),
        "allowed_source_ip": environment_value(environment, "SATURN_BRIDGE_SATP_ALLOWED_SOURCE_IP="),
        "sample_rate": 48000,
        "sample_format": "float32_le",
        "channels": 1,
        "frames_per_packet": 128,
        "jitter_target_frames": value("SATURN_BRIDGE_SATP_JITTER_TARGET_FRAMES=", "512").parse::<u32>().unwrap_or(512),
        "jitter_capacity_frames": value("SATURN_BRIDGE_SATP_JITTER_CAPACITY_FRAMES=", "4096").parse::<u32>().unwrap_or(4096),
        "audio_loss_timeout_ms": value("SATURN_BRIDGE_SATP_AUDIO_LOSS_TIMEOUT_MS=", "250").parse::<u32>().unwrap_or(250),
        "tx_audio_source": tx_audio_source,
        "sink": if tx_audio_source == "satp" { "tx_thread" } else { "null" },
        "tx_chain_connected": tx_audio_source == "satp",
        "rf_enabled": rf_enabled
    })
}

async fn get_satp_config() -> Response {
    let environment = bridge_environment().await;
    Json(serde_json::json!({"status": "ok", "satp": satp_config_json(&environment)}))
        .into_response()
}

async fn get_satp_status() -> Response {
    let environment = bridge_environment().await;
    let config = satp_config_json(&environment);
    let runtime = fs::read_to_string(SATP_STATUS_FILE)
        .ok()
        .filter(|text| text.len() <= 1024 * 1024)
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let runtime_stale = runtime
        .as_ref()
        .and_then(|value| value.get("updated_unix_ms"))
        .and_then(serde_json::Value::as_u64)
        .is_none_or(|updated| now_ms.saturating_sub(updated) > 5_000);
    Json(serde_json::json!({
        "status": "ok",
        "config": config,
        "runtime": runtime,
        "runtime_stale": runtime_stale,
    }))
    .into_response()
}

async fn set_satp_settings(Json(request): Json<SatpConfigRequest>) -> Response {
    let host = request.host.trim();
    if host.parse::<std::net::Ipv4Addr>().is_err() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "SATP host must be a plain IPv4 address",
        );
    }
    let allowed_source = request.allowed_source_ip.as_deref().unwrap_or("").trim();
    let tx_audio_source = request.tx_audio_source.trim().to_ascii_lowercase();
    if !matches!(tx_audio_source.as_str(), "tci" | "satp") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "TX audio source must be 'tci' or 'satp'",
        );
    }
    if !allowed_source.is_empty() && allowed_source.parse::<std::net::Ipv4Addr>().is_err() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "allowed SATP source must be empty or a plain IPv4 address",
        );
    }
    if request.port == 0
        || request.jitter_target_frames < 128
        || request.jitter_target_frames > request.jitter_capacity_frames
        || request.jitter_capacity_frames < 512
        || request.jitter_capacity_frames > 65_536
        || !request.jitter_target_frames.is_multiple_of(128)
        || !request.jitter_capacity_frames.is_multiple_of(128)
        || !(100..=5_000).contains(&request.audio_loss_timeout_ms)
    {
        return json_error(StatusCode::BAD_REQUEST, "invalid SATP configuration bounds");
    }
    let enabled = if request.enabled { "1" } else { "0" };
    let port = request.port.to_string();
    let allowed_source = if allowed_source.is_empty() {
        "-"
    } else {
        allowed_source
    };
    let target = request.jitter_target_frames.to_string();
    let capacity = request.jitter_capacity_frames.to_string();
    let timeout = request.audio_loss_timeout_ms.to_string();
    match invoke_satp_config_helper(&[
        "set",
        enabled,
        host,
        &port,
        allowed_source,
        &target,
        &capacity,
        &timeout,
        &tx_audio_source,
    ])
    .await
    {
        Ok(stdout) => Json(serde_json::json!({"status": "ok", "message": stdout})).into_response(),
        Err(message) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"status": "error", "message": message})),
        )
            .into_response(),
    }
}

async fn set_tci_settings(Json(request): Json<TciBindRequest>) -> Response {
    let host = request.host.trim();
    if host.parse::<std::net::Ipv4Addr>().is_err() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "host must be a plain IPv4 address (e.g. 192.168.0.139)",
        );
    }
    if request.port == 0 {
        return json_error(StatusCode::BAD_REQUEST, "port must be between 1 and 65535");
    }
    let port_text = request.port.to_string();
    match invoke_tci_bind_helper(&["set", host, &port_text]).await {
        Ok(stdout) => {
            Json(serde_json::json!({ "status": "ok", "message": stdout })).into_response()
        }
        Err(message) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "status": "error", "message": message })),
        )
            .into_response(),
    }
}

async fn set_appliance_power(
    State(state): State<AppState>,
    Json(request): Json<AppliancePowerRequest>,
) -> Response {
    if request.action.trim().to_ascii_lowercase() != "poweroff"
        || request.confirmation.trim() != "POWER OFF"
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "status": "error",
                "message": "poweroff requires confirmation text POWER OFF"
            })),
        )
            .into_response();
    }

    let shutdown = shutdown_controller::status();
    let active_operations = shutdown
        .get("active_operations")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !active_operations.is_empty() {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "status": "error",
                "message": "G2 shutdown is blocked while maintenance operations are active",
                "active_operations": active_operations,
            })),
        )
            .into_response();
    }

    if let Err(message) = invoke_radio_backend_helper(&state, &["stop"]).await {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "status": "error",
                "message": format!("could not stop the selected radio backend: {message}")
            })),
        )
            .into_response();
    }

    let helper = PathBuf::from(APPLIANCE_POWER_HELPER);
    if !helper.is_file() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "status": "error",
                "message": format!("appliance power helper is missing: {}", helper.display())
            })),
        )
            .into_response();
    }
    let output = Command::new("sudo")
        .arg("-n")
        .arg(&helper)
        .arg("schedule-poweroff")
        .kill_on_drop(true)
        .output()
        .await;
    match output {
        Ok(output) if output.status.success() => {
            let backend = invoke_radio_backend_helper(&state, &["status"])
                .await
                .ok()
                .and_then(|value| serde_json::from_str::<serde_json::Value>(&value).ok());
            (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({
                    "status": "poweroff_scheduled",
                    "message": "Radio services stopped safely. The G2 will power off in a few seconds.",
                    "backend": backend,
                })),
            )
                .into_response()
        }
        Ok(output) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "status": "error",
                "message": format!("poweroff scheduling failed after radio shutdown: {}", output_error_text(&output))
            })),
        )
            .into_response(),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "status": "error",
                "message": format!("could not start the appliance power helper: {error}")
            })),
        )
            .into_response(),
    }
}

fn xdma_operational_is_ready(
    p2_active: bool,
    direct_requested: bool,
    operational: &serde_json::Value,
) -> bool {
    !p2_active
        && direct_requested
        && operational["present"].as_bool().unwrap_or(false)
        && operational["parse_error"].is_null()
        && operational["snapshot"]["backend"].as_str() == Some("xdma")
        && operational["snapshot"]["status"].as_str() == Some("ready")
        && (operational["snapshot"]["rf_safe"].as_bool() == Some(true)
            || operational["snapshot"]["metrics"]["tx_keyed"].as_bool() == Some(true))
        && operational["snapshot"]["metrics"]["tx_capable"].as_bool() == Some(true)
        && operational["snapshot"]["metrics"]["dma_reads"]
            .as_u64()
            .is_some_and(|count| count >= 4)
        && operational["snapshot"]["metrics"]["iq_pairs"]
            .as_u64()
            .is_some_and(|count| count >= 1_024)
        && operational["age_ms"]
            .as_u64()
            .is_some_and(|age| age <= 5_000)
}

fn guarded_direct_operator(status: &serde_json::Value, invocation: &str) -> bool {
    !invocation.is_empty()
        && status["transaction_status"] == "guarded-trial"
        && status["operational_status"] == "reserved"
        && status["selected"] == "xdma"
        && status["services"]["p2app"] == "inactive"
        && status["services"]["saturn_bridge"] == "active"
        && status["owner_lease"]["owner"] == "xdma"
        && status["owner_lease"]["state"] == "ACTIVE"
        && status["owner_lease"]["invocation"] == invocation
}

fn guarded_direct_receive_ready(operational: &serde_json::Value, pid: u32) -> bool {
    let snapshot = &operational["snapshot"];
    operational["present"] == true
        && operational["parse_error"].is_null()
        && operational["age_ms"]
            .as_u64()
            .is_some_and(|age| age <= 5_000)
        && snapshot["backend"] == "xdma"
        && snapshot["tx_owner"] == "shared"
        && snapshot["phase"] == "shared-ready-off"
        && snapshot["shared_host"]["receive_ready"] == true
        && snapshot["metrics"]["pid"].as_u64() == Some(u64::from(pid))
        && snapshot["metrics"]["tx_keyed"] == false
        && snapshot["metrics"]["tx_stream"] == false
}

// This is receive telemetry only. Never promote a shared heartbeat to the
// legacy RX/TX operational contract or grant guarded trial ownership.
fn shared_direct_receive_ready(operational: &serde_json::Value, pid: u32, now_ms: u64) -> bool {
    let snapshot = &operational["snapshot"];
    let host = &snapshot["shared_host"];
    pid > 0
        && guarded_direct_receive_ready(operational, pid)
        && operational["read_error"].is_null()
        && snapshot["schema_version"] == 1
        && snapshot["source"] == "saturn-bridge"
        && snapshot["status"] == "review-only"
        && snapshot
            .get("rf_safe")
            .is_some_and(serde_json::Value::is_null)
        && snapshot["rf_qualified"] == false
        && snapshot["updated_at_ms"]
            .as_u64()
            .is_some_and(|t| t <= now_ms.saturating_add(1_000) && now_ms.saturating_sub(t) <= 5_000)
        && snapshot["metrics"]["source_pin"]
            .as_str()
            .is_some_and(|pin| {
                pin.len() == 64
                    && pin
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
        && host["schema"] == "shared-owner-v1"
        && host["clean_idle"] == true
        && host["rx_frames"].as_u64().is_some_and(|n| n >= 4)
        && host["rx_iq_pairs"].as_u64().is_some_and(|n| n >= 1_024)
}

fn xdma_bridge_telemetry(
    p2_active: bool,
    p2_service_state: &str,
    bridge_environment: &str,
    guard_status: Option<&serde_json::Value>,
    bridge_main_pid: Option<u32>,
    bridge_invocation: &str,
) -> serde_json::Value {
    const DEVICE_NODES: [(&str, &str, bool); 6] = [
        ("registers", "/dev/xdma0_user", true),
        ("control", "/dev/xdma0_control", true),
        ("ddc_iq", "/dev/xdma0_c2h_0", true),
        ("codec_mic", "/dev/xdma0_c2h_1", false),
        ("duc_iq", "/dev/xdma0_h2c_0", true),
        ("codec_speaker", "/dev/xdma0_h2c_1", false),
    ];

    let module_loaded = Path::new("/sys/module/xdma").is_dir();
    let devices = DEVICE_NODES
        .iter()
        .map(|(name, path, required)| {
            let metadata = fs::metadata(path).ok();
            serde_json::json!({
                "name": name,
                "path": path,
                "required": required,
                "present": metadata.is_some(),
                "mode": metadata
                    .as_ref()
                    .map(|value| format!("{:04o}", value.permissions().mode() & 0o7777)),
            })
        })
        .collect::<Vec<_>>();
    let required_devices_ready = devices.iter().all(|device| {
        !device["required"].as_bool().unwrap_or(false)
            || device["present"].as_bool().unwrap_or(false)
    });

    let configured_backend =
        systemd_environment_value(bridge_environment, "SATURN_BRIDGE_RADIO_BACKEND")
            .or_else(|| systemd_environment_value(bridge_environment, "SATURN_BRIDGE_BACKEND"))
            .unwrap_or_else(|| "p2".to_string())
            .to_ascii_lowercase();
    let requested_backend = match guard_status {
        Some(status) => status["requested"].as_str().unwrap_or("unknown"),
        None => configured_backend.as_str(),
    };
    let direct_requested = matches!(requested_backend, "xdma" | "direct" | "direct-xdma");
    let operational = xdma_operational_snapshot();
    let direct_operational = guard_status.is_none()
        && xdma_operational_is_ready(p2_active, direct_requested, &operational);
    let guarded_owner = !p2_active
        && guard_status.is_some_and(|status| guarded_direct_operator(status, bridge_invocation));
    let guarded_receive_ready = guarded_owner
        && module_loaded
        && required_devices_ready
        && bridge_main_pid.is_some_and(|pid| guarded_direct_receive_ready(&operational, pid));
    let collected_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0);
    let shared_receive_ready = guard_status.is_none()
        && direct_requested
        && !p2_active
        && p2_service_state.trim() == "inactive"
        && module_loaded
        && required_devices_ready
        && bridge_main_pid
            .is_some_and(|pid| shared_direct_receive_ready(&operational, pid, collected_at_ms));
    let active_backend = if p2_active {
        Some("p2")
    } else if direct_operational || guarded_owner || shared_receive_ready {
        Some("xdma")
    } else {
        None
    };
    let direct_state = if p2_active {
        "inactive"
    } else if guarded_receive_ready {
        "trial-receiving"
    } else if guarded_owner {
        "trial-awaiting-receive"
    } else if guard_status.is_some() {
        "guarded"
    } else if shared_receive_ready {
        "shared-receiving"
    } else if direct_operational {
        "active"
    } else if module_loaded && required_devices_ready {
        "available"
    } else {
        "unavailable"
    };
    let direct_message = match direct_state {
        "inactive" => "Direct XDMA is idle because p2app.service owns the FPGA.",
        "active" => {
            "Direct XDMA owns the FPGA and is publishing a fresh RX/TX data-plane heartbeat."
        }
        "shared-receiving" => {
            "Shared XDMA receive heartbeat is current. Physical RF state is unverified."
        }
        "trial-receiving" => {
            "The guarded Direct Bridge owns XDMA and is publishing a fresh receive-only heartbeat."
        }
        "trial-awaiting-receive" => {
            "Direct XDMA is reserved by the trial Bridge. A fresh receive heartbeat is pending."
        }
        "guarded" => "The isolated trial profile controls XDMA ownership.",
        "available" if direct_requested => {
            "Direct XDMA is requested, but its RX data-plane heartbeat is not ready."
        }
        "available" => {
            "Direct XDMA hardware is available for guarded probes; no production backend owns it."
        }
        _ => "Direct XDMA hardware is not ready.",
    };
    let driver_status = if module_loaded && required_devices_ready {
        "ready"
    } else if module_loaded {
        "degraded"
    } else {
        "unavailable"
    };

    serde_json::json!({
        "schema_version": 1,
        "collected_at_ms": collected_at_ms,
        "backend": {
            "requested": requested_backend,
            "active": active_backend,
            "p2_service_state": p2_service_state.trim(),
            "direct_state": direct_state,
            "direct_operational": direct_operational,
            "guarded_receive_ready": guarded_receive_ready,
            "shared_receive_ready": shared_receive_ready,
            "implementation_phase": 7,
            "message": direct_message,
        },
        "driver": {
            "status": driver_status,
            "module_loaded": module_loaded,
            "required_devices_ready": required_devices_ready,
            "parameters": {
                "completion_kthread_priority": read_trimmed_file(
                    "/sys/module/xdma/parameters/completion_kthread_priority"
                ),
                "completion_wq_highpri": read_trimmed_file(
                    "/sys/module/xdma/parameters/completion_wq_highpri"
                ),
                "transfer_latency_warn_us": read_trimmed_file(
                    "/sys/module/xdma/parameters/transfer_latency_warn_us"
                ),
            },
            "devices": devices,
        },
        "runtime": xdma_interrupt_telemetry(),
        "operational": operational,
        "last_validation": xdma_probe_snapshot(),
    })
}

fn strip_trailing_dns_dot(value: &str) -> String {
    value.trim().trim_end_matches('.').to_string()
}

fn tailscale_remote_url(dns_name: &str) -> Option<String> {
    let dns_name = strip_trailing_dns_dot(dns_name);
    if dns_name.is_empty() {
        None
    } else {
        Some(format!(
            "https://{dns_name}/remote-next?transport=split&tx_opus=1&tx_cfc=1"
        ))
    }
}

async fn get_tailscale_status() -> Response {
    let (version_ok, version_text) = command_text("tailscale", &["version"]).await;
    let installed = version_ok || !version_text.starts_with("error:");
    let version = installed
        .then(|| version_text.lines().next().unwrap_or("").trim().to_string())
        .filter(|value| !value.is_empty());

    let (active_ok, active) = command_text("systemctl", &["is-active", "tailscaled.service"]).await;
    let (_, enabled) = command_text("systemctl", &["is-enabled", "tailscaled.service"]).await;

    let mut backend_state = String::new();
    let mut hostname = String::new();
    let mut dns_name = String::new();
    let mut tailnet_name = String::new();
    let mut tailscale_ips = Vec::<String>::new();
    let mut status_json = serde_json::Value::Null;
    let mut status_error = serde_json::Value::Null;

    if installed {
        let (status_ok, status_text) = command_text("tailscale", &["status", "--json"]).await;
        if status_ok {
            match serde_json::from_str::<serde_json::Value>(&status_text) {
                Ok(value) => {
                    backend_state = value
                        .get("BackendState")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    hostname = value
                        .get("Self")
                        .and_then(|v| v.get("HostName"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    dns_name = value
                        .get("Self")
                        .and_then(|v| v.get("DNSName"))
                        .and_then(|v| v.as_str())
                        .map(strip_trailing_dns_dot)
                        .unwrap_or_default();
                    tailnet_name = value
                        .get("CurrentTailnet")
                        .and_then(|v| v.get("Name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if let Some(values) = value
                        .get("Self")
                        .and_then(|v| v.get("TailscaleIPs"))
                        .and_then(|v| v.as_array())
                    {
                        tailscale_ips = values
                            .iter()
                            .filter_map(|value| value.as_str().map(|s| s.to_string()))
                            .collect();
                    }
                    status_json = value;
                }
                Err(e) => {
                    status_error = serde_json::json!(format!("invalid tailscale status JSON: {e}"));
                }
            }
        } else {
            status_error = serde_json::json!(status_text);
        }
    }

    let mut serve_text = String::new();
    let mut serve_json = serde_json::Value::Null;
    let mut serve_error = serde_json::Value::Null;
    let mut serve_configured = false;
    if installed {
        let (serve_ok, raw_serve_text) =
            command_text("tailscale", &["serve", "status", "--json"]).await;
        if serve_ok {
            serve_text = raw_serve_text.clone();
            serve_configured = !raw_serve_text.trim().is_empty()
                && raw_serve_text.trim() != "{}"
                && raw_serve_text.trim() != "null";
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw_serve_text) {
                serve_json = value;
            }
        } else {
            serve_error = serde_json::json!(raw_serve_text);
        }
    }

    let level = if !installed {
        "bad"
    } else if !active_ok || active.trim() != "active" {
        "warn"
    } else if backend_state == "Running" {
        "ok"
    } else if backend_state.is_empty() {
        "unknown"
    } else {
        "warn"
    };

    let summary = if !installed {
        "Tailscale CLI is not installed.".to_string()
    } else if !active_ok || active.trim() != "active" {
        format!("tailscaled.service is {}.", active.trim())
    } else if backend_state == "Running" {
        "Tailscale is running.".to_string()
    } else if backend_state.is_empty() {
        "Tailscale status is unknown.".to_string()
    } else {
        format!("Tailscale backend state is {backend_state}.")
    };

    Json(serde_json::json!({
        "status": "ok",
        "level": level,
        "summary": summary,
        "installed": installed,
        "version": version,
        "service": {
            "active": active.trim(),
            "enabled": enabled.trim(),
        },
        "tailscale": {
            "backend_state": backend_state,
            "hostname": hostname,
            "dns_name": dns_name,
            "tailnet": tailnet_name,
            "ips": tailscale_ips,
            "raw_status": status_json,
            "status_error": status_error,
        },
        "serve": {
            "configured": serve_configured,
            "raw_status": serve_json,
            "text": serve_text,
            "error": serve_error,
        },
        "remote_url": tailscale_remote_url(&dns_name),
    }))
    .into_response()
}

async fn get_bridge_diag(State(state): State<AppState>) -> Response {
    fn strip_journal_prefix(line: &str) -> &str {
        line.split_once("saturn-bridge")
            .map(|(_, rest)| {
                rest.trim_start_matches([
                    '[', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', ']',
                ])
            })
            .and_then(|rest| rest.split_once(": ").map(|(_, msg)| msg))
            .unwrap_or(line)
    }

    fn parse_diag_fields(line: &str) -> BTreeMap<String, serde_json::Value> {
        let mut fields = BTreeMap::<String, serde_json::Value>::new();
        let Some((_, rest)) = line.split_once("diag ") else {
            return fields;
        };
        for token in rest.split_whitespace() {
            let Some((key, value)) = token.split_once('=') else {
                continue;
            };
            let json_value = if value == "-" {
                serde_json::Value::Null
            } else if let Ok(v) = value.parse::<i64>() {
                serde_json::json!(v)
            } else if let Ok(v) = value.parse::<f64>() {
                serde_json::json!(v)
            } else {
                serde_json::json!(value)
            };
            fields.insert(key.to_string(), json_value);
        }
        fields
    }

    let service_name = "saturn-bridge.service";
    let (active_ok, active) = command_text("systemctl", &["is-active", service_name]).await;
    let (_, enabled) = command_text("systemctl", &["is-enabled", service_name]).await;
    let (_, main_pid_text) = command_text(
        "systemctl",
        &["show", "-p", "MainPID", "--value", service_name],
    )
    .await;
    let (_, environment) = command_text(
        "systemctl",
        &["show", "-p", "Environment", "--value", service_name],
    )
    .await;
    let (p2_active_ok, p2_active) =
        command_text("systemctl", &["is-active", "p2app.service"]).await;
    let (journal_ok, journal) = command_text(
        "journalctl",
        &[
            "-u",
            service_name,
            "-n",
            "180",
            "--no-pager",
            "-o",
            "short-iso",
        ],
    )
    .await;
    let main_pid = main_pid_text.trim().parse::<u32>().ok().filter(|v| *v > 0);
    let running_exe = main_pid.and_then(|pid| {
        fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .map(|p| p.display().to_string())
    });

    let lines: Vec<&str> = journal.lines().collect();
    let diag_lines: Vec<String> = lines
        .iter()
        .filter(|line| line.contains("saturn-bridge: diag "))
        .rev()
        .take(20)
        .map(|line| strip_journal_prefix(line).to_string())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let status_lines: Vec<String> = lines
        .iter()
        .filter(|line| {
            line.contains("saturn-bridge: vfoA=")
                || line.contains("saturn-bridge: TX ")
                || line.contains("saturn-bridge: remote TX")
                || line.contains("saturn-bridge: clamping remote TX")
        })
        .rev()
        .take(20)
        .map(|line| strip_journal_prefix(line).to_string())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let latest_diag = diag_lines.last().map(|line| {
        serde_json::json!({
            "line": line,
            "fields": parse_diag_fields(line),
        })
    });
    let latest_status = status_lines.last().cloned();
    let guard_status = if Path::new("/etc/saturn-radio-owner-trial.json")
        .try_exists()
        .unwrap_or(true)
    {
        Some(
            invoke_radio_backend_helper(&state, &["status"])
                .await
                .ok()
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or(serde_json::Value::Null),
        )
    } else {
        None
    };
    let invocation = if guard_status.is_some() && active_ok {
        command_text(
            "systemctl",
            &["show", "-p", "InvocationID", "--value", service_name],
        )
        .await
        .1
    } else {
        String::new()
    };
    let xdma = xdma_bridge_telemetry(
        p2_active_ok,
        &p2_active,
        &environment,
        guard_status.as_ref(),
        main_pid.filter(|_| active_ok && active.trim() == "active"),
        invocation.trim(),
    );

    Json(serde_json::json!({
        "status": "ok",
        "bridge": {
            "service": {
                "name": service_name,
                "active": active,
                "active_ok": active_ok,
                "enabled": enabled,
                "main_pid": main_pid_text.trim(),
                "running_exe": running_exe,
                "environment": environment,
            },
            "journal": {
                "ok": journal_ok,
                "source": "journalctl -u saturn-bridge.service -n 180 --no-pager -o short-iso",
                "latest_diag": latest_diag,
                "latest_status": latest_status,
                "diag_lines": diag_lines,
                "status_lines": status_lines,
            },
            "xdma": xdma,
        }
    }))
    .into_response()
}

async fn get_p23_status(State(state): State<AppState>) -> Response {
    fn adc_peak_telemetry_info(service_main_pid: Option<u32>) -> serde_json::Value {
        let control = PathBuf::from(P23_ADC_PEAK_TELEMETRY_ENABLE_FILE);
        let snapshot = PathBuf::from(P23_ADC_PEAK_TELEMETRY_JSON_FILE);
        let enabled = control.exists();
        let metadata = fs::metadata(&snapshot).ok();
        let snapshot_exists = metadata.is_some();
        let modified = metadata
            .as_ref()
            .and_then(|m| m.modified().ok())
            .map(|t| chrono::DateTime::<Local>::from(t).to_rfc3339());
        let (current, read_error, parse_error) = if snapshot_exists {
            match fs::read_to_string(&snapshot) {
                Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
                    Ok(value) => (Some(value), None, None),
                    Err(error) => (None, None, Some(error.to_string())),
                },
                Err(error) => (None, Some(error.to_string()), None),
            }
        } else {
            (None, None, None)
        };
        let snapshot_pid = current
            .as_ref()
            .and_then(|value| value.get("pid"))
            .and_then(|value| value.as_u64())
            .and_then(|value| u32::try_from(value).ok());
        let pid_matches_service = matches!(
            (snapshot_pid, service_main_pid),
            (Some(snapshot_pid), Some(service_pid)) if snapshot_pid == service_pid
        );
        let snapshot_timestamp = current
            .as_ref()
            .and_then(|value| value.get("timestamp_epoch"))
            .and_then(|value| value.as_u64());
        let now_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let age_seconds = snapshot_timestamp.map(|timestamp| now_epoch.saturating_sub(timestamp));
        let state = if !enabled {
            "disabled"
        } else if !snapshot_exists {
            "waiting_for_radio"
        } else if read_error.is_some() {
            "unreadable"
        } else if parse_error.is_some() {
            "invalid"
        } else if !pid_matches_service {
            "stale_process"
        } else if age_seconds.is_some_and(|age| age > 5) {
            "stale"
        } else {
            "live"
        };

        serde_json::json!({
            "state": state,
            "enabled": enabled,
            "control_file": control.display().to_string(),
            "snapshot_file": snapshot.display().to_string(),
            "snapshot_exists": snapshot_exists,
            "snapshot_readable": current.is_some() && read_error.is_none() && parse_error.is_none(),
            "modified": modified,
            "age_seconds": age_seconds,
            "snapshot_pid": snapshot_pid,
            "pid_matches_service": pid_matches_service,
            "read_error": read_error,
            "parse_error": parse_error,
            "current": current,
        })
    }

    fn file_info(path: &Path) -> serde_json::Value {
        match fs::metadata(path) {
            Ok(meta) => {
                let modified = meta
                    .modified()
                    .ok()
                    .map(|t| chrono::DateTime::<Local>::from(t).to_rfc3339());
                serde_json::json!({
                    "path": path.display().to_string(),
                    "exists": true,
                    "is_file": meta.is_file(),
                    "size_bytes": meta.len(),
                    "modified": modified,
                })
            }
            Err(_) => serde_json::json!({
                "path": path.display().to_string(),
                "exists": false,
            }),
        }
    }

    fn dir_info(path: &Path) -> serde_json::Value {
        serde_json::json!({
            "path": path.display().to_string(),
            "exists": path.is_dir(),
        })
    }

    fn systemd_env_value(env_text: &str, key: &str) -> Option<String> {
        let prefix = format!("{key}=");
        env_text
            .split_whitespace()
            .find_map(|token| token.strip_prefix(&prefix).map(str::to_string))
    }

    fn parse_boolish(value: Option<&str>) -> Option<bool> {
        match value.map(|v| v.trim().to_ascii_lowercase()) {
            Some(v) if matches!(v.as_str(), "1" | "true" | "yes" | "on") => Some(true),
            Some(v) if matches!(v.as_str(), "0" | "false" | "no" | "off") => Some(false),
            _ => None,
        }
    }

    async fn systemctl_text(args: &[&str]) -> String {
        match Command::new("systemctl").args(args).output().await {
            Ok(out) => {
                let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !text.is_empty() {
                    text
                } else {
                    output_error_text(&out)
                }
            }
            Err(e) => format!("error: {e}"),
        }
    }

    let repo_root = current_repo_root(&state);
    let p2_dir = repo_root.join("sw_projects/P2_app");
    let p2_bin = p2_dir.join("p2app");

    let deploy_root = PathBuf::from("/opt/saturn-go/p23-apps");
    let deploy_p2 = deploy_root.join("p2app");
    let current_link = deploy_root.join("current");
    let override_file =
        PathBuf::from("/etc/systemd/system/p2app.service.d/10-saturn-p23-switch.conf");
    let service_name = "p2app.service";

    let symlink_meta = fs::symlink_metadata(&current_link).ok();
    let current_target = fs::read_link(&current_link)
        .ok()
        .map(|p| p.display().to_string());
    let current_target_abs = fs::canonicalize(&current_link)
        .ok()
        .map(|p| p.display().to_string());
    let selected_app = match current_target_abs.as_deref() {
        Some(v) if v == deploy_p2.display().to_string() => Some("p2"),
        _ => None,
    };

    let active = systemctl_text(&["is-active", service_name]).await;
    let enabled = systemctl_text(&["is-enabled", service_name]).await;
    let main_pid_text = systemctl_text(&["show", "-p", "MainPID", "--value", service_name]).await;
    let service_execstart_text =
        systemctl_text(&["show", "-p", "ExecStart", "--value", service_name]).await;
    let service_environment_text =
        systemctl_text(&["show", "-p", "Environment", "--value", service_name]).await;
    let main_pid = main_pid_text.trim().parse::<u32>().ok().filter(|v| *v > 0);
    let proc_exe_path = main_pid.and_then(|pid| fs::read_link(format!("/proc/{pid}/exe")).ok());
    let configured_exe_path = p23_exec_path_from_systemd(&service_execstart_text);
    let (running_exe_path, running_exe_source) = match proc_exe_path {
        Some(path) => (Some(path), Some("proc")),
        None if main_pid.is_some() => (configured_exe_path, Some("systemd_execstart")),
        None => (None, None),
    };
    let running_exe_sha256 = running_exe_path
        .as_deref()
        .and_then(|path| sha256_file_hex(path).ok());
    let running_exe = running_exe_path.map(|path| path.display().to_string());

    let override_contents = fs::read_to_string(&override_file).ok();
    let override_execstart = override_contents.as_deref().and_then(|text| {
        text.lines()
            .map(str::trim)
            .find(|line| line.starts_with("ExecStart=") && *line != "ExecStart=")
            .map(|s| s.to_string())
    });
    let override_panel_mode = override_contents.as_deref().and_then(|text| {
        text.lines().map(str::trim).find_map(|line| {
            line.strip_prefix("Environment=SATURN_FRONT_PANEL_MODE=")
                .map(str::to_string)
        })
    });
    let override_saturn_metadata = override_contents.as_deref().and_then(|text| {
        text.lines().map(str::trim).find_map(|line| {
            let meta = line.strip_prefix("# saturn-p23 ")?;
            let mut mode = None::<String>;
            let mut panel = None::<String>;
            for token in meta.split_whitespace() {
                if let Some(v) = token.strip_prefix("mode=") {
                    mode = Some(v.to_string());
                } else if let Some(v) = token.strip_prefix("panel=") {
                    panel = Some(v.to_string());
                }
            }
            Some(serde_json::json!({
                "mode": mode,
                "panel": panel,
            }))
        })
    });
    let service_environment_error = service_environment_text
        .strip_prefix("error: ")
        .map(str::to_string);
    let service_panel_mode =
        systemd_env_value(&service_environment_text, "SATURN_FRONT_PANEL_MODE");
    let rt_enable_raw = systemd_env_value(&service_environment_text, "SATURN_P3_RT_AUDIO_ENABLE");
    let rt_policy = systemd_env_value(&service_environment_text, "SATURN_P3_RT_AUDIO_POLICY");
    let rt_priority_raw =
        systemd_env_value(&service_environment_text, "SATURN_P3_RT_AUDIO_PRIORITY");
    let rt_priority = rt_priority_raw
        .as_deref()
        .and_then(|value| value.parse::<i32>().ok());
    let rt_cpus = systemd_env_value(&service_environment_text, "SATURN_P3_RT_AUDIO_CPUS");
    let rt_enabled = parse_boolish(rt_enable_raw.as_deref()).unwrap_or(false);
    let rt_configured = rt_enable_raw.is_some()
        || rt_policy.is_some()
        || rt_priority_raw.is_some()
        || rt_cpus.is_some();
    let mut relevant_environment = BTreeMap::<String, String>::new();
    if let Some(value) = service_panel_mode.clone() {
        relevant_environment.insert("SATURN_FRONT_PANEL_MODE".to_string(), value);
    }
    if let Some(value) = rt_enable_raw.clone() {
        relevant_environment.insert("SATURN_P3_RT_AUDIO_ENABLE".to_string(), value);
    }
    if let Some(value) = rt_policy.clone() {
        relevant_environment.insert("SATURN_P3_RT_AUDIO_POLICY".to_string(), value);
    }
    if let Some(value) = rt_priority_raw.clone() {
        relevant_environment.insert("SATURN_P3_RT_AUDIO_PRIORITY".to_string(), value);
    }
    if let Some(value) = rt_cpus.clone() {
        relevant_environment.insert("SATURN_P3_RT_AUDIO_CPUS".to_string(), value);
    }

    Json(serde_json::json!({
        "status": "ok",
        "p23": {
            "repo_root": repo_root.display().to_string(),
            "service": {
                "name": service_name,
                "active": active,
                "enabled": enabled,
                "main_pid": main_pid,
                "running_exe": running_exe,
                "running_exe_source": running_exe_source,
                "running_exe_sha256": running_exe_sha256,
            },
            "sources": {
                "p2_dir": dir_info(&p2_dir),
                "p2_bin": file_info(&p2_bin),
            },
            "deployed": {
                "deploy_root": dir_info(&deploy_root),
                "p2_bin": file_info(&deploy_p2),
                "current": {
                    "path": current_link.display().to_string(),
                    "exists": symlink_meta.is_some(),
                    "is_symlink": symlink_meta.as_ref().map(|m| m.file_type().is_symlink()).unwrap_or(false),
                    "target": current_target,
                    "target_abs": current_target_abs,
                    "selected_app": selected_app,
                }
            },
            "override": {
                "path": override_file.display().to_string(),
                "exists": override_file.exists(),
                "exec_start": override_execstart,
                "panel_mode": override_panel_mode,
                "panel_mode_effective": service_panel_mode.clone().or_else(|| override_panel_mode.clone()),
                "saturn_meta": override_saturn_metadata,
                "contents": override_contents,
            },
            "service_runtime": {
                "source": "systemctl show -p Environment --value",
                "error": service_environment_error,
                "front_panel_mode": service_panel_mode.clone().or_else(|| override_panel_mode.clone()),
                "environment": relevant_environment,
                "audio_rt": {
                    "configured": rt_configured,
                    "enabled": rt_enabled,
                    "enable_raw": rt_enable_raw,
                    "policy": rt_policy,
                    "priority": rt_priority,
                    "priority_raw": rt_priority_raw,
                    "cpus": rt_cpus,
                }
            },
            "adc_peak_telemetry": adc_peak_telemetry_info(main_pid),
        }
    }))
    .into_response()
}

async fn set_p23_adc_telemetry(Json(req): Json<P23AdcTelemetryRequest>) -> Response {
    let control = PathBuf::from(P23_ADC_PEAK_TELEMETRY_ENABLE_FILE);
    let snapshot = PathBuf::from(P23_ADC_PEAK_TELEMETRY_JSON_FILE);

    let result = if req.enabled {
        fs::write(&control, b"1\n")
    } else {
        let _ = fs::remove_file(&control);
        let _ = fs::remove_file(&snapshot);
        Ok(())
    };

    match result {
        Ok(_) => Json(serde_json::json!({
            "status": "ok",
            "enabled": req.enabled,
            "control_file": control.display().to_string(),
            "snapshot_file": snapshot.display().to_string(),
        }))
        .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "status": "error",
                "message": format!("failed to update ADC telemetry toggle: {e}")
            })),
        )
            .into_response(),
    }
}

fn performance_benchmark_file(state: &AppState) -> PathBuf {
    state
        .remote_settings_file
        .parent()
        .unwrap_or_else(|| Path::new("/var/lib/saturn-state"))
        .join("performance_benchmarks.json")
}

async fn get_performance_benchmarks(State(state): State<AppState>) -> Response {
    let path = performance_benchmark_file(&state);
    match load_performance_benchmarks(&path).await {
        Ok(file) => Json(serde_json::json!({
            "status": "ok",
            "path": path.display().to_string(),
            "history": file,
        }))
        .into_response(),
        Err(message) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "status": "error", "message": message })),
        )
            .into_response(),
    }
}

async fn post_performance_benchmark(
    State(state): State<AppState>,
    Json(run): Json<PerformanceBenchmarkRun>,
) -> Response {
    let path = performance_benchmark_file(&state);
    match save_performance_benchmark(&path, run).await {
        Ok(file) => Json(serde_json::json!({
            "status": "ok",
            "path": path.display().to_string(),
            "history": file,
        }))
        .into_response(),
        Err(message) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "status": "error", "message": message })),
        )
            .into_response(),
    }
}

async fn post_delete_performance_benchmark(
    State(state): State<AppState>,
    Json(request): Json<BenchmarkDeleteRequest>,
) -> Response {
    let path = performance_benchmark_file(&state);
    match delete_performance_benchmark(&path, &request.id).await {
        Ok(file) => Json(serde_json::json!({
            "status": "ok",
            "path": path.display().to_string(),
            "history": file,
        }))
        .into_response(),
        Err(message) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "status": "error", "message": message })),
        )
            .into_response(),
    }
}

async fn post_compare_performance_benchmarks(
    State(state): State<AppState>,
    Json(request): Json<BenchmarkCompareRequest>,
) -> Response {
    let path = performance_benchmark_file(&state);
    let result = match load_performance_benchmarks(&path).await {
        Ok(file) => compare_by_id(&file, &request.baseline_id, &request.candidate_id),
        Err(message) => Err(message),
    };
    match result {
        Ok(comparison) => Json(serde_json::json!({
            "status": "ok",
            "comparison": comparison,
        }))
        .into_response(),
        Err(message) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "status": "error", "message": message })),
        )
            .into_response(),
    }
}

const SATURN_BRIDGE_PERF_FILE: &str = "/run/saturn-bridge/perf.json";
const SATURN_BRIDGE_PERF_MAX_AGE_MS: u64 = 5_000;

fn bridge_perf_file_telemetry(
    path: &Path,
    main_pid: Option<u32>,
    now_ms: u64,
) -> Result<serde_json::Value, String> {
    let text = fs::read_to_string(path).map_err(|error| error.to_string())?;
    let document: serde_json::Value =
        serde_json::from_str(&text).map_err(|error| error.to_string())?;
    if document
        .get("schema_version")
        .and_then(|value| value.as_u64())
        != Some(1)
        || document.get("source").and_then(|value| value.as_str()) != Some("saturn-bridge")
        || document.get("backend").and_then(|value| value.as_str()) != Some("xdma")
    {
        return Err("invalid saturn-bridge performance snapshot identity".to_string());
    }
    let updated_at_ms = document
        .get("updated_at_ms")
        .and_then(|value| value.as_u64())
        .ok_or_else(|| "missing saturn-bridge performance timestamp".to_string())?;
    let age_ms = now_ms.saturating_sub(updated_at_ms);
    if age_ms > SATURN_BRIDGE_PERF_MAX_AGE_MS {
        return Err(format!(
            "saturn-bridge performance snapshot is stale ({age_ms}ms)"
        ));
    }
    let metrics = document
        .get("metrics")
        .and_then(|value| value.as_object())
        .ok_or_else(|| "missing saturn-bridge performance metrics".to_string())?;
    let number = |key: &str| metrics.get(key).and_then(serde_json::Value::as_f64);
    let integer = |key: &str| metrics.get(key).and_then(serde_json::Value::as_u64);
    let boolean = |key: &str| metrics.get(key).and_then(serde_json::Value::as_bool);
    let text = |key: &str| metrics.get(key).and_then(serde_json::Value::as_str);
    let shared = document["tx_owner"] == "shared";
    let acquisition = document
        .get("shared_acquisition")
        .filter(|value| shared && value["schema"] == "xdma-acquisition-study-v1");
    let acquisition = acquisition.unwrap_or(&serde_json::Value::Null);
    let continuity = &document["rx_continuity"];
    let rx_integer = |acquisition_key: &str, legacy_key: &str| {
        if shared {
            acquisition["counters"][acquisition_key].as_u64()
        } else {
            integer(legacy_key)
        }
    };
    let legacy_default_zero = |value: Option<u64>| {
        if shared {
            value
        } else {
            Some(value.unwrap_or(0))
        }
    };
    let snapshot_pid = integer("pid");
    let pid_matches_service = matches!(
        (main_pid, snapshot_pid),
        (Some(service_pid), Some(snapshot_pid)) if u64::from(service_pid) == snapshot_pid
    );
    if main_pid.is_some() && !pid_matches_service {
        return Err("saturn-bridge performance PID does not match the service".to_string());
    }
    let client = number("client").unwrap_or(0.0);
    let iq = number("iq").unwrap_or(0.0);
    let audio = number("audio").unwrap_or(0.0);
    let ddc_per_sec = number("ddc_s").unwrap_or(0.0);
    let sdr_active =
        pid_matches_service && client >= 1.0 && (iq >= 1.0 || audio >= 1.0) && ddc_per_sec > 0.0;
    let firmware_major = integer("firmware_major");
    let firmware_minor = integer("firmware_minor");
    let clock_mask = integer("clock_mask");
    let sample_rate_hz = integer("sample_rate_hz").unwrap_or(0);
    let ddc_index = integer("ddc").unwrap_or(6);
    let modified = fs::metadata(path)
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .map(|time| chrono::DateTime::<Local>::from(time).to_rfc3339());
    let metrics_value = serde_json::Value::Object(metrics.clone());
    let mut fifo_v29 = serde_json::json!({
        "available": boolean("fifo_v29_available").unwrap_or(false),
        "extrema_scope": "fpga_boot",
        "status": text("fifo_v29_status").unwrap_or("unavailable"),
        "build_id": integer("fifo_v29_build_id").unwrap_or(0),
        "snapshot_valid": boolean("fifo_v29_snapshot_valid").unwrap_or(false),
        "snapshot_generation": integer("fifo_v29_snapshot_generation").unwrap_or(0),
        "snapshot_timeout_count": integer("fifo_v29_snapshot_timeout_count").unwrap_or(0),
        "occupancy_words": {
            "ddc": integer("fifo_v29_occupancy_ddc").unwrap_or(0),
            "duc": integer("fifo_v29_occupancy_duc").unwrap_or(0),
            "mic": integer("fifo_v29_occupancy_mic").unwrap_or(0),
            "speaker": integer("fifo_v29_occupancy_speaker").unwrap_or(0),
        },
        "minimum_words": {
            "ddc": integer("fifo_v29_minimum_ddc").unwrap_or(0),
            "duc": integer("fifo_v29_minimum_duc").unwrap_or(0),
            "mic": integer("fifo_v29_minimum_mic").unwrap_or(0),
            "speaker": integer("fifo_v29_minimum_speaker").unwrap_or(0),
        },
        "maximum_words": {
            "ddc": integer("fifo_v29_maximum_ddc").unwrap_or(0),
            "duc": integer("fifo_v29_maximum_duc").unwrap_or(0),
            "mic": integer("fifo_v29_maximum_mic").unwrap_or(0),
            "speaker": integer("fifo_v29_maximum_speaker").unwrap_or(0),
        },
        "event_transitions": {
            "ddc": integer("fifo_v29_events_ddc").unwrap_or(0),
            "duc": integer("fifo_v29_events_duc").unwrap_or(0),
            "mic": integer("fifo_v29_events_mic").unwrap_or(0),
            "speaker": integer("fifo_v29_events_speaker").unwrap_or(0),
        },
    });
    let fifo_snapshot = &acquisition["fifo_snapshot"];
    if fifo_snapshot.is_object() {
        let status = fifo_snapshot["status"].as_str().unwrap_or("unavailable");
        let valid = status == "available" && fifo_snapshot["valid"] == true;
        fifo_v29 = serde_json::json!({
            "available": status == "available",
            "status": status,
            "extrema_scope": "fpga_boot",
            "snapshot_scope": fifo_snapshot["scope"],
            "snapshot_valid": valid,
            "snapshot_generation": fifo_snapshot["generation"].as_u64(),
        });
        for group in [
            "occupancy_words",
            "minimum_words",
            "maximum_words",
            "event_transitions",
        ] {
            let channels = ["ddc", "duc", "mic", "speaker"];
            let values: serde_json::Map<String, serde_json::Value> = channels
                .iter()
                .enumerate()
                .map(|(index, channel)| {
                    let value = valid
                        .then(|| fifo_snapshot[group][index].as_u64())
                        .flatten();
                    ((*channel).to_string(), serde_json::json!(value))
                })
                .collect();
            fifo_v29[group] = values.into();
        }
    }
    let adc_v30 = serde_json::json!({
        "available": boolean("adc_v30_available").unwrap_or(false),
        "status": text("adc_v30_status").unwrap_or("unavailable"),
        "build_id": integer("adc_v30_build_id").unwrap_or(0),
        "snapshot_valid": boolean("adc_v30_snapshot_valid").unwrap_or(false),
        "snapshot_generation": integer("adc_v30_snapshot_generation").unwrap_or(0),
        "snapshot_retry_failure_count": integer("adc_v30_snapshot_retry_failure_count").unwrap_or(0),
        "lifetime_scope": "fpga_boot",
        "duration_unit": "adc_clocks",
        "clock_hz": integer("adc_v30_clock_hz").unwrap_or(0),
        "adc1": {
            "episode_count": integer("adc_v30_adc1_episode_count").unwrap_or(0),
            "total_high_clocks": integer("adc_v30_adc1_total_high_clocks").unwrap_or(0),
            "longest_episode_clocks": integer("adc_v30_adc1_longest_episode_clocks").unwrap_or(0),
            "latest_episode_clocks": integer("adc_v30_adc1_latest_episode_clocks").unwrap_or(0),
            "latest_episode_peak": integer("adc_v30_adc1_latest_episode_peak").unwrap_or(0),
            "episode_active": boolean("adc_v30_adc1_episode_active").unwrap_or(false),
            "episode_valid": boolean("adc_v30_adc1_episode_valid").unwrap_or(false),
        },
        "adc2": {
            "episode_count": integer("adc_v30_adc2_episode_count").unwrap_or(0),
            "total_high_clocks": integer("adc_v30_adc2_total_high_clocks").unwrap_or(0),
            "longest_episode_clocks": integer("adc_v30_adc2_longest_episode_clocks").unwrap_or(0),
            "latest_episode_clocks": integer("adc_v30_adc2_latest_episode_clocks").unwrap_or(0),
            "latest_episode_peak": integer("adc_v30_adc2_latest_episode_peak").unwrap_or(0),
            "episode_active": boolean("adc_v30_adc2_episode_active").unwrap_or(false),
            "episode_valid": boolean("adc_v30_adc2_episode_valid").unwrap_or(false),
        },
    });
    let adc_episode_count = match (
        integer("adc_v30_adc1_episode_count"),
        integer("adc_v30_adc2_episode_count"),
    ) {
        (Some(adc1), Some(adc2)) => Some(adc1.saturating_add(adc2)),
        _ => None,
    };
    let direct_xdma_duc = serde_json::json!({
        "available": boolean("fifo_v29_available").unwrap_or(false),
        "status": text("fifo_v29_status").unwrap_or("unavailable"),
        "snapshot_valid": boolean("fifo_v29_snapshot_valid").unwrap_or(false),
        "snapshot_generation": integer("fifo_v29_snapshot_generation").unwrap_or(0),
        "fifo_occupancy_words": integer("fifo_v29_occupancy_duc").unwrap_or(0),
        "fifo_minimum_words": integer("fifo_v29_minimum_duc").unwrap_or(0),
        "fifo_maximum_words": integer("fifo_v29_maximum_duc").unwrap_or(0),
        "fifo_event_transitions": integer("fifo_v29_events_duc").unwrap_or(0),
        "stream_active": boolean("tx_stream").unwrap_or(false),
        "keyed": boolean("tx_keyed").unwrap_or(false),
        "dma_writes": integer("tx_dma_writes").unwrap_or(0),
        "frames_written": integer("tx_frames").unwrap_or(0),
        "tx_fifo_lwm": integer("tx_fifo_lwm").unwrap_or(0),
        "tx_fifo_hwm": integer("tx_fifo_hwm").unwrap_or(0),
        "fifo_faults": integer("tx_fifo_faults").unwrap_or(0),
        "startup_underflows": integer("tx_fifo_startup_underflows").unwrap_or(0),
        "host_queue_instrumented": false,
    });
    // Register 0x6000 is read-to-clear. A set bit means its DDC was almost
    // full at least once during a successful read window, not a pulse count.
    // Preserve nulls when an older Bridge has no data or the latest read failed.
    let per_ddc_almost_full = serde_json::json!({
        "source_register": "0x6000",
        "semantics": "read_to_clear_observation_windows",
        "status": text("per_ddc_almost_full_status").unwrap_or("unavailable"),
        "last_mask": integer("per_ddc_almost_full_last_mask"),
        "startup": {
            "context": "post_stream_enable_and_fifo_reset_before_dma_reader_start",
            "classification": "ambiguous_startup_activity_not_counted_as_steady_state",
            "status": text("per_ddc_almost_full_startup_status").unwrap_or("unavailable"),
            "mask": integer("per_ddc_almost_full_startup_mask"),
            "sampled_at_ms": integer("per_ddc_almost_full_startup_sampled_at_ms"),
            "fifo_reset_completed_at_ms": integer("per_ddc_almost_full_startup_fifo_reset_completed_at_ms"),
            "after_fifo_reset_us": integer("per_ddc_almost_full_startup_after_fifo_reset_us"),
            "after_enable_us": integer("per_ddc_almost_full_startup_after_enable_us"),
        },
        "successful_reads": integer("per_ddc_almost_full_successful_reads"),
        "read_failures": integer("per_ddc_almost_full_read_failures"),
        "observations": {
            "ddc0": integer("ddc0_almost_full_observations"),
            "ddc1": integer("ddc1_almost_full_observations"),
            "ddc2": integer("ddc2_almost_full_observations"),
            "ddc3": integer("ddc3_almost_full_observations"),
            "ddc4": integer("ddc4_almost_full_observations"),
            "ddc5": integer("ddc5_almost_full_observations"),
            "ddc6": integer("ddc6_almost_full_observations"),
            "ddc7": integer("ddc7_almost_full_observations"),
            "ddc8": integer("ddc8_almost_full_observations"),
            "ddc9": integer("ddc9_almost_full_observations"),
        },
    });
    let direct_xdma_fifo_monitor = serde_json::json!({
        "source_register": "0x9000",
        "threshold_register": "0x9010",
        "threshold_words": if shared { acquisition["fifo_monitor_threshold_words"].as_u64() }
            else { integer("rx_fifo_monitor_threshold_words") },
        "threshold_policy": "programmed_and_read_back_by_bridge_at_session_start",
        "poll_high_water_words": rx_integer("fifo_depth_hwm", "rx_fifo_hwm"),
        "poll_high_water_scope": if shared { acquisition["scope"].as_str().unwrap_or("unavailable") }
            else { text("rx_fifo_hwm_scope").unwrap_or("unavailable") },
        "seen_empty_observations": rx_integer("fifo_empty_observations", "rx_fifo_empty_observations"),
        "startup_seen_empty_observations": rx_integer("fifo_startup_empty_observations", "rx_fifo_startup_empty_observations"),
        "flag_coverage": acquisition["fifo_flag_coverage"],
        "bit29_semantics": "seen_empty_since_previous_read_not_dma_underflow",
    });

    let counters = serde_json::json!({
        // Direct observations use DMA reads here for compatibility with the legacy API.
        "ddc_packets": legacy_default_zero(rx_integer("dma_reads", "dma_reads")),
        "ddc_bytes": legacy_default_zero(rx_integer("dma_bytes", "dma_bytes")),
        "ddc_dma_reads": legacy_default_zero(rx_integer("dma_reads", "dma_reads")),
        "ddc_dma_read_bytes": legacy_default_zero(rx_integer("dma_bytes", "dma_bytes")),
        "ddc_header_errors": legacy_default_zero(rx_integer("header_errors", "header_errors")),
        "ddc_header_resyncs": rx_integer("header_resyncs", "header_resync"),
        "ddc_host_buffer_drops": rx_integer("host_buffer_drops", "host_buffer_drops"),
        "ddc_host_buffer_drop_bytes": rx_integer("host_buffer_drop_bytes", "host_buffer_drop_bytes"),
        "ddc_host_discontinuities": rx_integer("host_discontinuities", "host_discontinuities"),
        "ddc_host_pool_starvations": rx_integer("host_pool_starvations", "host_pool_starvations"),
        "ddc_fifo_threshold_events": rx_integer("fifo_over_threshold", "rx_fifo_thresholds"),
        "ddc_fifo_almost_full_events": rx_integer("fifo_almost_full", "rx_fifo_almost_full"),
        "ddc_fifo_empty_observations": rx_integer("fifo_empty_observations", "rx_fifo_empty_observations"),
        "ddc_fifo_overflow_observations": acquisition["counters"]["fifo_overflows"].as_u64(),
        "ddc_fifo_faults": integer("rx_fifo_faults"),
        "rx_accepted_iq_pairs": continuity["accepted_pairs"].as_u64(),
        "rx_published_iq_pairs": continuity["published_pairs"].as_u64(),
        "rx_publication_dropped_pairs": continuity["publication_dropped_pairs"].as_u64(),
        "rx_source_discontinuities": continuity["source_discontinuities"].as_u64(),
        "rx_dsp_skipped_pairs": continuity["dsp"]["skipped_published_pairs"].as_u64(),
        "rx_display_skipped_pairs": continuity["display"]["skipped_published_pairs"].as_u64(),
        "wdsp_resume_events": integer("wdsp_resume_count"),
        "wdsp_resume_flush_failures": integer("wdsp_resume_flush_failures"),
        // Bridge-session totals; null when an older Bridge omits them.
        "command_arm_cancelled": integer("command_arm_cancelled"),
        "command_mic_cancelled": integer("command_mic_cancelled"),
        "non_finite_controls_rejected": integer("non_finite_controls_rejected"),
        "adc_overflow_events": adc_episode_count,
        "duc_dma_writes": legacy_default_zero(integer("tx_dma_writes")),
        "duc_packets": legacy_default_zero(integer("tx_frames")),
        "duc_fifo_faults": legacy_default_zero(integer("tx_fifo_faults")),
    });

    Ok(serde_json::json!({
        "snapshot_file": path.display().to_string(),
        "snapshot_exists": true,
        "snapshot_readable": true,
        "read_error": None::<String>,
        "parse_error": None::<String>,
        "modified": modified,
        "pid_matches_service": pid_matches_service,
        "snapshot_pid": snapshot_pid,
        "age_seconds": age_ms as f64 / 1000.0,
        "current": {
            "pid": snapshot_pid,
            "timestamp_epoch": updated_at_ms / 1000,
            "timestamp_ms": updated_at_ms,
            "app": "saturn-bridge",
            "version": text("app_version"),
            "build_git_sha": text("build_git_sha"),
            "state": {
                "sdr_active": sdr_active,
                "tx_mode": if shared {
                    boolean("tx_keyed")
                } else {
                    Some(boolean("tx_keyed").unwrap_or(false))
                },
            },
            "gauges": {
                "bridge": metrics_value,
                "shared_host": document["shared_host"],
                "shared_acquisition": acquisition,
                "rx_continuity": continuity,
                "fpga_fifo_v29": fifo_v29,
                "fpga_adc_v30": adc_v30,
                "direct_xdma_duc": direct_xdma_duc,
                "per_ddc_almost_full": per_ddc_almost_full,
                "rx_counter_v31": metrics.get("rx_counter_v31")
                    .filter(|value| value["schema"] == "rxc1-v1"
                        && value["source_backend"] == "xdma")
                    .cloned(),
                "direct_xdma_fifo_monitor": direct_xdma_fifo_monitor,
            },
            "counters": counters,
            "features": {
                // Capability is separate from enabled/fitting/correcting state.
                "pure_signal": boolean("pure_signal_available").unwrap_or(false),
            },
            "routing": {
                "ddc": [{
                    "id": ddc_index,
                    "enabled": true,
                    "interleaved": false,
                    "sample_rate_khz": sample_rate_hz / 1000,
                }],
            },
            "fpga": {
                "available": firmware_major.is_some() && firmware_minor.is_some(),
                "product": "Saturn",
                "product_id": integer("product_id"),
                "product_version": integer("pcb_version"),
                "firmware_name": "Saturn, full function",
                "firmware_id": integer("software_id"),
                "firmware_major_version": firmware_major,
                "firmware_version": firmware_minor,
                "build_id_raw": integer("fpga_build_id"),
                "date_code_hex": metrics.get("date_code_hex"),
                "clock_mask": clock_mask,
                "all_clocks_present": clock_mask.map(|mask| mask == 15),
                "identity_source": text("fpga_identity_source"),
                "fallback_config": boolean("fallback_config"),
            },
        },
        "latest_diag": None::<String>,
    }))
}

async fn get_remote_fpga_identity(State(state): State<AppState>) -> Response {
    let perf_response = get_p23_perf(State(state)).await;
    let Ok(body) = axum::body::to_bytes(perf_response.into_body(), 8 * 1024 * 1024).await else {
        return (StatusCode::BAD_GATEWAY, "FPGA telemetry unavailable").into_response();
    };
    let Ok(payload) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return (StatusCode::BAD_GATEWAY, "FPGA telemetry invalid").into_response();
    };
    let perf = payload.get("perf");
    let telemetry = perf.and_then(|value| value.get("app_telemetry"));
    Json(serde_json::json!({
        "backend": perf.and_then(|value| value.get("service")).and_then(|service| service.get("backend")),
        "pid_matches_service": telemetry.and_then(|value| value.get("pid_matches_service")),
        "age_seconds": telemetry.and_then(|value| value.get("age_seconds")),
        "telemetry_timestamp_epoch": telemetry.and_then(|value| value.get("current"))
            .and_then(|current| current.get("timestamp_epoch")),
        "fpga": telemetry.and_then(|value| value.get("current"))
            .and_then(|current| current.get("fpga")),
    }))
    .into_response()
}

async fn get_p23_perf(State(_state): State<AppState>) -> Response {
    fn parse_system_cpu() -> Option<(u64, u64, u64)> {
        let raw = fs::read_to_string("/proc/stat").ok()?;
        let line = raw.lines().find(|l| l.starts_with("cpu "))?;
        let mut nums = line
            .split_whitespace()
            .skip(1)
            .filter_map(|s| s.parse::<u64>().ok());
        let user = nums.next()?;
        let nice = nums.next()?;
        let system = nums.next()?;
        let idle = nums.next()?;
        let iowait = nums.next().unwrap_or(0);
        let irq = nums.next().unwrap_or(0);
        let softirq = nums.next().unwrap_or(0);
        let steal = nums.next().unwrap_or(0);
        let _guest = nums.next().unwrap_or(0);
        let _guest_nice = nums.next().unwrap_or(0);
        let total = user + nice + system + idle + iowait + irq + softirq + steal;
        Some((total, idle, iowait))
    }

    fn parse_meminfo() -> (Option<u64>, Option<u64>) {
        let raw = match fs::read_to_string("/proc/meminfo") {
            Ok(v) => v,
            Err(_) => return (None, None),
        };
        let mut total = None::<u64>;
        let mut avail = None::<u64>;
        for line in raw.lines() {
            if let Some(v) = line.strip_prefix("MemTotal:") {
                total = v
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(|kb| kb * 1024);
            } else if let Some(v) = line.strip_prefix("MemAvailable:") {
                avail = v
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(|kb| kb * 1024);
            }
        }
        (total, avail)
    }

    fn parse_loadavg() -> (Option<f64>, Option<f64>, Option<f64>) {
        let raw = match fs::read_to_string("/proc/loadavg") {
            Ok(v) => v,
            Err(_) => return (None, None, None),
        };
        let mut it = raw.split_whitespace();
        let one = it.next().and_then(|s| s.parse::<f64>().ok());
        let five = it.next().and_then(|s| s.parse::<f64>().ok());
        let fifteen = it.next().and_then(|s| s.parse::<f64>().ok());
        (one, five, fifteen)
    }

    fn parse_netdev_interface(name: &str) -> serde_json::Value {
        let raw = match fs::read_to_string("/proc/net/dev") {
            Ok(v) => v,
            Err(_) => {
                return serde_json::json!({
                    "name": name,
                    "present": false,
                })
            }
        };
        for line in raw.lines().skip(2) {
            let (iface_raw, stats_raw) = match line.split_once(':') {
                Some(v) => v,
                None => continue,
            };
            let iface = iface_raw.trim();
            if iface != name {
                continue;
            }
            let nums: Vec<u64> = stats_raw
                .split_whitespace()
                .filter_map(|s| s.parse::<u64>().ok())
                .collect();
            if nums.len() < 16 {
                return serde_json::json!({
                    "name": name,
                    "present": true,
                    "parse_error": true,
                });
            }
            return serde_json::json!({
                "name": name,
                "present": true,
                "rx": {
                    "bytes": nums[0],
                    "packets": nums[1],
                    "errs": nums[2],
                    "drop": nums[3],
                    "fifo": nums[4],
                    "frame": nums[5],
                    "compressed": nums[6],
                    "multicast": nums[7],
                },
                "tx": {
                    "bytes": nums[8],
                    "packets": nums[9],
                    "errs": nums[10],
                    "drop": nums[11],
                    "fifo": nums[12],
                    "colls": nums[13],
                    "carrier": nums[14],
                    "compressed": nums[15],
                }
            });
        }
        serde_json::json!({
            "name": name,
            "present": false,
        })
    }

    fn parse_proc_status(pid: u32) -> serde_json::Value {
        let path = format!("/proc/{pid}/status");
        let raw = match fs::read_to_string(path) {
            Ok(v) => v,
            Err(_) => return serde_json::json!({}),
        };
        let mut vmrss = None::<u64>;
        let mut threads = None::<u64>;
        let mut vctx = None::<u64>;
        let mut nvctx = None::<u64>;
        for line in raw.lines() {
            if let Some(v) = line.strip_prefix("VmRSS:") {
                vmrss = v
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(|kb| kb * 1024);
            } else if let Some(v) = line.strip_prefix("Threads:") {
                threads = v
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok());
            } else if let Some(v) = line.strip_prefix("voluntary_ctxt_switches:") {
                vctx = v
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok());
            } else if let Some(v) = line.strip_prefix("nonvoluntary_ctxt_switches:") {
                nvctx = v
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok());
            }
        }
        serde_json::json!({
            "vmrss_bytes": vmrss,
            "threads": threads,
            "voluntary_ctxt_switches": vctx,
            "nonvoluntary_ctxt_switches": nvctx,
        })
    }

    fn parse_proc_io(pid: u32) -> serde_json::Value {
        let path = format!("/proc/{pid}/io");
        let raw = match fs::read_to_string(path) {
            Ok(v) => v,
            Err(_) => return serde_json::json!({}),
        };
        let mut rchar = None::<u64>;
        let mut wchar = None::<u64>;
        let mut read_bytes = None::<u64>;
        let mut write_bytes = None::<u64>;
        let mut cancelled_write_bytes = None::<u64>;
        for line in raw.lines() {
            if let Some(v) = line.strip_prefix("rchar:") {
                rchar = v
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok());
            } else if let Some(v) = line.strip_prefix("wchar:") {
                wchar = v
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok());
            } else if let Some(v) = line.strip_prefix("read_bytes:") {
                read_bytes = v
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok());
            } else if let Some(v) = line.strip_prefix("write_bytes:") {
                write_bytes = v
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok());
            } else if let Some(v) = line.strip_prefix("cancelled_write_bytes:") {
                cancelled_write_bytes = v
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok());
            }
        }
        serde_json::json!({
            "rchar": rchar,
            "wchar": wchar,
            "read_bytes": read_bytes,
            "write_bytes": write_bytes,
            "cancelled_write_bytes": cancelled_write_bytes,
            "source": "procfs",
        })
    }

    fn netdev_bytes(interface: &serde_json::Value) -> (Option<u64>, Option<u64>) {
        let rx_bytes = interface
            .get("rx")
            .and_then(|rx| rx.get("bytes"))
            .and_then(|v| v.as_u64());
        let tx_bytes = interface
            .get("tx")
            .and_then(|tx| tx.get("bytes"))
            .and_then(|v| v.as_u64());
        (rx_bytes, tx_bytes)
    }

    fn parse_proc_schedstat(pid: u32) -> serde_json::Value {
        let path = format!("/proc/{pid}/schedstat");
        let raw = match fs::read_to_string(path) {
            Ok(v) => v,
            Err(_) => return serde_json::json!({}),
        };
        let mut it = raw.split_whitespace();
        let runtime_ns = it.next().and_then(|s| s.parse::<u64>().ok());
        let run_delay_ns = it.next().and_then(|s| s.parse::<u64>().ok());
        let timeslices = it.next().and_then(|s| s.parse::<u64>().ok());
        serde_json::json!({
            "runtime_ns": runtime_ns,
            "run_delay_ns": run_delay_ns,
            "timeslices": timeslices,
        })
    }

    fn parse_proc_stat(pid: u32, page_size: u64) -> serde_json::Value {
        let path = format!("/proc/{pid}/stat");
        let raw = match fs::read_to_string(path) {
            Ok(v) => v,
            Err(_) => return serde_json::json!({}),
        };
        let l = match raw.find('(') {
            Some(v) => v,
            None => return serde_json::json!({}),
        };
        let r = match raw.rfind(')') {
            Some(v) => v,
            None => return serde_json::json!({}),
        };
        let comm = raw.get(l + 1..r).unwrap_or("").to_string();
        let tail = raw.get(r + 2..).unwrap_or("");
        let fields: Vec<&str> = tail.split_whitespace().collect();
        if fields.len() < 22 {
            return serde_json::json!({ "comm": comm });
        }
        let state = fields.first().copied().map(str::to_string);
        let minflt = fields.get(7).and_then(|s| s.parse::<u64>().ok());
        let majflt = fields.get(9).and_then(|s| s.parse::<u64>().ok());
        let utime_ticks = fields.get(11).and_then(|s| s.parse::<u64>().ok());
        let stime_ticks = fields.get(12).and_then(|s| s.parse::<u64>().ok());
        let num_threads = fields.get(17).and_then(|s| s.parse::<u64>().ok());
        let starttime_ticks = fields.get(19).and_then(|s| s.parse::<u64>().ok());
        let vsize_bytes = fields.get(20).and_then(|s| s.parse::<u64>().ok());
        let rss_pages = fields.get(21).and_then(|s| s.parse::<i64>().ok());
        let rss_bytes = rss_pages.and_then(|p| {
            if p < 0 {
                None
            } else {
                Some((p as u64).saturating_mul(page_size))
            }
        });
        serde_json::json!({
            "comm": comm,
            "state": state,
            "minflt": minflt,
            "majflt": majflt,
            "utime_ticks": utime_ticks,
            "stime_ticks": stime_ticks,
            "num_threads": num_threads,
            "starttime_ticks": starttime_ticks,
            "vsize_bytes": vsize_bytes,
            "rss_pages": rss_pages,
            "rss_bytes": rss_bytes,
        })
    }

    fn cmdline_for_pid(pid: u32) -> Option<Vec<String>> {
        let bytes = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let mut parts = Vec::new();
        for part in bytes.split(|b| *b == 0) {
            if part.is_empty() {
                continue;
            }
            parts.push(String::from_utf8_lossy(part).to_string());
        }
        Some(parts)
    }

    fn exe_for_pid(pid: u32) -> Option<String> {
        fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .map(|p| p.display().to_string())
    }

    fn fd_count_for_pid(pid: u32) -> Option<u64> {
        let it = fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
        Some(it.filter_map(Result::ok).count() as u64)
    }

    fn page_size_bytes() -> u64 {
        // Linux on Raspberry Pi uses 4 KiB pages; keep this lightweight and dependency-free.
        4096
    }

    fn clock_ticks_per_sec() -> u64 {
        // Linux procfs CPU accounting is typically USER_HZ=100 on Raspberry Pi.
        100
    }

    fn p23_workload_info(main_pid: Option<u32>) -> serde_json::Value {
        let deploy_root = PathBuf::from("/opt/saturn-go/p23-apps");
        let deploy_p2 = deploy_root.join("p2app");
        let current_link = deploy_root.join("current");
        let override_file =
            PathBuf::from("/etc/systemd/system/p2app.service.d/10-saturn-p23-switch.conf");

        let current_target = fs::read_link(&current_link)
            .ok()
            .map(|p| p.display().to_string());
        let current_target_abs = fs::canonicalize(&current_link)
            .ok()
            .map(|p| p.display().to_string());
        let service_cmdline = main_pid.and_then(cmdline_for_pid);
        let inferred_app = service_cmdline.as_ref().and_then(|parts| {
            parts.first().and_then(|binary| {
                let name = Path::new(binary).file_name()?.to_str()?;
                match name {
                    "p2app" => Some("p2".to_string()),
                    _ => None,
                }
            })
        });
        let selected_app = match current_target_abs.as_deref() {
            Some(v) if v == deploy_p2.display().to_string() => Some("p2".to_string()),
            _ => inferred_app,
        };

        let override_contents = fs::read_to_string(&override_file).ok();
        let panel_mode = override_contents.as_deref().and_then(|text| {
            text.lines().map(str::trim).find_map(|line| {
                line.strip_prefix("Environment=SATURN_FRONT_PANEL_MODE=")
                    .map(str::to_string)
            })
        });
        let saturn_meta = override_contents.as_deref().and_then(|text| {
            text.lines().map(str::trim).find_map(|line| {
                let meta = line.strip_prefix("# saturn-p23 ")?;
                let mut mode = None::<String>;
                let mut panel = None::<String>;
                for token in meta.split_whitespace() {
                    if let Some(v) = token.strip_prefix("mode=") {
                        mode = Some(v.to_string());
                    } else if let Some(v) = token.strip_prefix("panel=") {
                        panel = Some(v.to_string());
                    }
                }
                Some(serde_json::json!({
                    "mode": mode,
                    "panel": panel,
                }))
            })
        });

        let mode = saturn_meta
            .as_ref()
            .and_then(|meta| meta.get("mode"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| selected_app.as_ref().map(|_| "service-default".to_string()));
        let panel = panel_mode
            .clone()
            .or_else(|| {
                saturn_meta
                    .as_ref()
                    .and_then(|meta| meta.get("panel"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
            .or_else(|| {
                service_cmdline.as_ref().map(|parts| {
                    if parts.iter().any(|arg| arg == "-p") {
                        "enabled".to_string()
                    } else {
                        "off".to_string()
                    }
                })
            });
        let selected = selected_app.as_deref().unwrap_or("unknown");
        let mode_key = mode.clone().unwrap_or_else(|| "n/a".to_string());
        let panel_key = panel.clone().unwrap_or_else(|| "n/a".to_string());
        let source = if current_target_abs.is_some() {
            "deployment-slot"
        } else if selected_app.is_some() {
            "service-cmdline"
        } else {
            "unknown"
        };

        serde_json::json!({
            "selected_app": selected_app,
            "current_target": current_target,
            "current_target_abs": current_target_abs,
            "startup_mode": mode,
            "panel_mode": panel,
            "saturn_meta": saturn_meta,
            "source": source,
            "service_cmdline": service_cmdline,
            "service_main_pid": main_pid,
            "workload_key": format!("{selected}|mode={mode_key}|panel={panel_key}"),
        })
    }

    fn p23_app_perf_telemetry(main_pid: Option<u32>) -> serde_json::Value {
        let snapshot = PathBuf::from(P23_APP_PERF_TELEMETRY_JSON_FILE);
        let meta = fs::metadata(&snapshot).ok();
        let modified = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .map(|t| chrono::DateTime::<Local>::from(t).to_rfc3339());
        let snapshot_text = fs::read_to_string(&snapshot);
        let read_error = snapshot_text.as_ref().err().map(ToString::to_string);
        let (current, parse_error) = match snapshot_text {
            Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
                Ok(value) => (Some(value), None),
                Err(error) => (None, Some(error.to_string())),
            },
            Err(_) => (None, None),
        };
        let snapshot_pid = current
            .as_ref()
            .and_then(|v| v.get("pid"))
            .and_then(|v| v.as_u64());
        let pid_matches_service = match (main_pid, snapshot_pid) {
            (Some(service_pid), Some(snapshot_pid)) => snapshot_pid == service_pid as u64,
            _ => false,
        };
        let age_seconds = current
            .as_ref()
            .and_then(|v| v.get("timestamp_epoch"))
            .and_then(|v| v.as_i64())
            .and_then(|ts| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .ok()
                    .map(|now| now.as_secs() as i64 - ts)
            });

        serde_json::json!({
            "snapshot_file": snapshot.display().to_string(),
            "snapshot_exists": snapshot.exists(),
            "snapshot_readable": read_error.is_none() && current.is_some(),
            "read_error": read_error,
            "parse_error": parse_error,
            "modified": modified,
            "pid_matches_service": pid_matches_service,
            "snapshot_pid": snapshot_pid,
            "age_seconds": age_seconds,
            "current": current,
        })
    }

    async fn bridge_app_perf_telemetry(main_pid: Option<u32>) -> serde_json::Value {
        fn parse_diag_fields(line: &str) -> BTreeMap<String, serde_json::Value> {
            let mut fields = BTreeMap::<String, serde_json::Value>::new();
            let Some((_, rest)) = line.split_once("diag ") else {
                return fields;
            };
            for token in rest.split_whitespace() {
                let Some((key, value)) = token.split_once('=') else {
                    continue;
                };
                let parsed = if value == "-" {
                    serde_json::Value::Null
                } else if let Ok(value) = value.parse::<i64>() {
                    serde_json::json!(value)
                } else if let Ok(value) = value.parse::<f64>() {
                    serde_json::json!(value)
                } else {
                    serde_json::json!(value)
                };
                fields.insert(key.to_string(), parsed);
            }
            fields
        }

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0);
        if let Ok(snapshot) =
            bridge_perf_file_telemetry(Path::new(SATURN_BRIDGE_PERF_FILE), main_pid, now_ms)
        {
            return snapshot;
        }

        let journal = Command::new("journalctl")
            .args([
                "-u",
                "saturn-bridge.service",
                "-n",
                "80",
                "--no-pager",
                "-o",
                "cat",
                "--since",
                "10 seconds ago",
            ])
            .output()
            .await;
        let (journal_ok, journal_error, latest_line) = match journal {
            Ok(output) => {
                let text = String::from_utf8_lossy(&output.stdout);
                let latest = text
                    .lines()
                    .rev()
                    .find(|line| line.contains("saturn-bridge: diag "))
                    .map(str::to_string);
                (
                    output.status.success(),
                    (!output.status.success()).then(|| output_error_text(&output)),
                    latest,
                )
            }
            Err(error) => (false, Some(error.to_string()), None),
        };
        let fields = latest_line
            .as_deref()
            .map(parse_diag_fields)
            .unwrap_or_default();
        let numeric = |key: &str| fields.get(key).and_then(serde_json::Value::as_f64);
        let client_count = numeric("client").unwrap_or(0.0);
        let hp_per_sec = numeric("hp_s").unwrap_or(0.0);
        let ddc_per_sec = numeric("ddc_s").unwrap_or(0.0);
        let sdr_active = main_pid.is_some()
            && journal_ok
            && client_count >= 1.0
            && hp_per_sec > 0.0
            && ddc_per_sec > 0.0;
        let timestamp_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);

        serde_json::json!({
            "snapshot_file": "journalctl:saturn-bridge.service",
            "snapshot_exists": latest_line.is_some(),
            "snapshot_readable": journal_ok && latest_line.is_some(),
            "read_error": journal_error,
            "parse_error": None::<String>,
            "modified": None::<String>,
            "pid_matches_service": main_pid.is_some(),
            "snapshot_pid": main_pid,
            "age_seconds": 0,
            "current": {
                "pid": main_pid,
                "timestamp_epoch": timestamp_epoch,
                "app": "saturn-bridge",
                "state": {
                    "sdr_active": sdr_active,
                    "tx_mode": false,
                },
                "gauges": {
                    "bridge": fields,
                },
                "counters": {},
                "features": {},
                "routing": {},
                "fpga": {},
            },
            "latest_diag": latest_line,
        })
    }

    fn bridge_workload_info(
        main_pid: Option<u32>,
        app_telemetry: &serde_json::Value,
    ) -> serde_json::Value {
        let fields = app_telemetry
            .get("current")
            .and_then(|value| value.get("gauges"))
            .and_then(|value| value.get("bridge"));
        let field_text = |key: &str| {
            fields
                .and_then(|value| value.get(key))
                .map(|value| match value {
                    serde_json::Value::String(value) => value.clone(),
                    _ => value.to_string(),
                })
                .unwrap_or_else(|| "n/a".to_string())
        };
        let client = field_text("client");
        let connections = field_text("connections");
        let iq = field_text("iq");
        let audio = field_text("audio");

        serde_json::json!({
            "selected_app": "xdma",
            "current_target": "/opt/saturn-go/bin/saturn-bridge",
            "current_target_abs": exe_for_pid(main_pid.unwrap_or(0)),
            "startup_mode": "direct-xdma",
            "panel_mode": None::<String>,
            "saturn_meta": None::<String>,
            "source": "saturn-bridge.service",
            "service_cmdline": main_pid.and_then(cmdline_for_pid),
            "service_main_pid": main_pid,
            "workload_key": format!(
                "xdma|client={client}|connections={connections}|iq={iq}|audio={audio}"
            ),
        })
    }

    let [p2_pid, bridge_pid] = Command::new("systemctl")
        .args([
            "show",
            "-p",
            "Id",
            "-p",
            "MainPID",
            "p2app.service",
            "saturn-bridge.service",
        ])
        .output()
        .await
        .ok()
        .map_or([None; 2], |output| {
            // systemctl can report one missing unit while still returning
            // usable properties for the other one.
            perf_service_pids(&String::from_utf8_lossy(&output.stdout))
        });
    let (service_name, main_pid, backend) = if let Some(pid) = p2_pid {
        ("p2app.service", Some(pid), "p2")
    } else if let Some(pid) = bridge_pid {
        ("saturn-bridge.service", Some(pid), "xdma")
    } else {
        ("p2app.service", None, "none")
    };
    let mut app_telemetry = if backend == "xdma" {
        bridge_app_perf_telemetry(main_pid).await
    } else {
        p23_app_perf_telemetry(main_pid)
    };
    fpga_image_identity::annotate(&mut app_telemetry);
    let workload = if backend == "xdma" {
        bridge_workload_info(main_pid, &app_telemetry)
    } else {
        p23_workload_info(main_pid)
    };

    let cpu_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let clk_tck = clock_ticks_per_sec();
    let page_size = page_size_bytes();
    let (cpu_total_ticks, cpu_idle_ticks, cpu_iowait_ticks) =
        parse_system_cpu().unwrap_or((0, 0, 0));
    let (mem_total_bytes, mem_available_bytes) = parse_meminfo();
    let (load_1, load_5, load_15) = parse_loadavg();
    let soc_temp_c = read_trimmed_file("/sys/class/thermal/thermal_zone0/temp")
        .and_then(|value| value.parse::<f64>().ok())
        .map(|value| value / 1000.0);
    let cpu_frequency_mhz =
        read_trimmed_file("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq")
            .or_else(|| read_trimmed_file("/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_cur_freq"))
            .and_then(|value| value.parse::<f64>().ok())
            .map(|value| value / 1000.0);
    let cpu_frequency_max_mhz =
        read_trimmed_file("/sys/devices/system/cpu/cpu0/cpufreq/scaling_max_freq")
            .and_then(|value| value.parse::<f64>().ok())
            .map(|value| value / 1000.0);

    let eth0 = parse_netdev_interface("eth0");
    let wlan0 = parse_netdev_interface("wlan0");

    let process = main_pid.and_then(|pid| {
        if !Path::new(&format!("/proc/{pid}")).exists() {
            return None;
        }
        let mut io = parse_proc_io(pid);
        let io_empty = io.as_object().map(|obj| obj.is_empty()).unwrap_or(true);
        if io_empty {
            let (rx_bytes, tx_bytes) = netdev_bytes(&eth0);
            if rx_bytes.is_some() || tx_bytes.is_some() {
                io = serde_json::json!({
                    "rchar": rx_bytes,
                    "wchar": tx_bytes,
                    "read_bytes": None::<u64>,
                    "write_bytes": None::<u64>,
                    "cancelled_write_bytes": None::<u64>,
                    "source": "eth0_netdev_proxy",
                });
            }
        }
        Some(serde_json::json!({
            "pid": pid,
            "exe": exe_for_pid(pid),
            "cmdline": cmdline_for_pid(pid),
            "fd_count": fd_count_for_pid(pid),
            "stat": parse_proc_stat(pid, page_size),
            "status": parse_proc_status(pid),
            "io": io,
            "schedstat": parse_proc_schedstat(pid),
        }))
    });
    static HASH_CACHE: OnceLock<ExecutableHashCache> = OnceLock::new();
    let running_exe_sha256 = main_pid.and_then(|pid| {
        HASH_CACHE
            .get_or_init(ExecutableHashCache::default)
            .hash(Path::new(&format!("/proc/{pid}/exe")))
            .ok()
    });

    let collected_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    Json(serde_json::json!({
        "status": "ok",
        "perf": {
            "collected_at_ms": collected_at_ms,
            "service": {
                "name": service_name,
                "main_pid": main_pid,
                "backend": backend,
                "running_exe_sha256": running_exe_sha256,
            },
            "system": {
                "cpu_count": cpu_count,
                "clock_ticks_per_sec": clk_tck,
                "page_size_bytes": page_size,
                "cpu": {
                    "total_ticks": cpu_total_ticks,
                    "idle_ticks": cpu_idle_ticks,
                    "iowait_ticks": cpu_iowait_ticks,
                },
                "memory": {
                    "total_bytes": mem_total_bytes,
                    "available_bytes": mem_available_bytes,
                },
                "loadavg": {
                    "one": load_1,
                    "five": load_5,
                    "fifteen": load_15,
                },
                "hardware": {
                    "soc_temp_c": soc_temp_c,
                    "cpu_frequency_mhz": cpu_frequency_mhz,
                    "cpu_frequency_max_mhz": cpu_frequency_max_mhz,
                }
            },
            "network": {
                "eth0": eth0,
                "wlan0": wlan0,
            },
            "xdma": xdma_interrupt_telemetry(),
            "workload": workload,
            "app_telemetry": app_telemetry,
            "process": process,
        }
    }))
    .into_response()
}

fn tree_stats_sync(root: &Path) -> (u64, u64, u64) {
    let mut files = 0u64;
    let mut dirs = 0u64;
    let mut bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        dirs += 1;
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for ent in entries.flatten() {
            let path = ent.path();
            match ent.file_type() {
                Ok(ft) if ft.is_dir() => stack.push(path),
                Ok(ft) if ft.is_file() => {
                    files += 1;
                    if let Ok(meta) = ent.metadata() {
                        bytes += meta.len();
                    }
                }
                _ => {}
            }
        }
    }
    (files, dirs, bytes)
}

async fn tree_stats(root: PathBuf) -> (u64, u64, u64) {
    tokio::task::spawn_blocking(move || tree_stats_sync(&root))
        .await
        .unwrap_or((0, 0, 0))
}

async fn get_versions(State(state): State<AppState>) -> impl IntoResponse {
    let entries = read_all_script_entries(&state).await.unwrap_or_default();
    let mut versions = BTreeMap::new();
    for e in entries {
        let v = e.version.unwrap_or_else(|| "unknown".to_string());
        versions.insert(e.filename, v);
    }
    Json(serde_json::json!({ "versions": versions }))
}

#[derive(Serialize)]
struct G2BackupEntry {
    name: String,
    path: String,
    files: u64,
    dirs: u64,
    bytes: u64,
    modified_epoch: u64,
}

#[derive(Deserialize)]
struct G2RestoreReq {
    backup_name: String,
    dry_run: Option<bool>,
    confirm: Option<String>,
}

async fn resolve_backup_path(name: &str, prefix: &str) -> Result<PathBuf, String> {
    if !is_safe_backup_name_with_prefix(name, prefix) {
        return Err("invalid backup name".to_string());
    }
    let home = backup_home_dir();
    let home_canon = tokio::fs::canonicalize(&home)
        .await
        .map_err(|e| format!("cannot resolve backup home: {e}"))?;
    let candidate = home.join(name);
    let candidate_canon = tokio::fs::canonicalize(&candidate)
        .await
        .map_err(|e| format!("backup not found: {e}"))?;
    if !candidate_canon.starts_with(&home_canon) {
        return Err("backup path escapes home directory".to_string());
    }
    let meta = tokio::fs::metadata(&candidate_canon)
        .await
        .map_err(|e| format!("cannot read backup metadata: {e}"))?;
    if !meta.is_dir() {
        return Err("backup path is not a directory".to_string());
    }
    Ok(candidate_canon)
}

async fn list_backups_with_prefix(prefix: &str) -> Response {
    let home = backup_home_dir();
    let mut rows: Vec<(String, PathBuf, u64)> = Vec::new();
    let mut read_dir = match tokio::fs::read_dir(&home).await {
        Ok(v) => v,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("failed to list backups: {e}"),
            )
        }
    };

    while let Ok(Some(ent)) = read_dir.next_entry().await {
        let name = match ent.file_name().to_str() {
            Some(v) => v.to_string(),
            None => continue,
        };
        if !is_safe_backup_name_with_prefix(&name, prefix) {
            continue;
        }
        let path = ent.path();
        let meta = match ent.metadata().await {
            Ok(v) => v,
            Err(_) => continue,
        };
        if !meta.is_dir() {
            continue;
        }
        let modified_epoch = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        rows.push((name, path, modified_epoch));
    }

    rows.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));

    let mut backups = Vec::new();
    for (name, path, modified_epoch) in rows {
        let (files, dirs, bytes) = tree_stats(path.clone()).await;
        backups.push(G2BackupEntry {
            name,
            path: path.display().to_string(),
            files,
            dirs,
            bytes,
            modified_epoch,
        });
    }

    Json(serde_json::json!({
        "home": home,
        "backups": backups,
    }))
    .into_response()
}

async fn g2_backups() -> Response {
    list_backups_with_prefix("saturn-backup-").await
}

async fn pihpsdr_backups() -> Response {
    list_backups_with_prefix("pihpsdr-backup-").await
}

async fn restore_backup_by_kind(state: &AppState, req: G2RestoreReq, kind: &str) -> Response {
    let (prefix, target_label) = match kind {
        "saturn" => ("saturn-backup-", "saturn"),
        "pihpsdr" => ("pihpsdr-backup-", "pihpsdr"),
        _ => return json_error(StatusCode::BAD_REQUEST, "invalid backup kind"),
    };
    let dry_run = req.dry_run.unwrap_or(false);
    if !dry_run && req.confirm.as_deref() != Some("RESTORE") {
        return json_error(StatusCode::BAD_REQUEST, "confirm token required");
    }

    let _activity_guard = if dry_run {
        None
    } else {
        match begin_update_activity(
            &format!("{target_label}-backup-restore"),
            format!("backup={}", req.backup_name),
        ) {
            Ok(g) => Some(g),
            Err(e) => return json_error(StatusCode::CONFLICT, &e),
        }
    };

    let backup_root = match resolve_backup_path(req.backup_name.trim(), prefix).await {
        Ok(v) => v,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, &e),
    };

    let repo_root = if kind == "saturn" {
        if let Err(e) = validate_saturn_repo_root(&backup_root) {
            return json_error(
                StatusCode::BAD_REQUEST,
                &format!("backup is not a Saturn repo snapshot: {e}"),
            );
        }
        let root = current_repo_root(state);
        if let Err(e) = validate_saturn_repo_root(&root) {
            return json_error(StatusCode::BAD_REQUEST, &e);
        }
        root
    } else {
        if let Err(e) = validate_pihpsdr_repo_root(&backup_root) {
            return json_error(
                StatusCode::BAD_REQUEST,
                &format!("backup is not a piHPSDR repo snapshot: {e}"),
            );
        }
        let root = pihpsdr_repo_root();
        if let Err(e) = validate_pihpsdr_repo_root(&root) {
            return json_error(StatusCode::BAD_REQUEST, &e);
        }
        root
    };

    if kind == "saturn" {
        return match transactional_source_restore_directory(state, &backup_root, dry_run).await {
            Ok(value) => Json(value).into_response(),
            Err(error) => json_error(StatusCode::BAD_REQUEST, &error),
        };
    }
    let (files, dirs, bytes) = tree_stats(backup_root.clone()).await;
    if dry_run {
        return Json(serde_json::json!({
            "status": "ok",
            "dry_run": true,
            "backup_root": backup_root,
            "repo_root": repo_root,
            "files": files,
            "dirs": dirs,
            "bytes": bytes,
        }))
        .into_response();
    }

    let lock_operation = format!("restore:{target_label}-backup");
    if let Err(error) =
        maintenance_lock::probe(&lock_operation, maintenance_lock::REPOSITORY_RESTORE).await
    {
        return json_error(StatusCode::CONFLICT, &error);
    }
    let arguments = vec![
        "-a".to_string(),
        "--delete".to_string(),
        format!("{}/", backup_root.display()),
        format!("{}/", repo_root.display()),
    ];
    let status = match maintenance_lock::wrapped_command(
        &lock_operation,
        maintenance_lock::REPOSITORY_RESTORE,
        Path::new("rsync"),
        &arguments,
    )
    .status()
    .await
    {
        Ok(v) => v,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("failed to run rsync: {e}"),
            )
        }
    };
    if !status.success() {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "rsync failed");
    }

    Json(serde_json::json!({
        "status": "ok",
        "kind": target_label,
        "backup_root": backup_root,
        "repo_root": repo_root,
        "files": files,
        "dirs": dirs,
        "bytes": bytes,
    }))
    .into_response()
}

async fn g2_restore(State(state): State<AppState>, Json(req): Json<G2RestoreReq>) -> Response {
    restore_backup_by_kind(&state, req, "saturn").await
}

async fn pihpsdr_restore(State(state): State<AppState>, Json(req): Json<G2RestoreReq>) -> Response {
    restore_backup_by_kind(&state, req, "pihpsdr").await
}

#[derive(Debug, Deserialize)]
struct CustomScriptUpsertReq {
    filename: String,
    name: Option<String>,
    description: Option<String>,
    flags: Option<Vec<String>>,
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CustomScriptDeleteReq {
    filename: String,
    delete_file: Option<bool>,
}

async fn get_custom_scripts(State(state): State<AppState>) -> Response {
    match load_custom_scripts(&state).await {
        Ok(entries) => Json(serde_json::json!({ "scripts": entries })).into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

async fn upsert_custom_script(
    State(state): State<AppState>,
    Json(req): Json<CustomScriptUpsertReq>,
) -> Response {
    let filename = req.filename.trim();
    if !is_safe_custom_script_filename(filename) {
        return json_error(StatusCode::BAD_REQUEST, "invalid filename");
    }

    let script_path = state.scripts_dir.join(filename);
    if let Some(content) = req.content.as_deref() {
        let normalized = content.replace("\r\n", "\n");
        if normalized.trim().is_empty() {
            return json_error(StatusCode::BAD_REQUEST, "content is empty");
        }
        if let Err(e) = write_atomic(
            &script_path,
            normalized.into_bytes(),
            AtomicWriteOptions::executable(),
        )
        .await
        {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("failed to write script: {e}"),
            );
        }
    }

    let meta = match tokio::fs::metadata(&script_path).await {
        Ok(v) => v,
        Err(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "script file not found in scripts directory",
            )
        }
    };
    if !meta.is_file() {
        return json_error(StatusCode::BAD_REQUEST, "script path is not a file");
    }

    let mut scripts = match load_custom_scripts(&state).await {
        Ok(v) => v,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    };

    let entry = CfgEntry {
        filename: filename.to_string(),
        name: Some(req.name.as_deref().unwrap_or(filename).trim().to_string()),
        description: req.description.map(|s| s.trim().to_string()),
        directory: Some(state.scripts_dir.display().to_string()),
        category: Some("Custom Scripts".to_string()),
        flags: Some(sanitize_custom_flags(req.flags)),
        version: Some("custom".to_string()),
    };

    if let Some(existing) = scripts.iter_mut().find(|s| s.filename == filename) {
        *existing = entry.clone();
    } else {
        if scripts.len() >= MAX_CUSTOM_SCRIPTS {
            return json_error(
                StatusCode::BAD_REQUEST,
                &format!("custom script limit ({MAX_CUSTOM_SCRIPTS}) reached"),
            );
        }
        scripts.push(entry.clone());
    }

    if let Err(e) = save_custom_scripts(&state, &scripts).await {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, &e);
    }

    Json(serde_json::json!({
        "status": "ok",
        "script": entry
    }))
    .into_response()
}

async fn delete_custom_script(
    State(state): State<AppState>,
    Json(req): Json<CustomScriptDeleteReq>,
) -> Response {
    let filename = req.filename.trim();
    if !is_safe_custom_script_filename(filename) {
        return json_error(StatusCode::BAD_REQUEST, "invalid filename");
    }

    let mut scripts = match load_custom_scripts(&state).await {
        Ok(v) => v,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    };
    let before = scripts.len();
    scripts.retain(|s| s.filename != filename);
    if scripts.len() == before {
        return json_error(StatusCode::NOT_FOUND, "custom script not found");
    }
    if let Err(e) = save_custom_scripts(&state, &scripts).await {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, &e);
    }

    if req.delete_file.unwrap_or(false) {
        let path = state.scripts_dir.join(filename);
        let _ = tokio::fs::remove_file(path).await;
    }

    Json(serde_json::json!({ "status": "ok" })).into_response()
}

async fn get_scripts(State(state): State<AppState>) -> impl IntoResponse {
    let entries = read_all_script_entries(&state).await.unwrap_or_default();
    if entries.is_empty() {
        return Json(serde_json::json!({
            "scripts": {
                "System": [
                    { "filename":"echo-hello.sh", "name":"Echo Hello", "description":"Demo script" }
                ]
            },
            "warnings": ["config.json missing or invalid; showing demo"]
        }));
    }

    let mut grouped: BTreeMap<String, Vec<serde_json::Value>> = BTreeMap::new();
    for e in entries {
        let cat = e.category.clone().unwrap_or_else(|| "Scripts".to_string());
        grouped.entry(cat).or_default().push(serde_json::json!({
            "filename": e.filename,
            "name": e.name.unwrap_or_default(),
            "description": e.description.unwrap_or_default(),
        }));
    }

    Json(serde_json::json!({ "scripts": grouped, "warnings": [] }))
}

async fn get_flags(
    State(state): State<AppState>,
    Query(q): Query<FlagsQuery>,
) -> impl IntoResponse {
    let script = q.script.unwrap_or_default();
    let entries = match read_all_script_entries(&state).await {
        Ok(v) => v,
        Err(_) => {
            return Json(serde_json::json!({
                "flags": [],
                "error": "config.json not found or invalid",
                "warning": "Using empty flags"
            }));
        }
    };

    for e in entries.into_iter().rev() {
        if e.filename == script {
            return Json(serde_json::json!({ "flags": e.flags.unwrap_or_default() }));
        }
    }
    Json(serde_json::json!({ "flags": [] }))
}

async fn get_fpga_images(State(state): State<AppState>) -> impl IntoResponse {
    fn list_images(dir: &Path) -> Vec<(String, u64)> {
        let mut images: Vec<(String, u64)> = Vec::new();
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                    if ext.eq_ignore_ascii_case("bin") {
                        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                            let modified_epoch = entry
                                .metadata()
                                .ok()
                                .and_then(|m| m.modified().ok())
                                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                .map(|d| d.as_secs())
                                .unwrap_or(0);
                            images.push((name.to_string(), modified_epoch));
                        }
                    }
                }
            }
        }
        images.sort_by(|a, b| a.0.cmp(&b.0));
        images
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(dir) = std::env::var("SATURN_FPGA_DIR") {
        candidates.push(PathBuf::from(dir));
    }
    if let Ok(root) = std::env::var("SATURN_ACTIVE_REPO_ROOT") {
        candidates.push(PathBuf::from(root).join("FPGA"));
    }
    if let Ok(root) = std::env::var("SATURN_REPO_ROOT") {
        candidates.push(PathBuf::from(root).join("FPGA"));
    }
    candidates.push(current_repo_root(&state).join("FPGA"));

    if let Ok(home) = std::env::var("HOME") {
        candidates.push(PathBuf::from(&home).join("github/Saturn/FPGA"));
        candidates.push(PathBuf::from(&home).join("github/saturn/FPGA"));
    }

    if let Ok(home_entries) = fs::read_dir("/home") {
        for entry in home_entries.flatten() {
            candidates.push(entry.path().join("github/Saturn/FPGA"));
            candidates.push(entry.path().join("github/saturn/FPGA"));
        }
    }

    candidates.push(PathBuf::from("/opt/saturn-go/FPGA"));

    let mut selected: Option<PathBuf> = None;
    let mut images: Vec<String> = Vec::new();
    let mut latest_image: Option<String> = None;
    let mut checked: Vec<String> = Vec::new();

    for dir in candidates {
        let dir_str = dir.to_string_lossy().to_string();
        if checked.iter().any(|d| d == &dir_str) {
            continue;
        }
        checked.push(dir_str);
        if dir.is_dir() {
            let listed = list_images(&dir);
            let listed_names: Vec<String> = listed.iter().map(|(name, _)| name.clone()).collect();
            let listed_latest = listed
                .iter()
                .max_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)))
                .map(|(name, _)| name.clone());
            if selected.is_none() {
                selected = Some(dir.clone());
                images = listed_names.clone();
                latest_image = listed_latest.clone();
            }
            if !listed.is_empty() {
                selected = Some(dir);
                images = listed_names;
                latest_image = listed_latest;
                break;
            }
        }
    }

    let warning = if selected.is_none() {
        Some(
            "No FPGA directory found (set SATURN_FPGA_DIR or place images in ~/github/Saturn/FPGA)"
                .to_string(),
        )
    } else if images.is_empty() {
        Some("FPGA directory found but no .bin images were found".to_string())
    } else {
        None
    };

    Json(serde_json::json!({
        "dir": selected,
        "images": images,
        "latest_image": latest_image,
        "checked": checked,
        "warning": warning
    }))
}

async fn get_run_log(State(state): State<AppState>, Query(q): Query<RunLogQuery>) -> Response {
    let script = q.script.unwrap_or_default();
    if !is_safe_script_name(&script) {
        return json_error(StatusCode::BAD_REQUEST, "invalid script");
    }
    let from = q.from.unwrap_or(0);
    let limit = q.limit.unwrap_or(300).clamp(1, RUN_LOG_FETCH_MAX_LINES);

    let in_memory = script_run_log_slot()
        .lock_unpoisoned()
        .get(&script)
        .cloned();
    if let Some(run) = in_memory {
        let total = run.line_offset + run.lines.len();
        let start = from.max(run.line_offset).min(total);
        let start_idx = start.saturating_sub(run.line_offset);
        let end_idx = (start_idx + limit).min(run.lines.len());
        let end = run.line_offset + end_idx;
        let lines = run
            .lines
            .iter()
            .skip(start_idx)
            .take(end_idx.saturating_sub(start_idx))
            .cloned()
            .collect::<Vec<_>>();
        return Json(serde_json::json!({
            "script": script,
            "run_id": run.run_id,
            "status": run.status,
            "running": run.status == "running",
            "started_at": run.started_at,
            "finished_at": run.finished_at,
            "from": start,
            "next_from": end,
            "total_lines": total,
            "retained_bytes": run.retained_bytes,
            "truncated_lines": run.truncated_lines,
            "truncated": run.truncated_lines > 0,
            "lines": lines,
        }))
        .into_response();
    }

    let state_dir = state
        .update_state_file
        .parent()
        .unwrap_or_else(|| Path::new("/var/lib/saturn-state"));
    let job_type = format!("script:{script}");
    let durable = match maintenance_jobs::latest_for_type(state_dir, &job_type).await {
        Ok(value) => value,
        Err(error) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, &error),
    };
    let Some(run) = durable else {
        return Json(serde_json::json!({
            "script": script,
            "run_id": serde_json::Value::Null,
            "status": "idle",
            "running": false,
            "started_at": serde_json::Value::Null,
            "finished_at": serde_json::Value::Null,
            "from": from,
            "next_from": from,
            "total_lines": 0,
            "lines": Vec::<String>::new(),
        }))
        .into_response();
    };
    let all_lines = tokio::fs::read_to_string(&run.output_path)
        .await
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>();
    let truncated = all_lines
        .iter()
        .any(|line| line.contains("[output truncated:"));
    let line_offset = all_lines.len().saturating_sub(RUN_LOG_MAX_LINES);
    let retained = &all_lines[line_offset..];
    let total = all_lines.len();
    let start = from.max(line_offset).min(total);
    let start_idx = start.saturating_sub(line_offset);
    let end_idx = (start_idx + limit).min(retained.len());
    let end = line_offset + end_idx;
    let lines = retained[start_idx..end_idx].to_vec();
    let running = matches!(run.state.as_str(), "starting" | "running" | "orphaned");
    Json(serde_json::json!({
        "script": script,
        "run_id": run.id,
        "status": run.state,
        "running": running,
        "started_at": run.started_at,
        "finished_at": run.finished_at,
        "from": start,
        "next_from": end,
        "total_lines": total,
        "retained_bytes": all_lines.iter().map(String::len).sum::<usize>(),
        "truncated": truncated,
        "lines": lines,
    }))
    .into_response()
}

async fn get_maintenance_jobs(State(state): State<AppState>) -> Response {
    let state_dir = state
        .update_state_file
        .parent()
        .unwrap_or_else(|| Path::new("/var/lib/saturn-state"));
    let recovery = match maintenance_jobs::reconcile(state_dir).await {
        Ok(value) => value,
        Err(error) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, &error),
    };
    match maintenance_jobs::list(state_dir).await {
        Ok(jobs) => Json(serde_json::json!({
            "status": "ok",
            "recovery": recovery,
            "jobs": jobs,
        }))
        .into_response(),
        Err(error) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &error),
    }
}

async fn get_shutdown_status() -> Json<serde_json::Value> {
    Json(shutdown_controller::status())
}

async fn run_sse(
    State(state): State<AppState>,
    multipart: Multipart,
) -> Result<Response, Response> {
    let (script, flags, requested_deadline) = match parse_multipart(multipart).await {
        Ok(v) => v,
        Err(resp) => return Err(resp),
    };

    if !is_safe_script_name(&script) {
        return Err((StatusCode::BAD_REQUEST, "invalid script").into_response());
    }

    let script_path = state.scripts_dir.join(&script);
    if tokio::fs::metadata(&script_path).await.is_err() {
        return Err((StatusCode::NOT_FOUND, "script not found").into_response());
    }
    let repo_root = current_repo_root(&state);
    let script_is_python = script_path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("py"))
        .unwrap_or(false);
    if script_is_python {
        let script_resolved = tokio::fs::canonicalize(&script_path)
            .await
            .unwrap_or_else(|_| script_path.clone());
        let repo_root_resolved = tokio::fs::canonicalize(&repo_root)
            .await
            .unwrap_or_else(|_| repo_root.clone());
        if script_resolved.starts_with(&repo_root_resolved) {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "Refusing to execute Python scripts from repo tree. Use installed scripts in /opt/saturn-go/scripts.",
            ));
        }
    }
    let repo_root_display = repo_root.display().to_string();
    let g2_script = is_g2_update_script(&script);
    let saturngo_script = is_saturngo_update_script(&script);
    let saturngo_skip_git = saturngo_script && has_flag(&flags, "--skip-git");
    let g2_policy = if g2_script {
        let policy = load_update_policy(&state)
            .await
            .map_err(|e| json_error(StatusCode::INTERNAL_SERVER_ERROR, &e))?;
        if !update_policy_repo_configured(&policy) {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "Appliance Update repo URL is not configured. Save a GitHub repo URL first.",
            ));
        }
        Some(policy)
    } else {
        None
    };
    let saturngo_policy = if saturngo_script {
        let policy = load_saturngo_update_policy(&state)
            .await
            .map_err(|e| json_error(StatusCode::INTERNAL_SERVER_ERROR, &e))?;
        if !saturngo_skip_git && !update_policy_repo_configured(&policy) {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "Saturn Go repo URL is not configured. Save a GitHub repo URL first.",
            ));
        }
        if update_policy_repo_configured(&policy) {
            Some(policy)
        } else {
            None
        }
    } else {
        None
    };
    let lock_operation = format!("script:{script}");
    let lock_resources = maintenance_lock::script_resources(&script);
    maintenance_lock::probe(&lock_operation, lock_resources)
        .await
        .map_err(|error| json_error(StatusCode::CONFLICT, &error))?;
    let update_activity_guard = if g2_script || saturngo_script {
        let kind = if g2_script {
            "update-g2"
        } else {
            "saturngo-update"
        };
        Some(
            begin_update_activity(
                kind,
                format!("script={} repo_root={repo_root_display}", script),
            )
            .map_err(|e| json_error(StatusCode::CONFLICT, &e))?,
        )
    } else {
        None
    };

    let (tx, rx) = BoundedOutputSender::channel();

    let (run_id, start_line) = begin_script_run_log(&script, &flags);
    tx.try_send(start_line.clone());
    let deadline_seconds = script_deadline_seconds(&script, requested_deadline);
    let operation_guard = shutdown_controller::register(
        run_id.clone(),
        format!("script:{script}"),
        shutdown_controller::script_policy(&script),
    )
    .map_err(|error| {
        finish_script_run_log(&script, &run_id, "error");
        json_error(StatusCode::SERVICE_UNAVAILABLE, &error)
    })?;

    let state_dir = state
        .update_state_file
        .parent()
        .unwrap_or_else(|| Path::new("/var/lib/saturn-state"))
        .to_path_buf();
    let mut durable_job = maintenance_jobs::new_job(
        &state_dir,
        run_id.clone(),
        format!("script:{script}"),
        lock_resources,
        "authenticated-admin",
        serde_json::json!({
            "script": script.clone(),
            "flags": flags.clone(),
            "operation": lock_operation.clone(),
            "deadline_seconds": deadline_seconds,
        }),
    );
    if let Err(error) = maintenance_jobs::save(&state_dir, &durable_job).await {
        finish_script_run_log(&script, &run_id, "error");
        return Err(json_error(StatusCode::INTERNAL_SERVER_ERROR, &error));
    }
    let durable_output = PathBuf::from(&durable_job.output_path);
    if let Err(error) = maintenance_jobs::append_output_line(&durable_output, &start_line).await {
        finish_script_run_log(&script, &run_id, "error");
        return Err(json_error(StatusCode::INTERNAL_SERVER_ERROR, &error));
    }
    let durable_result = maintenance_jobs::broker_result_path(&state_dir, &run_id);

    let mut cmd = build_script_command(
        &script_path,
        &flags,
        &lock_operation,
        lock_resources,
        &run_id,
        &durable_output,
        &durable_result,
        deadline_seconds,
    );
    cmd.env("SATURN_REPO_ROOT", &repo_root_display);
    cmd.env("SATURN_DIR", &repo_root_display);
    cmd.env("SATURN_ACTIVE_REPO_ROOT", &repo_root_display);
    if let Some(policy) = &g2_policy {
        let target_ref = policy
            .custom_ref
            .clone()
            .unwrap_or_else(|| policy.stable_ref.clone());
        cmd.env("SATURN_UPDATE_POLICY_OWNER", policy.owner.trim());
        cmd.env("SATURN_UPDATE_POLICY_REPO", policy.repo.trim());
        cmd.env("SATURN_UPDATE_POLICY_REMOTE", policy.remote.trim());
        cmd.env("SATURN_UPDATE_POLICY_REF", target_ref.trim());
        cmd.env("SATURN_UPDATE_POLICY_URL", expected_remote_url(policy));
    }
    if let Some(policy) = &saturngo_policy {
        let target_ref = policy
            .custom_ref
            .clone()
            .unwrap_or_else(|| policy.stable_ref.clone());
        cmd.env("SATURN_SATURNGO_POLICY_OWNER", policy.owner.trim());
        cmd.env("SATURN_SATURNGO_POLICY_REPO", policy.repo.trim());
        cmd.env("SATURN_SATURNGO_POLICY_REMOTE", policy.remote.trim());
        cmd.env("SATURN_SATURNGO_POLICY_REF", target_ref.trim());
        cmd.env("SATURN_SATURNGO_POLICY_URL", expected_remote_url(policy));
        cmd.env(
            "SATURN_SATURNGO_DEPLOY_STATUS_FILE",
            state.saturngo_deploy_status_file.display().to_string(),
        );
    }

    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("Error: {e}");
            append_script_run_log_line(&script, &run_id, msg.clone());
            finish_script_run_log(&script, &run_id, "error");
            let _ = maintenance_jobs::append_output_line(&durable_output, &msg).await;
            let _ = maintenance_jobs::finish(
                &state_dir,
                &mut durable_job,
                "failed",
                maintenance_jobs::JobResult {
                    outcome: "failure".to_string(),
                    message: msg,
                    exit_code: None,
                },
            )
            .await;
            return Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response());
        }
    };
    let child_pid = child.id().unwrap_or(0);
    let identity_error = if child_pid == 0 {
        Some("maintenance child did not report a PID".to_string())
    } else if let Err(error) = operation_guard.set_process_group(child_pid as i32) {
        Some(error)
    } else {
        maintenance_jobs::mark_running(&state_dir, &mut durable_job, child_pid)
            .await
            .err()
    };
    if let Some(error) = identity_error {
        let _ = child.start_kill();
        finish_script_run_log(&script, &run_id, "error");
        let _ = maintenance_jobs::finish(
            &state_dir,
            &mut durable_job,
            "failed",
            maintenance_jobs::JobResult {
                outcome: "failure".to_string(),
                message: error.clone(),
                exit_code: None,
            },
        )
        .await;
        return Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("failed to persist maintenance child identity: {error}"),
        ));
    }

    if let Some(stdout) = child.stdout.take() {
        let tx_out = tx.clone();
        let script_out = script.clone();
        let run_id_out = run_id.clone();
        let line_sink: RunLineSink = Arc::new(move |line: String| {
            append_script_run_log_line(&script_out, &run_id_out, line);
        });
        tokio::spawn(async move {
            stream_process_output(stdout, tx_out, "", Some(line_sink)).await;
        });
    }

    if let Some(stderr) = child.stderr.take() {
        let tx_err = tx.clone();
        let script_err = script.clone();
        let run_id_err = run_id.clone();
        let line_sink: RunLineSink = Arc::new(move |line: String| {
            append_script_run_log_line(&script_err, &run_id_err, line);
        });
        tokio::spawn(async move {
            stream_process_output(stderr, tx_err, "ERR: ", Some(line_sink)).await;
        });
    }

    let script_wait = script.clone();
    let run_id_wait = run_id.clone();
    tokio::spawn(async move {
        let _update_activity_guard = update_activity_guard;
        let _operation_guard = operation_guard;
        let (terminal, controller_timed_out) =
            match tokio::time::timeout(Duration::from_secs(deadline_seconds), child.wait()).await {
                Ok(terminal) => (terminal, false),
                Err(_) => match tokio::time::timeout(Duration::from_secs(7), child.wait()).await {
                    Ok(terminal) => (terminal, true),
                    Err(_) => {
                        shutdown_controller::terminate_process_group(child_pid as i32).await;
                        (child.wait().await, true)
                    }
                },
            };
        let timed_out =
            controller_timed_out || maintenance_jobs::broker_timed_out(&durable_result).await;
        let cancelled = shutdown_controller::cancel_requested(&run_id_wait);
        let (line, run_status, durable_status, result) = if timed_out {
            let exit_code = terminal.as_ref().ok().and_then(|status| status.code());
            let message = format!(
                "Timed out after {deadline_seconds} seconds; maintenance process group terminated"
            );
            (
                message.clone(),
                "timed_out",
                "timed_out",
                maintenance_jobs::JobResult {
                    outcome: "timeout".to_string(),
                    message,
                    exit_code,
                },
            )
        } else if cancelled {
            let exit_code = terminal.as_ref().ok().and_then(|status| status.code());
            (
                "Cancelled by graceful shutdown".to_string(),
                "cancelled",
                "cancelled",
                maintenance_jobs::JobResult {
                    outcome: "cancelled".to_string(),
                    message:
                        "cancel-safe maintenance script was terminated during graceful shutdown"
                            .to_string(),
                    exit_code,
                },
            )
        } else {
            match terminal {
                Ok(status) if status.success() => (
                    "Done".to_string(),
                    "done",
                    "completed",
                    maintenance_jobs::JobResult {
                        outcome: "success".to_string(),
                        message: "maintenance script completed".to_string(),
                        exit_code: status.code(),
                    },
                ),
                Ok(status) => {
                    let line = format!("Error: {status}");
                    (
                        line.clone(),
                        "error",
                        "failed",
                        maintenance_jobs::JobResult {
                            outcome: "failure".to_string(),
                            message: line,
                            exit_code: status.code(),
                        },
                    )
                }
                Err(error) => {
                    let line = format!("Error: {error}");
                    (
                        line.clone(),
                        "error",
                        "failed",
                        maintenance_jobs::JobResult {
                            outcome: "failure".to_string(),
                            message: line,
                            exit_code: None,
                        },
                    )
                }
            }
        };
        tx.send_terminal(line.clone()).await;
        append_script_run_log_line(&script_wait, &run_id_wait, line.clone());
        finish_script_run_log(&script_wait, &run_id_wait, run_status);
        let _ = maintenance_jobs::append_output_line(&durable_output, &line).await;
        let _ =
            maintenance_jobs::finish(&state_dir, &mut durable_job, durable_status, result).await;
    });

    let stream = ReceiverStream::new(rx)
        .map(|line| Ok::<Event, std::convert::Infallible>(Event::default().data(line)));
    let sse = Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(5)));
    let mut resp = sse.into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    Ok(resp)
}

async fn parse_multipart(
    mut multipart: Multipart,
) -> Result<(String, Vec<String>, Option<u64>), Response> {
    let mut script = String::new();
    let mut flags = Vec::new();
    let mut deadline_seconds = None;

    loop {
        let Some(field) = multipart
            .next_field()
            .await
            .map_err(IntoResponse::into_response)?
        else {
            break;
        };
        let name = field.name().map(|s| s.to_string()).unwrap_or_default();
        let text = field.text().await.map_err(IntoResponse::into_response)?;
        if name == "script" {
            script = text;
        } else if name == "flags" {
            flags.push(text);
        } else if name == "deadline_seconds" {
            deadline_seconds = Some(text.trim().parse::<u64>().map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    "deadline_seconds must be an unsigned integer",
                )
                    .into_response()
            })?);
        }
    }

    if script.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "missing script").into_response());
    }

    Ok((script, flags, deadline_seconds))
}

async fn no_content() -> impl IntoResponse {
    StatusCode::NO_CONTENT
}

async fn disk_imaging_disabled() -> Response {
    (
        StatusCode::GONE,
        Json(serde_json::json!({
            "status": "disabled",
            "message": "Whole-disk imaging, cloning, and target wiping are disabled in Saturn Go. Use the documented local-console maintenance procedure."
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {

    use super::{
        append_script_run_log_line, begin_script_run_log, bind_addr_is_loopback,
        bridge_perf_file_telemetry, disk_imaging_disabled, environment_value,
        guarded_direct_operator, guarded_direct_receive_ready, parse_xdma_interrupts_text,
        satp_config_json, script_deadline_seconds, script_run_log_slot,
        shared_direct_receive_ready, systemd_environment_value, with_request_limit,
        xdma_operational_is_ready, APPLIANCE_POWER_HELPER, RADIO_BACKEND_SWITCH_HELPER,
    };
    use axum::{
        body::{Body, Bytes},
        http::{Request, StatusCode},
        routing::post,
        Router,
    };
    use tower::ServiceExt;

    use crate::state::{
        DEFAULT_SCRIPT_DEADLINE_SECS, DEFAULT_UPDATE_SCRIPT_DEADLINE_SECS,
        MAX_SCRIPT_DEADLINE_SECS, RUN_LOG_MAX_BYTES, RUN_LOG_MAX_LINES,
    };

    #[test]
    fn perf_service_pids_handles_missing_units_and_property_order() {
        assert_eq!(
            super::perf_service_pids(
                "MainPID=21\nId=saturn-bridge.service\n\nId=p2app.service\nMainPID=0\n"
            ),
            [None, Some(21)],
        );
        assert_eq!(
            super::perf_service_pids("Id=p2app.service\nMainPID=41\n"),
            [Some(41), None],
        );
    }

    #[test]
    fn perf_executable_hash_tracks_contents_and_inode_replacement() {
        let dir = std::env::temp_dir().join(format!(
            "saturn-executable-hash-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("running");
        std::fs::write(&path, b"original").unwrap();
        let cache = super::ExecutableHashCache::default();
        let original = cache.hash(&path).unwrap();
        assert_eq!(cache.hash(&path).unwrap(), original);
        std::fs::write(&path, b"changed in place").unwrap();
        let changed = cache.hash(&path).unwrap();
        assert_ne!(changed, original);
        let replacement = dir.join("replacement");
        std::fs::write(&replacement, b"replacement file").unwrap();
        std::fs::rename(replacement, &path).unwrap();
        let replaced = cache.hash(&path).unwrap();
        assert_ne!(replaced, changed);
        assert_eq!(replaced, super::sha256_file_hex(&path).unwrap());
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    #[ignore = "isolated executable hash A/B benchmark"]
    fn perf_executable_hash_ab() {
        let path = std::path::PathBuf::from(std::env::var_os("SATURN_PERF_EXECUTABLE").unwrap());
        let cache = super::ExecutableHashCache::default();
        let expected = super::sha256_file_hex(&path).unwrap();
        assert_eq!(cache.hash(&path).unwrap(), expected);
        for trial in 0..5 {
            for cached in if trial % 2 == 0 {
                [false, true]
            } else {
                [true, false]
            } {
                let start = std::time::Instant::now();
                for _ in 0..25 {
                    let hash = if cached {
                        cache.hash(&path)
                    } else {
                        super::sha256_file_hex(&path)
                    };
                    assert_eq!(hash.unwrap(), expected);
                }
                println!(
                    "executable_hash_ab trial={trial} cached={cached} calls=25 elapsed_us={}",
                    start.elapsed().as_micros(),
                );
            }
        }
    }

    async fn consume_request_body(_body: Bytes) -> StatusCode {
        StatusCode::NO_CONTENT
    }

    #[test]
    fn shared_owner_identity_and_version_survive_api_adaptation() {
        let path = std::env::temp_dir().join(format!(
            "saturn-shared-identity-perf-{}.json",
            std::process::id()
        ));
        let document = serde_json::json!({
            "schema_version":1, "updated_at_ms":10000, "source":"saturn-bridge", "backend":"xdma", "tx_owner":"shared",
            "metrics": {"pid":42, "app_version":"0.1.0", "build_git_sha":"3eb0f729238f228e02da49c7fc80089f8a1d879a",
                "product_id":1,"pcb_version":2,"software_id":4,"firmware_major":1,"firmware_minor":31,
                "fpga_build_id":0x53460004_u32,"fallback_config":false,
                "fpga_identity_source":"acquisition-owner-session-cache", "pure_signal_available":true,"tx_keyed":false}
        });
        std::fs::write(&path, document.to_string()).unwrap();
        let mut report = bridge_perf_file_telemetry(&path, Some(42), 11000).unwrap();
        crate::fpga_image_identity::annotate(&mut report);
        let current = &report["current"];
        assert_eq!(current["version"], "0.1.0");
        assert_eq!(
            current["build_git_sha"],
            "3eb0f729238f228e02da49c7fc80089f8a1d879a"
        );
        assert_eq!(current["fpga"]["available"], true);
        assert_eq!(current["fpga"]["product_version"], 2);
        assert_eq!(current["fpga"]["firmware_display"], "1.31.002");
        assert_eq!(current["fpga"]["rx_filter"], "22/Q24 saturated");
        assert_eq!(
            current["fpga"]["identity_source"],
            "acquisition-owner-session-cache"
        );
        assert!(current["fpga"]["clock_mask"].is_null());
        assert!(current["fpga"]["all_clocks_present"].is_null());
        assert_eq!(current["features"]["pure_signal"], true);
        assert_eq!(current["state"]["tx_mode"], false);
        assert!(bridge_perf_file_telemetry(&path, Some(43), 11000).is_err());
        assert!(bridge_perf_file_telemetry(&path, Some(42), 20000).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn shared_owner_receive_observations_satisfy_the_existing_app_gate() {
        let path =
            std::env::temp_dir().join(format!("saturn-shared-perf-{}.json", std::process::id()));
        std::fs::write(&path, r#"{
            "schema_version":1,"updated_at_ms":10000,"source":"saturn-bridge",
            "backend":"xdma","phase":"shared-ready-off","status":"review-only",
            "rf_safe":null,"rf_qualified":false,"tx_owner":"shared",
            "shared_host":{"clean_idle":true,"receive_ready":true,"rx_frames":100,"rx_iq_pairs":44800},
            "shared_acquisition":{"schema":"xdma-acquisition-study-v1",
                "fifo_monitor_threshold_words":16384,"scope":"cumulative RX session",
                "counters":{"dma_reads":21,"dma_bytes":86016,"header_errors":0,"header_resyncs":1,
                    "fifo_depth_hwm":900,"fifo_empty_observations":7,"host_buffer_drops":3,
                    "host_buffer_drop_bytes":12288,"host_pool_starvations":0},
                "fifo_snapshot":{"status":"available","valid":true,"generation":9,
                    "scope":"last owner snapshot","occupancy_words":[300,10,20,30],
                    "minimum_words":[0,0,0,0],"maximum_words":[900,30,40,50],
                    "event_transitions":[7,0,0,0]}},
            "rx_continuity":{"accepted_pairs":44800,"published_pairs":44032,
                "publication_dropped_pairs":0,"source_discontinuities":2},
            "metrics":{"pid":42,"client":1,"connections":2,"iq":1,"audio":1,
                "ddc_s":100.0,"frequency_hz":7200000,"sample_rate_hz":384000,"ddc":6,"adc":0,
                "tx_keyed":false,"tx_stream":false,"legacy_performance_available":false}
        }"#).unwrap();
        let telemetry = bridge_perf_file_telemetry(&path, Some(42), 11_000).unwrap();
        assert_eq!(telemetry["snapshot_readable"], true);
        assert_eq!(telemetry["pid_matches_service"], true);
        assert_eq!(telemetry["current"]["state"]["sdr_active"], true);
        assert_eq!(telemetry["current"]["state"]["tx_mode"], false);
        let observed = &telemetry["current"]["gauges"]["bridge"];
        assert_eq!(observed["connections"], 2);
        assert_eq!(observed["frequency_hz"], 7200000);
        assert_eq!(observed["legacy_performance_available"], false);
        let counters = &telemetry["current"]["counters"];
        assert_eq!(counters["ddc_dma_reads"], 21);
        assert_eq!(counters["ddc_dma_read_bytes"], 86016);
        assert_eq!(counters["ddc_header_errors"], 0);
        assert_eq!(counters["ddc_header_resyncs"], 1);
        assert_eq!(counters["ddc_host_buffer_drops"], 3);
        assert_eq!(counters["rx_accepted_iq_pairs"], 44800);
        assert_eq!(counters["rx_published_iq_pairs"], 44032);
        assert!(counters["ddc_fifo_faults"].is_null());
        assert!(counters["duc_dma_writes"].is_null());
        let gauges = &telemetry["current"]["gauges"];
        assert_eq!(gauges["direct_xdma_fifo_monitor"]["threshold_words"], 16384);
        assert_eq!(
            gauges["direct_xdma_fifo_monitor"]["poll_high_water_words"],
            900
        );
        assert_eq!(gauges["fpga_fifo_v29"]["occupancy_words"]["ddc"], 300);
        assert_eq!(
            gauges["fpga_fifo_v29"]["snapshot_scope"],
            "last owner snapshot"
        );
        assert!(gauges["fpga_fifo_v29"]["snapshot_timeout_count"].is_null());
        assert!(telemetry["current"]["fpga"]["firmware_version"].is_null());
        // A stop in progress cannot be converted into an RF-off assertion.
        let document = std::fs::read_to_string(&path)
            .unwrap()
            .replace("\"tx_keyed\":false", "\"tx_keyed\":null");
        std::fs::write(&path, document).unwrap();
        let stopping = bridge_perf_file_telemetry(&path, Some(42), 11_000).unwrap();
        assert!(stopping["current"]["state"]["tx_mode"].is_null());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn direct_xdma_perf_snapshot_is_authoritative_and_provenanced() {
        let path = std::env::temp_dir().join(format!(
            "saturn-bridge-perf-test-{}-{}.json",
            std::process::id(),
            std::thread::current().name().unwrap_or("unnamed")
        ));
        std::fs::write(
            &path,
            r#"{
                "schema_version":1,
                "updated_at_ms":10000,
                "source":"saturn-bridge",
                "backend":"xdma",
                "status":"ready",
                "metrics":{
                    "pid":42,"client":1,"connections":2,"iq":1,"audio":1,
                    "ddc_s":844.0,"dma_reads":100,"dma_bytes":409600,
                    "firmware_major":1,"firmware_minor":30,"clock_mask":15,
                    "product_id":1,"pcb_version":2,"software_id":4,
                    "date_code_hex":"09122026","fallback_config":false,
                    "sample_rate_hz":384000,"ddc":6,
                    "header_resync":2,"host_buffer_drops":3,
                    "host_buffer_drop_bytes":12288,"host_discontinuities":1,
                    "host_pool_starvations":0,"rx_fifo_thresholds":4,
                    "rx_fifo_almost_full":0,"rx_fifo_empty_observations":3,
                    "rx_fifo_startup_empty_observations":1,
                    "rx_fifo_monitor_threshold_words":16384,
                    "rx_fifo_hwm":754,"rx_fifo_hwm_scope":"bridge_session",
                    "rx_fifo_faults":0,
                    "per_ddc_almost_full_status":"read_error",
                    "per_ddc_almost_full_last_mask":null,
                    "per_ddc_almost_full_startup_status":"ok",
                    "per_ddc_almost_full_startup_mask":64,
                    "per_ddc_almost_full_startup_sampled_at_ms":9000,
                    "per_ddc_almost_full_startup_fifo_reset_completed_at_ms":8998,
                    "per_ddc_almost_full_startup_after_fifo_reset_us":2400,
                    "per_ddc_almost_full_startup_after_enable_us":1200,
                    "per_ddc_almost_full_successful_reads":25,
                    "per_ddc_almost_full_read_failures":1,
                    "ddc0_almost_full_observations":0,
                    "ddc6_almost_full_observations":2,
                    "rx_counter_v31":{"schema":"rxc1-v1","source_backend":"xdma",
                        "status":"partial","sampled_at_ms":10000,"host_acquisition_failures":1,
                        "ddc":[{"receiver":6,"status":"valid","snapshot_serial":7,
                            "host_token":123,"session_generation":2,"configuration_generation":3,
                            "observed_configuration_word":"0x0000000001","rate_code":4,
                            "accepted_pre_fir_pairs":"100","refused_pre_fir_pair_candidates":"9",
                            "accepted_clamped_iq_components":"11","partial_ready_anomalies":"2",
                            "one_sided_valid_anomalies":"1","overflow":false,"exact":true}]},
                    "wdsp_resume_count":2,"wdsp_resume_flush_failures":0,
                    "wdsp_resume_last_us":6100,"wdsp_resume_max_us":6400,
                    "fifo_v29_available":true,"fifo_v29_status":"available",
                    "fifo_v29_build_id":1446131968,"fifo_v29_snapshot_valid":true,
                    "fifo_v29_snapshot_generation":12,"fifo_v29_snapshot_timeout_count":0,
                    "fifo_v29_occupancy_ddc":42,"fifo_v29_occupancy_duc":77,
                    "fifo_v29_minimum_duc":0,"fifo_v29_maximum_duc":992,
                    "fifo_v29_events_duc":5,
                    "tx_stream":false,"tx_keyed":false,"tx_dma_writes":8,"tx_frames":16,
                    "tx_fifo_lwm":120,"tx_fifo_hwm":900,"tx_fifo_faults":0,
                    "tx_fifo_startup_underflows":0,
                    "adc_v30_available":true,"adc_v30_status":"available",
                    "adc_v30_build_id":1446195200,"adc_v30_snapshot_valid":true,
                    "adc_v30_snapshot_generation":13,"adc_v30_snapshot_retry_failure_count":0,
                    "adc_v30_clock_hz":122880000,"adc_v30_adc1_episode_count":5,
                    "adc_v30_adc2_episode_count":7,
                    "build_git_sha":"d570b4e6c58f09e71b03e2fdcc0ac66bbb9f5d1c",
                    "wdsp_flavor":"wdsp2-2.00"
                }
            }"#,
        )
        .unwrap();
        let telemetry = bridge_perf_file_telemetry(&path, Some(42), 11_000).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(telemetry["snapshot_readable"], true);
        assert_eq!(telemetry["pid_matches_service"], true);
        assert_eq!(telemetry["current"]["state"]["sdr_active"], true);
        assert_eq!(telemetry["current"]["fpga"]["firmware_version"], 30);
        assert_eq!(telemetry["current"]["counters"]["ddc_host_buffer_drops"], 3);
        assert_eq!(telemetry["current"]["counters"]["wdsp_resume_events"], 2);
        assert_eq!(
            telemetry["current"]["counters"]["wdsp_resume_flush_failures"],
            0
        );
        assert_eq!(telemetry["current"]["counters"]["adc_overflow_events"], 12);
        let counters = telemetry["current"]["counters"].as_object().unwrap();
        assert!(!counters.contains_key("ddc_dma_errors"));
        assert!(!counters.contains_key("ddc_send_errors"));
        assert!(!counters.contains_key("ddc_partial_sends"));
        assert_eq!(counters["duc_fifo_faults"], 0);
        assert_eq!(
            telemetry["current"]["gauges"]["fpga_fifo_v29"]["occupancy_words"]["ddc"],
            42
        );
        assert_eq!(
            telemetry["current"]["gauges"]["fpga_adc_v30"]["clock_hz"],
            122_880_000
        );
        assert_eq!(
            telemetry["current"]["gauges"]["direct_xdma_duc"]["fifo_occupancy_words"],
            77
        );
        assert_eq!(
            telemetry["current"]["gauges"]["direct_xdma_duc"]["fifo_maximum_words"],
            992
        );
        assert_eq!(
            telemetry["current"]["gauges"]["direct_xdma_duc"]["fifo_event_transitions"],
            5
        );
        assert_eq!(
            telemetry["current"]["gauges"]["direct_xdma_duc"]["tx_fifo_lwm"],
            120
        );
        assert_eq!(
            telemetry["current"]["gauges"]["direct_xdma_duc"]["tx_fifo_hwm"],
            900
        );
        assert_eq!(
            telemetry["current"]["gauges"]["direct_xdma_duc"]["host_queue_instrumented"],
            false
        );
        let per_ddc = &telemetry["current"]["gauges"]["per_ddc_almost_full"];
        let rx_counter = &telemetry["current"]["gauges"]["rx_counter_v31"];
        assert_eq!(rx_counter["source_backend"], "xdma");
        assert_eq!(rx_counter["ddc"][0]["receiver"], 6);
        assert_eq!(rx_counter["ddc"][0]["refused_pre_fir_pair_candidates"], "9");
        assert_eq!(rx_counter["ddc"][0]["accepted_clamped_iq_components"], "11");
        assert_eq!(per_ddc["source_register"], "0x6000");
        assert_eq!(per_ddc["status"], "read_error");
        assert!(per_ddc["last_mask"].is_null());
        assert_eq!(per_ddc["read_failures"], 1);
        assert_eq!(per_ddc["startup"]["mask"], 64);
        assert_eq!(per_ddc["startup"]["fifo_reset_completed_at_ms"], 8998);
        assert_eq!(per_ddc["startup"]["after_fifo_reset_us"], 2400);
        assert_eq!(per_ddc["startup"]["after_enable_us"], 1200);
        assert_eq!(per_ddc["observations"]["ddc0"], 0);
        assert_eq!(per_ddc["observations"]["ddc6"], 2);
        assert!(per_ddc["observations"]["ddc9"].is_null());
        let monitor = &telemetry["current"]["gauges"]["direct_xdma_fifo_monitor"];
        assert_eq!(monitor["threshold_words"], 16_384);
        assert_eq!(monitor["poll_high_water_scope"], "bridge_session");
        assert_eq!(monitor["seen_empty_observations"], 3);
        assert_eq!(monitor["startup_seen_empty_observations"], 1);
        assert_eq!(
            telemetry["current"]["gauges"]["bridge"]["build_git_sha"],
            "d570b4e6c58f09e71b03e2fdcc0ac66bbb9f5d1c"
        );
    }

    #[test]
    fn direct_xdma_perf_snapshot_reports_command_guard_totals_and_null_for_an_older_bridge() {
        let write = |name: &str, metrics: &str| {
            let path = std::env::temp_dir().join(format!(
                "saturn-bridge-perf-guards-{name}-{}.json",
                std::process::id()
            ));
            std::fs::write(
                &path,
                format!(
                    r#"{{"schema_version":1,"updated_at_ms":10000,"source":"saturn-bridge","backend":"xdma","metrics":{{"pid":42,{metrics}}}}}"#
                ),
            )
            .unwrap();
            path
        };

        let current = write(
            "current",
            r#""command_arm_cancelled":3,"command_mic_cancelled":5,"non_finite_controls_rejected":7"#,
        );
        let telemetry = bridge_perf_file_telemetry(&current, Some(42), 11_000).unwrap();
        let _ = std::fs::remove_file(&current);
        let counters = &telemetry["current"]["counters"];
        assert_eq!(counters["command_arm_cancelled"], 3);
        assert_eq!(counters["command_mic_cancelled"], 5);
        assert_eq!(counters["non_finite_controls_rejected"], 7);
        // The raw session totals are also available to the page as gauges.
        assert_eq!(
            telemetry["current"]["gauges"]["bridge"]["command_arm_cancelled"],
            3
        );

        // An older Bridge does not write them: unavailable, not zero.
        let older = write("older", r#""client":1"#);
        let telemetry = bridge_perf_file_telemetry(&older, Some(42), 11_000).unwrap();
        let _ = std::fs::remove_file(&older);
        let counters = telemetry["current"]["counters"].as_object().unwrap();
        for key in [
            "command_arm_cancelled",
            "command_mic_cancelled",
            "non_finite_controls_rejected",
        ] {
            assert!(counters[key].is_null(), "{key} must be null, not zero");
        }
    }

    #[test]
    fn direct_xdma_perf_snapshot_rejects_stale_or_wrong_pid_data() {
        let path = std::env::temp_dir().join(format!(
            "saturn-bridge-perf-stale-test-{}.json",
            std::process::id()
        ));
        std::fs::write(
            &path,
            r#"{"schema_version":1,"updated_at_ms":1000,"source":"saturn-bridge","backend":"xdma","metrics":{"pid":7}}"#,
        )
        .unwrap();
        assert!(bridge_perf_file_telemetry(&path, Some(7), 7_000).is_err());
        assert!(bridge_perf_file_telemetry(&path, Some(8), 1_100).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn radio_backend_switch_uses_root_owned_privileged_helper() {
        assert_eq!(
            RADIO_BACKEND_SWITCH_HELPER,
            "/usr/local/lib/saturn-go/scripts/saturn-radio-backend-switch-root.sh"
        );
        assert_eq!(
            APPLIANCE_POWER_HELPER,
            "/usr/local/lib/saturn-go/scripts/saturn-appliance-power-root.sh"
        );
    }

    #[test]
    fn xdma_interrupt_parser_sums_cpu_columns_only() {
        let raw = concat!(
            "           CPU0       CPU1       CPU2       CPU3\n",
            " 45:         10         20         30         40  PCI-MSI  xdma0-user\n",
            " 46:          1          2          3          4  PCI-MSI  xdma0-h2c-0\n",
            " 47:         99         99         99         99  PCI-MSI  ethernet\n",
        );
        let (total, lines) = parse_xdma_interrupts_text(raw);
        assert_eq!(total, 110);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["irq"], "45");
        assert_eq!(lines[1]["count"], 10);
    }

    #[test]
    fn xdma_backend_environment_supports_current_and_future_unit_formats() {
        assert_eq!(
            systemd_environment_value(
                "SATURN_FOO=1 SATURN_BRIDGE_RADIO_BACKEND=xdma SATURN_BAR=2",
                "SATURN_BRIDGE_RADIO_BACKEND"
            )
            .as_deref(),
            Some("xdma")
        );
        assert_eq!(
            systemd_environment_value(
                "'SATURN_BRIDGE_BACKEND=p2' \"SATURN_OTHER=value\"",
                "SATURN_BRIDGE_BACKEND"
            )
            .as_deref(),
            Some("p2")
        );
        assert_eq!(
            systemd_environment_value("SATURN_FOO=1", "SATURN_BRIDGE_BACKEND"),
            None
        );
    }

    #[test]
    fn satp_config_uses_bounded_protocol_defaults_and_environment() {
        let defaults = satp_config_json("");
        assert_eq!(defaults["enabled"], false);
        assert_eq!(defaults["port"], 50100);
        assert_eq!(defaults["sample_rate"], 48_000);
        assert_eq!(defaults["frames_per_packet"], 128);
        assert_eq!(defaults["jitter_target_frames"], 512);
        assert_eq!(defaults["jitter_capacity_frames"], 4096);
        assert_eq!(defaults["sink"], "null");
        assert_eq!(defaults["tx_audio_source"], "tci");
        assert_eq!(defaults["tx_chain_connected"], false);
        assert_eq!(defaults["rf_enabled"], false);

        let environment = concat!(
            "SATURN_BRIDGE_SATP_ENABLED=1 ",
            "SATURN_BRIDGE_SATP_HOST=192.168.0.139 ",
            "SATURN_BRIDGE_SATP_PORT=50123 ",
            "SATURN_BRIDGE_SATP_ALLOWED_SOURCE_IP=192.168.0.20 ",
            "SATURN_BRIDGE_SATP_JITTER_TARGET_FRAMES=1024 ",
            "SATURN_BRIDGE_TX_AUDIO_SOURCE=satp ",
            "SATURN_REMOTE_TX_RF_ENABLED=1"
        );
        let configured = satp_config_json(environment);
        assert_eq!(configured["enabled"], true);
        assert_eq!(configured["host"], "192.168.0.139");
        assert_eq!(configured["port"], 50123);
        assert_eq!(configured["allowed_source_ip"], "192.168.0.20");
        assert_eq!(configured["jitter_target_frames"], 1024);
        assert_eq!(configured["tx_audio_source"], "satp");
        assert_eq!(configured["sink"], "tx_thread");
        assert_eq!(configured["tx_chain_connected"], true);
        assert_eq!(configured["rf_enabled"], true);
        assert_eq!(
            environment_value(environment, "SATURN_BRIDGE_SATP_PORT="),
            Some("50123")
        );
    }

    #[test]
    fn xdma_operational_readiness_requires_fresh_safe_exclusive_ownership() {
        let ready = serde_json::json!({
            "present": true,
            "age_ms": 1000,
            "parse_error": null,
            "snapshot": {
                "backend": "xdma",
                "status": "ready",
                "rf_safe": true,
                "metrics": {
                    "tx_capable": true,
                    "dma_reads": 4,
                    "iq_pairs": 1024,
                },
            }
        });
        assert!(xdma_operational_is_ready(false, true, &ready));
        assert!(!xdma_operational_is_ready(true, true, &ready));
        assert!(!xdma_operational_is_ready(false, false, &ready));

        let mut stale = ready.clone();
        stale["age_ms"] = serde_json::json!(5001);
        assert!(!xdma_operational_is_ready(false, true, &stale));

        let mut unsafe_runtime = ready;
        unsafe_runtime["snapshot"]["rf_safe"] = serde_json::json!(false);
        assert!(!xdma_operational_is_ready(false, true, &unsafe_runtime));

        let mut receive_only = unsafe_runtime;
        receive_only["snapshot"]["rf_safe"] = serde_json::json!(true);
        receive_only["snapshot"]["metrics"]["tx_capable"] = serde_json::json!(false);
        assert!(!xdma_operational_is_ready(false, true, &receive_only));
    }

    #[test]
    fn guarded_direct_receive_requires_current_owner_and_fresh_pid_matched_heartbeat() {
        let owner = serde_json::json!({
            "transaction_status":"guarded-trial","operational_status":"reserved","selected":"xdma",
            "services":{"p2app":"inactive","saturn_bridge":"active"},
            "owner_lease":{"owner":"xdma","state":"ACTIVE","invocation":"current"},
        });
        assert!(guarded_direct_operator(&owner, "current"));
        assert!(!guarded_direct_operator(&owner, "different"));
        let mut heartbeat = serde_json::json!({
            "present":true,"parse_error":null,"age_ms":500,
            "snapshot":{"backend":"xdma","tx_owner":"shared","phase":"shared-ready-off",
                "rf_safe":null,"shared_host":{"receive_ready":true},
                "metrics":{"pid":3518,"tx_keyed":false,"tx_stream":false}}
        });
        assert!(guarded_direct_receive_ready(&heartbeat, 3518));
        assert!(!guarded_direct_receive_ready(&heartbeat, 3519));
        assert!(!xdma_operational_is_ready(false, true, &heartbeat));
        heartbeat["age_ms"] = serde_json::json!(5001);
        assert!(!guarded_direct_receive_ready(&heartbeat, 3518));
    }

    #[test]
    fn shared_receive_is_pid_matched_fresh_and_independent_of_tx_readiness() {
        let heartbeat = serde_json::json!({
            "present":true, "age_ms":854, "read_error":null, "parse_error":null,
            "snapshot":{
                "schema_version":1,"updated_at_ms":9146,"source":"saturn-bridge",
                "backend":"xdma","tx_owner":"shared","phase":"shared-ready-off",
                "status":"review-only","rf_qualified":false,"rf_safe":null,
                "metrics":{"pid":3518,"tx_keyed":false,"tx_stream":false,"source_pin":"a".repeat(64)},
                "shared_host":{"schema":"shared-owner-v1","receive_ready":true,"clean_idle":true,
                    "rx_frames":4,"rx_iq_pairs":1024}
            }
        });
        assert!(shared_direct_receive_ready(&heartbeat, 3518, 10_000));
        assert!(!xdma_operational_is_ready(false, true, &heartbeat));
        assert!(!shared_direct_receive_ready(&heartbeat, 3519, 10_000));
        assert!(!shared_direct_receive_ready(&heartbeat, 3518, 14_147));
        assert!(!shared_direct_receive_ready(&heartbeat, 3518, 8_145));
        for (field, value) in [
            ("/age_ms", serde_json::json!(5001)),
            ("/read_error", serde_json::json!("failed")),
            ("/parse_error", serde_json::json!("invalid")),
            ("/snapshot/status", serde_json::json!("ready")),
            ("/snapshot/phase", serde_json::json!("shared-keyed")),
            ("/snapshot/backend", serde_json::json!("p2")),
            (
                "/snapshot/metrics/source_pin",
                serde_json::json!("unverified"),
            ),
            ("/snapshot/metrics/tx_keyed", serde_json::json!(true)),
            ("/snapshot/metrics/tx_stream", serde_json::json!(true)),
            ("/snapshot/rf_qualified", serde_json::json!(true)),
            ("/snapshot/rf_safe", serde_json::json!(true)),
            ("/snapshot/shared_host/clean_idle", serde_json::json!(false)),
            (
                "/snapshot/shared_host/receive_ready",
                serde_json::json!(false),
            ),
            ("/snapshot/shared_host/rx_frames", serde_json::json!(3)),
            ("/snapshot/shared_host/rx_iq_pairs", serde_json::json!(1023)),
        ] {
            let mut invalid = heartbeat.clone();
            *invalid.pointer_mut(field).unwrap() = value;
            assert!(
                !shared_direct_receive_ready(&invalid, 3518, 10_000),
                "{field}"
            );
        }
        let mut missing = heartbeat;
        missing["snapshot"]
            .as_object_mut()
            .unwrap()
            .remove("rf_safe");
        assert!(!shared_direct_receive_ready(&missing, 3518, 10_000));
    }

    #[test]
    fn bind_addr_loopback_guard_accepts_only_local_hosts() {
        assert!(bind_addr_is_loopback("127.0.0.1:8080"));
        assert!(bind_addr_is_loopback("127.42.0.1:8080"));
        assert!(bind_addr_is_loopback("[::1]:8080"));
        assert!(bind_addr_is_loopback("localhost:8080"));

        assert!(!bind_addr_is_loopback("0.0.0.0:8080"));
        assert!(!bind_addr_is_loopback("192.168.0.139:8080"));
        assert!(!bind_addr_is_loopback("[::]:8080"));
    }

    #[tokio::test]
    async fn disk_imaging_routes_report_gone() {
        let response = disk_imaging_disabled().await;
        assert_eq!(response.status(), axum::http::StatusCode::GONE);
    }

    #[tokio::test]
    async fn ordinary_and_custom_limits_reject_oversized_requests() {
        for limit in [
            super::JSON_REQUEST_MAX_BYTES,
            super::CUSTOM_SCRIPT_REQUEST_MAX_BYTES,
        ] {
            let app = with_request_limit(
                Router::new().route("/limited", post(consume_request_body)),
                limit,
            );
            let request = Request::builder()
                .method("POST")
                .uri("/limited")
                .header("content-type", "application/octet-stream")
                .header("content-length", limit + 1)
                .body(Body::from(vec![0u8; limit + 1]))
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        }
    }

    #[tokio::test]
    async fn restore_limit_is_independent_from_small_request_limit() {
        let restore_limit = super::JSON_REQUEST_MAX_BYTES * 4;
        let body_bytes = super::JSON_REQUEST_MAX_BYTES + 1;
        let app = with_request_limit(
            Router::new().route("/restore", post(consume_request_body)),
            restore_limit,
        );
        let request = Request::builder()
            .method("POST")
            .uri("/restore")
            .header("content-type", "application/octet-stream")
            .header("content-length", body_bytes)
            .body(Body::from(vec![0u8; body_bytes]))
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    #[test]
    fn script_deadlines_have_workflow_defaults_and_an_absolute_maximum() {
        assert_eq!(
            script_deadline_seconds("cleanup-saturn-logs.sh", None),
            DEFAULT_SCRIPT_DEADLINE_SECS
        );
        assert_eq!(
            script_deadline_seconds("update-G2.py", None),
            DEFAULT_UPDATE_SCRIPT_DEADLINE_SECS
        );
        assert_eq!(
            script_deadline_seconds("operator.sh", Some(u64::MAX)),
            MAX_SCRIPT_DEADLINE_SECS
        );
    }

    #[test]
    fn script_run_log_is_bounded_by_lines_and_bytes() {
        let script = format!("bounded-log-test-{}.sh", std::process::id());
        let (run_id, _) = begin_script_run_log(&script, &[]);
        for _ in 0..(RUN_LOG_MAX_LINES + 25) {
            append_script_run_log_line(&script, &run_id, "x".repeat(512));
        }
        let guard = script_run_log_slot().lock().unwrap();
        let run = guard.get(&script).unwrap();
        assert!(run.lines.len() <= RUN_LOG_MAX_LINES);
        assert!(run.retained_bytes <= RUN_LOG_MAX_BYTES);
        assert!(run.truncated_lines > 0);
    }
}
