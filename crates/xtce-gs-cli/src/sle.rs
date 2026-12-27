//! CCSDS 911.1-B-4 SLE Return All Frames (RAF) client command (`xtce-gs sle raf`).
//!
//! Connects [`SleRafReceiver`] to a live RAF provider, reassembles fixed-length CCSDS 132.0-B-3
//! TM Transfer Frames with [`push_tm_frame_with`], decodes each extracted Space Packet against
//! an XTCE XML definition, and streams concise per-packet lines plus a final pass summary.
//!
//! All formatting buffers are hoisted outside the frame and packet loops to keep hot-path
//! processing free of repeated heap allocations.

use std::fmt::Write as _;
use std::io::Write;
use std::net::{SocketAddr, ToSocketAddrs};

use xtce_decode::{DecodedPacket, Decoder};
use xtce_gs_engine::EngineError;
use xtce_gs_link::LinkError;
use xtce_gs_link::sle::{DEFAULT_SERVICE_VERSION, SleRafLinkConfig, SleRafReceiver};
use xtce_gs_link::tm_reassembly::{TmFrameConfig, TmFrameReassembler, push_tm_frame_with};
use xtce_model::XtceDb;

use crate::CliError;
use crate::args::SleRafArgs;

/// Initial capacity for the hoisted per-packet output line buffer.
const LINE_BUF_CAPACITY: usize = 256;

/// Initial capacity for the hoisted error/diagnostic line buffer.
const ERR_BUF_CAPACITY: usize = 128;

/// Counters reported at the end of an `xtce-gs sle raf` pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SleRafSummary {
    /// Total transfer frames received from the SLE RAF provider.
    pub frames_received: u64,
    /// Total complete CCSDS Space Packets extracted from TM Transfer Frames.
    pub packets_extracted: u64,
    /// Total Space Packets successfully decoded against the XTCE definition.
    pub packets_decoded: u64,
    /// Total frame reassembly and packet decode errors encountered.
    pub errors: u64,
}

/// Resolves a `HOST:PORT` string into a [`SocketAddr`].
fn resolve_connect_addr(connect: &str) -> Result<SocketAddr, CliError> {
    let mut addrs = connect.to_socket_addrs().map_err(|error| {
        CliError::Link(LinkError::Config(format!(
            "invalid --connect address '{connect}': {error}"
        )))
    })?;
    addrs.next().ok_or_else(|| {
        CliError::Link(LinkError::Config(format!(
            "invalid --connect address '{connect}': no addresses resolved"
        )))
    })
}

/// Validates and converts [`SleRafArgs`] into a [`SleRafLinkConfig`].
fn build_sle_config(args: &SleRafArgs) -> Result<SleRafLinkConfig, CliError> {
    if args.frame_len == 0 {
        return Err(CliError::Link(LinkError::Config(
            "--frame-len must be greater than 0".to_owned(),
        )));
    }
    let credentials = match (&args.user, &args.pass) {
        (Some(user), Some(pass)) => Some((user.clone(), pass.as_bytes().to_vec())),
        (None, None) => None,
        _ => {
            return Err(CliError::Link(LinkError::Config(
                "--user and --pass must be supplied together".to_owned(),
            )));
        }
    };
    let addr = resolve_connect_addr(&args.connect)?;
    Ok(SleRafLinkConfig {
        addr,
        siid: args.siid.clone(),
        initiator_id: args.initiator.clone(),
        responder_id: args.responder.clone(),
        credentials,
        requested_quality: args.quality.into(),
        version: DEFAULT_SERVICE_VERSION,
    })
}

/// Runs `xtce-gs sle raf`, writing decoded packet lines and summary to stdout and diagnostics
/// to stderr.
///
/// # Errors
///
/// Returns [`CliError`] if argument validation, XTCE loading, SLE connection/authentication,
/// I/O, or clean `RAF-STOP`/`UNBIND` teardown fails.
pub fn run_raf(args: &SleRafArgs) -> Result<SleRafSummary, CliError> {
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    run_raf_with_output(args, &mut stdout, &mut stderr)
}

/// Runs `xtce-gs sle raf`, writing decoded packet lines and the final pass summary to `out`
/// and per-frame/per-packet error diagnostics to `err`.
///
/// # Errors
///
/// Returns [`CliError`] if argument validation, XTCE loading, SLE connection/authentication,
/// writing to `out`, or clean `RAF-STOP`/`UNBIND` teardown fails.
pub fn run_raf_with_output<W: Write, E: Write>(
    args: &SleRafArgs,
    out: &mut W,
    err: &mut E,
) -> Result<SleRafSummary, CliError> {
    let config = build_sle_config(args)?;
    let db = XtceDb::from_path(&args.xtce).map_err(EngineError::from)?;
    let decoder = Decoder::new(&db).map_err(EngineError::from)?;

    let mut receiver = SleRafReceiver::connect(&config)?;
    receiver.start()?;

    let mut reassembler = TmFrameReassembler::new(TmFrameConfig {
        frame_length: args.frame_len,
        has_fecf: args.has_fecf,
        virtual_channel: None,
    });

    let mut line = String::with_capacity(LINE_BUF_CAPACITY);
    let mut err_line = String::with_capacity(ERR_BUF_CAPACITY);
    let mut summary = SleRafSummary::default();
    let mut write_err: Option<std::io::Error> = None;

    let loop_result: Result<(), CliError> = 'pass: {
        loop {
            if args
                .limit
                .is_some_and(|max| summary.frames_received >= max as u64)
            {
                break 'pass Ok(());
            }
            let frame = match receiver.next_frame() {
                Ok(Some(frame)) => frame,
                Ok(None) => break 'pass Ok(()),
                Err(error) => break 'pass Err(CliError::Sle(error)),
            };
            summary.frames_received = summary.frames_received.saturating_add(1);
            let frame_index = summary.frames_received;

            let frame_result = push_tm_frame_with(&mut reassembler, frame, |pkt| {
                if write_err.is_some() {
                    return;
                }
                summary.packets_extracted = summary.packets_extracted.saturating_add(1);
                let apid = pkt
                    .get(..2)
                    .map_or(0, |h| u16::from_be_bytes([h[0] & 0x07, h[1]]));
                let seq = pkt
                    .get(2..4)
                    .map_or(0, |h| u16::from_be_bytes([h[0] & 0x3F, h[1]]));
                match decoder.decode(pkt) {
                    Ok(packet) => {
                        summary.packets_decoded = summary.packets_decoded.saturating_add(1);
                        format_packet_line(
                            &mut line,
                            &db,
                            frame_index,
                            summary.packets_decoded,
                            apid,
                            seq,
                            &packet,
                        );
                        if let Err(io_err) = out.write_all(line.as_bytes()) {
                            write_err = Some(io_err);
                        }
                    }
                    Err(decode_err) => {
                        summary.errors = summary.errors.saturating_add(1);
                        err_line.clear();
                        let _ = writeln!(
                            &mut err_line,
                            "sle raf: decode error frame={frame_index} apid=0x{apid:03x} seq={seq}: {decode_err}"
                        );
                        let _ = err.write_all(err_line.as_bytes());
                    }
                }
            });

            if let Some(io_err) = write_err.take() {
                break 'pass Err(CliError::Io(io_err));
            }
            if let Err(reassembly_err) = frame_result {
                summary.errors = summary.errors.saturating_add(1);
                err_line.clear();
                let _ = writeln!(
                    &mut err_line,
                    "sle raf: frame error frame={frame_index}: {reassembly_err}"
                );
                let _ = err.write_all(err_line.as_bytes());
            }
        }
    };

    // Always attempt graceful SLE RAF-STOP and UNBIND on exit, limit reached, or error.
    finish_session(&mut receiver, loop_result, &mut err_line, err)?;

    line.clear();
    let _ = writeln!(
        &mut line,
        "sle raf summary: frames_received={} packets_decoded={} errors={}",
        summary.frames_received, summary.packets_decoded, summary.errors
    );
    out.write_all(line.as_bytes())?;
    out.flush()?;
    let _ = err.flush();

    Ok(summary)
}

/// Attempts graceful `RAF-STOP` and `UNBIND`, preserving any earlier pass error as primary.
fn finish_session<E: Write>(
    receiver: &mut SleRafReceiver,
    loop_result: Result<(), CliError>,
    err_line: &mut String,
    err: &mut E,
) -> Result<(), CliError> {
    let stop_result = receiver.stop();
    let unbind_result = receiver.unbind();

    if let Err(error) = loop_result {
        if let Err(stop_err) = stop_result {
            err_line.clear();
            let _ = writeln!(&mut *err_line, "sle raf: stop warning: {stop_err}");
            let _ = err.write_all(err_line.as_bytes());
        }
        if let Err(unbind_err) = unbind_result {
            err_line.clear();
            let _ = writeln!(&mut *err_line, "sle raf: unbind warning: {unbind_err}");
            let _ = err.write_all(err_line.as_bytes());
        }
        let _ = err.flush();
        return Err(error);
    }

    stop_result?;
    unbind_result?;
    Ok(())
}

/// Formats one decoded packet into the hoisted `line` buffer without extra allocations.
fn format_packet_line(
    line: &mut String,
    db: &XtceDb,
    frame_index: u64,
    packet_index: u64,
    apid: u16,
    seq: u16,
    decoded: &DecodedPacket<'_, '_>,
) {
    line.clear();
    let container_name = db
        .container(decoded.container())
        .map_or("?", |container| db.name(container.name));
    let _ = write!(
        line,
        "pkt={packet_index} frame={frame_index} apid=0x{apid:03x} seq={seq} container={container_name}"
    );
    for value in decoded.values() {
        let Some(param) = db.parameter(value.parameter) else {
            continue;
        };
        let _ = write!(line, " {}={}", db.name(param.name), value.eng);
    }
    line.push('\n');
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::thread;

    use sle_core::transport::RafProviderSession;
    use sle_core::{
        AuthConfig, CommonPdu, DEFAULT_SERVICE_VERSION, FrameQuality, RafPdu, ServiceInstanceId,
        SessionConfig, TmlConfig,
    };
    use xtce_decode::tm_frame::crc16_ccitt;

    use super::*;
    use crate::args::{DEFAULT_SLE_INITIATOR, DEFAULT_SLE_RESPONDER, SleQualityKind};

    const TEST_XTCE_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<SpaceSystem xmlns="http://www.omg.org/spec/XTCE/20180204" name="SleCliLoopback">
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

    static TEMP_COUNTER: AtomicU32 = AtomicU32::new(0);

    fn write_temp_xtce() -> PathBuf {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "xtce-gs-cli-sle-test-{}-{id}.xml",
            std::process::id()
        ));
        std::fs::write(&path, TEST_XTCE_XML).expect("write temp XTCE XML");
        path
    }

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

    fn build_test_frames() -> [Vec<u8>; 4] {
        let mut hk0_payload = vec![0u8; 10];
        hk0_payload[..2].copy_from_slice(&650u16.to_be_bytes()); // -40.0 + 0.1 * 650 = 25.0
        hk0_payload[2] = 0xA5;
        let pkt0 = make_space_packet(0x042, 1, &hk0_payload);

        let mut hk1_payload = vec![0u8; 10];
        hk1_payload[..2].copy_from_slice(&525u16.to_be_bytes()); // -40.0 + 0.1 * 525 = 12.5
        hk1_payload[2] = 0x5A;
        let pkt1 = make_space_packet(0x042, 2, &hk1_payload);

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
        [f0, erred, f1, f2]
    }

    fn run_raf_provider(
        listener: &TcpListener,
        siid: String,
        username: &'static str,
        secret: &'static str,
        tx_frames: Option<&[Vec<u8>; 4]>,
    ) {
        let (stream, _) = listener.accept().expect("accept RAF client");
        let provider_cfg = SessionConfig {
            local_id: "STATION-1".to_owned(),
            responder_port_id: DEFAULT_SLE_RESPONDER.to_owned(),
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

        if let Some(frames) = tx_frames {
            let delivered = [
                provider
                    .send_frame(&frames[0], FrameQuality::Good)
                    .expect("send f0"),
                provider
                    .send_frame(&frames[1], FrameQuality::Erred)
                    .expect("send erred"),
                provider
                    .send_frame(&frames[2], FrameQuality::Good)
                    .expect("send f1"),
                provider
                    .send_frame(&frames[3], FrameQuality::Good)
                    .expect("send f2"),
            ];
            assert_eq!(delivered, [true, false, true, true]);
        }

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
    fn run_raf_loopback_isp1_good_only_reassembles_and_decodes_xtce() {
        let siid = "sagr=L10.spack=SP1.raf=onlc1".to_owned();
        let username = "gs-operator";
        let secret = "orbit-pass-2026";
        let xtce_path = write_temp_xtce();
        let tx_frames = build_test_frames();

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener local_addr");

        let provider_siid = siid.clone();
        let provider_handle = thread::spawn(move || {
            run_raf_provider(&listener, provider_siid, username, secret, Some(&tx_frames));
        });

        let args = SleRafArgs {
            connect: addr.to_string(),
            xtce: xtce_path.clone(),
            siid,
            initiator: DEFAULT_SLE_INITIATOR.to_owned(),
            responder: DEFAULT_SLE_RESPONDER.to_owned(),
            user: Some(username.to_owned()),
            pass: Some(secret.to_owned()),
            quality: SleQualityKind::Good,
            has_fecf: true,
            frame_len: 20,
            limit: Some(3),
        };

        let mut out = Vec::new();
        let mut err = Vec::new();
        let summary = run_raf_with_output(&args, &mut out, &mut err).expect("run_raf succeeds");
        provider_handle.join().expect("provider thread panicked");
        let _ = std::fs::remove_file(&xtce_path);

        assert_eq!(
            summary,
            SleRafSummary {
                frames_received: 3,
                packets_extracted: 2,
                packets_decoded: 2,
                errors: 0,
            }
        );
        assert!(
            err.is_empty(),
            "unexpected stderr: {}",
            String::from_utf8_lossy(&err)
        );

        let stdout_text = String::from_utf8(out).expect("utf-8 stdout");
        assert!(stdout_text.contains("container=HkPacket"), "{stdout_text}");
        assert!(stdout_text.contains("apid=0x042 seq=1"), "{stdout_text}");
        assert!(stdout_text.contains("apid=0x042 seq=2"), "{stdout_text}");
        assert!(stdout_text.contains("TEMP=25"), "{stdout_text}");
        assert!(stdout_text.contains("STATUS=165"), "{stdout_text}");
        assert!(stdout_text.contains("TEMP=12.5"), "{stdout_text}");
        assert!(stdout_text.contains("STATUS=90"), "{stdout_text}");
        assert!(
            stdout_text.contains("sle raf summary: frames_received=3 packets_decoded=2 errors=0"),
            "{stdout_text}"
        );
    }

    #[test]
    fn run_raf_public_entry_point_with_limit_zero_stops_and_unbinds_cleanly() {
        let siid = "sagr=L10.spack=SP1.raf=onlc1".to_owned();
        let username = "gs-operator";
        let secret = "orbit-pass-2026";
        let xtce_path = write_temp_xtce();

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener local_addr");

        let provider_siid = siid.clone();
        let provider_handle = thread::spawn(move || {
            run_raf_provider(&listener, provider_siid, username, secret, None);
        });

        let args = SleRafArgs {
            connect: addr.to_string(),
            xtce: xtce_path.clone(),
            siid,
            initiator: DEFAULT_SLE_INITIATOR.to_owned(),
            responder: DEFAULT_SLE_RESPONDER.to_owned(),
            user: Some(username.to_owned()),
            pass: Some(secret.to_owned()),
            quality: SleQualityKind::All,
            has_fecf: true,
            frame_len: 20,
            limit: Some(0),
        };

        let summary = run_raf(&args).expect("run_raf limit 0 succeeds");
        provider_handle.join().expect("provider thread panicked");
        let _ = std::fs::remove_file(&xtce_path);

        assert_eq!(summary, SleRafSummary::default());
    }

    #[test]
    fn build_sle_config_validates_credentials_and_frame_len() {
        let base = SleRafArgs {
            connect: "127.0.0.1:5100".to_owned(),
            xtce: PathBuf::from("mission.xml"),
            siid: "sagr=L10.spack=SP1.raf=onlc1".to_owned(),
            initiator: DEFAULT_SLE_INITIATOR.to_owned(),
            responder: DEFAULT_SLE_RESPONDER.to_owned(),
            user: Some("alice".to_owned()),
            pass: None,
            quality: SleQualityKind::Good,
            has_fecf: false,
            frame_len: 20,
            limit: None,
        };
        assert!(build_sle_config(&base).is_err());

        let zero_len = SleRafArgs {
            pass: Some("secret".to_owned()),
            frame_len: 0,
            ..base
        };
        assert!(build_sle_config(&zero_len).is_err());
    }
}
