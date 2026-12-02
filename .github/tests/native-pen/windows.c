// Exercise Windows Ink with one frame in flight so WM_POINTERUPDATE can't
// coalesce a press and release before SDL reads the first packet.
#define WIN32_LEAN_AND_MEAN
#define _WIN32_WINNT 0x0A00
#include <limits.h>
#include <stdio.h>
#include <windows.h>

static POINT target(void)
{
    for (unsigned attempt = 0; attempt < 60; ++attempt) {
        HWND window = FindWindowW(NULL, L"OverInk native pen CI");
        if (window && attempt % 10 == 0) {
            SetWindowPos(window, HWND_TOPMOST, 0, 0, 0, 0,
                         SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        RECT rect;
        if (window && GetClientRect(window, &rect)) {
            POINT point = { rect.right / 2, rect.bottom / 2 };
            if (ClientToScreen(window, &point)
                && GetAncestor(WindowFromPoint(point), GA_ROOT) == window) {
                printf("Hit SDL window at %ld,%ld\n", point.x, point.y);
                point.x -= GetSystemMetrics(SM_XVIRTUALSCREEN);
                point.y -= GetSystemMetrics(SM_YVIRTUALSCREEN);
                return point;
            }
        }
        Sleep(50);
    }
    fprintf(stderr, "The test SDL window is not the native hit target\n");
    return (POINT){ LONG_MIN, LONG_MIN };
}

int main(void)
{
    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    POINT point = target();
    if (point.x == LONG_MIN) return 1;
    HSYNTHETICPOINTERDEVICE device = CreateSyntheticPointerDevice(PT_PEN, 1, POINTER_FEEDBACK_NONE);
    if (!device) {
        fprintf(stderr, "CreateSyntheticPointerDevice failed: %lu\n", GetLastError());
        return 2;
    }
    POINTER_TYPE_INFO packet = {0};
    packet.type = PT_PEN;
    packet.penInfo.pointerInfo.pointerType = PT_PEN;
    packet.penInfo.pointerInfo.pointerId = 1;
    packet.penInfo.pointerInfo.ptPixelLocation = point;
    int status = 0;
    for (int command; (command = getchar()) != EOF;) {
        packet.penInfo.pointerInfo.pointerFlags = POINTER_FLAG_UPDATE;
        if (command != 'q') packet.penInfo.pointerInfo.pointerFlags |= POINTER_FLAG_INRANGE;
        if (command == 'd') packet.penInfo.pointerInfo.pointerFlags |= POINTER_FLAG_SECONDBUTTON;
        packet.penInfo.penFlags = command == 'd' ? PEN_FLAG_BARREL : PEN_FLAG_NONE;
        if (!InjectSyntheticPointerInput(device, &packet, 1)) {
            fprintf(stderr, "InjectSyntheticPointerInput(%c) failed: %lu\n", command, GetLastError());
            status = 3;
            break;
        }
        if (command == 'q') break;
        Sleep(16);
    }
    DestroySyntheticPointerDevice(device);
    return status;
}
