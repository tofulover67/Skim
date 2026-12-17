//! A nested, squarified treemap: every file and folder as a rectangle sized by disk space.

use crate::index::*;
use eframe::egui::{Color32, Pos2, Rect, pos2, vec2};

pub struct Tile {
    pub rect: Rect,
    pub node: u32,
    /// Folders that are drawn as a frame with their contents inside.
    pub frame: bool,
}

pub const HEADER: f32 = 17.0;
const MAX_TILES: usize = 20_000;

/// File groups shown by color. Only three hues, because any two tiles can end up side by side
/// and more than three cannot all be told apart with color-blind vision.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Media,
    Archive,
    App,
    Other,
}

impl Kind {
    pub const ALL: [(Kind, &str); 4] = [
        (Kind::Media, "Video, images, audio"),
        (Kind::Archive, "Archives, disk images"),
        (Kind::App, "Apps, system"),
        (Kind::Other, "Everything else"),
    ];

    pub fn of_ext(ext: &str) -> Kind {
        match ext.to_ascii_lowercase().as_str() {
            "mp4" | "mkv" | "avi" | "mov" | "wmv" | "webm" | "m4v" | "mpg" | "mpeg" | "ts" | "m2ts" | "flv" | "braw"
            | "r3d" | "mxf" | "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "avif" | "bmp" | "tif" | "tiff"
            | "psd" | "psb" | "raw" | "cr2" | "cr3" | "nef" | "arw" | "dng" | "exr" | "svg" | "mp3" | "wav" | "flac"
            | "m4a" | "aac" | "ogg" | "opus" | "wma" | "aif" | "aiff" => Kind::Media,
            "zip" | "7z" | "rar" | "tar" | "gz" | "xz" | "zst" | "bz2" | "tgz" | "iso" | "img" | "vhd" | "vhdx"
            | "vmdk" | "vdi" | "qcow2" | "wim" | "esd" | "cab" | "pak" | "bak" | "dmg" | "jar" | "nupkg" | "whl" => {
                Kind::Archive
            }
            "exe" | "dll" | "sys" | "msi" | "msix" | "appx" | "msp" | "mui" | "ocx" | "so" | "pdb" | "lib" | "a"
            | "obj" | "o" | "rlib" | "node" | "pyd" | "winmd" | "cat" | "efi" | "etl" | "evtx" => Kind::App,
            _ => Kind::Other,
        }
    }

    pub fn color(self, dark: bool) -> Color32 {
        let (light, dk) = match self {
            Kind::Media => (0x257DE0, 0x338CED),
            Kind::Archive => (0xF47230, 0xE76624),
            Kind::App => (0x00B894, 0x00A888),
            Kind::Other => (0xB9BDC4, 0x5A5E66),
        };
        let c = if dark { dk } else { light };
        Color32::from_rgb((c >> 16) as u8, (c >> 8) as u8, c as u8)
    }
}

pub fn layout(ix: &Index, node: u32, rect: Rect) -> Vec<Tile> {
    let mut out = Vec::new();
    fill(ix, node, rect, &mut out);
    out
}

fn fill(ix: &Index, node: u32, rect: Rect, out: &mut Vec<Tile>) {
    let total = ix.alloc(node);
    if total == 0 || rect.width() < 2.0 || rect.height() < 2.0 {
        return;
    }
    let per_px = total as f64 / rect.area() as f64;
    // Anything smaller than this would be an invisible speck, so do not even sort it.
    let floor = (per_px * 6.0) as u64;
    let mut kids: Vec<(u64, u32)> = ix
        .children(node)
        .filter(|&c| ix.flags(c) & (DELETED | EXTRA_LINK) == 0)
        .map(|c| (ix.alloc(c), c))
        .filter(|&(a, _)| a > floor)
        .collect();
    kids.sort_unstable_by(|a, b| b.cmp(a));
    let areas: Vec<f32> = kids.iter().map(|k| (k.0 as f64 / per_px) as f32).collect();
    for (r, &(_, c)) in squarify(&areas, rect).into_iter().zip(&kids) {
        if out.len() >= MAX_TILES {
            return;
        }
        let nested = ix.is_dir(c) && r.width() > 8.0 && r.height() > 8.0;
        out.push(Tile { rect: r, node: c, frame: nested });
        if nested {
            let mut inner = r.shrink(2.0);
            if has_header(r) {
                inner.min.y = r.min.y + HEADER;
            }
            fill(ix, c, inner, out);
        }
    }
}

pub fn has_header(r: Rect) -> bool {
    r.width() > 48.0 && r.height() > 34.0
}

/// Lays out areas (largest first) in rows along the shorter side, keeping tiles near square.
fn squarify(areas: &[f32], mut space: Rect) -> Vec<Rect> {
    let mut out = Vec::with_capacity(areas.len());
    let mut i = 0;
    while i < areas.len() {
        let side = space.width().min(space.height());
        if side < 0.5 {
            break;
        }
        let worst = |sum: f32, max: f32, min: f32| {
            let s2 = side * side;
            (s2 * max / (sum * sum)).max(sum * sum / (s2 * min))
        };
        let (mut sum, mut n) = (areas[i], 1);
        while let Some(&a) = areas.get(i + n) {
            if worst(sum + a, areas[i], a) > worst(sum, areas[i], areas[i + n - 1]) {
                break;
            }
            sum += a;
            n += 1;
        }
        let wide = space.width() >= space.height();
        let depth = (sum / side).min(if wide { space.width() } else { space.height() });
        let mut at: Pos2 = space.min;
        for &a in &areas[i..i + n] {
            let len = a / sum * side;
            let size = if wide { vec2(depth, len) } else { vec2(len, depth) };
            out.push(Rect::from_min_size(at, size));
            if wide { at.y += len } else { at.x += len }
        }
        space.min = if wide { pos2(space.min.x + depth, space.min.y) } else { pos2(space.min.x, space.min.y + depth) };
        i += n;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_fill_the_space_without_overlap() {
        let space = Rect::from_min_size(pos2(10.0, 20.0), vec2(600.0, 400.0));
        let areas = [60000.0, 60000.0, 40000.0, 30000.0, 20000.0, 20000.0, 10000.0];
        let r = squarify(&areas, space);
        assert_eq!(r.len(), areas.len());
        for (i, a) in r.iter().enumerate() {
            assert!((a.area() - areas[i]).abs() < 2.0, "{i}: {} vs {}", a.area(), areas[i]);
            assert!(space.expand(0.1).contains_rect(*a));
            for b in &r[i + 1..] {
                let o = a.intersect(*b);
                assert!(o.width() <= 0.01 || o.height() <= 0.01, "{a:?} overlaps {b:?}");
            }
        }
    }
}
