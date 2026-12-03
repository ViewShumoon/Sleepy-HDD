use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

/// 任务计划程序中的开机自启任务名称（DESIGN.md §2.8 / GLOSSARY.md）。
pub const AUTOSTART_TASK_NAME: &str = "Sleepy HDD 开机自动启动";
const SCHTASKS_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// 可注入的外部命令执行边界，便于单测验证 `schtasks.exe` 参数与退出码处理。
pub trait CommandRunner: Send + Sync {
    fn run(&self, program: &str, args: &[String]) -> Result<CommandOutput, String>;
}

/// 真实 Windows `CommandRunner`：`CREATE_NO_WINDOW`、读空 stdout/stderr 防死锁、30 秒超时。
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsCommandRunner;

impl CommandRunner for WindowsCommandRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<CommandOutput, String> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("无法启动 {program}：{e}"))?;

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();

        let stdout_handle = std::thread::spawn(move || {
            let mut buf = String::new();
            if let Some(mut out) = stdout_pipe {
                let _ = out.read_to_string(&mut buf);
            }
            buf
        });
        let stderr_handle = std::thread::spawn(move || {
            let mut buf = String::new();
            if let Some(mut err) = stderr_pipe {
                let _ = err.read_to_string(&mut buf);
            }
            buf
        });

        let deadline = Instant::now() + SCHTASKS_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = stdout_handle.join();
                        let _ = stderr_handle.join();
                        return Err(format!("{program} 执行超时（>30s）。"));
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(format!("等待 {program} 退出失败：{e}"));
                }
            }
        };

        let stdout = stdout_handle.join().unwrap_or_default();
        let stderr = stderr_handle.join().unwrap_or_default();

        Ok(CommandOutput {
            exit_code: status.code().unwrap_or(-1),
            stdout,
            stderr,
        })
    }
}

/// 对 `/TR` 参数内嵌引号，防止可执行路径含空格时被计划程序截断。
pub fn quote_task_run_path(exe_path: &str) -> String {
    let trimmed = exe_path.trim();
    if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2 {
        trimmed.to_string()
    } else {
        format!("\"{trimmed}\"")
    }
}

pub fn build_create_args(task_name: &str, exe_path: &str) -> Vec<String> {
    vec![
        "/Create".to_string(),
        "/F".to_string(),
        "/TN".to_string(),
        task_name.to_string(),
        "/TR".to_string(),
        quote_task_run_path(exe_path),
        "/SC".to_string(),
        "ONLOGON".to_string(),
        "/RL".to_string(),
        "HIGHEST".to_string(),
    ]
}

pub fn build_query_args(task_name: &str) -> Vec<String> {
    vec![
        "/Query".to_string(),
        "/TN".to_string(),
        task_name.to_string(),
    ]
}

pub fn build_delete_args(task_name: &str) -> Vec<String> {
    vec![
        "/Delete".to_string(),
        "/TN".to_string(),
        task_name.to_string(),
        "/F".to_string(),
    ]
}

/// 任务计划程序开机自启注册器（迁移自 `TaskSchedulerAutoStartRegistrar.cs`）。
pub struct TaskSchedulerAutoStartRegistrar<R: CommandRunner = WindowsCommandRunner> {
    runner: R,
    task_name: String,
}

impl Default for TaskSchedulerAutoStartRegistrar<WindowsCommandRunner> {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskSchedulerAutoStartRegistrar<WindowsCommandRunner> {
    pub fn new() -> Self {
        Self::with_runner(WindowsCommandRunner, AUTOSTART_TASK_NAME)
    }
}

impl<R: CommandRunner> TaskSchedulerAutoStartRegistrar<R> {
    pub fn with_runner(runner: R, task_name: impl Into<String>) -> Self {
        Self {
            runner,
            task_name: task_name.into(),
        }
    }

    pub fn register(&self, exe_path: &str) -> Result<(), String> {
        let args = build_create_args(&self.task_name, exe_path);
        let output = self.runner.run("schtasks.exe", &args)?;
        if output.exit_code != 0 {
            return Err(format!(
                "注册开机自启任务失败（退出码 {}）：{}",
                output.exit_code,
                output.stderr.trim()
            ));
        }
        Ok(())
    }

    pub fn unregister(&self) -> Result<(), String> {
        if !self.is_registered() {
            return Ok(());
        }
        let args = build_delete_args(&self.task_name);
        let output = self.runner.run("schtasks.exe", &args)?;
        if output.exit_code != 0 {
            return Err(format!(
                "注销开机自启任务失败（退出码 {}）：{}",
                output.exit_code,
                output.stderr.trim()
            ));
        }
        Ok(())
    }

    pub fn is_registered(&self) -> bool {
        self.query_registered().unwrap_or(false)
    }

    /// 查询任务是否存在并透传执行错误（`AutoStartRegistrar::is_registered` 用）。
    fn query_registered(&self) -> Result<bool, String> {
        let args = build_query_args(&self.task_name);
        match self.runner.run("schtasks.exe", &args) {
            Ok(output) => Ok(output.exit_code == 0),
            Err(error) => Err(error),
        }
    }
}

/// `core::AutoStartRegistrar` 直接落在本类型上（评审 N6，模式与
/// `Win32DiskDeviceOps` 一致）：`register`/`unregister` 的固有方法已是
/// `Result<(), String>` 契约；`is_registered` 从"吞错的 bool"升级为透传
/// schtasks 执行错误（错误串含退出码/stderr/无法启动原因）。
/// 全部经 `Self::` 显式指向固有方法，避免与 trait 方法相互递归。
impl<R: CommandRunner> crate::core::autostart::AutoStartRegistrar
    for TaskSchedulerAutoStartRegistrar<R>
{
    fn register(&self, exe_path: &str) -> Result<(), String> {
        Self::register(self, exe_path)
    }

    fn unregister(&self) -> Result<(), String> {
        Self::unregister(self)
    }

    fn is_registered(&self) -> Result<bool, String> {
        Self::query_registered(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    struct FakeRunner {
        calls: Mutex<Vec<(String, Vec<String>)>>,
        responses: Mutex<VecDeque<Result<CommandOutput, String>>>,
    }

    impl FakeRunner {
        fn with_responses(responses: Vec<Result<CommandOutput, String>>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                responses: Mutex::new(responses.into()),
            }
        }

        fn calls(&self) -> Vec<(String, Vec<String>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, program: &str, args: &[String]) -> Result<CommandOutput, String> {
            self.calls
                .lock()
                .unwrap()
                .push((program.to_string(), args.to_vec()));
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected extra command invocation")
        }
    }

    fn ok_exit(code: i32, stderr: &str) -> Result<CommandOutput, String> {
        Ok(CommandOutput {
            exit_code: code,
            stdout: String::new(),
            stderr: stderr.to_string(),
        })
    }

    #[test]
    fn quote_task_run_path_wraps_path_with_spaces_without_double_quoting() {
        assert_eq!(
            quote_task_run_path(r"C:\Program Files\Sleepy HDD\SleepyHDD.exe"),
            r#""C:\Program Files\Sleepy HDD\SleepyHDD.exe""#
        );
        assert_eq!(
            quote_task_run_path(r#""C:\Program Files\Sleepy HDD\SleepyHDD.exe""#),
            r#""C:\Program Files\Sleepy HDD\SleepyHDD.exe""#
        );
    }

    #[test]
    fn build_create_args_includes_onlogon_highest_and_quoted_tr() {
        let args = build_create_args(
            AUTOSTART_TASK_NAME,
            r"C:\Tools\Sleepy HDD\SleepyHDD.exe",
        );
        assert_eq!(
            args,
            vec![
                "/Create",
                "/F",
                "/TN",
                "Sleepy HDD 开机自动启动",
                "/TR",
                r#""C:\Tools\Sleepy HDD\SleepyHDD.exe""#,
                "/SC",
                "ONLOGON",
                "/RL",
                "HIGHEST",
            ]
        );
    }

    #[test]
    fn register_succeeds_on_zero_exit_and_errors_on_nonzero_exit() {
        let runner = FakeRunner::with_responses(vec![ok_exit(0, ""), ok_exit(5, "拒绝访问")]);
        let registrar = TaskSchedulerAutoStartRegistrar::with_runner(runner, AUTOSTART_TASK_NAME);

        registrar
            .register(r"C:\Program Files\SleepyHDD.exe")
            .expect("register should succeed");
        let err = registrar
            .register(r"C:\Program Files\SleepyHDD.exe")
            .expect_err("register should fail on exit code 5");
        assert!(err.contains("5"));
        assert!(err.contains("拒绝访问"));

        let calls = registrar.runner.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "schtasks.exe");
    }

    #[test]
    fn unregister_skips_delete_when_not_registered_and_deletes_when_registered() {
        let runner = FakeRunner::with_responses(vec![
            ok_exit(1, "not found"),
            ok_exit(0, ""),
            ok_exit(0, ""),
        ]);
        let registrar = TaskSchedulerAutoStartRegistrar::with_runner(runner, AUTOSTART_TASK_NAME);

        assert!(!registrar.is_registered());
        // Not registered -> query only, no delete
        let runner2 = FakeRunner::with_responses(vec![ok_exit(1, "not found")]);
        let reg2 = TaskSchedulerAutoStartRegistrar::with_runner(runner2, AUTOSTART_TASK_NAME);
        reg2.unregister().expect("unregister when absent is a no-op");
        assert_eq!(reg2.runner.calls().len(), 1);
        assert_eq!(
            reg2.runner.calls()[0].1,
            vec!["/Query", "/TN", AUTOSTART_TASK_NAME]
        );

        // Registered -> query + delete
        registrar.unregister().expect("unregister when present");
        let calls = registrar.runner.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[2].1,
            vec!["/Delete", "/TN", AUTOSTART_TASK_NAME, "/F"]
        );
    }

    #[test]
    fn core_registrar_impl_forwards_inherents_and_surfaces_query_errors() {
        use crate::core::autostart::AutoStartRegistrar;

        // 成功路径：trait 对象调用完全等价于固有方法（register → query+delete）。
        let runner =
            FakeRunner::with_responses(vec![ok_exit(0, ""), ok_exit(0, ""), ok_exit(0, "")]);
        let registrar = TaskSchedulerAutoStartRegistrar::with_runner(runner, AUTOSTART_TASK_NAME);
        let via_trait: &dyn AutoStartRegistrar = &registrar;
        via_trait
            .register(r"C:\x.exe")
            .expect("trait::register forwards to inherent");
        via_trait
            .unregister()
            .expect("trait::unregister forwards to inherent");
        assert_eq!(registrar.runner.calls().len(), 3);

        // 查询执行失败：trait 视角必须返回 Err 并保留原因（固有 bool 视角维持吞错语义）。
        let runner2 = FakeRunner::with_responses(vec![
            Err("无法启动 schtasks.exe：拒绝访问。".to_string()),
            Err("无法启动 schtasks.exe：拒绝访问。".to_string()),
        ]);
        let registrar2 = TaskSchedulerAutoStartRegistrar::with_runner(runner2, AUTOSTART_TASK_NAME);
        let via_trait2: &dyn AutoStartRegistrar = &registrar2;
        let err = via_trait2
            .is_registered()
            .expect_err("runner error must surface through the trait");
        assert!(err.contains("拒绝访问"), "{err}");
        assert!(!registrar2.is_registered(), "固有 bool 语义不变");
    }

    #[test]
    fn windows_command_runner_executes_and_captures_output() {
        let runner = WindowsCommandRunner;
        let out = runner
            .run("cmd.exe", &["/C".to_string(), "echo hello".to_string()])
            .expect("cmd.exe should succeed");
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout.trim(), "hello");
    }
}
