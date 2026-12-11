import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";
import test from "node:test";
import { setImmediate } from "node:timers/promises";

const appSource = readFileSync(new URL("./App.jsx", import.meta.url), "utf8");
const settingsSource = readFileSync(new URL("./SettingsSection.jsx", import.meta.url), "utf8");
const callbackStart = appSource.indexOf("const loadSnapshot = useCallback(");
const callbackEnd = appSource.indexOf("}, []);", callbackStart);
assert.ok(callbackStart >= 0 && callbackEnd > callbackStart);
const callbackSource = appSource.slice(callbackStart, callbackEnd + 1)
  .replace("const loadSnapshot = useCallback(", "loadSnapshot = (") + ");";

const usageUnavailableStart = appSource.indexOf("function usageUnavailable(");
const usageUnavailableEnd = appSource.indexOf("\n}\n", usageUnavailableStart);
assert.ok(usageUnavailableStart >= 0 && usageUnavailableEnd > usageUnavailableStart);
const usageUnavailableContext = vm.createContext({});
vm.runInContext(appSource.slice(usageUnavailableStart, usageUnavailableEnd + 2), usageUnavailableContext);
const usageUnavailable = usageUnavailableContext.usageUnavailable;

const diagStart = settingsSource.indexOf("const ANTIGRAVITY_QUOTA_RESULTS = {");
const diagEnd = settingsSource.indexOf("\nfunction AntigravityRefreshResult(", diagStart);
assert.ok(diagStart >= 0 && diagEnd > diagStart);
const diagContext = vm.createContext({ __APP_VERSION__: "1.5.0" });
vm.runInContext(settingsSource.slice(diagStart, diagEnd), diagContext);
const antigravityDiagnosticText = diagContext.antigravityDiagnosticText;

function snapshotLoader() {
  const calls = [];
  const resolvers = [];
  const load = (kind, period, options = {}) => {
    calls.push({ kind, period, force: options.force === true });
    return new Promise((resolve) => resolvers.push(resolve));
  };
  const context = vm.createContext({
    loadInFlight: { current: false },
    activeLoadPeriod: { current: null },
    queuedLoadPeriod: { current: null },
    queuedForceLoad: { current: false },
    requestSequence: { current: 0 },
    agentSelectionRef: { current: { widgetAgents: ["antigravity"] } },
    lastQuotaCheckAt: { current: 0 },
    getQuotaSnapshot: (period, options) => load("quota", period, options),
    getUsageSnapshot: (period, options) => load("usage", period, options),
    setLoading() {},
    setSnapshot() {},
  });
  vm.runInContext(callbackSource, context);
  return { loadSnapshot: context.loadSnapshot, calls, resolvers };
}

test("manual refresh during a quota-only request queues a full forced refresh", async () => {
  const { loadSnapshot, calls, resolvers } = snapshotLoader();
  const pending = loadSnapshot("today", { quotaOnly: true });
  await loadSnapshot("today", { force: true });
  resolvers.shift()({});
  await setImmediate();
  assert.deepEqual(calls, [
    { kind: "quota", period: "today", force: false },
    { kind: "usage", period: "today", force: true },
  ]);
  resolvers.shift()({});
  await pending;
});

test("queued manual refresh retains force through polling and period changes", async () => {
  const { loadSnapshot, calls, resolvers } = snapshotLoader();
  const pending = loadSnapshot("today");
  await loadSnapshot("today", { force: true });
  await loadSnapshot("today");
  await loadSnapshot("week", { ensureLatestWidgetAgents: true });
  resolvers.shift()({});
  await setImmediate();
  assert.deepEqual(calls, [
    { kind: "usage", period: "today", force: false },
    { kind: "usage", period: "week", force: true },
  ]);
  resolvers.shift()({});
  await pending;
});

test("ordinary same-period polling shares the active request", async () => {
  const { loadSnapshot, calls, resolvers } = snapshotLoader();
  const pending = loadSnapshot("today");
  await loadSnapshot("today");
  resolvers.shift()({});
  await pending;
  assert.deepEqual(calls, [{ kind: "usage", period: "today", force: false }]);
});

test("usageUnavailable keeps legitimate zero Antigravity usage visible after quota-only or paused refresh", () => {
  assert.equal(usageUnavailable({ antigravityRefresh: { usage: null } }, "antigravity", 0), false);
  assert.equal(usageUnavailable({ antigravityRefresh: { usage: { status: "paused" } } }, "antigravity", 0), false);
  assert.equal(usageUnavailable({ antigravityRefresh: { usage: { status: "complete" } } }, "antigravity", 0), false);
  assert.equal(usageUnavailable({ antigravityRefresh: { usage: { status: "failed" } } }, "antigravity", 0), true);
  assert.equal(usageUnavailable({ antigravityRefresh: { usage: { status: "partial" } } }, "antigravity", 0), true);
});

test("antigravityDiagnosticText exports sanitized OS error codes and redirection trust state", () => {
  const parsed = JSON.parse(antigravityDiagnosticText({
    redirectionTrustEnforced: true,
    quota: {
      status: "read_failed",
      checkedAtMs: 1700000000000,
      snapshotAtMs: null,
      importedAtMs: 1699999000000,
      windowCount: 4,
      error: "untrusted_mount_point",
      osError: 448,
    },
    usage: {
      status: "failed",
      checkedAtMs: 1700000000010,
      discovered: 0,
      read: 0,
      failed: 0,
      pending: 0,
      discoveryErrors: 3,
      error: "untrusted_mount_point",
      osError: 448,
    },
  }, false));
  assert.equal(parsed.redirectionTrustEnforced, true);
  assert.equal(parsed.quota.error, "untrusted_mount_point");
  assert.equal(parsed.quota.osError, 448);
  assert.equal(parsed.usage.error, "untrusted_mount_point");
  assert.equal(parsed.usage.osError, 448);
});

test("report heatmap dayAgentTokens extracts per-agent values and falls back to 0 when absent", () => {
  const reportsSource = readFileSync(new URL("./ReportsSection.jsx", import.meta.url), "utf8");
  const fnStart = reportsSource.indexOf("function dayAgentTokens(");
  const fnEnd = reportsSource.indexOf("\n}\n", fnStart);
  assert.ok(fnStart >= 0 && fnEnd > fnStart);
  const ctx = vm.createContext({});
  vm.runInContext(reportsSource.slice(fnStart, fnEnd + 2), ctx);
  const day = { date: "2026-12-10", tokens: 1200, byAgent: { codex: 800, claude: 400 } };
  assert.equal(ctx.dayAgentTokens(day, "all"), 1200);
  assert.equal(ctx.dayAgentTokens(day, "codex"), 800);
  assert.equal(ctx.dayAgentTokens(day, "kimi"), 0);
});

test("quotaRemainingPercent clamps remaining share cleanly into 0..100", () => {
  const quotaSource = readFileSync(new URL("./quotaView.jsx", import.meta.url), "utf8");
  const fnStart = quotaSource.indexOf("export function quotaRemainingPercent(");
  const fnEnd = quotaSource.indexOf("\n}\n", fnStart);
  assert.ok(fnStart >= 0 && fnEnd > fnStart);
  const ctx = vm.createContext({});
  vm.runInContext(
    quotaSource.slice(fnStart, fnEnd + 2).replace("export function ", "function "),
    ctx,
  );
  assert.equal(ctx.quotaRemainingPercent({ remainingPercent: 97 }), 97);
  assert.equal(ctx.quotaRemainingPercent({ remainingPercent: -5 }), 0);
  assert.equal(ctx.quotaRemainingPercent({ remainingPercent: 140 }), 100);
  assert.equal(ctx.quotaRemainingPercent(null), 0);
});

test("costBucketState distinguishes unpriced-only buckets from zero-usage and priced buckets", () => {
  const latestAppSource = readFileSync(new URL("./App.jsx", import.meta.url), "utf8");
  const fnStart = latestAppSource.indexOf("function costBucketState(");
  const fnEnd = latestAppSource.indexOf("\n}\n", fnStart);
  assert.ok(fnStart >= 0 && fnEnd > fnStart);
  const ctx = vm.createContext({});
  vm.runInContext(latestAppSource.slice(fnStart, fnEnd + 2), ctx);
  const call = (input) => JSON.parse(JSON.stringify(ctx.costBucketState(input)));
  assert.deepEqual(call({ usd: 0, unpricedTokens: 14_200 }), {
    usd: 0,
    unpricedTokens: 14_200,
    unpricedOnly: true,
  });
  assert.deepEqual(call({ usd: 0, unpricedTokens: 0 }), {
    usd: 0,
    unpricedTokens: 0,
    unpricedOnly: false,
  });
  assert.deepEqual(call({ usd: 4.5, unpricedTokens: 8_000 }), {
    usd: 4.5,
    unpricedTokens: 8_000,
    unpricedOnly: false,
  });
});

test("quotaRoundedPair keeps remaining and used integer percentages summing to 100", () => {
  const quotaSource = readFileSync(new URL("./quotaView.jsx", import.meta.url), "utf8");
  const remStart = quotaSource.indexOf("export function quotaRemainingPercent(");
  const pairStart = quotaSource.indexOf("export function quotaRoundedPair(");
  const pairEnd = quotaSource.indexOf("\n}\n", pairStart);
  assert.ok(remStart >= 0 && pairStart > remStart && pairEnd > pairStart);
  const snippet = quotaSource
    .slice(remStart, pairEnd + 2)
    .replaceAll("export function ", "function ");
  const ctx = vm.createContext({});
  vm.runInContext(snippet, ctx);
  const half = JSON.parse(JSON.stringify(ctx.quotaRoundedPair({ remainingPercent: 96.5 })));
  assert.deepEqual(half, { remaining: 97, used: 3 });
  assert.equal(half.remaining + half.used, 100);
  const full = JSON.parse(JSON.stringify(ctx.quotaRoundedPair({ remainingPercent: 100 })));
  assert.deepEqual(full, { remaining: 100, used: 0 });
  const zero = JSON.parse(JSON.stringify(ctx.quotaRoundedPair({ remainingPercent: 0 })));
  assert.deepEqual(zero, { remaining: 0, used: 100 });
});

test("computeNiceAxisSplits yields non-zero bounded ticks for both low and high token scales", () => {
  const plotSource = readFileSync(new URL("./UsagePlot.jsx", import.meta.url), "utf8");
  const fnStart = plotSource.indexOf("function computeNiceAxisSplits(");
  const fnEnd = plotSource.indexOf("\n}\n", fnStart);
  assert.ok(fnStart >= 0 && fnEnd > fnStart);
  const ctx = vm.createContext({});
  vm.runInContext(plotSource.slice(fnStart, fnEnd + 2), ctx);
  const low = JSON.parse(JSON.stringify(ctx.computeNiceAxisSplits(3_540)));
  assert.ok(low.length >= 3);
  assert.ok(low[low.length - 1] > 0 && low[low.length - 1] <= 3_540);
  const tiny = JSON.parse(JSON.stringify(ctx.computeNiceAxisSplits(42)));
  assert.ok(tiny.length >= 3);
  assert.ok(tiny[tiny.length - 1] > 0 && tiny[tiny.length - 1] <= 42);
  const high = JSON.parse(JSON.stringify(ctx.computeNiceAxisSplits(409_460)));
  assert.ok(high.length >= 4);
  assert.ok(high[high.length - 1] <= 409_460);
});
