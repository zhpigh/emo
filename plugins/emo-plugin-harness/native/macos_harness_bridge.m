#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#include <libproc.h>
#import <stdint.h>
#import <string.h>

// Zero-persistence native macOS host-window locator for `emo-plugin-harness`.
//
// Invariants:
// - NEVER reads or persists any conversation/prompt text.
// - NEVER activates or steals focus during discovery/polling; activation & AXRaise ONLY occur
//   inside `emo_harness_find_and_raise_window` / `emo_harness_activate_app` on explicit
//   user-initiated `locate_target`.

typedef struct {
    int32_t found;
    int32_t exact_match;
    int32_t accessibility_granted;
    int32_t screen_locked;
    int32_t app_pid;
    uint32_t window_id;
    double x;
    double y;
    double width;
    double height;
} EmoHarnessWindow;

static BOOL emo_harness_check_screen_locked(void) {
    CFDictionaryRef session = CGSessionCopyCurrentDictionary();
    if (!session) return NO;
    NSDictionary *dict = (__bridge_transfer NSDictionary *)session;
    NSNumber *locked = dict[@"CGSSessionScreenIsLocked"];
    return locked && [locked boolValue];
}

static BOOL emo_harness_owner_matches(NSString *owner, NSString *wanted) {
    if (!owner || !wanted || wanted.length == 0) return NO;
    if ([owner caseInsensitiveCompare:wanted] == NSOrderedSame) return YES;
    if ([wanted isEqualToString:@"Visual Studio Code"] &&
        ([owner isEqualToString:@"Code"] || [owner isEqualToString:@"Electron"])) {
        return YES;
    }
    if ([wanted isEqualToString:@"iTerm2"] && [owner hasPrefix:@"iTerm"]) {
        return YES;
    }
    return [owner rangeOfString:wanted options:NSCaseInsensitiveSearch].location != NSNotFound;
}

static NSString *emo_harness_ax_copy_string(AXUIElementRef el, CFStringRef attr) {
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

static BOOL emo_harness_ax_get_frame(AXUIElementRef el, CGRect *out_rect) {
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
    if (!okPos || !okSz || sz.width < 120.0 || sz.height < 80.0) {
        return NO;
    }
    *out_rect = CGRectMake(pt.x, pt.y, sz.width, sz.height);
    return YES;
}

static int emo_harness_score_window_text(NSString *winTitle, NSString *winDoc, NSString *titleHint, NSString *workspaceHint) {
    int score = 0;
    NSString *hayTitle = winTitle ? [winTitle lowercaseString] : @"";
    NSString *hayDoc = winDoc ? [winDoc lowercaseString] : @"";

    if (workspaceHint && workspaceHint.length >= 2) {
        NSString *ws = [workspaceHint lowercaseString];
        if (hayDoc.length > 0 && [hayDoc rangeOfString:ws].location != NSNotFound) {
            score += 100;
        }
        if (hayTitle.length > 0 && [hayTitle rangeOfString:ws].location != NSNotFound) {
            score += 80;
        }
    }
    if (titleHint && titleHint.length >= 2) {
        NSString *th = [titleHint lowercaseString];
        if (hayTitle.length > 0 && [hayTitle rangeOfString:th].location != NSNotFound) {
            score += 60;
        }
        if (hayDoc.length > 0 && [hayDoc rangeOfString:th].location != NSNotFound) {
            score += 40;
        }
    }
    return score;
}

static NSRunningApplication *emo_harness_find_running_app(NSString *wanted, int32_t pid) {
    if (pid > 0) {
        NSRunningApplication *byPid = [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pid];
        if (byPid && byPid.activationPolicy == NSApplicationActivationPolicyRegular) {
            return byPid;
        }
    }
    if (wanted && wanted.length > 0) {
        for (NSRunningApplication *cand in [[NSWorkspace sharedWorkspace] runningApplications]) {
            if (cand.activationPolicy != NSApplicationActivationPolicyRegular) continue;
            if (emo_harness_owner_matches(cand.localizedName, wanted)) {
                return cand;
            }
        }
    }
    return nil;
}

// Match the exact host app window (by AXTitle / AXDocument matching workspace_hint / title_hint),
// raise THAT specific window via AXRaise + AXMain when `do_raise != 0`, and return its exact rect.
void emo_harness_find_and_raise_window(
    const char *app_name,
    int32_t pid,
    const char *title_hint,
    const char *workspace_hint,
    int32_t do_raise,
    EmoHarnessWindow *out
) {
    if (!out) return;
    memset(out, 0, sizeof(*out));

    @autoreleasepool {
        BOOL axTrusted = AXIsProcessTrusted();
        out->accessibility_granted = axTrusted ? 1 : 0;
        out->screen_locked = emo_harness_check_screen_locked() ? 1 : 0;
        if (out->screen_locked) return;

        NSString *wanted = app_name ? [NSString stringWithUTF8String:app_name] : nil;
        NSString *th = (title_hint && title_hint[0] != '\0') ? [NSString stringWithUTF8String:title_hint] : nil;
        NSString *wh = (workspace_hint && workspace_hint[0] != '\0') ? [NSString stringWithUTF8String:workspace_hint] : nil;

        NSRunningApplication *app = emo_harness_find_running_app(wanted, pid);
        if (axTrusted && app) {
            AXUIElementRef axApp = AXUIElementCreateApplication(app.processIdentifier);
            if (axApp) {
                CFTypeRef winsRef = NULL;
                if (AXUIElementCopyAttributeValue(axApp, kAXWindowsAttribute, &winsRef) == kAXErrorSuccess && winsRef) {
                    NSArray *wins = (__bridge_transfer NSArray *)winsRef;
                    AXUIElementRef bestWin = NULL;
                    CGRect bestRect = CGRectZero;
                    int bestScore = -1;
                    double bestArea = 0.0;
                    int validCount = 0;

                    for (id item in wins) {
                        AXUIElementRef w = (__bridge AXUIElementRef)item;
                        CGRect r = CGRectZero;
                        if (!emo_harness_ax_get_frame(w, &r)) continue;
                        validCount++;

                        NSString *wTitle = emo_harness_ax_copy_string(w, kAXTitleAttribute);
                        NSString *wDoc = emo_harness_ax_copy_string(w, kAXDocumentAttribute);
                        int score = emo_harness_score_window_text(wTitle, wDoc, th, wh);
                        double area = r.size.width * r.size.height;

                        if (score > bestScore || (score == bestScore && area > bestArea)) {
                            bestScore = score;
                            bestArea = area;
                            bestRect = r;
                            bestWin = w;
                        }
                    }

                    if (bestWin != NULL) {
                        if (do_raise != 0) {
                            [app unhide];
                            [app activateWithOptions:NSApplicationActivateIgnoringOtherApps];
                            AXUIElementPerformAction(bestWin, kAXRaiseAction);
                            AXUIElementSetAttributeValue(bestWin, kAXMainAttribute, kCFBooleanTrue);
                            usleep(120000);
                            CGRect refreshed = CGRectZero;
                            if (emo_harness_ax_get_frame(bestWin, &refreshed)) {
                                bestRect = refreshed;
                            }
                        }
                        out->found = 1;
                        out->exact_match = (bestScore > 0 || validCount == 1) ? 1 : 0;
                        out->app_pid = (int32_t)app.processIdentifier;
                        out->x = bestRect.origin.x;
                        out->y = bestRect.origin.y;
                        out->width = bestRect.size.width;
                        out->height = bestRect.size.height;
                        CFRelease(axApp);
                        return;
                    }
                }
                CFRelease(axApp);
            }
        }

        // Fallback to CGWindowListCopyWindowInfo matching owner + kCGWindowName.
        CFArrayRef list = CGWindowListCopyWindowInfo(
            kCGWindowListOptionAll | kCGWindowListExcludeDesktopElements,
            kCGNullWindowID
        );
        NSArray *windows = (__bridge_transfer NSArray *)list;

        int bestScore = -1;
        double bestArea = 0.0;
        int validCount = 0;
        for (NSDictionary *w in windows) {
            NSNumber *layer = w[(id)kCGWindowLayer];
            if (!layer || layer.intValue != 0) continue;

            NSNumber *pidNum = w[(id)kCGWindowOwnerPID];
            pid_t winPid = pidNum ? pidNum.intValue : -1;
            NSString *owner = w[(id)kCGWindowOwnerName];

            BOOL matches = (pid > 0 && winPid == pid) ||
                           (app && winPid == app.processIdentifier) ||
                           (wanted && emo_harness_owner_matches(owner, wanted));
            if (!matches) continue;

            CGRect b = CGRectZero;
            CFDictionaryRef bDict = (__bridge CFDictionaryRef)w[(id)kCGWindowBounds];
            if (!bDict || !CGRectMakeWithDictionaryRepresentation(bDict, &b)) continue;
            if (b.size.width < 120.0 || b.size.height < 80.0) continue;
            validCount++;

            NSString *cgTitle = w[(id)kCGWindowName];
            int score = emo_harness_score_window_text(cgTitle, nil, th, wh);
            double area = b.size.width * b.size.height;
            if (score > bestScore || (score == bestScore && area > bestArea)) {
                bestScore = score;
                bestArea = area;
                out->found = 1;
                out->exact_match = (score > 0 || validCount == 1) ? 1 : 0;
                out->app_pid = winPid;
                out->window_id = [w[(id)kCGWindowNumber] unsignedIntValue];
                out->x = b.origin.x;
                out->y = b.origin.y;
                out->width = b.size.width;
                out->height = b.size.height;
            }
        }

        if (out->found && do_raise != 0) {
            NSRunningApplication *target = emo_harness_find_running_app(wanted, out->app_pid);
            if (target) {
                [target unhide];
                [target activateWithOptions:NSApplicationActivateIgnoringOtherApps];
            }
        }
    }
}

void emo_harness_find_window(const char *app_name, int32_t pid, EmoHarnessWindow *out) {
    emo_harness_find_and_raise_window(app_name, pid, NULL, NULL, 0, out);
}

// Explicitly activate/raise the host terminal/IDE/Orca window ONLY on user-initiated `locate_target`.
int32_t emo_harness_activate_app(const char *app_name, int32_t pid) {
    @autoreleasepool {
        NSString *wanted = app_name ? [NSString stringWithUTF8String:app_name] : nil;
        NSRunningApplication *app = emo_harness_find_running_app(wanted, pid);
        if (!app && pid > 0) {
            app = [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pid];
        }
        if (!app) {
            return -1;
        }
        [app unhide];
        BOOL ok = [app activateWithOptions:NSApplicationActivateIgnoringOtherApps];
        return ok ? 0 : -2;
    }
}

// Strictly read-only OS metadata lookup: copies the process's current working
// directory path into `out_buf` (NUL-terminated). Never reads files, transcripts,
// or message bodies, and never touches GUI/AX/focus.
int32_t emo_harness_pid_cwd(int32_t pid, char *out_buf, size_t out_cap) {
    if (pid <= 0 || !out_buf || out_cap == 0) {
        return -1;
    }
    out_buf[0] = '\0';
    struct proc_vnodepathinfo vpi;
    memset(&vpi, 0, sizeof(vpi));
    int ret = proc_pidinfo((pid_t)pid, PROC_PIDVNODEPATHINFO, 0, &vpi, (int)sizeof(vpi));
    if (ret != (int)sizeof(vpi)) {
        return -2;
    }
    const char *path = vpi.pvi_cdir.vip_path;
    if (!path || path[0] == '\0') {
        return -3;
    }
    size_t len = strnlen(path, sizeof(vpi.pvi_cdir.vip_path));
    if (len == 0 || len >= out_cap) {
        return -4;
    }
    memcpy(out_buf, path, len);
    out_buf[len] = '\0';
    return (int32_t)len;
}
