// CI-only observer of messages actually dispatched to the SDL test window.
// Subclass on its own UI thread and forward every message unchanged.
#define WIN32_LEAN_AND_MEAN
#define _WIN32_WINNT 0x0A00
#include <windows.h>
#include <commctrl.h>
#include <stdio.h>

static LRESULT CALLBACK observe(HWND window, UINT message, WPARAM wparam,
                                LPARAM lparam, UINT_PTR id, DWORD_PTR data)
{
    (void)data;
    if (message == WM_POINTERDOWN || message == WM_POINTERUP ||
        message == WM_POINTERUPDATE || message == WM_POINTERENTER ||
        message == WM_POINTERLEAVE || message == WM_POINTERCAPTURECHANGED) {
        DWORD previous = GetLastError();
        UINT32 pointer = GET_POINTERID_WPARAM(wparam);
        POINTER_PEN_INFO pen = {0};
        BOOL ok = GetPointerPenInfo(pointer, &pen);
        DWORD error = ok ? 0 : GetLastError();
        printf("WIN32_POINTER msg=0x%04x id=%u pen_ok=%d error=%lu flags=0x%08lx pen_flags=0x%08lx barrel=%d frame=%u tick=%lu\n",
               message, pointer, ok, (unsigned long)error,
               (unsigned long)pen.pointerInfo.pointerFlags,
               (unsigned long)pen.penFlags,
               !!(pen.penFlags & PEN_FLAG_BARREL), pen.pointerInfo.frameId,
               (unsigned long)GetMessageTime());
        fflush(stdout);
        SetLastError(previous);
    } else if (message == WM_NCDESTROY) {
        RemoveWindowSubclass(window, observe, id);
    }
    return DefSubclassProc(window, message, wparam, lparam);
}

// Scalar-only entry point; reject any foreign process or UI thread.
int overink_ci_trace_attach(void)
{
    HWND window = FindWindowW(NULL, L"OverInk CI pen probe");
    DWORD process = 0;
    if (!window || GetWindowThreadProcessId(window, &process) != GetCurrentThreadId()
        || process != GetCurrentProcessId()) {
        fprintf(stderr, "WIN32_TRACE_TARGET_UNAVAILABLE\n");
        return 0;
    }
    BOOL ok = SetWindowSubclass(window, observe, 1, 0);
    printf("WIN32_TRACE_ATTACH ok=%d error=%lu\n", ok, ok ? 0UL : GetLastError());
    fflush(stdout);
    return ok != FALSE;
}
