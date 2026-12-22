#[cfg(windows)]
use crate::dpi;
use crate::guard::AbortSignal;
use crate::types::MouseButton;
use anyhow::{anyhow, Result};
#[cfg(windows)]
use std::time::Duration;

/// 获取当前物理鼠标指针位置
pub fn get_cursor_pos() -> (i32, i32) {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_ok() {
            return (pt.x, pt.y);
        }
    }
    #[cfg(windows)]
    { (0,0) }
    #[cfg(target_os="macos")]
    crate::macos::call("cursor",serde_json::json!({})).unwrap_or_default()
}

/// 平滑移动鼠标到物理坐标（过程可被底层急停信号毫秒级打断）
pub fn move_mouse_smooth(x: i32, y: i32, duration_ms: u64, abort: &AbortSignal) -> Result<()> {
    if abort.is_aborted() {
        return Err(anyhow!("操作已被用户急停中止"));
    }
    #[cfg(target_os="macos")]
    { crate::macos::input(serde_json::json!({"op":"move","x":x,"y":y,"ms":duration_ms}),abort) }
    #[cfg(windows)]
    {
    if duration_ms == 0 {
        send_mouse_abs(x, y, 0, 0)?;
        return Ok(());
    }
    let (sx, sy) = get_cursor_pos();
    let steps = (duration_ms / 12).clamp(3, 18);
    let step_delay = Duration::from_millis((duration_ms / steps).max(4));
    for i in 1..=steps {
        if abort.is_aborted() {
            return Err(anyhow!("鼠标移动途中已被用户急停中止"));
        }
        let t = i as f32 / steps as f32;
        // ease-out cubic：起手快、落点稳，手感丝滑
        let ease = 1.0 - (1.0 - t).powi(3);
        let nx = sx + ((x - sx) as f32 * ease).round() as i32;
        let ny = sy + ((y - sy) as f32 * ease).round() as i32;
        send_mouse_abs(nx, ny, 0, 0)?;
        std::thread::sleep(step_delay);
    }
    Ok(())
    }
}

/// 点击物理屏幕坐标
pub fn click_at(
    x: i32,
    y: i32,
    button: MouseButton,
    double: bool,
    move_ms: u64,
    abort: &AbortSignal,
) -> Result<()> {
    move_mouse_smooth(x, y, move_ms, abort)?;
    if abort.is_aborted() {
        return Err(anyhow!("操作已被用户急停中止"));
    }
    #[cfg(windows)]
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
            MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
        };
        let (down, up) = match button {
            MouseButton::Left => (MOUSEEVENTF_LEFTDOWN.0, MOUSEEVENTF_LEFTUP.0),
            MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN.0, MOUSEEVENTF_RIGHTUP.0),
            MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN.0, MOUSEEVENTF_MIDDLEUP.0),
        };
        let clicks = if double { 2 } else { 1 };
        for i in 0..clicks {
            if abort.is_aborted() {
                return Err(anyhow!("操作已被用户急停中止"));
            }
            send_mouse_abs(x, y, down, 0)?;
            std::thread::sleep(Duration::from_millis(18));
            send_mouse_abs(x, y, up, 0)?;
            if i + 1 < clicks {
                std::thread::sleep(Duration::from_millis(45));
            }
        }
        Ok(())
    }

    #[cfg(target_os="macos")]
    crate::macos::input(serde_json::json!({"op":"click","x":x,"y":y,"button":button,"double":double}),abort)
}

/// 拖拽操作
pub fn drag_abs(
    from_x: i32,
    from_y: i32,
    to_x: i32,
    to_y: i32,
    move_ms: u64,
    abort: &AbortSignal,
) -> Result<()> {
    move_mouse_smooth(from_x, from_y, move_ms, abort)?;
    #[cfg(windows)]
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        };
        send_mouse_abs(from_x, from_y, MOUSEEVENTF_LEFTDOWN.0, 0)?;
        std::thread::sleep(Duration::from_millis(35));
        let drag_res = move_mouse_smooth(to_x, to_y, move_ms.max(120), abort);
        let _ = send_mouse_abs(to_x, to_y, MOUSEEVENTF_LEFTUP.0, 0);
        drag_res
    }

    #[cfg(target_os="macos")]
    crate::macos::input(serde_json::json!({"op":"drag","x":to_x,"y":to_y,"ms":move_ms.max(120)}),abort)
}

/// 鼠标滚轮（正值向上、负值向下，单位为格数，内部乘以 WHEEL_DELTA=120）
pub fn scroll(delta_notches: i32, at: Option<(i32, i32)>, move_ms: u64, abort: &AbortSignal) -> Result<()> {
    if let Some((x, y)) = at {
        move_mouse_smooth(x, y, move_ms, abort)?;
    }
    if abort.is_aborted() {
        return Err(anyhow!("操作已被用户急停中止"));
    }
    #[cfg(windows)]
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_WHEEL;
        let wheel_data = (delta_notches * 120) as u32;
        send_mouse_relative(MOUSEEVENTF_WHEEL.0, wheel_data)
    }

    #[cfg(target_os="macos")]
    crate::macos::input(serde_json::json!({"op":"scroll","delta":delta_notches}),abort)
}

/// 注入 Unicode 文本（完美支持中文/英文/Emoji，不受当前系统输入法影响）
/// 默认全量采用纯 SendInput Unicode 分块直输，完全不触碰系统共享剪贴板，彻底消除外部复制竞态
pub fn type_unicode_text(
    text: &str,
    clear_first: bool,
    press_enter: bool,
    abort: &AbortSignal,
) -> Result<()> {
    type_unicode_text_with_options(text, clear_first, press_enter, false, 240, abort)
}

/// 兼容旧调用签名（默认禁用共享剪贴板路径，走纯 SendInput Unicode 精确输入）
pub fn type_unicode_text_with_restore_delay(
    text: &str,
    clear_first: bool,
    press_enter: bool,
    clipboard_restore_delay_ms: u64,
    abort: &AbortSignal,
) -> Result<()> {
    type_unicode_text_with_options(
        text,
        clear_first,
        press_enter,
        false,
        clipboard_restore_delay_ms,
        abort,
    )
}

/// 完整可控的 Unicode 文本注入：
/// - `prefer_clipboard_paste = false`（默认推荐）：直接走纯 `SendInput` Unicode 分块注入，零剪贴板竞态、零用户剪贴板干扰；
/// - `prefer_clipboard_paste = true` 且长文本（>24字）：启用带三段 `GetClipboardSequenceNumber` 独占锁校验与无截断保护的剪贴板粘贴，
///   任一阶段检测到富文本/超长文本/外部复制均自动降级为 `SendInput` Unicode 精确输入。
pub fn type_unicode_text_with_options(
    text: &str,
    clear_first: bool,
    press_enter: bool,
    prefer_clipboard_paste: bool,
    clipboard_restore_delay_ms: u64,
    abort: &AbortSignal,
) -> Result<()> {
    if abort.is_aborted() {
        return Err(anyhow!("操作已被用户急停中止"));
    }
    #[cfg(windows)]
    if clear_first {
        send_hotkey(&["ctrl".to_string(), "a".to_string()], abort)?;
        std::thread::sleep(Duration::from_millis(30));
        send_hotkey(&["backspace".to_string()], abort)?;
        std::thread::sleep(Duration::from_millis(30));
    }

    #[cfg(windows)]
    {
        // 默认不触碰系统共享剪贴板，彻底消除“检查序列号 -> 外部并发复制 -> Ctrl+V 贴错内容”的跨进程竞态；
        // 仅当用户显式开启 prefer_clipboard_paste 且文本 > 24 字时，才尝试带三段序列号保护的剪贴板粘贴
        let pre_state = if prefer_clipboard_paste && text.chars().count() > 24 {
            inspect_clipboard_for_paste()
        } else {
            ClipboardPreState::UnsafeToOverwrite
        };

        match pre_state {
            ClipboardPreState::Empty { seq: seq_at_inspect }
            | ClipboardPreState::PlainTextOnly {
                seq: seq_at_inspect,
                ..
            } => {
                // 阶段 A：在 OpenClipboard 独占锁内校验自备份以来无外部复制后才写入（否则放弃剪贴板，绝不覆盖用户新复制！）
                let Some(seq_after_write) = set_clipboard_text_if_unchanged(seq_at_inspect, text)?
                else {
                    tracing::info!(
                        "剪贴板备份后、写入前检测到外部复制 (expected_seq={seq_at_inspect})，放弃剪贴板路径改用 SendInput"
                    );
                    send_unicode_via_sendinput(text, abort)?;
                    if press_enter {
                        std::thread::sleep(Duration::from_millis(35));
                        send_hotkey(&["enter".to_string()], abort)?;
                    }
                    return Ok(());
                };

                std::thread::sleep(Duration::from_millis(25));

                // 阶段 B：发送 Ctrl+V 前再次校验序列号，防写入后、粘贴前用户复制导致把用户新内容误贴进目标框！
                let seq_before_paste = get_clipboard_sequence_number();
                if !should_proceed_with_paste(seq_after_write, seq_before_paste) {
                    tracing::info!(
                        "临时写入后、Ctrl+V 前检测到外部复制 (seq {} -> {})，放弃粘贴且保留用户新剪贴板，改用 SendInput 精确输入",
                        seq_after_write,
                        seq_before_paste
                    );
                    send_unicode_via_sendinput(text, abort)?;
                } else {
                    let paste_res = send_hotkey(&["ctrl".to_string(), "v".to_string()], abort);
                    let wait_ms = clipboard_restore_delay_ms.max(80);
                    std::thread::sleep(Duration::from_millis(wait_ms));

                    // 阶段 C：在 OpenClipboard 独占锁内复核 GetClipboardSequenceNumber 并原子还原，
                    // 彻底消除 Check-Then-Act 并发竞态！
                    let prev_opt = match &pre_state {
                        ClipboardPreState::PlainTextOnly { text: prev, .. } => Some(prev.as_str()),
                        ClipboardPreState::Empty { .. } | ClipboardPreState::UnsafeToOverwrite => {
                            None
                        }
                    };
                    match restore_clipboard_if_unchanged(seq_after_write, prev_opt) {
                        Ok(false) => {
                            tracing::info!(
                                "粘贴等待期间检测到外部更新了剪贴板 (expected_seq={seq_after_write})，已保留用户最新内容"
                            );
                        }
                        Ok(true) => {}
                        Err(err) => {
                            tracing::debug!("剪贴板原子还原未完成: {err}");
                        }
                    }
                    paste_res?;
                }
            }
            ClipboardPreState::UnsafeToOverwrite => {
                send_unicode_via_sendinput(text, abort)?;
            }
        }

        if press_enter {
            std::thread::sleep(Duration::from_millis(35));
            send_hotkey(&["enter".to_string()], abort)?;
        }
        Ok(())
    }

    #[cfg(target_os="macos")]
    { let _=(prefer_clipboard_paste,clipboard_restore_delay_ms); crate::macos::input(serde_json::json!({"op":"text","text":text,"clear":clear_first,"enter":press_enter}),abort) }
}

/// 剪贴板粘贴前的格式安全状态分类（附带在 OpenClipboard 锁内采样的序列号，供写入前防外部复制校验）
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(windows)]
pub(crate) enum ClipboardPreState {
    Empty { seq: u32 },
    PlainTextOnly { text: String, seq: u32 },
    /// 包含富文本(HTML/RTF)、图片、文件等非纯文本格式，超长/缺 NUL 畸形文本，或打开/读取失败：严禁覆写剪贴板
    UnsafeToOverwrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(any(windows,test))]
pub(crate) enum ClipboardFormatKind {
    Empty,
    PlainTextOnly,
    RichOrBinary,
}

/// 根据剪贴板格式 ID 集合判断是否仅含 Windows 纯文本合成格式：
/// CF_TEXT(1) / CF_OEMTEXT(7) / CF_UNICODETEXT(13) / CF_LOCALE(16)
/// 出现任何其他格式（如 HTML Format / RTF / CF_DIB / CF_HDROP 等）一律判为 RichOrBinary，禁止覆盖剪贴板！
#[cfg(any(windows,test))]
pub(crate) fn classify_clipboard_formats(formats: &[u32]) -> ClipboardFormatKind {
    if formats.is_empty() {
        return ClipboardFormatKind::Empty;
    }
    let has_unicode = formats.contains(&13);
    let all_plain_text = formats
        .iter()
        .all(|&fmt| matches!(fmt, 1 | 7 | 13 | 16));
    if has_unicode && all_plain_text {
        ClipboardFormatKind::PlainTextOnly
    } else {
        ClipboardFormatKind::RichOrBinary
    }
}

/// 允许通过剪贴板备份还原的最大 UTF-16 单元数；超出上限时绝不截断备份，而是直接放弃剪贴板路径改走 SendInput
#[cfg(windows)]
pub(crate) const MAX_BACKUP_CLIPBOARD_U16: usize = 1_000_000;

/// 严格解析 NUL 终止的 UTF-16 剪贴板缓冲区：
/// 必须在 `0..=max_u16` 范围内找到明确的 NUL 终止符（0x0000）；
/// 缺少 NUL 终止符（哪怕是短缓冲区）或长度超出上限一律返回 `None`，绝不截断或误读未终止脏内存！
#[cfg(any(windows,test))]
pub(crate) fn extract_untruncated_utf16_backup(units: &[u16], max_u16: usize) -> Option<String> {
    let pos = units.iter().position(|&u| u == 0)?;
    if pos > max_u16 {
        return None;
    }
    Some(String::from_utf16_lossy(&units[..pos]))
}

/// 判断写入前 / Ctrl+V 前 / 还原前剪贴板是否未被外部修改（序列号非 0 且严格一致）
#[cfg(any(windows,test))]
pub(crate) fn should_restore_clipboard(expected_seq: u32, seq_now: u32) -> bool {
    expected_seq != 0 && expected_seq == seq_now
}

/// 判断写入后、发送 Ctrl+V 前剪贴板是否仍为我们刚刚写入的内容（防止外部复制后贴成错误文本）
#[cfg(any(windows,test))]
pub(crate) fn should_proceed_with_paste(seq_after_write: u32, seq_before_paste: u32) -> bool {
    should_restore_clipboard(seq_after_write, seq_before_paste)
}

#[cfg(windows)]
fn get_clipboard_sequence_number() -> u32 {
    use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
    unsafe { GetClipboardSequenceNumber() }
}

/// 在单次 OpenClipboard 原子锁内检查全部格式、无截断读取 NUL 终止纯文本并记录序列号；
/// 遇到混合富文本、超长文本（> MAX_BACKUP_CLIPBOARD_U16）、缺少 NUL 的畸形缓冲或打开/读取失败，一律保守返回 UnsafeToOverwrite！
#[cfg(windows)]
fn inspect_clipboard_for_paste() -> ClipboardPreState {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EnumClipboardFormats, GetClipboardData, GetClipboardSequenceNumber,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    if open_clipboard_with_retry().is_err() {
        return ClipboardPreState::UnsafeToOverwrite;
    }

    let state = unsafe {
        let seq = GetClipboardSequenceNumber();
        if seq == 0 {
            let _ = CloseClipboard();
            return ClipboardPreState::UnsafeToOverwrite;
        }
        let mut formats = Vec::new();
        let mut cur = EnumClipboardFormats(0);
        while cur != 0 {
            formats.push(cur);
            cur = EnumClipboardFormats(cur);
        }

        match classify_clipboard_formats(&formats) {
            ClipboardFormatKind::Empty => ClipboardPreState::Empty { seq },
            ClipboardFormatKind::RichOrBinary => ClipboardPreState::UnsafeToOverwrite,
            ClipboardFormatKind::PlainTextOnly => {
                let Ok(handle) = GetClipboardData(13) else {
                    let _ = CloseClipboard();
                    return ClipboardPreState::UnsafeToOverwrite;
                };
                let hmem = HGLOBAL(handle.0);
                let total_u16 = GlobalSize(hmem) / std::mem::size_of::<u16>();
                if total_u16 == 0 {
                    // 空句柄缺少合法 NUL 终止符，保守放弃剪贴板路径
                    ClipboardPreState::UnsafeToOverwrite
                } else {
                    // 仅扫描最多 MAX_BACKUP_CLIPBOARD_U16 + 1 个 u16；若在此范围内未见到 NUL 终止符，
                    // 说明缓冲超长或畸形缺 NUL，直接放弃剪贴板路径（绝不截断或误读！）
                    let scan_limit = total_u16.min(MAX_BACKUP_CLIPBOARD_U16 + 1);
                    let ptr = GlobalLock(hmem) as *const u16;
                    if ptr.is_null() {
                        ClipboardPreState::UnsafeToOverwrite
                    } else {
                        let slice = std::slice::from_raw_parts(ptr, scan_limit);
                        let parsed = extract_untruncated_utf16_backup(slice, MAX_BACKUP_CLIPBOARD_U16);
                        let _ = GlobalUnlock(hmem);
                        match parsed {
                            Some(text) => ClipboardPreState::PlainTextOnly { text, seq },
                            None => ClipboardPreState::UnsafeToOverwrite,
                        }
                    }
                }
            }
        }
    };
    unsafe {
        let _ = CloseClipboard();
    }
    state
}

/// 分块 SendInput Unicode 注入：
/// - 将 `\r\n` / `\n` 转为真实 `VK_RETURN`、`\t` 转为真实 `VK_TAB`，避免 Win32/Electron 输入框吞掉换行符
/// - 每 64 字符检查一次急停信号，长文本也可毫秒级中断且不碰剪贴板
#[cfg(windows)]
fn send_unicode_via_sendinput(text: &str, abort: &AbortSignal) -> Result<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
        KEYEVENTF_UNICODE, VIRTUAL_KEY,
    };

    let normalized = text.replace("\r\n", "\n");
    let mut chunk: Vec<INPUT> = Vec::with_capacity(128);

    let flush = |buf: &mut Vec<INPUT>, abort: &AbortSignal| -> Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        if abort.is_aborted() {
            return Err(anyhow!("操作已被用户急停中止"));
        }
        unsafe {
            let sent = SendInput(buf, std::mem::size_of::<INPUT>() as i32);
            if sent == 0 {
                return Err(anyhow!("SendInput 文本输入失败"));
            }
        }
        buf.clear();
        Ok(())
    };

    let mut utf16_buf = [0u16; 2];
    for ch in normalized.chars() {
        match ch {
            '\n' | '\r' => {
                // VK_RETURN = 0x0D
                chunk.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0x0D),
                            wScan: 0,
                            dwFlags: KEYBD_EVENT_FLAGS(0),
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
                chunk.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0x0D),
                            wScan: 0,
                            dwFlags: KEYEVENTF_KEYUP,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
            }
            '\t' => {
                // VK_TAB = 0x09
                chunk.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0x09),
                            wScan: 0,
                            dwFlags: KEYBD_EVENT_FLAGS(0),
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
                chunk.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0x09),
                            wScan: 0,
                            dwFlags: KEYEVENTF_KEYUP,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
            }
            _ => {
                for unit in ch.encode_utf16(&mut utf16_buf).iter().copied() {
                    chunk.push(INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: Default::default(),
                                wScan: unit,
                                dwFlags: KEYEVENTF_UNICODE,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    });
                    chunk.push(INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: Default::default(),
                                wScan: unit,
                                dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    });
                }
            }
        }
        if chunk.len() >= 128 {
            flush(&mut chunk, abort)?;
        }
    }
    flush(&mut chunk, abort)
}

/// 发送组合键，例如 ["ctrl", "c"]、["win", "r"]、["alt", "tab"]
pub fn send_hotkey(keys: &[String], abort: &AbortSignal) -> Result<()> {
    if abort.is_aborted() {
        return Err(anyhow!("操作已被用户急停中止"));
    }
    if keys.is_empty() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
            KEYEVENTF_KEYUP, VIRTUAL_KEY,
        };

        let mut vks = Vec::with_capacity(keys.len());
        for k in keys {
            let vk = parse_vk(k).ok_or_else(|| anyhow!("无法识别的按键名称: {k}"))?;
            vks.push(VIRTUAL_KEY(vk));
        }

        let mut inputs = Vec::with_capacity(vks.len() * 2);
        for &vk in &vks {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: 0,
                        dwFlags: KEYBD_EVENT_FLAGS(0),
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        for &vk in vks.iter().rev() {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: 0,
                        dwFlags: KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }

        unsafe {
            let sent = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
            if sent == 0 {
                return Err(anyhow!("SendInput 发送快捷键失败"));
            }
        }
        Ok(())
    }

    #[cfg(target_os="macos")]
    crate::macos::input(serde_json::json!({"op":"keys","keys":keys}),abort)
}

#[cfg(windows)]
fn open_clipboard_with_retry() -> Result<()> {
    use windows::Win32::System::DataExchange::OpenClipboard;
    for attempt in 0..5 {
        let res = unsafe { OpenClipboard(None) };
        if res.is_ok() {
            return Ok(());
        }
        if attempt < 4 {
            std::thread::sleep(Duration::from_millis(15));
        } else {
            res?;
        }
    }
    Ok(())
}

/// 在单次 OpenClipboard 独占锁内校验序列号仍等于 `expected_seq` 后才写入文本并返回新序列号；
/// 若备份后、写入前已被外部用户复制修改，则不调用 EmptyClipboard，直接返回 Ok(None) 保护用户新剪贴板！
#[cfg(windows)]
fn set_clipboard_text_if_unchanged(expected_seq: u32, text: &str) -> Result<Option<u32>> {
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardSequenceNumber, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    unsafe {
        let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = utf16.len() * std::mem::size_of::<u16>();

        open_clipboard_with_retry()?;
        let res = (|| -> Result<Option<u32>> {
            let seq_now = GetClipboardSequenceNumber();
            if !should_restore_clipboard(expected_seq, seq_now) {
                return Ok(None);
            }
            EmptyClipboard()?;
            let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, bytes)?;
            let ptr = GlobalLock(hmem);
            if ptr.is_null() {
                let _ = GlobalFree(hmem);
                return Err(anyhow!("GlobalLock 失败"));
            }
            std::ptr::copy_nonoverlapping(utf16.as_ptr() as *const u8, ptr as *mut u8, bytes);
            let _ = GlobalUnlock(hmem);
            if let Err(err) = SetClipboardData(13, HANDLE(hmem.0)) {
                let _ = GlobalFree(hmem);
                return Err(err.into());
            }
            Ok(Some(GetClipboardSequenceNumber()))
        })();
        let _ = CloseClipboard();
        res
    }
}

/// 在单次 OpenClipboard 独占锁内写入文本并立即返回写入后的序列号（零外部并发改写观测缝隙）
#[cfg(windows)]
fn set_clipboard_text_returning_seq(text: &str) -> Result<u32> {
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardSequenceNumber, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    unsafe {
        let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = utf16.len() * std::mem::size_of::<u16>();

        open_clipboard_with_retry()?;
        let res = (|| -> Result<u32> {
            EmptyClipboard()?;
            let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, bytes)?;
            let ptr = GlobalLock(hmem);
            if ptr.is_null() {
                let _ = GlobalFree(hmem);
                return Err(anyhow!("GlobalLock 失败"));
            }
            std::ptr::copy_nonoverlapping(utf16.as_ptr() as *const u8, ptr as *mut u8, bytes);
            let _ = GlobalUnlock(hmem);
            if let Err(err) = SetClipboardData(13, HANDLE(hmem.0)) {
                let _ = GlobalFree(hmem);
                return Err(err.into());
            }
            Ok(GetClipboardSequenceNumber())
        })();
        let _ = CloseClipboard();
        res
    }
}

/// 在单次 OpenClipboard 独占锁内同时执行“校验 GetClipboardSequenceNumber + 还原/清空”：
/// 彻底关闭检查序列号与覆写之间的并发竞态，若用户在此之前已复制新内容则返回 Ok(false) 绝不覆盖！
#[cfg(windows)]
fn restore_clipboard_if_unchanged(expected_seq: u32, prev_text: Option<&str>) -> Result<bool> {
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardSequenceNumber, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    unsafe {
        open_clipboard_with_retry()?;
        let res = (|| -> Result<bool> {
            let seq_now = GetClipboardSequenceNumber();
            if !should_restore_clipboard(expected_seq, seq_now) {
                return Ok(false);
            }
            EmptyClipboard()?;
            if let Some(prev) = prev_text {
                let utf16: Vec<u16> = prev.encode_utf16().chain(std::iter::once(0)).collect();
                let bytes = utf16.len() * std::mem::size_of::<u16>();
                let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, bytes)?;
                let ptr = GlobalLock(hmem);
                if ptr.is_null() {
                    let _ = GlobalFree(hmem);
                    return Err(anyhow!("GlobalLock 失败"));
                }
                std::ptr::copy_nonoverlapping(utf16.as_ptr() as *const u8, ptr as *mut u8, bytes);
                let _ = GlobalUnlock(hmem);
                if let Err(err) = SetClipboardData(13, HANDLE(hmem.0)) {
                    let _ = GlobalFree(hmem);
                    return Err(err.into());
                }
            }
            Ok(true)
        })();
        let _ = CloseClipboard();
        res
    }
}

/// 写入 Windows 系统剪贴板（CF_UNICODETEXT）：带重试机制与失败路径 GlobalFree 零内存泄漏
pub fn set_clipboard_text(text: &str) -> Result<()> {
    #[cfg(windows)]
    {
        set_clipboard_text_returning_seq(text).map(|_| ())
    }

    #[cfg(target_os="macos")]
    crate::macos::call("copy",serde_json::json!({"text":text}))
}

/// 读取 Windows 系统剪贴板文本（带短间隔重试防进程瞬间占用）
pub fn get_clipboard_text() -> Result<String> {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::HGLOBAL;
        use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData};
        use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

        open_clipboard_with_retry()?;
        let res = (|| -> Result<String> {
            let handle = GetClipboardData(13)?; // CF_UNICODETEXT
            let hmem = HGLOBAL(handle.0);
            let max_u16 = (GlobalSize(hmem) / std::mem::size_of::<u16>()).min(1_000_000);
            if max_u16 == 0 {
                return Ok(String::new());
            }
            let ptr = GlobalLock(hmem) as *const u16;
            if ptr.is_null() {
                return Ok(String::new());
            }
            let mut len = 0usize;
            while len < max_u16 && *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let s = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(hmem);
            Ok(s)
        })();
        let _ = CloseClipboard();
        res
    }

    #[cfg(target_os="macos")]
    crate::macos::call("pasteboard",serde_json::json!({}))
}

#[cfg(windows)]
fn send_mouse_abs(x: i32, y: i32, extra_flags: u32, mouse_data: u32) -> Result<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, MOUSE_EVENT_FLAGS,
    };

    let geom = dpi::get_screen_geometry();
    let (ax, ay) = dpi::screen_to_sendinput_abs(x, y, geom.virtual_rect);
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: ax,
                dy: ay,
                mouseData: mouse_data,
                dwFlags: MOUSE_EVENT_FLAGS(
                    MOUSEEVENTF_MOVE.0 | MOUSEEVENTF_ABSOLUTE.0 | MOUSEEVENTF_VIRTUALDESK.0 | extra_flags,
                ),
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        if SendInput(&[input], std::mem::size_of::<INPUT>() as i32) == 0 {
            return Err(anyhow!("SendInput 鼠标操作失败"));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn send_mouse_relative(flags: u32, mouse_data: u32) -> Result<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEINPUT, MOUSE_EVENT_FLAGS,
    };
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: mouse_data,
                dwFlags: MOUSE_EVENT_FLAGS(flags),
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        if SendInput(&[input], std::mem::size_of::<INPUT>() as i32) == 0 {
            return Err(anyhow!("SendInput 滚轮操作失败"));
        }
    }
    Ok(())
}

/// 常用按键名转 Windows 虚拟键码
pub fn parse_vk(key: &str) -> Option<u16> {
    let k = key.trim().to_lowercase();
    if k.len() == 1 {
        let b = k.as_bytes()[0];
        if b.is_ascii_lowercase() {
            return Some((b - b'a' + 0x41) as u16);
        }
        if b.is_ascii_digit() {
            return Some(b as u16);
        }
    }
    Some(match k.as_str() {
        "ctrl" | "control" | "lctrl" => 0x11,
        "alt" | "menu" | "lalt" => 0x12,
        "shift" | "lshift" => 0x10,
        "win" | "lwin" | "meta" | "super" | "cmd" => 0x5B,
        "enter" | "return" => 0x0D,
        "tab" => 0x09,
        "esc" | "escape" => 0x1B,
        "space" => 0x20,
        "backspace" | "bs" => 0x08,
        "delete" | "del" => 0x2E,
        "insert" | "ins" => 0x2D,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "f1" => 0x70,
        "f2" => 0x71,
        "f3" => 0x72,
        "f4" => 0x73,
        "f5" => 0x74,
        "f6" => 0x75,
        "f7" => 0x76,
        "f8" => 0x77,
        "f9" => 0x78,
        "f10" => 0x79,
        "f11" => 0x7A,
        "f12" => 0x7B,
        "printscreen" | "prtsc" => 0x2C,
        "capslock" => 0x14,
        "-" | "minus" => 0xBD,
        "=" | "plus" | "equal" => 0xBB,
        "[" => 0xDB,
        "]" => 0xDD,
        ";" => 0xBA,
        "'" => 0xDE,
        "," => 0xBC,
        "." => 0xBE,
        "/" => 0xBF,
        "\\" => 0xDC,
        "`" => 0xC0,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_vk() {
        assert_eq!(parse_vk("ctrl"), Some(0x11));
        assert_eq!(parse_vk("a"), Some(0x41));
        assert_eq!(parse_vk("F5"), Some(0x74));
        assert_eq!(parse_vk("enter"), Some(0x0D));
        assert_eq!(parse_vk("nonexistent_key"), None);
    }

    #[test]
    fn test_clipboard_rich_format_protection_and_external_copy_detection() {
        // 1. 空剪贴板 -> Empty
        assert_eq!(classify_clipboard_formats(&[]), ClipboardFormatKind::Empty);

        // 2. 纯文本（Windows 标准合成的 CF_UNICODETEXT / CF_TEXT / CF_OEMTEXT / CF_LOCALE）-> PlainTextOnly
        assert_eq!(
            classify_clipboard_formats(&[13, 1, 7, 16]),
            ClipboardFormatKind::PlainTextOnly
        );

        // 3. 富文本混合格式（同时包含 CF_UNICODETEXT=13 与 HTML Format=49380 / RTF=49381）-> 判为 RichOrBinary，禁止覆写
        assert_eq!(
            classify_clipboard_formats(&[13, 1, 49380, 49381]),
            ClipboardFormatKind::RichOrBinary
        );
        // 4. 图片/文件（CF_DIB=8 / CF_HDROP=15）-> RichOrBinary
        assert_eq!(
            classify_clipboard_formats(&[8, 2]),
            ClipboardFormatKind::RichOrBinary
        );
        assert_eq!(
            classify_clipboard_formats(&[15]),
            ClipboardFormatKind::RichOrBinary
        );

        // 5. 粘贴期间用户未修改剪贴板（序列号一致）-> 允许还原
        assert!(should_restore_clipboard(42, 42));
        // 6. 粘贴期间用户主动复制了新内容（序列号变化）-> 严禁还原旧内容覆盖用户新复制的数据
        assert!(!should_restore_clipboard(42, 43));
        // 7. 序列号无效（0）-> 保守拒绝还原
        assert!(!should_restore_clipboard(0, 0));

        // 8. C03 超长文本保护：1,000,001 字符绝不能被静默截断成 1,000,000，必须返回 None 放弃剪贴板路径
        let exact_limit: Vec<u16> = std::iter::repeat_n(b'A' as u16, 10)
            .chain(std::iter::once(0))
            .collect();
        assert_eq!(
            extract_untruncated_utf16_backup(&exact_limit, 10).as_deref(),
            Some("AAAAAAAAAA")
        );
        let over_limit: Vec<u16> = std::iter::repeat_n(b'A' as u16, 11)
            .chain(std::iter::once(0))
            .collect();
        assert_eq!(extract_untruncated_utf16_backup(&over_limit, 10), None);
        let no_nul_over: Vec<u16> = vec![b'B' as u16; 11];
        assert_eq!(extract_untruncated_utf16_backup(&no_nul_over, 10), None);

        // 9. 短 UTF-16 缓冲区缺少 NUL 终止符也必须拒绝（防畸形/截断内存误备份）
        let short_no_nul: Vec<u16> = vec![b'A' as u16, b'B' as u16];
        assert_eq!(extract_untruncated_utf16_backup(&short_no_nul, 10), None);
        // 含 NUL 的空字符串则是合法的
        assert_eq!(extract_untruncated_utf16_backup(&[0], 10).as_deref(), Some(""));

        // 10. 临时写入后、Ctrl+V 前发生外部复制时必须放弃 Ctrl+V 粘贴（防误贴用户新内容）
        assert!(should_proceed_with_paste(10, 10));
        assert!(!should_proceed_with_paste(10, 11));
        assert!(!should_proceed_with_paste(0, 0));
    }
}
