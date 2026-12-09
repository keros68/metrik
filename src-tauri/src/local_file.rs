use anyhow::{anyhow, bail, Result};
use std::borrow::Cow;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Win32 `ERROR_UNTRUSTED_MOUNT_POINT`: Windows 11 启用 RedirectionGuard
/// （如 `msiexec.exe` 拉起的更新后进程）时，遍历非管理员创建的 NTFS 目录联接会返回此码。
pub(crate) const ERROR_UNTRUSTED_MOUNT_POINT: i32 = 448;

pub(crate) fn is_untrusted_mount_point(error: &std::io::Error) -> bool {
    cfg!(windows) && error.raw_os_error() == Some(ERROR_UNTRUSTED_MOUNT_POINT)
}

/// 当前进程是否启用了 Windows RedirectionGuard（`ProcessRedirectionTrustPolicy`）。
/// MSI 自动更新由 `msiexec.exe` 拉起新进程时会继承该策略（tauri#16642），且进程内无法关闭。
#[cfg(windows)]
pub(crate) fn redirection_trust_enforced() -> bool {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetProcessMitigationPolicy, ProcessRedirectionTrustPolicy,
    };

    // PROCESS_MITIGATION_REDIRECTION_TRUST_POLICY 底层是单个 DWORD，bit 0 为 EnforceRedirectionTrust。
    let mut flags: u32 = 0;
    let ok = unsafe {
        GetProcessMitigationPolicy(
            GetCurrentProcess(),
            ProcessRedirectionTrustPolicy,
            (&mut flags as *mut u32).cast::<std::ffi::c_void>(),
            std::mem::size_of::<u32>(),
        )
        .is_ok()
    };
    ok && (flags & 1) != 0
}

#[cfg(not(windows))]
pub(crate) fn redirection_trust_enforced() -> bool {
    false
}

/// 剥离 `read_link` 在 Windows 上返回的 `\\?\X:\...` 或 `\\?\UNC\...` 逐字前缀，
/// 保留 `\\?\Volume{...}\` 等必须带前缀的卷路径，避免 SQLite 等底层 API 误判。
#[cfg(any(windows, test))]
fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path.to_path_buf();
    };
    if let Some(rest) = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\??\UNC\"))
    {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix(r"\??\"))
    {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

/// 逐段读取符号链接与 NTFS 目录联接（`FILE_FLAG_OPEN_REPARSE_POINT`），不触发内核遍历。
/// 物理路径仅用于读取本地数据。配置写入、替换和清理保留 Windows 的路径保护。
#[cfg(windows)]
pub(crate) fn resolve_reparse_points(path: &Path) -> PathBuf {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    const MAX_REPARSE_HOPS: usize = 16;

    let mut current_path = path.to_path_buf();
    for _ in 0..MAX_REPARSE_HOPS {
        let mut prefix = PathBuf::new();
        let mut rewritten = None;
        let mut components = current_path.components();
        while let Some(component) = components.next() {
            prefix.push(component.as_os_str());
            if !matches!(component, std::path::Component::Normal(_)) {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&prefix) else {
                break;
            };
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                continue;
            }
            let Ok(raw_target) = fs::read_link(&prefix) else {
                continue;
            };
            let target = strip_windows_verbatim_prefix(&raw_target);
            let mut next = if target.is_absolute() {
                target
            } else {
                prefix
                    .parent()
                    .map(|parent| parent.join(&target))
                    .unwrap_or(target)
            };
            for rest in components {
                next.push(rest.as_os_str());
            }
            rewritten = Some(next);
            break;
        }
        match rewritten {
            Some(next) if next != current_path => current_path = next,
            _ => break,
        }
    }
    current_path
}

/// 正常进程原样返回借用路径（零开销）；当 Windows 进程受 RedirectionGuard 限制时，
/// 解析路径中的目录联接供实际 I/O 使用，调用方仍保留原逻辑路径作为账本定位符。
pub(crate) fn resolve_accessible_path(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    if redirection_trust_enforced() {
        let resolved = resolve_reparse_points(path);
        if resolved != path {
            return Cow::Owned(resolved);
        }
    }
    Cow::Borrowed(path)
}

/// 读取本地数据时，遇到 `ERROR_UNTRUSTED_MOUNT_POINT (448)` 才解析目录联接重试。
pub(crate) fn read_with_junction_fallback<T>(
    path: &Path,
    op: impl Fn(&Path) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let result = op(path);
    #[cfg(windows)]
    if result.as_ref().is_err_and(is_untrusted_mount_point) {
        let resolved = resolve_reparse_points(path);
        if resolved != path {
            return op(&resolved);
        }
    }
    result
}

pub(crate) fn path_exists(path: &Path) -> bool {
    read_with_junction_fallback(path, |resolved| resolved.try_exists()).unwrap_or(false)
}

pub(crate) fn read_to_string(path: &Path) -> std::io::Result<String> {
    read_with_junction_fallback(path, |resolved| fs::read_to_string(resolved))
}

pub(crate) fn read_dir(path: &Path) -> std::io::Result<fs::ReadDir> {
    read_with_junction_fallback(path, |resolved| fs::read_dir(resolved))
}

pub(crate) fn metadata(path: &Path) -> std::io::Result<fs::Metadata> {
    read_with_junction_fallback(path, |resolved| fs::metadata(resolved))
}

pub(crate) fn open_file(path: &Path) -> std::io::Result<fs::File> {
    read_with_junction_fallback(path, |resolved| fs::File::open(resolved))
}

static TEMP_ID: AtomicU64 = AtomicU64::new(0);

pub(crate) fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| anyhow!("Invalid local file path"))?;
    fs::create_dir_all(directory).map_err(|_| anyhow!("Cannot create local file directory"))?;
    let permissions = if private {
        None
    } else {
        fs::metadata(path)
            .ok()
            .map(|metadata| metadata.permissions())
    };
    if permissions
        .as_ref()
        .is_some_and(|permissions| permissions.readonly())
    {
        bail!("The local file is read-only");
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(
        ".tmp-{}-{}",
        std::process::id(),
        TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let temporary = PathBuf::from(temporary);
    let mut created = false;
    let result = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        created = true;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() && created {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(|_| anyhow!("Cannot atomically write local file"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_windows_verbatim_prefix_handles_drive_unc_and_volume_paths() {
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\E:\data\gemini")),
            PathBuf::from(r"E:\data\gemini")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\??\E:\data\gemini")),
            PathBuf::from(r"E:\data\gemini")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\UNC\server\share\gemini")),
            PathBuf::from(r"\\server\share\gemini")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\Volume{1234}\gemini")),
            PathBuf::from(r"\\?\Volume{1234}\gemini")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"E:\data\gemini")),
            PathBuf::from(r"E:\data\gemini")
        );
    }

    #[cfg(windows)]
    const JUNCTION_ENV: &str = "METRIK_TEST_JUNCTION_GEMINI";
    #[cfg(windows)]
    const LEDGER_ENV: &str = "METRIK_TEST_JUNCTION_LEDGER";

    #[cfg(windows)]
    #[test]
    fn redirection_trust_child_reads_agent_usage_through_junction() {
        use std::process::Command;

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target_gemini");
        let cli_dir = target.join("antigravity-cli");
        let conv_dir = target.join("antigravity").join("conversations");
        fs::create_dir_all(&cli_dir).unwrap();
        fs::create_dir_all(&conv_dir).unwrap();
        fs::write(
            target.join("rollout-codex.jsonl"),
            concat!(
                r#"{"type":"session_meta","payload":{"id":"test-codex"}}"#,
                "\n",
                r#"{"timestamp":"2026-09-05T00:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":30,"total_tokens":30}}}}"#,
                "\n"
            ),
        )
        .unwrap();
        fs::write(
            target.join("claude.jsonl"),
            r#"{"type":"assistant","timestamp":"2026-09-05T01:00:00Z","sessionId":"test-claude","message":{"id":"message-a","model":"claude-sonnet","usage":{"input_tokens":10,"output_tokens":5}}}"#,
        )
        .unwrap();
        let zcode = rusqlite::Connection::open(target.join("zcode.sqlite")).unwrap();
        zcode
            .execute_batch(
                "CREATE TABLE model_usage (
                    id TEXT, session_id TEXT, model_id TEXT, started_at INTEGER,
                    completed_at INTEGER, input_tokens INTEGER, output_tokens INTEGER,
                    reasoning_tokens INTEGER, cache_read_input_tokens INTEGER,
                    cache_creation_input_tokens INTEGER
                );
                INSERT INTO model_usage VALUES ('usage', 'session', 'test-model', 1000,
                    2000, 21, 9, 0, 0, 0);",
            )
            .unwrap();
        drop(zcode);

        fs::write(cli_dir.join("settings.json"), r#"{"statusLine":{}}"#).unwrap();
        let now_ms = chrono::Utc::now().timestamp_millis();
        let quota_json = serde_json::json!({
            "receivedAtMs": now_ms,
            "windows": {
                "gemini_5h": { "remainingPercent": 76.5, "resetsAtMs": now_ms + 3_600_000 },
                "gemini_weekly": { "remainingPercent": 83.2, "resetsAtMs": now_ms + 86_400_000 }
            }
        });
        fs::write(
            cli_dir.join("metrik-antigravity-quota.json"),
            serde_json::to_vec(&quota_json).unwrap(),
        )
        .unwrap();

        let db_path = conv_dir.join("session-1.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
        )
        .unwrap();
        drop(conn);

        let junction = root.path().join("link_gemini");
        let mklink = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junction.to_string_lossy(),
                &target.to_string_lossy(),
            ])
            .output()
            .unwrap();
        assert!(
            mklink.status.success(),
            "mklink /J failed: {}",
            String::from_utf8_lossy(&mklink.stderr)
        );

        let ledger = root.path().join("ledger.db");
        let exe = std::env::current_exe().unwrap();
        let output = Command::new(exe)
            .args([
                "--exact",
                "local_file::tests::redirection_trust_child_worker",
                "--nocapture",
            ])
            .env(JUNCTION_ENV, &junction)
            .env(LEDGER_ENV, &ledger)
            .output()
            .unwrap();

        let _ = Command::new("cmd")
            .args(["/C", "rmdir", &junction.to_string_lossy()])
            .output();

        assert!(
            output.status.success(),
            "child worker failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        print!("{}", String::from_utf8_lossy(&output.stdout));
    }

    #[cfg(windows)]
    #[test]
    fn redirection_trust_child_worker() {
        use crate::adapters::{
            AgentAdapter, AntigravityAdapter, ClaudeAdapter, CodexAdapter, ZcodeAdapter,
        };
        use crate::antigravity_hook::AntigravityHook;
        use crate::domain::AntigravityQuotaRefreshStatus;
        use crate::quota::refresh_antigravity_quota_from;
        use windows::Win32::System::Threading::{
            ProcessRedirectionTrustPolicy, SetProcessMitigationPolicy,
        };

        let Ok(junction_raw) = std::env::var(JUNCTION_ENV) else {
            return;
        };
        let ledger = PathBuf::from(std::env::var(LEDGER_ENV).unwrap());
        let junction = PathBuf::from(junction_raw);

        let flags: u32 = 1;
        let enforced = unsafe {
            SetProcessMitigationPolicy(
                ProcessRedirectionTrustPolicy,
                (&flags as *const u32).cast::<std::ffi::c_void>(),
                std::mem::size_of::<u32>(),
            )
            .is_ok()
        };

        if enforced {
            assert!(
                redirection_trust_enforced(),
                "RedirectionGuard must be reported as enforced"
            );
        }
        // Elevated Windows runners create trusted junctions, even when this policy is on.
        let raw_settings =
            fs::read_to_string(junction.join("antigravity-cli").join("settings.json"));
        let blocked = if let Err(raw_err) = raw_settings {
            assert!(enforced);
            assert_eq!(
                raw_err.raw_os_error(),
                Some(ERROR_UNTRUSTED_MOUNT_POINT),
                "expected ERROR_UNTRUSTED_MOUNT_POINT (448), got {raw_err:?}"
            );
            println!("Raw filesystem read rejected with Windows error 448");
            true
        } else {
            println!("Windows accepted the junction created by this runner");
            false
        };

        let codex = CodexAdapter::with_roots(vec![junction.clone()]);
        let claude = ClaudeAdapter::with_roots(vec![junction.clone()]);
        let zcode = ZcodeAdapter::with_database(junction.join("zcode.sqlite"));
        for (adapter, filename, event_count) in [
            (&codex as &dyn AgentAdapter, "rollout-codex.jsonl", 1),
            (&claude as &dyn AgentAdapter, "claude.jsonl", 1),
            (&zcode as &dyn AgentAdapter, "zcode.sqlite", 1),
        ] {
            let candidate = adapter
                .discover(0)
                .into_iter()
                .find(|candidate| candidate.path.ends_with(filename))
                .unwrap();
            let parsed = adapter.parse(&candidate, 0).unwrap();
            assert_eq!(parsed.source.locator, junction.join(filename));
            assert_eq!(parsed.source.events.len(), event_count);
        }

        let hook = AntigravityHook::with_dir(junction.join("antigravity-cli"));
        let status = hook
            .status()
            .expect("hook status should succeed via junction resolution");
        assert!(
            status.snapshot_error.is_none(),
            "unexpected snapshot error: {:?}",
            status.snapshot_error
        );
        assert!(status.last_data_at_ms.is_some());

        let refresh = refresh_antigravity_quota_from(&ledger, true, &hook);
        assert_eq!(refresh.status, AntigravityQuotaRefreshStatus::Imported);
        assert_eq!(refresh.window_count, 2);

        let adapter = AntigravityAdapter::from_gemini_dir(&junction);
        let candidates = adapter.discover(0);
        assert!(
            adapter.discovery_errors().is_empty(),
            "unexpected discovery errors: {:?}",
            adapter.discovery_errors()
        );
        assert_eq!(candidates.len(), 1);
        assert!(
            candidates[0].path.starts_with(&junction),
            "logical locator must stay under the junction path: {:?}",
            candidates[0].path
        );
        let parsed = adapter
            .parse(&candidates[0], 0)
            .expect("SQLite parse should succeed through junction");
        assert_eq!(parsed.source.locator, candidates[0].path);

        assert!(path_exists(&candidates[0].path));
        assert!(!path_exists(
            &junction
                .join("antigravity")
                .join("conversations")
                .join("missing.db")
        ));
        // Cleanup stays subject to Windows path checks even when reads succeeded.
        hook.uninstall().unwrap();
        assert_eq!(hook.quota_snapshot().unwrap().is_some(), blocked);
    }
}
