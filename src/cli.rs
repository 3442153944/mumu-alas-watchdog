//! CLI 入口与子命令。

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;

use crate::config::Settings;
use crate::constants;
use crate::logger;
use crate::outln;
use crate::util;
use crate::watchdog::{self, Watchdog};

#[derive(Parser, Debug)]
#[command(
    name = "MuMuAlasWatchdog",
    version,
    about = "MuMu 模拟器 + Alas 自动重启看门狗（Rust + egui）",
    long_about = None
)]
struct Cli {
    /// 打开 GUI 控制台（默认）
    #[arg(long)]
    gui: bool,
    /// 前台 CLI 守护模式（控制台日志，调试用）
    #[arg(long)]
    cli: bool,
    /// 内部使用：后台守护进程
    #[arg(long, hide = true)]
    daemon: bool,
    /// 后台启动看门狗（无窗口）
    #[arg(long)]
    start: bool,
    /// 停止正在运行的看门狗
    #[arg(long)]
    stop: bool,
    /// 只读检查当前状态
    #[arg(long)]
    check: bool,
    /// 立即做一次 ADB 截图 + 游戏存活检测
    #[arg(long = "probe-screen")]
    probe_screen: bool,
    /// 立即执行一次完整重启
    #[arg(long = "restart-now")]
    restart_now: bool,
    /// 只重启 Alas（不重启模拟器）
    #[arg(long = "restart-alas-now")]
    restart_alas_now: bool,
    /// 实测指定 MuMu 实例的启动/关闭（不影响 Alas）
    #[arg(long = "test-emulator", value_name = "INDEX")]
    test_emulator: Option<u32>,
    /// 配合 --test-emulator：测试后不关闭实例
    #[arg(long = "keep-running")]
    keep_running: bool,
    /// 安装开机自启
    #[arg(long = "install-autostart")]
    install_autostart: bool,
    /// 移除开机自启
    #[arg(long = "uninstall-autostart")]
    uninstall_autostart: bool,
    /// 安装监督者计划任务（每 2 分钟 --ensure）
    #[arg(long = "install-supervisor")]
    install_supervisor: bool,
    /// 移除监督者计划任务
    #[arg(long = "uninstall-supervisor")]
    uninstall_supervisor: bool,
    /// 内部使用：若看门狗未运行则拉起（监督者调用）
    #[arg(long, hide = true)]
    ensure: bool,
    /// 内部使用：已尝试过 UAC 提权，避免重复循环
    #[arg(long = "elevation-attempted", hide = true)]
    elevation_attempted: bool,
    /// 配置文件路径
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
}

fn needs_admin(cli: &Cli) -> bool {
    if cli.elevation_attempted {
        return true;
    }
    // 监督者任务本身应以 HIGHEST 运行；--ensure 不再触发 UAC，否则后台会反复弹窗。
    if cli.ensure {
        return false;
    }
    // 只读/停止/自启快捷方式操作不需要管理员权限。
    if cli.check || cli.stop || cli.install_autostart || cli.uninstall_autostart || cli.probe_screen
    {
        return false;
    }
    true
}

/// 需要管理员权限时自动通过 UAC 重新启动自己；返回 Some(exit_code) 表示当前进程应结束。
fn maybe_elevate(cli: &Cli) -> Option<i32> {
    if !needs_admin(cli) || crate::win32::is_admin() {
        return None;
    }
    if std::env::var("MUW_NO_ELEVATE").is_ok() {
        return None;
    }
    if cli.elevation_attempted {
        crate::win32::show_error(
            "看门狗需要管理员权限才能完整结束 MuMu 进程并安装高权限监督任务。\n请右键程序选择“以管理员身份运行”。",
        );
        return Some(5);
    }
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    args.push("--elevation-attempted".to_string());
    match crate::win32::relaunch_as_admin(&args) {
        Ok(()) => Some(0),
        Err(err) => {
            crate::win32::show_error(&format!("{err}\n请右键程序选择“以管理员身份运行”。"));
            Some(5)
        }
    }
}

fn load_settings(config: &Option<PathBuf>) -> Result<Settings, String> {
    let path = config.clone().unwrap_or_else(constants::config_path);
    Settings::load(&path)
}

fn init_logger(settings: &Settings) {
    logger::init(&settings.log_dir, &settings.log_level, true);
}

fn spawn_daemon(config: &Option<PathBuf>) -> Result<u32, String> {
    let mut args: Vec<String> = vec!["--daemon".to_string()];
    if let Some(config) = config {
        args.push("--config".to_string());
        args.push(config.to_string_lossy().to_string());
    }
    let pid = util::spawn_process(
        constants::app_path(),
        &args,
        Some(constants::wd_dir()),
        false,
        true,
        true,
    )
    .map_err(|err| format!("启动后台进程失败: {err}"))?;
    match util::wait_pid_file(&constants::pid_file(), Duration::from_secs(10)) {
        Some(watcher_pid) => Ok(watcher_pid),
        None => Err(format!(
            "后台进程已创建（PID {pid}），但未检测到 watchdog.pid"
        )),
    }
}

fn cmd_start(config: &Option<PathBuf>) -> Result<(), String> {
    crate::watchdog::reset_stop_markers();
    if let Some(pid) = util::watcher_running_pid() {
        outln!("看门狗已经在运行（PID {pid}），无需重复启动");
        return Ok(());
    }
    let pid = spawn_daemon(config)?;
    outln!("看门狗已在后台启动（PID {pid}）");
    outln!("  日志目录: {}", constants::wd_dir().join("logs").display());
    outln!("  查看状态: --check    停止: --stop");
    Ok(())
}

fn cmd_ensure(config: &Option<PathBuf>) {
    if crate::watchdog::manual_stop_requested() {
        outln!("监督者: 检测到手动停止标记，跳过自动拉起（执行 --start 恢复）");
        return;
    }
    if util::watcher_running_pid().is_some() {
        return;
    }
    match spawn_daemon(config) {
        Ok(pid) => outln!("监督者: 看门狗未运行，已拉起（PID {pid}）"),
        Err(err) => outln!("监督者: 拉起失败: {err}"),
    }
}

fn cmd_stop() -> Result<(), String> {
    // 先记录 PID，再写停止标记：守护可能在标记写入后 1 秒内就退出并删除 pid 文件。
    let running_pid = util::watcher_running_pid();
    crate::watchdog::request_manual_shutdown_from_cli();
    let Some(pid) = running_pid else {
        for path in [
            constants::pid_file(),
            constants::flag_stop(),
            constants::flag_full_restart(),
            constants::flag_alas_restart(),
            constants::stop_requester_file(),
        ] {
            let _ = fs::remove_file(path);
        }
        crate::watchdog::kill_other_watchdog_processes();
        outln!("看门狗未在运行；已写入手动停止标记（监督者不会自动拉起）");
        return Ok(());
    };
    outln!("已发送停止请求（PID {pid}），正在结束守护进程与 GUI...");
    let deadline = std::time::Instant::now() + Duration::from_secs(300);
    while std::time::Instant::now() < deadline {
        if !crate::win32::is_pid_alive(pid) {
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    if crate::win32::is_pid_alive(pid) {
        outln!("看门狗 300 秒内未退出，强制结束（状态可能不完整）");
        util::taskkill_tree(pid);
        std::thread::sleep(Duration::from_secs(1));
    }
    // 守护退出前已负责结束 GUI；这里再兜底清理一次。
    crate::watchdog::kill_other_watchdog_processes();
    for path in [
        constants::pid_file(),
        constants::flag_stop(),
        constants::flag_full_restart(),
        constants::flag_alas_restart(),
        constants::stop_requester_file(),
    ] {
        let _ = fs::remove_file(path);
    }
    let remaining = crate::win32::list_processes()
        .into_iter()
        .filter(|entry| {
            entry.name.eq_ignore_ascii_case("MuMuAlasWatchdog.exe")
                && entry.pid != std::process::id()
        })
        .count();
    if remaining > 0 {
        outln!("警告：仍有 {remaining} 个看门狗进程未退出（可能需要管理员权限）");
    }
    outln!("看门狗已手动停止（监督者不会自动拉起；--start 可恢复）");
    Ok(())
}

fn cmd_check(config: &Option<PathBuf>) -> Result<(), String> {
    let settings = load_settings(config)?;
    init_logger(&settings);
    let watchdog = Watchdog::new(settings)?;
    watchdog.print_status();
    Ok(())
}

fn cmd_probe_screen(config: &Option<PathBuf>) -> Result<(), String> {
    let settings = load_settings(config)?;
    init_logger(&settings);
    let layout = crate::layout::detect_layout(&settings)?;
    outln!("ADB 实例发现: {}（实例 {}）", layout.serial, layout.instance);
    let checker = crate::screencheck::ScreenChecker::new(&layout);
    let probe = checker.probe();
    outln!("截图存活检测: {}", if probe.screen_ok { "正常" } else { "异常" });
    outln!("  分辨率: {}x{}", probe.width, probe.height);
    outln!(
        "  非黑屏比例: {:.1}%，平均亮度: {:.1}",
        probe.non_black_ratio * 100.0,
        probe.mean_luma
    );
    outln!(
        "  游戏: {}（package={:?} pid={:?} 前台={}）",
        if probe.game_ok { "存活" } else { "未发现" },
        probe.game_package,
        probe.game_pid,
        probe.foreground
    );
    outln!("  详情: {}", probe.detail);
    Ok(())
}

fn cmd_restart_now(config: &Option<PathBuf>) -> Result<bool, String> {
    crate::watchdog::reset_stop_markers();
    if util::watcher_running_pid().is_some() {
        fs::write(constants::flag_full_restart(), util::now_text())
            .map_err(|err| format!("写入重启请求失败: {err}"))?;
        outln!("检测到看门狗正在运行，已通知它执行完整重启（详见日志目录）");
        return Ok(true);
    }
    let _control = acquire_control()?;
    let settings = load_settings(config)?;
    init_logger(&settings);
    let mut watchdog = Watchdog::new(settings)?;
    Ok(watchdog.run_full_cycle("命令行手动请求"))
}

fn cmd_restart_alas_now(config: &Option<PathBuf>) -> Result<bool, String> {
    crate::watchdog::reset_stop_markers();
    if util::watcher_running_pid().is_some() {
        fs::write(constants::flag_alas_restart(), util::now_text())
            .map_err(|err| format!("写入重启请求失败: {err}"))?;
        outln!("检测到看门狗正在运行，已通知它重启 Alas（不重启模拟器）");
        return Ok(true);
    }
    let _control = acquire_control()?;
    let settings = load_settings(config)?;
    init_logger(&settings);
    let mut watchdog = Watchdog::new(settings)?;
    let emulator_ok = watchdog.emulator.api_instance_alive()
        && watchdog.emulator.adb_state() == "device";
    if !emulator_ok {
        outln!("系统 API 显示模拟器进程不存在或 ADB 异常，改为执行完整重启");
        return Ok(watchdog.run_full_cycle("命令行手动请求（模拟器/ADB 异常）"));
    }
    Ok(watchdog.restart_alas_only("命令行手动请求"))
}

fn cmd_test_emulator(
    config: &Option<PathBuf>,
    index: u32,
    keep_running: bool,
) -> Result<bool, String> {
    if let Some(pid) = util::watcher_running_pid() {
        return Err(format!(
            "看门狗正在运行（PID {pid}），请先执行 --stop 再测试"
        ));
    }
    let _control = acquire_control()?;
    let settings = load_settings(config)?;
    init_logger(&settings);
    let layout = crate::layout::detect_layout(&settings)?;
    let alas = crate::alas::Alas::new(settings.clone(), layout.clone());
    if index == layout.instance && alas.electron_process_count() > 0 {
        return Err(format!(
            "拒绝测试：实例 {index} 正是 Alas 正在使用的模拟器，请先关闭 Alas 或换实例编号"
        ));
    }
    let mut emulator = crate::emulator::Emulator::new(&settings, &layout);
    emulator.instance = index;
    emulator.serial = format!("127.0.0.1:{}", 16384 + index * 32);
    outln!("{}", "=".repeat(72));
    outln!("模拟器控制实测：实例 {index}（不会动 Alas）");
    outln!("{}", "=".repeat(72));
    let result = (|| -> Result<(), String> {
        if let Some(pid) = emulator.api_instance_pid() {
            outln!("系统 API 确认实例当前已在运行 pid={pid}，跳过启动步骤");
        } else {
            outln!("启动实例（状态只看系统 API）...");
            let pid = emulator.launch()?;
            outln!("启动完成: 系统 API pid={pid}");
        }
        emulator.wait_adb_ready()?;
        outln!("ADB 正常: {}", emulator.serial);
        outln!(
            "adb state = {}, sys.boot_completed = {}",
            emulator.adb_state(),
            {
                let boot =
                    emulator.adb_shell(&["getprop", "sys.boot_completed"], Duration::from_secs(15));
                boot.stdout.trim().to_string()
            }
        );
        Ok(())
    })();
    if !keep_running {
        outln!("关闭测试实例 ...");
        let shutdown_result = emulator.shutdown();
        match shutdown_result {
            Ok(()) => outln!("测试实例已关闭"),
            Err(err) => outln!("关闭测试实例失败: {err}"),
        }
    }
    outln!("{}", "=".repeat(72));
    match result {
        Ok(()) => {
            outln!("测试结果: 通过");
            Ok(true)
        }
        Err(err) => {
            outln!("测试结果: 失败（{err}）");
            Ok(false)
        }
    }
}

/// Standalone CLI operations share the daemon's lock as they control the same apps.
fn acquire_control() -> Result<crate::instance::InstanceGuard, String> {
    let guard = crate::instance::InstanceGuard::acquire("watchdog")?
        .ok_or_else(|| "看门狗或另一项控制操作正在启动/执行，请稍后重试".to_owned())?;
    if util::watcher_running_pid().is_some() {
        return Err("看门狗正在运行，请通过其控制命令操作".into());
    }
    Ok(guard)
}

fn attach_console_if_needed() {
    if std::env::var("MUW_CMD_LOG").is_ok() {
        return;
    }
    if !crate::win32::console_available() && std::env::args().count() > 1 {
        crate::win32::attach_parent_console();
    }
}

/// 程序入口（返回进程退出码）。
pub fn run() -> i32 {
    attach_console_if_needed();
    let cli = Cli::parse();
    if let Some(code) = maybe_elevate(&cli) {
        return code;
    }

    // 不依赖 config.yml 的命令
    if cli.install_autostart {
        return match crate::integrations::install_autostart() {
            Ok(()) => {
                outln!("已安装开机自启（当前用户 Startup 快捷方式）");
                0
            }
            Err(err) => {
                outln!("{err}");
                1
            }
        };
    }
    if cli.uninstall_autostart {
        return match crate::integrations::uninstall_autostart() {
            Ok(()) => {
                outln!("已移除开机自启");
                0
            }
            Err(err) => {
                outln!("{err}");
                1
            }
        };
    }
    if cli.install_supervisor {
        return match crate::integrations::install_supervisor() {
            Ok(()) => {
                outln!(
                    "已安装监督者计划任务「{}」（每 2 分钟执行 --ensure）",
                    constants::SUPERVISOR_TASK_NAME
                );
                0
            }
            Err(err) => {
                outln!("{err}");
                1
            }
        };
    }
    if cli.uninstall_supervisor {
        return match crate::integrations::uninstall_supervisor() {
            Ok(()) => {
                outln!("已移除监督者计划任务");
                0
            }
            Err(err) => {
                outln!("{err}");
                1
            }
        };
    }
    if cli.ensure {
        if !crate::win32::is_admin() {
            outln!(
                "监督者任务当前不是管理员权限，无法拉起需要提权的看门狗；请以管理员身份重新执行 --install-supervisor"
            );
            return 1;
        }
        cmd_ensure(&cli.config);
        return 0;
    }
    if cli.stop {
        return match cmd_stop() {
            Ok(()) => 0,
            Err(err) => {
                outln!("{err}");
                1
            }
        };
    }
    if cli.start {
        return match cmd_start(&cli.config) {
            Ok(()) => 0,
            Err(err) => {
                outln!("{err}");
                1
            }
        };
    }

    if cli.check {
        return match cmd_check(&cli.config) {
            Ok(()) => 0,
            Err(err) => {
                outln!("检查失败: {err}");
                1
            }
        };
    }
    if cli.probe_screen {
        return match cmd_probe_screen(&cli.config) {
            Ok(()) => 0,
            Err(err) => {
                outln!("截图检测失败: {err}");
                1
            }
        };
    }
    if cli.restart_now {
        return match cmd_restart_now(&cli.config) {
            Ok(true) => 0,
            Ok(false) => 2,
            Err(err) => {
                outln!("{err}");
                2
            }
        };
    }
    if cli.restart_alas_now {
        return match cmd_restart_alas_now(&cli.config) {
            Ok(true) => 0,
            Ok(false) => 2,
            Err(err) => {
                outln!("{err}");
                2
            }
        };
    }
    if let Some(index) = cli.test_emulator {
        return match cmd_test_emulator(&cli.config, index, cli.keep_running) {
            Ok(true) => 0,
            Ok(false) => 2,
            Err(err) => {
                outln!("{err}");
                2
            }
        };
    }

    // 需要 config.yml 的模式
    let settings = match load_settings(&cli.config) {
        Ok(settings) => settings,
        Err(err) => {
            outln!("错误: {err}");
            return 2;
        }
    };
    if settings.created {
        outln!("已生成默认配置文件: {}", settings.path.display());
    }
    if cli.cli || cli.daemon {
        init_logger(&settings);
        return match watchdog::run_daemon(settings) {
            Ok(()) => 0,
            Err(err) => {
                log::error!("看门狗异常退出: {err}");
                1
            }
        };
    }

    // 默认 / --gui：GUI 控制台
    init_logger(&settings);
    match crate::gui::run(settings) {
        Ok(()) => 0,
        Err(err) => {
            outln!("{err}");
            1
        }
    }
}

#[allow(dead_code)]
fn _unused() {
    let _ = Cli::parse_from(["MuMuAlasWatchdog"]);
}
