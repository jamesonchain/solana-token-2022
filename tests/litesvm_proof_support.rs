use {
    litesvm::LiteSVM,
    solana_keypair::Keypair,
    solana_signer::Signer,
    solana_transaction::Transaction,
    solana_zk_sdk::{
        encryption::elgamal::ElGamalKeypair,
        zk_elgamal_proof_program::{
            instruction::ProofInstruction, proof_data::PubkeyValidityProofData,
        },
    },
};

#[test]
fn litesvm_verifies_real_elgamal_proofs_and_rejects_tampering() {
    let mut svm = LiteSVM::new();
    let payer = Keypair::new();
    svm.airdrop(&payer.pubkey(), 1_000_000_000).unwrap();

    // Generate a genuine proof from an ElGamal keypair instead of fixture bytes.
    let elgamal_keypair = ElGamalKeypair::new_rand();
    let proof = PubkeyValidityProofData::new(&elgamal_keypair).unwrap();
    let verify_instruction =
        ProofInstruction::VerifyPubkeyValidity.encode_verify_proof(None, &proof);
    let valid_transaction = Transaction::new_signed_with_payer(
        &[verify_instruction.clone()],
        Some(&payer.pubkey()),
        &[&payer],
        svm.latest_blockhash(),
    );
    svm.send_transaction(valid_transaction)
        .expect("LiteSVM should run the ZK ElGamal proof verifier");

    let mut invalid_instruction = verify_instruction;
    *invalid_instruction.data.last_mut().unwrap() ^= 1;
    let invalid_transaction = Transaction::new_signed_with_payer(
        &[invalid_instruction],
        Some(&payer.pubkey()),
        &[&payer],
        svm.latest_blockhash(),
    );
    assert!(svm.send_transaction(invalid_transaction).is_err());
}
