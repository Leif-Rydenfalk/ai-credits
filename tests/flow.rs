//! The whole way over real sockets, with a pretend Safaricom and a pretend model: no money, no outside address.
use ai_credits::{app, ledger::Ledger, mpesa::Mpesa, App, Model};
use axum::{extract::State, routing::{get, post}, Json, Router};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

async fn serve(r: Router) -> String { let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); let a = l.local_addr().unwrap(); tokio::spawn(async move { axum::serve(l, r).await.unwrap() }); format!("http://{a}") }
type Asked = Arc<Mutex<Vec<Value>>>;
struct T { url: String, asked: Asked, h: reqwest::Client }

async fn start(at_once: usize) -> T {
    let asked: Asked = Default::default();
    let saf = serve(Router::new().route("/oauth/v1/generate", get(|| async { Json(json!({"access_token": "t"})) }))
        .route("/mpesa/stkpush/v1/processrequest", post(|State(a): State<Asked>, Json(v): Json<Value>| async move { let mut a = a.lock().unwrap(); a.push(v); Json(json!({"ResponseCode": "0", "CheckoutRequestID": format!("ws_{}", a.len())})) })).with_state(asked.clone())).await;
    let model = serve(Router::new().route("/v1/chat/completions", post(|Json(v): Json<Value>| async move {
        let text = v["messages"][0]["content"].as_str().unwrap().to_string();
        assert!(v.get("evil").is_none(), "unknown fields stay here");
        if text == "fail" { return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "secret inside").into_response(); }
        if text == "slow" { tokio::time::sleep(std::time::Duration::from_millis(700)).await; }
        if v["stream"] == true { return "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":20}}\n\ndata: [DONE]\n\n".into_response(); }
        Json(json!({"choices": [{"message": {"content": "hi"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 20}})).into_response()
    }))).await;
    use axum::response::IntoResponse;
    let mp = Mpesa::from_env(|n| Some(match n { "MPESA_BASE" => saf.clone(), "PUBLIC_URL" => "https://example.test/".into(), _ => "x".into() })).unwrap();
    // a token costs 0.01 in and 0.1 out
    let m = Model { id: "own".into(), url: model, upstream_id: None, input: 10_000_000_000, output: 100_000_000_000, max_output: 50, at_once };
    let a = App { ledger: Ledger::open(":memory:").unwrap(), models: vec![(m, Arc::new(tokio::sync::Semaphore::new(at_once)))], mpesa: mp, currency: "KES".into(), operator: Some("o".repeat(32)), http: reqwest::Client::new(), phone_key: "k".into() };
    T { url: serve(app(Arc::new(a))).await, asked, h: reqwest::Client::new() }
}
impl T {
    async fn call(&self, path: &str, key: &str, body: Option<Value>) -> (u16, Value) {
        let u = format!("{}{path}", self.url);
        let r = match body { Some(b) => self.h.post(u).json(&b), None => self.h.get(u) }.bearer_auth(key).send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }
    async fn key(&self) -> String { self.call("/v1/accounts", "", Some(json!({}))).await.1["key"].as_str().unwrap().into() }
    async fn balance(&self, k: &str) -> String { self.call("/v1/credits", k, None).await.1["free"].as_str().unwrap().into() }
    fn hook(&self) -> String { self.asked.lock().unwrap().last().unwrap()["CallBackURL"].as_str().unwrap().strip_prefix("https://example.test").unwrap().into() }
    async fn pay(&self, k: &str, phone: &str, n: i64, receipt: &str) -> String {
        let (s, v) = self.call("/v1/topups", k, Some(json!({"phone": phone, "amount": n}))).await; assert_eq!(s, 200, "{v}");
        let r = format!("ws_{}", self.asked.lock().unwrap().len());
        assert_eq!(self.call(&self.hook(), "", Some(paid(&r, n, receipt))).await.0, 200);
        v["id"].as_str().unwrap().into()
    }
}
fn paid(id: &str, n: i64, receipt: &str) -> Value { json!({"Body":{"stkCallback":{"CheckoutRequestID":id,"ResultCode":0,"ResultDesc":"ok","CallbackMetadata":{"Item":[{"Name":"Amount","Value":n},{"Name":"MpesaReceiptNumber","Value":receipt}]}}}}) }
fn ask(t: &str, stream: bool) -> Value { json!({"model": "own", "messages": [{"role": "user", "content": t}], "max_tokens": 20, "stream": stream, "evil": 1}) }

#[tokio::test]
async fn pay_then_use() {
    let t = start(4).await; let k = t.key().await;
    assert_eq!(t.call("/v1/chat/completions", &k, Some(ask("hi", false))).await.0, 402, "nothing paid, nothing given");
    let id = t.pay(&k, "0712345678", 100, "NLJ7RT61SV").await;
    assert_eq!(t.call(&format!("/v1/topups/{id}"), &k, None).await.1["state"], "paid");
    assert_eq!(t.balance(&k).await, "100.00");
    let (s, v) = t.call("/v1/chat/completions", &k, Some(ask("hi", false))).await;
    assert_eq!((s, v["choices"][0]["message"]["content"].as_str()), (200, Some("hi")));
    assert_eq!(t.balance(&k).await, "97.90", "10 x 0.01 + 20 x 0.1");
    let r = t.h.post(format!("{}/v1/chat/completions", t.url)).bearer_auth(&k).json(&ask("hi", true)).send().await.unwrap();
    assert!(r.headers()["content-type"].to_str().unwrap().contains("event-stream") && r.text().await.unwrap().ends_with("[DONE]\n\n"));
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(t.balance(&k).await, "95.80", "a stream costs the same");
    let (s, v) = t.call("/v1/chat/completions", &k, Some(ask("fail", false))).await;
    assert!(s == 502 && !v.to_string().contains("secret")); assert_eq!(t.balance(&k).await, "95.80", "a failure is free");
}
#[tokio::test]
async fn false_payment_reports_change_nothing() {
    let t = start(4).await; let (k, other) = (t.key().await, t.key().await);
    let id = t.call("/v1/topups", &k, Some(json!({"phone": "0712345678", "amount": 100}))).await.1["id"].as_str().unwrap().to_string();
    let h = t.hook();
    assert_eq!(t.call("/hooks/mpesa/guess", "", Some(paid("ws_1", 100, "NLJ7RT61SV"))).await.0, 404);
    assert_eq!(t.call(&h, "", Some(paid("ws_9", 100, "NLJ7RT61SV"))).await.0, 400, "another request's number");
    t.call(&h, "", Some(paid("ws_1", 9999, "NLJ7RT61SV"))).await;
    assert_eq!(t.balance(&k).await, "0.00", "another amount");
    assert_eq!(t.call(&format!("/v1/topups/{id}"), &other, None).await.0, 401, "not yours");
    for _ in 0..3 { t.call(&h, "", Some(paid("ws_1", 100, "NLJ7RT61SV"))).await; }
    assert_eq!(t.balance(&k).await, "100.00", "three reports, one payment");
    t.pay(&other, "0722345678", 50, "NLJ7RT61SV").await;
    assert_eq!(t.balance(&other).await, "0.00", "a receipt counts for one payment");
}
#[tokio::test]
async fn hanging_up_gives_the_money_back() {
    let t = start(1).await; let k = t.key().await; t.pay(&k, "0712345678", 100, "NLJ7RT61SV").await;
    let c = t.h.post(format!("{}/v1/chat/completions", t.url)).bearer_auth(&k).json(&ask("slow", false)).timeout(std::time::Duration::from_millis(200)).send().await;
    assert!(c.is_err());
    assert_eq!(t.call("/v1/chat/completions", &k, Some(ask("hi", false))).await.0, 503, "one at a time here");
    tokio::time::sleep(std::time::Duration::from_millis(900)).await;
    let v = t.call("/v1/credits", &k, None).await.1;
    assert_eq!((v["held_micros"].as_i64(), v["balance"].as_str()), (Some(0), Some("97.90")));
}
#[tokio::test]
async fn cards_and_refusals() {
    let t = start(4).await; let k = t.key().await; let acc = t.call("/v1/credits", &k, None).await.1["account"].clone();
    let c = json!({"account": acc, "micros": 5_000_000, "reference": "cs_test_1"});
    assert_eq!(t.call("/v1/credits", &k, Some(c.clone())).await.0, 403, "a customer cannot credit");
    let op = "o".repeat(32);
    assert_eq!(t.call("/v1/credits", &op, Some(c.clone())).await.1["credited"], true);
    assert_eq!(t.call("/v1/credits", &op, Some(c)).await.1["credited"], false);
    assert_eq!(t.balance(&k).await, "5.00");
    let pic = json!({"model": "own", "messages": [{"role": "user", "content": [{"type": "image_url", "image_url": {"url": "http://169.254.169.254/"}}]}]});
    assert_eq!(t.call("/v1/chat/completions", &k, Some(pic)).await.0, 400);
    for (p, n) in [("+46701234567", 100), ("0712345678", 5), ("0712345678", 1_000_000)] { assert_eq!(t.call("/v1/topups", &k, Some(json!({"phone": p, "amount": n}))).await.0, 400); }
    assert_eq!(t.asked.lock().unwrap().len(), 0, "no phone was asked");
    assert_eq!(t.call("/v1/credits", "ce_wrong", None).await.0, 401);
}
