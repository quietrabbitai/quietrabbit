//! macOS: whose listening socket holds the sidecar's port (items.id=1074,
//! PROC-6). Reads the process list and each process's descriptors through
//! libproc (`libc`), and judges them.
//!
//! # What proves a port is the sidecar's
//!
//! Without root, another user's descriptors cannot be read, so "nothing
//! foreign seen" proves nothing. The proof is positive: the child holds a
//! LISTEN socket bound to exactly IPv4 `127.0.0.1:port`. An exact address
//! takes a connection before any wildcard, and a second exact bind needs
//! `SO_REUSEPORT` on both sockets (XNU `bsd/netinet/in_pcb.c`), so another
//! user's listener that cannot be seen cannot take the sidecar's connections.
//!
//! On top of that, any listener on the port that can be seen and is not one of
//! the child's sockets makes the port foreign, as on Linux and Windows.
//!
//! # Fail closed
//!
//! Nothing that could not be read in full is judged: a list that never fits its
//! buffer, a socket record of the wrong length, or a child whose descriptors
//! cannot be read all give `Unknown`. Another process that cannot be read
//! (another user's, or one that has just exited) is skipped, for the reason
//! above.
//!
//! A scan is not a snapshot: a descriptor closed between the list and its read
//! leaves the child only partly read. The sidecar opens and closes sockets
//! while it starts, so a scan that is not whole is made again, up to
//! [`SCAN_ATTEMPTS`] times. Only a whole scan is ever judged.
//!
//! The structs and the verdict build on every system so their tests run on
//! Linux; only the libproc calls are macOS.

// Off macOS only the tests use this module, and not all of it.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::io;
use std::mem::{offset_of, size_of};

use crate::ollama_sidecar::Listener;

// -- XNU bsd/sys/proc_info.h ------------------------------------------------
// `libc` has the process and descriptor list calls but not these structs.

const PROC_PIDFDSOCKETINFO: i32 = 3;
const SOCKINFO_TCP: i32 = 2;
const TSI_S_LISTEN: i32 = 1;
const TSI_S_ESTABLISHED: i32 = 4;
const INI_IPV4: u8 = 0x1;

#[repr(C)]
struct ProcFileInfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: i64,
    fi_type: i32,
    fi_guardflags: u32,
}

#[repr(C)]
struct VinfoStat {
    vst_dev: u32,
    vst_mode: u16,
    vst_nlink: u16,
    vst_ino: u64,
    vst_uid: u32,
    vst_gid: u32,
    /// atime, mtime, ctime and birthtime, each with its nanoseconds.
    vst_times: [i64; 8],
    vst_size: i64,
    vst_blocks: i64,
    vst_blksize: i32,
    vst_flags: u32,
    vst_gen: u32,
    vst_rdev: u32,
    vst_qspare: [i64; 2],
}

#[repr(C)]
struct SockbufInfo {
    sbi_cc: u32,
    sbi_hiwat: u32,
    sbi_mbcnt: u32,
    sbi_mbmax: u32,
    sbi_lowat: u32,
    sbi_flags: i16,
    sbi_timeo: i16,
}

#[repr(C)]
struct InSockInfo {
    insi_fport: i32,
    /// The port in network byte order, in the low 16 bits.
    insi_lport: i32,
    insi_gencnt: u64,
    insi_flags: u32,
    insi_flow: u32,
    insi_vflag: u8,
    insi_ip_ttl: u8,
    rfu_1: u32,
    /// `union { struct in4in6_addr; struct in6_addr; }`: 16 bytes, an IPv4
    /// address in the last four.
    insi_faddr: [u32; 4],
    insi_laddr: [u32; 4],
    in4_tos: u8,
    in6_hlim: u8,
    in6_cksum: i32,
    in6_ifindex: u16,
    in6_hops: i16,
}

#[repr(C)]
struct TcpSockInfo {
    tcpsi_ini: InSockInfo,
    tcpsi_state: i32,
    tcpsi_timer: [i32; 4],
    tcpsi_mss: i32,
    tcpsi_flags: u32,
    rfu_1: u32,
    tcpsi_tp: u64,
}

/// `soi_proto`, a union. Only the TCP member is read; `rest` pads it to the
/// largest one, `un_sockinfo` (528 bytes).
#[repr(C)]
struct SoiProto {
    tcp: TcpSockInfo,
    rest: [u8; 528 - size_of::<TcpSockInfo>()],
}

#[repr(C)]
struct SocketInfo {
    soi_stat: VinfoStat,
    /// The kernel's handle for the socket: the same in every process holding it.
    soi_so: u64,
    soi_pcb: u64,
    soi_type: i32,
    soi_protocol: i32,
    soi_family: i32,
    soi_options: i16,
    soi_linger: i16,
    soi_state: i16,
    soi_qlen: i16,
    soi_incqlen: i16,
    soi_qlimit: i16,
    soi_timeo: i16,
    soi_error: u16,
    soi_oobmark: u32,
    soi_rcv: SockbufInfo,
    soi_snd: SockbufInfo,
    soi_kind: i32,
    rfu_1: u32,
    soi_proto: SoiProto,
}

#[repr(C)]
struct SocketFdInfo {
    pfi: ProcFileInfo,
    psi: SocketInfo,
}

// The header's sizes and the offsets read below, checked at compile time.
const _: () = {
    assert!(size_of::<ProcFileInfo>() == 24);
    assert!(size_of::<VinfoStat>() == 136);
    assert!(size_of::<SockbufInfo>() == 24);
    assert!(size_of::<InSockInfo>() == 80);
    assert!(size_of::<TcpSockInfo>() == 120);
    assert!(size_of::<SocketInfo>() == 768);
    assert!(size_of::<SocketFdInfo>() == 792);
    assert!(offset_of!(SocketInfo, soi_so) == 136);
    assert!(offset_of!(SocketInfo, soi_kind) == 232);
    assert!(offset_of!(SocketInfo, soi_proto) == 240);
    assert!(offset_of!(InSockInfo, insi_fport) == 0);
    assert!(offset_of!(InSockInfo, insi_lport) == 4);
    assert!(offset_of!(InSockInfo, insi_faddr) == 32);
    assert!(offset_of!(InSockInfo, insi_vflag) == 24);
    assert!(offset_of!(InSockInfo, insi_laddr) == 48);
    assert!(offset_of!(TcpSockInfo, tcpsi_state) == 80);
};

// -- Judging ----------------------------------------------------------------

/// One TCP socket in LISTEN state on the port, as one process holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Listening {
    pid: u32,
    /// [`SocketInfo::soi_so`]; 0 identifies nothing.
    socket: u64,
    /// Bound to exactly IPv4 `127.0.0.1`.
    loopback_v4: bool,
}

/// The verdict on the listeners found on the port. `None` is a scan that could
/// not be read in full. A listener held by another process is the child's only
/// if it is a socket the child holds too (an inherited copy), which is what
/// matching inodes gives on Linux.
fn judge(child: u32, listeners: Option<&[Listening]>) -> Listener {
    let Some(listeners) = listeners else {
        return Listener::Unknown;
    };
    let is_childs = |l: &Listening| {
        l.pid == child
            || (l.socket != 0
                && listeners
                    .iter()
                    .any(|c| c.pid == child && c.socket == l.socket))
    };
    if !listeners.iter().all(is_childs) {
        return Listener::Foreign;
    }
    if listeners.iter().any(|l| l.pid == child && l.loopback_v4) {
        Listener::Child
    } else {
        Listener::Unknown
    }
}

/// How often a scan is made before its port counts as unreadable.
const SCAN_ATTEMPTS: u32 = 3;

/// [`judge`]s the first whole scan of at most [`SCAN_ATTEMPTS`]; `Unknown` if
/// none is. A whole scan is final, whatever it says.
fn verdict(child: u32, mut scan: impl FnMut() -> Option<Vec<Listening>>) -> Listener {
    let whole = (0..SCAN_ATTEMPTS).find_map(|_| scan());
    judge(child, whole.as_deref())
}

/// What one socket record says, if it is a TCP listener on `port`.
fn listening_on(info: &SocketInfo, pid: u32, port: u16) -> Option<Listening> {
    if info.soi_kind != SOCKINFO_TCP || info.soi_proto.tcp.tcpsi_state != TSI_S_LISTEN {
        return None;
    }
    let inet = &info.soi_proto.tcp.tcpsi_ini;
    if u16::from_be(inet.insi_lport as u16) != port {
        return None;
    }
    let address = inet.insi_laddr[3].to_ne_bytes();
    Some(Listening {
        pid,
        socket: info.soi_so,
        loopback_v4: inet.insi_vflag == INI_IPV4 && address == [127, 0, 0, 1],
    })
}

/// Whether a socket record is the server end of one IPv4 loopback connection:
/// established, local `127.0.0.1:server_port`, peer `127.0.0.1:client_port`
/// (items.id=1075).
fn server_end_of(info: &SocketInfo, server_port: u16, client_port: u16) -> bool {
    if info.soi_kind != SOCKINFO_TCP || info.soi_proto.tcp.tcpsi_state != TSI_S_ESTABLISHED {
        return false;
    }
    let inet = &info.soi_proto.tcp.tcpsi_ini;
    let loopback = [127, 0, 0, 1];
    inet.insi_vflag == INI_IPV4
        && u16::from_be(inet.insi_lport as u16) == server_port
        && u16::from_be(inet.insi_fport as u16) == client_port
        && inet.insi_laddr[3].to_ne_bytes() == loopback
        && inet.insi_faddr[3].to_ne_bytes() == loopback
}

/// What `proc_pidfdinfo` gave back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Record {
    /// A whole `socket_fdinfo`.
    Whole,
    /// The call failed and `errno` says there is nothing to read: the
    /// descriptor or its process is gone, or may not be read.
    Unreadable,
    /// Any other length or failure. The record layout cannot be trusted.
    Wrong,
}

fn record(written: i32, errno: Option<i32>) -> Record {
    if usize::try_from(written) == Ok(size_of::<SocketFdInfo>()) {
        return Record::Whole;
    }
    match errno {
        Some(libc::EBADF | libc::ENOTSOCK | libc::ESRCH | libc::EPERM) if written <= 0 => {
            Record::Unreadable
        }
        _ => Record::Wrong,
    }
}

/// The most entries a list is grown to before it counts as not fitting.
const LIST_LIMIT: usize = 1 << 20;

/// Reads a whole list: `call` fills the buffer and returns how many entries it
/// wrote. A full buffer may have been cut short, so it is doubled and read
/// again. `Ok(None)` if it never fits.
fn read_whole<T: Clone>(
    empty: T,
    first: usize,
    mut call: impl FnMut(&mut [T]) -> io::Result<usize>,
) -> io::Result<Option<Vec<T>>> {
    let mut capacity = first.clamp(1, LIST_LIMIT);
    loop {
        let mut buffer = vec![empty.clone(); capacity];
        let written = call(&mut buffer)?;
        if written < capacity {
            buffer.truncate(written);
            return Ok(Some(buffer));
        }
        if capacity >= LIST_LIMIT {
            return Ok(None);
        }
        capacity = (capacity * 2).min(LIST_LIMIT);
    }
}

// -- libproc ----------------------------------------------------------------

/// Whose listening socket holds `port`, with `child` the sidecar's pid.
#[cfg(target_os = "macos")]
pub(crate) fn listener_owner(port: u16, child: u32) -> Listener {
    verdict(child, || scan(port, child))
}

/// Every listener on `port` that can be seen. `None` if the scan is not whole.
#[cfg(target_os = "macos")]
fn scan(port: u16, child: u32) -> Option<Vec<Listening>> {
    let pids = read_whole(0 as libc::pid_t, 4096, |buffer| {
        let bytes = i32::try_from(std::mem::size_of_val(buffer)).unwrap_or(i32::MAX);
        // SAFETY: the buffer is `bytes` long; the call returns a count of pids.
        let count = unsafe { libc::proc_listallpids(buffer.as_mut_ptr().cast(), bytes) };
        usize::try_from(count)
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(io::Error::last_os_error)
    })
    .ok()??;

    let mut found = Vec::new();
    // The child must be read in full, whether or not the list holds it.
    add_listeners(child, port, true, &mut found)?;
    for pid in pids.into_iter().filter_map(|p| u32::try_from(p).ok()) {
        if pid != 0 && pid != child {
            add_listeners(pid, port, false, &mut found)?;
        }
    }
    Some(found)
}

/// The descriptors `c_pid` holds. `Ok(None)` if the list never fits.
#[cfg(target_os = "macos")]
fn descriptor_list(c_pid: libc::c_int) -> io::Result<Option<Vec<libc::proc_fdinfo>>> {
    let empty = libc::proc_fdinfo {
        proc_fd: 0,
        proc_fdtype: 0,
    };
    let entry = size_of::<libc::proc_fdinfo>();
    read_whole(empty, 256, |buffer| {
        let bytes = i32::try_from(std::mem::size_of_val(buffer)).unwrap_or(i32::MAX);
        // SAFETY: the buffer is `bytes` long; the call returns bytes written.
        let written = unsafe {
            libc::proc_pidinfo(
                c_pid,
                libc::PROC_PIDLISTFDS,
                0,
                buffer.as_mut_ptr().cast(),
                bytes,
            )
        };
        usize::try_from(written)
            .ok()
            .filter(|&n| n > 0)
            .map(|n| n / entry)
            .ok_or_else(io::Error::last_os_error)
    })
}

/// One socket descriptor's record: what the call wrote, its `errno`, and the
/// record itself.
#[cfg(target_os = "macos")]
fn socket_record(c_pid: libc::c_int, fd: i32) -> (i32, Option<i32>, SocketFdInfo) {
    // SAFETY: plain integers and byte arrays; all zeroes is a valid value.
    let mut info: SocketFdInfo = unsafe { std::mem::zeroed() };
    let bytes = size_of::<SocketFdInfo>() as libc::c_int;
    // SAFETY: `info` is `bytes` long.
    let written = unsafe {
        libc::proc_pidfdinfo(
            c_pid,
            fd,
            PROC_PIDFDSOCKETINFO,
            std::ptr::addr_of_mut!(info).cast(),
            bytes,
        )
    };
    (written, io::Error::last_os_error().raw_os_error(), info)
}

/// Whether `child` holds the server end of this loopback connection
/// (items.id=1075). Finding it is the whole proof, so a descriptor that closed
/// mid-scan is passed over, unlike in [`scan`]. Anything else is `Unknown`:
/// only the child is read, so a holder elsewhere is not named.
#[cfg(target_os = "macos")]
pub(crate) fn connection_owner(server_port: u16, client_port: u16, child: u32) -> Listener {
    let Ok(c_pid) = libc::c_int::try_from(child) else {
        return Listener::Unknown;
    };
    let Ok(Some(descriptors)) = descriptor_list(c_pid) else {
        return Listener::Unknown;
    };
    for fd in descriptors {
        if fd.proc_fdtype != libc::PROX_FDTYPE_SOCKET as u32 {
            continue;
        }
        let (written, errno, info) = socket_record(c_pid, fd.proc_fd);
        match record(written, errno) {
            Record::Whole if server_end_of(&info.psi, server_port, client_port) => {
                return Listener::Child;
            }
            Record::Whole | Record::Unreadable => {}
            Record::Wrong => return Listener::Unknown,
        }
    }
    Listener::Unknown
}

/// Adds the listeners on `port` that `pid` holds. `None` makes the whole scan
/// unknown; with `required` not set, a process that cannot be read adds nothing.
#[cfg(target_os = "macos")]
fn add_listeners(pid: u32, port: u16, required: bool, found: &mut Vec<Listening>) -> Option<()> {
    let skipped = if required { None } else { Some(()) };
    let Ok(c_pid) = libc::c_int::try_from(pid) else {
        return skipped;
    };
    let descriptors = match descriptor_list(c_pid) {
        Ok(Some(list)) => list,
        // Cut short: never skipped.
        Ok(None) => return None,
        Err(_) => return skipped,
    };

    for fd in descriptors {
        if fd.proc_fdtype != libc::PROX_FDTYPE_SOCKET as u32 {
            continue;
        }
        let (written, errno, info) = socket_record(c_pid, fd.proc_fd);
        match record(written, errno) {
            Record::Whole => found.extend(listening_on(&info.psi, pid, port)),
            Record::Unreadable if !required => {}
            Record::Unreadable | Record::Wrong => return None,
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHILD: u32 = 100;
    const OTHER: u32 = 200;

    fn held(pid: u32, socket: u64, loopback_v4: bool) -> Listening {
        Listening {
            pid,
            socket,
            loopback_v4,
        }
    }

    #[test]
    fn only_the_child_s_exact_loopback_listener_proves_the_port() {
        let exact = held(CHILD, 1, true);
        assert_eq!(judge(CHILD, Some(&[exact])), Listener::Child);
        let wildcard_only = held(CHILD, 1, false);
        assert_eq!(judge(CHILD, Some(&[wildcard_only])), Listener::Unknown);
        assert_eq!(judge(CHILD, Some(&[])), Listener::Unknown);
        assert_eq!(judge(CHILD, None), Listener::Unknown);
    }

    #[test]
    fn any_other_socket_on_the_port_is_foreign() {
        let exact = held(CHILD, 1, true);
        for foreign in [held(OTHER, 2, false), held(OTHER, 2, true)] {
            assert_eq!(judge(CHILD, Some(&[foreign])), Listener::Foreign);
            assert_eq!(judge(CHILD, Some(&[exact, foreign])), Listener::Foreign);
        }
    }

    #[test]
    fn an_inherited_copy_of_the_child_s_socket_is_the_child_s() {
        let exact = held(CHILD, 7, true);
        let copy = held(OTHER, 7, true);
        assert_eq!(judge(CHILD, Some(&[exact, copy])), Listener::Child);
        // Without the child's own hold on it, it is someone else's.
        assert_eq!(judge(CHILD, Some(&[copy])), Listener::Foreign);
        // A handle of 0 identifies nothing.
        let unnamed = [held(CHILD, 0, true), held(OTHER, 0, false)];
        assert_eq!(judge(CHILD, Some(&unnamed)), Listener::Foreign);
    }

    /// The verdict over scans that come out as `results` in turn, and how many
    /// were made.
    fn over(results: &[Option<Vec<Listening>>]) -> (Listener, usize) {
        let mut made = 0;
        let answer = verdict(CHILD, || {
            made += 1;
            results[made - 1].clone()
        });
        (answer, made)
    }

    #[test]
    fn a_scan_that_is_not_whole_is_made_again_a_bounded_number_of_times() {
        let exact = Some(vec![held(CHILD, 1, true)]);
        let foreign = Some(vec![held(OTHER, 2, false)]);
        assert_eq!(over(&[None, None, exact.clone()]), (Listener::Child, 3));
        assert_eq!(over(&[None, foreign]), (Listener::Foreign, 2));
        // One more would have succeeded, and is not made.
        let late = [None, None, None, exact.clone()];
        assert_eq!(over(&late), (Listener::Unknown, 3));
        // A whole scan is not asked again for a better answer.
        let nothing = Some(Vec::new());
        assert_eq!(over(&[nothing, exact]), (Listener::Unknown, 1));
    }

    #[test]
    fn only_the_server_end_of_this_very_connection_matches() {
        let mut good = listener_record(21434, [127, 0, 0, 1], INI_IPV4);
        good.psi.soi_proto.tcp.tcpsi_state = TSI_S_ESTABLISHED;
        let inet = &mut good.psi.soi_proto.tcp.tcpsi_ini;
        inet.insi_fport = i32::from(50000u16.to_be());
        inet.insi_faddr[3] = u32::from_ne_bytes([127, 0, 0, 1]);
        assert!(server_end_of(&good.psi, 21434, 50000));
        assert!(!server_end_of(&good.psi, 21434, 50001));
        assert!(!server_end_of(&good.psi, 21435, 50000));
        // The client's own end of the same connection.
        assert!(!server_end_of(&good.psi, 50000, 21434));
        good.psi.soi_proto.tcp.tcpsi_state = TSI_S_LISTEN;
        assert!(!server_end_of(&good.psi, 21434, 50000));
    }

    fn listener_record(port: u16, address: [u8; 4], vflag: u8) -> SocketFdInfo {
        // SAFETY: plain integers and byte arrays; all zeroes is a valid value.
        let mut info: SocketFdInfo = unsafe { std::mem::zeroed() };
        info.psi.soi_so = 9;
        info.psi.soi_kind = SOCKINFO_TCP;
        info.psi.soi_proto.tcp.tcpsi_state = TSI_S_LISTEN;
        let inet = &mut info.psi.soi_proto.tcp.tcpsi_ini;
        inet.insi_lport = i32::from(port.to_be());
        inet.insi_vflag = vflag;
        inet.insi_laddr[3] = u32::from_ne_bytes(address);
        info
    }

    #[test]
    fn a_record_counts_only_as_a_tcp_listener_on_the_port() {
        let good = listener_record(21434, [127, 0, 0, 1], INI_IPV4);
        assert_eq!(
            listening_on(&good.psi, CHILD, 21434),
            Some(held(CHILD, 9, true))
        );
        assert_eq!(listening_on(&good.psi, CHILD, 21435), None);

        let mut connected = listener_record(21434, [127, 0, 0, 1], INI_IPV4);
        connected.psi.soi_proto.tcp.tcpsi_state = 4;
        assert_eq!(listening_on(&connected.psi, CHILD, 21434), None);

        let mut not_tcp = listener_record(21434, [127, 0, 0, 1], INI_IPV4);
        not_tcp.psi.soi_kind = 1;
        assert_eq!(listening_on(&not_tcp.psi, CHILD, 21434), None);
    }

    #[test]
    fn only_ipv4_127_0_0_1_is_the_exact_address() {
        for (address, vflag) in [
            ([0, 0, 0, 0], INI_IPV4),
            ([127, 0, 0, 2], INI_IPV4),
            // `[::1]`, whose last four bytes are 0, 0, 0, 1.
            ([0, 0, 0, 1], 0x2),
            // IPv6, whatever its last four bytes, and a dual-stack socket.
            ([127, 0, 0, 1], 0x2),
            ([127, 0, 0, 1], 0x3),
        ] {
            let record = listener_record(21434, address, vflag);
            let found = listening_on(&record.psi, CHILD, 21434).expect("a listener");
            assert!(!found.loopback_v4, "{address:?} vflag {vflag}");
        }
    }

    #[test]
    fn a_record_of_any_other_length_is_wrong() {
        let whole = size_of::<SocketFdInfo>() as i32;
        assert_eq!(record(whole, None), Record::Whole);
        for written in [whole - 1, whole + 1, 1, 0, -1] {
            assert_eq!(record(written, None), Record::Wrong, "{written}");
        }
        // Only a failed call can be put down to the descriptor being gone.
        for errno in [libc::EBADF, libc::ENOTSOCK, libc::ESRCH, libc::EPERM] {
            assert_eq!(record(0, Some(errno)), Record::Unreadable);
            assert_eq!(record(-1, Some(errno)), Record::Unreadable);
            assert_eq!(record(whole - 1, Some(errno)), Record::Wrong);
        }
        // Too small a buffer: our layout is short.
        assert_eq!(record(0, Some(libc::ENOMEM)), Record::Wrong);
    }

    /// A stand-in list of `total` entries, cut to the buffer as libproc does.
    fn listing(total: usize) -> impl FnMut(&mut [u32]) -> io::Result<usize> {
        move |buffer| {
            let n = total.min(buffer.len());
            for (i, slot) in buffer[..n].iter_mut().enumerate() {
                *slot = i as u32;
            }
            Ok(n)
        }
    }

    #[test]
    fn a_full_buffer_is_grown_until_the_list_fits() {
        for total in [0, 3, 4, 5, 100] {
            let list = read_whole(0, 4, listing(total)).unwrap().unwrap();
            assert_eq!(list, (0..total as u32).collect::<Vec<_>>(), "{total}");
        }
    }

    #[test]
    fn a_list_that_never_fits_is_not_returned() {
        let endless = |buffer: &mut [u32]| Ok(buffer.len());
        assert_eq!(read_whole(0, 4, endless).unwrap(), None);
        let failing = |_: &mut [u32]| Err(io::Error::from_raw_os_error(libc::EPERM));
        assert!(read_whole(0, 4, failing).is_err());
    }
}

/// Real sockets, on macOS only: the libproc calls, the struct layout and the
/// XNU rules the verdict rests on. "The child" is this test process, or one it
/// starts.
#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsRawFd;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    /// Binds what it is told to, with `SO_REUSEADDR`, says `ok` or `refused`,
    /// and waits to be killed.
    const LISTENER: &str = r#"
import socket, sys, time
kind, port = sys.argv[1], int(sys.argv[2])
family = socket.AF_INET if kind in ("exact", "wildcard") else socket.AF_INET6
s = socket.socket(family, socket.SOCK_STREAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
if family == socket.AF_INET6:
    s.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0 if kind == "dual" else 1)
address = {"exact": "127.0.0.1", "wildcard": "0.0.0.0", "dual": "::", "loopback6": "::1"}[kind]
try:
    s.bind((address, port))
    s.listen()
    print("ok", flush=True)
except OSError:
    print("refused", flush=True)
time.sleep(60)
"#;

    struct Other(Child);

    impl Drop for Other {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn said(command: &mut Command) -> (Other, String) {
        let mut child = command.stdout(Stdio::piped()).spawn().expect("python3");
        let stdout = child.stdout.take().unwrap();
        let other = Other(child);
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).unwrap();
        (other, line.trim().to_string())
    }

    fn another(kind: &str, port: u16) -> (Other, String) {
        said(Command::new("python3").args(["-c", LISTENER, kind, &port.to_string()]))
    }

    fn exact() -> (TcpListener, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    fn me() -> u32 {
        std::process::id()
    }

    #[test]
    fn an_exact_listener_is_its_holder_s() {
        let (_listener, port) = exact();
        assert_eq!(listener_owner(port, me()), Listener::Child);
    }

    #[test]
    fn a_wildcard_listener_proves_nothing() {
        let listener = TcpListener::bind("0.0.0.0:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_eq!(listener_owner(port, me()), Listener::Unknown);
    }

    #[test]
    fn another_process_on_the_port_is_foreign() {
        for kind in ["wildcard", "dual", "loopback6"] {
            let (_listener, port) = exact();
            let (_other, answer) = another(kind, port);
            assert_eq!(answer, "ok", "{kind}");
            assert_eq!(listener_owner(port, me()), Listener::Foreign, "{kind}");
        }
    }

    #[test]
    fn a_second_exact_bind_is_refused() {
        let (_listener, port) = exact();
        let (_other, answer) = another("exact", port);
        assert_eq!(answer, "refused");
    }

    #[test]
    fn the_exact_listener_gets_the_connection_over_a_wildcard_one() {
        for kind in ["wildcard", "dual"] {
            let (listener, port) = exact();
            let (_other, answer) = another(kind, port);
            assert_eq!(answer, "ok", "{kind}");
            let _client = TcpStream::connect(("127.0.0.1", port)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while listener.accept().is_err() {
                assert!(Instant::now() < deadline, "{kind} took the connection");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    #[test]
    fn a_process_that_inherited_the_socket_is_not_foreign() {
        let (listener, port) = exact();
        let fd = listener.as_raw_fd();
        // Without close-on-exec the descriptor survives into the new program.
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "echo ok; exec sleep 60"]);
        // SAFETY: fcntl is async-signal-safe.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut command, move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let (_other, answer) = said(&mut command);
        assert_eq!(answer, "ok");
        assert_eq!(listener_owner(port, me()), Listener::Child);
    }
}
