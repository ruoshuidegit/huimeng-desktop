//! 进程启动硬化、WebView/DLL 环境清洗、运行时代码签名校验与周期反调试巡检。

use hm_security_core::{antidebug, signature, taint};

#[cfg(target_os = "windows")]
const DANGEROUS_ENV_VARS: &[&str] = &[
    "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
    "WEBVIEW2_BROWSER_EXECUTABLE_FOLDER",
    "WEBVIEW2_USER_DATA_FOLDER",
    "WEBVIEW2_RELEASE_CHANNEL_PREFERENCE",
];

#[cfg(target_os = "macos")]
const DANGEROUS_ENV_VARS: &[&str] = &[
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "DYLD_FRAMEWORK_PATH",
];

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const DANGEROUS_ENV_VARS: &[&str] = &["LD_PRELOAD", "LD_LIBRARY_PATH"];

pub const fn is_commercial_gui() -> bool {
    cfg!(feature = "commercial-gui")
}

pub const fn strict_signature_check_enabled() -> bool {
    cfg!(feature = "strict-signature-check")
}

pub fn scrub_env_vars(keys: &[&str]) -> usize {
    let mut removed = 0;
    for key in keys {
        if std::env::var_os(key).is_some() {
            std::env::remove_var(key);
            removed += 1;
        }
    }
    removed
}

#[cfg(target_os = "windows")]
fn harden_dll_search_order() {
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
    #[link(name = "kernel32")]
    extern "system" {
        fn SetDefaultDllDirectories(directory_flags: u32) -> i32;
    }
    // 仅在进程最早期执行，避免从当前工作目录侧加载伪造 DLL。
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
}

/// 必须在 `main()` 启动任何工作线程或 Tauri/WebView2 运行时之前调用。
pub fn harden_process_startup() {
    let removed = scrub_env_vars(DANGEROUS_ENV_VARS);
    if removed > 0 {
        taint::record_taint(taint::TAINT_ENV_INJECTION);
    }
    #[cfg(target_os = "windows")]
    harden_dll_search_order();
    #[cfg(all(not(debug_assertions), feature = "commercial-gui"))]
    {
        antidebug::apply_deny_attach_once();
        antidebug::run_startup_probes();
    }
}

/// 运行时代码签名自校验入口。
/// 正式商业发布包开启 `strict-signature-check` 时调用 macOS `SecCodeCheckValidity` /
/// Windows `WinVerifyTrust`；失败不弹窗不秒退，仅静默置位污点交由状态机延迟反制与遥测。
pub fn verify_runtime_signature_startup() -> Result<(), String> {
    #[cfg(feature = "strict-signature-check")]
    {
        if signature::verify_self_signature().is_err() {
            taint::record_taint(taint::TAINT_SIGNATURE_INVALID);
        }
        Ok(())
    }
    #[cfg(not(feature = "strict-signature-check"))]
    {
        let _ = signature::embedded_apple_team_id();
        Ok(())
    }
}

/// 周期安全巡检：探测调试器/注入/Hook 并返回待上报的去重事件枚举码。
pub fn run_periodic_security_tick() -> Vec<&'static str> {
    let _ = antidebug::run_periodic_probes();
    taint::drain_pending_telemetry_events()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_env_vars_removes_targeted_entries_only() {
        let k1 = "HM_TEST_SCRUB_DEBUG_ARGS";
        let k2 = "HM_TEST_KEEP_SAFE_VAR";
        std::env::set_var(k1, "--remote-debugging-port=9222");
        std::env::set_var(k2, "ok");

        let removed = scrub_env_vars(&[k1, "HM_TEST_NON_EXISTENT_VAR"]);
        assert_eq!(removed, 1);
        assert!(std::env::var_os(k1).is_none());
        assert_eq!(std::env::var(k2).as_deref(), Ok("ok"));

        std::env::remove_var(k2);
    }

    #[test]
    fn signature_startup_check_succeeds_without_panic() {
        assert!(verify_runtime_signature_startup().is_ok());
    }
}
