use std::{str::FromStr, time::Duration};

use crate::{
    getters::{
        get_account, get_all_operators_in_ncn, get_all_sorted_operators_for_vault, get_all_vaults,
        get_all_vaults_in_ncn, get_ballot_box, get_base_reward_receiver_rewards,
        get_base_reward_router, get_current_slot, get_epoch_snapshot, get_ncn,
        get_ncn_reward_receiver_rewards, get_ncn_reward_router, get_operator,
        get_operator_snapshot, get_stake_pool_accounts, get_tip_distribution_accounts_to_migrate,
        get_tip_router_account, get_tip_router_config, get_vault, get_vault_config,
        get_vault_registry, get_vault_update_state_tracker, get_weight_table,
    },
    handler::CliHandler,
    log::print_base58_tx,
};
use anyhow::{anyhow, Ok, Result};
use jito_bytemuck::AccountDeserialize;
use jito_restaking_client::instructions::{
    InitializeNcnBuilder, InitializeNcnOperatorStateBuilder, InitializeNcnVaultTicketBuilder,
    InitializeOperatorBuilder, InitializeOperatorVaultTicketBuilder, NcnWarmupOperatorBuilder,
    OperatorWarmupNcnBuilder, WarmupNcnVaultTicketBuilder, WarmupOperatorVaultTicketBuilder,
};
use jito_restaking_core::{
    config::Config as RestakingConfig, ncn::Ncn, ncn_operator_state::NcnOperatorState,
    ncn_vault_ticket::NcnVaultTicket, operator::Operator,
    operator_vault_ticket::OperatorVaultTicket,
};
use jito_tip_distribution_sdk::{
    derive_merkle_root_upload_authority_address,
    instruction::migrate_tda_merkle_root_upload_authority_ix,
};
use jito_tip_router_client::instructions::SwitchboardSetWeightBuilder;
use jito_tip_router_client::{
    instructions::{
        AdminRegisterStMintBuilder, AdminSetConfigFeesBuilder, AdminSetNewAdminBuilder,
        AdminSetParametersBuilder, AdminSetStMintBuilder, AdminSetTieBreakerBuilder,
        AdminSetWeightBuilder, CastVoteBuilder, CloseEpochAccountBuilder,
        DistributeBaseNcnRewardRouteBuilder, DistributeBaseRewardsBuilder,
        DistributeNcnOperatorRewardsBuilder, DistributeNcnVaultRewardsBuilder,
        InitializeBallotBoxBuilder, InitializeBaseRewardRouterBuilder,
        InitializeConfigBuilder as InitializeTipRouterConfigBuilder,
        InitializeEpochSnapshotBuilder, InitializeEpochStateBuilder,
        InitializeNcnRewardRouterBuilder, InitializeOperatorSnapshotBuilder,
        InitializeVaultRegistryBuilder, InitializeWeightTableBuilder, ReallocBallotBoxBuilder,
        ReallocBaseRewardRouterBuilder, ReallocEpochStateBuilder, ReallocOperatorSnapshotBuilder,
        ReallocVaultRegistryBuilder, ReallocWeightTableBuilder, RegisterVaultBuilder,
        RouteBaseRewardsBuilder, RouteNcnRewardsBuilder, SnapshotVaultOperatorDelegationBuilder,
    },
    types::ConfigAdminRole,
};
use jito_tip_router_core::constants::SWITCHBOARD_QUEUE;
use jito_tip_router_core::{
    account_payer::AccountPayer,
    ballot_box::BallotBox,
    base_fee_group::BaseFeeGroup,
    base_reward_router::{BaseRewardReceiver, BaseRewardRouter},
    config::Config as TipRouterConfig,
    constants::MAX_REALLOC_BYTES,
    epoch_marker::EpochMarker,
    epoch_snapshot::{EpochSnapshot, OperatorSnapshot},
    epoch_state::EpochState,
    ncn_fee_group::NcnFeeGroup,
    ncn_reward_router::{NcnRewardReceiver, NcnRewardRouter},
    vault_registry::VaultRegistry,
    weight_table::WeightTable,
};
use jito_vault_client::{
    instructions::{
        AddDelegationBuilder, CloseVaultUpdateStateTrackerBuilder,
        CrankVaultUpdateStateTrackerBuilder, InitializeVaultBuilder,
        InitializeVaultNcnTicketBuilder, InitializeVaultOperatorDelegationBuilder,
        InitializeVaultUpdateStateTrackerBuilder, MintToBuilder, UpdateVaultBalanceBuilder,
        WarmupVaultNcnTicketBuilder,
    },
    types::WithdrawalAllocationMethod,
};
use jito_vault_core::{
    burn_vault::BurnVault, config::Config as VaultConfig, vault::Vault,
    vault_ncn_ticket::VaultNcnTicket, vault_operator_delegation::VaultOperatorDelegation,
    vault_update_state_tracker::VaultUpdateStateTracker,
};
use log::info;
use solana_account_info::AccountInfo;
use solana_client::rpc_config::RpcSendTransactionConfig;
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_sdk::epoch_schedule::DEFAULT_SLOTS_PER_EPOCH;
#[allow(deprecated)]
use solana_sdk::{
    instruction::Instruction,
    native_token::sol_str_to_lamports,
    program_pack::Pack,
    pubkey::Pubkey,
    rent::Rent,
    signature::{Keypair, Signature},
    signer::Signer,
    transaction::Transaction,
};
use solana_system_interface::instruction::{self as system_instruction, create_account, transfer};
use solana_system_interface::program as system_program;
use spl_associated_token_account_interface::{
    address::get_associated_token_address, instruction::create_associated_token_account_idempotent,
};
use std::cell::RefCell;
use std::rc::Rc;
use switchboard_on_demand_client::{
    client::{
        pull_feed::{FetchUpdateParams, PullFeed},
        CrossbarClient,
    },
    QueueAccountData,
};
use tokio::time::sleep;

use jito_priority_fee_distribution_sdk;

// --------------------- ADMIN ------------------------------
#[allow(clippy::too_many_arguments)]
pub async fn admin_create_config(
    handler: &CliHandler,
    epochs_before_stall: u64,
    valid_slots_after_consensus: u64,
    epochs_after_consensus_before_close: u64,
    dao_fee_bps: u16,
    block_engine_fee: u16,
    default_ncn_fee_bps: u16,
    fee_wallet: Option<Pubkey>,
    tie_breaker_admin: Option<Pubkey>,
) -> Result<()> {
    let keypair = handler.keypair();
    let client = handler.rpc_client();

    let ncn = *handler.ncn()?;

    let (config, _, _) =
        TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn);

    let (account_payer, _, _) =
        AccountPayer::find_program_address(&handler.tip_router_program_id, &ncn);

    let fee_wallet = fee_wallet.unwrap_or_else(|| keypair.pubkey());
    let tie_breaker_admin = tie_breaker_admin.unwrap_or_else(|| keypair.pubkey());

    let mut initialize_config_ix = InitializeTipRouterConfigBuilder::new()
        .config(config)
        .ncn_admin(keypair.pubkey())
        .ncn(ncn)
        .account_payer(account_payer)
        .epochs_before_stall(epochs_before_stall)
        .valid_slots_after_consensus(valid_slots_after_consensus)
        .epochs_after_consensus_before_close(epochs_after_consensus_before_close)
        .dao_fee_bps(dao_fee_bps)
        .block_engine_fee_bps(block_engine_fee)
        .default_ncn_fee_bps(default_ncn_fee_bps)
        .tie_breaker_admin(keypair.pubkey())
        .fee_wallet(fee_wallet)
        .instruction();
    initialize_config_ix.program_id = handler.tip_router_program_id;

    let program = client.get_account(&handler.tip_router_program_id).await?;

    info!(
        "Creating config program={} program_account={:?} ix={:?}",
        &handler.tip_router_program_id, program, &initialize_config_ix
    );

    let ixs = &[initialize_config_ix];
    if handler.print_tx {
        print_base58_tx(ixs);
    } else {
        send_and_log_transaction(
            handler,
            ixs,
            &[],
            "Created Tip Router Config",
            &[
                format!("NCN: {:?}", ncn),
                format!("Ncn Admin: {:?}", keypair.pubkey()),
                format!("Fee Wallet: {:?}", fee_wallet),
                format!("Tie Breaker Admin: {:?}", tie_breaker_admin),
                format!(
                    "Valid Slots After Consensus: {:?}",
                    valid_slots_after_consensus
                ),
                format!("DAO Fee BPS: {:?}", dao_fee_bps),
                format!("Block Engine Fee BPS: {:?}", block_engine_fee),
                format!("Default NCN Fee BPS: {:?}", default_ncn_fee_bps),
            ],
        )
        .await?;
    }

    Ok(())
}

pub async fn admin_register_st_mint(
    handler: &CliHandler,
    vault: &Pubkey,
    ncn_fee_group: NcnFeeGroup,
    reward_multiplier_bps: u64,
    switchboard_feed: Option<Pubkey>,
    no_feed_weight: Option<u128>,
) -> Result<()> {
    let keypair = handler.keypair();

    let ncn = *handler.ncn()?;

    let (config, _, _) =
        TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn);

    let (vault_registry, _, _) =
        VaultRegistry::find_program_address(&handler.tip_router_program_id, &ncn);

    let vault_account = get_vault(handler, vault).await?;

    let mut register_st_mint_builder = AdminRegisterStMintBuilder::new();

    register_st_mint_builder
        .config(config)
        .admin(keypair.pubkey())
        .vault_registry(vault_registry)
        .ncn(ncn)
        .st_mint(vault_account.supported_mint)
        .ncn_fee_group(ncn_fee_group.group)
        .reward_multiplier_bps(reward_multiplier_bps);

    if let Some(switchboard_feed) = switchboard_feed {
        register_st_mint_builder.switchboard_feed(switchboard_feed);
    }

    if let Some(no_feed_weight) = no_feed_weight {
        register_st_mint_builder.no_feed_weight(no_feed_weight);
    }

    let mut register_st_mint_ix = register_st_mint_builder.instruction();
    register_st_mint_ix.program_id = handler.tip_router_program_id;

    let ixs = &[register_st_mint_ix];
    if handler.print_tx {
        print_base58_tx(ixs);
    } else {
        send_and_log_transaction(
            handler,
            ixs,
            &[],
            "Registered ST Mint",
            &[
                format!("NCN: {:?}", ncn),
                format!("ST Mint: {:?}", vault_account.supported_mint),
                format!("NCN Fee Group: {:?}", ncn_fee_group.group),
                format!("Reward Multiplier BPS: {:?}", reward_multiplier_bps),
                format!(
                    "Switchboard Feed: {:?}",
                    switchboard_feed.unwrap_or_default()
                ),
                format!("No Feed Weight: {:?}", no_feed_weight.unwrap_or_default()),
            ],
        )
        .await?;
    }

    Ok(())
}

/// Updates an already registered ST mint entry. Every field is optional - `None` leaves the
/// on-chain value untouched.
///
/// Note that `switchboard_feed` wins over `no_feed_weight` when the weight is set: the program
/// only falls back to `no_feed_weight` when the registered feed is `Pubkey::default()`. Moving a
/// mint to a fixed weight therefore means clearing the feed and setting the weight together.
pub async fn admin_set_st_mint(
    handler: &CliHandler,
    st_mint: &Pubkey,
    ncn_fee_group: Option<u8>,
    reward_multiplier_bps: Option<u64>,
    switchboard_feed: Option<Pubkey>,
    no_feed_weight: Option<u128>,
) -> Result<()> {
    if ncn_fee_group.is_none()
        && reward_multiplier_bps.is_none()
        && switchboard_feed.is_none()
        && no_feed_weight.is_none()
    {
        return Err(anyhow!(
            "nothing to update; pass at least one of --ncn-fee-group, --reward-multiplier-bps, \
             --switchboard-feed, --clear-switchboard-feed, --no-feed-weight"
        ));
    }

    let keypair = handler.keypair();
    let ncn = *handler.ncn()?;

    let (config, _, _) =
        TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn);

    let (vault_registry_pda, _, _) =
        VaultRegistry::find_program_address(&handler.tip_router_program_id, &ncn);

    // The program checks the signer against the NCN's program admin, which is often a multisig
    // rather than the local keypair, so build the instruction for whoever is admin on-chain.
    let admin = get_ncn(handler).await?.ncn_program_admin;

    if admin != keypair.pubkey() && !handler.print_tx {
        return Err(anyhow!(
            "NCN program admin {} differs from the local keypair {}; \
             the CLI cannot sign on behalf of that account. \
             Add --print-tx to export the transaction for signing externally (e.g. Squads).",
            admin,
            keypair.pubkey()
        ));
    }

    let vault_registry = get_vault_registry(handler).await?;
    let mint_entry = vault_registry.get_mint_entry(st_mint).map_err(|_| {
        anyhow!(
            "ST mint {} is not in the vault registry; register it with admin-register-st-mint first",
            st_mint
        )
    })?;

    let updated_switchboard_feed =
        switchboard_feed.unwrap_or_else(|| *mint_entry.switchboard_feed());
    let updated_no_feed_weight = no_feed_weight.unwrap_or_else(|| mint_entry.no_feed_weight());

    if updated_switchboard_feed.eq(&Pubkey::default()) && updated_no_feed_weight == 0 {
        return Err(anyhow!(
            "entry would have neither a Switchboard feed nor a no feed weight; \
             pass --no-feed-weight in the same call that clears the feed"
        ));
    }

    if !updated_switchboard_feed.eq(&Pubkey::default()) && updated_no_feed_weight != 0 {
        log::warn!(
            "No feed weight is ignored while a Switchboard feed is set st_mint={} switchboard_feed={} no_feed_weight={}",
            st_mint,
            updated_switchboard_feed,
            updated_no_feed_weight
        );
    }

    let mut set_st_mint_builder = AdminSetStMintBuilder::new();

    set_st_mint_builder
        .config(config)
        .ncn(ncn)
        .vault_registry(vault_registry_pda)
        .admin(admin)
        .st_mint(*st_mint);

    if let Some(ncn_fee_group) = ncn_fee_group {
        set_st_mint_builder.ncn_fee_group(ncn_fee_group);
    }

    if let Some(reward_multiplier_bps) = reward_multiplier_bps {
        set_st_mint_builder.reward_multiplier_bps(reward_multiplier_bps);
    }

    if let Some(switchboard_feed) = switchboard_feed {
        set_st_mint_builder.switchboard_feed(switchboard_feed);
    }

    if let Some(no_feed_weight) = no_feed_weight {
        set_st_mint_builder.no_feed_weight(no_feed_weight);
    }

    let mut set_st_mint_ix = set_st_mint_builder.instruction();
    set_st_mint_ix.program_id = handler.tip_router_program_id;

    let ixs = &[set_st_mint_ix];
    if handler.print_tx {
        print_base58_tx(ixs);
    } else {
        send_and_log_transaction(
            handler,
            ixs,
            &[],
            "Set ST Mint",
            &[
                format!("NCN: {:?}", ncn),
                format!("ST Mint: {:?}", st_mint),
                format!(
                    "NCN Fee Group: {:?} -> {:?}",
                    mint_entry.ncn_fee_group().group,
                    ncn_fee_group.unwrap_or_else(|| mint_entry.ncn_fee_group().group)
                ),
                format!(
                    "Reward Multiplier BPS: {:?} -> {:?}",
                    mint_entry.reward_multiplier_bps(),
                    reward_multiplier_bps.unwrap_or_else(|| mint_entry.reward_multiplier_bps())
                ),
                format!(
                    "Switchboard Feed: {:?} -> {:?}",
                    mint_entry.switchboard_feed(),
                    updated_switchboard_feed
                ),
                format!(
                    "No Feed Weight: {:?} -> {:?}",
                    mint_entry.no_feed_weight(),
                    updated_no_feed_weight
                ),
            ],
        )
        .await?;
    }

    Ok(())
}

pub async fn admin_set_weight(
    handler: &CliHandler,
    vault: &Pubkey,
    epoch: u64,
    weight: u128,
) -> Result<()> {
    let vault_account = get_vault(handler, vault).await?;

    admin_set_weight_with_st_mint(handler, &vault_account.supported_mint, epoch, weight).await
}

pub async fn admin_set_weight_with_st_mint(
    handler: &CliHandler,
    st_mint: &Pubkey,
    epoch: u64,
    weight: u128,
) -> Result<()> {
    let keypair = handler.keypair();

    let ncn = *handler.ncn()?;

    let (weight_table, _, _) =
        WeightTable::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let mut admin_set_weight_ix = AdminSetWeightBuilder::new()
        .ncn(ncn)
        .weight_table(weight_table)
        .epoch_state(epoch_state)
        .weight_table_admin(keypair.pubkey())
        .st_mint(*st_mint)
        .weight(weight)
        .epoch(epoch)
        .instruction();
    admin_set_weight_ix.program_id = handler.tip_router_program_id;

    let ixs = &[admin_set_weight_ix];
    if handler.print_tx {
        print_base58_tx(ixs);
    } else {
        send_and_log_transaction(
            handler,
            ixs,
            &[],
            "Set Weight",
            &[
                format!("NCN: {:?}", ncn),
                format!("Epoch: {:?}", epoch),
                format!("ST Mint: {:?}", st_mint),
                format!("Weight: {:?}", weight),
            ],
        )
        .await?;
    }

    Ok(())
}

pub async fn admin_set_tie_breaker(
    handler: &CliHandler,
    epoch: u64,
    meta_merkle_root: [u8; 32],
    tie_breaker_admin: Option<Pubkey>,
) -> Result<()> {
    let keypair = handler.keypair();

    let ncn = *handler.ncn()?;

    let admin = tie_breaker_admin.unwrap_or_else(|| keypair.pubkey());

    if admin != keypair.pubkey() && !handler.print_tx {
        return Err(anyhow!(
            "--tie-breaker-admin differs from the local keypair; \
             the CLI cannot sign on behalf of that account. \
             Add --print-tx to export the transaction for signing externally (e.g. Squads)."
        ));
    }

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (ncn_config, _, _) =
        TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn);

    let (ballot_box, _, _) =
        BallotBox::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let mut set_tie_breaker_ix = AdminSetTieBreakerBuilder::new()
        .epoch_state(epoch_state)
        .config(ncn_config)
        .ballot_box(ballot_box)
        .ncn(ncn)
        .tie_breaker_admin(admin)
        .meta_merkle_root(meta_merkle_root)
        .epoch(epoch)
        .instruction();
    set_tie_breaker_ix.program_id = handler.tip_router_program_id;

    let ixs = &[set_tie_breaker_ix];
    if handler.print_tx {
        print_base58_tx(ixs);
    } else {
        send_and_log_transaction(
            handler,
            ixs,
            &[],
            "Set Tie Breaker",
            &[
                format!("NCN: {:?}", ncn),
                format!("Meta Merkle Root: {:?}", meta_merkle_root),
                format!("Epoch: {:?}", epoch),
            ],
        )
        .await?;
    }

    Ok(())
}

pub async fn admin_set_new_admin(
    handler: &CliHandler,
    new_admin: &Pubkey,
    set_fee_admin: bool,
    set_tie_breaker_admin: bool,
) -> Result<()> {
    let keypair = handler.keypair();
    let ncn = *handler.ncn()?;

    let config_pda = TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn).0;

    let roles = [
        (set_fee_admin, ConfigAdminRole::FeeAdmin),
        (set_tie_breaker_admin, ConfigAdminRole::TieBreakerAdmin),
    ];

    for (should_set, role) in roles.iter() {
        if !should_set {
            continue;
        }

        let mut ix = AdminSetNewAdminBuilder::new()
            .config(config_pda)
            .ncn(ncn)
            .ncn_admin(keypair.pubkey())
            .new_admin(*new_admin)
            .role(*role)
            .instruction();
        ix.program_id = handler.tip_router_program_id;

        let ixs = &[ix];
        if handler.print_tx {
            print_base58_tx(ixs);
        } else {
            send_and_log_transaction(
                handler,
                ixs,
                &[],
                "Admin Set New Admin",
                &[
                    format!("NCN: {:?}", ncn),
                    format!("New Admin: {:?}", new_admin),
                    format!("Role: {:?}", role),
                ],
            )
            .await?;
        }
    }

    Ok(())
}

pub async fn admin_set_parameters(
    handler: &CliHandler,
    epochs_before_stall: Option<u64>,
    epochs_after_consensus_before_close: Option<u64>,
    valid_slots_after_consensus: Option<u64>,
    starting_valid_epoch: Option<u64>,
) -> Result<()> {
    let keypair = handler.keypair();
    let ncn = *handler.ncn()?;

    let config_pda = TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn).0;

    let mut ix = AdminSetParametersBuilder::new();
    ix.config(config_pda).ncn(ncn).ncn_admin(keypair.pubkey());

    if let Some(epochs) = epochs_before_stall {
        ix.epochs_before_stall(epochs);
    }

    if let Some(epochs) = epochs_after_consensus_before_close {
        ix.epochs_after_consensus_before_close(epochs);
    }

    if let Some(slots) = valid_slots_after_consensus {
        ix.valid_slots_after_consensus(slots);
    }

    if let Some(epoch) = starting_valid_epoch {
        ix.starting_valid_epoch(epoch);
    }

    let mut admin_set_parameters_ix = ix.instruction();
    admin_set_parameters_ix.program_id = handler.tip_router_program_id;

    let ixs = &[admin_set_parameters_ix];
    if handler.print_tx {
        print_base58_tx(ixs);
    } else {
        send_and_log_transaction(
            handler,
            ixs,
            &[],
            "Set Parameters",
            &[
                format!("NCN: {:?}", ncn),
                format!("Epochs Before Stall: {:?}", epochs_before_stall),
                format!(
                    "Epochs After Consensus Before Close: {:?}",
                    epochs_after_consensus_before_close
                ),
                format!(
                    "Valid Slots After Consensus: {:?}",
                    valid_slots_after_consensus
                ),
            ],
        )
        .await?;
    }

    Ok(())
}

pub async fn admin_fund_account_payer(handler: &CliHandler, amount: f64) -> Result<()> {
    let keypair = handler.keypair();
    let ncn = *handler.ncn()?;

    let (account_payer, _, _) =
        AccountPayer::find_program_address(&handler.tip_router_program_id, &ncn);

    let transfer_ix = transfer(
        &keypair.pubkey(),
        &account_payer,
        sol_str_to_lamports(&amount.to_string())
            .ok_or_else(|| anyhow!("invalid SOL amount: {amount}"))?,
    );

    let ixs = &[transfer_ix];
    if handler.print_tx {
        print_base58_tx(ixs);
    } else {
        send_and_log_transaction(
            handler,
            ixs,
            &[],
            "Fund Account Payer",
            &[
                format!("NCN: {:?}", ncn),
                format!("Amount: {:?} SOL", amount),
            ],
        )
        .await?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn admin_set_config_fees(
    handler: &CliHandler,
    new_block_engine_fee_bps: Option<u16>,
    base_fee_group: Option<u8>,
    new_base_fee_wallet: Option<String>,
    new_base_fee_bps: Option<u16>,
    ncn_fee_group: Option<u8>,
    new_ncn_fee_bps: Option<u16>,
    new_priority_fee_distribution_fee_bps: Option<u16>,
) -> Result<()> {
    let keypair = handler.keypair();
    let ncn = *handler.ncn()?;

    let config_pda = TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn).0;

    let mut ix = AdminSetConfigFeesBuilder::new();
    ix.config(config_pda).ncn(ncn).ncn_admin(keypair.pubkey());

    if let Some(fee) = new_block_engine_fee_bps {
        ix.new_block_engine_fee_bps(fee);
    }

    if let Some(group) = base_fee_group {
        ix.base_fee_group(group);
    }

    if let Some(wallet) = &new_base_fee_wallet {
        let wallet = Pubkey::from_str(wallet).map_err(|_| anyhow!("Invalid wallet address"))?;
        ix.new_base_fee_wallet(wallet);
    }

    if let Some(fee) = new_base_fee_bps {
        ix.new_base_fee_bps(fee);
    }

    if let Some(group) = ncn_fee_group {
        ix.ncn_fee_group(group);
    }

    if let Some(fee) = new_ncn_fee_bps {
        ix.new_ncn_fee_bps(fee);
    }

    if let Some(fee) = new_priority_fee_distribution_fee_bps {
        ix.new_priority_fee_distribution_fee_bps(fee);
    }

    let mut admin_set_config_fees_ix = ix.instruction();
    admin_set_config_fees_ix.program_id = handler.tip_router_program_id;

    let ixs = &[admin_set_config_fees_ix];
    if handler.print_tx {
        print_base58_tx(ixs);
    } else {
        send_and_log_transaction(
            handler,
            ixs,
            &[],
            "Set Config Fees",
            &[
                format!("NCN: {:?}", ncn),
                format!("New Block Engine Fee BPS: {:?}", new_block_engine_fee_bps),
                format!("Base Fee Group: {:?}", base_fee_group),
                format!("New Base Fee Wallet: {:?}", new_base_fee_wallet),
                format!("New Base Fee BPS: {:?}", new_base_fee_bps),
                format!("NCN Fee Group: {:?}", ncn_fee_group),
                format!("New NCN Fee BPS: {:?}", new_ncn_fee_bps),
                format!(
                    "New Priority Fee Distribution Fee BPS: {:?}",
                    new_priority_fee_distribution_fee_bps
                ),
            ],
        )
        .await?;
    }

    Ok(())
}

// --------------------- TIP ROUTER ------------------------------

pub async fn create_vault_registry(handler: &CliHandler) -> Result<()> {
    let ncn = *handler.ncn()?;

    let (config, _, _) =
        TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn);

    let (vault_registry, _, _) =
        VaultRegistry::find_program_address(&handler.tip_router_program_id, &ncn);

    let (account_payer, _, _) =
        AccountPayer::find_program_address(&handler.tip_router_program_id, &ncn);

    let vault_registry_account = get_tip_router_account(handler, &vault_registry).await?;

    // Skip if vault registry already exists
    if vault_registry_account.is_none() {
        let mut initialize_vault_registry_ix = InitializeVaultRegistryBuilder::new()
            .config(config)
            .account_payer(account_payer)
            .ncn(ncn)
            .vault_registry(vault_registry)
            .instruction();
        initialize_vault_registry_ix.program_id = handler.tip_router_program_id;

        send_and_log_transaction(
            handler,
            &[initialize_vault_registry_ix],
            &[],
            "Created Vault Registry",
            &[format!("NCN: {:?}", ncn)],
        )
        .await?;
    }

    // Number of reallocations needed based on VaultRegistry::SIZE
    let num_reallocs = (VaultRegistry::SIZE as f64 / MAX_REALLOC_BYTES as f64).ceil() as u64 - 1;

    let mut realloc_vault_registry_ix = ReallocVaultRegistryBuilder::new()
        .config(config)
        .vault_registry(vault_registry)
        .ncn(ncn)
        .account_payer(account_payer)
        .system_program(system_program::id())
        .instruction();
    realloc_vault_registry_ix.program_id = handler.tip_router_program_id;

    let mut realloc_ixs = Vec::with_capacity(num_reallocs as usize);
    realloc_ixs.push(ComputeBudgetInstruction::set_compute_unit_limit(1_400_000));
    for _ in 0..num_reallocs {
        realloc_ixs.push(realloc_vault_registry_ix.clone());
    }

    send_and_log_transaction(
        handler,
        &realloc_ixs,
        &[],
        "Reallocated Vault Registry",
        &[
            format!("NCN: {:?}", ncn),
            format!("Number of reallocations: {:?}", num_reallocs),
        ],
    )
    .await?;

    Ok(())
}

pub async fn register_vault(handler: &CliHandler, vault: &Pubkey) -> Result<()> {
    let ncn = *handler.ncn()?;
    let vault = *vault;

    let (tip_router_config, _, _) =
        TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn);

    let (vault_registry, _, _) =
        VaultRegistry::find_program_address(&handler.tip_router_program_id, &ncn);

    let (ncn_vault_ticket, _, _) =
        NcnVaultTicket::find_program_address(&handler.restaking_program_id, &ncn, &vault);

    let mut register_vault_ix = RegisterVaultBuilder::new()
        .config(tip_router_config)
        .vault_registry(vault_registry)
        .vault(vault)
        .ncn(ncn)
        .ncn_vault_ticket(ncn_vault_ticket)
        .vault_registry(vault_registry)
        .instruction();
    register_vault_ix.program_id = handler.tip_router_program_id;

    send_and_log_transaction(
        handler,
        &[register_vault_ix],
        &[],
        "Registered Vault",
        &[format!("NCN: {:?}", ncn), format!("Vault: {:?}", vault)],
    )
    .await?;

    Ok(())
}

pub async fn create_epoch_state(handler: &CliHandler, epoch: u64) -> Result<()> {
    let ncn = *handler.ncn()?;

    let (config, _, _) =
        TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn);

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (account_payer, _, _) =
        AccountPayer::find_program_address(&handler.tip_router_program_id, &ncn);
    let (epoch_marker, _, _) =
        EpochMarker::find_program_address(&jito_tip_router_program::id(), &ncn, epoch);

    let epoch_state_account = get_tip_router_account(handler, &epoch_state).await?;

    // Skip if ballot box already exists
    if epoch_state_account.is_none() {
        // Initialize ballot box
        let mut initialize_ballot_box_ix = InitializeEpochStateBuilder::new()
            .epoch_marker(epoch_marker)
            .config(config)
            .epoch_state(epoch_state)
            .ncn(ncn)
            .epoch(epoch)
            .account_payer(account_payer)
            .system_program(system_program::id())
            .instruction();
        initialize_ballot_box_ix.program_id = handler.tip_router_program_id;

        send_and_log_transaction(
            handler,
            &[initialize_ballot_box_ix],
            &[],
            "Initialized Epoch State",
            &[format!("NCN: {:?}", ncn), format!("Epoch: {:?}", epoch)],
        )
        .await?;
    }

    // Number of reallocations needed based on BallotBox::SIZE
    let num_reallocs = (EpochState::SIZE as f64 / MAX_REALLOC_BYTES as f64).ceil() as u64 - 1;

    // Realloc ballot box
    let mut realloc_ballot_box_ix = ReallocEpochStateBuilder::new()
        .config(config)
        .epoch_state(epoch_state)
        .ncn(ncn)
        .epoch(epoch)
        .account_payer(account_payer)
        .system_program(system_program::id())
        .instruction();
    realloc_ballot_box_ix.program_id = handler.tip_router_program_id;

    let mut realloc_ixs = Vec::with_capacity(num_reallocs as usize);
    realloc_ixs.push(ComputeBudgetInstruction::set_compute_unit_limit(1_400_000));
    for _ in 0..num_reallocs {
        realloc_ixs.push(realloc_ballot_box_ix.clone());
    }

    send_and_log_transaction(
        handler,
        &realloc_ixs,
        &[],
        "Reallocated Epoch State",
        &[
            format!("NCN: {:?}", ncn),
            format!("Epoch: {:?}", epoch),
            format!("Number of reallocations: {:?}", num_reallocs),
        ],
    )
    .await?;

    Ok(())
}

pub async fn create_weight_table(handler: &CliHandler, epoch: u64) -> Result<()> {
    let ncn = *handler.ncn()?;

    let (config, _, _) =
        TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn);

    let (vault_registry, _, _) =
        VaultRegistry::find_program_address(&handler.tip_router_program_id, &ncn);

    let (weight_table, _, _) =
        WeightTable::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (account_payer, _, _) =
        AccountPayer::find_program_address(&handler.tip_router_program_id, &ncn);
    let (epoch_marker, _, _) =
        EpochMarker::find_program_address(&jito_tip_router_program::id(), &ncn, epoch);

    let weight_table_account = get_tip_router_account(handler, &weight_table).await?;

    // Skip if weight table already exists
    if weight_table_account.is_none() {
        // Initialize weight table
        let mut initialize_weight_table_ix = InitializeWeightTableBuilder::new()
            .epoch_marker(epoch_marker)
            .vault_registry(vault_registry)
            .ncn(ncn)
            .epoch_state(epoch_state)
            .weight_table(weight_table)
            .account_payer(account_payer)
            .system_program(system_program::id())
            .epoch(epoch)
            .instruction();
        initialize_weight_table_ix.program_id = handler.tip_router_program_id;

        send_and_log_transaction(
            handler,
            &[initialize_weight_table_ix],
            &[],
            "Initialized Weight Table",
            &[format!("NCN: {:?}", ncn), format!("Epoch: {:?}", epoch)],
        )
        .await?;
    }

    // Number of reallocations needed based on WeightTable::SIZE
    let num_reallocs = (WeightTable::SIZE as f64 / MAX_REALLOC_BYTES as f64).ceil() as u64 - 1;

    // Realloc weight table
    let mut realloc_weight_table_ix = ReallocWeightTableBuilder::new()
        .config(config)
        .weight_table(weight_table)
        .ncn(ncn)
        .epoch_state(epoch_state)
        .vault_registry(vault_registry)
        .epoch(epoch)
        .account_payer(account_payer)
        .system_program(system_program::id())
        .instruction();
    realloc_weight_table_ix.program_id = handler.tip_router_program_id;

    let mut realloc_ixs = Vec::with_capacity(num_reallocs as usize);
    realloc_ixs.push(ComputeBudgetInstruction::set_compute_unit_limit(1_400_000));
    for _ in 0..num_reallocs {
        realloc_ixs.push(realloc_weight_table_ix.clone());
    }

    send_and_log_transaction(
        handler,
        &realloc_ixs,
        &[],
        "Reallocated Weight Table",
        &[
            format!("NCN: {:?}", ncn),
            format!("Epoch: {:?}", epoch),
            format!("Number of reallocations: {:?}", num_reallocs),
        ],
    )
    .await?;

    Ok(())
}

#[allow(deprecated)]
pub async fn crank_switchboard(handler: &CliHandler, switchboard_feed: &Pubkey) -> Result<()> {
    async fn wait_for_x_slots_after_epoch(handler: &CliHandler, slots: u64) -> Result<()> {
        loop {
            let current_slot = handler.rpc_client().get_slot().await?;
            if current_slot % DEFAULT_SLOTS_PER_EPOCH > slots {
                break;
            }
            sleep(Duration::from_millis(500)).await;
        }
        Ok(())
    }

    let switchboard_context = handler.switchboard_context();

    let client = handler.rpc_client();
    let payer = handler.keypair();

    if switchboard_feed.eq(&Pubkey::default()) {
        return Ok(());
    }

    wait_for_x_slots_after_epoch(handler, 400).await?;

    // STATIC PUBKEY
    let queue_key = SWITCHBOARD_QUEUE;

    let mut queue_account = client
        .get_account_with_commitment(&queue_key, handler.commitment)
        .await?
        .value
        .expect("Queue account not found");
    let queue_account_info = AccountInfo {
        key: &queue_key,
        is_signer: false,
        is_writable: true,
        owner: &queue_account.owner,
        lamports: Rc::new(RefCell::new(&mut queue_account.lamports)),
        data: Rc::new(RefCell::new(&mut queue_account.data)),
        executable: false,
        _unused: 0,
    };

    let queue = *QueueAccountData::new(&queue_account_info)?;

    let gateways = &queue.fetch_gateways(client).await?;

    if gateways.is_empty() {
        return Err(anyhow!("No gateways found"));
    }

    let crossbar = CrossbarClient::default();
    let mut update_ix = None;
    let mut last_error = None;
    for (index, gateway) in gateways.iter().enumerate() {
        log::info!(
            "Fetching Switchboard update attempt={}/{} gateway={}",
            index + 1,
            gateways.len(),
            gateway.url()
        );

        match PullFeed::fetch_update_ix(
            switchboard_context.clone(),
            client,
            FetchUpdateParams {
                feed: *switchboard_feed,
                payer: payer.pubkey(),
                gateway: gateway.clone(),
                crossbar: Some(crossbar.clone()),
                ..Default::default()
            },
        )
        .await
        {
            std::result::Result::Ok((ix, _, _, _)) => {
                update_ix = Some(ix);
                break;
            }
            Err(error) => {
                log::warn!(
                    "Failed to fetch Switchboard update gateway={}: {:?}",
                    gateway.url(),
                    error
                );
                last_error = Some(error);
            }
        }
    }
    let ix = update_ix.ok_or_else(|| {
        anyhow!(
            "Failed to fetch Switchboard update from all {} gateways. Last error: {:?}",
            gateways.len(),
            last_error
        )
    })?;

    send_and_log_transaction(
        handler,
        &[
            ComputeBudgetInstruction::set_compute_unit_limit(1_400_000),
            ix,
        ],
        &[],
        "Crank Switchboard",
        &[format!("FEED: {:?}", switchboard_feed)],
    )
    .await?;

    Ok(())
}

pub async fn set_weight(handler: &CliHandler, vault: &Pubkey, epoch: u64) -> Result<()> {
    let vault_account = get_vault(handler, vault).await?;

    set_weight_with_st_mint(handler, &vault_account.supported_mint, epoch).await
}

pub async fn set_weight_with_st_mint(
    handler: &CliHandler,
    st_mint: &Pubkey,
    epoch: u64,
) -> Result<()> {
    let ncn = *handler.ncn()?;

    let vault_registry = get_vault_registry(handler).await?;

    let mint_entry = vault_registry.get_mint_entry(st_mint)?;
    let switchboard_feed = mint_entry.switchboard_feed();

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (weight_table, _, _) =
        WeightTable::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    // Crank Switchboard
    let result = crank_switchboard(handler, switchboard_feed).await;
    if let Err(e) = result {
        let switchboard_feed = format!(
            "https://ondemand.switchboard.xyz/solana/mainnet/feed/{}",
            switchboard_feed
        );
        log::error!(
            "Failed to crank Switchboard, manual crank needed feed={}: {:#}",
            switchboard_feed,
            e
        );
    }

    let mut set_weight_ix = SwitchboardSetWeightBuilder::new()
        .ncn(ncn)
        .weight_table(weight_table)
        .epoch_state(epoch_state)
        .st_mint(*st_mint)
        .switchboard_feed(*switchboard_feed)
        .epoch(epoch)
        .instruction();
    set_weight_ix.program_id = handler.tip_router_program_id;

    send_and_log_transaction(
        handler,
        &[set_weight_ix],
        &[],
        "Set Weight Using Switchboard Feed",
        &[
            format!("NCN: {:?}", ncn),
            format!("Epoch: {:?}", epoch),
            format!("ST Mint: {:?}", st_mint),
            format!("Switchboard Feed: {:?}", switchboard_feed),
        ],
    )
    .await?;

    Ok(())
}

pub async fn create_epoch_snapshot(handler: &CliHandler, epoch: u64) -> Result<()> {
    let ncn = *handler.ncn()?;

    let (config, _, _) =
        TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn);

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (weight_table, _, _) =
        WeightTable::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (epoch_snapshot, _, _) =
        EpochSnapshot::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (account_payer, _, _) =
        AccountPayer::find_program_address(&handler.tip_router_program_id, &ncn);
    let (epoch_marker, _, _) =
        EpochMarker::find_program_address(&jito_tip_router_program::id(), &ncn, epoch);

    let mut initialize_epoch_snapshot_ix = InitializeEpochSnapshotBuilder::new()
        .epoch_marker(epoch_marker)
        .config(config)
        .ncn(ncn)
        .epoch_state(epoch_state)
        .weight_table(weight_table)
        .epoch_snapshot(epoch_snapshot)
        .account_payer(account_payer)
        .system_program(system_program::id())
        .epoch(epoch)
        .instruction();
    initialize_epoch_snapshot_ix.program_id = handler.tip_router_program_id;

    send_and_log_transaction(
        handler,
        &[initialize_epoch_snapshot_ix],
        &[],
        "Initialized Epoch Snapshot",
        &[format!("NCN: {:?}", ncn), format!("Epoch: {:?}", epoch)],
    )
    .await?;

    Ok(())
}

pub async fn create_operator_snapshot(
    handler: &CliHandler,
    operator: &Pubkey,
    epoch: u64,
) -> Result<()> {
    let ncn = *handler.ncn()?;

    let operator = *operator;

    let (config, _, _) =
        TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn);

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (ncn_operator_state, _, _) =
        NcnOperatorState::find_program_address(&handler.restaking_program_id, &ncn, &operator);

    let (epoch_snapshot, _, _) =
        EpochSnapshot::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (operator_snapshot, _, _) = OperatorSnapshot::find_program_address(
        &handler.tip_router_program_id,
        &operator,
        &ncn,
        epoch,
    );

    let (account_payer, _, _) =
        AccountPayer::find_program_address(&handler.tip_router_program_id, &ncn);
    let (epoch_marker, _, _) =
        EpochMarker::find_program_address(&jito_tip_router_program::id(), &ncn, epoch);

    let operator_snapshot_account = get_tip_router_account(handler, &operator_snapshot).await?;

    // Skip if operator snapshot already exists
    if operator_snapshot_account.is_none() {
        // Initialize operator snapshot
        let mut initialize_operator_snapshot_ix = InitializeOperatorSnapshotBuilder::new()
            .epoch_marker(epoch_marker)
            .config(config)
            .ncn(ncn)
            .operator(operator)
            .epoch_state(epoch_state)
            .ncn_operator_state(ncn_operator_state)
            .epoch_snapshot(epoch_snapshot)
            .operator_snapshot(operator_snapshot)
            .account_payer(account_payer)
            .system_program(system_program::id())
            .epoch(epoch)
            .instruction();
        initialize_operator_snapshot_ix.program_id = handler.tip_router_program_id;

        send_and_log_transaction(
            handler,
            &[initialize_operator_snapshot_ix],
            &[],
            "Initialized Operator Snapshot",
            &[
                format!("NCN: {:?}", ncn),
                format!("Operator: {:?}", operator),
                format!("Epoch: {:?}", epoch),
            ],
        )
        .await?;
    }

    // Number of reallocations needed based on OperatorSnapshot::SIZE
    let num_reallocs = (OperatorSnapshot::SIZE as f64 / MAX_REALLOC_BYTES as f64).ceil() as u64 - 1;

    // Realloc operator snapshot
    let mut realloc_operator_snapshot_ix = ReallocOperatorSnapshotBuilder::new()
        .config(config)
        .restaking_config(RestakingConfig::find_program_address(&handler.restaking_program_id).0)
        .ncn(ncn)
        .operator(operator)
        .epoch_state(epoch_state)
        .ncn_operator_state(ncn_operator_state)
        .epoch_snapshot(epoch_snapshot)
        .operator_snapshot(operator_snapshot)
        .account_payer(account_payer)
        .system_program(system_program::id())
        .epoch(epoch)
        .instruction();
    realloc_operator_snapshot_ix.program_id = handler.tip_router_program_id;

    let mut realloc_ixs = Vec::with_capacity(num_reallocs as usize);
    realloc_ixs.push(ComputeBudgetInstruction::set_compute_unit_limit(1_400_000));
    for _ in 0..num_reallocs {
        realloc_ixs.push(realloc_operator_snapshot_ix.clone());
    }

    send_and_log_transaction(
        handler,
        &realloc_ixs,
        &[],
        "Reallocated Operator Snapshot",
        &[
            format!("NCN: {:?}", ncn),
            format!("Operator: {:?}", operator),
            format!("Epoch: {:?}", epoch),
            format!("Number of reallocations: {:?}", num_reallocs),
        ],
    )
    .await?;

    Ok(())
}

pub async fn snapshot_vault_operator_delegation(
    handler: &CliHandler,
    vault: &Pubkey,
    operator: &Pubkey,
    epoch: u64,
) -> Result<()> {
    let ncn = *handler.ncn()?;

    let vault = *vault;
    let operator = *operator;

    let (config, _, _) =
        TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn);

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (restaking_config, _, _) =
        RestakingConfig::find_program_address(&handler.restaking_program_id);

    let (vault_ncn_ticket, _, _) =
        VaultNcnTicket::find_program_address(&handler.vault_program_id, &vault, &ncn);

    let (ncn_vault_ticket, _, _) =
        NcnVaultTicket::find_program_address(&handler.restaking_program_id, &ncn, &vault);

    let (vault_operator_delegation, _, _) =
        VaultOperatorDelegation::find_program_address(&handler.vault_program_id, &vault, &operator);

    let (weight_table, _, _) =
        WeightTable::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (epoch_snapshot, _, _) =
        EpochSnapshot::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (operator_snapshot, _, _) = OperatorSnapshot::find_program_address(
        &handler.tip_router_program_id,
        &operator,
        &ncn,
        epoch,
    );

    let mut snapshot_vault_operator_delegation_ix = SnapshotVaultOperatorDelegationBuilder::new()
        .config(config)
        .epoch_state(epoch_state)
        .restaking_config(restaking_config)
        .ncn(ncn)
        .operator(operator)
        .vault(vault)
        .vault_ncn_ticket(vault_ncn_ticket)
        .ncn_vault_ticket(ncn_vault_ticket)
        .vault_operator_delegation(vault_operator_delegation)
        .weight_table(weight_table)
        .epoch_snapshot(epoch_snapshot)
        .operator_snapshot(operator_snapshot)
        .epoch(epoch)
        .instruction();
    snapshot_vault_operator_delegation_ix.program_id = handler.tip_router_program_id;

    send_and_log_transaction(
        handler,
        &[snapshot_vault_operator_delegation_ix],
        &[],
        "Snapshotted Vault Operator Delegation",
        &[
            format!("NCN: {:?}", ncn),
            format!("Vault: {:?}", vault),
            format!("Operator: {:?}", operator),
            format!("Epoch: {:?}", epoch),
        ],
    )
    .await?;

    Ok(())
}

pub async fn create_ballot_box(handler: &CliHandler, epoch: u64) -> Result<()> {
    let ncn = *handler.ncn()?;

    let (config, _, _) =
        TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn);

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (ballot_box, _, _) =
        BallotBox::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (account_payer, _, _) =
        AccountPayer::find_program_address(&handler.tip_router_program_id, &ncn);
    let (epoch_marker, _, _) =
        EpochMarker::find_program_address(&jito_tip_router_program::id(), &ncn, epoch);

    let ballot_box_account = get_tip_router_account(handler, &ballot_box).await?;

    // Skip if ballot box already exists
    if ballot_box_account.is_none() {
        // Initialize ballot box
        let mut initialize_ballot_box_ix = InitializeBallotBoxBuilder::new()
            .epoch_marker(epoch_marker)
            .config(config)
            .epoch_state(epoch_state)
            .ballot_box(ballot_box)
            .ncn(ncn)
            .epoch(epoch)
            .account_payer(account_payer)
            .system_program(system_program::id())
            .instruction();
        initialize_ballot_box_ix.program_id = handler.tip_router_program_id;

        send_and_log_transaction(
            handler,
            &[initialize_ballot_box_ix],
            &[],
            "Initialized Ballot Box",
            &[format!("NCN: {:?}", ncn), format!("Epoch: {:?}", epoch)],
        )
        .await?;
    }

    // Number of reallocations needed based on BallotBox::SIZE
    let num_reallocs = (BallotBox::SIZE as f64 / MAX_REALLOC_BYTES as f64).ceil() as u64 - 1;

    // Realloc ballot box
    let mut realloc_ballot_box_ix = ReallocBallotBoxBuilder::new()
        .config(config)
        .epoch_state(epoch_state)
        .ballot_box(ballot_box)
        .ncn(ncn)
        .epoch(epoch)
        .account_payer(account_payer)
        .system_program(system_program::id())
        .instruction();
    realloc_ballot_box_ix.program_id = handler.tip_router_program_id;

    let mut realloc_ixs = Vec::with_capacity(num_reallocs as usize);
    realloc_ixs.push(ComputeBudgetInstruction::set_compute_unit_limit(1_400_000));
    for _ in 0..num_reallocs {
        realloc_ixs.push(realloc_ballot_box_ix.clone());
    }

    send_and_log_transaction(
        handler,
        &realloc_ixs,
        &[],
        "Reallocated Ballot Box",
        &[
            format!("NCN: {:?}", ncn),
            format!("Epoch: {:?}", epoch),
            format!("Number of reallocations: {:?}", num_reallocs),
        ],
    )
    .await?;

    Ok(())
}

pub async fn operator_cast_vote(
    handler: &CliHandler,
    operator: &Pubkey,
    epoch: u64,
    meta_merkle_root: [u8; 32],
) -> Result<()> {
    let keypair = handler.keypair();

    let ncn = *handler.ncn()?;

    let operator = *operator;

    let (config, _, _) =
        TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn);

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (ballot_box, _, _) =
        BallotBox::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (epoch_snapshot, _, _) =
        EpochSnapshot::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (operator_snapshot, _, _) = OperatorSnapshot::find_program_address(
        &handler.tip_router_program_id,
        &operator,
        &ncn,
        epoch,
    );

    let mut cast_vote_ix = CastVoteBuilder::new()
        .config(config)
        .epoch_state(epoch_state)
        .ballot_box(ballot_box)
        .ncn(ncn)
        .epoch_snapshot(epoch_snapshot)
        .operator_snapshot(operator_snapshot)
        .operator(operator)
        .operator_voter(keypair.pubkey())
        .meta_merkle_root(meta_merkle_root)
        .epoch(epoch)
        .instruction();
    cast_vote_ix.program_id = handler.tip_router_program_id;

    send_and_log_transaction(
        handler,
        &[cast_vote_ix],
        &[],
        "Cast Vote",
        &[
            format!("NCN: {:?}", ncn),
            format!("Operator: {:?}", operator),
            format!("Meta Merkle Root: {:?}", meta_merkle_root),
            format!("Epoch: {:?}", epoch),
        ],
    )
    .await?;

    Ok(())
}

pub async fn create_base_reward_router(handler: &CliHandler, epoch: u64) -> Result<()> {
    let ncn = *handler.ncn()?;

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (base_reward_router, _, _) =
        BaseRewardRouter::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (base_reward_receiver, _, _) =
        BaseRewardReceiver::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (account_payer, _, _) =
        AccountPayer::find_program_address(&handler.tip_router_program_id, &ncn);
    let (epoch_marker, _, _) =
        EpochMarker::find_program_address(&jito_tip_router_program::id(), &ncn, epoch);

    let base_reward_router_account = get_tip_router_account(handler, &base_reward_router).await?;

    // Skip if base reward router already exists
    if base_reward_router_account.is_none() {
        let mut initialize_base_reward_router_ix = InitializeBaseRewardRouterBuilder::new()
            .epoch_marker(epoch_marker)
            .ncn(ncn)
            .epoch_state(epoch_state)
            .base_reward_router(base_reward_router)
            .base_reward_receiver(base_reward_receiver)
            .account_payer(account_payer)
            .system_program(system_program::id())
            .epoch(epoch)
            .instruction();
        initialize_base_reward_router_ix.program_id = handler.tip_router_program_id;

        send_and_log_transaction(
            handler,
            &[initialize_base_reward_router_ix],
            &[],
            "Initialized Base Reward Router",
            &[format!("NCN: {:?}", ncn), format!("Epoch: {:?}", epoch)],
        )
        .await?;
    }

    // Number of reallocations needed based on BaseRewardRouter::SIZE
    let num_reallocs = (BaseRewardRouter::SIZE as f64 / MAX_REALLOC_BYTES as f64).ceil() as u64 - 1;

    let mut realloc_base_reward_router_ix = ReallocBaseRewardRouterBuilder::new()
        .config(TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn).0)
        .epoch_state(epoch_state)
        .base_reward_router(base_reward_router)
        .ncn(ncn)
        .epoch(epoch)
        .account_payer(account_payer)
        .system_program(system_program::id())
        .instruction();
    realloc_base_reward_router_ix.program_id = handler.tip_router_program_id;

    let mut realloc_ixs = Vec::with_capacity(num_reallocs as usize);
    realloc_ixs.push(ComputeBudgetInstruction::set_compute_unit_limit(1_400_000));
    for _ in 0..num_reallocs {
        realloc_ixs.push(realloc_base_reward_router_ix.clone());
    }

    send_and_log_transaction(
        handler,
        &realloc_ixs,
        &[],
        "Reallocated Base Reward Router",
        &[
            format!("NCN: {:?}", ncn),
            format!("Epoch: {:?}", epoch),
            format!("Number of reallocations: {:?}", num_reallocs),
        ],
    )
    .await?;

    Ok(())
}

pub async fn create_ncn_reward_router(
    handler: &CliHandler,
    ncn_fee_group: NcnFeeGroup,
    operator: &Pubkey,
    epoch: u64,
) -> Result<()> {
    let ncn = *handler.ncn()?;

    let operator = *operator;

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (operator_snapshot, _, _) = OperatorSnapshot::find_program_address(
        &handler.tip_router_program_id,
        &operator,
        &ncn,
        epoch,
    );

    let (ncn_reward_router, _, _) = NcnRewardRouter::find_program_address(
        &handler.tip_router_program_id,
        ncn_fee_group,
        &operator,
        &ncn,
        epoch,
    );

    let (ncn_reward_receiver, _, _) = NcnRewardReceiver::find_program_address(
        &handler.tip_router_program_id,
        ncn_fee_group,
        &operator,
        &ncn,
        epoch,
    );

    let (account_payer, _, _) =
        AccountPayer::find_program_address(&handler.tip_router_program_id, &ncn);
    let (epoch_marker, _, _) =
        EpochMarker::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let mut initialize_ncn_reward_router_ix = InitializeNcnRewardRouterBuilder::new()
        .epoch_marker(epoch_marker)
        .epoch_state(epoch_state)
        .ncn(ncn)
        .operator(operator)
        .operator_snapshot(operator_snapshot)
        .ncn_reward_router(ncn_reward_router)
        .ncn_reward_receiver(ncn_reward_receiver)
        .account_payer(account_payer)
        .system_program(system_program::id())
        .ncn_fee_group(ncn_fee_group.group)
        .epoch(epoch)
        .instruction();
    initialize_ncn_reward_router_ix.program_id = handler.tip_router_program_id;

    send_and_log_transaction(
        handler,
        &[initialize_ncn_reward_router_ix],
        &[],
        "Initialized NCN Reward Router",
        &[
            format!("NCN: {:?}", ncn),
            format!("Operator: {:?}", operator),
            format!("NCN Fee Group: {:?}", ncn_fee_group.group),
            format!("Epoch: {:?}", epoch),
        ],
    )
    .await?;

    Ok(())
}

pub async fn route_base_rewards(handler: &CliHandler, epoch: u64) -> Result<()> {
    let ncn = *handler.ncn()?;

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let config = TipRouterConfig::find_program_address(&jito_tip_router_program::id(), &ncn).0;

    let (epoch_snapshot, _, _) =
        EpochSnapshot::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (ballot_box, _, _) =
        BallotBox::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (base_reward_router, _, _) =
        BaseRewardRouter::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (base_reward_receiver, _, _) =
        BaseRewardReceiver::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    // Using max iterations defined in BaseRewardRouter
    let max_iterations: u16 = BaseRewardRouter::MAX_ROUTE_BASE_ITERATIONS;

    let mut still_routing = true;
    while still_routing {
        let mut route_base_rewards_ix = RouteBaseRewardsBuilder::new()
            .epoch_state(epoch_state)
            .config(config)
            .ncn(ncn)
            .epoch_snapshot(epoch_snapshot)
            .ballot_box(ballot_box)
            .base_reward_router(base_reward_router)
            .base_reward_receiver(base_reward_receiver)
            .max_iterations(max_iterations)
            .epoch(epoch)
            .instruction();
        route_base_rewards_ix.program_id = handler.tip_router_program_id;

        let instructions = vec![
            ComputeBudgetInstruction::set_compute_unit_limit(1_400_000),
            route_base_rewards_ix,
        ];

        send_and_log_transaction(
            handler,
            &instructions,
            &[],
            "Routed Base Rewards",
            &[
                format!("NCN: {:?}", ncn),
                format!("Epoch: {:?}", epoch),
                format!("Max iterations: {:?}", max_iterations),
            ],
        )
        .await?;

        // Check if we need to continue routing
        let base_reward_router_account = get_base_reward_router(handler, epoch).await?;
        still_routing = base_reward_router_account.still_routing();
    }

    Ok(())
}

pub async fn route_ncn_rewards(
    handler: &CliHandler,
    operator: &Pubkey,
    ncn_fee_group: NcnFeeGroup,
    epoch: u64,
) -> Result<()> {
    let ncn = *handler.ncn()?;

    let operator = *operator;

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (operator_snapshot, _, _) = OperatorSnapshot::find_program_address(
        &handler.tip_router_program_id,
        &operator,
        &ncn,
        epoch,
    );

    let (ncn_reward_router, _, _) = NcnRewardRouter::find_program_address(
        &handler.tip_router_program_id,
        ncn_fee_group,
        &operator,
        &ncn,
        epoch,
    );

    let (ncn_reward_receiver, _, _) = NcnRewardReceiver::find_program_address(
        &handler.tip_router_program_id,
        ncn_fee_group,
        &operator,
        &ncn,
        epoch,
    );

    // Using max iterations defined in NcnRewardRouter
    let max_iterations: u16 = NcnRewardRouter::MAX_ROUTE_NCN_ITERATIONS;

    let mut still_routing = true;
    while still_routing {
        let mut route_ncn_rewards_ix = RouteNcnRewardsBuilder::new()
            .epoch_state(epoch_state)
            .ncn(ncn)
            .operator(operator)
            .operator_snapshot(operator_snapshot)
            .ncn_reward_router(ncn_reward_router)
            .ncn_reward_receiver(ncn_reward_receiver)
            .ncn_fee_group(ncn_fee_group.group)
            .max_iterations(max_iterations)
            .epoch(epoch)
            .instruction();
        route_ncn_rewards_ix.program_id = handler.tip_router_program_id;

        let instructions = vec![
            ComputeBudgetInstruction::set_compute_unit_limit(1_400_000),
            route_ncn_rewards_ix,
        ];

        send_and_log_transaction(
            handler,
            &instructions,
            &[],
            "Routed NCN Rewards",
            &[
                format!("NCN: {:?}", ncn),
                format!("Operator: {:?}", operator),
                format!("NCN Fee Group: {:?}", ncn_fee_group.group),
                format!("Epoch: {:?}", epoch),
                format!("Max iterations: {:?}", max_iterations),
            ],
        )
        .await?;

        // Check if we need to continue routing
        let ncn_reward_router_account =
            get_ncn_reward_router(handler, ncn_fee_group, &operator, epoch).await?;
        still_routing = ncn_reward_router_account.still_routing();
    }

    Ok(())
}

pub async fn distribute_base_ncn_rewards(
    handler: &CliHandler,
    operator: &Pubkey,
    ncn_fee_group: NcnFeeGroup,
    epoch: u64,
) -> Result<()> {
    let ncn = *handler.ncn()?;

    let operator = *operator;

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (ncn_config, _, _) =
        TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn);

    let (base_reward_router, _, _) =
        BaseRewardRouter::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (base_reward_receiver, _, _) =
        BaseRewardReceiver::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (ncn_reward_router, _, _) = NcnRewardRouter::find_program_address(
        &handler.tip_router_program_id,
        ncn_fee_group,
        &operator,
        &ncn,
        epoch,
    );

    let (ncn_reward_receiver, _, _) = NcnRewardReceiver::find_program_address(
        &handler.tip_router_program_id,
        ncn_fee_group,
        &operator,
        &ncn,
        epoch,
    );

    let mut distribute_base_ncn_rewards_ix = DistributeBaseNcnRewardRouteBuilder::new()
        .epoch_state(epoch_state)
        .config(ncn_config)
        .ncn(ncn)
        .operator(operator)
        .base_reward_router(base_reward_router)
        .base_reward_receiver(base_reward_receiver)
        .ncn_reward_router(ncn_reward_router)
        .ncn_reward_receiver(ncn_reward_receiver)
        .system_program(system_program::id())
        .ncn_fee_group(ncn_fee_group.group)
        .epoch(epoch)
        .instruction();
    distribute_base_ncn_rewards_ix.program_id = handler.tip_router_program_id;

    send_and_log_transaction(
        handler,
        &[distribute_base_ncn_rewards_ix],
        &[],
        "Distributed Base NCN Rewards",
        &[
            format!("NCN: {:?}", ncn),
            format!("Operator: {:?}", operator),
            format!("NCN Fee Group: {:?}", ncn_fee_group.group),
            format!("Epoch: {:?}", epoch),
        ],
    )
    .await?;

    Ok(())
}

pub async fn distribute_base_rewards(
    handler: &CliHandler,
    base_fee_group: BaseFeeGroup,
    epoch: u64,
) -> Result<()> {
    let keypair = handler.keypair();
    let ncn = *handler.ncn()?;

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (ncn_config, _, _) =
        TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn);

    let (base_reward_router, _, _) =
        BaseRewardRouter::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (base_reward_receiver, _, _) =
        BaseRewardReceiver::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let tip_router_config = get_tip_router_config(handler).await?;
    let base_fee_wallet = tip_router_config
        .fee_config
        .base_fee_wallet(base_fee_group)?;

    let stake_pool_accounts = get_stake_pool_accounts(handler).await?;

    let base_fee_wallet_ata =
        get_associated_token_address(base_fee_wallet, &stake_pool_accounts.stake_pool.pool_mint);

    let create_base_fee_wallet_ata_ix =
        spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
            &keypair.pubkey(),
            base_fee_wallet,
            &stake_pool_accounts.stake_pool.pool_mint,
            &handler.token_program_id,
        );

    let mut distribute_base_ncn_rewards_ix = DistributeBaseRewardsBuilder::new()
        .epoch_state(epoch_state)
        .config(ncn_config)
        .ncn(ncn)
        .base_reward_router(base_reward_router)
        .base_reward_receiver(base_reward_receiver)
        .system_program(system_program::id())
        .epoch(epoch)
        .base_fee_wallet(*base_fee_wallet)
        .base_fee_wallet_ata(base_fee_wallet_ata)
        .base_fee_group(base_fee_group.group)
        .pool_mint(stake_pool_accounts.stake_pool.pool_mint)
        .manager_fee_account(stake_pool_accounts.stake_pool.manager_fee_account)
        .referrer_pool_tokens_account(stake_pool_accounts.referrer_pool_tokens_account)
        .reserve_stake(stake_pool_accounts.stake_pool.reserve_stake)
        .stake_pool(stake_pool_accounts.stake_pool_address)
        .stake_pool_withdraw_authority(stake_pool_accounts.stake_pool_withdraw_authority)
        .stake_pool_program(stake_pool_accounts.stake_pool_program_id)
        .instruction();
    distribute_base_ncn_rewards_ix.program_id = handler.tip_router_program_id;

    let result = send_and_log_transaction(
        handler,
        &[
            create_base_fee_wallet_ata_ix,
            distribute_base_ncn_rewards_ix,
        ],
        &[],
        "Distributed Base Rewards",
        &[
            format!("NCN: {:?}", ncn),
            format!("Base Fee Group: {:?}", base_fee_group.group),
            format!("Epoch: {:?}", epoch),
        ],
    )
    .await;

    if let Err(err) = result {
        let error_message = format!("{:?}", err);
        recover_from_low_balance_deposit_base(handler, epoch, &error_message).await?;

        return Err(err);
    }

    Ok(())
}

pub async fn distribute_ncn_vault_rewards(
    handler: &CliHandler,
    vault: &Pubkey,
    operator: &Pubkey,
    ncn_fee_group: NcnFeeGroup,
    epoch: u64,
) -> Result<()> {
    let keypair = handler.keypair();
    let ncn = *handler.ncn()?;

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (ncn_config, _, _) =
        TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn);

    let (ncn_reward_router, _, _) = NcnRewardRouter::find_program_address(
        &handler.tip_router_program_id,
        ncn_fee_group,
        operator,
        &ncn,
        epoch,
    );

    let (ncn_reward_receiver, _, _) = NcnRewardReceiver::find_program_address(
        &handler.tip_router_program_id,
        ncn_fee_group,
        operator,
        &ncn,
        epoch,
    );

    let (operator_snapshot, _, _) = OperatorSnapshot::find_program_address(
        &handler.tip_router_program_id,
        operator,
        &ncn,
        epoch,
    );

    let stake_pool_accounts = get_stake_pool_accounts(handler).await?;

    let vault = *vault;
    let vault_ata = get_associated_token_address(&vault, &stake_pool_accounts.stake_pool.pool_mint);

    let create_vault_ata_ix =
        spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
            &keypair.pubkey(),
            &vault,
            &stake_pool_accounts.stake_pool.pool_mint,
            &handler.token_program_id,
        );

    let mut distribute_ncn_vault_rewards_ix = DistributeNcnVaultRewardsBuilder::new()
        .epoch_state(epoch_state)
        .config(ncn_config)
        .ncn(ncn)
        .operator(*operator)
        .vault(vault)
        .vault_ata(vault_ata)
        .operator_snapshot(operator_snapshot)
        .ncn_reward_router(ncn_reward_router)
        .ncn_reward_receiver(ncn_reward_receiver)
        .pool_mint(stake_pool_accounts.stake_pool.pool_mint)
        .manager_fee_account(stake_pool_accounts.stake_pool.manager_fee_account)
        .referrer_pool_tokens_account(stake_pool_accounts.referrer_pool_tokens_account)
        .reserve_stake(stake_pool_accounts.stake_pool.reserve_stake)
        .stake_pool(stake_pool_accounts.stake_pool_address)
        .stake_pool_withdraw_authority(stake_pool_accounts.stake_pool_withdraw_authority)
        .stake_pool_program(stake_pool_accounts.stake_pool_program_id)
        .token_program(handler.token_program_id)
        .system_program(system_program::id())
        .ncn_fee_group(ncn_fee_group.group)
        .epoch(epoch)
        .instruction();
    distribute_ncn_vault_rewards_ix.program_id = handler.tip_router_program_id;

    let vault_account = get_vault(handler, &vault).await?;
    let st_mint = vault_account.supported_mint;
    let vrt_mint = vault_account.vrt_mint;
    let vault_fee_wallet = vault_account.fee_wallet;

    let vault_fee_token_account = get_associated_token_address(&vault_fee_wallet, &vrt_mint);
    let vault_token_account = get_associated_token_address(&vault, &st_mint);

    let (vault_config, _, _) = VaultConfig::find_program_address(&handler.vault_program_id);

    let update_vault_balance_ix = UpdateVaultBalanceBuilder::new()
        .config(vault_config)
        .vault(vault)
        .token_program(spl_token_interface::id())
        .vault_fee_token_account(vault_fee_token_account)
        .vault_token_account(vault_token_account)
        .vrt_mint(vrt_mint)
        .instruction();

    let result = send_and_log_transaction(
        handler,
        &[
            ComputeBudgetInstruction::set_compute_unit_limit(1_400_000),
            create_vault_ata_ix,
            distribute_ncn_vault_rewards_ix,
            update_vault_balance_ix,
        ],
        &[],
        "Distributed NCN Vault Rewards",
        &[
            format!("NCN: {:?}", ncn),
            format!("Vault: {:?}", vault),
            format!("Operator: {:?}", operator),
            format!("NCN Fee Group: {:?}", ncn_fee_group.group),
            format!("Epoch: {:?}", epoch),
        ],
    )
    .await;

    if let Err(err) = result {
        let error_message = format!("{:?}", err);
        recover_from_low_balance_deposit_ncn(
            handler,
            operator,
            ncn_fee_group,
            epoch,
            &error_message,
        )
        .await?;

        return Err(err);
    }

    Ok(())
}

pub async fn distribute_ncn_operator_rewards(
    handler: &CliHandler,
    operator: &Pubkey,
    ncn_fee_group: NcnFeeGroup,
    epoch: u64,
) -> Result<()> {
    let keypair = handler.keypair();
    let ncn = *handler.ncn()?;

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (ncn_config, _, _) =
        TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn);

    let (ncn_reward_router, _, _) = NcnRewardRouter::find_program_address(
        &handler.tip_router_program_id,
        ncn_fee_group,
        operator,
        &ncn,
        epoch,
    );

    let (ncn_reward_receiver, _, _) = NcnRewardReceiver::find_program_address(
        &handler.tip_router_program_id,
        ncn_fee_group,
        operator,
        &ncn,
        epoch,
    );

    let (operator_snapshot, _, _) = OperatorSnapshot::find_program_address(
        &handler.tip_router_program_id,
        operator,
        &ncn,
        epoch,
    );

    let stake_pool_accounts = get_stake_pool_accounts(handler).await?;

    let operator_ata =
        get_associated_token_address(operator, &stake_pool_accounts.stake_pool.pool_mint);

    let create_operator_ata_ix =
        spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
            &keypair.pubkey(),
            operator,
            &stake_pool_accounts.stake_pool.pool_mint,
            &handler.token_program_id,
        );

    let mut distribute_ncn_operator_rewards_ix = DistributeNcnOperatorRewardsBuilder::new()
        .epoch_state(epoch_state)
        .config(ncn_config)
        .ncn(ncn)
        .operator(*operator)
        .operator_ata(operator_ata)
        .operator_snapshot(operator_snapshot)
        .ncn_reward_router(ncn_reward_router)
        .ncn_reward_receiver(ncn_reward_receiver)
        .pool_mint(stake_pool_accounts.stake_pool.pool_mint)
        .manager_fee_account(stake_pool_accounts.stake_pool.manager_fee_account)
        .referrer_pool_tokens_account(stake_pool_accounts.referrer_pool_tokens_account)
        .reserve_stake(stake_pool_accounts.stake_pool.reserve_stake)
        .stake_pool(stake_pool_accounts.stake_pool_address)
        .stake_pool_withdraw_authority(stake_pool_accounts.stake_pool_withdraw_authority)
        .stake_pool_program(stake_pool_accounts.stake_pool_program_id)
        .token_program(handler.token_program_id)
        .system_program(system_program::id())
        .ncn_fee_group(ncn_fee_group.group)
        .epoch(epoch)
        .instruction();
    distribute_ncn_operator_rewards_ix.program_id = handler.tip_router_program_id;

    let result = send_and_log_transaction(
        handler,
        &[create_operator_ata_ix, distribute_ncn_operator_rewards_ix],
        &[],
        "Distributed NCN Operator Rewards",
        &[
            format!("NCN: {:?}", ncn),
            format!("Operator: {:?}", operator),
            format!("NCN Fee Group: {:?}", ncn_fee_group.group),
            format!("Epoch: {:?}", epoch),
        ],
    )
    .await;

    if let Err(err) = result {
        let error_message = format!("{:?}", err);
        recover_from_low_balance_deposit_ncn(
            handler,
            operator,
            ncn_fee_group,
            epoch,
            &error_message,
        )
        .await?;

        return Err(err);
    }

    Ok(())
}

pub async fn recover_from_low_balance_deposit_base(
    handler: &CliHandler,
    epoch: u64,
    error_message: &String,
) -> Result<()> {
    let ncn = handler.ncn()?;

    let (ncn_reward_receiver, _, _) =
        BaseRewardReceiver::find_program_address(&handler.tip_router_program_id, ncn, epoch);

    recover_from_low_balance_deposit(handler, &ncn_reward_receiver, error_message).await
}

pub async fn recover_from_low_balance_deposit_ncn(
    handler: &CliHandler,
    operator: &Pubkey,
    ncn_fee_group: NcnFeeGroup,
    epoch: u64,
    error_message: &String,
) -> Result<()> {
    let ncn = handler.ncn()?;

    let (ncn_reward_receiver, _, _) = NcnRewardReceiver::find_program_address(
        &handler.tip_router_program_id,
        ncn_fee_group,
        operator,
        ncn,
        epoch,
    );

    recover_from_low_balance_deposit(handler, &ncn_reward_receiver, error_message).await
}

pub async fn recover_from_low_balance_deposit(
    handler: &CliHandler,
    to: &Pubkey,
    error_message: &String,
) -> Result<()> {
    const RECOVERY_LAMPORTS: u64 = 1000;
    const RECOVERABLE_ERROR: &str =
        "Not enough lamports provided for deposit to result in one pool token";

    if !error_message.contains(RECOVERABLE_ERROR) {
        info!("Error not recoverable: {}", error_message);
        return Ok(());
    }

    let keypair = handler.keypair();
    let transfer_ix = system_instruction::transfer(&keypair.pubkey(), to, RECOVERY_LAMPORTS);

    send_and_log_transaction(
        handler,
        &[transfer_ix],
        &[],
        "Recovered From Low Balance Deposit",
        &[
            format!("To: {:?}", to),
            format!("From: {:?}", keypair.pubkey()),
            format!("Amount: {:?}", RECOVERY_LAMPORTS),
        ],
    )
    .await?;

    Ok(())
}

pub async fn close_epoch_account(
    handler: &CliHandler,
    ncn: Pubkey,
    epoch: u64,
    account_to_close: Pubkey,
    receiver_to_close: Option<Pubkey>,
) -> Result<()> {
    let (epoch_marker, _, _) =
        EpochMarker::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (account_payer, _, _) =
        AccountPayer::find_program_address(&handler.tip_router_program_id, &ncn);

    let (config, _, _) =
        TipRouterConfig::find_program_address(&handler.tip_router_program_id, &ncn);

    let account_already_closed = get_account(handler, &account_to_close)
        .await?
        .is_none_or(|account| account.data.is_empty() || account.lamports == 0);
    if account_already_closed {
        info!("Account already closed account={}", account_to_close);
        return Ok(());
    }

    let config_account = get_tip_router_config(handler).await?;
    let dao_wallet = *config_account
        .fee_config
        .base_fee_wallet(BaseFeeGroup::dao())?;

    let mut ix = CloseEpochAccountBuilder::new();

    ix.account_payer(account_payer)
        .epoch_marker(epoch_marker)
        .config(config)
        .account_to_close(account_to_close)
        .epoch_state(epoch_state)
        .ncn(ncn)
        .dao_wallet(dao_wallet)
        .system_program(system_program::id())
        .epoch(epoch);

    if let Some(receiver_to_close) = receiver_to_close {
        ix.receiver_to_close(Some(receiver_to_close));
    }
    let mut close_epoch_account_ix = ix.instruction();
    close_epoch_account_ix.program_id = handler.tip_router_program_id;

    send_and_log_transaction(
        handler,
        &[close_epoch_account_ix],
        &[],
        "Close Epoch Account",
        &[
            format!("NCN: {:?}", ncn),
            format!("Account to Close: {:?}", account_to_close),
            format!("Receiver to Close: {:?}", receiver_to_close),
            format!("Epoch: {:?}", epoch),
        ],
    )
    .await?;

    Ok(())
}

// --------------------- MIDDLEWARE ------------------------------
pub const CREATE_TIMEOUT_MS: u64 = 2000;
pub const CREATE_GET_RETRIES: u64 = 3;
pub async fn check_created(handler: &CliHandler, address: &Pubkey) -> Result<()> {
    let mut retries = 0;
    let mut account = get_tip_router_account(handler, address).await?;
    while account.is_none() && retries < CREATE_GET_RETRIES {
        sleep(Duration::from_millis(CREATE_TIMEOUT_MS * (retries + 1))).await;
        account = get_tip_router_account(handler, address).await?;
        retries += 1;
    }

    if account.is_none() {
        return Err(anyhow!(
            "Failed to get account after creation {:?}",
            address
        ));
    }

    Ok(())
}

pub async fn update_all_vaults_in_network(handler: &CliHandler) -> Result<()> {
    let vaults = get_all_vaults(handler).await?;
    for vault in vaults {
        full_vault_update(handler, &vault).await?;
    }

    Ok(())
}

pub async fn full_vault_update(handler: &CliHandler, vault: &Pubkey) -> Result<()> {
    let payer = handler.keypair();

    // Get Epoch Info
    let current_slot = get_current_slot(handler).await?;
    let (ncn_epoch, epoch_length) = {
        let vault_config = get_vault_config(handler).await?;
        let ncn_epoch = vault_config.get_epoch_from_slot(current_slot)?;
        let epoch_length = vault_config.epoch_length();
        (ncn_epoch, epoch_length)
    };

    // Check Vault
    let vault_account = get_vault(handler, vault).await?;
    let current_slot = get_current_slot(handler).await?;

    if !vault_account.is_update_needed(current_slot, epoch_length)? {
        return Ok(());
    }

    // Initialize Vault Update State Tracker
    let (vault_config, _, _) = VaultConfig::find_program_address(&handler.vault_program_id);

    let (vault_update_state_tracker, _, _) =
        VaultUpdateStateTracker::find_program_address(&handler.vault_program_id, vault, ncn_epoch);

    let vault_update_state_tracker_account =
        get_account(handler, &vault_update_state_tracker).await?;

    if vault_update_state_tracker_account.is_none() {
        let initialize_vault_update_state_tracker_ix =
            InitializeVaultUpdateStateTrackerBuilder::new()
                .vault(*vault)
                .vault_update_state_tracker(vault_update_state_tracker)
                .system_program(system_program::id())
                .withdrawal_allocation_method(WithdrawalAllocationMethod::Greedy)
                .payer(payer.pubkey())
                .config(vault_config)
                .instruction();

        let result = send_and_log_transaction(
            handler,
            &[initialize_vault_update_state_tracker_ix],
            &[payer],
            "Initialize Vault Update State Tracker",
            &[
                format!("VAULT: {:?}", vault),
                format!("Vault Epoch: {:?}", ncn_epoch),
            ],
        )
        .await;

        if let Err(err) = result {
            log::error!(
                "Failed to initialize vault update state tracker vault={} vault_epoch={}: {:#}",
                vault,
                ncn_epoch,
                err
            );
        }
    }

    // Crank Vault Update State Tracker
    let all_operators = get_all_sorted_operators_for_vault(handler, vault).await?;

    if !all_operators.is_empty() {
        let starting_index = {
            let vault_update_state_tracker_account =
                get_vault_update_state_tracker(handler, vault, ncn_epoch).await?;
            let last_updated_index = vault_update_state_tracker_account.last_updated_index();

            if last_updated_index == u64::MAX {
                ncn_epoch % all_operators.len() as u64
            } else {
                (last_updated_index + 1) % all_operators.len() as u64
            }
        };

        for index in 0..all_operators.len() {
            let current_index = (starting_index as usize + index) % all_operators.len();
            let operator = all_operators
                .get(current_index)
                .expect("current operator index should be in range");

            let (vault_operator_delegation, _, _) = VaultOperatorDelegation::find_program_address(
                &handler.vault_program_id,
                vault,
                operator,
            );

            let crank_vault_update_state_tracker_ix = CrankVaultUpdateStateTrackerBuilder::new()
                .vault(*vault)
                .operator(*operator)
                .config(vault_config)
                .vault_operator_delegation(vault_operator_delegation)
                .vault_update_state_tracker(vault_update_state_tracker)
                .instruction();

            let result = send_and_log_transaction(
                handler,
                &[crank_vault_update_state_tracker_ix],
                &[payer],
                "Crank Vault Update State Tracker",
                &[
                    format!("VAULT: {:?}", vault),
                    format!("Operator: {:?}", operator),
                    format!("Vault Epoch: {:?}", ncn_epoch),
                ],
            )
            .await;

            if let Err(err) = result {
                log::error!(
                    "Failed to crank vault update state tracker vault={} operator={} vault_epoch={}: {:#}",
                    vault,
                    operator,
                    ncn_epoch,
                    err
                );
            }
        }
    }

    // Close Update State Tracker
    let vault_update_state_tracker_account =
        get_account(handler, &vault_update_state_tracker).await?;

    if vault_update_state_tracker_account.is_some() {
        let close_vault_update_state_tracker_ix = CloseVaultUpdateStateTrackerBuilder::new()
            .vault(*vault)
            .vault_update_state_tracker(vault_update_state_tracker)
            .payer(payer.pubkey())
            .config(vault_config)
            .ncn_epoch(ncn_epoch)
            .instruction();

        let result = send_and_log_transaction(
            handler,
            &[close_vault_update_state_tracker_ix],
            &[payer],
            "Close Vault Update State Tracker",
            &[
                format!("VAULT: {:?}", vault),
                format!("Vault Epoch: {:?}", ncn_epoch),
            ],
        )
        .await;

        if let Err(err) = result {
            log::error!(
                "Failed to close vault update state tracker vault={} vault_epoch={}: {:#}",
                vault,
                ncn_epoch,
                err
            );
        }
    }

    Ok(())
}

pub async fn get_or_create_weight_table(handler: &CliHandler, epoch: u64) -> Result<WeightTable> {
    let ncn = *handler.ncn()?;

    let (weight_table, _, _) =
        WeightTable::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    if get_account(handler, &weight_table)
        .await?
        .is_none_or(|table| table.data.len() < WeightTable::SIZE)
    {
        create_weight_table(handler, epoch).await?;
        check_created(handler, &weight_table).await?;
    }
    get_weight_table(handler, epoch).await
}

pub async fn get_or_create_epoch_snapshot(
    handler: &CliHandler,
    epoch: u64,
) -> Result<EpochSnapshot> {
    let ncn = *handler.ncn()?;
    let (epoch_snapshot, _, _) =
        EpochSnapshot::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    if get_account(handler, &epoch_snapshot)
        .await?
        .is_none_or(|snapshot| snapshot.data.len() < EpochSnapshot::SIZE)
    {
        create_epoch_snapshot(handler, epoch).await?;
        check_created(handler, &epoch_snapshot).await?;
    }

    get_epoch_snapshot(handler, epoch).await
}

pub async fn get_or_create_operator_snapshot(
    handler: &CliHandler,
    operator: &Pubkey,
    epoch: u64,
) -> Result<OperatorSnapshot> {
    let ncn = *handler.ncn()?;
    let (operator_snapshot, _, _) = OperatorSnapshot::find_program_address(
        &handler.tip_router_program_id,
        operator,
        &ncn,
        epoch,
    );

    if get_account(handler, &operator_snapshot)
        .await?
        .is_none_or(|snapshot| snapshot.data.len() < OperatorSnapshot::SIZE)
    {
        create_operator_snapshot(handler, operator, epoch).await?;
        check_created(handler, &operator_snapshot).await?;
    }
    get_operator_snapshot(handler, operator, epoch).await
}

#[allow(clippy::large_stack_frames)]
pub async fn get_or_create_ballot_box(handler: &CliHandler, epoch: u64) -> Result<BallotBox> {
    let ncn = *handler.ncn()?;
    let (ballot_box, _, _) =
        BallotBox::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    if get_account(handler, &ballot_box)
        .await?
        .is_none_or(|ballot_box| ballot_box.data.len() < BallotBox::SIZE)
    {
        create_ballot_box(handler, epoch).await?;
        check_created(handler, &ballot_box).await?;
    }
    get_ballot_box(handler, epoch).await
}

pub async fn get_or_create_base_reward_router(
    handler: &CliHandler,
    epoch: u64,
) -> Result<BaseRewardRouter> {
    let ncn = *handler.ncn()?;
    let (base_reward_router, _, _) =
        BaseRewardRouter::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    if get_account(handler, &base_reward_router)
        .await?
        .is_none_or(|router| router.data.len() < BaseRewardRouter::SIZE)
    {
        create_base_reward_router(handler, epoch).await?;
        check_created(handler, &base_reward_router).await?;
    }
    get_base_reward_router(handler, epoch).await
}

pub async fn get_or_create_ncn_reward_router(
    handler: &CliHandler,
    ncn_fee_group: NcnFeeGroup,
    operator: &Pubkey,
    epoch: u64,
) -> Result<NcnRewardRouter> {
    let ncn = *handler.ncn()?;
    let (operator_snapshot, _, _) = OperatorSnapshot::find_program_address(
        &handler.tip_router_program_id,
        operator,
        &ncn,
        epoch,
    );

    let (ncn_reward_router, _, _) = NcnRewardRouter::find_program_address(
        &handler.tip_router_program_id,
        ncn_fee_group,
        operator,
        &ncn,
        epoch,
    );

    // If operator snapshot does not exist, we cannot create the ncn reward router
    if get_tip_router_account(handler, &operator_snapshot)
        .await?
        .is_none()
    {
        return Err(anyhow!("Invalid Route"));
    }

    if get_account(handler, &ncn_reward_router)
        .await?
        .is_none_or(|router| router.data.len() < NcnRewardRouter::SIZE)
    {
        create_ncn_reward_router(handler, ncn_fee_group, operator, epoch).await?;
        check_created(handler, &ncn_reward_router).await?;
    }
    get_ncn_reward_router(handler, ncn_fee_group, operator, epoch).await
}

// --------------------- CRANKERS ------------------------------

/// Registers unregistered vaults in the NCN system with the vault registry.
///
/// - Fetches all vaults by NCN address and currently registered vaults
/// - Identifies unregistered vaults by comparing two lists
/// - For each unregistered vault:
///     - Retrives vault account data
///     - Validates the vault's supported mint is registered
///     - Attempts registration if valid
pub async fn crank_register_vaults(handler: &CliHandler) -> Result<()> {
    let rpc_client = handler.rpc_client();
    let all_ncn_vaults = get_all_vaults_in_ncn(handler).await?;
    let vault_registry = get_vault_registry(handler).await?;
    let all_registered_vaults: Vec<Pubkey> = vault_registry
        .get_valid_vault_entries()
        .iter()
        .map(|entry| *entry.vault())
        .collect();

    let vaults_to_register: Vec<Pubkey> = all_ncn_vaults
        .iter()
        .filter(|vault| !all_registered_vaults.contains(vault))
        .copied()
        .collect();

    for vault in vaults_to_register.iter() {
        let vault_raw_acc = rpc_client.get_account(vault).await?;
        let vault_acc = Vault::try_from_slice_unchecked(&vault_raw_acc.data)?;

        if vault_registry.has_st_mint(&vault_acc.supported_mint) {
            if let Err(err) = register_vault(handler, vault).await {
                log::error!("Failed to register vault vault={}: {:#}", vault, err);
            }
        } else {
            log::warn!(
                "Skipping vault registration, st_mint not registered vault={}",
                vault,
            );
        }
    }

    Ok(())
}

pub async fn crank_set_weight(handler: &CliHandler, epoch: u64) -> Result<()> {
    let weight_table = get_or_create_weight_table(handler, epoch).await?;

    let st_mints = weight_table
        .table()
        .iter()
        .filter(|entry| !entry.is_empty() && !entry.is_set())
        .map(|entry| *entry.st_mint())
        .collect::<Vec<Pubkey>>();

    for st_mint in st_mints {
        let result = set_weight_with_st_mint(handler, &st_mint, epoch).await;

        if let Err(err) = result {
            log::error!(
                "Failed to set weight st_mint={} epoch={}: {:#}",
                st_mint,
                epoch,
                err
            );
        }
    }

    Ok(())
}

pub async fn crank_snapshot(handler: &CliHandler, epoch: u64) -> Result<()> {
    let vault_registry = get_vault_registry(handler).await?;

    let operators = get_all_operators_in_ncn(handler).await?;
    let all_vaults: Vec<Pubkey> = vault_registry
        .get_valid_vault_entries()
        .iter()
        .map(|entry| *entry.vault())
        .collect();

    let epoch_snapshot = get_or_create_epoch_snapshot(handler, epoch).await?;
    if epoch_snapshot.finalized() {
        log::info!(
            "Epoch snapshot already finalized, skipping snapshot epoch={}",
            epoch
        );
        return Ok(());
    }

    for operator in operators.iter() {
        // Create Vault Operator Delegation
        let result = get_or_create_operator_snapshot(handler, operator, epoch).await;

        if let Err(err) = result {
            log::error!(
                "Failed to get or create operator snapshot operator={} epoch={}: {:#}",
                operator,
                epoch,
                err
            );
            continue;
        };

        let operator_snapshot = result?;

        let vaults_to_run: Vec<Pubkey> = all_vaults
            .iter()
            .filter(|vault| !operator_snapshot.contains_vault(vault))
            .cloned()
            .collect();

        for vault in vaults_to_run.iter() {
            let result = full_vault_update(handler, vault).await;

            if let Err(err) = result {
                log::error!("Failed to update vault vault={}: {:#}", vault, err);
            }

            let result = snapshot_vault_operator_delegation(handler, vault, operator, epoch).await;

            if let Err(err) = result {
                log::error!(
                    "Failed to snapshot vault operator delegation vault={} operator={} epoch={}: {:#}",
                    vault,
                    operator,
                    epoch,
                    err
                );
            }
        }
    }

    Ok(())
}

#[allow(clippy::large_stack_frames)]
pub async fn crank_vote(handler: &CliHandler, epoch: u64, test_vote: bool) -> Result<()> {
    // VOTE

    let ballot_box = get_or_create_ballot_box(handler, epoch).await?;
    if ballot_box.is_consensus_reached() {
        log::info!("Consensus already reached, skipping voting epoch={}", epoch);
        return Ok(());
    }

    if test_vote {
        crank_test_vote(handler, epoch).await?;
    }

    Ok(())
}

#[allow(clippy::large_stack_frames)]
pub async fn crank_post_vote_cooldown(_: &CliHandler, _: u64) -> Result<()> {
    Ok(())
}

#[allow(clippy::large_stack_frames)]
pub async fn crank_test_vote(handler: &CliHandler, epoch: u64) -> Result<()> {
    let voter = handler.keypair().pubkey();
    let meta_merkle_root = [8; 32];
    let operators = get_all_operators_in_ncn(handler).await?;

    for operator in operators.iter() {
        let operator_account = get_operator(handler, operator).await?;

        if operator_account.voter.ne(&voter) {
            continue;
        }

        let result = operator_cast_vote(handler, operator, epoch, meta_merkle_root).await;

        if let Err(err) = result {
            log::error!(
                "Failed to cast vote operator={} epoch={}: {:#}",
                operator,
                epoch,
                err
            );
        }
    }

    let ballot_box = get_or_create_ballot_box(handler, epoch).await?;

    // Send 'Test' Rewards
    if ballot_box.is_consensus_reached() {
        let (base_reward_receiver_address, _, _) = BaseRewardReceiver::find_program_address(
            &handler.tip_router_program_id,
            handler.ncn()?,
            epoch,
        );

        let base_reward_receiver = get_account(handler, &base_reward_receiver_address).await?;

        if base_reward_receiver.is_none() {
            let keypair = handler.keypair();

            let lamports =
                sol_str_to_lamports("0.1").expect("hard-coded SOL amount should be valid");
            let transfer_ix = transfer(&keypair.pubkey(), &base_reward_receiver_address, lamports);

            send_and_log_transaction(
                handler,
                &[transfer_ix],
                &[],
                "Sent Test Rewards",
                &[format!("Epoch: {:?}", epoch)],
            )
            .await?;
        }
    }

    Ok(())
}

//TODO Multi-thread sending the TXs
pub async fn crank_distribute(handler: &CliHandler, epoch: u64) -> Result<()> {
    let operators = get_all_operators_in_ncn(handler).await?;

    let epoch_snapshot = get_or_create_epoch_snapshot(handler, epoch).await?;
    let fees = epoch_snapshot.fees();

    let base_reward_router = get_or_create_base_reward_router(handler, epoch).await?;

    let base_reward_receiver_rewards = get_base_reward_receiver_rewards(handler, epoch).await?;
    if base_reward_receiver_rewards > 0 {
        route_base_rewards(handler, epoch).await?;
    }

    for group in BaseFeeGroup::all_groups() {
        if fees.base_fee_bps(group)? == 0 {
            continue;
        }

        if base_reward_router.base_fee_group_reward(group)? != 0 {
            let result = distribute_base_rewards(handler, group, epoch).await;

            if let Err(err) = result {
                log::error!(
                    "Failed to distribute base rewards group={:?} epoch={}: {:#}",
                    group,
                    epoch,
                    err
                );
            }
        }
    }

    for operator in operators.iter() {
        for group in NcnFeeGroup::all_groups() {
            if fees.ncn_fee_bps(group)? == 0 {
                continue;
            }

            let result = get_or_create_ncn_reward_router(handler, group, operator, epoch).await;
            if let Err(err) = result {
                log::info!(
                    "Skipping NCN reward router operator={} group={:?} epoch={}: {:#}",
                    operator,
                    group,
                    epoch,
                    err
                );
                continue;
            }

            let result = base_reward_router.ncn_fee_group_reward_route(operator);

            if result.is_err() {
                log::info!(
                    "Skipping reward route, none exists operator={} group={:?} epoch={}",
                    operator,
                    group,
                    epoch,
                );
                continue;
            }

            if base_reward_router
                .ncn_fee_group_reward_route(operator)?
                .rewards(group)?
                != 0
            {
                let result = distribute_base_ncn_rewards(handler, operator, group, epoch).await;

                if let Err(err) = result {
                    log::error!(
                        "Failed to distribute base NCN rewards operator={} group={:?} epoch={}: {:#}",
                        operator,
                        group,
                        epoch,
                        err
                    );
                    continue;
                }
            }

            let ncn_reward_receiver_rewards =
                get_ncn_reward_receiver_rewards(handler, group, operator, epoch).await?;

            if ncn_reward_receiver_rewards > 0 {
                let result = route_ncn_rewards(handler, operator, group, epoch).await;

                if let Err(err) = result {
                    log::error!(
                        "Failed to route NCN rewards operator={} group={:?} epoch={}: {:#}",
                        operator,
                        group,
                        epoch,
                        err
                    );
                    continue;
                }
            }

            let result = get_or_create_ncn_reward_router(handler, group, operator, epoch).await;
            if let Err(err) = result {
                log::info!(
                    "Skipping NCN reward router operator={} group={:?} epoch={}: {:#}",
                    operator,
                    group,
                    epoch,
                    err
                );
                continue;
            }
            let ncn_reward_router = result?;

            if ncn_reward_router.operator_rewards() != 0 {
                let result = distribute_ncn_operator_rewards(handler, operator, group, epoch).await;

                if let Err(err) = result {
                    log::error!(
                        "Failed to distribute NCN operator rewards operator={} group={:?} epoch={}: {:#}",
                        operator,
                        group,
                        epoch,
                        err
                    );
                    continue;
                }
            }

            let vaults_to_route = ncn_reward_router
                .vault_reward_routes()
                .iter()
                .filter(|route| !route.is_empty() && route.has_rewards())
                .map(|route| route.vault())
                .collect::<Vec<Pubkey>>();

            for vault in vaults_to_route {
                let result: std::result::Result<(), anyhow::Error> =
                    distribute_ncn_vault_rewards(handler, &vault, operator, group, epoch).await;

                if let Err(err) = result {
                    log::error!(
                        "Failed to distribute NCN vault rewards vault={} operator={} group={:?} epoch={}: {:#}",
                        vault,
                        operator,
                        group,
                        epoch,
                        err
                    );
                }
            }
        }
    }

    Ok(())
}

pub async fn crank_close_epoch_accounts(handler: &CliHandler, epoch: u64) -> Result<()> {
    let ncn = *handler.ncn()?;

    // One last distribution crank
    let result = crank_distribute(handler, epoch).await;
    if let Err(err) = result {
        log::error!(
            "Failed to distribute rewards before closing epoch={}: {:#}",
            epoch,
            err
        );
    }

    // Close NCN Reward Routers
    let operators = get_all_operators_in_ncn(handler).await?;
    for operator in operators.iter() {
        for group in NcnFeeGroup::all_groups() {
            let (ncn_reward_router, _, _) = NcnRewardRouter::find_program_address(
                &handler.tip_router_program_id,
                group,
                operator,
                &ncn,
                epoch,
            );

            let (ncn_reward_receiver, _, _) = NcnRewardReceiver::find_program_address(
                &handler.tip_router_program_id,
                group,
                operator,
                &ncn,
                epoch,
            );

            let result = close_epoch_account(
                handler,
                ncn,
                epoch,
                ncn_reward_router,
                Some(ncn_reward_receiver),
            )
            .await;

            if let Err(err) = result {
                log::error!(
                    "Failed to close NCN reward router account={} epoch={}: {:#}",
                    ncn_reward_router,
                    epoch,
                    err
                );
            }
        }
    }

    // Close Base Reward Router
    let (base_reward_router, _, _) =
        BaseRewardRouter::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let (base_reward_receiver, _, _) =
        BaseRewardReceiver::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let result = close_epoch_account(
        handler,
        ncn,
        epoch,
        base_reward_router,
        Some(base_reward_receiver),
    )
    .await;

    if let Err(err) = result {
        log::error!(
            "Failed to close base reward router account={} epoch={}: {:#}",
            base_reward_router,
            epoch,
            err
        );
    }

    // Close Ballot Box
    let (ballot_box, _, _) =
        BallotBox::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let result = close_epoch_account(handler, ncn, epoch, ballot_box, None).await;

    if let Err(err) = result {
        log::error!(
            "Failed to close ballot box account={} epoch={}: {:#}",
            ballot_box,
            epoch,
            err
        );
    }

    // Close Operator Snapshots
    for operator in operators.iter() {
        let (operator_snapshot, _, _) = OperatorSnapshot::find_program_address(
            &handler.tip_router_program_id,
            operator,
            &ncn,
            epoch,
        );

        let result = close_epoch_account(handler, ncn, epoch, operator_snapshot, None).await;

        if let Err(err) = result {
            log::error!(
                "Failed to close operator snapshot account={} epoch={}: {:#}",
                operator_snapshot,
                epoch,
                err
            );
        }
    }

    // Close Epoch Snapshot
    let (epoch_snapshot, _, _) =
        EpochSnapshot::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let result = close_epoch_account(handler, ncn, epoch, epoch_snapshot, None).await;

    if let Err(err) = result {
        log::error!(
            "Failed to close epoch snapshot account={} epoch={}: {:#}",
            epoch_snapshot,
            epoch,
            err
        );
    }

    // Close Weight Table
    let (weight_table, _, _) =
        WeightTable::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let result = close_epoch_account(handler, ncn, epoch, weight_table, None).await;

    if let Err(err) = result {
        log::error!(
            "Failed to close weight table account={} epoch={}: {:#}",
            weight_table,
            epoch,
            err
        );
    }

    // Close Epoch State
    let (epoch_state, _, _) =
        EpochState::find_program_address(&handler.tip_router_program_id, &ncn, epoch);

    let result = close_epoch_account(handler, ncn, epoch, epoch_state, None).await;

    if let Err(err) = result {
        log::error!(
            "Failed to close epoch state account={} epoch={}: {:#}",
            epoch_state,
            epoch,
            err
        );
    }

    Ok(())
}

// --------------------- TEST NCN --------------------------------

pub async fn create_test_ncn(handler: &CliHandler) -> Result<()> {
    let keypair = handler.keypair();

    let base = Keypair::new();
    let (ncn, _, _) = Ncn::find_program_address(&handler.restaking_program_id, &base.pubkey());

    let (config, _, _) = RestakingConfig::find_program_address(&handler.restaking_program_id);

    let mut ix_builder = InitializeNcnBuilder::new();
    let mut ix = ix_builder
        .config(config)
        .admin(keypair.pubkey())
        .base(base.pubkey())
        .ncn(ncn)
        .instruction();
    ix.program_id = handler.restaking_program_id;

    send_and_log_transaction(
        handler,
        &[ix],
        &[&base],
        "Created Test Ncn",
        &[format!("NCN: {:?}", ncn)],
    )
    .await?;

    Ok(())
}

pub async fn create_and_add_test_operator(
    handler: &CliHandler,
    operator_fee_bps: u16,
) -> Result<()> {
    let keypair = handler.keypair();

    let ncn = *handler.ncn()?;

    let base = Keypair::new();
    let (operator, _, _) =
        Operator::find_program_address(&handler.restaking_program_id, &base.pubkey());

    let (ncn_operator_state, _, _) =
        NcnOperatorState::find_program_address(&handler.restaking_program_id, &ncn, &operator);

    let (config, _, _) = RestakingConfig::find_program_address(&handler.restaking_program_id);

    // -------------- Initialize Operator --------------
    let initalize_operator_ix = InitializeOperatorBuilder::new()
        .config(config)
        .admin(keypair.pubkey())
        .base(base.pubkey())
        .operator(operator)
        .operator_fee_bps(operator_fee_bps)
        .instruction();

    let initialize_ncn_operator_state_ix = InitializeNcnOperatorStateBuilder::new()
        .config(config)
        .payer(keypair.pubkey())
        .admin(keypair.pubkey())
        .operator(operator)
        .ncn(ncn)
        .ncn_operator_state(ncn_operator_state)
        .instruction();

    let ncn_warmup_operator_ix = NcnWarmupOperatorBuilder::new()
        .config(config)
        .admin(keypair.pubkey())
        .ncn(ncn)
        .operator(operator)
        .ncn_operator_state(ncn_operator_state)
        .instruction();

    let operator_warmup_ncn_ix = OperatorWarmupNcnBuilder::new()
        .config(config)
        .admin(keypair.pubkey())
        .ncn(ncn)
        .operator(operator)
        .ncn_operator_state(ncn_operator_state)
        .instruction();

    send_and_log_transaction(
        handler,
        &[initalize_operator_ix, initialize_ncn_operator_state_ix],
        &[&base],
        "Created Test Operator",
        &[
            format!("NCN: {:?}", ncn),
            format!("Operator: {:?}", operator),
        ],
    )
    .await?;

    sleep(Duration::from_millis(1000)).await;

    send_and_log_transaction(
        handler,
        &[ncn_warmup_operator_ix, operator_warmup_ncn_ix],
        &[],
        "Warmed up Operator",
        &[
            format!("NCN: {:?}", ncn),
            format!("Operator: {:?}", operator),
        ],
    )
    .await?;

    Ok(())
}

pub async fn create_and_add_test_vault(
    handler: &CliHandler,
    deposit_fee_bps: u16,
    withdrawal_fee_bps: u16,
    reward_fee_bps: u16,
    initialize_token_amount: u64,
) -> Result<()> {
    let keypair = handler.keypair();

    let ncn = *handler.ncn()?;

    let vrt_mint = Keypair::new();
    let token_mint = Keypair::new();
    let base = Keypair::new();
    let (vault, _, _) = Vault::find_program_address(&handler.vault_program_id, &base.pubkey());

    let (vault_config, _, _) = VaultConfig::find_program_address(&handler.vault_program_id);
    let (restaking_config, _, _) =
        RestakingConfig::find_program_address(&handler.restaking_program_id);

    let all_operators = get_all_operators_in_ncn(handler).await?;

    // -------------- Create Mint -----------------
    let admin_ata = get_associated_token_address(&keypair.pubkey(), &token_mint.pubkey());

    let create_mint_account_ix = create_account(
        &keypair.pubkey(),
        &token_mint.pubkey(),
        Rent::default().minimum_balance(spl_token_interface::state::Mint::LEN),
        spl_token_interface::state::Mint::LEN as u64,
        &handler.token_program_id,
    );
    let initialize_mint_ix = spl_token_interface::instruction::initialize_mint2(
        &handler.token_program_id,
        &token_mint.pubkey(),
        &keypair.pubkey(),
        None,
        9,
    )?;
    let create_admin_ata_ix =
        spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
            &keypair.pubkey(),
            &keypair.pubkey(),
            &token_mint.pubkey(),
            &handler.token_program_id,
        );
    let mint_to_ix = spl_token_interface::instruction::mint_to(
        &handler.token_program_id,
        &token_mint.pubkey(),
        &admin_ata,
        &keypair.pubkey(),
        &[],
        1_000_000,
    )?;

    send_and_log_transaction(
        handler,
        &[
            create_mint_account_ix,
            initialize_mint_ix,
            create_admin_ata_ix,
            mint_to_ix,
        ],
        &[&token_mint],
        "Created Test Mint",
        &[format!("Token Mint: {:?}", token_mint.pubkey())],
    )
    .await?;

    let vault_st_token_account = get_associated_token_address(&vault, &token_mint.pubkey());

    let (burn_vault, _, _) =
        BurnVault::find_program_address(&handler.vault_program_id, &base.pubkey());

    let burn_vault_vrt_token_account =
        get_associated_token_address(&burn_vault, &vrt_mint.pubkey());

    // -------------- Initialize Vault --------------
    let mut initialize_vault_ix_builder = InitializeVaultBuilder::new();
    initialize_vault_ix_builder
        .config(vault_config)
        .vault(vault)
        .vrt_mint(vrt_mint.pubkey())
        .st_mint(token_mint.pubkey())
        .admin(keypair.pubkey())
        .base(base.pubkey())
        .admin_st_token_account(admin_ata)
        .vault_st_token_account(vault_st_token_account)
        .burn_vault(burn_vault)
        .burn_vault_vrt_token_account(burn_vault_vrt_token_account)
        .associated_token_program(spl_associated_token_account_interface::program::id())
        .reward_fee_bps(reward_fee_bps)
        .withdrawal_fee_bps(withdrawal_fee_bps)
        .decimals(9)
        .deposit_fee_bps(deposit_fee_bps)
        .system_program(system_program::id())
        .initialize_token_amount(initialize_token_amount);
    let mut initialize_vault_ix = initialize_vault_ix_builder.instruction();
    initialize_vault_ix.program_id = handler.vault_program_id;

    let create_admin_vrt_ata_ix = create_associated_token_account_idempotent(
        &keypair.pubkey(),
        &keypair.pubkey(),
        &vrt_mint.pubkey(),
        &handler.token_program_id,
    );

    let admin_st_token_account_ix = create_associated_token_account_idempotent(
        &keypair.pubkey(),
        &keypair.pubkey(),
        &token_mint.pubkey(),
        &spl_token_interface::ID,
    );

    let vault_st_token_account_ix = create_associated_token_account_idempotent(
        &keypair.pubkey(),
        &vault,
        &token_mint.pubkey(),
        &spl_token_interface::ID,
    );

    let vault_token_ata = get_associated_token_address(&vault, &token_mint.pubkey());
    let admin_token_ata = get_associated_token_address(&keypair.pubkey(), &token_mint.pubkey());
    let admin_vrt_ata = get_associated_token_address(&keypair.pubkey(), &vrt_mint.pubkey());

    let mint_to_ix = MintToBuilder::new()
        .config(vault_config)
        .vault(vault)
        .vrt_mint(vrt_mint.pubkey())
        .depositor(keypair.pubkey())
        .depositor_token_account(admin_token_ata)
        .depositor_vrt_token_account(admin_vrt_ata)
        .vault_fee_token_account(admin_vrt_ata)
        .vault_token_account(vault_token_ata)
        .amount_in(10_000)
        .min_amount_out(0)
        .instruction();

    send_and_log_transaction(
        handler,
        &[
            admin_st_token_account_ix,
            vault_st_token_account_ix,
            initialize_vault_ix,
            create_admin_vrt_ata_ix,
            mint_to_ix,
        ],
        &[&base, &vrt_mint],
        "Created Test Vault",
        &[
            format!("NCN: {:?}", ncn),
            format!("Vault: {:?}", vault),
            format!("Token Mint: {:?}", token_mint.pubkey()),
            format!("VRT Mint: {:?}", vrt_mint.pubkey()),
        ],
    )
    .await?;

    // -------------- Initialize Vault <> NCN Ticket --------------

    let (ncn_vault_ticket, _, _) =
        NcnVaultTicket::find_program_address(&handler.restaking_program_id, &ncn, &vault);

    let (vault_ncn_ticket, _, _) =
        VaultNcnTicket::find_program_address(&handler.vault_program_id, &vault, &ncn);

    let initialize_ncn_vault_ticket_ix = InitializeNcnVaultTicketBuilder::new()
        .config(restaking_config)
        .admin(keypair.pubkey())
        .ncn(ncn)
        .vault(vault)
        .payer(keypair.pubkey())
        .ncn_vault_ticket(ncn_vault_ticket)
        .instruction();

    let initialize_vault_ncn_ticket_ix = InitializeVaultNcnTicketBuilder::new()
        .config(vault_config)
        .admin(keypair.pubkey())
        .vault(vault)
        .ncn(ncn)
        .payer(keypair.pubkey())
        .vault_ncn_ticket(vault_ncn_ticket)
        .ncn_vault_ticket(ncn_vault_ticket)
        .instruction();

    send_and_log_transaction(
        handler,
        &[
            initialize_ncn_vault_ticket_ix,
            initialize_vault_ncn_ticket_ix,
        ],
        &[],
        "Initialized Vault and NCN Tickets",
        &[format!("NCN: {:?}", ncn), format!("Vault: {:?}", vault)],
    )
    .await?;

    sleep(Duration::from_millis(1000)).await;

    let warmup_ncn_vault_ticket_ix = WarmupNcnVaultTicketBuilder::new()
        .config(restaking_config)
        .admin(keypair.pubkey())
        .ncn(ncn)
        .vault(vault)
        .ncn_vault_ticket(ncn_vault_ticket)
        .instruction();

    let warmup_vault_ncn_ticket_ix = WarmupVaultNcnTicketBuilder::new()
        .config(vault_config)
        .admin(keypair.pubkey())
        .vault(vault)
        .ncn(ncn)
        .vault_ncn_ticket(vault_ncn_ticket)
        .instruction();

    send_and_log_transaction(
        handler,
        &[warmup_ncn_vault_ticket_ix, warmup_vault_ncn_ticket_ix],
        &[],
        "Warmed up NCN Vault Tickets",
        &[format!("NCN: {:?}", ncn), format!("Vault: {:?}", vault)],
    )
    .await?;

    for operator in all_operators {
        let (operator_vault_ticket, _, _) = OperatorVaultTicket::find_program_address(
            &handler.restaking_program_id,
            &operator,
            &vault,
        );

        let (vault_operator_delegation, _, _) = VaultOperatorDelegation::find_program_address(
            &handler.vault_program_id,
            &vault,
            &operator,
        );

        let initialize_operator_vault_ticket_ix = InitializeOperatorVaultTicketBuilder::new()
            .config(restaking_config)
            .admin(keypair.pubkey())
            .operator(operator)
            .vault(vault)
            .operator_vault_ticket(operator_vault_ticket)
            .payer(keypair.pubkey())
            .instruction();
        // do_initialize_operator_vault_ticket

        send_and_log_transaction(
            handler,
            &[initialize_operator_vault_ticket_ix],
            &[],
            "Connected Vault and Operator",
            &[
                format!("NCN: {:?}", ncn),
                format!("Operator: {:?}", operator),
                format!("Vault: {:?}", vault),
            ],
        )
        .await?;

        sleep(Duration::from_millis(1000)).await;

        // do_initialize_vault_operator_delegation
        let warmup_operator_vault_ticket_ix = WarmupOperatorVaultTicketBuilder::new()
            .config(restaking_config)
            .admin(keypair.pubkey())
            .operator(operator)
            .vault(vault)
            .operator_vault_ticket(operator_vault_ticket)
            .instruction();

        let initialize_vault_operator_delegation_ix =
            InitializeVaultOperatorDelegationBuilder::new()
                .config(vault_config)
                .admin(keypair.pubkey())
                .vault(vault)
                .payer(keypair.pubkey())
                .operator(operator)
                .operator_vault_ticket(operator_vault_ticket)
                .vault_operator_delegation(vault_operator_delegation)
                .instruction();

        let delegate_to_operator_ix = AddDelegationBuilder::new()
            .config(vault_config)
            .vault(vault)
            .operator(operator)
            .vault_operator_delegation(vault_operator_delegation)
            .admin(keypair.pubkey())
            .amount(1000)
            .instruction();

        send_and_log_transaction(
            handler,
            &[
                warmup_operator_vault_ticket_ix,
                initialize_vault_operator_delegation_ix,
                delegate_to_operator_ix,
            ],
            &[],
            "Delegated to Operator",
            &[
                format!("NCN: {:?}", ncn),
                format!("Operator: {:?}", operator),
                format!("Vault: {:?}", vault),
                format!("Amount: {:?}", 1000),
            ],
        )
        .await?;
    }

    Ok(())
}

// --------------------- HELPERS -------------------------

pub async fn send_and_log_transaction(
    handler: &CliHandler,
    instructions: &[Instruction],
    signing_keypairs: &[&Keypair],
    title: &str,
    log_items: &[String],
) -> Result<()> {
    sleep(Duration::from_secs(1)).await;

    let signature = send_transactions(handler, instructions, signing_keypairs).await?;

    log_transaction(title, signature, log_items);

    Ok(())
}

pub async fn send_transactions(
    handler: &CliHandler,
    instructions: &[Instruction],
    signing_keypairs: &[&Keypair],
) -> Result<Signature> {
    let client = handler.rpc_client();
    let keypair = handler.keypair();
    let retries = handler.retries;
    let priority_fee_micro_lamports = handler.priority_fee_micro_lamports;

    let mut all_instructions = vec![];

    all_instructions.push(ComputeBudgetInstruction::set_compute_unit_price(
        priority_fee_micro_lamports,
    ));

    all_instructions.extend_from_slice(instructions);

    for iteration in 0..retries {
        let blockhash = client.get_latest_blockhash().await?;

        // Create a vector that combines all signing keypairs
        let mut all_signers = vec![keypair];
        all_signers.extend(signing_keypairs.iter());

        let tx = Transaction::new_signed_with_payer(
            &all_instructions,
            Some(&keypair.pubkey()),
            &all_signers, // Pass the reference to the vector of keypair references
            blockhash,
        );

        let config = RpcSendTransactionConfig {
            skip_preflight: true,
            ..RpcSendTransactionConfig::default()
        };
        let result = client
            .send_and_confirm_transaction_with_config(&tx, client.commitment(), config)
            .await;

        if result.is_err() {
            info!(
                "Retrying transaction attempt={}/{} sleep_seconds={}",
                iteration + 1,
                retries,
                (1 + iteration)
            );

            sleep(Duration::from_secs(1 + iteration)).await;
            continue;
        }

        return Ok(result?);
    }

    // last retry
    let blockhash = client.get_latest_blockhash().await?;

    // Create a vector that combines all signing keypairs
    let mut all_signers = vec![keypair];
    all_signers.extend(signing_keypairs.iter());

    let tx = Transaction::new_signed_with_payer(
        instructions,
        Some(&keypair.pubkey()),
        &all_signers, // Pass the reference to the vector of keypair references
        blockhash,
    );

    let result = client.send_and_confirm_transaction(&tx).await;

    if let Err(e) = result {
        return Err(anyhow!("Transaction failed: {:?}", e));
    }

    Ok(result?)
}

pub fn log_transaction(title: &str, signature: Signature, log_items: &[String]) {
    let mut log_message = format!(
        "Transaction confirmed operation=\"{}\" signature={}",
        title, signature
    );

    if !log_items.is_empty() {
        log_message.push_str(&format!(" details=\"{}\"", log_items.join(", ")));
    }

    info!("{}", log_message);
}

pub async fn migrate_tda_merkle_root_upload_authorities(
    handler: &CliHandler,
    epoch: u64,
) -> Result<()> {
    let old_merkle_root_upload_authority =
        Pubkey::from_str("GZctHpWXmsZC1YHACTGGcHhYxjdRqQvTpYkb9LMvxDib")
            .expect("hard-coded old merkle root upload authority should be valid");

    // Get tip distribution accounts to migrate
    let tip_distribution_accounts = get_tip_distribution_accounts_to_migrate(
        handler,
        &jito_tip_distribution_sdk::id(),
        &old_merkle_root_upload_authority,
        epoch,
    )
    .await?;

    // Get priority fee distribution accounts to migrate
    let priority_fee_distribution_accounts = get_tip_distribution_accounts_to_migrate(
        handler,
        &jito_priority_fee_distribution_sdk::id(),
        &old_merkle_root_upload_authority,
        epoch,
    )
    .await?;

    // Get merkle root upload config addresses for both programs
    let (tip_merkle_root_upload_config, _) =
        derive_merkle_root_upload_authority_address(&jito_tip_distribution_sdk::id());
    let (pf_merkle_root_upload_config, _) =
        derive_merkle_root_upload_authority_address(&jito_priority_fee_distribution_sdk::id());

    // Create instructions for tip distribution accounts
    let tip_ixs = tip_distribution_accounts
        .into_iter()
        .map(|pubkey| {
            migrate_tda_merkle_root_upload_authority_ix(pubkey, tip_merkle_root_upload_config)
        })
        .collect::<Vec<_>>();

    // Create instructions for priority fee distribution accounts
    let pf_ixs = priority_fee_distribution_accounts
        .into_iter()
        .map(|pubkey| {
            jito_priority_fee_distribution_sdk::instruction::migrate_tda_merkle_root_upload_authority_ix(
                pubkey,
                pf_merkle_root_upload_config,
            )
        })
        .collect::<Vec<_>>();

    let tip_ixs_len = tip_ixs.len();
    let pf_ixs_len = pf_ixs.len();
    let mut all_ixs = tip_ixs;
    all_ixs.extend(pf_ixs);

    info!(
        "Migrating TDA merkle root upload authorities tip_distribution_accounts={} priority_fee_distribution_accounts={}",
        tip_ixs_len,
        pf_ixs_len
    );

    // Process instructions in chunks
    for chunk in all_ixs.chunks(8) {
        let tx_ixs = std::iter::once(ComputeBudgetInstruction::set_compute_unit_limit(1_400_000))
            .chain(chunk.iter().cloned())
            .collect::<Vec<_>>();

        let result = send_and_log_transaction(handler, &tx_ixs, &[], "Migrated TDA", &[]).await;
        if let Err(err) = result {
            log::error!("Failed to migrate TDA: {:#}", err);
        }
    }
    Ok(())
}
