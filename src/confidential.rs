use {
    solana_instruction::Instruction,
    solana_keypair::Keypair,
    solana_pubkey::Pubkey,
    solana_signer::Signer,
    solana_zk_sdk::{
        encryption::{
            auth_encryption::AeKey,
            elgamal::{ElGamalCiphertext, ElGamalKeypair, ElGamalPubkey},
        },
        zk_elgamal_proof_program::{
            instruction::{ContextStateInfo, ProofInstruction},
            proof_data::{
                BatchedGroupedCiphertext2HandlesValidityProofContext,
                BatchedGroupedCiphertext3HandlesValidityProofContext, BatchedRangeProofContext,
                CiphertextCommitmentEqualityProofContext, PercentageWithCapProofContext,
                PubkeyValidityProofData,
            },
            state::ProofContextState,
        },
    },
    spl_token_2022::{
        extension::{
            confidential_transfer::account_info::{
                ApplyPendingBalanceAccountInfo, TransferAccountInfo, WithdrawAccountInfo,
            },
            confidential_transfer::{self, ConfidentialTransferAccount},
            confidential_transfer_fee::{
                ConfidentialTransferFeeAmount, ConfidentialTransferFeeConfig,
            },
            transfer_fee::TransferFeeConfig,
            BaseStateWithExtensions, StateWithExtensions,
        },
        state::{Account, Mint},
    },
    spl_token_2022_interface::extension::confidential_transfer::instruction as confidential_instruction,
    spl_token_confidential_transfer_proof_extraction::instruction::ProofLocation,
    std::{error::Error, mem::size_of, num::NonZeroI8},
};

const MAX_PENDING_CREDITS: u64 = 65_536;

pub struct ProofContextSetup {
    pub context_account: Keypair,
    pub proof_account: Keypair,
    pub account_space: usize,
    pub proof_instruction_type: ProofInstruction,
    pub verify_instruction: Instruction,
}

pub struct TransferProofContextSetup {
    pub context_account: Keypair,
    pub proof_account: Keypair,
    pub account_space: usize,
    pub proof_instruction_type: ProofInstruction,
    pub verify_instruction: Instruction,
}

pub struct ConfidentialTransferPackage {
    pub proof_contexts: Vec<TransferProofContextSetup>,
    pub transfer_instructions: Vec<Instruction>,
    pub expected_fee: u64,
}

pub struct ConfidentialWithdrawPackage {
    pub proof_contexts: Vec<ProofContextSetup>,
    pub withdraw_instructions: Vec<Instruction>,
}

/// Configures a confidential account as its owner and supplies a real validity proof.
pub fn configure_confidential_account<S: Signer>(
    account: &Pubkey,
    mint: &Pubkey,
    owner: &S,
) -> Result<Vec<Instruction>, Box<dyn Error>> {
    let token_program_id = spl_token_2022::id();
    let seed = account.to_bytes();
    let elgamal_keypair = ElGamalKeypair::new_from_signer(owner, &seed)?;
    let aes_key = AeKey::new_from_signer(owner, &seed)?;
    let proof = PubkeyValidityProofData::new(&elgamal_keypair)?;
    let zero_balance = confidential_transfer::DecryptableBalance::from(aes_key.encrypt(0));
    let proof_offset = proof_offset(1)?;

    // The account owner proves ownership of the ElGamal key in the same transaction.
    Ok(confidential_instruction::configure_account(
        &token_program_id,
        account,
        mint,
        &zero_balance,
        MAX_PENDING_CREDITS,
        &owner.pubkey(),
        &[],
        ProofLocation::InstructionOffset(proof_offset, &proof),
    )?)
}

/// Approves one account after owner configuration has completed.
pub fn approve_confidential_account(
    account: &Pubkey,
    mint: &Pubkey,
    confidential_authority: &Pubkey,
) -> Result<Instruction, Box<dyn Error>> {
    Ok(confidential_instruction::approve_account(
        &spl_token_2022::id(),
        account,
        mint,
        confidential_authority,
        &[],
    )?)
}

/// Moves public tokens into the account's encrypted pending balance.
pub fn deposit_confidential_tokens(
    account: &Pubkey,
    mint: &Pubkey,
    amount: u64,
    decimals: u8,
    owner: &Pubkey,
) -> Result<Instruction, Box<dyn Error>> {
    Ok(confidential_instruction::deposit(
        &spl_token_2022::id(),
        account,
        mint,
        amount,
        decimals,
        owner,
        &[],
    )?)
}

/// Applies the account's encrypted pending credits to its available balance.
pub fn apply_pending_balance(
    account: &Pubkey,
    owner: &impl Signer,
    account_data: &[u8],
) -> Result<Instruction, Box<dyn Error>> {
    let token_account = StateWithExtensions::<Account>::unpack(account_data)?;
    let confidential_account = token_account.get_extension::<ConfidentialTransferAccount>()?;
    let account_info = ApplyPendingBalanceAccountInfo::new(confidential_account);
    let seed = account.to_bytes();
    let elgamal_keypair = ElGamalKeypair::new_from_signer(owner, &seed)?;
    let aes_key = AeKey::new_from_signer(owner, &seed)?;
    let new_balance =
        account_info.new_decryptable_available_balance(elgamal_keypair.secret(), &aes_key)?;
    let decryptable_balance = confidential_transfer::DecryptableBalance::from(new_balance);

    // The credit counter protects against applying a balance based on stale account data.
    Ok(confidential_instruction::apply_pending_balance(
        &spl_token_2022::id(),
        account,
        account_info.pending_balance_credit_counter(),
        &decryptable_balance,
        &owner.pubkey(),
        &[],
    )?)
}

/// Builds a confidential transfer that proves and withholds the current epoch fee.
pub fn confidential_transfer_with_fee(
    source: &Pubkey,
    destination: &Pubkey,
    mint: &Pubkey,
    source_owner: &impl Signer,
    source_data: &[u8],
    destination_data: &[u8],
    mint_data: &[u8],
    current_epoch: u64,
    amount: u64,
) -> Result<ConfidentialTransferPackage, Box<dyn Error>> {
    let source_account = StateWithExtensions::<Account>::unpack(source_data)?;
    let source_confidential = source_account.get_extension::<ConfidentialTransferAccount>()?;
    let destination_account = StateWithExtensions::<Account>::unpack(destination_data)?;
    let destination_confidential =
        destination_account.get_extension::<ConfidentialTransferAccount>()?;
    let mint_state = StateWithExtensions::<Mint>::unpack(mint_data)?;
    let transfer_fee = mint_state.get_extension::<TransferFeeConfig>()?;
    let confidential_fee_config = mint_state.get_extension::<ConfidentialTransferFeeConfig>()?;

    // Fee rates are selected from the current epoch's on-chain mint state.
    let epoch_fee = transfer_fee.get_epoch_fee(current_epoch);
    let fee_basis_points = u16::from(epoch_fee.transfer_fee_basis_points);
    let maximum_fee = u64::from(epoch_fee.maximum_fee);
    let expected_fee = transfer_fee
        .calculate_epoch_fee(current_epoch, amount)
        .ok_or("Unable to calculate confidential transfer fee")?;

    let source_seed = source.to_bytes();
    let source_elgamal = ElGamalKeypair::new_from_signer(source_owner, &source_seed)?;
    let source_aes = AeKey::new_from_signer(source_owner, &source_seed)?;
    let destination_elgamal: ElGamalPubkey = destination_confidential.elgamal_pubkey.try_into()?;
    let fee_authority_elgamal: ElGamalPubkey = confidential_fee_config
        .withdraw_withheld_authority_elgamal_pubkey
        .try_into()?;
    let source_info = TransferAccountInfo::new(source_confidential);
    let proof_data = source_info.generate_split_transfer_with_fee_proof_data(
        amount,
        &source_elgamal,
        &source_aes,
        &destination_elgamal,
        None,
        &fee_authority_elgamal,
        fee_basis_points,
        maximum_fee,
    )?;
    let new_source_balance = source_info.new_decryptable_available_balance(amount, &source_aes)?;
    let new_source_balance = confidential_transfer::DecryptableBalance::from(new_source_balance);
    let transfer_amount_proof =
        proof_data.transfer_amount_ciphertext_validity_proof_data_with_ciphertext;
    let context_authority = source_owner.pubkey();
    let equality_context = Keypair::new();
    let transfer_amount_context = Keypair::new();
    let fee_sigma_context = Keypair::new();
    let fee_ciphertext_context = Keypair::new();
    let range_context = Keypair::new();
    let equality_proof_account = Keypair::new();
    let transfer_amount_proof_account = Keypair::new();
    let fee_sigma_proof_account = Keypair::new();
    let fee_ciphertext_proof_account = Keypair::new();
    let range_proof_account = Keypair::new();
    let equality_pubkey = equality_context.pubkey();
    let transfer_amount_pubkey = transfer_amount_context.pubkey();
    let fee_sigma_pubkey = fee_sigma_context.pubkey();
    let fee_ciphertext_pubkey = fee_ciphertext_context.pubkey();
    let range_pubkey = range_context.pubkey();

    // Verify each real proof separately and store its public statement on chain.
    let proof_contexts = vec![
        TransferProofContextSetup {
            context_account: equality_context,
            proof_account: equality_proof_account,
            account_space: size_of::<ProofContextState<CiphertextCommitmentEqualityProofContext>>(),
            proof_instruction_type: ProofInstruction::VerifyCiphertextCommitmentEquality,
            verify_instruction: ProofInstruction::VerifyCiphertextCommitmentEquality
                .encode_verify_proof(
                    Some(ContextStateInfo {
                        context_state_account: &equality_pubkey,
                        context_state_authority: &context_authority,
                    }),
                    &proof_data.equality_proof_data,
                ),
        },
        TransferProofContextSetup {
            context_account: transfer_amount_context,
            proof_account: transfer_amount_proof_account,
            account_space: size_of::<
                ProofContextState<BatchedGroupedCiphertext3HandlesValidityProofContext>,
            >(),
            proof_instruction_type:
                ProofInstruction::VerifyBatchedGroupedCiphertext3HandlesValidity,
            verify_instruction: ProofInstruction::VerifyBatchedGroupedCiphertext3HandlesValidity
                .encode_verify_proof(
                    Some(ContextStateInfo {
                        context_state_account: &transfer_amount_pubkey,
                        context_state_authority: &context_authority,
                    }),
                    &transfer_amount_proof.proof_data,
                ),
        },
        TransferProofContextSetup {
            context_account: fee_sigma_context,
            proof_account: fee_sigma_proof_account,
            account_space: size_of::<ProofContextState<PercentageWithCapProofContext>>(),
            proof_instruction_type: ProofInstruction::VerifyPercentageWithCap,
            verify_instruction: ProofInstruction::VerifyPercentageWithCap.encode_verify_proof(
                Some(ContextStateInfo {
                    context_state_account: &fee_sigma_pubkey,
                    context_state_authority: &context_authority,
                }),
                &proof_data.percentage_with_cap_proof_data,
            ),
        },
        TransferProofContextSetup {
            context_account: fee_ciphertext_context,
            proof_account: fee_ciphertext_proof_account,
            account_space: size_of::<
                ProofContextState<BatchedGroupedCiphertext2HandlesValidityProofContext>,
            >(),
            proof_instruction_type:
                ProofInstruction::VerifyBatchedGroupedCiphertext2HandlesValidity,
            verify_instruction: ProofInstruction::VerifyBatchedGroupedCiphertext2HandlesValidity
                .encode_verify_proof(
                    Some(ContextStateInfo {
                        context_state_account: &fee_ciphertext_pubkey,
                        context_state_authority: &context_authority,
                    }),
                    &proof_data.fee_ciphertext_validity_proof_data,
                ),
        },
        TransferProofContextSetup {
            context_account: range_context,
            proof_account: range_proof_account,
            account_space: size_of::<ProofContextState<BatchedRangeProofContext>>(),
            proof_instruction_type: ProofInstruction::VerifyBatchedRangeProofU256,
            verify_instruction: ProofInstruction::VerifyBatchedRangeProofU256.encode_verify_proof(
                Some(ContextStateInfo {
                    context_state_account: &range_pubkey,
                    context_state_authority: &context_authority,
                }),
                &proof_data.range_proof_data,
            ),
        },
    ];

    // The transfer references verified contexts, keeping its transaction below packet limits.
    let transfer_instructions = confidential_instruction::transfer_with_fee(
        &spl_token_2022::id(),
        source,
        mint,
        destination,
        &new_source_balance,
        &transfer_amount_proof.ciphertext_lo,
        &transfer_amount_proof.ciphertext_hi,
        &source_owner.pubkey(),
        &[],
        ProofLocation::ContextStateAccount(&equality_pubkey),
        ProofLocation::ContextStateAccount(&transfer_amount_pubkey),
        ProofLocation::ContextStateAccount(&fee_sigma_pubkey),
        ProofLocation::ContextStateAccount(&fee_ciphertext_pubkey),
        ProofLocation::ContextStateAccount(&range_pubkey),
    )?;

    Ok(ConfidentialTransferPackage {
        proof_contexts,
        transfer_instructions,
        expected_fee,
    })
}

/// Withdraws an already applied confidential balance with real equality and range proofs.
pub fn withdraw_confidential_tokens(
    account: &Pubkey,
    mint: &Pubkey,
    owner: &impl Signer,
    account_data: &[u8],
    amount: u64,
    decimals: u8,
) -> Result<ConfidentialWithdrawPackage, Box<dyn Error>> {
    let token_account = StateWithExtensions::<Account>::unpack(account_data)?;
    let confidential_account = token_account.get_extension::<ConfidentialTransferAccount>()?;
    let account_info = WithdrawAccountInfo::new(confidential_account);
    let seed = account.to_bytes();
    let elgamal_keypair = ElGamalKeypair::new_from_signer(owner, &seed)?;
    let aes_key = AeKey::new_from_signer(owner, &seed)?;
    let proof_data = account_info.generate_proof_data(amount, &elgamal_keypair, &aes_key)?;
    let new_balance = account_info.new_decryptable_available_balance(amount, &aes_key)?;
    let decryptable_balance = confidential_transfer::DecryptableBalance::from(new_balance);
    let equality_context = Keypair::new();
    let range_context = Keypair::new();
    let equality_proof_account = Keypair::new();
    let range_proof_account = Keypair::new();
    let equality_pubkey = equality_context.pubkey();
    let range_pubkey = range_context.pubkey();
    let context_authority = owner.pubkey();

    // Verify withdrawal proofs separately so the token instruction carries only context keys.
    let proof_contexts = vec![
        ProofContextSetup {
            context_account: equality_context,
            proof_account: equality_proof_account,
            account_space: size_of::<ProofContextState<CiphertextCommitmentEqualityProofContext>>(),
            proof_instruction_type: ProofInstruction::VerifyCiphertextCommitmentEquality,
            verify_instruction: ProofInstruction::VerifyCiphertextCommitmentEquality
                .encode_verify_proof(
                    Some(ContextStateInfo {
                        context_state_account: &equality_pubkey,
                        context_state_authority: &context_authority,
                    }),
                    &proof_data.equality_proof_data,
                ),
        },
        ProofContextSetup {
            context_account: range_context,
            proof_account: range_proof_account,
            account_space: size_of::<ProofContextState<BatchedRangeProofContext>>(),
            proof_instruction_type: ProofInstruction::VerifyBatchedRangeProofU64,
            verify_instruction: ProofInstruction::VerifyBatchedRangeProofU64.encode_verify_proof(
                Some(ContextStateInfo {
                    context_state_account: &range_pubkey,
                    context_state_authority: &context_authority,
                }),
                &proof_data.range_proof_data,
            ),
        },
    ];

    // Withdrawal consumes the available balance, so pending credits must be applied first.
    let withdraw_instructions = confidential_instruction::withdraw(
        &spl_token_2022::id(),
        account,
        mint,
        amount,
        decimals,
        &decryptable_balance,
        &owner.pubkey(),
        &[],
        ProofLocation::ContextStateAccount(&equality_pubkey),
        ProofLocation::ContextStateAccount(&range_pubkey),
    )?;

    Ok(ConfidentialWithdrawPackage {
        proof_contexts,
        withdraw_instructions,
    })
}

/// Reads encrypted confidential transfer fees using the configured fee authority key.
pub fn read_confidential_withheld_fee(
    account_data: &[u8],
    fee_authority_elgamal: &ElGamalKeypair,
) -> Result<u64, Box<dyn Error>> {
    let token_account = StateWithExtensions::<Account>::unpack(account_data)?;
    let confidential_fee = token_account.get_extension::<ConfidentialTransferFeeAmount>()?;
    let encrypted_fee: ElGamalCiphertext = confidential_fee.withheld_amount.try_into()?;
    Ok(fee_authority_elgamal
        .secret()
        .decrypt_u32(&encrypted_fee)
        .ok_or("Unable to decrypt withheld confidential fee")?)
}

fn proof_offset(offset: i8) -> Result<NonZeroI8, Box<dyn Error>> {
    NonZeroI8::new(offset).ok_or_else(|| "Proof instruction offset cannot be zero".into())
}
