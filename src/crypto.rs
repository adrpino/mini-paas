#![allow(dead_code)]

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use rand::{Rng, rng};
use secrecy::{ExposeSecret, SecretString};

use crate::error::AppError;

/// Encrypts a plaintext string using ChaCha20-Poly1305.
/// Returns a tuple containing the (encrypted_bytes, nonce_bytes).
pub fn encrypt_secret(
    master_key: &SecretString,
    plaintext: &str,
) -> Result<(Vec<u8>, Vec<u8>), AppError> {
    let key_bytes = master_key.expose_secret().as_bytes();
    if key_bytes.len() != 32 {
        return Err(AppError(
            "Master key must be exactly 32 bytes long".to_string(),
        ));
    }

    let cipher = ChaCha20Poly1305::new_from_slice(key_bytes)
        .map_err(|e| AppError(format!("Invalid key length: {}", e)))?;

    // Generate a secure random 96-bit nonce
    let mut nonce_bytes = [0u8; 12];
    rng().fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);

    let ciphertext = cipher
        .encrypt(nonce, plaintext.as_bytes())
        .map_err(|e| AppError(format!("Encryption failed: {}", e)))?;

    Ok((ciphertext, nonce_bytes.to_vec()))
}

/// Decrypts a ciphertext byte array back into a SecretString.
pub fn decrypt_secret(
    master_key: &SecretString,
    ciphertext: &[u8],
    nonce_bytes: &[u8],
) -> Result<SecretString, AppError> {
    let key_bytes = master_key.expose_secret().as_bytes();
    if key_bytes.len() != 32 {
        return Err(AppError(
            "Master key must be exactly 32 bytes long".to_string(),
        ));
    }

    let cipher = ChaCha20Poly1305::new_from_slice(key_bytes)
        .map_err(|e| AppError(format!("Invalid key length: {}", e)))?;

    let nonce = Nonce::from_slice(nonce_bytes);

    let plaintext_bytes = cipher
        .decrypt(nonce, ciphertext)
        .map_err(|e| AppError(format!("Decryption failed: {}", e)))?;

    let plaintext = String::from_utf8(plaintext_bytes)
        .map_err(|e| AppError(format!("Decrypted bytes are not valid UTF-8: {}", e)))?;

    Ok(SecretString::from(plaintext))
}

/// Converts a slice of bytes into a hexadecimal string.
pub fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encryption_roundtrip() {
        let key = SecretString::from("01234567890123456789012345678901".to_string());
        let original_secret = "my_super_secret_database_password";

        let (ciphertext, nonce) = encrypt_secret(&key, original_secret).unwrap();
        assert_ne!(ciphertext, original_secret.as_bytes());

        let decrypted = decrypt_secret(&key, &ciphertext, &nonce).unwrap();
        assert_eq!(decrypted.expose_secret(), original_secret);
    }

    #[test]
    fn test_empty_secret_roundtrip() {
        let key = SecretString::from("01234567890123456789012345678901".to_string());
        let empty_secret = "";

        let (ciphertext, nonce) = encrypt_secret(&key, empty_secret).unwrap();
        let decrypted = decrypt_secret(&key, &ciphertext, &nonce).unwrap();
        assert_eq!(decrypted.expose_secret(), empty_secret);
    }

    #[test]
    fn test_unicode_and_special_chars_secret_roundtrip() {
        let key = SecretString::from("01234567890123456789012345678901".to_string());
        let special_secret = "🔑 Passwórd with spaces, symbols #$%^&*() and emoji: 🚀 ñoño!";

        let (ciphertext, nonce) = encrypt_secret(&key, special_secret).unwrap();
        let decrypted = decrypt_secret(&key, &ciphertext, &nonce).unwrap();
        assert_eq!(decrypted.expose_secret(), special_secret);
    }

    #[test]
    fn test_large_secret_payload_roundtrip() {
        let key = SecretString::from("01234567890123456789012345678901".to_string());
        let large_secret = "A".repeat(100_000); // 100 KB secret

        let (ciphertext, nonce) = encrypt_secret(&key, &large_secret).unwrap();
        let decrypted = decrypt_secret(&key, &ciphertext, &nonce).unwrap();
        assert_eq!(decrypted.expose_secret(), large_secret);
    }

    #[test]
    fn test_invalid_key_length_rejected() {
        let short_key = SecretString::from("too_short_key".to_string());
        let res1 = encrypt_secret(&short_key, "secret");
        assert!(res1.is_err(), "Short key should fail encryption");

        let long_key =
            SecretString::from("this_key_is_way_too_long_and_should_definitely_fail".to_string());
        let res2 = encrypt_secret(&long_key, "secret");
        assert!(res2.is_err(), "Long key should fail encryption");

        let res3 = decrypt_secret(&short_key, b"cipher", &[0u8; 12]);
        assert!(res3.is_err(), "Short key should fail decryption");
    }

    #[test]
    fn test_tampered_ciphertext_fails_decryption() {
        let key = SecretString::from("01234567890123456789012345678901".to_string());
        let (mut ciphertext, nonce) = encrypt_secret(&key, "authentic_data").unwrap();

        // Corrupt a single byte in ciphertext
        if !ciphertext.is_empty() {
            ciphertext[0] ^= 0xFF;
        }

        let res = decrypt_secret(&key, &ciphertext, &nonce);
        assert!(
            res.is_err(),
            "Decryption must fail when ciphertext is tampered with"
        );
    }

    #[test]
    fn test_tampered_nonce_fails_decryption() {
        let key = SecretString::from("01234567890123456789012345678901".to_string());
        let (ciphertext, mut nonce) = encrypt_secret(&key, "authentic_data").unwrap();

        // Corrupt a single byte in nonce
        if !nonce.is_empty() {
            nonce[0] ^= 0xFF;
        }

        let res = decrypt_secret(&key, &ciphertext, &nonce);
        assert!(
            res.is_err(),
            "Decryption must fail when nonce is tampered with"
        );
    }

    #[test]
    fn test_encode_hex() {
        let cases = [
            (vec![], ""),
            (vec![0x00], "00"),
            (vec![0xff], "ff"),
            (vec![0xde, 0xad, 0xbe, 0xef], "deadbeef"),
            (vec![0x01, 0x02, 0x03, 0x09, 0x0a, 0x0f], "010203090a0f"),
        ];

        for (input, expected) in cases {
            assert_eq!(encode_hex(&input), expected);
        }
    }
}
