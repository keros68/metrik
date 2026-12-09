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
