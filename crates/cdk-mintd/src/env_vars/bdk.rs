//! BDK environment variables

use std::env;
use std::path::PathBuf;

use crate::config::{Bdk, BdkShrincsConfig};

pub const BDK_MNEMONIC_ENV_VAR: &str = "CDK_MINTD_BDK_MNEMONIC";
pub const BDK_NETWORK_ENV_VAR: &str = "CDK_MINTD_BDK_NETWORK";
pub const BDK_DESCRIPTOR_TYPE_ENV_VAR: &str = "CDK_MINTD_BDK_DESCRIPTOR_TYPE";
pub const BDK_SHRINCS_SIGNING_MODE_ENV_VAR: &str = "CDK_MINTD_BDK_SHRINCS_SIGNING_MODE";
pub const BDK_SHRINCS_TREE_SHAPE_ENV_VAR: &str = "CDK_MINTD_BDK_SHRINCS_TREE_SHAPE";
pub const BDK_SHRINCS_TREE_DEPTH_ENV_VAR: &str = "CDK_MINTD_BDK_SHRINCS_TREE_DEPTH";
pub const BDK_SHRINCS_STATE_DIR_ENV_VAR: &str = "CDK_MINTD_BDK_SHRINCS_STATE_DIR";
pub const BDK_SHRINCS_FALLBACK_ON_EXHAUSTION_ENV_VAR: &str =
    "CDK_MINTD_BDK_SHRINCS_FALLBACK_ON_EXHAUSTION";
pub const BDK_BITCOIND_RPC_HOST_ENV_VAR: &str = "CDK_MINTD_BDK_BITCOIND_RPC_HOST";
pub const BDK_BITCOIND_RPC_PORT_ENV_VAR: &str = "CDK_MINTD_BDK_BITCOIND_RPC_PORT";
pub const BDK_BITCOIND_RPC_USER_ENV_VAR: &str = "CDK_MINTD_BDK_BITCOIND_RPC_USER";
pub const BDK_BITCOIND_RPC_PASSWORD_ENV_VAR: &str = "CDK_MINTD_BDK_BITCOIND_RPC_PASSWORD";
pub const BDK_WALLET_RESCAN_FROM_HEIGHT_ENV_VAR: &str = "CDK_MINTD_BDK_WALLET_RESCAN_FROM_HEIGHT";
pub const BDK_CHAIN_SOURCE_TYPE_ENV_VAR: &str = "CDK_MINTD_BDK_CHAIN_SOURCE_TYPE";
pub const BDK_ESPLORA_URL_ENV_VAR: &str = "CDK_MINTD_BDK_ESPLORA_URL";
pub const BDK_ESPLORA_PARALLEL_REQUESTS_ENV_VAR: &str = "CDK_MINTD_BDK_ESPLORA_PARALLEL_REQUESTS";
pub const BDK_ELECTRUM_URL_ENV_VAR: &str = "CDK_MINTD_BDK_ELECTRUM_URL";
pub const BDK_ELECTRUM_BATCH_SIZE_ENV_VAR: &str = "CDK_MINTD_BDK_ELECTRUM_BATCH_SIZE";
pub const BDK_NUM_CONFS_ENV_VAR: &str = "CDK_MINTD_BDK_NUM_CONFS";
pub const BDK_FEE_PERCENT_ENV_VAR: &str = "CDK_MINTD_BDK_FEE_PERCENT";
pub const BDK_RESERVE_FEE_MIN_ENV_VAR: &str = "CDK_MINTD_BDK_RESERVE_FEE_MIN";
pub const BDK_MIN_RECEIVE_AMOUNT_SAT_ENV_VAR: &str = "CDK_MINTD_BDK_MIN_RECEIVE_AMOUNT_SAT";
pub const BDK_MIN_SEND_AMOUNT_SAT_ENV_VAR: &str = "CDK_MINTD_BDK_MIN_SEND_AMOUNT_SAT";
pub const BDK_SYNC_INTERVAL_SECS_ENV_VAR: &str = "CDK_MINTD_BDK_SYNC_INTERVAL_SECS";
pub const BDK_TARGET_BLOCK_TIME_SECS_ENV_VAR: &str = "CDK_MINTD_BDK_TARGET_BLOCK_TIME_SECS";
pub const BDK_BATCH_POLL_INTERVAL_SECS_ENV_VAR: &str = "CDK_MINTD_BDK_BATCH_POLL_INTERVAL_SECS";
pub const BDK_BATCH_MAX_BATCH_SIZE_ENV_VAR: &str = "CDK_MINTD_BDK_BATCH_MAX_BATCH_SIZE";
pub const BDK_BATCH_STANDARD_DEADLINE_SECS_ENV_VAR: &str =
    "CDK_MINTD_BDK_BATCH_STANDARD_DEADLINE_SECS";
pub const BDK_BATCH_ECONOMY_DEADLINE_SECS_ENV_VAR: &str =
    "CDK_MINTD_BDK_BATCH_ECONOMY_DEADLINE_SECS";
pub const BDK_FEE_OPTIONS_ENV_VAR: &str = "CDK_MINTD_BDK_FEE_OPTIONS";
pub const BDK_FEE_FALLBACK_SAT_PER_VB_ENV_VAR: &str = "CDK_MINTD_BDK_FEE_FALLBACK_SAT_PER_VB";
pub const BDK_FEE_CACHE_TTL_SECS_ENV_VAR: &str = "CDK_MINTD_BDK_FEE_CACHE_TTL_SECS";
pub const BDK_QUOTE_MAX_INPUT_COUNT_ENV_VAR: &str = "CDK_MINTD_BDK_QUOTE_MAX_INPUT_COUNT";
pub const BDK_QUOTE_FIXED_SAFETY_SAT_ENV_VAR: &str = "CDK_MINTD_BDK_QUOTE_FIXED_SAFETY_SAT";
pub const BDK_QUOTE_SAFETY_MULTIPLIER_ENV_VAR: &str = "CDK_MINTD_BDK_QUOTE_SAFETY_MULTIPLIER";

impl Bdk {
    pub fn from_env(mut self) -> Self {
        if let Ok(mnemonic) = env::var(BDK_MNEMONIC_ENV_VAR) {
            self.mnemonic = Some(mnemonic);
        }

        if let Ok(network) = env::var(BDK_NETWORK_ENV_VAR) {
            self.network = Some(network);
        }

        if let Ok(descriptor_type) = env::var(BDK_DESCRIPTOR_TYPE_ENV_VAR) {
            self.descriptor_type = Some(descriptor_type);
        }

        if let Ok(signing_mode) = env::var(BDK_SHRINCS_SIGNING_MODE_ENV_VAR) {
            self.shrincs
                .get_or_insert_with(BdkShrincsConfig::default)
                .signing_mode = Some(signing_mode);
        }

        if let Ok(tree_shape) = env::var(BDK_SHRINCS_TREE_SHAPE_ENV_VAR) {
            self.shrincs
                .get_or_insert_with(BdkShrincsConfig::default)
                .tree_shape = tree_shape;
        }

        if let Ok(tree_depth) = env::var(BDK_SHRINCS_TREE_DEPTH_ENV_VAR) {
            if let Ok(tree_depth) = tree_depth.parse::<u8>() {
                self.shrincs
                    .get_or_insert_with(BdkShrincsConfig::default)
                    .tree_depth = tree_depth;
            }
        }

        if let Ok(state_dir) = env::var(BDK_SHRINCS_STATE_DIR_ENV_VAR) {
            self.shrincs
                .get_or_insert_with(BdkShrincsConfig::default)
                .state_dir = Some(PathBuf::from(state_dir));
        }

        if let Ok(fallback) = env::var(BDK_SHRINCS_FALLBACK_ON_EXHAUSTION_ENV_VAR) {
            if let Ok(fallback) = fallback.parse::<bool>() {
                self.shrincs
                    .get_or_insert_with(BdkShrincsConfig::default)
                    .fallback_to_stateless_on_exhaustion = fallback;
            }
        }

        if let Ok(bitcoind_rpc_host) = env::var(BDK_BITCOIND_RPC_HOST_ENV_VAR) {
            self.bitcoind_rpc_host = Some(bitcoind_rpc_host);
        }

        if let Ok(bitcoind_rpc_port) = env::var(BDK_BITCOIND_RPC_PORT_ENV_VAR) {
            if let Ok(bitcoind_rpc_port) = bitcoind_rpc_port.parse::<u16>() {
                self.bitcoind_rpc_port = Some(bitcoind_rpc_port);
            }
        }

        if let Ok(bitcoind_rpc_user) = env::var(BDK_BITCOIND_RPC_USER_ENV_VAR) {
            self.bitcoind_rpc_user = Some(bitcoind_rpc_user);
        }

        if let Ok(bitcoind_rpc_password) = env::var(BDK_BITCOIND_RPC_PASSWORD_ENV_VAR) {
            self.bitcoind_rpc_password = Some(bitcoind_rpc_password);
        }

        if let Ok(wallet_rescan_from_height) = env::var(BDK_WALLET_RESCAN_FROM_HEIGHT_ENV_VAR) {
            if let Ok(wallet_rescan_from_height) = wallet_rescan_from_height.parse::<u32>() {
                self.wallet_rescan_from_height = Some(wallet_rescan_from_height);
            }
        }

        if let Ok(chain_source_type) = env::var(BDK_CHAIN_SOURCE_TYPE_ENV_VAR) {
            self.chain_source_type = Some(chain_source_type);
        }

        if let Ok(esplora_url) = env::var(BDK_ESPLORA_URL_ENV_VAR) {
            self.esplora_url = Some(esplora_url);
        }

        if let Ok(esplora_parallel_requests) = env::var(BDK_ESPLORA_PARALLEL_REQUESTS_ENV_VAR) {
            if let Ok(esplora_parallel_requests) = esplora_parallel_requests.parse::<usize>() {
                self.esplora_parallel_requests = esplora_parallel_requests;
            }
        }

        if let Ok(electrum_url) = env::var(BDK_ELECTRUM_URL_ENV_VAR) {
            self.electrum_url = Some(electrum_url);
        }

        if let Ok(electrum_batch_size) = env::var(BDK_ELECTRUM_BATCH_SIZE_ENV_VAR) {
            if let Ok(electrum_batch_size) = electrum_batch_size.parse::<usize>() {
                self.electrum_batch_size = electrum_batch_size;
            }
        }

        if let Ok(num_confs) = env::var(BDK_NUM_CONFS_ENV_VAR) {
            if let Ok(num_confs) = num_confs.parse::<u32>() {
                self.num_confs = num_confs;
            }
        }

        if let Ok(fee_percent) = env::var(BDK_FEE_PERCENT_ENV_VAR) {
            if let Ok(fee_percent) = fee_percent.parse::<f32>() {
                self.fee_percent = fee_percent;
            }
        }

        if let Ok(reserve_fee_min) = env::var(BDK_RESERVE_FEE_MIN_ENV_VAR) {
            if let Ok(reserve_fee_min) = reserve_fee_min.parse::<u64>() {
                self.reserve_fee_min = reserve_fee_min.into();
            }
        }

        if let Ok(min_receive_amount_sat) = env::var(BDK_MIN_RECEIVE_AMOUNT_SAT_ENV_VAR) {
            if let Ok(min_receive_amount_sat) = min_receive_amount_sat.parse::<u64>() {
                self.min_receive_amount_sat = min_receive_amount_sat;
            }
        }

        if let Ok(min_send_amount_sat) = env::var(BDK_MIN_SEND_AMOUNT_SAT_ENV_VAR) {
            if let Ok(min_send_amount_sat) = min_send_amount_sat.parse::<u64>() {
                self.min_send_amount_sat = min_send_amount_sat;
            }
        }

        if let Ok(sync_interval_secs) = env::var(BDK_SYNC_INTERVAL_SECS_ENV_VAR) {
            if let Ok(sync_interval_secs) = sync_interval_secs.parse::<u64>() {
                self.sync_interval_secs = sync_interval_secs;
            }
        }

        if let Ok(target_block_time_secs) = env::var(BDK_TARGET_BLOCK_TIME_SECS_ENV_VAR) {
            if let Ok(target_block_time_secs) = target_block_time_secs.parse::<u64>() {
                self.batch_config.target_block_time_secs = target_block_time_secs;
            }
        }

        if let Ok(poll_interval_secs) = env::var(BDK_BATCH_POLL_INTERVAL_SECS_ENV_VAR) {
            if let Ok(poll_interval_secs) = poll_interval_secs.parse::<u64>() {
                self.batch_config.poll_interval_secs = poll_interval_secs;
            }
        }

        if let Ok(max_batch_size) = env::var(BDK_BATCH_MAX_BATCH_SIZE_ENV_VAR) {
            if let Ok(max_batch_size) = max_batch_size.parse::<usize>() {
                self.batch_config.max_batch_size = max_batch_size;
            }
        }

        if let Ok(standard_deadline_secs) = env::var(BDK_BATCH_STANDARD_DEADLINE_SECS_ENV_VAR) {
            if let Ok(standard_deadline_secs) = standard_deadline_secs.parse::<u64>() {
                self.batch_config.standard_deadline_secs = Some(standard_deadline_secs);
            }
        }

        if let Ok(economy_deadline_secs) = env::var(BDK_BATCH_ECONOMY_DEADLINE_SECS_ENV_VAR) {
            if let Ok(economy_deadline_secs) = economy_deadline_secs.parse::<u64>() {
                self.batch_config.economy_deadline_secs = Some(economy_deadline_secs);
            }
        }

        if let Ok(fee_options) = env::var(BDK_FEE_OPTIONS_ENV_VAR) {
            self.batch_config.fee_options = fee_options
                .split(',')
                .map(|tier| tier.trim().to_string())
                .collect();
        }

        if let Ok(fallback_sat_per_vb) = env::var(BDK_FEE_FALLBACK_SAT_PER_VB_ENV_VAR) {
            if let Ok(fallback_sat_per_vb) = fallback_sat_per_vb.parse::<f64>() {
                self.batch_config.fee_fallback_sat_per_vb = fallback_sat_per_vb;
            }
        }

        if let Ok(cache_ttl_secs) = env::var(BDK_FEE_CACHE_TTL_SECS_ENV_VAR) {
            if let Ok(cache_ttl_secs) = cache_ttl_secs.parse::<u64>() {
                self.batch_config.fee_cache_ttl_secs = cache_ttl_secs;
            }
        }

        if let Ok(max_input_count) = env::var(BDK_QUOTE_MAX_INPUT_COUNT_ENV_VAR) {
            if let Ok(max_input_count) = max_input_count.parse::<usize>() {
                self.batch_config.quote_max_input_count = max_input_count;
            }
        }

        if let Ok(fixed_safety_sat) = env::var(BDK_QUOTE_FIXED_SAFETY_SAT_ENV_VAR) {
            if let Ok(fixed_safety_sat) = fixed_safety_sat.parse::<u64>() {
                self.batch_config.quote_fixed_safety_sat = fixed_safety_sat;
            }
        }

        if let Ok(safety_multiplier) = env::var(BDK_QUOTE_SAFETY_MULTIPLIER_ENV_VAR) {
            if let Ok(safety_multiplier) = safety_multiplier.parse::<f64>() {
                self.batch_config.quote_safety_multiplier = safety_multiplier;
            }
        }

        self
    }
}
