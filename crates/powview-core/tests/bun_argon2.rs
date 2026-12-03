//! Spike A: hashes written by Bun's argon2id must verify with the RustCrypto
//! `argon2` crate, because `auth.json` is shared between the two stacks.
//!
//! Every hash below was produced by Bun 1.4.4 (the version in the reference
//! `Dockerfile`) with:
//!
//! ```text
//! bun -e 'console.log(await Bun.password.hash("<password>", { algorithm: "argon2id" }))'
//! ```
//!
//! The first two use Bun's defaults (`m=65536,t=2,p=1`); the third passes
//! explicit parameters, to show that the verifier takes them from the PHC
//! string rather than from its own defaults.

use powview_core::auth::verify_password;

/// `Bun.password.hash("correct horse battery staple", { algorithm: "argon2id" })`
const BUN_DEFAULT: &str = "$argon2id$v=19$m=65536,t=2,p=1$t3GfHUANar+gUnlFoqKedgcBrDSzUR4Rb8peKg+t2Mo$kwdjfiJflbp1SwY/B77emhXaPezryOtMOcFzc2rVdDE";

/// `Bun.password.hash("s3cret-password", { algorithm: "argon2id" })`
const BUN_SECOND: &str = "$argon2id$v=19$m=65536,t=2,p=1$zAfuFG6MnSPlHlDhdPZU4hxeE0mTh3CbxdZ/R3K3NBQ$R4eSd+uTEPSt5y8+I7rbtLeM1AVsDdJlDghHCjt5Vco";

/// `Bun.password.hash("params-test", { algorithm: "argon2id", memoryCost: 19456, timeCost: 2 })`
const BUN_EXPLICIT_PARAMS: &str = "$argon2id$v=19$m=19456,t=2,p=1$lMv4YSsb0B8HeqJGu672OlcEAsGMz+Z8t/0C+4WEeZE$srPjm/mzIqy9tvRwMvNeqb/bZT903i2AkxtcvlE8QYc";

#[test]
fn bun_hashes_verify_in_rust() {
    let cases = [
        ("correct horse battery staple", BUN_DEFAULT),
        ("s3cret-password", BUN_SECOND),
        ("params-test", BUN_EXPLICIT_PARAMS),
    ];
    for (password, hash) in cases {
        assert!(
            verify_password(password, hash).expect("Bun's PHC string parses"),
            "password {password:?} must verify against {hash}"
        );
    }
}

#[test]
fn bun_hashes_reject_wrong_passwords() {
    for hash in [BUN_DEFAULT, BUN_SECOND, BUN_EXPLICIT_PARAMS] {
        assert!(
            !verify_password("definitely-not-the-password", hash).expect("Bun's PHC string parses"),
            "a wrong password must not verify against {hash}"
        );
    }
}
