// CI-only native Windows Ink injector. No SDL_PushEvent or SendInput fallback.
#define WIN32_LEAN_AND_MEAN
#define _WIN32_WINNT 0x0A00
#include <windows.h>
#include <stdio.h>
#include <string.h>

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

// Wait for an actual hit, not merely a successfully created HWND. Avoid
// forcing foreground focus: the nonactivating case is part of the probe.
static BOOL target_point(HWND window, POINT *pos)
{
    for (unsigned attempt = 0; attempt < 40; ++attempt) {
        RECT rect;
        if (!GetClientRect(window, &rect)) return FALSE;
        POINT center = {(rect.right - rect.left) / 2, (rect.bottom - rect.top) / 2};
        if (!ClientToScreen(window, &center)) return FALSE;
        HWND hit = WindowFromPoint(center);
        HWND root = hit ? GetAncestor(hit, GA_ROOT) : NULL;
        if (attempt == 0 || attempt == 39 || root == window) {
            DWORD pid = 0;
            wchar_t cls[128] = L"";
            if (hit) {
                GetWindowThreadProcessId(hit, &pid);
                GetClassNameW(hit, cls, ARRAYSIZE(cls));
            }
            RECT bounds = {0};
            GetWindowRect(window, &bounds);
            printf("TARGET attempt=%u foreground=%d hit=%d visible=%d iconic=%d dpi=%u screen=(%ld,%ld) rect=(%ld,%ld,%ld,%ld) hit_pid=%lu hit_class=%ls\n",
                   attempt, GetForegroundWindow() == window, root == window,
                   IsWindowVisible(window), IsIconic(window), GetDpiForWindow(window),
                   center.x, center.y, bounds.left, bounds.top, bounds.right, bounds.bottom,
                   (unsigned long)pid, cls);
            fflush(stdout);
        }
        if (root == window) {
            *pos = center;
            return TRUE;
        }
        Sleep(50);
    }
    return FALSE;
}

int main(int argc, char **argv)
{
    BOOL warm = argc > 1 && strcmp(argv[1], "warm") == 0;
    BOOL dpi = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    printf("INJECTOR warm=%d dpi_context_set=%d virtual=(%d,%d,%d,%d)\n",
           warm, dpi, GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN),
           GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN));
    HWND window = FindWindowW(NULL, L"OverInk CI pen probe");
    POINT pos;
    if (!window || !target_point(window, &pos)) {
        fprintf(stderr, "TARGET_NOT_HIT: injection skipped; not an SDL failure\n");
        return 5;
    }
    // The documented injection coordinate space is relative to the virtual screen.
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
    if (warm && ok) Sleep(600);
    for (int i = 0; ok && i < 2; ++i) {
        ok = packet(device, pos, hover | POINTER_FLAG_SECONDBUTTON, TRUE, FALSE)
          && packet(device, pos, hover, FALSE, FALSE);
    }
    // Remove the pointer from range before destroying the synthetic device.
    if (ok) ok = packet(device, pos, POINTER_FLAG_UPDATE, FALSE, FALSE);
    DestroySyntheticPointerDevice(device);
    return ok ? 0 : 4;
}
