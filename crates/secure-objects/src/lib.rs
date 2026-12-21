//! End-to-end object encryption for MoQT Secure Objects
//! (`draft-ietf-moq-secure-objects-01`) over MoQT draft-18 object framing.

mod cipher;
mod error;
mod framing;
mod keys;

pub use cipher::DerivedTrackKey;
pub use error::{InvalidTrackName, KeyError, ProtectError, UnprotectError};
pub use framing::{
    FullTrackName, ObjectMetadata, PlainObject, ProtectResult, ProtectedObject, UnprotectedObject,
    has_key_id,
};
pub use keys::{CipherSuite, KeyId, KeyUsage, NamespaceKeySet, TrackBaseKey};
