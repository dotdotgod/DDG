use super::Process;
use super::{ListenerKey, ProcessTreeInspector, TcpPeerProof, denied};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::Protocol;
use std::{collections::{HashMap, HashSet}, io};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::{hash::{DefaultHasher, Hash, Hasher}, net::{Ipv4Addr, SocketAddrV4}};

pub(super) struct OsInspector;

pub(super) fn identity(pid: u32) -> Option<Process> {
    os::process(pid).map(|p| p.0)
}

pub(super) fn holder_pty_root(holder: Process, pid: u32) -> Option<Process> {
    if holder.pid <= 1 || pid <= 1 || pid == holder.pid { return None; }
    let (child, ppid) = os::pty_leader(pid)?;
    (ppid == holder.pid && child.start >= holder.start
        && identity(holder.pid) == Some(holder)
        && os::pty_leader(pid) == Some((child, ppid)))
        .then_some(child)
}

pub(crate) fn outside_process_tree(mut pid: u32, denied_pid: impl Fn(u32) -> bool) -> bool {
    let mut seen = HashSet::new();
    while pid != 0 && seen.insert(pid) {
        if denied_pid(pid) { return false; }
        // System init has no managed ancestor; macOS restricts its process info.
        if pid == 1 { return true; }
        let Some((_, parent)) = os::process(pid) else { return false };
        pid = parent;
    }
    pid == 0
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn token(process: Process, socket: impl Hash) -> u64 {
    let mut hash = DefaultHasher::new();
    (process, socket).hash(&mut hash);
    hash.finish()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn competes(addr: Ipv4Addr) -> bool {
    matches!(addr, Ipv4Addr::LOCALHOST | Ipv4Addr::UNSPECIFIED)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn lineage(root: Process, owner: Process) -> io::Result<Vec<Process>> {
    let mut chain = Vec::<Process>::new();
    let mut seen = HashSet::new();
    let mut pid = owner.pid;
    while pid != 0 && seen.insert(pid) {
        match os::same_netns(pid) {
            Ok(true) => {}
            Ok(false) => return Err(denied()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(denied()),
            Err(e) => return Err(e),
        }
        let (process, ppid) = os::process(pid).ok_or_else(denied)?;
        if chain.last().map_or(process != owner, |child| child.start < process.start) {
            return Err(denied());
        }
        chain.push(process);
        if pid == root.pid {
            return if process == root { Ok(chain) } else { Err(denied()) };
        }
        pid = ppid;
    }
    Err(denied())
}

impl ProcessTreeInspector for OsInspector {
    fn listeners(&self, root: Process) -> io::Result<Vec<ListenerKey>> {
        let pids = os::pids()?;
        if identity(root.pid) != Some(root) { return Err(denied()); }
        let mut children = HashMap::<u32, Vec<Process>>::new();
        for pid in pids {
            if let Some((process, parent)) = os::process(pid) {
                children.entry(parent).or_default().push(process);
            }
        }
        let mut seen = HashSet::new();
        let mut tree = vec![(root, None)];
        let mut results = Vec::new();
        let mut required = HashSet::from([root.pid]);
        let mut i = 0;
        while let Some(&(process, parent)) = tree.get(i) {
            i += 1;
            let valid = |current: (Process, u32)| {
                current.0 == process && parent.is_none_or(|pid| current.1 == pid)
            };
            if !seen.insert(process) || !os::process(process.pid).is_some_and(valid) { continue; }
            let listeners = os::listeners(process);
            if !os::process(process.pid).is_some_and(valid) { continue; }
            let listeners = listeners?;
            if !listeners.is_empty() { required.insert(process.pid); }
            results.extend(listeners);
            tree.extend(children.remove(&process.pid).into_iter().flatten()
                .filter(|child| child.start >= process.start)
                .map(|child| (child, Some(process.pid))));
        }
        // Walk children before parents so only contributors and their ancestors are required.
        for (process, parent) in tree.into_iter().rev() {
            if !required.contains(&process.pid) { continue; }
            if !os::process(process.pid).is_some_and(|(now, ppid)| {
                now == process && parent.is_none_or(|pid| ppid == pid)
            }) { return Err(denied()); }
            required.extend(parent);
        }
        Ok(results)
    }

    fn verify_tcp_connection(&self, root: Process, expected: ListenerKey, proof: TcpPeerProof) -> io::Result<bool> {
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (root, expected, proof);
            Err(io::ErrorKind::Unsupported.into())
        }

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            if expected.proto != Protocol::Tcp || !expected.eligible()
                || proof.server_addr != SocketAddrV4::new(Ipv4Addr::LOCALHOST, expected.port)
                || *proof.client_addr.ip() != Ipv4Addr::LOCALHOST || proof.client_addr.port() == 0
            { return Err(denied()); }
            let before = lineage(root, expected.owner)?;
            let accepted = os::verify_tcp_connection(expected, proof)?;
            if lineage(root, expected.owner)? != before { return Err(denied()); }
            Ok(accepted)
        }
    }
}

#[cfg(target_os = "linux")]
mod os {
    use super::*;
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    pub(super) fn process(pid: u32) -> Option<(Process, u32)> {
        process_stat(pid).map(|(process, parent, _)| (process, parent))
    }

    pub(super) fn pty_leader(pid: u32) -> Option<(Process, u32)> {
        let (process, parent, has_ctty_as_leader) = process_stat(pid)?;
        has_ctty_as_leader.then_some((process, parent))
    }

    fn process_stat(pid: u32) -> Option<(Process, u32, bool)> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
        if matches!(fields.next()?, "Z" | "X") { return None; }
        let parent = fields.next()?.parse().ok()?;
        let session = fields.nth(1)?.parse::<u32>().ok()?;
        let tty_nr = fields.next()?.parse::<i32>().ok()?;
        let start = fields.nth(14)?.parse().ok()?;
        Some((Process { pid, start }, parent, session == pid && tty_nr != 0))
    }

    pub(super) fn pids() -> io::Result<Vec<u32>> {
        Ok(fs::read_dir("/proc")?.filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_str()?.parse().ok()).collect())
    }

    pub(super) fn same_netns(pid: u32) -> io::Result<bool> {
        // A different network namespace's localhost is not the host's localhost.
        let ns = fs::metadata(format!("/proc/{pid}/ns/net"))?;
        let host = fs::metadata("/proc/self/ns/net")?;
        Ok((ns.dev(), ns.ino()) == (host.dev(), host.ino()))
    }

    fn socket_inodes(process: Process) -> io::Result<HashSet<u64>> {
        let mut inodes = HashSet::new();
        for fd in fs::read_dir(format!("/proc/{}/fd", process.pid))? {
            let link = match fs::read_link(fd?.path()) {
                Ok(link) => link,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue, // FD closed since enumeration.
                Err(e) => return Err(e),
            };
            if let Some(inode) = link.to_str().and_then(|s| s.strip_prefix("socket:[")).and_then(|s| s.strip_suffix(']')) {
                inodes.insert(inode.parse().map_err(io::Error::other)?);
            }
        }
        Ok(inodes)
    }

    fn endpoint(field: &str) -> io::Result<SocketAddrV4> {
        let (ip, port) = field.split_once(':').ok_or(io::ErrorKind::InvalidData)?;
        let ip = u32::from_str_radix(ip, 16).map_err(io::Error::other)?;
        let port = u16::from_str_radix(port, 16).map_err(io::Error::other)?;
        Ok(SocketAddrV4::new(Ipv4Addr::from(ip.to_ne_bytes()), port))
    }

    fn scan(owner: Process, proto: Protocol, inodes: &HashSet<u64>, proof: Option<TcpPeerProof>) -> io::Result<(Vec<ListenerKey>, bool)> {
        let (table, listen_state) = match proto {
            Protocol::Tcp => ("tcp", "0A"),
            Protocol::Udp => ("udp", "07"),
            Protocol::Datagram => return Err(io::ErrorKind::InvalidInput.into()),
        };
        let rows = fs::read_to_string(format!("/proc/self/net/{table}"))?;
        let mut counts = HashMap::new();
        let mut candidates = Vec::new();
        let mut accepted = false;
        for row in rows.lines().skip(1) {
            let mut fields = row.split_whitespace();
            let local = fields.nth(1).ok_or(io::ErrorKind::InvalidData)?;
            let remote = fields.next().ok_or(io::ErrorKind::InvalidData)?;
            let state = fields.next().ok_or(io::ErrorKind::InvalidData)?;
            if state == listen_state && remote == "00000000:0000" {
                let local = endpoint(local)?;
                if !competes(*local.ip()) || local.port() == 0 { continue; }
                *counts.entry(local.port()).or_insert(0usize) += 1;
                let inode = inode(&mut fields)?;
                let key = ListenerKey { owner, proto, bind_addr: *local.ip(), port: local.port(), socket_token: token(owner, inode) };
                if key.eligible() && inodes.contains(&inode) { candidates.push(key); }
            } else if state == "01" && let Some(proof) = proof
                && endpoint(local)? == proof.server_addr && endpoint(remote)? == proof.client_addr
                && inodes.contains(&inode(&mut fields)?)
            { accepted = true; }
        }
        candidates.retain(|key| counts[&key.port] == 1);
        Ok((candidates, accepted))
    }

    fn inode(fields: &mut std::str::SplitWhitespace<'_>) -> io::Result<u64> {
        fields.nth(5).ok_or(io::ErrorKind::InvalidData)?.parse().map_err(io::Error::other)
    }

    pub(super) fn listeners(process: Process) -> io::Result<Vec<ListenerKey>> {
        if !same_netns(process.pid)? { return Ok(Vec::new()); }
        let inodes = socket_inodes(process)?;
        let (mut listeners, _) = scan(process, Protocol::Tcp, &inodes, None)?;
        listeners.extend(scan(process, Protocol::Udp, &inodes, None)?.0);
        Ok(listeners)
    }

    pub(super) fn verify_tcp_connection(expected: ListenerKey, proof: TcpPeerProof) -> io::Result<bool> {
        let inodes = socket_inodes(expected.owner)?;
        let (listeners, accepted) = scan(expected.owner, Protocol::Tcp, &inodes, Some(proof))?;
        if !listeners.contains(&expected) { return Err(denied()); }
        Ok(accepted)
    }
}

#[cfg(target_os = "macos")]
mod os {
    use super::*;
    use std::mem::{MaybeUninit, size_of};
    use std::mem::size_of_val;

    pub(super) fn process(pid: u32) -> Option<(Process, u32)> {
        let info = bsd_info(pid)?;
        let start = info.pbi_start_tvsec.checked_mul(1_000_000)?.checked_add(info.pbi_start_tvusec)?;
        Some((Process { pid, start }, info.pbi_ppid))
    }

    pub(super) fn pty_leader(pid: u32) -> Option<(Process, u32)> {
        const PROC_FLAG_CONTROLT: u32 = 0x80; // sys/proc_info.h
        let info = bsd_info(pid)?;
        if info.pbi_flags & PROC_FLAG_CONTROLT == 0 || info.e_tdev == u32::MAX
            || unsafe { libc::getsid(pid.try_into().ok()?) } != pid as i32
        {
            return None;
        }
        let start = info.pbi_start_tvsec.checked_mul(1_000_000)?.checked_add(info.pbi_start_tvusec)?;
        Some((Process { pid, start }, info.pbi_ppid))
    }

    fn bsd_info(pid: u32) -> Option<libc::proc_bsdinfo> {
        let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
        let size = size_of::<libc::proc_bsdinfo>() as i32;
        let n = unsafe { libc::proc_pidinfo(pid.try_into().ok()?, libc::PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), size) };
        if n != size { return None; }
        let info = unsafe { info.assume_init() };
        (info.pbi_pid == pid && info.pbi_status != 5).then_some(info) // SZOMB
    }

    pub(super) fn pids() -> io::Result<Vec<u32>> {
        let estimate = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        list(estimate, |buf, size| {
            let n = unsafe { libc::proc_listallpids(buf, size) };
            if n < 0 { Err(io::Error::last_os_error()) } else { Ok(n) }
        })
    }

    fn list<T: Copy + Default>(estimate: i32, read: impl Fn(*mut libc::c_void, i32) -> io::Result<i32>) -> io::Result<Vec<T>> {
        if estimate < 0 { return Err(io::Error::last_os_error()); }
        let mut entries = vec![T::default(); estimate as usize + 32];
        loop {
            let size: i32 = size_of_val(entries.as_slice()).try_into().map_err(io::Error::other)?;
            let n = read(entries.as_mut_ptr().cast(), size)?;
            if (n as usize) < entries.len() {
                entries.truncate(n as usize);
                return Ok(entries);
            }
            entries.resize(entries.len() * 2, T::default());
        }
    }

    fn fd_count(bytes: i32, capacity: i32) -> io::Result<i32> {
        let width = size_of::<libc::proc_fdinfo>() as i32;
        if bytes < 0 { return Err(io::Error::last_os_error()); }
        if bytes % width != 0 || (capacity != 0 && bytes > capacity) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(bytes / width)
    }

    #[test]
    fn fd_read_checks_raw_byte_count_before_dividing() {
        let width = size_of::<libc::proc_fdinfo>() as i32;
        assert!(fd_count(-1, width).is_err());
        assert_eq!(fd_count(width - 1, width).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(fd_count(width * 2, width).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(fd_count(width, width).unwrap(), 1);
    }

    pub(super) fn same_netns(_: u32) -> io::Result<bool> { Ok(true) }

    fn sockets(pid: u32) -> io::Result<Vec<Socket>> {
        let pid = pid as i32;
        let read = |buf, size| {
            // libproc can return zero on error or for an empty list.
            let bytes = unsafe {
                *libc::__error() = 0;
                libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, buf, size)
            };
            if bytes == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(0) { return Err(error); }
            }
            fd_count(bytes, size)
        };
        let estimate = read(std::ptr::null_mut(), 0)?;
        let fds: Vec<[u32; 2]> = list(estimate, read)?;
        let mut sockets = Vec::new();
        for [fd, kind] in fds {
            if kind == libc::PROX_FDTYPE_SOCKET as u32 && let Some(socket) = socket(pid, fd as i32)? {
                sockets.push(socket);
            }
        }
        Ok(sockets)
    }

    const PROC_PIDFDSOCKETINFO: i32 = 3;
    const TSI_S_LISTEN: i32 = 1;
    const TSI_S_ESTABLISHED: i32 = 4;

    struct Socket {
        id: (u64, u64), // soi_so, insi_gencnt
        proto: Protocol,
        local: SocketAddrV4,
        remote: SocketAddrV4,
        tcp_state: i32,
        reuse_port: bool,
    }

    impl Socket {
        fn tcp_listener(&self) -> bool {
            self.proto == Protocol::Tcp && self.tcp_state == TSI_S_LISTEN
        }

        fn listener(&self, owner: Process) -> Option<ListenerKey> {
            if self.reuse_port || !(self.tcp_listener() || self.proto == Protocol::Udp && self.remote.port() == 0) {
                return None;
            }
            let key = ListenerKey {
                owner, proto: self.proto, bind_addr: *self.local.ip(), port: self.local.port(),
                socket_token: token(owner, self.id),
            };
            key.eligible().then_some(key)
        }
    }

    fn socket(pid: i32, fd: i32) -> io::Result<Option<Socket>> {
        // sys/proc_info.h socket_fdinfo, size 792/alignment 8 and offsets checked
        // against the macOS 27.2 SDK for arm64 and x86_64.
        let mut aligned = [0u64; 99];
        let size = size_of_val(&aligned);
        let read = unsafe {
            *libc::__error() = 0;
            libc::proc_pidfdinfo(pid, fd, PROC_PIDFDSOCKETINFO, aligned.as_mut_ptr().cast(), size as i32)
        };
        if read <= 0 {
            let error = io::Error::last_os_error();
            // A listed FD can close or be reused by a non-socket.
            return match error.raw_os_error() {
                Some(libc::EBADF | libc::ENOTSOCK) => Ok(None),
                Some(0) => Err(io::ErrorKind::InvalidData.into()),
                _ => Err(error),
            };
        }
        if read != size as i32 { return Err(io::ErrorKind::InvalidData.into()); }
        let bytes = unsafe { std::slice::from_raw_parts(aligned.as_ptr().cast::<u8>(), size) };
        let int = |i| i32::from_ne_bytes(bytes[i..i+4].try_into().unwrap());
        let long = |i| u64::from_ne_bytes(bytes[i..i+8].try_into().unwrap());
        if int(184) != libc::AF_INET || bytes[288] != 1 { return Ok(None); }
        let proto = match (int(180), int(256)) {
            (libc::IPPROTO_TCP, 2) => Protocol::Tcp,
            (libc::IPPROTO_UDP, 1) => Protocol::Udp,
            _ => return Ok(None),
        };
        let endpoint = |addr, port| SocketAddrV4::new(
            Ipv4Addr::from(<[u8; 4]>::try_from(&bytes[addr..addr+4]).unwrap()),
            u16::from_be(int(port) as u16),
        );
        Ok(Some(Socket {
            id: (long(160), long(272)), proto,
            local: endpoint(324, 268), remote: endpoint(308, 264),
            tcp_state: int(344),
            reuse_port: i16::from_ne_bytes(bytes[188..190].try_into().unwrap()) & libc::SO_REUSEPORT as i16 != 0,
        }))
    }

    pub(super) fn listeners(process: Process) -> io::Result<Vec<ListenerKey>> {
        Ok(sockets(process.pid)?.iter().filter_map(|s| s.listener(process)).collect())
    }

    pub(super) fn verify_tcp_connection(expected: ListenerKey, proof: TcpPeerProof) -> io::Result<bool> {
        let owner = sockets(expected.owner.pid)?;
        let listener = owner.iter().find(|s| s.listener(expected.owner) == Some(expected)).ok_or_else(denied)?;
        let conflicts = |s: &Socket| s.id != listener.id && s.tcp_listener()
            && s.local.port() == expected.port && competes(*s.local.ip());
        if owner.iter().any(conflicts) { return Err(denied()); }
        for pid in pids()?.into_iter().filter(|&pid| pid != 0 && pid != expected.owner.pid) {
            match sockets(pid) {
                Ok(sockets) if sockets.iter().any(conflicts) => return Err(denied()),
                Ok(_) => {},
                // Cross-UID FDs are opaque; proof still requires the reverse tuple in the verified owner.
                Err(e) if matches!(e.raw_os_error(), Some(libc::EPERM | libc::EACCES | libc::ESRCH)) => {},
                Err(e) => return Err(e),
            }
        }
        // Sample the owner again after the system scan; do not return a stale match from before it.
        let owner = sockets(expected.owner.pid)?;
        if !owner.iter().any(|s| s.listener(expected.owner) == Some(expected)) || owner.iter().any(conflicts) {
            return Err(denied());
        }
        Ok(owner.iter().any(|s| s.proto == Protocol::Tcp && s.tcp_state == TSI_S_ESTABLISHED
            && !s.reuse_port && s.local == proof.server_addr && s.remote == proof.client_addr))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod os {
    use super::*;
    pub(super) fn process(_: u32) -> Option<(Process, u32)> { None }
    pub(super) fn pty_leader(_: u32) -> Option<(Process, u32)> { None }
    pub(super) fn pids() -> io::Result<Vec<u32>> { Err(io::ErrorKind::Unsupported.into()) }
    pub(super) fn listeners(_: Process) -> io::Result<Vec<ListenerKey>> { Err(io::ErrorKind::Unsupported.into()) }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::net::{SocketAddr, TcpListener, TcpStream};

    fn v4(addr: SocketAddr) -> SocketAddrV4 {
        let SocketAddr::V4(addr) = addr else { panic!("expected IPv4") };
        addr
    }

    #[test]
    fn tcp_proof_requires_owned_reverse_tuple_and_original_listener() {
        let root = identity(std::process::id()).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let server_addr = v4(listener.local_addr().unwrap());
        let expected = OsInspector.listeners(root).unwrap().into_iter()
            .find(|key| key.proto == Protocol::Tcp && key.port == server_addr.port()).unwrap();
        assert_eq!(expected.owner, root);
        let client = TcpStream::connect(server_addr).unwrap();
        let proof = TcpPeerProof { server_addr, client_addr: v4(client.local_addr().unwrap()) };
        let verify = |proof| OsInspector.verify_tcp_connection(root, expected, proof);
        assert!(!verify(proof).unwrap());
        let (accepted, _) = listener.accept().unwrap();
        assert!(verify(proof).unwrap());
        // Use a known different client tuple on this listener, still in the accept queue.
        let other = TcpStream::connect(server_addr).unwrap();
        let wrong = TcpPeerProof { client_addr: v4(other.local_addr().unwrap()), ..proof };
        assert!(!verify(wrong).unwrap());
        let stale_root = Process { start: root.start + 1, ..root };
        assert!(OsInspector.verify_tcp_connection(stale_root, expected, proof).is_err());
        let invalid = TcpPeerProof { client_addr: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0), ..proof };
        assert!(verify(invalid).is_err());
        drop(listener);
        assert!(verify(proof).is_err());
        drop(other);
        drop(client);
        drop(accepted);
        let replacement = TcpListener::bind(server_addr).unwrap();
        let client = TcpStream::connect(server_addr).unwrap();
        let _accepted = replacement.accept().unwrap();
        let replacement_proof = TcpPeerProof { client_addr: v4(client.local_addr().unwrap()), ..proof };
        assert!(verify(replacement_proof).is_err());
    }

    #[test]
    fn tcp_proof_rejects_wildcard_listener() {
        let root = identity(std::process::id()).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(!OsInspector.listeners(root).unwrap().iter().any(|key| key.proto == Protocol::Tcp && key.port == port));
        let expected = ListenerKey { owner: root, proto: Protocol::Tcp, bind_addr: Ipv4Addr::UNSPECIFIED, port, socket_token: 0 };
        let server_addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        let client = TcpStream::connect(server_addr).unwrap();
        let _accepted = listener.accept().unwrap();
        let proof = TcpPeerProof { server_addr, client_addr: v4(client.local_addr().unwrap()) };
        assert!(OsInspector.verify_tcp_connection(root, expected, proof).is_err());
    }
}
