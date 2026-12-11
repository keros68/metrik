use crate::domain::{CollectionSelection, ParsedSource, QuotaSample, TokenVector, UsageEvent};
use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

// Version 3 rebuilds Claude sources after provider message identity stopped
// depending on the optional requestId field.
// Version 4 rebuilds Codex sources so fork/subagent replay token_counts stop
// double-counting the parent thread's usage (and stop showing as unknown model).
// Version 5 rebuilds every source so already-ledgered events pick up the project
// working directory their adapters now report.
// Version 6 rebuilds every source so pi events re-attribute to their provider's
// metering card (GLM/Qwen/Pi) instead of all landing under pi.
// Version 7 rebuilds every source so Codex context-window placeholder readings
// stop marking their session as partial. Unchanged files are never re-parsed,
// so without the bump the stale "incomplete" marker would survive the upgrade.
pub const PARSER_VERSION: i64 = 7;

/// 只影响单个 adapter 的升级不必重扫全部来源。
/// Pi 8 重扫 pi 来源，让 kimi-coding / openai-codex 路由的用量改记到 Kimi / Codex 卡片。
/// Antigravity 9 重扫旧来源，让嵌套解码失败与零响应输出的口径异常正确标为不完整；
/// 10 再重扫一次本地会话库，给已入账的历史用量回填项目归属（只填空值）。
/// 11 跳过没有时间的零用量尝试，有用量却缺少时间的记录仍标为不完整。
/// 12 回填 Antigravity 请求计时与已确认的 Orchestrator 模型。
/// Zcode 8 enriches completed responses with their recorded elapsed time.
/// OpenCode 8 reads V2 assistant requests and their recorded request phases.
/// Kimi 8 与 Pi 9 重扫各自来源，给已入账事件补上来源自己记录的单次请求耗时；
/// Kimi 9 重扫历史会话，清掉旧版把 `turn.step.interrupted` 字符串 `message` 误判为脏行的陈旧标记。
/// Kimi 10 从配对的请求记录补齐首 token 延迟和流式耗时。
/// Hermes 8 重扫 Hermes 来源，让所有用量回到实际执行工具，不再按套餐路由拆卡。
/// Codex 9 重扫 Codex 来源，扣除分页继承会话（`history_base`）首条累计快照里的历史基线。
/// Codex 10 改按 `token_usage_record` 逐次入账（含远程压缩请求），并把 last 不可信的继承首条快照整条视为基线。
pub fn parser_version_for(adapter: &str) -> i64 {
    match adapter {
        "zcode" | "hermes" | "opencode" => 8,
        "pi" => 9,
        "codex" | "kimi" => 10,
        "antigravity" => 12,
        _ => PARSER_VERSION,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplaceSourceOutcome {
    pub rejected_events: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EventWriteOutcome {
    Accepted,
    RejectedClaudeModelConflict,
}

struct StoredUsageEvent {
    id: i64,
    occurred_at_ms: i64,
    session_id: String,
    model: Option<String>,
    tokens: TokenVector,
    project_path: Option<String>,
    source_seq: Option<i64>,
}

pub fn open_database(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        crate::local_file::create_dir_all(parent)
            .with_context(|| format!("failed to create app data directory {}", parent.display()))?;
    }
    let accessible = crate::local_file::resolve_owned_accessible_path(path);
    let connection = Connection::open(accessible.as_ref())
        .with_context(|| format!("failed to open usage database {}", path.display()))?;
    connection.pragma_update(None, "busy_timeout", 5_000_i64)?;
    crate::schema::ensure_schema(&connection)?;
    Ok(connection)
}

/// Opens the ledger for read-only queries (reports, session lists). Unlike
/// [`open_database`], this never runs schema migrations and never issues the
/// `PRAGMA user_version` write that migrations require — both would contend
/// for SQLite's single writer slot with an in-progress log scan and could
/// stall a page that must stay snappy. `SQLITE_OPEN_READ_ONLY` also refuses
/// to create a missing database file, so a ledger that hasn't been built yet
/// surfaces as an explicit error instead of hanging or fabricating a fresh
/// empty schema.
pub fn open_database_read_only(path: &Path) -> Result<Connection> {
    let accessible = crate::local_file::resolve_accessible_path(path);
    let connection = Connection::open_with_flags(
        accessible.as_ref(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("failed to open usage database read-only {}", path.display()))?;
    // Read-only WAL access never blocks on a concurrent writer's transaction,
    // but keep a bounded timeout so a wedged database fails fast instead of
    // hanging the calling command indefinitely.
    connection.pragma_update(None, "busy_timeout", 5_000_i64)?;
    Ok(connection)
}

/// Clears only Metrik's derived ledger rows so the source adapters can rebuild
/// them from the Agent logs. The database file and any unmanaged tables stay in
/// place; this function never opens or mutates a stored source locator.
pub fn reset_derived_ledger(path: &Path, selection: &CollectionSelection) -> Result<()> {
    let mut connection = open_database(path)?;
    reset_derived_ledger_connection(&mut connection, selection)
}

fn reset_derived_ledger_connection(
    connection: &mut Connection,
    selection: &CollectionSelection,
) -> Result<()> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .context("failed to begin local ledger reset")?;
    let sources = {
        let mut statement =
            transaction.prepare("SELECT source_seq, adapter_id FROM scan_source")?;
        let mut rows = statement.query([])?;
        let mut sources = Vec::new();
        while let Some(row) = rows.next()? {
            if selection.scans(&row.get::<_, String>(1)?) {
                sources.push(row.get::<_, i64>(0)?);
            }
        }
        sources
    };
    // Source ownership can differ from the displayed quota identity for routed usage.
    drop_sources(&transaction, &sources)?;
    let providers = {
        let mut statement =
            transaction.prepare("SELECT DISTINCT adapter_id FROM quota_snapshot")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for provider in providers
        .into_iter()
        .filter(|id| selection.refreshes_quota(id))
    {
        transaction.execute(
            "DELETE FROM quota_snapshot WHERE adapter_id = ?1",
            [provider],
        )?;
    }
    transaction
        .commit()
        .context("failed to commit local ledger reset")?;
    Ok(())
}

/// 删掉一个 Agent 的全部来源、事件与配额。用于关闭需要联网的来源：关掉后不留它拉来的数据。
pub fn remove_adapter_ledger(connection: &mut Connection, adapter_id: &str) -> Result<()> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let source_seqs: Vec<i64> = {
        let mut statement =
            transaction.prepare("SELECT source_seq FROM scan_source WHERE adapter_id = ?1")?;
        let rows = statement.query_map([adapter_id], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut orphan_candidates = Vec::new();
    for source_seq in source_seqs {
        orphan_candidates.extend(detach_source_observations(&transaction, source_seq)?);
        transaction.execute(
            "DELETE FROM scan_source WHERE source_seq = ?1",
            [source_seq],
        )?;
    }
    delete_orphan_events(&transaction, &orphan_candidates)?;
    transaction.execute(
        "DELETE FROM usage_event WHERE adapter_id = ?1",
        [adapter_id],
    )?;
    transaction.execute(
        "DELETE FROM quota_snapshot WHERE adapter_id = ?1",
        [adapter_id],
    )?;
    transaction.commit()?;
    Ok(())
}

/// 项目归属回填只填空值（见事件写入的 fills_missing_project），已存的标签任何
/// 解析器升级都改写不了。Antigravity 的标签只被 URI 校验落定前的开发构建写过
/// （发布版本从未写过），所以这里可以一次性清空全部 Antigravity 归属，并把其
/// 来源降回上一解析器版本强制重扫，由新校验重新归属。app_setting 保证每本账本
/// 最多执行一次；返回是否执行了清理。
pub fn repair_antigravity_project_attribution(connection: &mut Connection) -> Result<bool> {
    const REPAIR_SETTING_KEY: &str = "antigravity.project_attribution_repair";
    if get_app_setting(connection, REPAIR_SETTING_KEY)?.is_some() {
        return Ok(false);
    }
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute(
        "UPDATE usage_event SET project_path = NULL WHERE adapter_id = 'antigravity'",
        [],
    )?;
    transaction.execute(
        "UPDATE scan_source SET parser_version = ?1 WHERE adapter_id = 'antigravity'",
        [parser_version_for("antigravity") - 1],
    )?;
    set_app_setting(&transaction, REPAIR_SETTING_KEY, "done")?;
    transaction.commit()?;
    Ok(true)
}

pub fn get_app_setting(connection: &Connection, key: &str) -> Result<Option<String>> {
    connection
        .query_row(
            "SELECT value FROM app_setting WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()
        .with_context(|| format!("failed to read setting {key}"))
}

pub fn set_app_setting(connection: &Connection, key: &str, value: &str) -> Result<()> {
    connection.execute(
        "INSERT INTO app_setting (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// 开关类设置以 "1"/"0" 保存；缺省视为关闭。
pub fn get_flag(connection: &Connection, key: &str) -> Result<bool> {
    Ok(get_app_setting(connection, key)?.as_deref() == Some("1"))
}

pub fn set_flag(connection: &Connection, key: &str, enabled: bool) -> Result<()> {
    set_app_setting(connection, key, if enabled { "1" } else { "0" })
}

pub struct StoredSourceState {
    pub adapter_id: String,
    pub observed_size: i64,
    pub mtime_ns: i64,
    pub parser_version: i64,
    pub coverage_start_ms: i64,
    pub last_error: Option<String>,
}

impl StoredSourceState {
    pub fn is_current(&self, size: u64, mtime_ns: i64, requested_coverage_start_ms: i64) -> bool {
        self.observed_size == size as i64
            && self.mtime_ns == mtime_ns
            && self.parser_version == parser_version_for(&self.adapter_id)
            && self.coverage_start_ms <= requested_coverage_start_ms
    }
}

/// 一次查询批量读取全部 `scan_source` 元数据，消除每轮扫描对数百个本地日志文件的 N+1 主键点查。
pub fn load_source_states(connection: &Connection) -> Result<HashMap<String, StoredSourceState>> {
    let mut statement = connection.prepare(
        "SELECT source_id, adapter_id, observed_size, mtime_ns,
                parser_version, coverage_start_ms, last_error
         FROM scan_source",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            StoredSourceState {
                adapter_id: row.get(1)?,
                observed_size: row.get(2)?,
                mtime_ns: row.get(3)?,
                parser_version: row.get(4)?,
                coverage_start_ms: row.get(5)?,
                last_error: row.get(6)?,
            },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<HashMap<_, _>>>()?)
}

#[cfg(test)]
pub fn source_is_current(
    connection: &Connection,
    source_id: &str,
    size: u64,
    mtime_ns: i64,
    requested_coverage_start_ms: i64,
) -> Result<bool> {
    let state = connection
        .query_row(
            "SELECT observed_size, mtime_ns, parser_version, coverage_start_ms, adapter_id
             FROM scan_source WHERE source_id = ?1",
            [source_id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?;
    Ok(matches!(
        state,
        Some((stored_size, stored_mtime, parser_version, coverage_start_ms, adapter))
            if stored_size == size as i64
                && stored_mtime == mtime_ns
                && parser_version == parser_version_for(&adapter)
                && coverage_start_ms <= requested_coverage_start_ms
    ))
}

pub fn replace_source(
    connection: &mut Connection,
    source: &ParsedSource,
    coverage_start_ms: i64,
) -> Result<ReplaceSourceOutcome> {
    let now = Utc::now().timestamp_millis();
    let transaction = connection.transaction()?;
    let mut outcome = ReplaceSourceOutcome::default();

    transaction.execute(
        "INSERT INTO scan_source (
            source_id, adapter_id, logical_key, locator, observed_size,
            mtime_ns, coverage_start_ms, parser_version, last_success_ms, last_error
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL)
        ON CONFLICT(source_id) DO UPDATE SET
            adapter_id = excluded.adapter_id,
            logical_key = excluded.logical_key,
            locator = excluded.locator,
            observed_size = excluded.observed_size,
            mtime_ns = excluded.mtime_ns,
            coverage_start_ms = excluded.coverage_start_ms,
            parser_version = excluded.parser_version,
            last_success_ms = excluded.last_success_ms,
            last_error = NULL",
        params![
            source.source_id,
            source.adapter_id,
            source.logical_key,
            source.locator.to_string_lossy(),
            source.size as i64,
            source.mtime_ns,
            coverage_start_ms,
            parser_version_for(source.adapter_id),
            now,
        ],
    )?;

    // 解析视界对所有源都一样（见 engine::RETENTION_DAYS），所以一次重扫覆盖这个源
    // 的全部保留期历史：直接卸下它的旧观察记录，不必再按时间窗口切片。
    // 孤儿清扫也只针对刚被卸下的这批事件——全局清扫的代价与账本总量成正比，
    // 每个源都做一次会让补齐退化成 O(源数 × 事件总数)。
    let source_seq: i64 = transaction.query_row(
        "SELECT source_seq FROM scan_source WHERE source_id = ?1",
        [&source.source_id],
        |row| row.get(0),
    )?;
    let previously_observed = detach_source_observations(&transaction, source_seq)?;

    for event in &source.events {
        let write_outcome = insert_or_merge_usage_event(
            &transaction,
            event,
            source.adapter_id,
            &source.locator,
            source_seq,
        )?;
        if write_outcome == EventWriteOutcome::RejectedClaudeModelConflict {
            outcome.rejected_events += 1;
        }
    }

    // 本次重扫后仍然没有任何来源引用的，才是真孤儿（比如日志被改写、事件消失）。
    // 仍被本源或其他源观察到的事件在上面已经登记 source_seq，不会命中。
    delete_orphan_events(&transaction, &previously_observed)?;

    for quota in &source.quotas {
        upsert_quota(&transaction, quota)?;
    }

    transaction.commit()?;
    Ok(outcome)
}

fn detach_source_observations(transaction: &Transaction<'_>, source_seq: i64) -> Result<Vec<i64>> {
    let mut candidates: Vec<i64> = {
        let mut statement =
            transaction.prepare("SELECT id FROM usage_event WHERE source_seq = ?1")?;
        let rows = statement.query_map([source_seq], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let extra_ids: Vec<i64> = {
        let mut statement =
            transaction.prepare("SELECT event_id FROM event_extra_source WHERE source_seq = ?1")?;
        let rows = statement.query_map([source_seq], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if !extra_ids.is_empty() {
        transaction.execute(
            "DELETE FROM event_extra_source WHERE source_seq = ?1",
            [source_seq],
        )?;
    }

    let has_any_extra: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM event_extra_source LIMIT 1)",
        [],
        |row| row.get(0),
    )?;
    if !has_any_extra {
        if !candidates.is_empty() {
            transaction.execute(
                "UPDATE usage_event SET source_seq = NULL WHERE source_seq = ?1",
                [source_seq],
            )?;
        }
    } else if !candidates.is_empty() {
        transaction.execute(
            "UPDATE usage_event
             SET source_seq = (
                 SELECT MIN(extra.source_seq)
                 FROM event_extra_source AS extra
                 WHERE extra.event_id = usage_event.id
             )
             WHERE source_seq = ?1",
            [source_seq],
        )?;
        for &event_id in &candidates {
            transaction.execute(
                "DELETE FROM event_extra_source
                 WHERE event_id = ?1
                   AND source_seq = (SELECT source_seq FROM usage_event WHERE id = ?1)",
                [event_id],
            )?;
        }
    }

    candidates.extend(extra_ids);
    Ok(candidates)
}

fn attach_source_observation(
    transaction: &Transaction<'_>,
    event_row_id: i64,
    current_primary: Option<i64>,
    source_seq: i64,
) -> Result<()> {
    match current_primary {
        None => {
            transaction.execute(
                "UPDATE usage_event SET source_seq = ?2 WHERE id = ?1",
                params![event_row_id, source_seq],
            )?;
        }
        Some(existing) if existing == source_seq => {}
        Some(_) => {
            transaction.execute(
                "INSERT OR IGNORE INTO event_extra_source (event_id, source_seq) VALUES (?1, ?2)",
                params![event_row_id, source_seq],
            )?;
        }
    }
    Ok(())
}

fn insert_or_merge_usage_event(
    transaction: &Transaction<'_>,
    event: &UsageEvent,
    source_adapter: &str,
    locator: &Path,
    source_seq: i64,
) -> Result<EventWriteOutcome> {
    let stored = transaction
        .query_row(
            "SELECT id, occurred_at_ms, session_id, model,
                    input_uncached_tokens, cache_read_tokens, cache_write_tokens,
                    output_tokens, reasoning_tokens, project_path, source_seq
             FROM usage_event
             WHERE adapter_id = ?1 AND event_key = ?2",
            params![event.adapter_id, event.event_key],
            |row| {
                Ok(StoredUsageEvent {
                    id: row.get(0)?,
                    occurred_at_ms: row.get(1)?,
                    session_id: row.get(2)?,
                    model: row.get(3)?,
                    tokens: TokenVector {
                        input_uncached: row.get(4)?,
                        cache_read: row.get(5)?,
                        cache_write: row.get(6)?,
                        output: row.get(7)?,
                        reasoning_output: row.get(8)?,
                    },
                    project_path: row.get(9)?,
                    source_seq: row.get(10)?,
                })
            },
        )
        .optional()?;

    let candidate_duration = event.response_duration_ms.filter(|ms| *ms > 0);
    let candidate_first_token = event.first_token_latency_ms.filter(|ms| *ms >= 0);
    let candidate_stream = event.stream_duration_ms.filter(|ms| *ms >= 0);
    let Some(stored) = stored else {
        transaction.execute(
            "INSERT INTO usage_event (
                adapter_id, event_key, occurred_at_ms, session_id, model,
                input_uncached_tokens, cache_read_tokens, cache_write_tokens,
                output_tokens, reasoning_tokens, processed_tokens, quality,
                project_path, request_input_tokens, response_duration_ms,
                first_token_latency_ms, stream_duration_ms, source_seq
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
            params![
                event.adapter_id,
                event.event_key,
                event.occurred_at_ms,
                event.session_id,
                event.model,
                event.tokens.input_uncached,
                event.tokens.cache_read,
                event.tokens.cache_write,
                event.tokens.output,
                event.tokens.reasoning_output,
                event.tokens.processed(),
                event.quality,
                event.project_path,
                event.request_input_tokens,
                candidate_duration,
                candidate_first_token,
                candidate_stream,
                source_seq,
            ],
        )?;
        return Ok(EventWriteOutcome::Accepted);
    };

    // Claude emits the same provider message repeatedly while usage fields are
    // being completed, and may copy it into a branched session log. Those are
    // observations of one event, so merge each token component monotonically.
    // Fallback Claude keys and all other adapters keep strict payload matching.
    let mergeable_claude_message =
        event.adapter_id == "claude" && event.event_key.starts_with("message:");
    // Antigravity has no log: every poll re-reads the live session and returns a
    // full snapshot, so an in-flight generation is observed repeatedly with
    // growing counts. Same shape as Claude — merge component-wise maxima.
    let mergeable_antigravity_response =
        event.adapter_id == "antigravity" && event.event_key.starts_with("response:");
    // Pi entries are final values, but /fork and /clone copy them verbatim into a
    // new session file: the copied observation carries the new session id in its
    // payload, so strict matching would reject the copy as a collision. Merge
    // component-wise maxima (identical copies are no-ops) and reject only a
    // contradictory model, exactly like Claude. Pi credits each event to the
    // billing agent (GLM, Qwen, ...), so recognise it by the source adapter.
    // DeepSeek Harness forks copy calls the same way (message and compaction
    // ids unchanged) and credit by route too.
    let mergeable_harness_entry = matches!(source_adapter, "pi" | "dsh");
    // WorkBuddy 同一身份渐进更新（见 adapters::workbuddy），跨扫描同样取分量最大值。
    let mergeable_workbuddy_message = event.adapter_id == "workbuddy";
    // Hermes 的用量行是累计计数器（per-API-call 增量累加），每次扫描都会重新
    // 观察到更大的数——与 Antigravity 的活会话快照同型。按事件键的 `hermes:`
    // 前缀识别，完整路由仍保留在键里；model 与路由全列都在事件键里，矛盾模型
    // 到不了合并路径，无需拒绝分支。
    let mergeable_hermes_usage = event.event_key.starts_with("hermes:");
    let mergeable = mergeable_claude_message
        || mergeable_antigravity_response
        || mergeable_harness_entry
        || mergeable_workbuddy_message
        || mergeable_hermes_usage;
    // A contradictory model makes the provider message ambiguous. Reject only
    // this observation; the caller will commit the source's other valid events
    // and surface partial coverage through scan diagnostics.
    if mergeable_claude_message || mergeable_harness_entry || mergeable_workbuddy_message {
        if let (Some(stored_model), Some(candidate_model)) =
            (stored.model.as_deref(), event.model.as_deref())
        {
            if stored_model != candidate_model {
                return Ok(EventWriteOutcome::RejectedClaudeModelConflict);
            }
        }
    }
    let resolves_antigravity_route = mergeable_antigravity_response
        && stored
            .model
            .as_deref()
            .zip(event.model.as_deref())
            .is_some_and(|(stored, model)| {
                crate::adapters::is_resolved_antigravity_route(stored, model)
            });
    let updates_model = (mergeable && stored.model.is_none() && event.model.is_some())
        || resolves_antigravity_route;
    // 项目归属不参与计量载荷比对，所以在这里单独补：
    // 解析器升级后重扫时，事件内容一模一样，只有这一列从 NULL 变成有值。
    // 已有值不覆盖——事件发生在哪个目录是既成事实，仓库改名不该改写历史。
    let fills_missing_project = stored.project_path.is_none() && event.project_path.is_some();
    if fills_missing_project {
        transaction.execute(
            "UPDATE usage_event SET project_path = ?2 WHERE id = ?1",
            params![stored.id, event.project_path],
        )?;
    }
    let same_payload = stored.occurred_at_ms == event.occurred_at_ms
        && stored.session_id == event.session_id
        && stored.tokens == event.tokens;
    if same_payload && !updates_model {
        if event.request_input_tokens.is_some()
            || candidate_duration.is_some()
            || candidate_first_token.is_some()
            || candidate_stream.is_some()
        {
            transaction.execute(
                "UPDATE usage_event SET request_input_tokens = COALESCE(?2, request_input_tokens),
                     response_duration_ms = COALESCE(?3, response_duration_ms),
                     first_token_latency_ms = COALESCE(?4, first_token_latency_ms),
                     stream_duration_ms = COALESCE(?5, stream_duration_ms) WHERE id = ?1",
                params![
                    stored.id,
                    event.request_input_tokens,
                    candidate_duration,
                    candidate_first_token,
                    candidate_stream
                ],
            )?;
        }
        attach_source_observation(transaction, stored.id, stored.source_seq, source_seq)?;
        return Ok(EventWriteOutcome::Accepted);
    }
    if !mergeable {
        return Err(anyhow!(
            "event identity collision for {} from {}",
            event.event_id,
            locator.display()
        ));
    }
    let mut merged_tokens = stored.tokens;
    merged_tokens.component_max(&event.tokens);
    let occurred_at_ms = stored.occurred_at_ms.max(event.occurred_at_ms);
    let session_id = if stored.session_id <= event.session_id {
        stored.session_id
    } else {
        event.session_id.clone()
    };
    let model = if resolves_antigravity_route {
        event.model.clone()
    } else {
        stored.model.or_else(|| event.model.clone())
    };
    let primary_source = stored.source_seq.unwrap_or(source_seq);
    // Never pair timing with a different or synthetic token vector.
    let candidate_matches = merged_tokens == event.tokens;

    transaction.execute(
        "UPDATE usage_event SET
            occurred_at_ms = ?2,
            session_id = ?3,
            model = ?4,
            input_uncached_tokens = ?5,
            cache_read_tokens = ?6,
            cache_write_tokens = ?7,
            output_tokens = ?8,
            reasoning_tokens = ?9,
            processed_tokens = ?10,
            quality = ?11,
            response_duration_ms = ?12,
            first_token_latency_ms = ?13,
            stream_duration_ms = ?14,
            source_seq = ?15
         WHERE id = ?1",
        params![
            stored.id,
            occurred_at_ms,
            session_id,
            model,
            merged_tokens.input_uncached,
            merged_tokens.cache_read,
            merged_tokens.cache_write,
            merged_tokens.output,
            merged_tokens.reasoning_output,
            merged_tokens.processed(),
            event.quality,
            candidate_duration.filter(|_| candidate_matches),
            candidate_first_token.filter(|_| candidate_matches),
            candidate_stream.filter(|_| candidate_matches),
            primary_source,
        ],
    )?;
    if stored.source_seq.is_some() && stored.source_seq != Some(source_seq) {
        transaction.execute(
            "INSERT OR IGNORE INTO event_extra_source (event_id, source_seq) VALUES (?1, ?2)",
            params![stored.id, source_seq],
        )?;
    }
    Ok(EventWriteOutcome::Accepted)
}

pub fn upsert_quota(connection: &Connection, quota: &QuotaSample) -> Result<()> {
    connection.execute(
        "INSERT INTO quota_snapshot (
            adapter_id, window_key, remaining_percent, resets_at_ms,
            collected_at_ms, quality, source_label
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
        ON CONFLICT(adapter_id, window_key) DO UPDATE SET
            remaining_percent = excluded.remaining_percent,
            resets_at_ms = excluded.resets_at_ms,
            collected_at_ms = excluded.collected_at_ms,
            quality = excluded.quality,
            source_label = excluded.source_label
        WHERE excluded.collected_at_ms >= quota_snapshot.collected_at_ms",
        params![
            quota.adapter_id,
            quota.window_key,
            quota.remaining_percent,
            quota.resets_at_ms,
            quota.collected_at_ms,
            quota.quality,
            quota.source_label,
        ],
    )?;
    Ok(())
}

pub fn prune_missing_sources(
    connection: &mut Connection,
    should_prune: impl Fn(&str) -> bool,
) -> Result<()> {
    let mut statement =
        connection.prepare("SELECT source_seq, locator, adapter_id FROM scan_source")?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            PathBuf::from(row.get::<_, String>(1)?),
            row.get::<_, String>(2)?,
        ))
    })?;
    let missing: Vec<i64> = rows
        .filter_map(Result::ok)
        // `antigravity://` 这类 RPC 定位符不在磁盘上，存在性判断对它们无意义。
        .filter(|(_, locator, adapter)| {
            should_prune(adapter)
                && !locator.to_string_lossy().contains("://")
                && matches!(
                    crate::local_file::read_with_junction_fallback(locator, |path| path
                        .try_exists()),
                    Ok(false)
                )
        })
        .map(|(source_seq, _, _)| source_seq)
        .collect();
    drop(statement);

    if missing.is_empty() {
        return Ok(());
    }

    let transaction = connection.transaction()?;
    drop_sources(&transaction, &missing)?;
    transaction.commit()?;
    Ok(())
}

fn drop_sources(transaction: &Transaction<'_>, sources: &[i64]) -> Result<()> {
    let mut orphan_candidates = Vec::new();
    for &source_seq in sources {
        orphan_candidates.extend(detach_source_observations(transaction, source_seq)?);
        transaction.execute(
            "DELETE FROM scan_source WHERE source_seq = ?1",
            [source_seq],
        )?;
    }
    delete_orphan_events(transaction, &orphan_candidates)?;
    Ok(())
}

pub fn prune_old_events(connection: &Connection, cutoff_ms: i64) -> Result<()> {
    let deleted_usage = connection.execute(
        "DELETE FROM usage_event WHERE occurred_at_ms < ?1",
        [cutoff_ms],
    )?;
    // Captured timings are not rebuildable from logs, but share the ledger's
    // retention horizon even when both collectors have been disabled.
    let deleted_speed = connection.execute(
        "DELETE FROM response_speed_sample WHERE occurred_at_ms < ?1",
        [cutoff_ms],
    )?;
    if deleted_usage > 0 || deleted_speed > 0 {
        // SQLite 的 incremental_vacuum 每释放一页产出一行结果；execute_batch 只 step
        // 一次即提前结束语句，必须循环消费全部结果行才能按上限回收空闲页。
        if let Ok(mut statement) = connection.prepare("PRAGMA incremental_vacuum(256)") {
            if let Ok(mut rows) = statement.query([]) {
                while let Ok(Some(_)) = rows.next() {}
            }
        }
    }
    Ok(())
}

/// 只检查候选事件，不扫全表：调用方知道哪些事件刚失去过来源引用。
fn delete_orphan_events(transaction: &Transaction<'_>, candidates: &[i64]) -> Result<()> {
    if candidates.is_empty() {
        return Ok(());
    }
    let mut statement = transaction.prepare(
        "DELETE FROM usage_event
         WHERE id = ?1
           AND source_seq IS NULL
           AND NOT EXISTS (
               SELECT 1 FROM event_extra_source
               WHERE event_extra_source.event_id = usage_event.id
           )",
    )?;
    for &event_id in candidates {
        statement.execute([event_id])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ParsedSource, TokenVector, UsageEvent};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static READ_ONLY_TEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    struct TestDbDir(PathBuf);

    impl TestDbDir {
        fn new(label: &str) -> Self {
            let sequence = READ_ONLY_TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "metrik-storage-{label}-{}-{sequence}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create test directory");
            Self(path)
        }

        fn database_path(&self) -> PathBuf {
            self.0.join("usage.sqlite3")
        }
    }

    impl Drop for TestDbDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn source(source_id: &str, adapter_id: &'static str, events: Vec<UsageEvent>) -> ParsedSource {
        ParsedSource {
            source_id: source_id.into(),
            adapter_id,
            locator: PathBuf::from(format!("{source_id}.jsonl")),
            logical_key: source_id.into(),
            size: 20,
            mtime_ns: 1,
            events,
            quotas: vec![],
        }
    }

    fn total_observations(connection: &Connection) -> i64 {
        connection
            .query_row(
                "SELECT (SELECT COUNT(*) FROM usage_event WHERE source_seq IS NOT NULL)
                      + (SELECT COUNT(*) FROM event_extra_source)",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn response_timing_backfills_without_changing_usage_and_is_stable_on_replay() {
        let mut connection = Connection::open_in_memory().unwrap();
        crate::schema::ensure_schema(&connection).unwrap();
        let event = UsageEvent::new(
            "zcode",
            "request:timed".into(),
            3_000,
            "session".into(),
            Some("glm".into()),
            TokenVector {
                output: 40,
                ..Default::default()
            },
            "exact",
        );
        let stored = |connection: &Connection| -> (i64, i64, String, Option<i64>) {
            connection
                .query_row(
                    "SELECT COUNT(*), SUM(processed_tokens), MIN(event_key), MIN(response_duration_ms) FROM usage_event",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap()
        };
        replace_source(
            &mut connection,
            &source("timed-source", "zcode", vec![event.clone()]),
            0,
        )
        .unwrap();
        assert_eq!(stored(&connection), (1, 40, event.event_key.clone(), None));
        let timed = event.clone().with_response_timing(Some(1_000), Some(3_000));
        for candidate in [timed.clone(), timed, event.clone()] {
            replace_source(
                &mut connection,
                &source("timed-source", "zcode", vec![candidate]),
                0,
            )
            .unwrap();
            assert_eq!(
                stored(&connection),
                (1, 40, event.event_key.clone(), Some(2_000))
            );
        }
    }

    #[test]
    fn antigravity_rescan_fills_verified_model_and_timing_without_new_usage() {
        let mut connection = Connection::open_in_memory().unwrap();
        crate::schema::ensure_schema(&connection).unwrap();
        let old = UsageEvent::new(
            "antigravity",
            "response:worker".into(),
            3000,
            "session".into(),
            Some("gemini-flash-worker-agy".into()),
            TokenVector {
                output: 40,
                ..Default::default()
            },
            "rpc_snapshot",
        );
        let mut resolved = old.clone();
        resolved.model = Some("gemini-4-hydrogen".into());
        resolved.set_response_phases(Some(500), Some(1500));
        for candidate in [old.clone(), resolved.clone(), resolved, old.clone()] {
            replace_source(
                &mut connection,
                &source("worker-db", "antigravity", vec![candidate]),
                0,
            )
            .unwrap();
        }
        let stored: (i64, i64, String, i64) = connection
            .query_row(
                "SELECT COUNT(*), SUM(processed_tokens), MIN(model), MIN(response_duration_ms)
                 FROM usage_event",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            stored,
            (1, old.tokens.processed(), "gemini-4-hydrogen".into(), 2000)
        );
    }

    #[test]
    fn progressive_counter_updates_do_not_reuse_an_earlier_duration() {
        let mut connection = Connection::open_in_memory().unwrap();
        crate::schema::ensure_schema(&connection).unwrap();
        let event = |output| {
            UsageEvent::new(
                "claude",
                "message:progressive".into(),
                3_000,
                "session".into(),
                Some("model".into()),
                TokenVector {
                    output,
                    ..Default::default()
                },
                "exact",
            )
        };
        replace_source(
            &mut connection,
            &source(
                "progressive",
                "claude",
                vec![event(20).with_response_timing(Some(1_000), Some(3_000))],
            ),
            0,
        )
        .unwrap();
        replace_source(
            &mut connection,
            &source("progressive", "claude", vec![event(40)]),
            0,
        )
        .unwrap();
        let result: (i64, Option<i64>) = connection
            .query_row(
                "SELECT output_tokens, response_duration_ms FROM usage_event",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(result, (40, None));
    }

    #[test]
    fn old_zcode_sources_reparse_to_backfill_response_timing() {
        let connection = Connection::open_in_memory().unwrap();
        crate::schema::ensure_schema(&connection).unwrap();
        connection
            .execute(
                "INSERT INTO scan_source (source_id, adapter_id, logical_key, locator,
                observed_size, mtime_ns, coverage_start_ms, parser_version, last_success_ms)
             VALUES ('zcode-old', 'zcode', 'zcode-old', 'usage.db', 10, 1, 0, ?1, 0)",
                [PARSER_VERSION],
            )
            .unwrap();
        assert!(!source_is_current(&connection, "zcode-old", 10, 1, 0).unwrap());
        assert_eq!(parser_version_for("opencode"), 8);
    }

    #[test]
    fn removing_an_adapter_ledger_keeps_other_agents() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let event = |adapter: &'static str, key: &str| {
            UsageEvent::new(
                adapter,
                key.into(),
                1_000,
                "session".into(),
                None,
                TokenVector {
                    output: 5,
                    ..Default::default()
                },
                "exact",
            )
        };
        replace_source(
            &mut connection,
            &source("cursor-day", "cursor", vec![event("cursor", "c")]),
            0,
        )
        .unwrap();
        replace_source(
            &mut connection,
            &source("codex-file", "codex", vec![event("codex", "x")]),
            0,
        )
        .unwrap();

        for adapter in ["cursor", "codex"] {
            connection
                .execute(
                    "INSERT INTO quota_snapshot VALUES (?1,'monthly_cycle',40,NULL,1,'official_live','test')",
                    [adapter],
                )
                .unwrap();
        }

        remove_adapter_ledger(&mut connection, "cursor").unwrap();

        let count = |sql: &str| -> i64 { connection.query_row(sql, [], |row| row.get(0)).unwrap() };
        assert_eq!(
            count("SELECT COUNT(*) FROM usage_event WHERE adapter_id = 'cursor'"),
            0
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM scan_source WHERE adapter_id = 'cursor'"),
            0
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM usage_event WHERE adapter_id = 'codex'"),
            1
        );
        assert_eq!(total_observations(&connection), 1);
        assert_eq!(
            count("SELECT COUNT(*) FROM quota_snapshot WHERE adapter_id = 'cursor'"),
            0
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM quota_snapshot WHERE adapter_id = 'codex'"),
            1
        );
    }

    /// Antigravity 的来源是 RPC 会话，定位符不是磁盘路径；按文件存在性清理
    /// 会把刚落库的用量当孤儿删掉。
    #[test]
    fn pruning_keeps_sources_whose_locator_is_not_a_file() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let event = |adapter: &'static str, key: &str| {
            UsageEvent::new(
                adapter,
                key.into(),
                1_000,
                "session".into(),
                None,
                TokenVector {
                    output: 5,
                    ..Default::default()
                },
                "exact",
            )
        };
        let mut cascade = source(
            "cascade",
            "antigravity",
            vec![event("antigravity", "response:a")],
        );
        cascade.locator = PathBuf::from("antigravity://cascade/abc");
        replace_source(&mut connection, &cascade, 0).unwrap();
        replace_source(
            &mut connection,
            &source("gone-file", "codex", vec![event("codex", "x")]),
            0,
        )
        .unwrap();

        prune_missing_sources(&mut connection, |_| true).unwrap();

        let adapters: Vec<String> = connection
            .prepare("SELECT adapter_id FROM usage_event")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(adapters, vec!["antigravity".to_string()]);
    }

    /// 解析器升级后的重扫：事件内容一模一样，只有项目归属从无到有。
    /// 它不参与 payload_hash，所以必须由这条单独的补写路径落库；非合并型
    /// adapter（这里是 Codex）不能因此被判为身份冲突。
    #[test]
    fn a_rescan_backfills_the_project_without_a_payload_conflict() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let event = || {
            UsageEvent::new(
                "codex",
                "session-a:fingerprint".into(),
                1_000,
                "session-a".into(),
                Some("gpt-5".into()),
                TokenVector {
                    input_uncached: 10,
                    ..Default::default()
                },
                "cumulative_delta",
            )
        };
        let stored_project = |connection: &Connection| -> Option<String> {
            connection
                .query_row("SELECT project_path FROM usage_event", [], |row| row.get(0))
                .unwrap()
        };

        replace_source(&mut connection, &source("s", "codex", vec![event()]), 0).unwrap();
        assert_eq!(stored_project(&connection), None);

        replace_source(
            &mut connection,
            &source(
                "s",
                "codex",
                vec![event().with_project(Some("D:\\work\\usage".into()))],
            ),
            0,
        )
        .unwrap();
        assert_eq!(stored_project(&connection), Some("D:/work/usage".into()));

        // 已有归属不被后续重扫改写：事件发生在哪个目录是既成事实。
        replace_source(
            &mut connection,
            &source(
                "s",
                "codex",
                vec![event().with_project(Some("E:/moved".into()))],
            ),
            0,
        )
        .unwrap();
        assert_eq!(stored_project(&connection), Some("D:/work/usage".into()));
    }

    #[test]
    fn paused_sources_keep_their_ledger_through_pruning_and_rebuild() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        for adapter in ["workbuddy", "codex"] {
            let fixture = UsageEvent::new(
                adapter,
                "event".into(),
                10,
                "session".into(),
                None,
                TokenVector {
                    output: 1,
                    ..TokenVector::default()
                },
                "exact",
            );
            replace_source(&mut connection, &source(adapter, adapter, vec![fixture]), 0).unwrap();
        }
        connection
            .execute(
                "UPDATE scan_source SET locator = 'missing.jsonl' WHERE adapter_id = 'workbuddy'",
                [],
            )
            .unwrap();
        let selection = CollectionSelection::from_ids(["codex"]);
        prune_missing_sources(&mut connection, |adapter| selection.scans(adapter)).unwrap();
        reset_derived_ledger_connection(&mut connection, &selection).unwrap();
        for table in ["scan_source", "usage_event"] {
            let adapter: String = connection
                .query_row(&format!("SELECT adapter_id FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(adapter, "workbuddy");
        }
    }

    #[test]
    fn ledger_reset_clears_only_managed_derived_rows() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        connection
            .execute_batch(
                "CREATE TABLE app_preference (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO app_preference VALUES ('theme', 'system');
                 INSERT INTO scan_source (
                     source_id, adapter_id, logical_key, locator, observed_size,
                     mtime_ns, coverage_start_ms, parser_version, last_success_ms, last_error
                 ) VALUES ('source', 'codex', 'source', 'agent-log.jsonl', 10, 1, 0, 3, 1, NULL);
                 INSERT INTO usage_event (
                     adapter_id, event_key, occurred_at_ms, session_id, model,
                     input_uncached_tokens, cache_read_tokens, cache_write_tokens,
                     output_tokens, reasoning_tokens, processed_tokens, quality, source_seq
                 ) VALUES ('codex', 'session:event', 1, 'session', NULL,
                           10, 0, 0, 2, 0, 12, 'exact', 1);
                 INSERT INTO quota_snapshot VALUES (
                     'codex', 'primary', 75, 1000, 1, 'official_live', 'Codex'
                 );",
            )
            .unwrap();

        reset_derived_ledger_connection(&mut connection, &CollectionSelection::default()).unwrap();

        for table in [
            "scan_source",
            "usage_event",
            "event_extra_source",
            "quota_snapshot",
        ] {
            let count: i64 = connection
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 0, "{table} should be empty after a reset");
        }
        let preference: String = connection
            .query_row(
                "SELECT value FROM app_preference WHERE key = 'theme'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(preference, "system");
    }

    #[test]
    fn replacing_the_same_source_is_idempotent() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let event = UsageEvent::new(
            "codex",
            "session:1".into(),
            100,
            "session".into(),
            None,
            TokenVector {
                input_uncached: 10,
                output: 5,
                ..Default::default()
            },
            "cumulative_delta",
        );
        let source = source("source", "codex", vec![event]);

        replace_source(&mut connection, &source, 0).unwrap();
        replace_source(&mut connection, &source, 0).unwrap();

        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM usage_event", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    /// pi 的 /fork、/clone 与 DeepSeek Harness 的 fork 把同一次调用原样复制进
    /// 新会话文件；复制品的 payload 带新会话 id，必须在账本层合并为一个事件，
    /// 而不是报身份冲突把整个源打掉。
    #[test]
    fn harness_fork_copy_observes_one_event() {
        // harness 按计费方归属：GLM 套餐的用量记在 zcode 名下，同样要合并。
        for (harness, credited) in [
            ("pi", "pi"),
            ("pi", "zcode"),
            ("dsh", "dsh"),
            ("dsh", "zcode"),
        ] {
            harness_fork_copy_merges_for(harness, credited);
        }
    }

    fn harness_fork_copy_merges_for(harness: &'static str, credited: &'static str) {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let tokens = TokenVector {
            input_uncached: 2882,
            cache_read: 1088,
            output: 561,
            ..Default::default()
        };
        let original = UsageEvent::new(
            credited,
            "response:resp-1".into(),
            100,
            "session-parent".into(),
            Some("glm-5.3".into()),
            tokens.clone(),
            "exact",
        );
        let copied = UsageEvent::new(
            credited,
            "response:resp-1".into(),
            100,
            "session-fork".into(),
            Some("glm-5.3".into()),
            tokens,
            "exact",
        );

        replace_source(
            &mut connection,
            &source("source-parent", harness, vec![original]),
            0,
        )
        .unwrap();
        replace_source(
            &mut connection,
            &source("source-fork", harness, vec![copied]),
            0,
        )
        .unwrap();

        let (events, processed): (i64, i64) = connection
            .query_row(
                "SELECT (SELECT COUNT(*) FROM usage_event),
                        (SELECT MAX(processed_tokens) FROM usage_event)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let observations = total_observations(&connection);
        assert_eq!(events, 1, "fork 副本必须并入同一事件");
        assert_eq!(observations, 2, "两个源各自登记观察");
        assert_eq!(processed, 4_531, "相同分量合并后不叠加");
    }

    /// Hermes 的用量行是累计计数器：同一路由行重扫时会观察到更大的数。
    /// 事件按 `hermes:` 前缀做分量最大值合并，完整路由仍在事件键中。
    #[test]
    fn hermes_cumulative_reobservations_merge_component_wise() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let event_key =
            "hermes:sess-1|glm-5.2|custom|https://open.bigmodel.cn/api/coding/paas/v4||".to_owned();
        let observed = |input: i64, cache_read: i64, output: i64, last_seen_ms: i64| {
            UsageEvent::new(
                "hermes",
                event_key.clone(),
                last_seen_ms,
                "sess-1".into(),
                Some("glm-5.2".into()),
                TokenVector {
                    input_uncached: input,
                    cache_read,
                    output,
                    ..Default::default()
                },
                "exact",
            )
        };

        replace_source(
            &mut connection,
            &source("hermes-db", "hermes", vec![observed(100, 300, 20, 1_000)]),
            0,
        )
        .unwrap();
        // 会话继续：同一行累计变大、last_seen 前移。
        replace_source(
            &mut connection,
            &source("hermes-db", "hermes", vec![observed(260, 700, 45, 2_000)]),
            0,
        )
        .unwrap();

        let (events, input, processed, occurred): (i64, i64, i64, i64) = connection
            .query_row(
                "SELECT COUNT(*), MAX(input_uncached_tokens), MAX(processed_tokens),
                        MAX(occurred_at_ms)
                 FROM usage_event",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(events, 1, "同一路由行只算一个事件");
        assert_eq!(input, 260, "分量取重扫后的更大值");
        assert_eq!(processed, 260 + 700 + 45);
        assert_eq!(occurred, 2_000, "时间戳跟随 last_seen 前移");
    }

    #[test]
    fn hermes_route_reattribution_replaces_old_credit_events_without_duplicates() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let event_key = "hermes:sess-1|k3|custom|https://api.kimi.com/coding/v1||".to_owned();
        let event = |adapter| {
            UsageEvent::new(
                adapter,
                event_key.clone(),
                1_000,
                "sess-1".into(),
                Some("k3".into()),
                TokenVector {
                    input_uncached: 100,
                    cache_read: 300,
                    output: 20,
                    ..Default::default()
                },
                "exact",
            )
        };
        replace_source(
            &mut connection,
            &source("hermes-db", "hermes", vec![event("kimi")]),
            0,
        )
        .unwrap();

        replace_source(
            &mut connection,
            &source("hermes-db", "hermes", vec![event("hermes")]),
            0,
        )
        .unwrap();

        let (events, processed, old_credit_events): (i64, i64, i64) = connection
            .query_row(
                "SELECT (SELECT COUNT(*) FROM usage_event WHERE adapter_id = 'hermes'),
                        (SELECT SUM(processed_tokens) FROM usage_event),
                        (SELECT COUNT(*) FROM usage_event WHERE adapter_id = 'kimi')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let observations = total_observations(&connection);
        assert_eq!(events, 1);
        assert_eq!(observations, 1);
        assert_eq!(processed, 420);
        assert_eq!(old_credit_events, 0, "旧套餐归属事件必须随重扫清理");
    }

    #[test]
    fn claude_message_updates_merge_component_wise_across_sources() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let event_key = "message:message-a".to_owned();
        let first = UsageEvent::new(
            "claude",
            event_key.clone(),
            100,
            "session-z".into(),
            Some("claude-sonnet".into()),
            TokenVector {
                input_uncached: 100,
                output: 5,
                ..Default::default()
            },
            "exact",
        );
        let completed = UsageEvent::new(
            "claude",
            event_key,
            200,
            "session-a".into(),
            Some("claude-sonnet".into()),
            TokenVector {
                input_uncached: 80,
                output: 9,
                ..Default::default()
            },
            "exact",
        );

        replace_source(
            &mut connection,
            &source("source-a", "claude", vec![first]),
            0,
        )
        .unwrap();
        replace_source(
            &mut connection,
            &source("source-b", "claude", vec![completed]),
            0,
        )
        .unwrap();

        let row: (i64, i64, i64, i64, String) = connection
            .query_row(
                "SELECT input_uncached_tokens, output_tokens, processed_tokens,
                        occurred_at_ms, session_id
                 FROM usage_event",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(row, (100, 9, 109, 200, "session-a".into()));
        assert_eq!(total_observations(&connection), 2);
    }

    #[test]
    fn non_claude_payload_conflicts_remain_errors() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let first = UsageEvent::new(
            "codex",
            "session:fingerprint".into(),
            100,
            "session".into(),
            None,
            TokenVector {
                input_uncached: 10,
                ..Default::default()
            },
            "cumulative_delta",
        );
        let conflicting = UsageEvent::new(
            "codex",
            "session:fingerprint".into(),
            100,
            "session".into(),
            None,
            TokenVector {
                input_uncached: 20,
                ..Default::default()
            },
            "cumulative_delta",
        );

        replace_source(
            &mut connection,
            &source("source-a", "codex", vec![first]),
            0,
        )
        .unwrap();
        let error = replace_source(
            &mut connection,
            &source("source-b", "codex", vec![conflicting]),
            0,
        )
        .unwrap_err();

        assert!(error.to_string().contains("event identity collision"));
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM usage_event", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn claude_model_conflict_rejects_only_that_event_and_commits_the_source() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let event_key = "message:message-a".to_owned();
        let first = UsageEvent::new(
            "claude",
            event_key.clone(),
            100,
            "session-a".into(),
            Some("claude-sonnet".into()),
            TokenVector {
                input_uncached: 10,
                ..Default::default()
            },
            "exact",
        );
        let conflicting = UsageEvent::new(
            "claude",
            event_key,
            100,
            "session-a".into(),
            Some("claude-opus".into()),
            TokenVector {
                input_uncached: 10,
                ..Default::default()
            },
            "exact",
        );
        let valid = UsageEvent::new(
            "claude",
            "message:message-b".into(),
            200,
            "session-b".into(),
            Some("claude-opus".into()),
            TokenVector {
                input_uncached: 7,
                ..Default::default()
            },
            "exact",
        );

        replace_source(
            &mut connection,
            &source("source-a", "claude", vec![first]),
            0,
        )
        .unwrap();
        let outcome = replace_source(
            &mut connection,
            &source("source-b", "claude", vec![conflicting, valid]),
            0,
        )
        .unwrap();

        assert_eq!(outcome.rejected_events, 1);
        let tokens: Vec<i64> = connection
            .prepare("SELECT processed_tokens FROM usage_event ORDER BY event_key")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(tokens, [10, 7]);
        assert!(source_is_current(&connection, "source-b", 20, 1, 0).unwrap());
    }

    /// 重扫一个源 = 整体替换它的观察记录：源里消失的事件被清掉，但只要还有别的
    /// 源观察到它（同一事件被归档件与原件同时覆盖），就必须留下。
    #[test]
    fn rescanning_a_source_replaces_its_observations_without_dropping_shared_events() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        let event = |key: &str, tokens: i64| {
            UsageEvent::new(
                "codex",
                format!("session:{key}"),
                100,
                "session".into(),
                None,
                TokenVector {
                    input_uncached: tokens,
                    ..Default::default()
                },
                "cumulative_delta",
            )
        };

        // shared 同时出现在原件和归档件里；solo 只在原件里。
        replace_source(
            &mut connection,
            &source(
                "origin",
                "codex",
                vec![event("shared", 10), event("solo", 20)],
            ),
            0,
        )
        .unwrap();
        replace_source(
            &mut connection,
            &source("archive", "codex", vec![event("shared", 10)]),
            0,
        )
        .unwrap();

        // 原件被改写，solo 消失了。
        replace_source(
            &mut connection,
            &source("origin", "codex", vec![event("shared", 10)]),
            0,
        )
        .unwrap();

        let keys: Vec<String> = connection
            .prepare("SELECT event_key FROM usage_event ORDER BY event_key")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(keys, ["session:shared"]);
        assert_eq!(total_observations(&connection), 2);

        // 原件再把 shared 删掉后，archive 从溢出表晋升为主来源，事件依然保留。
        replace_source(&mut connection, &source("origin", "codex", vec![]), 0).unwrap();
        let remaining: i64 = connection
            .query_row("SELECT COUNT(*) FROM usage_event", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining, 1);
        assert_eq!(total_observations(&connection), 1);
    }

    /// 解析器升级后，即使文件本身没变、覆盖范围也够，源仍必须重新解析。
    #[test]
    fn a_stale_parser_version_makes_a_source_need_reparsing() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        connection
            .execute(
                "INSERT INTO scan_source (
                    source_id, adapter_id, logical_key, locator, observed_size,
                    mtime_ns, coverage_start_ms, parser_version, last_success_ms, last_error
                 ) VALUES ('recent', 'claude', 'recent', 'recent.jsonl', 10,
                           2000000000, 0, ?1, 0, NULL)",
                [PARSER_VERSION - 1],
            )
            .unwrap();

        assert!(!source_is_current(&connection, "recent", 10, 2_000_000_000, 0).unwrap());

        // 重扫会把 parser_version 写成当前值（size / mtime 取自 `source` 助手）。
        replace_source(&mut connection, &source("recent", "claude", Vec::new()), 0).unwrap();
        assert!(source_is_current(&connection, "recent", 20, 1, 0).unwrap());
    }

    /// Pi 单独升版：旧版本解析的 pi 来源要重扫才能把用量改记到新卡片。
    #[test]
    fn pi_sources_parsed_before_the_route_update_are_reparsed() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        connection
            .execute(
                "INSERT INTO scan_source (
                    source_id, adapter_id, logical_key, locator, observed_size,
                    mtime_ns, coverage_start_ms, parser_version, last_success_ms, last_error
                 ) VALUES ('pi-session', 'pi', 'pi-session', 'pi.jsonl', 10, 1, 0, ?1, 0, NULL)",
                [PARSER_VERSION],
            )
            .unwrap();

        assert!(!source_is_current(&connection, "pi-session", 10, 1, 0).unwrap());
    }

    /// 项目归属是后补的：v0.22.4（解析版本 9）入账的会话不重扫，文件不再变化的
    /// 老会话永远补不上。
    #[test]
    fn antigravity_sources_parsed_before_project_attribution_are_reparsed() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        connection
            .execute(
                "INSERT INTO scan_source (
                    source_id, adapter_id, logical_key, locator, observed_size,
                    mtime_ns, coverage_start_ms, parser_version, last_success_ms, last_error
                 ) VALUES ('ag-cascade', 'antigravity', 'ag-cascade', 'ag.db', 10, 1, 0, 9, 0, NULL)",
                [],
            )
            .unwrap();

        assert!(!source_is_current(&connection, "ag-cascade", 10, 1, 0).unwrap());
    }

    /// 开发构建写坏的 Antigravity 标签无法靠升级改写：启动清理把它清空并降版
    /// 强制重扫，别的 Agent 不受影响，第二次启动不再动作。
    #[test]
    fn antigravity_project_labels_are_cleared_once_for_repair() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        for (event_key, adapter, project) in [
            ("ag-1", "antigravity", Some("bad\\label")),
            ("cl-1", "claude", Some("/home/me/keep")),
        ] {
            connection
                .execute(
                    "INSERT INTO usage_event (
                        adapter_id, event_key, occurred_at_ms, session_id,
                        input_uncached_tokens, cache_read_tokens, cache_write_tokens,
                        output_tokens, reasoning_tokens, processed_tokens, quality,
                        project_path
                     ) VALUES (?2, ?1, 0, 's', 1, 0, 0, 1, 0, 1, 'exact', ?3)",
                    params![event_key, adapter, project],
                )
                .unwrap();
        }
        for (source_id, adapter, version) in [
            (
                "ag-source",
                "antigravity",
                parser_version_for("antigravity"),
            ),
            ("cl-source", "claude", PARSER_VERSION),
        ] {
            connection
                .execute(
                    "INSERT INTO scan_source (
                        source_id, adapter_id, logical_key, locator, observed_size,
                        mtime_ns, coverage_start_ms, parser_version, last_success_ms, last_error
                     ) VALUES (?1, ?2, ?1, 'x', 1, 1, 0, ?3, 0, NULL)",
                    params![source_id, adapter, version],
                )
                .unwrap();
        }

        assert!(repair_antigravity_project_attribution(&mut connection).unwrap());
        let ag_label: Option<String> = connection
            .query_row(
                "SELECT project_path FROM usage_event WHERE event_key = 'ag-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(ag_label, None);
        let cl_label: String = connection
            .query_row(
                "SELECT project_path FROM usage_event WHERE event_key = 'cl-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cl_label, "/home/me/keep");
        let ag_version: i64 = connection
            .query_row(
                "SELECT parser_version FROM scan_source WHERE source_id = 'ag-source'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(ag_version, parser_version_for("antigravity") - 1);
        assert!(!source_is_current(&connection, "ag-source", 1, 1, 0).unwrap());
        assert!(source_is_current(&connection, "cl-source", 1, 1, 0).unwrap());

        assert!(!repair_antigravity_project_attribution(&mut connection).unwrap());
    }

    #[test]
    fn antigravity_sources_rescan_after_decoder_diagnostics_change() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/001_init.sql"))
            .unwrap();
        for (id, adapter, version) in [
            ("ag-cascade", "antigravity", PARSER_VERSION),
            ("ag-project", "antigravity", 8),
            ("claude-session", "claude", PARSER_VERSION),
        ] {
            connection
                .execute(
                    "INSERT INTO scan_source (
                        source_id, adapter_id, logical_key, locator, observed_size,
                        mtime_ns, coverage_start_ms, parser_version, last_success_ms, last_error
                     ) VALUES (?1, ?2, ?1, 'source.db', 20, 1, 0, ?3, 1, NULL)",
                    params![id, adapter, version],
                )
                .unwrap();
        }

        assert!(!source_is_current(&connection, "ag-cascade", 20, 1, 0).unwrap());
        assert!(!source_is_current(&connection, "ag-project", 20, 1, 0).unwrap());
        assert!(source_is_current(&connection, "claude-session", 20, 1, 0).unwrap());

        replace_source(
            &mut connection,
            &source("ag-cascade", "antigravity", Vec::new()),
            0,
        )
        .unwrap();
        assert!(source_is_current(&connection, "ag-cascade", 20, 1, 0).unwrap());
    }

    #[test]
    fn read_only_connection_queries_succeed_while_a_writer_holds_a_transaction() {
        let dir = TestDbDir::new("read-only-concurrent");
        let path = dir.database_path();

        // Establish the schema (and WAL mode) through the normal write path first.
        open_database(&path).unwrap();

        let mut writer = Connection::open(&path).unwrap();
        writer
            .pragma_update(None, "busy_timeout", 5_000_i64)
            .unwrap();
        let write_txn = writer
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        write_txn
            .execute(
                "INSERT INTO scan_source (
                    source_id, adapter_id, logical_key, locator, observed_size,
                    mtime_ns, coverage_start_ms, parser_version, last_success_ms, last_error
                 ) VALUES ('source', 'codex', 'source', 'agent-log.jsonl', 10, 1, 0, 3, 1, NULL)",
                [],
            )
            .unwrap();

        // The writer's transaction is still open (uncommitted) when the
        // read-only connection queries the ledger. This is the scenario the
        // report/session pages hit while a background scan is mid-flight.
        let reader = open_database_read_only(&path).unwrap();
        let count: i64 = reader
            .query_row("SELECT COUNT(*) FROM usage_event", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);

        write_txn.commit().unwrap();
    }

    #[test]
    fn read_only_connection_reports_a_clear_error_for_a_missing_database() {
        let dir = TestDbDir::new("read-only-missing");
        let path = dir.database_path();

        let error = open_database_read_only(&path).unwrap_err();

        assert!(error
            .to_string()
            .contains("failed to open usage database read-only"));
    }

    #[test]
    fn prune_old_events_reclaims_multiple_freelist_pages() {
        let dir = TestDbDir::new("incremental-vacuum-pages");
        let path = dir.database_path();
        let connection = open_database(&path).unwrap();

        let padded_project = format!("D:/work/{}", "p".repeat(1200));
        let events: Vec<UsageEvent> = (0..80)
            .map(|i| {
                UsageEvent::new(
                    "codex",
                    format!("old-{i}"),
                    1_000 + i,
                    "session-old".into(),
                    Some("gpt-5".into()),
                    TokenVector {
                        input_uncached: 10,
                        output: 5,
                        ..TokenVector::default()
                    },
                    "exact",
                )
                .with_project(Some(padded_project.clone()))
            })
            .collect();
        let mut connection = connection;
        replace_source(&mut connection, &source("bulk-old", "codex", events), 0).unwrap();

        let pages_before: i64 = connection
            .pragma_query_value(None, "page_count", |row| row.get(0))
            .unwrap();
        assert!(
            pages_before > 15,
            "expected multi-page ledger, got {pages_before}"
        );

        prune_old_events(&connection, 10_000).unwrap();

        let freelist_after: i64 = connection
            .pragma_query_value(None, "freelist_count", |row| row.get(0))
            .unwrap();
        let pages_after: i64 = connection
            .pragma_query_value(None, "page_count", |row| row.get(0))
            .unwrap();
        assert_eq!(freelist_after, 0);
        assert!(
            pages_after < pages_before - 5,
            "expected incremental_vacuum to shrink page_count ({pages_before} -> {pages_after})"
        );
    }
}
