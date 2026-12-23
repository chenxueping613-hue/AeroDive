# AeroDive v0.4.2 开发预览

[English README](README_EN.md) · [MIT](LICENSE)

## 五种界面语言

默认在启动时跟随 Windows 显示语言或 macOS 首选语言，未匹配时使用英语。支持简体中文（zh-CN）、繁體中文（zh-TW）、English（en）、日本語（ja）、한국어（ko）。支持地区和文字标签，例如 zh-HK、zh-Hant、ja-JP。

优先级从高到低为命令行 `--lang`、环境变量 `AERODIVE_LANG`、配置文件 `[general]` 下的 `language`。显式设置 `auto` 可恢复跟随系统。重启后生效。帮助页在读取配置文件前生成，可通过参数或环境变量指定语言。

```powershell
aerodive --lang en --help
aerodive --lang zh-TW doctor
aerodive --lang ja --mode guide app
aerodive --lang ko skills list
```

语音的 `[voice].language = "auto"` 跟随界面，原配置中显式指定的语言继续有效。屏幕识别语言由 `[capture].ocr_lang` 独立控制。系统组件、底层诊断、审批原始证据、历史记录及配置注释可能保留原文。模型输出语言取决于后端。指挥条接受“停止”、“急停”、“stop”、“止めて”和“중지”等独立急停口令。


AeroDive 是一个桌面 AI 助手，提供屏幕识别、后台控件操作、任务回放和 11 个 MCP 工具。采用 [MIT 许可证](LICENSE)。

Windows 继续使用原生 Rust 后端。macOS 14+ 使用共享的 Rust 核心和 Swift 原生辅助程序，支持 Apple Silicon 与 Intel 两个构建目标。Mac 尚待真实桌面权限和交互验收，暂不作为正式发布版。

- [macOS 构建、权限与验收](MACOS.md)
- Windows 沿用原有构建指令和配置。MCP 使用同一组 11 个工具。
- 每台机器使用独立的配置、Skill 和回放目录，避免复用其他系统的坐标、快捷键或命令。

## Windows 使用说明（沿用 v0.3）

**纯 Rust 编写的超低延迟 Windows 原生桌面 AI 智能体**（单文件约 5.0 MiB，零 Electron，全面禁止 Claude/Anthropic 协议，支持其他任意云端与本地模型）。

## v0.3 七大真实痛点实战护盾（对标社区高频故障）

1. **双显卡多屏随窗口切换抓屏（Multi-GPU / Multi-Monitor Follow-Window DXGI）**
   - 通过 `IDXGIFactory1::EnumAdapters1` 遍历全部核显与独显适配器的挂载显示器，按前景窗口坐标自动热切换对应 GPU 与 DXGI Output（异常回退至同区域 GDI 截取），彻底解决双显卡笔记本与主副屏异形 DPI 下的截错屏问题。
2. **UIPI 提权窗口事前拦截（Admin / UAC 窗口检测）**
   - 通过 `OpenProcessToken` + `TokenElevation` 在输入注入前对比当前进程与目标窗口的提权状态；若普通权限下试图操作管理员窗口（如任务管理器、注册表、安装程序），立即明确告警而非静默“假成功”。
3. **同屏全量隐私盾（Privacy Shield）+ 非前景区域自动遮黑 + 视觉提示词防注入**
   - 内置 `blocked_windows` 敏感窗口屏蔽清单（1Password / Bitwarden / KeePass / 银行 / 支付宝 / UAC / `.env` 等），扫描前景及同屏分屏并排的所有非最小化窗口（同时匹配标题与类名），统一覆盖 Agent 主循环、Skill 回放、Grounding、语音截图、MCP 与 CLI `inspect`（文本/JSON/`--save` 全拦截）；
   - 默认开启 `capture.mask_background_windows = true`：发给模型的 JPEG 自动将前景窗口之外的旁边窗口与任务栏区域遮黑（坐标系不变，需看多窗时可在配置关闭），即使旁边窗口标题未命中黑名单也不会外泄画面；
   - 系统提示词内置 `UNTRUSTED_DATA` 边界规则，将屏幕 OCR/UIA/DOM 文本严格视为不可信数据，防御网页或文档中嵌入的恶意视觉指令劫持。
4. **零剪贴板竞态精确文本输入 + 可选受保护剪贴板粘贴**
   - 默认优先走 UIA `ValuePattern` 或纯 `SendInput` Unicode 分块直输（支持中文/Emoji/自动转 `\n`→`VK_RETURN` 与 `\t`→`VK_TAB`），**完全不触碰系统共享剪贴板**，既消除并发复制误贴风险又保护用户的图片/文件/富文本剪贴板；针对极少数老旧软件可选开启 `safety.prefer_clipboard_paste = true`（内置三段 `GetClipboardSequenceNumber` 独占锁校验与无截断还原）。
5. **自定义规则注入 + 运行时长 / API 次数双熔断**
   - 支持在配置里通过 `custom_instructions` 或 `custom_instructions_file` 注入持久化个人偏好与禁区规则；
   - 默认开启单任务 `max_run_secs = 180` 秒与 `max_api_calls_per_run = 30` 次调用硬熔断，杜绝死循环烧爆 API 账单。
6. **自适应画面稳定等待（Settle Wait）+ 慢应用节流（Slow-App Throttling）**
   - 动作执行后在 `settle_wait_max_ms` 窗口内通过感知哈希等待界面动画/转场落定再规划下一步；
   - 针对微信 / 企业微信 / 钉钉 / 飞书等响应偏慢的桌面客户端内置 `slow_apps` 与 `slow_app_delay_ms` 节流，防止连点串位。
7. **一键环境自检诊断：`aerodive doctor`**
   - 一条命令全面体检多屏与 DPI、DXGI 抓屏耗时、进程权限与 UIPI 状态、WinRT OCR 已装语言包、WASAPI 麦克风、全局热键占用情况、禁 Claude/隐私策略以及云端 Key / 本地 Ollama / CDP 连通性。

## 核心底座能力（v0.2 持续强化）

1. **DXGI + UIA + Windows 原生 WinRT 中文 OCR 三合一融合感知**
   - **DXGI Desktop Duplication** 5～20 ms 级增量抓屏（含首帧黑屏防护、`Arc<RgbImage>` 零拷贝复用，异常无缝回退 GDI）；
   - **Windows UIA** BFS 剪枝控件树提取（兼容 `Document` 编辑区并自动过滤 Chromium `RootWebArea`）；
   - **WinRT `Windows.Media.Ocr` 离线中英 OCR 自动兜底**：零模型下载、零显存占用，仅裁剪前景窗口区域识别并过滤极小碎点/符号噪声（UIA 控件优先排前），专克**抖音、微信 PC 版、游戏、远程桌面等 0 UIA 自绘界面**；默认 `ocr_mode = "auto"` 在 UIA ≥ 8 时 0 ms 跳过，触发前景窗 OCR 时受窗口尺寸与文字密度影响通常在 0.25～1.5 s 之间。
2. **Background 严格后台不抢鼠标静默模式**
   - 除 `drive` / `approve` / `guide` 外，提供严格 **`background`** 模式：仅通过 Windows UIA COM `InvokePattern` / `ValuePattern` / `TogglePattern` / `SelectionItemPattern` + `PostMessageW` 或 CDP 后台执行（带目标控件身份校验）；**遇到不支持 UIA 后台的控件立即停住并明确报错，绝不偷偷退回移动物理鼠标或抢占焦点**。
3. **浏览器 CDP 降维执行引擎**
   - 支持 `aerodive launch-browser` 一键启动独立调试配置 Edge/Chrome，单 WebSocket 复用执行 `cdp_navigate`（0.2s 瞬跳）、`cdp_eval`（内置归一化 JS 风控）与整页 DOM 抽取，支持按 `target_id` / `url_contains` 精准选标签页。
4. **纯 Win32 原生悬浮指挥条 + 任务中途实时插嘴纠偏（Mid-flight Steering）**
   - 直接双击 `aerodive.exe`（或运行 `aerodive app`）即进入常驻桌面指挥官模式；
   - 按 `overlay.hotkey`（默认 **`Alt+Space`**）在屏幕顶部呼出原生悬浮输入框（内置 `[执行]` `[语音]` `[模式]` `[急停]` `[退出]` 按钮，打开指挥条时自动暂缓物理鼠标急停避免误触，点击 `[模式]` 可即时切换正在运行中任务的模式）；
   - **任务执行途中再呼出指挥条输入或说话**，指令会实时注入当前 Agent 下一轮决策。
5. **多模型 Failover 自动容灾 + 全面禁 Claude + 纯文本模型降级**
   - 支持 OpenAI、Google Gemini（含 **Gemini Live** 实时流）、阿里云百炼 Qwen、DeepSeek、智谱 GLM、Kimi、火山豆包/UI-TARS、硅基流动、OpenRouter、xAI Grok、Groq、Mistral、Ollama / LM Studio / vLLM / SGLang / llama.cpp 及任意自定义 OpenAI 兼容接口；
   - 支持多个 `[[planner_fallback]]` 备线（带单端点冷却退避，主线限流/401/超时秒切）；
   - 非视觉纯文本模型自动降级为 **UIA + WinRT OCR 融合清单操控**；
   - 彻底零 Claude/Anthropic 协议，并在所有配置/备线/CLI/语音入口强制拦截。
6. **电影级离线 HTML 轨迹回放 + 并发非阻塞 11 工具 MCP Server**
   - 每次任务自动落盘至 `runs/<时间戳>/` 并按需读盘生成单文件暗黑风 **`replay.html`** 时间轴回放页；
   - `aerodive mcp` 暴露 11 个标准 MCP 工具（支持并发零阻塞调用 `desktop_stop` / `desktop_steer`），内置 Shell/CDP 风险护栏、引用计数嵌套 `ArmGuard` 与 10ms 物理鼠标/双击 `Esc` 全局钩子急停。

---

## Windows 快速上手

先安装 Rust stable 和 rustup。首次使用建议选择 Guide 模式。配置云端模型后，屏幕内容可能发往所选服务。请先关闭敏感窗口，不要提交配置文件、截图、Skill 或任务回放。

```powershell
git clone --branch v0.4.2 https://github.com/chenxueping613-hue/AeroDive.git
cd AeroDive
rustup target add x86_64-pc-windows-gnullvm x86_64-pc-windows-gnu
cargo build --release --locked
$exe = ".\target\x86_64-pc-windows-gnullvm\release\aerodive.exe"

# 1. 一键环境自检（检查多屏/DXGI/UIPI/WinRT OCR/麦克风/热键/模型连通性）
& $exe doctor

# 2. 生成配置文件并体检当前屏幕（自动测试 DXGI + UIA + WinRT 中文 OCR + SoM 编号）
& $exe init
& $exe inspect --save preview.jpg

# 3. 启动常驻桌面指挥官模式（也可以直接双击 aerodive.exe！）
#    按 Alt+Space 呼出顶部输入条，支持中途随时插嘴纠偏
& $exe --mode guide app

# 4. 开启浏览器 CDP 降维引擎（可选，启动后在 aerodive.toml 设置 cdp_port = 9222）
& $exe launch-browser --port 9222

# 5. 命令行直跑（支持 drive / background / approve / guide 四模式）
$env:DASHSCOPE_API_KEY="sk-..."
& $exe --provider qwen --model qwen-vl-max --mode approve run "打开记事本"
```

### MCP Server 挂载配置
```json
{
  "mcpServers": {
    "aerodive": {
      "command": "C:\\path\\to\\AeroDive\\target\\x86_64-pc-windows-gnullvm\\release\\aerodive.exe",
      "args": ["mcp", "--no-overlay"]
    }
  }
}
```

## RC 安全与兼容性说明

- 模型主线、备线、定位模型和语音识别的远程地址必须使用 HTTPS，包括局域网设备。仅本机回环地址（localhost、127.0.0.0/8、[::1]）允许 HTTP。
- 默认会在 runs/ 保存任务目标和截图。处理敏感信息前，请在 [general] 下设置 enable_trace = false 并重启。既有记录仍会保留。

- MCP 配置为 `guide` 时不能用单次调用切换到可写模式。直接调用 Shell、CDP 导航和自由 JS 均会被拒绝，浏览器列表和固定 DOM 摘要仍可用。
- 无头 CDP eval 自动授权限于固定只读属性与简单数字运算，仍受审批模式约束。其他表达式需在交互模式由用户确认。后台标签页先按标题和 URL 过滤，规划器只收到保留标签的标题与来源。CDP 操作复用已检查的本机调试目标。
- `allow_shell = false` 同时约束 Tier-0 与普通启动动作中的已知解释器、脚本和快捷方式。远程共享路径与受限协议始终拒绝。本地任意程序的行为仍取决于程序本身，启动过滤不提供操作系统级沙箱。
- 模型密钥按提供商与内置 HTTPS 来源匹配。仅官方 OpenAI 端点可继承 `OPENAI_API_KEY` 或 `AERODIVE_API_KEY`。本地回环模型可按提供商使用 `LOCAL_LLM_API_KEY`。自定义代理请在对应模型配置段显式提供 `api_key`。自定义语音服务使用 `voice.api_key` 或 `AERODIVE_VOICE_API_KEY`，不会自动继承 OpenAI 密钥。
- 建议保持 `prefer_clipboard_paste = false`。显式开启后长文本通过系统剪贴板粘贴，最后检查和应用读取之间发生并发复制仍可能导致误贴。
