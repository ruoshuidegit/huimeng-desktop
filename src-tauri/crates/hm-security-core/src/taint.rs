//! 冗余双槽污点状态机、延迟静默降级判定、去重遥测出队与非 PII 导出追踪码。

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

pub const TAINT_DEBUGGER: u32 = 1 << 0;
pub const TAINT_DYLIB_INJECTION: u32 = 1 << 1;
pub const TAINT_ENV_INJECTION: u32 = 1 << 2;
pub const TAINT_SIGNATURE_INVALID: u32 = 1 << 3;
pub const TAINT_INLINE_HOOK: u32 = 1 << 4;
pub const TAINT_STATE_MISMATCH: u32 = 1 << 5;

const IMMEDIATE_BITS: u32 = TAINT_SIGNATURE_INVALID | TAINT_STATE_MISMATCH;

const SALT_A: u32 = 0xA5C3_19E7;
const SALT_B: u32 = 0x5A3C_E618;

static SLOT_A: AtomicU32 = AtomicU32::new(SALT_A);
static SLOT_B: AtomicU32 = AtomicU32::new(SALT_B);
static SENT_MASK: AtomicU32 = AtomicU32::new(0);
static FIRST_TAINT_MS: AtomicU64 = AtomicU64::new(0);
static DELAY_WINDOW_MS: AtomicU64 = AtomicU64::new(0);

fn process_origin() -> &'static Instant {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    ORIGIN.get_or_init(Instant::now)
}

fn elapsed_ms_since_origin() -> u64 {
    process_origin().elapsed().as_millis().max(1) as u64
}

fn compute_delay_window_ms() -> u64 {
    if cfg!(test) {
        return 0;
    }
    if cfg!(all(not(debug_assertions), feature = "commercial-gui")) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64)
            .unwrap_or(0);
        // 15s ~ 45s 随机抖动窗口，避免逆向者通过即时反应反推检测点。
        15_000 + (nanos % 30_000)
    } else {
        0
    }
}

fn pending_queue() -> &'static Mutex<Vec<&'static str>> {
    static Q: OnceLock<Mutex<Vec<&'static str>>> = OnceLock::new();
    Q.get_or_init(|| Mutex::new(Vec::new()))
}

fn event_code_for_bit(bit: u32) -> Option<&'static str> {
    match bit {
        TAINT_DEBUGGER => Some("proc_dbg"),
        TAINT_DYLIB_INJECTION => Some("dyld_inj"),
        TAINT_ENV_INJECTION => Some("env_dbg"),
        TAINT_SIGNATURE_INVALID => Some("sig_chk"),
        TAINT_INLINE_HOOK => Some("hook_chk"),
        TAINT_STATE_MISMATCH => Some("state_chk"),
        _ => None,
    }
}

fn enqueue_events(bits: u32) {
    let all_bits = [
        TAINT_DEBUGGER,
        TAINT_DYLIB_INJECTION,
        TAINT_ENV_INJECTION,
        TAINT_SIGNATURE_INVALID,
        TAINT_INLINE_HOOK,
        TAINT_STATE_MISMATCH,
    ];
    let mut queued_any = Vec::new();
    for bit in all_bits {
        if bits & bit != 0 {
            let prev = SENT_MASK.fetch_or(bit, Ordering::SeqCst);
            if prev & bit == 0 {
                if let Some(code) = event_code_for_bit(bit) {
                    queued_any.push(code);
                }
            }
        }
    }
    if !queued_any.is_empty() {
        if let Ok(mut q) = pending_queue().lock() {
            q.extend(queued_any);
        }
    }
}

/// 仅静默记录污点掩码与延迟计时，不弹窗、不打印日志、不主动退出进程。
pub fn record_taint(bits: u32) {
    if bits == 0 {
        return;
    }
    let cur_a = SLOT_A.load(Ordering::SeqCst) ^ SALT_A;
    let cur_b = SLOT_B.load(Ordering::SeqCst) ^ SALT_B;
    let mut merged = cur_a | cur_b | bits;
    if cur_a != cur_b {
        merged |= TAINT_STATE_MISMATCH;
    }
    SLOT_A.store(merged ^ SALT_A, Ordering::SeqCst);
    SLOT_B.store(merged ^ SALT_B, Ordering::SeqCst);

    let now_ms = elapsed_ms_since_origin();
    if FIRST_TAINT_MS
        .compare_exchange(0, now_ms, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        let delay = compute_delay_window_ms();
        DELAY_WINDOW_MS.store(delay, Ordering::SeqCst);
    }
    enqueue_events(merged);
}

pub fn read_taint_bits() -> u32 {
    let a = SLOT_A.load(Ordering::SeqCst) ^ SALT_A;
    let b = SLOT_B.load(Ordering::SeqCst) ^ SALT_B;
    if a != b {
        let merged = a | b | TAINT_STATE_MISMATCH;
        SLOT_A.store(merged ^ SALT_A, Ordering::SeqCst);
        SLOT_B.store(merged ^ SALT_B, Ordering::SeqCst);
        enqueue_events(TAINT_STATE_MISMATCH);
        return merged;
    }
    a
}

pub fn should_degrade_silently() -> bool {
    let bits = read_taint_bits();
    if bits == 0 {
        return false;
    }
    if bits & IMMEDIATE_BITS != 0 {
        return true;
    }
    let first = FIRST_TAINT_MS.load(Ordering::SeqCst);
    if first == 0 {
        return false;
    }
    let delay = DELAY_WINDOW_MS.load(Ordering::SeqCst);
    elapsed_ms_since_origin().saturating_sub(first) >= delay
}

pub fn drain_pending_telemetry_events() -> Vec<&'static str> {
    match pending_queue().lock() {
        Ok(mut q) => std::mem::take(&mut *q),
        Err(_) => Vec::new(),
    }
}

/// 生成不可逆非 PII 导出追踪短码（`hm-tr-<hex16>`），不含用户名、邮箱或手机号。
pub fn compute_export_trace_id(uid: i64, device_id_hash: &str, lease_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"hm-export-trace-v1|");
    hasher.update(uid.to_le_bytes());
    hasher.update(b"|");
    hasher.update(device_id_hash.as_bytes());
    hasher.update(b"|");
    hasher.update(lease_id.as_bytes());
    let digest = hasher.finalize();
    format!("hm-tr-{}", hex::encode(&digest[..8]))
}

#[cfg(test)]
pub fn reset_for_test() {
    SLOT_A.store(SALT_A, Ordering::SeqCst);
    SLOT_B.store(SALT_B, Ordering::SeqCst);
    SENT_MASK.store(0, Ordering::SeqCst);
    FIRST_TAINT_MS.store(0, Ordering::SeqCst);
    DELAY_WINDOW_MS.store(0, Ordering::SeqCst);
    if let Ok(mut q) = pending_queue().lock() {
        q.clear();
    }
}

#[cfg(test)]
pub fn force_slot_mismatch_for_test() {
    SLOT_A.store(TAINT_DEBUGGER ^ SALT_A, Ordering::SeqCst);
    SLOT_B.store(SALT_B, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taint_dual_slots_delay_dedup_and_trace_id_work() {
        static TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let _g = TEST_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();

        reset_for_test();
        assert!(!should_degrade_silently());
        assert!(drain_pending_telemetry_events().is_empty());

        record_taint(TAINT_DEBUGGER);
        record_taint(TAINT_DEBUGGER);
        let evs = drain_pending_telemetry_events();
        assert_eq!(evs, vec!["proc_dbg"]);
        assert!(drain_pending_telemetry_events().is_empty());

        // 模拟延迟窗口未到期：普通污点不立即生效。
        DELAY_WINDOW_MS.store(60_000, Ordering::SeqCst);
        FIRST_TAINT_MS.store(elapsed_ms_since_origin(), Ordering::SeqCst);
        assert!(!should_degrade_silently());

        // 模拟内存双槽不一致：立即置位 TAINT_STATE_MISMATCH 并进入静默降级。
        force_slot_mismatch_for_test();
        assert_ne!(read_taint_bits() & TAINT_STATE_MISMATCH, 0);
        assert!(should_degrade_silently());
        assert_eq!(drain_pending_telemetry_events(), vec!["state_chk"]);

        let tid = compute_export_trace_id(42, "sha256:dev123", "lease_xyz");
        assert!(tid.starts_with("hm-tr-"));
        assert_eq!(tid.len(), 22);
        assert!(!tid.contains("42"));
        assert!(!tid.contains("dev123"));
        assert!(!tid.contains("lease_xyz"));
        reset_for_test();
    }
}
