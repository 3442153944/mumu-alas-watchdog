//! ADB 截图存活检测：检查模拟器画面是否正常、游戏进程是否存活。
//!
//! 检测链路：
//! 1. `adb shell screencap` 截图并通过 `adb pull` 取回；
//! 2. 解码 PNG，统计分辨率、非黑像素比例、平均亮度，黑屏/纯色视为模拟器画面异常；
//! 3. `adb shell pidof <海蓝宝石包名>` 判断游戏进程是否存活；
//! 4. `dumpsys window` 检查游戏是否在前台（只用于日志细节）。

use std::path::{Path, PathBuf};
use std::time::Duration;

use image::GenericImageView;
use serde_json::{json, Value};

use crate::layout::Layout;
use crate::util;

const GAME_PACKAGES: &[&str] = &[
    "com.bilibili.azurlane",
    "com.YoStarEN.AzurLane",
    "com.YoStarJP.AzurLane",
    "com.YoStarKR.AzurLane",
];

#[derive(Debug, Clone)]
pub struct ScreenProbe {
    pub screen_ok: bool,
    pub game_ok: bool,
    pub width: u32,
    pub height: u32,
    pub non_black_ratio: f64,
    pub mean_luma: f64,
    pub game_package: Option<String>,
    pub game_pid: Option<u32>,
    pub foreground: bool,
    pub detail: String,
}

impl ScreenProbe {
    pub fn to_json(&self) -> Value {
        json!({
            "screen_ok": self.screen_ok,
            "game_ok": self.game_ok,
            "width": self.width,
            "height": self.height,
            "non_black_ratio": (self.non_black_ratio * 1000.0).round() / 1000.0,
            "mean_luma": (self.mean_luma * 10.0).round() / 10.0,
            "game_package": self.game_package,
            "game_pid": self.game_pid,
            "foreground": self.foreground,
            "detail": self.detail,
        })
    }
}

pub struct ScreenChecker {
    adb_exe: PathBuf,
    serial: String,
}

impl ScreenChecker {
    pub fn new(layout: &Layout) -> Self {
        ScreenChecker {
            adb_exe: layout.adb_exe.clone(),
            serial: layout.serial.clone(),
        }
    }

    fn adb(&self, args: &[&str], timeout: Duration) -> util::CmdResult {
        util::run_cmd(&self.adb_exe, args, timeout)
    }

    fn screenshot(&self) -> Result<(Vec<u8>, String), String> {
        let remote = "/sdcard/muw_watchdog_screen.png";
        let local = std::env::temp_dir().join(format!(
            "muw-watchdog-screen-{}.png",
            std::process::id()
        ));
        let capture = self.adb(
            &["-s", &self.serial, "shell", "screencap", "-p", remote],
            Duration::from_secs(25),
        );
        if capture.timed_out || capture.rc != 0 {
            let _ = std::fs::remove_file(&local);
            return Err(format!(
                "screencap 失败 rc={} timed_out={} {}",
                capture.rc,
                capture.timed_out,
                capture.combined().trim()
            ));
        }
        let pull = self.adb(
            &[
                "-s",
                &self.serial,
                "pull",
                remote,
                local.to_string_lossy().as_ref(),
            ],
            Duration::from_secs(30),
        );
        let _ = self.adb(
            &["-s", &self.serial, "shell", "rm", "-f", remote],
            Duration::from_secs(10),
        );
        if pull.timed_out || pull.rc != 0 {
            let _ = std::fs::remove_file(&local);
            return Err(format!(
                "pull 截图失败 rc={} timed_out={} {}",
                pull.rc,
                pull.timed_out,
                pull.combined().trim()
            ));
        }
        let bytes = std::fs::read(&local).map_err(|err| format!("读取截图失败: {err}"));
        let _ = std::fs::remove_file(&local);
        let bytes = bytes?;
        Ok((bytes, "截图已取回".to_string()))
    }

    fn analyze(&self, bytes: &[u8]) -> Result<(u32, u32, f64, f64), String> {
        let image = image::load_from_memory(bytes).map_err(|err| format!("PNG 解码失败: {err}"))?;
        let (width, height) = image.dimensions();
        if width < 640 || height < 360 {
            return Ok((width, height, 0.0, 0.0));
        }
        let rgba = image.to_rgba8();
        let step = (width.max(height) / 160).max(1) as usize;
        let mut total = 0u64;
        let mut non_black = 0u64;
        let mut luma_sum = 0.0f64;
        for y in (0..height as usize).step_by(step) {
            for x in (0..width as usize).step_by(step) {
                let pixel = rgba.get_pixel(x as u32, y as u32);
                let r = pixel[0] as f64;
                let g = pixel[1] as f64;
                let b = pixel[2] as f64;
                let luma = 0.299 * r + 0.587 * g + 0.114 * b;
                luma_sum += luma;
                if luma > 8.0 || r.max(g).max(b) > 12.0 {
                    non_black += 1;
                }
                total += 1;
            }
        }
        if total == 0 {
            return Ok((width, height, 0.0, 0.0));
        }
        Ok((
            width,
            height,
            non_black as f64 / total as f64,
            luma_sum / total as f64,
        ))
    }

    fn game_state(&self) -> (Option<String>, Option<u32>, bool) {
        let mut package = None;
        let mut game_pid = None;
        for pkg in GAME_PACKAGES {
            let result = self.adb(
                &["-s", &self.serial, "shell", "pidof", pkg],
                Duration::from_secs(10),
            );
            let text = result.combined();
            let pid = text
                .split_whitespace()
                .find_map(|token| token.parse::<u32>().ok());
            if let Some(pid) = pid {
                package = Some((*pkg).to_string());
                game_pid = Some(pid);
                break;
            }
        }
        let foreground = if let Some(pkg) = &package {
            let focus = self.adb(
                &["-s", &self.serial, "shell", "dumpsys", "window", "windows"],
                Duration::from_secs(15),
            );
            focus.combined().contains(pkg)
        } else {
            false
        };
        (package, game_pid, foreground)
    }

    /// 执行一次截图 + 游戏存活检测；失败不会返回 Err，而是把原因写进 detail。
    pub fn probe(&self) -> ScreenProbe {
        match self.screenshot() {
            Ok((bytes, detail)) => match self.analyze(&bytes) {
                Ok((width, height, non_black_ratio, mean_luma)) => {
                    let screen_ok =
                        width >= 640 && height >= 360 && non_black_ratio > 0.05 && mean_luma > 2.0;
                    let (package, game_pid, foreground) = self.game_state();
                    let game_ok = game_pid.is_some();
                    let detail = format!(
                        "{detail} 画面 {}x{} 非黑屏 {:.1}% 亮度 {:.1}{}",
                        width,
                        height,
                        non_black_ratio * 100.0,
                        mean_luma,
                        if game_ok {
                            format!("；游戏 {package:?} pid={game_pid:?} 前台={foreground}")
                        } else {
                            "；未发现游戏进程".to_string()
                        }
                    );
                    ScreenProbe {
                        screen_ok,
                        game_ok,
                        width,
                        height,
                        non_black_ratio,
                        mean_luma,
                        game_package: package,
                        game_pid,
                        foreground,
                        detail,
                    }
                }
                Err(err) => ScreenProbe {
                    screen_ok: false,
                    game_ok: false,
                    width: 0,
                    height: 0,
                    non_black_ratio: 0.0,
                    mean_luma: 0.0,
                    game_package: None,
                    game_pid: None,
                    foreground: false,
                    detail: err,
                },
            },
            Err(err) => {
                let (package, game_pid, foreground) = self.game_state();
                ScreenProbe {
                    screen_ok: false,
                    game_ok: game_pid.is_some(),
                    width: 0,
                    height: 0,
                    non_black_ratio: 0.0,
                    mean_luma: 0.0,
                    game_package: package,
                    game_pid,
                    foreground,
                    detail: err,
                }
            }
        }
    }
}

#[allow(dead_code)]
fn _unused(_: &Path) {}
