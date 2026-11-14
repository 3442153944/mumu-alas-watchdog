//! 焦点策略：minimize / hide_window / hook 三种模式。
//!
//! - minimize：UI 就绪后直接用 Win32 `SW_SHOWMINNOACTIVE` 最小化；
//! - hide_window：调用 `MuMuManager control hide_window` 隐藏 MuMu 窗口；
//! - hook：注入 focus_hook.dll，保护期内 Hook 掉 SetForegroundWindow 等焦点 API，
//!   UI 就绪后删除保护开关并最小化。

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::win32;

pub const TARGET_NAMES: &[&str] = &[
    "MuMuNxMain.exe",
    "MuMuNxDevice.exe",
    "MuMuManager.exe",
];

const INJECT_INTERVAL: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusMode {
    Minimize,
    HideWindow,
    Hook,
}

impl FocusMode {
    pub fn from_config(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "hide_window" | "hide-window" | "hide" => Self::HideWindow,
            "hook" | "inject" => Self::Hook,
            _ => Self::Minimize,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minimize => "minimize",
            Self::HideWindow => "hide_window",
            Self::Hook => "hook",
        }
    }
}

pub struct FocusGuard {
    mode: FocusMode,
    stop: Option<Arc<AtomicBool>>,
    thread: Option<JoinHandle<()>>,
    guard_file: Option<PathBuf>,
    injected: Arc<AtomicUsize>,
    cbt_module: isize,
    cbt_stop: Option<unsafe extern "system" fn()>,
}

impl FocusGuard {
    pub fn start(mode: FocusMode, hook_dll: PathBuf) -> Self {
        let injected = Arc::new(AtomicUsize::new(0));
        if mode != FocusMode::Hook {
            return Self {
                mode,
                stop: None,
                thread: None,
                guard_file: None,
                injected,
                cbt_module: 0,
                cbt_stop: None,
            };
        }

        let guard_file = hook_dll
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("focus_guard.on");
        if let Err(err) = fs::write(&guard_file, b"1") {
            log::warn!("[焦点] 写保护开关失败: {err}");
        }
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread_dll = hook_dll.clone();
        let thread_injected = injected.clone();
        let thread = thread::spawn(move || {
            run_hook_worker(thread_stop, thread_dll, thread_injected);
        });

        // 全局 CBT Hook：HCBT_ACTIVATE/HCBT_SETFOCUS 在系统层拦激活，
        // 不依赖具体是哪个进程调用焦点 API。
        let (cbt_module, cbt_stop) = start_cbt_hook(&hook_dll);

        // 尽快把 Hook 注入当前已存在的 MuMu 主进程，再继续轮询实例进程。
        let mut set = HashSet::new();
        inject_targets(&hook_dll, &mut set, &injected);
        log::info!(
            "[焦点] hook 模式已启动，DLL={}，开关={}",
            hook_dll.display(),
            guard_file.display()
        );
        Self {
            mode,
            stop: Some(stop),
            thread: Some(thread),
            guard_file: Some(guard_file),
            injected,
            cbt_module,
            cbt_stop,
        }
    }

    /// UI 就绪后调用：停止 Hook、关闭保护开关、无激活最小化。
    pub fn finish(mut self) {
        self.stop_worker();
        // 给 Unhook 后的在途 CBT 回调一点退出时间，再做无激活最小化。
        std::thread::sleep(Duration::from_millis(200));
        let names: &[&str] = if self.mode == FocusMode::HideWindow {
            &[]
        } else {
            TARGET_NAMES
        };
        let mut minimized = 0;
        for name in names {
            minimized += win32::minimize_windows_for_process_name(name, Duration::from_secs(3));
        }
        log::info!(
            "[焦点] 模式={}，已注入 Hook {} 个进程，最小化 {} 个窗口",
            self.mode.as_str(),
            self.injected.load(Ordering::SeqCst),
            minimized
        );
    }

    fn stop_worker(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::SeqCst);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(stop_hook) = self.cbt_stop.take() {
            unsafe {
                stop_hook();
            }
        }
        if self.cbt_module != 0 {
            // 不在进程存活期间 FreeLibrary 全局 Hook DLL：
            // Unhook 后可能仍有在途回调，立即卸载会导致 watchdog 崩溃。
            self.cbt_module = 0;
        }
        if let Some(path) = self.guard_file.take() {
            let _ = fs::remove_file(path);
        }
    }
}

impl Drop for FocusGuard {
    fn drop(&mut self) {
        self.stop_worker();
    }
}

fn start_cbt_hook(path: &Path) -> (isize, Option<unsafe extern "system" fn()>) {
    let module = match win32::load_library(path) {
        Ok(module) => module,
        Err(err) => {
            log::warn!("[焦点] 加载 CBT Hook DLL 失败: {err}");
            return (0, None);
        }
    };
    let Some(start_address) = win32::proc_address(module, "StartCbtGuard") else {
        log::warn!("[焦点] DLL 缺少 StartCbtGuard 导出");
        win32::free_library(module);
        return (0, None);
    };
    let start: unsafe extern "system" fn() -> i32 = unsafe { std::mem::transmute(start_address) };
    let installed = unsafe { start() } != 0;
    if !installed {
        log::warn!("[焦点] 全局 CBT Hook 安装失败，回落到 IAT Hook");
        win32::free_library(module);
        return (0, None);
    }
    let stop = win32::proc_address(module, "StopCbtGuard").map(|address| {
        unsafe { std::mem::transmute::<isize, unsafe extern "system" fn()>(address) }
    });
    log::info!("[焦点] 全局 CBT Hook 已安装");
    (module, stop)
}

fn run_hook_worker(stop: Arc<AtomicBool>, dll: PathBuf, injected: Arc<AtomicUsize>) {
    let mut injected_pids = HashSet::new();
    let mut warned_pids = HashSet::new();
    while !stop.load(Ordering::SeqCst) {
        inject_targets_with(&dll, &mut injected_pids, &mut warned_pids, &injected);
        thread::sleep(INJECT_INTERVAL);
    }
}

fn inject_targets(dll: &Path, injected: &mut HashSet<u32>, count: &AtomicUsize) {
    let mut warned = HashSet::new();
    inject_targets_with(dll, injected, &mut warned, count);
}

fn inject_targets_with(
    dll: &Path,
    injected: &mut HashSet<u32>,
    warned: &mut HashSet<u32>,
    count: &AtomicUsize,
) {
    for name in TARGET_NAMES {
        for pid in select_target_pids(name) {
            if injected.contains(&pid) {
                continue;
            }
            match win32::inject_dll(pid, dll) {
                Ok(()) => {
                    injected.insert(pid);
                    count.fetch_add(1, Ordering::SeqCst);
                    log::info!("[焦点] 已注入 Hook: {} pid={pid}", name);
                }
                Err(err) => {
                    if warned.insert(pid) {
                        log::warn!("[焦点] 注入失败 {name} pid={pid}: {err}");
                    }
                }
            }
        }
    }
}

/// MuMuNxMain 有大量历史残留，只注入最新的一个；其余进程名全部注入。
fn select_target_pids(name: &str) -> Vec<u32> {
    let entries = win32::list_processes();
    if name.eq_ignore_ascii_case("MuMuNxMain.exe") {
        return entries
            .iter()
            .filter(|entry| entry.name.eq_ignore_ascii_case(name))
            .max_by_key(|entry| win32::proc_create_time(entry.pid))
            .map(|entry| vec![entry.pid])
            .unwrap_or_default();
    }
    entries
        .iter()
        .filter(|entry| entry.name.eq_ignore_ascii_case(name))
        .map(|entry| entry.pid)
        .collect()
}
