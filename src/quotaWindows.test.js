import assert from "node:assert/strict";
import test from "node:test";

import { setLanguageSetting } from "./i18n.js";
import {
  QUOTA_LOW_REMAINING,
  bindingWindow,
  claudeOauthStatusCopy,
  entryBindingWindow,
  formatReset,
  isBalanceWindow,
  quotaProvenance,
  quotaRefreshNote,
} from "./quotaWindows.js";

/// 造一个窗口；顺序按后端的 quota_window_rank（five_hour → seven_day → 月度）。
function windowOf(key, remainingPercent, { resetExpired = false, available = true } = {}) {
  return { key, view: { available, remainingPercent, resetExpired } };
}

test("Claude：5h 还满着但每周快见底时，显示每周", () => {
  const picked = bindingWindow([
    windowOf("five_hour", 95),
    windowOf("seven_day", 13),
  ]);
  assert.equal(picked.key, "seven_day");
});

test("GLM：两个窗口都还满着时显示 5h，不因几个百分点的高低来回跳", () => {
  const picked = bindingWindow([
    windowOf("five_hour", 99),
    windowOf("seven_day", 97),
  ]);
  assert.equal(picked.key, "five_hour");
});

test("Antigravity：同为 5h 的多个模型池取剩余更少的，不被满额的 3p_5h 盖住", () => {
  const picked = bindingWindow([
    windowOf("3p_5h", 100),
    windowOf("gemini_5h", 98),
    windowOf("3p_weekly", 100),
    windowOf("gemini_weekly", 95),
  ]);
  assert.equal(picked.key, "gemini_5h");

  const picked3p = bindingWindow([
    windowOf("3p_5h", 70),
    windowOf("gemini_5h", 98),
    windowOf("gemini_weekly", 95),
  ]);
  assert.equal(picked3p.key, "3p_5h");

  const tied = bindingWindow([
    windowOf("3p_5h", 100),
    windowOf("gemini_5h", 100),
  ]);
  assert.equal(tied.key, "3p_5h");
});

test("较长窗口只是略低时不接管——差值属于噪声", () => {
  const picked = bindingWindow([
    windowOf("five_hour", 80),
    windowOf("seven_day", 40),
  ]);
  assert.equal(picked.key, "five_hour");
});

test("越过告急线才接管", () => {
  const picked = bindingWindow([
    windowOf("five_hour", 80),
    windowOf("seven_day", QUOTA_LOW_REMAINING),
  ]);
  assert.equal(picked.key, "seven_day");
});

test("两个窗口都告急时取更少的那个", () => {
  const picked = bindingWindow([
    windowOf("five_hour", 12),
    windowOf("seven_day", 4),
  ]);
  assert.equal(picked.key, "seven_day");
});

test("Codex 没有 5h 窗口，落到每周", () => {
  const picked = bindingWindow([windowOf("secondary", 53)]);
  assert.equal(picked.key, "secondary");
});

test("任一窗口归零就显示它——那时这个 Agent 已经用不了了", () => {
  const picked = bindingWindow([
    windowOf("five_hour", 100),
    windowOf("seven_day", 0),
  ]);
  assert.equal(picked.key, "seven_day");
  assert.equal(picked.view.remainingPercent, 0);
});

test("都告急且并列时取周期更短的（列表顺序即周期顺序）", () => {
  const picked = bindingWindow([
    windowOf("five_hour", 5),
    windowOf("seven_day", 5),
  ]);
  assert.equal(picked.key, "five_hour");
});

test("已过重置点的读数属于上一个周期，不参与比较", () => {
  // Kimi 实测形状：5h/7d 的重置时刻都已过去（读数是 29 小时前的），月度是新的。
  const picked = bindingWindow([
    windowOf("five_hour", 100, { resetExpired: true }),
    windowOf("seven_day", 0, { resetExpired: true }),
    windowOf("monthly_cycle", 57.24),
  ]);
  assert.equal(picked.key, "monthly_cycle");
});

test("没有来源的窗口不参与比较", () => {
  const picked = bindingWindow([
    windowOf("five_hour", 0, { available: false }),
    windowOf("seven_day", 80),
  ]);
  assert.equal(picked.key, "seven_day");
});

test("isBalanceWindow 只认 balance_ 前缀", () => {
  assert.equal(isBalanceWindow({ key: "balance_cny" }), true);
  assert.equal(isBalanceWindow({ key: "balance_usd" }), true);
  assert.equal(isBalanceWindow({ key: "five_hour" }), false);
  assert.equal(isBalanceWindow({ key: "credits" }), false);
  assert.equal(isBalanceWindow(null), false);
});

test("DeepSeek：余额是金额不是百分比，¥8.4 不该被告急规则顶到行首", () => {
  const picked = bindingWindow([
    windowOf("seven_day", 80),
    windowOf("balance_cny", 8.4),
  ]);
  assert.equal(picked.key, "seven_day");
});

test("余额窗口是唯一的有效窗口时照常返回（live[0]）", () => {
  const picked = bindingWindow([windowOf("balance_cny", 8.4)]);
  assert.equal(picked.key, "balance_cny");
  assert.equal(picked.view.remainingPercent, 8.4);
});

test("全部失效时返回 null，由调用方显示「已重置，等待刷新」", () => {
  assert.equal(bindingWindow([windowOf("five_hour", 0, { resetExpired: true })]), null);
  assert.equal(bindingWindow([]), null);
  assert.equal(bindingWindow(undefined), null);
});

test("entryBindingWindow 优先采用后端统一的 bindingWindowKey，缺省或已失效时回退计算", () => {
  // 后端若显式指定 five_hour（哪怕本地回退规则因 seven_day=10 告急会选 seven_day），前端也以其为准。
  const windows = [windowOf("five_hour", 90), windowOf("seven_day", 10)];
  assert.equal(
    entryBindingWindow({ bindingWindowKey: "five_hour", windows }).key,
    "five_hour",
  );
  assert.equal(entryBindingWindow({ windows }).key, "seven_day");

  // 后端指定的窗口若已进入 resetExpired，则自动回退到其余有效窗口。
  const expiredTarget = [
    windowOf("five_hour", 0, { resetExpired: true }),
    windowOf("seven_day", 45),
  ];
  assert.equal(
    entryBindingWindow({ bindingWindowKey: "five_hour", windows: expiredTarget }).key,
    "seven_day",
  );
});

test("重置倒计时：小数分钟先取整再拆分，不出现 60 分", () => {
  assert.equal(formatReset(119.7), "2 小时 0 分");
  assert.equal(formatReset(1439.7), "1 天 0 小时");
  assert.equal(formatReset(61.2), "1 小时 1 分");
  assert.equal(formatReset(2 * 1440 + 90), "2 天 1 小时");
  assert.equal(formatReset(Number.NaN), "暂不可用");
});

test("重置倒计时的英文写法", async () => {
  await setLanguageSetting("en");
  try {
    assert.equal(formatReset(119.7), "2h 0m");
    assert.equal(formatReset(1439.7), "1d 0h");
    assert.equal(formatReset(61.2), "1h 1m");
    assert.equal(formatReset(2 * 1440 + 90), "2d 1h");
    assert.equal(formatReset(Number.NaN), "Unavailable");
  } finally {
    await setLanguageSetting("zh");
  }
});

test("Claude OAuth 403 时保留旧 statusLine 快照，并分开展示来源、最后采集时间、登录状态与本次刷新结果", async () => {
  const collectedAtMs = Date.UTC(2026, 11, 4, 12, 15, 0);
  const failedAtMs = Date.UTC(2026, 11, 11, 7, 30, 0);
  const staleHookView = {
    available: true,
    remainingPercent: 72,
    resetsInMinutes: 120,
    ageMinutes: 180,
    collectedAtMs,
    stale: true,
    resetExpired: false,
    sourceLabel: "statusLine 钩子",
    quality: "official_snapshot",
  };
  const expiredHookView = {
    ...staleHookView,
    resetsInMinutes: null,
    resetExpired: true,
  };
  assert.match(quotaProvenance(staleHookView), /^状态栏钩子 · 陈旧（采集于 /);
  assert.match(quotaProvenance(expiredHookView), /^状态栏钩子 · 已过期（采集于 /);

  const note = quotaRefreshNote({
    note: "Claude 直连用量接口拒绝访问（HTTP 403），回落到状态栏钩子",
    noteAtMs: failedAtMs,
  });
  assert.match(note, /^本次刷新：Claude 直连用量接口拒绝访问（HTTP 403），回落到状态栏钩子（/);

  const statusCopy = claudeOauthStatusCopy({
    enabled: true,
    credentialsPresent: true,
    scopeOk: true,
    expired: false,
    lastFailure: {
      atMs: failedAtMs,
      message: "Claude 直连用量接口拒绝访问（HTTP 403），回落到状态栏钩子",
    },
  });
  assert.equal(statusCopy.signIn, "已登录 · 本机凭据含 user:profile 权限");
  assert.equal(statusCopy.direct, "已开启 · 最近一次直连未成功，保留最后成功快照");

  await setLanguageSetting("en");
  try {
    assert.match(quotaProvenance(staleHookView), /^statusLine hook · Stale \(collected /);
    const enStatus = claudeOauthStatusCopy({
      enabled: true,
      credentialsPresent: true,
      scopeOk: true,
      expired: false,
      lastFailure: { atMs: failedAtMs, message: "The Claude direct usage endpoint rejected access (HTTP 403); falling back to the statusLine hook" },
    });
    assert.equal(enStatus.signIn, "Signed in · Local credentials include user:profile");
    assert.equal(enStatus.direct, "On · Latest direct request failed; keeping the last successful snapshot");
  } finally {
    await setLanguageSetting("zh");
  }
});

test("Antigravity CLI 按需查询（agy usage）单独标注来源并与 statusLine 钩子区分", async () => {
  const collectedAtMs = Date.UTC(2026, 11, 11, 8, 30, 0);
  const cliUsageView = {
    available: true,
    remainingPercent: 47.96,
    resetsInMinutes: 3_600,
    ageMinutes: 1,
    collectedAtMs,
    stale: false,
    resetExpired: false,
    sourceLabel: "Antigravity CLI (agy usage)",
    quality: "official_snapshot",
  };
  assert.match(quotaProvenance(cliUsageView), /^CLI 按需查询 \(agy usage\) · /);

  await setLanguageSetting("en");
  try {
    assert.match(quotaProvenance(cliUsageView), /^CLI on-demand \(agy usage\) · /);
  } finally {
    await setLanguageSetting("zh");
  }
});
