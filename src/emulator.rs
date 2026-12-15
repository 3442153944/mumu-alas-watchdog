//! MuMu 模拟器控制。
//!
//! 状态判定完全以 Windows 系统 API（进程存在、映像路径、进程树、创建/内存信息）为准；
//! MuMuManager 只用于发送 launch/shutdown/main 等控制命令，不采信它的运行状态字段。
//! Android 就绪通过 ADB 连接确认。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use serde_json::Value as Json;

use crate::config::Settings;
use crate::layout::Layout;
use crate::util;
use crate::win32;

pub struct Emulator {
    settings: Settings,
    pub manager: PathBuf,
    pub adb_exe: PathBuf,
    pub instance: u32,
    pub serial: String,
    pub last_pid: Option<u32>,
}

impl Emulator {
    pub fn new(settings: &Settings, layout: &Layout) -> Self {
        Emulator {
            settings: settings.clone(),
            manager: layout.mumu_manager.clone(),
            adb_exe: layout.adb_exe.clone(),
            instance: layout.instance,
            serial: layout.serial.clone(),
            last_pid: None,
        }
    }

    /// 只作为“控制通道”：发送命令并记录返回，不解析/相信其中的状态字段。
    fn control(&self, args: &[&str], timeout: Duration) -> Result<String, String> {
        let result = util::run_cmd(&self.manager, args, timeout);
        let text = result.combined();
        let trimmed = text.trim().to_string();
        if result.timed_out {
            return Err(format!("MuMuManager 命令超时: {:?}", args));
        }
        if result.rc != 0 {
            return Err(format!("MuMuManager 命令失败 rc={}: {}", result.rc, trimmed));
        }
        // 即使返回 errcode 非 0 也只作为控制失败，不参与状态判断。
        if trimmed.starts_with('{') {
            if let Ok(Json::Object(map)) = serde_json::from_str::<Json>(&trimmed) {
                let code = map
                    .get("errcode")
                    .or_else(|| map.get("error_code"))
                    .and_then(|value| value.as_i64())
                    .unwrap_or(0);
                if code != 0 {
                    return Err(format!("MuMuManager 返回错误: {trimmed}"));
                }
            }
        }
        Ok(trimmed)
    }

    // ------------------------------------------------------------------
    // 系统 API：唯一可信的实例/主程序状态来源
    // ------------------------------------------------------------------

    /// 当前实例的 MuMuNxDevice 进程 PID（系统进程树）。
    pub fn api_instance_pid(&self) -> Option<u32> {
        self.matching_processes(true)
            .into_iter()
            .find(|(_, name, _)| name.eq_ignore_ascii_case("MuMuNxDevice.exe"))
            .map(|(pid, _, _)| pid)
    }

    pub fn api_instance_alive(&self) -> bool {
        self.api_instance_pid().is_some()
    }

    pub fn api_instance_process_count(&self) -> usize {
        self.matching_processes(true).len()
    }

    pub fn api_main_pid(&self) -> Option<u32> {
        win32::list_processes()
            .iter()
            .find(|entry| entry.name.eq_ignore_ascii_case("MuMuNxMain.exe"))
            .map(|entry| entry.pid)
    }

    pub fn api_main_alive(&self) -> bool {
        self.api_main_pid().is_some()
    }

    pub fn api_instance_start_time(&self) -> Option<DateTime<Local>> {
        self.api_instance_pid().and_then(win32::proc_create_time)
    }

    pub fn api_instance_memory(&self) -> Option<(f64, f64)> {
        let pid = self.api_instance_pid()?;
        let (working_set, private) = win32::process_memory(pid)?;
        Some((
            working_set as f64 / 1024.0 / 1024.0 / 1024.0,
            private as f64 / 1024.0 / 1024.0 / 1024.0,
        ))
    }

    /// 把系统 API 的 pid/启动时间同步到缓存，供计划计算使用。
    pub fn sync_api_state(&mut self) -> Option<u32> {
        let pid = self.api_instance_pid();
        self.last_pid = pid;
        pid
    }

    // ------------------------------------------------------------------
    // 进程清理（按安装根目录 + 进程树，多轮）
    // ------------------------------------------------------------------

    fn mumu_install_root(&self) -> Option<PathBuf> {
        self.manager
            .parent()
            .and_then(|nx_main| nx_main.parent())
            .map(|root| root.to_path_buf())
    }

    fn should_kill_instance(&self, name: &str, exe: Option<&Path>) -> bool {
        if name.eq_ignore_ascii_case("MuMuNxDevice.exe") {
            return true;
        }
        let Some(root) = self.mumu_install_root() else {
            return false;
        };
        let device_root = root.join("nx_device");
        exe.map(|path| util::path_is_under(path, &device_root))
            .unwrap_or(false)
    }

    fn should_kill_runtime(&self, name: &str, exe: Option<&Path>) -> bool {
        let lower = name.to_ascii_lowercase();
        if lower == "mumualaswatchdog.exe" {
            return false;
        }
        // 远程控制服务不参与模拟器启动，避免误停 Windows 服务。
        if matches!(
            lower.as_str(),
            "mumuremoteservice.exe" | "mumuremotebackend.exe" | "mumuremotehealthd.exe"
        ) {
            return false;
        }
        if matches!(
            lower.as_str(),
            "mumunxmain.exe"
                | "mumunxdevice.exe"
                | "mumumanager.exe"
                | "mumuplayer.exe"
                | "mumunxservice.exe"
                | "mumunxsvc.exe"
        ) {
            return true;
        }
        let Some(exe) = exe else {
            return false;
        };
        if let Some(root) = self.mumu_install_root() {
            if util::path_is_under(exe, &root) {
                return true;
            }
        }
        exe.to_string_lossy()
            .to_ascii_lowercase()
            .contains("\\mumunxvbox\\")
    }

    fn matching_processes(&self, instance_only: bool) -> Vec<(u32, String, Option<PathBuf>)> {
        let all = win32::list_processes();
        let mut selected: HashSet<u32> = all
            .iter()
            .filter_map(|entry| {
                let exe = win32::proc_exe(entry.pid);
                let matched = if instance_only {
                    self.should_kill_instance(&entry.name, exe.as_deref())
                } else {
                    self.should_kill_runtime(&entry.name, exe.as_deref())
                };
                if matched {
                    Some(entry.pid)
                } else {
                    None
                }
            })
            .collect();
        // 递归展开所有后代进程：子进程名字/目录不一定含 MuMu。
        loop {
            let mut added = false;
            for entry in &all {
                if selected.contains(&entry.ppid) && selected.insert(entry.pid) {
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        all.into_iter()
            .filter(|entry| selected.contains(&entry.pid))
            .map(|entry| {
                let exe = win32::proc_exe(entry.pid);
                (entry.pid, entry.name, exe)
            })
            .collect()
    }

    fn kill_instance_leftovers(&self) -> usize {
        let mut total = 0;
        for round in 1..=3 {
            if util::stop_requested() {
                break;
            }
            let processes = self.matching_processes(true);
            if processes.is_empty() {
                break;
            }
            for (pid, name, exe) in processes {
                log::warn!(
                    "[MuMu] 结束实例残留进程 {name} pid={pid}（第 {round} 轮）{}",
                    exe.map(|path| format!(": {}", path.display()))
                        .unwrap_or_default()
                );
                if !util::taskkill_tree(pid) {
                    log::warn!("[MuMu] 无法结束 {name} pid={pid}（可能需要管理员权限）");
                }
                total += 1;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        total
    }

    fn wait_matching_gone(&self, instance_only: bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.matching_processes(instance_only).is_empty() {
                return true;
            }
            if Instant::now() >= deadline || util::stop_requested() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn instance_gone(&self) -> bool {
        self.api_instance_pid().is_none() && self.matching_processes(true).is_empty()
    }

    fn wait_instance_gone(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.instance_gone() {
                return true;
            }
            if util::stop_requested() {
                return false;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        self.instance_gone()
    }

    // ------------------------------------------------------------------
    // 主程序 / 启动 / 关闭
    // ------------------------------------------------------------------

    fn wait_main_alive(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.api_main_alive() {
                return true;
            }
            if util::stop_requested() {
                return false;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        self.api_main_alive()
    }

    /// 硬恢复：结束 MuMu 全部相关进程（含主程序、设备、CEF/crashpad 子进程），再启动主程序。
    pub fn force_restart_main(&self) -> Result<(), String> {
        log::warn!("[MuMu] 执行硬恢复：结束 MuMu 全部相关进程并重启主程序");
        let mut total = 0;
        for round in 1..=4 {
            if util::stop_requested() {
                return Err("收到退出请求，已中止 MuMu 硬恢复".to_string());
            }
            let processes = self.matching_processes(false);
            if processes.is_empty() {
                break;
            }
            for (pid, name, exe) in processes {
                log::warn!(
                    "[MuMu] 结束进程 {name} pid={pid}（第 {round} 轮）{}",
                    exe.map(|path| format!(": {}", path.display()))
                        .unwrap_or_default()
                );
                if !util::taskkill_tree(pid) {
                    log::warn!("[MuMu] 无法结束 {name} pid={pid}（可能需要管理员权限）");
                }
                total += 1;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        log::warn!("[MuMu] 硬恢复共结束 {total} 个进程");
        let _ = self.wait_matching_gone(false, Duration::from_secs(15));
        let Some(main_exe) = self
            .manager
            .parent()
            .map(|nx_main| nx_main.join("MuMuNxMain.exe"))
        else {
            return Err("找不到 MuMu 主程序目录".to_string());
        };
        if !main_exe.exists() {
            return Err(format!("找不到 MuMu 主程序 {}", main_exe.display()));
        }
        std::thread::sleep(Duration::from_secs(3));
        // 必须和桌面快捷方式一致：MuMuNxMain 需要 --from-shortcut 且不能 hidden/无窗口，
        // 否则 mainnx 初始化失败并留下大量父进程已死的 MuMuNxMain 残留。
        let main_args = vec!["--from-shortcut".to_string()];
        log::info!(
            "[MuMu] 重新启动 MuMu 主程序（ShellExecute + 快捷方式参数）: {} {}",
            main_exe.display(),
            main_args.join(" ")
        );
        crate::win32::shell_execute_minimized(&main_exe, &main_args, main_exe.parent())
            .map_err(|err| format!("启动 MuMu 主程序失败: {err}"))?;
        if self.wait_main_alive(Duration::from_secs(120)) {
            log::info!("[MuMu] MuMu 主程序进程已恢复（系统 API）");
            crate::win32::minimize_windows_for_process_name(
                "MuMuNxMain.exe",
                Duration::from_secs(10),
            );
            Ok(())
        } else {
            Err("重启后系统 API 仍找不到 MuMuNxMain 进程".to_string())
        }
    }

    fn ensure_main_running(&self) -> Result<(), String> {
        if self.api_main_alive() {
            return Ok(());
        }
        log::warn!("[MuMu] 系统 API 未找到 MuMuNxMain，发送 main launch 并等待进程出现");
        match self.control(&["main", "launch"], Duration::from_secs(60)) {
            Ok(value) => log::info!("[MuMu] main launch 返回: {value}"),
            Err(err) => log::warn!("[MuMu] main launch 失败: {err}"),
        }
        if self.wait_main_alive(Duration::from_secs(30)) {
            crate::win32::minimize_windows_for_process_name(
                "MuMuNxMain.exe",
                Duration::from_secs(10),
            );
            return Ok(());
        }
        self.force_restart_main()
    }

    fn wait_started_by_api(&mut self, timeout: Duration) -> Result<u32, String> {
        let deadline = Instant::now() + timeout;
        let mut last_report = Instant::now() - Duration::from_secs(30);
        while Instant::now() < deadline {
            if util::stop_requested() {
                return Err("收到退出请求，已中止等待模拟器启动".to_string());
            }
            if let Some(pid) = self.api_instance_pid() {
                self.last_pid = Some(pid);
                log::info!("[MuMu] 系统 API 确认实例进程已出现 pid={pid}");
                return Ok(pid);
            }
            if last_report.elapsed() >= Duration::from_secs(30) {
                last_report = Instant::now();
                log::info!("[MuMu] 等待系统进程出现中（不采信 MuMuManager 状态）...");
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        Err(format!(
            "等待系统 API 出现 MuMuNxDevice 进程超时（{} 秒）",
            timeout.as_secs()
        ))
    }

    pub fn launch(&mut self) -> Result<u32, String> {
        self.launch_guarded(None)
    }

    pub(crate) fn launch_guarded(
        &mut self,
        mut guard: Option<&mut crate::focus_guard::FocusGuard>,
    ) -> Result<u32, String> {
        self.ensure_main_running()?;
        for attempt in 1..=3 {
            if util::stop_requested() {
                return Err("收到退出请求，已中止启动 MuMu".to_string());
            }
            if let Some(pid) = self.api_instance_pid() {
                self.last_pid = Some(pid);
                log::info!("[MuMu] 系统 API 确认实例已在运行 pid={pid}");
                return Ok(pid);
            }
            if attempt >= 2 {
                log::warn!(
                    "[MuMu] 第 {attempt} 次启动前执行硬恢复（结束全部相关进程/重启主程序/重置 ADB）"
                );
                if let Err(err) = self.force_restart_main() {
                    log::warn!("[MuMu] 硬恢复失败: {err}");
                }
                self.kill_adb_server();
                std::thread::sleep(Duration::from_secs(3));
                if let Err(err) = self.ensure_main_running() {
                    log::warn!("[MuMu] 硬恢复后主程序仍异常: {err}");
                }
            }
            log::info!("[MuMu] 发送 control launch（第 {attempt} 次）...");
            let instance = self.instance.to_string();
            let args = ["control", "-v", &instance, "launch"];
            let timeout = Duration::from_secs(self.settings.emulator_boot_timeout);
            let mut retry = false;
            let started = loop {
                if util::stop_requested() {
                    return Err("收到退出请求，已中止启动 MuMu".into());
                }
                if let Some(pid) = self.api_instance_pid() {
                    self.last_pid = Some(pid);
                    break Ok(pid);
                }
                match self.control(&args, Duration::from_secs(120)) {
                    Ok(value) => {
                        log::info!("[MuMu] control launch 返回: {value}");
                        break self.wait_started_by_api(timeout);
                    }
                    Err(err) => {
                        log::warn!("[MuMu] control launch 命令失败，先核实实例进程: {err}");
                    }
                }
                // 命令报错时实例也可能已经在启动，先确认进程再决定是否补发。
                let result = self.wait_started_by_api(timeout.min(Duration::from_secs(15)));
                if let Ok(pid) = result {
                    log::info!("[MuMu] 控制命令报错但实例已启动 pid={pid}，保留当前焦点策略");
                    break Ok(pid);
                }
                if retry || util::stop_requested() {
                    break result;
                }
                if let Some(g) = guard.as_deref_mut() {
                    g.fallback_to_minimize();
                }
                retry = true;
                log::warn!("[MuMu] 未检测到实例，补发一次 launch，不重启主程序");
            };
            if util::stop_requested() {
                return Err("收到退出请求，已中止启动 MuMu".into());
            }
            match started {
                Ok(pid) => {
                    if self.settings.focus_mode == crate::focus_guard::FocusMode::HideWindow {
                        if let Err(err) = self.hide_window() {
                            log::warn!("[MuMu] hide_window 失败，回落到最小化: {err}");
                            win32::minimize_windows_for_process_name(
                                "MuMuNxDevice.exe",
                                Duration::from_secs(3),
                            );
                        }
                    }
                    std::thread::sleep(Duration::from_secs(5));
                    // 最小化交给 FocusGuard：等 ADB/UI 就绪后再做，避免 UI 加载一半就被最小化。
                    return Ok(pid);
                }
                Err(err) => {
                    log::warn!("[MuMu] {err}");
                    let _ = self.control(
                        &["control", "-v", &self.instance.to_string(), "shutdown"],
                        Duration::from_secs(60),
                    );
                    self.kill_instance_leftovers();
                    let _ = self.wait_matching_gone(true, Duration::from_secs(15));
                    std::thread::sleep(Duration::from_secs(3));
                }
            }
        }
        Err("MuMu 实例多次启动失败（系统 API 始终未出现 MuMuNxDevice 进程）".to_string())
    }

    /// 隐藏 MuMu 实例窗口（MuMuManager 支持的 hide_window，不做焦点切换）。
    pub fn hide_window(&self) -> Result<(), String> {
        self.control(
            &["control", "-v", &self.instance.to_string(), "hide_window"],
            Duration::from_secs(30),
        )
        .map(|value| {
            log::info!("[MuMu] hide_window 返回: {value}");
        })
    }

    pub fn shutdown(&mut self) -> Result<(), String> {
        let pid = self.api_instance_pid();
        if pid.is_none() && self.matching_processes(true).is_empty() {
            log::info!("[MuMu] 系统 API 确认实例已是关闭状态");
            self.last_pid = None;
            return Ok(());
        }
        self.last_pid = pid;
        log::info!(
            "[MuMu] 关闭实例 {}（系统 API pid={:?}，实例进程数 {}）...",
            self.instance,
            pid,
            self.matching_processes(true).len()
        );
        match self.control(
            &["control", "-v", &self.instance.to_string(), "shutdown"],
            Duration::from_secs(120),
        ) {
            Ok(value) => log::info!("[MuMu] control shutdown 返回: {value}"),
            Err(err) => log::warn!("[MuMu] control shutdown 命令失败: {err}"),
        }
        if self.wait_instance_gone(Duration::from_secs(self.settings.emulator_shutdown_timeout)) {
            log::info!("[MuMu] 系统 API 确认实例已关闭");
            let killed = self.kill_instance_leftovers();
            if killed > 0 {
                log::warn!("[MuMu] 关闭后清理了 {killed} 个残留进程/子进程");
            }
            std::thread::sleep(Duration::from_secs(3));
            return Ok(());
        }
        log::warn!("[MuMu] 超时后系统 API 仍看到实例进程，强制结束进程树");
        for (pid, name, _) in self.matching_processes(true) {
            log::warn!("[MuMu] taskkill {name} pid={pid}");
            util::taskkill_tree(pid);
        }
        if self.wait_instance_gone(Duration::from_secs(30)) {
            log::info!("[MuMu] 实例已被强制关闭（系统 API 确认）");
            std::thread::sleep(Duration::from_secs(2));
            return Ok(());
        }
        log::warn!("[MuMu] 仍无法关闭，执行硬恢复（结束全部 MuMu 进程并重启主程序）");
        if let Err(err) = self.force_restart_main() {
            log::warn!("[MuMu] 硬恢复失败: {err}");
        }
        std::thread::sleep(Duration::from_secs(3));
        Ok(())
    }

    // ------------------------------------------------------------------
    // ADB（Android 就绪校验）
    // ------------------------------------------------------------------

    pub fn adb(&self, args: &[&str], timeout: Duration) -> util::CmdResult {
        util::run_cmd(&self.adb_exe, args, timeout)
    }

    pub fn adb_state(&self) -> String {
        let result = self.adb(&["-s", &self.serial, "get-state"], Duration::from_secs(15));
        let text = if result.stdout.trim().is_empty() {
            result.stderr.trim().to_string()
        } else {
            result.stdout.trim().to_string()
        };
        text.trim().to_lowercase()
    }

    pub fn timed_adb_state(&self) -> (String, u128) {
        let started = Instant::now();
        let state = self.adb_state();
        (state, started.elapsed().as_millis())
    }

    pub fn adb_shell(&self, args: &[&str], timeout: Duration) -> util::CmdResult {
        let mut full: Vec<&str> = vec!["-s", &self.serial, "shell"];
        full.extend_from_slice(args);
        self.adb(&full, timeout)
    }

    pub fn kill_adb_server(&self) {
        let result = self.adb(&["kill-server"], Duration::from_secs(30));
        if result.timed_out || result.rc != 0 {
            for entry in win32::list_processes() {
                if !entry.name.eq_ignore_ascii_case("adb.exe") {
                    continue;
                }
                if let Some(exe) = win32::proc_exe(entry.pid) {
                    if util::same_path(&exe, &self.adb_exe) {
                        util::taskkill_tree(entry.pid);
                    }
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    fn wait_device(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.adb_state() == "device" {
                return true;
            }
            if util::stop_requested() {
                return false;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        false
    }

    fn wait_boot(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let result = self.adb_shell(&["getprop", "sys.boot_completed"], Duration::from_secs(15));
            if result.stdout.trim() == "1" {
                return true;
            }
            if util::stop_requested() {
                return false;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        false
    }

    pub fn wait_adb_ready(&mut self) -> Result<(), String> {
        log::info!("[ADB] 等待连接恢复: {}", self.serial);
        if util::stop_requested() {
            return Err("收到退出请求，已中止等待 ADB".to_string());
        }
        if self.settings.kill_adb_server {
            log::info!("[ADB] 结束旧 adb server 以清除卡死连接");
            self.kill_adb_server();
        }
        self.adb(&["start-server"], Duration::from_secs(60));
        let deadline = Instant::now() + Duration::from_secs(self.settings.adb_ready_timeout);
        let mut attempt = 0;
        while Instant::now() < deadline {
            attempt += 1;
            if util::stop_requested() {
                return Err("收到退出请求，已中止等待 ADB".to_string());
            }
            self.adb(&["connect", &self.serial], Duration::from_secs(30));
            if self.wait_device(Duration::from_secs(30)) && self.wait_boot(Duration::from_secs(120)) {
                let result = self.adb_shell(&["echo", "watchdog-ok"], Duration::from_secs(15));
                if result.stdout.contains("watchdog-ok") {
                    log::info!("[ADB] 连接已恢复（尝试 {attempt} 次）");
                    return Ok(());
                }
            }
            self.adb(&["disconnect", &self.serial], Duration::from_secs(15));
            std::thread::sleep(Duration::from_secs(3));
        }
        log::warn!("[ADB] 常规连接失败，尝试 MuMuManager adb 控制通道");
        match self.control(
            &["adb", "-v", &self.instance.to_string(), "-c", "connect"],
            Duration::from_secs(60),
        ) {
            Ok(value) => log::info!("[ADB] MuMuManager connect 返回: {value}"),
            Err(err) => log::warn!("[ADB] MuMuManager connect 失败: {err}"),
        }
        if self.wait_device(Duration::from_secs(30)) && self.wait_boot(Duration::from_secs(60)) {
            return Ok(());
        }
        Err(format!(
            "ADB 连接恢复超时（{} 秒），当前设备 {}",
            self.settings.adb_ready_timeout, self.serial
        ))
    }

    pub fn emulator_start_time(&self) -> Option<DateTime<Local>> {
        self.api_instance_start_time()
    }

    pub fn memory_usage(&self) -> Option<(f64, f64)> {
        self.api_instance_memory()
    }
}
