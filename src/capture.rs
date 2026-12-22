use crate::config::CaptureConfig;
use crate::dpi;
use crate::som;
use crate::types::{DesktopSnapshot, Rect, UiElement, WindowInfo};
use anyhow::Result;
#[cfg(windows)]
use anyhow::anyhow;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::{self, FilterType};
use image::RgbImage;
use std::io::Cursor;
use std::sync::Arc;
#[cfg(windows)]
use std::time::Instant;

/// 原始帧缓冲（使用 Arc<RgbImage> 避免每次抓屏与缓存的整帧 RGB 深拷贝）
pub struct RawFrame {
    pub backend: String,
    pub rect: Rect,
    pub image: Arc<RgbImage>,
    pub dirty_rects: usize,
    pub elapsed_ms: u64,
}

/// 物理显示器输出信息（支持核显+独显双显卡混合输出）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayOutput {
    pub adapter_index: u32,
    pub output_index: u32,
    pub rect: Rect,
}

/// 枚举全部显卡适配器下的所有已挂载 DXGI 显示器及其物理屏幕矩形（用于双显卡多屏跟窗抓屏与 doctor 体检）
pub fn list_display_outputs() -> Vec<DisplayOutput> {
    #[cfg(windows)]
    {
        enumerate_dxgi_outputs().unwrap_or_else(|_| {
            vec![DisplayOutput {
                adapter_index: 0,
                output_index: 0,
                rect: dpi::get_screen_geometry().primary_rect,
            }]
        })
    }
    #[cfg(target_os="macos")]
    crate::macos::displays()
}

/// 高性能双显卡多屏跟窗桌面抓取器：
/// - 根据前景窗口所在显示器自动热切换对应 GPU 适配器与 DXGI Output，告别单屏/单显卡局限
/// - 异常或首帧静止时无缝回退至对应显示器的 GDI BitBlt
pub struct ScreenCapturer {
    #[cfg(windows)]
    prefer_dxgi: bool,
    #[cfg(windows)]
    dxgi: Option<DxgiState>,
    #[cfg(windows)]
    last_rgb: Option<Arc<RgbImage>>,
    #[cfg(windows)]
    last_output: Option<(u32, u32)>,
    #[cfg(windows)]
    cached_outputs: Vec<DisplayOutput>,
    #[cfg(windows)]
    outputs_cached_at: Option<Instant>,
    /// 当目标屏幕启用 HDR/旋转导致 DXGI 不可用时，冷却 15s 内直走 GDI 避免每帧重复初始化失败
    #[cfg(windows)]
    dxgi_retry_after: Option<Instant>,
}

impl ScreenCapturer {
    pub fn new(prefer_dxgi: bool) -> Self {
        #[cfg(target_os="macos")]
        let _=prefer_dxgi;
        #[cfg(windows)]
        let cached_outputs = enumerate_dxgi_outputs().unwrap_or_default();
        #[cfg(windows)]
        let initial_target = cached_outputs
            .first()
            .map(|o| (o.adapter_index, o.output_index))
            .unwrap_or((0, 0));
        #[cfg(windows)]
        let dxgi = if prefer_dxgi {
            match DxgiState::init(initial_target.0, initial_target.1) {
                Ok(state) => Some(state),
                Err(err) => {
                    tracing::warn!("DXGI Desktop Duplication 初始化失败，自动回退 GDI: {err}");
                    None
                }
            }
        } else {
            None
        };

        Self {
            #[cfg(windows)]
            prefer_dxgi,
            #[cfg(windows)]
            dxgi,
            #[cfg(windows)]
            last_rgb: None,
            #[cfg(windows)]
            last_output: Some(initial_target),
            #[cfg(windows)]
            cached_outputs,
            #[cfg(windows)]
            outputs_cached_at: Some(Instant::now()),
            #[cfg(windows)]
            dxgi_retry_after: None,
        }
    }

    /// 返回当前抓屏器实际使用的物理捕获矩形，确保 UIA 过滤与 DXGI/GDI 坐标完全一致
    pub fn capture_rect(&self) -> Rect {
        #[cfg(windows)]
        if let Some(ref dxgi) = self.dxgi {
            return dxgi.rect;
        }
        dpi::get_screen_geometry().primary_rect
    }

    /// 抓取主屏（兼容旧调用）
    pub fn capture_raw(&mut self) -> Result<RawFrame> {
        self.capture_raw_for_point(None)
    }

    /// 多屏跟窗抓取：若提供前景窗口中心点 (x, y)，自动切换到该窗口所在的显卡与显示器捕获！
    pub fn capture_raw_for_point(&mut self, target_pt: Option<(i32, i32)>) -> Result<RawFrame> {
        #[cfg(windows)]
        {
            let desired = self.resolve_output_cached(target_pt);
            let desired_key = (desired.adapter_index, desired.output_index);

            // 若前景窗口切换到了另一块显示器/另一张显卡，清空跨屏缓存并热切 DXGI 输出
            if self.last_output != Some(desired_key) {
                self.last_rgb = None;
                self.last_output = Some(desired_key);
                self.dxgi = None;
                self.dxgi_retry_after = None;
            }

            let dxgi_cooling_down = self
                .dxgi_retry_after
                .map(|until| Instant::now() < until)
                .unwrap_or(false);

            if self.prefer_dxgi && !dxgi_cooling_down {
                if self.dxgi.is_none() {
                    match DxgiState::init(desired.adapter_index, desired.output_index) {
                        Ok(state) => self.dxgi = Some(state),
                        Err(err) => {
                            tracing::warn!("DXGI 输出初始化失败，15s 内回退 GDI: {err}");
                            self.dxgi_retry_after =
                                Some(Instant::now() + std::time::Duration::from_secs(15));
                        }
                    }
                }
                if let Some(dxgi) = self.dxgi.as_mut() {
                    match dxgi.capture_frame(self.last_rgb.as_ref()) {
                        Ok(frame) => {
                            self.last_rgb = Some(Arc::clone(&frame.image));
                            return Ok(frame);
                        }
                        Err(DxgiCaptureError::EmptyFirstFrame) => {
                            tracing::debug!(
                                "DXGI GPU#{} 输出#{} 首帧无画面更新，本帧由 GDI 种子帧补齐",
                                desired.adapter_index,
                                desired.output_index
                            );
                        }
                        Err(DxgiCaptureError::AccessLost) => {
                            tracing::warn!("DXGI 会话丢失（桌面切换/DPI变更），重建并回退本帧至 GDI");
                            self.dxgi = None;
                        }
                        Err(DxgiCaptureError::Fatal(e)) => {
                            tracing::warn!("DXGI 捕获失败（可能开启 HDR 或竖屏旋转），15s 内自动回退 GDI: {e}");
                            self.dxgi = None;
                            self.dxgi_retry_after =
                                Some(Instant::now() + std::time::Duration::from_secs(15));
                        }
                    }
                }
            }
            let frame = capture_gdi_rect(desired.rect)?;
            self.last_rgb = Some(Arc::clone(&frame.image));
            Ok(frame)
        }

        #[cfg(target_os="macos")]
        crate::macos::capture(target_pt)
    }

    /// 零开销双显卡多屏路由：优先命中当前活跃 DXGI 显示器，缓存未过期（5s）时不再重复枚举适配器
    #[cfg(windows)]
    fn resolve_output_cached(&mut self, pt: Option<(i32, i32)>) -> DisplayOutput {
        if let Some(ref dxgi) = self.dxgi {
            let (cur_adapter, cur_out) = self.last_output.unwrap_or((0, 0));
            match pt {
                None => {
                    return DisplayOutput {
                        adapter_index: cur_adapter,
                        output_index: cur_out,
                        rect: dxgi.rect,
                    };
                }
                Some((x, y))
                    if x >= dxgi.rect.x
                        && x < dxgi.rect.right()
                        && y >= dxgi.rect.y
                        && y < dxgi.rect.bottom() =>
                {
                    return DisplayOutput {
                        adapter_index: cur_adapter,
                        output_index: cur_out,
                        rect: dxgi.rect,
                    };
                }
                _ => {}
            }
        }

        let fallback = DisplayOutput {
            adapter_index: 0,
            output_index: 0,
            rect: dpi::get_screen_geometry().primary_rect,
        };
        let Some((x, y)) = pt else {
            return self.cached_outputs.first().copied().unwrap_or(fallback);
        };

        let stale = self
            .outputs_cached_at
            .map(|t| t.elapsed().as_secs() >= 5)
            .unwrap_or(true);
        let found_in_cache = if !stale {
            self.cached_outputs
                .iter()
                .find(|o| x >= o.rect.x && x < o.rect.right() && y >= o.rect.y && y < o.rect.bottom())
                .copied()
        } else {
            None
        };
        if let Some(hit) = found_in_cache {
            return hit;
        }

        if let Ok(outputs) = enumerate_dxgi_outputs() {
            self.cached_outputs = outputs;
            self.outputs_cached_at = Some(Instant::now());
        }

        if let Some(hit) = self
            .cached_outputs
            .iter()
            .find(|o| x >= o.rect.x && x < o.rect.right() && y >= o.rect.y && y < o.rect.bottom())
            .copied()
        {
            return hit;
        }
        self.cached_outputs.first().copied().unwrap_or(fallback)
    }

    /// 生成完整的桌面感知快照：先捕获原帧确定精确 raw.rect，再按同一矩形提取 UIA + WinRT OCR 自动融合
    pub fn build_snapshot_from_raw(
        raw: RawFrame,
        cfg: &CaptureConfig,
        foreground_window: Option<WindowInfo>,
        uia_elements: Vec<UiElement>,
        uia_ms: u64,
    ) -> Result<DesktopSnapshot> {
        // 直接基于引用缩放，避免对 4K 原图执行整帧深拷贝
        let mut working = if cfg.max_image_width > 0 && raw.image.width() > cfg.max_image_width {
            let ratio = cfg.max_image_width as f32 / raw.image.width() as f32;
            let new_h = ((raw.image.height() as f32) * ratio).round().max(1.0) as u32;
            imageops::resize(raw.image.as_ref(), cfg.max_image_width, new_h, FilterType::Triangle)
        } else {
            (*raw.image).clone()
        };

        // 在未画 SoM 前的原始帧上计算 9x8 最近邻感知哈希（仅采样 72 像素、零深拷贝，且与 spawn_prefetch 同尺度无漂移）
        let frame_hash = compute_dhash(raw.image.as_ref());

        // WinRT 原生离线中文 OCR 兜底/融合（专克抖音、微信、游戏、自绘软件 0 UIA 痛点）
        let mode_low = cfg.ocr_mode.trim().to_lowercase();
        let should_run_ocr = match mode_low.as_str() {
            "always" => true,
            "off" | "disabled" | "none" => false,
            _ => uia_elements.len() < cfg.ocr_fallback_threshold,
        };

        let (elements, ocr_ms) = if should_run_ocr {
            // 仅在前景窗口裁剪区域上以原生清晰度跑 WinRT OCR，杜绝背后窗口碎字与任务栏噪声污染
            let fg_rect = foreground_window.as_ref().map(|w| w.rect);
            let (ocr_items, ms) = crate::ocr::extract_ocr_elements(
                raw.image.as_ref(),
                raw.rect,
                fg_rect,
                cfg.max_uia_elements,
                (uia_elements.len() + 1) as u32,
                &cfg.ocr_lang,
            );
            let merged = crate::ocr::merge_uia_and_ocr(uia_elements, ocr_items, cfg.max_uia_elements);
            (merged, ms)
        } else {
            (uia_elements, 0)
        };
        let ocr_count = elements
            .iter()
            .filter(|e| e.control_type == "OcrText")
            .count();
        let uia_count = elements.len().saturating_sub(ocr_count);

        // 默认遮黑前景窗口之外的旁边窗口与任务栏，防止未命中标题黑名单的侧边敏感内容随 JPEG 外传
        // （保持原显示器画面尺寸不变，确保 0..1000 归一化坐标零偏移；桌面/任务栏自身为前景时自动不遮罩）
        if cfg.mask_background_windows {
            if let Some(ref fg) = foreground_window {
                let is_shell = matches!(
                    fg.class_name.as_str(),
                    "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
                );
                if !is_shell && fg.rect.is_valid() && fg.rect.intersects(&raw.rect) {
                    mask_outside_rect(&mut working, raw.rect, fg.rect);
                }
            }
        }

        if cfg.draw_som && !elements.is_empty() {
            som::draw_som_overlay(&mut working, &elements, raw.rect);
        }

        let image_width = working.width();
        let image_height = working.height();
        let jpeg_bytes = encode_jpeg(&working, cfg.jpeg_quality.clamp(30, 95))?;

        Ok(DesktopSnapshot {
            backend: raw.backend,
            capture_ms: raw.elapsed_ms,
            uia_ms,
            ocr_ms,
            uia_count,
            ocr_count,
            capture_rect: raw.rect,
            image_width,
            image_height,
            jpeg_bytes,
            frame_hash,
            dirty_rects: raw.dirty_rects,
            foreground_window,
            elements,
        })
    }

    pub fn build_snapshot(
        &mut self,
        cfg: &CaptureConfig,
        foreground_window: Option<WindowInfo>,
        elements: Vec<UiElement>,
        uia_ms: u64,
    ) -> Result<DesktopSnapshot> {
        let raw = self.capture_raw()?;
        Self::build_snapshot_from_raw(raw, cfg, foreground_window, elements, uia_ms)
    }
}

/// 将缩图上位于前景窗口之外的像素统一遮罩为暗灰 (#121418)，既防旁边窗口隐私侧漏又减小 JPEG 体积
pub(crate) fn mask_outside_rect(img: &mut RgbImage, capture_rect: Rect, keep_screen_rect: Rect) {
    let w = img.width() as i32;
    let h = img.height() as i32;
    if w <= 0 || h <= 0 || capture_rect.width <= 0 || capture_rect.height <= 0 {
        return;
    }
    let sx = w as f32 / capture_rect.width as f32;
    let sy = h as f32 / capture_rect.height as f32;

    let kx0 = (((keep_screen_rect.x - capture_rect.x) as f32 * sx).floor() as i32).clamp(0, w);
    let ky0 = (((keep_screen_rect.y - capture_rect.y) as f32 * sy).floor() as i32).clamp(0, h);
    let kx1 = (((keep_screen_rect.right() - capture_rect.x) as f32 * sx).ceil() as i32).clamp(kx0, w);
    let ky1 = (((keep_screen_rect.bottom() - capture_rect.y) as f32 * sy).ceil() as i32).clamp(ky0, h);

    const MASK_RGB: [u8; 3] = [18, 20, 24];
    let raw = img.as_mut();
    let stride = (w as usize) * 3;
    for y in 0..h {
        let row_off = (y as usize) * stride;
        if y < ky0 || y >= ky1 {
            for x in 0..w as usize {
                let p = row_off + x * 3;
                raw[p..p + 3].copy_from_slice(&MASK_RGB);
            }
        } else {
            for x in 0..kx0 as usize {
                let p = row_off + x * 3;
                raw[p..p + 3].copy_from_slice(&MASK_RGB);
            }
            for x in kx1 as usize..w as usize {
                let p = row_off + x * 3;
                raw[p..p + 3].copy_from_slice(&MASK_RGB);
            }
        }
    }
}

pub fn encode_jpeg(img: &RgbImage, quality: u8) -> Result<Vec<u8>> {
    let mut buf = Cursor::new(Vec::with_capacity((img.width() * img.height() / 6) as usize));
    let mut enc = JpegEncoder::new_with_quality(&mut buf, quality);
    enc.encode_image(img)?;
    Ok(buf.into_inner())
}

/// 8x8 差分感知哈希（直接对引用做 9x8 最近邻缩图，零原图深拷贝）
pub fn compute_dhash(img: &RgbImage) -> u64 {
    let small = imageops::resize(img, 9, 8, FilterType::Nearest);
    let mut hash: u64 = 0;
    let mut bit = 0;
    for y in 0..8 {
        for x in 0..8 {
            let p_l = small.get_pixel(x, y).0;
            let p_r = small.get_pixel(x + 1, y).0;
            let luma_l = (p_l[0] as u16 * 77 + p_l[1] as u16 * 150 + p_l[2] as u16 * 29) >> 8;
            let luma_r = (p_r[0] as u16 * 77 + p_r[1] as u16 * 150 + p_r[2] as u16 * 29) >> 8;
            if luma_l > luma_r {
                hash |= 1u64 << bit;
            }
            bit += 1;
        }
    }
    hash
}

/// 计算两帧哈希的汉明距离（0 表示几乎完全静止，> 3 表示明显界面变化）
pub fn hash_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

#[cfg(windows)]
enum DxgiCaptureError {
    EmptyFirstFrame,
    AccessLost,
    Fatal(anyhow::Error),
}

#[cfg(windows)]
struct DxgiState {
    device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    duplication: windows::Win32::Graphics::Dxgi::IDXGIOutputDuplication,
    staging: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    rect: Rect,
}

#[cfg(windows)]
fn enumerate_dxgi_outputs() -> Result<Vec<DisplayOutput>> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};

    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut list = Vec::new();
        for adapter_idx in 0..16u32 {
            let Ok(adapter) = factory.EnumAdapters1(adapter_idx) else {
                break;
            };
            for output_idx in 0..16u32 {
                let Ok(out) = adapter.EnumOutputs(output_idx) else {
                    break;
                };
                if let Ok(desc) = out.GetDesc() {
                    if !desc.AttachedToDesktop.as_bool() {
                        continue;
                    }
                    let r = desc.DesktopCoordinates;
                    let rect = Rect::new(
                        r.left,
                        r.top,
                        (r.right - r.left).max(1),
                        (r.bottom - r.top).max(1),
                    );
                    list.push(DisplayOutput {
                        adapter_index: adapter_idx,
                        output_index: output_idx,
                        rect,
                    });
                }
            }
        }
        Ok(list)
    }
}

#[cfg(windows)]
impl DxgiState {
    fn init(adapter_index: u32, output_index: u32) -> Result<Self> {
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
        use windows::Win32::Graphics::Direct3D11::{
            D3D11CreateDevice, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY,
            DXGI_MODE_ROTATION_UNSPECIFIED, DXGI_SAMPLE_DESC,
        };
        use windows::Win32::Graphics::Dxgi::{
            CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, IDXGIOutput1,
        };

        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let adapter1 = factory.EnumAdapters1(adapter_index)?;
            let adapter: IDXGIAdapter = adapter1.cast()?;
            let output = adapter1.EnumOutputs(output_index)?;
            let desc = output.GetDesc()?;
            if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY
                && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED
            {
                return Err(anyhow!(
                    "检测到竖屏/旋转显示输出 ({:?})，安全回退 GDI 防止 DXGI 错位",
                    desc.Rotation
                ));
            }
            let r = desc.DesktopCoordinates;
            let rect = Rect::new(r.left, r.top, (r.right - r.left).max(1), (r.bottom - r.top).max(1));

            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device = device.ok_or_else(|| anyhow!("D3D11Device 为空"))?;
            let context = context.ok_or_else(|| anyhow!("D3D11DeviceContext 为空"))?;

            let output1: IDXGIOutput1 = output.cast()?;
            let duplication = output1.DuplicateOutput(&device)?;

            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: rect.width as u32,
                Height: rect.height as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging = None;
            device.CreateTexture2D(&tex_desc, None, Some(&mut staging))?;
            let staging = staging.ok_or_else(|| anyhow!("创建 DXGI staging 纹理失败"))?;

            Ok(Self {
                device,
                context,
                duplication,
                staging,
                rect,
            })
        }
    }

    fn capture_frame(&mut self, cached_prev: Option<&Arc<RgbImage>>) -> std::result::Result<RawFrame, DxgiCaptureError> {
        use windows::core::Interface;
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct3D11::{
            ID3D11Texture2D, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC,
        };
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
        use windows::Win32::Graphics::Dxgi::{
            DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
        };

        let started = Instant::now();
        let _keep_device = &self.device;

        unsafe {
            // 最多尝试 3 次跳过仅含鼠标指针变化的元数据空帧（LastPresentTime == 0）
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut desktop_resource = None;
            let mut got_real_frame = false;

            for _attempt in 0..3 {
                frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                desktop_resource = None;
                let res = self
                    .duplication
                    .AcquireNextFrame(50, &mut frame_info, &mut desktop_resource);
                match res {
                    Ok(()) => {
                        if frame_info.LastPresentTime != 0 {
                            got_real_frame = true;
                            break;
                        }
                        // 仅鼠标/元数据帧，显存表面尚未写入真实桌面像素，必须释放继续等
                        let _ = self.duplication.ReleaseFrame();
                    }
                    Err(err) => {
                        let code = err.code();
                        if code == DXGI_ERROR_WAIT_TIMEOUT {
                            break;
                        }
                        if code == DXGI_ERROR_ACCESS_LOST {
                            return Err(DxgiCaptureError::AccessLost);
                        }
                        return Err(DxgiCaptureError::Fatal(err.into()));
                    }
                }
            }

            if !got_real_frame {
                if let Some(prev) = cached_prev {
                    return Ok(RawFrame {
                        backend: "dxgi-cached".to_string(),
                        rect: self.rect,
                        image: Arc::clone(prev),
                        dirty_rects: 0,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                    });
                }
                return Err(DxgiCaptureError::EmptyFirstFrame);
            }

            // 统计脏区数量（用于增量变化感知）
            let mut dirty_rects = 0usize;
            if frame_info.TotalMetadataBufferSize > 0 {
                let mut buf = vec![RECT::default(); 64];
                let mut required = 0u32;
                if self
                    .duplication
                    .GetFrameDirtyRects(
                        (buf.len() * std::mem::size_of::<RECT>()) as u32,
                        buf.as_mut_ptr(),
                        &mut required,
                    )
                    .is_ok()
                {
                    dirty_rects = (required as usize) / std::mem::size_of::<RECT>();
                }
            }

            let copy_res = (|| -> Result<RgbImage> {
                let resource = desktop_resource.ok_or_else(|| anyhow!("DXGI 帧资源为空"))?;
                let tex: ID3D11Texture2D = resource.cast()?;
                // 校验实际桌面纹理格式与分辨率：若开启 Windows HDR（10-bit/FP16）或动态旋转，
                // D3D11 CopyResource 会静默丢弃拷贝输出黑帧；提前显式校验并安全回退 GDI
                let mut tex_desc = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut tex_desc);
                if tex_desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
                    || tex_desc.Width != self.rect.width as u32
                    || tex_desc.Height != self.rect.height as u32
                {
                    return Err(anyhow!(
                        "DXGI 表面格式/尺寸与 staging 不匹配 (fmt={:?}, {}x{} vs {}x{})",
                        tex_desc.Format,
                        tex_desc.Width,
                        tex_desc.Height,
                        self.rect.width,
                        self.rect.height
                    ));
                }
                self.context.CopyResource(&self.staging, &tex);

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;

                let w = self.rect.width as usize;
                let h = self.rect.height as usize;
                let pitch = mapped.RowPitch as usize;
                let src = mapped.pData as *const u8;
                let mut rgb = vec![0u8; w * h * 3];

                for y in 0..h {
                    let row = std::slice::from_raw_parts(src.add(y * pitch), w * 4);
                    let dst_row = &mut rgb[y * w * 3..(y + 1) * w * 3];
                    for x in 0..w {
                        let s = x * 4;
                        let d = x * 3;
                        dst_row[d] = row[s + 2];     // R
                        dst_row[d + 1] = row[s + 1]; // G
                        dst_row[d + 2] = row[s];     // B
                    }
                }
                self.context.Unmap(&self.staging, 0);
                RgbImage::from_raw(w as u32, h as u32, rgb)
                    .ok_or_else(|| anyhow!("构造 DXGI RgbImage 失败"))
            })();

            let _ = self.duplication.ReleaseFrame();
            let image = copy_res.map_err(DxgiCaptureError::Fatal)?;

            // 微秒级全黑防呆校验：防止驱动首帧返回未填充的全 0 表面
            if cached_prev.is_none() && is_all_black_sample(&image) {
                return Err(DxgiCaptureError::EmptyFirstFrame);
            }

            Ok(RawFrame {
                backend: "dxgi".to_string(),
                rect: self.rect,
                image: Arc::new(image),
                dirty_rects,
                elapsed_ms: started.elapsed().as_millis() as u64,
            })
        }
    }
}

#[cfg(windows)]
fn is_all_black_sample(img: &RgbImage) -> bool {
    let w = img.width();
    let h = img.height();
    if w == 0 || h == 0 {
        return true;
    }
    for gy in 1..=8 {
        let y = (h * gy / 9).min(h - 1);
        for gx in 1..=8 {
            let x = (w * gx / 9).min(w - 1);
            let p = img.get_pixel(x, y).0;
            if p[0] > 4 || p[1] > 4 || p[2] > 4 {
                return false;
            }
        }
    }
    true
}

/// GDI BitBlt 稳定回退抓屏（支持主屏及任意多显示器负坐标矩形）
#[cfg(windows)]
pub fn capture_gdi_primary() -> Result<RawFrame> {
    capture_gdi_rect(dpi::get_screen_geometry().primary_rect)
}

#[cfg(windows)]
pub fn capture_gdi_rect(rect: Rect) -> Result<RawFrame> {
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        SRCCOPY,
    };

    let started = Instant::now();
    let w = rect.width.max(1);
    let h = rect.height.max(1);

    unsafe {
        let hdc_screen = GetDC(None);
        if hdc_screen.is_invalid() {
            return Err(anyhow!("GetDC 失败"));
        }
        let hdc_mem = CreateCompatibleDC(hdc_screen);
        let hbm = CreateCompatibleBitmap(hdc_screen, w, h);
        let old_obj = SelectObject(hdc_mem, hbm);

        let blt_ok = BitBlt(hdc_mem, 0, 0, w, h, hdc_screen, rect.x, rect.y, SRCCOPY);

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bgra = vec![0u8; (w * h * 4) as usize];
        let lines = GetDIBits(
            hdc_mem,
            hbm,
            0,
            h as u32,
            Some(bgra.as_mut_ptr() as *mut _),
            &mut bmi,
            DIB_RGB_COLORS,
        );

        SelectObject(hdc_mem, old_obj);
        let _ = DeleteObject(hbm);
        let _ = DeleteDC(hdc_mem);
        ReleaseDC(None, hdc_screen);

        blt_ok?;
        if lines == 0 {
            return Err(anyhow!("GDI GetDIBits 返回 0 行"));
        }

        let mut rgb = vec![0u8; (w * h * 3) as usize];
        for i in 0..(w * h) as usize {
            rgb[i * 3] = bgra[i * 4 + 2];
            rgb[i * 3 + 1] = bgra[i * 4 + 1];
            rgb[i * 3 + 2] = bgra[i * 4];
        }
        let image = RgbImage::from_raw(w as u32, h as u32, rgb)
            .ok_or_else(|| anyhow!("构造 GDI RgbImage 失败"))?;

        Ok(RawFrame {
            backend: "gdi".to_string(),
            rect,
            image: Arc::new(image),
            dirty_rects: 1,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mask_outside_rect_preserves_foreground_and_masks_background() {
        let mut img = RgbImage::from_pixel(100, 100, image::Rgb([240, 240, 240]));
        mask_outside_rect(
            &mut img,
            Rect::new(0, 0, 1000, 1000),
            Rect::new(200, 300, 400, 400),
        );
        // 背景角落应被遮黑 (#121418)
        assert_eq!(img.get_pixel(5, 5).0, [18, 20, 24]);
        assert_eq!(img.get_pixel(90, 90).0, [18, 20, 24]);
        // 前景区域内像素保持原样
        assert_eq!(img.get_pixel(35, 45).0, [240, 240, 240]);
    }
}
