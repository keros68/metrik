use crate::adapters::{
    AgentAdapter, AicrossAdapter, AntigravityAdapter, ClaudeAdapter, CodexAdapter, CursorAdapter,
    DshAdapter, GrokAdapter, HermesAdapter, KimiAdapter, MinimaxAdapter, OpencodeAdapter,
    PiAdapter, ScanDiagnostics, SourceCandidate, WorkbuddyAdapter, ZcodeAdapter,
    CURSOR_USAGE_SETTING_KEY,
};
#[cfg(test)]
use crate::claude_hook;
use crate::claude_oauth;
use crate::detect;
use crate::domain::ProjectReportRow;
use crate::domain::{
    stable_hash, AgentCost, AgentQuotaView, AgentReportRow, AgentSummary, CollectionSelection,
    CostSeriesPoint, CostSummary, DayUsage, IndexingView, ModelRequestTiming, ModelSummary,
    ProjectSummary, QuotaView, SeriesPoint, SessionSummary, SourceView, SyncView, TimingMetric,
    UsageProjects, UsageReport, UsageSessions, UsageSnapshot, AGENT_IDS,
};
use crate::i18n::{self, Lang};
use crate::pricing;
use crate::projects::{self, ProjectResolver, Resolution};
use crate::quota;
use crate::storage;
use crate::sync;
use anyhow::{Context, Result};
use chrono::{Datelike, Duration, Local, NaiveDate, TimeZone, Timelike, Utc, Weekday};
use rusqlite::{params, Connection};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::{Duration as StdDuration, Instant};

/// 报告窗口固定为 182 天（26 周），与 `usage_snapshot` 的扫描周期无关。
const REPORT_WINDOW_DAYS: i64 = 182;

/// 账本保留期，同时是唯一的解析视界。解析窗口**不跟随 UI 周期**：跟随会让
/// 切到「30 天」时把此前只按 8 天窗口解析过的日志全部整份重扫，代价整个压在
/// 一次前台请求里（实测本机 691 个文件、约 2GB JSONL）。固定视界的代价是每个
/// 文件只在新增或变化时解析一次，切周期退化为纯 SQL 查询。
///
/// 与报告窗口取同一值：账本里没有的日子，26 周热力图只能显示为 0。
const RETENTION_DAYS: i64 = REPORT_WINDOW_DAYS;

/// 每次快照分给日志解析的时间预算。待解析的源按 mtime 倒序排队（最近改动的先做，
/// 当前周期的数字最先准确），超预算的留给下一次刷新，剩余量记进 `backfill_pending`。
/// 预算只在文件之间检查，所以单个大文件可能超出——这是可接受的，
/// 代价上限是一个文件的解析时间，而不是整个日志库。
const PARSE_BUDGET: StdDuration = StdDuration::from_millis(1500);

#[derive(Default)]
pub struct ScanReport {
    checked_at_ms: i64,
    selection: CollectionSelection,
    discovered: HashMap<String, usize>,
    refreshed: HashMap<String, usize>,
    errors: HashMap<String, usize>,
    discovery_errors: HashMap<String, Vec<&'static str>>,
    discovery_os_errors: HashMap<String, i32>,
    pending: HashMap<String, usize>,
    diagnostics: HashMap<String, AdapterDiagnostics>,
    /// adapter 自报的"存在但读不了"的存储形态（见 AgentAdapter::coverage_gaps）。
    /// 非空 → 该 Agent 标"数据不完整"，原因原样展示。
    coverage_gaps: HashMap<String, Vec<String>>,
    backfill_pending: usize,
}

impl ScanReport {
    pub fn for_selection(selection: &CollectionSelection) -> Self {
        Self {
            checked_at_ms: Utc::now().timestamp_millis(),
            selection: selection.clone(),
            ..Self::default()
        }
    }

    pub fn antigravity_usage(&self) -> crate::domain::AntigravityUsageScan {
        use crate::domain::{AntigravityUsageScan, AntigravityUsageScanStatus};
        let discovered = self.discovered.get("antigravity").copied().unwrap_or(0);
        let pending = self.pending.get("antigravity").copied().unwrap_or(0);
        let partial = self
            .diagnostics
            .get("antigravity")
            .map_or(0, |diag| diag.partial_sources);
        let unreadable = self.errors.get("antigravity").copied().unwrap_or(0);
        let failed = unreadable + partial;
        let read = discovered.saturating_sub(pending + failed);
        let discovery_errors = self.discovery_errors.get("antigravity");
        let discovery_count = discovery_errors.map_or(0, Vec::len);
        let status = if !self.selection.scans("antigravity") {
            AntigravityUsageScanStatus::Paused
        } else if failed + discovery_count > 0 && read == 0 && pending == 0 {
            AntigravityUsageScanStatus::Failed
        } else if failed + discovery_count + pending > 0 {
            AntigravityUsageScanStatus::Partial
        } else {
            AntigravityUsageScanStatus::Complete
        };
        AntigravityUsageScan {
            checked_at_ms: self.checked_at_ms,
            status,
            discovered,
            read,
            failed,
            pending,
            discovery_errors: discovery_count,
            error: discovery_errors
                .and_then(|errors| errors.first())
                .map(|code| (*code).into())
                .or_else(|| (unreadable > 0).then(|| "database_read_failed".into()))
                .or_else(|| (partial > 0).then(|| "database_partial".into())),
            os_error: self.discovery_os_errors.get("antigravity").copied(),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct AdapterDiagnostics {
    partial_sources: usize,
    malformed_lines: usize,
    unreadable_lines: usize,
    rejected_events: usize,
    /// 口径自检失败：分量和来源自报总量对不上，说明字段语义可能理解错了。
    total_mismatches: usize,
}

#[derive(Clone)]
struct StoredEvent {
    adapter: String,
    timestamp: i64,
    tokens: i64,
    model: Option<String>,
    comps: TokenComponents,
    request_input_tokens: Option<i64>,
    response_duration_ms: Option<i64>,
    first_token_latency_ms: Option<i64>,
    stream_duration_ms: Option<i64>,
}

/// 将模型名映射为 `(大小写无关分组键, 规范展示名)`。
/// 价格表内已知模型统一使用官方拼写（如 `GLM-5.3` → `glm-5.3`、`minimax-m3.1-flash` →
/// `MiniMax-M3.1-Flash`），未知模型在同一 Agent 内按 ASCII 小写合并并保留稳态拼写。
fn canonical_model_key_and_label(raw: &str) -> (String, String) {
    let key = raw.to_ascii_lowercase();
    let label = pricing::canonical_model_spelling(raw)
        .map(str::to_owned)
        .unwrap_or_else(|| raw.to_owned());
    (key, label)
}

/// 只在同一条请求记录同时带输出与有效耗时时计算响应速率。耗时包含等待、
/// 预填充等响应生命周期，不是首末 token 之间的纯解码时间。
#[derive(Default)]
struct ModelAccrual {
    display_model: String,
    has_canonical_label: bool,
    tokens: i64,
    response_output: f64,
    response_duration_ms: f64,
    response_sample_count: i64,
    first_token_total_ms: f64,
    first_token_sample_count: i64,
    stream_output: f64,
    stream_duration_ms: f64,
    stream_sample_count: i64,
    request_total_ms: f64,
    request_total_sample_count: i64,
}

impl ModelAccrual {
    fn observe_label(&mut self, raw: &str) {
        if let Some(canonical) = pricing::canonical_model_spelling(raw) {
            if !self.has_canonical_label {
                self.display_model = canonical.to_owned();
                self.has_canonical_label = true;
            }
        } else if self.display_model.is_empty() {
            self.display_model = raw.to_owned();
        } else if raw < self.display_model.as_str() && !self.has_canonical_label {
            // 未知模型的纯大小写变体取字典序较小值，保证展示名与事件顺序无关。
            self.display_model = raw.to_owned();
        }
    }

    fn add(&mut self, raw_model: &str, event: &StoredEvent) {
        self.observe_label(raw_model);
        self.tokens += event.tokens;
        if let Some(first_token) = event.first_token_latency_ms.filter(|ms| *ms >= 0) {
            self.first_token_total_ms += first_token as f64;
            self.first_token_sample_count += 1;
        }
        if event.comps.output > 0 {
            if let Some(duration) = event.response_duration_ms.filter(|ms| *ms > 0) {
                if matches!(event.adapter.as_str(), "opencode" | "antigravity")
                    && event.stream_duration_ms.is_some()
                {
                    self.request_total_ms += duration as f64;
                    self.request_total_sample_count += 1;
                } else {
                    self.response_output += event.comps.output as f64;
                    self.response_duration_ms += duration as f64;
                    self.response_sample_count += 1;
                }
            }
            if let Some(stream) = event.stream_duration_ms.filter(|ms| *ms > 0) {
                self.stream_output += event.comps.output as f64;
                self.stream_duration_ms += stream as f64;
                self.stream_sample_count += 1;
            }
        }
    }

    fn into_summary(self, agent: String, fallback_key: String, total_tokens: i64) -> ModelSummary {
        let model = if self.display_model.is_empty() {
            fallback_key
        } else {
            self.display_model
        };
        let has_stream_timing = matches!(agent.as_str(), "kimi" | "opencode" | "antigravity");
        let request_timing = (has_stream_timing || matches!(agent.as_str(), "claude" | "codex"))
            .then(|| ModelRequestTiming {
                first_token_latency_ms: (has_stream_timing || agent == "claude").then(|| {
                    TimingMetric::mean(self.first_token_total_ms, self.first_token_sample_count)
                }),
                stream_tokens_per_second: has_stream_timing.then(|| TimingMetric {
                    value: (self.stream_sample_count > 0)
                        .then(|| self.stream_output * 1000.0 / self.stream_duration_ms),
                    sample_count: self.stream_sample_count,
                }),
                request_duration_ms: match agent.as_str() {
                    "kimi" => Some(TimingMetric::mean(
                        self.response_duration_ms,
                        self.response_sample_count,
                    )),
                    "codex" | "opencode" | "antigravity" => Some(TimingMetric::mean(
                        self.request_total_ms,
                        self.request_total_sample_count,
                    )),
                    _ => None,
                },
            });
        ModelSummary {
            model,
            agent,
            tokens: self.tokens,
            share: if total_tokens > 0 {
                self.tokens as f64 * 100.0 / total_tokens as f64
            } else {
                0.0
            },
            response_tokens_per_second: (self.response_sample_count > 0)
                .then(|| self.response_output * 1000.0 / self.response_duration_ms),
            response_sample_count: self.response_sample_count,
            request_timing,
        }
    }
}

fn add_collected_model_timings(
    connection: &Connection,
    start_ms: i64,
    end_ms: i64,
    models: &mut HashMap<(String, String), ModelAccrual>,
) -> Result<()> {
    for timing in crate::speed_store::model_timings(connection, start_ms, end_ms)? {
        let (model_key, _) = canonical_model_key_and_label(&timing.model);
        let is_codex = timing.agent == "codex";
        let model = models.entry((timing.agent, model_key)).or_default();
        model.observe_label(&timing.model);
        // Pi can call the subscription API directly while being credited to
        // Codex. Its local request timings complement native client telemetry.
        model.response_output += timing.output_tokens;
        model.response_duration_ms += timing.duration_ms;
        model.response_sample_count += timing.sample_count;
        model.first_token_total_ms += timing.first_token_total_ms;
        model.first_token_sample_count += timing.first_token_sample_count;
        if is_codex {
            model.request_total_ms += timing.duration_ms;
            model.request_total_sample_count += timing.sample_count;
        }
    }
    Ok(())
}

/// 一个 Agent 在周期内的 processed token 分量拆解。远端同步事件不带分量，
/// 按 0 计入，不会伪造精度。
#[derive(Clone, Copy, Default)]
struct TokenComponents {
    input_uncached: i64,
    cache_read: i64,
    cache_write: i64,
    output: i64,
}

impl TokenComponents {
    fn processed(&self) -> i64 {
        self.input_uncached + self.cache_read + self.cache_write + self.output
    }

    fn add(&mut self, other: &Self) {
        self.input_uncached += other.input_uncached;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.output += other.output;
    }
}

struct StoredSessionEvent {
    adapter: String,
    session_id: String,
    timestamp: i64,
    model: Option<String>,
    comps: TokenComponents,
    project: Option<String>,
    request_input_tokens: Option<i64>,
}

#[derive(Default)]
struct SessionAgg {
    start_ms: i64,
    end_ms: i64,
    totals: TokenComponents,
    event_count: i64,
    model_components: HashMap<String, (String, TokenComponents)>,
    project_tokens: HashMap<String, i64>,
    cost: CostAccrual,
}

#[derive(Default)]
struct ProjectAgg {
    last_ms: i64,
    totals: TokenComponents,
    event_count: i64,
    model_components: HashMap<String, (String, TokenComponents)>,
    agent_tokens: HashMap<String, i64>,
    sessions: HashSet<(String, String)>,
    pinned: bool,
    cost: CostAccrual,
}

fn record_model_components(
    map: &mut HashMap<String, (String, TokenComponents)>,
    raw: &str,
    comps: &TokenComponents,
) {
    let key = raw.to_ascii_lowercase();
    let canonical = pricing::canonical_model_spelling(raw);
    let entry = map.entry(key).or_insert_with(|| {
        (
            canonical.unwrap_or(raw).to_owned(),
            TokenComponents::default(),
        )
    });
    if let Some(canonical) = canonical {
        entry.0 = canonical.to_owned();
    } else if raw < entry.0.as_str() && pricing::canonical_model_spelling(&entry.0).is_none() {
        entry.0 = raw.to_owned();
    }
    entry.1.add(comps);
}

fn ranked_model_labels(map: &HashMap<String, (String, TokenComponents)>) -> Vec<String> {
    let mut ranked: Vec<(&str, i64)> = map
        .values()
        .map(|(label, comps)| (label.as_str(), comps.processed()))
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    ranked
        .into_iter()
        .map(|(label, _)| label.to_owned())
        .collect()
}

/// 项目根路径的展示名：最后一段目录名。
fn project_label(path: &str) -> String {
    path.rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or(path)
        .to_owned()
}

/// token 最多者优先、同量按名称定序，返回排好序的名字列表。
fn ranked_keys(totals: &HashMap<String, i64>) -> Vec<String> {
    let mut ranked: Vec<(&String, &i64)> = totals.iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    ranked.into_iter().map(|(name, _)| name.clone()).collect()
}

/// 逐事件累计的成本。DeepSeek 按 UTC 时段分峰谷，先按模型汇总再乘单价会把
/// 时段抹掉，所以计价放在事件粒度上做，汇总的只是算好的金额。
#[derive(Default)]
struct CostAccrual {
    usd: f64,
    priced_any: bool,
    unpriced_tokens: i64,
}

impl CostAccrual {
    fn add(
        &mut self,
        model: Option<&str>,
        occurred_at_ms: i64,
        comps: &TokenComponents,
        request_input_tokens: Option<i64>,
    ) -> Option<f64> {
        match model.and_then(|model| {
            pricing::price_for_request(model, occurred_at_ms, request_input_tokens)
        }) {
            Some(price) => {
                self.priced_any = true;
                let delta = comps.input_uncached as f64 * price.input / 1_000_000.0
                    + comps.cache_read as f64 * price.cache_read / 1_000_000.0
                    + comps.cache_write as f64 * price.cache_write / 1_000_000.0
                    + comps.output as f64 * price.output / 1_000_000.0;
                self.usd += delta;
                Some(delta)
            }
            // 一个模型都没定价时对外仍报"无法估算"，不报 $0。
            None => {
                self.unpriced_tokens += comps.processed();
                None
            }
        }
    }

    fn usd(&self) -> Option<f64> {
        self.priced_any.then_some(self.usd)
    }
}

/// 在只读或读写连接上开启单个 DEFERRED 读事务，使同一份快照/报告内的多条 SELECT
/// 固定在同一个 WAL MVCC 快照点，避免与后台扫描/同步并发时发生跨查询撕裂或重复/遗漏去重。
fn with_read_snapshot<T>(
    connection: &Connection,
    f: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    if connection.is_autocommit() {
        let transaction = connection.unchecked_transaction()?;
        f(&transaction)
    } else {
        f(connection)
    }
}

pub fn scan_and_prune(database_path: &Path, selection: &CollectionSelection) -> Result<ScanReport> {
    let mut connection = storage::open_database(database_path)?;
    let now = Utc::now().timestamp_millis();
    let retention_cutoff = now - Duration::days(RETENTION_DAYS).num_milliseconds();
    let mut report = ingest_sources(&mut connection, retention_cutoff, selection)?;
    storage::prune_missing_sources(&mut connection, |adapter| {
        selection.scans(adapter) && !report.discovery_errors.contains_key(adapter)
    })?;
    storage::prune_old_events(&connection, retention_cutoff)?;
    // 在清理失效来源后核对，首次扫描和复用已索引日志时都以本机账本为准。
    if selection.scans("workbuddy") && !report.pending.contains_key("workbuddy") {
        let covered = WorkbuddyAdapter::session_inputs(retention_cutoff)
            .and_then(|inputs| workbuddy_inputs_covered(&connection, inputs));
        if !matches!(covered, Ok(true)) {
            report.coverage_gaps.insert(
                "workbuddy".into(),
                vec![i18n::tr!(
                    "部分 WorkBuddy 会话用量无法与本地记录核对",
                    "Some WorkBuddy session usage could not be verified against local records"
                )],
            );
        }
    }
    // 预先落盘稳定设备标识，避免后续只读连接上的 sync_view 因首次写设置而失败。
    let _ = sync::device_identity(&connection);
    sync::run_sync(&mut connection, now);
    Ok(report)
}

fn workbuddy_inputs_covered(
    connection: &Connection,
    mut inputs: HashSet<(String, i64)>,
) -> Result<bool> {
    if inputs.is_empty() {
        return Ok(true);
    }
    // 倒序匹配，最坏遍历保留期内的 WorkBuddy 事件一次。只比较含缓存的输入量。
    let mut statement = connection.prepare(
        "SELECT session_id, input_uncached_tokens + cache_read_tokens FROM usage_event
         WHERE adapter_id = 'workbuddy' ORDER BY occurred_at_ms DESC",
    )?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    for row in rows {
        inputs.remove(&row?);
        if inputs.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn refresh_quotas(
    database_path: &Path,
    quota_cache: &quota::QuotaCache,
    force: bool,
    selection: &CollectionSelection,
) -> Result<()> {
    let connection = storage::open_database(database_path)?;
    // 同 scan_and_prune：只读快照在无扫描时也可能先于首次扫描执行。
    let _ = sync::device_identity(&connection);
    quota::refresh_all(&connection, quota_cache, force, selection)
}

pub fn read_snapshot(
    database_path: &Path,
    period: &str,
    report: ScanReport,
) -> Result<UsageSnapshot> {
    let connection = match storage::open_database_read_only(database_path) {
        Ok(conn) if sync::has_device_identity(&conn) => conn,
        Ok(conn) => match storage::open_database(database_path) {
            Ok(rw) => {
                let _ = sync::device_identity(&rw);
                rw
            }
            Err(_) => conn,
        },
        Err(_) => {
            let rw = storage::open_database(database_path)?;
            let _ = sync::device_identity(&rw);
            rw
        }
    };
    query_snapshot(&connection, period, report)
}

#[cfg(any(test, target_os = "macos"))]
pub fn build_snapshot(
    database_path: &Path,
    period: &str,
    quota_cache: &quota::QuotaCache,
    force: bool,
    selection: &CollectionSelection,
) -> Result<UsageSnapshot> {
    let report = scan_and_prune(database_path, selection)?;
    let _ =
        quota::refresh_antigravity_quota(database_path, selection.refreshes_quota("antigravity"));
    refresh_quotas(database_path, quota_cache, force, selection)?;
    read_snapshot(database_path, period, report)
}

/// Builds a display snapshot from the already-indexed ledger without scanning logs,
/// refreshing credentials, or calling provider APIs. The macOS host uses this at
/// launch so WidgetKit can show the last known state immediately; the normal frontend
/// refresh replaces it with a current snapshot moments later.
#[cfg(target_os = "macos")]
pub fn build_cached_snapshot(database_path: &Path, period: &str) -> Result<UsageSnapshot> {
    let connection = storage::open_database_read_only(database_path)?;
    query_snapshot(&connection, period, ScanReport::default())
}

/// 只读历史报告：仅查询本地账本已有数据，绝不触发日志扫描或写入，
/// 保证报告页秒开。
pub fn build_report(database_path: &Path) -> Result<UsageReport> {
    let connection = storage::open_database_read_only(database_path)?;
    report_at(&connection, Local::now())
}

fn report_at(connection: &Connection, local_now: chrono::DateTime<Local>) -> Result<UsageReport> {
    with_read_snapshot(connection, |connection| {
        report_at_inner(connection, local_now)
    })
}

fn report_at_inner(
    connection: &Connection,
    local_now: chrono::DateTime<Local>,
) -> Result<UsageReport> {
    let today = local_now.date_naive();
    let start_date = today - Duration::days(REPORT_WINDOW_DAYS - 1);
    let start_ms = local_midnight(start_date)?.timestamp_millis();
    let end_ms = local_now.timestamp_millis() + 1;
    let mut remote_dedup = RemoteDedupCache::default();
    let events = load_events_with_cache(connection, start_ms, end_ms, &mut remote_dedup)?;

    let (first_event_ms, last_event_ms) = global_event_bounds(connection)?;

    let mut day_totals: BTreeMap<NaiveDate, i64> = BTreeMap::new();
    let mut day_by_agent: HashMap<NaiveDate, BTreeMap<String, i64>> = HashMap::new();
    let mut agent_totals: HashMap<&str, i64> = AGENT_IDS.iter().map(|agent| (*agent, 0)).collect();
    let mut agent_active_days: HashMap<&str, HashSet<NaiveDate>> = AGENT_IDS
        .iter()
        .map(|agent| (*agent, HashSet::new()))
        .collect();
    let mut model_totals: HashMap<(String, String), ModelAccrual> = HashMap::new();
    let mut total_tokens: i64 = 0;

    for event in events {
        let Some(agent) = AGENT_IDS.iter().find(|agent| **agent == event.adapter) else {
            continue;
        };
        let local = match Local.timestamp_millis_opt(event.timestamp).single() {
            Some(value) => value,
            None => continue,
        };
        let date = local.date_naive();

        *day_totals.entry(date).or_default() += event.tokens;
        *day_by_agent
            .entry(date)
            .or_default()
            .entry((*agent).to_owned())
            .or_default() += event.tokens;
        *agent_totals.get_mut(agent).expect("registered agent") += event.tokens;
        agent_active_days
            .get_mut(agent)
            .expect("registered agent")
            .insert(date);
        total_tokens += event.tokens;

        let raw_model = event
            .model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown");
        let (model_key, _) = canonical_model_key_and_label(raw_model);
        model_totals
            .entry(((*agent).to_owned(), model_key))
            .or_default()
            .add(raw_model, &event);
    }

    let streak_days = compute_streak(&day_totals);
    let projects = report_projects(connection, today, start_ms, end_ms)?;

    let days: Vec<DayUsage> = day_totals
        .into_iter()
        .map(|(date, tokens)| DayUsage {
            date: date.format("%Y-%m-%d").to_string(),
            tokens,
            by_agent: day_by_agent.remove(&date).unwrap_or_default(),
        })
        .collect();

    add_collected_model_timings(connection, start_ms, end_ms, &mut model_totals)?;
    let mut top_models: Vec<ModelSummary> = model_totals
        .into_iter()
        .map(|((agent, model), accrual)| accrual.into_summary(agent, model, total_tokens))
        .collect();
    top_models.sort_by_key(|model| Reverse(model.tokens));
    top_models.truncate(10);

    let agents = AGENT_IDS
        .iter()
        .map(|agent| AgentReportRow {
            id: (*agent).to_owned(),
            tokens: agent_totals[agent],
            active_days: agent_active_days[agent].len() as i64,
        })
        .collect();

    Ok(UsageReport {
        generated_at: Utc::now().to_rfc3339(),
        days,
        first_event_ms,
        last_event_ms,
        total_tokens,
        top_models,
        agents,
        streak_days,
        projects,
    })
}

const REPORT_PROJECT_LIMIT: usize = 8;
const REPORT_WEEK_BUCKETS: usize = (REPORT_WINDOW_DAYS / 7) as usize;

/// 报告窗口内按项目的走势。只查本地 `usage_event`（远端同步事件不带项目），
/// 分组规则与用量页同一套。
fn report_projects(
    connection: &Connection,
    today: NaiveDate,
    start_ms: i64,
    end_ms: i64,
) -> Result<Vec<ProjectReportRow>> {
    let mut statement = connection.prepare(
        "SELECT project_path, occurred_at_ms, processed_tokens
         FROM usage_event
         WHERE project_path IS NOT NULL
           AND occurred_at_ms >= ?1 AND occurred_at_ms < ?2",
    )?;
    let rows = statement.query_map(params![start_ms, end_ms], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;

    let mut resolver = ProjectResolver::new(projects::load_rules(connection)?);
    struct ProjectTrend {
        tokens: i64,
        weekly: Vec<i64>,
        last_seven: i64,
        previous_seven: i64,
        active_days: HashSet<NaiveDate>,
    }
    let mut trends: HashMap<String, ProjectTrend> = HashMap::new();
    for row in rows.filter_map(Result::ok) {
        let (raw, occurred_at_ms, tokens) = row;
        let Resolution::Project { path, .. } = resolver.resolve(raw.trim()) else {
            continue;
        };
        let Some(local) = Local.timestamp_millis_opt(occurred_at_ms).single() else {
            continue;
        };
        let date = local.date_naive();
        let days_ago = (today - date).num_days();
        if !(0..REPORT_WINDOW_DAYS).contains(&days_ago) {
            continue;
        }
        let trend = trends.entry(path).or_insert_with(|| ProjectTrend {
            tokens: 0,
            weekly: vec![0; REPORT_WEEK_BUCKETS],
            last_seven: 0,
            previous_seven: 0,
            active_days: HashSet::new(),
        });
        trend.tokens += tokens;
        // 7 天一桶、以今日结尾：最近 7 天进最后一桶，供 sparkline 从旧到新画。
        let bucket =
            REPORT_WEEK_BUCKETS - 1 - ((days_ago / 7) as usize).min(REPORT_WEEK_BUCKETS - 1);
        trend.weekly[bucket] += tokens;
        if days_ago < 7 {
            trend.last_seven += tokens;
        } else if days_ago < 14 {
            trend.previous_seven += tokens;
        }
        trend.active_days.insert(date);
    }

    let mut projects: Vec<ProjectReportRow> = trends
        .into_iter()
        .map(|(path, trend)| ProjectReportRow {
            label: project_label(&path),
            tokens: trend.tokens,
            weekly: trend.weekly,
            // 前 7 天没有用量时环比没有意义，如实置空。
            recent_delta_percent: (trend.previous_seven > 0).then(|| {
                (trend.last_seven - trend.previous_seven) as f64 * 100.0
                    / trend.previous_seven as f64
            }),
            active_days: trend.active_days.len() as i64,
            path,
        })
        .collect();
    projects.sort_by(|left, right| {
        right
            .tokens
            .cmp(&left.tokens)
            .then_with(|| left.path.cmp(&right.path))
    });
    projects.truncate(REPORT_PROJECT_LIMIT);
    Ok(projects)
}

const MAX_SESSIONS: usize = 300;

/// 只读会话明细：只查询本地账本已有数据，绝不触发日志扫描，不占用扫描锁。
/// `remote_usage_event` 没有会话维度，不计入。
pub fn build_sessions(database_path: &Path, period: &str) -> Result<UsageSessions> {
    let connection = storage::open_database_read_only(database_path)?;
    with_read_snapshot(&connection, |tx| sessions_at(tx, period, Local::now()))
}

fn sessions_at(
    connection: &Connection,
    requested_period: &str,
    local_now: chrono::DateTime<Local>,
) -> Result<UsageSessions> {
    let (period, start_date) = period_start(requested_period, local_now.date_naive());
    let start_ms = local_midnight(start_date)?.timestamp_millis();
    let end_ms = local_now.timestamp_millis() + 1;

    let events = load_session_events(connection, start_ms, end_ms)?;
    let mut resolver = ProjectResolver::new(projects::load_rules(connection)?);

    let mut aggregates: HashMap<(String, String), SessionAgg> = HashMap::new();
    for event in events {
        let Some(agent) = AGENT_IDS.iter().find(|agent| **agent == event.adapter) else {
            continue;
        };
        let session_id = {
            let trimmed = event.session_id.trim();
            if trimmed.is_empty() {
                "unknown".to_owned()
            } else {
                trimmed.to_owned()
            }
        };
        let key = ((*agent).to_owned(), session_id);
        let agg = aggregates.entry(key).or_insert_with(|| SessionAgg {
            start_ms: event.timestamp,
            end_ms: event.timestamp,
            ..Default::default()
        });
        agg.start_ms = agg.start_ms.min(event.timestamp);
        agg.end_ms = agg.end_ms.max(event.timestamp);
        agg.event_count += 1;
        let comps = event.comps;
        agg.totals.add(&comps);
        let model = event
            .model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        agg.cost
            .add(model, event.timestamp, &comps, event.request_input_tokens);
        if let Some(model) = model {
            record_model_components(&mut agg.model_components, model, &comps);
        }
        // 会话的项目归属走同一套分组规则；命中隐藏的事件不参与判定。
        if let Some(raw) = event
            .project
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            if let Resolution::Project { path, .. } = resolver.resolve(raw) {
                *agg.project_tokens.entry(path).or_default() += comps.processed();
            }
        }
    }

    let mut sessions: Vec<SessionSummary> = aggregates
        .into_iter()
        .map(|((agent, session_id), agg)| {
            let models = ranked_model_labels(&agg.model_components);
            let model = models.first().cloned();

            let usd = agg.cost.usd();
            let project = ranked_keys(&agg.project_tokens).into_iter().next();
            let project_label = project.as_deref().map(project_label);

            SessionSummary {
                agent,
                session_id,
                start_ms: agg.start_ms,
                end_ms: agg.end_ms,
                tokens: agg.totals.processed(),
                input_uncached: agg.totals.input_uncached,
                cache_read: agg.totals.cache_read,
                cache_write: agg.totals.cache_write,
                output: agg.totals.output,
                model,
                models,
                usd,
                event_count: agg.event_count,
                project,
                project_label,
            }
        })
        .collect();

    sessions.sort_by_key(|session| Reverse(session.end_ms));
    let total_sessions = sessions.len() as i64;
    let truncated = sessions.len() > MAX_SESSIONS;
    sessions.truncate(MAX_SESSIONS);

    Ok(UsageSessions {
        period: period.into(),
        sessions,
        total_sessions,
        truncated,
    })
}

fn load_session_events(
    connection: &Connection,
    start_ms: i64,
    end_ms: i64,
) -> Result<Vec<StoredSessionEvent>> {
    let mut statement = connection.prepare(
        "SELECT adapter_id, session_id, occurred_at_ms, model,
                input_uncached_tokens, cache_read_tokens, cache_write_tokens, output_tokens,
                project_path, request_input_tokens
         FROM usage_event
         WHERE occurred_at_ms >= ?1 AND occurred_at_ms < ?2
         ORDER BY occurred_at_ms",
    )?;
    let rows = statement.query_map(params![start_ms, end_ms], |row| {
        Ok(StoredSessionEvent {
            adapter: row.get(0)?,
            session_id: row.get(1)?,
            timestamp: row.get(2)?,
            model: row.get(3)?,
            comps: token_components(row, 4)?,
            project: row.get(8)?,
            request_input_tokens: row.get(9)?,
        })
    })?;
    Ok(rows.filter_map(Result::ok).collect())
}

const MAX_PROJECTS: usize = 200;

/// 只读项目明细：与会话明细同一批事件，只是聚合键换成项目工作目录。
/// 同样只查本地账本，绝不触发日志扫描。
pub fn build_projects(database_path: &Path, period: &str) -> Result<UsageProjects> {
    let connection = storage::open_database_read_only(database_path)?;
    with_read_snapshot(&connection, |tx| projects_at(tx, period, Local::now()))
}

fn projects_at(
    connection: &Connection,
    requested_period: &str,
    local_now: chrono::DateTime<Local>,
) -> Result<UsageProjects> {
    let (period, start_date) = period_start(requested_period, local_now.date_naive());
    let start_ms = local_midnight(start_date)?.timestamp_millis();
    let end_ms = local_now.timestamp_millis() + 1;

    let events = load_session_events(connection, start_ms, end_ms)?;
    let mut resolver = ProjectResolver::new(projects::load_rules(connection)?);

    let mut aggregates: HashMap<String, ProjectAgg> = HashMap::new();
    let mut unattributed_tokens = 0_i64;
    let mut unattributed_agents: HashMap<String, i64> = HashMap::new();
    let mut hidden_tokens = 0_i64;
    for event in events {
        let Some(agent) = AGENT_IDS.iter().find(|agent| **agent == event.adapter) else {
            continue;
        };
        let comps = event.comps;
        let Some(raw) = event
            .project
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            // 归属不到就如实计为未归属，不并进任何项目、也不造一个"其他"。
            unattributed_tokens += comps.processed();
            *unattributed_agents.entry((*agent).to_owned()).or_default() += comps.processed();
            continue;
        };
        let (project, pinned) = match resolver.resolve(raw) {
            Resolution::Hidden => {
                hidden_tokens += comps.processed();
                continue;
            }
            Resolution::Project { path, pinned } => (path, pinned),
        };

        let agg = aggregates.entry(project).or_default();
        agg.pinned |= pinned;
        agg.last_ms = agg.last_ms.max(event.timestamp);
        agg.event_count += 1;
        agg.totals.add(&comps);
        *agg.agent_tokens.entry((*agent).to_owned()).or_default() += comps.processed();
        agg.sessions
            .insert(((*agent).to_owned(), event.session_id.clone()));
        let model = event
            .model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        agg.cost
            .add(model, event.timestamp, &comps, event.request_input_tokens);
        if let Some(model) = model {
            record_model_components(&mut agg.model_components, model, &comps);
        }
    }

    let mut projects: Vec<ProjectSummary> = aggregates
        .into_iter()
        .map(|(path, agg)| ProjectSummary {
            label: project_label(&path),
            tokens: agg.totals.processed(),
            input_uncached: agg.totals.input_uncached,
            cache_read: agg.totals.cache_read,
            cache_write: agg.totals.cache_write,
            output: agg.totals.output,
            usd: agg.cost.usd(),
            session_count: agg.sessions.len() as i64,
            event_count: agg.event_count,
            last_ms: agg.last_ms,
            agents: ranked_keys(&agg.agent_tokens),
            model: ranked_model_labels(&agg.model_components)
                .into_iter()
                .next(),
            pinned: agg.pinned,
            path,
        })
        .collect();

    projects.sort_by(|left, right| {
        right
            .tokens
            .cmp(&left.tokens)
            .then_with(|| left.path.cmp(&right.path))
    });
    let total_projects = projects.len() as i64;
    let truncated = projects.len() > MAX_PROJECTS;
    projects.truncate(MAX_PROJECTS);

    Ok(UsageProjects {
        period: period.into(),
        projects,
        total_projects,
        truncated,
        unattributed_tokens,
        unattributed_agents: ranked_keys(&unattributed_agents),
        hidden_tokens,
    })
}

/// 截至最近一个有数据的日子，向前数连续活跃天数；没有数据返回 0。
fn compute_streak(day_totals: &BTreeMap<NaiveDate, i64>) -> i64 {
    let Some((&last_active_date, _)) = day_totals.iter().next_back() else {
        return 0;
    };
    let mut streak = 0_i64;
    let mut cursor = last_active_date;
    loop {
        if !day_totals.contains_key(&cursor) {
            break;
        }
        streak += 1;
        cursor -= Duration::days(1);
    }
    streak
}

/// 账本中最早/最晚事件时间（本地事件与同步导入事件均计入），不限定报告窗口，
/// 用于前端标注"数据自 X 起"。
fn global_event_bounds(connection: &Connection) -> Result<(Option<i64>, Option<i64>)> {
    connection
        .query_row(
            "SELECT MIN(min_ms), MAX(max_ms) FROM (
                 SELECT (SELECT MIN(occurred_at_ms) FROM usage_event) AS min_ms,
                        (SELECT MAX(occurred_at_ms) FROM usage_event) AS max_ms
                 UNION ALL
                 SELECT (SELECT MIN(occurred_at_ms) FROM remote_usage_event),
                        (SELECT MAX(occurred_at_ms) FROM remote_usage_event)
             )",
            [],
            |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<i64>>(1)?)),
        )
        .context("failed to calculate ledger event bounds")
}

/// 按固定的保留期视界摄取日志。需要解析的源按 mtime 倒序排队，在时间预算内尽量
/// 解析；没轮到的记进 `report.backfill_pending`，由界面显式标注为「补齐中」。
fn ingest_sources(
    connection: &mut Connection,
    horizon_ms: i64,
    selection: &CollectionSelection,
) -> Result<ScanReport> {
    let mut adapters: Vec<Box<dyn AgentAdapter>> = Vec::new();
    macro_rules! include_adapter {
        ($id:literal, $adapter:expr) => {
            if selection.scans($id) {
                adapters.push(Box::new($adapter));
            }
        };
    }
    include_adapter!("codex", CodexAdapter::detected());
    include_adapter!("claude", ClaudeAdapter::detected());
    include_adapter!("zcode", ZcodeAdapter::detected());
    include_adapter!("opencode", OpencodeAdapter::detected());
    include_adapter!("kimi", KimiAdapter::detected());
    include_adapter!("antigravity", AntigravityAdapter::detected());
    include_adapter!("workbuddy", WorkbuddyAdapter::detected());
    include_adapter!("grok", GrokAdapter::detected());
    include_adapter!("pi", PiAdapter::detected());
    include_adapter!("hermes", HermesAdapter::detected());
    include_adapter!("minimax", MinimaxAdapter::detected());
    include_adapter!("dsh", DshAdapter::detected());
    include_adapter!("aicross", AicrossAdapter::detected());
    include_adapter!(
        "cursor",
        CursorAdapter::detected(storage::get_flag(connection, CURSOR_USAGE_SETTING_KEY)?)
    );

    let stored_states = storage::load_source_states(connection)?;
    let mut report = ScanReport::for_selection(selection);
    let mut queue: Vec<(usize, SourceCandidate)> = Vec::new();

    for (index, adapter) in adapters.iter().enumerate() {
        let candidates = adapter.discover(horizon_ms);
        let discovery_errors = adapter.discovery_errors();
        if !discovery_errors.is_empty() {
            report
                .discovery_errors
                .insert(adapter.id().into(), discovery_errors);
        }
        if let Some(os_error) = adapter.discovery_os_error() {
            report
                .discovery_os_errors
                .insert(adapter.id().into(), os_error);
        }
        let gaps = adapter.coverage_gaps();
        if !gaps.is_empty() {
            report.coverage_gaps.insert(adapter.id().into(), gaps);
        }
        report
            .discovered
            .insert(adapter.id().into(), candidates.len());
        for candidate in candidates {
            if let Some(state) = stored_states.get(&candidate.source_id) {
                if state.is_current(candidate.size, candidate.mtime_ns, horizon_ms) {
                    if let Some(diagnostics) = state
                        .last_error
                        .as_deref()
                        .and_then(ScanDiagnostics::from_storage_marker)
                    {
                        record_scan_diagnostics(&mut report, adapter.id(), &diagnostics);
                    }
                    continue;
                }
            }
            queue.push((index, candidate));
        }
    }

    // 最近改动的先解析：当前周期的数字最先变准，历史从近端往回填。
    queue.sort_by_key(|(index, candidate)| {
        (
            !adapters[*index].has_pending(candidate),
            Reverse(candidate.mtime_ns),
        )
    });
    let deadline = Instant::now() + PARSE_BUDGET;
    for (index, candidate) in &queue {
        if Instant::now() >= deadline {
            report.backfill_pending += 1;
            *report
                .pending
                .entry(adapters[*index].id().into())
                .or_default() += 1;
            continue;
        }
        ingest_candidate(
            connection,
            adapters[*index].as_ref(),
            candidate,
            horizon_ms,
            &mut report,
            deadline,
        )?;
    }

    Ok(report)
}

fn ingest_candidate(
    connection: &mut Connection,
    adapter: &dyn AgentAdapter,
    candidate: &SourceCandidate,
    horizon_ms: i64,
    report: &mut ScanReport,
    deadline: Instant,
) -> Result<()> {
    match adapter.parse_until(candidate, horizon_ms, deadline) {
        Ok(None) => {
            report.backfill_pending += 1;
            *report.pending.entry(adapter.id().into()).or_default() += 1;
        }
        Ok(Some(scan)) => {
            let mut diagnostics = scan.diagnostics;
            if let Ok(outcome) = storage::replace_source(connection, &scan.source, horizon_ms) {
                diagnostics.rejected_events += outcome.rejected_events;
                if let Some(marker) = diagnostics.storage_marker() {
                    connection
                        .execute(
                            "UPDATE scan_source SET last_error = ?1 WHERE source_id = ?2",
                            params![marker, candidate.source_id],
                        )
                        .context("failed to persist JSONL scan diagnostics")?;
                }
                record_scan_diagnostics(report, adapter.id(), &diagnostics);
                *report.refreshed.entry(adapter.id().into()).or_default() += 1;
            } else {
                *report.errors.entry(adapter.id().into()).or_default() += 1;
            }
        }
        Err(_) => {
            *report.errors.entry(adapter.id().into()).or_default() += 1;
        }
    }
    Ok(())
}

fn record_scan_diagnostics(
    report: &mut ScanReport,
    adapter_id: &str,
    diagnostics: &ScanDiagnostics,
) {
    if !diagnostics.is_partial() {
        return;
    }
    let aggregate = report.diagnostics.entry(adapter_id.into()).or_default();
    aggregate.partial_sources += 1;
    aggregate.malformed_lines += diagnostics.malformed_lines;
    aggregate.unreadable_lines += diagnostics.unreadable_lines;
    aggregate.rejected_events += diagnostics.rejected_events;
    aggregate.total_mismatches += diagnostics.total_mismatches;
}

fn query_snapshot(
    connection: &Connection,
    requested_period: &str,
    report: ScanReport,
) -> Result<UsageSnapshot> {
    query_snapshot_at(connection, requested_period, report, Local::now())
}

fn query_snapshot_at(
    connection: &Connection,
    requested_period: &str,
    report: ScanReport,
    local_now: chrono::DateTime<Local>,
) -> Result<UsageSnapshot> {
    with_read_snapshot(connection, |connection| {
        query_snapshot_at_inner(connection, requested_period, report, local_now)
    })
}

fn query_snapshot_at_inner(
    connection: &Connection,
    requested_period: &str,
    report: ScanReport,
    local_now: chrono::DateTime<Local>,
) -> Result<UsageSnapshot> {
    // 一次快照只取一次界面语言，标签与说明不会在中途切换时混用两种语言。
    let lang = i18n::current();
    let today = local_now.date_naive();
    let (period, start_date) = period_start(requested_period, today);
    let comparison_days = if period == "month" { 30_i64 } else { 7_i64 };
    let bucket_count = period_bucket_count(period, local_now.hour());
    let start_ms = local_midnight(start_date)?.timestamp_millis();
    let end_ms = local_now.timestamp_millis() + 1;
    let mut remote_dedup = RemoteDedupCache::default();
    let events = load_events_with_cache(connection, start_ms, end_ms, &mut remote_dedup)?;

    let mut buckets: HashMap<&str, Vec<i64>> = AGENT_IDS
        .iter()
        .map(|agent| (*agent, vec![0_i64; bucket_count]))
        .collect();
    let mut totals: HashMap<&str, i64> = AGENT_IDS.iter().map(|agent| (*agent, 0)).collect();
    let mut components: HashMap<&str, TokenComponents> = AGENT_IDS
        .iter()
        .map(|agent| (*agent, TokenComponents::default()))
        .collect();
    let mut model_totals: HashMap<(String, String), ModelAccrual> = HashMap::new();
    let mut agent_cost: HashMap<&str, CostAccrual> = AGENT_IDS
        .iter()
        .map(|agent| (*agent, CostAccrual::default()))
        .collect();
    let mut cost_buckets: HashMap<&str, Vec<f64>> = AGENT_IDS
        .iter()
        .map(|agent| (*agent, vec![0.0_f64; bucket_count]))
        .collect();
    let mut unpriced_buckets: HashMap<&str, Vec<i64>> = AGENT_IDS
        .iter()
        .map(|agent| (*agent, vec![0_i64; bucket_count]))
        .collect();

    for event in events {
        let Some(agent) = AGENT_IDS.iter().find(|agent| **agent == event.adapter) else {
            continue;
        };
        let local = match Local.timestamp_millis_opt(event.timestamp).single() {
            Some(value) => value,
            None => continue,
        };
        let index = if period == "today" {
            local.hour() as usize
        } else {
            (local.date_naive() - start_date).num_days().max(0) as usize
        };
        if index >= bucket_count {
            continue;
        }
        buckets.get_mut(agent).expect("registered agent")[index] += event.tokens;
        *totals.entry(agent).or_default() += event.tokens;
        components
            .get_mut(agent)
            .expect("registered agent")
            .add(&event.comps);
        let model = event
            .model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        // 模型分布里认不出名字的记成 "unknown"，计价一侧同样归入 unpriced。
        let raw_model = model.unwrap_or("unknown");
        let (model_key, _) = canonical_model_key_and_label(raw_model);
        model_totals
            .entry(((*agent).to_owned(), model_key))
            .or_default()
            .add(raw_model, &event);
        match agent_cost.get_mut(agent).expect("registered agent").add(
            model,
            event.timestamp,
            &event.comps,
            event.request_input_tokens,
        ) {
            Some(delta_usd) => {
                cost_buckets.get_mut(agent).expect("registered agent")[index] += delta_usd;
            }
            None => {
                unpriced_buckets.get_mut(agent).expect("registered agent")[index] +=
                    event.comps.processed();
            }
        }
    }

    if period == "today" {
        for bucket in buckets.values_mut() {
            for index in 1..bucket_count {
                bucket[index] += bucket[index - 1];
            }
        }
    }

    let series = (0..bucket_count)
        .map(|index| SeriesPoint {
            label: bucket_label(lang, period, start_date, index),
            tokens: AGENT_IDS
                .iter()
                .map(|agent| ((*agent).to_owned(), buckets[agent][index]))
                .collect(),
        })
        .collect();

    let total_tokens: i64 = totals.values().sum();
    let denominator = if period == "today" {
        average_prior_elapsed_windows(connection, &local_now, comparison_days, &mut remote_dedup)?
    } else {
        let previous_start = start_date - Duration::days(comparison_days);
        let previous_final_date = start_date - Duration::days(1);
        let elapsed_today = local_now.signed_duration_since(local_midnight(today)?);
        let previous_final_start = local_midnight(previous_final_date)?;
        let next_period_start = local_midnight(start_date)?;
        let matching_end = (previous_final_start + elapsed_today).min(next_period_start);
        let previous_end_ms = matching_end
            .timestamp_millis()
            .saturating_add(1)
            .min(next_period_start.timestamp_millis());
        let previous_total = sum_tokens_between_with_cache(
            connection,
            local_midnight(previous_start)?.timestamp_millis(),
            previous_end_ms,
            &mut remote_dedup,
        )?;
        previous_total as f64
    };
    let comparison_available = denominator > 0.0;
    let comparison_percent = if comparison_available {
        ((total_tokens as f64 - denominator) / denominator) * 100.0
    } else {
        0.0
    };
    let share = |tokens: i64| {
        if total_tokens > 0 {
            tokens as f64 * 100.0 / total_tokens as f64
        } else {
            0.0
        }
    };

    let cost_series = (0..bucket_count)
        .map(|index| {
            let mut bucket_usd = 0.0;
            let mut bucket_unpriced = 0_i64;
            let by_agent = AGENT_IDS
                .iter()
                .map(|agent| {
                    let value = cost_buckets[agent][index];
                    bucket_usd += value;
                    ((*agent).to_owned(), value)
                })
                .collect();
            let unpriced_by_agent = AGENT_IDS
                .iter()
                .map(|agent| {
                    let value = unpriced_buckets[agent][index];
                    bucket_unpriced += value;
                    ((*agent).to_owned(), value)
                })
                .collect();
            CostSeriesPoint {
                label: bucket_label(lang, period, start_date, index),
                usd: bucket_usd,
                unpriced_tokens: bucket_unpriced,
                by_agent,
                unpriced_by_agent,
            }
        })
        .collect();

    let cost = CostSummary {
        available: true,
        total_usd: agent_cost.values().map(|accrual| accrual.usd).sum(),
        unpriced_tokens: agent_cost
            .values()
            .map(|accrual| accrual.unpriced_tokens)
            .sum(),
        pricing_as_of: pricing::PRICING_AS_OF.to_owned(),
        by_agent: AGENT_IDS
            .iter()
            .map(|agent| AgentCost {
                agent: (*agent).to_owned(),
                usd: agent_cost[agent].usd,
                unpriced_tokens: agent_cost[agent].unpriced_tokens,
            })
            .collect(),
        series: cost_series,
    };

    // 安装探针只碰文件系统与已配置的凭据，一次快照查一遍即可。
    let installed = detect::installed_agents(&report.selection);

    add_collected_model_timings(connection, start_ms, end_ms, &mut model_totals)?;
    let mut models: Vec<ModelSummary> = model_totals
        .into_iter()
        .map(|((agent, model), accrual)| accrual.into_summary(agent, model, total_tokens))
        .collect();
    models.sort_by_key(|model| Reverse(model.tokens));

    Ok(UsageSnapshot {
        antigravity_refresh: None,
        generated_at: Utc::now().to_rfc3339(),
        period: period.into(),
        is_demo: false,
        total_tokens,
        comparison_percent,
        comparison_available,
        series,
        agent_quotas: {
            // 一次快照一个时钟基准：所有 Agent、kimi/kimiwork 合并的新鲜度
            // 判定共用它，平局结果与查询顺序无关。
            let now_ms = Utc::now().timestamp_millis();
            AGENT_IDS
                .iter()
                .map(|agent| {
                    let windows = if !report.selection.contains(agent) {
                        Vec::new()
                    } else {
                        load_visible_agent_quota_windows(connection, agent, now_ms)?
                    };
                    let (note, note_at_ms) = if report.selection.contains(agent) {
                        match *agent {
                            "claude" => {
                                let failure = claude_quota_failure_note(connection, &windows)?;
                                (
                                    failure.as_ref().map(|item| item.message.clone()),
                                    failure.map(|item| item.at_ms),
                                )
                            }
                            "workbuddy" if storage::get_flag(connection, quota::WORKBUDDY_ENCRYPTED)? => (
                                Some(i18n::tr_in!(
                                    lang,
                                    "当前凭据格式暂不支持读取官方配额",
                                    "This credential format is not supported for official quota checks."
                                )),
                                None,
                            ),
                            "deepseek"
                                if !installed.contains(agent)
                                    && !windows.iter().any(|window| window.view.available) =>
                            {
                                (
                                    Some(i18n::tr_in!(
                                        lang,
                                        "可在「设置 → 数据来源」配置 DeepSeek 官方 API Key。",
                                        "Set a DeepSeek API key in Settings → Data sources."
                                    )),
                                    None,
                                )
                            }
                            _ => (None, None),
                        }
                    } else {
                        (None, None)
                    };
                    let binding_window_key = crate::domain::binding_quota_window(&windows)
                        .map(|window| window.key.clone());
                    Ok(AgentQuotaView {
                        agent: (*agent).to_owned(),
                        binding_window_key,
                        windows,
                        note,
                        note_at_ms,
                    })
                })
                .collect::<Result<Vec<_>>>()?
        },
        agents: AGENT_IDS
            .iter()
            .map(|agent| {
                let comps = components[agent];
                AgentSummary {
                    id: (*agent).to_owned(),
                    tokens: totals[agent],
                    input_uncached: comps.input_uncached,
                    cache_read: comps.cache_read,
                    cache_write: comps.cache_write,
                    output: comps.output,
                    share: share(totals[agent]),
                    // 有用量必然装了；反过来不成立，所以安装痕迹是主判据、
                    // 用量兜底（Antigravity 没有便宜可靠的安装探针）。
                    detected: installed.contains(agent) || totals[agent] > 0,
                }
            })
            .collect(),
        models,
        indexing: IndexingView {
            pending: report.backfill_pending,
        },
        sources: source_views(lang, report, sync::sync_view(connection).ok()),
        cost,
    })
}

fn average_prior_elapsed_windows(
    connection: &Connection,
    local_now: &chrono::DateTime<Local>,
    days: i64,
    remote_dedup: &mut RemoteDedupCache,
) -> Result<f64> {
    if days <= 0 {
        return Ok(0.0);
    }
    let today = local_now.date_naive();
    let elapsed = local_now.signed_duration_since(local_midnight(today)?);
    let mut windows = Vec::with_capacity(days as usize);
    for offset in 1..=days {
        let date = today - Duration::days(offset);
        let start = local_midnight(date)?;
        let next_start = local_midnight(date + Duration::days(1))?;
        let matching_end = (start + elapsed).min(next_start);
        let end_ms = matching_end
            .timestamp_millis()
            .saturating_add(1)
            .min(next_start.timestamp_millis());
        windows.push((start.timestamp_millis(), end_ms));
    }
    let Some(&(_, max_end)) = windows.first() else {
        return Ok(0.0);
    };
    let min_start = windows.last().map(|&(start, _)| start).unwrap_or(max_end);

    let in_any_window = |timestamp: i64| {
        windows
            .iter()
            .any(|&(start, end)| timestamp >= start && timestamp < end)
    };

    let mut total = 0_i64;
    let mut statement = connection.prepare(
        "SELECT occurred_at_ms, processed_tokens FROM usage_event
         WHERE occurred_at_ms >= ?1 AND occurred_at_ms < ?2",
    )?;
    let rows = statement
        .query_map(params![min_start, max_end], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })
        .context("failed to calculate comparison usage")?;
    for row in rows {
        let (timestamp, tokens) = row.context("failed to read comparison usage row")?;
        if in_any_window(timestamp) {
            total += tokens;
        }
    }
    for (_, timestamp, tokens) in
        load_deduped_remote_events(connection, min_start, max_end, remote_dedup)?
    {
        if in_any_window(timestamp) {
            total += tokens;
        }
    }
    Ok(total as f64 / days as f64)
}

fn period_bucket_count(period: &str, current_hour: u32) -> usize {
    match period {
        "week" => 7,
        "month" => 30,
        _ => current_hour.min(23) as usize + 1,
    }
}

/// 同一份只读快照内按 Agent 缓存本机已有事件的身份哈希集合，
/// 避免当前窗口与环比窗口在一次快照中重复全表哈希。
#[derive(Default)]
struct RemoteDedupCache {
    local_hashes_by_adapter: HashMap<String, HashSet<String>>,
}

impl RemoteDedupCache {
    fn local_hashes<'a>(
        &'a mut self,
        connection: &Connection,
        adapter: &str,
    ) -> Result<&'a HashSet<String>> {
        if !self.local_hashes_by_adapter.contains_key(adapter) {
            let mut query =
                connection.prepare("SELECT event_key FROM usage_event WHERE adapter_id = ?1")?;
            let keys = query.query_map([adapter], |row| row.get::<_, String>(0))?;
            let mut hashes = HashSet::new();
            for key in keys {
                let key = key?;
                hashes.insert(stable_hash(&format!("{adapter}|{key}")));
            }
            self.local_hashes_by_adapter
                .insert(adapter.to_owned(), hashes);
        }
        Ok(self
            .local_hashes_by_adapter
            .get(adapter)
            .expect("populated adapter entry"))
    }
}

/// 事件标识由 Agent 与来源自带的事件键决定，跨设备一致。同一份 Agent 日志被
/// 几台设备各自解析时（共享或迁移过的日志目录），远端行只在本机没有这条事件、
/// 且所属设备是持有它的远端设备里标识最小的一台时计入。未启用多机同步时直接快进返回。
fn load_deduped_remote_events(
    connection: &Connection,
    start_ms: i64,
    end_ms: i64,
    dedup_cache: &mut RemoteDedupCache,
) -> Result<Vec<(String, i64, i64)>> {
    let mut statement = connection.prepare(
        "SELECT event_id, adapter_id, occurred_at_ms, processed_tokens
         FROM remote_usage_event
         WHERE occurred_at_ms >= ?1 AND occurred_at_ms < ?2
           AND NOT EXISTS (
               SELECT 1 FROM remote_usage_event AS other_device
               WHERE other_device.event_id = remote_usage_event.event_id
                 AND other_device.device_id < remote_usage_event.device_id
           )
         ORDER BY occurred_at_ms",
    )?;
    let candidates = statement
        .query_map(params![start_ms, end_ms], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let mut deduped = Vec::with_capacity(candidates.len());
    for (id, adapter, timestamp, tokens) in candidates {
        if !dedup_cache
            .local_hashes(connection, &adapter)?
            .contains(&id)
        {
            deduped.push((adapter, timestamp, tokens));
        }
    }
    Ok(deduped)
}

#[cfg(test)]
fn load_events(connection: &Connection, start_ms: i64, end_ms: i64) -> Result<Vec<StoredEvent>> {
    load_events_with_cache(
        connection,
        start_ms,
        end_ms,
        &mut RemoteDedupCache::default(),
    )
}

fn load_events_with_cache(
    connection: &Connection,
    start_ms: i64,
    end_ms: i64,
    remote_dedup: &mut RemoteDedupCache,
) -> Result<Vec<StoredEvent>> {
    let mut statement = connection.prepare(
        "SELECT adapter_id, occurred_at_ms, processed_tokens, model,
                input_uncached_tokens, cache_read_tokens, cache_write_tokens, output_tokens,
                request_input_tokens, response_duration_ms, first_token_latency_ms, stream_duration_ms
         FROM usage_event
         WHERE occurred_at_ms >= ?1 AND occurred_at_ms < ?2
         ORDER BY occurred_at_ms",
    )?;
    let rows = statement.query_map(params![start_ms, end_ms], |row| {
        Ok(StoredEvent {
            adapter: row.get(0)?,
            timestamp: row.get(1)?,
            tokens: row.get(2)?,
            model: row.get(3)?,
            comps: token_components(row, 4)?,
            request_input_tokens: row.get(8)?,
            response_duration_ms: row.get(9)?,
            first_token_latency_ms: row.get(10)?,
            stream_duration_ms: row.get(11)?,
        })
    })?;
    let mut events: Vec<StoredEvent> = rows.filter_map(Result::ok).collect();

    // 远端同步事件只带处理量总数，不带模型或分量拆解（见架构约束：同步导出
    // 只含派生统计字段）；模型列给哨兵值 "synced-remote"、分量记 0，让这些
    // 事件在模型聚合里单列成"其他设备同步（无模型名）"，与本地确实缺模型名
    // 的 "unknown" 区分开，而不是混在一起被误读成一个叫"未标注"的模型。
    let remote = load_deduped_remote_events(connection, start_ms, end_ms, remote_dedup)?;
    if !remote.is_empty() {
        events.extend(
            remote
                .into_iter()
                .map(|(adapter, timestamp, tokens)| StoredEvent {
                    adapter,
                    timestamp,
                    tokens,
                    model: Some("synced-remote".to_owned()),
                    comps: TokenComponents::default(),
                    request_input_tokens: None,
                    response_duration_ms: None,
                    first_token_latency_ms: None,
                    stream_duration_ms: None,
                }),
        );
        events.sort_by_key(|event| event.timestamp);
    }
    Ok(events)
}

/// 从 `first` 起依次读未缓存输入、缓存读、缓存写、输出四列。
fn token_components(row: &rusqlite::Row<'_>, first: usize) -> rusqlite::Result<TokenComponents> {
    Ok(TokenComponents {
        input_uncached: row.get(first)?,
        cache_read: row.get(first + 1)?,
        cache_write: row.get(first + 2)?,
        output: row.get(first + 3)?,
    })
}

#[cfg(test)]
fn sum_tokens_between(connection: &Connection, start_ms: i64, end_ms: i64) -> Result<i64> {
    sum_tokens_between_with_cache(
        connection,
        start_ms,
        end_ms,
        &mut RemoteDedupCache::default(),
    )
}

fn sum_tokens_between_with_cache(
    connection: &Connection,
    start_ms: i64,
    end_ms: i64,
    remote_dedup: &mut RemoteDedupCache,
) -> Result<i64> {
    let local_total: i64 = connection
        .query_row(
            "SELECT COALESCE(SUM(processed_tokens), 0) FROM usage_event
             WHERE occurred_at_ms >= ?1 AND occurred_at_ms < ?2",
            params![start_ms, end_ms],
            |row| row.get(0),
        )
        .context("failed to calculate comparison usage")?;
    let remote_total: i64 = load_deduped_remote_events(connection, start_ms, end_ms, remote_dedup)
        .context("failed to calculate comparison usage")?
        .into_iter()
        .map(|(_, _, tokens)| tokens)
        .sum();
    Ok(local_total + remote_total)
}

use crate::domain::quota_window_rank;

fn capitalize_model(model: &str) -> String {
    let mut chars = model.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
        .unwrap_or_default()
}

/// Antigravity 桶名的分组前缀。`3p` 是官方分组 "Claude and GPT models"。
fn antigravity_group_label(prefix: &str) -> String {
    match prefix {
        "3p" => "Claude/GPT".into(),
        other => capitalize_model(other),
    }
}

pub(crate) fn quota_window_label(lang: Lang, adapter_id: &str, key: &str) -> String {
    // Antigravity 的窗口键是官方桶标识（如 gemini_weekly），美化展示。
    if adapter_id == "antigravity" {
        let lower = key.to_ascii_lowercase();
        if let Some(prefix) = lower.strip_suffix("_5h") {
            let model = antigravity_group_label(prefix);
            return format!("{model} · 5h");
        } else if let Some(prefix) = lower.strip_suffix("_weekly") {
            let model = antigravity_group_label(prefix);
            return i18n::tr_in!(lang, "{model} · 每周", "{model} · Weekly");
        } else if let Some(prefix) = lower.strip_suffix("_7d") {
            let model = antigravity_group_label(prefix);
            return format!("{model} · 7d");
        }
        return key.replace('_', " ");
    }
    // DeepSeek 余额窗口（balance_cny 等）：存的是金额不是百分比，前端按
    // window_key 特判渲染成金额。
    if crate::domain::is_balance_window(key) {
        return i18n::tr_in!(lang, "余额", "Balance");
    }
    match key {
        "five_hour" | "primary" => "Session".into(),
        "seven_day" | "secondary" => {
            if adapter_id == "claude" {
                i18n::tr_in!(lang, "每周 · 全模型", "Weekly · All")
            } else {
                i18n::tr_in!(lang, "每周", "Weekly")
            }
        }
        // Claude 套餐外按量付费的已用比例（月度预算）。
        "extra_usage" => i18n::tr_in!(lang, "超额用量", "Extra usage"),
        // Kimi Work 订阅周期的 OMNI 额度池。
        "monthly_cycle" => i18n::tr_in!(lang, "月度周期", "Monthly cycle"),
        other => {
            let model = other.strip_prefix("seven_day_").unwrap_or(other);
            let pretty = capitalize_model(model);
            i18n::tr_in!(lang, "每周 · {pretty}", "Weekly · {pretty}")
        }
    }
}

/// 按短窗 → 长窗 → 其余（字母序）返回一个 Agent 的全部官方窗口。
/// `now_ms` 由调用方捕获一次并贯穿本次读取：新鲜度（age、stale）必须以同一
/// 基准计算，否则相同 `collected_at` 的窗口会因查询先后拿到不同 age，让
/// kimi/kimiwork 合并的平局判定退化成"比查询顺序"（CI 实测翻车）。
fn load_agent_quota_windows(
    connection: &Connection,
    adapter_id: &str,
    now_ms: i64,
) -> Result<Vec<crate::domain::AgentQuotaWindow>> {
    // Cached Antigravity desktop RPC samples are outside the CLI quota source.
    let mut statement = connection.prepare(
        "SELECT window_key, remaining_percent, resets_at_ms, source_label, quality, collected_at_ms
         FROM quota_snapshot
         WHERE adapter_id = ?1
           AND (adapter_id <> 'antigravity' OR quality <> 'official_live')
         ORDER BY window_key",
    )?;
    let mut windows = statement
        .query_map([adapter_id], |row| {
            let key: String = row.get(0)?;
            Ok(crate::domain::AgentQuotaWindow {
                label: quota_window_label(i18n::current(), adapter_id, &key),
                view: quota_view_from_row(row, 1, now_ms)?,
                key,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    windows.sort_by_key(|window| quota_window_rank(&window.key));
    Ok(windows)
}

fn quota_candidate_is_better(
    current: &crate::domain::AgentQuotaWindow,
    candidate: &crate::domain::AgentQuotaWindow,
) -> bool {
    let current_usable = current.view.available && !current.view.reset_expired;
    let candidate_usable = candidate.view.available && !candidate.view.reset_expired;
    if current_usable != candidate_usable {
        return candidate_usable;
    }
    if current.view.stale != candidate.view.stale {
        return !candidate.view.stale;
    }
    let quality_rank = |quality: &str| match quality {
        "official_live" => 2,
        "official_snapshot" => 1,
        _ => 0,
    };
    let current_quality = quality_rank(&current.view.quality);
    let candidate_quality = quality_rank(&candidate.view.quality);
    if current_quality != candidate_quality {
        return candidate_quality > current_quality;
    }
    candidate.view.age_minutes.unwrap_or(f64::INFINITY)
        <= current.view.age_minutes.unwrap_or(f64::INFINITY)
}

/// Claude 直连失败说明：完全没有可用窗口时用于解释缺席；显式开启 OAuth 直连后，
/// 即使保留了上次成功的（或陈旧状态栏钩子的）窗口，也透出本次直连刷新失败原因。
pub(crate) fn claude_quota_failure_note(
    connection: &Connection,
    windows: &[crate::domain::AgentQuotaWindow],
) -> Result<Option<claude_oauth::ClaudeOauthFailure>> {
    let has_available = windows.iter().any(|window| window.view.available);
    let oauth_enabled = storage::get_flag(connection, claude_oauth::SETTING_KEY)?;
    if !has_available || oauth_enabled {
        claude_oauth::last_failure(connection)
    } else {
        Ok(None)
    }
}

/// Kimi Code 与 kimi-desktop 是同一可见额度身份。内部仍分桶拉取和缓存，
/// 输出快照时按窗口键合并：重复窗口取当前更可靠/更新的一份，月度周期保留。
/// 桌面快照与 `--quota-json` CLI 共用，保证两条出口对同一账本读出同一份窗口。
pub(crate) fn load_visible_agent_quota_windows(
    connection: &Connection,
    agent_id: &str,
    now_ms: i64,
) -> Result<Vec<crate::domain::AgentQuotaWindow>> {
    if agent_id != "kimi" {
        return load_agent_quota_windows(connection, agent_id, now_ms);
    }

    let mut merged: HashMap<String, crate::domain::AgentQuotaWindow> =
        load_agent_quota_windows(connection, "kimi", now_ms)?
            .into_iter()
            .map(|window| (window.key.clone(), window))
            .collect();
    for mut candidate in load_agent_quota_windows(connection, "kimiwork", now_ms)? {
        candidate.label = quota_window_label(i18n::current(), "kimi", &candidate.key);
        match merged.get(&candidate.key) {
            Some(current) if !quota_candidate_is_better(current, &candidate) => {}
            _ => {
                merged.insert(candidate.key.clone(), candidate);
            }
        }
    }

    let mut windows: Vec<_> = merged.into_values().collect();
    windows.sort_by_key(|window| quota_window_rank(&window.key));
    Ok(windows)
}

/// 从 `first` 起依次读剩余量、重置时刻、来源、质量、采集时刻五列，按 `now_ms`
/// 算新鲜度。
fn quota_view_from_row(
    row: &rusqlite::Row<'_>,
    first: usize,
    now_ms: i64,
) -> rusqlite::Result<QuotaView> {
    let remaining: f64 = row.get(first)?;
    let reset: Option<i64> = row.get(first + 1)?;
    let source: String = row.get(first + 2)?;
    let quality: String = row.get(first + 3)?;
    let collected_at_ms: i64 = row.get(first + 4)?;
    let now = now_ms;
    let age_minutes = ((now - collected_at_ms).max(0) as f64) / 60_000.0;
    let reset_expired = reset.is_some_and(|value| value <= now);
    let stale_after_minutes = if quality == "official_live" {
        7.0
    } else {
        15.0
    };
    Ok(QuotaView {
        available: true,
        remaining_percent: remaining,
        resets_in_minutes: reset
            .filter(|value| *value > now)
            .map(|value| (value - now) as f64 / 60_000.0),
        age_minutes: Some(age_minutes),
        collected_at_ms: (collected_at_ms > 0).then_some(collected_at_ms),
        stale: age_minutes > stale_after_minutes || reset_expired,
        reset_expired,
        source_label: source,
        quality,
    })
}

/// 单窗口读取的测试便利入口。真实路径（快照、CLI）必须捕获一次 `now_ms`
/// 走 `load_agent_quota_windows`，保证同一次读取内所有窗口的新鲜度基准一致。
#[cfg(test)]
fn load_quota(connection: &Connection, adapter_id: &str, window_key: &str) -> Result<QuotaView> {
    let row = connection.query_row(
        "SELECT remaining_percent, resets_at_ms, source_label, quality, collected_at_ms
         FROM quota_snapshot WHERE adapter_id = ?2 AND window_key = ?1",
        params![window_key, adapter_id],
        |row| quota_view_from_row(row, 0, Utc::now().timestamp_millis()),
    );

    match row {
        Ok(view) => Ok(view),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(QuotaView {
            available: false,
            remaining_percent: 0.0,
            resets_in_minutes: None,
            age_minutes: None,
            collected_at_ms: None,
            stale: false,
            reset_expired: false,
            source_label: "暂无可靠来源".into(),
            quality: "unavailable".into(),
        }),
        Err(error) => Err(error.into()),
    }
}

fn source_views(lang: Lang, report: ScanReport, sync_status: Option<SyncView>) -> Vec<SourceView> {
    let discovered = |id: &str| report.discovered.get(id).copied().unwrap_or(0);
    let refreshed = |id: &str| report.refreshed.get(id).copied().unwrap_or(0);
    let errors = |id: &str| report.errors.get(id).copied().unwrap_or(0);
    // 中文按量词拼，英文按单复数取名词。
    let scanned = |adapter: &str, found: &str, unit: &str, (one, other): (&str, &str)| {
        let found_count = discovered(adapter);
        let refreshed_count = refreshed(adapter);
        let noun = if found_count == 1 { one } else { other };
        i18n::tr_in!(
            lang,
            "发现 {found_count} {found}，本次更新 {refreshed_count} {unit}。",
            "Found {found_count} {noun}, {refreshed_count} updated in this scan."
        )
    };
    let partial_label = || i18n::tr_in!(lang, "数据不完整", "Incomplete data");
    let exact_label = || i18n::tr_in!(lang, "精确解析", "Parsed exactly");
    // 读不了的存储形态（如 OpenCode 1.2+ 的 SQLite）也是覆盖缺口：
    // 此时的 0 是"读不到"而非"没用过"，必须标数据不完整。
    let local = |adapter: &str, id: &str, label: String, scanned: String, note: String| {
        let diagnostics = report.diagnostics.get(adapter).cloned().unwrap_or_default();
        let errors = errors(adapter);
        let gaps = report
            .coverage_gaps
            .get(adapter)
            .cloned()
            .unwrap_or_default();
        let partial = diagnostics.partial_sources > 0 || errors > 0 || !gaps.is_empty();
        let gaps = if gaps.is_empty() {
            String::new()
        } else {
            match lang {
                Lang::Zh => format!("{}。", gaps.join("；")),
                Lang::En => format!("{}. ", gaps.join("; ")),
            }
        };
        let coverage = coverage_detail(lang, &diagnostics, errors);
        SourceView {
            id: id.into(),
            kind: "local".into(),
            label,
            detail: i18n::tr_in!(
                lang,
                "{scanned}{coverage}{gaps}{note}",
                "{scanned} {coverage}{gaps}{note}"
            ),
            scan_summary: Some(scanned),
            quality: if partial { "partial" } else { "exact" }.into(),
            quality_label: if partial {
                partial_label()
            } else {
                exact_label()
            },
        }
    };
    let official = |id: &str, label: String, detail: String| SourceView {
        id: id.into(),
        kind: "official".into(),
        label,
        detail,
        scan_summary: None,
        quality: "official".into(),
        quality_label: i18n::tr_in!(lang, "官方", "Official"),
    };
    let mut views = vec![
        official(
            "codex-quota",
            i18n::tr_in!(lang, "ChatGPT / Codex 官方配额", "ChatGPT / Codex official quota"),
            i18n::tr_in!(
                lang,
                "采集主、次官方滚动窗口；桌面小组件仅展示主短窗，完整视图同时展示两者。优先读取本机 ChatGPT / Codex app-server，失败时使用带时间标记的日志快照。",
                "Collects the primary and secondary official rolling windows; the desktop widget shows only the short primary window, and the expanded view shows both. Reads the local ChatGPT / Codex app-server first and falls back to a timestamped log snapshot."
            ),
        ),
        local(
            "codex",
            "codex-local",
            i18n::tr_in!(lang, "ChatGPT / Codex 本地 Token", "ChatGPT / Codex local tokens"),
            scanned(
                "codex",
                "个近期会话",
                "个",
                ("recent session", "recent sessions"),
            ),
            i18n::tr_in!(
                lang,
                "累计快照按正增量入账；总量包含未缓存输入、缓存读取与输出，子项不重复相加。",
                "Cumulative snapshots are counted by their positive increments; the total includes uncached input, cache reads and output, and the parts are not added twice."
            ),
        ),
        local(
            "claude",
            "claude-local",
            i18n::tr_in!(lang, "Claude Code 本地 Token", "Claude Code local tokens"),
            scanned(
                "claude",
                "个近期会话",
                "个",
                ("recent session", "recent sessions"),
            ),
            i18n::tr_in!(
                lang,
                "重复消息跨会话按消息标识合并；总量包含缓存读取，配额不推算。",
                "Duplicate messages are merged across sessions by message ID; the total includes cache reads, and quota is never inferred."
            ),
        ),
        local(
            "zcode",
            "zcode-local",
            i18n::tr_in!(lang, "GLM 本地 Token", "GLM local tokens"),
            scanned(
                "zcode",
                "个用量库",
                "个",
                ("usage database", "usage databases"),
            ),
            i18n::tr_in!(
                lang,
                "只读取 model_usage 统计表的逐请求计数，主会话与子代理均覆盖；不读取消息内容表。",
                "Reads only the per-request counts in the model_usage table, covering both main sessions and subagents; the message content table is never read."
            ),
        ),
        local(
            "opencode",
            "opencode-local",
            i18n::tr_in!(lang, "OpenCode 本地 Token", "OpenCode local tokens"),
            scanned(
                "opencode",
                "条近期消息",
                "条",
                ("recent message", "recent messages"),
            ),
            i18n::tr_in!(
                lang,
                "按消息标识统计本机助手请求。V2 提供请求阶段计时，会话总量中的辅助调用不计入此处。",
                "Counts local assistant requests by message ID. V2 provides request-phase timing. Auxiliary calls recorded only in session totals are excluded."
            ),
        ),
        local(
            "kimi",
            "kimi-local",
            i18n::tr_in!(lang, "Kimi 本地 Token", "Kimi local tokens"),
            scanned(
                "kimi",
                "个 wire.jsonl",
                "个",
                ("wire.jsonl file", "wire.jsonl files"),
            ),
            i18n::tr_in!(
                lang,
                "只计单轮增量（usageScope=turn）与旧版 StatusUpdate（按 message_id 取分量最大值）；Kimi Work 桌面版内嵌同源内核，其会话目录一并扫描，项目归属取自各自的会话索引；未安装时保持为 0，不做推算。",
                "Counts only per-turn increments (usageScope=turn) and legacy StatusUpdate records (the largest value per message_id); the Kimi Work desktop app embeds the same core, so its session directory is scanned too, with projects taken from each app's session index; stays at 0 when not installed, with no estimate."
            ),
        ),
        official(
            "antigravity-quota",
            i18n::tr_in!(lang, "Antigravity 官方配额", "Antigravity official quota"),
            i18n::tr_in!(
                lang,
                "官方配额来自 Antigravity CLI（agy）的 statusLine 快照。没有快照时显示为不可用。",
                "Official quotas come from Antigravity CLI (agy) statusLine snapshots. Quotas are unavailable until a snapshot is received."
            ),
        ),
        local(
            "antigravity",
            "antigravity-live",
            i18n::tr_in!(lang, "Antigravity 用量", "Antigravity usage"),
            scanned("antigravity", "个会话", "个", ("session", "sessions")),
            i18n::tr_in!(
                lang,
                "从桌面版、IDE 和 CLI（agy）的本地会话库读取各模型的 Token 用量，项目取自对应的会话摘要库。旧版 IDE 会话通过运行中的本机语言服务读取。按响应 ID 去重。",
                "Reads per-model token usage from the local conversation databases of the desktop app, IDE, and CLI (agy). Projects come from the corresponding conversation summaries. Older IDE sessions are read through the running local language server. Usage is deduplicated by response ID."
            ),
        ),
        official(
            "qoder-quota",
            i18n::tr_in!(lang, "Qoder 官方配额", "Qoder official quota"),
            i18n::tr_in!(
                lang,
                "账户级 Credits 覆盖 Qoder、QoderWork 与 Qoder CLI；通过用户提供的官网 Cookie 读取，不读取或解密客户端登录凭据，也不把本地遥测的零 token 当作用量。",
                "Account-level credits cover Qoder, QoderWork and Qoder CLI. They are read with the website cookie you provide; client sign-in credentials are never read or decrypted, and the zero tokens in local telemetry are not counted as usage."
            ),
        ),
        official(
            "opencode-go-quota",
            i18n::tr_in!(lang, "OpenCode Go 官方配额", "OpenCode Go official quota"),
            i18n::tr_in!(
                lang,
                "从本机凭据（OPENCODE_GO_API_KEY 环境变量、OpenCode auth.json 或 pi auth.json 的 opencode-go key）读取，一次实时 GET 官方接口，展示 5 小时/每周/每月滚动窗口；接口形状取自参考实现，2026-09-19 真机核验读数准确。",
                "Uses local credentials (the OPENCODE_GO_API_KEY environment variable, or the opencode-go key in OpenCode auth.json or pi auth.json) for one live GET to the official endpoint, and shows the 5-hour, weekly and monthly rolling windows. The endpoint shape comes from a reference implementation; readings were verified on a real machine on 2026-09-19."
            ),
        ),
        official(
            "deepseek-quota",
            i18n::tr_in!(lang, "DeepSeek 官方余额", "DeepSeek official balance"),
            i18n::tr_in!(
                lang,
                "通过官方接口按币种显示账户余额。可在「设置 → 数据来源」填写 API Key，或使用环境变量和已配置的 OpenCode、pi 凭据。",
                "Shows the account balance by currency using the official API. Enter an API key in Settings → Data sources or use existing credentials from the environment, OpenCode, or pi."
            ),
        ),
        local(
            "grok",
            "grok-local",
            i18n::tr_in!(lang, "Grok Build 本地 Token", "Grok Build local tokens"),
            scanned(
                "grok",
                "个 updates.jsonl",
                "个",
                ("updates.jsonl file", "updates.jsonl files"),
            ),
            i18n::tr_in!(
                lang,
                "只计 `_x.ai/session/update` 中带 usage 的单轮记录（按 prompt_id 去重取最后一次）；未安装 Grok Build 时保持为 0，不做推算。",
                "Counts only per-turn `_x.ai/session/update` records that carry usage (deduplicated by prompt_id, keeping the last); stays at 0 when Grok Build is not installed, with no estimate."
            ),
        ),
        official(
            "grok-quota",
            i18n::tr_in!(lang, "Grok Build 官方配额", "Grok Build official quota"),
            i18n::tr_in!(
                lang,
                "读取 Grok CLI 统一日志中的 billing credits 快照（creditUsagePercent + 周期结束时间）；质量为官方快照，非实时 HTTP 拉取。未运行过 grok 或日志无账单记录时显示不可用。",
                "Reads the billing credits snapshot (creditUsagePercent and the cycle end time) from the Grok CLI unified log. It is an official snapshot, not a live HTTP fetch. Shows as unavailable if grok has never run or the log has no billing records."
            ),
        ),
        local(
            "pi",
            "pi-local",
            i18n::tr_in!(lang, "Pi 本地 Token", "Pi local tokens"),
            scanned("pi", "个会话文件", "个", ("session file", "session files")),
            i18n::tr_in!(
                lang,
                "pi 是 harness，自身没有 coding plan：逐请求计数按 provider 响应标识去重，并按 provider 归属到对应计量卡片（GLM Coding Plan 记入 GLM、Qwen Token Plan 记入 Qwen、OpenCode Go 记入 OpenCode、Kimi Code 订阅记入 Kimi、ChatGPT 订阅记入 Codex、其余留在 Pi）；fork/clone 复制不重复入账，摘要生成与工具内嵌调用的用量一并计入，项目归属只取会话头里的工作目录。",
                "pi is a harness with no coding plan of its own. Per-request counts are deduplicated by provider response ID and attributed by provider to the matching usage card (GLM Coding Plan to GLM, Qwen Token Plan to Qwen, OpenCode Go to OpenCode, Kimi Code subscriptions to Kimi, ChatGPT subscriptions to Codex, the rest stays in Pi). Fork and clone copies are not counted twice, usage from summary generation and tool-embedded calls is included, and the project comes only from the working directory in the session header."
            ),
        ),
        local(
            "workbuddy",
            "workbuddy-local",
            i18n::tr_in!(lang, "WorkBuddy 本地 Token", "WorkBuddy local tokens"),
            scanned(
                "workbuddy",
                "个会话文件",
                "个",
                ("session file", "session files"),
            ),
            i18n::tr_in!(
                lang,
                "读取 CodeBuddy Code 与 WorkBuddy 的会话转录，只计已完成的回复与工具调用，同一消息按标识取分量最大值；未安装时保持为 0，不做推算。",
                "Reads CodeBuddy Code and WorkBuddy session transcripts and counts only completed replies and tool calls, taking the largest value per message ID; stays at 0 when not installed, with no estimate."
            ),
        ),
        local(
            "hermes",
            "hermes-local",
            i18n::tr_in!(lang, "Hermes 本地 Token", "Hermes local tokens"),
            scanned(
                "hermes",
                "个用量库",
                "个",
                ("usage database", "usage databases"),
            ),
            i18n::tr_in!(
                lang,
                "只读取 state.db 的用量统计表，不读消息内容；全部消耗都计入 Hermes，官方套餐余量由对应来源独立展示。",
                "Reads only the usage table in state.db, never message content; all usage stays under Hermes, while official plan quotas are shown independently by their own sources."
            ),
        ),
        local(
            "minimax",
            "minimax-local",
            i18n::tr_in!(lang, "MiniMax Code 本地 Token", "MiniMax Code local tokens"),
            scanned(
                "minimax",
                "个用量库",
                "个",
                ("usage database", "usage databases"),
            ),
            i18n::tr_in!(
                lang,
                "只读取 runtime-state.sqlite 的逐请求用量表与会话工作目录，不读消息内容；主会话、子任务与定时会话均计入。表结构取自公开参考实现，尚未用真实安装的数据核对。",
                "Reads only the per-request usage table and session working directories in runtime-state.sqlite, never message content; main sessions, subtasks and scheduled sessions are all counted. The table layout comes from a public reference implementation and has not been checked against a real installation."
            ),
        ),
        local(
            "dsh",
            "dsh-local",
            i18n::tr_in!(lang, "DeepSeek Harness 本地 Token", "DeepSeek Harness local tokens"),
            scanned("dsh", "个会话", "个", ("session", "sessions")),
            i18n::tr_in!(
                lang,
                "读取 ~/.dsh/sessions 下每个会话最新一代的日志，不读消息内容；回复、失败重试与压缩摘要都是真实调用，一并计入，fork 继承的父会话前缀不重复入账。走 coding plan 的用量按路由记到对应计量卡片（GLM、Kimi、Qwen、OpenCode Go、ChatGPT 订阅），DeepSeek 官方 API 与平台余额留在这张卡。格式按 DSH 源码核对，尚未用真实安装的数据核对。",
                "Reads the latest-generation log of each session under ~/.dsh/sessions, never message content. Replies, failed retries and compaction summaries are real calls and are all counted; the parent-session prefix a fork inherits is not counted twice. Usage on a coding plan is routed to the matching usage card (GLM, Kimi, Qwen, OpenCode Go, ChatGPT subscription), and DeepSeek official API usage and platform balance stay on this card. The format was checked against the DSH source but not against a real installation."
            ),
        ),
    ];

    // 默认关闭：没开启时不列这一行，免得把"未开启"误读成"没用过"。
    let cursor_has_gaps = report
        .coverage_gaps
        .get("cursor")
        .is_some_and(|gaps| !gaps.is_empty());
    if discovered("cursor") > 0 || cursor_has_gaps {
        let days = discovered("cursor");
        let refreshed_days = refreshed("cursor");
        let day_noun = i18n::plural(days, "day", "days");
        let mut cursor = local(
            "cursor",
            "cursor-local",
            i18n::tr_in!(lang, "Cursor Token（账号级）", "Cursor tokens (account-level)"),
            i18n::tr_in!(
                lang,
                "近 {days} 天按日读取，本次更新 {refreshed_days} 天。",
                "Read day by day for the last {days} {day_noun}, {refreshed_days} updated in this scan."
            ),
            i18n::tr_in!(
                lang,
                "用量来自 cursor.com 仪表盘的逐次事件，含这个账号在所有设备上的用量，不参与多设备同步；已过去的日子只拉一次，今天和昨天每 15 分钟重拉。登录会话每次从 Cursor 的本机状态库现读，不落库。接口不带工作目录，用量不归入项目；价目表没有的模型计入未计价。",
                "Usage comes from per-event records on the cursor.com dashboard and includes this account's usage on every device, so it is excluded from device sync. Past days are fetched once; today and yesterday are fetched again every 15 minutes. The sign-in session is read from Cursor's local state database each time and is never stored. The endpoint has no working directory, so usage is not attributed to projects; models missing from the price table count as unpriced."
            ),
        );
        // 按日读取的说明不是"发现 … 本次更新 …"那句扫描摘要。
        cursor.scan_summary = None;
        views.push(cursor);
    }

    // 没用过 aicross 的机器不列这一行。
    if discovered("aicross") > 0 {
        views.push(local(
            "aicross",
            "aicross-local",
            i18n::tr_in!(lang, "aicross 派发用量", "aicross dispatch usage"),
            scanned("aicross", "个月度记录文件", "个", ("monthly record file", "monthly record files")),
            i18n::tr_in!(
                lang,
                "读取 aicross 在 ~/.aicross/usage 下写的派发用量记录，只含用量与归属，不含任务和回答。aicross 派发 Claude、Codex、pi 时不保存会话，这些调用不在各家自己的日志里，按执行的 Agent 记到对应卡片（pi 再按 provider 归属）；Kimi 与 Antigravity 的派发仍由各自的日志统计，不重复计入。",
                "Reads the dispatch usage records aicross writes under ~/.aicross/usage, which hold usage and attribution only, never the task or the answer. aicross does not save sessions when it dispatches Claude, Codex or pi, so those calls are absent from each agent's own logs and are credited to the agent that ran them (pi usage is then attributed by provider). Kimi and Antigravity dispatches are still counted from their own logs and are not counted twice."
            ),
        ));
    }

    if let Some(sync_status) = sync_status.filter(|status| status.enabled) {
        let device_count = sync_status.devices.len();
        let remote_events: i64 = sync_status.devices.iter().map(|device| device.events).sum();
        let failed = sync_status.last_error.is_some();
        views.push(SourceView {
            id: "device-sync".into(),
            kind: "sync".into(),
            label: i18n::tr_in!(lang, "多设备同步", "Device sync"),
            detail: match (&sync_status.last_error, device_count) {
                (Some(error), _) => i18n::tr_in!(
                    lang,
                    "上次同步未完全成功：{error}。合并数字可能滞后，本机统计不受影响。",
                    "The last sync did not fully succeed: {error}. Merged numbers may lag behind; local statistics are not affected."
                ),
                (None, 0) => i18n::tr_in!(
                    lang,
                    "已开启文件夹同步，暂无其他设备的导出文件。其他电脑指向同一文件夹后会自动合并。",
                    "Folder sync is on, but no other device has exported to it yet. Another computer's data merges automatically once it points to the same folder."
                ),
                (None, count) => {
                    let devices = i18n::plural(count, "device", "devices");
                    let events = i18n::plural(remote_events, "usage event", "usage events");
                    i18n::tr_in!(
                        lang,
                        "已合并 {count} 台其他设备的 {remote_events} 条统计事件；导出只含事件标识、Agent、时间与 token 数，不含任何对话内容。",
                        "Merged {remote_events} {events} from {count} other {devices}. Exports contain only event IDs, agents, times and token counts, never conversation content."
                    )
                }
            },
            scan_summary: None,
            quality: if failed { "partial" } else { "exact" }.into(),
            quality_label: if failed {
                partial_label()
            } else {
                exact_label()
            },
        });
    }

    views.retain(|source| {
        source.kind == "sync"
            || source
                .id
                .split_once('-')
                .is_some_and(|(id, _)| report.selection.scans(id))
    });
    views
}

fn coverage_detail(lang: Lang, diagnostics: &AdapterDiagnostics, errors: usize) -> String {
    if diagnostics.partial_sources == 0 && errors == 0 {
        return String::new();
    }

    // 口径校验失败与"内容没读到"性质不同：前者说明读到的数字本身可能是错的，
    // 后者只是少算。两句分开写，不能混成一句"可能不完整"糊过去。
    let mismatched = (diagnostics.total_mismatches > 0).then(|| {
        let mismatches = diagnostics.total_mismatches;
        let readings = i18n::plural(mismatches, "reading disagrees", "readings disagree");
        i18n::tr_in!(
            lang,
            "⚠️ {mismatches} 条读数与来源自报的总量不一致，说明本版本对该来源的字段口径可能有误，显示的数字请勿采信，已记录待修正；",
            "⚠️ {mismatches} {readings} with the total the source reports, so this version may be reading this source's fields wrongly. Don't rely on the numbers shown; the issue has been recorded for a fix. "
        )
    });
    let skipped_lines =
        diagnostics.malformed_lines + diagnostics.unreadable_lines + diagnostics.rejected_events;
    let skipped = (diagnostics.partial_sources > 0 && skipped_lines > 0).then(|| {
        let sessions = diagnostics.partial_sources;
        let malformed = diagnostics.malformed_lines;
        let unreadable = diagnostics.unreadable_lines;
        let rejected = diagnostics.rejected_events;
        let session_noun = i18n::plural(sessions, "session has", "sessions have");
        let malformed_noun = i18n::plural(malformed, "line", "lines");
        let unreadable_noun = i18n::plural(unreadable, "line", "lines");
        let rejected_noun = i18n::plural(rejected, "identity conflict", "identity conflicts");
        i18n::tr_in!(
            lang,
            "{sessions} 个会话存在未计入的 JSONL 内容（格式异常 {malformed} 行、文本读取失败 {unreadable} 行、身份冲突 {rejected} 条）；",
            "{sessions} {session_noun} JSONL content that was not counted ({malformed} malformed {malformed_noun}, {unreadable} unreadable {unreadable_noun}, {rejected} {rejected_noun}). "
        )
    });
    let failed = (errors > 0).then(|| {
        let sessions = i18n::plural(errors, "session", "sessions");
        i18n::tr_in!(
            lang,
            "另有 {errors} 个会话未能完成更新；",
            "{errors} more {sessions} could not be updated. "
        )
    });
    let mismatched = mismatched.unwrap_or_default();
    let skipped = skipped.unwrap_or_default();
    let failed = failed.unwrap_or_default();
    i18n::tr_in!(
        lang,
        "{mismatched}{skipped}{failed}本周期总量仅覆盖成功解析的记录，可能不完整。",
        "{mismatched}{skipped}{failed}Totals for this period cover only the records that parsed successfully and may be incomplete. "
    )
}

/// 统计周期归一化：未知值按 today 处理；返回周期名与起始日（含今天共 1/7/30 天）。
fn period_start(requested_period: &str, today: NaiveDate) -> (&'static str, NaiveDate) {
    match requested_period {
        "week" => ("week", today - Duration::days(6)),
        "month" => ("month", today - Duration::days(29)),
        _ => ("today", today),
    }
}

fn local_midnight(date: NaiveDate) -> Result<chrono::DateTime<Local>> {
    let naive = date
        .and_hms_opt(0, 0, 0)
        .context("invalid local midnight")?;
    // 夏令时在午夜跳表的地区（智利、巴拉圭等）当天没有 00:00，取跳过后的第一刻。
    Local
        .from_local_datetime(&naive)
        .earliest()
        .or_else(|| {
            Local
                .from_local_datetime(&(naive + Duration::hours(1)))
                .earliest()
        })
        .context("local midnight is unavailable")
}

fn bucket_label(lang: Lang, period: &str, start: NaiveDate, index: usize) -> String {
    if period == "today" {
        return format!("{index:02}:00");
    }
    let date = start + Duration::days(index as i64);
    if period == "week" {
        return match date.weekday() {
            Weekday::Mon => i18n::tr_in!(lang, "周一", "Mon"),
            Weekday::Tue => i18n::tr_in!(lang, "周二", "Tue"),
            Weekday::Wed => i18n::tr_in!(lang, "周三", "Wed"),
            Weekday::Thu => i18n::tr_in!(lang, "周四", "Thu"),
            Weekday::Fri => i18n::tr_in!(lang, "周五", "Fri"),
            Weekday::Sat => i18n::tr_in!(lang, "周六", "Sat"),
            Weekday::Sun => i18n::tr_in!(lang, "周日", "Sun"),
        };
    }
    let day = date.day();
    let month = date.format("%b");
    i18n::tr_in!(lang, "{day} 日", "{month} {day}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn test_local_time(date: NaiveDate, hour: u32) -> chrono::DateTime<Local> {
        Local
            .from_local_datetime(&date.and_hms_opt(hour, 0, 0).unwrap())
            .single()
            .unwrap()
    }

    fn insert_test_usage(
        connection: &Connection,
        event_key: &str,
        occurred_at_ms: i64,
        tokens: i64,
    ) {
        connection
            .execute(
                "INSERT INTO usage_event (
                    adapter_id, event_key, occurred_at_ms, session_id,
                    model, input_uncached_tokens, cache_read_tokens,
                    cache_write_tokens, output_tokens, reasoning_tokens,
                    processed_tokens, quality
                 ) VALUES ('codex', ?1, ?2, 'session', NULL, ?3, 0, 0, 0, 0, ?3, 'exact')",
                params![event_key, occurred_at_ms, tokens],
            )
            .unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_test_usage_full(
        connection: &Connection,
        event_key: &str,
        adapter_id: &str,
        occurred_at_ms: i64,
        model: Option<&str>,
        input_uncached: i64,
        cache_read: i64,
        cache_write: i64,
        output: i64,
    ) {
        let processed = input_uncached + cache_read + cache_write + output;
        connection
            .execute(
                "INSERT INTO usage_event (
                    adapter_id, event_key, occurred_at_ms, session_id,
                    model, input_uncached_tokens, cache_read_tokens,
                    cache_write_tokens, output_tokens, reasoning_tokens,
                    processed_tokens, quality
                 ) VALUES (?1, ?2, ?3, 'session', ?4, ?5, ?6, ?7, ?8, 0, ?9, 'exact')",
                params![
                    adapter_id,
                    event_key,
                    occurred_at_ms,
                    model,
                    input_uncached,
                    cache_read,
                    cache_write,
                    output,
                    processed,
                ],
            )
            .unwrap();
    }

    fn insert_test_response_sample(
        connection: &Connection,
        event_key: &str,
        adapter: &str,
        model: &str,
        timestamp: i64,
        output: i64,
        duration: Option<i64>,
    ) {
        // 输入远大于输出，确保速率分子不会误用 processed tokens。
        insert_test_usage_full(
            connection,
            event_key,
            adapter,
            timestamp,
            Some(model),
            1000,
            0,
            0,
            output,
        );
        connection
            .execute(
                "UPDATE usage_event SET response_duration_ms = ?1
                 WHERE adapter_id = ?2 AND event_key = ?3",
                params![duration, adapter, event_key],
            )
            .unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_test_session_event(
        connection: &Connection,
        event_key: &str,
        adapter_id: &str,
        session_id: &str,
        occurred_at_ms: i64,
        model: Option<&str>,
        input_uncached: i64,
        cache_read: i64,
        cache_write: i64,
        output: i64,
    ) {
        let processed = input_uncached + cache_read + cache_write + output;
        connection
            .execute(
                "INSERT INTO usage_event (
                    adapter_id, event_key, occurred_at_ms, session_id,
                    model, input_uncached_tokens, cache_read_tokens,
                    cache_write_tokens, output_tokens, reasoning_tokens,
                    processed_tokens, quality
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10, 'exact')",
                params![
                    adapter_id,
                    event_key,
                    occurred_at_ms,
                    session_id,
                    model,
                    input_uncached,
                    cache_read,
                    cache_write,
                    output,
                    processed,
                ],
            )
            .unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_test_project_event(
        connection: &Connection,
        event_key: &str,
        adapter_id: &str,
        session_id: &str,
        occurred_at_ms: i64,
        model: Option<&str>,
        processed: i64,
        project_path: Option<&str>,
    ) {
        connection
            .execute(
                "INSERT INTO usage_event (
                    adapter_id, event_key, occurred_at_ms, session_id,
                    model, input_uncached_tokens, cache_read_tokens,
                    cache_write_tokens, output_tokens, reasoning_tokens,
                    processed_tokens, quality, project_path
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, 0, 0, ?6, 'exact', ?7)",
                params![
                    adapter_id,
                    event_key,
                    occurred_at_ms,
                    session_id,
                    model,
                    processed,
                    project_path,
                ],
            )
            .unwrap();
    }

    #[test]
    fn projects_aggregate_across_agents_and_keep_unattributed_usage_separate() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);
        let at = |hour: u32| test_local_time(today, hour).timestamp_millis();

        // 路径刻意用不存在的盘符：不命中任何规则、也没有 .git 可找，
        // 走"按原样呈现"的兜底，结果与真机文件系统无关。
        // 同一个项目下两个 Agent、三个会话。
        insert_test_project_event(
            &connection,
            "a",
            "codex",
            "sess-1",
            at(8),
            Some("gpt-5"),
            100,
            Some("Z:/metrik-tests/alpha"),
        );
        insert_test_project_event(
            &connection,
            "b",
            "codex",
            "sess-1",
            at(9),
            Some("gpt-5"),
            50,
            Some("Z:/metrik-tests/alpha"),
        );
        insert_test_project_event(
            &connection,
            "c",
            "claude",
            "sess-2",
            at(10),
            Some("claude-sonnet"),
            30,
            Some("Z:/metrik-tests/alpha"),
        );
        insert_test_project_event(
            &connection,
            "d",
            "codex",
            "sess-3",
            at(7),
            Some("gpt-5"),
            20,
            Some("Z:/metrik-tests/beta"),
        );
        // 读不到项目归属的用量不并进任何项目。
        insert_test_project_event(
            &connection,
            "e",
            "antigravity",
            "cascade-1",
            at(11),
            Some("gemini"),
            7,
            None,
        );

        let result = projects_at(&connection, "today", local_now).unwrap();

        assert_eq!(result.total_projects, 2);
        assert!(!result.truncated);
        let first = &result.projects[0];
        assert_eq!(first.path, "Z:/metrik-tests/alpha");
        assert_eq!(first.label, "alpha");
        assert_eq!(first.tokens, 180);
        assert_eq!(first.event_count, 3);
        assert_eq!(first.session_count, 2);
        assert_eq!(first.agents, vec!["codex", "claude"]);
        assert_eq!(first.last_ms, at(10));
        assert!(!first.pinned);
        assert_eq!(result.projects[1].path, "Z:/metrik-tests/beta");
        assert_eq!(result.unattributed_tokens, 7);
        assert_eq!(result.unattributed_agents, vec!["antigravity"]);
        assert_eq!(result.hidden_tokens, 0);
    }

    #[test]
    fn grouping_rules_merge_subdirectories_and_hide_configured_paths() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        crate::projects::save_rules(
            &connection,
            crate::projects::ProjectRules {
                roots: vec!["Z:/metrik-tests/budget".into()],
                hidden: vec!["Z:/metrik-tests/scrap".into()],
            },
        )
        .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);
        let at = |hour: u32| test_local_time(today, hour).timestamp_millis();

        // 登记根下的三个子目录归并成一行。
        for (id, sub, tokens) in [
            ("a", "Z:/metrik-tests/budget", 100),
            ("b", "Z:/metrik-tests/budget/data/raw", 40),
            ("c", "Z:/metrik-tests/budget/data/raw/part1", 10),
        ] {
            insert_test_project_event(
                &connection,
                id,
                "claude",
                "sess-1",
                at(8),
                Some("claude-sonnet"),
                tokens,
                Some(sub),
            );
        }
        // 隐藏目录下的用量单列，不出现在项目里。
        insert_test_project_event(
            &connection,
            "d",
            "codex",
            "sess-2",
            at(9),
            Some("gpt-5"),
            30,
            Some("Z:/metrik-tests/scrap/tmp"),
        );

        let result = projects_at(&connection, "today", local_now).unwrap();

        assert_eq!(result.total_projects, 1);
        let merged = &result.projects[0];
        assert_eq!(merged.path, "Z:/metrik-tests/budget");
        assert_eq!(merged.tokens, 150);
        assert!(merged.pinned);
        assert_eq!(result.hidden_tokens, 30);
        assert_eq!(result.unattributed_tokens, 0);

        // 会话明细用同一套规则：sess-1 的项目是归并后的根。
        let sessions = sessions_at(&connection, "today", local_now).unwrap();
        let merged_session = sessions
            .sessions
            .iter()
            .find(|session| session.session_id == "sess-1")
            .unwrap();
        assert_eq!(
            merged_session.project.as_deref(),
            Some("Z:/metrik-tests/budget")
        );
        assert_eq!(merged_session.project_label.as_deref(), Some("budget"));
        // 全部事件被隐藏的会话不带项目标注。
        let hidden_session = sessions
            .sessions
            .iter()
            .find(|session| session.session_id == "sess-2")
            .unwrap();
        assert_eq!(hidden_session.project, None);
    }

    #[test]
    fn report_projects_bucket_weekly_trends_with_recent_delta() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);
        let at_days_ago = |days: i64, hour: u32| {
            test_local_time(today - Duration::days(days), hour).timestamp_millis()
        };

        // 近 7 天 60、再前 7 天 40 → 环比 +50%；更早的 20 落进更旧的周桶。
        for (id, days_ago, tokens) in [("a", 1_i64, 60_i64), ("b", 9, 40), ("c", 30, 20)] {
            insert_test_project_event(
                &connection,
                id,
                "codex",
                "sess-1",
                at_days_ago(days_ago, 8),
                Some("gpt-5"),
                tokens,
                Some("Z:/metrik-tests/alpha"),
            );
        }

        let report = report_at(&connection, local_now).unwrap();

        assert_eq!(report.projects.len(), 1);
        let row = &report.projects[0];
        assert_eq!(row.path, "Z:/metrik-tests/alpha");
        assert_eq!(row.tokens, 120);
        assert_eq!(row.weekly.len(), REPORT_WEEK_BUCKETS);
        assert_eq!(*row.weekly.last().unwrap(), 60);
        assert_eq!(row.weekly[REPORT_WEEK_BUCKETS - 2], 40);
        assert_eq!(row.weekly.iter().sum::<i64>(), 120);
        assert_eq!(row.recent_delta_percent, Some(50.0));
        assert_eq!(row.active_days, 3);
    }

    #[test]
    fn sessions_aggregate_boundaries_and_component_sums() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);

        insert_test_session_event(
            &connection,
            "codex-s1-a",
            "codex",
            "sess-1",
            test_local_time(today, 8).timestamp_millis(),
            Some("gpt-5"),
            10,
            2,
            0,
            3,
        );
        insert_test_session_event(
            &connection,
            "codex-s1-b",
            "codex",
            "sess-1",
            test_local_time(today, 9).timestamp_millis(),
            Some("gpt-5"),
            5,
            0,
            1,
            2,
        );
        insert_test_session_event(
            &connection,
            "codex-s2",
            "codex",
            "sess-2",
            test_local_time(today, 7).timestamp_millis(),
            Some("gpt-5"),
            1,
            0,
            0,
            1,
        );

        let result = sessions_at(&connection, "today", local_now).unwrap();

        assert_eq!(result.total_sessions, 2);
        assert!(!result.truncated);
        let sess1 = result
            .sessions
            .iter()
            .find(|s| s.session_id == "sess-1")
            .unwrap();
        assert_eq!(sess1.event_count, 2);
        assert_eq!(sess1.input_uncached, 15);
        assert_eq!(sess1.cache_read, 2);
        assert_eq!(sess1.cache_write, 1);
        assert_eq!(sess1.output, 5);
        assert_eq!(sess1.tokens, 23);
        assert_eq!(sess1.start_ms, test_local_time(today, 8).timestamp_millis());
        assert_eq!(sess1.end_ms, test_local_time(today, 9).timestamp_millis());

        // end_ms 降序：sess-1（09:00）排在 sess-2（07:00）之前。
        assert_eq!(result.sessions[0].session_id, "sess-1");
        assert_eq!(result.sessions[1].session_id, "sess-2");
    }

    #[test]
    fn dominant_model_is_the_one_with_the_most_session_tokens() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);

        insert_test_session_event(
            &connection,
            "sess-model-a",
            "claude",
            "sess-multi",
            test_local_time(today, 8).timestamp_millis(),
            Some("claude-sonnet"),
            100,
            0,
            0,
            0,
        );
        insert_test_session_event(
            &connection,
            "sess-model-b",
            "claude",
            "sess-multi",
            test_local_time(today, 9).timestamp_millis(),
            Some("claude-opus"),
            5,
            0,
            0,
            0,
        );

        let result = sessions_at(&connection, "today", local_now).unwrap();
        let session = result
            .sessions
            .iter()
            .find(|s| s.session_id == "sess-multi")
            .unwrap();

        assert_eq!(session.model.as_deref(), Some("claude-sonnet"));
        assert_eq!(session.models, vec!["claude-sonnet", "claude-opus"]);
    }

    #[test]
    fn session_with_no_model_has_none_model_and_no_models() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);

        insert_test_session_event(
            &connection,
            "sess-nomodel",
            "codex",
            "sess-blank",
            test_local_time(today, 8).timestamp_millis(),
            None,
            10,
            0,
            0,
            0,
        );

        let result = sessions_at(&connection, "today", local_now).unwrap();
        let session = result
            .sessions
            .iter()
            .find(|s| s.session_id == "sess-blank")
            .unwrap();

        assert_eq!(session.model, None);
        assert!(session.models.is_empty());
        assert_eq!(session.usd, None);
    }

    #[test]
    fn deepseek_cost_follows_the_utc_peak_and_off_peak_windows() {
        // DeepSeek 按 UTC 时段分峰谷。计价必须拿事件自己的时间戳去查价：
        // 先按模型汇总再乘单价，两个时段的用量会被抹成一个价。
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        // 日期固定在周三：北京周末全天谷段的规则生效后，周末的本地日里根本
        // 没有峰段时刻，取“今天”会让这个测试在北京时间周末必挂。
        let today = NaiveDate::from_ymd_opt(2026, 8, 26).unwrap();
        let local_now = test_local_time(today, 23);

        // 本地一天覆盖 24 个 UTC 小时，峰段最长的空档也只有 15 小时，
        // 所以工作日里 0–22 点一定各能找到一个峰段和一个谷段时刻（与时区无关）。
        let hour_ms = |hour: u32| -> Option<i64> {
            Local
                .from_local_datetime(&today.and_hms_opt(hour, 0, 0).unwrap())
                .single()
                .map(|time| time.timestamp_millis())
        };
        // 时间戳 0 是 UTC 00:00，落在谷段；谷段价是峰段的一半，比它贵就是峰段。
        let off_peak_input = pricing::price_for("deepseek-v4-pro", 0).unwrap().input;
        let is_peak =
            |ms: i64| pricing::price_for("deepseek-v4-pro", ms).unwrap().input > off_peak_input;
        let peak_ms = (0..23)
            .filter_map(hour_ms)
            .find(|ms| is_peak(*ms))
            .expect("本地日里必有峰段时刻");
        let off_peak_ms = (0..23)
            .filter_map(hour_ms)
            .find(|ms| !is_peak(*ms))
            .expect("本地日里必有谷段时刻");

        for (event_id, session_id, occurred_at_ms) in [
            ("ds-peak", "sess-peak", peak_ms),
            ("ds-off-peak", "sess-off-peak", off_peak_ms),
        ] {
            insert_test_session_event(
                &connection,
                event_id,
                "claude",
                session_id,
                occurred_at_ms,
                Some("deepseek-v4-pro"),
                1_000_000,
                0,
                0,
                1_000_000,
            );
        }

        let result = sessions_at(&connection, "today", local_now).unwrap();
        let usd_of = |session_id: &str| {
            result
                .sessions
                .iter()
                .find(|session| session.session_id == session_id)
                .unwrap()
                .usd
                .unwrap()
        };
        // 官方谷段价正是峰段的一半，用量完全相同，成本就该差一倍。
        assert!((usd_of("sess-peak") - (1.32 + 3.96)).abs() < 1e-9);
        assert!((usd_of("sess-off-peak") - (0.66 + 1.98)).abs() < 1e-9);
    }

    #[test]
    fn session_cost_matches_pricing_module_and_isolates_unpriced_models() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);

        // priced model.
        insert_test_session_event(
            &connection,
            "sess-priced",
            "codex",
            "sess-cost",
            test_local_time(today, 8).timestamp_millis(),
            Some("gpt-5"),
            2_000_000,
            0,
            0,
            1_000_000,
        );

        let result = sessions_at(&connection, "today", local_now).unwrap();
        let session = result
            .sessions
            .iter()
            .find(|s| s.session_id == "sess-cost")
            .unwrap();
        let expected_usd = 2.0 * 1.25 + 1.0 * 10.0;
        assert!((session.usd.unwrap() - expected_usd).abs() < 1e-9);

        // 混合已计价与未计价模型：usd 只求和已计价部分，仍为 Some。
        let connection2 = Connection::open_in_memory().unwrap();
        connection2
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        insert_test_session_event(
            &connection2,
            "sess-mixed-priced",
            "claude",
            "sess-mixed",
            test_local_time(today, 8).timestamp_millis(),
            Some("claude-sonnet-4-5"),
            10,
            0,
            0,
            10,
        );
        insert_test_session_event(
            &connection2,
            "sess-mixed-unpriced",
            "claude",
            "sess-mixed",
            test_local_time(today, 9).timestamp_millis(),
            // 订阅专属 ID 且官方未公布价目，保持未计价（见 pricing.rs：
            // kimi-for-coding 2026-10-25 起官方映射 K2.8 Preview，无 API 价目）。
            Some("kimi-for-coding"),
            10,
            0,
            0,
            10,
        );
        let mixed_result = sessions_at(&connection2, "today", local_now).unwrap();
        let mixed = mixed_result
            .sessions
            .iter()
            .find(|s| s.session_id == "sess-mixed")
            .unwrap();
        assert!(mixed.usd.is_some());
        assert!(mixed.usd.unwrap() > 0.0);

        // 全部未计价：usd 必须是 None，不能伪造成 0。
        let connection3 = Connection::open_in_memory().unwrap();
        connection3
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        insert_test_session_event(
            &connection3,
            "sess-all-unpriced",
            "claude",
            "sess-none",
            test_local_time(today, 8).timestamp_millis(),
            // 订阅专属 ID 且官方未公布价目的模型必须保持未计价
            // （kimi-for-coding-highspeed 已按 K2.7 Code Highspeed 计价，
            // 不能再当反例——与上一次互换正好相反）。
            Some("kimi-for-coding"),
            10,
            0,
            0,
            10,
        );
        let unpriced_result = sessions_at(&connection3, "today", local_now).unwrap();
        let unpriced = unpriced_result
            .sessions
            .iter()
            .find(|s| s.session_id == "sess-none")
            .unwrap();
        assert_eq!(unpriced.usd, None);
    }

    #[test]
    fn blank_session_id_merges_into_a_synthetic_unknown_session_per_agent() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);

        insert_test_session_event(
            &connection,
            "codex-blank-a",
            "codex",
            "",
            test_local_time(today, 8).timestamp_millis(),
            Some("gpt-5"),
            10,
            0,
            0,
            0,
        );
        insert_test_session_event(
            &connection,
            "codex-blank-b",
            "codex",
            "   ",
            test_local_time(today, 9).timestamp_millis(),
            Some("gpt-5"),
            5,
            0,
            0,
            0,
        );
        insert_test_session_event(
            &connection,
            "claude-blank",
            "claude",
            "",
            test_local_time(today, 8).timestamp_millis(),
            Some("claude-sonnet"),
            1,
            0,
            0,
            0,
        );

        let result = sessions_at(&connection, "today", local_now).unwrap();

        let codex_unknown = result
            .sessions
            .iter()
            .find(|s| s.agent == "codex" && s.session_id == "unknown")
            .unwrap();
        assert_eq!(codex_unknown.event_count, 2);
        assert_eq!(codex_unknown.input_uncached, 15);

        let claude_unknown = result
            .sessions
            .iter()
            .find(|s| s.agent == "claude" && s.session_id == "unknown")
            .unwrap();
        assert_eq!(claude_unknown.event_count, 1);

        // 两个 agent 的 unknown 会话是分开的合成会话，不合并。
        assert_eq!(result.total_sessions, 2);
    }

    #[test]
    fn sessions_are_truncated_at_300_with_accurate_total_count() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);

        for index in 0..305 {
            insert_test_session_event(
                &connection,
                &format!("sess-event-{index}"),
                "codex",
                &format!("sess-{index}"),
                test_local_time(today, 8).timestamp_millis() + index,
                Some("gpt-5"),
                1,
                0,
                0,
                0,
            );
        }

        let result = sessions_at(&connection, "today", local_now).unwrap();

        assert_eq!(result.total_sessions, 305);
        assert!(result.truncated);
        assert_eq!(result.sessions.len(), 300);
    }

    #[test]
    fn workbuddy_coverage_requires_matching_session_and_input_in_local_events() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        insert_test_session_event(&db, "a", "workbuddy", "s1", 1, None, 10, 30, 0, 5);
        insert_test_session_event(&db, "b", "codex", "s2", 2, None, 10, 30, 0, 5);
        let mut inputs = HashSet::from([("s1".into(), 40)]);
        assert!(workbuddy_inputs_covered(&db, inputs.clone()).unwrap());
        assert!(!workbuddy_inputs_covered(&db, HashSet::from([("s1".into(), 45)])).unwrap());
        inputs.insert(("s2".into(), 40));
        assert!(!workbuddy_inputs_covered(&db, inputs.clone()).unwrap());
        insert_test_session_event(&db, "c", "workbuddy", "s2", 3, None, 40, 0, 0, 7);
        assert!(workbuddy_inputs_covered(&db, inputs).unwrap());
    }

    #[test]
    fn only_selected_sources_report_coverage_gaps() {
        for selected in [["workbuddy", "opencode"], ["codex", "opencode"]] {
            let selection = CollectionSelection::from_ids(selected);
            let mut report = ScanReport::for_selection(&selection);
            report
                .coverage_gaps
                .insert("workbuddy".into(), vec!["legacy database".into()]);
            report
                .coverage_gaps
                .insert("opencode".into(), vec!["other source gap".into()]);
            let sources = source_views(Lang::Zh, report, None);
            let workbuddy = sources.iter().find(|source| source.id == "workbuddy-local");
            assert_eq!(
                workbuddy.map(|source| source.quality.as_str()),
                selection.contains("workbuddy").then_some("partial")
            );
            assert!(sources
                .iter()
                .any(|source| source.id == "opencode-local" && source.quality == "partial"));
        }
    }

    #[test]
    fn antigravity_scan_result_preserves_cached_counts_and_distinguishes_failures() {
        use crate::domain::AntigravityUsageScanStatus;
        let selection = CollectionSelection::from_ids(["antigravity"]);
        let mut report = ScanReport::for_selection(&selection);
        report.discovered.insert("antigravity".into(), 5);
        report.refreshed.insert("antigravity".into(), 1);
        let complete = report.antigravity_usage();
        assert!(matches!(
            complete.status,
            AntigravityUsageScanStatus::Complete
        ));
        assert_eq!(complete.read, 5, "unchanged ledger sources remain readable");

        report.pending.insert("antigravity".into(), 1);
        report.errors.insert("antigravity".into(), 1);
        report
            .discovery_errors
            .insert("antigravity".into(), vec!["permission_denied"]);
        let partial = report.antigravity_usage();
        assert!(matches!(
            partial.status,
            AntigravityUsageScanStatus::Partial
        ));
        assert_eq!(
            (
                partial.read,
                partial.failed,
                partial.pending,
                partial.discovery_errors
            ),
            (3, 1, 1, 1)
        );
        assert_eq!(partial.error.as_deref(), Some("permission_denied"));

        report.pending.clear();
        report.errors.clear();
        report.discovery_errors.clear();
        report.diagnostics.insert(
            "antigravity".into(),
            AdapterDiagnostics {
                partial_sources: 1,
                ..Default::default()
            },
        );
        let partial = report.antigravity_usage();
        assert_eq!(partial.error.as_deref(), Some("database_partial"));
        assert_eq!((partial.read, partial.failed), (4, 1));

        report.discovered.clear();
        report.diagnostics.clear();
        report
            .discovery_errors
            .insert("antigravity".into(), vec!["source_missing"]);
        assert!(matches!(
            report.antigravity_usage().status,
            AntigravityUsageScanStatus::Failed
        ));
        report.discovery_errors.clear();
        assert!(matches!(
            report.antigravity_usage().status,
            AntigravityUsageScanStatus::Complete
        ));
        assert!(matches!(
            ScanReport::for_selection(&CollectionSelection::from_ids(["codex"]))
                .antigravity_usage()
                .status,
            AntigravityUsageScanStatus::Paused
        ));
    }

    #[test]
    fn skipped_jsonl_lines_downgrade_only_the_affected_source_payload() {
        let mut report = ScanReport::default();
        report.discovered.insert("codex".into(), 2);
        report.refreshed.insert("codex".into(), 1);
        record_scan_diagnostics(
            &mut report,
            "codex",
            &ScanDiagnostics {
                malformed_lines: 2,
                unreadable_lines: 1,
                ..Default::default()
            },
        );

        let views = source_views(Lang::Zh, report, None);
        let codex = views
            .iter()
            .find(|source| source.id == "codex-local")
            .unwrap();
        let claude = views
            .iter()
            .find(|source| source.id == "claude-local")
            .unwrap();

        assert_eq!(codex.quality, "partial");
        assert_eq!(codex.quality_label, "数据不完整");
        assert!(codex.detail.contains("格式异常 2 行"));
        assert!(codex.detail.contains("文本读取失败 1 行"));
        assert!(codex.detail.contains("可能不完整"));
        assert_eq!(claude.quality, "exact");
        assert_eq!(claude.quality_label, "精确解析");
    }

    #[test]
    fn source_refresh_error_is_not_presented_as_exact() {
        let mut report = ScanReport::default();
        report.errors.insert("claude".into(), 1);

        let views = source_views(Lang::Zh, report, None);
        let claude = views
            .iter()
            .find(|source| source.id == "claude-local")
            .unwrap();

        assert_eq!(claude.quality, "partial");
        assert!(claude.detail.contains("1 个会话未能完成更新"));
    }

    #[test]
    fn unreadable_store_marks_opencode_partial_with_the_reason() {
        // OpenCode 1.2+ 的 SQLite 库读不了：0 是"读不到"不是"没用过"，
        // 必须标数据不完整并把原因展示出来，不许显示成精确的 0。
        let mut report = ScanReport::default();
        report.coverage_gaps.insert(
            "opencode".into(),
            vec!["检测到 OpenCode 1.2+ 的 SQLite 存储（opencode.db），当前版本尚不支持读取，其中的会话未计入统计".into()],
        );

        let views = source_views(Lang::Zh, report, None);
        let opencode = views
            .iter()
            .find(|source| source.id == "opencode-local")
            .unwrap();

        assert_eq!(opencode.quality, "partial");
        assert_eq!(opencode.quality_label, "数据不完整");
        assert!(opencode.detail.contains("SQLite"));
        assert!(opencode.detail.contains("尚不支持读取"));
    }

    #[test]
    fn bucket_labels_follow_the_requested_language() {
        // 2026-10-05 是周一。
        let monday = NaiveDate::from_ymd_opt(2026, 10, 5).unwrap();
        assert_eq!(bucket_label(Lang::Zh, "week", monday, 0), "周一");
        assert_eq!(bucket_label(Lang::En, "week", monday, 6), "Sun");
        assert_eq!(bucket_label(Lang::Zh, "month", monday, 1), "6 日");
        assert_eq!(bucket_label(Lang::En, "month", monday, 1), "Oct 6");
        assert_eq!(bucket_label(Lang::En, "today", monday, 9), "09:00");
    }

    #[test]
    fn scan_summary_is_the_leading_sentence_of_the_local_detail_in_either_language() {
        let report = || {
            let mut report = ScanReport::default();
            report.discovered.insert("codex".into(), 3);
            report.refreshed.insert("codex".into(), 1);
            report.discovered.insert("cursor".into(), 7);
            report.errors.insert("claude".into(), 1);
            report
        };
        let find = |views: &[SourceView], id: &str| {
            views.iter().find(|source| source.id == id).unwrap().clone()
        };

        let zh = source_views(Lang::Zh, report(), None);
        let codex = find(&zh, "codex-local");
        assert_eq!(
            codex.scan_summary.as_deref(),
            Some("发现 3 个近期会话，本次更新 1 个。")
        );
        assert!(codex
            .detail
            .starts_with("发现 3 个近期会话，本次更新 1 个。"));

        let en = source_views(Lang::En, report(), None);
        let codex = find(&en, "codex-local");
        assert_eq!(
            codex.scan_summary.as_deref(),
            Some("Found 3 recent sessions, 1 updated in this scan.")
        );
        assert!(codex
            .detail
            .starts_with("Found 3 recent sessions, 1 updated in this scan. Cumulative"));
        assert_eq!(codex.quality_label, "Parsed exactly");
        let claude = find(&en, "claude-local");
        assert_eq!(
            claude.scan_summary.as_deref(),
            Some("Found 0 recent sessions, 0 updated in this scan.")
        );
        assert_eq!(claude.quality_label, "Incomplete data");
        assert!(claude
            .detail
            .contains("1 more session could not be updated."));
        assert!(claude.detail.contains("may be incomplete."));

        // 官方来源与按日读取的 Cursor 没有扫描摘要。
        for views in [&zh, &en] {
            assert!(find(views, "codex-quota").scan_summary.is_none());
            assert!(find(views, "cursor-local").scan_summary.is_none());
        }
        assert_eq!(find(&en, "codex-quota").quality_label, "Official");

        // 序列化给前端的字段名是 scanSummary。
        let value = serde_json::to_value(find(&en, "codex-local")).unwrap();
        assert_eq!(
            value["scanSummary"],
            "Found 3 recent sessions, 1 updated in this scan."
        );
        assert!(serde_json::to_value(find(&en, "codex-quota")).unwrap()["scanSummary"].is_null());
    }

    #[test]
    fn rejected_claude_event_is_presented_as_partial_coverage() {
        let mut report = ScanReport::default();
        report.discovered.insert("claude".into(), 1);
        report.refreshed.insert("claude".into(), 1);
        record_scan_diagnostics(
            &mut report,
            "claude",
            &ScanDiagnostics {
                rejected_events: 1,
                ..Default::default()
            },
        );

        let claude = source_views(Lang::Zh, report, None)
            .into_iter()
            .find(|source| source.id == "claude-local")
            .unwrap();

        assert_eq!(claude.quality, "partial");
        assert!(claude.detail.contains("身份冲突 1 条"));
        assert!(claude.detail.contains("可能不完整"));
    }

    #[test]
    fn persisted_diagnostics_survive_an_unchanged_source_scan() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let marker = ScanDiagnostics {
            malformed_lines: 3,
            unreadable_lines: 1,
            ..Default::default()
        }
        .storage_marker()
        .unwrap();
        connection
            .execute(
                "INSERT INTO scan_source (
                    source_id, adapter_id, logical_key, locator, observed_size,
                    mtime_ns, coverage_start_ms, parser_version, last_success_ms, last_error
                ) VALUES ('source-a', 'codex', 'source-a', 'a.jsonl', 10, 1, 0, ?1, 0, ?2)",
                params![storage::parser_version_for("codex"), marker],
            )
            .unwrap();

        let stored = storage::load_source_states(&connection).unwrap();
        let state = stored.get("source-a").unwrap();
        assert!(state.is_current(10, 1, 0));

        assert_eq!(
            state
                .last_error
                .as_deref()
                .and_then(ScanDiagnostics::from_storage_marker),
            Some(ScanDiagnostics {
                malformed_lines: 3,
                unreadable_lines: 1,
                ..Default::default()
            })
        );
    }

    #[test]
    fn today_series_stops_at_the_current_hour() {
        assert_eq!(period_bucket_count("today", 0), 1);
        assert_eq!(period_bucket_count("today", 11), 12);
        assert_eq!(period_bucket_count("today", 23), 24);
    }

    #[test]
    fn week_and_month_bucket_counts_remain_fixed() {
        assert_eq!(period_bucket_count("week", 0), 7);
        assert_eq!(period_bucket_count("week", 23), 7);
        assert_eq!(period_bucket_count("month", 0), 30);
        assert_eq!(period_bucket_count("month", 23), 30);
    }

    /// 解析视界固定为保留期，不跟随 UI 周期。按视界解析过的源在之后的任何时刻、
    /// 任何周期下都算 current——切到「30 天」不会再触发整份重扫。
    #[test]
    fn a_source_parsed_at_the_retention_horizon_is_never_reparsed_by_a_period_switch() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let parsed_at = 1_800_000_000_000_i64;
        let horizon_at_parse = parsed_at - Duration::days(RETENTION_DAYS).num_milliseconds();
        connection
            .execute(
                "INSERT INTO scan_source (
                     source_id, adapter_id, logical_key, locator, observed_size,
                     mtime_ns, coverage_start_ms, parser_version, last_success_ms, last_error
                 ) VALUES ('source', 'codex', 'source', 'rollout.jsonl', 10, 1, ?1, ?2, ?3, NULL)",
                params![
                    horizon_at_parse,
                    storage::parser_version_for("codex"),
                    parsed_at
                ],
            )
            .unwrap();

        // 一周后再取快照：视界随 now 前移，旧覆盖仍然完全包住它。
        let later = parsed_at + Duration::days(7).num_milliseconds();
        let horizon_now = later - Duration::days(RETENTION_DAYS).num_milliseconds();
        assert!(storage::source_is_current(&connection, "source", 10, 1, horizon_now).unwrap());
    }

    #[test]
    fn today_comparison_uses_the_same_elapsed_window_from_each_prior_day() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);

        insert_test_usage(
            &connection,
            "today-before-cutoff",
            test_local_time(today, 11).timestamp_millis(),
            200,
        );
        for offset in 1..=7 {
            let date = today - Duration::days(offset);
            insert_test_usage(
                &connection,
                &format!("prior-{offset}-before-cutoff"),
                test_local_time(date, 10).timestamp_millis(),
                100,
            );
            insert_test_usage(
                &connection,
                &format!("prior-{offset}-after-cutoff"),
                test_local_time(date, 18).timestamp_millis(),
                900,
            );
        }

        let snapshot =
            query_snapshot_at(&connection, "today", ScanReport::default(), local_now).unwrap();

        assert_eq!(snapshot.total_tokens, 200);
        assert!(snapshot.comparison_available);
        assert!((snapshot.comparison_percent - 100.0).abs() < f64::EPSILON);
    }

    #[test]
    fn model_and_component_aggregation_across_multiple_agents() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);
        let at = test_local_time(today, 10).timestamp_millis();

        insert_test_usage_full(
            &connection,
            "codex-gpt5-a",
            "codex",
            at,
            Some("gpt-5"),
            10,
            2,
            0,
            3,
        );
        insert_test_usage_full(
            &connection,
            "codex-gpt5-b",
            "codex",
            at,
            Some("gpt-5"),
            5,
            0,
            1,
            2,
        );
        insert_test_usage_full(
            &connection,
            "claude-sonnet",
            "claude",
            at,
            Some("claude-sonnet"),
            7,
            1,
            0,
            4,
        );
        insert_test_usage_full(
            &connection,
            "claude-unknown",
            "claude",
            at,
            None,
            1,
            0,
            0,
            1,
        );
        insert_test_usage_full(
            &connection,
            "claude-blank",
            "claude",
            at,
            Some("   "),
            0,
            0,
            0,
            1,
        );

        let snapshot =
            query_snapshot_at(&connection, "today", ScanReport::default(), local_now).unwrap();

        // 分量求和正确：codex 两条 gpt-5 事件的各分量分别相加。
        let codex_agent = snapshot
            .agents
            .iter()
            .find(|agent| agent.id == "codex")
            .unwrap();
        assert_eq!(codex_agent.input_uncached, 15);
        assert_eq!(codex_agent.cache_read, 2);
        assert_eq!(codex_agent.cache_write, 1);
        assert_eq!(codex_agent.output, 5);
        assert_eq!(codex_agent.tokens, 23);
        assert_eq!(
            codex_agent.input_uncached
                + codex_agent.cache_read
                + codex_agent.cache_write
                + codex_agent.output,
            codex_agent.tokens
        );

        let claude_agent = snapshot
            .agents
            .iter()
            .find(|agent| agent.id == "claude")
            .unwrap();
        assert_eq!(claude_agent.input_uncached, 8);
        assert_eq!(claude_agent.cache_read, 1);
        assert_eq!(claude_agent.output, 6);

        // 多模型多 agent 聚合正确：同名模型跨事件合并，不同 agent 分开列出。
        let codex_gpt5 = snapshot
            .models
            .iter()
            .find(|entry| entry.agent == "codex" && entry.model == "gpt-5")
            .unwrap();
        assert_eq!(codex_gpt5.tokens, 23);
        let claude_sonnet = snapshot
            .models
            .iter()
            .find(|entry| entry.agent == "claude" && entry.model == "claude-sonnet")
            .unwrap();
        assert_eq!(claude_sonnet.tokens, 12);

        // 空 model（NULL 或空白字符串）归入 unknown，不丢弃事件。
        let claude_unknown = snapshot
            .models
            .iter()
            .find(|entry| entry.agent == "claude" && entry.model == "unknown")
            .unwrap();
        assert_eq!(claude_unknown.tokens, 3);

        // 按 tokens 降序排列。
        for pair in snapshot.models.windows(2) {
            assert!(pair[0].tokens >= pair[1].tokens);
        }

        let total_model_tokens: i64 = snapshot.models.iter().map(|entry| entry.tokens).sum();
        assert_eq!(total_model_tokens, snapshot.total_tokens);
        assert!(snapshot.models.iter().all(|model| {
            model.response_tokens_per_second.is_none() && model.response_sample_count == 0
        }));
    }

    #[test]
    fn response_speed_weights_paired_samples_and_keeps_agent_and_model_groups_separate() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 10, 15).unwrap();
        let local_now = test_local_time(today, 12);
        let at = test_local_time(today, 10).timestamp_millis();
        for (id, agent, model, output, duration) in [
            ("fast", "zcode", "shared-model", 100, Some(1000)),
            ("slow", "zcode", "shared-model", 100, Some(9000)),
            ("untimed", "zcode", "shared-model", 9000, None),
            ("zero-duration", "zcode", "shared-model", 20000, Some(0)),
            (
                "negative-duration",
                "zcode",
                "shared-model",
                40000,
                Some(-1),
            ),
            ("zero-output", "zcode", "shared-model", 0, Some(500000)),
            ("other-agent", "claude", "shared-model", 7, Some(1000)),
            ("other-model", "zcode", "other-model", 60, Some(2000)),
            ("no-timing", "kimi", "untimed-model", 500, None),
            ("pi-go", "opencode", "shared-model", 10, Some(1000)),
            ("v2-native", "opencode", "shared-model", 80, Some(2000)),
        ] {
            insert_test_response_sample(&connection, id, agent, model, at, output, duration);
        }
        connection
            .execute(
                "UPDATE usage_event SET first_token_latency_ms = 1000, stream_duration_ms = 1000
             WHERE adapter_id = 'opencode' AND event_key = 'v2-native'",
                [],
            )
            .unwrap();

        let snapshot =
            query_snapshot_at(&connection, "today", ScanReport::default(), local_now).unwrap();
        let selected = |agent: &str, model: &str| {
            snapshot
                .models
                .iter()
                .find(|summary| summary.agent == agent && summary.model == model)
                .unwrap()
        };
        let shared = selected("zcode", "shared-model");
        // 200 / 10 秒 = 20，不是两个请求速率 (100 + 100/9) 的算术平均。
        assert_eq!(shared.response_tokens_per_second, Some(20.0));
        assert_eq!(shared.response_sample_count, 2);
        assert_eq!(shared.tokens, 100 + 100 + 9000 + 20000 + 40000 + 6 * 1000);
        assert_eq!(
            selected("claude", "shared-model").response_tokens_per_second,
            Some(7.0)
        );
        assert_eq!(
            selected("zcode", "other-model").response_tokens_per_second,
            Some(30.0)
        );
        assert_eq!(
            selected("kimi", "untimed-model").response_tokens_per_second,
            None
        );
        assert_eq!(selected("kimi", "untimed-model").response_sample_count, 0);
        let opencode = selected("opencode", "shared-model");
        assert_eq!(opencode.response_tokens_per_second, Some(10.0));
        assert_eq!(opencode.response_sample_count, 1);
        let native = opencode.request_timing.as_ref().unwrap();
        assert_eq!(
            native.first_token_latency_ms.as_ref().unwrap().value,
            Some(1000.0)
        );
        assert_eq!(
            native.stream_tokens_per_second.as_ref().unwrap().value,
            Some(80.0)
        );
        let total = native.request_duration_ms.as_ref().unwrap();
        assert_eq!(total.value, Some(2000.0));
        assert_eq!(total.sample_count, 1);

        let report = report_at(&connection, local_now).unwrap();
        for model in &snapshot.models {
            let historical = report
                .top_models
                .iter()
                .find(|summary| summary.agent == model.agent && summary.model == model.model)
                .unwrap();
            assert_eq!(
                historical.response_tokens_per_second,
                model.response_tokens_per_second
            );
            assert_eq!(
                historical.response_sample_count,
                model.response_sample_count
            );
        }
    }

    #[test]
    fn kimi_request_metrics_count_only_the_samples_each_metric_uses() {
        let mut connection = Connection::open_in_memory().unwrap();
        crate::schema::ensure_schema(&connection).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 10, 15).unwrap();
        let now = test_local_time(today, 12);
        let at = test_local_time(today, 10).timestamp_millis();
        let mut source = crate::domain::ParsedSource {
            source_id: "kimi-session".into(),
            adapter_id: "kimi",
            locator: "wire.jsonl".into(),
            logical_key: "kimi-session".into(),
            size: 1,
            mtime_ns: 1,
            events: Vec::new(),
            quotas: Vec::new(),
        };
        for (key, output, first, stream) in [
            ("a", 20, Some(1000), Some(2000)),
            ("b", 40, Some(2000), Some(1000)),
            ("c", 10, Some(3000), Some(0)),
            ("d", 100, Some(4000), None),
            ("e", 1000, None, None),
        ] {
            let mut event = crate::domain::UsageEvent::new(
                "kimi",
                key.into(),
                at,
                "session".into(),
                Some("kimi-code/k3".into()),
                crate::domain::TokenVector {
                    output,
                    ..Default::default()
                },
                "turn_delta",
            );
            event.set_response_phases(first, stream);
            source.events.push(event);
        }
        for _ in 0..2 {
            storage::replace_source(&mut connection, &source, 0).unwrap();
        }

        let snapshot = query_snapshot_at(&connection, "today", ScanReport::default(), now).unwrap();
        let report = report_at(&connection, now).unwrap();
        for model in [&snapshot.models[0], &report.top_models[0]] {
            let timing = model.request_timing.as_ref().unwrap();
            let first = timing.first_token_latency_ms.as_ref().unwrap();
            let stream = timing.stream_tokens_per_second.as_ref().unwrap();
            let total = timing.request_duration_ms.as_ref().unwrap();
            assert_eq!(model.tokens, 1170);
            assert_eq!(first.value, Some(2500.0));
            assert_eq!(first.sample_count, 4);
            assert_eq!(stream.value, Some(20.0));
            assert_eq!(stream.sample_count, 2);
            assert_eq!(total.value, Some(3000.0));
            assert_eq!(total.sample_count, 3);
        }
    }

    #[test]
    fn response_speed_respects_periods_and_remote_events_never_gain_timing() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 10, 15).unwrap();
        let local_now = test_local_time(today, 12);
        let at = test_local_time(today, 10).timestamp_millis();
        for (id, time, output, duration) in [
            ("today", at, 100, 5000),
            (
                "yesterday",
                test_local_time(today - Duration::days(1), 10).timestamp_millis(),
                100,
                1000,
            ),
            (
                "old",
                test_local_time(today - Duration::days(REPORT_WINDOW_DAYS), 10).timestamp_millis(),
                10000,
                1,
            ),
            (
                "future",
                test_local_time(today, 13).timestamp_millis(),
                10000,
                1,
            ),
        ] {
            insert_test_response_sample(
                &connection,
                id,
                "zcode",
                "model-a",
                time,
                output,
                Some(duration),
            );
        }
        connection
            .execute(
                "INSERT INTO remote_usage_event (device_id, event_id, adapter_id, occurred_at_ms,
                     processed_tokens) VALUES ('remote-device', 'remote-response', 'zcode', ?1, 1000000)",
                [at],
            )
            .unwrap();
        let loaded = load_events(&connection, at, at + 1).unwrap();
        let remote = loaded
            .iter()
            .find(|event| event.model.as_deref() == Some("synced-remote"))
            .unwrap();
        assert!(remote.response_duration_ms.is_none());
        assert_eq!(remote.comps.output, 0);

        let today_snapshot =
            query_snapshot_at(&connection, "today", ScanReport::default(), local_now).unwrap();
        let week_snapshot =
            query_snapshot_at(&connection, "week", ScanReport::default(), local_now).unwrap();
        let report = report_at(&connection, local_now).unwrap();
        let today_model = today_snapshot
            .models
            .iter()
            .find(|model| model.model == "model-a")
            .unwrap();
        assert_eq!(today_model.response_tokens_per_second, Some(20.0));
        assert_eq!(today_model.response_sample_count, 1);
        let week_model = week_snapshot
            .models
            .iter()
            .find(|model| model.model == "model-a")
            .unwrap();
        assert!((week_model.response_tokens_per_second.unwrap() - 200000.0 / 6000.0).abs() < 1e-10);
        assert_eq!(week_model.response_sample_count, 2);
        let historical = report
            .top_models
            .iter()
            .find(|model| model.model == "model-a")
            .unwrap();
        assert_eq!(
            historical.response_tokens_per_second,
            week_model.response_tokens_per_second
        );
        assert_eq!(historical.response_sample_count, 2);
        for models in [
            &today_snapshot.models,
            &week_snapshot.models,
            &report.top_models,
        ] {
            let remote = models
                .iter()
                .find(|model| model.model == "synced-remote")
                .unwrap();
            assert!(remote.response_tokens_per_second.is_none());
            assert_eq!(remote.response_sample_count, 0);
        }
    }

    #[test]
    fn response_speed_sums_durations_beyond_the_integer_range_without_overflow() {
        let mut accrual = ModelAccrual::default();
        let event = StoredEvent {
            adapter: "zcode".into(),
            timestamp: 0,
            tokens: 10,
            model: Some("model".into()),
            comps: TokenComponents {
                output: 10,
                ..Default::default()
            },
            request_input_tokens: None,
            response_duration_ms: Some(i64::MAX),
            first_token_latency_ms: None,
            stream_duration_ms: None,
        };
        accrual.add("model", &event);
        accrual.add("model", &event);
        let summary = accrual.into_summary("zcode".into(), "model".into(), 20);
        assert_eq!(summary.response_sample_count, 2);
        assert_eq!(
            summary.response_tokens_per_second,
            Some(20000.0 / (2.0 * i64::MAX as f64))
        );
    }

    #[test]
    fn collected_response_speed_weights_clients_without_recounting_usage_or_changing_zcode() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 10, 15).unwrap();
        let local_now = test_local_time(today, 12);
        let at = test_local_time(today, 10).timestamp_millis();
        for (id, agent, model, output, duration) in [
            ("codex-usage", "codex", "gpt-5", 500, None),
            ("pi-codex-usage", "codex", "gpt-5", 100, Some(2000)),
            ("claude-usage", "claude", "gpt-5", 700, None),
            ("untimed-usage", "codex", "untimed-model", 9000, None),
            ("zcode-usage", "zcode", "legacy-zcode-model", 60, Some(2000)),
        ] {
            insert_test_response_sample(&connection, id, agent, model, at, output, duration);
        }
        let before =
            query_snapshot_at(&connection, "today", ScanReport::default(), local_now).unwrap();
        let before_report = report_at(&connection, local_now).unwrap();
        assert!(before.cost.total_usd > 0.0);
        assert!(before.cost.unpriced_tokens > 0);

        let samples: Vec<_> = [
            ("codex-fast", "codex", "gpt-5", 100, 1000.0),
            ("codex-slow", "codex", "gpt-5", 100, 9000.0),
            ("claude-first", "claude", "gpt-5", 30, 1000.0),
            ("claude-second", "claude", "gpt-5", 90, 2000.0),
            ("timing-only", "codex", "timing-only-model", 50, 1000.0),
        ]
        .into_iter()
        .map(
            |(id, agent, model, output_tokens, duration_ms)| crate::speed_telemetry::SpeedSample {
                id: crate::domain::stable_hash(id),
                agent: agent.into(),
                model: model.into(),
                occurred_at_ms: at,
                output_tokens,
                duration_ms,
                first_token_latency_ms: (agent == "claude").then_some(390.0),
            },
        )
        .collect();
        crate::speed_store::store_samples(&mut connection, &samples, local_now.timestamp_millis())
            .unwrap();
        // A repeated export also passes through the persistence boundary.
        crate::speed_store::store_samples(&mut connection, &samples, local_now.timestamp_millis())
            .unwrap();
        let after =
            query_snapshot_at(&connection, "today", ScanReport::default(), local_now).unwrap();
        let report = report_at(&connection, local_now).unwrap();

        for (agent, model, expected_rate, expected_count) in [
            ("codex", "gpt-5", Some(25.0), 3),
            ("claude", "gpt-5", Some(40.0), 2),
            ("codex", "timing-only-model", Some(50.0), 1),
            ("zcode", "legacy-zcode-model", Some(30.0), 1),
            ("codex", "untimed-model", None, 0),
        ] {
            let model_summary = after
                .models
                .iter()
                .find(|entry| entry.agent == agent && entry.model == model)
                .unwrap();
            // Codex and Pi contribute 300 timed tokens over 12 seconds.
            // The untimed ledger output stays outside the numerator.
            assert_eq!(model_summary.response_tokens_per_second, expected_rate);
            assert_eq!(model_summary.response_sample_count, expected_count);
            let historical = report
                .top_models
                .iter()
                .find(|entry| entry.agent == agent && entry.model == model)
                .unwrap();
            assert_eq!(historical.response_tokens_per_second, expected_rate);
            assert_eq!(historical.response_sample_count, expected_count);
            if model == "gpt-5" {
                for entry in [model_summary, historical] {
                    let timing = entry.request_timing.as_ref().unwrap();
                    let (metric, value) = if agent == "codex" {
                        (timing.request_duration_ms.as_ref().unwrap(), 5000.0)
                    } else {
                        (timing.first_token_latency_ms.as_ref().unwrap(), 390.0)
                    };
                    assert_eq!(metric.value, Some(value));
                    assert_eq!(metric.sample_count, 2);
                }
            }
        }
        let timing_only = after
            .models
            .iter()
            .find(|entry| entry.model == "timing-only-model")
            .unwrap();
        assert_eq!(timing_only.tokens, 0);
        assert_eq!(timing_only.share, 0.0);
        assert_eq!(after.total_tokens, before.total_tokens);
        assert_eq!(report.total_tokens, before_report.total_tokens);
        assert_eq!(
            serde_json::to_value(&after.agents).unwrap(),
            serde_json::to_value(&before.agents).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&after.series).unwrap(),
            serde_json::to_value(&before.series).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&after.cost).unwrap(),
            serde_json::to_value(&before.cost).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&report.days).unwrap(),
            serde_json::to_value(&before_report.days).unwrap()
        );
        let usage_count: i64 = connection
            .query_row("SELECT COUNT(*) FROM usage_event", [], |row| row.get(0))
            .unwrap();
        assert_eq!(usage_count, 5);
    }

    #[test]
    fn collected_response_speed_uses_half_open_local_period_and_report_windows() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 10, 15).unwrap();
        let local_now = test_local_time(today, 12);
        let now = local_now.timestamp_millis();
        let start_today = local_midnight(today).unwrap().timestamp_millis();
        let start_week = local_midnight(today - Duration::days(6))
            .unwrap()
            .timestamp_millis();
        let start_report = local_midnight(today - Duration::days(REPORT_WINDOW_DAYS - 1))
            .unwrap()
            .timestamp_millis();
        let mut samples = Vec::new();
        for agent in ["claude", "codex"] {
            for (id, occurred_at_ms, output_tokens, duration_ms) in [
                ("before-report", start_report - 1, 9999, 1.0),
                ("report-start", start_report, 100, 1000.0),
                ("before-week", start_week - 1, 100, 1000.0),
                ("week-start", start_week, 100, 1000.0),
                ("before-today", start_today - 1, 100, 1000.0),
                ("today-start", start_today, 100, 5000.0),
                ("now", now, 100, 1000.0),
                ("after-now", now + 1, 9999, 1.0),
            ] {
                samples.push(crate::speed_telemetry::SpeedSample {
                    id: crate::domain::stable_hash(&format!("{agent}|{id}")),
                    agent: agent.into(),
                    model: "collected-model".into(),
                    occurred_at_ms,
                    output_tokens,
                    duration_ms,
                    first_token_latency_ms: None,
                });
            }
        }
        crate::speed_store::store_samples(&mut connection, &samples, now).unwrap();
        for (period, expected_count, output, duration) in [
            ("today", 2, 200.0, 6000.0),
            ("week", 4, 400.0, 8000.0),
            ("month", 5, 500.0, 9000.0),
        ] {
            let snapshot =
                query_snapshot_at(&connection, period, ScanReport::default(), local_now).unwrap();
            assert_eq!(snapshot.models.len(), 2);
            for model in &snapshot.models {
                assert_eq!(model.response_sample_count, expected_count);
                assert_eq!(
                    model.response_tokens_per_second,
                    Some(output * 1000.0 / duration)
                );
                assert_eq!(model.tokens, 0);
                assert_eq!(model.share, 0.0);
            }
            assert_eq!(snapshot.total_tokens, 0);
            assert_eq!(snapshot.cost.total_usd, 0.0);
        }
        let report = report_at(&connection, local_now).unwrap();
        assert_eq!(report.top_models.len(), 2);
        for model in &report.top_models {
            assert_eq!(model.response_sample_count, 6);
            assert_eq!(model.response_tokens_per_second, Some(60.0));
            assert_eq!(model.tokens, 0);
        }
        assert_eq!(report.total_tokens, 0);
        assert!(report.days.is_empty());
        assert!(report.first_event_ms.is_none());
        assert!(report.last_event_ms.is_none());
        assert!(report
            .agents
            .iter()
            .all(|agent| agent.tokens == 0 && agent.active_days == 0));
    }

    #[test]
    fn cost_summary_prices_known_models_and_isolates_unpriced_tokens() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);
        let at = test_local_time(today, 10).timestamp_millis();

        // codex: priced gpt-5 usage (1.25 / 0.125 / 0 / 10.0 per million).
        insert_test_usage_full(
            &connection,
            "codex-gpt5",
            "codex",
            at,
            Some("gpt-5"),
            2_000_000,
            0,
            0,
            1_000_000,
        );
        // codex: an unpriced model must not be silently priced.
        insert_test_usage_full(
            &connection,
            "codex-custom",
            "codex",
            at,
            Some("custom-internal-model"),
            30,
            0,
            0,
            10,
        );
        // codex: "gpt-5.2-codex" must win over the shorter "gpt-5" prefix.
        insert_test_usage_full(
            &connection,
            "codex-gpt52codex",
            "codex",
            at,
            Some("gpt-5.2-codex"),
            1_000_000,
            0,
            0,
            0,
        );
        // claude: dated snapshot resolves via longest-prefix match onto
        // "claude-sonnet-4-5".
        insert_test_usage_full(
            &connection,
            "claude-sonnet",
            "claude",
            at,
            Some("claude-sonnet-4-5-20250929"),
            1_000_000,
            1_000_000,
            1_000_000,
            1_000_000,
        );
        // claude: kimi-for-coding 是订阅专属 ID，官方 2026-10-25 起映射
        // K2.8 Preview 且无 API 价目，必须保持未计价
        // （kimi-for-coding-highspeed 已按 K2.7 Code Highspeed 计价）。
        insert_test_usage_full(
            &connection,
            "claude-glm",
            "claude",
            at,
            Some("kimi-for-coding"),
            100,
            0,
            0,
            50,
        );

        let snapshot =
            query_snapshot_at(&connection, "today", ScanReport::default(), local_now).unwrap();

        assert!(snapshot.cost.available);
        assert_eq!(snapshot.cost.pricing_as_of, pricing::PRICING_AS_OF);

        let expected_gpt5_usd = 2.0 * 1.25 + 1.0 * 10.0; // 12.5
        let expected_gpt52codex_usd = 1.0 * 1.75; // not gpt-5's 1.25
        let expected_claude_sonnet_usd = 1.0 * 3.0 + 1.0 * 0.3 + 1.0 * 3.75 + 1.0 * 15.0; // 22.05
        let expected_total_usd =
            expected_gpt5_usd + expected_gpt52codex_usd + expected_claude_sonnet_usd;
        let expected_unpriced_tokens = 40 + 150; // custom-internal-model + glm-4.7 processed totals

        assert!((snapshot.cost.total_usd - expected_total_usd).abs() < 1e-9);
        assert_eq!(snapshot.cost.unpriced_tokens, expected_unpriced_tokens);

        let codex_cost = snapshot
            .cost
            .by_agent
            .iter()
            .find(|entry| entry.agent == "codex")
            .unwrap();
        assert!((codex_cost.usd - (expected_gpt5_usd + expected_gpt52codex_usd)).abs() < 1e-9);
        assert_eq!(codex_cost.unpriced_tokens, 40);

        let claude_cost = snapshot
            .cost
            .by_agent
            .iter()
            .find(|entry| entry.agent == "claude")
            .unwrap();
        assert!((claude_cost.usd - expected_claude_sonnet_usd).abs() < 1e-9);
        assert_eq!(claude_cost.unpriced_tokens, 150);

        let by_agent_total_usd: f64 = snapshot.cost.by_agent.iter().map(|entry| entry.usd).sum();
        let by_agent_total_unpriced: i64 = snapshot
            .cost
            .by_agent
            .iter()
            .map(|entry| entry.unpriced_tokens)
            .sum();
        assert!((by_agent_total_usd - snapshot.cost.total_usd).abs() < 1e-9);
        assert_eq!(by_agent_total_unpriced, snapshot.cost.unpriced_tokens);

        assert_eq!(snapshot.cost.series.len(), 13);
        assert!((snapshot.cost.series[10].usd - expected_total_usd).abs() < 1e-9);
        assert!(
            (snapshot.cost.series[10].by_agent["codex"]
                - (expected_gpt5_usd + expected_gpt52codex_usd))
                .abs()
                < 1e-9
        );
        assert!(
            (snapshot.cost.series[10].by_agent["claude"] - expected_claude_sonnet_usd).abs() < 1e-9
        );
        assert_eq!(snapshot.cost.series[11].usd, 0.0);
        assert_eq!(
            snapshot.cost.series[10].unpriced_tokens,
            expected_unpriced_tokens
        );
        assert_eq!(snapshot.cost.series[10].unpriced_by_agent["codex"], 40);
        assert_eq!(snapshot.cost.series[10].unpriced_by_agent["claude"], 150);
        assert_eq!(snapshot.cost.series[11].unpriced_tokens, 0);
        let series_sum: f64 = snapshot.cost.series.iter().map(|point| point.usd).sum();
        let unpriced_sum: i64 = snapshot
            .cost
            .series
            .iter()
            .map(|point| point.unpriced_tokens)
            .sum();
        assert!((series_sum - snapshot.cost.total_usd).abs() < 1e-9);
        assert_eq!(unpriced_sum, snapshot.cost.unpriced_tokens);

        let week_snapshot =
            query_snapshot_at(&connection, "week", ScanReport::default(), local_now).unwrap();
        assert_eq!(week_snapshot.cost.series.len(), 7);
        assert!((week_snapshot.cost.series[6].usd - expected_total_usd).abs() < 1e-9);
        assert_eq!(
            week_snapshot.cost.series[6].unpriced_tokens,
            expected_unpriced_tokens
        );

        let month_snapshot =
            query_snapshot_at(&connection, "month", ScanReport::default(), local_now).unwrap();
        assert_eq!(month_snapshot.cost.series.len(), 30);
        assert!((month_snapshot.cost.series[29].usd - expected_total_usd).abs() < 1e-9);
    }

    #[test]
    fn week_comparison_matches_elapsed_time_on_the_previous_final_day() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);
        insert_test_usage(
            &connection,
            "current-week-evening",
            test_local_time(today - Duration::days(1), 18).timestamp_millis(),
            200,
        );
        insert_test_usage(
            &connection,
            "previous-week-before-cutoff",
            test_local_time(today - Duration::days(7), 10).timestamp_millis(),
            100,
        );
        insert_test_usage(
            &connection,
            "previous-week-after-cutoff",
            test_local_time(today - Duration::days(7), 18).timestamp_millis(),
            900,
        );

        let snapshot =
            query_snapshot_at(&connection, "week", ScanReport::default(), local_now).unwrap();

        assert_eq!(snapshot.total_tokens, 200);
        assert!(snapshot.comparison_available);
        assert!((snapshot.comparison_percent - 100.0).abs() < f64::EPSILON);
    }

    #[test]
    fn month_comparison_matches_elapsed_time_on_the_previous_final_day() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);
        insert_test_usage(
            &connection,
            "current-month-evening",
            test_local_time(today - Duration::days(1), 18).timestamp_millis(),
            200,
        );
        insert_test_usage(
            &connection,
            "previous-month-before-cutoff",
            test_local_time(today - Duration::days(30), 10).timestamp_millis(),
            100,
        );
        insert_test_usage(
            &connection,
            "previous-month-after-cutoff",
            test_local_time(today - Duration::days(30), 18).timestamp_millis(),
            900,
        );

        let snapshot =
            query_snapshot_at(&connection, "month", ScanReport::default(), local_now).unwrap();

        assert_eq!(snapshot.total_tokens, 200);
        assert!(snapshot.comparison_available);
        assert!((snapshot.comparison_percent - 100.0).abs() < f64::EPSILON);
    }

    #[test]
    fn expired_quota_snapshot_is_marked_stale() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let now = Utc::now().timestamp_millis();
        connection
            .execute(
                "INSERT INTO quota_snapshot (
                    adapter_id, window_key, remaining_percent, resets_at_ms,
                    collected_at_ms, quality, source_label
                 ) VALUES ('codex', 'primary', 72, ?1, ?2, 'official_snapshot', 'log')",
                params![now - 1_000, now - Duration::minutes(30).num_milliseconds()],
            )
            .unwrap();

        let quota = load_quota(&connection, "codex", "primary").unwrap();
        assert!(quota.available);
        assert!(quota.stale);
        assert!(quota.reset_expired);
        assert!(quota.resets_in_minutes.is_none());
        assert!(quota.age_minutes.unwrap() >= 29.0);
    }

    #[test]
    fn recent_live_quota_is_fresh() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let now = Utc::now().timestamp_millis();
        connection
            .execute(
                "INSERT INTO quota_snapshot (
                    adapter_id, window_key, remaining_percent, resets_at_ms,
                    collected_at_ms, quality, source_label
                 ) VALUES ('codex', 'primary', 72, ?1, ?2, 'official_live', 'app-server')",
                params![now + Duration::hours(2).num_milliseconds(), now],
            )
            .unwrap();

        let quota = load_quota(&connection, "codex", "primary").unwrap();
        assert!(quota.available);
        assert!(!quota.stale);
        assert!(!quota.reset_expired);
        assert!(quota.resets_in_minutes.unwrap() > 119.0);
    }

    #[test]
    fn stale_claude_hook_snapshot_remains_visible_but_marked_stale() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let now = Utc::now().timestamp_millis();
        connection
            .execute(
                "INSERT INTO quota_snapshot (
                    adapter_id, window_key, remaining_percent, resets_at_ms,
                    collected_at_ms, quality, source_label
                 ) VALUES ('claude', 'five_hour', 72, ?1, ?2, 'official_snapshot', ?3)",
                params![
                    now + Duration::hours(2).num_milliseconds(),
                    now - crate::statusline::MAX_SNAPSHOT_AGE_MS - 1,
                    claude_hook::SOURCE_LABEL
                ],
            )
            .unwrap();

        let quota = load_quota(&connection, "claude", "five_hour").unwrap();
        assert!(quota.available);
        assert!(quota.stale);
        assert!(!quota.reset_expired);
        assert_eq!(quota.source_label, claude_hook::SOURCE_LABEL);
        assert_eq!(
            quota.collected_at_ms,
            Some(now - crate::statusline::MAX_SNAPSHOT_AGE_MS - 1)
        );
    }

    #[test]
    fn recent_claude_hook_snapshot_remains_available() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let now = Utc::now().timestamp_millis();
        connection
            .execute(
                "INSERT INTO quota_snapshot (
                    adapter_id, window_key, remaining_percent, resets_at_ms,
                    collected_at_ms, quality, source_label
                 ) VALUES ('claude', 'five_hour', 72, ?1, ?2, 'official_snapshot', ?3)",
                params![
                    now + Duration::hours(2).num_milliseconds(),
                    now,
                    claude_hook::SOURCE_LABEL
                ],
            )
            .unwrap();

        let quota = load_quota(&connection, "claude", "five_hour").unwrap();
        assert!(quota.available);
        assert!(!quota.stale);
    }

    #[test]
    fn live_quota_stays_fresh_across_the_compact_refresh_interval() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let now = Utc::now().timestamp_millis();
        connection
            .execute(
                "INSERT INTO quota_snapshot (
                    adapter_id, window_key, remaining_percent, resets_at_ms,
                    collected_at_ms, quality, source_label
                 ) VALUES ('codex', 'primary', 72, ?1, ?2, 'official_live', 'app-server')",
                params![
                    now + Duration::hours(2).num_milliseconds(),
                    now - Duration::minutes(5).num_milliseconds()
                ],
            )
            .unwrap();

        let quota = load_quota(&connection, "codex", "primary").unwrap();
        assert!(!quota.stale);
    }

    #[test]
    fn secondary_quota_window_is_loaded_independently() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let now = Utc::now().timestamp_millis();
        connection
            .execute(
                "INSERT INTO quota_snapshot (
                    adapter_id, window_key, remaining_percent, resets_at_ms,
                    collected_at_ms, quality, source_label
                 ) VALUES ('codex', 'primary', 72, ?1, ?2, 'official_live', 'app-server'),
                          ('codex', 'secondary', 83, ?3, ?2, 'official_live', 'app-server')",
                params![
                    now + Duration::hours(2).num_milliseconds(),
                    now,
                    now + Duration::days(6).num_milliseconds()
                ],
            )
            .unwrap();

        let primary = load_quota(&connection, "codex", "primary").unwrap();
        let secondary = load_quota(&connection, "codex", "secondary").unwrap();
        assert_eq!(primary.remaining_percent, 72.0);
        assert_eq!(secondary.remaining_percent, 83.0);
        assert!(!secondary.stale);
        assert!(secondary.resets_in_minutes.unwrap() > 8_639.0);
        assert_eq!(secondary.source_label, "app-server");
    }

    #[test]
    fn antigravity_quota_ranks_5h_before_weekly_and_prettifies_labels() {
        assert_eq!(quota_window_rank("gemini_5h").0, 0);
        assert_eq!(quota_window_rank("gemini_weekly").0, 1);
        assert_eq!(
            quota_window_label(Lang::Zh, "antigravity", "gemini_5h"),
            "Gemini · 5h"
        );
        assert_eq!(
            quota_window_label(Lang::Zh, "antigravity", "gemini_weekly"),
            "Gemini · 每周"
        );
        assert_eq!(
            quota_window_label(Lang::Zh, "antigravity", "claude_weekly"),
            "Claude · 每周"
        );
        // 2.23 的第三方模型分组（Claude and GPT models）。
        assert_eq!(quota_window_rank("3p_5h").0, 0);
        assert_eq!(
            quota_window_label(Lang::Zh, "antigravity", "3p_5h"),
            "Claude/GPT · 5h"
        );
    }

    #[test]
    fn antigravity_quota_reports_cli_snapshots_only() {
        let connection = Connection::open_in_memory().unwrap();
        crate::schema::ensure_schema(&connection).unwrap();
        let now = Utc::now().timestamp_millis();
        connection
            .execute(
                "INSERT INTO quota_snapshot (
                    adapter_id, window_key, remaining_percent, collected_at_ms, quality, source_label
                 ) VALUES
                    ('antigravity', 'gemini_5h', 70, ?1, 'official_live', 'Antigravity 官方配额'),
                    ('codex', 'primary', 80, ?1, 'official_live', 'Codex')",
                [now],
            )
            .unwrap();
        assert!(
            load_visible_agent_quota_windows(&connection, "antigravity", now)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            load_visible_agent_quota_windows(&connection, "codex", now)
                .unwrap()
                .len(),
            1
        );
        connection
            .execute(
                "INSERT INTO quota_snapshot (
                    adapter_id, window_key, remaining_percent, collected_at_ms, quality, source_label
                 ) VALUES ('antigravity', 'gemini_weekly', 60, ?1, 'official_snapshot', ?2)",
                params![now, crate::antigravity_hook::SOURCE_LABEL],
            )
            .unwrap();
        let windows = load_visible_agent_quota_windows(&connection, "antigravity", now).unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].key, "gemini_weekly");
    }

    #[test]
    fn quota_window_labels_follow_the_requested_language() {
        assert_eq!(
            quota_window_label(Lang::En, "antigravity", "gemini_weekly"),
            "Gemini · Weekly"
        );
        assert_eq!(
            quota_window_label(Lang::Zh, "claude", "seven_day"),
            "每周 · 全模型"
        );
        assert_eq!(
            quota_window_label(Lang::En, "claude", "seven_day"),
            "Weekly · All"
        );
        assert_eq!(quota_window_label(Lang::En, "codex", "secondary"), "Weekly");
        assert_eq!(
            quota_window_label(Lang::En, "deepseek", "balance_cny"),
            "Balance"
        );
        assert_eq!(
            quota_window_label(Lang::En, "claude", "seven_day_opus"),
            "Weekly · Opus"
        );
        assert_eq!(quota_window_label(Lang::En, "codex", "primary"), "Session");
    }

    #[test]
    fn kimi_quota_merges_internal_sources_into_one_visible_agent() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let now = Utc::now().timestamp_millis();
        connection
            .execute(
                "INSERT INTO quota_snapshot (
                    adapter_id, window_key, remaining_percent, resets_at_ms,
                    collected_at_ms, quality, source_label
                 ) VALUES
                    ('kimi', 'five_hour', 70, ?1, ?2, 'official_live', 'kimi-code'),
                    ('kimi', 'seven_day', 60, ?3, ?4, 'official_live', 'kimi-code'),
                    ('kimiwork', 'five_hour', 50, ?1, ?4, 'official_live', 'kimi-desktop'),
                    ('kimiwork', 'seven_day', 40, ?3, ?5, 'official_snapshot', 'kimi-desktop'),
                    ('kimiwork', 'monthly_cycle', 80, ?6, ?4, 'official_live', 'kimi-desktop')",
                params![
                    now + Duration::hours(2).num_milliseconds(),
                    now - Duration::minutes(5).num_milliseconds(),
                    now + Duration::days(6).num_milliseconds(),
                    now,
                    now - Duration::hours(1).num_milliseconds(),
                    now + Duration::days(20).num_milliseconds(),
                ],
            )
            .unwrap();

        let windows = load_visible_agent_quota_windows(
            &connection,
            "kimi",
            chrono::Utc::now().timestamp_millis(),
        )
        .unwrap();

        assert_eq!(
            windows
                .iter()
                .map(|window| window.key.as_str())
                .collect::<Vec<_>>(),
            vec!["five_hour", "seven_day", "monthly_cycle"]
        );
        assert_eq!(windows[0].view.remaining_percent, 50.0);
        assert_eq!(windows[0].view.source_label, "kimi-desktop");
        assert_eq!(windows[1].view.remaining_percent, 60.0);
        assert_eq!(windows[1].view.source_label, "kimi-code");
        assert_eq!(windows[2].view.remaining_percent, 80.0);
        assert!(!AGENT_IDS.contains(&"kimiwork"));
    }

    #[test]
    fn missing_secondary_quota_is_not_filled_from_primary() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let now = Utc::now().timestamp_millis();
        connection
            .execute(
                "INSERT INTO quota_snapshot (
                    adapter_id, window_key, remaining_percent, resets_at_ms,
                    collected_at_ms, quality, source_label
                 ) VALUES ('codex', 'primary', 72, ?1, ?2, 'official_live', 'app-server')",
                params![now + Duration::hours(2).num_milliseconds(), now],
            )
            .unwrap();

        let secondary = load_quota(&connection, "codex", "secondary").unwrap();
        assert!(!secondary.available);
        assert_eq!(secondary.remaining_percent, 0.0);
        assert_eq!(secondary.quality, "unavailable");
    }

    #[test]
    #[ignore = "requires recent WorkBuddy usage, matching session_usage and encrypted credentials only"]
    fn live_workbuddy_encrypted_quota_keeps_local_usage() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("usage.sqlite3");
        let selection = CollectionSelection::from_ids(["workbuddy"]);
        let report = scan_and_prune(&database, &selection).unwrap();
        assert!(!report.coverage_gaps.contains_key("workbuddy"));
        let before = read_snapshot(&database, "month", report).unwrap();
        assert!(before.total_tokens > 0);
        assert!(before
            .sources
            .iter()
            .any(|s| s.id == "workbuddy-local" && s.quality == "exact"));
        let rescan = scan_and_prune(&database, &selection).unwrap();
        assert!(!rescan.coverage_gaps.contains_key("workbuddy"));
        assert_eq!(
            read_snapshot(&database, "month", rescan)
                .unwrap()
                .total_tokens,
            before.total_tokens
        );
        let cache = quota::QuotaCache::default();
        for force in [true, false] {
            refresh_quotas(&database, &cache, force, &selection).unwrap();
            let snapshot =
                read_snapshot(&database, "month", ScanReport::for_selection(&selection)).unwrap();
            let entry = snapshot
                .agent_quotas
                .iter()
                .find(|q| q.agent == "workbuddy")
                .unwrap();
            assert!(entry.windows.is_empty());
            assert!(entry.note.is_some());
            assert_eq!(snapshot.total_tokens, before.total_tokens);
        }
    }

    #[test]
    #[ignore = "requires local WorkBuddy or CodeBuddy session files"]
    fn live_agent_selection_scans_only_enabled_sources() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("usage.sqlite3");
        let paused = scan_and_prune(&database, &CollectionSelection::from_ids(["codex"])).unwrap();
        assert!(paused.discovered.contains_key("codex"));
        assert!(!paused.discovered.contains_key("claude"));
        assert!(!paused.discovered.contains_key("workbuddy"));
        assert!(!paused.coverage_gaps.contains_key("workbuddy"));
        let paused = read_snapshot(&database, "today", paused).unwrap();
        assert!(!paused
            .sources
            .iter()
            .any(|source| source.id == "workbuddy-local"));

        let selected =
            scan_and_prune(&database, &CollectionSelection::from_ids(["workbuddy"])).unwrap();
        assert_eq!(selected.discovered.len(), 1);
        assert!(
            selected
                .discovered
                .get("workbuddy")
                .copied()
                .unwrap_or_default()
                > 0
        );
        let selected = read_snapshot(&database, "today", selected).unwrap();
        assert!(selected
            .sources
            .iter()
            .any(|source| source.id == "workbuddy-local"));
    }

    #[test]
    #[ignore = "reads the current user's local Codex and Claude Code logs"]
    fn live_snapshot_smoke_test() {
        let database = std::env::temp_dir().join(format!(
            "metrik-live-smoke-{}-{}.sqlite3",
            std::process::id(),
            Utc::now().timestamp_millis()
        ));
        let quota_cache = Mutex::new(HashMap::new());
        let snapshot = build_snapshot(
            &database,
            "today",
            &quota_cache,
            false,
            &CollectionSelection::default(),
        )
        .unwrap();
        println!(
            "live snapshot: total={}, codex={}, claude={}, quota_available={}, quota_remaining={:.1}, quota_source={}",
            snapshot.total_tokens,
            snapshot.agents[0].tokens,
            snapshot.agents[1].tokens,
            snapshot.agent_quotas[0].windows.first().map(|w| w.view.available).unwrap_or(false),
            snapshot.agent_quotas[0].windows.first().map(|w| w.view.remaining_percent).unwrap_or(0.0),
            snapshot.agent_quotas[0].windows.first().map(|w| w.view.source_label.clone()).unwrap_or_default()
        );
        // 口径自检在真机数据上必须零误报，否则每个用户一打开就看到警告。
        // 本机 60011 条 Codex 读数已验证 total == input + output。
        for source in &snapshot.sources {
            println!("  source {:<18} {}", source.id, source.quality_label);
            assert!(
                !source.detail.contains("与来源自报的总量不一致"),
                "口径自检在真机数据上误报：{} / {}",
                source.id,
                source.detail
            );
        }
        assert!(!snapshot.is_demo);
        assert!((1..=24).contains(&snapshot.series.len()));
        let expected_last_label = format!("{:02}:00", snapshot.series.len() - 1);
        assert_eq!(
            snapshot.series.last().map(|point| point.label.as_str()),
            Some(expected_last_label.as_str())
        );
        std::fs::remove_file(database).ok();
    }

    /// 稳态刷新不得拉起子进程——#186（每轮快照一个 PowerShell）与 #210（每次
    /// 探测遗留一个 git 克隆）这一类问题的总闸。第一轮快照可以按需探测（额度、
    /// 端点发现），之后的快照都落在各来源的节流窗口内（最短 45 秒），一个子进程
    /// 都不该再有。计数按线程记录，快照在本线程上同步完成。
    ///
    /// 结论与本机装了哪些 Agent 无关，但它会读本机数据并发起真实探测，所以默认
    /// 忽略；CI 在干净的 runner 上显式运行（`cargo test -- --ignored steady_state`）。
    #[test]
    #[ignore = "reads the current machine's agent data and starts real quota probes"]
    fn steady_state_snapshots_start_no_child_processes() {
        let database = std::env::temp_dir().join(format!(
            "metrik-spawn-budget-{}-{}.sqlite3",
            std::process::id(),
            Utc::now().timestamp_millis()
        ));
        let quota_cache = Mutex::new(HashMap::new());
        let before = crate::child_process::spawned_on_this_thread();
        let selection = CollectionSelection::default();
        build_snapshot(&database, "today", &quota_cache, false, &selection).unwrap();
        let first = crate::child_process::spawned_on_this_thread();
        for _ in 0..5 {
            build_snapshot(&database, "today", &quota_cache, false, &selection).unwrap();
        }
        let steady = crate::child_process::spawned_on_this_thread();
        std::fs::remove_file(&database).ok();

        let delta = |from: &[(crate::child_process::Site, u32)],
                     to: &[(crate::child_process::Site, u32)]| {
            from.iter()
                .zip(to)
                .filter(|((_, was), (_, now))| now > was)
                .map(|((site, was), (_, now))| (*site, now - was))
                .collect::<Vec<_>>()
        };
        println!("first snapshot started: {:?}", delta(&before, &first));
        let extra = delta(&first, &steady);
        assert!(
            extra.is_empty(),
            "steady-state snapshots started child processes: {extra:?}"
        );
    }

    /// 在真实日志上核对项目归属的覆盖率：每个 adapter 有多少 token 能落到项目、
    /// 落到了哪些目录。只读日志，不建账本、不发网络请求。
    #[test]
    #[ignore = "reads the current user's local agent logs"]
    fn live_project_attribution_smoke_test() {
        let cutoff_ms = Utc::now().timestamp_millis() - 7 * 86_400_000;
        let adapters: Vec<Box<dyn AgentAdapter>> = vec![
            Box::new(CodexAdapter::detected()),
            Box::new(ClaudeAdapter::detected()),
            Box::new(ZcodeAdapter::detected()),
            Box::new(OpencodeAdapter::detected()),
            Box::new(KimiAdapter::detected()),
            Box::new(WorkbuddyAdapter::detected()),
            Box::new(PiAdapter::detected()),
            Box::new(HermesAdapter::detected()),
            Box::new(MinimaxAdapter::detected()),
            Box::new(DshAdapter::detected()),
        ];

        for adapter in adapters {
            let mut attributed = 0_i64;
            let mut unattributed = 0_i64;
            let mut projects: HashMap<String, i64> = HashMap::new();
            for candidate in adapter.discover(cutoff_ms) {
                let Ok(scan) = adapter.parse(&candidate, cutoff_ms) else {
                    continue;
                };
                for event in scan.source.events {
                    let tokens = event.tokens.processed();
                    match event.project_path {
                        Some(path) => {
                            attributed += tokens;
                            *projects.entry(path).or_default() += tokens;
                        }
                        None => unattributed += tokens,
                    }
                }
            }
            let total = attributed + unattributed;
            let share = if total > 0 {
                attributed as f64 * 100.0 / total as f64
            } else {
                0.0
            };
            println!(
                "{}: {total} tokens, {share:.1}% 有项目归属, {} 个原始目录",
                adapter.id(),
                projects.len()
            );
            // 默认分组规则（无手动规则）下的归并效果。
            let mut resolver = ProjectResolver::new(crate::projects::ProjectRules::default());
            let mut grouped: HashMap<String, i64> = HashMap::new();
            let mut hidden = 0_i64;
            for (path, tokens) in &projects {
                match resolver.resolve(path) {
                    Resolution::Project { path, .. } => *grouped.entry(path).or_default() += tokens,
                    Resolution::Hidden => hidden += tokens,
                }
            }
            println!(
                "    默认规则归并后: {} 个项目, 内置隐藏 {hidden}",
                grouped.len()
            );
            for path in ranked_keys(&grouped).into_iter().take(5) {
                println!("    {path}: {}", grouped[&path]);
            }
        }
    }

    #[test]
    fn report_is_empty_for_an_empty_ledger() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);

        let report = report_at(&connection, local_now).unwrap();

        assert!(report.days.is_empty());
        assert_eq!(report.first_event_ms, None);
        assert_eq!(report.last_event_ms, None);
        assert_eq!(report.total_tokens, 0);
        assert!(report.top_models.is_empty());
        assert_eq!(report.streak_days, 0);
        for agent in &report.agents {
            assert_eq!(agent.tokens, 0);
            assert_eq!(agent.active_days, 0);
        }
    }

    #[test]
    fn report_aggregates_multiple_days_and_agents_across_the_local_day_boundary() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);

        // Two events land in the same local day just either side of midnight.
        insert_test_usage_full(
            &connection,
            "codex-late",
            "codex",
            test_local_time(today - Duration::days(1), 23).timestamp_millis(),
            Some("gpt-5"),
            10,
            0,
            0,
            5,
        );
        insert_test_usage_full(
            &connection,
            "codex-early",
            "codex",
            test_local_time(today - Duration::days(1), 1).timestamp_millis(),
            Some("gpt-5"),
            4,
            0,
            0,
            1,
        );
        insert_test_usage_full(
            &connection,
            "claude-today",
            "claude",
            test_local_time(today, 9).timestamp_millis(),
            Some("claude-sonnet"),
            7,
            1,
            0,
            2,
        );

        let report = report_at(&connection, local_now).unwrap();

        assert_eq!(report.days.len(), 2);
        let yesterday_key = (today - Duration::days(1)).format("%Y-%m-%d").to_string();
        let today_key = today.format("%Y-%m-%d").to_string();
        let yesterday_row = report
            .days
            .iter()
            .find(|day| day.date == yesterday_key)
            .unwrap();
        assert_eq!(yesterday_row.tokens, 20);
        assert_eq!(yesterday_row.by_agent.get("codex"), Some(&20));
        let today_row = report
            .days
            .iter()
            .find(|day| day.date == today_key)
            .unwrap();
        assert_eq!(today_row.tokens, 10);
        assert_eq!(today_row.by_agent.get("claude"), Some(&10));

        assert_eq!(report.total_tokens, 30);

        let codex_agent = report.agents.iter().find(|a| a.id == "codex").unwrap();
        assert_eq!(codex_agent.tokens, 20);
        assert_eq!(codex_agent.active_days, 1);
        let claude_agent = report.agents.iter().find(|a| a.id == "claude").unwrap();
        assert_eq!(claude_agent.tokens, 10);
        assert_eq!(claude_agent.active_days, 1);

        let codex_model = report
            .top_models
            .iter()
            .find(|m| m.agent == "codex" && m.model == "gpt-5")
            .unwrap();
        assert_eq!(codex_model.tokens, 20);

        // Both days are consecutive, so the streak covers both.
        assert_eq!(report.streak_days, 2);
    }

    #[test]
    fn report_streak_stops_at_a_gap_and_counts_from_the_latest_active_day() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);

        // Active today, yesterday, day-before-yesterday, then a gap, then one
        // more isolated active day further back.
        for offset in [0_i64, 1, 2] {
            insert_test_usage(
                &connection,
                &format!("recent-{offset}"),
                test_local_time(today - Duration::days(offset), 10).timestamp_millis(),
                50,
            );
        }
        insert_test_usage(
            &connection,
            "isolated",
            test_local_time(today - Duration::days(10), 10).timestamp_millis(),
            50,
        );

        let report = report_at(&connection, local_now).unwrap();

        assert_eq!(report.streak_days, 3);
        assert_eq!(report.days.len(), 4);
    }

    #[test]
    fn report_first_and_last_event_ms_span_the_full_ledger_not_just_the_window() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);
        let earliest_ms = (local_now - Duration::days(REPORT_WINDOW_DAYS)).timestamp_millis();
        let latest_ms = test_local_time(today, 11).timestamp_millis();

        connection
            .execute(
                "INSERT INTO remote_usage_event (device_id, event_id, adapter_id,
                     occurred_at_ms, processed_tokens) VALUES ('peer', 'first', 'codex', ?1, 10)",
                [earliest_ms],
            )
            .unwrap();
        insert_test_usage(&connection, "last", latest_ms, 20);

        let report = report_at(&connection, local_now).unwrap();

        assert_eq!(report.first_event_ms, Some(earliest_ms));
        assert_eq!(report.last_event_ms, Some(latest_ms));
    }

    #[test]
    fn an_event_seen_on_several_devices_is_counted_once() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 10, 15).unwrap();
        let local_now = test_local_time(today, 12);
        let at = test_local_time(today, 10).timestamp_millis();

        // 同一份 Agent 日志被两台远端设备和本机各自解析：事件标识为 stable_hash("{agent}|{event_key}")。
        insert_test_usage(&connection, "shared", at, 100);
        let shared_id = stable_hash("codex|shared");
        let remote_only_id = stable_hash("codex|remote-only");
        let only_b_id = stable_hash("codex|only-b");
        for (device, event_id, tokens) in [
            ("device-a", shared_id.as_str(), 100),
            ("device-b", shared_id.as_str(), 100),
            ("device-a", remote_only_id.as_str(), 40),
            ("device-b", remote_only_id.as_str(), 40),
            ("device-b", only_b_id.as_str(), 7),
        ] {
            connection
                .execute(
                    "INSERT INTO remote_usage_event (device_id, event_id, adapter_id,
                         occurred_at_ms, processed_tokens) VALUES (?1, ?2, 'codex', ?3, ?4)",
                    params![device, event_id, at, tokens],
                )
                .unwrap();
        }

        let snapshot =
            query_snapshot_at(&connection, "today", ScanReport::default(), local_now).unwrap();
        assert_eq!(snapshot.total_tokens, 147);
        assert_eq!(sum_tokens_between(&connection, at, at + 1).unwrap(), 147);
        assert_eq!(report_at(&connection, local_now).unwrap().total_tokens, 147);
    }

    #[test]
    fn report_never_touches_scan_source_bookkeeping() {
        // report_at only issues SELECT queries against usage_event and
        // remote_usage_event; it must never discover, parse, or write
        // scan_source rows the way build_snapshot does.
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        insert_test_usage(
            &connection,
            "codex-a",
            test_local_time(today, 10).timestamp_millis(),
            10,
        );

        let report = report_at(&connection, test_local_time(today, 12)).unwrap();

        let scan_source_rows: i64 = connection
            .query_row("SELECT COUNT(*) FROM scan_source", [], |row| row.get(0))
            .unwrap();
        assert_eq!(scan_source_rows, 0);
        assert_eq!(report.total_tokens, 10);
    }

    #[test]
    fn mixed_case_model_variants_merge_under_official_spelling_and_price_correctly() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let today = Local::now().date_naive();
        let local_now = test_local_time(today, 12);
        let at = test_local_time(today, 10).timestamp_millis();

        insert_test_usage_full(
            &connection,
            "glm-upper",
            "zcode",
            at,
            Some("GLM-5.3"),
            100_000,
            0,
            0,
            50_000,
        );
        insert_test_usage_full(
            &connection,
            "glm-lower",
            "zcode",
            at,
            Some("glm-5.3"),
            200_000,
            0,
            0,
            50_000,
        );
        insert_test_usage_full(
            &connection,
            "glm-flashx",
            "zcode",
            at,
            Some("GLM-5.3-FlashX"),
            1_000_000,
            0,
            0,
            0,
        );
        insert_test_usage_full(
            &connection,
            "minimax-lower",
            "opencode",
            at,
            Some("minimax-m3.1-flash"),
            500_000,
            0,
            0,
            0,
        );
        insert_test_usage_full(
            &connection,
            "minimax-mixed",
            "opencode",
            at,
            Some("MiniMax-M3.1-Flash"),
            500_000,
            0,
            0,
            0,
        );

        let snapshot =
            query_snapshot_at(&connection, "today", ScanReport::default(), local_now).unwrap();

        let glm_models: Vec<_> = snapshot
            .models
            .iter()
            .filter(|entry| entry.agent == "zcode" && entry.model.eq_ignore_ascii_case("glm-5.3"))
            .collect();
        assert_eq!(glm_models.len(), 1);
        assert_eq!(glm_models[0].model, "glm-5.3");
        assert_eq!(glm_models[0].tokens, 400_000);

        let minimax_models: Vec<_> = snapshot
            .models
            .iter()
            .filter(|entry| {
                entry.agent == "opencode" && entry.model.eq_ignore_ascii_case("minimax-m3.1-flash")
            })
            .collect();
        assert_eq!(minimax_models.len(), 1);
        assert_eq!(minimax_models[0].model, "MiniMax-M3.1-Flash");
        assert_eq!(minimax_models[0].tokens, 1_000_000);

        assert_eq!(snapshot.cost.unpriced_tokens, 0);
        assert!(snapshot.cost.total_usd > 0.0);
    }

    #[test]
    fn read_snapshot_pins_consistent_wal_point_across_concurrent_local_ingest() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("wal-snapshot.sqlite3");
        let writer = storage::open_database(&db_path).unwrap();
        let _ = sync::device_identity(&writer);

        let local_now = Local
            .with_ymd_and_hms(2026, 3, 18, 12, 0, 0)
            .single()
            .unwrap();
        let at = local_now.timestamp_millis() - 5_000;
        let event_key = "shared-event-1";
        let remote_id = stable_hash(&format!("codex|{event_key}"));

        writer
            .execute(
                "INSERT INTO sync_device (device_id, label, exported_at_ms, last_import_ms)
                 VALUES ('peer01', 'Peer', ?1, ?1)",
                params![at],
            )
            .unwrap();
        writer
            .execute(
                "INSERT INTO remote_usage_event (device_id, event_id, adapter_id, occurred_at_ms, processed_tokens)
                 VALUES ('peer01', ?1, 'codex', ?2, 100)",
                params![remote_id, at],
            )
            .unwrap();

        let reader = storage::open_database_read_only(&db_path).unwrap();
        let snapshot = with_read_snapshot(&reader, |tx| {
            // 先触发一次 SELECT 锁定 WAL 读快照点，模拟 query_snapshot 第一步已开始读取本地表。
            let initial_local: i64 = tx
                .query_row("SELECT COUNT(*) FROM usage_event", [], |row| row.get(0))
                .unwrap();
            assert_eq!(initial_local, 0);

            // 模拟后台扫描线程在读快照已建立后提交两条本地事件（一条与远端同 key、一条全新本地事件）：
            // 若 with_read_snapshot 未能固定 WAL MVCC 快照点，后续 query_snapshot_at 会读到新写入的 250，
            // 使 total_tokens 变成 350 且 models 非空，从而立即抓出退化。
            insert_test_usage_full(&writer, event_key, "codex", at, Some("gpt-5"), 100, 0, 0, 0);
            insert_test_usage_full(
                &writer,
                "concurrent-local-2",
                "codex",
                at + 1,
                Some("gpt-5"),
                250,
                0,
                0,
                0,
            );

            query_snapshot_at(tx, "today", ScanReport::default(), local_now)
        })
        .unwrap();

        assert_eq!(snapshot.total_tokens, 100);
        assert!(!snapshot.models.iter().any(|m| m.model == "gpt-5"));

        // 释放旧快照后再次读取：同 key 的 100 去重只计一次，加上新本地 250 合计精确为 350（绝不翻倍成 450）。
        let next_snapshot =
            query_snapshot_at(&reader, "today", ScanReport::default(), local_now).unwrap();
        assert_eq!(next_snapshot.total_tokens, 350);
        assert_eq!(
            next_snapshot
                .models
                .iter()
                .find(|m| m.model == "gpt-5")
                .map(|m| m.tokens),
            Some(350)
        );
    }

    #[test]
    fn read_snapshot_persists_stable_device_id_without_prior_scan() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("standalone-read-snapshot.sqlite3");

        // 1) 未初始化设备标识的空库在只读连接或读事务中不会伪造未落盘的随机 ID，也不会报错崩溃。
        let empty = storage::open_database(&db_path).unwrap();
        drop(empty);
        let ro_unseeded = storage::open_database_read_only(&db_path).unwrap();
        assert!(!sync::has_device_identity(&ro_unseeded));
        assert!(sync::sync_view(&ro_unseeded).is_err());
        query_snapshot(&ro_unseeded, "today", ScanReport::default()).unwrap();
        drop(ro_unseeded);

        // 2) 直接调用 read_snapshot（无前置 scan_and_prune）会在进入读事务前落盘稳定设备 ID，
        // 不会在 with_read_snapshot drop 时被静默回滚。
        let first = read_snapshot(&db_path, "today", ScanReport::default()).unwrap();
        let ro_after_first = storage::open_database_read_only(&db_path).unwrap();
        assert!(sync::has_device_identity(&ro_after_first));
        let id_after_first = sync::sync_view(&ro_after_first).unwrap().device_id;
        drop(ro_after_first);

        let second = read_snapshot(&db_path, "today", ScanReport::default()).unwrap();
        let ro_after_second = storage::open_database_read_only(&db_path).unwrap();
        let id_after_second = sync::sync_view(&ro_after_second).unwrap().device_id;
        assert_eq!(id_after_first, id_after_second);
        assert_eq!(first.total_tokens, second.total_tokens);
    }
}
