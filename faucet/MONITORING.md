# Optional internal monitoring endpoint

Leave FAUCET_STATS_ADDR unset for the default behaviour. In Pudge mode, set it to 127.0.0.1:9090 for local testing or a dedicated internal listener such as 0.0.0.0:9090 in a network-isolated namespace. Never route this port through the public ingress. It is unauthenticated and reports aggregate wallet inventory. Restrict access to the monitor. An invalid explicit bind address fails startup.

GET /api/stats returns version 1, sender_enabled, queue and wallets. Queue counts and oldest creation timestamps refresh every 15 seconds. Per-wallet inventory refreshes every 60 seconds after each scan. Timestamps are Unix seconds. Each wallet uses the sender's public lock and configuration with the existing inventory snapshot implementation. Capacity is measured in shannons and token base units are decimal strings (8 decimals). Available capacity includes typed cells; available_plain_shannons only includes plain cells. max_fundable_queued_claims describes the current candidate batch, not hypothetical future requests.

Missing, null or stale sections are unavailable, never assume zero. HTTP reads return cached aggregates only, with no keys, addresses, transaction IDs or claim details. The intake router is unchanged.
