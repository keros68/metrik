use crate::domain::{sane_resets_at_ms, QuotaSample};
use crate::i18n::tr;
#[cfg(not(windows))]
use crate::statusline::shell_single_quote;
use crate::statusline::{self, Host, Installer};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;

/// Antigravity CLI（`agy`）官方配额的零凭据来源：statusLine 钩子。
///
/// CLI 通过 stdin 向用户配置的命令发送会话 JSON，其中包含 `quota` 对象的
/// `remaining_fraction` 与 `reset_time`。钩子提取额度窗口并原子写入
/// `~/.gemini/antigravity-cli/metrik-antigravity-quota.json`，同时输出一行
/// 简洁的状态栏文本；不读取、不保存对话内容或凭据。安装、串联与委托见
/// `statusline` 模块。
pub(crate) const SOURCE_LABEL: &str = "Antigravity CLI statusLine 钩子";
pub(crate) const CLI_USAGE_SOURCE_LABEL: &str = "Antigravity CLI (agy usage)";
const HOOK_FLAG: &str = "--antigravity-hook";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityCliUsageResult {
    pub imported_at_ms: i64,
    pub window_count: usize,
}

static HOST: Host = Host {
    name: "Antigravity CLI",
    settings_label: "~/.gemini/antigravity-cli/settings.json",
    quota_file: "metrik-antigravity-quota.json",
    backup_file: "metrik-antigravity-statusline.backup.json",
    metadata_file: "metrik-antigravity-statusline.json",
    flag: HOOK_FLAG,
    hook_command,
    status_line: |command| json!({ "type": "command", "command": command, "enabled": true }),
    // agy 全新安装就带着 `{"type":"","command":"","enabled":true}` 的空骨架。
    // 这不是用户配置：没有可串联的命令，直接覆盖是安全的，也不算冲突。
    empty_command_is_unconfigured: true,
    legacy_script: None,
};

pub type AntigravityHookStatus = statusline::HookStatus;

/// 落盘的额度快照。窗口键沿用官方桶名（`gemini-weekly` 归一成 `gemini_weekly`）。
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuotaFile {
    received_at_ms: i64,
    #[serde(default)]
    windows: std::collections::BTreeMap<String, QuotaWindowSnapshot>,
}

#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(rename_all = "camelCase")]
struct QuotaWindowSnapshot {
    remaining_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resets_at_ms: Option<i64>,
}

/// 官方 statusLine 载荷里的额度对象：
/// `"quota": {"gemini-weekly": {"remaining_fraction": 0.94, "reset_time": "...Z", "reset_in_seconds": 560580}}`
/// 同时兼容 `agy usage --json` 的 `command.data.groups[].buckets[]` 结构。
fn payload_from_input(input: &Value, now_ms: i64) -> QuotaFile {
    let mut windows: std::collections::BTreeMap<String, QuotaWindowSnapshot> = input
        .get("quota")
        .and_then(Value::as_object)
        .map(|buckets| {
            buckets
                .iter()
                .filter_map(|(key, entry)| {
                    let normalized = normalize_window_key(key);
                    if normalized.is_empty() {
                        return None;
                    }
                    let remaining_percent = remaining_percent(entry)?;
                    if !remaining_percent.is_finite() || !(0.0..=100.0).contains(&remaining_percent)
                    {
                        return None;
                    }
                    Some((
                        normalized,
                        QuotaWindowSnapshot {
                            remaining_percent,
                            resets_at_ms: reset_time_ms(entry, now_ms),
                        },
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    if windows.is_empty() {
        windows = windows_from_cli_usage_groups(input, now_ms);
    }
    QuotaFile {
        received_at_ms: now_ms,
        windows,
    }
}

/// 解析 `agy usage --json`（`printmode.quotaJSON` → `groupJSON` → `bucketJSON`）：
/// `{ "command": { "data": { "groups": [{ "name": "...", "buckets": [{ "id": "gemini-weekly", "name": "...", "disabled": false, "remaining_fraction": 0.85, "reset_time": "...Z" }] }] } } }`
fn windows_from_cli_usage_groups(
    input: &Value,
    now_ms: i64,
) -> std::collections::BTreeMap<String, QuotaWindowSnapshot> {
    let groups = input
        .pointer("/command/data/groups")
        .or_else(|| input.pointer("/data/groups"))
        .or_else(|| input.get("groups"))
        .and_then(Value::as_array);
    let Some(groups) = groups else {
        return std::collections::BTreeMap::new();
    };
    let mut windows = std::collections::BTreeMap::new();
    for group in groups {
        let Some(buckets) = group.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        for bucket in buckets {
            if bucket.get("disabled").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let raw_key = ["id", "bucket_id", "bucketId", "name"]
                .into_iter()
                .find_map(|field| {
                    bucket
                        .get(field)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                });
            let Some(raw_key) = raw_key else {
                continue;
            };
            let key = normalize_window_key(raw_key);
            if key.is_empty() {
                continue;
            }
            let Some(pct) = remaining_percent(bucket) else {
                continue;
            };
            if !pct.is_finite() || !(0.0..=100.0).contains(&pct) {
                continue;
            }
            windows.insert(
                key,
                QuotaWindowSnapshot {
                    remaining_percent: pct,
                    resets_at_ms: reset_time_ms(bucket, now_ms),
                },
            );
        }
    }
    windows
}

/// 官方桶名是连字符（`gemini-weekly`），引擎与界面的窗口键约定是下划线
/// （`gemini_weekly`）。统一小写，保留未知后缀。
fn normalize_window_key(key: &str) -> String {
    key.trim().to_ascii_lowercase().replace('-', "_")
}

fn remaining_percent(entry: &Value) -> Option<f64> {
    if let Some(fraction) = entry.get("remaining_fraction").and_then(Value::as_f64) {
        return Some(fraction * 100.0);
    }
    entry.get("remaining_percent").and_then(Value::as_f64)
}

/// `reset_time` 是 RFC3339；缺了退回 `reset_in_seconds` 相对量。
fn reset_time_ms(entry: &Value, now_ms: i64) -> Option<i64> {
    if let Some(text) = entry.get("reset_time").and_then(Value::as_str) {
        if let Ok(time) = chrono::DateTime::parse_from_rfc3339(text) {
            return Some(time.timestamp_millis());
        }
    }
    entry
        .get("reset_in_seconds")
        .and_then(Value::as_i64)
        .map(|seconds| now_ms + seconds.saturating_mul(1000))
}

/// 状态栏文本的额度段：`Gemini 每周 94% · Gemini 5h 88%`。
fn quota_parts(payload: &QuotaFile) -> Vec<statusline::QuotaPart> {
    payload
        .windows
        .iter()
        .map(|(key, window)| statusline::QuotaPart {
            label: window_label(key),
            value: format!("{:.0}%", window.remaining_percent),
            remaining_percent: window.remaining_percent,
        })
        .collect()
}

fn window_label(key: &str) -> String {
    let weekly = tr!("每周", "weekly");
    for (suffix, label) in [("_weekly", weekly.as_str()), ("_5h", "5h"), ("_7d", "7d")] {
        if let Some(model) = key.strip_suffix(suffix) {
            return format!("{} {label}", capitalize(model));
        }
    }
    key.replace('_', " ")
}

fn capitalize(model: &str) -> String {
    let mut chars = model.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
        .unwrap_or_default()
}

/// statusLine 命令引用 metrik 可执行文件。agy 在 Windows 上经 cmd.exe
/// 执行命令，且双引号会原样进入程序名（实测 `"C:\...metrik.exe"` 直接报
/// 「不是内部或外部命令」，`^` 转义也会静默失效）：命令必须是不带引号的
/// 裸路径。无空格路径直接用；有空格退到 8.3 短名（`C:\PROGRA~1\...`），
/// 系统未生成短名时明确拒绝，绝不装一个永不执行的钩子。Unix 上 agy 经
/// shell 执行，单引号包路径，与 Claude 钩子一致。
fn hook_command() -> Result<String> {
    let executable = std::env::current_exe().with_context(|| {
        tr!(
            "无法确定 metrik 可执行文件的绝对路径",
            "Couldn't determine the absolute path of the metrik executable"
        )
    })?;
    #[cfg(windows)]
    {
        let path = executable.to_string_lossy();
        if !path.contains(' ') {
            return Ok(format!("{path} {HOOK_FLAG}"));
        }
        let short = windows_short_path(&executable)
            .filter(|path| !path.contains(' '))
            .with_context(|| {
                tr!(
                    "metrik 安装路径含空格且系统未生成 8.3 短名，无法为 Antigravity CLI 安装钩子",
                    "The metrik install path contains spaces and the system has no 8.3 short name for it, so the hook can't be installed for Antigravity CLI"
                )
            })?;
        Ok(format!("{short} {HOOK_FLAG}"))
    }
    #[cfg(not(windows))]
    {
        Ok(format!(
            "{} {HOOK_FLAG}",
            shell_single_quote(&executable.to_string_lossy())
        ))
    }
}

pub struct AntigravityHook(Installer);

pub(crate) struct AntigravityQuotaSnapshot {
    pub received_at_ms: i64,
    pub samples: Vec<QuotaSample>,
}

#[derive(Debug)]
pub(crate) enum AntigravitySnapshotError {
    Invalid,
    ReadFailed {
        code: &'static str,
        os_error: Option<i32>,
    },
}

impl std::ops::Deref for AntigravityHook {
    type Target = Installer;

    fn deref(&self) -> &Installer {
        &self.0
    }
}

impl AntigravityHook {
    /// Antigravity CLI 的配置目录（`agy` 固定读写 `~/.gemini/antigravity-cli`，
    /// 没有 IDE 那样的环境变量覆盖）。
    pub fn detected() -> Self {
        Self::with_dir(
            dirs::home_dir()
                .unwrap_or_default()
                .join(".gemini")
                .join("antigravity-cli"),
        )
    }

    pub fn with_dir(cli_dir: PathBuf) -> Self {
        Self(Installer::new(cli_dir, &HOST))
    }

    /// 读取一份完整的钩子快照；不存在、格式错误和读取失败分别返回。
    pub(crate) fn quota_snapshot(
        &self,
    ) -> std::result::Result<Option<AntigravityQuotaSnapshot>, AntigravitySnapshotError> {
        let file = self.read_quota_snapshot::<QuotaFile>().map_err(|error| {
            let io_error = error
                .chain()
                .find_map(|cause| cause.downcast_ref::<std::io::Error>());
            if error.downcast_ref::<serde_json::Error>().is_some()
                || io_error.is_some_and(|cause| cause.kind() == std::io::ErrorKind::InvalidData)
            {
                AntigravitySnapshotError::Invalid
            } else {
                let code = match io_error {
                    Some(cause) if crate::local_file::is_untrusted_mount_point(cause) => {
                        "untrusted_mount_point"
                    }
                    Some(cause) if cause.kind() == std::io::ErrorKind::PermissionDenied => {
                        "permission_denied"
                    }
                    _ => "read_failed",
                };
                AntigravitySnapshotError::ReadFailed {
                    code,
                    os_error: io_error.and_then(std::io::Error::raw_os_error),
                }
            }
        })?;
        let Some(file) = file else {
            return Ok(None);
        };
        let valid = file.windows.iter().all(|(key, window)| {
            !key.trim().is_empty()
                && window.remaining_percent.is_finite()
                && (0.0..=100.0).contains(&window.remaining_percent)
        });
        let samples = file
            .windows
            .iter()
            .filter(|_| valid)
            .map(|(key, window)| QuotaSample {
                adapter_id: "antigravity",
                window_key: key.clone(),
                remaining_percent: window.remaining_percent,
                resets_at_ms: window
                    .resets_at_ms
                    .and_then(|value| sane_resets_at_ms(key, value, file.received_at_ms)),
                collected_at_ms: file.received_at_ms,
                source_label: SOURCE_LABEL.into(),
                quality: "official_snapshot",
            })
            .collect();
        Ok(Some(AntigravityQuotaSnapshot {
            received_at_ms: file.received_at_ms,
            samples,
        }))
    }
}

/// GetShortPathNameW：把含空格的安装路径转成 `C:\PROGRA~1\...` 形式的 8.3
/// 短名。系统关闭 8.3 生成（Windows 11 的新卷默认）时返回原样路径或 None，
/// 调用方据此拒绝安装而不是装一个坏钩子。
#[cfg(windows)]
fn windows_short_path(executable: &std::path::Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetShortPathNameW;

    let wide: Vec<u16> = executable
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        // 传 None 先探长度；返回 0 表示路径不存在或没有短名。
        let len = GetShortPathNameW(PCWSTR::from_raw(wide.as_ptr()), None);
        if len == 0 {
            return None;
        }
        let mut buffer = vec![0u16; len as usize];
        let written = GetShortPathNameW(PCWSTR::from_raw(wide.as_ptr()), Some(&mut buffer));
        if written == 0 {
            return None;
        }
        buffer.truncate(written as usize);
        String::from_utf16(&buffer).ok()
    }
}

/// `metrik --antigravity-hook`：agy 把会话 JSON 从 stdin 推进来，这里提取额度
/// 落盘，并把状态栏文本写到 stdout。
pub fn run_hook() {
    let style = statusline::Style::from_env();
    statusline::run(|input| {
        render_hook_statusline(
            &AntigravityHook::detected(),
            input,
            style,
            std::time::Duration::from_secs(10),
        )
    });
}

/// 解析 `agy usage --json` 输出并生成带独立来源标签的配额样本。
/// `command.data` 不含显式账号标识，因此 `source_label` 单独标注为
/// `Antigravity CLI (agy usage)`，不冒充桌面客户端会话的已绑定账号。
pub fn parse_cli_usage_samples(raw: &[u8], now_ms: i64) -> Result<Vec<QuotaSample>> {
    let text = std::str::from_utf8(raw)
        .ok()
        .map(|s| s.trim_start_matches('\u{feff}').trim())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(tr!(
                "agy usage 未返回有效输出，保留上次成功快照",
                "agy usage returned empty output; keeping the last successful snapshot"
            ))
        })?;
    let parsed: Value = serde_json::from_str(text)
        .or_else(|_| {
            text.lines()
                .rev()
                .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
                .find(|val| !payload_from_input(val, now_ms).windows.is_empty())
                .ok_or_else(|| serde_json::Error::io(std::io::ErrorKind::InvalidData.into()))
        })
        .map_err(|_| {
            anyhow::anyhow!(tr!(
                "agy usage 返回的内容不是预期的 JSON，保留上次成功快照",
                "agy usage output was not the expected JSON; keeping the last successful snapshot"
            ))
        })?;
    let payload = payload_from_input(&parsed, now_ms);
    if payload.windows.is_empty() {
        anyhow::bail!(tr!(
            "agy usage 未返回可用的官方额度窗口，保留上次成功快照",
            "agy usage returned no usable quota windows; keeping the last successful snapshot"
        ));
    }
    Ok(payload
        .windows
        .into_iter()
        .map(|(key, window)| QuotaSample {
            adapter_id: "antigravity",
            resets_at_ms: window
                .resets_at_ms
                .and_then(|value| sane_resets_at_ms(&key, value, now_ms)),
            window_key: key,
            remaining_percent: window.remaining_percent,
            collected_at_ms: now_ms,
            source_label: CLI_USAGE_SOURCE_LABEL.into(),
            quality: "official_snapshot",
        })
        .collect())
}

fn resolve_agy_command() -> std::process::Command {
    #[cfg(windows)]
    {
        let explicit = std::env::var_os("AGY_BINARY")
            .filter(|val| !val.is_empty())
            .map(PathBuf::from)
            .map(|path| crate::local_file::resolve_owned_accessible_path(&path).into_owned());
        let mut candidates = Vec::new();
        if let Some(local) = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(dirs::data_local_dir)
        {
            candidates.push(local.join("agy").join("bin").join("agy.exe"));
        }
        if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
            candidates.push(appdata.join("npm").join("agy.cmd"));
        }
        let binary = explicit
            .or_else(|| {
                candidates.into_iter().find_map(|candidate| {
                    let resolved = crate::local_file::resolve_owned_accessible_path(&candidate);
                    resolved
                        .try_exists()
                        .unwrap_or(false)
                        .then(|| resolved.into_owned())
                })
            })
            .unwrap_or_else(|| PathBuf::from("agy.exe"));
        let is_batch = binary
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));
        if is_batch {
            let mut command = std::process::Command::new("cmd.exe");
            command
                .args(["/D", "/C"])
                .arg(binary)
                .args(["usage", "--json"]);
            command
        } else {
            let mut command = std::process::Command::new(binary);
            command.args(["usage", "--json"]);
            command
        }
    }

    #[cfg(not(windows))]
    {
        let binary = if let Some(explicit) =
            std::env::var_os("AGY_BINARY").filter(|v| !v.is_empty())
        {
            PathBuf::from(explicit)
        } else {
            let mut candidates = Vec::new();
            if let Some(home) = dirs::home_dir() {
                #[cfg(target_os = "macos")]
                candidates.extend([
                    home.join("Applications/Antigravity.app/Contents/Resources/app/bin/agy"),
                    PathBuf::from("/Applications/Antigravity.app/Contents/Resources/app/bin/agy"),
                ]);
                candidates.extend([
                    home.join(".local/bin/agy"),
                    home.join(".agy/bin/agy"),
                    home.join(".antigravity/bin/agy"),
                    home.join(".npm-global/bin/agy"),
                ]);
            }
            candidates.extend([
                PathBuf::from("/opt/homebrew/bin/agy"),
                PathBuf::from("/usr/local/bin/agy"),
                PathBuf::from("/usr/bin/agy"),
            ]);
            candidates
                .into_iter()
                .find(|path| path.is_file())
                .unwrap_or_else(|| PathBuf::from("agy"))
        };
        let mut command = std::process::Command::new(binary);
        command.args(["usage", "--json"]);
        command
    }
}

/// 用户在设置页显式点击时调用一次 `agy usage --json`（绝不在后台自动轮询中运行）。
pub fn fetch_cli_usage_samples(timeout: std::time::Duration) -> Result<Vec<QuotaSample>> {
    let mut command = resolve_agy_command();
    fetch_cli_usage_samples_with(&mut command, timeout)
}

fn fetch_cli_usage_samples_with(
    command: &mut std::process::Command,
    timeout: std::time::Duration,
) -> Result<Vec<QuotaSample>> {
    use std::io::Read;
    use std::process::Stdio;

    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut tree = crate::child_process::spawn_tree(
        crate::child_process::Site::AntigravityCliUsage,
        command,
    )
    .map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            anyhow::anyhow!(tr!(
                "本机未找到 Antigravity CLI（agy），请先安装并在终端完成 agy 登录",
                "Antigravity CLI (agy) wasn't found on this computer. Install agy and sign in first."
            ))
        } else {
            anyhow::anyhow!(tr!(
                "无法启动 Antigravity CLI（agy）查询配额",
                "Couldn't start Antigravity CLI (agy) to query quota"
            ))
        }
    })?;

    let stdout_pipe = tree.child_mut().stdout.take();
    let stderr_pipe = tree.child_mut().stderr.take();
    let stdout_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe {
            let _ = pipe.take(512 * 1024).read_to_end(&mut buf);
        }
        buf
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut sink = Vec::new();
        if let Some(pipe) = stderr_pipe {
            let _ = pipe.take(16 * 1024).read_to_end(&mut sink);
        }
    });

    let status = tree.finish(timeout);
    let stdout = stdout_reader.join().unwrap_or_default();
    let _ = stderr_reader.join();

    let Some(exit) = status else {
        let secs = timeout.as_secs().max(1);
        anyhow::bail!(tr!(
            "调用 agy usage 超时（{secs} 秒），保留上次成功快照",
            "agy usage timed out ({secs}s); keeping the last successful snapshot"
        ));
    };
    if !exit.success() {
        let code = exit.code().unwrap_or(-1);
        anyhow::bail!(tr!(
            "agy usage 执行失败（退出码 {code}），请确认已在终端完成 agy 登录",
            "agy usage exited with status {code}. Make sure agy is signed in."
        ));
    }
    parse_cli_usage_samples(&stdout, chrono::Utc::now().timestamp_millis())
}

fn render_hook_statusline(
    hook: &AntigravityHook,
    input: &[u8],
    style: statusline::Style,
    delegate_timeout: std::time::Duration,
) -> String {
    let metadata = hook.read_metadata();
    let data = serde_json::from_slice::<Value>(input).ok();
    let payload = data
        .as_ref()
        .map(|value| payload_from_input(value, chrono::Utc::now().timestamp_millis()));
    let quota = payload.as_ref().map(quota_parts).unwrap_or_default();
    statusline::render(
        metadata.as_ref(),
        input,
        payload.and_then(|payload| serde_json::to_vec(&payload).ok()),
        &statusline::RenderContent {
            model: statusline::model_name(data.as_ref(), "Antigravity"),
            workspace: statusline::workspace_info(data.as_ref()),
            quota: &quota,
            quota_joiner: " · ",
            style,
        },
        delegate_timeout,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "metrik-antigravity-hook-{label}-{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
            ));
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
    fn install_writes_hook_then_uninstall_restores_agy_settings() {
        let test = TestDirectory::new("roundtrip");
        // agy 实际写出的 settings.json 形状：空 statusLine 骨架 + 其他键。
        fs::write(
            test.path().join("settings.json"),
            r#"{"model":"Gemini 3.8 Flash (Medium)","statusLine":{"type":"","command":"","enabled":true}}"#,
        )
        .unwrap();
        let hook = AntigravityHook::with_dir(test.path().to_path_buf());

        // agy 的空 statusLine 骨架是默认状态，不算冲突，可以直接安装。
        let before = hook.status().unwrap();
        assert!(!before.installed);
        assert!(!before.conflict);

        let status = hook.install().unwrap();
        assert!(status.installed);
        assert!(!status.conflict);
        let settings: Value =
            serde_json::from_str(&fs::read_to_string(test.path().join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(settings["model"], "Gemini 3.8 Flash (Medium)");
        assert!(settings["statusLine"]["command"]
            .as_str()
            .unwrap()
            .ends_with(HOOK_FLAG));
        assert_eq!(settings["statusLine"]["enabled"], true);
        assert!(hook.metadata_path().exists());

        let uninstalled = hook.uninstall().unwrap();
        assert!(!uninstalled.installed);
        let settings: Value =
            serde_json::from_str(&fs::read_to_string(test.path().join("settings.json")).unwrap())
                .unwrap();
        // 空 command 的骨架不是用户命令，卸载时直接移除 statusLine，其他键原样。
        assert!(settings.get("statusLine").is_none());
        assert_eq!(settings["model"], "Gemini 3.8 Flash (Medium)");
        assert!(!hook.metadata_path().exists());
        assert!(!hook.quota_path().exists());
    }

    #[test]
    fn foreign_status_line_is_backed_up_and_chained() {
        let test = TestDirectory::new("chained");
        fs::write(
            test.path().join("settings.json"),
            r#"{"statusLine":{"type":"command","command":"starship prompt","enabled":true}}"#,
        )
        .unwrap();
        let hook = AntigravityHook::with_dir(test.path().to_path_buf());

        let status = hook.install().unwrap();
        assert!(status.installed && status.chained);
        let settings: Value =
            serde_json::from_str(&fs::read_to_string(test.path().join("settings.json")).unwrap())
                .unwrap();
        assert!(settings["statusLine"]["command"]
            .as_str()
            .unwrap()
            .ends_with(HOOK_FLAG));

        let uninstalled = hook.uninstall().unwrap();
        assert!(!uninstalled.installed);
        let settings: Value =
            serde_json::from_str(&fs::read_to_string(test.path().join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(settings["statusLine"]["command"], "starship prompt");
        assert_eq!(settings["statusLine"]["enabled"], true);
    }

    #[test]
    fn status_line_without_command_field_refuses_install() {
        let test = TestDirectory::new("conflict");
        fs::write(
            test.path().join("settings.json"),
            r#"{"statusLine":{"enabled":false}}"#,
        )
        .unwrap();
        let hook = AntigravityHook::with_dir(test.path().to_path_buf());
        assert!(hook.status().unwrap().conflict);
        assert!(hook.install().is_err());
        // 拒绝安装时不得写任何文件。
        assert!(!hook.metadata_path().exists());
    }

    #[test]
    fn quota_payload_normalizes_official_bucket_names() {
        let input: Value = serde_json::from_str(
            r#"{
                "session_id": "abc",
                "model": {"id": "gemini-3-pro", "display_name": "Gemini 3 Pro"},
                "quota": {
                    "gemini-weekly": {
                        "remaining_fraction": 0.9378,
                        "reset_time": "2026-07-06T07:50:32Z",
                        "reset_in_seconds": 560580
                    },
                    "gemini-5h": {
                        "remaining_fraction": 0.5,
                        "reset_in_seconds": 3600
                    }
                }
            }"#,
        )
        .unwrap();
        let now = 1_750_000_000_000;
        let payload = payload_from_input(&input, now);
        let mut windows = payload.windows;
        assert_eq!(windows.len(), 2);
        let weekly = windows.remove("gemini_weekly").unwrap();
        assert!((weekly.remaining_percent - 93.78).abs() < 1e-9);
        assert_eq!(
            weekly.resets_at_ms,
            Some(
                chrono::DateTime::parse_from_rfc3339("2026-07-06T07:50:32Z")
                    .unwrap()
                    .timestamp_millis()
            )
        );
        let five_hour = windows.remove("gemini_5h").unwrap();
        assert!((five_hour.remaining_percent - 50.0).abs() < 1e-9);
        assert_eq!(five_hour.resets_at_ms, Some(now + 3_600_000));
    }

    #[test]
    fn quota_samples_map_hook_file_to_samples() {
        let test = TestDirectory::new("samples");
        let hook = AntigravityHook::with_dir(test.path().to_path_buf());
        assert!(hook.quota_snapshot().unwrap().is_none());
        assert!(hook.status().unwrap().snapshot_error.is_none());

        std::fs::write(hook.quota_path(), b"{").unwrap();
        assert!(matches!(
            hook.quota_snapshot(),
            Err(AntigravitySnapshotError::Invalid)
        ));
        assert!(hook.status().unwrap().snapshot_error.is_some());

        let received = chrono::Utc::now().timestamp_millis();
        let reset = received + 86_400_000;
        let file = QuotaFile {
            received_at_ms: received,
            windows: [(
                "gemini_weekly".to_owned(),
                QuotaWindowSnapshot {
                    remaining_percent: 93.78,
                    resets_at_ms: Some(reset),
                },
            )]
            .into_iter()
            .collect(),
        };
        std::fs::write(hook.quota_path(), serde_json::to_vec(&file).unwrap()).unwrap();

        let samples = hook.quota_snapshot().unwrap().unwrap().samples;
        assert!(hook.status().unwrap().snapshot_error.is_none());
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].adapter_id, "antigravity");
        assert_eq!(samples[0].window_key, "gemini_weekly");
        assert!((samples[0].remaining_percent - 93.78).abs() < 1e-9);
        assert_eq!(samples[0].resets_at_ms, Some(reset));
        assert_eq!(samples[0].collected_at_ms, received);
        assert_eq!(samples[0].source_label, SOURCE_LABEL);
    }

    #[test]
    fn repair_rewrites_a_stale_hook_command() {
        let test = TestDirectory::new("repair");
        // 旧命令的路径分隔符按平台写：Unix 的 Path::file_name 不认反斜杠，
        // basename 识别只在同风格的路径下成立。
        let stale = if cfg!(windows) {
            r"C:\\old\\path\\metrik.exe"
        } else {
            "/old/path/metrik"
        };
        let settings = format!(
            r#"{{"statusLine":{{"type":"command","command":"{stale} --antigravity-hook","enabled":true}}}}"#
        );
        fs::write(test.path().join("settings.json"), settings).unwrap();
        let hook = AntigravityHook::with_dir(test.path().to_path_buf());
        // 命令指向别的 metrik 路径：仍认作我们的（basename 匹配），自愈会改写。
        assert!(hook.status().unwrap().installed);
        assert!(hook.repair().unwrap());
        let settings: Value =
            serde_json::from_str(&fs::read_to_string(test.path().join("settings.json")).unwrap())
                .unwrap();
        let expected = hook.hook_command().unwrap();
        assert_eq!(settings["statusLine"]["command"], expected);
        // 健康状态下不再写盘。
        assert!(!hook.repair().unwrap());
    }

    #[test]
    fn statusline_text_uses_prettified_window_labels() {
        let file = QuotaFile {
            received_at_ms: 0,
            windows: [
                (
                    "gemini_weekly".to_owned(),
                    QuotaWindowSnapshot {
                        remaining_percent: 93.78,
                        resets_at_ms: None,
                    },
                ),
                (
                    "gemini_5h".to_owned(),
                    QuotaWindowSnapshot {
                        remaining_percent: 88.0,
                        resets_at_ms: None,
                    },
                ),
            ]
            .into_iter()
            .collect(),
        };
        let parts = quota_parts(&file);
        let formatted = statusline::format_quota(&parts, " · ", statusline::Style::PLAIN);
        assert_eq!(formatted, "Gemini 5h 88% · Gemini 每周 94%");
    }

    #[test]
    fn hook_statusline_renders_project_directory_branch_and_ansi_colors() {
        let test = TestDirectory::new("render");
        let hook = AntigravityHook::with_dir(test.path().to_path_buf());
        hook.install().unwrap();

        let payload = br#"{
            "model": {"display_name": "Gemini 4 Carbon (High)"},
            "workspace": {
                "current_dir": "F:\\OneDrive\\19-\u793a\u4f8b\u8bfe\u9898\u6587\u6863",
                "project_dir": "F:\\OneDrive\\19-\u793a\u4f8b\u8bfe\u9898\u6587\u6863"
            },
            "vcs": {"branch": "master", "dirty": true},
            "quota": {
                "3p-5h": {"remaining_fraction": 1.0},
                "3p-weekly": {"remaining_fraction": 1.0},
                "gemini-5h": {"remaining_fraction": 0.90},
                "gemini-weekly": {"remaining_fraction": 0.97}
            }
        }"#;

        let plain = render_hook_statusline(
            &hook,
            payload,
            statusline::Style::PLAIN,
            std::time::Duration::from_secs(1),
        );
        assert_eq!(
            plain,
            "Gemini 4 Carbon (High) | 19-示例课题文档 (master*) | 3p 5h 100% · 3p 每周 100% · Gemini 5h 90% · Gemini 每周 97%"
        );

        let colored = render_hook_statusline(
            &hook,
            payload,
            statusline::Style::ANSI,
            std::time::Duration::from_secs(1),
        );
        assert!(colored.contains("\x1b[94mGemini 4 Carbon (High)\x1b[0m"));
        assert!(colored.contains("\x1b[36m19-示例课题文档\x1b[0m"));
        assert!(colored.contains("\x1b[32m(master\x1b[91m*\x1b[32m)\x1b[0m"));
        assert!(hook.quota_path().exists());
    }

    #[test]
    fn cli_usage_json_parses_groups_buckets_and_labels_cli_source_separately() {
        let now_ms = 1_796_976_000_000_i64;
        let reset_iso = chrono::DateTime::from_timestamp_millis(now_ms + 7_200_000)
            .unwrap()
            .to_rfc3339();
        let raw = format!(
            r#"{{
                "command": {{
                    "data": {{
                        "description": "Google AI Ultra",
                        "groups": [
                            {{
                                "name": "Gemini Models",
                                "buckets": [
                                    {{
                                        "id": "gemini-5h",
                                        "name": "Gemini 5h",
                                        "remaining_fraction": 1.0,
                                        "reset_time": "{reset_iso}"
                                    }},
                                    {{
                                        "id": "gemini-weekly",
                                        "name": "Gemini Weekly",
                                        "remaining_fraction": 0.4796,
                                        "reset_time": "{reset_iso}"
                                    }},
                                    {{
                                        "id": "disabled-pool",
                                        "name": "Disabled",
                                        "disabled": true,
                                        "remaining_fraction": 0.25
                                    }},
                                    {{
                                        "id": "credits-only",
                                        "name": "Credits",
                                        "remaining_amount": 500.0
                                    }}
                                ]
                            }},
                            {{
                                "name": "Claude and GPT Models",
                                "buckets": [
                                    {{
                                        "id": "3p-5h",
                                        "name": "3p 5h",
                                        "remaining_fraction": 0.0,
                                        "reset_time": "{reset_iso}"
                                    }}
                                ]
                            }}
                        ]
                    }}
                }}
            }}"#
        );

        let samples = parse_cli_usage_samples(raw.as_bytes(), now_ms).unwrap();
        assert_eq!(samples.len(), 3);
        assert_eq!(samples[0].window_key, "3p_5h");
        assert!((samples[0].remaining_percent - 0.0).abs() < 1e-9);
        assert_eq!(samples[0].source_label, CLI_USAGE_SOURCE_LABEL);
        assert_eq!(samples[0].quality, "official_snapshot");
        assert_eq!(samples[1].window_key, "gemini_5h");
        assert!((samples[1].remaining_percent - 100.0).abs() < 1e-9);
        assert_eq!(samples[2].window_key, "gemini_weekly");
        assert!((samples[2].remaining_percent - 47.96).abs() < 1e-6);
        assert_eq!(samples[2].resets_at_ms, Some(now_ms + 7_200_000));
    }

    #[test]
    fn fetch_cli_usage_samples_handles_process_success_and_timeout_cleanup() {
        let payload = r#"{"command":{"data":{"groups":[{"name":"Gemini","buckets":[{"id":"gemini-5h","name":"Gemini 5h","remaining_fraction":0.82}]}]}}}"#;
        let mut ok_cmd = if cfg!(windows) {
            let mut cmd = std::process::Command::new("powershell.exe");
            cmd.args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!("Write-Output '{payload}'"),
            ]);
            cmd
        } else {
            let mut cmd = std::process::Command::new("sh");
            cmd.args(["-c", &format!("printf '%s\\n' '{payload}'")]);
            cmd
        };
        let samples =
            fetch_cli_usage_samples_with(&mut ok_cmd, std::time::Duration::from_secs(10)).unwrap();
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].window_key, "gemini_5h");
        assert!((samples[0].remaining_percent - 82.0).abs() < 1e-9);
        assert_eq!(samples[0].source_label, CLI_USAGE_SOURCE_LABEL);

        let mut slow_cmd = if cfg!(windows) {
            let mut cmd = std::process::Command::new("PING.EXE");
            cmd.args(["-n", "30", "127.0.0.1"]);
            cmd
        } else {
            let mut cmd = std::process::Command::new("sleep");
            cmd.arg("30");
            cmd
        };
        let err =
            fetch_cli_usage_samples_with(&mut slow_cmd, std::time::Duration::from_millis(200))
                .unwrap_err();
        assert!(err.to_string().contains("agy usage"));
    }
}
