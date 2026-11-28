# Token 2022 Remittance

This Rust project is a learning example for a Token 2022 remittance mint.

## Build

Run `cargo build`.

## Tests

Run `cargo test`.

## Confidential transfer test check

LiteSVM 0.9.1 verifies a real ElGamal public key proof and rejects a proof with one changed byte. This confirms that the real ZK verifier is available in this local test setup.
