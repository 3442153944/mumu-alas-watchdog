use super::*;
use std::fs::{File, OpenOptions};

pub fn acquire_pid_lock() -> Result<Option<File>, String> {
    let path = constants::pid_file();
    for _ in 0..2 {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                let _ = write!(file, "{}", std::process::id());
                let _ = file.flush();
                return Ok(Some(file));
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                let pid = fs::read_to_string(&path)
                    .ok()
                    .and_then(|text| text.trim().parse::<u32>().ok());
                if let Some(pid) = pid {
                    if crate::win32::is_pid_alive(pid) {
                        return Ok(None);
                    }
                }
                let _ = fs::remove_file(&path);
            }
            Err(err) => return Err(format!("创建 PID 文件失败: {err}")),
        }
    }
    Ok(None)
}

pub fn release_pid_lock(file: Option<File>) {
    drop(file);
    let _ = fs::remove_file(constants::pid_file());
}

pub fn supervisor_installed() -> bool {
    let result = util::run_cmd(
        "schtasks",
        &["/Query", "/TN", constants::SUPERVISOR_TASK_NAME],
        Duration::from_secs(20),
    );
    result.rc == 0
}

pub fn manual_stop_requested() -> bool {
    constants::manual_stop_flag().exists()
}

pub fn clear_manual_stop() {
    reset_stop_markers();
}

/// 启动 / 完整重启 / 托盘重启前统一清理停止请求，避免旧 stop.flag 把新操作取消。
pub fn reset_stop_markers() {
    let _ = fs::remove_file(constants::flag_stop());
    let _ = fs::remove_file(constants::manual_stop_flag());
    let _ = fs::remove_file(constants::stop_requester_file());
}

fn shutdown_requester_pid() -> Option<u32> {
    fs::read_to_string(constants::stop_requester_file())
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
}

/// 结束除当前进程、以及正在执行 `--stop` 的客户端之外的看门狗进程（GUI/残留实例）。
pub fn kill_other_watchdog_processes() -> usize {
    let self_pid = std::process::id();
    let requester = shutdown_requester_pid();
    let mut killed = 0;
    for entry in crate::win32::list_processes() {
        if entry.pid == self_pid
            || Some(entry.pid) == requester
            || !entry.name.eq_ignore_ascii_case("MuMuAlasWatchdog.exe")
        {
            continue;
        }
        log::warn!("[退出] 结束其它看门狗进程 pid={}", entry.pid);
        if util::taskkill_tree(entry.pid) {
            killed += 1;
        }
    }
    killed
}

fn perform_manual_shutdown() {
    let _ = fs::write(constants::flag_stop(), util::now_text());
    let _ = fs::write(constants::manual_stop_flag(), util::now_text());
    kill_other_watchdog_processes();
}

/// 托盘“退出看门狗”入口（运行在守护进程内，自己会被 self_pid 排除）。
///
/// 停止标记必须立刻落盘；结束其它实例要跑 taskkill（每个可能几秒），
/// 放到后台线程里，绝不能阻塞托盘线程——否则右键菜单会像“点了没反应”。
/// 15 秒还没有序退出就强退：托盘退出是用户最后的刹车。
pub fn request_manual_shutdown() {
    let _ = fs::remove_file(constants::stop_requester_file());
    let _ = fs::write(constants::flag_stop(), util::now_text());
    let _ = fs::write(constants::manual_stop_flag(), util::now_text());
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(15));
        log::warn!("[退出] 托盘退出请求 15 秒内未完成，强制结束看门狗进程");
        kill_other_watchdog_processes();
        std::process::exit(0);
    });
}

/// 命令行 `--stop` 入口：先登记自己的 PID，守护清理时不要把它杀掉。
pub fn request_manual_shutdown_from_cli() {
    let _ = fs::write(
        constants::stop_requester_file(),
        std::process::id().to_string(),
    );
    perform_manual_shutdown();
}

pub fn run_daemon(settings: Settings) -> Result<(), String> {
    if crate::win32::is_admin() {
        log::info!("[权限] 守护进程以管理员权限运行，可完整结束 MuMu 受保护进程");
    } else {
        log::warn!("[权限] 守护进程以普通用户权限运行，部分 MuMu 进程可能无法结束；请以管理员身份重启");
    }
    let Some(_instance) = crate::instance::InstanceGuard::acquire("watchdog")? else {
        outln!("看门狗已在运行，本次不重复启动");
        return Ok(());
    };
    let Some(lock) = acquire_pid_lock()? else {
        outln!("MuMuAlasWatchdog 已经在运行，本次不重复启动");
        return Ok(());
    };
    for path in [
        constants::flag_stop(),
        constants::manual_stop_flag(),
        constants::flag_full_restart(),
        constants::flag_alas_restart(),
        crate::reload::request_path(),
    ] {
        let _ = fs::remove_file(path);
    }
    // 上一轮如果是在“保护期”里被强杀/crash 的，focus_guard.on 会留在磁盘上，
    // 已注入 MuMu 的 Hook 会一直把关着：新实例启动时先清掉这个残留开关。
    if let Some(dir) = settings.focus_hook_dll_path().parent() {
        let guard_file = dir.join("focus_guard.on");
        if guard_file.exists() {
            log::warn!("[焦点] 清理上次残留的保护开关: {}", guard_file.display());
            let _ = fs::remove_file(guard_file);
        }
    }
    crate::integrations::upgrade_supervisor_if_needed();
    let mut tray = match crate::tray::Tray::start("MuMu + Alas 看门狗（运行中）") {
        Ok(tray) => Some(tray),
        Err(err) => {
            log::warn!("托盘图标初始化失败（后台仍会运行）: {err}");
            None
        }
    };
    let result = (|| -> Result<(), String> {
        let mut watchdog = Watchdog::new(settings)?;
        watchdog.run();
        Ok(())
    })();
    if let Some(tray) = tray.as_mut() {
        tray.shutdown();
    }
    release_pid_lock(Some(lock));
    result
}


