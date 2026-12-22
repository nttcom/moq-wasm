use std::iter;

use anyhow::{Context, Result, ensure};

pub(crate) const HEADER_LENGTH: usize = 8;
const LARGE_HEADER_LENGTH: usize = 16;

/// The header of an atom, interpreted by ISO/IEC 14496-12 §4.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtomHeader {
    pub kind: [u8; 4],
    /// The header bytes before the payload: 8, or 16 when a 64-bit size follows.
    pub header_length: u8,
    /// The total size of the atom, including its header; a header size of 0
    /// is resolved to the bytes remaining in the containing range.
    pub size: u64,
}

/// Interprets the atom header at the start of `bytes`. `bytes` begins at the
/// atom and holds at least its header; `remaining` is how many bytes are left
/// in the file from that atom. A size of 1 reads the 64-bit size after the
/// 8-byte header; a size of 0 runs to the end of the file. Fails when the
/// header is truncated, the size is below the header length, or the atom
/// passes the end of the file.
pub fn parse_atom_header(bytes: &[u8], remaining: u64) -> Result<AtomHeader> {
    ensure!(
        remaining >= HEADER_LENGTH as u64,
        "atom header is truncated: {remaining} bytes left"
    );
    ensure!(bytes.len() >= HEADER_LENGTH, "atom header is truncated");
    let size32 = u32::from_be_bytes(bytes[..4].try_into()?) as u64;
    let kind = bytes[4..HEADER_LENGTH].try_into()?;
    let name = |kind: &[u8; 4]| kind.escape_ascii().to_string();
    if size32 == 1 {
        ensure!(
            remaining >= LARGE_HEADER_LENGTH as u64,
            "atom {} header is truncated: {remaining} bytes left",
            name(&kind)
        );
        ensure!(
            bytes.len() >= LARGE_HEADER_LENGTH,
            "atom {} header is truncated",
            name(&kind)
        );
        let size = u64::from_be_bytes(bytes[HEADER_LENGTH..LARGE_HEADER_LENGTH].try_into()?);
        ensure!(
            size >= LARGE_HEADER_LENGTH as u64,
            "atom {} has invalid size {size}",
            name(&kind)
        );
        ensure!(
            size <= remaining,
            "atom {} size {size} passes the {remaining}-byte end",
            name(&kind)
        );
        return Ok(AtomHeader {
            kind,
            header_length: LARGE_HEADER_LENGTH as u8,
            size,
        });
    }
    let size = if size32 == 0 { remaining } else { size32 };
    ensure!(
        size >= HEADER_LENGTH as u64,
        "atom {} has invalid size {size}",
        name(&kind)
    );
    ensure!(
        size <= remaining,
        "atom {} size {size} passes the {remaining}-byte end",
        name(&kind)
    );
    Ok(AtomHeader {
        kind,
        header_length: HEADER_LENGTH as u8,
        size,
    })
}

pub(crate) struct Atom<'a> {
    pub kind: &'a [u8],
    pub payload: &'a [u8],
}

pub(crate) fn atoms(mut data: &[u8]) -> impl Iterator<Item = Atom<'_>> {
    iter::from_fn(move || {
        let (size, kind) = peek(data).ok().flatten()?;
        if size > data.len() {
            return None;
        }
        let atom = Atom {
            kind,
            payload: &data[HEADER_LENGTH..size],
        };
        data = &data[size..];
        Some(atom)
    })
}

/// Walks sibling atoms requiring `data` to be exactly a sequence of valid
/// atoms: a truncated header, an invalid size, or leftover bytes fails. The
/// sizes 0 (to the end of the parent) and 1 (64-bit) are invalid here.
pub(crate) fn strict_atoms(data: &[u8]) -> Result<Vec<Atom<'_>>> {
    let mut atoms = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let (size, kind) = peek(rest)?.context("atom header is truncated")?;
        let payload = rest.get(HEADER_LENGTH..size).with_context(|| {
            format!(
                "atom {} size {size} passes the {}-byte end",
                kind.escape_ascii(),
                rest.len()
            )
        })?;
        atoms.push(Atom { kind, payload });
        rest = &rest[size..];
    }
    Ok(atoms)
}

/// Returns the size and kind of the atom starting at `data` once its header is
/// complete. Fails when the size is below the header length.
pub(crate) fn peek(data: &[u8]) -> Result<Option<(usize, &[u8])>> {
    if data.len() < HEADER_LENGTH {
        return Ok(None);
    }
    let size = u32::from_be_bytes(data[..4].try_into()?) as usize;
    let kind = &data[4..HEADER_LENGTH];
    ensure!(
        size >= HEADER_LENGTH,
        "atom {} has invalid size {size}",
        kind.escape_ascii()
    );
    Ok(Some((size, kind)))
}

pub(crate) fn find<'a>(payload: &'a [u8], kind: &[u8]) -> Option<Atom<'a>> {
    atoms(payload).find(|atom| atom.kind == kind)
}

pub(crate) struct FullAtom<'a> {
    pub flags: u32,
    pub body: &'a [u8],
    version: u8,
}

impl FullAtom<'_> {
    pub fn is_version_one(&self) -> bool {
        self.version == 1
    }
}

pub(crate) fn full_atom<'a>(payload: &'a [u8], kind: &str) -> Result<FullAtom<'a>> {
    ensure!(payload.len() >= 4, "{kind} is shorter than its header");
    Ok(FullAtom {
        version: payload[0],
        flags: u32::from_be_bytes([0, payload[1], payload[2], payload[3]]),
        body: &payload[4..],
    })
}

pub(crate) fn find_full_atom<'a>(payload: &'a [u8], kind: &str) -> Result<Option<FullAtom<'a>>> {
    find(payload, kind.as_bytes())
        .map(|atom| full_atom(atom.payload, kind))
        .transpose()
}

pub(crate) fn read_u32(data: &[u8], offset: usize) -> Result<u32> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or_else(|| anyhow::anyhow!("32-bit field at offset {offset} is truncated"))?;
    Ok(u32::from_be_bytes(bytes.try_into()?))
}

pub(crate) fn read_u64(data: &[u8], offset: usize) -> Result<u64> {
    let bytes = data
        .get(offset..offset + 8)
        .ok_or_else(|| anyhow::anyhow!("64-bit field at offset {offset} is truncated"))?;
    Ok(u64::from_be_bytes(bytes.try_into()?))
}

pub(crate) fn read_i64(data: &[u8], offset: usize) -> Result<i64> {
    let bytes = data
        .get(offset..offset + 8)
        .ok_or_else(|| anyhow::anyhow!("64-bit field at offset {offset} is truncated"))?;
    Ok(i64::from_be_bytes(bytes.try_into()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_sibling_atoms() {
        // Arrange
        let data = [
            0, 0, 0, 9, b'f', b't', b'y', b'p', 1, 0, 0, 0, 10, b'm', b'd', b'a', b't', 2, 3,
        ];

        // Act
        let found: Vec<(&[u8], &[u8])> =
            atoms(&data).map(|atom| (atom.kind, atom.payload)).collect();

        // Assert
        assert_eq!(
            found,
            [(&b"ftyp"[..], &[1][..]), (&b"mdat"[..], &[2, 3][..])]
        );
    }

    #[test]
    fn stops_before_an_incomplete_atom() {
        // Arrange
        let data = [0, 0, 0, 12, b'm', b'o', b'o', b'f', 1, 2];

        // Act / Assert
        assert!(atoms(&data).next().is_none());
        assert!(matches!(peek(&data), Ok(Some((12, b"moof")))));
    }

    #[test]
    fn tells_an_incomplete_header_from_an_invalid_size() {
        // Arrange
        let short = [0, 0, 0, 8, b'm', b'o', b'o'];

        // Act / Assert
        assert!(matches!(peek(&short), Ok(None)));
        for size in [0u32, 1, 2, 6, 7] {
            let data = [&size.to_be_bytes()[..], b"mdat"].concat();
            let error = peek(&data).unwrap_err().to_string();
            assert!(error.contains("mdat"), "size {size}: {error}");
            assert!(error.contains(&size.to_string()), "size {size}: {error}");
        }
        let data = [&8u32.to_be_bytes()[..], b"mdat"].concat();
        assert!(matches!(peek(&data), Ok(Some((8, b"mdat")))));
    }

    #[test]
    fn stops_before_an_atom_with_an_invalid_size() {
        // Arrange
        let data = [
            0, 0, 0, 7, b'm', b'd', b'a', b't', 0, 0, 0, 8, b'f', b't', b'y', b'p',
        ];

        // Act / Assert
        assert!(atoms(&data).next().is_none());
    }

    #[test]
    fn reads_the_version_and_flags_of_a_full_atom() {
        // Arrange
        let payload = [1, 0x00, 0x02, 0x01, 9];

        // Act
        let atom = full_atom(&payload, "tfhd").unwrap();

        // Assert
        assert!(atom.is_version_one());
        assert_eq!(atom.flags, 0x0201);
        assert_eq!(atom.body, [9]);
    }

    #[test]
    fn parses_an_ordinary_atom_header_and_rejects_size_below_the_header() {
        // Arrange
        let ordinary = [0, 0, 0, 24, b'm', b'o', b'o', b'v', 1, 2];

        // Act
        let header = parse_atom_header(&ordinary, 100).unwrap();

        // Assert
        assert_eq!(
            header,
            AtomHeader {
                kind: *b"moov",
                header_length: 8,
                size: 24
            }
        );
        for size in [2u32, 3, 4, 5, 6, 7] {
            let invalid = [&size.to_be_bytes()[..], b"moov"].concat();
            let error = parse_atom_header(&invalid, 100).unwrap_err().to_string();
            assert!(error.contains("moov"), "size {size}: {error}");
            assert!(error.contains(&size.to_string()), "size {size}: {error}");
        }
    }

    #[test]
    fn parses_a_64_bit_size_and_requires_the_full_header() {
        // Arrange
        let mut extended = vec![0, 0, 0, 1, b'm', b'o', b'o', b'v'];
        extended.extend_from_slice(&32u64.to_be_bytes());

        // Act
        let header = parse_atom_header(&extended, 100).unwrap();

        // Assert
        assert_eq!(
            header,
            AtomHeader {
                kind: *b"moov",
                header_length: 16,
                size: 32
            }
        );
        assert!(parse_atom_header(&extended[..8], 100).is_err());
        assert!(parse_atom_header(&extended, 15).is_err());
        let mut too_small = extended.clone();
        too_small[8..16].copy_from_slice(&15u64.to_be_bytes());
        let error = parse_atom_header(&too_small, 100).unwrap_err().to_string();
        assert!(error.contains("moov") && error.contains("15"), "{error}");
    }

    #[test]
    fn a_zero_size_runs_to_the_end_of_the_file() {
        // Arrange
        let running = [0, 0, 0, 0, b'm', b'd', b'a', b't', 1, 2];

        // Act
        let header = parse_atom_header(&running, 10).unwrap();

        // Assert
        assert_eq!(
            header,
            AtomHeader {
                kind: *b"mdat",
                header_length: 8,
                size: 10
            }
        );
    }

    #[test]
    fn an_atom_that_passes_the_end_or_a_truncated_header_is_rejected() {
        // Arrange
        let past_end = [0, 0, 0, 24, b'm', b'd', b'a', b't'];

        // Act / Assert
        let error = parse_atom_header(&past_end, 20).unwrap_err().to_string();
        assert!(error.contains("mdat") && error.contains("24"), "{error}");
        assert!(parse_atom_header(&past_end[..7], 100).is_err());
        assert!(parse_atom_header(&past_end, 7).is_err());
        let mut extended = vec![0, 0, 0, 1, b'm', b'd', b'a', b't'];
        extended.extend_from_slice(&40u64.to_be_bytes());
        let error = parse_atom_header(&extended, 39).unwrap_err().to_string();
        assert!(error.contains("mdat") && error.contains("40"), "{error}");
    }

    mod properties {
        use proptest::prelude::*;

        use super::*;

        /// ISO/IEC 14496-12 §4.2: a size of 0 runs to the end of the range, a
        /// size of 1 takes the following 64-bit size, and each header must
        /// hold its own bytes and fit in `remaining`.
        fn model(bytes: &[u8], remaining: u64) -> Option<AtomHeader> {
            if remaining < HEADER_LENGTH as u64 || bytes.len() < HEADER_LENGTH {
                return None;
            }
            let size32 = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as u64;
            let kind = bytes[4..HEADER_LENGTH].try_into().unwrap();
            if size32 == 1 {
                if remaining < LARGE_HEADER_LENGTH as u64 || bytes.len() < LARGE_HEADER_LENGTH {
                    return None;
                }
                let size = u64::from_be_bytes(
                    bytes[HEADER_LENGTH..LARGE_HEADER_LENGTH]
                        .try_into()
                        .unwrap(),
                );
                (size >= LARGE_HEADER_LENGTH as u64 && size <= remaining).then_some(AtomHeader {
                    kind,
                    header_length: LARGE_HEADER_LENGTH as u8,
                    size,
                })
            } else {
                let size = if size32 == 0 { remaining } else { size32 };
                (size >= HEADER_LENGTH as u64 && size <= remaining).then_some(AtomHeader {
                    kind,
                    header_length: HEADER_LENGTH as u8,
                    size,
                })
            }
        }

        fn header_and_remaining() -> impl Strategy<Value = (Vec<u8>, u64)> {
            let kind = proptest::array::uniform4(any::<u8>());
            let ordinary_sizes = prop_oneof![
                Just(0u32),
                Just(7),
                Just(8),
                Just(15),
                Just(16),
                Just(24),
                any::<u32>(),
            ];
            let extended_sizes = prop_oneof![
                Just(0u64),
                Just(1),
                Just(7),
                Just(8),
                Just(15),
                Just(16),
                Just(24),
                Just(u64::MAX),
                any::<u64>(),
            ];
            let headers = prop_oneof![
                (kind, ordinary_sizes).prop_map(|(kind, size)| {
                    let mut bytes = vec![0u8; LARGE_HEADER_LENGTH];
                    bytes[..4].copy_from_slice(&size.to_be_bytes());
                    bytes[4..HEADER_LENGTH].copy_from_slice(&kind);
                    (bytes, u64::from(size))
                }),
                (kind, extended_sizes).prop_map(|(kind, size)| {
                    let mut bytes = vec![0u8; LARGE_HEADER_LENGTH];
                    bytes[..4].copy_from_slice(&1u32.to_be_bytes());
                    bytes[4..HEADER_LENGTH].copy_from_slice(&kind);
                    bytes[HEADER_LENGTH..LARGE_HEADER_LENGTH].copy_from_slice(&size.to_be_bytes());
                    (bytes, size)
                }),
            ];
            let lengths = prop_oneof![
                Just(0usize),
                Just(7),
                Just(8),
                Just(15),
                Just(16),
                0..=24usize
            ];
            (headers, lengths).prop_flat_map(|((mut bytes, size), length)| {
                bytes.resize(length, 0);
                let remaining = prop_oneof![
                    Just(size.saturating_sub(1)),
                    Just(size),
                    Just(size.saturating_add(1)),
                    Just(0u64),
                    Just(7),
                    Just(8),
                    Just(15),
                    Just(16),
                    Just(u64::MAX),
                    0..=64u64,
                    any::<u64>(),
                ];
                (Just(bytes), remaining)
            })
        }

        proptest! {
            #[test]
            fn matches_the_box_header_model((bytes, remaining) in header_and_remaining()) {
                // Act
                let parsed = parse_atom_header(&bytes, remaining).ok();

                // Assert
                prop_assert_eq!(
                    parsed,
                    model(&bytes, remaining),
                    "bytes {:?}, remaining {}",
                    bytes,
                    remaining
                );
            }
        }
    }
}
