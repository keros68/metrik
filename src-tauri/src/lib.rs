mod adapters;
mod antigravity_hook;
mod app_server;
mod child_process;
mod claude_hook;
mod claude_oauth;
mod cli;
mod coding_quota;
mod detect;
mod domain;
mod engine;
mod i18n;
mod local_file;
#[cfg(target_os = "macos")]
mod macos;
mod pi_providers;
#[cfg(target_os = "linux")]
mod pinned_hover;
mod pricing;
mod projects;
mod quota;
mod quota_alerts;
mod response_speed;
mod schema;
mod speed_config;
mod speed_store;
mod speed_telemetry;
mod statusline;
mod storage;
#[cfg(windows)]
mod strip_detail;
mod surface_prefs;
mod sync;
#[cfg(target_os = "macos")]
mod widget_snapshot;

use anyhow::{Context, Result};
use domain::{CollectionSelection, UsageProjects, UsageReport, UsageSessions, UsageSnapshot};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{Manager, State};

/// 各家官方配额按 adapter 分桶缓存，跨快照持有以限流。取数节奏由各 provider
/// 自己声明，见 `quota` 模块。
type SharedQuotaCache = Arc<quota::QuotaCache>;

pub(crate) const DATABASE_FILE_NAME: &str = "metrik.sqlite3";
const RECOVERY_DATABASE_FILE_NAME: &str = "metrik.recovery.sqlite3";
const SQLITE_SIDECAR_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];
static MIGRATION_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct AppState {
    database_path: PathBuf,
    scan_gate: Arc<Mutex<()>>,
    quota_gate: Arc<Mutex<()>>,
    quota_cache: SharedQuotaCache,
    response_speed: Arc<response_speed::Collector>,
    #[cfg(target_os = "linux")]
    pinned_hover_monitors: Mutex<HashMap<String, Arc<pinned_hover::Monitor>>>,
}

/// 命令体放到阻塞线程池执行，错误转成界面直接展示的文字。
async fn run_blocking<T, F>(task: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(task)
        .await
        .map_err(|error| format!("background task failed: {error}"))?
        .map_err(|error| error.to_string())
}

/// 改设置或账本的命令持有扫描锁，避免与进行中的日志扫描交错写入。
fn lock_scan(gate: &Mutex<()>) -> Result<std::sync::MutexGuard<'_, ()>> {
    gate.lock()
        .map_err(|_| anyhow::anyhow!("usage scan lock poisoned"))
}

/// Linux 首窗必须在 WebView 初始化前决定位置，否则 GTK 会先映射默认居中的
/// 窗口，再由前端 localStorage 移动，造成肉眼可见的闪烁。
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct LinuxStartupPosition {
    x: i32,
    y: i32,
    #[serde(default)]
    offset_x: i32,
    #[serde(default)]
    offset_y: i32,
}

#[cfg(target_os = "linux")]
const LINUX_STARTUP_POSITION_FILE: &str = "linux-startup-position.json";

#[cfg(target_os = "linux")]
fn linux_startup_position_path(app: &tauri::AppHandle) -> Option<PathBuf> {
    app.path()
        .app_local_data_dir()
        .ok()
        .map(|directory| directory.join(LINUX_STARTUP_POSITION_FILE))
}

#[cfg(target_os = "linux")]
fn read_linux_startup_position(app: &tauri::AppHandle) -> Option<LinuxStartupPosition> {
    let path = linux_startup_position_path(app)?;
    let contents = fs::read(path).ok()?;
    serde_json::from_slice(&contents).ok()
}

#[cfg(target_os = "linux")]
fn restore_linux_startup_position(app: &tauri::AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    if let Some(position) = read_linux_startup_position(app) {
        let _ = window.set_position(tauri::PhysicalPosition::new(
            position.x.saturating_add(position.offset_x),
            position.y.saturating_add(position.offset_y),
        ));
    } else {
        // 首次安装没有位置可恢复时才居中；后续启动永远使用持久化坐标。
        let _ = window.center();
    }
    let _ = window.show();
}

/// Linux 托盘菜单和前端的置顶状态保持同一份权威值，以便菜单项准确显示
/// “置顶”或“取消置顶”。该状态只属于 Linux shell，Windows/macOS 不会编译它。
#[cfg(target_os = "linux")]
#[derive(Default)]
struct LinuxTrayPinMenu {
    pinned: AtomicBool,
    item: Mutex<Option<tauri::menu::MenuItem<tauri::Wry>>>,
}

fn sqlite_sidecar_path(database_path: &Path, suffix: &str) -> PathBuf {
    let mut path = database_path.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

fn staging_database_path(local_database: &Path) -> Result<PathBuf> {
    let parent = local_database
        .parent()
        .context("local database path has no parent directory")?;
    let file_name = local_database
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(DATABASE_FILE_NAME);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = MIGRATION_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(
        ".{file_name}.migration-{}-{timestamp}-{sequence}",
        std::process::id()
    )))
}

fn emergency_database_path() -> PathBuf {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = MIGRATION_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "metrik.session.{}.{}.{}.sqlite3",
        std::process::id(),
        timestamp,
        sequence
    ))
}

fn cleanup_staged_database(staged_database: &Path) {
    let _ = fs::remove_file(staged_database);
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        let _ = fs::remove_file(sqlite_sidecar_path(staged_database, suffix));
    }
}

fn sqlite_sidecar_exists(database_path: &Path) -> Result<bool> {
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        let sidecar = sqlite_sidecar_path(database_path, suffix);
        if sidecar
            .try_exists()
            .with_context(|| format!("failed to inspect SQLite sidecar {}", sidecar.display()))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn recovery_database_path(local_database: &Path, ordinal: u64) -> Result<PathBuf> {
    let parent = local_database
        .parent()
        .context("local database path has no parent directory")?;
    if ordinal == 1 {
        Ok(parent.join(RECOVERY_DATABASE_FILE_NAME))
    } else {
        Ok(parent.join(format!("metrik.recovery-{ordinal}.sqlite3")))
    }
}

fn select_recovery_database(local_database: &Path) -> Result<PathBuf> {
    let parent = local_database
        .parent()
        .context("local database path has no parent directory")?;
    fs::create_dir_all(parent).with_context(|| {
        format!(
            "failed to create local app data directory {}",
            parent.display()
        )
    })?;

    let mut ordinal = 1_u64;
    loop {
        let candidate = recovery_database_path(local_database, ordinal)?;
        if candidate.try_exists().with_context(|| {
            format!(
                "failed to inspect recovery database {}",
                candidate.display()
            )
        })? {
            return Ok(candidate);
        }

        // A sidecar without its matching main file may belong to a crashed or
        // interrupted database. Never let SQLite attach it to a fresh file.
        if sqlite_sidecar_exists(&candidate)? {
            ordinal = ordinal
                .checked_add(1)
                .context("exhausted recovery database names")?;
            continue;
        }

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                drop(file);
                if sqlite_sidecar_exists(&candidate)? {
                    // This empty main file was created by this attempt. Remove
                    // it rather than risk pairing it with a racing orphan.
                    fs::remove_file(&candidate).with_context(|| {
                        format!(
                            "failed to discard conflicted recovery database {}",
                            candidate.display()
                        )
                    })?;
                    ordinal = ordinal
                        .checked_add(1)
                        .context("exhausted recovery database names")?;
                    continue;
                }
                return Ok(candidate);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                // Another instance reserved the same deterministic recovery
                // file after our check. Reusing that main file is safe.
                return Ok(candidate);
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "failed to reserve recovery database {}",
                        candidate.display()
                    )
                });
            }
        }
    }
}

fn migrate_legacy_database(legacy_database: &Path, local_database: &Path) -> Result<()> {
    if legacy_database == local_database || local_database.try_exists()? {
        return Ok(());
    }
    if !legacy_database.try_exists()? {
        return Ok(());
    }

    let local_parent = local_database
        .parent()
        .context("local database path has no parent directory")?;
    fs::create_dir_all(local_parent).with_context(|| {
        format!(
            "failed to create local app data directory {}",
            local_parent.display()
        )
    })?;

    // Recheck after creating the directory so a concurrently-created local
    // database always wins over the legacy copy.
    if local_database.try_exists()? {
        return Ok(());
    }

    let staged_database = staging_database_path(local_database)?;
    let migration_result = (|| -> Result<()> {
        fs::copy(legacy_database, &staged_database).with_context(|| {
            format!(
                "failed to stage legacy database {}",
                legacy_database.display()
            )
        })?;

        let mut copied_sidecars = Vec::new();
        for suffix in SQLITE_SIDECAR_SUFFIXES {
            let legacy_sidecar = sqlite_sidecar_path(legacy_database, suffix);
            if legacy_sidecar.try_exists()? {
                let staged_sidecar = sqlite_sidecar_path(&staged_database, suffix);
                fs::copy(&legacy_sidecar, &staged_sidecar).with_context(|| {
                    format!(
                        "failed to stage legacy SQLite sidecar {}",
                        legacy_sidecar.display()
                    )
                })?;
                copied_sidecars.push(suffix);
            }
        }

        if local_database.try_exists()? {
            return Ok(());
        }

        // Install sidecars first and the main database last. Hard links provide
        // create-if-absent semantics on every supported desktop platform, so a
        // newer local database or sidecar can never be overwritten.
        let mut installed_sidecars = Vec::new();
        for suffix in SQLITE_SIDECAR_SUFFIXES {
            let local_sidecar = sqlite_sidecar_path(local_database, suffix);
            if local_sidecar.try_exists()? {
                anyhow::bail!(
                    "refusing to overwrite local SQLite sidecar {}",
                    local_sidecar.display()
                );
            }
        }

        let install_result = (|| -> Result<()> {
            for suffix in copied_sidecars {
                let staged_sidecar = sqlite_sidecar_path(&staged_database, suffix);
                let local_sidecar = sqlite_sidecar_path(local_database, suffix);
                fs::hard_link(&staged_sidecar, &local_sidecar).with_context(|| {
                    format!(
                        "refusing to overwrite local SQLite sidecar {}",
                        local_sidecar.display()
                    )
                })?;
                installed_sidecars.push(local_sidecar);
            }

            fs::hard_link(&staged_database, local_database).with_context(|| {
                format!(
                    "refusing to overwrite local database {}",
                    local_database.display()
                )
            })?;
            Ok(())
        })();

        if install_result.is_err() {
            // Only remove sidecars installed by this attempt when no other
            // process won the race and created the local database.
            if !local_database.try_exists()? {
                for sidecar in installed_sidecars {
                    let _ = fs::remove_file(sidecar);
                }
            }
        }
        install_result
    })();

    cleanup_staged_database(&staged_database);
    migration_result
}

pub(crate) fn resolve_database_path(
    legacy_database: &Path,
    local_database: &Path,
) -> Result<PathBuf> {
    let legacy_database = local_file::resolve_owned_accessible_path(legacy_database);
    let local_database = local_file::resolve_owned_accessible_path(local_database);
    let legacy_database = legacy_database.as_ref();
    let local_database = local_database.as_ref();
    match migrate_legacy_database(legacy_database, local_database) {
        Ok(()) => {
            if local_database.try_exists().with_context(|| {
                format!(
                    "failed to inspect local database {}",
                    local_database.display()
                )
            })? || !sqlite_sidecar_exists(local_database)?
            {
                return Ok(local_database.to_path_buf());
            }

            let recovery = select_recovery_database(local_database)?;
            eprintln!(
                "local database has an orphan SQLite sidecar; using recovery database {}",
                recovery.display()
            );
            Ok(recovery)
        }
        Err(migration_error) => {
            // A concurrent instance may have installed the local database
            // while this migration was staging files. Its main file wins.
            if local_database.try_exists().with_context(|| {
                format!(
                    "failed to inspect local database {} after migration failure",
                    local_database.display()
                )
            })? {
                return Ok(local_database.to_path_buf());
            }

            let recovery = select_recovery_database(local_database).with_context(|| {
                format!(
                    "legacy database migration failed ({migration_error:#}) and no recovery database could be used"
                )
            })?;
            eprintln!(
                "legacy database migration failed ({migration_error:#}); using recovery database {}",
                recovery.display()
            );
            Ok(recovery)
        }
    }
}

fn refresh_widget_agents(
    database_path: &Path,
    requested: Option<Vec<String>>,
    seed: bool,
) -> Option<Vec<String>> {
    #[cfg(target_os = "macos")]
    {
        let requested = requested.map(|agents| widget_snapshot::normalize_agent_filter(&agents));
        storage::open_database(database_path)
            .and_then(|connection| {
                let saved = storage::get_app_setting(
                    &connection,
                    widget_snapshot::AGENT_FILTER_SETTING_KEY,
                )?;
                // Once seeded, the saved selection wins over older window state.
                let (resolved, should_persist) =
                    widget_snapshot::resolve_agent_filter(saved.as_deref(), requested.as_deref());
                if seed && should_persist {
                    storage::set_app_setting(
                        &connection,
                        widget_snapshot::AGENT_FILTER_SETTING_KEY,
                        &serde_json::to_string(&resolved)?,
                    )?;
                }
                Ok(resolved)
            })
            .unwrap_or_else(|error| {
                eprintln!("Metrik could not read its WidgetKit Agent selection ({error:#})");
                requested.filter(|agents| !agents.is_empty())
            })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (database_path, seed);
        requested
    }
}

fn collection_selection(
    widget_agents: Option<&[String]>,
    strip_agents: Option<&[String]>,
) -> CollectionSelection {
    let widget = widget_agents.map_or_else(
        || vec!["codex", "claude"],
        |agents| agents.iter().map(String::as_str).collect(),
    );
    let strip = if cfg!(target_os = "macos") {
        &[]
    } else {
        strip_agents.unwrap_or_default()
    };
    CollectionSelection::from_ids(widget.into_iter().chain(strip.iter().map(String::as_str)))
}

fn read_refreshed_snapshot(
    database_path: &Path,
    period: &str,
    report: engine::ScanReport,
    quota: domain::AntigravityQuotaRefresh,
    usage: Option<domain::AntigravityUsageScan>,
) -> Result<UsageSnapshot> {
    let mut snapshot = engine::read_snapshot(database_path, period, report)?;
    if matches!(
        quota.status,
        domain::AntigravityQuotaRefreshStatus::Waiting
            | domain::AntigravityQuotaRefreshStatus::InvalidSnapshot
            | domain::AntigravityQuotaRefreshStatus::ReadFailed
            | domain::AntigravityQuotaRefreshStatus::WriteFailed
            | domain::AntigravityQuotaRefreshStatus::OlderSnapshot
    ) {
        if let Some(agent_quota) = snapshot
            .agent_quotas
            .iter_mut()
            .find(|agent| agent.agent == "antigravity")
        {
            for window in &mut agent_quota.windows {
                window.view.stale = true;
            }
        }
    }
    snapshot.antigravity_refresh = Some(domain::AntigravityRefresh {
        quota: Some(quota),
        usage,
        redirection_trust_enforced: local_file::redirection_trust_enforced(),
    });
    Ok(snapshot)
}

#[tauri::command]
async fn usage_snapshot(
    period: String,
    force: Option<bool>,
    widget_agents: Option<Vec<String>>,
    strip_agents: Option<Vec<String>>,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<UsageSnapshot, String> {
    let database_path = state.database_path.clone();
    let scan_gate = Arc::clone(&state.scan_gate);
    let quota_gate = Arc::clone(&state.quota_gate);
    let quota_cache = Arc::clone(&state.quota_cache);

    run_blocking(move || {
        // 本地日志扫描与官方额度网络拉取各自持独立互斥锁：慢速远端配额端点
        // 绝不阻塞本地日志扫描、设置读写或只读页面打开。
        let (report, selection, widget_agents, antigravity_quota) = {
            let _gate = lock_scan(&scan_gate)?;
            let widget_agents = refresh_widget_agents(&database_path, widget_agents, true);
            let selection = collection_selection(widget_agents.as_deref(), strip_agents.as_deref());
            let antigravity_quota = quota::refresh_antigravity_quota(
                &database_path,
                selection.refreshes_quota("antigravity"),
            );
            let report = engine::scan_and_prune(&database_path, &selection)?;
            (report, selection, widget_agents, antigravity_quota)
        };
        {
            let _qgate = quota_gate
                .lock()
                .map_err(|_| anyhow::anyhow!("quota refresh lock poisoned"))?;
            engine::refresh_quotas(
                &database_path,
                &quota_cache,
                force.unwrap_or(false),
                &selection,
            )?;
        }
        let antigravity_usage = report.antigravity_usage();
        let snapshot = read_refreshed_snapshot(
            &database_path,
            &period,
            report,
            antigravity_quota,
            Some(antigravity_usage),
        )?;

        if let Err(error) = storage::open_database(&database_path).and_then(|connection| {
            quota_alerts::check(
                &connection,
                &snapshot.agent_quotas,
                chrono::Utc::now().timestamp_millis(),
                |body| {
                    use tauri_plugin_notification::NotificationExt;
                    app.notification()
                        .builder()
                        .title(i18n::tr!("Metrik · 额度提醒", "Metrik · Quota alert"))
                        .body(body)
                        .show()?;
                    Ok(())
                },
            )
        }) {
            eprintln!("Metrik quota notification failed: {error}");
        }

        #[cfg(not(target_os = "macos"))]
        let _ = widget_agents;

        #[cfg(target_os = "macos")]
        if let Err(error) = widget_snapshot::persist(&snapshot, widget_agents.as_deref()) {
            // Widget publication is a secondary output. A temporary App Group or
            // filesystem failure must not hide the primary Metrik usage result.
            eprintln!("Metrik could not publish its WidgetKit snapshot ({error:#})");
        }

        Ok(snapshot)
    })
    .await
}

#[tauri::command]
async fn quota_snapshot(
    period: String,
    widget_agents: Option<Vec<String>>,
    strip_agents: Option<Vec<String>>,
    state: State<'_, AppState>,
) -> Result<UsageSnapshot, String> {
    let database_path = state.database_path.clone();
    let quota_gate = Arc::clone(&state.quota_gate);
    let quota_cache = Arc::clone(&state.quota_cache);

    run_blocking(move || {
        let widget_agents = refresh_widget_agents(&database_path, widget_agents, false);
        let selection = collection_selection(widget_agents.as_deref(), strip_agents.as_deref());
        let antigravity_quota = quota::refresh_antigravity_quota(
            &database_path,
            selection.refreshes_quota("antigravity"),
        );
        {
            let _qgate = quota_gate
                .lock()
                .map_err(|_| anyhow::anyhow!("quota refresh lock poisoned"))?;
            engine::refresh_quotas(&database_path, &quota_cache, false, &selection)?;
        }
        read_refreshed_snapshot(
            &database_path,
            &period,
            engine::ScanReport::for_selection(&selection),
            antigravity_quota,
            None,
        )
    })
    .await
}

#[tauri::command]
async fn quota_alert_settings(state: State<'_, AppState>) -> Result<bool, String> {
    let path = state.database_path.clone();
    run_blocking(move || {
        let connection =
            storage::open_database_read_only(&path).or_else(|_| storage::open_database(&path))?;
        quota_alerts::enabled(&connection)
    })
    .await
}

#[tauri::command]
async fn codex_reset_credits(
    state: State<'_, AppState>,
) -> Result<app_server::ResetCreditsView, String> {
    let gate = Arc::clone(&state.scan_gate);
    run_blocking(move || {
        let _gate = lock_scan(&gate)?;
        app_server::read_reset_credits(std::time::Duration::from_secs(15)).map_err(|_| {
            anyhow::anyhow!(i18n::tr!(
                "Codex 重置券查询失败，请确认 Codex 已登录后重试。",
                "Couldn't check Codex reset credits. Make sure Codex is signed in, then try again."
            ))
        })
    })
    .await
}

#[tauri::command]
async fn set_quota_alerts(enabled: bool, state: State<'_, AppState>) -> Result<bool, String> {
    let path = state.database_path.clone();
    let gate = Arc::clone(&state.scan_gate);
    run_blocking(move || {
        let _gate = lock_scan(&gate)?;
        storage::set_flag(
            &storage::open_database(&path)?,
            quota_alerts::ENABLED_KEY,
            enabled,
        )?;
        Ok(enabled)
    })
    .await
}

/// 设置窗口显式提交 macOS Agent 选择。它是唯一允许覆盖已保存选择的通道；
/// 普通 usage_snapshot 轮询只能读取该值，防止隐藏 WebView 用旧状态回滚设置。
#[tauri::command]
async fn set_macos_agent_selection(
    agents: Vec<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let agents = widget_snapshot::normalize_agent_filter(&agents);
        if agents.is_empty() {
            return Err(i18n::tr!(
                "macOS 菜单栏至少保留一个 Agent",
                "Keep at least one agent in the macOS menu bar"
            ));
        }
        let database_path = state.database_path.clone();
        let scan_gate = Arc::clone(&state.scan_gate);
        run_blocking(move || {
            let _gate = lock_scan(&scan_gate)?;
            let connection = storage::open_database(&database_path)?;
            storage::set_app_setting(
                &connection,
                widget_snapshot::AGENT_FILTER_SETTING_KEY,
                &serde_json::to_string(&agents)?,
            )?;
            drop(connection);

            // 选择本身不需要重新扫描 Agent 日志；用缓存快照即可立刻更新
            // WidgetKit 内容与时间线，额度/用量数值保持现有来源语义。
            let snapshot = engine::build_cached_snapshot(&database_path, "today")?;
            widget_snapshot::persist(&snapshot, Some(&agents))?;
            // 用户显式操作，即时 reload 一次让小组件马上换选择；频率受操作次数
            // 限制，不会耗尽 WidgetKit 的应用级刷新配额（轮询路径不 reload）。
            widget_snapshot::reload_timelines();
            Ok(())
        })
        .await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (agents, state);
        Err(i18n::tr!(
            "macOS Agent 选择仅用于 macOS",
            "Agent selection is available on macOS only"
        ))
    }
}

/// 读取后端保存的 macOS Agent 权威选择。macOS 的设置窗口、菜单栏面板、桌面组件
/// 是各自独立的 WebView，localStorage 互不同步，本地值只能当缓存；各窗口启动时
/// 以此为准。空数组表示还没有保存过选择（首次启动），窗口退回本地缓存播种。
#[tauri::command]
async fn get_macos_agent_selection(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    #[cfg(target_os = "macos")]
    {
        let database_path = state.database_path.clone();
        run_blocking(move || {
            let connection = storage::open_database(&database_path)?;
            let saved =
                storage::get_app_setting(&connection, widget_snapshot::AGENT_FILTER_SETTING_KEY)?;
            Ok(
                widget_snapshot::resolve_agent_filter(saved.as_deref(), None)
                    .0
                    .unwrap_or_default(),
            )
        })
        .await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = state;
        Err(i18n::tr!(
            "macOS Agent 选择仅用于 macOS",
            "Agent selection is available on macOS only"
        ))
    }
}

/// 只读历史报告：只查询本地账本已有数据，绝不触发日志扫描，不与 `usage_snapshot`
/// 共用扫描锁，保证报告页秒开。
#[tauri::command]
async fn usage_report(state: State<'_, AppState>) -> Result<UsageReport, String> {
    let database_path = state.database_path.clone();
    run_blocking(move || engine::build_report(&database_path)).await
}

/// 只读会话明细：只查询本地账本已有数据，绝不触发日志扫描，不占用扫描锁。
#[tauri::command]
async fn usage_sessions(
    period: String,
    state: State<'_, AppState>,
) -> Result<UsageSessions, String> {
    let database_path = state.database_path.clone();
    run_blocking(move || engine::build_sessions(&database_path, &period)).await
}

/// 只读项目明细：与会话明细同源，按分组规则归并后聚合。
#[tauri::command]
async fn usage_projects(
    period: String,
    state: State<'_, AppState>,
) -> Result<UsageProjects, String> {
    let database_path = state.database_path.clone();
    run_blocking(move || engine::build_projects(&database_path, &period)).await
}

/// 读取项目分组规则（手动项目根与隐藏目录）。
#[tauri::command]
async fn project_rules(state: State<'_, AppState>) -> Result<projects::ProjectRules, String> {
    let database_path = state.database_path.clone();
    run_blocking(move || projects::load_rules(&storage::open_database_read_only(&database_path)?))
        .await
}

/// 保存项目分组规则，返回归一化去重后的结果。只写 `app_setting` 一行，
/// 不触发扫描；分组在查询层生效，下一次读取即是新规则。
#[tauri::command]
async fn set_project_rules(
    rules: projects::ProjectRules,
    state: State<'_, AppState>,
) -> Result<projects::ProjectRules, String> {
    let database_path = state.database_path.clone();
    run_blocking(move || projects::save_rules(&storage::open_database(&database_path)?, rules))
        .await
}

/// 把前端拼好的 CSV 文本写入「下载」目录并返回完整路径。WebView 里的
/// blob 下载在 Tauri 下不会触发，所以导出必须走这条本地写入通道。
/// 内容由前端生成，只含账本统计字段，不含对话正文。
#[tauri::command]
async fn export_csv(file_name: String, content: String) -> Result<String, String> {
    run_blocking(move || {
        let safe_name: String = file_name
            .chars()
            .map(|c| match c {
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
                other => other,
            })
            .collect();
        // 扩展名固定为 .csv：内容来自 WebView，不能借文件名落成可执行类型。
        let safe_name = format!("{}.csv", safe_name.trim_end_matches(".csv"));
        let directory = dirs::download_dir()
            .or_else(dirs::home_dir)
            .ok_or_else(|| {
                anyhow::anyhow!(i18n::tr!(
                    "无法定位下载目录",
                    "Couldn't find the Downloads folder"
                ))
            })?;
        let mut target = directory.join(&safe_name);
        let mut counter = 1;
        while target.exists() {
            let stem = safe_name.trim_end_matches(".csv");
            target = directory.join(format!("{stem}-{counter}.csv"));
            counter += 1;
        }
        std::fs::write(&target, content.as_bytes()).map_err(|error| {
            anyhow::anyhow!(i18n::tr!(
                "写入 CSV 失败：{error}",
                "Couldn't write the CSV file: {error}"
            ))
        })?;
        Ok(target.to_string_lossy().into_owned())
    })
    .await
}

#[tauri::command]
async fn rebuild_local_ledger(
    period: String,
    widget_agents: Option<Vec<String>>,
    strip_agents: Option<Vec<String>>,
    state: State<'_, AppState>,
) -> Result<UsageSnapshot, String> {
    let database_path = state.database_path.clone();
    let scan_gate = Arc::clone(&state.scan_gate);
    let quota_gate = Arc::clone(&state.quota_gate);
    let quota_cache = Arc::clone(&state.quota_cache);

    run_blocking(move || {
        let (report, selection) = {
            let _gate = lock_scan(&scan_gate)?;
            let widget_agents = refresh_widget_agents(&database_path, widget_agents, true);
            let selection = collection_selection(widget_agents.as_deref(), strip_agents.as_deref());
            storage::reset_derived_ledger(&database_path, &selection)?;
            (
                engine::scan_and_prune(&database_path, &selection)?,
                selection,
            )
        };
        let antigravity_quota = quota::refresh_antigravity_quota(
            &database_path,
            selection.refreshes_quota("antigravity"),
        );
        {
            let _gate = quota_gate
                .lock()
                .map_err(|_| anyhow::anyhow!("quota refresh lock poisoned"))?;
            engine::refresh_quotas(&database_path, &quota_cache, false, &selection)?;
        }
        let antigravity_usage = report.antigravity_usage();
        read_refreshed_snapshot(
            &database_path,
            &period,
            report,
            antigravity_quota,
            Some(antigravity_usage),
        )
    })
    .await
}

/// 只读状态：开关是否开启、本机是否装了 Cursor、会话是否可用。不返回会话内容。
#[tauri::command]
async fn cursor_usage_status(
    state: State<'_, AppState>,
) -> Result<adapters::CursorUsageStatus, String> {
    let database_path = state.database_path.clone();
    run_blocking(move || {
        let connection = storage::open_database_read_only(&database_path)?;
        let enabled = storage::get_flag(&connection, adapters::CURSOR_USAGE_SETTING_KEY)?;
        Ok(adapters::cursor_usage_status(enabled))
    })
    .await
}

#[tauri::command]
async fn response_speed_status(
    state: State<'_, AppState>,
) -> Result<response_speed::CollectionStatus, String> {
    let collector = Arc::clone(&state.response_speed);
    run_blocking(move || {
        collector.status().map_err(|_| {
            anyhow::anyhow!(i18n::tr!(
                "响应速度采集状态读取失败。",
                "Could not read response-speed collection status."
            ))
        })
    })
    .await
}

#[tauri::command]
async fn set_response_speed_collection(
    agent_id: String,
    enabled: bool,
    state: State<'_, AppState>,
) -> Result<response_speed::CollectionStatus, String> {
    let collector = Arc::clone(&state.response_speed);
    let scan_gate = Arc::clone(&state.scan_gate);
    run_blocking(move || {
        let _gate = lock_scan(&scan_gate)?;
        collector.set_enabled(&agent_id, enabled)
    })
    .await
}

#[tauri::command]
async fn set_cursor_usage(
    enabled: bool,
    state: State<'_, AppState>,
) -> Result<adapters::CursorUsageStatus, String> {
    let database_path = state.database_path.clone();
    let scan_gate = Arc::clone(&state.scan_gate);
    run_blocking(move || {
        let _gate = lock_scan(&scan_gate)?;
        let mut connection = storage::open_database(&database_path)?;
        storage::set_flag(&connection, adapters::CURSOR_USAGE_SETTING_KEY, enabled)?;
        adapters::reset_cursor_runtime_state();
        if !enabled {
            storage::remove_adapter_ledger(&mut connection, "cursor")?;
        }
        Ok(adapters::cursor_usage_status(enabled))
    })
    .await
}

/// Grok Bot 共享额度池的只读状态。不向前端返回任何凭据内容。
#[tauri::command]
async fn grokbot_quota_status(
    state: State<'_, AppState>,
) -> Result<adapters::GrokBotQuotaStatus, String> {
    let database_path = state.database_path.clone();
    run_blocking(move || {
        let connection = storage::open_database_read_only(&database_path)?;
        let enabled = storage::get_flag(&connection, adapters::GROKBOT_QUOTA_SETTING_KEY)?;
        Ok(adapters::grokbot_quota_status(enabled))
    })
    .await
}

#[tauri::command]
async fn set_grokbot_quota(
    enabled: bool,
    state: State<'_, AppState>,
) -> Result<adapters::GrokBotQuotaStatus, String> {
    let database_path = state.database_path.clone();
    let scan_gate = Arc::clone(&state.scan_gate);
    let quota_cache = Arc::clone(&state.quota_cache);
    run_blocking(move || {
        let _gate = lock_scan(&scan_gate)?;
        let connection = storage::open_database(&database_path)?;
        storage::set_flag(&connection, adapters::GROKBOT_QUOTA_SETTING_KEY, enabled)?;
        if !enabled {
            // 关闭后删掉本来源写的展示行，不留一个没有来源的额度数字。
            connection.execute(
                "DELETE FROM quota_snapshot WHERE adapter_id = 'grokbot'",
                [],
            )?;
        }
        // 清缓存让下一次快照立即按新开关取数。
        if let Ok(mut guard) = quota_cache.lock() {
            guard.remove("grokbot");
        }
        Ok(adapters::grokbot_quota_status(enabled))
    })
    .await
}

/// 只读状态：开关是否开启、本机是否有 Claude 登录凭据、scope 是否满足。
/// 永不向前端返回 token 内容。
#[tauri::command]
async fn claude_oauth_status(
    state: State<'_, AppState>,
) -> Result<claude_oauth::ClaudeOauthStatus, String> {
    let database_path = state.database_path.clone();
    run_blocking(move || {
        let connection = storage::open_database_read_only(&database_path)?;
        let enabled = storage::get_flag(&connection, claude_oauth::SETTING_KEY)?;
        let failure = claude_oauth::last_failure(&connection)?;
        Ok(claude_oauth::ClaudeOauth::detected()
            .status(enabled)
            .with_failure(failure))
    })
    .await
}

#[tauri::command]
async fn set_claude_oauth(
    enabled: bool,
    state: State<'_, AppState>,
) -> Result<claude_oauth::ClaudeOauthStatus, String> {
    let database_path = state.database_path.clone();
    let scan_gate = Arc::clone(&state.scan_gate);
    let quota_cache = Arc::clone(&state.quota_cache);
    run_blocking(move || {
        let _gate = lock_scan(&scan_gate)?;
        let connection = storage::open_database(&database_path)?;
        storage::set_flag(&connection, claude_oauth::SETTING_KEY, enabled)?;
        if !enabled {
            // 关闭后清掉 OAuth 来源的展示行，下次扫描由钩子文件重新填充。
            connection.execute(
                "DELETE FROM quota_snapshot WHERE adapter_id = 'claude' AND source_label = ?1",
                [claude_oauth::SOURCE_LABEL],
            )?;
        }
        // 上一轮的失败原因对新开关无效，留着会指向已经不存在的问题。
        claude_oauth::clear_failure(&connection)?;
        // 清缓存让下一次快照立即按新开关取数。
        if let Ok(mut guard) = quota_cache.lock() {
            guard.remove("claude");
        }
        Ok(claude_oauth::ClaudeOauth::detected().status(enabled))
    })
    .await
}

#[tauri::command]
async fn deepseek_key_status() -> Result<Option<&'static str>, String> {
    run_blocking(|| Ok(coding_quota::deepseek_key_source())).await
}

#[tauri::command]
async fn configure_deepseek_key(
    api_key: Option<String>,
    state: State<'_, AppState>,
) -> Result<Option<&'static str>, String> {
    let database_path = state.database_path.clone();
    let quota_gate = Arc::clone(&state.quota_gate);
    let quota_cache = Arc::clone(&state.quota_cache);
    run_blocking(move || {
        let key = api_key
            .as_deref()
            .map(|raw| {
                coding_quota::normalize_deepseek_key(raw).ok_or_else(|| {
                    anyhow::anyhow!(i18n::tr!(
                        "请输入 DeepSeek 官方 API Key。",
                        "Enter a DeepSeek API key."
                    ))
                })
            })
            .transpose()?;
        let verified = key
            .map(|key| coding_quota::verify_deepseek_key(key, std::time::Duration::from_secs(10)))
            .transpose()?;
        let _gate = quota_gate
            .lock()
            .map_err(|_| anyhow::anyhow!("quota refresh lock poisoned"))?;
        let connection = storage::open_database(&database_path)?;
        coding_quota::write_deepseek_key(key).with_context(|| {
            i18n::tr!(
                "无法更新本机保存的 DeepSeek API Key。",
                "Couldn't update the locally saved DeepSeek API key."
            )
        })?;
        quota::apply_deepseek_configuration(&connection, &quota_cache, verified)?;
        Ok(coding_quota::deepseek_key_source())
    })
    .await
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct QoderCookieView {
    configured: bool,
    /// "file"（设置页保存）或 "env"（环境变量）；None = 未配置。
    source: Option<&'static str>,
    /// 保存/清除/验证的结果描述，给设置页直接展示。
    message: Option<String>,
    /// `message` 报告的是失败（已保存但验证失败）时为 true。
    message_is_error: bool,
}

#[tauri::command]
async fn qoder_cookie_status() -> Result<QoderCookieView, String> {
    let source = coding_quota::qoder_cookie_source();
    Ok(QoderCookieView {
        configured: source.is_some(),
        source,
        message: None,
        message_is_error: false,
    })
}

/// 保存（Some）或清除（None）设置页提供的 Qoder cookie；保存后立即拉一次
/// 官方 Credits 验证，把结果原样反馈——用户不用猜有没有配对。
#[tauri::command]
async fn configure_qoder_cookie(cookie: Option<String>) -> Result<QoderCookieView, String> {
    run_blocking(move || {
        // 宽容解析：整段请求标头 / cURL / 带 Cookie: 前缀 / 裸值都接受。
        let normalized = match cookie.as_deref() {
            Some(raw) => Some(coding_quota::normalize_qoder_cookie_input(raw).ok_or_else(
                || {
                    anyhow::anyhow!(i18n::tr!(
                        "粘贴内容中未找到 Cookie 行",
                        "No Cookie line found in the pasted text"
                    ))
                },
            )?),
            None => None,
        };
        let saved = coding_quota::write_qoder_cookie_file(normalized.as_deref())?;
        let source = coding_quota::qoder_cookie_source();
        if !saved {
            return Ok(QoderCookieView {
                configured: source.is_some(),
                source,
                message: Some(i18n::tr!(
                    "已清除本地保存的 Cookie。",
                    "Cleared the locally saved cookie."
                )),
                message_is_error: false,
            });
        }
        let (message, message_is_error) =
            match coding_quota::fetch_qoder_quota(std::time::Duration::from_secs(10)) {
                Ok(samples) => (
                    qoder_verified_message(
                        i18n::current(),
                        &samples[0],
                        chrono::Utc::now().timestamp_millis(),
                    ),
                    false,
                ),
                Err(error) => (
                    i18n::tr!(
                        "已保存，但验证失败：{error}",
                        "Saved, but verification failed: {error}"
                    ),
                    true,
                ),
            };
        Ok(QoderCookieView {
            configured: true,
            source,
            message: Some(message),
            message_is_error,
        })
    })
    .await
}

fn qoder_verified_message(lang: i18n::Lang, sample: &domain::QuotaSample, now_ms: i64) -> String {
    let reset = sample
        .resets_at_ms
        .map(|at| {
            let minutes = (at - now_ms) / 60_000;
            if minutes > 0 {
                let hours = (minutes + 30) / 60;
                let unit = i18n::plural(hours, "hour", "hours");
                i18n::tr_in!(
                    lang,
                    "，约 {hours} 小时后重置",
                    ", resets in about {hours} {unit}"
                )
            } else {
                String::new()
            }
        })
        .unwrap_or_default();
    let percent = sample.remaining_percent;
    i18n::tr_in!(
        lang,
        "已保存并验证成功：Credits 剩余 {percent:.0}%{reset}。",
        "Saved and verified: {percent:.0}% of credits left{reset}."
    )
}

#[tauri::command]
async fn sync_settings(state: State<'_, AppState>) -> Result<domain::SyncView, String> {
    let database_path = state.database_path.clone();

    // 与会话/项目/分组规则同一惯例：设置页的读取不占扫描锁。占了的话，打开
    // 设置正好赶上一次扫描，整张同步卡片要等扫描结束才出现——界面看着是
    // 空的，然后突然长出一截。写连接仍然要保留：首次调用会补写设备身份。
    run_blocking(move || sync::sync_view(&storage::open_database(&database_path)?)).await
}

#[tauri::command]
async fn configure_sync(
    directory: Option<String>,
    state: State<'_, AppState>,
) -> Result<domain::SyncView, String> {
    let database_path = state.database_path.clone();
    let scan_gate = Arc::clone(&state.scan_gate);
    run_blocking(move || {
        let _gate = lock_scan(&scan_gate)?;
        sync::configure(&mut storage::open_database(&database_path)?, directory)
    })
    .await
}

#[tauri::command]
async fn remove_sync_device(
    device_id: String,
    state: State<'_, AppState>,
) -> Result<domain::SyncView, String> {
    let database_path = state.database_path.clone();
    let scan_gate = Arc::clone(&state.scan_gate);
    run_blocking(move || {
        let _gate = lock_scan(&scan_gate)?;
        sync::remove_device(&mut storage::open_database(&database_path)?, &device_id)
    })
    .await
}

/// 无边框窗口（decorations: false）在 Windows 上默认不进任务栏：任务栏按钮
/// 由 WS_EX_APPWINDOW 决定，而 Tauri 的 setSkipTaskbar 只管 WS_EX_TOOLWINDOW，
/// 补不上这个样式。样式必须在窗口隐藏时改，重新显示后 shell 才会重读。
///
/// 光改样式还不够：Tauri 的 setSkipTaskbar(true) 是用 ITaskbarList::DeleteTab
/// 把窗口从任务栏**注销**的，样式翻转撤不掉这个注销（Win11 实测：APPWINDOW
/// 已置位、隐藏重显后按钮依旧不出现，AddTab 一调立即出现）。所以两件事都做：
/// 样式对齐 + ITaskbarList 登记/注销。
#[cfg(windows)]
mod taskbar {
    use core::ffi::c_void;
    use windows::core::GUID;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::ITaskbarList;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
    };

    const CLSID_TASKBAR_LIST: GUID = GUID::from_u128(0x56fdf344_fd6d_11d0_958a_006097c9a090);

    pub fn set_button(hwnd: isize, visible: bool) {
        let handle = HWND(hwnd as *mut c_void);
        unsafe {
            let current = GetWindowLongPtrW(handle, GWL_EXSTYLE) as u32;
            let updated = if visible {
                (current | WS_EX_APPWINDOW.0) & !WS_EX_TOOLWINDOW.0
            } else {
                (current & !WS_EX_APPWINDOW.0) | WS_EX_TOOLWINDOW.0
            };
            if updated != current {
                SetWindowLongPtrW(handle, GWL_EXSTYLE, updated as isize);
            }
            // 主线程调用（run_on_main_thread），COM 已由 WebView2 初始化。
            // 失败静默：任务栏登记是体验增强，不值得让整个变形流程失败。
            if let Ok(list) =
                CoCreateInstance::<_, ITaskbarList>(&CLSID_TASKBAR_LIST, None, CLSCTX_INPROC_SERVER)
            {
                let _ = list.HrInit();
                if visible {
                    let _ = list.AddTab(handle);
                } else {
                    let _ = list.DeleteTab(handle);
                }
            }
        }
    }
}

/// Win11 默认给顶层窗口画系统圆角，并沿那条弧描一道边。tao 的 `to_window_styles()`
/// 无条件加 `WS_CAPTION`（decorations: false 只在 `to_adjusted_window_styles()` 里剥，
/// 那个只用于算尺寸），所以无边框窗口照样被 DWM 圆角，而 tao/wry/tauri 三层都没有
/// 设置过这个属性。
///
/// DWM 的半径跟系统 DPI 走，`#root` 那条 `--glass-radius` 按物理像素钉死，两者不存在
/// 能重合的缩放档；再叠上客户区相对窗口的缩进，画面上就是两个同心圆角矩形——四角外
/// 面多一圈底，暗色档尤其明显。关掉 DWM 这条，`--glass-radius` 才是唯一轮廓。
///
/// 只关圆角，不用 `SetWindowRgn`：GDI region 是二值边界，压在 per-pixel alpha 上是硬
/// 锯齿；而且它在变形与内容测量并发时会短暂沿用旧区域（见 WINDOWS-GLASS-IMPLEMENTATION
/// 第 7 节）。pogget 用 region 是因为它是不透明窗口，没有 alpha 可用。
#[cfg(windows)]
pub(crate) fn disable_system_corner_rounding(hwnd: isize) {
    use core::ffi::c_void;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
    };

    let handle = HWND(hwnd as *mut c_void);
    let preference = DWMWCP_DONOTROUND;
    unsafe {
        // 失败静默：圆角是装饰，不值得让启动失败。
        let _ = DwmSetWindowAttribute(
            handle,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &preference as *const _ as *const c_void,
            std::mem::size_of_val(&preference) as u32,
        );
    }
}

/// 完整视图要出现在任务栏，小组件不要。调用方负责在隐藏状态下调用并随后重新显示。
#[tauri::command]
async fn set_taskbar_button(window: tauri::WebviewWindow, visible: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        let hwnd = window.hwnd().map_err(|error| error.to_string())?.0 as isize;
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        window
            .run_on_main_thread(move || {
                taskbar::set_button(hwnd, visible);
                let _ = sender.send(());
            })
            .map_err(|error| error.to_string())?;
        let _ = receiver.recv_timeout(std::time::Duration::from_secs(2));
    }
    #[cfg(not(windows))]
    {
        let _ = (&window, visible);
    }
    Ok(())
}

/// 一次 SetWindowPos 同时改位置和尺寸（物理像素）。JS 侧分开调 setSize 与
/// setPosition 是两次原生变更，DWM 会在中间合成一帧：竖条悬停扩窗/收回时实测
/// 有 6–11ms 窗口尺寸已变、位置未变，胶囊在屏幕上横跳一下。
/// 只在 Windows 实现；其它平台返回错误，由前端退回分开调用。
#[tauri::command]
async fn set_window_bounds(
    window: tauri::WebviewWindow,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        use core::ffi::c_void;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOZORDER,
        };

        let hwnd = window.hwnd().map_err(|error| error.to_string())?.0 as isize;
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        window
            .run_on_main_thread(move || {
                let result = unsafe {
                    SetWindowPos(
                        HWND(hwnd as *mut c_void),
                        None,
                        x,
                        y,
                        width as i32,
                        height as i32,
                        SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE,
                    )
                };
                let _ = sender.send(result.map_err(|error| error.to_string()));
            })
            .map_err(|error| error.to_string())?;
        receiver
            .recv_timeout(std::time::Duration::from_secs(2))
            .map_err(|error| error.to_string())?
    }
    #[cfg(not(windows))]
    {
        let _ = (&window, x, y, width, height);
        Err("set_window_bounds is only implemented on Windows".into())
    }
}

/// Windows 托盘余量徽标：把前端渲染好的 RGBA 位图换成任务栏托盘图标。
/// 隐藏窗口后任务栏按钮本身就没了，能常驻显示数字的只有通知区域的托盘图标；
/// 位图由 webview 里的 canvas 画出（渲染权威在前端，与悬浮窗尺寸同一套哲学），
/// 后端只做校验和登记。icon 为 None 时恢复应用默认图标。
#[derive(Debug, serde::Deserialize)]
struct TrayQuotaIcon {
    rgba: Vec<u8>,
    width: u32,
    height: u32,
}

/// 托盘图标尺寸上限：徽标实际是 32×32，这里只拦离谱的输入，不当作配置项。
const TRAY_ICON_MAX_EDGE: u32 = 256;

/// 负载校验：尺寸有界且 RGBA 长度与宽高一致。独立成函数供单测，不依赖平台。
fn validate_tray_quota_icon(icon: &TrayQuotaIcon) -> Result<(), String> {
    if icon.width == 0
        || icon.height == 0
        || icon.width > TRAY_ICON_MAX_EDGE
        || icon.height > TRAY_ICON_MAX_EDGE
    {
        let (width, height) = (icon.width, icon.height);
        return Err(i18n::tr!(
            "托盘图标尺寸超出范围：{width}×{height}",
            "Tray icon size out of range: {width}×{height}"
        ));
    }
    let expected = icon.width as usize * icon.height as usize * 4;
    if icon.rgba.len() != expected {
        let actual = icon.rgba.len();
        return Err(i18n::tr!(
            "托盘图标像素数据长度不匹配：{actual} ≠ {expected}",
            "Tray icon pixel data length mismatch: {actual} ≠ {expected}"
        ));
    }
    Ok(())
}

/// 设置 Windows 托盘图标为余量徽标；icon 为 None 时恢复默认图标与默认提示。
/// 其它平台没有这条路径（前端只在 Windows 调用），这里是 no-op。
#[tauri::command]
fn set_tray_quota_icon(
    app: tauri::AppHandle,
    icon: Option<TrayQuotaIcon>,
    tooltip: Option<String>,
) -> Result<(), String> {
    // 校验放在平台分支之前：非 Windows 构建里也读字段、走同一契约，
    // 否则 dead_code 会把 TrayQuotaIcon、校验函数和上限常量判成死代码。
    if let Some(payload) = icon.as_ref() {
        validate_tray_quota_icon(payload)?;
    }
    #[cfg(windows)]
    {
        let Some(tray) = app.tray_by_id("main") else {
            return Err(i18n::tr!(
                "任务栏托盘图标不存在",
                "The taskbar tray icon does not exist"
            ));
        };
        match icon {
            Some(payload) => {
                let image =
                    tauri::image::Image::new_owned(payload.rgba, payload.width, payload.height);
                tray.set_icon(Some(image))
                    .map_err(|error| error.to_string())?;
            }
            None => {
                let fallback = app.default_window_icon().cloned().ok_or_else(|| {
                    i18n::tr!("默认应用图标不可用", "The default app icon is unavailable")
                })?;
                tray.set_icon(Some(fallback))
                    .map_err(|error| error.to_string())?;
            }
        }
        // 提示文本跟着数字走（如 "Metrik · Claude 剩余 87%"）；恢复时回到默认。
        let tooltip = tooltip.filter(|text| !text.trim().is_empty());
        tray.set_tooltip(tooltip.as_deref().or(Some("Metrik")))
            .map_err(|error| error.to_string())?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (app, icon, tooltip);
        Ok(())
    }
}

/// X11 允许客户端读取和恢复全局窗口坐标；Wayland 刻意不暴露这套能力。
/// 前端据此决定是否启用位置记忆、钳位与边缘挂靠，而不是把所有 Linux
/// 会话一律降级。
#[cfg(target_os = "linux")]
fn linux_session_supports_global_window_coordinates(
    session: &str,
    has_wayland_display: bool,
    has_x11_display: bool,
) -> bool {
    let session = session.to_ascii_lowercase();
    if session == "wayland" || has_wayland_display {
        return false;
    }
    session == "x11" || has_x11_display
}

#[cfg(target_os = "linux")]
#[tauri::command]
fn linux_supports_global_window_coordinates() -> bool {
    linux_session_supports_global_window_coordinates(
        &std::env::var("XDG_SESSION_TYPE").unwrap_or_default(),
        std::env::var_os("WAYLAND_DISPLAY").is_some(),
        std::env::var_os("DISPLAY").is_some(),
    )
}

/// Configure the pinned widget's native hover watcher. On X11 one long-lived
/// worker queries window-relative pointer coordinates and changes the GTK
/// toplevel opacity directly.
#[cfg(target_os = "linux")]
#[tauri::command]
fn configure_pinned_hover(
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
    enabled: bool,
    target_opacity: f64,
) -> bool {
    let label = window.label().to_string();
    let monitor = match state.pinned_hover_monitors.lock() {
        Ok(mut map) => Arc::clone(
            map.entry(label)
                .or_insert_with(|| Arc::new(pinned_hover::Monitor::default())),
        ),
        Err(_) => return false,
    };
    pinned_hover::configure(window, monitor, enabled, target_opacity)
}

/// Synchronize the Linux tray item's label after a settings-page change.
#[cfg(target_os = "linux")]
#[tauri::command]
fn sync_linux_tray_pinned(state: State<'_, LinuxTrayPinMenu>, pinned: bool) {
    state.pinned.store(pinned, Ordering::Release);
    state.refresh_text(i18n::current());
}

#[cfg(target_os = "linux")]
impl LinuxTrayPinMenu {
    fn refresh_text(&self, lang: i18n::Lang) {
        let pinned = self.pinned.load(Ordering::Acquire);
        // 先克隆句柄并释放锁，再调用 GTK UI 线程方法，避免与托盘事件死锁。
        let item = self.item.lock().ok().and_then(|slot| slot.clone());
        if let Some(item) = item {
            let _ = item.set_text(linux_pin_label(lang, pinned));
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_pin_label(lang: i18n::Lang, pinned: bool) -> String {
    if pinned {
        i18n::tr_in!(lang, "取消置顶", "Unpin")
    } else {
        i18n::tr_in!(lang, "置顶", "Pin")
    }
}

/// Persist the exact GTK outer position and its inner/outer offset whenever a
/// Linux floating form is moved. This small native file is intentionally
/// separate from WebKit localStorage so setup can restore it before the first
/// WebView frame is ever mapped.
#[cfg(target_os = "linux")]
#[tauri::command]
fn persist_linux_startup_position(
    app: tauri::AppHandle,
    x: i32,
    y: i32,
    offset_x: i32,
    offset_y: i32,
) -> Result<(), String> {
    let Some(path) = linux_startup_position_path(&app) else {
        return Err("Linux application data directory is unavailable".into());
    };
    let position = LinuxStartupPosition {
        x,
        y,
        offset_x,
        offset_y,
    };
    let encoded = serde_json::to_vec(&position).map_err(|error| error.to_string())?;
    let parent = path
        .parent()
        .ok_or_else(|| "Linux startup position has no parent directory".to_string())?;
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    fs::write(path, encoded).map_err(|error| error.to_string())
}

#[tauri::command]
async fn claude_hook_status() -> Result<claude_hook::ClaudeHookStatus, String> {
    run_blocking(|| claude_hook::ClaudeHook::detected().status()).await
}

#[tauri::command]
async fn set_claude_hook(enabled: bool) -> Result<claude_hook::ClaudeHookStatus, String> {
    run_blocking(move || {
        let hook = claude_hook::ClaudeHook::detected();
        if enabled {
            hook.install()
        } else {
            hook.uninstall()
        }
    })
    .await
}

#[tauri::command]
async fn antigravity_hook_status() -> Result<antigravity_hook::AntigravityHookStatus, String> {
    run_blocking(|| antigravity_hook::AntigravityHook::detected().status()).await
}

#[tauri::command]
async fn set_antigravity_hook(
    enabled: bool,
) -> Result<antigravity_hook::AntigravityHookStatus, String> {
    run_blocking(move || {
        let hook = antigravity_hook::AntigravityHook::detected();
        if enabled {
            hook.install()
        } else {
            hook.uninstall()
        }
    })
    .await
}

#[tauri::command]
async fn refresh_antigravity_cli_quota(
    state: State<'_, AppState>,
) -> Result<antigravity_hook::AntigravityCliUsageResult, String> {
    let database_path = state.database_path.clone();
    run_blocking(move || {
        let samples =
            antigravity_hook::fetch_cli_usage_samples(std::time::Duration::from_secs(20))?;
        quota::import_antigravity_cli_usage(&database_path, &samples)
    })
    .await
}

/// 完整视图在 macOS 是带原生标题栏的独立窗口：用户手动选择明暗、且与系统相反时，
/// 让原生标题栏跟随内容主题（"自动"传 None，交回系统决定，与内容一致）。
/// Windows 的完整视图无边框、无原生标题栏，无需处理，这里对其它平台是 no-op。
// objc/cocoa 的老宏在 clippy 下报 unexpected_cfgs/deprecated，与 macos.rs 头部同理豁免。
#[cfg_attr(target_os = "macos", allow(deprecated, unexpected_cfgs))]
#[tauri::command]
fn set_native_theme(window: tauri::WebviewWindow, theme: Option<String>) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        use objc::{class, msg_send, sel, sel_impl};
        use tauri_nspanel::cocoa::base::{id, nil};
        use tauri_nspanel::cocoa::foundation::NSString;

        let resolved = match theme.as_deref() {
            Some("dark") => Some(tauri::Theme::Dark),
            Some("light") => Some(tauri::Theme::Light),
            _ => None,
        };
        window
            .set_theme(resolved)
            .map_err(|error| error.to_string())?;

        // 再把窗口级 appearance 直接压上（"自动"清回 nil，跟随系统）。
        // 标题栏能跟随它的前提是创建时清掉了 FullSizeContentView
        // （见 macos.rs 的 strip_fullsize_content_view）。
        // AppKit 不是线程安全的：Tauri 命令跑在线程池里，离主线程的
        // setAppearance: 会被静默忽略，必须派回主线程执行。
        let ns_window = window.ns_window().map_err(|error| error.to_string())? as usize;
        window
            .app_handle()
            .run_on_main_thread(move || {
                let appearance: id = unsafe {
                    match resolved {
                        Some(tauri::Theme::Dark) => {
                            let name = NSString::alloc(nil).init_str("NSAppearanceNameDarkAqua");
                            msg_send![class!(NSAppearance), appearanceNamed: name]
                        }
                        Some(tauri::Theme::Light) => {
                            let name = NSString::alloc(nil).init_str("NSAppearanceNameAqua");
                            msg_send![class!(NSAppearance), appearanceNamed: name]
                        }
                        _ => nil,
                    }
                };
                let ns_window = ns_window as id;
                unsafe {
                    let _: () = msg_send![ns_window, setAppearance: appearance];
                }
            })
            .map_err(|error| error.to_string())?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (&window, theme);
    }
    Ok(())
}

/// 主面板独立窗口：macOS 走原生 macos.rs；Windows / Linux 也开独立标准窗口，
/// 保持桌面卡片和桌面胶囊同时可见，调样式实时预览。
/// 必须是 async 命令并在后台线程创建窗口，避免 Windows WebView2 同步 IPC 死锁。
#[tauri::command]
async fn open_expanded_window(app: tauri::AppHandle, nav: Option<String>) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        // macOS 的 open_expanded_window 会调用 AppKit（orderOut:/setActivationPolicy:），
        // 必须在主线程执行。
        let handle = app.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        app.run_on_main_thread(move || {
            let _ = tx.send(macos::open_expanded_window(handle, nav));
        })
        .map_err(|error| error.to_string())?;
        rx.recv().map_err(|error| error.to_string())?
    }
    #[cfg(all(desktop, not(target_os = "macos")))]
    {
        tauri::async_runtime::spawn_blocking(move || {
            set_surface_visible_inner(&app, "expanded", true, nav.as_deref())
        })
        .await
        .map_err(|error| error.to_string())?
    }
    #[cfg(not(desktop))]
    {
        let _ = (app, nav);
        Err("Expanded window is desktop only".into())
    }
}

/// 跨平台待消费的主面板导航目标：当主面板正在加载期间再次点击「设置」，
/// 避免一次性事件丢失，前端挂好监听器后主动取走最新路由。
#[cfg(desktop)]
#[derive(Default)]
struct PendingPanelNav(Mutex<Option<String>>);

#[cfg(desktop)]
pub(crate) fn set_pending_panel_nav(app: &tauri::AppHandle, nav: &str) {
    if let Some(state) = app.try_state::<PendingPanelNav>() {
        if let Ok(mut slot) = state.0.lock() {
            *slot = Some(nav.to_string());
        }
    }
}

#[tauri::command]
fn take_pending_panel_nav(app: tauri::AppHandle) -> Option<String> {
    #[cfg(desktop)]
    {
        app.try_state::<PendingPanelNav>()
            .and_then(|state| state.0.lock().ok().and_then(|mut slot| slot.take()))
    }
    #[cfg(not(desktop))]
    {
        let _ = app;
        None
    }
}

/// 串行化窗口创建与显示切换，避免并发请求重复创建同一 label 窗口。
#[cfg(all(desktop, not(target_os = "macos")))]
#[derive(Default)]
struct SurfaceCreateLock(Mutex<()>);

/// 串行化 Windows 悬浮偏好的 SQLite 读写，避免并发切换覆盖彼此，并供更新前排空。
#[cfg(windows)]
#[derive(Default)]
struct SurfacePersistLock(Mutex<()>);

/// Windows 悬浮窗口运行态与持久化状态槽（同一把内存锁覆盖 setup 前后，绝不跨窗口或 SQLite I/O 持有）。
#[cfg(windows)]
struct WindowsSurfaceState(Arc<Mutex<surface_prefs::SurfaceRuntimeSlot>>);

/// Windows 悬浮切换受理门闸：托盘/设置切换受理时登记，更新前刷盘屏障先等全部已受理切换执行完毕。
#[cfg(windows)]
#[derive(Default)]
struct WindowsSurfaceAdmission(surface_prefs::SurfaceAdmissionGate);

/// 记录 Linux 期望的悬浮窗口可见态，防止异步初始化或换向期间误把已隐藏窗口重新显示。
#[cfg(target_os = "linux")]
#[derive(Default)]
struct RequestedSurfaceVisibility(Mutex<HashMap<&'static str, bool>>);

#[cfg(target_os = "linux")]
fn set_requested_visibility(app: &tauri::AppHandle, key: &'static str, visible: bool) {
    if let Some(state) = app.try_state::<RequestedSurfaceVisibility>() {
        if let Ok(mut map) = state.0.lock() {
            map.insert(key, visible);
        }
    }
}

#[cfg(windows)]
fn is_surface_requested(app: &tauri::AppHandle, key: &'static str) -> bool {
    app.try_state::<WindowsSurfaceState>()
        .and_then(|state| {
            state
                .0
                .lock()
                .ok()
                .and_then(|slot| slot.as_ready().map(|m| m.is_runtime_requested(key)))
        })
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn is_surface_requested(app: &tauri::AppHandle, key: &'static str) -> bool {
    app.try_state::<RequestedSurfaceVisibility>()
        .and_then(|state| state.0.lock().ok().and_then(|map| map.get(key).copied()))
        .unwrap_or(true)
}

#[cfg(all(desktop, not(target_os = "macos")))]
#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SurfaceVisibilityPayload {
    compact: bool,
    strip: bool,
    expanded: bool,
}

#[cfg(all(desktop, not(target_os = "macos")))]
const SURFACE_VISIBILITY_EVENT: &str = "metrik://surface-visibility";

#[cfg(desktop)]
const PANEL_NAV_EVENT: &str = "metrik://panel-nav";

#[cfg(all(desktop, not(target_os = "macos")))]
fn current_surface_visibility(app: &tauri::AppHandle) -> SurfaceVisibilityPayload {
    let is_shown = |label: &str| {
        app.get_webview_window(label)
            .map(|window| {
                window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(false)
            })
            .unwrap_or(false)
    };
    #[cfg(windows)]
    {
        // Windows 悬浮形态的勾选与托盘切换以会话意图为准（最小化时仍视为未展示以便一键还原），
        // 避免 applyWindowMode 调整胶囊尺寸期间的短暂 hide() 反转用户的取消勾选操作。
        let is_floating_checked = |surface: &'static str, label: &str| {
            let minimized = app
                .get_webview_window(label)
                .and_then(|window| window.is_minimized().ok())
                .unwrap_or(false);
            !minimized && is_surface_requested(app, surface)
        };
        SurfaceVisibilityPayload {
            compact: is_floating_checked("compact", "main"),
            strip: is_floating_checked("strip", "strip"),
            expanded: is_shown("expanded"),
        }
    }
    #[cfg(not(windows))]
    SurfaceVisibilityPayload {
        compact: is_shown("main"),
        strip: is_shown("strip"),
        expanded: is_shown("expanded"),
    }
}

#[cfg(all(desktop, not(target_os = "macos")))]
fn sync_surface_visibility(app: &tauri::AppHandle) {
    use tauri::Emitter;
    let state = current_surface_visibility(app);
    if let Some(menu) = app.try_state::<SurfaceTrayMenu>() {
        menu.sync_checked(state);
    }
    let _ = app.emit(SURFACE_VISIBILITY_EVENT, state);
}

#[cfg(all(desktop, not(target_os = "macos")))]
fn ensure_strip_window(app: &tauri::AppHandle) -> Result<tauri::WebviewWindow, String> {
    if let Some(window) = app.get_webview_window("strip") {
        return Ok(window);
    }
    let mut builder = tauri::WebviewWindowBuilder::new(
        app,
        "strip",
        tauri::WebviewUrl::App("index.html?view=strip".into()),
    )
    .title("Metrik Strip")
    .inner_size(240.0, 28.0)
    .min_inner_size(28.0, 28.0)
    .decorations(false)
    .transparent(true)
    .shadow(false)
    .maximizable(false)
    .skip_taskbar(true)
    .visible(false)
    .always_on_top(false);
    #[cfg(target_os = "linux")]
    {
        builder = builder.resizable(true);
    }
    #[cfg(not(target_os = "linux"))]
    {
        builder = builder.resizable(false);
    }
    let window = builder.build().map_err(|error| error.to_string())?;
    #[cfg(windows)]
    if let Ok(hwnd) = window.hwnd() {
        disable_system_corner_rounding(hwnd.0 as isize);
    }
    Ok(window)
}

#[cfg(windows)]
fn recover_storage_baseline_locked(app: &tauri::AppHandle) {
    let needs_recovery = app
        .try_state::<WindowsSurfaceState>()
        .and_then(|state| {
            state
                .0
                .lock()
                .ok()
                .and_then(|slot| slot.as_ready().map(|m| m.needs_storage_recovery()))
        })
        .unwrap_or(false);
    if !needs_recovery {
        return;
    }
    if let Some(app_state) = app.try_state::<AppState>() {
        let recovered = surface_prefs::read_stored(&app_state.database_path);
        if let Some(state) = app.try_state::<WindowsSurfaceState>() {
            if let Ok(mut slot) = state.0.lock() {
                if let Some(machine) = slot.as_ready_mut() {
                    machine.reconcile_recovered_read(recovered);
                }
            }
        }
    }
}

#[cfg(windows)]
fn show_window_if_runtime_requested(
    app: &tauri::AppHandle,
    surface_key: &'static str,
    label: &'static str,
    unminimize: bool,
) -> Result<bool, String> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
    let handle = app.clone();
    app.run_on_main_thread(move || {
        let allowed =
            handle
                .try_state::<WindowsSurfaceState>()
                .and_then(|state| {
                    state.0.lock().ok().and_then(|slot| {
                        slot.as_ready().map(|m| m.is_runtime_requested(surface_key))
                    })
                })
                .unwrap_or(false);
        if allowed {
            if let Some(window) = handle.get_webview_window(label) {
                if unminimize {
                    let _ = window.unminimize();
                }
                let _ = window.show();
                let _ = window.set_focus();
                let _ = tx.send(true);
                return;
            }
        }
        let _ = tx.send(false);
    })
    .map_err(|error| error.to_string())?;
    Ok(rx.recv().unwrap_or(false))
}

#[cfg(windows)]
fn resolve_pending_duplicate_launch_locked(app: &tauri::AppHandle) {
    let should_open = app
        .try_state::<WindowsSurfaceState>()
        .and_then(|state| {
            state.0.lock().ok().and_then(|mut slot| {
                slot.as_ready_mut()
                    .map(|m| m.take_pending_activate_if_no_floating_requested())
            })
        })
        .unwrap_or(false);
    if should_open {
        for label in ["main", "strip", "expanded"] {
            if let Some(window) = app.get_webview_window(label) {
                if window.is_visible().unwrap_or(false) {
                    let _ = window.unminimize();
                    let _ = window.set_focus();
                    return;
                }
            }
        }
        let _ = set_surface_visible_inner_locked(app, "expanded", true, None);
    }
}

#[tauri::command]
async fn restore_floating_surfaces(
    app: tauri::AppHandle,
    compact: bool,
    strip: bool,
) -> Result<surface_prefs::FloatingSurfacePrefs, String> {
    #[cfg(windows)]
    {
        let Some(admission_guard) = app.state::<WindowsSurfaceAdmission>().0.try_enter() else {
            return Err("application is shutting down for update or exit".to_string());
        };
        tauri::async_runtime::spawn_blocking(move || {
            let _admission_guard = admission_guard;
            let create_lock = app.state::<SurfaceCreateLock>();
            let _create_guard = create_lock.0.lock().map_err(|error| error.to_string())?;
            let mut effective = {
                let persist_lock = app.state::<SurfacePersistLock>();
                let _persist_guard = persist_lock.0.lock().map_err(|error| error.to_string())?;
                recover_storage_baseline_locked(&app);
                let plan = {
                    let state = app.state::<WindowsSurfaceState>();
                    let mut slot = state.0.lock().map_err(|error| error.to_string())?;
                    let machine = slot
                        .as_ready_mut()
                        .ok_or_else(|| "surface state is not initialized".to_string())?;
                    machine.plan_startup(surface_prefs::FloatingSurfacePrefs { compact, strip })
                };
                if let Some(to_commit) = plan.commit {
                    let database_path = app.state::<AppState>().database_path.clone();
                    match surface_prefs::write_stored(&database_path, to_commit) {
                        Ok(()) => {
                            if let Ok(mut slot) = app.state::<WindowsSurfaceState>().0.lock() {
                                if let Some(machine) = slot.as_ready_mut() {
                                    machine.mark_committed(to_commit);
                                }
                            }
                        }
                        Err(error) => {
                            eprintln!(
                                "Metrik could not persist floating surface preferences ({error:#})"
                            );
                        }
                    }
                }
                plan.effective
            };
            if effective.strip {
                if let Err(error) = ensure_strip_window(&app) {
                    eprintln!("Metrik could not create the quota strip window ({error})");
                    if let Ok(mut slot) = app.state::<WindowsSurfaceState>().0.lock() {
                        if let Some(machine) = slot.as_ready_mut() {
                            machine.record_surface_startup_failed("strip");
                        }
                    }
                    effective.strip = false;
                }
            }
            sync_surface_visibility(&app);
            resolve_pending_duplicate_launch_locked(&app);
            Ok(effective)
        })
        .await
        .map_err(|error| error.to_string())?
    }
    #[cfg(not(windows))]
    {
        let _ = app;
        Ok(surface_prefs::FloatingSurfacePrefs { compact, strip })
    }
}

/// Windows 悬浮窗口原生条件显示：与显式切换（`SurfaceCreateLock`）串行，
/// 并在主线程上原子检查运行态请求后再 `show()`，杜绝检查后被隐藏/关闭再误显示的竞态。
#[tauri::command]
async fn reveal_floating_surface(app: tauri::AppHandle, surface: String) -> Result<bool, String> {
    #[cfg(windows)]
    {
        let (surface_key, label): (&'static str, &'static str) = match surface.as_str() {
            "compact" => ("compact", "main"),
            "strip" => ("strip", "strip"),
            _ => return Ok(false),
        };
        tauri::async_runtime::spawn_blocking(move || {
            let create_lock = app.state::<SurfaceCreateLock>();
            let _guard = create_lock.0.lock().map_err(|error| error.to_string())?;
            let shown = show_window_if_runtime_requested(&app, surface_key, label, false)?;
            if shown {
                if let Ok(mut slot) = app.state::<WindowsSurfaceState>().0.lock() {
                    if let Some(machine) = slot.as_ready_mut() {
                        machine.on_surface_revealed();
                    }
                }
                sync_surface_visibility(&app);
            } else {
                sync_surface_visibility(&app);
                resolve_pending_duplicate_launch_locked(&app);
            }
            Ok(shown)
        })
        .await
        .map_err(|error| error.to_string())?
    }
    #[cfg(not(windows))]
    {
        let _ = (app, surface);
        Ok(false)
    }
}

#[cfg(windows)]
fn flush_windows_surface_preferences_blocking(
    app: &tauri::AppHandle,
    lock_for_exit: bool,
) -> Result<(), String> {
    let gate = app.state::<WindowsSurfaceAdmission>().0.clone();
    gate.close_and_wait_until_drained();
    let result = (|| -> Result<(), String> {
        let create_lock = app.state::<SurfaceCreateLock>();
        let _create_guard = create_lock.0.lock().map_err(|error| error.to_string())?;
        let persist_lock = app.state::<SurfacePersistLock>();
        let _persist_guard = persist_lock.0.lock().map_err(|error| error.to_string())?;
        recover_storage_baseline_locked(app);
        let decision = {
            let state = app.state::<WindowsSurfaceState>();
            let slot = state.0.lock().map_err(|error| error.to_string())?;
            slot.as_ready()
                .map(|machine| machine.flush_decision())
                .unwrap_or(surface_prefs::FlushDecision::UnresolvedOverrides)
        };
        match decision {
            surface_prefs::FlushDecision::Clean => Ok(()),
            surface_prefs::FlushDecision::Commit(prefs) => {
                let database_path = app.state::<AppState>().database_path.clone();
                surface_prefs::write_stored(&database_path, prefs).map_err(|error| {
                    format!("failed to persist floating surface preferences: {error:#}")
                })?;
                if let Ok(mut slot) = app.state::<WindowsSurfaceState>().0.lock() {
                    if let Some(machine) = slot.as_ready_mut() {
                        machine.mark_committed(prefs);
                    }
                }
                Ok(())
            }
            surface_prefs::FlushDecision::UnresolvedOverrides => Err(
                "floating surface preferences have unresolved overrides pending baseline recovery"
                    .to_string(),
            ),
        }
    })();
    if result.is_err() || !lock_for_exit {
        gate.reopen();
    }
    result
}

/// 更新器移交安装进程前的持久化屏障：关闭切换受理门闸并排空所有已受理切换，
/// 再重读基线并重试尚未落盘的脏偏好；`lock_for_exit` 为 true 时保持关闭直至退出。
#[tauri::command]
async fn flush_surface_preferences(
    app: tauri::AppHandle,
    lock_for_exit: Option<bool>,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        let keep_closed = lock_for_exit.unwrap_or(false);
        tauri::async_runtime::spawn_blocking(move || {
            flush_windows_surface_preferences_blocking(&app, keep_closed)
        })
        .await
        .map_err(|error| error.to_string())?
    }
    #[cfg(not(windows))]
    {
        let _ = (app, lock_for_exit);
        Ok(())
    }
}

/// 若更新器在 `flush_surface_preferences(lock_for_exit=true)` 后安装失败，重新打开切换受理门闸。
#[tauri::command]
fn reopen_surface_preference_admission(app: tauri::AppHandle) {
    #[cfg(windows)]
    if let Some(gate) = app.try_state::<WindowsSurfaceAdmission>() {
        gate.0.reopen();
    }
    #[cfg(not(windows))]
    let _ = app;
}

#[cfg(all(desktop, not(target_os = "macos")))]
fn ensure_expanded_window(
    app: &tauri::AppHandle,
    nav: Option<&str>,
) -> Result<(tauri::WebviewWindow, bool), String> {
    if let Some(window) = app.get_webview_window("expanded") {
        return Ok((window, false));
    }
    let mut url = String::from("index.html?view=expanded");
    if let Some(nav) = nav.filter(|value| !value.is_empty()) {
        url.push_str("&nav=");
        url.push_str(nav);
    }
    // 按主显示器工作区自适应初始与最小尺寸，与下方 .center() 的目标屏幕一致，
    // 避免主屏为高 DPI 小屏（如 1366×768@125%）而副屏较大时标题栏超出屏幕。
    let monitor = app.primary_monitor().ok().flatten();
    let (work_w, work_h) = monitor
        .map(|m| {
            let scale = m.scale_factor().max(1.0);
            let wa = m.work_area().size;
            (f64::from(wa.width) / scale, f64::from(wa.height) / scale)
        })
        .unwrap_or((1152.0, 792.0));
    let target_w = 1120.0_f64.min((work_w - 32.0).max(320.0));
    let target_h = 760.0_f64.min((work_h - 32.0).max(320.0));
    let min_w = 960.0_f64.min(target_w);
    let min_h = 700.0_f64.min(target_h);
    let window =
        tauri::WebviewWindowBuilder::new(app, "expanded", tauri::WebviewUrl::App(url.into()))
            .title("Metrik")
            .inner_size(target_w, target_h)
            .min_inner_size(min_w, min_h)
            .decorations(false)
            .transparent(false)
            .resizable(true)
            .maximizable(true)
            .skip_taskbar(false)
            .center()
            .visible(false)
            .build()
            .map_err(|error| error.to_string())?;
    Ok((window, true))
}

#[cfg(windows)]
fn record_and_persist_explicit_surface(app: &tauri::AppHandle, key: &'static str, visible: bool) {
    let persist_lock = app.try_state::<SurfacePersistLock>();
    let _persist_guard = persist_lock.as_ref().and_then(|lock| lock.0.lock().ok());
    recover_storage_baseline_locked(app);
    let commit = app.try_state::<WindowsSurfaceState>().and_then(|state| {
        state.0.lock().ok().and_then(|mut slot| {
            slot.as_ready_mut()
                .and_then(|machine| machine.record_explicit_toggle(key, visible))
        })
    });
    if let Some(next_prefs) = commit {
        if let Some(app_state) = app.try_state::<AppState>() {
            match surface_prefs::write_stored(&app_state.database_path, next_prefs) {
                Ok(()) => {
                    if let Some(state) = app.try_state::<WindowsSurfaceState>() {
                        if let Ok(mut slot) = state.0.lock() {
                            if let Some(machine) = slot.as_ready_mut() {
                                machine.mark_committed(next_prefs);
                            }
                        }
                    }
                }
                Err(error) => {
                    eprintln!("Metrik could not persist floating surface preferences ({error:#})");
                }
            }
        }
    }
}

#[cfg(all(desktop, not(target_os = "macos")))]
fn set_surface_visible_inner_locked(
    app: &tauri::AppHandle,
    surface: &str,
    visible: bool,
    nav: Option<&str>,
) -> Result<(), String> {
    use tauri::Emitter;

    match surface {
        "compact" => {
            #[cfg(windows)]
            record_and_persist_explicit_surface(app, "compact", visible);
            #[cfg(target_os = "linux")]
            set_requested_visibility(app, "compact", visible);
            if visible {
                #[cfg(windows)]
                {
                    if show_window_if_runtime_requested(app, "compact", "main", true)? {
                        if let Some(state) = app.try_state::<WindowsSurfaceState>() {
                            if let Ok(mut slot) = state.0.lock() {
                                if let Some(machine) = slot.as_ready_mut() {
                                    machine.on_surface_revealed();
                                }
                            }
                        }
                    }
                }
                #[cfg(not(windows))]
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.unminimize();
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            } else if let Some(window) = app.get_webview_window("main") {
                let _ = window.hide();
            }
        }
        "strip" => {
            #[cfg(windows)]
            record_and_persist_explicit_surface(app, "strip", visible);
            #[cfg(target_os = "linux")]
            set_requested_visibility(app, "strip", visible);
            if visible {
                let existed = app.get_webview_window("strip").is_some();
                let window = match ensure_strip_window(app) {
                    Ok(window) => window,
                    Err(error) => {
                        #[cfg(windows)]
                        if let Some(state) = app.try_state::<WindowsSurfaceState>() {
                            if let Ok(mut slot) = state.0.lock() {
                                if let Some(machine) = slot.as_ready_mut() {
                                    machine.record_surface_startup_failed("strip");
                                }
                            }
                        }
                        sync_surface_visibility(app);
                        return Err(error);
                    }
                };
                if existed {
                    #[cfg(windows)]
                    {
                        let _ = window;
                        if show_window_if_runtime_requested(app, "strip", "strip", true)? {
                            if let Some(state) = app.try_state::<WindowsSurfaceState>() {
                                if let Ok(mut slot) = state.0.lock() {
                                    if let Some(machine) = slot.as_ready_mut() {
                                        machine.on_surface_revealed();
                                    }
                                }
                            }
                        }
                    }
                    #[cfg(not(windows))]
                    {
                        let _ = window.unminimize();
                        let _ = window.show();
                        let _ = window.set_focus();
                    }
                }
            } else {
                #[cfg(windows)]
                strip_detail::hide_internal(app);
                if let Some(window) = app.get_webview_window("strip") {
                    let _ = window.hide();
                }
            }
        }
        "expanded" | "panel" => {
            #[cfg(windows)]
            record_and_persist_explicit_surface(app, "expanded", visible);
            #[cfg(target_os = "linux")]
            set_requested_visibility(app, "expanded", visible);
            if visible {
                if let Some(nav) = nav.filter(|value| !value.is_empty()) {
                    set_pending_panel_nav(app, nav);
                }
                let (window, created) = ensure_expanded_window(app, nav)?;
                let _ = window.set_skip_taskbar(false);
                #[cfg(windows)]
                {
                    let _ = show_window_if_runtime_requested(app, "expanded", "expanded", true)?;
                }
                #[cfg(not(windows))]
                {
                    let _ = window.unminimize();
                    let _ = window.show();
                    let _ = window.set_focus();
                }
                if !created {
                    if let Some(nav) = nav.filter(|value| !value.is_empty()) {
                        let _ = app.emit_to("expanded", PANEL_NAV_EVENT, nav);
                    }
                }
            } else if let Some(window) = app.get_webview_window("expanded") {
                let _ = window.hide();
            }
        }
        _ => return Err(format!("unknown surface: {surface}")),
    }
    sync_surface_visibility(app);
    Ok(())
}

#[cfg(all(desktop, not(target_os = "macos")))]
fn set_surface_visible_inner(
    app: &tauri::AppHandle,
    surface: &str,
    visible: bool,
    nav: Option<&str>,
) -> Result<(), String> {
    let create_lock = app.try_state::<SurfaceCreateLock>();
    let _guard = create_lock.as_ref().and_then(|lock| lock.0.lock().ok());
    set_surface_visible_inner_locked(app, surface, visible, nav)
}

#[cfg(all(desktop, not(target_os = "macos")))]
fn toggle_surface_from_tray(app: &tauri::AppHandle, surface: &str) -> Result<(), String> {
    let create_lock = app.try_state::<SurfaceCreateLock>();
    let _guard = create_lock.as_ref().and_then(|lock| lock.0.lock().ok());
    let current = current_surface_visibility(app);
    let next = match surface {
        "compact" => !current.compact,
        "strip" => !current.strip,
        "expanded" => !current.expanded,
        _ => return Err(format!("unknown surface: {surface}")),
    };
    set_surface_visible_inner_locked(app, surface, next, None)
}

#[tauri::command]
async fn set_surface_visible(
    app: tauri::AppHandle,
    surface: String,
    visible: bool,
    nav: Option<String>,
) -> Result<(), String> {
    #[cfg(all(desktop, not(target_os = "macos")))]
    {
        #[cfg(windows)]
        let Some(admission_guard) = app.state::<WindowsSurfaceAdmission>().0.try_enter() else {
            return Err("application is shutting down for update or exit".to_string());
        };
        tauri::async_runtime::spawn_blocking(move || {
            #[cfg(windows)]
            let _admission_guard = admission_guard;
            set_surface_visible_inner(&app, &surface, visible, nav.as_deref())
        })
        .await
        .map_err(|error| error.to_string())?
    }
    #[cfg(not(all(desktop, not(target_os = "macos"))))]
    {
        let _ = (app, surface, visible, nav);
        Ok(())
    }
}

#[tauri::command]
fn is_surface_visibility_requested(app: tauri::AppHandle, surface: String) -> bool {
    #[cfg(all(desktop, not(target_os = "macos")))]
    {
        match surface.as_str() {
            "compact" => is_surface_requested(&app, "compact"),
            "strip" => is_surface_requested(&app, "strip"),
            "expanded" => is_surface_requested(&app, "expanded"),
            _ => true,
        }
    }
    #[cfg(not(all(desktop, not(target_os = "macos"))))]
    {
        let _ = (app, surface);
        true
    }
}

#[tauri::command]
fn get_surface_visibility(app: tauri::AppHandle) -> serde_json::Value {
    #[cfg(all(desktop, not(target_os = "macos")))]
    {
        serde_json::to_value(current_surface_visibility(&app)).unwrap_or_default()
    }
    #[cfg(not(all(desktop, not(target_os = "macos"))))]
    {
        let _ = app;
        serde_json::json!({ "compact": true, "strip": false, "expanded": false })
    }
}

#[tauri::command]
fn notify_surface_visibility(app: tauri::AppHandle) {
    #[cfg(all(desktop, not(target_os = "macos")))]
    sync_surface_visibility(&app);
    #[cfg(not(all(desktop, not(target_os = "macos"))))]
    let _ = app;
}

/// macOS 可选桌面组件由独立原生窗口承载；其它平台没有对应形态。
#[tauri::command]
fn set_macos_desktop_widget_visible(app: tauri::AppHandle, visible: bool) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        macos::set_desktop_widget_visible(&app, visible)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, visible);
        Err(i18n::tr!(
            "桌面组件仅用于 macOS",
            "The desktop widget is available on macOS only"
        ))
    }
}

/// macOS 菜单栏面板在紧凑卡片与胶囊条之间切换尺寸；后端负责在改尺寸后
/// 重新锚定菜单栏图标。其它平台不调用此命令。
/// 高度按高分屏可用高留足余量（前端已按 screen.availHeight 钳过），
/// 这里只挡明显异常的值。
#[tauri::command]
fn resize_macos_panel(app: tauri::AppHandle, width: f64, height: f64) -> Result<(), String> {
    if !(48.0..=640.0).contains(&width) || !(40.0..=2400.0).contains(&height) {
        return Err(i18n::tr!(
            "macOS 面板尺寸超出允许范围",
            "The macOS panel size is out of the allowed range"
        ));
    }
    #[cfg(target_os = "macos")]
    {
        macos::resize_panel(&app, width, height)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, width, height);
        Err(i18n::tr!(
            "菜单栏面板尺寸切换仅用于 macOS",
            "Menu bar panel resizing is available on macOS only"
        ))
    }
}

/// macOS 菜单栏按用户选择显示 Agent 图标和官方额度；其它平台没有对应状态项，
/// 前端也不会调用。None 表示额度不可用，不能按 0% 处理。
/// 显示哪些 Agent 以后端保存的权威选择为准：设置窗口、菜单栏面板、桌面组件是
/// 各自独立的 WebView，任何窗口携带的旧列表都不能把已勾选的 Agent 抹掉；
/// 调用方只提供各 Agent 的额度值（按 id 对照，与顺序无关）。
#[tauri::command]
fn update_macos_status_items(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    agents: Vec<String>,
    remaining: Vec<Option<f64>>,
    stale: Vec<bool>,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if agents.len() != remaining.len() || agents.len() != stale.len() {
            return Err(i18n::tr!(
                "macOS 菜单栏状态项参数长度不一致",
                "The macOS menu bar status item arguments have different lengths"
            ));
        }
        // 主线程上的轮询：只读打开，不跑建表，也不和写入方抢锁。
        let saved = storage::open_database_read_only(&state.database_path)
            .and_then(|connection| {
                storage::get_app_setting(&connection, widget_snapshot::AGENT_FILTER_SETTING_KEY)
            })
            .unwrap_or_else(|error| {
                eprintln!("Metrik could not read its menu bar Agent selection ({error:#})");
                None
            });
        // 调用方的 agents/remaining/stale 是等长平行数组，先按 id 建值对照表，
        // 再按权威选择重排；权威选择里缺值的 Agent 按不可用显示 "--"。
        let mut values: std::collections::HashMap<&str, (Option<f64>, bool)> =
            std::collections::HashMap::new();
        for index in 0..agents.len() {
            values.insert(agents[index].as_str(), (remaining[index], stale[index]));
        }
        let (resolved, _) = widget_snapshot::resolve_agent_filter(saved.as_deref(), Some(&agents));
        let agents = resolved.unwrap_or_default();
        let remaining: Vec<Option<f64>> = agents
            .iter()
            .map(|id| values.get(id.as_str()).and_then(|value| value.0))
            .collect();
        let stale: Vec<bool> = agents
            .iter()
            .map(|id| values.get(id.as_str()).is_some_and(|value| value.1))
            .collect();
        macos::update_status_items(&app, &agents, &remaining, &stale)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, state, agents, remaining, stale);
        Err(i18n::tr!(
            "菜单栏用量状态项仅用于 macOS",
            "Menu bar usage status items are available on macOS only"
        ))
    }
}

/// 托盘（macOS 为菜单栏）菜单里随界面语言切换的固定文字项。Linux 的置顶项
/// 文字还取决于置顶状态，由 `LinuxTrayPinMenu` 单独维护。
#[cfg(desktop)]
#[derive(Clone, Copy, Debug)]
enum TrayLabel {
    #[cfg(target_os = "macos")]
    Toggle,
    #[cfg(target_os = "macos")]
    Expanded,
    #[cfg(target_os = "macos")]
    Settings,
    Quit,
}

#[cfg(desktop)]
fn tray_label(label: TrayLabel, lang: i18n::Lang) -> String {
    match label {
        #[cfg(target_os = "macos")]
        TrayLabel::Toggle => i18n::tr_in!(lang, "显示 / 隐藏", "Show / hide"),
        #[cfg(target_os = "macos")]
        TrayLabel::Expanded => i18n::tr_in!(lang, "主面板", "Main panel"),
        #[cfg(target_os = "macos")]
        TrayLabel::Settings => i18n::tr_in!(lang, "设置", "Settings"),
        TrayLabel::Quit => i18n::tr_in!(lang, "退出 Metrik", "Quit Metrik"),
    }
}

#[cfg(all(desktop, not(target_os = "macos")))]
#[derive(Default)]
struct SurfaceTrayMenu {
    compact: Mutex<Option<tauri::menu::CheckMenuItem<tauri::Wry>>>,
    strip: Mutex<Option<tauri::menu::CheckMenuItem<tauri::Wry>>>,
    expanded: Mutex<Option<tauri::menu::CheckMenuItem<tauri::Wry>>>,
}

#[cfg(all(desktop, not(target_os = "macos")))]
impl SurfaceTrayMenu {
    fn sync_checked(&self, state: SurfaceVisibilityPayload) {
        // 先克隆句柄并释放锁，再调用 Tauri UI 线程方法，避免与语言切换互锁。
        let compact = self.compact.lock().ok().and_then(|slot| slot.clone());
        let strip = self.strip.lock().ok().and_then(|slot| slot.clone());
        let expanded = self.expanded.lock().ok().and_then(|slot| slot.clone());
        if let Some(item) = compact {
            let _ = item.set_checked(state.compact);
        }
        if let Some(item) = strip {
            let _ = item.set_checked(state.strip);
        }
        if let Some(item) = expanded {
            let _ = item.set_checked(state.expanded);
        }
    }

    fn refresh_text(&self, lang: i18n::Lang) {
        let compact = self.compact.lock().ok().and_then(|slot| slot.clone());
        let strip = self.strip.lock().ok().and_then(|slot| slot.clone());
        let expanded = self.expanded.lock().ok().and_then(|slot| slot.clone());
        if let Some(item) = compact {
            let _ = item.set_text(i18n::tr_in!(lang, "桌面卡片", "Desktop card"));
        }
        if let Some(item) = strip {
            let _ = item.set_text(i18n::tr_in!(lang, "桌面胶囊", "Quota strip"));
        }
        if let Some(item) = expanded {
            let _ = item.set_text(i18n::tr_in!(lang, "主面板", "Main panel"));
        }
    }
}

/// 记下已创建的菜单项，语言切换时就地改文字，不重建菜单。
#[cfg(desktop)]
#[derive(Default)]
struct TrayMenuText {
    items: Mutex<Vec<(tauri::menu::MenuItem<tauri::Wry>, TrayLabel)>>,
}

#[cfg(desktop)]
impl TrayMenuText {
    fn item(
        &self,
        app: &tauri::AppHandle,
        id: &str,
        label: TrayLabel,
    ) -> tauri::Result<tauri::menu::MenuItem<tauri::Wry>> {
        let item = tauri::menu::MenuItem::with_id(
            app,
            id,
            tray_label(label, i18n::current()),
            true,
            None::<&str>,
        )?;
        if let Ok(mut items) = self.items.lock() {
            items.push((item.clone(), label));
        }
        Ok(item)
    }

    fn refresh(&self, lang: i18n::Lang) {
        if let Ok(items) = self.items.lock() {
            for (item, label) in items.iter() {
                let _ = item.set_text(tray_label(*label, lang));
            }
        }
    }
}

/// 当前的语言设置与生效语言。setup 在创建托盘之前写入。
struct UiLanguage(Mutex<i18n::LanguageState>);

fn language_state(setting: i18n::Setting) -> i18n::LanguageState {
    i18n::LanguageState {
        setting,
        language: i18n::resolve(setting, i18n::system_locale().as_deref()),
    }
}

fn read_language_setting(database_path: &Path) -> i18n::Setting {
    let stored = storage::open_database_read_only(database_path)
        .and_then(|connection| storage::get_app_setting(&connection, i18n::SETTING_KEY))
        .ok()
        .flatten();
    i18n::Setting::parse(stored.as_deref())
}

/// 每个窗口首帧渲染前读取一次。setup 尚未写入时（理论上的竞态）按系统语言回答。
#[tauri::command]
fn ui_language(app: tauri::AppHandle) -> i18n::LanguageState {
    app.try_state::<UiLanguage>()
        .and_then(|state| state.0.lock().ok().map(|value| *value))
        .unwrap_or_else(|| language_state(i18n::Setting::Auto))
}

/// 保存语言设置并立即生效：后端文字、托盘菜单，以及经事件通知的所有窗口。
#[tauri::command]
async fn set_ui_language(
    setting: String,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<i18n::LanguageState, String> {
    use tauri::Emitter;

    let setting = match setting.as_str() {
        "auto" | "zh" | "en" => i18n::Setting::parse(Some(&setting)),
        _ => return Err(format!("unsupported language setting: {setting}")),
    };
    let path = state.database_path.clone();
    run_blocking(move || {
        storage::set_app_setting(
            &storage::open_database(&path)?,
            i18n::SETTING_KEY,
            setting.as_str(),
        )
    })
    .await?;

    let next = language_state(setting);
    i18n::set_current(next.language);
    if let Some(current) = app.try_state::<UiLanguage>() {
        if let Ok(mut value) = current.0.lock() {
            *value = next;
        }
    }
    #[cfg(desktop)]
    app.state::<TrayMenuText>().refresh(next.language);
    #[cfg(all(desktop, not(target_os = "macos")))]
    app.state::<SurfaceTrayMenu>().refresh_text(next.language);
    #[cfg(target_os = "linux")]
    app.state::<LinuxTrayPinMenu>().refresh_text(next.language);
    let _ = app.emit(i18n::CHANGED_EVENT, next);
    Ok(next)
}

#[cfg(target_os = "linux")]
const TRAY_SET_PINNED: &str = "tray://set-pinned";

#[cfg(all(desktop, not(target_os = "macos")))]
fn setup_tray(app: &mut tauri::App) -> tauri::Result<()> {
    #[cfg(target_os = "linux")]
    use tauri::menu::MenuItem;
    use tauri::menu::{CheckMenuItem, Menu, PredefinedMenuItem};
    use tauri::tray::TrayIconBuilder;
    #[cfg(windows)]
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};
    #[cfg(target_os = "linux")]
    use tauri::Emitter;

    let lang = i18n::current();
    let text = app.state::<TrayMenuText>();
    let surface_compact = CheckMenuItem::with_id(
        app,
        "surface-compact",
        i18n::tr_in!(lang, "桌面卡片", "Desktop card"),
        true,
        cfg!(target_os = "linux"),
        None::<&str>,
    )?;
    let surface_strip = CheckMenuItem::with_id(
        app,
        "surface-strip",
        i18n::tr_in!(lang, "桌面胶囊", "Quota strip"),
        true,
        false,
        None::<&str>,
    )?;
    let surface_expanded = CheckMenuItem::with_id(
        app,
        "surface-expanded",
        i18n::tr_in!(lang, "主面板", "Main panel"),
        true,
        false,
        None::<&str>,
    )?;
    #[cfg(target_os = "linux")]
    let pinned = MenuItem::with_id(
        app,
        "pinned",
        linux_pin_label(lang, false),
        true,
        None::<&str>,
    )?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit = text.item(app.handle(), "quit", TrayLabel::Quit)?;
    #[cfg(target_os = "linux")]
    let menu = Menu::with_items(
        app,
        &[
            &surface_compact,
            &surface_strip,
            &surface_expanded,
            &pinned,
            &separator,
            &quit,
        ],
    )?;
    #[cfg(not(target_os = "linux"))]
    let menu = Menu::with_items(
        app,
        &[
            &surface_compact,
            &surface_strip,
            &surface_expanded,
            &separator,
            &quit,
        ],
    )?;

    let surface_menu = app.state::<SurfaceTrayMenu>();
    if let Ok(mut slot) = surface_menu.compact.lock() {
        *slot = Some(surface_compact.clone());
    }
    if let Ok(mut slot) = surface_menu.strip.lock() {
        *slot = Some(surface_strip.clone());
    }
    if let Ok(mut slot) = surface_menu.expanded.lock() {
        *slot = Some(surface_expanded.clone());
    }

    #[cfg(target_os = "linux")]
    if let Ok(mut item) = app.state::<LinuxTrayPinMenu>().item.lock() {
        *item = Some(pinned.clone());
    }

    let mut tray = TrayIconBuilder::with_id("main")
        .tooltip("Metrik")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "surface-compact" => {
                let handle = app.clone();
                #[cfg(windows)]
                let Some(admission_guard) = app
                    .try_state::<WindowsSurfaceAdmission>()
                    .and_then(|gate| gate.0.try_enter())
                else {
                    return;
                };
                tauri::async_runtime::spawn_blocking(move || {
                    #[cfg(windows)]
                    let _admission_guard = admission_guard;
                    let _ = toggle_surface_from_tray(&handle, "compact");
                });
            }
            "surface-strip" => {
                let handle = app.clone();
                #[cfg(windows)]
                let Some(admission_guard) = app
                    .try_state::<WindowsSurfaceAdmission>()
                    .and_then(|gate| gate.0.try_enter())
                else {
                    return;
                };
                tauri::async_runtime::spawn_blocking(move || {
                    #[cfg(windows)]
                    let _admission_guard = admission_guard;
                    let _ = toggle_surface_from_tray(&handle, "strip");
                });
            }
            "surface-expanded" => {
                let handle = app.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    let _ = toggle_surface_from_tray(&handle, "expanded");
                });
            }
            #[cfg(target_os = "linux")]
            "pinned" => {
                let state = app.state::<LinuxTrayPinMenu>();
                let next = !state.pinned.fetch_xor(true, Ordering::AcqRel);
                state.refresh_text(i18n::current());
                let _ = app.emit(TRAY_SET_PINNED, next);
            }
            "quit" => {
                #[cfg(windows)]
                {
                    let handle = app.clone();
                    tauri::async_runtime::spawn_blocking(move || {
                        if let Err(error) =
                            flush_windows_surface_preferences_blocking(&handle, true)
                        {
                            eprintln!(
                                "Metrik could not persist floating surface preferences before quit ({error})"
                            );
                        }
                        handle.exit(0);
                    });
                }
                #[cfg(not(windows))]
                app.exit(0);
            }
            _ => {}
        });
    #[cfg(windows)]
    {
        tray = tray.on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let handle = tray.app_handle().clone();
                tauri::async_runtime::spawn_blocking(move || {
                    let _ = set_surface_visible_inner(&handle, "expanded", true, None);
                });
            }
        });
    }
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // 前端窗口形态必须使用编译期真实平台，不能依赖 WebView user-agent。
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_notification::init());

    #[cfg(target_os = "macos")]
    let builder = builder.plugin(tauri_nspanel::init());

    #[cfg(windows)]
    let windows_surface_slot = Arc::new(Mutex::new(
        surface_prefs::SurfaceRuntimeSlot::new_pre_setup(),
    ));
    #[cfg(windows)]
    let windows_surface_slot_for_si = windows_surface_slot.clone();

    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(
        move |app, _args, _cwd| {
            // macOS 上小插件是菜单栏面板：第二个实例把面板弹回图标下方，而不是显示一个游离窗口。
            #[cfg(target_os = "macos")]
            macos::show_panel(app);

            #[cfg(windows)]
            {
                let handle = app.clone();
                let slot_arc = windows_surface_slot_for_si.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    let create_lock = handle.try_state::<SurfaceCreateLock>();
                    let _guard = create_lock.as_ref().and_then(|lock| lock.0.lock().ok());
                    for label in ["main", "strip", "expanded"] {
                        if let Some(window) = handle.get_webview_window(label) {
                            if window.is_visible().unwrap_or(false) {
                                let _ = window.unminimize();
                                let _ = window.set_focus();
                                return;
                            }
                        }
                    }
                    let open_expanded = slot_arc
                        .lock()
                        .ok()
                        .map(|mut slot| slot.on_duplicate_launch_no_visible_window())
                        .unwrap_or(false);
                    if open_expanded {
                        let _ = set_surface_visible_inner_locked(&handle, "expanded", true, None);
                    }
                });
            }

            #[cfg(target_os = "linux")]
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
        },
    ));

    // 开机启动由用户在设置页 opt-in；这里只注册能力，不默认启用。
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_autostart::init(
        tauri_plugin_autostart::MacosLauncher::LaunchAgent,
        None,
    ));

    // 更新检查可由用户手动触发，也可按设置自动触发；不自动下载、不静默安装。
    // 更新包用项目自己的 minisign 密钥签名，防止分发链路被掉包。
    #[cfg(desktop)]
    let builder = builder
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init());

    // 设置页“关于”里的仓库/邮箱链接用系统浏览器、邮件客户端打开。
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_opener::init());

    builder
        .setup(move |app| {
            let database_path = match (
                app.path().app_data_dir(),
                app.path().app_local_data_dir(),
            ) {
                (Ok(legacy_app_data), Ok(local_app_data)) => {
                    let local_database = local_app_data.join(DATABASE_FILE_NAME);
                    resolve_database_path(
                        &legacy_app_data.join(DATABASE_FILE_NAME),
                        &local_database,
                    )
                    .unwrap_or_else(|error| {
                        eprintln!(
                            "Metrik could not prepare its local ledger ({error:#}); using a session ledger instead"
                        );
                        emergency_database_path()
                    })
                }
                (legacy_result, local_result) => {
                    let legacy_error = legacy_result.err().map(|error| error.to_string());
                    let local_error = local_result.err().map(|error| error.to_string());
                    eprintln!(
                        "Metrik could not resolve its application data directories (legacy: {legacy_error:?}, local: {local_error:?}); using a session ledger instead"
                    );
                    emergency_database_path()
                }
            };
            // 语言要在任何窗口加载、托盘与通知构建之前确定，所以数据库路径先解析。
            let ui_language = language_state(read_language_setting(&database_path));
            i18n::set_current(ui_language.language);
            app.manage(UiLanguage(Mutex::new(ui_language)));
            #[cfg(desktop)]
            app.manage(TrayMenuText::default());
            #[cfg(desktop)]
            app.manage(PendingPanelNav::default());
            #[cfg(all(desktop, not(target_os = "macos")))]
            {
                app.manage(SurfaceTrayMenu::default());
                app.manage(SurfaceCreateLock::default());
            }
            #[cfg(target_os = "linux")]
            app.manage(RequestedSurfaceVisibility::default());

            // macOS 是一个菜单栏应用：面板 + 独立完整视图窗口 + template 图标，
            // 与 Windows 的"单窗口变形 + 自绘按钮"完全分开。
            #[cfg(target_os = "macos")]
            macos::setup(app)?;

            #[cfg(target_os = "linux")]
            app.manage(LinuxTrayPinMenu::default());

            #[cfg(target_os = "linux")]
            restore_linux_startup_position(app.app_handle());

            #[cfg(target_os = "linux")]
            setup_tray(app)?;

            #[cfg(target_os = "macos")]
            match engine::build_cached_snapshot(&database_path, "today") {
                Ok(snapshot) => {
                    // 冷启动时前端 localStorage 尚未挂载，只能使用上一次前端快照请求
                    // 同步进 app_setting 的选择。旧版本没有该设置时保留磁盘上的现有
                    // WidgetKit 快照，避免升级启动瞬间擅自变成全量 Agent。
                    let saved_agents = storage::open_database_read_only(&database_path)
                        .ok()
                        .and_then(|connection| {
                            storage::get_app_setting(
                                &connection,
                                widget_snapshot::AGENT_FILTER_SETTING_KEY,
                            )
                            .ok()
                            .flatten()
                        })
                        .and_then(|encoded| serde_json::from_str::<Vec<String>>(&encoded).ok())
                        .map(|agents| widget_snapshot::normalize_agent_filter(&agents))
                        .filter(|agents| !agents.is_empty());
                    if let Some(agents) = saved_agents {
                        if let Err(error) = widget_snapshot::persist(&snapshot, Some(&agents)) {
                            eprintln!("Metrik could not seed its WidgetKit snapshot ({error:#})");
                        }
                        // 每次启动 reload 一次：升级安装后让小组件立刻用新快照和新
                        // extension 重建时间线。每进程一次，不影响刷新配额。
                        widget_snapshot::reload_timelines();
                    }
                }
                Err(error) => {
                    eprintln!("Metrik could not read a cached WidgetKit snapshot ({error:#})");
                }
            }
            // 旧版本写坏的 statusLine 只有用户手动关一次开关才会重写，而界面显示
            // 的是「已安装」，没人会想到去切。启动时静默补一次，坏在旧版本上的人
            // 升级即恢复。不属于 Metrik 的 statusLine 不会被碰。
            match claude_hook::ClaudeHook::detected().repair() {
                Ok(true) => eprintln!("Metrik repaired a stale Claude Code statusLine hook"),
                Ok(false) => {}
                Err(error) => eprintln!(
                    "Metrik could not check the Claude Code statusLine hook ({error:#})"
                ),
            }
            match antigravity_hook::AntigravityHook::detected().repair() {
                Ok(true) => eprintln!("Metrik repaired a stale Antigravity CLI statusLine hook"),
                Ok(false) => {}
                Err(error) => eprintln!(
                    "Metrik could not check the Antigravity CLI statusLine hook ({error:#})"
                ),
            }
            // Windows 从旧安装位置（如早期 MSI）热升级迁入 NSIS 用户目录后，若用户原本已开启开机自启，
            // 同步将注册表自启项更新到当前可执行文件路径；开发调试构建不改写用户注册表。
            #[cfg(all(windows, not(debug_assertions)))]
            {
                use tauri_plugin_autostart::ManagerExt;
                if app.autolaunch().is_enabled().unwrap_or(false) {
                    if let Err(error) = app.autolaunch().enable() {
                        eprintln!("Metrik could not refresh its Windows autostart path ({error})");
                    }
                }
            }
            // Antigravity 的项目归属在 URI 校验落定前只被开发构建写过，回填只填
            // 空值，脏标签无法靠解析器升级改写。启动时静默清一次，下一轮扫描按
            // 新校验重新归属；app_setting 保证每本账本最多执行一次。
            match storage::open_database(&database_path).and_then(|mut connection| {
                let _ = sync::device_identity(&connection);
                storage::repair_antigravity_project_attribution(&mut connection)
            }) {
                Ok(true) => eprintln!("Metrik cleared Antigravity project labels for reattribution"),
                Ok(false) => {}
                Err(error) => eprintln!(
                    "Metrik could not repair Antigravity project attribution ({error:#})"
                ),
            }

            let response_speed = Arc::new(response_speed::Collector::new(database_path.clone()));
            if response_speed.restore().is_err() {
                eprintln!("Metrik could not start its optional response-speed collector");
            }
            app.manage(AppState {
                database_path: database_path.clone(),
                scan_gate: Arc::new(Mutex::new(())),
                quota_gate: Arc::new(Mutex::new(())),
                quota_cache: Arc::new(Mutex::new(HashMap::new())),
                response_speed,
                #[cfg(target_os = "linux")]
                pinned_hover_monitors: Mutex::new(HashMap::new()),
            });
            #[cfg(windows)]
            {
                let stored_surfaces = surface_prefs::read_stored(&database_path);
                app.manage(SurfacePersistLock::default());
                app.manage(WindowsSurfaceAdmission::default());
                app.manage(WindowsSurfaceState(windows_surface_slot.clone()));
                if let Ok(mut slot) = windows_surface_slot.lock() {
                    slot.install_ready(surface_prefs::SurfaceStateMachine::new(stored_surfaces));
                }
            }
            #[cfg(windows)]
            {
                app.manage(strip_detail::StripDetailState::default());
                strip_detail::setup(app)?;
                setup_tray(app)?;

                // The compact webview can invoke startup commands as soon as it loads.
                let config = app
                    .config()
                    .app
                    .windows
                    .iter()
                    .find(|window| window.label == "main")
                    .context("missing Windows compact window configuration")?;
                let window = tauri::WebviewWindowBuilder::from_config(app, config)?.build()?;
                if let Ok(hwnd) = window.hwnd() {
                    disable_system_corner_rounding(hwnd.0 as isize);
                }
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // 关闭时收进托盘常驻，退出走托盘菜单。
            // macOS 的主面板是独立窗口，红灯就该真的关掉它（关掉后 App 退回菜单栏）。
            #[cfg(desktop)]
            match event {
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    let label = window.label();
                    #[cfg(target_os = "macos")]
                    let keep_in_tray = label != "expanded" && label != "strip-detail";
                    #[cfg(not(target_os = "macos"))]
                    let keep_in_tray = label != "strip-detail";
                    if keep_in_tray {
                        api.prevent_close();
                        #[cfg(windows)]
                        if label == "main" || label == "strip" {
                            strip_detail::hide_internal(window.app_handle());
                        }
                        let _ = window.hide();
                        #[cfg(not(target_os = "macos"))]
                        {
                            let surface_key = match label {
                                "strip" => "strip",
                                "expanded" => "expanded",
                                _ => "compact",
                            };
                            #[cfg(windows)]
                            if let Some(state) =
                                window.app_handle().try_state::<WindowsSurfaceState>()
                            {
                                if let Ok(mut slot) = state.0.lock() {
                                    if let Some(machine) = slot.as_ready_mut() {
                                        machine.record_runtime_close(surface_key);
                                    }
                                }
                            }
                            #[cfg(target_os = "linux")]
                            set_requested_visibility(window.app_handle(), surface_key, false);
                            sync_surface_visibility(window.app_handle());
                        }
                    }
                }
                #[cfg(not(target_os = "macos"))]
                tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Focused(_) => {
                    if matches!(window.label(), "main" | "strip" | "expanded") {
                        sync_surface_visibility(window.app_handle());
                    }
                }
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            usage_snapshot,
            response_speed_status,
            set_response_speed_collection,
            quota_snapshot,
            quota_alert_settings,
            set_quota_alerts,
            codex_reset_credits,
            usage_report,
            usage_sessions,
            usage_projects,
            project_rules,
            set_project_rules,
            export_csv,
            rebuild_local_ledger,
            sync_settings,
            configure_sync,
            remove_sync_device,
            claude_hook_status,
            set_claude_hook,
            antigravity_hook_status,
            set_antigravity_hook,
            refresh_antigravity_cli_quota,
            claude_oauth_status,
            set_claude_oauth,
            cursor_usage_status,
            set_cursor_usage,
            grokbot_quota_status,
            set_grokbot_quota,
            qoder_cookie_status,
            configure_qoder_cookie,
            deepseek_key_status,
            configure_deepseek_key,
            set_taskbar_button,
            set_window_bounds,
            set_tray_quota_icon,
            #[cfg(target_os = "linux")]
            linux_supports_global_window_coordinates,
            #[cfg(target_os = "linux")]
            configure_pinned_hover,
            #[cfg(target_os = "linux")]
            sync_linux_tray_pinned,
            #[cfg(target_os = "linux")]
            persist_linux_startup_position,
            set_native_theme,
            ui_language,
            set_ui_language,
            open_expanded_window,
            take_pending_panel_nav,
            set_surface_visible,
            restore_floating_surfaces,
            reveal_floating_surface,
            flush_surface_preferences,
            reopen_surface_preference_admission,
            is_surface_visibility_requested,
            get_surface_visibility,
            notify_surface_visibility,
            set_macos_desktop_widget_visible,
            resize_macos_panel,
            set_macos_agent_selection,
            get_macos_agent_selection,
            update_macos_status_items,
            #[cfg(windows)]
            strip_detail::get_strip_detail_state,
            #[cfg(windows)]
            strip_detail::warm_strip_detail,
            #[cfg(windows)]
            strip_detail::request_strip_detail,
            #[cfg(windows)]
            strip_detail::present_strip_detail,
            #[cfg(windows)]
            strip_detail::hide_strip_detail
        ])
        .run(tauri::generate_context!())
        .expect("error while running Metrik");
}

pub fn run_statusline() {
    claude_hook::run_statusline();
}

pub fn run_antigravity_hook() {
    // 状态栏文字给人读；命令行入口不走桌面 setup，按同一规则先定语言。
    init_cli_language();
    antigravity_hook::run_hook();
}

/// 命令行入口的界面语言：账本里保存的设置，没有则跟随系统语言。
fn init_cli_language() {
    let setting = cli::default_ledger_path()
        .map(|path| read_language_setting(&path))
        .unwrap_or(i18n::Setting::Auto);
    i18n::set_current(language_state(setting).language);
}

/// `metrik --quota-json [database-path]`：只读导出已落库的官方额度快照。
/// 语义与契约见 `cli` 模块文档；失败走 stderr + 非 0 退出码。
pub fn run_quota_json(database_path: Option<&Path>) -> Result<()> {
    cli::run_quota_json(database_path)
}

#[cfg(target_os = "macos")]
pub fn publish_widget_snapshot_from_database(database_path: &Path) -> Result<PathBuf> {
    // 走真正的扫描路径而非只读缓存：这样即便前端面板不可见（用户只看菜单栏/
    // 桌面组件），被外部定时器周期性起一次的本 helper 也能发现新产生的日志
    // 并刷新 WidgetKit snapshot。force=false 避免在旁路进程里触发配额 API 限流。
    let quota_cache: SharedQuotaCache = Arc::new(quota::QuotaCache::default());
    let agent_filter = refresh_widget_agents(database_path, None, false);
    let selection = collection_selection(agent_filter.as_deref(), None);
    let snapshot = engine::build_snapshot(database_path, "today", &quota_cache, false, &selection)?;
    widget_snapshot::persist(&snapshot, agent_filter.as_deref())
}

#[cfg(not(target_os = "macos"))]
pub fn publish_widget_snapshot_from_database(_database_path: &Path) -> Result<PathBuf> {
    anyhow::bail!("WidgetKit snapshots are only available on macOS")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn qoder_verification_message_follows_the_requested_language() {
        use i18n::Lang;
        let now = 1_000_000_000_000;
        let mut sample = domain::QuotaSample {
            adapter_id: "qoder",
            window_key: "credits".into(),
            remaining_percent: 61.6,
            resets_at_ms: Some(now + 5 * 60 * 60_000),
            collected_at_ms: now,
            source_label: "test".into(),
            quality: "official_live",
        };
        assert_eq!(
            qoder_verified_message(Lang::Zh, &sample, now),
            "已保存并验证成功：Credits 剩余 62%，约 5 小时后重置。"
        );
        assert_eq!(
            qoder_verified_message(Lang::En, &sample, now),
            "Saved and verified: 62% of credits left, resets in about 5 hours."
        );
        sample.resets_at_ms = Some(now + 50 * 60_000);
        assert_eq!(
            qoder_verified_message(Lang::En, &sample, now),
            "Saved and verified: 62% of credits left, resets in about 1 hour."
        );
        sample.resets_at_ms = None;
        assert_eq!(
            qoder_verified_message(Lang::Zh, &sample, now),
            "已保存并验证成功：Credits 剩余 62%。"
        );
    }

    #[test]
    fn qoder_cookie_view_serializes_the_error_flag() {
        let view = QoderCookieView {
            configured: true,
            source: Some("file"),
            message: Some("已保存，但验证失败：HTTP 401".into()),
            message_is_error: true,
        };
        let value = serde_json::to_value(&view).unwrap();
        assert_eq!(value["messageIsError"], true);
        assert_eq!(value["message"], "已保存，但验证失败：HTTP 401");
        let cleared = QoderCookieView {
            configured: false,
            source: None,
            message: None,
            message_is_error: false,
        };
        assert_eq!(
            serde_json::to_value(&cleared).unwrap()["messageIsError"],
            false
        );
    }

    #[test]
    fn tray_labels_follow_the_requested_language() {
        use i18n::Lang;
        assert_eq!(tray_label(TrayLabel::Quit, Lang::Zh), "退出 Metrik");
        assert_eq!(tray_label(TrayLabel::Quit, Lang::En), "Quit Metrik");
        #[cfg(target_os = "macos")]
        {
            assert_eq!(tray_label(TrayLabel::Toggle, Lang::Zh), "显示 / 隐藏");
            assert_eq!(tray_label(TrayLabel::Expanded, Lang::Zh), "主面板");
            assert_eq!(tray_label(TrayLabel::Toggle, Lang::En), "Show / hide");
            assert_eq!(tray_label(TrayLabel::Expanded, Lang::En), "Main panel");
            assert_eq!(tray_label(TrayLabel::Settings, Lang::Zh), "设置");
            assert_eq!(tray_label(TrayLabel::Settings, Lang::En), "Settings");
        }
        #[cfg(target_os = "linux")]
        {
            assert_eq!(linux_pin_label(Lang::Zh, false), "置顶");
            assert_eq!(linux_pin_label(Lang::Zh, true), "取消置顶");
            assert_eq!(linux_pin_label(Lang::En, false), "Pin");
            assert_eq!(linux_pin_label(Lang::En, true), "Unpin");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_global_coordinates_are_enabled_only_for_x11_sessions() {
        assert!(linux_session_supports_global_window_coordinates(
            "x11", false, true
        ));
        assert!(linux_session_supports_global_window_coordinates(
            "", false, true
        ));
        assert!(!linux_session_supports_global_window_coordinates(
            "wayland", true, true
        ));
        assert!(!linux_session_supports_global_window_coordinates(
            "", true, true
        ));
    }

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let sequence = MIGRATION_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("metrik-{label}-{}-{sequence}", std::process::id()));
            fs::create_dir_all(&path).expect("create test directory");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn migrates_database_and_sidecars_without_removing_legacy_files() {
        let test = TestDirectory::new("database-migration");
        let legacy = test.path().join("roaming").join(DATABASE_FILE_NAME);
        let local = test.path().join("local").join(DATABASE_FILE_NAME);
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, b"legacy database").unwrap();
        for (suffix, contents) in [
            ("-wal", b"legacy wal".as_slice()),
            ("-shm", b"legacy shm".as_slice()),
            ("-journal", b"legacy journal".as_slice()),
        ] {
            fs::write(sqlite_sidecar_path(&legacy, suffix), contents).unwrap();
        }

        migrate_legacy_database(&legacy, &local).unwrap();

        assert_eq!(fs::read(&local).unwrap(), b"legacy database");
        assert_eq!(
            fs::read(sqlite_sidecar_path(&local, "-wal")).unwrap(),
            b"legacy wal"
        );
        assert_eq!(
            fs::read(sqlite_sidecar_path(&local, "-shm")).unwrap(),
            b"legacy shm"
        );
        assert_eq!(
            fs::read(sqlite_sidecar_path(&local, "-journal")).unwrap(),
            b"legacy journal"
        );
        assert_eq!(fs::read(&legacy).unwrap(), b"legacy database");
        assert!(sqlite_sidecar_path(&legacy, "-wal").exists());
        assert!(sqlite_sidecar_path(&legacy, "-shm").exists());
        assert!(sqlite_sidecar_path(&legacy, "-journal").exists());
    }

    #[test]
    fn existing_local_database_is_never_overwritten() {
        let test = TestDirectory::new("database-migration-existing-local");
        let legacy = test.path().join("roaming").join(DATABASE_FILE_NAME);
        let local = test.path().join("local").join(DATABASE_FILE_NAME);
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        fs::write(&legacy, b"legacy database").unwrap();
        fs::write(sqlite_sidecar_path(&legacy, "-wal"), b"legacy wal").unwrap();
        fs::write(&local, b"newer local database").unwrap();
        fs::write(sqlite_sidecar_path(&local, "-wal"), b"newer local wal").unwrap();

        migrate_legacy_database(&legacy, &local).unwrap();

        assert_eq!(fs::read(&local).unwrap(), b"newer local database");
        assert_eq!(
            fs::read(sqlite_sidecar_path(&local, "-wal")).unwrap(),
            b"newer local wal"
        );
    }

    #[test]
    fn conflicting_local_sidecar_is_not_overwritten_or_partially_installed() {
        let test = TestDirectory::new("database-migration-sidecar-conflict");
        let legacy = test.path().join("roaming").join(DATABASE_FILE_NAME);
        let local = test.path().join("local").join(DATABASE_FILE_NAME);
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        fs::write(&legacy, b"legacy database").unwrap();
        fs::write(sqlite_sidecar_path(&local, "-wal"), b"local wal").unwrap();

        let error = migrate_legacy_database(&legacy, &local).unwrap_err();

        assert!(error.to_string().contains("refusing to overwrite"));
        assert!(!local.exists());
        assert_eq!(
            fs::read(sqlite_sidecar_path(&local, "-wal")).unwrap(),
            b"local wal"
        );
    }

    #[test]
    fn migration_sidecar_copy_failure_uses_recovery_database() {
        let test = TestDirectory::new("database-migration-copy-fallback");
        let legacy = test.path().join("roaming").join(DATABASE_FILE_NAME);
        let local = test.path().join("local").join(DATABASE_FILE_NAME);
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, b"legacy database").unwrap();
        let unreadable_sidecar = sqlite_sidecar_path(&legacy, "-wal");
        fs::create_dir(&unreadable_sidecar).unwrap();

        let resolved = resolve_database_path(&legacy, &local).unwrap();

        assert_eq!(resolved, recovery_database_path(&local, 1).unwrap());
        assert!(resolved.exists());
        assert_eq!(fs::read(&legacy).unwrap(), b"legacy database");
        assert!(unreadable_sidecar.is_dir());
        assert!(!local.exists());
    }

    #[test]
    fn migration_conflict_uses_recovery_without_consuming_local_orphan() {
        let test = TestDirectory::new("database-migration-conflict-fallback");
        let legacy = test.path().join("roaming").join(DATABASE_FILE_NAME);
        let local = test.path().join("local").join(DATABASE_FILE_NAME);
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        fs::write(&legacy, b"legacy database").unwrap();
        let orphan = sqlite_sidecar_path(&local, "-wal");
        fs::write(&orphan, b"orphan local wal").unwrap();

        let resolved = resolve_database_path(&legacy, &local).unwrap();

        assert_eq!(resolved, recovery_database_path(&local, 1).unwrap());
        assert!(resolved.exists());
        assert!(!local.exists());
        assert_eq!(fs::read(orphan).unwrap(), b"orphan local wal");
        assert_eq!(fs::read(legacy).unwrap(), b"legacy database");
    }

    #[test]
    fn recovery_selection_skips_candidate_with_orphan_sidecar() {
        let test = TestDirectory::new("database-recovery-sidecar-conflict");
        let legacy = test.path().join("roaming").join(DATABASE_FILE_NAME);
        let local = test.path().join("local").join(DATABASE_FILE_NAME);
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        fs::write(&legacy, b"legacy database").unwrap();
        fs::write(sqlite_sidecar_path(&local, "-wal"), b"local orphan").unwrap();
        let first_recovery = recovery_database_path(&local, 1).unwrap();
        let first_orphan = sqlite_sidecar_path(&first_recovery, "-journal");
        fs::write(&first_orphan, b"recovery orphan").unwrap();

        let resolved = resolve_database_path(&legacy, &local).unwrap();

        assert_eq!(resolved, recovery_database_path(&local, 2).unwrap());
        assert!(resolved.exists());
        assert!(!first_recovery.exists());
        assert_eq!(fs::read(first_orphan).unwrap(), b"recovery orphan");
    }

    #[test]
    fn existing_recovery_database_is_reused_after_migration_conflict() {
        let test = TestDirectory::new("database-recovery-reuse");
        let legacy = test.path().join("roaming").join(DATABASE_FILE_NAME);
        let local = test.path().join("local").join(DATABASE_FILE_NAME);
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        fs::write(&legacy, b"legacy database").unwrap();
        fs::write(sqlite_sidecar_path(&local, "-wal"), b"local orphan").unwrap();
        let recovery = recovery_database_path(&local, 1).unwrap();
        fs::write(&recovery, b"existing recovery").unwrap();
        fs::write(sqlite_sidecar_path(&recovery, "-wal"), b"recovery wal").unwrap();

        let resolved = resolve_database_path(&legacy, &local).unwrap();

        assert_eq!(resolved, recovery);
        assert_eq!(fs::read(&resolved).unwrap(), b"existing recovery");
        assert_eq!(
            fs::read(sqlite_sidecar_path(&resolved, "-wal")).unwrap(),
            b"recovery wal"
        );
    }

    #[test]
    fn migrated_wal_database_retains_uncheckpointed_rows() {
        let test = TestDirectory::new("wal-database-migration");
        let legacy = test.path().join("roaming").join(DATABASE_FILE_NAME);
        let local = test.path().join("local").join(DATABASE_FILE_NAME);
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();

        let source = Connection::open(&legacy).unwrap();
        source.pragma_update(None, "journal_mode", "WAL").unwrap();
        source.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        source
            .execute_batch(
                "CREATE TABLE sample (value TEXT NOT NULL);\
                 INSERT INTO sample (value) VALUES ('from wal');",
            )
            .unwrap();
        assert!(sqlite_sidecar_path(&legacy, "-wal").exists());

        migrate_legacy_database(&legacy, &local).unwrap();

        let migrated = Connection::open(&local).unwrap();
        let value: String = migrated
            .query_row("SELECT value FROM sample", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, "from wal");
        drop(migrated);
        drop(source);
        assert!(legacy.exists());
    }

    #[test]
    fn missing_legacy_database_is_a_noop() {
        let test = TestDirectory::new("database-migration-no-source");
        let legacy = test.path().join("roaming").join(DATABASE_FILE_NAME);
        let local = test.path().join("local").join(DATABASE_FILE_NAME);

        migrate_legacy_database(&legacy, &local).unwrap();

        assert!(!local.exists());
    }

    #[test]
    fn tray_quota_icon_payloads_are_validated_before_use() {
        let badge = TrayQuotaIcon {
            rgba: vec![10; 32 * 32 * 4],
            width: 32,
            height: 32,
        };
        assert_eq!(validate_tray_quota_icon(&badge), Ok(()));

        let truncated = TrayQuotaIcon {
            rgba: vec![10; 100],
            width: 32,
            height: 32,
        };
        assert!(validate_tray_quota_icon(&truncated)
            .unwrap_err()
            .contains("长度不匹配"));

        let oversize = TrayQuotaIcon {
            rgba: vec![0; (TRAY_ICON_MAX_EDGE as usize + 1) * 4],
            width: TRAY_ICON_MAX_EDGE + 1,
            height: 1,
        };
        assert!(validate_tray_quota_icon(&oversize)
            .unwrap_err()
            .contains("尺寸超出范围"));

        let empty = TrayQuotaIcon {
            rgba: Vec::new(),
            width: 0,
            height: 0,
        };
        assert!(validate_tray_quota_icon(&empty).is_err());
    }
}
#[test]
fn emergency_database_paths_are_unique_and_stay_in_the_temp_directory() {
    let first = emergency_database_path();
    let second = emergency_database_path();

    assert_eq!(first.parent(), Some(std::env::temp_dir().as_path()));
    assert_eq!(second.parent(), Some(std::env::temp_dir().as_path()));
    assert_ne!(first, second);
    assert_eq!(
        first.extension().and_then(|value| value.to_str()),
        Some("sqlite3")
    );
}
