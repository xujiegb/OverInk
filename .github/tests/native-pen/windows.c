// Exercise Windows Ink with one frame in flight so WM_POINTERUPDATE can't
// coalesce a press and release before SDL reads the first packet.
#define WIN32_LEAN_AND_MEAN
#define _WIN32_WINNT 0x0A00
#include <limits.h>
#include <stdio.h>
#include <windows.h>

static POINT target(void)
{
    int left = GetSystemMetrics(SM_XVIRTUALSCREEN);
    int top = GetSystemMetrics(SM_YVIRTUALSCREEN);
    int width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
    int height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
    HWND last_hit = NULL;
    for (unsigned attempt = 0; attempt < 60; ++attempt) {
        HWND window = FindWindowW(NULL, L"OverInk native pen CI");
        RECT rect;
        if (window && GetClientRect(window, &rect)) {
            if (attempt > 0 && attempt % 10 == 0) {
                unsigned corner = attempt / 10 - 1;
                int x = left + (corner & 1 ? width - rect.right - 16 : 16);
                int y = top + (corner & 2 ? height - rect.bottom - 16 : 16);
                SetWindowPos(window, HWND_TOPMOST, x, y, 0, 0, SWP_NOSIZE | SWP_SHOWWINDOW);
                SetForegroundWindow(window);
            } else {
                POINT point = { rect.right / 2, rect.bottom / 2 };
                if (ClientToScreen(window, &point)) {
                    last_hit = WindowFromPoint(point);
                    if (GetAncestor(last_hit, GA_ROOT) == window) {
                        printf("Hit SDL window at %ld,%ld\n", point.x, point.y);
                        fflush(stdout);
                        point.x -= left;
                        point.y -= top;
                        return point;
                    }
                }
            }
        }
        Sleep(50);
    }
    wchar_t window_class[128] = L"";
    if (last_hit) GetClassNameW(last_hit, window_class, ARRAYSIZE(window_class));
    fprintf(stderr, "Could not hit the SDL window. Last native window class: %ls\n", window_class);
    return (POINT){ LONG_MIN, LONG_MIN };
}

int main(void)
{
    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    POINT point = target();
    if (point.x == LONG_MIN) return 77;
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
