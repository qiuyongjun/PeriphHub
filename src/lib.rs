//! PeriphHub 的共享库边界：桌面面板与诊断工具共用同一套枚举、驱动与
//! 注册表实现。
//!
//! 两个二进制共用这个 crate：
//! * `PeriphHub` —— egui 桌面面板（`src/main.rs`）；
//! * `PeriphHubDiagnose` —— 只读诊断 CLI（`src/bin/diagnose.rs`）。
//!
//! 诊断工具只调用本 crate 里的枚举、注册表与只读读取入口，不复制源码，
//! 也不经过 GUI 模块。

// 整个程序直接调用 SetupAPI / hid.dll / 注册表，没有任何跨平台回退路径。
// 让别的平台在编译期就得到一句人话，而不是一屏链接错误。
#[cfg(not(windows))]
compile_error!(
    "PeriphHub 直接调用 Win32 API（SetupAPI / hid.dll / 注册表），只能在 Windows 上构建。"
);

pub mod app;
pub mod autostart;
pub mod config;
pub mod demo;
pub mod devices;
pub mod diagnose;
pub mod driver;
pub mod hid;
pub mod log;
pub mod shadow;
pub mod sysinput;
pub mod theme;
pub mod tray;
pub mod ui;
