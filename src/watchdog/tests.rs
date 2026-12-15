use super::*;

#[cfg(test)]
mod reload_tests {
    use super::*;
    #[test]
    fn reload_changes_live_settings_without_startup_actions_and_rolls_back_errors() {
        // Empty executable fixtures fail read-only queries immediately. They cannot
        // launch an emulator, ADB or Alas, and no real application paths are used.
        let root = std::env::temp_dir().join(format!("muw-live-reload-{}", std::process::id()));
        fs::create_dir_all(root.join("config")).unwrap();
        for name in ["alas.py", "gui.py", "Alas.exe", "manager.exe", "adb.exe"] {
            fs::write(root.join(name), "").unwrap();
        }
        fs::write(root.join("config/alas.json"), "{}").unwrap();
        fs::write(
            root.join("config/deploy.yaml"),
            "Deploy:\n  Webui:\n    WebuiPort: 9\n",
        )
        .unwrap();
        let path = root.join("config.yml");
        let mut raw: serde_yaml::Value =
            serde_yaml::from_str(crate::config::DEFAULT_CONFIG_TEXT).unwrap();
        raw["paths"]["alas_root"] = serde_yaml::to_value(&root).unwrap();
        raw["paths"]["mumu_manager"] = serde_yaml::to_value(root.join("manager.exe")).unwrap();
        raw["paths"]["adb_exe"] = serde_yaml::to_value(root.join("adb.exe")).unwrap();
        raw["paths"]["mumu_instance"] = serde_yaml::to_value(0).unwrap();
        raw["logging"]["dir"] = serde_yaml::to_value(root.join("logs")).unwrap();
        raw["monitor"]["write_status_json"] = serde_yaml::Value::Bool(false);
        fs::write(&path, serde_yaml::to_string(&raw).unwrap()).unwrap();
        let mut watchdog = Watchdog::new(Settings::load(&path).unwrap()).unwrap();
        watchdog.logwatch.manual_stopped = true;
        watchdog.adb_fail = 2;
        let started_at = watchdog.started_at;
        raw["focus"]["mode"] = serde_yaml::to_value("hide_window").unwrap();
        raw["schedule"]["restart_interval_hours"] = serde_yaml::to_value(12).unwrap();
        raw["schedule"]["restart_on_start"] = serde_yaml::Value::Bool(true);
        raw["health"]["check_interval_seconds"] = serde_yaml::to_value(120).unwrap();
        fs::write(&path, serde_yaml::to_string(&raw).unwrap()).unwrap();
        watchdog.reload_config().unwrap();
        assert_eq!(watchdog.settings.focus_mode, crate::focus_guard::FocusMode::HideWindow);
        assert_eq!(watchdog.settings.restart_interval_hours, 12.0);
        assert_eq!(watchdog.settings.check_interval, 120);
        assert_eq!(watchdog.emulator.instance, 0);
        assert!(watchdog.pending_full_cycle.is_none());
        assert!(watchdog.logwatch.manual_stopped);
        assert_eq!(watchdog.adb_fail, 2);
        assert_eq!(watchdog.started_at, started_at);
        let next = watchdog.next_restart;
        fs::write(&path, "health: {check_interval_seconds: broken}").unwrap();
        assert!(watchdog.reload_config().is_err());
        assert_eq!(watchdog.settings.check_interval, 120);
        assert_eq!(watchdog.next_restart, next);
        assert!(watchdog.logwatch.manual_stopped);
        watchdog.screen_fail = 6;
        watchdog.game_fail = 5;
        let now = Local::now();
        watchdog.reset_after_boot();
        assert_eq!((watchdog.screen_fail, watchdog.game_fail, watchdog.adb_fail), (0, 0, 0));
        assert!(watchdog.next_screen_check.unwrap() >= now + Duration::from_secs(20));
        drop(watchdog);
        fs::remove_dir_all(root).unwrap();
    }
}

