use crate::types::{Rect, UiElement};
#[cfg(windows)]
use anyhow::Result;
use image::RgbImage;
use std::time::Instant;

/// 列出当前 Windows 系统已安装的 WinRT 离线 OCR 语言包（供 `aerodive doctor` 体检使用）
pub fn list_available_ocr_languages() -> Vec<String> {
    #[cfg(windows)]
    unsafe {
        use windows::Media::Ocr::OcrEngine;
        use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

        let ro_ok = RoInitialize(RO_INIT_MULTITHREADED).is_ok();
        let mut out = Vec::new();
        if let Ok(langs) = OcrEngine::AvailableRecognizerLanguages() {
            let n = langs.Size().unwrap_or(0);
            for i in 0..n {
                if let Ok(l) = langs.GetAt(i) {
                    let tag = l.LanguageTag().map(|s| s.to_string()).unwrap_or_default();
                    let name = l.DisplayName().map(|s| s.to_string()).unwrap_or_default();
                    if !tag.is_empty() {
                        out.push(format!("{tag} ({name})"));
                    }
                }
            }
        }
        if ro_ok {
            RoUninitialize();
        }
        out
    }

    #[cfg(target_os="macos")]
    crate::macos::call("languages",serde_json::json!({})).unwrap_or_default()
}

/// Windows 10/11 原生 WinRT OCR 离线中文/英文视觉文字定位引擎
/// - 零外部模型下载、零显存占用、纯系统内置引擎（Windows.Media.Ocr）
/// - 若提供前景窗口矩形，自动裁剪至前景窗口与 capture_rect 的交集区域执行 OCR，
///   既大幅降低耗时，又彻底杜绝背后窗口碎字与任务栏噪声混入 SoM 编号！
pub fn extract_ocr_elements(
    rgb: &RgbImage,
    capture_rect: Rect,
    foreground_rect: Option<Rect>,
    max_elements: usize,
    start_id: u32,
    preferred_lang: &str,
) -> (Vec<UiElement>, u64) {
    let started = Instant::now();

    #[cfg(windows)]
    let elements = match run_winrt_ocr(
        rgb,
        capture_rect,
        foreground_rect,
        max_elements,
        start_id,
        preferred_lang,
    ) {
        Ok(list) => list,
        Err(err) => {
            tracing::debug!("WinRT OCR 调用出现非致命错误: {err}");
            Vec::new()
        }
    };

    #[cfg(target_os="macos")]
    let elements = crate::macos::ocr(rgb,capture_rect,compute_ocr_roi(capture_rect,foreground_rect),max_elements,start_id,preferred_lang).unwrap_or_default();

    (elements, started.elapsed().as_millis() as u64)
}

/// 计算前景窗口与抓屏矩形的交集作为 OCR 裁剪 ROI（若无有效前景窗口则退回完整 capture_rect）
fn compute_ocr_roi(capture_rect: Rect, foreground_rect: Option<Rect>) -> Rect {
    let Some(fg) = foreground_rect else {
        return capture_rect;
    };
    if !fg.is_valid() {
        return capture_rect;
    }
    let x0 = fg.x.max(capture_rect.x);
    let y0 = fg.y.max(capture_rect.y);
    let x1 = fg.right().min(capture_rect.right());
    let y1 = fg.bottom().min(capture_rect.bottom());
    let w = x1 - x0;
    let h = y1 - y0;
    if w >= 32 && h >= 32 {
        Rect::new(x0, y0, w, h)
    } else {
        capture_rect
    }
}

/// 过滤 WinRT OCR 产生的极小碎点、孤立单字符/纯符号及乱码噪声
pub(crate) fn is_ocr_noise(text: &str, rect: Rect) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    if rect.width < 12 || rect.height < 11 || rect.area() < 160 {
        return true;
    }
    if rect.width > 1200 && rect.height > 400 {
        return true;
    }

    let chars: Vec<char> = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if chars.is_empty() {
        return true;
    }

    let is_cjk_common = |c: char| ('\u{4E00}'..='\u{9FFF}').contains(&c);
    let is_meaningful = |c: char| c.is_ascii_alphanumeric() || is_cjk_common(c);

    let meaningful = chars.iter().filter(|&&c| is_meaningful(c)).count();
    if meaningful == 0 {
        return true;
    }
    // 过半字符都是乱码符号/生僻部首时丢弃
    if meaningful * 2 < chars.len() {
        return true;
    }
    // 单字符过滤：丢弃孤立 ASCII 字符与微小单字碎块，仅保留足够清晰的大号单汉字按钮
    if chars.len() == 1 {
        let ch = chars[0];
        if !is_cjk_common(ch) {
            return true;
        }
        if rect.height < 16 || rect.width < 16 {
            return true;
        }
    }
    // 2 字符极短碎片：若高度偏小或夹杂非文字标点（如 "1." / "|A" / "-3"）大概率是图标误读，丢弃
    chars.len() == 2 && (rect.height < 13 || meaningful < 2)
}

#[cfg(windows)]
fn run_winrt_ocr(
    rgb: &RgbImage,
    capture_rect: Rect,
    foreground_rect: Option<Rect>,
    max_elements: usize,
    start_id: u32,
    preferred_lang: &str,
) -> Result<Vec<UiElement>> {
    use windows::core::HSTRING;
    use windows::Globalization::Language;
    use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
    use windows::Media::Ocr::OcrEngine;
    use windows::Security::Cryptography::CryptographicBuffer;
    use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

    unsafe {
        let ro_ok = RoInitialize(RO_INIT_MULTITHREADED).is_ok();
        let res = (|| -> Result<Vec<UiElement>> {
            let engine = if !preferred_lang.trim().is_empty() && preferred_lang != "auto" {
                let lang = Language::CreateLanguage(&HSTRING::from(preferred_lang.trim()))?;
                OcrEngine::TryCreateFromLanguage(&lang)
                    .or_else(|_| OcrEngine::TryCreateFromUserProfileLanguages())?
            } else {
                OcrEngine::TryCreateFromUserProfileLanguages()?
            };

            let img_w = rgb.width();
            let img_h = rgb.height();
            if img_w == 0 || img_h == 0 || capture_rect.width <= 0 || capture_rect.height <= 0 {
                return Ok(Vec::new());
            }

            // 裁剪至前景窗口与抓屏矩形的交集，彻底避免背后窗口文字与任务栏碎片污染
            let roi = compute_ocr_roi(capture_rect, foreground_rect);
            let px_scale_x = img_w as f32 / capture_rect.width as f32;
            let px_scale_y = img_h as f32 / capture_rect.height as f32;

            let crop_x0 = (((roi.x - capture_rect.x) as f32 * px_scale_x).floor() as i64)
                .clamp(0, img_w as i64 - 1) as u32;
            let crop_y0 = (((roi.y - capture_rect.y) as f32 * px_scale_y).floor() as i64)
                .clamp(0, img_h as i64 - 1) as u32;
            let crop_x1 = (((roi.right() - capture_rect.x) as f32 * px_scale_x).ceil() as i64)
                .clamp(crop_x0 as i64 + 1, img_w as i64) as u32;
            let crop_y1 = (((roi.bottom() - capture_rect.y) as f32 * px_scale_y).ceil() as i64)
                .clamp(crop_y0 as i64 + 1, img_h as i64) as u32;

            let w = crop_x1 - crop_x0;
            let h = crop_y1 - crop_y0;
            if w < 16 || h < 16 {
                return Ok(Vec::new());
            }

            // 仅将裁剪后的前景窗口区域 RGB8 转换为 WinRT SoftwareBitmap 要求的 BGRA8
            let src = rgb.as_raw();
            let stride = (img_w as usize) * 3;
            let mut bgra = vec![255u8; (w as usize) * (h as usize) * 4];
            for row in 0..(h as usize) {
                let src_row_off = (crop_y0 as usize + row) * stride + (crop_x0 as usize) * 3;
                let dst_row_off = row * (w as usize) * 4;
                for col in 0..(w as usize) {
                    let s = src_row_off + col * 3;
                    let d = dst_row_off + col * 4;
                    bgra[d] = src[s + 2];     // B
                    bgra[d + 1] = src[s + 1]; // G
                    bgra[d + 2] = src[s];     // R
                }
            }

            let ibuffer = CryptographicBuffer::CreateFromByteArray(&bgra)?;
            let bitmap = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
                &ibuffer,
                BitmapPixelFormat::Bgra8,
                w as i32,
                h as i32,
                BitmapAlphaMode::Premultiplied,
            )?;

            let result = engine.RecognizeAsync(&bitmap)?.get()?;
            let lines = result.Lines()?;
            let line_count = lines.Size()?;
            tracing::debug!("WinRT OCR 前景窗口识别行数={line_count} (roi={}x{})", w, h);

            let inv_scale_x = capture_rect.width as f32 / img_w as f32;
            let inv_scale_y = capture_rect.height as f32 / img_h as f32;

            let mut out: Vec<UiElement> = Vec::with_capacity(max_elements.min(128));
            for i in 0..line_count {
                let Ok(line) = lines.GetAt(i) else {
                    continue;
                };
                let Ok(words) = line.Words() else {
                    continue;
                };
                let word_count = words.Size().unwrap_or(0);
                if word_count == 0 {
                    continue;
                }

                // 智能聚类：同一行内水平间距小的词合并为短语（如导航标签/按钮文字），间距大则拆成独立可点击按钮
                let mut groups: Vec<(String, f32, f32, f32, f32)> = Vec::new();
                for j in 0..word_count {
                    let Ok(word) = words.GetAt(j) else {
                        continue;
                    };
                    let Ok(txt) = word.Text() else {
                        continue;
                    };
                    let text = txt.to_string().trim().to_string();
                    if text.is_empty() {
                        continue;
                    }
                    let Ok(br) = word.BoundingRect() else {
                        continue;
                    };
                    if br.Width < 5.0 || br.Height < 8.0 {
                        continue;
                    }
                    let wx0 = br.X;
                    let wy0 = br.Y;
                    let wx1 = br.X + br.Width;
                    let wy1 = br.Y + br.Height;

                    let merge_threshold = (br.Height * 1.45).max(16.0);
                    if let Some(last) = groups.last_mut() {
                        let gap = wx0 - last.3;
                        let same_y = (wy0 - last.1).abs() <= br.Height * 0.7;
                        if same_y && gap >= -6.0 && gap <= merge_threshold && last.0.chars().count() < 26 {
                            let need_space = last
                                .0
                                .chars()
                                .last()
                                .map(|c| c.is_ascii_alphanumeric())
                                .unwrap_or(false)
                                && text
                                    .chars()
                                    .next()
                                    .map(|c| c.is_ascii_alphanumeric())
                                    .unwrap_or(false);
                            if need_space {
                                last.0.push(' ');
                            }
                            last.0.push_str(&text);
                            last.1 = last.1.min(wy0);
                            last.2 = last.2.min(wx0);
                            last.3 = last.3.max(wx1);
                            last.4 = last.4.max(wy1);
                            continue;
                        }
                    }
                    groups.push((text, wy0, wx0, wx1, wy1));
                }

                for (text, y0, x0, x1, y1) in groups {
                    let sx0 = capture_rect.x + ((crop_x0 as f32 + x0) * inv_scale_x).round() as i32;
                    let sy0 = capture_rect.y + ((crop_y0 as f32 + y0) * inv_scale_y).round() as i32;
                    let sw = ((x1 - x0) * inv_scale_x).round() as i32;
                    let sh = ((y1 - y0) * inv_scale_y).round() as i32;
                    let rect = Rect::new(sx0, sy0, sw, sh);
                    if is_ocr_noise(&text, rect) {
                        continue;
                    }

                    out.push(UiElement {
                        id: 0,
                        control_type: "OcrText".to_string(),
                        name: text,
                        automation_id: String::new(),
                        value: String::new(),
                        rect,
                        is_enabled: true,
                        is_offscreen: false,
                    });
                }
            }

            // 按自然阅读顺序排序并编号
            out.sort_by(|a, b| {
                let row_a = a.rect.y / 22;
                let row_b = b.rect.y / 22;
                row_a.cmp(&row_b).then(a.rect.x.cmp(&b.rect.x))
            });
            out.truncate(max_elements);
            for (idx, item) in out.iter_mut().enumerate() {
                item.id = start_id + idx as u32;
            }
            Ok(out)
        })();

        if ro_ok {
            RoUninitialize();
        }
        res
    }
}

/// 将 UIA 控件与 OCR 文本元素智能融合：
/// - 优先保留前景窗口 UIA 控件排在前列（按自然阅读顺序），OCR 仅填充未被紧凑 UIA 控件覆盖的空白自绘区，
///   彻底避免 OCR 碎片把真正的前景控件挤到截断区或列表末尾
pub fn merge_uia_and_ocr(
    mut uia: Vec<UiElement>,
    ocr: Vec<UiElement>,
    max_total: usize,
) -> Vec<UiElement> {
    uia.sort_by(|a, b| {
        let row_a = a.rect.y / 24;
        let row_b = b.rect.y / 24;
        row_a.cmp(&row_b).then(a.rect.x.cmp(&b.rect.x))
    });
    uia.truncate(max_total);

    let mut extra_ocr = Vec::new();
    for item in ocr {
        if uia.len() + extra_ocr.len() >= max_total {
            break;
        }
        if is_ocr_noise(&item.name, item.rect) {
            continue;
        }
        let (cx, cy) = item.rect.center();
        // 仅当已被紧凑型 UIA 可交互控件覆盖时才去重，绝不让大容器吞掉内部 OCR 文本
        let covered_by_uia = uia.iter().any(|u| {
            u.rect.width <= 480
                && u.rect.height <= 160
                && cx >= u.rect.x
                && cx <= u.rect.right()
                && cy >= u.rect.y
                && cy <= u.rect.bottom()
        });
        if !covered_by_uia {
            extra_ocr.push(item);
        }
    }
    extra_ocr.sort_by(|a, b| {
        let row_a = a.rect.y / 24;
        let row_b = b.rect.y / 24;
        row_a.cmp(&row_b).then(a.rect.x.cmp(&b.rect.x))
    });

    uia.extend(extra_ocr);
    uia.truncate(max_total);
    for (idx, item) in uia.iter_mut().enumerate() {
        item.id = (idx + 1) as u32;
    }
    uia
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_merge_uia_and_ocr_dedup() {
        let uia = vec![UiElement {
            id: 1,
            control_type: "Button".into(),
            name: "搜索".into(),
            automation_id: String::new(),
            value: String::new(),
            rect: Rect::new(100, 50, 80, 32),
            is_enabled: true,
            is_offscreen: false,
        }];
        let ocr = vec![
            // 与 UIA 按钮重叠，应被去重
            UiElement {
                id: 10,
                control_type: "OcrText".into(),
                name: "搜索".into(),
                automation_id: String::new(),
                value: String::new(),
                rect: Rect::new(115, 55, 40, 20),
                is_enabled: true,
                is_offscreen: false,
            },
            // 位于自绘空白区，应保留
            UiElement {
                id: 11,
                control_type: "OcrText".into(),
                name: "推荐视频".into(),
                automation_id: String::new(),
                value: String::new(),
                rect: Rect::new(400, 300, 90, 24),
                is_enabled: true,
                is_offscreen: false,
            },
        ];
        let merged = merge_uia_and_ocr(uia, ocr, 50);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].control_type, "Button");
        assert_eq!(merged[1].control_type, "OcrText");
        assert_eq!(merged[1].id, 2);

        // 噪声过滤与前景裁剪 ROI 单元测试
        assert!(is_ocr_noise("|", Rect::new(10, 10, 20, 20)));
        assert!(is_ocr_noise("a", Rect::new(10, 10, 20, 20)));
        assert!(is_ocr_noise("微", Rect::new(10, 10, 12, 12)));
        assert!(!is_ocr_noise("发送", Rect::new(10, 10, 48, 22)));
        let roi = compute_ocr_roi(
            Rect::new(0, 0, 1920, 1080),
            Some(Rect::new(200, 100, 800, 600)),
        );
        assert_eq!(roi, Rect::new(200, 100, 800, 600));
    }
}
