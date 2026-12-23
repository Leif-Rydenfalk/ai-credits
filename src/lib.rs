//! An OpenAI-compatible address in front of your own models, paid from prepaid credits.
pub mod ledger;
pub mod mpesa;
use axum::{body::{Body, Bytes}, extract::{DefaultBodyLimit, Path, State}, http::{header, HeaderMap, StatusCode}, response::{Html, IntoResponse, Response}, routing::{get, post}, Json, Router};
use futures_util::StreamExt;
use ledger::{hash, random, show, Error, Ledger};
use mpesa::{Answer, Mpesa};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use tokio::sync::{mpsc, Semaphore};

/// One model you run. Prices are micros of the currency for a million tokens, so 40 KES is 40000000.
#[derive(Deserialize, Clone)]
pub struct Model { pub id: String, pub url: String, #[serde(default)] pub upstream_id: Option<String>, pub input: i64, pub output: i64, #[serde(default = "most")] pub max_output: i64, #[serde(default = "four")] pub at_once: usize }
fn most() -> i64 { 1024 }
fn four() -> usize { 4 }

pub struct App {
    pub ledger: Ledger, pub models: Vec<(Model, Arc<Semaphore>)>, pub mpesa: Option<Mpesa>, pub currency: String,
    /// A token for another payment cell (cards) that reports money it received. None: no such address.
    pub operator: Option<String>, pub http: reqwest::Client, pub phone_key: String,
}
type S = State<Arc<App>>;
pub fn now() -> i64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) }

pub struct No(StatusCode, &'static str, String);
impl IntoResponse for No { fn into_response(self) -> Response { (self.0, Json(json!({"error": {"message": self.2, "type": self.1, "code": self.1}}))).into_response() } }
fn no(s: u16, code: &'static str, m: impl Into<String>) -> No { No(StatusCode::from_u16(s).unwrap(), code, m.into()) }
impl From<Error> for No {
    fn from(e: Error) -> No {
        match e {
            Error::NotEnough { free, need } => no(402, "insufficient_credits", format!("This needs up to {} and {} is free. Top up at /v1/topups.", show(need), show(free))),
            Error::Unknown => no(401, "invalid_api_key", "Unknown key or number."),
            Error::Limit(m) => no(429, "limit", m),
            Error::Db(m) => { eprintln!("ledger: {m}"); no(500, "server_error", "Something went wrong here. Nothing was charged.") }
        }
    }
}
type Out<T> = Result<T, No>;

pub fn app(a: Arc<App>) -> Router {
    Router::new()
        .route("/", get(|| async { Html(include_str!("page.html")) }))
        .route("/health", get(|| async { Json(json!({"ok": true})) }))
        .route("/v1/models", get(models)).route("/v1/accounts", post(account)).route("/v1/credits", get(credits).post(credit))
        .route("/v1/topups", post(topup)).route("/v1/topups/{id}", get(topup_state)).route("/hooks/mpesa/{hook}", post(hook))
        .route("/v1/chat/completions", post(chat))
        .layer(DefaultBodyLimit::max(256 * 1024)).with_state(a)
}
fn bearer(h: &HeaderMap) -> &str { h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).unwrap_or("") }
fn who(a: &App, h: &HeaderMap) -> Out<String> { Ok(a.ledger.account_of(bearer(h))?) }

async fn models(State(a): S) -> Json<Value> {
    Json(json!({"object": "list", "data": a.models.iter().map(|(m, _)| json!({"id": m.id, "object": "model", "owned_by": "self-hosted", "currency": a.currency,
        "price_per_million_input": show(m.input), "price_per_million_output": show(m.output), "max_output": m.max_output})).collect::<Vec<_>>()}))
}
async fn account(State(a): S) -> Out<Json<Value>> {
    if a.ledger.accounts_since(now() - 3600)? >= 300 { return Err(no(429, "limit", "Many new accounts this hour. Try again later.")); }
    let (id, key) = a.ledger.create(0, now())?;
    Ok(Json(json!({"account": id, "key": key, "note": "Save the key. It is shown once and cannot be recovered."})))
}
async fn credits(State(a): S, h: HeaderMap) -> Out<Json<Value>> {
    let id = who(&a, &h)?; let (b, held) = a.ledger.balance(&id)?;
    Ok(Json(json!({"account": id, "currency": a.currency, "balance": show(b), "free": show(b - held), "balance_micros": b, "held_micros": held})))
}
#[derive(Deserialize)] struct Credit { account: String, micros: i64, reference: String }
/// A card payment, reported by the payment cell that checked it
async fn credit(State(a): S, h: HeaderMap, Json(c): Json<Credit>) -> Out<Json<Value>> {
    // compared as hashes, so the time it takes says nothing about the token
    if !a.operator.as_deref().is_some_and(|t| hash(t) == hash(bearer(&h))) { return Err(no(403, "forbidden", "Not allowed.")); }
    if c.reference.is_empty() || c.reference.len() > 200 { return Err(no(400, "bad_request", "A reference has 1 to 200 characters.")); }
    Ok(Json(json!({"credited": a.ledger.credit(&c.account, c.micros, &c.reference, now())?})))
}

#[derive(Deserialize)] struct Topup { phone: String, amount: i64 }
async fn topup(State(a): S, h: HeaderMap, Json(t): Json<Topup>) -> Out<Json<Value>> {
    let id = who(&a, &h)?;
    let Some(m) = &a.mpesa else { return Err(no(503, "not_set_up", "M-Pesa is not set up here yet.")) };
    let phone = mpesa::phone(&t.phone).ok_or(no(400, "bad_phone", "Write a Kenyan mobile number, like 0712 345 678."))?;
    if !(10..=20_000).contains(&t.amount) { return Err(no(400, "bad_amount", "Choose between 10 and 20000 shillings, without cents.")); }
    let hook = random("");
    let pay = a.ledger.topup_new(&id, t.amount, 1_000_000, &hash(&format!("{}{phone}", a.phone_key)), &hook, now())?;
    match m.ask(&phone, t.amount, &hook).await {
        Ok(Some(r)) => a.ledger.topup_asked(&pay, &r)?,
        Ok(None) => {}
        Err(e) => { a.ledger.topup_failed(&pay, &e)?; return Err(no(502, "mpesa", format!("{e}. Nothing was paid."))); }
    }
    Ok(Json(json!({"id": pay, "state": "asked", "test": true, "next": "Confirm with your PIN on the phone, then ask /v1/topups/ID."})))
}
async fn topup_state(State(a): S, h: HeaderMap, Path(id): Path<String>) -> Out<Json<Value>> {
    let me = who(&a, &h)?; let t = a.ledger.topup(&id)?;
    if t.account != me { return Err(Error::Unknown.into()); }
    Ok(Json(json!({"id": t.id, "state": if t.state == "new" { "asked" } else { &t.state }, "amount": t.amount, "why": t.why})))
}
/// Safaricom reports here. The address is a secret made for one payment; anything else that arrives changes nothing.
async fn hook(State(a): S, Path(secret): Path<String>, body: Bytes) -> Response {
    let ok = || Json(json!({"ResultCode": 0, "ResultDesc": "Accepted"})).into_response();
    let Ok(mut t) = a.ledger.topup_by_hook(&secret) else { return StatusCode::NOT_FOUND.into_response() };
    let Ok(v) = serde_json::from_slice::<Value>(&body) else { return StatusCode::BAD_REQUEST.into_response() };
    // the report can overtake the answer to our own request
    if t.provider_ref.is_empty() { if let Some(r) = v["Body"]["stkCallback"]["CheckoutRequestID"].as_str().filter(|r| !r.is_empty() && r.len() <= 100) { let _ = a.ledger.topup_asked(&t.id, r); t.provider_ref = r.into(); } }
    let done = match mpesa::read(&v, &t.provider_ref) {
        Some(Answer::Paid { amount, receipt }) if amount == t.amount => a.ledger.topup_paid(&t.id, &receipt, now()).map(|_| ()),
        Some(Answer::Paid { amount, .. }) => { eprintln!("payment {}: asked {}, reported {amount}; a person must look", t.id, t.amount); Ok(()) }
        Some(Answer::No(why)) => a.ledger.topup_failed(&t.id, &why),
        None => return StatusCode::BAD_REQUEST.into_response(),
    };
    match done { Ok(()) => ok(), Err(Error::Db(e)) => { eprintln!("payment {}: {e}", t.id); StatusCode::INTERNAL_SERVER_ERROR.into_response() } Err(e) => { eprintln!("payment {}: {e:?}", t.id); ok() } }
}

fn cost(m: &Model, i: i64, o: i64) -> i64 {
    let x = i.max(0) as i128 * m.input as i128 + o.max(0) as i128 * m.output as i128;
    ((x + 999_999) / 1_000_000).min(i64::MAX as i128) as i64
}
/// Only fields we know go on, and only text: a picture address would make our computer open it.
fn clean(v: &Value, m: &Model) -> Result<(Value, i64, bool), &'static str> {
    let msgs = v["messages"].as_array().filter(|a| !a.is_empty() && a.len() <= 500).ok_or("messages is missing")?;
    for x in msgs {
        let c = &x["content"];
        let text = c.is_string() || (c.is_null() && x.get("tool_calls").is_some()) || c.as_array().is_some_and(|p| p.iter().all(|p| p["type"] == "text" && p["text"].is_string()));
        if !x["role"].is_string() || !text { return Err("each message needs a role and text"); }
    }
    if v.get("n").is_some_and(|n| n != 1) { return Err("n must be 1"); }
    let want = v.get("max_completion_tokens").or(v.get("max_tokens")).filter(|x| !x.is_null());
    let max = match want { None => m.max_output.min(512), Some(x) => x.as_i64().filter(|x| *x > 0).ok_or("max_tokens is a number above 0")?.min(m.max_output) };
    let stream = v["stream"].as_bool().unwrap_or(false);
    let mut o = Map::new();
    for k in ["messages", "temperature", "top_p", "stop", "seed", "response_format", "tools", "tool_choice", "presence_penalty", "frequency_penalty"] { if let Some(x) = v.get(k) { o.insert(k.into(), x.clone()); } }
    o.insert("model".into(), json!(m.upstream_id.as_ref().unwrap_or(&m.id))); o.insert("max_tokens".into(), json!(max)); o.insert("stream".into(), json!(stream));
    if stream { o.insert("stream_options".into(), json!({"include_usage": true})); }
    Ok((Value::Object(o), max, stream))
}

async fn chat(State(a): S, h: HeaderMap, body: Bytes) -> Out<Response> {
    let id = who(&a, &h)?;
    let v: Value = serde_json::from_slice(&body).map_err(|_| no(400, "bad_request", "The body is not JSON."))?;
    let (m, gate) = a.models.iter().find(|(m, _)| v["model"] == m.id).cloned().ok_or(no(404, "model_not_found", "No such model here. See /v1/models."))?;
    let (up, max, stream) = clean(&v, &m).map_err(|e| no(400, "bad_request", e))?;
    if a.ledger.running(&id)? >= 3 { return Err(no(429, "limit", "Three requests at a time for one account.")); }
    let slot = gate.try_acquire_owned().map_err(|_| no(503, "busy", "The model is busy. Try again in a moment. Nothing was charged."))?;
    // a token is at least one byte, so this is the most it can cost; what is not used is given back
    let hold = a.ledger.hold(&id, cost(&m, body.len() as i64 + 1000, max), now())?;
    let guess = body.len() as i64 / 4;
    // in its own task: a caller who hangs up must not leave the money set aside
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
    let (first, started) = tokio::sync::oneshot::channel::<Result<(), No>>();
    let b = a.clone();
    tokio::spawn(async move {
        let _slot = slot;
        let end = |c: i64| if let Err(e) = b.ledger.settle(&hold, c, now()) { eprintln!("settle {hold}: {e:?}") };
        let r = b.http.post(format!("{}/v1/chat/completions", m.url.trim_end_matches('/'))).json(&up).send().await;
        let r = match r { Ok(r) if r.status().is_success() => r, r => {
            eprintln!("{}: {}", m.id, r.map(|r| r.status().to_string()).unwrap_or_else(|e| e.without_url().to_string()));
            end(0); let _ = first.send(Err(no(502, "model_error", "The model did not answer. Nothing was charged."))); return; } };
        let mut s = r.bytes_stream();
        if !stream {
            let mut buf = Vec::new();
            while let Some(Ok(c)) = s.next().await { buf.extend_from_slice(&c); if buf.len() > 8 << 20 { break; } }
            let Some(v) = serde_json::from_slice::<Value>(&buf).ok().filter(|v| v["choices"].is_array()) else { end(0); let _ = first.send(Err(no(502, "model_error", "The model broke off. Nothing was charged."))); return; };
            end(cost(&m, v["usage"]["prompt_tokens"].as_i64().unwrap_or(guess), v["usage"]["completion_tokens"].as_i64().unwrap_or(0)));
            let _ = first.send(Ok(())); let _ = tx.send(Ok(buf.into())).await; return;
        }
        let _ = first.send(Ok(()));
        let (mut line, mut parts, mut usage) = (Vec::new(), 0i64, None);
        'all: while let Some(Ok(c)) = s.next().await {
            for b in c.iter() {
                if *b != b'\n' { if line.len() < 1 << 20 { line.push(*b); } continue; }
                if let Some(v) = line.strip_prefix(b"data: ").and_then(|d| serde_json::from_slice::<Value>(d).ok()) {
                    if let (Some(i), Some(o)) = (v["usage"]["prompt_tokens"].as_i64(), v["usage"]["completion_tokens"].as_i64()) { usage = Some((i, o)); }
                    if v["choices"].as_array().is_some_and(|c| !c.is_empty()) { parts += 1; }
                }
                line.clear();
            }
            if tx.send(Ok(c)).await.is_err() { break 'all; }
        }
        end(match usage { Some((i, o)) => cost(&m, i, o), None if parts == 0 => 0, None => cost(&m, guess, parts) });
    });
    started.await.map_err(|_| no(500, "server_error", "Something went wrong here."))??;
    let ty = if stream { "text/event-stream" } else { "application/json" };
    Ok(([(header::CONTENT_TYPE, ty), (header::CACHE_CONTROL, "no-store")], Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|x| (x, rx)) }))).into_response())
}
