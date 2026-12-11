import { formatDateTime, t } from "./i18n.js";

/// 一个 Agent 可以同时受几个额度窗口约束（5 小时 / 每周 / 月度）。卡片行和
/// 胶囊格只有一个数字的位置，这个文件决定该显示哪一个。
///
/// 规则：平时显示周期最短的窗口；有窗口告急时，改显示告急窗口里剩余最少的。
///
/// 这个数字要回答"现在还能不能用、还能用多少"。日常受限的是短窗口——它掉得
/// 最快，所以正常显示 5h（Codex 取消了 5 小时限额，没有这个窗口，就落到每周）。
/// 但只要任何一个窗口见底，这个 Agent 就用不了了，别的窗口还剩多少都不算数：
/// 5h 满着而每周归零时，用不了就是用不了，那时必须把每周顶到台面上。
///
/// 不直接取"剩余最少"，是因为两个窗口都还很满时谁高谁低是噪声：实测 GLM 的
/// 5h 99% / 每周 97% 会让标签停在每周，用两下又跳回 5h，读者只会觉得它在乱跳。
///
/// 已过重置点的窗口跳过。`reset_expired` 只在"记录里有重置时刻、且该时刻已经
/// 过去"时为真，也就是这条读数所属的周期已经结束、额度应当已经回满，那个数字
/// 描述的是上一个周期。拿它当现状会凭空报一个早就不成立的余量。

/// "告急"的界线，与 quotaView.jsx 里 quotaSeverity 的 warn 档同一个数：已用 85%。
export const QUOTA_LOW_REMAINING = 15;

/// 余额型窗口（key 形如 balance_cny / balance_usd）：view.remainingPercent 里
/// 装的是金额数值而不是百分比——可能大于 100，且越小越穷但语义不是"告急"。
export function isBalanceWindow(window) {
  return Boolean(window?.key?.startsWith("balance"));
}

/// 窗口的周期档位，与后端 `domain::quota_window_tier` 保持一致。
function quotaWindowTier(key = "") {
  if (key === "five_hour" || key === "primary") return 0;
  if (key === "seven_day" || key === "secondary") return 1;
  if (key === "extra_usage") return 3;
  if (key.endsWith("_5h") || key.includes("5h")) return 0;
  if (key.endsWith("_weekly") || key.endsWith("_7d") || key.includes("weekly")) return 1;
  return 2;
}

/// 从窗口列表里挑出当前真正约束用量的那个；没有有效窗口时返回 null。
/// 传入顺序须为后端的 quota_window_rank 顺序（five_hour → seven_day → 月度 →
/// 超额付费）：平时在最短有效周期档位内取剩余最少的窗口（同档位多池如
/// Antigravity 的 `3p_5h` / `gemini_5h` 取更紧的那个，并列保持原排序）；
/// 任意非余额窗口告急时改取全局剩余最少的窗口（并列短周期优先）。
export function bindingWindow(windows) {
  const live = (windows || []).filter(
    (window) => window.view.available && !window.view.resetExpired,
  );
  if (!live.length) return null;
  // 余额窗口的 remainingPercent 是金额：余额 ¥10 不是"剩余 10%"，不能被告急
  // 过滤顶到行首、压过真正见底的周期窗口；它仍可作为 live[0] 正常返回。
  const low = live.filter(
    (window) => !isBalanceWindow(window) && window.view.remainingPercent <= QUOTA_LOW_REMAINING,
  );
  if (low.length) {
    return low.reduce((tightest, window) =>
      window.view.remainingPercent < tightest.view.remainingPercent ? window : tightest,
    );
  }
  const shortestTier = quotaWindowTier(live[0].key);
  let best = live[0];
  if (!isBalanceWindow(best)) {
    for (const window of live.slice(1)) {
      if (
        !isBalanceWindow(window) &&
        quotaWindowTier(window.key) === shortestTier &&
        window.view.remainingPercent < best.view.remainingPercent
      ) {
        best = window;
      }
    }
  }
  return best;
}

/// 优先读取后端统一计算好的 `bindingWindowKey`，缺省时（如浏览器预览 mock）回退前端计算。
export function entryBindingWindow(entry) {
  const windows = entry?.windows || [];
  if (entry?.bindingWindowKey) {
    const matched = windows.find(
      (window) =>
        window.key === entry.bindingWindowKey &&
        window.view.available &&
        !window.view.resetExpired,
    );
    if (matched) return matched;
  }
  return bindingWindow(windows);
}

// 后端给的是带小数的分钟数：先整体取整再拆天/时/分，避免出现"1 小时 60 分"。
export function formatReset(minutes) {
  if (!Number.isFinite(minutes)) return t("暂不可用");
  const total = Math.max(0, Math.round(minutes));
  if (total >= 1440) {
    const days = Math.floor(total / 1440);
    const hours = Math.floor((total % 1440) / 60);
    return t("{days} 天 {hours} 小时", { days, hours });
  }
  return t("{hours} 小时 {minutes} 分", { hours: Math.floor(total / 60), minutes: total % 60 });
}

const QUOTA_SOURCE_LABELS = {
  "statusLine 钩子": "状态栏钩子",
  "官方配额（OAuth）": "OAuth 直连",
  "Antigravity CLI statusLine 钩子": "CLI 状态栏钩子",
  "Antigravity CLI (agy usage)": "CLI 按需查询 (agy usage)",
  "Codex app-server": "app-server",
  "Cursor 官方配额": "Cursor 仪表盘",
  "Grok CLI 日志配额快照": "Grok CLI 日志",
  "Grok Bot 官方配额": "Grok Bot 接口",
  "Qoder 官方配额": "Qoder 仪表盘",
  "WorkBuddy 官方配额": "WorkBuddy 接口",
  "GLM 官方配额": "GLM 接口",
  "Kimi 官方配额": "Kimi 接口",
  "kimi-desktop": "Kimi Work",
  "kimi-code": "Kimi Code",
  "OpenCode Go 官方配额": "OpenCode Go 接口",
  "DeepSeek 官方余额": "DeepSeek 余额接口",
  "演示配额": "演示数据",
};

export function quotaSourceName(sourceLabel) {
  if (!sourceLabel || sourceLabel === "暂无可靠来源") return "";
  const mapped = QUOTA_SOURCE_LABELS[sourceLabel];
  return mapped ? t(mapped) : sourceLabel;
}

export function formatQuotaCollectedAt(collectedAtMs) {
  if (!Number.isFinite(collectedAtMs) || collectedAtMs <= 0) return "";
  const date = new Date(collectedAtMs);
  if (Number.isNaN(date.getTime())) return "";
  return formatDateTime(date, {
    month: "numeric",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
    hour12: false,
  });
}

export function formatQuotaAge(minutes) {
  if (!Number.isFinite(minutes) || minutes < 1) return t("刚刚");
  if (minutes < 60) return t("{count} 分钟前", { count: Math.round(minutes) });
  if (minutes < 1440) return t("{count} 小时前", { count: Math.floor(minutes / 60) });
  return t("{count} 天前", { count: Math.floor(minutes / 1440) });
}

export function quotaProvenance(quota) {
  if (!quota?.available) return t("暂无可靠来源");
  if (quota.quality === "demo") return t("演示数据");
  const source = quotaSourceName(quota.sourceLabel);
  const time = formatQuotaCollectedAt(quota.collectedAtMs);
  if (quota.resetExpired) {
    if (source && time) return t("{source} · 已过期（采集于 {time}）", { source, time });
    if (time) return t("已过期 · 采集于 {time}", { time });
    return t("已重置 · 等待刷新");
  }
  if (quota.stale) {
    if (source && time) return t("{source} · 陈旧（采集于 {time}）", { source, time });
    if (time) return t("陈旧 · 采集于 {time}", { time });
    return t("官方快照 · {age}", { age: formatQuotaAge(quota.ageMinutes) });
  }
  if (quota.quality === "official_snapshot") {
    if (source && time) return t("{source} · {time}", { source, time });
    if (source) return t("{source} · {age}", { source, age: formatQuotaAge(quota.ageMinutes) });
    return t("官方快照 · {age}", { age: formatQuotaAge(quota.ageMinutes) });
  }
  if (source && time) return t("{source} · {time}", { source, time });
  if (source) return t("{source} · 实时", { source });
  return t("官方 · 实时");
}

export function quotaRefreshNote(entry) {
  if (!entry?.note) return "";
  const time = formatQuotaCollectedAt(entry.noteAtMs);
  return time
    ? t("本次刷新：{note}（{time}）", { note: entry.note, time })
    : t("本次刷新：{note}", { note: entry.note });
}

export function claudeOauthStatusCopy(status) {
  if (!status) return null;
  const signIn = !status.credentialsPresent
    ? t("本机未找到 Claude Code 登录凭据（先在终端运行 claude login）")
    : !status.scopeOk
      ? t("已登录 · 凭据缺少 user:profile 权限（可运行 claude login 重新登录）")
      : status.expired
        ? t("已登录 · 本地有效期记录已过，由服务端在请求时确认")
        : t("已登录 · 本机凭据含 user:profile 权限");
  const direct = !status.enabled
    ? t("未开启 · 当前仅使用状态栏钩子")
    : status.lastFailure
      ? t("已开启 · 最近一次直连未成功，保留最后成功快照")
      : t("已开启 · 直连正常");
  return { signIn, direct };
}
