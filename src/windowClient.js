import { invoke } from "@tauri-apps/api/core";
import { platform as tauriPlatform } from "@tauri-apps/plugin-os";
import { resolveGlassMode } from "./glassAppearance.js";
import { t } from "./i18n.js";
import { detectRuntimePlatform, isDesktop } from "./platformDetection";
import {
  renderTrayQuotaBadge,
  trayBadgeKey,
} from "./trayBadge.js";
import {
  desyncHealRetryDelayMs,
  floatingViewportSize,
  isCursorInEdgeRevealZone,
  isDockAnchorPosition,
  isStableFloatingMode,
  monitorArea,
  monitorForWindowPosition,
  overlapArea,
  physicalWindowSize,
  verticalStripHoverLocalLayout,
  verticalStripHoverLayout,
  viewportCorrectedPhysicalSize,
} from "./windowGeometry";

const WINDOW_SIZES = {
  // minHeight 260 = 标题栏+周期签+摘要双块+底栏（约 208）+ 单行 Agent（52）：
  // Agent 只留一行时卡片允许收短，不再空一截（高度仍由内容自愈驱动）。
  compact: { width: 320, height: 320, minWidth: 320, minHeight: 260 },
  expanded: { width: 1120, height: 760, minWidth: 960, minHeight: 700 },
  // 横条高 28（26px 控件槽 + 呼吸），竖条宽 42：最小尺寸必须低于两者，
  // 否则窗口卡在下限上，内容测量再准也收不回去。
  strip: { width: 240, height: 28, minWidth: 28, minHeight: 28 },
};

// 卡片/胶囊的整体缩放系数（连续值）。窗口尺寸与页面 zoom 同乘一个系数，
// 比例不变所以不会变形；完整视图窗口本身可自由拖拽，不参与缩放（zoom 恒为 1）。
const UI_SCALE_KEY = "metrik:uiScale";
const UI_SCALE_RANGE = { min: 0.75, max: 2 };

function normalizeScale(value, range) {
  const parsed = Number.parseFloat(value);
  if (!Number.isFinite(parsed)) return 1;
  return Math.min(range.max, Math.max(range.min, parsed));
}

/// 连续缩放系数：parseFloat 后钳进范围，NaN/非数回退 1。
/// 旧档位值（1 / 1.25 / 1.5）都在范围内，存量存储自然兼容。
function normalizeUiScale(value) {
  return normalizeScale(value, UI_SCALE_RANGE);
}

function readStoredUiScale() {
  try {
    return normalizeUiScale(localStorage.getItem(UI_SCALE_KEY));
  } catch {
    return 1;
  }
}

let uiScale = readStoredUiScale();

/// 设置卡片/胶囊缩放系数（任意浮点，钳到 0.75–2.0）并持久化；
/// 下次进入卡片/胶囊时应用，返回实际生效值（调用方用它回填 UI 状态）。
function setWindowUiScale(scale) {
  uiScale = normalizeUiScale(scale);
  try {
    localStorage.setItem(UI_SCALE_KEY, String(uiScale));
  } catch {}
  return uiScale;
}

/// 窗口层当前实际使用的卡片/胶囊缩放系数（模块加载时已从存储归一化）。
function readUiScale() {
  return uiScale;
}

// 胶囊条的独立缩放系数：与小组件互不干扰（用户反馈共用一个比例不合适）。
const STRIP_SCALE_KEY = "metrik:stripScale";

function readStoredStripScale() {
  try {
    return normalizeUiScale(localStorage.getItem(STRIP_SCALE_KEY));
  } catch {
    return 1;
  }
}

let stripScale = readStoredStripScale();
let stripHoverRestore = null;
let stripControlsRestore = null;

/// 设置胶囊条缩放系数（钳到 0.75–2.0）并持久化；返回实际生效值。
/// 生效在形态切换里（进入胶囊条时应用），这里只管存储。
function setStripScale(scale) {
  stripScale = normalizeUiScale(scale);
  try {
    localStorage.setItem(STRIP_SCALE_KEY, String(stripScale));
  } catch {}
  return stripScale;
}

/// 窗口层当前实际使用的胶囊条缩放系数。
function readStripScale() {
  return stripScale;
}

// 各形态最近一次由内容测量收敛出的窗口尺寸（CSS px，跨会话持久化）。
// 变形首帧直接按它设置，避免"先按常量估计显示、240ms 后再跳到真实尺寸"
// 的两段式卡顿；内容变化时仍由测量观察器静悄悄修正。
const STRIP_SIZE_CACHE_KEY = "metrik:stripContentSize";
const COMPACT_HEIGHT_CACHE_KEY = "metrik:compactContentHeight";

function readJson(key) {
  try {
    const value = JSON.parse(localStorage.getItem(key) || "null");
    return value && typeof value === "object" ? value : null;
  } catch {
    return null;
  }
}

/// 只接受合理范围的缓存尺寸；损坏/越界一律丢弃回退常量。
function saneSize(value, minW, minH, maxW, maxH) {
  if (!value || !Number.isFinite(value.width) || !Number.isFinite(value.height)) return null;
  if (value.width < minW || value.width > maxW) return null;
  if (value.height < minH || value.height > maxH) return null;
  return { width: Math.round(value.width), height: Math.round(value.height) };
}

let stripSizeCache = readJson(STRIP_SIZE_CACHE_KEY) || {};
let compactHeightCache = saneSize(
  { width: 320, height: Number(readJson(COMPACT_HEIGHT_CACHE_KEY)?.height) },
  320, WINDOW_SIZES.compact.minHeight, 320, 2000,
)?.height || null;

/// 胶囊条变形时的首帧尺寸：优先上次测量缓存，没有就用常量估计。
function stripContentSize(orientation, fallback) {
  const cached = saneSize(stripSizeCache[orientation], 28, 28, 2000, 2000);
  return cached || fallback;
}

function rememberStripSize(width, height) {
  // 竖条恒为窄高、横条恒为宽矮，从尺寸本身推断方向。
  const orientation = height > width ? "vertical" : "horizontal";
  stripSizeCache = { ...stripSizeCache, [orientation]: { width, height } };
  try {
    localStorage.setItem(STRIP_SIZE_CACHE_KEY, JSON.stringify(stripSizeCache));
  } catch {}
}

function compactContentHeight(fallback) {
  return compactHeightCache || fallback;
}

function rememberCompactHeight(height) {
  compactHeightCache = height;
  try {
    localStorage.setItem(COMPACT_HEIGHT_CACHE_KEY, JSON.stringify({ height }));
  } catch {}
}

/// compact/strip 的窗口尺寸：乘各自缩放系数后取整到物理像素再下发，
/// 避免分数 DPI（125%/150%）下逻辑尺寸取整产生的半像素裁切。
/// 小组件用 uiScale（默认参数），胶囊条传自己的 stripScale。
async function scaledPhysicalSize(
  api,
  appWindow,
  width,
  height,
  scale = uiScale,
  targetScaleFactor = null,
) {
  const factor =
    Number.isFinite(targetScaleFactor) && targetScaleFactor > 0
      ? targetScaleFactor
      : await appWindow.scaleFactor().catch(() => 1);
  const physical = physicalWindowSize(width, height, scale, factor);
  return new api.PhysicalSize(physical.width, physical.height);
}

/// 内容缩放用 WebView 原生 zoom（等同浏览器 Ctrl+缩放）：视口单位、媒体查询
/// 全部自洽。CSS zoom 做不到——100vw 元素在 zoom 下会溢出视口（实测）。
async function applyWebviewZoom(factor) {
  if (!isDesktop()) return;
  const api = await import("@tauri-apps/api/webview");
  await api
    .getCurrentWebview()
    .setZoom(factor)
    .catch((error) => {
      // zoom 失败会让视口与物理尺寸失配（320 内容被裁），不能静默吞掉。
      console.warn("Unable to apply the webview zoom.", error);
    });
}

/// 启动时就地应用缩放系数（不走 applyWindowMode 的 hide/show，避免闪烁）。
/// strip 的启动尺寸由 strip 专属 effect 走 applyWindowMode，这里只管 compact。
async function applyStartupUiScale(mode, options = {}) {
  if (isMacPlatform() || mode !== "compact") return;
  const api = await windowApi();
  if (!api) return;
  const appWindow = api.getCurrentWindow();
  // Windows 与 Linux 首窗都以 hidden 创建（tauri.windows/linux.conf.json）：
  // 位置和首帧尺寸恢复后才首次显示，避免先在屏幕中央按默认尺寸闪现再
  // 跳走。Windows 在原生侧做原子条件显示，避免检查与 show 之间被隐藏/关闭的竞态。
  let revealAttempted = Boolean(options.keepHidden);
  let shown = false;
  const reveal = async () => {
    if (revealAttempted) return shown;
    revealAttempted = true;
    if (isWindowsPlatform()) {
      shown = await revealFloatingSurface("compact");
      return shown;
    }
    await appWindow.show().catch(() => {});
    await appWindow.setFocus().catch(() => {});
    await invoke("notify_surface_visibility").catch(() => {});
    shown = true;
    return shown;
  };
  try {
    await applyWebviewZoom(uiScale);
    const size = WINDOW_SIZES.compact;
    const height = compactContentHeight(size.height);
    const placement = await floatingPlacement(
      api,
      "compact",
      { width: size.width, height },
      uiScale,
    );
    // tauri.conf 的 320×320 只负责首帧；内容可能因 75% 缩放或单行 Agent
    // 收到更小，启动路径也必须像形态切换一样解除配置最小尺寸。
    await appWindow.setMinSize(null);
    // GTK 会把初始不可缩放的尺寸当成硬约束；这只在 Linux 启动路径解除。
    // Windows 保留原有的启动时锁定行为。
    if (isLinuxPlatform()) await appWindow.setResizable(true).catch(() => {});
    else await appWindow.setResizable(false);
    const physical = await scaledPhysicalSize(
      api,
      appWindow,
      size.width,
      height,
      uiScale,
      placement.monitor?.scaleFactor,
    );
    await appWindow.setSize(physical);
    // Windows 隐藏的 WebView2 视口不可靠：先显示再按实测视口校正，同
    // applyWindowMode 的 compact 路径。Linux 保持校正完再首次映射。
    if (!isLinuxPlatform()) {
      if (await reveal()) {
        await reconcileFloatingSizeAfterShow(
          api,
          appWindow,
          size.width,
          height,
          uiScale,
          physical,
        );
      }
    } else {
      await reconcileFloatingSizeAfterShow(
        api,
        appWindow,
        size.width,
        height,
        uiScale,
        physical,
      );
    }
  } catch (error) {
    // 隐藏状态下某些 GTK 合成器会暂时拒绝 resize；位置已经在前一步恢复，
    // 尺寸偏差由内容自愈观察器收敛。
    console.warn("Unable to apply the startup window size.", error);
  } finally {
    await reveal();
  }
}

/// 窗口重设尺寸后可能伸出屏幕（固定状态下竖条切横条最典型：位置不动、
/// 宽度暴涨，控制按钮全在屏幕外，固定态又没有拖拽区，用户就被锁死了）。
/// 把窗口钳回重叠面积最大的显示器工作区内；完全不与任何屏幕重叠时
/// 返回 false，由调用方居中。读不到坐标或显示器（登录初期、显示配置
/// 变动中的瞬时失败）时无从判断，保持原位并返回 true：居中会覆盖用户
/// 摆放的位置，下一次移动还会把居中坐标记成新位置。
/// knownOuter：调用方刚算出的物理尺寸。setSize 异步生效，紧接着读 outerSize
/// 会拿到旧值（实测拿到过 ~0），把变高的窗口钳错——传入时跳过 outerSize 读取。
async function clampIntoWorkArea(api, appWindow, knownOuter = null) {
  if (isLinuxPlatform() && !(await supportsGlobalWindowCoordinates())) return false;
  const [pos, readOuter, monitors] = await Promise.all([
    appWindow.outerPosition().catch(() => null),
    knownOuter ? null : appWindow.outerSize().catch(() => null),
    api.availableMonitors().catch(() => []),
  ]);
  const outer = knownOuter || readOuter;
  if (!pos || !outer || !(monitors || []).length) return true;
  let best = null;
  let bestOverlap = 0;
  monitors.forEach((monitor) => {
    const area = monitorArea(monitor);
    if (!area) return;
    const overlap = overlapArea({ x: pos.x, y: pos.y, width: outer.width, height: outer.height }, area);
    if (overlap > bestOverlap) {
      bestOverlap = overlap;
      best = area;
    }
  });
  if (!best) return false;
  const x = Math.min(Math.max(pos.x, best.x), Math.max(best.x, best.x + best.width - outer.width));
  const y = Math.min(Math.max(pos.y, best.y), Math.max(best.y, best.y + best.height - outer.height));
  if (x !== pos.x || y !== pos.y) {
    await appWindow.setPosition(new api.PhysicalPosition(Math.round(x), Math.round(y))).catch(() => {});
  }
  return true;
}

/// Windows 偶尔丢弃隐藏窗口的 setPosition：显示后校验一次坐标，
/// 与钳位/居中后的预期不符就补发并重新钳位（否则窗口"复位"到变形前位置）。
async function ensurePositionAfterShow(api, appWindow, target) {
  if (isLinuxPlatform() && !(await supportsGlobalWindowCoordinates())) return;
  if (!target) return;
  const current = await appWindow.outerPosition().catch(() => null);
  if (!current) return;
  if (Math.abs(current.x - target.x) <= 2 && Math.abs(current.y - target.y) <= 2) return;
  await appWindow
    .setPosition(new api.PhysicalPosition(Math.round(target.x), Math.round(target.y)))
    .catch(() => {});
  await clampIntoWorkArea(api, appWindow);
}

/// 形态记忆位置可能在另一台 DPI 不同的屏幕上。先用目标坐标选显示器，再用该
/// 显示器的 scaleFactor 算物理尺寸；不能先按当前屏幕算完再搬过去。
/// 记忆坐标来自 outerPosition()，但 Linux/GTK（GNOME X11 实测）下 setPosition
/// 把目标解释成内容区（inner）原点：直接回填 outer 坐标会让窗口再上移一截
/// 并在每次重启累计窗口管理器的装饰偏移。恢复时动态测量 inner−outer 偏移并
/// 补回目标，让内容区落在用户上次摆放的位置；不假设特定窗口管理器或固定像素。
/// Windows 无边框窗口内外坐标一致，Wayland 不走这条路径，偏移自然为 0。
async function positionRestoreOffset(api, appWindow) {
  if (!isLinuxPlatform() || !(await supportsGlobalWindowCoordinates())) {
    return { x: 0, y: 0 };
  }
  const read = async () => {
    const [outer, inner] = await Promise.all([
      appWindow.outerPosition().catch(() => null),
      appWindow.innerPosition().catch(() => null),
    ]);
    if (!outer || !inner) return null;
    const offset = {
      x: Math.round(inner.x - outer.x),
      y: Math.round(inner.y - outer.y),
    };
    return offset;
  };
  const first = await read();
  if (first && (first.x !== 0 || first.y !== 0)) return first;

  // GTK may report a temporary zero before the first map settles. One mapped
  // sample is enough: zero is also a legitimate decoration offset and must not
  // stall every frameless-window restore for another 1.5 seconds.
  await new Promise((resolve) => window.setTimeout(resolve, 150));
  return (await read()) || first || { x: 0, y: 0 };
}

async function floatingPlacement(api, mode, logicalSize, contentScale) {
  if (isLinuxPlatform() && !(await supportsGlobalWindowCoordinates())) {
    return { position: null, monitor: null };
  }
  const stored = readStoredPosition(mode);
  const requested = lastPositions[mode] || stored;
  if (!requested) return { position: null, monitor: null };
  const monitors = await api.availableMonitors().catch(() => []);
  const monitor = monitorForWindowPosition(
    monitors,
    requested,
    logicalSize,
    contentScale,
  );
  if (!monitor) return { position: null, monitor: null };
  const offset = isLinuxPlatform()
    ? await positionRestoreOffset(api, api.getCurrentWindow())
    : { x: 0, y: 0 };
  return {
    position: new api.PhysicalPosition(
      Math.round(requested.x + offset.x),
      Math.round(requested.y + offset.y),
    ),
    monitor,
  };
}

async function settleWebviewLayout() {
  if (typeof window === "undefined" || typeof window.requestAnimationFrame !== "function") {
    return;
  }
  await new Promise((resolve) => {
    let settled = false;
    const finish = () => {
      if (settled) return;
      settled = true;
      window.clearTimeout(timeout);
      resolve();
    };
    const timeout = window.setTimeout(finish, 120);
    window.requestAnimationFrame(() => {
      window.requestAnimationFrame(finish);
    });
  });
}

/// Windows 偶尔丢弃隐藏窗口的 setPosition，或在 show 后才完成 DPI 切换。
/// 最终以 CSS 视口为准：若 WebView2 还残留系统/浏览器 zoom，就用当前物理尺寸
/// 与实测视口反算窗口尺寸。只重复两次，避免异常瞬时值形成无限 resize 循环。
async function reconcileFloatingSizeAfterShow(
  api,
  appWindow,
  width,
  height,
  contentScale,
  previousPhysical,
) {
  await settleWebviewLayout();
  const factor = await appWindow.scaleFactor().catch(() => null);
  if (!Number.isFinite(factor) || factor <= 0) return previousPhysical;
  const monitor = await api.currentMonitor().catch(() => null);
  ({ width, height } = floatingViewportSize(
    width, height, contentScale, factor, monitor?.workArea?.size,
  ));
  const formulaPhysical = await scaledPhysicalSize(
    api,
    appWindow,
    width,
    height,
    contentScale,
    factor,
  );
  let current = await appWindow.innerSize().catch(() => null);
  let appliedPhysical = current || previousPhysical || formulaPhysical;

  const formulaMatches =
    current &&
    Math.abs(current.width - formulaPhysical.width) <= 1 &&
    Math.abs(current.height - formulaPhysical.height) <= 1;
  if (!formulaMatches) {
    appliedPhysical = formulaPhysical;
    await appWindow.setSize(formulaPhysical).catch((error) => {
      console.warn("Unable to apply the calculated floating window size.", error);
    });
    await settleWebviewLayout();
    current = await appWindow.innerSize().catch(() => null);
  }

  const viewportMatches = () =>
    Math.abs(window.innerWidth - width) <= 1 &&
    Math.abs(window.innerHeight - height) <= 1;
  if (viewportMatches()) {
    await clampIntoWorkArea(api, appWindow, current || appliedPhysical);
    return current || appliedPhysical;
  }

  // resize/show 的旧视口不能作为缩放依据。只恢复用户选择的比例，
  // 剩余误差交给物理尺寸校正，避免一次临时尺寸被永久写成 WebView zoom。
  await applyWebviewZoom(contentScale);
  await settleWebviewLayout();
  current = await appWindow.innerSize().catch(() => current);

  for (let pass = 0; pass < 2; pass += 1) {
    const viewportWidth = window.innerWidth;
    const viewportHeight = window.innerHeight;
    if (
      Math.abs(viewportWidth - width) <= 1 &&
      Math.abs(viewportHeight - height) <= 1
    ) {
      await clampIntoWorkArea(api, appWindow, appliedPhysical);
      return appliedPhysical;
    }

    const corrected = current
      ? viewportCorrectedPhysicalSize({
          currentPhysicalWidth: current.width,
          currentPhysicalHeight: current.height,
          viewportWidth,
          viewportHeight,
          expectedWidth: width,
          expectedHeight: height,
        })
      : null;
    appliedPhysical = corrected
      ? new api.PhysicalSize(
          Math.min(corrected.width, monitor?.workArea?.size.width ?? corrected.width),
          Math.min(corrected.height, monitor?.workArea?.size.height ?? corrected.height),
        )
      : formulaPhysical;
    await appWindow.setSize(appliedPhysical).catch((error) => {
      console.warn("Unable to reconcile the floating window size.", error);
    });
    await settleWebviewLayout();
    current = await appWindow.innerSize().catch(() => null);
  }

  if (
    Math.abs(window.innerWidth - width) <= 1 &&
    Math.abs(window.innerHeight - height) <= 1
  ) {
    await clampIntoWorkArea(api, appWindow, current || appliedPhysical);
    return current || appliedPhysical;
  }

  console.warn("Floating window viewport remains desynchronized.", {
    expectedWidth: width,
    expectedHeight: height,
    viewportWidth: window.innerWidth,
    viewportHeight: window.innerHeight,
    contentScale,
    scaleFactor: factor,
    targetPhysicalWidth: appliedPhysical.width,
    targetPhysicalHeight: appliedPhysical.height,
  });
  await clampIntoWorkArea(api, appWindow, appliedPhysical);
  return appliedPhysical;
}

// compact 与横/竖胶囊条各自记位，互不覆盖；expanded 不记位。
const POSITION_KEYS = {
  compact: "metrik:widgetPosition",
  "strip-horizontal": "metrik:stripHorizontalPosition",
  "strip-vertical": "metrik:stripVerticalPosition",
};

const lastPositions = {
  compact: null,
  "strip-horizontal": null,
  "strip-vertical": null,
};

function readStoredPosition(mode) {
  const key = POSITION_KEYS[mode];
  if (!key) return null;
  try {
    // 将已有横向胶囊条的位置作为一次性兼容回退，避免升级后丢失原有位置。
    const raw = JSON.parse(localStorage.getItem(key)
      || (mode === "strip-horizontal" ? localStorage.getItem("metrik:stripPosition") : "null"));
    if (!raw || !Number.isFinite(raw.x) || !Number.isFinite(raw.y)) return null;
    return raw;
  } catch {
    return null;
  }
}

/// 至少有一部分窗口落在某块屏幕（整屏，不扣任务栏）内才算有效坐标。
function touchesAnyMonitor(monitors, pos, size) {
  return (monitors || []).some((monitor) => {
    const left = monitor.position.x;
    const top = monitor.position.y;
    return (
      pos.x + size.width > left &&
      pos.x < left + monitor.size.width &&
      pos.y + size.height > top &&
      pos.y < top + monitor.size.height
    );
  });
}

/// 记住窗口的物理坐标（按形态分开记）；边缘挂靠把窗口滑出屏幕时不记，
/// 避免下次开机在屏外。
async function rememberWindowPosition(api, appWindow, mode) {
  if (isLinuxPlatform() && !(await supportsGlobalWindowCoordinates())) return;
  const key = POSITION_KEYS[mode];
  if (!key) return;
  const [pos, monitor, monitors] = await Promise.all([
    appWindow.outerPosition().catch(() => null),
    api.currentMonitor().catch(() => null),
    api.availableMonitors().catch(() => []),
  ]);
  if (!pos) return;
  // Windows 把最小化窗口报在 (-32000, -32000)：不是用户摆放，不记。
  if (pos.x <= -32000 || pos.y <= -32000) return;
  // 完全掉出所有屏幕的坐标不记（钳位/锚定失效的残留、拔了扩展屏），
  // 否则坏坐标会被持久化，以后每次进入该形态都恢复到屏外。
  const outer = await appWindow.outerSize().catch(() => null);
  if (outer && (monitors || []).length && !touchesAnyMonitor(monitors, pos, outer)) return;
  if (monitor) {
    const workArea = monitor.workArea || {
      position: monitor.position,
      size: monitor.size,
    };
    const left = workArea.position.x;
    const top = workArea.position.y;
    const right = left + workArea.size.width;
    const bottom = top + workArea.size.height;
    // 边缘挂靠收起后只剩一条细边：四个方向都不能覆盖正常位置记忆。
    if (pos.x < left || pos.x > right - 24 || pos.y < top || pos.y > bottom - 24) return;
  }
  lastPositions[mode] = pos;
  localStorage.setItem(key, JSON.stringify({ x: pos.x, y: pos.y }));
  if (isLinuxPlatform()) {
    const inner = await appWindow.innerPosition().catch(() => null);
    const offsetX = inner ? Math.round(inner.x - pos.x) : 0;
    const offsetY = inner ? Math.round(inner.y - pos.y) : 0;
    await invoke("persist_linux_startup_position", {
      x: Math.round(pos.x),
      y: Math.round(pos.y),
      offsetX,
      offsetY,
    }).catch((error) => {
      console.warn("Unable to persist the Linux startup position.", error);
    });
  }
}

/// 启动时把窗口放回该形态上次的位置；坐标已不在任何显示器上（拔了扩展屏等）时居中。
async function restoreWindowPosition(mode = "compact") {
  // macOS 面板永远贴着菜单栏图标，没有"上次的位置"这回事。Linux 在 X11
  // 会话恢复坐标；Wayland 协议不暴露全局坐标，由能力探测自动跳过。
  if (isMacPlatform() || (isLinuxPlatform() && !(await supportsGlobalWindowCoordinates()))) return;
  const api = await windowApi();
  if (!api) return;
  const stored = readStoredPosition(mode);
  if (!stored) return;

  const appWindow = api.getCurrentWindow();
  const [size, monitors] = await Promise.all([
    appWindow.outerSize().catch(() => null),
    api.availableMonitors().catch(() => []),
  ]);
  const fallback = WINDOW_SIZES[mode] || WINDOW_SIZES.compact;
  const width = size?.width || fallback.width;
  const height = size?.height || fallback.height;
  if (!touchesAnyMonitor(monitors, stored, { width, height })) return;

  lastPositions[mode] = new api.PhysicalPosition(stored.x, stored.y);
  const offset = isLinuxPlatform()
    ? await positionRestoreOffset(api, appWindow)
    : { x: 0, y: 0 };
  await appWindow
    .setPosition(new api.PhysicalPosition(
      Math.round(stored.x + offset.x),
      Math.round(stored.y + offset.y),
    ))
    .catch(() => {});
}

/// 托盘右键"显示完整视图"：让用户从胶囊/卡片直达完整视图，不必先弹出卡片
/// 再点展开。变形仍由前端做（Windows 单窗口变形），托盘只发意图。
/// macOS 的完整视图是独立窗口，由 macos.rs 的菜单栏负责，不发这个事件。
async function onTrayShowExpanded(handler) {
  if (!isDesktop()) return () => {};
  const { listen } = await import("@tauri-apps/api/event");
  return listen("tray://show-expanded", () => handler());
}

async function getSurfaceVisibility() {
  if (!isDesktop() || isMacPlatform()) {
    return { compact: true, strip: false, expanded: false };
  }
  return invoke("get_surface_visibility").catch(() => ({
    compact: true,
    strip: false,
    expanded: false,
  }));
}

const pendingSurfaceToggles = new Set();

async function setSurfaceVisible(surface, visible, nav = null) {
  if (!isDesktop() || isMacPlatform()) return;
  const task = invoke("set_surface_visible", {
    surface,
    visible: Boolean(visible),
    nav: nav || null,
  });
  pendingSurfaceToggles.add(task);
  try {
    await task;
  } finally {
    pendingSurfaceToggles.delete(task);
  }
}

async function drainFrontendSurfaceToggles() {
  while (pendingSurfaceToggles.size > 0) {
    await Promise.allSettled(Array.from(pendingSurfaceToggles));
  }
}

function parseStoredSurfaceBool(raw) {
  if (raw === "true") return true;
  if (raw === "false") return false;
  return null;
}

/// Windows 首次升级迁移旧版 localStorage 启动偏好：
/// - 合法布尔值直接采纳，缺失或损坏字段由旧 `metrik:viewMode` 补齐，避免半迁移同时打开两窗；
/// - 精确的旧版 `false/false` 可能是 v0.23.15 误写的瞬态隐藏：若旧 `metrik:viewMode` 为 `"strip"`
///   则优先恢复胶囊条，否则回退卡片。迁移入 SQLite 后所有四种组合（含纯托盘）均原样保留。
function parseWindowsLegacyStartupSurfacePrefs(readItem = (key) => localStorage.getItem(key)) {
  const storedCompact = parseStoredSurfaceBool(readItem("metrik:surfaceCompactVisible"));
  const storedStrip = parseStoredSurfaceBool(readItem("metrik:surfaceStripVisible"));
  const legacyViewMode = readItem("metrik:viewMode");
  const hintStrip = legacyViewMode === "strip";
  const hintCompact = !hintStrip;

  if (storedCompact === null && storedStrip === null) {
    return { compact: hintCompact, strip: hintStrip };
  }

  const compact = storedCompact ?? hintCompact;
  const strip = storedStrip ?? hintStrip;
  if (!compact && !strip) {
    return hintStrip ? { compact: false, strip: true } : { compact: true, strip: false };
  }
  return { compact, strip };
}

/// Linux 启动偏好读取（保持既有 localStorage 行为不变）。
function parseLinuxStartupSurfacePrefs(readItem = (key) => localStorage.getItem(key)) {
  const storedCompact = readItem("metrik:surfaceCompactVisible");
  const storedStrip = readItem("metrik:surfaceStripVisible");
  if (storedCompact !== null || storedStrip !== null) {
    const compact = storedCompact !== "false";
    const strip = storedStrip === "true";
    // 防止上次全部关掉导致冷启动无任何可见窗口
    return compact || strip ? { compact, strip } : { compact: true, strip: false };
  }
  const legacyStrip = readItem("metrik:viewMode") === "strip";
  return { compact: !legacyStrip, strip: legacyStrip };
}

async function restoreFloatingSurfaces({ compact, strip }) {
  const fallback = { compact: Boolean(compact), strip: Boolean(strip) };
  if (!isDesktop() || !isWindowsPlatform()) return fallback;
  const resolved = await invoke("restore_floating_surfaces", fallback).catch(() => null);
  if (resolved && typeof resolved.compact === "boolean" && typeof resolved.strip === "boolean") {
    return resolved;
  }
  return fallback;
}

async function revealFloatingSurface(surface) {
  if (!isDesktop() || !isWindowsPlatform()) return false;
  return Boolean(await invoke("reveal_floating_surface", { surface }).catch(() => false));
}

async function flushSurfacePreferences({ lockForExit = false } = {}) {
  if (!isDesktop() || !isWindowsPlatform()) return;
  await invoke("flush_surface_preferences", { lockForExit: Boolean(lockForExit) });
}

async function reopenSurfacePreferenceAdmission() {
  if (!isDesktop() || !isWindowsPlatform()) return;
  await invoke("reopen_surface_preference_admission").catch(() => {});
}

async function notifySurfaceVisibility() {
  if (!isDesktop() || isMacPlatform()) return;
  await invoke("notify_surface_visibility").catch(() => {});
}

async function onSurfaceVisibilityChanged(handler) {
  if (!isDesktop() || isMacPlatform()) return () => {};
  const { listen } = await import("@tauri-apps/api/event");
  return listen("metrik://surface-visibility", (event) => handler(event.payload || {}));
}

async function onPanelNav(handler) {
  if (!isDesktop()) return () => {};
  const { listen } = await import("@tauri-apps/api/event");
  return listen("metrik://panel-nav", (event) => handler(event.payload));
}

async function takePendingPanelNav() {
  if (!isDesktop()) return null;
  return invoke("take_pending_panel_nav").catch(() => null);
}

async function isSurfaceVisibilityRequested(surface) {
  if (!isDesktop() || isMacPlatform()) return true;
  return invoke("is_surface_visibility_requested", { surface }).catch(() => true);
}

/// 跨窗口实时状态同步（卡片 / 胶囊 / 主面板共享设置与缩放）。
/// 附带发送窗口 label 与递增序号 seq，监听方跳过自身广播并忽略陈旧事件。
let lastBroadcastSeq = 0;

async function broadcastStateSync(key, value) {
  if (!isDesktop()) return;
  const api = await windowApi();
  const source = api?.getCurrentWindow?.().label || "";
  const seq = Math.max(Date.now(), lastBroadcastSeq + 1);
  lastBroadcastSeq = seq;
  const { emit } = await import("@tauri-apps/api/event");
  await emit("metrik://state-sync", { key, value, source, seq }).catch(() => {});
}

async function onStateSync(handler) {
  if (!isDesktop()) return () => {};
  const api = await windowApi();
  const selfLabel = api?.getCurrentWindow?.().label || "";
  const { listen } = await import("@tauri-apps/api/event");
  return listen("metrik://state-sync", (event) => {
    const payload = event.payload || {};
    if (payload.source && selfLabel && payload.source === selfLabel) return;
    handler(payload);
  });
}

/// mac 外观改动（玻璃浓度）的跨窗口广播：设置页开在独立的完整视图窗口，
/// 面板是另一个 webview 实例。WKWebView 的 storage 事件不跨窗口触发
/// （每个窗口是独立 process pool），所以走 Tauri 事件总线；emit 也会回到
/// 发送方自己，监听方要能幂等处理。其它平台单窗口，不用广播。
async function broadcastMacAppearance(payload) {
  if (!isDesktop() || !isMacPlatform()) return;
  const { emit } = await import("@tauri-apps/api/event");
  await emit("metrik://mac-appearance", payload).catch(() => {});
}

async function onMacAppearance(handler) {
  if (!isDesktop() || !isMacPlatform()) return () => {};
  const { listen } = await import("@tauri-apps/api/event");
  return listen("metrik://mac-appearance", (event) => handler(event.payload || {}));
}

/// macOS 的设置页与菜单栏面板是两个独立 WebView。Agent 选择必须走事件总线，
/// 不能依赖 localStorage 的 storage 事件（WKWebView 不会跨这两个窗口派发它）。
async function broadcastMacAgentSelection(agents) {
  if (!isDesktop() || !isMacPlatform()) return;
  const { emit } = await import("@tauri-apps/api/event");
  // 先落库为后端权威选择，再通知其它窗口；接收窗口收到事件后会立刻刷新
  // 菜单栏状态项，顺序反过来会让它读到落库前的旧选择。
  await invoke("set_macos_agent_selection", { agents });
  await emit("metrik://mac-agent-selection", { agents }).catch(() => {});
}

/// 后端持久化的 macOS Agent 权威选择。各窗口 localStorage 互不同步（独立
/// WebView），本地值只是缓存；空数组表示后端还没保存过（首次启动）。
async function getMacAgentSelection() {
  if (!isDesktop() || !isMacPlatform()) return [];
  return invoke("get_macos_agent_selection").catch(() => []);
}

async function onMacAgentSelection(handler) {
  if (!isDesktop() || !isMacPlatform()) return () => {};
  const { listen } = await import("@tauri-apps/api/event");
  return listen("metrik://mac-agent-selection", (event) => handler(event.payload || {}));
}

/// 拖动结束后持久化窗口位置（compact 与 strip 各记各的；expanded 不记）。
async function startPositionMemory(getMode) {
  if (isMacPlatform() || (isLinuxPlatform() && !(await supportsGlobalWindowCoordinates()))) {
    return () => {};
  }
  const api = await windowApi();
  if (!api) return () => {};
  const appWindow = api.getCurrentWindow();
  let timer = null;
  const unlistenPromise = appWindow.onMoved(() => {
    const mode = getMode();
    if (!POSITION_KEYS[mode] || !isStableFloatingMode(mode, Boolean(stripHoverRestore))) return;
    window.clearTimeout(timer);
    timer = window.setTimeout(() => {
      if (!isStableFloatingMode(getMode(), Boolean(stripHoverRestore))) return;
      rememberWindowPosition(api, appWindow, mode).catch(() => {});
    }, 400);
  });
  return async () => {
    window.clearTimeout(timer);
    const unlisten = await unlistenPromise.catch(() => null);
    unlisten?.();
  };
}

function isWindowsPlatform() {
  return runtimePlatform() === "windows";
}

/// Ubuntu 24.04 的受支持 Linux 壳层以 Wayland 为基线。不能把 Linux 当成
/// Windows 来承诺全局坐标、DWM 材质或任务栏原生样式。
function isLinuxPlatform() {
  return runtimePlatform() === "linux";
}

let globalWindowCoordinatesPromise = null;

/// Windows 始终支持全局窗口坐标；Linux 只在 X11 启用。结果按 WebView 生命周期
/// 缓存，避免拖动与内容尺寸观察器反复跨 IPC 查询环境。
async function supportsGlobalWindowCoordinates() {
  if (isMacPlatform()) return false;
  if (!isLinuxPlatform()) return true;
  if (!isDesktop()) return false;
  if (!globalWindowCoordinatesPromise) {
    globalWindowCoordinatesPromise = invoke("linux_supports_global_window_coordinates")
      .then(Boolean)
      .catch(() => false);
  }
  return globalWindowCoordinatesPromise;
}

/// macOS 上小插件是菜单栏面板（NSPanel）：位置由托盘图标决定；零占地摘要直接
/// 画进菜单栏状态图标，不使用 strip 悬浮窗。窗口按钮/挂靠/位置记忆/置顶由平台语义取代。
function isMacPlatform() {
  return runtimePlatform() === "macos";
}

/// 桌面包优先使用 Tauri 编译期写入的平台值，避免 WebView user-agent 变化让
/// macOS 误入 Windows 的 strip 分支。纯网页预览才使用 UA 兜底。
function runtimePlatform() {
  let nativePlatform = null;
  if (isDesktop()) {
    try {
      nativePlatform = tauriPlatform();
    } catch {
      // 开发预览或插件尚未初始化时继续走 UA 兜底。
    }
  }
  const userAgent = typeof navigator === "undefined" ? "" : navigator.userAgent;
  return detectRuntimePlatform(nativePlatform, userAgent);
}

async function windowApi() {
  if (!isDesktop()) return null;
  return import("@tauri-apps/api/window");
}

async function makeWebviewTransparent() {
  const api = await import("@tauri-apps/api/webview");
  await api.getCurrentWebview().setBackgroundColor([0, 0, 0, 0]);
}

/// macOS 的完整视图是一个独立的标准窗口（原生红绿灯、可缩放、进 Dock），
/// 由后端创建；面板保持原样，不变形。
async function openExpandedWindow(nav) {
  if (!isDesktop()) return;
  await invoke("open_expanded_window", { nav: nav || null });
}

/// 按用户选择更新 macOS 菜单栏 Agent 状态项；null 表示该 Agent 没有可靠的
/// 官方额度，后端会显示 "--"，不会填零或伪造数字。
async function updateMacStatusItems(items) {
  if (!isDesktop() || !isMacPlatform()) return;
  await invoke("update_macos_status_items", {
    agents: items.map((item) => item.agent),
    remaining: items.map((item) =>
      Number.isFinite(item.remaining) ? item.remaining : null,
    ),
    stale: items.map((item) => Boolean(item.stale)),
  });
}

/// 把列表最上方 Agent 的余量画进 Windows 任务栏托盘图标。spec 为 null 时
/// 恢复应用默认图标。同一状态只下发一次：快照每次刷新都会重跑，但数字没变
/// 就不该再碰托盘。下发失败不记账，下一次快照会自动重试。
let appliedTrayBadgeKey = null;

async function updateTrayQuotaBadge(spec) {
  if (!isDesktop() || !isWindowsPlatform()) return;
  const nextKey = spec ? trayBadgeKey(spec) : null;
  if (nextKey === appliedTrayBadgeKey) return;
  if (!spec) {
    await invoke("set_tray_quota_icon", { icon: null, tooltip: null });
    appliedTrayBadgeKey = null;
    return;
  }
  const rendered = renderTrayQuotaBadge(spec.percent, spec.stale);
  await invoke("set_tray_quota_icon", {
    icon: {
      rgba: Array.from(rendered.rgba),
      width: rendered.width,
      height: rendered.height,
    },
    tooltip: spec.tooltip,
  });
  appliedTrayBadgeKey = nextKey;
}

async function applyWindowMode(mode, options = {}) {
  // macOS 的完整视图是独立窗口；菜单栏 NSPanel 只保留 compact 卡片。
  if (isMacPlatform()) {
    if (!isDesktop()) return;
    // 首帧直接用上次内容测量的高度（同 Windows 的尺寸缓存），避免两段式跳变。
    await resizeMacosPanel({ height: compactContentHeight(WINDOW_SIZES.compact.height) });
    return;
  }

  const api = await windowApi();
  if (!api) return;

  const appWindow = api.getCurrentWindow();
  const size = WINDOW_SIZES[mode] || WINDOW_SIZES.compact;

  // 详情卡借用同一个 HWND 临时扩窗。任何真正的形态切换都先恢复胶囊基准
  // 几何；否则下面的记位会保存透明承载区坐标，卸载清理还会在完整视图
  // 显示后把大窗口重新拖回胶囊位置。
  await hideStripDetailPopup();
  await collapseVerticalStripHover();

  // 变形前记下离开的悬浮形态的坐标：compact/横条/竖条各记各的，互不污染
  // （以前无条件写 lastPositions.compact，从胶囊条进大视图会把小插件的
  // 记忆污染成胶囊条坐标，回来时就"复位"了）。同形态重入（启动恢复、
  // 自检重断言）不是变形，不记。
  if (
    POSITION_KEYS[options.fromPositionMode]
    && options.fromPositionMode !== options.positionMode
  ) {
    await rememberWindowPosition(api, appWindow, options.fromPositionMode);
  }

  if (mode === "expanded") {
    // 完整视图是常规窗口：一律解除置顶。固定（置顶 + 锁位置）只属于
    // compact/strip 悬浮形态，否则 1120x760 的大窗口盖住所有应用切不走。
    await appWindow.setAlwaysOnTop(false).catch(() => {});
    if (isLinuxPlatform()) await setPinnedHoverBehavior(false);
    // 小插件不占任务栏；完整视图是常规窗口，要出现在任务栏里。
    // 无边框窗口的任务栏按钮由 WS_EX_APPWINDOW 决定，setSkipTaskbar 补不上它，
    // 所以走后端改窗口样式；样式必须在隐藏状态下改，重新显示后 shell 才重读。
    await appWindow.hide().catch(() => {});
    // 卡片/胶囊的缩放系数不进完整视图；完整视图窗口本身可自由拖拽，
    // 不需要内容缩放（zoom 恒为 1）。藏起来再改，避免闪缩放跳变。
    await applyWebviewZoom(1);
    await appWindow.setSkipTaskbar(false).catch(() => {});
    await invoke("set_taskbar_button", { visible: true }).catch(() => {});
    const monitor = await api.currentMonitor().catch(() => null);
    const workArea = monitor?.workArea?.size?.toLogical(monitor.scaleFactor);
    const targetWidth = Math.min(size.width, Math.max(WINDOW_SIZES.compact.width, (workArea?.width || size.width) - 32));
    const targetHeight = Math.min(size.height, Math.max(WINDOW_SIZES.compact.height, (workArea?.height || size.height) - 32));
    const minWidth = Math.min(size.minWidth, targetWidth);
    const minHeight = Math.min(size.minHeight, targetHeight);
    await appWindow.setMinSize(null);
    await appWindow.setResizable(true);
    await appWindow.setMaximizable(true);
    await appWindow.setMinSize(new api.LogicalSize(minWidth, minHeight));
    await appWindow.setSize(new api.LogicalSize(targetWidth, targetHeight));
    if (isLinuxPlatform()) await appWindow.center().catch(() => {});
    else await appWindow.center();
    await appWindow.show().catch(() => {});
    await appWindow.setFocus().catch(() => {});
    return;
  }

  if (await appWindow.isMaximized().catch(() => false)) {
    await appWindow.unmaximize();
  }
  await appWindow.hide().catch(() => {});
  // 卡片与胶囊各有独立缩放系数，互不干扰；藏起来再改，避免闪缩放跳变。
  await applyWebviewZoom(mode === "strip" ? stripScale : uiScale);
  await appWindow.setSkipTaskbar(true).catch(() => {});
  await invoke("set_taskbar_button", { visible: false }).catch(() => {});
  await appWindow.setMinSize(null);
  await appWindow.setMaximizable(false);

  if (mode === "strip") {
    const width = Math.max(size.minWidth, Math.round(options.width || size.width));
    const height = Math.max(size.minHeight, Math.round(options.height || size.height));
    const placement = await floatingPlacement(
      api,
      options.positionMode || "strip-horizontal",
      { width, height },
      stripScale,
    );
    // 先恢复目标位置；窗口 DPI 变化后再按目标显示器 factor 设尺寸。
    if (placement.position) {
      await appWindow.setPosition(placement.position).catch(() => {});
    }
    const physical = await scaledPhysicalSize(
      api,
      appWindow,
      width,
      height,
      stripScale,
      placement.monitor?.scaleFactor,
    );
    // tauri.conf 的初始 resizable:false 会让 GTK 把启动尺寸写成固定约束，必须
    // 先解除才能收成短边 40px 的胶囊。Linux 下此后保持 resizable:true：Tao
    // 文档明确指出再次切回 false 会附带至少 100px 的限制，实机会被 Mutter
    // 撑成 200×200 大框。内容观察器会把任何意外的手动尺寸变化立即校正回
    // 设计值，页面也不提供缩放控件。
    if (isLinuxPlatform()) await appWindow.setResizable(true).catch(() => {});
    await appWindow.setSize(physical).catch((error) => {
      console.warn("Unable to apply the strip window size.", error);
    });
    // 缩放只走设置页滑杆：原生无边框窗口的 resize 命中区覆盖所有边，
    // 限制不到四角（0.11.0–0.11.1 的拖拽缩放因此移除）。
    if (!isLinuxPlatform()) await appWindow.setResizable(false);
    // 伸出屏幕的部分钳回工作区（挂靠残留、方向切换变宽等）；
    // 完全不在任何屏幕上（拔了扩展屏等）时居中，胶囊条永远看得见、够得着。
    const clamped = await clampIntoWorkArea(api, appWindow, physical);
    if (!clamped) {
      if (isLinuxPlatform()) await appWindow.center().catch(() => {});
      else await appWindow.center();
    }
    // 钳位/居中后的最终坐标是显示后校验的基准。
    const stripFinal = await appWindow.outerPosition().catch(() => null);
    const shown = isWindowsPlatform()
      ? await revealFloatingSurface("strip")
      : await isSurfaceVisibilityRequested("strip");
    if (shown) {
      if (!isWindowsPlatform()) {
        await appWindow.show().catch(() => {});
        await invoke("notify_surface_visibility").catch(() => {});
      }
      await ensurePositionAfterShow(api, appWindow, stripFinal);
      await reconcileFloatingSizeAfterShow(
        api,
        appWindow,
        width,
        height,
        stripScale,
        physical,
      );
      if (!isWindowsPlatform()) {
        await appWindow.setFocus().catch(() => {});
      }
    }
    return;
  }

  const compactHeight = compactContentHeight(size.height);
  const placement = await floatingPlacement(
    api,
    "compact",
    { width: size.width, height: compactHeight },
    uiScale,
  );
  // compact 与 strip 一样先到目标屏，再按目标 DPI 算尺寸。
  if (placement.position) {
    await appWindow.setPosition(placement.position).catch(() => {});
  }
  const compactPhysical = await scaledPhysicalSize(
    api,
    appWindow,
    size.width,
    compactHeight,
    uiScale,
    placement.monitor?.scaleFactor,
  );
  // setSize 失败不能中断 apply（窗口会停在 hidden 状态）：告警后继续，
  // 尺寸偏差由内容自愈观察器收敛。
  try {
    await appWindow.setSize(compactPhysical);
  } catch (error) {
    console.warn("Unable to apply the compact window size.", error);
  }
  // 缩放只走设置页滑杆（同胶囊条，拖拽缩放在 0.11.0–0.11.1 后移除）。
  if (!isLinuxPlatform()) {
    await appWindow.setResizable(false);
  }

  if (placement.position) {
    // 缩放系数调大后，记忆位置 + 新尺寸可能伸出屏幕，钳回工作区。
    await clampIntoWorkArea(api, appWindow, compactPhysical);
  } else {
    // Wayland 可以拒绝客户端指定位置；尺寸仍然有效，摆放交给合成器即可。
    if (isLinuxPlatform()) await appWindow.center().catch(() => {});
    else await appWindow.center();
  }
  // 钳位/居中后的最终坐标是显示后校验的基准。
  const compactFinal = await appWindow.outerPosition().catch(() => null);
  await appWindow.show().catch(() => {});
  await ensurePositionAfterShow(api, appWindow, compactFinal);
  await reconcileFloatingSizeAfterShow(
    api,
    appWindow,
    size.width,
    compactHeight,
    uiScale,
    compactPhysical,
  );
  if (isLinuxPlatform()) await appWindow.setResizable(false).catch(() => {});
  await appWindow.setFocus().catch(() => {});
}

/// 胶囊条格数或方向变化时只调尺寸，不走 hide/show，避免闪烁。
async function resizeStripWindow({ width, height }) {
  if (isMacPlatform()) {
    return;
  }
  const api = await windowApi();
  if (!api) return;
  const appWindow = api.getCurrentWindow();
  const size = WINDOW_SIZES.strip;
  const targetWidth = Math.max(size.minWidth, Math.round(width || size.width));
  const targetHeight = Math.max(size.minHeight, Math.round(height || size.height));
  // 变形前记下贴边状态：用户把条贴在屏幕右/下缘时，方向切换或格数变化
  // 只改尺寸会把它从边缘"撕"下来（只保左上角），必须按原贴边重新锚定。
  const coordinateAware = !isLinuxPlatform() || await supportsGlobalWindowCoordinates();
  const [pos, outer, monitor] = await Promise.all([
    appWindow.outerPosition().catch(() => null),
    appWindow.outerSize().catch(() => null),
    api.currentMonitor().catch(() => null),
  ]);
  const workArea = monitor?.workArea;
  const anchor = { right: false, bottom: false };
  if (coordinateAware && pos && outer && workArea) {
    const workRight = workArea.position.x + workArea.size.width;
    const workBottom = workArea.position.y + workArea.size.height;
    anchor.right = Math.abs(pos.x + outer.width - workRight) <= 8;
    anchor.bottom = Math.abs(pos.y + outer.height - workBottom) <= 8;
  }
  let physical = await scaledPhysicalSize(
    api,
    appWindow,
    targetWidth,
    targetHeight,
    stripScale,
    monitor?.scaleFactor,
  );
  await appWindow.setSize(physical).catch((error) => {
    console.warn("Unable to resize the strip window.", error);
  });
  physical = await reconcileFloatingSizeAfterShow(
    api,
    appWindow,
    targetWidth,
    targetHeight,
    stripScale,
    physical,
  );
  // 测量收敛出的尺寸记作下次变形的首帧（否则首帧永远是常量估计）。
  rememberStripSize(targetWidth, targetHeight);
  if (!coordinateAware) return;
  if ((anchor.right || anchor.bottom) && pos && workArea) {
    // 新尺寸必须用自己算出的 physical：setSize 是异步生效的，紧接着读
    // outerSize 会拿到旧值（Windows 实测拿到过 ~0），把窗口锚出屏幕。
    const workRight = workArea.position.x + workArea.size.width;
    const workBottom = workArea.position.y + workArea.size.height;
    const nextX = anchor.right ? workRight - physical.width : pos.x;
    const nextY = anchor.bottom ? workBottom - physical.height : pos.y;
    await appWindow
      .setPosition(new api.PhysicalPosition(Math.round(nextX), Math.round(nextY)))
      .catch(() => {});
  }
  // 变宽/变高可能把窗口顶出屏幕（固定态没有拖拽区，一出去就够不着了）；
  // 钳位用刚算出的 physical（setSize 异步生效，此刻读 outerSize 是旧值）；
  // 完全掉出所有屏幕时居中找回，胶囊条永远看得见、够得着。
  const clamped = await clampIntoWorkArea(api, appWindow, physical);
  if (!clamped) await appWindow.center().catch(() => {});
}

/// Windows 与 Linux 竖向胶囊悬停时临时扩出一个透明画布承载详情卡。
/// Windows/X11 用全局坐标保持原条身位置；Wayland 只改变本地尺寸，向右展开，
/// 最终摆放交给合成器。关闭时恢复悬停前的尺寸以及可用时的全局位置。
async function expandVerticalStripHover(
  { width, height, railWidth, railHeight, anchorY, cardHeight },
  onPredictedLayout = null,
  onBeforeGrowInPlace = null,
) {
  if (!isWindowsPlatform() && !isLinuxPlatform()) return null;
  const api = await windowApi();
  if (!api) return null;
  const appWindow = api.getCurrentWindow();
  const coordinateAware = !isLinuxPlatform() || await supportsGlobalWindowCoordinates();
  const [currentPosition, currentSize, monitor, factor] = await Promise.all([
    coordinateAware ? appWindow.outerPosition().catch(() => null) : null,
    appWindow.outerSize().catch(() => null),
    api.currentMonitor().catch(() => null),
    appWindow.scaleFactor().catch(() => 1),
  ]);
  const workArea = monitor?.workArea;
  if (!currentSize || (coordinateAware && (!currentPosition || !workArea))) return null;
  const fresh = !stripHoverRestore;
  if (fresh) {
    stripHoverRestore = {
      position: currentPosition,
      size: currentSize,
      width: railWidth,
      height: railHeight,
    };
  }
  const base = stripHoverRestore;
  const scale = stripScale * factor;
  ({ width, height } = floatingViewportSize(width, height, stripScale, factor, workArea?.size));
  let physical = await scaledPhysicalSize(api, appWindow, width, height, stripScale, factor);
  const hoverLayoutFor = (targetSize) => verticalStripHoverLayout({
    railPosition: base.position,
    railSize: base.size,
    workArea: {
      x: workArea.position.x,
      y: workArea.position.y,
      width: workArea.size.width,
      height: workArea.size.height,
    },
    targetSize,
    anchorY: anchorY * scale,
    cardHeight: cardHeight * scale,
    margin: 8 * scale,
  });
  const predictedLayout = coordinateAware ? hoverLayoutFor(physical) : null;
  if (coordinateAware && !predictedLayout) return null;
  // 新画面出来之前，DWM 会把旧的窄画面贴在新窗口原点上；原点左移时胶囊就
  // 在左边停留，直到新画面出来。启动后第一次扩宽要等 GPU 分配大尺寸合成画面
  // （见 waitForViewportWidth），实测停留 40–300ms。所以每次从收起态展开都先
  // 保持原点原地扩宽——旧画面仍贴在胶囊原位——等新尺寸的画面出来再挪原点，
  // 挪原点时只剩约 1 帧残影。原地扩宽前回调方要把条身切到左上对齐，新画面里
  // 胶囊才仍在原位。
  if (fresh && predictedLayout && onBeforeGrowInPlace && isWindowsPlatform()) {
    onBeforeGrowInPlace();
    await setWindowBounds(appWindow, base.position, physical);
    await waitForViewportWidth(width);
  }
  // Windows 会在 resize 与随后的 move 之间绘制中间帧（胶囊横跳、跳出鼠标
  // 命中区触发收回）：位置与尺寸作为一次原生变更下发，随后只核对。
  await setWindowBounds(
    appWindow,
    predictedLayout
      ? new api.PhysicalPosition(Math.round(predictedLayout.x), Math.round(predictedLayout.y))
      : null,
    physical,
  );
  // 原生窗口已经换了原点，条身的 CSS 偏移必须马上跟上；等下面的布局稳定
  // 与复核走完再提交，旧偏移会让胶囊在新窗口里错位好几帧。
  if (predictedLayout) onPredictedLayout?.(hoverLayoutResult(predictedLayout));
  // 悬停画布是临时几何，不能反算 zoom，也不能经过通用钳位再次移动条身。
  await settleWebviewLayout();
  physical = await appWindow.innerSize().catch(() => physical);
  if (!coordinateAware) {
    const local = verticalStripHoverLocalLayout({
      targetHeight: physical.height / scale,
      anchorY,
      cardHeight,
      margin: 8,
      pointerMargin: 22,
    });
    if (!local) return null;
    return {
      // Wayland cannot reveal the screen side. Growing toward the local right
      // keeps the rail at the window origin and lets the compositor constrain it.
      side: "left",
      cardCenterY: local.cardCenter,
      pointerY: local.pointerY,
      railOffsetY: 0,
    };
  }
  const layout = hoverLayoutFor(physical);
  if (!layout) return null;
  await appWindow
    .setPosition(new api.PhysicalPosition(Math.round(layout.x), Math.round(layout.y)))
    .catch(() => {});
  return hoverLayoutResult(layout);

  function hoverLayoutResult(native) {
    const cardCenterY = native.cardCenter / scale;
    const railOffsetY = native.railOffsetY / scale;
    const pointerY = Math.min(
      Math.max(anchorY + railOffsetY - cardCenterY + cardHeight / 2, 22),
      Math.max(cardHeight - 22, 22),
    );
    return {
      side: native.side,
      cardCenterY,
      pointerY,
      railOffsetY,
    };
  }
}

async function showStripDetailPopup({
  agentId,
  cell,
  anchorY,
  stripScale: scaleOverride,
  glassTint,
  glassInk,
  glassAlpha,
  shellGlassAlpha,
}) {
  if (typeof isDesktop !== "function" || !isDesktop() || !isWindowsPlatform()) return null;
  if (typeof invoke !== "function") return null;
  const api = await windowApi();
  if (!api) return null;
  const appWindow = api.getCurrentWindow();
  const [railPosition, railSize, monitor, factor] = await Promise.all([
    appWindow.outerPosition().catch(() => null),
    appWindow.outerSize().catch(() => null),
    api.currentMonitor().catch(() => null),
    appWindow.scaleFactor().catch(() => 1),
  ]);
  const workArea = monitor?.workArea;
  if (!railPosition || !railSize || !workArea) return null;
  const effectiveScale = Number.isFinite(scaleOverride) && scaleOverride > 0
    ? scaleOverride
    : stripScale;
  return invoke("request_strip_detail", {
    payload: {
      agentId,
      cell,
      anchorY,
      railPosition: { x: railPosition.x, y: railPosition.y },
      railSize: { width: railSize.width, height: railSize.height },
      workArea: {
        x: workArea.position.x,
        y: workArea.position.y,
        width: workArea.size.width,
        height: workArea.size.height,
      },
      stripScale: effectiveScale,
      scaleFactor: factor,
      glassTint,
      glassInk,
      glassAlpha,
      shellGlassAlpha,
    },
  }).catch(() => null);
}

async function hideStripDetailPopup() {
  if (typeof isDesktop !== "function" || !isDesktop() || !isWindowsPlatform()) return;
  if (typeof invoke !== "function") return;
  await invoke("hide_strip_detail").catch(() => {});
}

async function onStripDetailClosed(handler) {
  if (typeof isDesktop !== "function" || !isDesktop() || !isWindowsPlatform()) return () => {};
  const { listen } = await import("@tauri-apps/api/event");
  return listen("metrik://strip-detail-closed", () => handler());
}

async function collapseVerticalStripHover() {
  if ((!isWindowsPlatform() && !isLinuxPlatform()) || !stripHoverRestore) return;
  const restore = stripHoverRestore;
  const api = await windowApi();
  if (!api) {
    stripHoverRestore = null;
    return;
  }
  const appWindow = api.getCurrentWindow();
  try {
    await applyWebviewZoom(stripScale);
    await setWindowBounds(appWindow, restore.position, restore.size);
    rememberStripSize(restore.width, restore.height);
  } finally {
    stripHoverRestore = null;
  }
}

/// 等 WebView 视口达到目标 CSS 宽度，并跨过新尺寸的首次合成。冷启动后 GPU
/// 第一次为大尺寸分配合成画面时，渲染会停顿约 200ms（无脚本、无布局，长帧
/// 记录可见），停顿前还会照常跑一两次 rAF——所以要连等三次 rAF 才能确定
/// 新尺寸的画面已经出来；预热过之后三次 rAF 只有几十毫秒。视口最多等
/// 200ms、合成最多等 600ms，超时照常继续，悬停不能因此卡住。
async function waitForViewportWidth(cssWidth) {
  if (typeof window === "undefined" || typeof window.requestAnimationFrame !== "function") return;
  const deadline = Date.now() + 200;
  while (Math.abs(window.innerWidth - cssWidth) > 1 && Date.now() < deadline) {
    await new Promise((resolve) => window.setTimeout(resolve, 8));
  }
  await new Promise((resolve) => {
    const timeout = window.setTimeout(resolve, 600);
    let frames = 0;
    const tick = () => {
      frames += 1;
      if (frames < 3) {
        window.requestAnimationFrame(tick);
        return;
      }
      window.clearTimeout(timeout);
      resolve();
    };
    window.requestAnimationFrame(tick);
  });
}

/// 位置与尺寸作为一次原生变更下发（Windows 走 set_window_bounds 的单次
/// SetWindowPos）。其它平台、没有位置或命令失败时退回同时发出两次调用。
async function setWindowBounds(appWindow, position, size) {
  if (position && isWindowsPlatform()) {
    try {
      await invoke("set_window_bounds", {
        x: Math.round(position.x),
        y: Math.round(position.y),
        width: Math.round(size.width),
        height: Math.round(size.height),
      });
      return;
    } catch (error) {
      console.warn("Unable to apply the window bounds atomically.", error);
    }
  }
  const mutations = [appWindow.setSize(size).catch(() => {})];
  if (position) mutations.push(appWindow.setPosition(position).catch(() => {}));
  await Promise.all(mutations);
}

/// 控制按钮就地展开会经 fit 观察器把窗口临时加高/加宽；展开前记下原生
/// 几何，收起时一次性还原。收起若改走 resizeStripWindow，setSize 后面
/// 跟着 reconcile 的多轮 setSize 和贴边锚定的 setPosition——WebView2 在
/// 每段几何事务之间都可能画出中间帧（用户实拍：收起时空玻璃长条和
/// 底部残影框闪好几帧才消失）。还原的是展开前刚验证过的稳定几何，
/// 不需要再 reconcile。
async function beginStripControlsExpand() {
  if (isMacPlatform()) return;
  // 点 … 时详情卡可能还开着，此刻的原生几何是透明承载区而非条身；
  // 先收回悬停扩窗再捕获，否则收起菜单会把条身还原到承载区左缘。
  await hideStripDetailPopup();
  await collapseVerticalStripHover();
  // 已有待还原的几何说明上一次收起还没落地（快速连点 ⋯）：旧值才是
  // 收起态的稳定几何，不能被当前展开态覆盖。
  if (stripControlsRestore) return;
  const api = await windowApi();
  if (!api) return;
  const appWindow = api.getCurrentWindow();
  const [position, size, factor] = await Promise.all([
    appWindow.outerPosition().catch(() => null),
    appWindow.outerSize().catch(() => null),
    appWindow.scaleFactor().catch(() => 1),
  ]);
  if (!size) return;
  const scale = stripScale * (Number.isFinite(factor) && factor > 0 ? factor : 1);
  stripControlsRestore = {
    position,
    size,
    cssWidth: size.width / scale,
    cssHeight: size.height / scale,
  };
}

async function collapseStripControlsExpand() {
  const restore = stripControlsRestore;
  stripControlsRestore = null;
  if (!restore || isMacPlatform()) return;
  const api = await windowApi();
  if (!api) return;
  const appWindow = api.getCurrentWindow();
  // 尺寸与位置作为一次原生变更下发：Windows 会在两段原生变更之间画
  // 中间帧，就是收起时肉眼可见的一跳。几何来自展开前的稳定状态，不再过
  // reconcile/锚定；极端情况（展开期间改了 DPI/缩放）由 fit 观察器
  // 在 DOM 收起后按测量值兜底修正。
  await setWindowBounds(appWindow, restore.position, restore.size);
  rememberStripSize(Math.round(restore.cssWidth), Math.round(restore.cssHeight));
}

function cancelStripControlsExpand() {
  stripControlsRestore = null;
}

/// 小组件内容（Agent 行数）变化时只调高度，宽度恒为 320，不走 hide/show。
/// 上限取工作区高度留 48px 呼吸位（CSS px），超出部分由列表内部滚动承担。
async function resizeCompactWindow({ height }) {
  if (isMacPlatform()) return;
  const api = await windowApi();
  if (!api) return;
  const appWindow = api.getCurrentWindow();
  const size = WINDOW_SIZES.compact;
  let targetHeight = Math.max(size.minHeight, Math.round(height));
  const [factor, monitor] = await Promise.all([
    appWindow.scaleFactor().catch(() => 1),
    api.currentMonitor().catch(() => null),
  ]);
  if (monitor?.workArea?.size?.height) {
    const capCss = monitor.workArea.size.height / factor / uiScale - 48;
    targetHeight = Math.min(targetHeight, Math.max(size.minHeight, Math.floor(capCss)));
  }
  let physical = await scaledPhysicalSize(
    api,
    appWindow,
    size.width,
    targetHeight,
    uiScale,
    factor,
  );
  await appWindow.setSize(physical).catch((error) => {
    console.warn("Unable to resize the compact window.", error);
  });
  physical = await reconcileFloatingSizeAfterShow(
    api,
    appWindow,
    size.width,
    targetHeight,
    uiScale,
    physical,
  );
  // 高度收敛值记作下次变形的首帧。
  rememberCompactHeight(targetHeight);
  if (isLinuxPlatform() && !(await supportsGlobalWindowCoordinates())) return;
  // 变高可能把窗口底边顶出屏幕；钳位用刚算出的 physical（setSize 异步生效，
  // 此刻读 outerSize 是旧值）；完全掉出所有屏幕时居中找回。
  const clamped = await clampIntoWorkArea(api, appWindow, physical);
  if (!clamped) await appWindow.center().catch(() => {});
}

/// DPI 变化（拖到另一台显示器、系统改缩放）后按当前缩放系数重算 compact
/// 物理尺寸：zoom 不变、不 hide/show，只把视口校正回 320 CSS px。
/// 否则 zoom 与物理尺寸失配时视口缩成 ~256px，320 的最小内容宽度被裁。
/// isLatest 来自调用方的窗口校正代次，失配自愈期间用户又触发别的事务时
/// 中途让位；retryDelay 由测试注入，生产走 desyncHealRetryDelayMs。
const COMPACT_REASSERT_PASSES = 3;

async function reassertCompactSize(scaleFactor = null, isLatest = null, retryDelay = desyncHealRetryDelayMs) {
  if (isMacPlatform()) return;
  const api = await windowApi();
  if (!api) return;
  const appWindow = api.getCurrentWindow();
  const size = WINDOW_SIZES.compact;
  const height = compactContentHeight(size.height);
  for (let pass = 0; ; pass += 1) {
    if (isLatest && !isLatest()) return;
    await applyWebviewZoom(uiScale);
    const physical = await scaledPhysicalSize(
      api,
      appWindow,
      size.width,
      height,
      uiScale,
      scaleFactor,
    );
    await appWindow.setSize(physical).catch((error) => {
      console.warn("Unable to reassert the compact window size.", error);
    });
    await reconcileFloatingSizeAfterShow(
      api,
      appWindow,
      size.width,
      height,
      uiScale,
      physical,
    );
    if (pass >= COMPACT_REASSERT_PASSES) return;
    // WebView2 的合成/zoom 迁就晚于 setSize 返回时，第一轮事务后视口仍可能
    // 差几个像素（用户实拍：切外观后右列被裁 + 滚动条要挂 2s 节流一整圈）。
    // 视口落位前按升级节奏原地追试，落位即止，不退回外层慢节流。
    const factor = await appWindow.scaleFactor().catch(() => 1);
    const monitor = await api.currentMonitor().catch(() => null);
    const expected = floatingViewportSize(
      size.width,
      height,
      uiScale,
      factor,
      monitor?.workArea?.size,
    );
    if (
      Math.abs(window.innerWidth - expected.width) <= 1
      && Math.abs(window.innerHeight - expected.height) <= 1
    ) {
      return;
    }
    await new Promise((resolve) => {
      setTimeout(resolve, retryDelay(pass + 1));
    });
  }
}

/// strip 不能只靠 DOM ResizeObserver：跨屏时 WebView 的 CSS 视口可能仍认为自己
/// 完整，真正被裁的是外层 HWND。DPI 事件必须像 compact 一样直接重断言。
async function reassertStripSize({ width, height, scaleFactor = null }) {
  if (isMacPlatform()) return;
  await hideStripDetailPopup();
  await collapseVerticalStripHover();
  const api = await windowApi();
  if (!api) return;
  const appWindow = api.getCurrentWindow();
  const size = WINDOW_SIZES.strip;
  const targetWidth = Math.max(size.minWidth, Math.round(width || size.width));
  const targetHeight = Math.max(size.minHeight, Math.round(height || size.height));
  await applyWebviewZoom(stripScale);
  const physical = await scaledPhysicalSize(
    api,
    appWindow,
    targetWidth,
    targetHeight,
    stripScale,
    scaleFactor,
  );
  await appWindow.setSize(physical).catch((error) => {
    console.warn("Unable to reassert the strip window size.", error);
  });
  await reconcileFloatingSizeAfterShow(
    api,
    appWindow,
    targetWidth,
    targetHeight,
    stripScale,
    physical,
  );
}

/// 卡片实时等比例缩放（拖拽角标或设置页滑杆联动）：不 hide/show，
/// 直接同步更新 WebView zoom 与窗口物理尺寸；松手（persist=true）后再做视口校验与工作区钳位。
async function applyLiveCompactScale(nextScale, { persist = false } = {}) {
  if (isMacPlatform()) return readUiScale();
  const normalized = persist ? setWindowUiScale(nextScale) : normalizeUiScale(nextScale);
  uiScale = normalized;
  const api = await windowApi();
  if (!api) return normalized;
  const appWindow = api.getCurrentWindow();
  const size = WINDOW_SIZES.compact;
  const height = compactContentHeight(size.height);
  await applyWebviewZoom(normalized);
  const physical = await scaledPhysicalSize(api, appWindow, size.width, height, normalized);
  await appWindow.setSize(physical).catch(() => {});
  if (persist) {
    await clampIntoWorkArea(api, appWindow, physical);
    await reconcileFloatingSizeAfterShow(api, appWindow, size.width, height, normalized, physical);
  }
  return normalized;
}

/// 胶囊条实时等比例缩放（拖拽末端或设置页滑杆联动）：不 hide/show。
/// 落盘时保留贴右/贴底边锚定，防止缩小后脱离屏幕边缘。
async function applyLiveStripScale(nextScale, { width, height } = {}, { persist = false } = {}) {
  if (isMacPlatform()) return readStripScale();
  const normalized = persist ? setStripScale(nextScale) : normalizeUiScale(nextScale);
  stripScale = normalized;
  const api = await windowApi();
  if (!api) return normalized;
  const appWindow = api.getCurrentWindow();
  const size = WINDOW_SIZES.strip;
  const targetWidth = Math.max(size.minWidth, Math.round(width || size.width));
  const targetHeight = Math.max(size.minHeight, Math.round(height || size.height));
  await hideStripDetailPopup();
  await collapseVerticalStripHover();
  const coordinateAware = !isLinuxPlatform() || await supportsGlobalWindowCoordinates();
  const [pos, outer, monitor] = persist && coordinateAware
    ? await Promise.all([
        appWindow.outerPosition().catch(() => null),
        appWindow.outerSize().catch(() => null),
        api.currentMonitor().catch(() => null),
      ])
    : [null, null, null];
  const workArea = monitor?.workArea;
  const anchor = { right: false, bottom: false };
  if (persist && coordinateAware && pos && outer && workArea) {
    const workRight = workArea.position.x + workArea.size.width;
    const workBottom = workArea.position.y + workArea.size.height;
    anchor.right = Math.abs(pos.x + outer.width - workRight) <= 8;
    anchor.bottom = Math.abs(pos.y + outer.height - workBottom) <= 8;
  }
  await applyWebviewZoom(normalized);
  let physical = await scaledPhysicalSize(
    api,
    appWindow,
    targetWidth,
    targetHeight,
    normalized,
    monitor?.scaleFactor,
  );
  await appWindow.setSize(physical).catch(() => {});
  if (persist) {
    physical = await reconcileFloatingSizeAfterShow(
      api,
      appWindow,
      targetWidth,
      targetHeight,
      normalized,
      physical,
    );
    if (coordinateAware && (anchor.right || anchor.bottom) && pos && workArea) {
      const workRight = workArea.position.x + workArea.size.width;
      const workBottom = workArea.position.y + workArea.size.height;
      const nextX = anchor.right ? workRight - physical.width : pos.x;
      const nextY = anchor.bottom ? workBottom - physical.height : pos.y;
      await appWindow
        .setPosition(new api.PhysicalPosition(Math.round(nextX), Math.round(nextY)))
        .catch(() => {});
    }
    await clampIntoWorkArea(api, appWindow, physical);
  }
  return normalized;
}

/// macOS 菜单栏面板的高度跟随内容（宽度恒为 compact 设计宽，不做缩放——
/// 面板是系统 UI 的一部分，尺寸固定；缩放系数只属于 Windows 小插件）。
/// 面板顶部锚定菜单栏图标，长高向下延伸——macos.rs 的 resize_panel 会
/// 在尺寸变化后重算锚点，不会漂移。高度按屏幕可用高钳一次，
/// 面板不能长出屏幕底。
async function resizeMacosPanel({ width = WINDOW_SIZES.compact.width, height }) {
  if (!isDesktop() || !isMacPlatform()) return;
  const maxHeight = Math.max(40, Math.floor((window.screen?.availHeight || 900) - 80));
  await invoke("resize_macos_panel", {
    width: Math.round(width),
    height: Math.min(Math.round(height), maxHeight),
  }).catch(() => {});
}

/// 显示器 DPI 变化时回调；调用方据此重算悬浮形态的物理尺寸。
async function onScaleFactorChanged(handler) {
  if (!isDesktop() || isMacPlatform()) return () => {};
  const api = await windowApi();
  if (!api) return () => {};
  const unlistenPromise = api
    .getCurrentWindow()
    .onScaleChanged(({ payload }) => handler(payload));
  return async () => {
    const unlisten = await unlistenPromise.catch(() => null);
    unlisten?.();
  };
}

/// 返回实际生效的材质："native"（系统模糊已启用）、"alpha"（真实窗口
/// Alpha）、"css"（原生不可用，由 CSS 近实心玻璃承担外观）或 "off"。
async function setWindowGlass(enabled, radius = 12) {
  if (!isDesktop()) return resolveGlassMode({ enabled });
  if (isWindowsPlatform()) {
    // Keep one immutable composition strategy for the entire lifetime of the
    // Windows widget. Switching the HWND between HostBackdrop/Acrylic and clear
    // alpha leaves WebView2 on a white redirection surface on current Win11.
    // Coffee CLI avoids that failure by relying on the creation-time
    // `transparent: true` WebView and drawing every material as a single CSS
    // surface. Do not reset WebView2's background at runtime: that also turns
    // external backdrop-filter sampling into an opaque white capture surface.
    return resolveGlassMode({ enabled, trueAlphaAvailable: true });
  }
  if (isLinuxPlatform()) {
    // WebKitGTK/Wayland 没有跨 GNOME、KDE 和 X11 都一致的原生 blur 协议。
    // 明确使用 CSS 表面，避免 setEffects 看似成功却渲染成不透明/黑底。
    return resolveGlassMode({ enabled });
  }
  const api = await windowApi();
  if (!api) return enabled ? "css" : "off";
  const appWindow = api.getCurrentWindow();
  if (!enabled) {
    await appWindow.clearEffects();
    return "off";
  }
  if (isMacPlatform()) {
    // WKWebView 的不透明底色会盖住窗口的 vibrancy 层，先让它透明。
    await makeWebviewTransparent();
  }
  try {
    // macOS 的 vibrancy 是单选的：hudWindow 是系统 HUD 浮层一族的材质，
    // 比 menu 更薄更清透，跟随系统外观。面板是 nonactivating（永远不会成为
    // key window），state 必须锁 active，否则材质一直是失焦的发灰态。
    // 浓度不在这里调——CSS 按滑杆在 vibrancy 之上叠深浅可调的罩层。
    await appWindow.setEffects(
      isMacPlatform()
        ? { effects: ["hudWindow"], state: "active", radius }
        : { effects: ["blur"] },
    );
    return "native";
  } catch (error) {
    console.warn("Native window effects unavailable, using CSS glass.", error);
    return "css";
  }
}

const DOCK_TRIGGER_PX = 8;
const DOCK_PEEK_PX = 2;
const DOCK_REVEAL_EDGE_PX = 2;
const DOCK_REVEAL_DELAY_MS = 150;
const DOCK_HIDE_DELAY_MS = 900;
const DOCK_POLL_MS = 80;

let edgeDockSync = null;

function syncEdgeDock() {
  return edgeDockSync ? edgeDockSync() : Promise.resolve();
}

let pinnedHoverBehaviorQueue = Promise.resolve();
let pinnedHoverEnabled = false;
let pinnedHoverNative = false;
let pinnedHoverInputsInstalled = false;
let pinnedHoverTargetOpacity = 0;

function applyPinnedHoverAppearance(inside) {
  const root = document.documentElement;
  root.dataset.pinnedHoverActive = pinnedHoverEnabled && inside ? "true" : "false";
}

/// Wayland/浏览器预览没有全局坐标，只能在窗口仍能收到的本地边界事件上回落。
/// X11 的主通道直接改 GTK 顶层窗口 opacity，不经过这里或 WebKit 事件。
function ensurePinnedHoverInputs() {
  if (pinnedHoverInputsInstalled) return;
  pinnedHoverInputsInstalled = true;
  const onPointerOver = () => {
    if (pinnedHoverEnabled && !pinnedHoverNative) applyPinnedHoverAppearance(true);
  };
  const onPointerOut = (event) => {
    if (pinnedHoverEnabled && !pinnedHoverNative && !event.relatedTarget) {
      applyPinnedHoverAppearance(false);
    }
  };
  window.addEventListener("pointerover", onPointerOver, true);
  window.addEventListener("pointerout", onPointerOut, true);
}

/// 串行同步置顶悬停监视器。窗口变形和 React StrictMode 都可能连续重断言
/// 置顶状态；若让这些 IPC 并发，迟到的旧请求会覆盖最终配置。
function setPinnedHoverBehavior(enabled) {
  // 置顶悬停（含原生 X11 与 Wayland 本地回落）是 Linux shell 专属能力。
  // Windows 继续保留原有的置顶窗口交互，不加载状态、事件或 CSS 回落。
  if (!isLinuxPlatform()) return Promise.resolve();
  const requested = Boolean(enabled);
  const requestedOpacity = pinnedHoverTargetOpacity;
  pinnedHoverBehaviorQueue = pinnedHoverBehaviorQueue
    .catch(() => {})
    .then(async () => {
      ensurePinnedHoverInputs();
      pinnedHoverEnabled = requested;
      // Linux 先按原生通道处理，避免 IPC 返回前的 pointerover 把 CSS opacity
      // 置零；命令若确认是 Wayland/连接失败，再切到本地回落。
      pinnedHoverNative = requested && isDesktop() && isLinuxPlatform();
      applyPinnedHoverAppearance(false);

      let native = false;
      if (isDesktop()) {
        native = await invoke("configure_pinned_hover", {
          enabled: requested,
          targetOpacity: requestedOpacity,
        })
          .then(Boolean)
          .catch((error) => {
            console.warn("Unable to configure pinned hover behavior.", error);
            return false;
          });
      }
      pinnedHoverNative = requested && native;
      document.documentElement.dataset.pinnedHoverDriver = pinnedHoverNative
        ? "native-x11"
        : "local";
      if (!pinnedHoverNative && requested) {
        const hovered = document.querySelector(".widget-shell:hover, .strip-shell:hover");
        applyPinnedHoverAppearance(Boolean(hovered));
      }
    });
  return pinnedHoverBehaviorQueue;
}

function setPinnedHoverTargetOpacity(opacity) {
  if (!isLinuxPlatform()) return;
  const parsed = Number(opacity);
  pinnedHoverTargetOpacity = Number.isFinite(parsed)
    ? Math.min(1, Math.max(0, parsed))
    : 0;
  if (pinnedHoverEnabled) setPinnedHoverBehavior(true);
}

/// 边缘挂靠：默认关闭（可由用户在设置中开启）。未固定的卡片和胶囊条可贴四边自动收起，
/// 只留一条极细边缘；仅当指针贴到屏幕最外侧 2px 边缘并停留 150ms 后才弹出，避免路过误触。
async function startEdgeDock({ getMode, getPinned, getEnabled = () => false }) {
  // Wayland 不提供全局指针与窗口坐标；Linux 的 X11 会话可以正常启用。
  if (isMacPlatform() || (isLinuxPlatform() && !(await supportsGlobalWindowCoordinates()))) {
    return () => {};
  }
  const api = await windowApi();
  if (!api) return () => {};
  const win = api.getCurrentWindow();
  let dock = null; // { edge, x, y, width, height, left, top, right, bottom, scale }
  let hidden = false;
  let disposed = false;
  let outsideSinceMs = null;
  let revealHoverSinceMs = null;
  let checkTimer;
  let pollTimer;
  let alwaysOnTopQueue = Promise.resolve();

  const canDock = () => isStableFloatingMode(
    getMode(),
    Boolean(stripHoverRestore),
  );
  const clamp = (value, min, max) => Math.max(min, Math.min(max, value));
  const peek = () => Math.max(2, Math.round(DOCK_PEEK_PX * dock.scale));
  const exposedPosition = () => ({ x: dock.x, y: dock.y });
  const hiddenPosition = () => {
    const visible = peek();
    switch (dock.edge) {
      case "bottom": return { x: dock.x, y: dock.bottom - visible };
      case "left": return { x: dock.left - dock.width + visible, y: dock.y };
      case "right": return { x: dock.right - visible, y: dock.y };
      default: return { x: dock.x, y: dock.top - dock.height + visible };
    }
  };
  const slideTo = async (position) => {
    if (!dock) return;
    await win.setPosition(new api.PhysicalPosition(position.x, position.y)).catch(() => {});
  };
  const setDockAlwaysOnTop = (enabled) => {
    const requested = Boolean(enabled);
    // 释放旧挂靠与重新贴边可能前后紧邻；原生调用必须按请求顺序落地，
    // 否则迟到的 false 会覆盖新挂靠刚写入的 true。
    alwaysOnTopQueue = alwaysOnTopQueue
      .catch(() => {})
      .then(() => win.setAlwaysOnTop(requested).catch(() => {}));
    return alwaysOnTopQueue;
  };

  const stopPoll = () => {
    window.clearInterval(pollTimer);
    pollTimer = undefined;
  };

  // 用户从已挂靠的边缘开始拖动时只清理旧状态，不把窗口“恢复”回旧锚点。
  // 否则仍在运行的轮询会把拖动中的光标判为离开旧窗口，900ms 后强制拉回。
  const releaseDockForDrag = () => {
    dock = null;
    hidden = false;
    outsideSinceMs = null;
    revealHoverSinceMs = null;
    stopPoll();
    setDockAlwaysOnTop(getPinned());
  };

  const undock = async () => {
    if (dock && hidden) await slideTo(exposedPosition());
    dock = null;
    hidden = false;
    outsideSinceMs = null;
    revealHoverSinceMs = null;
    stopPoll();
    await setDockAlwaysOnTop(getPinned());
  };

  const poll = async () => {
    if (disposed || !dock) return;
    if (!getEnabled() || getPinned() || !canDock()) {
      await undock();
      return;
    }
    const cursor = await api.cursorPosition().catch(() => null);
    if (!cursor || !dock) return;
    if (hidden) {
      const onEdge = isCursorInEdgeRevealZone(cursor, dock, DOCK_REVEAL_EDGE_PX);
      if (!onEdge) {
        revealHoverSinceMs = null;
        return;
      }
      revealHoverSinceMs = revealHoverSinceMs ?? Date.now();
      if (Date.now() - revealHoverSinceMs >= DOCK_REVEAL_DELAY_MS) {
        hidden = false;
        revealHoverSinceMs = null;
        outsideSinceMs = null;
        await slideTo(exposedPosition());
      }
      return;
    }
    const insideWindow =
      cursor.x >= dock.x && cursor.x <= dock.x + dock.width
      && cursor.y >= dock.y && cursor.y <= dock.y + dock.height;
    if (insideWindow) {
      outsideSinceMs = null;
      return;
    }
    outsideSinceMs = outsideSinceMs ?? Date.now();
    if (Date.now() - outsideSinceMs >= DOCK_HIDE_DELAY_MS) {
      hidden = true;
      outsideSinceMs = null;
      revealHoverSinceMs = null;
      await hideStripDetailPopup();
      await slideTo(hiddenPosition());
    }
  };

  const check = async () => {
    if (disposed) return;
    if (!getEnabled() || !canDock() || getPinned()) {
      if (dock) await undock();
      return;
    }
    let pos;
    let size;
    let monitor;
    try {
      [pos, size, monitor] = await Promise.all([
        win.outerPosition(),
        win.outerSize(),
        api.currentMonitor(),
      ]);
    } catch {
      return;
    }
    if (!pos || !size || !monitor) return;
    const workArea = monitor.workArea || { position: monitor.position, size: monitor.size };
    const left = workArea.position.x;
    const top = workArea.position.y;
    const right = left + workArea.size.width;
    const bottom = top + workArea.size.height;
    const scale = monitor.scaleFactor || 1;
    if (hidden && dock) {
      const parked = hiddenPosition();
      if (Math.abs(pos.x - parked.x) <= 2 && Math.abs(pos.y - parked.y) <= 2) return;
    }
    const nearest = [
      { edge: "left", distance: Math.abs(pos.x - left) },
      { edge: "right", distance: Math.abs(pos.x + size.width - right) },
      { edge: "top", distance: Math.abs(pos.y - top) },
      { edge: "bottom", distance: Math.abs(pos.y + size.height - bottom) },
    ].sort((a, b) => a.distance - b.distance)[0];
    if (!nearest || nearest.distance > Math.round(DOCK_TRIGGER_PX * scale)) {
      if (dock) await undock();
      return;
    }
    const edge = nearest.edge;
    const x = edge === "left" ? left : edge === "right" ? right - size.width
      : clamp(pos.x, left, Math.max(left, right - size.width));
    const y = edge === "top" ? top : edge === "bottom" ? bottom - size.height
      : clamp(pos.y, top, Math.max(top, bottom - size.height));
    dock = { edge, x, y, width: size.width, height: size.height, left, top, right, bottom, scale };
    hidden = false;
    outsideSinceMs = null;
    revealHoverSinceMs = null;
    await slideTo(exposedPosition());
    await setDockAlwaysOnTop(true);
    if (!pollTimer) pollTimer = window.setInterval(poll, DOCK_POLL_MS);
  };

  edgeDockSync = () => check();

  const onMove = (event) => {
    if (dock) {
      const anchor = hidden ? hiddenPosition() : exposedPosition();
      if (!isDockAnchorPosition(event?.payload, anchor)) releaseDockForDrag();
    }
    window.clearTimeout(checkTimer);
    checkTimer = window.setTimeout(check, 220);
  };
  const unlistenPromise = win.onMoved(onMove);
  check();

  return async () => {
    disposed = true;
    edgeDockSync = null;
    stopPoll();
    window.clearTimeout(checkTimer);
    const unlisten = await unlistenPromise.catch(() => null);
    unlisten?.();
    if (dock) await undock();
    await alwaysOnTopQueue.catch(() => {});
  };
}

/// 让完整视图的原生窗口主题跟随用户选择（macOS 标题栏）；"自动"传 null 交回系统。
/// 后端只在 macOS 生效，其它平台与非桌面环境安静跳过。
async function setNativeTheme(theme) {
  if (!isDesktop()) return;
  await invoke("set_native_theme", { theme: theme ?? null }).catch(() => {});
}

async function setWindowPinned(pinned) {
  const api = await windowApi();
  if (!api) return;
  await api.getCurrentWindow().setAlwaysOnTop(pinned);
  // 悬停监视器与原生置顶状态共用同一条已串行化的窗口动作链，避免 React
  // effect 的严格模式清理晚到一步、把已经置顶的监视器再次关掉。
  if (isLinuxPlatform()) await setPinnedHoverBehavior(pinned);
}

/// 胶囊条用显式原生拖动代替 data-tauri-drag-region：开始拖动前必须先让详情
/// 扩窗完整收回，否则它保存的旧坐标会在拖动结束后把窗口搬回原位。
/// 控制菜单展开期间同样可以拖动：展开前记下的坐标随之作废，收起时只还原
/// 尺寸，否则指针离开、菜单收起的那一刻窗口会跳回拖动前的位置。
async function startWindowDragging() {
  if (isMacPlatform()) return;
  await hideStripDetailPopup();
  const api = await windowApi();
  if (!api) return;
  if (stripControlsRestore) stripControlsRestore = { ...stripControlsRestore, position: null };
  await api.getCurrentWindow().startDragging();
}

/// Linux 托盘菜单的“置顶/取消置顶”请求。其 payload 是后端已经切换过的目标值，
/// 前端只负责把窗口与持久化状态同步到该值。
async function onTrayPinnedChange(handler) {
  if (!isDesktop() || !isLinuxPlatform()) return () => {};
  const { listen } = await import("@tauri-apps/api/event");
  return listen("tray://set-pinned", (event) => handler(Boolean(event.payload)));
}

/// 从设置页变更置顶后刷新 Linux 托盘项的文字；其它平台没有该菜单。
async function syncLinuxTrayPinned(pinned) {
  if (!isDesktop() || !isLinuxPlatform()) return;
  await invoke("sync_linux_tray_pinned", { pinned: Boolean(pinned) }).catch(() => {});
}

async function autostartApi() {
  if (!isDesktop()) return null;
  return import("@tauri-apps/plugin-autostart");
}

/// 检查更新（设置页手动点击，或启动后及持续运行时每天自动检查；后者可在设置关闭）。
/// 返回 null 表示已是最新（或非桌面环境）。
async function checkForUpdate() {
  if (!isDesktop()) return null;
  const { check } = await import("@tauri-apps/plugin-updater");
  const update = await check();
  if (!update) return null;
  return { version: update.version, notes: update.body || "", update };
}

/// 下载并安装；安装包的 minisign 签名由更新器校验，签名不符会直接失败。
async function installUpdate(update, onProgress) {
  let downloaded = 0;
  let total = 0;
  const onEvent = (event) => {
    if (event.event === "Started") {
      total = event.data.contentLength || 0;
    } else if (event.event === "Progress") {
      downloaded += event.data.chunkLength || 0;
      onProgress?.(total ? Math.min(100, Math.round((downloaded / total) * 100)) : null);
    }
  };
  const releaseUpdate = async () => {
    if (typeof update?.close === "function") {
      await update.close().catch(() => {});
    } else if (typeof update?.downloadedBytes?.close === "function") {
      await update.downloadedBytes.close().catch(() => {});
    }
  };
  let lockedForExit = false;
  try {
    if (typeof update.download === "function" && typeof update.install === "function") {
      await update.download(onEvent);
      await drainFrontendSurfaceToggles();
      await flushSurfacePreferences({ lockForExit: true });
      lockedForExit = true;
      await update.install();
    } else {
      await drainFrontendSurfaceToggles();
      await flushSurfacePreferences({ lockForExit: true });
      lockedForExit = true;
      await update.downloadAndInstall(onEvent);
    }
  } catch (error) {
    if (lockedForExit) {
      await reopenSurfacePreferenceAdmission();
    }
    await releaseUpdate();
    throw error;
  }
  const { relaunch } = await import("@tauri-apps/plugin-process");
  await relaunch();
}

/// 开机自启状态；浏览器演示模式返回 null（设置页据此隐藏该项）。
async function getAutostart() {
  const api = await autostartApi();
  if (!api) return null;
  return api.isEnabled().catch(() => null);
}

async function setAutostart(enabled) {
  const api = await autostartApi();
  if (!api) throw new Error(t("浏览器演示模式不能配置开机启动"));
  if (enabled) await api.enable();
  else await api.disable();
  return api.isEnabled().catch(() => enabled);
}

async function minimizeWindow() {
  const api = await windowApi();
  if (!api) return;
  await api.getCurrentWindow().minimize();
}

async function closeWindow() {
  const api = await windowApi();
  if (!api) return;
  await api.getCurrentWindow().close();
}

async function toggleMaximizeWindow() {
  const api = await windowApi();
  if (!api) return;
  await api.getCurrentWindow().toggleMaximize();
}

export {
  UI_SCALE_RANGE,
  WINDOW_SIZES,
  applyLiveCompactScale,
  applyLiveStripScale,
  applyStartupUiScale,
  applyWindowMode,
  beginStripControlsExpand,
  broadcastMacAgentSelection,
  broadcastMacAppearance,
  broadcastStateSync,
  cancelStripControlsExpand,
  checkForUpdate,
  collapseStripControlsExpand,
  collapseVerticalStripHover,
  closeWindow,
  flushSurfacePreferences,
  getAutostart,
  getMacAgentSelection,
  getSurfaceVisibility,
  hideStripDetailPopup,
  expandVerticalStripHover,
  installUpdate,
  isDesktop,
  isLinuxPlatform,
  isMacPlatform,
  isWindowsPlatform,
  minimizeWindow,
  notifySurfaceVisibility,
  onMacAgentSelection,
  onMacAppearance,
  onPanelNav,
  onScaleFactorChanged,
  onStateSync,
  onStripDetailClosed,
  onSurfaceVisibilityChanged,
  onTrayPinnedChange,
  onTrayShowExpanded,
  openExpandedWindow,
  parseLinuxStartupSurfacePrefs,
  parseWindowsLegacyStartupSurfacePrefs,
  readStripScale,
  readUiScale,
  reassertCompactSize,
  reassertStripSize,
  resizeCompactWindow,
  resizeMacosPanel,
  resizeStripWindow,
  restoreFloatingSurfaces,
  restoreWindowPosition,
  revealFloatingSurface,
  setAutostart,
  setNativeTheme,
  setSurfaceVisible,
  updateMacStatusItems,
  updateTrayQuotaBadge,
  setStripScale,
  setWindowGlass,
  setPinnedHoverTargetOpacity,
  setWindowPinned,
  setWindowUiScale,
  showStripDetailPopup,
  startEdgeDock,
  startPositionMemory,
  startWindowDragging,
  syncEdgeDock,
  syncLinuxTrayPinned,
  stripContentSize,
  takePendingPanelNav,
  toggleMaximizeWindow,
};
