-- Run after the workload has stopped.
SELECT 'signed_total' AS metric, COALESCE(sum(amount),0)::text AS value FROM blind_signature WHERE c IS NOT NULL
UNION ALL SELECT 'unsigned_outputs', count(*)::text FROM blind_signature WHERE c IS NULL
UNION ALL SELECT 'spent_total', COALESCE(sum(amount),0)::text FROM proof WHERE state='SPENT'
UNION ALL SELECT 'pending_proofs', count(*)::text FROM proof WHERE state='PENDING'
UNION ALL SELECT 'proof_states', string_agg(state||'='||n, ',') FROM (SELECT state, count(*) n FROM proof GROUP BY state) s
UNION ALL SELECT 'orphan_pending_proofs', count(*)::text FROM proof p WHERE state='PENDING' AND NOT EXISTS (SELECT 1 FROM saga_state s WHERE s.operation_id = p.operation_id)
UNION ALL SELECT 'orphan_unsigned_outputs', count(*)::text FROM blind_signature b WHERE c IS NULL AND NOT EXISTS (SELECT 1 FROM saga_state s WHERE s.operation_id = b.operation_id)
UNION ALL SELECT 'incomplete_sagas', count(*)::text FROM saga_state
UNION ALL SELECT 'saga_kinds', COALESCE(string_agg(operation_kind||':'||state, ','),'') FROM saga_state
UNION ALL SELECT 'melt_states', string_agg(state||'='||n, ',') FROM (SELECT state, count(*) n FROM melt_quote GROUP BY state) s
UNION ALL SELECT 'locked_melts', count(*)::text FROM melt_quote WHERE melt_lock IS NOT NULL AND melt_lock <> ''
UNION ALL SELECT 'mint_overissued', count(*)::text FROM mint_quote WHERE amount_issued > amount_paid
UNION ALL SELECT 'mint_paid_mismatch', count(*)::text FROM mint_quote q WHERE amount_paid <> (SELECT COALESCE(sum(amount),0) FROM mint_quote_payments p WHERE p.quote_id = q.id)
UNION ALL SELECT 'mint_issued_mismatch', count(*)::text FROM mint_quote q WHERE amount_issued <> (SELECT COALESCE(sum(amount),0) FROM mint_quote_issued i WHERE i.quote_id = q.id)
UNION ALL SELECT 'issued_total', COALESCE(sum(amount_issued),0)::text FROM mint_quote
UNION ALL SELECT 'keysets', string_agg(id||':'||active, ',') FROM keyset WHERE unit='sat'
UNION ALL SELECT 'paid_melts', count(*)::text FROM melt_quote WHERE state='PAID'
UNION ALL SELECT 'paid_melt_total', COALESCE(sum(amount),0)::text FROM melt_quote WHERE state='PAID'
-- What the mint recorded for each finished melt: the payment and its fee.
UNION ALL SELECT 'completed_melts', count(*)::text FROM completed_operations WHERE operation_kind='melt'
UNION ALL SELECT 'completed_melt_total', COALESCE(sum(payment_amount),0)::text FROM completed_operations WHERE operation_kind='melt'
UNION ALL SELECT 'completed_melt_fees', COALESCE(sum(payment_fee),0)::text FROM completed_operations WHERE operation_kind='melt'
-- The running totals the mint keeps per keyset.
UNION ALL SELECT 'counted_issued', COALESCE(sum(total_issued),0)::text FROM keyset_amounts
UNION ALL SELECT 'counted_redeemed', COALESCE(sum(total_redeemed),0)::text FROM keyset_amounts;
