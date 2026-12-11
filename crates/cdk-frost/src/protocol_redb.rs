//! Protocol-specific redb tables and transactional state transitions.

use redb::TableDefinition;

use crate::session::{encode_tombstone_wire, impl_durable_protocol_store};
use crate::session_redb::{RedbSessionRecord, RedbSessionTable, RedbTables};
use crate::{Error, RedbNonceStore, ThresholdDhRecord, VirtualMusigRecord};

const MUSIG_RECORDS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("frost_virtual_musig2_records_v1");
const MUSIG_SESSIONS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("frost_virtual_musig2_sessions_v1");
const MUSIG_ACTIVE_SLOTS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("frost_virtual_musig2_active_slots_v1");
const MUSIG_LATEST_ATTEMPTS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("frost_virtual_musig2_latest_attempts_v1");
const MUSIG_TOMBSTONES: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("frost_virtual_musig2_tombstones_v1");
const MUSIG_TERMINAL_ORDER: TableDefinition<u64, &[u8]> =
    TableDefinition::new("frost_virtual_musig2_terminal_order_v1");

const DH_RECORDS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("frost_threshold_dh_records_v1");
const DH_ACTIVE_SLOTS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("frost_threshold_dh_active_slots_v1");
const DH_LATEST_ATTEMPTS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("frost_threshold_dh_latest_attempts_v1");
const DH_TOMBSTONES: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("frost_threshold_dh_tombstones_v1");
const DH_TERMINAL_ORDER: TableDefinition<u64, &[u8]> =
    TableDefinition::new("frost_threshold_dh_terminal_order_v1");

const PROTOCOL_META: TableDefinition<&str, u64> = TableDefinition::new("frost_protocol_meta_v1");
const NEXT_MUSIG_TERMINAL_SEQUENCE: &str = "next_virtual_musig2_terminal_sequence";
const NEXT_DH_TERMINAL_SEQUENCE: &str = "next_threshold_dh_terminal_sequence";

const INVALID_ATTEMPT_LENGTH: &str = "protocol attempt metadata has an invalid length";
const MISSING_SEQUENCE: &str = "protocol sequence is missing";
const SEQUENCE_OVERFLOW: &str = "protocol terminal sequence overflow";

impl RedbNonceStore {
    fn virtual_musig_table(&self) -> RedbSessionTable<'_, VirtualMusigRecord> {
        self.table::<VirtualMusigRecord>()
    }

    fn threshold_dh_table(&self) -> RedbSessionTable<'_, ThresholdDhRecord> {
        self.table::<ThresholdDhRecord>()
    }
}

impl_durable_protocol_store!(RedbNonceStore, virtual_musig_table, threshold_dh_table);

impl RedbSessionRecord for VirtualMusigRecord {
    const TABLES: RedbTables = RedbTables {
        records: MUSIG_RECORDS,
        sessions: Some(MUSIG_SESSIONS),
        active_slots: MUSIG_ACTIVE_SLOTS,
        latest_attempts: MUSIG_LATEST_ATTEMPTS,
        tombstones: MUSIG_TOMBSTONES,
        terminal_order: MUSIG_TERMINAL_ORDER,
        meta: PROTOCOL_META,
        next_terminal_sequence: NEXT_MUSIG_TERMINAL_SEQUENCE,
        invalid_attempt_length: INVALID_ATTEMPT_LENGTH,
        missing_sequence: MISSING_SEQUENCE,
        sequence_overflow: SEQUENCE_OVERFLOW,
    };

    fn encode(&self) -> Result<Vec<u8>, Error> {
        self.to_bytes()
    }

    fn decode(bytes: &[u8]) -> Result<Self, Error> {
        Self::from_bytes(bytes)
    }

    fn encode_tombstone(&self) -> Result<Vec<u8>, Error> {
        encode_tombstone_wire(self.context(), self.nonce_id().to_bytes(), self.lifecycle())
    }
}

impl RedbSessionRecord for ThresholdDhRecord {
    const TABLES: RedbTables = RedbTables {
        records: DH_RECORDS,
        sessions: None,
        active_slots: DH_ACTIVE_SLOTS,
        latest_attempts: DH_LATEST_ATTEMPTS,
        tombstones: DH_TOMBSTONES,
        terminal_order: DH_TERMINAL_ORDER,
        meta: PROTOCOL_META,
        next_terminal_sequence: NEXT_DH_TERMINAL_SEQUENCE,
        invalid_attempt_length: INVALID_ATTEMPT_LENGTH,
        missing_sequence: MISSING_SEQUENCE,
        sequence_overflow: SEQUENCE_OVERFLOW,
    };

    fn encode(&self) -> Result<Vec<u8>, Error> {
        self.to_bytes()
    }

    fn decode(bytes: &[u8]) -> Result<Self, Error> {
        Self::from_bytes(bytes)
    }

    fn encode_tombstone(&self) -> Result<Vec<u8>, Error> {
        encode_tombstone_wire(self.context(), self.request_binding(), self.lifecycle())
    }
}
