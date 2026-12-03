//! A programmable payment provider on 127.0.0.1 (Social's tests' pattern), shaped as the first release's engine is:
//! Ferrum chooses each payment's id, a repeated id is refused `HE_01`, an unknown one answers `HE_02`. A test makes it
//! lose answers (it does the work and never answers), answer late (the work lands after the client gave up), answer
//! twice (a repeat is done again instead of refused, so "once" can only come from Payments), refuse or fail, and moves
//! its payments as a payer or a processor would. It prices nothing and keeps everything in memory.
//!
//! It also stands in for an engine's accounts (merchants, their keys, profiles, processors, routing) and for
//! `ferrum-hyperswitch`'s provisioner (`/v1/…`, README "The provisioner"): a key is a merchant's, a revoked one answers
//! 401, a route naming another merchant refuses the key, and the provisioner's status says what a test makes it say.
//! Its shapes are Payments' canonical ones where a description would map them (docs/providers/README.md).

#![allow(dead_code)]

use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// What a route does next, instead of its work.
#[derive(Debug, Clone)]
pub enum Fault {
    /// Does the work, then never answers (the client's time runs out).
    Lose,
    /// Answers this status and body without doing the work.
    Answer(u16, Value),
    /// Never answers in time, and does the work only when the same route is called again, before that call is served:
    /// the first request was still on its way when the next one came.
    Late,
    /// Serves this call as usual: it lets a test fault a later call of the route.
    Pass,
    /// Neither does the work nor answers: the connection is closed (a router or provisioner stopped mid-request).
    Silent,
}

/// What a restore of the engine's database brings back (`Fake::snapshot`, `Fake::restore`).
#[derive(Clone)]
pub struct Saved {
    payments: BTreeMap<String, Pay>,
    made: BTreeMap<String, u32>,
    keys: BTreeMap<String, (String, String)>,
    profiles: BTreeMap<String, Profile>,
    connectors: BTreeMap<String, Connector>,
    routings: BTreeMap<String, Value>,
    active: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub struct Pay {
    pub id: String,
    pub status: String,
    pub amount: i64,
    pub currency: String,
    pub manual: bool,
    pub ours: Value,
    pub attempt: Value,
    pub captures: Vec<Value>,
    /// Hyperswitch's shape: a capture's ref is the payment's own id.
    pub ref_is_id: bool,
    /// Where its money is held, when a description reads it apart from the payment's id.
    pub auth_ref: Value,
    /// What the processor said when it refused something on it.
    pub error: Value,
    /// The merchant whose key made it, and the profile it named.
    pub merchant: String,
    pub profile: Value,
    /// The processor (connector account) its current attempt went through, and every attempt.
    pub connector: Value,
    pub attempts: Vec<Value>,
    /// When it was made, in seconds.
    pub at: i64,
}

/// A refund of one of its payments, made under the id Ferrum chose.
#[derive(Debug, Clone, Default)]
pub struct Refund {
    pub id: String,
    pub payment: String,
    pub amount: i64,
    pub currency: String,
    pub status: String,
    pub reason: Value,
    pub error: Value,
}

impl Refund {
    pub fn view(&self) -> Value {
        json!({"refund_id": self.id, "payment_id": self.payment, "status": self.status, "amount": self.amount, "currency": self.currency,
               "reason": self.reason, "error_message": self.error})
    }
}

/// A profile of a merchant.
#[derive(Debug, Clone, Default)]
pub struct Profile {
    pub merchant: String,
    pub name: Value,
    pub webhook_url: Value,
    pub return_url: Value,
    pub hash_key: Value,
    pub retries: Value,
    pub page_domain: Value,
}

/// A processor (connector account) of a merchant: what it was given, kept as it came.
#[derive(Debug, Clone, Default)]
pub struct Connector {
    pub merchant: String,
    pub profile: Value,
    pub name: String,
    pub label: Value,
    pub disabled: bool,
    pub test_mode: bool,
    pub methods: Value,
    pub credentials: Value,
    pub webhook: Value,
}

#[derive(Default)]
pub struct State {
    pub payments: BTreeMap<String, Pay>,
    /// Payments made, by id: a second create of one id is refused, never made.
    pub made: BTreeMap<String, u32>,
    /// Refunds by id, how often each was made, and what a new one is (`pending` when empty).
    pub refunds: BTreeMap<String, Refund>,
    pub refunds_made: BTreeMap<String, u32>,
    pub refund_status: String,
    /// Every request, `METHOD /path`.
    pub calls: Vec<String>,
    /// Every request's body, by `METHOD /path`.
    pub bodies: Vec<(String, Value)>,
    /// Faults by `METHOD /path`, used once each, in order.
    pub faults: Vec<(String, Fault)>,
    /// Requests answered late: `(route, method, path, body)`, done when their route is called again.
    pub late: Vec<(String, String, String, Value)>,
    /// A repeated create of one id makes it again, a capture of a captured payment captures again.
    pub twice: bool,
    /// New payments take Hyperswitch's capture refs (the payment's id).
    pub ref_is_id: bool,
    /// Reads answer 500 while set.
    pub reads_fail: bool,
    pub account: String,
    pub currencies: Vec<String>,

    // ── an engine's accounts ──
    /// The provisioner's token, as `Authorization: Bearer` brings it.
    pub token: String,
    /// The engine's own admin key: what alone reads a merchant account.
    pub admin_key: String,
    /// Merchant id → the workspace it was made for.
    pub merchants: BTreeMap<String, String>,
    /// Workspace → its organization.
    pub orgs: BTreeMap<String, String>,
    /// Key → (merchant, key id).
    pub keys: BTreeMap<String, (String, String)>,
    pub revoked: BTreeSet<String>,
    /// Revocations answer that they were done, and the key goes on working (a revocation lost on its way).
    pub keep_revoked: bool,
    /// Merchants whose first key was answered.
    pub keyed: BTreeSet<String>,
    /// A rotation's repeat key → the key it made.
    pub rotations: BTreeMap<String, String>,
    pub profiles: BTreeMap<String, Profile>,
    pub connectors: BTreeMap<String, Connector>,
    /// Routing algorithms by id, and the active one of each profile.
    pub routings: BTreeMap<String, Value>,
    pub active: BTreeMap<String, String>,
    /// What the provisioner's status answers.
    pub status: Value,
    pub holds: BTreeSet<String>,
    /// Every key that went with a request, as it was sent (`api-key` or the provisioner's body), for a test to look for.
    pub seen_keys: Vec<String>,
    pub serial: u32,
    /// An engine (a real router): its payment routes take only a live key of one of its merchants, and a payment is
    /// found only with a key of the merchant that made it.
    pub engine: bool,
    /// How many payments one page of `payments_since` lists (0: all).
    pub page: usize,
    /// Restores of the engine's database so far: the epoch's restore count.
    pub restores: u32,
}

#[derive(Clone)]
pub struct Fake {
    pub port: u16,
    pub state: Arc<Mutex<State>>,
}

/// The ten checks of `ferrum-hyperswitch`'s status, in order (its README, "The status: ten checks").
pub const CHECKS: [&str; 10] = ["defaults", "secrets", "vault", "backup", "ready", "separation", "public", "release", "admin_key", "notices"];

fn err(status: u16, code: &str, message: &str) -> (u16, Value) {
    (status, json!({"error": {"type": "invalid_request", "message": message, "code": code}}))
}

/// A merchant's id for a company: `fe_` and the company's id in lowercase base32 without padding.
pub fn merchant_of(company: &str) -> String {
    let id: uuid::Uuid = company.parse().unwrap_or_default();
    let (mut out, mut buf, mut bits) = (String::from("fe_"), 0u32, 0u32);
    for &b in id.as_bytes() {
        buf = (buf << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(b"abcdefghijklmnopqrstuvwxyz234567"[((buf >> bits) & 31) as usize] as char);
        }
    }
    out.push(b"abcdefghijklmnopqrstuvwxyz234567"[((buf << (5 - bits)) & 31) as usize] as char);
    out
}

/// Payment methods as a real router keeps them: each type given the values it fills when they are not given.
fn filled(v: &Value) -> Value {
    let mut v = v.clone();
    for pm in v.as_array_mut().into_iter().flatten() {
        for t in pm["payment_method_types"].as_array_mut().into_iter().flatten() {
            if let Some(o) = t.as_object_mut() {
                for (k, d) in [
                    ("minimum_amount", json!(1)),
                    ("maximum_amount", json!(68607706)),
                    ("recurring_enabled", json!(true)),
                    ("installment_payment_enabled", json!(true)),
                ] {
                    o.entry(k).or_insert(d);
                }
            }
        }
    }
    v
}

/// A credential as the engine shows it back: each value cut to its first four characters.
fn masked(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), if k == "auth_type" { v.clone() } else { masked(v) })).collect()),
        Value::String(s) => json!(format!("{}****", s.chars().take(4).collect::<String>())),
        other => other.clone(),
    }
}

impl Pay {
    pub fn view(&self) -> Value {
        json!({
            "payment_id": self.id, "status": self.status, "amount": self.amount, "currency": self.currency,
            "amount_capturable": if self.status == "requires_capture" { self.amount } else { 0 },
            "metadata": {"ours": self.ours, "attempt": self.attempt},
            "payment_link": {"link": format!("https://pay.fakepay.test/p/{}", self.id)},
            "captures": self.captures, "auth_ref": self.auth_ref, "error_message": self.error,
            "profile_id": self.profile, "merchant_connector_id": self.connector, "attempts": self.attempts,
        })
    }

    /// Money taken on it: one capture.
    pub fn take(&mut self, amount: i64) {
        let n = self.captures.len() + 1;
        let r = if self.ref_is_id { self.id.clone() } else { format!("{}_c{n}", self.id) };
        self.captures.push(json!({"ref": r, "amount": amount, "currency": self.currency, "fee": 0, "at": chrono::Utc::now().timestamp()}));
    }
}

impl Profile {
    fn view(&self, id: &str) -> Value {
        json!({"profile_id": id, "profile_name": self.name, "webhook_details": {"webhook_url": self.webhook_url}, "return_url": self.return_url,
               "is_auto_retries_enabled": self.retries, "payment_link_config": {"domain_name": self.page_domain}})
    }

    fn take(&mut self, body: &Value) {
        if let Some(v) = body.get("profile_name") {
            self.name = v.clone();
        }
        if let Some(v) = body.pointer("/webhook_details/webhook_url") {
            self.webhook_url = v.clone();
        }
        if let Some(v) = body.get("return_url") {
            self.return_url = v.clone();
        }
        if let Some(v) = body.get("payment_response_hash_key") {
            self.hash_key = v.clone();
        }
        if let Some(v) = body.get("is_auto_retries_enabled") {
            self.retries = v.clone();
        }
        if let Some(v) = body.pointer("/payment_link_config/domain_name") {
            self.page_domain = v.clone();
        }
    }
}

impl Connector {
    /// In Payments' canonical shape (docs/providers/README.md, "An engine's accounts").
    pub fn view(&self, id: &str) -> Value {
        json!({"id": id, "name": self.name, "label": self.label, "profile": self.profile, "disabled": self.disabled, "test_mode": self.test_mode,
               "methods": self.methods, "masked": masked(&self.credentials)})
    }
}

impl Fake {
    pub async fn start(currencies: &[&str]) -> Fake {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State {
            account: format!("merchant_{port}"),
            currencies: currencies.iter().map(|c| c.to_string()).collect(),
            token: format!("provisioner-token-{port}"),
            admin_key: format!("admin-key-{port}"),
            status: json!({
                "component": "ferrum-hyperswitch", "version": "0.1.0", "release": "v1.129.0", "profile": "production",
                "epoch": format!("7301.1.16384.0.inc{port}"),
                "checks": CHECKS.iter().map(|c| json!({"name": c, "state": "ok", "words": "checked"})).collect::<Vec<_>>(),
                "holds": [], "restoring": null,
            }),
            ..Default::default()
        }));
        let fake = Fake { port, state };
        let serving = fake.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { return };
                let fake = serving.clone();
                tokio::spawn(async move {
                    let (method, path, headers, body) = read(&mut s).await;
                    let route = format!("{method} {path}");
                    let (fault, landing) = {
                        let mut st = fake.state.lock().unwrap();
                        st.calls.push(route.clone());
                        st.bodies.push((route.clone(), body.clone()));
                        if let Some(k) = headers.get("api-key") {
                            st.seen_keys.push(k.clone());
                        }
                        let (landing, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut st.late).into_iter().partition(|(r, ..)| r == &route);
                        st.late = waiting;
                        (st.faults.iter().position(|(r, _)| r == &route).map(|i| st.faults.remove(i).1), landing)
                    };
                    // What was on its way lands before this call is served.
                    for (_, m, p, b) in landing {
                        fake.handle(&m, &p, &headers, &b);
                    }
                    let (status, answer) = match fault {
                        Some(Fault::Answer(status, body)) => (status, body),
                        Some(Fault::Lose) => {
                            fake.handle(&method, &path, &headers, &body);
                            tokio::time::sleep(Duration::from_secs(5)).await;
                            return;
                        }
                        Some(Fault::Late) => {
                            fake.state.lock().unwrap().late.push((route, method, path, body));
                            tokio::time::sleep(Duration::from_secs(5)).await;
                            return;
                        }
                        Some(Fault::Silent) => return,
                        Some(Fault::Pass) | None => fake.handle(&method, &path, &headers, &body),
                    };
                    let text = answer.to_string();
                    let reply =
                        format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len());
                    let _ = s.write_all(reply.as_bytes()).await;
                });
            }
        });
        fake
    }

    /// A stand-in for an engine's router (a real one's keys and paged lists) and its provisioner.
    pub async fn engine() -> Fake {
        let fake = Fake::start(&["USD"]).await;
        {
            let mut st = fake.state.lock().unwrap();
            st.engine = true;
            st.page = 2;
        }
        fake
    }

    pub fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The route answers with `fault` next time.
    pub fn fault(&self, route: &str, fault: Fault) {
        self.state.lock().unwrap().faults.push((route.to_string(), fault));
    }

    pub fn calls(&self, route: &str) -> usize {
        self.state.lock().unwrap().calls.iter().filter(|c| c.as_str() == route).count()
    }

    /// Requests whose route starts with `prefix`.
    pub fn calls_like(&self, prefix: &str) -> usize {
        self.state.lock().unwrap().calls.iter().filter(|c| c.starts_with(prefix)).count()
    }

    pub fn made(&self, id: &str) -> u32 {
        self.state.lock().unwrap().made.get(id).copied().unwrap_or(0)
    }

    /// How often refund `id` was made.
    pub fn refunds_made(&self, id: &str) -> u32 {
        self.state.lock().unwrap().refunds_made.get(id).copied().unwrap_or(0)
    }

    /// Refund `id` as the provider now has it, changed by `f`.
    pub fn refund<T>(&self, id: &str, f: impl FnOnce(&mut Refund) -> T) -> T {
        let mut st = self.state.lock().unwrap();
        f(st.refunds.get_mut(id).unwrap_or_else(|| panic!("the fake provider has no refund {id}")))
    }

    /// A refund made at the provider without Ferrum (its dashboard): `amount` in the smallest unit, of payment `payment`.
    pub fn refund_elsewhere(&self, id: &str, payment: &str, amount: i64, status: &str) {
        let mut st = self.state.lock().unwrap();
        let currency = st.payments.get(payment).map(|p| p.currency.clone()).unwrap_or_default();
        let r = Refund { id: id.to_string(), payment: payment.to_string(), amount, currency, status: status.to_string(), ..Default::default() };
        st.refunds.insert(id.to_string(), r);
    }

    pub fn with<T>(&self, id: &str, f: impl FnOnce(&mut Pay) -> T) -> T {
        let mut st = self.state.lock().unwrap();
        f(st.payments.get_mut(id).unwrap_or_else(|| panic!("the fake provider has no payment {id}")))
    }

    /// The payer pays on the page: held, or taken at once.
    pub fn pay(&self, id: &str) {
        self.with(id, |p| {
            if p.manual {
                p.status = "requires_capture".into();
            } else {
                p.status = "succeeded".into();
                let amount = p.amount;
                p.take(amount);
            }
        });
    }

    pub fn set(&self, id: &str, status: &str) {
        self.with(id, |p| p.status = status.to_string());
    }

    /// What it would answer for payment `id`, with `status` instead of its own: an answer for a test to give.
    pub fn view_as(&self, id: &str, status: &str) -> Value {
        self.with(id, |p| {
            let mut v = p.view();
            v["status"] = json!(status);
            v
        })
    }

    pub fn ids(&self) -> Vec<String> {
        self.state.lock().unwrap().payments.keys().cloned().collect()
    }

    /// The provisioner's status, changed by `f`.
    pub fn status(&self, f: impl FnOnce(&mut Value)) {
        f(&mut self.state.lock().unwrap().status);
    }

    /// One of the provisioner's ten checks set to `state`.
    pub fn check(&self, name: &str, state: &str) {
        self.status(|s| {
            for c in s["checks"].as_array_mut().unwrap() {
                if c["name"] == name {
                    c["state"] = json!(state);
                    c["words"] = json!(format!("{name} is {state} here"));
                }
            }
        });
    }

    /// The live keys of merchant `m`.
    pub fn keys_of(&self, m: &str) -> Vec<String> {
        let st = self.state.lock().unwrap();
        st.keys.iter().filter(|(k, (of, _))| of == m && !st.revoked.contains(*k)).map(|(k, _)| k.clone()).collect()
    }

    /// A key for merchant `m` made by the engine's operator (`reissue`), every other key of it revoked.
    pub fn reissue(&self, m: &str) -> String {
        let mut st = self.state.lock().unwrap();
        let old: Vec<String> = st.keys.iter().filter(|(_, (of, _))| of == m).map(|(k, _)| k.clone()).collect();
        st.revoked.extend(old);
        Self::issue(&mut st, m)["api_key"].as_str().unwrap().to_string()
    }

    /// The engine's database as it is now, for a later restore.
    pub fn snapshot(&self) -> Saved {
        let st = self.state.lock().unwrap();
        Saved {
            payments: st.payments.clone(),
            made: st.made.clone(),
            keys: st.keys.clone(),
            profiles: st.profiles.clone(),
            connectors: st.connectors.clone(),
            routings: st.routings.clone(),
            active: st.active.clone(),
        }
    }

    /// The engine's database restored to `saved`, as `ferrum-hyperswitch`'s restore does it (README, "Backup and
    /// restore"): what was made since is gone, a key issued since no longer counts, a key revoked since stays revoked (the
    /// provisioner revokes it again), the provisioner's own record (merchants, holds) stays, and the epoch's restore
    /// count rises.
    pub fn restore(&self, saved: &Saved) {
        let mut st = self.state.lock().unwrap();
        let s = saved.clone();
        (st.payments, st.made, st.keys, st.profiles, st.connectors, st.routings, st.active) =
            (s.payments, s.made, s.keys, s.profiles, s.connectors, s.routings, s.active);
        st.restores += 1;
        let epoch = format!("7301.1.16384.{}.inc{}", st.restores, self.port);
        st.status["epoch"] = json!(epoch);
    }

    /// What make answers when it could not make this company's merchant this time (README: `"complete": false`; make
    /// again for it).
    pub fn incomplete(workspace: &str, company: &str) -> Value {
        json!({"workspace": workspace, "organization_id": "org_x", "complete": false, "merchants": [
            {"company": company, "merchant_id": merchant_of(company), "error": {"code": "hyperswitch_unavailable", "message": "Hyperswitch did not answer"}}]})
    }

    fn issue(st: &mut State, m: &str) -> Value {
        st.serial += 1;
        let (key, id) = (format!("snd_{m}_{}", st.serial), format!("key_{}", st.serial));
        st.keys.insert(key.clone(), (m.to_string(), id.clone()));
        st.keyed.insert(m.to_string());
        let expires = (chrono::Utc::now() + chrono::Duration::days(365)).to_rfc3339();
        json!({"api_key": key, "key_id": id, "expires_at": expires})
    }

    fn handle(&self, method: &str, path: &str, headers: &BTreeMap<String, String>, body: &Value) -> (u16, Value) {
        let mut st = self.state.lock().unwrap();
        let (twice, ref_is_id) = (st.twice, st.ref_is_id);
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        let key = headers.get("api-key").cloned().unwrap_or_default();
        // A revoked key reaches nothing.
        if !key.is_empty() && st.revoked.contains(&key) && !st.keep_revoked {
            return err(401, "IR_01", "API key not provided or invalid API key used");
        }
        // The key is merchant `m`'s, live.
        let owns = |st: &State, m: &str| st.keys.get(&key).is_some_and(|(of, _)| of == m) && (st.keep_revoked || !st.revoked.contains(&key));
        if parts.first() == Some(&"v1") {
            return Self::provisioner(&mut st, method, &parts[1..], headers, body);
        }
        // An engine's payment routes: a key it does not know is refused, and another merchant's payment is not found.
        if st.engine && parts.first() == Some(&"payments") {
            let Some(m) = st.keys.get(&key).map(|(m, _)| m.clone()) else { return err(401, "IR_01", "API key not provided or invalid API key used") };
            if parts.get(1).and_then(|id| st.payments.get(*id)).is_some_and(|p| p.merchant != m) {
                return err(404, "HE_02", "Payment does not exist in our records");
            }
        }
        match (method, parts.as_slice()) {
            ("GET", ["account"]) => (200, json!({"merchant_id": st.account, "currencies": st.currencies})),
            // An engine's accounts: every route names its merchant, and takes only that merchant's key.
            ("GET", ["accounts", m]) => {
                if key == st.admin_key {
                    (200, json!({"merchant_id": m, "metadata": {"ferrum_workspace": st.merchants.get(*m)}}))
                } else {
                    err(401, "IR_01", "Access forbidden, invalid API key")
                }
            }
            (_, ["account", m, ..]) if !owns(&st, m) => err(401, "IR_01", "Merchant ID from route and Processor Merchant Id do not match"),
            ("GET", ["account", m, "business_profile"]) => {
                let list: Vec<Value> = st.profiles.iter().filter(|(_, p)| p.merchant == *m).map(|(id, p)| p.view(id)).collect();
                (200, json!(list))
            }
            ("POST", ["account", m, "business_profile"]) => {
                st.serial += 1;
                let id = format!("pro_{}", st.serial);
                let mut p = Profile { merchant: m.to_string(), retries: json!(true), ..Default::default() };
                p.take(body);
                let view = p.view(&id);
                st.profiles.insert(id, p);
                (200, view)
            }
            ("GET", ["account", m, "business_profile", id]) => match st.profiles.get(*id).filter(|p| p.merchant == *m) {
                Some(p) => (200, p.view(id)),
                None => err(404, "HE_02", "Business profile does not exist"),
            },
            ("POST", ["account", m, "business_profile", id]) => match st.profiles.get_mut(*id).filter(|p| p.merchant == *m) {
                Some(p) => {
                    p.take(body);
                    (200, p.view(id))
                }
                None => err(404, "HE_02", "Business profile does not exist"),
            },
            ("GET", ["account", m, "connectors"]) => {
                let items: Vec<Value> = st.connectors.iter().filter(|(_, c)| c.merchant == *m).map(|(id, c)| c.view(id)).collect();
                (200, json!({"items": items}))
            }
            ("POST", ["account", m, "connectors"]) => {
                st.serial += 1;
                let id = format!("mca_{}", st.serial);
                let c = Connector {
                    merchant: m.to_string(),
                    profile: body["profile_id"].clone(),
                    name: body["connector_name"].as_str().unwrap_or_default().to_string(),
                    label: body["connector_label"].clone(),
                    disabled: body["disabled"].as_bool().unwrap_or(false),
                    test_mode: body["test_mode"].as_bool().unwrap_or(false),
                    methods: filled(&body["payment_methods_enabled"]),
                    credentials: body["connector_account_details"].clone(),
                    webhook: body["connector_webhook_details"].clone(),
                };
                let view = c.view(&id);
                st.connectors.insert(id, c);
                (200, view)
            }
            ("GET", ["account", m, "connectors", id]) => match st.connectors.get(*id).filter(|c| c.merchant == *m) {
                Some(c) => (200, c.view(id)),
                None => err(404, "HE_02", "Merchant connector account does not exist"),
            },
            ("POST", ["account", m, "connectors", id]) => match st.connectors.get_mut(*id).filter(|c| c.merchant == *m) {
                Some(c) => {
                    if let Some(d) = body["disabled"].as_bool() {
                        c.disabled = d;
                    }
                    if let Some(t) = body["test_mode"].as_bool() {
                        c.test_mode = t;
                    }
                    if !body["payment_methods_enabled"].is_null() {
                        c.methods = filled(&body["payment_methods_enabled"]);
                    }
                    if !body["connector_account_details"].is_null() {
                        c.credentials = body["connector_account_details"].clone();
                    }
                    if !body["connector_webhook_details"].is_null() {
                        c.webhook = body["connector_webhook_details"].clone();
                    }
                    (200, c.view(id))
                }
                None => err(404, "HE_02", "Merchant connector account does not exist"),
            },
            ("DELETE", ["account", m, "connectors", id]) => match st.connectors.get(*id).filter(|c| c.merchant == *m) {
                Some(_) => {
                    st.connectors.remove(*id);
                    (200, json!({"merchant_connector_id": id, "deleted": true}))
                }
                None => err(404, "HE_02", "Merchant connector account does not exist"),
            },
            ("GET", ["account", _, "routing", profile, "active"]) => {
                let active = st.active.get(*profile).and_then(|id| st.routings.get(id)).cloned();
                (200, json!({"routing": active}))
            }
            ("POST", ["account", _, "routing", profile]) => {
                st.serial += 1;
                let id = format!("routing_{}", st.serial);
                let mut algo = json!({"kind": body["kind"], "connectors": body["connectors"]});
                algo["id"] = json!(id);
                algo["profile"] = json!(profile);
                st.routings.insert(id.clone(), algo);
                (200, json!({"id": id}))
            }
            ("POST", ["account", _, "routing", profile, "activate", id]) => {
                if !st.routings.contains_key(*id) {
                    return err(404, "HE_02", "Routing algorithm does not exist");
                }
                st.active.insert(profile.to_string(), id.to_string());
                (200, json!({"id": id}))
            }
            // Paged as a real list is: `page` at a time, after the last one of the page before.
            ("GET", ["account", m, "payments", "since", since, "after", after @ ..]) => {
                let since: i64 = since.parse().unwrap_or(0);
                let mut all: Vec<(i64, String)> = st.payments.values().filter(|p| p.merchant == *m && p.at >= since).map(|p| (p.at, p.id.clone())).collect();
                all.sort();
                let from = match after.first() {
                    Some(a) => all.iter().position(|(_, id)| id == a).map_or(all.len(), |i| i + 1),
                    None => 0,
                };
                let page = if st.page == 0 { all.len() } else { st.page };
                let refs: Vec<String> = all.into_iter().skip(from).take(page).map(|(_, id)| id).collect();
                (200, json!({"refs": refs}))
            }
            ("POST", ["payments"]) => {
                let id = body["payment_id"].as_str().unwrap_or_default().to_string();
                if st.payments.contains_key(&id) && !twice {
                    return err(400, "HE_01", "The payment with the specified payment_id already exists in our records");
                }
                let merchant = st.keys.get(&key).map(|(m, _)| m.clone()).unwrap_or_default();
                let p = Pay {
                    id: id.clone(),
                    status: "requires_payment_method".into(),
                    amount: body["amount"].as_i64().unwrap_or(0),
                    currency: body["currency"].as_str().unwrap_or_default().to_string(),
                    manual: body["capture_method"] == "manual",
                    ours: body["metadata"]["ours"].clone(),
                    attempt: body["metadata"]["attempt"].clone(),
                    captures: vec![],
                    ref_is_id,
                    auth_ref: Value::Null,
                    error: Value::Null,
                    merchant,
                    profile: body["profile_id"].clone(),
                    connector: Value::Null,
                    attempts: vec![],
                    at: chrono::Utc::now().timestamp(),
                };
                let view = p.view();
                st.payments.insert(id.clone(), p);
                *st.made.entry(id).or_default() += 1;
                (200, view)
            }
            ("GET", ["payments", id]) if st.reads_fail => {
                let _ = id;
                (500, json!({"error": {"message": "down"}}))
            }
            ("GET", ["payments", id]) => match st.payments.get(*id) {
                Some(p) => (200, p.view()),
                None => err(404, "HE_02", "Payment does not exist in our records"),
            },
            ("POST", ["payments", id, action]) => {
                let Some(p) = st.payments.get_mut(*id) else { return err(404, "HE_02", "Payment does not exist in our records") };
                match (*action, p.status.as_str()) {
                    ("capture", "requires_capture") | ("capture", "succeeded") if twice || p.status == "requires_capture" => {
                        let amount = body["amount_to_capture"].as_i64().unwrap_or(p.amount);
                        p.take(amount);
                        p.status = "succeeded".into();
                        (200, p.view())
                    }
                    ("capture", _) => err(400, "IR_14", "This Payment could not be captured because it has a payment.status of succeeded"),
                    ("cancel", "requires_payment_method" | "requires_capture" | "approved") => {
                        p.status = "cancelled".into();
                        (200, p.view())
                    }
                    ("cancel", s) => err(400, "IR_16", &format!("You cannot cancel this payment because it has status {s}")),
                    ("complete", "approved") => {
                        if body["capture"] == true {
                            let amount = p.amount;
                            p.take(amount);
                            p.status = "succeeded".into();
                        } else {
                            p.status = "requires_capture".into();
                        }
                        (200, p.view())
                    }
                    _ => err(400, "IR_06", "not now"),
                }
            }
            ("POST", ["refunds"]) => {
                let id = body["refund_id"].as_str().unwrap_or_default().to_string();
                if st.refunds.contains_key(&id) && !twice {
                    return err(400, "HE_01", "Duplicate refund request. Refund already attempted with the refund ID");
                }
                let payment = body["payment_id"].as_str().unwrap_or_default().to_string();
                let Some(p) = st.payments.get(&payment) else { return err(404, "HE_02", "Payment does not exist in our records") };
                let taken: i64 = p.captures.iter().filter_map(|c| c["amount"].as_i64()).sum();
                let given: i64 = st.refunds.values().filter(|r| r.payment == payment && r.status != "failed").map(|r| r.amount).sum();
                let amount = body["amount"].as_i64().unwrap_or(0);
                if amount <= 0 || amount > taken - given {
                    return err(400, "IR_13", "The refund amount exceeds the amount captured");
                }
                let status = if st.refund_status.is_empty() { "pending".to_string() } else { st.refund_status.clone() };
                let r = Refund { id: id.clone(), payment, amount, currency: p.currency.clone(), status, reason: body["reason"].clone(), error: Value::Null };
                let view = r.view();
                st.refunds.insert(id.clone(), r);
                *st.refunds_made.entry(id).or_default() += 1;
                (200, view)
            }
            ("GET", ["refunds", id]) if st.reads_fail => {
                let _ = id;
                (500, json!({"error": {"message": "down"}}))
            }
            ("GET", ["refunds", id]) => match st.refunds.get(*id) {
                Some(r) => (200, r.view()),
                None => err(404, "HE_02", "Refund does not exist in our records"),
            },
            _ => err(404, "HE_02", "no such route"),
        }
    }

    /// `ferrum-hyperswitch`'s provisioner, as its README says it answers.
    fn provisioner(st: &mut State, method: &str, parts: &[&str], headers: &BTreeMap<String, String>, body: &Value) -> (u16, Value) {
        if headers.get("authorization").map(String::as_str) != Some(format!("Bearer {}", st.token).as_str()) {
            return err(401, "unauthorized", "unauthorized");
        }
        let workspace = body["workspace"].as_str().unwrap_or_default().to_string();
        let given = body["key"].as_str().unwrap_or_default().to_string();
        if !given.is_empty() {
            st.seen_keys.push(given.clone());
        }
        let live = |st: &State, k: &str| st.keys.get(k).filter(|_| !st.revoked.contains(k)).map(|(m, _)| m.clone());
        let mine = |st: &State, k: &str| live(st, k).is_some_and(|m| st.merchants.get(&m) == Some(&workspace));
        match (method, parts) {
            ("GET", ["status"]) => {
                let mut s = st.status.clone();
                s["holds"] = json!(st.holds.iter().map(|w| json!({"workspace": w, "since": "2026-11-20T00:00:00Z"})).collect::<Vec<_>>());
                (200, s)
            }
            ("POST", ["make"]) => {
                let has_keyed = st.merchants.iter().any(|(m, w)| w == &workspace && st.keyed.contains(m));
                if has_keyed && !mine(st, &given) {
                    return err(403, "not_this_workspace", "make for this workspace needs a live key of one of its merchants");
                }
                let org = st.orgs.entry(workspace.clone()).or_insert_with(|| format!("org_{}", workspace.chars().take(8).collect::<String>())).clone();
                let mut merchants = Vec::new();
                for c in body["companies"].as_array().cloned().unwrap_or_default() {
                    let company = c.as_str().unwrap_or_default().to_string();
                    let m = merchant_of(&company);
                    match st.merchants.get(&m) {
                        Some(w) if w != &workspace => return err(409, "merchant_of_another_workspace", "this merchant is another workspace's"),
                        Some(_) => merchants.push(json!({"company": company, "merchant_id": m, "made": false, "key": null})),
                        None => {
                            st.merchants.insert(m.clone(), workspace.clone());
                            let key = Self::issue(st, &m);
                            merchants.push(json!({"company": company, "merchant_id": m, "made": true, "key": key}));
                        }
                    }
                }
                (200, json!({"workspace": workspace, "organization_id": org, "merchants": merchants, "complete": true}))
            }
            ("POST", ["rotate"]) => {
                let m = merchant_of(body["company"].as_str().unwrap_or_default());
                if live(st, &given).as_deref() != Some(m.as_str()) || !mine(st, &given) {
                    return err(401, "key_refused", "the key is not a live key of this merchant");
                }
                let request = body["request"].as_str().unwrap_or_default().to_string();
                if let Some(before) = st.rotations.get(&request).cloned() {
                    st.revoked.insert(before);
                }
                let key = Self::issue(st, &m);
                st.rotations.insert(request, key["api_key"].as_str().unwrap_or_default().to_string());
                (200, json!({"merchant_id": m, "key": key}))
            }
            ("POST", ["revoke"]) => {
                let m = merchant_of(body["company"].as_str().unwrap_or_default());
                let with = body["with"].as_str().unwrap_or_default();
                let by = if live(st, &given).as_deref() == Some(m.as_str()) { given.clone() } else { with.to_string() };
                if live(st, &by).as_deref() != Some(m.as_str()) || !mine(st, &by) {
                    return err(401, "key_refused", "neither key is a live key of this merchant");
                }
                let key_id = st.keys.get(&given).map(|(_, id)| id.clone()).unwrap_or_default();
                st.revoked.insert(given);
                (200, json!({"merchant_id": m, "key_id": key_id, "revoked": true}))
            }
            ("POST", [verb @ ("hold" | "release")]) => {
                if !mine(st, &given) {
                    return err(401, "key_refused", "the key is not a live key of this workspace");
                }
                if *verb == "release" && !st.status["restoring"].is_null() {
                    return err(409, "restore_under_way", "a restore is under way");
                }
                if *verb == "hold" {
                    st.holds.insert(workspace.clone());
                } else {
                    st.holds.remove(&workspace);
                }
                (200, json!({"workspace": workspace, "held": *verb == "hold", "since": "2026-11-20T00:00:00Z"}))
            }
            _ => err(404, "not_found", "no such call"),
        }
    }
}

async fn read(s: &mut tokio::net::TcpStream) -> (String, String, BTreeMap<String, String>, Value) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = s.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf).to_string();
        if let Some(end) = text.find("\r\n\r\n") {
            let len = text[..end]
                .lines()
                .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                .unwrap_or(0);
            if buf.len() >= end + 4 + len {
                break;
            }
        }
    }
    let text = String::from_utf8_lossy(&buf).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or_default().split_whitespace();
    let (method, path) = (first.next().unwrap_or_default().to_string(), first.next().unwrap_or("/").to_string());
    let headers = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    let path = path.split('?').next().unwrap_or_default().to_string();
    (method, path, headers, serde_json::from_str(body).unwrap_or(Value::Null))
}
