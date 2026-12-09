-- Claim intake queue. One row per accepted claim; `request_id` UNIQUE gives
-- idempotent retries (same request_id + same normalized params returns the
-- original row instead of consuming quota twice). docs/architecture.md §6.
CREATE TABLE IF NOT EXISTS claims (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    asset            TEXT    NOT NULL CHECK (asset IN ('ckb', 'cwbtc')),
    request_id       TEXT    NOT NULL UNIQUE,
    -- recipient identity = normalized lock script (code_hash/hash_type/args),
    -- so legacy-short and CKB2021-full encodings of one key share one quota.
    address          TEXT    NOT NULL,             -- address as submitted (display only)
    lock_code_hash   BLOB    NOT NULL,
    lock_hash_type   INTEGER NOT NULL,             -- 0=data 1=type 2=data1 3=data2
    lock_args        BLOB    NOT NULL,
    -- exact integer amounts: CKB in CKB units (10_000/100_000/300_000),
    -- cWBTC in 8-decimal base units (100 cWBTC = 10_000_000_000).
    amount_base      INTEGER NOT NULL,
    source_ip        TEXT    NOT NULL,
    -- status extension point for the sender task: 'queued' -> batched/sent/confirmed.
    status           TEXT    NOT NULL DEFAULT 'queued',
    created_at       INTEGER NOT NULL              -- unix seconds
);

CREATE INDEX IF NOT EXISTS idx_claims_lock_time ON claims (asset, lock_hash_type, lock_code_hash, lock_args, created_at);
CREATE INDEX IF NOT EXISTS idx_claims_ip_time   ON claims (asset, source_ip, created_at);
CREATE INDEX IF NOT EXISTS idx_claims_status    ON claims (status, id);
