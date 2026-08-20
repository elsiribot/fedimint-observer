-- Fully exclude the 102.5-sat probe/test transactions from BOTH network daily
-- rollups, not just their funding leg.
--
-- Background: an automated prober fires ~1k/day outgoing Lightning payments of
-- exactly 102.5 sat (102_500 msat). v12 excluded them from
-- `federation_tx_kind_daily` via `total_input = 102_500`, and `compute_totals`
-- (federations.rs) does the same for the fleet KPIs. But ONE logical probe
-- payment is SEVERAL fedimint txs (fund + claim/settle legs), and only the
-- FUNDING leg has a 102_500 total input — the sibling legs have other input
-- amounts and slipped through. Measured on prod: ~82% of the "lightning" txns
-- surviving the v12 filter were still probe legs, so the stacked chart kept
-- tracking the prober and still showed the Jul-23→Aug-5 "dip" when it paused.
--
-- Robust fix: also drop any tx that is a leg of a 102_500-msat gold contract.
-- The gold layer (`user_transactions` + `user_transaction_txs`) already folds
-- every LN payment's legs under one deduplicated row keyed by contract_id, so
-- membership in a 102_500-msat gold row identifies ALL legs of a probe payment
-- regardless of each leg's own amount. The cheap structural `<> 102_500` input
-- filter is kept as well: it needs no join and still excludes funding legs the
-- gold processor hasn't folded yet (the gold cursor trails the module cursors).
--
-- A genuine 102.5-sat payment would be swept up too, but that exact amount is
-- the deliberate probe marker; matching the existing totals/v12 assumption.
--
-- Redefining requires DROP + CREATE (a matview's query is immutable); the
-- rebuild scans the same rows a normal CONCURRENTLY refresh does.

-- Reusable predicate helper is not possible in a plain matview, so the
-- anti-join is inlined in both. `$tx` below is the outer `transactions` row.

------------------------------------------------------------------------------
-- federation_tx_kind_daily (stacked-by-type network chart)
------------------------------------------------------------------------------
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
      AND NOT EXISTS (
          SELECT 1
          FROM user_transaction_txs utt
                   JOIN user_transactions ut
                        ON ut.federation_id = utt.federation_id
                            AND ut.user_tx_key = utt.user_tx_key
          WHERE utt.federation_id = t.federation_id
            AND utt.txid = t.txid
            AND ut.amount_msat = 102500)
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

------------------------------------------------------------------------------
-- federation_tx_daily (overall network volume/count chart + per-fed stats)
-- Previously had NO probe exclusion at all; bring it in line.
------------------------------------------------------------------------------
DROP MATERIALIZED VIEW IF EXISTS federation_tx_daily;
CREATE MATERIALIZED VIEW federation_tx_daily AS
SELECT t.federation_id                                   AS federation_id,
       DATE(st.estimated_session_timestamp)              AS day,
       COUNT(DISTINCT t.txid)::bigint                    AS tx_count,
       COALESCE(SUM(ti.total_input_amount), 0)::bigint   AS volume_msat
FROM transactions t
         JOIN session_times st
              ON t.session_index = st.session_index
                  AND t.federation_id = st.federation_id
         JOIN (SELECT federation_id,
                      txid,
                      SUM(amount_msat) AS total_input_amount
               FROM transaction_inputs
               GROUP BY federation_id, txid) ti
              ON t.txid = ti.txid AND t.federation_id = ti.federation_id
WHERE st.estimated_session_timestamp IS NOT NULL
  AND ti.total_input_amount <> 102500
  AND NOT EXISTS (
      SELECT 1
      FROM user_transaction_txs utt
               JOIN user_transactions ut
                    ON ut.federation_id = utt.federation_id
                        AND ut.user_tx_key = utt.user_tx_key
      WHERE utt.federation_id = t.federation_id
        AND utt.txid = t.txid
        AND ut.amount_msat = 102500)
GROUP BY t.federation_id, DATE(st.estimated_session_timestamp);

CREATE UNIQUE INDEX federation_tx_daily_pk
    ON federation_tx_daily (federation_id, day);
