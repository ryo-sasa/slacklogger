//! Controlled D0 operator proof, not cryptographic or adversarial same-UID attestation.
#[cfg(any(target_os = "linux", test))]
mod implementation {
    const MAX_PROOF: usize = 2048;
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Identity {
        dev: u64,
        ino: u64,
    }
    #[derive(Debug, PartialEq, Eq)]
    struct Proof {
        uid: u32,
        pid: i32,
        socket: String,
        net: Identity,
        mnt: Identity,
    }
    fn valid_path(path: &str, limit: usize) -> bool {
        path.len() <= limit
            && path.starts_with('/')
            && path.len() > 1
            && path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/_-.".contains(&b))
            && path[1..]
                .split('/')
                .all(|p| !p.is_empty() && p != "." && p != "..")
    }
    fn parse(raw: &str, run: &str, snapshot: &str) -> Result<Proof, &'static str> {
        if raw.len() > MAX_PROOF
            || !raw.ends_with('\n')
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
            return Err("proof_format");
        }
        let keys = [
            "version", "run", "snapshot", "uid", "pid", "socket", "net_dev", "net_ino", "mnt_dev",
            "mnt_ino",
        ];
        let lines: Vec<_> = raw.split_terminator('\n').collect();
        if lines.len() != keys.len() {
            return Err("proof_format");
        }
        let mut v = Vec::new();
        for (line, key) in lines.iter().zip(keys) {
            v.push(
                line.strip_prefix(&format!("{key}="))
                    .ok_or("proof_format")?,
            );
        }
        if v[0] != "2" || v[1] != run || v[2] != snapshot {
            return Err("proof_binding");
        }
        let number = |i: usize| -> Result<u64, &'static str> {
            if v[i].is_empty()
                || v[i].len() > 20
                || v[i].starts_with('0')
                || !v[i].bytes().all(|b| b.is_ascii_digit())
            {
                return Err("proof_number");
            }
            v[i].parse().map_err(|_| "proof_number")
        };
        let uid = u32::try_from(number(3)?).map_err(|_| "proof_number")?;
        let pid = i32::try_from(number(4)?).map_err(|_| "proof_number")?;
        if uid != 1000 || pid <= 1 || !valid_path(v[5], 100) {
            return Err("proof_policy");
        }
        Ok(Proof {
            uid,
            pid,
            socket: v[5].to_owned(),
            net: Identity {
                dev: number(6)?,
                ino: number(7)?,
            },
            mnt: Identity {
                dev: number(8)?,
                ino: number(9)?,
            },
        })
    }
    fn compare(
        proof: &Proof,
        net: Identity,
        mnt: Identity,
        current_net: Identity,
        current_mnt: Identity,
    ) -> Result<(), &'static str> {
        if net != proof.net || mnt != proof.mnt {
            return Err("host_fd_mismatch");
        }
        if current_net == net || current_mnt == mnt {
            return Err("current_host_namespace");
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    mod linux {
        use super::*;
        use std::{
            ffi::CString,
            fs::{self, File, OpenOptions},
            io::{Read, Write},
            mem::{self, size_of},
            os::{
                fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
                unix::{
                    fs::{MetadataExt, OpenOptionsExt},
                    net::UnixStream,
                },
            },
            time::{Duration, Instant},
        };
        const LIMIT: Duration = Duration::from_secs(3);
        const FRAME_MAX: usize = 256;
        const CONTROL_FD_CAPACITY: usize = 8;
        fn open_parent(path: &str) -> Result<(File, CString), &'static str> {
            if !valid_path(path, 512) {
                return Err("path_policy");
            }
            let mut dir = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open("/")
                .map_err(|_| "path_open")?;
            let parts: Vec<_> = path[1..].split('/').collect();
            for part in &parts[..parts.len() - 1] {
                let name = CString::new(*part).map_err(|_| "path_policy")?;
                let fd = unsafe {
                    libc::openat(
                        dir.as_raw_fd(),
                        name.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if fd < 0 {
                    return Err("path_open");
                }
                dir = unsafe { File::from_raw_fd(fd) };
            }
            Ok((
                dir,
                CString::new(parts[parts.len() - 1]).map_err(|_| "path_policy")?,
            ))
        }
        fn private_metadata(m: &fs::Metadata, uid: u32) -> Result<(), &'static str> {
            if !m.is_file()
                || m.uid() != uid
                || m.mode() & 0o7777 != 0o600
                || m.nlink() != 1
                || m.len() > MAX_PROOF as u64
            {
                return Err("proof_file_policy");
            }
            Ok(())
        }
        fn read_proof(
            path: &str,
            uid: u32,
            run: &str,
            snapshot: &str,
        ) -> Result<Proof, &'static str> {
            let (dir, name) = open_parent(path)?;
            let fd = unsafe {
                libc::openat(
                    dir.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
                )
            };
            if fd < 0 {
                return Err("proof_open");
            }
            let mut file = unsafe { File::from_raw_fd(fd) };
            let before = file.metadata().map_err(|_| "proof_stat")?;
            private_metadata(&before, uid)?;
            let mut bytes = Vec::new();
            (&mut file)
                .take(MAX_PROOF as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| "proof_read")?;
            let after = file.metadata().map_err(|_| "proof_stat")?;
            private_metadata(&after, uid)?;
            if bytes.len() as u64 != before.len()
                || before.dev() != after.dev()
                || before.ino() != after.ino()
                || before.len() != after.len()
                || before.mtime() != after.mtime()
                || before.mtime_nsec() != after.mtime_nsec()
                || before.ctime() != after.ctime()
                || before.ctime_nsec() != after.ctime_nsec()
            {
                return Err("proof_changed");
            }
            parse(
                std::str::from_utf8(&bytes).map_err(|_| "proof_format")?,
                run,
                snapshot,
            )
        }
        fn remaining(deadline: Instant) -> Result<Duration, &'static str> {
            deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .ok_or("transport_timeout")
        }
        fn socket_stat(dir: &File, name: &CString, uid: u32) -> Result<Identity, &'static str> {
            let mut m: libc::stat = unsafe { mem::zeroed() };
            if unsafe {
                libc::fstatat(
                    dir.as_raw_fd(),
                    name.as_ptr(),
                    &mut m,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
                || m.st_mode & libc::S_IFMT != libc::S_IFSOCK
                || m.st_uid != uid
                || m.st_mode & 0o7777 != 0o600
            {
                return Err("socket_policy");
            }
            Ok(Identity {
                dev: m.st_dev,
                ino: m.st_ino,
            })
        }
        fn connect(proof: &Proof, deadline: Instant) -> Result<UnixStream, &'static str> {
            let (dir, name) = open_parent(&proof.socket)?;
            let dm = dir.metadata().map_err(|_| "socket_parent")?;
            if dm.uid() != proof.uid || dm.mode() & 0o7777 != 0o700 {
                return Err("socket_parent");
            }
            let before = socket_stat(&dir, &name, proof.uid)?;
            let path = format!(
                "/proc/self/fd/{}/{}",
                dir.as_raw_fd(),
                name.to_str().map_err(|_| "socket_path")?
            );
            let mut address: libc::sockaddr_un = unsafe { mem::zeroed() };
            address.sun_family = libc::AF_UNIX as libc::sa_family_t;
            if path.len() >= address.sun_path.len() {
                return Err("socket_path");
            }
            for (dst, src) in address.sun_path.iter_mut().zip(path.bytes()) {
                *dst = src as libc::c_char;
            }
            let fd = unsafe {
                libc::socket(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                    0,
                )
            };
            if fd < 0 {
                return Err("socket_create");
            }
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            let rc = unsafe {
                libc::connect(
                    fd,
                    (&address as *const libc::sockaddr_un).cast(),
                    size_of::<libc::sockaddr_un>() as libc::socklen_t,
                )
            };
            if rc != 0 {
                if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINPROGRESS) {
                    return Err("socket_connect");
                }
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                if unsafe {
                    libc::poll(
                        &mut pfd,
                        1,
                        remaining(deadline)?.as_millis().min(i32::MAX as u128) as i32,
                    )
                } <= 0
                {
                    return Err("transport_timeout");
                }
                let mut error = 0i32;
                let mut len = size_of::<i32>() as libc::socklen_t;
                if unsafe {
                    libc::getsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        libc::SO_ERROR,
                        (&mut error as *mut i32).cast(),
                        &mut len,
                    )
                } != 0
                    || error != 0
                {
                    return Err("socket_connect");
                }
            }
            let stream = UnixStream::from(owned);
            stream.set_nonblocking(false).map_err(|_| "socket_flags")?;
            if socket_stat(&dir, &name, proof.uid)? != before {
                return Err("socket_changed");
            }
            let mut peer: libc::ucred = unsafe { mem::zeroed() };
            let mut len = size_of::<libc::ucred>() as libc::socklen_t;
            if unsafe {
                libc::getsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    (&mut peer as *mut libc::ucred).cast(),
                    &mut len,
                )
            } != 0
                || len as usize != size_of::<libc::ucred>()
                || peer.uid != proof.uid
                || peer.pid != proof.pid
            {
                return Err("peer_mismatch");
            }
            Ok(stream)
        }
        fn namespace(fd: RawFd, kind: i32) -> Result<Identity, &'static str> {
            let mut m: libc::stat = unsafe { mem::zeroed() };
            let mut fs: libc::statfs = unsafe { mem::zeroed() };
            if unsafe { libc::fstat(fd, &mut m) } != 0 || unsafe { libc::fstatfs(fd, &mut fs) } != 0
            {
                return Err("fd_stat");
            }
            if fs.f_type as u64 != 0x6e736673 || unsafe { libc::ioctl(fd, 0xb703) } != kind {
                return Err("fd_not_namespace");
            }
            if unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC == 0 {
                return Err("fd_cloexec");
            }
            Ok(Identity {
                dev: m.st_dev,
                ino: m.st_ino,
            })
        }
        fn frame(
            stream: &UnixStream,
            expected: &[u8],
            deadline: Instant,
        ) -> Result<Vec<OwnedFd>, &'static str> {
            let space =
                unsafe { libc::CMSG_SPACE((CONTROL_FD_CAPACITY * size_of::<RawFd>()) as u32) }
                    as usize;
            let mut bytes = Vec::new();
            let mut fds = Vec::new();
            let mut invalid = false;
            loop {
                stream
                    .set_read_timeout(Some(remaining(deadline)?))
                    .map_err(|_| "socket_timeout")?;
                let mut control = vec![0usize; space.div_ceil(size_of::<usize>())];
                let mut data = [0u8; FRAME_MAX + 1];
                let mut iov = libc::iovec {
                    iov_base: data.as_mut_ptr().cast(),
                    iov_len: data.len(),
                };
                let mut msg: libc::msghdr = unsafe { mem::zeroed() };
                msg.msg_iov = &mut iov;
                msg.msg_iovlen = 1;
                msg.msg_control = control.as_mut_ptr().cast();
                msg.msg_controllen = space;
                let n =
                    unsafe { libc::recvmsg(stream.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
                if n < 0 {
                    return Err("frame_receive");
                }
                // Kernel-normalized ancillary data, with checks BEFORE header reads.
                let total = msg.msg_controllen.min(space);
                let mut offset = 0usize;
                while total.saturating_sub(offset) >= size_of::<libc::cmsghdr>() {
                    let header = unsafe {
                        std::ptr::read_unaligned(
                            control
                                .as_ptr()
                                .cast::<u8>()
                                .add(offset)
                                .cast::<libc::cmsghdr>(),
                        )
                    };
                    let base = unsafe { libc::CMSG_LEN(0) } as usize;
                    let Some(end) = offset.checked_add(header.cmsg_len) else {
                        invalid = true;
                        break;
                    };
                    if header.cmsg_len < base || end > total {
                        invalid = true;
                        break;
                    }
                    let count = header.cmsg_len - base;
                    if header.cmsg_level == libc::SOL_SOCKET && header.cmsg_type == libc::SCM_RIGHTS
                    {
                        if !count.is_multiple_of(size_of::<RawFd>()) {
                            invalid = true;
                        }
                        for i in 0..count / size_of::<RawFd>() {
                            let Some(pos) = offset
                                .checked_add(base)
                                .and_then(|p| p.checked_add(i * size_of::<RawFd>()))
                            else {
                                invalid = true;
                                break;
                            };
                            let fd = unsafe {
                                std::ptr::read_unaligned(
                                    control.as_ptr().cast::<u8>().add(pos).cast::<RawFd>(),
                                )
                            };
                            if fd < 0 {
                                invalid = true;
                            } else {
                                fds.push(unsafe { OwnedFd::from_raw_fd(fd) });
                            }
                        }
                    } else {
                        invalid = true;
                    }
                    let Some(step) = header
                        .cmsg_len
                        .checked_add(size_of::<usize>() - 1)
                        .map(|s| s & !(size_of::<usize>() - 1))
                    else {
                        invalid = true;
                        break;
                    };
                    let Some(next) = offset.checked_add(step) else {
                        invalid = true;
                        break;
                    };
                    offset = next;
                }
                if msg.msg_flags & (libc::MSG_CTRUNC | libc::MSG_TRUNC) != 0
                    || msg.msg_controllen > space
                {
                    invalid = true;
                }
                if invalid || fds.len() > 2 {
                    return Err("frame_descriptors");
                }
                if n == 0 {
                    break;
                }
                if bytes
                    .len()
                    .checked_add(n as usize)
                    .is_none_or(|len| len > FRAME_MAX)
                {
                    return Err("frame_oversized");
                }
                bytes.extend_from_slice(&data[..n as usize]);
            }
            if bytes != expected || fds.len() != 2 {
                return Err("frame_mismatch");
            }
            Ok(fds)
        }
        pub(super) fn require() -> Result<(), &'static str> {
            let uid = unsafe { libc::getuid() };
            if uid != 1000 || unsafe { libc::geteuid() } != uid {
                return Err("current_uid");
            }
            let path = std::env::var("SLACKLOGGER_D0_ISOLATION_PROOF_FILE")
                .map_err(|_| "proof_missing")?;
            let run =
                std::env::var("SLACKLOGGER_D0_ISOLATION_RUN_ID").map_err(|_| "proof_binding")?;
            let snapshot =
                std::env::var("SLACKLOGGER_D0_ISOLATION_SNAPSHOT").map_err(|_| "proof_binding")?;
            let proof = read_proof(&path, uid, &run, &snapshot)?;
            let deadline = Instant::now() + LIMIT;
            let mut stream = connect(&proof, deadline)?;
            let mut random = [0u8; 16];
            File::open("/dev/urandom")
                .and_then(|mut f| f.read_exact(&mut random))
                .map_err(|_| "nonce_source")?;
            let nonce: String = random.iter().map(|b| format!("{b:02x}")).collect();
            let request = format!("{run} {snapshot} {nonce}\n");
            let mut pending = request.as_bytes();
            while !pending.is_empty() {
                stream
                    .set_write_timeout(Some(remaining(deadline)?))
                    .map_err(|_| "socket_timeout")?;
                let n = stream.write(pending).map_err(|_| "frame_send")?;
                if n == 0 {
                    return Err("frame_send");
                }
                pending = &pending[n..];
            }
            stream
                .shutdown(std::net::Shutdown::Write)
                .map_err(|_| "frame_send")?;
            let fds = frame(&stream, format!("OK {request}").as_bytes(), deadline)?;
            let net = namespace(fds[0].as_raw_fd(), libc::CLONE_NEWNET)?;
            let mnt = namespace(fds[1].as_raw_fd(), libc::CLONE_NEWNS)?;
            let current_net = namespace(
                File::open("/proc/self/ns/net")
                    .map_err(|_| "self_namespace")?
                    .as_raw_fd(),
                libc::CLONE_NEWNET,
            )?;
            let current_mnt = namespace(
                File::open("/proc/self/ns/mnt")
                    .map_err(|_| "self_namespace")?
                    .as_raw_fd(),
                libc::CLONE_NEWNS,
            )?;
            compare(&proof, net, mnt, current_net, current_mnt)?;
            for (path, kind, host) in [
                ("/proc/1/ns/net", libc::CLONE_NEWNET, net),
                ("/proc/1/ns/mnt", libc::CLONE_NEWNS, mnt),
            ] {
                if let Ok(file) = File::open(path)
                    && namespace(file.as_raw_fd(), kind)? != host
                {
                    return Err("init_namespace_mismatch");
                }
            }
            Ok(())
        }
        #[cfg(test)]
        mod tests {
            use super::*;
            use std::os::unix::fs::{PermissionsExt, symlink};
            #[test]
            fn rejects_proof_file_policy_and_symlink_parent() {
                let dir = std::env::temp_dir()
                    .join(format!("d0-fdproof-negative-{}", std::process::id()));
                fs::create_dir(&dir).unwrap();
                let path = dir.join("proof");
                let uid = unsafe { libc::getuid() };
                let run = "test";
                let snap = "a".repeat(64);
                assert!(read_proof(path.to_str().unwrap(), uid, run, &snap).is_err());
                fs::write(&path, super::super::tests::raw()).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
                assert!(read_proof(path.to_str().unwrap(), uid, run, &snap).is_ok());
                assert!(read_proof(path.to_str().unwrap(), uid + 1, run, &snap).is_err());
                let link = dir.join("link");
                symlink(&path, &link).unwrap();
                assert!(read_proof(link.to_str().unwrap(), uid, run, &snap).is_err());
                let parent = dir.join("parent");
                symlink(&dir, &parent).unwrap();
                assert!(
                    read_proof(parent.join("proof").to_str().unwrap(), uid, run, &snap).is_err()
                );
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
                assert!(read_proof(path.to_str().unwrap(), uid, run, &snap).is_err());
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
                fs::write(&path, vec![b'x'; MAX_PROOF + 1]).unwrap();
                assert!(read_proof(path.to_str().unwrap(), uid, run, &snap).is_err());
                fs::remove_file(parent).unwrap();
                fs::remove_file(link).unwrap();
                fs::remove_file(path).unwrap();
                fs::remove_dir(dir).unwrap();
            }
        }
    }
    #[cfg(target_os = "linux")]
    pub(super) fn require() -> Result<(), &'static str> {
        linux::require()
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        pub(super) fn raw() -> String {
            format!(
                "version=2\nrun=test\nsnapshot={}\nuid=1000\npid=22\nsocket=/home/test/witness.sock\nnet_dev=4\nnet_ino=2\nmnt_dev=4\nmnt_ino=3\n",
                "a".repeat(64)
            )
        }
        #[test]
        fn strict_proof_parser() {
            let snapshot = "a".repeat(64);
            let p = parse(&raw(), "test", &snapshot).unwrap();
            assert_eq!(p.uid, 1000);
            assert_eq!(p.pid, 22);
            assert_eq!(p.socket, "/home/test/witness.sock");
            for value in [
                String::new(),
                raw() + "extra=1\n",
                raw().replace("pid=22", "pid=022"),
                raw().replace("pid=22", "pid=2147483648"),
                raw().replace("version=2", "version=1"),
                raw().replace("/home/test", "/home/../test"),
                raw().replace("/home/test", "/home//test"),
                "x".repeat(MAX_PROOF + 1),
            ] {
                assert!(parse(&value, "test", &snapshot).is_err());
            }
            assert!(parse(&raw(), "wrong", &snapshot).is_err());
            assert!(parse(&raw(), "test", "short").is_err());
            assert!(parse(&raw(), "test", &"A".repeat(64)).is_err());
        }
        #[test]
        fn rejects_host_identity_and_either_same_namespace() {
            let p = parse(&raw(), "test", &"a".repeat(64)).unwrap();
            let other = Identity { dev: 4, ino: 9 };
            assert!(compare(&p, p.net, p.mnt, other, other).is_ok());
            for (net, mnt, cn, cm) in [
                (other, p.mnt, other, other),
                (p.net, other, other, other),
                (p.net, p.mnt, p.net, other),
                (p.net, p.mnt, other, p.mnt),
            ] {
                assert!(compare(&p, net, mnt, cn, cm).is_err());
            }
        }
    }
}
pub fn require() -> Result<(), &'static str> {
    #[cfg(target_os = "linux")]
    {
        implementation::require()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err("linux_only")
    }
}
