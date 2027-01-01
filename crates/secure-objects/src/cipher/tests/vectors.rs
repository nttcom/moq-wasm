use super::super::{
    KEY_LABEL_PREFIX, SALT_LABEL_PREFIX, TrackMaterial, build_aad, ctr, derive_secret,
    expand_key_and_salt, label, nonce, seal_raw,
};
use super::{decode_hex, metadata, vector_base_key, vector_track};
use crate::keys::{CipherSuite, KeyId, TrackBaseKey};

#[test]
fn appendix_b2_key_derivation_vector() {
    // Arrange
    let track = vector_track();
    let suite = CipherSuite::Aes128GcmSha256_128;
    let key_id = KeyId::new(7);
    let base_key = vector_base_key();
    let TrackBaseKey::Aes128GcmSha256_128(base_key_bytes) = &base_key;

    // Act
    let secret = derive_secret(base_key_bytes);
    let key_label = label(KEY_LABEL_PREFIX, &track, suite, key_id);
    let salt_label = label(SALT_LABEL_PREFIX, &track, suite, key_id);
    let (key, salt) = expand_key_and_salt(&secret, &key_label, &salt_label, suite);

    // Assert
    assert_eq!(
        secret.as_slice(),
        decode_hex("e5e76a372058231c56eedca06436c94e6f6bab38d759687367c92048faf93f18")
    );
    assert_eq!(
        key_label.as_ref(),
        decode_hex(
            "4d4f5120312e3020536563757265204f626a6563747320536563726574206b657920020b6578616d706c652e636f6d0b6d656574696e672d31323305766964656f00040000000000000007"
        )
    );
    assert_eq!(
        salt_label.as_ref(),
        decode_hex(
            "4d4f5120312e30205365637265742073616c7420020b6578616d706c652e636f6d0b6d656574696e672d31323305766964656f00040000000000000007"
        )
    );
    assert_eq!(
        key.as_slice(),
        decode_hex("eb3b95606d7c4775688c121e8f06832c")
    );
    assert_eq!(salt.as_slice(), decode_hex("dc11a8d516c299f44b24be8d"));
}

#[test]
fn appendix_b3_ctr_nonce_and_aad_vectors() {
    // Arrange
    let salt: [u8; 12] = decode_hex("dc11a8d516c299f44b24be8d").try_into().unwrap();
    let key_id_bytes = decode_hex("00020107");
    let vectors = [
        (
            0u64,
            0u32,
            0u8,
            "000000000000000000000000",
            "dc11a8d516c299f44b24be8d",
            "0000000000000000000000000000020107",
        ),
        (
            42,
            1,
            128,
            "000000000000002a00000001",
            "dc11a8d516c299de4b24be8c",
            "000000000000002a000000018000020107",
        ),
        (
            u64::MAX,
            u32::MAX,
            255,
            "ffffffffffffffffffffffff",
            "23ee572ae93d660bb4db4172",
            "ffffffffffffffffffffffffff00020107",
        ),
    ];

    // Act / Assert
    for (group_id, object_id, priority, expected_ctr, expected_nonce, expected_aad) in vectors {
        assert_eq!(
            ctr(group_id, object_id).as_slice(),
            decode_hex(expected_ctr)
        );
        assert_eq!(
            nonce(&salt, group_id, object_id).as_slice(),
            decode_hex(expected_nonce)
        );
        assert_eq!(
            build_aad(group_id, object_id, priority, &key_id_bytes).as_ref(),
            decode_hex(expected_aad)
        );
    }
}

#[test]
fn appendix_b4_raw_aead_vector() {
    // Arrange
    let track = vector_track();
    let key_id = KeyId::new(7);
    let base_key = vector_base_key();
    let metadata = metadata(42, 1, 128);
    let material = TrackMaterial::derive(&track, key_id, &base_key);
    let immutable_bytes = decode_hex("0002010700040872656c61792d6f6b");
    let plaintext =
        decode_hex("0e68656c6c6f2066726f6d206d6f71000a1001000d666f722d657965732d6f6e6c79");

    // Act
    let aad = build_aad(
        metadata.location.group_id,
        u32::try_from(metadata.location.object_id).unwrap(),
        metadata.publisher_priority,
        &immutable_bytes,
    );
    let nonce = material.nonce(metadata.location.group_id, 1);
    let key: [u8; 16] = decode_hex("eb3b95606d7c4775688c121e8f06832c")
        .try_into()
        .unwrap();
    let ciphertext = seal_raw(&key, &nonce, &aad, &plaintext).unwrap();

    // Assert
    assert_eq!(
        material.salt.as_slice(),
        decode_hex("dc11a8d516c299f44b24be8d")
    );
    assert_eq!(nonce.as_slice(), decode_hex("dc11a8d516c299de4b24be8c"));
    assert_eq!(
        aad.as_ref(),
        decode_hex("000000000000002a00000001800002010700040872656c61792d6f6b")
    );
    assert_eq!(
        ciphertext,
        decode_hex(
            "facafee5c450bd140759bdffa6eef6948ae6dbfdb7ba87cf3e161a641b27f952eb4f13b18e351d4e7e344675f0dc96e0cd5e"
        )
    );
}
