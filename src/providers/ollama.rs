use crate::config::ModelEndpointConfig;
use anyhow::{anyhow, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::time::Duration;

/// 本地 Ollama 原生 `/api/chat` 多模态视觉接口（零云端数据出境）
pub async fn chat_vision(
    cfg: &ModelEndpointConfig,
    system_prompt: &str,
    user_prompt: &str,
    jpeg_bytes: &[u8],
) -> Result<String> {
    chat_vision_with_budget(cfg, system_prompt, user_prompt, jpeg_bytes, None).await
}

/// 带真实 HTTP 级 API 预算扣减的 Ollama 视觉接口（D09）
pub async fn chat_vision_with_budget(
    cfg: &ModelEndpointConfig,
    system_prompt: &str,
    user_prompt: &str,
    jpeg_bytes: &[u8],
    budget: Option<&crate::providers::ApiBudget>,
) -> Result<String> {
    let base = cfg.resolved_base_url();
    let url = format!("{base}/api/chat");
    let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg_bytes);

    let body = json!({
        "model": cfg.model,
        "stream": false,
        "format": "json",
        "options": {
            "temperature": cfg.temperature,
            "num_predict": cfg.max_tokens
        },
        "messages": [
            {
                "role": "system",
                "content": system_prompt
            },
            {
                "role": "user",
                "content": user_prompt,
                "images": [b64]
            }
        ]
    });

    if let Some(b) = budget {
        b.consume_or_err("Ollama 视觉 HTTP ")?;
    }
    let client = crate::providers::shared_http_client();
    let resp = client
        .post(&url)
        .timeout(Duration::from_secs(cfg.timeout_secs.max(15)))
        .json(&body)
        .send()
        .await
        .with_context(|| format!("连接本地 Ollama 服务失败 ({url})，请确认已启动 `ollama serve`"))?;

    let status = resp.status();
    if status.is_redirection() {
        let loc = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("<unknown>");
        return Err(anyhow!(
            "Ollama 返回 HTTP 重定向 {status} (-> {loc})：已禁用自动重定向，请将 base_url 配置为最终接口地址"
        ));
    }
    let text = resp.text().await?;
    if !status.is_success() {
        return Err(anyhow!("Ollama 返回错误 {status}: {text}"));
    }

    let val: Value = serde_json::from_str(&text)?;
    let content = val["message"]["content"]
        .as_str()
        .ok_or_else(|| anyhow!("Ollama 响应缺少 message.content: {text}"))?;
    Ok(content.to_string())
}
