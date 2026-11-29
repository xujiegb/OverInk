// AppKit overlay windows and the macOS 27 direct-touch bridge.
// Cocoa and SDL handles stay inside Objective-C. Rust passes scalar IDs.
#import <AppKit/AppKit.h>
#import <QuartzCore/CAMetalLayer.h>
#import <objc/runtime.h>
#include <stdbool.h>
#include <stdint.h>
#include <math.h>

#include <SDL3/SDL.h>

CGContextRef overink_macos_create_rgba8_bitmap(size_t width, size_t height) CF_RETURNS_RETAINED;

CGContextRef overink_macos_create_rgba8_bitmap(size_t width, size_t height) {
    const size_t max_bytes = 256 * 1024 * 1024;
    if (width == 0 || width > max_bytes / 4 || height == 0 || height > max_bytes / (width * 4)) {
        return NULL;
    }
    __auto_type space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    if (space == NULL) {
        return NULL;
    }
    // Core Graphics owns the pixel allocation. The caller owns the context.
    __auto_type context = CGBitmapContextCreate(NULL, width, height, 8, width * 4, space,
        kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big);
    CGColorSpaceRelease(space);
    return context;
}

static NSWindow *OverInkCocoaWindowWithProperties(SDL_PropertiesID properties) {
    return (__bridge NSWindow *)SDL_GetPointerProperty(
        properties, SDL_PROP_WINDOW_COCOA_WINDOW_POINTER, NULL);
}

static NSWindow *OverInkCocoaWindow(SDL_Window *window) {
    return window != NULL ? OverInkCocoaWindowWithProperties(SDL_GetWindowProperties(window)) : nil;
}

static id OverInkCocoaMetalView(SDL_WindowID window_id) {
    SDL_PropertiesID properties = SDL_GetWindowProperties(SDL_GetWindowFromID(window_id));
    NSInteger tag = SDL_GetNumberProperty(properties, SDL_PROP_WINDOW_COCOA_METAL_VIEW_TAG_NUMBER, 0);
    return tag != 0 ? [OverInkCocoaWindowWithProperties(properties).contentView viewWithTag:tag] : nil;
}

bool overink_macos_configure_metal(uint32_t window_id, bool extended) {
    if (![NSThread isMainThread]) {
        return false;
    }
    id layer = [OverInkCocoaMetalView(window_id) layer];
    if (![layer isKindOfClass:CAMetalLayer.class]) {
        return false;
    }
    [layer setMaximumDrawableCount:2];
    if (!extended) {
        [layer setColorspace:NSColorSpace.sRGBColorSpace.CGColorSpace];
    }
    return true;
}

void overink_macos_remove_metal_view(uint32_t window_id) {
    if ([NSThread isMainThread]) {
        [OverInkCocoaMetalView(window_id) removeFromSuperview];
    }
}

bool overink_macos_set_passthrough(uint32_t window_id, bool pass, bool refresh_motion) {
    if (![NSThread isMainThread]) {
        return false;
    }
    __auto_type window = OverInkCocoaWindow(SDL_GetWindowFromID(window_id));
    if (window == nil) {
        return false;
    }
    if (refresh_motion) {
        // SDL's Cocoa listener may reset ignoresMouseEvents during motion.
        window.acceptsMouseMovedEvents = !pass;
    }
    if (window.ignoresMouseEvents != pass) {
        window.ignoresMouseEvents = pass;
    }
    return true;
}

// AppKit owns the event and the monitor token. Only counts cross to Rust.
static id OverInkPencilMonitor;
static uint32_t OverInkPencilPending;

bool overink_macos_install_pencil(void) {
    if (![NSThread isMainThread] || OverInkPencilMonitor != nil) {
        return false;
    }
    // NSEventMaskChangeMode, also when building against an older SDK.
    const NSEventMask changeMode = 1ULL << 38;
    OverInkPencilMonitor = [NSEvent addLocalMonitorForEventsMatchingMask:changeMode
        handler:^NSEvent *(NSEvent *event) {
            if (OverInkPencilPending < UINT32_MAX) {
                OverInkPencilPending++;
            }
            return event;
        }];
    return OverInkPencilMonitor != nil;
}

uint32_t overink_macos_take_pencil(void) {
    if (![NSThread isMainThread]) {
        return 0;
    }
    uint32_t pending = OverInkPencilPending;
    OverInkPencilPending = 0;
    return pending;
}

void overink_macos_uninstall_pencil(void) {
    if ([NSThread isMainThread] && OverInkPencilMonitor != nil) {
        [NSEvent removeMonitor:OverInkPencilMonitor];
        OverInkPencilMonitor = nil;
        OverInkPencilPending = 0;
    }
}

// SDL invalidates each window's cursor rect when the picker or screenshot
// changes the cursor. External views supply the replacement rect themselves.
static BOOL OverInkOverlayCrosshair = NO;

void overink_macos_overlay_crosshair(bool crosshair) {
    if ([NSThread isMainThread]) {
        OverInkOverlayCrosshair = crosshair;
    }
}

// SDL attaches its input listener to external Cocoa windows and views. Supply
// the first-click and tracking behavior it normally installs on its own view.
@interface OverInkOverlayView : NSView
- (void)clearOverlayTracking;
@end

@implementation OverInkOverlayView {
    NSTrackingArea *_overlayTracking;
}

- (BOOL)acceptsFirstMouse:(NSEvent *)event {
    return YES;
}

- (void)rightMouseDown:(NSEvent *)event {
    [self.nextResponder rightMouseDown:event];
}

- (void)resetCursorRects {
    [super resetCursorRects];
    [self addCursorRect:self.bounds cursor:OverInkOverlayCrosshair
        ? NSCursor.crosshairCursor : NSCursor.arrowCursor];
}

- (void)clearOverlayTracking {
    if (_overlayTracking != nil) {
        [self removeTrackingArea:_overlayTracking];
        _overlayTracking = nil;
    }
}

- (void)updateTrackingAreas {
    [super updateTrackingAreas];
    [self clearOverlayTracking];
    if (self.nextResponder != nil) {
        _overlayTracking = [[NSTrackingArea alloc] initWithRect:NSZeroRect
            options:NSTrackingMouseEnteredAndExited | NSTrackingActiveAlways | NSTrackingInVisibleRect
            owner:self.nextResponder userInfo:nil];
        [self addTrackingArea:_overlayTracking];
    }
}
@end

@interface OverInkOverlayPanel : NSPanel
@property NSSize gripSize;
@end

@implementation OverInkOverlayPanel
- (BOOL)canBecomeKeyWindow {
    return YES;
}

- (BOOL)canBecomeMainWindow {
    return NO;
}

- (void)setStyleMask:(NSWindowStyleMask)mask {
    // SDL can update border/resizable bits after creating the native window.
    [super setStyleMask:mask | NSWindowStyleMaskNonactivatingPanel];
}

- (void)sendEvent:(NSEvent *)event {
    if (event.type == NSEventTypeLeftMouseDown && self.gripSize.height > 0
        && event.subtype != NSEventSubtypeTabletPoint
        && (event.modifierFlags & NSEventModifierFlagControl) == 0) {
        NSRect content = self.contentView.frame;
        NSRect grip = NSMakeRect(NSMinX(content), NSMaxY(content) - self.gripSize.height,
            self.gripSize.width, self.gripSize.height);
        if (NSPointInRect(event.locationInWindow, grip)) {
            [self performWindowDragWithEvent:event];
            return;
        }
    }
    [super sendEvent:event];
}
@end

uint32_t overink_macos_create_overlay(int32_t width, int32_t height, uint64_t flags,
                                    float grip_width, float grip_height) {
    if (![NSThread isMainThread] || width <= 0 || height <= 0) {
        return 0;
    }
    NSRect rect = NSMakeRect(0, 0, width, height);
    OverInkOverlayPanel *panel;
    NSWindowStyleMask style = NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel;
    if (grip_height <= 0) {
        style |= NSWindowStyleMaskResizable;
    }
    @try {
        panel = [[OverInkOverlayPanel alloc]
            initWithContentRect:rect
            styleMask:style
            backing:NSBackingStoreBuffered defer:NO];
    } @catch (NSException *exception) {
        return 0;
    }
    if (panel == nil) {
        return 0;
    }
    panel.gripSize = NSMakeSize(grip_width, grip_height);
    panel.releasedWhenClosed = NO;
    panel.hidesOnDeactivate = NO;
    panel.colorSpace = NSColorSpace.sRGBColorSpace;
    panel.tabbingMode = NSWindowTabbingModeDisallowed;
    NSWindowCollectionBehavior behavior = NSWindowCollectionBehaviorCanJoinAllSpaces
        | NSWindowCollectionBehaviorFullScreenAuxiliary | NSWindowCollectionBehaviorIgnoresCycle;
    if ([NSProcessInfo.processInfo isOperatingSystemAtLeastVersion:(NSOperatingSystemVersion){13, 0, 0}]) {
        // NSWindowCollectionBehaviorCanJoinAllApplications, including when
        // building with a macOS 11 SDK that predates Stage Manager.
        const NSWindowCollectionBehavior canJoinAllApplications = 1UL << 18;
        behavior |= canJoinAllApplications;
    }
    panel.collectionBehavior = behavior;
    [panel center];
    OverInkOverlayView *view = [[OverInkOverlayView alloc] initWithFrame:rect];
    panel.contentView = view;

    uint32_t props = SDL_CreateProperties();
    SDL_Window *window = NULL;
    if (props != 0) {
        if (SDL_SetPointerProperty(props, SDL_PROP_WINDOW_CREATE_COCOA_WINDOW_POINTER, (__bridge void *)panel)
            && SDL_SetNumberProperty(props, SDL_PROP_WINDOW_CREATE_WIDTH_NUMBER, width)
            && SDL_SetNumberProperty(props, SDL_PROP_WINDOW_CREATE_HEIGHT_NUMBER, height)
            && SDL_SetNumberProperty(props, SDL_PROP_WINDOW_CREATE_FLAGS_NUMBER, (int64_t)flags)
            && SDL_SetStringProperty(props, SDL_PROP_WINDOW_CREATE_TITLE_STRING,
                                     grip_height > 0 ? "OverInk" : "OverInk - canvas")) {
            window = SDL_CreateWindowWithProperties(props);
        }
        SDL_DestroyProperties(props);
    }
    if (window == NULL) {
        [panel close];
        return 0;
    }
    uint32_t id = SDL_GetWindowID(window);
    if (id == 0) {
        [view clearOverlayTracking];
        SDL_DestroyWindow(window);
        [panel close];
        return 0;
    }
    // SDL infers this flag from the style of the external Cocoa panel.
    SDL_SetWindowBordered(window, false);
    [view updateTrackingAreas];
    return id;
}

bool overink_macos_raise_overlay(uint32_t window_id, bool keyboard) {
    if (![NSThread isMainThread]) {
        return false;
    }
    NSWindow *panel = OverInkCocoaWindow(SDL_GetWindowFromID(window_id));
    if (![panel isKindOfClass:OverInkOverlayPanel.class]) {
        return false;
    }
    if (panel.isVisible) {
        [panel orderFrontRegardless];
        if (keyboard && !panel.isKeyWindow) {
            [panel makeKeyWindow];
        }
    }
    return true;
}

void overink_macos_order_toolbar(uint32_t canvas_id, uint32_t toolbar_id) {
    if (![NSThread isMainThread]) {
        return;
    }
    NSWindow *canvas = OverInkCocoaWindow(SDL_GetWindowFromID(canvas_id));
    NSWindow *toolbar = OverInkCocoaWindow(SDL_GetWindowFromID(toolbar_id));
    if (canvas == nil || toolbar == nil || !toolbar.isVisible) {
        return;
    }
    NSInteger level = canvas.level;
    if (level < NSIntegerMax) {
        ++level;
    }
    if (toolbar.level != level) {
        toolbar.level = level;
    }
    [toolbar orderWindow:NSWindowAbove relativeTo:canvas.windowNumber];
}

bool overink_macos_destroy_overlay(uint32_t window_id) {
    if (![NSThread isMainThread]) {
        return false;
    }
    SDL_Window *window = SDL_GetWindowFromID(window_id);
    NSWindow *panel = OverInkCocoaWindow(window);
    if (![panel isKindOfClass:OverInkOverlayPanel.class]) {
        return false;
    }
    // Detach SDL's listener first. SDL does not close an externally supplied
    // window, so keep the panel alive here until AppKit closes it.
    NSView *view = panel.contentView;
    if ([view isKindOfClass:OverInkOverlayView.class]) {
        [(OverInkOverlayView *)view clearOverlayTracking];
    }
    SDL_DestroyWindow(window);
    [panel close];
    return true;
}

// Available starting with macOS 27; declare for older build SDKs while
// checking at runtime so macOS 11–26 continue to use their original path.
@interface NSTouch (OverInkDirectTouch27)
- (NSPoint)locationInView:(NSView *)view;
@end

typedef struct {
    uint64_t finger_id;
    SDL_EventType type;
    float x;
    float y;
} OverInkSample;

@interface OverInkDirectTouchRecognizer : NSGestureRecognizer
- (instancetype)initWithWindowID:(uint32_t)windowID;
@end

@implementation OverInkDirectTouchRecognizer {
    uint32_t _windowID;
    uint64_t _nextFinger;
    NSMutableDictionary<id<NSCopying>, NSNumber *> *_fingerIDs;
    NSMutableData *_pending;
    NSPoint _lastLocation;
}

- (instancetype)initWithWindowID:(uint32_t)windowID {
    self = [super initWithTarget:nil action:NULL];
    if (self != nil) {
        _windowID = windowID;
        _nextFinger = 0;
        _fingerIDs = [[NSMutableDictionary alloc] init];
        _pending = [[NSMutableData alloc] init];
        self.allowedTouchTypes = NSTouchTypeMaskDirect;
        self.target = self;
        self.action = @selector(publishTouches:);
    }
    return self;
}

- (void)collect:(NSEvent *)event phase:(NSTouchPhase)phase type:(SDL_EventType)type {
    NSView *view = self.view;
    if (view == nil) {
        return;
    }
    NSRect bounds = view.bounds;
    if (bounds.size.width <= 0 || bounds.size.height <= 0) {
        return;
    }
    bool ending = type == SDL_EVENT_FINGER_UP || type == SDL_EVENT_FINGER_CANCELED;
    for (NSTouch *touch in [event touchesMatchingPhase:phase inView:view]) {
        if (touch.type != NSTouchTypeDirect) {
            continue;
        }
        id<NSCopying> identity = touch.identity;
        if (identity == nil) {
            continue;
        }
        NSNumber *finger = _fingerIDs[identity];
        bool starting = type == SDL_EVENT_FINGER_DOWN;
        if (starting ? finger != nil || _fingerIDs.count >= 16 : finger == nil) {
            continue;
        }
        // AppKit direct-touch coordinates are in view points, not SDL pixels.
        NSPoint point = [touch respondsToSelector:@selector(locationInView:)]
            ? [touch locationInView:view] : NSMakePoint(NAN, NAN);
        float x = (float)((point.x - bounds.origin.x) / bounds.size.width);
        float y = (float)((view.isFlipped
            ? point.y - bounds.origin.y
            : NSMaxY(bounds) - point.y) / bounds.size.height);
        SDL_EventType sampleType = type;
        if (isfinite(x) && isfinite(y)) {
            _lastLocation = point;
        } else if (ending) {
            // End the SDL contact even if AppKit has lost its final position.
            sampleType = SDL_EVENT_FINGER_CANCELED;
            x = y = 0.0f;
        } else {
            continue;
        }
        if (starting) {
            finger = @(++_nextFinger);
            _fingerIDs[identity] = finger;
        }
        OverInkSample sample = {finger.unsignedLongLongValue, sampleType, x, y};
        [_pending appendBytes:&sample length:sizeof(sample)];
        if (ending) {
            [_fingerIDs removeObjectForKey:identity];
        }
    }
}

- (void)publishTouches:(NSGestureRecognizer *)recognizer {
    (void)recognizer;
    // Queue typed finger events on the SDL thread. AppKit objects never
    // leave the recognizer and a closed panel cannot send stale events.
    if (!SDL_IsMainThread() || !(SDL_WasInit(SDL_INIT_VIDEO) & SDL_INIT_VIDEO)
        || SDL_GetWindowFromID(_windowID) == NULL) {
        [_pending setLength:0];
        return;
    }
    NSUInteger count = _pending.length / sizeof(OverInkSample);
    for (NSUInteger i = 0; i < count; ++i) {
        OverInkSample sample;
        [_pending getBytes:&sample range:NSMakeRange(i * sizeof(sample), sizeof(sample))];
        SDL_Event event = {0};
        event.tfinger = (SDL_TouchFingerEvent){
            .type = sample.type,
            .windowID = _windowID,
            // SDL does not associate this synthetic device with an indirect touchpad.
            .touchID = UINT64_C(0x4f56455200000000) | _windowID,
            .fingerID = sample.finger_id,
            .x = sample.x,
            .y = sample.y,
            .pressure = 1.0f,
        };
        SDL_PushEvent(&event);
    }
    [_pending setLength:0];
}

- (void)advanceState {
    // End a gesture when its final finger is lifted; never monopolize
    // the view with a recognizer stuck in Began/Changed.
    if (_fingerIDs.count == 0) {
        self.state = NSGestureRecognizerStateEnded;
    } else if (self.state == NSGestureRecognizerStatePossible) {
        self.state = NSGestureRecognizerStateBegan;
    } else {
        self.state = NSGestureRecognizerStateChanged;
    }
    // A second motion can occur while already in Changed. Deliver every
    // queued sample even if AppKit doesn't emit a new state transition.
    if (_pending.length != 0) {
        [self publishTouches:self];
    }
}

- (void)touchesBeganWithEvent:(NSEvent *)event {
    [self collect:event phase:NSTouchPhaseBegan type:SDL_EVENT_FINGER_DOWN];
    if (_pending.length != 0) {
        [self advanceState];
    }
}

- (void)touchesMovedWithEvent:(NSEvent *)event {
    [self collect:event phase:NSTouchPhaseMoved type:SDL_EVENT_FINGER_MOTION];
    if (_pending.length != 0) {
        [self advanceState];
    }
}

- (void)touchesEndedWithEvent:(NSEvent *)event {
    [self collect:event phase:NSTouchPhaseEnded type:SDL_EVENT_FINGER_UP];
    if (_pending.length != 0) {
        [self advanceState];
    }
}

- (void)touchesCancelledWithEvent:(NSEvent *)event {
    [self collect:event phase:NSTouchPhaseCancelled type:SDL_EVENT_FINGER_CANCELED];
    if (_pending.length != 0) {
        [self publishTouches:self];
    }
    self.state = NSGestureRecognizerStateCancelled;
}

- (NSPoint)locationInView:(NSView *)view {
    NSView *ownView = self.view;
    if (view == nil || ownView == nil || view == ownView) {
        return _lastLocation;
    }
    return [ownView convertPoint:_lastLocation toView:view];
}

- (void)reset {
    [super reset];
    [_fingerIDs removeAllObjects];
    [_pending setLength:0];
    _lastLocation = NSZeroPoint;
}
@end

static char OverInkDirectTouchKey;

int32_t overink_macos_install_touch(uint32_t window_id) {
    // This entry point is safe for any scalar ID, including off-main-thread
    // callers. Cocoa and SDL window access must remain on the AppKit thread.
    if (![NSThread isMainThread]) {
        return -1;
    }
    if ([NSProcessInfo.processInfo isOperatingSystemAtLeastVersion:(NSOperatingSystemVersion){27, 0, 0}]) {
        SDL_Window *window = SDL_GetWindowFromID(window_id);
        if (window == NULL) {
            return -1;
        }
        NSWindow *nsWindow = OverInkCocoaWindow(window);
        NSView *view = nsWindow.contentView;
        if (view == nil) {
            return -1;
        }
        if (objc_getAssociatedObject(nsWindow, &OverInkDirectTouchKey) != nil) {
            return 1;
        }
        OverInkDirectTouchRecognizer *recognizer =
            [[OverInkDirectTouchRecognizer alloc] initWithWindowID:window_id];
        if (recognizer == nil) {
            return -1;
        }
        [view addGestureRecognizer:recognizer];
        objc_setAssociatedObject(nsWindow, &OverInkDirectTouchKey, recognizer,
                                 OBJC_ASSOCIATION_RETAIN_NONATOMIC);
        return 1;
    }
    return 0; // macOS 11–26: preserve SDL's existing input behavior.
}

void overink_macos_uninstall_touch(uint32_t window_id) {
    if (![NSThread isMainThread]) {
        return;
    }
    NSWindow *nsWindow = OverInkCocoaWindow(SDL_GetWindowFromID(window_id));
    if (nsWindow == nil) {
        return;
    }
    NSGestureRecognizer *recognizer =
        objc_getAssociatedObject(nsWindow, &OverInkDirectTouchKey);
    if (recognizer != nil) {
        [recognizer.view removeGestureRecognizer:recognizer];
        objc_setAssociatedObject(nsWindow, &OverInkDirectTouchKey, nil,
                                 OBJC_ASSOCIATION_ASSIGN);
    }
}
