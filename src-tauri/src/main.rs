// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    huimeng_desktop_lib::security::harden_process_startup();
    huimeng_desktop_lib::run()
}
