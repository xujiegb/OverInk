// CI-only AppKit harness. pencil-bridge.inc is extracted verbatim from
// the checked-out master source, or has only its event mask replaced for
// the documented ApplicationDefined positive control.
#import <AppKit/AppKit.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include "pencil-bridge.inc"

int main(void) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
        [NSApp finishLaunching];
        NSWindow *window = [[NSWindow alloc]
            initWithContentRect:NSMakeRect(100, 100, 480, 320)
            styleMask:NSWindowStyleMaskTitled backing:NSBackingStoreBuffered defer:NO];
        [window makeKeyAndOrderFront:nil];
        if (!overink_macos_install_pencil()) {
            fprintf(stderr, "BRIDGE_INSTALL_FAILED\n");
            return 2;
        }
        NSEventType type = NSEventTypeApplicationDefined;
#ifndef OVERINK_CONTROL
        // Experimental only: Apple documents no public ChangeMode constructor.
        type = (NSEventType)38;
#endif
        NSEvent *event = nil;
        @try {
            event = [NSEvent otherEventWithType:type location:NSZeroPoint
                modifierFlags:0 timestamp:NSProcessInfo.processInfo.systemUptime
                windowNumber:window.windowNumber context:nil subtype:0 data1:0 data2:0];
        } @catch (NSException *exception) {
            fprintf(stderr, "EVENT_CONSTRUCTOR_REJECTED %s\n", exception.reason.UTF8String);
        }
        if (event == nil || event.type != type) {
            overink_macos_uninstall_pencil();
#ifdef OVERINK_CONTROL
            return 3;
#else
            puts("CHANGE_MODE_UNSUPPORTED: cannot synthesize a real Sidecar gesture");
            return 77;
#endif
        }
        [NSApp postEvent:event atStart:NO];
        NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:2.0];
        uint32_t count = 0;
        while ([deadline timeIntervalSinceNow] > 0 && count == 0) {
            @autoreleasepool {
                NSEvent *next = [NSApp nextEventMatchingMask:NSEventMaskAny
                    untilDate:[NSDate dateWithTimeIntervalSinceNow:0.05]
                    inMode:NSDefaultRunLoopMode dequeue:YES];
                if (next != nil) {
                    printf("APPKIT_EVENT type=%lu\n", (unsigned long)next.type);
                    [NSApp sendEvent:next];
                }
                count += overink_macos_take_pencil();
            }
        }
        uint32_t drained = overink_macos_take_pencil();
        overink_macos_uninstall_pencil();
        printf("BRIDGE_RESULT type=%lu count=%u drained=%u key=%d active=%d\n",
               (unsigned long)type, count, drained, window.isKeyWindow, NSApp.isActive);
        return count == 1 && drained == 0 ? 0 : 4;
    }
}
