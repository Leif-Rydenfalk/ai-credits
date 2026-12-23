//! Prepaid credits. Whole numbers only (micros: a millionth of the currency), append-only entries, one row per event.
//! Rules: nobody spends more than they paid in, a payment counts once, and money held for a running request is not free.
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior::Immediate};
use sha2::{Digest, Sha256};
use std::sync::Mutex;

pub type R<T> = Result<T, Error>;
#[derive(Debug, PartialEq)]
pub enum Error { NotEnough { free: i64, need: i64 }, Unknown, Limit(&'static str), Db(String) }
impl From<rusqlite::Error> for Error { fn from(e: rusqlite::Error) -> Error { Error::Db(e.to_string()) } }

pub struct Ledger { c: Mutex<Connection> }

#[derive(Clone, Debug, PartialEq)]
pub struct Topup { pub id: String, pub account: String, pub amount: i64, pub micros: i64, pub state: String, pub provider_ref: String, pub at: i64, pub why: String }

pub fn random(prefix: &str) -> String {
    let mut b = [0u8; 24];
    getrandom::getrandom(&mut b).expect("the system gives random numbers");
    b.iter().fold(prefix.to_string(), |s, x| s + &format!("{x:02x}"))
}
pub fn hash(s: &str) -> String { Sha256::digest(s.as_bytes()).iter().map(|x| format!("{x:02x}")).collect() }

const MICRO: i64 = 1_000_000;

impl Ledger {
    pub fn open(path: &str) -> R<Ledger> {
        let c = Connection::open(path)?;
        c.busy_timeout(std::time::Duration::from_secs(5))?;
        c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;
            CREATE TABLE IF NOT EXISTS accounts(id TEXT PRIMARY KEY, at INTEGER NOT NULL) STRICT;
            CREATE TABLE IF NOT EXISTS keys(hash TEXT PRIMARY KEY, account TEXT NOT NULL REFERENCES accounts(id), at INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0) STRICT;
            CREATE TABLE IF NOT EXISTS entries(id INTEGER PRIMARY KEY, account TEXT NOT NULL REFERENCES accounts(id), kind TEXT NOT NULL, micros INTEGER NOT NULL, ref TEXT NOT NULL UNIQUE, at INTEGER NOT NULL) STRICT;
            CREATE INDEX IF NOT EXISTS entries_account ON entries(account);
            CREATE TABLE IF NOT EXISTS holds(id TEXT PRIMARY KEY, account TEXT NOT NULL REFERENCES accounts(id), micros INTEGER NOT NULL CHECK(micros >= 0), at INTEGER NOT NULL) STRICT;
            CREATE TABLE IF NOT EXISTS topups(id TEXT PRIMARY KEY, account TEXT NOT NULL REFERENCES accounts(id), amount INTEGER NOT NULL CHECK(amount > 0), micros INTEGER NOT NULL, phone TEXT NOT NULL,
                state TEXT NOT NULL, provider_ref TEXT UNIQUE, hook TEXT NOT NULL UNIQUE, receipt TEXT UNIQUE, why TEXT NOT NULL DEFAULT '', at INTEGER NOT NULL) STRICT;")?;
        // a request that was running when the program stopped is not charged
        c.execute("DELETE FROM holds", [])?;
        Ok(Ledger { c: Mutex::new(c) })
    }

    /// A new account and its key. The key is returned once and stored only as a hash.
    pub fn create(&self, gift: i64, now: i64) -> R<(String, String)> {
        let (id, key) = (random("acc_"), random("ce_"));
        let mut c = self.c.lock().unwrap();
        let t = c.transaction_with_behavior(Immediate)?;
        t.execute("INSERT INTO accounts VALUES(?,?)", params![id, now])?;
        t.execute("INSERT INTO keys(hash,account,at) VALUES(?,?,?)", params![hash(&key), id, now])?;
        if gift > 0 { t.execute("INSERT INTO entries(account,kind,micros,ref,at) VALUES(?,'gift',?,?,?)", params![id, gift, format!("gift:{id}"), now])?; }
        t.commit()?;
        Ok((id, key))
    }
    pub fn gifts_since(&self, t: i64) -> R<i64> { Ok(self.c.lock().unwrap().query_row("SELECT COALESCE(SUM(micros),0) FROM entries WHERE kind='gift' AND at>=?", [t], |r| r.get(0))?) }
    pub fn account_of(&self, key: &str) -> R<String> {
        self.c.lock().unwrap().query_row("SELECT account FROM keys WHERE hash=? AND revoked=0", [hash(key)], |r| r.get(0)).optional()?.ok_or(Error::Unknown)
    }
    /// (balance, of which held)
    pub fn balance(&self, account: &str) -> R<(i64, i64)> { balance(&self.c.lock().unwrap(), account) }

    /// Set money aside before work starts. Refused when it is not there.
    pub fn hold(&self, account: &str, micros: i64, now: i64) -> R<String> {
        if micros < 0 { return Err(Error::Db("negative hold".into())); }
        let mut c = self.c.lock().unwrap();
        let t = c.transaction_with_behavior(Immediate)?;
        let (b, h) = balance(&t, account)?;
        if b - h < micros || b - h <= 0 { return Err(Error::NotEnough { free: b - h, need: micros }); }
        let id = random("use_");
        t.execute("INSERT INTO holds VALUES(?,?,?,?)", params![id, account, micros, now])?;
        t.commit()?;
        Ok(id)
    }
    /// The work is done: charge what it cost, never more than was set aside. A second call changes nothing.
    pub fn settle(&self, hold: &str, cost: i64, now: i64) -> R<i64> {
        let mut c = self.c.lock().unwrap();
        let t = c.transaction_with_behavior(Immediate)?;
        let Some((account, held)) = t.query_row("SELECT account, micros FROM holds WHERE id=?", [hold], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).optional()? else { return Ok(0) };
        let cost = cost.clamp(0, held);
        t.execute("DELETE FROM holds WHERE id=?", [hold])?;
        if cost > 0 { t.execute("INSERT INTO entries(account,kind,micros,ref,at) VALUES(?,'use',?,?,?)", params![account, -cost, hold, now])?; }
        t.commit()?;
        Ok(cost)
    }

    /// Requests running now for one account
    pub fn running(&self, account: &str) -> R<i64> { Ok(self.c.lock().unwrap().query_row("SELECT COUNT(*) FROM holds WHERE account=?", [account], |r| r.get(0))?) }
    pub fn accounts_since(&self, t: i64) -> R<i64> { Ok(self.c.lock().unwrap().query_row("SELECT COUNT(*) FROM accounts WHERE at>?", [t], |r| r.get(0))?) }
    /// Money another payment cell has received (a card, say). The same `reference` counts once; used again for something else, it is refused.
    pub fn credit(&self, account: &str, micros: i64, reference: &str, now: i64) -> R<bool> {
        if micros <= 0 { return Err(Error::Limit("a credit is above zero")); }
        let mut c = self.c.lock().unwrap();
        let t = c.transaction_with_behavior(Immediate)?;
        if t.query_row("SELECT COUNT(*) FROM accounts WHERE id=?", [account], |r| r.get::<_, i64>(0))? == 0 { return Err(Error::Unknown); }
        let r = format!("ext:{reference}");
        if let Some((a, m)) = t.query_row("SELECT account, micros FROM entries WHERE ref=?", [&r], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).optional()? {
            return if a == account && m == micros { Ok(false) } else { Err(Error::Limit("this reference was used for another credit")) };
        }
        t.execute("INSERT INTO entries(account,kind,micros,ref,at) VALUES(?,'topup',?,?,?)", params![account, micros, r, now])?;
        t.commit()?;
        Ok(true)
    }

    /// Note a payment before the phone is asked. At most three prompts an hour to one phone, one at a time, so nobody can
    /// use this to pester a stranger; `phone` is a keyed hash, never the number.
    pub fn topup_new(&self, account: &str, amount: i64, micros_per_unit: i64, phone: &str, hook: &str, now: i64) -> R<String> {
        let mut c = self.c.lock().unwrap();
        let t = c.transaction_with_behavior(Immediate)?;
        let n = |q: &str, a: &str, s: i64| t.query_row(q, params![a, s], |r| r.get::<_, i64>(0));
        if n("SELECT COUNT(*) FROM topups WHERE phone=? AND state IN ('new','asked') AND at>?", phone, now - 120)? > 0 { return Err(Error::Limit("this phone has an open payment request; wait two minutes")); }
        if n("SELECT COUNT(*) FROM topups WHERE phone=? AND at>?", phone, now - 3600)? >= 3 { return Err(Error::Limit("three payment requests an hour for one phone")); }
        if n("SELECT COUNT(*) FROM topups WHERE account=? AND at>?", account, now - 3600)? >= 5 { return Err(Error::Limit("five payment requests an hour")); }
        let id = random("pay_");
        let micros = amount.checked_mul(micros_per_unit).ok_or(Error::Limit("amount too large"))?;
        t.execute("INSERT INTO topups(id,account,amount,micros,phone,state,hook,at) VALUES(?,?,?,?,?,'new',?,?)", params![id, account, amount, micros, phone, hash(hook), now])?;
        t.commit()?;
        Ok(id)
    }
    pub fn topup_asked(&self, id: &str, provider_ref: &str) -> R<()> { self.c.lock().unwrap().execute("UPDATE topups SET state='asked', provider_ref=? WHERE id=? AND state='new'", params![provider_ref, id])?; Ok(()) }
    pub fn topup_failed(&self, id: &str, why: &str) -> R<()> { self.c.lock().unwrap().execute("UPDATE topups SET state='failed', why=? WHERE id=? AND state IN ('new','asked')", params![why, id])?; Ok(()) }
    pub fn topup(&self, id: &str) -> R<Topup> { self.one("id", id) }
    pub fn topup_by_hook(&self, hook: &str) -> R<Topup> { self.one("hook", &hash(hook)) }
    fn one(&self, col: &str, v: &str) -> R<Topup> {
        self.c.lock().unwrap().query_row(&format!("SELECT id,account,amount,micros,state,COALESCE(provider_ref,''),at,why FROM topups WHERE {col}=?"), [v],
            |r| Ok(Topup { id: r.get(0)?, account: r.get(1)?, amount: r.get(2)?, micros: r.get(3)?, state: r.get(4)?, provider_ref: r.get(5)?, at: r.get(6)?, why: r.get(7)? })).optional()?.ok_or(Error::Unknown)
    }
    /// Credit a payment. One payment and one receipt count once, whatever arrives how often. True when it was credited now.
    pub fn topup_paid(&self, id: &str, receipt: &str, now: i64) -> R<bool> {
        let mut c = self.c.lock().unwrap();
        let t = c.transaction_with_behavior(Immediate)?;
        if t.query_row("SELECT COUNT(*) FROM topups WHERE receipt=? AND id<>?", params![receipt, id], |r| r.get::<_, i64>(0))? > 0 { return Err(Error::Limit("this receipt was used already")); }
        if t.execute("UPDATE topups SET state='paid', receipt=? WHERE id=? AND state='asked'", params![receipt, id])? == 0 { return Ok(false); }
        t.execute("INSERT INTO entries(account,kind,micros,ref,at) SELECT account,'topup',micros,id,? FROM topups WHERE id=?", params![now, id])?;
        t.commit()?;
        Ok(true)
    }
}
fn balance(c: &Connection, a: &str) -> R<(i64, i64)> {
    Ok(c.query_row("SELECT (SELECT COALESCE(SUM(micros),0) FROM entries WHERE account=?1), (SELECT COALESCE(SUM(micros),0) FROM holds WHERE account=?1)", [a], |r| Ok((r.get(0)?, r.get(1)?)))?)
}
/// 12.34 from micros, for people
pub fn show(m: i64) -> String { let s = if m < 0 { "-" } else { "" }; let m = m.abs(); format!("{s}{}.{:02}", m / MICRO, m % MICRO / 10_000) }

#[cfg(test)]
mod tests {
    use super::*;
    fn led() -> Ledger { Ledger::open(":memory:").unwrap() }
    fn paid(l: &Ledger, a: &str, phone: &str, n: i64, r: &str) -> String { let id = l.topup_new(a, n, MICRO, phone, &random(""), 0).unwrap(); l.topup_asked(&id, &random("ws_")).unwrap(); assert!(l.topup_paid(&id, r, 1).unwrap()); id }

    #[test]
    fn nobody_spends_more_than_is_there() {
        let l = led(); let (a, _) = l.create(0, 0).unwrap();
        assert!(matches!(l.hold(&a, 0, 0), Err(Error::NotEnough { .. })), "an empty account starts nothing");
        paid(&l, &a, "p", 10, "R1");
        let h = l.hold(&a, 6 * MICRO, 0).unwrap();
        assert!(matches!(l.hold(&a, 5 * MICRO, 0), Err(Error::NotEnough { .. })), "held money is not free");
        assert_eq!(l.settle(&h, 99 * MICRO, 0).unwrap(), 6 * MICRO, "never more than was set aside");
        assert_eq!(l.settle(&h, 6 * MICRO, 0).unwrap(), 0, "once");
        assert_eq!(l.balance(&a).unwrap(), (4 * MICRO, 0));
    }
    #[test]
    fn many_requests_at_once_cannot_overspend() {
        let l = std::sync::Arc::new(led()); let (a, _) = l.create(0, 0).unwrap(); paid(&l, &a, "p", 10, "R1");
        let t: Vec<_> = (0..50).map(|_| { let (l, a) = (l.clone(), a.clone()); std::thread::spawn(move || l.hold(&a, MICRO, 0).ok()) }).collect();
        assert_eq!(t.into_iter().filter_map(|t| t.join().unwrap()).count(), 10);
    }
    #[test]
    fn a_payment_and_a_receipt_count_once() {
        let l = led(); let (a, _) = l.create(0, 0).unwrap();
        let id = paid(&l, &a, "p", 5, "R1");
        assert!(!l.topup_paid(&id, "R1", 2).unwrap() && !l.topup_paid(&id, "R2", 2).unwrap());
        let b = l.topup_new(&a, 5, MICRO, "q", "h", 0).unwrap(); l.topup_asked(&b, "ws").unwrap();
        assert!(l.topup_paid(&b, "R1", 2).is_err(), "somebody else's receipt");
        l.topup_failed(&b, "cancelled").unwrap();
        assert!(!l.topup_paid(&b, "R3", 2).unwrap(), "a failed payment stays failed");
        assert_eq!(l.balance(&a).unwrap().0, 5 * MICRO);
    }
    #[test]
    fn a_stranger_s_phone_is_not_pestered() {
        let l = led(); let (a, _) = l.create(0, 0).unwrap();
        l.topup_new(&a, 5, MICRO, "p", "1", 1000).unwrap();
        assert!(l.topup_new(&a, 5, MICRO, "p", "2", 1010).is_err(), "one at a time");
        l.topup_new(&a, 5, MICRO, "p", "3", 1200).unwrap(); l.topup_new(&a, 5, MICRO, "p", "4", 1400).unwrap();
        let (b, _) = l.create(0, 0).unwrap();
        assert!(l.topup_new(&b, 5, MICRO, "p", "5", 1600).is_err(), "also not from another account");
    }
    #[test]
    fn a_card_payment_counts_once() {
        let l = led(); let (a, _) = l.create(0, 0).unwrap(); let (b, _) = l.create(0, 0).unwrap();
        assert!(l.credit(&a, 7, "cs_1", 0).unwrap() && !l.credit(&a, 7, "cs_1", 1).unwrap());
        assert!(l.credit(&b, 7, "cs_1", 0).is_err() && l.credit(&a, 8, "cs_1", 0).is_err() && l.credit(&a, -1, "cs_2", 0).is_err());
        assert_eq!(l.credit("acc_x", 7, "cs_3", 0), Err(Error::Unknown));
        assert_eq!((l.balance(&a).unwrap().0, l.balance(&b).unwrap().0), (7, 0));
    }
    #[test]
    fn keys_are_stored_hashed() { let l = led(); let (a, k) = l.create(3, 0).unwrap(); assert_eq!(l.account_of(&k).unwrap(), a); assert_eq!(l.account_of("ce_x"), Err(Error::Unknown)); assert_eq!(show(12_345_678), "12.34"); }
}
