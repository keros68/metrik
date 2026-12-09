import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";
import test from "node:test";
import { setImmediate } from "node:timers/promises";

const appSource = readFileSync(new URL("./App.jsx", import.meta.url), "utf8");
const callbackStart = appSource.indexOf("const loadSnapshot = useCallback(");
const callbackEnd = appSource.indexOf("}, []);", callbackStart);
assert.ok(callbackStart >= 0 && callbackEnd > callbackStart);
const callbackSource = appSource.slice(callbackStart, callbackEnd + 1)
  .replace("const loadSnapshot = useCallback(", "loadSnapshot = (") + ");";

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
