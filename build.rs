fn main() {
    println!("cargo:rerun-if-env-changed=PROFILE");
    let profile = std::env::var("PROFILE").unwrap_or_default();
    let is_release = profile == "release";

    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .with_debug_info(!is_release);
    slint_build::compile_with_config("ui/app.slint", config).expect("Slint compilation failed");

    #[cfg(target_os = "windows")]
    {
        use embed_manifest::manifest::ExecutionLevel;
        use embed_manifest::{embed_manifest, new_manifest};

        // ADR-0003：所有构建（含 Debug）都以管理员运行，直接双击即弹 UAC。
        // 清单经 `rustc-link-arg-bins` 只作用于 bin 目标；bin 的单元测试壳也会继承，
        // 故 Cargo.toml 中对该 bin 设了 `test = false`（详见其注释）。
        let manifest = new_manifest("SleepyHdd")
            .requested_execution_level(ExecutionLevel::RequireAdministrator);
        embed_manifest(manifest).expect("unable to embed Windows application manifest");

        // 文件图标由 app.rc 独立嵌入，与上面的清单互不干扰；
        // required 语义：找不到 rc.exe 或编译失败时直接让构建失败，避免悄悄产出无图标 exe。
        println!("cargo:rerun-if-changed=app.rc");
        println!("cargo:rerun-if-changed=assets/app.ico");
        embed_resource::compile("app.rc", embed_resource::NONE)
            .manifest_required()
            .expect("unable to embed Windows icon resource");
    }
}
