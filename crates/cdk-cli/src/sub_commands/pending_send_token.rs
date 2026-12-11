use anyhow::{bail, Result};
use cdk::wallet::WalletRepository;
use clap::Args;
use uuid::Uuid;

/// Retrieve the token of a pending outgoing send operation by operation ID.
///
/// Useful when a send or NUT-18 payment request created a token but delivery
/// failed (for example, a receiver-locked Nutroot token that the payer cannot
/// reclaim and must redeliver manually).
#[derive(Args, Debug)]
pub struct PendingSendTokenSubCommand {
    /// Operation ID of the pending send
    operation_id: Uuid,
}

/// Look up the pending send token for `operation_id` across all wallets in the
/// repository.
pub async fn find_pending_send_token(
    wallet_repository: &WalletRepository,
    operation_id: Uuid,
) -> Result<Option<String>> {
    for wallet in wallet_repository.get_wallets().await {
        if let Some(token) = wallet.get_pending_send_token(operation_id).await? {
            return Ok(Some(token.to_string()));
        }
    }
    Ok(None)
}

pub async fn pending_send_token(
    wallet_repository: &WalletRepository,
    sub_command_args: &PendingSendTokenSubCommand,
) -> Result<()> {
    match find_pending_send_token(wallet_repository, sub_command_args.operation_id).await? {
        Some(token) => {
            println!("{token}");
            Ok(())
        }
        None => bail!(
            "No pending send token found for operation {}",
            sub_command_args.operation_id
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::sync::Arc;

    use cdk::mint_url::MintUrl;
    use cdk::nuts::CurrencyUnit;
    use cdk::wallet::WalletRepositoryBuilder;
    use cdk::Amount;
    use cdk_common::database::WalletDatabase;
    use cdk_common::wallet::{
        OperationData, SendOperationData, SendSagaState, WalletSaga, WalletSagaState,
    };
    use cdk_sqlite::wallet::memory;

    use super::*;

    #[tokio::test]
    async fn finds_pending_send_token_by_operation_id() {
        let localstore = Arc::new(memory::empty().await.expect("memory store"));
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("mint url");
        localstore
            .add_mint(mint_url.clone(), None)
            .await
            .expect("add mint");

        let operation_id = Uuid::now_v7();
        let proof = cdk::nuts::Proof::new(
            Amount::from(100),
            cdk::nuts::Id::from_str("009a1f293253e41e").expect("keyset id"),
            cdk::secret::Secret::generate(),
            cdk::nuts::SecretKey::generate().public_key(),
        );
        let expected_token =
            cdk::nuts::Token::new(mint_url.clone(), vec![proof], None, CurrencyUnit::Sat)
                .to_string();
        let saga = WalletSaga::new(
            operation_id,
            WalletSagaState::Send(SendSagaState::TokenCreated),
            Amount::from(100),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(100),
                memo: None,
                include_memo: false,
                fee: None,
                metadata: std::collections::HashMap::new(),
                counter_start: None,
                counter_end: None,
                token: Some(expected_token.clone()),
                proofs: None,
            }),
        );
        localstore.add_saga(saga).await.expect("add saga");

        let wallet_repository = WalletRepositoryBuilder::new()
            .localstore(localstore)
            .seed([7u8; 64])
            .build()
            .await
            .expect("wallet repository");
        wallet_repository
            .create_wallet(mint_url, CurrencyUnit::Sat, None)
            .await
            .expect("create wallet");

        let found = find_pending_send_token(&wallet_repository, operation_id)
            .await
            .expect("lookup should succeed");
        assert_eq!(found.as_deref(), Some(expected_token.as_str()));

        let missing = find_pending_send_token(&wallet_repository, Uuid::now_v7())
            .await
            .expect("missing lookup should return Ok(None)");
        assert!(missing.is_none());
    }
}
