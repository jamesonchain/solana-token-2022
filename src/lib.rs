//! Small Rust examples for a Token 2022 remittance mint.

/// Returns the Token 2022 program identifier used by this crate.
pub fn token_2022_program_id() -> String {
    spl_token_2022::id().to_string()
}

pub mod confidential;
pub mod mint;

#[cfg(test)]
mod tests {
    use super::token_2022_program_id;

    #[test]
    fn uses_the_token_2022_program() {
        assert_eq!(
            token_2022_program_id(),
            "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb"
        );
    }
}
