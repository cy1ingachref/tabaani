# Tabaani as a microservice

Tabaani is a live public-transport tracking service for Tunisia — GPS pings
from riders' phones are matched onto the rail network, and the server publishes
the resulting live vehicle states. This directory packages the runtime
(`services/api` + `services/matcher`) as a self-contained microservice with a
documented contract, so a downstream system (e.g. bleditn) can consume it as a
black box.

## Services

| Container | Binary | Role |
|---|---|---|
| `tabaani-redis` | redis:7-alpine | live-state pub/sub, matcher streams, sessions |
| `tabaani-api`   | `api` | REST/WS ingress, live-feed reads |
| `tabaani-matcher` | `matcher` | Redis-Streams worker: pings -> trip match -> live states |

## HTTP contract

All endpoints are relative to the api's `BIND_ADDR` (default `0.0.0.0:8080`).

| Method | Path | Description |
|---|---|---|
| GET | `/healthz` | 200 OK. Ingress/routing probe; does not require postgres. |
| GET | `/readyz` | 200 ok (live state) or 503 `degraded` (postgres unavailable). |
| GET | `/version` | `{"service":"api","git_sha":...,"version":...}` |
| GET | `/v1/live/feed` | JSON snapshot of the current live feed (`{vehicles:[...]}`). |
| GET | `/v1/live/stream` | SSE (`text/event-stream`): snapshot on connect, then `event: live` frames of `{vehicles:[...]}` as the matcher publishes updates. |
| GET | `/v1/stops/{id}/arrivals` | Arrivals for a stop id (uses the postgres dataset). |
| GET | `/v1/ingest` | WebSocket; riders' phones push `PingBatch` (protobuf). |
| GET | `/v1/live` | WebSocket; clients receive `LiveFrame` (protobuf) deltas. |

The wire contract for the WebSocket payloads lives in
`proto/tabaani/v1/transit.proto` (`PingBatch`, `Fix`, `LiveFrame`, `VehicleState`).
Each SSE `event: live` carries one complete `{vehicles:[...]}` frame (initial
snapshot, then matcher updates); it is not one event per vehicle.

## Runtime environment

| Variable | Required | Default | Purpose |
|---|---|---|---|
| `BIND_ADDR` | no | `0.0.0.0:8080` | api listen address |
| `REDIS_URL` | yes | | redis:// URL |
| `DATABASE_URL` | no | postgres://tabaani:***@127.0.0.1:55432/tabaani | Postgres (arrivals + /readyz) |
| `RUST_LOG` | no | `info` | tracing filter |
| `MATCHER_STREAM` | no | `pings:{default}` | matcher XREADGROUP stream |
| `MATCHER_CONSUMER_GROUP` | no | `matcher` | consumer group |
| `MATCHER_CONSUMER` | no | `matcher-1` | consumer name |
| `GTFS_DIR` | no | `data/gtfs/build/0.1.0-dev` | rail network for the matcher |

## Getting a live feed

1. `make data` — builds `data/gtfs/build/0.1.0-dev` (GTFS + shapes).
2. `make traces` — generates synthetic rider traces (optional, for the e2e gate).
3. `make replay` — scores the traces through the matcher (CI gate).
4. With the stack up, `curl localhost:8080/v1/live/feed` returns the live
   vehicle feed; `/v1/live/stream` streams deltas as Server-Sent Events.

## Consuming from bleditn

See `docs/tabaani-as-microservice.md` for the integration notes and the
compose override that wires tabaani behind bleditn's nginx gateway.
