//! 为 Windows 可执行文件生成并嵌入图标；其他系统上什么也不做。

#[cfg(windows)]
#[allow(dead_code)]
#[path = "src/icon.rs"]
mod icon;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=src/icon.rs");
    #[cfg(windows)]
    embed_icon();
}

#[cfg(windows)]
fn embed_icon() {
    let path = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("clipsync.ico");
    std::fs::write(&path, ico(&[16, 20, 24, 32, 48, 64])).unwrap();
    winresource::WindowsResource::new()
        .set_icon(path.to_str().unwrap())
        .set("ProductName", "ClipSync")
        .set("FileDescription", "ClipSync")
        .compile()
        .unwrap();
}

/// 把各尺寸的图标打包为 ICO，每张图都是 32 位未压缩位图。
#[cfg(windows)]
fn ico(sizes: &[u32]) -> Vec<u8> {
    let mut directory = Vec::new();
    directory.extend([0u16, 1, sizes.len() as u16].iter().flat_map(|v| v.to_le_bytes()));
    let mut images = Vec::new();
    let first = 6 + 16 * sizes.len();
    for &size in sizes {
        let offset = (first + images.len()) as u32;
        // BITMAPINFOHEADER；高度按惯例加倍，后一半是透明遮罩。
        images.extend([40, size, size * 2].iter().flat_map(|v: &u32| v.to_le_bytes()));
        images.extend([1u16, 32].iter().flat_map(|v| v.to_le_bytes()));
        images.extend([0u8; 24]);
        let pixels = icon::render(icon::CONNECTED, size);
        for row in pixels.chunks_exact(size as usize * 4).rev() {
            for pixel in row.chunks_exact(4) {
                images.extend([pixel[2], pixel[1], pixel[0], pixel[3]]);
            }
        }
        // 遮罩全为 0：透明度由 alpha 通道决定。每行按 4 字节对齐。
        images.extend(vec![0u8; (size.div_ceil(32) * 4 * size) as usize]);

        let length = (first + images.len()) as u32 - offset;
        directory.extend([size as u8, size as u8, 0, 0]);
        directory.extend([1u16, 32].iter().flat_map(|v| v.to_le_bytes()));
        directory.extend([length, offset].iter().flat_map(|v| v.to_le_bytes()));
    }
    directory.extend(images);
    directory
}
