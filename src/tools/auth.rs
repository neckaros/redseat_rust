use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jsonwebtoken::errors::ErrorKind;
use jsonwebtoken::{
    Algorithm, DecodingKey, EncodingKey, Validation, decode, decode_header, encode,
};
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use strum_macros::EnumString;
use tokio::sync::OnceCell;
use zeroize::Zeroizing;

use crate::error::Error;
use crate::error::Result;
use crate::model::users::UserRole;
use crate::server::{get_server_file_path, get_server_file_string, write_server_file};
use crate::tools::log::{LogServiceType, log_error};

#[derive(Debug, Serialize, Deserialize)]
pub struct Claims {
    pub(crate) sub: String,
    pub(crate) name: String,
    pub(crate) aud: String,
    pub(crate) exp: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ClaimsLocal {
    pub(crate) cr: String,
    pub(crate) kind: ClaimsLocalType,
    pub(crate) exp: u64,
}
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, strum_macros::Display, EnumString)]
#[strum(serialize_all = "camelCase")]
#[serde(rename_all = "camelCase")]
pub enum ClaimsLocalType {
    File(String, String),
    RequestUrl(String),
    /// A processed request the server keeps (`model::shared_requests`): its library and
    /// its id.
    SharedRequest(String, String),
    UserRole(UserRole),
    Admin,
}
impl ClaimsLocal {
    pub fn generate_seconds(delay_in_seconds: u64) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + delay_in_seconds
    }
}

/// Cloud keys trusted for user tokens, each pinned to its algorithm: the algorithm a token
/// declares only selects a key, it never changes how that key is used.
/// - `pubkey.pem`: the RSA key the cloud signs with today (RS256).
/// - `cloud_es384.pem`: its ECDSA P-384 replacement (ES384). The RSA key goes once the cloud
///   signs every token with it.
static CLOUD_KEYS: LazyLock<Vec<(Algorithm, DecodingKey)>> = LazyLock::new(|| {
    vec![
        (
            Algorithm::RS256,
            DecodingKey::from_rsa_pem(include_bytes!("pubkey.pem"))
                .expect("Invalid embedded cloud RSA key"),
        ),
        (
            Algorithm::ES384,
            DecodingKey::from_ec_pem(include_bytes!("cloud_es384.pem"))
                .expect("Invalid embedded cloud P-384 key"),
        ),
    ]
});

/// Verifies a user token issued by the cloud for `server`.
pub fn verify(token: &str, server: &str) -> Result<Claims> {
    verify_with_keys(token, server, &CLOUD_KEYS)
}

fn verify_with_keys(
    token: &str,
    server: &str,
    keys: &[(Algorithm, DecodingKey)],
) -> Result<Claims> {
    let header = decode_header(token).map_err(|_| Error::AuthFailTokenWrongFormat)?;
    let (algorithm, key) = keys
        .iter()
        .find(|(algorithm, _)| *algorithm == header.alg)
        .ok_or(Error::AuthFailInvalidToken)?;
    let mut validation = Validation::new(*algorithm);
    validation.set_audience(&[server]);
    decode::<Claims>(token, key, &validation)
        .map(|data| data.claims)
        .map_err(token_error)
}

fn token_error(error: jsonwebtoken::errors::Error) -> Error {
    match error.kind() {
        ErrorKind::InvalidToken => Error::AuthFailTokenWrongFormat,
        ErrorKind::ExpiredSignature => Error::AuthFailExpiredToken,
        ErrorKind::InvalidAudience => Error::AuthFailNotForThisServer,
        _ => Error::AuthFailInvalidToken,
    }
}

/// Key of the tokens this server signs for itself (share links, internal requests): 32 random
/// bytes in base64, generated on first start. The server alone signs and checks them, so a
/// shared secret does it: no public key for a quantum computer to break, and short links.
const LOCAL_KEY_FILE: &str = "jwt-hs256.key";
const LOCAL_KEY_SIZE: usize = 32;
/// The key pairs of older versions (RSA-2048, then P-384), deleted once the key exists. Tokens
/// they signed live 6 hours at most, so they are simply no longer accepted.
const LEGACY_LOCAL_KEY_FILES: [&str; 3] = ["private.pem", "pubkey.pem", "jwt-es384.pem"];
const LOCAL_ALGORITHM: Algorithm = Algorithm::HS256;

struct LocalKeys {
    encoding: EncodingKey,
    decoding: DecodingKey,
}

static LOCAL_KEYS: OnceCell<LocalKeys> = OnceCell::const_new();

async fn local_keys() -> Result<&'static LocalKeys> {
    LOCAL_KEYS.get_or_try_init(load_or_create_local_keys).await
}

/// Loads the local signing key, creating it on first start. Called at startup so a
/// problem shows in the log right away.
pub async fn init_local_keys() -> Result<()> {
    local_keys().await.map(|_| ())
}

async fn load_or_create_local_keys() -> Result<LocalKeys> {
    let text = match get_server_file_string(LOCAL_KEY_FILE).await? {
        Some(text) => Zeroizing::new(text),
        None => {
            let text = new_local_key()?;
            write_server_file(LOCAL_KEY_FILE, text.as_bytes()).await?;
            text
        }
    };
    let keys = local_keys_from_text(&text)?;
    remove_legacy_local_keys().await;
    Ok(keys)
}

fn new_local_key() -> Result<Zeroizing<String>> {
    let mut key = Zeroizing::new([0u8; LOCAL_KEY_SIZE]);
    OsRng
        .try_fill_bytes(key.as_mut_slice())
        .map_err(|e| Error::Error(format!("Unable to create the signing key: {e}")))?;
    Ok(Zeroizing::new(STANDARD.encode(key.as_slice())))
}

/// Refuses a key of another size: a truncated file must not sign with a guessable key.
fn local_keys_from_text(text: &str) -> Result<LocalKeys> {
    let invalid = || Error::Error(format!("Invalid signing key {LOCAL_KEY_FILE}"));
    let key = Zeroizing::new(STANDARD.decode(text.trim()).map_err(|_| invalid())?);
    if key.len() != LOCAL_KEY_SIZE {
        return Err(invalid());
    }
    Ok(LocalKeys {
        encoding: EncodingKey::from_secret(&key),
        decoding: DecodingKey::from_secret(&key),
    })
}

async fn remove_legacy_local_keys() {
    for name in LEGACY_LOCAL_KEY_FILES {
        let Ok(path) = get_server_file_path(name).await else {
            continue;
        };
        if let Err(error) = tokio::fs::remove_file(&path).await {
            if error.kind() != std::io::ErrorKind::NotFound {
                log_error(
                    LogServiceType::Other,
                    format!("Unable to delete the old signing key {name}: {error}"),
                );
            }
        }
    }
}

pub async fn verify_local(token: &str) -> Result<ClaimsLocal> {
    verify_local_with_key(token, &local_keys().await?.decoding)
}

fn verify_local_with_key(token: &str, key: &DecodingKey) -> Result<ClaimsLocal> {
    decode::<ClaimsLocal>(token, key, &Validation::new(LOCAL_ALGORITHM))
        .map(|data| data.claims)
        .map_err(token_error)
}

pub async fn sign_local(claims: ClaimsLocal) -> Result<String> {
    sign_local_with_key(&claims, &local_keys().await?.encoding)
}

fn sign_local_with_key(claims: &ClaimsLocal, key: &EncodingKey) -> Result<String> {
    encode(&jsonwebtoken::Header::new(LOCAL_ALGORITHM), claims, key).or(Err(Error::AuthFail))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{KeyPair, PKCS_ECDSA_P384_SHA384};

    #[test]
    fn verifytoken() {
        let claims = verify("eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJURVNUVVNFUiIsIm5hbWUiOiJuZWNrYXJvcyIsImF1ZCI6IkZPUlRFU1RPTkxZIiwiaWF0IjoxNzA2NTM5MDMyLCJleHAiOjk3MDY1NjA2MzJ9.kpc4EKQuosxlaouTOyp-bWsTHQLGUh3Om1uFX95P5loskwSzuDPw87KfGENr1vqMEiQ08S5J-6fLNQUGVn35Jq6HFzRVPuu3MThZHjh3DuY1kkXBJLfnRgMSQYC5dKosfkXSduQ82N_lN6JZSKWvbxSqVuEpRPA1ws854iUlasE1lzqMQXT3goT0p8FNSg7IqkUl39MEqR350nCNwP72igI9A8V71K-dzbf_xqvKauN1xomxQbHV-OWZ2gzbcRMwAIbTq150WKarTLQxLqKqG-Cm_dfABmaHoefXvW7BTNW-OAwy9S0zOhPZqkAF6u55k2tWdDbi5hZ6WsbcGvh6oA", "FORTESTONLY").unwrap();
        assert_eq!(claims.name, "neckaros");
        assert_eq!(claims.sub, "TESTUSER");
        assert_eq!(claims.exp, 9706560632u64);
    }

    #[test]
    fn expired_token() {
        let _error = verify("eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJURVNUVVNFUiIsIm5hbWUiOiJuZWNrYXJvcyIsImF1ZCI6IkZPUlRFU1RPTkxZIiwiaWF0IjoxNzA2NTM5MDMyLCJleHAiOjE2MDY1NjA2MzJ9.GcgyBNU_4endKOmRWEzNdG1znRChN9D4iz_BGVbdQxy_5uMtF2hSBWGdBZ2iG--YOFnbpwNalhIJkFHDWnOMQm7h8pCbitWBmYy693nOYp7H7CoMJ3PKFq8uPhcfkqfXNsH4V0TI4Y1iGkdgf_35FYKmOFSW7_xGMyyh0OHaWSpiIeggAd5tb7laj1wyM2Vb15KpMVuL-6xCkxBBmBMQEjM00Cl24_yfvrDs9sZsvgyMIZU4IaSDqjmrvuQogSuIIzrNxhyLI_jNQffT3OaQ3qRoTAULrgiJGP8PfZADER1099uabCv41U9ZJiYbrK5tZUxknVEkMwJsDWtvL3P1kg", "FORTESTONLY")
        .unwrap_err();

        //assert_eq!(error, Error::AuthFailExpiredToken);
    }

    #[test]
    fn forotherserver_token() {
        let _error = verify("eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJURVNUVVNFUiIsIm5hbWUiOiJuZWNrYXJvcyIsImF1ZCI6IkZPUlRFU1RPTkxZIiwiaWF0IjoxNzA2NTM5MDMyLCJleHAiOjk3MDY1NjA2MzJ9.kpc4EKQuosxlaouTOyp-bWsTHQLGUh3Om1uFX95P5loskwSzuDPw87KfGENr1vqMEiQ08S5J-6fLNQUGVn35Jq6HFzRVPuu3MThZHjh3DuY1kkXBJLfnRgMSQYC5dKosfkXSduQ82N_lN6JZSKWvbxSqVuEpRPA1ws854iUlasE1lzqMQXT3goT0p8FNSg7IqkUl39MEqR350nCNwP72igI9A8V71K-dzbf_xqvKauN1xomxQbHV-OWZ2gzbcRMwAIbTq150WKarTLQxLqKqG-Cm_dfABmaHoefXvW7BTNW-OAwy9S0zOhPZqkAF6u55k2tWdDbi5hZ6WsbcGvh6oA", "SPECIFICSERVER")
        .unwrap_err();

        //assert_eq!(error, Error::AuthFailNotForThisServer);
    }

    fn p384_keys() -> (EncodingKey, DecodingKey) {
        let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P384_SHA384).unwrap();
        (
            EncodingKey::from_ec_pem(key_pair.serialize_pem().as_bytes()).unwrap(),
            DecodingKey::from_ec_pem(key_pair.public_key_pem().as_bytes()).unwrap(),
        )
    }

    fn cloud_claims(aud: &str) -> Claims {
        Claims {
            sub: "TESTUSER".to_string(),
            name: "tester".to_string(),
            aud: aud.to_string(),
            exp: ClaimsLocal::generate_seconds(60),
        }
    }

    #[test]
    fn embedded_cloud_keys_load() {
        assert_eq!(CLOUD_KEYS.len(), 2);
    }

    /// Signed by the cloud (Node `jsonwebtoken`) with the real P-384 key, audience
    /// `FORTESTONLY`, never expires.
    #[test]
    fn es384_cloud_token_from_the_cloud_key() {
        let claims = verify("eyJhbGciOiJFUzM4NCIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJURVNUVVNFUiIsIm5hbWUiOiJuZWNrYXJvcyIsImF1ZCI6IkZPUlRFU1RPTkxZIiwiZXhwIjo5NzA2NTYwNjMyfQ.1ClgQUWDX2bhxkbkqDgNlvEulXJQmUWCvymOLpaP6m4_rpRDHXL96EjIJre4A_hJneQqn6Wky1tnSlvMWhQbf9N8p6NIVKcaSxO8Nh93zmcUEtUrh-m2zFlLQiwi5-lP", "FORTESTONLY").unwrap();
        assert_eq!(claims.sub, "TESTUSER");
        assert_eq!(claims.name, "neckaros");
    }

    #[test]
    fn es384_cloud_token() {
        let (encoding, decoding) = p384_keys();
        let keys = vec![(Algorithm::ES384, decoding)];
        let header = jsonwebtoken::Header::new(Algorithm::ES384);
        let token = encode(&header, &cloud_claims("SERVER"), &encoding).unwrap();
        assert_eq!(
            verify_with_keys(&token, "SERVER", &keys).unwrap().sub,
            "TESTUSER"
        );
        assert!(matches!(
            verify_with_keys(&token, "OTHER", &keys),
            Err(Error::AuthFailNotForThisServer)
        ));
    }

    #[test]
    fn token_algorithm_must_match_a_trusted_key() {
        let (_, decoding) = p384_keys();
        let keys = vec![(Algorithm::ES384, decoding)];
        // HS256 with the public key as the secret (algorithm confusion) is refused.
        let public = include_bytes!("cloud_es384.pem");
        let token = encode(
            &jsonwebtoken::Header::new(Algorithm::HS256),
            &cloud_claims("SERVER"),
            &EncodingKey::from_secret(public),
        )
        .unwrap();
        assert!(verify_with_keys(&token, "SERVER", &keys).is_err());
        assert!(verify(&token, "SERVER").is_err());
    }

    #[test]
    fn local_token_round_trip() {
        let keys = local_keys_from_text(&new_local_key().unwrap()).unwrap();
        let claims = ClaimsLocal {
            cr: "test".to_string(),
            kind: ClaimsLocalType::Admin,
            exp: ClaimsLocal::generate_seconds(60),
        };
        let token = sign_local_with_key(&claims, &keys.encoding).unwrap();
        assert_eq!(decode_header(&token).unwrap().alg, Algorithm::HS256);
        assert_eq!(
            verify_local_with_key(&token, &keys.decoding).unwrap(),
            claims
        );

        let other = local_keys_from_text(&new_local_key().unwrap()).unwrap();
        assert!(verify_local_with_key(&token, &other.decoding).is_err());
        // Never taken for a user token of the cloud.
        assert!(verify(&token, "SERVER").is_err());
    }

    #[test]
    fn a_damaged_local_key_is_refused() {
        let text = new_local_key().unwrap();
        assert!(local_keys_from_text(&format!("{}\n", text.as_str())).is_ok());
        for damaged in ["", "not base64!", &text[..20]] {
            assert!(local_keys_from_text(damaged).is_err(), "{damaged:?}");
        }
    }
}
