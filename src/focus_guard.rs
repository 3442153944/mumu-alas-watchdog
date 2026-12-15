//! 焦点策略：minimize / hide_window / hook 三种模式。
//!
//! - minimize：UI 就绪后直接用 Win32 `SW_SHOWMINNOACTIVE` 最小化；
//! - hide_window：调用 `MuMuManager control hide_window` 隐藏 MuMu 窗口；
//! - hook：注入 focus_hook.dll，保护期内 Hook 掉 SetForegroundWindow 等焦点 API，
//!   UI 就绪后删除保护开关并最小化。
//!
//! hook 模式一定要能自己收场：DLL 装不上、注入连续失败或保护时间过长时，
//! 会立刻撤掉全局保护开关（focus_guard.on）并改用 Win32 最小化——等效手动点最小化，
//! 避免“拦截没生效，桌面焦点却被锁死”。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::win32;

/// 只处理窗口进程，避免干扰短生命周期的 MuMuManager 控制命令。
pub const TARGET_NAMES: &[&str] = &["MuMuNxMain.exe", "MuMuNxDevice.exe"];

const INJECT_INTERVAL: Duration = Duration::from_millis(300);
/// 同一 PID 连续注入失败多少次，判定为“注入确实不可用”。
const INJECT_FAIL_LIMIT: u32 = 8;
/// hook 保护最长存活时间。重启流程卡住时不能一直劫持桌面焦点。
const GUARD_MAX_ARMED: Duration = Duration::from_secs(150);
/// 降级为最小化后的复查间隔：MuMu 会自己弹回来，需要持续压下去。
const MINIMIZE_INTERVAL: Duration = Duration::from_millis(500);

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
    owner_ok: Arc<AtomicBool>,
    degraded: Arc<AtomicBool>,
    cbt_module: isize,
    cbt_stop: Option<unsafe extern "system" fn()>,
}

impl FocusGuard {
    pub fn start(mode: FocusMode, hook_dll: PathBuf) -> Self {
        let injected = Arc::new(AtomicUsize::new(0));
        let owner_ok = Arc::new(AtomicBool::new(false));
        let degraded = Arc::new(AtomicBool::new(false));
        if mode != FocusMode::Hook {
            return Self {
                mode,
                stop: None,
                thread: None,
                guard_file: None,
                injected,
                owner_ok,
                degraded,
                cbt_module: 0,
                cbt_stop: None,
            };
        }

        let guard_file = hook_dll
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("focus_guard.on");

        // 先确认 DLL 与全局 CBT Hook 能用；装不上就别写保护开关，直接走最小化。
        let (cbt_module, cbt_stop, cbt_ok) = start_cbt_hook(&hook_dll);
        let mut armed = false;
        if cbt_ok {
            match fs::write(&guard_file, b"1") {
                Ok(()) => armed = true,
                Err(err) => log::warn!("[焦点] 写保护开关失败，改用 win32 最小化: {err}"),
            }
        }
        if !armed {
            degraded.store(true, Ordering::SeqCst);
            let _ = fs::remove_file(&guard_file);
            log::warn!(
                "[焦点] Hook 保护不可用（DLL/CBT Hook 未就绪），改用 win32 最小化方案（等效手动点最小化）"
            );
        }

        let stop = Arc::new(AtomicBool::new(false));
        // 先同步注入一次已存在的 MuMu 进程，再把注入记录交给轮询线程，
        // 避免同一个 PID 被重复 LoadLibrary（重复计数、日志也会重复）。
        let mut injected_pids = HashSet::new();
        let mut failures = HashMap::new();
        if armed {
            inject_targets(
                &hook_dll,
                &mut injected_pids,
                &owner_ok,
                &mut failures,
                &injected,
            );
        }

        let thread_stop = stop.clone();
        let thread_dll = hook_dll.clone();
        let thread_injected = injected.clone();
        let thread_owner_ok = owner_ok.clone();
        let thread_degraded = degraded.clone();
        let thread_guard_file = if armed { Some(guard_file.clone()) } else { None };
        let thread = thread::spawn(move || {
            run_guard_worker(
                thread_stop,
                thread_dll,
                thread_guard_file,
                thread_injected,
                thread_owner_ok,
                thread_degraded,
                injected_pids,
                failures,
            );
        });

        if armed {
            log::info!(
                "[焦点] hook 模式已启动，DLL={}，开关={}，保护上限={} 秒",
                hook_dll.display(),
                guard_file.display(),
                GUARD_MAX_ARMED.as_secs()
            );
        } else {
            log::warn!(
                "[焦点] hook 模式未武装（保护开关未建立），当前策略=win32 最小化，DLL={}",
                hook_dll.display()
            );
        }
        Self {
            mode,
            stop: Some(stop),
            thread: Some(thread),
            guard_file: Some(guard_file),
            injected,
            owner_ok,
            degraded,
            cbt_module,
            cbt_stop,
        }
    }

    /// 保护是否已经降级为 Win32 最小化。
    pub fn degraded(&self) -> bool {
        self.degraded.load(Ordering::SeqCst)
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
        if self.degraded() {
            log::warn!(
                "[焦点] 模式={}（Hook 已降级为 win32 最小化），已注入 Hook {} 个进程（MuMu 主进程保护={}），最小化 {} 个窗口",
                self.mode.as_str(),
                self.injected.load(Ordering::SeqCst),
                if self.owner_ok.load(Ordering::SeqCst) { "已生效" } else { "未生效" },
                minimized
            );
        } else {
            log::info!(
                "[焦点] 模式={}，已注入 Hook {} 个进程（MuMu 主进程保护={}），最小化 {} 个窗口",
                self.mode.as_str(),
                self.injected.load(Ordering::SeqCst),
                if self.owner_ok.load(Ordering::SeqCst) { "已生效" } else { "未生效" },
                minimized
            );
        }
    }

    pub(crate) fn fallback_to_minimize(&mut self) {
        if self.mode == FocusMode::Hook {
            self.stop_worker();
            self.degraded.store(true, Ordering::SeqCst);
            self.mode = FocusMode::Minimize;
            log::warn!("[焦点] 启动命令失败且未检测到实例，已停止 Hook，本轮改用 Win32 最小化");
        }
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

fn start_cbt_hook(path: &Path) -> (isize, Option<unsafe extern "system" fn()>, bool) {
    let module = match win32::load_library(path) {
        Ok(module) => module,
        Err(err) => {
            log::warn!("[焦点] 加载 CBT Hook DLL 失败: {err}");
            return (0, None, false);
        }
    };
    let Some(start_address) = win32::proc_address(module, "StartCbtGuard") else {
        log::warn!("[焦点] DLL 缺少 StartCbtGuard 导出");
        win32::free_library(module);
        return (0, None, false);
    };
    let start: unsafe extern "system" fn() -> i32 = unsafe { std::mem::transmute(start_address) };
    let installed = unsafe { start() } != 0;
    if !installed {
        log::warn!("[焦点] 全局 CBT Hook 安装失败");
        win32::free_library(module);
        return (0, None, false);
    }
    let stop = win32::proc_address(module, "StopCbtGuard").map(|address| {
        unsafe { std::mem::transmute::<isize, unsafe extern "system" fn()>(address) }
    });
    log::info!("[焦点] 全局 CBT Hook 已安装");
    (module, stop, true)
}

/// hook 保护线程：注入成功前持续重试；一旦判定失败就撤掉开关并改用最小化。
fn run_guard_worker(
    stop: Arc<AtomicBool>,
    dll: PathBuf,
    guard_file: Option<PathBuf>,
    injected: Arc<AtomicUsize>,
    owner_ok: Arc<AtomicBool>,
    degraded: Arc<AtomicBool>,
    mut injected_pids: HashSet<u32>,
    mut failures: HashMap<u32, u32>,
) {
    let started = Instant::now();
    let mut armed = guard_file.is_some();
    let mut last_message = String::new();

    while !stop.load(Ordering::SeqCst) {
        if armed {
            let hard_failure =
                inject_targets(&dll, &mut injected_pids, &owner_ok, &mut failures, &injected);
            if hard_failure {
                degrade(
                    &degraded,
                    &guard_file,
                    "MuMu 主进程连续注入失败（hook 不可用）",
                );
            } else if started.elapsed() >= GUARD_MAX_ARMED {
                degrade(
                    &degraded,
                    &guard_file,
                    &format!(
                        "hook 保护已持续 {} 秒仍未就绪",
                        GUARD_MAX_ARMED.as_secs()
                    ),
                );
            }
            if degraded.load(Ordering::SeqCst) {
                armed = false;
            }
        }

        if !armed {
            // 降级路径：等价于手动点最小化，反复压住 MuMu 的窗口。
            let minimized = minimize_targets();
            let message = format!(
                "[焦点] 已降级为 win32 最小化：本轮最小化 {minimized} 个窗口（Hook 进程 {} 个）",
                injected.load(Ordering::SeqCst)
            );
            if message != last_message {
                log::info!("{message}");
                last_message = message;
            }
        }

        thread::sleep(if armed {
            INJECT_INTERVAL
        } else {
            MINIMIZE_INTERVAL
        });
    }
}

/// 撤掉全局保护开关：已注入的 DLL 与 CBT Hook 都会因为开关消失而变成直通，
/// 不再拦截任何窗口的焦点操作，然后交给最小化方案继续压窗口。
fn degrade(degraded: &AtomicBool, guard_file: &Option<PathBuf>, reason: &str) {
    if degraded.swap(true, Ordering::SeqCst) {
        return;
    }
    if let Some(path) = guard_file {
        let _ = fs::remove_file(path);
    }
    log::warn!("[焦点] {reason}；已撤掉全局焦点保护，改用 win32 最小化方案（等效手动点最小化）");
}

fn minimize_targets() -> usize {
    TARGET_NAMES
        .iter()
        .map(|name| win32::minimize_windows_for_process_name(name, Duration::ZERO))
        .sum()
}

fn inject_targets(
    dll: &Path,
    injected: &mut HashSet<u32>,
    owner_ok: &AtomicBool,
    failures: &mut HashMap<u32, u32>,
    count: &AtomicUsize,
) -> bool {
    let mut hard_failure = false;
    for name in TARGET_NAMES {
        for pid in select_target_pids(name) {
            if injected.contains(&pid) {
                continue;
            }
            match win32::inject_dll(pid, dll) {
                Ok(()) => {
                    injected.insert(pid);
                    failures.remove(&pid);
                    count.fetch_add(1, Ordering::SeqCst);
                    if is_window_owner(name) {
                        owner_ok.store(true, Ordering::SeqCst);
                    }
                    log::info!("[焦点] 已注入 Hook: {} pid={pid}", name);
                }
                Err(err) => {
                    let attempts = failures.entry(pid).or_insert(0);
                    *attempts += 1;
                    let attempts = *attempts;
                    // 失败日志节流：首次 + 每 10 次，避免每 300ms 刷屏。
                    if attempts == 1 || attempts % 10 == 0 {
                        log::warn!("[焦点] 注入失败 {name} pid={pid}（第 {attempts} 次）: {err}");
                    }
                    if is_window_owner(name)
                        && !owner_ok.load(Ordering::SeqCst)
                        && attempts >= INJECT_FAIL_LIMIT
                        && win32::is_pid_alive(pid)
                    {
                        hard_failure = true;
                    }
                }
            }
        }
    }
    // 只保留仍存在的 PID，避免失败计数无限增长。
    failures.retain(|pid, _| win32::is_pid_alive(*pid));
    hard_failure
}

fn is_window_owner(name: &str) -> bool {
    TARGET_NAMES
        .iter()
        .any(|owner| owner.eq_ignore_ascii_case(name))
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
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manager_is_excluded_from_window_protection() {
        assert!(!is_window_owner("MuMuManager.exe"));
        assert!(!include_str!("../tools/focus_hook.c").contains("MuMuManager.exe"));
    }

    #[test]
    fn launch_failure_disarms_hook_without_changing_other_modes() {
        let mut guard = FocusGuard::start(FocusMode::Minimize, PathBuf::new());
        guard.mode = FocusMode::Hook;
        guard.fallback_to_minimize();
        assert!(guard.degraded());
        assert_eq!(guard.mode, FocusMode::Minimize);
        let mut hidden = FocusGuard::start(FocusMode::HideWindow, PathBuf::new());
        hidden.fallback_to_minimize();
        assert_eq!(hidden.mode, FocusMode::HideWindow);
    }
}
