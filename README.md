# MuMu + Alas 自动重启看门狗（Rust + egui）

用 Rust + egui 编写的 Windows 无人值守守护工具，面向 **MuMu 模拟器 + AzurLaneAutoScript（Alas）**：
按计划完成「关 Alas → 重启 MuMu 实例 → 等 ADB 恢复 → 启动 Alas → 自动开始游戏脚本」，
运行期间持续巡检、异常自愈。**不需要 OCR，也不修改 Alas 任何代码。**

> Rust 版为当前正式版本（v0.1.0）。原 Python 版归档在 `F:\自动化脚本-python-legacy`，
> GitHub `python-legacy` 分支保留其历史。

![控制台](docs/gui-rust.png)

## 特性

- **计划重启**：每天固定时刻（如 04:00、16:00）或按间隔小时（默认 6 小时）；
- **启动自愈**：启动时模拟器或 Alas 未运行会自动拉起；
- **巡检自愈**：ADB 掉线、模拟器退出、Alas 进程/WebUI 丢失、任务长时间无日志、模拟器内存超限；
- **ADB 实例发现**：用 `adb devices` 的 `127.0.0.1:16384 + index*32` 端口识别 MuMu 实例；
- **截图存活检测**：ADB 截图判断黑屏/画面异常，并检查游戏包进程，巡检模拟器与游戏是否存活；
- **托盘常驻**：后台守护无任务栏窗口，只有系统托盘图标和右键菜单，不是“完全隐身”；
- **egui 控制台**：运行概览 / 配置 / 运行日志 / 外观 四个页面；
- **GUI 内配置**：直接编辑 config.yml，保存后自动请求后台热重载；
- **外观定制**：背景与控件透明度、内置/自定义背景、统一主题；
- **长期无人值守**：开机自启 + 计划任务监督者（每 2 分钟 `--ensure`）+ 自身资源阈值自重启；
- **可观测**：按天滚动日志、status.json、自身 CPU/内存/句柄指标、panic 落盘 `crash.log`；
- **单实例**：重复打开 GUI 会唤起已有窗口；后台只允许一个实例；
- **管理员权限**：启动时自动通过 UAC 提权；后续拉起的 GUI/守护/子进程继承管理员令牌；
- **系统 API 判定**：实例是否运行以 Windows 进程 API 为准，不依赖 MuMuManager 自报字段；
- **Alas 三种启动模式**：`webui`（headless 启动 gui.py，浏览器看 WebUI）、`ui`（Electron 窗口）、
  `minimize`（Electron 启动后最小化）；WebUI 模式在配置页提供“打开配置页面”按钮；
- **MuMu 焦点策略**：`minimize` / `hide_window` / `hook` 三选一；`hook` 通过注入
  `focus_hook_v5.dll` + 全局 CBT Hook 阻止 MuMu 启动时抢前台，UI 就绪后无激活最小化；
  **注入失败 / 保护超时会自动降级为 Win32 最小化**（等效手动点最小化），不会把桌面卡住；
- **低开销**：守护进程空闲约 0.1% 单核 / 15 MB 内存。

## 工作原理

完整重启流程：

1. 结束 Alas（Electron / toolkit python / webui python）进程；
2. 用 MuMuManager 关闭指定 MuMu 实例；
3. 启动实例并等待启动完成；
4. 重启 adb server，连接并等待 `sys.boot_completed`；
5. 写入 `config/reloadalas`，按 `paths.launch_mode` 启动 Alas
   （`webui` = `toolkit\python.exe gui.py --run <config>`；`ui` / `minimize` = Electron）；
6. 等待 WebUI 就绪，并等待每个 Alas 配置出现 `Start scheduler loop`。

巡检（默认每 60 秒）：

- ADB 状态与响应时间；
- 模拟器进程存活、前台内存/私有内存（私有内存可设上限）；
- **ADB 截图存活**（默认每 60 秒）：`screencap` + `pull` 取回 1280x720 截图，统计非黑屏比例和
  平均亮度，黑屏/纯色画面连续 2 次触发完整重启；`pidof com.bilibili.azurlane` 等包名检测
  游戏进程，连续 3 次未发现触发完整重启；`dumpsys window` 附带前台状态；
- Alas 主进程数（webui 模式为 Python，ui/minimize 为 Electron）、WebUI 可访问性；
- 当前任务的最后日志时间（疑似卡死可触发完整重启）；
- 失败保护：重启失败后按指数退避进入冷却（最长 30 分钟；连续失败 10 次后按 1 小时），
  冷却期内巡检不会重复触发重启，避免异常时形成重启风暴；
- 启动硬恢复：MuMu 实例启动超时时，**按进程树多轮结束 MuMu 全部相关进程**
  （MuMuNxMain/MuMuNxDevice/MuMuNxService/MuMuNxSVC，以及 CefViewWing、crashpad_handler 等子进程；
  远程控制服务除外），重置 ADB，再重启 MuMu 主程序重试，并记录 `MuMuManager launch`
  的返回码与等待状态；无法结束的进程会记录“可能需要管理员权限”。
- 重启成功后的计划保护：实例 PID/启动时间只从系统 API 读取，下次重启时间必须晚于当前时间
  （至少 60 秒），防止“重启完成后计划时间仍是过去 → 立刻再次重启”的循环。
- 自身资源超阈值时动态刷新监督者状态，确认监督者存在后才有序自退出。

> MuMuManager 只作为 launch/shutdown/main 等控制命令通道，**不再用于判断实例是否运行**；
> 运行状态来自 Windows 进程 API，Android/游戏状态来自 ADB 截图与游戏进程检测。
> MuMuManager 命令单次实测消耗 100~220ms CPU，因此巡检不再周期调用它。

## Alas 启动模式与 MuMu 焦点策略

### `paths.launch_mode`

| 值 | 行为 |
| --- | --- |
| `webui` | `toolkit\python.exe gui.py --run <config>` 隐藏启动，无 Electron 窗口；浏览器访问 `http://127.0.0.1:22267` 查看/操作 WebUI |
| `ui` | 启动 Electron UI，保留窗口 |
| `minimize` | 启动 Electron UI，WebUI 就绪后最小化窗口 |

`webui` 模式下，控制台「配置 → Alas 启动方式」右侧会出现 **打开配置页面** 按钮，
直接调用默认浏览器打开当前 WebUI 端口。

### `focus.mode`（仅 MuMu）

在「配置 → MuMu 窗口与焦点 → 模拟器最小化方式」选择，保存热重载后下次启动生效。
`control launch` 报错时，最多观察实例进程 15 秒。实例已出现则保留当前焦点策略，仍未出现才停止 Hook 并补发一次。
命令成功时仍按配置的启动超时等待。完整重启成功后清空旧的连续失败计数，隔一个检测周期再检查画面。

| 值 | 行为 |
| --- | --- |
| `minimize` | 启动后 Win32 无激活最小化 |
| `hide_window` | 启动后调用 `MuMuManager control hide_window` 隐藏 MuMu 窗口 |
| `hook` | 向 MuMuNxMain / MuMuNxDevice 注入 `focus_hook_v5.dll`，Hook `SetForegroundWindow`、`BringWindowToTop`、`SetActiveWindow`、`ShowWindow`、`SetWindowPos`、`SetFocus`，并安装全局 `WH_CBT` Hook，UI 就绪后清开关并最小化；**注入不上时自动降级为最小化** |

`hook` 模式实测完整重启期间前台窗口不变；DLL 文件需放在看门狗同目录，配置项：

```yaml
focus:
  mode: hook
  hook_dll: focus_hook_v5.dll
```

运行根目录的 `build.ps1` 会从 `tools/focus_hook.c` 编译 Hook DLL 并随程序打包。

#### hook 模式的自保与降级

- **保护开关有时限**：`focus_guard.on` 最多存在 150 秒；重启流程卡住时到点自动撤掉开关，
  改用 Win32 最小化持续压住 MuMu 窗口，避免一个卡住的重启把整个桌面焦点锁死；
- **注入失败自动降级**：DLL 缺失 / CBT Hook 装不上 → 立刻降级；MuMu 主进程
  （`MuMuNxMain.exe` / `MuMuNxDevice.exe`）连续 8 次注入失败 → 降级；
  MuMuManager 是短命控制进程，排除在主动注入和窗口拦截之外。
- **降级动作**：删除 `focus_guard.on`（已注入的 Hook 立刻变成直通），此后每 500ms
  用 `SW_MINIMIZE` 把 MuMu 窗口压下去——等价于手动点最小化；
- **DLL 只在 MuMu 进程里改 IAT**：全局 CBT Hook 会把这个 DLL 带进桌面上所有 GUI 进程，
  v4 会顺手改掉宿主的 IAT（explorer / Taskmgr / 控制台全中招，Hook 一撤就 `0xc0000005` 崩溃）；
  v5 只在宿主是 MuMu 进程时才打补丁，其它进程仅提供 CBT 回调；
- **只拦目标窗口**：IAT/CBT 拦截都先按窗口所属进程判断，托盘菜单、控制台、其它程序一律放行；
- 看门狗启动时会清理上次残留的 `focus_guard.on`，避免上一轮被强杀后 Hook 一直关着。


- 启动 GUI / 守护 / 重启 / 安装监督者时，如果当前不是管理员，会自动用 `ShellExecuteW("runas")`
  重新启动自己并请求 UAC；用户同意后，后续 `--daemon`、GUI、脚本子进程都继承管理员令牌。
- `--check`、`--stop`、自启快捷方式管理不需要管理员权限，不会弹 UAC。
- 监督者计划任务以 **HIGHEST** 运行，后台 `--ensure` 拉起守护时无需 UAC；旧 LIMITED 任务会在
  管理员守护启动时自动升级。
- 模拟器实例发现用 **ADB**：`adb devices` 中 `127.0.0.1:16384 + index*32` 的端口对应实例编号，
  不再调用 MuMuManager `info`；模拟器是否运行**以系统 API 为准**：用 `OpenProcess` + 进程映像路径
  + 进程树判断 `MuMuNxDevice.exe` 及其子进程；
- 关闭/重启时同样用系统 API 复核，MuMuManager 只负责接收 launch/shutdown 控制命令；
- 模拟器画面与游戏存活用 **ADB 截图 + 游戏进程** 检测（见巡检与 `--probe-screen`）。

## 系统托盘与窗口行为

守护进程创建一个不可见消息窗口（不进入任务栏），通过 `Shell_NotifyIcon` 注册托盘图标，
悬浮提示显示下次重启时间。

单击托盘图标：

- 控制台未运行：启动控制台；
- 控制台已打开：恢复并前置已有窗口。

右键菜单：

- 打开控制台
- 立即完整重启 / 只重启 Alas
- 打开日志目录
- 配置（控制台）
- 退出看门狗

关闭控制台窗口（X / Alt+F4 / “退出界面”）**只退出 GUI**，后台看门狗与托盘图标继续运行；
再次单击托盘图标即可打开控制台。只有后台看门狗注册托盘图标（GUI 不注册第二份），
因此任务栏通知区域始终只有一个程序图标。

> 为什么不做“隐藏窗口到托盘”：实测 eframe/winit 在窗口隐藏后事件循环仍全速空转，
> 隐藏窗口可占用 **90%+ 单核**。因此采用“关闭控制台 = 退出 GUI，后台常驻托盘”的方案，
> 既符合“关闭回托盘”的直觉，又避免隐藏窗口空转。

### 完全退出（手动停止）

托盘右键“退出看门狗”或执行 `MuMuAlasWatchdog.exe --stop` 会：

1. 写入 `manual_stop.flag`（手动停止标记）和停止标记；
2. 结束 GUI、守护进程以及其它残留看门狗进程；
3. 若正在执行重启，会在当前步骤结束后中止并退出；
4. 监督者任务仍每 2 分钟运行 `--ensure`，但看到手动停止标记后**不会自动拉起**。

恢复运行：执行 `--start`、双击 GUI 后点“启动看门狗”，或重新登录（开机自启会执行 `--start`），
都会先清除手动停止标记再启动。`--check` 会显示“手动停止: 是”。

## 构建

需要 Windows 10/11 x64、PowerShell 7、Rust 1.88+（`x86_64-pc-windows-msvc`）、Visual Studio Build Tools 的「使用 C++ 的桌面开发」组件和 Windows SDK。

```powershell
cd F:\自动化脚本
pwsh -NoProfile -File .\build.ps1
```

脚本默认编译 x64 DLL、运行 Release 测试并构建 EXE。成功后输出
`target\MuMuAlasWatchdog-win-x64.zip` 和 SHA-256。压缩包只包含 EXE、示例配置和 DLL。
构建不会替换当前运行的看门狗，也不会修改本机配置或重启模拟器。

依赖已缓存时可用 `.\build.ps1 -Offline`。只需快速打包时可加 `-SkipTests`。

### 覆盖更新

退出旧版看门狗界面和后台后，在项目根目录运行 `pwsh -NoProfile -File .\update.ps1`。
默认使用上一步生成的 ZIP。可用 `-Package` 指定本地可信发布包，用 `-InstallDir` 指定已有安装目录。
脚本只替换 EXE、DLL 和示例配置，不比较版本号，保留 `config.yml`、外观和日志。
更新项目根目录时，如果本地构建的 EXE 或 DLL 与 ZIP 内文件的 SHA-256 相同，会直接移入该原件，ZIP 仍可用于分发。
文件被锁定且无法替换时，脚本会尝试还原已替换的文件。已加载旧 DLL 的 MuMu 进程需重启后使用新版本。

更新后从原目录启动。自启快捷方式通过 Windows Shell 直接创建或更新，指向该目录下的 EXE。
系统临时目录不可写时，命令输出和截图会改用程序目录的 `.watchdog-tmp`。

部署时只需要：

- `MuMuAlasWatchdog.exe`
- `config.example.yml`（首次运行生成 config.yml，之后读取 config.yml）
- 可选 `icon.ico`（托盘图标优先使用 exe 内嵌资源，文件仅作兜底）
- 可选 `focus_hook_v5.dll`（仅 `focus.mode: hook` 需要，必须与 exe 同目录）

托盘/窗口图标和背景图片通过 `build.rs` 在构建期嵌入，`assets/` 不需要随程序分发。
`cargo build`（debug）会生成带控制台的版本，便于查看 CLI 日志。

## 使用

```powershell
# GUI（默认，双击 exe 等价）
MuMuAlasWatchdog.exe
MuMuAlasWatchdog.exe --gui

# 后台守护
MuMuAlasWatchdog.exe --start       # 后台启动（清除手动停止标记）
MuMuAlasWatchdog.exe --stop        # 手动停止：结束守护+GUI，监督者不再自动拉起
MuMuAlasWatchdog.exe --cli         # 前台 CLI 守护（控制台日志，调试用）

# 状态与手动操作
MuMuAlasWatchdog.exe --check
MuMuAlasWatchdog.exe --probe-screen           # 立即做一次 ADB 截图 + 游戏存活检测
MuMuAlasWatchdog.exe --restart-now
MuMuAlasWatchdog.exe --restart-alas-now
MuMuAlasWatchdog.exe --test-emulator 0                 # 实测指定实例启停，不影响 Alas
MuMuAlasWatchdog.exe --test-emulator 0 --keep-running  # 测试后保留实例运行

# 长期无人值守
MuMuAlasWatchdog.exe --install-autostart
MuMuAlasWatchdog.exe --uninstall-autostart
MuMuAlasWatchdog.exe --install-supervisor     # 计划任务：每 2 分钟 --ensure
MuMuAlasWatchdog.exe --uninstall-supervisor

# 指定配置文件
MuMuAlasWatchdog.exe --config D:\path\config.yml
```

- 看门狗运行时，`--restart-now` / `--restart-alas-now` 会写控制标记，由后台在主循环安全点执行；
  未运行时则由当前进程直接执行。
- `--ensure` 是监督者内部命令：看门狗未运行则拉起，已运行则直接退出；需要以 HIGHEST 任务运行。
- `--test-emulator INDEX` 要求看门狗已停止，避免抢占正在使用的实例。
- 启动 GUI/守护/重启/安装监督者时若当前不是管理员，会自动请求 UAC；`--check`/`--stop` 不会。
- 自动化调试可用环境变量 `MUW_NO_ELEVATE=1` 跳过提权（仅调试用途，生产环境不要设置）。

## 配置

`config.yml` 与 exe 同目录；首次运行从 `config.example.yml` 复制。也可在 GUI「配置」页编辑保存。

| 分组 | 说明 |
| --- | --- |
| `paths` | Alas 根目录、MuMuManager.exe、实例编号、adb.exe、Alas 启动模式（`webui` / `ui` / `minimize`；`auto` = 自动识别） |
| `focus` | MuMu 焦点策略：`minimize` / `hide_window` / `hook`，以及 `hook_dll` |
| `alas` | 需要恢复的 Alas 配置名（对应 `config/<名字>.json`） |
| `schedule` | 固定重启时刻 / 间隔小时、启动立即重启、启动自愈、失败重试、首次宽限 |
| `health` | 巡检间隔、ADB 失败阈值、**ADB 截图/游戏存活检测**、模拟器内存上限、模拟器/Alas 退出自愈、任务卡死判定与冷却 |
| `timeouts` | 关闭/启动模拟器、ADB 就绪、Alas 启动、调度器启动超时 |
| `process` | adb server 清理、`reloadalas` 自动开始、结束 Alas 等待时间 |
| `monitor` | 状态日志间隔、status.json、自身内存/句柄/运行时长自重启阈值 |
| `logging` | 日志目录、保留天数、日志级别 |
| `advanced` | MuMuManager 命令超时 |

- 保存配置时保留未知键，并把原文件备份为 `config.yml.bak`；
- 保存后自动请求后台热重载：后台在主循环安全点校验并应用配置，失败则保留旧配置并显示原因；
- 外部修改配置后，可在 GUI 点击“热重载已保存配置”；
- 外观设置独立保存在 `gui-appearance.json`，不触发后台配置热重载；
- 自我监控阈值配合监督者任务：超限时记录日志并有序退出，2 分钟内由 `--ensure` 重新拉起。

## 日志、状态与可观测性

- `logs/watchdog_YYYYMMDD.log`：按天滚动，保留 14 天；
- `status.json`：模拟器 / ADB / Alas / 截图存活状态、看门狗自身前台内存/私有内存/句柄/CPU、是否管理员、
  下次重启、上次重启结果；模拟器部分包含系统 API 的 `api_pid` / `process_count`，
  截图部分包含 `screen_ok` / `game_ok` / 分辨率 / 非黑屏比例 / 平均亮度；
- 每 `monitor.status_log_seconds` 输出一条状态日志，例如：

  ```text
  [状态] 看门狗自身: 前台内存 15.1 MB / 私有内存 2.9 MB / 句柄 174 / CPU 0.08% | 计划: 2026-11-06 15:25:54
  ```

- `crash.log`：panic 时写入原因与调用栈（窗口化进程没有控制台，便于事后定位）；
- 托盘悬浮提示同步显示下次重启时间。

### 性能参考（本机实测）

| 项目 | 实测 |
| --- | ---: |
| 守护进程空闲 CPU | 0.08% 单核（≈0.005% 整机 16 线程） |
| 守护进程常驻内存 | 前台内存 ≈ 15 MB / 私有内存 ≈ 2.9 MB / 句柄 ≈ 174 |
| GUI 可见时 CPU | ≈ 0.1% 单核（2 秒重绘一次） |
| MuMuManager 调用 | 仅 launch/shutdown/main 控制时调用；巡检不查询状态 |
| ADB 截图存活检测 | 每 60 秒一次，截图+游戏进程检查约 1 秒 |
| 完整重启耗时 | ≈ 40 秒 |

## GUI

- **运行概览**：状态卡、下次重启、看门狗 CPU/内存/句柄、启动/停止/重启按钮、开机自启与监督者安装；
- **配置**：路径选择、计划/健康/超时/监控等结构化编辑，保存并热重载；
  `paths.launch_mode = webui` 时，Alas 启动方式右侧提供“打开配置页面”按钮，直接打开 WebUI；
- **运行日志**：自动刷新最近日志，可打开日志目录；
- **外观**：背景与控件透明度拖动实时预览、内置/自定义背景、恢复默认、保存外观。

界面统一使用 #0096FA 主题和微软雅黑（mmap 共享系统字体，避免重复解析 TTC）；
背景按窗口等比铺满裁切，支持 PNG/JPEG/WebP（≤32 MB、边长 ≤8192），文件缺失时回退内置背景。
外观设置保存到 `gui-appearance.json`，下次启动自动恢复。

## 目录结构

```text
F:\自动化脚本\
├─ src\
│  ├─ main.rs / lib.rs          # 入口与模块导出
│  ├─ cli.rs                    # CLI 子命令（GUI / 后台 / 维护命令）
│  ├─ watchdog.rs               # 主编排：重启、巡检、调度、自监控、单实例锁
│  ├─ emulator.rs / alas.rs     # MuMuManager 与 Alas 控制（含 webui/ui/minimize）
│  ├─ focus_guard.rs            # MuMu 焦点策略（minimize / hide_window / hook）
│  ├─ layout.rs / logwatch.rs   # 环境探测与日志增量读取
│  ├─ schedule.rs / status.rs   # 计划计算与状态采集
│  ├─ config.rs                 # config.yml 读取
│  ├─ config_editor.rs + config_editor\  # 配置草稿、字段、中文标签
│  ├─ gui.rs                    # 原生窗口入口
│  ├─ gui\app.rs + app\         # 页面、状态、关闭/窗口生命周期
│  ├─ gui\theme\ + background.rs + fonts.rs + worker.rs
│  ├─ tray.rs                   # 系统托盘（隐藏窗口 + Shell_NotifyIcon）
│  ├─ instance.rs / reload.rs   # 单实例互斥与配置热重载
│  ├─ appearance.rs             # 外观配置模型与读写
│  ├─ integrations.rs           # 开机自启、计划任务监督者
│  ├─ logger.rs / output.rs     # 按天日志、自身指标、输出
│  ├─ win32.rs / util.rs        # Win32 与通用工具
│  └─ constants.rs
├─ assets\                      # 构建期图标/背景源图（运行时不需）
├─ build.rs / app.rc            # 资源嵌入
├─ docs\gui-rust.png            # 控制台截图
├─ tests\core.rs                # 计划/工具集成测试
├─ tools\focus_hook.c           # 焦点 Hook DLL 源码
├─ focus_hook_v5.dll            # focus.mode=hook 时注入 MuMu 的 DLL
├─ config.example.yml           # 配置示例
├─ icon.ico                     # 托盘图标兜底
└─ MuMuAlasWatchdog.exe         # 正式入口
```

## 与 Python 版的关系

- Rust 版：`F:\自动化脚本`（当前正式运行版本）
- Python 版：`F:\自动化脚本-python-legacy`（归档保留，可回退）
- GitHub：`main` = Rust 版；`python-legacy` 分支 = 原 Python 版历史

回退方法：先 `MuMuAlasWatchdog.exe --stop` 停 Rust 看门狗，再到
`F:\自动化脚本-python-legacy` 执行 `python -m mumu_alas_watchdog --start` 并重新安装自启。

## 验证记录（2026-11-24）

线上事故复盘的修复记录（`hook` 模式把桌面焦点锁死 + 托盘点了没反应）：

- **现象**：10:29 的重启卡在“等待 MuMu 实例进程出现”，`focus_guard.on` 一直没被删除；
  托盘“立即重启/退出”全部无效，日志停在 10:32:25；
- **证据**：`focus-hook.log` 里全局 CBT Hook 把 DLL 注入到了桌面上大量 GUI 进程
  （`focus_hook attached` / `IAT patched functions=0` 刷屏）；事件日志 10:32:31
  `Taskmgr.exe` 在 `focus_hook_v4.dll_unloaded` 上 `0xc0000005`；10:30:21 / 10:30:27
  另有两个 `MuMuAlasWatchdog.exe` 实例在 `msvcrt.dll` 崩溃（`0xc0000005` / `0xc000041d`，
  都是被 CBT Hook 带进去的 v4 DLL 改了宿主 IAT 之后又跟着 Hook 一起卸载）；
  `focus-hook.log` 还记录了 `pid=5776 blocked SetForegroundWindow`——看门狗自己的
  `SetForegroundWindow` 被自己注入的 Hook 拦掉了，托盘菜单自然点不动；
- **修复**：`focus_hook_v5.dll` 只在宿主是 MuMu 进程时才打 IAT 补丁，拦截按窗口归属过滤；
  `focus_guard.rs` 增加降级（注入失败 / 保护超过 150 秒 → 删除开关改 Win32 最小化）；
  `inject_dll` 失败时释放远程内存并打印 `os error 87` 的具体判断（目标已退出 / 位数不匹配 / 受保护）；
  启动模拟器、等 ADB、硬恢复等长循环可被停止标记打断；托盘退出不再在托盘线程里跑 taskkill，
  15 秒未有序退出则强退；看门狗启动时清理残留的 `focus_guard.on`；
  `run_cmd` 的输出改走临时文件（不再用管道），避免 adb 这类会 fork 后台 server 的程序
  把看门狗卡死在读管道上；
- **验证**：`cargo test --release` 全绿（20 + 8 + 1 项）；`gcc -shared -O2 -o focus_hook_v5.dll
  tools/focus_hook.c -luser32 -lkernel32` 无告警；`--check` 读取新配置正常。

### 另一个根因：ADB 一整天连不上（不是看门狗的问题）

- **现象**：10:27 起 `adb devices` 一直为空，`adb connect 127.0.0.1:16384` 报 **10061 积极拒绝**，
  宿主没有任何进程监听 16384；巡检连续 165+ 次 ADB 异常，看门狗反复重启模拟器也治不好；
- **根因**：10:26:52 MuMu 把「ADB 调试」模式写成了 `remote_connect`
  （`F:\mm\MuMuPlayer\vms\MuMuPlayer-15.0-0\configs\customer_config.json` 里的
  `other_setting.adb_debug_setting.mode.choose`）。这个模式下 guest 的 `adbd`
  **不监听 TCP 5555**（`getprop service.adb.tcp.port` 为空），宿主的 16384→5555 转发没有目标，
  MuMuManager 自己的 `adb -c connect` 也只会回 `vm not ready`；
- **判断方法**（不需要 ADB，走 MuMu 自己的通道）：
  ```powershell
  MuMuManager.exe sh -v 0 -c "getprop sys.boot_completed"     # 1 = Android 已启动
  MuMuManager.exe sh -v 0 -c "getprop service.adb.tcp.port"   # 空 = adbd 没开 TCP
  ```
- **修复（实测重启模拟器后仍有效）**：
  ```powershell
  MuMuManager.exe sh -v 0 -c "setprop persist.adb.tcp.port 5555"
  MuMuManager.exe sh -v 0 -c "stop adbd; start adbd"
  adb connect 127.0.0.1:16384
  ```
  同时把 `customer_config.json` 的 adb 模式改回 `other_setting.adb_debug_setting.mode.local_connect`
  （只改 `.nemu` 里的转发规则没用，模式值会决定 `hostip` 绑到 0.0.0.0 还是 127.0.0.1）；
- **遗留僵尸**：10:31 那次混乱留下一个 `MuMuNxMain.exe` pid=9544（0~2MB、无窗口，
  管理员 `Stop-Process -Force` 也杀不掉，`OpenProcess` 报 5、`CreateRemoteThread` 报 87）；
  它同时是当时“注入失败”报错的来源——不是注入器的问题，是目标进程本身坏了，重启系统才会清掉；
- **修复后实测**：18:07 手动触发一次完整重启，**37 秒**完成：
  hook 注入 4 个进程 → ADB 10 秒恢复 → Alas WebUI 4 秒就绪 → 收尾最小化 3 个窗口；
  下一次定时重启 00:07:25，截图存活检测正常。

### 本次事故的时间线（日志复核）

| 时间 | 事件 |
| --- | --- |
| 10:29:34 | ADB 连续 3 次异常，触发完整重启 |
| 10:29:46 | hook 保护武装：写 `focus_guard.on` + 全局 CBT Hook，注入 `MuMuNxMain` 28700 成功 |
| 10:29:48 | `control launch` 因 `拒绝访问 (os error 5)` 失败；开始等实例进程 |
| 10:30:19~10:32:25 | 每 30 秒输出一次“等待系统进程出现中”，重启流程卡住，保护开关一直关着 |
| 10:30:21 / 10:30:27 | 两个被 CBT Hook 注入 v4 DLL 的看门狗实例在 `msvcrt.dll` 崩溃 |
| 10:31:24 | 注入 `MuMuNxMain` 9544 失败：`CreateRemoteThread 参数错误 (os error 87)`；8 秒后 46680 注入成功 |
| 10:32:11 / 10:32:16 | 托盘“退出”两次都在 `kill_other_watchdog_processes`（pid=49528）上卡住 5 秒 |
| 10:32:31 | `Taskmgr.exe` 在 `focus_hook_v4.dll_unloaded` 上崩溃（Hook 卸载后 IAT 还指着已卸载的 DLL） |

## 验证记录（2026-11-15）

- `cargo test --release`：全部通过（lib + 计划/工具集成测试 + 单文件 ≤1000 行检查）；
- **webui 模式**：ALAS 以 `toolkit\python.exe gui.py --run alas` 后台运行，无 Electron 窗口；
  `http://127.0.0.1:22267` 返回 **200**，进程树为 Python（`python.exe` → 子进程），
  MuMu 保持最小化；
- **hook 模式**：注入 `MuMuNxMain.exe` / `MuMuNxDevice.exe`，
  全局 CBT Hook 安装成功；完整重启约 1分20秒，期间前台窗口变化 **0 次**，
  结束后 MuMu 主窗口与实例窗口均 `minimized`，保护开关自动删除；
- **视觉配置按钮**：`paths.launch_mode = webui` 时，配置页“Alas 启动方式”右侧显示
  “打开配置页面”，调用默认浏览器打开 WebUI。

## 验证记录（2026-11-06）

- `cargo test --release`：**20 项单元测试 + 9 项集成测试**全部通过
  （含 `stale_emulator_start_never_schedules_past` 与单文件 ≤1000 行检查）；
- `cargo build --release`：单文件窗口化 exe ≈ 9.2 MB；
- **ADB 实例发现**：`adb devices` 识别 `127.0.0.1:16384` → 实例 0；
- **截图存活检测**：`--probe-screen` 实测截图 **1280x720、非黑屏 99.9%、平均亮度 107.2**，
  游戏 `com.bilibili.azurlane` pid 2043、前台 true；巡检每 60 秒输出
  `[截图] 画面正常 1280x720 非黑屏 100.0% | 游戏 com.bilibili.azurlane pid=Some(2043) 前台=true`；
- 完整重启实测（2026-11-05）：关 Alas → 关 MuMu → 启 MuMu → ADB 恢复 → Win32 启动 Alas →
  调度器自动开始，用时 **41 秒**；`launch` 返回 `{"errcode":0}`，模拟器私有内存由 7.45GB 回落到 6.56GB；
- 托盘：`Shell_NotifyIconGetRect` 成功，图标位于通知区域；隐藏消息窗口 `IsWindowVisible=False`；
- 关闭控制台 0.5 秒退出，后台守护与托盘图标保留；单击托盘可在数秒内重新打开控制台；
- 守护进程空闲 CPU 0.08% 单核；自身前台内存 ≈15 MB / 私有内存 ≈2.9 MB；
- **管理员权限**：守护进程日志 `[权限] 守护进程以管理员权限运行`；`status.json` 的
  `watchdog.is_admin=true`；从守护托盘启动的 GUI 父进程 PID = 守护 PID（继承管理员令牌）；
- **监督者 HIGHEST**：任务 XML 为 `<RunLevel>HighestAvailable</RunLevel>`，`--ensure` 后台拉起无 UAC；
- **手动停止**：托盘退出/`--stop` 后守护与 GUI 全部退出（进程列表 0 个看门狗），
  `manual_stop.flag` 保留，监督者运行 `--ensure` 也未拉起；`--start` 后恢复正常；
- **系统 API 状态**：`status.json` 中 `emulator.api_pid` / `api_process_alive` 来自进程 API，
  `status.json` 不再包含 MuMuManager 自报状态字段；
- 监督者计划任务每 2 分钟执行 `--ensure`，Last Result 0；开机自启指向正式 exe；
- **单文件行数**：`watchdog.rs` 拆分为 `watchdog/{health,print,daemon,tests}.rs`，
  所有源码/测试文件均 ≤1000 行，`tests/line_limit.rs` 自动回归。

## 维护与故障排查

- **看自己内存**：看日志 `[状态] 看门狗自身: 前台内存 … / 私有内存 … / 句柄 …`，正常应长期稳定在
  前台内存 5~10MB、私有内存 2~3MB；若私有内存/句柄持续增长，请保留日志反馈。
- **看模拟器内存**：看 `[状态] 模拟器: 前台内存=XGB 私有内存=YGB`。模拟器私有内存会在两次重启间上涨，
  属模拟器自身行为；可在 `config.yml` 设置 `health.mumu_memory_limit_gb`（如 9）提前触发重启。
- **启动失败**：搜索 `[MuMu] launch 返回`、`[MuMu] 等待启动中`、`[MuMu] 执行硬恢复`。
  若硬恢复后仍失败，请手动打开 MuMu 检查是否可启动（必要时重启系统或更新 MuMu）；
  `last_cycle.error` 与日志会记录具体失败原因。
- **重启风暴保护**：失败后会进入 30 分钟~1 小时冷却，冷却日志形如
  `[计划] 重启失败，将在 … 重试；冷却期内不再由巡检自动触发`。
- **重启循环**：如果看到“成功 → 几秒后又开始完整重启”，检查日志中的
  `下一次定时重启` 是否为未来时间、以及是否有 `模拟器启动时间校正为` 记录；
  新版已强制把下次重启时间限制在未来（≥60 秒）。
- **截图/游戏存活**：搜索 `[截图]`。正常为
  `画面正常 1280x720 非黑屏 100.0% | 游戏 com.bilibili.azurlane pid=... 前台=true`；
  黑屏连续 2 次或游戏进程连续 3 次未发现会触发完整重启，可用 `--probe-screen` 立即手测。
  截图通过 `adb shell screencap` + `adb pull` 完成，可在 `health.screen_*` 调整阈值。
- **托盘图标消失**：先确认后台看门狗是否在运行（`--check` 或任务管理器）；监督者任务每 2 分钟会拉起。
- 日志保留 14 天，`crash.log` 保存 panic 调用栈。

## 注意

1. 定时重启会中断当前 Alas 任务；手动玩游戏前请先 `--stop`（或托盘“退出看门狗”）；
2. 看门狗、模拟器和 Alas 都依赖当前用户的交互桌面会话，**不要注册为 Windows 服务**；
3. 开机自启快捷方式会触发 UAC（自提权）；监督者任务是 HIGHEST，登录后可在后台无弹窗拉起；
4. 首次在新机器运行前，请确认 `config.yml` 的 `paths.alas_root` / `paths.mumu_manager`；
5. Windows 可能把新托盘图标收进“隐藏的图标”溢出区，可在任务栏设置中固定显示；
6. 旧版本进程仍在运行时，先正常退出一次再启动新版，才能获得配置热重载等新能力；
7. **代码约束：单个 `.rs` 文件不得超过 1000 行**，`cargo test` 中的 `tests/line_limit.rs` 会自动检查。
7. “退出看门狗”是手动停止：监督者不会自动拉起，需 `--start` 或重新登录恢复。
