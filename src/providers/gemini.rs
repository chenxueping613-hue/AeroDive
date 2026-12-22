use crate::config::ModelEndpointConfig;
use anyhow::{anyhow, Context, Result};
use base64::Engine;
use futures_util::{SinkExt, Stream, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio_tungstenite::tungstenite::{self, Message};

/// Google Gemini 多模态视觉决策接口（generateContent + JSON 输出约束）
pub async fn generate_vision(
    cfg: &ModelEndpointConfig,
    system_prompt: &str,
    user_prompt: &str,
    jpeg_bytes: &[u8],
) -> Result<String> {
    generate_vision_with_budget(cfg, system_prompt, user_prompt, jpeg_bytes, None).await
}

/// 带真实 HTTP 级 API 预算扣减的 Gemini 视觉决策接口（D09）
pub async fn generate_vision_with_budget(
    cfg: &ModelEndpointConfig,
    system_prompt: &str,
    user_prompt: &str,
    jpeg_bytes: &[u8],
    budget: Option<&crate::providers::ApiBudget>,
) -> Result<String> {
    let api_key = cfg
        .resolved_api_key()
        .ok_or_else(|| anyhow!("未配置 Gemini API Key（请设置 GEMINI_API_KEY 或写入 aerodive.toml）"))?;
    let base = cfg.resolved_base_url();
    // 通过 x-goog-api-key 请求头传密钥，彻底避免 API Key 出现在 URL 查询串中泄露到日志/代理
    let url = format!("{base}/models/{}:generateContent", cfg.model);
    let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg_bytes);

    let body = json!({
        "system_instruction": {
            "parts": [{ "text": system_prompt }]
        },
        "contents": [
            {
                "role": "user",
                "parts": [
                    { "text": user_prompt },
                    {
                        "inline_data": {
                            "mime_type": "image/jpeg",
                            "data": b64
                        }
                    }
                ]
            }
        ],
        "generationConfig": {
            "temperature": cfg.temperature,
            "maxOutputTokens": cfg.max_tokens,
            "responseMimeType": "application/json"
        }
    });

    if let Some(b) = budget {
        b.consume_or_err("Gemini 视觉 HTTP ")?;
    }
    let client = crate::providers::shared_http_client();
    let resp = client
        .post(&url)
        .header("x-goog-api-key", &api_key)
        .timeout(Duration::from_secs(cfg.timeout_secs.max(10)))
        .json(&body)
        .send()
        .await
        .context("请求 Gemini API 失败")?;
    let status = resp.status();
    if status.is_redirection() {
        let loc = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("<unknown>");
        return Err(anyhow!(
            "Gemini API 返回 HTTP 重定向 {status} (-> {loc})：已禁用自动重定向，请将 base_url 配置为最终接口地址"
        ));
    }
    let text = resp.text().await?;
    if !status.is_success() {
        return Err(anyhow!("Gemini API 返回错误 {status}: {text}"));
    }

    let val: Value = serde_json::from_str(&text)?;
    let out = val["candidates"][0]["content"]["parts"][0]["text"]
        .as_str()
        .ok_or_else(|| anyhow!("Gemini 响应缺少 candidates[0].content.parts[0].text: {text}"))?;
    Ok(out.to_string())
}

/// Google Gemini Live API (BidiGenerateContent) 双向 WebSocket 实时音视频流会话
/// 可同时传入实时 16kHz PCM 语音与最新屏幕帧，实现“边看边听”的超低延迟指令理解
pub async fn gemini_live_turn(
    api_key: &str,
    live_model: &str,
    pcm16_16k_mono: &[i16],
    optional_jpeg: Option<&[u8]>,
    system_instruction: &str,
) -> Result<String> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::header::{HeaderName, HeaderValue};

    // 同样通过 x-goog-api-key 请求头传递密钥，避免 WebSocket URL 泄露密钥
    let mut req = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
        .into_client_request()
        .context("构造 Gemini Live WebSocket 请求失败")?;
    req.headers_mut().insert(
        HeaderName::from_static("x-goog-api-key"),
        HeaderValue::from_str(api_key).context("Gemini API Key 包含非法 HTTP Header 字符")?,
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(req)
        .await
        .context("连接 Gemini Live API WebSocket 失败")?;

    let model_name = if live_model.starts_with("models/") {
        live_model.to_string()
    } else {
        format!("models/{live_model}")
    };

    // 1. Setup 握手
    let setup = json!({
        "setup": {
            "model": model_name,
            "generationConfig": {
                "responseModalities": ["TEXT"]
            },
            "systemInstruction": {
                "parts": [{ "text": system_instruction }]
            }
        }
    });
    ws.send(Message::Text(setup.to_string())).await?;

    // 只有明确收到 setupComplete 后，才允许发送画面及录音。
    wait_live_setup(&mut ws).await?;

    // 2. 可选推送当前桌面视觉帧
    if let Some(jpeg) = optional_jpeg {
        let img_b64 = base64::engine::general_purpose::STANDARD.encode(jpeg);
        let frame_msg = json!({
            "realtimeInput": {
                "mediaChunks": [{
                    "mimeType": "image/jpeg",
                    "data": img_b64
                }]
            }
        });
        ws.send(Message::Text(frame_msg.to_string())).await?;
    }

    // 3. 分片流式推送 16kHz PCM 语音
    let mut pcm_bytes = Vec::with_capacity(pcm16_16k_mono.len() * 2);
    for &s in pcm16_16k_mono {
        pcm_bytes.extend_from_slice(&s.to_le_bytes());
    }
    for chunk in pcm_bytes.chunks(16_000) {
        let b64 = base64::engine::general_purpose::STANDARD.encode(chunk);
        let audio_msg = json!({
            "realtimeInput": {
                "mediaChunks": [{
                    "mimeType": "audio/pcm;rate=16000",
                    "data": b64
                }]
            }
        });
        ws.send(Message::Text(audio_msg.to_string())).await?;
    }

    // 4. 发送 turnComplete 触发即时响应
    let end_turn = json!({
        "clientContent": {
            "turns": [],
            "turnComplete": true
        }
    });
    ws.send(Message::Text(end_turn.to_string())).await?;

    let response = read_live_turn(&mut ws).await;
    let _ = ws.close(None).await;
    response
}

// 握手与回复使用同一解码路径。控制帧不构成响应，也不延长截止时间。
async fn next_live_json(
    ws: &mut (impl Stream<Item = tungstenite::Result<Message>> + Unpin),
    deadline: tokio::time::Instant,
) -> Result<Value> {
    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!("Gemini Live 等待超时"));
        }
        let frame = tokio::time::timeout_at(deadline, ws.next())
            .await
            .context("Gemini Live 等待超时")?
            .context("Gemini Live 响应未完成，连接已结束")??;
        let value: Value = match frame {
            Message::Text(text) => serde_json::from_str(&text),
            Message::Binary(bytes) => serde_json::from_slice(&bytes),
            Message::Close(_) => return Err(anyhow!("Gemini Live 响应未完成，连接已关闭")),
            _ => continue,
        }
        .context("Gemini Live 消息不是有效的 UTF-8 JSON")?;
        if let Some(error) = value.get("error") {
            return Err(anyhow!("Gemini Live 服务端报错: {error}"));
        }
        return Ok(value);
    }
}

async fn wait_live_setup(
    ws: &mut (impl Stream<Item = tungstenite::Result<Message>> + Unpin),
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let event = next_live_json(ws, deadline).await?;
    if !event["setupComplete"].is_object() {
        return Err(anyhow!("Gemini Live 握手未收到 setupComplete"));
    }
    Ok(())
}

async fn read_live_turn(
    ws: &mut (impl Stream<Item = tungstenite::Result<Message>> + Unpin),
) -> Result<String> {
    let mut collected = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let event = next_live_json(ws, deadline).await?;
        let content = &event["serverContent"];
        if content["interrupted"].as_bool() == Some(true) {
            return Err(anyhow!("Gemini Live 回复已被打断"));
        }
        if let Some(parts) = content["modelTurn"]["parts"].as_array() {
            for part in parts {
                if part["thought"].as_bool() == Some(true) {
                    continue;
                }
                if let Some(text) = part["text"].as_str() {
                    collected.push_str(text);
                }
            }
        }
        if content["turnComplete"].as_bool() == Some(true) {
            return Ok(collected.trim().to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;

    fn binary(event: Value) -> Message {
        Message::Binary(serde_json::to_vec(&event).unwrap())
    }

    #[tokio::test]
    async fn live_accepts_utf8_binary_and_text_in_both_phases() {
        for setup in [
            binary(json!({"setupComplete": {}})),
            Message::Text(json!({"setupComplete": {}}).to_string()),
        ] {
            let mut ws = stream::iter([
                Ok(Message::Ping(vec![])),
                Ok(setup),
                Ok(binary(
                    json!({"serverContent":{"modelTurn":{"parts":[{"text":"打开"}]}}}),
                )),
                Ok(Message::Pong(vec![])),
                Ok(Message::Text(
                    json!({"serverContent":{"modelTurn":{"parts":[
                        {"thought":true,"text":"ignored"}, {"text":"文件"}
                    ]}}})
                    .to_string(),
                )),
                Ok(binary(json!({"serverContent":{"turnComplete":true}}))),
            ]);
            wait_live_setup(&mut ws).await.unwrap();
            assert_eq!(read_live_turn(&mut ws).await.unwrap(), "打开文件");
        }
    }

    #[tokio::test]
    async fn live_rejects_failed_setup_and_incomplete_commands() {
        for event in [
            binary(json!({"error":{"message":"fixture denied"}})),
            Message::Binary(vec![0xff]),
            Message::Close(None),
            binary(json!({"serverContent":{"interrupted":true}})),
        ] {
            let mut setup = stream::iter([Ok(event.clone())]);
            assert!(wait_live_setup(&mut setup).await.is_err());
            let mut response = stream::iter([
                Ok(binary(
                    json!({"serverContent":{"modelTurn":{"parts":[{"text":"partial"}]}}}),
                )),
                Ok(event),
            ]);
            assert!(read_live_turn(&mut response).await.is_err());
        }
        let mut ws = stream::iter([Ok(binary(json!({"error":{"message":"fixture denied"}})))]);
        assert!(wait_live_setup(&mut ws)
            .await
            .unwrap_err()
            .to_string()
            .contains("fixture denied"));
    }
}
