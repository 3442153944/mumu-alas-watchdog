//! 系统集成：开机自启快捷方式、计划任务监督者（每 2 分钟 --ensure）。

use crate::{constants, util};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use windows::{
    core::{w, Interface, HSTRING},
    Win32::{
        Foundation::RPC_E_CHANGED_MODE,
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile,
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
        },
        UI::{
            Shell::{
                FOLDERID_Startup, IShellLinkW, SHGetKnownFolderPath, ShellLink, KF_FLAG_DEFAULT,
            },
            WindowsAndMessaging::SW_SHOWMINNOACTIVE,
        },
    },
};

// GUI 线程可能已由框架初始化 COM。仅平衡本次成功的初始化调用。
struct ComScope(bool);
impl ComScope {
    fn enter() -> windows::core::Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr == RPC_E_CHANGED_MODE {
            return Ok(Self(false));
        }
        hr.ok()?;
        Ok(Self(true))
    }
}
impl Drop for ComScope {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn startup_shortcut() -> Result<PathBuf, String> {
    let _com = ComScope::enter().map_err(|e| format!("初始化 COM 失败: {e}"))?;
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_Startup, KF_FLAG_DEFAULT, None)
            .map_err(|e| format!("查询当前用户的启动目录失败: {e}"))?;
        let dir = PathBuf::from(std::ffi::OsString::from_wide(path.as_wide()));
        CoTaskMemFree(Some(path.0.cast()));
        Ok(dir.join(constants::AUTOSTART_SHORTCUT_NAME))
    }
}

fn save_shortcut(path: &Path, exe: &Path, dir: &Path) -> windows::core::Result<()> {
    let _com = ComScope::enter()?;
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(exe.as_os_str()))?;
        link.SetArguments(w!("--start"))?;
        link.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))?;
        link.SetShowCmd(SW_SHOWMINNOACTIVE)?;
        link.SetDescription(w!("MuMu + Alas watchdog"))?;
        let file: IPersistFile = link.cast()?;
        file.Save(&HSTRING::from(path.as_os_str()), true)
    }
}

pub fn install_autostart() -> Result<(), String> {
    let shortcut = startup_shortcut()?;
    save_shortcut(&shortcut, constants::app_path(), constants::wd_dir())
        .map_err(|e| format!("创建开机自启快捷方式失败（{}）: {e}", shortcut.display()))
}

pub fn uninstall_autostart() -> Result<(), String> {
    let shortcut = startup_shortcut()?;
    match std::fs::remove_file(&shortcut) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "删除开机自启快捷方式失败（{}）: {e}",
            shortcut.display()
        )),
    }
}

pub fn install_supervisor() -> Result<(), String> {
    let exe = constants::app_path();
    let command = format!("\"{}\" --ensure", exe.display());
    let result = util::run_cmd(
        "schtasks",
        &[
            "/Create",
            "/F",
            "/SC",
            "MINUTE",
            "/MO",
            "2",
            "/TN",
            constants::SUPERVISOR_TASK_NAME,
            "/TR",
            &command,
            "/RL",
            "HIGHEST",
        ],
        std::time::Duration::from_secs(60),
    );
    if result.rc != 0 {
        return Err(format!("创建监督者计划任务失败: {}", result.combined()));
    }
    if !crate::watchdog::supervisor_installed() {
        return Err("计划任务创建后校验失败".to_string());
    }
    Ok(())
}

pub fn uninstall_supervisor() -> Result<(), String> {
    let result = util::run_cmd(
        "schtasks",
        &["/Delete", "/F", "/TN", constants::SUPERVISOR_TASK_NAME],
        std::time::Duration::from_secs(60),
    );
    if result.rc != 0 && crate::watchdog::supervisor_installed() {
        return Err(format!("删除监督者计划任务失败: {}", result.combined()));
    }
    Ok(())
}

pub fn supervisor_installed() -> bool {
    crate::watchdog::supervisor_installed()
}

fn supervisor_is_highest() -> bool {
    let result = util::run_cmd(
        "schtasks",
        &["/Query", "/TN", constants::SUPERVISOR_TASK_NAME, "/XML"],
        std::time::Duration::from_secs(20),
    );
    result
        .stdout
        .contains("<RunLevel>HighestAvailable</RunLevel>")
        || result.stdout.contains("<RunLevel>Highest</RunLevel>")
}

/// 以管理员运行时，把旧的 LIMITED 监督任务升级为 HIGHEST，避免后台 `--ensure` 再触发 UAC。
pub fn upgrade_supervisor_if_needed() {
    if !crate::win32::is_admin() || !supervisor_installed() {
        return;
    }
    if supervisor_is_highest() {
        return;
    }
    log::warn!("[权限] 监督者计划任务不是最高权限，正在升级为 HIGHEST");
    match install_supervisor() {
        Ok(()) => log::info!("[权限] 监督者计划任务已升级为 HIGHEST，可在后台无弹窗拉起看门狗"),
        Err(err) => log::warn!("[权限] 升级监督者计划任务失败: {err}"),
    }
}

#[test]
fn update_shortcut_in_isolated_folder() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("测试 快捷方式.lnk");
    let exe = std::env::current_exe().unwrap();
    save_shortcut(&path, &exe, dir.path()).unwrap();
    save_shortcut(&path, &exe, dir.path()).unwrap();
    let _com = ComScope::enter().unwrap();
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
        let file: IPersistFile = link.cast().unwrap();
        file.Load(
            &HSTRING::from(path.as_os_str()),
            windows::Win32::System::Com::STGM_READ,
        )
        .unwrap();
        let mut args = [0u16; 64];
        link.GetArguments(&mut args).unwrap();
        assert_eq!(
            String::from_utf16_lossy(&args).trim_end_matches('\0'),
            "--start"
        );
        let mut work = [0u16; 1024];
        link.GetWorkingDirectory(&mut work).unwrap();
        assert_eq!(
            Path::new(String::from_utf16_lossy(&work).trim_end_matches('\0')),
            dir.path()
        );
    }
}
