#![allow(dead_code)]
//! RNDIS control message definitions and wire codec.
//!
//! Validates declared `MessageLength` and payload offsets strictly within message bounds.

use crate::error::{Error, Result};

// Message types
pub const MSG_PACKET: u32 = 0x0000_0001;
pub const MSG_INIT: u32 = 0x0000_0002;
pub const MSG_INIT_C: u32 = 0x8000_0002;
pub const MSG_HALT: u32 = 0x0000_0003;
pub const MSG_QUERY: u32 = 0x0000_0004;
pub const MSG_QUERY_C: u32 = 0x8000_0004;
pub const MSG_SET: u32 = 0x0000_0005;
pub const MSG_SET_C: u32 = 0x8000_0005;
pub const MSG_RESET: u32 = 0x0000_0006;
pub const MSG_RESET_C: u32 = 0x8000_0006;
pub const MSG_INDICATE: u32 = 0x0000_0007;
pub const MSG_KEEPALIVE: u32 = 0x0000_0008;
pub const MSG_KEEPALIVE_C: u32 = 0x8000_0008;

// Status codes
pub const STATUS_SUCCESS: u32 = 0x0000_0000;
pub const STATUS_MEDIA_CONNECT: u32 = 0x4001_000B;
pub const STATUS_MEDIA_DISCONNECT: u32 = 0x4001_000C;

// OIDs
pub const OID_GEN_MAXIMUM_FRAME_SIZE: u32 = 0x0001_0106;
pub const OID_GEN_CURRENT_PACKET_FILTER: u32 = 0x0001_010E;
pub const OID_802_3_PERMANENT_ADDRESS: u32 = 0x0101_0101;
pub const OID_802_3_CURRENT_ADDRESS: u32 = 0x0101_0102;

// Packet filter bits
pub const PACKET_TYPE_DIRECTED: u32 = 0x0000_0001;
pub const PACKET_TYPE_MULTICAST: u32 = 0x0000_0002;
pub const PACKET_TYPE_ALL_MULTICAST: u32 = 0x0000_0004;
pub const PACKET_TYPE_BROADCAST: u32 = 0x0000_0008;
pub const PACKET_TYPE_PROMISCUOUS: u32 = 0x0000_0020;

/// Default packet filter: directed + multicast + all-multicast + broadcast (enables IPv6 NDP).
pub const DEFAULT_PACKET_FILTER: u32 =
    PACKET_TYPE_DIRECTED | PACKET_TYPE_MULTICAST | PACKET_TYPE_ALL_MULTICAST | PACKET_TYPE_BROADCAST;

/// Standard RNDIS control buffer size (same as Linux `CONTROL_BUFFER_SIZE = 1025`).
pub const CONTROL_BUFFER_SIZE: usize = 1025;

/// Default host max transfer size requested in INITIALIZE_MSG (32 KiB for USB 3.0 coalescing).
pub const DEFAULT_HOST_MAX_TRANSFER_SIZE: u32 = 32 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct InitComplete {
    pub request_id: u32,
    pub status: u32,
    pub major_version: u32,
    pub minor_version: u32,
    pub max_packets_per_transfer: u32,
    pub max_transfer_size: u32,
    pub packet_alignment_factor: u32,
}

#[derive(Debug, Clone)]
pub struct QueryComplete {
    pub request_id: u32,
    pub status: u32,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
pub struct SetComplete {
    pub request_id: u32,
    pub status: u32,
}

#[inline]
fn put_u32(buf: &mut Vec<u8>, val: u32) {
    buf.extend_from_slice(&val.to_le_bytes());
}

#[inline]
pub fn read_u32(buf: &[u8], offset: usize) -> Result<u32> {
    let slice = buf
        .get(offset..offset + 4)
        .ok_or_else(|| Error::Rndis(format!("truncated RNDIS message at offset {offset}")))?;
    Ok(u32::from_le_bytes(slice.try_into().unwrap()))
}

fn validate_message_slice<'a>(
    buf: &'a [u8],
    expected_type: u32,
    min_len: usize,
    name: &str,
) -> Result<&'a [u8]> {
    if buf.len() < min_len {
        return Err(Error::Rndis(format!(
            "{name} too short: {} bytes (need >= {min_len})",
            buf.len()
        )));
    }
    let msg_type = read_u32(buf, 0)?;
    if msg_type != expected_type {
        return Err(Error::Rndis(format!(
            "expected {name} ({expected_type:#010x}), got {msg_type:#010x}"
        )));
    }
    let msg_len = read_u32(buf, 4)? as usize;
    if msg_len < min_len || msg_len > buf.len() {
        return Err(Error::Rndis(format!(
            "{name} invalid MessageLength {msg_len} (buf len {}, min {min_len})",
            buf.len()
        )));
    }
    Ok(&buf[..msg_len])
}

pub fn encode_init(request_id: u32, max_transfer_size: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(24);
    put_u32(&mut buf, MSG_INIT);
    put_u32(&mut buf, 24);
    put_u32(&mut buf, request_id);
    put_u32(&mut buf, 1);
    put_u32(&mut buf, 0);
    put_u32(&mut buf, max_transfer_size);
    buf
}

pub fn decode_init_complete(buf: &[u8]) -> Result<InitComplete> {
    let msg = validate_message_slice(buf, MSG_INIT_C, 52, "INITIALIZE_CMPLT")?;
    Ok(InitComplete {
        request_id: read_u32(msg, 8)?,
        status: read_u32(msg, 12)?,
        major_version: read_u32(msg, 16)?,
        minor_version: read_u32(msg, 20)?,
        max_packets_per_transfer: read_u32(msg, 32)?,
        max_transfer_size: read_u32(msg, 36)?,
        packet_alignment_factor: read_u32(msg, 40)?,
    })
}

pub fn encode_halt(request_id: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(12);
    put_u32(&mut buf, MSG_HALT);
    put_u32(&mut buf, 12);
    put_u32(&mut buf, request_id);
    buf
}

pub fn encode_query(request_id: u32, oid: u32, info_len: u32) -> Vec<u8> {
    let total_len = 28 + info_len as usize;
    let mut buf = Vec::with_capacity(total_len);
    put_u32(&mut buf, MSG_QUERY);
    put_u32(&mut buf, total_len as u32);
    put_u32(&mut buf, request_id);
    put_u32(&mut buf, oid);
    put_u32(&mut buf, info_len);
    put_u32(&mut buf, 20);
    put_u32(&mut buf, 0);
    buf.resize(total_len, 0);
    buf
}

pub fn decode_query_complete(buf: &[u8]) -> Result<QueryComplete> {
    let msg = validate_message_slice(buf, MSG_QUERY_C, 24, "QUERY_CMPLT")?;
    let request_id = read_u32(msg, 8)?;
    let status = read_u32(msg, 12)?;
    let info_len = read_u32(msg, 16)? as usize;
    let info_offset = read_u32(msg, 20)? as usize;

    let payload = if status == STATUS_SUCCESS && info_len > 0 {
        let start = 8usize
            .checked_add(info_offset)
            .ok_or_else(|| Error::Rndis("QUERY_CMPLT offset overflow".into()))?;
        if start < 24 {
            return Err(Error::Rndis(format!(
                "QUERY_CMPLT payload overlaps fixed header (start={start})"
            )));
        }
        let end = start
            .checked_add(info_len)
            .ok_or_else(|| Error::Rndis("QUERY_CMPLT length overflow".into()))?;
        msg.get(start..end)
            .ok_or_else(|| Error::Rndis("QUERY_CMPLT payload out of message bounds".into()))?
            .to_vec()
    } else {
        Vec::new()
    };

    Ok(QueryComplete {
        request_id,
        status,
        payload,
    })
}

pub fn encode_set(request_id: u32, oid: u32, payload: &[u8]) -> Vec<u8> {
    let total_len = 28 + payload.len();
    let mut buf = Vec::with_capacity(total_len);
    put_u32(&mut buf, MSG_SET);
    put_u32(&mut buf, total_len as u32);
    put_u32(&mut buf, request_id);
    put_u32(&mut buf, oid);
    put_u32(&mut buf, payload.len() as u32);
    put_u32(&mut buf, 20);
    put_u32(&mut buf, 0);
    buf.extend_from_slice(payload);
    buf
}

pub fn decode_set_complete(buf: &[u8]) -> Result<SetComplete> {
    let msg = validate_message_slice(buf, MSG_SET_C, 16, "SET_CMPLT")?;
    Ok(SetComplete {
        request_id: read_u32(msg, 8)?,
        status: read_u32(msg, 12)?,
    })
}

pub fn encode_keepalive(request_id: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(12);
    put_u32(&mut buf, MSG_KEEPALIVE);
    put_u32(&mut buf, 12);
    put_u32(&mut buf, request_id);
    buf
}

pub fn encode_keepalive_complete(request_id: u32, status: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(16);
    put_u32(&mut buf, MSG_KEEPALIVE_C);
    put_u32(&mut buf, 16);
    put_u32(&mut buf, request_id);
    put_u32(&mut buf, status);
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_init_and_set() {
        let init = encode_init(1, 16384);
        assert_eq!(init.len(), 24);
        assert_eq!(read_u32(&init, 0).unwrap(), MSG_INIT);
        assert_eq!(read_u32(&init, 8).unwrap(), 1);
        assert_eq!(read_u32(&init, 20).unwrap(), 16384);

        let set = encode_set(2, OID_GEN_CURRENT_PACKET_FILTER, &DEFAULT_PACKET_FILTER.to_le_bytes());
        assert_eq!(set.len(), 32);
        assert_eq!(read_u32(&set, 0).unwrap(), MSG_SET);
        assert_eq!(read_u32(&set, 28).unwrap(), DEFAULT_PACKET_FILTER);
    }

    #[test]
    fn rejects_invalid_query_payload_overlap() {
        let mut msg = Vec::new();
        put_u32(&mut msg, MSG_QUERY_C);
        put_u32(&mut msg, 28);
        put_u32(&mut msg, 5);
        put_u32(&mut msg, STATUS_SUCCESS);
        put_u32(&mut msg, 6);
        put_u32(&mut msg, 4); // start = 8 + 4 = 12 < 24 -> invalid!
        msg.resize(28, 0);
        assert!(decode_query_complete(&msg).is_err());
    }
}
