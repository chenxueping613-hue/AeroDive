pub mod gemini;
pub mod ollama;
pub mod openai;
pub mod prompt;

use crate::config::{AppConfig, ModelEndpointConfig};
use crate::providers::prompt::GroundingPoint;
use crate::types::AgentDecision;
use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// 单次任务的全局模型调用预算计数（统一覆盖主规划线路、全部 Failover 备线以及 System 1 Grounding 定位请求）
#[derive(Debug, Clone)]
pub struct ApiBudget {
    max_calls: usize, // 0 表示不限制
    used: Arc<AtomicUsize>,
}

impl ApiBudget {
    pub fn new(max_calls: usize) -> Self {
        Self {
            max_calls,
            used: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// 原子预留 1 次模型 API 调用额度；达到上限时返回 false，阻止任何额外主/备/Grounding 派发
    pub fn try_consume(&self) -> bool {
        if self.max_calls == 0 {
            self.used.fetch_add(1, Ordering::SeqCst);
            return true;
        }
        let mut cur = self.used.load(Ordering::SeqCst);
        loop {
            if cur >= self.max_calls {
                return false;
            }
            match self
                .used
                .compare_exchange_weak(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    pub fn is_exhausted(&self) -> bool {
        self.max_calls > 0 && self.used.load(Ordering::SeqCst) >= self.max_calls
    }

    pub fn used(&self) -> usize {
        self.used.load(Ordering::SeqCst)
    }

    pub fn max_calls(&self) -> usize {
        self.max_calls
    }

    /// D09: 统一在每一次真实 HTTP 请求发送前原子扣减 1 次预算额度（覆盖主线、备线、视觉降级纯文本与 Grounding）；
    /// 保证内部记账严格等于实际外发 HTTP 次数，超额请求在发送前被硬拦截！
    pub fn consume_or_err(&self, context: &str) -> Result<()> {
        if self.try_consume() {
            Ok(())
        } else {
            Err(anyhow!(
                "触发单任务 API 预算熔断（已达 {} 次调用上限，已阻止发送{}请求）",
                self.max_calls,
                context
            ))
        }
    }
}

static SHARED_HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

pub(crate) fn endpoint_post(raw: &str, field: &str) -> Result<reqwest::RequestBuilder> {
    let url = crate::config::checked_endpoint(raw, field)?;
    if url.scheme() == "https" {
        return Ok(shared_http_client().post(url));
    }
    // Keep loopback traffic local even with HTTP_PROXY configured.
    static LOCAL: OnceLock<reqwest::Client> = OnceLock::new();
    let client = LOCAL.get_or_init(|| {
        reqwest::Client::builder()
            .no_proxy()
            .resolve_to_addrs("localhost", &[
                ([127, 0, 0, 1], 0).into(),
                (std::net::Ipv6Addr::LOCALHOST, 0).into(),
            ])
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("loopback HTTP client")
    });
    Ok(client.post(url))
}


/// 全局复用的长生命周期 HTTP 客户端（保持连接池、HTTP/2 与 SChannel TLS 会话复用，避免每次请求重握手）
/// D11: 显式禁用 HTTP 自动重定向（Policy::none），既杜绝 307/308 静默触发第 2 次 POST 突破 API 预算，
/// 也防止携带 Bearer / x-goog-api-key 密钥的模型请求被跳转到非预期目标地址（模型接口需配置最终 URL）。
pub fn shared_http_client() -> &'static reqwest::Client {
    SHARED_HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(8)
            .tcp_keepalive(Duration::from_secs(30))
            .build()
            .expect("初始化全局 reqwest::Client 失败")
    })
}

/// 统一多模态规划与定位路由客户端（除 Anthropic 外支持其他任意模型，支持多备线 Failover + Per-Endpoint 冷却退避 + 双模型协同）
pub struct ProviderRouter {
    planner_cfg: ModelEndpointConfig,
    planner_fallbacks: Vec<ModelEndpointConfig>,
    grounding_cfg: Option<ModelEndpointConfig>,
    cooldowns: Mutex<HashMap<String, Instant>>,
}

impl ProviderRouter {
    pub fn from_config(cfg: &AppConfig) -> Self {
        let grounding_cfg = if cfg.grounding.enabled {
            Some(cfg.grounding.as_endpoint())
        } else {
            None
        };
        Self {
            planner_cfg: cfg.planner.clone(),
            planner_fallbacks: cfg.planner_fallback.clone(),
            grounding_cfg,
            cooldowns: Mutex::new(HashMap::new()),
        }
    }

    fn endpoint_key(ep: &ModelEndpointConfig) -> String {
        format!("{}:{}:{}", ep.provider, ep.model, ep.base_url)
    }

    fn is_in_cooldown(&self, key: &str) -> bool {
        let guard = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(key).map(|&until| Instant::now() < until).unwrap_or(false)
    }

    fn mark_cooldown(&self, key: String, err_msg: &str) {
        let low = err_msg.to_lowercase();
        // 401/403/404 等配置/鉴权类永久性错误冷却 120s；429/5xx/超时短冷却 20s
        let secs = if low.contains("401")
            || low.contains("403")
            || low.contains("404")
            || low.contains("invalid_api_key")
            || low.contains("model_not_found")
        {
            120
        } else {
            20
        };
        let mut guard = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(key, Instant::now() + Duration::from_secs(secs));
    }

    pub fn planner_summary(&self) -> String {
        if self.planner_fallbacks.is_empty() {
            format!("{}:{}", self.planner_cfg.provider, self.planner_cfg.model)
        } else {
            format!(
                "{}:{} (+{}备线)",
                self.planner_cfg.provider,
                self.planner_cfg.model,
                self.planner_fallbacks.len()
            )
        }
    }

    pub fn grounding_summary(&self) -> Option<String> {
        self.grounding_cfg
            .as_ref()
            .map(|g| format!("{}:{}", g.provider, g.model))
    }

    /// 调用主规划大脑生成一步或一批宏动作；
    /// 自动跳过冷却中的失效主线直奔健康备线，若全部线路都在冷却中则兜底全量重试一次。
    pub async fn plan(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        jpeg_bytes: &[u8],
    ) -> Result<AgentDecision> {
        self.plan_with_budget(system_prompt, user_prompt, jpeg_bytes, None)
            .await
    }

    /// 带全局 API 调用预算约束的规划派发（D06 & D09）：
    /// 预算扣减下沉至每一次真实 HTTP 请求发送前（含视觉拒收后的纯文本降级请求），
    /// 保证内部记账严格等于实际 HTTP 请求次数，预算耗尽立刻熔断绝不派发后续备线或降级请求！
    pub async fn plan_with_budget(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        jpeg_bytes: &[u8],
        budget: Option<&ApiBudget>,
    ) -> Result<AgentDecision> {
        let all: Vec<&ModelEndpointConfig> = std::iter::once(&self.planner_cfg)
            .chain(self.planner_fallbacks.iter())
            .collect();

        let active: Vec<&ModelEndpointConfig> = all
            .iter()
            .copied()
            .filter(|ep| !self.is_in_cooldown(&Self::endpoint_key(ep)))
            .collect();
        let candidates = if active.is_empty() { all } else { active };

        let mut last_err = None;
        let mut budget_hit = false;
        for (idx, ep) in candidates.iter().enumerate() {
            // 先校验禁止 Claude/Anthropic 安全策略，命中策略拒绝直接硬报错且不消耗调用预算
            reject_if_anthropic(ep)?;

            if let Some(b) = budget {
                if b.is_exhausted() {
                    budget_hit = true;
                    tracing::warn!(
                        "触发单任务 API 预算熔断（已达 {} 次调用上限），停止派发备线 {}:{}",
                        b.max_calls(),
                        ep.provider,
                        ep.model
                    );
                    break;
                }
            }

            let ep_key = Self::endpoint_key(ep);
            match dispatch_vision_with_budget(ep, system_prompt, user_prompt, jpeg_bytes, budget).await
            {
                Ok(raw) => match prompt::parse_decision_json(&raw) {
                    Ok(dec) => {
                        if idx > 0 || ep_key != Self::endpoint_key(&self.planner_cfg) {
                            tracing::info!(
                                "Failover 成功：使用备用模型 {}:{}",
                                ep.provider,
                                ep.model
                            );
                        }
                        return Ok(dec);
                    }
                    Err(e) => {
                        tracing::warn!("模型 {}:{} JSON 解析失败，尝试备线: {e}", ep.provider, ep.model);
                        last_err = Some(e);
                    }
                },
                Err(e) => {
                    let msg = e.to_string();
                    // 安全策略拦截（如误配 Claude）或 API 预算熔断绝不静默跳过，也不污染冷却状态
                    if msg.contains("安全策略拒绝") || msg.contains("API 预算熔断") {
                        return Err(e);
                    }
                    self.mark_cooldown(ep_key, &msg);
                    tracing::warn!("模型 {}:{} 调用失败（已进入冷却），尝试备线: {e}", ep.provider, ep.model);
                    last_err = Some(e);
                }
            }
        }
        if budget_hit {
            let max_c = budget.map(|b| b.max_calls()).unwrap_or(0);
            if let Some(prev) = last_err {
                return Err(anyhow!(
                    "触发单任务 API 预算熔断（已达 {max_c} 次调用上限，已阻止备线继续派发；此前错误: {prev}）"
                ));
            }
            return Err(anyhow!(
                "触发单任务 API 预算熔断（已达 {max_c} 次调用上限），已安全停机"
            ));
        }
        Err(last_err.unwrap_or_else(|| anyhow!("所有主备模型均调用失败")))
    }

    /// 调用可选的 System 1 视觉定位小模型，将语义描述转为精确 0..1000 坐标
    pub async fn locate(&self, target: &str, jpeg_bytes: &[u8]) -> Result<Option<(f32, f32)>> {
        self.locate_with_budget(target, jpeg_bytes, None).await
    }

    /// 带全局 API 调用预算约束的 System 1 视觉定位调用（D06 & D09）
    pub async fn locate_with_budget(
        &self,
        target: &str,
        jpeg_bytes: &[u8],
        budget: Option<&ApiBudget>,
    ) -> Result<Option<(f32, f32)>> {
        let Some(ref gcfg) = self.grounding_cfg else {
            return Ok(None);
        };
        reject_if_anthropic(gcfg)?;
        if let Some(b) = budget {
            if b.is_exhausted() {
                return Err(anyhow!(
                    "触发单任务 API 预算熔断（已达 {} 次调用上限），已禁止继续派发 Grounding 定位请求",
                    b.max_calls()
                ));
            }
        }
        let sys = "你是精准的 Windows GUI 视觉定位专家，只返回坐标 JSON。";
        let usr = prompt::build_grounding_prompt(target);
        let raw = dispatch_vision_with_budget(gcfg, sys, &usr, jpeg_bytes, budget).await?;
        let pt: GroundingPoint = prompt::parse_grounding_json(&raw)?;
        if pt.found && pt.confidence >= 0.2 {
            Ok(Some((pt.x.clamp(0.0, 1000.0), pt.y.clamp(0.0, 1000.0))))
        } else {
            Ok(None)
        }
    }
}

/// 全局强制拦截策略：全面禁止任何途径调用 Anthropic / Claude 系列模型（含 OpenRouter、中转站与别名）
/// 对 `anthropic` / `claude` 实施全串硬拦截；对 `sonnet` / `opus` / `haiku` 采用词元级识别，既拦别名又避免误伤 `opus-mt` 等无关开源模型
pub fn assert_not_claude_or_anthropic(provider: &str, model: &str, base_url: &str) -> Result<()> {
    let p = provider.trim().to_lowercase();
    let m = model.trim().to_lowercase();
    let u = base_url.trim().to_lowercase();

    let reject = || {
        Err(anyhow!(
            "安全策略拒绝：AeroDive 已全面禁止使用 Claude / Anthropic 系列模型 (provider=\"{provider}\", model=\"{model}\")。请改用 OpenAI、Gemini、Qwen、DeepSeek、GLM、Kimi、Doubao、Grok、Mistral、Ollama 等其他任意模型。"
        ))
    };

    if p.contains("anthropic")
        || p.contains("claude")
        || m.contains("anthropic")
        || m.contains("claude")
        || u.contains("anthropic")
        || u.contains("claude")
    {
        return reject();
    }

    let has_claude_family_alias = |s: &str| -> bool {
        // 豁免知名非 Claude 开源翻译/音频模型（如 Helsinki-NLP/opus-mt-*）
        if s.contains("opus-mt") || s.contains("opus_mt") || s.contains("helsinki-nlp/opus") {
            return false;
        }
        s.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|tok| matches!(tok, "sonnet" | "opus" | "haiku"))
    };

    if has_claude_family_alias(&p) || has_claude_family_alias(&m) || has_claude_family_alias(&u) {
        return reject();
    }
    Ok(())
}

fn reject_if_anthropic(cfg: &ModelEndpointConfig) -> Result<()> {
    assert_not_claude_or_anthropic(&cfg.provider, &cfg.model, &cfg.base_url)
}

async fn dispatch_vision_with_budget(
    cfg: &ModelEndpointConfig,
    system_prompt: &str,
    user_prompt: &str,
    jpeg_bytes: &[u8],
    budget: Option<&ApiBudget>,
) -> Result<String> {
    reject_if_anthropic(cfg)?;

    match cfg.provider.to_lowercase().as_str() {
        "gemini" | "google" => {
            gemini::generate_vision_with_budget(cfg, system_prompt, user_prompt, jpeg_bytes, budget)
                .await
        }
        "ollama" => {
            ollama::chat_vision_with_budget(cfg, system_prompt, user_prompt, jpeg_bytes, budget)
                .await
        }
        // 其余任何厂商或自定义中转站（OpenAI / OpenRouter / DeepSeek / Qwen / GLM / Kimi / Doubao /
        // SiliconFlow / Grok / Groq / Mistral / LM Studio / vLLM / SGLang / llama.cpp / custom）
        // 统一走通用 OpenAI 兼容协议，并支持非视觉纯文本模型自动降级为 UIA 控件树操控！
        _ => {
            openai::chat_vision_with_budget(cfg, system_prompt, user_prompt, jpeg_bytes, budget)
                .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reject_anthropic_and_allow_others() {
        let mut cfg = ModelEndpointConfig { provider: "anthropic".into(), ..Default::default() };
        assert!(reject_if_anthropic(&cfg).is_err());

        cfg.provider = "openrouter".into();
        cfg.model = "anthropic/claude-sonnet-4".into();
        assert!(reject_if_anthropic(&cfg).is_err());

        cfg.provider = "custom".into();
        cfg.model = "my-opus-proxy".into();
        assert!(reject_if_anthropic(&cfg).is_err());

        cfg.provider = "qwen".into();
        cfg.model = "qwen-vl-max".into();
        assert!(reject_if_anthropic(&cfg).is_ok());

        cfg.provider = "my_custom_gateway".into();
        cfg.model = "any-model-v1".into();
        assert!(reject_if_anthropic(&cfg).is_ok());

        // 知名开源翻译模型 opus-mt 不应被误伤，而所有 Claude 别名依旧拦截
        cfg.provider = "custom".into();
        cfg.model = "Helsinki-NLP/opus-mt-zh-en".into();
        assert!(reject_if_anthropic(&cfg).is_ok());

        cfg.model = "3.5-sonnet".into();
        assert!(reject_if_anthropic(&cfg).is_err());

        cfg.model = "haiku-4".into();
        assert!(reject_if_anthropic(&cfg).is_err());
    }

    #[tokio::test]
    async fn test_d06_api_budget_blocks_fallback_and_grounding_after_limit() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind local mock");
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        let srv = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"error":{"message":"simulated upstream failure"}}"#;
                let resp = format!(
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let mut app_cfg = AppConfig::default();
        app_cfg.planner.provider = "custom".into();
        app_cfg.planner.model = "primary-test".into();
        app_cfg.planner.base_url = format!("http://{addr}/v1");
        app_cfg.planner.api_key = "test-key".into();
        app_cfg.planner.timeout_secs = 5;

        let mut fb = app_cfg.planner.clone();
        fb.model = "fallback-test".into();
        app_cfg.planner_fallback = vec![fb];

        app_cfg.grounding.enabled = true;
        app_cfg.grounding.provider = "custom".into();
        app_cfg.grounding.model = "grounding-test".into();
        app_cfg.grounding.base_url = format!("http://{addr}/v1");
        app_cfg.grounding.api_key = "test-key".into();
        app_cfg.grounding.timeout_secs = 5;

        let router = ProviderRouter::from_config(&app_cfg);
        let budget = ApiBudget::new(1);

        // 预算=1 且主线失败时，绝不能再派发备线请求！
        let err = router
            .plan_with_budget("sys", "usr", b"img", Some(&budget))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("API 预算熔断"),
            "主线失败达预算上限后应触发 API 预算熔断，实际: {err}"
        );
        assert_eq!(budget.used(), 1);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "预算为 1 时主线失败后绝不能继续派发备线（实际收到 {} 次请求）",
            hits.load(Ordering::SeqCst)
        );

        // 预算耗尽后，Grounding 定位小模型也必须被拦截，不能再发第 2 次 HTTP 请求！
        let g_err = router
            .locate_with_budget("保存", b"img", Some(&budget))
            .await
            .unwrap_err();
        assert!(g_err.to_string().contains("API 预算熔断"));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        srv.abort();
    }

    #[tokio::test]
    async fn test_d09_vision_text_fallback_consumes_exact_http_budget() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn drain_http(sock: &mut tokio::net::TcpStream) -> String {
            let mut buf = Vec::with_capacity(8192);
            let mut tmp = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            while let Ok(n) = sock.read(&mut tmp).await {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let hdr = String::from_utf8_lossy(&buf[..pos]);
                        for line in hdr.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(hend) = header_end {
                    if buf.len() >= hend + content_len {
                        break;
                    }
                }
            }
            String::from_utf8_lossy(&buf).to_string()
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind local mock");
        let addr = listener.local_addr().unwrap();
        let http_count = Arc::new(AtomicUsize::new(0));
        let http_count_srv = Arc::clone(&http_count);

        // 模拟真实纯文本模型行为：带 image_url 的视觉请求返回 400 vision not supported；纯文本降级请求返回 200 合法决策
        let srv = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                http_count_srv.fetch_add(1, Ordering::SeqCst);
                let req_str = drain_http(&mut sock).await;
                let (status_line, body) = if req_str.contains("image_url") {
                    (
                        "HTTP/1.1 400 Bad Request",
                        r#"{"error":{"message":"This model does not support vision image_url input"}}"#
                            .to_string(),
                    )
                } else {
                    let dec = serde_json::json!({
                        "thought": "text fallback ok",
                        "status_label": "done",
                        "actions": [{ "type": "done", "summary": "ok" }]
                    });
                    (
                        "HTTP/1.1 200 OK",
                        serde_json::json!({
                            "choices": [{ "message": { "content": dec.to_string() } }]
                        })
                        .to_string(),
                    )
                };
                let resp = format!(
                    "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let mut app_cfg = AppConfig::default();
        app_cfg.planner.provider = "custom".into();
        app_cfg.planner.model = "text-only-mock".into();
        app_cfg.planner.base_url = format!("http://{addr}/v1");
        app_cfg.planner.api_key = "test-key".into();
        app_cfg.planner.timeout_secs = 5;

        let router = ProviderRouter::from_config(&app_cfg);

        // 场景 A：上限=1，视觉请求收到 400 拒图后，纯文本降级请求必须在发送前被预算熔断拦截！
        let budget1 = ApiBudget::new(1);
        let err1 = router
            .plan_with_budget("sys", "usr", b"img", Some(&budget1))
            .await
            .unwrap_err();
        assert!(
            err1.to_string().contains("API 预算熔断"),
            "上限=1 时纯文本降级必须触发 API 预算熔断，实际: {err1}"
        );
        assert_eq!(budget1.used(), 1, "上限=1 时内部记账必须为 1");
        assert_eq!(
            http_count.load(Ordering::SeqCst),
            1,
            "上限=1 时实际 HTTP 请求数必须严格为 1，绝不能发出第 2 次降级请求"
        );

        // 场景 B：上限=2，视觉请求（第1次）+ 纯文本降级请求（第2次）应准确记账为 2 次并耗尽预算！
        http_count.store(0, Ordering::SeqCst);
        let budget2 = ApiBudget::new(2);
        let dec2 = router
            .plan_with_budget("sys", "usr", b"img", Some(&budget2))
            .await
            .expect("上限=2 时视觉请求 + 纯文本降级应成功完成");
        assert_eq!(dec2.actions.len(), 1);
        assert_eq!(budget2.used(), 2, "上限=2 时内部记账必须准确为 2（视觉 + 降级）");
        assert!(budget2.is_exhausted(), "上限=2 用完 2 次真实 HTTP 后预算必须已耗尽");
        assert_eq!(http_count.load(Ordering::SeqCst), 2);

        // 预算耗尽后再调用必须 0 次 HTTP 外发
        let err3 = router
            .plan_with_budget("sys", "usr", b"img", Some(&budget2))
            .await
            .unwrap_err();
        assert!(err3.to_string().contains("API 预算熔断"));
        assert_eq!(http_count.load(Ordering::SeqCst), 2);

        srv.abort();
    }

    #[tokio::test]
    async fn test_d11_http_redirect_307_308_never_follows_or_exceeds_budget() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        for redirect_code in [307u16, 308u16] {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind redirect mock");
            let addr = listener.local_addr().unwrap();
            let http_hits = Arc::new(AtomicUsize::new(0));
            let hits_srv = Arc::clone(&http_hits);

            let srv = tokio::spawn(async move {
                for _ in 0..4 {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        break;
                    };
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let loc = format!("http://{addr}/v1/redirected-target");
                    let resp = format!(
                        "HTTP/1.1 {redirect_code} Temporary Redirect\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            });

            let mut app_cfg = AppConfig::default();
            app_cfg.planner.provider = "custom".into();
            app_cfg.planner.model = "redirect-mock".into();
            app_cfg.planner.base_url = format!("http://{addr}/v1");
            app_cfg.planner.api_key = "test-key".into();
            app_cfg.planner.timeout_secs = 5;

            let router = ProviderRouter::from_config(&app_cfg);
            let budget = ApiBudget::new(1);
            let err = router
                .plan_with_budget("sys", "usr", b"img", Some(&budget))
                .await
                .unwrap_err();

            assert!(
                err.to_string().contains(&redirect_code.to_string())
                    || err.to_string().contains("重定向"),
                "遇到 HTTP {redirect_code} 应明确报错且不自动跳转，实际: {err}"
            );
            assert_eq!(budget.used(), 1, "内部记账必须为 1");
            assert_eq!(
                http_hits.load(Ordering::SeqCst),
                1,
                "遇到 HTTP {redirect_code} 时绝不能自动跟随发送第 2 次 POST（实际收到 {} 次）",
                http_hits.load(Ordering::SeqCst)
            );
            srv.abort();
        }
    }
}
