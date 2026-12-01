// CI-only native Windows Ink injector. No SDL_PushEvent or SendInput fallback.
#define WIN32_LEAN_AND_MEAN
#define _WIN32_WINNT 0x0A00
#include <windows.h>
#include <stdio.h>

static BOOL packet(HSYNTHETICPOINTERDEVICE device, POINT pos,
                   POINTER_FLAGS flags, BOOL barrel, BOOL contact)
{
    POINTER_TYPE_INFO info = {0};
    info.type = PT_PEN;
    info.penInfo.pointerInfo.pointerType = PT_PEN;
    info.penInfo.pointerInfo.pointerId = 1;
    info.penInfo.pointerInfo.pointerFlags = flags;
    info.penInfo.pointerInfo.ptPixelLocation = pos;
    info.penInfo.penFlags = barrel ? PEN_FLAG_BARREL : PEN_FLAG_NONE;
    info.penInfo.penMask = PEN_MASK_PRESSURE;
    info.penInfo.pressure = contact ? 512 : 0;
    BOOL ok = InjectSyntheticPointerInput(device, &info, 1);
    DWORD error = ok ? 0 : GetLastError();
    printf("INJECT flags=%08lx barrel=%d contact=%d ok=%d error=%lu\n",
           (unsigned long)flags, barrel, contact, ok, (unsigned long)error);
    fflush(stdout);
    Sleep(65);
    return ok;
}

int main(void)
{
    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    HWND window = FindWindowW(NULL, L"OverInk CI pen probe");
    RECT rect;
    if (!window || !GetClientRect(window, &rect)) {
        fprintf(stderr, "TARGET_WINDOW_UNAVAILABLE error=%lu\n", GetLastError());
        return 2;
    }
    POINT pos = {(rect.right - rect.left) / 2, (rect.bottom - rect.top) / 2};
    if (!ClientToScreen(window, &pos)) return 2;
    // InjectSyntheticPointerInput uses virtual-screen-relative pixel coordinates.
    HWND hit = WindowFromPoint(pos);
    printf("TARGET foreground=%d hit=%d screen=(%ld,%ld)\n",
           GetForegroundWindow() == window, hit == window, pos.x, pos.y);
    pos.x -= GetSystemMetrics(SM_XVIRTUALSCREEN);
    pos.y -= GetSystemMetrics(SM_YVIRTUALSCREEN);

    HSYNTHETICPOINTERDEVICE device =
        CreateSyntheticPointerDevice(PT_PEN, 1, POINTER_FEEDBACK_NONE);
    if (!device) {
        fprintf(stderr, "CREATE_DEVICE_FAILED error=%lu\n", GetLastError());
        return 3;
    }
    const POINTER_FLAGS hover = POINTER_FLAG_INRANGE | POINTER_FLAG_UPDATE;
    BOOL ok = packet(device, pos, hover, FALSE, FALSE);
    for (int i = 0; ok && i < 2; ++i) {
        ok = packet(device, pos, hover | POINTER_FLAG_SECONDBUTTON, TRUE, FALSE)
          && packet(device, pos, hover, FALSE, FALSE);
    }
    // Remove the pointer from range before destroying the synthetic device.
    if (ok) ok = packet(device, pos, POINTER_FLAG_UPDATE, FALSE, FALSE);
    DestroySyntheticPointerDevice(device);
    return ok ? 0 : 4;
}
