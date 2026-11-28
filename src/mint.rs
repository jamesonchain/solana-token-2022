use {
    solana_pubkey::Pubkey,
    solana_zk_sdk::encryption::pod::elgamal::PodElGamalPubkey,
    spl_token_2022::{
        extension::{
            default_account_state::instruction::initialize_default_account_state,
            metadata_pointer::instruction::initialize as initialize_metadata_pointer,
            transfer_fee::{instruction::initialize_transfer_fee_config, TransferFeeConfig},
            BaseStateWithExtensions, ExtensionType, StateWithExtensions,
        },
        instruction::{
            initialize_account3, initialize_mint2, initialize_mint_close_authority,
            initialize_permanent_delegate, thaw_account,
        },
        state::{Account, AccountState, Mint},
    },
    spl_token_2022_interface::extension::{
        confidential_transfer::instruction as confidential_transfer_instruction,
        confidential_transfer_fee::instruction as confidential_fee_instruction,
    },
    spl_token_metadata_interface::{instruction as metadata_instruction, state::TokenMetadata},
    std::error::Error,
};

pub const MINT_DECIMALS: u8 = 6;
pub const TRANSFER_FEE_BASIS_POINTS: u16 = 100;
pub const TRANSFER_FEE_MAXIMUM: u64 = 10_000;
const METADATA_INTERFACE_DISCRIMINATOR_SIZE: usize = 8;

pub struct MintSetup {
    pub account_space: usize,
    pub rent_exempt_space: usize,
    pub instructions: Vec<solana_instruction::Instruction>,
}

/// Builds the mint account and its initialization instructions.
pub fn standard_mint_setup(
    mint: &Pubkey,
    mint_authority: &Pubkey,
    freeze_authority: &Pubkey,
    close_authority: &Pubkey,
    fee_authority: &Pubkey,
    metadata_update_authority: &Pubkey,
) -> Result<MintSetup, Box<dyn Error>> {
    build_mint_setup(
        mint,
        mint_authority,
        freeze_authority,
        close_authority,
        fee_authority,
        metadata_update_authority,
        &[],
        Vec::new(),
    )
}

/// Builds the remittance mint with seizure authority and manual confidential approval.
pub fn confidential_mint_setup(
    mint: &Pubkey,
    mint_authority: &Pubkey,
    freeze_authority: &Pubkey,
    close_authority: &Pubkey,
    fee_authority: &Pubkey,
    metadata_update_authority: &Pubkey,
    permanent_delegate: &Pubkey,
    confidential_authority: &Pubkey,
    fee_authority_elgamal_pubkey: &PodElGamalPubkey,
) -> Result<MintSetup, Box<dyn Error>> {
    let token_program_id = spl_token_2022::id();
    let additional_extension_types = [
        ExtensionType::PermanentDelegate,
        ExtensionType::ConfidentialTransferMint,
        ExtensionType::ConfidentialTransferFeeConfig,
    ];
    let additional_initializers = vec![
        initialize_permanent_delegate(&token_program_id, mint, permanent_delegate)?,
        confidential_fee_instruction::initialize_confidential_transfer_fee_config(
            &token_program_id,
            mint,
            Some(*fee_authority),
            fee_authority_elgamal_pubkey,
        )?,
        confidential_transfer_instruction::initialize_mint(
            &token_program_id,
            mint,
            Some(*confidential_authority),
            false,
            None,
        )?,
    ];

    build_mint_setup(
        mint,
        mint_authority,
        freeze_authority,
        close_authority,
        fee_authority,
        metadata_update_authority,
        &additional_extension_types,
        additional_initializers,
    )
}

fn build_mint_setup(
    mint: &Pubkey,
    mint_authority: &Pubkey,
    freeze_authority: &Pubkey,
    close_authority: &Pubkey,
    fee_authority: &Pubkey,
    metadata_update_authority: &Pubkey,
    additional_extension_types: &[ExtensionType],
    additional_initializers: Vec<solana_instruction::Instruction>,
) -> Result<MintSetup, Box<dyn Error>> {
    let token_program_id = spl_token_2022::id();
    let mut extension_types = vec![
        ExtensionType::TransferFeeConfig,
        ExtensionType::MetadataPointer,
        ExtensionType::DefaultAccountState,
        ExtensionType::MintCloseAuthority,
    ];
    extension_types.extend_from_slice(additional_extension_types);

    // The metadata extension has variable length, so size its TLV entry separately.
    let metadata = TokenMetadata {
        mint: *mint,
        name: "Remittance Dollar".to_owned(),
        symbol: "RUSD".to_owned(),
        uri: "https://example.invalid/rusd.json".to_owned(),
        ..TokenMetadata::default()
    };
    let fixed_extension_space = ExtensionType::try_calculate_account_len::<Mint>(&extension_types)?;
    // The metadata helper includes its own discriminator, which Token 2022 does not store here.
    let metadata_extension_space = metadata
        .tlv_size_of()?
        .checked_sub(METADATA_INTERFACE_DISCRIMINATOR_SIZE)
        .ok_or("Invalid metadata size")?;
    let rent_exempt_space = fixed_extension_space
        .checked_add(metadata_extension_space)
        .ok_or("Mint account size overflow")?;

    let mut instructions = Vec::new();

    // Initialize every fixed mint extension before InitializeMint.
    instructions.push(initialize_transfer_fee_config(
        &token_program_id,
        mint,
        Some(fee_authority),
        Some(fee_authority),
        TRANSFER_FEE_BASIS_POINTS,
        TRANSFER_FEE_MAXIMUM,
    )?);
    instructions.push(initialize_metadata_pointer(
        &token_program_id,
        mint,
        Some(*metadata_update_authority),
        Some(*mint),
    )?);
    instructions.push(initialize_default_account_state(
        &token_program_id,
        mint,
        &AccountState::Frozen,
    )?);
    instructions.push(initialize_mint_close_authority(
        &token_program_id,
        mint,
        Some(close_authority),
    )?);
    instructions.extend(additional_initializers);
    instructions.push(initialize_mint2(
        &token_program_id,
        mint,
        mint_authority,
        Some(freeze_authority),
        MINT_DECIMALS,
    )?);

    // Store token name, symbol, and URI in the mint itself.
    instructions.push(metadata_instruction::initialize(
        &token_program_id,
        mint,
        metadata_update_authority,
        mint,
        mint_authority,
        metadata.name,
        metadata.symbol,
        metadata.uri,
    ));

    Ok(MintSetup {
        account_space: fixed_extension_space,
        rent_exempt_space,
        instructions,
    })
}

/// Builds a Token 2022 account with the extension space required by this mint.
pub fn token_account_setup(
    account: &Pubkey,
    mint: &Pubkey,
    owner: &Pubkey,
) -> Result<(usize, solana_instruction::Instruction), Box<dyn Error>> {
    let token_program_id = spl_token_2022::id();
    let account_space =
        ExtensionType::try_calculate_account_len::<Account>(&[ExtensionType::TransferFeeAmount])?;

    Ok((
        account_space,
        initialize_account3(&token_program_id, account, mint, owner)?,
    ))
}

/// Builds an account with the extensions required by confidential transfers and fees.
pub fn confidential_token_account_setup(
    account: &Pubkey,
    mint: &Pubkey,
    owner: &Pubkey,
) -> Result<(usize, solana_instruction::Instruction), Box<dyn Error>> {
    let token_program_id = spl_token_2022::id();
    let account_space = ExtensionType::try_calculate_account_len::<Account>(&[
        ExtensionType::TransferFeeAmount,
        ExtensionType::ConfidentialTransferAccount,
        ExtensionType::ConfidentialTransferFeeAmount,
    ])?;

    Ok((
        account_space,
        initialize_account3(&token_program_id, account, mint, owner)?,
    ))
}

/// Thaws one account after the issuer has cleared its KYC review.
pub fn thaw_account_after_kyc(
    account: &Pubkey,
    mint: &Pubkey,
    freeze_authority: &Pubkey,
) -> Result<solana_instruction::Instruction, Box<dyn Error>> {
    Ok(thaw_account(
        &spl_token_2022::id(),
        account,
        mint,
        freeze_authority,
        &[],
    )?)
}

/// Calculates the epoch fee from the mint state and builds a checked transfer.
pub fn transfer_checked_with_current_fee(
    source: &Pubkey,
    mint: &Pubkey,
    destination: &Pubkey,
    authority: &Pubkey,
    mint_data: &[u8],
    current_epoch: u64,
    amount: u64,
) -> Result<(solana_instruction::Instruction, u64), Box<dyn Error>> {
    let mint_state = StateWithExtensions::<Mint>::unpack(mint_data)?;
    let fee_config = mint_state.get_extension::<TransferFeeConfig>()?;
    let expected_fee = fee_config
        .calculate_epoch_fee(current_epoch, amount)
        .ok_or("Unable to calculate the transfer fee")?;
    let transfer_instruction =
        spl_token_2022::extension::transfer_fee::instruction::transfer_checked_with_fee(
            &spl_token_2022::id(),
            source,
            mint,
            destination,
            authority,
            &[],
            amount,
            MINT_DECIMALS,
            expected_fee,
        )?;

    Ok((transfer_instruction, expected_fee))
}

/// Reads mint data with the extension-aware state wrapper.
pub fn read_mint(data: &[u8]) -> Result<StateWithExtensions<'_, Mint>, Box<dyn Error>> {
    Ok(StateWithExtensions::<Mint>::unpack(data)?)
}

/// Reads token-account data with the extension-aware state wrapper.
pub fn read_token_account(data: &[u8]) -> Result<StateWithExtensions<'_, Account>, Box<dyn Error>> {
    Ok(StateWithExtensions::<Account>::unpack(data)?)
}
