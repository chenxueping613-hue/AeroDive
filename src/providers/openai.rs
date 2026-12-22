use crate::config::ModelEndpointConfig;
use anyhow::{anyhow, Context, Result};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

/// OpenAI 兼容多模态视觉接口（覆盖 OpenAI / OpenRouter / DeepSeek / LM Studio / vLLM / 常见中转站）
pub async fn chat_vision(
    cfg: &ModelEndpointConfig,
    system_prompt: &str,
    user_prompt: &str,
    jpeg_bytes: &[u8],
) -> Result<String> {
    chat_vision_with_budget(cfg, system_prompt, user_prompt, jpeg_bytes, None).await
}

/// 带真实 HTTP 级 API 预算扣减的 OpenAI 兼容多模态接口（D09）：
/// 首次视觉请求与拒图后的纯文本降级请求在各自真正发出 HTTP 之前均原子扣减 1 次预算，
/// 彻底杜绝内部记账 1 次却实际发出 2 次 HTTP 请求的预算穿透。
pub async fn chat_vision_with_budget(
    cfg: &ModelEndpointConfig,
    system_prompt: &str,
    user_prompt: &str,
    jpeg_bytes: &[u8],
    budget: Option<&crate::providers::ApiBudget>,
) -> Result<String> {
    let base = cfg.resolved_base_url();
    let url = format!("{base}/chat/completions");
    let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg_bytes);
    let data_url = format!("data:image/jpeg;base64,{b64}");

    let body = json!({
        "model": cfg.model,
        "temperature": cfg.temperature,
        "max_tokens": cfg.max_tokens,
        "messages": [
            {
                "role": "system",
                "content": system_prompt
            },
            {
                "role": "user",
                "content": [
                    { "type": "text", "text": user_prompt },
                    {
                        "type": "image_url",
                        "image_url": {
                            "url": data_url,
                            "detail": "high"
                        }
                    }
                ]
            }
        ]
    });

    let client = crate::providers::shared_http_client();
    let timeout = Duration::from_secs(cfg.timeout_secs.max(10));

    let mut req = client.post(&url).timeout(timeout).json(&body);
    if let Some(key) = cfg.resolved_api_key() {
        req = req.bearer_auth(key);
    }
    if cfg.provider.eq_ignore_ascii_case("openrouter") {
        req = req
            .header("HTTP-Referer", "https://github.com/aerodive")
            .header("X-Title", "AeroDive");
    }

    if let Some(b) = budget {
        b.consume_or_err("视觉模型 HTTP ")?;
    }
    let resp = req
        .send()
        .await
        .with_context(|| format!("请求 OpenAI 兼容接口失败: {url}"))?;
    let status = resp.status();
    if status.is_redirection() {
        let loc = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("<unknown>");
        return Err(anyhow!(
            "模型接口返回 HTTP 重定向 {status} (-> {loc})：为确保 API 预算精确与密钥安全已禁用自动重定向，请直接将 base_url 配置为最终接口地址"
        ));
    }
    let text = resp.text().await?;
    if !status.is_success() {
        // 若所选模型是纯文本模型（不支持 image_url），自动无缝降级为基于 UIA 控件树的纯文本请求（同样计入 API 预算）！
        let low = text.to_lowercase();
        let image_rejected = status.as_u16() == 400
            && (low.contains("image")
                || low.contains("vision")
                || low.contains("multimodal")
                || low.contains("content must be a string"));
        if image_rejected {
            tracing::warn!(
                "模型 {} 不支持图像输入，自动降级为纯 Windows UIA 控件树模式继续执行",
                cfg.model
            );
            return chat_text_fallback(
                client,
                cfg,
                &url,
                timeout,
                system_prompt,
                user_prompt,
                budget,
            )
            .await;
        }
        return Err(anyhow!("模型接口返回错误 {status}: {text}"));
    }

    extract_openai_content(&text)
}

async fn chat_text_fallback(
    client: &reqwest::Client,
    cfg: &ModelEndpointConfig,
    url: &str,
    timeout: Duration,
    system_prompt: &str,
    user_prompt: &str,
    budget: Option<&crate::providers::ApiBudget>,
) -> Result<String> {
    if let Some(b) = budget {
        b.consume_or_err("纯文本降级 HTTP ")?;
    }
    let body = json!({
        "model": cfg.model,
        "temperature": cfg.temperature,
        "max_tokens": cfg.max_tokens,
        "messages": [
            { "role": "system", "content": system_prompt },
            {
                "role": "user",
                "content": format!("[当前为纯文本降级模式，请严格依据下方 Windows UIA 控件树编号与窗口信息输出 JSON 决策]\n\n{user_prompt}")
            }
        ]
    });
    let mut req = client.post(url).timeout(timeout).json(&body);
    if let Some(key) = cfg.resolved_api_key() {
        req = req.bearer_auth(key);
    }
    if cfg.provider.eq_ignore_ascii_case("openrouter") {
        req = req
            .header("HTTP-Referer", "https://github.com/aerodive")
            .header("X-Title", "AeroDive");
    }
    let resp = req.send().await?;
    let status = resp.status();
    if status.is_redirection() {
        let loc = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("<unknown>");
        return Err(anyhow!(
            "模型接口返回 HTTP 重定向 {status} (-> {loc})：为确保 API 预算精确与密钥安全已禁用自动重定向，请直接将 base_url 配置为最终接口地址"
        ));
    }
    let text = resp.text().await?;
    if !status.is_success() {
        return Err(anyhow!("纯文本降级请求仍失败 {status}: {text}"));
    }
    extract_openai_content(&text)
}

fn extract_openai_content(text: &str) -> Result<String> {
    let val: Value = serde_json::from_str(text)
        .with_context(|| format!("解析 OpenAI 兼容响应失败: {text}"))?;
    if let Some(content) = val["choices"][0]["message"]["content"].as_str() {
        return Ok(content.to_string());
    }
    if let Some(arr) = val["choices"][0]["message"]["content"].as_array() {
        let mut joined = String::new();
        for item in arr {
            if let Some(t) = item["text"].as_str() {
                joined.push_str(t);
            }
        }
        if !joined.is_empty() {
            return Ok(joined);
        }
    }
    Err(anyhow!("响应缺少 choices[0].message.content: {text}"))
}

/// OpenAI Realtime API 双向 WebSocket 音频转写/指令会话（将单轮 PCM16 音频送入并读取模型文本回复）
pub async fn realtime_audio_turn(
    api_key: &str,
    model: &str,
    pcm16_24k_mono: &[i16],
    instructions: &str,
) -> Result<String> {
    let url = format!("wss://api.openai.com/v1/realtime?model={model}");
    let mut request = url.into_client_request()?;
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {api_key}"))?,
    );
    request
        .headers_mut()
        .insert("OpenAI-Beta", HeaderValue::from_static("realtime=v1"));

    let (mut ws, _) = tokio_tungstenite::connect_async(request)
        .await
        .context("连接 OpenAI Realtime WebSocket 失败")?;

    let session_update = json!({
        "type": "session.update",
        "session": {
            "modalities": ["text"],
            "instructions": instructions,
            "input_audio_format": "pcm16",
            "input_audio_transcription": { "model": "whisper-1" }
        }
    });
    ws.send(Message::Text(session_update.to_string()))
        .await?;

    let mut raw_bytes = Vec::with_capacity(pcm16_24k_mono.len() * 2);
    for &s in pcm16_24k_mono {
        raw_bytes.extend_from_slice(&s.to_le_bytes());
    }
    let audio_b64 = base64::engine::general_purpose::STANDARD.encode(&raw_bytes);

    ws.send(Message::Text(
        json!({
            "type": "input_audio_buffer.append",
            "audio": audio_b64
        })
        .to_string(),
    ))
    .await?;
    ws.send(Message::Text(
        json!({ "type": "input_audio_buffer.commit" }).to_string(),
    ))
    .await?;
    ws.send(Message::Text(
        json!({
            "type": "response.create",
            "response": { "modalities": ["text"] }
        })
        .to_string(),
    ))
    .await?;

    let mut transcript = String::new();
    let mut reply_text = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline {
        let next = tokio::time::timeout(Duration::from_secs(8), ws.next()).await;
        let Ok(Some(Ok(msg))) = next else {
            break;
        };
        if let Message::Text(txt) = msg {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                match v["type"].as_str().unwrap_or("") {
                    "conversation.item.input_audio_transcription.completed" => {
                        if let Some(t) = v["transcript"].as_str() {
                            transcript = t.trim().to_string();
                        }
                    }
                    "response.text.delta" => {
                        if let Some(d) = v["delta"].as_str() {
                            reply_text.push_str(d);
                        }
                    }
                    "response.done" => break,
                    "error" => {
                        return Err(anyhow!("OpenAI Realtime 错误: {v}"));
                    }
                    _ => {}
                }
            }
        }
    }
    let _ = ws.close(None).await;
    if !transcript.is_empty() {
        Ok(transcript)
    } else {
        Ok(reply_text.trim().to_string())
    }
}
