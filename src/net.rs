//! Clocks, network interfaces and sockets (Linux).

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::os::fd::AsRawFd;

/// DSCP as AES67 recommends: EF (46) for PTP events, AF41 (34) for media,
/// in the TOS byte.
pub const TOS_PTP: u32 = 46 << 2;
pub const TOS_MEDIA: u32 = 34 << 2;
/// Hops a flow and its announcement may travel: the audio network, and
/// routed ones beyond it where multicast routing is set up.
const TTL: u32 = 32;

// ---- Time ----

fn now(clock: libc::clockid_t) -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid clock id and a valid out pointer.
    unsafe { libc::clock_gettime(clock, &mut ts) };
    ts.tv_sec * 1_000_000_000 + ts.tv_nsec
}

/// The machine's monotonic clock, in nanoseconds: the local time of the
/// PTP model. Slewed by NTP like CLOCK_TAI (so at its rate), never stepped.
pub fn mono_now() -> i64 {
    now(libc::CLOCK_MONOTONIC)
}

/// CLOCK_TAI, in nanoseconds: MXL's clock.
pub fn tai_now() -> i64 {
    now(libc::CLOCK_TAI)
}

/// A kernel receive timestamp (wall clock) on the monotonic clock.
fn to_mono(realtime: i64) -> i64 {
    let (rt, mono) = (now(libc::CLOCK_REALTIME), mono_now());
    mono - (rt - realtime)
}

/// Sleep until `at` on `clock` (absolute, ns).
pub fn sleep_until(clock: libc::clockid_t, at: i64) {
    let ts = libc::timespec {
        tv_sec: at.div_euclid(1_000_000_000),
        tv_nsec: at.rem_euclid(1_000_000_000),
    };
    // SAFETY: a valid clock id and absolute time; interrupted sleeps retry.
    while unsafe { libc::clock_nanosleep(clock, libc::TIMER_ABSTIME, &ts, std::ptr::null_mut()) }
        == libc::EINTR
    {}
}

pub fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// Real-time priority for the calling thread (SCHED_FIFO 60), else a lower
/// nice value; `true` when real time was granted (CAP_SYS_NICE).
pub fn promote_to_realtime() -> bool {
    let param = libc::sched_param { sched_priority: 60 };
    // SAFETY: this thread, a valid policy and parameter.
    if unsafe { libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param) } == 0 {
        return true;
    }
    // SAFETY: lowers this thread's nice value; refused without privilege.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, -15) };
    false
}

pub fn fnv(text: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: a valid buffer and its length.
    if unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) } != 0 {
        return "lm-mxl-aes67".into();
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).to_string()
}

// ---- Interfaces ----

#[derive(Debug, Clone, serde::Serialize)]
pub struct Interface {
    pub name: String,
    pub address: Ipv4Addr,
    #[serde(skip)]
    pub mac: Option<[u8; 6]>,
}

/// Every interface with an IPv4 address but loopback.
pub fn interfaces() -> Vec<Interface> {
    all_interfaces()
        .into_iter()
        .filter(|i| !i.address.is_loopback())
        .collect()
}

fn all_interfaces() -> Vec<Interface> {
    let mut found = vec![];
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list`, freed below with freeifaddrs.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return found;
    }
    let mut at = list;
    while !at.is_null() {
        // SAFETY: a node of the list getifaddrs returned.
        let entry = unsafe { &*at };
        at = entry.ifa_next;
        if entry.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: a non-null sockaddr; its family says how to read it.
        let family = unsafe { (*entry.ifa_addr).sa_family };
        if i32::from(family) != libc::AF_INET {
            continue;
        }
        // SAFETY: AF_INET, so a sockaddr_in.
        let sin = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in) };
        let address = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
        // SAFETY: a NUL-terminated interface name.
        let name = unsafe { std::ffi::CStr::from_ptr(entry.ifa_name) }
            .to_string_lossy()
            .to_string();
        let mac = mac_of(&name);
        found.push(Interface { name, address, mac });
    }
    // SAFETY: the list getifaddrs returned, freed once.
    unsafe { libc::freeifaddrs(list) };
    found
}

fn mac_of(name: &str) -> Option<[u8; 6]> {
    let text = std::fs::read_to_string(format!("/sys/class/net/{name}/address")).ok()?;
    let bytes: Vec<u8> = text
        .trim()
        .split(':')
        .filter_map(|b| u8::from_str_radix(b, 16).ok())
        .collect();
    let mac: [u8; 6] = bytes.try_into().ok()?;
    (mac != [0; 6]).then_some(mac)
}

/// The interface the default route leaves by.
fn default_interface() -> Option<String> {
    let routes = std::fs::read_to_string("/proc/net/route").ok()?;
    routes.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        (fields.get(1) == Some(&"00000000")).then(|| fields[0].to_string())
    })
}

/// The interface named `name`, or the default route's; also by its address.
pub fn resolve(name: Option<&str>) -> Result<Interface, String> {
    let name = match name {
        Some(name) => name.to_string(),
        None => default_interface().ok_or(
            "this machine has no default route; set AES67_INTERFACE to the interface the audio network is on",
        )?,
    };
    all_interfaces()
        .into_iter()
        .find(|i| i.name == name || i.address.to_string() == name)
        .ok_or_else(|| format!("network interface {name:?} has no IPv4 address"))
}

// ---- Sockets ----

/// A socket bound to `port` that receives `group` on `iface`. With
/// `only_group` it is bound to the group, so it gets only its own stream when
/// several share a port (5004); without, it also gets unicast to the port
/// (PTP's hybrid mode answers delay requests so).
pub fn multicast_socket(
    group: Ipv4Addr,
    port: u16,
    iface: Ipv4Addr,
    tos: u32,
    only_group: bool,
) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.set_reuse_port(true)?;
    let bind = if only_group {
        group
    } else {
        Ipv4Addr::UNSPECIFIED
    };
    socket.bind(&SocketAddrV4::new(bind, port).into())?;
    // Only the groups this socket joins, not every group the host joined.
    let _ = socket.set_multicast_all_v4(false);
    socket.join_multicast_v4(&group, &iface)?;
    socket.set_multicast_if_v4(&iface)?;
    socket.set_multicast_ttl_v4(TTL)?;
    socket.set_multicast_loop_v4(true)?;
    let _ = socket.set_tos_v4(tos);
    // Room for a few hundred packets of 8 channels.
    let _ = socket.set_recv_buffer_size(1 << 20);
    Ok(socket.into())
}

/// A socket that sends multicast from `iface`.
pub fn send_socket(iface: Ipv4Addr, tos: u32) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.bind(&SocketAddrV4::new(iface, 0).into())?;
    socket.set_multicast_if_v4(&iface)?;
    socket.set_multicast_ttl_v4(TTL)?;
    socket.set_multicast_loop_v4(true)?;
    let _ = socket.set_tos_v4(tos);
    Ok(socket.into())
}

pub fn enable_timestamps(socket: &UdpSocket) {
    let on: libc::c_int = 1;
    // SAFETY: a valid socket and option.
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_TIMESTAMPNS,
            &on as *const _ as *const libc::c_void,
            std::mem::size_of_val(&on) as libc::socklen_t,
        );
    }
}

/// One datagram, without waiting, and the kernel's receive time on the
/// monotonic clock (now, when the kernel gave none).
pub fn recv_timestamped(socket: &UdpSocket, buf: &mut [u8]) -> Option<(usize, i64)> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    let mut control = [0u8; 128];
    // SAFETY: zeroed msghdr filled with valid pointers below.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = control.len() as _;
    // SAFETY: the buffers outlive the call.
    let n = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut msg, libc::MSG_DONTWAIT) };
    if n < 0 {
        return None;
    }
    let mut stamp = None;
    // SAFETY: walking the control messages recvmsg filled in.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_TIMESTAMPNS
            {
                let ts = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg) as *const libc::timespec);
                stamp = Some(ts.tv_sec * 1_000_000_000 + ts.tv_nsec);
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    Some((n as usize, stamp.map(to_mono).unwrap_or_else(mono_now)))
}

/// Which of `sockets` have data, waiting up to `timeout_ns`.
pub fn poll(sockets: &[&UdpSocket], timeout_ns: i64) -> Vec<bool> {
    let mut fds: Vec<libc::pollfd> = sockets
        .iter()
        .map(|s| libc::pollfd {
            fd: s.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let t = timeout_ns.max(0);
    let ts = libc::timespec {
        tv_sec: t / 1_000_000_000,
        tv_nsec: t % 1_000_000_000,
    };
    // SAFETY: a valid array of pollfds and a valid timeout.
    unsafe {
        libc::ppoll(
            fds.as_mut_ptr(),
            fds.len() as libc::nfds_t,
            &ts,
            std::ptr::null(),
        )
    };
    fds.iter().map(|f| f.revents & libc::POLLIN != 0).collect()
}
