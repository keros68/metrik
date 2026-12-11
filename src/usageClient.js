import { invoke } from "@tauri-apps/api/core";
import { t } from "./i18n.js";
import { isDesktop } from "./platformDetection.js";

// 演示数据扮演后端：文字在生成时按当前语言给出，与后端返回的一样已是当前语言。
const PERIOD_SCALE = {
  today: { factor: 1, points: 24, label: (index) => `${String(index).padStart(2, "0")}:00` },
  week: {
    factor: 5.8,
    points: 7,
    label: (index) => t(["周一", "周二", "周三", "周四", "周五", "周六", "今日"][index]),
  },
  month: { factor: 23.4, points: 30, label: (index) => t("{day} 日", { day: index + 1 }) },
};

function emptySeries(period) {
  const config = PERIOD_SCALE[period] || PERIOD_SCALE.today;
  return Array.from({ length: config.points }, (_, index) => ({
    label: config.label(index),
    tokens: { codex: 0, claude: 0, zcode: 0, opencode: 0, kimi: 0, antigravity: 0, workbuddy: 0, grok: 0 },
  }));
}

function demoSeries(period) {
  const config = PERIOD_SCALE[period] || PERIOD_SCALE.today;
  const totalBase = [0, 0, 1200, 3400, 6200, 14000, 33000, 51000, 62000, 74000, 84000, 92000, 101000, 108000, 111000, 115000, 127000, 132000, 141000, 151000, 165000, 158000, 143000, 129000, 147000]
    .map((value) => Math.round(value * 0.78));
  if (period === "today") {
    return totalBase.map((total, index) => ({
      label: config.label(index),
      tokens: {
        codex: Math.round(total * 0.655),
        claude: Math.round(total * 0.245),
        zcode: Math.round(total * 0.04),
        opencode: Math.round(total * 0.06),
        kimi: Math.round(total * 0.03),
        antigravity: Math.round(total * 0.025),
        workbuddy: Math.round(total * 0.02),
        grok: Math.round(total * 0.035),
        hermes: Math.round(total * 0.015),
      },
    }));
  }

  return Array.from({ length: config.points }, (_, index) => {
    const wave = 0.84 + ((index * 7) % 9) / 20;
    const weekend = period === "week" && (index === 5 || index === 6) ? 0.63 : 1;
    return {
      label: config.label(index),
      tokens: {
        codex: Math.round(892_400 * config.factor * wave * weekend / config.points),
        claude: Math.round(392_160 * config.factor * (1.14 - (index % 4) / 18) * weekend / config.points),
        zcode: Math.round(52_800 * config.factor * (0.8 + (index % 5) / 12) * weekend / config.points),
        opencode: Math.round(76_400 * config.factor * (0.9 + (index % 3) / 10) * weekend / config.points),
        kimi: Math.round(38_200 * config.factor * (0.85 + (index % 4) / 14) * weekend / config.points),
        antigravity: Math.round(31_500 * config.factor * (0.82 + (index % 5) / 15) * weekend / config.points),
        workbuddy: Math.round(24_800 * config.factor * (0.8 + (index % 3) / 13) * weekend / config.points),
        grok: Math.round(44_200 * config.factor * (0.88 + (index % 4) / 12) * weekend / config.points),
        hermes: Math.round(18_600 * config.factor * (0.86 + (index % 5) / 11) * weekend / config.points),
      },
    };
  });
}

function demoCostSeries(period, scale) {
  const config = PERIOD_SCALE[period] || PERIOD_SCALE.today;
  const monthProfile = [
    0.08, 0.16, 0.05, 0.44, 0.72, 0.18, 0.09, 0.56, 0.96, 0.34,
    0.64, 1.34, 0.42, 0.11, 0.21, 0.82, 1.52, 1.14, 0.31, 0.62,
    0.19, 0.07, 0.88, 1.76, 2.12, 1.41, 0.66, 0.28, 1.04, 0.77,
  ];
  const weekProfile = [0.62, 1.18, 0.84, 1.65, 1.26, 0.28, 0.78];
  const todayProfile = [
    0, 0, 0.04, 0.09, 0.05, 0.12, 0.28, 0.52,
    0.76, 1.15, 1.48, 0.92, 0.38, 0.64, 1.24, 1.68,
    1.94, 1.32, 0.58, 0.84, 1.42, 1.08, 0.46, 0.31,
  ];
  const profile = period === "today" ? todayProfile : period === "week" ? weekProfile : monthProfile;
  const weights = Array.from({ length: config.points }, (_, index) => profile[index % profile.length]);
  const weightSum = weights.reduce((sum, value) => sum + value, 0) || 1;
  const targets = {
    codex: 2.31 * scale,
    claude: 3.31 * scale,
    grok: 0.22 * scale,
    hermes: 0.09 * scale,
  };
  const unpricedTargets = {
    zcode: Math.round(52_800 * scale),
    opencode: Math.round(76_400 * scale),
    kimi: Math.round(38_200 * scale),
    antigravity: Math.round(31_500 * scale),
    workbuddy: Math.round(24_800 * scale),
  };
  return weights.map((weight, index) => {
    const share = weight / weightSum;
    const codexUsd = targets.codex * share;
    const claudeUsd = targets.claude * share;
    const grokUsd = targets.grok * share;
    const hermesUsd = targets.hermes * share;
    const unpricedByAgent = Object.fromEntries(
      Object.entries(unpricedTargets).map(([id, total]) => [id, Math.round(total * share)]),
    );
    const unpricedTokens = Object.values(unpricedByAgent).reduce((sum, value) => sum + value, 0);
    return {
      label: config.label(index),
      usd: codexUsd + claudeUsd + grokUsd + hermesUsd,
      unpricedTokens,
      byAgent: {
        codex: codexUsd,
        claude: claudeUsd,
        grok: grokUsd,
        hermes: hermesUsd,
      },
      unpricedByAgent,
    };
  });
}

function demoQuotaView(remainingPercent, resetsInMinutes, overrides = {}) {
  return {
    available: true,
    remainingPercent,
    resetsInMinutes,
    ageMinutes: 0,
    stale: false,
    resetExpired: false,
    sourceLabel: t("演示配额"),
    quality: "demo",
    ...overrides,
  };
}

// 演示分量比例取自真实日志的典型形态：缓存读远大于其余分量。
function demoAgentSummary(id, tokens, totalTokens) {
  return {
    id,
    tokens,
    inputUncached: Math.round(tokens * 0.07),
    cacheRead: Math.round(tokens * 0.82),
    cacheWrite: Math.round(tokens * 0.06),
    output: tokens - Math.round(tokens * 0.07) - Math.round(tokens * 0.82) - Math.round(tokens * 0.06),
    share: (tokens / totalTokens) * 100,
  };
}

function demoSnapshot(period = "today") {
  const scale = PERIOD_SCALE[period]?.factor || 1;
  const codexTokens = Math.round(892_400 * scale);
  const claudeTokens = Math.round(392_160 * scale);
  const zcodeTokens = Math.round(52_800 * scale);
  const opencodeTokens = Math.round(76_400 * scale);
  const kimiTokens = Math.round(38_200 * scale);
  const antigravityTokens = Math.round(31_500 * scale);
  const workbuddyTokens = Math.round(24_800 * scale);
  const grokTokens = Math.round(44_200 * scale);
  // Hermes：harness，直连 API 部分按模型计价，演示里给小额成本。
  const hermesTokens = Math.round(18_600 * scale);
  const totalTokens =
    codexTokens + claudeTokens + zcodeTokens + opencodeTokens + kimiTokens + antigravityTokens + workbuddyTokens + grokTokens + hermesTokens;
  return {
    generatedAt: new Date().toISOString(),
    period,
    isDemo: true,
    loadError: false,
    pending: false,
    totalTokens,
    comparisonPercent: period === "today" ? -12 : period === "week" ? -8 : -5,
    comparisonAvailable: true,
    series: demoSeries(period),
    agentQuotas: [
      {
        agent: "codex",
        windows: [
          { key: "five_hour", label: "Session", view: demoQuotaView(72, 198) },
          { key: "seven_day", label: t("每周"), view: demoQuotaView(86, 8_940) },
        ],
      },
      {
        agent: "claude",
        windows: [
          { key: "five_hour", label: "Session", view: demoQuotaView(94, 102) },
          // 故意做一扇陈旧窗口，让浏览器预览能走到 stale 标注路径。
          { key: "seven_day", label: t("每周 · 全模型"), view: demoQuotaView(67, 6_180, { ageMinutes: 23, stale: true }) },
        ],
      },
      {
        agent: "zcode",
        windows: [
          { key: "five_hour", label: "Session", view: demoQuotaView(58, 241) },
          { key: "seven_day", label: t("每周"), view: demoQuotaView(81, 5_760) },
        ],
      },
      {
        agent: "kimi",
        windows: [
          { key: "five_hour", label: "Session", view: demoQuotaView(39, 92) },
          { key: "seven_day", label: t("每周"), view: demoQuotaView(88, 5_490) },
          { key: "monthly_cycle", label: t("月度周期"), view: demoQuotaView(78, 33_120) },
        ],
      },
      // OpenCode Go 套餐提供官方配额：Session / 每周 / 月度周期三个百分比窗口。
      {
        agent: "opencode",
        windows: [
          { key: "five_hour", label: "Session", view: demoQuotaView(73, 210) },
          { key: "seven_day", label: t("每周"), view: demoQuotaView(81, 6_300) },
          { key: "monthly_cycle", label: t("月度周期"), view: demoQuotaView(88, 30_240) },
        ],
      },
      {
        agent: "workbuddy",
        windows: [{ key: "credits", label: "Credits", view: demoQuotaView(78, 15_120) }],
      },
      {
        agent: "qoder",
        windows: [{ key: "credits", label: "Credits", view: demoQuotaView(64, 12_960) }],
      },
      {
        // DeepSeek 配额-only：余额窗口的 remainingPercent 装的是金额（演示 ¥68.50），
        // 不是百分比，resetsInMinutes 恒为 null（余额不重置）。
        agent: "deepseek",
        windows: [{ key: "balance_cny", label: t("余额"), view: demoQuotaView(68.5, null) }],
      },
      {
        agent: "grok",
        windows: [{ key: "seven_day", label: t("每周"), view: demoQuotaView(85, 1_440) }],
      },
      // Cursor 套餐余量：按账单周期重置，开启 Cursor 用量来源后才有。
      {
        agent: "cursor",
        windows: [{ key: "monthly_cycle", label: t("月度周期"), view: demoQuotaView(81, 21_600) }],
      },
    ],
    agents: [
      demoAgentSummary("codex", codexTokens, totalTokens),
      demoAgentSummary("claude", claudeTokens, totalTokens),
      demoAgentSummary("zcode", zcodeTokens, totalTokens),
      demoAgentSummary("opencode", opencodeTokens, totalTokens),
      demoAgentSummary("kimi", kimiTokens, totalTokens),
      demoAgentSummary("antigravity", antigravityTokens, totalTokens),
      demoAgentSummary("workbuddy", workbuddyTokens, totalTokens),
      demoAgentSummary("grok", grokTokens, totalTokens),
      demoAgentSummary("hermes", hermesTokens, totalTokens),
      // DeepSeek 只读官方余额，本地日志没有可归属的 token 用量，恒为 0。
      demoAgentSummary("deepseek", 0, totalTokens),
    ],
    cost: {
      available: true,
      // 演示值按 gpt-5.2 / claude / grok-4.5 价目的量级粗算。
      totalUsd: 5.93 * scale,
      // ZCode / OpenCode / Kimi / Antigravity / WorkBuddy 未计价：演示数据也如实反映这一点。
      unpricedTokens: zcodeTokens + opencodeTokens + kimiTokens + antigravityTokens + workbuddyTokens,
      pricingAsOf: "2026-08-19",
      byAgent: [
        { agent: "codex", usd: 2.31 * scale, unpricedTokens: 0 },
        { agent: "claude", usd: 3.31 * scale, unpricedTokens: 0 },
        { agent: "zcode", usd: 0, unpricedTokens: zcodeTokens },
        { agent: "opencode", usd: 0, unpricedTokens: opencodeTokens },
        { agent: "kimi", usd: 0, unpricedTokens: kimiTokens },
        { agent: "antigravity", usd: 0, unpricedTokens: antigravityTokens },
        { agent: "workbuddy", usd: 0, unpricedTokens: workbuddyTokens },
        { agent: "grok", usd: 0.22 * scale, unpricedTokens: 0 },
        { agent: "hermes", usd: 0.09 * scale, unpricedTokens: 0 },
      ],
      series: demoCostSeries(period, scale),
    },
    models: [
      {
        model: "gpt-5.2-codex",
        agent: "codex",
        tokens: Math.round(codexTokens * 0.9),
        share: (codexTokens * 0.9 / totalTokens) * 100,
        responseTokensPerSecond: 38.4,
        responseSampleCount: Math.round(42 * scale),
        requestTiming: {
          requestDurationMs: { value: 21_400, sampleCount: Math.round(42 * scale) },
        },
      },
      {
        model: "claude-fable-5",
        agent: "claude",
        tokens: Math.round(claudeTokens * 0.72),
        share: (claudeTokens * 0.72 / totalTokens) * 100,
        responseTokensPerSecond: 64.2,
        responseSampleCount: Math.round(28 * scale),
        requestTiming: {
          firstTokenLatencyMs: { value: 1_840, sampleCount: Math.round(26 * scale) },
        },
      },
      {
        model: "claude-sonnet-5",
        agent: "claude",
        tokens: Math.round(claudeTokens * 0.28),
        share: (claudeTokens * 0.28 / totalTokens) * 100,
        responseTokensPerSecond: 104.3,
        responseSampleCount: Math.round(15 * scale),
        requestTiming: {
          firstTokenLatencyMs: { value: null, sampleCount: 0 },
        },
      },
      {
        model: "gpt-5.2",
        agent: "codex",
        tokens: Math.round(codexTokens * 0.1),
        share: (codexTokens * 0.1 / totalTokens) * 100,
        responseTokensPerSecond: 51.7,
        responseSampleCount: Math.round(9 * scale),
        requestTiming: {
          requestDurationMs: { value: 14_250, sampleCount: Math.round(9 * scale) },
        },
      },
      {
        model: "glm-5",
        agent: "zcode",
        tokens: zcodeTokens,
        share: (zcodeTokens / totalTokens) * 100,
        responseTokensPerSecond: 24.6,
        responseSampleCount: Math.round(18 * scale),
      },
      {
        model: "unknown",
        agent: "opencode",
        tokens: opencodeTokens,
        share: (opencodeTokens / totalTokens) * 100,
        responseTokensPerSecond: 46.8,
        responseSampleCount: Math.round(6 * scale),
        requestTiming: {
          firstTokenLatencyMs: { value: 920, sampleCount: Math.round(14 * scale) },
          streamTokensPerSecond: { value: 112.5, sampleCount: Math.round(13 * scale) },
          requestDurationMs: { value: 6_480, sampleCount: Math.round(14 * scale) },
        },
      },
      {
        model: "kimi-for-coding",
        agent: "kimi",
        tokens: kimiTokens,
        share: (kimiTokens / totalTokens) * 100,
        responseTokensPerSecond: 41.2,
        responseSampleCount: Math.round(19 * scale),
        requestTiming: {
          firstTokenLatencyMs: { value: 3_380, sampleCount: Math.round(19 * scale) },
          streamTokensPerSecond: { value: 50.2, sampleCount: Math.round(19 * scale) },
          requestDurationMs: { value: 11_340, sampleCount: Math.round(19 * scale) },
        },
      },
      {
        model: "gemini-3.1-pro",
        agent: "antigravity",
        tokens: antigravityTokens,
        share: (antigravityTokens / totalTokens) * 100,
        responseTokensPerSecond: 142.0,
        responseSampleCount: Math.round(16 * scale),
        requestTiming: {
          firstTokenLatencyMs: { value: 7_220, sampleCount: Math.round(16 * scale) },
          streamTokensPerSecond: { value: 281.3, sampleCount: Math.round(16 * scale) },
          requestDurationMs: { value: 10_580, sampleCount: Math.round(16 * scale) },
        },
      },
      { model: "glm-5.2", agent: "workbuddy", tokens: workbuddyTokens, share: (workbuddyTokens / totalTokens) * 100 },
      { model: "grok-4.5-build", agent: "grok", tokens: grokTokens, share: (grokTokens / totalTokens) * 100 },
      { model: "deepseek-v4-flash", agent: "hermes", tokens: hermesTokens, share: (hermesTokens / totalTokens) * 100 },
    ].sort((left, right) => right.tokens - left.tokens),
    sources: [
      { id: "codex-quota", kind: "official", label: t("ChatGPT / Codex 官方配额"), detail: t("通过本机 ChatGPT / Codex 服务读取滚动窗口；不接触登录凭据。"), quality: "official", qualityLabel: t("官方") },
      { id: "codex-local", kind: "local", label: t("ChatGPT / Codex 本地 Token"), detail: t("由 Codex Agent 会话日志中的累计快照计算正增量，并排除重复记录。"), scanSummary: t("发现 {found} 个会话文件，本次更新 {updated} 个。", { found: 412, updated: 3 }), quality: "exact", qualityLabel: t("精确解析") },
      { id: "claude-local", kind: "local", label: t("Claude Code 本地 Token"), detail: t("读取消息 usage 字段并以消息标识去重；配额无可靠来源时不推算。"), scanSummary: t("发现 {found} 个会话文件，本次更新 {updated} 个。", { found: 186, updated: 1 }), quality: "exact", qualityLabel: t("精确解析") },
      { id: "zcode-local", kind: "local", label: t("GLM 本地 Token"), detail: t("读取 model_usage 统计表的逐请求计数；不读取消息内容。"), quality: "exact", qualityLabel: t("精确解析") },
      { id: "opencode-local", kind: "local", label: t("OpenCode 本地 Token"), detail: t("读取消息 usage 字段并以消息标识去重；未安装 OpenCode 时保持为 0。"), quality: "exact", qualityLabel: t("精确解析") },
      { id: "kimi-local", kind: "local", label: t("Kimi 本地 Token"), detail: t("只计单轮增量记录（会话累计记录会重复计数）；未安装 Kimi 时保持为 0。"), quality: "exact", qualityLabel: t("精确解析") },
      { id: "antigravity-live", kind: "local", label: t("Antigravity 用量"), detail: t("从桌面版、IDE 和 CLI（agy）的本地会话库读取各模型的 Token 用量。旧版 IDE 会话通过运行中的本机语言服务读取。"), quality: "exact", qualityLabel: t("精确解析") },
      { id: "workbuddy-local", kind: "local", label: t("WorkBuddy 本地 Token"), detail: t("读取 CodeBuddy/WorkBuddy 会话转录的 usage 字段并以消息标识去重；未安装时保持为 0。"), quality: "exact", qualityLabel: t("精确解析") },
      { id: "qoder-quota", kind: "official", label: t("Qoder 官方配额"), detail: t("覆盖 Qoder、QoderWork 与 Qoder CLI 的账户级额度；设置 QODER_COOKIE 环境变量后读取官网额度，不把本地零 token 遥测当作用量。"), quality: "official", qualityLabel: t("官方") },
      { id: "kimi-quota", kind: "official", label: t("Kimi 官方配额"), detail: t("合并 Kimi Code 与 kimi-desktop 的官方窗口；重复的 5h/7d 只显示一份，并保留月度订阅周期。"), quality: "official", qualityLabel: t("官方") },
      { id: "grok-local", kind: "local", label: t("Grok Build 本地 Token"), detail: t("读取 sessions/**/updates.jsonl 中单轮 usage；按 prompt_id 去重。"), quality: "exact", qualityLabel: t("精确解析") },
      { id: "grok-quota", kind: "official", label: t("Grok Build 官方配额"), detail: t("读取 CLI 统一日志中的 credits 快照。"), quality: "official", qualityLabel: t("官方") },
      { id: "deepseek-quota", kind: "official", label: t("DeepSeek 官方余额"), detail: t("读取官方 API 账户余额；余额是金额不是百分比窗口，显示为货币数值且不随周期重置。"), quality: "official", qualityLabel: t("官方") },
      { id: "opencode-go-quota", kind: "official", label: t("OpenCode Go 官方配额"), detail: t("凭据取自 auth.json 的 opencode-go key 或环境变量；显示 Session/每周/月度周期窗口。"), quality: "official", qualityLabel: t("官方") },
    ],
    indexing: { pending: 0 },
  };
}

function pendingSnapshot(period = "today") {
  return {
    generatedAt: null,
    period,
    isDemo: false,
    loadError: false,
    pending: true,
    totalTokens: 0,
    comparisonPercent: 0,
    comparisonAvailable: false,
    series: emptySeries(period),
    agentQuotas: [],
    agents: [
      { id: "codex", tokens: 0, share: 0 },
      { id: "claude", tokens: 0, share: 0 },
      { id: "zcode", tokens: 0, share: 0 },
      { id: "opencode", tokens: 0, share: 0 },
    ],
    models: [],
    sources: [
      {
        id: "pending",
        kind: "local",
        label: t("正在建立本地索引"),
        detail: t("首次升级或大型日志库可能需要几分钟；窗口操作不会被阻塞，也不会显示演示数字。"),
        quality: "unavailable",
        qualityLabel: t("读取中"),
      },
    ],
    indexing: { pending: 0 },
  };
}

function unavailableSnapshot(period = "today") {
  return {
    generatedAt: new Date().toISOString(),
    period,
    isDemo: false,
    loadError: true,
    pending: false,
    totalTokens: 0,
    comparisonPercent: 0,
    comparisonAvailable: false,
    series: emptySeries(period),
    agentQuotas: [],
    agents: [
      { id: "codex", tokens: 0, share: 0 },
      { id: "claude", tokens: 0, share: 0 },
      { id: "zcode", tokens: 0, share: 0 },
      { id: "opencode", tokens: 0, share: 0 },
    ],
    models: [],
    sources: [
      {
        id: "load-error",
        kind: "local",
        label: t("本地统计暂不可用"),
        detail: t("Metrik 不以演示数据替代失败结果。稍后重试；原始 Agent 日志不会因此被修改。"),
        quality: "unavailable",
        qualityLabel: t("未载入"),
      },
    ],
    indexing: { pending: 0 },
  };
}

async function loadUsageSnapshot(period = "today", options = {}) {
  if (!isDesktop()) {
    await new Promise((resolve) => setTimeout(resolve, 180));
    return demoSnapshot(period);
  }

  try {
    return await invoke("usage_snapshot", {
      period,
      force: !!options.force,
      widgetAgents: options.widgetAgents ?? null,
      stripAgents: options.stripAgents ?? null,
    });
  } catch (error) {
    console.warn("Unable to load live usage.", error);
    return unavailableSnapshot(period);
  }
}

async function loadQuotaSnapshot(period = "today", options = {}) {
  if (!isDesktop()) {
    return demoSnapshot(period);
  }

  try {
    return await invoke("quota_snapshot", {
      period,
      widgetAgents: options.widgetAgents ?? null,
      stripAgents: options.stripAgents ?? null,
    });
  } catch (error) {
    console.warn("Unable to refresh quota snapshot.", error);
    return unavailableSnapshot(period);
  }
}

function demoReport() {
  const days = [];
  const now = new Date();
  const byAgentTotals = { codex: 0, claude: 0, zcode: 0, opencode: 0 };
  const activeDays = { codex: 0, claude: 0, zcode: 0, opencode: 0 };
  let total = 0;
  for (let offset = 181; offset >= 0; offset -= 1) {
    const date = new Date(now.getFullYear(), now.getMonth(), now.getDate() - offset);
    const weekday = date.getDay();
    const wave = 0.55 + ((offset * 13) % 17) / 17;
    const weekend = weekday === 0 || weekday === 6 ? 0.3 : 1;
    // 演示形态：约 8% 的天完全没有用量。
    if ((offset * 7) % 12 === 0) continue;
    const codex = Math.round(9_800_000 * wave * weekend);
    const claude = Math.round(6_400_000 * (1.4 - wave / 2) * weekend);
    const zcode = (offset % 5 === 0) ? Math.round(900_000 * wave) : 0;
    const opencode = (offset % 9 === 0) ? Math.round(600_000 * wave) : 0;
    const key = `${date.getFullYear()}-${String(date.getMonth() + 1).padStart(2, "0")}-${String(date.getDate()).padStart(2, "0")}`;
    const byAgent = { codex, claude, zcode, opencode };
    const dayTotal = codex + claude + zcode + opencode;
    Object.entries(byAgent).forEach(([id, value]) => {
      byAgentTotals[id] += value;
      if (value > 0) activeDays[id] += 1;
    });
    total += dayTotal;
    days.push({ date: key, tokens: dayTotal, byAgent });
  }
  return {
    isDemo: true,
    loadError: false,
    days,
    firstEventMs: now.getTime() - 181 * 86_400_000,
    lastEventMs: now.getTime(),
    totalTokens: total,
    topModels: [
      {
        model: "gpt-5.2-codex",
        agent: "codex",
        tokens: Math.round(byAgentTotals.codex * 0.9),
        share: (byAgentTotals.codex * 0.9 / total) * 100,
        responseTokensPerSecond: 36.9,
        responseSampleCount: 607,
        requestTiming: {
          requestDurationMs: { value: 23_500, sampleCount: 607 },
        },
      },
      {
        model: "claude-fable-5",
        agent: "claude",
        tokens: Math.round(byAgentTotals.claude * 0.72),
        share: (byAgentTotals.claude * 0.72 / total) * 100,
        responseTokensPerSecond: 62.8,
        responseSampleCount: 312,
        requestTiming: {
          firstTokenLatencyMs: { value: 1_910, sampleCount: 298 },
        },
      },
      {
        model: "claude-sonnet-5",
        agent: "claude",
        tokens: Math.round(byAgentTotals.claude * 0.28),
        share: (byAgentTotals.claude * 0.28 / total) * 100,
        responseTokensPerSecond: 102.4,
        responseSampleCount: 145,
        requestTiming: {
          firstTokenLatencyMs: { value: null, sampleCount: 0 },
        },
      },
      {
        model: "gpt-5.2",
        agent: "codex",
        tokens: Math.round(byAgentTotals.codex * 0.1),
        share: (byAgentTotals.codex * 0.1 / total) * 100,
        responseTokensPerSecond: 49.5,
        responseSampleCount: 84,
        requestTiming: {
          requestDurationMs: { value: 15_120, sampleCount: 84 },
        },
      },
      {
        model: "glm-5",
        agent: "zcode",
        tokens: byAgentTotals.zcode,
        share: (byAgentTotals.zcode / total) * 100,
        responseTokensPerSecond: 25.1,
        responseSampleCount: 92,
      },
    ],
    agents: ["codex", "claude", "zcode", "opencode"].map((id) => ({
      id,
      tokens: byAgentTotals[id],
      activeDays: activeDays[id],
    })),
    streakDays: 5,
    projects: [
      { path: "/Users/alice/work/metrik", base: 8_600_000, delta: 24.5, activeDays: 96 },
      { path: "/Users/alice/work/api-gateway", base: 4_100_000, delta: -12.8, activeDays: 61 },
      { path: "/Users/alice/notes", base: 1_400_000, delta: 3.2, activeDays: 38 },
      { path: "/Users/alice/work/data-pipeline", base: 700_000, delta: null, activeDays: 12 },
    ].map((spec, index) => {
      const weekly = Array.from({ length: 26 }, (_, week) => (
        Math.round(spec.base * Math.max(0.08, 0.55 + 0.45 * Math.sin((week + index * 5) / 3.2) + ((week * 7 + index) % 5) / 24))
      ));
      return {
        path: spec.path,
        label: spec.path.split("/").filter(Boolean).pop(),
        tokens: weekly.reduce((sum, value) => sum + value, 0),
        weekly,
        recentDeltaPercent: spec.delta,
        activeDays: spec.activeDays,
      };
    }),
  };
}

// 浏览器演示模式的分组规则存在内存里，预览也能完整走一遍"登记 / 隐藏"流程。
let demoProjectRules = { roots: [], hidden: [] };

// 演示用原始目录：notes 下有子目录（登记 notes 为项目根后并入），
// Downloads 命中内置隐藏。
const DEMO_RAW_PROJECTS = [
  { path: "/Users/alice/work/metrik", tokens: 48_600_000, usd: 2.14, sessions: 9, agents: ["claude", "codex"], model: "claude-fable-5" },
  { path: "/Users/alice/work/api-gateway", tokens: 21_300_000, usd: 0.86, sessions: 5, agents: ["codex"], model: "gpt-5.2-codex" },
  { path: "/Users/alice/notes", tokens: 4_200_000, usd: 0.13, sessions: 2, agents: ["zcode", "claude"], model: "GLM-5.2" },
  { path: "/Users/alice/notes/drafts", tokens: 2_200_000, usd: 0.06, sessions: 1, agents: ["zcode"], model: "GLM-5.2" },
  { path: "/Users/alice/Downloads/unzipped-sample", tokens: 900_000, usd: 0.03, sessions: 1, agents: ["codex"], model: "gpt-5.2" },
];

// 与后端同序的迷你解析器：用户规则最长前缀 → 内置隐藏 → 原样。
// 返回 null 表示隐藏。演示环境没有 .git 兜底。
function demoResolve(path) {
  const within = (p, root) => p === root || p.startsWith(`${root}/`);
  let best = null;
  demoProjectRules.roots.forEach((root) => {
    if (within(path, root) && (!best || root.length > best.length)) best = { length: root.length, path: root, kind: "root" };
  });
  demoProjectRules.hidden.forEach((dir) => {
    if (within(path, dir) && (!best || dir.length > best.length)) best = { length: dir.length, path: dir, kind: "hidden" };
  });
  if (best) return best.kind === "root" ? { path: best.path, pinned: true } : null;
  if (path === "/Users/alice" || path.startsWith("/Users/alice/.") || within(path, "/Users/alice/Downloads")) return null;
  return { path, pinned: false };
}

function demoSessions(period = "today") {
  const now = Date.now();
  const dayCount = period === "today" ? 1 : period === "week" ? 7 : 30;
  const sessions = [];
  const specs = [
    { agent: "codex", model: "gpt-5.2-codex", base: 12_400_000, usd: 0.42, rawProject: "/Users/alice/work/api-gateway" },
    { agent: "claude", model: "claude-fable-5", base: 38_200_000, usd: 1.92, rawProject: "/Users/alice/work/metrik" },
    { agent: "claude", model: "claude-sonnet-5", base: 6_800_000, usd: 0.21, rawProject: "/Users/alice/Downloads/unzipped-sample" },
    { agent: "codex", model: "gpt-5.2", base: 3_100_000, usd: 0.11, rawProject: "/Users/alice/notes/drafts" },
  ];
  for (let day = 0; day < Math.min(dayCount, 5); day += 1) {
    specs.forEach((spec, index) => {
      if ((day + index) % 3 === 2) return;
      const end = now - day * 86_400_000 - (index * 2 + 1) * 3_600_000;
      const tokens = Math.round(spec.base * (0.6 + ((day + index) % 4) / 5));
      const resolved = demoResolve(spec.rawProject);
      sessions.push({
        agent: spec.agent,
        sessionId: `demo-${day}-${index}-${spec.agent}`,
        startMs: end - (28 + index * 17) * 60_000,
        endMs: end,
        tokens,
        inputUncached: Math.round(tokens * 0.07),
        cacheRead: Math.round(tokens * 0.82),
        cacheWrite: Math.round(tokens * 0.06),
        output: Math.round(tokens * 0.05),
        model: spec.model,
        models: [spec.model],
        usd: spec.usd * (0.6 + ((day + index) % 4) / 5),
        eventCount: 40 + index * 13,
        project: resolved?.path ?? null,
        projectLabel: resolved ? resolved.path.split("/").filter(Boolean).pop() : null,
      });
    });
  }
  sessions.sort((a, b) => b.endMs - a.endMs);
  return { period, sessions, totalSessions: sessions.length, truncated: false, isDemo: true, loadError: false };
}

async function getUsageSessions(period = "today") {
  if (!isDesktop()) {
    await new Promise((resolve) => setTimeout(resolve, 200));
    return demoSessions(period);
  }
  try {
    return await invoke("usage_sessions", { period });
  } catch (error) {
    console.warn("Unable to load usage sessions.", error);
    return { period, sessions: [], totalSessions: 0, truncated: false, isDemo: false, loadError: true };
  }
}

function demoProjects(period = "today") {
  const now = Date.now();
  const merged = new Map();
  let hiddenTokens = 0;
  DEMO_RAW_PROJECTS.forEach((spec, index) => {
    const resolved = demoResolve(spec.path);
    if (!resolved) {
      hiddenTokens += spec.tokens;
      return;
    }
    const existing = merged.get(resolved.path) || {
      path: resolved.path,
      label: resolved.path.split("/").filter(Boolean).pop(),
      tokens: 0,
      usd: 0,
      sessionCount: 0,
      eventCount: 0,
      lastMs: now - (index * 3 + 1) * 3_600_000,
      agents: [],
      model: spec.model,
      pinned: resolved.pinned,
    };
    existing.tokens += spec.tokens;
    existing.usd += spec.usd;
    existing.sessionCount += spec.sessions;
    existing.eventCount += spec.sessions * 37;
    existing.pinned = existing.pinned || resolved.pinned;
    spec.agents.forEach((agent) => {
      if (!existing.agents.includes(agent)) existing.agents.push(agent);
    });
    merged.set(resolved.path, existing);
  });
  const projects = [...merged.values()]
    .map((project) => ({
      ...project,
      inputUncached: Math.round(project.tokens * 0.07),
      cacheRead: Math.round(project.tokens * 0.82),
      cacheWrite: Math.round(project.tokens * 0.06),
      output: Math.round(project.tokens * 0.05),
    }))
    .sort((a, b) => b.tokens - a.tokens);
  return {
    period,
    projects,
    totalProjects: projects.length,
    truncated: false,
    unattributedTokens: 1_900_000,
    unattributedAgents: ["cursor"],
    hiddenTokens,
    isDemo: true,
    loadError: false,
  };
}

async function getUsageProjects(period = "today") {
  if (!isDesktop()) {
    await new Promise((resolve) => setTimeout(resolve, 200));
    return demoProjects(period);
  }
  try {
    return await invoke("usage_projects", { period });
  } catch (error) {
    console.warn("Unable to load usage projects.", error);
    return { period, projects: [], totalProjects: 0, truncated: false, unattributedTokens: 0, unattributedAgents: [], hiddenTokens: 0, isDemo: false, loadError: true };
  }
}

function sanitizeDemoRules(rules) {
  const clean = (list) => [...new Set((list || [])
    .map((path) => String(path).trim().replace(/\\/g, "/").replace(/\/+$/, ""))
    .filter(Boolean))];
  const roots = clean(rules?.roots);
  return { roots, hidden: clean(rules?.hidden).filter((path) => !roots.includes(path)) };
}

async function getProjectRules() {
  if (!isDesktop()) {
    await new Promise((resolve) => setTimeout(resolve, 80));
    return { ...demoProjectRules };
  }
  try {
    return await invoke("project_rules");
  } catch (error) {
    console.warn("Unable to load project rules.", error);
    return { roots: [], hidden: [], loadError: true };
  }
}

async function setProjectRules(rules) {
  if (!isDesktop()) {
    await new Promise((resolve) => setTimeout(resolve, 120));
    demoProjectRules = sanitizeDemoRules(rules);
    return { ...demoProjectRules };
  }
  return invoke("set_project_rules", { rules });
}

async function getUsageReport() {
  if (!isDesktop()) {
    await new Promise((resolve) => setTimeout(resolve, 220));
    return demoReport();
  }
  try {
    return await invoke("usage_report");
  } catch (error) {
    console.warn("Unable to load the usage report.", error);
    return { loadError: true, isDemo: false, days: [], topModels: [], agents: [], totalTokens: 0, streakDays: 0, firstEventMs: null, lastEventMs: null };
  }
}

// 桌面端 WebView 不响应 blob 下载，导出走后端写入下载目录；返回完整路径。
async function exportCsvFile(fileName, content) {
  if (!isDesktop()) {
    return null;
  }
  return invoke("export_csv", { fileName, content });
}

async function rebuildLocalLedger(period = "today", options = {}) {
  if (!isDesktop()) {
    await new Promise((resolve) => setTimeout(resolve, 700));
    return demoSnapshot(period);
  }

  return invoke("rebuild_local_ledger", {
    period,
    widgetAgents: options.widgetAgents ?? null,
    stripAgents: options.stripAgents ?? null,
  });
}

async function getSyncSettings() {
  if (!isDesktop()) {
    await new Promise((resolve) => setTimeout(resolve, 120));
    return {
      demo: true,
      enabled: false,
      directory: null,
      deviceId: "demo-device",
      deviceLabel: t("演示设备"),
      lastExportMs: null,
      lastError: null,
      devices: [],
    };
  }
  return invoke("sync_settings");
}

async function configureSync(directory) {
  if (!isDesktop()) {
    throw new Error(t("浏览器演示模式不能配置同步"));
  }
  return invoke("configure_sync", { directory });
}

async function removeSyncDevice(deviceId) {
  if (!isDesktop()) {
    throw new Error(t("浏览器演示模式不能删除设备"));
  }
  return invoke("remove_sync_device", { deviceId });
}

async function getClaudeHookStatus() {
  if (!isDesktop()) {
    return {
      demo: true,
      installed: false,
      conflict: false,
      chained: false,
      replaced: false,
      lastDataAtMs: null,
      stale: false,
    };
  }
  return invoke("claude_hook_status");
}

async function setClaudeHook(enabled) {
  if (!isDesktop()) {
    throw new Error(t("浏览器演示模式不能配置钩子"));
  }
  return invoke("set_claude_hook", { enabled });
}

async function getAntigravityHookStatus() {
  if (!isDesktop()) {
    return {
      demo: true,
      installed: false,
      conflict: false,
      chained: false,
      replaced: false,
      lastDataAtMs: null,
      stale: false,
    };
  }
  return invoke("antigravity_hook_status");
}

async function setAntigravityHook(enabled) {
  if (!isDesktop()) {
    throw new Error(t("浏览器演示模式不能配置钩子"));
  }
  return invoke("set_antigravity_hook", { enabled });
}

async function refreshAntigravityCliQuota() {
  if (!isDesktop()) {
    throw new Error(t("浏览器演示模式不能调用本机 CLI"));
  }
  return invoke("refresh_antigravity_cli_quota");
}

async function getQoderCookieStatus() {
  if (!isDesktop()) {
    return { demo: true, configured: false, source: null, message: null };
  }
  return invoke("qoder_cookie_status");
}

async function configureQoderCookie(cookie) {
  if (!isDesktop()) {
    throw new Error(t("浏览器演示模式不能配置 Cookie"));
  }
  return invoke("configure_qoder_cookie", { cookie });
}

async function getDeepSeekKeyStatus() {
  return invoke("deepseek_key_status");
}

async function configureDeepSeekKey(apiKey) {
  return invoke("configure_deepseek_key", { apiKey });
}

async function getClaudeOauthStatus() {
  if (!isDesktop()) {
    return {
      demo: true,
      enabled: false,
      credentialsPresent: false,
      scopeOk: false,
      expired: false,
    };
  }
  return invoke("claude_oauth_status");
}

async function setClaudeOauth(enabled) {
  if (!isDesktop()) {
    throw new Error(t("浏览器演示模式不能配置官方配额来源"));
  }
  return invoke("set_claude_oauth", { enabled });
}

async function getCursorUsageStatus() {
  if (!isDesktop()) {
    return { demo: true, enabled: false, installed: false, signedIn: false, expired: false };
  }
  return invoke("cursor_usage_status");
}

async function setCursorUsage(enabled) {
  if (!isDesktop()) {
    throw new Error(t("浏览器演示模式不能配置 Cursor 用量来源"));
  }
  return invoke("set_cursor_usage", { enabled });
}

async function getGrokbotQuotaStatus() {
  if (!isDesktop()) {
    return { demo: true, enabled: false, installed: false, signedIn: false };
  }
  return invoke("grokbot_quota_status");
}

async function setGrokbotQuota(enabled) {
  if (!isDesktop()) {
    throw new Error(t("浏览器演示模式不能配置 Grok Bot 额度来源"));
  }
  return invoke("set_grokbot_quota", { enabled });
}

async function getResponseSpeedStatus() {
  if (!isDesktop()) {
    return {
      demo: true,
      running: false,
      sources: ["claude", "codex"].map((id) => ({
        id, enabled: false, configured: false, conflict: false,
        sampleCount: 0, lastSampleAtMs: null, error: null,
      })),
    };
  }
  return invoke("response_speed_status");
}

async function setResponseSpeedCollection(agentId, enabled) {
  if (!isDesktop()) {
    throw new Error(t("浏览器演示模式不能配置响应速度采集"));
  }
  return invoke("set_response_speed_collection", { agentId, enabled });
}

loadUsageSnapshot.demo = demoSnapshot;
loadUsageSnapshot.initial = (period = "today") => (
  isDesktop() ? pendingSnapshot(period) : demoSnapshot(period)
);

export {
  loadUsageSnapshot as getUsageSnapshot,
  loadQuotaSnapshot as getQuotaSnapshot,
  getUsageReport,
  getUsageSessions,
  getUsageProjects,
  getProjectRules,
  setProjectRules,
  exportCsvFile,
  rebuildLocalLedger,
  getSyncSettings,
  configureSync,
  removeSyncDevice,
  getClaudeHookStatus,
  setClaudeHook,
  getAntigravityHookStatus,
  setAntigravityHook,
  refreshAntigravityCliQuota,
  getClaudeOauthStatus,
  setClaudeOauth,
  getCursorUsageStatus,
  setCursorUsage,
  getGrokbotQuotaStatus,
  setGrokbotQuota,
  getResponseSpeedStatus,
  setResponseSpeedCollection,
  getQoderCookieStatus,
  configureQoderCookie,
  getDeepSeekKeyStatus,
  configureDeepSeekKey,
};
