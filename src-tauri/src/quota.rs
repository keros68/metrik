//! 官方额度来源的统一取数层。
//!
//! 此前每家厂商都在 `engine::build_snapshot` 里单独硬接：Codex 走 app-server、
//! Claude 走 OAuth 再回落 statusLine 钩子、GLM/Kimi/Qoder/WorkBuddy 走 HTTP。
//! 三段代码形状相同却各写一遍，加一家厂商的成本是"再改一次 engine 的取数
//! 流程"——这才是覆盖面上不去的结构性原因。
//!
//! 这里把共同形状抽出来：声明缓存节奏与超时（各家限流策略不同，故随 provider
//! 声明而非写死），实现一个 `fetch`，在 `registry()` 里列一行。engine 只调
//! `refresh_all`。
//!
//! 落库语义对所有来源一致，且不得放宽：**拿到窗口才整体替换该 adapter 的行**
//! ——来源里消失的窗口（如套餐变更后没有 5 小时窗）不得滞留冒充当前额度；
//! 拿不到就保留旧行（会随时效在展示层变陈旧），绝不写零值或估算。

use crate::adapters;
use crate::app_server;
use crate::claude_hook::ClaudeHook;
use crate::claude_oauth::{self, ClaudeOauth};
use crate::coding_quota;
use crate::domain::{CollectionSelection, QuotaSample};
use crate::storage;
use anyhow::{Context, Result};
use rusqlite::Connection;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 缓存节奏与单次取数超时。
#[derive(Clone, Copy)]
pub struct QuotaPolicy {
    /// 拿到窗口后多久内不再重拉。
    fresh_ttl: Duration,
    /// 拉空或失败后多久内不再重试（限流友好）。
    empty_ttl: Duration,
    timeout: Duration,
}

impl QuotaPolicy {
    const fn new(fresh_secs: u64, empty_secs: u64, timeout_secs: u64) -> Self {
        Self {
            fresh_ttl: Duration::from_secs(fresh_secs),
            empty_ttl: Duration::from_secs(empty_secs),
            timeout: Duration::from_secs(timeout_secs),
        }
    }
}

/// 一次取数的结果。`samples` 为空不算错误——多数来源在没有凭据时就是空。
pub struct QuotaOutcome {
    pub samples: Vec<QuotaSample>,
    /// 失败原因；只有声明要留档的 provider 会被上层记下来。
    pub failure: Option<QuotaFailure>,
}

/// 取数失败：原始错误留给留档方按类型存原因代码，解引用得到失败当时的文字。
pub struct QuotaFailure {
    message: String,
    error: anyhow::Error,
}

impl From<anyhow::Error> for QuotaFailure {
    fn from(error: anyhow::Error) -> Self {
        Self {
            message: error.to_string(),
            error,
        }
    }
}

impl std::ops::Deref for QuotaFailure {
    type Target = str;

    fn deref(&self) -> &str {
        &self.message
    }
}

/// 取数前从账本读出的开关快照。provider 不直接碰数据库——落库与设置读写
/// 都留在这一层，provider 只负责"从外部拿到窗口"。
pub struct ProviderEnv {
    settings: HashMap<String, String>,
}

impl ProviderEnv {
    pub fn load(connection: &Connection) -> Result<Self> {
        let mut statement = connection
            .prepare("SELECT key, value FROM app_setting")
            .context("failed to prepare app_setting query")?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .context("failed to read app_setting")?;
        let mut settings = HashMap::new();
        for row in rows {
            let (key, value) = row.context("failed to read an app_setting row")?;
            settings.insert(key, value);
        }
        Ok(Self { settings })
    }

    fn flag(&self, key: &str) -> bool {
        self.settings.get(key).map(String::as_str) == Some("1")
    }
}

pub trait QuotaProvider: Send + Sync {
    /// 写入 `quota_snapshot` 用的 adapter_id。
    fn adapter_id(&self) -> &'static str;

    fn policy(&self) -> QuotaPolicy;

    /// 主来源的前置条件（开关、凭据、可执行文件）。false 时不发起拉取，
    /// 直接走 `fallback`。
    fn is_available(&self, _env: &ProviderEnv) -> bool {
        true
    }

    fn fetch(&self, timeout: Duration) -> Result<Vec<QuotaSample>>;

    /// 主来源拿不到时的本地兜底，例如 Claude 的 statusLine 钩子文件。
    /// 读本地文件，成本可忽略，故不进缓存。
    fn fallback(&self) -> Vec<QuotaSample> {
        Vec::new()
    }

    /// 失败原因是否留档给用户看。默认不留：多数来源在没配凭据时失败是常态，
    /// 留档只会制造噪声。Claude 直连是例外——它是用户显式开启的，失败必须
    /// 有交代。
    fn record_failure(&self, _connection: &Connection, _error: &anyhow::Error) -> Result<()> {
        Ok(())
    }

    fn clear_failure(&self, _connection: &Connection) -> Result<()> {
        Ok(())
    }
}

/// adapter 每次快照都重建，故缓存不能放 provider 里，必须由调用方跨快照持有。
pub type QuotaCache = Mutex<HashMap<&'static str, (Instant, String, Vec<QuotaSample>)>>;

// Only a digest is stored locally; raw account identifiers stay in their source.
fn account_scope(adapter: &str) -> String {
    if adapter == "deepseek" {
        return match coding_quota::read_deepseek_key() {
            Ok(Some(key)) => crate::domain::stable_hash(&key),
            Ok(None) => "automatic".into(),
            Err(_) => "unreadable".into(),
        };
    }
    let home = dirs::home_dir().unwrap_or_default();
    let (path, pointers) = match adapter {
        "codex" => (
            std::env::var_os("CODEX_HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| home.join(".codex"))
                .join("auth.json"),
            vec!["/tokens/account_id", "/OPENAI_API_KEY"],
        ),
        "claude" => {
            if let Ok(token) = std::env::var("CLAUDE_CODE_OAUTH_TOKEN") {
                if !token.trim().is_empty() {
                    return crate::domain::stable_hash(&token);
                }
            }
            let path = std::env::var_os("CLAUDE_CONFIG_DIR")
                .map(|dir| std::path::PathBuf::from(dir).join(".claude.json"))
                .unwrap_or_else(|| home.join(".claude.json"));
            (
                path,
                vec![
                    "/oauthAccount/accountUuid",
                    "/oauthAccount/organizationUuid",
                ],
            )
        }
        _ => return "default".into(),
    };
    let value = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let identity: Vec<_> = pointers
        .iter()
        .filter_map(|pointer| {
            value
                .as_ref()?
                .pointer(pointer)?
                .as_str()
                .filter(|s| !s.is_empty())
        })
        .collect();
    crate::domain::stable_hash(&serde_json::to_string(&identity).unwrap_or_default())
}

fn accept_scope(connection: &Connection, adapter: &str, scope: &str) -> Result<i64> {
    let key = format!("quota_scope_{adapter}");
    let since_key = format!("quota_scope_since_{adapter}");
    let previous = storage::get_app_setting(connection, &key)?;
    if previous.as_deref() != Some(scope) {
        let tx = connection.unchecked_transaction()?;
        // Existing DeepSeek balances were already fetched in automatic mode.
        if !(adapter == "deepseek" && scope == "automatic" && previous.is_none()) {
            tx.execute(
                "DELETE FROM quota_snapshot WHERE adapter_id = ?1",
                [adapter],
            )?;
        }
        storage::set_app_setting(&tx, &key, scope)?;
        let since = if previous.is_some() {
            chrono::Utc::now().timestamp_millis()
        } else {
            0
        };
        storage::set_app_setting(&tx, &since_key, &since.to_string())?;
        tx.commit()?;
    }
    Ok(storage::get_app_setting(connection, &since_key)?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0))
}

pub fn registry() -> Vec<Box<dyn QuotaProvider>> {
    let mut providers: Vec<Box<dyn QuotaProvider>> = vec![
        Box::new(AntigravityQuota),
        Box::new(CodexQuota),
        Box::new(ClaudeQuota),
        Box::new(GrokQuota),
        Box::new(GrokBotQuota),
        Box::new(CursorQuota),
    ];
    for (adapter_id, fetch) in [
        (
            "zcode",
            coding_quota::fetch_zcode_quota as fn(Duration) -> Result<Vec<QuotaSample>>,
        ),
        ("kimi", coding_quota::fetch_kimi_quota),
        ("kimiwork", coding_quota::fetch_kimiwork_quota),
        ("qoder", coding_quota::fetch_qoder_quota),
        ("workbuddy", coding_quota::fetch_workbuddy_quota),
        // OpenCode Go 套餐配额挂在 opencode 卡片（该卡同时有本地用量 adapter）。
        ("opencode", coding_quota::fetch_opencode_go_quota),
        // DeepSeek 是配额-only：只拉官方余额，没有本地日志来源。
        ("deepseek", coding_quota::fetch_deepseek_quota),
    ] {
        providers.push(Box::new(HttpQuota { adapter_id, fetch }));
    }
    providers
}

/// 官方配额来自 Antigravity CLI 的 statusLine 快照文件。
struct AntigravityQuota;

impl QuotaProvider for AntigravityQuota {
    fn adapter_id(&self) -> &'static str {
        "antigravity"
    }

    fn policy(&self) -> QuotaPolicy {
        QuotaPolicy::new(0, 0, 0)
    }

    fn fetch(&self, _timeout: Duration) -> Result<Vec<QuotaSample>> {
        Ok(crate::antigravity_hook::AntigravityHook::detected().quota_samples())
    }
}

/// Grok Build：本地统一日志里的 credits 快照（非网络 live）。
/// 日志由 Grok CLI 在会话中自行写入；Metrik 只读尾部，不碰 OAuth。
struct GrokQuota;

impl QuotaProvider for GrokQuota {
    fn adapter_id(&self) -> &'static str {
        "grok"
    }

    fn policy(&self) -> QuotaPolicy {
        // 本地文件读取便宜；日志可能数分钟才刷新一次，fresh 不必太短。
        QuotaPolicy::new(120, 300, 2)
    }

    fn is_available(&self, _env: &ProviderEnv) -> bool {
        adapters::grok_home_exists()
    }

    fn fetch(&self, _timeout: Duration) -> Result<Vec<QuotaSample>> {
        // 环境变量在这里解析一次；适配器本体接根目录参数，测试不碰全局状态。
        adapters::fetch_grok_quota_snapshot(&adapters::grok_home())
    }
}

/// Grok Bot：账号级统一额度池（SuperGrok / Grok Bot / 新版 Cursor 共用）。
/// Grok Bot 不在本地写逐轮 usage，桌面端用 Cursor 账号调官方仪表盘接口；
/// 这里只读复刻：解密它自己存的 safeStorage 凭据、发一次只读请求。
/// 与 Cursor 用量同款的默认关闭开关，凭据只在内存中用于当次请求。
struct GrokBotQuota;

impl QuotaProvider for GrokBotQuota {
    fn adapter_id(&self) -> &'static str {
        "grokbot"
    }

    fn policy(&self) -> QuotaPolicy {
        // opt-in 网络来源，自动请求频率与 Cursor 套餐余量一致。
        QuotaPolicy::new(300, 300, 6)
    }

    fn is_available(&self, env: &ProviderEnv) -> bool {
        env.flag(adapters::GROKBOT_QUOTA_SETTING_KEY) && adapters::grokbot_signed_in()
    }

    fn fetch(&self, timeout: Duration) -> Result<Vec<QuotaSample>> {
        adapters::fetch_grokbot_quota(timeout)
    }
}

/// Cursor：套餐余量取自 cursor.com 仪表盘，要用 Cursor 本机的登录会话，
/// 与 Cursor 用量共用同一个默认关闭的开关。仪表盘按小时聚合，不必频繁重拉。
struct CursorQuota;

impl QuotaProvider for CursorQuota {
    fn adapter_id(&self) -> &'static str {
        "cursor"
    }

    fn policy(&self) -> QuotaPolicy {
        QuotaPolicy::new(300, 300, 6)
    }

    fn is_available(&self, env: &ProviderEnv) -> bool {
        env.flag(adapters::CURSOR_USAGE_SETTING_KEY) && adapters::cursor_state_db().exists()
    }

    fn fetch(&self, timeout: Duration) -> Result<Vec<QuotaSample>> {
        adapters::fetch_cursor_plan_quota(timeout)
    }
}

/// 取数并落库。engine 只调这一个。
/// 先在单连接上读取一次设置与账号作用域，再并行发起到期的外部取数（锁不跨网络 I/O），
/// 最后回到单连接校验作用域未变并批量落库。
pub fn refresh_all(
    connection: &Connection,
    cache: &QuotaCache,
    force: bool,
    selection: &CollectionSelection,
) -> Result<()> {
    let providers = registry();
    let env = ProviderEnv::load(connection)?;
    let mut prepared = Vec::with_capacity(providers.len());
    if let Ok(mut guard) = cache.lock() {
        guard.retain(|id, _| selection.refreshes_quota(id));
    }

    for provider in &providers {
        let provider = provider.as_ref();
        if !selection.refreshes_quota(provider.adapter_id()) {
            continue;
        }
        let scope = account_scope(provider.adapter_id());
        let since = if matches!(provider.adapter_id(), "codex" | "claude" | "deepseek") {
            accept_scope(connection, provider.adapter_id(), &scope)?
        } else {
            0
        };
        if since > 0 {
            connection.execute(
                "DELETE FROM quota_snapshot WHERE adapter_id = ?1 AND collected_at_ms < ?2",
                rusqlite::params![provider.adapter_id(), since],
            )?;
        }
        let available = provider.is_available(&env);
        let cache_scope = format!("{scope}:{available}");
        prepared.push((provider, scope, since, available, cache_scope));
    }

    let outcomes: Vec<QuotaOutcome> = std::thread::scope(|thread_scope| {
        let mut handles = Vec::with_capacity(prepared.len());
        for &(provider, _, _, available, ref cache_scope) in &prepared {
            if available {
                let cache_scope = cache_scope.as_str();
                handles.push(Some(
                    thread_scope.spawn(move || cached_fetch(cache, provider, force, cache_scope)),
                ));
            } else {
                handles.push(None);
            }
        }
        handles
            .into_iter()
            .map(|handle| match handle {
                Some(join) => join.join().unwrap_or(QuotaOutcome {
                    samples: Vec::new(),
                    failure: None,
                }),
                None => QuotaOutcome {
                    samples: Vec::new(),
                    failure: None,
                },
            })
            .collect()
    });

    let post_env = ProviderEnv::load(connection)?;
    let settings_changed = post_env.settings != env.settings;

    for ((provider, scope, since, _, _), outcome) in prepared.into_iter().zip(outcomes) {
        let mut samples = outcome.samples;
        if samples.is_empty() {
            samples = provider.fallback();
        }
        samples.retain(|sample| sample.collected_at_ms >= since);
        // Reject a request that outlived an account switch or settings edit.
        let current_scope = account_scope(provider.adapter_id());
        if current_scope != scope || settings_changed {
            if current_scope != scope {
                accept_scope(connection, provider.adapter_id(), &current_scope)?;
            }
            if let Ok(mut guard) = cache.lock() {
                guard.remove(provider.adapter_id());
            }
            continue;
        }
        match &outcome.failure {
            Some(failure) => provider.record_failure(connection, &failure.error)?,
            None if !samples.is_empty() => provider.clear_failure(connection)?,
            None => {}
        }
        if samples.is_empty() {
            continue;
        }
        replace_samples(connection, provider.adapter_id(), &samples)?;
    }
    prune_unmanaged_quota_rows(connection)?;
    Ok(())
}

fn replace_samples(connection: &Connection, adapter: &str, samples: &[QuotaSample]) -> Result<()> {
    let tx = connection.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM quota_snapshot WHERE adapter_id = ?1",
        [adapter],
    )?;
    for sample in samples {
        storage::upsert_quota(&tx, sample)?;
    }
    tx.commit()?;
    Ok(())
}

pub fn apply_deepseek_configuration(
    connection: &Connection,
    cache: &QuotaCache,
    verified: Option<Vec<QuotaSample>>,
) -> Result<()> {
    let scope = account_scope("deepseek");
    let since = accept_scope(connection, "deepseek", &scope)?;
    let Some(mut samples) = verified else {
        if let Ok(mut guard) = cache.lock() {
            guard.remove("deepseek");
        }
        return Ok(());
    };
    for sample in &mut samples {
        sample.collected_at_ms = sample.collected_at_ms.max(since);
    }
    replace_samples(connection, "deepseek", &samples)?;
    if let Ok(mut guard) = cache.lock() {
        guard.insert(
            "deepseek",
            (Instant::now(), format!("{scope}:true"), samples),
        );
    }
    Ok(())
}

/// 清除注册表已不存在的 adapter 的残留配额行。来源被移除后（如 pi 额度源、
/// Qwen Token Plan 的控制台 cookie 源），旧版本写入的行若不清理，卡片/胶囊会继续显示一个不再有来源的配额。
/// 只删“不再有 provider”的 adapter；仍在注册表里的（含 kimiwork 这类内部源）
/// 即使本轮拉空也保留旧行（陈旧展示由展示层负责）。
pub fn prune_unmanaged_quota_rows(connection: &Connection) -> Result<()> {
    let managed: Vec<&str> = registry().iter().map(|p| p.adapter_id()).collect();
    let placeholders = vec!["?"; managed.len()].join(",");
    let sql = format!("DELETE FROM quota_snapshot WHERE adapter_id NOT IN ({placeholders})");
    let mut statement = connection.prepare(&sql)?;
    statement.execute(rusqlite::params_from_iter(managed))?;
    Ok(())
}

/// 按 provider 的节奏取数并跨快照缓存。`force`（手动刷新）跳过新鲜缓存立即
/// 重拉；失败路径与常规一致——写入空哨兵、保留库中旧行，绝不因强制刷新而删数据。
/// 注意：缓存锁只在读写内存槽位时短暂持有，绝不跨 `provider.fetch()` 网络阻塞。
fn cached_fetch(
    cache: &QuotaCache,
    provider: &dyn QuotaProvider,
    force: bool,
    scope: &str,
) -> QuotaOutcome {
    let policy = provider.policy();
    if !force {
        let Ok(guard) = cache.lock() else {
            // 锁中毒只可能来自别处的 panic，此时当作"这次没数据"：保留库中旧行，
            // 也不拿一句内部错误去污染用户能看到的失败记录。
            return QuotaOutcome {
                samples: Vec::new(),
                failure: None,
            };
        };
        if let Some((captured, cached_scope, cached)) = guard.get(provider.adapter_id()) {
            let ttl = if cached.is_empty() {
                policy.empty_ttl
            } else {
                policy.fresh_ttl
            };
            if cached_scope == scope && captured.elapsed() < ttl {
                return QuotaOutcome {
                    samples: cached.clone(),
                    failure: None,
                };
            }
        }
    } else if cache.lock().is_err() {
        return QuotaOutcome {
            samples: Vec::new(),
            failure: None,
        };
    }

    match provider.fetch(policy.timeout) {
        Ok(samples) => {
            if let Ok(mut guard) = cache.lock() {
                guard.insert(
                    provider.adapter_id(),
                    (Instant::now(), scope.to_owned(), samples.clone()),
                );
            }
            QuotaOutcome {
                samples,
                failure: None,
            }
        }
        Err(error) => {
            // 来源不可用时不该让每次周期性刷新都付一次完整超时，空哨兵用更长的 TTL。
            if let Ok(mut guard) = cache.lock() {
                guard.insert(
                    provider.adapter_id(),
                    (Instant::now(), scope.to_owned(), Vec::new()),
                );
            }
            QuotaOutcome {
                samples: Vec::new(),
                failure: Some(error.into()),
            }
        }
    }
}

/// Codex：本机 ChatGPT / Codex app-server 是权威来源。它是本地进程，
/// 比走网络的几家更快也更值得频繁重试，故 TTL 与超时都更短。
struct CodexQuota;

impl QuotaProvider for CodexQuota {
    fn adapter_id(&self) -> &'static str {
        "codex"
    }

    fn policy(&self) -> QuotaPolicy {
        QuotaPolicy::new(60, 240, 4)
    }

    fn is_available(&self, _env: &ProviderEnv) -> bool {
        app_server::codex_may_be_signed_in()
    }

    fn fetch(&self, timeout: Duration) -> Result<Vec<QuotaSample>> {
        app_server::read_codex_quota(timeout)
    }
}

/// Claude：statusLine 钩子是默认来源。用户显式开启 OAuth 备选后才查询
/// 账户级合并额度（含网页版消耗）；拉取失败时仍回落到钩子文件。
struct ClaudeQuota;

impl QuotaProvider for ClaudeQuota {
    fn adapter_id(&self) -> &'static str {
        "claude"
    }

    fn policy(&self) -> QuotaPolicy {
        // OAuth 是风险自担的备选来源，降低自动请求频率；手动刷新仍绕过 TTL。
        QuotaPolicy::new(300, 300, 6)
    }

    fn is_available(&self, env: &ProviderEnv) -> bool {
        env.flag(claude_oauth::SETTING_KEY)
    }

    fn fetch(&self, timeout: Duration) -> Result<Vec<QuotaSample>> {
        ClaudeOauth::detected().fetch_quota_samples(timeout)
    }

    fn fallback(&self) -> Vec<QuotaSample> {
        ClaudeHook::detected().quota_samples()
    }

    fn record_failure(&self, connection: &Connection, error: &anyhow::Error) -> Result<()> {
        claude_oauth::record_error(connection, error)
    }

    fn clear_failure(&self, connection: &Connection) -> Result<()> {
        claude_oauth::clear_failure(connection)
    }
}

/// 走网络的官方配额（GLM / Kimi / Qoder / WorkBuddy / OpenCode Go / DeepSeek）：
/// 一次实时 GET，凭据由各自的 fetch 自行从本机配置读取，没有凭据时返回错误而不是零值。
struct HttpQuota {
    adapter_id: &'static str,
    fetch: fn(Duration) -> Result<Vec<QuotaSample>>,
}

impl QuotaProvider for HttpQuota {
    fn adapter_id(&self) -> &'static str {
        self.adapter_id
    }

    fn policy(&self) -> QuotaPolicy {
        QuotaPolicy::new(120, 300, 6)
    }

    fn fetch(&self, timeout: Duration) -> Result<Vec<QuotaSample>> {
        (self.fetch)(timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory_ledger() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        connection
    }

    #[test]
    fn account_switch_removes_only_that_accounts_quota_rows() {
        let db = memory_ledger();
        accept_scope(&db, "codex", "a").unwrap();
        db.execute(
            "INSERT INTO quota_snapshot VALUES ('codex','primary',5,NULL,1,'official_live','test')",
            [],
        )
        .unwrap();
        db.execute("INSERT INTO quota_snapshot VALUES ('claude','primary',50,NULL,1,'official_live','test')", []).unwrap();
        accept_scope(&db, "codex", "a").unwrap();
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM quota_snapshot", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert!(accept_scope(&db, "codex", "b").unwrap() > 0);
        assert_eq!(
            db.query_row("SELECT adapter_id FROM quota_snapshot", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "claude"
        );
    }

    #[test]
    fn deepseek_scope_preserves_unmodified_automatic_balances_and_clears_on_account_changes() {
        let db = memory_ledger();
        let store_balance = || {
            db.execute("INSERT INTO quota_snapshot VALUES ('deepseek','balance_cny',18,NULL,1,'official_live','test')", []).unwrap();
        };
        let balance_count = || {
            db.query_row(
                "SELECT COUNT(*) FROM quota_snapshot WHERE adapter_id='deepseek'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        store_balance();
        accept_scope(&db, "deepseek", "automatic").unwrap();
        assert_eq!(balance_count(), 1);
        accept_scope(&db, "deepseek", "explicit-key-digest").unwrap();
        assert_eq!(balance_count(), 0);
        store_balance();
        accept_scope(&db, "deepseek", "automatic").unwrap();
        assert_eq!(balance_count(), 0);
    }

    #[test]
    fn prune_removes_rows_of_removed_quota_sources_only() {
        use crate::domain::QuotaSample;
        let connection = memory_ledger();
        // pi 曾是配额源（0.17.1）、Qwen 控制台 cookie 源后来也移除；
        // kimiwork 仍在注册表。
        for adapter in ["pi", "qwen", "kimiwork"] {
            storage::upsert_quota(
                &connection,
                &QuotaSample {
                    adapter_id: adapter,
                    window_key: "five_hour".into(),
                    remaining_percent: 99.0,
                    resets_at_ms: None,
                    collected_at_ms: 0,
                    source_label: "x".into(),
                    quality: "official_live",
                },
            )
            .unwrap();
        }
        prune_unmanaged_quota_rows(&connection).unwrap();
        let left: Vec<String> = {
            let mut s = connection
                .prepare("SELECT adapter_id FROM quota_snapshot ORDER BY adapter_id")
                .unwrap();
            s.query_map([], |row| row.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert_eq!(
            left,
            vec!["kimiwork".to_string()],
            "pi 与 qwen 残留应被清除、kimiwork 保留"
        );
    }

    #[test]
    fn registry_covers_every_quota_adapter_exactly_once() {
        let mut ids: Vec<&str> = registry()
            .iter()
            .map(|provider| provider.adapter_id())
            .collect();
        let before = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), before, "两个 provider 写了同一个 adapter_id");
        assert_eq!(
            ids,
            vec![
                "antigravity",
                "claude",
                "codex",
                "cursor",
                "deepseek",
                "grok",
                "grokbot",
                "kimi",
                "kimiwork",
                "opencode",
                "qoder",
                "workbuddy",
                "zcode"
            ]
        );
    }

    #[test]
    fn env_reads_the_opt_in_flag_as_written() {
        let connection = memory_ledger();
        let env = ProviderEnv::load(&connection).unwrap();
        assert!(!env.flag(claude_oauth::SETTING_KEY));

        storage::set_app_setting(&connection, claude_oauth::SETTING_KEY, "1").unwrap();
        assert!(ProviderEnv::load(&connection)
            .unwrap()
            .flag(claude_oauth::SETTING_KEY));

        // 关闭写的是 "0"，不是删除键——不能把它也当成开启。
        storage::set_app_setting(&connection, claude_oauth::SETTING_KEY, "0").unwrap();
        assert!(!ProviderEnv::load(&connection)
            .unwrap()
            .flag(claude_oauth::SETTING_KEY));
    }

    /// Claude 直连是用户显式开启的来源，未开启时不该发起拉取——否则会把
    /// 一条"没有凭据"的失败记录摆到用户面前。
    #[test]
    fn claude_primary_waits_for_the_opt_in_flag() {
        let connection = memory_ledger();
        let env = ProviderEnv::load(&connection).unwrap();
        assert!(!ClaudeQuota.is_available(&env));

        storage::set_app_setting(&connection, claude_oauth::SETTING_KEY, "1").unwrap();
        let env = ProviderEnv::load(&connection).unwrap();
        assert!(ClaudeQuota.is_available(&env));

        // Codex 不看设置开关，只看本机有没有它的数据目录。
        assert_eq!(
            CodexQuota.is_available(&env),
            app_server::codex_may_be_signed_in()
        );
    }

    #[test]
    fn a_fresh_cache_entry_short_circuits_the_fetch() {
        struct Counting {
            calls: std::sync::atomic::AtomicUsize,
        }
        impl QuotaProvider for Counting {
            fn adapter_id(&self) -> &'static str {
                "codex"
            }
            fn policy(&self) -> QuotaPolicy {
                QuotaPolicy::new(60, 240, 4)
            }
            fn fetch(&self, _timeout: Duration) -> Result<Vec<QuotaSample>> {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(anyhow::anyhow!("来源不可用"))
            }
        }

        let provider = Counting {
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let cache: QuotaCache = Mutex::new(HashMap::new());

        // 第一次真的去拉，失败原因如实带回。
        let first = cached_fetch(&cache, &provider, false, "account-a");
        assert!(first.samples.is_empty());
        assert_eq!(first.failure.as_deref(), Some("来源不可用"));

        // 空哨兵在 TTL 内挡住重拉，且不再报错——上一条记录继续有效。
        let second = cached_fetch(&cache, &provider, false, "account-a");
        assert!(second.failure.is_none());
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // force 跳过缓存，立即重试。
        let third = cached_fetch(&cache, &provider, true, "account-a");
        assert_eq!(third.failure.as_deref(), Some("来源不可用"));
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        cached_fetch(&cache, &provider, false, "account-b");
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn cached_fetch_releases_cache_lock_during_network_io() {
        use std::sync::Barrier;

        struct Blocking<'a> {
            id: &'static str,
            barrier: &'a Barrier,
        }
        impl QuotaProvider for Blocking<'_> {
            fn adapter_id(&self) -> &'static str {
                self.id
            }
            fn policy(&self) -> QuotaPolicy {
                QuotaPolicy::new(60, 240, 4)
            }
            fn fetch(&self, _timeout: Duration) -> Result<Vec<QuotaSample>> {
                // 若 cached_fetch 持锁调用 fetch，两个线程会在 barrier 处死锁。
                self.barrier.wait();
                Ok(Vec::new())
            }
        }

        let cache: QuotaCache = Mutex::new(HashMap::new());
        let barrier = Barrier::new(2);
        let a = Blocking {
            id: "codex",
            barrier: &barrier,
        };
        let b = Blocking {
            id: "claude",
            barrier: &barrier,
        };
        std::thread::scope(|s| {
            let ha = s.spawn(|| cached_fetch(&cache, &a, false, "s"));
            let hb = s.spawn(|| cached_fetch(&cache, &b, false, "s"));
            assert!(ha.join().unwrap().failure.is_none());
            assert!(hb.join().unwrap().failure.is_none());
        });
    }
}
