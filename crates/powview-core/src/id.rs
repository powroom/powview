//! Short random ids for the stored records.

/// A new id of eight lower-case hex characters that `is_taken` does not report as used.
///
/// The id is four random bytes read as one `u32`, so it is unique among the records of one file
/// only when the caller passes the ids of that file to `is_taken`.
///
/// # Errors
/// The system random source failed.
pub(crate) fn new_id(is_taken: impl Fn(&str) -> bool) -> Result<String, getrandom::Error> {
    loop {
        let mut bytes = [0_u8; 4];
        getrandom::fill(&mut bytes)?;
        let id = format!("{:08x}", u32::from_ne_bytes(bytes));
        if !is_taken(&id) {
            return Ok(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn new_id_avoids_taken_ids_and_has_eight_characters() {
        let id = new_id(|candidate| candidate == "x").expect("random works");
        assert_eq!(id.len(), 8);
        assert_ne!(id, "x");
        assert!(
            id.bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "lower-case hex: {id}"
        );

        // Generated ids are not reused while they stay in the taken set.
        let mut seen = HashSet::new();
        for _ in 0..100 {
            let id = new_id(|candidate| seen.contains(candidate)).expect("random works");
            assert!(seen.insert(id));
        }
    }
}
