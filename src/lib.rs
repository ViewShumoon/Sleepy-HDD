#![deny(unsafe_code)]

pub mod app;
pub mod core;
pub mod ui {
    slint::include_modules!();
}
#[allow(unsafe_code)]
pub mod win32;
