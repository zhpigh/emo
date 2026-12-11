//! In-memory avatar validation, geometry clamping, uniform-patch rejection,
//! and bounded LRU caching for WeChat desktop conversations & contacts.
//!
//! Privacy & persistence invariants:
//! - Strictly in RAM: NEVER writes avatar bytes or display names to disk.
//! - Redacted `Debug` output: NEVER logs private keys or image payloads.
//! - Strictly bounded data URIs (`<= 16 KiB`) and cache entries (`<= 128`).

use std::collections::{HashMap, VecDeque};
use std::fmt;

use crate::desktop::normalize_title;

/// Maximum encoded byte length of an avatar `data:image/...;base64,...` URI (16 KiB).
pub const MAX_AVATAR_DATA_URI_BYTES: usize = 16 * 1024;

/// Maximum number of cached avatars held in memory per plugin instance.
pub const MAX_AVATAR_CACHE_ENTRIES: usize = 128;

/// Target square dimension (in pixels) for cropped avatar thumbnails.
pub const AVATAR_OUTPUT_DIM: usize = 64;

/// Allowed image data-URI prefixes (no SVG/HTML/arbitrary schemes).
const ALLOWED_DATA_URI_PREFIXES: [&str; 3] = [
    "data:image/jpeg;base64,",
    "data:image/png;base64,",
    "data:image/webp;base64,",
];

/// Validate an in-memory avatar data URI against strict format and size bounds (`<= 16 KiB`).
pub fn validate_avatar_data_uri(uri: &str) -> bool {
    if uri.is_empty() || uri.len() > MAX_AVATAR_DATA_URI_BYTES {
        return false;
    }
    let Some(payload) = ALLOWED_DATA_URI_PREFIXES
        .iter()
        .find_map(|prefix| uri.strip_prefix(prefix))
    else {
        return false;
    };
    if payload.len() < 8 {
        return false;
    }
    payload
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

/// Sanitize an optional avatar URI, returning `Some` only when valid and `<= 16 KiB`.
pub fn sanitize_avatar_data_uri(uri: Option<String>) -> Option<String> {
    uri.filter(|s| validate_avatar_data_uri(s))
}

/// Pixel-space rectangle inside a captured window frame (top-left origin).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// App-calibrated geometry parameters for locating a sidebar row's avatar square
/// immediately to the left of an OCR title bounding box.
#[derive(Debug, Clone, Copy)]
pub struct AvatarCropSpec {
    pub avatar_pt: f64,
    pub gap_pt: f64,
    pub top_offset_pt: f64,
    pub min_x_ratio: f64,
    pub max_width_ratio: f64,
}

/// Calibrated WeChat macOS sidebar avatar geometry (~40x40pt rounded square left of title).
pub const WECHAT_AVATAR_SPEC: AvatarCropSpec = AvatarCropSpec {
    avatar_pt: 40.0,
    gap_pt: 10.0,
    top_offset_pt: -2.0,
    min_x_ratio: 0.060,
    max_width_ratio: 0.095,
};

/// Compute the safely clamped pixel-space avatar crop rect immediately left of a
/// normalized title box `(norm_x, norm_y)` inside a `(frame_w, frame_h)` frame at
/// backing scale `scale`. Returns `None` if out-of-bounds or severely clipped.
pub fn compute_avatar_crop_rect(
    frame_w: usize,
    frame_h: usize,
    scale: f64,
    norm_x: f64,
    norm_y: f64,
    spec: AvatarCropSpec,
) -> Option<PixelRect> {
    if frame_w < 64 || frame_h < 64 || !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let eff_scale = scale.clamp(0.8, 4.0);
    let fw = frame_w as f64;
    let fh = frame_h as f64;
    let avatar_px = (spec.avatar_pt * eff_scale).clamp(24.0, fw * spec.max_width_ratio);
    let gap_px = spec.gap_pt * eff_scale;
    let min_x_px = fw * spec.min_x_ratio;

    let raw_x = norm_x * fw - avatar_px - gap_px;
    let raw_y = norm_y * fh + spec.top_offset_pt * eff_scale;

    if raw_x + avatar_px <= min_x_px || raw_y + avatar_px <= 0.0 || raw_x >= fw || raw_y >= fh {
        return None;
    }

    let x0 = raw_x.max(min_x_px).floor();
    let y0 = raw_y.max(0.0).floor();
    let x1 = (raw_x + avatar_px).min(fw).ceil();
    let y1 = (raw_y + avatar_px).min(fh).ceil();
    let cw = x1 - x0;
    let ch = y1 - y0;

    if cw < 16.0 || ch < 16.0 || cw < avatar_px * 0.65 || ch < avatar_px * 0.65 {
        return None;
    }

    Some(PixelRect {
        x: x0 as u32,
        y: y0 as u32,
        width: cw as u32,
        height: ch as u32,
    })
}

/// Returns `true` when an RGBA square patch (`dim x dim x 4` bytes) is visually uniform/blank
/// and should NOT be emitted as an avatar (mirrors the native macOS bridge check).
pub fn is_uniform_rgba_patch(rgba: &[u8], dim: usize) -> bool {
    if dim < 16 || rgba.len() < dim.saturating_mul(dim).saturating_mul(4) {
        return true;
    }
    let margin = 4usize;
    let (x0, x1) = (margin, dim - margin);
    let (y0, y1) = (margin, dim - margin);

    let ref_idx = (y0 * dim + x0) * 4;
    let ref_r = i32::from(rgba[ref_idx]);
    let ref_g = i32::from(rgba[ref_idx + 1]);
    let ref_b = i32::from(rgba[ref_idx + 2]);

    let (mut min_r, mut max_r) = (u8::MAX, 0u8);
    let (mut min_g, mut max_g) = (u8::MAX, 0u8);
    let (mut min_b, mut max_b) = (u8::MAX, 0u8);
    let (mut sum_r, mut sum_g, mut sum_b) = (0.0f64, 0.0f64, 0.0f64);
    let (mut sum_r2, mut sum_g2, mut sum_b2) = (0.0f64, 0.0f64, 0.0f64);
    let mut non_bg = 0usize;
    let mut count = 0usize;

    for y in y0..y1 {
        for x in x0..x1 {
            let idx = (y * dim + x) * 4;
            let (r, g, b) = (rgba[idx], rgba[idx + 1], rgba[idx + 2]);
            min_r = min_r.min(r);
            max_r = max_r.max(r);
            min_g = min_g.min(g);
            max_g = max_g.max(g);
            min_b = min_b.min(b);
            max_b = max_b.max(b);
            let (rf, gf, bf) = (f64::from(r), f64::from(g), f64::from(b));
            sum_r += rf;
            sum_g += gf;
            sum_b += bf;
            sum_r2 += rf * rf;
            sum_g2 += gf * gf;
            sum_b2 += bf * bf;
            let diff = (i32::from(r) - ref_r).abs()
                + (i32::from(g) - ref_g).abs()
                + (i32::from(b) - ref_b).abs();
            if diff >= 24 {
                non_bg += 1;
            }
            count += 1;
        }
    }
    if count == 0 {
        return true;
    }

    let max_span = (max_r - min_r).max(max_g - min_g).max(max_b - min_b);
    if max_span < 18 {
        return true;
    }

    let n = count as f64;
    let var_r = ((sum_r2 / n) - (sum_r / n).powi(2)).max(0.0);
    let var_g = ((sum_g2 / n) - (sum_g / n).powi(2)).max(0.0);
    let var_b = ((sum_b2 / n) - (sum_b / n).powi(2)).max(0.0);
    let rms_std = ((var_r + var_g + var_b) / 3.0).sqrt();
    if rms_std < 6.0 {
        return true;
    }

    if non_bg * 100 < count * 4 {
        return true;
    }

    let mut sum_dy = 0.0f64;
    let mut dy_count = 0usize;
    for y in (y0 + 1)..y1 {
        for x in x0..x1 {
            let idx = (y * dim + x) * 4;
            let prev = ((y - 1) * dim + x) * 4;
            sum_dy += f64::from(
                (i32::from(rgba[idx]) - i32::from(rgba[prev])).abs()
                    + (i32::from(rgba[idx + 1]) - i32::from(rgba[prev + 1])).abs()
                    + (i32::from(rgba[idx + 2]) - i32::from(rgba[prev + 2])).abs(),
            );
            dy_count += 1;
        }
    }
    if dy_count > 0 && (sum_dy / dy_count as f64) < 1.8 {
        return true;
    }

    let mut sum_dx = 0.0f64;
    let mut dx_count = 0usize;
    for y in y0..y1 {
        for x in (x0 + 1)..x1 {
            let idx = (y * dim + x) * 4;
            let prev = (y * dim + (x - 1)) * 4;
            sum_dx += f64::from(
                (i32::from(rgba[idx]) - i32::from(rgba[prev])).abs()
                    + (i32::from(rgba[idx + 1]) - i32::from(rgba[prev + 1])).abs()
                    + (i32::from(rgba[idx + 2]) - i32::from(rgba[prev + 2])).abs(),
            );
            dx_count += 1;
        }
    }
    dx_count > 0 && (sum_dx / dx_count as f64) < 1.8
}

/// Bounded in-memory LRU cache for cropped conversation/contact avatars.
/// Keyed by normalized display name; evicts least-recently-used entries at `capacity`.
pub struct AvatarCache {
    capacity: usize,
    entries: HashMap<String, String>,
    order: VecDeque<String>,
}

impl Default for AvatarCache {
    fn default() -> Self {
        Self::new(MAX_AVATAR_CACHE_ENTRIES)
    }
}

impl fmt::Debug for AvatarCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AvatarCache")
            .field("len", &self.entries.len())
            .field("capacity", &self.capacity)
            .finish()
    }
}

impl AvatarCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.clamp(1, MAX_AVATAR_CACHE_ENTRIES),
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn normalize_key(key: &str) -> String {
        normalize_title(key).to_lowercase()
    }

    fn touch(&mut self, norm_key: &str) {
        if let Some(pos) = self.order.iter().position(|k| k == norm_key) {
            self.order.remove(pos);
        }
        self.order.push_back(norm_key.to_owned());
    }

    /// Look up a cached avatar by conversation/display name and promote it to MRU.
    pub fn get(&mut self, key: &str) -> Option<String> {
        let norm = Self::normalize_key(key);
        if norm.is_empty() {
            return None;
        }
        let val = self.entries.get(&norm)?.clone();
        self.touch(&norm);
        Some(val)
    }

    /// Peek without mutating LRU ordering (useful for read-only snapshots).
    pub fn peek(&self, key: &str) -> Option<String> {
        let norm = Self::normalize_key(key);
        if norm.is_empty() {
            return None;
        }
        self.entries.get(&norm).cloned()
    }

    /// Insert or refresh a validated avatar data URI, evicting LRU entries if full.
    /// Returns `true` if inserted/updated, `false` if rejected (empty key or invalid URI).
    pub fn insert(&mut self, key: &str, data_uri: String) -> bool {
        let norm = Self::normalize_key(key);
        if norm.is_empty() || !validate_avatar_data_uri(&data_uri) {
            return false;
        }
        if self
            .entries
            .get(&norm)
            .is_some_and(|existing| existing == &data_uri)
        {
            self.touch(&norm);
            return true;
        }
        self.entries.insert(norm.clone(), data_uri);
        self.touch(&norm);
        while self.entries.len() > self.capacity {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            } else {
                break;
            }
        }
        true
    }

    /// Merge a freshly cropped avatar with the LRU cache: caches fresh valid avatars,
    /// or returns the cached avatar if the current frame missed this row.
    pub fn resolve_or_update(&mut self, key: &str, fresh: Option<String>) -> Option<String> {
        if let Some(uri) = sanitize_avatar_data_uri(fresh) {
            self.insert(key, uri.clone());
            Some(uri)
        } else {
            self.get(key)
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_jpeg_uri(tag: &str) -> String {
        format!("data:image/jpeg;base64,/9j/4AAQSkZJRgABAQAAAQABAAD/{tag}")
    }

    #[test]
    fn validates_avatar_data_uri_prefix_chars_and_size_bound() {
        assert!(validate_avatar_data_uri(&sample_jpeg_uri("ABCDEF01")));
        assert!(validate_avatar_data_uri(
            "data:image/png;base64,iVBORw0KGgo="
        ));
        assert!(validate_avatar_data_uri(
            "data:image/webp;base64,UklGRh4AAABX"
        ));

        // Rejects empty, short, non-image, SVG, whitespace, and oversized (> 16 KiB) URIs.
        assert!(!validate_avatar_data_uri(""));
        assert!(!validate_avatar_data_uri("data:image/jpeg;base64,abc"));
        assert!(!validate_avatar_data_uri(
            "data:image/svg+xml;base64,PHN2Zz48L3N2Zz4="
        ));
        assert!(!validate_avatar_data_uri("https://example.com/avatar.jpg"));
        assert!(!validate_avatar_data_uri(
            "data:image/jpeg;base64,AAAA BBBB"
        ));
        assert!(!validate_avatar_data_uri(
            "data:image/jpeg;base64,AAAA\nBBBB"
        ));

        let exact_max = format!(
            "data:image/jpeg;base64,{}",
            "A".repeat(MAX_AVATAR_DATA_URI_BYTES - "data:image/jpeg;base64,".len())
        );
        assert_eq!(exact_max.len(), MAX_AVATAR_DATA_URI_BYTES);
        assert!(validate_avatar_data_uri(&exact_max));

        let too_large = format!("{exact_max}A");
        assert!(!validate_avatar_data_uri(&too_large));
    }

    #[test]
    fn clamps_crop_bounds_and_rejects_out_of_bounds_rects() {
        // Retina 2x WeChat window (1888x1236 px, ~944x618 pt)
        let rect = compute_avatar_crop_rect(1888, 1236, 2.0, 0.124, 0.120, WECHAT_AVATAR_SPEC)
            .expect("normal WeChat row should produce valid crop rect");
        assert!((80..=81).contains(&rect.width));
        assert!((80..=81).contains(&rect.height));
        assert!(rect.x >= (1888.0 * WECHAT_AVATAR_SPEC.min_x_ratio) as u32);
        assert!(rect.x + rect.width <= 1888);
        assert!(rect.y + rect.height <= 1236);

        // 1x non-Retina window (944x618 px)
        let rect_1x = compute_avatar_crop_rect(944, 618, 1.0, 0.124, 0.120, WECHAT_AVATAR_SPEC)
            .expect("1x window should produce 40x40 crop rect");
        assert!((40..=41).contains(&rect_1x.width));
        assert!((40..=41).contains(&rect_1x.height));

        // Near bottom edge (slightly clipped, still >= 65% visible -> clamped safely inside frame)
        let near_bottom =
            compute_avatar_crop_rect(1888, 1236, 2.0, 0.124, 0.950, WECHAT_AVATAR_SPEC)
                .expect("slightly clipped bottom avatar should clamp safely");
        assert!(near_bottom.y + near_bottom.height <= 1236);
        assert!(near_bottom.height >= 52);

        // Completely out-of-bounds / into icon rail / off-bottom -> rejected
        assert!(
            compute_avatar_crop_rect(1888, 1236, 2.0, 0.04, 0.20, WECHAT_AVATAR_SPEC).is_none()
        );
        assert!(
            compute_avatar_crop_rect(1888, 1236, 2.0, 0.124, 0.995, WECHAT_AVATAR_SPEC).is_none()
        );
        assert!(
            compute_avatar_crop_rect(1888, 1236, 2.0, 1.20, 0.20, WECHAT_AVATAR_SPEC).is_none()
        );
        assert!(compute_avatar_crop_rect(32, 32, 2.0, 0.20, 0.20, WECHAT_AVATAR_SPEC).is_none());
    }

    #[test]
    fn rejects_uniform_or_blank_patches_and_accepts_real_avatars() {
        let dim = AVATAR_OUTPUT_DIM;

        // 1. Solid white blank patch -> rejected
        let blank = vec![245u8; dim * dim * 4];
        assert!(is_uniform_rgba_patch(&blank, dim));

        // 2. Subtle +/- 2 noise on dark gray -> rejected
        let mut subtle_noise = vec![32u8; dim * dim * 4];
        for i in 0..(dim * dim) {
            let delta = (i % 3) as u8;
            subtle_noise[i * 4] = 30 + delta;
            subtle_noise[i * 4 + 1] = 30 + delta;
            subtle_noise[i * 4 + 2] = 30 + delta;
            subtle_noise[i * 4 + 3] = 255;
        }
        assert!(is_uniform_rgba_patch(&subtle_noise, dim));

        // 3. Textured avatar (blue tile with bright white center emblem) -> accepted
        let mut avatar = vec![0u8; dim * dim * 4];
        for y in 0..dim {
            for x in 0..dim {
                let idx = (y * dim + x) * 4;
                if (18..46).contains(&x) && (18..46).contains(&y) {
                    avatar[idx] = 250;
                    avatar[idx + 1] = 248;
                    avatar[idx + 2] = 245;
                } else {
                    avatar[idx] = 28;
                    avatar[idx + 1] = 122;
                    avatar[idx + 2] = 232;
                }
                avatar[idx + 3] = 255;
            }
        }
        assert!(!is_uniform_rgba_patch(&avatar, dim));
    }

    #[test]
    fn lru_avatar_cache_enforces_cap_and_evicts_least_recently_used() {
        let mut cache = AvatarCache::new(3);
        assert!(cache.insert("Alice", sample_jpeg_uri("ALICE001")));
        assert!(cache.insert("Bob (5)", sample_jpeg_uri("BOB00002")));
        assert!(cache.insert("Carol", sample_jpeg_uri("CAROL003")));
        assert_eq!(cache.len(), 3);

        // Promote Alice to MRU; Bob becomes LRU
        assert_eq!(cache.get("alice"), Some(sample_jpeg_uri("ALICE001")));

        // Inserting Dave evicts Bob (the LRU), keeping Alice, Carol, Dave
        assert!(cache.insert("Dave", sample_jpeg_uri("DAVE0004")));
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.peek("Bob"), None);
        assert_eq!(cache.peek("Alice"), Some(sample_jpeg_uri("ALICE001")));
        assert_eq!(cache.peek("Carol"), Some(sample_jpeg_uri("CAROL003")));
        assert_eq!(cache.peek("Dave"), Some(sample_jpeg_uri("DAVE0004")));

        // Default capacity caps strictly at 128
        let mut full = AvatarCache::default();
        for i in 0..200 {
            assert!(full.insert(&format!("User {i}"), sample_jpeg_uri(&format!("U{i:06}"))));
        }
        assert_eq!(full.len(), MAX_AVATAR_CACHE_ENTRIES);
        assert_eq!(full.peek("User 0"), None);
        assert!(full.peek("User 199").is_some());

        // Rejects invalid URI without polluting cache
        assert!(!full.insert("Evil", "https://evil.example/x.jpg".into()));

        // Debug output is redacted
        let dbg = format!("{full:?}");
        assert!(!dbg.contains("User 199"));
        assert!(!dbg.contains("data:image/jpeg"));

        full.clear();
        assert!(full.is_empty());
    }
}
