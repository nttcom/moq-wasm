use anyhow::{Context, Result, ensure};

pub(crate) const OPUS_TIMESCALE: u32 = 48_000;
/// The most a DTX packet (RFC 6716 §2.1.9) holds, which codes no audio: a TOC
/// byte and at most one more.
const DTX_MAX_BYTES: usize = 2;

pub(crate) fn is_silence(packet: &[u8]) -> bool {
    (1..=DTX_MAX_BYTES).contains(&packet.len())
}

/// RFC 6716 §3.1: the TOC byte's configuration number gives the frame size
/// and its code the frame count; code 3 stores the count in the next byte.
/// In ticks of `OPUS_TIMESCALE`.
pub(crate) fn packet_duration(packet: &[u8]) -> Result<u32> {
    let toc = *packet.first().context("empty Opus packet")?;
    let configuration = toc >> 3;
    let frame_ticks = match configuration {
        0..=11 => [480, 960, 1_920, 2_880][(configuration % 4) as usize],
        12..=15 => [480, 960][(configuration % 2) as usize],
        _ => [120, 240, 480, 960][(configuration % 4) as usize],
    };
    let frame_count = match toc & 0x03 {
        0 => 1,
        1 | 2 => 2,
        _ => {
            let count = packet
                .get(1)
                .context("Opus code 3 packet without a frame count")?
                & 0x3F;
            ensure!(count > 0, "Opus code 3 packet with zero frames");
            count as u32
        }
    };
    Ok(frame_ticks * frame_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_duration_follows_the_toc_byte() {
        // Arrange
        let cases: [(&[u8], u32); 5] = [
            (&[0x00, 1, 2], 480),         // SILK 10 ms, one frame
            (&[0x68, 1, 2], 960),         // Hybrid 20 ms, one frame
            (&[0x81, 1, 2], 240),         // CELT 2.5 ms, two frames
            (&[0xFA, 1, 2], 1_920),       // CELT 20 ms, two frames
            (&[0x0B, 0x03, 1, 2], 2_880), // SILK 20 ms, code 3 with three frames
        ];

        // Act / Assert
        for (packet, expected) in cases {
            assert_eq!(packet_duration(packet).unwrap(), expected, "{packet:?}");
        }
        assert!(packet_duration(&[]).is_err());
        assert!(packet_duration(&[0x0B, 0x00]).is_err());
    }
}
