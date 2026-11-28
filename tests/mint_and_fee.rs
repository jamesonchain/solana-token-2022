use {
    litesvm::LiteSVM,
    solana_clock::Clock,
    solana_keypair::Keypair,
    solana_signer::Signer,
    solana_system_interface::instruction as system_instruction,
    solana_transaction::Transaction,
    spl_token_2022::{
        extension::{
            default_account_state::DefaultAccountState,
            metadata_pointer::MetadataPointer,
            mint_close_authority::MintCloseAuthority,
            transfer_fee::{TransferFeeAmount, TransferFeeConfig},
            BaseStateWithExtensions,
        },
        instruction::mint_to,
        state::AccountState,
    },
    spl_token_metadata_interface::state::TokenMetadata,
    token_2022_remittance::mint::{
        read_mint, read_token_account, standard_mint_setup, thaw_account_after_kyc,
        token_account_setup, transfer_checked_with_current_fee, MINT_DECIMALS,
    },
};

fn send(
    svm: &mut LiteSVM,
    payer: &Keypair,
    instructions: &[solana_instruction::Instruction],
    signers: &[&Keypair],
) {
    svm.send_transaction(Transaction::new_signed_with_payer(
        instructions,
        Some(&payer.pubkey()),
        signers,
        svm.latest_blockhash(),
    ))
    .unwrap();
}

#[test]
fn mint_starts_frozen_and_fee_transfer_thaws_only_kyc_cleared_accounts() {
    let mut svm = LiteSVM::new();
    let payer = Keypair::new();
    let mint = Keypair::new();
    let mint_authority = Keypair::new();
    let freeze_authority = Keypair::new();
    let close_authority = Keypair::new();
    let fee_authority = Keypair::new();
    let metadata_authority = Keypair::new();
    let alice = Keypair::new();
    let bob = Keypair::new();
    let alice_account = Keypair::new();
    let bob_account = Keypair::new();

    svm.airdrop(&payer.pubkey(), 5_000_000_000).unwrap();
    let setup = standard_mint_setup(
        &mint.pubkey(),
        &mint_authority.pubkey(),
        &freeze_authority.pubkey(),
        &close_authority.pubkey(),
        &fee_authority.pubkey(),
        &metadata_authority.pubkey(),
    )
    .unwrap();
    let mut mint_instructions = vec![system_instruction::create_account(
        &payer.pubkey(),
        &mint.pubkey(),
        svm.minimum_balance_for_rent_exemption(setup.rent_exempt_space),
        setup.account_space as u64,
        &spl_token_2022::id(),
    )];
    mint_instructions.extend(setup.instructions);
    send(
        &mut svm,
        &payer,
        &mint_instructions,
        &[&payer, &mint, &mint_authority],
    );

    let mint_data = svm.get_account(&mint.pubkey()).unwrap().data;
    let mint_state = read_mint(&mint_data).unwrap();
    let pointer = mint_state.get_extension::<MetadataPointer>().unwrap();
    assert_eq!(
        Option::<solana_pubkey::Pubkey>::from(pointer.metadata_address),
        Some(mint.pubkey())
    );
    assert_eq!(
        mint_state
            .get_extension::<DefaultAccountState>()
            .unwrap()
            .state,
        u8::from(AccountState::Frozen)
    );
    assert_eq!(
        Option::<solana_pubkey::Pubkey>::from(
            mint_state
                .get_extension::<MintCloseAuthority>()
                .unwrap()
                .close_authority
        ),
        Some(close_authority.pubkey())
    );
    assert_eq!(
        Option::<solana_pubkey::Pubkey>::from(
            mint_state
                .get_extension::<TransferFeeConfig>()
                .unwrap()
                .transfer_fee_config_authority
        ),
        Some(fee_authority.pubkey())
    );
    let metadata = mint_state
        .get_variable_len_extension::<TokenMetadata>()
        .unwrap();
    assert_eq!(metadata.name, "Remittance Dollar");
    assert_eq!(metadata.symbol, "RUSD");
    assert_eq!(metadata.mint, mint.pubkey());

    let (account_space, alice_init) =
        token_account_setup(&alice_account.pubkey(), &mint.pubkey(), &alice.pubkey()).unwrap();
    let (account_space_b, bob_init) =
        token_account_setup(&bob_account.pubkey(), &mint.pubkey(), &bob.pubkey()).unwrap();
    assert_eq!(account_space, account_space_b);

    let create_accounts = vec![
        system_instruction::create_account(
            &payer.pubkey(),
            &alice_account.pubkey(),
            svm.minimum_balance_for_rent_exemption(account_space),
            account_space as u64,
            &spl_token_2022::id(),
        ),
        system_instruction::create_account(
            &payer.pubkey(),
            &bob_account.pubkey(),
            svm.minimum_balance_for_rent_exemption(account_space_b),
            account_space_b as u64,
            &spl_token_2022::id(),
        ),
        alice_init,
        bob_init,
    ];
    send(
        &mut svm,
        &payer,
        &create_accounts,
        &[&payer, &alice_account, &bob_account],
    );

    let alice_data = svm.get_account(&alice_account.pubkey()).unwrap().data;
    let bob_data = svm.get_account(&bob_account.pubkey()).unwrap().data;
    assert_eq!(
        read_token_account(&alice_data).unwrap().base.state,
        AccountState::Frozen
    );
    assert_eq!(
        read_token_account(&bob_data).unwrap().base.state,
        AccountState::Frozen
    );

    // The freeze authority thaws accounts separately after their KYC reviews.
    send(
        &mut svm,
        &payer,
        &[thaw_account_after_kyc(
            &alice_account.pubkey(),
            &mint.pubkey(),
            &freeze_authority.pubkey(),
        )
        .unwrap()],
        &[&payer, &freeze_authority],
    );
    let bob_data = svm.get_account(&bob_account.pubkey()).unwrap().data;
    assert_eq!(
        read_token_account(&bob_data).unwrap().base.state,
        AccountState::Frozen
    );
    send(
        &mut svm,
        &payer,
        &[thaw_account_after_kyc(
            &bob_account.pubkey(),
            &mint.pubkey(),
            &freeze_authority.pubkey(),
        )
        .unwrap()],
        &[&payer, &freeze_authority],
    );

    send(
        &mut svm,
        &payer,
        &[mint_to(
            &spl_token_2022::id(),
            &mint.pubkey(),
            &alice_account.pubkey(),
            &mint_authority.pubkey(),
            &[],
            10_000,
        )
        .unwrap()],
        &[&payer, &mint_authority],
    );

    let mint_data = svm.get_account(&mint.pubkey()).unwrap().data;
    let current_epoch = svm.get_sysvar::<Clock>().epoch;
    let (transfer, expected_fee) = transfer_checked_with_current_fee(
        &alice_account.pubkey(),
        &mint.pubkey(),
        &bob_account.pubkey(),
        &alice.pubkey(),
        &mint_data,
        current_epoch,
        1_000,
    )
    .unwrap();
    assert_eq!(expected_fee, 10);
    send(&mut svm, &payer, &[transfer], &[&payer, &alice]);

    let alice_data = svm.get_account(&alice_account.pubkey()).unwrap().data;
    let bob_data = svm.get_account(&bob_account.pubkey()).unwrap().data;
    let alice_state = read_token_account(&alice_data).unwrap();
    let bob_state = read_token_account(&bob_data).unwrap();
    assert_eq!(alice_state.base.amount, 9_000);
    assert_eq!(bob_state.base.amount, 990);
    assert_eq!(
        u64::from(
            bob_state
                .get_extension::<TransferFeeAmount>()
                .unwrap()
                .withheld_amount
        ),
        expected_fee
    );
    assert_eq!(svm.get_sysvar::<Clock>().epoch, current_epoch);
    assert_eq!(mint_data.len(), setup.rent_exempt_space);
    assert_eq!(MINT_DECIMALS, 6);
}
