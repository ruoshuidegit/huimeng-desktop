//! Zero-Tauri, zero-local-ML core engine for Huimeng Local Auto Editor.
//!
//! All media probing, deterministic waste detection, 9-grid contact sheet
//! generation, 2x supersampled PNG rasterization, transactional draft edits,
//! hardware-accelerated rendering, Jianying draft export, loopback IPC,
//! MCP server, and agent setup live here without any dependency on Tauri.

pub mod agent_setup;
pub mod artwork;
pub mod audio_finish;
pub mod cast_intro;
pub mod cloud;
mod intro_faces;
pub mod automix;
mod av_measure;
mod av_remux;
pub mod av_sync;
pub mod shot_qc;
mod shot_picture;
mod shot_sound;
mod shot_repair;
pub mod draft;
pub mod dialogue;
pub mod dubbing;
pub mod entitlement;
pub mod ffmpeg;
pub mod graphics;
pub mod jianying;
pub mod live;
pub mod mcp;
pub mod model;
pub mod music_align;
pub mod music_audit;
pub mod post_finish;
pub mod projects;
pub mod render;
pub(crate) mod render_store;
pub mod rhythm;
pub mod rpc;
pub mod scoring;
pub mod script_context;
pub(crate) mod secure_store;
pub mod separation;
pub mod server;
mod codex_cut;
mod codex_runner;
pub(crate) mod script_analysis;
pub mod smart_polish;
pub mod speed_apply;
pub mod speed_media;
pub mod speed_policy;
pub mod stems;
pub mod storage;
pub mod story_music;
pub mod styles;
pub mod subtitles;
pub(crate) mod tls_pinning;
pub mod toolbox;
pub mod trim;
