-- Sender mode isolation between the local mock sender and the real Pudge
-- CKB sender (docs/architecture.md §5/§6; task 接入原生 CKB 真实发放). A
-- database is EITHER a local-mock sender database OR a real Pudge CKB sender
-- database, never both:
--   * startup claims the mode marker here; a conflicting marker refuses startup;
--   * real mode additionally refuses any database that already holds mock
--     input inventory (mock_inputs rows);
--   * mock mode refuses a database already claimed for real Pudge sends.
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
