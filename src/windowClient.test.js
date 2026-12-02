import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";
import test from "node:test";
import * as geometry from "./windowGeometry.js";

// Execute the window controller against a simulated native boundary. No real
// desktop window, persisted settings, or WebView zoom is changed by these tests.
const source = readFileSync(new URL("./windowClient.js", import.meta.url), "utf8")
  .replace(/^import[\s\S]*?;\r?\n/gm, "")
  .replace(/export \{[\s\S]*?\};\s*$/, "");

function controller(stored = {}) {
  const context = vm.createContext({
    ...geometry,
    console: { warn() {} },
    window: { innerWidth: 320, innerHeight: 320 },
    localStorage: { getItem: (key) => stored[key] ?? null, setItem() {} },
  });
  vm.runInContext(source, context);
  return context;
}

test("startup does not apply compact zoom to a strip or expanded window", async () => {
  const context = controller();
  let zoomCalls = 0;
  Object.assign(context, {
    isMacPlatform: () => false,
    windowApi: async () => ({}),
    applyWebviewZoom: async () => { zoomCalls += 1; },
  });
  await context.applyStartupUiScale("strip");
  await context.applyStartupUiScale("expanded");
  assert.equal(zoomCalls, 0);
});

test("compact startup uses native conditional reveal and stays hidden when suppressed or on IPC failure", async () => {
  for (const revealResult of [false, Promise.reject(new Error("ipc down"))]) {
    const context = controller();
    let showCalls = 0;
    let reconcileCalls = 0;
    const revealedSurfaces = [];
    const appWindow = {
      setMinSize: async () => {},
      setResizable: async () => {},
      setSize: async () => {},
      show: async () => { showCalls += 1; },
      setFocus: async () => {},
    };
    Object.assign(context, {
      isDesktop: () => true,
      isMacPlatform: () => false,
      isLinuxPlatform: () => false,
      isWindowsPlatform: () => true,
      windowApi: async () => ({ getCurrentWindow: () => appWindow }),
      applyWebviewZoom: async () => {},
      floatingPlacement: async () => ({}),
      scaledPhysicalSize: async () => ({ width: 320, height: 320 }),
      reconcileFloatingSizeAfterShow: async () => { reconcileCalls += 1; },
      invoke: async (cmd, args) => {
        if (cmd === "reveal_floating_surface") {
          revealedSurfaces.push(args.surface);
          return revealResult;
        }
        return undefined;
      },
    });
    await context.applyStartupUiScale("compact");
    assert.deepEqual(revealedSurfaces, ["compact"]);
    assert.equal(showCalls, 0);
    assert.equal(reconcileCalls, 0);
  }
});

test("Windows legacy startup migration recovers partial keys and false/false strip profiles without changing Linux", () => {
  const parseWin = (stored) => ({ ...controller(stored).parseWindowsLegacyStartupSurfacePrefs() });
  const parseLinux = (stored) => ({ ...controller(stored).parseLinuxStartupSurfacePrefs() });

  // Reported incident: v0.23.15 persisted false/false while legacy viewMode remained strip.
  const incidentProfile = {
    "metrik:surfaceCompactVisible": "false",
    "metrik:surfaceStripVisible": "false",
    "metrik:viewMode": "strip",
  };
  assert.deepEqual(parseWin(incidentProfile), { compact: false, strip: true });
  // Linux keeps its existing fallback behavior unchanged.
  assert.deepEqual(parseLinux(incidentProfile), { compact: true, strip: false });

  // Legacy false/false without a strip hint defaults to compact on Windows too.
  assert.deepEqual(
    parseWin({
      "metrik:surfaceCompactVisible": "false",
      "metrik:surfaceStripVisible": "false",
    }),
    { compact: true, strip: false },
  );
  // Partial keys fill the missing field from legacy viewMode instead of opening both or losing strip.
  assert.deepEqual(
    parseWin({
      "metrik:surfaceStripVisible": "true",
      "metrik:viewMode": "strip",
    }),
    { compact: false, strip: true },
  );
  assert.deepEqual(
    parseWin({
      "metrik:surfaceCompactVisible": "false",
      "metrik:viewMode": "strip",
    }),
    { compact: false, strip: true },
  );
  // Explicit pairs and invalid strings behave deterministically.
  assert.deepEqual(
    parseWin({
      "metrik:surfaceCompactVisible": "true",
      "metrik:surfaceStripVisible": "true",
    }),
    { compact: true, strip: true },
  );
  assert.deepEqual(
    parseWin({
      "metrik:surfaceCompactVisible": "corrupt",
      "metrik:surfaceStripVisible": "true",
      "metrik:viewMode": "strip",
    }),
    { compact: false, strip: true },
  );
});

test("Windows strip reveal uses native conditional reveal and stays hidden when suppressed", async () => {
  const context = controller();
  let showCalls = 0;
  let focusCalls = 0;
  let reconcileCalls = 0;
  const revealedSurfaces = [];
  const appWindow = {
    isMaximized: async () => false,
    hide: async () => {},
    setSkipTaskbar: async () => {},
    setMinSize: async () => {},
    setMaximizable: async () => {},
    setResizable: async () => {},
    setSize: async () => {},
    setPosition: async () => {},
    center: async () => {},
    outerPosition: async () => ({ x: 100, y: 100 }),
    show: async () => { showCalls += 1; },
    setFocus: async () => { focusCalls += 1; },
  };
  Object.assign(context, {
    isDesktop: () => true,
    isMacPlatform: () => false,
    isLinuxPlatform: () => false,
    isWindowsPlatform: () => true,
    windowApi: async () => ({ getCurrentWindow: () => appWindow }),
    hideStripDetailPopup: async () => {},
    collapseVerticalStripHover: async () => {},
    applyWebviewZoom: async () => {},
    floatingPlacement: async () => ({}),
    scaledPhysicalSize: async () => ({ width: 240, height: 28 }),
    clampIntoWorkArea: async () => true,
    ensurePositionAfterShow: async () => {},
    reconcileFloatingSizeAfterShow: async () => { reconcileCalls += 1; },
    invoke: async (cmd, args) => {
      if (cmd === "reveal_floating_surface") {
        revealedSurfaces.push(args.surface);
        return false;
      }
      return undefined;
    },
  });
  await context.applyWindowMode("strip", { width: 240, height: 28 });
  assert.deepEqual(revealedSurfaces, ["strip"]);
  assert.equal(showCalls, 0);
  assert.equal(focusCalls, 0);
  assert.equal(reconcileCalls, 0);
});

test("installUpdate drains pending frontend toggles, locks flush barrier, and releases update on failure", async () => {
  const context = controller();
  const order = [];
  let releaseToggle;
  let closeCalls = 0;
  Object.assign(context, {
    isDesktop: () => true,
    isMacPlatform: () => false,
    isWindowsPlatform: () => true,
    invoke: async (cmd, args) => {
      order.push(args?.lockForExit ? `${cmd}:lock` : cmd);
      if (cmd === "set_surface_visible") {
        await new Promise((resolve) => {
          releaseToggle = resolve;
        });
      }
    },
  });
  const togglePromise = context.setSurfaceVisible("strip", true);
  const update = {
    download: async (onEvent) => {
      order.push("download");
      onEvent({ event: "Started", data: { contentLength: 100 } });
      onEvent({ event: "Progress", data: { chunkLength: 100 } });
      setTimeout(() => releaseToggle(), 10);
    },
    install: async () => {
      order.push("install");
      throw new Error("installer failed to launch");
    },
    close: async () => {
      closeCalls += 1;
    },
  };
  await assert.rejects(() => context.installUpdate(update), /installer failed to launch/);
  await togglePromise;
  assert.deepEqual(order, [
    "set_surface_visible",
    "download",
    "flush_surface_preferences:lock",
    "install",
    "reopen_surface_preference_admission",
  ]);
  assert.equal(closeCalls, 1);
});

test("installUpdate aborts before install and closes update resource when surface preference flush fails", async () => {
  const context = controller();
  let installCalls = 0;
  let closeCalls = 0;
  let reopenCalls = 0;
  Object.assign(context, {
    isDesktop: () => true,
    isWindowsPlatform: () => true,
    invoke: async (cmd) => {
      if (cmd === "flush_surface_preferences") {
        throw new Error("sqlite busy");
      }
      if (cmd === "reopen_surface_preference_admission") {
        reopenCalls += 1;
      }
    },
  });
  const update = {
    download: async () => {},
    install: async () => {
      installCalls += 1;
    },
    close: async () => {
      closeCalls += 1;
    },
  };
  await assert.rejects(() => context.installUpdate(update), /sqlite busy/);
  assert.equal(installCalls, 0);
  assert.equal(closeCalls, 1);
  assert.equal(reopenCalls, 0);
});

test("cached 28px horizontal strip and short compact heights survive startup", () => {
  const context = controller({
    "metrik:stripContentSize": JSON.stringify({ horizontal: { width: 366, height: 28 } }),
    "metrik:compactContentHeight": JSON.stringify({ height: 280 }),
  });
  assert.equal(context.stripContentSize("horizontal", {}).height, 28);
  assert.equal(context.compactContentHeight(320), 280);
});

test("an oversized window cannot be clamped above the work-area origin", async () => {
  const context = controller();
  let position = { x: 0, y: 0 };
  context.isLinuxPlatform = () => false;
  await context.clampIntoWorkArea({
    availableMonitors: async () => [{
      position: { x: 0, y: 0 }, size: { width: 1280, height: 720 },
    }],
    PhysicalPosition: class { constructor(x, y) { this.x = x; this.y = y; } },
  }, {
    outerPosition: async () => position,
    setPosition: async (value) => { position = value; },
  }, { width: 1600, height: 1000 });
  assert.equal(position.x, 0);
  assert.equal(position.y, 0);
});

test("a stale resize viewport cannot change the user's chosen zoom", async () => {
  const context = controller();
  let physical = { width: 320, height: 320 };
  const zooms = [];
  Object.assign(context, {
    window: { innerWidth: 640, innerHeight: 640 },
    settleWebviewLayout: async () => {},
    scaledPhysicalSize: async () => ({ width: 320, height: 320 }),
    clampIntoWorkArea: async () => {},
    applyWebviewZoom: async (zoom) => {
      zooms.push(zoom);
      context.window.innerWidth = 320;
      context.window.innerHeight = 320;
    },
  });
  const appWindow = {
    scaleFactor: async () => 1,
    innerSize: async () => physical,
    setSize: async (size) => { physical = size; },
  };
  await context.reconcileFloatingSizeAfterShow({ currentMonitor: async () => null }, appWindow, 320, 320, 1, physical);
  assert.deepEqual(zooms, [1]);
});

test("hover expansion preserves zoom and collapse restores the chosen strip scale", async () => {
  const context = controller();
  let physical = { width: 42, height: 300 };
  let position = { x: 1878, y: 500 };
  let reconciliations = 0;
  const zooms = [];
  const appWindow = {
    outerPosition: async () => position,
    outerSize: async () => physical,
    innerSize: async () => physical,
    scaleFactor: async () => 1,
    setSize: async (size) => { physical = size; },
    setPosition: async (value) => { position = value; },
  };
  const api = {
    getCurrentWindow: () => appWindow,
    currentMonitor: async () => ({ workArea: {
      position: { x: 0, y: 0 }, size: { width: 1920, height: 1040 },
    } }),
    PhysicalPosition: class { constructor(x, y) { this.x = x; this.y = y; } },
  };
  Object.assign(context, {
    isWindowsPlatform: () => true,
    isLinuxPlatform: () => false,
    windowApi: async () => api,
    scaledPhysicalSize: async (_api, _win, width, height) => ({ width, height }),
    settleWebviewLayout: async () => {},
    reconcileFloatingSizeAfterShow: async () => { reconciliations += 1; return physical; },
    applyWebviewZoom: async (zoom) => { zooms.push(zoom); },
  });
  await context.expandVerticalStripHover({
    width: 312, height: 300, railWidth: 42, railHeight: 300,
    anchorY: 260, cardHeight: 180,
  });
  assert.equal(reconciliations, 0);
  assert.deepEqual(zooms, []);
  await context.collapseVerticalStripHover();
  assert.equal(physical.width, 42);
  assert.equal(physical.height, 300);
  assert.equal(position.x, 1878);
  assert.equal(position.y, 500);
  assert.deepEqual(zooms, [1]);
});

test("reassertCompactSize keeps retrying on the escalating cadence while the viewport stays desynced", async () => {
  const context = controller();
  const sizes = [];
  const waits = [];
  const appWindow = {
    scaleFactor: async () => 1,
    setSize: async (physical) => { sizes.push(physical); },
  };
  Object.assign(context, {
    isMacPlatform: () => false,
    isWindowsPlatform: () => true,
    isLinuxPlatform: () => false,
    windowApi: async () => ({
      getCurrentWindow: () => appWindow,
      currentMonitor: async () => null,
    }),
    applyWebviewZoom: async () => {},
    scaledPhysicalSize: async (_api, _win, width, height) => ({ width, height }),
    reconcileFloatingSizeAfterShow: async () => ({}),
    desyncHealRetryDelayMs: (attempt) => geometry.desyncHealRetryDelayMs(attempt),
    setTimeout: (fn, ms) => { waits.push(ms); fn(); },
  });
  // 视口宽 256：320 的设计宽被裁，三次收敛后仍未落位。
  context.window.innerWidth = 256;
  context.window.innerHeight = 320;
  await context.reassertCompactSize();
  assert.equal(sizes.length, 4);
  assert.deepEqual(waits, [250, 600, 1200]);
});

test("reassertCompactSize stops as soon as the viewport settles", async () => {
  const context = controller();
  const sizes = [];
  const appWindow = {
    scaleFactor: async () => 1,
    setSize: async (physical) => {
      sizes.push(physical);
      context.window.innerWidth = 320;
    },
  };
  Object.assign(context, {
    isMacPlatform: () => false,
    isWindowsPlatform: () => true,
    isLinuxPlatform: () => false,
    windowApi: async () => ({
      getCurrentWindow: () => appWindow,
      currentMonitor: async () => null,
    }),
    applyWebviewZoom: async () => {},
    scaledPhysicalSize: async (_api, _win, width, height) => ({ width, height }),
    reconcileFloatingSizeAfterShow: async () => ({}),
    setTimeout: () => { throw new Error("must not wait once settled"); },
  });
  context.window.innerWidth = 256;
  context.window.innerHeight = 320;
  await context.reassertCompactSize();
  assert.equal(sizes.length, 1);
});

test("reassertCompactSize yields immediately when a newer window correction supersedes it", async () => {
  const context = controller();
  const appWindow = {
    scaleFactor: async () => 1,
    setSize: async () => { throw new Error("superseded pass must not touch the window"); },
  };
  Object.assign(context, {
    isMacPlatform: () => false,
    isWindowsPlatform: () => true,
    isLinuxPlatform: () => false,
    windowApi: async () => ({
      getCurrentWindow: () => appWindow,
      currentMonitor: async () => null,
    }),
    applyWebviewZoom: async () => {},
    scaledPhysicalSize: async (_api, _win, width, height) => ({ width, height }),
    reconcileFloatingSizeAfterShow: async () => ({}),
  });
  context.window.innerWidth = 256;
  context.window.innerHeight = 320;
  await context.reassertCompactSize(null, () => false);
});
test("strip controls collapse restores the pre-open geometry in one batched transaction", async () => {
  const context = controller();
  const calls = [];
  let reconciles = 0;
  let current = {
    position: { x: 900, y: 300 },
    size: { width: 42, height: 96 },
  };
  const appWindow = {
    outerPosition: async () => current.position,
    outerSize: async () => current.size,
    scaleFactor: async () => 1.25,
    setSize: async (size) => { calls.push(["setSize", size]); current = { ...current, size }; },
    setPosition: async (position) => { calls.push(["setPosition", position]); current = { ...current, position }; },
  };
  Object.assign(context, {
    isMacPlatform: () => false,
    isWindowsPlatform: () => true,
    isLinuxPlatform: () => false,
    windowApi: async () => ({ getCurrentWindow: () => appWindow }),
    reconcileFloatingSizeAfterShow: async () => { reconciles += 1; throw new Error("collapse must not reconcile"); },
  });
  await context.beginStripControlsExpand();
  // fit 观察器把窗口临时加高（模拟展开态）。
  current = { position: { x: 900, y: 160 }, size: { width: 42, height: 226 } };
  await context.collapseStripControlsExpand();
  assert.deepEqual(calls, [
    ["setSize", { width: 42, height: 96 }],
    ["setPosition", { x: 900, y: 300 }],
  ]);
  assert.equal(reconciles, 0);
  // CSS 尺寸按 stripScale×DPI 反记进缓存：96/1.25 = 76.8 → 77。
  const cached = context.stripContentSize("vertical", {});
  assert.equal(cached.width, 34);
  assert.equal(cached.height, 77);
  // 收起后还原值已消费，再次收起是无害的空操作。
  await context.collapseStripControlsExpand();
  assert.equal(calls.length, 2);
});

test("beginStripControlsExpand keeps an existing restore instead of overwriting it", async () => {
  const context = controller();
  let size = { width: 42, height: 96 };
  const appWindow = {
    outerPosition: async () => ({ x: 900, y: 300 }),
    outerSize: async () => size,
    scaleFactor: async () => 1,
    setSize: async (value) => { size = value; },
    setPosition: async () => {},
  };
  Object.assign(context, {
    isMacPlatform: () => false,
    isWindowsPlatform: () => true,
    isLinuxPlatform: () => false,
    windowApi: async () => ({ getCurrentWindow: () => appWindow }),
  });
  await context.beginStripControlsExpand();
  size = { width: 42, height: 226 };
  await context.beginStripControlsExpand();
  await context.collapseStripControlsExpand();
  assert.deepEqual(size, { width: 42, height: 96 });
});

test("opening strip controls over a hover card restores the rail, not the hover canvas", async () => {
  const context = controller();
  let physical = { width: 42, height: 300 };
  let position = { x: 1600, y: 500 };
  const appWindow = {
    outerPosition: async () => position,
    outerSize: async () => physical,
    innerSize: async () => physical,
    scaleFactor: async () => 1,
    setSize: async (size) => { physical = size; },
    setPosition: async (value) => { position = value; },
  };
  const api = {
    getCurrentWindow: () => appWindow,
    currentMonitor: async () => ({ workArea: {
      position: { x: 0, y: 0 }, size: { width: 1920, height: 1040 },
    } }),
    PhysicalPosition: class { constructor(x, y) { this.x = x; this.y = y; } },
  };
  Object.assign(context, {
    isMacPlatform: () => false,
    isWindowsPlatform: () => true,
    isLinuxPlatform: () => false,
    windowApi: async () => api,
    scaledPhysicalSize: async (_api, _win, width, height) => ({ width, height }),
    settleWebviewLayout: async () => {},
    applyWebviewZoom: async () => {},
  });
  await context.expandVerticalStripHover({
    width: 312, height: 300, railWidth: 42, railHeight: 300,
    anchorY: 150, cardHeight: 120,
  });
  assert.equal(position.x, 1600 + 42 - 312);
  // 点 … 时详情卡还开着：还原几何捕获排在悬停收回之前。
  await context.beginStripControlsExpand();
  await context.collapseVerticalStripHover();
  physical = { width: 42, height: 430 };
  await context.collapseStripControlsExpand();
  assert.deepEqual(physical, { width: 42, height: 300 });
  assert.deepEqual(position, { x: 1600, y: 500 });
});

test("collapseStripControlsExpand without a pending restore is a no-op", async () => {
  const context = controller();
  let resized = 0;
  const appWindow = {
    outerPosition: async () => null,
    outerSize: async () => null,
    scaleFactor: async () => 1,
    setSize: async () => { resized += 1; },
    setPosition: async () => {},
  };
  Object.assign(context, {
    isMacPlatform: () => false,
    isWindowsPlatform: () => true,
    isLinuxPlatform: () => false,
    windowApi: async () => ({ getCurrentWindow: () => appWindow }),
  });
  await context.collapseStripControlsExpand();
  assert.equal(resized, 0);
});

test("dragging with strip controls open keeps the dropped position when the menu collapses", async () => {
  const context = controller();
  const calls = [];
  let current = {
    position: { x: 1246, y: 344 },
    size: { width: 68, height: 632 },
  };
  const appWindow = {
    outerPosition: async () => current.position,
    outerSize: async () => current.size,
    scaleFactor: async () => 1.25,
    setSize: async (size) => { calls.push(["setSize", size]); current = { ...current, size }; },
    setPosition: async (position) => { calls.push(["setPosition", position]); current = { ...current, position }; },
    startDragging: async () => {},
  };
  Object.assign(context, {
    isMacPlatform: () => false,
    isWindowsPlatform: () => true,
    isLinuxPlatform: () => false,
    windowApi: async () => ({ getCurrentWindow: () => appWindow }),
  });
  await context.beginStripControlsExpand();
  current = { position: { x: 1246, y: 344 }, size: { width: 68, height: 760 } };
  await context.startWindowDragging();
  // 用户把展开态的条拖到屏幕右缘。
  current = { ...current, position: { x: 2492, y: 329 } };
  await context.collapseStripControlsExpand();
  assert.deepEqual(calls, [["setSize", { width: 68, height: 632 }]]);
  assert.deepEqual(current.position, { x: 2492, y: 329 });
});

test("work-area clamp leaves the window in place when monitors cannot be read", async () => {
  const context = controller();
  let moved = false;
  context.isLinuxPlatform = () => false;
  const clamped = await context.clampIntoWorkArea({
    availableMonitors: async () => { throw new Error("transient"); },
    PhysicalPosition: class { constructor(x, y) { this.x = x; this.y = y; } },
  }, {
    outerPosition: async () => ({ x: 2478, y: 270 }),
    setPosition: async () => { moved = true; },
  }, { width: 68, height: 632 });
  // true 表示调用方不得居中。
  assert.equal(clamped, true);
  assert.equal(moved, false);
});

test("hover expansion moves and resizes in one native call and reports the layout before settling", async () => {
  const context = controller();
  const events = [];
  const appWindow = {
    outerPosition: async () => ({ x: 2483, y: 297 }),
    outerSize: async () => ({ width: 68, height: 632 }),
    innerSize: async () => ({ width: 507, height: 629 }),
    scaleFactor: async () => 1,
    setSize: async () => { events.push("setSize"); },
    setPosition: async (value) => { events.push(["setPosition", value.x, value.y]); },
  };
  const api = {
    getCurrentWindow: () => appWindow,
    currentMonitor: async () => ({ workArea: {
      position: { x: 0, y: 0 }, size: { width: 2560, height: 1320 },
    } }),
    PhysicalPosition: class { constructor(x, y) { this.x = x; this.y = y; } },
  };
  Object.assign(context, {
    isMacPlatform: () => false,
    isWindowsPlatform: () => true,
    isLinuxPlatform: () => false,
    windowApi: async () => api,
    invoke: async (command, args) => { events.push([command, args.x, args.y, args.width, args.height]); },
    scaledPhysicalSize: async (_api, _win, width, height) => ({ width, height }),
    settleWebviewLayout: async () => { events.push("settle"); },
    applyWebviewZoom: async () => {},
  });
  await context.expandVerticalStripHover({
    width: 507, height: 629, railWidth: 68, railHeight: 632,
    anchorY: 150, cardHeight: 120,
  }, (layout) => events.push(["layout", layout.side]));
  assert.deepEqual(events.slice(0, 3), [
    ["set_window_bounds", 2483 + 68 - 507, events[0][2], 507, 629],
    ["layout", "right"],
    "settle",
  ]);
  assert.equal(events.includes("setSize"), false);
});

test("hover collapse restores position and size in one native call on Windows", async () => {
  const context = controller();
  const calls = [];
  let position = { x: 2483, y: 297 };
  const appWindow = {
    outerPosition: async () => position,
    outerSize: async () => ({ width: 68, height: 632 }),
    innerSize: async () => ({ width: 507, height: 629 }),
    scaleFactor: async () => 1,
    setSize: async () => { calls.push("setSize"); },
    setPosition: async (value) => { position = value; },
  };
  const api = {
    getCurrentWindow: () => appWindow,
    currentMonitor: async () => ({ workArea: {
      position: { x: 0, y: 0 }, size: { width: 2560, height: 1320 },
    } }),
    PhysicalPosition: class { constructor(x, y) { this.x = x; this.y = y; } },
  };
  Object.assign(context, {
    isMacPlatform: () => false,
    isWindowsPlatform: () => true,
    isLinuxPlatform: () => false,
    windowApi: async () => api,
    invoke: async (command, args) => { calls.push([command, args]); },
    scaledPhysicalSize: async (_api, _win, width, height) => ({ width, height }),
    settleWebviewLayout: async () => {},
    applyWebviewZoom: async () => {},
  });
  await context.expandVerticalStripHover({
    width: 507, height: 629, railWidth: 68, railHeight: 632,
    anchorY: 150, cardHeight: 120,
  });
  calls.length = 0;
  await context.collapseVerticalStripHover();
  assert.equal(
    JSON.stringify(calls),
    JSON.stringify([["set_window_bounds", { x: 2483, y: 297, width: 68, height: 632 }]]),
  );
});

test("a fresh hover expansion first grows in place, then moves the origin", async () => {
  const context = controller();
  const events = [];
  const appWindow = {
    outerPosition: async () => ({ x: 2483, y: 297 }),
    outerSize: async () => ({ width: 68, height: 632 }),
    innerSize: async () => ({ width: 507, height: 629 }),
    scaleFactor: async () => 1,
    setSize: async () => { events.push("setSize"); },
    setPosition: async () => {},
  };
  const api = {
    getCurrentWindow: () => appWindow,
    currentMonitor: async () => ({ workArea: {
      position: { x: 0, y: 0 }, size: { width: 2560, height: 1320 },
    } }),
    PhysicalPosition: class { constructor(x, y) { this.x = x; this.y = y; } },
  };
  Object.assign(context, {
    isMacPlatform: () => false,
    isWindowsPlatform: () => true,
    isLinuxPlatform: () => false,
    windowApi: async () => api,
    invoke: async (command, args) => { events.push([command, args.x, args.width]); },
    scaledPhysicalSize: async (_api, _win, width, height) => ({ width, height }),
    waitForViewportWidth: async () => { events.push("painted"); },
    settleWebviewLayout: async () => {},
    applyWebviewZoom: async () => {},
  });
  const hover = {
    width: 507, height: 629, railWidth: 68, railHeight: 632,
    anchorY: 150, cardHeight: 120,
  };
  await context.expandVerticalStripHover(hover, () => events.push("layout"), () => events.push("align-left"));
  assert.deepEqual(events.slice(0, 5), [
    "align-left",
    ["set_window_bounds", 2483, 507],
    "painted",
    ["set_window_bounds", 2483 + 68 - 507, 507],
    "layout",
  ]);
  // 已经扩开的画布（在格子之间移动）不再原地扩宽。
  events.length = 0;
  await context.expandVerticalStripHover(hover, () => events.push("layout"), () => events.push("align-left"));
  assert.equal(events.includes("align-left"), false);
});

test("Windows detail popup requests companion window without resizing or moving main", async () => {
  const context = controller();
  const calls = [];
  const appWindow = {
    outerPosition: async () => ({ x: 1878, y: 300 }),
    outerSize: async () => ({ width: 42, height: 260 }),
    scaleFactor: async () => 1.25,
    setSize: async () => { throw new Error("main must not resize"); },
    setPosition: async () => { throw new Error("main must not move"); },
  };
  Object.assign(context, {
    isDesktop: () => true,
    isWindowsPlatform: () => true,
    windowApi: async () => ({
      getCurrentWindow: () => appWindow,
      currentMonitor: async () => ({
        workArea: { position: { x: 0, y: 0 }, size: { width: 1920, height: 1040 } },
      }),
    }),
    invoke: async (command, args) => {
      calls.push([command, args]);
      return 7;
    },
  });

  await context.showStripDetailPopup({
    agentId: "codex",
    cell: { tightest: { key: "five_hour" } },
    anchorY: 48,
    glassTint: "clear",
    glassInk: "light",
    glassAlpha: 0.25,
    shellGlassAlpha: 0.25,
  });
  await context.hideStripDetailPopup();

  assert.equal(calls.length, 2);
  assert.equal(calls[0][0], "request_strip_detail");
  assert.equal(JSON.stringify(calls[0][1].payload.railPosition), JSON.stringify({ x: 1878, y: 300 }));
  assert.equal(JSON.stringify(calls[0][1].payload.railSize), JSON.stringify({ width: 42, height: 260 }));
  assert.equal(calls[0][1].payload.glassTint, "clear");
  assert.equal(calls[0][1].payload.glassInk, "light");
  assert.equal(JSON.stringify(calls[1]), JSON.stringify(["hide_strip_detail", undefined]));
});

test("collapseVerticalStripHover retains transient hover guard until bounds restore finishes", async () => {
  const saved = {};
  const context = vm.createContext({
    ...geometry,
    console: { warn() {} },
    window: {
      innerWidth: 320,
      innerHeight: 320,
      setTimeout: (fn) => { fn(); return 1; },
      clearTimeout: () => {},
    },
    localStorage: {
      getItem: (key) => saved[key] ?? null,
      setItem: (key, value) => { saved[key] = value; },
    },
  });
  vm.runInContext(source, context);

  let moveHandler = null;
  let position = { x: 1878, y: 300 };
  let size = { width: 42, height: 260 };
  const appWindow = {
    outerPosition: async () => position,
    outerSize: async () => size,
    innerSize: async () => size,
    scaleFactor: async () => 1,
    onMoved: async (handler) => {
      moveHandler = handler;
      return () => {};
    },
    setSize: async (next) => { size = next; },
    setPosition: async (next) => { position = next; },
  };
  const api = {
    getCurrentWindow: () => appWindow,
    currentMonitor: async () => ({
      position: { x: 0, y: 0 },
      size: { width: 1920, height: 1080 },
      workArea: { position: { x: 0, y: 0 }, size: { width: 1920, height: 1040 } },
    }),
    availableMonitors: async () => [{
      position: { x: 0, y: 0 },
      size: { width: 1920, height: 1080 },
      workArea: { position: { x: 0, y: 0 }, size: { width: 1920, height: 1040 } },
    }],
    PhysicalPosition: class { constructor(x, y) { this.x = x; this.y = y; } },
  };
  Object.assign(context, {
    isMacPlatform: () => false,
    isWindowsPlatform: () => true,
    isLinuxPlatform: () => false,
    windowApi: async () => api,
    scaledPhysicalSize: async (_api, _win, width, height) => ({ width, height }),
    settleWebviewLayout: async () => {},
    applyWebviewZoom: async () => {},
    invoke: async (command, args) => {
      if (command === "set_window_bounds") {
        // Trigger onMoved mid-collapse; transient guard must still suppress position saving.
        moveHandler?.();
        position = { x: args.x, y: args.y };
        size = { width: args.width, height: args.height };
      }
    },
  });

  await context.startPositionMemory(() => "strip-vertical");
  await context.expandVerticalStripHover({
    width: 312, height: 260, railWidth: 42, railHeight: 260,
    anchorY: 80, cardHeight: 160,
  });
  await context.collapseVerticalStripHover();
  assert.equal(saved["metrik:stripVerticalPosition"], undefined);
});

test("startEdgeDock is opt-in and requires 150ms inside the 2px outer edge zone to reveal", async () => {
  let now = 1000;
  let pollFn = null;
  let timerSeq = 1;
  const context = vm.createContext({
    ...geometry,
    console: { warn() {} },
    Date: { now: () => now },
    window: {
      innerWidth: 42,
      innerHeight: 260,
      setTimeout: (fn) => {
        const id = timerSeq++;
        fn();
        return id;
      },
      clearTimeout: () => {},
      setInterval: (fn) => {
        pollFn = fn;
        return 99;
      },
      clearInterval: () => {
        pollFn = null;
      },
    },
    localStorage: { getItem: () => null, setItem() {} },
  });
  vm.runInContext(source, context);

  let enabled = false;
  let position = { x: 1878, y: 200 };
  let cursor = { x: 1000, y: 500 };
  const alwaysOnTopCalls = [];
  const positions = [];
  const appWindow = {
    outerPosition: async () => position,
    outerSize: async () => ({ width: 42, height: 260 }),
    setPosition: async (next) => {
      position = { x: next.x, y: next.y };
      positions.push(position);
    },
    setAlwaysOnTop: async (flag) => { alwaysOnTopCalls.push(flag); },
    onMoved: async () => () => {},
  };
  Object.assign(context, {
    isMacPlatform: () => false,
    isLinuxPlatform: () => false,
    isWindowsPlatform: () => true,
    windowApi: async () => ({
      getCurrentWindow: () => appWindow,
      currentMonitor: async () => ({
        scaleFactor: 1,
        position: { x: 0, y: 0 },
        size: { width: 1920, height: 1080 },
        workArea: { position: { x: 0, y: 0 }, size: { width: 1920, height: 1040 } },
      }),
      cursorPosition: async () => cursor,
      PhysicalPosition: class { constructor(x, y) { this.x = x; this.y = y; } },
    }),
  });

  const stop = await context.startEdgeDock({
    getMode: () => "strip-vertical",
    getPinned: () => false,
    getEnabled: () => enabled,
  });
  assert.equal(positions.length, 0);
  assert.equal(alwaysOnTopCalls.length, 0);
  assert.equal(pollFn, null);

  enabled = true;
  await context.syncEdgeDock();
  assert.deepEqual(position, { x: 1878, y: 200 });
  assert.equal(alwaysOnTopCalls.at(-1), true);
  assert.ok(pollFn);

  await pollFn();
  now += 950;
  await pollFn();
  assert.deepEqual(position, { x: 1918, y: 200 });

  // 5px away from right edge stays hidden.
  cursor = { x: 1915, y: 300 };
  now += 200;
  await pollFn();
  assert.deepEqual(position, { x: 1918, y: 200 });

  // Inside 2px band: first sample starts dwell timer (< 150ms stays hidden).
  cursor = { x: 1919, y: 300 };
  await pollFn();
  assert.deepEqual(position, { x: 1918, y: 200 });

  now += 80;
  await pollFn();
  assert.deepEqual(position, { x: 1918, y: 200 });

  now += 80;
  await pollFn();
  assert.deepEqual(position, { x: 1878, y: 200 });

  enabled = false;
  await context.syncEdgeDock();
  assert.equal(alwaysOnTopCalls.at(-1), false);
  await stop();
});
