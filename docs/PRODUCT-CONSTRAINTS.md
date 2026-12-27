# Metrik product constraints

These are public, durable constraints that affect product correctness. They
apply to every implementation regardless of which tool or contributor makes the
change.

## Data truth and privacy

- Official quota, locally parsed usage, and estimated cost are different facts.
  Keep them visibly separate and never present an estimate as official billing.
- Antigravity quota comes from the official CLI (`statusLine` hook snapshots by
  default, plus an explicit user-triggered `agy usage --json` query in Settings
  for Desktop-only sessions where no interactive CLI terminal is open). Because
  `agy usage --json` exposes no account identifier, on-demand CLI readings are
  labeled separately as `Antigravity CLI (agy usage)` rather than merged into an
  assumed Desktop account identity, never run in background polling, and retain
  the last successful snapshot on failure. Desktop and IDE conversation records
  provide token history.
- Antigravity's local quota import completes independently of other providers.
  Data sources shows the last import and usage scan results. Copyable diagnostics
  contain status, timestamps, and counts, with no source paths or account details.
- Cost estimation prices only models that can still appear in logs within the
  182-day parse horizon. Generations superseded before that horizon are pruned
  from the pricing table at generation time and reported as unpriced; a rescan
  never re-prices them. The pricing table is a rate card for the scan window,
  not a historical archive.
- Never synthesize a comparison curve or replace a failed desktop read with demo
  numbers. Missing and stale data must be labeled explicitly.
- Claude Code and Codex response-speed collection is off by default and requires
  explicit opt-in for each client; it must preserve existing external exporters,
  pair timing and output tokens from the same request, never duplicate token
  usage, and never estimate or backfill unmeasured history.
- Manual refresh requests `usage_snapshot` with `force: true`, bypassing quota
  TTL caches. A failed refresh retains the last rows and marks them stale; it
  never clears them silently within the same account. An observed account
  change clears the previous account’s quota until current data is available.
- Low-quota system notifications are opt-in and use the existing 15% remaining
  threshold. Only fresh, available official windows are eligible. Each agent and account's
  continuous low-quota episode produces one notification; after recovery,
  notifications remain at least six hours apart. Notification state is local
  and persists across windows and restarts. Checks follow existing snapshot
  refreshes, including existing tray-badge refreshes when enabled; notifications
  introduce no additional background quota polling.
- Codex reset credits are queried manually through the local app-server's
  read-only rate-limit method. Missing counts remain unavailable, and an
  incomplete detail list never replaces the official available count. Displayed
  expiry is the earliest known expiry, not a guarantee of complete coverage.
- The data-source drawer is operational UI, not a parser report. It shows a
  short source status by default. When local data is incomplete it offers a
  visible rescan that rebuilds only Metrik's derived index and never changes
  Agent logs; if the same adapter mismatch remains, the UI says that an app
  update may still be required instead of claiming the rescan repaired it.
- Background collection follows the union of Agent selections in the widget,
  menu bar and manually configured quota strip. An automatic strip displays
  available quotas from the selected Agents. With every selection for an
  Agent cleared, its local log scan and quota refresh pause. Indexed history
  remains within the normal retention window. Usage read from an enabled
  harness stays attributed to its billing identity.
- A DeepSeek API key verified and saved in Settings specifies the account used
  for balance queries. The key is stored separately in local app data and stays
  out of the ledger and sync. Clearing it resumes automatic credential discovery.
- Metrik is local-first. Optional multi-device sync must not upload prompts,
  conversation text, credentials, or raw tool output.
- The `--quota-json` CLI is a read-only observer of the ledger: it reports the
  windows the app last persisted, never scans logs, never fetches from
  providers, and never takes the scan lock — the desktop app remains the only
  writer. The JSON carries derived quota metadata only (no credentials, no raw
  provider responses, no source paths), is versioned by `schemaVersion`, and
  marks money-balance windows as `kind: "balance"` so consumers never render a
  balance amount as a percentage.
- The compact widget prioritizes per-agent official quota windows, including
  remaining percentage and reset countdown. Token analytics belong in the
  expanded view.
- Compact rows and strip cells have room for one number, and it answers "can I
  use this agent right now". Normally that is the shortest window (five-hour, or
  the first ranked window for agents that have no five-hour limit); when an
  agent exposes multiple parallel pools at that same shortest tier (such as
  Antigravity's `3p_5h` and `gemini_5h`), the pool with the lowest remaining
  percentage represents the tier so an unused 100% pool does not mask active
  consumption. When any window drops to the low-quota threshold, that window
  takes over the row, because an exhausted weekly budget blocks the agent no
  matter how full the session window looks. A reading whose reset moment has
  already passed describes a finished cycle and is never used as the current
  value.
- Money balances are amounts, not quota windows, so they never participate in
  the low-quota takeover above. The strip's fixed cross-axis width only fits a
  short number, so strip cells render balances compactly: at most one decimal
  at a slightly smaller type step, keeping the currency symbol. The compact
  widget, expanded view, detail cards, and screen-reader labels always state
  the full amount; the strip stays glanceable, not authoritative.
- Claude's zero-credential `statusLine` hook is the default quota source. A
  hook snapshot older than 15 minutes remains visible but is explicitly stale;
  it must not become indistinguishable from a fresh reading. Showing or
  focusing a floating form refreshes quota sources without waiting for a full
  agent-log scan.
  Percentages outside 0–100 and non-finite values are invalid, not values to
  clamp into a plausible range.
- Another tool may replace Claude Code's single user-level `statusLine` field.
  Metrik reports that replacement and offers an explicit reinstall that chains
  the new command; it does not silently overwrite or continuously reclaim the
  setting. Project-level Claude settings may still override the user setting.
- Claude OAuth quota access remains an off-by-default, explicit backup. It may
  read the access token Claude Code already stores, but never refreshes, writes,
  uploads, or logs credentials. Local token expiry is only a hint; after opt-in,
  the server gets one chance to accept or reject it. Automatic reads use a
  five-minute freshness interval, while manual refresh still bypasses the TTL.
  Settings separates local CLI sign-in credential detection from direct usage
  endpoint status: HTTP 403 is reported as direct usage endpoint rejection
  rather than missing sign-in, a failed refresh never downgrades a fresher
  persisted snapshot to an older hook file or clears the recorded error during
  empty-cache backoff, and quota cards surface each window's source, last
  successful collection timestamp, and the latest direct refresh failure note.

- Usage is grouped by project only from the working directory the source itself
  records (`cwd`, or the session-to-directory mapping the agent maintains). Never
  infer a project from a log path, a session title, or a workspace ID that has no
  mapping to a real directory. Usage from a source that reports no directory is
  counted as unattributed and shown as such; it is never folded into a project or
  into an "other" bucket.

## Agent and adapter behavior

- New data sources use the adapter contract. Source-specific parsing must not
  leak into storage or presentation contracts.
- Gemini CLI is explicitly outside the supported scope.
- Kimi Code and Kimi Work are one visible agent and one quota identity: show
  only `Kimi`. Their credential sources stay separate internally, while
  duplicate official windows keep the fresher reliable sample. Usage from both
  is collected under the same `Kimi` counter: Kimi Work embeds the same
  kimi-code kernel and writes the same wire.jsonl under its daimon runtime
  home, with project attribution from its session index. The monthly OMNI
  cycle remains visible; gift and booster balances remain hidden.
- WorkBuddy reads official credits only with an existing plaintext sign-in
  token. If only an encrypted token is available, explain the limitation
  without decrypting it. Local usage stays independent of sign-in format.
- Qoder, QoderWork, and Qoder CLI are one visible `Qoder` quota identity.
  Their account-level Credits are shared, so they must never create separate
  agent counters or be summed. Qoder CLI's local telemetry is not a token
  source when it reports zero counters.
- Qoder Credits and the Bailian personal Token Plan are separate
  account-level products from the same vendor group: different plans,
  accounts, and hosts. Never merge, sum, or cross-fill their windows or
  credentials. Metrik does not fetch a quota for the Bailian personal Token
  Plan (shown as `Qwen`): its only source is the console's interactive login
  state, whose cookies stopped working within days on a real account, and the
  product exposes no programmable quota API. The Qwen card carries locally
  attributed usage only, like the Pi card.
- Pi is a harness, not a quota identity: it has no coding plan of its own.
  Its session usage is attributed by provider — GLM Coding Plan providers to
  the GLM card, Qwen Token Plan providers to the Qwen card, OpenCode Go to the
  OpenCode card, Kimi Code to the Kimi card, the ChatGPT subscription
  (`openai-codex`) to the Codex card, and direct providers (Anthropic,
  OpenAI, …) to the Pi card. The Pi card therefore carries local
  usage only and never a quota; the GLM quota source additionally accepts the
  key pi stores so a pi-only install still shows the GLM quota on the GLM
  card.
- Hermes (Nous Research's agent CLI) is a harness with no coding plan of its
  own. Agent consumption and official plan allowance are separate dimensions:
  every token Hermes records stays under the Hermes card regardless of the
  upstream billing route, while official Kimi, GLM, Codex, and other quota
  windows remain independent observations from their own sources. Never move
  Hermes usage onto a plan card or use a plan's quota as Hermes usage. The
  Hermes card carries local usage only and never a quota.
- DeepSeek Harness is a harness like Pi: usage on a coding-plan route (GLM
  Coding Plan, Kimi Code, Qwen Token Plan, OpenCode Go, ChatGPT subscription)
  goes to that plan's card, and DeepSeek API or platform-balance usage stays
  on the DSH card. It never feeds the DeepSeek card, which shows the official
  balance only, and the DSH card never carries a quota.
- aicross is a dispatcher, not an agent: it has no card. Usage from its
  dispatches belongs to the agent that ran them. Dispatches whose sessions
  aicross disables (Claude Code, Codex, pi) are read from the usage records
  aicross writes; dispatches that keep their own session logs are counted from
  those logs only. The data-source drawer lists the aicross source only when
  such records exist.
- Cursor carries usage and one quota window: the remaining plan allowance for
  the current billing cycle. Local bubble `tokenCount` values are mostly zero
  and are not a source. Both come from the cursor.com dashboard, so they are
  off by default and start only after the user enables them in settings;
  disabling stops the requests and deletes the fetched Cursor usage and quota. The session Cursor stored in `state.vscdb` is read for
  each request and kept in memory only. Dashboard usage is account-wide, so it
  is never exported through multi-device sync. It carries no working
  directory; do not infer a project from a conversation id.
- Grok Bot is quota-only and shares one account-level credit pool with
  SuperGrok and the new Cursor plans; the pool is read as one weekly window
  and must never be summed with or cross-filled into the Grok CLI card's
  snapshot. Its source is off by default. After opt-in it decrypts the
  credentials Grok Bot itself stores (Windows safeStorage) per request and
  uses them in memory for one read-only query — never refreshed, persisted,
  logged, or synced. Per-turn Grok Bot usage does not exist locally and is
  shown as unavailable, never estimated from the pool. Disabling the source
  stops the queries and deletes its quota rows.
- Do not expose credentials or raw provider responses through UI, logs, storage,
  sync, fixtures, or diagnostics.

## Language

- The UI is available in Simplified Chinese and English. The default setting
  follows the system: a system locale whose primary language is Chinese shows
  Chinese, and every other or unknown locale shows English. The user can pick
  either language in settings.
- A language change applies immediately to every open window, the tray or
  menu-bar menu, and later notifications, without a restart. No window renders
  in the other language before switching.
- The language option names the two languages in their own language
  (`简体中文`, `English`). Agent and product names are never translated.

## Platform forms

- The expanded main panel uses a geometric sans-serif (`Geist Variable`) Bento
  dashboard layout (defaulting to the dark Bento theme until the user picks a
  theme), consolidating the Agent pill filter, usage trend with inline token
  composition, horizontal bucketed cost strip, and 26-week activity heatmap
  while keeping official quota, locally parsed usage, and estimated cost in
  visibly separate Bento cards. Metrik should feel restrained and
  platform-native through typography, material depth, spacing, and motion
  without imitating Apple branding or proprietary screens.
- The default desktop form is a compact approximately 380 × 440 widget. The
  title bar has a shortcut to the main panel. Both quota strip orientations
  offer the shortcut inside their controls menu, whose entry is visible when
  the strip is interactive. Pinning is opt-in.
- Platform-specific forms use Tauri's compile-time platform signal. A release
  must test that the native signal overrides a conflicting WebView user agent.

### Windows

- Windows builds, releases, and in-app updates ship only the per-user NSIS
  installer (`*_x64-setup.exe`); `src-tauri/tauri.windows.conf.json` and the
  release workflow both disable MSI bundling. The update manifest exposes both
  `windows-x86_64-nsis` and the generic `windows-x86_64` fallback pointing to
  the NSIS installer so existing NSIS installations upgrade in place without UAC
  or `msiexec.exe`. Earlier MSI installations download the NSIS installer
  through `windows-x86_64`: Tauri's NSIS template invokes the legacy MSI
  `UninstallString` once to remove `C:\Program Files\Metrik`, then launches the
  new per-user binary directly via NSIS `RunAsUser` (without `msiexec`
  `RedirectionGuard`), and refreshes enabled statusLine hook commands and
  Windows autostart entries to the running binary on startup.

- Compact transparency comes from the window's creation-time per-pixel alpha, so
  the real desktop, its icons, and any window behind Metrik show through. Do not
  simulate glass by lowering only Metrik's own background opacity, and do not
  switch DWM materials at runtime. See `WINDOWS-GLASS-IMPLEMENTATION.md`.
- The compact and strip glass offers three user-selectable tints: a dark HUD
  tint (default), a bright white frost with dark content, and an unblurred
  crystal clear tint with a fine `1px` top-bright-to-bottom-soft white edge
  highlight. The clear tint additionally lets the user pick the text colour
  (white text by default, riding on a near-clear white tint from `0.015` to
  `0.22` with a soft contrast shadow; or dark text on a sheer light backing
  from `0.04` to `0.44` for bright wallpapers).
  All tints honor the glass-density slider; the choice is a Windows-only setting
  because the macOS panel material follows the system.
- Expanded mode remains opaque and owns its light/dark theme independently.
- Compact card (`main`), quota strip (`strip`), and main panel (`expanded`) are
  independent windows that can be shown or hidden individually via tray menu
  checkmarks and settings checkboxes. Opening the main panel never hides the
  compact card or quota strip, and appearance/scale changes apply live across
  windows. Each floating surface remembers its own position independently.
- On Windows, the backend SQLite `app_setting` table is the single authoritative
  store for which floating surfaces (`compact`, `strip`) start visible across
  restarts and updates. Only explicit user actions (tray menu checkmarks,
  settings checkboxes, and the compact card's close button) persist that choice,
  and all four combinations—including tray-only (`compact: false, strip: false`)
  —are preserved once persisted. External `WM_CLOSE` / `CloseRequested` events
  (such as installer shutdown, `taskkill`, or `Alt+F4`) hide the window for the
  current session without overwriting the saved startup preference. On first
  upgrade from legacy `localStorage` keys, missing fields fill from legacy
  `viewMode` and an ambiguous legacy `false/false` pair uses legacy `viewMode`
  as a recovery hint before committing to SQLite. Floating reveal decisions are
  evaluated natively in Rust at the point of showing so late hides cannot be
  overridden by an in-flight startup resize.
- A single left click on the tray icon opens the main panel or brings it to
  the foreground. Right click opens the tray menu. Both a left click and the
  menu's "Main panel" action can open the panel when all surfaces are hidden.
- Pinning and position lock apply only to compact and strip. Entering expanded
  mode always drops always-on-top and provides no pin control.
- Strip resizing preserves the screen edge it is flush to. Fully off-screen
  positions recover to the center and must never be persisted.
- Edge auto-hide is opt-in (off by default). When enabled, unpinned compact and
  strip forms dock to any work-area edge, auto-hide after pointer exit, and
  reveal after a short dwell inside the outer `2 CSS px` edge band. Pinning
  immediately keeps the complete form visible. Horizontal and vertical strip
  placements are remembered independently.
- On Windows, hovering an Agent in the vertical strip opens its complete
  official-quota windows in a dedicated non-activating, click-through
  (`WS_EX_TRANSPARENT`) companion popup window (`strip-detail`) positioned
  beside the strip inside the monitor work area. The vertical strip window
  itself never resizes or moves on hover, so underlying windows stay uncovered
  and clickable. On Linux, hovering an Agent in the unpinned vertical strip
  opens the detail bubble inside a temporary transparent berth scoped to the
  rail bounds; the berth expands away from the nearest screen edge under X11 or
  toward the window-local right under Wayland, and leaving the settled rail
  restores the exact prior window size and, when exposed, position. Linux
  pinned read-only hover behavior remains authoritative and never opens the
  detail bubble.
- The horizontal strip stays glance-only. It shares the vertical strip's glass
  surface and compact grouping, but does not use a native multiline tooltip or
  grow into the vertical strip's detail-card berth.
- Floating-form size uses the destination monitor's DPI. Compact and strip
  reassert size from native DPI-change payloads, and window mutations are
  serialized so stale resizes cannot overwrite corrections.
- The rendered CSS viewport is the final sizing authority for Windows floating
  forms. After native resize, compact and strip restore their configured zoom
  and verify the viewport. Transient resize measurements must never redefine
  that zoom, and hover expansion only changes native size and position.
  Floating dimensions are bounded by the monitor work area; overflowing strip
  content remains scrollable at the selected scale.
- Strip window size is measured from rendered content. Constants may seed the
  first frame but are not the source of truth.
- The notification-area icon can become a quota badge: while the setting is on,
  the tray icon shows the remaining percentage of the first agent in the widget
  list instead of the app mark. The number follows the compact-row rule
  (tightest window), shows `--` when no reliable quota exists, colors stale
  readings, and the tooltip names the agent and exact value. A hidden window
  keeps refreshing at the compact cadence so the badge never freezes; turning
  the setting off restores the default app icon.
- Compact and strip have independent continuous UI scales in the range
  0.75–2.0, applied live from settings sliders or by dragging the hover resize
  handle on unpinned floating surfaces (keeping native `resizable: false` on
  Windows so transparent glass and proportional zoom stay intact). Main panel
  mode is freely resizable and keeps webview zoom at 1.

### macOS

- Compact mode is a native menu-bar panel that follows current system
  appearance and material. It is not a floating Windows-style strip.
- The optional desktop component is a native WidgetKit extension embedded at
  `Metrik.app/Contents/PlugIns/MetrikWidget.appex`; shipping only its source or
  a standalone preview host does not count as releasing the feature.
- The containing app and embedded WidgetKit extension use the same
  `CFBundleVersion` and release version. Production builds never assign a
  per-build timestamp only to the extension: WidgetKit validates the archived
  bundle stub against LaunchServices before accepting a refreshed timeline.
  Release packaging must reject a version mismatch.
- The WidgetKit snapshot follows the user's compact-widget Agent selection and
  order exactly. Large widgets use a density-responsive grid for every selected
  Agent rather than a fixed six-item slice, and cold startup must not replace a
  saved selection with the full registry.
- Timeline reloads are budgeted by WidgetKit at the app level, so snapshot
  publishing never calls `reloadTimelines`: routine freshness comes from the
  five-minute timeline policy, and explicit reloads fire only on a user Agent
  selection change and once per app launch. Burning the budget on polling
  freezes the widget on a stale snapshot.
- Gallery placeholders may use illustrative data, but an installed production
  widget whose shared snapshot is unavailable renders an explicit empty state;
  it never presents the six-Agent gallery preview as live user data.
- WidgetKit owns desktop material, corner shape, placement, tint mode, and
  accessibility adaptations. Metrik does not paint a second outer card or
  expose an opacity slider for the system widget.
- The host and extension share only a compact sanitised snapshot through the
  Widget extension's sandbox preferences. It contains derived totals and quota
  metadata, never prompts, responses, credentials, or raw source paths. The
  unsandboxed host delegates all shared-data writes to a sandboxed signed
  publisher. For ad-hoc local
  builds, the publisher embeds the Widget extension's bundle identifier and
  both use standard `UserDefaults` in that extension container; App Groups are
  not reliable without a signing TeamIdentifier on macOS 26. Neither process
  opens a raw shared-container file.
  A sandboxed standalone helper must embed an Info.plist (`__info_plist`
  section with a bundle identifier); a bare binary crashes in libsecinit
  before `main()` and the snapshot silently stops updating.
  The timeline reload helper likewise presents the containing app's bundle
  identity and keeps its run loop alive long enough for WidgetCenter's
  asynchronous XPC request to reach the system before the helper exits.
- The panel material is system vibrancy from the HUD family, kept in the
  active state because the non-activating panel never becomes key. The
  glass-density slider adjusts a scrim above vibrancy, so blur stays native
  while density sweeps continuously from airy to near-solid in both light
  and dark appearance.
- The panel has a fixed design size (width 320, height follows content). The
  widget-scale setting is a Windows-only concept and is hidden on macOS; the
  panel is part of the system UI and does not scale.
- Appearance changes made in the separate expanded window (glass density)
  propagate live to the panel webview via the Tauri event bus — WKWebView
  storage events do not cross windows.
- Content overlays must remain readable on both light and dark desktops.
- The menu bar uses Metrik's own minimal grammar: one monochrome provider icon
  plus official remaining percentage for every selected agent, `--` for
  unavailable data, and `~` for stale data.
- The menu bar owns exactly one native `NSStatusItem` with one stable AppKit
  autosave name for the whole session. Every selected Agent is rendered, in
  user order, as an icon-and-percentage segment inside that item's button;
  deselected Agents have no native item and therefore no hidden menu-bar slot.
  Do not model Agents as separate zero-length status items: on macOS 26,
  ControlCenter can retain spacing for every hosted item even when AppKit
  reports `NSStatusItem.length == 0`. Toggling `NSStatusItem.isVisible` can
  reinsert an item at a different position, while removing and re-creating
  items can be silently rejected or misassociated. The single item is never
  removed or re-created during a session; only its internal attributed content
  changes.
- The menu-bar percentages are fed by the compact panel's webview, which is
  hidden (`orderOut`) most of the time. That window must keep
  `backgroundThrottling: "disabled"`: WebKit's default inactive policy
  suspends hidden pages, so the hidden-window refresh timer never fires and the
  menu bar only updates after the user opens the panel.
- Clicking any status item opens the anchored compact panel. Agent selection
  updates immediately across the separate settings window, compact panel,
  WidgetKit snapshot, and menu-bar status items, and always keeps at least one
  agent. The backend database holds the single authoritative selection: every
  window reads it on startup and only an explicit settings toggle may overwrite
  it, so a hidden window can never write an older selection back over the
  current one — not during a data refresh, and not from its stale local cache.
- Provider names are not repeated as menu-bar text, and the menu structure must
  not copy another product's layout or multi-account detail.

### Linux

- The supported Linux release baseline is Ubuntu 24.04 on x86_64. Releases
  provide both a Debian package and an AppImage. Both are built on Ubuntu
  22.04 so that they require no glibc newer than 2.35.
- Linux uses the floating compact card, horizontal/vertical quota strip, and
  expanded view. It uses the shared content hierarchy, not Windows DWM APIs or
  macOS panel/WidgetKit behavior.
- The default Ubuntu Wayland session remains the safe window-management
  baseline: the compositor owns placement because Wayland deliberately
  withholds global window and pointer coordinates. Under X11, compact,
  horizontal-strip, and vertical-strip positions are persisted independently;
  invalid off-screen positions are rejected, and edge auto-hide is enabled.
  Always-on-top remains a best-effort compositor request.
- A pinned compact or strip surface responds immediately to pointer hover. The
  user can choose either a configurable opacity or complete visual hiding; it
  restores immediately on pointer exit so an always-on-top monitor does not
  visually obscure the desktop beneath it. On X11, both fade and complete-hide
  remove the native window from cursor hit-testing while hovered, so the passive
  pinned surface never blocks clicks intended for the desktop or another
  application. Hover appearance and restoration are driven by a dedicated
  native `XQueryPointer` connection and physical window bounds, independent of
  WebKit input delivery after the surface becomes transparent and click-through.
  Wayland deliberately withholds global pointer coordinates, so it uses local
  window-boundary events and retains a visually imperceptible input surface for
  complete hiding.
- Linux pinning is a read-only presentation surface: its controls and drag
  regions are inactive, and only Linux Settings or the Linux tray menu can
  cancel pinning. The native window retains pointer input solely to drive
  immediate hover appearance; content controls must never receive those events.
- Compact and strip surfaces use the CSS glass fallback. Linux desktop stacks
  do not expose one blur protocol with consistent WebKitGTK behavior, so a
  successful-looking platform effect must not be treated as proof of native
  blur.
- Closing the main window keeps the application in the system tray when the
  desktop exposes StatusNotifier/AppIndicator items. The tray menu remains the
  explicit way to restore the window or quit.

## Window state and statistics

- Historical model speed is a response average: output tokens from completed,
  timed requests divided by their summed recorded response time. It includes
  waiting, prefill and reasoning (and tools within a source's recorded interval),
  not pure decoding speed or a live stream measurement. Show its timed sample
  count; unmeasured events never enter its numerator or denominator. Missing
  timing stays unavailable, never zero or an estimate from session spans.
  Speed is grouped by Agent and model within the selected period. It is a
  measurement of that usage source, not a benchmark of a model across providers.
  Zcode, Kimi, and Pi have verified per-request timing; other sources require
  their own timing validation before reporting speed.
- Kimi model statistics show mean first-token latency, duration-weighted
  streaming output speed, and mean total request time, with an independent
  sample count for each metric. A recorded zero-length stream can contribute
  to latency and total time when valid and is excluded from streaming speed.
- OpenCode V2 model statistics show the same three measures for completed
  assistant requests. Total time ends at stream completion. OpenCode Go
  usage sent through Pi can contribute to the separate response average.
- Antigravity model statistics show the same three measures using recorded
  first-token and stream durations paired to the successful model attempt.
  Orchestrator requests with an explicit Gemini API model identification can
  contribute to the cost estimate.

- Pinning belongs only to floating forms. Expanded mode is always a normal
  window.
- On Windows, compact, strip, and expanded positions are remembered separately.
- Official quota failures, local parse coverage, and estimated pricing each
  retain their own status and provenance.
