use crate::i18n as ui;
use crate::capture::{hash_distance, ScreenCapturer};
use crate::cdp;
use crate::config::AppConfig;
use crate::dpi;
use crate::guard::{
    assess_action_risk, check_privacy_shield_on_screen, is_action_allowed_in_background,
    is_slow_app, AbortSignal, LoopGuard,
};
use crate::input;
use crate::overlay::{confirm_native_dialog, NativeOverlay, PillState};
use crate::providers::prompt;
use crate::providers::{ApiBudget, ProviderRouter};
use crate::skill::{capture_skill_step, resolve_skill_step, Skill, SkillStep, SkillStore};
use crate::tier0;
use crate::trace::TraceRecorder;
use crate::types::{
    Action, DesktopSnapshot, Rect, RiskLevel, RunMode, RunReport, SharedRunMode, StepRecord,
};
use crate::uia;
use anyhow::{anyhow, Result};
use chrono::Utc;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// 任务运行期间实时插嘴纠偏队列（Mid-flight Steering，带单调序号防启动竞态）
/// 支持悬浮指挥条、语音或 MCP 在任务执行中途动态注入新指示；通过入队快照 `cutoff_seq`
/// 仅清理早于本次任务提交的陈旧纠偏，绝不误删任务排队/启动间隙刚到达的实时纠偏指令！
#[derive(Clone, Default)]
pub struct SteeringQueue {
    items: Arc<Mutex<VecDeque<(u64, String)>>>,
    next_seq: Arc<AtomicU64>,
    notify: Arc<tokio::sync::Notify>,
}

impl SteeringQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn current_seq(&self) -> u64 {
        self.next_seq.load(Ordering::SeqCst)
    }

    pub fn push(&self, note: impl Into<String>) {
        let s = note.into();
        if s.trim().is_empty() {
            return;
        }
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst).saturating_add(1);
        {
            let mut guard = self.items.lock().unwrap_or_else(|e| e.into_inner());
            guard.push_back((seq, s.trim().to_string()));
        }
        self.notify.notify_waiters();
    }

    pub fn drain_all(&self) -> Vec<String> {
        let mut guard = self.items.lock().unwrap_or_else(|e| e.into_inner());
        guard.drain(..).map(|(_, text)| text).collect()
    }

    pub fn has_pending(&self) -> bool {
        let guard = self.items.lock().unwrap_or_else(|e| e.into_inner());
        !guard.is_empty()
    }

    /// 事件驱动等待新纠偏指令到达（先 pin+enable 再检队列，零轮询延迟、零丢唤醒）
    pub async fn wait_pending(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.has_pending() {
                return;
            }
            notified.await;
        }
    }

    pub fn clear(&self) {
        let mut guard = self.items.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }

    /// 仅清理序号 `<= cutoff_seq` 的陈旧纠偏指令，保留所有在任务提交之后新注入的实时纠偏！
    pub fn clear_before(&self, cutoff_seq: u64) {
        let mut guard = self.items.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|(seq, _)| *seq > cutoff_seq);
    }
}

/// 动作执行结果分类：严格区分实际执行成功、仅指引展示、审批跳过与部分成功，
/// 杜绝 Guide 指引或跳过动作污染 Skill 录制缓存，并防止后台部分成功被误判为完全失败触发重复输入
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionOutcomeKind {
    Executed,
    Guided,
    Skipped,
    Partial,
}

#[derive(Debug, Clone)]
pub struct ActionExecutionResult {
    pub kind: ActionOutcomeKind,
    pub message: String,
}

impl ActionExecutionResult {
    fn executed(message: String) -> Self {
        Self {
            kind: ActionOutcomeKind::Executed,
            message,
        }
    }
    fn guided(message: String) -> Self {
        Self {
            kind: ActionOutcomeKind::Guided,
            message,
        }
    }
    fn skipped(message: String) -> Self {
        Self {
            kind: ActionOutcomeKind::Skipped,
            message,
        }
    }
    fn partial(message: String) -> Self {
        Self {
            kind: ActionOutcomeKind::Partial,
            message,
        }
    }
}

/// Skill 回放中途失败后交由多模态大脑接管的决策结果
#[derive(Debug, Clone)]
pub(crate) enum SkillTakeoverPlan {
    /// 命中安全/隐私硬阻断，或已执行过不可重复的高副作用操作：禁止盲目重跑，安全停机交人工确认
    StopSafely(String),
    /// 保留已完成步骤与历史上下文并重新抓屏，指示大脑仅完成剩余部分、严禁从头重复
    ContinueWithHistory {
        history: Vec<StepRecord>,
        steering_note: String,
    },
}

/// 判定已执行的 Skill 步骤中是否包含不可自动重跑的高风险/外部副作用操作：
fn requires_js_confirmation(action: &Action) -> bool {
    matches!(action, Action::CdpEval { expression } if !crate::guard::is_unattended_cdp_query(expression))
}

/// 综合检查执行当帧落盘的 `rec.high_risk`、动作本身风险评级以及高风险点击结果文本，绝不因接管时无 elements 而降级！
fn has_irreversible_executed_step(steps: &[StepRecord]) -> bool {
    steps.iter().any(|rec| {
        if rec.high_risk {
            return true;
        }
        let outcome_low = rec.outcome.to_lowercase();
        rec.actions.iter().any(|act| {
            if requires_js_confirmation(act) || matches!(act, Action::Shell { .. }) || assess_action_risk(act, &[]).0 == RiskLevel::High {
                return true;
            }
            // 防呆兜底：若历史点击动作结果文本命中高危标签（如“确认支付”/“删除”/“Pay Now”），同样视为不可逆高风险步骤
            matches!(
                act,
                Action::ClickElement { .. }
                    | Action::ClickNorm { .. }
                    | Action::ClickAbs { .. }
                    | Action::LocateAndClick { .. }
            ) && crate::guard::match_high_risk_label(&outcome_low).is_some()
        })
    })
}

/// 根据 Skill 部分回放结果构造安全接管方案（保留已完成步骤，避免重置空历史导致重复录入/重复操作）
pub(crate) fn plan_skill_takeover(
    skill_name: &str,
    completed_steps: Vec<StepRecord>,
    failure_summary: &str,
) -> SkillTakeoverPlan {
    if failure_summary.contains("隐私盾拦截")
        || failure_summary.contains("UIPI 权限隔离")
        || failure_summary.contains("Background 静默模式")
        || failure_summary.contains("未获审批")
        || failure_summary.contains("Guide 只读指引模式")
        || failure_summary.contains("硬熔断")
        || failure_summary.contains("API 预算熔断")
    {
        return SkillTakeoverPlan::StopSafely(failure_summary.to_string());
    }
    if !completed_steps.is_empty() && has_irreversible_executed_step(&completed_steps) {
        return SkillTakeoverPlan::StopSafely(format!(
            "Skill「{skill_name}」已执行含不可重复副作用的步骤后中途中断（{failure_summary}）；为防止重复执行已安全停机，请人工确认当前状态"
        ));
    }
    if completed_steps.is_empty() {
        return SkillTakeoverPlan::ContinueWithHistory {
            history: Vec::new(),
            steering_note: String::new(),
        };
    }
    let done_n = completed_steps.len();
    let note = format!(
        "【重要接管提示】Skill「{skill_name}」已实际执行完前 {done_n} 步（详见历史步骤记录），后续步骤因界面变化中止（{failure_summary}）。请严格以当前最新屏幕为准，仅完成剩余未完成部分，绝不要从头重复已经执行过的输入、点击或提交操作！"
    );
    SkillTakeoverPlan::ContinueWithHistory {
        history: completed_steps,
        steering_note: note,
    }
}

/// AeroDive v0.3 核心桌面智能体调度引擎
/// 完整闭环：Tier-0 极速快轨 -> Skill 语义锚点高速回放 -> 异步预抓帧 + UIA/WinRT OCR/SoM -> Failover 多模型大脑 -> 宏动作/Background/CDP -> 实时纠偏 + 离线 HTML 回放
pub struct AeroDiveAgent {
    pub cfg: AppConfig,
    pub router: ProviderRouter,
    pub capturer: Arc<Mutex<ScreenCapturer>>,
    pub skills: SkillStore,
    pub abort: AbortSignal,
    pub overlay: NativeOverlay,
    pub steering: SteeringQueue,
    /// 在 MCP/无头场景下禁用阻塞弹窗（无头模式下拒绝自动放行任何需审批动作）
    pub interactive_dialogs: bool,
    /// 可选实时共享运行模式句柄（指挥条点击 [模式] 时即时生效到正在运行的任务）
    pub live_mode: Option<SharedRunMode>,
}

/// 异步可中断抓屏结果（支持在耗时 UIA/WinRT OCR/JPEG 编码期间毫秒级响应急停、硬超时与实时纠偏）
enum CaptureStepResult {
    Snapshot(Box<DesktopSnapshot>),
    Aborted,
    TimedOut,
    Steered,
    Failed(anyhow::Error),
}

fn capture_snapshot_from(
    capturer: &Arc<Mutex<ScreenCapturer>>,
    cap_cfg: &crate::config::CaptureConfig,
) -> Result<DesktopSnapshot> {
    let fg_center = uia::get_foreground_window().map(|w| w.rect.center());
    let raw = {
        let mut cap = capturer.lock().map_err(|_| anyhow!("抓屏器锁异常"))?;
        cap.capture_raw_for_point(fg_center)?
    };
    let (fg_win, elements, uia_ms) =
        uia::inspect_foreground_uia(raw.rect, cap_cfg.max_uia_elements);
    ScreenCapturer::build_snapshot_from_raw(raw, cap_cfg, fg_win, elements, uia_ms)
}

impl AeroDiveAgent {
    pub fn new(cfg: AppConfig, abort: AbortSignal, overlay: NativeOverlay, interactive_dialogs: bool) -> Self {
        Self::with_steering(cfg, abort, overlay, SteeringQueue::new(), interactive_dialogs)
    }

    pub fn with_steering(
        cfg: AppConfig,
        abort: AbortSignal,
        overlay: NativeOverlay,
        steering: SteeringQueue,
        interactive_dialogs: bool,
    ) -> Self {
        let router = ProviderRouter::from_config(&cfg);
        let capturer = Arc::new(Mutex::new(ScreenCapturer::new(cfg.capture.prefer_dxgi)));
        let skills = SkillStore::new(&cfg.general.skills_dir);
        Self {
            cfg,
            router,
            capturer,
            skills,
            abort,
            overlay,
            steering,
            interactive_dialogs,
            live_mode: None,
        }
    }

    pub fn with_live_mode(mut self, live_mode: SharedRunMode) -> Self {
        self.live_mode = Some(live_mode);
        self
    }

    fn effective_mode(&self, fallback: RunMode) -> RunMode {
        self.live_mode
            .as_ref()
            .map(|m| m.get())
            .unwrap_or(fallback)
    }

    /// 采集一帧完整桌面快照（多屏跟窗 DXGI/GDI -> 按真实 raw.rect 提取 UIA -> WinRT OCR 融合）
    pub fn capture_snapshot(&self) -> Result<DesktopSnapshot> {
        capture_snapshot_from(&self.capturer, &self.cfg.capture)
    }

    /// 异步可中断抓屏（把抓屏/UIA/OCR/JPEG 放入阻塞线程池，并与急停、单任务硬超时、实时纠偏事件驱动并行竞速）：
    /// 即使当前窗口 UIA 或 WinRT OCR 耗时较长，也能在 deadline 精准切断、急停/纠偏事件驱动毫秒级响应；
    /// D12: 抓屏线程返回前再次复检急停代次、硬超时与实时纠偏，彻底消除“抓屏完成与急停同时到达仍返回旧画面”的竞态！
    async fn capture_snapshot_cancellable(
        &self,
        expected_gen: u64,
        deadline: Option<tokio::time::Instant>,
        interrupt_on_steer: bool,
    ) -> CaptureStepResult {
        if self.abort.is_cancelled_for(expected_gen) {
            return CaptureStepResult::Aborted;
        }
        if is_deadline_exceeded(deadline) {
            return CaptureStepResult::TimedOut;
        }
        if interrupt_on_steer && self.steering.has_pending() {
            return CaptureStepResult::Steered;
        }
        let capturer = Arc::clone(&self.capturer);
        let cap_cfg = self.cfg.capture.clone();
        let handle = tokio::task::spawn_blocking(move || capture_snapshot_from(&capturer, &cap_cfg));
        self.await_capture_handle(handle, expected_gen, deadline, interrupt_on_steer)
            .await
    }

    async fn await_capture_handle(
        &self,
        handle: tokio::task::JoinHandle<Result<DesktopSnapshot>>,
        expected_gen: u64,
        deadline: Option<tokio::time::Instant>,
        interrupt_on_steer: bool,
    ) -> CaptureStepResult {
        tokio::select! {
            biased;
            _ = wait_until_aborted_for(&self.abort, expected_gen) => CaptureStepResult::Aborted,
            _ = wait_until_deadline(deadline) => CaptureStepResult::TimedOut,
            _ = wait_until_steered_if(&self.steering, interrupt_on_steer) => CaptureStepResult::Steered,
            joined = handle => {
                // D12: 抓屏返回边界强制复检急停代次、硬超时与纠偏，杜绝同步完成瞬间漏放过期快照
                if self.abort.is_cancelled_for(expected_gen) {
                    return CaptureStepResult::Aborted;
                }
                if is_deadline_exceeded(deadline) {
                    return CaptureStepResult::TimedOut;
                }
                if interrupt_on_steer && self.steering.has_pending() {
                    return CaptureStepResult::Steered;
                }
                match joined {
                    Ok(Ok(s)) => CaptureStepResult::Snapshot(Box::new(s)),
                    Ok(Err(e)) => CaptureStepResult::Failed(e),
                    Err(e) => CaptureStepResult::Failed(anyhow!("抓屏线程异常: {e}")),
                }
            }
        }
    }

    /// 供 MCP `desktop_act` / `desktop_inspect` 共用的可中断抓屏入口（D08）：
    /// 首次抓屏与步间刷新均受急停代次与硬超时 deadline 约束，超时瞬间立即切断绝不继续执行后续动作。
    pub(crate) async fn capture_snapshot_for_mcp(
        &self,
        expected_gen: u64,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<DesktopSnapshot> {
        match self
            .capture_snapshot_cancellable(expected_gen, deadline, false)
            .await
        {
            CaptureStepResult::Snapshot(s) => Ok(*s),
            CaptureStepResult::Aborted => Err(anyhow!("抓屏感知阶段检测到急停信号，已中止未执行后续动作")),
            CaptureStepResult::TimedOut => Err(anyhow!(
                "抓屏感知阶段触发单任务时长硬熔断（超过 {} 秒），已中止未执行后续动作",
                self.cfg.general.max_run_secs
            )),
            CaptureStepResult::Steered => unreachable!(),
            CaptureStepResult::Failed(e) => Err(e),
        }
    }

    /// 异步预抓下一帧（支持智能等屏稳定 + 多屏跟窗捕获 + 急停即时中断）
    fn spawn_prefetch(&self, prev_hash: u64, settle_max_ms: u64) -> tokio::task::JoinHandle<Result<DesktopSnapshot>> {
        let capturer = Arc::clone(&self.capturer);
        let cap_cfg = self.cfg.capture.clone();
        let abort = self.abort.clone();
        tokio::task::spawn_blocking(move || {
            let fg_center = uia::get_foreground_window().map(|w| w.rect.center());
            let mut raw = {
                let mut cap = capturer.lock().map_err(|_| anyhow!("抓屏器锁异常"))?;
                cap.capture_raw_for_point(fg_center)?
            };

            // 智能等屏稳定（两阶段：同尺度 raw.image 哈希防跨尺度漂移 + 变化后二次确认趋稳，避免刚变白屏就提前返回）
            if settle_max_ms > 0 {
                let deadline = Instant::now() + std::time::Duration::from_millis(settle_max_ms);
                let mut cur_hash = crate::capture::compute_dhash(raw.image.as_ref());

                // 阶段 1：等待画面开始响应变化
                while Instant::now() < deadline
                    && !abort.is_aborted()
                    && hash_distance(prev_hash, cur_hash) <= 2
                {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    std::thread::sleep(rem.min(std::time::Duration::from_millis(120)));
                    if abort.is_aborted() {
                        break;
                    }
                    let next_center = uia::get_foreground_window().map(|w| w.rect.center());
                    let next_raw = {
                        let mut cap = capturer.lock().map_err(|_| anyhow!("抓屏器锁异常"))?;
                        cap.capture_raw_for_point(next_center)?
                    };
                    cur_hash = crate::capture::compute_dhash(next_raw.image.as_ref());
                    raw = next_raw;
                }

                // 阶段 2：检测到变化后，再补短间隔确认相邻两帧趋稳（hash_distance <= 2），避开半白屏/过渡动画帧
                if !abort.is_aborted() && hash_distance(prev_hash, cur_hash) > 2 {
                    while Instant::now() < deadline && !abort.is_aborted() {
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        std::thread::sleep(rem.min(std::time::Duration::from_millis(140)));
                        if abort.is_aborted() {
                            break;
                        }
                        let next_center = uia::get_foreground_window().map(|w| w.rect.center());
                        let next_raw = {
                            let mut cap = capturer.lock().map_err(|_| anyhow!("抓屏器锁异常"))?;
                            cap.capture_raw_for_point(next_center)?
                        };
                        let next_hash = crate::capture::compute_dhash(next_raw.image.as_ref());
                        let stabilized = hash_distance(cur_hash, next_hash) <= 2;
                        raw = next_raw;
                        cur_hash = next_hash;
                        if stabilized {
                            break;
                        }
                    }
                }
            }

            let (fg_win, elements, uia_ms) =
                uia::inspect_foreground_uia(raw.rect, cap_cfg.max_uia_elements);
            ScreenCapturer::build_snapshot_from_raw(raw, &cap_cfg, fg_win, elements, uia_ms)
        })
    }

    /// 使用配置默认模式执行高层自然语言桌面目标
    pub async fn run_goal(&mut self, goal: &str) -> Result<RunReport> {
        let mode = self.effective_mode(self.cfg.general.mode);
        self.run_goal_with_mode(goal, mode).await
    }

    /// 使用指定模式执行目标（绝不篡改 self.cfg.general.mode；Guide 只读模式不武装物理鼠标急停，非 Guide 使用 RAII ArmGuard）
    pub async fn run_goal_with_mode(&mut self, goal: &str, mode: RunMode) -> Result<RunReport> {
        let gen = self.abort.current_generation();
        self.run_goal_with_mode_for_generation(goal, mode, gen).await
    }

    /// 绑定入队代次执行目标（MCP 专用防竞态入口）：
    /// 若在最后一次检查之后、本函数原子启动之前发生了 desktop_stop，绝不复位 aborted 且立即返回已取消报告！
    pub async fn run_goal_with_mode_for_generation(
        &mut self,
        goal: &str,
        mode: RunMode,
        expected_gen: u64,
    ) -> Result<RunReport> {
        let cutoff = self.steering.current_seq();
        self.run_goal_with_mode_for_generation_and_steer(goal, mode, expected_gen, cutoff)
            .await
    }

    pub async fn run_goal_with_mode_for_generation_and_steer(
        &mut self,
        goal: &str,
        mode: RunMode,
        expected_gen: u64,
        steer_cutoff_seq: u64,
    ) -> Result<RunReport> {
        let started = Instant::now();
        if self.abort.try_begin_for_generation(expected_gen).is_err() {
            return Ok(RunReport {
                goal: goal.to_string(),
                success: false,
                aborted: true,
                used_tier0: false,
                used_skill: None,
                summary: "任务启动前检测到急停信号，已取消未执行任何操作".into(),
                replay_html: None,
                total_ms: started.elapsed().as_millis() as u64,
                steps: Vec::new(),
            });
        }
        let result = self
            .run_goal_inner(goal, mode, expected_gen, steer_cutoff_seq, started)
            .await;
        let final_mode = self.effective_mode(mode);
        match &result {
            Ok(rep) if rep.aborted => {
                self.overlay
                    .set_status(PillState::Aborted, final_mode, ui::ABORT.get());
            }
            Ok(rep) if rep.success => {
                self.overlay.set_status(
                    PillState::Idle,
                    final_mode,
                    ui::DONE.render(&[&crate::types::truncate_str(&rep.summary,28)]),
                );
            }
            _ => {
                self.overlay.set_status(PillState::Idle, final_mode, ui::IDLE.get());
            }
        }
        result
    }

    async fn run_goal_inner(
        &mut self,
        goal: &str,
        mode: RunMode,
        expected_gen: u64,
        steer_cutoff_seq: u64,
        started: Instant,
    ) -> Result<RunReport> {
        self.steering.clear_before(steer_cutoff_seq);
        let deadline = compute_deadline(started, self.cfg.general.max_run_secs);
        let mut trace = TraceRecorder::start(
            self.cfg.general.enable_trace,
            &self.cfg.general.runs_dir,
            goal,
        );

        let cur_mode = self.effective_mode(mode);
        // Guide 只读指引模式不武装物理鼠标急停；非 Guide 模式按 expected_gen 原子武装（过期代次绝不复位急停！）
        let mut arm_guard = if cur_mode != RunMode::Guide {
            let Some(g) = self.abort.try_arm_guard_for_generation(expected_gen) else {
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: false,
                    aborted: true,
                    used_tier0: false,
                    used_skill: None,
                    summary: "任务启动武装阶段检测到急停信号，已取消".into(),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: Vec::new(),
                };
                rep.replay_html = trace
                    .finalize(&rep)
                    .ok()
                    .flatten()
                    .map(|p| p.display().to_string());
                return Ok(rep);
            };
            Some(g)
        } else {
            None
        };

        // ========== 阶段 1：Tier-0 极速本地快轨 (< 20ms, 0 Token) ==========
        if is_deadline_exceeded(deadline) {
            let mut rep = RunReport {
                goal: goal.to_string(),
                success: false,
                aborted: false,
                used_tier0: false,
                used_skill: None,
                summary: format!(
                    "触发单任务时长硬熔断（超过 {} 秒），已安全停机保护额度",
                    self.cfg.general.max_run_secs
                ),
                replay_html: None,
                total_ms: started.elapsed().as_millis() as u64,
                steps: Vec::new(),
            };
            rep.replay_html = trace
                .finalize(&rep)
                .ok()
                .flatten()
                .map(|p| p.display().to_string());
            return Ok(rep);
        }
        if self.cfg.general.enable_tier0 && cur_mode != RunMode::Guide {
            if let Some(fast) = tier0::try_match_fast_lane(goal) {
                // 统一 Background 策略校验：Tier-0 含前台键鼠或切窗动作时直接按 Background 策略拦截
                if cur_mode == RunMode::Background
                    && fast
                        .actions
                        .iter()
                        .any(|a| !is_action_allowed_in_background(a))
                {
                    let mut rep = RunReport {
                        goal: goal.to_string(),
                        success: false,
                        aborted: false,
                        used_tier0: false,
                        used_skill: None,
                        summary: format!(
                            "Background 静默模式拦截：Tier-0 快捷指令「{}」包含前台键盘输入或窗口焦点切换，为避免抢占物理键鼠与焦点未执行，请切换至 drive 模式",
                            fast.description
                        ),
                        replay_html: None,
                        total_ms: started.elapsed().as_millis() as u64,
                        steps: Vec::new(),
                    };
                    rep.replay_html = trace
                        .finalize(&rep)
                        .ok()
                        .flatten()
                        .map(|p| p.display().to_string());
                    return Ok(rep);
                }

                self.overlay
                    .set_status(PillState::Acting, cur_mode, &fast.description);
                let mut all_approved = true;
                for act in &fast.actions {
                    let blocked = matches!(act, Action::Launch { target, .. }
                        if crate::guard::validate_launch_target(target, self.cfg.general.allow_shell).is_err());
                    if blocked || !self.check_approval(cur_mode, act, &[]).await? {
                        all_approved = false;
                        break;
                    }
                }
                if !all_approved {
                    // D03: 用户拒绝（或无头 Approve 护栏拒绝）Tier-0 动作时立即安全停机，绝不偷偷溜进后续阶段继续执行！
                    let mut rep = RunReport {
                        goal: goal.to_string(),
                        success: false,
                        aborted: false,
                        used_tier0: false,
                        used_skill: None,
                        summary: format!(
                            "用户或安全护栏拒绝执行快捷动作「{}」，任务已安全中止",
                            fast.description
                        ),
                        replay_html: None,
                        total_ms: started.elapsed().as_millis() as u64,
                        steps: Vec::new(),
                    };
                    rep.replay_html = trace
                        .finalize(&rep)
                        .ok()
                        .flatten()
                        .map(|p| p.display().to_string());
                    return Ok(rep);
                }
                let msg = tier0::execute_tier0_checked(
                    &fast, cur_mode, &self.abort, self.cfg.general.allow_shell, &self.cfg.safety.blocked_windows,
                )?;
                let step_high_risk = fast
                    .actions
                    .iter()
                    .any(|a| assess_action_risk(a, &[]).0 == RiskLevel::High);
                let step = StepRecord {
                    step: 1,
                    timestamp: Utc::now().to_rfc3339(),
                    thought: fast.description.clone(),
                    actions: fast.actions,
                    window_title: uia::get_foreground_window()
                        .map(|w| w.title)
                        .unwrap_or_default(),
                    latency_ms: started.elapsed().as_millis() as u64,
                    outcome: msg.clone(),
                    high_risk: step_high_risk,
                };
                trace.record_step(&step, None);
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: true,
                    aborted: false,
                    used_tier0: true,
                    used_skill: None,
                    summary: format!("{} ({})", fast.description, msg),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: vec![step],
                };
                rep.replay_html = trace
                    .finalize(&rep)
                    .ok()
                    .flatten()
                    .map(|p| p.display().to_string());
                return Ok(rep);
            }
        }

        let mut history: Vec<StepRecord> = Vec::new();
        let mut active_steering: Vec<String> = Vec::new();

        // ========== 阶段 2：Skill 记忆命中高速回放 ==========
        if self.cfg.general.enable_skills && self.effective_mode(mode) != RunMode::Guide {
            if let Some(mut skill) = self.skills.match_goal(goal) {
                tracing::info!("命中已沉淀 Skill: {} ({} 步)", skill.name, skill.steps.len());
                self.overlay.set_status(
                    PillState::Acting,
                    self.effective_mode(mode),
                    ui::REPLAYING.render(&[&skill.name]),
                );
                let mut consumed_steering: Vec<String> = Vec::new();
                match self
                    .replay_skill_internal(
                        &mut skill,
                        mode,
                        expected_gen,
                        started,
                        deadline,
                        &mut consumed_steering,
                    )
                    .await
                {
                    Ok(mut rep) => {
                        active_steering.extend(consumed_steering);
                        if rep.success || rep.aborted {
                            for st in &rep.steps {
                                trace.record_step(st, None);
                            }
                            rep.replay_html = trace
                                .finalize(&rep)
                                .ok()
                                .flatten()
                                .map(|p| p.display().to_string());
                            return Ok(rep);
                        }
                        // 中途失败接管：保留已执行步骤与结果交给大脑续跑，严禁清空历史从头重复执行！
                        for st in &rep.steps {
                            trace.record_step(st, None);
                        }
                        let done_snapshot = rep.steps.clone();
                        match plan_skill_takeover(&skill.name, rep.steps, &rep.summary) {
                            SkillTakeoverPlan::StopSafely(reason) => {
                                let mut stop_rep = RunReport {
                                    goal: goal.to_string(),
                                    success: false,
                                    aborted: false,
                                    used_tier0: false,
                                    used_skill: Some(skill.name.clone()),
                                    summary: reason,
                                    replay_html: None,
                                    total_ms: started.elapsed().as_millis() as u64,
                                    steps: done_snapshot,
                                };
                                stop_rep.replay_html = trace
                                    .finalize(&stop_rep)
                                    .ok()
                                    .flatten()
                                    .map(|p| p.display().to_string());
                                return Ok(stop_rep);
                            }
                            SkillTakeoverPlan::ContinueWithHistory {
                                history: done_steps,
                                steering_note,
                            } => {
                                history.extend(done_steps);
                                if !steering_note.is_empty() {
                                    active_steering.push(steering_note);
                                }
                            }
                        }
                    }
                    Err(err) => {
                        let mut err_rep = RunReport {
                            goal: goal.to_string(),
                            success: false,
                            aborted: self.abort.is_cancelled_for(expected_gen),
                            used_tier0: false,
                            used_skill: Some(skill.name.clone()),
                            summary: format!("Skill 回放异常中止: {err}"),
                            replay_html: None,
                            total_ms: started.elapsed().as_millis() as u64,
                            steps: history,
                        };
                        err_rep.replay_html = trace
                            .finalize(&err_rep)
                            .ok()
                            .flatten()
                            .map(|p| p.display().to_string());
                        return Ok(err_rep);
                    }
                }
                tracing::warn!("Skill 回放未完全命中，保留已完成步骤切回多模态大脑接管剩余部分");
            }
        }

        // ========== 阶段 3：多模态感知 + 分层大脑 + 宏动作批处理 + 实时纠偏主循环 ==========
        let mut recorded_skill_steps: Vec<SkillStep> = Vec::new();
        // 只要运行途中出现过 Guide 指引、审批跳过、部分成功或恢复性错误，即禁止将不完整序列沉淀为 Skill
        let mut skill_recording_tainted = !history.is_empty();
        let mut loop_guard = LoopGuard::new(self.cfg.safety.loop_guard_limit);
        let mut prefetched: Option<tokio::task::JoinHandle<Result<DesktopSnapshot>>> = None;

        let custom_rules = self.cfg.resolved_custom_instructions();
        let mut prompt_mode = self.effective_mode(mode);
        let mut system_prompt = prompt::build_system_prompt(
            prompt_mode,
            self.cfg.general.allow_shell,
            self.cfg.general.cdp_port > 0,
            self.cfg.general.max_batch_actions,
            &custom_rules,
        );
        // D06: 全局 API 预算统一覆盖主规划线路、全部备线 Failover 以及 System 1 Grounding 定位请求
        let api_budget = ApiBudget::new(self.cfg.general.max_api_calls_per_run);

        for step_idx in 1..=self.cfg.general.max_steps {
            // 实时同步指挥条模式切换，并按当前模式动态武装/解除物理鼠标急停（过期代次绝不复位急停）
            let cur_mode = self.effective_mode(mode);
            if cur_mode == RunMode::Guide {
                arm_guard = None;
            } else if arm_guard.is_none() {
                arm_guard = self.abort.try_arm_guard_for_generation(expected_gen);
            }
            if cur_mode != prompt_mode {
                prompt_mode = cur_mode;
                system_prompt = prompt::build_system_prompt(
                    prompt_mode,
                    self.cfg.general.allow_shell,
                    self.cfg.general.cdp_port > 0,
                    self.cfg.general.max_batch_actions,
                    &custom_rules,
                );
            }
            // 1. 单任务时长硬熔断 & 全局 API 预算熔断（防失控烧钱）
            let max_secs = self.cfg.general.max_run_secs;
            if is_deadline_exceeded(deadline) {
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: false,
                    aborted: false,
                    used_tier0: false,
                    used_skill: None,
                    summary: format!("触发单任务时长硬熔断（超过 {max_secs} 秒），已安全停机保护额度"),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: history,
                };
                rep.replay_html = trace.finalize(&rep).ok().flatten().map(|p| p.display().to_string());
                return Ok(rep);
            }
            let max_calls = self.cfg.general.max_api_calls_per_run;
            if api_budget.is_exhausted() {
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: false,
                    aborted: false,
                    used_tier0: false,
                    used_skill: None,
                    summary: format!("触发单任务 API 预算熔断（已达 {max_calls} 次调用上限），已安全停机"),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: history,
                };
                rep.replay_html = trace.finalize(&rep).ok().flatten().map(|p| p.display().to_string());
                return Ok(rep);
            }

            if self.abort.is_cancelled_for(expected_gen) {
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: false,
                    aborted: true,
                    used_tier0: false,
                    used_skill: None,
                    summary: "用户触发急停，已立即中止操作".into(),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: history,
                };
                rep.replay_html = trace
                    .finalize(&rep)
                    .ok()
                    .flatten()
                    .map(|p| p.display().to_string());
                return Ok(rep);
            }

            // 吸收任务运行期间用户随时插嘴注入的实时纠偏指令
            let newly_steered = self.steering.drain_all();
            if !newly_steered.is_empty() {
                tracing::info!("收到实时纠偏指令: {:?}", newly_steered);
                active_steering.extend(newly_steered);
                prefetched = None;
            }

            let step_start = Instant::now();
            self.overlay.set_status(
                PillState::Thinking,
                cur_mode,
                ui::PLAN.render(&[&step_idx,&self.router.planner_summary()]),
            );

            // D14: 感知阶段（含异步预抓与普通抓屏）全面监听实时纠偏队列：
            // 无论纠偏在异步预抓期间还是普通抓屏期间到达，均立刻吸收新纠偏并丢弃过期旧帧重新抓屏，
            // 绝不把基于旧目标/旧画面的快照喂给大脑导致错误接受旧 Done！
            let snapshot = {
                let mut steer_recaptures = 0usize;
                loop {
                    let allow_steer_interrupt = steer_recaptures < 3;
                    let cap_res = if let Some(handle) = prefetched.take() {
                        let pre = tokio::select! {
                            biased;
                            _ = wait_until_aborted_for(&self.abort, expected_gen) => Some(CaptureStepResult::Aborted),
                            _ = wait_until_deadline(deadline) => Some(CaptureStepResult::TimedOut),
                            _ = wait_until_steered_if(&self.steering, allow_steer_interrupt) => Some(CaptureStepResult::Steered),
                            joined = handle => {
                                if self.abort.is_cancelled_for(expected_gen) {
                                    Some(CaptureStepResult::Aborted)
                                } else if is_deadline_exceeded(deadline) {
                                    Some(CaptureStepResult::TimedOut)
                                } else if allow_steer_interrupt && self.steering.has_pending() {
                                    Some(CaptureStepResult::Steered)
                                } else {
                                    match joined {
                                        Ok(Ok(s)) => Some(CaptureStepResult::Snapshot(Box::new(s))),
                                        _ => None,
                                    }
                                }
                            }
                        };
                        match pre {
                            Some(r) => r,
                            None => {
                                self.capture_snapshot_cancellable(
                                    expected_gen,
                                    deadline,
                                    allow_steer_interrupt,
                                )
                                .await
                            }
                        }
                    } else {
                        self.capture_snapshot_cancellable(
                            expected_gen,
                            deadline,
                            allow_steer_interrupt,
                        )
                        .await
                    };

                    match cap_res {
                        CaptureStepResult::Snapshot(s) => {
                            let post_cap_steered = self.steering.drain_all();
                            if !post_cap_steered.is_empty() {
                                tracing::info!(
                                    "抓屏完成瞬间收到新实时纠偏，刷新画面并吸收指令: {:?}",
                                    post_cap_steered
                                );
                                active_steering.extend(post_cap_steered);
                                prefetched = None;
                                if steer_recaptures < 3 {
                                    steer_recaptures += 1;
                                    continue;
                                }
                            }
                            break *s;
                        }
                        CaptureStepResult::Steered => {
                            let mid_steered = self.steering.drain_all();
                            if !mid_steered.is_empty() {
                                tracing::info!(
                                    "感知/预抓阶段收到实时纠偏，丢弃旧帧并重新感知: {:?}",
                                    mid_steered
                                );
                                active_steering.extend(mid_steered);
                            }
                            prefetched = None;
                            steer_recaptures += 1;
                            continue;
                        }
                        CaptureStepResult::Aborted => {
                            let mut rep = RunReport {
                                goal: goal.to_string(),
                                success: false,
                                aborted: true,
                                used_tier0: false,
                                used_skill: None,
                                summary: "感知阶段检测到用户急停，已中止未发起模型请求".into(),
                                replay_html: None,
                                total_ms: started.elapsed().as_millis() as u64,
                                steps: history,
                            };
                            rep.replay_html = trace.finalize(&rep).ok().flatten().map(|p| p.display().to_string());
                            return Ok(rep);
                        }
                        CaptureStepResult::TimedOut => {
                            let mut rep = RunReport {
                                goal: goal.to_string(),
                                success: false,
                                aborted: false,
                                used_tier0: false,
                                used_skill: None,
                                summary: format!("感知阶段触发单任务时长硬熔断（超过 {max_secs} 秒），已安全停机保护额度"),
                                replay_html: None,
                                total_ms: started.elapsed().as_millis() as u64,
                                steps: history,
                            };
                            rep.replay_html = trace.finalize(&rep).ok().flatten().map(|p| p.display().to_string());
                            return Ok(rep);
                        }
                        CaptureStepResult::Failed(err) => {
                            let is_aborted = self.abort.is_cancelled_for(expected_gen);
                            let mut rep = RunReport {
                                goal: goal.to_string(),
                                success: false,
                                aborted: is_aborted,
                                used_tier0: false,
                                used_skill: None,
                                summary: if is_aborted {
                                    format!("感知阶段检测到用户急停（抓屏中止）: {err}")
                                } else {
                                    format!("第 {step_idx} 步抓屏感知失败: {err}")
                                },
                                replay_html: None,
                                total_ms: started.elapsed().as_millis() as u64,
                                steps: history,
                            };
                            rep.replay_html = trace
                                .finalize(&rep)
                                .ok()
                                .flatten()
                                .map(|p| p.display().to_string());
                            return Ok(rep);
                        }
                    }
                }
            };

            // 抓屏与 UIA/OCR 期间若已触发急停或单任务硬超时，立刻停机绝不继续发模型 HTTP 请求！
            if self.abort.is_cancelled_for(expected_gen) {
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: false,
                    aborted: true,
                    used_tier0: false,
                    used_skill: None,
                    summary: "感知阶段检测到用户急停，已中止未发起模型请求".into(),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: history,
                };
                rep.replay_html = trace
                    .finalize(&rep)
                    .ok()
                    .flatten()
                    .map(|p| p.display().to_string());
                return Ok(rep);
            }
            if is_deadline_exceeded(deadline) {
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: false,
                    aborted: false,
                    used_tier0: false,
                    used_skill: None,
                    summary: format!("感知完成后触发单任务时长硬熔断（超过 {max_secs} 秒），未发起模型请求"),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: history,
                };
                rep.replay_html = trace
                    .finalize(&rep)
                    .ok()
                    .flatten()
                    .map(|p| p.display().to_string());
                return Ok(rep);
            }

            // 2. 隐私盾同屏全量扫描拦截（含分屏并排窗口）：若捕获屏幕存在敏感窗口，禁止将截屏上传至云端模型！
            let enforce_privacy = self.cfg.safety.privacy_shield_local_too || !self.cfg.all_planners_local();
            if enforce_privacy {
                let on_screen = uia::list_non_minimized_windows();
                if let Some((_title, hit)) = check_privacy_shield_on_screen(
                    snapshot.capture_rect,
                    snapshot.foreground_window.as_ref(),
                    &on_screen,
                    &self.cfg.safety.blocked_windows,
                ) {
                    let mut rep = RunReport {
                        goal: goal.to_string(),
                        success: false,
                        aborted: false,
                        used_tier0: false,
                        used_skill: None,
                        summary: format!(
                            "隐私盾拦截：检测到同屏存在敏感窗口（命中规则: {hit}），已禁止截屏上传云端并安全暂停，请最小化/切离该窗口或切换至本地 Ollama 后继续"
                        ),
                        replay_html: None,
                        total_ms: started.elapsed().as_millis() as u64,
                        steps: history,
                    };
                    rep.replay_html = trace.finalize(&rep).ok().flatten().map(|p| p.display().to_string());
                    return Ok(rep);
                }
            }

            // D13: CDP 标签页探测同样接入事件驱动急停与硬超时竞速，绝不在探测等待期间卡住取消信号
            let cdp_tabs = tokio::select! {
                biased;
                _ = wait_until_aborted_for(&self.abort, expected_gen) => {
                    let mut rep = RunReport {
                        goal: goal.to_string(),
                        success: false,
                        aborted: true,
                        used_tier0: false,
                        used_skill: None,
                        summary: "CDP 标签探测阶段检测到用户急停，已中止未发起模型请求".into(),
                        replay_html: None,
                        total_ms: started.elapsed().as_millis() as u64,
                        steps: history,
                    };
                    rep.replay_html = trace.finalize(&rep).ok().flatten().map(|p| p.display().to_string());
                    return Ok(rep);
                }
                _ = wait_until_deadline(deadline) => {
                    let mut rep = RunReport {
                        goal: goal.to_string(),
                        success: false,
                        aborted: false,
                        used_tier0: false,
                        used_skill: None,
                        summary: format!("CDP 标签探测阶段触发单任务时长硬熔断（超过 {max_secs} 秒），未发起模型请求"),
                        replay_html: None,
                        total_ms: started.elapsed().as_millis() as u64,
                        steps: history,
                    };
                    rep.replay_html = trace.finalize(&rep).ok().flatten().map(|p| p.display().to_string());
                    return Ok(rep);
                }
                tabs = tier0::probe_cdp_tabs_checked(self.cfg.general.cdp_port, &self.cfg.safety.blocked_windows) => tabs,
            };
            if self.abort.is_cancelled_for(expected_gen) {
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: false,
                    aborted: true,
                    used_tier0: false,
                    used_skill: None,
                    summary: "CDP 标签探测完成后检测到用户急停，已中止未发起模型请求".into(),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: history,
                };
                rep.replay_html = trace.finalize(&rep).ok().flatten().map(|p| p.display().to_string());
                return Ok(rep);
            }
            if is_deadline_exceeded(deadline) {
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: false,
                    aborted: false,
                    used_tier0: false,
                    used_skill: None,
                    summary: format!("CDP 标签探测完成后触发单任务时长硬熔断（超过 {max_secs} 秒），未发起模型请求"),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: history,
                };
                rep.replay_html = trace.finalize(&rep).ok().flatten().map(|p| p.display().to_string());
                return Ok(rep);
            }
            // 构造 Prompt 前再吸收一次任何新到达的实时纠偏，确保本轮发给大脑的指令零遗漏
            let pre_prompt_steered = self.steering.drain_all();
            if !pre_prompt_steered.is_empty() {
                tracing::info!("规划发包前收到新实时纠偏: {:?}", pre_prompt_steered);
                active_steering.extend(pre_prompt_steered);
                prefetched = None;
            }
            let user_prompt =
                prompt::build_user_prompt(goal, &snapshot, &history, &cdp_tabs, &active_steering);

            // D14: 将模型规划 HTTP 请求与事件驱动急停 + 硬超时 + 实时纠偏并行 select，且全主备线路共享 api_budget：
            // 急停触发立即取消在途请求；超时精准在 deadline 取消；实时纠偏到达立刻取消旧规划并转入重规划！
            let decision = tokio::select! {
                biased;
                _ = wait_until_aborted_for(&self.abort, expected_gen) => {
                    let mut rep = RunReport {
                        goal: goal.to_string(),
                        success: false,
                        aborted: true,
                        used_tier0: false,
                        used_skill: None,
                        summary: "规划阶段检测到用户急停，已立即取消进行中的模型请求".into(),
                        replay_html: None,
                        total_ms: started.elapsed().as_millis() as u64,
                        steps: history,
                    };
                    rep.replay_html = trace
                        .finalize(&rep)
                        .ok()
                        .flatten()
                        .map(|p| p.display().to_string());
                    return Ok(rep);
                }
                _ = wait_until_deadline(deadline) => {
                    let mut rep = RunReport {
                        goal: goal.to_string(),
                        success: false,
                        aborted: false,
                        used_tier0: false,
                        used_skill: None,
                        summary: format!("规划阶段触发单任务时长硬熔断（超过 {max_secs} 秒），已立即取消进行中的模型请求"),
                        replay_html: None,
                        total_ms: started.elapsed().as_millis() as u64,
                        steps: history,
                    };
                    rep.replay_html = trace
                        .finalize(&rep)
                        .ok()
                        .flatten()
                        .map(|p| p.display().to_string());
                    return Ok(rep);
                }
                _ = wait_until_steered(&self.steering) => {
                    let mid = self.steering.drain_all();
                    tracing::info!("规划在途收到实时纠偏，取消旧规划并立即转向重规划: {:?}", mid);
                    active_steering.extend(mid);
                    prefetched = None;
                    continue;
                }
                plan_res = self.router.plan_with_budget(
                    &system_prompt,
                    &user_prompt,
                    &snapshot.jpeg_bytes,
                    Some(&api_budget),
                ) => {
                    match plan_res {
                        Ok(d) => d,
                        Err(err) => {
                            let err_str = err.to_string();
                            let mut rep = RunReport {
                                goal: goal.to_string(),
                                success: false,
                                aborted: self.abort.is_cancelled_for(expected_gen),
                                used_tier0: false,
                                used_skill: None,
                                summary: if err_str.contains("API 预算熔断") {
                                    err_str.clone()
                                } else {
                                    format!("大脑规划请求失败: {err_str}")
                                },
                                replay_html: None,
                                total_ms: started.elapsed().as_millis() as u64,
                                steps: history,
                            };
                            rep.replay_html = trace
                                .finalize(&rep)
                                .ok()
                                .flatten()
                                .map(|p| p.display().to_string());
                            if err_str.contains("API 预算熔断") {
                                return Ok(rep);
                            }
                            return Err(err);
                        }
                    }
                }
            };

            if self.abort.is_cancelled_for(expected_gen) {
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: false,
                    aborted: true,
                    used_tier0: false,
                    used_skill: None,
                    summary: "规划阶段检测到用户急停，未执行动作".into(),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: history,
                };
                rep.replay_html = trace
                    .finalize(&rep)
                    .ok()
                    .flatten()
                    .map(|p| p.display().to_string());
                return Ok(rep);
            }
            if is_deadline_exceeded(deadline) {
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: false,
                    aborted: false,
                    used_tier0: false,
                    used_skill: None,
                    summary: format!("规划完成后触发单任务时长硬熔断（超过 {max_secs} 秒），未执行动作"),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: history,
                };
                rep.replay_html = trace
                    .finalize(&rep)
                    .ok()
                    .flatten()
                    .map(|p| p.display().to_string());
                return Ok(rep);
            }
            // D14: 模型决策返回边界强制复检实时纠偏队列：若在返回瞬间到达新纠偏，
            // 绝不执行旧决策或接受旧 Done，立即吸收新纠偏并进入下一轮重规划！
            let late_steered = self.steering.drain_all();
            if !late_steered.is_empty() {
                tracing::info!("规划返回瞬间收到新实时纠偏，丢弃旧决策并转向重规划: {:?}", late_steered);
                active_steering.extend(late_steered);
                prefetched = None;
                continue;
            }

            let status_text = if !decision.status_label.is_empty() {
                decision.status_label.clone()
            } else {
                crate::types::truncate_str(&decision.thought, 26)
            };

            let mut actions: Vec<Action> = decision
                .actions
                .into_iter()
                .take(self.cfg.general.max_batch_actions.max(1))
                .collect();

            if actions.is_empty() {
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: false,
                    aborted: false,
                    used_tier0: false,
                    used_skill: None,
                    summary: format!("模型未返回可执行动作: {}", decision.thought),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: history,
                };
                rep.replay_html = trace
                    .finalize(&rep)
                    .ok()
                    .flatten()
                    .map(|p| p.display().to_string());
                return Ok(rep);
            }

            // 防死循环检测
            let sig = serde_json::to_string(&actions).unwrap_or_default();
            if let Some(reason) = loop_guard.check(snapshot.frame_hash, &sig) {
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: false,
                    aborted: false,
                    used_tier0: false,
                    used_skill: None,
                    summary: reason,
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: history,
                };
                rep.replay_html = trace
                    .finalize(&rep)
                    .ok()
                    .flatten()
                    .map(|p| p.display().to_string());
                return Ok(rep);
            }

            let step_mode = self.effective_mode(mode);
            let pill_state = if step_mode == RunMode::Guide {
                PillState::Guide
            } else {
                PillState::Acting
            };
            self.overlay.set_status(pill_state, step_mode, &status_text);

            let mut outcomes = Vec::new();
            let mut finished_summary: Option<String> = None;
            let mut ask_question: Option<String> = None;
            let mut hard_stop_reason: Option<String> = None;
            let mut user_rejected_reason: Option<String> = None;
            let mut deadline_exceeded_during_step = false;
            let mut aborted_during_step = false;

            let slow_mode = is_slow_app(
                snapshot.foreground_window.as_ref(),
                &self.cfg.safety.slow_apps,
            );
            let mut may_navigate = false;

            // D17: 只记入批次中实际处理过的前缀。错误和部分成功仍保留对应动作及结果。
            let mut attempted = 0;
            for (act_idx, action) in actions.iter().enumerate() {
                if self.abort.is_cancelled_for(expected_gen) {
                    aborted_during_step = true;
                    break;
                }
                if is_deadline_exceeded(deadline) {
                    deadline_exceeded_during_step = true;
                    outcomes.push(format!("触发单任务时长硬熔断（超过 {max_secs} 秒）"));
                    break;
                }
                // D14: 动作执行或宣布 Done 前复检纠偏队列，绝不无视刚到达的纠偏直接结束任务！
                if self.steering.has_pending() {
                    let mid = self.steering.drain_all();
                    tracing::info!("动作批次前收到实时纠偏，放弃剩余旧动作并转向重规划: {:?}", mid);
                    active_steering.extend(mid);
                    outcomes.push("收到实时纠偏指令，中断当前旧批次转向重规划".into());
                    prefetched = None;
                    break;
                }
                attempted = act_idx + 1;
                match action {
                    Action::Done { summary } => {
                        finished_summary = Some(summary.clone());
                        outcomes.push(format!("完成: {summary}"));
                        break;
                    }
                    Action::AskUser { question } => {
                        ask_question = Some(question.clone());
                        outcomes.push(format!("需人工确认: {question}"));
                        break;
                    }
                    _ => {
                        if matches!(
                            action,
                            Action::Launch { .. }
                                | Action::FocusWindow { .. }
                                | Action::CdpNavigate { .. }
                                | Action::ClickElement { .. }
                                | Action::ClickNorm { .. }
                                | Action::TypeText { press_enter: true, .. }
                                | Action::SetElementText { press_enter: true, .. }
                        ) {
                            may_navigate = true;
                        }
                        let action_mode = self.effective_mode(mode);
                        match self
                            .execute_single_action_internal(
                                action,
                                &snapshot,
                                action_mode,
                                deadline,
                                Some(&api_budget),
                                true,
                            )
                            .await
                        {
                            Ok(res) => {
                                // 仅当动作真实完整执行成功（Executed）才录制为 Skill；
                                // Guide 指引、审批跳过或部分成功绝不污染 Skill 缓存！
                                if res.kind == ActionOutcomeKind::Executed && !requires_js_confirmation(action) {
                                    let win_hint = snapshot
                                        .foreground_window
                                        .as_ref()
                                        .map(|w| w.title.as_str());
                                    if let Some(sk) = capture_skill_step(
                                        action,
                                        &snapshot.elements,
                                        snapshot.capture_rect,
                                        win_hint,
                                    ) {
                                        recorded_skill_steps.push(sk);
                                    }
                                } else {
                                    skill_recording_tainted = true;
                                }
                                let kind = res.kind;
                                let msg = res.message;
                                outcomes.push(msg.clone());
                                // D03: 用户明确拒绝执行某动作（Skipped）时必须立即中止同批剩余动作（绝不继续执行 Sleep/Done）并安全结束任务！
                                if kind == ActionOutcomeKind::Skipped {
                                    user_rejected_reason = Some(msg);
                                    break;
                                }
                                // 部分成功（如后台已写字但回车未发出）中止同批次剩余动作，让大脑看最新画面决定是否仅补按回车
                                if kind == ActionOutcomeKind::Partial {
                                    break;
                                }
                                // 若本动作期间收到实时纠偏指令，立即结束本批次进入下一轮决策吸收新指令
                                if self.steering.has_pending() {
                                    break;
                                }
                            }
                            Err(err) => {
                                skill_recording_tainted = true;
                                let err_msg = err.to_string();
                                if self.abort.is_cancelled_for(expected_gen) || err_msg.contains("急停") {
                                    outcomes.push(format!("已急停中止: {err_msg}"));
                                    aborted_during_step = true;
                                    break;
                                }
                                if is_deadline_exceeded(deadline) || err_msg.contains("时长硬熔断") {
                                    outcomes.push(format!("触发单任务时长硬熔断: {err_msg}"));
                                    deadline_exceeded_during_step = true;
                                    break;
                                }
                                if err_msg.contains("UIPI 权限隔离")
                                    || err_msg.contains("隐私盾拦截")
                                    || err_msg.contains("安全护栏拒绝")
                                    || err_msg.contains("安全策略拦截")
                                    || err_msg.contains("API 预算熔断")
                                {
                                    outcomes.push(format!("触发安全硬阻断: {err_msg}"));
                                    hard_stop_reason = Some(err_msg);
                                    break;
                                }
                                // 可恢复错误（控件刚刷新未找到、窗口标题微差、CDP 临时超时等）：
                                // 记录失败原因并中止本批剩余动作，保留轨迹回放，交由下一轮大脑观测自愈
                                tracing::warn!(
                                    "第 {step_idx} 步动作可恢复失败，交由大脑下轮自愈: {err_msg}"
                                );
                                outcomes.push(format!(
                                    "执行失败（请结合最新画面自愈重试）: {err_msg}"
                                ));
                                break;
                            }
                        }
                        // 高风控聊天/办公软件（如微信/钉钉/飞书）自动温和节流（受急停/硬超时/纠偏打断保护）
                        if slow_mode && act_idx + 1 < actions.len() && self.cfg.safety.slow_app_delay_ms > 0 {
                            tokio::select! {
                                biased;
                                _ = wait_until_aborted_for(&self.abort, expected_gen) => {
                                    aborted_during_step = true;
                                    break;
                                }
                                _ = wait_until_deadline(deadline) => {
                                    deadline_exceeded_during_step = true;
                                    break;
                                }
                                _ = wait_until_steered(&self.steering) => {
                                    break;
                                }
                                _ = tokio::time::sleep(std::time::Duration::from_millis(
                                    self.cfg.safety.slow_app_delay_ms,
                                )) => {}
                            }
                        }
                    }
                }
            }

            let win_title = snapshot
                .foreground_window
                .as_ref()
                .map(|w| w.title.clone())
                .unwrap_or_default();

            actions.truncate(attempted);
            let step_high_risk = actions
                .iter()
                .any(|a| requires_js_confirmation(a) || assess_action_risk(a, &snapshot.elements).0 == RiskLevel::High);
            let rec = StepRecord {
                step: step_idx,
                timestamp: Utc::now().to_rfc3339(),
                thought: decision.thought,
                actions,
                window_title: win_title,
                latency_ms: step_start.elapsed().as_millis() as u64,
                outcome: outcomes.join(" | "),
                high_risk: step_high_risk,
            };
            trace.record_step(&rec, Some(&snapshot.jpeg_bytes));
            history.push(rec);

            if aborted_during_step || self.abort.is_cancelled_for(expected_gen) {
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: false,
                    aborted: true,
                    used_tier0: false,
                    used_skill: None,
                    summary: "执行期间用户触发急停，已立即中止操作".into(),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: history,
                };
                rep.replay_html = trace
                    .finalize(&rep)
                    .ok()
                    .flatten()
                    .map(|p| p.display().to_string());
                return Ok(rep);
            }

            if deadline_exceeded_during_step {
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: false,
                    aborted: false,
                    used_tier0: false,
                    used_skill: None,
                    summary: format!("执行期间触发单任务时长硬熔断（超过 {max_secs} 秒），已安全停机保护额度"),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: history,
                };
                rep.replay_html = trace
                    .finalize(&rep)
                    .ok()
                    .flatten()
                    .map(|p| p.display().to_string());
                return Ok(rep);
            }

            if let Some(reason) = hard_stop_reason {
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: false,
                    aborted: false,
                    used_tier0: false,
                    used_skill: None,
                    summary: reason,
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: history,
                };
                rep.replay_html = trace
                    .finalize(&rep)
                    .ok()
                    .flatten()
                    .map(|p| p.display().to_string());
                return Ok(rep);
            }

            // D03: 用户拒绝执行动作时必须返回 success=false 并安全中止，绝不能继续规划或判定成功！
            if let Some(reason) = user_rejected_reason {
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: false,
                    aborted: false,
                    used_tier0: false,
                    used_skill: None,
                    summary: format!("用户拒绝执行动作，任务已安全中止: {reason}"),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: history,
                };
                rep.replay_html = trace
                    .finalize(&rep)
                    .ok()
                    .flatten()
                    .map(|p| p.display().to_string());
                return Ok(rep);
            }

            if let Some(summary) = finished_summary {
                // D14: 最终宣布完成前最后一道防线——若此时仍有未消费的新纠偏，拒绝宣布旧 Done 并转入下轮执行新纠偏
                if self.steering.has_pending() {
                    let final_steered = self.steering.drain_all();
                    tracing::info!("最终完成判定前收到新实时纠偏，取消旧 Done 并继续执行: {:?}", final_steered);
                    active_steering.extend(final_steered);
                    // 最终纠偏撤销 Done，保留此前已经执行的动作，并同步更正回放。
                    if let Some(last) = history.last_mut() {
                        if matches!(last.actions.last(), Some(Action::Done { .. })) {
                            last.actions.pop();
                            outcomes.pop();
                            outcomes.push("收到实时纠偏，已撤销旧完成判定并重新规划".into());
                            last.outcome = outcomes.join(" | ");
                            trace.revise_last_step(last);
                        }
                    }
                    prefetched = None;
                    continue;
                }
                // D16: 纠偏可能改变任务目标，不自动把修改后的流程绑定给原始目标。
                if self.cfg.general.enable_skills
                    && active_steering.is_empty()
                    && !skill_recording_tainted
                    && self.effective_mode(mode) != RunMode::Guide
                    && !recorded_skill_steps.is_empty()
                    && recorded_skill_steps.len() <= 20
                {
                    if let Ok(path) = self.skills.upsert_from_run(goal, recorded_skill_steps) {
                        tracing::info!("已自动沉淀/更新 Skill 缓存至: {}", path.display());
                    }
                }
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: true,
                    aborted: false,
                    used_tier0: false,
                    used_skill: None,
                    summary,
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: history,
                };
                rep.replay_html = trace
                    .finalize(&rep)
                    .ok()
                    .flatten()
                    .map(|p| p.display().to_string());
                return Ok(rep);
            }

            if let Some(q) = ask_question {
                let mut rep = RunReport {
                    goal: goal.to_string(),
                    success: false,
                    aborted: false,
                    used_tier0: false,
                    used_skill: None,
                    summary: format!("等待用户介入: {q}"),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: history,
                };
                rep.replay_html = trace
                    .finalize(&rep)
                    .ok()
                    .flatten()
                    .map(|p| p.display().to_string());
                return Ok(rep);
            }

            let base_delay = if slow_mode {
                self.cfg.safety.slow_app_delay_ms.max(220)
            } else {
                180
            };
            tokio::select! {
                biased;
                _ = wait_until_aborted_for(&self.abort, expected_gen) => {
                    let mut rep = RunReport {
                        goal: goal.to_string(),
                        success: false,
                        aborted: true,
                        used_tier0: false,
                        used_skill: None,
                        summary: "步间等待期间用户触发急停，已立即中止操作".into(),
                        replay_html: None,
                        total_ms: started.elapsed().as_millis() as u64,
                        steps: history,
                    };
                    rep.replay_html = trace.finalize(&rep).ok().flatten().map(|p| p.display().to_string());
                    return Ok(rep);
                }
                _ = wait_until_deadline(deadline) => {
                    let mut rep = RunReport {
                        goal: goal.to_string(),
                        success: false,
                        aborted: false,
                        used_tier0: false,
                        used_skill: None,
                        summary: format!("触发单任务时长硬熔断（超过 {max_secs} 秒），已安全停机保护额度"),
                        replay_html: None,
                        total_ms: started.elapsed().as_millis() as u64,
                        steps: history,
                    };
                    rep.replay_html = trace.finalize(&rep).ok().flatten().map(|p| p.display().to_string());
                    return Ok(rep);
                }
                _ = wait_until_steered(&self.steering) => {}
                _ = tokio::time::sleep(std::time::Duration::from_millis(base_delay)) => {}
            }
            if self.cfg.general.async_prefetch && !self.steering.has_pending() && !is_deadline_exceeded(deadline) {
                let mut settle_ms = if may_navigate {
                    self.cfg.safety.settle_wait_max_ms
                } else {
                    0
                };
                if let Some(d) = deadline {
                    let rem_ms = d
                        .saturating_duration_since(tokio::time::Instant::now())
                        .as_millis() as u64;
                    settle_ms = settle_ms.min(rem_ms);
                }
                prefetched = Some(self.spawn_prefetch(snapshot.frame_hash, settle_ms));
            }
        }

        let mut rep = RunReport {
            goal: goal.to_string(),
            success: false,
            aborted: self.abort.is_aborted(),
            used_tier0: false,
            used_skill: None,
            summary: format!("达到最大步数上限 ({})，已安全停机", self.cfg.general.max_steps),
            replay_html: None,
            total_ms: started.elapsed().as_millis() as u64,
            steps: history,
        };
        rep.replay_html = trace
            .finalize(&rep)
            .ok()
            .flatten()
            .map(|p| p.display().to_string());
        Ok(rep)
    }

    /// 使用配置默认模式高速回放一条已保存的 Skill
    pub async fn replay_skill(&mut self, skill: &mut Skill, started: Instant) -> Result<RunReport> {
        let mode = self.cfg.general.mode;
        let gen = self.abort.current_generation();
        self.replay_skill_with_mode_for_generation(skill, mode, gen, started)
            .await
    }

    /// 使用指定模式高速回放一条已保存的 Skill（全程受嵌套安全 RAII ArmGuard 与同屏隐私盾保护）
    pub async fn replay_skill_with_mode(
        &mut self,
        skill: &mut Skill,
        mode: RunMode,
        started: Instant,
    ) -> Result<RunReport> {
        let gen = self.abort.current_generation();
        self.replay_skill_with_mode_for_generation(skill, mode, gen, started)
            .await
    }

    /// 绑定入队代次的 Skill 高速回放（防代次过期后复位急停；支持实时纠偏消费、单任务时长硬熔断，
    /// 抓屏失败/Guide/Skipped/Partial/纠偏/超时均保留已完成历史且绝不计命中）
    pub async fn replay_skill_with_mode_for_generation(
        &mut self,
        skill: &mut Skill,
        mode: RunMode,
        expected_gen: u64,
        started: Instant,
    ) -> Result<RunReport> {
        let deadline = compute_deadline(started, self.cfg.general.max_run_secs);
        let mut consumed = Vec::new();
        self.replay_skill_internal(skill, mode, expected_gen, started, deadline, &mut consumed)
            .await
    }

    async fn replay_skill_internal(
        &mut self,
        skill: &mut Skill,
        mode: RunMode,
        expected_gen: u64,
        started: Instant,
        deadline: Option<tokio::time::Instant>,
        consumed_steering: &mut Vec<String>,
    ) -> Result<RunReport> {
        let max_secs = self.cfg.general.max_run_secs;
        let init_mode = self.effective_mode(mode);
        let _arm = if init_mode != RunMode::Guide {
            let Some(g) = self.abort.try_arm_guard_for_generation(expected_gen) else {
                return Ok(RunReport {
                    goal: skill.trigger_goal.clone(),
                    success: false,
                    aborted: true,
                    used_tier0: false,
                    used_skill: Some(skill.name.clone()),
                    summary: "Skill 回放启动前检测到急停信号，已取消".into(),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: Vec::new(),
                });
            };
            Some(g)
        } else {
            if self.abort.try_begin_for_generation(expected_gen).is_err() {
                return Ok(RunReport {
                    goal: skill.trigger_goal.clone(),
                    success: false,
                    aborted: true,
                    used_tier0: false,
                    used_skill: Some(skill.name.clone()),
                    summary: "Skill 回放启动前检测到急停信号，已取消".into(),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps: Vec::new(),
                });
            }
            None
        };
        let mut steps = Vec::new();

        for (idx, sk_step) in skill.steps.iter().enumerate() {
            if self.abort.is_cancelled_for(expected_gen) {
                return Ok(RunReport {
                    goal: skill.trigger_goal.clone(),
                    success: false,
                    aborted: true,
                    used_tier0: false,
                    used_skill: Some(skill.name.clone()),
                    summary: "Skill 回放被用户急停".into(),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps,
                });
            }
            // D06: Skill 回放全程受单任务时长硬熔断约束
            if is_deadline_exceeded(deadline) {
                return Ok(RunReport {
                    goal: skill.trigger_goal.clone(),
                    success: false,
                    aborted: false,
                    used_tier0: false,
                    used_skill: Some(skill.name.clone()),
                    summary: format!(
                        "触发单任务时长硬熔断（超过 {max_secs} 秒），已中止 Skill 回放保护额度"
                    ),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps,
                });
            }
            // D05: Skill 回放途中收到实时纠偏指令时立刻消费并中止剩余固定步骤，交由多模态大脑按新指令接管
            if self.steering.has_pending() {
                let steered = self.steering.drain_all();
                consumed_steering.extend(steered.iter().cloned());
                return Ok(RunReport {
                    goal: skill.trigger_goal.clone(),
                    success: false,
                    aborted: false,
                    used_tier0: false,
                    used_skill: Some(skill.name.clone()),
                    summary: format!(
                        "Skill 回放途中收到实时纠偏指令（{}），已中止原 Skill 后续步骤",
                        steered.join("；")
                    ),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps,
                });
            }
            let st = Instant::now();
            // 抓屏放入可中断阻塞线程池，并与急停、单任务硬超时、实时纠偏并行竞速；
            // 抓屏失败绝不用 `?` 丢弃此前已执行的 `steps` 历史，原样保留交由接管决策
            let snap = match self
                .capture_snapshot_cancellable(expected_gen, deadline, true)
                .await
            {
                CaptureStepResult::Snapshot(s) => *s,
                CaptureStepResult::Aborted => {
                    return Ok(RunReport {
                        goal: skill.trigger_goal.clone(),
                        success: false,
                        aborted: true,
                        used_tier0: false,
                        used_skill: Some(skill.name.clone()),
                        summary: "Skill 感知阶段检测到用户急停，未执行后续动作".into(),
                        replay_html: None,
                        total_ms: started.elapsed().as_millis() as u64,
                        steps,
                    });
                }
                CaptureStepResult::TimedOut => {
                    return Ok(RunReport {
                        goal: skill.trigger_goal.clone(),
                        success: false,
                        aborted: false,
                        used_tier0: false,
                        used_skill: Some(skill.name.clone()),
                        summary: format!(
                            "触发单任务时长硬熔断（超过 {max_secs} 秒），已中止 Skill 回放保护额度"
                        ),
                        replay_html: None,
                        total_ms: started.elapsed().as_millis() as u64,
                        steps,
                    });
                }
                CaptureStepResult::Steered => {
                    let steered = self.steering.drain_all();
                    consumed_steering.extend(steered.iter().cloned());
                    return Ok(RunReport {
                        goal: skill.trigger_goal.clone(),
                        success: false,
                        aborted: false,
                        used_tier0: false,
                        used_skill: Some(skill.name.clone()),
                        summary: format!(
                            "Skill 感知阶段收到实时纠偏指令（{}），已中止原 Skill 后续步骤",
                            steered.join("；")
                        ),
                        replay_html: None,
                        total_ms: started.elapsed().as_millis() as u64,
                        steps,
                    });
                }
                CaptureStepResult::Failed(err) => {
                    let is_aborted = self.abort.is_cancelled_for(expected_gen);
                    return Ok(RunReport {
                        goal: skill.trigger_goal.clone(),
                        success: false,
                        aborted: is_aborted,
                        used_tier0: false,
                        used_skill: Some(skill.name.clone()),
                        summary: if is_aborted {
                            "Skill 抓屏阶段检测到用户急停，已中止回放".into()
                        } else {
                            format!("Skill 第 {} 步抓屏感知失败: {err}", idx + 1)
                        },
                        replay_html: None,
                        total_ms: started.elapsed().as_millis() as u64,
                        steps,
                    });
                }
            };
            // 抓屏完成后立即复检急停、硬超时与实时纠偏，杜绝误执行或误计 hit_count！
            if self.abort.is_cancelled_for(expected_gen) {
                return Ok(RunReport {
                    goal: skill.trigger_goal.clone(),
                    success: false,
                    aborted: true,
                    used_tier0: false,
                    used_skill: Some(skill.name.clone()),
                    summary: "Skill 感知阶段检测到用户急停，未执行后续动作".into(),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps,
                });
            }
            if is_deadline_exceeded(deadline) {
                return Ok(RunReport {
                    goal: skill.trigger_goal.clone(),
                    success: false,
                    aborted: false,
                    used_tier0: false,
                    used_skill: Some(skill.name.clone()),
                    summary: format!(
                        "触发单任务时长硬熔断（超过 {max_secs} 秒），已中止 Skill 回放保护额度"
                    ),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps,
                });
            }
            if self.steering.has_pending() {
                let steered = self.steering.drain_all();
                consumed_steering.extend(steered.iter().cloned());
                return Ok(RunReport {
                    goal: skill.trigger_goal.clone(),
                    success: false,
                    aborted: false,
                    used_tier0: false,
                    used_skill: Some(skill.name.clone()),
                    summary: format!(
                        "Skill 感知阶段收到实时纠偏指令（{}），已中止原 Skill 后续步骤",
                        steered.join("；")
                    ),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps,
                });
            }
            // Skill 回放隐私盾：检测到同屏敏感窗口立刻停止盲点
            if !self.cfg.safety.blocked_windows.is_empty() {
                let on_screen = uia::list_non_minimized_windows();
                if let Some((_title, hit)) = check_privacy_shield_on_screen(
                    snap.capture_rect,
                    snap.foreground_window.as_ref(),
                    &on_screen,
                    &self.cfg.safety.blocked_windows,
                ) {
                    return Ok(RunReport {
                        goal: skill.trigger_goal.clone(),
                        success: false,
                        aborted: false,
                        used_tier0: false,
                        used_skill: Some(skill.name.clone()),
                        summary: format!(
                            "隐私盾拦截：Skill 回放期间同屏出现敏感窗口（命中规则: {hit}），已安全中止"
                        ),
                        replay_html: None,
                        total_ms: started.elapsed().as_millis() as u64,
                        steps,
                    });
                }
            }
            let cur_title = snap.foreground_window.as_ref().map(|w| w.title.as_str());
            let Some(resolved) = resolve_skill_step(sk_step, &snap.elements, cur_title) else {
                tracing::warn!(
                    "Skill [{}] 第 {} 步 UIA 锚点未命中且前景窗口不匹配，中止回放交由主大脑接管",
                    skill.name,
                    idx + 1
                );
                return Ok(RunReport {
                    goal: skill.trigger_goal.clone(),
                    success: false,
                    aborted: false,
                    used_tier0: false,
                    used_skill: Some(skill.name.clone()),
                    summary: format!("Skill 第 {} 步窗口/锚点变化，需切回多模态大脑", idx + 1),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps,
                });
            };
            let step_high_risk = requires_js_confirmation(&resolved)
                || assess_action_risk(&resolved, &snap.elements).0 == RiskLevel::High
                || sk_step
                    .anchor_name
                    .as_deref()
                    .map(|n| crate::guard::match_high_risk_label(&n.to_lowercase()).is_some())
                    .unwrap_or(false);
            let step_mode = self.effective_mode(mode);
            let res = match self
                .execute_single_action_internal(&resolved, &snap, step_mode, deadline, None, true)
                .await
            {
                Ok(r) => r,
                Err(err) => {
                    let err_msg = err.to_string();
                    return Ok(RunReport {
                        goal: skill.trigger_goal.clone(),
                        success: false,
                        aborted: self.abort.is_cancelled_for(expected_gen)
                            || err_msg.contains("急停"),
                        used_tier0: false,
                        used_skill: Some(skill.name.clone()),
                        summary: if is_deadline_exceeded(deadline) || err_msg.contains("时长硬熔断") {
                            format!(
                                "触发单任务时长硬熔断（超过 {max_secs} 秒），已中止 Skill 第 {} 步",
                                idx + 1
                            )
                        } else {
                            format!("Skill 第 {} 步执行失败: {err_msg}", idx + 1)
                        },
                        replay_html: None,
                        total_ms: started.elapsed().as_millis() as u64,
                        steps,
                    });
                }
            };
            let outcome_kind = res.kind;
            let out = res.message;
            steps.push(StepRecord {
                step: idx + 1,
                timestamp: Utc::now().to_rfc3339(),
                thought: format!("Skill [{}] step {}", skill.name, idx + 1),
                actions: vec![resolved],
                window_title: snap
                    .foreground_window
                    .as_ref()
                    .map(|w| w.title.clone())
                    .unwrap_or_default(),
                latency_ms: st.elapsed().as_millis() as u64,
                outcome: out.clone(),
                high_risk: step_high_risk && outcome_kind == ActionOutcomeKind::Executed,
            });
            // C04 & C05: 仅 ActionOutcomeKind::Executed 才允许继续回放；
            // Guided（只读指引）、Skipped（用户审批拒绝）或 Partial（部分成功）均立即中止且绝不计入 hit_count！
            match outcome_kind {
                ActionOutcomeKind::Executed => {}
                ActionOutcomeKind::Guided => {
                    return Ok(RunReport {
                        goal: skill.trigger_goal.clone(),
                        success: false,
                        aborted: false,
                        used_tier0: false,
                        used_skill: Some(skill.name.clone()),
                        summary: format!(
                            "Skill 第 {} 步处于 Guide 只读指引模式，未实际执行，已中止后续步骤",
                            idx + 1
                        ),
                        replay_html: None,
                        total_ms: started.elapsed().as_millis() as u64,
                        steps,
                    });
                }
                ActionOutcomeKind::Skipped => {
                    return Ok(RunReport {
                        goal: skill.trigger_goal.clone(),
                        success: false,
                        aborted: false,
                        used_tier0: false,
                        used_skill: Some(skill.name.clone()),
                        summary: format!(
                            "Skill 第 {} 步未获审批（已跳过），已中止后续步骤回放",
                            idx + 1
                        ),
                        replay_html: None,
                        total_ms: started.elapsed().as_millis() as u64,
                        steps,
                    });
                }
                ActionOutcomeKind::Partial => {
                    return Ok(RunReport {
                        goal: skill.trigger_goal.clone(),
                        success: false,
                        aborted: false,
                        used_tier0: false,
                        used_skill: Some(skill.name.clone()),
                        summary: format!("Skill 第 {} 步部分成功需接管: {out}", idx + 1),
                        replay_html: None,
                        total_ms: started.elapsed().as_millis() as u64,
                        steps,
                    });
                }
            }
            if self.abort.is_cancelled_for(expected_gen) {
                return Ok(RunReport {
                    goal: skill.trigger_goal.clone(),
                    success: false,
                    aborted: true,
                    used_tier0: false,
                    used_skill: Some(skill.name.clone()),
                    summary: "Skill 回放步骤完成后检测到用户急停".into(),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps,
                });
            }
            if self.steering.has_pending() {
                let steered = self.steering.drain_all();
                consumed_steering.extend(steered.iter().cloned());
                return Ok(RunReport {
                    goal: skill.trigger_goal.clone(),
                    success: false,
                    aborted: false,
                    used_tier0: false,
                    used_skill: Some(skill.name.clone()),
                    summary: format!(
                        "Skill 回放途中收到实时纠偏指令（{}），已中止原 Skill 后续步骤",
                        steered.join("；")
                    ),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps,
                });
            }
            if is_deadline_exceeded(deadline) {
                return Ok(RunReport {
                    goal: skill.trigger_goal.clone(),
                    success: false,
                    aborted: false,
                    used_tier0: false,
                    used_skill: Some(skill.name.clone()),
                    summary: format!(
                        "触发单任务时长硬熔断（超过 {max_secs} 秒），已中止 Skill 回放保护额度"
                    ),
                    replay_html: None,
                    total_ms: started.elapsed().as_millis() as u64,
                    steps,
                });
            }
            if idx + 1 < skill.steps.len() {
                tokio::select! {
                    biased;
                    _ = wait_until_aborted_for(&self.abort, expected_gen) => {
                        return Ok(RunReport {
                            goal: skill.trigger_goal.clone(),
                            success: false,
                            aborted: true,
                            used_tier0: false,
                            used_skill: Some(skill.name.clone()),
                            summary: "Skill 回放步间等待期间被用户急停".into(),
                            replay_html: None,
                            total_ms: started.elapsed().as_millis() as u64,
                            steps,
                        });
                    }
                    _ = wait_until_deadline(deadline) => {
                        return Ok(RunReport {
                            goal: skill.trigger_goal.clone(),
                            success: false,
                            aborted: false,
                            used_tier0: false,
                            used_skill: Some(skill.name.clone()),
                            summary: format!(
                                "触发单任务时长硬熔断（超过 {max_secs} 秒），已中止 Skill 步间等待"
                            ),
                            replay_html: None,
                            total_ms: started.elapsed().as_millis() as u64,
                            steps,
                        });
                    }
                    _ = wait_until_steered(&self.steering) => {
                        let steered = self.steering.drain_all();
                        consumed_steering.extend(steered.iter().cloned());
                        return Ok(RunReport {
                            goal: skill.trigger_goal.clone(),
                            success: false,
                            aborted: false,
                            used_tier0: false,
                            used_skill: Some(skill.name.clone()),
                            summary: format!(
                                "Skill 步间等待期间收到实时纠偏指令（{}），已中止原 Skill 后续步骤",
                                steered.join("；")
                            ),
                            replay_html: None,
                            total_ms: started.elapsed().as_millis() as u64,
                            steps,
                        });
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(140)) => {}
                }
            }
        }

        if self.abort.is_cancelled_for(expected_gen) {
            return Ok(RunReport {
                goal: skill.trigger_goal.clone(),
                success: false,
                aborted: true,
                used_tier0: false,
                used_skill: Some(skill.name.clone()),
                summary: "Skill 回放结束前检测到用户急停".into(),
                replay_html: None,
                total_ms: started.elapsed().as_millis() as u64,
                steps,
            });
        }
        if self.steering.has_pending() {
            let steered = self.steering.drain_all();
            consumed_steering.extend(steered.iter().cloned());
            return Ok(RunReport {
                goal: skill.trigger_goal.clone(),
                success: false,
                aborted: false,
                used_tier0: false,
                used_skill: Some(skill.name.clone()),
                summary: format!(
                    "Skill 回放结束前收到实时纠偏指令（{}），已交由新指令接管",
                    steered.join("；")
                ),
                replay_html: None,
                total_ms: started.elapsed().as_millis() as u64,
                steps,
            });
        }
        if is_deadline_exceeded(deadline) {
            return Ok(RunReport {
                goal: skill.trigger_goal.clone(),
                success: false,
                aborted: false,
                used_tier0: false,
                used_skill: Some(skill.name.clone()),
                summary: format!(
                    "触发单任务时长硬熔断（超过 {max_secs} 秒），未完成 Skill 回放"
                ),
                replay_html: None,
                total_ms: started.elapsed().as_millis() as u64,
                steps,
            });
        }

        self.skills.increment_hit(skill);
        Ok(RunReport {
            goal: skill.trigger_goal.clone(),
            success: true,
            aborted: false,
            used_tier0: false,
            used_skill: Some(skill.name.clone()),
            summary: format!("Skill [{}] 高速回放完成（共 {} 步）", skill.name, skill.steps.len()),
            replay_html: None,
            total_ms: started.elapsed().as_millis() as u64,
            steps,
        })
    }

    /// 执行单个原子动作（对外兼容包装，返回结果文本）
    pub async fn execute_single_action(
        &self,
        action: &Action,
        snapshot: &DesktopSnapshot,
        mode: RunMode,
    ) -> Result<String> {
        Ok(self
            .execute_single_action_detailed(action, snapshot, mode)
            .await?
            .message)
    }

    /// 执行单个原子动作并返回精确执行分类（Executed / Guided / Skipped / Partial）
    pub async fn execute_single_action_detailed(
        &self,
        action: &Action,
        snapshot: &DesktopSnapshot,
        mode: RunMode,
    ) -> Result<ActionExecutionResult> {
        self.execute_single_action_internal(action, snapshot, mode, None, None, false)
            .await
    }

    /// 带硬超时上限与 API 预算约束的单动作执行（供 MCP `desktop_act` 批处理共用）
    pub(crate) async fn execute_single_action_with_limits(
        &self,
        action: &Action,
        snapshot: &DesktopSnapshot,
        mode: RunMode,
        deadline: Option<tokio::time::Instant>,
        api_budget: Option<&ApiBudget>,
    ) -> Result<ActionExecutionResult> {
        self.execute_single_action_internal(action, snapshot, mode, deadline, api_budget, false)
            .await
    }

    async fn execute_single_action_internal(
        &self,
        action: &Action,
        snapshot: &DesktopSnapshot,
        mode: RunMode,
        deadline: Option<tokio::time::Instant>,
        api_budget: Option<&ApiBudget>,
        interrupt_on_steer: bool,
    ) -> Result<ActionExecutionResult> {
        if self.abort.is_aborted() {
            return Err(anyhow!("操作已被用户急停中止"));
        }
        if is_deadline_exceeded(deadline) {
            return Err(anyhow!("触发单任务时长硬熔断，已中止动作"));
        }
        let hi_ms = self.cfg.overlay.highlight_duration_ms;

        // Guide（只读指引）模式：只高亮标注，绝不注入真实键鼠或 Shell 写操作，且明确标记为 Guided 绝不进 Skill
        if mode == RunMode::Guide {
            let msg = match action {
                Action::Highlight { element_id, x, y, label } => {
                    let rect = resolve_highlight_rect(*element_id, *x, *y, snapshot);
                    self.overlay.highlight(rect, label.clone(), hi_ms.max(2500));
                    format!("已标注指引: {label}")
                }
                Action::ClickElement { element_id, .. } => {
                    if let Some(el) = snapshot.elements.iter().find(|e| e.id == *element_id) {
                        self.overlay
                            .highlight(el.rect, format!("{} [{}] {}",ui::GUIDE.get(), el.id, el.name), hi_ms.max(2500));
                        format!("Guide 高亮元素 [{}] {}", el.id, el.name)
                    } else {
                        format!("Guide 跳过未知元素 #{element_id}")
                    }
                }
                Action::ClickNorm { x, y, .. } => {
                    let (sx, sy) = dpi::norm_to_screen(*x, *y, snapshot.capture_rect);
                    self.overlay
                        .highlight(Rect::new(sx - 24, sy - 24, 48, 48), ui::HERE.get(), hi_ms.max(2500));
                    format!("Guide 高亮坐标 ({sx},{sy})")
                }
                other => format!("Guide 模式仅展示建议，未实际执行: {other:?}"),
            };
            return Ok(ActionExecutionResult::guided(msg));
        }

        // C01: Background 严格静默模式统一白名单校验必须放在 UIPI 与 check_approval 之前！
        // 避免 Background 已禁止的动作（如 Launch/Hotkey/FocusWindow）先弹出前台审批 MessageBoxW 抢占用户焦点！
        if mode == RunMode::Background && !is_action_allowed_in_background(action) {
            return Err(anyhow!(
                "Background 静默模式禁止执行可能移动物理鼠标或抢占前台焦点的动作；请改用支持 UIA 后台的 click_element / set_element_text 或 CDP，或切换至 drive 模式"
            ));
        }

        // UIPI 权限隔离防呆检测：若当前前景窗口是管理员提权进程而自身非管理员，Windows 内核会静默丢弃所有键鼠注入；
        // 立刻显式阻断并提示用户，杜绝大模型误以为没点上而陷入疯狂重试死循环！
        let injects_win_input = matches!(
            action,
            Action::ClickElement { .. }
                | Action::SetElementText { .. }
                | Action::ClickNorm { .. }
                | Action::ClickAbs { .. }
                | Action::LocateAndClick { .. }
                | Action::DragNorm { .. }
                | Action::TypeText { .. }
                | Action::Hotkey { .. }
                | Action::Scroll { .. }
        );
        if injects_win_input {
            if let Some(ref win) = snapshot.foreground_window {
                if uia::is_uipi_blocked(win.pid) {
                    return Err(anyhow!(
                        "UIPI 权限隔离提示：前景窗口「{}」(pid={}) 正以管理员权限运行，普通权限无法向其注入键鼠输入。请手动处理该窗口，或以管理员身份运行 AeroDive。",
                        win.title,
                        win.pid
                    ));
                }
            }
        }

        if let Action::Launch { target, .. } = action {
            crate::guard::validate_launch_target(target, self.cfg.general.allow_shell)?;
        }
        if matches!(action, Action::CdpNavigate { .. } | Action::CdpEval { .. }) && self.cfg.general.cdp_port == 0 {
            return Err(anyhow!("CDP 已在配置中关闭 (cdp_port=0)"));
        }
        // 安全审批检查（异步，弹窗在 spawn_blocking 中执行并自动暂缓物理鼠标急停）
        if !self.check_approval(mode, action, &snapshot.elements).await? {
            if !self.interactive_dialogs {
                return Err(anyhow!(
                    "安全护栏拒绝：{} 模式在无头/MCP 下不会自动执行需确认操作，请经人工确认后改用 mode=\"drive\" 或 \"background\" 显式放行",
                    mode
                ));
            }
            return Ok(ActionExecutionResult::skipped("用户拒绝执行该动作，已跳过".into()));
        }

        if self.abort.is_aborted() || is_deadline_exceeded(deadline) {
            return Err(anyhow!("动作审批后检测到急停或超时，已中止"));
        }
        let move_ms = self.cfg.safety.mouse_move_ms;

        let msg: String = match action {
            Action::ClickElement {
                element_id,
                button,
                double,
            } => {
                let el = snapshot
                    .elements
                    .iter()
                    .find(|e| e.id == *element_id)
                    .ok_or_else(|| anyhow!("UIA/OCR 列表中未找到元素编号 #{element_id}"))?;
                self.overlay
                    .highlight(el.rect, format!("{} [{}] {}",ui::CLICK.get(), el.id, el.name), hi_ms.min(900));

                // Background 模式：严格走 UIA COM 后台静默触发，失败时明确报错绝不偷偷动真鼠标！
                if mode == RunMode::Background {
                    if matches!(button, crate::types::MouseButton::Left) && !double {
                        if let Ok(Some(bg_msg)) = uia::background_invoke_element(el) {
                            return Ok(ActionExecutionResult::executed(bg_msg));
                        }
                    }
                    return Err(anyhow!(
                        "Background 静默模式未执行：控件 [{}] \"{}\" 不支持 UIA 后台静默触发（或已移位/为右键双击），为避免抢占物理鼠标已中止该动作，请切换至 drive 模式",
                        el.id,
                        el.name
                    ));
                }

                let (cx, cy) = el.rect.center();
                input::click_at(cx, cy, *button, *double, move_ms, &self.abort)?;
                format!("已点击 [{}] \"{}\" @({cx},{cy})", el.id, el.name)
            }

            Action::SetElementText {
                element_id,
                text,
                press_enter,
            } => {
                let el = snapshot
                    .elements
                    .iter()
                    .find(|e| e.id == *element_id)
                    .ok_or_else(|| anyhow!("UIA/OCR 列表中未找到元素编号 #{element_id}"))?;
                self.overlay
                    .highlight(el.rect, format!("{} [{}] {}",ui::WRITE.get(), el.id, el.name), hi_ms.min(900));

                // 优先尝试 UIA ValuePattern + PostMessageW 后台静默填字与回车，精确区分完全成功/部分成功/不支持
                if mode == RunMode::Background || !press_enter {
                    match uia::background_set_value(el, text, *press_enter)? {
                        uia::BackgroundSetValueOutcome::FullSuccess(bg_msg) => {
                            return Ok(ActionExecutionResult::executed(bg_msg));
                        }
                        uia::BackgroundSetValueOutcome::PartialTextOnly { message, .. } => {
                            // 文本已写入输入框但回车投递失败：明确以 Partial 返回，严禁再次重复输入文本！
                            return Ok(ActionExecutionResult::partial(message));
                        }
                        uia::BackgroundSetValueOutcome::NotSupported => {}
                    }
                }
                if mode == RunMode::Background {
                    return Err(anyhow!(
                        "Background 静默模式未执行：控件 [{}] \"{}\" 不支持 UIA 后台 ValuePattern 写入（或已移位），为避免抢占物理鼠标与焦点已中止该动作，请切换至 drive 模式",
                        el.id,
                        el.name
                    ));
                }

                let (cx, cy) = el.rect.center();
                input::click_at(cx, cy, crate::types::MouseButton::Left, false, move_ms, &self.abort)?;
                input::type_unicode_text_with_options(
                    text,
                    true,
                    *press_enter,
                    self.cfg.safety.prefer_clipboard_paste,
                    self.cfg.safety.clipboard_restore_delay_ms,
                    &self.abort,
                )?;
                format!(
                    "已点击并输入 [{}] \"{}\" (enter={press_enter})",
                    el.id, el.name
                )
            }

            Action::CdpNavigate { .. } | Action::CdpEval { .. } => {
                let port = self.cfg.general.cdp_port;
                let blocked = &self.cfg.safety.blocked_windows;
                let gen = self.abort.current_generation();
                let run = async {
                    if let Action::CdpNavigate { url } = action {
                        if crate::guard::check_privacy_shield_text(url, blocked).is_some() {
                            return Err(anyhow!("隐私盾拦截：禁止导航到敏感 URL"));
                        }
                    }
                    let target = cdp::resolve_matching_target(port, &cdp::CdpTabFilter::default()).await?;
                    cdp::check_target(&target, port, blocked)?;
                    if self.abort.is_cancelled_for(gen) || is_deadline_exceeded(deadline) {
                        return Err(anyhow!("浏览器 CDP 目标解析后检测到急停或超时"));
                    }
                    match action {
                        Action::CdpNavigate { url } => cdp::cdp_navigate_with_ws(&target, url).await,
                        Action::CdpEval { expression } => cdp::cdp_eval_js_with_ws(&target, expression).await,
                        _ => unreachable!(),
                    }
                };
                let result = tokio::select! {
                    biased;
                    _ = self.abort.wait_cancelled_for(gen) => return Err(anyhow!("浏览器 CDP 操作已被用户急停中止")),
                    _ = wait_until_deadline(deadline) => return Err(anyhow!("浏览器 CDP 操作触发单任务时长硬熔断")),
                    result = run => result,
                };
                if self.abort.is_cancelled_for(gen) || is_deadline_exceeded(deadline) {
                    return Err(anyhow!("浏览器 CDP 返回前检测到急停或超时"));
                }
                result?
            }

            Action::ClickNorm {
                x,
                y,
                button,
                double,
            } => {
                let (sx, sy) = dpi::norm_to_screen(*x, *y, snapshot.capture_rect);
                self.overlay.highlight(
                    Rect::new(sx - 20, sy - 20, 40, 40),
                    format!("{} ({sx},{sy})",ui::CLICK.get()),
                    hi_ms.min(900),
                );
                input::click_at(sx, sy, *button, *double, move_ms, &self.abort)?;
                format!("已点击归一化坐标 ({x:.1},{y:.1}) -> ({sx},{sy})")
            }

            Action::ClickAbs {
                x,
                y,
                button,
                double,
            } => {
                self.overlay.highlight(
                    Rect::new(x - 20, y - 20, 40, 40),
                    format!("{} ({x},{y})",ui::CLICK.get()),
                    hi_ms.min(900),
                );
                input::click_at(*x, *y, *button, *double, move_ms, &self.abort)?;
                format!("已点击像素坐标 ({x},{y})")
            }

            Action::LocateAndClick {
                target,
                button,
                double,
            } => {
                // Grounding 隐私盾保护：若启用了云端视觉定位小模型，外发截图前同样执行同屏隐私盾扫描
                if self.cfg.grounding.enabled
                    && (self.cfg.safety.privacy_shield_local_too
                        || !self.cfg.grounding.is_local_endpoint())
                {
                    let on_screen = uia::list_non_minimized_windows();
                    if let Some((_title, hit)) = check_privacy_shield_on_screen(
                        snapshot.capture_rect,
                        snapshot.foreground_window.as_ref(),
                        &on_screen,
                        &self.cfg.safety.blocked_windows,
                    ) {
                        return Err(anyhow!(
                            "隐私盾拦截：同屏存在敏感窗口（命中规则: {hit}），已禁止向云端 Grounding 模型发送截屏"
                        ));
                    }
                }

                // 优先调用 System 1 视觉定位小模型（支持急停、硬超时与全局 API 预算约束），其次退回无歧义 UIA 匹配
                let locate_res = tokio::select! {
                    biased;
                    _ = wait_until_aborted(&self.abort) => {
                        return Err(anyhow!("视觉定位请求已被用户急停中止"));
                    }
                    _ = wait_until_deadline(deadline) => {
                        return Err(anyhow!("视觉定位请求触发单任务时长硬熔断"));
                    }
                    res = self.router.locate_with_budget(target, &snapshot.jpeg_bytes, api_budget) => res,
                };
                if self.abort.is_aborted() {
                    return Err(anyhow!("视觉定位完成后检测到用户急停，未执行点击"));
                }
                if is_deadline_exceeded(deadline) {
                    return Err(anyhow!("视觉定位完成后触发单任务时长硬熔断，未执行点击"));
                }
                let located_pt = match locate_res {
                    Ok(pt) => pt,
                    Err(e) => {
                        let msg = e.to_string();
                        if msg.contains("API 预算熔断")
                            || msg.contains("时长硬熔断")
                            || msg.contains("安全策略拒绝")
                            || msg.contains("急停")
                        {
                            return Err(e);
                        }
                        tracing::warn!("Grounding 定位调用失败，降级尝试无歧义 UIA 匹配: {msg}");
                        None
                    }
                };
                if let Some((nx, ny)) = located_pt {
                    let (sx, sy) = dpi::norm_to_screen(nx, ny, snapshot.capture_rect);
                    self.overlay.highlight(
                        Rect::new(sx - 22, sy - 22, 44, 44),
                        format!("S1: {target}"),
                        hi_ms.min(900),
                    );
                    input::click_at(sx, sy, *button, *double, move_ms, &self.abort)?;
                    format!("System 1 定位 \"{target}\" -> ({sx},{sy}) 并已点击")
                } else if let Some(el) = uia::fuzzy_find_element(&snapshot.elements, target) {
                    self.overlay
                        .highlight(el.rect, format!("UIA: {}", el.name), hi_ms.min(900));
                    let (cx, cy) = el.rect.center();
                    input::click_at(cx, cy, *button, *double, move_ms, &self.abort)?;
                    format!("UIA 匹配 \"{}\" -> ({cx},{cy}) 并已点击", el.name)
                } else {
                    return Err(anyhow!("未能通过 Grounding 或 UIA 无歧义定位目标: {target}"));
                }
            }

            Action::DragNorm {
                from_x,
                from_y,
                to_x,
                to_y,
            } => {
                let (x1, y1) = dpi::norm_to_screen(*from_x, *from_y, snapshot.capture_rect);
                let (x2, y2) = dpi::norm_to_screen(*to_x, *to_y, snapshot.capture_rect);
                input::drag_abs(x1, y1, x2, y2, move_ms, &self.abort)?;
                format!("已拖拽 ({x1},{y1}) -> ({x2},{y2})")
            }

            Action::TypeText {
                text,
                press_enter,
                clear_first,
            } => {
                input::type_unicode_text_with_options(
                    text,
                    *clear_first,
                    *press_enter,
                    self.cfg.safety.prefer_clipboard_paste,
                    self.cfg.safety.clipboard_restore_delay_ms,
                    &self.abort,
                )?;
                format!(
                    "已输入文本 \"{}\" (enter={press_enter})",
                    crate::types::truncate_str(text, 30)
                )
            }

            Action::Hotkey { keys } => {
                input::send_hotkey(keys, &self.abort)?;
                format!("已发送快捷键 {}", keys.join("+"))
            }

            Action::Scroll { delta, x, y } => {
                let at = match (x, y) {
                    (Some(nx), Some(ny)) => Some(dpi::norm_to_screen(*nx, *ny, snapshot.capture_rect)),
                    _ => None,
                };
                input::scroll(*delta, at, move_ms, &self.abort)?;
                format!("已滚动滚轮 delta={delta}")
            }

            Action::Launch { target, args } => {
                tier0::launch_target_checked(target, args, self.cfg.general.allow_shell)?
            }

            Action::FocusWindow { title_contains } => {
                if let Some(w) = uia::focus_window_by_title_checked(title_contains, &self.cfg.safety.blocked_windows)? {
                    format!("已聚焦窗口: {}", w.title)
                } else {
                    return Err(anyhow!("未找到包含 \"{title_contains}\" 的可见窗口"));
                }
            }

            Action::Shell { command } => {
                if !self.cfg.general.allow_shell {
                    return Err(anyhow!("配置已禁止 Shell 执行 (allow_shell=false)"));
                }
                let timeout_secs = match deadline {
                    Some(d) => {
                        let rem = d.saturating_duration_since(tokio::time::Instant::now());
                        if rem.is_zero() {
                            return Err(anyhow!("触发单任务时长硬熔断，未启动 Shell 子进程"));
                        }
                        rem.as_secs().clamp(1, 30)
                    }
                    None => 30,
                };
                let gen = self.abort.current_generation();
                let out = tokio::select! {
                    biased;
                    _ = self.abort.wait_cancelled_for(gen) => return Err(anyhow!("Shell 已被急停取消")),
                    _ = wait_until_deadline(deadline) => {
                        return Err(anyhow!("Shell 执行触发单任务时长硬熔断，已终止子进程"));
                    }
                    res = tier0::run_powershell_async(command, timeout_secs, &self.abort) => res?,
                };
                if self.abort.is_cancelled_for(gen) || is_deadline_exceeded(deadline) {
                    return Err(anyhow!("Shell 返回前检测到急停或超时"));
                }
                out
            }

            Action::SetClipboard { text } => {
                input::set_clipboard_text(text)?;
                format!("已写入剪贴板 ({} 字符)", text.chars().count())
            }

            Action::Highlight {
                element_id,
                x,
                y,
                label,
            } => {
                let rect = resolve_highlight_rect(*element_id, *x, *y, snapshot);
                self.overlay.highlight(rect, label.clone(), hi_ms);
                format!("已高亮标注: {label}")
            }

            Action::Sleep { ms } => {
                let dur = std::time::Duration::from_millis((*ms).min(8000));
                tokio::select! {
                    biased;
                    _ = wait_until_aborted(&self.abort) => {
                        return Err(anyhow!("等待期间已被用户急停中止"));
                    }
                    _ = wait_until_deadline(deadline) => {
                        return Err(anyhow!("等待期间触发单任务时长硬熔断"));
                    }
                    _ = wait_until_steered_if(&self.steering, interrupt_on_steer) => {
                        "等待因收到实时纠偏提前结束".to_string()
                    }
                    _ = tokio::time::sleep(dur) => format!("等待 {ms}ms"),
                }
            }

            Action::Done { summary } => summary.clone(),
            Action::AskUser { question } => question.clone(),
        };
        Ok(ActionExecutionResult::executed(msg))
    }

    pub(crate) async fn check_approval(
        &self,
        mode: RunMode,
        action: &Action,
        elements: &[crate::types::UiElement],
    ) -> Result<bool> {
        let (risk, reason) = assess_action_risk(action, elements);
        // 自由 JS 不能仅凭未命中危险词就自动获批。
        let free_js = requires_js_confirmation(action);
        let need_confirm = match mode {
            RunMode::Guide => return Ok(false),
            RunMode::Drive | RunMode::Background => risk == RiskLevel::High || free_js,
            RunMode::Approve => risk != RiskLevel::Safe || free_js,
        };
        if !need_confirm {
            return Ok(true);
        }
        if !self.interactive_dialogs {
            // 无头 / MCP 模式下无原生弹窗：任何触发 need_confirm 的动作均拒绝自动放行
            // （Approve 模式严格拦 Caution 与 High；Drive/Background 仅对 High 触发 need_confirm）
            return Ok(false);
        }
        let level = match risk {
            RiskLevel::High => ui::HIGH.get(),
            RiskLevel::Caution => ui::CAUTION.get(),
            RiskLevel::Safe => ui::SAFE.get(),
        };
        let explanation = match action {
            Action::Shell{..} => ui::RISK_SHELL,
            Action::CdpEval{..} => ui::RISK_JS,
            Action::CdpNavigate{..}|Action::Launch{..} => ui::RISK_OPEN,
            Action::Hotkey{..} => ui::RISK_KEY,
            Action::TypeText{..}|Action::SetElementText{..} => ui::RISK_TYPE,
            Action::ClickElement{..}|Action::ClickNorm{..}|Action::LocateAndClick{..} => ui::RISK_CLICK,
            _=>ui::RISK_OTHER,
        };
        // Keep specific risk evidence (including the matched control) alongside translated guidance.
        let evidence=if ui::current()==ui::Language::Hans {reason}
            else {format!("{}\n{}",explanation.get(),reason)};
        let detail=ui::CONFIRM.render(&[&level,&evidence,&serde_json::to_string(action)?]);
        // 放到阻塞线程池中弹出 MessageBoxW，绝不卡死 Tokio 工作线程（弹窗内部自动通过 RAII 守卫暂缓鼠标急停）
        let allowed = tokio::task::spawn_blocking(move || {
            confirm_native_dialog(ui::REVIEW.get(), &detail)
        })
        .await
        .unwrap_or(false);
        Ok(allowed)
    }
}

fn compute_deadline(started: Instant, max_run_secs: u64) -> Option<tokio::time::Instant> {
    if max_run_secs == 0 {
        None
    } else {
        Some(tokio::time::Instant::from_std(started) + std::time::Duration::from_secs(max_run_secs))
    }
}

fn is_deadline_exceeded(deadline: Option<tokio::time::Instant>) -> bool {
    deadline
        .map(|d| tokio::time::Instant::now() >= d)
        .unwrap_or(false)
}

async fn wait_until_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending::<()>().await,
    }
}

async fn wait_until_aborted(abort: &AbortSignal) {
    abort.wait_aborted().await;
}

async fn wait_until_aborted_for(abort: &AbortSignal, expected_gen: u64) {
    abort.wait_cancelled_for(expected_gen).await;
}

async fn wait_until_steered(steering: &SteeringQueue) {
    steering.wait_pending().await;
}

async fn wait_until_steered_if(steering: &SteeringQueue, enabled: bool) {
    if !enabled {
        std::future::pending::<()>().await;
    } else {
        wait_until_steered(steering).await;
    }
}

fn resolve_highlight_rect(
    element_id: Option<u32>,
    x: Option<f32>,
    y: Option<f32>,
    snapshot: &DesktopSnapshot,
) -> Rect {
    if let Some(id) = element_id {
        if let Some(el) = snapshot.elements.iter().find(|e| e.id == id) {
            return el.rect;
        }
    }
    if let (Some(nx), Some(ny)) = (x, y) {
        let (sx, sy) = dpi::norm_to_screen(nx, ny, snapshot.capture_rect);
        return Rect::new(sx - 30, sy - 30, 60, 60);
    }
    Rect::new(snapshot.capture_rect.x + 100, snapshot.capture_rect.y + 100, 120, 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_headless_approve_blocks_caution_and_background_refuses_physical_input() {
        let cfg = AppConfig::default();
        let abort = AbortSignal::new();
        let overlay = NativeOverlay::start(false, RunMode::Approve);
        let agent = AeroDiveAgent::new(cfg, abort, overlay, false);

        let caution_act = Action::ClickNorm {
            x: 500.0,
            y: 500.0,
            button: crate::types::MouseButton::Left,
            double: false,
        };
        // MCP 无头 Approve 模式绝不能自动放行 Caution 动作
        assert!(!agent.check_approval(RunMode::Approve, &caution_act, &[]).await.unwrap());
        // Drive 模式下允许 Caution，但依然拦截 High
        assert!(agent.check_approval(RunMode::Drive, &caution_act, &[]).await.unwrap());
        let high_act = Action::Launch {
            target: "powershell.exe".into(),
            args: vec!["-Command".into(), "whoami".into()],
        };
        assert!(!agent.check_approval(RunMode::Drive, &high_act, &[]).await.unwrap());

        // Background 严格静默模式必须明确拒绝物理键鼠动作，绝不偷偷动真鼠标
        let dummy_snap = DesktopSnapshot {
            backend: "test".into(),
            capture_ms: 0,
            uia_ms: 0,
            ocr_ms: 0,
            uia_count: 0,
            ocr_count: 0,
            capture_rect: Rect::new(0, 0, 1920, 1080),
            image_width: 1280,
            image_height: 720,
            jpeg_bytes: vec![],
            frame_hash: 0,
            dirty_rects: 0,
            foreground_window: None,
            elements: vec![],
        };
        let bg_err = agent
            .execute_single_action(&caution_act, &dummy_snap, RunMode::Background)
            .await;
        assert!(bg_err.is_err());

        // C01: Background 模式同样必须拦截 FocusWindow 与 Launch，防止抢占前台焦点
        let focus_err = agent
            .execute_single_action(
                &Action::FocusWindow {
                    title_contains: "Chrome".into(),
                },
                &dummy_snap,
                RunMode::Background,
            )
            .await;
        assert!(focus_err.is_err());
        let launch_err = agent
            .execute_single_action(
                &Action::Launch {
                    target: "notepad".into(),
                    args: vec![],
                },
                &dummy_snap,
                RunMode::Background,
            )
            .await;
        assert!(launch_err.is_err());

        // C01: Background 禁止的高危动作（如 Launch powershell）必须在弹窗审批前直接拒绝，绝不弹前台确认框！
        let interactive_agent = AeroDiveAgent::new(
            AppConfig::default(),
            AbortSignal::new(),
            NativeOverlay::start(false, RunMode::Background),
            true,
        );
        let bg_high_launch = interactive_agent
            .execute_single_action_detailed(&high_act, &dummy_snap, RunMode::Background)
            .await;
        assert!(
            bg_high_launch.is_err(),
            "Background 模式应先于审批弹窗直接静默拒绝高危 Launch"
        );
        assert!(
            bg_high_launch.unwrap_err().to_string().contains("Background 静默模式"),
            "报错应明确来自 Background 白名单拦截而非弹窗拒绝"
        );

        // C04: Guide 模式下仅展示建议，返回 ActionOutcomeKind::Guided（绝不进入 Skill 录制）
        let guided_res = agent
            .execute_single_action_detailed(&caution_act, &dummy_snap, RunMode::Guide)
            .await
            .unwrap();
        assert_eq!(guided_res.kind, ActionOutcomeKind::Guided);

        // 急停状态下任何动作（包括 Sleep）都必须立刻被拒绝，绝不悄悄返回 Ok
        let aborted_sig = AbortSignal::new();
        aborted_sig.trigger();
        let aborted_agent = AeroDiveAgent::new(
            AppConfig::default(),
            aborted_sig,
            NativeOverlay::start(false, RunMode::Drive),
            false,
        );
        let sleep_res = aborted_agent
            .execute_single_action_detailed(&Action::Sleep { ms: 5 }, &dummy_snap, RunMode::Drive)
            .await;
        assert!(sleep_res.is_err(), "已触发急停时 Sleep 动作必须立刻拒绝");
    }

    #[test]
    fn test_skill_mid_run_failure_preserves_history_and_blocks_irreversible_retry() {
        // 1. 普通步骤（例如已输入文本）中途锚点失效：保留全部已完成历史与禁重复提示词
        let completed = vec![StepRecord {
            step: 1,
            timestamp: "2026-01-01T00:00:00Z".into(),
            thought: "Skill step 1".into(),
            actions: vec![Action::SetElementText {
                element_id: 2,
                text: "报销单".into(),
                press_enter: false,
            }],
            window_title: "表单".into(),
            latency_ms: 50,
            outcome: "已输入".into(),
            high_risk: false,
        }];
        match plan_skill_takeover("报销流程", completed, "第 2 步锚点变化") {
            SkillTakeoverPlan::ContinueWithHistory {
                history,
                steering_note,
            } => {
                assert_eq!(history.len(), 1, "必须保留已执行的 Skill 历史步骤");
                assert!(steering_note.contains("绝不要从头重复"));
            }
            other => panic!("expected ContinueWithHistory, got {other:?}"),
        }

        // 2. 包含不可重复的高副作用步骤（如 Shell）后中途失败：禁止从头盲目重试，直接安全停机
        let irreversible = vec![StepRecord {
            step: 1,
            timestamp: "2026-01-01T00:00:00Z".into(),
            thought: "Skill shell step".into(),
            actions: vec![Action::Shell {
                command: "echo deploy".into(),
            }],
            window_title: "终端".into(),
            latency_ms: 100,
            outcome: "exit=0".into(),
            high_risk: false,
        }];
        match plan_skill_takeover("部署脚本", irreversible, "第 2 步锚点变化") {
            SkillTakeoverPlan::StopSafely(reason) => {
                assert!(reason.contains("不可重复副作用"));
            }
            other => panic!("expected StopSafely, got {other:?}"),
        }

        // 3. C06 高风险点击（如点击“确认支付”）即使接管时没有 UIA elements，也绝不能降级为 ContinueWithHistory
        let high_risk_click_by_flag = vec![StepRecord {
            step: 1,
            timestamp: "2026-01-01T00:00:00Z".into(),
            thought: "Skill pay click".into(),
            actions: vec![Action::ClickElement {
                element_id: 7,
                button: crate::types::MouseButton::Left,
                double: false,
            }],
            window_title: "收银台".into(),
            latency_ms: 40,
            outcome: "已点击 [7] \"确认\"".into(),
            high_risk: true,
        }];
        assert!(matches!(
            plan_skill_takeover("结账技能", high_risk_click_by_flag, "第 2 步锚点变化"),
            SkillTakeoverPlan::StopSafely(_)
        ));
        let high_risk_click_by_outcome = vec![StepRecord {
            step: 1,
            timestamp: "2026-01-01T00:00:00Z".into(),
            thought: "Skill pay click".into(),
            actions: vec![Action::ClickElement {
                element_id: 7,
                button: crate::types::MouseButton::Left,
                double: false,
            }],
            window_title: "收银台".into(),
            latency_ms: 40,
            outcome: "已点击 [7] \"确认支付\" @(500,500)".into(),
            high_risk: false,
        }];
        assert!(matches!(
            plan_skill_takeover("结账技能", high_risk_click_by_outcome, "第 2 步抓屏感知失败"),
            SkillTakeoverPlan::StopSafely(_)
        ));

        // 4. C04 用户拒绝/Guide 中止、硬熔断以及隐私盾硬阻断均安全停机，不偷偷交给大脑继续
        assert!(matches!(
            plan_skill_takeover("测试技能", vec![], "Skill 第 1 步未获审批（已跳过），已中止后续步骤回放"),
            SkillTakeoverPlan::StopSafely(_)
        ));
        assert!(matches!(
            plan_skill_takeover("测试技能", vec![], "隐私盾拦截：命中规则 bitwarden"),
            SkillTakeoverPlan::StopSafely(_)
        ));
        assert!(matches!(
            plan_skill_takeover("测试技能", vec![], "触发单任务时长硬熔断（超过 1 秒），已中止 Skill 回放"),
            SkillTakeoverPlan::StopSafely(_)
        ));
    }

    #[tokio::test]
    async fn test_d05_skill_consumes_live_steering_and_stops_without_hit() {
        let mut cfg = AppConfig::default();
        cfg.general.enable_trace = false;
        cfg.safety.blocked_windows.clear();

        let abort = AbortSignal::new();
        let steering = SteeringQueue::new();
        let overlay = NativeOverlay::start(false, RunMode::Drive);
        let mut agent = AeroDiveAgent::with_steering(cfg, abort, overlay, steering.clone(), false);

        let mut sk = Skill {
            id: "steer_test".into(),
            name: "长等待技能".into(),
            trigger_goal: "测试实时纠偏".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            hit_count: 0,
            steps: vec![
                SkillStep {
                    action: Action::Sleep { ms: 2000 },
                    window_hint: None,
                    anchor_name: None,
                    anchor_control_type: None,
                    anchor_automation_id: None,
                    fallback_norm: None,
                },
                SkillStep {
                    action: Action::Sleep { ms: 2000 },
                    window_hint: None,
                    anchor_name: None,
                    anchor_control_type: None,
                    anchor_automation_id: None,
                    fallback_norm: None,
                },
            ],
        };

        let steering_bg = steering.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            steering_bg.push("改为只导出 PDF，不要提交");
        });

        let started = Instant::now();
        let rep = agent
            .replay_skill_with_mode(&mut sk, RunMode::Drive, started)
            .await
            .expect("replay_skill should return Ok(RunReport)");

        assert!(!rep.success, "收到实时纠偏后 Skill 绝不能继续完成并报 success=true");
        assert!(!rep.aborted);
        assert_eq!(sk.hit_count, 0, "被纠偏中断的 Skill 绝不能增加 hit_count");
        assert!(
            rep.summary.contains("改为只导出 PDF"),
            "回放报告应明确记录已消费的实时纠偏指令，实际: {}",
            rep.summary
        );
        assert!(
            !steering.has_pending(),
            "Skill 中止时应实际消费掉 SteeringQueue 中的纠偏指令"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(1200),
            "Skill 应在收到纠偏后立即中断，而非继续跑完 4 秒（实际耗时 {:?}）",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn test_d06_skill_enforces_hard_wall_clock_timeout() {
        let mut cfg = AppConfig::default();
        cfg.general.enable_trace = false;
        cfg.general.max_run_secs = 1;
        cfg.safety.blocked_windows.clear();

        let abort = AbortSignal::new();
        let overlay = NativeOverlay::start(false, RunMode::Drive);
        let mut agent = AeroDiveAgent::new(cfg, abort, overlay, false);

        let mut sk = Skill {
            id: "timeout_test".into(),
            name: "超时技能".into(),
            trigger_goal: "测试 1 秒硬超时".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            hit_count: 0,
            steps: vec![
                SkillStep {
                    action: Action::Sleep { ms: 900 },
                    window_hint: None,
                    anchor_name: None,
                    anchor_control_type: None,
                    anchor_automation_id: None,
                    fallback_norm: None,
                },
                SkillStep {
                    action: Action::Sleep { ms: 900 },
                    window_hint: None,
                    anchor_name: None,
                    anchor_control_type: None,
                    anchor_automation_id: None,
                    fallback_norm: None,
                },
            ],
        };

        let started = Instant::now();
        let rep = agent
            .replay_skill_with_mode(&mut sk, RunMode::Drive, started)
            .await
            .expect("replay_skill should return Ok(RunReport)");

        assert!(!rep.success, "触发 1 秒硬超时后必须返回 success=false");
        assert_eq!(sk.hit_count, 0, "超时的 Skill 不能计入 hit_count");
        assert!(
            rep.summary.contains("硬熔断"),
            "超时摘要应明确说明触发硬熔断，实际: {}",
            rep.summary
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(1400),
            "1 秒硬超时应在 ~1.0s 精准切断，不能拖到 1.8s（实际耗时 {:?}）",
            started.elapsed()
        );
    }

    async fn drain_mock_http_request(sock: &mut tokio::net::TcpStream) {
        use tokio::io::AsyncReadExt;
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
    }

    #[tokio::test]
    async fn test_d03_and_d06_main_loop_refusal_stops_and_budget_caps_failover() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        // 1. D03 回归：无头 Approve 模式下，模型同批下发 [Hotkey(ctrl+s), Sleep(9), Done(example)]，
        // 第一个动作被拒后必须立刻中止整批动作并判定 success=false，绝不能执行 Sleep(9) 或 Done(example)！
        let listener_d03 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_d03 = listener_d03.local_addr().unwrap();
        let srv_d03 = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener_d03.accept().await {
                drain_mock_http_request(&mut sock).await;
                let decision = serde_json::json!({
                    "thought": "save then finish",
                    "status_label": "saving",
                    "actions": [
                        { "type": "hotkey", "keys": ["ctrl", "s"] },
                        { "type": "sleep", "ms": 9 },
                        { "type": "done", "summary": "example" }
                    ]
                });
                let chat_resp = serde_json::json!({
                    "choices": [{
                        "message": { "content": decision.to_string() }
                    }]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    chat_resp.len(),
                    chat_resp
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let mut cfg_d03 = AppConfig::default();
        cfg_d03.general.enable_tier0 = false;
        cfg_d03.general.enable_skills = false;
        cfg_d03.general.enable_trace = false;
        cfg_d03.general.cdp_port = 0;
        cfg_d03.general.max_steps = 3;
        cfg_d03.capture.ocr_mode = "off".into();
        cfg_d03.safety.blocked_windows.clear();
        cfg_d03.planner.provider = "custom".into();
        cfg_d03.planner.model = "mock-d03".into();
        cfg_d03.planner.base_url = format!("http://{addr_d03}/v1");
        cfg_d03.planner.api_key = "k".into();
        cfg_d03.planner.timeout_secs = 5;

        let mut agent_d03 = AeroDiveAgent::new(
            cfg_d03,
            AbortSignal::new(),
            NativeOverlay::start(false, RunMode::Approve),
            false,
        );
        let rep_d03 = agent_d03
            .run_goal_with_mode("测试 D03 拒绝后不继续执行", RunMode::Approve)
            .await
            .expect("run_goal should return Ok(RunReport)");
        assert!(!rep_d03.success, "动作被拒后主循环绝不能返回 success=true");
        let combined_outcomes: String = rep_d03
            .steps
            .iter()
            .map(|s| s.outcome.as_str())
            .collect::<Vec<_>>()
            .join(" || ");
        assert!(
            !combined_outcomes.contains("等待 9ms") && !combined_outcomes.contains("完成: example"),
            "被拒动作之后的 Sleep/Done 绝不能被执行，实际 outcomes: {combined_outcomes}"
        );
        srv_d03.abort();

        // 2. D06 回归：max_api_calls_per_run = 1 且主线失败时，主循环同样绝不能再派发备线！
        let listener_d06 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_d06 = listener_d06.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = Arc::clone(&calls);
        let srv_d06 = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener_d06.accept().await else {
                    break;
                };
                calls_srv.fetch_add(1, Ordering::SeqCst);
                drain_mock_http_request(&mut sock).await;
                let body = r#"{"error":{"message":"primary down"}}"#;
                let resp = format!(
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let mut cfg_d06 = AppConfig::default();
        cfg_d06.general.enable_tier0 = false;
        cfg_d06.general.enable_skills = false;
        cfg_d06.general.enable_trace = false;
        cfg_d06.general.cdp_port = 0;
        cfg_d06.general.max_api_calls_per_run = 1;
        cfg_d06.capture.ocr_mode = "off".into();
        cfg_d06.safety.blocked_windows.clear();
        cfg_d06.planner.provider = "custom".into();
        cfg_d06.planner.model = "mock-primary".into();
        cfg_d06.planner.base_url = format!("http://{addr_d06}/v1");
        cfg_d06.planner.api_key = "k".into();
        cfg_d06.planner.timeout_secs = 5;
        let mut fb = cfg_d06.planner.clone();
        fb.model = "mock-fallback".into();
        cfg_d06.planner_fallback = vec![fb];

        let mut agent_d06 = AeroDiveAgent::new(
            cfg_d06,
            AbortSignal::new(),
            NativeOverlay::start(false, RunMode::Drive),
            false,
        );
        let rep_d06 = agent_d06
            .run_goal_with_mode("测试 D06 单次预算", RunMode::Drive)
            .await
            .expect("budget circuit breaker should return Ok(RunReport)");
        assert!(!rep_d06.success);
        assert!(
            rep_d06.summary.contains("API 预算熔断"),
            "应触发 API 预算熔断报告，实际: {}",
            rep_d06.summary
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "预算为 1 时全流程总 HTTP 派发次数必须严格等于 1"
        );
        srv_d06.abort();
    }

    #[tokio::test]
    async fn test_d12_capture_completion_rechecks_abort_before_returning_snapshot() {
        let cfg = AppConfig::default();
        let abort = AbortSignal::new();
        let overlay = NativeOverlay::start(false, RunMode::Drive);
        let agent = AeroDiveAgent::new(cfg, abort.clone(), overlay, false);

        // 连续 20 次复现“抓屏即将返回 Ok(snapshot) 的同一瞬间触发急停”边界：必须 20/20 全部拦截为 Aborted！
        for round in 0..20 {
            let gen = abort.current_generation();
            abort.try_begin_for_generation(gen).unwrap();
            let abort_cap = abort.clone();
            let handle = tokio::task::spawn_blocking(move || {
                abort_cap.trigger();
                Ok(DesktopSnapshot {
                    backend: "mock".into(),
                    capture_ms: 1,
                    uia_ms: 0,
                    ocr_ms: 0,
                    uia_count: 0,
                    ocr_count: 0,
                    capture_rect: Rect::new(0, 0, 1920, 1080),
                    image_width: 1280,
                    image_height: 720,
                    jpeg_bytes: vec![],
                    frame_hash: 0,
                    dirty_rects: 0,
                    foreground_window: None,
                    elements: vec![],
                })
            });
            let res = agent.await_capture_handle(handle, gen, None, false).await;
            assert!(
                matches!(res, CaptureStepResult::Aborted),
                "第 {round} 轮抓屏完成与急停同时到达时必须判定为 Aborted，绝不能放行旧画面"
            );
        }
    }

    #[tokio::test]
    async fn test_d14_main_loop_preempts_stale_done_on_steering_at_all_three_timings() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        // 1) 普通抓屏完成瞬间注入纠偏 -> await_capture_handle 必须返回 Steered 绝不放行旧帧
        let steering_cap = SteeringQueue::new();
        let abort_cap = AbortSignal::new();
        let agent_cap = AeroDiveAgent::with_steering(
            AppConfig::default(),
            abort_cap.clone(),
            NativeOverlay::start(false, RunMode::Drive),
            steering_cap.clone(),
            false,
        );
        let gen = abort_cap.current_generation();
        let steer_clone = steering_cap.clone();
        let handle = tokio::task::spawn_blocking(move || {
            steer_clone.push("抓屏瞬间新纠偏");
            Ok(DesktopSnapshot {
                backend: "mock".into(),
                capture_ms: 1,
                uia_ms: 0,
                ocr_ms: 0,
                uia_count: 0,
                ocr_count: 0,
                capture_rect: Rect::new(0, 0, 1920, 1080),
                image_width: 1280,
                image_height: 720,
                jpeg_bytes: vec![],
                frame_hash: 0,
                dirty_rects: 0,
                foreground_window: None,
                elements: vec![],
            })
        });
        let cap_out = agent_cap.await_capture_handle(handle, gen, None, true).await;
        assert!(
            matches!(cap_out, CaptureStepResult::Steered),
            "普通抓屏期间/完成瞬间收到纠偏时必须返回 Steered 触发重抓与吸收"
        );

        // 2) 端到端主循环测试：覆盖“模型决策返回旧 Done 时机”以及“异步预抓期间”注入纠偏，
        //    验证主循环绝不接受旧 Done，而是丢弃旧决策并把新纠偏注入下轮 Prompt 后完成新目标！
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let steering = SteeringQueue::new();
        let steering_srv = steering.clone();
        let req_count = Arc::new(AtomicUsize::new(0));
        let req_count_srv = Arc::clone(&req_count);

        let srv = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let idx = req_count_srv.fetch_add(1, Ordering::SeqCst) + 1;
                // 读完整个 HTTP 请求体，检查 Prompt 是否包含最新纠偏指令
                let mut req_buf = Vec::with_capacity(8192);
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                while let Ok(n) = tokio::io::AsyncReadExt::read(&mut sock, &mut tmp).await {
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&req_buf[..pos]);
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
                        if req_buf.len() >= hend + content_len {
                            break;
                        }
                    }
                }
                let body_text = String::from_utf8_lossy(&req_buf);
                let decision = if idx == 1 {
                    // 模拟第 1 次规划即将返回旧 Done 的瞬间，用户注入实时纠偏！
                    steering_srv.push("STEER_EXPORT_PDF_ONLY");
                    serde_json::json!({
                        "thought": "old plan done",
                        "status_label": "old",
                        "actions": [{ "type": "done", "summary": "OLD_STALE_DONE" }]
                    })
                } else if body_text.contains("STEER_EXPORT_PDF_ONLY") {
                    serde_json::json!({
                        "thought": "adopted steering",
                        "status_label": "steered",
                        "actions": [{ "type": "done", "summary": "STEERED_PDF_DONE" }]
                    })
                } else {
                    serde_json::json!({
                        "thought": "missing steering",
                        "status_label": "bad",
                        "actions": [{ "type": "done", "summary": "MISSING_STEERING" }]
                    })
                };
                let chat_resp = serde_json::json!({
                    "choices": [{ "message": { "content": decision.to_string() } }]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    chat_resp.len(),
                    chat_resp
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let mut cfg = AppConfig::default();
        cfg.general.enable_tier0 = false;
        cfg.general.enable_skills = false;
        cfg.general.enable_trace = false;
        cfg.general.cdp_port = 0;
        cfg.general.max_steps = 4;
        cfg.capture.ocr_mode = "off".into();
        cfg.safety.blocked_windows.clear();
        cfg.planner.provider = "custom".into();
        cfg.planner.model = "mock-d14".into();
        cfg.planner.base_url = format!("http://{addr}/v1");
        cfg.planner.api_key = "k".into();
        cfg.planner.timeout_secs = 5;

        let mut agent = AeroDiveAgent::with_steering(
            cfg,
            AbortSignal::new(),
            NativeOverlay::start(false, RunMode::Drive),
            steering,
            false,
        );
        let rep = agent
            .run_goal_with_mode("测试 D14 主循环纠偏抢占", RunMode::Drive)
            .await
            .expect("run_goal should complete with steered plan");

        assert!(rep.success);
        assert_eq!(
            rep.summary, "STEERED_PDF_DONE",
            "模型返回旧 Done 瞬间收到纠偏时，绝不能接受 OLD_STALE_DONE，必须转向执行新纠偏！实际: {}",
            rep.summary
        );
        assert!(
            req_count.load(Ordering::SeqCst) >= 2,
            "丢弃旧 Done 后必须携带新纠偏重新请求大脑规划"
        );
        srv.abort();
    }
}
