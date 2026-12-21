use moqt::client::ReceivedObject;
use secure_objects::UnprotectError;

/// Maps an unprotect failure on the catalog track to the reason reported to
/// the page; errors without a page-facing cause return `None`.
pub(crate) fn catalog_decryption_error(error: &UnprotectError) -> Option<&'static str> {
    match error {
        UnprotectError::MissingKeyId => Some("not-encrypted"),
        UnprotectError::UnknownKeyId { .. } | UnprotectError::AuthenticationFailed { .. } => {
            Some("wrong-key")
        }
        _ => None,
    }
}

/// Whether `object` carries a Secure Objects Key ID in its Immutable
/// Properties, which a keyless reader sees as ciphertext.
pub(crate) fn is_encrypted(object: &ReceivedObject) -> bool {
    secure_objects::key_id(&object.extension_headers).is_ok()
}

#[cfg(test)]
mod tests {
    use secure_objects::KeyId;

    use super::*;

    #[test]
    fn catalog_decryption_error_maps_only_page_facing_failures() {
        // Act / Assert
        assert_eq!(
            catalog_decryption_error(&UnprotectError::MissingKeyId),
            Some("not-encrypted")
        );
        assert_eq!(
            catalog_decryption_error(&UnprotectError::UnknownKeyId {
                key_id: KeyId::new(1),
            }),
            Some("wrong-key")
        );
        assert_eq!(
            catalog_decryption_error(&UnprotectError::AuthenticationFailed {
                key_id: KeyId::new(1),
            }),
            Some("wrong-key")
        );
        assert_eq!(
            catalog_decryption_error(&UnprotectError::MalformedPlaintext),
            None
        );
    }
}
