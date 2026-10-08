use std::fmt;
use std::num::NonZeroU32;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const UDS_BUFFER_BYTES: u32 = 256 * 1024;

pub const WAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

const OS_DEFAULT: &str = "os-default";

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum UdsBuffer {
    Bytes(NonZeroU32),
    OsDefault,
}

impl UdsBuffer {
    pub const PROFILE: UdsBuffer = match NonZeroU32::new(UDS_BUFFER_BYTES) {
        Some(n) => UdsBuffer::Bytes(n),
        None => UdsBuffer::OsDefault,
    };

    #[must_use]
    pub const fn requested(self) -> Option<u32> {
        match self {
            UdsBuffer::Bytes(n) => Some(n.get()),
            UdsBuffer::OsDefault => None,
        }
    }
}

impl Default for UdsBuffer {
    fn default() -> Self {
        Self::PROFILE
    }
}

impl fmt::Display for UdsBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UdsBuffer::Bytes(n) => write!(f, "{n}"),
            UdsBuffer::OsDefault => f.write_str(OS_DEFAULT),
        }
    }
}

impl Serialize for UdsBuffer {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            UdsBuffer::Bytes(n) => s.serialize_u32(n.get()),
            UdsBuffer::OsDefault => s.serialize_str(OS_DEFAULT),
        }
    }
}

struct UdsBufferVisitor;

impl Visitor<'_> for UdsBufferVisitor {
    type Value = UdsBuffer;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "a positive byte count that fits in 32 bits, or `{OS_DEFAULT}`"
        )
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<UdsBuffer, E> {
        u32::try_from(v)
            .ok()
            .and_then(NonZeroU32::new)
            .map(UdsBuffer::Bytes)
            .ok_or_else(|| E::invalid_value(de::Unexpected::Unsigned(v), &self))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<UdsBuffer, E> {
        u64::try_from(v)
            .map_err(|_| E::invalid_value(de::Unexpected::Signed(v), &self))
            .and_then(|u| self.visit_u64(u))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<UdsBuffer, E> {
        if v == OS_DEFAULT {
            Ok(UdsBuffer::OsDefault)
        } else {
            Err(E::invalid_value(de::Unexpected::Str(v), &self))
        }
    }
}

impl<'de> Deserialize<'de> for UdsBuffer {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(UdsBufferVisitor)
    }
}

crate::closed_vocabulary! {
    UdsRole {
        DaemonAccept => "uds-daemon-accept",
        ClientDial => "uds-client-dial",
        HolderAccept => "uds-holder-accept",
        HolderDial => "uds-holder-dial",
        BridgeDial => "uds-bridge-dial",
    }
}

crate::closed_vocabulary! {
    TcpRole {
        DaemonAccept => "tcp-daemon-accept",
        ClientDial => "tcp-client-dial",
        BridgeAccept => "tcp-bridge-accept",
        BridgeDial => "tcp-bridge-dial",
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SocketRole {
    Uds(UdsRole),
    Tcp(TcpRole),
}

impl SocketRole {
    pub const COUNT: usize = UdsRole::ALL.len() + TcpRole::ALL.len();

    #[must_use]
    pub fn all() -> Vec<SocketRole> {
        UdsRole::ALL
            .iter()
            .map(|r| SocketRole::Uds(*r))
            .chain(TcpRole::ALL.iter().map(|r| SocketRole::Tcp(*r)))
            .collect()
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            SocketRole::Uds(r) => r.name(),
            SocketRole::Tcp(r) => r.name(),
        }
    }

    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            SocketRole::Uds(r) => r.index(),
            SocketRole::Tcp(r) => UdsRole::ALL.len() + r.index(),
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        UdsRole::parse(s)
            .map(SocketRole::Uds)
            .or_else(|| TcpRole::parse(s).map(SocketRole::Tcp))
    }
}

#[derive(Debug)]
pub struct Profiled<S> {
    pub stream: S,
    pub refused: Option<std::io::Error>,
}

#[cfg(unix)]
pub use imp::{
    Listening, Waker, accept_tcp, accept_uds, connect_tcp, connect_uds, size_uds, uds_buffers,
};

#[cfg(unix)]
mod imp {
    use std::io;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};

    use nix::sys::socket::{getsockopt, setsockopt, sockopt};

    use super::{
        Profiled, SocketRole, TcpRole, UDS_BUFFER_BYTES, UdsBuffer, UdsRole, WAKE_TIMEOUT,
    };

    pub fn size_uds(stream: &UnixStream, buffer: UdsBuffer) -> io::Result<()> {
        let Some(bytes) = buffer.requested() else {
            return Ok(());
        };
        let bytes = usize::try_from(bytes).unwrap_or(usize::MAX);
        setsockopt(stream, sockopt::SndBuf, &bytes).map_err(io::Error::from)?;
        setsockopt(stream, sockopt::RcvBuf, &bytes).map_err(io::Error::from)
    }

    pub fn uds_buffers(stream: &UnixStream) -> io::Result<(usize, usize)> {
        Ok((
            getsockopt(stream, sockopt::SndBuf).map_err(io::Error::from)?,
            getsockopt(stream, sockopt::RcvBuf).map_err(io::Error::from)?,
        ))
    }

    fn profile_uds(stream: UnixStream, buffer: UdsBuffer, role: UdsRole) -> Profiled<UnixStream> {
        let refused = size_uds(&stream, buffer).err();
        record(SocketRole::Uds(role), || {
            uds_buffers(&stream).map_or(true, |(snd, rcv)| under_profile(snd) || under_profile(rcv))
        });
        Profiled { stream, refused }
    }

    fn under_profile(bytes: usize) -> bool {
        u32::try_from(bytes).is_ok_and(|b| b < UDS_BUFFER_BYTES)
    }

    #[cfg(feature = "bench-probes")]
    fn record(role: SocketRole, under: impl FnOnce() -> bool) {
        crate::probes::socket(role, under());
    }

    #[cfg(not(feature = "bench-probes"))]
    fn record(_: SocketRole, _: impl FnOnce() -> bool) {}

    fn nodelay(stream: &TcpStream) -> io::Result<()> {
        #[cfg(feature = "bench-probes")]
        if crate::probes::active(crate::probes::Fault::Nagle) {
            return Ok(());
        }
        stream.set_nodelay(true)
    }

    fn profile_tcp(stream: TcpStream, role: TcpRole) -> Profiled<TcpStream> {
        let refused = nodelay(&stream).err();
        record(SocketRole::Tcp(role), || !stream.nodelay().unwrap_or(false));
        Profiled { stream, refused }
    }

    pub fn connect_uds(
        path: &Path,
        buffer: UdsBuffer,
        role: UdsRole,
    ) -> io::Result<Profiled<UnixStream>> {
        UnixStream::connect(path).map(|s| profile_uds(s, buffer, role))
    }

    pub fn accept_uds(
        listener: &UnixListener,
        buffer: UdsBuffer,
        role: UdsRole,
    ) -> io::Result<Profiled<UnixStream>> {
        listener.accept().map(|(s, _)| profile_uds(s, buffer, role))
    }

    pub fn connect_tcp(addr: impl ToSocketAddrs, role: TcpRole) -> io::Result<Profiled<TcpStream>> {
        TcpStream::connect(addr).map(|s| profile_tcp(s, role))
    }

    pub fn accept_tcp(
        listener: &TcpListener,
        role: TcpRole,
    ) -> io::Result<(Profiled<TcpStream>, SocketAddr)> {
        listener
            .accept()
            .map(|(s, peer)| (profile_tcp(s, role), peer))
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Listening {
        Unix(PathBuf),
        Tcp(SocketAddr),
    }

    impl Listening {
        #[must_use]
        pub fn reachable(&self) -> Listening {
            match self {
                Listening::Unix(p) => Listening::Unix(p.clone()),
                Listening::Tcp(a) if a.ip().is_unspecified() => {
                    let ip = match a.ip() {
                        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
                        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
                    };
                    Listening::Tcp(SocketAddr::new(ip, a.port()))
                }
                Listening::Tcp(a) => Listening::Tcp(*a),
            }
        }

        pub fn wake(&self) -> io::Result<Waker> {
            match self.reachable() {
                Listening::Unix(p) => UnixStream::connect(p).map(Waker::Unix),
                Listening::Tcp(a) => TcpStream::connect_timeout(&a, WAKE_TIMEOUT).map(Waker::Tcp),
            }
        }
    }

    #[derive(Debug)]
    pub enum Waker {
        Unix(UnixStream),
        Tcp(TcpStream),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_profile_is_256_kib_and_os_default_requests_nothing() {
        assert_eq!(UdsBuffer::default().requested(), Some(262_144));
        assert_eq!(UdsBuffer::OsDefault.requested(), None);
    }

    #[test]
    fn a_buffer_reads_a_byte_count_or_os_default_and_refuses_the_rest() {
        let read = |s: &str| serde_json::from_str::<UdsBuffer>(s);
        assert_eq!(read("1048576").unwrap().requested(), Some(1_048_576));
        assert_eq!(read("\"os-default\"").unwrap(), UdsBuffer::OsDefault);
        for bad in ["0", "-4", "4294967296", "\"256KiB\"", "null", "1.5"] {
            assert!(read(bad).is_err(), "{bad} must be refused");
        }
        for b in [UdsBuffer::default(), UdsBuffer::OsDefault] {
            let text = serde_json::to_string(&b).unwrap();
            assert_eq!(read(&text).unwrap(), b);
        }
    }

    #[test]
    fn every_socket_role_has_one_unique_name_and_index() {
        let all = SocketRole::all();
        assert_eq!(all.len(), SocketRole::COUNT);
        let mut names = std::collections::BTreeSet::new();
        for (i, r) in all.iter().enumerate() {
            assert_eq!(r.index(), i);
            assert_eq!(SocketRole::parse(r.name()), Some(*r));
            assert!(names.insert(r.name()));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_profiled_uds_reads_at_least_the_profile_and_os_default_leaves_the_kernel_s() {
        let dir = std::env::temp_dir().join(format!("tt-sock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.sock");
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let fresh = std::os::unix::net::UnixStream::connect(&path).unwrap();
        let (kernel_snd, _) = uds_buffers(&fresh).unwrap();
        let dialed = connect_uds(&path, UdsBuffer::default(), UdsRole::ClientDial).unwrap();
        assert!(dialed.refused.is_none(), "{:?}", dialed.refused);
        let accepted = accept_uds(&listener, UdsBuffer::default(), UdsRole::DaemonAccept).unwrap();
        let _ = listener.accept().unwrap();
        for s in [&dialed.stream, &accepted.stream] {
            let (snd, rcv) = uds_buffers(s).unwrap();
            assert!(snd >= UDS_BUFFER_BYTES as usize, "SO_SNDBUF {snd}");
            assert!(rcv >= UDS_BUFFER_BYTES as usize, "SO_RCVBUF {rcv}");
        }
        let plain = connect_uds(&path, UdsBuffer::OsDefault, UdsRole::ClientDial).unwrap();
        assert_eq!(uds_buffers(&plain.stream).unwrap().0, kernel_snd);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn both_ends_of_a_tcp_profile_turn_nagle_off() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let dialed = connect_tcp(addr, TcpRole::ClientDial).unwrap();
        let (accepted, _) = accept_tcp(&listener, TcpRole::DaemonAccept).unwrap();
        assert!(dialed.stream.nodelay().unwrap());
        assert!(accepted.stream.nodelay().unwrap());
        let raw = std::net::TcpStream::connect(addr).unwrap();
        assert!(!raw.nodelay().unwrap(), "the kernel default keeps Nagle on");
    }

    #[cfg(unix)]
    #[test]
    fn waking_an_unspecified_tcp_listener_dials_loopback() {
        let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let l = Listening::Tcp(std::net::SocketAddr::from(([0, 0, 0, 0], port)));
        assert_eq!(
            l.reachable(),
            Listening::Tcp(std::net::SocketAddr::from(([127, 0, 0, 1], port)))
        );
        let waker = l.wake().unwrap();
        listener.accept().unwrap();
        drop(waker);
    }

    #[cfg(unix)]
    #[test]
    fn a_wake_that_cannot_connect_gives_up_within_its_timeout() {
        let t0 = std::time::Instant::now();
        let unroutable = Listening::Tcp(std::net::SocketAddr::from(([192, 0, 2, 1], 9)));
        assert!(unroutable.wake().is_err());
        assert!(
            t0.elapsed() < WAKE_TIMEOUT + std::time::Duration::from_millis(500),
            "{:?}",
            t0.elapsed()
        );
    }
}
