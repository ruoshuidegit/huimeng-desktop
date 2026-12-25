//! 双端真实运行时代码签名自校验（macOS `SecCodeCheckValidity` / Windows `WinVerifyTrust`）。

mod anchor {
    include!(concat!(env!("OUT_DIR"), "/signing_anchor.rs"));
}

fn unmask_opt(a: &[u8], b: &[u8]) -> Option<String> {
    if a.is_empty() || a.len() != b.len() {
        return None;
    }
    let bytes: Vec<u8> = a.iter().zip(b.iter()).map(|(x, y)| x ^ y).collect();
    String::from_utf8(bytes).ok().filter(|s| !s.is_empty())
}

pub fn embedded_apple_team_id() -> Option<String> {
    unmask_opt(anchor::APPLE_TEAM_MASK_A, anchor::APPLE_TEAM_MASK_B)
}

pub fn embedded_windows_publisher_sha256() -> Option<String> {
    unmask_opt(anchor::WIN_PUB_MASK_A, anchor::WIN_PUB_MASK_B)
}

/// 使用构建期嵌入的 XOR 混淆锚点校验当前进程签名。
pub fn verify_self_signature() -> Result<(), String> {
    let team = embedded_apple_team_id();
    let win_pub = embedded_windows_publisher_sha256();
    verify_self_signature_with_anchor(team.as_deref(), win_pub.as_deref())
}

/// 可测试入口：支持显式传入 macOS TeamID 或 Windows 发布者证书 SHA-256 指纹。
pub fn verify_self_signature_with_anchor(
    apple_team_id: Option<&str>,
    windows_publisher_sha256: Option<&str>,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let _ = windows_publisher_sha256;
        macos::verify_self(apple_team_id)
    }
    #[cfg(target_os = "windows")]
    {
        let _ = apple_team_id;
        windows::verify_self(windows_publisher_sha256)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (apple_team_id, windows_publisher_sha256);
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::c_void;
    use std::ptr;

    type OSStatus = i32;
    type CFTypeRef = *const c_void;
    type CFStringRef = *const c_void;
    type SecCodeRef = *const c_void;
    type SecRequirementRef = *const c_void;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_SEC_CS_DEFAULT_FLAGS: u32 = 0;

    extern "C" {
        fn CFStringCreateWithBytes(
            alloc: CFTypeRef,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> CFStringRef;
        fn CFRelease(cf: CFTypeRef);
        fn SecCodeCopySelf(flags: u32, self_code: *mut SecCodeRef) -> OSStatus;
        fn SecRequirementCreateWithString(
            text: CFStringRef,
            flags: u32,
            requirement: *mut SecRequirementRef,
        ) -> OSStatus;
        fn SecCodeCheckValidity(
            code: SecCodeRef,
            flags: u32,
            requirement: SecRequirementRef,
        ) -> OSStatus;
    }

    struct CfGuard(CFTypeRef);

    impl Drop for CfGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0) };
            }
        }
    }

    pub(super) fn verify_self(team_id: Option<&str>) -> Result<(), String> {
        let mut code: SecCodeRef = ptr::null();
        let st = unsafe { SecCodeCopySelf(K_SEC_CS_DEFAULT_FLAGS, &mut code) };
        if st != 0 || code.is_null() {
            return Err(format!("SecCodeCopySelf failed: {st}"));
        }
        let code_guard = CfGuard(code);

        let _req_guard: Option<CfGuard>;
        let req_ptr: SecRequirementRef = if let Some(tid) = team_id.map(str::trim).filter(|s| !s.is_empty()) {
            let prefix = crate::hm_obf!("anchor apple generic and certificate leaf[subject.OU] = \"");
            let req_text = format!("{}{}\"", prefix.as_str(), tid);
            let cf_str = unsafe {
                CFStringCreateWithBytes(
                    ptr::null(),
                    req_text.as_ptr(),
                    req_text.len() as isize,
                    K_CF_STRING_ENCODING_UTF8,
                    0,
                )
            };
            if cf_str.is_null() {
                return Err("CFStringCreateWithBytes failed".into());
            }
            let str_guard = CfGuard(cf_str);
            let mut req: SecRequirementRef = ptr::null();
            let rst = unsafe { SecRequirementCreateWithString(str_guard.0, K_SEC_CS_DEFAULT_FLAGS, &mut req) };
            if rst != 0 || req.is_null() {
                return Err(format!("SecRequirementCreateWithString failed: {rst}"));
            }
            _req_guard = Some(CfGuard(req));
            req
        } else {
            _req_guard = None;
            ptr::null()
        };

        let vst = unsafe { SecCodeCheckValidity(code_guard.0, K_SEC_CS_DEFAULT_FLAGS, req_ptr) };
        if vst != 0 {
            return Err(format!("SecCodeCheckValidity failed: {vst}"));
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use std::ffi::c_void;
    use std::ptr;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    #[repr(C)]
    struct WintrustFileInfo {
        cb_struct: u32,
        pcwsz_file_path: *const u16,
        h_file: *mut c_void,
        pg_known_subject: *mut Guid,
    }

    #[repr(C)]
    struct WintrustData {
        cb_struct: u32,
        p_policy_callback_data: *mut c_void,
        p_sip_client_data: *mut c_void,
        dw_ui_choice: u32,
        fdw_revocation_checks: u32,
        dw_union_choice: u32,
        p_file: *mut WintrustFileInfo,
        dw_state_action: u32,
        h_wvt_state_data: *mut c_void,
        pwsz_url_reference: *mut u16,
        dw_prov_flags: u32,
        dw_ui_context: u32,
        p_signature_settings: *mut c_void,
    }

    const WTD_UI_NONE: u32 = 2;
    const WTD_REVOKE_NONE: u32 = 0;
    const WTD_CHOICE_FILE: u32 = 1;
    const WTD_STATEACTION_VERIFY: u32 = 1;
    const WTD_STATEACTION_CLOSE: u32 = 2;
    const WTD_SAFER_FLAG: u32 = 0x0000_0100;

    const CERT_QUERY_OBJECT_FILE: u32 = 1;
    const CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED: u32 = 1 << 10;
    const CERT_QUERY_FORMAT_FLAG_BINARY: u32 = 1 << 1;
    const CERT_SHA256_HASH_PROP_ID: u32 = 107;

    const WINTRUST_ACTION_GENERIC_VERIFY_V2: Guid = Guid {
        data1: 0x00aa_c56b,
        data2: 0xcd44,
        data3: 0x11d0,
        data4: [0x8c, 0xc2, 0x00, 0xc0, 0x4f, 0xc2, 0x95, 0xee],
    };

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleFileNameW(h_module: *mut c_void, lp_filename: *mut u16, n_size: u32) -> u32;
    }

    #[link(name = "wintrust")]
    extern "system" {
        fn WinVerifyTrust(hwnd: *mut c_void, pg_action_id: *const Guid, p_wvt_data: *mut WintrustData) -> i32;
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptQueryObject(
            dw_object_type: u32,
            pv_object: *const c_void,
            dw_expected_content_type_flags: u32,
            dw_expected_format_type_flags: u32,
            dw_flags: u32,
            pdw_msg_and_cert_encoding_type: *mut u32,
            pdw_content_type: *mut u32,
            pdw_format_type: *mut u32,
            ph_cert_store: *mut *mut c_void,
            ph_msg: *mut *mut c_void,
            ppv_context: *mut *const c_void,
        ) -> i32;
        fn CertEnumCertificatesInStore(h_cert_store: *mut c_void, p_prev_cert_context: *const c_void) -> *const c_void;
        fn CertGetCertificateContextProperty(
            p_cert_context: *const c_void,
            dw_prop_id: u32,
            pv_data: *mut c_void,
            pcb_data: *mut u32,
        ) -> i32;
        fn CertCloseStore(h_cert_store: *mut c_void, dw_flags: u32) -> i32;
        fn CryptMsgClose(h_crypt_msg: *mut c_void) -> i32;
    }

    fn current_exe_utf16() -> Result<Vec<u16>, String> {
        let mut buf = vec![0u16; 32_768];
        let len = unsafe { GetModuleFileNameW(ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) };
        if len == 0 {
            return Err("GetModuleFileNameW failed".into());
        }
        buf.truncate(len as usize);
        buf.push(0);
        Ok(buf)
    }

    fn ct_eq(a: &[u8], b: &[u8]) -> bool {
        if a.len() != b.len() {
            return false;
        }
        let mut diff = 0u8;
        for (x, y) in a.iter().zip(b.iter()) {
            diff |= x ^ y;
        }
        diff == 0
    }

    fn check_publisher_sha256(path_w: &[u16], expected_hex: &str) -> Result<(), String> {
        let expected = hex::decode(expected_hex.trim()).map_err(|_| "Invalid publisher fingerprint".to_string())?;
        if expected.len() != 32 {
            return Err("Invalid publisher fingerprint length".into());
        }
        let mut store: *mut c_void = ptr::null_mut();
        let mut msg: *mut c_void = ptr::null_mut();
        let ok = unsafe {
            CryptQueryObject(
                CERT_QUERY_OBJECT_FILE,
                path_w.as_ptr().cast(),
                CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED,
                CERT_QUERY_FORMAT_FLAG_BINARY,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut store,
                &mut msg,
                ptr::null_mut(),
            )
        };
        if ok == 0 || store.is_null() {
            if !msg.is_null() {
                unsafe { CryptMsgClose(msg) };
            }
            return Err("CryptQueryObject failed".into());
        }
        let mut matched = false;
        let mut ctx: *const c_void = ptr::null();
        loop {
            ctx = unsafe { CertEnumCertificatesInStore(store, ctx) };
            if ctx.is_null() {
                break;
            }
            let mut hash = [0u8; 32];
            let mut hash_len = hash.len() as u32;
            let got = unsafe {
                CertGetCertificateContextProperty(
                    ctx,
                    CERT_SHA256_HASH_PROP_ID,
                    hash.as_mut_ptr().cast(),
                    &mut hash_len,
                )
            };
            if got != 0 && hash_len == 32 && ct_eq(&hash, &expected) {
                matched = true;
            }
        }
        unsafe {
            CertCloseStore(store, 0);
            if !msg.is_null() {
                CryptMsgClose(msg);
            }
        }
        if matched {
            Ok(())
        } else {
            Err("Publisher certificate fingerprint mismatch".into())
        }
    }

    pub(super) fn verify_self(publisher_sha256: Option<&str>) -> Result<(), String> {
        let path_w = current_exe_utf16()?;
        let mut file_info = WintrustFileInfo {
            cb_struct: std::mem::size_of::<WintrustFileInfo>() as u32,
            pcwsz_file_path: path_w.as_ptr(),
            h_file: ptr::null_mut(),
            pg_known_subject: ptr::null_mut(),
        };
        let mut data = WintrustData {
            cb_struct: std::mem::size_of::<WintrustData>() as u32,
            p_policy_callback_data: ptr::null_mut(),
            p_sip_client_data: ptr::null_mut(),
            dw_ui_choice: WTD_UI_NONE,
            fdw_revocation_checks: WTD_REVOKE_NONE,
            dw_union_choice: WTD_CHOICE_FILE,
            p_file: &mut file_info,
            dw_state_action: WTD_STATEACTION_VERIFY,
            h_wvt_state_data: ptr::null_mut(),
            pwsz_url_reference: ptr::null_mut(),
            dw_prov_flags: WTD_SAFER_FLAG,
            dw_ui_context: 0,
            p_signature_settings: ptr::null_mut(),
        };
        let status = unsafe {
            WinVerifyTrust(ptr::null_mut(), &WINTRUST_ACTION_GENERIC_VERIFY_V2, &mut data)
        };
        data.dw_state_action = WTD_STATEACTION_CLOSE;
        unsafe {
            let _ = WinVerifyTrust(ptr::null_mut(), &WINTRUST_ACTION_GENERIC_VERIFY_V2, &mut data);
        }
        if status != 0 {
            return Err(format!("WinVerifyTrust failed: 0x{status:08x}"));
        }
        if let Some(fp) = publisher_sha256.map(str::trim).filter(|s| !s.is_empty()) {
            check_publisher_sha256(&path_w, fp)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchor_mismatch_is_rejected_on_macos() {
        #[cfg(target_os = "macos")]
        {
            // 测试二进制可能为链接器 ad-hoc 签名或合法签名；无论哪种，错误 TeamID 必须被拒绝。
            assert!(verify_self_signature_with_anchor(Some("ZZZZZZZZZZ"), None).is_err());
            // 若当前测试二进制自身签名有效，则无锚点自检应当通过。
            let raw_ok = verify_self_signature_with_anchor(None, None);
            if let Err(err) = raw_ok {
                assert!(err.starts_with("SecCodeCheckValidity failed:"));
            }
        }
    }
}
