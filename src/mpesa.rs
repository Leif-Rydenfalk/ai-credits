//! M-Pesa Express (Safaricom Daraja): a payment prompt on the customer's phone. This build talks to Safaricom's test
//! system only and refuses the live one: real money needs a licensed account and its own release.
//! Safaricom does not sign its messages. So the address it answers to is a one-time secret, and amount and request number
//! must be the ones we asked for.
use base64::Engine as _;
use serde_json::{json, Value};

#[derive(Clone)]
pub struct Mpesa { http: reqwest::Client, base: String, key: String, secret: String, shortcode: String, passkey: String, hook_base: String }

#[derive(Debug, PartialEq)]
pub enum Answer { Paid { amount: i64, receipt: String }, No(String) }

/// 254712345678 from the ways people write it; Kenyan mobile numbers only
pub fn phone(p: &str) -> Option<String> {
    let d: String = p.chars().filter(|c| !" -()+".contains(*c)).collect();
    if !d.bytes().all(|b| b.is_ascii_digit()) { return None; }
    let n = if let Some(r) = d.strip_prefix("254") { r } else { d.strip_prefix('0').unwrap_or(&d) };
    (n.len() == 9 && (n.starts_with('7') || n.starts_with('1'))).then(|| format!("254{n}"))
}
fn base_ok(b: &str) -> bool { b == "https://sandbox.safaricom.co.ke" || b.strip_prefix("http://127.0.0.1:").is_some_and(|p| p.parse::<u16>().is_ok()) }

impl Mpesa {
    /// None when it is not set up; an error when it is set up for real money
    pub fn from_env(env: impl Fn(&str) -> Option<String>) -> Result<Option<Mpesa>, String> {
        let (Some(key), Some(secret)) = (env("MPESA_CONSUMER_KEY"), env("MPESA_CONSUMER_SECRET")) else { return Ok(None) };
        let base = env("MPESA_BASE").unwrap_or_else(|| "https://sandbox.safaricom.co.ke".into());
        if !base_ok(&base) { return Err("this build works with the M-Pesa test system only".into()); }
        let need = |n: &str| env(n).ok_or(format!("{n} is missing"));
        let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(20)).redirect(reqwest::redirect::Policy::none()).build().map_err(|e| e.to_string())?;
        Ok(Some(Mpesa { http, base, key, secret, shortcode: need("MPESA_SHORTCODE")?, passkey: need("MPESA_PASSKEY")?, hook_base: need("PUBLIC_URL")?.trim_end_matches('/').into() }))
    }
    async fn token(&self) -> Result<String, String> {
        let r = self.http.get(format!("{}/oauth/v1/generate?grant_type=client_credentials", self.base)).basic_auth(&self.key, Some(&self.secret)).send().await.map_err(|_| "M-Pesa does not answer")?;
        r.json::<Value>().await.ok().and_then(|v| v["access_token"].as_str().map(String::from)).ok_or("M-Pesa refused our sign-in".into())
    }
    /// Ask the phone. Ok(Some): Safaricom's number for the request. Ok(None): no clear answer, the phone may have been
    /// asked, so the payment stays open. Err: refused, nobody was asked.
    pub async fn ask(&self, phone: &str, amount: i64, hook: &str) -> Result<Option<String>, String> {
        // Nairobi is UTC+3 all year
        let ts = (chrono::Utc::now() + chrono::Duration::hours(3)).format("%Y%m%d%H%M%S").to_string();
        let pw = base64::engine::general_purpose::STANDARD.encode(format!("{}{}{ts}", self.shortcode, self.passkey));
        let sent = self.http.post(format!("{}/mpesa/stkpush/v1/processrequest", self.base)).bearer_auth(self.token().await?).json(&json!({
            "BusinessShortCode": self.shortcode, "Password": pw, "Timestamp": ts, "TransactionType": "CustomerPayBillOnline", "Amount": amount, "PartyA": phone, "PartyB": self.shortcode,
            "PhoneNumber": phone, "CallBackURL": format!("{}/hooks/mpesa/{hook}", self.hook_base), "AccountReference": "AI credits", "TransactionDesc": "AI credits" }))
            .send().await;
        let Ok(r) = sent else { return Ok(None) };
        let Ok(v) = r.json::<Value>().await else { return Ok(None) };
        match (v["ResponseCode"].as_str(), v["CheckoutRequestID"].as_str()) { (Some("0"), Some(id)) if !id.is_empty() => Ok(Some(id.into())), _ => Err("M-Pesa did not accept the request".into()) }
    }
}

/// Read Safaricom's message about the request `want`. None: not about this request, or not readable; nothing may follow from it.
pub fn read(v: &Value, want: &str) -> Option<Answer> {
    let c = &v["Body"]["stkCallback"];
    if want.is_empty() || c["CheckoutRequestID"].as_str() != Some(want) { return None; }
    if c["ResultCode"].as_i64()? != 0 { return Some(Answer::No(c["ResultDesc"].as_str().unwrap_or("not paid").chars().take(120).collect())); }
    let items = c["CallbackMetadata"]["Item"].as_array()?;
    let get = |n: &str| items.iter().find(|i| i["Name"] == n).map(|i| &i["Value"]);
    let amount = get("Amount")?.as_f64()?;
    let receipt = get("MpesaReceiptNumber")?.as_str()?;
    (amount.fract() == 0.0 && amount > 0.0 && amount < 1e9 && (6..=32).contains(&receipt.len()) && receipt.bytes().all(|b| b.is_ascii_alphanumeric())).then(|| Answer::Paid { amount: amount as i64, receipt: receipt.into() })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn phones() {
        for p in ["0712 345 678", "+254712345678", "254 712-345-678", "712345678"] { assert_eq!(phone(p).as_deref(), Some("254712345678"), "{p}"); }
        assert_eq!(phone("0110345678").as_deref(), Some("254110345678"));
        for p in ["", "07123", "+46701234567", "0812345678", "0712345678a", "07123456789"] { assert_eq!(phone(p), None, "{p}"); }
    }
    #[test]
    fn real_money_is_refused() {
        let e = |b: &'static str| move |n: &str| Some(if n == "MPESA_BASE" { b.to_string() } else { "x".into() });
        for b in ["https://api.safaricom.co.ke", "https://sandbox.safaricom.co.ke.evil.com", "http://127.0.0.1:80@api.safaricom.co.ke"] { assert!(Mpesa::from_env(e(b)).is_err(), "{b}"); }
        assert!(Mpesa::from_env(e("https://sandbox.safaricom.co.ke")).unwrap().is_some());
        assert!(Mpesa::from_env(|_| None).unwrap().is_none());
    }
    #[test]
    fn only_a_message_about_our_request_counts() {
        let m = |id: &str, code: i64, amount: Value| json!({"Body":{"stkCallback":{"CheckoutRequestID":id,"ResultCode":code,"ResultDesc":"Request cancelled by user","CallbackMetadata":{"Item":[{"Name":"Amount","Value":amount},{"Name":"MpesaReceiptNumber","Value":"NLJ7RT61SV"},{"Name":"PhoneNumber","Value":254712345678i64}]}}}});
        assert_eq!(read(&m("ws_1", 0, json!(20.0)), "ws_1"), Some(Answer::Paid { amount: 20, receipt: "NLJ7RT61SV".into() }));
        assert_eq!(read(&m("ws_1", 1032, json!(20)), "ws_1"), Some(Answer::No("Request cancelled by user".into())));
        for (v, w) in [(m("ws_2", 0, json!(20)), "ws_1"), (m("", 0, json!(20)), ""), (m("ws_1", 0, json!(20.5)), "ws_1"), (m("ws_1", 0, json!(-5)), "ws_1"), (json!({}), "ws_1")] { assert_eq!(read(&v, w), None); }
    }
}
