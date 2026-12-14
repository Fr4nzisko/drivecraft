//! Renders the bundled SVG art (app icon, tray icons) to RGBA pixels.

pub const APP_ICON: &str = include_str!("../assets/app-icon.svg");
// The icons of the tray (tray.rs). macOS has the cloud with a badge.
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub const TRAY_IDLE: &str = include_str!("../assets/icons/cloud.svg");
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub const TRAY_SYNCING: &str = include_str!("../assets/icons/cloud-sync.svg");
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub const TRAY_ERROR: &str = include_str!("../assets/icons/cloud-alert.svg");
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub const TRAY_DONE: &str = include_str!("../assets/icons/cloud-check.svg");

/// Straight (not premultiplied) RGBA pixels of a square image.
pub struct Rgba {
    pub pixels: Vec<u8>,
    pub size: u32,
}

pub fn render(svg: &str, size: u32) -> Rgba {
    let pixels = pixmap(svg, size)
        .pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect();
    Rgba { pixels, size }
}

fn pixmap(svg: &str, size: u32) -> resvg::tiny_skia::Pixmap {
    use resvg::{tiny_skia, usvg};
    let tree = usvg::Tree::from_str(svg, &usvg::Options::default()).expect("bundled SVG is valid");
    let mut pixmap = tiny_skia::Pixmap::new(size, size).expect("icon size is not zero");
    let s = tree.size();
    let scale = size as f32 / s.width().max(s.height());
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    pixmap
}

/// A Lucide icon in one color. Lucide icons draw with `currentColor`.
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub fn lucide(svg: &str, color: &str) -> String {
    svg.replace("currentColor", color)
}

/// The cloud of the macOS menu bar with a badge for the state. `glyph` is the
/// path of the white sign in the badge, around its center (0 0). The gap around the badge keeps it
/// clear of the cloud.
#[cfg(target_os = "macos")]
pub fn cloud_with_badge(cloud: &str, badge: &str, glyph: &str) -> String {
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke-linecap="round" stroke-linejoin="round">
  <mask id="gap" maskUnits="userSpaceOnUse" x="0" y="0" width="24" height="24">
    <rect width="24" height="24" fill="#fff"/><circle cx="18.2" cy="17.2" r="6.6" fill="#000"/>
  </mask>
  <g mask="url(#gap)"><path d="M17.5 18H9a7 7 0 1 1 6.71-9h1.79a4.5 4.5 0 1 1 0 9Z" stroke="{cloud}" stroke-width="2"/></g>
  <circle cx="18.2" cy="17.2" r="5.3" fill="{badge}"/>
  <path d="{glyph}" stroke="#fff" stroke-width="1.7" transform="translate(18.2 17.2) scale(.92)"/>
</svg>"##
    )
}

#[cfg(target_os = "macos")]
pub fn png(svg: &str, size: u32) -> Vec<u8> {
    pixmap(svg, size).encode_png().expect("a PNG in memory")
}

#[cfg(test)]
mod tests {
    /// Writes the macOS icon set for the app bundle. To update the icon:
    ///
    /// ```text
    /// cargo test -p drivecraft app_icon_set -- --ignored
    /// iconutil -c icns target/DriveCraft.iconset -o crates/app/assets/DriveCraft.icns
    /// ```
    #[test]
    #[ignore = "writes PNG files; run on demand"]
    fn app_icon_set() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/DriveCraft.iconset");
        std::fs::create_dir_all(&dir).unwrap();
        for size in [16, 32, 128, 256, 512] {
            for (scale, suffix) in [(1, ""), (2, "@2x")] {
                let name = format!("icon_{size}x{size}{suffix}.png");
                super::pixmap(super::APP_ICON, size * scale)
                    .save_png(dir.join(name))
                    .unwrap();
            }
        }
    }
}
