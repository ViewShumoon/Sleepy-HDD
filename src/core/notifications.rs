use crate::core::state_machine::DiskOperationResult;
use crate::core::store::ScheduleTargetState;

/// 一条托盘通知的文本（标题 + 正文 + 级别）；由 App 层交给 Toast/托盘展示，Core 不依赖通知实现。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationMessage {
    pub title: String,
    pub body: String,
    pub severity: NotificationSeverity,
}

/// 托盘通知级别，展示层据此选择图标样式；默认为信息级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NotificationSeverity {
    /// 信息（如定时任务完成）。
    #[default]
    Info,
    /// 警告（如操作失败、定时任务被跳过）。
    Warning,
}

/// 托盘通知文案生成（DESIGN.md 4.3）：唯一文案真源，按 ADR-0008 不含热插拔（接入/移除）通知。
pub struct NotificationMessages;

impl NotificationMessages {
    /// 失败原因文案；无消息时回退"未知错误。"（评审 N3：唯一真源，卡片与通知共用）。
    pub fn failure_text(result: &DiskOperationResult) -> &str {
        result.message.as_deref().unwrap_or(UNKNOWN_FAILURE_TEXT)
    }

    /// 通知正文版失败详情：原因 + 换行 + `占用进程：a、b`（无占用者时省略后半段）。
    pub fn failure_body(result: &DiskOperationResult) -> String {
        Self::failure_detail(result, "\n")
    }

    /// 卡片红字单行版失败详情（DESIGN §4.1）：原因 + 空格 + `占用进程：a、b`。
    pub fn failure_line(result: &DiskOperationResult) -> String {
        Self::failure_detail(result, " ")
    }

    fn failure_detail(result: &DiskOperationResult, separator: &str) -> String {
        if result.occupying_processes.is_empty() {
            Self::failure_text(result).to_string()
        } else {
            format!(
                "{text}{separator}{OCCUPANTS_PREFIX}{list}",
                text = Self::failure_text(result),
                list = result.occupying_processes.join("、"),
            )
        }
    }

    /// 磁盘操作失败通知（警告）：正文含失败原因；锁定失败时附占用进程列表。
    pub fn operation_failed(model: &str, result: &DiskOperationResult) -> NotificationMessage {
        NotificationMessage {
            title: format!("磁盘操作失败 · {model}"),
            body: Self::failure_body(result),
            severity: NotificationSeverity::Warning,
        }
    }

    /// 定时任务完成通知（信息级）：目标状态文案复用状态机映射真源。
    pub fn schedule_succeeded(model: &str, target: ScheduleTargetState) -> NotificationMessage {
        NotificationMessage {
            title: "定时任务完成".to_string(),
            body: format!("{model} 已按计划转入{}。", target.target_label()),
            severity: NotificationSeverity::Info,
        }
    }

    /// 定时任务跳过通知（警告）：磁盘消失/受限等原因导致本次不执行、不重试。
    pub fn schedule_skipped(disk_label: &str, reason: &str) -> NotificationMessage {
        NotificationMessage {
            title: format!("定时任务已跳过 · {disk_label}"),
            body: format!("{disk_label}：{reason}，本次跳过，将于下次计划时间再执行。"),
            severity: NotificationSeverity::Warning,
        }
    }

    /// 定时触发时卷锁定失败（警告）：跳过本次并附占用进程列表，不自动重试。
    pub fn schedule_lock_failed(model: &str, result: &DiskOperationResult) -> NotificationMessage {
        NotificationMessage {
            title: format!("定时任务已跳过 · {model}"),
            body: Self::failure_body(result),
            severity: NotificationSeverity::Warning,
        }
    }
}

/// 失败原因缺省文案（legacy-exploration.md §1.9 精确字符串，评审 N3 唯一真源）。
const UNKNOWN_FAILURE_TEXT: &str = "未知错误。";

/// 占用进程段落前缀（与卡片红字/通知正文同一真源）。
const OCCUPANTS_PREFIX: &str = "占用进程：";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_failed_with_occupants_lists_process_names() {
        let result = DiskOperationResult::failure_with_occupants(
            "卷 E: 正被其他程序占用，无法锁定。",
            vec!["SearchIndexer.exe".to_string(), "MsMpEng.exe".to_string()],
        );

        let message = NotificationMessages::operation_failed("ST1000DM010", &result);

        assert_eq!(message.title, "磁盘操作失败 · ST1000DM010");
        assert_eq!(
            message.body,
            "卷 E: 正被其他程序占用，无法锁定。\n占用进程：SearchIndexer.exe、MsMpEng.exe"
        );
        assert_eq!(message.severity, NotificationSeverity::Warning);
    }

    #[test]
    fn operation_failed_without_occupants_omits_process_section() {
        let result = DiskOperationResult::failure("停转命令失败，已回滚卷锁。");

        let message = NotificationMessages::operation_failed("ST1000DM010", &result);

        assert_eq!(message.body, "停转命令失败，已回滚卷锁。");
        assert!(!message.body.contains("占用进程"));
    }

    #[test]
    fn failure_body_and_failure_line_share_the_single_source_of_truth() {
        // 评审 N3：卡片红字（单行/空格）与通知正文（多行/换行）只分隔符不同，
        // "未知错误。"回退与"占用进程："顿号列表必须出自同一真源。
        let result = DiskOperationResult::failure_with_occupants(
            "卷 D: 正被其他程序占用，无法锁定。",
            vec!["a.exe".to_string(), "b.exe".to_string()],
        );
        assert_eq!(
            NotificationMessages::failure_body(&result),
            "卷 D: 正被其他程序占用，无法锁定。\n占用进程：a.exe、b.exe"
        );
        assert_eq!(
            NotificationMessages::failure_line(&result),
            "卷 D: 正被其他程序占用，无法锁定。 占用进程：a.exe、b.exe"
        );

        let unknown = DiskOperationResult {
            success: false,
            message: None,
            occupying_processes: Vec::new(),
        };
        assert_eq!(NotificationMessages::failure_text(&unknown), "未知错误。");
        assert_eq!(NotificationMessages::failure_body(&unknown), "未知错误。");
        assert_eq!(NotificationMessages::failure_line(&unknown), "未知错误。");
    }

    #[test]
    fn operation_failed_without_message_falls_back_to_unknown_error() {
        let result = DiskOperationResult {
            success: false,
            message: None,
            occupying_processes: Vec::new(),
        };

        let message = NotificationMessages::operation_failed("ST1000DM010", &result);

        assert_eq!(message.body, "未知错误。");
        assert_eq!(message.severity, NotificationSeverity::Warning);
    }

    #[test]
    fn schedule_succeeded_reports_target_transition_as_info() {
        let sleep_msg = NotificationMessages::schedule_succeeded("ST1000DM010", ScheduleTargetState::Sleep);
        assert_eq!(sleep_msg.title, "定时任务完成");
        assert_eq!(sleep_msg.body, "ST1000DM010 已按计划转入休眠。");
        assert_eq!(sleep_msg.severity, NotificationSeverity::Info);

        let offline_msg =
            NotificationMessages::schedule_succeeded("ST1000DM010", ScheduleTargetState::Offline);
        assert_eq!(offline_msg.body, "ST1000DM010 已按计划转入离线。");
    }

    #[test]
    fn schedule_skipped_uses_disk_label_and_reason_in_exact_strings() {
        let message =
            NotificationMessages::schedule_skipped("ZAVR1ABC", "磁盘未接入或不可管理");

        assert_eq!(message.title, "定时任务已跳过 · ZAVR1ABC");
        assert_eq!(
            message.body,
            "ZAVR1ABC：磁盘未接入或不可管理，本次跳过，将于下次计划时间再执行。"
        );
        assert_eq!(message.severity, NotificationSeverity::Warning);
    }

    #[test]
    fn schedule_lock_failed_carries_failure_text_and_occupants() {
        let result = DiskOperationResult::failure_with_occupants(
            "卷 D: 正被其他程序占用，无法锁定。",
            vec!["SearchIndexer.exe".to_string()],
        );

        let message = NotificationMessages::schedule_lock_failed("ST1000DM010", &result);

        assert_eq!(message.title, "定时任务已跳过 · ST1000DM010");
        assert_eq!(
            message.body,
            "卷 D: 正被其他程序占用，无法锁定。\n占用进程：SearchIndexer.exe"
        );
        assert_eq!(message.severity, NotificationSeverity::Warning);
    }

    #[test]
    fn schedule_lock_failed_without_message_falls_back_to_unknown_error() {
        let result = DiskOperationResult {
            success: false,
            message: None,
            occupying_processes: Vec::new(),
        };

        let message = NotificationMessages::schedule_lock_failed("WDC WD20EZBX", &result);

        assert_eq!(message.body, "未知错误。");
    }
}
