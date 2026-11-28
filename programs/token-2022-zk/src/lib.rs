use {
    solana_account_info::AccountInfo, solana_program_error::ProgramResult, solana_pubkey::Pubkey,
};

solana_program_entrypoint::entrypoint!(process_instruction);

// Forward instructions to the upstream processor compiled with zk operations enabled.
fn process_instruction(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    spl_token_2022::processor::Processor::process(program_id, accounts, instruction_data)
}
