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
#import <unistd.h>

// Zero-persistence, zero-focus native macOS Slack desktop bridge.
//
// Invariants:
// - NEVER writes images or OCR text to disk.
// - NEVER logs window titles, channel names, usernames, or message bodies.
// - NEVER steals foreground window focus or moves the cursor during capture.

typedef struct {
    int32_t accessibility_granted;
    int32_t screen_recording_granted;
    int32_t screen_locked;
    int32_t app_running;
    int32_t app_pid;
    int32_t is_focused;
    uint32_t main_window_id;
    double main_x;
    double main_y;
    double main_w;
    double main_h;
    int32_t looks_like_login_window;
    int32_t window_count;
} EmoSlackReadiness;

typedef CGImageRef (*EmoSlackCGWindowListCreateImageFn)(
    CGRect,
    CGWindowListOption,
    CGWindowID,
    CGWindowImageOption
);

static BOOL emo_slack_is_owner(NSString *owner) {
    if (!owner) return NO;
    return [owner isEqualToString:@"Slack"] || [owner hasPrefix:@"Slack"];
}

static BOOL emo_slack_check_screen_locked(void) {
    CFDictionaryRef session = CGSessionCopyCurrentDictionary();
    if (!session) return NO;
    NSDictionary *dict = (__bridge_transfer NSDictionary *)session;
    NSNumber *locked = dict[@"CGSSessionScreenIsLocked"];
    return locked && [locked boolValue];
}

void emo_slack_inspect_readiness(EmoSlackReadiness *out) {
    if (!out) return;
    memset(out, 0, sizeof(*out));

    @autoreleasepool {
        out->accessibility_granted = AXIsProcessTrusted() ? 1 : 0;
        out->screen_recording_granted = CGPreflightScreenCaptureAccess() ? 1 : 0;
        out->screen_locked = emo_slack_check_screen_locked() ? 1 : 0;

        NSRunningApplication *front = [[NSWorkspace sharedWorkspace] frontmostApplication];
        pid_t frontPid = front ? front.processIdentifier : -1;

        NSArray<NSRunningApplication *> *apps =
            [NSRunningApplication runningApplicationsWithBundleIdentifier:@"com.tinyspeck.slackmacgap"];
        if (apps.count > 0) {
            out->app_running = 1;
            out->app_pid = apps.firstObject.processIdentifier;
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

        for (NSDictionary *w in windows) {
            NSString *owner = w[(id)kCGWindowOwnerName];
            NSNumber *pidNum = w[(id)kCGWindowOwnerPID];
            pid_t winPid = pidNum ? pidNum.intValue : -1;
            BOOL matches = emo_slack_is_owner(owner) ||
                           (out->app_pid > 0 && winPid == out->app_pid);
            if (!matches) continue;

            out->app_running = 1;
            if (out->app_pid <= 0 && winPid > 0) {
                out->app_pid = winPid;
            }
            out->window_count += 1;

            NSNumber *layer = w[(id)kCGWindowLayer];
            if (!layer || layer.intValue != 0) continue;

            CGRect b = CGRectZero;
            CFDictionaryRef bDict = (__bridge CFDictionaryRef)w[(id)kCGWindowBounds];
            if (!bDict || !CGRectMakeWithDictionaryRepresentation(bDict, &b)) continue;

            double area = b.size.width * b.size.height;
            uint32_t wid = [w[(id)kCGWindowNumber] unsignedIntValue];

            if (b.size.width >= 480.0 && b.size.height >= 340.0) {
                if (area > bestMainArea) {
                    bestMainArea = area;
                    out->main_window_id = wid;
                    out->main_x = b.origin.x;
                    out->main_y = b.origin.y;
                    out->main_w = b.size.width;
                    out->main_h = b.size.height;
                }
            } else if (b.size.width >= 240.0 && b.size.height >= 280.0) {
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

        if (out->app_pid > 0 && frontPid == out->app_pid) {
            out->is_focused = 1;
        }
    }
}

static CGImageRef emo_slack_capture_sck(uint32_t window_id) {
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
            if (img) result = CGImageRetain(img);
            dispatch_semaphore_signal(sem);
        }];
    }];

    dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 4 * NSEC_PER_SEC));
    return result;
}

static CGImageRef emo_slack_capture_window(uint32_t window_id, int *out_used_sck) {
    if (out_used_sck) *out_used_sck = 0;
    if (window_id == 0) return NULL;

    static EmoSlackCGWindowListCreateImageFn cg_fn = NULL;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        cg_fn = (EmoSlackCGWindowListCreateImageFn)dlsym(RTLD_DEFAULT, "CGWindowListCreateImage");
    });

    if (cg_fn) {
        CGImageRef img = cg_fn(
            CGRectNull,
            kCGWindowListOptionIncludingWindow,
            (CGWindowID)window_id,
            kCGWindowImageBoundsIgnoreFraming
        );
        if (img && CGImageGetWidth(img) > 0 && CGImageGetHeight(img) > 0) {
            return img;
        }
        if (img) CGImageRelease(img);
    }

    CGImageRef sck = emo_slack_capture_sck(window_id);
    if (sck && out_used_sck) *out_used_sck = 1;
    return sck;
}

static double emo_slack_window_scale_factor(uint32_t window_id, size_t full_w) {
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

static BOOL emo_slack_avatar_patch_is_uniform(const uint8_t *rgba, size_t dim) {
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

    // Reject pure vertical sidebar divider stripes (every row identical top-to-bottom)
    // and pure horizontal separator lines (every column identical left-to-right).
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

// Same-frame in-memory avatar cropper (ZERO disk writes, ZERO focus steal, <= 16 KiB JPEG URI).
static NSString *emo_slack_crop_avatar_data_uri(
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

    if (emo_slack_avatar_patch_is_uniform(rgba, out_dim)) {
        CGContextRelease(ctx);
        free(rgba);
        return nil;
    }

    CGImageRef scaled = CGBitmapContextCreateImage(ctx);
    CGContextRelease(ctx);
    free(rgba);
    if (!scaled) return nil;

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

int32_t emo_slack_capture_and_ocr(
    uint32_t window_id,
    int32_t fast_mode,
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
        CGImageRef img = emo_slack_capture_window(window_id, &used_sck);
        if (out_capture_ms) *out_capture_ms = (CFAbsoluteTimeGetCurrent() - tc0) * 1000.0;
        if (out_used_sck) *out_used_sck = used_sck;
        if (!img) return -1;

        size_t full_w = CGImageGetWidth(img);
        size_t full_h = CGImageGetHeight(img);
        if (out_width) *out_width = (int32_t)full_w;
        if (out_height) *out_height = (int32_t)full_h;

        CFAbsoluteTime to0 = CFAbsoluteTimeGetCurrent();
        VNRecognizeTextRequest *req = [[VNRecognizeTextRequest alloc] init];
        req.recognitionLevel = fast_mode
            ? VNRequestTextRecognitionLevelFast
            : VNRequestTextRecognitionLevelAccurate;
        req.recognitionLanguages = @[@"zh-Hans", @"zh-Hant", @"en-US"];
        req.usesLanguageCorrection = !fast_mode;

        VNImageRequestHandler *handler = [[VNImageRequestHandler alloc] initWithCGImage:img options:@{}];
        NSError *err = nil;
        BOOL ok = [handler performRequests:@[req] error:&err];
        if (out_ocr_ms) *out_ocr_ms = (CFAbsoluteTimeGetCurrent() - to0) * 1000.0;

        if (!ok) {
            CGImageRelease(img);
            return -2;
        }

        double scale = emo_slack_window_scale_factor(window_id, full_w);
        double avatar_px = fmax(16.0, fmin(20.0 * scale, (double)full_w * 0.055));
        double avatar_gap_px = 5.5 * scale;
        double min_avatar_x_px = (double)full_w * 0.042;
        int avatar_crops = 0;

        NSMutableArray *boxes = [NSMutableArray arrayWithCapacity:req.results.count];
        for (VNRecognizedTextObservation *obs in req.results) {
            VNRecognizedText *top = [[obs topCandidates:1] firstObject];
            if (!top || top.string.length == 0) continue;
            CGRect bb = obs.boundingBox;
            double gx = bb.origin.x;
            double gy = 1.0 - (bb.origin.y + bb.size.height);
            double gw = bb.size.width;
            double gh = bb.size.height;

            NSString *avatar_uri = nil;
            if (avatar_crops < 40 &&
                gx >= 0.055 && gx <= 0.210 &&
                gy >= 0.105 && gy <= 0.960 &&
                gw >= 0.012) {
                double center_y = (gy + gh * 0.5) * (double)full_h;
                double ax = gx * (double)full_w - avatar_px - avatar_gap_px;
                double ay = center_y - avatar_px * 0.5;
                avatar_uri = emo_slack_crop_avatar_data_uri(
                    img,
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
            }];
            if (avatar_uri) {
                entry[@"avatar"] = avatar_uri;
            }
            [boxes addObject:entry];
        }

        CGImageRelease(img);

        NSDictionary *payload = @{ @"boxes": boxes };
        NSError *jsonErr = nil;
        NSData *jsonData = [NSJSONSerialization dataWithJSONObject:payload options:0 error:&jsonErr];
        if (!jsonData || jsonErr) return -3;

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

void emo_slack_free_string(char *ptr) {
    if (ptr) free(ptr);
}

// Explicitly activate/raise Slack.app ONLY when requested by user-initiated `locate_target`.
// NEVER called during background polling, reading, or silent auto-launch.
int32_t emo_slack_activate_app(int32_t pid) {
    @autoreleasepool {
        NSRunningApplication *app = nil;
        if (pid > 0) {
            app = [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pid];
        }
        if (!app) {
            NSArray<NSRunningApplication *> *apps =
                [NSRunningApplication runningApplicationsWithBundleIdentifier:@"com.tinyspeck.slackmacgap"];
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

int32_t emo_slack_post_key_to_pid(int32_t pid, uint16_t keycode, uint64_t cg_flags) {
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

int32_t emo_slack_post_click_to_pid(int32_t pid, double screen_x, double screen_y) {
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

int32_t emo_slack_clipboard_save_and_set(const char *utf8_text, char **out_prev_text) {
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

int32_t emo_slack_clipboard_restore(const char *prev_text) {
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

int32_t emo_slack_frontmost_pid(void) {
    @autoreleasepool {
        NSRunningApplication *front = [[NSWorkspace sharedWorkspace] frontmostApplication];
        return front ? (int32_t)front.processIdentifier : -1;
    }
}

int32_t emo_slack_activate_pid(int32_t pid) {
    if (pid <= 0) return -1;
    @autoreleasepool {
        NSRunningApplication *app =
            [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pid];
        if (!app) return -2;
        BOOL ok = [app activateWithOptions:NSApplicationActivateIgnoringOtherApps];
        return ok ? 0 : -3;
    }
}

static NSString *emo_slack_ax_copy_string(AXUIElementRef el, CFStringRef attr) {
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

static BOOL emo_slack_ax_get_frame(AXUIElementRef el, CGRect *out_rect) {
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

static NSString *emo_slack_clean_ax_label(NSString *raw) {
    if (!raw) return @"";
    NSString *s = [raw stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]];
    while ([s hasPrefix:@"#"] || [s hasPrefix:@"@"]) {
        s = [[s substringFromIndex:1] stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceCharacterSet]];
    }
    return [s lowercaseString];
}

static BOOL emo_slack_ax_text_matches(NSString *observed, NSString *needleLower) {
    if (!observed || observed.length == 0 || !needleLower || needleLower.length == 0) return NO;
    NSString *obs = emo_slack_clean_ax_label(observed);
    if (obs.length == 0) return NO;
    if ([obs isEqualToString:needleLower]) return YES;
    if (needleLower.length >= 2 && [obs rangeOfString:needleLower].location != NSNotFound) {
        return YES;
    }
    return NO;
}

// Search Slack's Electron AX tree (enabling AXManualAccessibility) for a sidebar row
// matching `query`, invoke AXPress (or click fallback) to navigate to that channel/DM,
// and return its exact screen bounding rect.
// Returns 0 on match, -10 if Accessibility is missing, -1 if not found.
int32_t emo_slack_ax_locate_and_press(
    int32_t pid,
    const char *query,
    int32_t press,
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
                [NSRunningApplication runningApplicationsWithBundleIdentifier:@"com.tinyspeck.slackmacgap"];
            app = apps.firstObject;
        }
        if (!app) return -3;
        pid_t targetPid = app.processIdentifier;

        NSString *rawNeedle = [NSString stringWithUTF8String:query];
        NSString *needle = emo_slack_clean_ax_label(rawNeedle);
        if (!needle || needle.length == 0) return -2;

        AXUIElementRef axApp = AXUIElementCreateApplication(targetPid);
        if (!axApp) return -3;
        AXUIElementSetAttributeValue(axApp, CFSTR("AXManualAccessibility"), kCFBooleanTrue);
        AXUIElementSetAttributeValue(axApp, CFSTR("AXEnhancedUserInterface"), kCFBooleanTrue);

        for (int attempt = 0; attempt < 2; attempt++) {
            if (attempt > 0) {
                usleep(260000);
            }
            CFTypeRef winsRef = NULL;
            if (AXUIElementCopyAttributeValue(axApp, kAXWindowsAttribute, &winsRef) != kAXErrorSuccess || !winsRef) {
                continue;
            }
            NSArray *wins = (__bridge_transfer NSArray *)winsRef;
            if (wins.count == 0) continue;

            AXUIElementRef mainWin = (__bridge AXUIElementRef)wins.firstObject;
            CGRect winRect = CGRectZero;
            if (!emo_slack_ax_get_frame(mainWin, &winRect)) continue;
            double sidebarMaxX = winRect.origin.x + winRect.size.width * 0.36;

            NSMutableArray *queue = [NSMutableArray arrayWithObject:(__bridge id)mainWin];
            NSMutableArray<NSNumber *> *depths = [NSMutableArray arrayWithObject:@0];
            NSUInteger head = 0;
            int visited = 0;
            BOOL sawRows = NO;

            while (head < queue.count && visited < 4000) {
                AXUIElementRef el = (__bridge AXUIElementRef)queue[head];
                int depth = depths[head].intValue;
                head++;
                visited++;

                NSString *role = emo_slack_ax_copy_string(el, kAXRoleAttribute);
                if ([role isEqualToString:@"AXRow"] || [role isEqualToString:@"AXOutlineRow"]) {
                    sawRows = YES;
                }

                NSString *title = emo_slack_ax_copy_string(el, kAXTitleAttribute);
                NSString *desc = emo_slack_ax_copy_string(el, kAXDescriptionAttribute);
                NSString *val = emo_slack_ax_copy_string(el, kAXValueAttribute);

                BOOL textHit = emo_slack_ax_text_matches(title, needle) ||
                               emo_slack_ax_text_matches(desc, needle) ||
                               emo_slack_ax_text_matches(val, needle);
                if (textHit) {
                    CGRect r = CGRectZero;
                    if (emo_slack_ax_get_frame(el, &r) &&
                        r.origin.x >= winRect.origin.x + 24.0 &&
                        r.origin.x < sidebarMaxX &&
                        r.origin.y >= winRect.origin.y + 42.0 &&
                        r.size.width < winRect.size.width * 0.38 &&
                        r.size.height >= 12.0 && r.size.height <= 90.0) {
                        AXUIElementRef chosen = (AXUIElementRef)CFRetain(el);
                        CGRect chosenRect = r;
                        AXUIElementRef cur = el;
                        for (int up = 0; up < 4; up++) {
                            CFTypeRef parentRef = NULL;
                            if (AXUIElementCopyAttributeValue(cur, kAXParentAttribute, &parentRef) != kAXErrorSuccess || !parentRef) {
                                break;
                            }
                            AXUIElementRef parentEl = (AXUIElementRef)parentRef;
                            CGRect pr = CGRectZero;
                            if (emo_slack_ax_get_frame(parentEl, &pr) &&
                                pr.origin.x >= winRect.origin.x + 20.0 &&
                                pr.origin.x < sidebarMaxX &&
                                pr.size.width >= 80.0 && pr.size.width <= winRect.size.width * 0.36 &&
                                pr.size.height >= 20.0 && pr.size.height <= 72.0) {
                                CFRelease(chosen);
                                chosen = (AXUIElementRef)CFRetain(parentEl);
                                chosenRect = pr;
                            }
                            cur = parentEl;
                            CFRelease(parentRef);
                        }

                        if (press != 0) {
                            AXError pe = AXUIElementPerformAction(chosen, kAXPressAction);
                            if (pe != kAXErrorSuccess) {
                                AXUIElementSetAttributeValue(chosen, kAXSelectedAttribute, kCFBooleanTrue);
                                emo_slack_post_click_to_pid(
                                    (int32_t)targetPid,
                                    chosenRect.origin.x + chosenRect.size.width * 0.5,
                                    chosenRect.origin.y + chosenRect.size.height * 0.5
                                );
                            }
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

                if (depth < 18) {
                    CFTypeRef kidsRef = NULL;
                    if (AXUIElementCopyAttributeValue(el, kAXChildrenAttribute, &kidsRef) == kAXErrorSuccess && kidsRef) {
                        NSArray *kids = (__bridge_transfer NSArray *)kidsRef;
                        NSUInteger cap = MIN(kids.count, (NSUInteger)160);
                        for (NSUInteger i = 0; i < cap; i++) {
                            [queue addObject:kids[i]];
                            [depths addObject:@(depth + 1)];
                        }
                    }
                }
            }
            if (sawRows && visited > 120) {
                break;
            }
        }

        CFRelease(axApp);
        return -1;
    }
}
