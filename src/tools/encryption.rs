//! Encryption of encrypted libraries.
//!
//! The implementation lives in the shared `redseat-crypto` crate, so the server
//! and its clients read and write the same bytes. Tests and test vectors are there.

pub use redseat_crypto::tokio::{
    AesTokioDecryptStream, AesTokioEncryptStream, CtrDecryptReader, CtrEncryptWriter, decrypt_file,
    encrypt_file,
};
pub use redseat_crypto::{
    CTR_NONCE_SIZE, ceil_to_multiple_of_16, ctr_encrypted_size, derive_key,
    estimated_encrypted_size, random_iv, string_to_fixed_bytes,
};
