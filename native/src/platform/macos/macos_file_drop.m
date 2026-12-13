#import <AppKit/AppKit.h>
#import <objc/runtime.h>
#include <errno.h>
#include <fcntl.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <sys/syslimits.h>
#include <unistd.h>

// Match the deprecated type that GPUI 0.2.2 registers and reads.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
static NSPasteboardType finderFiles(void) { return NSFilenamesPboardType; }
#pragma clang diagnostic pop
static const NSUInteger MaxPNG = 32u * 1024 * 1024;
static const NSUInteger MaxTIFF = 64u * 1024 * 1024;
enum { Hover, Exited, Started, Completed, Cancelled };
typedef void (*Emit)(uint8_t, uint64_t, float, float, const char **, size_t, const char *);
extern void ddg_file_drop_cleanup(const char *dir);
static Emit emit;
static uint64_t nextDropID;

typedef NS_ENUM(uint8_t, DdgDropKind) { Rejected, Finder, LocalURLs, Promise, PNG, TIFF };

@interface DdgDragState : NSObject
@property DdgDropKind kind;
@property BOOL customDragActive;
@property BOOL customConclude;
@end
@implementation DdgDragState
@end

static char dragStateKey;
static DdgDragState *state(NSWindow *window) {
    return objc_getAssociatedObject(window, &dragStateKey);
}

static BOOL safePath(NSString *path, char out[PATH_MAX]) {
    if (![path hasPrefix:@"/"]) return NO;
    for (NSUInteger i = 0; i < path.length; ++i) {
        unichar c = [path characterAtIndex:i];
        if (c < 0x20 || (c >= 0x7f && c <= 0x9f)) return NO;
    }
    return [path getFileSystemRepresentation:out maxLength:PATH_MAX] && out[0] == '/'
        && [[NSString alloc] initWithUTF8String:out] != nil;
}

static NSArray<NSString *> *localPaths(NSPasteboard *board) {
    NSInteger change = board.changeCount;
    NSArray<NSPasteboardItem *> *items = board.pasteboardItems;
    if (!items.count || items.count > 64) return nil;
    NSMutableArray<NSString *> *paths = [NSMutableArray arrayWithCapacity:items.count];
    for (NSPasteboardItem *item in items) {
        if (![item.types containsObject:NSPasteboardTypeFileURL]) return nil;
        NSData *data = [item dataForType:NSPasteboardTypeFileURL];
        if (!data || data.length > 3 * PATH_MAX || board.changeCount != change) return nil;
        NSString *value = [[NSString alloc] initWithData:data encoding:NSUTF8StringEncoding];
        if (!value) return nil;
        NSURLComponents *parts = [NSURLComponents componentsWithString:value];
        // Foundation can retain %00 in parts.path rather than expose the decoded NUL.
        NSString *path = parts.percentEncodedPath.stringByRemovingPercentEncoding;
        if (!parts.scheme || [parts.scheme caseInsensitiveCompare:@"file"] != NSOrderedSame ||
            parts.user || parts.password || parts.port || parts.query || parts.fragment ||
            (parts.host.length && [parts.host caseInsensitiveCompare:@"localhost"] != NSOrderedSame)) return nil;
        char bytes[PATH_MAX];
        if (!safePath(path, bytes)) return nil;
        if ([path hasPrefix:@"/.file/id="]) {
            path = [NSURL URLWithString:value].filePathURL.path;
            if (!safePath(path, bytes)) return nil;
        }
        [paths addObject:path];
    }
    return board.changeCount == change ? paths : nil;
}

static NSData *pixels(NSPasteboard *board, DdgDropKind kind) {
    NSInteger change = board.changeCount;
    NSData *data = [board dataForType:kind == PNG ? NSPasteboardTypePNG : NSPasteboardTypeTIFF];
    return data.length && data.length <= (kind == PNG ? MaxPNG : MaxTIFF) && board.changeCount == change
        ? data : nil;
}

static BOOL hasBoardFilenames(NSPasteboard *board) {
    id files = [board propertyListForType:finderFiles()];
    if (![files isKindOfClass:NSArray.class] || ![files count]) return NO;
    for (id file in files) {
        if (![file isKindOfClass:NSString.class]) return NO;
    }
    return YES;
}

static BOOL allowsPixels(NSPasteboardItem *item) {
    NSArray<NSPasteboardType> *types = item.types;
    if ([types containsObject:NSPasteboardTypeRTF]) return NO;
    for (NSPasteboardType type in @[NSPasteboardTypeString, @"public.utf16-external-plain-text", @"public.utf16-plain-text"]) {
        if (![types containsObject:type]) continue;
        NSData *data = [item dataForType:type];
        if (!data || data.length > MaxTIFF) return NO;
        NSStringEncoding encoding = [type isEqualToString:NSPasteboardTypeString] ? NSUTF8StringEncoding : NSUTF16StringEncoding;
        NSString *text = [[NSString alloc] initWithData:data encoding:encoding];
        text = [text stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
        if (!text.length || [text rangeOfCharacterFromSet:NSCharacterSet.whitespaceAndNewlineCharacterSet].location != NSNotFound ||
            [text rangeOfCharacterFromSet:NSCharacterSet.controlCharacterSet].location != NSNotFound ||
            [text rangeOfCharacterFromSet:[NSCharacterSet characterSetWithCharactersInString:@"\\<>\"`{}|^"]].location != NSNotFound) return NO;
        NSString *lower = text.lowercaseString;
        NSUInteger prefix = [lower hasPrefix:@"https://"] ? 8 : [lower hasPrefix:@"http://"] ? 7 : 0;
        if (!prefix || text.length <= prefix || [text characterAtIndex:prefix] == '/' || !text.stringByRemovingPercentEncoding) return NO;
        if (![NSURLComponents componentsWithString:text].host.length) return NO;
    }
    return YES;
}

static DdgDropKind classify(NSPasteboard *board) {
    BOOL hasURLItem = NO;
    BOOL hasExplicitLegacyOrFinder = NO;
    for (NSPasteboardItem *item in board.pasteboardItems) {
        NSArray<NSPasteboardType> *types = item.types;
        hasURLItem |= [types containsObject:NSPasteboardTypeFileURL];
        hasExplicitLegacyOrFinder |= [types containsObject:finderFiles()] ||
            [types containsObject:@"com.apple.finder.node"];
    }
    // AppKit can synthesize board-level filenames from modern URL-only items.
    if ((hasExplicitLegacyOrFinder || !hasURLItem) && hasBoardFilenames(board)) return Finder;
    if (hasURLItem) return localPaths(board) ? LocalURLs : Rejected;
    if ([board canReadObjectForClasses:@[NSFilePromiseReceiver.class] options:nil]) return Promise;
    NSArray<NSPasteboardItem *> *items = board.pasteboardItems;
    if (items.count != 1 || !allowsPixels(items.firstObject)) return Rejected;
    if (pixels(board, PNG)) return PNG;
    if (pixels(board, TIFF)) return TIFF;
    return Rejected;
}

static BOOL stagingRoot(char out[PATH_MAX], BOOL create) {
    char temp[PATH_MAX];
    const char *configuredTemp = getenv("TMPDIR");
    const char *tempRoot = configuredTemp && configuredTemp[0] == '/'
        ? configuredTemp : NSTemporaryDirectory().fileSystemRepresentation;
    if (!realpath(tempRoot, temp)) return NO;
    int length = snprintf(out, PATH_MAX, "%s/ddg-file-drops", temp);
    if (length < 0 || length >= PATH_MAX) return NO;
    if (create && mkdir(out, 0700) != 0 && errno != EEXIST) return NO;
    struct stat st;
    return lstat(out, &st) == 0 && S_ISDIR(st.st_mode) && st.st_uid == geteuid() && !(st.st_mode & 0077);
}

bool ddg_file_drop_root(char out[PATH_MAX]) {
    @autoreleasepool {
        @try { return stagingRoot(out, NO); }
        @catch (NSException *exception) { return false; }
    }
}

static NSString *newBatch(void) {
    char root[PATH_MAX], batch[PATH_MAX];
    if (!stagingRoot(root, YES)) return nil;
    int length = snprintf(batch, sizeof(batch), "%s/drop-XXXXXX", root);
    if (length < 0 || (size_t)length >= sizeof(batch) || !mkdtemp(batch)) return nil;
    return [[NSFileManager defaultManager] stringWithFileSystemRepresentation:batch length:strlen(batch)];
}

static NSString *stageImage(NSData *data, NSString *batch) {
    if (!data.length || data.length > MaxPNG) return nil;
    NSString *path = [batch stringByAppendingPathComponent:@"image.png"];
    int fd = open(path.fileSystemRepresentation, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW, 0600);
    if (fd < 0) return nil;
    const uint8_t *bytes = data.bytes;
    size_t remaining = data.length;
    while (remaining) {
        ssize_t n = write(fd, bytes, remaining);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) break;
        bytes += n;
        remaining -= n;
    }
    int closed = close(fd);
    return !remaining && closed == 0 ? path : nil;
}

static NSData *pngData(NSPasteboard *board, DdgDropKind kind) {
    NSData *data = pixels(board, kind);
    if (!data || kind == PNG) return data;
    NSBitmapImageRep *image = [NSBitmapImageRep imageRepWithData:data];
    return [image representationUsingType:NSBitmapImageFileTypePNG properties:@{}];
}

static void finish(uint64_t dropID, NSArray<NSString *> *paths, NSString *batch, Emit callback) {
    @autoreleasepool {
        @try {
            if (paths.count) {
                __attribute__((objc_precise_lifetime)) NSMutableArray<NSData *> *storage =
                    [NSMutableArray arrayWithCapacity:paths.count];
                __attribute__((objc_precise_lifetime)) NSMutableData *pointers =
                    [NSMutableData dataWithLength:paths.count * sizeof(char *)];
                const char **argv = pointers.mutableBytes;
                for (NSString *path in paths) {
                    char bytes[PATH_MAX];
                    if (!safePath(path, bytes)) break;
                    NSData *entry = [NSData dataWithBytes:bytes length:strlen(bytes) + 1];
                    argv[storage.count] = entry.bytes;
                    [storage addObject:entry];
                }
                if (storage.count == paths.count) {
                    callback(Completed, dropID, 0, 0, argv, paths.count, batch.fileSystemRepresentation);
                    return;
                }
            }
        } @catch (NSException *exception) {}
        @try { if (batch) ddg_file_drop_cleanup(batch.fileSystemRepresentation); }
        @catch (NSException *exception) {}
        callback(Cancelled, dropID, 0, 0, NULL, 0, NULL);
    }
}

// The SDK calls the reader once per promised file, including failures. A receiver
// may describe several legacy files; fileNames is populated only after requesting them.
@interface DdgPromiseResult : NSObject
@property NSArray<NSString *> *names;
@property NSMutableArray<NSString *> *paths;
@property NSUInteger callbacks;
@property BOOL unsafePath;
@property BOOL finished;
@end
@implementation DdgPromiseResult
@end

// Called under the result lock, including when callbacks precede fileNames.
static void promiseProgress(DdgPromiseResult *result, dispatch_group_t group) {
    if (!result.finished && result.names && result.callbacks >= MAX((NSUInteger)1, result.names.count)) {
        result.finished = YES;
        dispatch_group_leave(group);
    }
}

static NSString *promisedPath(NSURL *url, NSString *batch, BOOL *unsafePath) {
    NSString *path = url.path;
    char bytes[PATH_MAX], resolved[PATH_MAX];
    if (!safePath(path, bytes)) {
        *unsafePath = YES;
        return nil;
    }
    struct stat st;
    if (lstat(bytes, &st) != 0 || !S_ISREG(st.st_mode) || !realpath(bytes, resolved)) return nil;
    const char *dir = batch.fileSystemRepresentation;
    size_t len = strlen(dir);
    if (strncmp(dir, resolved, len) || resolved[len] != '/') return nil;
    NSString *valid = [[NSFileManager defaultManager] stringWithFileSystemRepresentation:resolved length:strlen(resolved)];
    if (!safePath(valid, bytes)) {
        *unsafePath = YES;
        return nil;
    }
    return valid;
}

static NSArray<NSString *> *orderedPromisePaths(NSArray<DdgPromiseResult *> *results) {
    NSMutableArray<NSString *> *ordered = [NSMutableArray array];
    for (DdgPromiseResult *result in results) {
        @synchronized (result) {
            if (result.unsafePath) return nil;
            // Preserve receiver order and the advertised order within legacy batches.
            for (NSString *name in result.names) {
                NSUInteger i = [result.paths indexOfObjectPassingTest:^BOOL(NSString *path, NSUInteger idx, BOOL *stop) {
                    (void)idx; (void)stop;
                    return [path.lastPathComponent isEqualToString:name];
                }];
                if (i != NSNotFound) {
                    [ordered addObject:result.paths[i]];
                    [result.paths removeObjectAtIndex:i];
                }
            }
            [ordered addObjectsFromArray:result.paths];
        }
    }
    return ordered;
}

static BOOL receivePromises(NSPasteboard *board, NSString *batch, uint64_t dropID) {
    NSArray<NSFilePromiseReceiver *> *receivers = [board readObjectsForClasses:@[NSFilePromiseReceiver.class] options:nil];
    if (!receivers.count || receivers.count > 16) return NO;
    NSURL *dest = [NSURL fileURLWithPath:batch isDirectory:YES];
    NSOperationQueue *queue = [NSOperationQueue new];
    queue.maxConcurrentOperationCount = 4;
    dispatch_group_t group = dispatch_group_create();
    NSMutableArray<DdgPromiseResult *> *results = [NSMutableArray arrayWithCapacity:receivers.count];
    BOOL accepted = YES;
    for (NSFilePromiseReceiver *receiver in receivers) {
        DdgPromiseResult *result = [DdgPromiseResult new];
        result.paths = [NSMutableArray array];
        [results addObject:result];
        dispatch_group_enter(group);
        @try {
            [receiver receivePromisedFilesAtDestination:dest options:@{} operationQueue:queue reader:^(NSURL *url, NSError *error) {
                @autoreleasepool {
                    @synchronized (result) {
                        if (result.finished) return;
                        @try {
                            BOOL unsafePath = NO;
                            NSString *path = error ? nil : promisedPath(url, batch, &unsafePath);
                            if (unsafePath) result.unsafePath = YES;
                            if (path) [result.paths addObject:path];
                        } @catch (NSException *exception) {
                            result.unsafePath = YES;
                        }
                        ++result.callbacks;
                        promiseProgress(result, group);
                    }
                }
            }];
            @synchronized (result) {
                result.names = receiver.fileNames ?: @[];
                promiseProgress(result, group);
            }
        } @catch (NSException *exception) {
            @synchronized (result) {
                if (!result.finished) {
                    result.finished = YES;
                    dispatch_group_leave(group);
                }
            }
            accepted = NO;
            break;
        }
    }
    dispatch_group_notify(group, dispatch_get_main_queue(), ^{
        @autoreleasepool {
            (void)queue; // Retain the receiver's operation queue through completion.
            NSArray<NSString *> *paths = nil;
            @try { if (accepted) paths = orderedPromisePaths(results); }
            @catch (NSException *exception) {}
            finish(dropID, paths, batch, emit);
        }
    });
    // Once callbacks have been installed, the group owns batch cleanup on every path.
    return YES;
}

enum { Register, Enter, Update, Exit, Perform, Conclude, MethodCount };
typedef struct { Class cls; IMP original[MethodCount]; BOOL patched; } Hooks;
static Hooks hooks[2];
static NSArray<NSPasteboardType> *extraTypes;

static Hooks *windowHooks(NSWindow *window) {
    for (Class cls = object_getClass(window); cls; cls = class_getSuperclass(cls)) {
        for (NSUInteger i = 0; i < 2; ++i) if (cls == hooks[i].cls) return &hooks[i];
    }
    return NULL;
}

static void registerTypes(NSWindow *window, SEL cmd, NSArray<NSPasteboardType> *types) {
    @autoreleasepool {
        @try {
            NSMutableOrderedSet *merged = [NSMutableOrderedSet orderedSetWithArray:types ?: @[]];
            [merged addObjectsFromArray:extraTypes];
            ((void (*)(id, SEL, NSArray *))windowHooks(window)->original[Register])(window, cmd, merged.array);
        } @catch (NSException *exception) {}
    }
}

static NSPoint position(NSWindow *window, id<NSDraggingInfo> info) {
    NSPoint point = info.draggingLocation;
    point.y = window.contentView.bounds.size.height - point.y;
    return point;
}

static void endHover(DdgDragState *drag) {
    if (drag.customDragActive) {
        drag.customDragActive = NO;
        emit(Exited, 0, 0, 0, NULL, 0, NULL);
    }
}

static NSDragOperation draggingEntered(NSWindow *window, SEL cmd, id<NSDraggingInfo> info) {
    @autoreleasepool {
        @try {
            endHover(state(window));
            DdgDragState *drag = [DdgDragState new];
            drag.kind = classify(info.draggingPasteboard);
            objc_setAssociatedObject(window, &dragStateKey, drag, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
            if (drag.kind == Finder) {
                return ((NSDragOperation (*)(id, SEL, id))windowHooks(window)->original[Enter])(window, cmd, info);
            }
            if (drag.kind == Rejected) return NSDragOperationNone;
            NSPoint point = position(window, info);
            drag.customDragActive = YES;
            emit(Hover, 0, point.x, point.y, NULL, 0, NULL);
            return NSDragOperationCopy;
        } @catch (NSException *exception) { return NSDragOperationNone; }
    }
}

static NSDragOperation draggingUpdated(NSWindow *window, SEL cmd, id<NSDraggingInfo> info) {
    @autoreleasepool {
        @try {
            DdgDragState *drag = state(window);
            if (drag.kind == Finder) {
                return ((NSDragOperation (*)(id, SEL, id))windowHooks(window)->original[Update])(window, cmd, info);
            }
            if (!drag.customDragActive) return NSDragOperationNone;
            NSPoint point = position(window, info);
            emit(Hover, 0, point.x, point.y, NULL, 0, NULL);
            return NSDragOperationCopy;
        } @catch (NSException *exception) { return NSDragOperationNone; }
    }
}

static void draggingExited(NSWindow *window, SEL cmd, id<NSDraggingInfo> info) {
    @autoreleasepool {
        @try {
            DdgDragState *drag = state(window);
            endHover(drag);
            if (drag.kind == Finder) {
                ((void (*)(id, SEL, id))windowHooks(window)->original[Exit])(window, cmd, info);
            }
        } @catch (NSException *exception) {}
    }
}

static void activateDropWindow(NSWindow *window) {
    if (@available(macOS 14.0, *)) {
        [NSApp activate];
    }
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
    [NSApp activateIgnoringOtherApps:YES];
#pragma clang diagnostic pop
    [window makeKeyAndOrderFront:nil];
}

static BOOL performDrag(NSWindow *window, SEL cmd, id<NSDraggingInfo> info) {
    @autoreleasepool {
        uint64_t dropID = 0;
        NSString *batch = nil;
        @try {
            DdgDragState *drag = state(window);
            if (drag.kind == Finder) {
                activateDropWindow(window);
                return ((BOOL (*)(id, SEL, id))windowHooks(window)->original[Perform])(window, cmd, info);
            }
            if (!drag.customDragActive) return NO;
            endHover(drag);
            drag.customConclude = YES;
            NSPoint point = position(window, info);
            dropID = ++nextDropID;
            emit(Started, dropID, point.x, point.y, NULL, 0, NULL);
            activateDropWindow(window);
            NSPasteboard *board = info.draggingPasteboard;
            DdgDropKind kind = classify(board);
            NSArray<NSString *> *paths = nil;
            switch (kind) {
                case LocalURLs: paths = localPaths(board); break;
                case Promise:
                    batch = newBatch();
                    if (batch && receivePromises(board, batch, dropID)) return YES;
                    break;
                case PNG: case TIFF: {
                    NSData *png = pngData(board, kind);
                    if (!png.length || png.length > MaxPNG) break;
                    batch = newBatch();
                    NSString *image = batch ? stageImage(png, batch) : nil;
                    if (image) paths = @[image];
                    break;
                }
                default: break;
            }
            if (paths.count) {
                dispatch_async(dispatch_get_main_queue(), ^{ finish(dropID, paths, batch, emit); });
                return YES;
            }
        } @catch (NSException *exception) {}
        if (dropID) finish(dropID, nil, batch, emit);
        return NO;
    }
}

static void concludeDrag(NSWindow *window, SEL cmd, id<NSDraggingInfo> info) {
    @autoreleasepool {
        @try {
            DdgDragState *drag = state(window);
            objc_setAssociatedObject(window, &dragStateKey, nil, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
            if (!drag.customConclude && drag.kind == Finder) {
                ((void (*)(id, SEL, id))windowHooks(window)->original[Conclude])(window, cmd, info);
            }
        } @catch (NSException *exception) {}
    }
}

static BOOL patch(Hooks *hook) {
    if (hook->patched) return YES;
    SEL selectors[] = { @selector(registerForDraggedTypes:), @selector(draggingEntered:),
        @selector(draggingUpdated:), @selector(draggingExited:), @selector(performDragOperation:),
        @selector(concludeDragOperation:) };
    IMP replacements[] = { (IMP)registerTypes, (IMP)draggingEntered, (IMP)draggingUpdated,
        (IMP)draggingExited, (IMP)performDrag, (IMP)concludeDrag };
    Method methods[MethodCount];
    for (NSUInteger i = 0; i < MethodCount; ++i) {
        methods[i] = class_getInstanceMethod(hook->cls, selectors[i]);
        if (!methods[i]) return NO;
        hook->original[i] = method_getImplementation(methods[i]);
    }
    // class_replaceMethod adds a class-local override for inherited methods. It
    // never changes the superclass IMP, unlike method_setImplementation.
    for (NSUInteger i = 0; i < MethodCount; ++i) {
        class_replaceMethod(hook->cls, selectors[i], replacements[i], method_getTypeEncoding(methods[i]));
    }
    hook->patched = YES;
    return YES;
}

uint8_t ddg_file_drop_install(Emit callback) {
    @autoreleasepool {
        @try {
            if (!NSThread.isMainThread) return 1;
            if (!callback) return 3;
            static BOOL installed;
            if (installed) return 0;
            hooks[0].cls = objc_lookUpClass("GPUIWindow");
            if (!hooks[0].cls) return 2;
            hooks[1].cls = objc_lookUpClass("GPUIPanel");
            extraTypes = [@[NSPasteboardTypeFileURL, NSPasteboardTypePNG, NSPasteboardTypeTIFF]
                arrayByAddingObjectsFromArray:NSFilePromiseReceiver.readableDraggedTypes];
            emit = callback;
            if (!patch(&hooks[0])) return 3;
            if (hooks[1].cls) patch(&hooks[1]);
            // GPUI 0.2.2 registers exactly FinderFiles; NSWindow has no getter.
            for (NSWindow *window in NSApp.windows) {
                Hooks *hook = windowHooks(window);
                if (hook && hook->patched) [window registerForDraggedTypes:@[finderFiles()]];
            }
            installed = YES;
            return 0;
        } @catch (NSException *exception) { return 3; }
    }
}

// Tests only use a unique named board, never a live board.
@interface DdgPromiseFixture : NSObject <NSFilePromiseProviderDelegate>
@end

@implementation DdgPromiseFixture
- (NSString *)filePromiseProvider:(NSFilePromiseProvider *)provider fileNameForType:(NSString *)type {
    (void)provider; (void)type;
    @autoreleasepool {
        @try { return @"promised.png"; }
        @catch (NSException *exception) { return @""; }
    }
}

- (void)filePromiseProvider:(NSFilePromiseProvider *)provider writePromiseToURL:(NSURL *)url
          completionHandler:(void (^)(NSError *))completionHandler {
    (void)provider; (void)url;
    @autoreleasepool {
        @try {
            // This fixture verifies only AppKit's advertised representation.
            completionHandler([NSError errorWithDomain:NSCocoaErrorDomain code:NSFileWriteUnknownError userInfo:nil]);
        } @catch (NSException *exception) {}
    }
}
@end

uint8_t ddg_file_drop_test_classify_provider(const char *boardName) {
    @autoreleasepool {
        @try {
            NSPasteboard *board = [NSPasteboard pasteboardWithName:@(boardName)];
            __attribute__((objc_precise_lifetime)) DdgPromiseFixture *fixture = [DdgPromiseFixture new];
            NSFilePromiseProvider *provider = [[NSFilePromiseProvider alloc]
                initWithFileType:NSPasteboardTypePNG delegate:fixture];
            [board clearContents];
            return [board writeObjects:@[provider]] ? classify(board) : Rejected;
        } @catch (NSException *exception) { return Rejected; }
    }
}

uint8_t ddg_file_drop_test_promise_result(const char *directory, const char *outside, Emit callback) {
    @autoreleasepool {
        @try {
            dispatch_group_t group = dispatch_group_create();
            DdgPromiseResult *result = [DdgPromiseResult new];
            result.names = @[];
            dispatch_group_enter(group);
            promiseProgress(result, group);
            if (result.finished || dispatch_group_wait(group, DISPATCH_TIME_NOW) == 0) return 1;
            ++result.callbacks;
            promiseProgress(result, group);
            if (!result.finished || dispatch_group_wait(group, DISPATCH_TIME_NOW) != 0) return 2;

            NSString *batch = @(directory);
            NSString *first = [batch stringByAppendingPathComponent:@"first.png"];
            NSString *second = [batch stringByAppendingPathComponent:@"second.png"];
            BOOL unsafePath = NO;
            NSString *valid = promisedPath([NSURL fileURLWithPath:first], batch, &unsafePath);
            if (![valid isEqualToString:first] || unsafePath) return 3;
            NSString *link = [batch stringByAppendingPathComponent:@"link.png"];
            if (promisedPath([NSURL fileURLWithPath:link], batch, &unsafePath) || unsafePath) return 4;
            if (promisedPath([NSURL fileURLWithPath:@(outside)], batch, &unsafePath) || unsafePath) return 5;

            DdgPromiseResult *legacy = [DdgPromiseResult new];
            legacy.names = @[@"first.png", @"second.png"];
            legacy.paths = [NSMutableArray arrayWithArray:@[second, valid]];
            NSArray<NSString *> *ordered = orderedPromisePaths(@[legacy]);
            if (![ordered isEqualToArray:@[first, second]]) return 6;
            finish(1, ordered, batch, callback);

            NSString *bad = [batch stringByAppendingPathComponent:@"bad\nname.png"];
            if (promisedPath([NSURL fileURLWithPath:bad], batch, &unsafePath) || !unsafePath) return 7;
            legacy.paths = [ordered mutableCopy];
            legacy.unsafePath = unsafePath;
            finish(2, orderedPromisePaths(@[legacy]), batch, callback);
            if ([[NSFileManager defaultManager] fileExistsAtPath:batch]) return 8;
            return 0;
        } @catch (NSException *exception) { return 9; }
    }
}

bool ddg_file_drop_test_finder(const char *name) {
    @autoreleasepool {
        @try {
            if (!name) return false;
            NSPasteboard *board = [NSPasteboard pasteboardWithName:@(name)];
            [board declareTypes:@[finderFiles()] owner:nil];
            // An empty fixture string prevents AppKit from synthesizing a URL item.
            return [board setPropertyList:@[@""] forType:finderFiles()];
        } @catch (NSException *exception) { return false; }
    }
}

bool ddg_file_drop_test_has_board_filenames(const char *name) {
    @autoreleasepool {
        @try { return name && hasBoardFilenames([NSPasteboard pasteboardWithName:@(name)]); }
        @catch (NSException *exception) { return false; }
    }
}

uint8_t ddg_file_drop_test_read(const char *name, Emit callback) {
    @autoreleasepool {
        @try {
            if (!name) return Rejected;
            NSPasteboard *board = [NSPasteboard pasteboardWithName:@(name)];
            DdgDropKind kind = classify(board);
            if (kind == LocalURLs) finish(1, localPaths(board), nil, callback);
            if (kind == PNG || kind == TIFF) {
                NSData *data = pngData(board, kind);
                NSString *batch = newBatch();
                NSString *path = batch ? stageImage(data, batch) : nil;
                finish(1, path ? @[path] : nil, batch, callback);
            }
            return kind;
        } @catch (NSException *exception) { return Rejected; }
    }
}
