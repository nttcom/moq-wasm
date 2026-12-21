//! End-to-end object encryption for MoQT Secure Objects
//! (`draft-ietf-moq-secure-objects-01`) over MoQT draft-18 object framing.
//!
//! [`DerivedTrackKey::protect`] encrypts and authenticates a MoQT object payload
//! and its LOC properties, and [`DerivedTrackKey::unprotect`] reverses that.
//! [`DerivedTrackKey`] caches the HKDF-derived key and salt and bills encrypted
//! blocks to a shared [`KeyUsage`].

mod cipher;
mod error;
mod framing;
mod keys;

pub use cipher::DerivedTrackKey;
pub use error::{InvalidTrackName, KeyError, ProtectError, UnprotectError};
pub use framing::{
    FullTrackName, ObjectMetadata, PartitionedHeaders, PlainObject, ProtectResult, ProtectedObject,
    UnprotectedObject, has_key_id, partition_loc_headers,
};
pub use keys::{CipherSuite, KeyId, KeyUsage, NamespaceKeySet, TrackBaseKey};
