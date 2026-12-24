//! SQLite persistence for [`bdk_wallet::PersistedWallet`] built on [`sqlite_thin`].
//!
//! Uses the exact same table and migration schema as `bdk_wallet`'s `rusqlite`
//! feature so existing `bdk_wallet.sqlite` databases remain directly readable
//! and writable without migration.

use std::ops::Deref;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use bdk_wallet::bitcoin::consensus::{Decodable, Encodable};
use bdk_wallet::bitcoin::{
    Amount, BlockHash, Network, OutPoint, Script, ScriptBuf, Transaction, TxOut, Txid,
};
use bdk_wallet::chain::{
    keychain_txout, local_chain, tx_graph, Anchor, BlockId, ConfirmationBlockTime, DescriptorId,
};
use bdk_wallet::miniscript::{Descriptor, DescriptorPublicKey};
use bdk_wallet::{locked_outpoints, ChangeSet, WalletPersister};
use sqlite_thin::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use sqlite_thin::{
    named_params, Connection, OpenFlags, OptionalExtension, Transaction as SqliteTransaction,
};

/// Table tracking applied BDK SQLite schema versions.
const SCHEMAS_TABLE_NAME: &str = "bdk_schemas";

/// Wallet metadata schema name and tables (`bdk_wallet`).
const WALLET_SCHEMA_NAME: &str = "bdk_wallet";
const WALLET_TABLE_NAME: &str = "bdk_wallet";
const WALLET_OUTPOINT_LOCK_TABLE_NAME: &str = "bdk_wallet_locked_outpoints";

/// Local chain schema name and table (`bdk_chain::local_chain`).
const LOCAL_CHAIN_SCHEMA_NAME: &str = "bdk_localchain";
const BLOCKS_TABLE_NAME: &str = "bdk_blocks";

/// Transaction graph schema name and tables (`bdk_chain::tx_graph`).
const TX_GRAPH_SCHEMA_NAME: &str = "bdk_txgraph";
const TXS_TABLE_NAME: &str = "bdk_txs";
const TXOUTS_TABLE_NAME: &str = "bdk_txouts";
const ANCHORS_TABLE_NAME: &str = "bdk_anchors";

/// Keychain indexer schema name and tables (`bdk_chain::keychain_txout`).
const KEYCHAIN_TXOUT_SCHEMA_NAME: &str = "bdk_keychaintxout";
const LAST_REVEALED_TABLE_NAME: &str = "bdk_descriptor_last_revealed";
const DERIVED_SPKS_TABLE_NAME: &str = "bdk_descriptor_derived_spks";

/// SQLite-backed [`WalletPersister`] using [`sqlite_thin::Connection`].
#[derive(Debug)]
pub(crate) struct SqliteWalletPersister {
    conn: Connection,
}

impl SqliteWalletPersister {
    /// Open or create a wallet SQLite database at `path`.
    pub(crate) fn open<P>(path: P) -> sqlite_thin::Result<Self>
    where
        P: AsRef<Path>,
    {
        Ok(Self {
            conn: Connection::open(path)?,
        })
    }

    /// Open a wallet SQLite database at `path` with explicit [`OpenFlags`].
    pub(crate) fn open_with_flags<P>(path: P, flags: OpenFlags) -> sqlite_thin::Result<Self>
    where
        P: AsRef<Path>,
    {
        Ok(Self {
            conn: Connection::open_with_flags(path, flags)?,
        })
    }

    /// Open an in-memory wallet SQLite database for tests.
    #[cfg(test)]
    pub(crate) fn open_in_memory() -> sqlite_thin::Result<Self> {
        Ok(Self {
            conn: Connection::open_in_memory()?,
        })
    }

    /// Load a [`ChangeSet`] from an already-initialized database without modifying it.
    pub(crate) fn load_changeset(&mut self) -> sqlite_thin::Result<ChangeSet> {
        let db_tx = self.conn.transaction()?;
        load_changeset_from_tx(&db_tx)
    }
}

impl Deref for SqliteWalletPersister {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        &self.conn
    }
}

impl WalletPersister for SqliteWalletPersister {
    type Error = sqlite_thin::Error;

    fn initialize(persister: &mut Self) -> Result<ChangeSet, Self::Error> {
        let db_tx = persister.conn.transaction()?;
        init_sqlite_tables(&db_tx)?;
        let changeset = load_changeset_from_tx(&db_tx)?;
        db_tx.commit()?;
        Ok(changeset)
    }

    fn persist(persister: &mut Self, changeset: &ChangeSet) -> Result<(), Self::Error> {
        let db_tx = persister.conn.transaction()?;
        persist_changeset_to_tx(&db_tx, changeset)?;
        db_tx.commit()
    }
}

struct Sql<T>(T);

fn from_sql_error<E>(err: E) -> FromSqlError
where
    E: std::error::Error + Send + Sync + 'static,
{
    FromSqlError::Other(Box::new(err))
}

fn to_sql_error<E>(err: E) -> sqlite_thin::Error
where
    E: std::error::Error + Send + Sync + 'static,
{
    sqlite_thin::Error::ToSqlConversionFailure(Box::new(err))
}

impl FromSql for Sql<Txid> {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        Txid::from_str(value.as_str()?)
            .map(Self)
            .map_err(from_sql_error)
    }
}

impl ToSql for Sql<&Txid> {
    fn to_sql(&self) -> sqlite_thin::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.0.to_string()))
    }
}

impl FromSql for Sql<BlockHash> {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        BlockHash::from_str(value.as_str()?)
            .map(Self)
            .map_err(from_sql_error)
    }
}

impl ToSql for Sql<&BlockHash> {
    fn to_sql(&self) -> sqlite_thin::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.0.to_string()))
    }
}

impl FromSql for Sql<DescriptorId> {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        DescriptorId::from_str(value.as_str()?)
            .map(Self)
            .map_err(from_sql_error)
    }
}

impl ToSql for Sql<&DescriptorId> {
    fn to_sql(&self) -> sqlite_thin::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.0.to_string()))
    }
}

impl FromSql for Sql<Transaction> {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        Transaction::consensus_decode_from_finite_reader(&mut value.as_bytes()?)
            .map(Self)
            .map_err(from_sql_error)
    }
}

impl ToSql for Sql<&Transaction> {
    fn to_sql(&self) -> sqlite_thin::Result<ToSqlOutput<'_>> {
        let mut bytes = Vec::new();
        self.0.consensus_encode(&mut bytes).map_err(to_sql_error)?;
        Ok(ToSqlOutput::from(bytes))
    }
}

impl FromSql for Sql<ScriptBuf> {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        Ok(Self(Script::from_bytes(value.as_bytes()?).to_owned()))
    }
}

impl ToSql for Sql<&ScriptBuf> {
    fn to_sql(&self) -> sqlite_thin::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.0.as_bytes()))
    }
}

impl FromSql for Sql<Amount> {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let sats = u64::try_from(value.as_i64()?).map_err(from_sql_error)?;
        Ok(Self(Amount::from_sat(sats)))
    }
}

impl ToSql for Sql<&Amount> {
    fn to_sql(&self) -> sqlite_thin::Result<ToSqlOutput<'_>> {
        let amount = i64::try_from(self.0.to_sat()).map_err(to_sql_error)?;
        Ok(ToSqlOutput::from(amount))
    }
}

impl FromSql for Sql<Descriptor<DescriptorPublicKey>> {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        Descriptor::from_str(value.as_str()?)
            .map(Self)
            .map_err(from_sql_error)
    }
}

impl ToSql for Sql<&Descriptor<DescriptorPublicKey>> {
    fn to_sql(&self) -> sqlite_thin::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.0.to_string()))
    }
}

impl FromSql for Sql<Network> {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        Network::from_str(value.as_str()?)
            .map(Self)
            .map_err(from_sql_error)
    }
}

impl ToSql for Sql<&Network> {
    fn to_sql(&self) -> sqlite_thin::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.0.to_string()))
    }
}

fn init_schemas_table(db_tx: &SqliteTransaction<'_>) -> sqlite_thin::Result<()> {
    let sql = format!(
        "CREATE TABLE IF NOT EXISTS {SCHEMAS_TABLE_NAME}( name TEXT PRIMARY KEY NOT NULL, version INTEGER NOT NULL ) STRICT"
    );
    db_tx.execute(&sql, [])?;
    Ok(())
}

fn schema_version(
    db_tx: &SqliteTransaction<'_>,
    schema_name: &str,
) -> sqlite_thin::Result<Option<u32>> {
    let sql = format!("SELECT version FROM {SCHEMAS_TABLE_NAME} WHERE name=:name");
    db_tx
        .query_row(&sql, named_params! { ":name": schema_name }, |row| {
            row.get::<_, u32>("version")
        })
        .optional()
}

fn set_schema_version(
    db_tx: &SqliteTransaction<'_>,
    schema_name: &str,
    schema_version: u32,
) -> sqlite_thin::Result<()> {
    let sql = format!("REPLACE INTO {SCHEMAS_TABLE_NAME}(name, version) VALUES(:name, :version)");
    db_tx.execute(
        &sql,
        named_params! { ":name": schema_name, ":version": schema_version },
    )?;
    Ok(())
}

fn migrate_schema(
    db_tx: &SqliteTransaction<'_>,
    schema_name: &str,
    versioned_scripts: &[&str],
) -> sqlite_thin::Result<()> {
    init_schemas_table(db_tx)?;
    let current_version = schema_version(db_tx, schema_name)?;
    let exec_from = current_version.map_or(0_usize, |v| v as usize + 1);
    let scripts_to_exec = versioned_scripts.iter().enumerate().skip(exec_from);
    for (version, script) in scripts_to_exec {
        set_schema_version(db_tx, schema_name, version as u32)?;
        db_tx.execute_batch(script)?;
    }
    Ok(())
}

fn wallet_schema_v0() -> String {
    format!(
        "CREATE TABLE {WALLET_TABLE_NAME} ( \
            id INTEGER PRIMARY KEY NOT NULL CHECK (id = 0), \
            descriptor TEXT, \
            change_descriptor TEXT, \
            network TEXT \
            ) STRICT;"
    )
}

fn wallet_schema_v1() -> String {
    format!(
        "CREATE TABLE {WALLET_OUTPOINT_LOCK_TABLE_NAME} ( \
            txid TEXT NOT NULL, \
            vout INTEGER NOT NULL, \
            PRIMARY KEY(txid, vout) \
            ) STRICT;"
    )
}

fn local_chain_schema_v0() -> String {
    format!(
        "CREATE TABLE {BLOCKS_TABLE_NAME} ( \
            block_height INTEGER PRIMARY KEY NOT NULL, \
            block_hash TEXT NOT NULL \
            ) STRICT"
    )
}

fn tx_graph_schema_v0() -> String {
    let create_txs_table = format!(
        "CREATE TABLE {TXS_TABLE_NAME} ( \
            txid TEXT PRIMARY KEY NOT NULL, \
            raw_tx BLOB, \
            last_seen INTEGER \
            ) STRICT"
    );
    let create_txouts_table = format!(
        "CREATE TABLE {TXOUTS_TABLE_NAME} ( \
            txid TEXT NOT NULL, \
            vout INTEGER NOT NULL, \
            value INTEGER NOT NULL, \
            script BLOB NOT NULL, \
            PRIMARY KEY (txid, vout) \
            ) STRICT"
    );
    let create_anchors_table = format!(
        "CREATE TABLE {ANCHORS_TABLE_NAME} ( \
            txid TEXT NOT NULL REFERENCES {TXS_TABLE_NAME} (txid), \
            block_height INTEGER NOT NULL, \
            block_hash TEXT NOT NULL, \
            anchor BLOB NOT NULL, \
            PRIMARY KEY (txid, block_height, block_hash) \
            ) STRICT"
    );

    format!("{create_txs_table}; {create_txouts_table}; {create_anchors_table}")
}

fn tx_graph_schema_v1() -> String {
    let add_confirmation_time_column = format!(
        "ALTER TABLE {ANCHORS_TABLE_NAME} ADD COLUMN confirmation_time INTEGER DEFAULT -1 NOT NULL"
    );
    let extract_confirmation_time_from_anchor_column = format!(
        "UPDATE {ANCHORS_TABLE_NAME} SET confirmation_time = json_extract(anchor, '$.confirmation_time')"
    );
    let drop_anchor_column = format!("ALTER TABLE {ANCHORS_TABLE_NAME} DROP COLUMN anchor");
    format!(
        "{add_confirmation_time_column}; {extract_confirmation_time_from_anchor_column}; {drop_anchor_column}"
    )
}

fn tx_graph_schema_v2() -> String {
    format!("ALTER TABLE {TXS_TABLE_NAME} ADD COLUMN last_evicted INTEGER")
}

fn tx_graph_schema_v3() -> String {
    format!("ALTER TABLE {TXS_TABLE_NAME} ADD COLUMN first_seen INTEGER")
}

fn keychain_txout_schema_v0() -> String {
    format!(
        "CREATE TABLE {LAST_REVEALED_TABLE_NAME} ( \
            descriptor_id TEXT PRIMARY KEY NOT NULL, \
            last_revealed INTEGER NOT NULL \
            ) STRICT"
    )
}

fn keychain_txout_schema_v1() -> String {
    format!(
        "CREATE TABLE {DERIVED_SPKS_TABLE_NAME} ( \
            descriptor_id TEXT NOT NULL, \
            spk_index INTEGER NOT NULL, \
            spk BLOB NOT NULL, \
            PRIMARY KEY (descriptor_id, spk_index) \
            ) STRICT"
    )
}

fn init_sqlite_tables(db_tx: &SqliteTransaction<'_>) -> sqlite_thin::Result<()> {
    migrate_schema(
        db_tx,
        WALLET_SCHEMA_NAME,
        &[&wallet_schema_v0(), &wallet_schema_v1()],
    )?;
    migrate_schema(db_tx, LOCAL_CHAIN_SCHEMA_NAME, &[&local_chain_schema_v0()])?;
    migrate_schema(
        db_tx,
        TX_GRAPH_SCHEMA_NAME,
        &[
            &tx_graph_schema_v0(),
            &tx_graph_schema_v1(),
            &tx_graph_schema_v2(),
            &tx_graph_schema_v3(),
        ],
    )?;
    migrate_schema(
        db_tx,
        KEYCHAIN_TXOUT_SCHEMA_NAME,
        &[&keychain_txout_schema_v0(), &keychain_txout_schema_v1()],
    )?;

    Ok(())
}

fn load_changeset_from_tx(db_tx: &SqliteTransaction<'_>) -> sqlite_thin::Result<ChangeSet> {
    let mut wallet_statement = db_tx.prepare(&format!(
        "SELECT descriptor, change_descriptor, network FROM {WALLET_TABLE_NAME}"
    ))?;
    let row = wallet_statement
        .query_row([], |row| {
            Ok((
                row.get::<_, Option<Sql<Descriptor<DescriptorPublicKey>>>>("descriptor")?,
                row.get::<_, Option<Sql<Descriptor<DescriptorPublicKey>>>>("change_descriptor")?,
                row.get::<_, Option<Sql<Network>>>("network")?,
            ))
        })
        .optional()?;
    let (descriptor, change_descriptor, network) = match row {
        Some((desc, change_desc, network)) => (
            desc.map(|v| v.0),
            change_desc.map(|v| v.0),
            network.map(|v| v.0),
        ),
        None => (None, None, None),
    };

    let mut locked_outpoints = locked_outpoints::ChangeSet::default();
    let mut stmt = db_tx.prepare(&format!(
        "SELECT txid, vout FROM {WALLET_OUTPOINT_LOCK_TABLE_NAME}"
    ))?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, Sql<Txid>>("txid")?, row.get::<_, u32>("vout")?))
    })?;
    for row in rows {
        let (Sql(txid), vout) = row?;
        locked_outpoints
            .outpoints
            .insert(OutPoint::new(txid, vout), true);
    }

    let local_chain = load_local_chain_changeset(db_tx)?;
    let tx_graph = load_tx_graph_changeset(db_tx)?;
    let indexer = load_keychain_txout_changeset(db_tx)?;

    Ok(ChangeSet {
        descriptor,
        change_descriptor,
        network,
        local_chain,
        tx_graph,
        indexer,
        locked_outpoints,
    })
}

fn load_local_chain_changeset(
    db_tx: &SqliteTransaction<'_>,
) -> sqlite_thin::Result<local_chain::ChangeSet> {
    let mut changeset = local_chain::ChangeSet::default();

    let mut statement = db_tx.prepare(&format!(
        "SELECT block_height, block_hash FROM {BLOCKS_TABLE_NAME}"
    ))?;
    let row_iter = statement.query_map([], |row| {
        Ok((
            row.get::<_, u32>("block_height")?,
            row.get::<_, Sql<BlockHash>>("block_hash")?,
        ))
    })?;
    for row in row_iter {
        let (height, Sql(hash)) = row?;
        changeset.blocks.insert(height, Some(hash));
    }

    Ok(changeset)
}

fn load_tx_graph_changeset(
    db_tx: &SqliteTransaction<'_>,
) -> sqlite_thin::Result<tx_graph::ChangeSet<ConfirmationBlockTime>> {
    let mut changeset = tx_graph::ChangeSet::<ConfirmationBlockTime>::default();

    let mut statement = db_tx.prepare(&format!(
        "SELECT txid, raw_tx, first_seen, last_seen, last_evicted FROM {TXS_TABLE_NAME}"
    ))?;
    let row_iter = statement.query_map([], |row| {
        Ok((
            row.get::<_, Sql<Txid>>("txid")?,
            row.get::<_, Option<Sql<Transaction>>>("raw_tx")?,
            row.get::<_, Option<u64>>("first_seen")?,
            row.get::<_, Option<u64>>("last_seen")?,
            row.get::<_, Option<u64>>("last_evicted")?,
        ))
    })?;
    for row in row_iter {
        let (Sql(txid), tx, first_seen, last_seen, last_evicted) = row?;
        if let Some(Sql(tx)) = tx {
            changeset.txs.insert(Arc::new(tx));
        }
        if let Some(first_seen) = first_seen {
            changeset.first_seen.insert(txid, first_seen);
        }
        if let Some(last_seen) = last_seen {
            changeset.last_seen.insert(txid, last_seen);
        }
        if let Some(last_evicted) = last_evicted {
            changeset.last_evicted.insert(txid, last_evicted);
        }
    }

    let mut statement = db_tx.prepare(&format!(
        "SELECT txid, vout, value, script FROM {TXOUTS_TABLE_NAME}"
    ))?;
    let row_iter = statement.query_map([], |row| {
        Ok((
            row.get::<_, Sql<Txid>>("txid")?,
            row.get::<_, u32>("vout")?,
            row.get::<_, Sql<Amount>>("value")?,
            row.get::<_, Sql<ScriptBuf>>("script")?,
        ))
    })?;
    for row in row_iter {
        let (Sql(txid), vout, Sql(value), Sql(script_pubkey)) = row?;
        changeset.txouts.insert(
            OutPoint { txid, vout },
            TxOut {
                value,
                script_pubkey,
            },
        );
    }

    let mut statement = db_tx.prepare(&format!(
        "SELECT block_hash, block_height, confirmation_time, txid FROM {ANCHORS_TABLE_NAME}"
    ))?;
    let row_iter = statement.query_map([], |row| {
        Ok((
            row.get::<_, Sql<BlockHash>>("block_hash")?,
            row.get::<_, u32>("block_height")?,
            row.get::<_, u64>("confirmation_time")?,
            row.get::<_, Sql<Txid>>("txid")?,
        ))
    })?;
    for row in row_iter {
        let (Sql(hash), height, confirmation_time, Sql(txid)) = row?;
        changeset.anchors.insert((
            ConfirmationBlockTime {
                block_id: BlockId::from((&height, &hash)),
                confirmation_time,
            },
            txid,
        ));
    }

    Ok(changeset)
}

fn load_keychain_txout_changeset(
    db_tx: &SqliteTransaction<'_>,
) -> sqlite_thin::Result<keychain_txout::ChangeSet> {
    let mut changeset = keychain_txout::ChangeSet::default();

    let mut statement = db_tx.prepare(&format!(
        "SELECT descriptor_id, last_revealed FROM {LAST_REVEALED_TABLE_NAME}"
    ))?;
    let row_iter = statement.query_map([], |row| {
        Ok((
            row.get::<_, Sql<DescriptorId>>("descriptor_id")?,
            row.get::<_, u32>("last_revealed")?,
        ))
    })?;
    for row in row_iter {
        let (Sql(descriptor_id), last_revealed) = row?;
        changeset.last_revealed.insert(descriptor_id, last_revealed);
    }

    let mut statement = db_tx.prepare(&format!(
        "SELECT descriptor_id, spk_index, spk FROM {DERIVED_SPKS_TABLE_NAME}"
    ))?;
    let row_iter = statement.query_map([], |row| {
        Ok((
            row.get::<_, Sql<DescriptorId>>("descriptor_id")?,
            row.get::<_, u32>("spk_index")?,
            row.get::<_, Sql<ScriptBuf>>("spk")?,
        ))
    })?;
    for row in row_iter {
        let (Sql(descriptor_id), spk_index, Sql(spk)) = row?;
        changeset
            .spk_cache
            .entry(descriptor_id)
            .or_default()
            .insert(spk_index, spk);
    }

    Ok(changeset)
}

fn persist_changeset_to_tx(
    db_tx: &SqliteTransaction<'_>,
    changeset: &ChangeSet,
) -> sqlite_thin::Result<()> {
    // Destructure exhaustively so any field added in a future `bdk_wallet`
    // upgrade produces a compile error instead of silently dropping data.
    let ChangeSet {
        descriptor,
        change_descriptor,
        network,
        local_chain,
        tx_graph,
        indexer,
        locked_outpoints,
    } = changeset;

    if let Some(descriptor) = descriptor {
        let mut descriptor_statement = db_tx.prepare_cached(&format!(
            "INSERT INTO {WALLET_TABLE_NAME}(id, descriptor) VALUES(:id, :descriptor) ON CONFLICT(id) DO UPDATE SET descriptor=COALESCE({WALLET_TABLE_NAME}.descriptor, :descriptor)"
        ))?;
        descriptor_statement.execute(named_params! {
            ":id": 0_i32,
            ":descriptor": Sql(descriptor),
        })?;
    }

    if let Some(change_descriptor) = change_descriptor {
        let mut change_descriptor_statement = db_tx.prepare_cached(&format!(
            "INSERT INTO {WALLET_TABLE_NAME}(id, change_descriptor) VALUES(:id, :change_descriptor) ON CONFLICT(id) DO UPDATE SET change_descriptor=COALESCE({WALLET_TABLE_NAME}.change_descriptor, :change_descriptor)"
        ))?;
        change_descriptor_statement.execute(named_params! {
            ":id": 0_i32,
            ":change_descriptor": Sql(change_descriptor),
        })?;
    }

    if let Some(network) = network {
        let mut network_statement = db_tx.prepare_cached(&format!(
            "INSERT INTO {WALLET_TABLE_NAME}(id, network) VALUES(:id, :network) ON CONFLICT(id) DO UPDATE SET network=COALESCE({WALLET_TABLE_NAME}.network, :network)"
        ))?;
        network_statement.execute(named_params! {
            ":id": 0_i32,
            ":network": Sql(network),
        })?;
    }

    let locked_outpoints::ChangeSet { outpoints } = locked_outpoints;
    if !outpoints.is_empty() {
        let mut insert_stmt = db_tx.prepare_cached(&format!(
            "INSERT OR IGNORE INTO {WALLET_OUTPOINT_LOCK_TABLE_NAME}(txid, vout) VALUES(:txid, :vout)"
        ))?;
        let mut delete_stmt = db_tx.prepare_cached(&format!(
            "DELETE FROM {WALLET_OUTPOINT_LOCK_TABLE_NAME} WHERE txid=:txid AND vout=:vout"
        ))?;
        for (&outpoint, &is_locked) in outpoints {
            let OutPoint { txid, vout } = outpoint;
            match is_locked {
                true => {
                    insert_stmt.execute(named_params! {
                        ":txid": Sql(&txid),
                        ":vout": vout,
                    })?;
                }
                false => {
                    delete_stmt.execute(named_params! {
                        ":txid": Sql(&txid),
                        ":vout": vout,
                    })?;
                }
            }
        }
    }

    persist_local_chain_changeset(db_tx, local_chain)?;
    persist_tx_graph_changeset(db_tx, tx_graph)?;
    persist_keychain_txout_changeset(db_tx, indexer)?;

    Ok(())
}

fn persist_local_chain_changeset(
    db_tx: &SqliteTransaction<'_>,
    changeset: &local_chain::ChangeSet,
) -> sqlite_thin::Result<()> {
    let local_chain::ChangeSet { blocks } = changeset;
    if blocks.is_empty() {
        return Ok(());
    }

    let mut replace_statement = db_tx.prepare_cached(&format!(
        "REPLACE INTO {BLOCKS_TABLE_NAME}(block_height, block_hash) VALUES(:block_height, :block_hash)"
    ))?;
    let mut delete_statement = db_tx.prepare_cached(&format!(
        "DELETE FROM {BLOCKS_TABLE_NAME} WHERE block_height=:block_height"
    ))?;
    for (&height, &hash) in blocks {
        match hash {
            Some(hash) => {
                replace_statement.execute(named_params! {
                    ":block_height": height,
                    ":block_hash": Sql(&hash),
                })?;
            }
            None => {
                delete_statement.execute(named_params! {
                    ":block_height": height,
                })?;
            }
        }
    }

    Ok(())
}

fn persist_tx_graph_changeset(
    db_tx: &SqliteTransaction<'_>,
    changeset: &tx_graph::ChangeSet<ConfirmationBlockTime>,
) -> sqlite_thin::Result<()> {
    let tx_graph::ChangeSet {
        txs,
        txouts,
        anchors,
        last_seen,
        last_evicted,
        first_seen,
    } = changeset;

    if !txs.is_empty() {
        let mut statement = db_tx.prepare_cached(&format!(
            "INSERT INTO {TXS_TABLE_NAME}(txid, raw_tx) VALUES(:txid, :raw_tx) ON CONFLICT(txid) DO UPDATE SET raw_tx=:raw_tx"
        ))?;
        for tx in txs {
            let txid = tx.compute_txid();
            statement.execute(named_params! {
                ":txid": Sql(&txid),
                ":raw_tx": Sql(tx.as_ref()),
            })?;
        }
    }

    if !first_seen.is_empty() {
        let mut statement = db_tx.prepare_cached(&format!(
            "INSERT INTO {TXS_TABLE_NAME}(txid, first_seen) VALUES(:txid, :first_seen) ON CONFLICT(txid) DO UPDATE SET first_seen=:first_seen"
        ))?;
        for (&txid, &first_seen) in first_seen {
            statement.execute(named_params! {
                ":txid": Sql(&txid),
                ":first_seen": first_seen,
            })?;
        }
    }

    if !last_seen.is_empty() {
        let mut statement = db_tx.prepare_cached(&format!(
            "INSERT INTO {TXS_TABLE_NAME}(txid, last_seen) VALUES(:txid, :last_seen) ON CONFLICT(txid) DO UPDATE SET last_seen=:last_seen"
        ))?;
        for (&txid, &last_seen) in last_seen {
            statement.execute(named_params! {
                ":txid": Sql(&txid),
                ":last_seen": last_seen,
            })?;
        }
    }

    if !last_evicted.is_empty() {
        let mut statement = db_tx.prepare_cached(&format!(
            "INSERT INTO {TXS_TABLE_NAME}(txid, last_evicted) VALUES(:txid, :last_evicted) ON CONFLICT(txid) DO UPDATE SET last_evicted=:last_evicted"
        ))?;
        for (&txid, &last_evicted) in last_evicted {
            statement.execute(named_params! {
                ":txid": Sql(&txid),
                ":last_evicted": last_evicted,
            })?;
        }
    }

    if !txouts.is_empty() {
        let mut statement = db_tx.prepare_cached(&format!(
            "REPLACE INTO {TXOUTS_TABLE_NAME}(txid, vout, value, script) VALUES(:txid, :vout, :value, :script)"
        ))?;
        for (op, txo) in txouts {
            statement.execute(named_params! {
                ":txid": Sql(&op.txid),
                ":vout": op.vout,
                ":value": Sql(&txo.value),
                ":script": Sql(&txo.script_pubkey),
            })?;
        }
    }

    if !anchors.is_empty() {
        let mut statement = db_tx.prepare_cached(&format!(
            "REPLACE INTO {ANCHORS_TABLE_NAME}(txid, block_height, block_hash, confirmation_time) VALUES(:txid, :block_height, :block_hash, :confirmation_time)"
        ))?;
        let mut statement_txid = db_tx.prepare_cached(&format!(
            "INSERT OR IGNORE INTO {TXS_TABLE_NAME}(txid) VALUES(:txid)"
        ))?;
        for (anchor, txid) in anchors {
            let anchor_block = anchor.anchor_block();
            statement_txid.execute(named_params! {
                ":txid": Sql(txid),
            })?;
            statement.execute(named_params! {
                ":txid": Sql(txid),
                ":block_height": anchor_block.height,
                ":block_hash": Sql(&anchor_block.hash),
                ":confirmation_time": anchor.confirmation_time,
            })?;
        }
    }

    Ok(())
}

fn persist_keychain_txout_changeset(
    db_tx: &SqliteTransaction<'_>,
    changeset: &keychain_txout::ChangeSet,
) -> sqlite_thin::Result<()> {
    let keychain_txout::ChangeSet {
        last_revealed,
        spk_cache,
    } = changeset;

    if !last_revealed.is_empty() {
        let mut statement = db_tx.prepare_cached(&format!(
            "REPLACE INTO {LAST_REVEALED_TABLE_NAME}(descriptor_id, last_revealed) VALUES(:descriptor_id, :last_revealed)"
        ))?;
        for (&descriptor_id, &last_revealed) in last_revealed {
            statement.execute(named_params! {
                ":descriptor_id": Sql(&descriptor_id),
                ":last_revealed": last_revealed,
            })?;
        }
    }

    if !spk_cache.is_empty() {
        let mut statement = db_tx.prepare_cached(&format!(
            "REPLACE INTO {DERIVED_SPKS_TABLE_NAME}(descriptor_id, spk_index, spk) VALUES(:descriptor_id, :spk_index, :spk)"
        ))?;
        for (&descriptor_id, spks) in spk_cache {
            for (&spk_index, spk) in spks {
                statement.execute(named_params! {
                    ":descriptor_id": Sql(&descriptor_id),
                    ":spk_index": spk_index,
                    ":spk": Sql(spk),
                })?;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use bdk_wallet::bitcoin::absolute::LockTime;
    use bdk_wallet::bitcoin::bip32::Xpriv;
    use bdk_wallet::bitcoin::constants::genesis_block;
    use bdk_wallet::bitcoin::hashes::Hash as _;
    use bdk_wallet::bitcoin::transaction::Version;
    use bdk_wallet::bitcoin::{TxIn, TxOut};
    use bdk_wallet::chain::{DescriptorExt, Merge};
    use bdk_wallet::descriptor::IntoWalletDescriptor;
    use bdk_wallet::template::Bip84;
    use bdk_wallet::{KeychainKind, Update, Wallet};

    use super::*;

    fn test_descriptors(
        seed_byte: u8,
        network: Network,
    ) -> (
        Descriptor<DescriptorPublicKey>,
        Descriptor<DescriptorPublicKey>,
    ) {
        let secp = bdk_wallet::bitcoin::secp256k1::Secp256k1::new();
        let xprv = Xpriv::new_master(network, &[seed_byte; 32]).expect("master xprv");
        let (ext, _) = Bip84(xprv, KeychainKind::External)
            .into_wallet_descriptor(&secp, network.into())
            .expect("external descriptor");
        let (int, _) = Bip84(xprv, KeychainKind::Internal)
            .into_wallet_descriptor(&secp, network.into())
            .expect("internal descriptor");
        (ext, int)
    }

    fn dummy_tx(lock_time: u32) -> Arc<Transaction> {
        Arc::new(Transaction {
            version: Version::TWO,
            lock_time: LockTime::from_consensus(lock_time),
            input: vec![TxIn::default()],
            output: vec![TxOut {
                value: Amount::from_sat(12_345),
                script_pubkey: ScriptBuf::from_bytes(vec![0x00, 0x14, 0x01, 0x02]),
            }],
        })
    }

    #[test]
    fn roundtrips_full_changeset_and_incremental_deletes() {
        let mut db = SqliteWalletPersister::open_in_memory().expect("in-memory db");
        let initial = SqliteWalletPersister::initialize(&mut db).expect("initialize");
        assert!(initial.is_empty());

        // Verify exact BDK schema versions are recorded.
        let versions: BTreeMap<String, u32> = {
            let mut stmt = db
                .prepare("SELECT name, version FROM bdk_schemas")
                .expect("prepare");
            stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
            })
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("collect")
        };
        assert_eq!(versions.get(WALLET_SCHEMA_NAME), Some(&1));
        assert_eq!(versions.get(LOCAL_CHAIN_SCHEMA_NAME), Some(&0));
        assert_eq!(versions.get(TX_GRAPH_SCHEMA_NAME), Some(&3));
        assert_eq!(versions.get(KEYCHAIN_TXOUT_SCHEMA_NAME), Some(&1));

        let (descriptor, change_descriptor) = test_descriptors(1, Network::Regtest);
        let desc_id = descriptor.descriptor_id();
        let change_desc_id = change_descriptor.descriptor_id();

        let tx1 = dummy_tx(1);
        let tx2 = dummy_tx(2);
        let txid1 = tx1.compute_txid();
        let txid2 = tx2.compute_txid();

        let hash0 = genesis_block(Network::Regtest).block_hash();
        let hash1 = BlockHash::from_byte_array([0x11; 32]);
        let hash2 = BlockHash::from_byte_array([0x22; 32]);

        let outpoint1 = OutPoint::new(txid1, 0);
        let outpoint2 = OutPoint::new(txid2, 1);

        let anchor = ConfirmationBlockTime {
            block_id: BlockId {
                height: 1,
                hash: hash1,
            },
            confirmation_time: 1_700_000_000,
        };

        let floating_txout = TxOut {
            value: Amount::from_sat(50_000),
            script_pubkey: ScriptBuf::from_bytes(vec![0x51, 0x20, 0xaa]),
        };

        let spk0 = ScriptBuf::from_bytes(vec![0x00, 0x14, 0xaa]);
        let spk1 = ScriptBuf::from_bytes(vec![0x00, 0x14, 0xbb]);

        let changeset = ChangeSet {
            descriptor: Some(descriptor.clone()),
            change_descriptor: Some(change_descriptor.clone()),
            network: Some(Network::Regtest),
            local_chain: local_chain::ChangeSet {
                blocks: BTreeMap::from([(0, Some(hash0)), (1, Some(hash1)), (2, Some(hash2))]),
            },
            tx_graph: tx_graph::ChangeSet {
                txs: BTreeSet::from([tx1.clone(), tx2.clone()]),
                txouts: BTreeMap::from([(outpoint2, floating_txout.clone())]),
                anchors: BTreeSet::from([(anchor, txid1)]),
                first_seen: BTreeMap::from([(txid1, 100), (txid2, 200)]),
                last_seen: BTreeMap::from([(txid1, 150), (txid2, 250)]),
                last_evicted: BTreeMap::from([(txid2, 300)]),
            },
            indexer: keychain_txout::ChangeSet {
                last_revealed: BTreeMap::from([(desc_id, 5), (change_desc_id, 2)]),
                spk_cache: BTreeMap::from([
                    (desc_id, BTreeMap::from([(0, spk0.clone())])),
                    (change_desc_id, BTreeMap::from([(1, spk1.clone())])),
                ]),
            },
            locked_outpoints: locked_outpoints::ChangeSet {
                outpoints: BTreeMap::from([(outpoint1, true), (outpoint2, true)]),
            },
        };

        SqliteWalletPersister::persist(&mut db, &changeset).expect("persist full changeset");
        let loaded = db.load_changeset().expect("load full changeset");
        assert_eq!(loaded, changeset);

        // Incremental update: first-write-wins on wallet metadata, delete block 2, unlock outpoint1.
        let (other_descriptor, other_change_descriptor) = test_descriptors(9, Network::Signet);
        let spk2 = ScriptBuf::from_bytes(vec![0x00, 0x14, 0xcc]);
        let delta = ChangeSet {
            descriptor: Some(other_descriptor),
            change_descriptor: Some(other_change_descriptor),
            network: Some(Network::Signet),
            local_chain: local_chain::ChangeSet {
                blocks: BTreeMap::from([(2, None)]),
            },
            tx_graph: tx_graph::ChangeSet {
                last_seen: BTreeMap::from([(txid1, 999)]),
                ..Default::default()
            },
            indexer: keychain_txout::ChangeSet {
                last_revealed: BTreeMap::from([(desc_id, 7)]),
                spk_cache: BTreeMap::from([(desc_id, BTreeMap::from([(2, spk2.clone())]))]),
            },
            locked_outpoints: locked_outpoints::ChangeSet {
                outpoints: BTreeMap::from([(outpoint1, false)]),
            },
        };

        SqliteWalletPersister::persist(&mut db, &delta).expect("persist delta");
        let reloaded = db.load_changeset().expect("reload after delta");

        // First-write-wins preserved.
        assert_eq!(reloaded.descriptor, Some(descriptor));
        assert_eq!(reloaded.change_descriptor, Some(change_descriptor));
        assert_eq!(reloaded.network, Some(Network::Regtest));

        // Block 2 removed; blocks 0 and 1 preserved.
        assert_eq!(
            reloaded.local_chain.blocks,
            BTreeMap::from([(0, Some(hash0)), (1, Some(hash1))])
        );

        // Updated last_seen; untouched fields preserved.
        assert_eq!(reloaded.tx_graph.last_seen.get(&txid1), Some(&999));
        assert_eq!(reloaded.tx_graph.first_seen.get(&txid1), Some(&100));
        assert_eq!(reloaded.tx_graph.last_evicted.get(&txid2), Some(&300));
        assert_eq!(
            reloaded.tx_graph.txouts.get(&outpoint2),
            Some(&floating_txout)
        );

        // Indexer updated and merged.
        assert_eq!(reloaded.indexer.last_revealed.get(&desc_id), Some(&7));
        assert_eq!(
            reloaded.indexer.spk_cache.get(&desc_id),
            Some(&BTreeMap::from([(0, spk0), (2, spk2)]))
        );

        // Unlocked outpoint removed; other locked outpoint preserved.
        assert_eq!(
            reloaded.locked_outpoints.outpoints,
            BTreeMap::from([(outpoint2, true)])
        );
    }

    #[test]
    fn persists_anchors_before_transactions() {
        let mut db = SqliteWalletPersister::open_in_memory().expect("in-memory db");
        SqliteWalletPersister::initialize(&mut db).expect("initialize");

        let tx = dummy_tx(42);
        let txid = tx.compute_txid();
        let anchor = ConfirmationBlockTime {
            block_id: BlockId {
                height: 21,
                hash: BlockHash::from_byte_array([0x33; 32]),
            },
            confirmation_time: 1_342,
        };

        let anchor_only = ChangeSet {
            tx_graph: tx_graph::ChangeSet {
                anchors: BTreeSet::from([(anchor, txid)]),
                ..Default::default()
            },
            ..Default::default()
        };
        SqliteWalletPersister::persist(&mut db, &anchor_only).expect("persist anchor first");

        let tx_only = ChangeSet {
            tx_graph: tx_graph::ChangeSet {
                txs: BTreeSet::from([tx.clone()]),
                ..Default::default()
            },
            ..Default::default()
        };
        SqliteWalletPersister::persist(&mut db, &tx_only).expect("persist tx second");

        let loaded = db.load_changeset().expect("load");
        assert!(loaded.tx_graph.txs.contains(&tx));
        assert!(loaded.tx_graph.anchors.contains(&(anchor, txid)));
    }

    #[test]
    fn migrates_tx_graph_schema_from_v0_to_v3() {
        let mut db = SqliteWalletPersister::open_in_memory().expect("in-memory db");
        {
            let db_tx = db.conn.transaction().expect("tx");
            migrate_schema(&db_tx, TX_GRAPH_SCHEMA_NAME, &[&tx_graph_schema_v0()])
                .expect("init v0");
            db_tx.commit().expect("commit v0");
        }

        let tx = dummy_tx(7);
        let txid = tx.compute_txid();
        let anchor = ConfirmationBlockTime {
            block_id: BlockId {
                height: 21,
                hash: BlockHash::from_byte_array([0x44; 32]),
            },
            confirmation_time: 1_342,
        };

        db.execute(
            &format!("INSERT OR IGNORE INTO {TXS_TABLE_NAME}(txid) VALUES(:txid)"),
            named_params! { ":txid": Sql(&txid) },
        )
        .expect("insert txid");
        db.execute(
            &format!(
                "REPLACE INTO {ANCHORS_TABLE_NAME} (txid, block_height, block_hash, anchor) \
                 VALUES(:txid, :block_height, :block_hash, jsonb('{{\"block_id\":{{\"height\":{},\"hash\":\"{}\"}},\"confirmation_time\":{}}}'))",
                anchor.block_id.height, anchor.block_id.hash, anchor.confirmation_time
            ),
            named_params! {
                ":txid": Sql(&txid),
                ":block_height": anchor.block_id.height,
                ":block_hash": Sql(&anchor.block_id.hash),
            },
        )
        .expect("insert v0 anchor");

        let loaded = SqliteWalletPersister::initialize(&mut db).expect("migrate and load");
        assert!(loaded.tx_graph.anchors.contains(&(anchor, txid)));

        // Verify v3 columns work after migration.
        let update = ChangeSet {
            tx_graph: tx_graph::ChangeSet {
                first_seen: BTreeMap::from([(txid, 111)]),
                last_evicted: BTreeMap::from([(txid, 222)]),
                ..Default::default()
            },
            ..Default::default()
        };
        SqliteWalletPersister::persist(&mut db, &update).expect("persist v3 fields");
        let reloaded = db.load_changeset().expect("reload v3");
        assert_eq!(reloaded.tx_graph.first_seen.get(&txid), Some(&111));
        assert_eq!(reloaded.tx_graph.last_evicted.get(&txid), Some(&222));
    }

    #[test]
    fn persisted_wallet_roundtrip_and_read_only_load() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let path = tempdir.path().join("bdk_wallet.sqlite");
        let (descriptor, change_descriptor) = test_descriptors(5, Network::Regtest);

        let revealed_address;
        let checkpoint_hash = BlockHash::from_byte_array([0x55; 32]);
        let locked_outpoint = OutPoint::new(dummy_tx(99).compute_txid(), 0);

        {
            let mut db = SqliteWalletPersister::open(&path).expect("open rw");
            let mut wallet = Wallet::create(descriptor.clone(), change_descriptor.clone())
                .network(Network::Regtest)
                .create_wallet(&mut db)
                .expect("create wallet");

            revealed_address = wallet.reveal_next_address(KeychainKind::External).address;
            let checkpoint = wallet.latest_checkpoint().insert(BlockId {
                height: 10,
                hash: checkpoint_hash,
            });
            wallet
                .apply_update(Update {
                    chain: Some(checkpoint),
                    ..Default::default()
                })
                .expect("apply checkpoint");
            wallet.lock_outpoint(locked_outpoint);
            assert!(wallet.is_outpoint_locked(locked_outpoint));
            assert!(wallet.persist(&mut db).expect("persist mutations"));
        }

        // Read-only load must succeed without writing.
        {
            let mut ro =
                SqliteWalletPersister::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .expect("open ro");
            let changeset = ro.load_changeset().expect("load ro changeset");
            let ro_wallet = Wallet::load()
                .descriptor(KeychainKind::External, Some(descriptor.clone()))
                .descriptor(KeychainKind::Internal, Some(change_descriptor.clone()))
                .check_network(Network::Regtest)
                .load_wallet_no_persist(changeset)
                .expect("load no persist")
                .expect("wallet exists");
            assert_eq!(ro_wallet.latest_checkpoint().height(), 10);
            assert_eq!(ro_wallet.latest_checkpoint().hash(), checkpoint_hash);
            assert!(ro_wallet.is_outpoint_locked(locked_outpoint));
        }

        // Read-write reload via WalletPersister must restore exact state.
        {
            let mut rw = SqliteWalletPersister::open(&path).expect("reopen rw");
            let reloaded = Wallet::load()
                .descriptor(KeychainKind::External, Some(descriptor))
                .descriptor(KeychainKind::Internal, Some(change_descriptor))
                .check_network(Network::Regtest)
                .load_wallet(&mut rw)
                .expect("reload wallet")
                .expect("wallet exists");
            assert_eq!(
                reloaded.peek_address(KeychainKind::External, 0).address,
                revealed_address
            );
            assert_eq!(reloaded.derivation_index(KeychainKind::External), Some(0));
            assert_eq!(reloaded.latest_checkpoint().height(), 10);
            assert_eq!(reloaded.latest_checkpoint().hash(), checkpoint_hash);
            assert!(reloaded.is_outpoint_locked(locked_outpoint));
        }
    }

    #[test]
    fn rejects_out_of_range_u64_timestamp() {
        let mut db = SqliteWalletPersister::open_in_memory().expect("in-memory db");
        SqliteWalletPersister::initialize(&mut db).expect("initialize");

        let changeset = ChangeSet {
            tx_graph: tx_graph::ChangeSet {
                first_seen: BTreeMap::from([(dummy_tx(1).compute_txid(), u64::MAX)]),
                ..Default::default()
            },
            ..Default::default()
        };
        let err = SqliteWalletPersister::persist(&mut db, &changeset)
            .expect_err("u64::MAX must fail conversion to sqlite i64");
        assert!(matches!(err, sqlite_thin::Error::ToSqlConversionFailure(_)));
    }
}
