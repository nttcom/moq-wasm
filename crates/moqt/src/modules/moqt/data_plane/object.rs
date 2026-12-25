pub mod canonical_object;
pub mod datagram_field;
pub mod decode_error;
pub mod extension_headers;
pub mod fetch;
pub mod object_datagram;
pub mod object_status;
pub mod subgroup;
pub mod unencodable_object;

use decode_error::DecodeError;

/// Resource-limit cap on peer-declared payload/extension length (draft-14 §12.1,
/// draft-18 §13.5).
pub(crate) const MAX_WIRE_DECLARED_LENGTH: u64 = 16 * 1024 * 1024;

/// Cap on one object's extension headers (draft-14) or properties (draft-18)
/// block. Decoding takes about 20 bytes of memory per wire byte. It is not
/// 64 KiB because one Key-Value-Pair may hold a value of 2^16-1 bytes.
pub(crate) const MAX_EXTENSIONS_LENGTH: u64 = 128 * 1024;

/// Compares the `u64` before the cast, since `as usize` truncates on a 32-bit target.
pub(crate) fn declared_length(length: u64) -> Result<usize, DecodeError> {
    if length > MAX_WIRE_DECLARED_LENGTH {
        return Err(DecodeError::Fatal(format!(
            "declared length {length} exceeds {MAX_WIRE_DECLARED_LENGTH}"
        )));
    }
    Ok(length as usize)
}
