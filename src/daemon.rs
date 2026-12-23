#[allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code,
    clippy::all
)]
mod codec_ffi {
    include!(concat!(env!("OUT_DIR"), "/codecs.rs"));
}

/// Owns non-null C handles and releases them on drop.
macro_rules! handle {
    ($($vis:vis $name:ident($type:ty) = $free:path;)*) => {$(
        $vis struct $name($vis std::ptr::NonNull<$type>);
        impl Drop for $name {
            fn drop(&mut self) {
                unsafe { $free(self.0.as_ptr()) };
            }
        }
    )*};
}

mod app;
mod color;
mod decode;
mod document;
mod ipc;
mod overview;
mod server;
mod shm;

use std::{os::fd::AsRawFd, process::ExitCode};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const RENDER_BYTES: usize = 256 * 1024 * 1024;

/// Rejects images whose RGBA pixels exceed `limit` bytes.
fn check_size((w, h): (u32, u32), limit: usize) -> Result<()> {
    if u64::from(w) * u64::from(h) > limit as u64 / 4 {
        return Err("image exceeds the decoded memory budget".into());
    }
    Ok(())
}
fn check_live(cancelled: &dyn Fn() -> bool) -> Result<()> {
    if cancelled() {
        return Err("image loading cancelled".into());
    }
    Ok(())
}

fn fd_path(file: &impl AsRawFd) -> String {
    format!("/proc/self/fd/{}", file.as_raw_fd())
}

fn main() -> ExitCode {
    match app::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("perch: {error}");
            ExitCode::FAILURE
        }
    }
}
