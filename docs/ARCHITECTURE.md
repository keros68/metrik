# Metrik architecture

## Principles

1. Official quota, locally parsed usage, and cost estimates are different facts.
2. An adapter interprets a source; the ledger owns identity, transactions, and deduplication.
3. Source JSONL is scanned locally, but raw prompts, responses, tool output, and credentials never enter the database.
4. Missing data is shown as unavailable rather than inferred from unrelated metrics.
5. Foreground refresh discovers sources but does not reparse unchanged files; hidden/minimized views pause polling, and failed quota checks use a longer retry backoff.
6. Compact mode does not instantiate the full chart; window resizing and pinning are opt-in user actions.

## Current flow

```text
Codex JSONL ─────┐
Claude JSONL ────┤
ZCode SQLite ────┼─ adapter ─ normalized event ─ SQLite ledger ─ period query ─ UI
OpenCode JSON/DB ┤
Kimi wire.jsonl ─┤
Grok updates ────┤
Pi JSONL ────────┤
Hermes SQLite ───┤
MiniMax SQLite ──┤
Antigravity .db ─┤
DSH JSONL (zstd) ┤
aicross usage ───┤
Cursor dashboard ┘

Codex app-server ─────────┐
Claude statusLine hook ───┼─ official quota snapshot ──────────────┘
Claude OAuth (opt-in) ────┤
Grok CLI billing log ─────┤
Grok Bot dashboard (opt-in) ┤
GLM/Kimi/Qoder/WorkBuddy ─┤
DeepSeek/OpenCode Go ─────┤
GLM key from pi auth ─────┤
Cursor dashboard (opt-in) ┘
```

A refresh calls `usage_snapshot(period)` with the current Agent selections. The engine imports the enabled Antigravity quota snapshot before scanning enabled sources over a fixed 182-day retention window. Other official quotas refresh under a separate lock. Kimi's two quota providers follow the same selection. The shared aicross dispatch log is enabled by a Claude, Codex, or Pi selection. The selected period controls which indexed events the snapshot aggregates in the user's local timezone.

Each completed source parse replaces that source's observations in one transaction. The scanner prunes orphaned events and expired local history. It reports incomplete coverage as `partial`.

The `rebuild_local_ledger(period)` command takes the scan lock, clears derived observations for enabled sources and enabled quota rows in one transaction, and starts indexing the same retention window. Paused source observations stay in the ledger. It returns a snapshot for the selected period. Agent source logs, credentials, and unrelated SQLite tables are outside the reset boundary.

## Event identity

- Codex: session ID plus timestamp and `response_id` for `token_usage_record` lines; rollouts without those records use timestamp and cumulative-token fingerprint (with the delta vector appended when a paginated `history_base` session trims an inherited cumulative baseline from its first snapshot).
- Claude Code: provider message ID only. Request ID and model are validation metadata; a conflict rejects that message and marks partial coverage without poisoning the rest of the source. Session ID remains metadata and does not prevent cross-session deduplication.
- Kimi: new-format records use the session path plus timestamp and component fingerprint; legacy StatusUpdates use the provider `message_id`. Kimi Work (kimi-desktop) embeds the same kimi-code kernel and writes the same wire.jsonl under its daimon runtime home; its sessions reuse the CLI parser unchanged, with project attribution from `session_index.jsonl` (`sessionId` → `workDir`) instead of `workspaces.json`.
- OpenCode uses the assistant message ID across legacy JSON and SQLite. V2 reads `session_message` and the directory from `session_v2`. When both SQL schemas contain the same ID, the V1 row owns the event's original timestamp and counts. Native V2 records report visible and reasoning output separately, so their sum is the generated output.
- Pi: provider `responseId` only (unique across 849 local assistant rows; the one row without it is an aborted message that falls back to the entry ID). `/fork` and `/clone` copy entries verbatim into a new session file, so a copy observes the same event with a different session in its payload and merges component-wise like Claude. Compaction and branch-summary summary usage is counted as its own event; the directory name is a lossy encoding and project attribution comes only from the header `cwd`.
- Hermes: the full route row — session id, model, billing provider, base URL, billing mode, and task — from the `session_model_usage` primary key. Rows are cumulative counters re-read on every scan, so observations merge component-wise like Antigravity (keyed by the `hermes:` event-key prefix); the timestamp is `last_seen`, so a long session's tokens land on its final active day. Forks and subagents only backfill metadata and never copy usage rows, so there is no replay risk. Every row stays under the Hermes agent regardless of its billing route; official plan quotas are independent observations.
- MiniMax Code: the `local_runtime_token_usage` integer row id. Each row is one request (a delta, never merged); main sessions, sub-tasks, and scheduled sessions share the table, and project attribution comes from `local_runtime_sessions.workspace_dir`. The schema follows CC Switch's public reader and its fixtures and has not yet been checked against a real install.
- Antigravity: the provider `responseId` (`response:` event key). Antigravity 2.x writes each cascade to `~/.gemini/antigravity/conversations/<cascadeId>.db`; `gen_metadata.data` is the protobuf `GeneratorMetadata` that the language server RPC `GetCascadeTrajectoryGeneratorMetadata` returns as JSON, so the adapter decodes it into that JSON shape and runs the RPC normalizer — both sources produce the same event for the same generation. Generations carry no timestamp; the time is the `createdAt` of the step the generation produced. The project is the first local `file:///` URI in `workspace_uris` of `conversation_summaries.db` beside the conversations directory (single-root on every local conversation; remote and host-qualified URIs are not guessed); a conversation whose summary row is missing stays unattributed until a rescan backfills it. RPC usage carries no workspace and stays unattributed. The RPC is only polled for cascades without a local database (older IDE builds store `.pb` files instead). On 2.23 the RPC alone reads no usage: `GetAllCascadeTrajectories` returns an empty object and `chatStartMetadata` no longer carries `createdAt`, so every RPC event would fall before the cutoff. Calling `GetCascadeTrajectoryGeneratorMetadata` for each of the 20 local cascades returned the same 1,383 event ids, token components, and models as the local decoder. Field semantics were checked on those 1,383 generations (Antigravity 2.23, 2026-10): `inputTokens` excludes cache reads, `outputTokens == thinkingOutputTokens + responseOutputTokens` in every row (re-checked on every scan as the accounting self-check), and every `responseId` is present and unique. Cache writes never appeared and are recorded as 0. Quota bucket ids arrive hyphenated (`gemini-weekly`, `3p-5h`, where `3p` is the "Claude and GPT models" group) and are normalized to the statusLine hook's underscore keys.
- DeepSeek Harness: the per-call `message.id` for replies and `compactionId` for compaction summaries — both UUIDs that a fork copies verbatim, so a copy merges component-wise like Pi; failed or retried attempts (`assistant/attempt`) carry no id and use session id plus `seq`. A fork's inherited prefix (events before the last `session/end-seed {inherited:true}`, or before `seedLength` in v0/v1 headers) belongs to the parent and is skipped, which is what keeps id-less attempts from being counted twice. A later settlement for the same (turn, step) replaces the earlier one unless `llm/retry-started` closed that slot. Format migration writes a new `session.vN` generation beside the old files, so each session directory is read from its highest generation only. The format follows DSH's own source and has not yet been checked against a real install.
- Cursor: one dashboard usage event. The payload has no request id, so identity is timestamp, conversation id, model, and the token components; an identical fingerprint repeated within one day gets an occurrence suffix, so parallel calls in the same millisecond are both counted. Events are deltas and are never merged component-wise.
- aicross: the record `id` aicross generates for each dispatch (`aicross:` event key). aicross runs Claude Code, Codex, and pi with session saving disabled, so those calls never reach the agents' own logs; it appends one line per model per dispatch to `<AICROSS_HOME>/usage/<year-month>.jsonl` (schema `aicross-usage/1`) holding four non-overlapping token components, the executing agent, the pi provider, the model, and the project directory, with no task or answer text. Usage is credited to the executing agent, and pi dispatches follow the same provider attribution as pi session logs. Kimi and Antigravity dispatches keep their own sessions and are not written to this file, so nothing is counted twice. Records with another schema version, an unknown agent, or a negative component are counted as unreadable rather than interpreted. Checked on one real dispatch each for Claude Code and Codex (2026-11): the four components sum to the CLI's reported input plus output; the pi path follows the components pi reports in its session logs and has not been checked on a real dispatch.
- Source paths are observations, not event identity, so moving a session into an archive does not duplicate usage.

The local scan covers the desktop app, standalone IDE, and CLI conversation
databases under `~/.gemini/antigravity`, `~/.gemini/antigravity-ide`, and
`~/.gemini/antigravity-cli`. CLI databases are indexed as new sources across
the standard 182-day horizon and use the same model attribution and
`responseId` deduplication as desktop and IDE sessions.

Antigravity reads step timestamps and generation metadata in one read-only SQLite
transaction, so a write between the queries cannot mix two snapshots.
Malformed nested protobuf messages and packed step indices mark the source as
partial while readable retries retain their original positions and event
identities. Missing step timestamps affect coverage only for attempts with
token usage. The output-split self-check treats omitted proto3 components as zero,
including generations with only thinking output.

Local Antigravity source fingerprints also include the length and modification
time of `conversation_summaries.db` and its WAL separately. A summary created or
updated after the conversation was scanned therefore backfills its project even
when the conversation database is unchanged. Missing or removed summaries still
leave usage readable; existing project attribution is retained. Summary SHM
metadata is excluded because readers can change it without changing attribution.
An absent summary WAL and a zero-byte WAL have the same fingerprint: a read-only
SQLite open may create the latter without changing data. Non-empty WAL metadata
still triggers reconciliation independently of the main database's timestamp.
Conversation timestamps continue to determine discovery's retention cutoff.

Workspace attribution accepts the recorded `file:///` URI form only. UNC-like
roots, authorities, raw query or fragment delimiters, backslashes, and raw or
decoded control characters are rejected before selecting the next recorded local
root. Percent-encoded spaces, Unicode, `#`, and `?` remain filename characters;
Windows drive paths must be absolute, while Unix paths retain their leading `/`.
Established project paths are never overwritten. A development build wrote
project labels before the URI validation above landed, and a parser-version
upgrade alone cannot repair a non-NULL label, so the first startup after this
change clears every Antigravity label once and demotes Antigravity sources
below the current parser version; the next scan re-derives the attribution
from the validated summaries. An app setting keys this repair so it runs at
most once per ledger.

WorkBuddy usage comes from session transcripts. The `session_usage.used`
snapshot in `workbuddy.db` can match a single turn's input, including cache
reads. It never adds tokens to the ledger. After pruning, Metrik checks
positive snapshots within the retention period against local WorkBuddy events
by session ID and input count. An unmatched snapshot or unreadable database
marks coverage as partial.

### Replayed history is not new usage

Two sources replay counters that are already ledgered elsewhere. Counting them is the single most expensive class of bug in this system, because the totals stay plausible:

- **Codex fork/subagent and paginated rollouts**: fork/subagent rollouts carry `session_meta.forked_from_id` and replay the parent thread's cumulative `token_count` events before their first `turn_context`; the adapter skips them while still advancing the delta baseline, so the fork's first live delta counts only its own increment. Paginated continuation rollouts carry `session_meta.history_base` without replaying old `token_count` lines, yet their first `total_token_usage` already includes the inherited cumulative total; when that first snapshot carries a valid `last_token_usage` within `total_token_usage`, the adapter records only `last_token_usage`; otherwise the whole snapshot is treated as baseline. Either way the cumulative baseline advances to `total_token_usage`. After a compaction, Codex rewrites `last_token_usage` as a context-size estimate (four zero components, non-zero `total_tokens`), so it is not usage.
- **Kimi** emits both `usageScope: "turn"` (a single turn's delta) and `usageScope: "session"` (the running session total). Only `turn` records are counted.

Primary `usage_event.source_seq` and the `event_extra_source` overflow table allow the same logical event to be seen in more than one source without being counted twice. Progressive Claude usage updates merge component-wise maxima; non-Claude identity collisions still fail hard.

## Token normalization

```text
processed = input_uncached + cache_read + cache_write + output
```

`reasoning_output` is stored as an output sub-detail and is not added again. On Pi, `reasoning` is a subset of `output` in the format itself (verified on 833 local rows where `totalTokens == input + output + cacheRead + cacheWrite`); tokscale's Pi parser reaches the same conclusion.

Codex writes one `token_usage_record` per response that reports usage, and does not copy the parent's records into child threads. Once a rollout contains such a record, the adapter counts each record's `usage` as one request and `token_count` snapshots only advance the cumulative baseline. Remote compaction requests appear only as records and never enter `total_token_usage`. Rollouts written before these records existed use cumulative counters: the adapter records the first snapshot, then positive component deltas. An unchanged cumulative snapshot produces no event. Codex parser revision 10 rescans retained Codex sources.

Claude Code can repeat and progressively update the same assistant message. The adapter groups by message identity and keeps component-wise maxima.

Kimi legacy StatusUpdates carry no scope marker and it is not documented whether they progressively update. The adapter merges them by `message_id` taking component-wise maxima, which is correct either way: true deltas appear once per id, and progressive updates collapse to the final value instead of summing.

## Historical response speed

`usage_event.response_duration_ms` is optional enrichment and stays outside the
event identity and `payload_hash`. Zcode reads `started_at` / `completed_at`
only for rows explicitly marked `status = 'completed'`; absent status columns,
missing endpoints, nonpositive or reversed timestamps retain token usage but
produce no timing. Real local rows confirmed millisecond timestamps and
positive per-request intervals; end timestamps alone also occur on unsuccessful
requests, so they do not establish completion. Zcode parser revision 8 rescans
retained sources to enrich old events without changing counts or identities.
Kimi reads the duration of the `step.end` record that follows a turn's usage
record and carries identical usage: `llmFirstTokenLatencyMs` (request build
plus server time to first token) plus `llmStreamDurationMs`. On 4,328 local
records the two fields equal the sum of their sub-fields within 3 ms, and 4,328
of 4,329 turn usage records pair; a `step.end` whose usage differs, or that has
no timing, leaves the event untimed. Kimi retains each recorded phase separately
and derives total request time only when both phases are present. Explicit
completion reasons must be `end_turn` or `tool_use`. Older `step.end` records
without a reason can still pair by usage. Model summaries show mean first-token
latency, streaming output tokens divided by summed positive stream durations,
and mean total response time for timed requests with output. Each metric counts
its own eligible samples. The gap between the request and `step.end`
timestamps includes later waiting and is excluded. Pi reads
`message.durationMs` on assistant messages that ended with `stop` or `toolUse`
(237 of 237 local calls with usage); errored and aborted calls keep their usage
but carry no timing. Kimi parser revision 10 and Pi revision 9 rescan retained
sources to enrich old events. Hermes rows are cumulative counters. Claude Code
and Codex conversation logs record turn or output-item times rather than one
request.
Other adapters do not guess timing from session duration or adjacent events.

OpenCode 2.3.0 persists request start, first token, stream end and completion
as `created`, `firstToken`, `streamed` and `completed` in one V2 assistant
message. The first-token and stream durations use the corresponding ordered
boundaries. Total request time requires the paired phases and ends at
`streamed`, independently of later settlement. Explicitly completed, successful
steps qualify. Each metric has its own sample count, and stream speed uses only
positive stream duration and generated output. V1 has no request phase timing.

Antigravity records `timeToFirstToken` and `streamingDuration` in
`ChatModelMetadata`. Local CLI records confirmed the phases against the
corresponding step's creation, visibility, and generation-end timestamps.
Timing is attached to the successful attempt with a response ID and output.
After a retry, the final attempt must match the generation's response ID and
earlier attempts must have no output. A total requires both phases.
Exact combinations of response model and model display name identify the Carbon
or Argon planner and Hydrogen worker
for API cost estimation. Generic Gemini Flash worker records retain the route
ID and stay unpriced. Parser revision 12 reconciles retained sources.

Model summaries share one aggregation for snapshots and history reports:
`sum(timed output tokens) * 1000 / sum(response_duration_ms)`, grouped by Agent
and model in the requested period. Only positive output paired with positive
duration contributes, and `response_sample_count` reports that subset. This
duration-weighted response average includes waiting, prefill and reasoning; it
is neither pure generation speed nor live throughput. Imported sync events
carry no timing and cannot dilute or inflate the measured rate. Timing stays
local; the existing sync format is unchanged. Schema upgrades add a nullable
columns in place, preserving old usage. Same-payload rescans enrich timing;
counter merges never pair an older duration with newly increased output.

Claude Code and Codex have a separate, off-by-default path: an explicitly
enabled client exporter sends local OTLP data to a metadata-only decoder, which
writes `response_speed_sample`. The same period/model aggregation combines
these paired timing samples with local-log timing without adding token-usage
events or changing usage totals. Existing external exporters are preserved;
only new requests after client restart can be measured. Samples stay local
and use a 182-day retention window. Claude's request trace enriches the same
sample ID with first-token latency. Codex's mean request duration uses native
sampling spans, keeping Pi timings confined to the existing response average.
See [Response speed collection](response-speed.md)
for setup, supported client formats, request correlation and privacy boundaries.

## Quota

Quota rows are replaced wholesale, never merged, so a window a plan no longer has cannot linger as a stale row:

- **Antigravity**: quotas come from the CLI's documented `statusLine` payload by
  default, with an optional user-initiated `agy usage --json` import in Settings
  (`child_process::Site::AntigravityCliUsage`, tree-managed and bounded by a
  timeout, never run during automatic or steady-state snapshots). Metrik imports
  the hook's local snapshot in its own transaction before the other quota
  sources refresh. The ledger keeps the newest valid snapshot across both CLI
  sources, with bucket IDs normalized to underscore keys and on-demand readings
  labeled `Antigravity CLI (agy usage)` because `agy usage --json` reports no
  account field. Settings shows the last read and imported snapshot timestamps,
  plus the latest local usage scan result.
- **Codex**: `primary` and `secondary` are slots, not window semantics — a plan may carry a weekly window in the `primary` slot and have no `secondary` at all. Windows are classified by `windowDurationMins` (≤ 1440 minutes is a session window, otherwise weekly); the slot name is only a fallback when the duration is absent. A successful `app-server` read replaces the whole Codex row set.
- **Claude**: the statusLine hook file is the zero-credential source. Every platform handles the hook natively inside `metrik --statusline`, invoked directly by Claude Code before desktop initialization; there is no external interpreter dependency. The chained delegate and the absolute quota-file path live in `metrik-statusline.json` metadata; the delegate runs through the platform shell (`cmd.exe` on Windows, `/bin/sh` on Unix) and is force-terminated by process tree/group after a 10-second timeout. Legacy generated hook scripts (`.ps1` on Windows, `.py` on Unix) are migrated to the native entry on startup. Hook percentages outside 0–100 or non-finite values are discarded. An old hook snapshot remains visible as stale until a current sample replaces it; showing or focusing a floating form first runs a quota-only refresh so a newly updated hook file does not wait for the full log scan cadence. If another tool replaces the user-level `statusLine`, retained metadata makes the replacement visible and allows an explicit reinstall that chains the new command; Metrik does not silently reclaim the setting. The opt-in OAuth source (off by default) reads the token Claude Code already stores and queries the official usage endpoint; the token is never persisted, uploaded, or logged. A successful read from either source replaces the whole Claude row set; a failed OAuth read falls back to the hook file rather than to a guess. That token expires within hours and only Claude Code itself renews it — on a real Mac `claude auth status --json` exited 0 reporting a logged-in account while the keychain `expiresAt` stayed ten hours in the past, and `claude auth` exposes no refresh command. Metrik treats local `expiresAt` as a diagnostic hint and lets the server accept or reject the token once after explicit opt-in. It does not spend or write the stored refresh token, since rotation would invalidate the copy Claude Code holds and could log the user out of their own client.
- **Qoder**: Qoder, QoderWork, and Qoder CLI share one account-level Credits quota. The existing dashboard-cookie source reads that one quota only; it does not decrypt CLI credentials. Qoder CLI local telemetry with zero token counters is ignored rather than counted.
- **OpenCode Go**: hangs on the OpenCode card, which also carries OpenCode's local usage. One live GET to the official endpoint using the first `opencode-go` key found among `OPENCODE_GO_API_KEY`, the local OpenCode `auth.json`, and pi `auth.json` — the plan is commonly driven from pi, and both auth files share the same shape and provider name; `percent` is the *used* percentage and is converted to remaining before storage. The response shape comes from a reference implementation and was verified against a real account on 2026-09-19 (readings confirmed accurate).
- **DeepSeek**: the official `user/balance` endpoint returns monetary amounts. The raw `total_balance` number is stored in `remaining_percent` without clamping, and each window key carries its currency (`balance_cny` or `balance_usd`). The frontend renders currency, and balance windows are excluded from low-quota alerts and the macOS widget ring. A key verified and saved in Settings takes precedence and determines the account. In automatic mode, Metrik tries `DEEPSEEK_API_KEY`, then the `deepseek` provider key in OpenCode and pi `auth.json`.
- **Pi**: pi is a harness, not a quota identity — it has no coding plan of its
  own. Its session usage is attributed per provider: GLM Coding Plan providers
  (`zai*`) count under the GLM card, Qwen Token Plan providers under the Qwen
  card, OpenCode Go (`opencode-go`) under the OpenCode card, Kimi Code
  (`kimi-coding`) under the Kimi card, the ChatGPT subscription
  (`openai-codex`) under the Codex card, and direct
  providers (Anthropic, OpenAI, …) stay under Pi. The GLM and OpenCode Go
  quota sources additionally accept the key pi stores in
  `~/.pi/agent/auth.json`, so a pi-only install still shows those quotas on
  their own cards. The Pi card carries local usage only, never a quota.
- **Hermes**: a harness with no coding plan of its own. Agent consumption and
  official plan allowance are separate dimensions. Every row in its
  `session_model_usage` table stays under Hermes regardless of billing route;
  official Kimi, GLM, Codex, and other quota windows remain independent samples
  from their own sources. The Hermes card carries local usage only, never a quota.
- **DeepSeek Harness**: a harness like Pi, attributed per provider route:
  GLM Coding Plan (`zai`, `zai-coding-cn`), Qwen Token Plan, and OpenCode Go
  as for Pi, plus Kimi Code (`kimi-coding`) and the ChatGPT subscription
  (`openai-codex`). DeepSeek's own routes (`deepseek-official`,
  `deepseek-account` platform balance) are pay-as-you-go and stay on the DSH
  card, separate from the DeepSeek balance card. The DSH card carries local
  usage only, never a quota.
- **Cursor**: usage and one quota window, both off until enabled in settings
  (`cursor_usage_enabled`). Per-request tokens come from
  `get-filtered-usage-events` on cursor.com, authenticated with the session
  Cursor stores in `state.vscdb` (`cursorAuth/accessToken`), read for each
  request and never persisted, refreshed, or logged. `inputTokens` is uncached
  input, cache read and cache write are separate, and `outputTokens` is output
  with no reasoning split. The retention window is split into one source per
  UTC day. Past days keep a fixed mtime and are fetched once; today and
  yesterday follow a 15-minute bucket. A day is committed only after every page
  up to the reported total arrived; an unfinished day keeps its pages in memory
  and resumes on the next snapshot. Failures back off (sign-in rejected 1 h,
  rate limit 15 min, other errors 5 min) until the session changes. Dashboard
  usage is account-wide, so sync export skips `cursor` events. The quota is
  `individualUsage.plan` from `GET /api/usage-summary` as one `monthly_cycle`
  window that resets at `billingCycleEnd`; the used share is
  `totalPercentUsed` (already a percentage), else `used / limit`, else the
  enterprise member cap `overall`; an account without a limit has no window.
  Disabling the source deletes its sources, events, and quota rows.
- **Grok Bot**: quota-only (no local per-turn usage — Grok Bot's transcripts
  carry no usage fields; inference is server-side). One account-level credit
  pool shared with SuperGrok and the new Cursor plans, surfaced as a single
  `seven_day` window from `GetSandUsageStatus` on api2.cursor.sh — the same
  endpoint the desktop app itself uses, verified read-only on a real Windows
  install (2026-10): the endpoint checks only the Bearer token. Off by default;
  after opt-in, the access token Grok Bot stores under Electron `safeStorage`
  is decrypted per request (`Local State` DPAPI key + `v10` AES-256-GCM
  ciphertext) and used in memory for exactly one request — never refreshed,
  persisted, logged, or synced. Grok Bot refreshes the token itself while
  running; if it is rejected, the read fails loudly. Windows-only until the
  macOS keychain and Linux keyring variants of safeStorage are implemented.
  Disabling the source deletes its quota rows.
- **Qwen**: removed. The Bailian personal Token Plan exposes its quota only
  behind the console's interactive login; its cookie stopped working within
  days on a real account, and the product has no programmable quota API
  (official OpenAPI surface checked 2026-08). The Qwen card carries local
  usage attributed from pi sessions only; rows written by older versions are
  cleaned up by the unmanaged-row prune.
- A window whose reset time has passed without fresh data renders as `--`, not as its last known percentage.

Claude OAuth usage parsing accepts both flat windows and `limits[]`. Explicit
session/weekly classifications supply total windows; model scopes supply model
windows. An inactive array entry removes its matching flat window. Percentages
retain their reported 0–100 unit, including fractional values below 1; invalid
or missing values never become zero usage. Unknown surface scopes are skipped.

Low-quota notifications run after `usage_snapshot` produces its official window
views, under the shared scan lock. A local `app_setting` switch defaults to off;
per-agent and account notification state persists in the same local settings table. Stale,
expired, unavailable, and estimated windows cannot trigger notifications. The
native notification plugin delivers messages without adding another polling loop.
Codex reset-credit queries reuse `account/rateLimits/read` and expose only the
reported count and earliest known available-credit expiry; credit IDs and raw
responses stay out of presentation and storage.

`metrik --quota-json [database-path]` reads the same persisted windows through a
`SQLITE_OPEN_READ_ONLY` connection (no schema check, no scan lock, no network)
and prints them as a `schemaVersion`-tagged JSON document for external tools.
It reuses `load_visible_agent_quota_windows`, so the CLI, the widget, and the
desktop UI always render one identical window set for the same ledger —
including the kimi/kimiwork merge and balance windows marked as amounts. It is
an observer, not a refresher: the desktop app stays the only writer, and a
missing or unreadable ledger is a stderr message with a non-zero exit code.

## Storage

- `scan_source`: compact integer `source_seq`, local locator, file state, parser version, and covered time horizon
- `usage_event`: integer primary key, unique `(adapter_id, event_key)` natural identity, primary `source_seq`, and normalized immutable usage facts (including the project working directory when the source reports one)
- `event_extra_source`: `WITHOUT ROWID` overflow relation for the rare logical events observed by more than one local source
- `quota_snapshot`: latest official quota per rolling window. `remaining_percent`
  holds percentages (0–100) for window quotas and raw money amounts (≥ 0, may
  exceed 100) for `balance_*` windows; ledgers created before the balance
  contract carry a stricter percent-only CHECK and are rebuilt on upgrade —
  the table is wholesale-replaced derived data, so only one stale quota round
  is lost.

SQLite runs in WAL mode with `auto_vacuum = INCREMENTAL` under the operating system's local application-data directory; upgrading a v1 ledger compacts `event_observation`, `event_id`, and `payload_hash` in place and runs a one-time `VACUUM` to reclaim accumulated freelist pages, while daily retention pruning runs bounded `incremental_vacuum`. Source replacement and observation updates are transactional. The shared `PARSER_VERSION` is currently 7, with Codex using parser version 10 to count per-response usage records, Pi using 9 (8 moved Kimi Code and ChatGPT subscription usage to their own cards, 9 backfills request timing), Kimi using 10 to retain first-token and stream timing, Hermes using 8 so all of its usage returns to the executing agent rather than its billing-route cards, Zcode using 8 to backfill completed-response timing, OpenCode using 8 to read V2 request phases, and Antigravity using 12 to read recorded phases and identify documented Orchestrator models. Version changes force retained-history reconciliation.

`usage_event.project_path` records the working directory an event happened in, so usage can be grouped by project as well as by session. Optional columns like it are added with `ALTER TABLE` and stay out of the required-column check: listing one there would classify every existing ledger as incompatible and rebuild it, when the column simply reads NULL until the next scan. The path is deliberately **not** part of the conflict-check payload — it is attribution, not a measured quantity, and comparing it would make the same event collide after a parser upgrade on non-mergeable adapters. Backfill is therefore its own write: a rescan fills the column when it is NULL and never overwrites a value already there, because where usage happened is settled fact.

How raw directories become displayed *projects* is a query-layer concern (`projects.rs`), never written into events. User rules live in one `app_setting` row: registered project roots absorb their subdirectories, hidden prefixes drop out of the project list, and edits take effect on the next read with no rescan. Unmatched paths fall back to the nearest `.git` ancestor (a worktree's `.git` file counts) and finally to the raw directory; the home directory itself, home-level dot-directories, Downloads, and the system temp directory are built-in non-projects, though a registered root overrides them because the most specific rule wins. Prefix matching is byte-wise and segment-aligned — Chinese directory names made char-boundary slicing panic, and `D:/work/usa` must not match `D:/work/usage` — and case-insensitive on Windows and macOS (NTFS and default APFS are case-insensitive; Linux stays case-sensitive). Hidden usage is reported as an explicit count, not folded into an "other" project.

The scanner reuses a source when its fingerprint and parser version match and `scan_source.coverage_start_ms` covers the retention window. Switching from Today to 7 or 30 days preserves that coverage. The queue prioritizes in-progress parses, then modification time within each group. When `PARSE_BUDGET` expires, `indexing.pending` tells the UI how many sources still need work.

Per-source work must stay proportional to that source, never to the size of the ledger. Single-source events carry `usage_event.source_seq` inline without junction-table rows; replacing a source detaches its indexed `source_seq` pointers (`idx_usage_event_source_seq` and `idx_event_extra_source_seq`), promotes any secondary source from `event_extra_source`, and checks orphan deletion only against the event ids detached by that source.

Read-only queries (report, session stream) open the database with `SQLITE_OPEN_READ_ONLY` and skip `ensure_schema`. Running the schema check would issue `PRAGMA user_version` — a write — which blocks behind the scanner's writer and stalls those pages. On upgrade from the earlier Windows layout, the legacy Roaming database and SQLite sidecars are staged and copied only when no local database exists; legacy files are retained.

Migration conflicts fall back to a separately named recovery ledger without overwriting either side. If application-data path resolution and recovery reservation both fail, startup selects a unique temporary ledger path so the window can still open; an unwritable temporary directory then degrades the data command to the UI's explicit unavailable state instead of aborting setup.

Adapter diagnostics store only skipped-line counts in `scan_source.last_error`, never source content. A persisted diagnostic survives unchanged-file skips, so a partially read source cannot silently return to `exact` without a successful rescan.

`PRAGMA user_version` and required-column checks guard the SQLite schema. A compatible unversioned database is adopted in place; an incompatible early schema is rebuilt as a derived cache while the Agent source logs remain untouched; a database from a newer unsupported application version is refused rather than downgraded.

## Adapter boundary

Every future adapter implements:

```rust
trait AgentAdapter {
    fn id(&self) -> &'static str;
    fn discover(&self, cutoff_ms: i64) -> Vec<SourceCandidate>;
    fn parse(&self, candidate: &SourceCandidate, cutoff_ms: i64)
        -> anyhow::Result<ParsedScan>;
}
```

The current test suite covers cumulative Codex deltas, fork replay, Claude progressive updates and cross-session identity, Kimi turn/session scoping and legacy merging, quota window classification by duration, source rewrites, narrow-coverage preservation, malformed/unreadable lines, quota freshness, time buckets, timeout cleanup, and database migration. Future adapters must add their own fixtures for identity, partial input, time boundaries, and cache-token semantics before being enabled.

An adapter is only trustworthy once its field *semantics* are confirmed against real data, not just its field names. Both classes of bug this codebase has hit — Codex fork replay counted as new usage, and a weekly quota window labeled as a five-hour one — came from assuming a plausible meaning for a field that the source defines differently. When a source cannot be observed on a real machine, prefer leaving the agent unimplemented over shipping a parser whose numbers look right.

Reading another project's parser does not substitute for that confirmation. Competitors reliably tell you *where the logs are* and *what the fields are called* — those are facts. They are not reliable about what a field *means*: the widely used `tokscale` assumes `output_tokens` excludes reasoning tokens and adds them separately, which 112,386 readings across 654 local Codex sessions disprove (`total_tokens == input_tokens + output_tokens` in every one, never `+ reasoning`). Projects that share such a dependency are wrong together, so agreement between several of them is not verification.

### Accounting self-check

Where a source reports its own total, `TokenVector::disagrees_with_reported_total` compares it against the components we derived. A mismatch increments `ScanDiagnostics::total_mismatches`, which marks that source incomplete and states in the sources drawer that the displayed numbers may be wrong. This exists because a misread field does not crash — it produces a plausible wrong number that nobody notices. The check converts that silent failure into a visible one, which is what makes it defensible to add adapters based on formats we have not exercised ourselves.

## Runtime boundary

- Compact mode refreshes every five minutes while visible; expanded mode refreshes every minute. While `indexing.pending > 0` the UI polls every 400 ms instead, so each snapshot spends another `PARSE_BUDGET` on the backlog until it is drained. Returning to the window triggers a refresh. A hidden window also keeps the five-minute cadence while the Windows tray quota badge is enabled, because the taskbar number must not freeze.
- One in-flight request is allowed from the UI; duplicate period requests are coalesced. The Rust scan remains serialized by one lock.
- A desktop single-instance guard focuses the existing window instead of starting a second scanner.
- Unchanged files are cheap metadata checks. Codex JSONL files can now pause between records and resume the same file on the next snapshot, using a bounded reader so append-only growth is ingested after the captured prefix completes. Truncation or same-size rewrite restarts parsing. Claude Code session files of 8 MiB or more keep their accumulated per-message state in memory after a parse (up to eight files, least recently used evicted); when such a file grows and the 64 bytes before the last consumed line end are unchanged, only the appended bytes are read. A 200 MB local session reparses in about 100 ms in a release build, and resuming after a 2 MB append takes about 17 ms. A trailing partial line is read tentatively without advancing the offset, which is safe because per-message accumulation is idempotent. Other adapters still budget between files, so a single very large source can still overrun one snapshot.
- SQLite sources hash the database and nonempty WAL sizes and modification times separately into the existing `observed_size` cache field. Shared-memory indices and empty or absent WAL files do not count as data changes. This detects same-size WAL rewrites even when the database timestamp is ahead; the maximum data-file modification time still controls discovery cutoff and scan ordering.
- Tauri does not remove the platform webview cost: WebView2/WebKit/WebKitGTK dominates resident memory relative to the Rust process.
- Child processes are a budgeted resource, because the refresh cadence multiplies any per-snapshot spawn. Production code starts them only through `child_process`, where every call site is a registered `Site` (a source-scan test rejects bypasses). After the first snapshot, steady-state snapshots must start none: each source throttles across snapshots (quota TTLs, the Antigravity endpoint cache), and CI enforces this with the ignored `steady_state_snapshots_start_no_child_processes` test. Windows discovery uses native process and TCP-table APIs rather than PowerShell or netstat, nothing is spawned while the session is ending, and the Codex probe runs in a kill-on-close job object so its descendants cannot outlive it.

## Interface language

The UI ships in Simplified Chinese (`zh`) and English (`en`). The setting is
`auto` (default), `zh`, or `en`, stored in the `app_setting` row `ui_language`.
`auto` resolves to `zh` when the primary subtag of the system locale is `zh` and
to `en` otherwise, including `C`, `POSIX`, empty, and unreadable locales. On
Linux the locale is the first non-empty of `LC_ALL`, `LC_MESSAGES`, `LANG`;
elsewhere it is the system UI language (`sys-locale`).

The backend is the single authority (`src-tauri/src/i18n.rs`). Setup resolves
the effective language from the ledger before the tray, the macOS menu bar, or
any notification is built. Every window calls `ui_language` in `main.jsx`
before its first render, so no window paints the other language first.
`set_ui_language` persists a new setting, updates the tray and menu-bar item
text in place, and emits `metrik://ui-language` with `{ setting, language }`;
every window re-renders from the root without remounting. The browser preview
has no backend: `?lang=zh|en` forces a language, otherwise a `metrik:language`
localStorage override, otherwise `navigator.language`.

### Rules for UI text

Frontend (`src/i18n.js`):

- The Chinese source text is the key. Wrap it in `t()`:
  `<h2>{t("额度提醒")}</h2>`, `aria-label={t("界面语言")}`. In `zh`, `t()`
  returns the key itself, so the Chinese UI is unchanged by construction.
- Put the English text in `src/locales/en.js` under the exact Chinese key.
  Interpolate with named placeholders, `t("{count} 张", { count })`; a plain
  English value keeps the key's placeholder names. Use a function value,
  `({ count }) => …`, when plural or word order differs. When one Chinese text
  needs two English renderings, pass a `context` param and branch on it in a
  function value: `t("关闭", { context: "toggle" })` is "Turn off", plain
  `t("关闭")` is "Close".
- Never build Chinese UI text with `${}` template literals or string
  concatenation. Keep labels in module-level tables in Chinese and call
  `t(option.label)` at render time, never at module load. Store the Chinese
  source text in component state and translate at render, so a language switch
  also updates messages already on screen. A `useMemo` that produces visible
  text must list `useLanguage()` in its dependencies.
- Format numbers and dates with `formatNumber`, `formatDateTime`, `formatDate`,
  and `formatTime`, which follow the effective language (`zh-CN` / `en-US`);
  do not hard-code a locale tag.
- `src/i18n.test.js` lists the converted files. In them every string literal
  containing CJK characters needs an English entry, and CJK JSX text, CJK JSX
  attribute literals, and CJK inside `${}` template literals are rejected.
  Add a file to `CONVERTED_FILES` once it is converted.
- Exempt: comments, and literals marked with an `i18n-ignore` comment at the
  end of the line or on the line above. Use the mark only for Chinese that is
  not translated UI text, such as a language's own name or text matched against
  data.

Backend (`src-tauri/src/i18n.rs`):

- Write user-visible text as both languages at the call site:
  `i18n::tr!("显示 / 隐藏", "Show / hide")` returns a `String` in the current
  language; `i18n::tr_in!(lang, …)` takes an explicit language for pure
  functions and tests. Both strings are `format!` templates with inline
  captured arguments, `i18n::tr!("剩余 {percent}%", "{percent}% left")`. The
  Chinese string stays byte-identical to the text it replaces.
- Text kept in a long-lived native object (a menu item) must be refreshed from
  `set_ui_language`; text produced per call (notifications, command errors)
  picks up the new language on its next call.
- Not UI text, and never translated: log output (`eprintln!`), anything
  persisted to SQLite or files, provider API fields and responses, and strings
  matched against agent logs or another program's output.

The macOS WidgetKit extension is not localized by this mechanism.

## Device sync

Sync is opt-in and uses a shared folder the user chooses; there is no cloud
service, and the local application remains fully useful while offline.

- Each device writes one `metrik-usage-<deviceId>.json` holding the last 30
  days of derived events: event ID, agent, timestamp, and processed tokens.
  Models, paths, prompts, output, and credentials are excluded, as are
  account-wide Cursor events.
- The file is plain JSON; its confidentiality is that of the shared folder.
- Export and import run at most every five minutes. A device's rows are
  replaced wholesale when its export timestamp changes.
- Event IDs are deterministic across devices. An event that is also in the
  local ledger, or that several devices exported, is counted once.

## Request pricing and bounded Codex scans

Codex stores request input counts from each `token_usage_record`. For rollouts
without records, they are stored only when `last_token_usage` agrees with the
cumulative delta. This metadata does not change event identity or token
totals. Supported OpenAI models use published long-context rates above
272,000 input tokens. Grok 4.6 and 4.7 use API long-context rates above
200,000 input tokens. Missing request size uses the base rate. Fast pricing is
not inferred from model names or arbitrary log text. Synced events currently
lack request-size metadata and retain base pricing.

Codex parsing checks the refresh deadline between JSONL records and retains one
in-memory checkpoint, including the cumulative baseline and fork state. A pending
source is prioritized on the next refresh. Only a complete captured file prefix
is committed; append-only growth is handled on a later refresh. Truncation or a
same-size rewrite restarts parsing. Other adapters retain per-file budgeting.

Codex and Claude quota caches and notification episodes include the local account
identity digest. Results arriving after an observed account or settings change
are discarded. An account change clears prior account quota rows; older local
fallback samples cannot restore them. Quota replacement is transactional.
