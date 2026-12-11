use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// 所有已启用 adapter 的 ID，前端 series 与汇总按此顺序输出。
/// qoder 是配额-only：Qoder、QoderWork 与 Qoder CLI 共用同一账户级 Credits
/// 配额来源。Qoder CLI 的本地遥测 token 字段实测为 0，不能作为用量账本来源。
/// kimiwork 只保留为内部配额来源，窗口合并到 kimi，不作为独立可见 Agent。
/// qwen 只有本地用量：pi 的 qwen-token-plan key 用量归属到这张卡；百炼 Token
/// Plan 没有可编程的官方额度接口，不拉官方配额。
/// deepseek 是配额-only：没有本地日志来源，只拉官方账户余额（金额，非百分比）。
/// hermes 只有本地用量：Hermes 是 harness，全部执行消耗都留在这张卡；
/// 上游官方套餐余量由对应 quota source 独立展示，不改写 Agent 用量归属。
/// cursor 只有用量：取 cursor.com 仪表盘的账号级逐次事件，需在设置里开启。
/// dsh 只有本地用量：DeepSeek Harness 是 harness，走 coding plan 的用量按
/// provider 路由归属到对应卡片，DeepSeek 按量计费的留在这张卡。
/// grokbot 是配额-only：Grok Bot 不在本地写逐轮 usage（转录只有 UI 层
/// 消息），卡片只承载 SuperGrok/Grok Bot/Cursor 共用的账号级统一额度池，
/// 读法需在设置里开启。
pub const AGENT_IDS: [&str; 17] = [
    "codex",
    "claude",
    "zcode",
    "opencode",
    "kimi",
    "antigravity",
    "workbuddy",
    "qoder",
    "deepseek",
    "dsh",
    "grok",
    "grokbot",
    "pi",
    "qwen",
    "hermes",
    "cursor",
    "minimax",
];

#[derive(Clone, Debug)]
pub struct CollectionSelection(Vec<&'static str>);

impl CollectionSelection {
    pub fn from_ids<'a>(ids: impl IntoIterator<Item = &'a str>) -> Self {
        let ids: std::collections::HashSet<_> = ids.into_iter().collect();
        Self(
            AGENT_IDS
                .into_iter()
                .filter(|id| ids.contains(id))
                .collect(),
        )
    }

    pub fn contains(&self, id: &str) -> bool {
        self.0.contains(&id)
    }

    pub fn scans(&self, source: &str) -> bool {
        if source == "aicross" {
            // The dispatcher replaces session logs for these runners.
            return ["claude", "codex", "pi"].iter().any(|id| self.contains(id));
        }
        self.contains(source)
    }

    pub fn refreshes_quota(&self, provider: &str) -> bool {
        self.contains(if provider == "kimiwork" {
            "kimi"
        } else {
            provider
        })
    }
}

impl Default for CollectionSelection {
    fn default() -> Self {
        Self(AGENT_IDS.to_vec())
    }
}

/// 对外展示名，与桌面快照、CLI JSON 共用一份，避免各出口各自漂移。
pub fn agent_label(id: &str) -> &'static str {
    match id {
        "codex" => "ChatGPT",
        "claude" => "Claude",
        "zcode" => "GLM",
        "opencode" => "OpenCode",
        "kimi" => "Kimi",
        "antigravity" => "Antigravity",
        "workbuddy" => "WorkBuddy",
        "qoder" => "Qoder",
        "deepseek" => "DeepSeek",
        "dsh" => "DeepSeek Harness",
        "grok" => "Grok",
        "grokbot" => "Grok Bot",
        "pi" => "Pi",
        "qwen" => "Qwen",
        "hermes" => "Hermes",
        "cursor" => "Cursor",
        "minimax" => "MiniMax",
        _ => "Agent",
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TokenVector {
    pub input_uncached: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub output: i64,
    pub reasoning_output: i64,
}

impl TokenVector {
    pub fn processed(&self) -> i64 {
        self.input_uncached + self.cache_read + self.cache_write + self.output
    }

    /// 口径自检：把我们拆出来的分量和来源**自己报的总量**比一次。
    ///
    /// 读日志算 token 最危险的错法不是崩溃，而是把字段语义理解反了——
    /// reasoning 是否已含在 output 里、缓存读是否已含在输入里、拿到的是累计
    /// 还是增量、百分比是已用还是剩余。这类错**不会报错，只会显示一个看着
    /// 合理的错数字**，用户无从察觉。（真事：广泛使用的 tokscale 假设
    /// output 不含 reasoning 而分开相加，本机 11 万条 Codex 读数证明它是错的。）
    ///
    /// 凡是来源自带总量的，就用它当判据。对不上即记一次诊断，该来源标为
    /// 「数据不完整」并说明原因——把安静的错变成响亮的错。
    ///
    /// `reported_total <= 0` 视为"来源没报"，不参与判定：缺字段不是错。
    pub fn disagrees_with_reported_total(&self, reported_total: i64) -> bool {
        reported_total > 0 && self.processed() != reported_total
    }

    pub fn positive_delta(&self, previous: Option<&Self>) -> Self {
        let Some(previous) = previous else {
            return self.clone();
        };

        let source_reset = self.input_uncached < previous.input_uncached
            || self.cache_read < previous.cache_read
            || self.cache_write < previous.cache_write
            || self.output < previous.output;
        if source_reset {
            return self.clone();
        }

        Self {
            input_uncached: (self.input_uncached - previous.input_uncached).max(0),
            cache_read: (self.cache_read - previous.cache_read).max(0),
            cache_write: (self.cache_write - previous.cache_write).max(0),
            output: (self.output - previous.output).max(0),
            reasoning_output: (self.reasoning_output - previous.reasoning_output).max(0),
        }
    }

    pub fn component_max(&mut self, other: &Self) {
        self.input_uncached = self.input_uncached.max(other.input_uncached);
        self.cache_read = self.cache_read.max(other.cache_read);
        self.cache_write = self.cache_write.max(other.cache_write);
        self.output = self.output.max(other.output);
        self.reasoning_output = self.reasoning_output.max(other.reasoning_output);
    }
}

#[derive(Clone, Debug)]
pub struct UsageEvent {
    pub event_id: String,
    pub adapter_id: &'static str,
    pub event_key: String,
    pub occurred_at_ms: i64,
    pub session_id: String,
    pub model: Option<String>,
    pub tokens: TokenVector,
    pub quality: &'static str,
    /// 事件所属项目的工作目录（各 Agent 的 cwd / session directory）。
    /// 拿不到就是 None——不从会话名或日志路径反推。
    /// 刻意不参与账本身份冲突判定：它是事件的附带归属，不是计量事实。
    pub project_path: Option<String>,
    /// Validated single-request input size; never a session or period total.
    pub request_input_tokens: Option<i64>,
    /// Elapsed milliseconds for this completed response, including waiting,
    /// prefill, reasoning and any tools inside the recorded response interval.
    /// Optional enrichment, not part of token identity or conflict payload.
    pub response_duration_ms: Option<i64>,
    pub first_token_latency_ms: Option<i64>,
    pub stream_duration_ms: Option<i64>,
}

impl UsageEvent {
    pub fn new(
        adapter_id: &'static str,
        event_key: String,
        occurred_at_ms: i64,
        session_id: String,
        model: Option<String>,
        tokens: TokenVector,
        quality: &'static str,
    ) -> Self {
        let event_id = stable_hash(&format!("{adapter_id}|{event_key}"));
        Self {
            event_id,
            adapter_id,
            event_key,
            occurred_at_ms,
            session_id,
            model,
            tokens,
            quality,
            project_path: None,
            request_input_tokens: None,
            response_duration_ms: None,
            first_token_latency_ms: None,
            stream_duration_ms: None,
        }
    }

    #[cfg(test)]
    pub fn same_measured_payload(&self, other: &Self) -> bool {
        self.adapter_id == other.adapter_id
            && self.event_key == other.event_key
            && self.occurred_at_ms == other.occurred_at_ms
            && self.session_id == other.session_id
            && self.tokens == other.tokens
    }

    /// 附加项目归属；`None` 与空白路径都保持"未归属"。
    pub fn with_project(mut self, project_path: Option<String>) -> Self {
        self.project_path = project_path.and_then(|value| normalize_project_path(&value));
        self
    }

    /// Only use an explicitly recorded start and completion for the same
    /// response. A session span or gap between messages is never a substitute.
    pub fn with_response_timing(mut self, start_ms: Option<i64>, end_ms: Option<i64>) -> Self {
        self.response_duration_ms = start_ms.zip(end_ms).and_then(|(start, end)| {
            if start <= 0 {
                return None;
            }
            end.checked_sub(start).filter(|duration| *duration > 0)
        });
        self
    }

    /// A duration the source itself recorded for this one model request.
    pub fn with_response_duration(mut self, duration_ms: Option<i64>) -> Self {
        self.response_duration_ms = duration_ms.filter(|duration| *duration > 0);
        self
    }

    /// Both phases must come from the same completed request to derive its total.
    pub fn set_response_phases(&mut self, first_token_ms: Option<i64>, stream_ms: Option<i64>) {
        self.first_token_latency_ms = first_token_ms.filter(|ms| *ms >= 0);
        self.stream_duration_ms = stream_ms.filter(|ms| *ms >= 0);
        self.response_duration_ms = self
            .first_token_latency_ms
            .zip(self.stream_duration_ms)
            .and_then(|(first, stream)| first.checked_add(stream))
            .filter(|ms| *ms > 0);
    }
}

/// 项目路径的存储形态：反斜杠转正斜杠、去掉尾部分隔符、Windows 盘符统一大写。
/// 盘符大小写是同一台机器上不同 Agent 之间唯一实测会分叉的地方（`D:\work` 与
/// `d:/work`）；路径其余部分按各 Agent 报出的原样保留，不做大小写折叠。
pub fn normalize_project_path(value: &str) -> Option<String> {
    let mut path = value.trim().replace('\\', "/");
    while path.len() > 1 && path.ends_with('/') && !path.ends_with(":/") {
        path.pop();
    }
    if path.is_empty() {
        return None;
    }
    let mut chars = path.chars();
    if let (Some(drive), Some(':')) = (chars.next(), chars.next()) {
        if drive.is_ascii_alphabetic() {
            path = format!("{}{}", drive.to_ascii_uppercase(), &path[1..]);
        }
    }
    Some(path)
}

#[derive(Clone, Debug)]
pub struct QuotaSample {
    pub adapter_id: &'static str,
    pub window_key: String,
    pub remaining_percent: f64,
    pub resets_at_ms: Option<i64>,
    pub collected_at_ms: i64,
    pub source_label: String,
    pub quality: &'static str,
}

/// 重置时间的合理性校验：实测 Claude Code 在重置时间未知时会下发哨兵值
/// （1900000000 秒 ≈ 2030 年），直接展示就是"1331 天后重置"。重置时间必然
/// 落在窗口语义内（5h 窗 ~6h、7d 窗 ~8d、月级窗口 ~35 天），越界一律丢弃
/// ——宁可不显示倒计时，也不显示错的。
pub fn sane_resets_at_ms(window_key: &str, resets_at_ms: i64, collected_at_ms: i64) -> Option<i64> {
    const HOUR_MS: i64 = 3_600_000;
    const DAY_MS: i64 = 86_400_000;
    let max_span_ms = if window_key == "five_hour" {
        6 * HOUR_MS
    } else if window_key.starts_with("seven_day") {
        8 * DAY_MS
    } else {
        35 * DAY_MS
    };
    // 下界放宽 10 分钟：采集时刻与负载内时间戳之间有合理的时钟/排程差。
    let plausible = resets_at_ms >= collected_at_ms - 10 * 60_000
        && resets_at_ms <= collected_at_ms + max_span_ms;
    plausible.then_some(resets_at_ms)
}

/// 额度"告急"的统一界线（剩余 <= 15%，即已用 >= 85%）：告警通知、桌面胶囊条/浮窗行首、
/// macOS WidgetKit 小组件圆环统一以此决定是否把吃紧的长周期窗口顶到台面。
pub const QUOTA_LOW_REMAINING_PERCENT: f64 = 15.0;

/// 余额窗口（DeepSeek 的 balance_cny 等）存的是金额不是百分比。
pub fn is_balance_window(window_key: &str) -> bool {
    window_key.starts_with("balance")
}

/// 额度窗口的周期档位（数字越小周期越短）：
/// 0 = 5h / primary，1 = 每周 / secondary，2 = 月度或其余窗口，3 = 超额付费。
pub fn quota_window_tier(key: &str) -> u8 {
    match key {
        "five_hour" | "primary" => 0,
        "seven_day" | "secondary" => 1,
        // 超额付费是套餐外的补充预算，排在全部套餐窗口之后。
        "extra_usage" => 3,
        other => {
            if other.ends_with("_5h") || other.contains("5h") {
                0
            } else if other.ends_with("_weekly")
                || other.ends_with("_7d")
                || other.contains("weekly")
            {
                1
            } else {
                2
            }
        }
    }
}

/// 窗口展示排序键：按周期档位从短到长，同档位按窗口键字母序。
pub fn quota_window_rank(key: &str) -> (u8, String) {
    let tier = quota_window_tier(key);
    let tie = match key {
        "five_hour" | "primary" | "seven_day" | "secondary" | "extra_usage" => String::new(),
        other => other.to_owned(),
    };
    (tier, tie)
}

/// 从已按 `quota_window_rank` 排好序的窗口序列中挑出当前真正约束用量的窗口：
/// 平时取最短有效周期档位内剩余比例最低的窗口（例如 Antigravity 同时有
/// `3p_5h` 与 `gemini_5h` 两个 5h 池时，取消耗更多的那个，并列保持原排序）；
/// 有任意非余额窗口进入告急区间（<= 15%）时，改取全局剩余比例最低的窗口
/// （并列保持短周期优先）。
pub fn binding_quota_window<'a>(
    windows: impl IntoIterator<Item = &'a AgentQuotaWindow>,
) -> Option<&'a AgentQuotaWindow> {
    let mut shortest_tier: Option<u8> = None;
    let mut shortest_best: Option<&AgentQuotaWindow> = None;
    let mut tightest_low: Option<&AgentQuotaWindow> = None;
    for window in windows {
        if !window.view.available || window.view.reset_expired {
            continue;
        }
        let tier = quota_window_tier(&window.key);
        let balance = is_balance_window(&window.key);
        match shortest_best {
            None => {
                shortest_tier = Some(tier);
                shortest_best = Some(window);
            }
            Some(current)
                if shortest_tier == Some(tier)
                    && !balance
                    && !is_balance_window(&current.key)
                    && window.view.remaining_percent < current.view.remaining_percent =>
            {
                shortest_best = Some(window);
            }
            _ => {}
        }
        if !balance
            && window.view.remaining_percent <= QUOTA_LOW_REMAINING_PERCENT
            && tightest_low.is_none_or(|current| {
                window.view.remaining_percent < current.view.remaining_percent
            })
        {
            tightest_low = Some(window);
        }
    }
    tightest_low.or(shortest_best)
}

/// Codex 的 primary/secondary 只是槽位，不是窗口语义：套餐不同，同一个槽位
/// 可能是 5 小时窗也可能是周窗（prolite 的 primary 就是 10080 分钟的周窗）。
/// 按窗口时长归类，槽位只作为缺时长时的回退，避免把周额度标成"5 小时"。
pub fn codex_window_key(window_minutes: Option<i64>, slot: &str) -> String {
    match window_minutes {
        Some(minutes) if minutes <= 1440 => "primary".into(),
        Some(_) => "secondary".into(),
        None => slot.to_owned(),
    }
}

#[derive(Debug)]
pub struct ParsedSource {
    pub source_id: String,
    pub adapter_id: &'static str,
    pub locator: PathBuf,
    pub logical_key: String,
    pub size: u64,
    pub mtime_ns: i64,
    pub events: Vec<UsageEvent>,
    pub quotas: Vec<QuotaSample>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSnapshot {
    pub generated_at: String,
    pub period: String,
    pub is_demo: bool,
    pub total_tokens: i64,
    pub comparison_percent: f64,
    pub comparison_available: bool,
    pub series: Vec<SeriesPoint>,
    pub agent_quotas: Vec<AgentQuotaView>,
    pub agents: Vec<AgentSummary>,
    pub models: Vec<ModelSummary>,
    pub sources: Vec<SourceView>,
    pub cost: CostSummary,
    pub indexing: IndexingView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub antigravity_refresh: Option<AntigravityRefresh>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityRefresh {
    pub quota: Option<AntigravityQuotaRefresh>,
    pub usage: Option<AntigravityUsageScan>,
    pub redirection_trust_enforced: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityQuotaRefresh {
    pub checked_at_ms: i64,
    pub snapshot_at_ms: Option<i64>,
    pub imported_at_ms: Option<i64>,
    pub status: AntigravityQuotaRefreshStatus,
    pub window_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_error: Option<i32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AntigravityQuotaRefreshStatus {
    Paused,
    Waiting,
    InvalidSnapshot,
    ReadFailed,
    WriteFailed,
    Imported,
    UpToDate,
    OlderSnapshot,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityUsageScan {
    pub checked_at_ms: i64,
    pub status: AntigravityUsageScanStatus,
    pub discovered: usize,
    pub read: usize,
    pub failed: usize,
    pub pending: usize,
    pub discovery_errors: usize,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_error: Option<i32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AntigravityUsageScanStatus {
    Paused,
    Complete,
    Partial,
    Failed,
}

/// 历史索引的补齐进度。日志按固定的保留期视界解析，与 UI 选的周期无关；
/// 首次索引和解析器升级后剩下的文件分批补齐，每次快照只花掉一小段时间预算。
/// `pending > 0` 时账本尚未覆盖完整历史，数字必须显式标注为补齐中，
/// 不得当作精确结果呈现。
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexingView {
    pub pending: usize,
}

/// 周期内的估算成本，与官方账单和本地解析用量是三类不同事实，永远分开呈现；
/// 没有可靠定价的模型（见 `pricing.rs`）不猜价格，其 token 计入
/// `unpriced_tokens` 而不是被折算进 `total_usd`。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CostSummary {
    pub available: bool,
    pub total_usd: f64,
    pub unpriced_tokens: i64,
    pub pricing_as_of: String,
    pub by_agent: Vec<AgentCost>,
    pub series: Vec<CostSeriesPoint>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CostSeriesPoint {
    pub label: String,
    pub usd: f64,
    pub unpriced_tokens: i64,
    pub by_agent: BTreeMap<String, f64>,
    pub unpriced_by_agent: BTreeMap<String, i64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCost {
    pub agent: String,
    pub usd: f64,
    pub unpriced_tokens: i64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesPoint {
    pub label: String,
    pub tokens: BTreeMap<String, i64>,
}

/// 一个 Agent 的全部官方滚动窗口（Session、每周、模型专属周限等），
/// 按短窗→长窗→其余的顺序排列；来源没有的窗口不臆造。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentQuotaView {
    pub agent: String,
    pub binding_window_key: Option<String>,
    pub windows: Vec<AgentQuotaWindow>,
    /// 没有可用窗口、或已开启 OAuth 直连但最近一次刷新失败回退旧快照时的说明。
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note_at_ms: Option<i64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentQuotaWindow {
    pub key: String,
    pub label: String,
    pub view: QuotaView,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaView {
    pub available: bool,
    pub remaining_percent: f64,
    pub resets_in_minutes: Option<f64>,
    pub age_minutes: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collected_at_ms: Option<i64>,
    pub stale: bool,
    pub reset_expired: bool,
    pub source_label: String,
    pub quality: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSummary {
    pub id: String,
    pub tokens: i64,
    /// 未缓存输入、缓存读取、缓存写入、输出——processed 口径的分量拆解，
    /// 四项相加等于 `tokens`（同步导入的远端事件不带分量，按 0 计入）。
    pub input_uncached: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub output: i64,
    pub share: f64,
    /// 本机装了这个 Agent：安装痕迹命中，或本周期确有用量（后者兜住没有可靠
    /// 安装探针的 Agent）。只用于设置里的排序分组，不用于过滤——见 `detect`。
    pub detected: bool,
}

/// 周期内按模型聚合的 processed token 用量，按 tokens 降序排列。
/// 缺失或空白的模型名归入 "unknown"，不丢弃事件。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSummary {
    pub model: String,
    pub agent: String,
    pub tokens: i64,
    pub share: f64,
    /// Sum of output tokens divided by summed response time for timed samples
    /// only; includes waiting and is not a pure generation-speed measurement.
    pub response_tokens_per_second: Option<f64>,
    pub response_sample_count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_timing: Option<ModelRequestTiming>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRequestTiming {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_token_latency_ms: Option<TimingMetric>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_tokens_per_second: Option<TimingMetric>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_duration_ms: Option<TimingMetric>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimingMetric {
    pub value: Option<f64>,
    pub sample_count: i64,
}

impl TimingMetric {
    pub fn mean(total: f64, sample_count: i64) -> Self {
        Self {
            value: (sample_count > 0).then(|| total / sample_count as f64),
            sample_count,
        }
    }
}

/// 只读的历史报告：182 天窗口内每日、按 Agent、按模型的 processed token 聚合，
/// 只查询本地账本已有数据，绝不触发日志扫描。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageReport {
    pub generated_at: String,
    pub days: Vec<DayUsage>,
    pub first_event_ms: Option<i64>,
    pub last_event_ms: Option<i64>,
    pub total_tokens: i64,
    pub top_models: Vec<ModelSummary>,
    pub agents: Vec<AgentReportRow>,
    pub streak_days: i64,
    /// 182 天窗口内按项目（分组规则归并后）的走势，token 降序取前若干个。
    pub projects: Vec<ProjectReportRow>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectReportRow {
    pub path: String,
    pub label: String,
    pub tokens: i64,
    /// 26 个 7 天桶，最旧在前、以今日结尾，供 sparkline 使用。
    pub weekly: Vec<i64>,
    /// 近 7 天相对再前 7 天的变化率（百分比）；前一段为 0 时为 None。
    pub recent_delta_percent: Option<f64>,
    pub active_days: i64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DayUsage {
    pub date: String,
    pub tokens: i64,
    pub by_agent: BTreeMap<String, i64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentReportRow {
    pub id: String,
    pub tokens: i64,
    pub active_days: i64,
}

/// 只读会话明细：按 (adapter, session_id) 聚合 `usage_event`，只查询本地账本
/// 已有数据，绝不触发日志扫描。`remote_usage_event` 没有会话维度，不计入。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSessions {
    pub period: String,
    pub sessions: Vec<SessionSummary>,
    pub total_sessions: i64,
    pub truncated: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub agent: String,
    pub session_id: String,
    pub start_ms: i64,
    pub end_ms: i64,
    /// processed 总量：四项分量之和。
    pub tokens: i64,
    pub input_uncached: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub output: i64,
    /// 该会话内 token 最多的模型；会话内所有事件都没有模型名时为 None。
    pub model: Option<String>,
    /// 会话内出现过的全部模型，去重、按 token 降序。
    pub models: Vec<String>,
    /// 按 `pricing` 模块可计价部分求和的估算成本；会话内模型全部未定价时为 None。
    pub usd: Option<f64>,
    pub event_count: i64,
    /// 该会话内 token 最多的项目（按分组规则归并后的根路径）；
    /// 事件都没有归属或全部被隐藏时为 None。
    pub project: Option<String>,
    /// 项目根的目录名，供列表直接显示。
    pub project_label: Option<String>,
}

/// 只读项目明细：按分组规则归并后的项目聚合 `usage_event`，只查询本地账本
/// 已有数据，绝不触发日志扫描。归属不到的事件不并进任何项目：读不到目录的
/// 计入 `unattributed_tokens`，命中隐藏规则的计入 `hidden_tokens`，都如实
/// 单列，不塞进"其他"。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageProjects {
    pub period: String,
    pub projects: Vec<ProjectSummary>,
    pub total_projects: i64,
    pub truncated: bool,
    pub unattributed_tokens: i64,
    /// 本周期内有用量、但当前版本读不到项目归属的 Agent（如 Cursor 仪表盘用量）。
    pub unattributed_agents: Vec<String>,
    /// 命中隐藏规则（用户或内置）的用量。
    pub hidden_tokens: i64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSummary {
    /// 项目根目录（归一化后的完整路径；手动登记或 .git 归并的结果）。
    pub path: String,
    /// 目录名，用于列表主标题。
    pub label: String,
    pub tokens: i64,
    pub input_uncached: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub output: i64,
    /// 可计价部分的估算成本；项目内模型全部未定价时为 None。
    pub usd: Option<f64>,
    pub session_count: i64,
    pub event_count: i64,
    pub last_ms: i64,
    /// 该项目下用过的 Agent，按 token 降序。
    pub agents: Vec<String>,
    /// 该项目下 token 最多的模型。
    pub model: Option<String>,
    /// 是否命中手动登记的项目根。
    pub pinned: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceView {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub detail: String,
    /// 本地扫描的摘要句（"发现 … 本次更新 …"），`detail` 仍以它开头；
    /// 没有这句的来源为 None。前端据此显示简要说明，不解析 `detail`。
    pub scan_summary: Option<String>,
    pub quality: String,
    pub quality_label: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncView {
    pub enabled: bool,
    pub directory: Option<String>,
    pub device_id: String,
    pub device_label: String,
    pub last_export_ms: Option<i64>,
    pub last_error: Option<String>,
    pub devices: Vec<SyncDeviceView>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceView {
    pub id: String,
    pub label: String,
    pub exported_at_ms: i64,
    pub last_import_ms: i64,
    pub events: i64,
}

pub fn stable_hash(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::{TokenVector, UsageEvent};

    #[test]
    fn response_timing_requires_recorded_positive_bounds_and_preserves_identity() {
        let event = UsageEvent::new(
            "zcode",
            "request:one".into(),
            3_000,
            "session".into(),
            Some("model".into()),
            TokenVector {
                output: 20,
                ..Default::default()
            },
            "exact",
        );
        let timed = event.clone().with_response_timing(Some(1_000), Some(3_000));
        assert_eq!(timed.response_duration_ms, Some(2_000));
        assert_eq!(event.event_id, timed.event_id);
        assert!(event.same_measured_payload(&timed));
        assert_eq!(event.tokens, timed.tokens);
        for (start, end) in [
            (None, Some(3_000)),
            (Some(1_000), None),
            (Some(0), Some(3_000)),
            (Some(-1), Some(3_000)),
            (Some(3_000), Some(3_000)),
            (Some(3_000), Some(2_000)),
            (Some(i64::MAX), Some(i64::MIN)),
        ] {
            assert_eq!(
                event
                    .clone()
                    .with_response_timing(start, end)
                    .response_duration_ms,
                None
            );
        }
    }

    /// 事件与来源身份都落盘，哈希的文本形态（小写十六进制）不能变。
    #[test]
    fn stable_hash_is_lowercase_hex_sha256() {
        assert_eq!(
            super::stable_hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn binding_quota_window_matches_shortest_unless_non_balance_window_is_low() {
        let mk = |key: &str, remaining: f64, reset_expired: bool| super::AgentQuotaWindow {
            key: key.into(),
            label: key.into(),
            view: super::QuotaView {
                available: true,
                remaining_percent: remaining,
                resets_in_minutes: Some(60.0),
                age_minutes: Some(0.0),
                collected_at_ms: None,
                stale: false,
                reset_expired,
                source_label: "official".into(),
                quality: "official_live".into(),
            },
        };

        let normal = [mk("five_hour", 99.0, false), mk("seven_day", 50.0, false)];
        assert_eq!(
            super::binding_quota_window(&normal).map(|w| w.key.as_str()),
            Some("five_hour")
        );

        let weekly_low = [mk("five_hour", 90.0, false), mk("seven_day", 12.0, false)];
        assert_eq!(
            super::binding_quota_window(&weekly_low).map(|w| w.key.as_str()),
            Some("seven_day")
        );

        let tied_low = [mk("five_hour", 5.0, false), mk("seven_day", 5.0, false)];
        assert_eq!(
            super::binding_quota_window(&tied_low).map(|w| w.key.as_str()),
            Some("five_hour")
        );

        let balance_small = [mk("seven_day", 80.0, false), mk("balance_cny", 8.4, false)];
        assert_eq!(
            super::binding_quota_window(&balance_small).map(|w| w.key.as_str()),
            Some("seven_day")
        );

        let balance_only = [mk("balance_cny", 8.4, false)];
        assert_eq!(
            super::binding_quota_window(&balance_only).map(|w| w.key.as_str()),
            Some("balance_cny")
        );

        let expired = [mk("five_hour", 0.0, true)];
        assert!(super::binding_quota_window(&expired).is_none());

        // Antigravity 同为 5h 档位的两个独立模型池：取其中剩余更少的，不因字母序锁死在 100% 的 3p_5h；
        // 更长周期的 gemini_weekly 未告急时不跨周期抢占。
        let agy_gemini_used = [
            mk("3p_5h", 100.0, false),
            mk("gemini_5h", 98.0, false),
            mk("3p_weekly", 100.0, false),
            mk("gemini_weekly", 95.0, false),
        ];
        assert_eq!(
            super::binding_quota_window(&agy_gemini_used).map(|w| w.key.as_str()),
            Some("gemini_5h")
        );

        let agy_3p_used = [
            mk("3p_5h", 72.0, false),
            mk("gemini_5h", 98.0, false),
            mk("3p_weekly", 90.0, false),
            mk("gemini_weekly", 95.0, false),
        ];
        assert_eq!(
            super::binding_quota_window(&agy_3p_used).map(|w| w.key.as_str()),
            Some("3p_5h")
        );

        let agy_weekly_low = [
            mk("3p_5h", 100.0, false),
            mk("gemini_5h", 98.0, false),
            mk("gemini_weekly", 12.0, false),
        ];
        assert_eq!(
            super::binding_quota_window(&agy_weekly_low).map(|w| w.key.as_str()),
            Some("gemini_weekly")
        );
    }
}
