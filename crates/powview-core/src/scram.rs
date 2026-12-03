//! SCRAM-SHA-256 password verifiers.
//!
//! Port of `src/server/scram.server.ts`. pow/view computes the verifier itself
//! so a plain-text password never reaches PostgreSQL: PostgreSQL 10 and newer
//! store a value that already has the `SCRAM-SHA-256$...` shape as is.
//!
//! The password is NFKC-normalized before PBKDF2, which is what PostgreSQL's
//! SASLprep does for ordinary text. PBKDF2-HMAC-SHA256 uses the reference's
//! parameters (4096 iterations, 32-byte key, 16-byte random salt), and the
//! verifier is formatted exactly like the reference:
//!
//! ```text
//! SCRAM-SHA-256$<iterations>:<salt>$<StoredKey>:<ServerKey>
//! ```
//!
//! where the three variable parts are standard base64 (with padding), matching
//! `Buffer#toString('base64')`. The pinned vectors in the tests were produced
//! by the TypeScript implementation under Bun 1.4.4.

use base64::Engine as _;
use hmac::{Hmac, KeyInit as _, Mac as _};
use sha2::{Digest as _, Sha256};
use unicode_normalization::UnicodeNormalization as _;

/// The iteration count PostgreSQL uses by default (`scram_iterations` is 4096
/// in the server), and the one the reference passes.
pub const ITERATIONS: u32 = 4096;

/// The salt length of a new verifier, matching `randomBytes(16)`.
pub const SALT_LENGTH: usize = 16;

/// Generating a new verifier failed.
#[derive(Debug)]
pub enum ScramError {
    /// The operating system's random source failed.
    Random(getrandom::Error),
}

impl std::fmt::Display for ScramError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Random(error) => write!(formatter, "could not generate a SCRAM salt: {error}"),
        }
    }
}

impl std::error::Error for ScramError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Random(error) => Some(error),
        }
    }
}

/// The verifier for `password` with a given salt, in PostgreSQL's format.
///
/// `iterations` is the PBKDF2 round count written into the verifier; the
/// reference's default is [`ITERATIONS`]. The password is NFKC-normalized
/// first, like `String#normalize('NFKC')`.
pub fn scram_verifier_with_salt(password: &str, salt: &[u8], iterations: u32) -> String {
    let normalized: String = password.nfkc().collect();
    let mut salted_password = [0_u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(
        normalized.as_bytes(),
        salt,
        iterations,
        &mut salted_password,
    );
    let client_key = hmac_sha256(&salted_password, b"Client Key");
    let stored_key = Sha256::digest(&client_key);
    let server_key = hmac_sha256(&salted_password, b"Server Key");

    let base64 = base64::engine::general_purpose::STANDARD;
    format!(
        "SCRAM-SHA-256${iterations}:{}${}:{}",
        base64.encode(salt),
        base64.encode(stored_key),
        base64.encode(server_key)
    )
}

/// A new verifier for `password` with a random 16-byte salt.
pub fn scram_sha256_verifier(password: &str) -> Result<String, ScramError> {
    let mut salt = [0_u8; SALT_LENGTH];
    getrandom::fill(&mut salt).map_err(ScramError::Random)?;
    Ok(scram_verifier_with_salt(password, &salt, ITERATIONS))
}

/// HMAC-SHA256 of `message` under `key`. HMAC accepts keys of any length.
fn hmac_sha256(key: &[u8], message: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts keys of any length");
    mac.update(message);
    mac.finalize().into_bytes().to_vec()
}

/// Parses a verifier into its parts: `(iterations, salt, stored key, server key)`.
#[cfg(test)]
fn parse_verifier(verifier: &str) -> (u32, String, String, String) {
    let rest = verifier
        .strip_prefix("SCRAM-SHA-256$")
        .expect("verifier prefix");
    let (parameters, keys) = rest.split_once('$').expect("parameter separator");
    let (iterations, salt) = parameters.split_once(':').expect("iteration separator");
    let (stored_key, server_key) = keys.split_once(':').expect("key separator");
    (
        iterations.parse().expect("iteration count"),
        salt.to_owned(),
        stored_key.to_owned(),
        server_key.to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SALT: [u8; 16] = [
        0x5b, 0x6d, 0x99, 0x68, 0x9d, 0x12, 0x35, 0x8e, 0xec, 0xa0, 0x4b, 0x16, 0xfa, 0x06, 0x81,
        0x9a,
    ];

    /// Verifiers produced by `src/server/scram.server.ts` under Bun 1.4.4.
    const ORACLES: [(&str, &str, u32, &str); 9] = [
        (
            "pencil",
            "W22ZaJ0SNY7soEsUEjb6gQ==",
            4096,
            "SCRAM-SHA-256$4096:W22ZaJ0SNY7soEsUEjb6gQ==$WG5d8oPm3OtcPnkdi4Uo7BkeZkBFzpcXkuLmtbsT4qY=:wfPLwcE6nTWhTAmQ7tl2KeoiWGPlZqQxSrmfPwDl2dU=",
        ),
        (
            "correct horse battery staple",
            "AAECAwQFBgcICQoLDA0ODw==",
            4096,
            "SCRAM-SHA-256$4096:AAECAwQFBgcICQoLDA0ODw==$ONYbSJBXtKl6bP6PVqw8pm9e7EiacprLnoUQPFS80Hw=:IPOtHuGJ2HifEQg74W2XXqqCrCyQG55GbPRHa6g6n9w=",
        ),
        (
            "password",
            "/wCAf/4BAgOlWhAgMEBQYA==",
            1000,
            "SCRAM-SHA-256$1000:/wCAf/4BAgOlWhAgMEBQYA==$BOqw/UlURxTHCzYiX6mXb1hxuxGjjX2TzNR+KSoV3+E=:9zM3zJJhLWMfp2OmLNrtkh1HQ0b6wCnXJ3O9sFGcvYg=",
        ),
        (
            "e\u{301}",
            "c2FsdC1zYWx0LXNhbHQtc2E=",
            4096,
            "SCRAM-SHA-256$4096:c2FsdC1zYWx0LXNhbHQtc2E=$r8DUbxUc1hSSN4JRkE7e46UTErainSfy1iJxOTdrstY=:HYwhTS4Py4eSK0pBRoIQUjNZpRrosG3taaR/SCBM2n4=",
        ),
        (
            "\u{e9}",
            "c2FsdC1zYWx0LXNhbHQtc2E=",
            4096,
            "SCRAM-SHA-256$4096:c2FsdC1zYWx0LXNhbHQtc2E=$r8DUbxUc1hSSN4JRkE7e46UTErainSfy1iJxOTdrstY=:HYwhTS4Py4eSK0pBRoIQUjNZpRrosG3taaR/SCBM2n4=",
        ),
        (
            "\u{ff21}\u{ff22}\u{ff23}",
            "YW5vdGhlci1zYWx0LTE2Yg==",
            10000,
            "SCRAM-SHA-256$10000:YW5vdGhlci1zYWx0LTE2Yg==$JftebHNS6PHxP6up29iBKjAjQFEKspCV6KeeVwaO0HQ=:5nVT4+VduRH1POxBN0/GXV9kkh9fmiObPD2w7h21POA=",
        ),
        (
            "\u{fb03}\u{fb01}\u{2460}\u{2163}",
            "dW5pY29kZS10ZXN0cy0wMQ==",
            4096,
            "SCRAM-SHA-256$4096:dW5pY29kZS10ZXN0cy0wMQ==$g+F29YVuvsVVqPLpXyb/UogVl56eA1bZ3Iz9aBHlbFA=:ysKgSQ9iNH2JSi7rVNKu2nzctLsb+CjXS3+i2ti7pjY=",
        ),
        (
            "pa\u{df}word \u{1f4a9} \u{d55c}\u{ae00}",
            "ZW1vamktc2FsdC12YWx1ZQ==",
            4096,
            "SCRAM-SHA-256$4096:ZW1vamktc2FsdC12YWx1ZQ==$smPkAwQnPlMalwuUtUwmkf3psQsBwkkLIOYmQd4FE9E=:XfF4DslXLFEbxeMGeu6GT+rcDBAwPtab4kdIS/Hko8M=",
        ),
        (
            "",
            "ZW1wdHktcGFzc3dvcmQhIQ==",
            4096,
            "SCRAM-SHA-256$4096:ZW1wdHktcGFzc3dvcmQhIQ==$anVvE5oScC4jUFkIiu8I2LRLFvxDJFHgoLot5uh1s4M=:Aukx6Egg8Qs+yM9XUFhsvifV4ZLxZ1sz2ax1MrwaGOY=",
        ),
    ];

    #[test]
    fn matches_the_typescript_oracle_for_a_long_password() {
        let salt = base64::engine::general_purpose::STANDARD
            .decode("bG9uZy1wYXNzd29yZC0xNg==")
            .expect("oracle salt");
        assert_eq!(
            scram_verifier_with_salt(&"a".repeat(1000), &salt, 4096),
            "SCRAM-SHA-256$4096:bG9uZy1wYXNzd29yZC0xNg==$0GakXhYxICfywJV2dnLO7lJFC+0TbGpbvhg57CJQQ8I=:AWHv05FE8yRIrXdsmgBO1TJ9D80QX2dEIFuK8eo3ovY="
        );
    }

    #[test]
    fn matches_the_typescript_oracles() {
        for (password, salt, iterations, expected) in ORACLES {
            let salt = base64::engine::general_purpose::STANDARD
                .decode(salt)
                .expect("oracle salt");
            assert_eq!(
                scram_verifier_with_salt(password, &salt, iterations),
                expected,
                "password {password:?}"
            );
        }
    }

    #[test]
    fn matches_the_published_rfc_7677_stored_key() {
        let salt = base64::engine::general_purpose::STANDARD
            .decode("W22ZaJ0SNY7soEsUEjb6gQ==")
            .expect("published salt");
        let (iterations, salt_out, stored_key, server_key) =
            parse_verifier(&scram_verifier_with_salt("pencil", &salt, 4096));
        assert_eq!(iterations, 4096);
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(salt_out)
                .expect("salt"),
            salt
        );
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(stored_key)
                .expect("stored key"),
            base64::engine::general_purpose::STANDARD
                .decode("WG5d8oPm3OtcPnkdi4Uo7BkeZkBFzpcXkuLmtbsT4qY=")
                .expect("published stored key")
        );
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(server_key)
                .expect("server key")
                .len(),
            32
        );
    }

    #[test]
    fn new_verifiers_use_the_reference_format_and_a_fresh_salt() {
        let first = scram_sha256_verifier("s3cret").expect("random salt");
        let second = scram_sha256_verifier("s3cret").expect("random salt");
        assert_ne!(first, second);
        for verifier in [&first, &second] {
            let (iterations, salt, stored_key, server_key) = parse_verifier(verifier);
            assert_eq!(iterations, ITERATIONS);
            assert_eq!(
                base64::engine::general_purpose::STANDARD
                    .decode(salt)
                    .expect("salt")
                    .len(),
                SALT_LENGTH
            );
            assert_eq!(
                base64::engine::general_purpose::STANDARD
                    .decode(stored_key)
                    .expect("stored key")
                    .len(),
                32
            );
            assert_eq!(
                base64::engine::general_purpose::STANDARD
                    .decode(server_key)
                    .expect("server key")
                    .len(),
                32
            );
        }
    }

    #[test]
    fn nfkc_makes_composed_decomposed_and_compatibility_forms_equal() {
        assert_eq!(
            scram_verifier_with_salt("e\u{301}", &SALT, ITERATIONS),
            scram_verifier_with_salt("\u{e9}", &SALT, ITERATIONS)
        );
        assert_eq!(
            scram_verifier_with_salt("\u{ff21}\u{ff22}\u{ff23}", &SALT, ITERATIONS),
            scram_verifier_with_salt("ABC", &SALT, ITERATIONS)
        );
    }

    #[test]
    fn empty_salts_and_unusual_iteration_counts_still_format() {
        let verifier = scram_verifier_with_salt("x", &[], 1);
        assert!(verifier.starts_with("SCRAM-SHA-256$1:$"));
        let (iterations, salt, stored_key, server_key) = parse_verifier(&verifier);
        assert_eq!(iterations, 1);
        assert_eq!(salt, "");
        assert_eq!(stored_key.len(), 44);
        assert_eq!(server_key.len(), 44);
    }
}
