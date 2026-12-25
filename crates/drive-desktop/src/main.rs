#![forbid(unsafe_code)]

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    if std::env::args_os().len() != 2 {
        eprintln!("Usage: drive-desktop <private application data directory>");
        return std::process::ExitCode::FAILURE;
    }
    let path = std::path::PathBuf::from(std::env::args_os().nth(1).unwrap());
    let result = tokio::task::LocalSet::new()
        .run_until(drive_desktop::serve(path))
        .await;
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Drive worker: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn main() {
    eprintln!("The Drive for Mac worker needs macOS or Linux.");
    std::process::exit(1)
}
