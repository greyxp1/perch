//! The socket protocol shared by the client and the daemon.
use crate::Result;
use rustix::{
    fs::SealFlags,
    io::{Errno, retry_on_intr as retry},
    net::{
        self, AddressFamily, SendAncillaryBuffer, SendFlags, SocketAddrUnix, SocketFlags,
        SocketType,
    },
    process::getuid,
};
use std::{
    env,
    io::IoSlice,
    os::{fd::OwnedFd, unix::ffi::OsStrExt},
};

pub const MAX_PATHS: usize = 4096;
pub const MAX_PATH: usize = 4096;
pub const PATHS: &[u8; 5] = b"PER2P";
pub const STDIN: &[u8; 5] = b"PER2S";
pub const IMMUTABLE: SealFlags = SealFlags::GROW
    .union(SealFlags::SHRINK)
    .union(SealFlags::WRITE);

pub fn address() -> Result<SocketAddrUnix> {
    let name = env::var_os("PERCH_SOCKET")
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("perch-{}", getuid().as_raw()).into());
    Ok(SocketAddrUnix::new_abstract_name(name.as_bytes())?)
}

pub fn socket(flags: SocketFlags) -> rustix::io::Result<OwnedFd> {
    net::socket_with(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        flags | SocketFlags::CLOEXEC,
        None,
    )
}

pub fn send(
    fd: &OwnedFd,
    bytes: &[u8],
    control: &mut SendAncillaryBuffer,
) -> rustix::io::Result<()> {
    let slice = [IoSlice::new(bytes)];
    if retry(|| net::sendmsg(fd, &slice, control, SendFlags::NOSIGNAL))? == bytes.len() {
        Ok(())
    } else {
        Err(Errno::IO)
    }
}
