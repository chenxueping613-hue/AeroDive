use crate::types::{Rect, ScreenGeometry};

/// 初始化 Windows Per-Monitor V2 DPI 感知，确保多屏与高分屏缩放下像素坐标 1:1 精确对齐
pub fn init_dpi_awareness() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::HiDpi::{
            SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        };
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// 获取当前虚拟桌面与主屏物理像素几何信息
pub fn get_screen_geometry() -> ScreenGeometry {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::HiDpi::GetDpiForSystem;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetSystemMetrics, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
            SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        };

        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);

        let pw = GetSystemMetrics(SM_CXSCREEN).max(1);
        let ph = GetSystemMetrics(SM_CYSCREEN).max(1);
        let dpi = GetDpiForSystem().max(96);

        ScreenGeometry {
            virtual_rect: Rect::new(vx, vy, vw, vh),
            primary_rect: Rect::new(0, 0, pw, ph),
            dpi_x: dpi,
            dpi_y: dpi,
        }
    }

    #[cfg(target_os="macos")]
    crate::macos::call("geometry",serde_json::json!({})).unwrap_or_default()
}

/// 将 0..1000 归一化坐标转换为目标捕获矩形对应的物理屏幕像素坐标
pub fn norm_to_screen(norm_x: f32, norm_y: f32, capture_rect: Rect) -> (i32, i32) {
    let clamped_x = norm_x.clamp(0.0, 1000.0) / 1000.0;
    let clamped_y = norm_y.clamp(0.0, 1000.0) / 1000.0;
    let sx = capture_rect.x + (clamped_x * (capture_rect.width - 1).max(1) as f32).round() as i32;
    let sy = capture_rect.y + (clamped_y * (capture_rect.height - 1).max(1) as f32).round() as i32;
    (sx, sy)
}

/// 将物理屏幕像素坐标转换为 SendInput(MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK) 使用的 0..65535 范围
pub fn screen_to_sendinput_abs(x: i32, y: i32, virtual_rect: Rect) -> (i32, i32) {
    let vw = (virtual_rect.width - 1).max(1) as f64;
    let vh = (virtual_rect.height - 1).max(1) as f64;
    let rx = ((x - virtual_rect.x) as f64 / vw).clamp(0.0, 1.0);
    let ry = ((y - virtual_rect.y) as f64 / vh).clamp(0.0, 1.0);
    ((rx * 65535.0).round() as i32, (ry * 65535.0).round() as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_norm_and_sendinput_mapping() {
        let capture = Rect::new(0, 0, 1920, 1080);
        let (sx, sy) = norm_to_screen(500.0, 500.0, capture);
        assert!((sx - 960).abs() <= 1);
        assert!((sy - 540).abs() <= 1);

        // 多屏负坐标测试
        let vdesk = Rect::new(-1920, 0, 3840, 1080);
        let (ax, ay) = screen_to_sendinput_abs(0, 540, vdesk);
        assert!((ax - 32768).abs() <= 20);
        assert!((ay - 32768).abs() <= 40);
    }
}
