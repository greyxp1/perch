//! The client, which stays free of the daemon's libraries to start fast.
mod ipc;

use ipc::{IMMUTABLE, MAX_PATH, MAX_PATHS, PATHS, STDIN, address, send, socket};
use rustix::{
    fs::{self, MemfdFlags, Mode, OFlags, fcntl_add_seals, memfd_create},
    io::retry_on_intr as retry,
    net::{self, RecvFlags, SendAncillaryBuffer, SendAncillaryMessage, SocketFlags},
};
use std::{
    env,
    ffi::OsString,
    fs::File,
    io::{self, BufWriter, Write},
    mem::MaybeUninit,
    os::{
        fd::AsFd,
        unix::{ffi::OsStrExt, process::CommandExt},
    },
    path::PathBuf,
    process::{Command, ExitCode},
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let result = if args.len() == 1 && args[0] == "--daemon" {
        daemon()
    } else {
        open(&args)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("perch: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Replaces this process with the daemon installed beside it.
fn daemon() -> Result<()> {
    let path = env::current_exe()?.with_file_name("perch-daemon");
    let error = Command::new(&path).exec();
    Err(format!("cannot start {}: {error}", path.display()).into())
}

fn open(args: &[OsString]) -> Result<()> {
    let stdin = args.len() == 1 && (args[0] == "--stdin" || args[0] == "-");
    if args.is_empty() || args.len() > MAX_PATHS {
        return Err("usage: perch [--stdin | IMAGE...]".into());
    }
    let fd = socket(SocketFlags::empty())?;
    net::connect(&fd, &address()?).map_err(|error| format!("daemon is unavailable: {error}"))?;
    let (header, file) = if stdin {
        let mut file = File::from(fs::open(
            env::temp_dir(),
            OFlags::TMPFILE | OFlags::RDWR | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        if io::copy(&mut io::stdin().lock(), &mut file)? == 0 {
            return Err("cannot open stdin: empty stream".into());
        }
        (STDIN, file)
    } else {
        let fd = memfd_create(
            c"perch-paths",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?;
        let mut writer = BufWriter::new(File::from(fd));
        for arg in args {
            let path = std::fs::canonicalize(arg).map_err(|error| {
                format!("cannot resolve {}: {error}", PathBuf::from(arg).display())
            })?;
            let bytes = path.as_os_str().as_bytes();
            if bytes.len() > MAX_PATH {
                return Err("image path is too long".into());
            }
            writer.write_all(bytes)?;
            writer.write_all(&[0])?;
        }
        let file = writer.into_inner()?;
        fcntl_add_seals(&file, IMMUTABLE)?;
        (PATHS, file)
    };
    let fds = [file.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    assert!(control.push(SendAncillaryMessage::ScmRights(&fds)));
    send(&fd, header, &mut control).map_err(|error| format!("cannot send request: {error}"))?;
    let mut response = [1];
    let (_, size) = retry(|| net::recv(&fd, &mut response[..], RecvFlags::TRUNC))?;
    if size == 1 && response[0] == 0 {
        Ok(())
    } else {
        Err("daemon could not open images".into())
    }
}
