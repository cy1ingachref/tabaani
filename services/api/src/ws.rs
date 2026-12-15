//! WebSocket handlers: `/v1/ingest` (pings up) and `/v1/live` (vehicle states
//! down), both speaking the protobuf contract in `proto/tabaani/v1`.

use axum::body::Body;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use futures_util::StreamExt;
use serde_json::json;
use std::convert::Infallible;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::pb::{LiveFrame, PingBatch};
use crate::state::StoredVehicle;
use crate::AppState;

/// Cap a single batch so a malformed client cannot exhaust memory.
const MAX_BATCH_BYTES: usize = 64 * 1024;

pub async fn ingest_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| ingest_loop(socket, state))
}

async fn ingest_loop(mut socket: WebSocket, state: AppState) {
    // Track per-connection sequence numbers so retries never double-count.
    let mut last_seq_end: u32 = 0;
    while let Some(Ok(msg)) = socket.next().await {
        let Message::Binary(bytes) = msg else {
            let _ = socket
                .send(Message::Text(
                    "{\"error\":\"expected binary protobuf PingBatch\"}\n".into(),
                ))
                .await;
            continue;
        };
        if bytes.len() > MAX_BATCH_BYTES {
            let _ = socket
                .send(Message::Text("{\"error\":\"batch too large\"}\n".into()))
                .await;
            continue;
        }
        match PingBatch::decode(&bytes) {
            Ok(batch) => {
                let end = batch.seq_start.saturating_add(batch.fixes.len() as u32);
                if end <= last_seq_end && !batch.fixes.is_empty() {
                    tracing::debug!(session = %batch.session_token, "duplicate batch ignored");
                    continue;
                }
                match enqueue(&state, &batch).await {
                    Ok(n) => {
                        tracing::info!(
                            session = %batch.session_token,
                            fixes = n,
                            "enqueued"
                        );
                        let _ = socket
                            .send(Message::Text(format!("{{\"accepted\":{n}}}\n").into()))
                            .await;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "enqueue failed");
                        let _ = socket
                            .send(Message::Text("{\"error\":\"enqueue failed\"}\n".into()))
                            .await;
                    }
                }
                last_seq_end = end;
            }
            Err(e) => {
                tracing::debug!(error = %e, "malformed batch");
                let _ = socket
                    .send(Message::Text("{\"error\":\"malformed batch\"}\n".into()))
                    .await;
            }
        }
    }
}

/// Push a batch onto the matcher stream. Uses Redis Streams XADD so multiple
/// matcher replicas share the work through a consumer group.
///
/// Wire convention (see `Fix` in proto): the FIRST fix in a batch carries
/// absolute lat/lon/timestamp; every later fix carries deltas from its
/// predecessor. That keeps the payload small while making every batch
/// self-describing, so no out-of-band origin is needed.
async fn enqueue(state: &AppState, batch: &PingBatch) -> anyhow::Result<usize> {
    let client = redis::Client::open(state.redis_url())?;
    let mut conn = client.get_multiplexed_async_connection().await?;
    let payload = batch.encode();
    let _: String = redis::cmd("XADD")
        .arg("pings:{default}")
        .arg("*")
        .arg("token")
        .arg(&batch.session_token)
        .arg("seq_start")
        .arg(batch.seq_start)
        .arg("dataset_version")
        .arg(&batch.dataset_version)
        .arg("payload")
        .arg(&payload)
        .query_async(&mut conn)
        .await?;
    Ok(payload.len())
}

/// Live feed: subscribe to route-scoped pub/sub channels and forward deltas.
pub async fn live_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| live_loop(socket, state))
}

async fn live_loop(mut socket: WebSocket, state: AppState) {
    let client = match redis::Client::open(state.redis_url()) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "live: bad redis url");
            return;
        }
    };
    let Ok(conn) = client.get_async_pubsub().await else {
        return;
    };
    let mut pubsub = conn;
    // A single catch-all channel keeps v1 simple; routes are filtered client-side.
    if let Err(e) = pubsub.subscribe("live:all").await {
        tracing::warn!(error = %e, "live: subscribe failed");
        return;
    }
    let mut stream = pubsub.into_on_message();

    // Send the current snapshot first so a fresh client is not blank.
    let frame = snapshot(&state).await.unwrap_or_default();
    let encoded: Bytes = frame.encode().into();
    if socket.send(Message::Binary(encoded)).await.is_err() {
        return;
    }

    while let Some(msg) = stream.next().await {
        let payload: Bytes = msg.get_payload_bytes().to_vec().into();
        if socket.send(Message::Binary(payload)).await.is_err() {
            return;
        }
    }
}

/// Build a `LiveFrame` from the Redis live-state hashes.
pub async fn snapshot(state: &AppState) -> anyhow::Result<LiveFrame> {
    let client = redis::Client::open(state.redis_url())?;
    let mut conn = client.get_multiplexed_async_connection().await?;
    let ids: Vec<String> = redis::cmd("SMEMBERS")
        .arg("veh:ids")
        .query_async(&mut conn)
        .await?;
    let mut vehicles = Vec::with_capacity(ids.len());
    for vid in ids {
        let key = format!("veh:{vid}");
        let json: Option<String> = redis::cmd("GET").arg(&key).query_async(&mut conn).await?;
        let Some(json) = json else { continue };
        if let Ok(v) = serde_json::from_str::<StoredVehicle>(&json) {
            vehicles.push(v.into_state());
        }
    }
    Ok(LiveFrame { vehicles })
}

fn frame_to_value(frame: &LiveFrame) -> serde_json::Value {
    let vehicles: Vec<StoredVehicle> = frame
        .vehicles
        .iter()
        .map(StoredVehicle::from_state)
        .collect();
    json!({ "vehicles": vehicles })
}

/// Live-feed snapshot as a JSON value, matching the WebSocket `LiveFrame` shape
/// (`{ "vehicles": [...] }`). Served by the REST endpoints and as the initial
/// frame of the SSE stream.
pub async fn live_snapshot_value(state: &AppState) -> serde_json::Value {
    match snapshot(state).await {
        Ok(frame) => frame_to_value(&frame),
        Err(e) => {
            tracing::warn!(error = %e, "live snapshot failed (using empty feed)");
            json!({ "vehicles": [] })
        }
    }
}

/// `GET /v1/live/feed` — JSON snapshot of the live feed.
pub async fn live_feed(State(state): State<AppState>) -> impl IntoResponse {
    let value = live_snapshot_value(&state).await;
    (StatusCode::OK, Json(value))
}

/// `GET /v1/live/stream` — Server-Sent Events stream of live vehicle frames.
///
/// A snapshot is sent on connect, then each `live:all` pub/sub payload is
/// decoded and forwarded as one `event: live` JSON frame (`{"vehicles":[...]}`).
pub async fn live_stream(State(state): State<AppState>) -> Response {
    let redis_url = state.redis_url().to_owned();
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(16);

    let client = match redis::Client::open(redis_url) {
        Ok(c) => c,
        Err(e) => {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("live stream: redis unavailable ({e})"),
            );
        }
    };
    let mut pubsub = match client.get_async_pubsub().await {
        Ok(p) => p,
        Err(e) => {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("live stream: pubsub unavailable ({e})"),
            );
        }
    };
    if let Err(e) = pubsub.subscribe("live:all").await {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("live stream: subscribe failed ({e})"),
        );
    }

    let snapshot = live_snapshot_value(&state).await;
    let snapshot_event = match sse_live_event(&snapshot) {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::warn!(error = %e, "live stream snapshot serialize failed");
            Bytes::from("event: live\ndata: {\"vehicles\":[]}\n\n")
        }
    };

    tokio::spawn(async move {
        if tx.send(Ok(snapshot_event)).await.is_err() {
            return;
        }

        let mut stream = pubsub.into_on_message();
        while let Some(msg) = stream.next().await {
            let payload = msg.get_payload_bytes();
            if payload.is_empty() {
                continue;
            }
            let frame = match LiveFrame::decode(payload) {
                Ok(f) => f,
                Err(e) => {
                    tracing::debug!(error = %e, "live stream decode rejected");
                    continue;
                }
            };
            let value = frame_to_value(&frame);
            let event = match sse_live_event(&value) {
                Ok(bytes) => bytes,
                Err(e) => {
                    tracing::debug!(error = %e, "live stream frame serialize failed");
                    continue;
                }
            };
            if tx.send(Ok(event)).await.is_err() {
                break;
            }
        }
    });

    let body = Body::from_stream(ReceiverStream::new(rx));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(body)
        .expect("live stream response")
}

fn sse_live_event(value: &serde_json::Value) -> Result<Bytes, serde_json::Error> {
    let payload = serde_json::to_string(value)?;
    Ok(Bytes::from(format!("event: live\ndata: {payload}\n\n")))
}

fn error_response(status: StatusCode, msg: &str) -> Response {
    let body = json!({ "error": "live stream unavailable", "message": msg });
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_string(&body).unwrap_or_else(
            |_| "{\"error\":\"json encode failed\"}".to_string(),
        )))
        .expect("error response")
}
