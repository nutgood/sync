//! Swift keeps one endpoint of an anonymous socket pair. The other ends
//! inside the app's Rust runtime. No listener, external process, global
//! session, or language-specific pointer ownership convention is needed.
#![cfg(any(target_os = "ios", target_os = "macos", target_os = "linux"))]

use std::{
    io::{self, BufRead, BufReader, Read},
    net::Shutdown,
    os::{fd::IntoRawFd, unix::net::UnixStream},
    path::PathBuf,
    thread,
};

/// Return one owned, full-duplex file descriptor or -1. The caller sends
/// its app-private data directory as a JSON string followed by LF, then
/// the normal worker commands. Closing the descriptor ends the session.
///
/// SAFETY: the iOS app links exactly one copy with this project-specific
/// exported symbol and matching declaration in DriveBridge.h.
#[cfg_attr(target_os = "ios", allow(unsafe_code))]
#[cfg_attr(target_os = "ios", unsafe(no_mangle))]
pub extern "C" fn fsync_drive_ios_open_v1() -> i32 {
    connect().map(IntoRawFd::into_raw_fd).unwrap_or(-1)
}

fn connect() -> io::Result<UnixStream> {
    let (ui, worker) = UnixStream::pair()?;
    #[cfg(target_vendor = "apple")]
    for stream in [&ui, &worker] {
        rustix::net::sockopt::set_socket_nosigpipe(stream, true)?;
    }
    thread::Builder::new().name("Drive".into()).spawn(move || {
        let _ = run(&worker);
        // Wake the command reader even if the app hasn't closed its end yet.
        let _ = worker.shutdown(Shutdown::Both);
    })?;
    Ok(ui)
}

fn run(socket: &UnixStream) -> io::Result<()> {
    let mut reader = BufReader::new(socket.try_clone()?);
    let mut line = Vec::new();
    reader
        .by_ref()
        .take(16 * 1024)
        .read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Err(io::Error::other("Missing Drive application directory"));
    }
    let data: PathBuf = serde_json::from_slice(&line)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let session = drive_desktop::serve_connection(data, reader, socket.try_clone()?);
    tokio::task::LocalSet::new().block_on(&runtime, session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::{io::Write, time::Duration};

    fn session() -> BufReader<UnixStream> {
        let ui = connect().unwrap();
        ui.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        BufReader::new(ui)
    }

    #[test]
    fn rejects_incomplete_or_relative_directory_without_creating_it() {
        for bad in [
            b"\"relative\"\n".as_slice(),
            b"17\n",
            &vec![b' '; 16 * 1024],
        ] {
            let mut ui = session();
            ui.get_mut().write_all(bad).unwrap();
            assert_eq!(ui.read(&mut [0]).unwrap(), 0);
        }
    }

    #[test]
    fn routes_pipelined_commands_to_one_exclusive_session() {
        let temp = tempfile::tempdir().unwrap();
        let path = json!(temp.path().join("Test Drive 🗂")).to_string();
        let mut ui = session();
        let unlock = json!({"id":1,"action":"unlock","label":"Test phone","key":"11".repeat(32)});
        writeln!(ui.get_mut(), "{path}\n{unlock}").unwrap();
        let mut server = false;
        loop {
            let mut line = String::new();
            assert!(ui.read_line(&mut line).unwrap() > 0);
            let value: Value = serde_json::from_str(&line).unwrap();
            if value["event"] == "status" {
                server |= value["phase"] == "server";
            }
            if value["id"] == 1 {
                assert!(value["result"].is_object());
                break;
            }
        }
        assert!(server);
        let mut duplicate = session();
        writeln!(duplicate.get_mut(), "{path}").unwrap();
        assert_eq!(duplicate.read(&mut [0]).unwrap(), 0);
        ui.get_mut().shutdown(Shutdown::Write).unwrap();
        assert_eq!(ui.read(&mut [0]).unwrap(), 0);
    }
}
