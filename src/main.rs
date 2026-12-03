#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![deny(unsafe_code)]

fn main() -> Result<(), Box<dyn std::error::Error>> {
    sleepy_hdd::app::run()
}
