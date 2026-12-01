//! Bounded host-namespace witness for synthetic Linux DB tests only.
//! This is a controlled operator handoff, not same-UID adversarial attestation.
#[cfg(target_os = "linux")]
mod linux {
    use std::{
        fs::{self, File},
        io::Read,
        mem::{self, size_of},
        os::{
            fd::{AsRawFd, RawFd},
            unix::{
                fs::{MetadataExt, PermissionsExt},
                net::{UnixListener, UnixStream},
            },
        },
        path::Path,
        time::{Duration, Instant},
    };

    type Result<T> = std::result::Result<T, &'static str>;

    fn namespace(file: &File, kind: i32) -> Result<(u64, u64)> {
        let mut metadata: libc::stat = unsafe { mem::zeroed() };
        let mut filesystem: libc::statfs = unsafe { mem::zeroed() };
        let fd = file.as_raw_fd();
        if unsafe { libc::fstat(fd, &mut metadata) } != 0
            || unsafe { libc::fstatfs(fd, &mut filesystem) } != 0
            || filesystem.f_type as u64 != 0x6e736673
            || unsafe { libc::ioctl(fd, 0xb703) } != kind
        {
            return Err("namespace_identity");
        }
        Ok((metadata.st_dev, metadata.st_ino))
    }

    fn respond(mut stream: UnixStream, run: &str, snapshot: &str, fds: [RawFd; 2]) -> Result<()> {
        stream.set_nonblocking(false).map_err(|_| "stream_flags")?;
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .map_err(|_| "stream_timeout")?;
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .map_err(|_| "stream_timeout")?;
        let mut peer: libc::ucred = unsafe { mem::zeroed() };
        let mut length = size_of::<libc::ucred>() as libc::socklen_t;
        if unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut peer as *mut libc::ucred).cast(),
                &mut length,
            )
        } != 0
            || length as usize != size_of::<libc::ucred>()
            || peer.uid != 1000
        {
            return Err("peer_identity");
        }
        let mut request = Vec::new();
        (&mut stream)
            .take(257)
            .read_to_end(&mut request)
            .map_err(|_| "request_read")?;
        if request.len() > 256 {
            return Err("request_length");
        }
        let text = std::str::from_utf8(&request).map_err(|_| "request_format")?;
        let fields: Vec<_> = text
            .strip_suffix('\n')
            .ok_or("request_format")?
            .split(' ')
            .collect();
        if fields.len() != 3
            || fields[0] != run
            || fields[1] != snapshot
            || fields[2].len() != 32
            || !fields[2]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("request_binding");
        }
        let mut response = format!("OK {text}").into_bytes();
        let space = unsafe { libc::CMSG_SPACE(size_of::<[RawFd; 2]>() as u32) } as usize;
        let mut control = vec![0usize; space.div_ceil(size_of::<usize>())];
        let mut iov = libc::iovec {
            iov_base: response.as_mut_ptr().cast(),
            iov_len: response.len(),
        };
        let mut message: libc::msghdr = unsafe { mem::zeroed() };
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = space;
        unsafe {
            let header = libc::CMSG_FIRSTHDR(&message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(size_of::<[RawFd; 2]>() as u32) as usize;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(header),
                size_of::<[RawFd; 2]>(),
            );
            if libc::sendmsg(stream.as_raw_fd(), &message, libc::MSG_NOSIGNAL)
                != response.len() as isize
            {
                return Err("response_send");
            }
        }
        Ok(())
    }

    pub fn run() -> Result<()> {
        let args: Vec<_> = std::env::args().skip(1).collect();
        if args.len() != 3
            || unsafe { libc::getuid() } != 1000
            || unsafe { libc::geteuid() } != 1000
        {
            return Err("arguments");
        }
        let (socket, run, snapshot) = (&args[0], &args[1], &args[2]);
        if socket.len() > 100
            || run.is_empty()
            || run.len() > 64
            || !run
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            || snapshot.len() != 64
            || !snapshot
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("arguments");
        }
        let path = Path::new(socket);
        let parent = path.parent().ok_or("socket_parent")?;
        if !path.is_absolute() || parent.canonicalize().map_err(|_| "socket_parent")? != parent {
            return Err("socket_parent");
        }
        let metadata = fs::symlink_metadata(parent).map_err(|_| "socket_parent")?;
        if !metadata.is_dir()
            || metadata.uid() != 1000
            || metadata.mode() & 0o7777 != 0o700
            || fs::symlink_metadata(path).is_ok()
        {
            return Err("socket_policy");
        }
        let net = File::open("/proc/self/ns/net").map_err(|_| "namespace_open")?;
        let mnt = File::open("/proc/self/ns/mnt").map_err(|_| "namespace_open")?;
        let net_id = namespace(&net, libc::CLONE_NEWNET)?;
        let mnt_id = namespace(&mnt, libc::CLONE_NEWNS)?;
        let listener = UnixListener::bind(path).map_err(|_| "socket_bind")?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|_| "socket_mode")?;
        listener.set_nonblocking(true).map_err(|_| "socket_flags")?;
        let deadline = Instant::now() + Duration::from_secs(1800);
        let mut count = 0;
        while Instant::now() < deadline && count < 200 {
            match listener.accept() {
                Ok((stream, _)) => {
                    count += 1;
                    if namespace(&net, libc::CLONE_NEWNET)? != net_id
                        || namespace(&mnt, libc::CLONE_NEWNS)? != mnt_id
                    {
                        return Err("namespace_changed");
                    }
                    // Invalid/expired local clients get EOF, never their request echoed.
                    let _ = respond(stream, run, snapshot, [net.as_raw_fd(), mnt.as_raw_fd()]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => return Err("socket_accept"),
            }
        }
        Ok(())
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    let result = linux::run();
    #[cfg(not(target_os = "linux"))]
    let result: Result<(), &str> = Err("linux_only");
    if let Err(code) = result {
        eprintln!("namespace_witness_rejected:{code}");
        std::process::exit(78);
    }
}
