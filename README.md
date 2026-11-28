# Token 2022 Remittance

This Rust project is a beginner example of a Token 2022 remittance stablecoin.

## What it does

The mint has a transfer fee, metadata stored on the mint, frozen new accounts, a close authority, and a permanent delegate in the confidential version. The code also contains real confidential transfer proof generation and verification helpers.

## Tasks

Task 1 creates the mint extensions, calculates the account size with the Token 2022 extension helper, and initializes extensions before the mint.

Task 2 builds a checked transfer with a fee calculated from the current epoch mint state.

Task 3 reads mint and account bytes through StateWithExtensions.

Task 4 creates the separate freeze authority thaw instruction used after KYC.

Task 5 creates the same mint with PermanentDelegate and confidential transfers using manual approval.

Task 6 contains ConfigureAccount, DepositConfidentialTokens, ApplyPendingBalance, confidential transfer, and WithdrawConfidentialTokens flows with real proofs.

Task 7 is explained in What I learned below.

## Verified status

Tasks 1 through 7 pass in the release confidential lifecycle test and the fast tests. The test uses real proofs and closes every proof context after use.

## Build and test

Build the project with:

```text
cargo build
```

Run the tests with:

```text
cargo test
```

The full confidential lifecycle test uses solana test validator and the custom proof enabled Token 2022 program:

```text
cargo test
```

The custom SBF program builds and a standalone validator starts. The full lifecycle test passes with real proofs and separate context cleanup transactions.

The proofs are sent in separate transactions because Solana has a strict transaction size limit.

## What I learned

New token accounts start frozen. The freeze authority must thaw each account after KYC, and that is separate from changing the mint default state.

The confidential setup uses real zero knowledge proofs. LiteSVM can verify a real ElGamal public key proof, but the complete lifecycle test needs the local validator and proof enabled Token 2022 program.

The permanent delegate is not a confidential balance recovery key. The Token 2022 confidential transfer instruction checks owner generated proofs for the encrypted balance. The test also checks that replacing the owner with the permanent delegate fails.

If a sanctioned user deposits tokens before the permanent delegate acts, the tokens move into an encrypted confidential balance. The delegate can act on ordinary Token 2022 balances, but the verified confidential transfer path has no delegate seizure route because the delegate cannot create the owner encrypted balance proofs. The gap is that seizure authority covers ordinary token account operations while confidential transfers protect the encrypted balance with owner proof requirements.

This means an issuer that needs reliable sanctions seizure must define an operational policy before allowing confidential deposits, or add a separate protocol level recovery design. PermanentDelegate alone does not close that gap.
