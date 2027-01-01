use moqt::client::ReceivedObject;
use secure_objects::UnprotectError;

pub(crate) fn catalog_decryption_error(error: &UnprotectError) -> &'static str {
    match error {
        UnprotectError::MissingKeyId => "not-encrypted",
        UnprotectError::UnknownKeyId { .. } | UnprotectError::AuthenticationFailed { .. } => {
            "wrong-key"
        }
        _ => "malformed",
    }
}

pub(crate) fn is_encrypted(object: &ReceivedObject) -> bool {
    secure_objects::key_id(&object.extension_headers).is_ok()
}

#[cfg(test)]
mod tests {
    use secure_objects::KeyId;

    use super::*;

    #[test]
    fn catalog_decryption_error_names_every_failure_for_the_page() {
        // Act / Assert
        assert_eq!(
            catalog_decryption_error(&UnprotectError::MissingKeyId),
            "not-encrypted"
        );
        assert_eq!(
            catalog_decryption_error(&UnprotectError::UnknownKeyId {
                key_id: KeyId::new(1),
            }),
            "wrong-key"
        );
        assert_eq!(
            catalog_decryption_error(&UnprotectError::AuthenticationFailed {
                key_id: KeyId::new(1),
            }),
            "wrong-key"
        );
        for malformed in [
            UnprotectError::MalformedPlaintext,
            UnprotectError::MalformedImmutableProperties,
            UnprotectError::ObjectIdOutOfRange {
                object_id: u64::MAX,
            },
        ] {
            assert_eq!(catalog_decryption_error(&malformed), "malformed");
        }
    }
}
