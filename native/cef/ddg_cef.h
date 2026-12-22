#pragma once

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Main thread only. Keep the dylib loaded for the life of the process. */
typedef struct {
    const char* root;             /* Absolute private root; fixed for the process. */
    const char* profile_key;      /* NULL for Incognito, else 64 lowercase hex digits. */
    const char* download_folder;  /* Absolute existing directory; NULL denies downloads. */
    int ask;                      /* Use an AppKit save panel for each download. */
} ddg_cef_options_v1;
/* Initialize only the engine, using the same root as create. 1 ready, 0 unavailable. */
int ddg_cef_prewarm_v1(const char* root);
/* A NULL result with *pending=1 means retry on a later AppKit turn. Otherwise NULL is failure. */
void* ddg_cef_create_v1(void* parent_nsview, const char* url, const ddg_cef_options_v1* options, int* pending);
/* Consume a notice: 0 none, 1 save failed, 2 history failed, 3 interrupted. */
int ddg_cef_take_download_notice_v1(void* handle);
/* Logical points relative to the top-left of the parent's bounds. */
void ddg_cef_bounds(void* handle, double x, double y, double w, double h);
void ddg_cef_hide(void* handle, int hidden);
/* Shield page input while keeping the renderer visible. Only unpressed movement/leave and wheel reach CEF. */
bool ddg_cef_set_inspecting(void* handle, bool active);
/* 2 left click, 4 wheel. Coordinates are top-left local logical points. Kinds 1/3 are retired. */
bool ddg_cef_take_inspect_event(void* handle, uint8_t* kind, float* x, float* y);
/* Handler returns 1 to consume a key from this child. Modifiers: alt=1, ctrl=2, cmd=4, shift=8, fn=16.
 * Mode: 1 enables DDG shortcuts, 2 additionally allows modal Ctrl+W. Hiding disables both. */
typedef int (*ddg_cef_shortcut_handler_v1)(void* context, uint16_t key, int modifiers, int repeat);
void ddg_cef_set_shortcut_handler_v1(void* handle, ddg_cef_shortcut_handler_v1 handler, void* context);
void ddg_cef_set_shortcuts_v1(void* handle, int mode);
/* True only when this visible child owns the AppKit first responder. */
int ddg_cef_has_focus_v1(void* handle);
/* Return focus to the parent view if this child holds it. */
void ddg_cef_blur(void* handle);
void ddg_cef_navigate(void* handle, const char* url);
/* Copy the main frame URL as UTF-16, without a terminator. Returns 0 if unavailable or too long. */
size_t ddg_cef_current_url(void* handle, uint16_t* buffer, size_t capacity);
/* Returns navigation flags for a live handle: bit 0 = back, bit 1 = forward, bit 2 = loading. */
int ddg_cef_navigation_state(void* handle);
/* Copy up to 2048 UTF-16 units of title without a terminator; return 0 if unavailable or too long. */
size_t ddg_cef_title(void* handle, uint16_t* buffer, size_t capacity);
/* 1 = back, 2 = forward, 3 = reload, 4 = stop. */
void ddg_cef_action(void* handle, int op);
/* Private trusted worker only: send one allowlisted page CDP JSON object (<= 1 MiB). 1 accepted, 0 rejected. */
int ddg_cef_send_cdp_v1(void* handle, const uint8_t* message, size_t size);
/* -1 failed/closed, 0 empty, positive message size. Null/insufficient buffer peeks without consuming. */
ptrdiff_t ddg_cef_take_cdp_v1(void* handle, uint8_t* buffer, size_t capacity);
/* Increments on top-level document commits including reload. 0 for a closed handle. */
uint64_t ddg_cef_document_revision_v1(void* handle);
/* Counts distinct main-frame addresses, including same-document changes. Initial blank
 * is not counted; the first non-blank address is 1. 0 if no matching notification yet. */
uint64_t ddg_cef_address_revision_v1(void* handle);
/* Chrome zoom steps: -1 out, 0 reset, 1 in. */
void ddg_cef_zoom_v1(void* handle, int step);
/* Detaches the container and invalidates handle immediately. CEF closes asynchronously. */
void ddg_cef_close(void* handle);
/* 1 when no live or closing children remain and outside sendEvent:/CEF pump. */
int ddg_cef_can_shutdown(void);
/* Final, synchronous shutdown. No-op unless can_shutdown is 1. */
void ddg_cef_shutdown(void);

#ifdef __cplusplus
}
#endif
