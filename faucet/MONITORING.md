# Optional internal queue statistics

Leave FAUCET_STATS_ADDR unset to disable. In Pudge mode set it to 127.0.0.1:9090 for local use, or bind to a dedicated internal port with network policy restricting access to the monitor. An invalid explicit address fails startup. Do not expose the unauthenticated stats listener via public ingress.

GET /api/stats returns version 1, sender_enabled and queue. The queue snapshot is refreshed every 15 seconds from a single SQLite aggregate query. It reports updated_at and claims grouped by asset and active state, with count and oldest_at in Unix seconds. Empty groups use zero. A null or stale snapshot indicates unavailable data.

HTTP reads only access the cache. Monitoring does not scan wallets, query RPC or Indexer, or report addresses or individual claims. An external monitor can independently query balances from public addresses.
