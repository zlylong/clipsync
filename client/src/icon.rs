//! 程序图标和托盘状态图标。用代码绘制，各种尺寸都清晰，也不需要图片文件。
//! build.rs 也会引用本文件来生成可执行文件的图标，因此这里只使用标准库。

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Glyph {
    Clipboard,
    Pause,
    Alert,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Style {
    pub glyph: Glyph,
    pub color: [u8; 3],
}

/// 颜色与设置界面中的状态色一致。形状也不同，不只靠颜色区分。
pub const CONNECTED: Style = Style { glyph: Glyph::Clipboard, color: [0x1f, 0x6f, 0xeb] };
pub const CONNECTING: Style = Style { glyph: Glyph::Clipboard, color: [0x7a, 0x86, 0x94] };
pub const PAUSED: Style = Style { glyph: Glyph::Pause, color: [0x7a, 0x86, 0x94] };
pub const PROBLEM: Style = Style { glyph: Glyph::Alert, color: [0xd9, 0x6b, 0x0b] };

const WHITE: [u8; 3] = [0xff; 3];
/// 每个像素在每个方向上的采样数，用于抗锯齿。
const SAMPLES: u32 = 4;

/// 绘制正方形图标，返回逐行排列的 RGBA 像素。
pub fn render(style: Style, size: u32) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    let step = 1.0 / (size * SAMPLES) as f32;
    for row in 0..size {
        for column in 0..size {
            let mut sum = [0u32; 3];
            let mut covered = 0;
            for sample in 0..SAMPLES * SAMPLES {
                let x = ((column * SAMPLES + sample % SAMPLES) as f32 + 0.5) * step;
                let y = ((row * SAMPLES + sample / SAMPLES) as f32 + 0.5) * step;
                if let Some(color) = color_at(style, x, y) {
                    covered += 1;
                    for (total, channel) in sum.iter_mut().zip(color) {
                        *total += u32::from(channel);
                    }
                }
            }
            // 只按被覆盖的采样取平均色，避免边缘发黑。
            pixels.extend(sum.map(|total| (total / covered.max(1)) as u8));
            pixels.push((covered * 255 / (SAMPLES * SAMPLES)) as u8);
        }
    }
    pixels
}

/// 单位正方形内某一点的颜色；图标以外为 None。
fn color_at(style: Style, x: f32, y: f32) -> Option<[u8; 3]> {
    let inside = |left, top, right, bottom, radius| rounded(x, y, [left, top, right, bottom], radius);
    if !inside(0.02, 0.02, 0.98, 0.98, 0.22) {
        return None;
    }
    let white = match style.glyph {
        Glyph::Clipboard => {
            let clip = inside(0.39, 0.14, 0.61, 0.29, 0.05);
            let clip_gap = inside(0.33, 0.08, 0.67, 0.35, 0.09);
            let board = inside(0.24, 0.21, 0.76, 0.84, 0.08);
            let lines = inside(0.35, 0.45, 0.65, 0.53, 0.03) || inside(0.35, 0.62, 0.56, 0.70, 0.03);
            clip || (board && !clip_gap && !lines)
        }
        Glyph::Pause => {
            inside(0.29, 0.25, 0.43, 0.75, 0.04) || inside(0.57, 0.25, 0.71, 0.75, 0.04)
        }
        Glyph::Alert => {
            inside(0.43, 0.20, 0.57, 0.59, 0.06) || inside(0.43, 0.67, 0.57, 0.81, 0.07)
        }
    };
    Some(if white { WHITE } else { style.color })
}

fn rounded(x: f32, y: f32, [left, top, right, bottom]: [f32; 4], radius: f32) -> bool {
    // 到内缩矩形的距离不超过圆角半径，即在圆角矩形内。
    let dx = (left + radius - x).max(x - (right - radius)).max(0.0);
    let dy = (top + radius - y).max(y - (bottom - radius)).max(0.0);
    dx * dx + dy * dy <= radius * radius
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_every_style() {
        for style in [CONNECTED, CONNECTING, PAUSED, PROBLEM] {
            let pixels = render(style, 32);
            assert_eq!(pixels.len(), 32 * 32 * 4);
            // 角落透明，左侧中部是底色。
            assert_eq!(pixels[3], 0);
            let left = (16 * 32 + 3) * 4;
            assert_eq!(pixels[left..left + 4], [style.color[0], style.color[1], style.color[2], 255]);
        }
    }
}
