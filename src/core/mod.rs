use serde::{Deserialize, Serialize};

/// 默认动作（GLOSSARY.md）：决定对在线磁盘执行的动作是“休眠”还是“离线”。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DefaultAction {
    #[default]
    Sleep,
    Offline,
}

/// 可操作磁盘的软件视角状态（GLOSSARY.md；受限为展示态，不在此枚举内）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiskState {
    Online,
    Sleeping,
    Offline,
}

/// 平台能力边界 trait（DESIGN.md §3：`ui/app -> core -> win32` 通过 trait 抽象解耦）。
pub trait PlatformProbe {
    fn current_process_id(&self) -> u32;
    fn toast_aumid(&self) -> &'static str;
}

/// 应用设置骨架，字段命名兼容 `%LOCALAPPDATA%\SleepyHdd\settings.json`（ADR-0007）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct AppSettings {
    #[serde(default)]
    pub default_action: DefaultAction,
    #[serde(default)]
    pub auto_start_enabled: bool,
    #[serde(default = "default_true")]
    pub wake_pre_read_enabled: bool,
}

fn default_true() -> bool {
    true
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            default_action: DefaultAction::Sleep,
            auto_start_enabled: false,
            wake_pre_read_enabled: true,
        }
    }
}

impl AppSettings {
    /// 解析设置 JSON；内容为空或损坏时安全回退到默认设置。
    pub fn parse_or_default(json: &str) -> Self {
        serde_json::from_str(json).unwrap_or_default()
    }

    /// 序列化为格式化的 JSON 字符串。
    pub fn to_pretty_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }
}

/// 生成启动状态摘要文案。
pub fn startup_status_summary(settings: &AppSettings, probe: &dyn PlatformProbe) -> String {
    format!(
        "就绪（默认动作: {:?}, PID: {}, Toast: {}）",
        settings.default_action,
        probe.current_process_id(),
        probe.toast_aumid()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeProbe;
    impl PlatformProbe for FakeProbe {
        fn current_process_id(&self) -> u32 {
            42
        }

        fn toast_aumid(&self) -> &'static str {
            "SleepyHdd"
        }
    }

    #[test]
    fn default_settings_uses_sleep_as_default_action() {
        let settings = AppSettings::default();
        assert_eq!(settings.default_action, DefaultAction::Sleep);
        assert!(!settings.auto_start_enabled);
        assert!(settings.wake_pre_read_enabled);
    }

    #[test]
    fn settings_round_trips_json_and_falls_back_on_corrupt_input() {
        let json = r#"{"DefaultAction":"Offline","AutoStartEnabled":true}"#;
        let parsed = AppSettings::parse_or_default(json);
        assert_eq!(parsed.default_action, DefaultAction::Offline);
        assert!(parsed.auto_start_enabled);
        assert!(parsed.wake_pre_read_enabled);

        let serialized = parsed.to_pretty_json().expect("serialize");
        let reparsed = AppSettings::parse_or_default(&serialized);
        assert_eq!(reparsed, parsed);

        assert_eq!(
            AppSettings::parse_or_default("{not valid json"),
            AppSettings::default()
        );
    }

    #[test]
    fn startup_summary_uses_injected_platform_probe() {
        let summary = startup_status_summary(&AppSettings::default(), &FakeProbe);
        assert!(summary.contains("PID: 42"));
        assert!(summary.contains("Toast: SleepyHdd"));
    }
}
