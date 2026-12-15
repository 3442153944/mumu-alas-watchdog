//! 看门狗主编排：重启流程、定时调度、守护循环、自我监控。

mod daemon;
mod health;
mod print;
#[cfg(test)]
mod tests;

pub use daemon::
{
    acquire_pid_lock, clear_manual_stop, kill_other_watchdog_processes,
    manual_stop_requested, release_pid_lock, request_manual_shutdown,
    request_manual_shutdown_from_cli, reset_stop_markers, run_daemon,
    supervisor_installed,
};


use std::fs;
use std::io::Write;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use serde_json::{json, Value as Json};

use crate::alas::Alas;
use crate::config::Settings;
use crate::constants;
use crate::emulator::Emulator;
use crate::layout::{detect_layout, Layout};
use crate::logger;
use crate::logwatch::LogWatcher;
use crate::outln;
use crate::schedule;
use crate::screencheck::{ScreenChecker, ScreenProbe};
use crate::status;
use crate::util;

pub struct Watchdog {
    pub settings: Settings,
    pub layout: Layout,
    pub emulator: Emulator,
    pub alas: Alas,
    pub logwatch: LogWatcher,
    pub emulator_start_time: Option<DateTime<Local>>,
    pending_full_cycle: Option<String>,
    pending_alas_restart: Option<String>,
    next_restart: Option<DateTime<Local>>,
    retry_at: Option<DateTime<Local>>,
    next_health: Option<DateTime<Local>>,
    next_status_log: Option<DateTime<Local>>,
    next_alas_restart_at: Option<DateTime<Local>>,
    next_stuck_trigger_at: Option<DateTime<Local>>,
    failures: u32,
    adb_fail: u32,
    emulator_missing: u32,
    alas_missing: u32,
    pub stop_requested: bool,
    cycle_count: u32,
    last_cycle: Option<Json>,
    started_at: DateTime<Local>,
    supervisor_installed: bool,
    self_restart_warned: bool,
    last_cooldown_warn: Option<DateTime<Local>>,
    cpu_sample: Option<(Instant, f64)>,
    cpu_pct_one_core: Option<f64>,
    screen_checker: ScreenChecker,
    screen_fail: u32,
    game_fail: u32,
    next_screen_check: Option<DateTime<Local>>,
    last_screen: Option<ScreenProbe>,
}

impl Watchdog {
    pub fn new(settings: Settings) -> Result<Watchdog, String> {
        let layout = detect_layout(&settings)?;
        let emulator = Emulator::new(&settings, &layout);
        let alas = Alas::new(settings.clone(), layout.clone());
        let logwatch = LogWatcher::new(&settings, &layout);
        let mut watchdog = Watchdog {
            screen_checker: ScreenChecker::new(&layout),
            settings,
            layout,
            emulator,
            alas,
            logwatch,
            emulator_start_time: None,
            pending_full_cycle: None,
            pending_alas_restart: None,
            next_restart: None,
            retry_at: None,
            next_health: None,
            next_status_log: None,
            next_alas_restart_at: None,
            next_stuck_trigger_at: None,
            failures: 0,
            adb_fail: 0,
            emulator_missing: 0,
            alas_missing: 0,
            stop_requested: false,
            cycle_count: 0,
            last_cycle: None,
            started_at: Local::now(),
            supervisor_installed: false,
            self_restart_warned: false,
            last_cooldown_warn: None,
            cpu_sample: crate::win32::self_cpu_seconds().map(|cpu| (Instant::now(), cpu)),
            cpu_pct_one_core: None,
            screen_fail: 0,
            game_fail: 0,
            next_screen_check: None,
            last_screen: None,
        };
        watchdog.supervisor_installed = supervisor_installed();
        watchdog.refresh_emulator_runtime();
        watchdog.print_layout();
        Ok(watchdog)
    }

    /// 只从系统 API 读取实例 PID/启动时间，不查询也不相信 MuMuManager 状态。
    pub fn refresh_emulator_runtime(&mut self) {
        let pid = self.emulator.sync_api_state();
        match pid {
            Some(pid) => {
                if let Some(created) = crate::win32::proc_create_time(pid) {
                    if self.emulator_start_time != Some(created) {
                        log::info!(
                            "[计划] 模拟器启动时间校正为 {}（系统 API pid={pid}）",
                            created.format("%Y-%m-%d %H:%M:%S")
                        );
                    }
                    self.emulator_start_time = Some(created);
                }
            }
            None => {
                self.emulator_start_time = None;
            }
        }
    }

    fn update_cpu_sample(&mut self) {
        let Some((then, then_cpu)) = self.cpu_sample else {
            self.cpu_sample = crate::win32::self_cpu_seconds().map(|cpu| (Instant::now(), cpu));
            return;
        };
        let now = Instant::now();
        let elapsed = now.duration_since(then).as_secs_f64();
        if elapsed < 2.0 {
            return;
        }
        if let Some(cpu) = crate::win32::self_cpu_seconds() {
            let pct = ((cpu - then_cpu) / elapsed * 100.0 * 100.0).round() / 100.0;
            self.cpu_pct_one_core = Some(pct);
            self.cpu_sample = Some((now, cpu));
        }
    }

    /// 自动巡检触发重启前先检查冷却期，避免“失败 → 立即再触发”的无限重启风暴。
    fn trigger_auto_full_cycle(&mut self, reason: impl Into<String>) {
        if self.pending_full_cycle.is_some() {
            return;
        }
        let reason = reason.into();
        if let Some(retry_at) = self.retry_at {
            if Local::now() < retry_at {
                let now = Local::now();
                if self
                    .last_cooldown_warn
                    .map(|last| (now - last).num_seconds() >= 300)
                    .unwrap_or(true)
                {
                    log::warn!(
                        "[计划] 检测到异常（{reason}），但处于重启冷却期，最早 {} 再重试",
                        retry_at.format("%H:%M:%S")
                    );
                    self.last_cooldown_warn = Some(now);
                }
                return;
            }
        }
        self.pending_full_cycle = Some(reason);
    }

    pub fn compute_next_restart(&self, now: DateTime<Local>) -> DateTime<Local> {
        schedule::compute_next_restart(
            now,
            &self.settings.restart_times,
            self.settings.restart_interval_hours,
            self.emulator_start_time,
        )
    }

    // ------------------------------------------------------------------
    // 重启流程
    // ------------------------------------------------------------------
    pub fn run_full_cycle(&mut self, reason: &str) -> bool {
        // 完整重启视为一次明确的“恢复运行”操作：清掉上次停止/退出留下的标记，
        // 否则第一步就会因为 manual_stop_pending() 直接中止。
        crate::watchdog::reset_stop_markers();
        self.stop_requested = false;
        log::info!("{}", "=".repeat(70));
        log::info!("[重启] 开始完整重启（原因：{reason}）");
        let started = Instant::now();
        let snapshot = self.logwatch.offsets_snapshot();
        let mut success = false;
        let result = (|| -> Result<(), String> {
            log::info!("[重启] 步骤 1/6：结束 Alas");
            self.alas.stop();
            if self.manual_stop_pending() {
                return Err("收到退出请求，已中止本次重启（Alas 已结束）".to_string());
            }
            log::info!("[重启] 步骤 2/6：关闭 MuMu 实例");
            self.emulator.shutdown()?;
            if self.manual_stop_pending() {
                return Err("收到退出请求，已中止本次重启（MuMu 已关闭）".to_string());
            }
            log::info!("[重启] 步骤 3/6：启动 MuMu 实例");
            // 按配置的焦点策略启动保护：minimize / hide_window / hook。
            let mut focus_guard = crate::focus_guard::FocusGuard::start(
                self.settings.focus_mode,
                self.settings.focus_hook_dll_path(),
            );
            log::info!(
                "[重启] 焦点策略: {}",
                self.settings.focus_mode.as_str()
            );
            let emulator_pid = self.emulator.launch_guarded(Some(&mut focus_guard))?;
            log::info!("[重启] 系统 API 确认 MuMu 已启动 pid={emulator_pid}");
            self.refresh_emulator_runtime();
            if self.manual_stop_pending() {
                return Err("收到退出请求，已中止本次重启（MuMu 已启动）".to_string());
            }
            log::info!("[重启] 步骤 4/6：等待 ADB 恢复");
            self.emulator.wait_adb_ready()?;
            if self.manual_stop_pending() {
                return Err("收到退出请求，已中止本次重启（ADB 已恢复）".to_string());
            }
            log::info!("[重启] 步骤 5/6：启动 Alas");
            self.alas.bring_up()?;
            if self.manual_stop_pending() {
                return Err("收到退出请求，已中止本次重启（Alas 已启动）".to_string());
            }
            // UI 已就绪：停止焦点保护，并做对应收尾（清开关 + 最小化）。
            focus_guard.finish();
            log::info!("[重启] 步骤 6/6：等待游戏脚本自动开始");
            let electron_alive = || self.alas.electron_main_pid().is_some();
            let webui_ok = || self.alas.webui_ok();
            let mut offsets = snapshot.clone();
            self.logwatch.wait_scheduler_started(
                &mut offsets,
                &electron_alive,
                &webui_ok,
                self.settings.scheduler_start_timeout,
            )?;
            self.logwatch.restore_offsets(offsets);
            Ok(())
        })();
        match result {
            Ok(()) => {
                success = true;
                self.failures = 0;
                self.cycle_count += 1;
                self.reset_after_boot();
                self.logwatch.note_scheduler_started();
                self.last_cycle = Some(json!({
                    "time": util::now_text(),
                    "ok": true,
                    "reason": reason,
                    "duration_seconds": started.elapsed().as_secs(),
                }));
                log::info!(
                    "[重启] 完整重启成功，用时 {}",
                    util::fmt_duration(started.elapsed().as_secs_f64())
                );
            }
            Err(err) => {
                log::error!("[重启] 失败: {err}");
                self.last_cycle = Some(json!({
                    "time": util::now_text(),
                    "ok": false,
                    "reason": reason,
                    "error": err,
                    "duration_seconds": started.elapsed().as_secs(),
                }));
            }
        }
        self.log_emulator_memory("重启后");
        self.log_status_snapshot();
        log::info!("{}", "=".repeat(70));
        success
    }

    pub fn restart_alas_only(&mut self, reason: &str) -> bool {
        log::info!("{}", "=".repeat(70));
        log::info!("[重启] 开始重启 Alas（原因：{reason}，不重启模拟器）");
        let started = Instant::now();
        let snapshot = self.logwatch.offsets_snapshot();
        let result = (|| -> Result<(), String> {
            self.alas.stop();
            if self.manual_stop_pending() {
                return Err("收到退出请求，已中止重启 Alas（进程已结束）".to_string());
            }
            self.alas.bring_up()?;
            if self.manual_stop_pending() {
                return Err("收到退出请求，已中止重启 Alas（进程已启动）".to_string());
            }
            let electron_alive = || self.alas.electron_main_pid().is_some();
            let webui_ok = || self.alas.webui_ok();
            let mut offsets = snapshot.clone();
            self.logwatch.wait_scheduler_started(
                &mut offsets,
                &electron_alive,
                &webui_ok,
                self.settings.scheduler_start_timeout,
            )?;
            self.logwatch.restore_offsets(offsets);
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.failures = 0;
                self.logwatch.note_scheduler_started();
                log::info!(
                    "[重启] Alas 重启成功，用时 {}",
                    util::fmt_duration(started.elapsed().as_secs_f64())
                );
                self.log_status_snapshot();
                true
            }
            Err(err) => {
                log::error!("[重启] Alas 重启失败: {err}");
                log::info!("{}", "=".repeat(70));
                false
            }
        }
    }

    fn reset_after_boot(&mut self) {
        // 新实例不能继承重启前的连续失败次数，给游戏一个检测周期进入前台。
        self.adb_fail = 0;
        self.emulator_missing = 0;
        self.alas_missing = 0;
        self.screen_fail = 0;
        self.game_fail = 0;
        self.last_screen = None;
        self.next_screen_check = Some(
            Local::now()
                + Duration::from_secs(self.settings.screen_check_interval_seconds.max(20)),
        );
    }

    pub fn ensure_running_on_start(&mut self) -> Result<(), String> {
        log::info!("[启动] 检查初始运行环境...");
        self.refresh_emulator_runtime();
        let emulator_needs_start = !self.emulator.api_instance_alive();
        let alas_needs_start = self.alas.electron_main_pid().is_none();
        let mut focus_guard = if emulator_needs_start || alas_needs_start {
            Some(crate::focus_guard::FocusGuard::start(
                self.settings.focus_mode,
                self.settings.focus_hook_dll_path(),
            ))
        } else {
            None
        };
        if !self.emulator.api_instance_alive() {
            log::info!("[启动] 系统 API 确认模拟器未运行，正在启动");
            let pid = self.emulator.launch_guarded(focus_guard.as_mut())?;
            log::info!("[启动] 系统 API 确认模拟器已启动 pid={pid}");
            self.refresh_emulator_runtime();
        }
        if self.emulator.adb_state() != "device" {
            log::info!("[启动] ADB 状态异常，尝试恢复连接");
            self.emulator.wait_adb_ready()?;
        }
        if let Some(pid) = self.alas.electron_main_pid() {
            log::info!("[启动] Alas 已在运行（Electron PID {pid}）");
            if !self.alas.webui_ok() {
                log::warn!("[启动] WebUI 暂时不可访问，交由巡检继续处理");
            }
            if let Some(guard) = focus_guard {
                guard.finish();
            }
            return Ok(());
        }
        log::info!("[启动] Alas 未运行，正在启动");
        let snapshot = self.logwatch.offsets_snapshot();
        self.alas.stop();
        self.alas.bring_up()?;
        let electron_alive = || self.alas.electron_main_pid().is_some();
        let webui_ok = || self.alas.webui_ok();
        let mut offsets = snapshot.clone();
        self.logwatch.wait_scheduler_started(
            &mut offsets,
            &electron_alive,
            &webui_ok,
            self.settings.scheduler_start_timeout,
        )?;
        self.logwatch.restore_offsets(offsets);
        if let Some(guard) = focus_guard {
            guard.finish();
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // 巡检
    // ------------------------------------------------------------------
    pub fn reload_config(&mut self) -> Result<(), String> {
        let settings = crate::reload::read_settings(&self.settings.path)?;
        let layout = detect_layout(&settings)?;
        let same_target = self.layout.alas_root == layout.alas_root
            && self.layout.mumu_manager == layout.mumu_manager
            && self.layout.instance == layout.instance
            && self.layout.configs == layout.configs
            && self.layout.serial == layout.serial;
        // Prepare every dependent object before committing. No stop/launch calls.
        let mut emulator = Emulator::new(&settings, &layout);
        let alas = Alas::new(settings.clone(), layout.clone());
        let logwatch = if same_target {
            None
        } else {
            Some(LogWatcher::new(&settings, &layout))
        };
        logger::reconfigure(&settings.log_dir, &settings.log_level, settings.keep_days)?;
        if same_target {
            emulator.last_pid = self.emulator.last_pid;
        }
        self.settings = settings;
        self.layout = layout;
        self.screen_checker = ScreenChecker::new(&self.layout);
        self.emulator = emulator;
        self.alas = alas;
        if let Some(logwatch) = logwatch {
            self.logwatch = logwatch;
            self.emulator_start_time = None;
            self.adb_fail = 0;
            self.emulator_missing = 0;
            self.alas_missing = 0;
            self.screen_fail = 0;
            self.game_fail = 0;
            self.next_screen_check = None;
            self.last_screen = None;
            self.pending_full_cycle = None;
            self.pending_alas_restart = None;
            self.retry_at = None;
            self.next_alas_restart_at = None;
            self.next_stuck_trigger_at = None;
            self.failures = 0;
        }
        self.refresh_emulator_runtime();
        let now = Local::now();
        self.next_restart = Some(
            schedule::apply_startup_grace(
                self.compute_next_restart(now),
                now,
                self.settings.startup_grace_minutes,
            )
            .0,
        );
        self.next_health =
            Some(now + chrono::Duration::seconds(self.settings.check_interval as i64));
        self.next_status_log =
            Some(now + chrono::Duration::seconds(self.settings.status_log_seconds as i64));
        log::info!("[配置] 热重载成功，计划已重算；未执行启动时重启");
        let payload = self.collect_status();
        status::write_status(&self.settings, &payload);
        Ok(())
    }

    fn handle_reload(&mut self) {
        let path = crate::reload::request_path();
        let Ok(text) = fs::read_to_string(&path) else {
            return;
        };
        let _ = fs::remove_file(path);
        let Ok(request) = serde_json::from_str::<crate::reload::Request>(&text) else {
            log::warn!("[配置] 无效的热重载请求");
            return;
        };
        let result = if request.pid != std::process::id() {
            Err("看门狗进程已变化，请重新请求热重载".into())
        } else if !same_config_path(&request.path, &self.settings.path) {
            Err("后台使用另一份配置，不能热重载此文件".into())
        } else {
            self.reload_config()
        };
        let ok = result.is_ok();
        let message = result
            .err()
            .unwrap_or_else(|| "后台热重载成功，配置已生效".into());
        if !ok {
            log::error!("[配置] 热重载失败，保留原配置：{message}");
        }
        let reply = crate::reload::Reply {
            id: request.id,
            pid: std::process::id(),
            ok,
            message,
        };
        if let Err(err) = crate::reload::write_json(&crate::reload::reply_path(), &reply) {
            log::error!("[配置] 写入重载结果失败：{err}");
        }
    }

    fn handle_flags(&mut self) {
        // 完整重启优先于停止标记：显式重启视为恢复运行，先清掉旧的 stop/manual_stop，
        // 避免“点了完整重启却因为上一条 stop.flag 直接中止”。
        if constants::flag_full_restart().exists() {
            let _ = fs::remove_file(constants::flag_full_restart());
            crate::watchdog::reset_stop_markers();
            self.stop_requested = false;
            self.pending_full_cycle = Some("手动请求完整重启".to_string());
            self.handle_reload();
            return;
        }
        if constants::flag_stop().exists() {
            let _ = fs::remove_file(constants::flag_stop());
            let _ = fs::write(constants::manual_stop_flag(), util::now_text());
            log::info!("收到停止请求：结束其它看门狗进程，准备退出");
            kill_other_watchdog_processes();
            self.stop_requested = true;
            return;
        }
        self.handle_reload();
        if constants::flag_alas_restart().exists() {
            let _ = fs::remove_file(constants::flag_alas_restart());
            self.pending_alas_restart = Some("手动请求重启 Alas".to_string());
        }
    }

    fn manual_stop_pending(&self) -> bool {
        self.stop_requested || constants::flag_stop().exists()
    }

    fn tick(&mut self) {
        let now = Local::now();
        self.handle_flags();
        if self.stop_requested {
            return;
        }

        if let Some(reason) = self.pending_full_cycle.take() {
            if self.run_full_cycle(&reason) {
                self.retry_at = None;
                let now = Local::now();
                let mut next = self.compute_next_restart(now);
                // 防御：任何情况下都不允许把“下次重启”设成过去时间，否则会立刻再次重启。
                if next < now + chrono::Duration::seconds(60) {
                    log::warn!(
                        "[计划] 计算出的下次重启时间 {} 不是未来时间，自动顺延",
                        next.format("%Y-%m-%d %H:%M:%S")
                    );
                    let interval_seconds =
                        (self.settings.restart_interval_hours.max(0.1) * 3600.0) as i64;
                    next = now + chrono::Duration::seconds(interval_seconds.max(60));
                }
                self.next_restart = Some(next);
                log::info!("[计划] 下一次定时重启: {}", schedule::format_local(next));
                self.sync_status_next_restart();
            } else {
                self.failures += 1;
                let multiplier = 1u64 << std::cmp::min(self.failures.saturating_sub(1), 4);
                let delay = if self.failures >= 10 {
                    // 连续失败很多次，降低重试频率并要求人工检查 MuMu，避免重启风暴。
                    3600
                } else {
                    (self.settings.retry_delay * multiplier).min(1800)
                };
                let retry_at = Local::now() + chrono::Duration::seconds(delay as i64);
                self.retry_at = Some(retry_at);
                log::warn!(
                    "[计划] 重启失败，将在 {}（{delay} 秒后）重试；冷却期内不再由巡检自动触发（连续失败 {} 次）",
                    retry_at.format("%H:%M:%S"),
                    self.failures
                );
            }
            return;
        }

        if let Some(reason) = self.pending_alas_restart.take() {
            if !self.emulator_quick_ok() {
                self.pending_full_cycle = Some("重启 Alas 前发现模拟器/ADB 异常".to_string());
                return;
            }
            if self.restart_alas_only(&reason) {
                self.next_alas_restart_at = Some(
                    Local::now() + chrono::Duration::seconds(self.settings.alas_restart_cooldown),
                );
            } else {
                self.retry_at = Some(
                    Local::now() + chrono::Duration::seconds(self.settings.retry_delay as i64),
                );
            }
            return;
        }

        if let Some(retry_at) = self.retry_at {
            if now >= retry_at {
                self.retry_at = None;
                self.pending_full_cycle = Some("失败重试".to_string());
                return;
            }
        }

        if let Some(next) = self.next_restart {
            if now >= next {
                self.next_restart = None;
                self.pending_full_cycle = Some("定时重启".to_string());
                return;
            }
        }

        if self.next_health.map(|next| now >= next).unwrap_or(true) {
            self.next_health =
                Some(now + chrono::Duration::seconds(self.settings.check_interval as i64));
            self.health_check();
        }

        if self.next_status_log.map(|next| now >= next).unwrap_or(true) {
            self.next_status_log =
                Some(now + chrono::Duration::seconds(self.settings.status_log_seconds as i64));
            self.log_status_snapshot();
        }
    }

    pub fn run(&mut self) {
        if self.settings.restart_on_start {
            log::info!("[计划] restart_on_start = true，启动后立即完整重启");
            self.pending_full_cycle = Some("启动时立即重启".to_string());
        } else {
            let now = Local::now();
            let (next, graced) = schedule::apply_startup_grace(
                self.compute_next_restart(now),
                now,
                self.settings.startup_grace_minutes,
            );
            self.next_restart = Some(next);
            if graced {
                log::info!(
                    "[计划] 模拟器已运行较久，计划重启时间已到；为安全起见等待 {} 分钟后再执行",
                    self.settings.startup_grace_minutes
                );
            }
            log::info!("[计划] 下一次定时重启: {}", schedule::format_local(next));
            if self.settings.ensure_running_on_start {
                if let Err(err) = self.ensure_running_on_start() {
                    log::error!("[启动] 初始环境准备失败: {err}");
                }
            }
        }
        log::info!("[运行] 看门狗已开始运行");
        self.next_status_log =
            Some(Local::now() + chrono::Duration::seconds(self.settings.status_log_seconds as i64));
        self.next_health =
            Some(Local::now() + chrono::Duration::seconds(self.settings.check_interval as i64));
        self.log_status_snapshot();
        while !self.stop_requested {
            self.tick();
            if self.stop_requested {
                break;
            }
            std::thread::sleep(Duration::from_millis(1500));
        }
        log::info!("[运行] 看门狗已退出");
    }

    // ------------------------------------------------------------------
    // 状态输出
    // ------------------------------------------------------------------
    pub fn collect_status(&self) -> Json {
        let mut payload = status::build_status(
            &self.settings,
            &self.layout,
            &self.emulator,
            &self.alas,
            &self.logwatch,
            self.next_restart,
            self.cycle_count,
            self.failures,
            &self.last_cycle,
            self.started_at,
        );
        if let Some(pct) = self.cpu_pct_one_core {
            payload["watchdog"]["self_cpu_pct_one_core"] = json!(pct);
        }
        if let Some(screen) = &self.last_screen {
            payload["screen"] = screen.to_json();
        }
        payload
    }

    pub fn write_status_json(&self) {
        status::write_status(&self.settings, &self.collect_status());
    }

    pub fn log_status_snapshot(&mut self) {
        self.update_cpu_sample();
        self.refresh_emulator_runtime();
        let payload = self.collect_status();
        for line in status::format_lines(&payload, self.next_restart) {
            if line.contains("查询失败") {
                log::warn!("{line}");
            } else {
                log::info!("{line}");
            }
        }
        status::write_status(&self.settings, &payload);
        let tip = format!(
            "MuMu + Alas 看门狗（运行中） | 下次重启: {}",
            self.next_restart
                .map(|time| time.format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_else(|| "尚未安排".to_string())
        );
        crate::tray::set_tip(&tip);
        self.check_self_restart(&payload);
    }

    fn check_self_restart(&mut self, payload: &Json) {
        let working_set = payload
            .pointer("/watchdog/self_working_set_mb")
            .and_then(|value| value.as_f64())
            .unwrap_or(0.0);
        let handles = payload
            .pointer("/watchdog/self_handles")
            .and_then(|value| value.as_u64())
            .unwrap_or(0) as u32;
        let uptime_hours = payload
            .pointer("/watchdog/uptime_seconds")
            .and_then(|value| value.as_i64())
            .unwrap_or(0) as f64
            / 3600.0;
        let mut reasons: Vec<String> = Vec::new();
        if self.settings.self_restart_memory_mb > 0
            && working_set > self.settings.self_restart_memory_mb as f64
        {
            reasons.push(format!(
                "内存 {working_set:.0} MB > {} MB",
                self.settings.self_restart_memory_mb
            ));
        }
        if self.settings.self_restart_handles > 0 && handles > self.settings.self_restart_handles {
            reasons.push(format!(
                "句柄 {handles} > {}",
                self.settings.self_restart_handles
            ));
        }
        if self.settings.self_restart_after_hours > 0
            && uptime_hours > self.settings.self_restart_after_hours as f64
        {
            reasons.push(format!(
                "运行 {uptime_hours:.1} 小时 > {} 小时",
                self.settings.self_restart_after_hours
            ));
        }
        if reasons.is_empty() {
            return;
        }
        // 监督者任务可能在看门狗启动之后才安装/移除，这里按需刷新，避免误判而放弃自重启。
        self.supervisor_installed = supervisor_installed();
        let reason = reasons.join("；");
        if self.supervisor_installed {
            log::warn!("[自监控] 触发有序自重启：{reason}（由计划任务监督者拉起）");
            std::process::exit(0);
        }
        if !self.self_restart_warned {
            self.self_restart_warned = true;
            log::warn!(
                "[自监控] 资源超阈值（{reason}），但未安装监督者任务；为避免看门狗停摆，本次不退出。请执行 --install-supervisor"
            );
        }
    }

    /// 状态快照 5 分钟才写一次；重启成功后立即把新的下次重启时间同步到 status.json。
    fn sync_status_next_restart(&self) {
        if !self.settings.write_status_json {
            return;
        }
        let path = constants::status_json();
        let Some(mut value) = util::read_json(&path) else {
            return;
        };
        value["watchdog"]["next_restart"] = json!(self
            .next_restart
            .map(|time| time.format("%Y-%m-%d %H:%M:%S").to_string()));
        value["watchdog"]["time"] = json!(util::now_text());
        util::atomic_write_json(&path, &value);
    }

    fn log_emulator_memory(&self, tag: &str) {
        if let Some((working_set, private)) = self.emulator.memory_usage() {
            log::info!(
                "[{tag}] MuMu 内存: 前台内存 {working_set:.2} GB, 私有内存 {private:.2} GB"
            );
        }
    }
}

fn same_config_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

