#import <Cocoa/Cocoa.h>
#include "ddg_cef.h"
#include <dlfcn.h>
#include <cstdio>
#include <initializer_list>
#include <vector>
#import <objc/runtime.h>

#define BIND(fn) auto fn = reinterpret_cast<decltype(&::fn)>(dlsym(lib, #fn)); if (!fn) return 1;

@interface SmokeApp : NSApplication
@property(nonatomic, copy) void (^onCloseEvent)(void);
@property(nonatomic) NSUInteger forwardedKeyDowns;
@end

@implementation SmokeApp
- (void)sendEvent:(NSEvent*)event {
    if (event.type == NSEventTypeKeyDown) ++_forwardedKeyDowns;
    if (event.type == NSEventTypeApplicationDefined && event.subtype == 42) self.onCloseEvent();
    else [super sendEvent:event];
}
@end

// Exercise the key-window policy without taking focus from the desktop's active app.
@interface SmokeWindow : NSWindow
@property(nonatomic) BOOL smokeKey;
@end

@implementation SmokeWindow
- (BOOL)isKeyWindow { return self.smokeKey || [super isKeyWindow]; }
@end

@interface SmokeParent : NSView
@end

@implementation SmokeParent
- (BOOL)acceptsFirstResponder { return YES; }
@end

static void run_turn() {
    @autoreleasepool {
        NSEvent* event = [NSApp nextEventMatchingMask:NSEventMaskAny
            untilDate:[NSDate dateWithTimeIntervalSinceNow:0.03] inMode:NSDefaultRunLoopMode dequeue:YES];
        if (event) [NSApp sendEvent:event];
        [NSApp updateWindows];
    }
}

static bool wait_for(auto ready, double timeout = 5) {
    NSDate* deadline = [NSDate dateWithTimeIntervalSinceNow:timeout];
    while (!ready()) {
        if (deadline.timeIntervalSinceNow <= 0) return false;
        run_turn();
    }
    return true;
}

static NSView* focusable(NSView* root) {
    if (root.acceptsFirstResponder) return root;
    for (NSView* child in root.subviews) {
        if (NSView* view = focusable(child)) return view;
    }
    return nil;
}

int main(int argc, char** argv) {
    if (argc != 4 && argc != 5) return 2;
    @autoreleasepool {
        SmokeApp* app = (SmokeApp*)[SmokeApp sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
        [NSApp finishLaunching];
        // GPUI can already have KVO observers before the first browser opens.
        NSObject* observer = [NSObject new];
        [app addObserver:observer forKeyPath:@"effectiveAppearance" options:0 context:nil];
        Class observedClass = object_getClass(app);
        void* lib = dlopen(argv[1], RTLD_NOW | RTLD_LOCAL);
        if (!lib) { fprintf(stderr, "%s\n", dlerror()); return 1; }
        BIND(ddg_cef_prewarm_v1)
        BIND(ddg_cef_create_v1)
        BIND(ddg_cef_take_download_notice_v1)
        BIND(ddg_cef_bounds)
        BIND(ddg_cef_hide)
        BIND(ddg_cef_set_inspecting)
        BIND(ddg_cef_take_inspect_event)
        BIND(ddg_cef_set_shortcuts_v1)
        BIND(ddg_cef_set_shortcut_handler_v1)
        BIND(ddg_cef_has_focus_v1)
        BIND(ddg_cef_blur)
        BIND(ddg_cef_close)
        BIND(ddg_cef_can_shutdown)
        BIND(ddg_cef_shutdown)
        if (!ddg_cef_can_shutdown()) return 1;
        BIND(ddg_cef_navigate)
        BIND(ddg_cef_action)
        BIND(ddg_cef_send_cdp_v1)
        BIND(ddg_cef_take_cdp_v1)
        BIND(ddg_cef_zoom_v1)
        BIND(ddg_cef_document_revision_v1)
        BIND(ddg_cef_address_revision_v1)
        BIND(ddg_cef_current_url)
        BIND(ddg_cef_navigation_state)
        BIND(ddg_cef_title)
        SmokeWindow* window = [[SmokeWindow alloc] initWithContentRect:NSMakeRect(100, 100, 640, 480)
            styleMask:NSWindowStyleMaskTitled backing:NSBackingStoreBuffered defer:NO];
        window.title = @"DDG CEF isolated smoke";
        NSView* parent = [[SmokeParent alloc] initWithFrame:window.contentView.bounds];
        window.contentView = parent;
        [window orderFrontRegardless];
        NSString* work = @(argv[3]);
        NSString* root = [work stringByAppendingPathComponent:@"browser"];
        NSString* folder = [work stringByAppendingPathComponent:@"downloads"];
        NSString* start = @(argv[2]);
        ddg_cef_options_v1 options{root.fileSystemRepresentation, nullptr, nullptr, 0};
        const char* key = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const char* other_key = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        if (argc == 4) {
            // Prewarm shares the real initializer but has no page, view, or tab context.
            if (ddg_cef_prewarm_v1(".") || !ddg_cef_prewarm_v1(options.root) ||
                !ddg_cef_prewarm_v1(options.root) || !ddg_cef_can_shutdown() ||
                parent.subviews.count != 0 ||
                [NSFileManager.defaultManager fileExistsAtPath:
                    [root stringByAppendingPathComponent:[NSString stringWithFormat:@"cef/%s", key]]]) {
                fprintf(stderr, "engine-only prewarm failed\n");
                return 1;
            }
        }
        const auto title_is = [&](void* view, NSString* expected) {
            @autoreleasepool {
                uint16_t title[2048];
                size_t length = ddg_cef_title(view, title, 2048);
                return length && [[[NSString alloc] initWithCharacters:title length:length] isEqualToString:expected];
            }
        };
        const auto open = [&](NSString* path, ddg_cef_options_v1 opts) {
            NSString* target = [start stringByAppendingString:path];
            void* handle = nullptr;
            wait_for([&] {
                int pending = 0;
                handle = ddg_cef_create_v1((__bridge void*)parent, target.UTF8String, &opts, &pending);
                return !pending;
            });
            return handle;
        };
        if (argc == 5) {
            options.profile_key = key;
            bool persisted;
            @autoreleasepool {
                void* view = open(@"read", options);
                persisted = view && wait_for([&] { return title_is(view, @"stored:stored"); });
                ddg_cef_close(view);
            }
            bool ready = wait_for([&] { return ddg_cef_can_shutdown() != 0; });
            if (ready) ddg_cef_shutdown();
            [app removeObserver:observer forKeyPath:@"effectiveAppearance"];
            fprintf(stderr, "CEF smoke: persisted after process restart=%d, ready=%d\n", persisted, ready);
            return persisted && ready ? 0 : 1;
        }
        bool checks_ok;
        // Release AppKit's temporary view references before waiting for CEF's close callbacks.
        @autoreleasepool {
            void* browser;
            NSView* child;
            @autoreleasepool {
                browser = open(@"", options);
                if (!browser) { fprintf(stderr, "create failed\n"); return 1; }
                if (object_getClass(app) != observedClass) return 1;
                [app removeObserver:observer forKeyPath:@"effectiveAppearance"];
                ddg_cef_bounds(browser, 24, 20, 592, 416);
                child = parent.subviews.lastObject;
                if (!child || child.subviews.count != 1 || !NSEqualRects(child.frame, NSMakeRect(24,44,592,416)) ||
                    !NSEqualRects(child.subviews.firstObject.frame, child.bounds)) return 1;
                ddg_cef_hide(browser, 1);
                if (!child.hidden) return 1;
                ddg_cef_hide(browser, 0);
                if (child.hidden) return 1;
            }
            // The fixture writes a marker only after the renderer runs 61 callbacks.
            NSString* marker = [NSProcessInfo.processInfo.environment objectForKey:@"DDG_CEF_SMOKE_MARKER"];
            bool loaded = wait_for([&] { return [NSFileManager.defaultManager fileExistsAtPath:marker]; }, 20);
            const auto address_is = [&](void* view, NSString* expected) {
                @autoreleasepool {
                    uint16_t address[2048];
                    const auto length = ddg_cef_current_url(view, address, 2048);
                    return length && [[[NSString alloc] initWithCharacters:address length:length] isEqualToString:expected];
                }
            };
            NSString* next = [start stringByAppendingString:@"#resized"];
            bool address_ok = address_is(browser, start);
            const auto initial_document = ddg_cef_document_revision_v1(browser);
            const bool initial_address_ok = ddg_cef_address_revision_v1(browser) == 1;
            ddg_cef_action(browser, 3);
            bool document_ok = initial_document == 2 && initial_address_ok && wait_for([&] {
                return ddg_cef_document_revision_v1(browser) > initial_document &&
                    !(ddg_cef_navigation_state(browser) & 4) && address_is(browser, start);
            });
            const auto reloaded_document = ddg_cef_document_revision_v1(browser);
            document_ok &= ddg_cef_address_revision_v1(browser) == 1;
            uint16_t too_short = 123;
            address_ok &= ddg_cef_current_url(browser, &too_short, 1) == 0 && too_short == 123;

            NSString* other_url = [start stringByAppendingString:@"other"];
            void* other;
            NSView* other_child;
            @autoreleasepool {
                other = open(@"other", options);
                if (!other) return 1;
                other_child = parent.subviews.lastObject;
                ddg_cef_bounds(other, 0, 0, 20, 20);
            }
            const auto other_unchanged = [&] {
                return address_is(other, other_url) && ddg_cef_navigation_state(other) == 0 &&
                    title_is(other, @"DDG other 🧭");
            };
            bool title_ok = wait_for(other_unchanged) && !title_is(browser, @"DDG other 🧭") &&
                ddg_cef_title(other, &too_short, 1) == 0 && too_short == 123 &&
                ddg_cef_title(other, nullptr, 2048) == 0;
            ddg_cef_hide(other, 1);
            bool history_ok = ddg_cef_navigation_state(browser) == 0;
            ddg_cef_navigate(browser, next.UTF8String);
            address_ok &= wait_for([&] { return address_is(browser, next); });
            document_ok &= ddg_cef_document_revision_v1(browser) == reloaded_document;
            history_ok &= wait_for([&] { return ddg_cef_navigation_state(browser) == 1; });
            ddg_cef_action(browser, 1);
            history_ok &= wait_for([&] { return address_is(browser, start) && ddg_cef_navigation_state(browser) == 2; });
            ddg_cef_action(browser, 2);
            history_ok &= wait_for([&] { return address_is(browser, next) && ddg_cef_navigation_state(browser) == 1; });
            ddg_cef_navigate(browser, [start stringByAppendingString:@"pending"].UTF8String);
            bool stop_ok = wait_for([&] { return (ddg_cef_navigation_state(browser) & 4) != 0; }) && other_unchanged();
            ddg_cef_action(browser, 4);
            stop_ok &= wait_for([&] { return (ddg_cef_navigation_state(browser) & 4) == 0; }) &&
                address_is(browser, next) && other_unchanged();
            const auto settled_at = [&](NSString* url, NSString* title) {
                return address_is(browser, url) && title_is(browser, title) &&
                    !(ddg_cef_navigation_state(browser) & 4);
            };
            const auto click_link = [&](bool hide, bool inactive) {
                // Use Chromium's actual native view input path, not DOM .click() or CDP input.
                NSPoint at = [child convertPoint:NSMakePoint(64, NSHeight(child.bounds) - 16) toView:nil];
                NSView* hit = [parent hitTest:at];
                [window makeFirstResponder:hit];
                const auto event = [&](NSEventType type, int count) {
                    return [NSEvent mouseEventWithType:type location:at modifierFlags:0
                        timestamp:NSProcessInfo.processInfo.systemUptime windowNumber:window.windowNumber
                        context:nil eventNumber:1 clickCount:count pressure:count];
                };
                [hit mouseMoved:event(NSEventTypeMouseMoved, 0)];
                bool moved = wait_for([&] { return title_is(browser, @"Trusted pointer moved"); });
                [hit mouseDown:event(NSEventTypeLeftMouseDown, 1)];
                bool pressed = wait_for([&] { return title_is(browser, @"Trusted pointer pressed"); });
                if (hide) ddg_cef_hide(browser, 1);
                if (inactive) window.smokeKey = NO;
                [hit mouseUp:event(NSEventTypeLeftMouseUp, 1)];
                return moved && pressed;
            };
            const auto link = [&](NSString* kind, bool opens) {
                NSString* fixture = [start stringByAppendingFormat:@"links?%@", kind];
                ddg_cef_navigate(browser, fixture.UTF8String);
                if (!wait_for([&] { return settled_at(fixture, @"Link fixture"); })) return false;
                const auto document = ddg_cef_document_revision_v1(browser);
                const auto address = ddg_cef_address_revision_v1(browser);
                const auto children = parent.subviews.count;
                const auto windows = app.windows.count;
                window.smokeKey = YES;
                const bool hide = [kind isEqualToString:@"hidden"];
                const bool pressed = click_link(hide, [kind isEqualToString:@"inactive"]);
                if (!opens) {
                    NSString* stays = [kind isEqualToString:@"stale"] ? [fixture stringByAppendingString:@"#changed"] : fixture;
                    bool blocked = wait_for([&] { return settled_at(stays, @"Trusted click"); });
                    if (hide) ddg_cef_hide(browser, 0);
                    const bool ok = pressed && blocked && parent.subviews.count == children && app.windows.count == windows &&
                        ddg_cef_document_revision_v1(browser) == document;
                    fprintf(stderr, "CEF smoke: native %s trusted press=%d blocked=%d\n", kind.UTF8String, pressed, ok);
                    return ok;
                }
                NSString* destination = [start stringByAppendingString:kind];
                bool landed = wait_for([&] { return settled_at(destination, @"Link destination"); });
                fprintf(stderr, "CEF smoke: native %s trusted press=%d landed=%d\n", kind.UTF8String, pressed, landed);
                if (!landed) return false;
                bool revisions = ddg_cef_document_revision_v1(browser) == document + 1 &&
                    ddg_cef_address_revision_v1(browser) == address + 1;
                ddg_cef_action(browser, 1);
                bool back = wait_for([&] { return address_is(browser, fixture) && ddg_cef_navigation_state(browser) == 3; });
                ddg_cef_action(browser, 2);
                return pressed && revisions && back && parent.subviews.count == children && app.windows.count == windows &&
                    wait_for([&] { return settled_at(destination, @"Link destination") && ddg_cef_navigation_state(browser) == 1; });
            };
            bool links_ok = link(@"ordinary", true);
            links_ok &= link(@"blank", true);
            for (NSString* kind in @[@"post", @"userinfo", @"unsafe", @"iframe", @"script", @"inactive", @"hidden", @"stale"])
                links_ok &= link(kind, false);
            window.smokeKey = NO;
            ddg_cef_navigate(browser, next.UTF8String);
            address_ok &= wait_for([&] { return address_is(browser, next) && !(ddg_cef_navigation_state(browser) & 4); });
            BOOL blocked_live = !ddg_cef_can_shutdown();
            BOOL resized = NO, blurred = NO;
            bool shortcuts_ok = false;
            @autoreleasepool {
                const auto consumed = [&](NSEventModifierFlags flags, NSString* key = @"w", bool repeat = false) {
                    auto before = app.forwardedKeyDowns;
                    [app sendEvent:[NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
                        modifierFlags:flags timestamp:0 windowNumber:window.windowNumber context:nil
                        characters:key charactersIgnoringModifiers:key isARepeat:repeat keyCode:[key isEqualToString:@"\t"] ? 48 : 13]];
                    return app.forwardedKeyDowns == before;
                };
                const auto ctrl = NSEventModifierFlagControl;
                const auto cmd = NSEventModifierFlagCommand;
                NSView* responder = focusable(child);
                if (responder && [window makeFirstResponder:responder] && window.firstResponder == responder) {
                    NSView* renderer = child.subviews.firstObject;
                    ddg_cef_bounds(browser, 100, 32, 500, 360);
                    resized = !child.hiddenOrHasHiddenAncestor && !renderer.hiddenOrHasHiddenAncestor &&
                        NSEqualRects(child.frame, NSMakeRect(100,88,500,360)) &&
                        NSEqualRects(renderer.frame, child.bounds) && window.firstResponder == responder;
                    std::vector<int> keys;
                    auto shortcuts = +[](void* context, uint16_t key, int mods, int repeat) -> int {
                        if (((key == 't' || key == 'w') && mods == 4) ||
                            (key == 'w' && mods == 2) || (key == '\t' && mods == 2)) {
                            if (!repeat) static_cast<std::vector<int>*>(context)->push_back(key);
                            return 1;
                        }
                        return 0;
                    };
                    ddg_cef_set_shortcut_handler_v1(browser, shortcuts, &keys);
                    shortcuts_ok = !consumed(cmd);
                    ddg_cef_set_shortcuts_v1(browser, 1);
                    [window makeFirstResponder:parent];
                    shortcuts_ok &= !ddg_cef_has_focus_v1(browser) && !consumed(cmd, @"t");
                    [window makeFirstResponder:responder];
                    shortcuts_ok &= ddg_cef_has_focus_v1(browser) && !ddg_cef_has_focus_v1(other) &&
                        !consumed(ctrl) && !consumed(cmd | NSEventModifierFlagShift) &&
                        !consumed(cmd | NSEventModifierFlagOption) && consumed(cmd, @"t", true) &&
                        keys.empty();
                    // Two real key presses before another AppKit turn must both reach the host.
                    shortcuts_ok &= consumed(cmd, @"t") && consumed(cmd) &&
                        consumed(ctrl, @"\t") && (keys == std::vector<int>{'t', 'w', '\t'});
                    ddg_cef_set_shortcuts_v1(browser, 3);
                    shortcuts_ok &= consumed(ctrl) && keys.back() == 'w';
                    ddg_cef_hide(browser, 1);
                    shortcuts_ok &= !ddg_cef_has_focus_v1(browser) && !consumed(cmd);
                    ddg_cef_hide(browser, 0);
                    ddg_cef_set_shortcuts_v1(browser, 3);
                    shortcuts_ok &= !consumed(cmd);
                    ddg_cef_set_shortcut_handler_v1(browser, nullptr, nullptr);
                    [window makeFirstResponder:responder];
                    ddg_cef_blur(browser);
                    blurred = window.firstResponder == parent && !child.hidden;
                }
            }
            const auto send_cdp = [&](void* view, NSString* method, NSInteger id_value, NSDictionary* params) {
                NSData* data = [NSJSONSerialization dataWithJSONObject:@{
                    @"id": @(id_value), @"method": method, @"params": params,
                } options:0 error:nil];
                return ddg_cef_send_cdp_v1(view, static_cast<const uint8_t*>(data.bytes), data.length) == 1;
            };
            const auto take_cdp = [&](void* view) -> NSDictionary* {
                const auto length = ddg_cef_take_cdp_v1(view, nullptr, 0);
                if (length <= 0 || length > (8 << 20)) return nil;
                NSMutableData* data = [NSMutableData dataWithLength:length];
                if (ddg_cef_take_cdp_v1(view, static_cast<uint8_t*>(data.mutableBytes), data.length) != length) return nil;
                return [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
            };
            const auto shield_check = [&] {
                const char* stage = "setup";
                const auto eval = [&](NSString* expression, NSInteger request) {
                    return send_cdp(browser, @"Runtime.evaluate", request, @{@"expression": expression});
                };
                if (!eval(@"document.body.style.minHeight='4000px'; scrollTo(0,0); let blockedEvents=0; "
                    "document.addEventListener('mousedown',()=>{blockedEvents++; document.title='ordinary click'}); "
                    "document.addEventListener('click',()=>{blockedEvents++; document.title='page activation'}); "
                    "document.addEventListener('dragstart',()=>blockedEvents++); "
                    "document.addEventListener('keydown',()=>blockedEvents++); "
                    "addEventListener('scroll',()=>document.title='inspect wheel'); document.title='inspect ready'", 45001) ||
                    !wait_for([&] { return title_is(browser, @"inspect ready"); })) return false;
                if (!send_cdp(browser, @"Page.getFrameTree", 45004, @{})) return false;
                NSDictionary* tree = nil;
                if (!wait_for([&] { while (NSDictionary* item = take_cdp(browser)) {
                    if ([item[@"id"] isEqual:@45004]) { tree = item; return true; }
                } return false; })) return false;
                NSString* frame = tree[@"result"][@"frameTree"][@"frame"][@"id"];
                if (!frame || !send_cdp(browser, @"Page.createIsolatedWorld", 45005,
                    @{@"frameId": frame, @"worldName": @"ddg-smoke-annotation"})) return false;
                NSNumber* context = nil;
                if (!wait_for([&] { while (NSDictionary* item = take_cdp(browser)) {
                    if ([item[@"id"] isEqual:@45005]) { context = item[@"result"][@"executionContextId"]; return true; }
                } return false; }) || !context) return false;
                if (!send_cdp(browser, @"Runtime.evaluate", 45006, @{@"contextId": context, @"expression":
                    @"addEventListener('pointermove', e => { if(e.isTrusted && !e.buttons) "
                    "document.title='trusted move '+e.clientX+','+e.clientY; }, true); "
                    "addEventListener('pointerout', e => { if(e.isTrusted && !e.relatedTarget) "
                    "document.title='trusted exit'; }, true); document.title='listeners ready'"}) ||
                    !wait_for([&] { return title_is(browser, @"listeners ready"); })) return false;
                window.smokeKey = YES;
                const auto check = [&] {
                    NSView* renderer = child.subviews.firstObject;
                    if (NSView* responder = focusable(renderer)) [window makeFirstResponder:responder];
                    if (!ddg_cef_set_inspecting(browser, true) || !ddg_cef_set_inspecting(browser, true) ||
                        ddg_cef_has_focus_v1(browser) || child.subviews.count != 2 || renderer.hiddenOrHasHiddenAncestor) return false;
                    NSView* shield = child.subviews.lastObject;
                    const auto point = [&](CGFloat x) {
                        return [child convertPoint:NSMakePoint(x, NSHeight(child.bounds) - 40) toView:nil];
                    };
                    if ([parent hitTest:point(80)] != shield || shield.isOpaque) return false;
                    const auto mouse = [&](NSEventType type, CGFloat x, int count = 0) {
                        return [NSEvent mouseEventWithType:type location:point(x) modifierFlags:0
                            timestamp:NSProcessInfo.processInfo.systemUptime windowNumber:window.windowNumber
                            context:nil eventNumber:2 clickCount:count pressure:count];
                    };
                    uint8_t kind;
                    float x, y;
                    const auto take = [&](uint8_t wanted, float px = 0, float py = 0) {
                        return ddg_cef_take_inspect_event(browser, &kind, &x, &y) && kind == wanted && x == px && y == py;
                    };
                    const auto empty = [&] { return !ddg_cef_take_inspect_event(browser, &kind, &x, &y); };
                    const auto click = [&] {
                        [shield mouseDown:mouse(NSEventTypeLeftMouseDown, 80, 1)];
                        [shield mouseUp:mouse(NSEventTypeLeftMouseUp, 80, 1)];
                    };
                    stage = "move";
                    [shield mouseMoved:mouse(NSEventTypeMouseMoved, 79)];
                    [shield mouseMoved:mouse(NSEventTypeMouseMoved, 80)];
                    if (!wait_for([&] { return title_is(browser, @"trusted move 80,40"); })) {
                        fprintf(stderr, "CEF smoke: isolated world did not observe trusted movement at 80,40\n");
                        return false;
                    }
                    if (!empty()) return false;
                    stage = "forgery";
                    if (!eval(@"dispatchEvent(new PointerEvent('pointermove', {clientX:12,clientY:12})); "
                        "document.title === 'trusted move 80,40' && (document.title='forgery ignored')", 45007) ||
                        !wait_for([&] { return title_is(browser, @"forgery ignored"); }) || !empty()) return false;
                    stage = "click and drag";
                    click();
                    if (!take(2, 80, 40) || !empty()) return false;
                    [shield mouseDown:mouse(NSEventTypeLeftMouseDown, 80, 1)];
                    [shield mouseDragged:mouse(NSEventTypeLeftMouseDragged, 90, 1)];
                    [shield mouseUp:mouse(NSEventTypeLeftMouseUp, 90, 1)];
                    [shield rightMouseDown:mouse(NSEventTypeRightMouseDown, 80, 1)];
                    [shield rightMouseUp:mouse(NSEventTypeRightMouseUp, 80, 1)];
                    if (!empty()) return false;
                    stage = "keyboard block";
                    if (NSView* responder = focusable(renderer)) [window makeFirstResponder:responder];
                    [app sendEvent:[NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
                        modifierFlags:0 timestamp:0 windowNumber:window.windowNumber context:nil
                        characters:@"a" charactersIgnoringModifiers:@"a" isARepeat:NO keyCode:0]];
                    ddg_cef_blur(browser);
                    if (!eval(@"blockedEvents === 0 && (document.title='blocked input')", 45008) ||
                        !wait_for([&] { return title_is(browser, @"blocked input"); })) return false;
                    stage = "exit";
                    [shield mouseExited:mouse(NSEventTypeMouseMoved, 80)];
                    if (!empty() || !wait_for([&] { return title_is(browser, @"trusted exit"); })) return false;
                    stage = "bounds and hide";
                    click();
                    ddg_cef_bounds(browser, 100, 32, 499, 360);
                    if (!empty()) return false;
                    ddg_cef_bounds(browser, 100, 32, 500, 360);
                    if (!empty()) return false;
                    click();
                    ddg_cef_hide(browser, 1);
                    ddg_cef_hide(browser, 0);
                    if (!empty() || [parent hitTest:point(80)] != shield) return false;
                    if (send_cdp(browser, @"Input.dispatchKeyEvent", 45002, @{@"type": @"char", @"text": @"x"})) return false;
                    if (!eval(@"document.title === 'trusted exit' && (document.title = 'inspect still ready')", 45003) ||
                        !wait_for([&] { return title_is(browser, @"inspect still ready"); })) return false;
                    stage = "wheel";
                    CGEventRef wheel = CGEventCreateScrollWheelEvent(nullptr, kCGScrollEventUnitPixel, 1, -200);
                    if (!wheel) return false;
                    const NSPoint at = point(80);
                    CGEventSetLocation(wheel, CGPointMake(at.x, NSHeight(NSScreen.screens.firstObject.frame) - at.y));
                    NSEvent* event = [NSEvent eventWithCGEvent:wheel];
                    CFRelease(wheel);
                    click();
                    [shield mouseDown:mouse(NSEventTypeLeftMouseDown, 80, 1)];
                    [shield scrollWheel:event];
                    [shield mouseUp:mouse(NSEventTypeLeftMouseUp, 80, 1)];
                    if (!take(4, 80, 40) || !empty() || !wait_for([&] { return title_is(browser, @"inspect wheel"); })) return false;
                    stage = "restore";
                    click();
                    if (!ddg_cef_set_inspecting(browser, false) || !ddg_cef_set_inspecting(browser, false) ||
                        !empty() || shield.superview || child.subviews.count != 1) return false;
                    NSView* restored = [parent hitTest:at];
                    if (![restored isDescendantOf:renderer]) return false;
                    [restored mouseDown:mouse(NSEventTypeLeftMouseDown, 80, 1)];
                    [restored mouseUp:mouse(NSEventTypeLeftMouseUp, 80, 1)];
                    return wait_for([&] { return title_is(browser, @"page activation"); });
                };
                const bool ok = check();
                ddg_cef_set_inspecting(browser, false);
                window.smokeKey = NO;
                while (take_cdp(browser)) {}
                fprintf(stderr, "CEF smoke: transparent shield trusted movement, click block, scroll and restore=%d (stage=%s)\n", ok, stage);
                return ok;
            };
            if (!shield_check()) return 1;
            // The fixture changes its address twice in one JS turn, before the first
            // read of the consent stamp. No Page.enable subscription is involved.
            bool early_address_ok = false;
            @autoreleasepool {
                void* early = open(@"other", options);
                if (!early) return 1;
                ddg_cef_bounds(early, 0, 0, 64, 64);
                if (wait_for([&] { return title_is(early, @"DDG other 🧭"); }) &&
                    send_cdp(early, @"Runtime.evaluate", 1, @{@"expression":
                        @"history.pushState(null, '', '#early'); history.replaceState(null, '', location.pathname); document.title = 'early address';"})) {
                    early_address_ok = wait_for([&] {
                        return title_is(early, @"early address") && address_is(early, other_url) &&
                            ddg_cef_navigation_state(early) == 1;
                    }) && ddg_cef_document_revision_v1(early) == 2 && ddg_cef_address_revision_v1(early) == 3;
                }
                ddg_cef_close(early);
            }
            fprintf(stderr, "CEF smoke: early same-document address revision=%d\n", early_address_ok);
            document_ok &= early_address_ok;
            NSInteger sequence = 0;
            const auto viewport = [&](NSInteger width, NSInteger height, double scale) {
                NSArray* sample = nil;
                const auto id_value = ++sequence;
                if (!send_cdp(browser, @"Runtime.evaluate", id_value,
                              @{@"expression": @"[innerWidth, innerHeight, devicePixelRatio]", @"returnByValue": @YES})) return false;
                return wait_for([&] {
                    NSDictionary* reply = take_cdp(browser);
                    if (![reply[@"id"] isEqual:@(id_value)]) return false;
                    sample = reply[@"result"][@"result"][@"value"];
                    return true;
                }, 1) && sample.count == 3 && [sample[0] integerValue] == width &&
                    [sample[1] integerValue] == height && fabs([sample[2] doubleValue] - scale) < 0.001;
            };
            std::vector<uint8_t> oversized((1 << 20) + 1);
            const double scale = window.backingScaleFactor;
            bool cdp_ok = !ddg_cef_send_cdp_v1(browser, oversized.data(), oversized.size()) &&
                !send_cdp(browser, @"Target.getTargets", 1, @{}) &&
                !send_cdp(browser, @"Browser.close", 1, @{}) &&
                !send_cdp(browser, @"Emulation.setDeviceMetricsOverride", 1, @{}) &&
                ddg_cef_take_cdp_v1(other, nullptr, 0) == 0 && wait_for([&] { return viewport(500, 360, scale); });
            ddg_cef_bounds(browser, 24, 20, 592, 416);
            bool viewport_ok = wait_for([&] { return viewport(592, 416, scale); });
            const auto zoom_key = [&](NSString* key, NSEventModifierFlags extra = 0) {
                auto before = app.forwardedKeyDowns;
                [app sendEvent:[NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
                    modifierFlags:NSEventModifierFlagCommand | extra timestamp:0 windowNumber:window.windowNumber
                    context:nil characters:key charactersIgnoringModifiers:key isARepeat:NO keyCode:0]];
                return app.forwardedKeyDowns == before;
            };
            [window makeFirstResponder:focusable(child)];
            ddg_cef_set_shortcuts_v1(browser, 1);
            // Chromium rounds CSS dimensions at fractional page zoom.
            bool zoom_ok = ddg_cef_has_focus_v1(browser) && zoom_key(@"+", NSEventModifierFlagShift) &&
                wait_for([&] { return viewport(538, 378, scale * 1.1); });
            ddg_cef_zoom_v1(browser, -1);
            zoom_ok &= wait_for([&] { return viewport(592, 416, scale); });
            ddg_cef_zoom_v1(browser, -1);
            zoom_ok &= wait_for([&] { return viewport(658, 462, scale * 0.9); });
            zoom_ok &= zoom_key(@"0") && wait_for([&] { return viewport(592, 416, scale); });
            ddg_cef_blur(browser);
            zoom_ok &= !zoom_key(@"=");
            const auto enable_id = ++sequence;
            cdp_ok &= send_cdp(browser, @"Page.enable", enable_id, @{}) && wait_for([&] {
                NSDictionary* reply = take_cdp(browser);
                return [reply[@"id"] isEqual:@(enable_id)] && reply[@"result"] != nil;
            });
            ddg_cef_navigate(browser, [start stringByAppendingString:@"#cdp-event"].UTF8String);
            cdp_ok &= wait_for([&] {
                NSDictionary* event = take_cdp(browser);
                return [event[@"method"] isEqual:@"Page.navigatedWithinDocument"];
            });
            bool overflow_ok = send_cdp(other, @"Runtime.evaluate", 1,
                @{@"expression": @"'x'.repeat(8 * 1024 * 1024)", @"returnByValue": @YES}) &&
                wait_for([&] { return ddg_cef_take_cdp_v1(other, nullptr, 0) == -1; }) &&
                !send_cdp(other, @"Page.getFrameTree", 2, @{}) && viewport(592, 416, scale);
            // Close with a CDP command still pending; late replies must never reach another handle.
            cdp_ok &= send_cdp(browser, @"Page.getFrameTree", ++sequence, @{});
            __block BOOL detached = NO, blocked_in_event = NO;
            app.onCloseEvent = ^{
                ddg_cef_close(browser);
                detached = child.superview == nil && other_child.superview == parent && parent.subviews.count == 1;
                blocked_in_event = !ddg_cef_can_shutdown();
            };
            @autoreleasepool {
                [app sendEvent:[NSEvent otherEventWithType:NSEventTypeApplicationDefined location:NSZeroPoint
                    modifierFlags:0 timestamp:0 windowNumber:window.windowNumber context:nil subtype:42 data1:0 data2:0]];
                app.onCloseEvent = nil;
            }
            bool closed_handle = ddg_cef_navigation_state(browser) == 0 &&
                ddg_cef_title(browser, &too_short, 1) == 0 && too_short == 123 && other_unchanged() &&
                ddg_cef_document_revision_v1(browser) == 0 &&
                ddg_cef_take_cdp_v1(browser, nullptr, 0) == -1 && !send_cdp(browser, @"Page.getFrameTree", 1, @{});
            ddg_cef_close(other);
            detached &= other_child.superview == nil && parent.subviews.count == 0;
            fprintf(stderr, "CEF smoke: renderer JS=%d, current address=%d, visible resize preserves focus=%d, "
                "parent focus restored=%d, detached=%d, blocked live=%d, blocked in event=%d, "
                "independent title=%d, history=%d, stop=%d, invalidated handle=%d, browser shortcuts=%d\n",
                loaded, address_ok, resized, blurred, detached, blocked_live, blocked_in_event,
                title_ok, history_ok, stop_ok, closed_handle, shortcuts_ok);
            fprintf(stderr, "CEF smoke: private CDP=%d, exact logical viewport=%d, Chrome zoom=%d, "
                "reply overflow fails closed=%d, same-URL reload revision=%d, backing scale=%.1f\n",
                cdp_ok, viewport_ok, zoom_ok, overflow_ok, document_ok, scale);
            checks_ok = loaded && address_ok && resized && blurred && detached && blocked_live && blocked_in_event &&
                title_ok && history_ok && stop_ok && closed_handle && shortcuts_ok && cdp_ok && viewport_ok && zoom_ok &&
                overflow_ok && document_ok && links_ok;
        }
        bool wrote, shares, isolated, fresh, downloaded, redirected, missing_ok;
        @autoreleasepool {
        options.profile_key = key;
        options.download_folder = folder.fileSystemRepresentation;
        void* writer = open(@"set", options);
        wrote = writer && wait_for([&] { return title_is(writer, @"stored"); });
        void* shared = open(@"read", options);
        shares = shared && wait_for([&] { return title_is(shared, @"stored:stored"); });
        options.profile_key = other_key;
        void* independent = open(@"read", options);
        isolated = independent && wait_for([&] { return title_is(independent, @"empty:empty"); });
        options.profile_key = nullptr;
        void* incognito = open(@"read", options);
        fresh = incognito && wait_for([&] { return title_is(incognito, @"empty:empty"); });
        const auto save = [&](void* view, NSString* filename) {
            ddg_cef_navigate(view, [start stringByAppendingString:@"download"].UTF8String);
            NSString* path = [folder stringByAppendingPathComponent:filename];
            int notice = 0;
            bool received = wait_for([&] {
                notice = ddg_cef_take_download_notice_v1(view);
                return notice || [NSFileManager.defaultManager fileExistsAtPath:path];
            });
            if (!received || notice) fprintf(stderr, "CEF smoke: no successful download for %s (notice %d)\n", filename.UTF8String, notice);
            return received && !notice;
        };
        downloaded = shares && save(shared, @"smoke (1).txt") && save(shared, @"smoke (2).txt") &&
            fresh && save(incognito, @"smoke (3).txt");
        NSString* alias = [work stringByAppendingPathComponent:@"redirect-downloads"];
        options.download_folder = alias.fileSystemRepresentation;
        void* blocked = open(@"read", options);
        ddg_cef_navigate(blocked, [start stringByAppendingString:@"download"].UTF8String);
        redirected = blocked && wait_for([&] { return ddg_cef_take_download_notice_v1(blocked) == 1; });
        NSString* missing = [work stringByAppendingPathComponent:@"missing-downloads"];
        options.download_folder = missing.fileSystemRepresentation;
        options.ask = 1;
        void* offline = open(@"read", options);
        missing_ok = offline && wait_for([&] { return title_is(offline, @"empty:empty"); });
        for (void* view : {writer, shared, independent, incognito, blocked, offline}) ddg_cef_close(view);
        }
        bool ready = wait_for([&] { return ddg_cef_can_shutdown() != 0; });
        if (ready) ddg_cef_shutdown();
        [window orderOut:nil];
        fprintf(stderr, "CEF smoke: same profile=%d, other profile isolated=%d, Incognito isolated=%d, "
                "auto-save=%d, redirected folder denied=%d, missing folder launch=%d, ready=%d\n",
                shares, isolated, fresh, downloaded, redirected, missing_ok, ready);
        return checks_ok && wrote && shares && isolated && fresh && downloaded && redirected && missing_ok && ready ? 0 : 1;
    }
}
