use serde::{Deserialize, Serialize};

/// 物理屏幕像素矩形（基于虚拟桌面坐标系，支持多屏负坐标与 Per-Monitor V2 DPI）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn right(&self) -> i32 {
        self.x + self.width
    }

    pub fn bottom(&self) -> i32 {
        self.y + self.height
    }

    pub fn center(&self) -> (i32, i32) {
        (self.x + self.width / 2, self.y + self.height / 2)
    }

    pub fn area(&self) -> i64 {
        (self.width.max(0) as i64) * (self.height.max(0) as i64)
    }

    pub fn is_valid(&self) -> bool {
        self.width > 1 && self.height > 1
    }

    pub fn intersects(&self, other: &Rect) -> bool {
        self.width > 0
            && self.height > 0
            && other.width > 0
            && other.height > 0
            && self.x < other.right()
            && self.right() > other.x
            && self.y < other.bottom()
            && self.bottom() > other.y
    }
}

/// 虚拟桌面几何信息（覆盖单屏/多屏扩展桌面）
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ScreenGeometry {
    pub virtual_rect: Rect,
    pub primary_rect: Rect,
    pub dpi_x: u32,
    pub dpi_y: u32,
}

impl Default for ScreenGeometry {
    fn default() -> Self {
        Self {
            virtual_rect: Rect::new(0, 0, 1920, 1080),
            primary_rect: Rect::new(0, 0, 1920, 1080),
            dpi_x: 96,
            dpi_y: 96,
        }
    }
}

/// 运行安全模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RunMode {
    /// 全自动执行，仅高危操作强制审批
    Drive,
    /// 后台静默模式：优先通过 UIA COM Pattern 后台点按钮/填字，不移动物理鼠标、不抢焦点
    Background,
    /// 关键及写操作均需人工确认
    #[default]
    Approve,
    /// 只读指引模式：只在屏幕上画荧光高亮框和指引，不注入任何键鼠输入
    Guide,
}

impl std::fmt::Display for RunMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunMode::Drive => write!(f, "drive"),
            RunMode::Background => write!(f, "background"),
            RunMode::Approve => write!(f, "approve"),
            RunMode::Guide => write!(f, "guide"),
        }
    }
}

/// 通过 Windows UI Automation 提取的可交互 UI 元素
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiElement {
    /// Set-of-Mark 编号（从 1 开始，直接供大模型引用）
    pub id: u32,
    pub control_type: String,
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub automation_id: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub value: String,
    /// 屏幕物理像素坐标矩形
    pub rect: Rect,
    pub is_enabled: bool,
    pub is_offscreen: bool,
}

impl UiElement {
    /// 生成紧凑的 LLM 友好摘要，极大降低 Token 占用
    pub fn compact_line(&self) -> String {
        let mut s = format!(
            "[{}] {} \"{}\"",
            self.id,
            self.control_type,
            truncate_str(&self.name, 48)
        );
        if !self.value.is_empty() && self.value != self.name {
            s.push_str(&format!(" val=\"{}\"", truncate_str(&self.value, 32)));
        }
        if !self.automation_id.is_empty() {
            s.push_str(&format!(" aid={}", truncate_str(&self.automation_id, 24)));
        }
        let (cx, cy) = self.rect.center();
        s.push_str(&format!(" @({},{})", cx, cy));
        s
    }
}

pub fn truncate_str(s: &str, max_chars: usize) -> String {
    let cleaned = s.replace(['\r', '\n', '\t'], " ");
    let mut chars = cleaned.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}…", collected)
    } else {
        collected
    }
}

/// 顶层窗口摘要
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub title: String,
    pub class_name: String,
    pub pid: u32,
    pub rect: Rect,
    pub is_foreground: bool,
}

/// 跨线程实时运行模式共享句柄（用于指挥条中途切模式实时生效到正在运行的任务）
#[derive(Clone, Debug)]
pub struct SharedRunMode(std::sync::Arc<std::sync::atomic::AtomicU8>);

impl SharedRunMode {
    pub fn new(mode: RunMode) -> Self {
        Self(std::sync::Arc::new(std::sync::atomic::AtomicU8::new(
            Self::encode(mode),
        )))
    }

    pub fn get(&self) -> RunMode {
        match self.0.load(std::sync::atomic::Ordering::SeqCst) {
            0 => RunMode::Drive,
            1 => RunMode::Background,
            2 => RunMode::Approve,
            _ => RunMode::Guide,
        }
    }

    pub fn set(&self, mode: RunMode) {
        self.0
            .store(Self::encode(mode), std::sync::atomic::Ordering::SeqCst);
    }

    fn encode(mode: RunMode) -> u8 {
        match mode {
            RunMode::Drive => 0,
            RunMode::Background => 1,
            RunMode::Approve => 2,
            RunMode::Guide => 3,
        }
    }
}

/// 一帧桌面感知快照（抓屏 + UIA 树 + WinRT OCR 融合 + SoM 渲染图 + 帧哈希）
#[derive(Debug, Clone)]
pub struct DesktopSnapshot {
    pub backend: String,
    pub capture_ms: u64,
    pub uia_ms: u64,
    pub ocr_ms: u64,
    pub uia_count: usize,
    pub ocr_count: usize,
    /// 捕获区域的物理屏幕矩形（用于坐标映射）
    pub capture_rect: Rect,
    /// 缩放后发送给模型的图像宽高
    pub image_width: u32,
    pub image_height: u32,
    /// JPEG 字节流（可能已绘制 SoM 编号）
    pub jpeg_bytes: Vec<u8>,
    /// 轻量像素指纹哈希，用于判断画面是否变化（防死循环 & 增量跳过）
    pub frame_hash: u64,
    /// 脏区矩形数量（DXGI 增量捕获指标）
    pub dirty_rects: usize,
    pub foreground_window: Option<WindowInfo>,
    pub elements: Vec<UiElement>,
}

/// 模型规划返回的单个原子动作
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    /// 优先推荐：直接点击 UIA/SoM 编号元素（100% 精准无像素偏移）
    ClickElement {
        element_id: u32,
        #[serde(default = "default_mouse_button")]
        button: MouseButton,
        #[serde(default)]
        double: bool,
    },
    /// 兜底：使用归一化坐标 0..1000 点击（适配无 UIA 的自绘界面/Canvas/游戏）
    ClickNorm {
        x: f32,
        y: f32,
        #[serde(default = "default_mouse_button")]
        button: MouseButton,
        #[serde(default)]
        double: bool,
    },
    /// 直接用物理屏幕像素坐标点击
    ClickAbs {
        x: i32,
        y: i32,
        #[serde(default = "default_mouse_button")]
        button: MouseButton,
        #[serde(default)]
        double: bool,
    },
    /// 语义定位点击（若配置了 Grounding 小模型，交由 System 1 定位；否则尝试 UIA 模糊匹配）
    LocateAndClick {
        target: String,
        #[serde(default = "default_mouse_button")]
        button: MouseButton,
        #[serde(default)]
        double: bool,
    },
    /// 拖拽（归一化坐标 0..1000）
    DragNorm {
        from_x: f32,
        from_y: f32,
        to_x: f32,
        to_y: f32,
    },
    /// 输入 Unicode 文本（完美支持中英文，可选输入后回车）
    TypeText {
        text: String,
        #[serde(default)]
        press_enter: bool,
        #[serde(default)]
        clear_first: bool,
    },
    /// 直接向指定编号的 UIA 输入框写入文本（Background 模式下不移动鼠标、不抢焦点）
    SetElementText {
        element_id: u32,
        text: String,
        #[serde(default)]
        press_enter: bool,
    },
    /// 浏览器 CDP 降维直跳网页（0.2s 一步到位，无需点击地址栏）
    CdpNavigate { url: String },
    /// 浏览器 CDP 降维执行 JS（读取 DOM/表格/批量操作，受安全护栏约束）
    CdpEval { expression: String },
    /// 组合键 / 快捷键，例如 ["ctrl", "l"] 或 ["alt", "f4"] 或 ["enter"]
    Hotkey { keys: Vec<String> },
    /// 滚轮滚动（正数向上，负数向下；可选指定归一化坐标）
    Scroll {
        delta: i32,
        #[serde(default)]
        x: Option<f32>,
        #[serde(default)]
        y: Option<f32>,
    },
    /// 启动本地程序或打开 URL（降维快操作）
    Launch {
        target: String,
        #[serde(default)]
        args: Vec<String>,
    },
    /// 聚焦包含指定标题关键字的窗口
    FocusWindow { title_contains: String },
    /// 降维执行 PowerShell 命令（高风险默认受护栏保护）
    Shell { command: String },
    /// 读写剪贴板
    SetClipboard { text: String },
    /// 仅高亮标注指引，不操作键鼠
    Highlight {
        #[serde(default)]
        element_id: Option<u32>,
        #[serde(default)]
        x: Option<f32>,
        #[serde(default)]
        y: Option<f32>,
        label: String,
    },
    /// 短暂等待（毫秒）
    Sleep { ms: u64 },
    /// 宣布任务完成
    Done { summary: String },
    /// 向用户询问/需要人工介入
    AskUser { question: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

fn default_mouse_button() -> MouseButton {
    MouseButton::Left
}

/// 一轮大脑决策输出（支持宏动作批处理，减少网络往返）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentDecision {
    #[serde(default)]
    pub thought: String,
    #[serde(default)]
    pub actions: Vec<Action>,
    #[serde(default)]
    pub status_label: String,
}

/// 风险等级评估
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RiskLevel {
    Safe,
    Caution,
    High,
}

/// 运行轨迹单步记录（用于日志审计与 Skill 自动沉淀）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepRecord {
    pub step: usize,
    pub timestamp: String,
    pub thought: String,
    pub actions: Vec<Action>,
    pub window_title: String,
    pub latency_ms: u64,
    pub outcome: String,
    /// 记录该步执行时是否包含经真实 UIA/上下文判定为 High 的高风险不可逆动作（防 Skill 接管时丢失元素上下文导致降级）
    #[serde(default)]
    pub high_risk: bool,
}

/// 任务执行总结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunReport {
    pub goal: String,
    pub success: bool,
    pub aborted: bool,
    pub used_tier0: bool,
    pub used_skill: Option<String>,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub replay_html: Option<String>,
    pub total_ms: u64,
    pub steps: Vec<StepRecord>,
}
