//! Win32 API 封装：进程枚举、路径、存活判断、内存/句柄统计、控制台附着、启动时间。

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, TimeZone};
use windows_sys::Win32::Foundation::{
    BOOL, CloseHandle, FILETIME, FreeLibrary, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Console::{AttachConsole, GetConsoleWindow, ATTACH_PARENT_PROCESS};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Memory::{
    VirtualAllocEx, VirtualFreeEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
};
use windows_sys::Win32::System::Diagnostics::Debug::WriteProcessMemory;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
};
use windows_sys::Win32::System::Threading::{
    CreateRemoteThread, GetCurrentProcess, GetExitCodeThread, GetProcessHandleCount,
    GetProcessTimes, IsWow64Process, OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Shell::{IsUserAnAdmin, ShellExecuteW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, IsWindowVisible, MessageBoxW, ShowWindow, MB_ICONERROR,
    MB_OK, SW_MINIMIZE, SW_SHOWMINIMIZED, SW_SHOWNORMAL,
};

const SYNCHRONIZE: u32 = 0x0010_0000;
const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
const PROCESS_VM_READ: u32 = 0x0010;

#[derive(Debug, Clone)]
pub struct ProcessEntry {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
}

/// Toolhelp32 枚举全部进程。
pub fn list_processes() -> Vec<ProcessEntry> {
    let mut result = Vec::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return result;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snapshot, &mut entry) != 0;
        while ok {
            let name_end = entry
                .szExeFile
                .iter()
                .position(|ch| *ch == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..name_end]);
            result.push(ProcessEntry {
                pid: entry.th32ProcessID,
                ppid: entry.th32ParentProcessID,
                name,
            });
            ok = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    result
}

/// 查询进程可执行文件完整路径。
pub fn proc_exe(pid: u32) -> Option<PathBuf> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buffer = vec![0u16; 32768];
        let mut size = buffer.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut size) != 0;
        CloseHandle(handle);
        if !ok {
            return None;
        }
        buffer.truncate(size as usize);
        let path = OsString::from_wide(&buffer);
        Some(PathBuf::from(path))
    }
}

pub fn is_pid_alive(pid: u32) -> bool {
    unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            return false;
        }
        let wait = windows_sys::Win32::System::Threading::WaitForSingleObject(handle, 0);
        CloseHandle(handle);
        wait == WAIT_TIMEOUT
    }
}

pub fn attach_parent_console() -> bool {
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS) != 0 }
}

pub fn console_available() -> bool {
    unsafe { !GetConsoleWindow().is_null() }
}

/// 当前进程 (前台内存/工作集字节, 私有内存字节)。
pub fn self_memory() -> (u64, u64) {
    unsafe { memory_from_handle(GetCurrentProcess()).unwrap_or((0, 0)) }
}

fn memory_from_handle(handle: HANDLE) -> Option<(u64, u64)> {
    if handle.is_null() {
        return None;
    }
    unsafe {
        let mut counters: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let ok = GetProcessMemoryInfo(handle, &mut counters, counters.cb) != 0;
        if !ok {
            return None;
        }
        Some((counters.WorkingSetSize as u64, counters.PagefileUsage as u64))
    }
}

pub fn process_memory(pid: u32) -> Option<(u64, u64)> {
    unsafe {
        let mut handle = OpenProcess(
            PROCESS_QUERY_INFORMATION | PROCESS_VM_READ,
            0,
            pid,
        );
        if handle.is_null() {
            handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        }
        if handle.is_null() {
            return None;
        }
        let result = memory_from_handle(handle);
        CloseHandle(handle);
        result
    }
}

/// 当前进程句柄数。
pub fn self_handle_count() -> u32 {
    unsafe {
        let mut count: u32 = 0;
        if GetProcessHandleCount(GetCurrentProcess(), &mut count) != 0 {
            count
        } else {
            0
        }
    }
}

fn filetime_ticks(value: FILETIME) -> u64 {
    ((value.dwHighDateTime as u64) << 32) | value.dwLowDateTime as u64
}

/// 当前进程累计 CPU 时间（秒，kernel + user）。
pub fn self_cpu_seconds() -> Option<f64> {
    unsafe {
        let mut creation: FILETIME = std::mem::zeroed();
        let mut exit: FILETIME = std::mem::zeroed();
        let mut kernel: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        let ok = GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        ) != 0;
        if !ok {
            return None;
        }
        let ticks = filetime_ticks(kernel) + filetime_ticks(user);
        Some(ticks as f64 / 10_000_000.0)
    }
}

/// 进程创建时间（本地时间）。
pub fn proc_create_time(pid: u32) -> Option<DateTime<Local>> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut creation: FILETIME = std::mem::zeroed();
        let mut exit: FILETIME = std::mem::zeroed();
        let mut kernel: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        let ok = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) != 0;
        CloseHandle(handle);
        if !ok {
            return None;
        }
        let ticks = ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64;
        if ticks == 0 {
            return None;
        }
        let seconds = (ticks as i64 - 116_444_736_000_000_000) / 10_000_000;
        Local.timestamp_opt(seconds, 0).single()
    }
}

/// 进程 PID 的父进程号（从快照中查）。
pub fn parent_pid(pid: u32) -> Option<u32> {
    list_processes()
        .into_iter()
        .find(|entry| entry.pid == pid)
        .map(|entry| entry.ppid)
}

/// 等待子进程退出（带超时，超时则终止进程树）。
pub fn wait_with_timeout(pid: u32, timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if !is_pid_alive(pid) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            let _ = crate::util::taskkill_tree(pid);
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn wide_text(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 当前进程是否拥有管理员令牌。
pub fn is_admin() -> bool {
    unsafe { IsUserAnAdmin() != 0 }
}

pub fn show_error(message: &str) {
    let title = wide_text("MuMu + Alas 看门狗");
    let text = wide_text(message);
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

/// 按 Windows 命令行规则给参数加引号。
fn quote_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    if !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut quoted = String::from("\"");
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => {
                backslashes += 1;
                quoted.push('\\');
            }
            '"' => {
                for _ in 0..(backslashes + 1) {
                    quoted.push('\\');
                }
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                backslashes = 0;
                quoted.push(ch);
            }
        }
    }
    for _ in 0..backslashes {
        quoted.push('\\');
    }
    quoted.push('"');
    quoted
}

/// 用 ShellExecuteW 以当前用户打开程序（等同 Explorer 双击快捷方式）。
/// 不继承 CREATE_NO_WINDOW/DETACHED_PROCESS，GUI 程序能正常创建窗口和 mainnx 连接。
pub fn shell_execute(
    exe: &std::path::Path,
    params: &[String],
    cwd: Option<&std::path::Path>,
) -> Result<(), String> {
    shell_execute_with_show(exe, params, cwd, SW_SHOWNORMAL)
}

/// 同 shell_execute，但子进程窗口以“最小化”启动，避免抢前台。
pub fn shell_execute_minimized(
    exe: &std::path::Path,
    params: &[String],
    cwd: Option<&std::path::Path>,
) -> Result<(), String> {
    shell_execute_with_show(exe, params, cwd, SW_SHOWMINIMIZED)
}

fn shell_execute_with_show(
    exe: &std::path::Path,
    params: &[String],
    cwd: Option<&std::path::Path>,
    show_cmd: i32,
) -> Result<(), String> {
    let operation = wide_text("open");
    let exe_wide = wide_text(&exe.to_string_lossy());
    let joined = params
        .iter()
        .map(|arg| quote_arg(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let params_wide = wide_text(&joined);
    let cwd_wide = cwd.map(|dir| wide_text(&dir.to_string_lossy()));
    let code = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            exe_wide.as_ptr(),
            params_wide.as_ptr(),
            cwd_wide
                .as_ref()
                .map(|dir| dir.as_ptr())
                .unwrap_or(std::ptr::null()),
            show_cmd,
        ) as isize
    };
    if code > 32 {
        Ok(())
    } else {
        Err(format!(
            "ShellExecute 启动失败（返回 {code}，{}）",
            std::io::Error::last_os_error()
        ))
    }
}

/// 把指定进程的所有可见顶层窗口最小化。
/// MuMu/Electron 会忽略 CREATE/SW_SHOWMINIMIZED，启动后需要再 ShowWindow(SW_MINIMIZE)。
pub fn minimize_process_windows(pid: u32) -> usize {
    struct Ctx {
        pid: u32,
        count: usize,
    }
    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam as *mut Ctx);
        let mut window_pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut window_pid);
        if window_pid == ctx.pid && IsWindowVisible(hwnd) != 0 {
            ShowWindow(hwnd, SW_MINIMIZE);
            ctx.count += 1;
        }
        1
    }
    let mut ctx = Ctx { pid, count: 0 };
    unsafe {
        EnumWindows(Some(callback), &mut ctx as *mut Ctx as LPARAM);
    }
    ctx.count
}

/// 窗口可能比进程晚几秒才创建：在 timeout 内重试，直到至少最小化一个窗口。
pub fn minimize_process_windows_retry(pid: u32, timeout: Duration) -> usize {
    let deadline = Instant::now() + timeout;
    loop {
        let count = minimize_process_windows(pid);
        if count > 0 || Instant::now() >= deadline {
            return count;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// 按进程名（可能有多个残留实例）持续重试，直到至少最小化一个可见窗口。
pub fn minimize_windows_for_process_name(name: &str, timeout: Duration) -> usize {
    let deadline = Instant::now() + timeout;
    loop {
        let mut count = 0usize;
        for entry in list_processes() {
            if entry.name.eq_ignore_ascii_case(name) {
                count += minimize_process_windows(entry.pid);
            }
        }
        if count > 0 || Instant::now() >= deadline {
            return count;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// 远程注入 DLL：OpenProcess + VirtualAllocEx + WriteProcessMemory + CreateRemoteThread(LoadLibraryW)。
pub fn inject_dll(pid: u32, dll: &std::path::Path) -> Result<(), String> {
    if !dll.is_file() {
        return Err(format!("找不到要注入的 DLL: {}", dll.display()));
    }
    let dll_text = dll.to_string_lossy().to_string();

    unsafe {
        let process = OpenProcess(0x1F0FFF, 0, pid);
        if process.is_null() {
            return Err(format!(
                "OpenProcess 失败: {}｜{}",
                std::io::Error::last_os_error(),
                inject_failure_hint(pid)
            ));
        }
        let mut remote: *mut std::ffi::c_void = std::ptr::null_mut();
        let result = (|| -> Result<(), String> {
            let utf16: Vec<u16> = dll_text.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes_len = utf16.len() * 2;
            remote = VirtualAllocEx(
                process,
                std::ptr::null(),
                bytes_len,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            );
            if remote.is_null() {
                return Err(format!(
                    "VirtualAllocEx 失败: {}｜{}",
                    std::io::Error::last_os_error(),
                    inject_failure_hint(pid)
                ));
            }
            let mut written = 0usize;
            if WriteProcessMemory(
                process,
                remote,
                utf16.as_ptr() as *const std::ffi::c_void,
                bytes_len,
                &mut written,
            ) == 0
            {
                return Err(format!(
                    "WriteProcessMemory 失败: {}｜{}",
                    std::io::Error::last_os_error(),
                    inject_failure_hint(pid)
                ));
            }

            let kernel_name = wide_text("kernel32.dll");
            let kernel = GetModuleHandleW(kernel_name.as_ptr());
            if kernel.is_null() {
                return Err("GetModuleHandleW(kernel32) 失败".to_string());
            }
            let load_library = GetProcAddress(kernel, b"LoadLibraryW\0".as_ptr());
            let Some(load_library) = load_library else {
                return Err("GetProcAddress(LoadLibraryW) 失败".to_string());
            };
            let start: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32 =
                std::mem::transmute(load_library);
            let mut thread_id = 0u32;
            let thread = CreateRemoteThread(
                process,
                std::ptr::null(),
                0,
                Some(start),
                remote,
                0,
                &mut thread_id,
            );
            if thread.is_null() {
                return Err(format!(
                    "CreateRemoteThread 失败: {}｜{}",
                    std::io::Error::last_os_error(),
                    inject_failure_hint(pid)
                ));
            }
            let waited = WaitForSingleObject(thread, 10000);
            let mut exit_code = 0u32;
            let code_ok = GetExitCodeThread(thread, &mut exit_code) != 0;
            CloseHandle(thread);
            if waited == WAIT_TIMEOUT {
                return Err(format!(
                    "远程 LoadLibraryW 超过 10 秒未返回（目标可能在自己的 DllMain 里死锁）｜{}",
                    inject_failure_hint(pid)
                ));
            }
            if code_ok && exit_code == 0 {
                return Err(format!(
                    "远程 LoadLibraryW 返回 0（目标拒绝加载该 DLL）｜{}",
                    inject_failure_hint(pid)
                ));
            }
            Ok(())
        })();
        // 失败路径同样要释放远程内存，否则每 300ms 重试一次就会在目标进程里漏一块。
        if !remote.is_null() {
            VirtualFreeEx(process, remote, 0, MEM_RELEASE);
        }
        CloseHandle(process);
        result
    }
}

/// 目标进程是否 32 位（WOW64）；无法查询时返回 None。
pub fn is_wow64_process(pid: u32) -> Option<bool> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut wow64: BOOL = 0;
        let ok = IsWow64Process(handle, &mut wow64) != 0;
        CloseHandle(handle);
        if ok {
            Some(wow64 != 0)
        } else {
            None
        }
    }
}

/// 注入失败时给出一句可以定位原因的判断：进程退出 / 位数不匹配 / 权限或保护。
pub fn inject_failure_hint(pid: u32) -> String {
    if !is_pid_alive(pid) {
        return "目标进程已退出或正在退出（PID 可能已被其它进程复用）".to_string();
    }
    let target_wow64 = is_wow64_process(pid);
    let self_wow64 = is_wow64_process(std::process::id());
    match (target_wow64, self_wow64) {
        (Some(true), Some(false)) => {
            "目标是 32 位（WOW64）进程，64 位看门狗传入的 LoadLibraryW 地址在其中无效".to_string()
        }
        (Some(false), Some(true)) => {
            "看门狗自身是 32 位进程，无法向 64 位目标注入".to_string()
        }
        (Some(_), Some(_)) => {
            "目标与看门狗位数一致；多半是无法读取/创建远程线程（受保护进程或已进入退出流程）"
                .to_string()
        }
        _ => "无法读取目标进程位数（权限不足或受保护）".to_string(),
    }
}

/// 加载 DLL，返回模块句柄（isize）。
pub fn load_library(path: &std::path::Path) -> Result<isize, String> {
    let wide = wide_text(&path.to_string_lossy());
    let handle = unsafe { LoadLibraryW(wide.as_ptr()) };
    if handle.is_null() {
        Err(std::io::Error::last_os_error().to_string())
    } else {
        Ok(handle as isize)
    }
}

/// 从已加载模块取导出函数地址。
pub fn proc_address(module: isize, name: &str) -> Option<isize> {
    let name = std::ffi::CString::new(name).ok()?;
    let address = unsafe {
        GetProcAddress(module as *mut std::ffi::c_void, name.as_ptr() as *const u8)
    };
    address.map(|function| function as isize)
}

/// 释放 LoadLibrary 加载的模块。
pub fn free_library(module: isize) {
    if module != 0 {
        unsafe {
            FreeLibrary(module as *mut std::ffi::c_void);
        }
    }
}

/// 用 UAC 重新启动自己（runas），成功表示已交给系统提权。
pub fn relaunch_as_admin(args: &[String]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|err| format!("找不到当前程序: {err}"))?;
    let params = args.iter().map(|arg| quote_arg(arg)).collect::<Vec<_>>().join(" ");
    let operation = wide_text("runas");
    let exe_wide = wide_text(&exe.to_string_lossy());
    let params_wide = wide_text(&params);
    let cwd_wide = std::env::current_dir()
        .ok()
        .map(|dir| wide_text(&dir.to_string_lossy()));
    let code = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            exe_wide.as_ptr(),
            params_wide.as_ptr(),
            cwd_wide
                .as_ref()
                .map(|dir| dir.as_ptr())
                .unwrap_or(std::ptr::null()),
            SW_SHOWNORMAL,
        ) as isize
    };
    if code > 32 {
        Ok(())
    } else {
        Err(format!(
            "申请管理员权限失败（ShellExecute 返回 {code}，{}）",
            std::io::Error::last_os_error()
        ))
    }
}
