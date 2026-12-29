use jito_bytemuck::AccountDeserialize as JitoAccountDeserialize;
use jito_priority_fee_distribution_sdk::PriorityFeeDistributionAccount;
use jito_tip_distribution_sdk::TipDistributionAccount;
use jito_tip_router_core::{ballot_box::BallotBox, config::Config};
use log::{debug, error, info, warn};
use meta_merkle_tree::meta_merkle_tree::MetaMerkleTree;
use solana_account_decoder::UiAccountEncoding;
use solana_client::nonblocking::rpc_client::RpcClient as AsyncRpcClient;
use solana_client::{
    rpc_config::{RpcAccountInfoConfig, RpcProgramAccountsConfig},
    rpc_filter::{Memcmp, RpcFilterType},
};
use solana_metrics::{datapoint_error, datapoint_info};
use solana_sdk::{account::Account, pubkey::Pubkey, signature::Keypair};
use std::sync::Arc;
use std::{path::PathBuf, str::FromStr};

use crate::tip_router::send_set_merkle_root_txs;
use crate::{get_epoch_percentage, meta_merkle_tree_file_name, rpc_utils, Version};
use crate::{
    tip_router::{
        cast_vote, get_ncn_config, set_merkle_root_instructions,
        set_priority_fee_merkle_root_instructions,
    },
    Cli,
};

/// Anyone can send lamports to a PDA before it is created, leaving a system-owned account with no
/// data. `try_from_slice_unchecked` panics on empty data, so this must be checked before
/// deserializing.
fn is_initialized_account(account: &Account, program_id: &Pubkey) -> bool {
    account.owner == *program_id && !account.data.is_empty()
}

#[allow(clippy::too_many_arguments)]
pub async fn submit_recent_epochs_to_ncn(
    client: &AsyncRpcClient,
    keypair: &Arc<Keypair>,
    ncn_address: &Pubkey,
    tip_router_program_id: &Pubkey,
    tip_distribution_program_id: &Pubkey,
    priority_fee_distribution_program_id: &Pubkey,
    num_monitored_epochs: u64,
    cli_args: &Cli,
    set_merkle_roots: bool,
) -> Result<(), anyhow::Error> {
    let epoch = client.get_epoch_info().await?;
    let operator_address = Pubkey::from_str(&cli_args.operator_address)?;

    for i in 0..num_monitored_epochs {
        let process_epoch = epoch
            .epoch
            .checked_sub(i)
            .expect("monitored epoch offset should not exceed current epoch");

        let meta_merkle_tree_dir = cli_args.get_save_path();
        let target_meta_merkle_tree_file = meta_merkle_tree_file_name(process_epoch);
        let target_meta_merkle_tree_path = meta_merkle_tree_dir.join(target_meta_merkle_tree_file);
        if !target_meta_merkle_tree_path.exists() {
            continue;
        }

        match submit_to_ncn(
            client,
            keypair,
            &operator_address,
            &target_meta_merkle_tree_path,
            process_epoch,
            ncn_address,
            tip_router_program_id,
            tip_distribution_program_id,
            priority_fee_distribution_program_id,
            cli_args.submit_as_memo,
            set_merkle_roots,
            cli_args.vote_microlamports,
            &cli_args.cluster,
        )
        .await
        {
            Ok(_) => {}
            Err(e) => error!("Failed to submit epoch {} to NCN: {:?}", process_epoch, e),
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn submit_to_ncn(
    client: &AsyncRpcClient,
    keypair: &Keypair,
    operator_address: &Pubkey,
    meta_merkle_tree_path: &PathBuf,
    merkle_root_epoch: u64,
    ncn_address: &Pubkey,
    tip_router_program_id: &Pubkey,
    tip_distribution_program_id: &Pubkey,
    priority_fee_distribution_program_id: &Pubkey,
    submit_as_memo: bool,
    set_merkle_roots: bool,
    compute_unit_price: u64,
    cluster: &str,
) -> Result<(), anyhow::Error> {
    let epoch_info = client
        .get_epoch_info()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to fetch epoch info from RPC client: {:?}", e))?;
    let meta_merkle_tree = MetaMerkleTree::new_from_file(meta_merkle_tree_path).map_err(|e| {
        anyhow::anyhow!(
            "Failed to load Meta Merkle Tree from file {:?}: {:?}",
            meta_merkle_tree_path,
            e
        )
    })?;
    let config_pda = Config::find_program_address(tip_router_program_id, ncn_address).0;
    let config = get_ncn_config(client, tip_router_program_id, ncn_address)
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "Failed to fetch Tip Router config for NCN {}: {:?}",
                ncn_address,
                e
            )
        })?;

    // The meta merkle root files are tagged with the epoch they have created the snapshot for
    // Tip router accounts for that merkle root are created in the next epoch
    let tip_router_target_epoch = merkle_root_epoch + 1;

    // Check for ballot box
    let ballot_box_address = BallotBox::find_program_address(
        tip_router_program_id,
        ncn_address,
        tip_router_target_epoch,
    )
    .0;

    let ballot_box_account = match client.get_account(&ballot_box_address).await {
        Ok(account) => account,
        Err(e) => {
            debug!(
                "Ballot box not created yet for epoch {}: {:?}",
                tip_router_target_epoch, e
            );
            return Ok(());
        }
    };

    if !is_initialized_account(&ballot_box_account, tip_router_program_id) {
        warn!(
            "Ballot box {} not initialized yet for epoch {}: owner={} lamports={} data_len={}",
            ballot_box_address,
            tip_router_target_epoch,
            ballot_box_account.owner,
            ballot_box_account.lamports,
            ballot_box_account.data.len()
        );
        return Ok(());
    }

    let ballot_box =
        BallotBox::try_from_slice_unchecked(&ballot_box_account.data).map_err(|e| {
            datapoint_error!(
                "tip_router_cli.ballot_box_deserialize_error",
                ("operator_address", operator_address.to_string(), String),
                ("epoch", tip_router_target_epoch, i64),
                ("status", "error", String),
                ("error", format!("{:?}", e), String),
                "cluster" => cluster,
            );
            anyhow::anyhow!("Failed to deserialize ballot box: {:?}", e)
        })?;

    let is_voting_valid = ballot_box
        .is_voting_valid(
            epoch_info.absolute_slot,
            config.valid_slots_after_consensus(),
        )
        .map_err(|e| {
            datapoint_error!(
                "tip_router_cli.voting_validity_error",
                ("operator_address", operator_address.to_string(), String),
                ("epoch", tip_router_target_epoch, i64),
                ("status", "error", String),
                ("error", format!("{:?}", e), String),
                "cluster" => cluster,
            );
            anyhow::anyhow!("Failed to determine if voting is valid: {:?}", e)
        })?;

    // If exists, look for vote from current operator
    let vote = ballot_box
        .operator_votes()
        .iter()
        .find(|vote| vote.operator() == operator_address);

    let should_cast_vote = match vote {
        Some(vote) => {
            // If vote exists, cast_vote if different from current meta_merkle_root
            let tally = ballot_box
                .ballot_tallies()
                .get(vote.ballot_index() as usize)
                .ok_or_else(|| anyhow::anyhow!("Ballot tally not found"))?;

            tally.ballot().root() != meta_merkle_tree.merkle_root
        }
        None => true,
    };

    info!(
        "Determining if operator needs to vote...\n\
        should_cast_vote: {}\n\
        is_voting_valid: {}
        ",
        should_cast_vote, is_voting_valid
    );

    if should_cast_vote && is_voting_valid {
        let res = cast_vote(
            client,
            keypair,
            tip_router_program_id,
            ncn_address,
            operator_address,
            keypair,
            meta_merkle_tree.merkle_root,
            tip_router_target_epoch,
            submit_as_memo,
            compute_unit_price,
        )
        .await;

        match res {
            Ok(signature) => {
                datapoint_info!(
                    "tip_router_cli.vote_cast",
                    ("operator_address", operator_address.to_string(), String),
                    ("epoch", tip_router_target_epoch, i64),
                    (
                        "merkle_root",
                        format!("{:?}", meta_merkle_tree.merkle_root),
                        String
                    ),
                    ("version", Version::default().to_string(), String),
                    ("tx_sig", format!("{:?}", signature), String),
                    "cluster" => cluster,
                );
                info!(
                    "Cast vote for epoch {} with signature {:?}",
                    tip_router_target_epoch, signature
                )
            }
            Err(e) => {
                datapoint_error!(
                    "tip_router_cli.vote_cast",
                    ("operator_address", operator_address.to_string(), String),
                    ("epoch", tip_router_target_epoch, i64),
                    (
                        "merkle_root",
                        format!("{:?}", meta_merkle_tree.merkle_root),
                        String
                    ),
                    ("status", "error", String),
                    ("error", format!("{:?}", e), String),
                    "cluster" => cluster,
                );
                info!(
                    "Failed to cast vote for epoch {}: {:?}",
                    tip_router_target_epoch, e
                )
            }
        }
    }

    if ballot_box.is_consensus_reached() && set_merkle_roots {
        // Fetch TipDistributionAccounts filtered by epoch and upload authority
        // Tip distribution accounts are derived from the epoch they are for
        let tip_distribution_accounts = get_tip_distribution_accounts_to_upload(
            client,
            merkle_root_epoch,
            &config_pda,
            tip_distribution_program_id,
        )
        .await?;

        // Fetch the distribution accounts from the Priority Fee Distribution program
        let priority_fee_distribution_accounts = get_priority_fee_distribution_accounts_to_upload(
            client,
            merkle_root_epoch,
            &config_pda,
            priority_fee_distribution_program_id,
        )
        .await?;

        info!(
            "Setting merkle roots for {} tip distribution accounts and {} priority fee distribution accounts",
            tip_distribution_accounts.len(),
            priority_fee_distribution_accounts.len()
        );

        let mut instructions = set_merkle_root_instructions(
            ncn_address,
            tip_distribution_program_id,
            tip_router_program_id,
            tip_router_target_epoch,
            tip_distribution_accounts,
            &meta_merkle_tree,
        );
        let pf_instructions = set_priority_fee_merkle_root_instructions(
            ncn_address,
            priority_fee_distribution_program_id,
            tip_router_program_id,
            tip_router_target_epoch,
            priority_fee_distribution_accounts,
            &meta_merkle_tree,
        );
        instructions.extend(pf_instructions);

        // For each TipDistributionAccount returned, if it has no root uploaded, upload root with set_merkle_root
        match send_set_merkle_root_txs(client, keypair, instructions).await {
            Ok(res) => {
                let num_success = res.iter().filter(|r| r.is_ok()).count();
                let num_failed = res.iter().filter(|r| r.is_err()).count();
                match get_epoch_percentage(client).await {
                    Ok(epoch_percentage) => {
                        datapoint_info!(
                            "tip_router_cli.set_merkle_root",
                            ("operator_address", operator_address.to_string(), String),
                            ("epoch", tip_router_target_epoch, i64),
                            ("num_success", num_success, i64),
                            ("num_failed", num_failed, i64),
                            ("epoch_percentage", epoch_percentage, f64),
                            "cluster" => cluster,
                        );
                        info!(
                            "Set merkle root for {} tip distribution accounts, failed for {}",
                            num_success, num_failed
                        );
                    }
                    Err(e) => {
                        warn!(
                            "Failed to fetch epoch percentage for set merkle root: {:?}",
                            e
                        );
                    }
                }
            }
            Err(e) => {
                datapoint_error!(
                    "tip_router_cli.set_merkle_root",
                    ("operator_address", operator_address.to_string(), String),
                    ("epoch", tip_router_target_epoch, i64),
                    ("status", "error", String),
                    ("error", format!("{:?}", e), String),
                    "cluster" => cluster,
                );
                error!("Failed to set merkle roots: {:?}", e);
            }
        }
    } else if set_merkle_roots {
        info!(
            "Skipping merkle root submission for epoch {} because consensus has not been reached",
            tip_router_target_epoch
        );
    }

    Ok(())
}

async fn get_tip_distribution_accounts_to_upload(
    client: &AsyncRpcClient,
    epoch: u64,
    tip_router_config_address: &Pubkey,
    tip_distribution_program_id: &Pubkey,
) -> Result<Vec<(Pubkey, TipDistributionAccount)>, anyhow::Error> {
    // Filters assume merkle root is None
    let filters = vec![
        RpcFilterType::Memcmp(Memcmp::new_raw_bytes(
            8     // Discriminator
            + 32, // Pubkey - validator_vote_account
            tip_router_config_address.to_bytes().to_vec(),
        )),
        RpcFilterType::Memcmp(Memcmp::new_raw_bytes(
            8    // Discriminator
            + 32 // Pubkey - validator_vote_account
            + 32 // Pubkey - merkle_root_upload_authority
            + 1, // Option - "None" merkle_root
            epoch.to_le_bytes().to_vec(),
        )),
    ];

    let tip_distribution_accounts = rpc_utils::get_program_accounts_with_config(
        client,
        tip_distribution_program_id,
        RpcProgramAccountsConfig {
            filters: Some(filters),
            account_config: RpcAccountInfoConfig {
                encoding: Some(UiAccountEncoding::Base64),
                ..RpcAccountInfoConfig::default()
            },
            ..RpcProgramAccountsConfig::default()
        },
    )
    .await?;

    let tip_distribution_accounts = tip_distribution_accounts
        .into_iter()
        .filter_map(|(pubkey, account)| {
            let tip_distribution_account = TipDistributionAccount::deserialize(&account.data);
            tip_distribution_account.map_or(None, |tip_distribution_account| {
                if tip_distribution_account.epoch_created_at == epoch
                    && tip_distribution_account.merkle_root_upload_authority
                        == *tip_router_config_address
                {
                    Some((pubkey, tip_distribution_account))
                } else {
                    warn!("Tip distribution account likely ");
                    None
                }
            })
        })
        .collect::<Vec<_>>();

    Ok(tip_distribution_accounts)
}

async fn get_priority_fee_distribution_accounts_to_upload(
    client: &AsyncRpcClient,
    epoch: u64,
    tip_router_config_address: &Pubkey,
    tip_distribution_program_id: &Pubkey,
) -> Result<Vec<(Pubkey, PriorityFeeDistributionAccount)>, anyhow::Error> {
    // Filters assume merkle root is None
    let filters = vec![
        RpcFilterType::Memcmp(Memcmp::new_raw_bytes(
            8     // Discriminator
            + 32, // Pubkey - validator_vote_account
            tip_router_config_address.to_bytes().to_vec(),
        )),
        RpcFilterType::Memcmp(Memcmp::new_raw_bytes(
            8    // Discriminator
            + 32 // Pubkey - validator_vote_account
            + 32 // Pubkey - merkle_root_upload_authority
            + 1, // Option - "None" merkle_root
            epoch.to_le_bytes().to_vec(),
        )),
    ];

    let tip_distribution_accounts = rpc_utils::get_program_accounts_with_config(
        client,
        tip_distribution_program_id,
        RpcProgramAccountsConfig {
            filters: Some(filters),
            account_config: RpcAccountInfoConfig {
                encoding: Some(UiAccountEncoding::Base64),
                ..RpcAccountInfoConfig::default()
            },
            ..RpcProgramAccountsConfig::default()
        },
    )
    .await?;

    let tip_distribution_accounts = tip_distribution_accounts
        .into_iter()
        .filter_map(|(pubkey, account)| {
            let tip_distribution_account =
                PriorityFeeDistributionAccount::deserialize(&account.data);
            tip_distribution_account.map_or(None, |tip_distribution_account| {
                if tip_distribution_account.epoch_created_at == epoch
                    && tip_distribution_account.merkle_root_upload_authority
                        == *tip_router_config_address
                {
                    Some((pubkey, tip_distribution_account))
                } else {
                    None
                }
            })
        })
        .collect::<Vec<_>>();

    Ok(tip_distribution_accounts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_initialized_account() {
        let program_id = Pubkey::new_unique();
        let system_program_id = Pubkey::default();

        let prefunded = Account::new(1_000_000, 0, &system_program_id);
        assert!(!is_initialized_account(&prefunded, &program_id));

        let empty = Account::new(1_000_000, 0, &program_id);
        assert!(!is_initialized_account(&empty, &program_id));

        let wrong_owner = Account::new(1_000_000, BallotBox::SIZE, &system_program_id);
        assert!(!is_initialized_account(&wrong_owner, &program_id));

        let initialized = Account::new(1_000_000, BallotBox::SIZE, &program_id);
        assert!(is_initialized_account(&initialized, &program_id));
    }
}
