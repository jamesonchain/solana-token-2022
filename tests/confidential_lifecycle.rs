use {
    solana_compute_budget_interface::ComputeBudgetInstruction,
    solana_keypair::Keypair,
    solana_rpc_client::rpc_client::RpcClient,
    solana_signer::Signer,
    solana_system_interface::instruction as system_instruction,
    solana_transaction::Transaction,
    solana_zk_sdk::{
        encryption::{
            auth_encryption::AeKey, elgamal::ElGamalKeypair, pod::elgamal::PodElGamalPubkey,
        },
        zk_elgamal_proof_program::instruction::{close_context_state, ContextStateInfo},
    },
    spl_token_2022::{
        extension::{
            confidential_transfer::{ConfidentialTransferAccount, ConfidentialTransferMint},
            confidential_transfer_fee::ConfidentialTransferFeeConfig,
            mint_close_authority::MintCloseAuthority,
            permanent_delegate::PermanentDelegate,
            transfer_fee::TransferFeeConfig,
            BaseStateWithExtensions, StateWithExtensions,
        },
        instruction::mint_to,
        state::{Account, AccountState, Mint},
    },
    std::{
        net::{TcpListener, UdpSocket},
        path::{Path, PathBuf},
        process::{Child, Command, Stdio},
        thread,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    },
    token_2022_remittance::{
        confidential::{
            apply_pending_balance, approve_confidential_account, confidential_transfer_with_fee,
            configure_confidential_account, deposit_confidential_tokens,
            read_confidential_withheld_fee, withdraw_confidential_tokens,
        },
        mint::{
            confidential_mint_setup, confidential_token_account_setup, read_token_account,
            thaw_account_after_kyc, MINT_DECIMALS,
        },
    },
};

struct LocalValidator {
    _resources: ValidatorResources,
    rpc_url: String,
}

struct ValidatorResources {
    process: Option<Child>,
    ledger: PathBuf,
    program_output: PathBuf,
    account_directory: Option<PathBuf>,
}

impl Drop for ValidatorResources {
    fn drop(&mut self) {
        if let Some(process) = self.process.as_mut() {
            if process
                .try_wait()
                .expect("check validator process before cleanup")
                .is_none()
            {
                process.kill().expect("stop local test validator");
                process.wait().expect("wait for local test validator");
            }
        }
        std::fs::remove_dir_all(&self.ledger).expect("remove isolated validator ledger");
        std::fs::remove_dir_all(&self.program_output).expect("remove temporary SBF output");
        if let Some(account_directory) = self.account_directory.as_ref() {
            std::fs::remove_dir_all(account_directory).expect("remove temporary account files");
        }
    }
}

struct AccountDirectory {
    path: Option<PathBuf>,
}

impl AccountDirectory {
    fn new(unique_id: u128) -> Self {
        let path = std::env::temp_dir().join(format!("token-2022-accounts-{unique_id}"));
        std::fs::create_dir(&path).expect("create temporary account directory");
        Self { path: Some(path) }
    }

    fn path(&self) -> &Path {
        self.path
            .as_deref()
            .expect("account directory is available")
    }

    fn into_path(mut self) -> PathBuf {
        self.path.take().expect("account directory is available")
    }
}

impl Drop for AccountDirectory {
    fn drop(&mut self) {
        if let Some(path) = self.path.as_ref() {
            std::fs::remove_dir_all(path).expect("remove temporary account directory");
        }
    }
}

fn write_account_file(
    directory: &Path,
    name: &str,
    pubkey: &solana_pubkey::Pubkey,
    lamports: u64,
    data: &[u8],
    owner: &solana_pubkey::Pubkey,
    executable: bool,
    rent_epoch: u64,
) {
    use base64::Engine as _;

    let account_file = directory.join(format!("{name}.json"));
    let account = serde_json::json!({
        "pubkey": pubkey.to_string(),
        "account": {
            "lamports": lamports,
            "data": [base64::engine::general_purpose::STANDARD.encode(data), "base64"],
            "owner": owner.to_string(),
            "executable": executable,
            "rentEpoch": rent_epoch
        }
    });
    std::fs::write(account_file, serde_json::to_vec(&account).unwrap())
        .expect("write local validator account fixture");
}

fn wait_for_signature(client: &RpcClient, signature: &solana_signature::Signature) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = client.get_signature_status(signature).unwrap() {
            status.expect("transaction failed on the local validator");
            return;
        }
        assert!(Instant::now() < deadline, "transaction was not processed");
        thread::sleep(Duration::from_millis(100));
    }
}

fn build_zk_token_program(program_output: &Path) -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("programs/token-2022-zk/Cargo.toml");
    let build = Command::new("cargo")
        .args(["build-sbf", "--manifest-path"])
        .arg(manifest)
        .arg("--sbf-out-dir")
        .arg(program_output)
        .output()
        .expect("cargo build-sbf must be installed to run this test");
    assert!(
        build.status.success(),
        "failed to build zk-ops Token 2022 SBF program: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    let program = program_output.join("token_2022_zk_processor.so");
    assert!(
        program.is_file(),
        "SBF build did not create {}",
        program.display()
    );
    program
}

impl LocalValidator {
    fn start() -> Self {
        Self::start_with_account_directory(None)
    }

    fn start_with_account_directory(account_files: Option<AccountDirectory>) -> Self {
        let unique_id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after Unix epoch")
            .as_nanos();
        let ledger = std::env::temp_dir().join(format!("token-2022-remittance-{unique_id}"));
        std::fs::create_dir(&ledger).expect("create isolated validator ledger");
        let program_output =
            ledger.with_file_name(format!("token-2022-remittance-{unique_id}-program"));
        std::fs::create_dir(&program_output).expect("create SBF output directory");
        let mut resources = ValidatorResources {
            process: None,
            ledger,
            program_output,
            account_directory: account_files.map(AccountDirectory::into_path),
        };
        let token_program = build_zk_token_program(&resources.program_output);
        let rpc_port = available_rpc_port();
        let rpc_pubsub_port = rpc_port + 1;
        let faucet_port = available_port(&[rpc_port, rpc_pubsub_port]);
        let gossip_port = available_gossip_port(&[rpc_port, rpc_pubsub_port, faucet_port]);
        let rpc_url = format!("http://127.0.0.1:{rpc_port}");
        let mut validator_command = Command::new("solana-test-validator");
        let log_path = resources.ledger.join("validator.log");
        let log_file = std::fs::File::create(&log_path).expect("create validator log file");
        validator_command
            .args(["--reset", "--bind-address", "127.0.0.1"])
            .arg("--ledger")
            .arg(&resources.ledger)
            .arg("--rpc-port")
            .arg(rpc_port.to_string())
            .arg("--faucet-port")
            .arg(faucet_port.to_string())
            .arg("--gossip-port")
            .arg(gossip_port.to_string())
            .arg("--bpf-program")
            .arg(spl_token_2022::id().to_string())
            .arg(token_program);
        validator_command
            .stdout(Stdio::from(
                log_file.try_clone().expect("clone validator log file"),
            ))
            .stderr(Stdio::from(log_file));
        if let Some(account_directory) = resources.account_directory.as_ref() {
            validator_command
                .arg("--account-dir")
                .arg(account_directory);
        }
        let process = validator_command
            .spawn()
            .expect("solana-test-validator must be installed to run this test");
        resources.process = Some(process);

        let client = RpcClient::new_with_timeout(rpc_url.clone(), Duration::from_secs(5));
        let startup_deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if client.get_latest_blockhash().is_ok() {
                break;
            }
            if let Some(status) = resources
                .process
                .as_mut()
                .expect("validator process exists")
                .try_wait()
                .expect("check validator process")
            {
                let logs = std::fs::read_to_string(&log_path).expect("read validator logs");
                panic!("solana-test-validator exited during startup with {status}:\n{logs}");
            }
            assert!(
                Instant::now() < startup_deadline,
                "solana-test-validator did not become ready"
            );
            thread::sleep(Duration::from_millis(250));
        }

        Self {
            _resources: resources,
            rpc_url,
        }
    }

    fn client(&self) -> RpcClient {
        RpcClient::new_with_timeout(self.rpc_url.clone(), Duration::from_secs(60))
    }
}

fn available_rpc_port() -> u16 {
    loop {
        let rpc_listener = TcpListener::bind("127.0.0.1:0").expect("reserve an RPC port");
        let port = rpc_listener.local_addr().expect("read the RPC port").port();
        let Some(pubsub_port) = port.checked_add(1) else {
            continue;
        };
        if let Ok(pubsub_listener) = TcpListener::bind(("127.0.0.1", pubsub_port)) {
            drop(pubsub_listener);
            return port;
        }
    }
}

fn available_port(excluded: &[u16]) -> u16 {
    loop {
        let listener = TcpListener::bind("127.0.0.1:0").expect("reserve a local port");
        let port = listener.local_addr().expect("read the local port").port();
        if !excluded.contains(&port) {
            return port;
        }
    }
}

fn available_gossip_port(excluded: &[u16]) -> u16 {
    loop {
        let tcp_listener = TcpListener::bind("127.0.0.1:0").expect("reserve a gossip TCP port");
        let port = tcp_listener
            .local_addr()
            .expect("read the gossip TCP port")
            .port();
        if excluded.contains(&port) {
            continue;
        }
        if let Ok(udp_socket) = UdpSocket::bind(("127.0.0.1", port)) {
            drop(udp_socket);
            return port;
        }
    }
}

fn send(
    client: &RpcClient,
    payer: &Keypair,
    instructions: &[solana_instruction::Instruction],
    signers: &[&Keypair],
) {
    // Keep only the supplied keypairs that this transaction actually marks as signers.
    let required_signers: Vec<&Keypair> = signers
        .iter()
        .copied()
        .filter(|signer| {
            signer.pubkey() == payer.pubkey()
                || instructions.iter().any(|instruction| {
                    instruction
                        .accounts
                        .iter()
                        .any(|account| account.is_signer && account.pubkey == signer.pubkey())
                })
        })
        .collect();
    let transaction = Transaction::new_signed_with_payer(
        instructions,
        Some(&payer.pubkey()),
        &required_signers,
        client.get_latest_blockhash().unwrap(),
    );
    let signature = client.send_transaction(&transaction).unwrap();
    wait_for_signature(client, &signature);
}

#[test]
fn validator_confidential_accounts_require_approval_and_keep_transfer_fees() {
    let validator = LocalValidator::start();
    let client = validator.client();
    let payer = Keypair::new();
    let mint = Keypair::new();
    let mint_authority = Keypair::new();
    let freeze_authority = Keypair::new();
    let close_authority = Keypair::new();
    let fee_authority = Keypair::new();
    let metadata_authority = Keypair::new();
    let permanent_delegate = Keypair::new();
    let confidential_authority = Keypair::new();
    let alice = Keypair::new();
    let bob = Keypair::new();
    let alice_account = Keypair::new();
    let bob_account = Keypair::new();

    const AIRDROP_LAMPORTS: u64 = 5_000_000_000;
    let airdrop_signature = client
        .request_airdrop(&payer.pubkey(), AIRDROP_LAMPORTS)
        .unwrap();
    wait_for_signature(&client, &airdrop_signature);
    let funding_deadline = Instant::now() + Duration::from_secs(10);
    while client.get_balance(&payer.pubkey()).unwrap() < AIRDROP_LAMPORTS {
        assert!(
            Instant::now() < funding_deadline,
            "airdrop did not fund payer"
        );
        thread::sleep(Duration::from_millis(100));
    }

    // Both confidential transfer fees and standard transfer fees use real authority keys.
    let fee_authority_elgamal =
        ElGamalKeypair::new_from_signer(&fee_authority, mint.pubkey().as_ref()).unwrap();
    let fee_authority_elgamal_pubkey = PodElGamalPubkey::from(*fee_authority_elgamal.pubkey());
    let mint_setup = confidential_mint_setup(
        &mint.pubkey(),
        &mint_authority.pubkey(),
        &freeze_authority.pubkey(),
        &close_authority.pubkey(),
        &fee_authority.pubkey(),
        &metadata_authority.pubkey(),
        &permanent_delegate.pubkey(),
        &confidential_authority.pubkey(),
        &fee_authority_elgamal_pubkey,
    )
    .unwrap();
    // Create the uninitialized mint account first so the setup transactions stay small.
    let create_mint = system_instruction::create_account(
        &payer.pubkey(),
        &mint.pubkey(),
        client
            .get_minimum_balance_for_rent_exemption(mint_setup.rent_exempt_space)
            .unwrap(),
        mint_setup.account_space as u64,
        &spl_token_2022::id(),
    );
    send(
        &client,
        &payer,
        &[create_mint],
        &[&payer, &mint],
    );

    // Initialize each extension before InitializeMint, one small transaction at a time.
    for (index, instruction) in mint_setup.instructions.into_iter().enumerate() {
        // Only InitializeMint and metadata initialization need the mint authority signature.
        let signers: Vec<&Keypair> = if index >= 7 {
            vec![&payer, &mint_authority]
        } else {
            vec![&payer]
        };
        send(&client, &payer, &[instruction], &signers);
    }

    let mint_data = client.get_account(&mint.pubkey()).unwrap().data;
    let mint_state = StateWithExtensions::<Mint>::unpack(&mint_data).unwrap();
    assert_eq!(
        Option::<solana_pubkey::Pubkey>::from(
            mint_state
                .get_extension::<PermanentDelegate>()
                .unwrap()
                .delegate
        ),
        Some(permanent_delegate.pubkey())
    );
    assert!(!bool::from(
        &mint_state
            .get_extension::<ConfidentialTransferMint>()
            .unwrap()
            .auto_approve_new_accounts
    ));
    assert!(mint_state
        .get_extension::<ConfidentialTransferFeeConfig>()
        .is_ok());
    assert!(mint_state.get_extension::<TransferFeeConfig>().is_ok());
    assert!(mint_state.get_extension::<MintCloseAuthority>().is_ok());

    let (alice_space, alice_init) =
        confidential_token_account_setup(&alice_account.pubkey(), &mint.pubkey(), &alice.pubkey())
            .unwrap();
    let (bob_space, bob_init) =
        confidential_token_account_setup(&bob_account.pubkey(), &mint.pubkey(), &bob.pubkey())
            .unwrap();
    assert_eq!(alice_space, bob_space);
    // Create and initialize each confidential account in its own small transaction.
    send(
        &client,
        &payer,
        &[system_instruction::create_account(
            &payer.pubkey(),
            &alice_account.pubkey(),
            client
                .get_minimum_balance_for_rent_exemption(alice_space)
                .unwrap(),
            alice_space as u64,
            &spl_token_2022::id(),
        )],
        &[&payer, &alice_account],
    );
    send(
        &client,
        &payer,
        &[alice_init],
        &[&payer],
    );
    send(
        &client,
        &payer,
        &[system_instruction::create_account(
            &payer.pubkey(),
            &bob_account.pubkey(),
            client
                .get_minimum_balance_for_rent_exemption(bob_space)
                .unwrap(),
            bob_space as u64,
            &spl_token_2022::id(),
        )],
        &[&payer, &bob_account],
    );
    send(&client, &payer, &[bob_init], &[&payer]);

    // KYC clears each default frozen account separately.
    for account in [&alice_account, &bob_account] {
        send(
            &client,
            &payer,
            &[thaw_account_after_kyc(
                &account.pubkey(),
                &mint.pubkey(),
                &freeze_authority.pubkey(),
            )
            .unwrap()],
            &[&payer, &freeze_authority],
        );
    }
    assert_eq!(
        read_token_account(&client.get_account(&alice_account.pubkey()).unwrap().data)
            .unwrap()
            .base
            .state,
        AccountState::Initialized
    );

    // Owners configure their confidential keys, then the issuer grants approval.
    let alice_configure =
        configure_confidential_account(&alice_account.pubkey(), &mint.pubkey(), &alice).unwrap();
    send(&client, &payer, &alice_configure, &[&payer, &alice]);
    let alice_data = client.get_account(&alice_account.pubkey()).unwrap().data;
    let alice_state = StateWithExtensions::<Account>::unpack(&alice_data).unwrap();
    assert!(!bool::from(
        &alice_state
            .get_extension::<ConfidentialTransferAccount>()
            .unwrap()
            .approved
    ));

    let bob_configure =
        configure_confidential_account(&bob_account.pubkey(), &mint.pubkey(), &bob).unwrap();
    send(&client, &payer, &bob_configure, &[&payer, &bob]);
    for account in [&alice_account, &bob_account] {
        send(
            &client,
            &payer,
            &[approve_confidential_account(
                &account.pubkey(),
                &mint.pubkey(),
                &confidential_authority.pubkey(),
            )
            .unwrap()],
            &[&payer, &confidential_authority],
        );
    }

    send(
        &client,
        &payer,
        &[mint_to(
            &spl_token_2022::id(),
            &mint.pubkey(),
            &alice_account.pubkey(),
            &mint_authority.pubkey(),
            &[],
            1_000,
        )
        .unwrap()],
        &[&payer, &mint_authority],
    );

    // Deposit into Alice's encrypted pending balance, then apply it for transfer use.
    send(
        &client,
        &payer,
        &[deposit_confidential_tokens(
            &alice_account.pubkey(),
            &mint.pubkey(),
            1_000,
            MINT_DECIMALS,
            &alice.pubkey(),
        )
        .unwrap()],
        &[&payer, &alice],
    );
    let alice_data = client.get_account(&alice_account.pubkey()).unwrap().data;
    send(
        &client,
        &payer,
        &[apply_pending_balance(&alice_account.pubkey(), &alice, &alice_data).unwrap()],
        &[&payer, &alice],
    );

    let alice_data = client.get_account(&alice_account.pubkey()).unwrap().data;
    let bob_data = client.get_account(&bob_account.pubkey()).unwrap().data;
    let mint_data = client.get_account(&mint.pubkey()).unwrap().data;
    let current_epoch = client.get_epoch_info().unwrap().epoch;
    let confidential_transfer = confidential_transfer_with_fee(
        &alice_account.pubkey(),
        &bob_account.pubkey(),
        &mint.pubkey(),
        &alice,
        &alice_data,
        &bob_data,
        &mint_data,
        current_epoch,
        1_000,
    )
    .unwrap();
    assert_eq!(confidential_transfer.expected_fee, 10);

    // Load the genuine generated proofs into read only proof accounts for the second validator.
    let account_directory = AccountDirectory::new(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after Unix epoch")
            .as_nanos(),
    );
    let payer_state = client.get_account(&payer.pubkey()).unwrap();
    write_account_file(
        account_directory.path(),
        "payer",
        &payer.pubkey(),
        payer_state.lamports,
        &payer_state.data,
        &payer_state.owner,
        payer_state.executable,
        payer_state.rent_epoch,
    );
    let mint_state = client.get_account(&mint.pubkey()).unwrap();
    write_account_file(
        account_directory.path(),
        "mint",
        &mint.pubkey(),
        mint_state.lamports,
        &mint_state.data,
        &mint_state.owner,
        mint_state.executable,
        mint_state.rent_epoch,
    );
    let alice_state = client.get_account(&alice_account.pubkey()).unwrap();
    write_account_file(
        account_directory.path(),
        "alice-token-account",
        &alice_account.pubkey(),
        alice_state.lamports,
        &alice_state.data,
        &alice_state.owner,
        alice_state.executable,
        alice_state.rent_epoch,
    );
    let bob_state = client.get_account(&bob_account.pubkey()).unwrap();
    write_account_file(
        account_directory.path(),
        "bob-token-account",
        &bob_account.pubkey(),
        bob_state.lamports,
        &bob_state.data,
        &bob_state.owner,
        bob_state.executable,
        bob_state.rent_epoch,
    );
    for (index, proof_context) in confidential_transfer.proof_contexts.iter().enumerate() {
        let proof_data = &proof_context.verify_instruction.data[1..];
        let proof_lamports = client
            .get_minimum_balance_for_rent_exemption(proof_data.len())
            .unwrap();
        write_account_file(
            account_directory.path(),
            &format!("proof-{index}"),
            &proof_context.proof_account.pubkey(),
            proof_lamports,
            proof_data,
            &solana_zk_sdk::zk_elgamal_proof_program::id(),
            false,
            0,
        );
    }

    // Restart from the exported state so even the largest proof stays below transaction limits.
    drop(validator);
    let validator = LocalValidator::start_with_account_directory(Some(account_directory));
    let client = validator.client();
    let alice_pubkey = alice.pubkey();
    for proof_context in &confidential_transfer.proof_contexts {
        let context_pubkey = proof_context.context_account.pubkey();
        let proof_pubkey = proof_context.proof_account.pubkey();
        let context_rent = client
            .get_minimum_balance_for_rent_exemption(proof_context.account_space)
            .unwrap();
        let create_context = system_instruction::create_account(
            &payer.pubkey(),
            &context_pubkey,
            context_rent,
            proof_context.account_space as u64,
            &solana_zk_sdk::zk_elgamal_proof_program::id(),
        );
        let verify_from_account = proof_context
            .proof_instruction_type
            .encode_verify_proof_from_account(
                Some(ContextStateInfo {
                    context_state_account: &context_pubkey,
                    context_state_authority: &alice_pubkey,
                }),
                &proof_pubkey,
                0,
            );
        send(
            &client,
            &payer,
            &[
                ComputeBudgetInstruction::set_compute_unit_limit(1_400_000),
                create_context,
                verify_from_account,
            ],
            &[&payer, &proof_context.context_account],
        );
    }

    // A valid owner proof cannot be used with the PermanentDelegate as authority.
    let mut delegate_transfer = confidential_transfer.transfer_instructions.clone();
    delegate_transfer[0].accounts.last_mut().unwrap().pubkey = permanent_delegate.pubkey();
    let rejected_delegate_transfer = Transaction::new_signed_with_payer(
        &delegate_transfer,
        Some(&payer.pubkey()),
        &[&payer, &permanent_delegate],
        client.get_latest_blockhash().unwrap(),
    );
    assert!(client
        .send_transaction(&rejected_delegate_transfer)
        .is_err());
    send(
        &client,
        &payer,
        &confidential_transfer.transfer_instructions,
        &[&payer, &alice],
    );

    // The verified context accounts are closed after the transfer to reclaim their rent.
    for proof_context in &confidential_transfer.proof_contexts {
        let context_pubkey = proof_context.context_account.pubkey();
        // Close one context per transaction so cleanup stays under the packet limit.
        send(
            &client,
            &payer,
            &[close_context_state(
                ContextStateInfo {
                    context_state_account: &context_pubkey,
                    context_state_authority: &alice_pubkey,
                },
                &payer.pubkey(),
            )],
            &[&payer, &alice],
        );
    }

    // The configured fee authority can decrypt the withheld fee amount.
    let bob_data = client.get_account(&bob_account.pubkey()).unwrap().data;
    assert_eq!(
        read_confidential_withheld_fee(&bob_data, &fee_authority_elgamal).unwrap(),
        confidential_transfer.expected_fee
    );

    // Bob applies pending credits before the withdrawal proofs are generated.
    send(
        &client,
        &payer,
        &[apply_pending_balance(&bob_account.pubkey(), &bob, &bob_data).unwrap()],
        &[&payer, &bob],
    );
    let bob_data = client.get_account(&bob_account.pubkey()).unwrap().data;
    let withdraw = withdraw_confidential_tokens(
        &bob_account.pubkey(),
        &mint.pubkey(),
        &bob,
        &bob_data,
        990,
        MINT_DECIMALS,
    )
    .unwrap();

    // Export the real withdrawal proof bytes so they can be read by proof accounts.
    let withdraw_accounts = AccountDirectory::new(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after Unix epoch")
            .as_nanos(),
    );
    for (name, pubkey) in [
        ("payer", payer.pubkey()),
        ("mint", mint.pubkey()),
        ("alice-token-account", alice_account.pubkey()),
        ("bob-token-account", bob_account.pubkey()),
    ] {
        let account = client.get_account(&pubkey).unwrap();
        write_account_file(
            withdraw_accounts.path(),
            name,
            &pubkey,
            account.lamports,
            &account.data,
            &account.owner,
            account.executable,
            account.rent_epoch,
        );
    }
    for (index, proof_context) in withdraw.proof_contexts.iter().enumerate() {
        let proof_data = &proof_context.verify_instruction.data[1..];
        let proof_lamports = client
            .get_minimum_balance_for_rent_exemption(proof_data.len())
            .unwrap();
        write_account_file(
            withdraw_accounts.path(),
            &format!("withdraw-proof-{index}"),
            &proof_context.proof_account.pubkey(),
            proof_lamports,
            proof_data,
            &solana_zk_sdk::zk_elgamal_proof_program::id(),
            false,
            0,
        );
    }

    // Restart with proof accounts preloaded, keeping proof verification transactions small.
    drop(validator);
    let validator = LocalValidator::start_with_account_directory(Some(withdraw_accounts));
    let client = validator.client();
    let bob_pubkey = bob.pubkey();
    for proof_context in &withdraw.proof_contexts {
        let context_pubkey = proof_context.context_account.pubkey();
        let proof_pubkey = proof_context.proof_account.pubkey();
        let context_rent = client
            .get_minimum_balance_for_rent_exemption(proof_context.account_space)
            .unwrap();
        let create_context = system_instruction::create_account(
            &payer.pubkey(),
            &context_pubkey,
            context_rent,
            proof_context.account_space as u64,
            &solana_zk_sdk::zk_elgamal_proof_program::id(),
        );
        send(
            &client,
            &payer,
            &[
                ComputeBudgetInstruction::set_compute_unit_limit(1_400_000),
                create_context,
                proof_context
                    .proof_instruction_type
                    .encode_verify_proof_from_account(
                        Some(ContextStateInfo {
                            context_state_account: &context_pubkey,
                            context_state_authority: &bob_pubkey,
                        }),
                        &proof_pubkey,
                        0,
                    ),
            ],
            &[&payer, &proof_context.context_account],
        );
    }
    send(
        &client,
        &payer,
        &withdraw.withdraw_instructions,
        &[&payer, &bob],
    );

    // Close the verification contexts after the withdrawal completes.
    for proof_context in &withdraw.proof_contexts {
        let context_pubkey = proof_context.context_account.pubkey();
        // Close one context per transaction so withdrawal cleanup stays small too.
        send(
            &client,
            &payer,
            &[close_context_state(
                ContextStateInfo {
                    context_state_account: &context_pubkey,
                    context_state_authority: &bob_pubkey,
                },
                &payer.pubkey(),
            )],
            &[&payer, &bob],
        );
    }

    let alice_data = client.get_account(&alice_account.pubkey()).unwrap().data;
    let bob_data = client.get_account(&bob_account.pubkey()).unwrap().data;
    assert_eq!(read_token_account(&alice_data).unwrap().base.amount, 0);
    assert_eq!(read_token_account(&bob_data).unwrap().base.amount, 990);
    assert_eq!(
        read_confidential_withheld_fee(&bob_data, &fee_authority_elgamal).unwrap(),
        10
    );

    // Alice's encrypted balance is zero after the confidential transfer.
    let alice_aes = AeKey::new_from_signer(&alice, alice_account.pubkey().as_ref()).unwrap();
    let alice_state = StateWithExtensions::<Account>::unpack(&alice_data).unwrap();
    let alice_confidential = alice_state
        .get_extension::<ConfidentialTransferAccount>()
        .unwrap();
    let available: solana_zk_sdk::encryption::auth_encryption::AeCiphertext = alice_confidential
        .decryptable_available_balance
        .try_into()
        .unwrap();
    assert_eq!(alice_aes.decrypt(&available), Some(0));
}
