#import <AppKit/AppKit.h>
#import <Carbon/Carbon.h>
#import <objc/runtime.h>
#include <stdint.h>

@interface DdgInputContext : NSTextInputContext
@end

@implementation DdgInputContext
- (void)activate {
    @try {
        [super activate];
        if (!NSThread.isMainThread) return;
        if (NSTextInputContext.currentInputContext != self) return;

        TSMDocumentID doc = TSMGetActiveDocument();
        if (!doc) return;

        // These views compose marked text without providing a document for replacement.
        UInt32 size = 0;
        if (TSMGetDocumentProperty(doc, kTSMDocumentSupportDocumentAccessPropertyTag, 0, &size, NULL) == noErr) {
            (void)TSMRemoveDocumentProperty(doc, kTSMDocumentSupportDocumentAccessPropertyTag);
        }
    } @catch (NSException *exception) {
        (void)exception;
    }
}
@end

static char kDdgInputContextKey;

static id ddg_gpui_view_input_context(id self, SEL _cmd) {
    (void)_cmd;
    DdgInputContext *ctx = objc_getAssociatedObject(self, &kDdgInputContextKey);
    if (!ctx) {
        if (![self conformsToProtocol:@protocol(NSTextInputClient)]) return nil;
        ctx = [[DdgInputContext alloc] initWithClient:self];
        objc_setAssociatedObject(self, &kDdgInputContextKey, ctx, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
    }
    return ctx;
}

uint8_t ddg_ime_install(void) {
    static BOOL installed;
    @try {
        if (!NSThread.isMainThread) return 1;
        if (installed) return 0;

        Class view = objc_lookUpClass("GPUIView");
        if (!view || !class_conformsToProtocol(view, @protocol(NSTextInputClient))) return 2;
        if (!class_addMethod(view, @selector(inputContext), (IMP)ddg_gpui_view_input_context, "@@:")) return 3;

        installed = YES;
        return 0;
    } @catch (NSException *exception) {
        (void)exception;
        return 4;
    }
}
