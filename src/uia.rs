use crate::types::{Rect, UiElement, WindowInfo};
use anyhow::Result;
use std::time::Instant;

/// 枚举所有可见顶层窗口（含最小化窗口，供窗口列表与按标题切窗使用）
pub fn list_visible_windows() -> Vec<WindowInfo> {
    enumerate_top_level_windows(false)
}

/// 枚举当前屏幕上所有非最小化可见顶层窗口（专供隐私盾防分屏侧漏检测使用）
pub fn list_non_minimized_windows() -> Vec<WindowInfo> {
    enumerate_top_level_windows(true)
}

fn enumerate_top_level_windows(exclude_minimized: bool) -> Vec<WindowInfo> {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetForegroundWindow, IsIconic};

        struct State {
            fg: HWND,
            exclude_minimized: bool,
            list: Vec<WindowInfo>,
        }

        unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let state = &mut *(lparam.0 as *mut State);
            if state.exclude_minimized && IsIconic(hwnd).as_bool() {
                return BOOL(1);
            }
            if let Some(win) = read_window(hwnd, Some(state.fg)) {
                state.list.push(win);
            }
            BOOL(1)
        }

        let mut state = State {
            fg: GetForegroundWindow(),
            exclude_minimized,
            list: Vec::new(),
        };
        let _ = EnumWindows(Some(callback), LPARAM(&mut state as *mut State as isize));
        state.list
    }

    #[cfg(target_os="macos")]
    { let _ = exclude_minimized; crate::macos::call("windows",serde_json::json!({})).unwrap_or_default() }
}

/// 获取当前前景窗口信息
pub fn get_foreground_window() -> Option<WindowInfo> {
    list_visible_windows().into_iter().find(|w| w.is_foreground)
}

/// 兼容未配置隐私规则的调用方。Agent 和 MCP 应传入运行时规则。
pub fn focus_window_by_title(query: &str) -> Result<Option<WindowInfo>> {
    focus_window_by_title_checked(query, &[])
}

/// 查询词不足以确定实际窗口，选定 HWND 后必须按真实标题、类名和进程校验。
pub fn focus_window_by_title_checked(
    query: &str,
    blocked: &[String],
) -> Result<Option<WindowInfo>> {
    focus_checked(
        query,
        blocked,
        list_visible_windows,
        refresh_window,
        activate_window,
    )
}

fn focus_checked(
    query: &str,
    blocked: &[String],
    list: impl FnOnce() -> Vec<WindowInfo>,
    mut refresh: impl FnMut(&WindowInfo) -> Option<WindowInfo>,
    activate: impl FnOnce(&WindowInfo),
) -> Result<Option<WindowInfo>> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Ok(None);
    }
    if crate::guard::check_privacy_shield_text(&q, blocked).is_some() {
        anyhow::bail!("隐私盾拦截：禁止切换到敏感窗口");
    }
    let Some(selected) = list()
        .into_iter()
        .find(|w| w.title.to_lowercase().contains(&q) || w.class_name.to_lowercase().contains(&q))
    else {
        return Ok(None);
    };
    let validate = |win: &WindowInfo| -> Result<()> {
        if crate::guard::check_privacy_shield(Some(win), blocked).is_some() {
            anyhow::bail!("隐私盾拦截：禁止切换到敏感窗口");
        }
        if win.pid == 0
            || win.hwnd != selected.hwnd
            || win.pid != selected.pid
            || win.class_name != selected.class_name
            || win.title != selected.title
        {
            anyhow::bail!("窗口身份已变化，拒绝继续切换");
        }
        Ok(())
    };
    validate(&selected)?;
    let mut checked_window = || -> Result<WindowInfo> {
        let live = refresh(&selected).ok_or_else(|| anyhow::anyhow!("无法确认窗口身份"))?;
        validate(&live)?;
        Ok(live)
    };
    activate(&checked_window()?);
    let focused = checked_window()?;
    if !focused.is_foreground {
        anyhow::bail!("未能确认目标窗口已获得焦点");
    }
    Ok(Some(focused))
}

fn refresh_window(win: &WindowInfo) -> Option<WindowInfo> {
    #[cfg(windows)]
    {
        let hwnd = windows::Win32::Foundation::HWND(win.hwnd as *mut core::ffi::c_void);
        read_window(hwnd, None)
    }
    #[cfg(target_os="macos")]
    list_visible_windows().into_iter().find(|w|w.hwnd==win.hwnd)
}

#[cfg(windows)]
fn read_window(
    hwnd: windows::Win32::Foundation::HWND,
    foreground: Option<windows::Win32::Foundation::HWND>,
) -> Option<WindowInfo> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
        GetWindowThreadProcessId, IsWindowVisible,
    };
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return None;
        }
        // 多留一格以便检测两次调用之间的标题增长。不使用截断的标题进行隐私判定。
        let mut buf = vec![0u16; len as usize + 2];
        let read = GetWindowTextW(hwnd, &mut buf);
        let mut class = [0u16; 256];
        let n = GetClassNameW(hwnd, &mut class);
        if read <= 0 || read > len || n <= 0 {
            return None;
        }
        let title = String::from_utf16_lossy(&buf[..read as usize])
            .trim()
            .to_string();
        let class_name = String::from_utf16_lossy(&class[..n as usize]);
        if title.is_empty()
            || matches!(
                class_name.as_str(),
                "AeroDiveOverlayClass" | "AeroDiveCmdBarClass"
            )
        {
            return None;
        }
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r).ok()?;
        let rect = Rect::new(r.left, r.top, r.right - r.left, r.bottom - r.top);
        if !rect.is_valid() {
            return None;
        }
        Some(WindowInfo {
            hwnd: hwnd.0 as isize,
            title,
            class_name,
            pid,
            rect,
            is_foreground: hwnd == foreground.unwrap_or_else(|| GetForegroundWindow()),
        })
    }
}

fn activate_window(win: &WindowInfo) {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
        use windows::Win32::UI::WindowsAndMessaging::{
            BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
            SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
        };

        let target = HWND(win.hwnd as *mut core::ffi::c_void);
        if IsIconic(target).as_bool() {
            let _ = ShowWindow(target, SW_RESTORE);
        } else {
            let _ = ShowWindow(target, SW_SHOW);
        }

        let fg = GetForegroundWindow();
        let fg_tid = GetWindowThreadProcessId(fg, None);
        let cur_tid = GetCurrentThreadId();
        let attached = if fg_tid != 0 && fg_tid != cur_tid {
            AttachThreadInput(cur_tid, fg_tid, true).as_bool()
        } else {
            false
        };

        let _ = BringWindowToTop(target);
        let _ = SetForegroundWindow(target);

        if attached {
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }
    }
    #[cfg(target_os="macos")]
    let _ = crate::macos::call::<()>("focus",serde_json::json!(win));
}

/// 密码属性读取失败时同样不查询 ValuePattern。
#[cfg(any(windows, test))]
fn non_password_pattern<T>(
    is_password: Option<bool>,
    read: impl FnOnce() -> Option<T>,
) -> Option<T> {
    if is_password == Some(false) {
        read()
    } else {
        None
    }
}

/// 提取当前前景窗口（或桌面）的 UI Automation 可交互控件树
/// 返回 (前景窗口信息, 已按阅读顺序排序并编号的控件列表, 耗时 ms)
pub fn inspect_foreground_uia(
    capture_rect: Rect,
    max_elements: usize,
) -> (Option<WindowInfo>, Vec<UiElement>, u64) {
    let started = Instant::now();
    let fg_info = get_foreground_window();

    #[cfg(windows)]
    let elements = match extract_uia_windows(capture_rect, max_elements) {
        Ok(list) => list,
        Err(err) => {
            tracing::debug!("UIA 提取出现非致命错误: {err}");
            Vec::new()
        }
    };

    #[cfg(target_os="macos")]
    let elements = crate::macos::call("elements",serde_json::json!({"rect":capture_rect,"max":max_elements,"window":fg_info})).unwrap_or_default();

    (fg_info, elements, started.elapsed().as_millis() as u64)
}

#[cfg(windows)]
fn extract_uia_windows(capture_rect: Rect, max_elements: usize) -> Result<Vec<UiElement>> {
    use std::collections::VecDeque;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationValuePattern,
        UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId,
        UIA_DataItemControlTypeId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
        UIA_HyperlinkControlTypeId, UIA_ListItemControlTypeId, UIA_MenuItemControlTypeId,
        UIA_RadioButtonControlTypeId, UIA_SliderControlTypeId, UIA_SplitButtonControlTypeId,
        UIA_TabItemControlTypeId, UIA_TreeItemControlTypeId, UIA_ValuePatternId,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let should_uninit = hr.is_ok();

        let result = (|| -> Result<Vec<UiElement>> {
            let automation: IUIAutomation =
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
            let hwnd = GetForegroundWindow();
            let root = if !hwnd.is_invalid() {
                automation
                    .ElementFromHandle(hwnd)
                    .or_else(|_| automation.GetRootElement())?
            } else {
                automation.GetRootElement()?
            };

            let walker = automation.ControlViewWalker()?;
            let mut queue: VecDeque<(IUIAutomationElement, u8)> = VecDeque::with_capacity(256);
            queue.push_back((root, 0));

            let mut visited = 0usize;
            let max_visited = 900usize;
            let max_depth = 16u8;
            let mut collected: Vec<UiElement> = Vec::with_capacity(max_elements.min(128));

            while let Some((el, depth)) = queue.pop_front() {
                if visited >= max_visited || collected.len() >= max_elements {
                    break;
                }
                visited += 1;

                // 广度优先展开子节点（限制深度与单父节点最多子节点数，防止超大表格卡顿）
                if depth < max_depth {
                    if let Ok(mut child) = walker.GetFirstChildElement(&el) {
                        let mut siblings = 0usize;
                        loop {
                            queue.push_back((child.clone(), depth + 1));
                            siblings += 1;
                            if siblings >= 80 || visited + queue.len() >= max_visited * 2 {
                                break;
                            }
                            match walker.GetNextSiblingElement(&child) {
                                Ok(next) => child = next,
                                Err(_) => break,
                            }
                        }
                    }
                }

                let Ok(ctrl_id) = el.CurrentControlType() else {
                    continue;
                };
                let ctrl_name = match ctrl_id {
                    x if x == UIA_ButtonControlTypeId => "Button",
                    x if x == UIA_EditControlTypeId => "Edit",
                    x if x == UIA_HyperlinkControlTypeId => "Hyperlink",
                    x if x == UIA_MenuItemControlTypeId => "MenuItem",
                    x if x == UIA_TabItemControlTypeId => "TabItem",
                    x if x == UIA_CheckBoxControlTypeId => "CheckBox",
                    x if x == UIA_RadioButtonControlTypeId => "RadioButton",
                    x if x == UIA_ComboBoxControlTypeId => "ComboBox",
                    x if x == UIA_ListItemControlTypeId => "ListItem",
                    x if x == UIA_TreeItemControlTypeId => "TreeItem",
                    x if x == UIA_SplitButtonControlTypeId => "SplitButton",
                    x if x == UIA_SliderControlTypeId => "Slider",
                    x if x == UIA_DataItemControlTypeId => "DataItem",
                    x if x == UIA_DocumentControlTypeId => "Document",
                    _ => continue,
                };

                // 某些 Chromium/Win32 控件未显式暴露 IsOffscreen/IsEnabled，默认按可见可用处理
                let is_offscreen = el.CurrentIsOffscreen().map(|b| b.as_bool()).unwrap_or(false);
                let is_enabled = el.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(true);
                if is_offscreen || !is_enabled {
                    continue;
                }

                let Ok(br) = el.CurrentBoundingRectangle() else {
                    continue;
                };
                let rect = Rect::new(br.left, br.top, br.right - br.left, br.bottom - br.top);
                if rect.width < 8 || rect.height < 8 || !rect.intersects(&capture_rect) {
                    continue;
                }

                let name = el
                    .CurrentName()
                    .map(|b| b.to_string().trim().to_string())
                    .unwrap_or_default();
                let automation_id = el
                    .CurrentAutomationId()
                    .map(|b| b.to_string().trim().to_string())
                    .unwrap_or_default();

                let value_pattern = non_password_pattern(
                    el.CurrentIsPassword().ok().map(|v| v.as_bool()),
                    || el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId).ok(),
                );
                let is_writable_value = value_pattern
                    .as_ref()
                    .map(|vp| !vp.CurrentIsReadOnly().map(|b| b.as_bool()).unwrap_or(true))
                    .unwrap_or(false);

                // 精准区分 Document：屏蔽 Chromium 只读根网页容器 RootWebArea，保留记事本/Word/富文本等真正可编辑的 Document！
                if ctrl_name == "Document" {
                    if automation_id == "RootWebArea" {
                        continue;
                    }
                    let focusable = el
                        .CurrentIsKeyboardFocusable()
                        .map(|b| b.as_bool())
                        .unwrap_or(false);
                    if !is_writable_value && !focusable {
                        continue;
                    }
                } else if ctrl_name != "Edit"
                    && rect.width > capture_rect.width * 92 / 100
                    && rect.height > capture_rect.height * 88 / 100
                {
                    continue;
                }

                let value = value_pattern
                    .and_then(|vp| vp.CurrentValue().ok())
                    .map(|b| b.to_string().trim().to_string())
                    .unwrap_or_default();

                if name.is_empty()
                    && automation_id.is_empty()
                    && ctrl_name != "Edit"
                    && ctrl_name != "Document"
                {
                    continue;
                }

                let (cx, cy) = rect.center();
                let duplicate = collected.iter().any(|existing| {
                    let (ex, ey) = existing.rect.center();
                    (ex - cx).abs() <= 6 && (ey - cy).abs() <= 6 && existing.name == name
                });
                if duplicate {
                    continue;
                }

                collected.push(UiElement {
                    id: 0,
                    control_type: ctrl_name.to_string(),
                    name,
                    automation_id,
                    value,
                    rect,
                    is_enabled,
                    is_offscreen,
                });
            }

            collected.sort_by(|a, b| {
                let row_a = a.rect.y / 24;
                let row_b = b.rect.y / 24;
                row_a.cmp(&row_b).then(a.rect.x.cmp(&b.rect.x))
            });
            collected.truncate(max_elements);
            for (idx, item) in collected.iter_mut().enumerate() {
                item.id = (idx + 1) as u32;
            }
            Ok(collected)
        })();

        if should_uninit {
            CoUninitialize();
        }
        result
    }
}

/// 在 UIA 列表中按无歧义语义匹配目标元素（供无 Grounding 模型兜底使用）：
/// 1. 优先精确唯一匹配 name 或 automation_id（出现重名歧义直接返回 None）；
/// 2. 仅允许剥离无业务语义的 UI 装饰（如快捷键提示 `(Ctrl+S)`、`&Save...`、末尾冒号/省略号）后精确唯一匹配；
/// 3. 严禁宽泛子串包含或词元重叠匹配（杜绝“保存”误命中“保存并关闭”或“保存并发送”）。
pub fn fuzzy_find_element<'a>(elements: &'a [UiElement], target: &str) -> Option<&'a UiElement> {
    let q = target.trim().to_lowercase();
    if q.is_empty() {
        return None;
    }

    // 1. 精确唯一匹配名称或 automation_id
    let exact: Vec<&UiElement> = elements
        .iter()
        .filter(|e| {
            e.name.trim().to_lowercase() == q
                || (!e.automation_id.is_empty() && e.automation_id.trim().to_lowercase() == q)
        })
        .collect();
    if exact.len() == 1 {
        return Some(exact[0]);
    }
    if exact.len() > 1 {
        return None;
    }

    // 2. 仅剥离无业务语义的 UI 装饰（快捷键括号提示、助记符 &、省略号、标点）后精确唯一匹配
    let clean_q = strip_non_semantic_ui_decoration(target);
    if clean_q.is_empty() {
        return None;
    }
    let decorated: Vec<&UiElement> = elements
        .iter()
        .filter(|e| {
            let clean_name = strip_non_semantic_ui_decoration(&e.name);
            !clean_name.is_empty() && clean_name == clean_q
        })
        .collect();
    if decorated.len() == 1 {
        Some(decorated[0])
    } else {
        None
    }
}

/// 剥离纯 UI 装饰性前后缀（保留所有具实际业务语义的词句，绝不把“保存并关闭”截断为“保存”）
fn strip_non_semantic_ui_decoration(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    // 去除仅在末尾出现的快捷键/助记符括号提示，如 "保存 (Ctrl+S)" / "Save (&S)" / "刷新（F5）"
    loop {
        let trimmed = s.trim_end();
        let stripped = strip_trailing_hotkey_parens(trimmed, '(', ')')
            .or_else(|| strip_trailing_hotkey_parens(trimmed, '（', '）'));
        if let Some(next) = stripped {
            s = next.trim_end().to_string();
        } else {
            break;
        }
    }
    // 去除 Win32 菜单助记符 `&`（仅当 `&` 后紧跟单个 ASCII 字母/数字且前面是开头或空白，保留 "Save & Exit" 中的 `&`）
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '&'
            && i + 1 < chars.len()
            && chars[i + 1].is_ascii_alphanumeric()
            && (i == 0 || chars[i - 1].is_whitespace())
        {
            i += 1;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
        .trim()
        .trim_end_matches(['.', '…', ':', '：', '*', '>', '›', '»'])
        .trim_start_matches(['*', '•', '·'])
        .trim()
        .to_lowercase()
}

fn strip_trailing_hotkey_parens(s: &str, open: char, close: char) -> Option<&str> {
    let inner_end = s.strip_suffix(close)?;
    let open_idx = inner_end.rfind(open)?;
    let inner = inner_end[open_idx + open.len_utf8()..].trim();
    if is_hotkey_hint_text(inner) {
        Some(&s[..open_idx])
    } else {
        None
    }
}

fn is_hotkey_hint_text(inner: &str) -> bool {
    let low = inner.trim().to_lowercase();
    if low.is_empty() {
        return false;
    }
    // 助记符单字母：(&S) / (S)
    let no_amp = low.strip_prefix('&').unwrap_or(&low);
    if no_amp.len() == 1 && no_amp.chars().all(|c| c.is_ascii_alphanumeric()) {
        return true;
    }
    // 组合快捷键：(Ctrl+S) / (Alt+F4) / (Ctrl+Shift+P) / (F5)
    let tokens: Vec<&str> = low
        .split(['+', '-', ' '])
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        return false;
    }
    let is_key_token = |t: &str| -> bool {
        if matches!(
            t,
            "ctrl"
                | "control"
                | "alt"
                | "shift"
                | "win"
                | "cmd"
                | "meta"
                | "enter"
                | "return"
                | "esc"
                | "escape"
                | "tab"
                | "space"
                | "del"
                | "delete"
                | "ins"
                | "insert"
                | "backspace"
                | "home"
                | "end"
                | "pgup"
                | "pgdn"
                | "pageup"
                | "pagedown"
                | "up"
                | "down"
                | "left"
                | "right"
        ) {
            return true;
        }
        if let Some(rest) = t.strip_prefix('f') {
            if let Ok(n) = rest.parse::<u8>() {
                if (1..=24).contains(&n) {
                    return true;
                }
            }
        }
        t.len() == 1 && t.chars().all(|c| c.is_ascii_alphanumeric())
    };
    if !tokens.iter().all(|t| is_key_token(t)) {
        return false;
    }
    // 至少包含修饰键或功能键，避免误伤普通多词英文括号说明
    tokens.iter().any(|t| {
        matches!(
            *t,
            "ctrl" | "control" | "alt" | "shift" | "win" | "cmd" | "meta" | "esc" | "enter" | "tab"
        ) || t.starts_with('f') && t.len() >= 2 && t[1..].chars().all(|c| c.is_ascii_digit())
    })
}

/// 校验 ElementFromPoint 取回的真实控件是否与目标快照一致（防中途弹出 Toast / 窗口位移导致后台误操作错窗）
#[cfg(windows)]
unsafe fn verify_uia_element_matches(
    el: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    target: &UiElement,
) -> bool {
    if !target.automation_id.is_empty() {
        let actual_aid = el
            .CurrentAutomationId()
            .map(|b| b.to_string().trim().to_string())
            .unwrap_or_default();
        if actual_aid != target.automation_id {
            return false;
        }
    }
    if !target.name.is_empty() {
        let actual_name = el
            .CurrentName()
            .map(|b| b.to_string().trim().to_string())
            .unwrap_or_default();
        if !actual_name.eq_ignore_ascii_case(&target.name) {
            return false;
        }
    }
    if let Ok(br) = el.CurrentBoundingRectangle() {
        let actual_cx = (br.left + br.right) / 2;
        let actual_cy = (br.top + br.bottom) / 2;
        let (tcx, tcy) = target.rect.center();
        if (actual_cx - tcx).abs() > 24 || (actual_cy - tcy).abs() > 24 {
            return false;
        }
    }
    true
}

/// 沿 UIA 树向上寻找最近的有效原生窗口句柄（供后台静默 PostMessageW 投递回车）
#[cfg(windows)]
unsafe fn find_nearest_hwnd(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    start: &windows::Win32::UI::Accessibility::IUIAutomationElement,
) -> Option<windows::Win32::Foundation::HWND> {
    if let Ok(h) = start.CurrentNativeWindowHandle() {
        if !h.is_invalid() && h.0 as isize != 0 {
            return Some(h);
        }
    }
    let Ok(walker) = automation.ControlViewWalker() else {
        return None;
    };
    let mut cur = start.clone();
    for _ in 0..8 {
        let Ok(parent) = walker.GetParentElement(&cur) else {
            break;
        };
        if let Ok(h) = parent.CurrentNativeWindowHandle() {
            if !h.is_invalid() && h.0 as isize != 0 {
                return Some(h);
            }
        }
        cur = parent;
    }
    None
}

/// 后台静默无感点击（Background Mode）：
/// 直接通过 Windows UIA COM Invoke / Toggle / SelectionItem Pattern 在后台触发控件，
/// 执行前严格校验名称、AutomationId 与位置边界，不匹配则拒绝误操作并安全返回 None。
pub fn background_invoke_element(target: &UiElement) -> Result<Option<String>> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_MULTITHREADED,
        };
        use windows::Win32::UI::Accessibility::{
            CUIAutomation, IUIAutomation, IUIAutomationInvokePattern,
            IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, UIA_InvokePatternId,
            UIA_SelectionItemPatternId, UIA_TogglePatternId,
        };

        if target.control_type == "OcrText" {
            return Ok(None);
        }

        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let should_uninit = hr.is_ok();
            let res = (|| -> Result<Option<String>> {
                let automation: IUIAutomation =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
                let (cx, cy) = target.rect.center();
                let Ok(el) = automation.ElementFromPoint(POINT { x: cx, y: cy }) else {
                    return Ok(None);
                };
                if !verify_uia_element_matches(&el, target) {
                    tracing::debug!(
                        "后台点击防错窗校验未通过：坐标 ({cx},{cy}) 处控件已与目标 [{}] \"{}\" 不符，安全退回",
                        target.id,
                        target.name
                    );
                    return Ok(None);
                }

                if let Ok(inv) = el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) {
                    if inv.Invoke().is_ok() {
                        return Ok(Some(format!(
                            "后台静默 Invoke [{}] \"{}\"（未移动鼠标）",
                            target.id, target.name
                        )));
                    }
                }
                if let Ok(tog) = el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) {
                    if tog.Toggle().is_ok() {
                        return Ok(Some(format!(
                            "后台静默 Toggle [{}] \"{}\"（未移动鼠标）",
                            target.id, target.name
                        )));
                    }
                }
                if let Ok(sel) =
                    el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
                {
                    if sel.Select().is_ok() {
                        return Ok(Some(format!(
                            "后台静默 Select [{}] \"{}\"（未移动鼠标）",
                            target.id, target.name
                        )));
                    }
                }
                Ok(None)
            })();
            if should_uninit {
                CoUninitialize();
            }
            res
        }
    }

    #[cfg(target_os="macos")]
    crate::macos::call("press",serde_json::json!({"target":target}))
}

/// 后台静默文本写入结果：明确区分“不支持/未写入”、“完整成功”与“仅写入文本但回车投递失败”的部分成功状态
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundSetValueOutcome {
    /// 控件不支持 UIA ValuePattern 写入（或控件位置/身份已变化），未写入任何内容
    NotSupported,
    /// 文本已写入（且若要求回车，WM_KEYDOWN 与 WM_KEYUP 均投递成功）
    FullSuccess(String),
    /// 部分成功：文本已写入输入框，但回车未完整投递（无底层 HWND 或 PostMessageW 返回失败）
    PartialTextOnly {
        message: String,
        keydown_ok: bool,
        keyup_ok: bool,
    },
}

/// 统一判定后台写值后的回车投递状态（便于单测覆盖部分成功分支）
pub(crate) fn classify_background_enter_result(
    target_id: u32,
    target_name: &str,
    has_hwnd: bool,
    keydown_ok: bool,
    keyup_ok: bool,
) -> BackgroundSetValueOutcome {
    if !has_hwnd {
        return BackgroundSetValueOutcome::PartialTextOnly {
            message: format!(
                "部分成功：已后台静默写入文本至 [{target_id}] \"{target_name}\"，但未找到底层 HWND 无法后台投递回车；请勿重复写入文本，仅需补按回车"
            ),
            keydown_ok: false,
            keyup_ok: false,
        };
    }
    if keydown_ok && keyup_ok {
        return BackgroundSetValueOutcome::FullSuccess(format!(
            "后台静默写入并投递回车 [{target_id}] \"{target_name}\"（全程未抢鼠标/焦点）"
        ));
    }
    BackgroundSetValueOutcome::PartialTextOnly {
        message: format!(
            "部分成功：已后台静默写入文本至 [{target_id}] \"{target_name}\"，但后台回车投递失败 (keydown_ok={keydown_ok}, keyup_ok={keyup_ok})；请勿重复写入文本，仅需补按回车"
        ),
        keydown_ok,
        keyup_ok,
    }
}

/// 后台静默向输入框写入文本（支持可选后台 PostMessageW 投递回车并严格检查两次返回值，全程不抢焦点、不移动物理鼠标）
pub fn background_set_value(
    target: &UiElement,
    text: &str,
    press_enter: bool,
) -> Result<BackgroundSetValueOutcome> {
    #[cfg(windows)]
    {
        use windows::core::BSTR;
        use windows::Win32::Foundation::{LPARAM, POINT, WPARAM};
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_MULTITHREADED,
        };
        use windows::Win32::UI::Accessibility::{
            CUIAutomation, IUIAutomation, IUIAutomationValuePattern, UIA_ValuePatternId,
        };
        use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_KEYDOWN, WM_KEYUP};

        if target.control_type == "OcrText" {
            return Ok(BackgroundSetValueOutcome::NotSupported);
        }

        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let should_uninit = hr.is_ok();
            let res = (|| -> Result<BackgroundSetValueOutcome> {
                let automation: IUIAutomation =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
                let (cx, cy) = target.rect.center();
                let Ok(el) = automation.ElementFromPoint(POINT { x: cx, y: cy }) else {
                    return Ok(BackgroundSetValueOutcome::NotSupported);
                };
                if !verify_uia_element_matches(&el, target) {
                    tracing::debug!(
                        "后台写入防错窗校验未通过：坐标 ({cx},{cy}) 处控件已与目标 [{}] \"{}\" 不符，安全退回",
                        target.id,
                        target.name
                    );
                    return Ok(BackgroundSetValueOutcome::NotSupported);
                }
                if let Ok(vp) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
                    let is_ro = vp.CurrentIsReadOnly().map(|b| b.as_bool()).unwrap_or(true);
                    if !is_ro && vp.SetValue(&BSTR::from(text)).is_ok() {
                        if press_enter {
                            if let Some(hwnd) = find_nearest_hwnd(&automation, &el) {
                                let down_ok =
                                    PostMessageW(hwnd, WM_KEYDOWN, WPARAM(0x0D), LPARAM(0)).is_ok();
                                let up_ok =
                                    PostMessageW(hwnd, WM_KEYUP, WPARAM(0x0D), LPARAM(0)).is_ok();
                                return Ok(classify_background_enter_result(
                                    target.id,
                                    &target.name,
                                    true,
                                    down_ok,
                                    up_ok,
                                ));
                            }
                            return Ok(classify_background_enter_result(
                                target.id,
                                &target.name,
                                false,
                                false,
                                false,
                            ));
                        }
                        return Ok(BackgroundSetValueOutcome::FullSuccess(format!(
                            "后台静默写入 [{}] \"{}\"（未抢焦点）",
                            target.id, target.name
                        )));
                    }
                }
                Ok(BackgroundSetValueOutcome::NotSupported)
            })();
            if should_uninit {
                CoUninitialize();
            }
            res
        }
    }

    #[cfg(target_os="macos")]
    { if !crate::macos::call::<bool>("value",serde_json::json!({"target":target,"text":text}))? {return Ok(BackgroundSetValueOutcome::NotSupported)}
    if press_enter {Ok(classify_background_enter_result(target.id,&target.name,false,false,false))}else{Ok(BackgroundSetValueOutcome::FullSuccess("AXValue".into()))} }
}

/// 检测当前 AeroDive 进程是否以管理员（Elevated）权限运行
pub fn is_current_process_elevated() -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::Security::{
            GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut _ as *mut core::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    }

    #[cfg(not(windows))]
    {
        false
    }
}

/// 检测目标前景进程是否处于管理员提权（Elevated）状态
/// 若因权限隔离（UIPI）被系统拒绝打开其令牌而自身非管理员，亦判定为提权进程
pub fn is_process_elevated(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::Security::{
            GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
        };
        use windows::Win32::System::Threading::{
            OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        };

        let Ok(proc_handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            // 自身非管理员且连受限查询句柄都被拒绝，通常是高完整性/系统提权窗口
            return !is_current_process_elevated();
        };

        let mut token = HANDLE::default();
        let open_tok = OpenProcessToken(proc_handle, TOKEN_QUERY, &mut token);
        let _ = CloseHandle(proc_handle);

        let Ok(()) = open_tok else {
            return !is_current_process_elevated();
        };

        let mut elev = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut _ as *mut core::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    }

    #[cfg(not(windows))]
    {
        false
    }
}

/// 检查当前进程向指定前景窗口注入键鼠/消息是否会被 Windows UIPI 权限隔离静默拦截
pub fn is_uipi_blocked(target_pid: u32) -> bool {
    !is_current_process_elevated() && is_process_elevated(target_pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_or_unknown_password_flag_never_reads_value_pattern() {
        for flag in [Some(true), None] {
            assert!(non_password_pattern::<String>(flag, || panic!("读到了密码控件")).is_none());
        }
        assert_eq!(
            non_password_pattern(Some(false), || Some("普通内容")),
            Some("普通内容")
        );
    }

    #[test]
    fn focus_checks_resolved_window_and_revalidates_before_and_after_activation() {
        let safe = WindowInfo {
            hwnd: 42,
            title: "Notes".into(),
            class_name: "Editor".into(),
            pid: 1,
            rect: Rect::new(1, 2, 600, 400),
            is_foreground: true,
        };
        let blocked = vec!["Private".into()];
        for hidden in [
            WindowInfo {
                title: "Notes - Private".into(),
                ..safe.clone()
            },
            WindowInfo {
                class_name: "Private".into(),
                ..safe.clone()
            },
        ] {
            for index in 0..3 {
                let mut snapshots = [safe.clone(), safe.clone(), safe.clone()];
                snapshots[index] = hidden.clone();
                let [selected, before, after] = snapshots;
                let mut live = [before, after].into_iter();
                let mut activated = false;
                let error = focus_checked(
                    "not",
                    &blocked,
                    || vec![selected],
                    |_| live.next(),
                    |_| activated = true,
                )
                .unwrap_err();
                assert_eq!(activated, index == 2);
                assert!(error.to_string().contains("隐私盾"));
                assert!(!error.to_string().contains("Private"));
            }
        }
        assert!(focus_checked(
            "not",
            &blocked,
            || vec![safe.clone()],
            |_| Some(WindowInfo {
                pid: 7,
                ..safe.clone()
            }),
            |_| panic!("焦点目标被替换"),
        )
        .is_err());
        let selected = focus_checked(
            "not",
            &blocked,
            || vec![safe.clone()],
            |w| Some(w.clone()),
            |_| {},
        )
        .unwrap()
        .unwrap();
        assert_eq!(selected.hwnd, safe.hwnd);
    }

    #[test]
    fn test_background_enter_partial_success_reporting() {
        // 两次 PostMessageW 均成功 -> FullSuccess
        assert!(matches!(
            classify_background_enter_result(3, "搜索框", true, true, true),
            BackgroundSetValueOutcome::FullSuccess(_)
        ));

        // 文本已写入但 WM_KEYUP 失败 -> 必须返回 PartialTextOnly 而非 FullSuccess/NotSupported
        match classify_background_enter_result(3, "搜索框", true, true, false) {
            BackgroundSetValueOutcome::PartialTextOnly {
                keydown_ok,
                keyup_ok,
                message,
            } => {
                assert!(keydown_ok);
                assert!(!keyup_ok);
                assert!(message.contains("部分成功"));
            }
            other => panic!("expected PartialTextOnly, got {other:?}"),
        }

        // 文本已写入但无 HWND -> 同样必须返回 PartialTextOnly，防止上层误以为完全失败而重复写入
        match classify_background_enter_result(3, "搜索框", false, false, false) {
            BackgroundSetValueOutcome::PartialTextOnly {
                keydown_ok,
                keyup_ok,
                message,
            } => {
                assert!(!keydown_ok);
                assert!(!keyup_ok);
                assert!(message.contains("HWND"));
            }
            other => panic!("expected PartialTextOnly, got {other:?}"),
        }
    }

    #[test]
    fn test_d04_fuzzy_find_blocks_extra_business_semantics_and_ambiguity() {
        let mk = |id: u32, name: &str| UiElement {
            id,
            control_type: "Button".into(),
            name: name.into(),
            automation_id: String::new(),
            value: String::new(),
            rect: Rect::new(10, 10, 80, 30),
            is_enabled: true,
            is_offscreen: false,
        };

        // 界面只有“保存并关闭”和“保存并发送”时，找“保存”必须返回 None（严禁误点带额外业务语义的按钮）
        let extra_semantics = vec![mk(1, "保存并关闭"), mk(2, "保存并发送")];
        assert!(fuzzy_find_element(&extra_semantics, "保存").is_none());

        // 即使只有一个“保存并关闭”，也绝不能匹配“保存”
        let single_extra = vec![mk(1, "保存并关闭")];
        assert!(fuzzy_find_element(&single_extra, "保存").is_none());

        // 带语义括号说明的按钮（如“保存 (覆盖原文件)”）也不能匹配“保存”
        let semantic_paren = vec![mk(1, "保存 (覆盖原文件)")];
        assert!(fuzzy_find_element(&semantic_paren, "保存").is_none());

        // 纯快捷键/助记符/省略号装饰且唯一命中时允许匹配
        let hotkey_deco = vec![mk(1, "保存 (Ctrl+S)"), mk(2, "保存并发送")];
        assert_eq!(fuzzy_find_element(&hotkey_deco, "保存").map(|e| e.id), Some(1));

        let mnemonic_deco = vec![mk(3, "&Save..."), mk(4, "Save & Exit")];
        assert_eq!(fuzzy_find_element(&mnemonic_deco, "Save").map(|e| e.id), Some(3));

        // 同名歧义（两个“保存”）必须返回 None
        let ambiguous = vec![mk(5, "保存"), mk(6, "保存")];
        assert!(fuzzy_find_element(&ambiguous, "保存").is_none());

        // 精确唯一命中优先于其他按钮
        let exact_win = vec![mk(7, "保存"), mk(8, "保存并关闭")];
        assert_eq!(fuzzy_find_element(&exact_win, "保存").map(|e| e.id), Some(7));
    }
}
