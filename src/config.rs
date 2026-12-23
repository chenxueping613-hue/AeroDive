use crate::types::RunMode;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

fn loopback(url: &reqwest::Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    host == "localhost"
        || host.trim_matches(['[', ']']).parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

// Never echo the URL here. Custom endpoints may contain credentials or query tokens.
pub(crate) fn checked_endpoint(raw: &str, field: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(raw)
        .map_err(|_| anyhow::anyhow!("{field}: invalid endpoint URL"))?;
    anyhow::ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback(&url)),
        "{field}: HTTPS required for remote endpoints. HTTP is limited to loopback."
    );
    Ok(url)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub general: GeneralConfig,
    #[serde(default)]
    pub capture: CaptureConfig,
    #[serde(default)]
    pub safety: SafetyConfig,
    #[serde(default)]
    pub planner: ModelEndpointConfig,
    /// 可选多个备用大脑模型（主线 429 限流/超时自动无缝切换 Failover，同样严禁 Claude）
    #[serde(default)]
    pub planner_fallback: Vec<ModelEndpointConfig>,
    #[serde(default)]
    pub grounding: GroundingConfig,
    #[serde(default)]
    pub voice: VoiceConfig,
    #[serde(default)]
    pub overlay: OverlayConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneralConfig {
    #[serde(default = "auto_language")]
    pub language: String,
    #[serde(default)]
    pub mode: RunMode,
    #[serde(default = "default_max_steps")]
    pub max_steps: usize,
    #[serde(default = "default_true")]
    pub enable_tier0: bool,
    #[serde(default = "default_true")]
    pub enable_skills: bool,
    #[serde(default = "default_skills_dir")]
    pub skills_dir: PathBuf,
    #[serde(default = "default_max_batch")]
    pub max_batch_actions: usize,
    #[serde(default = "default_true")]
    pub async_prefetch: bool,
    /// 是否允许执行 PowerShell 命令（默认关闭更安全；确有需要请显式改为 true）
    #[serde(default)]
    pub allow_shell: bool,
    #[serde(default = "default_cdp_port")]
    pub cdp_port: u16,
    #[serde(default = "default_true")]
    pub enable_trace: bool,
    #[serde(default = "default_runs_dir")]
    pub runs_dir: PathBuf,
    /// 自定义持久用户规则（如："操作微信前必须先问我；修改表格不覆盖公式"）
    #[serde(default)]
    pub custom_instructions: String,
    /// 可选外部自定义规则文件路径（如 "rules.txt"），启动时自动合并注入大脑
    #[serde(default)]
    pub custom_instructions_file: Option<PathBuf>,
    /// 单次任务最长运行秒数硬熔断（防止卡死或意外烧额度，0 表示不限）
    #[serde(default = "default_max_run_secs")]
    pub max_run_secs: u64,
    /// 单次任务最大大模型 API 调用次数硬熔断（防止异常刷接口，0 表示不限）
    #[serde(default = "default_max_api_calls")]
    pub max_api_calls_per_run: usize,
}

fn auto_language() -> String { "auto".into() }

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            language: auto_language(),
            mode: RunMode::Approve,
            max_steps: default_max_steps(),
            enable_tier0: true,
            enable_skills: true,
            skills_dir: default_skills_dir(),
            max_batch_actions: default_max_batch(),
            async_prefetch: true,
            allow_shell: false,
            cdp_port: default_cdp_port(),
            enable_trace: true,
            runs_dir: default_runs_dir(),
            custom_instructions: String::new(),
            custom_instructions_file: None,
            max_run_secs: default_max_run_secs(),
            max_api_calls_per_run: default_max_api_calls(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureConfig {
    #[serde(default = "default_true")]
    pub prefer_dxgi: bool,
    #[serde(default = "default_max_image_width")]
    pub max_image_width: u32,
    #[serde(default = "default_jpeg_quality")]
    pub jpeg_quality: u8,
    #[serde(default = "default_true")]
    pub draw_som: bool,
    #[serde(default = "default_max_uia")]
    pub max_uia_elements: usize,
    /// WinRT 原生离线 OCR 策略: "auto" (UIA 少于阈值自动补齐) | "always" (UIA+OCR 始终融合) | "off"
    #[serde(default = "default_ocr_mode")]
    pub ocr_mode: String,
    /// ocr_mode = "auto" 时，UIA 元素数低于此阈值即自动启动 WinRT 中文 OCR 兜底
    #[serde(default = "default_ocr_threshold")]
    pub ocr_fallback_threshold: usize,
    /// OCR 语言标签（"auto" 自动采用系统用户语言，如 zh-Hans-CN / en-US）
    #[serde(default = "default_ocr_lang")]
    pub ocr_lang: String,
    /// 发给模型的压缩 JPEG 是否遮蔽前景窗口之外的旁边窗口与任务栏（默认 true 防侧漏；坐标系保持整屏不变，桌面/任务栏本身为前景时自动放行）
    #[serde(default = "default_true")]
    pub mask_background_windows: bool,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            prefer_dxgi: true,
            max_image_width: default_max_image_width(),
            jpeg_quality: default_jpeg_quality(),
            draw_som: true,
            max_uia_elements: default_max_uia(),
            ocr_mode: default_ocr_mode(),
            ocr_fallback_threshold: default_ocr_threshold(),
            ocr_lang: default_ocr_lang(),
            mask_background_windows: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafetyConfig {
    #[serde(default = "default_mouse_abort")]
    pub mouse_abort_threshold_px: i32,
    #[serde(default = "default_true")]
    pub double_esc_abort: bool,
    #[serde(default = "default_loop_limit")]
    pub loop_guard_limit: usize,
    #[serde(default = "default_mouse_move_ms")]
    pub mouse_move_ms: u64,
    /// 隐私盾敏感窗口黑名单：前景或同屏分屏可见窗口（标题/类名）命中关键字时禁止上传截屏至云端模型
    #[serde(default = "default_blocked_windows")]
    pub blocked_windows: Vec<String>,
    /// 是否对全本地模型（ollama/lmstudio/vllm）同样开启隐私盾（默认 false，仅拦云端）
    #[serde(default)]
    pub privacy_shield_local_too: bool,
    /// 触发页面跳转/启动程序后智能等待界面稳定的最大毫秒数（防抓白屏/加载中重复误点）
    #[serde(default = "default_settle_wait_ms")]
    pub settle_wait_max_ms: u64,
    /// 是否允许长文本（>24字）走共享剪贴板 Ctrl+V 粘贴（默认 false：全量走纯 SendInput Unicode 分块直输，零剪贴板并发竞态且不碰用户剪贴板；仅极少数拒收 Unicode 输入的老旧软件需开启）
    #[serde(default)]
    pub prefer_clipboard_paste: bool,
    /// 启用 prefer_clipboard_paste 时，等待目标应用吸收 Ctrl+V 再还原原剪贴板的毫秒数（默认 240ms）
    #[serde(default = "default_clipboard_restore_delay_ms")]
    pub clipboard_restore_delay_ms: u64,
    /// 高风控聊天/办公软件节流名单（放缓连贯点击节奏，防微信等触发异常登出）
    #[serde(default = "default_slow_apps")]
    pub slow_apps: Vec<String>,
    /// 命中 slow_apps 时的每步动作温和间隔（毫秒）
    #[serde(default = "default_slow_app_delay_ms")]
    pub slow_app_delay_ms: u64,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            mouse_abort_threshold_px: default_mouse_abort(),
            double_esc_abort: true,
            loop_guard_limit: default_loop_limit(),
            mouse_move_ms: default_mouse_move_ms(),
            blocked_windows: default_blocked_windows(),
            privacy_shield_local_too: false,
            settle_wait_max_ms: default_settle_wait_ms(),
            prefer_clipboard_paste: false,
            clipboard_restore_delay_ms: default_clipboard_restore_delay_ms(),
            slow_apps: default_slow_apps(),
            slow_app_delay_ms: default_slow_app_delay_ms(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelEndpointConfig {
    #[serde(default = "default_provider")]
    pub provider: String,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_temperature")]
    pub temperature: f32,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

impl Default for ModelEndpointConfig {
    fn default() -> Self {
        Self {
            provider: default_provider(),
            model: default_model(),
            base_url: String::new(),
            api_key: String::new(),
            temperature: default_temperature(),
            max_tokens: default_max_tokens(),
            timeout_secs: default_timeout_secs(),
        }
    }
}

/// 只在协议、主机、端口均匹配内置 HTTPS 端点时继承厂商环境密钥。
pub(crate) fn matches_official_origin(endpoint: &str, official: &str) -> bool {
    let (Ok(url), Ok(expected)) = (reqwest::Url::parse(endpoint), reqwest::Url::parse(official))
    else {
        return false;
    };
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.origin() == expected.origin()
}

pub(crate) fn configured_key(explicit: &str, envs: &[&str]) -> Option<String> {
    if !explicit.trim().is_empty() {
        return Some(explicit.trim().to_owned());
    }
    envs.iter().find_map(|name| {
        let key = std::env::var(name).ok()?;
        let key = key.trim();
        (!key.is_empty()).then(|| key.to_owned())
    })
}

impl ModelEndpointConfig {
    pub fn resolved_api_key(&self) -> Option<String> {
        configured_key(&self.api_key, self.key_envs())
    }

    fn key_envs(&self) -> &'static [&'static str] {
        let provider = self.provider.to_lowercase();
        if matches!(
            provider.as_str(),
            "ollama" | "lmstudio" | "vllm" | "sglang" | "llamacpp"
        ) {
            return if self.is_local_endpoint() {
                &["LOCAL_LLM_API_KEY"]
            } else {
                &[]
            };
        }
        if !matches_official_origin(&self.resolved_base_url(), self.default_base_url()) {
            return &[];
        }
        match provider.as_str() {
            "openai" => &["OPENAI_API_KEY", "AERODIVE_API_KEY"],
            "openrouter" => &["OPENROUTER_API_KEY"],
            "deepseek" => &["DEEPSEEK_API_KEY"],
            "gemini" | "google" => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
            "qwen" | "dashscope" | "aliyun" => &["DASHSCOPE_API_KEY", "QWEN_API_KEY"],
            "zhipu" | "glm" => &["ZHIPU_API_KEY", "GLM_API_KEY"],
            "kimi" | "moonshot" => &["MOONSHOT_API_KEY", "KIMI_API_KEY"],
            "doubao" | "volcengine" | "ark" => &["ARK_API_KEY", "VOLCENGINE_API_KEY"],
            "siliconflow" => &["SILICONFLOW_API_KEY"],
            "xai" | "grok" => &["XAI_API_KEY"],
            "groq" => &["GROQ_API_KEY"],
            "mistral" => &["MISTRAL_API_KEY"],
            _ => &[],
        }
    }

    /// 通过 URL 严格解析判断端点是否属于本机回环服务（防止 localhost.evil.com 伪装或远端 Ollama 误判）
    pub fn is_local_endpoint(&self) -> bool {
        let raw = self.resolved_base_url();
        let Ok(url) = reqwest::Url::parse(&raw) else {
            return false;
        };
        loopback(&url)
    }

    pub fn resolved_base_url(&self) -> String {
        if !self.base_url.trim().is_empty() {
            return self.base_url.trim().trim_end_matches('/').to_string();
        }
        self.default_base_url().to_owned()
    }

    fn default_base_url(&self) -> &'static str {
        match self.provider.to_lowercase().as_str() {
            "openai" => "https://api.openai.com/v1",
            "openrouter" => "https://openrouter.ai/api/v1",
            "deepseek" => "https://api.deepseek.com/v1",
            "gemini" | "google" => "https://generativelanguage.googleapis.com/v1beta",
            "qwen" | "dashscope" | "aliyun" => "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "zhipu" | "glm" => "https://open.bigmodel.cn/api/paas/v4",
            "kimi" | "moonshot" => "https://api.moonshot.cn/v1",
            "doubao" | "volcengine" | "ark" => "https://ark.cn-beijing.volces.com/api/v3",
            "siliconflow" => "https://api.siliconflow.cn/v1",
            "xai" | "grok" => "https://api.x.ai/v1",
            "groq" => "https://api.groq.com/openai/v1",
            "mistral" => "https://api.mistral.ai/v1",
            "ollama" => "http://127.0.0.1:11434",
            "lmstudio" => "http://127.0.0.1:1234/v1",
            "vllm" => "http://127.0.0.1:8000/v1",
            "sglang" => "http://127.0.0.1:30000/v1",
            "llamacpp" => "http://127.0.0.1:8080/v1",
            _ => "https://api.openai.com/v1",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroundingConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_ollama")]
    pub provider: String,
    #[serde(default = "default_grounding_model")]
    pub model: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_grounding_timeout")]
    pub timeout_secs: u64,
}

impl Default for GroundingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: default_ollama(),
            model: default_grounding_model(),
            base_url: "http://127.0.0.1:11434".to_string(),
            api_key: String::new(),
            timeout_secs: default_grounding_timeout(),
        }
    }
}

impl GroundingConfig {
    pub fn as_endpoint(&self) -> ModelEndpointConfig {
        ModelEndpointConfig {
            provider: self.provider.clone(),
            model: self.model.clone(),
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            temperature: 0.0,
            max_tokens: 256,
            timeout_secs: self.timeout_secs,
        }
    }

    pub fn is_local_endpoint(&self) -> bool {
        self.as_endpoint().is_local_endpoint()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceConfig {
    #[serde(default = "default_voice_mode")]
    pub mode: String,
    #[serde(default = "default_voice_endpoint")]
    pub endpoint: String,
    #[serde(default = "default_voice_model")]
    pub model: String,
    #[serde(default = "default_voice_lang")]
    pub language: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_vad_rms")]
    pub vad_rms_threshold: f32,
    #[serde(default = "default_vad_silence")]
    pub vad_silence_ms: u64,
    #[serde(default = "default_vad_min_speech")]
    pub vad_min_speech_ms: u64,
    #[serde(default = "default_live_model")]
    pub live_model: String,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            mode: default_voice_mode(),
            endpoint: default_voice_endpoint(),
            model: default_voice_model(),
            language: default_voice_lang(),
            api_key: String::new(),
            vad_rms_threshold: default_vad_rms(),
            vad_silence_ms: default_vad_silence(),
            vad_min_speech_ms: default_vad_min_speech(),
            live_model: default_live_model(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_highlight_ms")]
    pub highlight_duration_ms: u64,
    #[serde(default = "default_hotkey")]
    pub hotkey: String,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            highlight_duration_ms: default_highlight_ms(),
            hotkey: default_hotkey(),
        }
    }
}

impl AppConfig {
    pub fn load_or_default(path: Option<&Path>) -> Result<Self> {
        let candidate = match path {
            Some(p) => Some(p.to_path_buf()),
            None => {
                let local = PathBuf::from("aerodive.toml");
                if local.exists() {
                    Some(local)
                } else {
                    None
                }
            }
        };

        let mut cfg = if let Some(p) = candidate {
            let raw = std::fs::read_to_string(&p)
                .with_context(|| format!("读取配置文件失败: {}", p.display()))?;
            toml::from_str::<AppConfig>(&raw)
                .with_context(|| format!("解析 TOML 配置失败: {}", p.display()))?
        } else {
            AppConfig::default()
        };

        // 支持环境变量快捷覆写 provider / model / base_url
        if let Ok(p) = std::env::var("AERODIVE_PROVIDER") {
            if !p.trim().is_empty() {
                cfg.planner.provider = p.trim().to_string();
            }
        }
        if let Ok(m) = std::env::var("AERODIVE_MODEL") {
            if !m.trim().is_empty() {
                cfg.planner.model = m.trim().to_string();
            }
        }
        if let Ok(u) = std::env::var("AERODIVE_BASE_URL") {
            if !u.trim().is_empty() {
                cfg.planner.base_url = u.trim().to_string();
            }
        }
        cfg.validate_policy()?;
        Ok(cfg)
    }

    /// 全局合规/模型策略校验：在任何入口启动前全面拦截 Claude / Anthropic（包含全部 Failover 备线）
    pub fn validate_policy(&self) -> Result<()> {
        crate::providers::assert_not_claude_or_anthropic(
            &self.planner.provider,
            &self.planner.model,
            &self.planner.base_url,
        )?;
        for fb in &self.planner_fallback {
            crate::providers::assert_not_claude_or_anthropic(
                &fb.provider,
                &fb.model,
                &fb.base_url,
            )?;
        }
        if self.grounding.enabled {
            crate::providers::assert_not_claude_or_anthropic(
                &self.grounding.provider,
                &self.grounding.model,
                &self.grounding.base_url,
            )?;
        }
        crate::providers::assert_not_claude_or_anthropic(
            &self.voice.mode,
            &format!("{} {}", self.voice.model, self.voice.live_model),
            &self.voice.endpoint,
        )?;
        checked_endpoint(&self.planner.resolved_base_url(), "planner.base_url")?;
        for fb in &self.planner_fallback {
            checked_endpoint(&fb.resolved_base_url(), "planner_fallback.base_url")?;
        }
        if self.grounding.enabled {
            checked_endpoint(&self.grounding.as_endpoint().resolved_base_url(), "grounding.base_url")?;
        }
        if !self.voice.endpoint.trim().is_empty()
            && matches!(self.voice.mode.trim().to_ascii_lowercase().as_str(),
                "local_http" | "whisper" | "openai_whisper")
        {
            checked_endpoint(self.voice.endpoint.trim(), "voice.endpoint")?;
        }
        Ok(())
    }

    pub fn write_default_template(path: &Path) -> Result<()> {
        let content = include_str!("../aerodive.example.toml");
        std::fs::write(path, content)
            .with_context(|| format!("写入配置模板失败: {}", path.display()))?;
        Ok(())
    }

    /// 校验可选外部自定义规则文件是否可读（供 `aerodive doctor` 显式告警缺失路径）
    pub fn check_custom_instructions_file(
        &self,
    ) -> Option<std::result::Result<(PathBuf, usize), (PathBuf, String)>> {
        let p = self.general.custom_instructions_file.as_ref()?;
        match std::fs::read_to_string(p) {
            Ok(raw) => Some(Ok((p.clone(), raw.trim().chars().count()))),
            Err(err) => Some(Err((p.clone(), err.to_string()))),
        }
    }

    /// 合并内联 custom_instructions 与可选外部规则文件内容（文件缺失或无权限时打印 warning，不再静默吞错）
    pub fn resolved_custom_instructions(&self) -> String {
        let mut parts = Vec::new();
        if !self.general.custom_instructions.trim().is_empty() {
            parts.push(self.general.custom_instructions.trim().to_string());
        }
        if let Some(ref p) = self.general.custom_instructions_file {
            match std::fs::read_to_string(p) {
                Ok(raw) => {
                    if !raw.trim().is_empty() {
                        parts.push(raw.trim().to_string());
                    }
                }
                Err(err) => {
                    tracing::warn!("自定义规则文件读取失败 ({}): {err}", p.display());
                }
            }
        }
        parts.join("\n")
    }

    /// 判断当前所有启用的视觉/规划模型（主大脑 + 备线 + 已启用的 Grounding 小模型）是否全部为纯本地回环服务
    pub fn all_planners_local(&self) -> bool {
        let grounding_ok = !self.grounding.enabled || self.grounding.is_local_endpoint();
        self.planner.is_local_endpoint()
            && self
                .planner_fallback
                .iter()
                .all(|ep| ep.is_local_endpoint())
            && grounding_ok
    }
}

fn default_true() -> bool {
    true
}
fn default_max_steps() -> usize {
    25
}
fn default_skills_dir() -> PathBuf {
    PathBuf::from("skills")
}
fn default_max_batch() -> usize {
    6
}
fn default_cdp_port() -> u16 {
    0
}
fn default_runs_dir() -> PathBuf {
    PathBuf::from("runs")
}
fn default_ocr_mode() -> String {
    "auto".to_string()
}
fn default_ocr_threshold() -> usize {
    8
}
fn default_ocr_lang() -> String {
    "auto".to_string()
}
fn default_max_run_secs() -> u64 {
    180
}
fn default_max_api_calls() -> usize {
    30
}
fn default_blocked_windows() -> Vec<String> {
    [
        "1password",
        "bitwarden",
        "keepass",
        "lastpass",
        "dashlane",
        "用户帐户控制",
        "windows 安全",
        "网银",
        "支付宝",
        "alipay",
        "wechat pay",
        ".env",
        "id_rsa",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}
fn default_settle_wait_ms() -> u64 {
    650
}
fn default_clipboard_restore_delay_ms() -> u64 {
    240
}
fn default_slow_apps() -> Vec<String> {
    ["微信", "wechat", "企业微信", "钉钉", "飞书"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}
fn default_slow_app_delay_ms() -> u64 {
    380
}
fn default_max_image_width() -> u32 {
    1280
}
fn default_jpeg_quality() -> u8 {
    75
}
fn default_max_uia() -> usize {
    100
}
fn default_mouse_abort() -> i32 {
    42
}
fn default_loop_limit() -> usize {
    3
}
fn default_mouse_move_ms() -> u64 {
    55
}
fn default_provider() -> String {
    "openai".to_string()
}
fn default_model() -> String {
    "gpt-4o".to_string()
}
fn default_temperature() -> f32 {
    0.1
}
fn default_max_tokens() -> u32 {
    1500
}
fn default_timeout_secs() -> u64 {
    45
}
fn default_ollama() -> String {
    "ollama".to_string()
}
fn default_grounding_model() -> String {
    "qwen2.5vl:7b".to_string()
}
fn default_grounding_timeout() -> u64 {
    20
}
fn default_voice_mode() -> String {
    "local_http".to_string()
}
fn default_voice_endpoint() -> String {
    "http://127.0.0.1:8080/v1/audio/transcriptions".to_string()
}
fn default_voice_model() -> String {
    "whisper-1".to_string()
}
fn default_voice_lang() -> String {
    auto_language()
}
fn default_vad_rms() -> f32 {
    0.018
}
fn default_vad_silence() -> u64 {
    900
}
fn default_vad_min_speech() -> u64 {
    350
}
fn default_live_model() -> String {
    "gemini-2.5-flash-native-audio-preview-09-2025".to_string()
}
fn default_highlight_ms() -> u64 {
    1800
}
fn default_hotkey() -> String {
    "Alt+Space".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_policy_for_all_routes() {
        for url in ["http://localhost:8080", "http://127.0.0.2", "http://[::1]", "https://asr.invalid"] {
            checked_endpoint(url, "test").unwrap();
        }
        for url in ["http://localhost.invalid", "http://localhost@remote.invalid", "http://192.168.1.2",
                    "http://[::]", "http://[fd00::1]", "ftp://localhost", "bad"] {
            assert!(checked_endpoint(url, "test").is_err());
        }
        let mut cfg = AppConfig::default();
        cfg.validate_policy().unwrap();
        cfg.planner.base_url = "http://remote.invalid".into();
        assert!(cfg.validate_policy().is_err());
        cfg.planner_fallback.push(cfg.planner.clone());
        cfg.planner.base_url.clear();
        assert!(cfg.validate_policy().is_err());
        cfg.planner_fallback.clear();
        cfg.grounding.enabled = true;
        cfg.grounding.base_url = "http://remote.invalid".into();
        assert!(cfg.validate_policy().is_err());
        cfg.grounding.enabled = false;
        cfg.voice.endpoint = "http://remote.invalid".into();
        for mode in ["local_http", "whisper", "openai_whisper"] {
            cfg.voice.mode = mode.into();
            assert!(cfg.validate_policy().is_err());
        }
    }

    #[tokio::test]
    async fn direct_model_calls_enforce_https() {
        use crate::providers::{gemini, ollama, openai};
        let ep = ModelEndpointConfig {
            base_url: "http://remote.invalid".into(),
            api_key: "dummy".into(),
            ..Default::default()
        };
        for result in [
            openai::chat_vision(&ep, "", "", &[]).await,
            ollama::chat_vision(&ep, "", "", &[]).await,
            gemini::generate_vision(&ep, "", "", &[]).await,
        ] {
            assert!(result.unwrap_err().to_string().contains("HTTPS required"));
        }
    }


    #[test]
    fn model_environment_keys_are_bound_to_the_provider_and_its_origin() {
        let mut ep = ModelEndpointConfig::default();
        assert_eq!(ep.key_envs(), &["OPENAI_API_KEY", "AERODIVE_API_KEY"]);
        ep.base_url = "https://API.OPENAI.COM:443/v1/".into();
        assert_eq!(ep.key_envs(), &["OPENAI_API_KEY", "AERODIVE_API_KEY"]);
        for url in [
            "http://api.openai.com/v1",
            "https://api.openai.com:8443/v1",
            "https://api.openai.com.other.invalid/v1",
            "https://api.openai.com@other.invalid/v1",
            "https://user@api.openai.com/v1",
            "http://127.0.0.1:8080/v1",
            "invalid",
        ] {
            ep.base_url = url.into();
            assert_eq!(ep.resolved_api_key(), None, "{url}");
            assert!(ep.key_envs().is_empty(), "{url}");
        }
        ep.base_url.clear();
        for (provider, expected) in [
            ("deepseek", "DEEPSEEK_API_KEY"),
            ("openrouter", "OPENROUTER_API_KEY"),
            ("lmstudio", "LOCAL_LLM_API_KEY"),
            ("vllm", "LOCAL_LLM_API_KEY"),
        ] {
            ep.provider = provider.into();
            assert_eq!(ep.key_envs(), &[expected]);
            ep.base_url = "https://proxy.invalid/v1".into();
            assert!(ep.key_envs().is_empty());
            ep.base_url.clear();
        }
        ep.provider = "custom".into();
        assert!(ep.key_envs().is_empty());
        ep.base_url = "https://gateway.invalid/v1".into();
        ep.api_key = " fixture ".into();
        assert_eq!(ep.resolved_api_key().as_deref(), Some("fixture"));
    }

    #[test]
    fn test_is_local_endpoint_strict_host_parsing() {
        let mut ep = ModelEndpointConfig {
            provider: "ollama".into(),
            ..Default::default()
        };
        assert!(ep.is_local_endpoint());

        ep.base_url = "https://remote-ollama.example.com".into();
        assert!(!ep.is_local_endpoint());

        ep.provider = "custom".into();
        ep.base_url = "http://localhost.evil.com/v1".into();
        assert!(!ep.is_local_endpoint());

        ep.base_url = "http://[::1]:8000/v1".into();
        assert!(ep.is_local_endpoint());

        ep.base_url = "http://127.0.0.1:1234/v1".into();
        assert!(ep.is_local_endpoint());
    }

    #[test]
    fn test_missing_custom_instructions_file_reported() {
        let mut cfg = AppConfig::default();
        cfg.general.custom_instructions_file = Some(PathBuf::from("nonexistent_aerodive_rules_999.md"));
        assert!(matches!(cfg.check_custom_instructions_file(), Some(Err(_))));
        // 默认关闭 allow_shell 与 prefer_clipboard_paste，且云端 grounding 会导致 all_planners_local() 返回 false
        assert!(!cfg.general.allow_shell);
        assert!(!cfg.safety.prefer_clipboard_paste);
        cfg.planner.provider = "ollama".into();
        cfg.planner.base_url.clear();
        assert!(cfg.all_planners_local());
        cfg.grounding.enabled = true;
        cfg.grounding.provider = "openai".into();
        cfg.grounding.base_url = "https://api.openai.com/v1".into();
        assert!(!cfg.all_planners_local());
    }
}
