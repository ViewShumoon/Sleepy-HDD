# Sleepy HDD 设计文档

手动控制内置机械硬盘休眠/离线的 Windows 工具，revoSleep 的现代化替代。技术栈：Rust + Slint（`renderer-software` + 内置 `SystemTrayIcon`，真·原生单文件免安装 exe），支持 Windows 10 (1903+) 与 Windows 11（x64）。术语见 [GLOSSARY.md](./GLOSSARY.md)，关键决策见 [docs/adr/](./docs/adr/)。

## 1. 范围

**做**：受管磁盘（内置固定 HDD，`SeekPenalty=1` 且总线为 ATA/SATA/SCSI）的手动休眠、离线、唤醒；保护模式（休眠期间拒绝访问、磁盘保持沉睡）；定时策略（指定时间把指定盘转入指定状态）；开机自启（可选，默认关）。

**不做（v1 明确排除）**：USB 移动硬盘、NVMe/SSD、系统盘；闲置超时自动休眠；访问即自动唤醒；温度/SMART 监控；记录"哪个进程试图访问"（仅报告"谁阻止了休眠"）；非提权 UI + 提权服务的两进程架构；运行期热插拔自动监听（ADR-0008）。

## 2. 核心功能实现

### 2.1 磁盘枚举与识别

- `SetupDiGetClassDevs(GUID_DEVCLASS_DISKDRIVE)` 枚举磁盘设备，取 `\\.\PhysicalDriveN` 句柄。
- `IOCTL_STORAGE_QUERY_PROPERTY`（`StorageDeviceProperty`）读 `BusType`、序列号、型号、容量；`IOCTL_STORAGE_GET_DEVICE_NUMBER` + 各卷 `IOCTL_STORAGE_GET_DEVICE_NUMBER` 建立 磁盘→卷 映射。
- 判定受管磁盘：`SeekPenalty=1`（`IOCTL_ATA_PASS_THROUGH` 读 IDENTIFY DEVICE，或按 BusType+型号启发式）且非 USB（`BusTypeUsb` 排除）。
- 判定受限：启动/系统卷所在盘、承载 pagefile 的盘（读 `HKLM\...\Memory Management` 的 `PagingFiles`）、动态盘/Storage Spaces 成员（`IOCTL_STORAGE_QUERY_PROPERTY` 的 `StorageAdapterProperty` + `GET_LENGTH_INFORMATION`/分区类型 `IOCTL_DISK_GET_DRIVE_LAYOUT_EX`）、ATA pass-through 不可用的盘（打开 RW 句柄或试探 SMART 失败）。受限盘在 UI 可见、标注原因、无动作按钮。
- 设备变化：启动时执行一次全量枚举，不做 `WM_DEVICECHANGE` 热插拔广播监听；运行期如需更新列表，通过设置页手动"刷新磁盘列表"触发（ADR-0008）。

### 2.2 状态机

```
在线 ──休眠──▶ 休眠 ──追加离线属性──▶ 离线
在线 ──休眠+离线属性（一步）────────▶ 离线
休眠/离线 ──唤醒──▶ 在线
```

任意两态可直接转换，引擎内部按步骤顺序编排（休眠→离线 = 保持锁定 + 清停转歧义 + 置离线属性；离线→休眠 = 清停转歧义 + 清离线属性、保持锁定）。对已处于目标态的盘，休眠/离线 = 重新停转/重新置属性：只重发 STANDBY IMMEDIATE（离线再补置离线属性），不重做锁卷/卸载/刷缓存（刷缓存会使沉睡盘起转）；自行起转不检测、不自动处理，由用户手动点一次应对（ADR-0006）。

### 2.3 转休眠（保护模式，参考 ADR-0002）

对该盘每个卷：
1. `FSCTL_LOCK_VOLUME`（同步重试约 3 秒）；失败 → 中止并用 Restart Manager（`RmGetList`）列出占用进程，托盘通知，回滚已锁定的卷。
2. `FSCTL_DISMOUNT_VOLUME`。
3. `IOCTL_ATA_PASS_THROUGH`：CACHE FLUSH EXT (0xE7) → STANDBY IMMEDIATE (0xE0)。
   - 必须同步调用；绝不用 SLEEP (0xE6)（用户态无法唤醒）。
4. 记录状态到状态文件。

效果：盘符可见，新访问返回拒绝访问，I/O 到不了磁盘，盘保持沉睡。

### 2.4 转离线

执行 2.3 全部步骤后追加：
5. `IOCTL_DISK_SET_DISK_ATTRIBUTES`，`DISK_ATTRIBUTE_OFFLINE` 置位。

效果：卷从系统消失。离线属性持久，由生命周期规则兜底（ADR-0005）。

### 2.5 唤醒

- 从休眠：`FSCTL_UNLOCK_VOLUME`（关闭卷句柄即隐式解锁亦可）→ 下次访问自然 spin-up（ATA 规范：STANDBY 态收到任何命令自动启动）。
- 从离线：清 `DISK_ATTRIBUTE_OFFLINE` → 卷自动重新挂载、盘符回来 → 下次访问 spin-up。
- 可选：唤醒后立即对卷发一次轻量读，让起转发生在用户点击时而非首次访问时（体验优化，默认开）。

### 2.6 定时策略

进程内定时器（非 Windows Task Scheduler 触发，任务计划仅用于开机自启拉起应用）。触发时执行与手动完全相同的流程；按 2.3 锁不住 → 跳过本次 + 托盘通知，不重试。

### 2.7 生命周期（ADR-0005）

- 启动：读状态文件（按磁盘序列号/唯一 ID 匹配）→ 把记录在案且仍离线的盘清离线属性、上线卷。
- 退出（含托盘"退出"）：把本软件置为休眠/离线的盘全部唤醒，再退出。
- 崩溃：下次启动由启动恢复兜底。

### 2.8 运行时、通知与权限

- 应用清单 `requireAdministrator`（ADR-0003）。
- 原生单文件（Rust + Slint `renderer-software` + `software-renderer-systemfonts`），零外部运行时、不向临时目录释放 DLL（ADR-0007）。
- 单实例：`CreateMutexW` 命名互斥锁判重 + 命名管道向已有实例发送唤醒主窗口指令。
- 系统通知：经 `winrt-toast-reborn` 调用 Windows 原生 WinRT Toast（启动时注册 `HKCU\SOFTWARE\Classes\AppUserModelId\SleepyHdd` 显示名及可选图标），提权环境下若 Toast Broker 调用失败则降级为 `Shell_NotifyIconW` 托盘气泡。
- 开机自启：注册任务计划程序任务（登录触发 + 最高权限），软件内开关负责注册/注销（任务名 `"Sleepy HDD 开机自动启动"`）。

## 3. 架构分层

```
Cargo.toml (Rust 单文件工程，x86_64-pc-windows-msvc)
├─ ui/                   Slint 声明式界面（Fluent 主题，MainWindow + SystemTrayIcon）
├─ src/app/              应用入口、UI 状态绑定、单实例与事件循环保活
├─ src/core/             无 Win32 依赖，可 `cargo test` 单测
│   inventory            枚举分类逻辑（2.1）
│   state_machine        转换编排、按盘串行、跨盘并行（2.2–2.5）
│   scheduler            定时策略（2.6）
│   lifecycle            启动恢复/退出唤醒（2.7）
│   store                settings.json + state.json（%LOCALAPPDATA%\SleepyHdd）
└─ src/win32/            全部 Win32 API 与 IOCTL 结构体（windows-sys / windows）
    ata_pass_through / volume_ops / disk_attributes / storage_query / restart_manager / toast / autostart
```

- 依赖方向：ui/app → core → win32（通过 trait 抽象）。`core` 不引用任何 Win32/Slint 类型。
- `win32` 模块是唯一允许出现 `unsafe` 与 `DeviceIoControl` 的地方，便于审计。
- 目标平台：`x86_64-pc-windows-msvc`，支持 Windows 10 (1903+) 与 Windows 11。

## 4. 界面规格

### 4.1 主窗口

- 顶部条：标题行（左：页面标题，设置页标题左侧显返回箭头；右：磁盘页显设置图标按钮）+ 标题下一行靠左全局按钮（文案跟随默认动作设置："全部休眠"/"全部离线" + "全部唤醒"，Q20-A；"全部休眠"/"全部离线"含对已在目标态盘的重新停转/重新置属性，自行起转时即一次点击的再休眠入口，ADR-0006）。
- 磁盘卡片列表（每盘一张，从顶部开始排列）：
  - 左侧：同一块盘的多个卷在同一行横向排布，每个卷内竖排 `盘符+卷标`、`用量`；型号置于卷下方（次要信息）。
  - 右侧：状态徽章置右上角（`在线`（绿）/`休眠`（黄）/`离线`（灰）/`受限-原因`（红字说明）），**单个**动作按钮（Q19-A）置右下角。
  - 操作失败的红字说明（含占用进程）整行跨左右两列，置于卡片底部。
  - 按钮映射：
    | 当前状态 | 按钮 |
    |---|---|
    | 在线 | 休眠 或 离线（按默认动作设置） |
    | 休眠 | 唤醒 |
    | 离线 | 唤醒 |
    | 受限 | 无按钮 |
- 无受管磁盘时：空态插画 + 文案。

### 4.2 设置页

- 默认动作：下拉框（休眠/离线）。
- 返回：左上角返回箭头（标题左侧）退出设置页。
- 定时策略：列表 + 新增对话框（磁盘、时间、星期、目标状态）。
- 开机自动启动：开关（注册/注销任务计划）。
- 刷新磁盘列表：手动刷新按钮，重新枚举受管磁盘（ADR-0008）。
- 关于。

### 4.3 托盘

- 实现：基于 Slint 内置 `SystemTrayIcon` 与响应式 `Menu`；主窗口关闭默认隐藏（`HideWindow`），依赖可见 `SystemTrayIcon` 保活事件循环。
- 图标状态：任一磁盘休眠/离线时显示"睡眠"变体图标。
- 菜单：打开主窗口；每盘快捷切换（在线↔默认动作，休眠/离线→唤醒）；全部休眠(或全部离线)/全部唤醒；退出。
- 通知：定时触发结果、锁定失败+占用进程列表（经原生 WinRT Toast 展示，异常时降级托盘气泡）。

## 5. 风险与验证

- Intel RST/RAID 模式下 pass-through 可能失败：枚举阶段试探，失败即标受限。
- STANDBY IMMEDIATE 不等待停转完成，UI 状态以"软件视角"为准；IDENTIFY 的 powermode 位可轮询确认（可选）。
- 解锁后卷重新挂载时机由系统决定，唤醒后短暂访问延迟属预期。
- 测试策略：`core`/`win32` 的真 IOCTL 无法靠虚拟环境模拟，仍以"真机手测清单"覆盖；`core::inventory` 的分类逻辑、`core::state_machine` 与 `core::scheduler` 时间计算做可注入的单元测试（`cargo test`）。
