use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use glide_paint::Painter;
use glide_theme::Color;

use super::app_icon::load_themed_app_icon;

pub(super) const ICON_SIDE: i32 = 96;
const SILHOUETTE_SIDE: i32 = 52;

fn icon_cache_dir() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    base.join("glide-phone-icons")
}

#[must_use]
pub fn is_silhouette_bgra(bgra: &[u8]) -> bool {
    let total_pixels = bgra.len() / 4;
    if total_pixels == 0 {
        return true;
    }
    let mut visible = 0usize;
    let mut opaque = 0usize;
    let mut r_sum = 0u64;
    let mut g_sum = 0u64;
    let mut b_sum = 0u64;

    for px in bgra.chunks_exact(4) {
        let a = px[3];
        if a < 48 {
            continue;
        }
        visible += 1;
        if a >= 200 {
            let a_u16 = u16::from(a);
            let b = ((u16::from(px[0]) * 255) / a_u16).min(255);
            let g = ((u16::from(px[1]) * 255) / a_u16).min(255);
            let r = ((u16::from(px[2]) * 255) / a_u16).min(255);
            opaque += 1;
            r_sum += u64::from(r);
            g_sum += u64::from(g);
            b_sum += u64::from(b);
        }
    }

    if visible == 0 || opaque == 0 {
        return true;
    }
    // An app glyph is a shape on a transparent background; a picture that fills (almost) the
    // whole square, even a flat-coloured avatar, is never one.
    if visible * 100 >= total_pixels * 90 {
        return false;
    }

    let avg_r = (r_sum / (opaque as u64)) as i32;
    let avg_g = (g_sum / (opaque as u64)) as i32;
    let avg_b = (b_sum / (opaque as u64)) as i32;

    let mut uniform_tight = 0usize;
    let mut distinct_tone = 0usize;
    for px in bgra.chunks_exact(4) {
        let a = px[3];
        if a < 200 {
            continue;
        }
        let a_u16 = u16::from(a);
        let b = ((u16::from(px[0]) * 255) / a_u16).min(255) as i32;
        let g = ((u16::from(px[1]) * 255) / a_u16).min(255) as i32;
        let r = ((u16::from(px[2]) * 255) / a_u16).min(255) as i32;
        let dr = (r - avg_r).abs();
        let dg = (g - avg_g).abs();
        let db = (b - avg_b).abs();
        if dr <= 10 && dg <= 10 && db <= 10 {
            uniform_tight += 1;
        }
        if dr > 22 || dg > 22 || db > 22 {
            distinct_tone += 1;
        }
    }

    uniform_tight * 100 >= opaque * 95 && distinct_tone * 100 < opaque
}

const MAX_CACHED_ICON_FILES: usize = 256;

pub(super) fn prune_icon_cache(dir: &std::path::Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok().filter(std::fs::Metadata::is_file)?;
            Some((meta.modified().ok()?, entry.path()))
        })
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort();
    let excess = files.len() - keep;
    for (_, path) in files.into_iter().take(excess) {
        let _ = std::fs::remove_file(path);
    }
}

fn sanitize_hash(hash: &str) -> String {
    hash.chars().filter(char::is_ascii_alphanumeric).take(64).collect()
}

fn resolve_payload_bytes(payload_png: Option<&[u8]>, payload_hash: Option<&str>) -> Option<Vec<u8>> {
    let clean_hash = payload_hash.map(sanitize_hash).filter(|s| !s.is_empty());
    if let Some(bytes) = payload_png.filter(|b| !b.is_empty()) {
        if let Some(hash) = &clean_hash
            && let Ok(dir) = std::fs::create_dir_all(icon_cache_dir()).map(|()| icon_cache_dir())
        {
            let raw_path = dir.join(format!("raw-{hash}.bin"));
            if !raw_path.is_file() {
                let _ = std::fs::write(raw_path, bytes);
                prune_icon_cache(&dir, MAX_CACHED_ICON_FILES);
            }
        }
        return Some(bytes.to_vec());
    }
    let hash = clean_hash?;
    let raw_path = icon_cache_dir().join(format!("raw-{hash}.bin"));
    std::fs::read(raw_path).ok().filter(|b| !b.is_empty())
}

fn decode_payload_rounded(data: &[u8]) -> Option<Vec<u8>> {
    if let Some(rendered) = glide_paint::render_png_rounded(data, ICON_SIDE, 20.0) {
        return Some(rendered);
    }
    glide_paint::decode_cover(data, ICON_SIDE)
}

#[must_use]
pub fn payload_is_rich_avatar(payload_png: Option<&[u8]>) -> bool {
    let Some(bytes) = payload_png else {
        return false;
    };
    let Some(decoded) = decode_payload_rounded(bytes) else {
        return false;
    };
    !is_silhouette_bgra(&decoded)
}

fn brand_app_gradient(app_name: &str) -> (Color, Color) {
    let lower = app_name.trim().to_lowercase();
    match lower.as_str() {
        "telegram" | "telegram x" | "nekogram" | "plus messenger" | "ayugram" | "forkgram" => {
            (Color([0.16, 0.67, 0.93, 1.0]), Color([0.12, 0.58, 0.82, 1.0]))
        }
        "whatsapp" | "whatsapp business" => (Color([0.15, 0.83, 0.40, 1.0]), Color([0.07, 0.55, 0.49, 1.0])),
        "viber" => (Color([0.45, 0.38, 0.95, 1.0]), Color([0.35, 0.27, 0.82, 1.0])),
        "signal" => (Color([0.23, 0.46, 0.94, 1.0]), Color([0.17, 0.36, 0.77, 1.0])),
        "discord" => (Color([0.35, 0.40, 0.95, 1.0]), Color([0.28, 0.32, 0.77, 1.0])),
        "instagram" => (Color([0.96, 0.38, 0.25, 1.0]), Color([0.76, 0.21, 0.52, 1.0])),
        "youtube" | "youtube revanced" | "revanced" => (Color([1.0, 0.12, 0.20, 1.0]), Color([0.80, 0.0, 0.16, 1.0])),
        "gmail" => (Color([0.92, 0.26, 0.21, 1.0]), Color([0.77, 0.13, 0.12, 1.0])),
        "spotify" => (Color([0.11, 0.73, 0.33, 1.0]), Color([0.08, 0.53, 0.24, 1.0])),
        "facebook" | "messenger" | "messages" | "google messages" | "повідомлення" | "sms" => {
            (Color([0.10, 0.52, 0.98, 1.0]), Color([0.05, 0.38, 0.82, 1.0]))
        }
        _ => {
            const PALETTE: [(Color, Color); 6] = [
                (Color([0.18, 0.60, 0.96, 1.0]), Color([0.12, 0.44, 0.82, 1.0])),
                (Color([0.16, 0.72, 0.52, 1.0]), Color([0.10, 0.54, 0.38, 1.0])),
                (Color([0.56, 0.38, 0.96, 1.0]), Color([0.42, 0.26, 0.82, 1.0])),
                (Color([0.94, 0.40, 0.30, 1.0]), Color([0.78, 0.26, 0.18, 1.0])),
                (Color([0.90, 0.58, 0.16, 1.0]), Color([0.76, 0.42, 0.10, 1.0])),
                (Color([0.20, 0.68, 0.76, 1.0]), Color([0.12, 0.50, 0.58, 1.0])),
            ];
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            lower.hash(&mut hasher);
            let idx = usize::try_from(hasher.finish() % (PALETTE.len() as u64)).unwrap_or(0);
            PALETTE[idx]
        }
    }
}

fn composite_subimage_over(dst: &mut [u8], dst_side: i32, src: &[u8], src_side: i32, offset_x: i32, offset_y: i32) {
    for sy in 0..src_side {
        let dy = offset_y + sy;
        if dy < 0 || dy >= dst_side {
            continue;
        }
        for sx in 0..src_side {
            let dx = offset_x + sx;
            if dx < 0 || dx >= dst_side {
                continue;
            }
            let s_idx = ((sy * src_side + sx) * 4) as usize;
            let d_idx = ((dy * dst_side + dx) * 4) as usize;
            let sa = u16::from(src[s_idx + 3]);
            if sa == 0 {
                continue;
            }
            let inv = 255 - sa;
            for c in 0..4 {
                let val = u16::from(src[s_idx + c]) + (u16::from(dst[d_idx + c]) * inv + 127) / 255;
                dst[d_idx + c] = val.min(255) as u8;
            }
        }
    }
}

fn render_brand_tile_with_silhouette(app_name: &str, silhouette_png: Option<&[u8]>) -> Vec<u8> {
    let mut buf = vec![0u8; (ICON_SIDE * ICON_SIDE * 4) as usize];
    let (from, to) = brand_app_gradient(app_name);
    glide_paint::fill_rounded_rect_gradient_over(&mut buf, ICON_SIDE, ICON_SIDE, 6, 6, 84, 84, 1, from, to, 22.0);
    glide_paint::stroke_rounded_rect_over(
        &mut buf,
        ICON_SIDE,
        ICON_SIDE,
        6,
        6,
        84,
        84,
        1,
        1.0,
        22.0,
        Color([1.0, 1.0, 1.0, 0.18]),
    );

    if let Some(png_bytes) = silhouette_png
        && let Some(tinted) = glide_paint::render_png_tinted(png_bytes, SILHOUETTE_SIDE, Color([1.0, 1.0, 1.0, 0.96]))
    {
        let offset = (ICON_SIDE - SILHOUETTE_SIDE) / 2;
        composite_subimage_over(&mut buf, ICON_SIDE, &tinted, SILHOUETTE_SIDE, offset, offset);
        return buf;
    }

    Painter::fill_rounded_rect_over(
        &mut buf,
        ICON_SIDE,
        ICON_SIDE,
        24,
        28,
        48,
        34,
        1,
        Color([1.0, 1.0, 1.0, 0.95]),
        10.0,
    );
    Painter::fill_rounded_rect_over(&mut buf, ICON_SIDE, ICON_SIDE, 32, 38, 32, 4, 1, to, 2.0);
    Painter::fill_rounded_rect_over(&mut buf, ICON_SIDE, ICON_SIDE, 32, 48, 22, 4, 1, to, 2.0);
    buf
}

fn render_base_app_icon(app_name: &str, payload_png: Option<&[u8]>) -> (Vec<u8>, bool) {
    if let Some(png_bytes) = payload_png
        && let Some(rendered) = decode_payload_rounded(png_bytes)
        && !is_silhouette_bgra(&rendered)
    {
        return (rendered, true);
    }

    if let Some(themed) = load_themed_app_icon(app_name) {
        return (themed, false);
    }

    (render_brand_tile_with_silhouette(app_name, payload_png), false)
}

fn overlay_phone_badge(buf: &mut [u8]) {
    Painter::fill_rounded_rect_over(
        buf,
        ICON_SIDE,
        ICON_SIDE,
        50,
        50,
        46,
        46,
        1,
        Color([0.06, 0.07, 0.10, 0.96]),
        23.0,
    );
    Painter::fill_rounded_rect_over(buf, ICON_SIDE, ICON_SIDE, 53, 53, 40, 40, 1, Color([0.23, 0.51, 0.96, 1.0]), 20.0);
    glide_paint::stroke_rounded_rect_over(
        buf,
        ICON_SIDE,
        ICON_SIDE,
        66,
        61,
        14,
        24,
        1,
        2.2,
        3.5,
        Color([1.0, 1.0, 1.0, 1.0]),
    );
    Painter::fill_rounded_rect_over(buf, ICON_SIDE, ICON_SIDE, 71, 64, 4, 2, 1, Color([1.0, 1.0, 1.0, 0.92]), 1.0);
    Painter::fill_rounded_rect_over(buf, ICON_SIDE, ICON_SIDE, 72, 79, 2, 2, 1, Color([1.0, 1.0, 1.0, 0.95]), 1.0);
}

#[must_use]
pub fn build_badged_notification_icon(
    app_name: &str, payload_png: Option<&[u8]>, payload_hash: Option<&str>,
) -> Option<String> {
    build_badged_notification_icon_with_kind(app_name, payload_png, payload_hash).map(|(path, _)| path)
}

pub(super) fn build_badged_notification_icon_with_kind(
    app_name: &str, payload_png: Option<&[u8]>, payload_hash: Option<&str>,
) -> Option<(String, bool)> {
    type Drawn = HashMap<(String, String), (String, bool)>;
    static DRAWN: OnceLock<Mutex<Drawn>> = OnceLock::new();
    let drawn = DRAWN.get_or_init(Mutex::default);
    let key = payload_hash.map(|hash| (app_name.to_string(), hash.to_string()));
    if let Some(known) = key.as_ref().and_then(|key| drawn.lock().ok()?.get(key).cloned())
        && std::path::Path::new(&known.0).is_file()
    {
        return Some(known);
    }

    let dir = icon_cache_dir();
    std::fs::create_dir_all(&dir).ok()?;

    let resolved_bytes = resolve_payload_bytes(payload_png, payload_hash);
    let (mut buf, has_avatar) = render_base_app_icon(app_name, resolved_bytes.as_deref());
    overlay_phone_badge(&mut buf);

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    buf.hash(&mut hasher);
    let file_path = dir.join(format!("notif-{:016x}.png", hasher.finish()));

    if !file_path.is_file() {
        let side_u32 = u32::try_from(ICON_SIDE).ok()?;
        let png_bytes = glide_desktop::image::Image::from_bgra(side_u32, side_u32, buf)?.png().ok()?;
        glide_config::write_atomic(&file_path, &png_bytes, 0o644).ok()?;
        prune_icon_cache(&dir, MAX_CACHED_ICON_FILES);
    }
    let icon = (file_path.to_string_lossy().into_owned(), has_avatar);
    if let (Some(key), Some(_), Ok(mut drawn)) = (key, resolved_bytes, drawn.lock()) {
        if drawn.len() >= MAX_CACHED_ICON_FILES {
            drawn.clear();
        }
        drawn.insert(key, icon.clone());
    }
    Some(icon)
}
