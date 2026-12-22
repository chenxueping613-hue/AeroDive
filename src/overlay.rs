use crate::types::{Rect, RunMode};
use crate::i18n as ui;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillState {
    Idle,
    Listening,
    Thinking,
    Acting,
    Guide,
    Aborted,
}

#[derive(Debug, Clone)]
pub struct HighlightBox {
    pub rect: Rect,
    pub label: String,
    pub expires_at: Instant,
}

#[derive(Debug, Clone)]
struct OverlayShared {
    status_text: String,
    mode: RunMode,
    state: PillState,
    highlight: Option<HighlightBox>,
}

/// 纯 Win32 原生超轻量透明顶置悬浮层（零 Electron、点击穿透、原生支持微软雅黑中文）
/// - 顶部状态胶囊：实时显示模式、状态圆点与当前动作
/// - 屏幕荧光高亮层：在 Guide 模式或点击预览时，直接在真实桌面画出高亮框与中文气泡
/// - 严格遵循 Win32 GDI 生命周期：字体缓存复用，每个 Brush/Pen 均先恢复旧对象再 DeleteObject，零句柄泄漏
#[derive(Clone)]
pub struct NativeOverlay {
    enabled: bool,
    shared: Arc<Mutex<OverlayShared>>,
    #[cfg(windows)]
    hwnd: Arc<Mutex<Option<isize>>>,
}

impl NativeOverlay {
    pub fn start(enabled: bool, initial_mode: RunMode) -> Self {
        let shared = Arc::new(Mutex::new(OverlayShared {
            status_text: ui::READY.get().to_string(),
            mode: initial_mode,
            state: PillState::Idle,
            highlight: None,
        }));

        #[cfg(windows)]
        let hwnd_holder = Arc::new(Mutex::new(None));

        if enabled {
            #[cfg(windows)]
            {
                let shared_bg = Arc::clone(&shared);
                let hwnd_bg = Arc::clone(&hwnd_holder);
                let _ = std::thread::Builder::new()
                    .name("aerodive-overlay".into())
                    .spawn(move || {
                        if let Err(err) = run_win32_overlay_loop(shared_bg, hwnd_bg) {
                            tracing::debug!("原生悬浮层退出: {err}");
                        }
                    });
            }
        }

        Self {
            enabled,
            shared,
            #[cfg(windows)]
            hwnd: hwnd_holder,
        }
    }

    pub fn set_status(&self, state: PillState, mode: RunMode, text: impl Into<String>) {
        if !self.enabled {
            return;
        }
        if let Ok(mut guard) = self.shared.lock() {
            guard.state = state;
            guard.mode = mode;
            guard.status_text = text.into();
        }
        self.request_repaint();
    }

    pub fn highlight(&self, rect: Rect, label: impl Into<String>, duration_ms: u64) {
        if !self.enabled {
            return;
        }
        let exp = Instant::now() + Duration::from_millis(duration_ms.max(400));
        if let Ok(mut guard) = self.shared.lock() {
            guard.highlight = Some(HighlightBox {
                rect,
                label: label.into(),
                expires_at: exp,
            });
        }
        self.request_repaint();
    }

    pub fn clear_highlight(&self) {
        if !self.enabled {
            return;
        }
        if let Ok(mut guard) = self.shared.lock() {
            guard.highlight = None;
        }
        self.request_repaint();
    }

    fn request_repaint(&self) {
        #[cfg(target_os="macos")]
        if let Ok(g)=self.shared.lock(){
            let mark=g.highlight.as_ref().map(|h|serde_json::json!({"rect":h.rect,"label":h.label,"ms":h.expires_at.saturating_duration_since(Instant::now()).as_millis()}));
            crate::macos::overlay(serde_json::json!({"text":format!("{} · {}",ui::mode(g.mode),g.status_text),"mark":mark}));
        }
        #[cfg(windows)]
        if let Ok(guard) = self.hwnd.lock() {
            if let Some(raw) = *guard {
                unsafe {
                    use windows::Win32::Foundation::HWND;
                    use windows::Win32::Graphics::Gdi::InvalidateRect;
                    let h = HWND(raw as *mut core::ffi::c_void);
                    let _ = InvalidateRect(h, None, true);
                }
            }
        }
    }
}

/// 弹出原生置顶审批确认对话框（支持键盘 Y/N 秒速决策）
/// 弹窗期间通过 RAII MouseAbortPauseGuard 自动暂缓物理鼠标急停，防止用户伸手点“是”触发急停自杀；
/// 弹窗关闭归零时自动以当前光标重新锚定。
pub fn confirm_native_dialog(title: &str, message: &str) -> bool {
    let _pause = crate::guard::pause_mouse_abort_guard();

    #[cfg(windows)]
    unsafe {
        use windows::core::PCWSTR;
        use windows::Win32::UI::WindowsAndMessaging::{
            MessageBoxW, IDYES, MB_ICONWARNING, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO,
        };
        let t: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        let m: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
        let ret = MessageBoxW(
            None,
            PCWSTR(m.as_ptr()),
            PCWSTR(t.as_ptr()),
            MB_YESNO | MB_ICONWARNING | MB_TOPMOST | MB_SETFOREGROUND,
        );
        ret == IDYES
    }

    #[cfg(target_os="macos")]
    crate::macos::call("confirm",serde_json::json!({"title":title,"message":message,"allow":ui::ALLOW.get(),"cancel":ui::CANCEL.get()})).unwrap_or(false)
}

/// 解析配置中的全局热键字符串（如 "Alt+Space" / "Ctrl+Shift+Space" / "Ctrl+Alt+D" / "Win+F9"）
/// 返回 (Win32 MOD 掩码含 MOD_NOREPEAT, 虚拟键码 VK)；非法时安全回退 Alt+Space
pub fn parse_hotkey_spec(spec: &str) -> (u32, u32) {
    const MOD_ALT_BIT: u32 = 0x0001;
    const MOD_CTRL_BIT: u32 = 0x0002;
    const MOD_SHIFT_BIT: u32 = 0x0004;
    const MOD_WIN_BIT: u32 = 0x0008;
    const MOD_NOREPEAT_BIT: u32 = 0x4000;

    let mut mods = MOD_NOREPEAT_BIT;
    let mut vk: Option<u32> = None;

    for raw in spec.split('+') {
        let tok = raw.trim().to_lowercase();
        if tok.is_empty() {
            continue;
        }
        match tok.as_str() {
            "alt" => mods |= MOD_ALT_BIT,
            "ctrl" | "control" => mods |= MOD_CTRL_BIT,
            "shift" => mods |= MOD_SHIFT_BIT,
            "win" | "super" | "meta" => mods |= MOD_WIN_BIT,
            other => {
                if let Some(code) = crate::input::parse_vk(other) {
                    vk = Some(code as u32);
                }
            }
        }
    }

    if let Some(code) = vk {
        if (mods & !MOD_NOREPEAT_BIT) == 0 {
            mods |= MOD_ALT_BIT;
        }
        (mods, code)
    } else {
        (MOD_ALT_BIT | MOD_NOREPEAT_BIT, 0x20)
    }
}

/// 等待配置的全局快捷键（如 overlay.hotkey = "Alt+Space"）触发一次唤醒
pub fn wait_for_hotkey(hotkey_spec: &str) -> anyhow::Result<()> {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
        };
        use windows::Win32::UI::WindowsAndMessaging::{GetMessageW, MSG, WM_HOTKEY};

        const HOTKEY_ID: i32 = 0xAE01;
        let (mods, vk) = parse_hotkey_spec(hotkey_spec);
        RegisterHotKey(None, HOTKEY_ID, HOT_KEY_MODIFIERS(mods), vk)?;
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_HOTKEY && msg.wParam.0 as i32 == HOTKEY_ID {
                break;
            }
        }
        let _ = UnregisterHotKey(None, HOTKEY_ID);
        Ok(())
    }

    #[cfg(target_os="macos")]
    crate::macos::call("wait",serde_json::json!({"hotkey":hotkey_spec}))
}

/// 顶部原生交互指挥条事件（零 Electron，按热键随处呼出、直接打字/语音/切模式/急停/中途纠偏）
#[derive(Debug, Clone)]
pub enum CommandBarEvent {
    SubmitText(String),
    TriggerVoice,
    CycleMode,
    Stop,
    Quit,
}

/// 启动纯 Win32 原生可交互顶部悬浮指挥条（独立消息循环线程）
/// - 按 `hotkey_spec`（默认 Alt+Space）随时显隐并聚焦输入框
/// - 指挥条可见时自动暂缓物理鼠标急停（防点按钮/纠偏误杀任务），关闭瞬间自动重新锚定
/// - 内置 [执行] [语音] [模式] [急停] 四个原生按钮
pub fn spawn_interactive_command_bar(
    hotkey_spec: &str,
    tx: tokio::sync::mpsc::UnboundedSender<CommandBarEvent>,
) {
    spawn_interactive_command_bar_with_handler(hotkey_spec, move |event| {
        let _ = tx.send(event);
    });
}

/// 在 UI 线程的入队点捕获急停代次和纠偏序号，回调只执行非阻塞操作。
pub fn spawn_interactive_command_bar_with_handler(
    hotkey_spec: &str,
    handler: impl Fn(CommandBarEvent) + Send + 'static,
) {
    #[cfg(windows)]
    {
        let spec = hotkey_spec.to_string();
        let _ = std::thread::Builder::new()
            .name("aerodive-cmdbar".into())
            .spawn(move || {
                CMD_HANDLER.set(Some(Box::new(handler)));
                if let Err(err) = run_win32_command_bar(&spec) {
                    emit(CommandBarEvent::Quit);
                    tracing::warn!("交互指挥条退出: {err}");
                }
            });
    }
    #[cfg(target_os="macos")]
    crate::macos::events("bar",serde_json::json!({"hotkey":hotkey_spec,"labels":[ui::RUN.get(),ui::VOICE.get(),ui::MODE.get(),ui::STOP.get(),ui::QUIT.get()]}),move |event|{
        use CommandBarEvent::*;
        match event.as_str(){
            "show"=>crate::guard::push_mouse_abort_pause(),
            "hide"=>crate::guard::pop_mouse_abort_pause(),
            "voice"=>handler(TriggerVoice),"stop"=>handler(Stop),"mode"=>handler(CycleMode),
            "exit"=>handler(Quit),
            _=>if let Some(s)=event.strip_prefix("submit:"){handler(SubmitText(s.into()))}
        }
    });
}

#[cfg(windows)]
type BarHandler = Box<dyn Fn(CommandBarEvent)>;
#[cfg(windows)]
thread_local! {
    static CMD_HANDLER: std::cell::RefCell<Option<BarHandler>> = const { std::cell::RefCell::new(None) };
}
#[cfg(windows)]
fn emit(event: CommandBarEvent) {
    CMD_HANDLER.with_borrow(|handler| {
        if let Some(dispatch) = handler {
            dispatch(event);
        }
    });
}

#[cfg(any(windows, test))]
fn should_submit_enter(key: usize, receiver: isize, focused: isize, edit: isize) -> bool {
    key == 0x0D && edit != 0 && receiver == edit && focused == edit
}

#[cfg(windows)]
static CMD_EDIT_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
#[cfg(windows)]
static CMD_BAR_FONT: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
#[cfg(windows)]
static CMD_BAR_VISIBLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(windows)]
fn set_bar_visible(bar: windows::Win32::Foundation::HWND, visible: bool) {
    use std::sync::atomic::Ordering;
    use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE, SW_SHOW};
    // 基于前态原子切换增减暂停计数，确保重复隐藏或弹窗叠加时绝不串扰计数
    let prev = CMD_BAR_VISIBLE.swap(visible, Ordering::SeqCst);
    if visible && !prev {
        crate::guard::push_mouse_abort_pause();
    } else if !visible && prev {
        crate::guard::pop_mouse_abort_pause();
    }
    unsafe {
        let _ = ShowWindow(bar, if visible { SW_SHOW } else { SW_HIDE });
    }
}

#[cfg(windows)]
fn run_win32_command_bar(hotkey_spec: &str) -> anyhow::Result<()> {
    use std::sync::atomic::Ordering;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{CreateFontW, DeleteObject, HGDIOBJ};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetFocus, RegisterHotKey, SetFocus, UnregisterHotKey, HOT_KEY_MODIFIERS,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetSystemMetrics, GetWindowTextLengthW, GetWindowTextW, PostQuitMessage, RegisterClassW,
        SendMessageW, SetForegroundWindow, SetWindowTextW, TranslateMessage, ES_AUTOHSCROLL, HMENU,
        MSG, SM_CXSCREEN, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_HOTKEY, WM_NCDESTROY, WM_SETFONT,
        WNDCLASSW, WS_BORDER, WS_CHILD, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_TABSTOP,
        WS_VISIBLE,
    };

    const HOTKEY_TOGGLE: i32 = 0xAE02;
    const ID_EDIT: isize = 101;
    const ID_BTN_SEND: isize = 102;
    const ID_BTN_VOICE: isize = 103;
    const ID_BTN_MODE: isize = 104;
    const ID_BTN_STOP: isize = 105;
    const ID_BTN_QUIT: isize = 106;

    unsafe fn submit_edit_and_hide(bar_hwnd: HWND) {
        let edit_raw = CMD_EDIT_HWND.load(Ordering::SeqCst);
        if edit_raw != 0 {
            let edit = HWND(edit_raw as *mut core::ffi::c_void);
            let len = GetWindowTextLengthW(edit);
            if len > 0 {
                let mut buf = vec![0u16; (len + 1) as usize];
                let read = GetWindowTextW(edit, &mut buf);
                let text = String::from_utf16_lossy(&buf[..read as usize]).trim().to_string();
                let empty: [u16; 1] = [0];
                let _ = SetWindowTextW(edit, PCWSTR(empty.as_ptr()));
                if !text.is_empty() {
                    emit(CommandBarEvent::SubmitText(text));
                }
            }
        }
        set_bar_visible(bar_hwnd, false);
    }

    unsafe extern "system" fn bar_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_HOTKEY => {
                if wparam.0 as i32 == HOTKEY_TOGGLE {
                    let was_vis = CMD_BAR_VISIBLE.load(Ordering::SeqCst);
                    if was_vis {
                        set_bar_visible(hwnd, false);
                    } else {
                        set_bar_visible(hwnd, true);
                        let _ = SetForegroundWindow(hwnd);
                        let edit_raw = CMD_EDIT_HWND.load(Ordering::SeqCst);
                        if edit_raw != 0 {
                            let _ = SetFocus(HWND(edit_raw as *mut core::ffi::c_void));
                        }
                    }
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                let ctrl_id = (wparam.0 & 0xFFFF) as isize;
                match ctrl_id {
                    ID_BTN_SEND => submit_edit_and_hide(hwnd),
                    ID_BTN_VOICE => {
                        set_bar_visible(hwnd, false);
                        emit(CommandBarEvent::TriggerVoice);
                    }
                    ID_BTN_MODE => emit(CommandBarEvent::CycleMode),
                    ID_BTN_STOP => {
                        set_bar_visible(hwnd, false);
                        emit(CommandBarEvent::Stop);
                    }
                    ID_BTN_QUIT => {
                        let _ = DestroyWindow(hwnd);
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                let _ = UnregisterHotKey(hwnd, HOTKEY_TOGGLE);
                CMD_EDIT_HWND.store(0, Ordering::SeqCst);
                if CMD_BAR_VISIBLE.swap(false, Ordering::SeqCst) {
                    crate::guard::pop_mouse_abort_pause();
                }
                LRESULT(0)
            }
            WM_NCDESTROY => {
                // 此时子控件已销毁，可以安全删除它们共用的字体。
                let raw_font = CMD_BAR_FONT.swap(0, Ordering::SeqCst);
                if raw_font != 0 {
                    let _ = DeleteObject(HGDIOBJ(raw_font as *mut core::ffi::c_void));
                }
                emit(CommandBarEvent::Quit);
                PostQuitMessage(0);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
        let cls: Vec<u16> = "AeroDiveCmdBarClass"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(bar_proc),
            hInstance: hinst,
            lpszClassName: PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let screen_w = GetSystemMetrics(SM_CXSCREEN).max(800);
        let bar_w = 722;
        let bar_h = 46;
        let bx = (screen_w - bar_w) / 2;
        let by = 56;
        let title: Vec<u16> = ui::TITLE.get().encode_utf16().chain(std::iter::once(0)).collect();

        let bar = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            PCWSTR(cls.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_POPUP | WS_BORDER,
            bx,
            by,
            bar_w,
            bar_h,
            None,
            None,
            hinst,
            None,
        )?;

        let font_face: Vec<u16> = "Microsoft YaHei UI"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let font = CreateFontW(18, 0, 0, 0, 500, 0, 0, 0, 1, 0, 0, 5, 0, PCWSTR(font_face.as_ptr()));
        CMD_BAR_FONT.store(font.0 as isize, Ordering::SeqCst);

        let edit_cls: Vec<u16> = "EDIT".encode_utf16().chain(std::iter::once(0)).collect();
        let empty: [u16; 1] = [0];
        let edit = CreateWindowExW(
            Default::default(),
            PCWSTR(edit_cls.as_ptr()),
            PCWSTR(empty.as_ptr()),
            WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            8,
            8,
            396,
            30,
            bar,
            HMENU(ID_EDIT as *mut core::ffi::c_void),
            hinst,
            None,
        )?;
        SendMessageW(edit, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
        CMD_EDIT_HWND.store(edit.0 as isize, Ordering::SeqCst);

        let btn_cls: Vec<u16> = "BUTTON".encode_utf16().chain(std::iter::once(0)).collect();
        let buttons = [
            (ui::RUN.get(), 412, 56, ID_BTN_SEND),
            (ui::VOICE.get(), 474, 56, ID_BTN_VOICE),
            (ui::MODE.get(), 536, 56, ID_BTN_MODE),
            (ui::STOP.get(), 598, 54, ID_BTN_STOP),
            (ui::QUIT.get(), 658, 54, ID_BTN_QUIT),
        ];
        for (label, x, w, id) in buttons {
            let lbl: Vec<u16> = label.encode_utf16().chain(std::iter::once(0)).collect();
            let b = CreateWindowExW(
                Default::default(),
                PCWSTR(btn_cls.as_ptr()),
                PCWSTR(lbl.as_ptr()),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP,
                x,
                8,
                w,
                30,
                bar,
                HMENU(id as *mut core::ffi::c_void),
                hinst,
                None,
            )?;
            SendMessageW(b, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
        }

        // 按配置 overlay.hotkey 真实注册全局热键；冲突时输出明确警告
        let (mods, vk) = parse_hotkey_spec(hotkey_spec);
        if let Err(err) = RegisterHotKey(bar, HOTKEY_TOGGLE, HOT_KEY_MODIFIERS(mods), vk) {
            tracing::warn!(
                "注册全局快捷键 {hotkey_spec} 失败（可能被 PowerToys Run / Everything / Flow Launcher 占用）: {err}；你仍可直接点击顶部指挥条操作"
            );
        }
        set_bar_visible(bar, true);
        let _ = SetForegroundWindow(bar);
        let _ = SetFocus(edit);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            // 仅在指挥条可见时拦截 Enter（提交）与 Esc（隐藏）
            if msg.message == windows::Win32::UI::WindowsAndMessaging::WM_KEYDOWN
                && CMD_BAR_VISIBLE.load(Ordering::SeqCst)
            {
                if should_submit_enter(
                    msg.wParam.0,
                    msg.hwnd.0 as isize,
                    GetFocus().0 as isize,
                    edit.0 as isize,
                ) {
                    submit_edit_and_hide(bar);
                    continue;
                } else if msg.wParam.0 == 0x1B {
                    set_bar_visible(bar, false);
                    continue;
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        Ok(())
    }
}

#[cfg(windows)]
static OVERLAY_STATE_PTR: Mutex<Option<Arc<Mutex<OverlayShared>>>> = Mutex::new(None);
#[cfg(windows)]
static CACHED_UI_FONT: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

#[cfg(windows)]
fn run_win32_overlay_loop(
    shared: Arc<Mutex<OverlayShared>>,
    hwnd_holder: Arc<Mutex<Option<isize>>>,
) -> anyhow::Result<()> {
    use std::sync::atomic::Ordering;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint,
        FillRect, InvalidateRect, Rectangle, RoundRect, SelectObject, SetBkMode, SetTextColor,
        DT_CENTER, DT_LEFT, DT_SINGLELINE, DT_VCENTER, HBRUSH, HFONT, HGDIOBJ, PAINTSTRUCT,
        PS_SOLID, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetSystemMetrics,
        RegisterClassW, SetLayeredWindowAttributes, SetTimer, ShowWindow, TranslateMessage,
        LWA_COLORKEY, MSG, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN, SW_SHOWNOACTIVATE, WM_DESTROY, WM_ERASEBKGND, WM_PAINT, WM_TIMER,
        WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT, WS_POPUP,
    };

    const CHROMA_KEY: u32 = 0x00FF00FF;
    const TIMER_ID: usize = 1;

    if let Ok(mut slot) = OVERLAY_STATE_PTR.lock() {
        *slot = Some(shared);
    }

    // 仅创建并缓存一次 UI 字体，避免每次重绘反复创建/销毁
    unsafe {
        if CACHED_UI_FONT.load(Ordering::SeqCst) == 0 {
            let font_face: Vec<u16> = "Microsoft YaHei UI"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let font = CreateFontW(
                17,
                0,
                0,
                0,
                600,
                0,
                0,
                0,
                1,
                0,
                0,
                5,
                0,
                PCWSTR(font_face.as_ptr()),
            );
            CACHED_UI_FONT.store(font.0 as isize, Ordering::SeqCst);
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_DESTROY => {
                let raw_font = CACHED_UI_FONT.swap(0, Ordering::SeqCst);
                if raw_font != 0 {
                    let _ = DeleteObject(HGDIOBJ(raw_font as *mut core::ffi::c_void));
                }
                LRESULT(0)
            }
            WM_TIMER => {
                let mut need_repaint = false;
                if let Ok(slot) = OVERLAY_STATE_PTR.lock() {
                    if let Some(ref st) = *slot {
                        if let Ok(mut g) = st.lock() {
                            if let Some(ref hb) = g.highlight {
                                if Instant::now() >= hb.expires_at {
                                    g.highlight = None;
                                    need_repaint = true;
                                }
                            }
                        }
                    }
                }
                if need_repaint {
                    let _ = InvalidateRect(hwnd, None, true);
                }
                LRESULT(0)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
                let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
                let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(800);
                let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(600);
                let primary_w = GetSystemMetrics(SM_CXSCREEN).max(800);

                // 用透明色键清屏整个多屏虚拟桌面（FillRect 不会将 brush 选入 DC，可直接 DeleteObject）
                let bg_brush: HBRUSH = CreateSolidBrush(COLORREF(CHROMA_KEY));
                let full_rect = RECT {
                    left: 0,
                    top: 0,
                    right: vw,
                    bottom: vh,
                };
                FillRect(hdc, &full_rect, bg_brush);
                let _ = DeleteObject(bg_brush);

                let snapshot = OVERLAY_STATE_PTR
                    .lock()
                    .ok()
                    .and_then(|s| s.clone())
                    .and_then(|arc| arc.lock().ok().map(|g| g.clone()));

                if let Some(st) = snapshot {
                    let accent = match st.state {
                        PillState::Idle => 0x00F0B432,
                        PillState::Listening => 0x0066DC3C,
                        PillState::Thinking => 0x00FF78B4,
                        PillState::Acting => 0x00FFD200,
                        PillState::Guide => 0x0000D4FF,
                        PillState::Aborted => 0x004C4CFF,
                    };

                    let cached_font = HFONT(CACHED_UI_FONT.load(Ordering::SeqCst) as *mut core::ffi::c_void);
                    let old_font = if !cached_font.is_invalid() {
                        Some(SelectObject(hdc, cached_font))
                    } else {
                        None
                    };
                    SetBkMode(hdc, TRANSPARENT);

                    // 1. 绘制顶部居中悬浮状态胶囊（始终定位在主屏顶部居中，转换到虚拟桌面客户区坐标）
                    let pill_w = 500;
                    let pill_h = 36;
                    let px = -vx + (primary_w - pill_w) / 2;
                    let py = -vy + 12;

                    let pill_bg = CreateSolidBrush(COLORREF(0x001C1614));
                    let pill_pen = CreatePen(PS_SOLID, 2, COLORREF(accent));
                    let old_brush = SelectObject(hdc, pill_bg);
                    let old_pen = SelectObject(hdc, pill_pen);
                    let _ = RoundRect(hdc, px, py, px + pill_w, py + pill_h, 18, 18);
                    SelectObject(hdc, old_brush);
                    let _ = DeleteObject(pill_bg);

                    let dot_brush = CreateSolidBrush(COLORREF(accent));
                    let prev_b = SelectObject(hdc, dot_brush);
                    let _ = RoundRect(hdc, px + 14, py + 12, px + 26, py + 24, 12, 12);
                    SelectObject(hdc, prev_b);
                    let _ = DeleteObject(dot_brush);

                    SelectObject(hdc, old_pen);
                    let _ = DeleteObject(pill_pen);

                    SetTextColor(hdc, COLORREF(0x00F5F7FA));
                    let line = format!("[{}] {}", ui::mode(st.mode), st.status_text);
                    let mut text_u16: Vec<u16> = line.encode_utf16().collect();
                    let mut text_rect = RECT {
                        left: px + 34,
                        top: py + 2,
                        right: px + pill_w - 14,
                        bottom: py + pill_h - 2,
                    };
                    DrawTextW(
                        hdc,
                        &mut text_u16,
                        &mut text_rect,
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                    );

                    // 2. 绘制全虚拟桌面荧光高亮指引框（减去 vx/vy，支持左侧/上方负坐标副屏！）
                    if let Some(ref hb) = st.highlight {
                        if Instant::now() < hb.expires_at {
                            let hollow = CreateSolidBrush(COLORREF(CHROMA_KEY));
                            let hi_pen = CreatePen(PS_SOLID, 3, COLORREF(0x0000DCFF));
                            let prev_hb = SelectObject(hdc, hollow);
                            let prev_hp = SelectObject(hdc, hi_pen);

                            let rx = hb.rect.x - vx;
                            let ry = hb.rect.y - vy;
                            let rr = hb.rect.right() - vx;
                            let rb = hb.rect.bottom() - vy;
                            let _ = Rectangle(hdc, rx - 3, ry - 3, rr + 3, rb + 3);

                            SelectObject(hdc, prev_hb);
                            let _ = DeleteObject(hollow);

                            if !hb.label.is_empty() {
                                let label_bg = CreateSolidBrush(COLORREF(0x001A1410));
                                let prev_lb = SelectObject(hdc, label_bg);
                                let lx = rx.clamp(8, (vw - 280).max(8));
                                let ly = (ry - 30).max(8);
                                let _ = RoundRect(hdc, lx, ly, lx + 260, ly + 26, 8, 8);
                                SelectObject(hdc, prev_lb);
                                let _ = DeleteObject(label_bg);

                                SetTextColor(hdc, COLORREF(0x0000E4FF));
                                let mut lbl_u16: Vec<u16> = hb.label.encode_utf16().collect();
                                let mut lbl_rect = RECT {
                                    left: lx + 8,
                                    top: ly,
                                    right: lx + 252,
                                    bottom: ly + 26,
                                };
                                DrawTextW(
                                    hdc,
                                    &mut lbl_u16,
                                    &mut lbl_rect,
                                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                                );
                            }

                            SelectObject(hdc, prev_hp);
                            let _ = DeleteObject(hi_pen);
                        }
                    }

                    if let Some(of) = old_font {
                        SelectObject(hdc, of);
                    }
                }

                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
        let cls_name: Vec<u16> = "AeroDiveOverlayClass"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst,
            lpszClassName: PCWSTR(cls_name.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(800);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(600);
        let title: Vec<u16> = "AeroDive Overlay"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
            PCWSTR(cls_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_POPUP,
            vx,
            vy,
            vw,
            vh,
            None,
            None,
            hinst,
            None,
        )?;

        SetLayeredWindowAttributes(hwnd, COLORREF(CHROMA_KEY), 0, LWA_COLORKEY)?;
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetTimer(hwnd, TIMER_ID, 220, None);

        if let Ok(mut guard) = hwnd_holder.lock() {
            *guard = Some(hwnd.0 as isize);
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_bar_enter_only_submits_from_focused_edit() {
        assert!(should_submit_enter(13, 42, 42, 42));
        assert!(!should_submit_enter(13, 7, 7, 42));
        assert!(!should_submit_enter(13, 42, 7, 42));
        assert!(!should_submit_enter(13, 7, 42, 42));
        assert!(!should_submit_enter(13, 0, 0, 0));
        assert!(!should_submit_enter(27, 42, 42, 42));
    }

    #[test]
    fn test_parse_hotkey_spec() {
        let (m1, vk1) = parse_hotkey_spec("Alt+Space");
        assert_eq!(m1, 0x4001);
        assert_eq!(vk1, 0x20);

        let (m2, vk2) = parse_hotkey_spec("Ctrl+Shift+D");
        assert_eq!(m2, 0x4006);
        assert_eq!(vk2, 0x44);

        let (m3, vk3) = parse_hotkey_spec("invalid");
        assert_eq!(m3, 0x4001);
        assert_eq!(vk3, 0x20);
    }
}
