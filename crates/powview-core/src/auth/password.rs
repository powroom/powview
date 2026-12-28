//! Verification of the argon2id password hashes stored in `auth.json`.
//!
//! Hashes are PHC strings (`$argon2id$v=19$m=65536,t=2,p=1$<salt>$<hash>`) and are verified with
//! the RustCrypto `argon2` crate, which reads the algorithm and cost parameters from the string.
//! Existing `auth.json` files depend on that: `powview-core/tests/argon2_phc.rs` pins fixed
//! known-answer hashes, with default and explicit parameters, that must keep verifying.

use argon2::password_hash::{PasswordHasher, PasswordVerifier, phc::PasswordHash};
use argon2::{Algorithm, Argon2, Params, Version};
use subtle::ConstantTimeEq;

use crate::auth::file::{AdminAccount, AuthFile};

/// A stored password hash could not be parsed or checked.
///
/// A wrong password is not an error: [`verify_password`] returns `Ok(false)` for
/// it. The variants below describe a broken stored
/// hash or an argon2 failure, which the caller must surface as an internal
/// error rather than as a failed sign-in.
#[derive(Debug)]
pub enum PasswordError {
    /// The stored value is not a valid PHC string.
    InvalidHash(argon2::password_hash::phc::Error),
    /// Argon2 recognized the hash but could not verify the password, for
    /// example because it uses an unsupported algorithm.
    Verify(argon2::password_hash::Error),
}

impl std::fmt::Display for PasswordError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidHash(error) => write!(formatter, "invalid password hash: {error}"),
            Self::Verify(error) => write!(formatter, "could not verify password: {error}"),
        }
    }
}

impl std::error::Error for PasswordError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidHash(error) => Some(error),
            Self::Verify(error) => Some(error),
        }
    }
}

/// Checks `password` against a PHC argon2id hash.
///
/// The algorithm, version and cost parameters are read from the hash itself, so
/// hashes made with the parameters of new hashes (64 MiB, 2 passes, 1 lane) and
/// hashes with other parameters both verify. Returns `Ok(false)` when the
/// password does not match.
pub fn verify_password(password: &str, hash: &str) -> Result<bool, PasswordError> {
    let parsed = PasswordHash::new(hash).map_err(PasswordError::InvalidHash)?;
    match Argon2::default().verify_password(password.as_bytes(), &parsed) {
        Ok(()) => Ok(true),
        Err(argon2::password_hash::Error::PasswordInvalid) => Ok(false),
        Err(error) => Err(PasswordError::Verify(error)),
    }
}

/// Minimum password length, counted in characters.
pub(crate) const MIN_PASSWORD_LENGTH: usize = 8;

/// Memory cost for new hashes, in KiB (64 MiB).
pub(crate) const NEW_HASH_MEMORY_KIB: u32 = 65_536;

/// Pass count for new hashes.
pub(crate) const NEW_HASH_ITERATIONS: u32 = 2;

/// Parallelism for new hashes.
pub(crate) const NEW_HASH_PARALLELISM: u32 = 1;

/// A new password could not be hashed.
#[derive(Debug)]
pub enum PasswordHashError {
    /// The password is shorter than [`MIN_PASSWORD_LENGTH`].
    TooShort,
    /// The argon2 parameters were rejected. This cannot happen with the
    /// constants in this module; it is kept instead of unwrapping.
    Params(argon2::Error),
    /// Argon2 could not produce a hash.
    Hash(argon2::password_hash::Error),
}

impl std::fmt::Display for PasswordHashError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooShort => write!(
                formatter,
                "Password must be at least {MIN_PASSWORD_LENGTH} characters."
            ),
            Self::Params(error) => {
                write!(formatter, "could not configure password hashing: {error}")
            }
            Self::Hash(error) => write!(formatter, "could not hash the password: {error}"),
        }
    }
}

impl std::error::Error for PasswordHashError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::TooShort => None,
            Self::Params(error) => Some(error),
            Self::Hash(error) => Some(error),
        }
    }
}

/// Creating the first admin failed.
#[derive(Debug)]
pub enum SetupError {
    /// The username is empty or longer than 64 characters.
    Username,
    /// The password is too short or could not be hashed.
    Password(PasswordHashError),
    /// An admin account already exists.
    AlreadyExists,
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Username => formatter.write_str("Username must be 1-64 characters."),
            Self::Password(error) => error.fmt(formatter),
            Self::AlreadyExists => formatter.write_str("An admin account already exists."),
        }
    }
}

impl std::error::Error for SetupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Password(error) => Some(error),
            Self::Username | Self::AlreadyExists => None,
        }
    }
}

/// Changing the admin password failed.
#[derive(Debug)]
pub enum ChangePasswordError {
    /// There is no admin account yet.
    NoAdmin,
    /// The current password does not match the stored hash.
    CurrentPasswordWrong,
    /// The stored hash is malformed or cannot be checked.
    StoredHash(PasswordError),
    /// The new password is too short or could not be hashed.
    Password(PasswordHashError),
    /// `sessionVersion` would overflow `u64` (it grows by one per password
    /// change, so this cannot happen in practice).
    SessionVersionOverflow,
}

impl std::fmt::Display for ChangePasswordError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoAdmin => formatter.write_str("No admin account yet."),
            Self::CurrentPasswordWrong => formatter.write_str("Current password is wrong."),
            Self::StoredHash(error) => error.fmt(formatter),
            Self::Password(error) => error.fmt(formatter),
            Self::SessionVersionOverflow => formatter.write_str("Session version is too large."),
        }
    }
}

impl std::error::Error for ChangePasswordError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::StoredHash(error) => Some(error),
            Self::Password(error) => Some(error),
            Self::NoAdmin | Self::CurrentPasswordWrong | Self::SessionVersionOverflow => None,
        }
    }
}

/// What happened when the first admin was seeded from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedAdminOutcome {
    /// The password variable was missing or empty.
    NoPassword,
    /// An admin already exists; the environment was ignored.
    AdminExists,
    /// The admin was created in memory; the caller must persist the file.
    Created {
        /// The username that was stored.
        username: String,
    },
}

/// Hashes a password with argon2id (`m=65536,t=2,p=1`).
///
/// The salt is random and encoded as unpadded base64 inside the PHC string.
/// [`verify_password`] reads the parameters from the string.
pub fn hash_password(password: &str) -> Result<String, PasswordHashError> {
    if password.chars().count() < MIN_PASSWORD_LENGTH {
        return Err(PasswordHashError::TooShort);
    }
    let params = Params::new(
        NEW_HASH_MEMORY_KIB,
        NEW_HASH_ITERATIONS,
        NEW_HASH_PARALLELISM,
        None,
    )
    .map_err(PasswordHashError::Params)?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let hash = argon2
        .hash_password(password.as_bytes())
        .map_err(PasswordHashError::Hash)?;
    Ok(hash.to_string())
}

/// Creates the first admin in `file`, in memory.
///
/// The name and the admin check come before the password is hashed, so a second setup is refused
/// without the cost of a hash. Persist the file with [`crate::auth::file::save`] after success.
///
/// # Errors
/// [`SetupError::Username`] when the name is empty or over 64
/// characters, [`SetupError::AlreadyExists`] when `file` already has an admin, and
/// [`SetupError::Password`] when the password is too short.
pub fn setup_admin(file: &mut AuthFile, username: &str, password: &str) -> Result<(), SetupError> {
    let username = checked_username(username)?;
    if file.admin.is_some() {
        return Err(SetupError::AlreadyExists);
    }
    let password_hash = hash_password(password).map_err(SetupError::Password)?;
    file.admin = Some(AdminAccount {
        username,
        password_hash,
        session_version: 1,
    });
    Ok(())
}

/// Changes the admin password in `file`, in memory, and bumps `sessionVersion`.
///
/// Every session issued before the change becomes invalid. Persist the file
/// with [`crate::auth::file::save`] after success. The file is only modified
/// once both the current password check and the new hash succeed.
///
/// # Errors
/// Describes a missing admin, a wrong current password, a malformed stored
/// hash, or a new password that is too short.
pub fn change_password(
    file: &mut AuthFile,
    current: &str,
    next: &str,
) -> Result<(), ChangePasswordError> {
    let admin = file.admin.as_mut().ok_or(ChangePasswordError::NoAdmin)?;
    let matches =
        verify_password(current, &admin.password_hash).map_err(ChangePasswordError::StoredHash)?;
    if !matches {
        return Err(ChangePasswordError::CurrentPasswordWrong);
    }
    let password_hash = hash_password(next).map_err(ChangePasswordError::Password)?;
    replace_hash(admin, password_hash)
}

/// Puts a new password hash into `admin` and bumps `sessionVersion`, so that every session issued
/// before is refused. [`change_password`] and the password reset of the server both use it.
///
/// # Errors
/// [`ChangePasswordError::SessionVersionOverflow`] when `sessionVersion` cannot grow. The account
/// is not changed then.
pub fn replace_hash(
    admin: &mut AdminAccount,
    password_hash: String,
) -> Result<(), ChangePasswordError> {
    let session_version = admin
        .session_version
        .checked_add(1)
        .ok_or(ChangePasswordError::SessionVersionOverflow)?;
    admin.password_hash = password_hash;
    admin.session_version = session_version;
    Ok(())
}

/// Seeds the first admin from `POWVIEW_ADMIN_PASSWORD`, named `username`. The
/// caller passes the validated `POWVIEW_ADMIN_USER` from the startup
/// configuration.
///
/// It does nothing when the password is missing or empty, or when an admin
/// already exists. It modifies `file` in memory; the caller persists it when the
/// outcome is [`SeedAdminOutcome::Created`].
///
/// # Errors
/// [`PasswordHashError::TooShort`] when an admin has to be created and the
/// password is too short. The server must not start then: without an admin,
/// whoever opens the setup page first becomes one.
pub fn seed_admin(
    file: &mut AuthFile,
    username: &str,
    password: Option<&str>,
) -> Result<SeedAdminOutcome, PasswordHashError> {
    let Some(password) = password.filter(|password| !password.is_empty()) else {
        return Ok(SeedAdminOutcome::NoPassword);
    };
    if file.admin.is_some() {
        return Ok(SeedAdminOutcome::AdminExists);
    }
    let password_hash = hash_password(password)?;
    file.admin = Some(AdminAccount {
        username: username.to_owned(),
        password_hash,
        session_version: 1,
    });
    Ok(SeedAdminOutcome::Created {
        username: username.to_owned(),
    })
}

/// Whether the sign-in is enabled and no admin exists yet.
pub fn is_setup_required(file: &AuthFile, auth_enabled: bool) -> bool {
    auth_enabled && file.admin.is_none()
}

/// Compares two strings without leaking the position of the first mismatch.
///
/// The length is not secret: strings of different lengths return early.
pub(crate) fn safe_equal(left: &str, right: &str) -> bool {
    left.as_bytes().ct_eq(right.as_bytes()).into()
}

/// The username rule: 1 to 64 characters, used as it is given. The caller trims the
/// text once, at its edge, before it comes here. The web setup form and
/// `POWVIEW_ADMIN_USER` both use it.
///
/// # Errors
/// [`SetupError::Username`] when the name is empty or over 64 characters.
pub(crate) fn checked_username(username: &str) -> Result<String, SetupError> {
    if username.is_empty() || username.chars().count() > 64 {
        return Err(SetupError::Username);
    }
    Ok(username.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fixed known-answer hash of "params-test" with other
    // parameters than a new hash has (m=19456, t=2, p=1). Such a hash verifies too.
    const HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$lMv4YSsb0B8HeqJGu672OlcEAsGMz+Z8t/0C+4WEeZE$srPjm/mzIqy9tvRwMvNeqb/bZT903i2AkxtcvlE8QYc";

    #[test]
    fn accepts_the_right_password() {
        assert!(verify_password("params-test", HASH).expect("hash is valid"));
    }

    #[test]
    fn rejects_the_wrong_password() {
        assert!(!verify_password("wrong-password", HASH).expect("hash is valid"));
    }

    #[test]
    fn rejects_a_malformed_hash() {
        let error = verify_password("params-test", "not-a-phc-hash").expect_err("must not verify");
        assert!(matches!(error, PasswordError::InvalidHash(_)), "{error}");
    }
    /// Fixed known-answer hash of "correct horse battery staple" with the parameters of
    /// new hashes.
    const KNOWN_NEW_HASH: &str = "$argon2id$v=19$m=65536,t=2,p=1$t3GfHUANar+gUnlFoqKedgcBrDSzUR4Rb8peKg+t2Mo$kwdjfiJflbp1SwY/B77emhXaPezryOtMOcFzc2rVdDE";

    fn admin(hash: &str) -> AdminAccount {
        AdminAccount {
            username: "admin".to_owned(),
            password_hash: hash.to_owned(),
            session_version: 1,
        }
    }

    #[test]
    fn new_hashes_have_their_own_parameters_and_round_trip() {
        let hash = hash_password("correct horse battery").expect("hashing works");
        assert!(
            hash.starts_with("$argon2id$v=19$m=65536,t=2,p=1$"),
            "{hash}"
        );
        assert!(verify_password("correct horse battery", &hash).expect("valid hash"));
        assert!(!verify_password("wrong password", &hash).expect("valid hash"));
        let error = hash_password("short").expect_err("short passwords are refused");
        assert!(matches!(error, PasswordHashError::TooShort));
        assert_eq!(error.to_string(), "Password must be at least 8 characters.");
    }

    #[test]
    fn the_length_of_a_password_and_a_username_counts_characters() {
        // Four emoji are four characters, although they are 16 bytes.
        let error = hash_password("😀😀😀😀").expect_err("four characters are too few");
        assert!(matches!(error, PasswordHashError::TooShort));
        let name = "😀".repeat(64);
        assert_eq!(checked_username(&name).expect("64 characters"), name);
        checked_username(&"😀".repeat(65)).expect_err("65 characters are too many");
    }

    #[test]
    fn safe_equal_compares_whole_texts() {
        assert!(safe_equal("same", "same"));
        assert!(!safe_equal("same", "samf"));
        assert!(!safe_equal("short", "longer"));
    }

    #[test]
    fn setup_creates_one_admin_and_refuses_a_second_one() {
        let mut file = AuthFile::fresh().expect("random works");
        let error = setup_admin(&mut file, "", "long enough password").expect_err("empty name");
        assert!(matches!(error, SetupError::Username));

        let error = setup_admin(&mut file, "admin", "short").expect_err("short password");
        assert!(matches!(
            error,
            SetupError::Password(PasswordHashError::TooShort)
        ));
        assert_eq!(error.to_string(), "Password must be at least 8 characters.");

        setup_admin(&mut file, "admin", "correct horse battery").expect("setup works");
        let admin = file.admin.as_ref().expect("admin exists");
        assert_eq!(admin.username, "admin");
        assert_eq!(admin.session_version, 1);
        assert!(
            admin
                .password_hash
                .starts_with("$argon2id$v=19$m=65536,t=2,p=1$")
        );

        let error =
            setup_admin(&mut file, "other", "correct horse battery").expect_err("one admin");
        assert!(matches!(error, SetupError::AlreadyExists));
        assert_eq!(error.to_string(), "An admin account already exists.");
    }

    #[test]
    fn change_password_bumps_the_session_version_only_on_success() {
        let mut file = AuthFile::fresh().expect("random works");
        let error = change_password(&mut file, "x", "another password").expect_err("no admin");
        assert!(matches!(error, ChangePasswordError::NoAdmin));

        file.admin = Some(admin(KNOWN_NEW_HASH));
        let error =
            change_password(&mut file, "not the password", "another password").expect_err("wrong");
        assert!(matches!(error, ChangePasswordError::CurrentPasswordWrong));
        assert_eq!(file.admin.as_ref().unwrap().session_version, 1);

        let error = change_password(&mut file, "correct horse battery staple", "short")
            .expect_err("short next password");
        assert!(matches!(
            error,
            ChangePasswordError::Password(PasswordHashError::TooShort)
        ));
        assert_eq!(file.admin.as_ref().unwrap().session_version, 1);

        change_password(
            &mut file,
            "correct horse battery staple",
            "another long password",
        )
        .expect("change works");
        let admin = file.admin.as_ref().expect("admin exists");
        assert_eq!(admin.session_version, 2);
        assert!(
            verify_password("another long password", &admin.password_hash).expect("valid hash")
        );
        assert!(
            !verify_password("correct horse battery staple", &admin.password_hash).expect("valid")
        );
    }

    #[test]
    fn environment_seeding_skips_missing_and_existing_and_refuses_short() {
        let mut file = AuthFile::fresh().expect("random works");
        assert_eq!(
            seed_admin(&mut file, "admin", None).expect("no password"),
            SeedAdminOutcome::NoPassword
        );
        assert_eq!(
            seed_admin(&mut file, "admin", Some("")).expect("empty"),
            SeedAdminOutcome::NoPassword
        );
        assert!(matches!(
            seed_admin(&mut file, "admin", Some("short")),
            Err(PasswordHashError::TooShort)
        ));
        assert!(file.admin.is_none());

        assert_eq!(
            seed_admin(&mut file, "root", Some("long enough password")).expect("creates"),
            SeedAdminOutcome::Created {
                username: "root".to_owned()
            }
        );
        assert_eq!(file.admin.as_ref().unwrap().session_version, 1);

        for password in ["another long password", "short"] {
            assert_eq!(
                seed_admin(&mut file, "other", Some(password)).expect("exists"),
                SeedAdminOutcome::AdminExists
            );
        }
        assert_eq!(file.admin.as_ref().unwrap().username, "root");
    }

    #[test]
    fn a_second_setup_is_refused_before_the_password_is_hashed() {
        let mut file = AuthFile::fresh().expect("random works");
        setup_admin(&mut file, "admin", "correct horse battery").expect("setup works");
        let before = file.admin.clone();
        // A password that is too short would be refused by the hash. The admin check comes first.
        let error = setup_admin(&mut file, "other", "short").expect_err("one admin");
        assert!(matches!(error, SetupError::AlreadyExists), "{error}");
        assert_eq!(file.admin, before);
    }

    #[test]
    fn replacing_the_hash_refuses_an_overflowing_session_version_and_keeps_the_account() {
        let mut account = admin(HASH);
        account.session_version = u64::MAX;
        let before = account.clone();
        let error = replace_hash(&mut account, KNOWN_NEW_HASH.to_owned()).expect_err("overflow");
        assert!(matches!(error, ChangePasswordError::SessionVersionOverflow));
        assert_eq!(account, before);

        let mut account = admin(HASH);
        replace_hash(&mut account, KNOWN_NEW_HASH.to_owned()).expect("replaces");
        assert_eq!(account.password_hash, KNOWN_NEW_HASH);
        assert_eq!(account.session_version, 2);
    }

    #[test]
    fn setup_is_required_only_while_sign_in_is_on_and_no_admin_exists() {
        let file = AuthFile::fresh().expect("random works");
        assert!(is_setup_required(&file, true));
        assert!(!is_setup_required(&file, false));
    }
}
