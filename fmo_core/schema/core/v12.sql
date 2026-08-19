-- Exclude 102.5-sat (102_500 msat) test transactions from the per-type daily
-- rollup, consistent with the fleet totals (compute_totals, federations.rs).
--
-- These throwaway test txns number ~171k (~14% of all transactions) and are all
-- exactly 102_500 msat total input: they dominate ecash tx COUNT while carrying
-- negligible volume, which masked real activity in the stacked activity charts
-- (a huge count plateau that collapsed when the generator switched off around
-- 2026-07-23, reading as a "dip"). A transaction is "test" when its total input
-- amount equals 102_500 msat — already computed as `i.amt` in the CTE below —
-- so the only change from v11 is the added `AND COALESCE(i.amt, 0) <> 102500`.
--
-- Redefining requires DROP + CREATE (a matview's query is immutable); the
-- rebuild scans the same rows a normal CONCURRENTLY refresh does.
DROP MATERIALIZED VIEW IF EXISTS federation_tx_kind_daily;
CREATE MATERIALIZED VIEW federation_tx_kind_daily AS
WITH tx_kinds AS (
    SELECT t.federation_id                              AS federation_id,
           DATE(st.estimated_session_timestamp)         AS day,
           t.txid                                       AS txid,
           CASE
               WHEN (i.kinds && ARRAY['ln', 'lnv2'])
                 OR (o.kinds && ARRAY['ln', 'lnv2']) THEN 'lightning'
               WHEN i.kinds @> ARRAY['wallet'] THEN 'peg_in'
               WHEN o.kinds @> ARRAY['wallet'] THEN 'peg_out'
               WHEN i.kinds @> ARRAY['walletv2'] THEN 'peg_in_v2'
               WHEN o.kinds @> ARRAY['walletv2'] THEN 'peg_out_v2'
               WHEN (i.kinds && ARRAY['stability_pool', 'multi_sig_stability_pool'])
                 OR (o.kinds && ARRAY['stability_pool', 'multi_sig_stability_pool'])
                   THEN 'stability_pool'
               WHEN i.kinds <@ ARRAY['mint'] AND o.kinds <@ ARRAY['mint'] THEN 'ecash_transfer'
               WHEN i.kinds <@ ARRAY['mintv2'] AND o.kinds <@ ARRAY['mintv2'] THEN 'ecash_transfer_v2'
               ELSE 'other'
               END                                      AS kind,
           COALESCE(i.amt, 0)                           AS volume_msat
    FROM transactions t
             JOIN session_times st
                  ON t.session_index = st.session_index
                      AND t.federation_id = st.federation_id
             JOIN LATERAL (SELECT array_agg(DISTINCT kind) AS kinds, SUM(amount_msat) AS amt
                           FROM transaction_inputs
                           WHERE federation_id = t.federation_id AND txid = t.txid) i ON true
             JOIN LATERAL (SELECT array_agg(DISTINCT kind) AS kinds
                           FROM transaction_outputs
                           WHERE federation_id = t.federation_id AND txid = t.txid) o ON true
    WHERE st.estimated_session_timestamp IS NOT NULL
      AND COALESCE(i.amt, 0) <> 102500
)
SELECT federation_id,
       day,
       kind,
       COUNT(*)::bigint                           AS tx_count,
       COALESCE(SUM(volume_msat), 0)::bigint      AS volume_msat
FROM tx_kinds
GROUP BY federation_id, day, kind;

CREATE UNIQUE INDEX federation_tx_kind_daily_pk
    ON federation_tx_kind_daily (federation_id, day, kind);
