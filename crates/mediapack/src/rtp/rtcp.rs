use anyhow::{Context, Result, ensure};
use bytes::{BufMut, Bytes, BytesMut};

use crate::sample::Timestamp;

const VERSION: u8 = 2;
const SENDER_REPORT: u8 = 200;
const SOURCE_DESCRIPTION: u8 = 202;
const CNAME_ITEM: u8 = 1;
const SENDER_REPORT_WORDS: u16 = 6;
/// Seconds from the NTP epoch (1900) to the Unix epoch (1970).
const NTP_UNIX_OFFSET_SECONDS: u64 = 2_208_988_800;
const MICROS_PER_SECOND: u64 = 1_000_000;

/// An RTCP sender report (RFC 3550 §6.4.1) for one stream. `wallclock` and
/// `rtp_timestamp` name the same instant, which is what lets a receiver
/// align streams that share `cname`.
pub(crate) struct SenderReport<'a> {
    pub(crate) ssrc: u32,
    pub(crate) wallclock: Timestamp,
    pub(crate) rtp_timestamp: u32,
    pub(crate) packet_count: u32,
    pub(crate) octet_count: u32,
    pub(crate) cname: &'a str,
}

impl SenderReport<'_> {
    /// The report and an SDES packet with its CNAME in one compound packet,
    /// the minimum RFC 3550 §6.1 allows.
    pub(crate) fn encode(&self) -> Bytes {
        let mut packet = BytesMut::new();
        packet.put_u8(VERSION << 6);
        packet.put_u8(SENDER_REPORT);
        packet.put_u16(SENDER_REPORT_WORDS);
        packet.put_u32(self.ssrc);
        packet.put_u64(ntp_timestamp(self.wallclock));
        packet.put_u32(self.rtp_timestamp);
        packet.put_u32(self.packet_count);
        packet.put_u32(self.octet_count);

        // An SDES item holds at most 255 octets; the item list ends with at
        // least one null octet and pads the chunk to a 32-bit boundary.
        let cname = &self.cname.as_bytes()[..self.cname.len().min(255)];
        let items = 2 + cname.len();
        let chunk = 4 + (items + 1).div_ceil(4) * 4;
        packet.put_u8((VERSION << 6) | 1);
        packet.put_u8(SOURCE_DESCRIPTION);
        packet.put_u16((chunk / 4) as u16);
        packet.put_u32(self.ssrc);
        packet.put_u8(CNAME_ITEM);
        packet.put_u8(cname.len() as u8);
        packet.put_slice(cname);
        packet.put_bytes(0, chunk - 4 - items);
        packet.freeze()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReceivedSenderReport {
    pub(crate) ssrc: u32,
    pub(crate) wallclock: Timestamp,
    pub(crate) rtp_timestamp: u32,
}

/// Extracts the sender reports of an RTCP compound packet (RFC 3550 §6.1),
/// skipping other packet types. A report whose NTP timestamp is 0 carries no
/// wall clock and is skipped.
pub(crate) fn parse_sender_reports(datagram: &[u8]) -> Result<Vec<ReceivedSenderReport>> {
    ensure!(!datagram.is_empty(), "empty RTCP packet");
    let mut reports = Vec::new();
    let mut offset = 0;
    while offset < datagram.len() {
        let remaining = &datagram[offset..];
        ensure!(remaining.len() >= 4, "RTCP packet header truncated");
        let version = remaining[0] >> 6;
        ensure!(version == VERSION, "unsupported RTCP version {version}");
        let has_padding = remaining[0] & 0x20 != 0;
        let report_count = (remaining[0] & 0x1F) as usize;
        let packet_type = remaining[1];
        let length_words = u16::from_be_bytes([remaining[2], remaining[3]]) as usize;
        let length = (length_words + 1)
            .checked_mul(4)
            .context("RTCP packet length overflow")?;
        ensure!(
            length <= remaining.len(),
            "RTCP packet length {length} exceeds the datagram"
        );
        let packet = &remaining[..length];
        if has_padding {
            let padding = packet.last().copied().unwrap_or(0) as usize;
            ensure!(
                padding >= 1 && padding <= length - 4,
                "invalid RTCP padding length {padding}"
            );
        }
        if packet_type == SENDER_REPORT {
            let minimum = (SENDER_REPORT_WORDS as usize + report_count * 6) * 4;
            ensure!(
                length >= minimum,
                "RTCP sender report is too short for {report_count} report blocks"
            );
            let ssrc = read_u32(packet, 4);
            let ntp = u64::from_be_bytes(
                packet[8..16]
                    .try_into()
                    .expect("sender report header length checked"),
            );
            let rtp_timestamp = read_u32(packet, 16);
            if let Some(wallclock) = ntp_to_timestamp(ntp) {
                reports.push(ReceivedSenderReport {
                    ssrc,
                    wallclock,
                    rtp_timestamp,
                });
            }
        }
        offset += length;
    }
    Ok(reports)
}

fn read_u32(packet: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(
        packet[at..at + 4]
            .try_into()
            .expect("sender report header length checked"),
    )
}

fn ntp_to_timestamp(ntp: u64) -> Option<Timestamp> {
    if ntp == 0 {
        return None;
    }
    let seconds = ntp >> 32;
    let fraction = ntp & 0xFFFF_FFFF;
    let unix_seconds = seconds.checked_sub(NTP_UNIX_OFFSET_SECONDS)?;
    let micros = unix_seconds.checked_mul(MICROS_PER_SECOND)?.checked_add(
        ((fraction as u128 * MICROS_PER_SECOND as u128 + (1_u128 << 31)) >> 32) as u64,
    )?;
    Some(Timestamp::from_micros(micros))
}

/// The 64-bit NTP format: seconds since 1900, then the fraction of a second
/// in units of 2^-32 s.
fn ntp_timestamp(wallclock: Timestamp) -> u64 {
    let micros = wallclock.micros();
    let seconds = micros / MICROS_PER_SECOND + NTP_UNIX_OFFSET_SECONDS;
    let fraction = ((micros % MICROS_PER_SECOND) << 32) / MICROS_PER_SECOND;
    (seconds << 32) | fraction
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn report(ssrc: u32, wallclock: Timestamp, rtp_timestamp: u32) -> Bytes {
        SenderReport {
            ssrc,
            wallclock,
            rtp_timestamp,
            packet_count: 3,
            octet_count: 4,
            cname: "test",
        }
        .encode()
    }

    #[test]
    fn parses_a_sender_report_from_a_compound_packet() {
        // Arrange
        let wallclock = Timestamp::from_micros(1_791_936_000_500_123);
        let packet = report(0x0102_0304, wallclock, 0xAABB_CCDD);

        // Act
        let reports = parse_sender_reports(&packet).unwrap();

        // Assert
        assert_eq!(
            reports,
            [ReceivedSenderReport {
                ssrc: 0x0102_0304,
                wallclock,
                rtp_timestamp: 0xAABB_CCDD,
            }]
        );
    }

    #[test]
    fn parses_every_sender_report_in_a_compound_packet() {
        // Arrange
        let first = report(1, Timestamp::from_micros(1_791_936_000_000_000), 10);
        let second = report(2, Timestamp::from_micros(1_791_936_002_000_000), 20);
        let mut compound = first.to_vec();
        compound.extend_from_slice(&second);

        // Act
        let reports = parse_sender_reports(&compound).unwrap();

        // Assert
        assert_eq!(
            reports,
            [
                ReceivedSenderReport {
                    ssrc: 1,
                    wallclock: Timestamp::from_micros(1_791_936_000_000_000),
                    rtp_timestamp: 10,
                },
                ReceivedSenderReport {
                    ssrc: 2,
                    wallclock: Timestamp::from_micros(1_791_936_002_000_000),
                    rtp_timestamp: 20,
                },
            ]
        );
    }

    #[test]
    fn skips_a_report_with_a_zero_ntp_timestamp() {
        // Arrange: clear the NTP timestamp, which means no wall clock
        let mut packet = report(1, Timestamp::from_micros(1_791_936_000_000_000), 10).to_vec();
        packet[8..16].fill(0);

        // Act
        let reports = parse_sender_reports(&packet).unwrap();

        // Assert
        assert!(reports.is_empty());
    }

    #[test]
    fn rejects_truncated_packets() {
        // Arrange
        let packet = report(1, Timestamp::from_micros(1_791_936_000_000_000), 10);

        // Act / Assert: the SR ends at 28 bytes, so a 28-byte prefix is a complete reduced-size packet; any other cut is truncated
        for length in 0..packet.len() {
            let parsed = parse_sender_reports(&packet[..length]);
            if length == 28 {
                assert_eq!(parsed.unwrap().len(), 1);
            } else {
                assert!(parsed.is_err(), "length {length} should fail");
            }
        }
    }

    #[test]
    fn encodes_a_sender_report_with_its_cname() {
        // Arrange: 2026-10-14T00:00:00.5Z
        let report = SenderReport {
            ssrc: 0x0102_0304,
            wallclock: Timestamp::from_micros(1_791_936_000_500_000),
            rtp_timestamp: 0xAABB_CCDD,
            packet_count: 7,
            octet_count: 9_000,
            cname: "abc",
        };

        // Act
        let packet = report.encode();

        // Assert: 28 bytes of report, then a 16-byte SDES packet padded after "abc"
        assert_eq!(packet.len(), 28 + 16);
        assert_eq!(&packet[..4], [0x80, 200, 0, 6]);
        assert_eq!(&packet[4..8], [1, 2, 3, 4]);
        assert_eq!(
            u32::from_be_bytes(packet[8..12].try_into().unwrap()) as u64,
            1_791_936_000 + NTP_UNIX_OFFSET_SECONDS
        );
        assert_eq!(&packet[12..16], [0x80, 0, 0, 0]);
        assert_eq!(
            &packet[16..28],
            [0xAA, 0xBB, 0xCC, 0xDD, 0, 0, 0, 7, 0, 0, 0x23, 0x28]
        );
        assert_eq!(
            &packet[28..],
            [0x81, 202, 0, 3, 1, 2, 3, 4, 1, 3, b'a', b'b', b'c', 0, 0, 0]
        );
    }

    #[test]
    fn terminates_an_item_list_that_ends_on_a_word_boundary() {
        // Arrange: CNAME item of 2 + 2 octets fills the word, so a whole null word follows
        let report = SenderReport {
            ssrc: 1,
            wallclock: Timestamp::ZERO,
            rtp_timestamp: 0,
            packet_count: 0,
            octet_count: 0,
            cname: "ab",
        };

        // Act
        let packet = report.encode();

        // Assert
        assert_eq!(
            &packet[28..],
            [0x81, 202, 0, 3, 0, 0, 0, 1, 1, 2, b'a', b'b', 0, 0, 0, 0]
        );
    }

    mod properties {
        use super::*;

        proptest! {
            #[test]
            fn encoded_reports_parse_back(
                ssrc in any::<u32>(),
                wallclock_us in prop_oneof![
                    Just(0u64),
                    Just(1_791_936_000_000_000u64),
                    0..=2_000_000_000_000_000u64,
                ],
                rtp_timestamp in any::<u32>(),
            ) {
                // Arrange
                let wallclock = Timestamp::from_micros(wallclock_us);
                let packet = report(ssrc, wallclock, rtp_timestamp);

                // Act
                let reports = parse_sender_reports(&packet).unwrap();

                // Assert
                prop_assert_eq!(reports, [ReceivedSenderReport { ssrc, wallclock, rtp_timestamp }]);
            }

            #[test]
            fn arbitrary_bytes_parse_or_fail_without_panicking(bytes in prop::collection::vec(any::<u8>(), 0..512)) {
                // Act / Assert
                let _ = parse_sender_reports(&bytes);
            }

            #[test]
            fn truncated_compounds_never_panic(
                first in any::<u32>(),
                second in any::<u32>(),
                wallclock_us in 0..=2_000_000_000_000_000u64,
                cut in any::<usize>(),
            ) {
                // Arrange
                let first = report(first, Timestamp::from_micros(wallclock_us), 1);
                let mut compound = first.to_vec();
                compound.extend_from_slice(&report(second, Timestamp::from_micros(wallclock_us), 2));
                let cut = cut % (compound.len() + 1);

                // Act
                let parsed = parse_sender_reports(&compound[..cut]);

                // Assert: a complete RTCP packet boundary parses its reports; a cut inside a packet fails
                let boundary = [28, 44, 72, 88];
                if boundary.contains(&cut) {
                    let expected = match cut {
                        28 | 44 => 1,
                        _ => 2,
                    };
                    prop_assert_eq!(parsed.unwrap().len(), expected);
                } else {
                    prop_assert!(parsed.is_err(), "cut {cut} of {} parsed: {parsed:?}", compound.len());
                }
            }
        }
    }
}
