#import <ApplicationServices/ApplicationServices.h>
#import <Carbon/Carbon.h>
#import <Cocoa/Cocoa.h>
#import <QuartzCore/QuartzCore.h>
#import <UniformTypeIdentifiers/UniformTypeIdentifiers.h>
#include <math.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

typedef void (*MacHotkeyCallback)(uint32_t hotkey_id, void *user_data);
typedef void (*MacShellCallback)(uint32_t cmd_id, void *user_data);
typedef void (*MacDiffExpandCallback)(void);

static const OSType kHotkeySignature = 0x4C47524D; // 'LGRM'
static const uint32_t kDiffEscHotkeyId = 9001;

static atomic_bool g_shutting_down = false;

static _Atomic(MacHotkeyCallback) g_hotkey_cb = NULL;
static _Atomic(void *) g_hotkey_user_data = NULL;
static _Atomic(MacDiffExpandCallback) g_diff_expand_cb = NULL;
static EventHandlerRef g_hotkey_handler_ref = NULL;
static EventHotKeyRef g_hotkey_refs[5] = {NULL, NULL, NULL, NULL, NULL};
static EventHotKeyRef g_diff_esc_hotkey_ref = NULL;

void macos_diff_popup_dismiss(void);
static void dismiss_diff_popup_on_main(void);
static void destroy_diff_popup_on_main(void);
static void rebuild_diff_popup_content_on_main(bool preserve_origin);
static void step_diff_popup_page_on_main(int delta);

@interface LlmGrammarlyTrayTarget : NSObject
- (void)onShow:(id)sender;
- (void)onToggle:(id)sender;
- (void)onTurnOff:(id)sender;
- (void)onToggleWrongWords:(id)sender;
- (void)onOpenSettings:(id)sender;
- (void)onQuit:(id)sender;
@end

static _Atomic(MacShellCallback) g_shell_cb = NULL;
static _Atomic(void *) g_shell_user_data = NULL;
static LlmGrammarlyTrayTarget *g_tray_target = nil;
static NSStatusItem *g_status_item = nil;
static NSMenuItem *g_status_menu_item = nil;
static NSMenuItem *g_toggle_menu_item = nil;
static NSMenuItem *g_turn_off_menu_item = nil;
static NSMenuItem *g_wrong_words_menu_item = nil;
static NSImage *g_icon_off = nil;
static NSImage *g_icon_on = nil;
static __weak NSWindow *g_window = nil;

@implementation LlmGrammarlyTrayTarget
- (void)dispatchCommand:(uint32_t)cmd_id {
    MacShellCallback cb = atomic_load(&g_shell_cb);
    void *ud = atomic_load(&g_shell_user_data);
    if (cb != NULL) {
        cb(cmd_id, ud);
    }
}

- (void)onToggle:(id)sender {
    (void)sender;
    [self dispatchCommand:0];
}

- (void)onShow:(id)sender {
    (void)sender;
    [self dispatchCommand:1];
}

- (void)onQuit:(id)sender {
    (void)sender;
    [self dispatchCommand:2];
}

- (void)onTurnOff:(id)sender {
    (void)sender;
    [self dispatchCommand:3];
}

- (void)onToggleWrongWords:(id)sender {
    (void)sender;
    [self dispatchCommand:5];
}

- (void)onOpenSettings:(id)sender {
    (void)sender;
    [self dispatchCommand:6];
}
@end

static void run_on_main_async(dispatch_block_t block) {
    if (!block) {
        return;
    }
    if ([NSThread isMainThread]) {
        @autoreleasepool {
            block();
        }
    } else {
        dispatch_async(dispatch_get_main_queue(), ^{
            @autoreleasepool {
                block();
            }
        });
    }
}

// Only safe from detached worker threads that are never joined during shutdown.
static void run_on_main_sync(dispatch_block_t block) {
    if (!block) {
        return;
    }
    if ([NSThread isMainThread]) {
        @autoreleasepool {
            block();
        }
    } else {
        dispatch_sync(dispatch_get_main_queue(), ^{
            @autoreleasepool {
                block();
            }
        });
    }
}

@interface LlmMainCallGate : NSObject {
@public
    atomic_bool claimed;
    atomic_int handoff; // 0 = pending, 1 = produced, 2 = caller timed out
}
@end

@implementation LlmMainCallGate
- (instancetype)init {
    self = [super init];
    if (self) {
        atomic_init(&self->claimed, false);
        atomic_init(&self->handoff, 0);
    }
    return self;
}
@end

static bool run_on_main_with_timeout(int timeout_ms, dispatch_block_t block) {
    if (!block) {
        return false;
    }
    if ([NSThread isMainThread]) {
        @autoreleasepool {
            block();
        }
        return true;
    }
    if (atomic_load(&g_shutting_down)) {
        return false;
    }

    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    LlmMainCallGate *gate = [[LlmMainCallGate alloc] init];
    dispatch_async(dispatch_get_main_queue(), ^{
        if (!atomic_exchange(&gate->claimed, true)) {
            @autoreleasepool {
                if (!atomic_load(&g_shutting_down)) {
                    block();
                }
            }
        }
        dispatch_semaphore_signal(sem);
    });

    int elapsed_ms = 0;
    const int step_ms = 25;
    while (elapsed_ms < timeout_ms) {
        if (atomic_load(&g_shutting_down)) {
            atomic_store(&gate->claimed, true);
            return false;
        }
        dispatch_time_t wait_until =
            dispatch_time(DISPATCH_TIME_NOW, (int64_t)step_ms * NSEC_PER_MSEC);
        if (dispatch_semaphore_wait(sem, wait_until) == 0) {
            return true;
        }
        elapsed_ms += step_ms;
    }

    if (!atomic_exchange(&gate->claimed, true)) {
        return false;
    }
    // Block had already claimed execution right as timeout elapsed; wait briefly for completion.
    return dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 150 * NSEC_PER_MSEC)) == 0;
}

static NSWindow *resolve_window(void *ns_view_ptr) {
    if (ns_view_ptr != NULL) {
        NSView *view = (__bridge NSView *)ns_view_ptr;
        if (view.window != nil) {
            g_window = view.window;
            return view.window;
        }
    }
    NSWindow *win = g_window;
    if (win != nil) {
        return win;
    }
    win = [NSApp mainWindow];
    if (win != nil) {
        g_window = win;
    }
    return win;
}

static OSStatus carbon_hotkey_handler(
    EventHandlerCallRef next_handler,
    EventRef event,
    void *user_data
) {
    (void)next_handler;
    (void)user_data;

    EventHotKeyID hk_id = {0, 0};
    OSStatus err = GetEventParameter(
        event,
        kEventParamDirectObject,
        typeEventHotKeyID,
        NULL,
        sizeof(hk_id),
        NULL,
        &hk_id
    );
    if (err == noErr && hk_id.signature == kHotkeySignature) {
        if ((uint32_t)hk_id.id == kDiffEscHotkeyId) {
            macos_diff_popup_dismiss();
            return noErr;
        }
        MacHotkeyCallback cb = atomic_load(&g_hotkey_cb);
        void *ud = atomic_load(&g_hotkey_user_data);
        if (cb != NULL) {
            cb((uint32_t)hk_id.id, ud);
        }
    }
    return noErr;
}

static NSImage *image_from_rgba(const uint8_t *rgba, uint32_t size, CGFloat pt_size) {
    if (rgba == NULL || size == 0 || size > 4096) {
        return nil;
    }
    NSInteger dim = (NSInteger)size;
    NSBitmapImageRep *rep = [[NSBitmapImageRep alloc]
        initWithBitmapDataPlanes:NULL
                      pixelsWide:dim
                      pixelsHigh:dim
                   bitsPerSample:8
                 samplesPerPixel:4
                        hasAlpha:YES
                        isPlanar:NO
                  colorSpaceName:NSCalibratedRGBColorSpace
                    bitmapFormat:0
                     bytesPerRow:dim * 4
                    bitsPerPixel:32];
    if (rep == nil) {
        return nil;
    }

    uint8_t *dst = [rep bitmapData];
    if (dst == NULL) {
        return nil;
    }
    size_t total_px = (size_t)size * (size_t)size;
    for (size_t i = 0; i < total_px; i++) {
        size_t off = i * 4;
        uint16_t r = rgba[off + 0];
        uint16_t g = rgba[off + 1];
        uint16_t b = rgba[off + 2];
        uint16_t a = rgba[off + 3];
        // NSBitmapImageRep with bitmapFormat 0 expects premultiplied RGBA.
        dst[off + 0] = (uint8_t)((r * a + 127) / 255);
        dst[off + 1] = (uint8_t)((g * a + 127) / 255);
        dst[off + 2] = (uint8_t)((b * a + 127) / 255);
        dst[off + 3] = (uint8_t)a;
    }

    NSImage *img = [[NSImage alloc] initWithSize:NSMakeSize(pt_size, pt_size)];
    [img addRepresentation:rep];
    [img setTemplate:NO];
    return img;
}

static NSURL *url_from_cstr(const char *path_utf8) {
    if (path_utf8 == NULL || path_utf8[0] == '\0') {
        return nil;
    }
    NSString *path = [NSString stringWithUTF8String:path_utf8];
    if (path == nil || path.length == 0) {
        return nil;
    }
    return [NSURL fileURLWithPath:path isDirectory:YES];
}

void macos_begin_shutdown(void) {
    macos_diff_popup_dismiss();
    atomic_store(&g_shutting_down, true);
}

bool macos_hotkey_init(MacHotkeyCallback cb, void *user_data) {
    __block bool ok = false;
    bool completed = run_on_main_with_timeout(2000, ^{
        atomic_store(&g_hotkey_cb, cb);
        atomic_store(&g_hotkey_user_data, user_data);
        if (g_hotkey_handler_ref != NULL) {
            ok = true;
            return;
        }
        EventTypeSpec spec = {kEventClassKeyboard, kEventHotKeyPressed};
        OSStatus status = InstallApplicationEventHandler(
            &carbon_hotkey_handler,
            1,
            &spec,
            NULL,
            &g_hotkey_handler_ref
        );
        ok = (status == noErr);
    });
    return completed && ok;
}

int32_t macos_hotkey_register(uint32_t id, uint32_t keycode, uint32_t carbon_mods) {
    if (id < 1 || id > 4) {
        return -50; // paramErr
    }
    __block OSStatus status = -1;
    bool completed = run_on_main_with_timeout(2000, ^{
        if (g_hotkey_refs[id] != NULL) {
            UnregisterEventHotKey(g_hotkey_refs[id]);
            g_hotkey_refs[id] = NULL;
        }
        EventHotKeyID hk_id = {kHotkeySignature, id};
        EventHotKeyRef ref = NULL;
        status = RegisterEventHotKey(
            keycode,
            carbon_mods,
            hk_id,
            GetApplicationEventTarget(),
            0,
            &ref
        );
        if (status == noErr) {
            g_hotkey_refs[id] = ref;
        }
    });
    return completed ? (int32_t)status : -1;
}

void macos_hotkey_unregister(uint32_t id) {
    if (id < 1 || id > 4) {
        return;
    }
    run_on_main_async(^{
        if (g_hotkey_refs[id] != NULL) {
            UnregisterEventHotKey(g_hotkey_refs[id]);
            g_hotkey_refs[id] = NULL;
        }
    });
}

void macos_hotkey_shutdown(void) {
    atomic_store(&g_hotkey_cb, NULL);
    atomic_store(&g_hotkey_user_data, NULL);
    run_on_main_async(^{
        destroy_diff_popup_on_main();
        for (int i = 1; i <= 4; i++) {
            if (g_hotkey_refs[i] != NULL) {
                UnregisterEventHotKey(g_hotkey_refs[i]);
                g_hotkey_refs[i] = NULL;
            }
        }
        if (g_diff_esc_hotkey_ref != NULL) {
            UnregisterEventHotKey(g_diff_esc_hotkey_ref);
            g_diff_esc_hotkey_ref = NULL;
        }
        if (g_hotkey_handler_ref != NULL) {
            RemoveEventHandler(g_hotkey_handler_ref);
            g_hotkey_handler_ref = NULL;
        }
    });
}

bool macos_is_accessibility_trusted(bool prompt) {
    if (!prompt) {
        return AXIsProcessTrusted() ? true : false;
    }
    @autoreleasepool {
        NSDictionary *opts = @{
            (__bridge id)kAXTrustedCheckOptionPrompt : @YES,
        };
        return AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef)opts) ? true : false;
    }
}

void macos_open_accessibility_settings(void) {
    run_on_main_async(^{
        NSURL *url = [NSURL URLWithString:
            @"x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"];
        if (url != nil) {
            [[NSWorkspace sharedWorkspace] openURL:url];
        }
    });
}

bool macos_is_key_down(uint16_t keycode) {
    return CGEventSourceKeyState(kCGEventSourceStateCombinedSessionState, (CGKeyCode)keycode)
        ? true
        : false;
}

static void post_key_with_flags(uint16_t keycode, CGEventFlags flags) {
    CGEventSourceRef source = CGEventSourceCreate(kCGEventSourceStatePrivate);
    if (source == NULL) {
        return;
    }
    CGEventRef down = CGEventCreateKeyboardEvent(source, (CGKeyCode)keycode, true);
    CGEventRef up = CGEventCreateKeyboardEvent(source, (CGKeyCode)keycode, false);
    if (down != NULL && up != NULL) {
        CGEventSetFlags(down, flags);
        CGEventSetFlags(up, flags);
        CGEventPost(kCGHIDEventTap, down);
        usleep(8000);
        CGEventPost(kCGHIDEventTap, up);
    }
    if (down != NULL) {
        CFRelease(down);
    }
    if (up != NULL) {
        CFRelease(up);
    }
    CFRelease(source);
}

void macos_send_cmd_key(uint16_t keycode) {
    post_key_with_flags(keycode, kCGEventFlagMaskCommand);
}

void macos_tap_key(uint16_t keycode) {
    post_key_with_flags(keycode, 0);
}

int32_t macos_frontmost_pid(void) {
    __block int32_t pid = 0;
    run_on_main_with_timeout(500, ^{
        NSRunningApplication *app = [[NSWorkspace sharedWorkspace] frontmostApplication];
        pid = (app != nil) ? (int32_t)app.processIdentifier : 0;
    });
    return pid;
}

int64_t macos_clipboard_change_count(void) {
    __block int64_t count = -1;
    run_on_main_with_timeout(500, ^{
        count = (int64_t)[[NSPasteboard generalPasteboard] changeCount];
    });
    return count;
}

char *macos_clipboard_read_text(void) {
    LlmMainCallGate *handoff_gate = [[LlmMainCallGate alloc] init];
    __block char *res = NULL;
    run_on_main_with_timeout(800, ^{
        NSString *text = [[NSPasteboard generalPasteboard] stringForType:NSPasteboardTypeString];
        char *dup = NULL;
        if (text != nil) {
            const char *utf8 = [text UTF8String];
            if (utf8 != NULL) {
                dup = strdup(utf8);
            }
        }
        res = dup;
        int expected = 0;
        if (!atomic_compare_exchange_strong(&handoff_gate->handoff, &expected, 1)) {
            free(dup);
            res = NULL;
        }
    });
    if (atomic_exchange(&handoff_gate->handoff, 2) == 1) {
        return res;
    }
    return NULL;
}

bool macos_clipboard_write_text(const char *utf8) {
    if (utf8 == NULL) {
        return false;
    }
    @autoreleasepool {
        NSString *str = [NSString stringWithUTF8String:utf8];
        if (str == nil) {
            return false;
        }
        __block bool ok = false;
        bool completed = run_on_main_with_timeout(800, ^{
            NSPasteboard *pb = [NSPasteboard generalPasteboard];
            [pb clearContents];
            ok = [pb setString:str forType:NSPasteboardTypeString] ? true : false;
        });
        return completed && ok;
    }
}

void macos_free_string(char *ptr) {
    free(ptr);
}

void macos_free_bytes(uint8_t *ptr) {
    free(ptr);
}

void *macos_clipboard_snapshot(void) {
    LlmMainCallGate *handoff_gate = [[LlmMainCallGate alloc] init];
    __block void *snap = NULL;
    run_on_main_with_timeout(1200, ^{
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        void *retained = NULL;
        if (pb != nil) {
            NSArray<NSPasteboardItem *> *items = [pb pasteboardItems];
            NSMutableArray<NSDictionary<NSPasteboardType, NSData *> *> *snapItems =
                [NSMutableArray arrayWithCapacity:items.count];
            size_t totalBytes = 0;
            const size_t maxBytes = 64u * 1024u * 1024u;

            for (NSPasteboardItem *item in items) {
                NSMutableDictionary<NSPasteboardType, NSData *> *dict =
                    [NSMutableDictionary dictionary];
                for (NSPasteboardType type in item.types) {
                    NSData *data = [item dataForType:type];
                    if (data != nil && data.length <= maxBytes && totalBytes <= maxBytes - data.length) {
                        totalBytes += data.length;
                        dict[type] = [data copy];
                    }
                }
                if (dict.count > 0) {
                    [snapItems addObject:dict];
                }
            }

            retained = (void *)CFBridgingRetain([snapItems copy]);
        }
        snap = retained;
        int expected = 0;
        if (!atomic_compare_exchange_strong(&handoff_gate->handoff, &expected, 1)) {
            if (retained != NULL) {
                CFRelease(retained);
            }
            snap = NULL;
        }
    });
    if (atomic_exchange(&handoff_gate->handoff, 2) == 1) {
        return snap;
    }
    return NULL;
}

bool macos_clipboard_restore(void *snapshotPtr) {
    if (snapshotPtr == NULL) {
        return false;
    }
    @autoreleasepool {
        NSArray<NSDictionary<NSPasteboardType, NSData *> *> *snapItems =
            (__bridge NSArray<NSDictionary<NSPasteboardType, NSData *> *> *)snapshotPtr;
        __block bool ok = false;
        bool completed = run_on_main_with_timeout(1200, ^{
            NSPasteboard *pb = [NSPasteboard generalPasteboard];
            if (pb == nil) {
                ok = false;
                return;
            }
            [pb clearContents];
            if (snapItems.count == 0) {
                ok = true;
                return;
            }
            NSMutableArray<NSPasteboardItem *> *pbItems =
                [NSMutableArray arrayWithCapacity:snapItems.count];
            for (NSDictionary<NSPasteboardType, NSData *> *dict in snapItems) {
                NSPasteboardItem *item = [[NSPasteboardItem alloc] init];
                for (NSPasteboardType type in dict) {
                    NSData *data = dict[type];
                    if (data != nil) {
                        [item setData:data forType:type];
                    }
                }
                [pbItems addObject:item];
            }
            ok = [pb writeObjects:pbItems] ? true : false;
        });
        return completed && ok;
    }
}

void macos_clipboard_snapshot_free(void *snapshotPtr) {
    if (snapshotPtr != NULL) {
        CFRelease(snapshotPtr);
    }
}

uint8_t *macos_clipboard_read_type_bytes(
    const char *uti_utf8,
    size_t max_bytes,
    size_t *out_len
) {
    if (out_len != NULL) {
        *out_len = 0;
    }
    if (uti_utf8 == NULL || out_len == NULL) {
        return NULL;
    }
    @autoreleasepool {
        NSString *uti = [NSString stringWithUTF8String:uti_utf8];
        if (uti == nil || uti.length == 0) {
            return NULL;
        }
        LlmMainCallGate *handoff_gate = [[LlmMainCallGate alloc] init];
        __block uint8_t *res_buf = NULL;
        __block size_t res_len = 0;
        run_on_main_with_timeout(800, ^{
            uint8_t *buf = NULL;
            size_t len = 0;
            NSPasteboard *pb = [NSPasteboard generalPasteboard];
            if (pb != nil) {
                NSData *data = [pb dataForType:uti];
                if (data != nil && data.length > 0 && data.length <= max_bytes) {
                    buf = (uint8_t *)malloc(data.length);
                    if (buf != NULL) {
                        memcpy(buf, data.bytes, data.length);
                        len = (size_t)data.length;
                    }
                }
            }
            res_buf = buf;
            res_len = len;
            int expected = 0;
            if (!atomic_compare_exchange_strong(&handoff_gate->handoff, &expected, 1)) {
                free(buf);
                res_buf = NULL;
                res_len = 0;
            }
        });
        if (atomic_exchange(&handoff_gate->handoff, 2) != 1) {
            return NULL;
        }
        *out_len = res_len;
        return res_buf;
    }
}

static bool is_direct_image_uti(NSString *type) {
    if (type == nil) {
        return false;
    }
    if ([type isEqualToString:NSPasteboardTypePNG]
        || [type isEqualToString:NSPasteboardTypeTIFF]
        || [type isEqualToString:@"public.jpeg"]
        || [type isEqualToString:@"public.gif"]
        || [type isEqualToString:@"public.webp"]
        || [type isEqualToString:@"public.heic"]
        || [type isEqualToString:@"public.bmp"]
        || [type isEqualToString:@"public.svg-image"]
        || [type isEqualToString:@"com.apple.pict"]) {
        return true;
    }
    if (@available(macOS 11.0, *)) {
        UTType *ut = [UTType typeWithIdentifier:type];
        if (ut != nil && [ut conformsToType:UTTypeImage]) {
            return true;
        }
    }
    return false;
}

bool macos_clipboard_has_package_or_direct_image(bool allow_direct_image) {
    __block bool found = false;
    bool completed = run_on_main_with_timeout(800, ^{
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        if (pb == nil) {
            return;
        }
        for (NSPasteboardItem *item in pb.pasteboardItems) {
            for (NSPasteboardType type in item.types) {
                if ([type isEqualToString:@"com.apple.flat-rtfd"]
                    || [type isEqualToString:@"com.apple.rtfd"]
                    || [type isEqualToString:NSPasteboardTypeFileURL]) {
                    found = true;
                    return;
                }
                if (allow_direct_image && is_direct_image_uti(type)) {
                    found = true;
                    return;
                }
            }
        }
    });
    return completed && found;
}

bool macos_shell_install(
    void *ns_view_ptr,
    const uint8_t *icon_off_rgba,
    const uint8_t *icon_on_rgba,
    uint32_t icon_size,
    const char *initial_tip_utf8,
    MacShellCallback cb,
    void *user_data
) {
    if (![NSThread isMainThread]) {
        return false;
    }
    @autoreleasepool {
        resolve_window(ns_view_ptr);
        atomic_store(&g_shell_cb, cb);
        atomic_store(&g_shell_user_data, user_data);

        g_icon_off = image_from_rgba(icon_off_rgba, icon_size, 18.0);
        g_icon_on = image_from_rgba(icon_on_rgba, icon_size, 18.0);
        if (g_tray_target == nil) {
            g_tray_target = [[LlmGrammarlyTrayTarget alloc] init];
        }

        if (g_status_item == nil) {
            g_status_item = [[NSStatusBar systemStatusBar]
                statusItemWithLength:NSSquareStatusItemLength];
        }
        if (g_status_item == nil) {
            return false;
        }

        NSString *tip = initial_tip_utf8 != NULL
            ? [NSString stringWithUTF8String:initial_tip_utf8]
            : @"LLM Grammarly — Off";
        if (tip == nil) {
            tip = @"LLM Grammarly — Off";
        }

        if (g_status_item.button != nil) {
            g_status_item.button.image = g_icon_off;
            g_status_item.button.toolTip = tip;
        }

        NSMenu *menu = [[NSMenu alloc] initWithTitle:@"LLM Grammarly"];
        [menu setAutoenablesItems:NO];

        g_status_menu_item = [[NSMenuItem alloc] initWithTitle:tip action:nil keyEquivalent:@""];
        [g_status_menu_item setEnabled:NO];
        [menu addItem:g_status_menu_item];

        [menu addItem:[NSMenuItem separatorItem]];

        NSMenuItem *show_item = [[NSMenuItem alloc] initWithTitle:@"Show Window"
                                                           action:@selector(onShow:)
                                                    keyEquivalent:@""];
        [show_item setTarget:g_tray_target];
        [show_item setEnabled:YES];
        [menu addItem:show_item];

        g_toggle_menu_item = [[NSMenuItem alloc] initWithTitle:@"Turn On"
                                                        action:@selector(onToggle:)
                                                 keyEquivalent:@""];
        [g_toggle_menu_item setTarget:g_tray_target];
        [g_toggle_menu_item setEnabled:YES];
        [menu addItem:g_toggle_menu_item];

        g_turn_off_menu_item = [[NSMenuItem alloc] initWithTitle:@"Turn Off"
                                                          action:@selector(onTurnOff:)
                                                   keyEquivalent:@""];
        [g_turn_off_menu_item setTarget:g_tray_target];
        [g_turn_off_menu_item setEnabled:YES];
        [g_turn_off_menu_item setHidden:YES];
        [menu addItem:g_turn_off_menu_item];

        [menu addItem:[NSMenuItem separatorItem]];

        g_wrong_words_menu_item = [[NSMenuItem alloc] initWithTitle:@"Fix wrong words (context)"
                                                             action:@selector(onToggleWrongWords:)
                                                      keyEquivalent:@""];
        [g_wrong_words_menu_item setTarget:g_tray_target];
        [g_wrong_words_menu_item setEnabled:YES];
        [g_wrong_words_menu_item setState:NSControlStateValueOff];
        [menu addItem:g_wrong_words_menu_item];

        [menu addItem:[NSMenuItem separatorItem]];

        NSMenuItem *settings_item = [[NSMenuItem alloc] initWithTitle:@"Settings..."
                                                               action:@selector(onOpenSettings:)
                                                        keyEquivalent:@""];
        [settings_item setTarget:g_tray_target];
        [settings_item setEnabled:YES];
        [menu addItem:settings_item];

        NSMenuItem *quit_item = [[NSMenuItem alloc] initWithTitle:@"Quit LLM Grammarly"
                                                           action:@selector(onQuit:)
                                                    keyEquivalent:@""];
        [quit_item setTarget:g_tray_target];
        [quit_item setEnabled:YES];
        [menu addItem:quit_item];

        g_status_item.menu = menu;
        return true;
    }
}

void macos_shell_sync_state(
    bool is_on,
    bool is_busy,
    bool is_standby,
    const char *tip_utf8,
    const char *toggle_label_utf8
) {
    @autoreleasepool {
        NSString *tip = tip_utf8 != NULL
            ? [NSString stringWithUTF8String:tip_utf8]
            : @"LLM Grammarly";
        NSString *toggle_lbl = toggle_label_utf8 != NULL
            ? [NSString stringWithUTF8String:toggle_label_utf8]
            : (is_on ? @"Turn Off" : @"Turn On");

        run_on_main_async(^{
            if (g_status_item != nil && g_status_item.button != nil) {
                NSImage *img = is_on ? g_icon_on : g_icon_off;
                if (img != nil) {
                    g_status_item.button.image = img;
                }
                if (tip != nil) {
                    g_status_item.button.toolTip = tip;
                }
            }
            if (g_status_menu_item != nil && tip != nil) {
                [g_status_menu_item setTitle:tip];
            }
            if (g_toggle_menu_item != nil && toggle_lbl != nil) {
                [g_toggle_menu_item setTitle:toggle_lbl];
                [g_toggle_menu_item setEnabled:!is_busy];
            }
            if (g_turn_off_menu_item != nil) {
                [g_turn_off_menu_item setHidden:!(is_standby && !is_busy)];
                [g_turn_off_menu_item setEnabled:(is_standby && !is_busy)];
            }
        });
    }
}

void macos_shell_sync_toggles(
    bool fix_wrong_words,
    bool wrong_words_supported
) {
    run_on_main_async(^{
        if (g_wrong_words_menu_item != nil) {
            [g_wrong_words_menu_item setEnabled:wrong_words_supported];
            [g_wrong_words_menu_item setState:((fix_wrong_words && wrong_words_supported) ? NSControlStateValueOn : NSControlStateValueOff)];
        }
    });
}

void macos_shell_set_dock_badge(const char *badge_utf8_or_null) {
    @autoreleasepool {
        NSString *badge = nil;
        if (badge_utf8_or_null != NULL && badge_utf8_or_null[0] != '\0') {
            badge = [NSString stringWithUTF8String:badge_utf8_or_null];
        }
        run_on_main_async(^{
            [[NSApp dockTile] setBadgeLabel:badge];
        });
    }
}

void macos_shell_show_window(void) {
    run_on_main_async(^{
        [NSApp unhide:nil];
        [NSApp activateIgnoringOtherApps:YES];
        NSWindow *win = resolve_window(NULL);
        if (win != nil) {
            if ([win isMiniaturized]) {
                [win deminiaturize:nil];
            }
            [win makeKeyAndOrderFront:nil];
        }
    });
}

void macos_shell_hide_window(void) {
    run_on_main_async(^{
        NSWindow *win = resolve_window(NULL);
        if (win != nil) {
            [win orderOut:nil];
        }
    });
}

void macos_shell_close_window(void) {
    run_on_main_async(^{
        NSWindow *win = resolve_window(NULL);
        if (win != nil) {
            if (![win isVisible]) {
                [win orderFront:nil];
            }
            [win performClose:nil];
        }
    });
}

void macos_shell_shutdown(void) {
    atomic_store(&g_shell_cb, NULL);
    atomic_store(&g_shell_user_data, NULL);
    run_on_main_async(^{
        if (g_status_item != nil) {
            [[NSStatusBar systemStatusBar] removeStatusItem:g_status_item];
            g_status_item = nil;
        }
        g_status_menu_item = nil;
        g_toggle_menu_item = nil;
        g_turn_off_menu_item = nil;
        g_wrong_words_menu_item = nil;
        g_tray_target = nil;
        g_icon_off = nil;
        g_icon_on = nil;
        [[NSApp dockTile] setBadgeLabel:nil];
    });
}

void macos_set_dark_titlebar(void *ns_view_ptr, bool dark) {
    if ([NSThread isMainThread]) {
        @autoreleasepool {
            NSWindow *win = resolve_window(ns_view_ptr);
            if (win != nil) {
                NSAppearanceName name = dark ? NSAppearanceNameDarkAqua : NSAppearanceNameAqua;
                win.appearance = [NSAppearance appearanceNamed:name];
            }
        }
        return;
    }
    // Off-main calls must not capture raw ns_view_ptr asynchronously; use weak g_window.
    run_on_main_async(^{
        NSWindow *win = resolve_window(NULL);
        if (win != nil) {
            NSAppearanceName name = dark ? NSAppearanceNameDarkAqua : NSAppearanceNameAqua;
            win.appearance = [NSAppearance appearanceNamed:name];
        }
    });
}

bool macos_get_window_placement(
    void *ns_view_ptr,
    int32_t *out_x,
    int32_t *out_y,
    bool *out_min,
    bool *out_max
) {
    if (![NSThread isMainThread]) {
        return false;
    }
    @autoreleasepool {
        NSWindow *win = resolve_window(ns_view_ptr);
        if (win == nil || ![win isVisible]) {
            return false;
        }
        NSRect frame = [win frame];
        if (out_x != NULL) {
            *out_x = (int32_t)llround(frame.origin.x);
        }
        if (out_y != NULL) {
            *out_y = (int32_t)llround(frame.origin.y);
        }
        if (out_min != NULL) {
            *out_min = [win isMiniaturized] ? true : false;
        }
        if (out_max != NULL) {
            *out_max = [win isZoomed] ? true : false;
        }
        return true;
    }
}

static void restore_window_position_on_main(NSWindow *win, int32_t x, int32_t y) {
    if (win == nil) {
        return;
    }
    NSArray<NSScreen *> *screens = [NSScreen screens];
    if (screens == nil || screens.count == 0) {
        [win setFrameOrigin:NSMakePoint((CGFloat)x, (CGFloat)y)];
        return;
    }

    NSRect frame = [win frame];
    CGFloat win_w = frame.size.width > 200.0 ? frame.size.width : 495.0;
    CGFloat win_h = frame.size.height > 100.0 ? frame.size.height : 625.0;

    NSPoint probe = NSMakePoint((CGFloat)x + 100.0, (CGFloat)y + 20.0);
    NSScreen *target_screen = nil;
    for (NSScreen *scr in screens) {
        if (NSPointInRect(probe, [scr visibleFrame])) {
            target_screen = scr;
            break;
        }
    }
    if (target_screen == nil) {
        CGFloat best_dist = CGFLOAT_MAX;
        for (NSScreen *scr in screens) {
            NSRect vis = [scr visibleFrame];
            CGFloat cx = NSMidX(vis);
            CGFloat cy = NSMidY(vis);
            CGFloat dx = probe.x - cx;
            CGFloat dy = probe.y - cy;
            CGFloat dist = dx * dx + dy * dy;
            if (dist < best_dist) {
                best_dist = dist;
                target_screen = scr;
            }
        }
    }

    CGFloat target_x = (CGFloat)x;
    CGFloat target_y = (CGFloat)y;
    if (target_screen != nil) {
        NSRect vis = [target_screen visibleFrame];
        CGFloat max_x = vis.origin.x + fmax(0.0, vis.size.width - win_w);
        CGFloat max_y = vis.origin.y + fmax(0.0, vis.size.height - win_h);
        if (target_x < vis.origin.x) {
            target_x = vis.origin.x;
        } else if (target_x > max_x) {
            target_x = max_x;
        }
        if (target_y < vis.origin.y) {
            target_y = vis.origin.y;
        } else if (target_y > max_y) {
            target_y = max_y;
        }
    }

    [win setFrameOrigin:NSMakePoint(target_x, target_y)];
}

void macos_restore_window_position(void *ns_view_ptr, int32_t x, int32_t y) {
    if ([NSThread isMainThread]) {
        @autoreleasepool {
            restore_window_position_on_main(resolve_window(ns_view_ptr), x, y);
        }
        return;
    }
    run_on_main_async(^{
        restore_window_position_on_main(resolve_window(NULL), x, y);
    });
}

char *macos_pick_folder(const char *initial_dir_or_null) {
    @autoreleasepool {
        NSURL *init_url = url_from_cstr(initial_dir_or_null);
        __block char *result = NULL;
        run_on_main_sync(^{
            [NSApp activateIgnoringOtherApps:YES];
            NSOpenPanel *panel = [NSOpenPanel openPanel];
            [panel setCanChooseFiles:NO];
            [panel setCanChooseDirectories:YES];
            [panel setCanCreateDirectories:YES];
            [panel setAllowsMultipleSelection:NO];
            if (init_url != nil) {
                [panel setDirectoryURL:init_url];
            }
            if ([panel runModal] == NSModalResponseOK) {
                NSString *path = [[panel URL] path];
                if (path != nil) {
                    const char *utf8 = [path UTF8String];
                    if (utf8 != NULL) {
                        result = strdup(utf8);
                    }
                }
            }
        });
        return result;
    }
}

char *macos_pick_document(const char *initial_dir_or_null) {
    @autoreleasepool {
        NSURL *init_url = url_from_cstr(initial_dir_or_null);
        __block char *result = NULL;
        run_on_main_sync(^{
            [NSApp activateIgnoringOtherApps:YES];
            NSOpenPanel *panel = [NSOpenPanel openPanel];
            [panel setCanChooseFiles:YES];
            [panel setCanChooseDirectories:NO];
            [panel setAllowsMultipleSelection:NO];

            NSMutableArray<UTType *> *types = [NSMutableArray array];
            for (NSString *ext in @[@"txt", @"md", @"markdown", @"docx"]) {
                UTType *ut = [UTType typeWithFilenameExtension:ext];
                if (ut != nil) {
                    [types addObject:ut];
                }
            }
            if (types.count > 0) {
                [panel setAllowedContentTypes:types];
            }
            if (init_url != nil) {
                [panel setDirectoryURL:init_url];
            }
            if ([panel runModal] == NSModalResponseOK) {
                NSString *path = [[panel URL] path];
                if (path != nil) {
                    const char *utf8 = [path UTF8String];
                    if (utf8 != NULL) {
                        result = strdup(utf8);
                    }
                }
            }
        });
        return result;
    }
}

char *macos_save_document(
    const char *initial_dir_or_null,
    const char *default_name,
    const char *default_ext
) {
    @autoreleasepool {
        NSURL *init_url = url_from_cstr(initial_dir_or_null);
        NSString *name_str = (default_name != NULL && default_name[0] != '\0')
            ? [NSString stringWithUTF8String:default_name]
            : nil;
        NSString *ext_str = (default_ext != NULL && default_ext[0] != '\0')
            ? [NSString stringWithUTF8String:default_ext]
            : nil;
        __block char *result = NULL;
        run_on_main_sync(^{
            [NSApp activateIgnoringOtherApps:YES];
            NSSavePanel *panel = [NSSavePanel savePanel];
            if (init_url != nil) {
                [panel setDirectoryURL:init_url];
            }
            if (name_str != nil) {
                [panel setNameFieldStringValue:name_str];
            }
            if (ext_str != nil) {
                NSString *clean_ext = [ext_str hasPrefix:@"."]
                    ? [ext_str substringFromIndex:1]
                    : ext_str;
                if (clean_ext.length > 0) {
                    UTType *ut = [UTType typeWithFilenameExtension:clean_ext];
                    if (ut != nil) {
                        [panel setAllowedContentTypes:@[ut]];
                    }
                }
            }
            if ([panel runModal] == NSModalResponseOK) {
                NSString *path = [[panel URL] path];
                if (path != nil) {
                    const char *utf8 = [path UTF8String];
                    if (utf8 != NULL) {
                        result = strdup(utf8);
                    }
                }
            }
        });
        return result;
    }
}

typedef struct {
    uint8_t kind;
    const char *text;
} MacDiffSegment;

@interface LlmGrammarlyDiffContentView : NSView
@end

@interface LlmGrammarlyDiffPopupTarget : NSObject
- (void)onTimer:(NSTimer *)timer;
- (void)onPrevPage:(id)sender;
- (void)onNextPage:(id)sender;
- (void)onCopyOriginal:(id)sender;
- (void)onExpand:(id)sender;
- (void)onClose:(id)sender;
@end

static LlmGrammarlyDiffPopupTarget *g_diff_target = nil;
static NSPanel *g_diff_panel = nil;
static NSTimer *g_diff_timer = nil;
static id g_diff_event_monitor = nil;
static NSArray<NSArray<NSDictionary *> *> *g_diff_pages = nil;
static NSUInteger g_diff_page_index = 0;
static size_t g_diff_change_count = 0;
static bool g_diff_dark_mode = true;
static NSString *g_diff_original = nil;
static NSButton *g_diff_copy_btn = nil;
static NSColor *g_diff_btn_fg = nil;
static NSFont *g_diff_btn_font = nil;
static uint64_t g_diff_remaining_ms = 0;
static bool g_diff_has_timer = false;
static CFTimeInterval g_diff_shown_at = 0.0;
static CFTimeInterval g_diff_last_tick = 0.0;
static CFTimeInterval g_diff_copied_until = 0.0;
static CFTimeInterval g_diff_last_wheel_flip = 0.0;
static CGFloat g_diff_scroll_accum = 0.0;
static bool g_diff_was_hovered = false;
static int32_t g_diff_source_pid = 0;
static bool g_diff_is_notice = false;
static uint8_t g_diff_notice_tone = 0;
static NSString *g_diff_notice_title = nil;
static NSString *g_diff_notice_message = nil;

@implementation LlmGrammarlyDiffContentView
- (BOOL)acceptsFirstMouse:(NSEvent *)event {
    (void)event;
    return YES;
}

- (void)scrollWheel:(NSEvent *)event {
    if (g_diff_is_notice || g_diff_pages == nil || g_diff_pages.count <= 1) {
        return;
    }
    if ([event momentumPhase] != NSEventPhaseNone) {
        return;
    }
    NSEventPhase phase = [event phase];
    if (phase == NSEventPhaseBegan || phase == NSEventPhaseEnded || phase == NSEventPhaseCancelled) {
        g_diff_scroll_accum = 0.0;
    }
    CGFloat dy = [event scrollingDeltaY];
    if ([event hasPreciseScrollingDeltas]) {
        g_diff_scroll_accum += dy;
        if (fabs(g_diff_scroll_accum) >= 18.0) {
            int delta = (g_diff_scroll_accum < 0.0) ? 1 : -1;
            g_diff_scroll_accum = 0.0;
            step_diff_popup_page_on_main(delta);
        }
    } else if (dy != 0.0) {
        CFTimeInterval now = [[NSProcessInfo processInfo] systemUptime];
        if ((now - g_diff_last_wheel_flip) >= 0.12) {
            g_diff_last_wheel_flip = now;
            step_diff_popup_page_on_main((dy < 0.0) ? 1 : -1);
        }
    }
}
@end

static NSAttributedString *make_centered_button_title(NSString *title, NSFont *font, NSColor *color) {
    NSMutableParagraphStyle *para = [[NSMutableParagraphStyle alloc] init];
    [para setAlignment:NSTextAlignmentCenter];
    return [[NSAttributedString alloc] initWithString:title
                                           attributes:@{
                                               NSFontAttributeName: font,
                                               NSForegroundColorAttributeName: color,
                                               NSParagraphStyleAttributeName: para,
                                           }];
}

static void dismiss_diff_popup_on_main(void) {
    if (g_diff_timer != nil) {
        [g_diff_timer invalidate];
        g_diff_timer = nil;
    }
    if (g_diff_event_monitor != nil) {
        [NSEvent removeMonitor:g_diff_event_monitor];
        g_diff_event_monitor = nil;
    }
    if (g_diff_esc_hotkey_ref != NULL) {
        UnregisterEventHotKey(g_diff_esc_hotkey_ref);
        g_diff_esc_hotkey_ref = NULL;
    }
    if (g_diff_panel != nil) {
        [g_diff_panel orderOut:nil];
        [g_diff_panel setContentView:[[NSView alloc] initWithFrame:NSZeroRect]];
    }
    g_diff_pages = nil;
    g_diff_page_index = 0;
    g_diff_change_count = 0;
    g_diff_scroll_accum = 0.0;
    g_diff_last_wheel_flip = 0.0;
    g_diff_copied_until = 0.0;
    g_diff_has_timer = false;
    g_diff_remaining_ms = 0;
    g_diff_copy_btn = nil;
    g_diff_original = nil;
    g_diff_btn_fg = nil;
    g_diff_btn_font = nil;
    g_diff_is_notice = false;
    g_diff_notice_tone = 0;
    g_diff_notice_title = nil;
    g_diff_notice_message = nil;
}

static void destroy_diff_popup_on_main(void) {
    dismiss_diff_popup_on_main();
    if (g_diff_panel != nil) {
        [g_diff_panel close];
        g_diff_panel = nil;
    }
    g_diff_target = nil;
}

@implementation LlmGrammarlyDiffPopupTarget
- (void)onTimer:(NSTimer *)timer {
    (void)timer;
    if (g_diff_panel == nil || ![g_diff_panel isVisible]) {
        dismiss_diff_popup_on_main();
        return;
    }
    CFTimeInterval now = [[NSProcessInfo processInfo] systemUptime];
    uint64_t dt_ms = (uint64_t)fmax(0.0, (now - g_diff_last_tick) * 1000.0);
    g_diff_last_tick = now;

    if (g_diff_copied_until > 0.0) {
        if (now >= g_diff_copied_until) {
            dismiss_diff_popup_on_main();
        }
        return;
    }

    if (g_diff_source_pid > 0) {
        NSRunningApplication *front = [[NSWorkspace sharedWorkspace] frontmostApplication];
        if (front != nil && [front processIdentifier] != g_diff_source_pid) {
            dismiss_diff_popup_on_main();
            return;
        }
    }

    if (g_diff_has_timer) {
        NSPoint mouse = [NSEvent mouseLocation];
        bool hovered = NSPointInRect(mouse, [g_diff_panel frame]);
        if (hovered) {
            g_diff_was_hovered = true;
        } else {
            if (g_diff_was_hovered) {
                g_diff_was_hovered = false;
                if (g_diff_remaining_ms < 1200) {
                    g_diff_remaining_ms = 1200;
                }
            }
            g_diff_remaining_ms = (g_diff_remaining_ms > dt_ms) ? (g_diff_remaining_ms - dt_ms) : 0;
            if (g_diff_remaining_ms == 0) {
                dismiss_diff_popup_on_main();
            }
        }
    }
}

- (void)onPrevPage:(id)sender {
    (void)sender;
    step_diff_popup_page_on_main(-1);
}

- (void)onNextPage:(id)sender {
    (void)sender;
    step_diff_popup_page_on_main(1);
}

- (void)onCopyOriginal:(id)sender {
    (void)sender;
    if (g_diff_original != nil) {
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        [pb clearContents];
        [pb setString:g_diff_original forType:NSPasteboardTypeString];
    }
    if (g_diff_copy_btn != nil && g_diff_btn_font != nil && g_diff_btn_fg != nil) {
        [g_diff_copy_btn setAttributedTitle:make_centered_button_title(@"Copied!", g_diff_btn_font, g_diff_btn_fg)];
    }
    g_diff_copied_until = [[NSProcessInfo processInfo] systemUptime] + 0.70;
}

- (void)onExpand:(id)sender {
    (void)sender;
    dismiss_diff_popup_on_main();
    MacDiffExpandCallback cb = atomic_load(&g_diff_expand_cb);
    if (cb != NULL) {
        cb();
    }
}

- (void)onClose:(id)sender {
    (void)sender;
    dismiss_diff_popup_on_main();
}
@end

static bool query_focused_caret_cocoa_rect(NSRect *out_rect) {
    if (out_rect == NULL || !AXIsProcessTrusted()) {
        return false;
    }
    AXUIElementRef sys_wide = AXUIElementCreateSystemWide();
    if (sys_wide == NULL) {
        return false;
    }
    AXUIElementSetMessagingTimeout(sys_wide, 0.15f);
    CFTypeRef focused = NULL;
    CFTypeRef range_val = NULL;
    CFTypeRef bounds_val = NULL;
    bool ok = false;

    if (AXUIElementCopyAttributeValue(sys_wide, kAXFocusedUIElementAttribute, &focused) == kAXErrorSuccess && focused != NULL) {
        AXUIElementSetMessagingTimeout((AXUIElementRef)focused, 0.15f);
        if (AXUIElementCopyAttributeValue((AXUIElementRef)focused, kAXSelectedTextRangeAttribute, &range_val) == kAXErrorSuccess && range_val != NULL) {
            if (AXUIElementCopyParameterizedAttributeValue((AXUIElementRef)focused, kAXBoundsForRangeParameterizedAttribute, range_val, &bounds_val) == kAXErrorSuccess && bounds_val != NULL) {
                CGRect cg_rc = CGRectZero;
                if (CFGetTypeID(bounds_val) == AXValueGetTypeID() &&
                    AXValueGetValue((AXValueRef)bounds_val, kAXValueCGRectType, &cg_rc)) {
                    if (isfinite(cg_rc.origin.x) && isfinite(cg_rc.origin.y) &&
                        isfinite(cg_rc.size.width) && isfinite(cg_rc.size.height) &&
                        cg_rc.size.height > 0.0 && cg_rc.size.height < 280.0 &&
                        cg_rc.size.width >= 0.0 && cg_rc.size.width < 1200.0) {
                        CGFloat main_h = CGDisplayBounds(CGMainDisplayID()).size.height;
                        CGFloat cocoa_y = main_h - cg_rc.origin.y - cg_rc.size.height;
                        *out_rect = NSMakeRect(cg_rc.origin.x, cocoa_y, cg_rc.size.width, cg_rc.size.height);
                        ok = true;
                    }
                }
            }
        }
    }

    if (bounds_val != NULL) CFRelease(bounds_val);
    if (range_val != NULL) CFRelease(range_val);
    if (focused != NULL) CFRelease(focused);
    CFRelease(sys_wide);
    return ok;
}

static NSColor *ns_rgb(uint8_t r, uint8_t g, uint8_t b) {
    return [NSColor colorWithSRGBRed:r / 255.0 green:g / 255.0 blue:b / 255.0 alpha:1.0];
}

void macos_diff_popup_set_expand_callback(MacDiffExpandCallback cb) {
    atomic_store(&g_diff_expand_cb, cb);
}

void macos_diff_popup_dismiss(void) {
    run_on_main_async(^{
        dismiss_diff_popup_on_main();
    });
}

static void step_diff_popup_page_on_main(int delta) {
    if (g_diff_is_notice || g_diff_pages == nil || g_diff_pages.count <= 1) {
        return;
    }
    NSUInteger total = g_diff_pages.count;
    NSUInteger next = (delta < 0)
        ? ((g_diff_page_index > 0) ? (g_diff_page_index - 1) : 0)
        : ((g_diff_page_index + 1 < total) ? (g_diff_page_index + 1) : (total - 1));
    if (next == g_diff_page_index) {
        return;
    }
    g_diff_page_index = next;
    if (g_diff_has_timer && g_diff_remaining_ms < 3000) {
        g_diff_remaining_ms = 3000;
    }
    rebuild_diff_popup_content_on_main(true);
}

static void rebuild_diff_popup_content_on_main(bool preserve_origin) {
    if (g_diff_is_notice) {
        if (g_diff_notice_title == nil || g_diff_notice_message == nil) {
            return;
        }
    } else if (g_diff_pages == nil || g_diff_pages.count == 0) {
        return;
    }
    if (!g_diff_is_notice && g_diff_page_index >= g_diff_pages.count) {
        g_diff_page_index = 0;
    }
    NSArray<NSDictionary *> *page_segments = g_diff_is_notice ? nil : g_diff_pages[g_diff_page_index];
    bool dark_mode = g_diff_dark_mode;
    NSUInteger total_pages = g_diff_is_notice ? 1 : g_diff_pages.count;

    NSColor *bg_col = dark_mode ? ns_rgb(31, 30, 28) : ns_rgb(250, 249, 245);
    NSColor *border_col = dark_mode ? ns_rgb(66, 64, 60) : ns_rgb(209, 207, 197);
    NSColor *txt_primary = dark_mode ? ns_rgb(242, 240, 234) : ns_rgb(20, 20, 19);
    NSColor *txt_muted = dark_mode ? ns_rgb(176, 174, 165) : ns_rgb(94, 93, 89);
    NSColor *dot_ready = dark_mode ? ns_rgb(92, 166, 116) : ns_rgb(63, 133, 88);
    NSColor *dot_warning = dark_mode ? ns_rgb(235, 172, 74) : ns_rgb(198, 124, 24);
    NSColor *dot_col = (g_diff_is_notice && g_diff_notice_tone == 1) ? dot_warning : dot_ready;
    NSColor *btn_bg = dark_mode ? ns_rgb(43, 42, 39) : ns_rgb(237, 235, 226);
    NSColor *del_bg = dark_mode ? ns_rgb(62, 34, 33) : ns_rgb(250, 230, 228);
    NSColor *del_fg = dark_mode ? ns_rgb(240, 138, 130) : ns_rgb(181, 51, 51);
    NSColor *ins_bg = dark_mode ? ns_rgb(32, 49, 38) : ns_rgb(230, 243, 234);
    NSColor *ins_fg = dark_mode ? ns_rgb(134, 212, 161) : ns_rgb(43, 114, 69);

    NSMutableAttributedString *attr = [[NSMutableAttributedString alloc] init];
    NSFont *body_font = [NSFont systemFontOfSize:13.0 weight:NSFontWeightRegular];
    NSFont *ins_font = [NSFont systemFontOfSize:13.0 weight:NSFontWeightSemibold];

    if (g_diff_is_notice) {
        [attr appendAttributedString:[[NSAttributedString alloc] initWithString:g_diff_notice_message
                                                                    attributes:@{
                                                                        NSFontAttributeName: body_font,
                                                                        NSForegroundColorAttributeName: txt_primary,
                                                                    }]];
    } else {
        for (NSDictionary *seg in page_segments) {
            uint8_t kind = [seg[@"kind"] unsignedCharValue];
            NSString *txt = seg[@"text"];
            NSMutableDictionary *attrs = [NSMutableDictionary dictionary];
            if (kind == 1) {
                attrs[NSFontAttributeName] = body_font;
                attrs[NSForegroundColorAttributeName] = del_fg;
                attrs[NSBackgroundColorAttributeName] = del_bg;
                attrs[NSStrikethroughStyleAttributeName] = @(NSUnderlineStyleSingle);
                attrs[NSStrikethroughColorAttributeName] = del_fg;
            } else if (kind == 2) {
                attrs[NSFontAttributeName] = ins_font;
                attrs[NSForegroundColorAttributeName] = ins_fg;
                attrs[NSBackgroundColorAttributeName] = ins_bg;
            } else if (kind == 3) {
                attrs[NSFontAttributeName] = body_font;
                attrs[NSForegroundColorAttributeName] = txt_muted;
            } else {
                attrs[NSFontAttributeName] = body_font;
                attrs[NSForegroundColorAttributeName] = txt_primary;
            }
            [attr appendAttributedString:[[NSAttributedString alloc] initWithString:txt attributes:attrs]];
        }
    }

    const CGFloat pad_x = 14.0;
    const CGFloat pad_top = 11.0;
    const CGFloat pad_bottom = 12.0;
    const CGFloat header_h = 22.0;
    const CGFloat gap_y = 8.0;
    const CGFloat max_panel_w = 520.0;
    const CGFloat min_panel_w = g_diff_is_notice ? 300.0 : ((total_pages > 1) ? 350.0 : 330.0);
    const CGFloat max_body_w = max_panel_w - pad_x * 2.0;

    NSString *title_str = g_diff_is_notice
        ? g_diff_notice_title
        : ((g_diff_change_count == 1) ? @"1 fix" : [NSString stringWithFormat:@"%zu fixes", g_diff_change_count]);
    NSTextField *hdr_lbl = [NSTextField labelWithString:title_str];
    [hdr_lbl setFont:[NSFont systemFontOfSize:12.0 weight:NSFontWeightSemibold]];
    [hdr_lbl setTextColor:txt_primary];
    [hdr_lbl sizeToFit];

    NSTextField *undo_lbl = nil;
    CGFloat undo_w = 0.0;
    if (!g_diff_is_notice) {
        undo_lbl = [NSTextField labelWithString:@"· Cmd+Z to undo"];
        [undo_lbl setFont:[NSFont systemFontOfSize:11.0 weight:NSFontWeightRegular]];
        [undo_lbl setTextColor:txt_muted];
        [undo_lbl sizeToFit];
        undo_w = 6.0 + undo_lbl.frame.size.width;
    }

    NSTextField *page_lbl = nil;
    CGFloat pager_lbl_w = 0.0;
    CGFloat pager_total_w = 0.0;
    if (!g_diff_is_notice && total_pages > 1) {
        NSString *page_str = [NSString stringWithFormat:@"%lu/%lu", (unsigned long)(g_diff_page_index + 1), (unsigned long)total_pages];
        page_lbl = [NSTextField labelWithString:page_str];
        [page_lbl setFont:[NSFont systemFontOfSize:11.0 weight:NSFontWeightMedium]];
        [page_lbl setTextColor:txt_muted];
        [page_lbl sizeToFit];
        pager_lbl_w = fmax(page_lbl.frame.size.width + 6.0, 26.0);
        pager_total_w = 20.0 + 2.0 + pager_lbl_w + 2.0 + 20.0 + 8.0;
    }
    CGFloat min_header_w = g_diff_is_notice
        ? (pad_x + 14.0 + hdr_lbl.frame.size.width + 10.0 + 22.0 + pad_x)
        : (pad_x + 14.0 + hdr_lbl.frame.size.width + undo_w + 10.0 + pager_total_w + 92.0 + 5.0 + 22.0 + 5.0 + 22.0 + pad_x);

    NSRect old_frame = (g_diff_panel != nil) ? [g_diff_panel frame] : NSZeroRect;
    NSRect caret_rc = NSZeroRect;
    bool has_caret = !preserve_origin && query_focused_caret_cocoa_rect(&caret_rc);
    NSPoint probe = preserve_origin
        ? NSMakePoint(NSMidX(old_frame), NSMidY(old_frame))
        : (has_caret ? NSMakePoint(caret_rc.origin.x, caret_rc.origin.y) : [NSEvent mouseLocation]);

    NSScreen *target_screen = nil;
    for (NSScreen *scr in [NSScreen screens]) {
        if (NSPointInRect(probe, [scr frame])) {
            target_screen = scr;
            break;
        }
    }
    if (target_screen == nil) {
        target_screen = [NSScreen mainScreen];
    }
    NSRect vis = (target_screen != nil) ? [target_screen visibleFrame] : NSMakeRect(0, 0, 1440, 900);
    CGFloat max_body_h = fmax(160.0, vis.size.height * 0.72 - (pad_top + header_h + gap_y + pad_bottom));

    NSTextStorage *storage = [[NSTextStorage alloc] initWithAttributedString:attr];
    NSLayoutManager *lm = [[NSLayoutManager alloc] init];
    NSTextContainer *tc = [[NSTextContainer alloc] initWithContainerSize:NSMakeSize(max_body_w, CGFLOAT_MAX)];
    tc.lineFragmentPadding = 0.0;
    tc.maximumNumberOfLines = 0;
    tc.lineBreakMode = NSLineBreakByWordWrapping;
    [lm addTextContainer:tc];
    [storage addLayoutManager:lm];
    [lm ensureLayoutForTextContainer:tc];
    NSRect used_rc = [lm usedRectForTextContainer:tc];

    CGFloat body_w = ceil(fmax(used_rc.size.width, 120.0));
    CGFloat body_h = fmin(max_body_h, ceil(fmax(used_rc.size.height, 18.0)) + 4.0);
    CGFloat panel_w = fmax(fmax(min_panel_w, min_header_w), fmin(max_panel_w, body_w + pad_x * 2.0));
    CGFloat panel_h = pad_top + header_h + gap_y + body_h + pad_bottom;

    if (g_diff_panel == nil) {
        g_diff_panel = [[NSPanel alloc]
            initWithContentRect:NSMakeRect(0, 0, panel_w, panel_h)
                      styleMask:(NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel)
                        backing:NSBackingStoreBuffered
                          defer:NO];
        [g_diff_panel setLevel:NSFloatingWindowLevel];
        [g_diff_panel setHidesOnDeactivate:NO];
        [g_diff_panel setCollectionBehavior:(NSWindowCollectionBehaviorCanJoinAllSpaces | NSWindowCollectionBehaviorTransient | NSWindowCollectionBehaviorFullScreenAuxiliary)];
        [g_diff_panel setOpaque:NO];
        [g_diff_panel setBackgroundColor:[NSColor clearColor]];
        [g_diff_panel setHasShadow:YES];
    }

    LlmGrammarlyDiffContentView *root = [[LlmGrammarlyDiffContentView alloc] initWithFrame:NSMakeRect(0, 0, panel_w, panel_h)];
    [root setWantsLayer:YES];
    root.layer.backgroundColor = [bg_col CGColor];
    root.layer.borderColor = [border_col CGColor];
    root.layer.borderWidth = 1.0;
    root.layer.cornerRadius = 10.0;
    root.layer.masksToBounds = YES;

    NSView *dot = [[NSView alloc] initWithFrame:NSMakeRect(pad_x, panel_h - pad_top - 15.0, 8.0, 8.0)];
    [dot setWantsLayer:YES];
    dot.layer.backgroundColor = [dot_col CGColor];
    dot.layer.cornerRadius = 4.0;
    [root addSubview:dot];

    NSRect hrc = hdr_lbl.frame;
    hrc.origin.x = pad_x + 14.0;
    hrc.origin.y = panel_h - pad_top - header_h + (header_h - hrc.size.height) * 0.5;
    hdr_lbl.frame = hrc;
    [root addSubview:hdr_lbl];

    NSButton *close_btn = [NSButton buttonWithTitle:@"" target:g_diff_target action:@selector(onClose:)];
    [close_btn setBordered:NO];
    [close_btn setWantsLayer:YES];
    close_btn.layer.backgroundColor = [btn_bg CGColor];
    close_btn.layer.borderColor = [border_col CGColor];
    close_btn.layer.borderWidth = 1.0;
    close_btn.layer.cornerRadius = 5.0;
    NSFont *close_font = [NSFont systemFontOfSize:13.0 weight:NSFontWeightMedium];
    [close_btn setAttributedTitle:make_centered_button_title(@"×", close_font, txt_muted)];
    close_btn.frame = NSMakeRect(panel_w - pad_x - 22.0, panel_h - pad_top - header_h, 22.0, header_h);
    [root addSubview:close_btn];

    if (!g_diff_is_notice) {
        NSButton *expand_btn = [NSButton buttonWithTitle:@"" target:g_diff_target action:@selector(onExpand:)];
        [expand_btn setBordered:NO];
        [expand_btn setWantsLayer:YES];
        expand_btn.layer.backgroundColor = [btn_bg CGColor];
        expand_btn.layer.borderColor = [border_col CGColor];
        expand_btn.layer.borderWidth = 1.0;
        expand_btn.layer.cornerRadius = 5.0;
        [expand_btn setToolTip:@"View full diff in window"];
        NSFont *exp_font = [NSFont systemFontOfSize:12.0 weight:NSFontWeightSemibold];
        [expand_btn setAttributedTitle:make_centered_button_title(@"↗", exp_font, txt_muted)];
        expand_btn.frame = NSMakeRect(NSMinX(close_btn.frame) - 5.0 - 22.0, panel_h - pad_top - header_h, 22.0, header_h);
        [root addSubview:expand_btn];

        NSFont *copy_font = [NSFont systemFontOfSize:11.5 weight:NSFontWeightSemibold];
        g_diff_btn_fg = txt_primary;
        g_diff_btn_font = copy_font;
        NSButton *copy_btn = [NSButton buttonWithTitle:@"" target:g_diff_target action:@selector(onCopyOriginal:)];
        [copy_btn setBordered:NO];
        [copy_btn setWantsLayer:YES];
        copy_btn.layer.backgroundColor = [btn_bg CGColor];
        copy_btn.layer.borderColor = [border_col CGColor];
        copy_btn.layer.borderWidth = 1.0;
        copy_btn.layer.cornerRadius = 5.0;
        NSString *copy_lbl = (g_diff_copied_until > 0.0) ? @"Copied!" : @"Copy original";
        [copy_btn setAttributedTitle:make_centered_button_title(copy_lbl, copy_font, txt_primary)];
        copy_btn.frame = NSMakeRect(NSMinX(expand_btn.frame) - 5.0 - 92.0, panel_h - pad_top - header_h, 92.0, header_h);
        [root addSubview:copy_btn];
        g_diff_copy_btn = copy_btn;

        CGFloat left_controls_x = NSMinX(copy_btn.frame);
        if (total_pages > 1 && page_lbl != nil) {
            NSFont *nav_font = [NSFont systemFontOfSize:12.5 weight:NSFontWeightSemibold];
            NSButton *next_btn = [NSButton buttonWithTitle:@"" target:g_diff_target action:@selector(onNextPage:)];
            [next_btn setBordered:NO];
            [next_btn setWantsLayer:YES];
            next_btn.layer.backgroundColor = [btn_bg CGColor];
            next_btn.layer.borderColor = [border_col CGColor];
            next_btn.layer.borderWidth = 1.0;
            next_btn.layer.cornerRadius = 5.0;
            NSColor *next_fg = (g_diff_page_index + 1 < total_pages) ? txt_primary : txt_muted;
            [next_btn setAttributedTitle:make_centered_button_title(@"›", nav_font, next_fg)];
            next_btn.frame = NSMakeRect(NSMinX(copy_btn.frame) - 8.0 - 20.0, panel_h - pad_top - header_h, 20.0, header_h);
            [root addSubview:next_btn];

            NSRect prc = page_lbl.frame;
            prc.origin.x = NSMinX(next_btn.frame) - 2.0 - pager_lbl_w + (pager_lbl_w - prc.size.width) * 0.5;
            prc.origin.y = panel_h - pad_top - header_h + (header_h - prc.size.height) * 0.5;
            page_lbl.frame = prc;
            [root addSubview:page_lbl];

            NSButton *prev_btn = [NSButton buttonWithTitle:@"" target:g_diff_target action:@selector(onPrevPage:)];
            [prev_btn setBordered:NO];
            [prev_btn setWantsLayer:YES];
            prev_btn.layer.backgroundColor = [btn_bg CGColor];
            prev_btn.layer.borderColor = [border_col CGColor];
            prev_btn.layer.borderWidth = 1.0;
            prev_btn.layer.cornerRadius = 5.0;
            NSColor *prev_fg = (g_diff_page_index > 0) ? txt_primary : txt_muted;
            [prev_btn setAttributedTitle:make_centered_button_title(@"‹", nav_font, prev_fg)];
            prev_btn.frame = NSMakeRect(NSMinX(next_btn.frame) - 2.0 - pager_lbl_w - 2.0 - 20.0, panel_h - pad_top - header_h, 20.0, header_h);
            [root addSubview:prev_btn];
            left_controls_x = NSMinX(prev_btn.frame);
        }

        if (undo_lbl != nil) {
            NSRect urc = undo_lbl.frame;
            urc.origin.x = NSMaxX(hrc) + 6.0;
            urc.origin.y = panel_h - pad_top - header_h + (header_h - urc.size.height) * 0.5;
            if (NSMaxX(urc) < left_controls_x - 6.0) {
                undo_lbl.frame = urc;
                [root addSubview:undo_lbl];
            }
        }
    }

    NSTextField *body_view = [NSTextField labelWithAttributedString:attr];
    [body_view setSelectable:NO];
    [body_view setAllowsEditingTextAttributes:NO];
    [body_view setUsesSingleLineMode:NO];
    [body_view setLineBreakMode:NSLineBreakByWordWrapping];
    [body_view setMaximumNumberOfLines:0];
    [body_view setPreferredMaxLayoutWidth:(panel_w - pad_x * 2.0)];
    if ([body_view.cell isKindOfClass:[NSTextFieldCell class]]) {
        NSTextFieldCell *cell = (NSTextFieldCell *)body_view.cell;
        cell.wraps = YES;
        cell.truncatesLastVisibleLine = (used_rc.size.height + 4.0 > max_body_h);
    }
    body_view.frame = NSMakeRect(pad_x, pad_bottom, panel_w - pad_x * 2.0, body_h);
    [root addSubview:body_view];

    [g_diff_panel setContentView:root];

    const CGFloat margin = 12.0;

    CGFloat x = 0.0;
    CGFloat y = 0.0;
    if (preserve_origin) {
        x = old_frame.origin.x;
        y = NSMaxY(old_frame) - panel_h;
    } else if (has_caret) {
        x = caret_rc.origin.x;
        CGFloat below_y = caret_rc.origin.y - panel_h - 10.0;
        if (below_y >= vis.origin.y + margin) {
            y = below_y;
        } else {
            y = NSMaxY(caret_rc) + 10.0;
        }
    } else {
        x = vis.origin.x + (vis.size.width - panel_w) * 0.5;
        y = vis.origin.y + 36.0;
    }

    CGFloat max_x = vis.origin.x + fmax(margin, vis.size.width - panel_w - margin);
    CGFloat max_y = vis.origin.y + fmax(margin, vis.size.height - panel_h - margin);
    x = fmax(vis.origin.x + margin, fmin(x, max_x));
    y = fmax(vis.origin.y + margin, fmin(y, max_y));

    [g_diff_panel setFrame:NSMakeRect(x, y, panel_w, panel_h) display:YES];
}

static void present_diff_popup_on_main(void) {
    rebuild_diff_popup_content_on_main(false);
    if (g_diff_panel == nil) {
        return;
    }
    [g_diff_panel orderFrontRegardless];

    g_diff_shown_at = [[NSProcessInfo processInfo] systemUptime];
    g_diff_last_tick = g_diff_shown_at;

    if (g_hotkey_handler_ref != NULL) {
        EventHotKeyID esc_hk_id = {kHotkeySignature, kDiffEscHotkeyId};
        EventHotKeyRef esc_ref = NULL;
        if (RegisterEventHotKey((UInt32)kVK_Escape, 0, esc_hk_id, GetApplicationEventTarget(), 0, &esc_ref) == noErr) {
            g_diff_esc_hotkey_ref = esc_ref;
        }
    }

    g_diff_event_monitor = [NSEvent
        addGlobalMonitorForEventsMatchingMask:(NSEventMaskKeyDown | NSEventMaskLeftMouseDown | NSEventMaskRightMouseDown | NSEventMaskOtherMouseDown)
                                      handler:^(NSEvent *event) {
                                          if (g_diff_panel == nil || ![g_diff_panel isVisible]) {
                                              return;
                                          }
                                          if (event.type == NSEventTypeKeyDown) {
                                              if (([[NSProcessInfo processInfo] systemUptime] - g_diff_shown_at) >= 0.40) {
                                                  dismiss_diff_popup_on_main();
                                              }
                                          } else {
                                              NSPoint loc = [NSEvent mouseLocation];
                                              if (!NSPointInRect(loc, [g_diff_panel frame])) {
                                                  dismiss_diff_popup_on_main();
                                              }
                                          }
                                      }];

    g_diff_timer = [NSTimer scheduledTimerWithTimeInterval:0.06
                                                    target:g_diff_target
                                                  selector:@selector(onTimer:)
                                                  userInfo:nil
                                                   repeats:YES];
}

void macos_diff_popup_show(
    const MacDiffSegment *segments,
    const size_t *page_lens,
    size_t page_count,
    size_t change_count,
    uint64_t duration_ms,
    bool dark_mode,
    const char *original_utf8,
    int32_t source_pid
) {
    if (segments == NULL || page_lens == NULL || page_count == 0 || change_count == 0) {
        return;
    }
    @autoreleasepool {
        NSMutableArray<NSArray<NSDictionary *> *> *copied_pages = [NSMutableArray arrayWithCapacity:page_count];
        size_t offset = 0;
        for (size_t p = 0; p < page_count; p++) {
            size_t len = page_lens[p];
            NSMutableArray<NSDictionary *> *page_arr = [NSMutableArray arrayWithCapacity:len];
            for (size_t i = 0; i < len; i++) {
                const MacDiffSegment *seg = &segments[offset + i];
                if (seg->text == NULL) {
                    continue;
                }
                NSString *ns_txt = [NSString stringWithUTF8String:seg->text];
                if (ns_txt == nil || ns_txt.length == 0) {
                    continue;
                }
                [page_arr addObject:@{
                    @"kind": @(seg->kind),
                    @"text": ns_txt,
                }];
            }
            offset += len;
            if (page_arr.count > 0) {
                [copied_pages addObject:page_arr];
            }
        }
        if (copied_pages.count == 0) {
            return;
        }
        NSString *copied_original = (original_utf8 != NULL)
            ? [NSString stringWithUTF8String:original_utf8]
            : @"";
        if (copied_original == nil) {
            copied_original = @"";
        }

        run_on_main_async(^{
            if (atomic_load(&g_shutting_down)) {
                return;
            }
            dismiss_diff_popup_on_main();

            if (g_diff_target == nil) {
                g_diff_target = [[LlmGrammarlyDiffPopupTarget alloc] init];
            }
            g_diff_is_notice = false;
            g_diff_pages = copied_pages;
            g_diff_page_index = 0;
            g_diff_change_count = change_count;
            g_diff_dark_mode = dark_mode;
            g_diff_original = copied_original;
            g_diff_has_timer = (duration_ms > 0);
            g_diff_remaining_ms = duration_ms;
            g_diff_was_hovered = false;
            g_diff_copied_until = 0.0;
            g_diff_scroll_accum = 0.0;
            g_diff_last_wheel_flip = 0.0;
            g_diff_source_pid = source_pid;

            present_diff_popup_on_main();
        });
    }
}

void macos_diff_popup_show_notice(
    uint8_t tone,
    const char *title_utf8,
    const char *message_utf8,
    uint64_t duration_ms,
    bool dark_mode,
    int32_t source_pid
) {
    @autoreleasepool {
        NSString *copied_title = (title_utf8 != NULL)
            ? [NSString stringWithUTF8String:title_utf8]
            : @"";
        NSString *copied_message = (message_utf8 != NULL)
            ? [NSString stringWithUTF8String:message_utf8]
            : @"";
        if (copied_title == nil) {
            copied_title = @"";
        }
        if (copied_message == nil) {
            copied_message = @"";
        }
        if (copied_title.length == 0 && copied_message.length == 0) {
            return;
        }

        run_on_main_async(^{
            if (atomic_load(&g_shutting_down)) {
                return;
            }
            dismiss_diff_popup_on_main();

            if (g_diff_target == nil) {
                g_diff_target = [[LlmGrammarlyDiffPopupTarget alloc] init];
            }
            g_diff_is_notice = true;
            g_diff_notice_tone = tone;
            g_diff_notice_title = copied_title;
            g_diff_notice_message = copied_message;
            g_diff_pages = nil;
            g_diff_page_index = 0;
            g_diff_change_count = 0;
            g_diff_dark_mode = dark_mode;
            g_diff_original = @"";
            g_diff_has_timer = (duration_ms > 0);
            g_diff_remaining_ms = duration_ms;
            g_diff_was_hovered = false;
            g_diff_copied_until = 0.0;
            g_diff_scroll_accum = 0.0;
            g_diff_last_wheel_flip = 0.0;
            g_diff_source_pid = source_pid;

            present_diff_popup_on_main();
        });
    }
}
