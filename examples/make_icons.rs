//! Regenerates assets/Fenice.icns, assets/Fenice.ico and assets/icon.png from assets/icon.svg.
//! Run with `cargo run --example make_icons` (macOS only: it uses iconutil).

use std::fs;
use std::path::Path;
use std::process::Command;

fn render(tree: &resvg::usvg::Tree, size: u32) -> Vec<u8> {
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size).unwrap();
    let scale = size as f32 / tree.size().width();
    resvg::render(tree, resvg::tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());
    pixmap.encode_png().unwrap()
}

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
    let svg = fs::read(root.join("icon.svg")).unwrap();
    let tree = resvg::usvg::Tree::from_data(&svg, &Default::default()).unwrap();

    // macOS: an .iconset folder turned into .icns by iconutil.
    let iconset = std::env::temp_dir().join("Fenice.iconset");
    let _ = fs::remove_dir_all(&iconset);
    fs::create_dir_all(&iconset).unwrap();
    for size in [16, 32, 128, 256, 512] {
        fs::write(iconset.join(format!("icon_{size}x{size}.png")), render(&tree, size)).unwrap();
        fs::write(iconset.join(format!("icon_{size}x{size}@2x.png")), render(&tree, size * 2)).unwrap();
    }
    let status = Command::new("iconutil")
        .args(["-c", "icns", "-o"])
        .arg(root.join("Fenice.icns"))
        .arg(&iconset)
        .status()
        .unwrap();
    assert!(status.success());
    let _ = fs::remove_dir_all(&iconset);

    // Windows: an .ico holding PNG images, which Windows Vista and later read.
    let images: Vec<(u32, Vec<u8>)> =
        [16, 24, 32, 48, 64, 128, 256].iter().map(|&size| (size, render(&tree, size))).collect();
    let mut ico = vec![0, 0, 1, 0];
    ico.extend((images.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * images.len() as u32;
    for (size, png) in &images {
        let side = if *size >= 256 { 0 } else { *size as u8 };
        ico.extend([side, side, 0, 0]);
        ico.extend(1u16.to_le_bytes()); // colour planes
        ico.extend(32u16.to_le_bytes()); // bits per pixel
        ico.extend((png.len() as u32).to_le_bytes());
        ico.extend(offset.to_le_bytes());
        offset += png.len() as u32;
    }
    for (_, png) in &images {
        ico.extend(png);
    }
    fs::write(root.join("Fenice.ico"), ico).unwrap();
    // The window's header image. gpui 0.2 swaps red and blue when it rasterises an SVG, so the
    // app shows a PNG instead.
    fs::write(root.join("icon.png"), render(&tree, 384)).unwrap();

    // Monochrome glyph for the macOS menu bar (template image) and Windows/Linux system tray.
    let tray_svg = fs::read(root.join("tray-icon.svg")).unwrap();
    let tray_tree = resvg::usvg::Tree::from_data(&tray_svg, &Default::default()).unwrap();
    fs::write(root.join("tray-icon.png"), render(&tray_tree, 44)).unwrap();
    println!("Wrote Fenice.icns, Fenice.ico, icon.png and tray-icon.png");
}
