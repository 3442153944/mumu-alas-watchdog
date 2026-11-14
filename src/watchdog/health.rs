use super::*;

impl Watchdog {
    pub(super) fn health_check(&mut self) {
        let texts = self.logwatch.scan();
        self.logwatch.analyze(&texts);
        self.update_cpu_sample();
        self.refresh_emulator_runtime();

        // 唯一可信来源：系统 API 进程表。
        if self.emulator.api_instance_alive() {
            self.emulator_missing = 0;
        } else {
            self.emulator_missing += 1;
            log::warn!(
                "[巡检] 系统 API 未找到 MuMuNxDevice 进程（{}/2）",
                self.emulator_missing
            );
            if self.emulator_missing >= 2 && self.settings.restart_if_emulator_down {
                self.trigger_auto_full_cycle("系统 API 未找到模拟器进程");
            }
            return;
        }

        if self.settings.mumu_memory_limit_gb > 0.0 {
            if let Some((_working_set, private_gb)) = self.emulator.memory_usage() {
                if private_gb > self.settings.mumu_memory_limit_gb {
                    log::warn!(
                        "[巡检] 模拟器私有内存 {:.2} GB 超过阈值 {:.2} GB，触发提前重启",
                        private_gb,
                        self.settings.mumu_memory_limit_gb
                    );
                    self.trigger_auto_full_cycle(format!(
                        "模拟器私有内存超限（{private_gb:.2} GB）"
                    ));
                    return;
                }
            }
        }

        let (state, adb_ms) = self.emulator.timed_adb_state();
        if state != "device" {
            self.adb_fail += 1;
            log::warn!(
                "[巡检] ADB 连接异常（{}/{}），当前: {}（{} ms）",
                self.adb_fail,
                self.settings.adb_fail_threshold,
                if state.is_empty() {
                    "无响应"
                } else {
                    &state
                },
                adb_ms
            );
            self.emulator
                .adb(&["connect", &self.emulator.serial], Duration::from_secs(30));
            if self.adb_fail >= self.settings.adb_fail_threshold {
                self.trigger_auto_full_cycle("ADB 连接丢失");
            }
            return;
        }
        self.adb_fail = 0;
        if self.settings.screen_check && self.screen_check_due() {
            if self.check_screen() {
                return;
            }
        }
        self.check_alas_alive();
        self.check_task_stuck();
    }

    fn screen_check_due(&self) -> bool {
        self.next_screen_check
            .map(|next| Local::now() >= next)
            .unwrap_or(true)
    }

    /// ADB 截图 + 游戏存活检测；返回 true 表示已经触发完整重启。
    pub(super) fn check_screen(&mut self) -> bool {
        let probe = self.screen_checker.probe();
        self.next_screen_check = Some(
            Local::now()
                + Duration::from_secs(self.settings.screen_check_interval_seconds.max(20)),
        );
        if !probe.screen_ok {
            self.screen_fail += 1;
            log::warn!(
                "[截图] 模拟器画面异常（{}/{}）: {}",
                self.screen_fail,
                self.settings.screen_fail_threshold,
                probe.detail
            );
            if self.screen_fail >= self.settings.screen_fail_threshold {
                self.last_screen = Some(probe);
                self.trigger_auto_full_cycle("模拟器画面异常（截图黑屏/失败）");
                return true;
            }
        } else {
            if self.screen_fail > 0 {
                log::info!("[截图] 模拟器画面已恢复正常");
            }
            self.screen_fail = 0;
        }
        if !probe.game_ok {
            self.game_fail += 1;
            log::warn!(
                "[截图] 未发现游戏进程（{}/{}）: {}",
                self.game_fail,
                self.settings.game_fail_threshold,
                probe.detail
            );
            if self.game_fail >= self.settings.game_fail_threshold {
                self.last_screen = Some(probe);
                self.trigger_auto_full_cycle("游戏进程/画面异常");
                return true;
            }
        } else {
            if self.game_fail > 0 {
                log::info!("[截图] 游戏进程已恢复");
            }
            self.game_fail = 0;
            log::info!(
                "[截图] 画面正常 {}x{} 非黑屏 {:.1}% | 游戏 {} pid={:?} 前台={}",
                probe.width,
                probe.height,
                probe.non_black_ratio * 100.0,
                probe.game_package.as_deref().unwrap_or("?"),
                probe.game_pid,
                probe.foreground
            );
        }
        self.last_screen = Some(probe);
        false
    }

    fn check_alas_alive(&mut self) {
        let main = self.alas.electron_main_pid();
        let (webui_ok, webui_ms) = self.alas.webui_status();
        if main.is_some() && webui_ok {
            self.alas_missing = 0;
            return;
        }
        self.alas_missing += 1;
        log::warn!(
            "[巡检] Alas 未正常运行（第 {} 次：Electron={}，WebUI={}，响应 {} ms）",
            self.alas_missing,
            if main.is_some() { "在" } else { "无" },
            if webui_ok { "正常" } else { "异常" },
            webui_ms
        );
        if self.alas_missing < 2 {
            return;
        }
        if self.logwatch.manual_stopped {
            return;
        }
        if !self.settings.restart_alas_if_closed {
            return;
        }
        if let Some(next) = self.next_alas_restart_at {
            if Local::now() < next {
                return;
            }
        }
        self.pending_alas_restart = Some("Alas 进程/WebUI 丢失".to_string());
        self.next_alas_restart_at =
            Some(Local::now() + chrono::Duration::seconds(self.settings.alas_restart_cooldown));
    }

    fn check_task_stuck(&mut self) {
        if self.settings.task_stuck_minutes <= 0 {
            return;
        }
        let now = Local::now();
        let mut candidate: Option<(String, String, Option<DateTime<Local>>, i64)> = None;
        for (config, state) in self.logwatch.task_state.iter() {
            let Some(task) = state.current_task.clone() else {
                continue;
            };
            let Some(last) = state.last_activity.or(state.task_started) else {
                continue;
            };
            let idle_minutes = (now - last).num_minutes();
            if idle_minutes < self.settings.task_stuck_minutes {
                continue;
            }
            candidate = Some((config.clone(), task, state.task_started, idle_minutes));
            break;
        }
        let Some((config, task, task_started, idle_minutes)) = candidate else {
            return;
        };
        if self
            .logwatch
            .mark_stuck_once(&config, &task, task_started.as_ref())
        {
            log::warn!("[巡检] 任务 {task} 已 {idle_minutes} 分钟没有任何日志输出，疑似卡死");
        }
        if self.settings.restart_on_task_stuck {
            let allowed = self
                .next_stuck_trigger_at
                .map(|next| now >= next)
                .unwrap_or(true);
            if allowed {
                self.pending_full_cycle =
                    Some(format!("任务 {task} 疑似卡死（{idle_minutes} 分钟无日志）"));
                self.next_stuck_trigger_at =
                    Some(now + chrono::Duration::seconds(self.settings.task_stuck_cooldown));
            }
        }
    }

    // ------------------------------------------------------------------
    // 控制文件 / 主循环
    // ------------------------------------------------------------------
    pub(super) fn emulator_quick_ok(&self) -> bool {
        self.emulator.api_instance_alive() && self.emulator.adb_state() == "device"
    }

}

