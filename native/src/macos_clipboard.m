#import <AppKit/AppKit.h>
#include <stdbool.h>
#include <stdint.h>
#include <sys/syslimits.h>

enum { OK, Unreadable, TooMany, UnsafePath, EncodedTooLarge, RawTooLarge };
enum { File = 1, Text, PNG, WebP, JPEG, TIFF };
typedef bool (*IsURL)(const uint8_t *, size_t);
typedef void (*Emit)(void *, uint8_t, const uint8_t *, size_t);

static NSPasteboardType const UTF16Text = @"public.utf16-external-plain-text";
static NSPasteboardType const UTF16NativeText = @"public.utf16-plain-text";

static uint8_t read_board(NSPasteboard *board, size_t max_items, size_t max_encoded,
                          size_t max_raw, void *ctx, IsURL is_url, Emit emit) {
    NSInteger change = board.changeCount;
    NSArray<NSPasteboardItem *> *items = board.pasteboardItems;
    if (items.count == 0) {
        return board.changeCount == change ? OK : Unreadable;
    }
    if (items.count > max_items) return TooMany;

    NSUInteger files = 0;
    for (NSPasteboardItem *item in items) {
        if ([item.types containsObject:NSPasteboardTypeFileURL]) ++files;
    }
    if (files != 0) {
        // Never turn a mixed or incompletely published list into a smaller batch.
        if (files != items.count) return Unreadable;
        for (NSPasteboardItem *item in items) {
            NSData *data = [item dataForType:NSPasteboardTypeFileURL];
            if (data == nil || board.changeCount != change) return Unreadable;
            if (data.length > 3 * PATH_MAX) return UnsafePath; // percent-escaped file path
            NSString *value = [[NSString alloc] initWithData:data encoding:NSUTF8StringEncoding];
            if (!value) return UnsafePath;
            NSURLComponents *parts = [NSURLComponents componentsWithString:value];
            NSString *pathString = parts.path;
            if (!parts.scheme || [parts.scheme caseInsensitiveCompare:@"file"] != NSOrderedSame ||
                parts.user || parts.password || parts.port || parts.query || parts.fragment ||
                (parts.host.length != 0 && [parts.host caseInsensitiveCompare:@"localhost"] != NSOrderedSame) ||
                ![pathString hasPrefix:@"/"] || [pathString rangeOfString:@"\0"].location != NSNotFound) {
                return UnsafePath;
            }
            // Do not canonicalize ordinary paths before the validator checks for links.
            NSURL *url = [NSURL URLWithString:value];
            if ([pathString hasPrefix:@"/.file/id="]) pathString = url.filePathURL.path;
            char path[PATH_MAX];
            if (!pathString || ![pathString getFileSystemRepresentation:path maxLength:sizeof(path)] || path[0] != '/') {
                return UnsafePath;
            }
            if (board.changeCount != change) return Unreadable;
            emit(ctx, File, (const uint8_t *)path, strlen(path));
        }
        return board.changeCount == change ? OK : Unreadable;
    }

    // One non-file item can have several representations, not several attachments.
    if (items.count != 1) return Unreadable;
    NSPasteboardItem *item = items.firstObject;
    NSArray<NSPasteboardType> *types = item.types;
    NSArray<NSPasteboardType> *pixels = @[NSPasteboardTypePNG, @"org.webmproject.webp",
                                         @"public.jpeg", NSPasteboardTypeTIFF];
    NSUInteger pixel = NSNotFound;
    for (NSUInteger i = 0; i < pixels.count; ++i) {
        if ([types containsObject:pixels[i]]) { pixel = i; break; }
    }

    NSData *text = nil;
    for (NSPasteboardType type in @[NSPasteboardTypeString, UTF16Text, UTF16NativeText]) {
        if (![types containsObject:type]) continue;
        NSData *data = [item dataForType:type];
        if (data == nil || data.length > max_raw || board.changeCount != change) return Unreadable;
        if ([type isEqualToString:NSPasteboardTypeString]) {
            text = data;
        } else {
            NSString *string = [[NSString alloc] initWithData:data encoding:NSUTF16StringEncoding];
            text = [string dataUsingEncoding:NSUTF8StringEncoding];
            if (!text) return Unreadable;
        }
        break;
    }
    BOOL rtf = [types containsObject:NSPasteboardTypeRTF];
    if (pixel == NSNotFound || rtf || (text && !is_url(text.bytes, text.length))) {
        if (board.changeCount != change) return Unreadable;
        if (text || rtf) emit(ctx, Text, text.bytes, text.length);
        return OK;
    }

    // AppKit exposes the size only on the returned NSData. Bound our own copy
    // before passing the buffer to Rust; never decode or request alternate pixels here.
    NSData *data = [item dataForType:pixels[pixel]];
    if (data == nil || board.changeCount != change) return Unreadable;
    if (pixel == TIFF - PNG) {
        if (data.length > max_raw) return RawTooLarge;
    } else if (data.length > max_encoded) {
        return EncodedTooLarge;
    }
    emit(ctx, (uint8_t)(PNG + pixel), data.bytes, data.length);
    return board.changeCount == change ? OK : Unreadable;
}

// A name selects an isolated board for tests. Only the production reader passes NULL.
uint8_t ddg_macos_clipboard_read(const char *name, size_t max_items, size_t max_encoded,
                                size_t max_raw, void *ctx, IsURL is_url, Emit emit) {
    @autoreleasepool {
        @try {
            NSPasteboard *board = name ? [NSPasteboard pasteboardWithName:@(name)] : NSPasteboard.generalPasteboard;
            if (!board) return Unreadable;
            return read_board(board, max_items, max_encoded, max_raw, ctx, is_url, emit);
        } @catch (NSException *exception) {
            return Unreadable;
        }
    }
}

// Synthetic fixtures for the Rust tests; this pointer always owns a unique named board.
void *ddg_clipboard_test_new(char *name, size_t capacity) {
    @autoreleasepool {
        NSPasteboard *board = NSPasteboard.pasteboardWithUniqueName;
        if (![board.name getCString:name maxLength:capacity encoding:NSUTF8StringEncoding]) {
            [board releaseGlobally];
            return NULL;
        }
        return (__bridge_retained void *)board;
    }
}

void ddg_clipboard_test_release(void *handle) {
    @autoreleasepool {
        NSPasteboard *board = (__bridge_transfer NSPasteboard *)handle;
        [board releaseGlobally];
    }
}

typedef struct {
    size_t item;
    const char *type;
    const uint8_t *bytes;
    size_t len;
} Fixture;

bool ddg_clipboard_test_write(void *handle, const Fixture *fields, size_t count) {
    @autoreleasepool {
        NSPasteboard *board = (__bridge NSPasteboard *)handle;
        NSMutableArray<NSPasteboardItem *> *items = [NSMutableArray array];
        for (size_t i = 0; i < count; ++i) {
            Fixture field = fields[i];
            if (field.item == items.count) [items addObject:[NSPasteboardItem new]];
            NSData *data = [NSData dataWithBytes:field.bytes length:field.len];
            if (![items[field.item] setData:data forType:@(field.type)]) return false;
        }
        [board clearContents];
        return count == 0 || [board writeObjects:items];
    }
}

bool ddg_clipboard_test_file_ref(const char *path, char *out, size_t capacity) {
    @autoreleasepool {
        NSURL *ref = [[NSURL fileURLWithPath:@(path)] fileReferenceURL];
        return [ref.absoluteString getCString:out maxLength:capacity encoding:NSUTF8StringEncoding];
    }
}
