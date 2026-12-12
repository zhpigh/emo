//! Strictly in-memory native macOS `.app` bundle icon extraction.
//!
//! Zero disk writes, zero temp files, zero `NSApplication` activation, zero Dock bounce,
//! and zero focus steal. Uses `NSWorkspace.sharedWorkspace.iconForFile:` + CoreGraphics
//! tight squircle cropping + ImageIO PNG encoding strictly in RAM, so both `.icns` and
//! compiled `Assets.car` (Icon Composer / Asset Catalog) app bundles extract cleanly.
//!
//! On non-macOS platforms this module compiles cleanly with zero external dependencies
//! and returns `None`.

use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
use std::collections::HashMap;
#[cfg(target_os = "macos")]
use std::sync::{Mutex, OnceLock};

/// Resolve the outermost enclosing `*.app` bundle directory for any path inside a
/// macOS application bundle (for example `/Applications/Orca.app/Contents/Resources/...`
/// or `/Applications/Antigravity.app/Contents/Frameworks/Antigravity Helper.app/...`).
pub fn enclosing_app_bundle(path: &Path) -> Option<PathBuf> {
    let mut outermost: Option<PathBuf> = None;
    for ancestor in path.ancestors() {
        let is_app_name = ancestor
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.len() > 4 && n.to_ascii_lowercase().ends_with(".app"));
        if is_app_name {
            outermost = Some(ancestor.to_path_buf());
        }
    }
    outermost.filter(|p| p.is_dir())
}

/// Find the first installed macOS `.app` bundle matching any candidate name or absolute
/// `.app` path in `candidates` (e.g. `["Lark.app", "Feishu.app"]` or
/// `["/System/Applications/Mail.app", "Mail.app"]`).
///
/// Channel-agnostic: callers (such as plugin manifests or plugins themselves) supply the
/// candidate bundle names. Rejects path traversal (`..`) and control characters.
pub fn find_installed_app_bundle(candidates: &[String]) -> Option<PathBuf> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = candidates;
        None
    }

    #[cfg(target_os = "macos")]
    {
        let home_apps = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Applications"));
        let search_dirs: Vec<PathBuf> = [
            Some(PathBuf::from("/Applications")),
            Some(PathBuf::from("/System/Applications")),
            Some(PathBuf::from("/System/Applications/Utilities")),
            home_apps,
        ]
        .into_iter()
        .flatten()
        .collect();

        for raw in candidates {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.len() > 256
                || trimmed.contains("..")
                || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
            {
                continue;
            }
            if trimmed.starts_with('/') {
                let path = PathBuf::from(trimmed);
                if has_app_extension(&path) && path.is_dir() {
                    return Some(path);
                }
                continue;
            }
            if trimmed.contains('/') || trimmed.contains('\\') {
                continue;
            }
            let bundle_name = if trimmed.to_ascii_lowercase().ends_with(".app") {
                trimmed.to_owned()
            } else {
                format!("{trimmed}.app")
            };
            for dir in &search_dirs {
                let candidate = dir.join(&bundle_name);
                if candidate.is_dir() {
                    return Some(candidate);
                }
            }
        }
        None
    }
}

/// Extract a bounded (`<= 32 KiB`), sanitized `data:image/png;base64,...` icon for a
/// macOS `.app` bundle strictly in RAM, cached per canonical bundle path for the
/// lifetime of the process.
pub fn extract_app_icon_data_uri(app_path: &Path) -> Option<String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app_path;
        None
    }

    #[cfg(target_os = "macos")]
    {
        if !app_path.is_dir() {
            return None;
        }
        let key = std::fs::canonicalize(app_path).unwrap_or_else(|_| app_path.to_path_buf());
        let cache = icon_cache();
        if let Ok(guard) = cache.lock()
            && let Some(cached) = guard.get(&key)
        {
            return cached.clone();
        }
        let extracted = macos_impl::extract_png_data_uri(&key);
        if let Ok(mut guard) = cache.lock() {
            // Bound RAM cache defensively even if a host has hundreds of apps.
            if guard.len() >= 256 {
                guard.clear();
            }
            guard.insert(key, extracted.clone());
        }
        extracted
    }
}

/// Channel-agnostic helper: find the first installed `.app` bundle from `host_apps`
/// and extract its real OS icon strictly in RAM.
pub fn resolve_host_apps_icon(host_apps: &[String]) -> Option<String> {
    let bundle = find_installed_app_bundle(host_apps)?;
    extract_app_icon_data_uri(&bundle)
}

#[cfg(target_os = "macos")]
fn has_app_extension(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.len() > 4 && n.to_ascii_lowercase().ends_with(".app"))
}

#[cfg(target_os = "macos")]
fn icon_cache() -> &'static Mutex<HashMap<PathBuf, Option<String>>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Option<String>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use std::ffi::{CString, c_char, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr::{null, null_mut};

    use crate::encode_avatar_data_uri;

    type Id = *mut c_void;
    type Sel = *mut c_void;
    type Class = *mut c_void;
    type CGImageRef = *mut c_void;
    type CGContextRef = *mut c_void;
    type CGColorSpaceRef = *mut c_void;
    type CFTypeRef = *const c_void;
    type CFMutableDataRef = *mut c_void;
    type CFStringRef = *const c_void;
    type CGImageDestinationRef = *mut c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    const K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;
    const K_CG_BITMAP_BYTE_ORDER_32_BIG: u32 = 4 << 12;
    const K_CG_INTERPOLATION_HIGH: i32 = 3;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> Class;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
        fn objc_msgSend();
    }

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn TransformProcessType(psn: *const ProcessSerialNumber, transform_state: u32) -> i32;
    }

    #[repr(C)]
    struct ProcessSerialNumber {
        high_long_of_psn: u32,
        low_long_of_psn: u32,
    }

    const K_CURRENT_PROCESS: u32 = 2;
    const K_PROCESS_TRANSFORM_TO_BACKGROUND_APPLICATION: u32 = 2;

    fn ensure_background_only_process() {
        use std::sync::Once;
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            let psn = ProcessSerialNumber {
                high_long_of_psn: 0,
                low_long_of_psn: K_CURRENT_PROCESS,
            };
            unsafe {
                let _ = TransformProcessType(&psn, K_PROCESS_TRANSFORM_TO_BACKGROUND_APPLICATION);
            }
        });
    }

    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: CFTypeRef);
        fn CFDataCreateMutable(allocator: CFTypeRef, capacity: isize) -> CFMutableDataRef;
        fn CFDataGetLength(the_data: CFMutableDataRef) -> isize;
        fn CFDataGetBytePtr(the_data: CFMutableDataRef) -> *const u8;
        fn CFStringCreateWithCString(
            alloc: CFTypeRef,
            c_str: *const c_char,
            encoding: u32,
        ) -> CFStringRef;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGColorSpaceCreateDeviceRGB() -> CGColorSpaceRef;
        fn CGColorSpaceRelease(space: CGColorSpaceRef);
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: CGColorSpaceRef,
            bitmap_info: u32,
        ) -> CGContextRef;
        fn CGContextRelease(c: CGContextRef);
        fn CGContextSetInterpolationQuality(c: CGContextRef, quality: i32);
        fn CGContextDrawImage(c: CGContextRef, rect: CGRect, image: CGImageRef);
        fn CGBitmapContextCreateImage(c: CGContextRef) -> CGImageRef;
        fn CGImageCreateWithImageInRect(image: CGImageRef, rect: CGRect) -> CGImageRef;
        fn CGImageRelease(image: CGImageRef);
    }

    #[link(name = "ImageIO", kind = "framework")]
    unsafe extern "C" {
        fn CGImageDestinationCreateWithData(
            data: CFMutableDataRef,
            uti: CFStringRef,
            count: usize,
            options: CFTypeRef,
        ) -> CGImageDestinationRef;
        fn CGImageDestinationAddImage(
            idst: CGImageDestinationRef,
            image: CGImageRef,
            properties: CFTypeRef,
        );
        fn CGImageDestinationFinalize(idst: CGImageDestinationRef) -> bool;
    }

    struct AutoreleasePool(*mut c_void);
    impl AutoreleasePool {
        fn new() -> Self {
            Self(unsafe { objc_autoreleasePoolPush() })
        }
    }
    impl Drop for AutoreleasePool {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { objc_autoreleasePoolPop(self.0) };
            }
        }
    }

    /// Compute tight square crop rectangle around the solid squircle (`alpha > 128`),
    /// preserving a small anti-aliased edge margin so standard macOS HIG icons fill
    /// UI slots crisply without shrinking inside the 10% Dock drop-shadow padding.
    fn compute_tight_square_crop(rgba: &[u8], dim: usize) -> CGRect {
        let mut min_x = dim;
        let mut min_y = dim;
        let mut max_x = 0usize;
        let mut max_y = 0usize;
        let mut found = false;

        for y in 0..dim {
            for x in 0..dim {
                let alpha = rgba[(y * dim + x) * 4 + 3];
                if alpha > 128 {
                    found = true;
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }

        if !found {
            return CGRect {
                origin: CGPoint { x: 0.0, y: 0.0 },
                size: CGSize {
                    width: dim as f64,
                    height: dim as f64,
                },
            };
        }

        let pad = 3usize;
        let bw = max_x.saturating_sub(min_x) + 1;
        let bh = max_y.saturating_sub(min_y) + 1;
        let side = (bw.max(bh) + pad * 2).min(dim);
        let cx = (min_x + max_x).div_ceil(2);
        let cy = (min_y + max_y).div_ceil(2);
        let half = side / 2;
        let x0 = cx.saturating_sub(half).min(dim.saturating_sub(side));
        let y0 = cy.saturating_sub(half).min(dim.saturating_sub(side));

        CGRect {
            origin: CGPoint {
                x: x0 as f64,
                y: y0 as f64,
            },
            size: CGSize {
                width: side as f64,
                height: side as f64,
            },
        }
    }

    pub fn extract_png_data_uri(app_path: &Path) -> Option<String> {
        ensure_background_only_process();
        let c_path = CString::new(app_path.as_os_str().as_bytes()).ok()?;
        let _pool = AutoreleasePool::new();

        unsafe {
            let msg0: unsafe extern "C" fn(Id, Sel) -> Id =
                std::mem::transmute(objc_msgSend as *const ());
            let msg1_ptr: unsafe extern "C" fn(Id, Sel, *const c_char) -> Id =
                std::mem::transmute(objc_msgSend as *const ());
            let msg1_id: unsafe extern "C" fn(Id, Sel, Id) -> Id =
                std::mem::transmute(objc_msgSend as *const ());
            let msg3_cg: unsafe extern "C" fn(Id, Sel, *mut CGRect, Id, Id) -> CGImageRef =
                std::mem::transmute(objc_msgSend as *const ());

            let ns_workspace_cls = objc_getClass(c"NSWorkspace".as_ptr());
            let ns_string_cls = objc_getClass(c"NSString".as_ptr());
            if ns_workspace_cls.is_null() || ns_string_cls.is_null() {
                return None;
            }

            let workspace = msg0(
                ns_workspace_cls,
                sel_registerName(c"sharedWorkspace".as_ptr()),
            );
            if workspace.is_null() {
                return None;
            }

            let ns_path = msg1_ptr(
                ns_string_cls,
                sel_registerName(c"stringWithUTF8String:".as_ptr()),
                c_path.as_ptr(),
            );
            if ns_path.is_null() {
                return None;
            }

            let ns_image = msg1_id(
                workspace,
                sel_registerName(c"iconForFile:".as_ptr()),
                ns_path,
            );
            if ns_image.is_null() {
                return None;
            }

            const SRC_DIM: usize = 256;
            let mut proposed = CGRect {
                origin: CGPoint { x: 0.0, y: 0.0 },
                size: CGSize {
                    width: SRC_DIM as f64,
                    height: SRC_DIM as f64,
                },
            };
            let cg_src = msg3_cg(
                ns_image,
                sel_registerName(c"CGImageForProposedRect:context:hints:".as_ptr()),
                &mut proposed,
                null_mut(),
                null_mut(),
            );
            if cg_src.is_null() {
                return None;
            }

            let cs = CGColorSpaceCreateDeviceRGB();
            if cs.is_null() {
                return None;
            }

            let bitmap_info = K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST | K_CG_BITMAP_BYTE_ORDER_32_BIG;
            let mut src_buf = vec![0u8; SRC_DIM * SRC_DIM * 4];
            let src_ctx = CGBitmapContextCreate(
                src_buf.as_mut_ptr().cast::<c_void>(),
                SRC_DIM,
                SRC_DIM,
                8,
                SRC_DIM * 4,
                cs,
                bitmap_info,
            );
            if src_ctx.is_null() {
                CGColorSpaceRelease(cs);
                return None;
            }

            CGContextSetInterpolationQuality(src_ctx, K_CG_INTERPOLATION_HIGH);
            CGContextDrawImage(
                src_ctx,
                CGRect {
                    origin: CGPoint { x: 0.0, y: 0.0 },
                    size: CGSize {
                        width: SRC_DIM as f64,
                        height: SRC_DIM as f64,
                    },
                },
                cg_src,
            );

            let rendered = CGBitmapContextCreateImage(src_ctx);
            CGContextRelease(src_ctx);
            if rendered.is_null() {
                CGColorSpaceRelease(cs);
                return None;
            }

            let crop_rect = compute_tight_square_crop(&src_buf, SRC_DIM);
            let cropped = CGImageCreateWithImageInRect(rendered, crop_rect);
            CGImageRelease(rendered);
            if cropped.is_null() {
                CGColorSpaceRelease(cs);
                return None;
            }

            let png_uti = CFStringCreateWithCString(
                null(),
                c"public.png".as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            if png_uti.is_null() {
                CGImageRelease(cropped);
                CGColorSpaceRelease(cs);
                return None;
            }

            let mut result_uri = None;
            for dim in [96usize, 80, 64, 48] {
                let mut dst_buf = vec![0u8; dim * dim * 4];
                let dst_ctx = CGBitmapContextCreate(
                    dst_buf.as_mut_ptr().cast::<c_void>(),
                    dim,
                    dim,
                    8,
                    dim * 4,
                    cs,
                    bitmap_info,
                );
                if dst_ctx.is_null() {
                    continue;
                }
                CGContextSetInterpolationQuality(dst_ctx, K_CG_INTERPOLATION_HIGH);
                CGContextDrawImage(
                    dst_ctx,
                    CGRect {
                        origin: CGPoint { x: 0.0, y: 0.0 },
                        size: CGSize {
                            width: dim as f64,
                            height: dim as f64,
                        },
                    },
                    cropped,
                );
                let scaled = CGBitmapContextCreateImage(dst_ctx);
                CGContextRelease(dst_ctx);
                if scaled.is_null() {
                    continue;
                }

                let mutable_data = CFDataCreateMutable(null(), 0);
                if mutable_data.is_null() {
                    CGImageRelease(scaled);
                    continue;
                }
                let dest = CGImageDestinationCreateWithData(mutable_data, png_uti, 1, null());
                let encoded = if !dest.is_null() {
                    CGImageDestinationAddImage(dest, scaled, null());
                    let ok = CGImageDestinationFinalize(dest);
                    CFRelease(dest.cast::<c_void>());
                    if ok {
                        let len = CFDataGetLength(mutable_data);
                        let ptr = CFDataGetBytePtr(mutable_data);
                        if len > 0 && !ptr.is_null() {
                            let slice = std::slice::from_raw_parts(ptr, len as usize);
                            encode_avatar_data_uri("image/png", slice)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };

                CFRelease(mutable_data.cast::<c_void>());
                CGImageRelease(scaled);

                if encoded.is_some() {
                    result_uri = encoded;
                    break;
                }
            }

            CFRelease(png_uti);
            CGImageRelease(cropped);
            CGColorSpaceRelease(cs);
            result_uri
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enclosing_app_bundle_handles_nested_helpers_and_non_bundles() {
        assert!(enclosing_app_bundle(Path::new("/usr/local/bin/codex")).is_none());
        #[cfg(target_os = "macos")]
        {
            let mail = Path::new("/System/Applications/Mail.app");
            if mail.is_dir() {
                let deep = mail.join("Contents/MacOS/Mail");
                assert_eq!(enclosing_app_bundle(&deep).as_deref(), Some(mail));
            }
        }
    }

    #[test]
    fn find_installed_app_bundle_rejects_traversal_and_control_chars() {
        let bad = vec![
            "".to_owned(),
            "../WeChat.app".to_owned(),
            "foo/bar.app".to_owned(),
            "bad\x07.app".to_owned(),
        ];
        assert!(find_installed_app_bundle(&bad).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn extracts_real_macos_system_app_icon_within_32kib_budget() {
        let candidates = vec![
            "/System/Applications/Mail.app".to_owned(),
            "Mail.app".to_owned(),
        ];
        let bundle = find_installed_app_bundle(&candidates).expect("Mail.app present on macOS");
        let uri = extract_app_icon_data_uri(&bundle).expect("Mail.app icon extracts in RAM");
        assert!(uri.starts_with("data:image/png;base64,"));
        assert!(uri.len() <= crate::MAX_AVATAR_DATA_URI_BYTES);
        assert_eq!(
            crate::sanitize_avatar_data_uri(&uri).as_deref(),
            Some(uri.as_str())
        );
        // Second call hits RAM cache cleanly.
        assert_eq!(
            extract_app_icon_data_uri(&bundle).as_deref(),
            Some(uri.as_str())
        );
    }
}
