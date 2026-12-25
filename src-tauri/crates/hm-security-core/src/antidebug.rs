//! 分层反调试、动态注入探测与 Inline Hook 前缀检查。
//! 运行时入口仅在 `!debug_assertions && feature = "commercial-gui"` 下实际触发反制污点，避免干扰开发与测试。

use crate::taint;

/// 纯函数：检测加载镜像名是否命中常见动态注入框架特征（匹配词使用编译期混淆）。
pub fn contains_suspicious_image_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let p1 = crate::hm_obf!("frida");
    let p2 = crate::hm_obf!("cycript");
    let p3 = crate::hm_obf!("substrate");
    let p4 = crate::hm_obf!("libhooker");
    let p5 = crate::hm_obf!("frida-gadget");
    let p6 = crate::hm_obf!("frida-agent");
    let p7 = crate::hm_obf!("vehdebug-x86_64.dll");
    [
        p1.as_str(),
        p2.as_str(),
        p3.as_str(),
        p4.as_str(),
        p5.as_str(),
        p6.as_str(),
        p7.as_str(),
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// 纯函数：检测目标函数首字节是否包含常见 Inline Hook / 软件断点特征（`0xE9` / `0xCC` / `0xFF 0x25`）。
pub fn has_inline_hook_prologue(bytes: &[u8]) -> bool {
    match bytes {
        [0xE9, ..] | [0xCC, ..] => true,
        [0xFF, 0x25, ..] => true,
        _ => false,
    }
}

/// 在商业 Release 构建的最早期执行防附加（macOS `PT_DENY_ATTACH` / Windows `ThreadHideFromDebugger`）。
pub fn apply_deny_attach_once() {
    #[cfg(all(not(debug_assertions), feature = "commercial-gui"))]
    {
        #[cfg(target_os = "macos")]
        macos::deny_attach();
        #[cfg(target_os = "windows")]
        windows::hide_current_thread();
    }
}

/// 在商业 Release 构建启动期执行反调试/反注入探针，命中仅静默置位污点。
pub fn run_startup_probes() {
    #[cfg(all(not(debug_assertions), feature = "commercial-gui"))]
    {
        run_periodic_probes();
    }
}

/// 定期巡检探针（仅商业 Release 生效）。
pub fn run_periodic_probes() -> u32 {
    #[cfg(all(not(debug_assertions), feature = "commercial-gui"))]
    {
        let mut bits = 0u32;
        #[cfg(target_os = "macos")]
        {
            if macos::probe_traced_sysctl() {
                bits |= taint::TAINT_DEBUGGER;
            }
            if macos::probe_injected_dylibs() {
                bits |= taint::TAINT_DYLIB_INJECTION;
            }
        }
        #[cfg(target_os = "windows")]
        {
            if windows::probe_debugger() {
                bits |= taint::TAINT_DEBUGGER;
            }
            if windows::probe_injected_dlls() {
                bits |= taint::TAINT_DYLIB_INJECTION;
            }
            if windows::probe_api_hooks() {
                bits |= taint::TAINT_INLINE_HOOK;
            }
        }
        if bits != 0 {
            taint::record_taint(bits);
        }
        bits
    }
    #[cfg(not(all(not(debug_assertions), feature = "commercial-gui")))]
    {
        let _ = taint::read_taint_bits();
        0
    }
}

#[cfg(target_os = "macos")]
pub mod macos {
    use std::ffi::{c_char, c_int, c_void, CStr, CString};
    use std::mem;
    use std::ptr;

    const PT_DENY_ATTACH: c_int = 31;

    extern "C" {
        fn _dyld_image_count() -> u32;
        fn _dyld_get_image_name(image_index: u32) -> *const c_char;
    }

    pub fn deny_attach() {
        let sym = crate::hm_obf!("ptrace");
        let Ok(c_sym) = CString::new(sym.as_str()) else {
            return;
        };
        let ptr_fn = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c_sym.as_ptr()) };
        if ptr_fn.is_null() {
            return;
        }
        type PtraceFn = unsafe extern "C" fn(c_int, libc::pid_t, *mut c_void, c_int) -> c_int;
        let func: PtraceFn = unsafe { mem::transmute(ptr_fn) };
        unsafe {
            let _ = func(PT_DENY_ATTACH, 0, ptr::null_mut(), 0);
        }
    }

    pub fn probe_traced_sysctl() -> bool {
        // macOS 64-bit `<sys/sysctl.h>` 实测布局：sizeof(kinfo_proc)=648，
        // offsetof(kp_proc.p_flag)=32（i32），P_TRACED=0x800。
        const P_TRACED: i32 = 0x0000_0800;
        const KINFO_PROC_SIZE: usize = 648;
        const P_FLAG_OFFSET: usize = 32;

        #[repr(C, align(8))]
        struct KinfoProcBuf([u8; KINFO_PROC_SIZE]);

        let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, unsafe {
            libc::getpid()
        }];
        let mut info = KinfoProcBuf([0u8; KINFO_PROC_SIZE]);
        let mut size = KINFO_PROC_SIZE;
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                info.0.as_mut_ptr().cast::<c_void>(),
                &mut size,
                ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || size < P_FLAG_OFFSET + 4 {
            return false;
        }
        let p_flag = i32::from_ne_bytes([
            info.0[P_FLAG_OFFSET],
            info.0[P_FLAG_OFFSET + 1],
            info.0[P_FLAG_OFFSET + 2],
            info.0[P_FLAG_OFFSET + 3],
        ]);
        (p_flag & P_TRACED) != 0
    }

    pub fn probe_injected_dylibs() -> bool {
        let count = unsafe { _dyld_image_count() };
        for i in 0..count {
            let name_ptr = unsafe { _dyld_get_image_name(i) };
            if name_ptr.is_null() {
                continue;
            }
            if let Ok(name) = unsafe { CStr::from_ptr(name_ptr) }.to_str() {
                if super::contains_suspicious_image_name(name) {
                    return true;
                }
            }
        }
        false
    }
}

#[cfg(target_os = "windows")]
pub mod windows {
    use std::ffi::{c_void, CString};
    use std::mem;
    use std::ptr;

    const PROCESS_DEBUG_PORT: u32 = 7;
    const PROCESS_DEBUG_OBJECT_HANDLE: u32 = 30;
    const PROCESS_DEBUG_FLAGS: u32 = 31;
    const THREAD_HIDE_FROM_DEBUGGER: u32 = 0x11;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleA(lp_module_name: *const u8) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *mut c_void;
        fn GetCurrentProcess() -> *mut c_void;
        fn GetCurrentThread() -> *mut c_void;
    }

    fn resolve_proc(module: &str, name: &str) -> *mut c_void {
        let Ok(c_mod) = CString::new(module) else {
            return ptr::null_mut();
        };
        let Ok(c_name) = CString::new(name) else {
            return ptr::null_mut();
        };
        let h_mod = unsafe { GetModuleHandleA(c_mod.as_ptr().cast()) };
        if h_mod.is_null() {
            return ptr::null_mut();
        }
        unsafe { GetProcAddress(h_mod, c_name.as_ptr().cast()) }
    }

    pub fn hide_current_thread() {
        let ntdll = crate::hm_obf!("ntdll.dll");
        let sym = crate::hm_obf!("NtSetInformationThread");
        let addr = resolve_proc(ntdll.as_str(), sym.as_str());
        if addr.is_null() {
            return;
        }
        type NtSetInfoThreadFn = unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> i32;
        let func: NtSetInfoThreadFn = unsafe { mem::transmute(addr) };
        unsafe {
            let _ = func(GetCurrentThread(), THREAD_HIDE_FROM_DEBUGGER, ptr::null_mut(), 0);
        }
    }

    pub fn probe_debugger() -> bool {
        let k32 = crate::hm_obf!("kernel32.dll");
        let is_dbg_sym = crate::hm_obf!("IsDebuggerPresent");
        let is_dbg_addr = resolve_proc(k32.as_str(), is_dbg_sym.as_str());
        if !is_dbg_addr.is_null() {
            type IsDbgFn = unsafe extern "system" fn() -> i32;
            let func: IsDbgFn = unsafe { mem::transmute(is_dbg_addr) };
            if unsafe { func() } != 0 {
                return true;
            }
        }

        let ntdll = crate::hm_obf!("ntdll.dll");
        let nqip_sym = crate::hm_obf!("NtQueryInformationProcess");
        let nqip_addr = resolve_proc(ntdll.as_str(), nqip_sym.as_str());
        if nqip_addr.is_null() {
            return false;
        }
        type NtQueryInfoProcFn =
            unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32, *mut u32) -> i32;
        let nqip: NtQueryInfoProcFn = unsafe { mem::transmute(nqip_addr) };
        let proc_h = unsafe { GetCurrentProcess() };

        let mut debug_port: usize = 0;
        let st1 = unsafe {
            nqip(
                proc_h,
                PROCESS_DEBUG_PORT,
                (&mut debug_port as *mut usize).cast(),
                mem::size_of::<usize>() as u32,
                ptr::null_mut(),
            )
        };
        if st1 == 0 && debug_port != 0 {
            return true;
        }

        let mut debug_obj: *mut c_void = ptr::null_mut();
        let st2 = unsafe {
            nqip(
                proc_h,
                PROCESS_DEBUG_OBJECT_HANDLE,
                (&mut debug_obj as *mut *mut c_void).cast(),
                mem::size_of::<*mut c_void>() as u32,
                ptr::null_mut(),
            )
        };
        if st2 == 0 && !debug_obj.is_null() {
            return true;
        }

        let mut debug_flags: u32 = 1;
        let st3 = unsafe {
            nqip(
                proc_h,
                PROCESS_DEBUG_FLAGS,
                (&mut debug_flags as *mut u32).cast(),
                mem::size_of::<u32>() as u32,
                ptr::null_mut(),
            )
        };
        st3 == 0 && debug_flags == 0
    }

    pub fn probe_injected_dlls() -> bool {
        let m1 = crate::hm_obf!("frida-agent.dll");
        let m2 = crate::hm_obf!("frida-gadget.dll");
        let m3 = crate::hm_obf!("vehdebug-x86_64.dll");
        for mod_name in [m1.as_str(), m2.as_str(), m3.as_str()] {
            if let Ok(c_mod) = CString::new(mod_name) {
                if !unsafe { GetModuleHandleA(c_mod.as_ptr().cast()) }.is_null() {
                    return true;
                }
            }
        }
        false
    }

    pub fn probe_api_hooks() -> bool {
        let k32 = crate::hm_obf!("kernel32.dll");
        let is_dbg_sym = crate::hm_obf!("IsDebuggerPresent");
        let addr = resolve_proc(k32.as_str(), is_dbg_sym.as_str());
        if addr.is_null() {
            return false;
        }
        let prologue = unsafe { std::slice::from_raw_parts(addr.cast::<u8>(), 4) };
        super::has_inline_hook_prologue(prologue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suspicious_image_and_inline_hook_detection_work() {
        assert!(contains_suspicious_image_name("/tmp/Frida-Gadget.dylib"));
        assert!(contains_suspicious_image_name("C:\\temp\\frida-agent.dll"));
        assert!(contains_suspicious_image_name("/Library/libhooker.dylib"));
        assert!(!contains_suspicious_image_name("/usr/lib/libSystem.B.dylib"));

        assert!(has_inline_hook_prologue(&[0xE9, 0x01, 0x02, 0x03]));
        assert!(has_inline_hook_prologue(&[0xCC, 0x90, 0x90]));
        assert!(has_inline_hook_prologue(&[0xFF, 0x25, 0x00, 0x00]));
        assert!(!has_inline_hook_prologue(&[0x48, 0x89, 0x5C, 0x24]));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_sysctl_and_dyld_probes_run_cleanly() {
        assert!(!macos::probe_traced_sysctl());
        assert!(!macos::probe_injected_dylibs());
    }
}
