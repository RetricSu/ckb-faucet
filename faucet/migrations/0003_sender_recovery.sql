-- Sender restart / broadcast-fault recovery (docs/architecture.md §6).
-- Applied migrations must not be edited, so this only ADDS evidence and
-- replay-spacing columns to `batches`. A definite rejection (including an
-- input conflict) is marked by rejected_at IS NOT NULL instead of a widened
-- status CHECK constraint, so the table does not need a rebuild and existing
-- rows keep their meaning:
--   status stays 'batched'/'broadcast' (the tx was never proven on chain),
--   rejected_at + rejection_reason make the batch terminal for the recovery
--   loop while preserving the original hash, bytes and input occupancy for
--   human review. Claims of a rejected batch move to status 'failed' and are
--   never re-batched into a new transaction.

ALTER TABLE batches ADD COLUMN send_attempts   INTEGER NOT NULL DEFAULT 0; -- (re)sends of the persisted bytes
ALTER TABLE batches ADD COLUMN last_send_at    INTEGER;                    -- unix seconds of the last (re)send attempt
ALTER TABLE batches ADD COLUMN last_rpc_outcome TEXT;                      -- evidence: last observed RPC outcome
ALTER TABLE batches ADD COLUMN rejected_at     INTEGER;                    -- set => terminal definite rejection / input conflict
ALTER TABLE batches ADD COLUMN rejection_reason TEXT;                      -- evidence kept for human review
