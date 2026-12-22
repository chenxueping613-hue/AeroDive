use crate::types::{Rect, UiElement};
use image::{Rgb, RgbImage};

/// 纯 Rust 极速 Set-of-Mark (SoM) 标注渲染器
/// 在发送给多模态大模型的截图上绘制高对比度边框与编号胶囊，零外部字体依赖、耗时 < 2ms
pub fn draw_som_overlay(img: &mut RgbImage, elements: &[UiElement], capture_rect: Rect) {
    if capture_rect.width <= 0 || capture_rect.height <= 0 {
        return;
    }
    let img_w = img.width() as f32;
    let img_h = img.height() as f32;
    let scale_x = img_w / capture_rect.width as f32;
    let scale_y = img_h / capture_rect.height as f32;

    for el in elements {
        let x0 = ((el.rect.x - capture_rect.x) as f32 * scale_x).round() as i32;
        let y0 = ((el.rect.y - capture_rect.y) as f32 * scale_y).round() as i32;
        let x1 = ((el.rect.right() - capture_rect.x) as f32 * scale_x).round() as i32;
        let y1 = ((el.rect.bottom() - capture_rect.y) as f32 * scale_y).round() as i32;

        if x1 <= x0 + 2 || y1 <= y0 + 2 {
            continue;
        }
        let color = color_for_control(&el.control_type);
        draw_rect_outline(img, x0, y0, x1, y1, color, 2);

        let label = el.id.to_string();
        draw_badge(img, x0.max(0), (y0 - 13).max(0), &label, color);
    }
}

fn color_for_control(ctrl: &str) -> Rgb<u8> {
    match ctrl {
        "Button" | "SplitButton" => Rgb([0, 210, 255]),      // 亮青
        "Edit" | "Document" => Rgb([255, 210, 0]),           // 亮黄
        "Hyperlink" => Rgb([195, 110, 255]),                 // 亮紫
        "TabItem" | "MenuItem" => Rgb([60, 235, 130]),       // 亮绿
        "CheckBox" | "RadioButton" => Rgb([255, 135, 60]),   // 亮橙
        "OcrText" => Rgb([255, 165, 30]),                    // 琥珀金（WinRT OCR 识别元素）
        _ => Rgb([255, 75, 120]),                            // 亮粉红
    }
}

fn draw_rect_outline(img: &mut RgbImage, x0: i32, y0: i32, x1: i32, y1: i32, color: Rgb<u8>, thickness: i32) {
    let w = img.width() as i32;
    let h = img.height() as i32;
    for t in 0..thickness {
        let lx0 = (x0 + t).clamp(0, w - 1);
        let lx1 = (x1 - t).clamp(0, w - 1);
        let ly0 = (y0 + t).clamp(0, h - 1);
        let ly1 = (y1 - t).clamp(0, h - 1);

        for x in lx0..=lx1 {
            if ly0 >= 0 && ly0 < h {
                img.put_pixel(x as u32, ly0 as u32, color);
            }
            if ly1 >= 0 && ly1 < h {
                img.put_pixel(x as u32, ly1 as u32, color);
            }
        }
        for y in ly0..=ly1 {
            if lx0 >= 0 && lx0 < w {
                img.put_pixel(lx0 as u32, y as u32, color);
            }
            if lx1 >= 0 && lx1 < w {
                img.put_pixel(lx1 as u32, y as u32, color);
            }
        }
    }
}

fn draw_badge(img: &mut RgbImage, x: i32, y: i32, text: &str, border: Rgb<u8>) {
    let scale = 1i32;
    let glyph_w = 5 * scale;
    let glyph_h = 7 * scale;
    let spacing = scale;
    let pad_x = 3;
    let pad_y = 2;
    let chars: Vec<char> = text.chars().collect();
    let box_w = chars.len() as i32 * (glyph_w + spacing) - spacing + pad_x * 2;
    let box_h = glyph_h + pad_y * 2;

    let w = img.width() as i32;
    let h = img.height() as i32;
    let bx = x.clamp(0, (w - box_w).max(0));
    let by = y.clamp(0, (h - box_h).max(0));

    // 深色背景确保数字在任意亮/暗桌面上极高对比度
    let bg = Rgb([14, 16, 22]);
    let fg = Rgb([255, 255, 255]);

    for yy in by..(by + box_h).min(h) {
        for xx in bx..(bx + box_w).min(w) {
            let is_edge = xx == bx || xx == bx + box_w - 1 || yy == by || yy == by + box_h - 1;
            img.put_pixel(xx as u32, yy as u32, if is_edge { border } else { bg });
        }
    }

    let mut cur_x = bx + pad_x;
    let cur_y = by + pad_y;
    for ch in chars {
        if let Some(bitmap) = digit_bitmap(ch) {
            for (row, &bits) in bitmap.iter().enumerate() {
                for col in 0..5 {
                    if (bits >> (4 - col)) & 1 == 1 {
                        let px = cur_x + col * scale;
                        let py = cur_y + row as i32 * scale;
                        if px >= 0 && px < w && py >= 0 && py < h {
                            img.put_pixel(px as u32, py as u32, fg);
                        }
                    }
                }
            }
        }
        cur_x += glyph_w + spacing;
    }
}

/// 5x7 清晰数字点阵
fn digit_bitmap(ch: char) -> Option<[u8; 7]> {
    Some(match ch {
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_draw_som_overlay() {
        let mut img = RgbImage::new(640, 360);
        let el = UiElement {
            id: 12,
            control_type: "Button".into(),
            name: "Submit".into(),
            automation_id: String::new(),
            value: String::new(),
            rect: Rect::new(100, 100, 200, 80),
            is_enabled: true,
            is_offscreen: false,
        };
        draw_som_overlay(&mut img, &[el], Rect::new(0, 0, 1280, 720));
        // 左上角框边像素应被染成按钮亮青色
        assert_eq!(*img.get_pixel(50, 50), Rgb([0, 210, 255]));
    }
}
