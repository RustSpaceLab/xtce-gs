//! CCSDS 132.0-B-3 TM Transfer Frame Space Packet reassembly and CCSDS 232.1-B-2 COP-1 CLCW extraction.
//!
//! Wraps [`xtce_decode::TmFrameReassembler`] and [`xtce_pus::Clcw`] so ground-station callers can
//! reassemble fragmented Space Packets across consecutive fixed-length TM Transfer Frames and
//! decode the 4-byte Operational Control Field (OCF) COP-1 Communications Link Control Word in a
//! single pass without intermediate packet allocations.

pub use xtce_decode::{TmFrameConfig, TmFrameError, TmFrameHeader, TmFrameReassembler};
pub use xtce_pus::{Clcw, LinkError as PusLinkError};

use crate::frame::{FECF_BYTES, OCF_BYTES, PRIMARY_HEADER_BYTES, TmFrame};

/// Errors produced when reassembling a TM Transfer Frame and extracting its optional COP-1 CLCW.
#[derive(Clone, Copy, PartialEq, Eq, Debug, thiserror::Error)]
pub enum TmReassemblyError {
    /// The frame failed CCSDS 132.0-B-3 validation or Space Packet reassembly.
    #[error("{0}")]
    Frame(#[from] TmFrameError),

    /// The frame's 4-byte Operational Control Field failed CCSDS 232.1-B-2 CLCW parsing.
    #[error("{0}")]
    Clcw(#[from] PusLinkError),
}

/// Extracts and parses the 4-byte CCSDS 232.1-B-2 COP-1 [`Clcw`] from a [`TmFrame`]'s
/// Operational Control Field, returning `Ok(None)` when the frame carries no OCF.
///
/// # Errors
///
/// Returns [`PusLinkError`] if the 4-byte OCF fails CLCW control-word type or version validation.
pub fn extract_clcw(frame: TmFrame<'_>) -> Result<Option<Clcw>, PusLinkError> {
    let Some(ocf) = frame.ocf() else {
        return Ok(None);
    };
    let Ok(bytes) = <[u8; OCF_BYTES]>::try_from(ocf) else {
        return Ok(None);
    };
    Clcw::parse(bytes).map(Some)
}

/// Reassembles CCSDS 133.0-B-2 Space Packets from one fixed-length TM Transfer Frame using
/// [`TmFrameReassembler`], invoking `on_packet` for each complete non-idle packet, and extracts
/// the 4-byte COP-1 [`Clcw`] when the frame header flags an Operational Control Field.
///
/// Complete packets that lie wholly within `frame` are borrowed straight from `frame` with zero
/// heap allocations; packets fragmented across consecutive frames are reassembled in
/// `reassembler`'s bounded internal buffer.
///
/// # Errors
///
/// Returns [`TmReassemblyError`] if the frame fails TM Transfer Frame validation or if the
/// trailing 4-byte OCF fails [`Clcw::parse`].
pub fn push_tm_frame_with<F: FnMut(&[u8])>(
    reassembler: &mut TmFrameReassembler,
    frame: &[u8],
    on_packet: F,
) -> Result<(TmFrameHeader, Option<Clcw>), TmReassemblyError> {
    let header = reassembler.push_frame_with(frame, on_packet)?;
    let config = reassembler.config();
    let clcw = if header.ocf_flag
        && config
            .virtual_channel
            .is_none_or(|vc| vc == header.virtual_channel_id)
    {
        let fecf_len = if config.has_fecf { FECF_BYTES } else { 0 };
        let end = frame.len().saturating_sub(fecf_len);
        let min_end = PRIMARY_HEADER_BYTES.saturating_add(OCF_BYTES);
        if end >= min_end
            && let Some(ocf) = frame.get(end - OCF_BYTES..end)
            && let Ok(bytes) = <[u8; OCF_BYTES]>::try_from(ocf)
        {
            Some(Clcw::parse(bytes)?)
        } else {
            None
        }
    } else {
        None
    };
    Ok((header, clcw))
}

#[cfg(test)]
mod tests {
    use xtce_decode::tm_frame::crc16_ccitt;

    use super::*;
    use crate::frame::{FrameOptions, TmFrame};

    fn make_space_packet(apid: u16, seq: u16, payload: &[u8]) -> Vec<u8> {
        let mut pkt = Vec::with_capacity(6 + payload.len());
        pkt.extend_from_slice(&(0x0800 | (apid & 0x07FF)).to_be_bytes());
        pkt.extend_from_slice(&(0xC000 | (seq & 0x3FFF)).to_be_bytes());
        let length_field = (payload.len().saturating_sub(1)) as u16;
        pkt.extend_from_slice(&length_field.to_be_bytes());
        pkt.extend_from_slice(payload);
        pkt
    }

    #[derive(Clone, Copy)]
    struct TestFrame<'a> {
        scid: u16,
        vcid: u8,
        mcfc: u8,
        vcfc: u8,
        fhp: u16,
        data_field: &'a [u8],
        ocf: Option<[u8; 4]>,
        with_fecf: bool,
    }

    fn build_tm_frame(spec: TestFrame<'_>) -> Vec<u8> {
        let mut word0 = (spec.scid & 0x03FF) << 4;
        word0 |= u16::from(spec.vcid & 0x07) << 1;
        if spec.ocf.is_some() {
            word0 |= 0x0001;
        }
        let mut word4 = 0x1800; // synch=0, packet_order=0, seg_len_id=0b11
        word4 |= spec.fhp & 0x07FF;

        let mut frame = Vec::with_capacity(6 + spec.data_field.len() + 4 + 2);
        frame.extend_from_slice(&word0.to_be_bytes());
        frame.push(spec.mcfc);
        frame.push(spec.vcfc);
        frame.extend_from_slice(&word4.to_be_bytes());
        frame.extend_from_slice(spec.data_field);
        if let Some(ocf_bytes) = spec.ocf {
            frame.extend_from_slice(&ocf_bytes);
        }
        if spec.with_fecf {
            let crc = crc16_ccitt(&frame);
            frame.extend_from_slice(&crc.to_be_bytes());
        }
        frame
    }

    #[test]
    fn reassembles_fragmented_space_packet_and_extracts_clcw() {
        let long_pkt = make_space_packet(0x042, 7, &[0xAB; 24]); // 30 bytes
        let short_pkt = make_space_packet(0x042, 8, &[0x11, 0x22, 0x33, 0x44]); // 10 bytes

        // Data field is 20 bytes per frame:
        // Frame 0: first 20 bytes of `long_pkt` (FHP = 0)
        // Frame 1: remaining 10 bytes of `long_pkt` + 10 bytes of `short_pkt` (FHP = 10)
        let df0 = &long_pkt[..20];
        let mut df1 = Vec::with_capacity(20);
        df1.extend_from_slice(&long_pkt[20..]);
        df1.extend_from_slice(&short_pkt);

        let clcw0 = Clcw {
            control_word_type: 0,
            clcw_version: 0,
            status_field: 0b010,
            cop_in_effect: 0b01,
            virtual_channel_id: 2,
            rsvd_spare: 0,
            no_rf_available: false,
            no_bit_lock: false,
            lockout: false,
            wait: false,
            retransmit: false,
            farm_b_counter: 1,
            report_value: 0x34,
        };
        let clcw1 = Clcw {
            lockout: true,
            retransmit: true,
            farm_b_counter: 2,
            report_value: 0x35,
            ..clcw0
        };

        let frame0 = build_tm_frame(TestFrame {
            scid: 0x123,
            vcid: 2,
            mcfc: 0,
            vcfc: 0,
            fhp: 0,
            data_field: df0,
            ocf: Some(clcw0.encode().unwrap()),
            with_fecf: true,
        });
        let frame1 = build_tm_frame(TestFrame {
            scid: 0x123,
            vcid: 2,
            mcfc: 1,
            vcfc: 1,
            fhp: 10,
            data_field: &df1,
            ocf: Some(clcw1.encode().unwrap()),
            with_fecf: true,
        });
        assert_eq!(frame0.len(), frame1.len());

        let mut reassembler = TmFrameReassembler::new(TmFrameConfig {
            frame_length: frame0.len(),
            has_fecf: true,
            virtual_channel: Some(2),
        });

        let mut packets = Vec::new();
        let (hdr0, extracted0) = push_tm_frame_with(&mut reassembler, &frame0, |pkt| {
            packets.push(pkt.to_vec());
        })
        .expect("frame 0 reassembles cleanly");
        assert_eq!(hdr0.virtual_channel_id, 2);
        assert_eq!(extracted0, Some(clcw0));
        assert_eq!(packets.len(), 0);
        assert!(reassembler.has_partial_packet());

        let (hdr1, extracted1) = push_tm_frame_with(&mut reassembler, &frame1, |pkt| {
            packets.push(pkt.to_vec());
        })
        .expect("frame 1 completes fragmented packet");
        assert_eq!(hdr1.virtual_channel_frame_count, 1);
        assert_eq!(extracted1, Some(clcw1));
        assert!(!reassembler.has_partial_packet());
        assert_eq!(packets, vec![long_pkt, short_pkt]);

        // Also verify `extract_clcw` on the crate's borrowed `TmFrame` view.
        let view = TmFrame::parse(
            &frame1,
            FrameOptions {
                has_fecf: true,
                has_ocf: true,
                insert_zone: 0,
            },
        )
        .expect("valid TmFrame");
        assert_eq!(extract_clcw(view), Ok(Some(clcw1)));
    }

    #[test]
    fn extract_clcw_returns_none_without_ocf_and_rejects_bad_control_word_type() {
        let pkt = make_space_packet(0x010, 0, &[1, 2, 3, 4]);
        let no_ocf = build_tm_frame(TestFrame {
            scid: 1,
            vcid: 0,
            mcfc: 0,
            vcfc: 0,
            fhp: 0,
            data_field: &pkt,
            ocf: None,
            with_fecf: true,
        });
        let view_no_ocf = TmFrame::parse(
            &no_ocf,
            FrameOptions {
                has_fecf: true,
                has_ocf: true,
                insert_zone: 0,
            },
        )
        .expect("valid frame without OCF flag");
        assert_eq!(extract_clcw(view_no_ocf), Ok(None));

        let bad_ocf = build_tm_frame(TestFrame {
            scid: 1,
            vcid: 0,
            mcfc: 0,
            vcfc: 0,
            fhp: 0,
            data_field: &pkt,
            ocf: Some([0x80, 0, 0, 0]),
            with_fecf: true,
        });
        let view_bad_ocf = TmFrame::parse(
            &bad_ocf,
            FrameOptions {
                has_fecf: true,
                has_ocf: true,
                insert_zone: 0,
            },
        )
        .expect("valid frame framing");
        assert_eq!(
            extract_clcw(view_bad_ocf),
            Err(PusLinkError::InvalidControlWordType { value: 1 })
        );

        let mut reassembler = TmFrameReassembler::new(TmFrameConfig {
            frame_length: bad_ocf.len(),
            has_fecf: true,
            virtual_channel: None,
        });
        assert_eq!(
            push_tm_frame_with(&mut reassembler, &bad_ocf, |_| {}),
            Err(TmReassemblyError::Clcw(
                PusLinkError::InvalidControlWordType { value: 1 }
            ))
        );
    }

    #[test]
    fn ignores_other_virtual_channel_without_corrupting_partial_or_extracting_clcw() {
        let pkt = make_space_packet(0x055, 1, &[0xCC; 14]); // 20 bytes
        let part0 = &pkt[..10];
        let part1 = &pkt[10..];
        let clcw = Clcw {
            control_word_type: 0,
            clcw_version: 0,
            status_field: 0,
            cop_in_effect: 1,
            virtual_channel_id: 1,
            rsvd_spare: 0,
            no_rf_available: false,
            no_bit_lock: false,
            lockout: false,
            wait: false,
            retransmit: false,
            farm_b_counter: 0,
            report_value: 9,
        };

        let f0 = build_tm_frame(TestFrame {
            scid: 1,
            vcid: 1,
            mcfc: 0,
            vcfc: 0,
            fhp: 0,
            data_field: part0,
            ocf: Some(clcw.encode().unwrap()),
            with_fecf: true,
        });
        let other = build_tm_frame(TestFrame {
            scid: 1,
            vcid: 3,
            mcfc: 1,
            vcfc: 0,
            fhp: 0,
            data_field: &[0xAA; 10],
            ocf: Some([0x80, 0, 0, 0]),
            with_fecf: true,
        });
        let f1 = build_tm_frame(TestFrame {
            scid: 1,
            vcid: 1,
            mcfc: 2,
            vcfc: 1,
            fhp: xtce_decode::tm_frame::FHP_NO_HEADER,
            data_field: part1,
            ocf: Some(clcw.encode().unwrap()),
            with_fecf: true,
        });

        let mut reassembler = TmFrameReassembler::new(TmFrameConfig {
            frame_length: f0.len(),
            has_fecf: true,
            virtual_channel: Some(1),
        });
        let mut packets = Vec::new();

        let (_, c0) =
            push_tm_frame_with(&mut reassembler, &f0, |p| packets.push(p.to_vec())).unwrap();
        assert_eq!(c0, Some(clcw));

        // Ignored virtual channel must neither disturb the partial packet nor fail on its OCF.
        let (other_hdr, c_other) =
            push_tm_frame_with(&mut reassembler, &other, |p| packets.push(p.to_vec())).unwrap();
        assert_eq!(other_hdr.virtual_channel_id, 3);
        assert_eq!(c_other, None);
        assert!(reassembler.has_partial_packet());

        let (_, c1) =
            push_tm_frame_with(&mut reassembler, &f1, |p| packets.push(p.to_vec())).unwrap();
        assert_eq!(c1, Some(clcw));
        assert_eq!(packets, vec![pkt]);
    }
}
