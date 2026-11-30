fn main() {
    // Tauri's build step (config, capabilities, and on Windows the icon and manifest resource).
    // Only meaningful for the Windows target; a Linux host builds nothing of the shell.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        tauri_build::build();
    }
}
