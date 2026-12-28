//! Known-answer argon2id PHC hashes must verify with the RustCrypto `argon2`
//! crate. `auth.json` stores hashes in this form, so an administrator can sign in
//! only as long as these fixed vectors verify.
//!
//! The first two use `m=65536,t=2,p=1`; the third uses other explicit
//! parameters, to show that the verifier takes them from the PHC string rather
//! than from its own defaults.

use powview_core::auth::password::verify_password;

/// The argon2id hash of "correct horse battery staple" (`m=65536,t=2,p=1`).
const DEFAULT_PARAMS_HASH: &str = "$argon2id$v=19$m=65536,t=2,p=1$t3GfHUANar+gUnlFoqKedgcBrDSzUR4Rb8peKg+t2Mo$kwdjfiJflbp1SwY/B77emhXaPezryOtMOcFzc2rVdDE";

/// The argon2id hash of "s3cret-password" (`m=65536,t=2,p=1`).
const SECOND_DEFAULT_PARAMS_HASH: &str = "$argon2id$v=19$m=65536,t=2,p=1$zAfuFG6MnSPlHlDhdPZU4hxeE0mTh3CbxdZ/R3K3NBQ$R4eSd+uTEPSt5y8+I7rbtLeM1AVsDdJlDghHCjt5Vco";

/// The argon2id hash of "params-test" with `m=19456,t=2,p=1`.
const EXPLICIT_PARAMS_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$lMv4YSsb0B8HeqJGu672OlcEAsGMz+Z8t/0C+4WEeZE$srPjm/mzIqy9tvRwMvNeqb/bZT903i2AkxtcvlE8QYc";

#[test]
fn known_hashes_verify() {
    let cases = [
        ("correct horse battery staple", DEFAULT_PARAMS_HASH),
        ("s3cret-password", SECOND_DEFAULT_PARAMS_HASH),
        ("params-test", EXPLICIT_PARAMS_HASH),
    ];
    for (password, hash) in cases {
        assert!(
            verify_password(password, hash).expect("the PHC string parses"),
            "password {password:?} must verify against {hash}"
        );
    }
}

#[test]
fn known_hashes_reject_wrong_passwords() {
    for hash in [
        DEFAULT_PARAMS_HASH,
        SECOND_DEFAULT_PARAMS_HASH,
        EXPLICIT_PARAMS_HASH,
    ] {
        assert!(
            !verify_password("definitely-not-the-password", hash).expect("the PHC string parses"),
            "a wrong password must not verify against {hash}"
        );
    }
}
