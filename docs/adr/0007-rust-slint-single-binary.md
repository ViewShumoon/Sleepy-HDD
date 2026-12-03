# 迁移至 Rust + Slint 真单文件架构（支持 Windows 10/11）

为消除 Windows App Runtime 外部依赖与百兆级发布目录（原 `.NET + WinUI 3` 约 145 MB 且受限 Windows 11），决策将整体技术栈重写为 **Rust + Slint**，编译为不向临时目录释放 DLL 的真·原生单文件 `.exe`（目标红线 ≤ 25–30 MB），同时将支持范围扩大至 **Windows 10 (1903+) 与 Windows 11（x64）**。

核心选型与取舍如下：
- **UI 框架与渲染后端**：采用 Slint（`1.17+` 原生内置 `SystemTrayIcon` 与响应式 `Menu`，Fluent 主题）+ `renderer-software` + `software-renderer-systemfonts`（预计单文件 ~6–10 MB），彻底规避 OpenGL/GPU 上下文在老旧核显、远程桌面或系统唤醒后的黑屏兼容性风险，并直接复用系统字体免内嵌中文字体膨胀；关闭主窗口默认 `HideWindow`，依赖可见 `SystemTrayIcon` 保活事件循环；可接受 GPLv3 或 Slint Royalty-Free 免费许可。
- **系统通知与单实例**：采用 `winrt-toast-reborn` 调用 Windows 原生 WinRT Toast API（启动时在 `HKCU\SOFTWARE\Classes\AppUserModelId\SleepyHdd` 注册显示名及可选图标，不写 HKLM、不建快捷方式），若提权环境下 Toast Broker 异常则降级为 `Shell_NotifyIconW` 托盘气泡；单实例采用 `CreateMutexW` 命名互斥锁 + 命名管道唤醒已有实例主窗口。
- **模块边界与数据兼容**：延续 `core`（纯领域逻辑/单测，零 Win32 依赖）→ `win32`（唯一允许 `unsafe`、`DeviceIoControl`、Restart Manager、任务计划调用的审计边界）→ `ui`（`.slint` 视图与绑定）三层结构；保留 `%LOCALAPPDATA%\SleepyHdd` 下 `settings.json` / `state.json` 格式及 `"Sleepy HDD 开机自动启动"` 计划任务名，实现平滑升级。

Considered options:
- **保留 C# Core/Native + Avalonia UI + NativeAOT**：可大幅复用现有硬件层，但单文件体积紧贴 25–35 MB 上限且常驻内存高于 Rust，仍需逐一处理 NativeAOT 裁剪反射兼容，未能彻底摆脱重型运行时包袱。
- **WebView2 方案（Rust `wry` / Tauri）**：exe 体积虽小但常驻内存大，且在 `requireAdministrator` 提权进程下存在已知 `UserDataFolder` 权限隔离坑，一票否决。
- **Flutter Desktop / Go（Fyne、Gio）**：Flutter Windows 原生不支持真单文件（需外挂解包壳且常驻内存高、Win32 IOCTL 桥接割裂）；Go 处理复杂变长 Win32 C 结构体与事件循环生态不如 Rust `windows` crate 直接。
- **Rust `iced` / `egui` / 原生 Win32 / Slint Skia**：`iced` 复合控件与弹窗打磨成本高于 Slint；`egui` 偏调试工具风；原生 Win32 现代卡片 UI 开发成本过高；Slint Skia 体积（~18–26 MB）与编译重量显著高于 `renderer-software`，且硬件加速对静态磁盘卡片收益有限。

Consequences: 取代 [ADR-0004](./0004-unpackaged-winui3-with-runtime-check.md)，不再需要 MSIX 或 Windows App Runtime 引导器；需以 Rust 重写 `Core` 与 `Native` 逻辑并在 Win10/Win11 真机上完整重跑手测清单验证。
