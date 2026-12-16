-- Run after the workload has stopped.
SELECT 'signed_total' AS metric, COALESCE(sum(amount),0)::text AS value FROM blind_signature WHERE c IS NOT NULL
UNION ALL SELECT 'unsigned_outputs', count(*)::text FROM blind_signature WHERE c IS NULL
UNION ALL SELECT 'spent_total', COALESCE(sum(amount),0)::text FROM proof WHERE state='SPENT'
UNION ALL SELECT 'pending_proofs', count(*)::text FROM proof WHERE state='PENDING'
UNION ALL SELECT 'proof_states', string_agg(state||'='||n, ',') FROM (SELECT state, count(*) n FROM proof GROUP BY state) s
UNION ALL SELECT 'incomplete_sagas', count(*)::text FROM saga_state
UNION ALL SELECT 'saga_kinds', COALESCE(string_agg(operation_kind||':'||state, ','),'') FROM saga_state
UNION ALL SELECT 'melt_states', string_agg(state||'='||n, ',') FROM (SELECT state, count(*) n FROM melt_quote GROUP BY state) s
UNION ALL SELECT 'locked_melts', count(*)::text FROM melt_quote WHERE melt_lock IS NOT NULL AND melt_lock <> ''
UNION ALL SELECT 'mint_overissued', count(*)::text FROM mint_quote WHERE amount_issued > amount_paid
UNION ALL SELECT 'dup_payment_ids', count(*)::text FROM (SELECT payment_id FROM mint_quote_payments GROUP BY payment_id HAVING count(*)>1) d
UNION ALL SELECT 'keysets', string_agg(id||':'||active, ',') FROM keyset WHERE unit='sat'
UNION ALL SELECT 'paid_melt_total', COALESCE(sum(amount),0)::text FROM melt_quote WHERE state='PAID';
