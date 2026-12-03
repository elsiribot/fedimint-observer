-- Hourly activity rollups backing the aggregated activity page
-- (`POST /federations/activity/aggregate`), which re-buckets one source by
-- day, week, month, hour of day or day of week in a caller-chosen time zone.
-- Hour-of-day and local-time buckets cannot be derived from the daily rollups,
-- so the hourly grain becomes the source of truth and the daily kind rollup is
-- derived from it.
--
-- Refresh cost: classifying every raw fedimint tx is by far the most expensive
-- step of a refresh cycle (minutes on a large database), so it must not run
-- twice. `federation_tx_kind_hourly` takes over that scan from
-- `federation_tx_kind_daily`, which is redefined as a cheap aggregate over the
-- hourly view. The hourly view must therefore be refreshed first (see
-- `refresh_views_inner`).

------------------------------------------------------------------------------
-- federation_tx_kind_hourly: raw fedimint txs per (federation, hour, kind).
--
-- Same classification and 102.5-sat probe exclusion as the v13
-- `federation_tx_kind_daily`, except that lightning is split by module (`ln`
-- vs `lnv2`) so the activity page can break activity down per module. `hour`
-- is UTC (`session_times.estimated_session_timestamp` is a UTC timestamp).
------------------------------------------------------------------------------
DROP MATERIALIZED VIEW IF EXISTS federation_tx_kind_daily;

CREATE MATERIALIZED VIEW federation_tx_kind_hourly AS
WITH tx_kinds AS (
    SELECT t.federation_id                                    AS federation_id,
           date_trunc('hour', st.estimated_session_timestamp) AS hour,
           CASE
               WHEN (i.kinds && ARRAY['lnv2']) OR (o.kinds && ARRAY['lnv2']) THEN 'lnv2'
               WHEN (i.kinds && ARRAY['ln']) OR (o.kinds && ARRAY['ln']) THEN 'ln'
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
               END                                            AS kind,
           COALESCE(i.amt, 0)                                 AS volume_msat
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
       hour,
       kind,
       COUNT(*)::bigint                      AS tx_count,
       COALESCE(SUM(volume_msat), 0)::bigint AS volume_msat
FROM tx_kinds
GROUP BY federation_id, hour, kind;

-- Unique index enables REFRESH MATERIALIZED VIEW CONCURRENTLY and serves the
-- per-federation filter of the aggregate endpoint.
CREATE UNIQUE INDEX federation_tx_kind_hourly_pk
    ON federation_tx_kind_hourly (federation_id, hour, kind);

------------------------------------------------------------------------------
-- federation_tx_kind_daily: unchanged columns, kinds and values, now folded
-- from the hourly view (`ln`/`lnv2` merge back into `lightning`).
------------------------------------------------------------------------------
CREATE MATERIALIZED VIEW federation_tx_kind_daily AS
SELECT federation_id,
       hour::date                                                    AS day,
       CASE WHEN kind IN ('ln', 'lnv2') THEN 'lightning' ELSE kind END AS kind,
       SUM(tx_count)::bigint                                         AS tx_count,
       SUM(volume_msat)::bigint                                      AS volume_msat
FROM federation_tx_kind_hourly
GROUP BY 1, 2, 3;

CREATE UNIQUE INDEX federation_tx_kind_daily_pk
    ON federation_tx_kind_daily (federation_id, day, kind);

------------------------------------------------------------------------------
-- user_tx_hourly: deduplicated user transactions per (federation, hour, kind).
--
-- Unlike `user_tx_daily` this drops the 102.5-sat probe payments, so both
-- grains of the activity page exclude the prober the same way. `hour` is a
-- UTC timestamp, like `federation_tx_kind_hourly.hour`.
------------------------------------------------------------------------------
CREATE MATERIALIZED VIEW user_tx_hourly AS
SELECT federation_id,
       date_trunc('hour', first_timestamp AT TIME ZONE 'UTC') AS hour,
       kind,
       COUNT(*)::bigint                                       AS tx_count,
       COALESCE(SUM(amount_msat), 0)::bigint                  AS volume_msat
FROM user_transactions
WHERE first_timestamp IS NOT NULL
  AND amount_msat IS DISTINCT FROM 102500
GROUP BY 1, 2, 3;

CREATE UNIQUE INDEX user_tx_hourly_pk
    ON user_tx_hourly (federation_id, hour, kind);
