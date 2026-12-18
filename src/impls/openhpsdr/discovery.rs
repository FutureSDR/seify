use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

use crate::{Args, Error};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Board {
    Hermes,
    Lite2,
}

pub(super) struct Radio {
    pub peer: SocketAddrV4,
    pub board: Board,
    pub serial: String,
    pub busy: bool,
    version: u8,
}

impl Radio {
    fn parse(peer: SocketAddrV4, data: &[u8]) -> Option<Self> {
        // Metis discovery replies are 60 bytes. In particular, ignore our own
        // 63-byte broadcast request and packets from unrelated UDP services.
        if data.len() != 60 || data[..2] != [0xef, 0xfe] || !matches!(data[2], 2 | 3) {
            return None;
        }
        let board = match data[10] {
            1 => Board::Hermes,
            // Both Lite generations use ID 6. V1 firmware predates version 40.
            6 if data[9] >= 40 => Board::Lite2,
            _ => return None,
        };
        let serial = data[3..9]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .join(":");
        Some(Self {
            peer,
            board,
            serial,
            busy: data[2] == 3,
            version: data[9],
        })
    }

    pub fn args(&self) -> Args {
        let mut args = Args::new();
        args.set("driver", "openhpsdr");
        args.set("protocol", "1");
        args.set("addr", self.peer.ip().to_string());
        args.set("port", self.peer.port().to_string());
        args.set("serial", &self.serial);
        args.set(
            "model",
            match self.board {
                Board::Hermes => "Hermes",
                Board::Lite2 => "Hermes-Lite 2",
            },
        );
        args.set("firmware", self.version.to_string());
        args.set("busy", self.busy.to_string());
        args
    }
}

// A limited broadcast often goes out over Wi-Fi while the radio is on a
// separate wired LAN. Include the directed broadcasts on active IPv4 links.
fn broadcasts() -> Vec<Ipv4Addr> {
    let mut targets = vec![Ipv4Addr::BROADCAST];
    for interface in if_addrs::get_if_addrs().unwrap_or_default() {
        if interface.is_loopback() || !interface.is_oper_up() || interface.is_p2p() {
            continue;
        }
        if let if_addrs::IfAddr::V4(v4) = interface.addr {
            if let Some(ip) = v4.broadcast {
                if !ip.is_unspecified() && !targets.contains(&ip) {
                    targets.push(ip);
                }
            }
        }
    }
    targets
}

pub(super) fn discover(args: &Args) -> Result<Vec<Radio>, Error> {
    if args.map().contains_key("protocol") && args.get::<u8>("protocol")? != 1 {
        return Err(Error::invalid_argument(
            "protocol",
            "only Protocol 1 is supported",
        ));
    }
    let port = if args.map().contains_key("port") {
        args.get::<u16>("port")?
    } else {
        1024
    };
    if port == 0 {
        return Err(Error::invalid_argument(
            "port",
            "expected a nonzero UDP port",
        ));
    }
    let unicast = if args.map().contains_key("addr") {
        Some(args.get::<Ipv4Addr>("addr")?)
    } else {
        None
    };
    let targets = unicast.map_or_else(broadcasts, |ip| vec![ip]);
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_broadcast(unicast.is_none())?;
    let mut request = [0; 63];
    request[..3].copy_from_slice(&[0xef, 0xfe, 2]);
    let mut replies = Vec::new();
    let mut data = [0; 2048];
    for _ in 0..3 {
        for &ip in &targets {
            if let Err(e) = socket.send_to(&request, (ip, port)) {
                if unicast.is_some() {
                    return Err(e.into());
                }
                log::debug!("OpenHPSDR discovery on {ip} failed: {e}");
            }
        }
        let deadline = Instant::now() + Duration::from_millis(100);
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            socket.set_read_timeout(Some(left.max(Duration::from_micros(1))))?;
            let (len, from) = match socket.recv_from(&mut data) {
                Ok(reply) => reply,
                Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => break,
                Err(e) => return Err(e.into()),
            };
            let SocketAddr::V4(peer) = from else { continue };
            if peer.port() != port || unicast.is_some_and(|ip| peer.ip() != &ip) {
                continue;
            }
            let Some(radio) = Radio::parse(peer, &data[..len]) else {
                continue;
            };
            if args
                .map()
                .get("serial")
                .is_some_and(|id| !radio.serial.eq_ignore_ascii_case(id))
                || replies.iter().any(|r: &Radio| r.serial == radio.serial)
            {
                continue;
            }
            replies.push(radio);
            if unicast.is_some() {
                return Ok(replies);
            }
        }
    }
    replies.sort_by_key(|r| (r.busy, r.peer));
    Ok(replies)
}
