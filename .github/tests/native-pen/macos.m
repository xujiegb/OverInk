// Compiled into the disposable CI copy of the AppKit bridge.
bool overink_ci_post_pencil(void) {
    __auto_type event = [NSEvent otherEventWithType:NSEventTypeApplicationDefined
        location:NSZeroPoint modifierFlags:0 timestamp:NSProcessInfo.processInfo.systemUptime
        windowNumber:0 context:nil subtype:116 data1:0 data2:0];
    if (!event) return false;
    [NSApp postEvent:event atStart:NO];
    return true;
}
