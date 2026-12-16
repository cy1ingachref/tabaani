# Tabaani microservice — integration into BLEDI.TN

Tabaani is a live public-transport tracking service for Tunisia. bleditn's
`transit` service owns routing, stations and the map; it does **not** own live
vehicle tracking. Tabaani supplies the live feed (positions, trips, delays).
This document describes how to make tabaani consumable by bleditn as a
microservice.

## Architecture

```text
                    ┌─────────────────────────┐
 Browser / Flutter  │ bleditn web gateway :8080│
                    └────────────┬────────────┘
                         ┌────────┼────────┐
                         ▼        ▼        ▼
                transit :8000   accounts :3000   tabaani :8080
                routing :8081                    (live tracking)
                         ▼
                    data/ + redis
```

Tabaani exposes its own port (`8080`) and is reached from bleditn's gateway by
a new path prefix (below). It reuses the same backend: `api` (axum) + `matcher`
(Redis-Streams worker) + Redis.

## Manual integration (bleditn)

### 1. Compose

Tabaani is a separate repository, so build its image there (or use a published
image) and reference the tag from bleditn's `docker-compose.yml` (or a merged
compose override):

```bash
# from the tabaani repository root
docker build -f deploy/services/tabaani/Dockerfile -t tabaani:deploy .
```

```yaml
services:
  tabaani-redis:
    image: redis:7-alpine
    command: redis-server --appendonly no
    healthcheck:
      test: ["CMD", "redis-cli", "ping"]
      interval: 5s
      timeout: 3s
      retries: 10
    networks:
      - bledi

  tabaani-api:
    image: tabaani:deploy
    environment:
      BIND_ADDR: 0.0.0.0:8080
      REDIS_URL: redis://tabaani-redis:6379
      DATABASE_URL: postgres://tabaani:${TABAANI_DB_PASSWORD}@db:5432/tabaani
      RUST_LOG: info
    depends_on:
      tabaani-redis:
        condition: service_healthy
      db:
        condition: service_healthy
    expose:
      - "8080"
    networks:
      - bledi

  tabaani-matcher:
    image: tabaani:deploy
    entrypoint: ["/app/matcher"]
    environment:
      REDIS_URL: redis://tabaani-redis:6379
      MATCHER_STREAM: pings:{default}
      MATCHER_CONSUMER_GROUP: matcher
      MATCHER_CONSUMER: matcher-1
      RUST_LOG: info
      GTFS_DIR: /data/gtfs/0.1.0-dev
    volumes:
      # Absolute path to the dataset built by `make data` in the tabaani repo.
      - ${TABAANI_GTFS_DIR}:/data/gtfs/0.1.0-dev:ro
    depends_on:
      tabaani-redis:
        condition: service_healthy
    networks:
      - bledi

networks:
  bledi:
    external: true
```

### 2. Gateway routing (`apps/web-react/nginx.conf`)

In bleditn's nginx gateway, add a location that proxies tabaani to the
`tabaani-api` container. The trailing `/` on `proxy_pass` strips the
`/api/tabaani/` prefix so the service receives its own `/v1/...` paths:

```nginx
# tabaani (live tracking) — added to apps/web-react/nginx.conf
location ^~ /api/tabaani/ {
    proxy_pass ${TABAANI_URL}/;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header Host $host;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_set_header X-Forwarded-For $remote_addr;
    proxy_set_header X-Forwarded-Proto $scheme;
}
```

> The existing gateway routes `/api/v1/` to `transit`. Tabaani is a separate
> service, so keep its path prefix distinct (`/api/tabaani/`). Add `TABAANI_URL`
> to the nginx `envsubst` variable list; the SSE endpoint is plain HTTP, so no
> websocket upgrade is needed to consume the live feed.

### 3. React client

The React app calls tabaani through the same-origin gateway prefix, which also
keeps it inside the existing CSP `connect-src 'self'` allowlist:

```ts
// src/tabaani.ts  (new)
const TABAANI = import.meta.env.VITE_TABAANI_URL ?? "";

export async function liveFeed() {
  const r = await fetch(`${TABAANI}/api/tabaani/v1/live/feed`);
  if (!r.ok) throw new Error(`tabaani /v1/live/feed: ${r.status}`);
  return r.json();
}

export async function* liveStream() {
  const res = await fetch(`${TABAANI}/api/tabaani/v1/live/stream`);
  if (!res.ok) throw new Error(`tabaani /v1/live/stream: ${res.status}`);
  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  const parseFrame = (raw) => {
    let event = "";
    let data = "";
    for (const line of raw.split(/\r?\n/)) {
      if (line.startsWith("event:")) event = line.slice(6).trim();
      else if (line.startsWith("data:")) {
        data += (data ? "\n" : "") + line.slice(5).trimStart();
      }
    }
    return event === "live" && data ? JSON.parse(data) : null;
  };
  while (true) {
    const { done, value } = await reader.read();
    buffer += decoder.decode(value ?? new Uint8Array(), { stream: !done });
    const parts = buffer.split(/\r?\n\r?\n/);
    buffer = parts.pop() ?? "";
    for (const part of parts) {
      const frame = parseFrame(part);
      if (frame) yield frame;
    }
    if (done) break;
  }
  const frame = parseFrame(buffer);
  if (frame) yield frame;
}
```

Each `event: live` frame has a complete `{vehicles:[...]}` payload (snapshot on
connect, then matcher updates), not one event per vehicle.

Leave `VITE_TABAANI_URL` unset for same-origin access; set it only for a different
origin (and widen `connect-src` accordingly).

> The `/v1/live/stream` endpoint (added to `services/api`) is the intended
> client surface: it needs no protobuf and no WebSocket upgrade.

## Contract summary for the downstream consumer

* **Discovery** — `GET /version` returns `{"service":"api","version":...,"git_sha":...}`; `GET /healthz` and `GET /readyz` implement the standard liveness/readiness contract (`/readyz` degrades 503 when Postgres is unreachable).
* **Live feed** — `GET /v1/live/feed` (JSON snapshot) and `GET /v1/live/stream` (SSE) are the only endpoints the frontend needs. The WebSocket `/v1/live` is provided for the existing protobuf clients.
* **Ingest** — `GET /v1/ingest` upgrades to WebSocket and accepts `PingBatch` (protobuf). The upstream client owns the session token; tabaani never persists device ids.
* **Arrivals** — `GET /v1/stops/{id}/arrivals` is the only endpoint that reads the Postgres dataset (stops/routes); it is optional for a pure live-tracking microservice.

## Building and running

```bash
# build the microservice images
docker compose -f deploy/services/tabaani/docker-compose.yaml build

# run the stack (redis + api + matcher)
docker compose -f deploy/services/tabaani/docker-compose.yaml up

# run end-to-end (redis + postgres required)
make test
```

The microservice images are built and verified by the tabaani CI workflow
(`.github/workflows/tabaani.yml`).
