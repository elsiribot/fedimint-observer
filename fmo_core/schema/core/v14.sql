-- Precomputed guardian outage timeline intervals (issue: guardian_health had
-- grown to multi-GB, and get_guardian_timeline re-derived the outage/lagging/
-- inoperable intervals from the full per-federation 60s-resolution poll slice
-- -- ~215k rows for a 30d window -- through a stack of window functions on
-- EVERY request, uncached, saturating the connection pool.
--
-- Instead we finalize the intervals for closed time once per refresh cycle
-- (guardians::refresh_guardian_intervals) and keep only the current, still-
-- changing tail live at query time. An interval over already-elapsed time never
-- changes, so this is exact -- no precision loss (unlike downsampling).
--
-- `kind` is 'offline' or 'lagging' for a specific guardian, or 'inoperable' for
-- the federation-wide sub-threshold windows; the latter has no single guardian,
-- so it uses the sentinel guardian_id = -1 (see INOPERABLE_GUARDIAN_ID).
-- start_time is inclusive, end_time exclusive (same convention as TimeInterval).
CREATE TABLE guardian_intervals (
    federation_id BYTEA     NOT NULL REFERENCES federations (federation_id),
    guardian_id   INTEGER   NOT NULL,
    kind          TEXT      NOT NULL,
    start_time    TIMESTAMP NOT NULL,
    end_time      TIMESTAMP NOT NULL,
    PRIMARY KEY (federation_id, guardian_id, kind, start_time)
);
-- Query-path lookup: all intervals of a federation overlapping a time window.
CREATE INDEX guardian_intervals_lookup
    ON guardian_intervals (federation_id, kind, start_time);

-- Per-federation watermark: intervals are finalized (stored above) for time
-- strictly before `finalized_through`; [finalized_through, now] is recomputed
-- live at query time. Advanced to the start of the current UTC day each refresh
-- cycle. Mirrors the session_times_progress / gold_progress cursor pattern.
CREATE TABLE guardian_interval_progress (
    federation_id     BYTEA     PRIMARY KEY REFERENCES federations (federation_id),
    finalized_through TIMESTAMP NOT NULL
);
