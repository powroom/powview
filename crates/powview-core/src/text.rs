//! How values are written in messages for people and agents.

/// A number with a comma between each group of three digits, such as `1,000,000`.
#[must_use]
pub fn with_separators<N: TryInto<i128>>(number: N) -> String {
    let Ok(number) = number.try_into() else {
        unreachable!("every integer that is counted here fits in 128 bits")
    };
    let digits = number.unsigned_abs().to_string();
    let mut text = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if number < 0 {
        text.push('-');
    }
    for (index, digit) in digits.char_indices() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digits_are_grouped_in_threes() {
        assert_eq!(with_separators(0), "0");
        assert_eq!(with_separators(999_i64), "999");
        assert_eq!(with_separators(1_000_usize), "1,000");
        assert_eq!(with_separators(10_000_u64), "10,000");
        assert_eq!(with_separators(1_000_000), "1,000,000");
        assert_eq!(with_separators(-1_234_567_i64), "-1,234,567");
    }
}
