//! 成本估算定价表（美元每百万 token）。
//!
//! 数据来源：LiteLLM 的公开价格表（`model_prices_and_context_window.json`）为主，
//! models.dev 的 `api.json` 补 LiteLLM 未收录的模型；两边都只取 openai / anthropic /
//! moonshot / zai / gemini / xai / minimax 七个官方第一方 API 的 provider，两源数值分歧记在
//! 生成文件头部待人工核对。构建期由 `scripts/update-pricing.mjs` 生成 `pricing_table.rs`
//! （`npm run pricing:update`）。运行时不联网——价格随发版更新，留在 git 里可审计。
//! `.github/workflows/pricing-refresh.yml` 每半个月跑一次并开 PR，人工核对 diff 后合并。
//!
//! ## 匹配规则：精确匹配，绝不前缀猜测
//!
//! 费率按模型 ID 或已确认的别名精确匹配。未单列费率的 `-YYYYMMDD` 日期快照
//! 使用基础模型的费率，例如 `claude-haiku-4-5-20251001` 使用 `claude-haiku-4-5`。
//!
//! 这里曾经用「最长前缀匹配」，结果是一场事故：表最新只到 `gpt-5.2`，而实际用的
//! 是 `gpt-5.6-sol`/`gpt-5.5`，于是它们静默命中了 `gpt-5` 的老价格——占 60% 用量
//! 的模型被按低 74% 的价格估算，总成本低估 42%。前缀匹配把"猜价格"伪装成了特性，
//! 正面违反 docs/PRODUCT-CONSTRAINTS.md 的数据真实性约束。**匹配不上就归入 unpriced，不要再加兜底。**
//!
//! ## 覆盖范围
//!
//! 表内是七个第一方官方 API 的价目（生成时剥掉 LiteLLM 键的 provider 前缀，
//! 按裸模型名匹配）。OpenCode、Antigravity 等直连这些官方 API 的用量因此可以
//! 计价（如 kimi-k2.5、glm-4.6、gemini-3-flash-preview）。
//!
//! 生成表覆盖不到的官方 API（DeepSeek、阿里云百炼的 Qwen、腾讯混元）按官方定价页手动
//! 补在 MANUAL_PRICING，规则不变：只认官方第一方价目，不借第三方转售价。
//!
//! ## 分时定价
//!
//! DeepSeek 按时段分峰谷，谷段是峰段的 5 折。所以 `price_for` 收事件
//! 时间戳：成本必须逐事件计价，先按模型汇总再乘单价会把时段信息抹掉。
//! 表里存峰段（标准）价，谷段在查表时打折，见 OFF_PEAK_HALF_PRICE。
//!
//! 峰段除了钟点还有一根**星期**轴：官方两个窗口只在周一至周五生效，周六周日
//! 全天谷段（2026-08-23 北京时间起）。而周几要按**北京时间**数，不是 UTC ——
//! 北京早 8 小时，UTC 周五 16:00 起北京已是周六。只看钟点的话，周末落在窗口
//! 里的用量会按峰段价估算，正好高一倍，而所有断言照样绿。
//!
//! 订阅制 coding plan 的专属模型 ID 一律 unpriced：Kimi Code 的 kimi-for-coding 等。
//! 订阅额度按周期重置、不按 token 卖；
//! LiteLLM 里那些名字的 Bedrock/Azure/Cloudflare 条目是第三方转售价，拿来当
//! 官方价就是猜价格。Kimi 官方文档只说 Extra Usage 按量计费且"接近开放平台
//! 官方 API 价"，但未公布订阅模型 ID 的逐 token 价目——官方公布前不加。
//! 同理，带 -preview 后缀的官方价不补给稳定版名字（gemini-3.1-pro 不计价）。
//!
//! 唯一的窄例外是「同一模型」别名：Kimi Code 订阅记的 `kimi-code/k3` 就是
//! Kimi K3 本身；ZCode coding-plan 记的 `GLM-5.2` 只是 glm-5.2 的大小写变体。
//! 都按同一模型的官方第一方 API 价估算（成本页始终标注为估算，不与官方账单
//! 混淆）。不借第三方转售价、不映射到别的模型，见 SUBSCRIPTION_ALIASES。
//!
//! 缓存口径：OpenAI 按各模型公布的短时缓存写入价估算，无单独写入价时记 0。
//! Anthropic 按 TTL 分级，LiteLLM 给的是最常见的 5 分钟档，1 小时档更贵——
//! 长 TTL 场景会低估。moonshot / zai / gemini 的缓存写入 LiteLLM 同样无字段，
//! 记 0。这是估算，不是账单。
//!
//! 按图片、时长等单位收费但没有逐 token 价的模型不进入表。LiteLLM 对这类模型
//! 可能把 token 输入/输出价填成 0；把占位值当成官方零价会错误显示为免费。

#[path = "pricing_table.rs"]
mod table;

pub use table::PRICING_AS_OF;
use table::{PRICING_ALIASES, PRICING_TABLE};

/// 单个模型的分量单价，单位：美元 / 百万 token。
#[derive(Clone, Copy, Debug)]
pub struct Pricing {
    pub input: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub output: f64,
}

impl Pricing {
    const fn halved(self) -> Self {
        Self {
            input: self.input / 2.0,
            cache_read: self.cache_read / 2.0,
            cache_write: self.cache_write / 2.0,
            output: self.output / 2.0,
        }
    }
}

// 腾讯云 TokenHub 国际站目录价：https://www.tencentcloud.com/document/product/1300/78937
const HY4_STANDARD_RATE: Pricing = Pricing {
    input: 0.834,
    cache_read: 0.042,
    cache_write: 0.0,
    output: 2.501,
};
const HY4_FLASH_STANDARD_RATE: Pricing = Pricing {
    input: 0.07,
    cache_read: 0.003,
    cache_write: 0.0,
    output: 0.281,
};

/// 手动补充的官方第一方价目（生成表之外）：模型太新、两个来源都未收录时
/// 按官方定价页临时补齐，**收录后即删**——两处都留会让手工值一直压过生成值，
/// 官方调价后刷新生成表也不生效。查找时先于生成表命中。
///
/// 生成表收录了但数值错的模型也在这里覆盖（如 LiteLLM 曾把 glm-4.5 家族的
/// 缓存命中价记成未打折输入价；该家族现已滑出解析视界、整代裁剪，覆盖随之
/// 删除）。上游修正、数值一致后即删。
///
/// 已被生成表收录、数值与手工值一致的条目从这里删掉（如 glm-5.2、kimi-k3、
/// glm-5-turbo）；下面的测试仍按各自官方定价页的数值断言，钉的是价格本身，
/// 不是它存在哪张表里。
///
/// 来源：
/// - deepseek-v4-pro / deepseek-flash：DeepSeek 官方定价页
///   api-docs.deepseek.com/quick_start/pricing（2026-10-04 核对；v4-pro 自
///   2026-08-20 起未变，官方更新日志写明 9 月 14 日后继续服务、计费不变）。
///   存的是峰段标准价，谷段由 OFF_PEAK_HALF_PRICE 打 5 折。缓存写入官方不单独
///   计费 → 记 0。
/// - deepseek-v4-flash / deepseek-v4-flash-vision-exp：2026-09-10 04:00 UTC
///   下线前的峰段价（v4-flash 2026-08-20 核对；vision-exp 2026-08-21 上线即与
///   v4-flash 同价，见 2026-08-28 的定价页存档）。此后旧名按 deepseek-flash
///   计费，见 RETIRED_ROUTES。
/// - Kimi K3.2 Flash：按官方公布的美元单价估算 Kimi Code 用量，缓存写入取 5 分钟档。
///   https://www.kimi.com/en/blog/kimi-k3-2-flash
/// - qwen3.8-max / qwen4-max：阿里云百炼新加坡国际部署费率，缓存读采用隐式缓存价。
///   https://www.alibabacloud.com/help/en/model-studio/qwen3-8-max
///   https://www.alibabacloud.com/help/en/model-studio/qwen4-max
///   Qwen4 缓存写按显式缓存文档的 5 分钟档（输入价的 125%）估算。
///   https://www.alibabacloud.com/help/en/model-studio/explicit-cache-qwen4
const MANUAL_PRICING: &[(&str, Pricing)] = &[
    (
        "deepseek-flash",
        Pricing {
            input: 0.3,
            cache_read: 0.006,
            cache_write: 0.0,
            output: 1.2,
        },
    ),
    (
        "deepseek-v4-flash",
        Pricing {
            input: 0.44,
            cache_read: 0.014,
            cache_write: 0.0,
            output: 1.32,
        },
    ),
    (
        "deepseek-v4-flash-vision-exp",
        Pricing {
            input: 0.44,
            cache_read: 0.014,
            cache_write: 0.0,
            output: 1.32,
        },
    ),
    (
        "deepseek-v4-pro",
        Pricing {
            input: 1.32,
            cache_read: 0.044,
            cache_write: 0.0,
            output: 3.96,
        },
    ),
    (
        "kimi-k3.2-flash",
        Pricing {
            input: 0.3,
            cache_read: 0.006,
            cache_write: 0.3,
            output: 1.2,
        },
    ),
    ("hy4", HY4_STANDARD_RATE),
    ("hy4-flash", HY4_FLASH_STANDARD_RATE),
    (
        "qwen3.8-max",
        Pricing {
            input: 2.0,
            cache_read: 0.25,
            cache_write: 2.5,
            output: 6.0,
        },
    ),
    (
        "qwen4-max",
        Pricing {
            input: 1.5,
            cache_read: 0.075,
            cache_write: 1.875,
            output: 4.5,
        },
    ),
];

/// 官方按时段分价的模型：谷段单价 = 表内标准价 × 0.5。
/// DeepSeek 定价页（2026-08-23 核对）：峰段 01:00–04:00 与 06:00–10:00 UTC、
/// **且只在周一至周五**，其余时段为谷段、5 折。表内存峰段标准价，与其他模型
/// 「存官方标价」一致。
const OFF_PEAK_HALF_PRICE: &[&str] = &[
    "deepseek-flash",
    "deepseek-v4-flash",
    "deepseek-v4-flash-vision-exp",
    "deepseek-v4-pro",
];

/// 「周末全天谷段」这条规则生效的时刻：北京时间 2026-08-23 00:00，
/// 即 2026-08-22 16:00 UTC。**此前的事件不按这条规则重算** —— 否则一次升级
/// 会把用户看过的历史成本悄悄改成另一个数。
const WEEKEND_OFF_PEAK_FROM_MS: i64 = 1_787_414_400_000;

/// 中国法定节假日全天谷段：这条规则在 2026-09-18 前后加入官方定价页
/// （web.archive.org 快照 09-17 尚无、09-19 已有），其后的假期按国务院办公厅
/// 《关于2026年部分节假日安排的通知》的放假区间计（北京时间日期，含两端）。
/// 调休上班的周末不列入：定价页原文"周一至周五…为高峰；其余时段，包括周末…
/// 均为空闲"，周末本来就是谷段。
/// 每年 11 月前后公布次年安排后要补上，否则假期按工作日峰段估算（偏高）。
const BEIJING_HOLIDAYS: &[(&str, &str)] =
    &[("2026-09-25", "2026-09-27"), ("2026-10-01", "2026-10-07")];

const GEMINI_DECEMBER_CUTOVER_MS: i64 = 1_796_083_200_000;

/// 已下线、由新模型接管并按新模型价计费的旧模型名：(旧名, 生效时刻, 新名)。
/// DeepSeek 2026-09-10 更新日志：V4-Flash 与 V4-Flash-Vision-Exp 下线，
/// 旧名路由到 V4.1-Flash 并按 Flash 价计费，新价 04:00 UTC 生效。生效前的
/// 事件仍按旧名当时的价目。
/// Gemini API 定价页（2026-11-12 核对）：2026-12-01 起，2.5 Pro 和 2.5 Flash
/// 分别按 3.8 Flash 和 3.5 Flash-Lite 的费率计费。
const RETIRED_ROUTES: &[(&str, i64, &str)] = &[
    ("deepseek-v4-flash", 1_789_012_800_000, "deepseek-flash"),
    (
        "deepseek-v4-flash-vision-exp",
        1_789_012_800_000,
        "deepseek-flash",
    ),
    (
        "gemini-2.5-pro",
        GEMINI_DECEMBER_CUTOVER_MS,
        "gemini-3.8-flash",
    ),
    (
        "gemini-2.5-flash",
        GEMINI_DECEMBER_CUTOVER_MS,
        "gemini-3.5-flash-lite",
    ),
];

const GEMINI_4_PROMOTIONAL_RATE: Pricing = Pricing {
    input: 2.0,
    cache_read: 0.1,
    cache_write: 0.0,
    output: 10.0,
};

const GEMINI_4_STANDARD_RATE: Pricing = Pricing {
    input: 4.0,
    cache_read: 0.2,
    cache_write: 0.0,
    output: 20.0,
};

/// (模型, 生效时刻, 调价前费率, 调价后费率)。保留两档费率可让生成表刷新后
/// 继续按事件时间计价。历史费率滑出解析视界且生成表采用新价后可移除。
/// Gemini 定价页按日期公布标准档，切换时刻取 UTC 午夜。
/// 腾讯云 Hy4 和 Hy4 Flash 的首发优惠截止时间按北京时间。
const SCHEDULED_PRICE_CHANGES: &[(&str, i64, Pricing, Pricing)] = &[
    (
        "gemini-4-argon",
        GEMINI_DECEMBER_CUTOVER_MS,
        GEMINI_4_PROMOTIONAL_RATE,
        GEMINI_4_STANDARD_RATE,
    ),
    (
        "gemini-4-carbon",
        GEMINI_DECEMBER_CUTOVER_MS,
        GEMINI_4_PROMOTIONAL_RATE,
        GEMINI_4_STANDARD_RATE,
    ),
    (
        "gemini-3.8-flash",
        1_798_761_600_000,
        Pricing {
            input: 0.75,
            cache_read: 0.075,
            cache_write: 0.0,
            output: 3.75,
        },
        Pricing {
            input: 1.5,
            cache_read: 0.15,
            cache_write: 0.0,
            output: 7.5,
        },
    ),
    (
        "hy4",
        1_798_732_800_000, // 2027-01-01 00:00 北京时间
        HY4_STANDARD_RATE.halved(),
        HY4_STANDARD_RATE,
    ),
    (
        "hy4-flash",
        1_796_011_200_000, // 2026-11-30 12:00 北京时间
        HY4_FLASH_STANDARD_RATE.halved(),
        HY4_FLASH_STANDARD_RATE,
    ),
];

/// 订阅制 coding plan 的模型 ID → 同一模型的官方第一方 API 价（估算口径）。
/// 仅限"同一模型"，且要有官方佐证，不是看名字像就归一：
/// - Kimi Code 订阅记的 `kimi-code/k3` 就是 kimi-k3 本身，
///   官方称 Extra Usage"接近开放平台官方 API 价"；成本页始终标注为估算。
///   `kimi-code/k3-256k` 是官方文档写明的同一模型的 256K 上下文版（"The 256K
///   context version of Kimi K3…delivers the same results"，2026-08-31 核对），
///   Hermes 记的裸名 `k3` 同样是它——按同一官方 API 价估算。官方明说 k3 (1M)
///   的订阅额度消耗约为 k3-256k 的两倍，但那讲的是套餐额度，不是逐 token 价；
///   官方未公布 256k 档单独的 API 价目，Kimi 官方又历来按上下文档分价
///   （kimi-latest-8k/32k/128k），官方公布后再分档。
/// - `kimi-for-coding` 曾按 K2.7 Code 计价（2026-08-31 核对）；2026-10-25
///   官方模型表把它改映射到 K2.8 Preview，而 K2.8 Preview 没有逐 token 的
///   官方 API 价目——别名删除，宁可 unpriced 也不按过期的官方佐证猜价。
///   其高速变体 `kimi-for-coding-highspeed` 官方仍映射 K2.7 Code Highspeed，
///   按该模型官方 API 价估算。
/// - K3.1 Pro（2026-10-23 发布）的订阅写法：Kimi Code 记 `kimi-code/k3.1-pro`
///   （第三方工具集成文档同款 ID），Hermes 记裸名 `k3.1-pro`；官方模型表
///   写明它们就是 K3.1 Pro / K3.1 Pro Highspeed 本身，按官方 API 价估算
///   （kimi.ai 定价页 2026-10-25 核对：$2/$0.20/写 $2(5m)/$10，高速档
///   $4/$0.20/写 $4/$20）。`kimi-code/k2.8-preview` 的 ID 存在但 K2.8
///   Preview 无 API 价目，与 kimi-code/k4 一样保持 unpriced。
/// - ZCode coding-plan 记的 `GLM-5.2`、`GLM-5.3`、`GLM-5.3-Flash` 只是
///   glm-5.2、glm-5.3、glm-5.3-flash 的大小写变体，同一模型。
/// - Grok Build 订阅记的 `grok-4.5-build`：docs.x.ai 模型页里 grok-4.5 的官方
///   别名就含 `grok-build-latest`（Build 产品线 = grok-4.5，2026-08-19 核对），
///   故按 grok-4.5 官方 API 价估算。
/// - Codex 自动评审记的 `codex-auto-review`：OpenAI 官方页
///   alignment.openai.com/auto-review 明写「Auto-review uses GPT-5.4 Thinking
///   (low reasoning)」（2026-08-20 核对），故按 gpt-5.4 官方 API 价估算。
///
/// - DeepSeek-V4-Flash-0731、DeepSeek-V4.1-Flash-1017 和 1214 按 Flash 计价，
///   DeepSeek-V4-Pro-0813 按 Pro 计价。https://api-docs.deepseek.com/quick_start/pricing/
///
/// 没有官方价的订阅 ID 继续 unpriced（kimi-for-coding → K2.8 Preview、
/// kimi-code/k2.8-preview、kimi-code/k4 等），见上。
const SUBSCRIPTION_ALIASES: &[(&str, &str)] = &[
    ("GLM-5.2", "glm-5.2"),
    ("GLM-5.3", "glm-5.3"),
    ("GLM-5.3-Flash", "glm-5.3-flash"),
    ("GLM-5.3-FlashX", "glm-5.3-flashx"),
    ("kimi-code/k3", "kimi-k3"),
    ("kimi-code/k3-256k", "kimi-k3"),
    ("k3", "kimi-k3"),
    ("k3-256k", "kimi-k3"),
    ("kimi-code/k3.1-pro", "kimi-k3.1-pro"),
    ("kimi-code/k3.1-pro-highspeed", "kimi-k3.1-pro-highspeed"),
    ("k3.1-pro", "kimi-k3.1-pro"),
    ("k3.1-pro-highspeed", "kimi-k3.1-pro-highspeed"),
    ("kimi-code/k3.2-flash", "kimi-k3.2-flash"),
    ("k3.2-flash", "kimi-k3.2-flash"),
    (
        "kimi-code/kimi-for-coding-highspeed",
        "kimi-k2.7-code-highspeed",
    ),
    ("kimi-for-coding-highspeed", "kimi-k2.7-code-highspeed"),
    ("grok-4.5-build", "grok-4.5"),
    ("codex-auto-review", "gpt-5.4"),
    ("deepseek-v4-flash-0731", "deepseek-v4-flash"),
    ("deepseek-v4-pro-0813", "deepseek-v4-pro"),
    ("deepseek-v4.1-flash", "deepseek-flash"),
    ("deepseek-v4.1-flash-1017", "deepseek-flash"),
    ("DeepSeek-V4.1-Flash-1017", "deepseek-flash"),
    ("deepseek-v4.1-flash-1214", "deepseek-flash"),
];

/// 不带单次请求输入量的定价，即只按基础档计。
#[cfg(test)]
pub fn price_for(model: &str, occurred_at_ms: i64) -> Option<Pricing> {
    price_for_request(model, occurred_at_ms, None)
}

/// 返回 `model` 在 `occurred_at_ms` 时刻的定价；表里没有则返回 `None`
/// （调用方归入 unpriced，不得臆造价格）。见模块文档：只精确匹配，日期快照
/// 后缀与明确别名除外。时间戳决定分时折扣、退役路由和定期调价。
///
/// https://developers.openai.com/api/docs/pricing.md
/// https://docs.grok.com/developers/release-notes
/// Only validated request sizes select the long-context tier; missing evidence
/// retains the base estimate rather than using cumulative session counters.
pub fn price_for_request(
    model: &str,
    occurred_at_ms: i64,
    request_input_tokens: Option<i64>,
) -> Option<Pricing> {
    let (canonical, base) = resolve(model, occurred_at_ms)?;
    // https://developers.openai.com/api/docs/changelog (Aug 21, 2026)
    // Sol's promotion ran Aug 21 through Nov 30, 2026. Use UTC midnight
    // for date-only announcements, as for the Gemini price changes.
    let sol = matches!(
        canonical,
        "gpt-5.6-sol" | "gpt-5.6" | "gpt-daybreak-blue-latest" | "daybreak-blue-latest"
    );
    let mut price = if sol && (1_787_270_400_000..1_796_083_200_000).contains(&occurred_at_ms) {
        Pricing {
            input: 4.0,
            cache_read: 0.4,
            cache_write: 5.0,
            output: 20.0,
        }
    } else if in_off_peak(canonical, occurred_at_ms) {
        base.halved()
    } else {
        base
    };
    let input = request_input_tokens.unwrap_or_default();
    let grok_long = input > 200_000
        && matches!(
            canonical,
            "grok-4.6" | "grok-4.6-latest" | "grok-4.7" | "grok-4.7-latest"
        );
    let openai_long = input > 272_000
        && (sol
            || matches!(
                canonical,
                "gpt-5.4"
                    | "gpt-5.4-2026-03-05"
                    | "gpt-5.4-pro"
                    | "gpt-5.4-pro-2026-03-05"
                    | "gpt-5.5"
                    | "gpt-5.5-2026-04-23"
                    | "gpt-5.5-pro"
                    | "gpt-5.5-pro-2026-04-23"
                    | "gpt-5.6-terra"
                    | "gpt-5.6-luna"
                    | "gpt-6-astra"
                    | "gpt-6-sol"
                    | "gpt-6-luna"
                    | "gpt-6-cyber"
                    | "gpt-6-rosalind"
                    | "gpt-6-astra-law"
                    | "gpt-6-astra-healthcare"
                    | "gpt-6-luna-healthcare"
                    | "gpt-6.1-sol"
                    | "gpt-6.1-sol-healthcare"
                    | "gpt-6.1-terra"
                    | "gpt-6.1-terra-healthcare"
                    | "gpt-6.2-astra"
                    | "gpt-6.2-astra-healthcare"
                    | "gpt-6.2-astra-law"
                    | "gpt-6.2-cyber"
                    | "gpt-6.2-sol"
                    | "gpt-6.2-sol-healthcare"
                    | "gpt-6.3-astra"
                    | "gpt-6.3-astra-healthcare"
                    | "gpt-6.3-astra-law"
            ));
    if grok_long || openai_long {
        price.input *= 2.0;
        price.cache_read *= 2.0;
        price.cache_write *= 2.0;
        price.output *= if grok_long { 2.0 } else { 1.5 };
    }
    Some(price)
}

/// 归一到表里的规范名，连同标准价一起返回。规范名（而不是调用方传进来的
/// 别名）才是查分时定价的依据。仅对完整模型名做大小写无关的精确匹配，
/// 绝不做前缀或跨模型猜测。
fn resolve(model: &str, occurred_at_ms: i64) -> Option<(&'static str, Pricing)> {
    // 别名先归一（版本名 deepseek-v4-flash-0731 → deepseek-v4-flash），
    // 再看归一后的名字在这一刻是否已下线改路由。
    let model = subscription_alias(model).unwrap_or(model);
    exact(model, occurred_at_ms).or_else(|| {
        let canonical = pricing_alias(model).or_else(|| strip_date_suffix(model))?;
        exact(canonical, occurred_at_ms)
    })
}

/// 若模型名只是第一方价格表里某个官方模型 ID 的大小写变体（如 `GLM-5.3` / `glm-5.3`、
/// `minimax-m3.1-flash` / `MiniMax-M3.1-Flash`），返回表内的官方拼写，供聚合展示去重。
/// 不把订阅专属 ID（如 `kimi-code/k3` 与 `kimi-code/k3-256k`）合并成同一个展示名，
/// 也不剥离 `-YYYYMMDD` 日期快照。
pub fn canonical_model_spelling(model: &str) -> Option<&'static str> {
    MANUAL_PRICING
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(model))
        .map(|(name, _)| *name)
        .or_else(|| {
            PRICING_TABLE
                .binary_search_by(|(name, _)| (*name).cmp(model))
                .ok()
                .map(|index| PRICING_TABLE[index].0)
        })
        .or_else(|| {
            PRICING_TABLE
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(model))
                .map(|(name, _)| *name)
        })
}

/// DeepSeek 峰段是 01:00–04:00 与 06:00–10:00 UTC（左闭右开）、且只在周一至
/// 周五；北京时间的周六周日与法定节假日全天谷段。其余时段为谷段。
fn in_off_peak(canonical: &str, occurred_at_ms: i64) -> bool {
    if !OFF_PEAK_HALF_PRICE.contains(&canonical) {
        return false;
    }
    if occurred_at_ms >= WEEKEND_OFF_PEAK_FROM_MS && in_beijing_weekend(occurred_at_ms) {
        return true;
    }
    if in_beijing_holiday(occurred_at_ms) {
        return true;
    }
    // Unix 纪元起点就是 UTC 00:00，UTC 又没有夏令时，整除即可，不必引 chrono。
    let hour = occurred_at_ms.div_euclid(3_600_000).rem_euclid(24);
    !((1..4).contains(&hour) || (6..10).contains(&hour))
}

/// 这一刻在**北京时间**里是不是周六或周日。
///
/// 周几必须按北京时间数：官方那句规则整句写在北京时区里，而北京早 8 小时——
/// UTC 周五 16:00 起那边已是周六，UTC 周日 16:00 起那边已是周一。按 UTC 数的
/// 话，每周有 16 小时判反。（现行两个窗口都够不着这 16 小时，所以今天两种
/// 读法算出来的价一模一样；哪天窗口往后挪一点，按 UTC 数的那份就开始错钱，
/// 而对着已公布窗口写的断言一条都不会红。）
///
/// UTC+8 是固定偏移、无夏令时，加 8 小时再整除即可，同样不必引 chrono。
fn in_beijing_weekend(occurred_at_ms: i64) -> bool {
    let day = (occurred_at_ms + 8 * 3_600_000).div_euclid(86_400_000);
    // 1970-01-01 是星期四，所以 +4 之后 0 = 周日、6 = 周六。
    matches!((day + 4).rem_euclid(7), 0 | 6)
}

/// 这一刻的北京时间日期是否落在 BEIJING_HOLIDAYS 的某个区间里。
fn in_beijing_holiday(occurred_at_ms: i64) -> bool {
    let date = chrono::DateTime::from_timestamp_millis(occurred_at_ms + 8 * 3_600_000)
        .map(|moment| moment.date_naive().format("%Y-%m-%d").to_string());
    // ISO 日期按字典序比较即按日期先后比较。
    date.is_some_and(|date| {
        BEIJING_HOLIDAYS
            .iter()
            .any(|(first, last)| *first <= date.as_str() && date.as_str() <= *last)
    })
}

fn exact(model: &str, occurred_at_ms: i64) -> Option<(&'static str, Pricing)> {
    let model = RETIRED_ROUTES
        .iter()
        .find(|(retired, from_ms, _)| {
            retired.eq_ignore_ascii_case(model) && occurred_at_ms >= *from_ms
        })
        .map_or(model, |&(_, _, target)| target);
    if let Some(&(changed, from_ms, before, after)) = SCHEDULED_PRICE_CHANGES
        .iter()
        .find(|(changed, _, _, _)| changed.eq_ignore_ascii_case(model))
    {
        let price = if occurred_at_ms < from_ms {
            before
        } else {
            after
        };
        return Some((changed, price));
    }
    MANUAL_PRICING
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(model))
        .map(|&(name, pricing)| (name, pricing))
        .or_else(|| {
            PRICING_TABLE
                .binary_search_by(|(name, _)| (*name).cmp(model))
                .ok()
                .map(|index| PRICING_TABLE[index])
        })
        .or_else(|| {
            PRICING_TABLE
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(model))
                .copied()
        })
}

fn pricing_alias(model: &str) -> Option<&'static str> {
    PRICING_ALIASES
        .binary_search_by(|(alias, _)| (*alias).cmp(model))
        .ok()
        .map(|index| PRICING_ALIASES[index].1)
        .or_else(|| {
            PRICING_ALIASES
                .iter()
                .find(|(alias, _)| alias.eq_ignore_ascii_case(model))
                .map(|(_, target)| *target)
        })
}

/// 订阅别名只按全名命中（`kimi-code/k3` → `kimi-k3`），不做任何前缀猜测。
fn subscription_alias(model: &str) -> Option<&'static str> {
    SUBSCRIPTION_ALIASES
        .iter()
        .find(|(alias, _)| alias.eq_ignore_ascii_case(model))
        .map(|(_, target)| *target)
}

/// `claude-haiku-4-5-20251001` → `claude-haiku-4-5`。只认 8 位数字结尾，
/// 所以 `gpt-5.6-sol` 这种非日期后缀不会被剥掉去碰运气。
fn strip_date_suffix(model: &str) -> Option<&str> {
    let (base, date) = model.rsplit_once('-')?;
    (date.len() == 8 && date.bytes().all(|byte| byte.is_ascii_digit())).then_some(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn astra_request_boundary_and_missing_evidence() {
        for input in [None, Some(272_000), Some(-1)] {
            let price = price_for_request("gpt-6-astra", 0, input).unwrap();
            assert_eq!(
                (
                    price.input,
                    price.cache_read,
                    price.cache_write,
                    price.output
                ),
                (10.0, 1.0, 12.5, 50.0)
            );
        }
        let price = price_for_request("gpt-6-astra", 0, Some(272_001)).unwrap();
        assert_eq!(
            (
                price.input,
                price.cache_read,
                price.cache_write,
                price.output
            ),
            (20.0, 2.0, 25.0, 75.0)
        );
        assert!(price_for_request("other/gpt-6-astra", 0, Some(300_000)).is_none());
        assert_eq!(
            price_for_request("gpt-5", 0, Some(300_000)).unwrap().input,
            price_for("gpt-5", 0).unwrap().input
        );
    }

    #[test]
    fn openai_models_use_long_context_rates_only_with_request_evidence() {
        for (model, standard, long) in [
            ("gpt-5.4", (2.5, 0.25, 0.0, 15.0), (5.0, 0.5, 0.0, 22.5)),
            (
                "gpt-5.4-pro",
                (30.0, 30.0, 0.0, 180.0),
                (60.0, 60.0, 0.0, 270.0),
            ),
            ("gpt-5.5", (5.0, 0.5, 0.0, 30.0), (10.0, 1.0, 0.0, 45.0)),
            (
                "gpt-5.5-pro",
                (30.0, 30.0, 0.0, 180.0),
                (60.0, 60.0, 0.0, 270.0),
            ),
            (
                "gpt-5.6-sol",
                (5.0, 0.5, 6.25, 30.0),
                (10.0, 1.0, 12.5, 45.0),
            ),
            (
                "gpt-5.6-terra",
                (2.0, 0.2, 2.5, 12.0),
                (4.0, 0.4, 5.0, 18.0),
            ),
            (
                "gpt-5.6-luna",
                (0.2, 0.02, 0.25, 1.2),
                (0.4, 0.04, 0.5, 1.8),
            ),
            (
                "gpt-6-cyber",
                (20.0, 2.0, 25.0, 100.0),
                (40.0, 4.0, 50.0, 150.0),
            ),
            ("gpt-6-sol", (2.0, 0.2, 2.5, 10.0), (4.0, 0.4, 5.0, 15.0)),
            (
                "gpt-6-rosalind",
                (10.0, 1.0, 12.5, 50.0),
                (20.0, 2.0, 25.0, 75.0),
            ),
            (
                "gpt-6-astra-law",
                (10.0, 1.0, 0.0, 50.0),
                (20.0, 2.0, 0.0, 75.0),
            ),
            (
                "gpt-6.2-astra-law",
                (8.0, 0.4, 10.0, 40.0),
                (16.0, 0.8, 20.0, 60.0),
            ),
            ("gpt-6.1-sol", (2.0, 0.1, 2.5, 10.0), (4.0, 0.2, 5.0, 15.0)),
            (
                "gpt-6.1-terra",
                (1.0, 0.05, 1.25, 5.0),
                (2.0, 0.1, 2.5, 7.5),
            ),
            (
                "gpt-6-luna",
                (0.1, 0.01, 0.125, 0.5),
                (0.2, 0.02, 0.25, 0.75),
            ),
            (
                "gpt-6.2-astra",
                (8.0, 0.4, 10.0, 40.0),
                (16.0, 0.8, 20.0, 60.0),
            ),
            ("gpt-6.2-sol", (2.0, 0.1, 2.5, 10.0), (4.0, 0.2, 5.0, 15.0)),
            (
                "gpt-6.3-astra",
                (8.0, 0.4, 10.0, 40.0),
                (16.0, 0.8, 20.0, 60.0),
            ),
            (
                "gpt-6-astra-healthcare",
                (10.0, 1.0, 0.0, 50.0),
                (20.0, 2.0, 0.0, 75.0),
            ),
            (
                "gpt-6.1-sol-healthcare",
                (2.0, 0.1, 0.0, 10.0),
                (4.0, 0.2, 0.0, 15.0),
            ),
            (
                "gpt-6.2-astra-healthcare",
                (8.0, 0.4, 10.0, 40.0),
                (16.0, 0.8, 20.0, 60.0),
            ),
            (
                "gpt-6.2-sol-healthcare",
                (2.0, 0.1, 2.5, 10.0),
                (4.0, 0.2, 5.0, 15.0),
            ),
            (
                "gpt-6.3-astra-healthcare",
                (8.0, 0.4, 10.0, 40.0),
                (16.0, 0.8, 20.0, 60.0),
            ),
            (
                "gpt-6-luna-healthcare",
                (0.1, 0.01, 0.125, 0.5),
                (0.2, 0.02, 0.25, 0.75),
            ),
            (
                "gpt-6.1-terra-healthcare",
                (1.0, 0.05, 1.25, 5.0),
                (2.0, 0.1, 2.5, 7.5),
            ),
            (
                "gpt-6.2-cyber",
                (40.0, 2.0, 50.0, 200.0),
                (80.0, 4.0, 100.0, 300.0),
            ),
            (
                "gpt-6.3-astra-law",
                (8.0, 0.4, 10.0, 40.0),
                (16.0, 0.8, 20.0, 60.0),
            ),
        ] {
            let base = price_for_request(model, 0, Some(272_000)).unwrap();
            assert_eq!(
                (base.input, base.cache_read, base.cache_write, base.output),
                standard
            );
            let extended = price_for_request(model, 0, Some(272_001)).unwrap();
            assert_eq!(
                (extended.input, extended.cache_read, extended.cache_write),
                (long.0, long.1, long.2),
                "{model}"
            );
            assert!((extended.output - long.3).abs() < 1e-9, "{model}");
            let unknown = price_for_request(model, 0, None).unwrap();
            assert_eq!(
                (
                    unknown.input,
                    unknown.cache_read,
                    unknown.cache_write,
                    unknown.output
                ),
                standard
            );
        }
    }

    #[test]
    fn dated_openai_models_use_the_same_request_threshold_as_their_base_models() {
        for (snapshot, model) in [
            ("gpt-5.4-2026-03-05", "gpt-5.4"),
            ("gpt-5.4-pro-2026-03-05", "gpt-5.4-pro"),
            ("gpt-5.5-2026-04-23", "gpt-5.5"),
            ("gpt-5.5-pro-2026-04-23", "gpt-5.5-pro"),
        ] {
            for input in [None, Some(272_000), Some(272_001)] {
                let rates = |name| {
                    let p = price_for_request(name, ANY_TIME_MS, input).unwrap();
                    (p.input, p.cache_read, p.cache_write, p.output)
                };
                assert_eq!(rates(snapshot), rates(model), "{snapshot} {input:?}");
            }
        }
    }

    #[test]
    fn sol_promotion_applies_only_to_usage_inside_the_published_dates() {
        let start = 1_787_270_400_000;
        let end = 1_796_083_200_000;
        for model in [
            "gpt-5.6-sol",
            "GPT-5.6",
            "daybreak-blue-latest",
            "gpt-daybreak-blue-latest",
        ] {
            let rate = |at, input| {
                let p = price_for_request(model, at, input).unwrap();
                (p.input, p.cache_read, p.cache_write, p.output)
            };
            for at in [start - 1, end] {
                assert_eq!(rate(at, None), (5., 0.5, 6.25, 30.), "{model}");
                assert_eq!(rate(at, Some(272_001)), (10., 1., 12.5, 45.), "{model}");
            }
            for at in [start, end - 1] {
                assert_eq!(rate(at, Some(272_000)), (4., 0.4, 5., 20.), "{model}");
                assert_eq!(rate(at, Some(272_001)), (8., 0.8, 10., 30.), "{model}");
            }
        }
    }

    #[test]
    fn current_minimax_and_grok_rates_use_exact_model_ids() {
        let m4 = price_for("MiniMax-M4", ANY_TIME_MS).unwrap();
        assert_eq!(
            (m4.input, m4.cache_read, m4.cache_write, m4.output),
            (0.8, 0.05, 0., 3.1)
        );
        for model in ["grok-4.6", "grok-4.6-latest", "grok-4.7", "grok-4.7-latest"] {
            for size in [None, Some(200_000)] {
                let p = price_for_request(model, ANY_TIME_MS, size).unwrap();
                assert_eq!((p.input, p.cache_read, p.output), (2., 0.5, 6.), "{model}");
            }
            let p = price_for_request(model, ANY_TIME_MS, Some(200_001)).unwrap();
            assert_eq!((p.input, p.cache_read, p.output), (4., 1., 12.), "{model}");
        }
    }

    /// 峰谷之外的模型全天一价，用哪个时刻都一样；固定一个（2026-08-20 12:30
    /// UTC）省得每条断言各写各的。
    const ANY_TIME_MS: i64 = 1_787_229_000_000;

    #[test]
    fn table_is_sorted_and_nonempty_so_binary_search_is_valid() {
        assert!(PRICING_TABLE.len() > 50, "生成的价格表异常地小");
        assert!(
            PRICING_TABLE.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "价格表必须按模型名严格有序，否则 binary_search 会漏查",
        );
        assert!(PRICING_ALIASES.windows(2).all(|pair| pair[0].0 < pair[1].0));
        for &(alias, target) in PRICING_ALIASES {
            assert!(exact(alias, ANY_TIME_MS).is_none());
            assert!(exact(target, ANY_TIME_MS).is_some());
        }
    }

    #[test]
    fn dated_snapshot_falls_back_to_the_undated_alias() {
        let base = price_for("claude-haiku-4-5", ANY_TIME_MS).expect("priced");
        let dated = price_for("claude-haiku-4-5-20251001", ANY_TIME_MS).expect("priced");
        assert_eq!(base.input, dated.input);
        assert_eq!(base.output, dated.output);

        // 表里没有的未来快照，靠剥后缀命中别名。
        let future = price_for("claude-opus-4-8-20260401", ANY_TIME_MS).expect("priced");
        assert_eq!(
            future.input,
            price_for("claude-opus-4-8", ANY_TIME_MS).unwrap().input
        );
    }

    #[test]
    fn official_grok_aliases_resolve_to_their_own_model() {
        for (alias, model) in [
            (
                "grok-4.20-experimental-beta-0304",
                "grok-4.20-0309-reasoning",
            ),
            (
                "grok-4.20-beta-non-reasoning",
                "grok-4.20-0309-non-reasoning",
            ),
            (
                "grok-4.20-multi-agent-beta-latest",
                "grok-4.20-multi-agent-0309",
            ),
            ("grok-code-fast-1-0825", "grok-build-0.1"),
        ] {
            assert_eq!(resolve(alias, ANY_TIME_MS).unwrap().0, model);
        }
        assert!(price_for("grok-4.20-unknown", ANY_TIME_MS).is_none());
    }

    #[test]
    fn new_generation_never_borrows_an_older_models_price() {
        // 这是回归测试：前缀匹配曾让 gpt-5.6-sol 命中 gpt-5 的价格，低估 74%。
        let sol = price_for("gpt-5.6-sol", ANY_TIME_MS).expect("priced");
        let five = price_for("gpt-5", ANY_TIME_MS).expect("priced");
        assert_ne!(
            sol.input, five.input,
            "gpt-5.6-sol 必须用自己的价格，不能退回 gpt-5",
        );

        // 非日期后缀不得被剥掉去撞别的模型。
        assert!(strip_date_suffix("gpt-5.6-sol").is_none());
        assert!(strip_date_suffix("gpt-5-mini").is_none());
    }

    #[test]
    fn claude_fable_5_1_keeps_its_own_cache_read_rate() {
        // 官方定价：输入 $10、输出 $50 与 Fable 5 同价，但缓存命中是 $0.25，
        // 不是 Fable 5 的 $1.0。两代同价容易让人以为整行都能沿用，缓存命中
        // 占实际用量的大头，这一栏抄错成本就系统性高估四倍。
        let fable_5_1 = price_for("claude-fable-5-1", ANY_TIME_MS).expect("priced");
        assert_eq!(fable_5_1.input, 10.0);
        assert_eq!(fable_5_1.cache_read, 0.25);
        assert_eq!(fable_5_1.output, 50.0);
        let fable_5 = price_for("claude-fable-5", ANY_TIME_MS).expect("priced");
        assert_eq!(fable_5.cache_read, 1.0);
    }

    #[test]
    fn published_model_rates_and_kimi_code_aliases() {
        let flash = (0.3, 0.006, 0.3, 1.2);
        for (model, expected) in [
            ("claude-opus-5-6", (4.0, 0.2, 5.0, 20.0)),
            ("claude-sonnet-5-6", (2.0, 0.1, 2.5, 10.0)),
            ("gemini-helium", (1.5, 0.075, 0.0, 7.5)),
            ("MiniMax-M4-Highspeed", (1.6, 0.1, 0.0, 6.2)),
            ("kimi-k3.2-flash", flash),
            ("kimi-code/k3.2-flash", flash),
            ("k3.2-flash", flash),
        ] {
            let rate = price_for(model, ANY_TIME_MS).unwrap();
            assert_eq!(
                (rate.input, rate.cache_read, rate.cache_write, rate.output),
                expected,
                "{model}"
            );
        }
    }

    #[test]
    fn claude_fable_and_mythos_5_2_use_the_published_api_rates() {
        for model in ["claude-fable-5-2", "claude-mythos-5-2"] {
            let price = price_for(model, ANY_TIME_MS).expect("priced");
            assert_eq!(
                (
                    price.input,
                    price.cache_read,
                    price.cache_write,
                    price.output
                ),
                (8.0, 0.2, 10.0, 40.0),
                "{model}"
            );
        }
    }

    #[test]
    fn subscription_only_model_ids_stay_unpriced() {
        // 订阅 coding plan 的专属 ID 没有官方按 token 价目：不得借第三方
        // 转售价或同系模型的价格蒙混（Kimi Code 订阅等）。
        assert!(price_for("kimi-code/kimi-for-coding", ANY_TIME_MS).is_none());
        for model in ["glm-5.4[1m]", "gpt-5.3-codex-spark", "qwen4-max-preview"] {
            assert!(price_for(model, ANY_TIME_MS).is_none(), "{model}");
        }
        // 有 -preview 后缀的官方价也不补给稳定版名字。
        assert!(price_for("gemini-3.1-pro", ANY_TIME_MS).is_none());
    }

    #[test]
    fn retired_gpt_5_2_codex_keeps_official_rates() {
        // OpenAI 官方模型页（2026-09-23 核对）：虽已停用，仍列出输入 $1.75、
        // 缓存读 $0.175、输出 $14/M；旧会话日志按此计价。
        let price = price_for("gpt-5.2-codex", ANY_TIME_MS).expect("gpt-5.2-codex priced");
        assert_eq!(price.input, 1.75);
        assert_eq!(price.cache_read, 0.175);
        assert_eq!(price.output, 14.0);
    }

    #[test]
    fn glm_priced_from_official_rates_including_case_alias() {
        for model in ["glm-5.4", "GLM-5.4"] {
            let p = price_for(model, ANY_TIME_MS).expect("GLM-5.4 priced");
            assert_eq!(
                (p.input, p.cache_read, p.cache_write, p.output),
                (1.4, 0.26, 0., 4.4)
            );
        }
        // z.ai 官方定价页（2026-07-20 核对）：glm-5.2 输入 $1.4、缓存 $0.26、
        // 输出 $4.4；glm-5-turbo 输入 $1.2、缓存 $0.24、输出 $4.0。
        let direct = price_for("glm-5.2", ANY_TIME_MS).expect("glm-5.2 priced");
        assert_eq!(direct.input, 1.4);
        assert_eq!(direct.cache_read, 0.26);
        assert_eq!(direct.output, 4.4);
        let turbo = price_for("glm-5-turbo", ANY_TIME_MS).expect("glm-5-turbo priced");
        assert_eq!(turbo.input, 1.2);
        assert_eq!(turbo.output, 4.0);
        // ZCode coding-plan 记的大写 GLM-5.2 是同一模型的大小写变体，同价。
        let aliased = price_for("GLM-5.2", ANY_TIME_MS).expect("alias priced");
        assert_eq!(aliased.input, direct.input);
        assert_eq!(aliased.output, direct.output);

        // glm-5.3 官方定价与 5.2 相同（2026-08-20 核对）；claude/pi 适配器记
        // 小写裸名，ZCode 记大写，两种写法都要计价。
        let five_three = price_for("glm-5.3", ANY_TIME_MS).expect("glm-5.3 priced");
        assert_eq!(five_three.input, 1.4);
        assert_eq!(five_three.cache_read, 0.26);
        assert_eq!(five_three.output, 4.4);
        let five_three_upper = price_for("GLM-5.3", ANY_TIME_MS).expect("alias priced");
        assert_eq!(five_three_upper.input, five_three.input);
        assert_eq!(five_three_upper.output, five_three.output);

        // glm-5.3-flash 官方标准价（2026-08-31 核对）：输入 $0.15、缓存 $0.03、
        // 输出 $0.50。限时五折是折扣不是标价，不进表。ZCode 记的大写
        // GLM-5.3-Flash 是同一模型的大小写变体。
        let flash = price_for("glm-5.3-flash", ANY_TIME_MS).expect("glm-5.3-flash priced");
        assert_eq!(flash.input, 0.15);
        assert_eq!(flash.cache_read, 0.03);
        assert_eq!(flash.output, 0.5);
        let flash_upper = price_for("GLM-5.3-Flash", ANY_TIME_MS).expect("alias priced");
        assert_eq!(flash_upper.input, flash.input);
        assert_eq!(flash_upper.output, flash.output);

        for model in ["glm-5.3-flashx-legal", "GLM-5.3-FlashX-Legal"] {
            let legal = price_for(model, ANY_TIME_MS).expect("GLM Legal priced");
            assert_eq!(
                (
                    legal.input,
                    legal.cache_read,
                    legal.cache_write,
                    legal.output
                ),
                (0.37, 0.075, 0.0, 1.25),
                "{model}"
            );
        }
    }

    #[test]
    fn kimi_k3_priced_from_official_rates_including_subscription_alias() {
        // Moonshot 官方定价页（2026-07-18 核对）：K3 输入 $3、
        // 缓存 $0.3、输出 $15。
        let direct = price_for("kimi-k3", ANY_TIME_MS).expect("kimi-k3 priced");
        assert_eq!(direct.input, 3.0);
        assert_eq!(direct.cache_read, 0.3);
        assert_eq!(direct.output, 15.0);
        // 窄例外：Kimi Code 订阅的 kimi-code/k3 就是 K3 本身，按同一官方价估算。
        // 256K 上下文版与 Hermes 记的裸名 k3 同为 K3（官方文档佐证，见别名表）。
        let aliased = price_for("kimi-code/k3", ANY_TIME_MS).expect("alias priced");
        assert_eq!(aliased.input, direct.input);
        assert_eq!(aliased.output, direct.output);
        for model in ["kimi-code/k3-256k", "k3-256k"] {
            let capped = price_for(model, ANY_TIME_MS).expect("alias priced");
            assert_eq!(capped.input, direct.input);
            assert_eq!(capped.output, direct.output);
        }
        let bare = price_for("k3", ANY_TIME_MS).expect("alias priced");
        assert_eq!(bare.input, direct.input);
        assert_eq!(bare.output, direct.output);
        // 其他订阅 ID 仍不得蒙混（见上一条测试）。
        assert!(price_for("kimi-code/k4", ANY_TIME_MS).is_none());
        assert!(price_for("kimi-code/kimi-for-coding", ANY_TIME_MS).is_none());

        // kimi-for-coding 官方模型表 2026-10-25 起映射 K2.8 Preview，而
        // K2.8 Preview 没有逐 token 官方价目——旧的 K2.7 Code 佐证
        // （2026-08-31 核对）已过期，别名删除，宁可 unpriced 也不猜价。
        // 高速变体官方仍映射 K2.7 Code Highspeed（$1.9/$0.38/$8.0，标准版两倍）。
        assert!(price_for("kimi-for-coding", ANY_TIME_MS).is_none());
        let highspeed = price_for("kimi-for-coding-highspeed", ANY_TIME_MS)
            .expect("kimi-for-coding-highspeed priced");
        let k27hs = price_for("kimi-k2.7-code-highspeed", ANY_TIME_MS)
            .expect("kimi-k2.7-code-highspeed priced");
        assert_eq!(
            (highspeed.input, highspeed.cache_read, highspeed.output),
            (1.9, 0.38, 8.0)
        );
        assert_eq!(
            (highspeed.input, highspeed.output),
            (k27hs.input, k27hs.output)
        );

        // K3.1 Pro（2026-10-23 发布）：kimi.ai 官方定价页输入 $2、缓存 $0.20、
        // 缓存写入 $2（5m 档）、输出 $10；高速档 $4/$0.20/$4/$20，与 models.dev
        // 一致。Kimi Code 记的 kimi-code/k3.1-pro 与 Hermes 裸名按同一官方价估算。
        let k31 = price_for("kimi-k3.1-pro", ANY_TIME_MS).expect("kimi-k3.1-pro priced");
        assert_eq!(
            (k31.input, k31.cache_read, k31.cache_write, k31.output),
            (2.0, 0.2, 2.0, 10.0)
        );
        let k31hs = price_for("kimi-k3.1-pro-highspeed", ANY_TIME_MS)
            .expect("kimi-k3.1-pro-highspeed priced");
        assert_eq!(k31hs.input, 4.0);
        assert_eq!(k31hs.output, 20.0);
        assert_eq!(
            price_for("kimi-code/k3.1-pro", ANY_TIME_MS)
                .expect("alias priced")
                .input,
            k31.input
        );
        assert_eq!(
            price_for("k3.1-pro", ANY_TIME_MS)
                .expect("alias priced")
                .output,
            k31.output
        );
        // K2.8 Preview 没有 API 价目：订阅 ID 不得蒙混。
        assert!(price_for("kimi-code/k2.8-preview", ANY_TIME_MS).is_none());
    }

    #[test]
    fn grok_45_build_priced_from_official_api_rates() {
        // Grok Build 订阅记的 grok-4.5-build 按 grok-4.5 官方 API 价估算：
        // docs.x.ai 模型页 grok-4.5 的官方别名含 grok-build-latest（Build
        // 产品线 = grok-4.5；in $2 / cache $0.30 / out $6，2026-08-19 与
        // LiteLLM 交叉一致）。直连 xAI API 的裸名也照表计价。
        let aliased = price_for("grok-4.5-build", ANY_TIME_MS).expect("alias priced");
        assert_eq!(aliased.input, 2.0);
        assert_eq!(aliased.cache_read, 0.3);
        assert_eq!(aliased.output, 6.0);
        let direct = price_for("grok-4.5", ANY_TIME_MS).expect("api name priced");
        assert_eq!(direct.input, aliased.input);
        assert_eq!(direct.output, aliased.output);
        // 未佐证的其他订阅变体不得蒙混：前缀匹配是事故，不重演。
        assert!(price_for("grok-4.6-build", ANY_TIME_MS).is_none());
    }

    #[test]
    fn first_party_api_models_are_priced_by_bare_name() {
        // OpenCode / Antigravity 等直连官方 API 的用量按第一方价目计价
        // （LiteLLM 键的 provider 前缀在生成时已剥掉）。
        assert!(price_for("kimi-k2.5", ANY_TIME_MS).is_some());
        assert!(price_for("glm-4.6", ANY_TIME_MS).is_some());
        assert!(price_for("gemini-3-flash-preview", ANY_TIME_MS).is_some());
        assert!(price_for("gemini-2.5-pro", ANY_TIME_MS).is_some());
        let neon = price_for("gemini-4-neon", ANY_TIME_MS).expect("Gemini 4 Neon priced");
        assert_eq!(
            (neon.input, neon.cache_read, neon.cache_write, neon.output),
            (3.0, 0.15, 0.0, 15.0)
        );
        let opus = price_for("claude-opus-5-5", ANY_TIME_MS).expect("Opus 5.5 priced");
        assert_eq!(
            (opus.input, opus.cache_read, opus.cache_write, opus.output),
            (4.0, 0.2, 5.0, 20.0)
        );
        let sol = price_for("gpt-6-sol", ANY_TIME_MS).expect("GPT-6 Sol priced");
        assert_eq!(
            (sol.input, sol.cache_read, sol.cache_write, sol.output),
            (2.0, 0.2, 2.5, 10.0)
        );
        let luna = price_for("gpt-6-luna", ANY_TIME_MS).expect("GPT-6 Luna priced");
        assert_eq!(
            (luna.input, luna.cache_read, luna.cache_write, luna.output),
            (0.1, 0.01, 0.125, 0.5)
        );
        let grok_47 = price_for("grok-4.7", ANY_TIME_MS).expect("Grok 4.7 priced");
        assert_eq!(
            (grok_47.input, grok_47.cache_read, grok_47.output),
            (2.0, 0.5, 6.0)
        );
        // xAI 两个易混淆的裸名都要在表：4.6 的缓存价与 4.5 不同，
        // grok-build-0.1 是独立定价的代码快模型（别名 grok-code-fast 族）。
        // 钉在测试里：LiteLLM 若将来掉条目，重新生成会静默失价。
        let forty_six = price_for("grok-4.6", ANY_TIME_MS).expect("grok-4.6 priced");
        assert_eq!(forty_six.cache_read, 0.5);
        let build_code = price_for("grok-build-0.1", ANY_TIME_MS).expect("grok-build-0.1 priced");
        assert_eq!(build_code.input, 1.0);
        assert_eq!(build_code.output, 2.0);
    }

    #[test]
    fn deepseek_switches_between_peak_and_off_peak_rates() {
        // DeepSeek 官方定价页（2026-08-20 核对）：峰段 01:00–04:00 与
        // 06:00–10:00 UTC 是标准价，其余时段 5 折。表内存峰段价。
        let peak = price_for("deepseek-v4-pro", 1_787_193_000_000).expect("peak priced");
        assert_eq!(peak.input, 1.32);
        assert_eq!(peak.cache_read, 0.044);
        assert_eq!(peak.output, 3.96);
        let off_peak = price_for("deepseek-v4-pro", 1_787_229_000_000).expect("off-peak priced");
        assert_eq!(off_peak.input, 0.66);
        assert_eq!(off_peak.cache_read, 0.022);
        assert_eq!(off_peak.output, 1.98);

        // 边界左闭右开：09:30 还在峰段，10:30 已经出峰段。
        assert_eq!(
            price_for("deepseek-v4-pro", 1_787_218_200_000)
                .unwrap()
                .input,
            1.32,
        );
        assert_eq!(
            price_for("deepseek-v4-pro", 1_787_221_800_000)
                .unwrap()
                .input,
            0.66,
        );

        // 分时只对 DeepSeek 生效，别的模型全天一价。
        let glm_peak = price_for("glm-5.3", 1_787_193_000_000).expect("priced");
        let glm_off = price_for("glm-5.3", 1_787_229_000_000).expect("priced");
        assert_eq!(glm_peak.input, glm_off.input);
    }

    #[test]
    fn retired_deepseek_flash_names_switch_to_flash_rates_at_the_cutover() {
        // 2026-09-09 02:00 UTC（周三峰段）：V4-Flash 尚未下线，按旧峰段价。
        let before = price_for("deepseek-v4-flash", 1_788_919_200_000).unwrap();
        assert_eq!(
            (before.input, before.cache_read, before.output),
            (0.44, 0.014, 1.32)
        );
        // 2026-09-11 02:00 UTC（周五峰段）：旧名按 V4.1-Flash 价计费。
        let after = price_for("deepseek-v4-flash", 1_789_092_000_000).unwrap();
        assert_eq!(
            (after.input, after.cache_read, after.output),
            (0.3, 0.006, 1.2)
        );
        let vision = price_for("deepseek-v4-flash-vision-exp", 1_789_092_000_000).unwrap();
        assert_eq!(vision.input, 0.3);
        let vision_before = price_for("deepseek-v4-flash-vision-exp", 1_788_919_200_000).unwrap();
        assert_eq!(vision_before.input, 0.44);
        // 官方版本名与模型 ID 同价，且同样跟着下线路由走。
        let dated = price_for("deepseek-v4-flash-0731", 1_789_092_000_000).unwrap();
        assert_eq!(dated.input, 0.3);
        assert_eq!(
            price_for("deepseek-v4-pro-0813", 1_789_092_000_000)
                .unwrap()
                .input,
            1.32
        );
        assert_eq!(
            price_for("deepseek-v4.1-flash", 1_789_092_000_000)
                .unwrap()
                .input,
            0.3
        );
        // deepseek-v4-pro 官方继续按原价服务，不跟着路由。
        assert_eq!(
            price_for("deepseek-v4-pro", 1_789_092_000_000)
                .unwrap()
                .input,
            1.32
        );
    }

    #[test]
    fn deepseek_flash_snapshots_use_the_same_peak_and_off_peak_rates() {
        for model in [
            "deepseek-v4.1-flash-1017",
            "DeepSeek-V4.1-Flash-1017",
            "DeepSeek-V4.1-Flash-1214",
        ] {
            for (at_ms, expected) in [
                (1_794_445_200_000, (0.3, 0.006, 1.2)),  // Thu 01:00 UTC
                (1_794_456_000_000, (0.15, 0.003, 0.6)), // Thu 04:00 UTC
            ] {
                let price = price_for(model, at_ms).expect("priced");
                assert_eq!((price.input, price.cache_read, price.output), expected);
            }
        }
    }

    #[test]
    fn deepseek_chinese_public_holidays_are_off_peak() {
        // 2026-10-05 02:00 UTC = 北京周一 10:00，钟点在峰段，但处于国庆假期。
        assert_eq!(
            price_for("deepseek-flash", 1_791_165_600_000)
                .unwrap()
                .input,
            0.15
        );
        // 2026-09-25 02:00 UTC = 北京周五 10:00，中秋假期首日。
        assert_eq!(
            price_for("deepseek-v4-pro", 1_790_301_600_000)
                .unwrap()
                .input,
            0.66
        );
        // 2026-10-08 02:00 UTC = 北京周四 10:00，假期结束，回到峰段。
        assert_eq!(
            price_for("deepseek-flash", 1_791_424_800_000)
                .unwrap()
                .input,
            0.3
        );
    }

    #[test]
    fn deepseek_weekend_is_off_peak_on_the_beijing_calendar() {
        // 2026-08-23 07:00 UTC = 北京周日 15:00：钟点落在 06:00–10:00 UTC 这个
        // 峰段窗口里，但周末全天谷段，所以要出 5 折价。只看钟点的实现在这里
        // 会给出 1.32，正好高一倍。
        let sunday = price_for("deepseek-v4-pro", 1_787_468_400_000).expect("priced");
        assert_eq!(sunday.input, 0.66);
        assert_eq!(sunday.output, 1.98);

        // 2026-08-24 02:00 UTC = 北京周一 10:00：周末规则不能漏到周一头上，
        // 这一刻在 01:00–04:00 窗口里，仍是峰段价。
        assert_eq!(
            price_for("deepseek-v4-pro", 1_787_536_800_000)
                .unwrap()
                .input,
            1.32,
        );

        // 生效时刻之前不改写历史：2026-08-22 01:30 UTC = 北京周六 09:30，
        // 也在窗口里，但那时这条规则还没生效，按当时的口径仍是峰段价。
        assert_eq!(
            price_for("deepseek-v4-pro", 1_787_362_200_000)
                .unwrap()
                .input,
            1.32,
        );
    }

    #[test]
    fn beijing_weekend_boundaries_are_counted_on_the_shifted_clock() {
        // 两种读法唯一分歧的那 16 小时，一头一个：
        // 2026-08-28 16:00 UTC 是 UTC 的周五，北京已是周六 00:00 → 周末。
        assert!(in_beijing_weekend(1_787_932_800_000));
        // 早一分钟还是北京的周五。
        assert!(!in_beijing_weekend(1_787_932_740_000));
        // 2026-08-30 16:00 UTC 是 UTC 的周日，北京已是周一 00:00 → 不是周末。
        assert!(!in_beijing_weekend(1_788_105_600_000));
        // 早一分钟还是北京的周日。
        assert!(in_beijing_weekend(1_788_105_540_000));
    }

    #[test]
    fn qwen_and_codex_auto_review_are_priced_from_official_sources() {
        for (model, rates) in [
            ("qwen3.8-max", (2.0, 0.25, 2.5, 6.0)),
            ("qwen4-max", (1.5, 0.075, 1.875, 4.5)),
        ] {
            let qwen = price_for(model, ANY_TIME_MS).expect("Qwen priced");
            assert_eq!(
                (qwen.input, qwen.cache_read, qwen.cache_write, qwen.output),
                rates,
                "{model}"
            );
        }

        // codex-auto-review 按 OpenAI 官方声明的 GPT-5.4 计价，不是自成一档。
        let review = price_for("codex-auto-review", ANY_TIME_MS).expect("alias priced");
        let gpt = price_for("gpt-5.4", ANY_TIME_MS).expect("gpt-5.4 priced");
        assert_eq!(review.input, gpt.input);
        assert_eq!(review.cache_read, gpt.cache_read);
        assert_eq!(review.output, gpt.output);
    }

    #[test]
    fn hy4_launch_discount_ends_at_the_published_beijing_time() {
        for (model, cutoff, promotion, standard) in [
            (
                "hy4",
                1_798_732_800_000,
                (0.417, 0.021, 0.0, 1.2505),
                (0.834, 0.042, 0.0, 2.501),
            ),
            (
                "hy4-flash",
                1_796_011_200_000,
                (0.035, 0.0015, 0.0, 0.1405),
                (0.07, 0.003, 0.0, 0.281),
            ),
        ] {
            for (timestamp, expected) in [(cutoff - 1, promotion), (cutoff, standard)] {
                let price = price_for(model, timestamp).expect("Hy4 model priced");
                assert_eq!(
                    (
                        price.input,
                        price.cache_read,
                        price.cache_write,
                        price.output
                    ),
                    expected,
                    "{model} at {timestamp}"
                );
            }
        }
    }

    #[test]
    fn unknown_model_is_unpriced() {
        assert!(price_for("unknown", ANY_TIME_MS).is_none());
        assert!(price_for("", ANY_TIME_MS).is_none());
        // Lyria 按图片收费，LiteLLM 的 token 价是 0 占位，不得显示成免费。
        assert!(price_for("lyria-3.5", ANY_TIME_MS).is_none());
        assert!(price_for("lyria-3-pro-preview", ANY_TIME_MS).is_none());
        // 未知模型带日期后缀也不能靠剥后缀蒙混过关。
        assert!(price_for("totally-made-up-20260101", ANY_TIME_MS).is_none());
    }

    #[test]
    fn gpt_5_5_cyber_priced_once_official_rates_were_published() {
        // OpenAI 官方定价页（2026-10-25 核对）：Cyber 系输入 $12.5、缓存命中
        // $1.25、输出 $75，与 LiteLLM 一致——UNVERIFIED_PRICING 解禁。
        // gpt-5.6-cyber 同价但官方另有缓存写入价（5m 档 $15.625）。
        let cyber = price_for("gpt-5.5-cyber", ANY_TIME_MS).expect("cyber priced");
        assert_eq!(
            (
                cyber.input,
                cyber.cache_read,
                cyber.cache_write,
                cyber.output
            ),
            (12.5, 1.25, 0.0, 75.0)
        );
        assert_eq!(
            price_for("gpt-5.5-cyber-preview", ANY_TIME_MS)
                .expect("preview priced")
                .output,
            75.0
        );
        let newer = price_for("gpt-5.6-cyber", ANY_TIME_MS).expect("5.6 cyber priced");
        assert_eq!(
            (newer.input, newer.cache_write, newer.output),
            (12.5, 15.625, 75.0)
        );
    }

    #[test]
    fn generations_outside_the_parse_horizon_are_pruned() {
        // 表只保 182 天解析视界内还会出现在受支持 agent 日志里的代际
        // （docs/ARCHITECTURE.md；生成规则见 scripts/update-pricing.mjs 的
        // ACTIVE_FAMILIES）：更老的整代在生成期裁掉，按 unpriced 报告，
        // 不为 museum 保价。这里钉住各家的裁剪边界。
        for model in [
            "gpt-3.5-turbo",
            "gpt-4o",
            "o3",
            "gpt-5.1-codex-max",
            "glm-4.5",
            "moonshot-v1-8k",
            "MiniMax-M2",
            "ft:gpt-4o-2024-08-06",
        ] {
            assert!(price_for(model, ANY_TIME_MS).is_none(), "{model} 应已裁剪");
        }
        // 裁剪边界上的幸存代际不得误伤：gpt-5 本代被 5.5 接替只早窗口
        // 起点 3 天，Codex 的默认模型横跨窗口起点。
        assert!(price_for("gpt-5", ANY_TIME_MS).is_some());
    }

    #[test]
    fn gemini_prices_follow_event_time_at_the_cutovers() {
        for (model, cutover, before, after) in [
            (
                "gemini-4-argon",
                1_796_083_200_000,
                (2.0, 0.1, 10.0),
                (4.0, 0.2, 20.0),
            ),
            (
                "gemini-4-carbon",
                1_796_083_200_000,
                (2.0, 0.1, 10.0),
                (4.0, 0.2, 20.0),
            ),
            (
                "gemini-3.8-flash",
                1_798_761_600_000,
                (0.75, 0.075, 3.75),
                (1.5, 0.15, 7.5),
            ),
            (
                "gemini-2.5-pro",
                1_796_083_200_000,
                (1.25, 0.125, 10.0),
                (0.75, 0.075, 3.75),
            ),
            (
                "gemini-2.5-pro",
                1_798_761_600_000,
                (0.75, 0.075, 3.75),
                (1.5, 0.15, 7.5),
            ),
        ] {
            for (at_ms, expected) in [(cutover - 1, before), (cutover, after)] {
                let price = price_for(model, at_ms).expect("priced");
                assert_eq!(
                    (price.input, price.cache_read, price.output),
                    expected,
                    "{model}"
                );
            }
        }

        // The 2.5 Flash endpoint switches to 3.5 Flash-Lite at the same rate.
        assert_eq!(
            resolve("gemini-2.5-flash", 1_796_083_200_000).unwrap().0,
            "gemini-3.5-flash-lite"
        );
    }

    #[test]
    fn case_variants_and_prefixed_kimi_highspeed_resolve_without_prefix_guessing() {
        let flashx = price_for("GLM-5.3-FlashX", ANY_TIME_MS).expect("GLM-5.3-FlashX priced");
        let flashx_lower = price_for("glm-5.3-flashx", ANY_TIME_MS).unwrap();
        assert_eq!(
            (flashx.input, flashx.output),
            (flashx_lower.input, flashx_lower.output)
        );

        let minimax =
            price_for("minimax-m3.1-flash", ANY_TIME_MS).expect("lowercase minimax priced");
        let minimax_official = price_for("MiniMax-M3.1-Flash", ANY_TIME_MS).unwrap();
        assert_eq!(
            (minimax.input, minimax.output),
            (minimax_official.input, minimax_official.output)
        );

        let kimi_hs = price_for("kimi-code/kimi-for-coding-highspeed", ANY_TIME_MS)
            .expect("prefixed kimi-for-coding-highspeed priced");
        let kimi_k27_hs = price_for("kimi-k2.7-code-highspeed", ANY_TIME_MS).unwrap();
        assert_eq!(
            (kimi_hs.input, kimi_hs.output),
            (kimi_k27_hs.input, kimi_k27_hs.output)
        );

        assert_eq!(canonical_model_spelling("GLM-5.3"), Some("glm-5.3"));
        assert_eq!(
            canonical_model_spelling("GLM-5.3-FlashX"),
            Some("glm-5.3-flashx")
        );
        assert_eq!(
            canonical_model_spelling("minimax-m3.1-flash"),
            Some("MiniMax-M3.1-Flash")
        );
        assert_eq!(canonical_model_spelling("kimi-code/k3-256k"), None);
        assert!(price_for("GLM-5.3-UnknownSuffix", ANY_TIME_MS).is_none());
    }
}
