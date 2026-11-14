use super::*;

impl Watchdog {
    pub fn print_layout(&self) {
        log::info!("{}", "-".repeat(70));
        log::info!(
            "{} v{}（Rust/egui）",
            constants::APP_NAME,
            constants::VERSION
        );
        log::info!("[配置] {}", self.settings.path.display());
        log::info!("[路径] Alas: {}", self.layout.alas_root.display());
        log::info!("[路径] MuMuManager: {}", self.layout.mumu_manager.display());
        log::info!(
            "[路径] 实例 {}（{}） ADB: {}",
            self.layout.instance,
            self.layout.instance_name.as_deref().unwrap_or("未知"),
            self.emulator.serial
        );
        log::info!(
            "[路径] 配置: {} | WebUI 端口: {}",
            self.layout.configs.join(", "),
            self.layout.webui_port
        );
        log::info!(
            "[路径] 启动方式: {} -> {}",
            self.layout.launch_mode,
            self.layout.launch_exe().display()
        );
        log::info!("[路径] adb.exe: {}", self.layout.adb_exe.display());
        log::info!(
            "[日志] 目录: {}（保留 {} 天）",
            self.settings.log_dir.display(),
            self.settings.keep_days
        );
        if self.settings.restart_times.is_empty() {
            log::info!(
                "[计划] 每 {} 小时执行完整重启",
                self.settings.restart_interval_hours
            );
        } else {
            let times: Vec<String> = self
                .settings
                .restart_times
                .iter()
                .map(|(hour, minute)| format!("{hour:02}:{minute:02}"))
                .collect();
            log::info!("[计划] 每天 {} 执行完整重启", times.join(", "));
        }
        log::info!("{}", "-".repeat(70));
    }

    pub fn print_status(&self) {
        outln!("{}", "=".repeat(78));
        outln!(
            "MuMuAlasWatchdog(Rust)  状态检查    时间: {}",
            util::now_text()
        );
        outln!("{}", "=".repeat(78));
        outln!(
            "看门狗进程: {}",
            match util::watcher_running_pid() {
                Some(pid) => format!("运行中，PID {pid}"),
                None => "未运行".to_string(),
            }
        );
        let daemon_admin = util::read_json(&constants::status_json()).and_then(|value| {
            value
                .pointer("/watchdog/is_admin")
                .and_then(|admin| admin.as_bool())
        });
        outln!(
            "看门狗权限: {}",
            match daemon_admin {
                Some(true) => "管理员（守护进程，可结束 MuMu 受保护进程）",
                Some(false) => "普通用户（守护进程，部分 MuMu 进程可能无法结束）",
                None if crate::win32::is_admin() => "管理员（当前检查进程；看门狗未运行）",
                None => "普通用户（当前检查进程；看门狗未运行）",
            }
        );
        if crate::watchdog::manual_stop_requested() {
            outln!("手动停止:   是（监督者不会自动拉起；执行 --start 恢复）");
        }
        outln!("配置文件:   {}", self.settings.path.display());
        outln!("日志目录:   {}", self.settings.log_dir.display());
        outln!("状态文件:   {}", constants::status_json().display());
        outln!("{}", "-".repeat(78));
        outln!("Alas 目录:      {}", self.layout.alas_root.display());
        outln!("MuMuManager:    {}", self.layout.mumu_manager.display());
        outln!(
            "MuMu 实例:      {}（{}）",
            self.layout.instance,
            self.layout.instance_name.as_deref().unwrap_or("未知")
        );
        outln!("Alas 配置:      {}", self.layout.configs.join(", "));
        outln!("WebUI 端口:     {}", self.layout.webui_port);
        outln!("ADB serial:     {}", self.emulator.serial);
        outln!("ADB 可执行文件: {}", self.layout.adb_exe.display());
        outln!(
            "Alas 启动方式:  {} -> {}",
            self.layout.launch_mode,
            self.layout.launch_exe().display()
        );
        outln!("{}", "-".repeat(78));

        outln!("{}", "-".repeat(78));
        outln!("[MuMu 模拟器 · 系统 API]");
        let api_pid = self.emulator.api_instance_pid();
        outln!(
            "  {:<14}: {}",
            "进程存活",
            if api_pid.is_some() { "是" } else { "否" }
        );
        outln!(
            "  {:<14}: {}（实例进程数 {}）",
            "MuMuNxDevice",
            api_pid
                .map(|pid| format!("PID {pid}"))
                .unwrap_or_else(|| "未找到".to_string()),
            self.emulator.api_instance_process_count()
        );
        if let Some((working_set, private)) = self.emulator.memory_usage() {
            outln!(
                "  {:<14}: 前台内存 {working_set:.2} GB / 私有内存 {private:.2} GB",
                "内存"
            );
        }
        if let Some(created) = self.emulator.api_instance_start_time() {
            outln!(
                "  {:<14}: {}（已运行 {}）",
                "启动时间",
                created.format("%Y-%m-%d %H:%M:%S"),
                util::fmt_duration((Local::now() - created).num_seconds() as f64)
            );
        }
        outln!(
            "  {:<14}: {}",
            "MuMuManager",
            "仅作为控制通道，不参与状态判断"
        );

        outln!("{}", "-".repeat(78));
        outln!("[ADB]");
        let devices = self.emulator.adb(&["devices"], Duration::from_secs(20));
        for line in devices.stdout.lines() {
            outln!("  {line}");
        }
        let (state, response_ms) = self.emulator.timed_adb_state();
        outln!(
            "  serial {} 状态: {}（响应 {} ms）",
            self.emulator.serial,
            if state.is_empty() {
                "无响应"
            } else {
                &state
            },
            response_ms
        );
        let boot = self
            .emulator
            .adb_shell(&["getprop", "sys.boot_completed"], Duration::from_secs(15));
        outln!("  sys.boot_completed: {}", boot.stdout.trim());
        if let Some(screen) = &self.last_screen {
            outln!(
                "  截图存活: 画面{} {}x{} 非黑屏 {:.1}% | 游戏{} {}",
                if screen.screen_ok { "正常" } else { "异常" },
                screen.width,
                screen.height,
                screen.non_black_ratio * 100.0,
                if screen.game_ok { "存活" } else { "未发现" },
                screen
                    .game_package
                    .as_deref()
                    .map(|pkg| format!("({pkg})"))
                    .unwrap_or_default()
            );
            outln!("  截图详情: {}", screen.detail);
        }

        outln!("{}", "-".repeat(78));
        outln!("[Alas]");
        let (webui_ok, webui_ms) = self.alas.webui_status();
        outln!(
            "  Electron 进程数: {}，主进程 PID {}",
            self.alas.electron_process_count(),
            self.alas
                .electron_main_pid()
                .map(|pid| pid.to_string())
                .unwrap_or_else(|| "无".to_string())
        );
        outln!(
            "  WebUI 访问: {}（响应 {} ms）",
            if webui_ok { "正常" } else { "异常" },
            webui_ms
        );
        let task_dict = self.logwatch.status_dict();
        match task_dict
            .get("current_task")
            .and_then(|value| value.as_str())
        {
            Some(task) => outln!(
                "  当前任务: {task}（开始于 {}，最近日志 {}）",
                task_dict
                    .get("task_started")
                    .and_then(|value| value.as_str())
                    .unwrap_or("?"),
                task_dict
                    .get("last_activity")
                    .and_then(|value| value.as_str())
                    .unwrap_or("?")
            ),
            None => outln!("  当前任务: 空闲/等待中"),
        }
        match self.logwatch.last_start_line() {
            Some((file, line)) => outln!("  最近调度器启动: {file}: {line}"),
            None => outln!("  最近调度器启动: 未在日志中找到"),
        }

        outln!("{}", "-".repeat(78));
        outln!("[计划]");
        if self.settings.restart_times.is_empty() {
            outln!(
                "  重启模式: 每 {} 小时",
                self.settings.restart_interval_hours
            );
        } else {
            let times: Vec<String> = self
                .settings
                .restart_times
                .iter()
                .map(|(hour, minute)| format!("{hour:02}:{minute:02}"))
                .collect();
            outln!("  重启模式: 每天 {}", times.join(", "));
        }
        let next = self.compute_next_restart(Local::now());
        if next >= Local::now() {
            outln!("  预计下次重启: {}", schedule::format_local(next));
        } else {
            outln!(
                "  计划重启时间: {}（已到期，启动后等待 {} 分钟宽限执行）",
                schedule::format_local(next),
                self.settings.startup_grace_minutes
            );
        }
        let (working_set, private_mb, handles) = logger::self_metrics();
        outln!(
            "  看门狗自身: 前台内存 {working_set:.1} MB / 私有内存 {private_mb:.1} MB / 句柄 {handles}"
        );
        outln!("{}", "=".repeat(78));
    }
}
