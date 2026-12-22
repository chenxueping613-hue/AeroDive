use crate::agent::{ActionOutcomeKind, AeroDiveAgent, SteeringQueue};
use crate::cdp;
use crate::config::AppConfig;
use crate::guard::AbortSignal;
use crate::input;
use crate::overlay::NativeOverlay;
use crate::tier0;
use crate::types::{Action, Rect, RunMode};
use crate::uia;
use anyhow::Result;
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::io::{self, AsyncBufReadExt, AsyncWriteExt, BufReader, Stdout};
use tokio::sync::Mutex;

/// MCP 并发请求取消追踪器（统一协调全局 `desktop_stop` 与 MCP 2024-11-05 `notifications/cancelled`）：
/// - `desktop_stop` 递增全局停止代次并触发急停，作废当前任务及此前全部排队任务；
/// - `notifications/cancelled` 按 `requestId` 精准取消：若目标正在执行则立刻触发急停中断；
///   若目标仍在排队则仅将其移出执行队列，不影响其他正常排队任务。
#[derive(Default)]
struct CancelState {
    global_stop_gen: u64,
    active_request: Option<String>,
    in_flight_ids: HashSet<String>,
    cancelled_ids: HashSet<String>,
}

struct McpCancellationTracker {
    state: StdMutex<CancelState>,
}

struct ActiveRequestGuard {
    tracker: Arc<McpCancellationTracker>,
    req_key: String,
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        let mut st = self
            .tracker
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if st.active_request.as_deref() == Some(self.req_key.as_str()) {
            st.active_request = None;
        }
        st.in_flight_ids.remove(&self.req_key);
        st.cancelled_ids.remove(&self.req_key);
    }
}

impl McpCancellationTracker {
    fn new() -> Self {
        Self {
            state: StdMutex::new(CancelState::default()),
        }
    }

    fn enqueue(&self, req_key: &str) -> u64 {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.in_flight_ids.insert(req_key.to_string());
        st.cancelled_ids.remove(req_key);
        st.global_stop_gen
    }

    fn on_global_stop(&self, abort: &AbortSignal) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.global_stop_gen = st.global_stop_gen.saturating_add(1);
        abort.trigger();
    }

    fn on_cancel_notification(&self, req_key: Option<&str>, abort: &AbortSignal) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match req_key {
            Some(key) => {
                // 按 MCP 规范忽略未知或已完成的 requestId
                if !st.in_flight_ids.contains(key) {
                    return;
                }
                st.cancelled_ids.insert(key.to_string());
                if st.active_request.as_deref() == Some(key) {
                    abort.trigger();
                }
            }
            None => {
                if st.active_request.is_some() {
                    abort.trigger();
                }
            }
        }
    }

    fn check_before_lock(&self, req_key: &str, enqueued_stop_gen: u64) -> std::result::Result<(), &'static str> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.global_stop_gen != enqueued_stop_gen {
            st.in_flight_ids.remove(req_key);
            st.cancelled_ids.remove(req_key);
            return Err("该排队任务已被之前的 desktop_stop 急停取消，未执行任何桌面操作");
        }
        if st.cancelled_ids.remove(req_key) {
            st.in_flight_ids.remove(req_key);
            return Err("该排队任务已被 MCP notifications/cancelled 取消，未执行任何桌面操作");
        }
        Ok(())
    }

    fn try_begin_execution(
        self: &Arc<Self>,
        req_key: &str,
        enqueued_stop_gen: u64,
        abort: &AbortSignal,
    ) -> std::result::Result<(u64, ActiveRequestGuard), &'static str> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.global_stop_gen != enqueued_stop_gen {
            st.in_flight_ids.remove(req_key);
            st.cancelled_ids.remove(req_key);
            return Err("该排队任务在等待锁期间已被 desktop_stop 急停取消，未执行任何桌面操作");
        }
        if st.cancelled_ids.remove(req_key) {
            st.in_flight_ids.remove(req_key);
            return Err("该排队任务在等待锁期间已被 MCP notifications/cancelled 取消，未执行任何桌面操作");
        }
        st.active_request = Some(req_key.to_string());
        let exec_gen = abort.current_generation();
        Ok((
            exec_gen,
            ActiveRequestGuard {
                tracker: Arc::clone(self),
                req_key: req_key.to_string(),
            },
        ))
    }
}

fn canonical_request_id(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => Some(format!("s:{s}")),
        Value::Number(n) => Some(format!("n:{n}")),
        _ => None,
    }
}

fn parse_mode_override(raw: Option<&str>, default_mode: RunMode) -> RunMode {
    // Guide 是只读上限，不能由单个工具请求自行解除。
    if default_mode == RunMode::Guide {
        return RunMode::Guide;
    }
    match raw.map(str::trim) {
        Some("drive") => RunMode::Drive,
        Some("background") => RunMode::Background,
        Some("guide") => RunMode::Guide,
        Some("approve") => RunMode::Approve,
        None => default_mode,
        Some(_) => RunMode::Guide,
    }
}

fn direct_tool_mode(args: &Value, configured: RunMode) -> RunMode {
    match parse_mode_override(args["mode"].as_str(), configured) {
        RunMode::Guide => RunMode::Guide,
        RunMode::Approve => RunMode::Approve,
        _ => configured,
    }
}

fn filtered_windows(mut wins: Vec<crate::types::WindowInfo>, blocked: &[String]) -> Vec<crate::types::WindowInfo> {
    wins.retain(|win| crate::guard::check_privacy_shield(Some(win), blocked).is_none());
    wins
}

/// 标准 Model Context Protocol (MCP) JSON-RPC 2.0 over stdio 服务器（并发无阻塞架构）
/// - `desktop_stop` / `desktop_steer` / `desktop_highlight` / `desktop_windows` / `desktop_clipboard` / `ping`
///   以及 MCP 标准 `notifications/cancelled` 在 stdin 读取循环中零锁即时响应，任务运行期间也能毫秒级打断或实时纠偏；
/// - `desktop_run_goal` / `desktop_act` / `desktop_inspect` / `desktop_shell` / `desktop_cdp` / `skill_manage`
///   在独立异步任务中执行，通过 `Arc<Mutex<AeroDiveAgent>>` 安全串行操作桌面而不阻塞控制信道。
pub async fn serve_mcp_stdio(cfg: AppConfig, abort: AbortSignal) -> Result<()> {
    let overlay = NativeOverlay::start(cfg.overlay.enabled, cfg.general.mode);
    let steering = SteeringQueue::new();
    let blocked_windows = cfg.safety.blocked_windows.clone();
    let default_mode = cfg.general.mode;
    let tracker = Arc::new(McpCancellationTracker::new());
    let agent = Arc::new(Mutex::new(AeroDiveAgent::with_steering(
        cfg,
        abort.clone(),
        overlay.clone(),
        steering.clone(),
        false,
    )));
    let stdout = Arc::new(Mutex::new(io::stdout()));

    let stdin = io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let mut in_flight = tokio::task::JoinSet::new();

    while let Some(line) = lines.next_line().await? {
        // 顺手回收已完成的异步任务句柄，避免长驻会话内存增长
        while in_flight.try_join_next().is_some() {}

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        let method = req["method"].as_str().unwrap_or("").to_string();
        let Some(id_val) = req.get("id").cloned() else {
            // MCP 2024-11-05 标准取消通知（无 id，无需返回 JSON-RPC 响应）
            if method == "notifications/cancelled" {
                let target_key = req
                    .get("params")
                    .and_then(|p| p.get("requestId"))
                    .and_then(canonical_request_id);
                tracker.on_cancel_notification(target_key.as_deref(), &abort);
            }
            continue;
        };

        match method.as_str() {
            "initialize" => {
                write_json_line(
                    &stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id_val,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "tools": {} },
                            "serverInfo": {
                                "name": "aerodive",
                                "version": env!("CARGO_PKG_VERSION")
                            }
                        }
                    }),
                )
                .await?;
            }
            "ping" => {
                write_json_line(&stdout, &json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }))
                    .await?;
            }
            "tools/list" => {
                write_json_line(
                    &stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id_val,
                        "result": { "tools": tool_definitions() }
                    }),
                )
                .await?;
            }
            "tools/call" => {
                let tool_name = req["params"]["name"].as_str().unwrap_or("").to_string();
                let args = req["params"]["arguments"].clone();

                // 零锁控制信道：即使 desktop_run_goal 正在运行，急停/实时纠偏/高亮/窗口/剪贴板也毫秒级直达！
                if let Some(fast_res) = try_handle_lock_free_tool(
                    &tool_name,
                    &args,
                    &abort,
                    &steering,
                    &overlay,
                    &blocked_windows,
                    default_mode,
                    &tracker,
                ) {
                    write_tool_result(&stdout, id_val, fast_res).await?;
                    continue;
                }

                // 耗时桌面操作放入独立任务并发执行，绝不阻塞 stdin 接收后续控制指令
                let req_key = canonical_request_id(&id_val)
                    .unwrap_or_else(|| format!("anon:{}", uuid::Uuid::new_v4()));
                let enqueued_stop_gen = tracker.enqueue(&req_key);
                // 入队瞬间在 stdin 读取主循环同步快照纠偏序号，确保紧随其后到达的 desktop_steer 绝不会被任务启动时误清空！
                let enqueued_steer_seq = steering.current_seq();
                let abort_bg = abort.clone();
                let tracker_bg = Arc::clone(&tracker);
                let agent_bg = Arc::clone(&agent);
                let out_bg = Arc::clone(&stdout);
                in_flight.spawn(async move {
                    let res = if let Err(reason) =
                        tracker_bg.check_before_lock(&req_key, enqueued_stop_gen)
                    {
                        Err(anyhow::anyhow!("{reason}"))
                    } else {
                        let mut guard = agent_bg.lock().await;
                        match tracker_bg.try_begin_execution(&req_key, enqueued_stop_gen, &abort_bg)
                        {
                            Err(reason) => Err(anyhow::anyhow!("{reason}")),
                            Ok((exec_gen, _active_guard)) => {
                                handle_agent_tool_with_steer_seq(
                                    &mut guard,
                                    &tool_name,
                                    args,
                                    exec_gen,
                                    enqueued_steer_seq,
                                )
                                .await
                            }
                        }
                    };
                    let _ = write_tool_result(&out_bg, id_val, res).await;
                });
            }
            other => {
                write_json_line(
                    &stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id_val,
                        "error": {
                            "code": -32601,
                            "message": format!("Method not found: {other}")
                        }
                    }),
                )
                .await?;
            }
        }
    }

    // stdin EOF 关闭时等待全部已派发任务写出响应再优雅退出（零竞态丢包）
    while in_flight.join_next().await.is_some() {}
    Ok(())
}

/// 判断以 `submitted_gen` 入队的 MCP 任务是否仍有效（未被之后的 desktop_stop 急停作废）
fn should_run_queued_task(abort: &AbortSignal, submitted_gen: u64) -> bool {
    !abort.is_stale_generation(submitted_gen)
}

async fn write_json_line(stdout: &Arc<Mutex<Stdout>>, payload: &Value) -> Result<()> {
    let line = format!("{}\n", serde_json::to_string(payload)?);
    let mut out = stdout.lock().await;
    out.write_all(line.as_bytes()).await?;
    out.flush().await?;
    Ok(())
}

async fn write_tool_result(
    stdout: &Arc<Mutex<Stdout>>,
    id_val: Value,
    result: Result<Value>,
) -> Result<()> {
    let resp = match result {
        Ok(content) => json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {
                "content": content,
                "isError": false
            }
        }),
        Err(err) => json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {
                "content": [{ "type": "text", "text": format!("错误: {err}") }],
                "isError": true
            }
        }),
    };
    write_json_line(stdout, &resp).await
}

/// 零锁控制类工具：任务运行途中也可毫秒级响应（急停 / 实时插嘴纠偏 / 荧光标注 / 窗口 / 剪贴板）
#[allow(clippy::too_many_arguments)]
fn try_handle_lock_free_tool(
    name: &str,
    args: &Value,
    abort: &AbortSignal,
    steering: &SteeringQueue,
    overlay: &NativeOverlay,
    blocked_windows: &[String],
    default_mode: RunMode,
    tracker: &McpCancellationTracker,
) -> Option<Result<Value>> {
    match name {
        "desktop_stop" => {
            tracker.on_global_stop(abort);
            overlay.clear_highlight();
            Some(Ok(json!([{ "type": "text", "text": "已毫秒级触发急停信号" }])))
        }
        "desktop_steer" => Some((|| {
            let inst = args["instruction"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("缺少 instruction 参数"))?;
            steering.push(inst);
            Ok(json!([{ "type": "text", "text": format!("已实时注入纠偏指令: {inst}") }]))
        })()),
        "desktop_highlight" => {
            let x = args["x"].as_i64().unwrap_or(100) as i32;
            let y = args["y"].as_i64().unwrap_or(100) as i32;
            let w = args["width"].as_i64().unwrap_or(120) as i32;
            let h = args["height"].as_i64().unwrap_or(48) as i32;
            let label = args["label"].as_str().unwrap_or("AeroDive 指引");
            let dur = args["duration_ms"].as_u64().unwrap_or(2500);
            overlay.highlight(Rect::new(x, y, w, h), label, dur);
            Some(Ok(
                json!([{ "type": "text", "text": format!("已高亮区域 ({x},{y},{w}x{h}): {label}") }]),
            ))
        }
        "desktop_windows" => Some((|| {
            let effective_mode = parse_mode_override(args["mode"].as_str(), default_mode);
            if let Some(q) = args["focus_title"].as_str() {
                // D07: 与统一动作执行器完全对齐——Background 严格静默模式与 Guide 只读模式禁止抢占前台窗口焦点！
                if effective_mode == RunMode::Background {
                    return Err(anyhow::anyhow!(
                        "Background 静默模式禁止通过 desktop_windows(focus_title) 切换聚焦前台窗口；请仅列出窗口，或显式切换至 drive 模式"
                    ));
                }
                if effective_mode == RunMode::Guide {
                    return Err(anyhow::anyhow!(
                        "Guide 只读指引模式禁止通过 desktop_windows(focus_title) 切换前台窗口焦点"
                    ));
                }
                if let Some(hit) = crate::guard::check_privacy_shield_text(q, blocked_windows) {
                    return Err(anyhow::anyhow!(
                        "隐私盾拦截：目标窗口关键字命中敏感规则 ({hit})，已禁止通过 MCP 聚焦该窗口"
                    ));
                }
                let res = uia::focus_window_by_title_checked(q, blocked_windows)?;
                Ok(json!([{ "type": "text", "text": serde_json::to_string_pretty(&res)? }]))
            } else {
                let wins = filtered_windows(uia::list_visible_windows(), blocked_windows);
                Ok(json!([{ "type": "text", "text": serde_json::to_string_pretty(&wins)? }]))
            }
        })()),
        "desktop_clipboard" => Some((|| {
            let effective_mode = parse_mode_override(args["mode"].as_str(), default_mode);
            if let Some(text) = args["set_text"].as_str() {
                if effective_mode == RunMode::Guide {
                    return Err(anyhow::anyhow!(
                        "Guide 只读指引模式禁止通过 desktop_clipboard(set_text) 写入系统剪贴板"
                    ));
                }
                if effective_mode == RunMode::Approve {
                    return Err(anyhow::anyhow!(
                        "安全护栏拒绝：approve 模式在无头/MCP 下不会自动写入系统剪贴板，请改用 mode=\"drive\" 或 \"background\" 显式放行"
                    ));
                }
                input::set_clipboard_text(text)?;
                Ok(json!([{ "type": "text", "text": "已写入系统剪贴板" }]))
            } else {
                // 隐私盾保护：若当前屏幕存在敏感窗口（密码管理器/网银/.env 等），禁止通过 MCP 读取剪贴板外传
                let geom = crate::dpi::get_screen_geometry();
                let on_screen = uia::list_non_minimized_windows();
                if let Some((_win_title, hit)) = crate::guard::check_privacy_shield_on_screen(
                    geom.virtual_rect,
                    uia::get_foreground_window().as_ref(),
                    &on_screen,
                    blocked_windows,
                ) {
                    return Err(anyhow::anyhow!(
                        "隐私盾拦截：当前屏幕存在敏感窗口（命中规则: {hit}），已禁止通过 MCP 读取剪贴板"
                    ));
                }
                let text = input::get_clipboard_text()?;
                Ok(json!([{ "type": "text", "text": text }]))
            }
        })()),
        _ => None,
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "desktop_inspect",
            "description": "使用 原生截图 + UIA/Accessibility + OCR 实时感知当前桌面，返回前景窗口、可交互元素编号清单，以及可选带 Set-of-Mark (SoM) 编号标注的屏幕截图。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "include_image": { "type": "boolean", "default": true }
                }
            }
        },
        {
            "name": "desktop_act",
            "description": "执行单个或一批桌面宏动作（click_element / set_element_text / click_norm / type_text / hotkey / scroll / drag_norm / launch / focus_window / highlight 等），内置安全护栏、动态快照刷新与 RAII 急停保护。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "actions": {
                        "type": "array",
                        "description": "AeroDive Action JSON 数组",
                        "items": { "type": "object" }
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["drive", "background", "approve", "guide"],
                        "description": "可选覆写本次调用模式（不修改全局默认模式）；省略则沿用 aerodive.toml 配置"
                    }
                },
                "required": ["actions"]
            }
        },
        {
            "name": "desktop_run_goal",
            "description": "下发高层自然语言目标，由 AeroDive 自动走 Tier-0 快轨、Skill 回放或多模态大脑闭环完成整个桌面任务；运行期间可并发调用 desktop_steer 或 desktop_stop。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "goal": { "type": "string" },
                    "mode": {
                        "type": "string",
                        "enum": ["drive", "background", "approve", "guide"],
                        "description": "可选仅对本次任务生效的运行模式（绝不篡改全局默认模式）"
                    }
                },
                "required": ["goal"]
            }
        },
        {
            "name": "desktop_highlight",
            "description": "在真实桌面上绘制半透明荧光高亮框与中文指引气泡（支持多显示器与负坐标副屏），绝不操作键鼠。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "width": { "type": "integer", "default": 120 },
                    "height": { "type": "integer", "default": 48 },
                    "label": { "type": "string" },
                    "duration_ms": { "type": "integer", "default": 2500 }
                },
                "required": ["x", "y", "label"]
            }
        },
        {
            "name": "desktop_windows",
            "description": "列出隐私过滤后的可见 桌面窗口，或按标题关键字切换聚焦指定窗口（Background/Guide 模式禁止 focus_title）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "focus_title": { "type": "string", "description": "若提供则立即切换到包含此关键字的窗口（Background/Guide 模式下被拒绝）" },
                    "mode": {
                        "type": "string",
                        "enum": ["drive", "background", "approve", "guide"],
                        "description": "可选覆写本次调用模式；省略则沿用配置默认模式"
                    }
                }
            }
        },
        {
            "name": "desktop_clipboard",
            "description": "读取或写入 系统剪贴板文本。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "set_text": { "type": "string", "description": "若提供则写入剪贴板；省略则读取当前剪贴板内容" },
                    "mode": {
                        "type": "string",
                        "enum": ["drive", "background", "approve", "guide"],
                        "description": "可选覆写本次调用模式；省略则沿用配置默认模式"
                    }
                }
            }
        },
        {
            "name": "desktop_shell",
            "description": "降维执行 PowerShell（Windows）或 zsh（macOS） 命令查询或处理本地任务（受 allow_shell 与高危风控护栏约束）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string" }
                },
                "required": ["command"]
            }
        },
        {
            "name": "desktop_stop",
            "description": "立即零阻塞触发全局毫秒级急停信号并清除屏幕高亮（可在 desktop_run_goal 运行期间实时调用）。",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "skill_manage",
            "description": "列出已沉淀的 UIA 锚点 Skill，或指定名称高速回放 Skill。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "run"], "default": "list" },
                    "name": { "type": "string" }
                }
            }
        },
        {
            "name": "desktop_cdp",
            "description": "浏览器 CDP 降维控制：支持 list(列标签页) / navigate(0.2s直跳URL，受审批护栏约束) / dom(一键抽取页面DOM) / eval(无头仅允许固定只读属性或简单算术)。严格遵守 aerodive.toml 的 cdp_port（为 0 时需显式传 port 才启用）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "navigate", "dom", "eval"], "default": "list" },
                    "url": { "type": "string" },
                    "expression": { "type": "string" },
                    "target_id": { "type": "string", "description": "可选：指定多标签页中的目标 id（来自 action=list）" },
                    "url_contains": { "type": "string", "description": "可选：按 URL 或标题子串精准选择目标标签页" },
                    "port": { "type": "integer", "description": "可选覆盖 cdp_port；未提供时严格沿用配置中的 cdp_port" }
                }
            }
        },
        {
            "name": "desktop_steer",
            "description": "向当前正在运行的 AeroDive 任务零阻塞实时注入一条纠偏指令（Mid-flight Steering）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "instruction": { "type": "string" }
                },
                "required": ["instruction"]
            }
        }
    ])
}

#[cfg(test)]
async fn handle_agent_tool(
    agent: &mut AeroDiveAgent,
    name: &str,
    args: Value,
    submitted_gen: u64,
) -> Result<Value> {
    let seq = agent.steering.current_seq();
    handle_agent_tool_with_steer_seq(agent, name, args, submitted_gen, seq).await
}

async fn handle_agent_tool_with_steer_seq(
    agent: &mut AeroDiveAgent,
    name: &str,
    args: Value,
    submitted_gen: u64,
    enqueued_steer_seq: u64,
) -> Result<Value> {
    if !should_run_queued_task(&agent.abort, submitted_gen) {
        return Err(anyhow::anyhow!(
            "该任务已被 desktop_stop 急停取消，未执行任何桌面操作"
        ));
    }
    match name {
        "desktop_inspect" => {
            // D10: 按入队代次原子校验并清除上一次急停/定向取消遗留的 aborted 标志：
            // 新提交的 desktop_inspect 可立即恢复观察桌面；过期代次仍被拦截且绝不复位急停！
            if agent.abort.try_begin_for_generation(submitted_gen).is_err() {
                return Err(anyhow::anyhow!(
                    "desktop_inspect 启动前检测到急停信号，已取消未执行抓屏"
                ));
            }
            let include_img = args["include_image"].as_bool().unwrap_or(true);
            let inspect_deadline = if agent.cfg.general.max_run_secs > 0 {
                Some(
                    tokio::time::Instant::now()
                        + std::time::Duration::from_secs(agent.cfg.general.max_run_secs),
                )
            } else {
                None
            };
            let snap = agent
                .capture_snapshot_for_mcp(submitted_gen, inspect_deadline)
                .await?;
            ensure_mcp_not_cancelled(
                &agent.abort,
                submitted_gen,
                inspect_deadline,
                "desktop_inspect",
            )?;
            // 隐私盾保护（同屏全量扫描，消除截屏前切窗竞态与分屏侧漏）：
            // MCP 客户端通常接入外部云端模型，命中前景或同屏非最小化敏感窗口时禁止外传截图与 UIA
            let on_screen = crate::uia::list_non_minimized_windows();
            if let Some((_win_title, hit)) = crate::guard::check_privacy_shield_on_screen(
                snap.capture_rect,
                snap.foreground_window.as_ref(),
                &on_screen,
                &agent.cfg.safety.blocked_windows,
            ) {
                return Err(anyhow::anyhow!(
                    "隐私盾拦截：当前捕获屏幕存在敏感窗口（命中规则: {hit}），已禁止通过 MCP 外传截屏与控件信息"
                ));
            }
            let payload = build_inspect_payload(&snap, include_img)?;
            // D15: 必须在 JSON 序列化与图片 Base64 编码全部完成之后做最终代次与超时复检，
            // 彻底杜绝编码期间收到急停/取消/超时仍返回旧数据！
            ensure_mcp_not_cancelled(
                &agent.abort,
                submitted_gen,
                inspect_deadline,
                "desktop_inspect",
            )?;
            Ok(payload)
        }

        "desktop_act" => {
            let actions: Vec<Action> = serde_json::from_value(args["actions"].clone())?;
            let mode = parse_mode_override(args["mode"].as_str(), agent.cfg.general.mode);
            // D08: 硬超时计时器必须在首次抓屏之前启动，确保首次抓屏、步间等待与步间刷新全部计入 max_run_secs！
            let batch_deadline = if agent.cfg.general.max_run_secs > 0 {
                Some(
                    tokio::time::Instant::now()
                        + std::time::Duration::from_secs(agent.cfg.general.max_run_secs),
                )
            } else {
                None
            };
            let batch_api_budget =
                crate::providers::ApiBudget::new(agent.cfg.general.max_api_calls_per_run);
            // C02: 按入队代次原子启动/武装——若检查之后发生了急停，绝不复位 aborted 且立即取消！
            let _arm = if mode != RunMode::Guide {
                let Some(g) = agent.abort.try_arm_guard_for_generation(submitted_gen) else {
                    return Err(anyhow::anyhow!(
                        "desktop_act 启动前检测到急停信号，已取消未执行任何动作"
                    ));
                };
                Some(g)
            } else {
                if agent.abort.try_begin_for_generation(submitted_gen).is_err() {
                    return Err(anyhow::anyhow!(
                        "desktop_act 启动前检测到急停信号，已取消未执行任何动作"
                    ));
                }
                None
            };
            // D08: 首次抓屏走可中断异步抓屏，若抓屏耗时超过 batch_deadline 立即在 deadline 毫秒级切断，0 动作执行！
            let mut snap = agent
                .capture_snapshot_for_mcp(submitted_gen, batch_deadline)
                .await?;
            let check_act_privacy = |s: &crate::types::DesktopSnapshot, blocked: &[String]| -> Result<()> {
                let on_screen = uia::list_non_minimized_windows();
                if let Some((_win_title, hit)) = crate::guard::check_privacy_shield_on_screen(
                    s.capture_rect,
                    s.foreground_window.as_ref(),
                    &on_screen,
                    blocked,
                ) {
                    return Err(anyhow::anyhow!(
                        "隐私盾拦截：当前捕获屏幕存在敏感窗口（命中规则: {hit}），已禁止通过 MCP 执行桌面动作"
                    ));
                }
                Ok(())
            };
            check_act_privacy(&snap, &agent.cfg.safety.blocked_windows)?;

            let mut results = Vec::new();
            let total = actions.len();
            for (idx, act) in actions.iter().enumerate() {
                if agent.abort.is_cancelled_for(submitted_gen) {
                    results.push("已急停中止".to_string());
                    break;
                }
                if batch_deadline
                    .map(|d| tokio::time::Instant::now() >= d)
                    .unwrap_or(false)
                {
                    return Err(anyhow::anyhow!(
                        "desktop_act 批处理触发单任务时长硬熔断（超过 {} 秒），已中止剩余 {} 个动作",
                        agent.cfg.general.max_run_secs,
                        total.saturating_sub(idx)
                    ));
                }
                // C05: 使用详细执行结果，遇到 Partial（如后台已写字但回车失败）或 Skipped 立即中止同批剩余动作！
                let res = agent
                    .execute_single_action_with_limits(
                        act,
                        &snap,
                        mode,
                        batch_deadline,
                        Some(&batch_api_budget),
                    )
                    .await?;
                results.push(res.message);
                if !should_continue_mcp_batch(res.kind) {
                    let remaining = total.saturating_sub(idx + 1);
                    if remaining > 0 {
                        results.push(format!(
                            "批处理已安全中止：第 {} 步结果为 {:?}，未执行剩余 {} 个后续动作",
                            idx + 1,
                            res.kind,
                            remaining
                        ));
                    }
                    break;
                }

                let may_change_ui = matches!(
                    act,
                    Action::Launch { .. }
                        | Action::FocusWindow { .. }
                        | Action::Sleep { .. }
                        | Action::ClickElement { .. }
                        | Action::SetElementText { .. }
                        | Action::ClickNorm { .. }
                        | Action::ClickAbs { .. }
                        | Action::LocateAndClick { .. }
                        | Action::DragNorm { .. }
                        | Action::Scroll { .. }
                        | Action::Hotkey { .. }
                        | Action::TypeText { .. }
                        | Action::CdpNavigate { .. }
                        | Action::CdpEval { .. }
                        | Action::Shell { .. }
                );
                if may_change_ui && idx + 1 < total {
                    tokio::select! {
                        biased;
                        _ = wait_until_cancelled_for(&agent.abort, submitted_gen) => {
                            results.push("已急停中止".to_string());
                            break;
                        }
                        _ = wait_until_optional_deadline(batch_deadline) => {
                            return Err(anyhow::anyhow!(
                                "desktop_act 批处理在步间等待触发单任务时长硬熔断（超过 {} 秒），已中止剩余 {} 个动作",
                                agent.cfg.general.max_run_secs,
                                total.saturating_sub(idx + 1)
                            ));
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_millis(120)) => {}
                    }
                    if agent.abort.is_cancelled_for(submitted_gen) {
                        results.push("已急停中止".to_string());
                        break;
                    }
                    // D02 & D08: 步间刷新同样走可中断硬超时抓屏；超时或失败必须立即中止批处理，绝不沿用过期旧画面！
                    let fresh = require_mid_batch_refresh(
                        agent
                            .capture_snapshot_for_mcp(submitted_gen, batch_deadline)
                            .await,
                        idx,
                        total,
                        &results,
                    )?;
                    check_act_privacy(&fresh, &agent.cfg.safety.blocked_windows)?;
                    snap = fresh;
                }
            }
            Ok(json!([{ "type": "text", "text": results.join("\n") }]))
        }

        "desktop_run_goal" => {
            let goal = args["goal"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("缺少 goal 参数"))?;
            let mode = parse_mode_override(args["mode"].as_str(), agent.cfg.general.mode);
            // 绑定 submitted_gen 与入队纠偏序号原子启动：既防急停竞态，也防启动瞬间误清刚到达的 desktop_steer！
            let report = agent
                .run_goal_with_mode_for_generation_and_steer(
                    goal,
                    mode,
                    submitted_gen,
                    enqueued_steer_seq,
                )
                .await?;
            Ok(json!([{ "type": "text", "text": serde_json::to_string_pretty(&report)? }]))
        }

        "desktop_shell" => {
            let mode = direct_tool_mode(&args, agent.cfg.general.mode);
            if mode == RunMode::Guide {
                return Err(anyhow::anyhow!("Guide 只读模式禁止执行 desktop_shell"));
            }
            if !agent.cfg.general.allow_shell {
                return Err(anyhow::anyhow!("当前配置已禁用 allow_shell"));
            }
            let timeout_secs = match agent.cfg.general.max_run_secs {
                0 => 30,
                secs => secs.min(30),
            };
            let deadline = Some(tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs));
            let cmd = args["command"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("缺少 command 参数"))?;
            let shell_action = Action::Shell {
                command: cmd.to_string(),
            };
            if !agent
                .check_approval(mode, &shell_action, &[])
                .await?
            {
                return Err(anyhow::anyhow!(
                    "安全护栏拦截：高危 Shell 命令已被拒绝执行 ({cmd})"
                ));
            }
            let Some(_arm) = agent.abort.try_arm_guard_for_generation(submitted_gen) else {
                return Err(anyhow::anyhow!(
                    "desktop_shell 启动前检测到急停信号，已取消未执行命令"
                ));
            };
            let out = await_cancellable_for_mcp(
                &agent.abort, submitted_gen, deadline, "desktop_shell",
                tier0::run_powershell_async(cmd, timeout_secs, &agent.abort),
            ).await?;
            let payload = json!([{ "type": "text", "text": out }]);
            ensure_mcp_not_cancelled(&agent.abort, submitted_gen, deadline, "desktop_shell")?;
            Ok(payload)
        }

        "skill_manage" => {
            let act = args["action"].as_str().unwrap_or("list");
            if act == "run" {
                let target = args["name"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("run 操作需要提供 name 参数"))?;
                let mut sk = agent
                    .skills
                    .find_by_name_or_id(target)
                    .ok_or_else(|| anyhow::anyhow!("未找到 Skill: {target}"))?;
                let mode = agent.cfg.general.mode;
                // 仅清理早于本次 skill_manage(run) 入队的陈旧纠偏，保留入队后紧随到达的实时 desktop_steer！
                agent.steering.clear_before(enqueued_steer_seq);
                let rep = agent
                    .replay_skill_with_mode_for_generation(
                        &mut sk,
                        mode,
                        submitted_gen,
                        std::time::Instant::now(),
                    )
                    .await?;
                Ok(json!([{ "type": "text", "text": serde_json::to_string_pretty(&rep)? }]))
            } else {
                let list = agent.skills.list();
                Ok(json!([{ "type": "text", "text": serde_json::to_string_pretty(&list)? }]))
            }
        }

        "desktop_cdp" => {
            if agent.abort.try_begin_for_generation(submitted_gen).is_err() {
                return Err(anyhow::anyhow!(
                    "desktop_cdp 启动前检测到急停信号，已取消未执行浏览器操作"
                ));
            }
            // D13: 为全部 CDP 异步请求统一接入硬超时与急停/定向取消竞速（含返回前代次复检）
            let cdp_deadline = if agent.cfg.general.max_run_secs > 0 {
                Some(
                    tokio::time::Instant::now()
                        + std::time::Duration::from_secs(agent.cfg.general.max_run_secs),
                )
            } else {
                None
            };
            let act = args["action"].as_str().unwrap_or("list");
            let mode = direct_tool_mode(&args, agent.cfg.general.mode);
            if mode == RunMode::Guide && !matches!(act, "list" | "dom") {
                return Err(anyhow::anyhow!("Guide 只读模式禁止浏览器跳转和 JS 执行"));
            }
            let port = match args["port"].as_u64() {
                Some(p) if p > 0 => u16::try_from(p).map_err(|_| anyhow::anyhow!("CDP 端口超出范围"))?,
                _ if agent.cfg.general.cdp_port > 0 => agent.cfg.general.cdp_port,
                _ => {
                    return Err(anyhow::anyhow!(
                        "CDP 已在配置中关闭 (cdp_port=0)；请在 aerodive.toml 显式配置 cdp_port，或在本次工具调用中显式传入 port 参数"
                    ));
                }
            };
            let filter = cdp::CdpTabFilter {
                target_id: args["target_id"].as_str(),
                url_contains: args["url_contains"].as_str(),
            };
            let blocked = &agent.cfg.safety.blocked_windows;
            match act {
                "list" => {
                    let mut tabs = await_cancellable_for_mcp(
                        &agent.abort,
                        submitted_gen,
                        cdp_deadline,
                        "desktop_cdp(list)",
                        cdp::list_page_targets(port),
                    )
                    .await?;
                    // 隐私盾脱敏：隐藏命中敏感黑名单的标签页标题、URL 与调试地址
                    for t in &mut tabs {
                        let hay = format!("{} {}", t.title, t.url);
                        if crate::guard::check_privacy_shield_text(&hay, blocked).is_some() {
                            t.title = "[隐私盾已隐藏敏感标签页]".to_string();
                            t.url = "redacted://privacy-shield".to_string();
                            t.ws_url.clear();
                        }
                    }
                    let payload = json!([{ "type": "text", "text": serde_json::to_string_pretty(&tabs)? }]);
                    // D15: CDP 列表序列化与响应构造完成后再做最终代次与超时复检，杜绝序列化期间取消仍放行旧列表
                    ensure_mcp_not_cancelled(
                        &agent.abort,
                        submitted_gen,
                        cdp_deadline,
                        "desktop_cdp(list)",
                    )?;
                    Ok(payload)
                }
                "navigate" => {
                    let url = args["url"].as_str().ok_or_else(|| anyhow::anyhow!("缺少 url 参数"))?;
                    if let Some(hit) = crate::guard::check_privacy_shield_text(url, blocked) {
                        return Err(anyhow::anyhow!(
                            "隐私盾拦截：目标 URL 命中敏感规则 ({hit})，已禁止 CDP 导航"
                        ));
                    }
                    let nav_act = Action::CdpNavigate {
                        url: url.to_string(),
                    };
                    if !agent
                        .check_approval(mode, &nav_act, &[])
                        .await?
                    {
                        return Err(anyhow::anyhow!("安全护栏拦截：浏览器跳转未获批准 ({url})"));
                    }
                    let target = await_cancellable_for_mcp(
                        &agent.abort,
                        submitted_gen,
                        cdp_deadline,
                        "desktop_cdp(navigate/resolve)",
                        cdp::resolve_matching_target(port, &filter),
                    )
                    .await?;
                    cdp::check_target(&target, port, blocked)?;
                    let msg = await_cancellable_for_mcp(
                        &agent.abort,
                        submitted_gen,
                        cdp_deadline,
                        "desktop_cdp(navigate)",
                        cdp::cdp_navigate_with_ws(&target, url),
                    )
                    .await?;
                    let payload = json!([{ "type": "text", "text": msg }]);
                    ensure_mcp_not_cancelled(
                        &agent.abort,
                        submitted_gen,
                        cdp_deadline,
                        "desktop_cdp(navigate)",
                    )?;
                    Ok(payload)
                }
                "dom" => {
                    let target = await_cancellable_for_mcp(
                        &agent.abort,
                        submitted_gen,
                        cdp_deadline,
                        "desktop_cdp(dom/resolve)",
                        cdp::resolve_matching_target(port, &filter),
                    )
                    .await?;
                    cdp::check_target(&target, port, blocked)?;
                    let dom = await_cancellable_for_mcp(
                        &agent.abort,
                        submitted_gen,
                        cdp_deadline,
                        "desktop_cdp(dom)",
                        cdp::cdp_extract_dom_summary_with_ws(&target),
                    )
                    .await?;
                    let payload = json!([{ "type": "text", "text": dom }]);
                    ensure_mcp_not_cancelled(
                        &agent.abort,
                        submitted_gen,
                        cdp_deadline,
                        "desktop_cdp(dom)",
                    )?;
                    Ok(payload)
                }
                "eval" => {
                    let expr = args["expression"]
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("缺少 expression 参数"))?;
                    let act_check = Action::CdpEval {
                        expression: expr.to_string(),
                    };
                    if !agent
                        .check_approval(mode, &act_check, &[])
                        .await?
                    {
                        return Err(anyhow::anyhow!("安全护栏拦截：高风险浏览器 JS 执行被拒绝"));
                    }
                    let target = await_cancellable_for_mcp(
                        &agent.abort,
                        submitted_gen,
                        cdp_deadline,
                        "desktop_cdp(eval/resolve)",
                        cdp::resolve_matching_target(port, &filter),
                    )
                    .await?;
                    cdp::check_target(&target, port, blocked)?;
                    let res = await_cancellable_for_mcp(
                        &agent.abort,
                        submitted_gen,
                        cdp_deadline,
                        "desktop_cdp(eval)",
                        cdp::cdp_eval_js_with_ws(&target, expr),
                    )
                    .await?;
                    let payload = json!([{ "type": "text", "text": res }]);
                    ensure_mcp_not_cancelled(
                        &agent.abort,
                        submitted_gen,
                        cdp_deadline,
                        "desktop_cdp(eval)",
                    )?;
                    Ok(payload)
                }
                other => Err(anyhow::anyhow!("不支持的 desktop_cdp action: {other}")),
            }
        }

        other => Err(anyhow::anyhow!("未知工具: {other}")),
    }
}

/// 判断 MCP `desktop_act` 批处理是否允许继续执行后续动作：
/// 仅 `Executed` / `Guided` 可继续；遇到 `Partial`（部分成功防重复输入）或 `Skipped` 立即中止同批剩余动作！
fn should_continue_mcp_batch(kind: ActionOutcomeKind) -> bool {
    matches!(kind, ActionOutcomeKind::Executed | ActionOutcomeKind::Guided)
}

/// D02: 校验 MCP `desktop_act` 步间刷新快照结果——刷新失败必须立即返回 Err 中止后续动作，绝不沿用旧画面继续操作
fn require_mid_batch_refresh<T>(
    refresh: Result<T>,
    completed_idx: usize,
    total_actions: usize,
    prior_results: &[String],
) -> Result<T> {
    refresh.map_err(|e| {
        let remaining = total_actions.saturating_sub(completed_idx + 1);
        anyhow::anyhow!(
            "批处理第 {} 步后刷新桌面快照失败，为防基于过期画面误操作已中止剩余 {} 个动作（此前结果: {}）: {e}",
            completed_idx + 1,
            remaining,
            prior_results.join(" | ")
        )
    })
}

async fn wait_until_cancelled_for(abort: &AbortSignal, expected_gen: u64) {
    abort.wait_cancelled_for(expected_gen).await;
}

async fn wait_until_optional_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending::<()>().await,
    }
}

/// D15: 统一最终结果返回前代次与硬超时复检（用于响应序列化、图片 Base64 编码等同步构造之后）
fn ensure_mcp_not_cancelled(
    abort: &AbortSignal,
    expected_gen: u64,
    deadline: Option<tokio::time::Instant>,
    op_name: &str,
) -> Result<()> {
    if abort.is_cancelled_for(expected_gen) {
        return Err(anyhow::anyhow!(
            "{op_name} 返回前检测到急停或取消信号，已丢弃过期结果"
        ));
    }
    if deadline
        .map(|d| tokio::time::Instant::now() >= d)
        .unwrap_or(false)
    {
        return Err(anyhow::anyhow!(
            "{op_name} 返回前触发单任务时长硬熔断，已丢弃过期结果"
        ));
    }
    Ok(())
}

fn build_inspect_payload(snap: &crate::types::DesktopSnapshot, include_img: bool) -> Result<Value> {
    let summary = serialize_inspect_within_budget(snap, 24_000)?;
    if include_img {
        let b64 = base64::engine::general_purpose::STANDARD.encode(&snap.jpeg_bytes);
        Ok(json!([
            { "type": "text", "text": summary },
            { "type": "image", "data": b64, "mimeType": "image/jpeg" }
        ]))
    } else {
        Ok(json!([{ "type": "text", "text": summary }]))
    }
}

/// D13: MCP 异步操作统一可取消封装（执行前检 + 事件驱动 select 竞速 + 返回前复检代次与超时，绝不放行过期结果）
async fn await_cancellable_for_mcp<T, F>(
    abort: &AbortSignal,
    expected_gen: u64,
    deadline: Option<tokio::time::Instant>,
    op_name: &str,
    fut: F,
) -> Result<T>
where
    F: std::future::Future<Output = Result<T>>,
{
    ensure_mcp_not_cancelled(abort, expected_gen, deadline, op_name)?;
    let res = tokio::select! {
        biased;
        _ = wait_until_cancelled_for(abort, expected_gen) => {
            return Err(anyhow::anyhow!("{op_name} 执行期间被急停或取消信号中止"));
        }
        _ = wait_until_optional_deadline(deadline) => {
            return Err(anyhow::anyhow!("{op_name} 执行期间触发单任务时长硬熔断"));
        }
        r = fut => r,
    };
    ensure_mcp_not_cancelled(abort, expected_gen, deadline, op_name)?;
    res
}

/// 在字节预算内裁剪 elements 列表再序列化，保证输出始终是合法 UTF-8 与完整合法 JSON
fn serialize_inspect_within_budget(
    snap: &crate::types::DesktopSnapshot,
    max_bytes: usize,
) -> Result<String> {
    let mut keep = snap.elements.len();
    loop {
        let lines: Vec<String> = snap
            .elements
            .iter()
            .take(keep)
            .map(|e| e.compact_line())
            .collect();
        let payload = json!({
            "backend": snap.backend,
            "capture_ms": snap.capture_ms,
            "uia_ms": snap.uia_ms,
            "ocr_ms": snap.ocr_ms,
            "uia_count": snap.uia_count,
            "ocr_count": snap.ocr_count,
            "dirty_rects": snap.dirty_rects,
            "capture_rect": snap.capture_rect,
            "image_size": [snap.image_width, snap.image_height],
            "foreground_window": snap.foreground_window,
            "elements_total": snap.elements.len(),
            "elements_returned": lines.len(),
            "elements_truncated": keep < snap.elements.len(),
            "elements": lines,
        });
        let s = serde_json::to_string_pretty(&payload)?;
        if s.len() <= max_bytes || keep == 0 {
            return Ok(s);
        }
        keep = (keep * 3 / 4).min(keep.saturating_sub(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DesktopSnapshot, UiElement};

    #[test]
    fn rc12_filter_window_metadata_before_serializing() {
        let win = |s: &str| crate::types::WindowInfo {
            title: s.into(), class_name: "sample".into(), hwnd: 1, pid: 1,
            is_foreground: false, rect: crate::types::Rect::new(0, 0, 120, 120),
        };
        let out = filtered_windows(vec![win("safe"), win("private tab")], &["private".into()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].title, "safe");
    }

    #[tokio::test]
    async fn rc12_guide_is_read_only_even_for_direct_tool_calls() {
        let mut cfg = AppConfig::default();
        cfg.general.mode = RunMode::Guide;
        cfg.general.allow_shell = true;
        let overlay = NativeOverlay::start(false, RunMode::Guide);
        let mut agent = AeroDiveAgent::new(cfg, AbortSignal::new(), overlay, false);
        assert_eq!(parse_mode_override(Some("drive"), RunMode::Guide), RunMode::Guide);
        assert!(!agent.check_approval(RunMode::Guide, &Action::Sleep { ms: 1 }, &[]).await.unwrap());
        for (tool, args) in [
            ("desktop_shell", json!({"mode":"drive","command":"Write-Output sample"})),
            ("desktop_cdp", json!({"action":"eval","mode":"drive","expression":"1+1"})),
            ("desktop_cdp", json!({"action":"navigate","url":"https://example.invalid"})),
        ] {
            let err = handle_agent_tool(&mut agent, tool, args, 0).await.unwrap_err();
            assert!(err.to_string().contains("Guide"), "{err}");
        }
    }

    #[tokio::test]
    async fn rc12_rejects_unapproved_js_before_connecting_to_cdp() {
        let mut cfg = AppConfig::default();
        cfg.general.mode = RunMode::Drive;
        let overlay = NativeOverlay::start(false, RunMode::Drive);
        let mut agent = AeroDiveAgent::new(cfg, AbortSignal::new(), overlay, false);
        for expr in ["document['cookie']", "localStorage['clear']()", "window['open']()", "document.forms[0]['submit']()", "unknownTask()"] {
            let args = json!({"action":"eval","port":1,"expression":expr});
            let err = handle_agent_tool(&mut agent, "desktop_cdp", args, 0).await.unwrap_err();
            assert!(err.to_string().contains("安全护栏"), "{err}");
        }
        let query = Action::CdpEval { expression: "document.title".into() };
        assert!(agent.check_approval(RunMode::Drive, &query, &[]).await.unwrap());
        assert!(!agent.check_approval(RunMode::Approve, &query, &[]).await.unwrap());
    }

    #[test]
    fn test_serialize_inspect_budget_valid_utf8_json() {
        let mut els = Vec::new();
        for i in 1..=200 {
            els.push(UiElement {
                id: i,
                control_type: "Button".into(),
                name: format!("超长中文按钮名称测试数据编号_{i}_提交订单与报表导出"),
                automation_id: format!("btn_{i}"),
                value: String::new(),
                rect: Rect::new(10, 20, 100, 30),
                is_enabled: true,
                is_offscreen: false,
            });
        }
        let snap = DesktopSnapshot {
            backend: "dxgi".into(),
            capture_ms: 5,
            uia_ms: 40,
            ocr_ms: 35,
            uia_count: 190,
            ocr_count: 10,
            capture_rect: Rect::new(0, 0, 1920, 1080),
            image_width: 1280,
            image_height: 720,
            jpeg_bytes: vec![],
            frame_hash: 0,
            dirty_rects: 1,
            foreground_window: None,
            elements: els,
        };
        let out = serialize_inspect_within_budget(&snap, 2048).expect("should serialize");
        assert!(out.len() <= 2048);
        let parsed: Value = serde_json::from_str(&out).expect("must be valid json");
        assert_eq!(parsed["elements_truncated"].as_bool(), Some(true));
        assert!(parsed["elements_returned"].as_u64().unwrap() < 200);
    }

    #[tokio::test]
    async fn test_mcp_stop_cancels_all_queued_tasks_and_allows_post_stop_task() {
        let abort = AbortSignal::new();
        let lock = Arc::new(Mutex::new(()));

        // 模拟任务 A 正在占用桌面锁，任务 B、C 先后入队排队
        let active_guard = lock.clone().lock_owned().await;
        let gen_b = abort.current_generation();
        let gen_c = abort.current_generation();

        let abort_b = abort.clone();
        let lock_b = Arc::clone(&lock);
        let task_b = tokio::spawn(async move {
            let _g = lock_b.lock().await;
            should_run_queued_task(&abort_b, gen_b)
        });

        let abort_c = abort.clone();
        let lock_c = Arc::clone(&lock);
        let task_c = tokio::spawn(async move {
            let _g = lock_c.lock().await;
            should_run_queued_task(&abort_c, gen_c)
        });

        // 让 B、C 充分进入等待队列
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        // 用户在 A 运行期间触发 desktop_stop，然后 A 退出并释放锁
        abort.trigger();
        drop(active_guard);

        // 此前排队的 B、C 必须全部被判定为已取消，绝不继续执行
        assert!(!task_b.await.unwrap(), "急停前排队的任务 B 必须取消");
        assert!(!task_c.await.unwrap(), "急停前排队的任务 C 必须取消");

        // 急停之后新提交的任务 D 必须可以正常启动
        let gen_d = abort.current_generation();
        assert!(
            should_run_queued_task(&abort, gen_d),
            "急停之后新提交的任务 D 应允许启动"
        );

        // C02 竞态回归：即便最后一次外部检查后 1 纳秒突然触发急停，handle_agent_tool 也绝不能复位急停或执行动作
        let cfg = AppConfig::default();
        let overlay = NativeOverlay::start(false, RunMode::Drive);
        let mut agent = AeroDiveAgent::new(cfg, abort.clone(), overlay, false);
        let stale_gen = abort.current_generation();
        abort.trigger(); // 模拟刚过外部检查就急停
        let stale_res = handle_agent_tool(
            &mut agent,
            "desktop_act",
            json!({
                "mode": "drive",
                "actions": [{ "type": "sleep", "ms": 10 }]
            }),
            stale_gen,
        )
        .await;
        assert!(stale_res.is_err(), "过期代次的 desktop_act 必须拒绝执行");
        assert!(
            abort.is_aborted(),
            "过期代次任务尝试进入绝不能把 aborted 复位为 false"
        );

        // C05: MCP 批处理遇 Partial 或 Skipped 必须立即停止，绝不继续执行后续动作
        assert!(should_continue_mcp_batch(ActionOutcomeKind::Executed));
        assert!(!should_continue_mcp_batch(ActionOutcomeKind::Partial));
        assert!(!should_continue_mcp_batch(ActionOutcomeKind::Skipped));
    }

    #[test]
    fn test_d07_mcp_desktop_windows_respects_background_and_guide_modes() {
        let abort = AbortSignal::new();
        let steering = SteeringQueue::new();
        let overlay = NativeOverlay::start(false, RunMode::Background);
        let tracker = McpCancellationTracker::new();
        let blocked = vec!["bitwarden".to_string()];

        // D07: Background 模式下调用 desktop_windows(focus_title) 必须被拒绝，与 Action::FocusWindow 保持一致
        let focus_bg = try_handle_lock_free_tool(
            "desktop_windows",
            &json!({ "focus_title": "记事本" }),
            &abort,
            &steering,
            &overlay,
            &blocked,
            RunMode::Background,
            &tracker,
        )
        .expect("should handle desktop_windows");
        assert!(
            focus_bg.is_err(),
            "Background 模式下 desktop_windows(focus_title) 必须拒绝抢占焦点"
        );
        assert!(focus_bg.unwrap_err().to_string().contains("Background"));

        // Guide 模式下同样禁止 focus_title 与剪贴板写入
        let focus_guide = try_handle_lock_free_tool(
            "desktop_windows",
            &json!({ "focus_title": "记事本" }),
            &abort,
            &steering,
            &overlay,
            &blocked,
            RunMode::Guide,
            &tracker,
        )
        .expect("should handle desktop_windows");
        assert!(focus_guide.is_err());

        let clip_guide = try_handle_lock_free_tool(
            "desktop_clipboard",
            &json!({ "set_text": "hello" }),
            &abort,
            &steering,
            &overlay,
            &blocked,
            RunMode::Guide,
            &tracker,
        )
        .expect("should handle desktop_clipboard");
        assert!(clip_guide.is_err());

        // Approve 无头模式下禁止自动写入剪贴板
        let clip_approve = try_handle_lock_free_tool(
            "desktop_clipboard",
            &json!({ "set_text": "hello" }),
            &abort,
            &steering,
            &overlay,
            &blocked,
            RunMode::Approve,
            &tracker,
        )
        .expect("should handle desktop_clipboard");
        assert!(clip_approve.is_err());

        // Background 模式下纯列出窗口（不传 focus_title）仍然允许
        let list_bg = try_handle_lock_free_tool(
            "desktop_windows",
            &json!({}),
            &abort,
            &steering,
            &overlay,
            &blocked,
            RunMode::Background,
            &tracker,
        )
        .expect("should handle desktop_windows");
        assert!(list_bg.is_ok(), "Background 模式下仅列出窗口应允许");
    }

    #[test]
    fn test_mcp_notifications_cancelled_targets_active_and_queued_requests() {
        let abort = AbortSignal::new();
        let tracker = Arc::new(McpCancellationTracker::new());

        // 请求 1 正在运行，请求 2、3 排队等待
        let stop_gen_1 = tracker.enqueue("n:1");
        let stop_gen_2 = tracker.enqueue("n:2");
        let stop_gen_3 = tracker.enqueue("n:3");

        let (exec_gen_1, guard_1) = tracker
            .try_begin_execution("n:1", stop_gen_1, &abort)
            .expect("req 1 should begin");

        // 1. 取消排队中的请求 2：不得触发正在运行的请求 1 急停
        tracker.on_cancel_notification(Some("n:2"), &abort);
        assert!(
            !abort.is_cancelled_for(exec_gen_1),
            "取消排队请求 2 不得影响正在运行的请求 1"
        );
        assert!(
            tracker.check_before_lock("n:2", stop_gen_2).is_err(),
            "已取消的排队请求 2 必须被跳过"
        );

        // 2. 取消正在运行的请求 1：立刻触发急停信号！
        tracker.on_cancel_notification(Some("n:1"), &abort);
        assert!(
            abort.is_cancelled_for(exec_gen_1),
            "取消正在运行的请求 1 必须立刻触发急停"
        );
        drop(guard_1);

        // 3. 请求 1 结束后，未被取消的排队请求 3 仍可正常获得新代次启动执行
        let (exec_gen_3, _guard_3) = tracker
            .try_begin_execution("n:3", stop_gen_3, &abort)
            .expect("未取消的请求 3 应允许正常启动");
        assert!(!abort.is_stale_generation(exec_gen_3));

        // 4. 全局 desktop_stop 必须同时作废活跃请求 3 与所有此前排队请求 4
        let stop_gen_4 = tracker.enqueue("n:4");
        tracker.on_global_stop(&abort);
        assert!(abort.is_cancelled_for(exec_gen_3));
        assert!(tracker.check_before_lock("n:4", stop_gen_4).is_err());
    }

    #[test]
    fn test_d02_mid_batch_refresh_failure_aborts_before_next_action() {
        let mut writes = 0usize;
        let prior = vec!["第 1 步执行成功".to_string()];
        let refreshed: Result<()> = require_mid_batch_refresh(
            Err(anyhow::anyhow!("mock frame 2 capture failed")),
            0,
            2,
            &prior,
        );
        if refreshed.is_ok() {
            writes += 1;
        }
        assert!(refreshed.is_err(), "第二帧抓屏刷新失败必须立即返回 Err 中止批处理");
        assert_eq!(writes, 0, "刷新失败后绝不能基于旧画面执行后续写入动作");
        let msg = refreshed.unwrap_err().to_string();
        assert!(msg.contains("刷新桌面快照失败") && msg.contains("剩余 1 个动作"));
    }

    #[tokio::test]
    async fn test_d08_desktop_act_initial_capture_enforces_hard_deadline() {
        let mut cfg = AppConfig::default();
        cfg.general.max_run_secs = 1;
        cfg.general.enable_trace = false;
        cfg.capture.ocr_mode = "off".into();
        cfg.safety.blocked_windows.clear();

        let abort = AbortSignal::new();
        let overlay = NativeOverlay::start(false, RunMode::Drive);
        let mut agent = AeroDiveAgent::new(cfg, abort.clone(), overlay, false);

        // 模拟首次抓屏耗时 1.35 秒（通过短暂占用 capturer 互斥锁，零侵入复现慢抓屏），
        // 验证 max_run_secs=1 下 desktop_act 必须在 ~1.0 秒精准熔断且绝不执行后续动作！
        let capturer_lock = Arc::clone(&agent.capturer);
        let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
        let holder = std::thread::spawn(move || {
            let _guard = capturer_lock.lock().unwrap();
            let _ = locked_tx.send(());
            std::thread::sleep(std::time::Duration::from_millis(1350));
        });
        locked_rx.await.unwrap();

        let gen = abort.current_generation();
        let started = std::time::Instant::now();
        let res = handle_agent_tool(
            &mut agent,
            "desktop_act",
            json!({
                "mode": "drive",
                "actions": [{ "type": "sleep", "ms": 300 }]
            }),
            gen,
        )
        .await;
        let elapsed = started.elapsed();

        assert!(res.is_err(), "首次抓屏超时必须立刻返回 Err 中止，绝不能继续执行动作");
        let err_msg = res.unwrap_err().to_string();
        assert!(
            err_msg.contains("时长硬熔断"),
            "报错应明确指出触发时长硬熔断，实际: {err_msg}"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(1250),
            "1 秒硬超时必须在 ~1.0s 切断首次抓屏，不应等到 1.35s 以后（实际耗时 {:?}）",
            elapsed
        );
        let _ = holder.join();
    }

    #[tokio::test]
    async fn test_d10_desktop_inspect_recovers_after_stop_and_rejects_stale_gen() {
        let mut cfg = AppConfig::default();
        cfg.general.enable_trace = false;
        cfg.capture.ocr_mode = "off".into();
        cfg.safety.blocked_windows.clear();

        let abort = AbortSignal::new();
        let overlay = NativeOverlay::start(false, RunMode::Drive);
        let mut agent = AeroDiveAgent::new(cfg, abort.clone(), overlay, false);

        // 1. 模拟先入队的过期请求，随后触发 desktop_stop 急停
        let stale_gen = abort.current_generation();
        abort.trigger();
        assert!(abort.is_aborted());

        let stale_res = handle_agent_tool(
            &mut agent,
            "desktop_inspect",
            json!({ "include_image": false }),
            stale_gen,
        )
        .await;
        assert!(stale_res.is_err(), "急停前的过期 desktop_inspect 必须被拒绝");
        assert!(abort.is_aborted(), "过期 desktop_inspect 绝不能复位 aborted");

        // 2. 急停之后新提交的 desktop_inspect（持有最新代次）必须能正常恢复观察桌面，不再持续报急停！
        let fresh_gen = abort.current_generation();
        let fresh_res = handle_agent_tool(
            &mut agent,
            "desktop_inspect",
            json!({ "include_image": false }),
            fresh_gen,
        )
        .await;
        assert!(
            fresh_res.is_ok(),
            "急停之后新提交的 desktop_inspect 应正常恢复观察桌面，实际错误: {:?}",
            fresh_res.err()
        );
        assert!(
            !abort.is_aborted(),
            "急停后的新观察请求启动时应已原子清除遗留的 aborted 标志"
        );
    }

    #[tokio::test]
    async fn test_d13_desktop_cdp_list_cancels_in_flight_and_discards_late_response() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock cdp");
        let port = listener.local_addr().unwrap().port();
        let (req_seen_tx, req_seen_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

        // 模拟本地 CDP /json/list 慢响应：收到请求后通知测试端，待收到释放信号再回传标签页列表
        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let _ = req_seen_tx.send(());
                let _ = release_rx.await;
                let body = r#"[{"id":"t1","type":"page","title":"Demo","url":"https://example.com","webSocketDebuggerUrl":"ws://127.0.0.1/t1"}]"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let mut cfg = AppConfig::default();
        cfg.general.enable_trace = false;
        cfg.general.cdp_port = port;
        cfg.safety.blocked_windows.clear();

        let abort = AbortSignal::new();
        let overlay = NativeOverlay::start(false, RunMode::Drive);
        let mut agent = AeroDiveAgent::new(cfg, abort.clone(), overlay, false);

        // 场景 A：CDP list 在途期间触发急停 -> 必须在服务端尚未释放响应前立即返回 Err 中止！
        let gen = abort.current_generation();
        let abort_bg = abort.clone();
        let trigger_task = tokio::spawn(async move {
            let _ = req_seen_rx.await;
            abort_bg.trigger();
            // 故意延迟 120ms 再释放响应，验证 desktop_cdp 早已主动取消而不等服务端回包
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            let _ = release_tx.send(());
        });

        let started = std::time::Instant::now();
        let res = handle_agent_tool(
            &mut agent,
            "desktop_cdp",
            json!({ "action": "list", "port": port }),
            gen,
        )
        .await;
        let elapsed = started.elapsed();

        assert!(res.is_err(), "运行中的 desktop_cdp(list) 收到急停必须返回 Err 取消");
        assert!(
            elapsed < std::time::Duration::from_millis(100),
            "事件驱动取消应在服务端回包前快速中断（实际耗时 {:?}）",
            elapsed
        );

        // 场景 B：await_cancellable_for_mcp 返回边界同时触发急停 -> 绝不接受迟到结果
        let gen2 = abort.current_generation();
        abort.try_begin_for_generation(gen2).unwrap();
        let abort_sync = abort.clone();
        let race_res: Result<&'static str> = await_cancellable_for_mcp(
            &abort,
            gen2,
            None,
            "desktop_cdp(list)",
            async move {
                abort_sync.trigger();
                Ok("stale-tabs")
            },
        )
        .await;
        assert!(
            race_res.is_err(),
            "返回瞬间同时触发急停时必须丢弃过期 CDP 列表"
        );

        let _ = trigger_task.await;
        srv.abort();
    }

    #[test]
    fn test_d15_post_encoding_and_serialization_cancel_rejects_stale_payload() {
        let abort = AbortSignal::new();
        let gen = abort.current_generation();
        abort.try_begin_for_generation(gen).unwrap();

        let snap = DesktopSnapshot {
            backend: "test".into(),
            capture_ms: 1,
            uia_ms: 0,
            ocr_ms: 0,
            uia_count: 0,
            ocr_count: 0,
            capture_rect: Rect::new(0, 0, 1920, 1080),
            image_width: 1280,
            image_height: 720,
            jpeg_bytes: vec![0xFF, 0xD8, 0xFF, 0xD9],
            frame_hash: 0,
            dirty_rects: 0,
            foreground_window: None,
            elements: vec![],
        };

        // 1. 模拟图片 Base64 编码完成后、返回前触发取消：最终代次复检必须拒绝返回旧画面
        let _payload = build_inspect_payload(&snap, true).expect("encode inspect payload");
        abort.trigger();
        let post_encode_err = ensure_mcp_not_cancelled(&abort, gen, None, "desktop_inspect");
        assert!(
            post_encode_err.is_err(),
            "图片 Base64 编码期间触发取消后绝不能返回旧数据"
        );

        // 2. 模拟 CDP 列表序列化期间触发硬超时：最终超时复检必须拒绝返回旧列表
        let gen2 = abort.current_generation();
        abort.try_begin_for_generation(gen2).unwrap();
        let expired = Some(tokio::time::Instant::now() - std::time::Duration::from_millis(1));
        let post_ser_err = ensure_mcp_not_cancelled(&abort, gen2, expired, "desktop_cdp(list)");
        assert!(
            post_ser_err.is_err(),
            "CDP 列表序列化期间触发硬超时后绝不能返回旧数据"
        );
    }
}
