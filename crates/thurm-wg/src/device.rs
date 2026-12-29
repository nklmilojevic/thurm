use crate::config::{MAX_MTU, MIN_MTU};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::time::Instant;
use std::collections::VecDeque;

/// Maximum number of decrypted IP packets buffered awaiting `smoltcp` ingress.
pub const MAX_RX_QUEUE: usize = 256;

/// Maximum number of outbound IP packets buffered awaiting WireGuard encapsulation.
pub const MAX_TX_QUEUE: usize = 256;

/// Maximum packet size accepted into the tunnel interface.
pub const MAX_PACKET_BYTES: usize = 2048;

const MAX_BURST_SIZE: usize = 64;

/// Bounded in-memory IP device bridging `smoltcp` with `boringtun`.
pub struct WgDevice {
    rx_queue: VecDeque<Vec<u8>>,
    tx_queue: VecDeque<Vec<u8>>,
    mtu: usize,
}

impl WgDevice {
    /// Create a new bounded IP device with the given tunnel MTU (clamped to `MIN_MTU..=MAX_MTU`).
    pub fn new(mtu: u16) -> Self {
        Self {
            rx_queue: VecDeque::with_capacity(64),
            tx_queue: VecDeque::with_capacity(64),
            mtu: usize::from(mtu.clamp(MIN_MTU, MAX_MTU)),
        }
    }

    /// Enqueue a decrypted inbound IP packet for `smoltcp` to consume.
    /// Returns `false` if the packet is empty, oversized, or the RX queue is full.
    pub fn push_rx(&mut self, packet: Vec<u8>) -> bool {
        if packet.is_empty() || packet.len() > MAX_PACKET_BYTES {
            return false;
        }
        if self.rx_queue.len() >= MAX_RX_QUEUE {
            return false;
        }
        self.rx_queue.push_back(packet);
        true
    }

    /// Dequeue the next outbound IP packet emitted by `smoltcp`.
    pub fn pop_tx(&mut self) -> Option<Vec<u8>> {
        self.tx_queue.pop_front()
    }

    /// Return `true` if there are decrypted packets waiting for `smoltcp`.
    pub fn has_rx(&self) -> bool {
        !self.rx_queue.is_empty()
    }

    /// Return `true` if there are outbound packets waiting for WireGuard encapsulation.
    pub fn has_tx(&self) -> bool {
        !self.tx_queue.is_empty()
    }
}

pub struct WgRxToken(Vec<u8>);

impl RxToken for WgRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

pub struct WgTxToken<'a> {
    tx_queue: &'a mut VecDeque<Vec<u8>>,
    max_packet_bytes: usize,
}

impl<'a> TxToken for WgTxToken<'a> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = vec![0u8; len];
        let res = f(&mut buf);
        if len > 0 && len <= self.max_packet_bytes && self.tx_queue.len() < MAX_TX_QUEUE {
            self.tx_queue.push_back(buf);
        }
        res
    }
}

impl Device for WgDevice {
    type RxToken<'a> = WgRxToken;
    type TxToken<'a> = WgTxToken<'a>;

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        if self.tx_queue.len() >= MAX_TX_QUEUE {
            return None;
        }
        let pkt = self.rx_queue.pop_front()?;
        Some((
            WgRxToken(pkt),
            WgTxToken {
                tx_queue: &mut self.tx_queue,
                max_packet_bytes: MAX_PACKET_BYTES,
            },
        ))
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        if self.tx_queue.len() >= MAX_TX_QUEUE {
            return None;
        }
        Some(WgTxToken {
            tx_queue: &mut self.tx_queue,
            max_packet_bytes: MAX_PACKET_BYTES,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = self.mtu;
        caps.max_burst_size = Some(MAX_BURST_SIZE);
        caps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_rx_and_tx_bounds() {
        let mut dev = WgDevice::new(1280);
        assert!(!dev.push_rx(vec![]));
        assert!(!dev.push_rx(vec![0u8; MAX_PACKET_BYTES + 1]));

        for _ in 0..MAX_RX_QUEUE {
            assert!(dev.push_rx(vec![0x45; 20]));
        }
        assert!(!dev.push_rx(vec![0x45; 20]));
        assert!(dev.has_rx());

        for _ in 0..MAX_TX_QUEUE {
            let tok = dev.transmit(Instant::from_millis(0)).expect("tx slot");
            tok.consume(20, |buf| buf.fill(0x45));
        }
        assert!(dev.transmit(Instant::from_millis(0)).is_none());
        assert!(dev.receive(Instant::from_millis(0)).is_none());
        assert!(dev.has_tx());

        assert!(dev.pop_tx().is_some());
        assert!(dev.receive(Instant::from_millis(0)).is_some());
    }
}
