# Optional queue statistics

Set `FAUCET_STATS_ENABLED=true` on the Faucet process and restart it to register `GET /api/stats` on the existing HTTP listener (default port 3000). For Compose deployments, set it in `faucet/.env` and run `docker compose up -d --no-build` to apply the change. The default is false. With the flag off, the route is absent and no statistics task runs. The previous experimental `FAUCET_STATS_ADDR` setting is unused.

This route has no authentication. An ingress forwarding all paths will also forward /api/stats. To keep it private, deny the path at every public ingress including direct ALB access before enabling it. Scrape through the existing internal Service. The example ingress config [`deploy/nginx.conf.example`](deploy/nginx.conf.example) explicitly returns `404` for `/api/stats` on public ingress.

`/api/stats` responses carry `Cache-Control: no-store` and the shared security headers, and pass through the shared access-log middleware. Because monitoring scrapes are periodic and `/api/stats` is classified as a low-noise path, its access log lines are emitted at `debug` level (not shown under the default `faucet=info` filter, so scrapes do not spam INFO logs).

The response contains version 1 and queue. The snapshot refreshes every 15 seconds using a single SQLite aggregate query. It reports updated_at and claims grouped by asset and active state (queued, batched, broadcast), with count and oldest_at in Unix seconds. Empty groups use zero. A null or stale snapshot indicates unavailable data.

HTTP reads only access the cache. No wallet scans, RPC calls, addresses or individual claims are included.
