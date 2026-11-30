//! A compressed instruction travels as fragments: `id (8, big endian) || num (2, big endian,
//! top bit set on the last) || bytes`. Only the newest instruction is assembled: fragments of a
//! newer one start over, those of an older one (reordered, late) are dropped.

use crate::Error;

/// Fragment payload size. A datagram adds 38 bytes to it (fragment header, timestamps, nonce,
/// tag) and IPv6 and UDP 48 more: 1086 bytes, under IPv6's minimum MTU of 1280 with room for
/// extension headers and tunnels (VPNs, mobile networks), so nothing relies on fragmentation.
pub const MAX_FRAGMENT: usize = 1000;
/// What a datagram adds to a fragment's payload.
pub const OVERHEAD: usize = HEADER + 4 + 8 + 16;
const FINAL: u16 = 1 << 15;
const HEADER: usize = 10;
/// Maximum number of fragments per instruction (15-bit fragment index `0..32768`; bit 15 is `FINAL`).
pub const MAX_FRAGMENTS: usize = FINAL as usize;

/// `data` (an instruction, compressed) as fragments of instruction `id`, failing if the payload
/// exceeds [`MAX_FRAGMENTS`] fragments (which would overflow the 15-bit fragment index).
pub fn try_split(id: u64, data: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
    let chunks: Vec<&[u8]> = if data.is_empty() {
        vec![&[]]
    } else {
        data.chunks(MAX_FRAGMENT).collect()
    };
    if chunks.len() > MAX_FRAGMENTS {
        return Err(Error::Protocol(format!(
            "mosh instruction requires {} fragments, exceeding limit {MAX_FRAGMENTS}",
            chunks.len()
        )));
    }
    let last = chunks.len() - 1;
    Ok(chunks
        .into_iter()
        .enumerate()
        .map(|(i, chunk)| {
            let num = i as u16 | if i == last { FINAL } else { 0 };
            let mut f = Vec::with_capacity(HEADER + chunk.len());
            f.extend_from_slice(&id.to_be_bytes());
            f.extend_from_slice(&num.to_be_bytes());
            f.extend_from_slice(chunk);
            f
        })
        .collect())
}

/// `data` (an instruction, compressed) as fragments of instruction `id`.
pub fn split(id: u64, data: &[u8]) -> Vec<Vec<u8>> {
    try_split(id, data).expect("mosh instruction exceeds maximum fragment count")
}

#[derive(Default)]
pub struct Assembly {
    id: Option<u64>,
    last_completed_id: Option<u64>,
    parts: Vec<Option<Vec<u8>>>,
    /// How many parts there are, once the final one has come.
    total: Option<usize>,
    have: usize,
}

impl Assembly {
    /// Clears any partially assembled instruction while preserving `last_completed_id`.
    pub fn reset_partial(&mut self) {
        self.id = None;
        self.parts.clear();
        self.total = None;
        self.have = 0;
    }

    /// Adds a fragment; returns the whole instruction when this completed it.
    pub fn add(&mut self, fragment: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        if fragment.len() < HEADER {
            return Err(Error::Packet("fragment too short"));
        }
        let id = u64::from_be_bytes(fragment[..8].try_into().unwrap());
        let raw = u16::from_be_bytes([fragment[8], fragment[9]]);
        let (num, last) = ((raw & !FINAL) as usize, raw & FINAL != 0);
        if self.last_completed_id.is_some_and(|done| id <= done) {
            return Ok(None);
        }
        if self.id.is_some_and(|current| id < current) {
            return Ok(None);
        }
        if self.id != Some(id) {
            self.reset_partial();
            self.id = Some(id);
        }
        if self.parts.len() <= num {
            self.parts.resize(num + 1, None);
        }
        if self.parts[num].is_none() {
            self.parts[num] = Some(fragment[HEADER..].to_vec());
            self.have += 1;
        }
        if last {
            self.total = Some(num + 1);
        }
        if self.total == Some(self.have) && self.parts.len() == self.have {
            let whole = self.parts.drain(..).flatten().flatten().collect();
            self.last_completed_id = Some(id);
            self.reset_partial();
            return Ok(Some(whole));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn try_split_rejects_excess_fragments_and_accepts_max_boundary() {
        let too_big = vec![0u8; MAX_FRAGMENTS * MAX_FRAGMENT + 1];
        assert!(matches!(try_split(1, &too_big), Err(Error::Protocol(_))));

        let max_fit = vec![7u8; MAX_FRAGMENTS * MAX_FRAGMENT];
        let frags = try_split(1, &max_fit).unwrap();
        assert_eq!(frags.len(), MAX_FRAGMENTS);
        let last_hdr =
            u16::from_be_bytes([frags[MAX_FRAGMENTS - 1][8], frags[MAX_FRAGMENTS - 1][9]]);
        assert_eq!(last_hdr, ((MAX_FRAGMENTS - 1) as u16) | FINAL);
        let prev_hdr =
            u16::from_be_bytes([frags[MAX_FRAGMENTS - 2][8], frags[MAX_FRAGMENTS - 2][9]]);
        assert_eq!(prev_hdr & FINAL, 0);
    }

    #[test]
    fn assembly_drops_completed_and_older_instruction_ids_across_reset_partial() {
        let mut a = Assembly::default();
        // Even id == 0 must not replay after completion.
        let f0 = try_split(0, b"zero").unwrap();
        assert_eq!(a.add(&f0[0]).unwrap(), Some(b"zero".to_vec()));
        assert_eq!(a.add(&f0[0]).unwrap(), None);

        let f5 = try_split(5, b"five").unwrap();
        assert_eq!(a.add(&f5[0]).unwrap(), Some(b"five".to_vec()));
        assert_eq!(a.add(&f5[0]).unwrap(), None);
        assert_eq!(a.add(&f0[0]).unwrap(), None);

        // Start partial id == 7, then reset_partial (resocket): id <= 5 still rejected!
        let f7 = try_split(7, &[9u8; MAX_FRAGMENT + 1]).unwrap();
        assert_eq!(a.add(&f7[0]).unwrap(), None);
        a.reset_partial();
        assert_eq!(a.add(&f5[0]).unwrap(), None);
        assert_eq!(a.add(&f0[0]).unwrap(), None);
        // Fresh parts of id == 7 still assemble cleanly after reset_partial.
        assert_eq!(a.add(&f7[0]).unwrap(), None);
        assert_eq!(a.add(&f7[1]).unwrap(), Some(vec![9u8; MAX_FRAGMENT + 1]));
    }
}
