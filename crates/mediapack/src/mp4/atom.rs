use std::iter;

use anyhow::{Result, ensure};

pub(crate) const HEADER_LENGTH: usize = 8;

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
        String::from_utf8_lossy(kind)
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
}
