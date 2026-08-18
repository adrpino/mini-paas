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
        // A 32-byte key is required for ChaCha20
        let key = SecretString::from("01234567890123456789012345678901".to_string());
        let original_secret = "my_super_secret_database_password";

        let (ciphertext, nonce) = encrypt_secret(&key, original_secret).unwrap();

        // Ensure it's actually encrypted
        assert_ne!(ciphertext, original_secret.as_bytes());

        let decrypted = decrypt_secret(&key, &ciphertext, &nonce).unwrap();
        assert_eq!(decrypted.expose_secret(), original_secret);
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
