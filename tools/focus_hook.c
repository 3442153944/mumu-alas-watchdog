// 焦点保护 DLL（v5）。
//
// 两种拦截方式：
//   1) 全局 CBT Hook：StartCbtGuard 由看门狗进程调用，系统会在窗口激活/聚焦时回调，
//      只拦 MuMu / Alas 自己的窗口，其它窗口一律放行；
//   2) IAT Hook：只在被显式注入的 MuMu 进程里给 user32 的焦点 API 打补丁。
//      v4 的问题是“只要加载进来就改宿主 IAT”，而全局 CBT Hook 会把这个 DLL 注入到
//      桌面上所有 GUI 进程（explorer/Taskmgr/随便什么程序），于是整个桌面都被改了；
//      Hook 一撤、DLL 被卸载，宿主 IAT 里还留着失效指针，紧接着就是 0xc0000005 崩溃。
//      v5 只在宿主是 MuMu 进程时才打补丁，其它进程只提供 CBT 回调。
//
// 保护开关：DLL 同目录下的 focus_guard.on 存在时才拦截。

#include <windows.h>
#include <string.h>
#include <wchar.h>

static WCHAR g_dir[MAX_PATH] = {0};
static WCHAR g_guard_path[MAX_PATH] = {0};
static WCHAR g_log_path[MAX_PATH] = {0};
static HMODULE g_module = NULL;
static HHOOK g_cbt_hook = NULL;
static BOOL g_is_target_host = FALSE;

typedef BOOL (WINAPI *PFN_SetForegroundWindow)(HWND);
typedef BOOL (WINAPI *PFN_BringWindowToTop)(HWND);
typedef HWND (WINAPI *PFN_SetActiveWindow)(HWND);
typedef BOOL (WINAPI *PFN_ShowWindow)(HWND, int);
typedef BOOL (WINAPI *PFN_SetWindowPos)(HWND, HWND, int, int, int, int, UINT);
typedef HWND (WINAPI *PFN_SetFocus)(HWND);
typedef FARPROC (WINAPI *PFN_GetProcAddress)(HMODULE, LPCSTR);

static PFN_SetForegroundWindow real_SetForegroundWindow = NULL;
static PFN_BringWindowToTop    real_BringWindowToTop = NULL;
static PFN_SetActiveWindow     real_SetActiveWindow = NULL;
static PFN_ShowWindow          real_ShowWindow = NULL;
static PFN_SetWindowPos        real_SetWindowPos = NULL;
static PFN_SetFocus            real_SetFocus = NULL;
static PFN_GetProcAddress      real_GetProcAddress = NULL;
static volatile LONG g_blocked = 0;

// 按窗口判断是否属于要拦的目标：同一窗口连续调用时走缓存，避免每帧都 OpenProcess。
static HWND g_cache_window = NULL;
static BOOL g_cache_match = FALSE;

static void init_paths(HMODULE module) {
    if (GetModuleFileNameW(module, g_dir, MAX_PATH) == 0) return;
    WCHAR *slash = wcsrchr(g_dir, L'\\');
    if (slash) *slash = 0;
    wsprintfW(g_guard_path, L"%s\\focus_guard.on", g_dir);
    wsprintfW(g_log_path, L"%s\\focus-hook.log", g_dir);
}

static void log_line(const char *text) {
    if (g_log_path[0] == 0) return;
    HANDLE file = CreateFileW(g_log_path, FILE_APPEND_DATA,
                              FILE_SHARE_READ | FILE_SHARE_WRITE, NULL,
                              OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
    if (file == INVALID_HANDLE_VALUE) return;
    char buffer[256] = {0};
    int length = wsprintfA(buffer, "pid=%lu %s\r\n", GetCurrentProcessId(), text);
    DWORD written = 0;
    WriteFile(file, buffer, (DWORD)length, &written, NULL);
    CloseHandle(file);
}

static BOOL guard_on(void) {
    return g_guard_path[0] != 0 &&
           GetFileAttributesW(g_guard_path) != INVALID_FILE_ATTRIBUTES;
}

// 宿主进程是不是我们真正要注入的 MuMu 进程（只有它们才需要改 IAT）。
static BOOL current_process_is_target(void) {
    WCHAR path[MAX_PATH] = {0};
    DWORD size = MAX_PATH;
    if (!QueryFullProcessImageNameW(GetCurrentProcess(), 0, path, &size)) return FALSE;
    WCHAR *name = wcsrchr(path, L'\\');
    name = name ? name + 1 : path;
    return _wcsicmp(name, L"MuMuNxMain.exe") == 0 ||
           _wcsicmp(name, L"MuMuNxDevice.exe") == 0;
}

static BOOL is_target_window(HWND window) {
    if (window == NULL) return FALSE;
    if (window == g_cache_window) return g_cache_match;
    BOOL match = FALSE;
    HWND root = GetAncestor(window, GA_ROOT);
    DWORD pid = 0;
    GetWindowThreadProcessId(root, &pid);
    if (pid != 0) {
        HANDLE process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
        if (process != NULL) {
            WCHAR path[MAX_PATH] = {0};
            DWORD size = MAX_PATH;
            if (QueryFullProcessImageNameW(process, 0, path, &size)) {
                WCHAR *name = wcsrchr(path, L'\\');
                name = name ? name + 1 : path;
                match = _wcsicmp(name, L"MuMuNxMain.exe") == 0 ||
                        _wcsicmp(name, L"MuMuNxDevice.exe") == 0 ||
                        _wcsicmp(name, L"alas.exe") == 0 ||
                        _wcsicmp(name, L"electron.exe") == 0;
            }
            CloseHandle(process);
        }
    }
    g_cache_window = window;
    g_cache_match = match;
    return match;
}

// 只拦目标窗口；目标进程以外的窗口（包括托盘菜单、控制台）一律放行。
static BOOL should_block(HWND window) {
    if (!guard_on()) return FALSE;
    return is_target_window(window);
}

static void log_blocked(const char *api);

static LRESULT CALLBACK CbtProc(int code, WPARAM wParam, LPARAM lParam) {
    if (code == HCBT_ACTIVATE || code == HCBT_SETFOCUS) {
        HWND window = (HWND)wParam;
        if (should_block(window)) {
            log_blocked(code == HCBT_ACTIVATE ? "CBT_ACTIVATE" : "CBT_SETFOCUS");
            return 1;
        }
    }
    return CallNextHookEx(g_cbt_hook, code, wParam, lParam);
}

__declspec(dllexport) BOOL WINAPI StartCbtGuard(void) {
    if (g_cbt_hook != NULL) return TRUE;
    g_cbt_hook = SetWindowsHookExW(WH_CBT, CbtProc, g_module, 0);
    log_line(g_cbt_hook ? "CBT hook installed" : "CBT hook install failed");
    return g_cbt_hook != NULL;
}

__declspec(dllexport) void WINAPI StopCbtGuard(void) {
    if (g_cbt_hook != NULL) {
        UnhookWindowsHookEx(g_cbt_hook);
        g_cbt_hook = NULL;
        log_line("CBT hook removed");
    }
}

static void log_blocked(const char *api) {
    LONG count = InterlockedIncrement(&g_blocked);
    if (count <= 20) {
        char text[160] = {0};
        wsprintfA(text, "blocked %s (count=%ld)", api, count);
        log_line(text);
    }
}

static BOOL WINAPI Hook_SetForegroundWindow(HWND window) {
    if (should_block(window)) { log_blocked("SetForegroundWindow"); return FALSE; }
    return real_SetForegroundWindow ? real_SetForegroundWindow(window) : FALSE;
}

static BOOL WINAPI Hook_BringWindowToTop(HWND window) {
    if (should_block(window)) { log_blocked("BringWindowToTop"); return FALSE; }
    return real_BringWindowToTop ? real_BringWindowToTop(window) : FALSE;
}

static HWND WINAPI Hook_SetActiveWindow(HWND window) {
    if (should_block(window)) { log_blocked("SetActiveWindow"); return NULL; }
    return real_SetActiveWindow ? real_SetActiveWindow(window) : NULL;
}

static BOOL WINAPI Hook_ShowWindow(HWND window, int command) {
    if (should_block(window) &&
        (command == SW_SHOW || command == SW_SHOWNORMAL ||
         command == SW_SHOWDEFAULT || command == SW_RESTORE)) {
        log_blocked("ShowWindow");
        return real_ShowWindow ? real_ShowWindow(window, SW_SHOWMINNOACTIVE) : FALSE;
    }
    return real_ShowWindow ? real_ShowWindow(window, command) : FALSE;
}

static BOOL WINAPI Hook_SetWindowPos(HWND window, HWND insert_after, int x, int y,
                                     int width, int height, UINT flags);
static HWND WINAPI Hook_SetFocus(HWND window);

static FARPROC WINAPI Hook_GetProcAddress(HMODULE module, LPCSTR name) {
    if (name != NULL) {
        if (_stricmp(name, "SetForegroundWindow") == 0)
            return (FARPROC)Hook_SetForegroundWindow;
        if (_stricmp(name, "BringWindowToTop") == 0)
            return (FARPROC)Hook_BringWindowToTop;
        if (_stricmp(name, "SetActiveWindow") == 0)
            return (FARPROC)Hook_SetActiveWindow;
        if (_stricmp(name, "ShowWindow") == 0)
            return (FARPROC)Hook_ShowWindow;
        if (_stricmp(name, "SetWindowPos") == 0)
            return (FARPROC)Hook_SetWindowPos;
        if (_stricmp(name, "SetFocus") == 0)
            return (FARPROC)Hook_SetFocus;
    }
    return real_GetProcAddress ? real_GetProcAddress(module, name) : NULL;
}

static BOOL WINAPI Hook_SetWindowPos(HWND window, HWND insert_after, int x, int y,
                                     int width, int height, UINT flags) {
    if (should_block(window) && (flags & SWP_SHOWWINDOW)) {
        log_blocked("SetWindowPos");
        flags |= SWP_NOACTIVATE;
    }
    return real_SetWindowPos
               ? real_SetWindowPos(window, insert_after, x, y, width, height, flags)
               : FALSE;
}

static HWND WINAPI Hook_SetFocus(HWND window) {
    if (should_block(window)) {
        log_blocked("SetFocus");
        return NULL;
    }
    return real_SetFocus ? real_SetFocus(window) : NULL;
}

typedef struct {
    const char *dll;
    const char *name;
    void **real_slot;
    void *hook;
} HookEntry;

static void patch_iat(HMODULE module) {
    HookEntry entries[] = {
        { "user32.dll", "SetForegroundWindow", (void **)&real_SetForegroundWindow, (void *)Hook_SetForegroundWindow },
        { "user32.dll", "BringWindowToTop",    (void **)&real_BringWindowToTop,    (void *)Hook_BringWindowToTop },
        { "user32.dll", "SetActiveWindow",     (void **)&real_SetActiveWindow,     (void *)Hook_SetActiveWindow },
        { "user32.dll", "ShowWindow",          (void **)&real_ShowWindow,          (void *)Hook_ShowWindow },
        { "user32.dll", "SetWindowPos",        (void **)&real_SetWindowPos,        (void *)Hook_SetWindowPos },
        { "user32.dll", "SetFocus",            (void **)&real_SetFocus,            (void *)Hook_SetFocus },
        { "kernel32.dll", "GetProcAddress",    (void **)&real_GetProcAddress,      (void *)Hook_GetProcAddress },
    };
    int patched = 0;

    BYTE *base = (BYTE *)module;
    IMAGE_DOS_HEADER *dos = (IMAGE_DOS_HEADER *)base;
    if (dos->e_magic != IMAGE_DOS_SIGNATURE) return;
    IMAGE_NT_HEADERS *nt = (IMAGE_NT_HEADERS *)(base + dos->e_lfanew);
    if (nt->Signature != IMAGE_NT_SIGNATURE) return;

    IMAGE_DATA_DIRECTORY directory =
        nt->OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_IMPORT];
    if (directory.VirtualAddress == 0) return;

    IMAGE_IMPORT_DESCRIPTOR *descriptor =
        (IMAGE_IMPORT_DESCRIPTOR *)(base + directory.VirtualAddress);

    for (; descriptor->Name != 0; descriptor++) {
        const char *dll_name = (const char *)(base + descriptor->Name);

        IMAGE_THUNK_DATA *original =
            (IMAGE_THUNK_DATA *)(base + (descriptor->OriginalFirstThunk
                                             ? descriptor->OriginalFirstThunk
                                             : descriptor->FirstThunk));
        IMAGE_THUNK_DATA *iat = (IMAGE_THUNK_DATA *)(base + descriptor->FirstThunk);
        for (; original->u1.Function != 0; original++, iat++) {
            if (original->u1.Ordinal & IMAGE_ORDINAL_FLAG) continue;
            IMAGE_IMPORT_BY_NAME *import =
                (IMAGE_IMPORT_BY_NAME *)(base + original->u1.AddressOfData);
            const char *name = (const char *)import->Name;
            for (int i = 0; i < (int)(sizeof(entries) / sizeof(entries[0])); i++) {
                if (_stricmp(dll_name, entries[i].dll) != 0 ||
                    _stricmp(name, entries[i].name) != 0) {
                    continue;
                }
                DWORD old_protect = 0;
                if (VirtualProtect(&iat->u1.Function, sizeof(void *),
                                   PAGE_READWRITE, &old_protect)) {
                    if (*entries[i].real_slot == NULL) {
                        *entries[i].real_slot = (void *)iat->u1.Function;
                    }
                    iat->u1.Function = (ULONG_PTR)entries[i].hook;
                    VirtualProtect(&iat->u1.Function, sizeof(void *),
                                   old_protect, &old_protect);
                    patched++;
                }
                break;
            }
        }
    }

    char text[128] = {0};
    wsprintfA(text, "IAT patched functions=%d guard=%d", patched, guard_on() ? 1 : 0);
    log_line(text);
}

BOOL WINAPI DllMain(HINSTANCE module, DWORD reason, LPVOID reserved) {
    (void)reserved;
    if (reason == DLL_PROCESS_ATTACH) {
        DisableThreadLibraryCalls(module);
        g_module = module;
        init_paths(module);
        // 只有被显式注入的 MuMu 进程才改 IAT；
        // 被全局 CBT Hook 带进 explorer / Taskmgr / 控制台等进程时只提供服务，不动宿主的 IAT。
        g_is_target_host = current_process_is_target();
        if (g_is_target_host) {
            log_line("focus_hook attached (target process, IAT hook)");
            patch_iat(GetModuleHandleW(NULL));
        }
    }
    return TRUE;
}