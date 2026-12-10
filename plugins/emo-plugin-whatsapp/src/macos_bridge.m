// Native macOS bridge for local already-logged-in WhatsApp.app (net.whatsapp.WhatsApp).
// Uses ONLY official Apple frameworks:
// - AppKit (NSRunningApplication discovery)
// - CoreGraphics (window metadata + PID-targeted CGEvent input, zero clipboard use)
// - ScreenCaptureKit (background window-only capture into in-memory CGImageRef, zero focus steal)
// - Vision (Apple Silicon on-device VNRecognizeTextRequest OCR strictly in RAM)
// - ApplicationServices (AXUIElement metadata + Notification Center banner monitor)
//
// Invariants:
// - NEVER writes any screenshot, image, or message text to disk or stdout/stderr.
// - NEVER activates or steals focus during read-only operations.
// - NEVER touches the system clipboard.
// - NEVER hooks, injects, or reads WhatsApp local databases.

#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <Vision/Vision.h>
#include <stdlib.h>
#include <string.h>

static NSString *const kWhatsAppBundleID = @"net.whatsapp.WhatsApp";
static NSString *const kNotificationCenterBundleID = @"com.apple.notificationcenterui";
static NSString *const kDockBundleID = @"com.apple.dock";

static char *dup_json_dict(NSDictionary *dict) {
    NSError *err = nil;
    NSData *data = [NSJSONSerialization dataWithJSONObject:dict options:0 error:&err];
    if (!data || err) {
        const char *fallback = "{\"ok\":false,\"error\":\"json serialization failed\"}";
        return strdup(fallback);
    }
    char *out = (char *)malloc(data.length + 1);
    if (!out) {
        return NULL;
    }
    memcpy(out, data.bytes, data.length);
    out[data.length] = '\0';
    return out;
}

void emo_wa_free_string(char *ptr) {
    if (ptr) {
        free(ptr);
    }
}

static NSRunningApplication *find_whatsapp_app(void) {
    NSArray<NSRunningApplication *> *apps =
        [NSRunningApplication runningApplicationsWithBundleIdentifier:kWhatsAppBundleID];
    for (NSRunningApplication *app in apps) {
        if (!app.isTerminated) {
            return app;
        }
    }
    return nil;
}

typedef struct {
    BOOL found;
    pid_t pid;
    CGWindowID window_id;
    CGRect bounds;
    BOOL on_screen;
} WaWindowInfo;

static WaWindowInfo find_whatsapp_cg_window(pid_t pid) {
    WaWindowInfo info = {NO, pid, 0, CGRectZero, NO};
    // Initialize CoreGraphics / SkyLight before any ScreenCaptureKit call.
    (void)CGMainDisplayID();

    CFArrayRef listRef = CGWindowListCopyWindowInfo(kCGWindowListOptionAll | kCGWindowListExcludeDesktopElements,
                                                    kCGNullWindowID);
    if (!listRef) {
        return info;
    }
    NSArray<NSDictionary *> *windows = (__bridge_transfer NSArray<NSDictionary *> *)listRef;
    CGFloat bestArea = 0.0;
    for (NSDictionary *win in windows) {
        NSNumber *ownerPid = win[(id)kCGWindowOwnerPID];
        if (!ownerPid || ownerPid.intValue != pid) {
            continue;
        }
        NSNumber *layer = win[(id)kCGWindowLayer];
        if (!layer || layer.intValue != 0) {
            continue;
        }
        NSDictionary *boundsDict = win[(id)kCGWindowBounds];
        CGRect rect = CGRectZero;
        if (!boundsDict || !CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)boundsDict, &rect)) {
            continue;
        }
        if (rect.size.width < 300.0 || rect.size.height < 200.0) {
            continue;
        }
        CGFloat area = rect.size.width * rect.size.height;
        if (area > bestArea) {
            bestArea = area;
            info.found = YES;
            info.pid = pid;
            info.window_id = [win[(id)kCGWindowNumber] unsignedIntValue];
            info.bounds = rect;
            info.on_screen = [win[(id)kCGWindowIsOnscreen] boolValue];
        }
    }
    return info;
}

// Captures ONLY the WhatsApp.app main window strictly into an in-memory CGImageRef
// using ScreenCaptureKit (background-safe, zero focus steal).
static CGImageRef capture_whatsapp_window_image(WaWindowInfo *outInfo, int64_t *outCapMs) {
    (void)CGMainDisplayID();
    CFAbsoluteTime t0 = CFAbsoluteTimeGetCurrent();

    if (@available(macOS 14.0, *)) {
        __block CGImageRef capturedImage = NULL;
        __block WaWindowInfo scInfo = {NO, outInfo ? outInfo->pid : 0, 0, CGRectZero, NO};
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);

        [SCShareableContent getShareableContentExcludingDesktopWindows:NO
                                                   onScreenWindowsOnly:NO
                                                     completionHandler:^(SCShareableContent *content, NSError *error) {
            if (!content || error) {
                dispatch_semaphore_signal(sem);
                return;
            }
            SCWindow *bestWin = nil;
            CGFloat bestArea = 0.0;
            for (SCWindow *w in content.windows) {
                if (![w.owningApplication.bundleIdentifier isEqualToString:kWhatsAppBundleID]) {
                    continue;
                }
                if (w.frame.size.width < 300.0 || w.frame.size.height < 200.0) {
                    continue;
                }
                CGFloat area = w.frame.size.width * w.frame.size.height;
                if (area > bestArea) {
                    bestArea = area;
                    bestWin = w;
                }
            }
            if (!bestWin) {
                dispatch_semaphore_signal(sem);
                return;
            }
            scInfo.found = YES;
            scInfo.pid = bestWin.owningApplication.processID;
            scInfo.window_id = bestWin.windowID;
            scInfo.bounds = bestWin.frame;
            scInfo.on_screen = bestWin.isOnScreen;

            SCContentFilter *filter = [[SCContentFilter alloc] initWithDesktopIndependentWindow:bestWin];
            SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
            cfg.width = (size_t)MAX(1, (int)(bestWin.frame.size.width * 2.0));
            cfg.height = (size_t)MAX(1, (int)(bestWin.frame.size.height * 2.0));
            cfg.showsCursor = NO;

            [SCScreenshotManager captureImageWithFilter:filter
                                          configuration:cfg
                                      completionHandler:^(CGImageRef image, NSError *capErr) {
                if (image && !capErr) {
                    capturedImage = CGImageRetain(image);
                }
                dispatch_semaphore_signal(sem);
            }];
        }];

        dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(8 * NSEC_PER_SEC)));
        if (outCapMs) {
            *outCapMs = (int64_t)((CFAbsoluteTimeGetCurrent() - t0) * 1000.0);
        }
        if (scInfo.found && outInfo) {
            *outInfo = scInfo;
        }
        if (capturedImage) {
            return capturedImage;
        }
    }

    return NULL;
}

static NSArray<NSDictionary *> *run_vision_ocr(CGImageRef image, int64_t *outOcrMs) {
    if (!image) {
        return @[];
    }
    CFAbsoluteTime t0 = CFAbsoluteTimeGetCurrent();
    NSMutableArray<NSDictionary *> *blocks = [NSMutableArray array];

    VNRecognizeTextRequest *req = [[VNRecognizeTextRequest alloc] init];
    req.recognitionLevel = VNRequestTextRecognitionLevelAccurate;
    req.usesLanguageCorrection = YES;
    if (@available(macOS 13.0, *)) {
        req.automaticallyDetectsLanguage = YES;
    }

    VNImageRequestHandler *handler = [[VNImageRequestHandler alloc] initWithCGImage:image options:@{}];
    NSError *err = nil;
    if ([handler performRequests:@[ req ] error:&err] && !err) {
        for (VNRecognizedTextObservation *obs in req.results) {
            VNRecognizedText *top = [obs topCandidates:1].firstObject;
            if (!top || top.string.length == 0) {
                continue;
            }
            CGRect bb = obs.boundingBox;
            // Convert Vision bottom-left normalized coords to top-left normalized coords (0..1).
            double topY = 1.0 - (bb.origin.y + bb.size.height);
            [blocks addObject:@{
                @"text": top.string,
                @"x": @(bb.origin.x),
                @"y": @(topY),
                @"w": @(bb.size.width),
                @"h": @(bb.size.height),
                @"confidence": @(top.confidence),
            }];
        }
    }

    if (outOcrMs) {
        *outOcrMs = (int64_t)((CFAbsoluteTimeGetCurrent() - t0) * 1000.0);
    }
    return blocks;
}

static NSString *ax_copy_string(AXUIElementRef el, CFStringRef attr) {
    CFTypeRef ref = NULL;
    if (AXUIElementCopyAttributeValue(el, attr, &ref) == kAXErrorSuccess && ref) {
        if (CFGetTypeID(ref) == CFStringGetTypeID()) {
            return (__bridge_transfer NSString *)ref;
        }
        CFRelease(ref);
    }
    return nil;
}

static BOOL ax_copy_rect(AXUIElementRef el, CGRect *outRect) {
    CFTypeRef posRef = NULL;
    CFTypeRef sizeRef = NULL;
    CGPoint pt = CGPointZero;
    CGSize sz = CGSizeZero;
    BOOL ok = NO;
    if (AXUIElementCopyAttributeValue(el, kAXPositionAttribute, &posRef) == kAXErrorSuccess && posRef &&
        AXUIElementCopyAttributeValue(el, kAXSizeAttribute, &sizeRef) == kAXErrorSuccess && sizeRef) {
        if (CFGetTypeID(posRef) == AXValueGetTypeID() && CFGetTypeID(sizeRef) == AXValueGetTypeID()) {
            if (AXValueGetValue((AXValueRef)posRef, kAXValueCGPointType, &pt) &&
                AXValueGetValue((AXValueRef)sizeRef, kAXValueCGSizeType, &sz)) {
                *outRect = CGRectMake(pt.x, pt.y, sz.width, sz.height);
                ok = YES;
            }
        }
    }
    if (posRef) CFRelease(posRef);
    if (sizeRef) CFRelease(sizeRef);
    return ok;
}

static NSArray<NSDictionary *> *collect_whatsapp_ax_items(pid_t pid, CGRect winBounds) {
    NSMutableArray<NSDictionary *> *items = [NSMutableArray array];
    if (!AXIsProcessTrusted() || pid <= 0) {
        return items;
    }
    AXUIElementRef app = AXUIElementCreateApplication(pid);
    if (!app) {
        return items;
    }
    CFTypeRef winsRef = NULL;
    if (AXUIElementCopyAttributeValue(app, kAXWindowsAttribute, &winsRef) != kAXErrorSuccess || !winsRef) {
        CFRelease(app);
        return items;
    }
    NSArray *wins = (__bridge_transfer NSArray *)winsRef;
    if (wins.count == 0) {
        CFRelease(app);
        return items;
    }

    AXUIElementRef rootWin = (__bridge AXUIElementRef)wins.firstObject;
    NSMutableArray *stack = [NSMutableArray arrayWithObject:@[ (__bridge id)rootWin, @0 ]];
    NSUInteger visited = 0;

    while (stack.count > 0 && visited < 400) {
        NSArray *pair = stack.lastObject;
        [stack removeLastObject];
        AXUIElementRef el = (__bridge AXUIElementRef)pair[0];
        NSInteger depth = [pair[1] integerValue];
        visited++;

        NSString *role = ax_copy_string(el, kAXRoleAttribute) ?: @"";
        NSString *title = ax_copy_string(el, kAXTitleAttribute);
        NSString *desc = ax_copy_string(el, kAXDescriptionAttribute);
        NSString *val = ax_copy_string(el, kAXValueAttribute);
        NSString *label = title.length > 0 ? title : (desc.length > 0 ? desc : val);

        if (label.length > 0) {
            CGRect r = CGRectZero;
            double nx = 0.0, ny = 0.0, nw = 0.0, nh = 0.0;
            if (ax_copy_rect(el, &r) && winBounds.size.width > 1.0 && winBounds.size.height > 1.0) {
                nx = (r.origin.x - winBounds.origin.x) / winBounds.size.width;
                ny = (r.origin.y - winBounds.origin.y) / winBounds.size.height;
                nw = r.size.width / winBounds.size.width;
                nh = r.size.height / winBounds.size.height;
            }
            [items addObject:@{
                @"role": role,
                @"label": label,
                @"x": @(nx),
                @"y": @(ny),
                @"w": @(nw),
                @"h": @(nh),
            }];
        }

        if (depth < 12) {
            CFTypeRef childrenRef = NULL;
            if (AXUIElementCopyAttributeValue(el, kAXChildrenAttribute, &childrenRef) == kAXErrorSuccess && childrenRef) {
                NSArray *children = (__bridge_transfer NSArray *)childrenRef;
                NSUInteger limit = MIN(children.count, (NSUInteger)80);
                for (NSInteger i = (NSInteger)limit - 1; i >= 0; i--) {
                    [stack addObject:@[ children[(NSUInteger)i], @(depth + 1) ]];
                }
            }
        }
    }

    CFRelease(app);
    return items;
}

char *emo_wa_capture_ocr_json(void) {
    @autoreleasepool {
        NSRunningApplication *app = find_whatsapp_app();
        if (!app) {
            return dup_json_dict(@{
                @"ok": @NO,
                @"running": @NO,
                @"error": @"WhatsApp.app is not running",
            });
        }
        pid_t pid = app.processIdentifier;
        WaWindowInfo info = find_whatsapp_cg_window(pid);
        int64_t capMs = 0;
        int64_t ocrMs = 0;
        CGImageRef img = capture_whatsapp_window_image(&info, &capMs);
        NSArray<NSDictionary *> *ocrBlocks = @[];
        if (img) {
            ocrBlocks = run_vision_ocr(img, &ocrMs);
            CGImageRelease(img);
        }
        NSArray<NSDictionary *> *axItems = collect_whatsapp_ax_items(pid, info.bounds);

        if (!info.found) {
            return dup_json_dict(@{
                @"ok": @NO,
                @"running": @YES,
                @"pid": @(pid),
                @"ax_trusted": (AXIsProcessTrusted() ? @YES : @NO),
                @"error": @"WhatsApp.app has no main window",
            });
        }

        return dup_json_dict(@{
            @"ok": ((img != NULL || axItems.count > 0) ? @YES : @NO),
            @"running": @YES,
            @"pid": @(pid),
            @"window_id": @(info.window_id),
            @"window_x": @((int)info.bounds.origin.x),
            @"window_y": @((int)info.bounds.origin.y),
            @"window_width": @((int)info.bounds.size.width),
            @"window_height": @((int)info.bounds.size.height),
            @"on_screen": (info.on_screen ? @YES : @NO),
            @"ax_trusted": (AXIsProcessTrusted() ? @YES : @NO),
            @"capture_ms": @(capMs),
            @"ocr_ms": @(ocrMs),
            @"ocr_blocks": ocrBlocks,
            @"ax_items": axItems,
        });
    }
}

static NSString *read_whatsapp_dock_badge(void) {
    if (!AXIsProcessTrusted()) {
        return @"";
    }
    NSArray<NSRunningApplication *> *docks =
        [NSRunningApplication runningApplicationsWithBundleIdentifier:kDockBundleID];
    NSRunningApplication *dock = docks.firstObject;
    if (!dock) {
        return @"";
    }
    AXUIElementRef dockEl = AXUIElementCreateApplication(dock.processIdentifier);
    if (!dockEl) {
        return @"";
    }
    NSString *badge = @"";
    CFTypeRef childrenRef = NULL;
    if (AXUIElementCopyAttributeValue(dockEl, kAXChildrenAttribute, &childrenRef) == kAXErrorSuccess && childrenRef) {
        NSArray *children = (__bridge_transfer NSArray *)childrenRef;
        for (id childObj in children) {
            AXUIElementRef listEl = (__bridge AXUIElementRef)childObj;
            CFTypeRef itemsRef = NULL;
            if (AXUIElementCopyAttributeValue(listEl, kAXChildrenAttribute, &itemsRef) == kAXErrorSuccess && itemsRef) {
                NSArray *items = (__bridge_transfer NSArray *)itemsRef;
                for (id itemObj in items) {
                    AXUIElementRef itemEl = (__bridge AXUIElementRef)itemObj;
                    NSString *title = ax_copy_string(itemEl, kAXTitleAttribute) ?: @"";
                    if ([title rangeOfString:@"WhatsApp" options:NSCaseInsensitiveSearch].location != NSNotFound) {
                        NSString *statusLabel = ax_copy_string(itemEl, CFSTR("AXStatusLabel"));
                        if (statusLabel.length > 0) {
                            badge = statusLabel;
                        }
                        break;
                    }
                }
            }
            if (badge.length > 0) {
                break;
            }
        }
    }
    CFRelease(dockEl);
    return badge;
}

char *emo_wa_poll_notifications_json(void) {
    @autoreleasepool {
        NSMutableArray<NSDictionary *> *notifs = [NSMutableArray array];
        NSString *dockBadge = read_whatsapp_dock_badge();

        if (AXIsProcessTrusted()) {
            NSArray<NSRunningApplication *> *ncApps =
                [NSRunningApplication runningApplicationsWithBundleIdentifier:kNotificationCenterBundleID];
            NSRunningApplication *ncApp = ncApps.firstObject;
            if (ncApp) {
                AXUIElementRef ncEl = AXUIElementCreateApplication(ncApp.processIdentifier);
                if (ncEl) {
                    CFTypeRef winsRef = NULL;
                    if (AXUIElementCopyAttributeValue(ncEl, kAXWindowsAttribute, &winsRef) == kAXErrorSuccess && winsRef) {
                        NSArray *wins = (__bridge_transfer NSArray *)winsRef;
                        for (id winObj in wins) {
                            AXUIElementRef winEl = (__bridge AXUIElementRef)winObj;
                            NSMutableArray *stack = [NSMutableArray arrayWithObject:@[ (__bridge id)winEl, @0 ]];
                            NSUInteger visited = 0;
                            while (stack.count > 0 && visited < 240) {
                                NSArray *pair = stack.lastObject;
                                [stack removeLastObject];
                                AXUIElementRef el = (__bridge AXUIElementRef)pair[0];
                                NSInteger depth = [pair[1] integerValue];
                                visited++;

                                NSString *subrole = ax_copy_string(el, kAXSubroleAttribute) ?: @"";
                                NSString *desc = ax_copy_string(el, kAXDescriptionAttribute) ?: @"";
                                if ([subrole isEqualToString:@"AXNotificationCenterBanner"] ||
                                    [subrole isEqualToString:@"AXNotificationCenterAlert"] ||
                                    [desc rangeOfString:@"WhatsApp" options:NSCaseInsensitiveSearch].location != NSNotFound) {
                                    // Gather static texts under this banner node.
                                    NSMutableArray<NSString *> *texts = [NSMutableArray array];
                                    NSMutableArray *subStack = [NSMutableArray arrayWithObject:(__bridge id)el];
                                    NSUInteger subVisited = 0;
                                    BOOL isWhatsApp = ([desc rangeOfString:@"WhatsApp" options:NSCaseInsensitiveSearch].location != NSNotFound);
                                    while (subStack.count > 0 && subVisited < 60) {
                                        AXUIElementRef cur = (__bridge AXUIElementRef)subStack.lastObject;
                                        [subStack removeLastObject];
                                        subVisited++;
                                        NSString *r = ax_copy_string(cur, kAXRoleAttribute) ?: @"";
                                        NSString *t = ax_copy_string(cur, kAXTitleAttribute);
                                        NSString *v = ax_copy_string(cur, kAXValueAttribute);
                                        NSString *d = ax_copy_string(cur, kAXDescriptionAttribute);
                                        for (NSString *cand in @[ t ?: @"", v ?: @"", d ?: @"" ]) {
                                            if ([cand rangeOfString:@"WhatsApp" options:NSCaseInsensitiveSearch].location != NSNotFound) {
                                                isWhatsApp = YES;
                                            }
                                        }
                                        if ([r isEqualToString:@"AXStaticText"]) {
                                            NSString *txt = v.length > 0 ? v : (t.length > 0 ? t : @"");
                                            if (txt.length > 0 && ![texts containsObject:txt]) {
                                                [texts addObject:txt];
                                            }
                                        }
                                        CFTypeRef chRef = NULL;
                                        if (AXUIElementCopyAttributeValue(cur, kAXChildrenAttribute, &chRef) == kAXErrorSuccess && chRef) {
                                            NSArray *ch = (__bridge_transfer NSArray *)chRef;
                                            for (NSInteger i = (NSInteger)MIN(ch.count, (NSUInteger)25) - 1; i >= 0; i--) {
                                                [subStack addObject:ch[(NSUInteger)i]];
                                            }
                                        }
                                    }
                                    if (isWhatsApp && texts.count >= 2) {
                                        NSString *title = texts[0];
                                        NSString *body = texts.lastObject;
                                        NSString *subtitle = texts.count >= 3 ? texts[1] : @"";
                                        [notifs addObject:@{
                                            @"title": title,
                                            @"subtitle": subtitle,
                                            @"body": body,
                                        }];
                                    }
                                    continue;
                                }

                                if (depth < 8) {
                                    CFTypeRef chRef = NULL;
                                    if (AXUIElementCopyAttributeValue(el, kAXChildrenAttribute, &chRef) == kAXErrorSuccess && chRef) {
                                        NSArray *ch = (__bridge_transfer NSArray *)chRef;
                                        for (NSInteger i = (NSInteger)MIN(ch.count, (NSUInteger)40) - 1; i >= 0; i--) {
                                            [stack addObject:@[ ch[(NSUInteger)i], @(depth + 1) ]];
                                        }
                                    }
                                }
                            }
                        }
                    }
                    CFRelease(ncEl);
                }
            }
        }

        return dup_json_dict(@{
            @"ok": @YES,
            @"dock_badge": dockBadge,
            @"notifications": notifs,
        });
    }
}

static void post_click_to_pid(pid_t pid, CGPoint pt) {
    CGEventSourceRef src = CGEventSourceCreate(kCGEventSourceStatePrivate);
    CGEventRef down = CGEventCreateMouseEvent(src, kCGEventLeftMouseDown, pt, kCGMouseButtonLeft);
    CGEventRef up = CGEventCreateMouseEvent(src, kCGEventLeftMouseUp, pt, kCGMouseButtonLeft);
    if (down) {
        CGEventPostToPid(pid, down);
        CFRelease(down);
    }
    usleep(30000);
    if (up) {
        CGEventPostToPid(pid, up);
        CFRelease(up);
    }
    if (src) {
        CFRelease(src);
    }
}

static void post_unicode_text_to_pid(pid_t pid, NSString *text) {
    if (text.length == 0) {
        return;
    }
    CGEventSourceRef src = CGEventSourceCreate(kCGEventSourceStatePrivate);
    NSUInteger len = text.length;
    NSUInteger offset = 0;
    while (offset < len) {
        NSUInteger chunk = MIN((NSUInteger)16, len - offset);
        unichar buf[16];
        [text getCharacters:buf range:NSMakeRange(offset, chunk)];
        CGEventRef down = CGEventCreateKeyboardEvent(src, 0, true);
        CGEventRef up = CGEventCreateKeyboardEvent(src, 0, false);
        if (down) {
            CGEventKeyboardSetUnicodeString(down, (UniCharCount)chunk, buf);
            CGEventPostToPid(pid, down);
            CFRelease(down);
        }
        if (up) {
            CGEventKeyboardSetUnicodeString(up, (UniCharCount)chunk, buf);
            CGEventPostToPid(pid, up);
            CFRelease(up);
        }
        offset += chunk;
        usleep(8000);
    }
    if (src) {
        CFRelease(src);
    }
}

static void post_keycode_to_pid(pid_t pid, CGKeyCode code, CGEventFlags flags) {
    CGEventSourceRef src = CGEventSourceCreate(kCGEventSourceStatePrivate);
    CGEventRef down = CGEventCreateKeyboardEvent(src, code, true);
    CGEventRef up = CGEventCreateKeyboardEvent(src, code, false);
    if (down) {
        CGEventSetFlags(down, flags);
        CGEventPostToPid(pid, down);
        CFRelease(down);
    }
    usleep(15000);
    if (up) {
        CGEventSetFlags(up, flags);
        CGEventPostToPid(pid, up);
        CFRelease(up);
    }
    if (src) {
        CFRelease(src);
    }
}

// Performs a window-scoped interaction strictly on WhatsApp.app's PID without
// touching the system clipboard.
// Supported ops in action_json:
// - {"op":"click","nx":0.15,"ny":0.25}
// - {"op":"type_and_send","nx":0.6,"ny":0.93,"text":"...","submit":true}
// - {"op":"key","keycode":36,"shift":false,"command":false}
char *emo_wa_window_action_json(const char *action_json) {
    @autoreleasepool {
        if (!action_json) {
            return dup_json_dict(@{ @"ok": @NO, @"error": @"null action payload" });
        }
        if (!AXIsProcessTrusted()) {
            return dup_json_dict(@{
                @"ok": @NO,
                @"error": @"macOS Accessibility permission required for WhatsApp.app window interaction",
            });
        }
        NSRunningApplication *app = find_whatsapp_app();
        if (!app) {
            return dup_json_dict(@{ @"ok": @NO, @"error": @"WhatsApp.app is not running" });
        }
        pid_t pid = app.processIdentifier;
        WaWindowInfo win = find_whatsapp_cg_window(pid);
        if (!win.found) {
            return dup_json_dict(@{ @"ok": @NO, @"error": @"WhatsApp.app main window not found" });
        }

        NSData *raw = [NSData dataWithBytes:action_json length:strlen(action_json)];
        NSError *err = nil;
        NSDictionary *cmd = [NSJSONSerialization JSONObjectWithData:raw options:0 error:&err];
        if (![cmd isKindOfClass:[NSDictionary class]] || err) {
            return dup_json_dict(@{ @"ok": @NO, @"error": @"invalid action JSON" });
        }

        NSString *op = cmd[@"op"];
        if ([op isEqualToString:@"click"]) {
            double nx = [cmd[@"nx"] doubleValue];
            double ny = [cmd[@"ny"] doubleValue];
            if (nx < 0.0 || nx > 1.0 || ny < 0.0 || ny > 1.0) {
                return dup_json_dict(@{ @"ok": @NO, @"error": @"normalized coordinates out of bounds" });
            }
            CGPoint pt = CGPointMake(win.bounds.origin.x + win.bounds.size.width * nx,
                                     win.bounds.origin.y + win.bounds.size.height * ny);
            post_click_to_pid(pid, pt);
            return dup_json_dict(@{ @"ok": @YES, @"op": @"click" });
        }

        if ([op isEqualToString:@"type_and_send"]) {
            double nx = [cmd[@"nx"] doubleValue];
            double ny = [cmd[@"ny"] doubleValue];
            NSString *text = [cmd[@"text"] isKindOfClass:[NSString class]] ? cmd[@"text"] : @"";
            BOOL submit = [cmd[@"submit"] boolValue];
            if (nx < 0.0 || nx > 1.0 || ny < 0.0 || ny > 1.0) {
                return dup_json_dict(@{ @"ok": @NO, @"error": @"composer coordinates out of bounds" });
            }
            CGPoint pt = CGPointMake(win.bounds.origin.x + win.bounds.size.width * nx,
                                     win.bounds.origin.y + win.bounds.size.height * ny);
            post_click_to_pid(pid, pt);
            usleep(60000);

            // Insert text line by line using Shift+Return between lines; NEVER uses system clipboard.
            NSArray<NSString *> *lines = [text componentsSeparatedByString:@"\n"];
            for (NSUInteger i = 0; i < lines.count; i++) {
                if (i > 0) {
                    post_keycode_to_pid(pid, 36, kCGEventFlagMaskShift);
                    usleep(15000);
                }
                post_unicode_text_to_pid(pid, lines[i]);
            }
            if (submit) {
                usleep(40000);
                post_keycode_to_pid(pid, 36, 0);
            }
            return dup_json_dict(@{ @"ok": @YES, @"op": @"type_and_send" });
        }

        if ([op isEqualToString:@"key"]) {
            CGKeyCode code = (CGKeyCode)[cmd[@"keycode"] unsignedShortValue];
            CGEventFlags flags = 0;
            if ([cmd[@"shift"] boolValue]) flags |= kCGEventFlagMaskShift;
            if ([cmd[@"command"] boolValue]) flags |= kCGEventFlagMaskCommand;
            post_keycode_to_pid(pid, code, flags);
            return dup_json_dict(@{ @"ok": @YES, @"op": @"key" });
        }

        return dup_json_dict(@{ @"ok": @NO, @"error": @"unsupported window action op" });
    }
}
