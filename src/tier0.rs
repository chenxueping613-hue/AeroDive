use crate::guard::AbortSignal;
use crate::i18n as ui;
use crate::input;
use crate::types::Action;
use crate::uia;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::process::Command;

/// Tier-0 极速本地快轨命中结果（< 20ms，零大模型 Token 消耗）
#[derive(Debug, Clone)]
pub struct Tier0Match {
    pub description: String,
    pub actions: Vec<Action>,
}

/// 尝试将简单、确定性极强的中文/英文桌面指令直接路由至本地快轨，跳过视觉大模型往返
pub fn try_match_fast_lane(goal: &str) -> Option<Tier0Match> {
    let trimmed = goal.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Only normalize complete commands, never arbitrary window titles or URLs.
    let trimmed = match trimmed {
        "顯示桌面"|"デスクトップを表示"|"바탕 화면 표시"=>"show desktop",
        "切換視窗"|"ウィンドウを切り替え"|"창 전환"=>"alt tab",
        "重新整理"|"再読み込み"|"새로고침"=>"refresh",
        "復原"|"元に戻す"|"실행 취소"=>"undo",
        "儲存"|"保存する"|"저장"=>"save",
        "全選"|"すべて選択"|"모두 선택"|"전체 선택"=>"select all",
        "複製"|"拷貝"|"コピー"|"복사"=>"copy",
        "貼上"|"貼り付け"|"붙여넣기"=>"paste",
        "新增分頁"|"新しいタブ"|"새 탭"=>"new tab",
        "關閉分頁"|"タブを閉じる"|"탭 닫기"=>"close tab",
        "開啟記事本"|"打開記事本"|"メモ帳を開く"|"메모장 열기"=>"open notepad",
        "開啟計算機"|"打開計算機"|"電卓を開く"|"계산기 열기"=>"open calculator",
        "開啟瀏覽器"|"ブラウザを開く"|"브라우저 열기"=>"打开浏览器",
        "開啟設定"|"設定を開く"|"설정 열기"=>"open settings",
        "開啟檔案總管"|"エクスプローラーを開く"|"파일 탐색기 열기"=>"打开文件管理器",
        _=>trimmed,
    };
    let lower = trimmed.to_lowercase();

    // 复杂复合意图（含多步骤连接词）交给大模型规划，不强行截胡
    let multi_step_markers = ["然后", "接着", "并且", "顺便", "帮我查", "帮我写", "搜索", "发送", "总结", " then ", " and ", "然後","並且","接著","傳送","搜尋","してから","その後","そして","그다음","그리고"];
    if multi_step_markers.iter().any(|m| lower.contains(m)) {
        return None;
    }

    // 1. 直接打开 URL
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Some(Tier0Match {
            description: format!("Tier-0 URL: {trimmed}"),
            actions: vec![Action::Launch {
                target: trimmed.to_string(),
                args: vec![],
            }],
        });
    }
    for prefix in ["開啟網址","打開網址","開啟","打開","打开网址", "打开网页", "打开", "open url ", "open "] {
        if let Some(rest) = strip_prefix_ci(trimmed, prefix) {
            let r = rest.trim();
            if r.starts_with("http://") || r.starts_with("https://") || r.contains(".com") || r.contains(".cn") || r.contains(".org") {
                let url = if r.starts_with("http") {
                    r.to_string()
                } else {
                    format!("https://{r}")
                };
                return Some(Tier0Match {
                    description: format!("Tier-0 URL: {url}"),
                    actions: vec![Action::Launch {
                        target: url,
                        args: vec![],
                    }],
                });
            }
        }
    }

    // 2. 常见系统快捷动作
    #[cfg(target_os="macos")]
    let shortcut_table: &[(&[&str], &[&str], &str)] = &[
        (&["返回桌面","显示桌面","回到桌面","show desktop"], &["cmd","f3"],"Show Desktop"),
        (&["切换窗口","下一个窗口","alt tab"], &["cmd","tab"],"Switch App"),
        (&["刷新","刷新页面","refresh"], &["cmd","r"],"Reload"),
        (&["撤销","undo"], &["cmd","z"],"Undo"),
        (&["保存","save"], &["cmd","s"],"Save"),
        (&["全选","select all"], &["cmd","a"],"Select All"),
        (&["复制","copy"], &["cmd","c"],"Copy"),
        (&["粘贴","paste"], &["cmd","v"],"Paste"),
        (&["新建标签页","new tab"], &["cmd","t"],"New Tab"),
        (&["关闭标签页","close tab"], &["cmd","w"],"Close Tab"),
        (&["打开截图","系统截图","screenshot tool"], &["cmd","shift","5"],"Screenshot"),
    ];
    #[cfg(windows)]
    let shortcut_table: &[(&[&str], &[&str], &str)] = &[
        (&["返回桌面", "显示桌面", "回到桌面", "show desktop"], &["win", "d"], "显示桌面 (Win+D)"),
        (&["最小化所有窗口", "minimize all"], &["win", "m"], "最小化所有窗口 (Win+M)"),
        (&["切换窗口", "下一个窗口", "alt tab"], &["alt", "tab"], "切换窗口 (Alt+Tab)"),
        (&["刷新", "刷新页面", "refresh"], &["f5"], "刷新 (F5)"),
        (&["撤销", "undo"], &["ctrl", "z"], "撤销 (Ctrl+Z)"),
        (&["保存", "save"], &["ctrl", "s"], "保存 (Ctrl+S)"),
        (&["全选", "select all"], &["ctrl", "a"], "全选 (Ctrl+A)"),
        (&["复制", "copy"], &["ctrl", "c"], "复制 (Ctrl+C)"),
        (&["粘贴", "paste"], &["ctrl", "v"], "粘贴 (Ctrl+V)"),
        (&["新建标签页", "new tab"], &["ctrl", "t"], "新建标签页 (Ctrl+T)"),
        (&["关闭标签页", "close tab"], &["ctrl", "w"], "关闭标签页 (Ctrl+W)"),
        (&["打开任务管理器", "任务管理器", "task manager"], &["ctrl", "shift", "esc"], "打开任务管理器"),
        (&["打开截图", "系统截图", "screenshot tool"], &["win", "shift", "s"], "打开系统截图 (Win+Shift+S)"),
    ];
    for (triggers, keys, _desc) in shortcut_table {
        if triggers.iter().any(|t| lower == *t) {
            return Some(Tier0Match {
                description: format!("Tier-0: {}",keys.join("+")),
                actions: vec![Action::Hotkey {
                    keys: keys.iter().map(|s| s.to_string()).collect(),
                }],
            });
        }
    }

    // 3. 快速切换已有窗口
    for prefix in ["切換到","切换到", "切到", "聚焦", "focus ", "switch to "] {
        if let Some(rest) = strip_prefix_ci(trimmed, prefix) {
            let title = rest.trim().trim_end_matches("窗口").trim();
            if !title.is_empty() && title.chars().count() <= 24 {
                return Some(Tier0Match {
                    description: format!("Tier-0: {title}"),
                    actions: vec![Action::FocusWindow {
                        title_contains: title.to_string(),
                    }],
                });
            }
        }
    }

    // 4. 常见应用秒开（中文/英文别名映射）
    for prefix in ["打開","開啟","啟動","執行","打开", "启动", "运行", "open ", "launch ", "start "] {
        if let Some(rest) = strip_prefix_ci(trimmed, prefix) {
            let app = rest.trim().to_lowercase();
            #[cfg(target_os="macos")]
            let mapped=match app.as_str(){
                "记事本"|"文本编辑"|"notepad"|"textedit"=>Some(("TextEdit","TextEdit")),
                "计算器"|"calc"|"calculator"=>Some(("Calculator","Calculator")),
                "访达"|"文件管理器"|"finder"=>Some(("Finder","Finder")),
                "浏览器"|"safari"=>Some(("Safari","Safari")),
                "chrome"|"谷歌浏览器"=>Some(("Google Chrome","Chrome")),
                "设置"|"系统设置"|"settings"=>Some(("System Settings","Settings")),
                "活动监视器"|"任务管理器"=>Some(("Activity Monitor","Activity Monitor")),
                _=>None,
            };
            #[cfg(windows)]
            let mapped = match app.as_str() {
                "记事本" | "notepad" => Some(("notepad.exe", "记事本")),
                "计算器" | "calc" | "calculator" => Some(("calc.exe", "计算器")),
                "画图" | "paint" | "mspaint" => Some(("mspaint.exe", "画图")),
                "资源管理器" | "文件管理器" | "我的电脑" | "explorer" => Some(("explorer.exe", "资源管理器")),
                "设置" | "系统设置" | "settings" => Some(("ms-settings:", "Windows 设置")),
                "终端" | "命令行" | "powershell" | "wt" | "terminal" => Some(("wt.exe", "Windows Terminal")),
                "cmd" => Some(("cmd.exe", "命令提示符")),
                "浏览器" | "edge" => Some(("msedge.exe", "Microsoft Edge")),
                "chrome" | "谷歌浏览器" => Some(("chrome.exe", "Google Chrome")),
                "vscode" | "vs code" | "code" => Some(("code", "VS Code")),
                _ => None,
            };
            if let Some((exe, _label)) = mapped {
                return Some(Tier0Match {
                    description: format!("Tier-0: {exe}"),
                    actions: vec![Action::Launch {
                        target: exe.to_string(),
                        args: vec![],
                    }],
                });
            }
        }
    }

    None
}

/// 按 Unicode 字符边界安全进行大小写无关前缀剥离，彻底杜绝多字节字符切片 panic
fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let mut s_chars = s.char_indices();
    for p_ch in prefix.chars() {
        let (_, s_ch) = s_chars.next()?;
        if !s_ch.to_lowercase().eq(p_ch.to_lowercase()) {
            return None;
        }
    }
    let byte_offset = match s_chars.next() {
        Some((idx, _)) => idx,
        None => s.len(),
    };
    Some(&s[byte_offset..])
}

/// 启动本地应用或通过 Win32 原生 ShellExecuteW 打开 URL / 文件路径
/// 完全绕开 cmd.exe，彻底杜绝含 `&` / `|` / `;` / `%VAR%` 的 URL 截断与命令注入漏洞
pub fn launch_target(target: &str, args: &[String]) -> Result<String> {
    launch_target_checked(target, args, false)
}

#[cfg(target_os="macos")]
pub(crate) fn launch_target_checked(target:&str,args:&[String],_allow_shell:bool)->Result<String>{
    anyhow::ensure!(args.is_empty(),"macOS Launch does not accept arguments");
    let mut open=Command::new("/usr/bin/open");
    if crate::guard::is_safe_http_url(target){open.arg(target);}
    else {
        let app=match target{
            "TextEdit"|"Calculator"|"Safari"|"Google Chrome"|"Microsoft Edge"|"Finder"|"System Settings"|"Activity Monitor"|"Preview"|"Notes"|"Calendar"|"Visual Studio Code"=>target,
            _=>anyhow::bail!("Unsupported macOS application"),
        };
        open.args(["-a",app]);
    }
    anyhow::ensure!(open.status()?.success(),"open failed");
    Ok(format!("{}: {target}",ui::OPENED.get()))
}
#[cfg(windows)]
pub(crate) fn launch_target_checked(target: &str, args: &[String], allow_shell: bool) -> Result<String> {
    crate::guard::validate_launch_target(target, allow_shell)?;
    let t = target.trim();
    if t.is_empty() {
        return Err(anyhow!("启动目标不能为空"));
    }

    // URL 或 URI 协议（如 https://...?a=1&b=2、ms-settings:）直接交由 Win32 ShellExecuteW
    if t.starts_with("http://") || t.starts_with("https://") || t.ends_with(':') || t.contains("://") {
        shell_execute_open(t, None)?;
        return Ok(format!("{}: {t}",ui::OPENED.get()));
    }

    match Command::new(t).args(args).spawn() {
        Ok(_) => Ok(format!("{}: {t}",ui::OPENED.get())),
        Err(_) => {
            let param_str = if args.is_empty() {
                None
            } else {
                Some(join_windows_args(args))
            };
            shell_execute_open(t, param_str.as_deref())?;
            Ok(format!("{}: {t}",ui::OPENED.get()))
        }
    }
}

#[cfg(windows)]
fn join_windows_args(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.contains(' ') || a.contains('\t') || a.contains('"') {
                format!("\"{}\"", a.replace('"', "\\\""))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(windows)]
fn shell_execute_open(target: &str, params: Option<&str>) -> Result<()> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let verb_u16: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    let target_u16: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
    let params_u16: Option<Vec<u16>> =
        params.map(|p| p.encode_utf16().chain(std::iter::once(0)).collect());

    let hinst = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb_u16.as_ptr()),
            PCWSTR(target_u16.as_ptr()),
            params_u16
                .as_ref()
                .map(|v| PCWSTR(v.as_ptr()))
                .unwrap_or(PCWSTR::null()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // Win32 ShellExecuteW 返回值 > 32 表示成功
    if (hinst.0 as isize) <= 32 {
        return Err(anyhow!(
            "ShellExecuteW 启动失败 (code={}): {target}",
            hinst.0 as isize
        ));
    }
    Ok(())
}


/// 降维异步执行 PowerShell 命令：
/// - 支持超时强杀（默认 30s）与用户急停（事件驱动取消），绝不阻塞 Tokio 线程或永久锁死 Agent
/// - 管道读取上限 64KB，防止全盘遍历等输出撑爆内存
pub async fn run_powershell_async(
    command: &str,
    timeout_secs: u64,
    abort: &AbortSignal,
) -> Result<String> {
    use std::time::Duration;
    use tokio::io::AsyncReadExt;

    let gen = abort.current_generation();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs.clamp(1, 30));
    if abort.is_cancelled_for(gen) {
        return Err(anyhow!("PowerShell 命令已被用户急停中止"));
    }

    #[cfg(windows)]
    let mut cmd = tokio::process::Command::new("powershell");
    #[cfg(windows)]
    cmd.args(["-NoProfile","-NonInteractive","-Command",command]);
    #[cfg(target_os="macos")]
    let mut cmd=tokio::process::Command::new("/bin/zsh");
    #[cfg(target_os="macos")]
    cmd.args(["-f","-c",command]);
    cmd
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .kill_on_drop(true);
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW = 0x0800_0000，避免在常驻模式下弹出闪烁的黑色控制台窗口
        cmd.creation_flags(0x0800_0000);
    }

    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    async fn read_capped<R: tokio::io::AsyncRead + Unpin>(mut reader: R, cap: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if out.len() < cap {
                        let take = n.min(cap - out.len());
                        out.extend_from_slice(&chunk[..take]);
                    }
                }
            }
        }
        out
    }

    // 在同一 future 中并发排空管道，取消时连同子进程一起释放，避免遗留读取任务。
    let run = async {
        tokio::join!(
            child.wait(),
            async {
                match stdout_pipe {
                    Some(p) => read_capped(p, 65_536).await,
                    None => Vec::new(),
                }
            },
            async {
                match stderr_pipe {
                    Some(p) => read_capped(p, 32_768).await,
                    None => Vec::new(),
                }
            },
        )
    };
    let (status, stdout_bytes, stderr_bytes) = tokio::select! {
        biased;
        _ = abort.wait_cancelled_for(gen) => return Err(anyhow!("PowerShell 命令已被用户急停中止")),
        _ = tokio::time::sleep_until(deadline) => return Err(anyhow!("PowerShell 命令执行超时，已中止")),
        done = run => done,
    };
    let status = status?;

    let stdout = String::from_utf8_lossy(&stdout_bytes).trim().to_string();
    let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
    let code = status.code().unwrap_or(-1);

    let mut summary = format!("exit={code}");
    if !stdout.is_empty() {
        let clip: String = stdout.chars().take(1200).collect();
        summary.push_str(&format!("\nstdout:\n{clip}"));
    }
    if !stderr.is_empty() {
        let clip: String = stderr.chars().take(600).collect();
        summary.push_str(&format!("\nstderr:\n{clip}"));
    }
    if abort.is_cancelled_for(gen) {
        return Err(anyhow!("PowerShell 返回前收到急停，已丢弃结果"));
    }
    if tokio::time::Instant::now() >= deadline {
        return Err(anyhow!("PowerShell 返回前已超时"));
    }
    Ok(summary)
}

/// 直接执行一条 Tier-0 匹配到的快捷动作列表（按当前运行模式统一校验，Background 下绝不执行前台键盘或切窗焦点动作）
pub fn execute_tier0_with_mode(
    m: &Tier0Match,
    mode: crate::types::RunMode,
    abort: &AbortSignal,
) -> Result<String> {
    execute_tier0_checked(m, mode, abort, false, &crate::config::SafetyConfig::default().blocked_windows)
}

pub(crate) fn execute_tier0_checked(
    m: &Tier0Match,
    mode: crate::types::RunMode,
    abort: &AbortSignal,
    allow_shell: bool,
    blocked: &[String],
) -> Result<String> {
    if mode == crate::types::RunMode::Guide {
        return Err(anyhow!("Guide 只读模式禁止执行 Tier-0 写入/启动动作"));
    }
    if mode == crate::types::RunMode::Background {
        if let Some(blocked) = m
            .actions
            .iter()
            .find(|a| !crate::guard::is_action_allowed_in_background(a))
        {
            return Err(anyhow!(
                "Background 静默模式禁止执行需要前台键鼠/抢占焦点的 Tier-0 动作 ({blocked:?})，请切换至 drive 模式"
            ));
        }
    }
    for action in &m.actions {
        if let Action::Launch { target, .. } = action {
            crate::guard::validate_launch_target(target, allow_shell)?;
        }
    }
    let mut notes = Vec::new();
    for action in &m.actions {
        if abort.is_aborted() {
            return Err(anyhow!("Tier-0 执行被用户中止"));
        }
        match action {
            Action::Launch { target, args } => notes.push(launch_target_checked(target, args, allow_shell)?),
            Action::Hotkey { keys } => {
                input::send_hotkey(keys, abort)?;
                notes.push(format!("{}: {}",ui::KEY_SENT.get(),keys.join("+")));
            }
            Action::FocusWindow { title_contains } => {
                if let Some(w) = uia::focus_window_by_title_checked(title_contains, blocked)? {
                    notes.push(format!("{}: {}",ui::FOCUSED.get(),w.title));
                } else {
                    return Err(anyhow!("{}: {title_contains}",ui::NO_WINDOW.get()));
                }
            }
            _ => {}
        }
    }
    Ok(notes.join("; "))
}

pub fn execute_tier0(m: &Tier0Match, abort: &AbortSignal) -> Result<String> {
    execute_tier0_with_mode(m, crate::types::RunMode::Drive, abort)
}

/// 轻量 Chrome DevTools Protocol (CDP) 标签页摘要（不侵入浏览器，有开端口就增强上下文）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdpTab {
    pub title: String,
    pub url: String,
    #[serde(rename = "type", default)]
    pub tab_type: String,
}

static CDP_COOLDOWN_UNTIL_SECS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub async fn probe_cdp_tabs(port: u16) -> Vec<CdpTab> {
    probe_cdp_tabs_checked(port, &crate::config::SafetyConfig::default().blocked_windows).await
}

// 提示词只需要页面来源，不需要路径、查询参数、用户信息或锚点。
fn prompt_tab(mut tab: CdpTab, blocked: &[String]) -> Option<CdpTab> {
    if tab.tab_type != "page" ||
        crate::guard::check_privacy_shield_text(&format!("{} {}", tab.title, tab.url), blocked).is_some()
    {
        return None;
    }
    let url = reqwest::Url::parse(&tab.url).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    tab.url = url.origin().ascii_serialization();
    Some(tab)
}

pub(crate) async fn probe_cdp_tabs_checked(port: u16, blocked: &[String]) -> Vec<CdpTab> {
    use std::sync::atomic::Ordering;
    if port == 0 {
        return Vec::new();
    }
    let now = unix_secs();
    if now < CDP_COOLDOWN_UNTIL_SECS.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let client = crate::providers::shared_http_client();
    let url = format!("http://127.0.0.1:{port}/json/list");
    match client
        .get(&url)
        .timeout(std::time::Duration::from_millis(220))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => resp
            .json::<Vec<CdpTab>>()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|t| prompt_tab(t, blocked))
            .take(8)
            .collect(),
        _ => {
            // 探测失败后进入 30 秒冷却，避免每步空等超时
            CDP_COOLDOWN_UNTIL_SECS.store(now + 30, Ordering::Relaxed);
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_tabs_hide_blocked_metadata_and_strip_url_details() {
        let tab = CdpTab {
            title: "Example".into(),
            url: "https://example.invalid/private?q=test#fragment".into(),
            tab_type: "page".into(),
        };
        assert!(prompt_tab(tab.clone(), &["example".into()]).is_none());
        assert!(prompt_tab(tab.clone(), &["private".into()]).is_none());
        let safe = prompt_tab(tab, &[]).unwrap();
        assert_eq!(safe.url, "https://example.invalid");
    }

    #[tokio::test]
    async fn cancelled_shell_rejected_before_start() {
        let abort = AbortSignal::new();
        abort.trigger();
        let err = run_powershell_async("Write-Output demo", 1, &abort).await.unwrap_err();
        assert!(err.to_string().contains("急停"));
    }

    #[test]
    fn test_tier0_matches() {
        assert!(try_match_fast_lane("打开记事本").is_some());
        assert!(try_match_fast_lane("打开 https://github.com").is_some());
        assert!(try_match_fast_lane("切换到 Chrome").is_some());
        assert!(try_match_fast_lane("返回桌面").is_some());
        // 多步复杂任务不应被 Tier-0 截胡
        assert!(try_match_fast_lane("打开浏览器然后帮我搜索今日天气").is_none());
        // Unicode 大小写变长字符不能 panic
        assert!(strip_prefix_ci("İhello", "i").is_none());
        assert_eq!(strip_prefix_ci("OPEN https://a.com/?x=1&y=2", "open "), Some("https://a.com/?x=1&y=2"));
    }

    #[test]
    fn test_background_tier0_blocks_foreground_keyboard_and_focus() {
        let abort = AbortSignal::new();
        for goal in ["返回桌面", "切换到 Chrome", "打开记事本", "复制"] {
            let m = try_match_fast_lane(goal).expect("应命中 Tier-0 快轨");
            let res = execute_tier0_with_mode(&m, crate::types::RunMode::Background, &abort);
            assert!(
                res.is_err(),
                "Background 模式下 Tier-0 指令「{goal}」必须被拦截，不得发送前台键盘或切窗焦点"
            );
        }
    }
}
