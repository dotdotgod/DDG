#import <Cocoa/Cocoa.h>
#import <CoreServices/CoreServices.h>
#import <objc/runtime.h>
#include <copyfile.h>
#include <fcntl.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>
#include "ddg_cef.h"
#include "cef_library.h"
#include "include/capi/cef_client_capi.h"
#include "include/cef_application_mac.h"
#include "include/cef_version.h"
#include <algorithm>
#include <atomic>
#include <climits>
#include <deque>
#include <string_view>
#include <cmath>
#include <memory>
#include <unordered_map>
#include <vector>

static_assert(CEF_VERSION_MAJOR == 156);

@interface DDGDownloadSaveDelegate : NSObject <NSOpenSavePanelDelegate>
@end

@implementation DDGDownloadSaveDelegate
- (BOOL)panel:(id)sender validateURL:(NSURL*)url error:(NSError**)error {
    (void)sender;
    struct stat st{};
    if (url.isFileURL && lstat(url.fileSystemRepresentation, &st) != 0 && errno == ENOENT) return YES;
    if (error) *error = [NSError errorWithDomain:NSCocoaErrorDomain code:NSFileWriteFileExistsError
        userInfo:@{NSLocalizedDescriptionKey: @"Choose a new name. DDG will not replace an existing file."}];
    return NO;
}
@end

struct InspectEvent { uint8_t kind; float x, y; };

@interface DDGInspectShield : NSView {
@public
    std::deque<InspectEvent> events;
}
@property(nonatomic, weak) NSView* renderer;
@property(nonatomic, copy) void (^moveRenderer)(NSPoint, BOOL);
- (void)resetEvents;
@end

@implementation DDGInspectShield {
    NSTrackingArea* tracking_;
    BOOL pressed_;
    BOOL hovering_;
    NSPoint hoverPoint_;
}
- (BOOL)isFlipped { return YES; }
- (BOOL)acceptsFirstMouse:(NSEvent*)event { return YES; }
- (void)updateTrackingAreas {
    if (tracking_) [self removeTrackingArea:tracking_];
    tracking_ = [[NSTrackingArea alloc] initWithRect:NSZeroRect
        options:NSTrackingMouseMoved | NSTrackingMouseEnteredAndExited | NSTrackingActiveInKeyWindow | NSTrackingInVisibleRect
        owner:self userInfo:nil];
    [self addTrackingArea:tracking_];
    [super updateTrackingAreas];
}
- (void)clearHover {
    if (!hovering_) return;
    hovering_ = NO;
    self.moveRenderer(hoverPoint_, YES);
}
- (void)resetEvents {
    pressed_ = NO;
    events.clear();
    [self clearHover];
}
- (void)viewWillMoveToWindow:(NSWindow*)window {
    [NSNotificationCenter.defaultCenter removeObserver:self name:NSWindowDidResignKeyNotification object:self.window];
    [super viewWillMoveToWindow:window];
    if (window) [NSNotificationCenter.defaultCenter addObserver:self selector:@selector(resignKey:)
        name:NSWindowDidResignKeyNotification object:window];
}
- (void)resignKey:(NSNotification*)notification { (void)notification; [self resetEvents]; }
- (NSPoint)localPoint:(NSEvent*)event {
    return [self convertPoint:event.locationInWindow fromView:nil];
}
- (void)enqueue:(uint8_t)kind at:(NSPoint)point {
    if (self.hiddenOrHasHiddenAncestor || !self.window.isKeyWindow) return;
    const InspectEvent event{kind, static_cast<float>(point.x), static_cast<float>(point.y)};
    if (kind != 2 && !events.empty() && events.back().kind == kind) events.back() = event;
    else if (events.size() < 16) events.push_back(event);
    else [self resetEvents];
}
- (void)mouseMoved:(NSEvent*)event {
    if (event.type != NSEventTypeMouseMoved || pressed_ || NSEvent.pressedMouseButtons ||
        self.hiddenOrHasHiddenAncestor || !self.window.isKeyWindow) return;
    const auto at = [self localPoint:event];
    if (!NSMouseInRect(at, self.bounds, YES)) { [self clearHover]; return; }
    hoverPoint_ = at;
    hovering_ = YES;
    self.moveRenderer(at, NO);
}
- (void)mouseExited:(NSEvent*)event { pressed_ = NO; [self clearHover]; }
- (void)mouseDown:(NSEvent*)event { pressed_ = event.clickCount == 1 && self.window.isKeyWindow; }
- (void)mouseDragged:(NSEvent*)event { pressed_ = NO; }
- (void)mouseUp:(NSEvent*)event {
    const auto at = [self localPoint:event];
    if (pressed_ && NSMouseInRect(at, self.bounds, YES)) [self enqueue:2 at:at];
    pressed_ = NO;
}
- (void)rightMouseDown:(NSEvent*)event {}
- (void)rightMouseDragged:(NSEvent*)event {}
- (void)rightMouseUp:(NSEvent*)event {}
- (void)otherMouseDown:(NSEvent*)event {}
- (void)otherMouseDragged:(NSEvent*)event {}
- (void)otherMouseUp:(NSEvent*)event {}
- (NSMenu*)menuForEvent:(NSEvent*)event { return nil; }
- (void)magnifyWithEvent:(NSEvent*)event {}
- (void)swipeWithEvent:(NSEvent*)event {}
- (void)rotateWithEvent:(NSEvent*)event {}
- (void)pressureChangeWithEvent:(NSEvent*)event {}
- (void)scrollWheel:(NSEvent*)event {
    NSView* renderer = self.renderer;
    if (!renderer || self.hiddenOrHasHiddenAncestor || !self.window.isKeyWindow) return;
    const auto point = [renderer.superview convertPoint:event.locationInWindow fromView:nil];
    // Preserve precise deltas, momentum and gesture phases through Chromium's normal widget path.
    if (NSView* target = [renderer hitTest:point]) {
        // Never deliver a queued pre-scroll click against the post-scroll DOM.
        std::erase_if(events, [](const auto& pending) { return pending.kind == 2; });
        pressed_ = NO;
        [target scrollWheel:event];
        [self enqueue:4 at:[self localPoint:event]];
    }
}
@end

namespace {
struct {
#define API(name) decltype(&name) name = nullptr;
    API(cef_initialize)
    API(cef_do_message_loop_work)
    API(cef_shutdown)
    API(cef_browser_host_create_browser_sync)
    API(cef_request_context_create_context)
    API(cef_dictionary_value_create)
    API(cef_string_utf8_to_utf16)
    API(cef_string_utf16_clear)
    API(cef_string_userfree_utf16_free)
#undef API
} cef_api;

struct Utf16 : cef_string_t {
    explicit Utf16(const char* text) : cef_string_t{} {
        if (text) cef_api.cef_string_utf8_to_utf16(text, strlen(text), this);
    }
    ~Utf16() { cef_api.cef_string_utf16_clear(this); }
};

template<class T> struct Release {
    void operator()(T* p) const {
        auto* base = reinterpret_cast<cef_base_ref_counted_t*>(p);
        base->release(base);
    }
};
template<class T> using Ref = std::unique_ptr<T, Release<T>>;

template<class T> T* transfer_ref(T* p) {
    auto* base = reinterpret_cast<cef_base_ref_counted_t*>(p);
    base->add_ref(base);
    return p;
}

// Callbacks are shared by all browsers and remain available until process exit.
template<class T> struct Callback {
    T api{};
    std::atomic<int> refs{1};
    static Callback& from(cef_base_ref_counted_t* p) { return *reinterpret_cast<Callback*>(p); }
    Callback() {
        api.base = {sizeof(T),
            [](auto* p) { ++from(p).refs; },
            [](auto* p) -> int { return --from(p).refs == 0; },
            [](auto* p) -> int { return from(p).refs == 1; },
            [](auto* p) -> int { return from(p).refs > 0; }};
    }
    T* retain() { api.base.add_ref(&api.base); return &api; }
};

struct ProfileContext : Callback<cef_request_context_handler_t> {
    Ref<cef_request_context_t> context;
    bool ready = false;
    ProfileContext() {
        api.on_request_context_initialized = [](auto* self, cef_request_context_t* context) {
            Ref<cef_request_context_t> incoming(context);
            static_cast<ProfileContext&>(from(&self->base)).ready = true;
        };
    }
};
std::unordered_map<std::string, std::unique_ptr<ProfileContext>> profiles;

struct Download {
    NSString* folder;
    NSString* name;
    NSString* stage = nil;
    Ref<cef_before_download_callback_t> pending;
};

struct Browser {
    Ref<cef_browser_t> ref;
    NSView* container;
    NSString* profile_key;
    NSString* download_folder;
    bool ask;
    bool closing = false;
    int shortcut_mode = 0;
    ddg_cef_shortcut_handler_v1 shortcut_handler = nullptr;
    void* shortcut_context = nullptr;
    int notice = 0;
    NSSavePanel* panel = nil;
    uint32_t panel_id = 0;
    std::unordered_map<uint32_t, Download> downloads{};
    Ref<cef_registration_t> cdp_observer{};
    std::deque<std::vector<uint8_t>> cdp_messages{};
    size_t cdp_bytes = 0;
    bool cdp_failed = false;
    DDGInspectShield* shield = nil;
};
struct MainNavigation {
    uint64_t document_revision = 1;
    uint64_t address_revision = 0;
    NSString* address = nil;
    NSString* hovered_link = nil;
    uint64_t popup_revision = 0;

    void invalidate_popup() {
        hovered_link = nil;
        ++popup_revision;
    }
};
// CEF can emit events before the synchronous create call returns a DDG handle.
std::unordered_map<int, MainNavigation> navigation;
constexpr size_t max_cdp_command = 1 << 20;
constexpr size_t max_cdp_replies = 8 << 20;
constexpr size_t max_cdp_messages = 128;
// Monotonic tokens prevent a previously closed handle from aliasing a new browser.
std::unordered_map<uintptr_t, Browser> browsers;
uintptr_t next_token = 0;
bool initialized, attempted, shutting_down, pumping, deferred;
std::atomic<bool> accepting_work;
NSTimer* pump_timer;
NSString* scratch_dir;
NSString* browser_root;
NSString* history_dir;
size_t pending_publications;
BOOL handling_event;
IMP original_send_event;

bool timing_enabled() {
    static const bool enabled = [] {
        const char* value = getenv("DDG_CEF_TIMING");
        return value && strcmp(value, "1") == 0;
    }();
    return enabled;
}

void timing(const char* event) {
    if (timing_enabled()) fprintf(stderr, "ddg-cef timing: %s monotonic_ms=%llu\n",
        event, static_cast<unsigned long long>(clock_gettime_nsec_np(CLOCK_MONOTONIC) / 1000000));
}

struct TimingSpan {
    const char* end;
    ~TimingSpan() { timing(end); }
};

bool in_send_event();
void schedule(double delay);
Browser* find(void* handle);

#include "download_files.h"

void pump() {
    if (!initialized) return;
    if (pumping || in_send_event()) { deferred = true; schedule(1.0 / 30); return; }
    pumping = true;
    @autoreleasepool {
        cef_api.cef_do_message_loop_work();
    }
    pumping = false;
    if (deferred) { deferred = false; schedule(0); }
    else if (!pump_timer) schedule(1.0 / 30);
}

void schedule(double delay) {
    [pump_timer invalidate];
    // CEF can post work without a scheduling callback during AppKit/CEF transitions.
    pump_timer = [NSTimer timerWithTimeInterval:std::min(delay, 1.0 / 30) repeats:NO block:^(NSTimer*) {
        pump_timer = nil;
        pump();
    }];
    [NSRunLoop.mainRunLoop addTimer:pump_timer forMode:NSRunLoopCommonModes];
}

Browser* focused_browser(NSWindow* window) {
    NSResponder* responder = window.firstResponder;
    if (![responder isKindOfClass:NSView.class]) return nullptr;
    for (auto& [token, browser] : browsers) {
        if (!browser.closing && browser.container && !browser.container.hiddenOrHasHiddenAncestor &&
            [(NSView*)responder isDescendantOf:browser.container]) return &browser;
    }
    return nullptr;
}

bool shortcut_in_browser(NSEvent* event) {
    if (event.type != NSEventTypeKeyDown) return false;
    const auto flags = event.modifierFlags;
    if (!(flags & (NSEventModifierFlagCommand | NSEventModifierFlagControl))) return false;
    auto* browser = focused_browser(event.window ?: NSApp.keyWindow);
    if (!browser || !(browser->shortcut_mode & 1) || !browser->shortcut_handler) return false;
    NSString* text = event.charactersIgnoringModifiers.lowercaseString;
    // The physical Tab key can produce Backtab with Shift held.
    const uint16_t key = event.keyCode == 48 ? '\t' : text.length == 1 ? [text characterAtIndex:0] : 0;
    if (!key) return false;
    const int modifiers = ((flags & NSEventModifierFlagOption) ? 1 : 0) |
        ((flags & NSEventModifierFlagControl) ? 2 : 0) | ((flags & NSEventModifierFlagCommand) ? 4 : 0) |
        ((flags & NSEventModifierFlagShift) ? 8 : 0) | ((flags & NSEventModifierFlagFunction) ? 16 : 0);
    if (key == 'w' && modifiers == 2 && !(browser->shortcut_mode & 2)) return false;
    // The host queues the intent without reentering AppKit or CEF.
    return browser->shortcut_handler(browser->shortcut_context, key, modifiers, event.isARepeat) != 0;
}

void zoom(Browser& b, int step) {
    [b.shield resetEvents];
    Ref<cef_browser_host_t> host(b.ref->get_host(b.ref.get()));
    host->zoom(host.get(), step == 0 ? CEF_ZOOM_COMMAND_RESET : step > 0 ? CEF_ZOOM_COMMAND_IN : CEF_ZOOM_COMMAND_OUT);
}

bool zoom_in_browser(NSEvent* event) {
    const auto flags = event.modifierFlags;
    if (event.type != NSEventTypeKeyDown || !(flags & NSEventModifierFlagCommand) ||
        (flags & (NSEventModifierFlagControl | NSEventModifierFlagOption))) return false;
    NSString* text = event.charactersIgnoringModifiers;
    int step;
    if ([text isEqualToString:@"+"] || [text isEqualToString:@"="]) step = 1;
    else if (!(flags & NSEventModifierFlagShift) && [text isEqualToString:@"-"]) step = -1;
    else if (!(flags & NSEventModifierFlagShift) && [text isEqualToString:@"0"]) step = 0;
    else return false;
    auto* b = focused_browser(event.window ?: NSApp.keyWindow);
    if (!b || !(b->shortcut_mode & 1)) return false;
    zoom(*b, step);
    return true;
}

// GPUI has no AppKit Edit menu to dispatch paste to the Chromium responder.
bool paste_in_browser(NSEvent* event) {
    if (event.type != NSEventTypeKeyDown ||
        (event.modifierFlags & (NSEventModifierFlagCommand | NSEventModifierFlagControl |
            NSEventModifierFlagOption | NSEventModifierFlagShift)) != NSEventModifierFlagCommand ||
        ![event.charactersIgnoringModifiers.lowercaseString isEqualToString:@"v"]) return false;
    auto* browser = focused_browser(event.window ?: NSApp.keyWindow);
    if (!browser) return false;
    Ref<cef_frame_t> frame(browser->ref->get_focused_frame(browser->ref.get()));
    if (!frame) return false;
    frame->paste(frame.get());
    return true;
}

void send_event(id self, SEL sel, NSEvent* event) {
    BOOL was_handling = handling_event;
    handling_event = YES;
    @try {
        auto* browser = focused_browser(event.window ?: NSApp.keyWindow);
        const bool shielded_key = browser && browser->shield &&
            (event.type == NSEventTypeKeyDown || event.type == NSEventTypeKeyUp || event.type == NSEventTypeFlagsChanged);
        if (!shielded_key && !shortcut_in_browser(event) && !zoom_in_browser(event) && !paste_in_browser(event))
            reinterpret_cast<void(*)(id, SEL, NSEvent*)>(original_send_event)(self, sel, event);
    }
    @finally {
        handling_event = was_handling;
        if (!was_handling && initialized && deferred) { deferred = false; schedule(0); }
    }
}

bool install_app_protocol() {
    // Preserve the KVO-managed isa: install on the host class, not its notifying subclass.
    Class cls = [NSApp class];
    if ([NSApp conformsToProtocol:@protocol(CefAppProtocol)]) return true;
    if (cls == NSApplication.class) return false;
    SEL send = @selector(sendEvent:);
    SEL get = @selector(isHandlingSendEvent);
    SEL set = @selector(setHandlingSendEvent:);
    Method method = class_getInstanceMethod(cls, send);
    original_send_event = method_getImplementation(method);
    auto getter = protocol_getMethodDescription(@protocol(CrAppProtocol), get, YES, YES);
    auto setter = protocol_getMethodDescription(@protocol(CrAppControlProtocol), set, YES, YES);
    if (class_getInstanceMethod(cls, get) || class_getInstanceMethod(cls, set) ||
        !class_addMethod(cls, get, (IMP)+[](id, SEL) -> BOOL { return handling_event; }, getter.types) ||
        !class_addMethod(cls, set, (IMP)+[](id, SEL, BOOL value) { handling_event = value; }, setter.types) ||
        !class_addProtocol(cls, @protocol(CefAppProtocol))) return false;
    class_replaceMethod(cls, send, (IMP)send_event, method_getTypeEncoding(method));
    return true;
}

bool in_send_event() {
    return [NSApp conformsToProtocol:@protocol(CefAppProtocol)] &&
           [(id<CefAppProtocol>)NSApp isHandlingSendEvent];
}

void on_main_turn(void (^block)(void)) {
    CFRunLoopRef loop = CFRunLoopGetMain();
    CFRunLoopPerformBlock(loop, kCFRunLoopCommonModes, block);
    CFRunLoopWakeUp(loop);
}

void queue_pump(cef_browser_process_handler_t*, int64_t delay_ms) {
    if (!accepting_work.load()) return;
    on_main_turn(^{
        if (initialized) schedule(delay_ms > 0 ? delay_ms / 1000.0 : 0);
    });
}

size_t copy_text(cef_string_userfree_t text, uint16_t* buffer, size_t capacity) {
    if (!text) return 0;
    const size_t length = text->str && text->length <= std::min<size_t>(capacity, 2048) ? text->length : 0;
    if (length) std::copy_n(text->str, length, buffer);
    cef_api.cef_string_userfree_utf16_free(text);
    return length;
}

bool web_url(NSString* text) {
    NSURLComponents* url = text ? [NSURLComponents componentsWithString:text] : nil;
    NSString* scheme = url.scheme.lowercaseString;
    return url.host.length && ([scheme isEqualToString:@"http"] || [scheme isEqualToString:@"https"]);
}

NSString* cef_text(const cef_string_t* value) {
    return value ? [[NSString alloc] initWithBytes:value->str
        length:value->length * sizeof(char16_t) encoding:NSUTF16LittleEndianStringEncoding] : nil;
}

NSString* take_cef_text(cef_string_userfree_t value) {
    NSString* text = cef_text(value);
    if (value) cef_api.cef_string_userfree_utf16_free(value);
    return text;
}

bool credential_free_web_url(NSString* value) {
    if (!web_url(value)) return false;
    NSURLComponents* parts = [NSURLComponents componentsWithString:value];
    return !parts.user && !parts.password;
}

void* handle_for(cef_browser_t* browser) {
    if (!browser) return nullptr;
    for (auto& [token, b] : browsers) {
        if (!b.closing && b.ref->get_identifier(b.ref.get()) == browser->get_identifier(browser))
            return reinterpret_cast<void*>(token);
    }
    return nullptr;
}

MainNavigation* main_navigation(cef_browser_t* browser) {
    auto it = navigation.find(browser->get_identifier(browser));
    return it != navigation.end() ? &it->second : nullptr;
}

Browser* active_popup_source(void* handle) {
    auto* b = find(handle);
    NSWindow* window = b ? b->container.window : nil;
    return window.isVisible && window.isKeyWindow && focused_browser(window) == b ? b : nullptr;
}

NSString* current_main_frame_id(cef_browser_t* browser) {
    Ref<cef_frame_t> frame(browser->get_main_frame(browser));
    return frame && frame->is_valid(frame.get()) ? take_cef_text(frame->get_identifier(frame.get())) : nil;
}

void stop_cdp(Browser& b) {
    b.cdp_messages.clear();
    b.cdp_bytes = 0;
    b.cdp_observer.reset();
}

void fail_cdp(void* handle, Browser& b) {
    b.cdp_failed = true;
    b.cdp_messages.clear();
    b.cdp_bytes = 0;
    // Do not unregister the observer from inside its callback.
    on_main_turn(^{ if (auto* current = find(handle)) stop_cdp(*current); });
}

void stop_downloads(Browser& b) {
    b.downloads.clear();
    NSSavePanel* panel = b.panel;
    b.panel = nil;
    [panel cancel:nil];
}

void continue_download(Download& item) {
    item.stage = [scratch_dir stringByAppendingPathComponent:NSUUID.UUID.UUIDString];
    Utf16 path(item.stage.fileSystemRepresentation);
    auto callback = std::move(item.pending);
    callback->cont(callback.get(), &path, 0);
}

void choose_download(void* handle, uint32_t id, NSURL* chosen) {
    auto* b = find(handle);
    if (!b) return;
    if (b->panel_id != id) return;
    b->panel = nil;
    auto it = b->downloads.find(id);
    if (it == b->downloads.end()) return;
    NSString* folder = chosen.isFileURL ? canonical_directory(chosen.URLByDeletingLastPathComponent.path) : nil;
    if (!folder || !valid_filename(chosen.lastPathComponent)) {
        if (chosen) b->notice = 1;
        b->downloads.erase(it);
        return;
    }
    it->second.folder = folder;
    it->second.name = chosen.lastPathComponent;
    continue_download(it->second);
}

void show_save_panel(void* handle, uint32_t id) {
    auto* b = find(handle);
    if (!b) return;
    auto it = b->downloads.find(id);
    if (it == b->downloads.end()) return;
    NSWindow* window = b->container.window;
    if (!window || b->container.hiddenOrHasHiddenAncestor || window.attachedSheet || b->panel) {
        b->notice = 1;
        b->downloads.erase(it);
        return;
    }
    static DDGDownloadSaveDelegate* delegate = [DDGDownloadSaveDelegate new];
    NSSavePanel* panel = NSSavePanel.savePanel;
    b->panel = panel;
    b->panel_id = id;
    panel.delegate = delegate;
    panel.message = @"Choose a location for this download. Existing files will not be replaced.";
    if (it->second.folder) panel.directoryURL = [NSURL fileURLWithPath:it->second.folder isDirectory:YES];
    panel.nameFieldStringValue = it->second.name;
    __weak NSSavePanel* weak_panel = panel;
    [panel beginSheetModalForWindow:window completionHandler:^(NSModalResponse response) {
        choose_download(handle, id, response == NSModalResponseOK ? weak_panel.URL : nil);
    }];
}

void publish(void* handle, NSString* key, NSString* stage, NSURL* source, NSString* folder, NSString* name, bool auto_name) {
    static dispatch_queue_t queue = dispatch_queue_create("com.dotdotgod.ddg.cef.downloads", DISPATCH_QUEUE_SERIAL);
    NSString* history = history_dir;
    ++pending_publications;
    dispatch_async(queue, ^{
        @autoreleasepool {
            NSString* path = publish_download(stage, source, folder, name, auto_name);
            int notice = !path ? 1 : !record_download(history, key, path) ? 2 : 0;
            [NSFileManager.defaultManager removeItemAtPath:stage error:nil];
            on_main_turn(^{
                --pending_publications;
                if (auto* b = find(handle); b && notice) b->notice = notice;
            });
        }
    });
}

Callback<cef_browser_process_handler_t> process;
Callback<cef_app_t> app;
Callback<cef_client_t> client;
Callback<cef_life_span_handler_t> life;
Callback<cef_request_handler_t> request;
Callback<cef_context_menu_handler_t> menu;
Callback<cef_download_handler_t> download;
Callback<cef_dev_tools_message_observer_t> cdp;
Callback<cef_load_handler_t> load;
Callback<cef_display_handler_t> display;

void callbacks() {
    client.api.get_display_handler = [](auto*) { return display.retain(); };
    static Callback<cef_focus_handler_t> focus;
    client.api.get_focus_handler = [](auto*) { return focus.retain(); };
    focus.api.on_set_focus = [](auto*, cef_browser_t* browser, cef_focus_source_t) -> int {
        Ref<cef_browser_t> incoming(browser);
        auto* b = find(handle_for(browser));
        return b && b->shield;
    };
    display.api.on_address_change = [](auto*, cef_browser_t* browser, cef_frame_t* frame, const cef_string_t* url) {
        Ref<cef_browser_t> incoming(browser);
        Ref<cef_frame_t> loaded(frame);
        if (!frame->is_main(frame)) return;
        auto it = navigation.find(browser->get_identifier(browser));
        if (it == navigation.end()) return;
        auto& main = it->second;
        NSString* address = cef_text(url);
        if (!address.length || [main.address isEqualToString:address] ||
            (!main.address_revision && [address isEqualToString:@"about:blank"])) return;
        main.address = address;
        ++main.address_revision;
        main.invalidate_popup();
        if (auto* b = find(handle_for(browser))) [b->shield resetEvents];
    };
    display.api.on_status_message = [](auto*, cef_browser_t* browser, const cef_string_t* value) {
        Ref<cef_browser_t> incoming(browser);
        if (auto* main = main_navigation(browser)) main->hovered_link = cef_text(value);
    };
    client.api.get_load_handler = [](auto*) { return load.retain(); };
    load.api.on_load_start = [](auto*, cef_browser_t* browser, cef_frame_t* frame, cef_transition_type_t) {
        Ref<cef_browser_t> incoming(browser);
        Ref<cef_frame_t> loaded(frame);
        if (frame->is_main(frame)) {
            timing("main_commit");
            if (auto* main = main_navigation(browser)) {
                ++main->document_revision;
                main->invalidate_popup();
                if (auto* b = find(handle_for(browser))) [b->shield resetEvents];
            }
        }
    };
    if (timing_enabled()) {
        load.api.on_load_end = [](auto*, cef_browser_t* browser, cef_frame_t* frame, int) {
            Ref<cef_browser_t> incoming(browser);
            Ref<cef_frame_t> loaded(frame);
            if (frame->is_main(frame)) timing("main_load_end");
        };
    }
#ifdef DDG_CEF_SMOKE_BUILD
    load.api.on_load_error = [](auto*, cef_browser_t* browser, cef_frame_t* frame, cef_errorcode_t code,
                                       const cef_string_t* error, const cef_string_t* url) {
        Ref<cef_browser_t> b(browser);
        Ref<cef_frame_t> f(frame);
        fprintf(stderr, "CEF smoke load error %d %s: %s\n", code, cef_text(url).UTF8String, cef_text(error).UTF8String);
    };
#endif
    cdp.api.on_dev_tools_message = [](auto*, cef_browser_t* browser, const void* data, size_t size) -> int {
        Ref<cef_browser_t> incoming(browser);
        void* handle = handle_for(browser);
        auto* b = find(handle);
        if (!b || b->cdp_failed) return 1;
        if (!size || size > max_cdp_replies - b->cdp_bytes || b->cdp_messages.size() == max_cdp_messages) {
            fail_cdp(handle, *b);
            return 1;
        }
        auto* bytes = static_cast<const uint8_t*>(data);
        b->cdp_messages.emplace_back(bytes, bytes + size);
        b->cdp_bytes += size;
        return 1;
    };
    cdp.api.on_dev_tools_agent_detached = [](auto*, cef_browser_t* browser) {
        Ref<cef_browser_t> incoming(browser);
        void* handle = handle_for(browser);
        if (auto* b = find(handle); b && !b->cdp_failed) fail_cdp(handle, *b);
    };
    process.api.on_schedule_message_pump_work = queue_pump;
    app.api.get_browser_process_handler = [](auto*) { return process.retain(); };
    app.api.on_before_command_line_processing = [](auto*, const cef_string_t* type, cef_command_line_t* line) {
        if (type && type->length) return;
        for (const char* name : {"disable-background-networking", "disable-component-update",
                                 "disable-sync", "no-proxy-server"
#ifdef DDG_CEF_SMOKE_BUILD
                                 , "use-mock-keychain"
#endif
                                 }) {
            Utf16 flag(name);
            line->append_switch(line, &flag);
        }
    };
    client.api.get_life_span_handler = [](auto*) { return life.retain(); };
    client.api.get_request_handler = [](auto*) { return request.retain(); };
    client.api.get_context_menu_handler = [](auto*) { return menu.retain(); };
    client.api.get_download_handler = [](auto*) { return download.retain(); };
    // CEF transfers a reference for each ref-counted callback argument (except self).
    life.api.on_before_popup = [](cef_life_span_handler_t*, cef_browser_t* browser, cef_frame_t* frame, int,
            const cef_string_t* url, const cef_string_t*, cef_window_open_disposition_t target, int gesture,
            const cef_popup_features_t*, cef_window_info_t*, cef_client_t**, cef_browser_settings_t*,
            cef_dictionary_value_t**, int*) {
        Ref<cef_browser_t> b(browser);
        Ref<cef_frame_t> f(frame);
        if (!gesture || target != CEF_WOD_NEW_FOREGROUND_TAB || !frame || !frame->is_main(frame)) return 1;
        void* handle = handle_for(browser);
        auto* main = main_navigation(browser);
        if (!main || !main->address_revision || !active_popup_source(handle)) return 1;
        NSString* destination = cef_text(url);
        // This callback has no request method. Require Chromium's exact hovered-link URL, not a form action.
        if (![main->hovered_link isEqualToString:destination] || !credential_free_web_url(destination)) return 1;
        NSString* frame_id = take_cef_text(frame->get_identifier(frame));
        if (!frame_id.length || ![frame_id isEqualToString:current_main_frame_id(browser)]) return 1;
        const uint64_t document = main->document_revision, address = main->address_revision;
        main->invalidate_popup();
        const uint64_t popup = main->popup_revision;
        // Cancel the popup before loading in the still-current source tab.
        on_main_turn(^{
            auto* source = active_popup_source(handle);
            if (!source) return;
            auto* current = main_navigation(source->ref.get());
            if (current && current->document_revision == document && current->address_revision == address &&
                current->popup_revision == popup && [frame_id isEqualToString:current_main_frame_id(source->ref.get())])
                ddg_cef_navigate(handle, destination.UTF8String);
        });
        return 1;
    };
    life.api.on_after_created = [](auto*, cef_browser_t* browser) {
        Ref<cef_browser_t> incoming(browser);
        navigation.try_emplace(browser->get_identifier(browser));
    };
    life.api.do_close = [](auto*, cef_browser_t* browser) {
        Ref<cef_browser_t> incoming(browser);
        // Destroy the embedded view hierarchy, not the GPUI window.
        for (auto& [token, entry] : browsers) {
            if (entry.ref->get_identifier(entry.ref.get()) != browser->get_identifier(browser)) continue;
            entry.closing = true;
            stop_cdp(entry);
            stop_downloads(entry);
            @autoreleasepool {
                Ref<cef_browser_host_t> host(browser->get_host(browser));
                NSView* child = (__bridge NSView*)host->get_window_handle(host.get());
                NSView* container = entry.container;
                entry.container = nil;
                [child removeFromSuperview];
                [container removeFromSuperview];
            }
            break;
        }
        return 1;
    };
    life.api.on_before_close = [](auto*, cef_browser_t* browser) {
        Ref<cef_browser_t> incoming(browser);
        navigation.erase(browser->get_identifier(browser));
        for (auto it = browsers.begin(); it != browsers.end(); ++it) {
            auto* saved = it->second.ref.get();
            if (saved->get_identifier(saved) == browser->get_identifier(browser)) {
                it->second.closing = true;
                stop_cdp(it->second);
                stop_downloads(it->second);
                [it->second.container removeFromSuperview];
                browsers.erase(it);
                break;
            }
        }
    };
    request.api.on_before_browse = [](auto*, cef_browser_t* browser, cef_frame_t* frame, cef_request_t* req, int, int) -> int {
        Ref<cef_browser_t> b(browser);
        Ref<cef_frame_t> f(frame);
        Ref<cef_request_t> r(req);
        auto* url = req->get_url(req);
        NSString* text = url ? [[NSString alloc] initWithBytes:url->str
            length:url->length * sizeof(char16_t) encoding:NSUTF16LittleEndianStringEncoding] : nil;
        if (url) cef_api.cef_string_userfree_utf16_free(url);
        if (!web_url(text)) return 1;
        if (frame && frame->is_main(frame)) {
            if (auto* main = main_navigation(browser)) main->invalidate_popup();
        }
        return 0;
    };
    request.api.on_open_urlfrom_tab = [](auto*, cef_browser_t* browser, cef_frame_t* frame, auto*,
                                         cef_window_open_disposition_t target, int) -> int {
        Ref<cef_browser_t> b(browser);
        Ref<cef_frame_t> f(frame);
        return target != CEF_WOD_CURRENT_TAB;
    };
    menu.api.on_before_context_menu = [](auto*, cef_browser_t* browser, cef_frame_t* frame,
                                          cef_context_menu_params_t* params, cef_menu_model_t* model) {
        Ref<cef_browser_t> b(browser);
        Ref<cef_frame_t> f(frame);
        Ref<cef_context_menu_params_t> p(params);
        Ref<cef_menu_model_t> m(model);
        model->clear(model);
    };
    download.api.can_download = [](auto*, cef_browser_t* browser, const cef_string_t* url, auto*) -> int {
        Ref<cef_browser_t> incoming(browser);
        auto* b = find(handle_for(browser));
        return b && b->download_folder && !b->container.hiddenOrHasHiddenAncestor && credential_free_web_url(cef_text(url));
    };
    download.api.on_before_download = [](auto*, cef_browser_t* browser, cef_download_item_t* item,
                                         const cef_string_t* suggested_name, cef_before_download_callback_t* callback) -> int {
        Ref<cef_browser_t> incoming(browser);
        Ref<cef_download_item_t> download_item(item);
        Ref<cef_before_download_callback_t> resume(callback);
        auto* handle = handle_for(browser);
        auto* b = find(handle);
        if (!b || !b->download_folder || b->container.hiddenOrHasHiddenAncestor ||
            !credential_free_web_url(take_cef_text(item->get_original_url(item))) ||
            !credential_free_web_url(take_cef_text(item->get_url(item)))) return 1;
        NSString* name = cef_text(suggested_name);
        if (!valid_filename(name) || (!b->ask && [name hasPrefix:@"."])) { b->notice = 1; return 1; }
        NSString* folder = canonical_directory(b->download_folder);
        // Auto-save must not follow a replacement symlink after launch.
        if (!b->ask && ![folder isEqualToString:b->download_folder]) { b->notice = 1; return 1; }
        const auto id = item->get_id(item);
        auto [it, added] = b->downloads.try_emplace(id, Download{folder, name, nil, std::move(resume)});
        if (!added) return 1;
        if (b->ask) on_main_turn(^{ show_save_panel(handle, id); });
        else continue_download(it->second);
        return 1;
    };
    download.api.on_download_updated = [](auto*, cef_browser_t* browser, cef_download_item_t* item,
                                          cef_download_item_callback_t* callback) {
        Ref<cef_browser_t> incoming(browser);
        Ref<cef_download_item_t> download_item(item);
        Ref<cef_download_item_callback_t> update(callback);
        auto* handle = handle_for(browser);
        auto* b = find(handle);
        if (!b) {
            if (callback && item->is_in_progress(item)) callback->cancel(callback);
            return;
        }
        auto it = b->downloads.find(item->get_id(item));
        if (it == b->downloads.end()) return;
        if (item->is_complete(item)) {
            auto completion = std::move(it->second);
            b->downloads.erase(it);
            NSString* url = take_cef_text(item->get_url(item));
            if (!completion.stage || !credential_free_web_url(url) ||
                ![take_cef_text(item->get_full_path(item)) isEqualToString:completion.stage]) {
                b->notice = 1;
                return;
            }
            publish(handle, b->profile_key, completion.stage, [NSURL URLWithString:url],
                    completion.folder, completion.name, !b->ask);
        } else if (item->is_canceled(item) || item->is_interrupted(item)) {
            bool waiting_for_panel = it->second.pending != nullptr;
            b->downloads.erase(it);
            if (waiting_for_panel && b->panel_id == item->get_id(item)) [b->panel cancel:nil];
            if (item->is_interrupted(item)) b->notice = 3;
        }
    };
}

void cleanup_scratch() {
    if (scratch_dir && ![NSFileManager.defaultManager removeItemAtPath:scratch_dir error:nil])
        fprintf(stderr, "ddg-cef: could not remove temporary files\n");
    scratch_dir = nil;
}

bool initialize(NSString* root) {
    if (attempted) return initialized && !shutting_down && [browser_root isEqualToString:root];
    if (!private_directory(root) || ![canonical_directory(root) isEqualToString:root]) return false;
    NSString* profiles = [root stringByAppendingPathComponent:@"cef"];
    history_dir = [root stringByAppendingPathComponent:@"history"];
    if (!private_directory(profiles) || !private_directory(history_dir)) return false;
    browser_root = root;
    attempted = true;
    timing("cold_init_begin");
    TimingSpan trace{"cold_init_end"};
    Dl_info info{};
    if (!dladdr(reinterpret_cast<void*>(&ddg_cef_create_v1), &info) || !NSApp) return false;
    // Keep the shim resident: the host AppKit class has IMPs in it.
    if (!dlopen(info.dli_fname, RTLD_NOLOAD | RTLD_NOW | RTLD_NODELETE)) return false;
    NSString* location = [NSFileManager.defaultManager stringWithFileSystemRepresentation:info.dli_fname
                                                                                  length:strlen(info.dli_fname)];
    NSString* frameworks = [[location stringByDeletingLastPathComponent] stringByAppendingPathComponent:@"Frameworks"];
    NSString* framework = [frameworks stringByAppendingPathComponent:@(kFramework)];
    NSString* binary = [framework stringByAppendingPathComponent:@(kBinary)];
    void* lib = dlopen(binary.fileSystemRepresentation, RTLD_NOW | RTLD_LOCAL | RTLD_FIRST | RTLD_NODELETE);
    if (!lib) { fprintf(stderr, "ddg-cef: %s\n", dlerror()); return false; }
    if (!check_abi(lib)) return false;
#define LOAD(name) if (!bind(lib, #name, cef_api.name)) return false;
    LOAD(cef_initialize)
    LOAD(cef_do_message_loop_work)
    LOAD(cef_shutdown)
    LOAD(cef_browser_host_create_browser_sync)
    LOAD(cef_request_context_create_context)
    LOAD(cef_dictionary_value_create)
    LOAD(cef_string_utf8_to_utf16)
    LOAD(cef_string_utf16_clear)
    LOAD(cef_string_userfree_utf16_free)
#undef LOAD
    if (!install_app_protocol()) { fprintf(stderr, "ddg-cef: could not install AppKit protocol\n"); return false; }
    NSString* pattern = [NSTemporaryDirectory() stringByAppendingPathComponent:@"ddg-cef.XXXXXX"];
    std::vector<char> scratch(pattern.fileSystemRepresentation,
                              pattern.fileSystemRepresentation + strlen(pattern.fileSystemRepresentation) + 1);
    if (!mkdtemp(scratch.data())) { perror("ddg-cef: mkdtemp"); return false; }
    scratch_dir = [NSFileManager.defaultManager stringWithFileSystemRepresentation:scratch.data() length:strlen(scratch.data())];

    NSString* executable = NSBundle.mainBundle.executablePath;
    NSString* name = [executable.lastPathComponent stringByAppendingString:@" Helper"];
    if (![NSFileManager.defaultManager fileExistsAtPath:[frameworks stringByAppendingPathComponent:
            [name stringByAppendingString:@".app"]]]) name = @"DDG Helper";
    NSString* helper = [frameworks stringByAppendingPathComponent:
        [NSString stringWithFormat:@"%@.app/Contents/MacOS/%@", name, name]];
    if (![NSFileManager.defaultManager isExecutableFileAtPath:helper]) {
        fprintf(stderr, "ddg-cef: missing helper at %s\n", helper.fileSystemRepresentation);
        cleanup_scratch(); return false;
    }
    Utf16 helper_path(helper.fileSystemRepresentation), framework_path(framework.fileSystemRepresentation),
              cache_path(profiles.fileSystemRepresentation);
    cef_settings_t settings{};
    settings.size = sizeof(settings);
    settings.external_message_pump = 1;
    settings.command_line_args_disabled = 1;
    // A bare Cargo binary has no app bundle for Chromium's renderer bootstrap.
    NSString* helper_bundle = [frameworks stringByAppendingPathComponent:[name stringByAppendingString:@".app"]];
    Utf16 bundle_path(helper_bundle.fileSystemRepresentation);
    if (![NSBundle.mainBundle.bundlePath hasSuffix:@".app"]) settings.main_bundle_path = bundle_path;
    settings.framework_dir_path = framework_path;
    settings.browser_subprocess_path = helper_path;
    settings.root_cache_path = cache_path;
#ifdef DDG_CEF_SMOKE_BUILD
    Utf16 log_path([browser_root stringByAppendingPathComponent:@"cef.log"].fileSystemRepresentation);
    settings.log_file = log_path;
    settings.log_severity = LOGSEVERITY_INFO;
#else
    settings.log_severity = LOGSEVERITY_DISABLE;
#endif
    // Do not inherit the GPUI process's switches (including debugging/sandbox switches).
    char* argv[] = {const_cast<char*>(executable.fileSystemRepresentation), nullptr};
    cef_main_args_t args{1, argv};
    callbacks();
    accepting_work = true;
    initialized = cef_api.cef_initialize(&args, &settings, app.retain(), nullptr) != 0;
    if (initialized) schedule(0);
    else {
        accepting_work = false;
        cleanup_scratch();
        fprintf(stderr, "ddg-cef: initialization failed\n");
    }
    return initialized;
}

Browser* find(void* handle) {
    if (!NSThread.isMainThread) return nullptr;
    auto it = browsers.find(reinterpret_cast<uintptr_t>(handle));
    return it != browsers.end() && !it->second.closing ? &it->second : nullptr;
}

void blur(NSView* container, cef_browser_host_t* host) {
    NSView* parent = container.superview;
    NSWindow* window = parent.window;
    NSResponder* responder = window.firstResponder;
    if ([responder isKindOfClass:NSView.class] && [(NSView*)responder isDescendantOf:container]) {
        host->set_focus(host, 0);
        [window makeFirstResponder:parent];
    }
}

void close(Browser& browser) {
    browser.closing = true;
    stop_cdp(browser);
    stop_downloads(browser);
    @autoreleasepool {
        NSView* container = browser.container;
        auto* b = browser.ref.get();
        Ref<cef_browser_host_t> host(b->get_host(b));
        blur(container, host.get());
        container.hidden = YES;
        [browser.shield resetEvents];
        [browser.shield removeFromSuperview];
        browser.shield = nil;
        // Keep the detached container alive until CEF tears down its child view.
        [container removeFromSuperview];
        host->close_browser(host.get(), 1);
    }
}
}  // namespace

extern "C" int ddg_cef_prewarm_v1(const char* root) {
    return NSThread.isMainThread && NSApp && root && initialize(@(root));
}

extern "C" void* ddg_cef_create_v1(void* parent_nsview, const char* url, const ddg_cef_options_v1* options, int* pending) {
    if (pending) *pending = 0;
    if (!NSThread.isMainThread || !parent_nsview || !url || !web_url(@(url)) || !options || !options->root) return nullptr;
    NSView* parent = (__bridge NSView*)parent_nsview;
    NSString* root = @(options->root);
    NSString* key = nil;
    if (options->profile_key) {
        std::string_view value(options->profile_key);
        if (value.size() != 64 || value.find_first_not_of("0123456789abcdef") != value.npos) return nullptr;
        key = @(options->profile_key);
    }
    NSString* folder = options->download_folder ? @(options->download_folder) : nil;
    if ((options->download_folder && !folder.isAbsolutePath) || !parent.window || !initialize(root)) return nullptr;
    NSString* profile = key ? [[root stringByAppendingPathComponent:@"cef"] stringByAppendingPathComponent:key] : nil;
    if (profile && !private_directory(profile)) return nullptr;
    cef_request_context_settings_t context_settings{};
    context_settings.size = sizeof(context_settings);
    Ref<cef_request_context_t> context;
    if (profile) {
        auto& entry = profiles[options->profile_key];
        if (!entry) {
            entry = std::make_unique<ProfileContext>();
            Utf16 path(profile.fileSystemRepresentation);
            context_settings.cache_path = path;
            context_settings.persist_session_cookies = 1;
            entry->context.reset(cef_api.cef_request_context_create_context(&context_settings, entry->retain()));
        }
        if (!entry->context) return nullptr;
        if (!entry->ready) {
            if (pending) *pending = 1;
            return nullptr;
        }
        auto* ctx = entry->context.get();
        if (ctx->is_global(ctx) || ![take_cef_text(ctx->get_cache_path(ctx)) isEqualToString:profile]) return nullptr;
        context.reset(transfer_ref(ctx));
    } else {
        context.reset(cef_api.cef_request_context_create_context(&context_settings, nullptr));
    }
    if (!context) return nullptr;
    NSView* container = [[NSView alloc] initWithFrame:NSZeroRect];
    container.clipsToBounds = YES;
    container.hidden = YES;
    [parent addSubview:container positioned:NSWindowAbove relativeTo:nil];
    cef_window_info_t window{};
    window.size = sizeof(window);
    window.bounds = {0, 0, 1, 1};
    window.parent_view = (__bridge void*)container;
    window.runtime_style = CEF_RUNTIME_STYLE_ALLOY;
    cef_browser_settings_t settings{};
    settings.size = sizeof(settings);
    Utf16 target(url);
    timing("create_sync_begin");
    Ref<cef_browser_t> browser(cef_api.cef_browser_host_create_browser_sync(
        &window, client.retain(), &target, &settings, nullptr, transfer_ref(context.get())));
    timing("create_sync_end");
    if (!browser) { [container removeFromSuperview]; return nullptr; }
    Ref<cef_browser_host_t> host(browser->get_host(browser.get()));
    Ref<cef_request_context_t> actual(host->get_request_context(host.get()));
    NSString* actual_path = take_cef_text(actual->get_cache_path(actual.get()));
    const uintptr_t token = ++next_token;
    void* handle = reinterpret_cast<void*>(token);
    browsers.emplace(token, Browser{std::move(browser), container, key, folder, options->ask != 0});
    if (actual->is_global(actual.get()) || (profile ? ![actual_path isEqualToString:profile] : actual_path.length != 0)) {
#ifdef DDG_CEF_SMOKE_BUILD
        fprintf(stderr, "ddg-cef: invalid profile context (%d, %s != %s)\n", actual->is_global(actual.get()), actual_path.UTF8String, profile.UTF8String);
#endif
        ddg_cef_close(handle);
        return nullptr;
    }
    container.hidden = NO;
    return handle;
}

extern "C" int ddg_cef_take_download_notice_v1(void* handle) {
    auto* b = find(handle);
    if (!b) return 0;
    const int result = b->notice;
    b->notice = 0;
    return result;
}

extern "C" void ddg_cef_bounds(void* handle, double x, double y, double w, double h) {
    auto* b = find(handle);
    if (!b || !std::isfinite(x) || !std::isfinite(y) || !std::isfinite(w) || !std::isfinite(h) || w < 0 || h < 0) return;
    NSView* parent = b->container.superview;
    NSRect bounds = parent.bounds;
    const double bottom = parent.isFlipped ? NSMinY(bounds) + y : NSMaxY(bounds) - y - h;
    const auto frame = NSMakeRect(NSMinX(bounds) + x, bottom, w, h);
    if (!NSEqualRects(b->container.frame, frame)) [b->shield resetEvents];
    [b->container setFrame:frame];
    Ref<cef_browser_host_t> host(b->ref->get_host(b->ref.get()));
    NSView* view = (__bridge NSView*)host->get_window_handle(host.get());
    [view setFrame:b->container.bounds];
    [b->shield setFrame:b->container.bounds];
}

extern "C" void ddg_cef_hide(void* handle, int hidden) {
    auto* b = find(handle);
    if (!b) return;
    if (hidden) {
        b->shortcut_mode = 0;
        ddg_cef_blur(handle);
        [b->shield resetEvents];
    }
    b->container.hidden = hidden != 0;
}

extern "C" bool ddg_cef_set_inspecting(void* handle, bool active) {
    auto* b = find(handle);
    if (!b) return false;
    if (!active) {
        [b->shield resetEvents];
        [b->shield removeFromSuperview];
        b->shield = nil;
        return true;
    }
    if (b->shield) return true;
    NSView* container = b->container;
    if (!container.window || container.hiddenOrHasHiddenAncestor) return false;
    Ref<cef_browser_host_t> host(b->ref->get_host(b->ref.get()));
    NSView* renderer = (__bridge NSView*)host->get_window_handle(host.get());
    if (!renderer || renderer.superview != container || NSIsEmptyRect(container.bounds)) return false;
    b->shield = [[DDGInspectShield alloc] initWithFrame:container.bounds];
    b->shield.renderer = renderer;
    b->shield.moveRenderer = ^(NSPoint point, BOOL leave) {
        auto* current = find(handle);
        if (!current) return;
        Ref<cef_browser_host_t> widget(current->ref->get_host(current->ref.get()));
        // View-relative DIPs, with no buttons or modifiers. Never forward a press or drag.
        const cef_mouse_event_t movement{static_cast<int>(point.x), static_cast<int>(point.y), 0};
        widget->send_mouse_move_event(widget.get(), &movement, leave);
    };
    [container addSubview:b->shield positioned:NSWindowAbove relativeTo:nil];
    ddg_cef_blur(handle);
    return true;
}

extern "C" bool ddg_cef_take_inspect_event(void* handle, uint8_t* kind, float* x, float* y) {
    auto* b = find(handle);
    if (!b || !b->shield || !kind || !x || !y) return false;
    if (b->shield.hiddenOrHasHiddenAncestor || !b->shield.window.isKeyWindow) {
        [b->shield resetEvents];
        return false;
    }
    auto& events = b->shield->events;
    if (events.empty()) return false;
    const auto event = events.front();
    events.pop_front();
    *kind = event.kind;
    *x = event.x;
    *y = event.y;
    return true;
}

extern "C" void ddg_cef_set_shortcut_handler_v1(void* handle, ddg_cef_shortcut_handler_v1 handler, void* context) {
    if (auto* b = find(handle)) {
        b->shortcut_handler = handler;
        b->shortcut_context = context;
    }
}

extern "C" void ddg_cef_set_shortcuts_v1(void* handle, int mode) {
    if (auto* b = find(handle)) b->shortcut_mode = mode;
}

extern "C" int ddg_cef_has_focus_v1(void* handle) {
    auto* b = find(handle);
    return b && b->container.window && focused_browser(b->container.window) == b;
}

extern "C" void ddg_cef_blur(void* handle) {
    auto* b = find(handle);
    if (!b) return;
    if (auto* main = main_navigation(b->ref.get())) main->invalidate_popup();
    Ref<cef_browser_host_t> host(b->ref->get_host(b->ref.get()));
    blur(b->container, host.get());
}

extern "C" void ddg_cef_navigate(void* handle, const char* url) {
    auto* b = find(handle);
    if (!b || !url || !web_url(@(url))) return;
    if (auto* main = main_navigation(b->ref.get())) main->invalidate_popup();
    Ref<cef_frame_t> frame(b->ref->get_main_frame(b->ref.get()));
    Utf16 target(url);
    if (frame) frame->load_url(frame.get(), &target);
}

extern "C" size_t ddg_cef_current_url(void* handle, uint16_t* buffer, size_t capacity) {
    auto* b = find(handle);
    if (!b || !buffer || !capacity) return 0;
    Ref<cef_frame_t> frame(b->ref->get_main_frame(b->ref.get()));
    if (!frame) return 0;
    return copy_text(frame->get_url(frame.get()), buffer, capacity);
}

extern "C" int ddg_cef_navigation_state(void* handle) {
    auto* b = find(handle);
    if (!b) return 0;
    auto* browser = b->ref.get();
    return (browser->can_go_back(browser) ? 1 : 0) |
           (browser->can_go_forward(browser) ? 2 : 0) |
           (browser->is_loading(browser) ? 4 : 0);
}

extern "C" size_t ddg_cef_title(void* handle, uint16_t* buffer, size_t capacity) {
    auto* b = find(handle);
    if (!b || !buffer || !capacity) return 0;
    Ref<cef_browser_host_t> host(b->ref->get_host(b->ref.get()));
    if (!host) return 0;
    Ref<cef_navigation_entry_t> entry(host->get_visible_navigation_entry(host.get()));
    return entry ? copy_text(entry->get_title(entry.get()), buffer, capacity) : 0;
}

extern "C" void ddg_cef_action(void* handle, int op) {
    auto* b = find(handle);
    if (!b) return;
    auto* browser = b->ref.get();
    if (auto* main = main_navigation(browser)) main->invalidate_popup();
    switch (op) {
        case 1: browser->go_back(browser); break;
        case 2: browser->go_forward(browser); break;
        case 3: browser->reload(browser); break;
        case 4: browser->stop_load(browser); break;
    }
}


extern "C" int ddg_cef_send_cdp_v1(void* handle, const uint8_t* message, size_t size) {
    auto* b = find(handle);
    if (!b || b->cdp_failed || !message || !size || size > max_cdp_command) return 0;
    @autoreleasepool {
        id value = [NSJSONSerialization JSONObjectWithData:[NSData dataWithBytes:message length:size] options:0 error:nil];
        if (![value isKindOfClass:NSDictionary.class]) return 0;
        NSDictionary* command = value;
        NSNumber* id_value = command[@"id"];
        NSString* method = command[@"method"];
        NSDictionary* params = command[@"params"];
        if (command.count != (params ? 3u : 2u) || ![id_value isKindOfClass:NSNumber.class] ||
            CFGetTypeID((__bridge CFTypeRef)id_value) == CFBooleanGetTypeID() ||
            id_value.doubleValue < 1 || id_value.doubleValue > INT_MAX ||
            id_value.doubleValue != id_value.intValue || ![method isKindOfClass:NSString.class] ||
            (params && ![params isKindOfClass:NSDictionary.class])) return 0;
        // Only the worker's page operations; never a global target/session/viewport command.
        static NSSet<NSString*>* allowed = [NSSet setWithArray:@[
            @"Page.enable", @"Page.disable", @"Page.getFrameTree", @"Page.createIsolatedWorld",
            @"Page.addScriptToEvaluateOnNewDocument", @"Page.removeScriptToEvaluateOnNewDocument",
            @"Page.getLayoutMetrics", @"Page.captureScreenshot", @"Runtime.evaluate",
            @"Runtime.enable", @"Runtime.disable", @"Network.enable", @"Network.disable",
            @"Input.dispatchMouseEvent", @"Input.dispatchKeyEvent", @"Input.insertText",
        ]];
        if (![allowed containsObject:method] || (b->shield && [method hasPrefix:@"Input."])) return 0;
        // Reserialize the checked dictionary so the wire parser sees exactly what was validated.
        NSMutableDictionary* checked = [@{@"id": @(id_value.intValue), @"method": method} mutableCopy];
        if (params) checked[@"params"] = params;
        NSData* wire = [NSJSONSerialization dataWithJSONObject:checked options:NSJSONWritingWithoutEscapingSlashes error:nil];
        if (!wire.length || wire.length > max_cdp_command) return 0;
        Ref<cef_browser_host_t> host(b->ref->get_host(b->ref.get()));
        if (!b->cdp_observer) {
            b->cdp_observer.reset(host->add_dev_tools_message_observer(host.get(), cdp.retain()));
            if (!b->cdp_observer) return 0;
        }
        return host->send_dev_tools_message(host.get(), wire.bytes, wire.length);
    }
}

extern "C" ptrdiff_t ddg_cef_take_cdp_v1(void* handle, uint8_t* buffer, size_t capacity) {
    auto* b = find(handle);
    if (!b || b->cdp_failed) return -1;
    if (b->cdp_messages.empty()) return 0;
    const auto& front = b->cdp_messages.front();
    const auto size = front.size();
    if (buffer && capacity >= size) {
        std::copy(front.begin(), front.end(), buffer);
        b->cdp_bytes -= size;
        b->cdp_messages.pop_front();
    }
    return static_cast<ptrdiff_t>(size);
}

extern "C" uint64_t ddg_cef_document_revision_v1(void* handle) {
    auto* b = find(handle);
    if (!b) return 0;
    auto it = navigation.find(b->ref->get_identifier(b->ref.get()));
    return it != navigation.end() ? it->second.document_revision : 0;
}

extern "C" uint64_t ddg_cef_address_revision_v1(void* handle) {
    auto* b = find(handle);
    if (!b) return 0;
    auto it = navigation.find(b->ref->get_identifier(b->ref.get()));
    if (it == navigation.end() || !it->second.address_revision) return 0;
    Ref<cef_frame_t> frame(b->ref->get_main_frame(b->ref.get()));
    return frame && [it->second.address isEqualToString:take_cef_text(frame->get_url(frame.get()))]
        ? it->second.address_revision : 0;
}

extern "C" void ddg_cef_zoom_v1(void* handle, int step) {
    if (auto* b = find(handle); b && step >= -1 && step <= 1) zoom(*b, step);
}

extern "C" void ddg_cef_close(void* handle) {
    if (auto* b = find(handle)) close(*b);
}

extern "C" int ddg_cef_can_shutdown(void) {
    return NSThread.isMainThread && browsers.empty() && pending_publications == 0 && !in_send_event() && !pumping;
}

extern "C" void ddg_cef_shutdown(void) {
    if (!ddg_cef_can_shutdown() || !initialized || shutting_down) return;
    shutting_down = true;
    accepting_work = false;
    [pump_timer invalidate];
    pump_timer = nil;
    initialized = false;
    for (auto& [key, entry] : profiles) entry->context.reset();
    cef_api.cef_shutdown();
    profiles.clear();
    cleanup_scratch();
}
