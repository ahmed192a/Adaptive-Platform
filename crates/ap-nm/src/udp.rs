//! A UDP bus driver (`UdpNm`-style): every PDU is sent to a fixed list of peers.

use std::io;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};

use crate::{NmPdu, PDU_LEN};

/// One node's connection to a UDP bus.
#[derive(Debug)]
pub struct UdpBus {
    socket: UdpSocket,
    peers: Vec<SocketAddr>,
}

impl UdpBus {
    /// Binds `addr` and sends to `peers` (multicast group or unicast addresses).
    pub fn bind(addr: impl ToSocketAddrs, peers: Vec<SocketAddr>) -> io::Result<Self> {
        let socket = UdpSocket::bind(addr)?;
        socket.set_nonblocking(true)?;
        Ok(Self { socket, peers })
    }

    /// The bound address.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Sends `pdu` to every peer.
    pub fn send(&self, pdu: &NmPdu) -> io::Result<()> {
        let bytes = pdu.encode();
        for p in &self.peers {
            self.socket.send_to(&bytes, p)?;
        }
        Ok(())
    }

    /// Receives one PDU if one is waiting. Datagrams of the wrong size are skipped.
    pub fn try_recv(&self) -> io::Result<Option<NmPdu>> {
        let mut buf = [0u8; 64];
        loop {
            match self.socket.recv_from(&mut buf) {
                Ok((n, _)) if n == PDU_LEN => {
                    return Ok(NmPdu::decode(buf.get(..n).unwrap_or_default()).ok());
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn pdus_cross_a_loopback_bus() {
        let a = UdpBus::bind("127.0.0.1:0", vec![]).unwrap();
        let b = UdpBus::bind("127.0.0.1:0", vec![a.local_addr().unwrap()]).unwrap();
        let pdu = NmPdu {
            source: 2,
            repeat_message_request: true,
            partial_network_info: false,
            user_data: [9; 6],
        };
        b.send(&pdu).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let got = loop {
            if let Some(p) = a.try_recv().unwrap() {
                break p;
            }
            assert!(Instant::now() < deadline, "no PDU received");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(got, pdu);
        assert_eq!(a.try_recv().unwrap(), None);
    }
}
