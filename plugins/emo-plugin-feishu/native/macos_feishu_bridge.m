#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <AppKit/AppKit.h>
#import <Vision/Vision.h>
#import <ApplicationServices/ApplicationServices.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <dlfcn.h>
#import <stdint.h>
#import <stdlib.h>
#import <string.h>

// Zero-persistence native macOS Feishu/Lark desktop bridge for explicit `locate_target`.
//
// Invariants:
// - NEVER writes images or OCR text to disk.
// - NEVER logs window titles, contact names, or message bodies.
// - NEVER steals foreground window focus during polling/reading; activation ONLY occurs
//   inside `emo_feishu_activate_app` on explicit user-initiated `locate_target`.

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
    int32_t window_count;
    int32_t app_variant; // 0 = unknown, 1 = Feishu, 2 = Lark
} EmoFeishuReadiness;

typedef CGImageRef (*EmoFeishuCGWindowListCreateImageFn)(
    CGRect,
    CGWindowListOption,
    CGWindowID,
    CGWindowImageOption
);

static int32_t emo_feishu_owner_variant(NSString *owner) {
    if (!owner) return 0;
    if ([owner isEqualToString:@"Feishu"] || [owner isEqualToString:@"飞书"] || [owner hasPrefix:@"Feishu"]) {
        return 1;
    }
    if ([owner isEqualToString:@"Lark"] || [owner hasPrefix:@"Lark"]) {
        return 2;
    }
    return 0;
}

static BOOL emo_feishu_check_screen_locked(void) {
    CFDictionaryRef session = CGSessionCopyCurrentDictionary();
    if (!session) return NO;
    NSDictionary *dict = (__bridge_transfer NSDictionary *)session;
    NSNumber *locked = dict[@"CGSSessionScreenIsLocked"];
    return locked && [locked boolValue];
}

static NSRunningApplication *emo_feishu_find_running_app(int32_t pid, int32_t *out_variant) {
    if (pid > 0) {
        NSRunningApplication *byPid = [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pid];
        if (byPid) {
            if (out_variant) {
                int32_t v = emo_feishu_owner_variant(byPid.localizedName);
                if (v != 0) *out_variant = v;
            }
            return byPid;
        }
    }
    NSArray<NSString *> *bundleIds = @[
        @"com.electron.lark",
        @"com.bytedance.lark",
        @"com.larksuite.larkApp",
        @"com.electron.feishu"
    ];
    for (NSString *bid in bundleIds) {
        NSArray<NSRunningApplication *> *apps =
            [NSRunningApplication runningApplicationsWithBundleIdentifier:bid];
        if (apps.count > 0) {
            NSRunningApplication *app = apps.firstObject;
            if (out_variant) {
                int32_t v = emo_feishu_owner_variant(app.localizedName);
                if (v == 0) {
                    v = [bid containsString:@"larksuite"] ? 2 : 1;
                }
                *out_variant = v;
            }
            return app;
        }
    }
    return nil;
}

void emo_feishu_inspect_readiness(EmoFeishuReadiness *out) {
    if (!out) return;
    memset(out, 0, sizeof(*out));

    @autoreleasepool {
        out->accessibility_granted = AXIsProcessTrusted() ? 1 : 0;
        out->screen_recording_granted = CGPreflightScreenCaptureAccess() ? 1 : 0;
        out->screen_locked = emo_feishu_check_screen_locked() ? 1 : 0;

        NSRunningApplication *front = [[NSWorkspace sharedWorkspace] frontmostApplication];
        pid_t frontPid = front ? front.processIdentifier : -1;

        int32_t detectedVariant = 0;
        NSRunningApplication *running = emo_feishu_find_running_app(0, &detectedVariant);
        if (running) {
            out->app_running = 1;
            out->app_pid = running.processIdentifier;
            out->app_variant = detectedVariant;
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
            int32_t ownerVar = emo_feishu_owner_variant(owner);
            BOOL matches = (ownerVar != 0) || (out->app_pid > 0 && winPid == out->app_pid);
            if (!matches) continue;

            out->app_running = 1;
            if (out->app_pid <= 0 && winPid > 0) {
                out->app_pid = winPid;
            }
            if (ownerVar != 0 && out->app_variant == 0) {
                out->app_variant = ownerVar;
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
            } else if (b.size.width >= 240.0 && b.size.height >= 240.0) {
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
        }

        if (out->app_pid > 0 && frontPid == out->app_pid) {
            out->is_focused = 1;
        }
    }
}

static CGImageRef emo_feishu_capture_sck(uint32_t window_id) {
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

static CGImageRef emo_feishu_capture_window(uint32_t window_id, int *out_used_sck) {
    if (out_used_sck) *out_used_sck = 0;
    if (window_id == 0) return NULL;

    static EmoFeishuCGWindowListCreateImageFn cg_fn = NULL;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        cg_fn = (EmoFeishuCGWindowListCreateImageFn)dlsym(RTLD_DEFAULT, "CGWindowListCreateImage");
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

    CGImageRef sck = emo_feishu_capture_sck(window_id);
    if (sck && out_used_sck) *out_used_sck = 1;
    return sck;
}

int32_t emo_feishu_capture_and_ocr(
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
        CGImageRef img = emo_feishu_capture_window(window_id, &used_sck);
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
        CGImageRelease(img);

        if (!ok) return -2;

        NSMutableArray *boxes = [NSMutableArray arrayWithCapacity:req.results.count];
        for (VNRecognizedTextObservation *obs in req.results) {
            VNRecognizedText *top = [[obs topCandidates:1] firstObject];
            if (!top || top.string.length == 0) continue;
            CGRect bb = obs.boundingBox;
            double gx = bb.origin.x;
            double gy = 1.0 - (bb.origin.y + bb.size.height);
            [boxes addObject:@{
                @"text": top.string,
                @"x": @(gx),
                @"y": @(gy),
                @"w": @(bb.size.width),
                @"h": @(bb.size.height),
                @"confidence": @(top.confidence),
            }];
        }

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

void emo_feishu_free_string(char *ptr) {
    if (ptr) free(ptr);
}

// Explicitly activate/raise Feishu.app / Lark.app ONLY when requested by user-initiated `locate_target`.
// NEVER called during background polling, reading, or silent auto-launch.
int32_t emo_feishu_activate_app(int32_t pid) {
    @autoreleasepool {
        NSRunningApplication *app = emo_feishu_find_running_app(pid, NULL);
        if (!app) {
            return -1;
        }
        [app unhide];
        BOOL ok = [app activateWithOptions:NSApplicationActivateIgnoringOtherApps];
        return ok ? 0 : -2;
    }
}
