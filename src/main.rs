#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(windows)]
mod native_menu;
#[cfg(any(windows, test))]
mod navigation;
#[cfg(any(windows, test))]
mod state;
#[cfg(any(windows, test))]
mod userscripts;
#[cfg(windows)]
mod windows_app;

#[cfg(windows)]
fn main() {
    windows_app::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("Still requires Windows and the Microsoft Edge WebView2 Runtime.");
}
