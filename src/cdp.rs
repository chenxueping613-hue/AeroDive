use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::process::Command;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

/// 浏览器调试标签页信息（通过 Chrome DevTools Protocol 发现）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdpTarget {
    pub id: String,
    pub title: String,
    pub url: String,
    #[serde(rename = "type", default)]
    pub target_type: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    pub ws_url: String,
}

/// 列出指定调试端口上所有活跃网页标签页
pub async fn list_page_targets(port: u16) -> Result<Vec<CdpTarget>> {
    if port == 0 {
        return Err(anyhow!("未开启 CDP 调试端口（请在 aerodive.toml 设置 cdp_port = 9222 或运行 aerodive launch-browser）"));
    }
    let url = format!("http://127.0.0.1:{port}/json/list");
    let client = crate::providers::shared_http_client();
    let resp = client
        .get(&url)
        .timeout(Duration::from_millis(800))
        .send()
        .await
        .with_context(|| format!("连接浏览器 CDP 端口 {port} 失败，可先运行 `aerodive launch-browser`"))?;
    if !resp.status().is_success() {
        return Err(anyhow!("CDP /json/list 返回状态码 {}", resp.status()));
    }
    let list: Vec<CdpTarget> = resp.json().await?;
    Ok(list
        .into_iter()
        .filter(|t| t.target_type == "page" && !t.ws_url.is_empty() && !t.url.starts_with("devtools://"))
        .collect())
}

/// 可选标签页过滤器：支持按 target_id 或 url_contains 精准选中多标签页中的指定页面
#[derive(Debug, Clone, Default)]
pub struct CdpTabFilter<'a> {
    pub target_id: Option<&'a str>,
    pub url_contains: Option<&'a str>,
}

/// 获取匹配的活跃网页标签页信息（支持 target_id / url_contains，省略则取首个 page）
pub async fn resolve_matching_target(port: u16, filter: &CdpTabFilter<'_>) -> Result<CdpTarget> {
    let pages = list_page_targets(port).await?;
    let matched = if let Some(tid) = filter.target_id.filter(|s| !s.trim().is_empty()) {
        pages.into_iter().find(|p| p.id == tid.trim())
    } else if let Some(sub) = filter.url_contains.filter(|s| !s.trim().is_empty()) {
        let low = sub.trim().to_lowercase();
        pages
            .into_iter()
            .find(|p| p.url.to_lowercase().contains(&low) || p.title.to_lowercase().contains(&low))
    } else {
        pages.into_iter().next()
    };

    matched.ok_or_else(|| anyhow!("CDP 端口 {port} 未找到匹配条件的可操控网页标签页"))
}

/// 只使用通过隐私检查的目标。协议调用不能再次按标签页顺序解析。
pub(crate) fn check_target(target: &CdpTarget, port: u16, blocked: &[String]) -> Result<()> {
    if crate::guard::check_privacy_shield_text(&format!("{} {}", target.title, target.url), blocked).is_some() {
        return Err(anyhow!("隐私盾拦截：禁止操作敏感浏览器标签页"));
    }
    let url = reqwest::Url::parse(&target.ws_url).context("CDP 调试地址无效")?;
    if url.scheme() != "ws" || !matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
        || url.port_or_known_default() != Some(port)
        || !url.username().is_empty() || url.password().is_some()
    {
        return Err(anyhow!("CDP 调试地址必须使用同一本地端口"));
    }
    Ok(())
}

/// 在同一条 CDP WebSocket 连接上顺序发送多条协议命令，返回最后一条命令的结果（避免多次握手浪费）
async fn send_cdp_sequence(ws_url: &str, commands: &[(&str, Value)]) -> Result<Value> {
    if commands.is_empty() {
        return Ok(Value::Null);
    }
    let (mut ws, _) = tokio::time::timeout(
        Duration::from_secs(5),
        tokio_tungstenite::connect_async(ws_url),
    )
    .await
    .context("连接 CDP WebSocket 超时")??;

    let mut last_result = Value::Null;
    for (idx, (method, params)) in commands.iter().enumerate() {
        let req_id = (idx + 1) as u64;
        let cmd = json!({
            "id": req_id,
            "method": method,
            "params": params
        });
        ws.send(Message::Text(cmd.to_string())).await?;

        let mut matched = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            let next = tokio::time::timeout(Duration::from_secs(5), ws.next()).await;
            let Ok(Some(Ok(msg))) = next else {
                break;
            };
            if let Message::Text(txt) = msg {
                if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                    if val["id"].as_u64() == Some(req_id) {
                        if let Some(err) = val.get("error") {
                            let _ = ws.close(None).await;
                            return Err(anyhow!("CDP {method} 返回错误: {err}"));
                        }
                        last_result = val["result"].clone();
                        matched = true;
                        break;
                    }
                }
            }
        }
        if !matched {
            let _ = ws.close(None).await;
            return Err(anyhow!("等待 CDP {method} 响应超时"));
        }
    }

    let _ = ws.close(None).await;
    Ok(last_result)
}

/// 降维能力 1：在同一 WebSocket 连接上发 Page.enable + Page.navigate 毫秒级直跳网页 URL
/// 强制仅放行 http:// 与 https:// 协议，防止通过 javascript:/file:// 绕过 JS 风控与本地文件访问限制
pub async fn cdp_navigate(port: u16, url: &str, filter: &CdpTabFilter<'_>) -> Result<String> {
    let target = resolve_matching_target(port, filter).await?;
    check_target(&target, port, &[])?;
    cdp_navigate_with_ws(&target, url).await
}

pub(crate) async fn cdp_navigate_with_ws(target: &CdpTarget, url: &str) -> Result<String> {
    let target_url = url.trim();
    if target_url.is_empty() {
        return Err(anyhow!("URL 不能为空"));
    }
    if !crate::guard::is_safe_http_url(target_url) {
        return Err(anyhow!(
            "安全策略拦截：cdp_navigate 仅允许 http:// 或 https:// 协议，已拒绝: {target_url}"
        ));
    }
    let prev_title = &target.title;
    let res = send_cdp_sequence(
        &target.ws_url,
        &[
            ("Page.enable", json!({})),
            ("Page.navigate", json!({ "url": target_url })),
        ],
    )
    .await?;
    if let Some(err_txt) = res["errorText"].as_str() {
        return Err(anyhow!("CDP 导航失败: {err_txt}"));
    }
    Ok(format!("CDP 已将标签页「{prev_title}」瞬跳至: {target_url}"))
}

/// 降维能力 2：毫秒级在活跃网页中执行 JavaScript 并返回序列化结果（批量读表格/填表单/点击）
pub async fn cdp_eval_js(port: u16, expression: &str, filter: &CdpTabFilter<'_>) -> Result<String> {
    let target = resolve_matching_target(port, filter).await?;
    check_target(&target, port, &[])?;
    cdp_eval_js_with_ws(&target, expression).await
}

pub(crate) async fn cdp_eval_js_with_ws(target: &CdpTarget, expression: &str) -> Result<String> {
    let title = &target.title;
    let res = send_cdp_sequence(
        &target.ws_url,
        &[(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true
            }),
        )],
    )
    .await?;

    if let Some(exc) = res.get("exceptionDetails") {
        return Err(anyhow!("网页 JS 执行异常 ({title}): {exc}"));
    }
    let val = &res["result"]["value"];
    let rendered = match val {
        Value::String(s) => s.clone(),
        Value::Null => res["result"]["description"]
            .as_str()
            .unwrap_or("undefined")
            .to_string(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
    };
    Ok(crate::types::truncate_str(&rendered, 3000))
}

/// 降维能力 3：一步抽取当前网页 DOM 标题、正文与可交互元素摘要
pub async fn cdp_extract_dom_summary(port: u16, filter: &CdpTabFilter<'_>) -> Result<String> {
    let target = resolve_matching_target(port, filter).await?;
    check_target(&target, port, &[])?;
    cdp_extract_dom_summary_with_ws(&target).await
}

pub(crate) async fn cdp_extract_dom_summary_with_ws(target: &CdpTarget) -> Result<String> {
    const JS: &str = r#"(() => {
        const items = [];
        const nodes = document.querySelectorAll('a,button,input,textarea,select,[role="button"]');
        let n = 0;
        for (const el of nodes) {
            if (n >= 60) break;
            if (el.matches('input[type="password" i]')) continue;
            const r = el.getBoundingClientRect();
            if (r.width < 4 || r.height < 4 || r.bottom < 0 || r.top > window.innerHeight) continue;
            const label = (el.innerText || el.getAttribute('aria-label') || el.placeholder || el.value || '').trim().slice(0, 48);
            const href = el.tagName === 'A' ? (el.href || '').slice(0, 80) : '';
            if (!label && !href) continue;
            items.push({ tag: el.tagName.toLowerCase(), label, href, x: Math.round(r.left + r.width/2), y: Math.round(r.top + r.height/2) });
            n++;
        }
        return JSON.stringify({ title: document.title, url: location.href, interactive: items });
    })()"#;
    cdp_eval_js_with_ws(target, JS).await
}

/// 一键启动带独立远程调试配置的 Edge / Chrome（不干扰用户日常主配置）
pub fn launch_debug_browser(port: u16, initial_url: Option<&str>) -> Result<String> {
    let p = if port == 0 { 9222 } else { port };
    let profile_dir = std::env::temp_dir().join(format!("aerodive-cdp-profile-{p}"));
    let _ = std::fs::create_dir_all(&profile_dir);

    #[cfg(target_os="macos")]
    let candidates = ["/Applications/Google Chrome.app/Contents/MacOS/Google Chrome","/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"];
    #[cfg(windows)]
    let candidates = [
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        "msedge.exe",
        "chrome.exe",
    ];

    let mut args = vec![
        format!("--remote-debugging-port={p}"),
        format!("--user-data-dir={}", profile_dir.display()),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
    ];
    if let Some(u) = initial_url {
        if !u.trim().is_empty() {
            args.push(u.trim().to_string());
        }
    }

    for exe in candidates {
        if Command::new(exe).args(&args).spawn().is_ok() {
            return Ok(format!(
                "已启动支持 CDP 降维操控的浏览器 ({exe}, port={p})，可在 aerodive.toml 设置 cdp_port = {p}"
            ));
        }
    }
    Err(anyhow!("未找到本机 Edge 或 Chrome 浏览器可执行文件"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_target_must_match_local_endpoint_and_privacy_policy() {
        let target = CdpTarget {
            id: "a".into(), title: "Alpha".into(), url: "https://example.invalid".into(),
            target_type: "page".into(), ws_url: "ws://127.0.0.1:9001/devtools/page/a".into(),
        };
        assert!(check_target(&target, 9001, &[]).is_ok());
        assert!(check_target(&target, 9002, &[]).is_err());
        assert!(check_target(&target, 9001, &["alpha".into()]).is_err());
        assert!(check_target(&target, 9001, &["example".into()]).is_err());
    }
}
