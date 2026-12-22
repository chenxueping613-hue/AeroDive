use aerodive::agent::{AeroDiveAgent, SteeringQueue};
use aerodive::cdp;
use aerodive::config::AppConfig;
use aerodive::doctor;
use aerodive::dpi;
use aerodive::guard::{install_kill_switch, AbortSignal};
use aerodive::i18n as ui;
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
    about = ui::ABOUT.get()
)]
struct Cli {
    #[arg(help = ui::HELP_CONFIG.get())]
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,

    #[arg(help = ui::HELP_MODE.get())]
    #[arg(short, long, global = true)]
    mode: Option<CliMode>,

    #[arg(help = ui::HELP_PROVIDER.get())]
    #[arg(long, global = true)]
    provider: Option<String>,

    #[arg(help = ui::HELP_MODEL.get())]
    #[arg(long, global = true)]
    model: Option<String>,

    #[arg(help = ui::HELP_OCR.get())]
    #[arg(long, global = true)]
    ocr: Option<String>,

    #[arg(help = ui::HELP_HIDE.get())]
    #[arg(long, global = true)]
    no_overlay: bool,

    #[arg(long,global=true,help=ui::HELP_LANG.get(),value_name="auto|zh-CN|zh-TW|en|ja|ko")]
    lang: Option<String>,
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
    #[command(about = ui::HELP_DOCTOR.get())]
    Doctor,
    #[command(about = ui::HELP_APP.get())]
    App,
    #[command(about = ui::HELP_INIT.get())]
    Init {
        #[arg(default_value = "aerodive.toml")]
        path: PathBuf,
        #[arg(short, long)]
        force: bool,
    },
    #[command(about = ui::HELP_INSPECT.get())]
    Inspect {
        #[arg(help = ui::HELP_SAVE.get())]
        #[arg(short, long)]
        save: Option<PathBuf>,
        #[arg(help = ui::HELP_JSON.get())]
        #[arg(long)]
        json: bool,
    },
    #[command(about = ui::HELP_RUN.get())]
    Run {
        #[arg(help = ui::HELP_GOAL.get())]
        goal: String,
    },
    #[command(about = ui::HELP_CHAT.get())]
    Chat,
    #[command(about = ui::HELP_VOICE.get())]
    Voice {
        #[arg(help = ui::HELP_LOOP.get())]
        #[arg(long)]
        hotkey_loop: bool,
        #[arg(help = ui::HELP_WAIT.get())]
        #[arg(long, default_value_t = 12)]
        max_wait_secs: u64,
    },
    #[command(about = ui::HELP_BROWSER.get())]
    LaunchBrowser {
        #[arg(long, default_value_t = 9222)]
        port: u16,
        #[arg(long)]
        url: Option<String>,
    },
    #[command(about = ui::HELP_MCP.get())]
    Mcp,
    #[command(about = ui::HELP_SKILLS.get())]
    Skills {
        #[command(subcommand)]
        action: SkillCmd,
    },
    #[command(about = ui::HELP_DEMO.get())]
    OverlayDemo {
        #[arg(long, default_value_t = 4)]
        secs: u64,
    },
}

#[derive(Subcommand)]
enum SkillCmd {
    #[command(about = ui::HELP_LIST.get())]
    List,
    #[command(about = ui::HELP_PLAY.get())]
    Run { name: String },
}

#[tokio::main]
async fn main() -> Result<()> {
    run_cli()
        .await
        .map_err(|err| anyhow!("{}", ui::error_message(&format!("{err:#}"))))
}

async fn run_cli() -> Result<()> {
    dpi::init_dpi_awareness();
    // Resolve explicit language before clap constructs subcommands and help.
    let args: Vec<_> = std::env::args_os().collect();
    let mut iter = args.iter().skip(1);
    let mut requested = None;
    while let Some(a) = iter.next() {
        if a == "--" {
            break;
        }
        if a == "--lang" {
            requested = iter.next().and_then(|s| s.to_str());
        }
        if let Some(tag) = a.to_str().and_then(|s| s.strip_prefix("--lang=")) {
            requested = Some(tag);
        }
    }
    ui::configure(requested, "auto")?;
    let cli = Cli::parse_from(args);

    // 日志全部输出至 stderr，绝不污染 MCP 的 stdout JSON-RPC 流
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    #[cfg(target_os = "macos")]
    if cli.command.is_none() && std::env::current_dir()? == std::path::Path::new("/") {
        let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("Missing HOME"))?;
        let dir = PathBuf::from(home).join("Library/Application Support/AeroDive");
        std::fs::create_dir_all(&dir)?;
        std::env::set_current_dir(dir)?;
    }
    let cmd = cli.command.unwrap_or(Commands::App);

    if let Commands::Init { path, force } = &cmd {
        if path.exists() && !force {
            return Err(anyhow!("{}: {}", ui::EXISTS.get(), path.display()));
        }
        AppConfig::write_default_template(path)?;
        println!("{}: {}", ui::SAVED.get(), path.display());
        println!("{}", ui::EDIT.get());
        return Ok(());
    }

    if let Commands::LaunchBrowser { port, url } = &cmd {
        let msg = cdp::launch_debug_browser(*port, url.as_deref())?;
        println!("{msg}");
        return Ok(());
    }

    let mut cfg = AppConfig::load_or_default(cli.config.as_deref())?;
    ui::configure(cli.lang.as_deref(), &cfg.general.language)?;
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
                        "message":format!("{} ({hit})",ui::PRIVACY.get()),
                        "foreground_window": serde_json::Value::Null,
                        "elements": [],
                    });
                    println!("{}", serde_json::to_string_pretty(&blocked_json)?);
                    std::process::exit(2);
                }
                return Err(anyhow::anyhow!("{} ({hit})", ui::PRIVACY.get()));
            }

            if let Some(path) = save {
                std::fs::write(&path, &snap.jpeg_bytes)?;
                eprintln!("{}: {}", ui::IMAGE.get(), path.display());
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
                println!("=== AeroDive {} ===", ui::HELP_INSPECT.get());
                println!(
                    "{}: {}x{} @ ({},{}) | {}: {}x{} | DPI: {}",
                    ui::DESKTOP.get(),
                    geom.virtual_rect.width,
                    geom.virtual_rect.height,
                    geom.virtual_rect.x,
                    geom.virtual_rect.y,
                    ui::PRIMARY.get(),
                    geom.primary_rect.width,
                    geom.primary_rect.height,
                    geom.dpi_x
                );
                println!(
                    "{}: {} ({} ms, dirty_rects={}) | UIA: {} ms ({}) | OCR: {} ms ({}) | JPEG: {}x{} ({} KB)",ui::CAPTURE.get(),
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
                    println!(
                        "{}: \"{}\" [{}]",
                        ui::FOREGROUND.get(),
                        win.title,
                        win.class_name
                    );
                }
                println!("{}: {}", ui::ELEMENTS.get(), snap.elements.len());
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
            println!("=== AeroDive v0.4.1 · {} ===", ui::HELP_CHAT.get());
            println!(
                "{}: {} | {}: {} | OCR: {} | {}: Esc ×2",
                ui::HELP_MODEL.get(),
                agent.router.planner_summary(),
                ui::MODE.get(),
                agent.cfg.general.mode,
                agent.cfg.capture.ocr_mode,
                ui::STOP.get()
            );
            println!("{}: /mode <drive|background|approve|guide> | /windows | /skills | /voice | /quit\n",ui::COMMANDS.get());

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
                        _ => println!("{}: drive | background | approve | guide", ui::MODE.get()),
                    }
                    agent.overlay.set_status(
                        PillState::Idle,
                        agent.cfg.general.mode,
                        ui::SWITCH.render(&[&ui::mode(agent.cfg.general.mode)]),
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
                        println!("{}", ui::EMPTY.get());
                    } else {
                        for sk in list {
                            println!(
                                "[{}] {} ({}: {}, {}: {})",
                                sk.id,
                                sk.name,
                                ui::STEPS.get(),
                                sk.steps.len(),
                                ui::HITS.get(),
                                sk.hit_count
                            );
                        }
                    }
                    continue;
                }

                let goal = if input_line == "/voice" {
                    agent.overlay.set_status(
                        PillState::Listening,
                        agent.cfg.general.mode,
                        ui::LISTEN.get(),
                    );
                    println!("🎤 {}", ui::LISTEN.get());
                    let vcfg = agent.cfg.voice.clone();
                    let utt =
                        tokio::task::spawn_blocking(move || voice::record_utterance_vad(&vcfg, 12))
                            .await??;
                    let snap_jpeg = capture_safe_voice_screenshot(&agent);
                    let text =
                        voice::transcribe_utterance(&agent.cfg.voice, &utt, snap_jpeg.as_deref())
                            .await?;
                    println!("{}: {text}", ui::COMMANDS.get());
                    text
                } else {
                    input_line.to_string()
                };

                match agent.run_goal(&goal).await {
                    Ok(rep) => {
                        println!(
                            "{}: success={} | tier0={} | skill={:?} | {}ms\n{}: {}",
                            ui::RESULT.get(),
                            rep.success,
                            rep.used_tier0,
                            rep.used_skill,
                            rep.total_ms,
                            ui::SUMMARY.get(),
                            rep.summary
                        );
                        if let Some(ref html) = rep.replay_html {
                            println!("{}: {html}", ui::REPLAY.get());
                        }
                        println!();
                    }
                    Err(err) => {
                        println!("{}", ui::ERROR.render(&[&err]));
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
                    println!("{} (Ctrl+C)", ui::VOICE_KEY.render(&[&hk]));
                    agent.overlay.set_status(
                        PillState::Idle,
                        agent.cfg.general.mode,
                        ui::VOICE_KEY.render(&[&hk]),
                    );
                    tokio::task::spawn_blocking(move || wait_for_hotkey(&hk)).await??;
                }
                agent.overlay.set_status(
                    PillState::Listening,
                    agent.cfg.general.mode,
                    ui::LISTEN.get(),
                );
                println!("🎤 {}", ui::LISTEN.get());
                let vcfg = agent.cfg.voice.clone();
                let utt = tokio::task::spawn_blocking(move || {
                    voice::record_utterance_vad(&vcfg, max_wait_secs)
                })
                .await??;
                println!(
                    "{} ms · {} [{}]",
                    utt.duration_ms,
                    ui::TRANSCRIBE.get(),
                    agent.cfg.voice.mode
                );

                let snap_jpeg = capture_safe_voice_screenshot(&agent);
                let goal =
                    voice::transcribe_utterance(&agent.cfg.voice, &utt, snap_jpeg.as_deref())
                        .await?;
                println!("{}: {goal}", ui::COMMANDS.get());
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
                    println!("{} ({})", ui::EMPTY.get(), cfg.general.skills_dir.display());
                } else {
                    for sk in list {
                        println!(
                            "[{}] {} | {}: \"{}\" | {}: {} | {}: {}",
                            sk.id,
                            sk.name,
                            ui::TRIGGER.get(),
                            sk.trigger_goal,
                            ui::STEPS.get(),
                            sk.steps.len(),
                            ui::HITS.get(),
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
                    .ok_or_else(|| anyhow!("{}: {name}", ui::MISSING.get()))?;
                let rep = agent
                    .replay_skill(&mut sk, std::time::Instant::now())
                    .await?;
                println!("{}", serde_json::to_string_pretty(&rep)?);
            }
        },

        Commands::OverlayDemo { secs } => {
            let overlay = NativeOverlay::start(true, RunMode::Guide);
            overlay.set_status(PillState::Guide, RunMode::Guide, ui::DEMO.get());
            overlay.highlight(Rect::new(260, 180, 320, 140), ui::DEMO.get(), secs * 1000);
            println!("{} ({secs}s)", ui::DEMO.get());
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
        tracing::warn!("{} ({hit})", ui::PRIVACY.get());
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
        "停" | "停止"
            | "取消"
            | "急停"
            | "中止"
            | "キャンセル"
            | "止めて"
            | "정지"
            | "중지"
            | "취소"
            | "멈춰"
            | "stop"
            | "cancel"
            | "abort"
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

    println!("{}", ui::START.get());
    println!("{}", ui::TOGGLE.render(&[&hotkey]));
    println!("{}", ui::STEER.render(&[&hotkey]));
    println!("{}", ui::BRAKE.get());

    overlay.set_status(
        PillState::Idle,
        cfg.general.mode,
        ui::BAR.render(&[&hotkey]),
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
                println!("{}", ui::EXIT.get());
                break;
            }
            CommandBarEvent::Stop => {
                overlay.clear_highlight();
                overlay.set_status(PillState::Aborted, live_mode.get(), ui::ABORT.get());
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
                    ui::LIVE_MODE.render(&[&ui::mode(next_mode)])
                } else {
                    ui::SWITCH.render(&[&ui::mode(next_mode)])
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
                ov.set_status(PillState::Listening, mode, ui::LISTEN.get());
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
                        ov.set_status(PillState::Idle, mode, ui::SILENT.get());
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
                        Ok(_) => ov.set_status(PillState::Idle, mode, ui::NO_TEXT.get()),
                        Err(e) => ov.set_status(
                            PillState::Idle,
                            mode,
                            ui::TRANSCRIBE_FAIL
                                .render(&[&aerodive::types::truncate_str(&e.to_string(), 24)]),
                        ),
                    }
                });
            }
            CommandBarEvent::SubmitText(text) => {
                if is_stop_command(&text) {
                    abort.trigger();
                    overlay.set_status(PillState::Aborted, live_mode.get(), ui::ABORT.get());
                    continue;
                }

                // 若当前已有任务在运行：直接通过 SteeringQueue 注入中途实时纠偏指令！
                let Some(run_guard) = BusyGuard::try_acquire(&busy) else {
                    steering.push(&text);
                    overlay.set_status(
                        PillState::Acting,
                        live_mode.get(),
                        ui::STEERED.render(&[&aerodive::types::truncate_str(&text, 22)]),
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
                                "{}: success={} ({}ms) | {}",
                                ui::RESULT.get(),
                                rep.success,
                                rep.total_ms,
                                rep.summary
                            );
                            if let Some(ref html) = rep.replay_html {
                                tracing::info!("{}: {html}", ui::REPLAY.get());
                            }
                        }
                        Err(err) => {
                            tracing::error!("{}", ui::ERROR.render(&[&err]));
                            run_overlay.set_status(
                                PillState::Aborted,
                                run_live_mode.get(),
                                ui::ERROR.render(&[&aerodive::types::truncate_str(
                                    &err.to_string(),
                                    26,
                                )]),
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
    fn multilingual_stop_commands_cancel_at_enqueue() {
        for input in ["急停", "取消", "STOP", "止めて", "중지"] {
            let abort = AbortSignal::new();
            let request = BarRequest::at_input(
                CommandBarEvent::SubmitText(input.into()),
                &abort,
                &SteeringQueue::new(),
            );
            assert!(matches!(request.event, CommandBarEvent::Stop));
            assert!(abort.is_aborted());
        }
        assert!(!is_stop_command("don't stop"));
    }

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
