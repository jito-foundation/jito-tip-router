use itertools::Itertools;
use jito_priority_fee_distribution_sdk::{
    ClaimStatus as PriorityFeeDistributionClaimStatus, PriorityFeeDistributionAccount,
};
use jito_tip_distribution_sdk::{
    derive_claim_status_account_address, ClaimStatus as TipDistributionClaimStatus,
    TipDistributionAccount, CLAIM_STATUS_SIZE, CONFIG_SEED,
};
use jito_tip_router_client::instructions::ClaimWithPayerBuilder;
use jito_tip_router_core::{
    account_payer::AccountPayer, config::Config, constants::OLD_MERKLE_ROOT_UPLOAD_AUTHORITY,
};
use log::{info, warn};
use meta_merkle_tree::generated_merkle_tree::{GeneratedMerkleTreeCollection, TreeNode};
use rand::{prelude::SliceRandom, thread_rng};
use solana_client::{nonblocking::rpc_client::RpcClient, rpc_config::RpcSimulateTransactionConfig};
use solana_commitment_config::CommitmentConfig;
use solana_metrics::{datapoint_error, datapoint_info};
#[allow(deprecated)]
use solana_sdk::{
    account::Account,
    fee_calculator::DEFAULT_TARGET_LAMPORTS_PER_SIGNATURE,
    native_token::LAMPORTS_PER_SOL,
    pubkey::Pubkey,
    signature::{read_keypair_file, Keypair},
    signer::Signer,
    transaction::Transaction,
};
use solana_system_interface::program as system_program;
use std::path::PathBuf;
use std::sync::Arc;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::fs::File;
use tokio::fs::OpenOptions;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::sync::Mutex;

use crate::{
    get_epoch_percentage, merkle_tree_collection_file_name,
    merkle_tree_collection_wincode_file_name, priority_fees,
    rpc_utils::{get_batched_accounts, send_until_blockhash_expires},
    Cli,
};

#[derive(Error, Debug)]
pub enum ClaimMevError {
    #[error(transparent)]
    IoError(#[from] std::io::Error),

    #[error(transparent)]
    JsonError(#[from] serde_json::Error),

    #[error("Failed to deserialize account data: {0}")]
    AnchorError(String),

    #[error(transparent)]
    RpcError(#[from] solana_rpc_client_api::client_error::Error),

    #[error("Expected to have at least {desired_balance} lamports in {payer:?}. Current balance is {start_balance} lamports. Deposit {sol_to_deposit} SOL to continue.")]
    InsufficientBalance {
        desired_balance: u64,
        payer: Pubkey,
        start_balance: u64,
        sol_to_deposit: u64,
    },

    #[error("Not finished with job, transactions left {transactions_left}")]
    NotFinished { transactions_left: usize },

    #[error("Failed to check or update completed epochs: {0}")]
    CompletedEpochsError(String),

    #[error("Unknown distribution program {0}")]
    UnknownDistributionProgram(Pubkey),

    #[error("UncaughtError {e:?}")]
    UncaughtError { e: String },
}

#[allow(clippy::too_many_arguments)]
pub async fn emit_claim_mev_tips_metrics(
    cli: &Cli,
    epoch: u64,
    tip_distribution_program_id: Pubkey,
    priority_fee_distribution_program_id: Pubkey,
    tip_router_program_id: Pubkey,
    ncn: Pubkey,
    file_path: &PathBuf,
    file_mutex: &Arc<Mutex<()>>,
) -> Result<(), anyhow::Error> {
    let rpc_url = cli.rpc_url.clone();
    let rpc_client = RpcClient::new_with_timeout_and_commitment(
        rpc_url,
        Duration::from_secs(1800),
        CommitmentConfig::confirmed(),
    );
    let current_epoch = rpc_client.get_epoch_info().await?.epoch;
    if is_epoch_completed(epoch, current_epoch, file_path, file_mutex).await? {
        return Ok(());
    }

    let meta_merkle_tree_dir = cli.get_save_path().clone();

    let merkle_tree_path = meta_merkle_tree_dir.join(merkle_tree_collection_file_name(epoch));
    let merkle_tree_wincode_path =
        meta_merkle_tree_dir.join(merkle_tree_collection_wincode_file_name(epoch));
    let merkle_trees = {
        let _file_guard = file_mutex.lock().await;

        if !merkle_tree_wincode_path.exists() {
            let merkle_trees = GeneratedMerkleTreeCollection::new_from_file(&merkle_tree_path)
                .map_err(|e| anyhow::anyhow!("Failed to load merkle tree: {e}"))?;
            let wincode_path =
                meta_merkle_tree_dir.join(merkle_tree_collection_wincode_file_name(epoch));
            merkle_trees
                .write_wincode_to_file(&wincode_path)
                .map_err(|e| anyhow::anyhow!("Failed to write wincode: {e}"))?;
            info!("Wrote wincode to {}", wincode_path.display());
        };

        GeneratedMerkleTreeCollection::new_from_file_wincode(&merkle_tree_wincode_path)
            .map_err(|e| anyhow::anyhow!(e))?
    };

    let (claims_to_process, validators_processed) = get_claim_transactions_for_valid_unclaimed(
        &rpc_client,
        &merkle_trees,
        tip_distribution_program_id,
        priority_fee_distribution_program_id,
        tip_router_program_id,
        ncn,
        0,
        Pubkey::new_unique(),
        cli.min_claim_amount,
        &cli.operator_address,
        &cli.cluster,
    )
    .await?;

    if validators_processed {
        match get_epoch_percentage(&rpc_client).await {
            Ok(epoch_percentage) => {
                datapoint_info!(
                    "tip_router_cli.claim_mev_tips-metrics_only",
                    ("claim_transactions_left", claims_to_process.len(), i64),
                    ("epoch", epoch, i64),
                    ("epoch_percentage", epoch_percentage, f64),
                    "cluster" => &cli.cluster,
                );
            }
            Err(e) => {
                warn!("Failed to fetch epoch percentage for claims: {e:?}");
            }
        }
    }

    if validators_processed && claims_to_process.is_empty() {
        add_completed_epoch(epoch, current_epoch, file_path, file_mutex).await?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn claim_mev_tips_with_emit(
    cli: &Cli,
    epoch: u64,
    tip_distribution_program_id: Pubkey,
    priority_fee_distribution_program_id: Pubkey,
    tip_router_program_id: Pubkey,
    ncn: Pubkey,
    max_loop_duration: Duration,
    file_path: &PathBuf,
    file_mutex: &Arc<Mutex<()>>,
) -> Result<(), anyhow::Error> {
    let keypair = read_keypair_file(cli.keypair_path.clone())
        .map_err(|e| anyhow::anyhow!("Failed to read keypair file: {:?}", e))?;
    let keypair = Arc::new(keypair);
    let rpc_url = cli.rpc_url.clone();
    handle_claim_mev_tips(
        cli,
        epoch,
        tip_distribution_program_id,
        priority_fee_distribution_program_id,
        tip_router_program_id,
        ncn,
        max_loop_duration,
        file_path,
        file_mutex,
        &keypair,
        rpc_url,
    )
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_claim_mev_tips(
    cli: &Cli,
    epoch: u64,
    tip_distribution_program_id: Pubkey,
    priority_fee_distribution_program_id: Pubkey,
    tip_router_program_id: Pubkey,
    ncn: Pubkey,
    max_loop_duration: Duration,
    file_path: &PathBuf,
    file_mutex: &Arc<Mutex<()>>,
    keypair: &Arc<Keypair>,
    rpc_url: String,
) -> Result<(), anyhow::Error> {
    let rpc_client = RpcClient::new_with_timeout_and_commitment(
        rpc_url.clone(),
        Duration::from_secs(1800),
        CommitmentConfig::confirmed(),
    );
    let rpc_sender_client = RpcClient::new(rpc_url.clone());

    let current_epoch = rpc_client.get_epoch_info().await?.epoch;
    if is_epoch_completed(epoch, current_epoch, file_path, file_mutex).await? {
        return Ok(());
    }

    let meta_merkle_tree_dir = cli.get_save_path().clone();
    let merkle_tree_path = meta_merkle_tree_dir.join(merkle_tree_collection_file_name(epoch));
    let merkle_tree_wincode_path =
        meta_merkle_tree_dir.join(merkle_tree_collection_wincode_file_name(epoch));

    let mut merkle_tree_coll = {
        let _file_lock = file_mutex.lock().await;

        if !merkle_tree_wincode_path.exists() {
            let merkle_trees = GeneratedMerkleTreeCollection::new_from_file(&merkle_tree_path)
                .map_err(|e| anyhow::anyhow!("Failed to load merkle tree: {e}"))?;
            let wincode_path =
                meta_merkle_tree_dir.join(merkle_tree_collection_wincode_file_name(epoch));
            merkle_trees
                .write_wincode_to_file(&wincode_path)
                .map_err(|e| anyhow::anyhow!("Failed to write wincode: {e}"))?;
            info!("Wrote wincode to {}", wincode_path.display());
        };

        GeneratedMerkleTreeCollection::new_from_file_wincode(&merkle_tree_wincode_path)
            .map_err(|e| anyhow::anyhow!(e))?
    };

    let tip_router_config_address = Config::find_program_address(&tip_router_program_id, &ncn).0;

    // Fix wrong claim status pubkeys for 1 epoch -- noop if already correct
    for tree in merkle_tree_coll.generated_merkle_trees.iter_mut() {
        if tree.merkle_root_upload_authority != tip_router_config_address {
            continue;
        }
        for node in tree.tree_nodes.iter_mut() {
            let (claim_status_pubkey, claim_status_bump) = derive_claim_status_account_address(
                &tree.distribution_program,
                &node.claimant,
                &tree.distribution_account,
            );
            node.claim_status_pubkey = claim_status_pubkey;
            node.claim_status_bump = claim_status_bump;
        }
    }

    let start = Instant::now();

    match claim_mev_tips(
        &merkle_tree_coll,
        &rpc_client,
        &rpc_sender_client,
        current_epoch,
        tip_distribution_program_id,
        priority_fee_distribution_program_id,
        tip_router_program_id,
        ncn,
        keypair,
        max_loop_duration,
        cli.claim_microlamports,
        cli.min_claim_amount,
        file_path,
        file_mutex,
        &cli.operator_address,
        &cli.cluster,
    )
    .await
    {
        Ok(()) => {
            datapoint_info!(
                "claim_mev_workflow",
                ("operator", cli.operator_address, String),
                ("epoch", epoch, i64),
                ("transactions_left", 0, i64),
                ("elapsed_us", start.elapsed().as_micros(), i64),
                "cluster" => &cli.cluster,
            );
        }
        Err(ClaimMevError::NotFinished { transactions_left }) => {
            datapoint_info!(
                "claim_mev_workflow",
                ("operator", cli.operator_address, String),
                ("epoch", epoch, i64),
                ("transactions_left", transactions_left, i64),
                ("elapsed_us", start.elapsed().as_micros(), i64),
                "cluster" => &cli.cluster,
            );
        }
        Err(e) => {
            datapoint_error!(
                "claim_mev_workflow",
                ("operator", cli.operator_address, String),
                ("epoch", epoch, i64),
                ("error", e.to_string(), String),
                ("elapsed_us", start.elapsed().as_micros(), i64),
                "cluster" => &cli.cluster,
            );
        }
    }

    let claimer_balance = get_claimer_balance(rpc_url, keypair).await?;
    datapoint_info!(
        "claimer_info",
        ("claimer", keypair.pubkey().to_string(), String),
        ("epoch", epoch, i64),
        ("lamport_balance", claimer_balance, i64),
        ("sol_balance", (claimer_balance as f64 / LAMPORTS_PER_SOL as f64), f64),
        "cluster" => &cli.cluster,
    );
    Ok(())
}

pub async fn get_claimer_balance(
    rpc_url: String,
    keypair: &Arc<Keypair>,
) -> Result<u64, ClaimMevError> {
    let rpc_client = RpcClient::new(rpc_url);
    let balance = rpc_client.get_balance(&keypair.pubkey()).await?;
    Ok(balance)
}

#[allow(clippy::cognitive_complexity)]
#[allow(clippy::too_many_arguments)]
pub async fn claim_mev_tips(
    merkle_trees: &GeneratedMerkleTreeCollection,
    rpc_client: &RpcClient,
    rpc_sender_client: &RpcClient,
    current_epoch: u64,
    tip_distribution_program_id: Pubkey,
    priority_fee_distribution_program_id: Pubkey,
    tip_router_program_id: Pubkey,
    ncn: Pubkey,
    keypair: &Arc<Keypair>,
    max_loop_duration: Duration,
    micro_lamports: u64,
    min_claim_amount: u64,
    file_path: &PathBuf,
    file_mutex: &Arc<Mutex<()>>,
    operator_address: &String,
    cluster: &str,
) -> Result<(), ClaimMevError> {
    let epoch = merkle_trees.epoch;
    let start = Instant::now();

    while start.elapsed() <= max_loop_duration {
        let (mut claims_to_process, validators_processed) =
            get_claim_transactions_for_valid_unclaimed(
                rpc_client,
                merkle_trees,
                tip_distribution_program_id,
                priority_fee_distribution_program_id,
                tip_router_program_id,
                ncn,
                micro_lamports,
                keypair.pubkey(),
                min_claim_amount,
                operator_address,
                cluster,
            )
            .await?;

        if validators_processed {
            match get_epoch_percentage(rpc_client).await {
                Ok(epoch_percentage) => {
                    datapoint_info!(
                        "tip_router_cli.claim_mev_tips-send_summary",
                        ("claim_transactions_left", claims_to_process.len(), i64),
                        ("epoch", epoch, i64),
                        ("operator", operator_address, String),
                        ("epoch_percentage", epoch_percentage, f64),
                        "cluster" => cluster,
                    );
                }
                Err(e) => {
                    warn!("Failed to fetch epoch percentage for claims: {:?}", e);
                }
            }
        }

        if validators_processed && claims_to_process.is_empty() {
            add_completed_epoch(epoch, current_epoch, file_path, file_mutex).await?;
            return Ok(());
        }

        claims_to_process.shuffle(&mut thread_rng());

        for transactions in claims_to_process.chunks(2_000) {
            let transactions: Vec<_> = transactions.to_vec();
            // only check balance for the ones we need to currently send since reclaim rent running in parallel
            if let Some((start_balance, desired_balance, sol_to_deposit)) =
                is_sufficient_balance(&keypair.pubkey(), rpc_client, transactions.len() as u64)
                    .await
            {
                return Err(ClaimMevError::InsufficientBalance {
                    desired_balance,
                    payer: keypair.pubkey(),
                    start_balance,
                    sol_to_deposit,
                });
            }

            let blockhash = rpc_client.get_latest_blockhash().await?;
            if let Err(e) = send_until_blockhash_expires(
                rpc_client,
                rpc_sender_client,
                transactions,
                blockhash,
                keypair,
            )
            .await
            {
                info!("send_until_blockhash_expires failed: {:?}", e);
            }
        }
    }

    let (transactions, validators_processed) = get_claim_transactions_for_valid_unclaimed(
        rpc_client,
        merkle_trees,
        tip_distribution_program_id,
        priority_fee_distribution_program_id,
        tip_router_program_id,
        ncn,
        micro_lamports,
        keypair.pubkey(),
        min_claim_amount,
        operator_address,
        cluster,
    )
    .await?;

    if validators_processed && transactions.is_empty() {
        add_completed_epoch(epoch, current_epoch, file_path, file_mutex).await?;
        return Ok(());
    }

    // if more transactions left, we'll simulate them all to make sure its not an uncaught error
    let mut is_error = false;
    let mut error_str = String::new();
    for tx in &transactions {
        match rpc_client
            .simulate_transaction_with_config(
                tx,
                RpcSimulateTransactionConfig {
                    sig_verify: false,
                    replace_recent_blockhash: true,
                    commitment: Some(CommitmentConfig::processed()),
                    ..RpcSimulateTransactionConfig::default()
                },
            )
            .await
        {
            Ok(_) => {}
            Err(e) => {
                error_str = e.to_string();
                is_error = true;

                match e.get_transaction_error() {
                    None => {
                        break;
                    }
                    Some(e) => {
                        warn!("transaction error. tx: {:?} error: {:?}", tx, e);
                        break;
                    }
                }
            }
        }
    }

    if is_error {
        Err(ClaimMevError::UncaughtError { e: error_str })
    } else {
        info!(
            "Not finished claiming for epoch {}, transactions left {}",
            epoch,
            transactions.len()
        );
        Err(ClaimMevError::NotFinished {
            transactions_left: transactions.len(),
        })
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn get_claim_transactions_for_valid_unclaimed(
    rpc_client: &RpcClient,
    merkle_trees: &GeneratedMerkleTreeCollection,
    tip_distribution_program_id: Pubkey,
    priority_fee_distribution_program_id: Pubkey,
    tip_router_program_id: Pubkey,
    ncn: Pubkey,
    micro_lamports: u64,
    payer_pubkey: Pubkey,
    min_claim_amount: u64,
    operator_address: &String,
    cluster: &str,
) -> Result<(Vec<Transaction>, bool), ClaimMevError> {
    let epoch = merkle_trees.epoch;
    let tip_router_config_address = Config::find_program_address(&tip_router_program_id, &ncn).0;

    let all_tree_nodes = merkle_trees
        .generated_merkle_trees
        .iter()
        .filter_map(|tree| {
            if tree.merkle_root_upload_authority != tip_router_config_address
                && tree.merkle_root_upload_authority != OLD_MERKLE_ROOT_UPLOAD_AUTHORITY
            {
                return None;
            }

            Some(&tree.tree_nodes)
        })
        .flatten()
        .collect_vec();

    let validator_tree_nodes = merkle_trees
        .generated_merkle_trees
        .iter()
        .filter_map(|tree| {
            if tree.merkle_root_upload_authority != tip_router_config_address
                && tree.merkle_root_upload_authority != OLD_MERKLE_ROOT_UPLOAD_AUTHORITY
            {
                return None;
            }

            Some((tree.distribution_program, &tree.tree_nodes[1]))
        })
        .collect_vec();

    let remaining_validator_claims = get_unprocessed_claims_for_validators(
        rpc_client,
        &validator_tree_nodes,
        &tip_distribution_program_id,
        &priority_fee_distribution_program_id,
    )
    .await?;

    let validators_processed = remaining_validator_claims.is_empty();
    let tree_nodes = if validators_processed {
        all_tree_nodes.to_owned()
    } else {
        validator_tree_nodes
            .iter()
            .map(|(_, tree_node)| *tree_node)
            .collect_vec()
    };

    info!(
        "reading {} tip distribution related accounts for epoch {}",
        all_tree_nodes.len(),
        epoch
    );

    let start = Instant::now();

    let tda_pubkeys = merkle_trees
        .generated_merkle_trees
        .iter()
        .map(|tree| tree.distribution_account)
        .collect_vec();

    let tdas: HashMap<Pubkey, Account> = get_batched_accounts(rpc_client, &tda_pubkeys)
        .await?
        .into_iter()
        .filter_map(|(pubkey, a)| Some((pubkey, a?)))
        .collect();

    let claimant_pubkeys = tree_nodes
        .iter()
        .map(|tree_node| tree_node.claimant)
        .collect_vec();

    let claimants: HashMap<Pubkey, Account> = get_batched_accounts(rpc_client, &claimant_pubkeys)
        .await?
        .into_iter()
        .filter_map(|(pubkey, a)| Some((pubkey, a?)))
        .collect();

    let claim_status_pubkeys = tree_nodes
        .iter()
        .map(|tree_node| tree_node.claim_status_pubkey)
        .collect_vec();

    let claim_statuses: HashMap<Pubkey, Account> =
        get_batched_accounts(rpc_client, &claim_status_pubkeys)
            .await?
            .into_iter()
            .filter_map(|(pubkey, a)| Some((pubkey, a?)))
            .collect();

    let elapsed_us = start.elapsed().as_micros();

    if validators_processed {
        // can be helpful for determining mismatch in state between requested and read
        datapoint_info!(
            "tip_router_cli.get_claim_transactions_account_data",
            ("elapsed_us", elapsed_us, i64),
            ("tdas", tda_pubkeys.len(), i64),
            ("tdas_onchain", tdas.len(), i64),
            ("epoch", epoch, i64),
            ("claimants", claimant_pubkeys.len(), i64),
            ("claim_statuses", claim_status_pubkeys.len(), i64),
            ("claimants_onchain", claimants.len(), i64),
            ("claim_statuses_onchain", claim_statuses.len(), i64),
            ("operator", operator_address, String),
            "cluster" => cluster,
        );
    }

    let transactions = build_mev_claim_transactions(
        tip_distribution_program_id,
        priority_fee_distribution_program_id,
        tip_router_program_id,
        merkle_trees,
        tdas,
        claimants,
        claim_statuses,
        micro_lamports,
        payer_pubkey,
        ncn,
        min_claim_amount,
        cluster,
    )?;

    Ok((transactions, validators_processed))
}

/// Anyone can send lamports to a claim status PDA before it is created, leaving a system-owned
/// account with no data. Such an account exists but does not mean the claim was made.
fn is_initialized_claim_status(account: &Account, distribution_program: &Pubkey) -> bool {
    account.owner == *distribution_program && !account.data.is_empty()
}

/// Returns true if the claim status was initialized but its funds were not claimed. Accounts that
/// are not initialized are treated the same as missing ones.
fn is_unprocessed_claim_status(
    account: &Account,
    distribution_program: &Pubkey,
    tip_distribution_program_id: &Pubkey,
    priority_fee_distribution_program_id: &Pubkey,
) -> Result<bool, ClaimMevError> {
    if !is_initialized_claim_status(account, distribution_program) {
        return Ok(false);
    }

    if distribution_program == tip_distribution_program_id {
        let claim_status = TipDistributionClaimStatus::deserialize(&account.data)
            .map_err(|e| ClaimMevError::AnchorError(format!("tip claim status: {e}")))?;
        Ok(!claim_status.is_claimed)
    } else if distribution_program == priority_fee_distribution_program_id {
        PriorityFeeDistributionClaimStatus::deserialize(&account.data)
            .map_err(|e| ClaimMevError::AnchorError(format!("priority fee claim status: {e}")))?;
        Ok(false)
    } else {
        Err(ClaimMevError::UnknownDistributionProgram(
            *distribution_program,
        ))
    }
}

/// `tree_nodes` pairs each node with the distribution program of the tree it belongs to
pub async fn get_unprocessed_claims_for_validators(
    rpc_client: &RpcClient,
    tree_nodes: &[(Pubkey, &TreeNode)],
    tip_distribution_program_id: &Pubkey,
    priority_fee_distribution_program_id: &Pubkey,
) -> Result<Vec<Account>, ClaimMevError> {
    for (distribution_program, _) in tree_nodes {
        if distribution_program != tip_distribution_program_id
            && distribution_program != priority_fee_distribution_program_id
        {
            return Err(ClaimMevError::UnknownDistributionProgram(
                *distribution_program,
            ));
        }
    }

    let claim_status_pubkeys = tree_nodes
        .iter()
        .map(|(_, tree_node)| tree_node.claim_status_pubkey)
        .collect_vec();

    let claim_statuses: HashMap<Pubkey, Account> =
        get_batched_accounts(rpc_client, &claim_status_pubkeys)
            .await?
            .into_iter()
            .filter_map(|(pubkey, a)| Some((pubkey, a?)))
            .collect();

    let mut unprocessed_claim_statuses = Vec::new();
    for (distribution_program, tree_node) in tree_nodes {
        let Some(account) = claim_statuses.get(&tree_node.claim_status_pubkey) else {
            continue;
        };
        if is_unprocessed_claim_status(
            account,
            distribution_program,
            tip_distribution_program_id,
            priority_fee_distribution_program_id,
        )? {
            unprocessed_claim_statuses.push(account.clone());
        }
    }

    Ok(unprocessed_claim_statuses)
}

/// Returns a list of claim transactions for valid, unclaimed MEV tips
/// A valid, unclaimed transaction consists of the following:
/// - there must be lamports to claim for the tip distribution account.
/// - there must be a merkle root.
/// - the claimant (typically a stake account) must exist.
/// - the claimant (typically a stake account) must have a non-zero amount of tips to claim
/// - the claimant must have enough lamports post-claim to be rent-exempt.
///   - note: there aren't any rent exempt accounts on solana mainnet anymore.
/// - it must not have already been claimed.
#[allow(clippy::too_many_arguments)]
fn build_mev_claim_transactions(
    tip_distribution_program_id: Pubkey,
    priority_fee_distribution_program_id: Pubkey,
    tip_router_program_id: Pubkey,
    merkle_trees: &GeneratedMerkleTreeCollection,
    tdas: HashMap<Pubkey, Account>,
    claimants: HashMap<Pubkey, Account>,
    claim_statuses: HashMap<Pubkey, Account>,
    micro_lamports: u64,
    payer_pubkey: Pubkey,
    ncn_address: Pubkey,
    min_claim_amount: u64,
    cluster: &str,
) -> Result<Vec<Transaction>, ClaimMevError> {
    let epoch = merkle_trees.epoch;
    let tip_router_config_address =
        Config::find_program_address(&tip_router_program_id, &ncn_address).0;
    let tip_router_account_payer =
        AccountPayer::find_program_address(&tip_router_program_id, &ncn_address).0;

    let tip_distribution_config =
        Pubkey::find_program_address(&[CONFIG_SEED], &tip_distribution_program_id).0;

    let priority_fee_distribution_config =
        Pubkey::find_program_address(&[CONFIG_SEED], &priority_fee_distribution_program_id).0;

    let mut under_min_amount_claimants = 0;

    let mut instructions = Vec::with_capacity(claimants.len());
    for tree in &merkle_trees.generated_merkle_trees {
        if tree.max_total_claim == 0 {
            continue;
        }

        // if unwrap panics, there's a bug in the merkle tree code because the merkle tree code relies on the state
        // of the chain to claim.
        let distribution_account = tdas
            .get(&tree.distribution_account)
            .expect("merkle tree distribution account should exist in fetched account set");
        if tree.distribution_program.eq(&tip_distribution_program_id) {
            let tda = TipDistributionAccount::deserialize(distribution_account.data.as_slice());
            match tda {
                Ok(tda) => {
                    // can continue here, as there might be tip distribution accounts this account doesn't upload for
                    if tda.merkle_root.is_none()
                        || (tda.merkle_root_upload_authority != tip_router_config_address
                            && tda.merkle_root_upload_authority != OLD_MERKLE_ROOT_UPLOAD_AUTHORITY)
                    {
                        continue;
                    }
                }
                Err(_) => continue,
            }
        } else if tree
            .distribution_program
            .eq(&priority_fee_distribution_program_id)
        {
            let pfda =
                PriorityFeeDistributionAccount::deserialize(distribution_account.data.as_slice());
            match pfda {
                Ok(pfda) => {
                    // can continue here, as there might be tip distribution accounts this account doesn't upload for
                    if pfda.merkle_root.is_none()
                        || (pfda.merkle_root_upload_authority != tip_router_config_address
                            && pfda.merkle_root_upload_authority
                                != OLD_MERKLE_ROOT_UPLOAD_AUTHORITY)
                    {
                        continue;
                    }
                }
                Err(_) => continue,
            }
        } else {
            return Err(ClaimMevError::UnknownDistributionProgram(
                tree.distribution_program,
            ));
        }

        for node in &tree.tree_nodes {
            // doesn't make sense to claim for claimants that don't exist anymore
            // can't claim for something already claimed
            // don't need to claim for claimants that get 0 MEV
            // skip claims below min_claim_amount threshold
            if !claimants.contains_key(&node.claimant)
                || claim_statuses
                    .get(&node.claim_status_pubkey)
                    .is_some_and(|account| {
                        is_initialized_claim_status(account, &tree.distribution_program)
                    })
                || node.amount == 0
                || node.amount < min_claim_amount
            {
                if node.amount == 0 {
                    under_min_amount_claimants += 1;
                }
                continue;
            }

            let mut claim_with_payer_builder = ClaimWithPayerBuilder::new();
            claim_with_payer_builder
                .config(tip_router_config_address)
                .account_payer(tip_router_account_payer)
                .ncn(ncn_address)
                .tip_distribution_account(tree.distribution_account)
                .claim_status(node.claim_status_pubkey)
                .claimant(node.claimant)
                .system_program(system_program::id())
                .proof(
                    node.proof
                        .clone()
                        .expect("claimable merkle tree node should include a proof"),
                )
                .amount(node.amount)
                .bump(node.claim_status_bump)
                .tip_distribution_program(tree.distribution_program);

            if tree.distribution_program.eq(&tip_distribution_program_id) {
                claim_with_payer_builder.tip_distribution_config(tip_distribution_config);
            } else if tree
                .distribution_program
                .eq(&priority_fee_distribution_program_id)
            {
                claim_with_payer_builder.tip_distribution_config(priority_fee_distribution_config);
            } else {
                return Err(ClaimMevError::UnknownDistributionProgram(
                    tree.distribution_program,
                ));
            }
            let claim_with_payer_ix = claim_with_payer_builder.instruction();

            instructions.push(claim_with_payer_ix);
        }
    }

    // TODO (LB): see if we can do >1 claim here
    let transactions: Vec<Transaction> = instructions
        .into_iter()
        .map(|claim_ix| {
            let instructions = priority_fees::configure_instruction(
                claim_ix,
                micro_lamports,
                Some(100_000), // helps get txs into block easier since default is 400k CUs
            );
            Transaction::new_with_payer(&instructions, Some(&payer_pubkey))
        })
        .collect();

    info!("Under min amount claimants: {under_min_amount_claimants}");

    datapoint_info!(
        "tip_router_cli.build_mev_claim_transactions",
        ("distribution_accounts", tdas.len(), i64),
        ("claim_statuses", claim_statuses.len(), i64),
        ("claim_transactions", transactions.len(), i64),
        ("epoch", epoch, i64),
        "cluster" => cluster,
    );

    Ok(transactions)
}

/// heuristic to make sure we have enough funds to cover the rent costs if epoch has many validators
/// If insufficient funds, returns start balance, desired balance, and amount of sol to deposit
async fn is_sufficient_balance(
    payer: &Pubkey,
    rpc_client: &RpcClient,
    instruction_count: u64,
) -> Option<(u64, u64, u64)> {
    let start_balance = rpc_client
        .get_balance(payer)
        .await
        .expect("Failed to get starting balance");
    // most amounts are for 0 lamports. had 1736 non-zero claims out of 164742
    let min_rent_per_claim = rpc_client
        .get_minimum_balance_for_rent_exemption(CLAIM_STATUS_SIZE)
        .await
        .expect("Failed to calculate min rent");
    let desired_balance = instruction_count
        .checked_mul(
            min_rent_per_claim
                .checked_add(DEFAULT_TARGET_LAMPORTS_PER_SIGNATURE)
                .expect("rent plus signature target should fit in u64"),
        )
        .expect("desired claim balance should fit in u64");
    if start_balance < desired_balance {
        let sol_to_deposit = desired_balance
            .checked_sub(start_balance)
            .expect("desired balance should exceed start balance in insufficient branch")
            .checked_add(LAMPORTS_PER_SOL)
            .expect("buffered deposit should fit in u64")
            .checked_sub(1)
            .expect("buffered deposit should be at least one lamport")
            .checked_div(LAMPORTS_PER_SOL)
            .expect("deposit rounding division should succeed"); // rounds up to nearest sol
        Some((start_balance, desired_balance, sol_to_deposit))
    } else {
        None
    }
}

/// Helper function to check if an epoch is in the completed_claim_epochs.txt file
pub async fn is_epoch_completed(
    epoch: u64,
    current_epoch: u64,
    file_path: &PathBuf,
    file_mutex: &Arc<Mutex<()>>,
) -> Result<bool, ClaimMevError> {
    // If we're still on the current epoch, it can't be completed
    let current_claim_epoch =
        current_epoch
            .checked_sub(1)
            .ok_or(ClaimMevError::CompletedEpochsError(
                "Epoch underflow".to_string(),
            ))?;

    if current_claim_epoch == epoch {
        info!("Do not skip the current claim epoch ( {} )", epoch);
        return Ok(false);
    }

    // Acquire the mutex lock before file operations
    let _lock = file_mutex.lock().await;

    // If file doesn't exist, no epochs are completed
    if !file_path.exists() {
        info!("No completed epochs file found - creating empty");
        drop(_lock);
        add_completed_epoch(0, current_epoch, file_path, file_mutex).await?;

        return Ok(false);
    }

    // Open and read file
    let file = File::open(file_path).await.map_err(|e| {
        ClaimMevError::CompletedEpochsError(format!("Failed to open completed epochs file: {}", e))
    })?;

    let mut reader = BufReader::new(file);
    let mut line = String::new();

    // Read lines asynchronously
    while reader.read_line(&mut line).await.map_err(|e| {
        ClaimMevError::CompletedEpochsError(format!("Failed to read line from epochs file: {}", e))
    })? > 0
    {
        // Try to parse the line as a u64 and compare with our epoch
        if let Ok(completed_epoch) = line.trim().parse::<u64>() {
            if completed_epoch == epoch {
                info!("Skipping epoch {} ( already completed )", epoch);
                return Ok(true);
            }
        }

        // Clear the line for the next iteration
        line.clear();
    }

    info!("Epoch {} not found in completed epochs file", epoch);
    Ok(false)
}

/// Helper function to add an epoch to the completed_claim_epochs.txt file
pub async fn add_completed_epoch(
    epoch: u64,
    current_epoch: u64,
    file_path: &PathBuf,
    file_mutex: &Arc<Mutex<()>>,
) -> Result<(), ClaimMevError> {
    // If we're still on the current epoch, it can't be completed
    let current_claim_epoch =
        current_epoch
            .checked_sub(1)
            .ok_or(ClaimMevError::CompletedEpochsError(
                "Epoch underflow".to_string(),
            ))?;

    if current_claim_epoch == epoch {
        info!("Do not write file for current epoch ( {} )", epoch);
        return Ok(());
    }

    // Acquire the mutex lock before file operations
    let _lock = file_mutex.lock().await;

    // Create or open file in append mode
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(file_path)
        .await
        .map_err(|e| {
            ClaimMevError::CompletedEpochsError(format!(
                "Failed to open epochs file for writing: {}",
                e
            ))
        })?;

    // Write epoch followed by newline
    file.write_all(format!("{}\n", epoch).as_bytes())
        .await
        .map_err(|e| {
            ClaimMevError::CompletedEpochsError(format!("Failed to write epoch to file: {}", e))
        })?;

    info!(
        "Epoch {} added to completed epochs file ( {} )",
        epoch,
        file_path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use jito_tip_distribution_sdk::{MerkleRoot, TipDistributionAccount};
    use jito_tip_router_core::config::Config;
    use meta_merkle_tree::generated_merkle_tree::{
        GeneratedMerkleTree, GeneratedMerkleTreeCollection, TreeNode,
    };
    use solana_sdk::hash::Hash;

    use super::*;

    /// Serialize a TipDistributionAccount with its 8-byte discriminator prefix,
    /// padded to the expected on-chain account size.
    fn serialize_tda(tda: &TipDistributionAccount) -> Vec<u8> {
        let mut data = TipDistributionAccount::DISCRIMINATOR.to_vec();
        data.extend_from_slice(&borsh::to_vec(tda).unwrap());
        data.resize(jito_tip_distribution_sdk::TIP_DISTRIBUTION_SIZE, 0);
        data
    }

    /// Build a minimal test fixture for `build_mev_claim_transactions`.
    ///
    /// Returns (merkle_trees, tdas, claimants, claim_statuses, tip_distribution_program_id,
    ///          priority_fee_distribution_program_id, tip_router_program_id, ncn, payer)
    fn setup_test_fixture(
        tree_nodes: Vec<TreeNode>,
        max_total_claim: u64,
    ) -> (
        GeneratedMerkleTreeCollection,
        HashMap<Pubkey, Account>,
        HashMap<Pubkey, Account>,
        HashMap<Pubkey, Account>,
        Pubkey,
        Pubkey,
        Pubkey,
        Pubkey,
        Pubkey,
    ) {
        let tip_distribution_program_id = jito_tip_distribution_sdk::id();
        let priority_fee_distribution_program_id = jito_priority_fee_distribution_sdk::id();
        let tip_router_program_id = Pubkey::new_unique();
        let ncn = Pubkey::new_unique();
        let payer = Pubkey::new_unique();
        let distribution_account_pubkey = Pubkey::new_unique();

        let tip_router_config_address =
            Config::find_program_address(&tip_router_program_id, &ncn).0;

        let tda = TipDistributionAccount {
            validator_vote_account: Pubkey::new_unique(),
            merkle_root_upload_authority: tip_router_config_address,
            merkle_root: Some(MerkleRoot {
                root: [1u8; 32],
                max_total_claim,
                max_num_nodes: tree_nodes.len() as u64,
                total_funds_claimed: 0,
                num_nodes_claimed: 0,
            }),
            epoch_created_at: 100,
            validator_commission_bps: 0,
            expires_at: 200,
            bump: 0,
        };

        let tda_data = serialize_tda(&tda);
        let tda_account = Account {
            lamports: 1_000_000,
            data: tda_data,
            owner: tip_distribution_program_id,
            executable: false,
            rent_epoch: 0,
        };

        let mut tdas = HashMap::new();
        tdas.insert(distribution_account_pubkey, tda_account);

        let mut claimants = HashMap::new();
        for node in &tree_nodes {
            claimants.insert(
                node.claimant,
                Account {
                    lamports: 1_000_000,
                    data: vec![],
                    owner: Pubkey::new_unique(),
                    executable: false,
                    rent_epoch: 0,
                },
            );
        }

        let tree = GeneratedMerkleTree {
            distribution_program: tip_distribution_program_id,
            distribution_account: distribution_account_pubkey,
            merkle_root_upload_authority: tip_router_config_address,
            merkle_root: Hash::new_unique(),
            tree_nodes,
            max_total_claim,
            max_num_nodes: 0,
        };

        let merkle_trees = GeneratedMerkleTreeCollection {
            generated_merkle_trees: vec![tree],
            bank_hash: "test".to_string(),
            epoch: 100,
            slot: 1000,
        };

        let claim_statuses = HashMap::new();

        (
            merkle_trees,
            tdas,
            claimants,
            claim_statuses,
            tip_distribution_program_id,
            priority_fee_distribution_program_id,
            tip_router_program_id,
            ncn,
            payer,
        )
    }

    fn make_tree_node(amount: u64) -> TreeNode {
        TreeNode {
            claimant: Pubkey::new_unique(),
            claim_status_pubkey: Pubkey::new_unique(),
            claim_status_bump: 0,
            staker_pubkey: Pubkey::new_unique(),
            withdrawer_pubkey: Pubkey::new_unique(),
            amount,
            proof: Some(vec![]),
        }
    }

    #[test]
    fn test_min_claim_amount_filters_small_claims() {
        let nodes = vec![
            make_tree_node(10_000), // above threshold
            make_tree_node(3_000),  // below threshold
            make_tree_node(5_000),  // at threshold
            make_tree_node(1_000),  // below threshold
        ];
        let total = nodes.iter().map(|n| n.amount).sum();

        let (
            merkle_trees,
            tdas,
            claimants,
            claim_statuses,
            tip_dist_id,
            pf_dist_id,
            router_id,
            ncn,
            payer,
        ) = setup_test_fixture(nodes, total);

        let txs = build_mev_claim_transactions(
            tip_dist_id,
            pf_dist_id,
            router_id,
            &merkle_trees,
            tdas,
            claimants,
            claim_statuses,
            0,
            payer,
            ncn,
            5_000, // min_claim_amount
            "test",
        )
        .unwrap();

        // Only 10_000 and 5_000 should pass (3_000 and 1_000 are below threshold)
        assert_eq!(txs.len(), 2);
    }

    #[test]
    fn test_min_claim_amount_zero_allows_all() {
        let nodes = vec![
            make_tree_node(100),
            make_tree_node(1),
            make_tree_node(50_000),
        ];
        let total = nodes.iter().map(|n| n.amount).sum();

        let (
            merkle_trees,
            tdas,
            claimants,
            claim_statuses,
            tip_dist_id,
            pf_dist_id,
            router_id,
            ncn,
            payer,
        ) = setup_test_fixture(nodes, total);

        let txs = build_mev_claim_transactions(
            tip_dist_id,
            pf_dist_id,
            router_id,
            &merkle_trees,
            tdas,
            claimants,
            claim_statuses,
            0,
            payer,
            ncn,
            0, // no minimum
            "test",
        )
        .unwrap();

        assert_eq!(txs.len(), 3);
    }

    #[test]
    fn test_zero_amount_claims_are_skipped() {
        let nodes = vec![
            make_tree_node(10_000),
            make_tree_node(0), // zero amount
        ];
        let total = 10_000;

        let (
            merkle_trees,
            tdas,
            claimants,
            claim_statuses,
            tip_dist_id,
            pf_dist_id,
            router_id,
            ncn,
            payer,
        ) = setup_test_fixture(nodes, total);

        let txs = build_mev_claim_transactions(
            tip_dist_id,
            pf_dist_id,
            router_id,
            &merkle_trees,
            tdas,
            claimants,
            claim_statuses,
            0,
            payer,
            ncn,
            0,
            "test",
        )
        .unwrap();

        assert_eq!(txs.len(), 1);
    }

    #[test]
    fn test_already_claimed_are_skipped() {
        let nodes = vec![make_tree_node(10_000), make_tree_node(20_000)];
        let total = nodes.iter().map(|n| n.amount).sum();

        let (
            merkle_trees,
            tdas,
            claimants,
            mut claim_statuses,
            tip_dist_id,
            pf_dist_id,
            router_id,
            ncn,
            payer,
        ) = setup_test_fixture(nodes, total);

        // Mark the first node as already claimed
        let first_claim_status =
            merkle_trees.generated_merkle_trees[0].tree_nodes[0].claim_status_pubkey;
        claim_statuses.insert(first_claim_status, tip_claim_status_account(true));

        let txs = build_mev_claim_transactions(
            tip_dist_id,
            pf_dist_id,
            router_id,
            &merkle_trees,
            tdas,
            claimants,
            claim_statuses,
            0,
            payer,
            ncn,
            0,
            "test",
        )
        .unwrap();

        assert_eq!(txs.len(), 1);
    }

    fn tip_claim_status_account(is_claimed: bool) -> Account {
        let mut data = TipDistributionClaimStatus::DISCRIMINATOR.to_vec();
        data.extend_from_slice(
            &borsh::to_vec(&TipDistributionClaimStatus {
                is_claimed,
                claimant: Pubkey::new_unique(),
                claim_status_payer: Pubkey::new_unique(),
                slot_claimed_at: 1,
                amount: 10_000,
                expires_at: 200,
                bump: 0,
            })
            .unwrap(),
        );
        data.resize(CLAIM_STATUS_SIZE, 0);
        Account {
            lamports: 1_000_000,
            data,
            owner: jito_tip_distribution_sdk::id(),
            executable: false,
            rent_epoch: 0,
        }
    }

    fn priority_fee_claim_status_account() -> Account {
        let mut data = PriorityFeeDistributionClaimStatus::DISCRIMINATOR.to_vec();
        data.extend_from_slice(
            &borsh::to_vec(&PriorityFeeDistributionClaimStatus {
                claim_status_payer: Pubkey::new_unique(),
                expires_at: 200,
            })
            .unwrap(),
        );
        Account {
            lamports: 1_000_000,
            data,
            owner: jito_priority_fee_distribution_sdk::id(),
            executable: false,
            rent_epoch: 0,
        }
    }

    #[test]
    fn test_prefunded_claim_status_is_still_claimed() {
        let nodes = vec![make_tree_node(10_000), make_tree_node(20_000)];
        let total = nodes.iter().map(|n| n.amount).sum();

        let (
            merkle_trees,
            tdas,
            claimants,
            mut claim_statuses,
            tip_dist_id,
            pf_dist_id,
            router_id,
            ncn,
            payer,
        ) = setup_test_fixture(nodes, total);

        let first_claim_status =
            merkle_trees.generated_merkle_trees[0].tree_nodes[0].claim_status_pubkey;
        claim_statuses.insert(
            first_claim_status,
            Account::new(1_000_000, 0, &system_program::id()),
        );

        let txs = build_mev_claim_transactions(
            tip_dist_id,
            pf_dist_id,
            router_id,
            &merkle_trees,
            tdas,
            claimants,
            claim_statuses,
            0,
            payer,
            ncn,
            0,
            "test",
        )
        .unwrap();

        assert_eq!(txs.len(), 2);
    }

    #[test]
    fn test_unknown_program_errors_when_building_transactions() {
        let (
            mut merkle_trees,
            tdas,
            claimants,
            claim_statuses,
            tip_dist_id,
            pf_dist_id,
            router_id,
            ncn,
            payer,
        ) = setup_test_fixture(vec![make_tree_node(10_000)], 10_000);
        merkle_trees.generated_merkle_trees[0].distribution_program = Pubkey::new_unique();

        let result = build_mev_claim_transactions(
            tip_dist_id,
            pf_dist_id,
            router_id,
            &merkle_trees,
            tdas,
            claimants,
            claim_statuses,
            0,
            payer,
            ncn,
            0,
            "cluster",
        );

        assert!(matches!(
            result,
            Err(ClaimMevError::UnknownDistributionProgram(_))
        ));
    }

    #[test]
    fn test_is_unprocessed_claim_status() {
        let tip_id = jito_tip_distribution_sdk::id();
        let pf_id = jito_priority_fee_distribution_sdk::id();
        let check = |account: &Account, program: &Pubkey| {
            is_unprocessed_claim_status(account, program, &tip_id, &pf_id)
        };

        // Lamport-only accounts are treated as missing
        let prefunded = Account::new(1_000_000, 0, &system_program::id());
        assert!(!check(&prefunded, &tip_id).unwrap());
        assert!(!check(&prefunded, &pf_id).unwrap());

        assert!(check(&tip_claim_status_account(false), &tip_id).unwrap());
        assert!(!check(&tip_claim_status_account(true), &tip_id).unwrap());
        assert!(!check(&priority_fee_claim_status_account(), &pf_id).unwrap());

        // Malformed records return an error instead of panicking
        assert!(check(&Account::new(1_000_000, 4, &tip_id), &tip_id).is_err());
        assert!(check(&Account::new(1_000_000, 4, &pf_id), &pf_id).is_err());
    }

    #[test]
    fn test_missing_claimant_is_skipped() {
        let nodes = vec![make_tree_node(10_000), make_tree_node(20_000)];
        let total = nodes.iter().map(|n| n.amount).sum();

        let (
            merkle_trees,
            tdas,
            mut claimants,
            claim_statuses,
            tip_dist_id,
            pf_dist_id,
            router_id,
            ncn,
            payer,
        ) = setup_test_fixture(nodes, total);

        // Remove the first claimant
        let first_claimant = merkle_trees.generated_merkle_trees[0].tree_nodes[0].claimant;
        claimants.remove(&first_claimant);

        let txs = build_mev_claim_transactions(
            tip_dist_id,
            pf_dist_id,
            router_id,
            &merkle_trees,
            tdas,
            claimants,
            claim_statuses,
            0,
            payer,
            ncn,
            0,
            "test",
        )
        .unwrap();

        assert_eq!(txs.len(), 1);
    }

    #[test]
    fn test_high_min_claim_amount_filters_everything() {
        let nodes = vec![
            make_tree_node(1_000),
            make_tree_node(2_000),
            make_tree_node(3_000),
        ];
        let total = nodes.iter().map(|n| n.amount).sum();

        let (
            merkle_trees,
            tdas,
            claimants,
            claim_statuses,
            tip_dist_id,
            pf_dist_id,
            router_id,
            ncn,
            payer,
        ) = setup_test_fixture(nodes, total);

        let txs = build_mev_claim_transactions(
            tip_dist_id,
            pf_dist_id,
            router_id,
            &merkle_trees,
            tdas,
            claimants,
            claim_statuses,
            0,
            payer,
            ncn,
            100_000, // higher than all claims
            "test",
        )
        .unwrap();

        assert_eq!(txs.len(), 0);
    }

    fn setup_test_fixture_with_authority(
        tree_nodes: Vec<TreeNode>,
        max_total_claim: u64,
        tda_authority: Pubkey,
    ) -> (
        GeneratedMerkleTreeCollection,
        HashMap<Pubkey, Account>,
        HashMap<Pubkey, Account>,
        HashMap<Pubkey, Account>,
        Pubkey,
        Pubkey,
        Pubkey,
        Pubkey,
        Pubkey,
    ) {
        let tip_distribution_program_id = jito_tip_distribution_sdk::id();
        let priority_fee_distribution_program_id = jito_priority_fee_distribution_sdk::id();
        let tip_router_program_id = Pubkey::new_unique();
        let ncn = Pubkey::new_unique();
        let payer = Pubkey::new_unique();
        let distribution_account_pubkey = Pubkey::new_unique();

        let tda = TipDistributionAccount {
            validator_vote_account: Pubkey::new_unique(),
            merkle_root_upload_authority: tda_authority,
            merkle_root: Some(MerkleRoot {
                root: [1u8; 32],
                max_total_claim,
                max_num_nodes: tree_nodes.len() as u64,
                total_funds_claimed: 0,
                num_nodes_claimed: 0,
            }),
            epoch_created_at: 100,
            validator_commission_bps: 0,
            expires_at: 200,
            bump: 0,
        };

        let tda_data = serialize_tda(&tda);
        let tda_account = Account {
            lamports: 1_000_000,
            data: tda_data,
            owner: tip_distribution_program_id,
            executable: false,
            rent_epoch: 0,
        };

        let mut tdas = HashMap::new();
        tdas.insert(distribution_account_pubkey, tda_account);

        let mut claimants = HashMap::new();
        for node in &tree_nodes {
            claimants.insert(
                node.claimant,
                Account {
                    lamports: 1_000_000,
                    data: vec![],
                    owner: Pubkey::new_unique(),
                    executable: false,
                    rent_epoch: 0,
                },
            );
        }

        let tree = GeneratedMerkleTree {
            distribution_program: tip_distribution_program_id,
            distribution_account: distribution_account_pubkey,
            merkle_root_upload_authority: tda_authority,
            merkle_root: Hash::new_unique(),
            tree_nodes,
            max_total_claim,
            max_num_nodes: 0,
        };

        let merkle_trees = GeneratedMerkleTreeCollection {
            generated_merkle_trees: vec![tree],
            bank_hash: "test".to_string(),
            epoch: 100,
            slot: 1000,
        };

        (
            merkle_trees,
            tdas,
            claimants,
            HashMap::new(),
            tip_distribution_program_id,
            priority_fee_distribution_program_id,
            tip_router_program_id,
            ncn,
            payer,
        )
    }

    #[test]
    fn test_old_authority_builds_claim_transactions() {
        let nodes = vec![make_tree_node(10_000), make_tree_node(20_000)];
        let total = nodes.iter().map(|n| n.amount).sum();

        let (
            merkle_trees,
            tdas,
            claimants,
            claim_statuses,
            tip_dist_id,
            pf_dist_id,
            router_id,
            ncn,
            payer,
        ) = setup_test_fixture_with_authority(nodes, total, OLD_MERKLE_ROOT_UPLOAD_AUTHORITY);

        let txs = build_mev_claim_transactions(
            tip_dist_id,
            pf_dist_id,
            router_id,
            &merkle_trees,
            tdas,
            claimants,
            claim_statuses,
            0,
            payer,
            ncn,
            0,
            "test",
        )
        .unwrap();

        assert_eq!(txs.len(), 2);
    }

    #[test]
    fn test_unknown_authority_skips_all() {
        let nodes = vec![make_tree_node(10_000), make_tree_node(20_000)];
        let total = nodes.iter().map(|n| n.amount).sum();

        let (
            merkle_trees,
            tdas,
            claimants,
            claim_statuses,
            tip_dist_id,
            pf_dist_id,
            router_id,
            ncn,
            payer,
        ) = setup_test_fixture_with_authority(nodes, total, Pubkey::new_unique());

        let txs = build_mev_claim_transactions(
            tip_dist_id,
            pf_dist_id,
            router_id,
            &merkle_trees,
            tdas,
            claimants,
            claim_statuses,
            0,
            payer,
            ncn,
            0,
            "test",
        )
        .unwrap();

        assert_eq!(txs.len(), 0);
    }
}
