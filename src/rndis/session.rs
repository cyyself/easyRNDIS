//! RNDIS control-channel session (EP0 encapsulated commands + keepalive).
//!
//! Matches both `MessageType` and `RequestId`, enforces bounded transaction deadlines,
//! and tracks host RX and device TX transfer limits separately.

use std::time::{Duration, Instant};

use nusb::Interface;
use nusb::transfer::{ControlIn, ControlOut, ControlType, Recipient, TransferError};
use tracing::{debug, info, warn};

use crate::error::{Error, Result};
use crate::rndis::packet::PACKET_HEADER_LEN;
use crate::rndis::protocol::{
    CONTROL_BUFFER_SIZE, DEFAULT_HOST_MAX_TRANSFER_SIZE, DEFAULT_PACKET_FILTER, MSG_INDICATE,
    MSG_INIT_C, MSG_KEEPALIVE, MSG_KEEPALIVE_C, MSG_QUERY_C, MSG_SET_C,
    OID_802_3_CURRENT_ADDRESS, OID_802_3_PERMANENT_ADDRESS, OID_GEN_CURRENT_PACKET_FILTER,
    OID_GEN_MAXIMUM_FRAME_SIZE, STATUS_MEDIA_CONNECT, STATUS_MEDIA_DISCONNECT, STATUS_SUCCESS,
    decode_init_complete, decode_query_complete, decode_set_complete, encode_halt, encode_init,
    encode_keepalive, encode_keepalive_complete, encode_query, encode_set, read_u32,
};

const USB_CDC_SEND_ENCAPSULATED_COMMAND: u8 = 0x00;
const USB_CDC_GET_ENCAPSULATED_RESPONSE: u8 = 0x01;

const CONTROL_TIMEOUT: Duration = Duration::from_millis(400);
const TRANSACT_DEADLINE: Duration = Duration::from_millis(1500);
const HALT_TIMEOUT: Duration = Duration::from_millis(250);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const ETH_HEADER_LEN: u32 = 14;

#[derive(Debug, Clone)]
pub struct NegotiatedSession {
    pub mac_address: Option<[u8; 6]>,
    pub mtu: u32,
    pub host_rx_max_transfer_size: u32,
    pub device_tx_max_transfer_size: u32,
    pub max_packets_per_transfer: u32,
    pub packet_alignment: usize,
}

pub struct RndisControl {
    control_if: Interface,
    control_if_num: u16,
    next_req_id: u32,
}

impl RndisControl {
    pub fn new(control_if: Interface, control_if_num: u8) -> Self {
        Self {
            control_if,
            control_if_num: u16::from(control_if_num),
            next_req_id: 1,
        }
    }

    fn next_request_id(&mut self) -> u32 {
        let id = self.next_req_id;
        self.next_req_id = self.next_req_id.wrapping_add(1).max(1);
        id
    }

    /// Perform the Linux-style RNDIS initialization handshake.
    pub async fn initialize(&mut self) -> Result<NegotiatedSession> {
        let req_id = self.next_request_id();
        let req = encode_init(req_id, DEFAULT_HOST_MAX_TRANSFER_SIZE);
        let reply = self.transact(&req, MSG_INIT_C, req_id).await?;
        let init_c = decode_init_complete(&reply)?;
        if init_c.status != STATUS_SUCCESS {
            return Err(Error::Rndis(format!(
                "INITIALIZE_CMPLT failed with status {:#010x}",
                init_c.status
            )));
        }
        info!(
            version = format_args!("{}.{}", init_c.major_version, init_c.minor_version),
            device_max_xfer = init_c.max_transfer_size,
            max_pkts = init_c.max_packets_per_transfer,
            "RNDIS initialized"
        );

        let mac_address = match self.query_mac(OID_802_3_PERMANENT_ADDRESS).await {
            Ok(Some(mac)) => Some(mac),
            _ => self.query_mac(OID_802_3_CURRENT_ADDRESS).await.ok().flatten(),
        };

        let queried_mtu = self
            .query_u32(OID_GEN_MAXIMUM_FRAME_SIZE)
            .await
            .ok()
            .filter(|&v| (576..=9000).contains(&v))
            .unwrap_or(1500);

        self.set_packet_filter(DEFAULT_PACKET_FILTER).await?;

        // Per [MS-RNDIS]: PacketAlignmentFactor is a power-of-2 exponent (2^factor, clamped to 1..=128).
        let packet_alignment = (1usize << init_c.packet_alignment_factor.min(7)).max(4);
        let device_tx_max = if init_c.max_transfer_size >= 64 {
            init_c.max_transfer_size
        } else {
            DEFAULT_HOST_MAX_TRANSFER_SIZE
        };
        // Account for 44-byte RNDIS header + 14-byte Ethernet header + alignment rounding + 1-byte ZLP pad.
        let overhead = PACKET_HEADER_LEN as u32 + ETH_HEADER_LEN + (packet_alignment as u32 - 1) + 1;
        if device_tx_max <= overhead + 68 {
            return Err(Error::Rndis(format!(
                "device MaxTransferSize ({device_tx_max}) too small for Ethernet"
            )));
        }
        let max_supported_mtu = device_tx_max - overhead;
        let mtu = queried_mtu.min(max_supported_mtu);

        Ok(NegotiatedSession {
            mac_address,
            mtu,
            host_rx_max_transfer_size: DEFAULT_HOST_MAX_TRANSFER_SIZE,
            device_tx_max_transfer_size: device_tx_max,
            max_packets_per_transfer: init_c.max_packets_per_transfer.max(1),
            packet_alignment,
        })
    }

    /// Send a host-initiated `KEEPALIVE_MSG` and verify `KEEPALIVE_CMPLT` with matching RequestId.
    pub async fn keepalive(&mut self) -> Result<()> {
        let req_id = self.next_request_id();
        let req = encode_keepalive(req_id);
        let reply = self.transact(&req, MSG_KEEPALIVE_C, req_id).await?;
        let status = read_u32(&reply, 12)?;
        if status != STATUS_SUCCESS {
            return Err(Error::Rndis(format!(
                "KEEPALIVE_CMPLT returned status {status:#010x}"
            )));
        }
        Ok(())
    }

    /// Best-effort `HALT_MSG` on shutdown with a short bounded timeout.
    pub async fn halt(&mut self) {
        let req_id = self.next_request_id();
        let req = encode_halt(req_id);
        let _ = self
            .control_if
            .control_out(
                ControlOut {
                    control_type: ControlType::Class,
                    recipient: Recipient::Interface,
                    request: USB_CDC_SEND_ENCAPSULATED_COMMAND,
                    value: 0,
                    index: self.control_if_num,
                    data: &req,
                },
                HALT_TIMEOUT,
            )
            .await;
    }

    async fn query_mac(&mut self, oid: u32) -> Result<Option<[u8; 6]>> {
        let req_id = self.next_request_id();
        let req = encode_query(req_id, oid, 48);
        let reply = self.transact(&req, MSG_QUERY_C, req_id).await?;
        let qc = decode_query_complete(&reply)?;
        if qc.status != STATUS_SUCCESS || qc.payload.len() < 6 {
            return Ok(None);
        }
        let mut mac = [0u8; 6];
        mac.copy_from_slice(&qc.payload[..6]);
        if mac == [0; 6] || (mac[0] & 1) != 0 {
            return Ok(None);
        }
        Ok(Some(mac))
    }

    async fn query_u32(&mut self, oid: u32) -> Result<u32> {
        let req_id = self.next_request_id();
        let req = encode_query(req_id, oid, 48);
        let reply = self.transact(&req, MSG_QUERY_C, req_id).await?;
        let qc = decode_query_complete(&reply)?;
        if qc.status != STATUS_SUCCESS || qc.payload.len() < 4 {
            return Err(Error::Rndis(format!("OID {oid:#010x} query failed")));
        }
        Ok(u32::from_le_bytes(qc.payload[..4].try_into().unwrap()))
    }

    async fn set_packet_filter(&mut self, filter: u32) -> Result<()> {
        let req_id = self.next_request_id();
        let req = encode_set(req_id, OID_GEN_CURRENT_PACKET_FILTER, &filter.to_le_bytes());
        let reply = self.transact(&req, MSG_SET_C, req_id).await?;
        let sc = decode_set_complete(&reply)?;
        if sc.status != STATUS_SUCCESS {
            return Err(Error::Rndis(format!(
                "SET packet filter {filter:#010x} failed: {:#010x}",
                sc.status
            )));
        }
        Ok(())
    }

    async fn send_encapsulated(&self, data: &[u8]) -> Result<()> {
        self.control_if
            .control_out(
                ControlOut {
                    control_type: ControlType::Class,
                    recipient: Recipient::Interface,
                    request: USB_CDC_SEND_ENCAPSULATED_COMMAND,
                    value: 0,
                    index: self.control_if_num,
                    data,
                },
                CONTROL_TIMEOUT,
            )
            .await
            .map_err(|e| Error::Usb(format!("SEND_ENCAPSULATED_COMMAND failed: {e}")))?;
        Ok(())
    }

    async fn get_encapsulated(&self) -> std::result::Result<Vec<u8>, TransferError> {
        self.control_if
            .control_in(
                ControlIn {
                    control_type: ControlType::Class,
                    recipient: Recipient::Interface,
                    request: USB_CDC_GET_ENCAPSULATED_RESPONSE,
                    value: 0,
                    index: self.control_if_num,
                    length: CONTROL_BUFFER_SIZE as u16,
                },
                CONTROL_TIMEOUT,
            )
            .await
    }

    async fn transact(
        &self,
        request: &[u8],
        expected_reply: u32,
        expected_req_id: u32,
    ) -> Result<Vec<u8>> {
        self.send_encapsulated(request).await?;
        let deadline = Instant::now() + TRANSACT_DEADLINE;

        while Instant::now() < deadline {
            let reply = match self.get_encapsulated().await {
                Ok(buf) => buf,
                Err(TransferError::Disconnected) | Err(TransferError::Cancelled) => {
                    return Err(Error::Usb("USB device disconnected during RNDIS control".into()));
                }
                Err(_) => {
                    tokio::time::sleep(POLL_INTERVAL).await;
                    continue;
                }
            };

            if reply.len() < 12 {
                tokio::time::sleep(POLL_INTERVAL).await;
                continue;
            }

            let msg_type = read_u32(&reply, 0)?;
            let reply_req_id = read_u32(&reply, 8)?;
            if msg_type == expected_reply && reply_req_id == expected_req_id {
                return Ok(reply);
            }

            match msg_type {
                MSG_INDICATE => {
                    let status = read_u32(&reply, 8).unwrap_or(0);
                    match status {
                        STATUS_MEDIA_CONNECT => info!("RNDIS media connected"),
                        STATUS_MEDIA_DISCONNECT => warn!("RNDIS media disconnected"),
                        other => debug!(status = format_args!("{other:#010x}"), "RNDIS indicate"),
                    }
                }
                MSG_KEEPALIVE => {
                    let resp = encode_keepalive_complete(reply_req_id, STATUS_SUCCESS);
                    let _ = self.send_encapsulated(&resp).await;
                }
                other => {
                    debug!(
                        msg_type = format_args!("{other:#010x}"),
                        reply_req_id,
                        expected = format_args!("{expected_reply:#010x}"),
                        expected_req_id,
                        "ignoring stale/unexpected RNDIS control message"
                    );
                }
            }
        }

        Err(Error::Rndis(format!(
            "timed out waiting for RNDIS reply {expected_reply:#010x} (req_id={expected_req_id})"
        )))
    }
}
