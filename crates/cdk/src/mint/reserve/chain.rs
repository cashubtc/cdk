//! Bitcoin Core chain reads and descriptor-wallet signing for a reserve.

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use bitcoin::absolute::LockTime;
use bitcoin::hashes::Hash;
use bitcoin::opcodes::all::{OP_CHECKSIG, OP_CSV, OP_VERIFY};
use bitcoin::psbt::Psbt;
use bitcoin::script::Builder;
use bitcoin::secp256k1::{Message, Secp256k1, XOnlyPublicKey};
use bitcoin::sighash::{Prevouts, SighashCache, TapSighashType};
use bitcoin::taproot::{LeafVersion, Signature, TapLeafHash, TaprootBuilder, TaprootSpendInfo};
use bitcoin::transaction::Version;
use bitcoin::{Address, Amount, BlockHash, ScriptBuf, Sequence, Transaction, TxIn, TxOut, Witness};
use bitcoincore_rpc::jsonrpc::{self, simple_http::SimpleHttpTransport};
use bitcoincore_rpc::{Client, RpcApi};
use cdk_common::nutxx::Delegate;

use super::{invalid, Anchor, ReserveEnrollment, ReserveRole};
use crate::Error;

#[derive(Debug, Clone)]
pub(crate) struct Policy {
    pub script: ScriptBuf,
    spend: TaprootSpendInfo,
    leaves: Vec<ScriptBuf>,
}

impl Policy {
    pub fn new(enrollment: &ReserveEnrollment) -> Result<Self, Error> {
        let mut keys = std::collections::HashSet::from([enrollment.internal_key]);
        let mut leaves = Vec::new();
        let mut previous = 0;
        for nominee in &enrollment.delegates {
            let key: XOnlyPublicKey = nominee
                .pubkey
                .parse()
                .map_err(|_| invalid("Invalid reserve leaf key"))?;
            if key.to_string() != nominee.pubkey || !keys.insert(key) || nominee.delay <= previous {
                return Err(invalid(
                    "Reserve keys must be distinct and delays must increase",
                ));
            }
            previous = nominee.delay;
            // and_v(v:older(delay),pk(key)) in a Core descriptor.
            leaves.push(
                Builder::new()
                    .push_int(i64::from(nominee.delay))
                    .push_opcode(OP_CSV)
                    .push_opcode(OP_VERIFY)
                    .push_x_only_key(&key)
                    .push_opcode(OP_CHECKSIG)
                    .into_script(),
            );
        }
        // Split each subtree in declaration order to get a balanced, reproducible
        // DFS tree. All participants derive the same script and control blocks.
        fn add_tree(
            mut tree: TaprootBuilder,
            leaves: &[ScriptBuf],
            depth: u8,
        ) -> Result<TaprootBuilder, Error> {
            match leaves {
                [] => Err(invalid("Reserve requires at least one nominee")),
                [leaf] => tree
                    .add_leaf(depth, leaf.clone())
                    .map_err(|_| invalid("Invalid Taproot leaf")),
                _ => {
                    let (left, right) = leaves.split_at(leaves.len() / 2);
                    tree = add_tree(tree, left, depth + 1)?;
                    add_tree(tree, right, depth + 1)
                }
            }
        }
        let spend = add_tree(TaprootBuilder::new(), &leaves, 0)?
            .finalize(&Secp256k1::verification_only(), enrollment.internal_key)
            .map_err(|_| invalid("Incomplete reserve tree"))?;
        Ok(Self {
            script: ScriptBuf::new_p2tr_tweaked(spend.output_key()),
            spend,
            leaves,
        })
    }

    fn spend_input(
        &self,
        enrollment: &ReserveEnrollment,
        prevout: TxOut,
    ) -> Result<bitcoin::psbt::Input, Error> {
        let mut input = bitcoin::psbt::Input {
            witness_utxo: Some(prevout),
            tap_internal_key: Some(self.spend.internal_key()),
            tap_merkle_root: self.spend.merkle_root(),
            ..Default::default()
        };
        if let ReserveRole::Delegate { mint_url, .. } = &enrollment.role {
            let (index, _) = nominee(&enrollment.delegates, mint_url)?;
            let leaf = (self.leaves[index].clone(), LeafVersion::TapScript);
            let control = self
                .spend
                .control_block(&leaf)
                .ok_or_else(|| invalid("Missing reserve control block"))?;
            input.tap_scripts.insert(control, leaf);
        }
        Ok(input)
    }
}

pub(super) fn nominee<'a>(
    delegates: &'a [Delegate],
    url: &cdk_common::mint_url::MintUrl,
) -> Result<(usize, &'a Delegate), Error> {
    delegates
        .iter()
        .enumerate()
        .find(|(_, delegate)| &delegate.mint_url == url)
        .ok_or_else(|| invalid("Reserve wallet does not match an enrolled nominee"))
}

#[derive(Clone)]
pub(super) struct Core {
    pub(super) node: Arc<Client>,
    url: url::Url,
    username: String,
    password: String,
    pub(super) confirmations: u32,
}

impl Core {
    pub(super) fn new(
        url: url::Url,
        username: String,
        password: String,
        confirmations: u32,
    ) -> Result<Self, Error> {
        if confirmations == 0 {
            return Err(invalid("Bitcoin confirmation depth must be positive"));
        }
        let node = Arc::new(Self::client(&url, &username, &password)?);
        Ok(Self {
            node,
            url,
            username,
            password,
            confirmations,
        })
    }

    pub(super) fn wallet(&self, wallet: &str) -> Result<Client, Error> {
        let mut url = self.url.clone();
        url.path_segments_mut()
            .map_err(|_| invalid("Invalid Bitcoin RPC URL"))?
            .pop_if_empty()
            .push("wallet")
            .push(wallet);
        Self::client(&url, &self.username, &self.password)
    }

    fn client(url: &url::Url, username: &str, password: &str) -> Result<Client, Error> {
        let transport = SimpleHttpTransport::builder()
            .url(url.as_str())
            .map_err(|_| invalid("Invalid Bitcoin RPC endpoint"))?
            .auth(username, Some(password))
            .timeout(Duration::from_secs(3))
            .build();
        Ok(Client::from_jsonrpc(jsonrpc::Client::with_transport(
            transport,
        )))
    }

    pub(super) fn funding(
        &self,
        enrollment: &ReserveEnrollment,
        policy: &Policy,
    ) -> Result<Anchor, Error> {
        let info = self.tip(enrollment.network)?;
        let outpoint = enrollment.funding;
        let output = self
            .node
            .get_tx_out(&outpoint.txid, outpoint.vout, Some(false))
            .map_err(rpc_error)?
            .filter(|output| {
                output.confirmations >= self.confirmations
                    && (!output.coinbase || output.confirmations > 100)
            })
            .ok_or_else(|| invalid("Funding outpoint must be confirmed, mature and unspent"))?;
        let script = output
            .script_pub_key
            .script()
            .map_err(|_| invalid("Invalid reserve output script"))?;
        if script != policy.script {
            return Err(invalid(
                "Funding output does not match the enrolled Taproot policy",
            ));
        }
        let height = info
            .blocks
            .checked_add(1)
            .and_then(|blocks| blocks.checked_sub(u64::from(output.confirmations)))
            .ok_or_else(|| invalid("Inconsistent reserve confirmation height"))?;
        let hash = self.node.get_block_hash(height).map_err(rpc_error)?;
        if self.node.get_best_block_hash().map_err(rpc_error)? != output.bestblock
            || info.best_block_hash != output.bestblock
        {
            return Err(invalid("Bitcoin tip changed during reserve enrollment"));
        }
        Ok(Anchor {
            outpoint,
            height,
            hash,
            value: output.value,
        })
    }

    pub(super) fn signed_spend(
        &self,
        enrollment: &ReserveEnrollment,
        policy: &Policy,
        anchor: &Anchor,
    ) -> Result<Transaction, Error> {
        let (sequence, destination) = match &enrollment.role {
            ReserveRole::Primary => (Sequence::MAX, policy.script.clone()),
            ReserveRole::Delegate {
                mint_url,
                destination,
            } => {
                let (_, nominee) = nominee(&enrollment.delegates, mint_url)?;
                let address = Address::from_str(destination)
                    .and_then(|address| address.require_network(enrollment.network))
                    .map_err(|_| invalid("Invalid reserve claim destination"))?;
                if !self
                    .wallet(&enrollment.wallet)?
                    .get_address_info(&address)
                    .map_err(rpc_error)?
                    .is_mine
                    .unwrap_or(false)
                {
                    return Err(invalid(
                        "Reserve claim destination must belong to the enrolled wallet",
                    ));
                }
                (
                    Sequence::from_height(nominee.delay),
                    address.script_pubkey(),
                )
            }
        };
        if matches!(enrollment.role, ReserveRole::Delegate { .. }) && destination == policy.script {
            return Err(invalid("Claim must pay a separate wallet output"));
        }
        let previous = TxOut {
            value: anchor.value,
            script_pubkey: policy.script.clone(),
        };
        let input = policy.spend_input(enrollment, previous)?;
        let mut tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: anchor.outpoint,
                script_sig: ScriptBuf::new(),
                sequence,
                witness: Witness::new(),
            }],
            output: vec![TxOut {
                value: anchor.value,
                script_pubkey: destination,
            }],
        };
        // Estimate using the exact witness structure and the longest Schnorr signature.
        tx.input[0].witness.push([0; 65]);
        for (control, (leaf, _)) in &input.tap_scripts {
            tx.input[0].witness.push(leaf.as_bytes());
            tx.input[0].witness.push(control.serialize());
        }
        let estimate = self.node.estimate_smart_fee(2, None).map_err(rpc_error)?;
        let mempool = self.node.get_mempool_info().map_err(rpc_error)?;
        let rate = estimate
            .fee_rate
            .unwrap_or_default()
            .max(mempool.mempool_min_fee);
        let fee = Amount::from_sat(
            rate.to_sat()
                .checked_mul(tx.vsize() as u64)
                .ok_or_else(|| invalid("Reserve fee is out of range"))?
                .div_ceil(1000),
        );
        tx.input[0].witness.clear();
        let output = &mut tx.output[0];
        output.value = output
            .value
            .checked_sub(fee)
            .filter(|value| *value >= output.script_pubkey.minimal_non_dust())
            .ok_or_else(|| invalid("Reserve cannot cover the transaction fee"))?;
        let mut psbt =
            Psbt::from_unsigned_tx(tx.clone()).map_err(|_| invalid("Invalid reserve PSBT"))?;
        psbt.inputs[0] = input;
        let processed = self
            .wallet(&enrollment.wallet)?
            .wallet_process_psbt(&psbt.to_string(), Some(true), None, None)
            .map_err(rpc_error)?;
        let signed =
            Psbt::from_str(&processed.psbt).map_err(|_| invalid("Invalid signed reserve PSBT"))?;
        if !processed.complete || signed.unsigned_tx != tx {
            return Err(invalid(
                "Reserve wallet did not sign the agreed transaction",
            ));
        }
        let tx = signed
            .extract_tx()
            .map_err(|_| invalid("Could not finalize reserve spend"))?;
        let witness = &tx.input[0].witness;
        let previous = [TxOut {
            value: anchor.value,
            script_pubkey: policy.script.clone(),
        }];
        let prevouts = Prevouts::All(&previous);
        let mut cache = SighashCache::new(&tx);
        let signature = witness
            .iter()
            .next()
            .and_then(|bytes| Signature::from_slice(bytes).ok())
            .filter(|signature| {
                matches!(
                    signature.sighash_type,
                    TapSighashType::Default | TapSighashType::All
                )
            })
            .ok_or_else(|| invalid("Expected a signature committing to the reserve spend"))?;
        let (digest, key) = match &enrollment.role {
            ReserveRole::Primary if witness.len() == 1 => (
                cache.taproot_key_spend_signature_hash(0, &prevouts, signature.sighash_type),
                policy.spend.output_key().to_x_only_public_key(),
            ),
            ReserveRole::Delegate { mint_url, .. } if witness.len() == 3 => {
                let (index, delegate) = nominee(&enrollment.delegates, mint_url)?;
                let leaf = &policy.leaves[index];
                let control = policy
                    .spend
                    .control_block(&(leaf.clone(), LeafVersion::TapScript))
                    .ok_or_else(|| invalid("Missing reserve control block"))?;
                if witness.iter().nth(1) != Some(leaf.as_bytes())
                    || witness.iter().nth(2) != Some(control.serialize().as_slice())
                {
                    return Err(invalid("Reserve wallet used a different Taproot leaf"));
                }
                (
                    cache.taproot_script_spend_signature_hash(
                        0,
                        &prevouts,
                        TapLeafHash::from_script(leaf, LeafVersion::TapScript),
                        signature.sighash_type,
                    ),
                    delegate
                        .pubkey
                        .parse()
                        .map_err(|_| invalid("Invalid reserve leaf key"))?,
                )
            }
            _ => return Err(invalid("Reserve wallet used a different spending path")),
        };
        let digest = digest.map_err(|_| invalid("Invalid reserve signature digest"))?;
        Secp256k1::verification_only()
            .verify_schnorr(
                &signature.signature,
                &Message::from_digest(digest.to_byte_array()),
                &key,
            )
            .map_err(|_| invalid("Reserve wallet signature does not match the agreed policy"))?;
        Ok(tx)
    }

    pub(super) fn is_active(&self, height: u64, hash: BlockHash) -> Result<bool, Error> {
        let header = self.node.get_block_header_info(&hash).map_err(rpc_error)?;
        Ok(header.confirmations > 0 && header.height as u64 == height)
    }
}

pub(super) fn rpc_error(error: bitcoincore_rpc::Error) -> Error {
    // Core RPC credentials and descriptor wallet names stay local.
    tracing::debug!(%error, "Reserve Bitcoin RPC request failed");
    invalid("Reserve Bitcoin RPC request failed")
}

impl Core {
    pub(super) fn tip(
        &self,
        network: bitcoin::Network,
    ) -> Result<bitcoincore_rpc::json::GetBlockchainInfoResult, Error> {
        let info = self.node.get_blockchain_info().map_err(rpc_error)?;
        if info.chain != network || info.initial_block_download || info.headers > info.blocks {
            return Err(invalid(
                "Bitcoin Core is not ready on the enrolled reserve network",
            ));
        }
        Ok(info)
    }

    pub(super) fn verify_hints(
        &self,
        enrollment: &ReserveEnrollment,
        hints: &cdk_common::nutxx::Reserve,
    ) -> Result<(), Error> {
        if let Some(address) = &hints.address {
            if enrollment.address()?.to_string() != *address {
                return Err(invalid(
                    "Reserve address differs from the announced address",
                ));
            }
        }
        if let Some(descriptor) = &hints.descriptor {
            let info = self
                .node
                .get_descriptor_info(descriptor)
                .map_err(rpc_error)?;
            if info.has_private_keys || info.is_range {
                return Err(invalid("Reserve requires a fixed public descriptor"));
            }
            let addresses: Vec<String> = self
                .node
                .call("deriveaddresses", &[info.descriptor.into()])
                .map_err(rpc_error)?;
            if addresses.as_slice() != [enrollment.address()?.to_string()] {
                return Err(invalid(
                    "Reserve descriptor differs from the enrolled policy",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn confirmed_spend(
        &self,
        anchor: &Anchor,
        tip: &bitcoincore_rpc::json::GetBlockchainInfoResult,
        shutdown: &tokio_util::sync::CancellationToken,
    ) -> Result<(Transaction, u64, BlockHash), Error> {
        // Core exposes the UTXO set without a spent-output index. Read blocks
        // only when the tracked output is actually spent, starting at its
        // confirmation height to include a same-block spend.
        for height in anchor.height..=tip.blocks {
            if shutdown.is_cancelled() {
                return Err(invalid("Reserve synchronization stopped"));
            }
            let hash = self.node.get_block_hash(height).map_err(rpc_error)?;
            let block = self.node.get_block(&hash).map_err(rpc_error)?;
            if let Some(spend) = block.txdata.into_iter().find(|tx| {
                tx.input
                    .iter()
                    .any(|input| input.previous_output == anchor.outpoint)
            }) {
                if self.node.get_best_block_hash().map_err(rpc_error)? != tip.best_block_hash {
                    return Err(invalid("Bitcoin tip changed during reserve sync"));
                }
                return Ok((spend, height, hash));
            }
        }
        Err(invalid("Could not locate the confirmed reserve spend"))
    }
}
