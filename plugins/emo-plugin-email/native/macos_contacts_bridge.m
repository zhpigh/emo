// Non-prompting, strictly read-only macOS Contacts thumbnail lookup for emo-plugin-email.
//
// HARD INVARIANTS:
// - Checks `[CNContactStore authorizationStatusForEntityType:CNEntityTypeContacts]` FIRST.
// - If status != CNAuthorizationStatusAuthorized, returns 0 immediately — NEVER calls
//   requestAccessForEntityType or triggers a Contacts permission dialog in the background.
// - Scales matched thumbnail in RAM to 64x64 JPEG (<= 24 KiB). ZERO disk writes.

#import <Contacts/Contacts.h>
#import <CoreFoundation/CoreFoundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#import <ImageIO/ImageIO.h>
#include <stdlib.h>
#include <string.h>

static const size_t EMO_MAX_AVATAR_JPEG_BYTES = 24 * 1024;
static const size_t EMO_AVATAR_DIM = 64;

int emo_email_contacts_authorized(void) {
    @autoreleasepool {
        CNAuthorizationStatus status =
            [CNContactStore authorizationStatusForEntityType:CNEntityTypeContacts];
        return (status == CNAuthorizationStatusAuthorized) ? 1 : 0;
    }
}

static NSData *emo_encode_64x64_jpeg(NSData *rawData) {
    if (rawData == nil || rawData.length == 0) {
        return nil;
    }
    CGImageSourceRef src = CGImageSourceCreateWithData((__bridge CFDataRef)rawData, NULL);
    if (!src) {
        return nil;
    }
    CGImageRef img = CGImageSourceCreateImageAtIndex(src, 0, NULL);
    CFRelease(src);
    if (!img) {
        return nil;
    }

    size_t srcW = CGImageGetWidth(img);
    size_t srcH = CGImageGetHeight(img);
    if (srcW == 0 || srcH == 0) {
        CGImageRelease(img);
        return nil;
    }

    // Center-crop to square before scaling to 64x64.
    size_t side = (srcW < srcH) ? srcW : srcH;
    CGRect cropRect = CGRectMake(
        (CGFloat)((srcW - side) / 2),
        (CGFloat)((srcH - side) / 2),
        (CGFloat)side,
        (CGFloat)side
    );
    CGImageRef cropped = CGImageCreateWithImageInRect(img, cropRect);
    CGImageRelease(img);
    if (!cropped) {
        return nil;
    }

    CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
    CGContextRef ctx = CGBitmapContextCreate(
        NULL,
        EMO_AVATAR_DIM,
        EMO_AVATAR_DIM,
        8,
        EMO_AVATAR_DIM * 4,
        cs,
        kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big
    );
    CGColorSpaceRelease(cs);
    if (!ctx) {
        CGImageRelease(cropped);
        return nil;
    }

    // Fill white backdrop so transparent PNG contacts render cleanly as JPEG.
    CGContextSetRGBFillColor(ctx, 1.0, 1.0, 1.0, 1.0);
    CGContextFillRect(ctx, CGRectMake(0, 0, EMO_AVATAR_DIM, EMO_AVATAR_DIM));
    CGContextSetInterpolationQuality(ctx, kCGInterpolationHigh);
    CGContextDrawImage(ctx, CGRectMake(0, 0, EMO_AVATAR_DIM, EMO_AVATAR_DIM), cropped);
    CGImageRelease(cropped);

    CGImageRef scaled = CGBitmapContextCreateImage(ctx);
    CGContextRelease(ctx);
    if (!scaled) {
        return nil;
    }

    CFMutableDataRef outData = CFDataCreateMutable(kCFAllocatorDefault, 0);
    if (!outData) {
        CGImageRelease(scaled);
        return nil;
    }

    CGImageDestinationRef dest =
        CGImageDestinationCreateWithData(outData, CFSTR("public.jpeg"), 1, NULL);
    if (!dest) {
        CFRelease(outData);
        CGImageRelease(scaled);
        return nil;
    }

    NSDictionary *props = @{
        (__bridge NSString *)kCGImageDestinationLossyCompressionQuality : @(0.78)
    };
    CGImageDestinationAddImage(dest, scaled, (__bridge CFDictionaryRef)props);
    BOOL ok = CGImageDestinationFinalize(dest);
    CFRelease(dest);
    CGImageRelease(scaled);

    if (!ok) {
        CFRelease(outData);
        return nil;
    }

    NSData *result = [NSData dataWithData:(__bridge NSData *)outData];
    CFRelease(outData);
    if (result.length == 0 || result.length > EMO_MAX_AVATAR_JPEG_BYTES) {
        return nil;
    }
    return result;
}

int emo_email_lookup_contact_avatar_jpeg(
    const char *email_utf8,
    unsigned char **out_bytes,
    size_t *out_len
) {
    if (!email_utf8 || !out_bytes || !out_len) {
        return 0;
    }
    *out_bytes = NULL;
    *out_len = 0;

    @autoreleasepool {
        // Strict non-prompting guard: never touch CNContactStore unless ALREADY authorized.
        if ([CNContactStore authorizationStatusForEntityType:CNEntityTypeContacts] !=
            CNAuthorizationStatusAuthorized) {
            return 0;
        }

        NSString *email = [NSString stringWithUTF8String:email_utf8];
        if (email.length == 0 || email.length > 254) {
            return 0;
        }

        CNContactStore *store = [[CNContactStore alloc] init];
        NSPredicate *pred = [CNContact predicateForContactsMatchingEmailAddress:email];
        NSArray<id<CNKeyDescriptor>> *keys = @[
            CNContactThumbnailImageDataKey,
            CNContactImageDataAvailableKey,
            CNContactImageDataKey,
        ];
        NSError *err = nil;
        NSArray<CNContact *> *matches =
            [store unifiedContactsMatchingPredicate:pred keysToFetch:keys error:&err];
        if (err != nil || matches.count == 0) {
            return 0;
        }

        for (CNContact *contact in matches) {
            if (!contact.imageDataAvailable) {
                continue;
            }
            NSData *raw = contact.thumbnailImageData ?: contact.imageData;
            NSData *jpeg = emo_encode_64x64_jpeg(raw);
            if (jpeg != nil && jpeg.length > 0 && jpeg.length <= EMO_MAX_AVATAR_JPEG_BYTES) {
                unsigned char *buf = (unsigned char *)malloc(jpeg.length);
                if (!buf) {
                    return 0;
                }
                memcpy(buf, jpeg.bytes, jpeg.length);
                *out_bytes = buf;
                *out_len = jpeg.length;
                return 1;
            }
        }
        return 0;
    }
}

void emo_email_free_bytes(unsigned char *ptr) {
    if (ptr != NULL) {
        free(ptr);
    }
}
