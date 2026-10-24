-- Vacuum guardian_health after a fixed number of inserts instead of a fraction
-- of the table. The covering guardian_health indexes (see
-- guardians::ensure_guardian_health_indexes) only answer from the index alone
-- for heap pages the visibility map marks all-visible, which only VACUUM does.
-- With the default insert scale factor (0.2) a 30M-row append-only table is
-- vacuumed every ~6M inserts (~2 weeks of polls), so exactly the recent rows the
-- health endpoints read would still need heap fetches. 50k inserts is a few
-- hours of polls; vacuuming an append-only table only visits the new pages.
ALTER TABLE guardian_health SET (
    autovacuum_vacuum_insert_scale_factor = 0,
    autovacuum_vacuum_insert_threshold = 50000
);
