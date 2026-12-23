# statuspage

A tiny, self-contained, config-driven public status page server backed by **VictoriaMetrics** or **Prometheus** (via standard `/api/v1/query` PromQL).

Extracted and generalized from Gothab's `gothab-status` server so any project can share the same uptime UI, recording-rule architecture, drill-down timelines, JSON API, and incident banner workflow.

## Features

- **Live service health** grouped by category, combining scrape `up` (with `standard` or `fleet` policies), optional exporter subject-health folds (`pg_up`, `redis_up`), Kubernetes Deployment replica counts (`kube-state-metrics`), and composable PromQL signals (`probe`, `boolean_down`, `degrade_when_gt`, `ordinal`, and freshness-gated `fresh_gauge`).
- **30-day, 90-day, and 1-year uptime strips** powered by a precomputed recording rule (`status:service_up`, evaluated every 15s) with sample-count-weighted multi-series aggregation and UTC civil-day alignment.
- **Per-day drill-down timelines** (`/components/{slug}/days/YYYY-MM-DD`) at native scrape resolution (15s), with bounded single-flight caching and optional deploy start/end window overlays.
- **Graceful degraded mode:** if the metrics backend becomes unreachable, serves the last completed historical days with `Uncertain` live badges rather than crashing.
- **Incident banner API** (`POST /api/incidents`) with constant-time Bearer token auth, fail-closed `503` when unconfigured, and atomic JSON state persistence.
- **Public JSON endpoints:** `GET /api/status` (`schema_version: 2`), `GET /api/deploys` (`schema_version: 1`), and `GET /healthz`.

## Quick start

```bash
# Validate a config file
cargo run -- --config examples/spacetraders.toml --check-config

# Run locally against VictoriaMetrics or Prometheus
STATUSPAGE_ADMIN_TOKEN=secret \
  cargo run -- \
    --config examples/spacetraders.toml \
    --listen 127.0.0.1:8090 \
    --vm-url http://127.0.0.1:8428 \
    --state-file /tmp/statuspage-incident.json
```

## CLI & environment variables

| Flag | Env var | Default | Purpose |
| --- | --- | --- | --- |
| `--config, -c` | `STATUSPAGE_CONFIG` | *(required)* | Path to TOML configuration file |
| `--listen` | `STATUSPAGE_LISTEN` | `127.0.0.1:8090` | Bind address |
| `--vm-url` | `STATUSPAGE_VM_URL` | `metrics.url` in config | VictoriaMetrics / Prometheus base URL |
| `--state-file` | `STATUSPAGE_STATE_FILE` | *(none)* | JSON file persisting the active incident banner |
| `--banner-max-stale-secs` | — | `banner.max_stale_secs` (`21600`) | Max age before an un-updated active banner hides |
| `--check-config` | — | `false` | Validate config & branding assets and exit |

Bearer token for `POST /api/incidents` is read from the env var named by `banner.admin_token_env` (default `STATUSPAGE_ADMIN_TOKEN`). When unset or empty, `POST /api/incidents` fails closed with `503`.

## Examples

- `examples/spacetraders.toml` & `examples/spacetraders-recording.yml` — SpaceTraders public status page + recording rules.
- `examples/gothab.toml` — Full Gothab configuration demonstrating multi-deployment services, synthetic canaries, ordinal provider health, subject-health folds, and deploy markers.
