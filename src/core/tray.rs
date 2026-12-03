use crate::core::state_machine::{DiskActionMapping, DiskState};
use crate::core::store::DefaultAction;

/// 托盘图标变体（DESIGN.md 4.3）：常态或"睡眠"变体，由 App 层映射到内嵌图标资源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayIconVariant {
    /// 没有可操作的磁盘处于休眠/离线。
    Normal,
    /// 任一磁盘处于休眠/离线，显示"睡眠"变体。
    Sleeping,
}

/// 托盘菜单/图标决策所需的磁盘快照（App 层由磁盘卡片映射而来，Core 不依赖 UI 类型）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayDiskEntry {
    /// 物理盘编号，菜单项回传用于定位对应磁盘。
    pub disk_number: u32,
    /// 磁盘型号，作为菜单项文本。
    pub model: String,
    /// 受限展示态：菜单项置灰、无限动作。
    pub is_restricted: bool,
    /// 软件视角状态（在线/休眠/离线）。
    pub state: DiskState,
}

/// 托盘菜单项的纯数据模型（文本 + 可用性 + 关联盘号），App 层据此渲染实际菜单控件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayMenuItemModel {
    /// 菜单项文案（如 `"HDD1：休眠"`、`"HDD2：唤醒"`、`"HDD3（受限）"`）。
    pub text: String,
    /// 受限项为 `false`（禁用，DESIGN.md 4.1 同一规则）。
    pub is_enabled: bool,
    /// 关联的物理盘编号；非磁盘项为 `None`。
    pub disk_number: Option<u32>,
}

/// 托盘菜单与图标的纯决策逻辑（DESIGN.md 4.3）：
/// 每盘快捷切换项（在线↔默认动作，休眠/离线→唤醒，受限禁用）、
/// 全局按钮文案随默认动作、任一磁盘休眠/离线即"睡眠"图标变体。
pub struct TrayMenuBuilder;

/// 托盘固定文案（DESIGN.md 4.3 / §3.3 菜单结构）。
const OPEN_MAIN_WINDOW_LABEL: &str = "打开主窗口";
const WAKE_ALL_LABEL: &str = "全部唤醒";
const EXIT_LABEL: &str = "退出";
const NO_DISKS_PLACEHOLDER_LABEL: &str = "无受管磁盘";

impl TrayMenuBuilder {
    /// 全局休眠按钮文案：跟随默认动作（与主窗口顶栏同一措辞）。
    pub const fn sleep_all_label(default_action: DefaultAction) -> &'static str {
        DiskActionMapping::all_action_label(default_action)
    }

    /// 完整托盘菜单（自上而下）：打开主窗口；每盘快捷切换项（无盘时为禁用占位）；
    /// 全部休眠/全部离线、全部唤醒；退出。分隔线为结构元素，由 App 层在节间渲染。
    pub fn build_menu(disks: &[TrayDiskEntry], default_action: DefaultAction) -> Vec<TrayMenuItemModel> {
        let mut menu = vec![TrayMenuItemModel {
            text: OPEN_MAIN_WINDOW_LABEL.to_string(),
            is_enabled: true,
            disk_number: None,
        }];
        if disks.is_empty() {
            menu.push(TrayMenuItemModel {
                text: NO_DISKS_PLACEHOLDER_LABEL.to_string(),
                is_enabled: false,
                disk_number: None,
            });
        } else {
            menu.extend(Self::build_disk_items(disks, default_action));
        }
        menu.push(TrayMenuItemModel {
            text: Self::sleep_all_label(default_action).to_string(),
            is_enabled: true,
            disk_number: None,
        });
        menu.push(TrayMenuItemModel {
            text: WAKE_ALL_LABEL.to_string(),
            is_enabled: true,
            disk_number: None,
        });
        menu.push(TrayMenuItemModel {
            text: EXIT_LABEL.to_string(),
            is_enabled: true,
            disk_number: None,
        });
        menu
    }

    /// 按磁盘快照顺序生成每盘快捷切换菜单项。
    pub fn build_disk_items(
        disks: &[TrayDiskEntry],
        default_action: DefaultAction,
    ) -> Vec<TrayMenuItemModel> {
        disks
            .iter()
            .map(|disk| {
                let (text, is_enabled) = if disk.is_restricted {
                    (format!("{}（受限）", disk.model), false)
                } else {
                    (
                        format!("{}：{}", disk.model, disk.state.toggle_label(default_action)),
                        true,
                    )
                };
                TrayMenuItemModel {
                    text,
                    is_enabled,
                    disk_number: Some(disk.disk_number),
                }
            })
            .collect()
    }

    /// 托盘图标变体选择：任一磁盘休眠/离线即"睡眠"变体；全部在线（含受限）或无盘为常态。
    pub fn select_icon_variant(disks: &[TrayDiskEntry]) -> TrayIconVariant {
        if disks.iter().any(|disk| disk.state != DiskState::Online) {
            TrayIconVariant::Sleeping
        } else {
            TrayIconVariant::Normal
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_disk_items_online_disk_uses_default_action_label() {
        let items = TrayMenuBuilder::build_disk_items(
            &[entry(1, "HDD1", DiskState::Online, false)],
            DefaultAction::Sleep,
        );

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "HDD1：休眠");
        assert!(items[0].is_enabled);
        assert_eq!(items[0].disk_number, Some(1));
    }

    #[test]
    fn build_disk_items_restricted_disk_disabled_and_marked() {
        let items = TrayMenuBuilder::build_disk_items(
            &[entry(3, "HDD3", DiskState::Online, true)],
            DefaultAction::Sleep,
        );

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "HDD3（受限）");
        assert!(!items[0].is_enabled);
        assert_eq!(items[0].disk_number, Some(3));
    }

    #[test]
    fn build_disk_items_follow_state_machine_toggle_labels_and_preserve_order() {
        let items = TrayMenuBuilder::build_disk_items(
            &[
                entry(1, "HDD1", DiskState::Online, false),
                entry(2, "HDD2", DiskState::Sleeping, false),
                entry(3, "HDD3", DiskState::Offline, false),
            ],
            DefaultAction::Offline,
        );

        let texts: Vec<&str> = items.iter().map(|item| item.text.as_str()).collect();
        assert_eq!(texts, ["HDD1：离线", "HDD2：唤醒", "HDD3：唤醒"]);
        let numbers: Vec<Option<u32>> = items.iter().map(|item| item.disk_number).collect();
        assert_eq!(numbers, [Some(1), Some(2), Some(3)]);
        assert!(items.iter().all(|item| item.is_enabled));
    }

    #[test]
    fn select_icon_variant_any_disk_slept_sleeping_otherwise_normal() {
        assert_eq!(
            TrayMenuBuilder::select_icon_variant(&[
                entry(1, "HDD1", DiskState::Online, false),
                entry(2, "HDD2", DiskState::Sleeping, false),
            ]),
            TrayIconVariant::Sleeping
        );
        assert_eq!(
            TrayMenuBuilder::select_icon_variant(&[entry(1, "HDD1", DiskState::Offline, false)]),
            TrayIconVariant::Sleeping
        );
        assert_eq!(
            TrayMenuBuilder::select_icon_variant(&[
                entry(1, "HDD1", DiskState::Online, false),
                entry(2, "HDD2", DiskState::Online, true),
            ]),
            TrayIconVariant::Normal
        );
        assert_eq!(
            TrayMenuBuilder::select_icon_variant(&[]),
            TrayIconVariant::Normal
        );
    }

    #[test]
    fn sleep_all_label_follows_default_action() {
        assert_eq!(TrayMenuBuilder::sleep_all_label(DefaultAction::Sleep), "全部休眠");
        assert_eq!(
            TrayMenuBuilder::sleep_all_label(DefaultAction::Offline),
            "全部离线"
        );
    }

    #[test]
    fn build_menu_orders_sections_and_marks_disk_items() {
        let menu = TrayMenuBuilder::build_menu(
            &[
                entry(1, "HDD1", DiskState::Online, false),
                entry(2, "HDD2", DiskState::Online, true),
            ],
            DefaultAction::Offline,
        );

        let texts: Vec<&str> = menu.iter().map(|item| item.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "打开主窗口",
                "HDD1：离线",
                "HDD2（受限）",
                "全部离线",
                "全部唤醒",
                "退出",
            ]
        );
        assert_eq!(menu[0].disk_number, None);
        assert_eq!(menu[2].disk_number, Some(2));
        assert!(!menu[2].is_enabled);
        assert!(menu[1].is_enabled && menu[3].is_enabled && menu[4].is_enabled && menu[5].is_enabled);
    }

    #[test]
    fn build_menu_without_disks_shows_disabled_placeholder() {
        let menu = TrayMenuBuilder::build_menu(&[], DefaultAction::Sleep);

        let texts: Vec<&str> = menu.iter().map(|item| item.text.as_str()).collect();
        assert_eq!(
            texts,
            ["打开主窗口", "无受管磁盘", "全部休眠", "全部唤醒", "退出"]
        );
        let placeholder = &menu[1];
        assert!(!placeholder.is_enabled);
        assert_eq!(placeholder.disk_number, None);
    }

    fn entry(disk_number: u32, model: &str, state: DiskState, is_restricted: bool) -> TrayDiskEntry {
        TrayDiskEntry {
            disk_number,
            model: model.to_string(),
            is_restricted,
            state,
        }
    }
}
