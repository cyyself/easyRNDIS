//! RNDIS data packet (`REMOTE_NDIS_PACKET_MSG`) framing and unwrapping.

use crate::rndis::protocol::MSG_PACKET;

/// Size of the `REMOTE_NDIS_PACKET_MSG` header in bytes.
pub const PACKET_HEADER_LEN: usize = 44;

/// Standard `DataOffset` when the Ethernet frame immediately follows the 44-byte header.
pub const DATA_OFFSET_STANDARD: u32 = 36;

/// Minimum valid Ethernet frame length (14-byte header).
pub const MIN_ETH_FRAME_LEN: usize = 14;

/// Append a single Ethernet frame as an aligned `REMOTE_NDIS_PACKET_MSG` to a coalesced TX buffer.
/// `alignment` must be a power of 2 (from negotiated `PacketAlignmentFactor`, min 4).
/// Returns `false` if appending this frame would exceed `max_transfer_size` (leaving `out` unchanged).
pub fn append_tx_packet(
    eth_frame: &[u8],
    alignment: usize,
    max_transfer_size: usize,
    out: &mut Vec<u8>,
) -> bool {
    let align = alignment.next_power_of_two().max(4);
    let raw_msg_len = PACKET_HEADER_LEN + eth_frame.len();
    let aligned_msg_len = (raw_msg_len + (align - 1)) & !(align - 1);
    let new_len = out.len() + aligned_msg_len;
    // Reserve 1 byte of headroom in case finalize_tx_batch needs a 1-byte pad for max_packet_size.
    if max_transfer_size > 0 && new_len + 1 > max_transfer_size {
        return false;
    }

    out.extend_from_slice(&MSG_PACKET.to_le_bytes());
    out.extend_from_slice(&(aligned_msg_len as u32).to_le_bytes());
    out.extend_from_slice(&DATA_OFFSET_STANDARD.to_le_bytes());
    out.extend_from_slice(&(eth_frame.len() as u32).to_le_bytes());
    out.resize(out.len() + (PACKET_HEADER_LEN - 16), 0);
    out.extend_from_slice(eth_frame);
    let trail_pad = aligned_msg_len - raw_msg_len;
    if trail_pad > 0 {
        out.resize(out.len() + trail_pad, 0);
    }
    true
}

/// Finalize a TX buffer before submitting to USB Bulk OUT: if its length is an exact multiple
/// of `bulk_out_max_packet`, append a 1-byte zero pad (mirrors Linux `rndis_tx_fixup`).
pub fn finalize_tx_batch(bulk_out_max_packet: usize, out: &mut Vec<u8>) {
    if !out.is_empty() && bulk_out_max_packet > 0 && (out.len() % bulk_out_max_packet) == 0 {
        out.push(0);
    }
}

/// Encode a single Ethernet frame into a `REMOTE_NDIS_PACKET_MSG` inside `out`.
/// Returns `false` if the encoded transfer would exceed `max_transfer_size`.
pub fn encode_tx_packet(
    eth_frame: &[u8],
    bulk_out_max_packet: usize,
    max_transfer_size: usize,
    out: &mut Vec<u8>,
) -> bool {
    out.clear();
    let msg_len = PACKET_HEADER_LEN + eth_frame.len();
    let needs_pad = bulk_out_max_packet > 0 && (msg_len % bulk_out_max_packet) == 0;
    let total_len = msg_len + usize::from(needs_pad);
    if max_transfer_size > 0 && total_len > max_transfer_size {
        return false;
    }

    out.reserve(total_len);
    out.extend_from_slice(&MSG_PACKET.to_le_bytes());
    out.extend_from_slice(&(msg_len as u32).to_le_bytes());
    out.extend_from_slice(&DATA_OFFSET_STANDARD.to_le_bytes());
    out.extend_from_slice(&(eth_frame.len() as u32).to_le_bytes());
    out.resize(PACKET_HEADER_LEN, 0);
    out.extend_from_slice(eth_frame);

    if needs_pad {
        out.push(0);
    }
    true
}

/// Iterator over one or more coalesced `REMOTE_NDIS_PACKET_MSG` Ethernet frames
/// inside a single USB Bulk IN transfer buffer.
pub struct RxPacketIter<'a> {
    buf: &'a [u8],
}

impl<'a> RxPacketIter<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }
}

impl<'a> Iterator for RxPacketIter<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        while self.buf.len() >= PACKET_HEADER_LEN {
            let msg_type = u32::from_le_bytes(self.buf[0..4].try_into().unwrap());
            let msg_len = u32::from_le_bytes(self.buf[4..8].try_into().unwrap()) as usize;
            let data_offset = u32::from_le_bytes(self.buf[8..12].try_into().unwrap()) as usize;
            let data_len = u32::from_le_bytes(self.buf[12..16].try_into().unwrap()) as usize;

            if msg_type != MSG_PACKET || msg_len < PACKET_HEADER_LEN || msg_len > self.buf.len() {
                self.buf = &[];
                return None;
            }

            let payload_start = 8usize.checked_add(data_offset)?;
            let payload_end = payload_start.checked_add(data_len)?;

            let current = self.buf;
            self.buf = &self.buf[msg_len..];

            // Payload must start after the 44-byte header and fit inside msg_len.
            if payload_start < PACKET_HEADER_LEN
                || payload_end > msg_len
                || data_len < MIN_ETH_FRAME_LEN
            {
                continue;
            }

            return Some(&current[payload_start..payload_end]);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_and_decode_coalesced_packets() {
        let frame1 = [0xAAu8; 64];
        let frame2 = [0xBBu8; 100];

        let mut wire = Vec::new();
        let mut tmp = Vec::new();
        assert!(encode_tx_packet(&frame1, 512, 16384, &mut tmp));
        wire.extend_from_slice(&tmp);
        assert!(encode_tx_packet(&frame2, 512, 16384, &mut tmp));
        wire.extend_from_slice(&tmp);

        let decoded: Vec<&[u8]> = RxPacketIter::new(&wire).collect();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0], &frame1[..]);
        assert_eq!(decoded[1], &frame2[..]);
    }

    #[test]
    fn pads_exact_max_packet_multiple_and_enforces_limit() {
        let frame = [0x11u8; 468];
        let mut out = Vec::new();
        assert!(encode_tx_packet(&frame, 512, 16384, &mut out));
        assert_eq!(out.len(), 513);
        assert_eq!(out[512], 0);
        let decoded: Vec<&[u8]> = RxPacketIter::new(&out).collect();
        assert_eq!(decoded, vec![&frame[..]]);

        // Rejects frames exceeding device max_transfer_size.
        assert!(!encode_tx_packet(&frame, 512, 512, &mut out));
    }

    #[test]
    fn rejects_packet_overlapping_header() {
        let mut wire = vec![0u8; 64];
        wire[0..4].copy_from_slice(&MSG_PACKET.to_le_bytes());
        wire[4..8].copy_from_slice(&64u32.to_le_bytes());
        wire[8..12].copy_from_slice(&12u32.to_le_bytes()); // start = 20 < 44
        wire[12..16].copy_from_slice(&20u32.to_le_bytes());
        let decoded: Vec<&[u8]> = RxPacketIter::new(&wire).collect();
        assert!(decoded.is_empty());
    }
}
