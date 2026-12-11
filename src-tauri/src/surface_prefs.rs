#![cfg_attr(not(windows), allow(dead_code))]
//! Windows 悬浮窗口（卡片 / 胶囊条）的启动偏好状态机与 SQLite 持久化。
//!
//! 后端 SQLite `app_setting` 是 Windows 悬浮形态选择的唯一权威来源：
//! - 只有显式用户操作（托盘菜单勾选、设置页开关、点击卡片关闭按钮）会同步写入 SQLite；
//! - 外部 `WM_CLOSE`（`CloseRequested`，例如安装程序关闭窗口、`taskkill`、误按 `Alt+F4`）
//!   只隐藏当前会话窗口，绝不覆盖持久化偏好；
//! - 首次升级从旧版前端 `localStorage` 迁移一次并落盘；之后支持包括纯托盘（`false/false`）
//!   在内的全部四种组合。

use crate::storage;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};

pub const SETTING_KEY: &str = "windows_floating_surfaces";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FloatingSurfacePrefs {
    pub compact: bool,
    pub strip: bool,
}

impl Default for FloatingSurfacePrefs {
    fn default() -> Self {
        Self {
            compact: true,
            strip: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoredFloatingSurfaces {
    Present(FloatingSurfacePrefs),
    Missing,
    /// 数据库读取正常，但行内 JSON 损坏（确认不存在可读的旧偏好，显式切换后可安全覆盖）。
    Malformed,
    /// 元数据/打开/查询失败（磁盘上可能仍有合法旧偏好，绝不可在读恢复前用回退值覆盖）。
    ReadError,
}

/// 从 SQLite `app_setting` 读取已持久化的悬浮窗口偏好。
/// 区分“确实不存在（Missing）”、“行损坏（Malformed）”与“临时读取失败（ReadError）”，
/// 避免暂时读失败时误用旧 `localStorage` 或默认值覆盖用户真实配置。
pub fn read_stored(database_path: &Path) -> StoredFloatingSurfaces {
    match crate::local_file::metadata(database_path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return StoredFloatingSurfaces::ReadError,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return StoredFloatingSurfaces::Missing;
        }
        Err(_) => return StoredFloatingSurfaces::ReadError,
    }
    let connection = match storage::open_database_read_only(database_path) {
        Ok(connection) => connection,
        Err(_) => return StoredFloatingSurfaces::ReadError,
    };
    match storage::get_app_setting(&connection, SETTING_KEY) {
        Ok(Some(raw)) => match serde_json::from_str::<FloatingSurfacePrefs>(&raw) {
            Ok(prefs) => StoredFloatingSurfaces::Present(prefs),
            Err(_) => StoredFloatingSurfaces::Malformed,
        },
        Ok(None) => StoredFloatingSurfaces::Missing,
        Err(_) => StoredFloatingSurfaces::ReadError,
    }
}

/// 将悬浮窗口偏好同步提交到 SQLite `app_setting`。
pub fn write_stored(database_path: &Path, prefs: FloatingSurfacePrefs) -> Result<()> {
    let encoded = serde_json::to_string(&prefs)?;
    let connection = storage::open_database(database_path)?;
    storage::set_app_setting(&connection, SETTING_KEY, &encoded)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartupPlan {
    pub effective: FloatingSurfacePrefs,
    pub commit: Option<FloatingSurfacePrefs>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushDecision {
    Clean,
    Commit(FloatingSurfacePrefs),
    /// 已有显式用户切换被受理，但尚无法安全落盘（例如启动迁移未完成或 SQLite 仍处于 `ReadError`）。
    UnresolvedOverrides,
}

/// 受理门闸：在主线程/IPC 受理托盘或设置切换时同步登记，在工作线程落盘完成后释放；
/// 更新或退出前的刷盘屏障关闭门闸并等待所有已受理切换跑完，防止交接期间有新切换溜入。
#[derive(Default)]
struct AdmissionState {
    pending: usize,
    closed: bool,
}

#[derive(Clone, Default)]
pub struct SurfaceAdmissionGate {
    inner: Arc<(Mutex<AdmissionState>, Condvar)>,
}

pub struct AdmissionGuard {
    inner: Arc<(Mutex<AdmissionState>, Condvar)>,
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.inner;
        if let Ok(mut state) = lock.lock() {
            state.pending = state.pending.saturating_sub(1);
            if state.pending == 0 {
                cvar.notify_all();
            }
        }
    }
}

impl SurfaceAdmissionGate {
    /// 尝试受理一次切换；若门闸已因更新移交或退出而关闭，返回 `None`。
    pub fn try_enter(&self) -> Option<AdmissionGuard> {
        let (lock, _) = &*self.inner;
        let mut state = lock.lock().ok()?;
        if state.closed {
            return None;
        }
        state.pending += 1;
        Some(AdmissionGuard {
            inner: self.inner.clone(),
        })
    }

    /// 关闭门闸（拒绝后续新切换）并等待所有已受理的切换执行完毕。
    pub fn close_and_wait_until_drained(&self) {
        let (lock, cvar) = &*self.inner;
        let Ok(mut state) = lock.lock() else {
            return;
        };
        state.closed = true;
        while state.pending > 0 {
            state = match cvar.wait(state) {
                Ok(guard) => guard,
                Err(_) => return,
            };
        }
    }

    /// 刷盘或安装中止时重新打开门闸，恢复正常切换受理。
    pub fn reopen(&self) {
        let (lock, _) = &*self.inner;
        if let Ok(mut state) = lock.lock() {
            state.closed = false;
        }
    }
}

/// 将 `setup()` 之前到达的重复启动与就绪状态机合并在同一把锁下，杜绝交接窗口丢事件。
#[derive(Debug)]
pub enum SurfaceRuntimeSlot {
    PreSetup { pending_activate: bool },
    Ready(SurfaceStateMachine),
}

impl SurfaceRuntimeSlot {
    pub fn new_pre_setup() -> Self {
        Self::PreSetup {
            pending_activate: false,
        }
    }

    pub fn install_ready(&mut self, mut machine: SurfaceStateMachine) {
        if let Self::PreSetup { pending_activate } = *self {
            if pending_activate {
                machine.mark_pending_activate();
            }
        }
        *self = Self::Ready(machine);
    }

    pub fn on_duplicate_launch_no_visible_window(&mut self) -> bool {
        match self {
            Self::PreSetup { pending_activate } => {
                *pending_activate = true;
                false
            }
            Self::Ready(machine) => machine.on_duplicate_launch_no_visible_window(),
        }
    }

    pub fn as_ready(&self) -> Option<&SurfaceStateMachine> {
        match self {
            Self::PreSetup { .. } => None,
            Self::Ready(machine) => Some(machine),
        }
    }

    pub fn as_ready_mut(&mut self) -> Option<&mut SurfaceStateMachine> {
        match self {
            Self::PreSetup { .. } => None,
            Self::Ready(machine) => Some(machine),
        }
    }
}

#[derive(Debug)]
pub struct SurfaceStateMachine {
    stored_status: StoredFloatingSurfaces,
    persisted: Option<FloatingSurfacePrefs>,
    session_base: Option<FloatingSurfacePrefs>,
    explicit_compact: Option<bool>,
    explicit_strip: Option<bool>,
    dirty: Option<FloatingSurfacePrefs>,
    runtime_requested: HashMap<&'static str, bool>,
    startup_settled: bool,
    pending_activate: bool,
}

impl SurfaceStateMachine {
    pub fn new(stored: StoredFloatingSurfaces) -> Self {
        let mut runtime_requested = HashMap::new();
        let persisted = match stored {
            StoredFloatingSurfaces::Present(prefs) => {
                runtime_requested.insert("compact", prefs.compact);
                runtime_requested.insert("strip", prefs.strip);
                Some(prefs)
            }
            StoredFloatingSurfaces::Missing
            | StoredFloatingSurfaces::Malformed
            | StoredFloatingSurfaces::ReadError => None,
        };
        Self {
            stored_status: stored,
            persisted,
            session_base: persisted,
            explicit_compact: None,
            explicit_strip: None,
            dirty: None,
            runtime_requested,
            startup_settled: false,
            pending_activate: false,
        }
    }

    /// 首次启动时若 SQLite 读取失败（`ReadError`），写入或刷盘前必须重读以恢复真实基线。
    pub fn needs_storage_recovery(&self) -> bool {
        self.stored_status == StoredFloatingSurfaces::ReadError && self.persisted.is_none()
    }

    /// 合并重读到的 SQLite 状态，避免暂时读失败后把未改动字段写成回退值。
    pub fn reconcile_recovered_read(&mut self, recovered: StoredFloatingSurfaces) {
        if self.persisted.is_some() {
            return;
        }
        match recovered {
            StoredFloatingSurfaces::Present(saved) => {
                self.stored_status = StoredFloatingSurfaces::Present(saved);
                self.persisted = Some(saved);
                self.session_base = Some(saved);
                if self.explicit_compact.is_some() || self.explicit_strip.is_some() {
                    self.dirty = Some(FloatingSurfacePrefs {
                        compact: self.explicit_compact.unwrap_or(saved.compact),
                        strip: self.explicit_strip.unwrap_or(saved.strip),
                    });
                }
            }
            StoredFloatingSurfaces::Missing => {
                self.stored_status = StoredFloatingSurfaces::Missing;
                if self.startup_settled {
                    let base = self.session_base.unwrap_or_default();
                    let next = FloatingSurfacePrefs {
                        compact: self.explicit_compact.unwrap_or(base.compact),
                        strip: self.explicit_strip.unwrap_or(base.strip),
                    };
                    self.session_base = Some(next);
                    self.dirty = Some(next);
                }
            }
            StoredFloatingSurfaces::Malformed => {
                self.stored_status = StoredFloatingSurfaces::Malformed;
                if self.startup_settled
                    && (self.explicit_compact.is_some() || self.explicit_strip.is_some())
                {
                    let base = self.session_base.unwrap_or_default();
                    let next = FloatingSurfacePrefs {
                        compact: self.explicit_compact.unwrap_or(base.compact),
                        strip: self.explicit_strip.unwrap_or(base.strip),
                    };
                    self.session_base = Some(next);
                    self.dirty = Some(next);
                }
            }
            StoredFloatingSurfaces::ReadError => {}
        }
    }

    /// 登记启动完成前（含 `setup()` 之前）到达的重复启动激活意图。
    pub fn mark_pending_activate(&mut self) {
        self.pending_activate = true;
    }

    /// 计算启动恢复计划。
    ///
    /// - `Present`：直接以 SQLite 为准，忽略 `legacy`（仍尊重启动前已到达的运行时请求与显式切换）。
    /// - `Missing`：合并 `legacy` 与启动前已到达的显式切换（不合并 `CloseRequested`），返回待提交的 `commit`。
    /// - `Malformed`：本次会话按 `legacy` + 显式切换启动；仅在已有显式切换时才覆写损坏行。
    /// - `ReadError`：本次会话按 `legacy` + 显式切换启动，**绝不**返回 `commit`，保留单字段显式覆盖直到重读成功。
    pub fn plan_startup(&mut self, legacy: FloatingSurfacePrefs) -> StartupPlan {
        let (base, commit) = match (self.persisted, self.stored_status) {
            (Some(saved), _) | (None, StoredFloatingSurfaces::Present(saved)) => {
                let merged = FloatingSurfacePrefs {
                    compact: self.explicit_compact.unwrap_or(saved.compact),
                    strip: self.explicit_strip.unwrap_or(saved.strip),
                };
                let commit = if merged != saved || self.dirty.is_some() {
                    self.dirty = Some(merged);
                    Some(merged)
                } else {
                    None
                };
                (merged, commit)
            }
            (None, StoredFloatingSurfaces::Missing) => {
                let migrated = FloatingSurfacePrefs {
                    compact: self.explicit_compact.unwrap_or(legacy.compact),
                    strip: self.explicit_strip.unwrap_or(legacy.strip),
                };
                self.session_base = Some(migrated);
                self.dirty = Some(migrated);
                (migrated, Some(migrated))
            }
            (None, StoredFloatingSurfaces::Malformed) => {
                let fallback = FloatingSurfacePrefs {
                    compact: self.explicit_compact.unwrap_or(legacy.compact),
                    strip: self.explicit_strip.unwrap_or(legacy.strip),
                };
                self.session_base = Some(fallback);
                let commit = if self.explicit_compact.is_some() || self.explicit_strip.is_some() {
                    self.dirty = Some(fallback);
                    Some(fallback)
                } else {
                    None
                };
                (fallback, commit)
            }
            (None, StoredFloatingSurfaces::ReadError) => {
                let fallback = FloatingSurfacePrefs {
                    compact: self.explicit_compact.unwrap_or(legacy.compact),
                    strip: self.explicit_strip.unwrap_or(legacy.strip),
                };
                self.session_base = Some(fallback);
                // 磁盘上可能存在合法旧行：ReadError 期间绝不向 SQLite 写入回退组合。
                (fallback, None)
            }
        };

        let show_compact = *self
            .runtime_requested
            .entry("compact")
            .or_insert(base.compact);
        let show_strip = *self.runtime_requested.entry("strip").or_insert(base.strip);
        self.startup_settled = true;

        StartupPlan {
            effective: FloatingSurfacePrefs {
                compact: show_compact,
                strip: show_strip,
            },
            commit,
        }
    }

    /// 记录显式用户切换并返回需要同步提交到 SQLite 的完整偏好。
    /// - 当基线已读出（`persisted` 存在）时合并显式覆盖并提交；
    /// - 当基线确认不存在或已损坏（`Missing` / `Malformed`）且启动已结算时合并并提交；
    /// - 当基线仍为 `ReadError` 或启动尚未结算时，仅保留单字段显式覆盖，不向 SQLite 写入猜测值。
    pub fn record_explicit_toggle(
        &mut self,
        surface: &'static str,
        visible: bool,
    ) -> Option<FloatingSurfacePrefs> {
        self.runtime_requested.insert(surface, visible);
        match surface {
            "compact" => self.explicit_compact = Some(visible),
            "strip" => self.explicit_strip = Some(visible),
            _ => return None,
        }

        if let Some(saved) = self.persisted {
            let next = FloatingSurfacePrefs {
                compact: self.explicit_compact.unwrap_or(saved.compact),
                strip: self.explicit_strip.unwrap_or(saved.strip),
            };
            self.dirty = Some(next);
            return Some(next);
        }

        if self.stored_status == StoredFloatingSurfaces::ReadError {
            return None;
        }

        if self.startup_settled {
            let base = self.session_base.unwrap_or_default();
            let next = FloatingSurfacePrefs {
                compact: self.explicit_compact.unwrap_or(base.compact),
                strip: self.explicit_strip.unwrap_or(base.strip),
            };
            self.session_base = Some(next);
            self.dirty = Some(next);
            return Some(next);
        }

        None
    }

    /// 更新前刷盘屏障的决策：
    /// - 有待提交的脏偏好 -> `Commit(prefs)`；
    /// - 有已受理的显式覆盖但基线尚未解决（启动未结算或仍 `ReadError`） -> `UnresolvedOverrides`（阻止更新继续）；
    /// - 否则 -> `Clean`。
    pub fn flush_decision(&self) -> FlushDecision {
        if let Some(dirty) = self.dirty {
            return FlushDecision::Commit(dirty);
        }
        if let Some(saved) = self.persisted {
            let merged = FloatingSurfacePrefs {
                compact: self.explicit_compact.unwrap_or(saved.compact),
                strip: self.explicit_strip.unwrap_or(saved.strip),
            };
            if merged != saved {
                return FlushDecision::Commit(merged);
            }
            return FlushDecision::Clean;
        }
        if self.explicit_compact.is_some() || self.explicit_strip.is_some() {
            return FlushDecision::UnresolvedOverrides;
        }
        FlushDecision::Clean
    }

    /// 仅在 SQLite 写入成功提交后更新内存中的权威缓存。
    pub fn mark_committed(&mut self, prefs: FloatingSurfacePrefs) {
        self.persisted = Some(prefs);
        self.session_base = Some(prefs);
        self.stored_status = StoredFloatingSurfaces::Present(prefs);
        if self.dirty == Some(prefs) {
            self.dirty = None;
        }
    }

    /// 处理外部 `WM_CLOSE`（`CloseRequested`）：仅修改当前会话运行态，绝不触碰持久化偏好。
    pub fn record_runtime_close(&mut self, surface: &'static str) {
        self.runtime_requested.insert(surface, false);
    }

    /// 启动阶段创建悬浮窗口失败（如 `ensure_strip_window` 报错）：清除本会话请求态，
    /// 避免窗口永远不会出现却长期阻断重复启动打开主面板；同时不覆盖 SQLite 持久化偏好。
    pub fn record_surface_startup_failed(&mut self, surface: &'static str) {
        self.runtime_requested.insert(surface, false);
    }

    /// 某悬浮窗口已经真正显示并获焦，消费待处理的重复启动激活。
    pub fn on_surface_revealed(&mut self) {
        self.pending_activate = false;
    }

    /// 查询当前会话是否允许显示某形态；未知状态默认 `false`（安全优先，避免意外弹窗）。
    pub fn is_runtime_requested(&self, surface: &str) -> bool {
        self.runtime_requested
            .get(surface)
            .copied()
            .unwrap_or(false)
    }

    /// 重复启动时无可见窗口的处理决策：
    /// - 启动未完成或仍有悬浮形态处于请求显示态（正在加载首帧）时登记延迟激活，返回 `false`；
    /// - 启动已完成且没有任何悬浮形态处于请求显示态时返回 `true`（应立即打开主面板）。
    pub fn on_duplicate_launch_no_visible_window(&mut self) -> bool {
        if !self.startup_settled
            || self.is_runtime_requested("compact")
            || self.is_runtime_requested("strip")
        {
            self.pending_activate = true;
            return false;
        }
        self.pending_activate = false;
        true
    }

    /// 在启动结算、创建失败或条件显示被取消后检查：若仍有待处理的重复启动激活且
    /// 已无任何待显示的悬浮形态，则消费该标记并返回 `true`（打开主面板）。
    pub fn take_pending_activate_if_no_floating_requested(&mut self) -> bool {
        if !self.startup_settled || !self.pending_activate {
            return false;
        }
        if !self.is_runtime_requested("compact") && !self.is_runtime_requested("strip") {
            self.pending_activate = false;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn temp_db_path(name: &str) -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("metrik-surface-prefs-{name}-{nonce}.sqlite"))
    }

    #[test]
    fn sqlite_roundtrip_distinguishes_missing_present_malformed_and_read_error() {
        let path = temp_db_path("roundtrip");
        assert_eq!(read_stored(&path), StoredFloatingSurfaces::Missing);

        // 目录路径不是合法数据库文件，应判定为 ReadError 而非 Missing。
        let dir_path = temp_db_path("dir-not-file");
        fs::create_dir_all(&dir_path).unwrap();
        assert_eq!(read_stored(&dir_path), StoredFloatingSurfaces::ReadError);
        let _ = fs::remove_dir_all(&dir_path);

        // 创建空库但未写键：仍是 Missing。
        let conn = storage::open_database(&path).unwrap();
        drop(conn);
        assert_eq!(read_stored(&path), StoredFloatingSurfaces::Missing);

        // 写入纯托盘偏好并回读。
        let tray_only = FloatingSurfacePrefs {
            compact: false,
            strip: false,
        };
        write_stored(&path, tray_only).unwrap();
        assert_eq!(
            read_stored(&path),
            StoredFloatingSurfaces::Present(tray_only)
        );

        // 写入损坏 JSON：识别为 Malformed。
        let conn = storage::open_database(&path).unwrap();
        storage::set_app_setting(&conn, SETTING_KEY, "{broken").unwrap();
        drop(conn);
        assert_eq!(read_stored(&path), StoredFloatingSurfaces::Malformed);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn first_migration_commits_legacy_prefs_and_subsequent_launches_ignore_legacy() {
        let path = temp_db_path("migrate");
        let mut first = SurfaceStateMachine::new(read_stored(&path));
        let plan = first.plan_startup(FloatingSurfacePrefs {
            compact: false,
            strip: true,
        });
        assert_eq!(
            plan.effective,
            FloatingSurfacePrefs {
                compact: false,
                strip: true,
            }
        );
        let to_commit = plan.commit.expect("first launch should schedule migration");
        write_stored(&path, to_commit).unwrap();
        first.mark_committed(to_commit);
        assert_eq!(first.flush_decision(), FlushDecision::Clean);

        // 后续升级即使旧 localStorage 仍是 compact-only，也必须以 SQLite 为准。
        let mut second = SurfaceStateMachine::new(read_stored(&path));
        let second_plan = second.plan_startup(FloatingSurfacePrefs {
            compact: true,
            strip: false,
        });
        assert_eq!(
            second_plan.effective,
            FloatingSurfacePrefs {
                compact: false,
                strip: true,
            }
        );
        assert_eq!(second_plan.commit, None);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn runtime_close_never_clobbers_persisted_preference_and_blocks_queued_show() {
        let saved = FloatingSurfacePrefs {
            compact: false,
            strip: true,
        };
        let mut machine = SurfaceStateMachine::new(StoredFloatingSurfaces::Present(saved));
        let plan = machine.plan_startup(FloatingSurfacePrefs {
            compact: true,
            strip: false,
        });
        assert_eq!(plan.effective, saved);

        let next = machine.record_explicit_toggle("compact", true).unwrap();
        assert_eq!(
            next,
            FloatingSurfacePrefs {
                compact: true,
                strip: true,
            }
        );
        machine.mark_committed(next);
        machine.record_runtime_close("compact");
        assert!(!machine.is_runtime_requested("compact"));
        assert_eq!(machine.persisted, Some(next));

        machine.record_runtime_close("strip");
        let after_hide = machine.record_explicit_toggle("compact", false).unwrap();
        assert_eq!(
            after_hide,
            FloatingSurfacePrefs {
                compact: false,
                strip: true,
            }
        );
    }

    #[test]
    fn pre_migration_explicit_toggle_blocks_flush_until_resolved_and_merges_with_legacy() {
        let mut machine = SurfaceStateMachine::new(StoredFloatingSurfaces::Missing);
        machine.record_runtime_close("strip");
        assert_eq!(machine.record_explicit_toggle("compact", false), None);
        // 已有已受理显式覆盖但启动基线未结算：flush 必须拒绝放行。
        assert_eq!(machine.flush_decision(), FlushDecision::UnresolvedOverrides);

        let plan = machine.plan_startup(FloatingSurfacePrefs {
            compact: true,
            strip: true,
        });
        assert_eq!(
            plan.commit,
            Some(FloatingSurfacePrefs {
                compact: false,
                strip: true,
            })
        );
        assert_eq!(
            plan.effective,
            FloatingSurfacePrefs {
                compact: false,
                strip: false,
            }
        );
    }

    #[test]
    fn failed_commit_remains_dirty_for_update_flush_and_preserves_both_toggles() {
        let mut machine = SurfaceStateMachine::new(StoredFloatingSurfaces::Missing);
        let plan = machine.plan_startup(FloatingSurfacePrefs {
            compact: true,
            strip: false,
        });
        assert_eq!(
            machine.flush_decision(),
            FlushDecision::Commit(plan.commit.unwrap())
        );

        let first = machine.record_explicit_toggle("compact", false).unwrap();
        assert_eq!(
            first,
            FloatingSurfacePrefs {
                compact: false,
                strip: false,
            }
        );
        assert_eq!(machine.flush_decision(), FlushDecision::Commit(first));

        let second = machine.record_explicit_toggle("strip", true).unwrap();
        assert_eq!(
            second,
            FloatingSurfacePrefs {
                compact: false,
                strip: true,
            }
        );
        assert_eq!(machine.flush_decision(), FlushDecision::Commit(second));

        machine.mark_committed(second);
        assert_eq!(machine.persisted, Some(second));
        assert_eq!(machine.flush_decision(), FlushDecision::Clean);
    }

    #[test]
    fn read_error_never_overwrites_sqlite_with_fallback_until_read_recovers() {
        // 即使启动前或启动后都有显式切换，只要重读仍是 ReadError，就绝不能把回退组合写进 SQLite。
        let mut machine = SurfaceStateMachine::new(StoredFloatingSurfaces::ReadError);
        assert_eq!(machine.record_explicit_toggle("compact", false), None);
        let plan = machine.plan_startup(FloatingSurfacePrefs {
            compact: true,
            strip: false,
        });
        assert_eq!(plan.commit, None);
        assert_eq!(machine.record_explicit_toggle("compact", false), None);
        // 期间若尝试更新刷盘，必须显式报错阻止更新继续，不能静默丢失显式切换。
        assert_eq!(machine.flush_decision(), FlushDecision::UnresolvedOverrides);

        // 一旦 SQLite 恢复并读到真实的 strip-only 基线，才合并显式覆盖并允许提交。
        machine.reconcile_recovered_read(StoredFloatingSurfaces::Present(FloatingSurfacePrefs {
            compact: false,
            strip: true,
        }));
        assert_eq!(
            machine.flush_decision(),
            FlushDecision::Commit(FloatingSurfacePrefs {
                compact: false,
                strip: true,
            })
        );
    }

    #[test]
    fn admission_gate_closes_drains_queued_toggle_rejects_late_entry_and_reopens() {
        let gate = SurfaceAdmissionGate::default();
        let toggle_finished = Arc::new(AtomicBool::new(false));

        // 模拟主线程受理托盘切换：先 try_enter，再派发后台线程。
        let guard = gate.try_enter().expect("open gate should admit toggle");
        let finished_flag = toggle_finished.clone();
        let worker = std::thread::spawn(move || {
            let _guard = guard;
            std::thread::sleep(Duration::from_millis(40));
            finished_flag.store(true, Ordering::Release);
        });

        // 刷盘屏障关闭门闸并等待已受理的切换执行完毕。
        gate.close_and_wait_until_drained();
        assert!(toggle_finished.load(Ordering::Acquire));
        // 门闸关闭期间，新切换必须被拒绝，不能溜进更新交接窗口。
        assert!(gate.try_enter().is_none());

        // 若刷盘/安装中止，重新打开门闸后恢复受理。
        gate.reopen();
        assert!(gate.try_enter().is_some());
        worker.join().unwrap();
    }

    #[test]
    fn pre_setup_slot_handoff_never_loses_duplicate_launch_across_install() {
        let path = temp_db_path("slot-handoff");
        let tray_only = FloatingSurfacePrefs {
            compact: false,
            strip: false,
        };
        write_stored(&path, tray_only).unwrap();

        let mut slot = SurfaceRuntimeSlot::new_pre_setup();
        // setup() 之前到达的重复启动记录在同一个互斥槽内，绝不会与 install_ready 竞争丢失。
        assert!(!slot.on_duplicate_launch_no_visible_window());

        slot.install_ready(SurfaceStateMachine::new(read_stored(&path)));
        let machine = slot.as_ready_mut().unwrap();
        let plan = machine.plan_startup(FloatingSurfacePrefs {
            compact: true,
            strip: false,
        });
        assert_eq!(plan.effective, tray_only);
        assert!(machine.take_pending_activate_if_no_floating_requested());
        assert!(!machine.take_pending_activate_if_no_floating_requested());
        assert!(slot.on_duplicate_launch_no_visible_window());

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn strip_creation_failure_or_cancelled_reveal_resolves_duplicate_launch_without_clobbering_db()
    {
        let saved = FloatingSurfacePrefs {
            compact: false,
            strip: true,
        };
        let mut machine = SurfaceStateMachine::new(StoredFloatingSurfaces::Present(saved));
        let plan = machine.plan_startup(FloatingSurfacePrefs::default());
        assert_eq!(plan.effective, saved);

        assert!(!machine.on_duplicate_launch_no_visible_window());
        assert!(!machine.take_pending_activate_if_no_floating_requested());

        machine.record_surface_startup_failed("strip");
        assert!(machine.take_pending_activate_if_no_floating_requested());
        assert_eq!(machine.persisted, Some(saved));
        assert!(machine.on_duplicate_launch_no_visible_window());
    }

    #[test]
    fn unchecking_strip_during_temporary_resize_hide_persists_false_and_blocks_reveal() {
        let saved = FloatingSurfacePrefs {
            compact: false,
            strip: true,
        };
        let mut machine = SurfaceStateMachine::new(StoredFloatingSurfaces::Present(saved));
        let _ = machine.plan_startup(FloatingSurfacePrefs::default());

        assert!(machine.is_runtime_requested("strip"));
        let next = machine.record_explicit_toggle("strip", false).unwrap();
        assert_eq!(
            next,
            FloatingSurfacePrefs {
                compact: false,
                strip: false,
            }
        );
        machine.mark_committed(next);
        assert!(!machine.is_runtime_requested("strip"));
    }

    #[test]
    fn failed_commit_after_persisted_state_keeps_both_explicit_toggles() {
        let mut machine =
            SurfaceStateMachine::new(StoredFloatingSurfaces::Present(FloatingSurfacePrefs {
                compact: false,
                strip: true,
            }));
        let _ = machine.plan_startup(FloatingSurfacePrefs::default());

        let first = machine.record_explicit_toggle("strip", false).unwrap();
        assert_eq!(
            first,
            FloatingSurfacePrefs {
                compact: false,
                strip: false,
            }
        );

        let second = machine.record_explicit_toggle("compact", true).unwrap();
        assert_eq!(
            second,
            FloatingSurfacePrefs {
                compact: true,
                strip: false,
            }
        );
        assert_eq!(machine.flush_decision(), FlushDecision::Commit(second));
    }
}
