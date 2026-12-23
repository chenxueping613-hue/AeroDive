# AeroDive 0.4.2 macOS 开发预览

目标为 macOS 14 或更高版本。当前在 Windows 上已对 arm64 与 x86_64 的 Rust 代码做交叉类型检查。构建与无桌面检查由 GitHub Actions 验证。真实用户授权和桌面交互仍需 Mac 实机验收。

## 本机构建

在 Mac 上准备 Xcode 命令行工具、Rust stable（rustup）和 Python 3，进入源码根目录。

```bash
bash scripts/build-macos.sh
# 同时构建 Intel 与 Apple Silicon 时改用
bash scripts/build-macos.sh --universal
```

脚本显式指定 Apple 目标，覆盖仓库为 Windows 保留的 Cargo 默认目标。它会跑 Rust 测试、编译 Swift、生成 dist/AeroDive.app、本机临时签名、检查签名、执行无桌面权限的自检及 MCP 握手，再打包 dist/AeroDive-macOS.zip。跨架构包使用 lipo 合并两个可执行文件。仅供本地验证，未用 Developer ID 签名或公证。请保留整个应用包，Rust 主程序需要同目录的 aerodive-native。

## 首次使用

在开发机本地终端操作。辅助程序请求系统授权需手动执行下方第一组命令。根据系统显示的实际请求方授予屏幕录制、辅助功能与输入监控权限。拒绝权限时停止相应操作，调整授权后重新启动。语音首次使用时单独请求麦克风。不要在含敏感页面的桌面上做验证。

```bash
BIN="$PWD/dist/AeroDive.app/Contents/MacOS"
echo '{}' | "$BIN/aerodive-native" authorize
echo '{}' | "$BIN/aerodive-native" permissions
"$BIN/aerodive" doctor
python3 scripts/smoke-macos.py "$BIN"
```

验收脚本只读取显示器、窗口和屏幕，检查 11 项工具、急停前后截图响应，避免写入或打印画面。Rust 单测在 Mac 上使用合成帧，不代表屏幕录制实测。

使用独立的工作目录，执行 init 后编辑 aerodive.toml 配置模型。首次运行建议使用 Guide。

```bash
mkdir -p "$HOME/Library/Application Support/AeroDive"
cd "$HOME/Library/Application Support/AeroDive"
"$BIN/aerodive" init
"$BIN/aerodive" --mode guide app
# 或作为 MCP stdio 服务
"$BIN/aerodive" --mode guide mcp
```

默认唤醒键 Alt+Space 对应 Option+Space。指挥条含文本、语音、切模式、急停及退出。全局监听不独占热键。快捷键使用 cmd、ctrl、option、shift 等修饰键和一个主键。键位按美式键盘位置映射，普通文本使用 Unicode 事件。

## 平台行为与待验收项

| 能力 | macOS 实现与实机验收 |
|---|---|
| 感知 | ScreenCaptureKit 按前景窗口中心选屏，统一使用屏幕点坐标。验证 Retina 和负坐标副屏的截图、标记框及实际落点。 |
| 辅助功能 | AX 检索前景窗口，Vision 识别文字。用 TextEdit 验证输入与窗口切换。后台只执行能重新唯一定位的 AXPress / AXValue。后台写值要求回车时按部分完成上报。 |
| 输入和保护 | CoreGraphics 事件，NSPasteboard 显式读写。普通输入不走剪贴板。验证取消拖动释放鼠标、双击 Esc、鼠标接管、审批拒绝、隐私窗口及拒绝授权。 |
| 应用与 Shell | 仅支持预设应用名及 HTTP(S)，不接受额外启动参数。Shell 默认关闭，使用 zsh，按高风险处理。调试浏览器适配 /Applications 下的 Chrome 和 Edge。 |
| 语音 | AVAudioEngine 输入接入 Rust VAD。需要物理麦克风和实际语音服务验证，使用模型时注意数据发送范围。 |
| 性能 | 多项原生调用通过子进程和私有管道完成，尚未测量启动成本、截图延迟、长时稳定性和急停时延。 |

建议分别在 Intel、Apple Silicon 上实测。无桌面权限的 CI 只负责构建与基础检查。
