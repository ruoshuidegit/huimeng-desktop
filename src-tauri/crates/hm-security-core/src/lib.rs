//! 独立隔离的轻量级安全核心 crate（供精准混淆、签名自检、反调试、污点反制与离线租约验签）。

pub mod antidebug;
pub mod lease;
pub mod obf;
pub mod signature;
pub mod taint;
