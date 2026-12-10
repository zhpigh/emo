#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <AppKit/AppKit.h>
#import <stdint.h>
#import <string.h>

// Zero-persistence native macOS host-window locator for `emo-plugin-harness`.
//
// Invariants:
// - NEVER reads or persists any conversation/prompt text.
// - NEVER activates or steals focus during discovery/polling; activation ONLY occurs
//   inside `emo_harness_activate_app` on explicit user-initiated `locate_target`.

typedef struct {
    int32_t found;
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

void emo_harness_find_window(const char *app_name, int32_t pid, EmoHarnessWindow *out) {
    if (!out) return;
    memset(out, 0, sizeof(*out));

    @autoreleasepool {
        out->screen_locked = emo_harness_check_screen_locked() ? 1 : 0;
        NSString *wanted = app_name ? [NSString stringWithUTF8String:app_name] : nil;

        CFArrayRef list = CGWindowListCopyWindowInfo(
            kCGWindowListOptionAll | kCGWindowListExcludeDesktopElements,
            kCGNullWindowID
        );
        NSArray *windows = (__bridge_transfer NSArray *)list;

        double bestArea = 0.0;
        for (NSDictionary *w in windows) {
            NSNumber *layer = w[(id)kCGWindowLayer];
            if (!layer || layer.intValue != 0) continue;

            NSNumber *pidNum = w[(id)kCGWindowOwnerPID];
            pid_t winPid = pidNum ? pidNum.intValue : -1;
            NSString *owner = w[(id)kCGWindowOwnerName];

            BOOL matches = (pid > 0 && winPid == pid) ||
                           (wanted && emo_harness_owner_matches(owner, wanted));
            if (!matches) continue;

            CGRect b = CGRectZero;
            CFDictionaryRef bDict = (__bridge CFDictionaryRef)w[(id)kCGWindowBounds];
            if (!bDict || !CGRectMakeWithDictionaryRepresentation(bDict, &b)) continue;
            if (b.size.width < 120.0 || b.size.height < 80.0) continue;

            double area = b.size.width * b.size.height;
            if (area > bestArea) {
                bestArea = area;
                out->found = 1;
                out->app_pid = winPid;
                out->window_id = [w[(id)kCGWindowNumber] unsignedIntValue];
                out->x = b.origin.x;
                out->y = b.origin.y;
                out->width = b.size.width;
                out->height = b.size.height;
            }
        }
    }
}

// Explicitly activate/raise the host terminal/IDE/Orca window ONLY on user-initiated `locate_target`.
int32_t emo_harness_activate_app(const char *app_name, int32_t pid) {
    @autoreleasepool {
        NSRunningApplication *app = nil;
        if (pid > 0) {
            app = [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pid];
        }
        if (!app && app_name) {
            NSString *wanted = [NSString stringWithUTF8String:app_name];
            if (wanted && wanted.length > 0) {
                for (NSRunningApplication *cand in [[NSWorkspace sharedWorkspace] runningApplications]) {
                    if (emo_harness_owner_matches(cand.localizedName, wanted)) {
                        app = cand;
                        break;
                    }
                }
            }
        }
        if (!app) {
            return -1;
        }
        [app unhide];
        BOOL ok = [app activateWithOptions:NSApplicationActivateIgnoringOtherApps];
        return ok ? 0 : -2;
    }
}
