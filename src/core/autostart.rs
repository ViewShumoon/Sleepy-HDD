//! 开机自启编排（DESIGN.md 2.8）：保持 `settings.json` 开关状态与任务计划程序
//! 实际注册状态一致；任务注册细节由 Win32 层实现 `AutoStartRegistrar`。

use crate::core::store::SettingsStore;

/// 开机自启注册缝隙：任务计划程序任务的注册/注销/查询，
/// Core 定义 trait、`win32` 层实现（登录触发 + 最高权限）、测试注入替身。
pub trait AutoStartRegistrar: Send + Sync {
    /// 注册或覆盖开机自启任务，动作为拉起指定完整路径的 exe；失败返回原因。
    fn register(&self, exe_path: &str) -> Result<(), String>;

    /// 注销开机自启任务；任务不存在视为已注销。
    fn unregister(&self) -> Result<(), String>;

    /// 开机自启任务当前是否已注册。
    fn is_registered(&self) -> Result<bool, String>;
}

impl<T: AutoStartRegistrar + ?Sized> AutoStartRegistrar for &T {
    fn register(&self, exe_path: &str) -> Result<(), String> {
        (**self).register(exe_path)
    }
    fn unregister(&self) -> Result<(), String> {
        (**self).unregister()
    }
    fn is_registered(&self) -> Result<bool, String> {
        (**self).is_registered()
    }
}

impl<T: AutoStartRegistrar + ?Sized> AutoStartRegistrar for std::sync::Arc<T> {
    fn register(&self, exe_path: &str) -> Result<(), String> {
        (**self).register(exe_path)
    }
    fn unregister(&self) -> Result<(), String> {
        (**self).unregister()
    }
    fn is_registered(&self) -> Result<bool, String> {
        (**self).is_registered()
    }
}

/// 开关 → 注册/注销 → 持久化的一致性编排；失败时绝不写入 `settings.json`。
pub struct AutoStartService<SS: SettingsStore, R: AutoStartRegistrar> {
    settings: SS,
    registrar: R,
    exe_path: String,
}

impl<SS: SettingsStore, R: AutoStartRegistrar> AutoStartService<SS, R> {
    pub fn new(settings: SS, registrar: R, exe_path: impl Into<String>) -> Self {
        Self {
            settings,
            registrar,
            exe_path: exe_path.into(),
        }
    }

    /// 持久化的开关状态（UI 显示的开关位置即此值）。
    pub fn is_enabled(&self) -> bool {
        self.settings.load().auto_start_enabled
    }

    /// 用户拨动开关：先注册/注销任务，成功后才读-改-写回 `settings.json`；
    /// 注册/注销失败返回 `false` 且不持久化（调用方据此回滚 UI）。
    pub fn set_enabled(&self, enabled: bool) -> bool {
        let result = if enabled {
            self.registrar.register(&self.exe_path)
        } else {
            self.registrar.unregister()
        };
        if result.is_err() {
            // 任务计划操作失败（权限、系统异常等）：不持久化，由调用方回滚开关。
            return false;
        }

        let mut settings = self.settings.load();
        settings.auto_start_enabled = enabled;
        self.settings.save(&settings).is_ok()
    }

    /// 启动校准（组合根调用一次，永不抛出）：
    /// 开关为开时无条件重注册——同时自愈"任务被删"与"exe 被移动"两种漂移，
    /// 重注册失败则把开关拨回关并持久化；开关为关时尽力清理残留任务。
    /// 返回校准后的最终开关状态。
    pub fn reconcile_on_startup(&self) -> bool {
        if self.is_enabled() {
            if self.registrar.register(&self.exe_path).is_ok() {
                return true;
            }
            // 无法保持注册：开关拨回关，避免 UI 与实际状态漂移。
            let mut settings = self.settings.load();
            settings.auto_start_enabled = false;
            let _ = self.settings.save(&settings);
            return false;
        }

        // 关闭态下的残留任务：清理，使实际状态与开关一致；失败不阻塞启动，留待下次校准。
        if matches!(self.registrar.is_registered(), Ok(true)) {
            let _ = self.registrar.unregister();
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::store::{AppSettings, DefaultAction, SettingsStore};
    use std::sync::Mutex;

    const EXE: &str = r"D:\Apps\Sleepy HDD\SleepyHDD.App.exe";

    #[test]
    fn is_enabled_reads_auto_start_switch_from_settings() {
        let settings = FakeSettings::new(AppSettings::default());
        let registrar = FakeRegistrar::default();
        let service = AutoStartService::new(&settings, &registrar, EXE);
        assert!(!service.is_enabled());
    }

    #[test]
    fn set_enabled_on_registers_current_exe_path_and_persists_preserving_other_fields() {
        let base = AppSettings {
            default_action: DefaultAction::Offline,
            ..AppSettings::default()
        };
        let settings = FakeSettings::new(base);
        let registrar = FakeRegistrar::default();
        let service = AutoStartService::new(&settings, &registrar, EXE);

        assert!(service.set_enabled(true));

        assert_eq!(registrar.calls(), vec![format!("register:{EXE}")]);
        let saved = settings.current();
        assert!(saved.auto_start_enabled);
        assert_eq!(saved.default_action, DefaultAction::Offline);
    }

    #[test]
    fn set_enabled_off_unregisters_and_persists() {
        let base = AppSettings {
            auto_start_enabled: true,
            ..AppSettings::default()
        };
        let settings = FakeSettings::new(base);
        let registrar = FakeRegistrar::default();
        let service = AutoStartService::new(&settings, &registrar, EXE);

        assert!(service.set_enabled(false));

        assert_eq!(registrar.calls(), vec!["unregister".to_string()]);
        assert!(!settings.current().auto_start_enabled);
    }

    #[test]
    fn set_enabled_register_failure_returns_false_and_never_writes_settings() {
        let settings = FakeSettings::new(AppSettings::default());
        let registrar = FakeRegistrar {
            fail_register: true,
            ..Default::default()
        };
        let service = AutoStartService::new(&settings, &registrar, EXE);

        assert!(!service.set_enabled(true));

        assert_eq!(settings.save_count(), 0);
        assert!(!settings.current().auto_start_enabled);
    }

    #[test]
    fn set_enabled_unregister_failure_returns_false_and_keeps_state_on() {
        let base = AppSettings {
            auto_start_enabled: true,
            ..AppSettings::default()
        };
        let settings = FakeSettings::new(base);
        let registrar = FakeRegistrar {
            fail_unregister: true,
            ..Default::default()
        };
        let service = AutoStartService::new(&settings, &registrar, EXE);

        assert!(!service.set_enabled(false));

        assert_eq!(settings.save_count(), 0);
        assert!(settings.current().auto_start_enabled);
    }

    #[test]
    fn reconcile_enabled_re_registers_current_exe_path_and_stays_on() {
        // 应用被移动后：以当前 exe 路径重注册即自愈。
        let base = AppSettings {
            auto_start_enabled: true,
            ..AppSettings::default()
        };
        let settings = FakeSettings::new(base);
        let registrar = FakeRegistrar::default();
        let service = AutoStartService::new(&settings, &registrar, EXE);

        assert!(service.reconcile_on_startup());

        assert_eq!(registrar.calls(), vec![format!("register:{EXE}")]);
        assert_eq!(
            *registrar.registered_exe.lock().unwrap(),
            Some(EXE.to_string())
        );
        assert!(settings.current().auto_start_enabled);
    }

    #[test]
    fn reconcile_enabled_register_failure_flips_switch_off_and_persists() {
        let base = AppSettings {
            auto_start_enabled: true,
            ..AppSettings::default()
        };
        let settings = FakeSettings::new(base);
        let registrar = FakeRegistrar {
            fail_register: true,
            ..Default::default()
        };
        let service = AutoStartService::new(&settings, &registrar, EXE);

        assert!(!service.reconcile_on_startup());

        assert!(!settings.current().auto_start_enabled);
    }

    #[test]
    fn reconcile_disabled_cleans_leftover_task() {
        // 上次注册成功后写回失败留下的残留任务：查询后注销。
        let settings = FakeSettings::new(AppSettings::default());
        let registrar = FakeRegistrar::default();
        registrar.register(EXE).expect("seed register");
        registrar.calls.lock().unwrap().clear();
        let service = AutoStartService::new(&settings, &registrar, EXE);

        assert!(!service.reconcile_on_startup());

        assert_eq!(
            registrar.calls(),
            vec!["is-registered".to_string(), "unregister".to_string()]
        );
    }

    #[test]
    fn reconcile_disabled_without_task_leaves_registrar_untouched_beyond_query() {
        let settings = FakeSettings::new(AppSettings::default());
        let registrar = FakeRegistrar::default();
        let service = AutoStartService::new(&settings, &registrar, EXE);

        assert!(!service.reconcile_on_startup());

        assert_eq!(registrar.calls(), vec!["is-registered".to_string()]);
    }

    #[test]
    fn reconcile_disabled_query_failure_swallowed_and_returns_false() {
        // 校准绝不阻塞启动：查询错误被吞，开关状态不变。
        let settings = FakeSettings::new(AppSettings::default());
        let registrar = FakeRegistrar {
            fail_query: true,
            ..Default::default()
        };
        let service = AutoStartService::new(&settings, &registrar, EXE);

        assert!(!service.reconcile_on_startup());

        assert_eq!(settings.save_count(), 0);
        assert!(!settings.current().auto_start_enabled);
    }

    #[derive(Default)]
    struct FakeRegistrar {
        calls: Mutex<Vec<String>>,
        registered_exe: Mutex<Option<String>>,
        fail_register: bool,
        fail_unregister: bool,
        fail_query: bool,
    }

    impl FakeRegistrar {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl AutoStartRegistrar for FakeRegistrar {
        fn register(&self, exe_path: &str) -> Result<(), String> {
            self.calls.lock().unwrap().push(format!("register:{exe_path}"));
            if self.fail_register {
                return Err("注册失败（模拟）".to_string());
            }
            *self.registered_exe.lock().unwrap() = Some(exe_path.to_string());
            Ok(())
        }

        fn unregister(&self) -> Result<(), String> {
            self.calls.lock().unwrap().push("unregister".to_string());
            if self.fail_unregister {
                return Err("注销失败（模拟）".to_string());
            }
            *self.registered_exe.lock().unwrap() = None;
            Ok(())
        }

        fn is_registered(&self) -> Result<bool, String> {
            self.calls.lock().unwrap().push("is-registered".to_string());
            if self.fail_query {
                return Err("查询失败（模拟）".to_string());
            }
            Ok(self.registered_exe.lock().unwrap().is_some())
        }
    }

    struct FakeSettings {
        current: Mutex<AppSettings>,
        save_count: Mutex<usize>,
    }

    impl FakeSettings {
        fn new(initial: AppSettings) -> Self {
            Self {
                current: Mutex::new(initial),
                save_count: Mutex::new(0),
            }
        }

        fn current(&self) -> AppSettings {
            self.current.lock().unwrap().clone()
        }

        fn save_count(&self) -> usize {
            *self.save_count.lock().unwrap()
        }
    }

    impl SettingsStore for FakeSettings {
        fn load(&self) -> AppSettings {
            self.current()
        }

        fn save(&self, settings: &AppSettings) -> std::io::Result<()> {
            *self.current.lock().unwrap() = settings.clone();
            *self.save_count.lock().unwrap() += 1;
            Ok(())
        }
    }
}
