//! One receive socket, one outbound socket bound to each selected IPv4 LAN.
//! Binding the source and IP_MULTICAST_IF avoids relying on a VPN default route.
use if_addrs::IfAddr;
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    collections::HashSet,
    io,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    time::{Duration, Instant},
};

const PORT: u16 = 47865;
const LOCAL_PORTS: std::ops::Range<u16> = PORT + 1..PORT + 33;
const MULTICAST: Ipv4Addr = Ipv4Addr::new(239, 255, 86, 55);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Lan {
    ip: Ipv4Addr,
    broadcast: Ipv4Addr,
}

fn select(addrs: impl IntoIterator<Item = (String, Ipv4Addr, u8)>) -> Vec<Lan> {
    let mut routes = Vec::new();
    for (name, ip, prefix) in addrs {
        let [a, b, _, _] = ip.octets();
        // Point-to-point and host routes have no subnet broadcast. The
        // benchmarking range is commonly assigned to transparent proxies.
        if !(1..=30).contains(&prefix)
            || matches!(a, 0 | 127 | 224..=255)
            || (a == 198 && matches!(b, 18 | 19))
            || (a == 100 && (64..=127).contains(&b))
        {
            continue;
        }
        let name = name.to_lowercase();
        let virtual_adapter = [
            "vpn",
            "wireguard",
            "wintun",
            "tailscale",
            "zerotier",
            "vmware",
            "virtualbox",
            "vethernet",
            "hyper-v",
            "docker",
            "utun",
            "虚拟",
        ]
        .iter()
        .any(|marker| name.contains(marker))
            || name.starts_with("tun")
            || name.starts_with("tap");
        let category = match (ip.is_private(), virtual_adapter, ip.is_link_local()) {
            (true, false, _) => 0,
            (true, true, _) => 1,
            (false, false, false) => 2,
            (false, false, true) => 3,
            _ => continue,
        };
        let mask = u32::MAX << (32 - prefix);
        let broadcast = Ipv4Addr::from(u32::from(ip) | !mask);
        if ip == broadcast || (u32::from(ip) & !mask) == 0 {
            continue;
        }
        let priority = match (a, b) {
            (192, 168) => 0,
            (10, _) => 1,
            _ => 2,
        };
        routes.push((category, priority, Lan { ip, broadcast }));
    }
    routes.sort_by_key(|(category, priority, lan)| (*category, *priority, lan.ip));
    let mut unique = HashSet::new();
    let best = routes.first().map(|r| r.0);
    routes
        .into_iter()
        .filter_map(|(category, _, lan)| {
            (Some(category) == best && unique.insert(lan.ip)).then_some(lan)
        })
        .collect()
}

fn sender(lan: Lan) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.bind(&SocketAddr::from((lan.ip, 0)).into())?;
    socket.set_broadcast(true)?;
    socket.set_multicast_ttl_v4(1)?;
    socket.set_multicast_if_v4(&lan.ip)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

pub(super) struct Discovery {
    pub(super) receiver: UdpSocket,
    outputs: Vec<(Lan, UdpSocket)>,
    last: Option<Instant>,
}

impl Discovery {
    pub(super) fn new(local_only: bool) -> io::Result<Self> {
        let receiver = if local_only {
            LOCAL_PORTS
                .into_iter()
                .find_map(|port| UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).ok())
                .ok_or_else(|| io::Error::new(io::ErrorKind::AddrInUse, "本机测试端口已占用"))?
        } else {
            let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
            socket.set_reuse_address(true)?;
            socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, PORT)).into())?;
            socket.into()
        };
        receiver.set_nonblocking(true)?;
        let mut this = Self {
            receiver,
            outputs: Vec::new(),
            last: None,
        };
        if !local_only {
            this.refresh();
        }
        Ok(this)
    }

    pub(super) fn primary(&self) -> Ipv4Addr {
        self.outputs
            .first()
            .map_or(Ipv4Addr::LOCALHOST, |(lan, _)| lan.ip)
    }

    fn refresh(&mut self) {
        self.last = Some(Instant::now());
        let Ok(interfaces) = if_addrs::get_if_addrs() else {
            return;
        };
        let routes = select(interfaces.into_iter().filter_map(|i| match i.addr {
            IfAddr::V4(addr) => Some((i.name, addr.ip, addr.prefixlen)),
            _ => None,
        }));
        if self.outputs.iter().map(|(lan, _)| lan).eq(routes.iter()) {
            return;
        }
        for (lan, _) in self.outputs.drain(..) {
            let _ = self.receiver.leave_multicast_v4(&MULTICAST, &lan.ip);
        }
        for lan in routes {
            if let Ok(socket) = sender(lan) {
                let _ = self.receiver.join_multicast_v4(&MULTICAST, &lan.ip);
                self.outputs.push((lan, socket));
            }
        }
    }

    pub(super) fn announce(&mut self, bytes: &[u8]) {
        let Some(last) = self.last else {
            for port in LOCAL_PORTS {
                let _ = self.receiver.send_to(bytes, (Ipv4Addr::LOCALHOST, port));
            }
            return;
        };
        if last.elapsed() >= Duration::from_secs(5) {
            self.refresh();
        }
        for (lan, socket) in &self.outputs {
            let _ = socket.send_to(bytes, (lan.broadcast, PORT));
            let _ = socket.send_to(bytes, (MULTICAST, PORT));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn addr(name: &str, ip: [u8; 4], prefix: u8) -> (String, Ipv4Addr, u8) {
        (name.to_string(), ip.into(), prefix)
    }

    #[test]
    fn physical_lans_win_over_tunnels_and_all_get_their_own_broadcast() {
        let plans = select([
            addr("Proxy", [198, 18, 2, 1], 16),
            addr("Wintun", [10, 8, 0, 2], 24),
            addr("vEthernet (WSL)", [172, 18, 1, 1], 20),
            addr("Wi-Fi", [192, 168, 5, 39], 24),
            addr("LAN", [10, 2, 18, 79], 20),
            addr("Ethernet", [172, 31, 5, 211], 25),
            addr("Ethernet", [172, 31, 5, 211], 25),
        ]);
        assert_eq!(plans.len(), 3);
        assert_eq!(plans[0].ip, Ipv4Addr::new(192, 168, 5, 39));
        assert_eq!(plans[0].broadcast, Ipv4Addr::new(192, 168, 5, 255));
        assert_eq!(plans[1].broadcast, Ipv4Addr::new(10, 2, 31, 255));
        assert_eq!(plans[2].broadcast, Ipv4Addr::new(172, 31, 5, 255));
    }

    #[test]
    fn loopback_host_routes_and_benchmark_adapters_are_never_lans() {
        let plans = select([
            addr("loopback", [127, 0, 0, 1], 8),
            addr("TUN", [198, 19, 1, 1], 24),
            addr("host", [10, 0, 0, 1], 32),
            addr("point-to-point", [192, 168, 9, 2], 31),
        ]);
        assert!(plans.is_empty());
        assert_eq!(select([addr("vEthernet", [10, 0, 1, 52], 24)]).len(), 1);
    }
}
