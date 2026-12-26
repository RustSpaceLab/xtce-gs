//! CCSDS 911.1-B-4 SLE Return All Frames (RAF) client, CCSDS 732.1-B-2 USLP Space Packet
//! reassembly wrapper, and CCSDS 355.0-B-2 SDLS unwrap helper.
//!
//! This module bridges [`sle_core`], [`xtce_decode::uslp_frame`], and [`xtce_pus::sdls`] into
//! `xtce-gs-link` with hoisted reusable buffers and zero hot-path allocations in the crate's
//! own frame loop.

use std::net::SocketAddr;

pub use sle_core::{
    AuthConfig, DEFAULT_SERVICE_VERSION, FrameQuality, PeerAbortDiagnostic, RafNotification,
    RafPdu, RafRequestedFrameQuality, RafUserSession, ServiceInstanceId, SessionConfig, SleError,
    TmlConfig,
};
pub use xtce_decode::uslp_frame::{
    USLP_FECF_LEN, USLP_FHP_IDLE, USLP_FHP_NO_HEADER, USLP_MAX_MAP_ID, USLP_MAX_VCID,
    USLP_MIN_PRIMARY_HEADER_LEN, USLP_OCF_LEN, USLP_RULE_PACKETS_SPANNING_FRAMES, USLP_VERSION,
    UslpFrameConfig, UslpFrameError, UslpFrameHeader, UslpFrameReassembler, UslpTfdfHeader,
};
pub use xtce_pus::sdls::{
    SDLS_HEADER_LEN, SDLS_IV_LEN, SDLS_IV_SALT_LEN, SDLS_KEY_LEN, SDLS_OVERHEAD_LEN,
    SDLS_REPLAY_WINDOW_SIZE, SDLS_SEQ_LEN, SDLS_TAG_LEN, SdlsError, SdlsSecurityAssociation,
    SdlsSecurityHeader, SdlsServiceType,
};

use sle_core::CommonPdu;

/// Initial capacity for the hoisted reusable transfer-frame buffer inside [`SleRafReceiver`].
const DEFAULT_FRAME_BUF_CAPACITY: usize = 2048;

/// Errors produced by [`SleRafReceiver`].
#[derive(Debug, thiserror::Error)]
pub enum SleLinkError {
    /// Underlying SLE protocol, authentication, BER, TML, or TCP I/O error.
    #[error("{0}")]
    Sle(#[from] SleError),

    /// ISP-1 password bytes were not valid UTF-8 as required by [`AuthConfig::sha256`].
    #[error("SLE ISP-1 credential secret must be valid UTF-8")]
    InvalidCredentials,

    /// The remote SLE provider aborted the association.
    #[error("SLE peer abort: {0:?}")]
    PeerAbort(PeerAbortDiagnostic),
}

/// Configuration for connecting a [`SleRafReceiver`] to a CCSDS 911.1-B-4 RAF provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SleRafLinkConfig {
    /// Socket address of the remote SLE RAF provider.
    pub addr: SocketAddr,
    /// CCSDS SLE Service Instance Identifier (for example `"sagr=L10.spack=SP1.raf=onlc1"`).
    pub siid: String,
    /// Initiator (service-user) authority identifier sent in `BIND`.
    pub initiator_id: String,
    /// Responder port identifier sent in `BIND`.
    pub responder_id: String,
    /// Optional ISP-1 SHA-256 credentials as `(username, password_utf8_bytes)`.
    pub credentials: Option<(String, Vec<u8>)>,
    /// Requested frame quality filter passed to `RAF-START`.
    pub requested_quality: RafRequestedFrameQuality,
    /// SLE service version number (typically [`DEFAULT_SERVICE_VERSION`], `5`).
    pub version: u16,
}

/// Synchronous CCSDS 911.1-B-4 SLE Return All Frames (RAF) client session.
///
/// Wraps [`RafUserSession`] and hoists a reusable transfer-frame buffer so repeated calls to
/// [`Self::next_frame`] avoid per-frame output buffer reallocations on the hot path.
#[derive(Debug)]
pub struct SleRafReceiver {
    session: RafUserSession,
    requested_quality: RafRequestedFrameQuality,
    frame_buf: Vec<u8>,
    last_quality: Option<FrameQuality>,
}

impl SleRafReceiver {
    /// Connects to the configured RAF provider, performs the TML Context handshake, and
    /// completes `BIND`.
    ///
    /// # Errors
    ///
    /// Returns [`SleLinkError::InvalidCredentials`] if `config.credentials` contains a non-UTF-8
    /// secret, or [`SleLinkError::Sle`] if SIID validation, TCP connect, ISP-1 authentication, or
    /// `BIND` fails.
    pub fn connect(config: &SleRafLinkConfig) -> Result<Self, SleLinkError> {
        let service_instance_id = ServiceInstanceId::new(config.siid.clone())?;
        let auth = match &config.credentials {
            Some((username, secret)) => {
                let password =
                    std::str::from_utf8(secret).map_err(|_| SleLinkError::InvalidCredentials)?;
                Some(AuthConfig::sha256(username.clone(), password))
            }
            None => None,
        };
        let session_cfg = SessionConfig {
            local_id: config.initiator_id.clone(),
            responder_port_id: config.responder_id.clone(),
            service_instance_id,
            version: config.version,
            auth,
            tml: TmlConfig::default(),
        };
        let mut session = RafUserSession::connect(config.addr, session_cfg)?;
        let _negotiated_version = session.bind()?;
        Ok(Self {
            session,
            requested_quality: config.requested_quality,
            frame_buf: Vec::with_capacity(DEFAULT_FRAME_BUF_CAPACITY),
            last_quality: None,
        })
    }

    /// Sends `RAF-START` with the configured [`RafRequestedFrameQuality`] and waits for a
    /// positive `RAF-START-RETURN`.
    ///
    /// # Errors
    ///
    /// Returns [`SleLinkError::Sle`] if the provider rejects the start request, aborts, or the
    /// session is not in the `Ready` state.
    pub fn start(&mut self) -> Result<(), SleLinkError> {
        self.session.start(self.requested_quality)?;
        Ok(())
    }

    /// Receives the next transfer frame from the RAF provider into the internal reusable buffer.
    ///
    /// Status reports and non-terminal sync notifications are skipped. Returns `Ok(None)` when
    /// the provider sends [`RafNotification::EndOfData`]. Call [`Self::last_frame_quality`] to
    /// inspect the quality reported for the most recently returned frame.
    ///
    /// # Errors
    ///
    /// Returns [`SleLinkError::PeerAbort`] if the provider aborts the association, or
    /// [`SleLinkError::Sle`] on I/O, BER decoding, or state-machine errors.
    pub fn next_frame(&mut self) -> Result<Option<&[u8]>, SleLinkError> {
        loop {
            match self.session.recv_pdu()? {
                RafPdu::TransferData(td) => {
                    self.frame_buf.clear();
                    self.frame_buf.extend_from_slice(&td.data);
                    self.last_quality = Some(td.delivered_frame_quality);
                    return Ok(Some(self.frame_buf.as_slice()));
                }
                RafPdu::SyncNotify(notify)
                    if matches!(notify.notification, RafNotification::EndOfData) =>
                {
                    return Ok(None);
                }
                RafPdu::Common(CommonPdu::PeerAbort(abort)) => {
                    return Err(SleLinkError::PeerAbort(abort.diagnostic));
                }
                _ => {}
            }
        }
    }

    /// Returns the [`FrameQuality`] reported for the most recently delivered frame, if any.
    #[must_use]
    pub const fn last_frame_quality(&self) -> Option<FrameQuality> {
        self.last_quality
    }

    /// Sends `RAF-STOP` and drains any in-flight `TransferData` PDUs until `RAF-STOP-RETURN`.
    ///
    /// # Errors
    ///
    /// Returns [`SleLinkError::Sle`] if stopping fails or the session is aborted.
    pub fn stop(&mut self) -> Result<(), SleLinkError> {
        self.session.stop()?;
        Ok(())
    }

    /// Sends `UNBIND` and waits for `UNBIND-RETURN`.
    ///
    /// # Errors
    ///
    /// Returns [`SleLinkError::Sle`] if unbinding fails or the session is not in `Ready`.
    pub fn unbind(&mut self) -> Result<(), SleLinkError> {
        self.session.unbind()?;
        Ok(())
    }
}

/// Verifies and (for authenticated-encryption SAs) decrypts one CCSDS 355.0-B-2 SDLS-protected
/// frame into `out`, advancing the anti-replay window only after constant-time tag verification.
///
/// # Errors
///
/// Returns [`SdlsError`] if `secured` is too short, the SPI mismatches `sa`, the sequence number
/// fails the 64-frame replay window, `out` is too small, or tag verification fails.
pub fn unwrap_sdls_frame(
    sa: &mut SdlsSecurityAssociation,
    aad: &[u8],
    secured: &[u8],
    out: &mut [u8],
) -> Result<usize, SdlsError> {
    sa.process_security(aad, secured, out)
}

/// Stateful CCSDS 732.1-B-2 USLP Transfer Frame Space Packet stream wrapper around
/// [`UslpFrameReassembler`], matching the ergonomics of [`crate::tm_reassembly`].
#[derive(Debug)]
pub struct UslpFrameStream {
    reassembler: UslpFrameReassembler,
}

impl UslpFrameStream {
    /// Creates a new USLP frame stream reassembler with the given [`UslpFrameConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`UslpFrameError::InvalidVirtualChannel`] if `config.virtual_channel` exceeds `63`,
    /// or [`UslpFrameError::InvalidMapId`] if `config.map_id` exceeds `15`.
    pub fn new(config: UslpFrameConfig) -> Result<Self, UslpFrameError> {
        Ok(Self {
            reassembler: UslpFrameReassembler::new(config)?,
        })
    }

    /// Returns the [`UslpFrameConfig`] this stream was created with.
    #[must_use]
    pub const fn config(&self) -> UslpFrameConfig {
        self.reassembler.config()
    }

    /// Returns `true` if a partial Space Packet spanning frames is currently buffered.
    #[must_use]
    pub const fn has_partial_packet(&self) -> bool {
        self.reassembler.has_partial_packet()
    }

    /// Discards any buffered partial Space Packet state (for example after a link drop).
    pub fn reset(&mut self) {
        self.reassembler.reset();
    }

    /// Reassembles CCSDS 133.0-B-2 Space Packets from one USLP Transfer Frame, invoking
    /// `on_packet` for each complete non-idle packet.
    ///
    /// Complete packets wholly contained within `frame` are borrowed straight from `frame` with
    /// zero heap allocations; fragmented packets are reassembled in the bounded internal buffer.
    ///
    /// # Errors
    ///
    /// Returns [`UslpFrameError`] if the Primary Header, frame length, FECF, TFDF Header, or
    /// First Header Pointer fails CCSDS 732.1-B-2 validation.
    pub fn push_frame_with<F: FnMut(&[u8])>(
        &mut self,
        frame: &[u8],
        on_packet: F,
    ) -> Result<(), UslpFrameError> {
        self.reassembler.push_frame_with(frame, on_packet)
    }

    /// Walks consecutive fixed- or variable-length USLP Transfer Frames in `stream`, returning
    /// `(frames_processed, trailing_bytes)`.
    ///
    /// # Errors
    ///
    /// Returns [`UslpFrameError`] if any complete frame (or header prefix) fails validation.
    pub fn push_stream_with<F: FnMut(&[u8])>(
        &mut self,
        stream: &[u8],
        on_packet: F,
    ) -> Result<(usize, usize), UslpFrameError> {
        self.reassembler.push_stream_with(stream, on_packet)
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;

    use sle_core::transport::RafProviderSession;
    use xtce_decode::Decoder;
    use xtce_decode::tm_frame::crc16_ccitt;
    use xtce_model::XtceDb;

    use super::*;
    use crate::tm_reassembly::{TmFrameConfig, TmFrameReassembler, push_tm_frame_with};

    const TEST_XTCE_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<SpaceSystem xmlns="http://www.omg.org/spec/XTCE/20180204" name="SleLoopback">
  <TelemetryMetaData>
    <ParameterTypeSet>
      <IntegerParameterType name="U1">
        <IntegerDataEncoding sizeInBits="1" encoding="unsigned"/>
      </IntegerParameterType>
      <IntegerParameterType name="U2">
        <IntegerDataEncoding sizeInBits="2" encoding="unsigned"/>
      </IntegerParameterType>
      <IntegerParameterType name="U3">
        <IntegerDataEncoding sizeInBits="3" encoding="unsigned"/>
      </IntegerParameterType>
      <IntegerParameterType name="U8">
        <IntegerDataEncoding sizeInBits="8" encoding="unsigned"/>
      </IntegerParameterType>
      <IntegerParameterType name="U11">
        <IntegerDataEncoding sizeInBits="11" encoding="unsigned"/>
      </IntegerParameterType>
      <IntegerParameterType name="U14">
        <IntegerDataEncoding sizeInBits="14" encoding="unsigned"/>
      </IntegerParameterType>
      <IntegerParameterType name="U16">
        <IntegerDataEncoding sizeInBits="16" encoding="unsigned"/>
      </IntegerParameterType>
      <IntegerParameterType name="TEMP_T">
        <IntegerDataEncoding sizeInBits="16" encoding="unsigned">
          <DefaultCalibrator>
            <PolynomialCalibrator>
              <Term coefficient="-40.0" exponent="0"/>
              <Term coefficient="0.1" exponent="1"/>
            </PolynomialCalibrator>
          </DefaultCalibrator>
        </IntegerDataEncoding>
      </IntegerParameterType>
    </ParameterTypeSet>
    <ParameterSet>
      <Parameter name="VERSION" parameterTypeRef="U3"/>
      <Parameter name="TYPE" parameterTypeRef="U1"/>
      <Parameter name="SEC_HDR_FLAG" parameterTypeRef="U1"/>
      <Parameter name="PKT_APID" parameterTypeRef="U11"/>
      <Parameter name="SEQ_FLGS" parameterTypeRef="U2"/>
      <Parameter name="SEQ_CTR" parameterTypeRef="U14"/>
      <Parameter name="PKT_LEN" parameterTypeRef="U16"/>
      <Parameter name="TEMP" parameterTypeRef="TEMP_T"/>
      <Parameter name="STATUS" parameterTypeRef="U8"/>
    </ParameterSet>
    <ContainerSet>
      <SequenceContainer name="CCSDSPacket" abstract="true">
        <EntryList>
          <ParameterRefEntry parameterRef="VERSION"/>
          <ParameterRefEntry parameterRef="TYPE"/>
          <ParameterRefEntry parameterRef="SEC_HDR_FLAG"/>
          <ParameterRefEntry parameterRef="PKT_APID"/>
          <ParameterRefEntry parameterRef="SEQ_FLGS"/>
          <ParameterRefEntry parameterRef="SEQ_CTR"/>
          <ParameterRefEntry parameterRef="PKT_LEN"/>
        </EntryList>
      </SequenceContainer>
      <SequenceContainer name="HkPacket">
        <EntryList>
          <ParameterRefEntry parameterRef="TEMP"/>
          <ParameterRefEntry parameterRef="STATUS"/>
        </EntryList>
        <BaseContainer containerRef="CCSDSPacket">
          <RestrictionCriteria>
            <Comparison parameterRef="PKT_APID" value="66" useCalibratedValue="false"/>
          </RestrictionCriteria>
        </BaseContainer>
      </SequenceContainer>
    </ContainerSet>
  </TelemetryMetaData>
</SpaceSystem>"#;

    fn make_space_packet(apid: u16, seq: u16, payload: &[u8]) -> Vec<u8> {
        let mut pkt = Vec::with_capacity(6 + payload.len());
        pkt.extend_from_slice(&(apid & 0x07FF).to_be_bytes());
        pkt.extend_from_slice(&(0xC000 | (seq & 0x3FFF)).to_be_bytes());
        let length_field = (payload.len().saturating_sub(1)) as u16;
        pkt.extend_from_slice(&length_field.to_be_bytes());
        pkt.extend_from_slice(payload);
        pkt
    }

    fn build_tm_frame(scid: u16, vcid: u8, mcfc: u8, vcfc: u8, fhp: u16, data: &[u8]) -> Vec<u8> {
        let word0 = ((scid & 0x03FF) << 4) | (u16::from(vcid & 0x07) << 1);
        let word4 = 0x1800 | (fhp & 0x07FF);
        let mut frame = Vec::with_capacity(6 + data.len() + 2);
        frame.extend_from_slice(&word0.to_be_bytes());
        frame.push(mcfc);
        frame.push(vcfc);
        frame.extend_from_slice(&word4.to_be_bytes());
        frame.extend_from_slice(data);
        let crc = crc16_ccitt(&frame);
        frame.extend_from_slice(&crc.to_be_bytes());
        frame
    }

    #[allow(clippy::too_many_arguments)]
    fn build_uslp_frame(
        scid: u16,
        vcid: u8,
        map_id: u8,
        vcf_count_len: u8,
        vcf_count: u64,
        fhp: u16,
        tfdz: &[u8],
        append_fecf: bool,
    ) -> Vec<u8> {
        let hdr_len = USLP_MIN_PRIMARY_HEADER_LEN + usize::from(vcf_count_len);
        let total_len = hdr_len + 3 + tfdz.len() + if append_fecf { USLP_FECF_LEN } else { 0 };
        let frame_length_field = (total_len - 1) as u16;

        let word0 = (u32::from(USLP_VERSION) << 28)
            | (u32::from(scid) << 12)
            | (u32::from(vcid & USLP_MAX_VCID) << 5)
            | (u32::from(map_id & USLP_MAX_MAP_ID) << 1);

        let mut frame = Vec::with_capacity(total_len);
        frame.extend_from_slice(&word0.to_be_bytes());
        frame.extend_from_slice(&frame_length_field.to_be_bytes());
        frame.push(vcf_count_len & 0x07);
        let vcf_be = vcf_count.to_be_bytes();
        frame.extend_from_slice(&vcf_be[8 - usize::from(vcf_count_len)..]);

        // TFDF header: construction rule 0b000 + protocol_id 0b00000 + 16-bit FHP.
        frame.push(USLP_RULE_PACKETS_SPANNING_FRAMES << 5);
        frame.extend_from_slice(&fhp.to_be_bytes());
        frame.extend_from_slice(tfdz);

        if append_fecf {
            let crc = crc16_ccitt(&frame);
            frame.extend_from_slice(&crc.to_be_bytes());
        }
        frame
    }

    fn run_raf_provider(
        listener: &TcpListener,
        siid: String,
        username: &'static str,
        secret: &'static str,
        tx_frames: &[Vec<u8>; 4],
    ) {
        let (stream, _) = listener.accept().expect("accept RAF client");
        let provider_cfg = SessionConfig {
            local_id: "STATION-1".to_owned(),
            responder_port_id: "PORT1".to_owned(),
            service_instance_id: ServiceInstanceId::new(siid).expect("valid SIID"),
            version: DEFAULT_SERVICE_VERSION,
            auth: Some(AuthConfig::sha256(username, secret)),
            tml: TmlConfig::default(),
        };
        let mut provider =
            RafProviderSession::accept(stream, provider_cfg, "ANT-1").expect("provider accept");
        let _bind = provider.accept_bind().expect("provider accept_bind");

        let RafPdu::StartInvocation(start_inv) = provider.recv_pdu().expect("recv START") else {
            panic!("expected RAF-START invocation");
        };
        provider
            .accept_start(&start_inv)
            .expect("provider accept_start");

        let delivered = [
            provider
                .send_frame(&tx_frames[0], FrameQuality::Good)
                .expect("send f0"),
            provider
                .send_frame(&tx_frames[1], FrameQuality::Erred)
                .expect("send erred"),
            provider
                .send_frame(&tx_frames[2], FrameQuality::Good)
                .expect("send f1"),
            provider
                .send_frame(&tx_frames[3], FrameQuality::Good)
                .expect("send f2"),
        ];
        assert_eq!(delivered, [true, false, true, true]);

        let RafPdu::StopInvocation(stop_inv) = provider.recv_pdu().expect("recv STOP") else {
            panic!("expected RAF-STOP invocation");
        };
        provider
            .accept_stop(&stop_inv)
            .expect("provider accept_stop");

        let RafPdu::Common(CommonPdu::UnbindInvocation(_)) =
            provider.recv_pdu().expect("recv UNBIND")
        else {
            panic!("expected UNBIND invocation");
        };
        provider.accept_unbind().expect("provider accept_unbind");
    }

    #[test]
    fn loopback_raf_isp1_reassembles_tm_frames_and_decodes_xtce_packet() {
        let siid = "sagr=L10.spack=SP1.raf=onlc1".to_owned();
        let username = "gs-operator";
        let secret = "orbit-pass-2026";

        // Build two Space Packets matching the XTCE definition (APID 0x042 = 66).
        // Payload layout: TEMP (u16 BE) + STATUS (u8) + 7 trailing padding bytes = 10 bytes.
        // Total packet length = 16 bytes each.
        let mut hk0_payload = vec![0u8; 10];
        hk0_payload[..2].copy_from_slice(&650u16.to_be_bytes()); // -40.0 + 0.1 * 650 = 25.0
        hk0_payload[2] = 0xA5;
        let pkt0 = make_space_packet(0x042, 1, &hk0_payload);

        let mut hk1_payload = vec![0u8; 10];
        hk1_payload[..2].copy_from_slice(&525u16.to_be_bytes()); // -40.0 + 0.1 * 525 = 12.5
        hk1_payload[2] = 0x5A;
        let pkt1 = make_space_packet(0x042, 2, &hk1_payload);

        // Split across three fixed-length TM frames with 12-byte data fields:
        // Frame 0: pkt0[..12] (FHP = 0)
        // Frame 1: pkt0[12..16] + pkt1[..8] (FHP = 4)
        // Frame 2: pkt1[8..16] + 4 bytes idle header prefix (FHP = 8)
        let f0 = build_tm_frame(0x123, 1, 0, 0, 0, &pkt0[..12]);
        let mut df1 = Vec::with_capacity(12);
        df1.extend_from_slice(&pkt0[12..]);
        df1.extend_from_slice(&pkt1[..8]);
        let f1 = build_tm_frame(0x123, 1, 1, 1, 4, &df1);
        let mut df2 = Vec::with_capacity(12);
        df2.extend_from_slice(&pkt1[8..]);
        df2.extend_from_slice(&[0x07, 0xFF, 0xC0, 0x00]); // trailing partial idle header
        let f2 = build_tm_frame(0x123, 1, 2, 2, 8, &df2);
        let erred = build_tm_frame(0x123, 1, 3, 3, 0, &[0xEE; 12]);
        assert_eq!(f0.len(), f1.len());
        assert_eq!(f1.len(), f2.len());

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener local_addr");

        let provider_siid = siid.clone();
        let tx_frames = [f0, erred, f1, f2];
        let provider_handle = thread::spawn(move || {
            run_raf_provider(&listener, provider_siid, username, secret, &tx_frames);
        });

        let client_cfg = SleRafLinkConfig {
            addr,
            siid,
            initiator_id: "GS-USER".to_owned(),
            responder_id: "PORT1".to_owned(),
            credentials: Some((username.to_owned(), secret.as_bytes().to_vec())),
            requested_quality: RafRequestedFrameQuality::GoodFramesOnly,
            version: DEFAULT_SERVICE_VERSION,
        };

        let mut receiver = SleRafReceiver::connect(&client_cfg).expect("connect and bind");
        receiver.start().expect("start RAF");

        let mut reassembler = TmFrameReassembler::new(TmFrameConfig {
            frame_length: 20, // 6 header + 12 data + 2 FECF
            has_fecf: true,
            virtual_channel: Some(1),
        });
        let mut packets = Vec::new();
        for _ in 0..3 {
            let frame = receiver
                .next_frame()
                .expect("receive frame")
                .expect("expected transfer frame");
            push_tm_frame_with(&mut reassembler, frame, |pkt| packets.push(pkt.to_vec()))
                .expect("reassemble TM frame");
            assert_eq!(receiver.last_frame_quality(), Some(FrameQuality::Good));
        }

        receiver.stop().expect("stop RAF");
        receiver.unbind().expect("unbind RAF");
        provider_handle.join().expect("provider thread panicked");

        assert_eq!(packets, vec![pkt0, pkt1]);

        // Decode both reassembled CCSDS Space Packets against the XTCE XML definition.
        let db = XtceDb::from_xml(TEST_XTCE_XML).expect("parse XTCE XML");
        let decoder = Decoder::new(&db).expect("build XTCE decoder");

        let decoded0 = decoder.decode(&packets[0]).expect("decode packet 0");
        let temp0 = decoded0.get_by_name("TEMP").expect("TEMP in packet 0");
        let status0 = decoded0.get_by_name("STATUS").expect("STATUS in packet 0");
        assert_eq!(temp0.raw.as_i128(), Some(650));
        assert!((temp0.eng.as_f64().expect("TEMP eng f64") - 25.0).abs() < 1e-9);
        assert_eq!(status0.raw.as_i128(), Some(0xA5));

        let decoded1 = decoder.decode(&packets[1]).expect("decode packet 1");
        let temp1 = decoded1.get_by_name("TEMP").expect("TEMP in packet 1");
        let status1 = decoded1.get_by_name("STATUS").expect("STATUS in packet 1");
        assert_eq!(temp1.raw.as_i128(), Some(525));
        assert!((temp1.eng.as_f64().expect("TEMP eng f64") - 12.5).abs() < 1e-9);
        assert_eq!(status1.raw.as_i128(), Some(0x5A));
    }

    #[test]
    fn rejects_non_utf8_credentials() {
        let cfg = SleRafLinkConfig {
            addr: "127.0.0.1:1".parse().expect("valid SocketAddr"),
            siid: "sagr=L10.spack=SP1.raf=onlc1".to_owned(),
            initiator_id: "GS-USER".to_owned(),
            responder_id: "PORT1".to_owned(),
            credentials: Some(("gs-user".to_owned(), vec![0xFF, 0xFE])),
            requested_quality: RafRequestedFrameQuality::AllFrames,
            version: DEFAULT_SERVICE_VERSION,
        };
        assert!(matches!(
            SleRafReceiver::connect(&cfg),
            Err(SleLinkError::InvalidCredentials)
        ));
    }

    #[test]
    fn sdls_aes128_gcm_roundtrip_and_tamper_rejection() {
        let key = [
            0x2B, 0x7E, 0x15, 0x16, 0x28, 0xAE, 0xD2, 0xA6, 0xAB, 0xF7, 0x15, 0x88, 0x09, 0xCF,
            0x4F, 0x3C,
        ];
        let iv_salt = [0xDE, 0xAD, 0xBE, 0xEF];
        let aad = b"CCSDS-TM-HDR";
        let payload = b"telemetry-space-packet-payload-0123456789";

        let mut tx_sa = SdlsSecurityAssociation::new(
            0x0042,
            SdlsServiceType::AuthenticatedEncryption,
            key,
            iv_salt,
        );
        let mut rx_sa = SdlsSecurityAssociation::new(
            0x0042,
            SdlsServiceType::AuthenticatedEncryption,
            key,
            iv_salt,
        );

        let mut secured = vec![0u8; payload.len() + SDLS_OVERHEAD_LEN];
        let secured_len = tx_sa
            .apply_security(aad, payload, &mut secured)
            .expect("wrap SDLS frame");
        assert_eq!(secured_len, payload.len() + SDLS_OVERHEAD_LEN);
        assert_ne!(
            &secured[SDLS_HEADER_LEN..SDLS_HEADER_LEN + payload.len()],
            payload
        );

        let mut plain = vec![0u8; payload.len()];

        // Tampered ciphertext must fail authentication without updating replay state.
        let mut bad_ct = secured.clone();
        bad_ct[SDLS_HEADER_LEN] ^= 0x01;
        assert_eq!(
            unwrap_sdls_frame(&mut rx_sa, aad, &bad_ct, &mut plain),
            Err(SdlsError::AuthenticationFailed)
        );

        // Tampered AAD must fail authentication.
        assert_eq!(
            unwrap_sdls_frame(&mut rx_sa, b"CCSDS-TM-BAD", &secured, &mut plain),
            Err(SdlsError::AuthenticationFailed)
        );

        // Tampered tag must fail authentication.
        let mut bad_tag = secured.clone();
        bad_tag[secured_len - 1] ^= 0x80;
        assert_eq!(
            unwrap_sdls_frame(&mut rx_sa, aad, &bad_tag, &mut plain),
            Err(SdlsError::AuthenticationFailed)
        );
        assert_eq!(rx_sa.rx_highest_seq(), 0);

        // Authentic frame decrypts cleanly.
        let plain_len = unwrap_sdls_frame(&mut rx_sa, aad, &secured, &mut plain)
            .expect("unwrap valid SDLS frame");
        assert_eq!(&plain[..plain_len], payload);

        // Replaying the same frame is rejected.
        assert_eq!(
            unwrap_sdls_frame(&mut rx_sa, aad, &secured, &mut plain),
            Err(SdlsError::ReplayRejected {
                seq: 0,
                highest_seq: 0
            })
        );
    }

    #[test]
    fn uslp_stream_reassembles_fragmented_space_packet() {
        let long_pkt = make_space_packet(0x042, 7, &[0xAB; 24]); // 30 bytes
        let short_pkt = make_space_packet(0x042, 8, &[0x11, 0x22, 0x33, 0x44]); // 10 bytes

        // Frame 0 carries first 18 bytes of long_pkt (FHP = 0).
        // Ignored frame on VCID 6 must not corrupt the in-progress packet.
        // Frame 1 carries remaining 12 bytes of long_pkt + 10-byte short_pkt (FHP = 12).
        let frame0 = build_uslp_frame(0x1234, 5, 3, 2, 10, 0, &long_pkt[..18], true);
        let ignored = build_uslp_frame(0x1234, 6, 3, 2, 1, 0, &[0x99; 16], true);
        let mut tfdz1 = Vec::with_capacity(22);
        tfdz1.extend_from_slice(&long_pkt[18..]);
        tfdz1.extend_from_slice(&short_pkt);
        let frame1 = build_uslp_frame(0x1234, 5, 3, 2, 11, 12, &tfdz1, true);

        let mut stream = UslpFrameStream::new(UslpFrameConfig {
            insert_zone_length: 0,
            has_fecf: true,
            virtual_channel: Some(5),
            map_id: Some(3),
        })
        .expect("valid USLP config");

        let mut packets = Vec::new();
        stream
            .push_frame_with(&frame0, |pkt| packets.push(pkt.to_vec()))
            .expect("frame 0");
        assert!(stream.has_partial_packet());
        assert_eq!(packets.len(), 0);

        stream
            .push_frame_with(&ignored, |pkt| packets.push(pkt.to_vec()))
            .expect("ignored VC frame");
        assert!(stream.has_partial_packet());

        stream
            .push_frame_with(&frame1, |pkt| packets.push(pkt.to_vec()))
            .expect("frame 1");
        assert!(!stream.has_partial_packet());
        assert_eq!(packets, vec![long_pkt.clone(), short_pkt.clone()]);

        // Verify concatenated stream processing via push_stream_with.
        let mut raw_stream = Vec::with_capacity(frame0.len() + ignored.len() + frame1.len());
        raw_stream.extend_from_slice(&frame0);
        raw_stream.extend_from_slice(&ignored);
        raw_stream.extend_from_slice(&frame1);

        let mut stream_packets = Vec::new();
        let (frames_processed, trailing) = stream
            .push_stream_with(&raw_stream, |pkt| stream_packets.push(pkt.to_vec()))
            .expect("push_stream_with");
        assert_eq!(frames_processed, 3);
        assert_eq!(trailing, 0);
        assert_eq!(stream_packets, vec![long_pkt, short_pkt]);
    }
}
