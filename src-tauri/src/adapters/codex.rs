use super::{
    discover_jsonl, non_empty, timestamp_str_ms, AgentAdapter, ParsedScan, ScanDiagnostics,
    SourceCandidate,
};
use crate::domain::{ParsedSource, QuotaSample, TokenVector, UsageEvent};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Take};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

pub struct CodexAdapter {
    roots: Vec<PathBuf>,
}

static CHECKPOINT: Mutex<Option<Checkpoint>> = Mutex::new(None);

struct Checkpoint {
    candidate: SourceCandidate,
    cutoff_ms: i64,
    reader: BufReader<Take<File>>,
    session_id: String,
    current_model: Option<String>,
    current_cwd: Option<String>,
    previous: Option<TokenVector>,
    in_fork_replay: bool,
    inherited_history_base: bool,
    per_request_records: bool,
    pending_events: Vec<PendingEvent>,
    quotas: Vec<QuotaSample>,
    diagnostics: ScanDiagnostics,
}

#[derive(Deserialize, Default)]
struct CodexRecord {
    timestamp: Option<String>,
    #[serde(rename = "type")]
    record_type: Option<String>,
    payload: Option<CodexPayload>,
}

#[derive(Deserialize, Default)]
struct CodexPayload {
    #[serde(rename = "type")]
    payload_type: Option<String>,
    id: Option<String>,
    forked_from_id: Option<String>,
    history_base: Option<serde_json::Value>,
    model: Option<String>,
    cwd: Option<String>,
    info: Option<TokenInfo>,
    rate_limits: Option<RateLimits>,
    /// `token_usage_record`：一次响应的 Responses API 用量，`response_id` 是它的身份。
    response_id: Option<String>,
    usage: Option<RawTokenUsage>,
}

/// 一条待落账的增量：同一轮里模型和工作目录都可能变，所以随事件一起暂存。
struct PendingEvent {
    fingerprint: String,
    timestamp: i64,
    model: Option<String>,
    tokens: TokenVector,
    cwd: Option<String>,
    request_input_tokens: Option<i64>,
}

#[derive(Deserialize, Default)]
struct TokenInfo {
    total_token_usage: Option<RawTokenUsage>,
    last_token_usage: Option<RawTokenUsage>,
    #[serde(default)]
    model_context_window: Option<i64>,
}

#[derive(Deserialize, Default)]
struct RawTokenUsage {
    #[serde(default)]
    input_tokens: i64,
    #[serde(default)]
    cached_input_tokens: i64,
    #[serde(default)]
    output_tokens: i64,
    #[serde(default)]
    reasoning_output_tokens: i64,
    /// Codex 自报的总量，用作口径自检的判据（见
    /// `TokenVector::disagrees_with_reported_total`）。本机 60011 条读数
    /// 恒等于 input + output——reasoning 与缓存读都已含在里面，不另加。
    #[serde(default)]
    total_tokens: i64,
}

impl RawTokenUsage {
    /// `codex exec` 一轮没拿到用量时，Codex 0.147 会写一条四个分量全 0、
    /// `total_tokens` 却等于 `model_context_window` 的读数（本机 2026-08-13
    /// 两个会话实拍：0/0/0/0/258400，上下文窗口正是 258400）。它不是用量，
    /// 是占位：没有任何分量可计，也不能当成口径不一致把整个来源标成
    /// 「不完整」——重新扫描只会再读到同一行，用户永远修不掉。
    ///
    /// 只认这一种签名。分量全 0 但 total 不等于窗口时仍按不一致报警：那
    /// 可能是字段改名让我们全读成了 0，正是自检要抓的情况。
    fn is_context_window_placeholder(&self, model_context_window: Option<i64>) -> bool {
        self.input_tokens == 0
            && self.cached_input_tokens == 0
            && self.output_tokens == 0
            && self.reasoning_output_tokens == 0
            && self.total_tokens > 0
            && model_context_window == Some(self.total_tokens)
    }

    fn to_token_vector(&self) -> TokenVector {
        let input = self.input_tokens.max(0);
        let cached = self.cached_input_tokens.max(0).min(input);
        TokenVector {
            input_uncached: input - cached,
            cache_read: cached,
            cache_write: 0,
            output: self.output_tokens.max(0),
            reasoning_output: self.reasoning_output_tokens.max(0),
        }
    }

    /// 校验分页继承会话首条快照里的 `last_token_usage`：必须非占位、各分量非负、
    /// 口径自检通过且分量不超过累计快照 `current`（等价于继承基线无负分量）。
    fn validated_inherited_last(
        &self,
        current: &TokenVector,
        context_window: Option<i64>,
    ) -> Option<TokenVector> {
        if self.is_context_window_placeholder(context_window) {
            return None;
        }
        if self.input_tokens < 0
            || self.cached_input_tokens < 0
            || self.cached_input_tokens > self.input_tokens
            || self.output_tokens < 0
            || self.reasoning_output_tokens < 0
        {
            return None;
        }
        let last = self.to_token_vector();
        if last.disagrees_with_reported_total(self.total_tokens) {
            return None;
        }
        if last.input_uncached > current.input_uncached
            || last.cache_read > current.cache_read
            || last.cache_write > current.cache_write
            || last.output > current.output
            || last.reasoning_output > current.reasoning_output
        {
            return None;
        }
        Some(last)
    }
}

fn has_history_base(value: Option<&serde_json::Value>) -> bool {
    match value {
        Some(serde_json::Value::Object(map)) => !map.is_empty(),
        Some(serde_json::Value::String(text)) => !text.trim().is_empty(),
        _ => false,
    }
}

#[derive(Deserialize, Default)]
struct RateLimits {
    primary: Option<RateWindow>,
    secondary: Option<RateWindow>,
}

#[derive(Deserialize, Default)]
struct RateWindow {
    used_percent: Option<f64>,
    resets_at: Option<i64>,
    window_minutes: Option<i64>,
}

impl CodexAdapter {
    pub fn detected() -> Self {
        let home = dirs::home_dir().unwrap_or_default();
        Self {
            roots: vec![
                home.join(".codex").join("sessions"),
                home.join(".codex").join("archived_sessions"),
            ],
        }
    }

    #[cfg(test)]
    pub(crate) fn with_roots(roots: Vec<PathBuf>) -> Self {
        Self { roots }
    }
}

impl AgentAdapter for CodexAdapter {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn discover(&self, cutoff_ms: i64) -> Vec<SourceCandidate> {
        discover_jsonl(&self.roots, self.id(), cutoff_ms)
    }

    fn parse(&self, candidate: &SourceCandidate, cutoff_ms: i64) -> Result<ParsedScan> {
        self.parse_slice(candidate, cutoff_ms, None)
            .map(|scan| scan.expect("unbounded scan completes"))
    }

    fn has_pending(&self, candidate: &SourceCandidate) -> bool {
        CHECKPOINT.lock().ok().is_some_and(|state| {
            state
                .as_ref()
                .is_some_and(|state| state.candidate.source_id == candidate.source_id)
        })
    }

    fn parse_until(
        &self,
        candidate: &SourceCandidate,
        cutoff_ms: i64,
        deadline: Instant,
    ) -> Result<Option<ParsedScan>> {
        self.parse_slice(candidate, cutoff_ms, Some(deadline))
    }
}

impl CodexAdapter {
    fn parse_slice(
        &self,
        candidate: &SourceCandidate,
        cutoff_ms: i64,
        deadline: Option<Instant>,
    ) -> Result<Option<ParsedScan>> {
        let local = Mutex::new(None);
        let checkpoint_store = if deadline.is_some() {
            &CHECKPOINT
        } else {
            &local
        };
        let mut checkpoint = checkpoint_store
            .lock()
            .map_err(|_| anyhow::anyhow!("Codex scan lock poisoned"))?;
        // Keep one interrupted source in memory. Growing append-only rollouts
        // finish their captured prefix before a later refresh reads new bytes.
        let resumed = checkpoint.take().filter(|state| {
            state.candidate.source_id == candidate.source_id
                && state.cutoff_ms <= cutoff_ms
                && (candidate.size > state.candidate.size
                    || (candidate.size == state.candidate.size
                        && candidate.mtime_ns == state.candidate.mtime_ns))
        });
        let Checkpoint {
            candidate,
            cutoff_ms,
            mut reader,
            mut session_id,
            mut current_model,
            mut current_cwd,
            mut previous,
            mut in_fork_replay,
            mut inherited_history_base,
            mut per_request_records,
            mut pending_events,
            mut quotas,
            mut diagnostics,
        } = match resumed {
            Some(state) => state,
            None => {
                let file = crate::local_file::open_file(&candidate.path)
                    .with_context(|| format!("failed to open {}", candidate.path.display()))?;
                Checkpoint {
                    candidate: candidate.clone(),
                    cutoff_ms,
                    reader: BufReader::with_capacity(256 * 1024, file.take(candidate.size)),
                    session_id: candidate
                        .path
                        .file_stem()
                        .and_then(|v| v.to_str())
                        .unwrap_or("unknown-session")
                        .to_owned(),
                    current_model: None,
                    current_cwd: None,
                    previous: None,
                    in_fork_replay: false,
                    inherited_history_base: false,
                    per_request_records: false,
                    pending_events: Vec::new(),
                    quotas: Vec::new(),
                    diagnostics: ScanDiagnostics::default(),
                }
            }
        };
        let track_skipped_lines = candidate.mtime_ns / 1_000_000 >= cutoff_ms;
        let mut line = String::new();
        loop {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                *checkpoint = Some(Checkpoint {
                    candidate,
                    cutoff_ms,
                    reader,
                    session_id,
                    current_model,
                    current_cwd,
                    previous,
                    in_fork_replay,
                    inherited_history_base,
                    per_request_records,
                    pending_events,
                    quotas,
                    diagnostics,
                });
                return Ok(None);
            }
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => {
                    if track_skipped_lines {
                        diagnostics.unreadable_lines += 1;
                    }
                    continue;
                }
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(record) = serde_json::from_str::<CodexRecord>(trimmed) else {
                // Active JSONL files can end in a partial line. The next full scan will ingest it.
                if track_skipped_lines {
                    diagnostics.malformed_lines += 1;
                }
                continue;
            };
            let record_type = record.record_type.as_deref().unwrap_or_default();
            let payload = record.payload.unwrap_or_default();

            match record_type {
                "session_meta" => {
                    if let Some(id) = payload.id {
                        session_id = id;
                    }
                    if non_empty(payload.forked_from_id).is_some() {
                        in_fork_replay = true;
                    }
                    if has_history_base(payload.history_base.as_ref()) {
                        inherited_history_base = true;
                    }
                    if let Some(model) = non_empty(payload.model) {
                        current_model = Some(model);
                    }
                    if let Some(cwd) = non_empty(payload.cwd) {
                        current_cwd = Some(cwd);
                    }
                }
                "turn_context" => {
                    in_fork_replay = false;
                    if let Some(model) = non_empty(payload.model) {
                        current_model = Some(model);
                    }
                    if let Some(cwd) = non_empty(payload.cwd) {
                        current_cwd = Some(cwd);
                    }
                }
                "event_msg" if payload.payload_type.as_deref() == Some("token_count") => {
                    // An event that carries its own model wins over the running
                    // turn_context; otherwise fall back to the tracked context so
                    // events before the first turn_context stay honestly unknown.
                    let event_model = non_empty(payload.model);
                    let occurred_at_ms = timestamp_str_ms(record.timestamp.as_deref());
                    let info = payload.info.unwrap_or_default();
                    let context_window = info.model_context_window;
                    let usage = info
                        .total_token_usage
                        .filter(|total| !total.is_context_window_placeholder(context_window));
                    if let (Some(timestamp), Some(total)) = (occurred_at_ms, usage) {
                        let current = total.to_token_vector();
                        // 口径自检对累计快照做，不对增量做：来源报的也是累计值。
                        if current.disagrees_with_reported_total(total.total_tokens) {
                            diagnostics.total_mismatches += 1;
                        }
                        // 分页继承会话（session_meta.history_base）不在本文件重放旧
                        // token_count，但首条 total_token_usage 已含继承基线。用校验通过的
                        // last_token_usage 作为首笔增量；last 不可信时（如压缩后
                        // recompute_token_usage 写入的上下文估算：分量全 0、total 为估算值）
                        // 整条视为基线，不入账。两种情况都把 previous 推进到累计快照 current。
                        let (delta, baseline_adjusted) =
                            if !in_fork_replay && previous.is_none() && inherited_history_base {
                                match info.last_token_usage.as_ref().and_then(|last| {
                                    last.validated_inherited_last(&current, context_window)
                                }) {
                                    Some(last) => {
                                        let adjusted = last != current;
                                        (last, adjusted)
                                    }
                                    None => (TokenVector::default(), false),
                                }
                            } else {
                                (current.positive_delta(previous.as_ref()), false)
                            };
                        // A missed group of requests cannot select one pricing tier.
                        let request_input_tokens =
                            info.last_token_usage.as_ref().and_then(|last| {
                                (last.input_tokens == delta.input_uncached + delta.cache_read
                                    && last.cached_input_tokens == delta.cache_read
                                    && last.output_tokens == delta.output
                                    && last.input_tokens >= 0)
                                    .then_some(last.input_tokens)
                            });
                        // Replayed counters still advance the baseline so the first
                        // live delta only counts the fork's own increment.
                        previous = Some(current.clone());
                        // 出现 token_usage_record 后由它逐次入账，累计快照只推进基线。
                        if !in_fork_replay
                            && !per_request_records
                            && delta.processed() > 0
                            && timestamp >= cutoff_ms
                        {
                            let fingerprint = if baseline_adjusted {
                                format!(
                                    "{timestamp}:{}:{}:{}:{}:{}:delta:{}:{}:{}:{}:{}",
                                    current.input_uncached,
                                    current.cache_read,
                                    current.cache_write,
                                    current.output,
                                    current.reasoning_output,
                                    delta.input_uncached,
                                    delta.cache_read,
                                    delta.cache_write,
                                    delta.output,
                                    delta.reasoning_output,
                                )
                            } else {
                                format!(
                                    "{timestamp}:{}:{}:{}:{}:{}",
                                    current.input_uncached,
                                    current.cache_read,
                                    current.cache_write,
                                    current.output,
                                    current.reasoning_output
                                )
                            };
                            let model = event_model.or_else(|| current_model.clone());
                            pending_events.push(PendingEvent {
                                fingerprint,
                                timestamp,
                                model,
                                tokens: delta,
                                cwd: current_cwd.clone(),
                                request_input_tokens,
                            });
                        }
                    }

                    if let (Some(timestamp), Some(rate_limits)) =
                        (occurred_at_ms, payload.rate_limits)
                    {
                        // Replayed rate limits are the parent's stale snapshots.
                        if !in_fork_replay && timestamp >= cutoff_ms {
                            quotas.extend(parse_quota_windows(
                                rate_limits,
                                timestamp,
                                "Codex 日志配额快照",
                            ));
                        }
                    }
                }
                // Codex 为每次带用量的响应写一条 token_usage_record（fork 子会话不继承
                // 父会话的记录）。远程压缩请求只写这条记录、不进 total_token_usage，
                // 因此出现记录后改按记录逐次入账，同一请求随后的 token_count 不再记账。
                "token_usage_record" if !in_fork_replay => {
                    if let Some(usage) = payload.usage {
                        per_request_records = true;
                        let tokens = usage.to_token_vector();
                        if tokens.disagrees_with_reported_total(usage.total_tokens) {
                            diagnostics.total_mismatches += 1;
                        }
                        let timestamp = timestamp_str_ms(record.timestamp.as_deref());
                        if let Some(timestamp) = timestamp
                            .filter(|timestamp| *timestamp >= cutoff_ms && tokens.processed() > 0)
                        {
                            let fingerprint = match non_empty(payload.response_id) {
                                Some(response_id) => format!("{timestamp}:response:{response_id}"),
                                None => format!(
                                    "{timestamp}:usage:{}:{}:{}:{}:{}",
                                    tokens.input_uncached,
                                    tokens.cache_read,
                                    tokens.cache_write,
                                    tokens.output,
                                    tokens.reasoning_output
                                ),
                            };
                            pending_events.push(PendingEvent {
                                fingerprint,
                                timestamp,
                                model: non_empty(payload.model).or_else(|| current_model.clone()),
                                tokens,
                                cwd: current_cwd.clone(),
                                request_input_tokens: (usage.input_tokens >= 0)
                                    .then_some(usage.input_tokens),
                            });
                        }
                    }
                }
                _ => {}
            }
        }

        let events = pending_events
            .into_iter()
            .map(|pending| {
                let event_key = format!("{session_id}:{}", pending.fingerprint);
                let mut event = UsageEvent::new(
                    self.id(),
                    event_key,
                    pending.timestamp,
                    session_id.clone(),
                    pending.model,
                    pending.tokens,
                    "cumulative_delta",
                )
                .with_project(pending.cwd);
                event.request_input_tokens = pending.request_input_tokens;
                event
            })
            .collect();

        Ok(Some(ParsedScan {
            source: ParsedSource {
                source_id: candidate.source_id.clone(),
                adapter_id: self.id(),
                locator: candidate.path.clone(),
                logical_key: session_id,
                size: candidate.size,
                mtime_ns: candidate.mtime_ns,
                events,
                quotas,
            },
            diagnostics,
        }))
    }
}

fn parse_quota_windows(rate_limits: RateLimits, timestamp: i64, source: &str) -> Vec<QuotaSample> {
    [
        ("primary", rate_limits.primary),
        ("secondary", rate_limits.secondary),
    ]
    .into_iter()
    .filter_map(|(slot, window)| {
        let window = window?;
        let used = window.used_percent?;
        Some(QuotaSample {
            adapter_id: "codex",
            // 槽位不等于窗口语义，按时长归类（见 domain::codex_window_key）。
            window_key: crate::domain::codex_window_key(window.window_minutes, slot),
            remaining_percent: (100.0 - used).clamp(0.0, 100.0),
            resets_at_ms: window.resets_at.map(|value| value * 1000),
            collected_at_ms: timestamp,
            source_label: source.to_owned(),
            quality: "official_snapshot",
        })
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn bounded_scan_resumes_and_pricing_requires_matching_request_evidence() {
        let path = std::env::temp_dir().join(format!("metrik-resume-{}.jsonl", std::process::id()));
        let mut file = File::create(&path).unwrap();
        writeln!(
            file,
            r#"{{"type":"session_meta","payload":{{"id":"resume"}}}}"#
        )
        .unwrap();
        for index in 1..=10_000 {
            writeln!(file).unwrap();
            let last = if index == 2 { 1 } else { 30 };
            writeln!(file, r#"{{"timestamp":"2026-09-05T00:00:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{},"total_tokens":{}}},"last_token_usage":{{"input_tokens":{last}}}}}}}}}"#, index * 30, index * 30).unwrap();
        }
        drop(file);
        let candidate = SourceCandidate {
            source_id: path.display().to_string(),
            path: path.clone(),
            size: path.metadata().unwrap().len(),
            mtime_ns: 1,
        };
        let adapter = CodexAdapter::with_roots(vec![]);
        let full = adapter.parse(&candidate, 0).unwrap();
        assert_eq!(full.source.events[0].request_input_tokens, Some(30));
        assert_eq!(full.source.events[1].request_input_tokens, None);
        assert!(adapter
            .parse_until(&candidate, 0, Instant::now())
            .unwrap()
            .is_none());
        assert!(adapter.has_pending(&candidate));
        let mut slices = 0;
        let resumed = loop {
            slices += 1;
            assert!(slices < 2000, "scan must make progress");
            if let Some(scan) = adapter
                .parse_until(
                    &candidate,
                    1,
                    Instant::now() + std::time::Duration::from_millis(1),
                )
                .unwrap()
            {
                break scan;
            }
        };
        assert!(slices > 1);
        assert_eq!(resumed.source.events.len(), full.source.events.len());
        for (a, b) in resumed.source.events.iter().zip(&full.source.events) {
            assert_eq!(a.event_id, b.event_id);
            assert_eq!(a.tokens, b.tokens);
        }
        assert!(!adapter.has_pending(&candidate));
        // An active rollout can grow between slices. Complete the captured
        // prefix, then let the next source revision ingest the append.
        assert!(adapter
            .parse_until(&candidate, 0, Instant::now())
            .unwrap()
            .is_none());
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(file, r#"{{"timestamp":"2026-09-05T00:00:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":300030,"total_tokens":300030}}}}}}}}"#).unwrap();
        drop(file);
        let grown = SourceCandidate {
            size: path.metadata().unwrap().len(),
            mtime_ns: 2,
            ..candidate.clone()
        };
        let prefix = adapter
            .parse_until(
                &grown,
                1,
                Instant::now() + std::time::Duration::from_secs(10),
            )
            .unwrap()
            .unwrap();
        assert_eq!(prefix.source.events.len(), 10_000);
        assert_eq!(prefix.source.size, candidate.size);
        let appended = adapter.parse(&grown, 1).unwrap();
        assert_eq!(appended.source.events.len(), 10_001);
        assert_eq!(
            appended.source.events.last().unwrap().tokens.processed(),
            30
        );
        assert!(adapter
            .parse_until(&grown, 1, Instant::now())
            .unwrap()
            .is_none());
        std::fs::write(&path, "\n").unwrap();
        let truncated = SourceCandidate {
            size: 1,
            mtime_ns: 3,
            ..grown
        };
        let scan = adapter
            .parse_until(
                &truncated,
                1,
                Instant::now() + std::time::Duration::from_secs(10),
            )
            .unwrap()
            .unwrap();
        assert!(scan.source.events.is_empty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn cumulative_snapshots_become_positive_deltas_without_double_counting() {
        let temp = std::env::temp_dir().join(format!("metrik-codex-{}.jsonl", std::process::id()));
        let mut file = File::create(&temp).unwrap();
        writeln!(
            file,
            r#"{{"type":"session_meta","payload":{{"id":"session-a"}}}}"#
        )
        .unwrap();
        for (index, total) in [100, 140, 140, 190].iter().enumerate() {
            writeln!(
                file,
                r#"{{"timestamp":"2026-07-12T0{index}:00:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{total},"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0}}}}}}}}"#
            )
            .unwrap();
        }
        drop(file);
        let metadata = temp.metadata().unwrap();
        let candidate = SourceCandidate {
            source_id: "source".into(),
            path: temp.clone(),
            size: metadata.len(),
            mtime_ns: 1,
        };
        let parsed = CodexAdapter::with_roots(vec![])
            .parse(&candidate, i64::MIN)
            .unwrap();
        let deltas: Vec<i64> = parsed
            .source
            .events
            .iter()
            .map(|event| event.tokens.processed())
            .collect();
        assert_eq!(deltas, vec![100, 40, 50]);
        assert_eq!(deltas.iter().sum::<i64>(), 190);
        std::fs::remove_file(temp).ok();
    }

    /// 口径自检：来源自报总量与我们拆出的分量一致时不该报警，不一致时必须
    /// 记下来并把该来源标为数据不完整。不一致意味着我们对字段语义的理解错了
    /// （reasoning 是否含在 output、缓存是否含在输入……），这类错不会崩溃、
    /// 只会显示一个看着合理的错数字。
    #[test]
    fn a_reported_total_that_contradicts_our_components_is_flagged() {
        let write_log = |name: &str, line: &str| {
            let temp = std::env::temp_dir()
                .join(format!("metrik-codex-{name}-{}.jsonl", std::process::id()));
            let mut file = File::create(&temp).unwrap();
            writeln!(
                file,
                r#"{{"type":"session_meta","payload":{{"id":"session-a"}}}}"#
            )
            .unwrap();
            writeln!(file, "{line}").unwrap();
            drop(file);
            let metadata = temp.metadata().unwrap();
            let candidate = SourceCandidate {
                source_id: "source".into(),
                path: temp.clone(),
                size: metadata.len(),
                mtime_ns: 1,
            };
            let parsed = CodexAdapter::with_roots(vec![])
                .parse(&candidate, i64::MIN)
                .unwrap();
            std::fs::remove_file(temp).ok();
            parsed
        };

        // 真机口径：total = input + output，reasoning 与缓存读都已含在里面。
        let agreeing = write_log(
            "agree",
            r#"{"timestamp":"2026-07-12T01:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":30,"output_tokens":20,"reasoning_output_tokens":8,"total_tokens":120}}}}"#,
        );
        assert_eq!(agreeing.diagnostics.total_mismatches, 0);
        assert!(!agreeing.diagnostics.is_partial());
        assert_eq!(agreeing.source.events[0].tokens.processed(), 120);

        // 假设来源某天改成"reasoning 另计"：total 变 128 而我们仍按 120 拆。
        // 数字看着依旧合理，只有和自报总量一比才露馅。
        let disagreeing = write_log(
            "disagree",
            r#"{"timestamp":"2026-07-12T01:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":30,"output_tokens":20,"reasoning_output_tokens":8,"total_tokens":128}}}}"#,
        );
        assert_eq!(disagreeing.diagnostics.total_mismatches, 1);
        assert!(disagreeing.diagnostics.is_partial());
    }

    #[test]
    fn context_window_placeholder_is_neither_usage_nor_a_mismatch() {
        let parse = |name: &str, body: &str| {
            let temp = std::env::temp_dir().join(format!(
                "metrik-codex-placeholder-{name}-{}.jsonl",
                std::process::id()
            ));
            std::fs::write(&temp, body).unwrap();
            let metadata = temp.metadata().unwrap();
            let candidate = SourceCandidate {
                source_id: "source".into(),
                path: temp.clone(),
                size: metadata.len(),
                mtime_ns: 1,
            };
            let parsed = CodexAdapter::with_roots(vec![])
                .parse(&candidate, i64::MIN)
                .unwrap();
            std::fs::remove_file(temp).ok();
            parsed
        };

        // 本机实拍（codex exec，Codex 0.147）：分量全 0、total 等于上下文窗口。
        // 后面跟一条正常读数，确认占位不影响真实用量的入账，也不改基线。
        let placeholder = parse(
            "skip",
            concat!(
                r#"{"timestamp":"2026-08-13T14:32:27.986Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":0,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0,"total_tokens":258400},"last_token_usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0,"total_tokens":258400},"model_context_window":258400},"rate_limits":{"primary":{"used_percent":12.0}}}}"#,
                "\n",
                r#"{"timestamp":"2026-08-13T14:33:00.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":30,"output_tokens":20,"reasoning_output_tokens":8,"total_tokens":120},"model_context_window":258400}}}"#,
                "\n",
            ),
        );
        assert_eq!(placeholder.diagnostics.total_mismatches, 0);
        assert!(!placeholder.diagnostics.is_partial());
        assert_eq!(placeholder.source.events.len(), 1);
        assert_eq!(placeholder.source.events[0].tokens.processed(), 120);
        // 占位行上的配额快照仍然要收：那是官方额度，与用量无关。
        assert_eq!(placeholder.source.quotas.len(), 1);

        // 分量全 0 但 total 不等于窗口：不是已知占位，仍按口径不一致报警——
        // 这可能是字段改名让我们全读成了 0。
        let renamed = parse(
            "warn",
            r#"{"timestamp":"2026-08-13T14:32:27.986Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0,"total_tokens":5000},"model_context_window":258400}}}"#,
        );
        assert_eq!(renamed.diagnostics.total_mismatches, 1);
        assert!(renamed.diagnostics.is_partial());
    }

    #[test]
    fn events_carry_the_working_directory_in_effect_when_they_happened() {
        let temp =
            std::env::temp_dir().join(format!("metrik-codex-cwd-{}.jsonl", std::process::id()));
        let mut file = File::create(&temp).unwrap();
        writeln!(
            file,
            r#"{{"type":"session_meta","payload":{{"id":"session-a","cwd":"D:\\work\\usage"}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"timestamp":"2026-07-12T01:00:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":100,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0}}}}}}}}"#
        )
        .unwrap();
        // 中途换目录：之后的事件跟着 turn_context 走。
        writeln!(
            file,
            r#"{{"timestamp":"2026-07-12T02:00:00Z","type":"turn_context","payload":{{"cwd":"E:/other"}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"timestamp":"2026-07-12T03:00:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":180,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0}}}}}}}}"#
        )
        .unwrap();
        drop(file);
        let metadata = temp.metadata().unwrap();
        let candidate = SourceCandidate {
            source_id: "source".into(),
            path: temp.clone(),
            size: metadata.len(),
            mtime_ns: 1,
        };

        let parsed = CodexAdapter::with_roots(vec![])
            .parse(&candidate, i64::MIN)
            .unwrap();

        let projects: Vec<Option<&str>> = parsed
            .source
            .events
            .iter()
            .map(|event| event.project_path.as_deref())
            .collect();
        assert_eq!(projects, vec![Some("D:/work/usage"), Some("E:/other")]);
        std::fs::remove_file(temp).ok();
    }

    #[test]
    fn malformed_and_unreadable_lines_downgrade_scan_without_losing_valid_events() {
        let temp = std::env::temp_dir().join(format!(
            "metrik-codex-diagnostics-{}.jsonl",
            std::process::id()
        ));
        let valid = br#"{"type":"session_meta","payload":{"id":"session-a"}}
{"timestamp":"2026-07-12T01:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0}}}}
"#;
        let mut file = File::create(&temp).unwrap();
        file.write_all(valid).unwrap();
        file.write_all(b"not-json\n").unwrap();
        file.write_all(&[0xff, b'\n']).unwrap();
        drop(file);

        let metadata = temp.metadata().unwrap();
        let candidate = SourceCandidate {
            source_id: "source".into(),
            path: temp.clone(),
            size: metadata.len(),
            mtime_ns: 1,
        };
        let scan = CodexAdapter::with_roots(vec![])
            .parse(&candidate, i64::MIN)
            .unwrap();

        assert_eq!(scan.source.events.len(), 1);
        assert_eq!(scan.source.events[0].tokens.processed(), 100);
        assert_eq!(scan.diagnostics.malformed_lines, 1);
        assert_eq!(scan.diagnostics.unreadable_lines, 1);
        assert!(scan.diagnostics.is_partial());
        std::fs::remove_file(temp).ok();
    }

    #[test]
    fn fork_replay_token_counts_are_skipped_until_first_turn_context() {
        let temp = std::env::temp_dir().join(format!(
            "metrik-codex-fork-replay-{}.jsonl",
            std::process::id()
        ));
        let mut file = File::create(&temp).unwrap();
        // Fork file: session_meta carries forked_from_id, then the parent's
        // history is replayed (cumulative counters already ledgered under the
        // parent session) before the first live turn_context.
        writeln!(
            file,
            r#"{{"type":"session_meta","payload":{{"id":"fork-a","forked_from_id":"parent-a"}}}}"#
        )
        .unwrap();
        for (index, total) in [100_000, 250_000, 398_000].iter().enumerate() {
            writeln!(
                file,
                r#"{{"timestamp":"2026-07-12T00:00:0{index}Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{total},"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0}}}},"rate_limits":{{"primary":{{"used_percent":50.0}}}}}}}}"#
            )
            .unwrap();
        }
        writeln!(
            file,
            r#"{{"type":"turn_context","payload":{{"model":"gpt-5.6-sol"}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"timestamp":"2026-07-12T01:00:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":410000,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0}}}}}}}}"#
        )
        .unwrap();
        drop(file);

        let metadata = temp.metadata().unwrap();
        let candidate = SourceCandidate {
            source_id: "source".into(),
            path: temp.clone(),
            size: metadata.len(),
            mtime_ns: 1,
        };
        let parsed = CodexAdapter::with_roots(vec![])
            .parse(&candidate, i64::MIN)
            .unwrap();

        // Only the live increment past the replayed baseline is counted,
        // attributed to the live turn's model; replayed quotas are dropped.
        assert_eq!(parsed.source.events.len(), 1);
        assert_eq!(parsed.source.events[0].tokens.processed(), 12_000);
        assert_eq!(
            parsed.source.events[0].model.as_deref(),
            Some("gpt-5.6-sol")
        );
        assert!(parsed.source.quotas.is_empty());
        std::fs::remove_file(temp).ok();
    }

    #[test]
    fn token_count_model_tracks_turn_context_and_prefers_its_own_model() {
        let temp = std::env::temp_dir().join(format!(
            "metrik-codex-model-context-{}.jsonl",
            std::process::id()
        ));
        let mut file = File::create(&temp).unwrap();
        // Before any turn_context: model stays honestly unknown.
        writeln!(
            file,
            r#"{{"type":"session_meta","payload":{{"id":"session-a"}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"timestamp":"2026-07-12T00:00:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":100,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0}}}}}}}}"#
        )
        .unwrap();
        // turn_context sets the running model context.
        writeln!(
            file,
            r#"{{"type":"turn_context","payload":{{"model":"gpt-5.5"}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"timestamp":"2026-07-12T01:00:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":140,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0}}}}}}}}"#
        )
        .unwrap();
        // Event carrying its own model wins over the tracked context.
        writeln!(
            file,
            r#"{{"timestamp":"2026-07-12T02:00:00Z","type":"event_msg","payload":{{"type":"token_count","model":"gpt-5.5-override","info":{{"total_token_usage":{{"input_tokens":190,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0}}}}}}}}"#
        )
        .unwrap();
        // A second turn_context switches the model for subsequent events.
        writeln!(
            file,
            r#"{{"type":"turn_context","payload":{{"model":"gpt-6"}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"timestamp":"2026-07-12T03:00:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":240,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0}}}}}}}}"#
        )
        .unwrap();
        drop(file);

        let metadata = temp.metadata().unwrap();
        let candidate = SourceCandidate {
            source_id: "source".into(),
            path: temp.clone(),
            size: metadata.len(),
            mtime_ns: 1,
        };
        let parsed = CodexAdapter::with_roots(vec![])
            .parse(&candidate, i64::MIN)
            .unwrap();

        let models: Vec<Option<String>> = parsed
            .source
            .events
            .iter()
            .map(|event| event.model.clone())
            .collect();
        assert_eq!(
            models,
            vec![
                None,
                Some("gpt-5.5".to_string()),
                Some("gpt-5.5-override".to_string()),
                Some("gpt-6".to_string()),
            ]
        );
        std::fs::remove_file(temp).ok();
    }

    #[test]
    fn paginated_history_base_excludes_inherited_total_from_first_snapshot() {
        let temp = std::env::temp_dir().join(format!(
            "metrik-codex-paginated-single-{}.jsonl",
            std::process::id()
        ));
        let body = concat!(
            r#"{"timestamp":"2026-11-30T02:00:00Z","type":"session_meta","payload":{"id":"00000000-0000-4000-8000-000000000001","history_mode":"paginated","history_base":{"thread_id":"00000000-0000-4000-8000-000000000002","end_ordinal_exclusive":100,"end_byte_offset":1000}}}"#,
            "\n",
            r#"{"timestamp":"2026-11-30T02:00:01Z","type":"turn_context","payload":{"model":"gpt-6.2-sol"}}"#,
            "\n",
            r#"{"timestamp":"2026-11-30T02:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000100,"cached_input_tokens":950080,"output_tokens":10,"total_tokens":1000110},"last_token_usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"total_tokens":110}}}}"#,
            "\n",
            // 紧随一条重复累计快照，不应二次记账。
            r#"{"timestamp":"2026-11-30T02:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000100,"cached_input_tokens":950080,"output_tokens":10,"total_tokens":1000110},"last_token_usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"total_tokens":110}}}}"#,
            "\n",
            r#"{"timestamp":"2026-11-30T02:00:03Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000220,"cached_input_tokens":950176,"output_tokens":15,"total_tokens":1000235},"last_token_usage":{"input_tokens":120,"cached_input_tokens":96,"output_tokens":5,"total_tokens":125}}}}"#,
            "\n",
        );
        std::fs::write(&temp, body).unwrap();
        let candidate = SourceCandidate {
            source_id: "paginated-single".into(),
            path: temp.clone(),
            size: temp.metadata().unwrap().len(),
            mtime_ns: 1,
        };

        let parsed = CodexAdapter::with_roots(vec![])
            .parse(&candidate, i64::MIN)
            .unwrap();

        assert_eq!(parsed.diagnostics.total_mismatches, 0);
        assert!(!parsed.diagnostics.is_partial());
        assert_eq!(parsed.source.events.len(), 2);
        assert_eq!(
            parsed.source.events[0].tokens,
            TokenVector {
                input_uncached: 20,
                cache_read: 80,
                cache_write: 0,
                output: 10,
                reasoning_output: 0,
            }
        );
        assert_eq!(parsed.source.events[0].tokens.processed(), 110);
        assert_eq!(parsed.source.events[0].request_input_tokens, Some(100));
        assert_eq!(
            parsed.source.events[1].tokens,
            TokenVector {
                input_uncached: 24,
                cache_read: 96,
                cache_write: 0,
                output: 5,
                reasoning_output: 0,
            }
        );
        assert_eq!(parsed.source.events[1].tokens.processed(), 125);
        assert_eq!(parsed.source.events[1].request_input_tokens, Some(120));
        assert_eq!(
            parsed
                .source
                .events
                .iter()
                .map(|event| event.tokens.processed())
                .sum::<i64>(),
            235
        );
        std::fs::remove_file(temp).ok();
    }

    #[test]
    fn multiple_paginated_rollouts_with_token_usage_records_sum_without_base_or_duplication() {
        let files = [
            (
                "file1",
                concat!(
                    r#"{"timestamp":"2026-11-30T02:00:10Z","type":"session_meta","payload":{"id":"00000000-0000-4000-8000-000000000001","history_mode":"paginated","history_base":{"thread_id":"00000000-0000-4000-8000-000000000011","end_ordinal_exclusive":100,"end_byte_offset":1000}}}"#,
                    "\n",
                    r#"{"timestamp":"2026-11-30T02:00:11Z","type":"turn_context","payload":{"model":"gpt-6.2-sol"}}"#,
                    "\n",
                    r#"{"timestamp":"2026-11-30T02:00:12Z","type":"token_usage_record","payload":{"thread_id":"00000000-0000-4000-8000-000000000001","turn_id":"00000000-0000-4000-8000-000000000021","session_id":"00000000-0000-4000-8000-000000000001","root_turn_id":"00000000-0000-4000-8000-000000000021","response_id":"resp_synthetic_1","usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"reasoning_output_tokens":0,"total_tokens":110},"turn_token_usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"reasoning_output_tokens":0,"total_tokens":110},"thread_token_usage":{"input_tokens":1000090,"cached_input_tokens":950080,"output_tokens":20,"reasoning_output_tokens":0,"total_tokens":1000110}}}"#,
                    "\n",
                    r#"{"timestamp":"2026-11-30T02:00:13Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000090,"cached_input_tokens":950080,"output_tokens":20,"reasoning_output_tokens":0,"total_tokens":1000110},"last_token_usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"reasoning_output_tokens":0,"total_tokens":110}}}}"#,
                    "\n",
                ),
                110,
            ),
            (
                "file2",
                concat!(
                    r#"{"timestamp":"2026-11-30T02:00:20Z","type":"session_meta","payload":{"id":"00000000-0000-4000-8000-000000000002","history_mode":"paginated","history_base":{"thread_id":"00000000-0000-4000-8000-000000000012","end_ordinal_exclusive":100,"end_byte_offset":1000}}}"#,
                    "\n",
                    r#"{"timestamp":"2026-11-30T02:00:21Z","type":"turn_context","payload":{"model":"gpt-6.2-sol"}}"#,
                    "\n",
                    r#"{"timestamp":"2026-11-30T02:00:22Z","type":"token_usage_record","payload":{"thread_id":"00000000-0000-4000-8000-000000000002","turn_id":"00000000-0000-4000-8000-000000000022","session_id":"00000000-0000-4000-8000-000000000002","root_turn_id":"00000000-0000-4000-8000-000000000022","response_id":"resp_synthetic_2","usage":{"input_tokens":120,"cached_input_tokens":96,"output_tokens":5,"reasoning_output_tokens":0,"total_tokens":125},"turn_token_usage":{"input_tokens":120,"cached_input_tokens":96,"output_tokens":5,"reasoning_output_tokens":0,"total_tokens":125},"thread_token_usage":{"input_tokens":1000110,"cached_input_tokens":950096,"output_tokens":15,"reasoning_output_tokens":0,"total_tokens":1000125}}}"#,
                    "\n",
                    r#"{"timestamp":"2026-11-30T02:00:23Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000110,"cached_input_tokens":950096,"output_tokens":15,"reasoning_output_tokens":0,"total_tokens":1000125},"last_token_usage":{"input_tokens":120,"cached_input_tokens":96,"output_tokens":5,"reasoning_output_tokens":0,"total_tokens":125}}}}"#,
                    "\n",
                ),
                125,
            ),
        ];

        let adapter = CodexAdapter::with_roots(vec![]);
        let mut total_tokens = 0;
        for (name, body, expected) in files {
            let temp = std::env::temp_dir().join(format!(
                "metrik-codex-paginated-{name}-{}.jsonl",
                std::process::id()
            ));
            std::fs::write(&temp, body).unwrap();
            let candidate = SourceCandidate {
                source_id: format!("paginated-{name}"),
                path: temp.clone(),
                size: temp.metadata().unwrap().len(),
                mtime_ns: 1,
            };
            let parsed = adapter.parse(&candidate, i64::MIN).unwrap();
            assert_eq!(parsed.source.events.len(), 1);
            assert_eq!(parsed.source.events[0].tokens.processed(), expected);
            total_tokens += parsed.source.events[0].tokens.processed();
            std::fs::remove_file(temp).ok();
        }
        assert_eq!(total_tokens, 235);
    }

    #[test]
    fn fresh_session_and_zero_last_paginated_baseline_keep_exact_deltas() {
        let parse = |name: &str, body: &str| {
            let temp = std::env::temp_dir().join(format!(
                "metrik-codex-paginated-edge-{name}-{}.jsonl",
                std::process::id()
            ));
            std::fs::write(&temp, body).unwrap();
            let candidate = SourceCandidate {
                source_id: format!("edge-{name}"),
                path: temp.clone(),
                size: temp.metadata().unwrap().len(),
                mtime_ns: 1,
            };
            let parsed = CodexAdapter::with_roots(vec![])
                .parse(&candidate, i64::MIN)
                .unwrap();
            std::fs::remove_file(temp).ok();
            parsed
        };

        // 首条 total == last 的新会话：不受影响，也不附加 delta 后缀。
        let fresh = parse(
            "fresh",
            concat!(
                r#"{"timestamp":"2026-11-30T02:00:00Z","type":"session_meta","payload":{"id":"fresh-1","history_mode":"paginated"}}"#,
                "\n",
                r#"{"timestamp":"2026-11-30T02:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"total_tokens":110},"last_token_usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"total_tokens":110}}}}"#,
                "\n",
            ),
        );
        assert_eq!(fresh.source.events.len(), 1);
        assert_eq!(fresh.source.events[0].tokens.processed(), 110);
        assert!(!fresh.source.events[0].event_key.contains(":delta:"));

        // 带 history_base 但首条快照 last 为全 0（只同步了继承基线）：不落空账，
        // 只推进基线，第二条精准记差值。
        let zero_first = parse(
            "zero-first",
            concat!(
                r#"{"timestamp":"2026-11-30T02:00:00Z","type":"session_meta","payload":{"id":"zero-1","history_mode":"paginated","history_base":{"thread_id":"prev-1","end_ordinal_exclusive":50}}}"#,
                "\n",
                r#"{"timestamp":"2026-11-30T02:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":500000,"cached_input_tokens":450000,"output_tokens":100,"total_tokens":500100},"last_token_usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"total_tokens":0}}}}"#,
                "\n",
                r#"{"timestamp":"2026-11-30T02:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":500120,"cached_input_tokens":450096,"output_tokens":105,"total_tokens":500225},"last_token_usage":{"input_tokens":120,"cached_input_tokens":96,"output_tokens":5,"total_tokens":125}}}}"#,
                "\n",
            ),
        );
        assert_eq!(zero_first.source.events.len(), 1);
        assert_eq!(zero_first.source.events[0].tokens.processed(), 125);

        // 同时带 forked_from_id 与 history_base 且 turn_context 前无回放：仍扣除继承基线。
        let fork_paginated = parse(
            "fork-paginated",
            concat!(
                r#"{"timestamp":"2026-11-30T02:00:00Z","type":"session_meta","payload":{"id":"fork-p","forked_from_id":"parent-p","history_mode":"paginated","history_base":{"thread_id":"parent-p","end_ordinal_exclusive":50}}}"#,
                "\n",
                r#"{"timestamp":"2026-11-30T02:00:01Z","type":"turn_context","payload":{"model":"gpt-6.2-sol"}}"#,
                "\n",
                r#"{"timestamp":"2026-11-30T02:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000100,"cached_input_tokens":950080,"output_tokens":10,"total_tokens":1000110},"last_token_usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"total_tokens":110}}}}"#,
                "\n",
            ),
        );
        assert_eq!(fork_paginated.source.events.len(), 1);
        assert_eq!(fork_paginated.source.events[0].tokens.processed(), 110);
    }

    /// #323 复现：分页继承后紧接远程压缩。压缩请求只写 token_usage_record，随后的
    /// token_count 沿用父会话累计值，last 是 recompute_token_usage 的上下文估算。
    fn inherited_compaction_rollout(with_records: bool) -> String {
        let meta = r#"{"timestamp":"2026-12-01T11:53:20Z","type":"session_meta","payload":{"id":"child-1","history_mode":"paginated","history_base":{"thread_id":"parent-1","end_ordinal_exclusive":900,"end_byte_offset":123456}}}"#;
        let turn = r#"{"timestamp":"2026-12-01T11:53:21Z","type":"turn_context","payload":{"model":"gpt-6.2-sol"}}"#;
        let record = |ts: &str, id: &str, input: i64, cached: i64, output: i64| {
            format!(
                r#"{{"timestamp":"{ts}","type":"token_usage_record","payload":{{"thread_id":"child-1","turn_id":"t","session_id":"child-1","root_turn_id":"t","response_id":"{id}","model":"gpt-6.2-sol","usage":{{"input_tokens":{input},"cached_input_tokens":{cached},"output_tokens":{output},"reasoning_output_tokens":0,"total_tokens":{}}},"turn_token_usage":{{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0,"total_tokens":0}},"thread_token_usage":{{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0,"total_tokens":0}}}}}}"#,
                input + output
            )
        };
        let count = |ts: &str, input: i64, cached: i64, output: i64, last: &str| {
            format!(
                r#"{{"timestamp":"{ts}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{input},"cached_input_tokens":{cached},"output_tokens":{output},"reasoning_output_tokens":1000000,"total_tokens":{}}},"last_token_usage":{last},"model_context_window":258400}}}}}}"#,
                input + output
            )
        };
        // 父会话继承边界处的累计值：4,260,000,000 + 10,290,162 = 4,270,290,162。
        let (input, cached, output) = (4_260_000_000_i64, 4_200_000_000_i64, 10_290_162_i64);
        let estimate = r#"{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0,"total_tokens":52630}"#;
        let last = |i: i64, c: i64, o: i64| {
            format!(
                r#"{{"input_tokens":{i},"cached_input_tokens":{c},"output_tokens":{o},"reasoning_output_tokens":0,"total_tokens":{}}}"#,
                i + o
            )
        };
        let mut lines = vec![meta.to_owned(), turn.to_owned()];
        if with_records {
            lines.push(record(
                "2026-12-01T11:53:29.122Z",
                "resp_compact",
                450_000,
                400_000,
                3_287,
            ));
        }
        lines.push(count(
            "2026-12-01T11:53:29.411Z",
            input,
            cached,
            output,
            estimate,
        ));
        if with_records {
            lines.push(record(
                "2026-12-01T11:54:00Z",
                "resp_2",
                45_000,
                40_000,
                991,
            ));
        }
        lines.push(count(
            "2026-12-01T11:54:00.100Z",
            input + 45_000,
            cached + 40_000,
            output + 991,
            &last(45_000, 40_000, 991),
        ));
        if with_records {
            lines.push(record(
                "2026-12-01T11:55:00Z",
                "resp_3",
                47_000,
                44_000,
                528,
            ));
        }
        lines.push(count(
            "2026-12-01T11:55:00.100Z",
            input + 92_000,
            cached + 84_000,
            output + 1_519,
            &last(47_000, 44_000, 528),
        ));
        lines.join("\n") + "\n"
    }

    fn parse_body(name: &str, body: &str) -> ParsedScan {
        let temp =
            std::env::temp_dir().join(format!("metrik-codex-{name}-{}.jsonl", std::process::id()));
        std::fs::write(&temp, body).unwrap();
        let candidate = SourceCandidate {
            source_id: name.into(),
            path: temp.clone(),
            size: temp.metadata().unwrap().len(),
            mtime_ns: 1,
        };
        let parsed = CodexAdapter::with_roots(vec![])
            .parse(&candidate, i64::MIN)
            .unwrap();
        std::fs::remove_file(temp).ok();
        parsed
    }

    #[test]
    fn inherited_compaction_counts_each_native_request_once() {
        let parsed = parse_body("inherited-compaction", &inherited_compaction_rollout(true));
        let processed: Vec<i64> = parsed
            .source
            .events
            .iter()
            .map(|event| event.tokens.processed())
            .collect();
        assert_eq!(processed, vec![453_287, 45_991, 47_528]);
        assert_eq!(processed.iter().sum::<i64>(), 546_806);
        assert_eq!(parsed.source.events[0].request_input_tokens, Some(450_000));
        assert!(parsed.source.events[0]
            .event_key
            .ends_with(":response:resp_compact"));
        assert_eq!(
            parsed.source.events[1].model.as_deref(),
            Some("gpt-6.2-sol")
        );
        assert!(!parsed.diagnostics.is_partial());
    }

    #[test]
    fn inherited_snapshot_with_untrusted_last_is_only_a_baseline() {
        // 没有 token_usage_record 的同形会话：压缩请求无从得知，但继承累计值绝不入账。
        let parsed = parse_body("inherited-estimate", &inherited_compaction_rollout(false));
        let processed: Vec<i64> = parsed
            .source
            .events
            .iter()
            .map(|event| event.tokens.processed())
            .collect();
        assert_eq!(processed, vec![45_991, 47_528]);
    }

    #[test]
    fn records_take_over_from_cumulative_snapshots_mid_rollout() {
        // 旧版 Codex 写的前半段只有 token_count，升级后续写的后半段带 token_usage_record。
        let body = concat!(
            r#"{"timestamp":"2026-11-30T02:00:00Z","type":"session_meta","payload":{"id":"upgrade-1"}}"#,
            "\n",
            r#"{"timestamp":"2026-11-30T02:00:01Z","type":"turn_context","payload":{"model":"gpt-6.1-sol"}}"#,
            "\n",
            r#"{"timestamp":"2026-11-30T02:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"total_tokens":110},"last_token_usage":{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"total_tokens":110}}}}"#,
            "\n",
            r#"{"timestamp":"2026-11-30T02:00:03Z","type":"token_usage_record","payload":{"response_id":"resp_a","usage":{"input_tokens":120,"cached_input_tokens":96,"output_tokens":5,"reasoning_output_tokens":0,"total_tokens":125}}}"#,
            "\n",
            r#"{"timestamp":"2026-11-30T02:00:03.100Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":220,"cached_input_tokens":176,"output_tokens":15,"total_tokens":235},"last_token_usage":{"input_tokens":120,"cached_input_tokens":96,"output_tokens":5,"total_tokens":125}}}}"#,
            "\n",
            // 同一请求在快照前后都不会被二次记账；没有记录的快照增量也不再入账。
            r#"{"timestamp":"2026-11-30T02:00:04Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":220,"cached_input_tokens":176,"output_tokens":15,"total_tokens":235},"last_token_usage":{"input_tokens":120,"cached_input_tokens":96,"output_tokens":5,"total_tokens":125}}}}"#,
            "\n",
        );
        let parsed = parse_body("records-upgrade", body);
        let processed: Vec<i64> = parsed
            .source
            .events
            .iter()
            .map(|event| event.tokens.processed())
            .collect();
        assert_eq!(processed, vec![110, 125]);
        assert_eq!(
            parsed.source.events[1].model.as_deref(),
            Some("gpt-6.1-sol")
        );
    }

    #[test]
    fn paginated_history_base_survives_checkpoint_resume_and_replaces_legacy_ledger_idempotently() {
        let temp = std::env::temp_dir().join(format!(
            "metrik-codex-paginated-rescan-{}.jsonl",
            std::process::id()
        ));
        let mut file = File::create(&temp).unwrap();
        writeln!(
            file,
            r#"{{"timestamp":"2026-11-30T02:00:00Z","type":"session_meta","payload":{{"id":"paginated-rescan","history_mode":"paginated","history_base":{{"thread_id":"parent-1","end_ordinal_exclusive":100,"end_byte_offset":1000}}}}}}"#
        )
        .unwrap();
        // 塞入空行，让 parse_until 在读完 session_meta 后挂起并验证 Checkpoint 保留标记。
        for _ in 0..4_000 {
            writeln!(file).unwrap();
        }
        writeln!(
            file,
            r#"{{"timestamp":"2026-11-30T02:00:01Z","type":"turn_context","payload":{{"model":"gpt-6.2-sol"}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"timestamp":"2026-11-30T02:00:02Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":1000100,"cached_input_tokens":950080,"output_tokens":10,"total_tokens":1000110}},"last_token_usage":{{"input_tokens":100,"cached_input_tokens":80,"output_tokens":10,"total_tokens":110}}}}}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"timestamp":"2026-11-30T02:00:03Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":1000220,"cached_input_tokens":950176,"output_tokens":15,"total_tokens":1000235}},"last_token_usage":{{"input_tokens":120,"cached_input_tokens":96,"output_tokens":5,"total_tokens":125}}}}}}}}"#
        )
        .unwrap();
        drop(file);

        let candidate = SourceCandidate {
            source_id: "paginated-rescan-source".into(),
            path: temp.clone(),
            size: temp.metadata().unwrap().len(),
            mtime_ns: 1,
        };
        let adapter = CodexAdapter::with_roots(vec![]);
        assert!(adapter
            .parse_until(&candidate, i64::MIN, Instant::now())
            .unwrap()
            .is_none());
        let resumed = adapter
            .parse_until(
                &candidate,
                i64::MIN,
                Instant::now() + std::time::Duration::from_secs(10),
            )
            .unwrap()
            .unwrap();
        assert_eq!(resumed.source.events.len(), 2);
        assert_eq!(resumed.source.events[0].tokens.processed(), 110);
        assert_eq!(resumed.source.events[1].tokens.processed(), 125);

        // 模拟旧版 parser_version=8 曾把整笔 1,000,110 写入账本（甚至被主路径与归档副本同时引用）。
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        crate::schema::ensure_schema(&connection).unwrap();
        let ts1 = timestamp_str_ms(Some("2026-11-30T02:00:02Z")).unwrap();
        let ts2 = timestamp_str_ms(Some("2026-11-30T02:00:03Z")).unwrap();
        let legacy_events = vec![
            UsageEvent::new(
                "codex",
                format!("paginated-rescan:{ts1}:50020:950080:0:10:0"),
                ts1,
                "paginated-rescan".into(),
                Some("gpt-6.2-sol".into()),
                TokenVector {
                    input_uncached: 50_020,
                    cache_read: 950_080,
                    cache_write: 0,
                    output: 10,
                    reasoning_output: 0,
                },
                "cumulative_delta",
            ),
            resumed.source.events[1].clone(),
        ];
        let legacy_primary = ParsedSource {
            source_id: candidate.source_id.clone(),
            adapter_id: "codex",
            locator: temp.clone(),
            logical_key: "paginated-rescan".into(),
            size: candidate.size,
            mtime_ns: candidate.mtime_ns,
            events: legacy_events.clone(),
            quotas: Vec::new(),
        };
        let legacy_archived = ParsedSource {
            source_id: "paginated-rescan-archived".into(),
            adapter_id: "codex",
            locator: temp.clone(),
            logical_key: "paginated-rescan".into(),
            size: candidate.size,
            mtime_ns: candidate.mtime_ns,
            events: legacy_events,
            quotas: Vec::new(),
        };
        crate::storage::replace_source(&mut connection, &legacy_primary, 0).unwrap();
        crate::storage::replace_source(&mut connection, &legacy_archived, 0).unwrap();
        // 回退到旧解析版本 8，确认两个来源都会被判定需要重扫。
        connection
            .execute(
                "UPDATE scan_source SET parser_version = 8 WHERE adapter_id = 'codex'",
                [],
            )
            .unwrap();
        assert!(!crate::storage::source_is_current(
            &connection,
            &candidate.source_id,
            candidate.size,
            candidate.mtime_ns,
            0,
        )
        .unwrap());

        // 两个来源按新解析器重扫，不能触发 event identity collision，旧 1,000,110 孤儿行应被清掉。
        crate::storage::replace_source(&mut connection, &resumed.source, 0).unwrap();
        let archived_new = ParsedSource {
            source_id: "paginated-rescan-archived".into(),
            adapter_id: "codex",
            locator: temp.clone(),
            logical_key: resumed.source.logical_key.clone(),
            size: resumed.source.size,
            mtime_ns: resumed.source.mtime_ns,
            events: resumed.source.events.clone(),
            quotas: Vec::new(),
        };
        crate::storage::replace_source(&mut connection, &archived_new, 0).unwrap();
        // 再次重扫验证幂等。
        crate::storage::replace_source(&mut connection, &resumed.source, 0).unwrap();

        let (count, sum): (i64, i64) = connection
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(processed_tokens), 0) FROM usage_event WHERE adapter_id = 'codex'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((count, sum), (2, 235));
        let second_ts: i64 = connection
            .query_row(
                "SELECT MAX(occurred_at_ms) FROM usage_event WHERE adapter_id = 'codex'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(second_ts, ts2);
        std::fs::remove_file(temp).ok();
    }
}
