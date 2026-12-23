use ai_credits::{app, ledger::{random, Ledger}, mpesa::Mpesa, App, Model};
use std::sync::Arc;
use tokio::sync::Semaphore;

#[tokio::main]
async fn main() { if let Err(e) = run().await { eprintln!("ai-credits: {e}"); std::process::exit(1) } }
async fn run() -> Result<(), String> {
    let env = |n: &str| std::env::var(n).ok().filter(|v| !v.is_empty());
    let models: Vec<Model> = serde_json::from_str(&env("MODELS").ok_or("MODELS is missing, see README.md")?).map_err(|e| format!("MODELS: {e}"))?;
    if models.iter().any(|m| m.input < 0 || m.output < 0 || m.max_output < 1 || m.at_once < 1) { return Err("MODELS: a price is 0 or more, a limit 1 or more".into()); }
    let operator = env("OPERATOR_TOKEN");
    if operator.as_ref().is_some_and(|t| t.len() < 32) { return Err("OPERATOR_TOKEN needs 32 characters or more".into()); }
    let bind = env("BIND").unwrap_or_else(|| "127.0.0.1:18790".into());
    let a = App {
        ledger: Ledger::open(&env("DB").unwrap_or_else(|| "ai-credits.db".into())).map_err(|e| format!("{e:?}"))?,
        models: models.into_iter().map(|m| { let n = m.at_once; (m, Arc::new(Semaphore::new(n))) }).collect(),
        mpesa: Mpesa::from_env(env)?, currency: env("CURRENCY").unwrap_or_else(|| "KES".into()), operator,
        http: reqwest::Client::builder().connect_timeout(std::time::Duration::from_secs(5)).read_timeout(std::time::Duration::from_secs(120)).redirect(reqwest::redirect::Policy::none()).build().map_err(|e| e.to_string())?,
        // new at every start: phone numbers are never kept, not even as something that could be compared later
        phone_key: random(""),
    };
    let l = tokio::net::TcpListener::bind(&bind).await.map_err(|e| format!("{bind}: {e}"))?;
    println!("ai-credits on http://{bind}");
    axum::serve(l, app(Arc::new(a))).with_graceful_shutdown(async { let _ = tokio::signal::ctrl_c().await; }).await.map_err(|e| e.to_string())
}
