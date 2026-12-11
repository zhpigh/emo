#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <ImageIO/ImageIO.h>
#import <AppKit/AppKit.h>
#import <Vision/Vision.h>
#import <ApplicationServices/ApplicationServices.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <dlfcn.h>
#import <math.h>
#import <stdint.h>
#import <stdlib.h>
#import <string.h>

// Zero-persistence, zero-focus native macOS WeChat desktop bridge.
//
// Invariants:
// - NEVER writes images, OCR text, or clipboard contents to disk.
// - NEVER logs any window title, friend name, message body, or clipboard text.
// - NEVER steals foreground window focus or moves the global mouse cursor
//   during read/watch/capture operations.

typedef struct {
    int32_t accessibility_granted;
    int32_t screen_recording_granted;
    int32_t screen_locked;
    int32_t wechat_running;
    int32_t wechat_pid;
    int32_t is_focused;
    uint32_t main_window_id;
    double main_x;
    double main_y;
    double main_w;
    double main_h;
    int32_t looks_like_login_window;
    uint32_t moments_window_id;
    double moments_w;
    double moments_h;
    int32_t wechat_window_count;
} EmoWxReadiness;

typedef struct {
    int32_t ok;
    int32_t used_sck;
    uint64_t full_hash;
    uint64_t conv_list_hash;
    uint64_t chat_pane_hash;
    uint32_t unread_badge_count;
    int32_t width;
    int32_t height;
    double capture_ms;
} EmoWxFingerprint;

typedef CGImageRef (*EmoCGWindowListCreateImageFn)(
    CGRect,
    CGWindowListOption,
    CGWindowID,
    CGWindowImageOption
);

static BOOL emo_is_wechat_owner(NSString *owner) {
    if (!owner) return NO;
    return [owner isEqualToString:@"WeChat"] ||
           [owner isEqualToString:@"微信"] ||
           [owner isEqualToString:@"xwechat_mac"];
}

static BOOL emo_is_moments_title(NSString *title) {
    if (!title) return NO;
    return [title isEqualToString:@"朋友圈"] ||
           [title isEqualToString:@"Moments"] ||
           [title containsString:@"朋友圈"] ||
           [title containsString:@"Moments"];
}

static BOOL emo_check_screen_locked(void) {
    CFDictionaryRef session = CGSessionCopyCurrentDictionary();
    if (!session) {
        return NO;
    }
    NSDictionary *dict = (__bridge_transfer NSDictionary *)session;
    NSNumber *locked = dict[@"CGSSessionScreenIsLocked"];
    return locked && [locked boolValue];
}

void emo_wx_inspect_readiness(EmoWxReadiness *out) {
    if (!out) return;
    memset(out, 0, sizeof(*out));

    @autoreleasepool {
        out->accessibility_granted = AXIsProcessTrusted() ? 1 : 0;
        out->screen_recording_granted = CGPreflightScreenCaptureAccess() ? 1 : 0;
        out->screen_locked = emo_check_screen_locked() ? 1 : 0;

        NSRunningApplication *front = [[NSWorkspace sharedWorkspace] frontmostApplication];
        pid_t frontPid = front ? front.processIdentifier : -1;

        NSArray<NSRunningApplication *> *apps =
            [NSRunningApplication runningApplicationsWithBundleIdentifier:@"com.tencent.xinWeChat"];
        if (apps.count > 0) {
            out->wechat_running = 1;
            out->wechat_pid = apps.firstObject.processIdentifier;
        }

        CFArrayRef list = CGWindowListCopyWindowInfo(
            kCGWindowListOptionAll | kCGWindowListExcludeDesktopElements,
            kCGNullWindowID
        );
        NSArray *windows = (__bridge_transfer NSArray *)list;

        double bestMainArea = 0.0;
        double bestSmallArea = 0.0;
        uint32_t smallWinId = 0;
        CGRect smallBounds = CGRectZero;
        double bestMomentsArea = 0.0;

        for (NSDictionary *w in windows) {
            NSString *owner = w[(id)kCGWindowOwnerName];
            NSNumber *pidNum = w[(id)kCGWindowOwnerPID];
            pid_t winPid = pidNum ? pidNum.intValue : -1;
            BOOL matchesOwner = emo_is_wechat_owner(owner) ||
                                (out->wechat_pid > 0 && winPid == out->wechat_pid);
            if (!matchesOwner) {
                continue;
            }

            out->wechat_running = 1;
            if (out->wechat_pid <= 0 && winPid > 0) {
                out->wechat_pid = winPid;
            }
            out->wechat_window_count += 1;

            NSNumber *layer = w[(id)kCGWindowLayer];
            if (!layer || layer.intValue != 0) {
                continue;
            }

            // Skip completely invisible/hidden helper windows (e.g., closed Qt6 windows after Cmd+W).
            NSNumber *alphaNum = w[(id)kCGWindowAlpha];
            if (alphaNum && alphaNum.doubleValue <= 0.01) {
                continue;
            }
            NSNumber *onscreenNum = w[(id)kCGWindowIsOnscreen];
            BOOL isOnscreen = onscreenNum ? onscreenNum.boolValue : NO;

            CGRect b = CGRectZero;
            CFDictionaryRef bDict = (__bridge CFDictionaryRef)w[(id)kCGWindowBounds];
            if (!bDict || !CGRectMakeWithDictionaryRepresentation(bDict, &b)) {
                continue;
            }
            double area = b.size.width * b.size.height;
            uint32_t wid = [w[(id)kCGWindowNumber] unsignedIntValue];
            NSString *title = w[(id)kCGWindowName];

            if (emo_is_moments_title(title) && b.size.width >= 300.0 && b.size.height >= 300.0) {
                if (area > bestMomentsArea) {
                    bestMomentsArea = area;
                    out->moments_window_id = wid;
                    out->moments_w = b.size.width;
                    out->moments_h = b.size.height;
                }
                continue;
            }

            if (b.size.width >= 500.0 && b.size.height >= 360.0) {
                if (area > bestMainArea) {
                    bestMainArea = area;
                    out->main_window_id = wid;
                    out->main_x = b.origin.x;
                    out->main_y = b.origin.y;
                    out->main_w = b.size.width;
                    out->main_h = b.size.height;
                }
            } else if (isOnscreen && b.size.width >= 240.0 && b.size.height >= 280.0) {
                // Only classify a small window as a QR login prompt when it is genuinely onscreen;
                // offscreen/closed WeChat windows after Cmd+W must NOT falsely report login required.
                if (area > bestSmallArea) {
                    bestSmallArea = area;
                    smallWinId = wid;
                    smallBounds = b;
                }
            }
        }

        if (out->main_window_id == 0 && smallWinId != 0) {
            out->main_window_id = smallWinId;
            out->main_x = smallBounds.origin.x;
            out->main_y = smallBounds.origin.y;
            out->main_w = smallBounds.size.width;
            out->main_h = smallBounds.size.height;
            out->looks_like_login_window = 1;
        }

        if (out->wechat_pid > 0 && frontPid == out->wechat_pid) {
            out->is_focused = 1;
        }
    }
}

static CGImageRef emo_capture_window_sck(uint32_t window_id) {
    __block CGImageRef result = NULL;
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);

    [SCShareableContent getShareableContentExcludingDesktopWindows:YES
                                               onScreenWindowsOnly:NO
                                                 completionHandler:^(SCShareableContent *content, NSError *error) {
        if (error || !content) {
            dispatch_semaphore_signal(sem);
            return;
        }
        SCWindow *target = nil;
        for (SCWindow *sw in content.windows) {
            if (sw.windowID == window_id) {
                target = sw;
                break;
            }
        }
        if (!target) {
            dispatch_semaphore_signal(sem);
            return;
        }
        SCContentFilter *filter = [[SCContentFilter alloc] initWithDesktopIndependentWindow:target];
        SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
        CGRect f = target.frame;
        cfg.width = (size_t)(f.size.width > 0 ? f.size.width * 2.0 : 1280);
        cfg.height = (size_t)(f.size.height > 0 ? f.size.height * 2.0 : 800);
        cfg.scalesToFit = YES;
        cfg.showsCursor = NO;

        [SCScreenshotManager captureImageWithFilter:filter
                                      configuration:cfg
                                  completionHandler:^(CGImageRef img, NSError *capErr) {
            (void)capErr;
            if (img) {
                result = CGImageRetain(img);
            }
            dispatch_semaphore_signal(sem);
        }];
    }];

    dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 4 * NSEC_PER_SEC));
    return result;
}

static CGImageRef emo_capture_window_in_memory(uint32_t window_id, int *out_used_sck) {
    if (out_used_sck) *out_used_sck = 0;
    if (window_id == 0) return NULL;

    // Fast path: official CoreGraphics window-scoped capture (~10-35ms, zero focus steal).
    static EmoCGWindowListCreateImageFn cg_capture_fn = NULL;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        cg_capture_fn = (EmoCGWindowListCreateImageFn)dlsym(RTLD_DEFAULT, "CGWindowListCreateImage");
    });

    if (cg_capture_fn) {
        CGImageRef img = cg_capture_fn(
            CGRectNull,
            kCGWindowListOptionIncludingWindow,
            (CGWindowID)window_id,
            kCGWindowImageBoundsIgnoreFraming
        );
        if (img && CGImageGetWidth(img) > 0 && CGImageGetHeight(img) > 0) {
            return img;
        }
        if (img) {
            CGImageRelease(img);
        }
    }

    // Fallback: official ScreenCaptureKit desktop-independent window capture.
    CGImageRef sck_img = emo_capture_window_sck(window_id);
    if (sck_img && out_used_sck) {
        *out_used_sck = 1;
    }
    return sck_img;
}

static uint8_t *emo_render_rgba_buffer(CGImageRef img, size_t *out_w, size_t *out_h) {
    size_t w = CGImageGetWidth(img);
    size_t h = CGImageGetHeight(img);
    if (w == 0 || h == 0 || w > 8192 || h > 8192) {
        return NULL;
    }
    uint8_t *rgba = (uint8_t *)calloc(w * h, 4);
    if (!rgba) return NULL;

    CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
    CGContextRef ctx = CGBitmapContextCreate(
        rgba,
        w,
        h,
        8,
        w * 4,
        cs,
        kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big
    );
    CGColorSpaceRelease(cs);
    if (!ctx) {
        free(rgba);
        return NULL;
    }
    CGContextDrawImage(ctx, CGRectMake(0, 0, (CGFloat)w, (CGFloat)h), img);
    CGContextRelease(ctx);
    *out_w = w;
    *out_h = h;
    return rgba;
}

static inline uint64_t fnv1a_mix(uint64_t h, uint8_t b) {
    h ^= (uint64_t)b;
    return h * 1099511628211ULL;
}

static inline BOOL is_wechat_red_badge(uint8_t r, uint8_t g, uint8_t b) {
    return r >= 205 && g <= 90 && b <= 90 && (r - g) >= 120;
}

static inline BOOL is_wechat_green_bubble(uint8_t r, uint8_t g, uint8_t b) {
    // Light mode (~#95EC69: r=149, g=236, b=105) or Dark mode (~#3EB575 / #28B561).
    return g >= 135 && g > (uint16_t)r + 22 && g > (uint16_t)b + 20;
}

static NSArray<NSNumber *> *emo_detect_red_badge_ys(const uint8_t *rgba, size_t w, size_t h) {
    NSMutableArray<NSNumber *> *centers = [NSMutableArray array];
    if (!rgba || w < 100 || h < 100) return centers;

    // Avatar unread badge sits near top-right of each avatar in the middle list column.
    size_t x0 = (size_t)(w * 0.085);
    size_t x1 = (size_t)(w * 0.128);
    size_t y0 = (size_t)(h * 0.075);
    size_t y1 = (size_t)(h * 0.985);

    BOOL in_band = NO;
    size_t band_start = 0;
    size_t band_red_pixels = 0;

    for (size_t y = y0; y < y1; y += 2) {
        size_t row_reds = 0;
        for (size_t x = x0; x < x1; x += 2) {
            size_t idx = (y * w + x) * 4;
            if (is_wechat_red_badge(rgba[idx], rgba[idx + 1], rgba[idx + 2])) {
                row_reds++;
            }
        }
        if (row_reds >= 2) {
            if (!in_band) {
                in_band = YES;
                band_start = y;
                band_red_pixels = row_reds;
            } else {
                band_red_pixels += row_reds;
            }
        } else if (in_band) {
            if (band_red_pixels >= 4) {
                double center_y = ((double)(band_start + y) * 0.5) / (double)h;
                [centers addObject:@(center_y)];
            }
            in_band = NO;
            band_red_pixels = 0;
        }
    }
    if (in_band && band_red_pixels >= 4) {
        double center_y = ((double)(band_start + y1) * 0.5) / (double)h;
        [centers addObject:@(center_y)];
    }
    return centers;
}

static NSString *emo_classify_box_bg(
    const uint8_t *rgba,
    size_t w,
    size_t h,
    double nx,
    double ny,
    double nw,
    double nh
) {
    if (!rgba || w < 64 || h < 64) return @"neutral";

    // Sample a small margin around and inside the bounding box.
    double pad_x = 0.006;
    double pad_y = 0.005;
    size_t x0 = (size_t)(fmax(0.0, nx - pad_x) * (double)w);
    size_t x1 = (size_t)(fmin(1.0, nx + nw + pad_x) * (double)w);
    size_t y0 = (size_t)(fmax(0.0, ny - pad_y) * (double)h);
    size_t y1 = (size_t)(fmin(1.0, ny + nh + pad_y) * (double)h);
    if (x1 <= x0 || y1 <= y0) return @"neutral";

    size_t step_x = (x1 - x0) > 24 ? (x1 - x0) / 12 : 2;
    size_t step_y = (y1 - y0) > 12 ? (y1 - y0) / 6 : 2;
    if (step_x == 0) step_x = 1;
    if (step_y == 0) step_y = 1;

    size_t total = 0;
    size_t green_hits = 0;
    size_t red_hits = 0;

    for (size_t y = y0; y < y1; y += step_y) {
        for (size_t x = x0; x < x1; x += step_x) {
            size_t idx = (y * w + x) * 4;
            uint8_t r = rgba[idx];
            uint8_t g = rgba[idx + 1];
            uint8_t b = rgba[idx + 2];
            total++;
            if (is_wechat_green_bubble(r, g, b)) {
                green_hits++;
            } else if (is_wechat_red_badge(r, g, b)) {
                red_hits++;
            }
        }
    }

    if (total == 0) return @"neutral";
    if (green_hits * 100 >= total * 12) return @"green";
    if (red_hits * 100 >= total * 12) return @"red";
    return @"neutral";
}

void emo_wx_capture_fingerprint(uint32_t window_id, EmoWxFingerprint *out) {
    if (!out) return;
    memset(out, 0, sizeof(*out));

    @autoreleasepool {
        CFAbsoluteTime t0 = CFAbsoluteTimeGetCurrent();
        int used_sck = 0;
        CGImageRef img = emo_capture_window_in_memory(window_id, &used_sck);
        out->capture_ms = (CFAbsoluteTimeGetCurrent() - t0) * 1000.0;
        out->used_sck = used_sck;
        if (!img) {
            out->ok = 0;
            return;
        }

        size_t w = 0, h = 0;
        uint8_t *rgba = emo_render_rgba_buffer(img, &w, &h);
        CGImageRelease(img);
        if (!rgba) {
            out->ok = 0;
            return;
        }

        out->width = (int32_t)w;
        out->height = (int32_t)h;

        uint64_t full_h = 14695981039346656037ULL;
        uint64_t conv_h = 14695981039346656037ULL;
        uint64_t chat_h = 14695981039346656037ULL;

        size_t conv_x0 = (size_t)(w * 0.068);
        size_t conv_x1 = (size_t)(w * 0.320);
        size_t chat_x0 = (size_t)(w * 0.320);
        size_t chat_x1 = (size_t)(w * 0.990);
        size_t body_y0 = (size_t)(h * 0.080);
        size_t chat_y1 = (size_t)(h * 0.785);

        for (size_t y = 0; y < h; y += 8) {
            for (size_t x = 0; x < w; x += 8) {
                size_t idx = (y * w + x) * 4;
                // Quantize top 5 bits per channel to ignore subtle subpixel dithering.
                uint8_t r = rgba[idx] & 0xF8;
                uint8_t g = rgba[idx + 1] & 0xF8;
                uint8_t b = rgba[idx + 2] & 0xF8;
                full_h = fnv1a_mix(fnv1a_mix(fnv1a_mix(full_h, r), g), b);
                if (y >= body_y0 && x >= conv_x0 && x < conv_x1) {
                    conv_h = fnv1a_mix(fnv1a_mix(fnv1a_mix(conv_h, r), g), b);
                } else if (y >= body_y0 && y < chat_y1 && x >= chat_x0 && x < chat_x1) {
                    chat_h = fnv1a_mix(fnv1a_mix(fnv1a_mix(chat_h, r), g), b);
                }
            }
        }

        NSArray<NSNumber *> *badges = emo_detect_red_badge_ys(rgba, w, h);
        free(rgba);

        out->full_hash = full_h;
        out->conv_list_hash = conv_h;
        out->chat_pane_hash = chat_h;
        out->unread_badge_count = (uint32_t)badges.count;
        out->ok = 1;
    }
}

static double emo_wx_window_scale_factor(uint32_t window_id, size_t full_w) {
    if (window_id == 0 || full_w == 0) return 2.0;
    CFArrayRef list = CGWindowListCopyWindowInfo(
        kCGWindowListOptionIncludingWindow,
        (CGWindowID)window_id
    );
    if (!list) return 2.0;
    NSArray *wins = (__bridge_transfer NSArray *)list;
    NSDictionary *w = wins.firstObject;
    if (!w) return 2.0;
    CGRect b = CGRectZero;
    CFDictionaryRef bDict = (__bridge CFDictionaryRef)w[(id)kCGWindowBounds];
    if (bDict && CGRectMakeWithDictionaryRepresentation(bDict, &b) && b.size.width > 10.0) {
        double s = (double)full_w / b.size.width;
        if (s >= 0.8 && s <= 4.0) {
            return s;
        }
    }
    return 2.0;
}

static BOOL emo_wx_avatar_patch_is_uniform(const uint8_t *rgba, size_t dim) {
    if (!rgba || dim < 16) return YES;
    size_t margin = 4;
    size_t x0 = margin, x1 = dim - margin;
    size_t y0 = margin, y1 = dim - margin;

    size_t ref_idx = (y0 * dim + x0) * 4;
    int ref_r = (int)rgba[ref_idx];
    int ref_g = (int)rgba[ref_idx + 1];
    int ref_b = (int)rgba[ref_idx + 2];

    uint8_t min_r = 255, max_r = 0;
    uint8_t min_g = 255, max_g = 0;
    uint8_t min_b = 255, max_b = 0;
    double sum_r = 0.0, sum_g = 0.0, sum_b = 0.0;
    double sum_r2 = 0.0, sum_g2 = 0.0, sum_b2 = 0.0;
    size_t non_bg = 0;
    size_t count = 0;

    for (size_t y = y0; y < y1; y++) {
        for (size_t x = x0; x < x1; x++) {
            size_t idx = (y * dim + x) * 4;
            uint8_t r = rgba[idx];
            uint8_t g = rgba[idx + 1];
            uint8_t b = rgba[idx + 2];
            if (r < min_r) min_r = r;
            if (r > max_r) max_r = r;
            if (g < min_g) min_g = g;
            if (g > max_g) max_g = g;
            if (b < min_b) min_b = b;
            if (b > max_b) max_b = b;
            sum_r += (double)r;
            sum_g += (double)g;
            sum_b += (double)b;
            sum_r2 += (double)r * (double)r;
            sum_g2 += (double)g * (double)g;
            sum_b2 += (double)b * (double)b;
            int diff = abs((int)r - ref_r) + abs((int)g - ref_g) + abs((int)b - ref_b);
            if (diff >= 24) {
                non_bg++;
            }
            count++;
        }
    }
    if (count == 0) return YES;

    int max_span = (int)(max_r - min_r);
    if ((int)(max_g - min_g) > max_span) max_span = (int)(max_g - min_g);
    if ((int)(max_b - min_b) > max_span) max_span = (int)(max_b - min_b);
    if (max_span < 18) return YES;

    double n = (double)count;
    double var_r = fmax(0.0, (sum_r2 / n) - (sum_r / n) * (sum_r / n));
    double var_g = fmax(0.0, (sum_g2 / n) - (sum_g / n) * (sum_g / n));
    double var_b = fmax(0.0, (sum_b2 / n) - (sum_b / n) * (sum_b / n));
    double rms_std = sqrt((var_r + var_g + var_b) / 3.0);
    if (rms_std < 6.0) return YES;

    if (non_bg * 100 < count * 4) return YES;

    // Reject pure vertical sidebar divider stripes and pure horizontal separator lines.
    double sum_dy = 0.0;
    size_t dy_count = 0;
    for (size_t y = y0 + 1; y < y1; y++) {
        for (size_t x = x0; x < x1; x++) {
            size_t idx = (y * dim + x) * 4;
            size_t prev = ((y - 1) * dim + x) * 4;
            sum_dy += (double)(abs((int)rgba[idx] - (int)rgba[prev])
                + abs((int)rgba[idx + 1] - (int)rgba[prev + 1])
                + abs((int)rgba[idx + 2] - (int)rgba[prev + 2]));
            dy_count++;
        }
    }
    if (dy_count > 0 && (sum_dy / (double)dy_count) < 1.8) return YES;

    double sum_dx = 0.0;
    size_t dx_count = 0;
    for (size_t y = y0; y < y1; y++) {
        for (size_t x = x0 + 1; x < x1; x++) {
            size_t idx = (y * dim + x) * 4;
            size_t prev = (y * dim + (x - 1)) * 4;
            sum_dx += (double)(abs((int)rgba[idx] - (int)rgba[prev])
                + abs((int)rgba[idx + 1] - (int)rgba[prev + 1])
                + abs((int)rgba[idx + 2] - (int)rgba[prev + 2]));
            dx_count++;
        }
    }
    if (dx_count > 0 && (sum_dx / (double)dx_count) < 1.8) return YES;

    return NO;
}

// Same-frame in-memory avatar cropper:
// Crops a square avatar immediately left of a sidebar row title from the already-captured
// CGImageRef, downscales cleanly to 64x64 in RAM, skips uniform/blank regions, and encodes
// to a <= 16 KiB `data:image/jpeg;base64,...` URI with ZERO temporary files and ZERO disk I/O.
static NSString *emo_wx_crop_avatar_data_uri(
    CGImageRef full_img,
    size_t full_w,
    size_t full_h,
    double raw_x,
    double raw_y,
    double raw_w,
    double raw_h,
    double min_x_px
) {
    if (!full_img || full_w < 64 || full_h < 64 || raw_w < 12.0 || raw_h < 12.0) {
        return nil;
    }
    if (raw_x + raw_w <= min_x_px || raw_y + raw_h <= 0.0 ||
        raw_x >= (double)full_w || raw_y >= (double)full_h) {
        return nil;
    }

    double x0 = floor(fmax(min_x_px, raw_x));
    double y0 = floor(fmax(0.0, raw_y));
    double x1 = ceil(fmin((double)full_w, raw_x + raw_w));
    double y1 = ceil(fmin((double)full_h, raw_y + raw_h));
    double cw = x1 - x0;
    double ch = y1 - y0;
    if (cw < 16.0 || ch < 16.0 || cw < raw_w * 0.65 || ch < raw_h * 0.65) {
        return nil;
    }

    CGImageRef cropped = CGImageCreateWithImageInRect(full_img, CGRectMake(x0, y0, cw, ch));
    if (!cropped) return nil;

    const size_t out_dim = 64;
    uint8_t *rgba = (uint8_t *)calloc(out_dim * out_dim, 4);
    if (!rgba) {
        CGImageRelease(cropped);
        return nil;
    }

    CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
    CGContextRef ctx = CGBitmapContextCreate(
        rgba,
        out_dim,
        out_dim,
        8,
        out_dim * 4,
        cs,
        kCGImageAlphaNoneSkipLast | kCGBitmapByteOrder32Big
    );
    CGColorSpaceRelease(cs);
    if (!ctx) {
        free(rgba);
        CGImageRelease(cropped);
        return nil;
    }

    CGContextSetInterpolationQuality(ctx, kCGInterpolationHigh);
    CGContextDrawImage(ctx, CGRectMake(0, 0, (CGFloat)out_dim, (CGFloat)out_dim), cropped);
    CGImageRelease(cropped);

    if (emo_wx_avatar_patch_is_uniform(rgba, out_dim)) {
        CGContextRelease(ctx);
        free(rgba);
        return nil;
    }

    CGImageRef scaled = CGBitmapContextCreateImage(ctx);
    CGContextRelease(ctx);
    free(rgba);
    if (!scaled) return nil;

    // 23 bytes for "data:image/jpeg;base64," + base64(<=12270 bytes) <= 16384 bytes (16 KiB).
    const size_t max_jpeg_bytes = 12270;
    const double qualities[2] = { 0.78, 0.55 };
    NSString *result = nil;

    for (int qi = 0; qi < 2; qi++) {
        CFMutableDataRef jpeg_data = CFDataCreateMutable(kCFAllocatorDefault, 0);
        if (!jpeg_data) break;
        CGImageDestinationRef dest = CGImageDestinationCreateWithData(
            jpeg_data,
            CFSTR("public.jpeg"),
            1,
            NULL
        );
        if (!dest) {
            CFRelease(jpeg_data);
            break;
        }
        NSDictionary *opts = @{
            (__bridge NSString *)kCGImageDestinationLossyCompressionQuality: @(qualities[qi])
        };
        CGImageDestinationAddImage(dest, scaled, (__bridge CFDictionaryRef)opts);
        BOOL finalized = CGImageDestinationFinalize(dest);
        CFRelease(dest);

        if (finalized) {
            NSData *ns_data = (__bridge NSData *)jpeg_data;
            if (ns_data.length > 0 && ns_data.length <= max_jpeg_bytes) {
                NSString *b64 = [ns_data base64EncodedStringWithOptions:0];
                if (b64 && b64.length > 0 && (b64.length + 23) <= 16384) {
                    result = [@"data:image/jpeg;base64," stringByAppendingString:b64];
                }
            }
        }
        CFRelease(jpeg_data);
        if (result) break;
    }

    CGImageRelease(scaled);
    return result;
}

int32_t emo_wx_capture_and_ocr(
    uint32_t window_id,
    int32_t fast_mode,
    double roi_x,
    double roi_y,
    double roi_w,
    double roi_h,
    char **out_json,
    double *out_capture_ms,
    double *out_ocr_ms,
    int32_t *out_width,
    int32_t *out_height,
    int32_t *out_used_sck
) {
    if (out_json) *out_json = NULL;
    if (out_capture_ms) *out_capture_ms = 0.0;
    if (out_ocr_ms) *out_ocr_ms = 0.0;
    if (out_width) *out_width = 0;
    if (out_height) *out_height = 0;
    if (out_used_sck) *out_used_sck = 0;

    @autoreleasepool {
        CFAbsoluteTime tc0 = CFAbsoluteTimeGetCurrent();
        int used_sck = 0;
        CGImageRef full_img = emo_capture_window_in_memory(window_id, &used_sck);
        double cap_ms = (CFAbsoluteTimeGetCurrent() - tc0) * 1000.0;
        if (out_capture_ms) *out_capture_ms = cap_ms;
        if (out_used_sck) *out_used_sck = used_sck;

        if (!full_img) {
            return -1;
        }

        size_t full_w = CGImageGetWidth(full_img);
        size_t full_h = CGImageGetHeight(full_img);
        if (out_width) *out_width = (int32_t)full_w;
        if (out_height) *out_height = (int32_t)full_h;

        BOOL has_roi = (roi_w > 0.01 && roi_h > 0.01 &&
                        (roi_x > 0.001 || roi_y > 0.001 || roi_w < 0.999 || roi_h < 0.999));

        double eff_x = has_roi ? fmax(0.0, fmin(1.0, roi_x)) : 0.0;
        double eff_y = has_roi ? fmax(0.0, fmin(1.0, roi_y)) : 0.0;
        double eff_w = has_roi ? fmax(0.01, fmin(1.0 - eff_x, roi_w)) : 1.0;
        double eff_h = has_roi ? fmax(0.01, fmin(1.0 - eff_y, roi_h)) : 1.0;

        CGImageRef ocr_img = full_img;
        BOOL owns_crop = NO;
        if (has_roi) {
            CGRect crop_rect = CGRectMake(
                eff_x * (double)full_w,
                eff_y * (double)full_h,
                eff_w * (double)full_w,
                eff_h * (double)full_h
            );
            CGImageRef cropped = CGImageCreateWithImageInRect(full_img, crop_rect);
            if (cropped) {
                ocr_img = cropped;
                owns_crop = YES;
            }
        }

        size_t rgba_w = 0, rgba_h = 0;
        uint8_t *rgba = has_roi ? NULL : emo_render_rgba_buffer(full_img, &rgba_w, &rgba_h);

        CFAbsoluteTime to0 = CFAbsoluteTimeGetCurrent();
        VNRecognizeTextRequest *req = [[VNRecognizeTextRequest alloc] init];
        req.recognitionLevel = fast_mode
            ? VNRequestTextRecognitionLevelFast
            : VNRequestTextRecognitionLevelAccurate;
        req.recognitionLanguages = @[@"zh-Hans", @"zh-Hant", @"en-US"];
        req.usesLanguageCorrection = !fast_mode;

        VNImageRequestHandler *handler = [[VNImageRequestHandler alloc] initWithCGImage:ocr_img options:@{}];
        NSError *err = nil;
        BOOL ok = [handler performRequests:@[req] error:&err];
        double ocr_ms = (CFAbsoluteTimeGetCurrent() - to0) * 1000.0;
        if (out_ocr_ms) *out_ocr_ms = ocr_ms;

        if (owns_crop) {
            CGImageRelease(ocr_img);
        }

        if (!ok) {
            CGImageRelease(full_img);
            if (rgba) free(rgba);
            return -2;
        }

        double scale = has_roi ? 2.0 : emo_wx_window_scale_factor(window_id, full_w);
        double avatar_px = fmax(24.0, fmin(40.0 * scale, (double)full_w * 0.095));
        double avatar_gap_px = 10.0 * scale;
        double min_avatar_x_px = (double)full_w * 0.060;
        int avatar_crops = 0;

        NSMutableArray *boxes = [NSMutableArray arrayWithCapacity:req.results.count];
        for (VNRecognizedTextObservation *obs in req.results) {
            VNRecognizedText *top = [[obs topCandidates:1] firstObject];
            if (!top || top.string.length == 0) continue;

            CGRect bb = obs.boundingBox; // normalized bottom-left inside ocr_img
            double local_x = bb.origin.x;
            double local_y_top = 1.0 - (bb.origin.y + bb.size.height);
            double local_w = bb.size.width;
            double local_h = bb.size.height;

            double gx = eff_x + local_x * eff_w;
            double gy = eff_y + local_y_top * eff_h;
            double gw = local_w * eff_w;
            double gh = local_h * eff_h;

            NSString *bg = rgba
                ? emo_classify_box_bg(rgba, rgba_w, rgba_h, gx, gy, gw, gh)
                : @"neutral";

            NSString *avatar_uri = nil;
            if (!has_roi &&
                avatar_crops < 40 &&
                gx >= 0.095 && gx <= 0.245 &&
                gy >= 0.072 && gy <= 0.960 &&
                gw >= 0.012) {
                double ax = gx * (double)full_w - avatar_px - avatar_gap_px;
                double ay = gy * (double)full_h - 2.0 * scale;
                avatar_uri = emo_wx_crop_avatar_data_uri(
                    full_img,
                    full_w,
                    full_h,
                    ax,
                    ay,
                    avatar_px,
                    avatar_px,
                    min_avatar_x_px
                );
                if (avatar_uri) {
                    avatar_crops++;
                }
            }

            NSMutableDictionary *entry = [NSMutableDictionary dictionaryWithDictionary:@{
                @"text": top.string,
                @"x": @(gx),
                @"y": @(gy),
                @"w": @(gw),
                @"h": @(gh),
                @"confidence": @(top.confidence),
                @"bg": bg,
            }];
            if (avatar_uri) {
                entry[@"avatar"] = avatar_uri;
            }
            [boxes addObject:entry];
        }

        CGImageRelease(full_img);

        NSArray<NSNumber *> *red_badges = rgba
            ? emo_detect_red_badge_ys(rgba, rgba_w, rgba_h)
            : @[];
        if (rgba) free(rgba);

        NSDictionary *payload = @{
            @"boxes": boxes,
            @"red_badge_ys": red_badges,
        };
        NSError *jsonErr = nil;
        NSData *jsonData = [NSJSONSerialization dataWithJSONObject:payload options:0 error:&jsonErr];
        if (!jsonData || jsonErr) {
            return -3;
        }

        if (out_json) {
            char *buf = (char *)malloc(jsonData.length + 1);
            if (!buf) return -4;
            memcpy(buf, jsonData.bytes, jsonData.length);
            buf[jsonData.length] = '\0';
            *out_json = buf;
        }
        return 0;
    }
}

void emo_wx_free_string(char *ptr) {
    if (ptr) {
        free(ptr);
    }
}

int32_t emo_wx_post_key_to_pid(int32_t pid, uint16_t keycode, uint64_t cg_flags) {
    if (pid <= 0) return -1;
    @autoreleasepool {
        CGEventRef down = CGEventCreateKeyboardEvent(NULL, (CGKeyCode)keycode, true);
        CGEventRef up = CGEventCreateKeyboardEvent(NULL, (CGKeyCode)keycode, false);
        if (!down || !up) {
            if (down) CFRelease(down);
            if (up) CFRelease(up);
            return -2;
        }
        if (cg_flags != 0) {
            CGEventSetFlags(down, (CGEventFlags)cg_flags);
            CGEventSetFlags(up, (CGEventFlags)cg_flags);
        }
        CGEventPostToPid((pid_t)pid, down);
        usleep(18000);
        CGEventPostToPid((pid_t)pid, up);
        CFRelease(down);
        CFRelease(up);
        return 0;
    }
}

int32_t emo_wx_post_click_to_pid(int32_t pid, double screen_x, double screen_y) {
    if (pid <= 0) return -1;
    @autoreleasepool {
        CGPoint pt = CGPointMake(screen_x, screen_y);
        CGEventRef down = CGEventCreateMouseEvent(NULL, kCGEventLeftMouseDown, pt, kCGMouseButtonLeft);
        CGEventRef up = CGEventCreateMouseEvent(NULL, kCGEventLeftMouseUp, pt, kCGMouseButtonLeft);
        if (!down || !up) {
            if (down) CFRelease(down);
            if (up) CFRelease(up);
            return -2;
        }
        CGEventPostToPid((pid_t)pid, down);
        usleep(22000);
        CGEventPostToPid((pid_t)pid, up);
        CFRelease(down);
        CFRelease(up);
        return 0;
    }
}

int32_t emo_wx_clipboard_save_and_set(const char *utf8_text, char **out_prev_text) {
    if (out_prev_text) *out_prev_text = NULL;
    if (!utf8_text) return -1;
    @autoreleasepool {
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        NSString *prev = [pb stringForType:NSPasteboardTypeString];
        if (prev && out_prev_text) {
            const char *cstr = [prev UTF8String];
            if (cstr) {
                *out_prev_text = strdup(cstr);
            }
        }
        NSString *next = [NSString stringWithUTF8String:utf8_text];
        if (!next) return -2;
        [pb clearContents];
        BOOL ok = [pb setString:next forType:NSPasteboardTypeString];
        return ok ? 0 : -3;
    }
}

int32_t emo_wx_clipboard_restore(const char *prev_text) {
    @autoreleasepool {
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        [pb clearContents];
        if (prev_text) {
            NSString *str = [NSString stringWithUTF8String:prev_text];
            if (str) {
                [pb setString:str forType:NSPasteboardTypeString];
            }
        }
        return 0;
    }
}

// Explicitly activate/raise WeChat.app ONLY when requested by user-initiated `locate_target`.
// NEVER called during background polling, reading, or silent auto-launch.
int32_t emo_wx_activate_app(int32_t pid) {
    @autoreleasepool {
        NSRunningApplication *app = nil;
        if (pid > 0) {
            app = [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pid];
        }
        if (!app) {
            NSArray<NSRunningApplication *> *apps =
                [NSRunningApplication runningApplicationsWithBundleIdentifier:@"com.tencent.xinWeChat"];
            app = apps.firstObject;
        }
        if (!app) {
            return -1;
        }
        [app unhide];
        BOOL ok = [app activateWithOptions:NSApplicationActivateIgnoringOtherApps];
        return ok ? 0 : -2;
    }
}

static NSString *emo_wx_ax_copy_string(AXUIElementRef el, CFStringRef attr) {
    CFTypeRef val = NULL;
    if (AXUIElementCopyAttributeValue(el, attr, &val) != kAXErrorSuccess || !val) {
        return nil;
    }
    NSString *out = nil;
    if (CFGetTypeID(val) == CFStringGetTypeID()) {
        out = [(__bridge NSString *)val copy];
    }
    CFRelease(val);
    return out;
}

static BOOL emo_wx_ax_get_frame(AXUIElementRef el, CGRect *out_rect) {
    CFTypeRef posVal = NULL;
    CFTypeRef sizeVal = NULL;
    if (AXUIElementCopyAttributeValue(el, kAXPositionAttribute, &posVal) != kAXErrorSuccess || !posVal) {
        return NO;
    }
    if (AXUIElementCopyAttributeValue(el, kAXSizeAttribute, &sizeVal) != kAXErrorSuccess || !sizeVal) {
        CFRelease(posVal);
        return NO;
    }
    CGPoint pt = CGPointZero;
    CGSize sz = CGSizeZero;
    BOOL okPos = (CFGetTypeID(posVal) == AXValueGetTypeID()) &&
                 AXValueGetValue((AXValueRef)posVal, kAXValueCGPointType, &pt);
    BOOL okSz = (CFGetTypeID(sizeVal) == AXValueGetTypeID()) &&
                AXValueGetValue((AXValueRef)sizeVal, kAXValueCGSizeType, &sz);
    CFRelease(posVal);
    CFRelease(sizeVal);
    if (!okPos || !okSz || sz.width <= 1.0 || sz.height <= 1.0) {
        return NO;
    }
    *out_rect = CGRectMake(pt.x, pt.y, sz.width, sz.height);
    return YES;
}

static BOOL emo_wx_ax_text_matches(NSString *observed, NSString *needleLower) {
    if (!observed || observed.length == 0 || !needleLower || needleLower.length == 0) return NO;
    NSString *obs = [[observed stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]] lowercaseString];
    if (obs.length == 0) return NO;
    if ([obs isEqualToString:needleLower]) return YES;
    if (needleLower.length >= 2 && [obs rangeOfString:needleLower].location != NSNotFound) {
        return YES;
    }
    return NO;
}

// Traverse WeChat's AX tree for a sidebar row matching `query` and invoke AXPress / AXSelected
// (with click fallback) so WeChat navigates directly to that conversation.
// Returns 0 on match, -10 if Accessibility is missing, -1 if not found.
int32_t emo_wx_ax_locate_and_select(
    int32_t pid,
    const char *query,
    double *out_x,
    double *out_y,
    double *out_w,
    double *out_h
) {
    if (out_x) *out_x = 0.0;
    if (out_y) *out_y = 0.0;
    if (out_w) *out_w = 0.0;
    if (out_h) *out_h = 0.0;
    if (!AXIsProcessTrusted()) return -10;
    if (!query || query[0] == '\0') return -2;

    @autoreleasepool {
        NSRunningApplication *app = nil;
        if (pid > 0) {
            app = [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pid];
        }
        if (!app) {
            NSArray<NSRunningApplication *> *apps =
                [NSRunningApplication runningApplicationsWithBundleIdentifier:@"com.tencent.xinWeChat"];
            app = apps.firstObject;
        }
        if (!app) return -3;
        pid_t targetPid = app.processIdentifier;

        NSString *needle = [[[NSString stringWithUTF8String:query]
            stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]]
            lowercaseString];
        if (!needle || needle.length == 0) return -2;

        AXUIElementRef axApp = AXUIElementCreateApplication(targetPid);
        if (!axApp) return -3;

        CFTypeRef winsRef = NULL;
        if (AXUIElementCopyAttributeValue(axApp, kAXWindowsAttribute, &winsRef) != kAXErrorSuccess || !winsRef) {
            CFRelease(axApp);
            return -1;
        }
        NSArray *wins = (__bridge_transfer NSArray *)winsRef;
        if (wins.count == 0) {
            CFRelease(axApp);
            return -1;
        }

        AXUIElementRef mainWin = (__bridge AXUIElementRef)wins.firstObject;
        CGRect winRect = CGRectZero;
        if (!emo_wx_ax_get_frame(mainWin, &winRect)) {
            CFRelease(axApp);
            return -1;
        }
        double sidebarMaxX = winRect.origin.x + winRect.size.width * 0.42;

        NSMutableArray *queue = [NSMutableArray arrayWithObject:(__bridge id)mainWin];
        NSMutableArray<NSNumber *> *depths = [NSMutableArray arrayWithObject:@0];
        NSUInteger head = 0;
        int visited = 0;

        while (head < queue.count && visited < 3000) {
            AXUIElementRef el = (__bridge AXUIElementRef)queue[head];
            int depth = depths[head].intValue;
            head++;
            visited++;

            NSString *title = emo_wx_ax_copy_string(el, kAXTitleAttribute);
            NSString *desc = emo_wx_ax_copy_string(el, kAXDescriptionAttribute);
            NSString *val = emo_wx_ax_copy_string(el, kAXValueAttribute);

            BOOL hit = emo_wx_ax_text_matches(title, needle) ||
                       emo_wx_ax_text_matches(desc, needle) ||
                       emo_wx_ax_text_matches(val, needle);
            if (hit) {
                CGRect r = CGRectZero;
                if (emo_wx_ax_get_frame(el, &r) &&
                    r.origin.x >= winRect.origin.x + 28.0 &&
                    r.origin.x < sidebarMaxX &&
                    r.origin.y >= winRect.origin.y + 40.0 &&
                    r.size.width < winRect.size.width * 0.44 &&
                    r.size.height >= 12.0 && r.size.height <= 120.0) {
                    AXUIElementRef chosen = (AXUIElementRef)CFRetain(el);
                    CGRect chosenRect = r;
                    AXUIElementRef cur = el;
                    for (int up = 0; up < 3; up++) {
                        CFTypeRef parentRef = NULL;
                        if (AXUIElementCopyAttributeValue(cur, kAXParentAttribute, &parentRef) != kAXErrorSuccess || !parentRef) {
                            break;
                        }
                        AXUIElementRef parentEl = (AXUIElementRef)parentRef;
                        CGRect pr = CGRectZero;
                        if (emo_wx_ax_get_frame(parentEl, &pr) &&
                            pr.origin.x >= winRect.origin.x + 24.0 &&
                            pr.origin.x < sidebarMaxX &&
                            pr.size.width >= 90.0 && pr.size.width <= winRect.size.width * 0.42 &&
                            pr.size.height >= 32.0 && pr.size.height <= 104.0) {
                            CFRelease(chosen);
                            chosen = (AXUIElementRef)CFRetain(parentEl);
                            chosenRect = pr;
                        }
                        cur = parentEl;
                        CFRelease(parentRef);
                    }

                    AXError pe = AXUIElementPerformAction(chosen, kAXPressAction);
                    AXUIElementSetAttributeValue(chosen, kAXSelectedAttribute, kCFBooleanTrue);
                    if (pe != kAXErrorSuccess) {
                        emo_wx_post_click_to_pid(
                            (int32_t)targetPid,
                            chosenRect.origin.x + chosenRect.size.width * 0.5,
                            chosenRect.origin.y + chosenRect.size.height * 0.5
                        );
                    }

                    if (out_x) *out_x = chosenRect.origin.x;
                    if (out_y) *out_y = chosenRect.origin.y;
                    if (out_w) *out_w = chosenRect.size.width;
                    if (out_h) *out_h = chosenRect.size.height;
                    CFRelease(chosen);
                    CFRelease(axApp);
                    return 0;
                }
            }

            if (depth < 14) {
                CFTypeRef kidsRef = NULL;
                if (AXUIElementCopyAttributeValue(el, kAXChildrenAttribute, &kidsRef) == kAXErrorSuccess && kidsRef) {
                    NSArray *kids = (__bridge_transfer NSArray *)kidsRef;
                    NSUInteger cap = MIN(kids.count, (NSUInteger)120);
                    for (NSUInteger i = 0; i < cap; i++) {
                        [queue addObject:kids[i]];
                        [depths addObject:@(depth + 1)];
                    }
                }
            }
        }

        CFRelease(axApp);
        return -1;
    }
}
