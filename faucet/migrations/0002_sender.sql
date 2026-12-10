-- Local mock sender (docs/architecture.md §5/§6): batches, batch membership,
-- per-asset mock input inventory and outpoint occupancy. Deterministic mock
-- RPC only — no real node, wallet or signing.
--
-- Note on 0001: its lock_hash_type comment lists "3=data2"; the real mapping
-- is 0=data 1=type 2=data1 4=data2 (3 is reserved). 0001 must not be edited
-- (applied migrations are checksum-verified), so the correction lives here.

-- One row per batch; the whole batch shares one mock tx hash (architecture §6).
CREATE TABLE IF NOT EXISTS batches (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    asset        TEXT    NOT NULL CHECK (asset IN ('ckb', 'cwbtc')),
    tx_hash      TEXT    NOT NULL UNIQUE,       -- deterministic mock tx hash
    tx_hex       BLOB    NOT NULL,              -- persisted mock tx bytes (JSON)
    -- batched (persisted, not yet accepted) -> broadcast -> confirmed
    status       TEXT    NOT NULL DEFAULT 'batched'
                 CHECK (status IN ('batched', 'broadcast', 'confirmed')),
    created_at   INTEGER NOT NULL,              -- unix seconds
    broadcast_at INTEGER,
    confirmed_at INTEGER
);

CREATE INDEX IF NOT EXISTS idx_batches_status ON batches (status, id);

-- Batch membership: one claim belongs to at most one batch. Nullable so rows
-- accepted before this migration stay readable and writable.
ALTER TABLE claims ADD COLUMN batch_id INTEGER REFERENCES batches (id);

CREATE INDEX IF NOT EXISTS idx_claims_batch ON claims (batch_id);

-- Simulated per-asset input inventory, seeded at startup by the sender
-- (deterministic outpoints from a seed string). amount_base: CKB units for
-- 'ckb', 8-decimal base units for 'cwbtc'.
CREATE TABLE IF NOT EXISTS mock_inputs (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    asset        TEXT    NOT NULL CHECK (asset IN ('ckb', 'cwbtc')),
    tx_hash      BLOB    NOT NULL,
    output_index INTEGER NOT NULL,
    amount_base  INTEGER NOT NULL,
    created_at   INTEGER NOT NULL,
    UNIQUE (tx_hash, output_index)
);

CREATE INDEX IF NOT EXISTS idx_mock_inputs_asset ON mock_inputs (asset, id);

-- Outpoint occupancy: the PRIMARY KEY is the last line of defence against one
-- mock input ever serving two batches (architecture §6: unique outpoint).
CREATE TABLE IF NOT EXISTS input_occupancies (
    batch_id     INTEGER NOT NULL REFERENCES batches (id),
    tx_hash      BLOB    NOT NULL,
    output_index INTEGER NOT NULL,
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (tx_hash, output_index)
);

CREATE INDEX IF NOT EXISTS idx_occupancies_batch ON input_occupancies (batch_id);
