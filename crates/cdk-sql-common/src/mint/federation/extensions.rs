//! Extension hooks for optional federation SQL schemas (retention pins, resets,
//! and terminal-row pruning).
//!
//! Core federation retention in [`super::retention`] iterates over
//! [`FEDERATION_SQL_EXTENSIONS`] rather than hardcoding application-specific
//! table names or KV namespaces.

/// One bounded terminal-row prune query owned by a federation SQL extension.
///
/// The SQL statement must accept `:floor` and `:limit` bindings.
pub(super) struct FederationSqlTerminalPruneHook {
    pub(super) delete_sql: &'static str,
}

/// Retention and reset metadata contributed by an application SQL schema.
pub(super) struct FederationSqlExtensionHook {
    /// Optional query returning a single nullable `u64` minimum live journal
    /// index that must stay above the retention floor.
    pub(super) live_state_pin_sql: Option<&'static str>,
    /// Tables emptied on member state reset, children before parents.
    pub(super) reset_tables: &'static [&'static str],
    /// `kv_store` primary namespaces emptied on member state reset.
    pub(super) reset_kv_namespaces: &'static [&'static str],
    /// Terminal-row prune queries executed below the retention floor.
    pub(super) terminal_prune_hooks: &'static [FederationSqlTerminalPruneHook],
}

/// Bark projection SQL schema hook.
///
/// The Bark tables are created by the shared federation migration regardless of
/// whether `feature = "federation-bark"` is compiled, so member reset and
/// retention always keep them consistent.
const BARK_SQL_EXTENSION: FederationSqlExtensionHook = FederationSqlExtensionHook {
    live_state_pin_sql: Some(
        r#"
        SELECT MIN(origin_operation_index)
        FROM federation_bark_actions
        WHERE retired_operation_index IS NULL
        "#,
    ),
    reset_tables: &[
        "federation_bark_transitions",
        "federation_bark_observations",
        "federation_bark_reservations",
        "federation_bark_derivation_allocations",
        "federation_bark_vtxos",
        "federation_bark_actions",
    ],
    reset_kv_namespaces: &["cdk_bark"],
    terminal_prune_hooks: &[
        FederationSqlTerminalPruneHook {
            delete_sql: r#"
                DELETE FROM federation_bark_transitions
                WHERE operation_id IN (
                    SELECT r.operation_id
                    FROM federation_bark_transitions AS r
                    INNER JOIN federation_bark_actions AS a
                        ON a.action_id = r.action_id
                    WHERE a.retired_operation_index < :floor
                    ORDER BY r.operation_index ASC
                    LIMIT :limit
                )
            "#,
        },
        FederationSqlTerminalPruneHook {
            delete_sql: r#"
                DELETE FROM federation_bark_observations
                WHERE operation_id IN (
                    SELECT r.operation_id
                    FROM federation_bark_observations AS r
                    INNER JOIN federation_bark_actions AS a
                        ON a.action_id = r.action_id
                    WHERE a.retired_operation_index < :floor
                    ORDER BY r.operation_index ASC
                    LIMIT :limit
                )
            "#,
        },
    ],
};

/// Registered federation SQL application extensions.
pub(super) const FEDERATION_SQL_EXTENSIONS: &[FederationSqlExtensionHook] = &[BARK_SQL_EXTENSION];
