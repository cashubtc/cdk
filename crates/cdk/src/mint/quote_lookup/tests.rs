use super::*;

#[test]
fn cursor_uses_a_stable_key_and_scope_until_expiry() {
    let primary = MintQuoteLookup::new(&[1; 32]);
    let replica = MintQuoteLookup::new(&[1; 32]);
    let scope = [2; 32];
    let cursor = primary.encode(&scope, "stored-id", 10).unwrap();
    assert_eq!(replica.decode(&scope, &cursor, 609).unwrap(), "stored-id");
    assert!(matches!(
        replica.decode(&scope, &cursor, 610),
        Err(Error::InvalidMintQuoteLookupCursor)
    ));
    assert!(matches!(
        replica.decode(&[3; 32], &cursor, 10),
        Err(Error::InvalidMintQuoteLookupCursor)
    ));
    let other_mint = MintQuoteLookup::new(&[4; 32]);
    assert!(matches!(
        other_mint.decode(&scope, &cursor, 10),
        Err(Error::InvalidMintQuoteLookupCursor)
    ));
    assert!(matches!(
        replica.decode(&scope, "invalid", 10),
        Err(Error::InvalidMintQuoteLookupCursor)
    ));
}

#[tokio::test]
async fn lookup_admission_releases_a_cancelled_slot() {
    let lookup = std::sync::Arc::new(MintQuoteLookup::new(&[1; 32]));
    let first = lookup.slots.try_acquire().unwrap();
    let task_lookup = lookup.clone();
    let (acquired, wait) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let _slot = task_lookup.slots.try_acquire().unwrap();
        acquired.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    wait.await.unwrap();
    assert!(lookup.slots.try_acquire().is_err());
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(lookup.slots.try_acquire().is_ok());
    drop(first);
}
