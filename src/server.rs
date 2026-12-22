use crate::{
    Result,
    document::Input,
    ipc::{IMMUTABLE, MAX_PATH, MAX_PATHS, PATHS, STDIN, address, send, socket},
};
use rustix::{
    fs::fcntl_get_seals,
    io::{Errno, retry_on_intr as retry},
    net::{
        self, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
        SendAncillaryBuffer, SocketFlags,
    },
    process::getuid,
};
use std::{
    ffi::OsString,
    fs::File,
    io::{BufRead, BufReader, IoSliceMut, Read},
    mem::MaybeUninit,
    os::{fd::OwnedFd, unix::ffi::OsStringExt},
    sync::Arc,
};

pub const MAX_CLIENTS: usize = 16;

pub fn server() -> Result<OwnedFd> {
    let fd = socket(SocketFlags::NONBLOCK)?;
    net::bind(&fd, &address()?)?;
    net::listen(&fd, MAX_CLIENTS as i32)?;
    Ok(fd)
}

pub fn accept(listener: &OwnedFd) -> rustix::io::Result<OwnedFd> {
    let fd = net::accept_with(listener, SocketFlags::CLOEXEC | SocketFlags::NONBLOCK)?;
    if net::sockopt::socket_peercred(&fd)?.uid != getuid() {
        return Err(Errno::ACCESS);
    }
    Ok(fd)
}

pub fn reply(fd: &OwnedFd, success: bool) -> rustix::io::Result<()> {
    send(
        fd,
        &[u8::from(!success)],
        &mut SendAncillaryBuffer::default(),
    )
}

pub enum Request {
    Paths(File),
    Stdin(Arc<File>),
}

impl Request {
    pub fn inputs(&self) -> Result<Vec<Input>> {
        let file = match self {
            Self::Paths(file) => file,
            Self::Stdin(file) if file.metadata()?.is_file() => {
                return Ok(vec![Input::File(file.clone())]);
            }
            Self::Stdin(_) => return Err("invalid stdin storage".into()),
        };
        if !fcntl_get_seals(file)?.contains(IMMUTABLE) {
            return Err("path list is not sealed".into());
        }
        let mut reader = BufReader::new(File::open(crate::fd_path(file))?);
        let mut inputs = Vec::new();
        loop {
            let mut bytes = Vec::new();
            if (&mut reader)
                .take((MAX_PATH + 1) as u64)
                .read_until(0, &mut bytes)?
                == 0
            {
                break;
            }
            if bytes.len() == 1 || bytes.pop() != Some(0) || inputs.len() == MAX_PATHS {
                return Err("invalid image path list".into());
            }
            inputs.push(Input::Path(OsString::from_vec(bytes).into()));
        }
        if inputs.is_empty() {
            return Err("empty image path list".into());
        }
        Ok(inputs)
    }
}

pub fn receive(fd: &OwnedFd) -> Result<Option<Request>> {
    let mut buffer = [0; 5];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let message = match retry(|| {
        net::recvmsg(
            fd,
            &mut [IoSliceMut::new(&mut buffer)],
            &mut control,
            RecvFlags::CMSG_CLOEXEC,
        )
    }) {
        Err(Errno::AGAIN) => return Ok(None),
        result => result?,
    };
    if message.bytes != buffer.len()
        || message
            .flags
            .intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC)
    {
        return Err("invalid request packet".into());
    }
    let mut descriptors = control
        .drain()
        .flat_map(|message| match message {
            RecvAncillaryMessage::ScmRights(fds) => Some(fds),
            _ => None,
        })
        .flatten();
    let file = File::from(descriptors.next().ok_or("missing request descriptor")?);
    if descriptors.next().is_some() {
        return Err("invalid request descriptor".into());
    }
    match &buffer {
        PATHS => Ok(Some(Request::Paths(file))),
        STDIN => Ok(Some(Request::Stdin(Arc::new(file)))),
        _ => Err("invalid request header".into()),
    }
}
