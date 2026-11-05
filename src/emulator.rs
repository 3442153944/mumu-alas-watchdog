//! MuMu 模拟器控制：MuMuManager CLI、启停、ADB 连接等待。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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

pub fn query_info_all(manager: &Path, timeout: Duration) -> std::collections::HashMap<String, Json> {
    let result = util::run_cmd(manager, &["info", "-v", "all"], timeout);
    let text = result.combined();
    if !text.trim_start().starts_with('{') {
        return std::collections::HashMap::new();
    }
    match serde_json::from_str::<Json>(&text) {
        Ok(Json::Object(map)) => map.into_iter().collect(),
        _ => std::collections::HashMap::new(),
    }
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

    pub fn raw(&self, args: &[&str], timeout: Duration) -> Result<Json, String> {
        let result = util::run_cmd(&self.manager, args, timeout);
        let text = result.combined();
        if result.timed_out {
            return Err(format!("MuMuManager 命令超时: {:?}", args));
        }
        let trimmed = text.trim();
        if trimmed.starts_with('{') {
            if let Ok(Json::Object(map)) = serde_json::from_str::<Json>(trimmed) {
                let code = map
                    .get("errcode")
                    .or_else(|| map.get("error_code"))
                    .and_then(|value| value.as_i64());
                if let Some(code) = code {
                    if code != 0 {
                        return Err(format!("MuMuManager 返回错误: {trimmed}"));
                    }
                }
                return Ok(Json::Object(map));
            }
        }
        if result.rc != 0 {
            return Err(format!("MuMuManager 命令失败 rc={}: {}", result.rc, trimmed));
        }
        Ok(Json::String(trimmed.to_string()))
    }

    pub fn info(&self, index: Option<u32>) -> Result<Json, String> {
        let idx = index.unwrap_or(self.instance);
        let data = self.raw(&["info", "-v", &idx.to_string()], Duration::from_secs(25))?;
        if !data.is_object() || data.get("index").is_none() {
            return Err(format!("无法解析 MuMu 实例 {idx} 的信息: {data}"));
        }
        Ok(data)
    }

    pub fn info_all(&self) -> std::collections::HashMap<String, Json> {
        query_info_all(&self.manager, Duration::from_secs(25))
    }

    /// 通过系统 API 校验 pid 是否是本实例的 MuMuNxDevice 进程。
    pub fn pid_is_instance_process(&self, pid: u32) -> bool {
        if !win32::is_pid_alive(pid) {
            return false;
        }
        let Some(exe) = win32::proc_exe(pid) else {
            return false;
        };
        let is_device = exe
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name.eq_ignore_ascii_case("MuMuNxDevice.exe"))
            .unwrap_or(false);
        is_device && self.should_kill_instance("MuMuNxDevice.exe", Some(&exe))
    }

    pub fn instance_process_pids(&self) -> Vec<u32> {
        self.matching_processes(true)
            .into_iter()
            .map(|(pid, _, _)| pid)
            .collect()
    }

    /// 以 Windows 系统 API（进程存在 + 映像路径 + 进程树）判断实例是否运行。
    /// MuMuManager 返回的 `is_process_started/is_android_started` 仅作参考，不能作为唯一依据。
    pub fn instance_running(&self, info: &Json) -> bool {
        if let Some(pid) = info
            .get("pid")
            .and_then(|value| value.as_u64())
            .map(|pid| pid as u32)
        {
            if self.pid_is_instance_process(pid) {
                return true;
            }
        }
        !self.instance_process_pids().is_empty()
    }

    pub fn refresh(&mut self) -> Result<Json, String> {
        let info = self.info(None)?;
        self.last_pid = info
            .get("pid")
            .and_then(|value| value.as_u64())
            .map(|pid| pid as u32);
        if let Some(port) = info.get("adb_port").and_then(|value| value.as_u64()) {
            let host = info
                .get("adb_host_ip")
                .and_then(|value| value.as_str())
                .unwrap_or("127.0.0.1");
            self.serial = format!("{}:{}", host, port);
        }
        Ok(info)
    }

    pub fn adb(&self, args: &[&str], timeout: Duration) -> util::CmdResult {
        util::run_cmd(&self.adb_exe, args, timeout)
    }

    pub fn adb_state(&self) -> String {
        let result = self.adb(&["-s", &self.serial, "get-state"], Duration::from_secs(15));
        let text = if result.stdout.trim().is_empty() {
            result.stderr.trim().to_string()
        } else {
            result.stdout.trim().to_lowercase()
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

    /// MuMu 安装根目录（MuMuManager 位于 <root>/nx_main/MuMuManager.exe）。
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
        // 远程控制服务保持运行，避免误停 Windows 服务；它不参与模拟器启动。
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
        // MuMu 虚拟化组件装在独立目录：C:\Program Files\MuMuNxVbox\Hypervisor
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
        // 递归展开所有后代进程：即使子进程不在 MuMu 目录、名字也不含 MuMu，也一并处理。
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

    fn other_instances_running(&self) -> bool {
        self.info_all().iter().any(|(key, info)| {
            key.trim()
                .parse::<u32>()
                .map(|index| index != self.instance)
                .unwrap_or(false)
                && info
                    .get("is_process_started")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false)
        })
    }

    /// 结束当前实例相关进程（MuMuNxDevice、CefView、crashpad 等子进程），多轮防止漏网。
    fn kill_instance_leftovers(&self) -> usize {
        let mut total = 0;
        for round in 1..=3 {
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
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// 启动失败时的硬恢复：结束 MuMu 全部相关进程（含主程序、设备、CEF/崩溃上报等子进程），
    /// 然后重新启动主程序，恢复其内部 RPC 服务。
    pub fn force_restart_main(&self) -> Result<(), String> {
        log::warn!("[MuMu] 执行硬恢复：结束 MuMu 全部相关进程并重启主程序");
        if self.other_instances_running() {
            log::warn!("[MuMu] 检测到其它 MuMu 实例仍在运行，硬恢复会一并关闭");
        }
        let mut total = 0;
        for round in 1..=4 {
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
        if !self.wait_matching_gone(false, Duration::from_secs(15)) {
            log::warn!("[MuMu] 仍有 MuMu 进程未退出，继续尝试启动主程序");
        }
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
        log::info!("[MuMu] 重新启动 MuMu 主程序: {}", main_exe.display());
        util::spawn_process(&main_exe, &[], main_exe.parent(), false, true, false)
            .map_err(|err| format!("启动 MuMu 主程序失败: {err}"))?;
        if self.wait_manager_ready(Duration::from_secs(120)) {
            log::info!("[MuMu] MuMu 主程序已恢复");
            Ok(())
        } else {
            Err("重启 MuMu 主程序后控制接口仍不可用".to_string())
        }
    }

    fn wait_device(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.adb_state() == "device" {
                return true;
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
            std::thread::sleep(Duration::from_secs(2));
        }
        false
    }

    pub fn wait_adb_ready(&mut self) -> Result<(), String> {
        if let Ok(_) = self.refresh() {}
        log::info!("[ADB] 等待连接恢复: {}", self.serial);
        if self.settings.kill_adb_server {
            log::info!("[ADB] 结束旧 adb server 以清除卡死连接");
            self.kill_adb_server();
        }
        self.adb(&["start-server"], Duration::from_secs(60));
        let deadline = Instant::now() + Duration::from_secs(self.settings.adb_ready_timeout);
        let mut attempt = 0;
        while Instant::now() < deadline {
            attempt += 1;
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
        log::warn!("[ADB] 常规连接失败，尝试通过 MuMuManager 连接");
        let connect_result = self.raw(
            &["adb", "-v", &self.instance.to_string(), "-c", "connect"],
            Duration::from_secs(60),
        );
        match connect_result {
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

    fn wait_manager_ready(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.info(None).is_ok() {
                log::info!("[MuMu] 控制接口已恢复");
                return true;
            }
            std::thread::sleep(Duration::from_secs(3));
        }
        false
    }

    pub fn ensure_manager(&self) -> Result<(), String> {
        if self.info(None).is_ok() {
            return Ok(());
        }
        log::warn!("[MuMu] 控制接口无响应，尝试启动 MuMu 主程序");
        match self.raw(&["main", "launch"], Duration::from_secs(60)) {
            Ok(value) => log::info!("[MuMu] main launch 返回: {value}"),
            Err(err) => log::warn!("[MuMu] main launch 失败: {err}"),
        }
        if self.wait_manager_ready(Duration::from_secs(30)) {
            return Ok(());
        }
        self.force_restart_main()
    }

    fn wait_stopped(&self, timeout: Duration, fallback_pid: Option<u32>) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let api_alive = match self.info(None) {
                Ok(info) => self.instance_running(&info),
                Err(_) => false,
            } || !self.instance_process_pids().is_empty()
                || fallback_pid.map(win32::is_pid_alive).unwrap_or(false);
            if !api_alive {
                return true;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        false
    }

    pub fn shutdown(&mut self) -> Result<(), String> {
        let info = match self.info(None) {
            Ok(info) => info,
            Err(_) => {
                self.ensure_manager()?;
                self.info(None)?
            }
        };
        // 以系统 API 为准：即使 MuMuManager 声称已关闭，只要还有设备进程残留就继续清理。
        if !self.instance_running(&info) && self.instance_process_pids().is_empty() {
            log::info!("[MuMu] 系统 API 确认实例已是关闭状态");
            let killed = self.kill_instance_leftovers();
            if killed > 0 {
                log::warn!("[MuMu] 关闭状态下仍发现 {killed} 个实例残留进程，已结束");
                let _ = self.wait_matching_gone(true, Duration::from_secs(10));
            }
            return Ok(());
        }
        let pid = info
            .get("pid")
            .and_then(|value| value.as_u64())
            .map(|pid| pid as u32)
            .filter(|pid| self.pid_is_instance_process(*pid))
            .or_else(|| self.instance_process_pids().first().copied());
        self.last_pid = pid;
        log::info!(
            "[MuMu] 关闭实例 {}（{}，系统 API pid={:?}）...",
            self.instance,
            info.get("name").and_then(|value| value.as_str()).unwrap_or(""),
            pid
        );
        let _ = self.raw(
            &["control", "-v", &self.instance.to_string(), "shutdown"],
            Duration::from_secs(120),
        );
        if self.wait_stopped(Duration::from_secs(self.settings.emulator_shutdown_timeout), pid) {
            log::info!("[MuMu] 实例已关闭");
            let killed = self.kill_instance_leftovers();
            if killed > 0 {
                log::warn!("[MuMu] 实例关闭后清理了 {killed} 个残留进程/子进程");
            }
            if !self.wait_matching_gone(true, Duration::from_secs(10)) {
                log::warn!("[MuMu] 关闭后仍有实例进程未退出");
            }
            std::thread::sleep(Duration::from_secs(3));
            return Ok(());
        }
        log::warn!("[MuMu] 未能正常关闭，尝试强制结束实例进程");
        if let Some(pid) = pid {
            util::taskkill_tree(pid);
        }
        if self.wait_stopped(Duration::from_secs(30), pid) {
            log::info!("[MuMu] 实例已被强制关闭");
            self.kill_instance_leftovers();
            std::thread::sleep(Duration::from_secs(2));
            return Ok(());
        }
        log::warn!("[MuMu] 仍然无法关闭，执行硬恢复（结束全部 MuMu 进程并重启主程序）");
        if let Err(err) = self.force_restart_main() {
            log::warn!("[MuMu] 硬恢复失败: {err}");
        }
        std::thread::sleep(Duration::from_secs(3));
        Ok(())
    }

    pub fn wait_started(&self, timeout: Duration) -> Result<Json, String> {
        let deadline = Instant::now() + timeout;
        let mut last_report = Instant::now() - Duration::from_secs(30);
        while Instant::now() < deadline {
            if let Ok(info) = self.info(None) {
                if self.instance_running(&info) {
                    let state = info
                        .get("player_state")
                        .and_then(|value| value.as_str())
                        .unwrap_or("");
                    if state.is_empty() || state == "start_finished" {
                        return Ok(info);
                    }
                    // 系统 API 已确认进程存在；MuMu 自报状态可能滞后甚至错误，用 ADB 复核。
                    if self.adb_state() == "device" {
                        log::info!(
                            "[MuMu] 系统 API 确认实例存活且 ADB 为 device，忽略 MuMu 自报状态 state={state}"
                        );
                        return Ok(info);
                    }
                }
                if last_report.elapsed() >= Duration::from_secs(30) {
                    last_report = Instant::now();
                    log::info!(
                        "[MuMu] 等待启动中: 系统API存活={} MuMu自报 pid={} state={} process_started={} android_started={}",
                        self.instance_running(&info),
                        info.get("pid").and_then(|value| value.as_u64()).unwrap_or(0),
                        info.get("player_state")
                            .and_then(|value| value.as_str())
                            .unwrap_or("?"),
                        info.get("is_process_started")
                            .and_then(|value| value.as_bool())
                            .unwrap_or(false),
                        info.get("is_android_started")
                            .and_then(|value| value.as_bool())
                            .unwrap_or(false)
                    );
                }
                if let Some(code) = info.get("launch_err_code").and_then(|value| value.as_i64()) {
                    if code != 0 {
                        log::warn!(
                            "[MuMu] 启动报错 {code}: {}",
                            info.get("launch_err_msg")
                                .and_then(|value| value.as_str())
                                .unwrap_or("")
                        );
                    }
                }
            }
            std::thread::sleep(Duration::from_secs(3));
        }
        // 超时后再次用系统 API 复核：MuMu 自报状态可能卡住，但进程实际仍在运行。
        if let Ok(info) = self.info(None) {
            if self.instance_running(&info) {
                log::warn!(
                    "[MuMu] 等待 MuMu 自报状态超时，但系统 API 显示实例进程仍在运行；交给 ADB 阶段继续确认"
                );
                return Ok(info);
            }
        }
        Err(format!("等待 MuMu 实例启动超时（{} 秒）", timeout.as_secs()))
    }

    pub fn launch(&mut self) -> Result<Json, String> {
        self.ensure_manager()?;
        for attempt in 1..=3 {
            if let Ok(info) = self.info(None) {
                if self.instance_running(&info) {
                    log::info!("[MuMu] 系统 API 确认实例已在运行");
                    let _ = self.refresh();
                    return Ok(info);
                }
            }
            if attempt >= 2 {
                log::warn!(
                    "[MuMu] 第 {attempt} 次启动前执行硬恢复（清理残留进程/重启主程序/重置 ADB）"
                );
                if let Err(err) = self.force_restart_main() {
                    log::warn!("[MuMu] 硬恢复失败: {err}");
                }
                self.kill_adb_server();
                std::thread::sleep(Duration::from_secs(3));
                if let Err(err) = self.ensure_manager() {
                    log::warn!("[MuMu] 硬恢复后控制接口仍异常: {err}");
                }
            }
            log::info!("[MuMu] 启动实例 {}（第 {attempt} 次）...", self.instance);
            match self.raw(
                &["control", "-v", &self.instance.to_string(), "launch"],
                Duration::from_secs(120),
            ) {
                Ok(value) => log::info!("[MuMu] launch 返回: {value}"),
                Err(err) => log::warn!("[MuMu] launch 命令失败: {err}"),
            }
            match self.wait_started(Duration::from_secs(self.settings.emulator_boot_timeout)) {
                Ok(info) => {
                    let _ = self.refresh();
                    log::info!(
                        "[MuMu] 实例启动完成，pid={}，adb={}",
                        info.get("pid")
                            .and_then(|value| value.as_u64())
                            .map(|pid| pid.to_string())
                            .unwrap_or_else(|| "?".to_string()),
                        self.serial
                    );
                    std::thread::sleep(Duration::from_secs(5));
                    return Ok(info);
                }
                Err(err) => {
                    log::warn!("[MuMu] {err}");
                    let _ = self.raw(
                        &["control", "-v", &self.instance.to_string(), "shutdown"],
                        Duration::from_secs(60),
                    );
                    self.kill_instance_leftovers();
                    let _ = self.wait_matching_gone(true, Duration::from_secs(15));
                    std::thread::sleep(Duration::from_secs(3));
                }
            }
        }
        Err("MuMu 实例多次启动失败（已尝试清理残留进程并重启主程序），请检查 MuMu 是否可手动启动".to_string())
    }

    pub fn emulator_start_time(&self) -> Option<chrono::DateTime<chrono::Local>> {
        self.last_pid.and_then(win32::proc_create_time)
    }

    pub fn memory_usage(&self) -> Option<(f64, f64)> {
        let pid = self.last_pid?;
        let (working_set, private) = win32::process_memory(pid)?;
        Some((
            working_set as f64 / 1024.0 / 1024.0 / 1024.0,
            private as f64 / 1024.0 / 1024.0 / 1024.0,
        ))
    }
}

pub fn _type_hint(_: &Path) {}
