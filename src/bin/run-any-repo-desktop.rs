//! Native Windows launcher. Repository commands are never run by Windows.
#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]

#[cfg(target_os = "windows")]
#[path = "../windows/ui.rs"]
mod ui;

#[cfg(target_os = "windows")]
#[path = "../windows/wsl.rs"]
mod wsl;

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "windows")]
    {
        std::process::ExitCode::from(u8::try_from(ui::launch()).unwrap_or(1))
    }
    #[cfg(not(target_os = "windows"))]
    {
        eprintln!("This launcher is for Windows. On Linux, use run-any-repo --gui.");
        std::process::ExitCode::from(2)
    }
}
