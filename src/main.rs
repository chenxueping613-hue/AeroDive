use aerodive::agent::{AeroDiveAgent, SteeringQueue};
use aerodive::cdp;
use aerodive::config::AppConfig;
use aerodive::doctor;
use aerodive::dpi;
use aerodive::guard::{install_kill_switch, AbortSignal};
use aerodive::mcp;
use aerodive::overlay::{
    spawn_interactive_command_bar_with_handler, wait_for_hotkey, CommandBarEvent, NativeOverlay,
    PillState,
};
use aerodive::skill::SkillStore;
use aerodive::types::{Rect, RunMode, SharedRunMode};
use aerodive::uia;
use aerodive::voice;
use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand, ValueEnum};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "aerodive",
    version,
    about = "AeroDive — Windows / macOS native desktop AI agent"
)]
struct Cli {
    /// 指定配置文件路径（默认读取当前目录 aerodive.toml）
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,

    /// 覆写运行模式: drive | background | approve | guide
    #[arg(short, long, global = true)]
    mode: Option<CliMode>,

    /// 覆写主大脑后端（全面禁止 Claude/Anthropic，其他任意模型均可，如 openai | gemini | qwen | deepseek | zhipu | kimi | doubao | openrouter | ollama | lmstudio | vllm | custom）
    #[arg(long, global = true)]
    provider: Option<String>,

    /// 覆写主大脑模型名称
    #[arg(long, global = true)]
    model: Option<String>,

    /// 覆写 系统 OCR 模式: auto | always | off
    #[arg(long, global = true)]
    ocr: Option<String>,

    /// 关闭桌面透明悬浮层
    #[arg(long, global = true)]
    no_overlay: bool,

    /// 可选子命令；省略子命令（例如直接双击 exe）默认启动常驻桌面指挥官模式 `app`
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliMode {
    Drive,
    Background,
    Approve,
    Guide,
}

impl From<CliMode> for RunMode {
    fn from(m: CliMode) -> Self {
        match m {
            CliMode::Drive => RunMode::Drive,
            CliMode::Background => RunMode::Background,
            CliMode::Approve => RunMode::Approve,
            CliMode::Guide => RunMode::Guide,
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    /// 一键全项体检：排查多屏、系统权限、离线 中文 OCR 语言包、麦克风、热键冲突与模型配置
    Doctor,
    /// 启动常驻桌面指挥官模式（原生顶部悬浮指挥条 + 全局热键随处呼出 + 任务中途实时插嘴纠偏 + 一键语音/急停）
    App,
    /// 生成带中文注释的 aerodive.toml 配置文件
    Init {
        #[arg(default_value = "aerodive.toml")]
        path: PathBuf,
        #[arg(short, long)]
        force: bool,
    },
    /// 实测当前桌面的 原生抓屏、DPI、辅助功能控件树 + 系统 中文 OCR 混合感知与 SoM 标注渲染
    Inspect {
        /// 将带 SoM 编号框的截图保存到指定路径（例如 preview.jpg）
        #[arg(short, long)]
        save: Option<PathBuf>,
        /// 以 JSON 格式输出完整控件与 OCR 清单
        #[arg(long)]
        json: bool,
    },
    /// 执行一条高层自然语言桌面任务（结束后自动生成 runs/<时间>/replay.html 离线回放报告）
    Run {
        /// 自然语言指令，例如 "打开记事本" 或 "在浏览器里搜索 Rust 教程"
        goal: String,
    },
    /// 启动交互式持续对话桌面控制终端
    Chat,
    /// 启动中文/英文语音控制（支持 VAD 自动起止与 Alt+Space 热键循环唤醒）
    Voice {
        /// 循环监听模式（每次按下 Alt+Space 唤醒录音并执行）
        #[arg(long)]
        hotkey_loop: bool,
        /// 单次录音最长等待秒数
        #[arg(long, default_value_t = 12)]
        max_wait_secs: u64,
    },
    /// 一键启动带独立调试配置的 Edge / Chrome，用于解锁 0.2 秒浏览器 CDP 降维操控
    LaunchBrowser {
        #[arg(long, default_value_t = 9222)]
        port: u16,
        #[arg(long)]
        url: Option<String>,
    },
    /// 启动标准 MCP Server (JSON-RPC 2.0 over stdio，含 11 个桌面/CDP/实时纠偏工具)
    Mcp,
    /// 管理或高速回放已自动沉淀的 Skill 记忆
    Skills {
        #[command(subcommand)]
        action: SkillCmd,
    },
    /// 演示 原生透明悬浮胶囊与全屏荧光高亮框（不操作键鼠）
    OverlayDemo {
        #[arg(long, default_value_t = 4)]
        secs: u64,
    },
}

#[derive(Subcommand)]
enum SkillCmd {
    /// 列出全部已沉淀 Skill
    List,
    /// 按名称或 ID 高速回放一条 Skill
    Run { name: String },
}

#[tokio::main]
async fn main() -> Result<()> {
    dpi::init_dpi_awareness();
    let cli = Cli::parse();

    // 日志全部输出至 stderr，绝不污染 MCP 的 stdout JSON-RPC 流
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    #[cfg(target_os="macos")]
    if cli.command.is_none() && std::env::current_dir()? == std::path::Path::new("/") {
        let home=std::env::var_os("HOME").ok_or_else(||anyhow!("Missing HOME"))?;
        let dir=PathBuf::from(home).join("Library/Application Support/AeroDive");
        std::fs::create_dir_all(&dir)?;
        std::env::set_current_dir(dir)?;
    }
    let cmd = cli.command.unwrap_or(Commands::App);

    if let Commands::Init { path, force } = &cmd {
        if path.exists() && !force {
            return Err(anyhow!(
                "配置文件已存在: {}（如需覆盖请追加 --force）",
                path.display()
            ));
        }
        AppConfig::write_default_template(path)?;
        println!("已生成配置模板: {}", path.display());
        println!("请编辑该文件填入 API Key（或设置环境变量），然后运行 `aerodive inspect` 或双击启动 `aerodive app`！");
        return Ok(());
    }

    if let Commands::LaunchBrowser { port, url } = &cmd {
        let msg = cdp::launch_debug_browser(*port, url.as_deref())?;
        println!("{msg}");
        return Ok(());
    }

    let mut cfg = AppConfig::load_or_default(cli.config.as_deref())?;
    if let Some(m) = cli.mode {
        cfg.general.mode = m.into();
    }
    if let Some(p) = cli.provider {
        cfg.planner.provider = p;
    }
    if let Some(m) = cli.model {
        cfg.planner.model = m;
    }
    if let Some(o) = cli.ocr {
        cfg.capture.ocr_mode = o;
    }
    if cli.no_overlay {
        cfg.overlay.enabled = false;
    }
    cfg.validate_policy()?;

    let abort = AbortSignal::new();
    install_kill_switch(abort.clone(), &cfg.safety);

    match cmd {
        Commands::Init { .. } | Commands::LaunchBrowser { .. } => unreachable!(),

        Commands::Doctor => {
            doctor::run_doctor(&cfg).await;
        }

        Commands::App => {
            run_desktop_app_daemon(cfg, abort).await?;
        }

        Commands::Inspect { save, json } => {
            let geom = dpi::get_screen_geometry();
            let overlay = NativeOverlay::start(false, cfg.general.mode);
            let blocked = cfg.safety.blocked_windows.clone();
            let agent = AeroDiveAgent::new(cfg, abort, overlay, false);
            let snap = agent.capture_snapshot()?;

            let on_screen = uia::list_non_minimized_windows();
            if let Some((_title, hit)) = aerodive::guard::check_privacy_shield_on_screen(
                snap.capture_rect,
                snap.foreground_window.as_ref(),
                &on_screen,
                &blocked,
            ) {
                // 与 MCP desktop_inspect 保持完全一致的零泄漏策略：拒绝落盘、拒绝输出前景窗及任何控件清单
                if json {
                    let blocked_json = serde_json::json!({
                        "blocked_by_privacy_shield": true,
                        "matched_rule": hit,
                        "message": format!("隐私盾拦截：同屏存在敏感窗口（命中规则: {hit}），已拒绝保存截图及导出控件清单"),
                        "foreground_window": serde_json::Value::Null,
                        "elements": [],
                    });
                    println!("{}", serde_json::to_string_pretty(&blocked_json)?);
                    std::process::exit(2);
                }
                return Err(anyhow::anyhow!(
                    "隐私盾拦截：同屏存在敏感窗口（命中规则: {hit}），已拒绝保存截图与输出控件清单"
                ));
            }

            if let Some(path) = save {
                std::fs::write(&path, &snap.jpeg_bytes)?;
                eprintln!("已保存带 SoM 编号标注的截图: {}", path.display());
            }

            if json {
                let out = serde_json::json!({
                    "geometry": geom,
                    "backend": snap.backend,
                    "capture_ms": snap.capture_ms,
                    "uia_ms": snap.uia_ms,
                    "ocr_ms": snap.ocr_ms,
                    "uia_count": snap.uia_count,
                    "ocr_count": snap.ocr_count,
                    "dirty_rects": snap.dirty_rects,
                    "jpeg_kb": snap.jpeg_bytes.len() / 1024,
                    "image_size": [snap.image_width, snap.image_height],
                    "frame_hash": format!("{:#018x}", snap.frame_hash),
                    "foreground_window": snap.foreground_window,
                    "elements": snap.elements,
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("=== AeroDive v0.4 桌面感知体检报告 ===");
                println!(
                    "虚拟桌面: {}x{} @ ({},{}) | 主屏: {}x{} | DPI: {}",
                    geom.virtual_rect.width,
                    geom.virtual_rect.height,
                    geom.virtual_rect.x,
                    geom.virtual_rect.y,
                    geom.primary_rect.width,
                    geom.primary_rect.height,
                    geom.dpi_x
                );
                println!(
                    "抓屏引擎: {} ({} ms, dirty_rects={}) | UIA: {} ms ({}项) | 系统 OCR: {} ms ({}项) | 压缩图: {}x{} ({} KB)",
                    snap.backend,
                    snap.capture_ms,
                    snap.dirty_rects,
                    snap.uia_ms,
                    snap.uia_count,
                    snap.ocr_ms,
                    snap.ocr_count,
                    snap.image_width,
                    snap.image_height,
                    snap.jpeg_bytes.len() / 1024
                );
                if let Some(ref win) = snap.foreground_window {
                    println!("前景窗口: \"{}\" [{}]", win.title, win.class_name);
                }
                println!(
                    "融合后可精准点击元素: 共 {} 个（前 25 个预览）",
                    snap.elements.len()
                );
                for el in snap.elements.iter().take(25) {
                    println!("  {}", el.compact_line());
                }
            }
        }

        Commands::Run { goal } => {
            let overlay = NativeOverlay::start(cfg.overlay.enabled, cfg.general.mode);
            let mut agent = AeroDiveAgent::new(cfg, abort, overlay, true);
            let report = agent.run_goal(&goal).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }

        Commands::Chat => {
            let overlay = NativeOverlay::start(cfg.overlay.enabled, cfg.general.mode);
            let mut agent = AeroDiveAgent::new(cfg, abort, overlay, true);
            println!("=== AeroDive v0.4 交互控制台 ===");
            println!(
                "主大脑: {} | 模式: {} | OCR: {} | 急停: 动鼠标或双击 Esc",
                agent.router.planner_summary(),
                agent.cfg.general.mode,
                agent.cfg.capture.ocr_mode
            );
            println!("命令: /mode <drive|background|approve|guide> | /windows | /skills | /voice | /quit\n");

            let stdin = io::stdin();
            loop {
                print!("aerodive [{}]> ", agent.cfg.general.mode);
                io::stdout().flush()?;
                let mut line = String::new();
                if stdin.read_line(&mut line)? == 0 {
                    break;
                }
                let input_line = line.trim();
                if input_line.is_empty() {
                    continue;
                }
                if input_line == "/quit" || input_line == "/exit" {
                    break;
                }
                if let Some(rest) = input_line.strip_prefix("/mode ") {
                    match rest.trim() {
                        "drive" => agent.cfg.general.mode = RunMode::Drive,
                        "background" => agent.cfg.general.mode = RunMode::Background,
                        "approve" => agent.cfg.general.mode = RunMode::Approve,
                        "guide" => agent.cfg.general.mode = RunMode::Guide,
                        _ => println!("可选模式: drive | background | approve | guide"),
                    }
                    agent.overlay.set_status(
                        PillState::Idle,
                        agent.cfg.general.mode,
                        format!("已切换至 {} 模式", agent.cfg.general.mode),
                    );
                    continue;
                }
                if input_line == "/windows" {
                    for w in uia::list_visible_windows()
                        .iter()
                        .filter(|w| {
                            aerodive::guard::check_privacy_shield(
                                Some(w),
                                &agent.cfg.safety.blocked_windows,
                            )
                            .is_none()
                        })
                        .take(20)
                    {
                        println!(
                            "  {} \"{}\" ({}x{})",
                            if w.is_foreground { "*" } else { " " },
                            w.title,
                            w.rect.width,
                            w.rect.height
                        );
                    }
                    continue;
                }
                if input_line == "/skills" {
                    let list = agent.skills.list();
                    if list.is_empty() {
                        println!("  (暂无已沉淀 Skill，成功运行多步任务后会自动保存)");
                    } else {
                        for sk in list {
                            println!(
                                "  [{}] {} ({} 步, 命中 {} 次)",
                                sk.id,
                                sk.name,
                                sk.steps.len(),
                                sk.hit_count
                            );
                        }
                    }
                    continue;
                }

                let goal = if input_line == "/voice" {
                    agent
                        .overlay
                        .set_status(PillState::Listening, agent.cfg.general.mode, "正在聆听语音...");
                    println!("🎤 请开始说话（说完停顿自动识别）...");
                    let vcfg = agent.cfg.voice.clone();
                    let utt = tokio::task::spawn_blocking(move || voice::record_utterance_vad(&vcfg, 12))
                        .await??;
                    let snap_jpeg = capture_safe_voice_screenshot(&agent);
                    let text =
                        voice::transcribe_utterance(&agent.cfg.voice, &utt, snap_jpeg.as_deref())
                            .await?;
                    println!("🗣️ 识别到指令: {text}");
                    text
                } else {
                    input_line.to_string()
                };

                match agent.run_goal(&goal).await {
                    Ok(rep) => {
                        println!(
                            "结果: success={} | tier0={} | skill={:?} | 耗时 {}ms\n摘要: {}",
                            rep.success, rep.used_tier0, rep.used_skill, rep.total_ms, rep.summary
                        );
                        if let Some(ref html) = rep.replay_html {
                            println!("电影级离线回放页: {html}");
                        }
                        println!();
                    }
                    Err(err) => {
                        println!("执行出错: {err}\n");
                    }
                }
            }
        }

        Commands::Voice {
            hotkey_loop,
            max_wait_secs,
        } => {
            let overlay = NativeOverlay::start(cfg.overlay.enabled, cfg.general.mode);
            let mut agent = AeroDiveAgent::new(cfg, abort, overlay, true);
            loop {
                if hotkey_loop {
                    let hk = agent.cfg.overlay.hotkey.clone();
                    println!("按 {hk} 唤醒语音操控（Ctrl+C 退出）...");
                    agent.overlay.set_status(
                        PillState::Idle,
                        agent.cfg.general.mode,
                        format!("按 {hk} 唤醒语音"),
                    );
                    tokio::task::spawn_blocking(move || wait_for_hotkey(&hk)).await??;
                }
                agent
                    .overlay
                    .set_status(PillState::Listening, agent.cfg.general.mode, "正在聆听...");
                println!("🎤 正在聆听（说完停顿自动结束）...");
                let vcfg = agent.cfg.voice.clone();
                let utt = tokio::task::spawn_blocking(move || {
                    voice::record_utterance_vad(&vcfg, max_wait_secs)
                })
                .await??;
                println!("录音完成 ({} ms)，正在转写 [{}]...", utt.duration_ms, agent.cfg.voice.mode);

                let snap_jpeg = capture_safe_voice_screenshot(&agent);
                let goal =
                    voice::transcribe_utterance(&agent.cfg.voice, &utt, snap_jpeg.as_deref()).await?;
                println!("🗣️ 指令: {goal}");
                if !goal.trim().is_empty() {
                    let rep = agent.run_goal(&goal).await?;
                    println!("✅ {} ({} ms)", rep.summary, rep.total_ms);
                }
                if !hotkey_loop {
                    break;
                }
            }
        }

        Commands::Mcp => {
            mcp::serve_mcp_stdio(cfg, abort).await?;
        }

        Commands::Skills { action } => match action {
            SkillCmd::List => {
                let store = SkillStore::new(&cfg.general.skills_dir);
                let list = store.list();
                if list.is_empty() {
                    println!("暂无已保存 Skill（目录: {}）", cfg.general.skills_dir.display());
                } else {
                    for sk in list {
                        println!(
                            "[{}] {} | 触发: \"{}\" | {} 步 | 命中 {} 次",
                            sk.id,
                            sk.name,
                            sk.trigger_goal,
                            sk.steps.len(),
                            sk.hit_count
                        );
                    }
                }
            }
            SkillCmd::Run { name } => {
                let overlay = NativeOverlay::start(cfg.overlay.enabled, cfg.general.mode);
                let mut agent = AeroDiveAgent::new(cfg, abort, overlay, true);
                let mut sk = agent
                    .skills
                    .find_by_name_or_id(&name)
                    .ok_or_else(|| anyhow!("未找到 Skill: {name}"))?;
                let rep = agent.replay_skill(&mut sk, std::time::Instant::now()).await?;
                println!("{}", serde_json::to_string_pretty(&rep)?);
            }
        },

        Commands::OverlayDemo { secs } => {
            let overlay = NativeOverlay::start(true, RunMode::Guide);
            overlay.set_status(PillState::Guide, RunMode::Guide, "AeroDive v0.4 原生悬浮窗演示中");
            overlay.highlight(
                Rect::new(260, 180, 320, 140),
                "荧光指引框 · 完全点击穿透",
                secs * 1000,
            );
            println!("正在展示原生透明顶置悬浮胶囊与荧光指引框 ({secs} 秒)...");
            tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
        }
    }

    Ok(())
}

/// 仅在 Gemini Live 模式且通过同屏隐私盾校验时，才附带当前屏幕截图发送给语音通道
fn capture_safe_voice_screenshot(agent: &AeroDiveAgent) -> Option<Vec<u8>> {
    if !agent.cfg.voice.mode.eq_ignore_ascii_case("gemini_live") {
        return None;
    }
    let snap = agent.capture_snapshot().ok()?;
    let on_screen = uia::list_non_minimized_windows();
    if let Some((_title, hit)) = aerodive::guard::check_privacy_shield_on_screen(
        snap.capture_rect,
        snap.foreground_window.as_ref(),
        &on_screen,
        &agent.cfg.safety.blocked_windows,
    ) {
        tracing::warn!(
            "隐私盾拦截：同屏存在敏感窗口（命中规则: {hit}），语音转写已自动省略屏幕截图外传"
        );
        return None;
    }
    Some(snap.jpeg_bytes)
}

/// 入队时固定时序信息，避免后台任务第一次被调度时误清除新急停或新纠偏。
struct BarRequest {
    event: CommandBarEvent,
    generation: u64,
    steer_cutoff: u64,
}

fn is_stop_command(text: &str) -> bool {
    matches!(
        text.trim().to_lowercase().as_str(),
        "停" | "停止" | "取消" | "stop" | "abort"
    )
}

impl BarRequest {
    fn at_input(event: CommandBarEvent, abort: &AbortSignal, steering: &SteeringQueue) -> Self {
        let generation = abort.current_generation();
        let event = match event {
            CommandBarEvent::SubmitText(ref text) if is_stop_command(text) => CommandBarEvent::Stop,
            other => other,
        };
        // 直接在入队处触发，确保排在按钮事件之前、尚未运行的任务也会失效。
        if matches!(event, CommandBarEvent::Stop | CommandBarEvent::Quit) {
            abort.trigger();
        }
        Self {
            event,
            generation,
            steer_cutoff: steering.current_seq(),
        }
    }

    fn is_stale(&self, abort: &AbortSignal) -> bool {
        matches!(
            self.event,
            CommandBarEvent::SubmitText(_) | CommandBarEvent::TriggerVoice
        ) && abort.is_stale_generation(self.generation)
    }
}

/// 回收任务（含取消、异常退出或尚未被轮询）时，自动释放运行权。
struct BusyGuard(Arc<AtomicBool>);

impl BusyGuard {
    fn try_acquire(busy: &Arc<AtomicBool>) -> Option<Self> {
        busy.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self(Arc::clone(busy)))
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// 常驻桌面指挥官模式（双击 exe 直接进入）：
/// 顶部透明状态胶囊 + Alt+Space 随处呼出原生交互输入框 + 后台任务执行 + 运行中途随时插嘴纠偏与即时切模式
async fn run_desktop_app_daemon(mut cfg: AppConfig, abort: AbortSignal) -> Result<()> {
    let overlay = NativeOverlay::start(true, cfg.general.mode);
    let steering = SteeringQueue::new();
    let live_mode = SharedRunMode::new(cfg.general.mode);
    let busy = Arc::new(AtomicBool::new(false));
    let voice_busy = Arc::new(AtomicBool::new(false));

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<BarRequest>();
    let hotkey = cfg.overlay.hotkey.clone();
    let bar_tx = tx.clone();
    let bar_abort = abort.clone();
    let bar_steering = steering.clone();
    spawn_interactive_command_bar_with_handler(&hotkey, move |event| {
        let _ = bar_tx.send(BarRequest::at_input(event, &bar_abort, &bar_steering));
    });

    println!("=== AeroDive v0.4 常驻桌面指挥官已启动 ===");
    println!("• 按 {hotkey} 随时呼出/收起顶部悬浮指挥条（输入指令回车即执行）");
    println!("• 任务执行中途再按 {hotkey} 输入或点 [语音]/[模式]，可实时纠偏并即时切模式！");
    println!("• 动鼠标或双击 Esc 或点 [急停] 按钮 10ms 立即刹停 | 点 [退出] 或 Ctrl+C 退出程序");

    overlay.set_status(
        PillState::Idle,
        cfg.general.mode,
        format!("按 {hotkey} 呼出指挥条 · 双击 Esc 急停"),
    );

    while let Some(request) = rx.recv().await {
        if request.is_stale(&abort) {
            continue;
        }
        let BarRequest {
            event,
            generation,
            steer_cutoff,
        } = request;
        match event {
            CommandBarEvent::Quit => {
                overlay.clear_highlight();
                println!("收到指挥条退出指令，AeroDive 常驻桌面指挥官已安全退出。");
                break;
            }
            CommandBarEvent::Stop => {
                overlay.clear_highlight();
                overlay.set_status(PillState::Aborted, live_mode.get(), "已触发急停");
            }
            CommandBarEvent::CycleMode => {
                let next_mode = match live_mode.get() {
                    RunMode::Approve => RunMode::Drive,
                    RunMode::Drive => RunMode::Background,
                    RunMode::Background => RunMode::Guide,
                    RunMode::Guide => RunMode::Approve,
                };
                cfg.general.mode = next_mode;
                live_mode.set(next_mode);
                let label = if busy.load(Ordering::SeqCst) {
                    format!("运行中已即时切换模式 -> {next_mode}")
                } else {
                    format!("已切换模式 -> {next_mode}")
                };
                tracing::info!("{label}");
                let state = if busy.load(Ordering::SeqCst) {
                    if next_mode == RunMode::Guide {
                        PillState::Guide
                    } else {
                        PillState::Acting
                    }
                } else {
                    PillState::Idle
                };
                overlay.set_status(state, next_mode, label);
            }
            CommandBarEvent::TriggerVoice => {
                let Some(voice_guard) = BusyGuard::try_acquire(&voice_busy) else {
                    continue;
                };
                // 直接复用已按 --config 加载好的 cfg.voice，不重载默认配置
                let vcfg_rec = cfg.voice.clone();
                let vcfg_asr = cfg.voice.clone();
                let voice_abort = abort.clone();
                let voice_steering = steering.clone();
                let ov = overlay.clone();
                let mode = live_mode.get();
                let tx_voice = tx.clone();
                ov.set_status(PillState::Listening, mode, "正在聆听语音指令...");
                tokio::spawn(async move {
                    let rec_abort = voice_abort.clone();
                    // spawn_blocking 无法从外部强制取消，持有互斥权到麦克风真正释放。
                    let rec = tokio::task::spawn_blocking(move || {
                        let result = voice::record_utterance_vad_until(&vcfg_rec, 12, || {
                            rec_abort.is_stale_generation(generation)
                        });
                        (voice_guard, result)
                    })
                    .await;
                    if voice_abort.is_stale_generation(generation) {
                        return;
                    }
                    let Ok((_guard, Ok(utt))) = rec else {
                        ov.set_status(PillState::Idle, mode, "未检测到语音输入");
                        return;
                    };
                    let result = tokio::select! {
                        biased;
                        _ = voice_abort.wait_stale_generation(generation) => return,
                        result = voice::transcribe_utterance(&vcfg_asr, &utt, None) => result,
                    };
                    if voice_abort.is_stale_generation(generation) {
                        return;
                    }
                    match result {
                        Ok(text) if !text.trim().is_empty() => {
                            // 保留录音启动时的代次，防止转写完成和主循环取出文本间发生急停。
                            let _ = tx_voice.send(BarRequest {
                                event: CommandBarEvent::SubmitText(text),
                                generation,
                                steer_cutoff: voice_steering.current_seq(),
                            });
                        }
                        Ok(_) => ov.set_status(PillState::Idle, mode, "未识别到有效内容"),
                        Err(e) => ov.set_status(
                            PillState::Idle,
                            mode,
                            format!(
                                "语音转写失败: {}",
                                aerodive::types::truncate_str(&e.to_string(), 24)
                            ),
                        ),
                    }
                });
            }
            CommandBarEvent::SubmitText(text) => {
                if is_stop_command(&text) {
                    abort.trigger();
                    overlay.set_status(PillState::Aborted, live_mode.get(), "已响应口令急停");
                    continue;
                }

                // 若当前已有任务在运行：直接通过 SteeringQueue 注入中途实时纠偏指令！
                let Some(run_guard) = BusyGuard::try_acquire(&busy) else {
                    steering.push(&text);
                    overlay.set_status(
                        PillState::Acting,
                        live_mode.get(),
                        format!(
                            "实时纠偏已注入: {}",
                            aerodive::types::truncate_str(&text, 22)
                        ),
                    );
                    continue;
                };

                // 空闲状态：在后台异步启动新桌面目标（共享 live_mode 支持运行中途即时切模式）
                let run_cfg = cfg.clone();
                let run_abort = abort.clone();
                let run_overlay = overlay.clone();
                let run_steer = steering.clone();
                let run_live_mode = live_mode.clone();

                tokio::spawn(async move {
                    let _guard = run_guard;
                    let mut agent = AeroDiveAgent::with_steering(
                        run_cfg,
                        run_abort,
                        run_overlay.clone(),
                        run_steer,
                        true,
                    )
                    .with_live_mode(run_live_mode.clone());
                    match agent
                        .run_goal_with_mode_for_generation_and_steer(
                            &text,
                            run_live_mode.get(),
                            generation,
                            steer_cutoff,
                        )
                        .await
                    {
                        Ok(rep) => {
                            tracing::info!(
                                "目标完成: success={} ({}ms) | {}",
                                rep.success,
                                rep.total_ms,
                                rep.summary
                            );
                            if let Some(ref html) = rep.replay_html {
                                tracing::info!("离线回放页: {html}");
                            }
                        }
                        Err(err) => {
                            tracing::error!("执行失败: {err}");
                            run_overlay.set_status(
                                PillState::Aborted,
                                run_live_mode.get(),
                                format!(
                                    "出错: {}",
                                    aerodive::types::truncate_str(&err.to_string(), 26)
                                ),
                            );
                        }
                    }
                });
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_desktop_commands_preserve_steering_and_cannot_rearm_after_stop() {
        let abort = AbortSignal::new();
        let steering = SteeringQueue::new();
        let capture = |event| BarRequest::at_input(event, &abort, &steering);
        steering.push("obsolete");
        let request = capture(CommandBarEvent::SubmitText("old".into()));
        let voice = capture(CommandBarEvent::TriggerVoice);
        steering.push("during startup");
        steering.clear_before(request.steer_cutoff);
        assert_eq!(steering.drain_all(), ["during startup"]);
        let stop = capture(CommandBarEvent::Stop);
        assert!(!stop.is_stale(&abort));
        assert!(request.is_stale(&abort) && voice.is_stale(&abort));
        assert!(abort.try_begin_for_generation(request.generation).is_err());
        let fresh = capture(CommandBarEvent::SubmitText("new".into()));
        assert!(abort.try_begin_for_generation(fresh.generation).is_ok());
        let delayed_voice = BarRequest {
            event: CommandBarEvent::SubmitText("late voice".into()),
            generation: voice.generation,
            steer_cutoff: steering.current_seq(),
        };
        assert!(delayed_voice.is_stale(&abort));
        let typed_stop = capture(CommandBarEvent::SubmitText(" STOP ".into()));
        assert!(matches!(typed_stop.event, CommandBarEvent::Stop));
        assert!(fresh.is_stale(&abort));
    }

    #[tokio::test]
    async fn desktop_voice_and_goal_slots_are_independent_and_released_on_cancellation() {
        let voice = Arc::new(AtomicBool::new(false));
        let goal = Arc::new(AtomicBool::new(false));
        let goal_guard = BusyGuard::try_acquire(&goal).unwrap();
        let voice_guard = BusyGuard::try_acquire(&voice).unwrap();
        assert!(BusyGuard::try_acquire(&voice).is_none());
        assert!(BusyGuard::try_acquire(&goal).is_none());
        let task = tokio::spawn(async move {
            let _guard = voice_guard;
            std::future::pending::<()>().await;
        });
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(BusyGuard::try_acquire(&voice).is_some());
        assert!(BusyGuard::try_acquire(&goal).is_none());
        drop(goal_guard);
        assert!(BusyGuard::try_acquire(&goal).is_some());
    }
}
