//! The icons of the files on the pages with the files online.
//!
//! The Word, Excel, PowerPoint, and OneNote icons belong to Microsoft, and
//! their license does not allow DriveCraft to give them to other projects. So
//! no such icon is in this repository: macOS gives the icons of the Office
//! apps that the user has, the same ones as in Finder. Without the app (and on
//! Windows and Linux), DriveCraft draws its own icon with the letter and the
//! color that people know.

use std::collections::HashMap;

use drivecraft_core::browse::Kind;
use eframe::egui::{self, Align2, Color32, CornerRadius, Rect, Stroke, StrokeKind, Ui, pos2, vec2};

use crate::icons;
use crate::theme::{Tokens, icon_font, semibold};

/// The icons of macOS, by the extension in lower case, or by the kind for the
/// icon of an app. None: macOS has no special icon.
#[derive(Default)]
pub struct FileIcons {
    files: HashMap<String, Option<egui::TextureHandle>>,
    apps: HashMap<Kind, Option<egui::TextureHandle>>,
}

/// More file types than this never show at one time. A folder with many
/// strange extensions must not fill the memory.
const MOST: usize = 200;

impl FileIcons {
    pub fn file(&mut self, ui: &Ui, rect: Rect, name: &str) {
        let kind = Kind::of(name);
        let ext = match name.rsplit_once('.') {
            Some((_, ext)) if ext.len() <= 8 => ext.to_ascii_lowercase(),
            _ => String::new(),
        };
        if !self.files.contains_key(&ext) {
            if self.files.len() >= MOST {
                self.files.clear();
            }
            let image = system::file(&ext, kind);
            let texture = image.map(|i| load(ui, &ext, i));
            self.files.insert(ext.clone(), texture);
        }
        match &self.files[&ext] {
            Some(texture) => paint(ui, rect, texture),
            None => document(ui, rect, kind),
        }
    }

    /// The icon of an Office app, for the filters.
    pub fn app(&mut self, ui: &Ui, rect: Rect, kind: Kind) {
        let texture = self
            .apps
            .entry(kind)
            .or_insert_with(|| system::app(kind).map(|i| load(ui, "app", i)));
        match texture {
            Some(texture) => paint(ui, rect, texture),
            None => tile(ui, rect, kind),
        }
    }
}

fn load(ui: &Ui, name: &str, image: egui::ColorImage) -> egui::TextureHandle {
    let name = format!("file-icon-{name}");
    ui.ctx()
        .load_texture(name, image, egui::TextureOptions::LINEAR)
}

fn paint(ui: &Ui, rect: Rect, texture: &egui::TextureHandle) {
    let all = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    ui.painter().image(texture.id(), rect, all, Color32::WHITE);
}

/// The letter of an Office app and its color.
fn letter(kind: Kind) -> Option<(&'static str, Color32)> {
    Some(match kind {
        Kind::Word => ("W", Color32::from_rgb(24, 90, 189)),
        Kind::Excel => ("X", Color32::from_rgb(16, 124, 65)),
        Kind::PowerPoint => ("P", Color32::from_rgb(196, 62, 28)),
        Kind::OneNote => ("N", Color32::from_rgb(119, 25, 170)),
        _ => return None,
    })
}

fn tile(ui: &Ui, rect: Rect, kind: Kind) {
    let Some((letter, color)) = letter(kind) else {
        return document(ui, rect, kind);
    };
    let rect = rect.shrink(rect.width() * 0.06);
    let radius = (rect.width() * 0.2) as u8;
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(radius), color);
    let font = semibold(rect.height() * 0.62);
    p.text(
        rect.center(),
        Align2::CENTER_CENTER,
        letter,
        font,
        Color32::WHITE,
    );
}

/// A sheet of paper with the sign of the file type.
fn document(ui: &Ui, rect: Rect, kind: Kind) {
    let tk = Tokens::of(ui);
    let paper = Rect::from_center_size(rect.center(), rect.size() * vec2(0.74, 0.94));
    let radius = CornerRadius::same(3);
    let p = ui.painter();
    p.rect_filled(paper, radius, tk.field);
    let line = Stroke::new(1.0, tk.field_border);
    p.rect_stroke(paper, radius, line, StrokeKind::Inside);
    if letter(kind).is_some() {
        let size = rect.width() * 0.56;
        let min = pos2(rect.left(), rect.bottom() - size - rect.height() * 0.1);
        tile(ui, Rect::from_min_size(min, vec2(size, size)), kind);
        return;
    }
    let (icon, color) = match kind {
        Kind::Pdf => (icons::FILE_TEXT, Color32::from_rgb(200, 40, 40)),
        Kind::Image => (icons::IMAGE, Color32::from_rgb(20, 140, 160)),
        Kind::Video => (icons::VIDEO, Color32::from_rgb(130, 70, 190)),
        Kind::Archive => (icons::ARCHIVE, Color32::from_rgb(170, 120, 20)),
        Kind::Text => (icons::FILE_TEXT, tk.icon),
        _ => (icons::FILE, tk.icon),
    };
    let font = icon_font(rect.height() * 0.46);
    p.text(paper.center(), Align2::CENTER_CENTER, icon, font, color);
}

/// A folder in the color of the OneDrive website.
pub fn folder(ui: &Ui, rect: Rect) {
    let back = Color32::from_rgb(226, 164, 20);
    let front = Color32::from_rgb(255, 203, 61);
    let r = Rect::from_center_size(rect.center(), rect.size() * vec2(0.94, 0.74));
    let p = ui.painter();
    let tab = Rect::from_min_size(r.min, vec2(r.width() * 0.46, r.height() * 0.4));
    p.rect_filled(tab, CornerRadius::same(2), back);
    let body = |top: f32| Rect::from_min_max(pos2(r.left(), r.top() + r.height() * top), r.max);
    p.rect_filled(body(0.14), CornerRadius::same(3), back);
    p.rect_filled(body(0.28), CornerRadius::same(3), front);
}

#[cfg(target_os = "macos")]
mod system {
    use drivecraft_core::browse::Kind;
    use eframe::egui::ColorImage;
    use objc2::AllocAnyThread;
    use objc2_app_kit::{
        NSBitmapImageRep, NSDeviceRGBColorSpace, NSGraphicsContext, NSImage, NSWorkspace,
    };
    use objc2_foundation::{NSPoint, NSRect, NSSize, NSString, NSURL};

    /// The pixels of each side: 32 points on a Retina screen.
    const SIZE: usize = 64;

    /// The address of the Office app for a kind, when the user has it.
    fn office(kind: Kind) -> Option<objc2::rc::Retained<NSURL>> {
        let id = match kind {
            Kind::Word => "com.microsoft.Word",
            Kind::Excel => "com.microsoft.Excel",
            Kind::PowerPoint => "com.microsoft.Powerpoint",
            Kind::OneNote => "com.microsoft.onenote.mac",
            _ => return None,
        };
        NSWorkspace::sharedWorkspace()
            .URLForApplicationWithBundleIdentifier(&NSString::from_str(id))
    }

    pub fn app(kind: Kind) -> Option<ColorImage> {
        let path = office(kind)?.path()?;
        pixels(&NSWorkspace::sharedWorkspace().iconForFile(&path))
    }

    pub fn file(ext: &str, kind: Kind) -> Option<ColorImage> {
        let is_office = matches!(
            kind,
            Kind::Word | Kind::Excel | Kind::PowerPoint | Kind::OneNote
        );
        // Without the app, the icon of macOS is a white sheet.
        if ext.is_empty() || (is_office && office(kind).is_none()) {
            return None;
        }
        // `iconForContentType` needs one more framework and gives the same.
        #[allow(deprecated)]
        let icon = NSWorkspace::sharedWorkspace().iconForFileType(&NSString::from_str(ext));
        pixels(&icon)
    }

    fn pixels(icon: &NSImage) -> Option<ColorImage> {
        // SAFETY: with no planes, AppKit makes the memory for the pixels.
        let bitmap = unsafe {
            NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
                NSBitmapImageRep::alloc(),
                std::ptr::null_mut(),
                SIZE as isize,
                SIZE as isize,
                8,
                4,
                true,
                false,
                NSDeviceRGBColorSpace,
                (SIZE * 4) as isize,
                32,
            )
        }?;
        let context = NSGraphicsContext::graphicsContextWithBitmapImageRep(&bitmap)?;
        NSGraphicsContext::saveGraphicsState_class();
        NSGraphicsContext::setCurrentContext(Some(&context));
        let side = SIZE as f64;
        icon.drawInRect(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(side, side)));
        context.flushGraphics();
        NSGraphicsContext::restoreGraphicsState_class();
        let data = bitmap.bitmapData();
        if data.is_null() {
            return None;
        }
        // SAFETY: the bitmap has SIZE rows of SIZE pixels with 4 bytes, and it
        // lives until the end of this function.
        let data = unsafe { std::slice::from_raw_parts(data, SIZE * SIZE * 4) };
        Some(ColorImage::from_rgba_premultiplied([SIZE, SIZE], data))
    }
}

#[cfg(not(target_os = "macos"))]
mod system {
    use drivecraft_core::browse::Kind;
    use eframe::egui::ColorImage;

    pub fn app(_kind: Kind) -> Option<ColorImage> {
        None
    }

    pub fn file(_ext: &str, _kind: Kind) -> Option<ColorImage> {
        None
    }
}
