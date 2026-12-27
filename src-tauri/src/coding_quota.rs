//! GLM（ZCode）与 Kimi 的官方 coding-plan 配额拉取。
//!
//! 与 codex（`app_server`）、claude（`claude_oauth`）同型：用量走本地日志
//! adapter，配额则是一次**实时 GET** 官方接口。凭据从本机既有工具的配置里
//! 读取，只在本函数内存里用于一次请求——不入库、不写日志、不发往 Metrik
//! 之外任何地方；错误信息里绝不带 Authorization 头（token）。
//!
//! 隐私/诚实约束：拿不到凭据或接口失败时返回 Err，上层据此**不写任何配额行**
//! （卡片如实显示"配额不可用"），绝不用本地 token 用量估算冒充官方配额。
//!
//! 设计取舍：只接**主动暴露明文凭据**的来源（环境变量、OpenCode `auth.json`、
//! Kimi Code 的明文 OAuth 文件）。原生 zcode 桌面端把 OAuth token 加密存
//! `~/.zcode/v2/credentials.json`（`enc:v1` 设备绑定，且不开本地端口），已在
//! 真机确认第三方读不到——不去逆向解密它（脆弱、分平台、侵入其内部）。故
//! zcode 的 OAuth-only 用户会如实显示"配额不可用"。
//!
//! Kimi：**已按真机账号抓包核对**（2026-07）。Kimi Code 走 OAuth，`config.toml`
//! 的 `api_key` 恒为空串，凭据是 `credentials/kimi-code.json` 里的明文
//! access_token，配额接口认它。该令牌**只活 15 分钟**且由 Kimi Code 自行续期；
//! Metrik 只读不刷新，所以令牌过期时拉取失败 → 上层保留上次的配额行、按陈旧
//! 标注（`official_live` 超过 7 分钟即标 `~`），不会伪装成新数据。
//! 环境变量名仍未确认，故不从环境变量取 Kimi key。
//!
//! GLM：**已按真机账号抓包核实**（2026-07，bigmodel 端点）。响应形状与参考
//! 实现一致（`data.limits[]`，两条 `TOKENS_LIMIT` 按 nextResetTime 升序 =
//! 5h/每周，`percentage` 为已用%）；注意该接口把业务错误放在 HTTP 200 的
//! body 里（`code` 非 200，认证失败是 1000），必须识别，否则错 key 会被
//! 误报成"缺少可用窗口"。凭据是候选列表逐把尝试：环境变量里的开放平台 key
//! 与 coding-plan key 同形（32hex.16位）但互不通用，离线分不出。
//!
//! Qoder：**未经真机核验**（2026-07 接入）。Qoder/QoderWork 本地不落 token
//! 用量（QoderWork 的 agents.db 里 inputTokens 恒 0，新版已删字段；桌面端凭据
//! 是 Electron safeStorage 加密的 auth.dat，同 zcode 原则不去解密），只有官网
//! dashboard 的 Credits 接口可用，cookie 鉴权。形状与请求头（含 `Bx-V` 风控头）
//! 取自两个开源参考实现（token-monitor `qoderLimits.js`、CodexBar
//! `QoderUsageFetcher.swift`）的一致行为。cookie 只认环境变量
//! `QODER_COOKIE`/`METRIK_QODER_COOKIE`（浏览器 dashboard 抓取后由用户主动
//! 提供），`QODER_SITE=cn|global` 指定站点，缺省时国内站优先逐个尝试。
//!
//! Kimi Work（kimi-desktop 桌面 Agent）：**已按真机核验**（2026-07，国内账号）。
//! 桌面端把 kimi.com 的 Web 凭据明文存在 userData 目录——Windows 是
//! `%APPDATA%/kimi-desktop/bridge-store/token-store.json`，daimon 的
//! `config.json` 里也镜像了一份。配额走 connect-RPC：POST
//! `www.kimi.com/apiv2/kimi.gateway.membership.v2.MembershipService/GetSubscriptionStats`，
//! 空 JSON body + Bearer 即通（实测 x-msh-* 头不是必需的）。响应里
//! `ratelimitCode5h/7d` 是滚动限流窗，`subscriptionBalance`（FEATURE_OMNI +
//! SUBSCRIPTION）是订阅周期额度池；礼品余额与加速钱包键语义不同，先不展示。
//! 令牌由 Kimi Work 自行续期，Metrik 每次拉取都重读文件，过期照实报错。
//!
//! OpenCode Go（挂在 opencode 卡片）：**已按真机核验**（2026-09 接入，09-19
//! 维护者真实账户读数确认准确）。响应形状
//! 取自参考实现 dsh-opencode-go-quota（同 Qoder 先例）：`usage` 下的
//! rolling/weekly/monthly 三个滚动窗口，`percent` 是**已用**百分比（参考实现的
//! UI 显示"已用 X%"），入库前换算成剩余再 clamp；`resetsAt` 是 RFC3339。
//! 凭据按优先级取一把：`OPENCODE_GO_API_KEY` 环境变量 → OpenCode `auth.json`
//! 里 `opencode-go` provider 的明文 key → pi `auth.json` 的同名 provider
//! （Go 套餐常挂在 pi 下用，pi 只是 harness，两边 auth.json 同形状同名）。
//!
//! DeepSeek：**官方文档接口**（`GET api.deepseek.com/user/balance`，Bearer）。
//! 返回的是账户余额——金额字符串、按币种分条——不是百分比窗口：`total_balance`
//! 的数值直接存进 `remaining_percent`（与前端约好的契约，前端按 window_key 特判
//! 渲染成金额），不 clamp（余额可以超过 100）；window_key 携带币种
//! （`balance_cny`/`balance_usd`），余额没有重置概念，`resets_at_ms` 恒为 None。
//! 应用设置保存的 Key 指定查询账户。自动模式依次尝试环境变量 `DEEPSEEK_API_KEY`、OpenCode
//! `auth.json` 的 `deepseek` provider → pi `auth.json` 的 `deepseek` provider。

use crate::domain::QuotaSample;
use crate::i18n::tr;
use anyhow::{anyhow, bail, Context, Result};
use chrono::TimeZone;
use serde::Deserialize;
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

// GLM coding-plan 配额端点：国内 bigmodel 与国际 z.ai 两套，按 key 来源择一。
const GLM_BIGMODEL_URL: &str = "https://open.bigmodel.cn/api/monitor/usage/quota/limit";
const GLM_ZAI_URL: &str = "https://api.z.ai/api/monitor/usage/quota/limit";
// Kimi coding-plan 用量端点。认 Kimi Code 的 OAuth access_token（实测响应里
// `authentication.method` 回 METHOD_ACCESS_TOKEN），也认控制台 key；开放平台
// key 不是这套。
const KIMI_USAGE_URL: &str = "https://api.kimi.com/coding/v1/usages";
// Kimi Work 订阅配额端点（connect-RPC）：空 JSON body + Bearer 即通，实测
// x-msh-* 头非必需（2026-07 真机核验）。5h/7d 滚动窗与订阅周期额度池都在
// GetSubscriptionStats 的响应里。
const KIMIWORK_STATS_URL: &str =
    "https://www.kimi.com/apiv2/kimi.gateway.membership.v2.MembershipService/GetSubscriptionStats";
// OpenCode Go 套餐用量端点。形状取自参考实现 dsh-opencode-go-quota，2026-09-19 真机核验读数准确。
const OPENCODE_GO_USAGE_URL: &str = "https://opencode.ai/zen/go/v1/usage";
// DeepSeek 官方余额端点（官方文档接口）。
const DEEPSEEK_BALANCE_URL: &str = "https://api.deepseek.com/user/balance";

// ── 拉取入口（供 engine 层带缓存调用） ─────────────────────────

/// 进程级按超时桶复用 `ureq::Agent`（共享 TLS 根证书加载与解析器配置），
/// 但关闭跨请求空闲连接池（`max_idle_connections(0)`）：配额刷新间隔为分钟级，
/// 远超常见服务端 keep-alive 超时，而 `ureq 2.x` 对 `POST` 请求在已断连的复用套接字上
/// 不会自动重试（如 `fetch_kimiwork_quota` 等只读 RPC）。
fn http_agent(timeout: Duration) -> ureq::Agent {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    let build = || {
        ureq::AgentBuilder::new()
            .timeout(timeout)
            .max_idle_connections(0)
            .build()
    };
    static AGENTS: OnceLock<Mutex<HashMap<Duration, ureq::Agent>>> = OnceLock::new();
    let pool = AGENTS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = pool.lock() {
        return guard.entry(timeout).or_insert_with(build).clone();
    }
    build()
}

/// 多个来源都可能有 GLM key，且离线无法判断哪把是 coding-plan 的——真机上就
/// 发生过：环境变量 `GLM_API_KEY` 是开放平台 key（配额接口不认），真正的
/// coding-plan key 在 zcode 的 provider 配置里。所以逐把尝试，先成功者胜；
/// 全部失败时报最后一个错误，不再让一把错 key 一票否决。
pub fn fetch_zcode_quota(timeout: Duration) -> Result<Vec<QuotaSample>> {
    let candidates = resolve_glm_credentials();
    if candidates.is_empty() {
        bail!(tr!(
            "未找到 GLM/ZCode 的 API key（zcode 配置、环境变量、OpenCode auth.json 或 pi auth.json）",
            "No GLM/ZCode API key found (zcode config, environment variable, OpenCode auth.json or pi auth.json)"
        ));
    }
    let agent = http_agent(timeout);
    let mut last_error = None;
    for cred in candidates {
        match fetch_glm_once(&agent, &cred, "zcode") {
            Ok(samples) => return Ok(samples),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.expect("candidates 非空则必有错误"))
}

fn fetch_glm_once(
    agent: &ureq::Agent,
    cred: &GlmCredential,
    adapter_id: &'static str,
) -> Result<Vec<QuotaSample>> {
    let url = match cred.region {
        GlmRegion::Bigmodel => GLM_BIGMODEL_URL,
        GlmRegion::Zai => GLM_ZAI_URL,
    };
    let result = agent
        .get(url)
        // GLM 是裸 token，不带 Bearer 前缀（真机验证 Bearer 也认，保持裸即可）。
        .set("Authorization", &cred.token)
        .set("Accept", "application/json")
        .call();
    let json = response_json("GLM", Subject::Quota, result)?;
    // 该接口把业务错误放在 HTTP 200 的 body 里（认证失败是 code 1000）。
    // 不识别它就会误报成"缺少可用窗口"，把认证问题伪装成解析问题。
    if let Some(error) = glm_business_error(&json) {
        bail!(error);
    }
    require_samples(
        parse_glm_quota(&json, adapter_id),
        &tr!(
            "GLM 配额响应缺少可用窗口",
            "The GLM quota response has no usable windows"
        ),
    )
}

/// 成功时 `code` 是 200；其它值是业务错误（真机实测：错 key → HTTP 200 +
/// `{"code":1000,"msg":"身份验证失败。"}`）。没有 code 字段就不拦。
fn glm_business_error(json: &Value) -> Option<String> {
    let code = json.get("code").and_then(Value::as_i64)?;
    if code == 200 {
        return None;
    }
    let msg = json
        .get("msg")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| tr!("未知错误", "unknown error"));
    Some(tr!(
        "GLM 配额接口返回业务错误（code {code}）：{msg}",
        "The GLM quota endpoint returned a business error (code {code}): {msg}"
    ))
}

// Qoder 官网 Credits 接口（cookie 鉴权的 dashboard 内部接口，非公开 API）。
const QODER_ORIGIN_GLOBAL: &str = "https://qoder.com";
const QODER_ORIGIN_CN: &str = "https://qoder.com.cn";

pub fn fetch_qoder_quota(timeout: Duration) -> Result<Vec<QuotaSample>> {
    let cookie = resolve_qoder_cookie().with_context(|| {
        tr!(
            "未找到 Qoder 的 Cookie（设置 QODER_COOKIE 环境变量后可用）",
            "No Qoder cookie found (available after setting the QODER_COOKIE environment variable)"
        )
    })?;
    let agent = http_agent(timeout);
    let mut last_error = None;
    for origin in qoder_origin_candidates() {
        match fetch_qoder_once(&agent, origin, &cookie) {
            Ok(samples) => return Ok(samples),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.expect("origin 候选非空则必有错误"))
}

fn fetch_qoder_once(agent: &ureq::Agent, origin: &str, cookie: &str) -> Result<Vec<QuotaSample>> {
    let result = agent
        .get(&format!("{origin}/api/v2/me/usages/big_model_credits"))
        // dashboard 内部接口按浏览器请求放行：UA/Origin/Referer/Bx-V 缺一不可
        // （参考实现一致携带；Bx-V 是阿里风控头）。
        .set("Cookie", cookie)
        .set("Accept", "application/json, text/plain, */*")
        .set(
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36",
        )
        .set("Origin", origin)
        .set("Referer", &format!("{origin}/account/usage"))
        .set("X-Requested-With", "XMLHttpRequest")
        .set("Bx-V", "2.5.35")
        .call();
    let json = response_json("Qoder", Subject::Quota, result)?;
    require_samples(
        parse_qoder_quota(&json),
        &tr!(
            "Qoder 配额响应缺少 totalQuota.quotaSummary",
            "The Qoder quota response has no totalQuota.quotaSummary"
        ),
    )
}

/// cookie 来源：设置页保存的本地文件优先，其次环境变量。由用户从浏览器
/// dashboard 主动复制提供——Metrik 不碰浏览器 cookie 库，也不解密 QoderWork
/// 的 auth.dat。本地文件明文、仅本机（不入账本、不进同步导出），随时可清除。
fn resolve_qoder_cookie() -> Option<String> {
    read_qoder_cookie_file().or_else(|| QODER_COOKIE_ENVS.into_iter().find_map(env_cookie))
}

const QODER_COOKIE_ENVS: [&str; 2] = ["QODER_COOKIE", "METRIK_QODER_COOKIE"];

fn env_cookie(name: &str) -> Option<String> {
    let raw = std::env::var(name).ok()?;
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'').trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// cookie 文件与应用数据库同目录（identifier 与 tauri.conf.json 一致）。
/// 写与读走同一个 helper，路径自洽。
fn qoder_cookie_file() -> Option<PathBuf> {
    Some(
        dirs::data_local_dir()?
            .join("app.metrik.desktop")
            .join("qoder-cookie.txt"),
    )
}

fn read_qoder_cookie_file() -> Option<String> {
    let raw = crate::local_file::read_to_string(&qoder_cookie_file()?).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// 宽容解析用户粘贴的内容：接受裸 cookie 值、带 `Cookie:` 前缀的单行、
/// DevTools「复制请求标头」的整段（从中挑出 cookie 行）、以及 cURL 命令
/// （`-H 'cookie: …'` 或 `-b '…'`）。都不匹配时原样返回（当作裸值）。
pub fn normalize_qoder_cookie_input(raw: &str) -> Option<String> {
    // Windows Chrome 的「以 cURL 格式复制(cmd)」是带 ^ 转义的单行：
    // curl ^"https://…^" -H ^"cookie: …^"。先剥掉 ^ 再统一解析。
    let unescaped;
    let mut trimmed = raw.trim();
    if trimmed.to_ascii_lowercase().starts_with("curl") && trimmed.contains('^') {
        unescaped = trimmed.replace('^', "");
        trimmed = unescaped.trim();
    }
    if trimmed.is_empty() {
        return None;
    }
    // cURL 命令（含单行 cmd 格式）：只认显式的 cookie 参数，找不到就拒绝
    // ——绝不把整条命令当 cookie 存起来。
    let looks_like_curl =
        trimmed.to_ascii_lowercase().starts_with("curl") || trimmed.contains(" -H ");
    let strip_quotes = |value: &str| {
        value
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .trim()
            .to_owned()
    };
    // 多行粘贴（整段请求标头 / cURL）：找 cookie 行或 -b 参数。
    for line in trimmed.lines() {
        let line = line.trim().trim_end_matches('\\').trim();
        let lower = line.to_ascii_lowercase();
        if let Some(index) = lower.find("cookie:") {
            // 排除 set-cookie（响应标头，不是我们要的）。
            if !lower[..index].contains("set-") {
                let mut rest = line[index + "cookie:".len()..].trim_start();
                // 单行 cURL：值到本 -H 参数的闭合引号为止，后面还跟着其它参数。
                if looks_like_curl {
                    if let Some(end) = rest.find(['"', '\'']) {
                        rest = &rest[..end];
                    }
                }
                let value = strip_quotes(rest);
                if !value.is_empty() {
                    return Some(value);
                }
            }
        }
        if let Some(rest) = lower
            .find("--cookie ")
            .map(|i| &line[i + "--cookie ".len()..])
            .or_else(|| lower.find("-b ").map(|i| &line[i + "-b ".len()..]))
        {
            // 参数值到引号闭合为止；无引号则到下一个空白（后面可能跟 URL）。
            let rest = rest.trim_start();
            let value = match rest.chars().next() {
                Some(quote @ ('\'' | '"')) => {
                    rest[1..].split(quote).next().unwrap_or("").to_owned()
                }
                _ => rest.split_whitespace().next().unwrap_or("").to_owned(),
            };
            if !value.trim().is_empty() {
                return Some(value.trim().to_owned());
            }
        }
    }
    // 单行裸值（可能带引号）。cURL/多行标头没挑出 cookie 的一律拒绝，
    // 不把命令或一坨标头当 cookie 存起来。
    if !looks_like_curl && trimmed.lines().count() == 1 {
        let value = strip_quotes(trimmed);
        return (!value.is_empty()).then_some(value);
    }
    None
}

/// 保存（Some 且非空）或清除（None/空）本地 cookie 文件；返回保存后是否存在。
pub fn write_qoder_cookie_file(cookie: Option<&str>) -> Result<bool> {
    let path = qoder_cookie_file().with_context(|| {
        tr!(
            "无法定位本地数据目录",
            "Couldn't find the local data folder"
        )
    })?;
    match cookie.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| tr!("创建数据目录失败", "Couldn't create the data folder"))?;
            }
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            // 会话 cookie 等同登录凭据，Unix 上只给当前用户读写；mode 只作用于新建，
            // 已存在的旧文件在写完后补设权限。
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            options
                .open(&path)
                .and_then(|mut file| std::io::Write::write_all(&mut file, value.as_bytes()))
                .with_context(|| tr!("写入 Cookie 文件失败", "Couldn't write the cookie file"))?;
            #[cfg(unix)]
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
            Ok(true)
        }
        None => {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        tr!("删除 Cookie 文件失败", "Couldn't delete the cookie file")
                    })
                }
            }
            Ok(false)
        }
    }
}

/// 当前生效的 cookie 来源（设置页展示用）；None = 未配置。
pub fn qoder_cookie_source() -> Option<&'static str> {
    if read_qoder_cookie_file().is_some() {
        return Some("file");
    }
    QODER_COOKIE_ENVS
        .into_iter()
        .any(|name| env_cookie(name).is_some())
        .then_some("env")
}

fn qoder_origin_candidates() -> Vec<&'static str> {
    match std::env::var("QODER_SITE").ok().as_deref().map(str::trim) {
        Some("cn") | Some("china") => vec![QODER_ORIGIN_CN],
        Some("global") | Some("com") => vec![QODER_ORIGIN_GLOBAL],
        // 未指定则两站逐个尝试（cookie 只对其中一站有效，另一站报 401 无害）；
        // 国内站在前：本项目当前用户群以 CN 版为主。
        _ => vec![QODER_ORIGIN_CN, QODER_ORIGIN_GLOBAL],
    }
}

/// Credits 是计费口径的单一窗口：totalQuota + sharedQuota 合并后算剩余百分比。
/// 字段蛇形/驼峰并存（`used_value`/`usedValue`），`next_reset_at` 秒/毫秒都见过，
/// 与参考实现同样按数值大小判别。
fn parse_qoder_quota(value: &Value) -> Vec<QuotaSample> {
    let payload = value
        .get("data")
        .filter(|data| data.is_object())
        .unwrap_or(value);
    let Some(total) = qoder_summary(payload, "totalQuota", "total_quota") else {
        return Vec::new();
    };
    let shared = qoder_summary(payload, "sharedQuota", "shared_quota");
    let used = total.0 + shared.map(|(used, _)| used).unwrap_or(0.0);
    let limit = total.1 + shared.map(|(_, limit)| limit).unwrap_or(0.0);
    let used_percent = if limit > 0.0 {
        used / limit * 100.0
    } else {
        100.0
    };
    let resets_at_ms = ["nextResetAt", "next_reset_at"]
        .iter()
        .find_map(|key| payload.get(*key))
        .and_then(|value| value.as_i64().or_else(|| value.as_f64().map(|v| v as i64)))
        .map(|raw| {
            if raw < 20_000_000_000 {
                raw * 1000
            } else {
                raw
            }
        });
    vec![QuotaSample {
        adapter_id: "qoder",
        window_key: "credits".into(),
        remaining_percent: (100.0 - used_percent).clamp(0.0, 100.0),
        resets_at_ms,
        collected_at_ms: chrono::Utc::now().timestamp_millis(),
        source_label: "Qoder 官方配额".into(),
        quality: "official_live",
    }]
}

/// 取 `<container>.quotaSummary` 的 (used, limit)；缺 used/limit 或为负视为无效。
fn qoder_summary(payload: &Value, camel: &str, snake: &str) -> Option<(f64, f64)> {
    let container = payload.get(camel).or_else(|| payload.get(snake))?;
    let summary = container
        .get("quotaSummary")
        .or_else(|| container.get("quota_summary"))?;
    let number = |camel: &str, snake: &str| -> Option<f64> {
        let raw = summary.get(camel).or_else(|| summary.get(snake))?;
        raw.as_f64()
            .or_else(|| raw.as_str().and_then(|text| text.trim().parse().ok()))
    };
    let used = number("usedValue", "used_value")?;
    let limit = number("limitValue", "limit_value")?;
    (used >= 0.0 && limit >= 0.0).then_some((used, limit))
}

pub fn fetch_kimi_quota(timeout: Duration) -> Result<Vec<QuotaSample>> {
    let token = resolve_kimi_credential().with_context(|| {
        tr!(
            "未找到 Kimi 的凭据（~/.kimi-code 的 config.toml/credentials 或 OpenCode auth.json）",
            "No Kimi credentials found (config.toml/credentials in ~/.kimi-code, or OpenCode auth.json)"
        )
    })?;
    let agent = http_agent(timeout);
    let result = agent
        .get(KIMI_USAGE_URL)
        .set("Authorization", &format!("Bearer {token}"))
        .set("Accept", "application/json")
        .call();
    let json = response_json("Kimi", Subject::Quota, result)?;
    require_samples(
        parse_kimi_quota(&json),
        &tr!(
            "Kimi 配额响应缺少可用窗口",
            "The Kimi quota response has no usable windows"
        ),
    )
}

/// Kimi Work（kimi-desktop 桌面 Agent）的官方配额：5h/7d 滚动限流窗外加
/// 订阅周期的 OMNI 额度池。凭据是桌面端明文存的 kimi.com Web access_token，
/// 只读不刷新（续期是 Kimi Work 自己的事）；过期按凭据失效如实报错。
pub fn fetch_kimiwork_quota(timeout: Duration) -> Result<Vec<QuotaSample>> {
    let token = resolve_kimiwork_credential().with_context(|| {
        tr!(
            "未找到 Kimi Work 的凭据（kimi-desktop 的 bridge-store/token-store.json，需先登录 Kimi Work）",
            "No Kimi Work credentials found (bridge-store/token-store.json in kimi-desktop; sign in to Kimi Work first)"
        )
    })?;
    let agent = http_agent(timeout);
    let result = agent
        .post(KIMIWORK_STATS_URL)
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .set("Accept", "application/json")
        // connect-RPC 的 JSON 模式：空对象 body。
        .send_string("{}");
    let json = response_json("Kimi Work", Subject::Quota, result)?;
    require_samples(
        parse_kimiwork_quota(&json, chrono::Utc::now().timestamp_millis()),
        &tr!(
            "Kimi Work 配额响应缺少可用窗口",
            "The Kimi Work quota response has no usable windows"
        ),
    )
}

// 腾讯 CodeBuddy / WorkBuddy 官方配额（Credits）。只使用 auth `.info` 中的明文
// access token，仅在内存中用于请求，不入库，错误里不带 token。接口已在
// 真机（国内账号）核对：POST /v2/billing/meter/get-user-resource，返回 Accounts[]，
// 每个套餐有 CycleCapacitySize/Remain，跨套餐求和得总额度/剩余。
pub fn fetch_workbuddy_quota(timeout: Duration) -> Result<Vec<QuotaSample>> {
    let cred = resolve_workbuddy_credential(&workbuddy_auth_dirs())?;
    let agent = http_agent(timeout);
    let now = chrono::Utc::now();
    let body = serde_json::json!({
        "PageNumber": 1,
        "PageSize": 100,
        "ProductCode": "p_tcaca",
        "Status": [0, 3],
        "PackageEndTimeRangeBegin": now.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        // 时间窗上界给个远期（含长期/永久套餐）。
        "PackageEndTimeRangeEnd": now
            .checked_add_signed(chrono::Duration::days(365 * 50))
            .unwrap_or(now)
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string(),
    });
    let mut last_error = None;
    for host in cred.hosts() {
        match fetch_workbuddy_once(&agent, &host, &cred, &body) {
            Ok(samples) => return Ok(samples),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.expect("host 候选非空则必有错误"))
}

fn fetch_workbuddy_once(
    agent: &ureq::Agent,
    host: &str,
    cred: &WorkbuddyCredential,
    body: &Value,
) -> Result<Vec<QuotaSample>> {
    let mut request = agent
        .post(&format!(
            "https://{host}/v2/billing/meter/get-user-resource"
        ))
        .set("Authorization", &format!("Bearer {}", cred.access_token))
        .set("Content-Type", "application/json")
        .set("Accept", "application/json");
    // 企业/iOA 账号需要这些头；个人账号字段为空时不发。
    if !cred.uid.is_empty() {
        request = request.set("X-User-Id", &cred.uid);
    }
    if !cred.domain.is_empty() {
        request = request.set("X-Domain", &cred.domain);
    }
    let json = response_json(
        "WorkBuddy",
        Subject::Quota,
        request.send_string(&body.to_string()),
    )?;
    // 业务错误放在 HTTP 200 的 body：code 非 0 即失败。
    if let Some(code) = json.get("code").and_then(Value::as_i64) {
        if code != 0 {
            let msg = json
                .get("msg")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| tr!("未知错误", "unknown error"));
            bail!(tr!(
                "WorkBuddy 配额接口返回业务错误 code {code}: {msg}",
                "The WorkBuddy quota endpoint returned business error code {code}: {msg}"
            ));
        }
    }
    require_samples(
        parse_workbuddy_quota(&json),
        &tr!(
            "WorkBuddy 配额响应缺少可用套餐",
            "The WorkBuddy quota response has no usable plans"
        ),
    )
}

/// 跨套餐（Accounts）求和当前周期的总量/剩余，得单一 Credits 窗口。
/// 重置时间取最近的一个 CycleEndTime（本地时间字符串）。
fn parse_workbuddy_quota(json: &Value) -> Vec<QuotaSample> {
    let accounts = json
        .pointer("/data/Response/Data/Accounts")
        .and_then(Value::as_array);
    let Some(accounts) = accounts else {
        return Vec::new();
    };
    let mut total_size = 0.0_f64;
    let mut total_remain = 0.0_f64;
    let mut earliest_reset: Option<i64> = None;
    for account in accounts {
        let size = account
            .get("CycleCapacitySize")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let remain = account
            .get("CycleCapacityRemain")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if size <= 0.0 {
            continue;
        }
        total_size += size;
        total_remain += remain.max(0.0);
        if let Some(reset) = account
            .get("CycleEndTime")
            .and_then(Value::as_str)
            .and_then(parse_cn_datetime_ms)
        {
            earliest_reset = Some(earliest_reset.map_or(reset, |current| current.min(reset)));
        }
    }
    if total_size <= 0.0 {
        return Vec::new();
    }
    let remaining_percent = (total_remain / total_size * 100.0).clamp(0.0, 100.0);
    vec![QuotaSample {
        adapter_id: "workbuddy",
        window_key: "credits".into(),
        remaining_percent,
        resets_at_ms: earliest_reset,
        collected_at_ms: chrono::Utc::now().timestamp_millis(),
        source_label: "WorkBuddy 官方配额".into(),
        quality: "official_live",
    }]
}

/// CodeBuddy 的 `CycleEndTime` 是本地时区的 `YYYY-MM-DD HH:MM:SS`。
fn parse_cn_datetime_ms(value: &str) -> Option<i64> {
    let naive = chrono::NaiveDateTime::parse_from_str(value.trim(), "%Y-%m-%d %H:%M:%S").ok()?;
    chrono::Local
        .from_local_datetime(&naive)
        .single()
        .map(|value| value.timestamp_millis())
}

struct WorkbuddyCredential {
    access_token: String,
    uid: String,
    domain: String,
}

impl WorkbuddyCredential {
    /// host 候选：优先凭据里的 domain（形如 www.codebuddy.cn），再退到已知网关。
    /// 国际站 codebuddy.ai 与国内站分流，逐个尝试（错站会 401，无害）。
    fn hosts(&self) -> Vec<String> {
        let mut hosts = Vec::new();
        let domain = self.domain.trim();
        if domain.contains("codebuddy") || domain.contains("tencent") {
            hosts.push(domain.to_owned());
        }
        for fallback in [
            "www.codebuddy.cn",
            "copilot.tencent.com",
            "www.codebuddy.ai",
        ] {
            if !hosts.iter().any(|host| host == fallback) {
                hosts.push(fallback.to_owned());
            }
        }
        hosts
    }
}

#[derive(Deserialize)]
struct BuddyAuthFile {
    account: Option<BuddyAccount>,
    auth: Option<BuddyAuth>,
}

#[derive(Deserialize)]
struct BuddyAccount {
    uid: Option<String>,
}

#[derive(Deserialize)]
struct BuddyAuth {
    #[serde(rename = "accessToken")]
    access_token: Option<BuddyToken>,
    domain: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum BuddyToken {
    Plain(String),
    Encrypted {
        #[serde(rename = "$wbEncrypted")]
        _marker: serde::de::IgnoredAny,
        #[serde(rename = "envelope")]
        _envelope: serde::de::IgnoredAny,
    },
}

#[derive(Debug)]
pub(crate) struct WorkbuddyEncrypted;

impl std::fmt::Display for WorkbuddyEncrypted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WorkBuddy credentials are encrypted")
    }
}

/// 加密信封只识别字段，继续检查其余 WorkBuddy / CodeBuddy 文件中的明文凭据。
fn resolve_workbuddy_credential(dirs: &[PathBuf]) -> Result<WorkbuddyCredential> {
    let mut encrypted = false;
    for dir in dirs {
        let Ok(entries) = crate::local_file::read_dir(dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| dir.join(entry.file_name()))
            .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("info"))
            .collect();
        // workbuddy-desktop.info 优先于 CodeBuddy 的文件（本项目 Agent 名为 workbuddy）。
        files.sort_by_key(|path| {
            let name = path
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("");
            !name.contains("workbuddy")
        });
        for path in files {
            let Ok(raw) = crate::local_file::read_to_string(&path) else {
                continue;
            };
            let Ok(parsed) =
                serde_json::from_str::<BuddyAuthFile>(raw.trim_start_matches('\u{feff}'))
            else {
                continue;
            };
            let Some(auth) = parsed.auth else { continue };
            let token = match auth.access_token {
                Some(BuddyToken::Plain(token)) if !token.trim().is_empty() => token,
                Some(BuddyToken::Encrypted { .. }) => {
                    encrypted = true;
                    continue;
                }
                _ => continue,
            };
            return Ok(WorkbuddyCredential {
                access_token: token,
                uid: parsed
                    .account
                    .and_then(|account| account.uid)
                    .unwrap_or_default(),
                domain: auth.domain.unwrap_or_default(),
            });
        }
    }
    if encrypted {
        return Err(anyhow::Error::msg(WorkbuddyEncrypted));
    }
    bail!(tr!(
        "未找到 WorkBuddy/CodeBuddy 的登录凭据（先在客户端登录）",
        "No WorkBuddy/CodeBuddy sign-in credentials found (sign in to the client first)"
    ))
}

/// auth 目录候选：
/// - Windows：`%LOCALAPPDATA%\CodeBuddyExtension\Data\Public\auth`（data_local_dir）
/// - macOS：`~/Library/Application Support/CodeBuddyExtension/...`
/// - Linux：`~/.local/share/CodeBuddyExtension/...`
///
/// macOS 与 Linux 上 data_local_dir 与 data_dir 是同一路径（Windows 上才分
/// Local/Roaming），去重避免重复读同一目录。
fn workbuddy_auth_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for base in [dirs::data_local_dir(), dirs::data_dir()]
        .into_iter()
        .flatten()
    {
        let candidate = base
            .join("CodeBuddyExtension")
            .join("Data")
            .join("Public")
            .join("auth");
        if !dirs.contains(&candidate) {
            dirs.push(candidate);
        }
    }
    dirs
}

/// OpenCode Go 套餐的官方配额（挂在 opencode 卡片）：一次实时 GET，Bearer key。
/// 凭据：环境变量 → OpenCode auth.json → pi auth.json 的 opencode-go provider。
pub fn fetch_opencode_go_quota(timeout: Duration) -> Result<Vec<QuotaSample>> {
    let key = resolve_opencode_go_credential().with_context(|| {
        tr!(
            "未找到 OpenCode Go 的 API key（OPENCODE_GO_API_KEY 环境变量、OpenCode auth.json 或 pi auth.json 的 opencode-go provider）",
            "No OpenCode Go API key found (the OPENCODE_GO_API_KEY environment variable, or the opencode-go provider in OpenCode auth.json or pi auth.json)"
        )
    })?;
    let agent = http_agent(timeout);
    let result = agent
        .get(OPENCODE_GO_USAGE_URL)
        .set("Authorization", &format!("Bearer {key}"))
        .set("Accept", "application/json")
        .call();
    let json = response_json("OpenCode Go", Subject::Quota, result)?;
    require_samples(
        parse_opencode_go_quota(&json),
        &tr!(
            "OpenCode Go 配额响应缺少可用窗口",
            "The OpenCode Go quota response has no usable windows"
        ),
    )
}

/// DeepSeek 官方余额（配额-only 卡片）：多个来源都可能有 key（环境变量、
/// OpenCode、pi），离线分不出哪把有效——同 GLM 先例逐把尝试，先成功者胜。
pub fn fetch_deepseek_quota(timeout: Duration) -> Result<Vec<QuotaSample>> {
    if let Some(key) = read_deepseek_key()? {
        return verify_deepseek_key(&key, timeout);
    }
    let candidates = resolve_deepseek_credentials();
    if candidates.is_empty() {
        bail!(tr!(
            "未找到 DeepSeek 的 API key（DEEPSEEK_API_KEY 环境变量、OpenCode auth.json 或 pi auth.json 的 deepseek provider）",
            "No DeepSeek API key found (the DEEPSEEK_API_KEY environment variable, or the deepseek provider in OpenCode auth.json or pi auth.json)"
        ));
    }
    let agent = deepseek_http_agent(timeout);
    let mut last_error = None;
    for key in &candidates {
        match fetch_deepseek_once(&agent, key) {
            Ok(samples) => return Ok(samples),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.expect("candidates 非空则必有错误"))
}

fn deepseek_http_agent(timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(timeout)
        .redirects(0)
        .build()
}

pub fn verify_deepseek_key(key: &str, timeout: Duration) -> Result<Vec<QuotaSample>> {
    fetch_deepseek_once(&deepseek_http_agent(timeout), key)
}

fn fetch_deepseek_once(agent: &ureq::Agent, key: &str) -> Result<Vec<QuotaSample>> {
    let result = agent
        .get(DEEPSEEK_BALANCE_URL)
        .set("Authorization", &format!("Bearer {key}"))
        .set("Accept", "application/json")
        .call();
    if matches!(&result, Err(ureq::Error::Status(401 | 403, _))) {
        bail!(tr!(
            "DeepSeek 拒绝了此 API Key，请检查它是否有效。",
            "DeepSeek rejected this API key. Check that it is valid."
        ));
    }
    let json = response_json("DeepSeek", Subject::Balance, result)?;
    require_samples(
        parse_deepseek_quota(&json),
        &tr!(
            "DeepSeek 余额响应缺少可用窗口",
            "The DeepSeek balance response has no usable windows"
        ),
    )
}

/// 响应的称呼，只进错误消息。
#[derive(Clone, Copy)]
enum Subject {
    Quota,
    Balance,
}

/// 请求结果 → JSON。
fn response_json(
    provider: &str,
    subject: Subject,
    result: Result<ureq::Response, ureq::Error>,
) -> Result<Value> {
    let (zh, en) = match subject {
        Subject::Quota => ("配额", "quota"),
        Subject::Balance => ("余额", "balance"),
    };
    let body = result
        .map_err(|error| map_ureq_error(provider, error))?
        .into_string()
        .with_context(|| {
            tr!(
                "读取 {provider} {zh}响应失败",
                "Couldn''t read the {provider} {en} response"
            )
        })?;
    serde_json::from_str(&body).with_context(|| {
        tr!(
            "{provider} {zh}响应不是预期的 JSON",
            "The {provider} {en} response is not the expected JSON"
        )
    })
}

/// 解析不出任何窗口按失败处理，`missing` 是给用户看的原因。
fn require_samples(samples: Vec<QuotaSample>, missing: &str) -> Result<Vec<QuotaSample>> {
    if samples.is_empty() {
        bail!("{missing}");
    }
    Ok(samples)
}

/// ureq 错误 → 面向用户的消息。绝不能把请求头（token）带进错误里。
fn map_ureq_error(provider: &str, error: ureq::Error) -> anyhow::Error {
    match error {
        ureq::Error::Status(401, _) | ureq::Error::Status(403, _) => anyhow!(tr!(
            "{provider} 配额凭据已失效（认证被拒），重新登录对应 CLI",
            "The {provider} quota credentials are no longer valid (authentication rejected). Sign in to the matching CLI again"
        )),
        ureq::Error::Status(429, _) => anyhow!(tr!(
            "{provider} 配额接口限流（429），稍后自动重试",
            "The {provider} quota endpoint is rate limited (429). Metrik retries automatically later"
        )),
        // 404 说明端点未部署（接口路径可能已变），与凭据失效区分开。
        ureq::Error::Status(404, _) => anyhow!(tr!(
            "{provider} 配额接口返回 404（端点未部署）",
            "The {provider} quota endpoint returned 404 (endpoint not deployed)"
        )),
        ureq::Error::Status(code, _) => anyhow!(tr!(
            "{provider} 配额接口返回 HTTP {code}",
            "The {provider} quota endpoint returned HTTP {code}"
        )),
        ureq::Error::Transport(transport) => anyhow!(tr!(
            "{provider} 配额接口网络错误：{transport}",
            "Network error reaching the {provider} quota endpoint: {transport}"
        )),
    }
}

// ── 凭据解析 ───────────────────────────────────────────────────

enum GlmRegion {
    Bigmodel,
    Zai,
}

struct GlmCredential {
    token: String,
    region: GlmRegion,
}

/// GLM key 的全部候选：zcode 的 provider 配置 → 环境变量 → 单行明文 key 文件
/// → OpenCode `auth.json`。
/// 全部收集、由调用方逐把尝试——不同来源的 key 可能是不同产品的（开放平台 key
/// 打不通 coding-plan 配额接口），离线分不出真假。
///
/// zcode 桌面端有两类凭据：OAuth token 在 `credentials.json` 里 `enc:v1`
/// 设备绑定加密（读不了、也不去解）；但用户手动配置的 provider（`source:
/// custom`）把 apiKey **明文**存在 `v2/config.json`——2026-07 真机核实，
/// 这正是能打通配额接口的那把 coding-plan key，符合"只接主动暴露明文凭据"。
fn resolve_glm_credentials() -> Vec<GlmCredential> {
    let mut candidates: Vec<GlmCredential> = Vec::new();
    let mut push = |token: String, region: GlmRegion| {
        if !candidates.iter().any(|cred| cred.token == token) {
            candidates.push(GlmCredential { token, region });
        }
    };

    // zcode 的 provider 配置最优先：它是 coding-plan 产品自己的配置，
    // key 与套餐必然对应；环境变量反而可能是别的产品的。
    for path in zcode_config_paths() {
        if let Ok(raw) = crate::local_file::read_to_string(&path) {
            for (token, region) in glm_keys_from_zcode_config(&raw) {
                push(token, region);
            }
        }
    }
    // 国际站 z.ai key → z.ai 端点。
    for name in ["ZAI_CODING_PLAN_API_KEY", "ZAI_API_KEY"] {
        if let Some(token) = env_nonempty(name) {
            push(token, GlmRegion::Zai);
        }
    }
    // 国内智谱 bigmodel key → bigmodel 端点。
    for name in ["ZHIPUAI_API_KEY", "ZHIPU_API_KEY", "GLM_API_KEY"] {
        if let Some(token) = env_nonempty(name) {
            push(token, GlmRegion::Bigmodel);
        }
    }
    // 国内 GLM 工具链的单行明文 key 文件，同样按 bigmodel 端点试。
    for path in glm_plaintext_key_files() {
        if let Ok(raw) = crate::local_file::read_to_string(&path) {
            if let Some(token) = first_key_line(&raw) {
                push(token, GlmRegion::Bigmodel);
            }
        }
    }
    let opencode = read_opencode_auth();
    if let Some(token) = nonempty(opencode.get("zhipuai-coding-plan")) {
        push(token, GlmRegion::Bigmodel);
    }
    // pi 是 harness 不是配额身份：它 auth.json 里的 GLM key 与 zcode 桌面端
    // 是同一套餐，配额读数同样归 GLM 卡片（与用量归属一致）。
    for cred in resolve_pi_glm_credentials() {
        push(cred.token, cred.region);
    }
    if let Some(token) = nonempty(opencode.get("zai-coding-plan")) {
        push(token, GlmRegion::Zai);
    }
    candidates
}

/// 国内 GLM 工具链把 key 单独写成一行明文文件的三处落点（取自 CodexBar 的
/// 凭据来源清单，**未在真机核实**）。读不到就跳过，与其它候选一样逐把尝试。
fn glm_plaintext_key_files() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    vec![
        home.join(".coding-relay").join("glm-api-key"),
        home.join(".config").join("bigmodel").join("api_key"),
        home.join(".config").join("zhipu").join("api_key"),
    ]
}

/// 单行 key 文件的内容：取首个非空行。这类文件就是"一行一把 key"，
/// 不做注释识别——真混进别的内容，也只是多试一次请求。
fn first_key_line(raw: &str) -> Option<String> {
    raw.trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

/// pi（含同格式分支 OMP）的 auth.json 落点。形状与 OpenCode auth.json 同：
/// `{ "<provider>": { "type": "api_key", "key": "…" } }`。
fn pi_auth_paths() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    vec![
        home.join(".pi").join("agent").join("auth.json"),
        home.join(".omp").join("agent").join("auth.json"),
    ]
}

/// 百炼 Token Plan 的官方额度入口已移除：控制台网关只认交互式登录态，
/// cookie 实测只能活几天，百炼也没有可编程查询该额度的官方接口（2026-08 核
/// 对官方 SDK 全部接口无相关端点）。Qwen 卡片从此只承载 pi 归属过来的本地用
/// 量；安装探针降级为“pi auth.json 里是否配置了百炼 Token Plan 的 key”。
pub fn pi_auth_has_qwen_token_plan() -> bool {
    pi_auth_paths()
        .iter()
        .filter_map(|path| crate::local_file::read_to_string(path).ok())
        .any(|raw| auth_json_has_qwen_token_plan(&raw))
}

fn auth_json_has_qwen_token_plan(raw: &str) -> bool {
    parse_provider_key_map(raw)
        .keys()
        .any(|provider| crate::pi_providers::credited_agent(Some(provider.as_str())) == "qwen")
}

/// pi 是 harness，不是配额身份：它 auth.json 里的 GLM key 与 zcode 桌面端
/// 是同一套餐，配额读数归 GLM 卡片（与用量归属一致）。这里只作为
/// resolve_glm_credentials 的一个凭据来源。
/// qwen-token-plan* 同在这份文件里，但那是百炼的另一产品，不打这套端点，
/// 不逐把试。
fn resolve_pi_glm_credentials() -> Vec<GlmCredential> {
    for path in pi_auth_paths() {
        let Ok(raw) = crate::local_file::read_to_string(&path) else {
            continue;
        };
        let credentials = pi_glm_credentials_from_auth_json(&raw);
        if !credentials.is_empty() {
            return credentials;
        }
    }
    Vec::new()
}

/// 只认 z.ai 的 coding-plan provider：`zai-coding-cn` 是国内 bigmodel 端点，
/// `zai-coding` 与 `zai` 是国际端点（与 `pi_providers` 的用量归属同一组）。同一把 key 只留一次；qwen-token-plan* 是百炼的另一
/// 产品，明确不用。
fn pi_glm_credentials_from_auth_json(raw: &str) -> Vec<GlmCredential> {
    let map = parse_provider_key_map(raw);
    let mut credentials: Vec<GlmCredential> = Vec::new();
    let mut push = |token: String, region: GlmRegion| {
        if !credentials.iter().any(|cred| cred.token == token) {
            credentials.push(GlmCredential { token, region });
        }
    };
    if let Some(token) = nonempty(map.get("zai-coding-cn")) {
        push(token, GlmRegion::Bigmodel);
    }
    for provider in ["zai-coding", "zai"] {
        if let Some(token) = nonempty(map.get(provider)) {
            push(token, GlmRegion::Zai);
        }
    }
    credentials
}

fn zcode_config_paths() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    vec![home.join(".zcode").join("v2").join("config.json")]
}

/// 从 zcode 的 `v2/config.json` 里取 coding-plan provider 的明文 apiKey。
/// 结构：`provider.<name>.options.apiKey`。必须结构化解析——整个文件里有
/// 多个 apiKey（含 start-plan 的 JWT、moonshot 服务的 key），按行扫会抓错。
/// `enabled: false` 的 provider 跳过（真机上 start-plan 就是禁用且未开通的）。
fn glm_keys_from_zcode_config(raw: &str) -> Vec<(String, GlmRegion)> {
    let Ok(json) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) else {
        return Vec::new();
    };
    let Some(providers) = json.get("provider").and_then(Value::as_object) else {
        return Vec::new();
    };
    [
        ("builtin:bigmodel-coding-plan", GlmRegion::Bigmodel),
        ("builtin:zai-coding-plan", GlmRegion::Zai),
    ]
    .into_iter()
    .filter_map(|(name, region)| {
        let entry = providers.get(name)?;
        if entry.get("enabled").and_then(Value::as_bool) == Some(false) {
            return None;
        }
        let key = entry.pointer("/options/apiKey")?.as_str()?.trim();
        (!key.is_empty()).then(|| (key.to_owned(), region))
    })
    .collect()
}

/// Kimi key 解析：原生 `~/.kimi[-code]/config.toml|json` 的 Kimi provider → 原生
/// OAuth 凭据文件 → OpenCode `auth.json` 的 `kimi-for-coding`。
/// 环境变量名未确认，不猜。
fn resolve_kimi_credential() -> Option<String> {
    resolve_kimi_credential_from_paths(&kimi_config_paths(), &kimi_oauth_paths())
        .or_else(|| nonempty(read_opencode_auth().get("kimi-for-coding")))
}

fn resolve_kimi_credential_from_paths(
    config_paths: &[PathBuf],
    oauth_paths: &[PathBuf],
) -> Option<String> {
    for path in config_paths {
        if let Ok(raw) = crate::local_file::read_to_string(path) {
            if let Some(key) = kimi_config_key(&raw) {
                return Some(key);
            }
        }
    }
    for path in oauth_paths {
        if let Ok(raw) = crate::local_file::read_to_string(path) {
            if let Some(token) = extract_scalar(&raw, "access_token") {
                return Some(token);
            }
        }
    }
    None
}

fn kimi_config_key(raw: &str) -> Option<String> {
    if let Ok(json) = serde_json::from_str::<Value>(raw) {
        return json
            .get("providers")?
            .as_object()?
            .iter()
            .find_map(|(name, provider)| {
                kimi_provider_key(
                    name,
                    provider.get("base_url").and_then(Value::as_str),
                    provider.get("api_key").and_then(Value::as_str),
                )
            });
    }
    let document = raw.parse::<toml_edit::Document>().ok()?;
    let key = document
        .get("providers")?
        .as_table_like()?
        .iter()
        .find_map(|(name, provider)| {
            let provider = provider.as_table_like()?;
            kimi_provider_key(
                name,
                provider.get("base_url").and_then(toml_edit::Item::as_str),
                provider.get("api_key").and_then(toml_edit::Item::as_str),
            )
        });
    key
}

fn kimi_provider_key(name: &str, base_url: Option<&str>, key: Option<&str>) -> Option<String> {
    // An explicit endpoint determines the provider; names alone are only a
    // fallback for older configs without base_url. Never use another route's key.
    let is_kimi = match base_url {
        Some(base_url) => tauri::Url::parse(base_url).ok().is_some_and(|url| {
            url.scheme() == "https"
                && url.host_str() == Some("api.kimi.com")
                && url.path().trim_end_matches('/') == "/coding/v1"
        }),
        None => matches!(
            name,
            "kimi" | "kimi-code" | "kimi-for-coding" | "managed:kimi-code"
        ),
    };
    if !is_kimi {
        return None;
    }
    key.map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
}

/// Kimi Code 用 OAuth 登录：`config.toml` 的 `api_key` 恒为空串，真凭据是这里的
/// 明文 access_token（实测配额接口认它，`authentication.method` 回
/// `METHOD_ACCESS_TOKEN`）。只读，不刷新也不写回——续期是 Kimi Code 自己的事；
/// 令牌过期就照实显示不可用。加密存储的凭据一律不碰（见 zcode）。
fn kimi_oauth_paths() -> Vec<PathBuf> {
    let mut dirs = vec![crate::adapters::kimi_code_dir()];
    if let Some(home) = dirs::home_dir() {
        for name in [".kimi-code", ".kimi"] {
            let candidate = home.join(name);
            if !dirs.contains(&candidate) {
                dirs.push(candidate);
            }
        }
    }
    dirs.into_iter()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join("credentials").join("kimi-code.json"))
        .collect()
}

/// Kimi Work（kimi-desktop）的凭据落点：Electron userData 目录（Windows 是
/// %APPDATA%，macOS 是 ~/Library/Application Support）下，bridge-store 的
/// token-store.json 存 kimi.com Web 令牌（`tokens.access_token`，真机核验
/// 2026-07），daimon 的 config.json 里也镜像了一份（`credentials.kimiWeb.
/// accessToken`）。都是明文，符合"只接主动暴露明文凭据"的原则；令牌由
/// Kimi Work 自行续期，只读不写，每次拉取重读文件。
fn kimiwork_token_paths() -> Vec<PathBuf> {
    let Some(config) = dirs::config_dir() else {
        return Vec::new();
    };
    let desktop = config.join("kimi-desktop");
    vec![
        desktop.join("bridge-store").join("token-store.json"),
        desktop
            .join("daimon-share")
            .join("daimon")
            .join("config.json"),
    ]
}

fn resolve_kimiwork_credential() -> Option<String> {
    for path in kimiwork_token_paths() {
        let Ok(raw) = crate::local_file::read_to_string(&path) else {
            continue;
        };
        // token-store.json 是 snake_case，daimon config.json 是 camelCase。
        for field in ["access_token", "accessToken"] {
            if let Some(token) = extract_scalar(&raw, field) {
                return Some(token);
            }
        }
    }
    None
}

/// OpenCode Go key（按优先级取第一把）：环境变量 → OpenCode `auth.json` 的
/// `opencode-go` provider → pi `auth.json` 的同名 provider。OpenCode Go 套餐
/// 可以挂在 pi 下用（pi 只是 harness），key 落在 pi 的 auth.json，形状与
/// OpenCode 的相同、provider 同名。
fn resolve_opencode_go_credential() -> Option<String> {
    env_nonempty("OPENCODE_GO_API_KEY")
        .or_else(|| nonempty(read_opencode_auth().get("opencode-go")))
        .or_else(|| {
            pi_auth_paths().iter().find_map(|path| {
                let raw = crate::local_file::read_to_string(path).ok()?;
                nonempty(parse_provider_key_map(&raw).get("opencode-go"))
            })
        })
}

/// 安装探针用：三处凭据落点里有任意一把 OpenCode Go key 即算有该套餐。
pub fn opencode_go_credential_available() -> bool {
    resolve_opencode_go_credential().is_some()
}

/// DeepSeek key 的全部候选（按优先级，去重）：环境变量 → OpenCode `auth.json`
/// 的 `deepseek` provider → pi `auth.json` 的 `deepseek` provider。不同来源的
/// key 可能对应不同账户，离线分不出，由调用方逐把尝试。
fn resolve_deepseek_credentials() -> Vec<String> {
    let mut candidates: Vec<String> = Vec::new();
    let mut push = |key: Option<String>| {
        if let Some(key) = key {
            if !candidates.contains(&key) {
                candidates.push(key);
            }
        }
    };
    push(env_nonempty("DEEPSEEK_API_KEY"));
    push(nonempty(read_opencode_auth().get("deepseek")));
    for path in pi_auth_paths() {
        if let Ok(raw) = crate::local_file::read_to_string(&path) {
            push(nonempty(parse_provider_key_map(&raw).get("deepseek")));
        }
    }
    candidates
}

fn deepseek_key_path() -> Option<PathBuf> {
    Some(
        dirs::data_local_dir()?
            .join("app.metrik.desktop")
            .join("deepseek-api-key.txt"),
    )
}

pub fn normalize_deepseek_key(raw: &str) -> Option<&str> {
    let key = raw.trim();
    (!key.is_empty() && key.bytes().all(|byte| byte.is_ascii_graphic())).then_some(key)
}

pub fn read_deepseek_key() -> Result<Option<String>> {
    let Some(path) = deepseek_key_path() else {
        return Ok(None);
    };
    match crate::local_file::read_to_string(&path) {
        Ok(raw) => normalize_deepseek_key(&raw)
            .map(|key| Some(key.to_owned()))
            .with_context(|| {
                tr!(
                    "本机保存的 DeepSeek API Key 无法读取。",
                    "Couldn't read the saved DeepSeek API key."
                )
            }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| {
            tr!(
                "本机保存的 DeepSeek API Key 无法读取。",
                "Couldn't read the saved DeepSeek API key."
            )
        }),
    }
}

pub fn write_deepseek_key(key: Option<&str>) -> Result<()> {
    let path = deepseek_key_path().context("Couldn't find the local data folder")?;
    write_deepseek_key_file(&path, key)
}

fn write_deepseek_key_file(path: &Path, key: Option<&str>) -> Result<()> {
    if let Some(key) = key {
        crate::local_file::write_atomic(path, key.as_bytes(), true)?;
    } else if let Err(error) = crate::local_file::remove_file(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(error.into());
        }
    }
    Ok(())
}

pub fn deepseek_key_source() -> Option<&'static str> {
    if deepseek_key_path().is_some_and(|path| crate::local_file::is_file(&path)) {
        return Some("file");
    }
    (!resolve_deepseek_credentials().is_empty()).then_some("automatic")
}

pub fn deepseek_credential_available() -> bool {
    deepseek_key_source().is_some()
}

#[derive(Deserialize)]
struct AuthEntry {
    key: Option<String>,
}

/// OpenCode `auth.json`：`{ "<provider>": { "type": "api", "key": "..." } }`。
fn parse_provider_key_map(raw: &str) -> HashMap<String, String> {
    serde_json::from_str::<HashMap<String, AuthEntry>>(raw.trim_start_matches('\u{feff}'))
        .map(|map| {
            map.into_iter()
                .filter_map(|(provider, entry)| {
                    let key = entry.key?;
                    (!key.trim().is_empty()).then_some((provider, key))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn read_opencode_auth() -> HashMap<String, String> {
    for path in opencode_auth_paths() {
        if let Ok(raw) = crate::local_file::read_to_string(&path) {
            let map = parse_provider_key_map(&raw);
            if !map.is_empty() {
                return map;
            }
        }
    }
    HashMap::new()
}

fn opencode_auth_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let primary = crate::adapters::opencode_data_dir();
    if !primary.as_os_str().is_empty() {
        paths.push(primary.join("auth.json"));
    }
    if let Some(home) = dirs::home_dir() {
        let fallback = home
            .join(".local")
            .join("share")
            .join("opencode")
            .join("auth.json");
        if !paths.contains(&fallback) {
            paths.push(fallback);
        }
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let win = PathBuf::from(appdata).join("opencode").join("auth.json");
        if !paths.contains(&win) {
            paths.push(win);
        }
    }
    paths
}

fn kimi_config_paths() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let share = crate::adapters::kimi_code_dir();
    if !share.as_os_str().is_empty() {
        dirs.push(share);
    }
    if let Some(home) = dirs::home_dir() {
        for name in [".kimi", ".kimi-code"] {
            let candidate = home.join(name);
            if !dirs.contains(&candidate) {
                dirs.push(candidate);
            }
        }
    }
    ["config.toml", "config.json"]
        .into_iter()
        .flat_map(|name| dirs.iter().map(move |dir| dir.join(name)))
        .collect()
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn nonempty(value: Option<&String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// 从 TOML 或 JSON 文本里抠出 `field = "..."` / `"field": "..."` 的标量值。
/// 只为最好努力地读一个 key，故不引 TOML 依赖，逐行扫首个引号值。
fn extract_scalar(text: &str, field: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .find_map(|line| extract_field_in_line(line, field))
}

fn extract_field_in_line(line: &str, field: &str) -> Option<String> {
    for (index, _) in line.match_indices(field) {
        // 标识符边界：`my_api_key` 不能命中 `api_key`。
        if index > 0 {
            let prev = line.as_bytes()[index - 1];
            if prev == b'_' || prev.is_ascii_alphanumeric() {
                continue;
            }
        }
        let after = line[index + field.len()..]
            .trim_start_matches(['"', '\''])
            .trim_start();
        let Some(after) = after.strip_prefix('=').or_else(|| after.strip_prefix(':')) else {
            continue;
        };
        if let Some(value) = first_quoted(after) {
            if !value.trim().is_empty() {
                return Some(value);
            }
        }
    }
    None
}

fn first_quoted(text: &str) -> Option<String> {
    let start = text.find(['"', '\''])?;
    let quote = &text[start..=start];
    let after = &text[start + 1..];
    let end = after.find(quote)?;
    Some(after[..end].to_owned())
}

// ── 响应解析（纯函数，可测试） ─────────────────────────────────

/// GLM：`data.limits[]` 里取 `TOKENS_LIMIT`（5 小时 + 每周），`percentage` 是
/// 已用百分比。窗口长度由 `unit`/`number` 标明（真机抓包：`3,5` = 5 小时、
/// `6,1` = 每周）；不带这两个字段的旧形状按下次重置时间升序补位，短窗在前。
/// 认不出的长度不贴标签。`TIME_LIMIT`（月度 MCP 次数）单位不同，跳过。
/// `adapter_id` 决定样本落库到哪张卡片（zcode / pi）。
fn parse_glm_quota(value: &Value, adapter_id: &'static str) -> Vec<QuotaSample> {
    let data = value.get("data").unwrap_or(value);
    let Some(limits) = data.get("limits").and_then(Value::as_array) else {
        return Vec::new();
    };
    // (显式窗口, 重置时间, 已用%)；显式窗口为 None 表示响应没标长度。
    let mut windows: Vec<(Option<&'static str>, Option<i64>, f64)> = limits
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("TOKENS_LIMIT"))
        .filter_map(|item| {
            let used = item.get("percentage").and_then(Value::as_f64)?;
            let reset = first_time(
                item,
                &["nextResetTime", "resetTime", "reset_at", "reset_time"],
            );
            let unit = item.get("unit").and_then(Value::as_i64);
            let number = item.get("number").and_then(Value::as_i64);
            let key = match (unit, number) {
                (Some(3), Some(5)) => Some("five_hour"),
                (Some(6), Some(1)) => Some("seven_day"),
                (None, _) | (_, None) => None,
                _ => return None,
            };
            Some((key, reset, used))
        })
        .collect();
    windows.sort_by(|left, right| match (left.1, right.1) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    });

    let now = chrono::Utc::now().timestamp_millis();
    let mut unlabeled = ["five_hour", "seven_day"]
        .into_iter()
        .filter(|key| !windows.iter().any(|window| window.0 == Some(*key)))
        .collect::<Vec<_>>()
        .into_iter();
    let mut samples: Vec<QuotaSample> = Vec::new();
    for (key, reset, used) in windows {
        let Some(key) = key.or_else(|| unlabeled.next()) else {
            continue;
        };
        if samples.iter().any(|sample| sample.window_key == key) {
            continue;
        }
        samples.push(QuotaSample {
            adapter_id,
            window_key: key.to_owned(),
            remaining_percent: (100.0 - used).clamp(0.0, 100.0),
            resets_at_ms: reset,
            collected_at_ms: now,
            source_label: "GLM 官方配额".into(),
            quality: "official_live",
        });
    }
    samples
}

/// Kimi：`limits[]` 每条是一个限流窗口——长度在 `window`（`duration` +
/// `TIME_UNIT_*`），数值在 `detail` 里且是字符串（`"100"`）。每周窗口不在
/// `limits[]` 里，而是顶层的 `usage` 块。形状据真机抓包（2026-07）。
fn parse_kimi_quota(value: &Value) -> Vec<QuotaSample> {
    let now = chrono::Utc::now().timestamp_millis();
    let mut by_key: BTreeMap<&'static str, QuotaSample> = BTreeMap::new();

    if let Some(limits) = value.get("limits").and_then(Value::as_array) {
        for entry in limits {
            let key = kimi_window_key(entry);
            // 数值嵌在 detail 里；直接挂在条目上时同样能取到。
            let numbers = entry.get("detail").unwrap_or(entry);
            if let Some(sample) = kimi_sample(key, numbers, now) {
                by_key.entry(key).or_insert(sample);
            }
        }
    }
    // 每周窗口只有顶层 usage 有；limits[] 里不含它。
    if let Some(usage) = value.get("usage") {
        if let Some(sample) = kimi_sample("seven_day", usage, now) {
            by_key.entry("seven_day").or_insert(sample);
        }
    }
    by_key.into_values().collect()
}

fn kimi_sample(key: &'static str, numbers: &Value, now: i64) -> Option<QuotaSample> {
    let limit = first_f64(numbers, &["limit", "limit_amount"])?;
    if limit <= 0.0 {
        return None;
    }
    // 有 remaining 就直接用，否则由 used 反推。
    let remaining_percent = match first_f64(numbers, &["remaining"]) {
        Some(remaining) => remaining / limit * 100.0,
        None => 100.0 - first_f64(numbers, &["used", "used_amount"])? / limit * 100.0,
    };
    let reset = first_time(numbers, &["resetTime", "reset_at", "reset_time"]).or_else(|| {
        numbers
            .get("reset_in")
            .and_then(Value::as_i64)
            .map(|seconds| now + seconds * 1000)
    });
    Some(QuotaSample {
        adapter_id: "kimi",
        window_key: key.to_owned(),
        remaining_percent: remaining_percent.clamp(0.0, 100.0),
        resets_at_ms: reset,
        collected_at_ms: now,
        source_label: "Kimi 官方配额".into(),
        quality: "official_live",
    })
}

fn kimi_window_key(entry: &Value) -> &'static str {
    let window = entry.get("window").unwrap_or(entry);
    let duration = window.get("duration").and_then(Value::as_i64);
    let unit =
        first_str(window, &["timeUnit", "time_unit"]).map(|value| value.to_ascii_uppercase());
    // 实测单位带 TIME_UNIT_ 前缀（TIME_UNIT_MINUTE）；裸单位也照样认。
    let unit = unit
        .as_deref()
        .map(|unit| unit.trim_start_matches("TIME_UNIT_"));
    if let (Some(duration), Some(unit)) = (duration, unit) {
        let minutes = match unit {
            "MINUTE" => duration,
            "HOUR" => duration * 60,
            "DAY" => duration * 1440,
            "WEEK" => duration * 10080,
            "MONTH" => duration * 43200,
            _ => 0,
        };
        if minutes > 0 {
            return if minutes <= 360 {
                "five_hour"
            } else {
                "seven_day"
            };
        }
    }
    "five_hour"
}

/// Kimi Work：`GetSubscriptionStats` 的 `ratelimitCode5h/7d` 是滚动限流窗
/// （`ratio` = 已用比例 0–1，`resetTime` = 窗口重置时刻）；`subscriptionBalance`
/// 里 FEATURE_OMNI + SUBSCRIPTION 那条是订阅周期额度池（`amountUsedRatio` =
/// 已用比例，`expireTime` = 周期重置/到期）。礼品余额（giftBalances）与加速
/// 钱包（boosterWallets）键语义不同，先不展示。形状据真机核验（2026-07）。
fn parse_kimiwork_quota(value: &Value, now: i64) -> Vec<QuotaSample> {
    let mut samples = Vec::new();
    for (field, key) in [
        ("ratelimitCode5h", "five_hour"),
        ("ratelimitCode7d", "seven_day"),
    ] {
        let Some(window) = value.get(field) else {
            continue;
        };
        // enabled=false 的窗口未生效，不展示。
        if window.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let Some(ratio) = window.get("ratio").and_then(Value::as_f64) else {
            continue;
        };
        samples.push(kimiwork_sample(
            key,
            ratio,
            first_time(window, &["resetTime"]),
            now,
        ));
    }
    if let Some(balance) = value.get("subscriptionBalance") {
        if balance.get("feature").and_then(Value::as_str) == Some("FEATURE_OMNI")
            && balance.get("type").and_then(Value::as_str) == Some("SUBSCRIPTION")
        {
            if let Some(ratio) = balance.get("amountUsedRatio").and_then(Value::as_f64) {
                samples.push(kimiwork_sample(
                    "monthly_cycle",
                    ratio,
                    first_time(balance, &["expireTime"]),
                    now,
                ));
            }
        }
    }
    samples
}

fn kimiwork_sample(key: &str, used_ratio: f64, reset: Option<i64>, now: i64) -> QuotaSample {
    QuotaSample {
        adapter_id: "kimiwork",
        window_key: key.to_owned(),
        remaining_percent: ((1.0 - used_ratio) * 100.0).clamp(0.0, 100.0),
        resets_at_ms: reset.and_then(|value| crate::domain::sane_resets_at_ms(key, value, now)),
        collected_at_ms: now,
        source_label: "Kimi 官方配额".into(),
        quality: "official_live",
    }
}

/// OpenCode Go：`usage` 下的 rolling/weekly/monthly 三个滚动窗口；`percent`
/// 是**已用**百分比（参考实现的 UI 显示"已用 X%"），入库前换算成剩余并
/// clamp；`resetsAt` 是 RFC3339 字符串。缺失的窗口跳过，不编造。
/// 形状取自参考实现；2026-09-19 真机核验读数准确。
fn parse_opencode_go_quota(value: &Value) -> Vec<QuotaSample> {
    let Some(usage) = value.get("usage") else {
        return Vec::new();
    };
    let now = chrono::Utc::now().timestamp_millis();
    let mut samples = Vec::new();
    for (field, key) in [
        ("rolling", "five_hour"),
        ("weekly", "seven_day"),
        ("monthly", "monthly_cycle"),
    ] {
        let Some(window) = usage.get(field) else {
            continue;
        };
        let Some(used) = first_f64(window, &["percent"]) else {
            continue;
        };
        samples.push(QuotaSample {
            adapter_id: "opencode",
            window_key: key.to_owned(),
            remaining_percent: (100.0 - used).clamp(0.0, 100.0),
            resets_at_ms: first_time(window, &["resetsAt"]),
            collected_at_ms: now,
            source_label: "OpenCode Go 官方配额".into(),
            quality: "official_live",
        });
    }
    samples
}

/// DeepSeek 官方余额：金额不是百分比，`total_balance` 的数值直接存进
/// `remaining_percent`（与前端约好的契约，前端按 window_key 特判渲染成金额），
/// 不 clamp——余额可以超过 100。window_key 携带币种（`balance_cny`/…），每个
/// 币种一个窗口；余额没有重置概念，`resets_at_ms` 恒为 None。
/// 解析失败或为负的条目跳过；全部无效返回空（上层报"缺少可用窗口"）。
fn parse_deepseek_quota(value: &Value) -> Vec<QuotaSample> {
    let Some(infos) = value.get("balance_infos").and_then(Value::as_array) else {
        return Vec::new();
    };
    let now = chrono::Utc::now().timestamp_millis();
    infos
        .iter()
        .filter_map(|info| {
            let currency = info.get("currency").and_then(Value::as_str)?.trim();
            if currency.is_empty() {
                return None;
            }
            // 金额是字符串（"110.00"）；total_balance = 赠送 + 充值。
            let total = first_f64(info, &["total_balance"])?;
            (total >= 0.0).then(|| QuotaSample {
                adapter_id: "deepseek",
                window_key: format!("balance_{}", currency.to_ascii_lowercase()),
                remaining_percent: total,
                resets_at_ms: None,
                collected_at_ms: now,
                source_label: "DeepSeek 官方余额".into(),
                quality: "official_live",
            })
        })
        .collect()
}

fn first_f64(value: &Value, names: &[&str]) -> Option<f64> {
    names.iter().find_map(|name| {
        value.get(name).and_then(|found| {
            // Kimi 的配额数字以字符串返回（"100"）。
            found
                .as_f64()
                .or_else(|| found.as_str()?.trim().parse().ok())
        })
    })
}

fn first_str<'a>(value: &'a Value, names: &[&str]) -> Option<&'a str> {
    names
        .iter()
        .find_map(|name| value.get(name).and_then(Value::as_str))
}

fn first_time(value: &Value, names: &[&str]) -> Option<i64> {
    names
        .iter()
        .find_map(|name| value.get(name).and_then(value_to_ms))
}

/// 时间字段可能是毫秒/秒的整数，或 RFC3339 字符串。统一成毫秒。
fn value_to_ms(value: &Value) -> Option<i64> {
    if let Some(number) = value.as_i64() {
        return Some(normalize_epoch_ms(number));
    }
    if let Some(text) = value.as_str() {
        if let Ok(number) = text.parse::<i64>() {
            return Some(normalize_epoch_ms(number));
        }
        return chrono::DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|parsed| parsed.timestamp_millis());
    }
    None
}

fn normalize_epoch_ms(value: i64) -> i64 {
    // 10^12 以下按秒解释（约合 2001 年后的秒级时间戳），否则已是毫秒。
    if value.abs() < 1_000_000_000_000 {
        value * 1000
    } else {
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glm_quota_maps_tokens_limits_to_two_windows_by_reset_order() {
        // 每周（较晚重置）故意排在 5 小时（较早重置）之前，验证按重置时间排序。
        let json: Value = serde_json::from_str(
            r#"{
                "code": 200, "success": true,
                "data": {
                    "level": "pro",
                    "limits": [
                        {"type": "TIME_LIMIT", "percentage": 7, "remaining": 928},
                        {"type": "TOKENS_LIMIT", "percentage": 53, "nextResetTime": 1900000000000},
                        {"type": "TOKENS_LIMIT", "percentage": 44, "nextResetTime": 1800000000000}
                    ]
                }
            }"#,
        )
        .unwrap();
        let samples = parse_glm_quota(&json, "zcode");
        assert_eq!(samples.len(), 2, "只取两条 TOKENS_LIMIT，跳过 TIME_LIMIT");
        assert_eq!(samples[0].window_key, "five_hour");
        assert_eq!(samples[0].remaining_percent, 56.0); // 100 - 44，重置更早
        assert_eq!(samples[0].resets_at_ms, Some(1800000000000));
        assert_eq!(samples[1].window_key, "seven_day");
        assert_eq!(samples[1].remaining_percent, 47.0); // 100 - 53
        assert_eq!(samples[0].adapter_id, "zcode");
    }

    /// 只有每周窗口时，按 unit/number 标成每周，不能因为排第一就当成 5 小时。
    #[test]
    fn glm_quota_labels_windows_by_their_declared_length() {
        let json: Value = serde_json::from_str(
            r#"{"data":{"limits":[
                {"type":"TOKENS_LIMIT","unit":6,"number":1,"percentage":22,"nextResetTime":1784688031980}
            ]}}"#,
        )
        .unwrap();
        let samples = parse_glm_quota(&json, "zcode");
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].window_key, "seven_day");
    }

    #[test]
    fn glm_quota_empty_without_token_limits() {
        let json: Value =
            serde_json::from_str(r#"{"data":{"limits":[{"type":"TIME_LIMIT","percentage":7}]}}"#)
                .unwrap();
        assert!(parse_glm_quota(&json, "zcode").is_empty());
    }

    /// 真机抓包（2026-07，bigmodel coding plan）。TIME_LIMIT（月度工具调用）
    /// 要跳过；两条 TOKENS_LIMIT 按 nextResetTime 升序 = 5h / 每周。
    const GLM_LIVE_RESPONSE: &str = r#"{
        "code": 200, "msg": "操作成功", "success": true,
        "data": {
            "level": "pro",
            "limits": [
                {"type": "TIME_LIMIT", "unit": 5, "number": 1, "usage": 1000, "currentValue": 1,
                 "remaining": 999, "percentage": 1, "nextResetTime": 1785724831967,
                 "usageDetails": [{"modelCode": "search-prime", "usage": 0}]},
                {"type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 2, "nextResetTime": 1784305870779},
                {"type": "TOKENS_LIMIT", "unit": 6, "number": 1, "percentage": 22, "nextResetTime": 1784688031980}
            ]
        }
    }"#;

    #[test]
    fn glm_quota_reads_the_live_shape() {
        let json: Value = serde_json::from_str(GLM_LIVE_RESPONSE).unwrap();
        assert!(glm_business_error(&json).is_none());
        let samples = parse_glm_quota(&json, "zcode");
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].window_key, "five_hour");
        assert_eq!(samples[0].remaining_percent, 98.0);
        assert_eq!(samples[0].resets_at_ms, Some(1784305870779));
        assert_eq!(samples[1].window_key, "seven_day");
        assert_eq!(samples[1].remaining_percent, 78.0);
    }

    #[test]
    fn glm_business_error_in_http_200_body_is_not_mistaken_for_missing_windows() {
        // 真机实测：错 key → HTTP 200 + code 1000。之前这会误报"缺少可用窗口"。
        let json: Value =
            serde_json::from_str(r#"{"code":1000,"msg":"身份验证失败。","success":false}"#)
                .unwrap();
        let error = glm_business_error(&json).expect("必须识别为业务错误");
        assert!(error.contains("1000"));
        assert!(error.contains("身份验证失败"));
    }

    #[test]
    fn zcode_config_yields_only_enabled_coding_plan_keys() {
        // 结构仿真机 v2/config.json：coding-plan 明文 key 启用；start-plan 禁用
        // （其 JWT 不得被抓走）；zai 的 key 为空串要跳过。
        let raw = r#"{
            "provider": {
                "builtin:bigmodel-coding-plan": {"enabled": true, "options": {"apiKey": "aaaa.bbbb"}},
                "builtin:bigmodel-start-plan": {"enabled": false, "options": {"apiKey": "eyJhbGciOi.disabled"}},
                "builtin:zai-coding-plan": {"enabled": true, "options": {"apiKey": ""}}
            }
        }"#;
        let keys = glm_keys_from_zcode_config(raw);
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].0, "aaaa.bbbb");
        assert!(matches!(keys[0].1, GlmRegion::Bigmodel));

        // 坏 JSON / 缺 provider 段都要安静地返回空，不 panic。
        assert!(glm_keys_from_zcode_config("not json").is_empty());
        assert!(glm_keys_from_zcode_config("{}").is_empty());
    }

    /// 打真实 bigmodel 接口的烟测（解析器只能证明"对得上夹具"；接口形状漂移
    /// 只有它能发现）。需要本机 zcode 配置或环境变量里有可用的 coding-plan key。
    #[test]
    #[ignore = "reads local GLM credentials and calls the live quota API"]
    fn live_glm_quota_smoke_test() {
        let samples = fetch_zcode_quota(Duration::from_secs(15)).expect("fetch glm quota");
        assert!(!samples.is_empty(), "配额响应里没有可用窗口");
        for sample in &samples {
            println!(
                "glm quota: window={} remaining={:.1}% resets_at={:?}",
                sample.window_key, sample.remaining_percent, sample.resets_at_ms
            );
            assert_eq!(sample.adapter_id, "zcode");
            assert!((0.0..=100.0).contains(&sample.remaining_percent));
        }
    }

    /// pi auth.json 的真实形状（2026-08 本机）：zai-coding-cn 与
    /// qwen-token-plan-cn 并存。只取 GLM key，百炼的 key 不能进候选。
    #[test]
    fn pi_glm_credentials_pick_only_zai_coding_plan_keys() {
        let raw = r#"{
            "zai-coding-cn": {"type": "api_key", "key": "cn-key"},
            "qwen-token-plan-cn": {"type": "api_key", "key": "bailian-key"},
            "zai": {"type": "api_key", "key": "intl-key"}
        }"#;
        let credentials = pi_glm_credentials_from_auth_json(raw);
        assert_eq!(credentials.len(), 2);
        assert_eq!(credentials[0].token, "cn-key");
        assert!(matches!(credentials[0].region, GlmRegion::Bigmodel));
        assert_eq!(credentials[1].token, "intl-key");
        assert!(matches!(credentials[1].region, GlmRegion::Zai));

        // 同形不同产品 / 空文件 / 坏 JSON 都安静地返回空。
        assert!(pi_glm_credentials_from_auth_json(
            r#"{"qwen-token-plan": {"type": "api_key", "key": "k"}}"#
        )
        .is_empty());
        assert!(pi_glm_credentials_from_auth_json("{}").is_empty());
        assert!(pi_glm_credentials_from_auth_json(
            r#"{"zai-coding": {"type": "api_key", "key": "coding-key"}}"#
        )
        .iter()
        .any(|cred| cred.token == "coding-key" && matches!(cred.region, GlmRegion::Zai)));
        assert!(pi_glm_credentials_from_auth_json("not json").is_empty());
    }

    /// Qwen 探针只看百炼 Token Plan 的 provider；GLM 与直连 key 不算。
    #[test]
    fn qwen_probe_matches_only_token_plan_providers() {
        assert!(auth_json_has_qwen_token_plan(
            r#"{"qwen-token-plan-cn": {"type": "api_key", "key": "sk-sp-x"}}"#
        ));
        assert!(auth_json_has_qwen_token_plan(
            r#"{"qwen-token-plan-individual": {"type": "api_key", "key": "k"}}"#
        ));
        assert!(!auth_json_has_qwen_token_plan(
            r#"{"zai-coding-cn": {"type": "api_key", "key": "k"}, "anthropic": {"type": "api_key", "key": "k"}}"#
        ));
        assert!(!auth_json_has_qwen_token_plan("not json"));
    }

    /// 同一份 GLM 响应解析后，样本落在各自卡片的 adapter_id 下。
    #[test]
    fn glm_quota_parsing_keeps_the_requested_adapter_identity() {
        let json: Value = serde_json::from_str(GLM_LIVE_RESPONSE).unwrap();
        let samples = parse_glm_quota(&json, "pi");
        assert_eq!(samples.len(), 2);
        assert!(samples.iter().all(|sample| sample.adapter_id == "pi"));
    }

    /// 真机抓包（2026-07，Kimi Code + OAuth 登录），只把 userId 换成占位符。
    /// 之前的夹具照参考实现编造了 `data[]`/`model_name`，真实接口里并不存在。
    const KIMI_LIVE_RESPONSE: &str = r#"{
        "user": {"userId": "test-user", "region": "REGION_CN", "membership": {"level": "LEVEL_INTERMEDIATE"}, "businessId": ""},
        "usage": {"limit": "100", "remaining": "100", "resetTime": "2026-07-24T08:31:19.749909Z"},
        "limits": [
            {"window": {"duration": 300, "timeUnit": "TIME_UNIT_MINUTE"},
             "detail": {"limit": "100", "used": "2", "remaining": "98", "resetTime": "2026-07-17T13:31:19.749909Z"}}
        ],
        "parallel": {"limit": "20"},
        "totalQuota": {"limit": "100", "remaining": "99"},
        "authentication": {"method": "METHOD_ACCESS_TOKEN", "scope": "FEATURE_CODING"},
        "subType": "TYPE_PURCHASE"
    }"#;

    #[test]
    fn kimi_quota_reads_the_live_shape_nested_detail_and_string_numbers() {
        let json: Value = serde_json::from_str(KIMI_LIVE_RESPONSE).unwrap();
        let mut samples = parse_kimi_quota(&json);
        samples.sort_by(|a, b| a.window_key.cmp(&b.window_key));
        assert_eq!(samples.len(), 2);

        // 300 分钟 = 5 小时窗；数值嵌在 detail 里且是字符串。
        let five = samples
            .iter()
            .find(|s| s.window_key == "five_hour")
            .unwrap();
        assert_eq!(five.remaining_percent, 98.0);
        assert_eq!(five.adapter_id, "kimi");
        assert_eq!(
            five.resets_at_ms,
            chrono::DateTime::parse_from_rfc3339("2026-07-17T13:31:19.749909Z")
                .ok()
                .map(|value| value.timestamp_millis())
        );

        // 每周窗口来自顶层 usage，limits[] 里没有它。
        let week = samples
            .iter()
            .find(|s| s.window_key == "seven_day")
            .unwrap();
        assert_eq!(week.remaining_percent, 100.0);
        assert_eq!(
            week.resets_at_ms,
            chrono::DateTime::parse_from_rfc3339("2026-07-24T08:31:19.749909Z")
                .ok()
                .map(|value| value.timestamp_millis())
        );
    }

    /// 解析器只能证明"对得上夹具"；接口形状会漂移（这个 bug 就是这么来的：
    /// 字段名照参考实现编造，真接口对不上）。这个烟测打真接口，是唯一能发现
    /// 漂移的地方。需要本机装了 Kimi Code 并已登录。
    #[test]
    #[ignore = "reads the current user's Kimi Code credential and calls the live quota API"]
    fn live_kimi_quota_smoke_test() {
        let samples = fetch_kimi_quota(Duration::from_secs(15)).expect("fetch kimi quota");
        assert!(!samples.is_empty(), "配额响应里没有可用窗口");
        for sample in &samples {
            println!(
                "kimi quota: window={} remaining={:.1}% resets_at={:?}",
                sample.window_key, sample.remaining_percent, sample.resets_at_ms
            );
            assert_eq!(sample.adapter_id, "kimi");
            assert!((0.0..=100.0).contains(&sample.remaining_percent));
        }
    }

    #[test]
    fn kimi_quota_derives_remaining_from_used_and_ignores_zero_limit() {
        // 只有 used：由 used/limit 反推剩余。
        let json: Value = serde_json::from_str(
            r#"{"limits": [{"window": {"duration": 5, "timeUnit": "HOUR"},
                            "detail": {"limit": 200, "used": 50}}]}"#,
        )
        .unwrap();
        let samples = parse_kimi_quota(&json);
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].window_key, "five_hour");
        assert_eq!(samples[0].remaining_percent, 75.0);

        // limit 为 0 时不能按 0% 处理，直接跳过该窗口。
        let json: Value =
            serde_json::from_str(r#"{"usage": {"limit": "0", "remaining": "0"}}"#).unwrap();
        assert!(parse_kimi_quota(&json).is_empty());
    }

    /// 真机核验（2026-07，kimi-desktop 国内账号，GetSubscriptionStats）：
    /// 只把订阅/用户/余额标识换成占位符。ratelimitCode5h/7d 是滚动窗；
    /// subscriptionBalance 是订阅周期额度池；礼品余额与加速钱包不展示。
    const KIMIWORK_LIVE_RESPONSE: &str = r#"{
        "ratelimitCode5h": {"ratio": 0.6108, "enabled": true, "resetTime": "2026-07-25T16:31:18.819233697Z"},
        "ratelimitCode7d": {"ratio": 0.1222, "enabled": true, "resetTime": "2026-07-31T08:31:18.819233697Z"},
        "subscriptionBalance": {"id": "test-balance", "feature": "FEATURE_OMNI", "type": "SUBSCRIPTION",
            "unit": "UNIT_CREDIT", "amountUsedRatio": 0.2194, "kimiCodeUsedRatio": 0.218,
            "expireTime": "2026-08-17T08:31:19.805580Z"},
        "giftBalances": [{"id": "test-gift", "feature": "FEATURE_OMNI", "type": "GIFT",
            "unit": "UNIT_CREDIT", "amountUsedRatio": 0.0439, "expireTime": "2026-12-31T15:59:59Z"}],
        "boosterWallets": [{"id": "test-wallet", "userId": "test-user", "status": "STATUS_DISABLED"}]
    }"#;

    #[test]
    fn kimiwork_quota_reads_the_live_shape() {
        let json: Value = serde_json::from_str(KIMIWORK_LIVE_RESPONSE).unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-07-25T15:00:00Z")
            .unwrap()
            .timestamp_millis();
        let samples = parse_kimiwork_quota(&json, now);
        assert_eq!(samples.len(), 3);
        assert_eq!(samples[0].window_key, "five_hour");
        assert!((samples[0].remaining_percent - 38.92).abs() < 0.001);
        assert_eq!(
            samples[0].resets_at_ms,
            chrono::DateTime::parse_from_rfc3339("2026-07-25T16:31:18.819233697Z")
                .ok()
                .map(|value| value.timestamp_millis())
        );
        assert_eq!(samples[1].window_key, "seven_day");
        assert!((samples[1].remaining_percent - 87.78).abs() < 0.001);
        assert_eq!(samples[2].window_key, "monthly_cycle");
        assert!((samples[2].remaining_percent - 78.06).abs() < 0.001);
        assert_eq!(
            samples[2].resets_at_ms,
            chrono::DateTime::parse_from_rfc3339("2026-08-17T08:31:19.805580Z")
                .ok()
                .map(|value| value.timestamp_millis())
        );
        assert!(samples
            .iter()
            .all(|sample| sample.adapter_id == "kimiwork" && sample.quality == "official_live"));
    }

    #[test]
    fn kimiwork_quota_skips_disabled_and_missing_windows() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-07-25T15:00:00Z")
            .unwrap()
            .timestamp_millis();
        // 5h 窗禁用、无订阅余额 → 只剩 7d 一扇（无 resetTime 则为 None）。
        let json: Value = serde_json::from_str(
            r#"{"ratelimitCode5h": {"ratio": 0.5, "enabled": false},
                "ratelimitCode7d": {"ratio": 0.25, "enabled": true}}"#,
        )
        .unwrap();
        let samples = parse_kimiwork_quota(&json, now);
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].window_key, "seven_day");
        assert_eq!(samples[0].remaining_percent, 75.0);
        assert!(samples[0].resets_at_ms.is_none());
        // 全空 → 空，不编造。
        let json: Value = serde_json::from_str(r#"{"boosterWallets": []}"#).unwrap();
        assert!(parse_kimiwork_quota(&json, now).is_empty());
    }

    /// 打真实 MembershipService 接口的烟测（解析器只能证明"对得上夹具"）。
    /// 需要本机装了 Kimi Work 并已登录。
    #[test]
    #[ignore = "reads the current user's Kimi Work credential and calls the live quota API"]
    fn live_kimiwork_quota_smoke_test() {
        let samples = fetch_kimiwork_quota(Duration::from_secs(15)).expect("fetch kimiwork quota");
        assert!(!samples.is_empty(), "配额响应里没有可用窗口");
        for sample in &samples {
            println!(
                "kimiwork quota: window={} remaining={:.1}% resets_at={:?}",
                sample.window_key, sample.remaining_percent, sample.resets_at_ms
            );
            assert_eq!(sample.adapter_id, "kimiwork");
            assert!((0.0..=100.0).contains(&sample.remaining_percent));
        }
    }

    #[test]
    fn opencode_auth_reads_provider_keys() {
        let raw = r#"{
            "zhipuai-coding-plan": {"type": "api", "key": "glm-secret"},
            "kimi-for-coding": {"type": "api", "key": "sk-kimi-secret"},
            "blank": {"type": "api", "key": "  "}
        }"#;
        let map = parse_provider_key_map(raw);
        assert_eq!(map.get("zhipuai-coding-plan").unwrap(), "glm-secret");
        assert_eq!(map.get("kimi-for-coding").unwrap(), "sk-kimi-secret");
        assert!(!map.contains_key("blank"), "空 key 过滤掉");
    }

    #[test]
    fn first_key_line_takes_leading_nonempty_line() {
        assert_eq!(
            first_key_line("\n  abc123.def456  \ntrailing\n").unwrap(),
            "abc123.def456"
        );
        assert_eq!(
            first_key_line("\u{feff}key-with-bom\n").unwrap(),
            "key-with-bom"
        );
        assert_eq!(first_key_line("   \n\n"), None);
    }

    #[test]
    fn kimi_mixed_provider_config_falls_back_to_its_oauth_credential() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let oauth = dir.path().join("kimi-code.json");
        std::fs::write(
            &config,
            r#"
            [providers."managed:kimi-code"]
            base_url = "https://api.kimi.com/coding/v1"
            api_key = ""
            [providers.opencode-go]
            base_url = "https://opencode.ai/inference/go/openai/v1"
            api_key = "opencode-test-key"
        "#,
        )
        .unwrap();
        std::fs::write(&oauth, r#"{"access_token":"kimi-test-token"}"#).unwrap();
        assert_eq!(
            resolve_kimi_credential_from_paths(&[config], &[oauth]).as_deref(),
            Some("kimi-test-token")
        );
    }

    #[test]
    fn kimi_config_keys_are_scoped_to_the_official_provider() {
        for raw in [
            r#"
                [providers.opencode-go]
                api_key = "other-test-key"
                [providers.kimi-for-coding]
                type = "kimi"
                api_key = "kimi-test-key"
            "#,
            r#"{"providers":{
                "opencode-go":{"api_key":"other-test-key"},
                "managed:kimi-code":{"base_url":"https://api.kimi.com/coding/v1","api_key":"kimi-test-key"}
            }}"#,
        ] {
            assert_eq!(kimi_config_key(raw).as_deref(), Some("kimi-test-key"));
        }
        for raw in [
            r#"[providers.opencode-go]
                api_key = "other-test-key""#,
            r#"[providers.kimi-for-coding]
                base_url = "https://example.com/v1"
                api_key = "other-test-key""#,
            r#"{"providers":{"other":{"api_key":"other-test-key"}}}"#,
            r#"api_key = "unscoped-test-key""#,
        ] {
            assert_eq!(kimi_config_key(raw), None);
        }
    }

    #[test]
    fn extract_scalar_handles_toml_and_json_shapes() {
        let toml = "[providers.kimi-for-coding]\ntype = \"kimi\"\napi_key = \"sk-from-toml\"\n";
        assert_eq!(extract_scalar(toml, "api_key").unwrap(), "sk-from-toml");
        let json = "{ \"api_key\": \"sk-from-json\" }";
        assert_eq!(extract_scalar(json, "api_key").unwrap(), "sk-from-json");
        assert_eq!(extract_scalar("# api_key = \"x\"", "api_key"), None);
    }

    #[test]
    fn qoder_quota_merges_total_and_shared_credits() {
        let json = serde_json::json!({
            "data": {
                "totalQuota": { "quotaSummary": { "used_value": 30, "limit_value": 100, "unit": "credits" } },
                "sharedQuota": { "quotaSummary": { "usedValue": "10", "limitValue": "100" } },
                "next_reset_at": 1_800_000_000_i64
            }
        });
        let samples = parse_qoder_quota(&json);
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].window_key, "credits");
        // (30+10)/(100+100) 已用 20% → 剩余 80%。
        assert!((samples[0].remaining_percent - 80.0).abs() < 1e-9);
        // 秒级时间戳升到毫秒。
        assert_eq!(samples[0].resets_at_ms, Some(1_800_000_000_000));
    }

    #[test]
    fn qoder_cookie_input_accepts_headers_curl_and_bare_values() {
        // 裸值与带前缀的单行。
        assert_eq!(
            normalize_qoder_cookie_input("  a=1; b=2  ").as_deref(),
            Some("a=1; b=2")
        );
        assert_eq!(
            normalize_qoder_cookie_input("Cookie: a=1; b=2").as_deref(),
            Some("a=1; b=2")
        );
        // DevTools「复制请求标头」的整段：挑出 cookie 行，跳过 set-cookie。
        let headers =
            "GET /api HTTP/1.1\nHost: qoder.com.cn\nset-cookie: x=9\ncookie: a=1; b=2\nAccept: */*";
        assert_eq!(
            normalize_qoder_cookie_input(headers).as_deref(),
            Some("a=1; b=2")
        );
        // cURL 两种写法。
        assert_eq!(
            normalize_qoder_cookie_input("curl 'https://qoder.com.cn/api' \\\n  -H 'cookie: a=1; b=2' \\\n  -H 'accept: */*'").as_deref(),
            Some("a=1; b=2")
        );
        assert_eq!(
            normalize_qoder_cookie_input("curl -b 'a=1; b=2' https://qoder.com.cn").as_deref(),
            Some("a=1; b=2")
        );
        // Windows cmd 格式的 cURL（^ 转义、单行）。
        assert_eq!(
            normalize_qoder_cookie_input(
                r#"curl ^"https://qoder.com.cn/api^" -H ^"accept: */*^" -H ^"cookie: a=1; b=2^" -H ^"user-agent: UA^""#
            )
            .as_deref(),
            Some("a=1; b=2")
        );
        // 没有 cookie 头的 cURL：拒绝，不把整条命令当 cookie（实机踩过：
        // 用户右键复制到了不带 cookie 的缓存请求）。
        assert!(normalize_qoder_cookie_input(
            r#"curl ^"https://qoder.com.cn/x^" -H ^"user-agent: Mozilla/5.0 (Win64; x64) AppleWebKit/537.36^""#
        )
        .is_none());
        // 多行但没有 cookie 行：拒绝，不把一坨标头当 cookie。
        assert!(normalize_qoder_cookie_input("Host: x\nAccept: */*").is_none());
        assert!(normalize_qoder_cookie_input("   ").is_none());
    }

    #[test]
    fn workbuddy_encrypted_token_is_distinct_from_missing_and_allows_plain_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = [dir.path().to_owned()];
        let desktop = dir.path().join("workbuddy-desktop.info");
        for raw in [
            "{}",
            r#"{"auth":{"accessToken":" "}}"#,
            r#"{"auth":{"accessToken":{"envelope":"unknown"}}}"#,
            r#"{"auth":{"accessToken":{"$wbEncrypted":1}}}"#,
        ] {
            std::fs::write(&desktop, raw).unwrap();
            let error = resolve_workbuddy_credential(&dirs).err().unwrap();
            assert!(!error.is::<WorkbuddyEncrypted>());
        }
        std::fs::write(
            &desktop,
            r#"{"auth":{"accessToken":{"$wbEncrypted":1,"envelope":"private"}}}"#,
        )
        .unwrap();
        let error = resolve_workbuddy_credential(&dirs).err().unwrap();
        assert!(error.is::<WorkbuddyEncrypted>());
        assert!(!format!("{error:?}").contains("private"));

        std::fs::write(
            dir.path().join("codebuddy.info"),
            r#"{"auth":{"accessToken":"fallback"}}"#,
        )
        .unwrap();
        assert_eq!(
            resolve_workbuddy_credential(&dirs).unwrap().access_token,
            "fallback"
        );
        std::fs::write(&desktop, r#"{"auth":{"accessToken":"desktop"}}"#).unwrap();
        assert_eq!(
            resolve_workbuddy_credential(&dirs).unwrap().access_token,
            "desktop"
        );
    }

    #[test]
    fn workbuddy_quota_sums_cycle_capacity_across_accounts() {
        // 形状取自真机响应（www.codebuddy.cn，2026-07 核对）。
        let json: Value = serde_json::from_str(
            r#"{"code":0,"msg":"OK","data":{"Response":{"Data":{"TotalCount":2,"Accounts":[
                {"PackageName":"个人体验版","Status":0,"CapacityUnit":"credits",
                 "CycleCapacitySize":500,"CycleCapacityRemain":500,"CycleEndTime":"2026-07-31 23:59:59"},
                {"PackageName":"加油包","Status":0,"CapacityUnit":"credits",
                 "CycleCapacitySize":4900,"CycleCapacityRemain":4884,"CycleEndTime":"2026-08-15 23:59:59"}
            ]}}}}"#,
        )
        .unwrap();
        let samples = parse_workbuddy_quota(&json);
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].adapter_id, "workbuddy");
        assert_eq!(samples[0].window_key, "credits");
        // (500+4884)/(500+4900) = 5384/5400 ≈ 99.7%。
        assert!((samples[0].remaining_percent - 5384.0 / 5400.0 * 100.0).abs() < 1e-6);
        // 重置取更近的 CycleEndTime（7-31）。
        assert_eq!(
            samples[0].resets_at_ms,
            parse_cn_datetime_ms("2026-07-31 23:59:59")
        );
    }

    #[test]
    fn workbuddy_quota_without_accounts_yields_nothing() {
        let empty: Value =
            serde_json::from_str(r#"{"code":0,"data":{"Response":{"Data":{"Accounts":[]}}}}"#)
                .unwrap();
        assert!(parse_workbuddy_quota(&empty).is_empty());
        // size 全为 0 的套餐不产出窗口，不伪造 100%。
        let zero: Value = serde_json::from_str(
            r#"{"data":{"Response":{"Data":{"Accounts":[{"CycleCapacitySize":0,"CycleCapacityRemain":0}]}}}}"#,
        )
        .unwrap();
        assert!(parse_workbuddy_quota(&zero).is_empty());
    }

    #[test]
    fn qoder_quota_without_total_summary_yields_nothing() {
        let json = serde_json::json!({ "data": { "sharedQuota": {} } });
        assert!(parse_qoder_quota(&json).is_empty());
        // 负值视为无效，不编造窗口。
        let bad = serde_json::json!({
            "totalQuota": { "quotaSummary": { "used_value": -1, "limit_value": 100 } }
        });
        assert!(parse_qoder_quota(&bad).is_empty());
    }

    #[test]
    fn value_to_ms_normalizes_seconds_and_iso() {
        assert_eq!(
            value_to_ms(&Value::from(1_800_000_000_i64)),
            Some(1_800_000_000_000)
        );
        assert_eq!(
            value_to_ms(&Value::from(1_800_000_000_000_i64)),
            Some(1_800_000_000_000)
        );
        assert_eq!(
            value_to_ms(&Value::from("2026-07-15T00:00:00Z")),
            chrono::DateTime::parse_from_rfc3339("2026-07-15T00:00:00Z")
                .ok()
                .map(|value| value.timestamp_millis())
        );
    }

    /// 参考实现（dsh-opencode-go-quota）的形状，已按真机核验：percent 是已用
    /// 百分比（weekly 故意用字符串数字），resetsAt 是 RFC3339。
    const OPENCODE_GO_RESPONSE: &str = r#"{
        "usage": {
            "rolling": {"percent": 62.5, "resetsAt": "2026-09-20T13:00:00Z"},
            "weekly": {"percent": "41", "resetsAt": "2026-09-27T00:00:00Z"},
            "monthly": {"percent": 12, "resetsAt": "2026-10-01T00:00:00Z"}
        }
    }"#;

    #[test]
    fn opencode_go_quota_maps_three_windows_and_converts_used_to_remaining() {
        let json: Value = serde_json::from_str(OPENCODE_GO_RESPONSE).unwrap();
        let samples = parse_opencode_go_quota(&json);
        assert_eq!(samples.len(), 3);
        // rolling → 5 小时窗：已用 62.5% → 剩余 37.5%。
        assert_eq!(samples[0].window_key, "five_hour");
        assert_eq!(samples[0].remaining_percent, 37.5);
        assert_eq!(
            samples[0].resets_at_ms,
            chrono::DateTime::parse_from_rfc3339("2026-09-20T13:00:00Z")
                .ok()
                .map(|value| value.timestamp_millis())
        );
        // weekly → 每周：字符串数字同样解析。
        assert_eq!(samples[1].window_key, "seven_day");
        assert_eq!(samples[1].remaining_percent, 59.0);
        // monthly → 月度周期。
        assert_eq!(samples[2].window_key, "monthly_cycle");
        assert_eq!(samples[2].remaining_percent, 88.0);
        assert!(samples
            .iter()
            .all(|sample| sample.adapter_id == "opencode" && sample.quality == "official_live"));
    }

    #[test]
    fn opencode_go_quota_skips_missing_windows_without_inventing_them() {
        let json: Value = serde_json::from_str(
            r#"{"usage": {"rolling": {"percent": 10}, "weekly": {"percent": 20}}}"#,
        )
        .unwrap();
        let samples = parse_opencode_go_quota(&json);
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].window_key, "five_hour");
        assert_eq!(samples[1].window_key, "seven_day");
        assert!(samples[0].resets_at_ms.is_none(), "缺 resetsAt 时为 None");
    }

    #[test]
    fn opencode_go_quota_clamps_out_of_range_percent() {
        let json: Value = serde_json::from_str(
            r#"{"usage": {"rolling": {"percent": 105}, "weekly": {"percent": -5}}}"#,
        )
        .unwrap();
        let samples = parse_opencode_go_quota(&json);
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].remaining_percent, 0.0);
        assert_eq!(samples[1].remaining_percent, 100.0);
    }

    #[test]
    fn opencode_go_quota_empty_without_usage() {
        let json: Value = serde_json::from_str(r#"{"error": "unauthorized"}"#).unwrap();
        assert!(parse_opencode_go_quota(&json).is_empty());
        // usage 存在但窗口的 percent 都解析不了：不编造窗口。
        let json: Value =
            serde_json::from_str(r#"{"usage": {"rolling": {"resetsAt": "2026-09-20T00:00:00Z"}}}"#)
                .unwrap();
        assert!(parse_opencode_go_quota(&json).is_empty());
    }

    /// 打真实 OpenCode Go 接口的烟测（解析器只能证明"对得上夹具"；形状未经真机
    /// 核验，接口形状漂移只有它能发现）。需要 OPENCODE_GO_API_KEY 或 OpenCode
    /// auth.json 里有 opencode-go 的 key。
    #[test]
    #[ignore = "reads local OpenCode Go credentials and calls the live quota API"]
    fn live_opencode_go_quota_smoke_test() {
        let samples =
            fetch_opencode_go_quota(Duration::from_secs(15)).expect("fetch opencode go quota");
        assert!(!samples.is_empty(), "配额响应里没有可用窗口");
        for sample in &samples {
            println!(
                "opencode go quota: window={} remaining={:.1}% resets_at={:?}",
                sample.window_key, sample.remaining_percent, sample.resets_at_ms
            );
            assert_eq!(sample.adapter_id, "opencode");
            assert!((0.0..=100.0).contains(&sample.remaining_percent));
        }
    }

    /// 官方文档的示例响应（api.deepseek.com/user/balance）：金额是字符串，
    /// CNY + USD 两个币种各出一个窗口。
    const DEEPSEEK_DOC_RESPONSE: &str = r#"{
        "is_available": true,
        "balance_infos": [
            {"currency": "CNY", "total_balance": "110.00", "granted_balance": "10.00", "topped_up_balance": "100.00"},
            {"currency": "USD", "total_balance": "5.50", "granted_balance": "0.50", "topped_up_balance": "5.00"}
        ]
    }"#;

    #[test]
    fn deepseek_quota_reads_the_documented_shape_with_currency_window_keys() {
        let json: Value = serde_json::from_str(DEEPSEEK_DOC_RESPONSE).unwrap();
        let samples = parse_deepseek_quota(&json);
        assert_eq!(samples.len(), 2);
        // window_key 携带币种（小写）；金额直接存进 remaining_percent，不 clamp
        // ——110 元就该显示 110，不是被截断到 100。
        assert_eq!(samples[0].window_key, "balance_cny");
        assert_eq!(samples[0].remaining_percent, 110.0);
        assert_eq!(samples[1].window_key, "balance_usd");
        assert_eq!(samples[1].remaining_percent, 5.5);
        assert!(samples.iter().all(|sample| {
            sample.adapter_id == "deepseek"
                && sample.quality == "official_live"
                && sample.resets_at_ms.is_none()
        }));
    }

    #[test]
    fn deepseek_quota_skips_invalid_balances_without_inventing_them() {
        // 非数字与负数条目跳过，有效条目照常出窗口。
        let json: Value = serde_json::from_str(
            r#"{"balance_infos": [
                {"currency": "CNY", "total_balance": "abc"},
                {"currency": "USD", "total_balance": "-5.00"},
                {"currency": "EUR", "total_balance": "3.25"}
            ]}"#,
        )
        .unwrap();
        let samples = parse_deepseek_quota(&json);
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].window_key, "balance_eur");
        // 全部无效 → 空，上层报"缺少可用窗口"。
        let json: Value = serde_json::from_str(
            r#"{"balance_infos": [{"currency": "CNY", "total_balance": "abc"}]}"#,
        )
        .unwrap();
        assert!(parse_deepseek_quota(&json).is_empty());
    }

    #[test]
    fn deepseek_quota_empty_without_balance_infos() {
        let json: Value = serde_json::from_str(r#"{"is_available": true}"#).unwrap();
        assert!(parse_deepseek_quota(&json).is_empty());
        let json: Value = serde_json::from_str(r#"{"balance_infos": []}"#).unwrap();
        assert!(parse_deepseek_quota(&json).is_empty());
    }

    /// 打真实 DeepSeek 余额接口的烟测。需要 DEEPSEEK_API_KEY 或 OpenCode/pi
    /// auth.json 里有 deepseek 的 key。
    #[test]
    fn deepseek_key_file_replaces_and_clears_the_configured_key() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deepseek-api-key.txt");
        write_deepseek_key_file(&path, Some("first-key")).unwrap();
        write_deepseek_key_file(&path, Some("second-key")).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second-key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        write_deepseek_key_file(&path, None).unwrap();
        write_deepseek_key_file(&path, None).unwrap();
        assert!(!path.exists());
    }

    #[test]
    #[ignore = "reads local DeepSeek credentials and calls the live balance API"]
    fn live_deepseek_quota_smoke_test() {
        let samples = fetch_deepseek_quota(Duration::from_secs(15)).expect("fetch deepseek quota");
        assert!(!samples.is_empty(), "余额响应里没有可用窗口");
        for sample in &samples {
            println!(
                "deepseek balance: window={} amount={:.2}",
                sample.window_key, sample.remaining_percent
            );
            assert_eq!(sample.adapter_id, "deepseek");
            assert!(sample.window_key.starts_with("balance_"));
            assert!(sample.remaining_percent >= 0.0, "余额是金额，可能超过 100");
        }
    }

    #[test]
    fn http_agent_post_succeeds_after_server_closes_previous_connection() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut req = Vec::new();
                let mut buf = [0_u8; 256];
                let mut expected_total = None;
                loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                    if expected_total.is_none() {
                        if let Some(header_end) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&req[..header_end]);
                            let content_len = headers
                                .lines()
                                .find_map(|line| {
                                    let (k, v) = line.split_once(':')?;
                                    k.trim()
                                        .eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            expected_total = Some(header_end + 4 + content_len);
                        }
                    }
                    if expected_total.is_some_and(|total| req.len() >= total) {
                        break;
                    }
                }
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}")
                    .unwrap();
                let _ = stream.flush();
                // 模拟服务端在完整消费请求并响应后立即关闭连接（不发 Connection: close 头，如同 keep-alive 空闲超时断开）。
                drop(stream);
            }
        });

        let agent = http_agent(Duration::from_secs(3));
        let url = format!("http://{addr}/rpc");
        for _ in 0..2 {
            let response = agent
                .post(&url)
                .set("Content-Type", "application/json")
                .send_string("{}")
                .expect("POST should not reuse a server-closed idle socket");
            assert_eq!(response.status(), 200);
            assert_eq!(response.into_string().unwrap(), "{}");
        }
        server.join().unwrap();
    }
}
