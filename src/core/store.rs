use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io;
use std::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use super::DiskState;

/// 默认动作（GLOSSARY.md）：决定对在线磁盘执行的动作是“休眠”还是“离线”；默认值为“休眠”。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DefaultAction {
    /// 停转并拒绝卷访问，盘符仍可见。
    #[default]
    Sleep,
    /// 在休眠基础上再置离线属性，卷从系统完全消失。
    Offline,
}

/// 定时策略的目标状态（GLOSSARY.md：休眠/离线）；唤醒不在定时策略范围内。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ScheduleTargetState {
    /// 转入休眠（停转并拒绝卷访问，盘符仍可见）。
    #[default]
    Sleep,
    /// 转入离线（在休眠基础上卷从系统完全消失）。
    Offline,
}

/// 定时触发时刻（本地时间），JSON 序列化为 `"HH:mm:ss"`，反序列化同时兼容 `"HH:mm:ss"`、`"HH:mm"` 与小数秒。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct ScheduleTime {
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl ScheduleTime {
    pub const fn new(hour: u8, minute: u8, second: u8) -> Option<Self> {
        if hour < 24 && minute < 60 && second < 60 {
            Some(Self {
                hour,
                minute,
                second,
            })
        } else {
            None
        }
    }

    pub const fn from_hm(hour: u8, minute: u8) -> Option<Self> {
        Self::new(hour, minute, 0)
    }
}

impl fmt::Display for ScheduleTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}:{:02}", self.hour, self.minute, self.second)
    }
}

impl FromStr for ScheduleTime {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        let mut parts = s.split(':');
        let hour_str = parts
            .next()
            .ok_or_else(|| format!("invalid ScheduleTime: {s}"))?;
        let min_str = parts
            .next()
            .ok_or_else(|| format!("invalid ScheduleTime: {s}"))?;
        let sec_part = parts.next();
        if parts.next().is_some() {
            return Err(format!("invalid ScheduleTime: {s}"));
        }

        let hour = parse_two_digit_u8(hour_str).ok_or_else(|| format!("invalid hour: {s}"))?;
        let minute = parse_two_digit_u8(min_str).ok_or_else(|| format!("invalid minute: {s}"))?;
        let second = match sec_part {
            None => 0,
            Some(sec_token) => {
                let sec_base = match sec_token.split_once('.') {
                    Some((whole, frac)) => {
                        if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                            return Err(format!("invalid fractional seconds: {s}"));
                        }
                        whole
                    }
                    None => sec_token,
                };
                parse_two_digit_u8(sec_base).ok_or_else(|| format!("invalid second: {s}"))?
            }
        };

        Self::new(hour, minute, second).ok_or_else(|| format!("time out of range: {s}"))
    }
}

fn parse_two_digit_u8(token: &str) -> Option<u8> {
    if !(1..=2).contains(&token.len()) || !token.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    token.parse::<u8>().ok()
}

impl Serialize for ScheduleTime {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ScheduleTime {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse::<Self>().map_err(de::Error::custom)
    }
}

/// 定时策略的星期集合（flags）：兼容 C# `[Flags] DayOfWeekMask`（`0..=127`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct DayOfWeekMask(u8);

impl DayOfWeekMask {
    pub const NONE: Self = Self(0);
    pub const MONDAY: Self = Self(1);
    pub const TUESDAY: Self = Self(2);
    pub const WEDNESDAY: Self = Self(4);
    pub const THURSDAY: Self = Self(8);
    pub const FRIDAY: Self = Self(16);
    pub const SATURDAY: Self = Self(32);
    pub const SUNDAY: Self = Self(64);
    pub const EVERY_DAY: Self = Self(127);

    pub const fn bits(self) -> u8 {
        self.0
    }

    pub const fn from_bits(bits: u8) -> Option<Self> {
        if bits <= Self::EVERY_DAY.0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    pub const fn from_bits_truncate(bits: u8) -> Self {
        Self(bits & Self::EVERY_DAY.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl BitOr for DayOfWeekMask {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for DayOfWeekMask {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for DayOfWeekMask {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

impl BitAndAssign for DayOfWeekMask {
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

impl fmt::Display for DayOfWeekMask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let masked = Self::from_bits_truncate(self.0);
        if masked == Self::NONE {
            return f.write_str("None");
        }
        if masked == Self::EVERY_DAY {
            return f.write_str("EveryDay");
        }

        const FLAGS: [(DayOfWeekMask, &str); 7] = [
            (DayOfWeekMask::MONDAY, "Monday"),
            (DayOfWeekMask::TUESDAY, "Tuesday"),
            (DayOfWeekMask::WEDNESDAY, "Wednesday"),
            (DayOfWeekMask::THURSDAY, "Thursday"),
            (DayOfWeekMask::FRIDAY, "Friday"),
            (DayOfWeekMask::SATURDAY, "Saturday"),
            (DayOfWeekMask::SUNDAY, "Sunday"),
        ];

        let mut first = true;
        for (flag, name) in FLAGS {
            if masked.contains(flag) {
                if !first {
                    f.write_str(", ")?;
                }
                f.write_str(name)?;
                first = false;
            }
        }
        Ok(())
    }
}

impl FromStr for DayOfWeekMask {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err("empty DayOfWeekMask".to_string());
        }

        let mut mask = Self::NONE;
        for part in trimmed.split(',') {
            let token = part.trim();
            if token.is_empty() {
                return Err(format!("invalid DayOfWeekMask token in: {s}"));
            }
            let flag = if token.eq_ignore_ascii_case("None") {
                Self::NONE
            } else if token.eq_ignore_ascii_case("Monday") {
                Self::MONDAY
            } else if token.eq_ignore_ascii_case("Tuesday") {
                Self::TUESDAY
            } else if token.eq_ignore_ascii_case("Wednesday") {
                Self::WEDNESDAY
            } else if token.eq_ignore_ascii_case("Thursday") {
                Self::THURSDAY
            } else if token.eq_ignore_ascii_case("Friday") {
                Self::FRIDAY
            } else if token.eq_ignore_ascii_case("Saturday") {
                Self::SATURDAY
            } else if token.eq_ignore_ascii_case("Sunday") {
                Self::SUNDAY
            } else if token.eq_ignore_ascii_case("EveryDay") {
                Self::EVERY_DAY
            } else {
                return Err(format!("unknown DayOfWeekMask flag: {token}"));
            };
            mask |= flag;
        }
        Ok(mask)
    }
}

impl Serialize for DayOfWeekMask {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for DayOfWeekMask {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DayOfWeekMaskVisitor;

        impl de::Visitor<'_> for DayOfWeekMaskVisitor {
            type Value = DayOfWeekMask;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a C# DayOfWeekMask flags string or integer bitmask (0..=127)")
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                u8::try_from(value)
                    .ok()
                    .and_then(DayOfWeekMask::from_bits)
                    .ok_or_else(|| {
                        E::custom(format!("DayOfWeekMask bitmask out of range: {value}"))
                    })
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                u64::try_from(value)
                    .map_err(|_| E::custom(format!("DayOfWeekMask bitmask out of range: {value}")))
                    .and_then(|v| self.visit_u64(v))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                value.parse::<DayOfWeekMask>().map_err(E::custom)
            }
        }

        deserializer.deserialize_any(DayOfWeekMaskVisitor)
    }
}

/// 定时策略（GLOSSARY.md）：在指定星期集合的指定时刻，把指定磁盘转入指定状态。
/// 按磁盘序列号绑定身份（DESIGN.md 2.1），不受盘符/盘号变化影响；持久化于 `settings.json`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DiskSchedule {
    /// 策略标识（GUID），供 UI 编辑/删除定位。
    pub id: String,
    /// 目标磁盘的序列号。
    pub serial_number: String,
    /// 触发时刻（本地时间）。
    pub at: ScheduleTime,
    /// 触发的星期集合。
    pub days: DayOfWeekMask,
    /// 触发后要把磁盘转入的目标状态。
    pub target: ScheduleTargetState,
}

fn default_true() -> bool {
    true
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// 应用设置文档（`settings.json`），字段命名兼容 `%LOCALAPPDATA%\SleepyHDD\settings.json`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct AppSettings {
    /// 默认动作；未设置时为休眠。
    #[serde(default)]
    pub default_action: DefaultAction,
    /// 开机自动启动开关；未设置时为关。
    #[serde(default)]
    pub auto_start_enabled: bool,
    /// 唤醒后对刚解锁的卷发一次轻量预读触发起转（DESIGN.md 2.5）；未设置时默认开。
    #[serde(default = "default_true")]
    pub wake_pre_read_enabled: bool,
    /// 定时策略列表；旧文件缺失或为 null 时为空列表。
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub schedules: Vec<DiskSchedule>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            default_action: DefaultAction::Sleep,
            auto_start_enabled: false,
            wake_pre_read_enabled: true,
            schedules: Vec::new(),
        }
    }
}

impl AppSettings {
    /// 解析设置 JSON（兼容 UTF-8 BOM）；内容为空或损坏时安全回退到默认设置。
    pub fn parse_or_default(json: &str) -> Self {
        let trimmed = json.strip_prefix('\u{FEFF}').unwrap_or(json);
        serde_json::from_str(trimmed).unwrap_or_default()
    }

    /// 序列化为格式化的 JSON 字符串。
    pub fn to_pretty_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }
}

/// 设置持久化缝隙：`settings.json` 的读写，Core 定义、`FileSettingsStore` 实现、测试可注入替身。
pub trait SettingsStore: Send + Sync {
    /// 读取设置；文件缺失或损坏时返回默认值。
    fn load(&self) -> AppSettings;

    /// 整体写回设置。
    fn save(&self, settings: &AppSettings) -> io::Result<()>;
}

/// 状态文件缝隙：记录“本软件置为休眠/离线的磁盘”，按序列号匹配（不受盘符/盘号变化影响）。
pub trait StateStore: Send + Sync {
    /// 记录（或更新）某序列号磁盘被本软件置入的状态。
    fn record(&self, serial_number: &str, state: DiskState) -> io::Result<()>;

    /// 移除某序列号的记录（唤醒后调用）。
    fn forget(&self, serial_number: &str) -> io::Result<()>;

    /// 读取全部在案记录：序列号 -> 状态。
    fn load(&self) -> HashMap<String, DiskState>;
}

impl<T: SettingsStore + ?Sized> SettingsStore for &T {
    fn load(&self) -> AppSettings {
        (**self).load()
    }

    fn save(&self, settings: &AppSettings) -> io::Result<()> {
        (**self).save(settings)
    }
}

impl<T: SettingsStore + ?Sized> SettingsStore for Arc<T> {
    fn load(&self) -> AppSettings {
        (**self).load()
    }

    fn save(&self, settings: &AppSettings) -> io::Result<()> {
        (**self).save(settings)
    }
}

impl<T: StateStore + ?Sized> StateStore for &T {
    fn record(&self, serial_number: &str, state: DiskState) -> io::Result<()> {
        (**self).record(serial_number, state)
    }

    fn forget(&self, serial_number: &str) -> io::Result<()> {
        (**self).forget(serial_number)
    }

    fn load(&self) -> HashMap<String, DiskState> {
        (**self).load()
    }
}

impl<T: StateStore + ?Sized> StateStore for Arc<T> {
    fn record(&self, serial_number: &str, state: DiskState) -> io::Result<()> {
        (**self).record(serial_number, state)
    }

    fn forget(&self, serial_number: &str) -> io::Result<()> {
        (**self).forget(serial_number)
    }

    fn load(&self) -> HashMap<String, DiskState> {
        (**self).load()
    }
}

/// 根据给定的 `LOCALAPPDATA` 根目录解析数据目录：
/// 优先使用 `%LOCALAPPDATA%\SleepyHDD`（与既有 `.NET` 版一致），若仅存在 `SleepyHdd` 则复用之。
pub fn resolve_data_dir_in(local_app_data: &Path) -> PathBuf {
    let legacy_upper = local_app_data.join("SleepyHDD");
    if legacy_upper.exists() {
        return legacy_upper;
    }
    let camel_case = local_app_data.join("SleepyHdd");
    if camel_case.exists() {
        return camel_case;
    }
    legacy_upper
}

/// 解析默认应用数据目录（`%LOCALAPPDATA%\SleepyHDD`）。
pub fn default_data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .map(|p| p.join("AppData").join("Local"))
        })
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|p| p.join(".local").join("share"))
        })
        .unwrap_or_else(|| PathBuf::from("."));
    resolve_data_dir_in(&base)
}

/// 设置的 JSON 持久化：默认路径 `%LOCALAPPDATA%\SleepyHDD\settings.json`。
pub struct FileSettingsStore {
    gate: Mutex<()>,
    path: PathBuf,
}

impl FileSettingsStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            gate: Mutex::new(()),
            path: path.into(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Default for FileSettingsStore {
    fn default() -> Self {
        Self::new(default_data_dir().join("settings.json"))
    }
}

impl SettingsStore for FileSettingsStore {
    fn load(&self) -> AppSettings {
        let _guard = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        if !self.path.exists() {
            return AppSettings::default();
        }

        match fs::read_to_string(&self.path) {
            Ok(content) => AppSettings::parse_or_default(&content),
            Err(_) => AppSettings::default(),
        }
    }

    fn save(&self, settings: &AppSettings) -> io::Result<()> {
        let _guard = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }

        let json = settings
            .to_pretty_json()
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        fs::write(&self.path, json)
    }
}

/// 状态文件的 JSON 持久化：默认路径 `%LOCALAPPDATA%\SleepyHDD\state.json`。
pub struct FileStateStore {
    gate: Mutex<()>,
    path: PathBuf,
}

impl FileStateStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            gate: Mutex::new(()),
            path: path.into(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_file(&self) -> Vec<DiskEntry> {
        if !self.path.exists() {
            return Vec::new();
        }

        let Ok(content) = fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        let trimmed = content.strip_prefix('\u{FEFF}').unwrap_or(&content);
        serde_json::from_str::<StateDocument>(trimmed)
            .map(|doc| doc.disks)
            .unwrap_or_default()
    }

    fn write_file(&self, disks: &[DiskEntry]) -> io::Result<()> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }

        let json = serde_json::to_string_pretty(&StateDocumentRef { disks })
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        fs::write(&self.path, json)
    }
}

impl Default for FileStateStore {
    fn default() -> Self {
        Self::new(default_data_dir().join("state.json"))
    }
}

impl StateStore for FileStateStore {
    fn record(&self, serial_number: &str, state: DiskState) -> io::Result<()> {
        let _guard = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let mut disks = self.read_file();
        disks.retain(|entry| entry.serial_number != serial_number);
        disks.push(DiskEntry {
            serial_number: serial_number.to_string(),
            state,
        });
        self.write_file(&disks)
    }

    fn forget(&self, serial_number: &str) -> io::Result<()> {
        let _guard = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let mut disks = self.read_file();
        disks.retain(|entry| entry.serial_number != serial_number);
        self.write_file(&disks)
    }

    fn load(&self) -> HashMap<String, DiskState> {
        let _guard = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let mut map = HashMap::new();
        for entry in self.read_file() {
            map.insert(entry.serial_number, entry.state);
        }
        map
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StateDocument {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    disks: Vec<DiskEntry>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct StateDocumentRef<'a> {
    disks: &'a [DiskEntry],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DiskEntry {
    serial_number: String,
    state: DiskState,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_time_parses_hms_hm_and_fractional_seconds() {
        assert_eq!(
            "23:30:00".parse::<ScheduleTime>().unwrap(),
            ScheduleTime::new(23, 30, 0).unwrap()
        );
        assert_eq!(
            "01:30".parse::<ScheduleTime>().unwrap(),
            ScheduleTime::new(1, 30, 0).unwrap()
        );
        assert_eq!(
            "09:05:07.1234567".parse::<ScheduleTime>().unwrap(),
            ScheduleTime::new(9, 5, 7).unwrap()
        );
        assert!("24:00:00".parse::<ScheduleTime>().is_err());
        assert!("12:60".parse::<ScheduleTime>().is_err());
        assert!("invalid".parse::<ScheduleTime>().is_err());
    }

    #[test]
    fn schedule_time_serializes_as_hh_mm_ss() {
        let t = ScheduleTime::from_hm(1, 5).unwrap();
        assert_eq!(serde_json::to_string(&t).unwrap(), r#""01:05:00""#);
        let parsed: ScheduleTime = serde_json::from_str(r#""23:30""#).unwrap();
        assert_eq!(parsed, ScheduleTime::new(23, 30, 0).unwrap());
    }

    #[test]
    fn day_of_week_mask_serializes_as_csharp_flags_strings() {
        assert_eq!(
            serde_json::to_string(&DayOfWeekMask::NONE).unwrap(),
            r#""None""#
        );
        assert_eq!(
            serde_json::to_string(&DayOfWeekMask::EVERY_DAY).unwrap(),
            r#""EveryDay""#
        );
        assert_eq!(
            serde_json::to_string(&DayOfWeekMask::SUNDAY).unwrap(),
            r#""Sunday""#
        );
        assert_eq!(
            serde_json::to_string(&(DayOfWeekMask::MONDAY | DayOfWeekMask::FRIDAY)).unwrap(),
            r#""Monday, Friday""#
        );
    }

    #[test]
    fn day_of_week_mask_deserializes_flags_strings_and_bitmasks() {
        assert_eq!(
            serde_json::from_str::<DayOfWeekMask>(r#""None""#).unwrap(),
            DayOfWeekMask::NONE
        );
        assert_eq!(
            serde_json::from_str::<DayOfWeekMask>(r#""EveryDay""#).unwrap(),
            DayOfWeekMask::EVERY_DAY
        );
        assert_eq!(
            serde_json::from_str::<DayOfWeekMask>(r#""monday, FRIDAY""#).unwrap(),
            DayOfWeekMask::MONDAY | DayOfWeekMask::FRIDAY
        );
        assert_eq!(
            serde_json::from_str::<DayOfWeekMask>(r#""Tuesday,Thursday""#).unwrap(),
            DayOfWeekMask::TUESDAY | DayOfWeekMask::THURSDAY
        );
        assert_eq!(
            serde_json::from_str::<DayOfWeekMask>("17").unwrap(),
            DayOfWeekMask::MONDAY | DayOfWeekMask::FRIDAY
        );
        assert_eq!(
            serde_json::from_str::<DayOfWeekMask>("127").unwrap(),
            DayOfWeekMask::EVERY_DAY
        );
        assert_eq!(
            serde_json::from_str::<DayOfWeekMask>("0").unwrap(),
            DayOfWeekMask::NONE
        );
        assert!(serde_json::from_str::<DayOfWeekMask>("128").is_err());
        assert!(serde_json::from_str::<DayOfWeekMask>("-1").is_err());
        assert!(serde_json::from_str::<DayOfWeekMask>(r#""Funday""#).is_err());
        assert!(serde_json::from_str::<DayOfWeekMask>(r#""""#).is_err());
    }

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "sleepy-hdd-store-test-{label}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn resolve_data_dir_prefers_legacy_sleepy_hdd_and_supports_existing_camel_case() {
        let guard = TempDirGuard::new("dir");
        assert_eq!(
            resolve_data_dir_in(guard.path()),
            guard.path().join("SleepyHDD")
        );

        let camel = guard.path().join("SleepyHdd");
        fs::create_dir_all(&camel).unwrap();
        let resolved = resolve_data_dir_in(guard.path());
        assert!(
            resolved == guard.path().join("SleepyHDD") || resolved == camel,
            "unexpected resolved dir: {resolved:?}"
        );
    }

    #[test]
    fn file_settings_store_defaults_round_trips_and_falls_back_on_corrupt_json() {
        let guard = TempDirGuard::new("settings");
        let path = guard.path().join("nested").join("settings.json");
        let store = FileSettingsStore::new(&path);

        let initial = store.load();
        assert_eq!(initial, AppSettings::default());

        let schedule = DiskSchedule {
            id: "0123456789abcdef0123456789abcdef".to_string(),
            serial_number: "ZAVR1ABC".to_string(),
            at: ScheduleTime::new(23, 30, 0).unwrap(),
            days: DayOfWeekMask::MONDAY | DayOfWeekMask::FRIDAY,
            target: ScheduleTargetState::Offline,
        };
        let saved = AppSettings {
            default_action: DefaultAction::Offline,
            auto_start_enabled: true,
            wake_pre_read_enabled: false,
            schedules: vec![schedule.clone()],
        };
        store.save(&saved).expect("save settings");

        let json = fs::read_to_string(&path).expect("read settings json");
        assert!(json.contains("DefaultAction"));
        assert!(json.contains("Offline"));
        assert!(json.contains("Monday, Friday"));
        assert!(json.contains("23:30:00"));

        let reloaded = FileSettingsStore::new(&path).load();
        assert_eq!(reloaded, saved);

        fs::write(&path, "{ not valid json").unwrap();
        assert_eq!(FileSettingsStore::new(&path).load(), AppSettings::default());
    }

    #[test]
    fn file_settings_store_loads_legacy_dotnet_json_variants() {
        let guard = TempDirGuard::new("legacy-settings");
        let path = guard.path().join("settings.json");

        // Legacy partial file without Schedules / WakePreReadEnabled / AutoStartEnabled
        fs::write(&path, r#"{ "DefaultAction": "Offline" }"#).unwrap();
        let partial = FileSettingsStore::new(&path).load();
        assert_eq!(partial.default_action, DefaultAction::Offline);
        assert!(!partial.auto_start_enabled);
        assert!(partial.wake_pre_read_enabled);
        assert!(partial.schedules.is_empty());

        // Legacy file with UTF-8 BOM, HH:mm, numeric DayOfWeekMask, and null Schedules edge
        let bom_json = "\u{FEFF}{\n  \"DefaultAction\": \"Sleep\",\n  \"AutoStartEnabled\": true,\n  \"WakePreReadEnabled\": false,\n  \"Schedules\": [\n    {\n      \"Id\": \"abc\",\n      \"SerialNumber\": \"HDD1\",\n      \"At\": \"01:30\",\n      \"Days\": 127,\n      \"Target\": \"Sleep\"\n    }\n  ]\n}";
        fs::write(&path, bom_json).unwrap();
        let loaded = FileSettingsStore::new(&path).load();
        assert_eq!(loaded.default_action, DefaultAction::Sleep);
        assert!(loaded.auto_start_enabled);
        assert!(!loaded.wake_pre_read_enabled);
        assert_eq!(loaded.schedules.len(), 1);
        assert_eq!(
            loaded.schedules[0].at,
            ScheduleTime::from_hm(1, 30).unwrap()
        );
        assert_eq!(loaded.schedules[0].days, DayOfWeekMask::EVERY_DAY);
    }

    #[test]
    fn file_state_store_records_updates_forgets_and_handles_corrupt_json() {
        let guard = TempDirGuard::new("state");
        let path = guard.path().join("nested").join("state.json");
        let store = FileStateStore::new(&path);

        assert!(store.load().is_empty());

        store.record("ZAVR1ABC", DiskState::Sleeping).unwrap();
        store.record("OFFLINE1", DiskState::Offline).unwrap();

        let entries = FileStateStore::new(&path).load();
        assert_eq!(entries.get("ZAVR1ABC"), Some(&DiskState::Sleeping));
        assert_eq!(entries.get("OFFLINE1"), Some(&DiskState::Offline));

        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains("\"Disks\""));
        assert!(json.contains("\"SerialNumber\""));
        assert!(json.contains("\"Sleeping\""));

        // Overwrite existing serial
        store.record("ZAVR1ABC", DiskState::Offline).unwrap();
        let updated = FileStateStore::new(&path).load();
        assert_eq!(updated.len(), 2);
        assert_eq!(updated.get("ZAVR1ABC"), Some(&DiskState::Offline));

        // Forget one
        store.forget("ZAVR1ABC").unwrap();
        let after_forget = FileStateStore::new(&path).load();
        assert_eq!(after_forget.len(), 1);
        assert!(!after_forget.contains_key("ZAVR1ABC"));
        assert_eq!(after_forget.get("OFFLINE1"), Some(&DiskState::Offline));

        // Corrupt JSON falls back safely to empty and can recover on subsequent record
        fs::write(&path, "{ corrupt").unwrap();
        assert!(FileStateStore::new(&path).load().is_empty());
        store.record("RECOVER1", DiskState::Sleeping).unwrap();
        assert_eq!(
            FileStateStore::new(&path).load().get("RECOVER1"),
            Some(&DiskState::Sleeping)
        );
    }
}
