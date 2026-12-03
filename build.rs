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

        let level = if is_release || std::env::var_os("CARGO_FEATURE_ADMIN_MANIFEST").is_some() {
            ExecutionLevel::RequireAdministrator
        } else {
            ExecutionLevel::AsInvoker
        };

        let manifest = new_manifest("SleepyHdd").requested_execution_level(level);
        embed_manifest(manifest).expect("unable to embed Windows application manifest");
    }
}
