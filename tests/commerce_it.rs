//! The online store end to end against a real PostgreSQL (`FERRUM_COMMERCE_TEST_DATABASE_URL`,
//! default `postgres://ferrum:ferrum@localhost:5432/ferrum_commerce_test`; the database is reset).
//!
//! Drives the storefront exactly as a browser would — through the package's `Site` handler,
//! public and signed in — and confirms payments the way a gateway plugin does: as its service
//! user, paid through the Payments app's stand-in provider (`payments_fake/`), whose events Commerce's sink follows.

use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings, ListQuery, Site, SiteRequest};
use ferrum_meta::{Catalog, PermissionDef};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// Payments' stand-in provider (copied unchanged from `ferrum-app-payments/tests/common/`).
#[path = "payments_fake/fakepay.rs"]
#[allow(dead_code)]
mod fakepay;
use fakepay::Fake;

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

fn n(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn dec(v: &Value) -> Decimal {
    match v {
        Value::String(s) => Decimal::from_str(s).unwrap_or_else(|_| panic!("not a decimal: {s}")),
        Value::Number(x) => Decimal::from_str(&x.to_string()).unwrap(),
        Value::Null => Decimal::ZERO,
        other => panic!("not a decimal: {other}"),
    }
}

fn uid(doc: &Doc) -> Uuid {
    doc["id"].as_str().unwrap().parse().unwrap()
}

fn db_url() -> String {
    std::env::var("FERRUM_COMMERCE_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_commerce_test".into())
}

/// A kernel on the test database as the server boots one (the apps registered each as itself), the vault open or not.
async fn kernel(db: Db) -> Arc<Kernel> {
    kernel_with(db, false).await
}

/// The same, with the Telecom app and Commerce's Phone Check connector (`commerce_telecom`) when `telecom`.
async fn kernel_with(db: Db, telecom: bool) -> Arc<Kernel> {
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_erp::packages().expect("ERP's packages"));
    // A web order's payments are the Payments app's.
    packages.extend(ferrum_app_payments::packages().expect("Payments' packages"));
    // The Phone Check connector needs Telecom, which most of these tests do not install (Bookings leaves its connector out alike).
    let connector = |n: &str| telecom || n != "commerce_telecom";
    packages.extend(ferrum_app_commerce::packages().expect("app packages").into_iter().filter(|p| connector(p.name())));
    if telecom {
        packages.extend(ferrum_app_telecom::packages().expect("telecom packages"));
    }
    packages.extend(ferrum_app_crm::packages().expect("crm packages"));
    packages.extend(ferrum_finance::packages().expect("finance packages"));
    packages.extend(ferrum_stock_ops::packages().expect("stock operations packages"));
    let catalog = Catalog::from_packages(packages).expect("catalog");
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    hooks.app("erp", &[], ferrum_app_erp::register);
    let erp_packages: Vec<String> = ferrum_app_erp::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.own("erp", &erp_packages);
    for source in ferrum_app_erp::reports() {
        ferrum_domain::reports::add_source(source);
    }
    hooks.app("payments", &[], ferrum_app_payments::register);
    let payments_packages: Vec<String> = ferrum_app_payments::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.own("payments", &payments_packages);
    // Commerce's own packages, as the server says an app owns them: its calls through `uses` are granted by them.
    let commerce_packages: Vec<String> = ferrum_app_commerce::packages().unwrap().iter().map(|p| p.name().to_string()).filter(|n| connector(n)).collect();
    hooks.app("commerce", &[], ferrum_app_commerce::register);
    hooks.own("commerce", &commerce_packages);
    if telecom {
        hooks.app("telecom", &[], ferrum_app_telecom::register);
        let telecom_packages: Vec<String> = ferrum_app_telecom::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
        hooks.own("telecom", &telecom_packages);
    }
    ferrum_app_crm::register(&mut hooks);
    ferrum_finance::register(&mut hooks);
    ferrum_stock_ops::register(&mut hooks);
    for source in ferrum_app_commerce::reports() {
        ferrum_domain::reports::add_source(source);
    }
    // Messages with a secret value (a gift card's code) are sealed by the vault while they wait; the mailer opens them.
    // Telecom's simulator connects only on a server that knows its own address (its status reports are posted to it); nothing
    // listens there in these tests, so a report's delivery is left failing and nothing here waits for one.
    // Payments' stand-in provider listens on this machine; Telecom's simulator connects only on a server that knows
    // its own address.
    let settings = KernelSettings {
        connection_hosts: vec!["127.0.0.1".into()],
        public_url: Some("http://127.0.0.1:9".into()),
        webhooks_allow_private: telecom,
        ..Default::default()
    };
    Kernel::boot(db, catalog, hooks, settings, Some(Arc::new(Captured))).await.expect("boot")
}

/// What the server's mailer was handed, in order: (to, subject, html). Each fresh kernel starts it afresh.
static SENT: Mutex<Vec<(String, String, String)>> = Mutex::new(Vec::new());

struct Captured;

#[async_trait::async_trait]
impl ferrum_kernel::Mailer for Captured {
    async fn send(&self, to: &str, subject: &str, html: &str) -> ferrum_kernel::Result<()> {
        SENT.lock().unwrap_or_else(|e| e.into_inner()).push((to.to_string(), subject.to_string(), html.to_string()));
        Ok(())
    }
}

async fn fresh_kernel() -> Arc<Kernel> {
    fresh_kernel_with(false).await
}

async fn fresh_kernel_with(telecom: bool) -> Arc<Kernel> {
    let url = db_url();
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 12, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists vault cascade; drop schema if exists public cascade; create schema public;").execute(&db.pool).await.expect("reset");
    // The vault, opened as a server opens it (its credential slot, from the address's password), once migrated.
    let opener = ferrum_kernel::vault::Opener {
        database_url: url,
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    };
    ferrum_kernel::vault::open(&db, opener, false).await.expect("the vault");
    SENT.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let k = kernel_with(db, telecom).await;
    ferrum_domain::maintenance(&k).await.expect("maintenance");
    k
}

/// The mails sent to `to`, oldest first, as the mailer got them (secret values opened): the outbox handed over.
async fn opened_mails(t: &T, to: &str) -> Vec<(String, String)> {
    while t.k.dispatch_outbox_once().await.unwrap_or(0) > 0 {}
    SENT.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|m| m.0 == to).map(|m| (m.1.clone(), m.2.clone())).collect()
}

/// What Payments takes a test store's money through: the stand-in provider, a card account on it (taking at once), a
/// held-card account (taking at shipment) and a manual account (bank transfer and cash on delivery).
#[derive(Clone)]
struct PayKit {
    fake: Fake,
    card: Uuid,
    held: Uuid,
    bank: Uuid,
}

/// The test's Payments kit (each scenario makes its own; scenarios run one at a time).
static PAY: Mutex<Option<PayKit>> = Mutex::new(None);

fn kit() -> PayKit {
    PAY.lock().unwrap_or_else(|e| e.into_inner()).clone().expect("the store's payment accounts (payments_for)")
}

/// A person's context at a screen, stepped up just now (Payments' `common::request`).
async fn screen(k: &Kernel, of: &Ctx) -> Ctx {
    use ferrum_kernel::zones::{Credential, Entry, Placed, Zones};
    let entry = Arc::new(Entry { zones: Arc::new(Zones::default()), placed: Placed::Nowhere, address: "10.1.2.3".into(), credential: Credential::Token });
    let c = k.request_ctx_as(of.tenant, of.user, None, "it".into(), &entry, true).await.expect("a request's context");
    Ctx { proof: ferrum_kernel::controls::Proof::Person { at: Some(chrono::Utc::now()), staff: true }, ..c }
}

/// The stand-in's description, its address filled in (Payments' `common::description`).
fn stand_in(fake: &Fake) -> Value {
    let text = include_str!("payments_fake/fakepay.yaml");
    let files: std::collections::BTreeMap<String, String> =
        [("package.yaml".to_string(), format!("package: fakepay\nversion: 0.1.0\n{text}"))].into_iter().collect();
    let pkg = ferrum_meta::catalog::load_package_files(&files).expect("fakepay.yaml");
    serde_json::from_str(&pkg.manifest.connections[0]["description"].to_string().replace("BASE", &fake.base())).unwrap()
}

/// The provider's id of a payment's attempt (Payments' `World::chosen`).
fn chosen(pi: Uuid, attempt: i32) -> String {
    let a = |n: i32| b"0123456789abcdefghijklmnopqrstuvwxyz"[n as usize] as char;
    let mut out = format!("fp{}{}", a(attempt / 36), a(attempt % 36));
    out.push_str(&pi.simple().to_string());
    out
}

/// The store's payment accounts in Payments, made by the administrator at a screen as Payments requires.
async fn payments_for(t: &T, company: Uuid, code: &str) -> PayKit {
    let fake = Fake::start(&[code]).await;
    let admin = screen(&t.k, &t.ctx).await;
    let input: ferrum_kernel::connections::ConnectionInput =
        serde_json::from_value(json!({"name": "fakepay", "label": "fakepay", "description": stand_in(&fake),
        "secrets": {"api_key": "sk_test_1", "webhook_secret": "whsec"}, "enabled": true}))
        .expect("a connection");
    let conn = ferrum_app_payments::save_connection(&t.k, t.ctx.tenant, None, &input).await.expect("the stand-in's connection");
    let inr = t.find_one("Currency", json!({"code": code})).await;
    let bank = t.find_one("Account", json!({"account_name": "Primary Bank", "company": company.to_string()})).await;
    let walk_in = t.insert("Customer", json!({"customer_name": "Walk-in"})).await;
    let account = |name: &str, conn: Option<Uuid>, capture: &str| {
        json!({"account_name": name, "company": company, "connection_id": conn.map(|c| c.to_string()), "currency": inr["id"], "capture": capture,
               "clearing_account": bank["id"], "default_customer": walk_in["id"], "instructions": "Pay to account 12345"})
    };
    let mut made = vec![];
    for (name, conn, capture) in [("Cards", Some(conn), "Automatic"), ("Held cards", Some(conn), "Manual"), ("Bank transfer", None, "Automatic")] {
        made.push(uid(&t.k.insert(&admin, "PaymentAccount", obj(account(name, conn, capture))).await.unwrap_or_else(|e| panic!("account {name}: {e:?}"))));
    }
    let pk = PayKit { fake, card: made[0], held: made[1], bank: made[2] };
    *PAY.lock().unwrap_or_else(|e| e.into_inner()) = Some(pk.clone());
    settle(t).await;
    pk
}

/// Runs the queued jobs and hands out the events (Commerce's sink among their consumers) until nothing is left.
async fn settle(t: &T) {
    for _ in 0..60 {
        let jobs = t.k.run_jobs_once(8).await.expect("jobs");
        let events = t.k.dispatch_outbox_once().await.expect("events");
        if jobs == 0 && events == 0 {
            return;
        }
    }
    panic!("jobs and events did not settle");
}

/// Payment `intent` runs out (its page closes): Payments' upkeep expires it, then the events run; Commerce's upkeep
/// follows the order as a repair.
async fn expire_payment(t: &T, intent: Uuid) {
    settle(t).await;
    t.sql(&format!("update e_payment_intent set expires_at = now() - interval '1 minute' where id = '{intent}'")).await;
    ferrum_app_payments::maintenance(&t.k, t.ctx.tenant).await.expect("Payments' upkeep");
    settle(t).await;
    ferrum_app_commerce::maintenance(&t.k, t.ctx.tenant).await.expect("Commerce's upkeep");
    settle(t).await;
}

/// The provider refuses payment `intent` (a card declined), read back by Payments, then the events run.
async fn fail_payment(t: &T, intent: Uuid) {
    settle(t).await;
    kit().fake.set(&chosen(intent, 1), "failed");
    let mgr = payments_manager(t).await;
    t.k.run_action(&mgr, "PaymentIntent", intent, "sync", Value::Null).await.expect("sync");
    settle(t).await;
}

/// A Payments Manager of the store's workspace, at a screen.
async fn payments_manager(t: &T) -> Ctx {
    let email = format!("payments-{}@shop.test", Uuid::now_v7().simple());
    let u = t.k.create_user(&t.ctx, &email, "Payments Manager", None, &["Payments Manager".to_string()], false).await.expect("a payments manager");
    let c = t.k.load_ctx(t.ctx.tenant, u, None, "it".into()).await.expect("ctx");
    screen(&t.k, &c).await
}

/// Who confirmed a payment before Payments: kept for the scenarios' signatures; Payments' stand-in and its managers
/// confirm now (`pay`).
async fn gateway(t: &T, _name: &str) -> Ctx {
    t.ctx.clone()
}

struct T {
    k: Arc<Kernel>,
    ctx: Ctx,
    site: Arc<dyn Site>,
}

type Res = ferrum_kernel::Result<Value>;

impl T {
    async fn insert(&self, entity: &str, v: Value) -> Doc {
        self.k.insert(&self.ctx, entity, obj(v)).await.unwrap_or_else(|e| panic!("insert {entity}: {e:?}"))
    }
    async fn get(&self, entity: &str, id: Uuid) -> Doc {
        self.k.get(&self.ctx, entity, id, false).await.unwrap_or_else(|e| panic!("get {entity}: {e:?}"))
    }
    async fn submit(&self, entity: &str, id: Uuid) -> Doc {
        self.k.submit(&self.ctx, entity, id, None).await.unwrap_or_else(|e| panic!("submit {entity}: {e:?}"))
    }
    async fn find_one(&self, entity: &str, filters: Value) -> Doc {
        let q = ListQuery { filters: ferrum_kernel::query::parse_filters(&filters).unwrap(), ..Default::default() };
        let page = self.k.list(&self.ctx, entity, &q).await.unwrap();
        assert_eq!(page.rows.len(), 1, "{entity} {filters}");
        page.rows[0].clone()
    }
    async fn count(&self, entity: &str, filters: Value) -> usize {
        let q = ListQuery { filters: ferrum_kernel::query::parse_filters(&filters).unwrap(), limit: Some(500), ..Default::default() };
        self.k.list(&self.ctx, entity, &q).await.unwrap().rows.len()
    }
    async fn sql(&self, sql: &str) {
        let mut tx = self.k.db.tenant_tx(self.ctx.tenant).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string())).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }
    /// One storefront request, as the server would hand it to the package.
    async fn call(&self, user: Option<&Ctx>, method: &str, path: &str, headers: &[(&str, &str)], body: Option<Value>) -> Res {
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let query: Map<String, Value> =
            query.split('&').filter(|p| !p.is_empty()).filter_map(|p| p.split_once('=')).map(|(k, v)| (k.into(), json!(v))).collect();
        let req = SiteRequest {
            tenant: self.ctx.tenant,
            user: user.cloned(),
            method: method.into(),
            path: path.into(),
            query,
            headers: headers.iter().map(|(k, v)| (k.to_string(), json!(v))).collect(),
            body: body.map(|b| b.to_string().into_bytes()).unwrap_or_default(),
            client_ip: "203.0.113.7".into(),
        };
        let resp = self.site.handle(&self.k, req).await?;
        assert_eq!(resp.content_type, "application/json");
        assert!(resp.headers.iter().any(|(k, v)| k == "cache-control" && v == "no-store"));
        Ok(serde_json::from_slice(&resp.body).expect("json body"))
    }
    async fn ok(&self, user: Option<&Ctx>, method: &str, path: &str, headers: &[(&str, &str)], body: Option<Value>) -> Value {
        self.call(user, method, path, headers, body).await.unwrap_or_else(|e| panic!("{method} {path}: {e:?}"))
    }
    async fn get_pub(&self, path: &str) -> Value {
        self.ok(None, "GET", path, &[], None).await
    }
    async fn cart(&self, token: &str, method: &str, path: &str, body: Option<Value>) -> Res {
        self.call(None, method, path, &[("x-cart-token", token)], body).await
    }
    async fn cart_ok(&self, token: &str, method: &str, path: &str, body: Option<Value>) -> Value {
        self.cart(token, method, path, body).await.unwrap_or_else(|e| panic!("{method} {path}: {e:?}"))
    }
    async fn new_cart(&self, user: Option<&Ctx>, items: Value) -> (String, Value) {
        let guard = self.solved().await;
        let v = self.ok(user, "POST", "/cart", &[], Some(json!({"items": items, "guard": guard, "website": ""}))).await;
        (v["token"].as_str().unwrap().to_string(), v["cart"].clone())
    }
    /// The storefront's cart challenge, solved as the page's script does (the platform's proof of work).
    async fn solved(&self) -> Value {
        let c = self.get_pub("/cart/challenge").await;
        let (token, bits) = (c["token"].as_str().unwrap().to_string(), c["bits"].as_u64().unwrap() as u32);
        let nonce = (0u64..).find(|n| ferrum_kernel::guard::work_done(&token, &n.to_string(), bits)).unwrap();
        json!({"token": token, "nonce": nonce.to_string()})
    }
    async fn checkout(&self, user: Option<&Ctx>, token: &str, key: &str, body: Value) -> Res {
        self.call(user, "POST", "/checkout", &[("x-cart-token", token), ("idempotency-key", key)], Some(body)).await
    }
    async fn report(&self, name: &str, params: &[(&str, &str)]) -> Value {
        let p: HashMap<String, String> = params.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        ferrum_domain::reports::run(&self.k, &self.ctx, name, &p).await.unwrap_or_else(|e| panic!("report {name}: {e:?}"))
    }
    /// Sellable quantity as the storefront shows it (the store shows quantities in this test).
    async fn available(&self, slug: &str) -> Decimal {
        dec(&self.get_pub(&format!("/items/{slug}")).await["available_qty"])
    }
}

fn field_error(r: &Res, field: &str) -> String {
    match r {
        Err(Error::Validation(f)) => f.iter().find(|x| x.field == field).map(|x| x.message.clone()).unwrap_or_else(|| panic!("no error on {field}: {f:?}")),
        other => panic!("expected a validation error on {field}, got {other:?}"),
    }
}

const GUEST: &str = "asha@example.com";

fn address(country: &str) -> Value {
    json!({"line1": "12 MG Road", "line2": "Flat 4", "city": "Bengaluru", "state": "Karnataka", "postal_code": "560001", "country": country})
}

fn details(email: &str, name: &str, country: &str) -> Value {
    json!({"email": email, "name": name, "phone": "+91 98450 00000", "shipping_address": address(country)})
}

/// The tests share one database that each of them resets: one at a time.
static DB: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn storefront_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    // Same runtime shape as the server: unoptimized async hook chains need more than 2 MiB.
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let k = fresh_kernel().await;
    let tenant = k
        .create_tenant(NewTenant {
            slug: "shop".into(),
            name: "Web Shop".into(),
            admin_email: "admin@shop.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["payments".into(), "commerce".into()],
            settings: Some(json!({"fiscal_year_start_month": 4})),
        })
        .await
        .expect("tenant");
    let session = k.login("shop", "admin@shop.test", "Correct-Horse-9").await.expect("login");
    let ctx = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    // The administrator works at a screen (refunds and Payments' accounts are approved there).
    let ctx = screen(&k, &ctx).await;
    let site = k.hooks.site("commerce").cloned().expect("storefront registered");
    let t = T { k: k.clone(), ctx, site };

    // ───────────── no store yet: the storefront is closed ─────────────
    assert!(matches!(t.call(None, "GET", "/catalog", &[], None).await, Err(Error::NotFound(_))));
    // The store's reports do not ask a person for a company id: with no Store Settings (and no company to fall back on) they say so in a sentence.
    let dates: HashMap<String, String> =
        [("from_date", "2026-10-14"), ("to_date", "2026-11-12"), ("group_by", "Day")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    match ferrum_domain::reports::run(&t.k, &t.ctx, "web_sales", &dates).await {
        Err(Error::Invalid(m)) => assert!(m.contains("not set up") && m.contains("Store Settings"), "{m}"),
        other => panic!("a store that is not set up must say so: {other:?}"),
    }

    // ───────────── company, items, prices, stock, taxes ─────────────
    let inr = t.find_one("Currency", json!({"code": "INR"})).await;
    let company = t.insert("Company", json!({"company_name": "Web Shop Pvt Ltd", "abbr": "WS", "default_currency": inr["id"]})).await;
    let cid = uid(&company);
    let stores = t.find_one("Warehouse", json!({"warehouse_name": "Stores", "company": cid.to_string()})).await;
    let output_tax = t.find_one("Account", json!({"account_name": "Output Tax", "company": cid.to_string()})).await;
    let vat = t
        .insert(
            "TaxTemplate",
            json!({"title": "VAT 18%", "company": cid.to_string(), "kind": "Sales", "is_default": true,
                   "rows": [{"charge_type": "On Net Total", "account": output_tax["id"], "description": "VAT", "rate": "18"}]}),
        )
        .await;
    let products = t.find_one("ItemGroup", json!({"group_name": "Products"})).await;
    let services = t.find_one("ItemGroup", json!({"group_name": "Services"})).await;
    let nos = t.find_one("Uom", json!({"uom_name": "Nos"})).await;
    let item = |code: &str, name: &str, extra: Value| {
        let mut v = json!({"item_code": code, "item_name": name, "item_group": products["id"], "stock_uom": nos["id"]});
        v.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap());
        v
    };
    let mug = uid(&t.insert("Item", item("MUG", "Blue Mug", json!({}))).await);
    let tee = uid(&t.insert("Item", item("TEE", "Logo Tee", json!({"tax_rates": [{"tax_account": output_tax["id"], "rate": "5"}]}))).await);
    let secret = uid(&t.insert("Item", item("SECRET", "Secret Prototype", json!({}))).await);
    let ship = uid(&t.insert("Item", item("SHIP", "Shipping", json!({"is_stock_item": false, "item_group": services["id"]}))).await);
    let selling = t.find_one("PriceList", json!({"price_list_name": "Standard Selling"})).await;
    for (it, rate) in [(mug, "250"), (tee, "499.5"), (secret, "100")] {
        t.insert("ItemPrice", json!({"item": it.to_string(), "price_list": selling["id"], "rate": rate})).await;
    }
    let opening = t
        .insert(
            "StockEntry",
            json!({"company": cid.to_string(), "purpose": "Opening Stock", "items": [
                {"item": mug.to_string(), "qty": "10", "basic_rate": "90", "target_warehouse": stores["id"]},
                {"item": tee.to_string(), "qty": "3", "basic_rate": "200", "target_warehouse": stores["id"]},
                {"item": secret.to_string(), "qty": "5", "basic_rate": "50", "target_warehouse": stores["id"]}]}),
        )
        .await;
    t.submit("StockEntry", uid(&opening)).await;

    // ───────────── store settings ─────────────
    let individual = t.find_one("CustomerGroup", json!({"group_name": "Individual"})).await;
    let bad =
        t.k.insert(
            &t.ctx,
            "StoreSettings",
            obj(json!({"store_name": "X", "company": cid.to_string(), "currency": inr["id"], "price_list": selling["id"],
            "fulfilment_warehouse": stores["id"], "shipping_item": mug.to_string(), "payment_methods": [{"gateway": "Pay Pal", "label": "x"}]})),
        )
        .await;
    match &bad {
        Err(Error::Validation(f)) => {
            assert!(f.iter().any(|x| x.field == "shipping_item"), "{f:?}");
            assert!(f.iter().any(|x| x.field == "gateway"), "{f:?}");
        }
        other => panic!("bad settings accepted: {other:?}"),
    }
    let pk = payments_for(&t, cid, "INR").await;
    let settings = t
        .insert(
            "StoreSettings",
            json!({"store_name": "Web Shop", "company": cid.to_string(), "currency": inr["id"], "price_list": selling["id"], "tax_template": sid(&vat),
                   "display_prices_with_tax": true, "warehouses": [{"warehouse": stores["id"]}], "fulfilment_warehouse": stores["id"],
                   "enforce_stock": true, "show_stock_quantity": true, "allow_guest_checkout": true, "default_customer_group": individual["id"],
                   "shipping_item": ship.to_string(), "allowed_countries": [{"country_code": " in ", "country_name": "India"}, {"country_code": "DE", "country_name": "Germany"}],
                   "payment_methods": [{"gateway": "fakepay", "label": "Card", "expiry_minutes": 30, "pay_account": pk.card},
                                       {"gateway": "Cash on Delivery", "label": "Cash on delivery", "expiry_minutes": 0, "instructions": "Pay the courier.", "pay_account": pk.bank}],
                   "terms_url": "https://shop.example.com/terms", "store_url": "https://shop.example.com"}),
        )
        .await;
    assert_eq!(settings["allowed_countries"][0]["country_code"], json!("IN"), "country codes normalized");

    // ───────────── catalog content ─────────────
    let kitchen = t.insert("ItemCategory", json!({"category_name": "Kitchen & Dining"})).await;
    assert_eq!(kitchen["slug"], json!("kitchen-dining"));
    let mugs_cat = t.insert("ItemCategory", json!({"category_name": "Mugs", "parent_category": sid(&kitchen)})).await;
    let apparel = t.insert("ItemCategory", json!({"category_name": "Apparel"})).await;
    let cycle = t.k.update(&t.ctx, "ItemCategory", uid(&kitchen), obj(json!({"parent_category": sid(&mugs_cat)})), None).await;
    assert!(cycle.is_err(), "category trees cannot loop");
    let mug_wi = t
        .insert(
            "WebsiteItem",
            json!({"item": mug.to_string(), "published": true, "ranking": 10, "weight_kg": "0.4", "short_description": "A sturdy stoneware mug",
                   "long_description": "## Blue Mug\nDishwasher safe.", "images": [{"image": "https://cdn.example.com/mug.jpg", "alt_text": "Blue mug"}],
                   "categories": [{"category": sid(&mugs_cat)}]}),
        )
        .await;
    assert_eq!(mug_wi["title"], json!("Blue Mug"), "title from the item");
    assert_eq!(mug_wi["slug"], json!("blue-mug"));
    t.insert(
        "WebsiteItem",
        json!({"item": tee.to_string(), "title": "Logo Tee", "published": true, "ranking": 5, "weight_kg": "0.2", "max_qty": "5",
                   "categories": [{"category": sid(&apparel)}], "related_items": [{"website_item": sid(&mug_wi)}]}),
    )
    .await;
    t.insert("WebsiteItem", json!({"item": secret.to_string(), "title": "Secret Prototype", "published": false})).await;
    let dup_slug = t.k.insert(&t.ctx, "WebsiteItem", obj(json!({"item": ship.to_string(), "slug": "Blue Mug"}))).await;
    assert!(matches!(dup_slug, Err(Error::Validation(ref f)) if f.iter().any(|x| x.field == "slug")), "{dup_slug:?}");
    let twin = t.k.insert(&t.ctx, "WebsiteItem", obj(json!({"item": mug.to_string(), "slug": "mug-again"}))).await;
    assert!(matches!(twin, Err(Error::Validation(ref f)) if f.iter().any(|x| x.field == "item")), "{twin:?}");

    // ───────────── the storefront's pages on a host of its own (Ferrum apps-ui.md §7.3) ─────────────
    let page = |path: &str, query: &[(&str, &str)], from_server: bool| {
        let mut headers = Map::new();
        if from_server {
            headers.insert("x-ferrum-site-api".into(), json!("/api/site/shop/commerce"));
            headers.insert("x-ferrum-site-origin".into(), json!("https://shop.example.com"));
        }
        let req = SiteRequest {
            tenant,
            user: None,
            method: "GET".into(),
            path: format!("/_site{path}"),
            query: query.iter().map(|(k, v)| (k.to_string(), json!(v))).collect(),
            headers,
            body: vec![],
            client_ip: "203.0.113.7".into(),
        };
        let (site, k) = (t.site.clone(), t.k.clone());
        async move {
            let r = site.handle(&k, req).await?;
            Ok::<_, Error>((r.status, r.content_type, r.headers, String::from_utf8(r.body).unwrap()))
        }
    };
    let (status, ctype, _, home) = page("/", &[], true).await.unwrap();
    assert_eq!((status, ctype.as_str()), (200, "text/html; charset=utf-8"));
    assert!(home.contains(r#"href="/p/blue-mug""#) && home.contains("Logo Tee") && !home.contains("Secret Prototype"), "{home}");
    assert!(home.contains(r#"data-api="/api/site/shop/commerce""#) && home.contains(r#"<link rel="canonical" href="https://shop.example.com/">"#));
    assert!(home.contains(r#"<a href="/c/kitchen-dining">Kitchen &amp; Dining</a>"#), "categories, escaped");
    let (_, _, _, mug_page) = page("/p/blue-mug", &[], true).await.unwrap();
    assert!(mug_page.contains(r#""@type":"Product""#) && mug_page.contains(r#"<img src="https://cdn.example.com/mug.jpg" alt="Blue mug""#), "{mug_page}");
    assert!(mug_page.contains("<p>## Blue Mug<br>Dishwasher safe.</p>"), "the description as plain text: {mug_page}");
    assert!(mug_page.contains(r#"data-item="blue-mug""#), "it can be added to the cart");
    assert_eq!(page("/p/secret-prototype", &[], true).await.unwrap().0, 404, "not published, not there");
    let (_, _, _, cat) = page("/c/kitchen-dining", &[], true).await.unwrap();
    assert!(cat.contains("Blue Mug") && !cat.contains("Logo Tee") && cat.contains(r#"href="/c/mugs""#), "a category with its subcategory's items: {cat}");
    assert_eq!(page("/c/nothing", &[], true).await.unwrap().0, 404);
    let (_, _, _, found) = page("/search", &[("q", "tee")], true).await.unwrap();
    assert!(found.contains("Logo Tee") && !found.contains("Blue Mug") && found.contains(r#"<meta name="robots" content="noindex">"#));
    let (_, _, _, robots) = page("/robots.txt", &[], true).await.unwrap();
    assert!(robots.contains("Sitemap: https://shop.example.com/sitemap.xml") && robots.contains("Disallow: /checkout"));
    let (_, ctype, _, sitemap) = page("/sitemap.xml", &[], true).await.unwrap();
    assert!(ctype.starts_with("application/xml") && sitemap.contains("<loc>https://shop.example.com/p/blue-mug</loc>") && !sitemap.contains("secret"));
    assert!(sitemap.contains("<loc>https://shop.example.com/c/mugs</loc>"));
    let (_, ctype, headers, _) = page("/assets/store.js", &[], true).await.unwrap();
    assert!(ctype.starts_with("text/javascript") && headers.iter().any(|(k, v)| k == "cache-control" && v.contains("immutable")));
    assert_eq!(page("/cart", &[], true).await.unwrap().0, 200);
    assert_eq!(page("/nowhere", &[], true).await.unwrap().0, 404);
    assert!(matches!(page("/", &[], false).await, Err(Error::NotFound(_))), "pages come only through a site host");

    // ───────────── shipping rules ─────────────
    let standard = t
        .insert(
            "ShippingRule",
            json!({"label": "Standard (India)", "basis": "Order Amount", "countries": [{"country_code": "in"}],
                   "bands": [{"from_value": "0", "to_value": "1000", "amount": "80"}, {"from_value": "1000", "to_value": "0", "amount": "0"}]}),
        )
        .await;
    let courier = t
        .insert(
            "ShippingRule",
            json!({"label": "Courier (Germany)", "basis": "Total Weight", "countries": [{"country_code": "DE"}],
                   "bands": [{"from_value": "0", "to_value": "1", "amount": "500"}, {"from_value": "1", "to_value": "5", "amount": "900"}]}),
        )
        .await;
    let overlap = t
        .k
        .insert(&t.ctx, "ShippingRule", obj(json!({"label": "Bad", "basis": "Order Amount", "bands": [{"from_value": "0", "to_value": "500", "amount": "1"}, {"from_value": "400", "to_value": "0", "amount": "2"}]})))
        .await;
    assert!(matches!(overlap, Err(Error::Validation(_))), "overlapping bands refused: {overlap:?}");

    // ───────────── coupons gate their pricing rules ─────────────
    let mug_rule = t.insert("PricingRule", json!({"title": "10% off mugs", "apply_on": "Item", "item": mug.to_string(), "discount_percent": "10"})).await;
    let mug10 = t.insert("CouponCode", json!({"code": " mug10 ", "pricing_rule": sid(&mug_rule), "max_uses": 1, "max_uses_per_customer": 1})).await;
    assert_eq!(mug10["code"], json!("MUG10"));
    let gated = t.get("PricingRule", uid(&mug_rule)).await;
    assert_eq!(gated["condition"], json!(format!("doc.coupon_rule == '{}'", uid(&mug_rule))), "the rule only applies with the coupon");
    let ungate = t.k.update(&t.ctx, "PricingRule", uid(&mug_rule), obj(json!({"condition": null})), None).await;
    assert!(matches!(ungate, Err(Error::Validation(ref f)) if f.iter().any(|x| x.field == "condition")), "the gate stays: {ungate:?}");
    let yesterday = (chrono::Utc::now().date_naive() - chrono::Duration::days(1)).to_string();
    let old_rule = t.insert("PricingRule", json!({"title": "Old promo", "apply_on": "All Items", "discount_percent": "50"})).await;
    t.insert("CouponCode", json!({"code": "OLD50", "pricing_rule": sid(&old_rule), "valid_upto": yesterday})).await;
    let secret_rule =
        t.insert("PricingRule", json!({"title": "Prototype promo", "apply_on": "Item", "item": secret.to_string(), "discount_percent": "5"})).await;
    t.insert("CouponCode", json!({"code": "PROTO5", "pricing_rule": sid(&secret_rule)})).await;
    // A staff order is never discounted by a coupon's rule.
    let sys = Ctx::system(tenant, t.k.registry.schema(tenant).await.unwrap());
    let staff_preview =
        t.k.preview(&sys, "SalesOrder", obj(json!({"company": cid.to_string(), "items": [{"item": mug.to_string(), "qty": "1"}]}))).await.unwrap();
    assert_eq!(dec(&staff_preview["items"][0]["rate"]), n("250"), "no coupon, no discount");

    // ───────────── users: a gateway plugin's service user, portal customers ─────────────
    let gateway_user = |name: &'static str| {
        let k = t.k.clone();
        let admin = t.ctx.clone();
        async move {
            let role = format!("plugin:{name}");
            for entity in ["OrderRefund"] {
                let p = PermissionDef { entity: entity.into(), read: true, write: true, ..Default::default() };
                k.set_role_permission(&admin, &role, &p).await.unwrap();
            }
            let u = k.create_user(&admin, &format!("{name}@plugins.ferrum.invalid"), &format!("Plugin: {name}"), None, &[role], false).await.unwrap();
            k.load_ctx(tenant, u, None, format!("plugin-{name}")).await.unwrap()
        }
    };
    let fakepay = gateway_user("fakepay").await;
    let otherpay = gateway_user("otherpay").await;
    let portal_user = |email: &'static str| {
        let k = t.k.clone();
        let admin = t.ctx.clone();
        async move {
            let u = k.create_user(&admin, email, "Customer", Some("Correct-Horse-9"), &[], false).await.unwrap();
            k.load_ctx(tenant, u, None, "portal".into()).await.unwrap()
        }
    };
    let rahul = portal_user("rahul@example.com").await;
    let priya_user = portal_user("priya@example.com").await;
    let manager =
        t.k.create_user(&t.ctx, "manager@shop.test", "Store Manager", Some("Correct-Horse-9"), &["Website Manager".to_string()], false).await.unwrap();
    let sales_user = t.k.create_user(&t.ctx, "sales@shop.test", "Sales", Some("Correct-Horse-9"), &["Sales User".to_string()], false).await.unwrap();
    let sales_user = t.k.load_ctx(tenant, sales_user, None, "sales".into()).await.unwrap();

    // ───────────── the public catalog ─────────────
    let store = t.get_pub("/store").await;
    assert_eq!(store["name"], json!("Web Shop"));
    assert_eq!(store["currency"], json!("INR"));
    assert_eq!(store["payment_methods"].as_array().unwrap().len(), 2);
    let cats = t.get_pub("/categories").await;
    assert_eq!(cats["categories"][0]["name"], json!("Apparel"));
    assert_eq!(cats["categories"][1]["slug"], json!("kitchen-dining"));
    assert_eq!(cats["categories"][1]["children"][0]["slug"], json!("mugs"));
    let page = t.get_pub("/catalog").await;
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "unpublished items are not listed: {page}");
    assert_eq!(items[0]["slug"], json!("blue-mug"), "ranking first");
    assert_eq!(dec(&items[0]["price"]["list_price"]), n("250"));
    assert_eq!(dec(&items[0]["price"]["price_with_tax"]), n("295"), "18% VAT");
    assert_eq!(dec(&items[1]["price"]["price_with_tax"]), n("524.48"), "5% item rate: 499.5 x 1.05 = 524.475 rounds half up");
    assert_eq!(items[0]["in_stock"], json!(true));
    assert_eq!(items[0]["image"]["url"], json!("https://cdn.example.com/mug.jpg"));
    let raw = page.to_string();
    for leak in ["valuation", "basic_rate", "\"90\"", "item_tax_rates", "token_hash"] {
        assert!(!raw.contains(leak), "catalog leaks {leak}: {raw}");
    }
    let kitchen_page = t.get_pub("/catalog?category=kitchen-dining").await;
    assert_eq!(kitchen_page["items"].as_array().unwrap().len(), 1, "a category includes its subcategories");
    assert_eq!(t.get_pub("/catalog?q=TEE").await["items"][0]["slug"], json!("logo-tee"), "search by code");
    assert_eq!(t.get_pub("/catalog?max_price=300").await["items"].as_array().unwrap().len(), 1);
    let first = t.get_pub("/catalog?sort=price_desc&limit=1").await;
    assert_eq!(first["items"][0]["slug"], json!("logo-tee"));
    let cursor = first["next_cursor"].as_str().expect("more").to_string();
    let second = t.get_pub(&format!("/catalog?sort=price_desc&limit=1&cursor={cursor}")).await;
    assert_eq!(second["items"][0]["slug"], json!("blue-mug"));
    assert!(second["next_cursor"].is_null());
    assert!(matches!(t.call(None, "GET", &format!("/catalog?sort=name&cursor={cursor}"), &[], None).await, Err(Error::Invalid(_))), "cursor of another sort");
    let mug_page = t.get_pub("/items/blue-mug").await;
    assert_eq!(mug_page["sku"], json!("MUG"));
    assert_eq!(mug_page["unit"]["whole_number"], json!(true));
    assert_eq!(dec(&mug_page["available_qty"]), n("10"));
    assert_eq!(mug_page["categories"][0]["slug"], json!("mugs"));
    let tee_page = t.get_pub("/items/logo-tee").await;
    assert_eq!(tee_page["related"][0]["slug"], json!("blue-mug"));
    assert_eq!(dec(&tee_page["max_qty"]), n("5"));
    assert!(matches!(t.call(None, "GET", "/items/secret-prototype", &[], None).await, Err(Error::NotFound(_))), "unpublished");

    // ───────────── cart: server prices, refusals ─────────────
    let (a, cart) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 2}])).await;
    assert_eq!(cart["items"][0]["qty"], json!("2"));
    assert_eq!(cart["items"][0]["available"], json!(true));
    assert!(cart["missing"].as_array().unwrap().contains(&json!("email")));
    let cart = t
        .cart_ok(&a, "POST", "/cart/items", Some(json!({"item": "logo-tee", "qty": "1", "price": "1", "price_list_rate": "1", "rate": "1", "amount": "1"})))
        .await;
    let tee_line = cart["items"].as_array().unwrap().iter().find(|l| l["item"] == json!("logo-tee")).unwrap().clone();
    assert_eq!(dec(&tee_line["price"]), n("499.5"), "client-sent prices are ignored");
    let refused = t.cart(&a, "PUT", "/cart/details", Some(json!({"grand_total": "1"}))).await;
    assert_eq!(field_error(&refused, "grand_total"), "unknown field");
    let unpublished = t.cart(&a, "POST", "/cart/items", Some(json!({"item": "secret-prototype"}))).await;
    assert_eq!(field_error(&unpublished, "item"), "this item is not available");
    let too_many = t.cart(&a, "POST", "/cart/items", Some(json!({"item": "blue-mug", "qty": 9}))).await;
    assert_eq!(field_error(&too_many, "qty"), "only 10 available", "2 in the cart + 9 > 10 in stock");
    let over_limit = t.cart(&a, "PUT", &format!("/cart/items/{}", tee_line["id"].as_str().unwrap()), Some(json!({"qty": 6}))).await;
    assert_eq!(field_error(&over_limit, "qty"), "at most 5 per order");
    let over_stock = t.cart(&a, "PUT", &format!("/cart/items/{}", tee_line["id"].as_str().unwrap()), Some(json!({"qty": 4}))).await;
    assert_eq!(field_error(&over_stock, "qty"), "only 3 available");
    let fraction = t.cart(&a, "POST", "/cart/items", Some(json!({"item": "blue-mug", "qty": "0.5"}))).await;
    assert_eq!(field_error(&fraction, "qty"), "must be a whole number");
    assert!(matches!(t.cart("not-a-token", "GET", "/cart", None).await, Err(Error::NotFound(_))));

    // Totals before an address: no shipping rule applies yet.
    let cart = t.cart_ok(&a, "GET", "/cart", None).await;
    assert_eq!(dec(&cart["totals"]["subtotal"]), n("999.5"));
    assert_eq!(dec(&cart["totals"]["total_taxes"]), n("114.98"), "90 + 24.975 rounded once per tax row");
    assert_eq!(dec(&cart["totals"]["grand_total"]), n("1114.48"));
    assert!(cart["missing"].as_array().unwrap().contains(&json!("shipping_method")));
    let bad_country = t.cart(&a, "PUT", "/cart/details", Some(json!({"shipping_address": address("US")}))).await;
    assert_eq!(field_error(&bad_country, "shipping_address.country"), "we do not ship to this country");
    let bad_email = t.cart(&a, "PUT", "/cart/details", Some(json!({"email": "not-an-email"}))).await;
    assert_eq!(field_error(&bad_email, "email"), "not a valid email address");

    // Germany: weight bands (0.4 x 2 + 0.2 = 1.0 kg, in [1, 5) → 900).
    let cart = t.cart_ok(&a, "PUT", "/cart/details", Some(details(GUEST, "Asha Rao", "DE"))).await;
    assert_eq!(cart["shipping"]["label"], json!("Courier (Germany)"), "the only applicable rule is chosen");
    assert_eq!(dec(&cart["totals"]["shipping"]), n("900"));
    let options = t.cart_ok(&a, "GET", "/cart/shipping-options", None).await;
    assert_eq!(options["options"].as_array().unwrap().len(), 1);
    // India: amount bands, 999.5 < 1000 → 80.
    let cart = t.cart_ok(&a, "PUT", "/cart/details", Some(json!({"shipping_address": address("IN")}))).await;
    assert_eq!(cart["shipping"]["id"], json!(sid(&standard)));
    assert_eq!(dec(&cart["totals"]["shipping"]), n("80"));
    let wrong_rule = t.cart(&a, "PUT", "/cart/shipping", Some(json!({"shipping_method": sid(&courier)}))).await;
    assert_eq!(field_error(&wrong_rule, "shipping_method"), "this shipping method is not available for your cart and address");
    assert_eq!(dec(&cart["totals"]["total_taxes"]), n("129.38"), "shipping is taxed: 90 + 24.975 + 14.4");
    assert_eq!(dec(&cart["totals"]["grand_total"]), n("1208.88"));
    assert_eq!(cart["missing"], json!([]));
    // Free from 1000: a third mug drops the shipping line; back to two brings it back.
    let mug_line = cart["items"].as_array().unwrap().iter().find(|l| l["item"] == json!("blue-mug")).unwrap()["id"].as_str().unwrap().to_string();
    let three = t.cart_ok(&a, "PUT", &format!("/cart/items/{mug_line}"), Some(json!({"qty": 3}))).await;
    assert_eq!(dec(&three["totals"]["shipping"]), Decimal::ZERO);
    assert_eq!(three["items"].as_array().unwrap().len(), 2, "no shipping line among the items");
    let cart = t.cart_ok(&a, "PUT", &format!("/cart/items/{mug_line}"), Some(json!({"qty": 2}))).await;
    assert_eq!(dec(&cart["totals"]["grand_total"]), n("1208.88"));

    // The same lines through the selling engine on a sales order give the same totals.
    let preview =
        t.k.preview(
            &sys,
            "SalesOrder",
            obj(json!({"company": cid.to_string(), "items": [{"item": mug.to_string(), "qty": "2"}, {"item": tee.to_string(), "qty": "1"},
                                                              {"item": ship.to_string(), "qty": "1", "price_list_rate": "80", "discount_percent": "0"}]})),
        )
        .await
        .unwrap();
    assert_eq!(dec(&preview["total_taxes"]), dec(&cart["totals"]["total_taxes"]));
    assert_eq!(dec(&preview["grand_total"]), dec(&cart["totals"]["grand_total"]));

    // ───────────── coupons ─────────────
    assert_eq!(field_error(&t.cart(&a, "PUT", "/cart/coupon", Some(json!({"code": "NOPE1"}))).await, "coupon_code"), "this coupon code is not valid");
    assert_eq!(field_error(&t.cart(&a, "PUT", "/cart/coupon", Some(json!({"code": "old50"}))).await, "coupon_code"), "this coupon has expired");
    assert_eq!(
        field_error(&t.cart(&a, "PUT", "/cart/coupon", Some(json!({"code": "PROTO5"}))).await, "coupon_code"),
        "this coupon does not apply to the items in your cart"
    );
    let cart = t.cart_ok(&a, "PUT", "/cart/coupon", Some(json!({"code": "mug10"}))).await;
    assert_eq!(cart["coupon"]["code"], json!("MUG10"));
    let mug_view = cart["items"].as_array().unwrap().iter().find(|l| l["item"] == json!("blue-mug")).unwrap().clone();
    assert_eq!((dec(&mug_view["list_price"]), dec(&mug_view["price"])), (n("250"), n("225")));
    assert_eq!(dec(&cart["totals"]["discount"]), n("50"));
    assert_eq!(dec(&cart["totals"]["total_taxes"]), n("120.38"), "81 + 24.975 + 14.4");
    assert_eq!(dec(&cart["totals"]["grand_total"]), n("1149.88"));

    // ───────────── checkout ─────────────
    let no_terms = t.checkout(None, &a, "order-a-0001", json!({"payment_method": "fakepay"})).await;
    assert_eq!(field_error(&no_terms, "accept_terms"), "accept the terms to place the order");
    let no_method = t.checkout(None, &a, "order-a-0001", json!({"payment_method": "bitcoin", "accept_terms": true})).await;
    field_error(&no_method, "payment_method");
    let short_key = t.checkout(None, &a, "short", json!({"payment_method": "fakepay", "accept_terms": true})).await;
    field_error(&short_key, "idempotency_key");
    let stale = t.checkout(None, &a, "order-a-0001", json!({"payment_method": "fakepay", "accept_terms": true, "expected_total": "1208.88"})).await;
    assert!(matches!(stale, Err(Error::Conflict(ref m)) if m.contains("1149.88")), "{stale:?}");
    let evil = t.checkout(None, &a, "order-a-0001", json!({"payment_method": "fakepay", "accept_terms": true, "return_url": "https://evil.example/x"})).await;
    field_error(&evil, "return_url");
    let body_a = json!({"payment_method": "fakepay", "accept_terms": true, "expected_total": "1149.88", "return_url": "https://shop.example.com/thanks"});
    let placed = t.checkout(None, &a, "order-a-0001", body_a.clone()).await.expect("checkout");
    let number_a = placed["order"]["number"].as_str().unwrap().to_string();
    let token_a = placed["order_token"].as_str().unwrap().to_string();
    let pr_a: Uuid = placed["payment"]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(placed["payment"]["status"], json!("Open"));
    assert_eq!(dec(&placed["payment"]["amount"]), n("1149.88"));
    assert_eq!(placed["order"]["payment_status"], json!("Pending"));
    assert_eq!(dec(&placed["order"]["totals"]["grand_total"]), n("1149.88"));
    assert_eq!(dec(&placed["order"]["shipping"]["amount"]), n("80"));
    assert_eq!(placed["order"]["items"].as_array().unwrap().len(), 2);
    // Same key: the same order, once.
    let again = t.checkout(None, &a, "order-a-0001", body_a.clone()).await.expect("replay");
    assert_eq!(again["order"]["number"], json!(number_a));
    assert_eq!(again["order_token"], json!(token_a));
    assert_eq!(t.count("SalesOrder", json!({"number": number_a})).await, 1);
    let so_a_id = t.find_one("SalesOrder", json!({"number": number_a})).await["id"].clone();
    assert_eq!(t.count("PaymentIntent", json!({"source_id": so_a_id})).await, 1, "one payment, asked once");
    let other_key = t.checkout(None, &a, "order-a-0002", body_a.clone()).await;
    assert!(matches!(other_key, Err(Error::Conflict(_))), "{other_key:?}");
    let frozen = t.cart(&a, "POST", "/cart/items", Some(json!({"item": "blue-mug"}))).await;
    assert!(matches!(frozen, Err(Error::Conflict(_))), "an ordered cart is frozen: {frozen:?}");
    let so_a = t.find_one("SalesOrder", json!({"number": number_a})).await;
    let so_a = t.get("SalesOrder", uid(&so_a)).await;
    assert_eq!(so_a["docstatus"], json!(1));
    assert_eq!(so_a["status"], json!("To Deliver and Bill"));
    assert_eq!(so_a["commerce_web_order"], json!(true));
    assert_eq!(so_a["commerce_contact_email"], json!(GUEST));
    assert_eq!(dec(&so_a["grand_total"]), n("1149.88"), "the order is priced exactly like the cart");
    let guest_a = t.get("Customer", so_a["customer"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!(guest_a["commerce_guest"], json!(true));
    assert_eq!(guest_a["customer_group"], individual["id"]);
    assert_eq!(dec(&t.get("CouponCode", uid(&mug10)).await["used_count"]), Decimal::ONE);
    assert_eq!(t.available("blue-mug").await, n("8"), "the order reserves its stock");
    let told: Vec<String> = {
        let mut tx = t.k.db.tenant_tx(tenant).await.unwrap();
        sqlx::query_scalar("select title from notification where tenant_id = $1 and user_id = $2").bind(tenant).bind(manager).fetch_all(&mut *tx).await.unwrap()
    };
    assert_eq!(told, vec![format!("New web order {number_a}")], "the store's managers hear about new web orders");

    // ───────────── coupon limits ─────────────
    let (b, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
    assert_eq!(field_error(&t.cart(&b, "PUT", "/cart/coupon", Some(json!({"code": "MUG10"}))).await, "coupon_code"), "this coupon has been used up");

    // ───────────── payment through Payments ─────────────
    let looked = t.ok(None, "GET", &format!("/payments/{pr_a}"), &[("x-order-token", token_a.as_str())], None).await;
    assert_eq!(looked["id"], json!(pr_a.to_string()));
    let bad_token = t.call(None, "GET", &format!("/payments/{pr_a}"), &[("x-order-token", "AAAA")], None).await;
    assert!(matches!(bad_token, Err(Error::NotFound(_))));
    let intent = t.get("PaymentIntent", pr_a).await;
    assert_eq!(
        (intent["source_entity"].clone(), intent["source_id"].clone(), intent["purpose"].clone(), intent["requested_by_app"].clone()),
        (json!("SalesOrder"), so_a["id"].clone(), json!("order"), json!("commerce"))
    );
    pay(&t, &fakepay, pr_a, n("1149.88"), "pi_1").await;
    let pe_a = uid(&t.find_one("PaymentEntry", json!({"payments_source_id": so_a["id"]})).await);
    let pe = t.get("PaymentEntry", pe_a).await;
    assert_eq!(pe["docstatus"], json!(1));
    assert_eq!(dec(&pe["paid_amount"]), n("1149.88"));
    assert_eq!(dec(&pe["unallocated_amount"]), n("1149.88"), "an advance on the order");
    assert_eq!(pe["payments_source_id"], so_a["id"]);
    assert_eq!(t.get("SalesOrder", uid(&so_a)).await["commerce_payment_status"], json!("Paid"));
    let cancel_paid = t.k.cancel(&t.ctx, "SalesOrder", uid(&so_a), None).await;
    assert!(matches!(cancel_paid, Err(Error::Invalid(ref m)) if m.contains("paid")), "{cancel_paid:?}");

    // Delivery and invoice: the advance settles the invoice.
    let dn = t.k.run_action(&t.ctx, "SalesOrder", uid(&so_a), "make_delivery_note", json!({})).await.unwrap();
    t.submit("DeliveryNote", dn["id"].as_str().unwrap().parse().unwrap()).await;
    let si = t.k.run_action(&t.ctx, "SalesOrder", uid(&so_a), "make_sales_invoice", json!({})).await.unwrap();
    let si = t.submit("SalesInvoice", si["id"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!(dec(&si["grand_total"]), n("1149.88"));
    let si = t.get("SalesInvoice", uid(&si)).await;
    assert_eq!(dec(&si["outstanding_amount"]), Decimal::ZERO, "the web payment is applied");
    assert_eq!(si["status"], json!("Paid"));
    assert_eq!(t.get("SalesOrder", uid(&so_a)).await["status"], json!("Completed"));
    assert_eq!(t.available("blue-mug").await, n("8"), "delivered stock left; nothing reserved any more");

    // ───────────── a guest using an existing customer's email ─────────────
    let priya = t
        .insert(
            "Customer",
            json!({"customer_name": "Priya Nair", "email": "priya@example.com", "billing_address": "7 Secret Lane, Kochi", "customer_group": individual["id"]}),
        )
        .await;
    let staff_so = t
        .insert(
            "SalesOrder",
            json!({"company": cid.to_string(), "customer": sid(&priya), "items": [{"item": mug.to_string(), "qty": "1", "warehouse": stores["id"]}]}),
        )
        .await;
    let staff_so = t.submit("SalesOrder", uid(&staff_so)).await;
    let (c, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
    t.cart_ok(&c, "PUT", "/cart/details", Some(details("Priya@Example.com", "Not Priya", "IN"))).await;
    let placed_c = t.checkout(None, &c, "order-c-0001", json!({"payment_method": "Cash on Delivery", "accept_terms": true})).await.expect("guest checkout");
    let raw = placed_c.to_string();
    assert!(!raw.contains("Secret Lane") && !raw.contains("Priya Nair"), "nothing of the existing customer leaks: {raw}");
    assert_eq!(placed_c["payment"]["instructions"], json!("Pay the courier."));
    let so_c = t.find_one("SalesOrder", json!({"number": placed_c["order"]["number"]})).await;
    assert_ne!(so_c["customer"], priya["id"], "not attached to the existing customer");
    let guest_c = t.get("Customer", so_c["customer"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!(guest_c["commerce_guest"], json!(true));
    assert_eq!(guest_c["email"], json!("priya@example.com"));
    let priya_after = t.get("Customer", uid(&priya)).await;
    assert_eq!((priya_after["customer_name"].clone(), priya_after["billing_address"].clone()), (json!("Priya Nair"), json!("7 Secret Lane, Kochi")));

    // ───────────── portal customers see only their own orders ─────────────
    let mine = t.ok(Some(&priya_user), "GET", "/orders", &[], None).await;
    let numbers: Vec<&Value> = mine["orders"].as_array().unwrap().iter().map(|o| &o["number"]).collect();
    assert_eq!(numbers, vec![&staff_so["number"]], "Priya sees her account's order, not the guest order placed with her email");
    let not_hers = t.call(Some(&priya_user), "GET", &format!("/orders/{}", placed_c["order"]["number"].as_str().unwrap()), &[], None).await;
    assert!(matches!(not_hers, Err(Error::NotFound(_))));
    assert!(matches!(t.call(None, "GET", "/orders", &[], None).await, Err(Error::Unauthorized(_))));
    // Rahul shops signed in: his checkout makes him a (verified) customer.
    let (r, _) = t.new_cart(Some(&rahul), json!([{"item": "logo-tee", "qty": 1}])).await;
    t.ok(Some(&rahul), "PUT", "/cart/details", &[("x-cart-token", r.as_str())], Some(details("rahul@example.com", "Rahul Menon", "IN"))).await;
    let placed_r =
        t.checkout(Some(&rahul), &r, "order-r-0001", json!({"payment_method": "Cash on Delivery", "accept_terms": true})).await.expect("portal checkout");
    let number_r = placed_r["order"]["number"].as_str().unwrap().to_string();
    let rahul_customer = t.find_one("Customer", json!({"email": "rahul@example.com"})).await;
    assert_eq!(rahul_customer["commerce_guest"], json!(false));
    let his = t.ok(Some(&rahul), "GET", "/orders", &[], None).await;
    assert_eq!(his["orders"].as_array().unwrap().len(), 1);
    assert_eq!(his["orders"][0]["number"], json!(number_r));
    assert!(t.ok(Some(&rahul), "GET", &format!("/orders/{number_r}"), &[], None).await["order"]["items"][0]["title"] == json!("Logo Tee"));
    let foreign = t.call(Some(&rahul), "GET", &format!("/orders/{}", staff_so["number"].as_str().unwrap()), &[], None).await;
    assert!(matches!(foreign, Err(Error::NotFound(_))), "another customer's order: {foreign:?}");
    assert_eq!(t.ok(Some(&rahul), "GET", "/invoices", &[], None).await["invoices"], json!([]));
    let again = t.ok(Some(&rahul), "POST", &format!("/orders/{number_r}/reorder"), &[], None).await;
    assert_eq!(again["cart"]["items"][0]["item"], json!("logo-tee"));
    assert!(again["token"].as_str().is_some_and(|tk| tk.len() == 43));
    // A second signed-in checkout reuses his customer.
    t.cart_ok(again["token"].as_str().unwrap(), "PUT", "/cart/details", Some(details("rahul@example.com", "Rahul Menon", "IN"))).await;

    // ───────────── guest order lookup ─────────────
    let lookup = t.ok(None, "POST", "/orders/lookup", &[], Some(json!({"number": number_a, "email": "ASHA@example.com", "token": token_a}))).await;
    assert_eq!(lookup["order"]["payment_status"], json!("Paid"));
    for (email, tok) in [("someone@example.com", token_a.as_str()), (GUEST, placed_c["order_token"].as_str().unwrap())] {
        let miss = t.call(None, "POST", "/orders/lookup", &[], Some(json!({"number": number_a, "email": email, "token": tok}))).await;
        assert!(matches!(miss, Err(Error::NotFound(_))), "{miss:?}");
    }

    // ───────────── two checkouts racing for the last tee ─────────────
    // 3 tees: 1 delivered on order A, 1 reserved by Rahul's order, 1 left.
    assert_eq!(t.available("logo-tee").await, n("1"));
    let (x, _) = t.new_cart(None, json!([{"item": "logo-tee", "qty": 1}])).await;
    let (y, _) = t.new_cart(None, json!([{"item": "logo-tee", "qty": 1}])).await;
    t.cart_ok(&x, "PUT", "/cart/details", Some(details("x@example.com", "X", "IN"))).await;
    t.cart_ok(&y, "PUT", "/cart/details", Some(details("y@example.com", "Y", "IN"))).await;
    let cod = json!({"payment_method": "Cash on Delivery", "accept_terms": true});
    let (rx, ry) = tokio::join!(t.checkout(None, &x, "race-x-0001", cod.clone()), t.checkout(None, &y, "race-y-0001", cod.clone()));
    assert_eq!([rx.is_ok(), ry.is_ok()].iter().filter(|ok| **ok).count(), 1, "exactly one gets the last tee: {rx:?} / {ry:?}");
    let loser = if rx.is_ok() { ry } else { rx };
    assert!(field_error(&loser, "items").contains("out of stock"), "{loser:?}");
    assert_eq!(t.available("logo-tee").await, Decimal::ZERO);
    assert_eq!(t.get_pub("/items/logo-tee").await["in_stock"], json!(false));
    assert_eq!(t.get_pub("/catalog?in_stock=1").await["items"].as_array().unwrap().len(), 1, "in-stock filter");

    // ───────────── an expired payment request cannot be paid; upkeep releases the stock ─────────────
    let (e, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 3}])).await;
    t.cart_ok(&e, "PUT", "/cart/details", Some(details("late@example.com", "Late Payer", "IN"))).await;
    let placed_e = t.checkout(None, &e, "order-e-0001", json!({"payment_method": "fakepay", "accept_terms": true})).await.expect("checkout e");
    let pr_e: Uuid = placed_e["payment"]["id"].as_str().unwrap().parse().unwrap();
    assert!(placed_e["payment"]["expires_at"].is_string());
    let before = t.available("blue-mug").await;
    expire_payment(&t, pr_e).await;
    assert_eq!(t.get("PaymentIntent", pr_e).await["status"], json!("Expired"));
    let so_e = t.find_one("SalesOrder", json!({"number": placed_e["order"]["number"]})).await;
    assert_eq!(so_e["docstatus"], json!(2), "the unpaid order is cancelled");
    assert_eq!((so_e["status"].clone(), so_e["commerce_payment_status"].clone()), (json!("Cancelled"), json!("Expired")));
    assert_eq!(t.available("blue-mug").await, before + n("3"), "its reservation is released");

    // ───────────── a failed payment, paid again by another method ─────────────
    let (f, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
    t.cart_ok(&f, "PUT", "/cart/details", Some(details("retry@example.com", "Retry", "IN"))).await;
    let placed_f = t.checkout(None, &f, "order-f-0001", json!({"payment_method": "fakepay", "accept_terms": true})).await.expect("checkout f");
    let pr_f: Uuid = placed_f["payment"]["id"].as_str().unwrap().parse().unwrap();
    fail_payment(&t, pr_f).await;
    let number_f = placed_f["order"]["number"].as_str().unwrap().to_string();
    let token_f = placed_f["order_token"].as_str().unwrap().to_string();
    let lookup = t.ok(None, "POST", "/orders/lookup", &[], Some(json!({"number": number_f, "email": "retry@example.com", "token": token_f}))).await;
    assert_eq!(lookup["order"]["payment_status"], json!("Failed"));
    let retry = t
        .ok(
            None,
            "POST",
            "/orders/pay",
            &[],
            Some(json!({"number": number_f, "email": "retry@example.com", "token": token_f, "payment_method": "Cash on Delivery"})),
        )
        .await;
    assert_eq!(retry["payment"]["status"], json!("Awaiting Payer"), "a manual account waits for the payer");
    assert_eq!(retry["payment"]["method"], json!("Cash on delivery"));
    let so_f = t.find_one("SalesOrder", json!({"number": number_f})).await;
    assert_eq!(so_f["commerce_payment_status"], json!("Pending"));
    // Payments' staff record the cash when the courier hands it over.
    let pr_cod: Uuid = retry["payment"]["id"].as_str().unwrap().parse().unwrap();
    pay(&t, &t.ctx, pr_cod, Decimal::ZERO, "courier-1").await;
    assert_eq!(t.get("SalesOrder", uid(&so_f)).await["commerce_payment_status"], json!("Paid"));

    // ───────────── reviews: visible once approved ─────────────
    let review = t
        .ok(
            None,
            "POST",
            "/items/blue-mug/reviews",
            &[],
            Some(json!({"rating": 5, "title": "Lovely", "review": "Keeps tea hot.", "name": "Asha", "email": GUEST})),
        )
        .await;
    assert_eq!(review["status"], json!("Pending"));
    let bad_rating = t.call(None, "POST", "/items/blue-mug/reviews", &[], Some(json!({"rating": 6, "name": "X", "email": "x@example.com"}))).await;
    assert_eq!(field_error(&bad_rating, "rating"), "rate the item from 1 to 5");
    let twice = t.call(None, "POST", "/items/blue-mug/reviews", &[], Some(json!({"rating": 4, "name": "Asha", "email": GUEST}))).await;
    assert!(matches!(twice, Err(Error::Conflict(_))));
    let stranger = t.ok(None, "POST", "/items/blue-mug/reviews", &[], Some(json!({"rating": 1, "name": "Troll", "email": "troll@example.com"}))).await;
    assert_eq!(stranger["status"], json!("Pending"));
    assert_eq!(t.get_pub("/items/blue-mug").await["reviews"], json!([]), "pending reviews are hidden");
    let r1 = t.find_one("ItemReview", json!({"reviewer_email": GUEST})).await;
    assert_eq!(r1["verified_purchase"], json!(true), "Asha bought a mug");
    assert_eq!(t.find_one("ItemReview", json!({"reviewer_email": "troll@example.com"})).await["verified_purchase"], json!(false));
    // a_product_page_has_a_place_for_a_review: with no review yet, and with one approved.
    let (_, _, none_yet) = page_in(&t, "/p/logo-tee", &[], None).await;
    assert!(none_yet.contains(r#"<section class="reviews" data-review="logo-tee"><h2>Reviews</h2></section>"#), "{none_yet}");
    t.k.update(&t.ctx, "ItemReview", uid(&r1), obj(json!({"status": "Approved"})), None).await.unwrap();
    let (_, _, reviewed) = page_in(&t, "/p/blue-mug", &[], None).await;
    assert!(reviewed.contains(r#"<section class="reviews" data-review="blue-mug"><h2>Reviews</h2>"#) && reviewed.contains("Verified purchase"), "{reviewed}");
    let page = t.get_pub("/items/blue-mug").await;
    assert_eq!(page["reviews"].as_array().unwrap().len(), 1);
    assert_eq!(page["reviews"][0]["verified_purchase"], json!(true));
    assert!(!page.to_string().contains(GUEST), "reviewer emails are never public");
    assert_eq!((page["rating"]["average"].clone(), page["rating"]["count"].clone()), (json!("5"), json!(1)));
    assert_eq!(t.get_pub("/items/blue-mug/reviews").await["reviews"].as_array().unwrap().len(), 1);

    // ───────────── abandoned and expired carts ─────────────
    let (g, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
    t.cart_ok(&g, "PUT", "/cart/details", Some(json!({"email": "idle@example.com"}))).await;
    let (h, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
    let hash = |tok: &str| {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(tok.as_bytes()))
    };
    t.sql(&format!("update e_shopping_cart set last_activity = now() - interval '2 days' where token_hash = '{}'", hash(&g))).await;
    t.sql(&format!("update e_shopping_cart set last_activity = now() - interval '40 days' where token_hash = '{}'", hash(&h))).await;
    ferrum_app_commerce::maintenance(&t.k, t.ctx.tenant).await.expect("upkeep");
    let idle = t.find_one("ShoppingCart", json!({"email": "idle@example.com"})).await;
    assert_eq!(idle["status"], json!("Abandoned"));
    let events: i64 = {
        let mut tx = t.k.db.tenant_tx(tenant).await.unwrap();
        sqlx::query_scalar("select count(*) from outbox where tenant_id = $1 and topic = 'commerce.cart_abandoned'")
            .bind(tenant)
            .fetch_one(&mut *tx)
            .await
            .unwrap()
    };
    assert_eq!(events, 1, "contactable abandoned carts announce themselves");
    let expired = t.cart(&h, "POST", "/cart/items", Some(json!({"item": "blue-mug"}))).await;
    assert!(matches!(expired, Err(Error::Conflict(ref m)) if m.contains("expired")), "{expired:?}");
    assert_eq!(t.cart_ok(&g, "POST", "/cart/items", Some(json!({"item": "blue-mug"}))).await["status"], json!("Open"), "a returning shopper revives the cart");

    // ───────────── guest checkout can be switched off ─────────────
    t.k.update(&t.ctx, "StoreSettings", uid(&settings), obj(json!({"allow_guest_checkout": false})), None).await.unwrap();
    t.cart_ok(&g, "PUT", "/cart/details", Some(details("idle@example.com", "Idle", "IN"))).await;
    assert!(matches!(t.checkout(None, &g, "order-g-0001", cod.clone()).await, Err(Error::Forbidden(_))));

    // Sales users find web orders among the sales orders.
    let q = ListQuery { filters: ferrum_kernel::query::parse_filters(&json!({"commerce_web_order": true})).unwrap(), ..Default::default() };
    assert_eq!(t.k.list(&sales_user, "SalesOrder", &q).await.unwrap().rows.len(), 6, "A, C, Rahul's, the race winner, E (cancelled) and F");

    // ───────────── reports ─────────────
    let today = chrono::Utc::now().date_naive().to_string();
    let p = [("company", cid.to_string()), ("from_date", today.clone()), ("to_date", today.clone())];
    let params: Vec<(&str, &str)> = p.iter().map(|(k, v)| (*k, v.as_str())).collect();
    // With Store Settings the company is theirs even when the workspace has several and the caller names none.
    t.insert("Company", json!({"company_name": "Another Co", "abbr": "AC", "default_currency": inr["id"]})).await;
    let no_company: Vec<(&str, &str)> = params.iter().copied().filter(|(k, _)| *k != "company").collect();
    let own = t.report("web_sales", &no_company).await;
    assert_eq!(own["meta"]["company"], json!("Web Shop Pvt Ltd"), "the store's company, not a company id asked of the person: {own}");
    let by_day = t.report("web_sales", &params).await;
    let web_orders = by_day["totals"]["orders"].as_i64().unwrap();
    assert_eq!(web_orders, 5, "A, C, Rahul's, the race winner and F (E was cancelled): {by_day}");
    let mut by_item = params.clone();
    by_item.push(("group_by", "Item"));
    let items_report = t.report("web_sales", &by_item).await;
    assert!(items_report["rows"].as_array().unwrap().iter().all(|r| r["name"] != json!("Shipping")), "no shipping line among items");
    let mut by_cat = params.clone();
    by_cat.push(("group_by", "Category"));
    assert!(t.report("web_sales", &by_cat).await["rows"].as_array().unwrap().iter().any(|r| r["name"] == json!("Mugs")));
    let top = t.report("top_products", &params).await;
    assert_eq!((top["rows"][0]["item_code"].clone(), dec(&top["rows"][0]["revenue"])), (json!("TEE"), n("1498.5")), "3 tees at 499.5: {top}");
    assert_eq!((top["rows"][1]["item_code"].clone(), dec(&top["rows"][1]["units"])), (json!("MUG"), n("4")), "2 on A, 1 on C, 1 on F (E was cancelled)");
    let since = (chrono::Utc::now().date_naive() - chrono::Duration::days(60)).to_string();
    let abandoned = t.report("abandoned_carts", &[("company", cid.to_string().as_str()), ("from_date", since.as_str()), ("to_date", today.as_str())]).await;
    assert_eq!(abandoned["totals"]["carts"], json!(1), "cart H, idle for 40 days; G came back: {abandoned}");
    assert_eq!((abandoned["rows"][0]["status"].clone(), abandoned["rows"][0]["contactable"].clone()), (json!("Expired"), json!(false)));
    assert_eq!(dec(&abandoned["rows"][0]["value"]), n("295"), "a mug with VAT (no address, so no shipping yet)");
    let funnel = t.report("conversion_funnel", &params).await;
    assert_eq!(funnel["rows"][2]["carts"], json!(6), "checked out: A, C, Rahul, race winner, E, F");
    assert_eq!(funnel["rows"][3]["carts"], json!(2), "paid: A and F");
    let coupons = t.report("coupon_usage", &params).await;
    let mug10_row = coupons["rows"].as_array().unwrap().iter().find(|r| r["code"] == json!("MUG10")).unwrap().clone();
    assert_eq!((mug10_row["orders"].clone(), mug10_row["used_count"].clone()), (json!(1), json!(1)));
    assert_eq!(dec(&mug10_row["discount"]), n("50"));

    // ───────────── with CRM installed: contacts and addresses; portal links through contacts ─────────────
    // (The CRM package is optional for commerce; this part runs when the tree ships it.)
    if t.k.registry.catalog().package("crm").is_none() {
        return;
    }
    t.k.install_packages(tenant, &["crm".to_string()]).await.expect("install crm");
    t.k.update(&t.ctx, "StoreSettings", uid(&settings), obj(json!({"allow_guest_checkout": true})), None).await.unwrap();
    let (z, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
    let mut d = details("meera@example.com", "Meera Iyer", "IN");
    d["billing_address"] = json!({"line1": "1 Office Park", "city": "Chennai", "country": "IN"});
    t.cart_ok(&z, "PUT", "/cart/details", Some(d)).await;
    let placed_z = t.checkout(None, &z, "order-z-0001", cod.clone()).await.expect("checkout with crm");
    let so_z = t.find_one("SalesOrder", json!({"number": placed_z["order"]["number"]})).await;
    let customer_z = so_z["customer"].as_str().unwrap().to_string();
    let ctx2 = t.k.load_ctx(tenant, session.user, None, "it-crm".into()).await.unwrap();
    let crm = T { k: t.k.clone(), ctx: ctx2, site: t.site.clone() };
    let contact = crm.find_one("Contact", json!({"customer": customer_z})).await;
    assert_eq!((contact["first_name"].clone(), contact["last_name"].clone()), (json!("Meera"), json!("Iyer")));
    assert_eq!(crm.count("Address", json!({"customer": customer_z})).await, 2, "a shipping and a billing address");
    assert_eq!(crm.find_one("Address", json!({"customer": customer_z, "address_type": "Billing"})).await["city"], json!("Chennai"));
    // A contact of Priya's account with another email gives that person her orders in the portal.
    crm.insert("Contact", json!({"first_name": "Buyer", "customer": sid(&priya), "emails": [{"email": "buyer@corp.example", "is_primary": true}]})).await;
    let buyer = portal_user("buyer@corp.example").await;
    let theirs = t.ok(Some(&buyer), "GET", "/orders", &[], None).await;
    assert_eq!(theirs["orders"][0]["number"], staff_so["number"]);
    // The guest customer's contact links nobody: guests are never portal accounts.
    let meera = portal_user("meera@example.com").await;
    assert_eq!(t.ok(Some(&meera), "GET", "/orders", &[], None).await["orders"], json!([]));
}

// ───────────────────────────── shipping, tracking, returns and refunds ─────────────────────────────

#[test]
fn returns_and_refunds_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(refunds()).await.unwrap() });
}

/// What a customer's account owes, from the open item behind a document.
async fn outstanding(t: &T, item: Uuid) -> Decimal {
    let mut tx = t.k.db.tenant_tx(t.ctx.tenant).await.unwrap();
    let v: Option<Decimal> = sqlx::query_scalar("select outstanding from open_item where tenant_id = $1 and id = $2")
        .bind(t.ctx.tenant)
        .bind(item)
        .fetch_optional(&mut *tx)
        .await
        .unwrap();
    v.expect("an open item")
}

/// The subjects and bodies of the mails queued to one address, oldest first.
async fn mails(t: &T, to: &str) -> Vec<(String, String)> {
    let all = events(t, "ferrum.mail").await;
    all.iter()
        .filter(|m| m["to"] == json!(to))
        .map(|m| (m["subject"].as_str().unwrap_or_default().to_string(), m["html"].as_str().unwrap_or_default().to_string()))
        .collect()
}

/// The events a topic put in the outbox, oldest first.
async fn events(t: &T, topic: &str) -> Vec<Value> {
    let mut tx = t.k.db.tenant_tx(t.ctx.tenant).await.unwrap();
    sqlx::query_scalar("select payload from outbox where tenant_id = $1 and topic = $2 order by id")
        .bind(t.ctx.tenant)
        .bind(topic)
        .fetch_all(&mut *tx)
        .await
        .unwrap()
}

struct Placed {
    so: Uuid,
    number: String,
    token: String,
    request: Option<Uuid>,
    total: Decimal,
}

/// The payer pays payment `intent` (a PaymentIntent): on the stand-in provider for a card account, or recorded as
/// received by a Payments Manager at a screen on the manual account; then Payments' jobs and events run (Commerce's
/// sink follows). `_who` and `_total` are what the old gateway confirmation named.
async fn pay(t: &T, _who: &Ctx, intent: Uuid, _total: Decimal, reference: &str) {
    settle(t).await;
    let pk = kit();
    let pi = t.get("PaymentIntent", intent).await;
    let mgr = payments_manager(t).await;
    if pi["account"] == json!(pk.bank.to_string()) {
        t.k.run_action(&mgr, "PaymentIntent", intent, "mark_received", json!({"amount": pi["amount"], "reference": reference})).await.expect("received");
    } else {
        pk.fake.pay(&chosen(intent, 1));
        t.k.run_action(&mgr, "PaymentIntent", intent, "sync", Value::Null).await.expect("sync");
    }
    settle(t).await;
}

/// A guest's order through the storefront, as a browser would place it.
async fn place(t: &T, items: Value, email: &str, method: &str, key: &str) -> Placed {
    let (cart, _) = t.new_cart(None, items).await;
    t.cart_ok(&cart, "PUT", "/cart/details", Some(details(email, "Asha Rao", "IN"))).await;
    let done = t.checkout(None, &cart, key, json!({"payment_method": method, "accept_terms": true})).await.expect("checkout");
    let number = done["order"]["number"].as_str().unwrap().to_string();
    let so = uid(&t.find_one("SalesOrder", json!({"number": number})).await);
    Placed {
        so,
        number,
        token: done["order_token"].as_str().unwrap().to_string(),
        request: done["payment"]["id"].as_str().map(|r| r.parse().unwrap()),
        total: dec(&done["order"]["totals"]["rounded_total"]),
    }
}

/// A small shop on a fresh database: mugs and tees at 18% VAT, a flat delivery charge of 50, a
/// card gateway ("fakepay") and cash on delivery.
struct Shop {
    t: T,
    tenant: Uuid,
    cid: Uuid,
    stores: Doc,
    products: Doc,
    nos: Doc,
    selling: Doc,
    mug: Uuid,
    tee: Uuid,
}

async fn small_shop(slug: &str) -> Shop {
    shop_with(slug, &["commerce"]).await
}

async fn shop_with(slug: &str, packages: &[&str]) -> Shop {
    shop_in(slug, packages, json!({"fiscal_year_start_month": 4})).await
}

/// A small shop in a workspace with these settings.
async fn shop_in(slug: &str, packages: &[&str], settings: Value) -> Shop {
    shop_on(fresh_kernel().await, slug, packages, settings).await
}

/// A small shop on this kernel.
async fn shop_on(k: Arc<Kernel>, slug: &str, packages: &[&str], settings: Value) -> Shop {
    let tenant = k
        .create_tenant(NewTenant {
            slug: slug.into(),
            name: "Refund Shop".into(),
            admin_email: "admin@shop.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: std::iter::once("payments").chain(packages.iter().copied()).map(str::to_string).collect(),
            settings: Some(settings),
        })
        .await
        .expect("tenant");
    let session = k.login(slug, "admin@shop.test", "Correct-Horse-9").await.expect("login");
    let ctx = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    // The administrator works at a screen (refunds and Payments' accounts are approved there).
    let ctx = screen(&k, &ctx).await;
    let site = k.hooks.site("commerce").cloned().expect("storefront registered");
    let t = T { k: k.clone(), ctx, site };

    let inr = t.find_one("Currency", json!({"code": "INR"})).await;
    let company = t.insert("Company", json!({"company_name": "Refund Shop Pvt Ltd", "abbr": "RS", "default_currency": inr["id"]})).await;
    let cid = uid(&company);
    let stores = t.find_one("Warehouse", json!({"warehouse_name": "Stores", "company": cid.to_string()})).await;
    let output_tax = t.find_one("Account", json!({"account_name": "Output Tax", "company": cid.to_string()})).await;
    let vat = t
        .insert(
            "TaxTemplate",
            json!({"title": "VAT 18%", "company": cid.to_string(), "kind": "Sales", "is_default": true,
                   "rows": [{"charge_type": "On Net Total", "account": output_tax["id"], "description": "VAT", "rate": "18"}]}),
        )
        .await;
    let products = t.find_one("ItemGroup", json!({"group_name": "Products"})).await;
    let services = t.find_one("ItemGroup", json!({"group_name": "Services"})).await;
    let nos = t.find_one("Uom", json!({"uom_name": "Nos"})).await;
    let item = |code: &str, name: &str, extra: Value| {
        let mut v = json!({"item_code": code, "item_name": name, "item_group": products["id"], "stock_uom": nos["id"]});
        v.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap());
        v
    };
    let mug = uid(&t.insert("Item", item("MUG", "Blue Mug", json!({}))).await);
    let tee = uid(&t.insert("Item", item("TEE", "Logo Tee", json!({}))).await);
    let ship = uid(&t.insert("Item", item("SHIP", "Shipping", json!({"is_stock_item": false, "item_group": services["id"]}))).await);
    let selling = t.find_one("PriceList", json!({"price_list_name": "Standard Selling"})).await;
    for (it, rate) in [(mug, "250"), (tee, "400")] {
        t.insert("ItemPrice", json!({"item": it.to_string(), "price_list": selling["id"], "rate": rate})).await;
    }
    let opening = t
        .insert(
            "StockEntry",
            json!({"company": cid.to_string(), "purpose": "Opening Stock", "items": [
                {"item": mug.to_string(), "qty": "10", "basic_rate": "90", "target_warehouse": stores["id"]},
                {"item": tee.to_string(), "qty": "5", "basic_rate": "150", "target_warehouse": stores["id"]}]}),
        )
        .await;
    t.submit("StockEntry", uid(&opening)).await;
    let pk = payments_for(&t, cid, "INR").await;
    t.insert(
        "StoreSettings",
        json!({"store_name": "Refund Shop", "company": cid.to_string(), "currency": inr["id"], "price_list": selling["id"], "tax_template": sid(&vat),
               "warehouses": [{"warehouse": stores["id"]}], "fulfilment_warehouse": stores["id"], "enforce_stock": true, "show_stock_quantity": true,
               "allow_guest_checkout": true, "shipping_item": ship.to_string(), "allowed_countries": [{"country_code": "IN", "country_name": "India"}],
               "payment_methods": [{"gateway": "fakepay", "label": "Card", "expiry_minutes": 30, "pay_account": pk.card},
                                   {"gateway": "Cash on Delivery", "label": "Cash on delivery", "expiry_minutes": 0, "pay_account": pk.bank},
                                   {"gateway": "heldpay", "label": "Card, taken at shipment", "expiry_minutes": 30, "pay_account": pk.held, "capture_on_shipment": true}],
               "store_url": "https://shop.example.com"}),
    )
    .await;
    t.insert("ShippingRule", json!({"label": "Standard", "basis": "Fixed", "amount": "50", "countries": [{"country_code": "IN"}]})).await;
    t.insert("WebsiteItem", json!({"item": mug.to_string(), "published": true})).await;
    t.insert("WebsiteItem", json!({"item": tee.to_string(), "published": true})).await;

    Shop { t, tenant, cid, stores, products, nos, selling, mug, tee }
}

/// A tax rule of the kind country add-ons are: it reads where the goods go from the document's
/// `ship_to` Address (`ferrum_app_erp::localization::ship_to`), as the add-ons for other countries
/// do, and taxes one region at the reduced template. Test-only, and confined to one tenant so the
/// other tests in this binary are not touched.
struct RegionTax(Mutex<Option<Uuid>>, Uuid);

#[async_trait::async_trait]
impl ferrum_app_erp::localization::Localization for RegionTax {
    fn package(&self) -> &'static str {
        "commerce"
    }
    async fn determine(
        &self,
        k: &Kernel,
        ctx: &Ctx,
        tx: &mut ferrum_kernel::Tx,
        _ent: &ferrum_meta::EffEntity,
        doc: &mut Doc,
        _side: ferrum_app_erp::pricing::Side,
    ) -> ferrum_kernel::Result<()> {
        if *self.0.lock().unwrap() != Some(ctx.tenant) {
            return Ok(());
        }
        let place = ferrum_app_erp::localization::ship_to(k, ctx, tx, doc).await?;
        if place.is_some_and(|a| a["state"] == json!("Maharashtra")) {
            doc.insert("tax_template".into(), json!(self.1.to_string()));
        }
        Ok(())
    }
}

#[test]
fn delivery_region_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(delivery_region()).await.unwrap() });
}

/// Tax rules read where the goods go from the order's `ship_to` Address: each order carries the
/// shopper's own, one place is one Address however often it is used, and the cart is priced for
/// the same region as its order (checkout refuses when their totals differ, so a cart that did not
/// see the region would fail every checkout for a region taxed differently).
async fn delivery_region() {
    let Shop { t, tenant, cid, .. } = shop_with("delivery-region", &["commerce", "crm"]).await;
    let output_tax = t.find_one("Account", json!({"account_name": "Output Tax", "company": cid.to_string()})).await;
    let reduced = t
        .insert(
            "TaxTemplate",
            json!({"title": "VAT 5%", "company": cid.to_string(), "kind": "Sales",
                   "rows": [{"charge_type": "On Net Total", "account": output_tax["id"], "description": "VAT", "rate": "5"}]}),
        )
        .await;
    ferrum_app_erp::localization::add(Arc::new(RegionTax(Mutex::new(Some(tenant)), uid(&reduced))));
    let user = {
        let u = t.k.create_user(&t.ctx, "regular@example.com", "Regular", Some("Correct-Horse-9"), &[], false).await.unwrap();
        t.k.load_ctx(tenant, u, None, "portal".into()).await.unwrap()
    };
    let deliver = |who: Option<&Ctx>, email: &'static str, line1: &'static str, state: &'static str, key: &'static str| {
        let (t, who) = (&t, who.cloned());
        async move {
            let (cart, _) = t.new_cart(who.as_ref(), json!([{"item": "blue-mug", "qty": 1}])).await;
            let mut d = details(email, "Asha Rao", "IN");
            d["shipping_address"]["line1"] = json!(line1);
            d["shipping_address"]["state"] = json!(state);
            let shown = t.cart_ok(&cart, "PUT", "/cart/details", Some(d)).await;
            let done = t.checkout(who.as_ref(), &cart, key, json!({"payment_method": "Cash on Delivery", "accept_terms": true})).await.expect("checkout");
            let so = t.find_one("SalesOrder", json!({"number": done["order"]["number"]})).await;
            assert_eq!(dec(&shown["totals"]["grand_total"]), dec(&so["rounded_total"]), "the total shown as soon as the place was given is the total charged");
            (t.find_one("Address", json!({"id": so["ship_to"]})).await, dec(&so["rounded_total"]), so["customer"].as_str().unwrap().to_string())
        }
    };
    let (home, home_total, _) = deliver(None, "home@example.com", "12 MG Road", "Karnataka", "region-a-0001").await;
    let (away, away_total, _) = deliver(None, "away@example.com", "12 MG Road", "Maharashtra", "region-b-0001").await;
    assert_eq!((home["country_code"].clone(), home["state"].clone()), (json!("IN"), json!("Karnataka")));
    assert_eq!(away["state"], json!("Maharashtra"), "the other order goes elsewhere");
    assert_eq!((home_total, away_total), (n("354"), n("315")), "300 at 18%, and at 5% where the rule says: both checkouts agreed with their carts");

    // One place is one Address of the customer, however many orders go there; a new place adds one.
    let (first, _, customer) = deliver(Some(&user), "regular@example.com", "7 Park Street", "Karnataka", "region-c-0001").await;
    let shipping = || t.count("Address", json!({"customer": customer, "address_type": "Shipping"}));
    assert_eq!(shipping().await, 1);
    let (again, _, same) = deliver(Some(&user), "regular@example.com", " 7  PARK street ", "karnataka", "region-c-0002").await;
    assert_eq!((same, again["id"].clone()), (customer.clone(), first["id"].clone()));
    assert_eq!(shipping().await, 1, "the same place, said a little differently");
    let (other, _, _) = deliver(Some(&user), "regular@example.com", "9 Lake Road", "Maharashtra", "region-c-0003").await;
    assert_ne!(other["id"], first["id"]);
    assert_eq!(shipping().await, 2);
}

#[test]
fn promotions_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(promotions()).await.unwrap() });
}

/// The cart and its order are priced by ERP's promotions, as any sales order is: an automatic amount
/// off the order, free delivery and an amount off one item by codes, several codes at once, a
/// promotion of another channel left out; a promotion that changes between cart and checkout is
/// caught by the total check and the order then agrees with the cart; a code is counted once.
async fn promotions() {
    let Shop { t, cid, .. } = small_shop("promotions").await;
    let ship = t.find_one("Item", json!({"item_code": "SHIP"})).await;
    let ship = t.get("Item", uid(&ship)).await;
    assert_eq!(ship["is_delivery_charge"], json!(true), "the store's shipping item is a delivery charge");
    let tee = t.find_one("Item", json!({"item_code": "TEE"})).await;
    let off = t
        .insert(
            "Promotion",
            json!({"title": "100 off 500", "company": cid.to_string(), "channels": "Web Shop", "gives": "Amount Off the Document", "amount": "100", "min_amount": "500"}),
        )
        .await;
    let free = t.insert("Promotion", json!({"title": "Free delivery", "requires_code": true, "gives": "Free Delivery"})).await;
    t.insert("PromotionCode", json!({"code": "SHIPFREE", "promotion": sid(&free), "max_uses": 1})).await;
    let tee50 = t
        .insert(
            "Promotion",
            json!({"title": "50 off the tee", "requires_code": true, "priority": 5, "gives": "Amount Off Qualifying Lines", "amount": "50",
                   "qualifying_items": [{"item": sid(&tee)}]}),
        )
        .await;
    t.insert("PromotionCode", json!({"code": "TEE50", "promotion": sid(&tee50)})).await;
    t.insert("Promotion", json!({"title": "Till only", "channels": "Point of Sale", "gives": "Percent Off the Document", "percent": "50"})).await;

    let (cart, view) = t.new_cart(None, json!([{"item": "logo-tee", "qty": 1}])).await;
    assert_eq!(dec(&view["totals"]["discount"]), n("0"), "400 is under the minimum spend");
    t.cart_ok(&cart, "POST", "/cart/items", Some(json!({"item": "blue-mug", "qty": 1}))).await;
    let view = t.cart_ok(&cart, "PUT", "/cart/details", Some(details(GUEST, "Asha Rao", "IN"))).await;
    let totals = &view["totals"];
    assert_eq!(
        (dec(&totals["discount"]), dec(&totals["shipping"]), dec(&totals["grand_total"])),
        (n("100"), n("50"), n("708")),
        "(650 - 100 + 50) at 18%: {view}"
    );
    assert_eq!(view["promotions"], json!([{"title": "100 off 500", "amount": "100"}]));

    let view = t.cart_ok(&cart, "PUT", "/cart/coupon", Some(json!({"code": "shipfree"}))).await;
    assert_eq!((dec(&view["totals"]["shipping"]), dec(&view["totals"]["grand_total"])), (n("0"), n("649")), "delivery is free, the rest as it was");
    let view = t.cart_ok(&cart, "PUT", "/cart/coupon", Some(json!({"code": "TEE50"}))).await;
    assert_eq!(dec(&view["totals"]["grand_total"]), n("590"), "two codes at once: (650 - 50 - 100) at 18%");
    assert_eq!(view["codes"], json!([{"code": "SHIPFREE", "applied": true}, {"code": "TEE50", "applied": true}]));
    let bad = t.cart(&cart, "PUT", "/cart/coupon", Some(json!({"code": "NOPE-NOPE"}))).await;
    assert_eq!(field_error(&bad, "coupon_code"), "this coupon code is not valid");

    // The automatic promotion grows after the shopper saw 590: checkout says so, then agrees.
    t.k.update(&t.ctx, "Promotion", uid(&off), obj(json!({"amount": "150"})), None).await.unwrap();
    let stale = t.checkout(None, &cart, "promo-order-01", json!({"payment_method": "Cash on Delivery", "accept_terms": true, "expected_total": "590"})).await;
    assert!(matches!(stale, Err(Error::Conflict(ref m)) if m.contains("531")), "{stale:?}");
    let done = t
        .checkout(None, &cart, "promo-order-02", json!({"payment_method": "Cash on Delivery", "accept_terms": true, "expected_total": "531"}))
        .await
        .expect("checkout");
    let so = t.find_one("SalesOrder", json!({"number": done["order"]["number"]})).await;
    let so = t.get("SalesOrder", uid(&so)).await;
    assert_eq!((dec(&so["rounded_total"]), so["channel"].clone()), (n("531"), json!("Web Shop")), "the order is priced as its cart");
    let given: Decimal = so["applied_promotions"].as_array().unwrap().iter().map(|a| dec(&a["amount"])).sum();
    assert_eq!(given, n("250"), "150 off the order, 50 off the tee, 50 of delivery");
    let code = t.find_one("PromotionCode", json!({"code": "SHIPFREE"})).await;
    assert_eq!(code["used_count"], json!(1), "counted once, when the order was submitted");

    // Its one use is gone: another cart cannot take it.
    let (other, _) = t.new_cart(None, json!([{"item": "logo-tee", "qty": 1}])).await;
    let used = t.cart(&other, "PUT", "/cart/coupon", Some(json!({"code": "SHIPFREE"}))).await;
    assert_eq!(field_error(&used, "coupon_code"), "this coupon code is not valid", "used up and unknown sound the same");
    let view = t.cart_ok(&other, "PUT", "/cart/coupon", Some(json!({"code": "TEE50"}))).await;
    let view2 = t.cart_ok(&other, "DELETE", "/cart/codes/tee50", None).await;
    assert!(dec(&view["totals"]["grand_total"]) < dec(&view2["totals"]["grand_total"]) && view2["codes"] == json!([]), "a code comes off again");
}

#[test]
fn gift_cards_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(gift_cards()).await.unwrap() });
}

/// A gift card is sold (its code reaches the buyer once, in a message, and is kept nowhere in the
/// clear), pays most of another order with the rest by card, and a return of that order goes back
/// onto it. A wrong code leaves nothing behind.
async fn gift_cards() {
    let Shop { t, cid, products, nos, selling, .. } = small_shop("gift-cards").await;
    let c = cid.to_string();
    let current = t.find_one("Account", json!({"account_name": "Current Liabilities", "company": c})).await;
    let liability = t.insert("Account", json!({"account_name": "Gift Cards", "company": c, "parent_account": current["id"], "root_type": "Liability"})).await;
    let goodwill = t.find_one("Account", json!({"account_name": "Administrative Expenses", "company": c})).await;
    let kind = t
        .insert("StoredValueKind", json!({"kind_name": "Gift Card", "company": c, "liability_account": liability["id"], "adjustment_account": goodwill["id"]}))
        .await;
    let settings = t.find_one("StoreSettings", json!({})).await;
    t.k.update(&t.ctx, "StoreSettings", uid(&settings), obj(json!({"gift_card_kind": sid(&kind)})), None).await.unwrap();
    let card_item = t
        .insert(
            "Item",
            json!({"item_code": "GIFT500", "item_name": "Gift Card 500", "item_group": products["id"], "stock_uom": nos["id"], "is_stock_item": false,
                   "stored_value_kind": sid(&kind)}),
        )
        .await;
    t.insert("ItemPrice", json!({"item": sid(&card_item), "price_list": selling["id"], "rate": "500"})).await;
    t.insert("WebsiteItem", json!({"item": sid(&card_item), "published": true})).await;

    // ───────────── bought: the code goes to the buyer once ─────────────
    let bought = place(&t, json!([{"item": "gift-card-500", "qty": 1}]), "giver@example.com", "fakepay", "gift-buy-0001").await;
    assert_eq!(bought.total, n("649"), "(500 + 50 of delivery) at 18%: taxed when sold");
    pay(&t, &t.ctx, bought.request.unwrap(), bought.total, "fp_gift_1").await;
    pay(&t, &t.ctx, bought.request.unwrap(), bought.total, "fp_gift_1").await;
    let sent: Vec<_> = opened_mails(&t, "giver@example.com").await.into_iter().filter(|(s, _)| s.contains("gift card")).collect();
    assert_eq!(sent.len(), 1, "told once, a repeated payment notice changes nothing: {sent:?}");
    let body = &sent[0].1;
    let code = body.split("<strong>").nth(1).and_then(|r| r.split("</strong>").next()).unwrap().to_string();
    assert!(code.len() >= 8 && body.contains("500"), "{body}");
    // The outbox holds only a placeholder where the code goes: the code was sealed while it waited, and the mailer opened it.
    let waiting = mails(&t, "giver@example.com").await.into_iter().filter(|(s, _)| s.contains("gift card")).collect::<Vec<_>>();
    assert!(waiting.len() == 1 && !waiting[0].1.contains(&code) && waiting[0].1.contains("••••••"), "the code is not in the clear in the outbox: {waiting:?}");
    let account = t.find_one("StoredValueAccount", json!({"kind": sid(&kind)})).await;
    assert_eq!(dec(&account["balance"]), n("500"));
    assert_ne!(account["code_hash"], json!(code), "kept as a hash");
    let so = t.get("SalesOrder", bought.so).await;
    assert!(!so.values().any(|v| v.to_string().contains(&code)) && so["commerce_cards_sent"] == json!(true), "the order keeps that it went, not the code");

    // ───────────── a wrong code: nothing is made ─────────────
    let orders_before = t.count("SalesOrder", json!({})).await;
    let (cart, _) = t.new_cart(None, json!([{"item": "logo-tee", "qty": 1}])).await;
    t.cart_ok(&cart, "PUT", "/cart/details", Some(details("taker@example.com", "Ravi Rao", "IN"))).await;
    let wrong =
        t.checkout(None, &cart, "gift-use-0001", json!({"payment_method": "fakepay", "accept_terms": true, "gift_card": {"code": "NOT-A-CARD-0000"}})).await;
    assert!(field_error(&wrong, "gift_card").contains("no stored value account"), "{wrong:?}");
    assert_eq!(t.count("SalesOrder", json!({})).await, orders_before, "the order went with the refusal");

    // ───────────── used: 500 from the card, the rest by card ─────────────
    let done = t
        .checkout(None, &cart, "gift-use-0002", json!({"payment_method": "fakepay", "accept_terms": true, "gift_card": {"code": code.to_lowercase()}}))
        .await
        .expect("checkout");
    let total = dec(&done["order"]["totals"]["rounded_total"]);
    assert_eq!(total, n("531"), "(400 + 50) at 18%");
    assert_eq!((dec(&done["payment"]["amount"]), done["order"]["payment_status"].clone()), (n("31"), json!("Pending")), "the card took 500");
    // Held for the order, not taken: nothing is invoiced before the rest is paid.
    let held = t.get("StoredValueAccount", uid(&account)).await;
    assert_eq!((dec(&held["balance"]), dec(&held["held"])), (n("500"), n("500")), "the card's value is set aside for the order");
    let so_id = uid(&t.find_one("SalesOrder", json!({"number": done["order"]["number"]})).await);
    assert_eq!(t.count("SalesInvoice", json!({"items.sales_order": so_id.to_string()})).await, 0, "no invoice before it is fully paid");
    let so = t.get("SalesOrder", so_id).await;
    assert_eq!((dec(&so["commerce_card_held"]), dec(&so["commerce_paid_by_card"])), (n("500"), n("0")));
    let rest_request: Uuid = done["payment"]["id"].as_str().unwrap().parse().unwrap();
    assert!(t.get("PaymentIntent", rest_request).await["expires_at"].is_string(), "the rest is asked for within the hold");
    pay(&t, &t.ctx, rest_request, n("31"), "fp_rest_1").await;
    let account_now = t.get("StoredValueAccount", uid(&account)).await;
    assert_eq!((dec(&account_now["balance"]), dec(&account_now["held"])), (n("0"), n("0")), "paid: the invoice took the card's value");
    let so = t.get("SalesOrder", so_id).await;
    assert_eq!((so["commerce_payment_status"].clone(), dec(&so["commerce_paid_by_card"])), (json!("Paid"), n("500")));
    let invoice = t.find_one("SalesInvoice", json!({"items.sales_order": so_id.to_string(), "is_return": false})).await;
    assert_eq!(dec(&invoice["outstanding_amount"]), n("0"), "the card and the card payment settle the invoice made at checkout");

    // ───────────── shipped, then the tee comes back: onto the card ─────────────
    t.k.run_action(&t.ctx, "SalesOrder", so_id, "web_ship", json!({"notify": "No"})).await.expect("shipped, with nothing left to invoice");
    let so = t.get("SalesOrder", so_id).await;
    let tee_line = so["items"].as_array().unwrap().iter().find(|l| l["item_name"] == json!("Logo Tee")).unwrap()["id"].as_str().unwrap().to_string();
    let reason = t.find_one("ReturnReason", json!({"reason": "Changed their mind"})).await;
    let refund = t
        .insert(
            "OrderRefund",
            json!({"sales_order": so_id.to_string(), "kind": "Return", "reason": reason["id"], "lines": [{"sales_order_line": tee_line, "qty": "1"}]}),
        )
        .await;
    assert_eq!((refund["gateway"].clone(), dec(&refund["amount"])), (json!("Gift Card"), n("472")), "the card is paid back first: 400 at 18%");
    t.k.run_action(&t.ctx, "OrderRefund", uid(&refund), "approve_refund", json!({})).await.expect("approved");
    let refund = t.get("OrderRefund", uid(&refund)).await;
    assert_eq!((refund["status"].clone(), refund["booked"].clone()), (json!("Refunded"), json!(true)), "{refund:?}");
    assert_eq!(dec(&t.get("StoredValueAccount", uid(&account)).await["balance"]), n("472"), "back onto the card that paid");

    let fakepay = gateway(&t, "fakepay").await;
    let with_card = |item: &'static str, email: &'static str, key: &'static str, method: Option<&'static str>| {
        let (t, code) = (&t, code.clone());
        async move {
            let (cart, _) = t.new_cart(None, json!([{"item": item, "qty": 1}])).await;
            t.cart_ok(&cart, "PUT", "/cart/details", Some(details(email, "Card Holder", "IN"))).await;
            let mut body = json!({"accept_terms": true, "gift_card": {"code": code}});
            if let Some(m) = method {
                body["payment_method"] = json!(m);
            }
            let done = t.checkout(None, &cart, key, body).await.expect("checkout");
            let so = uid(&t.find_one("SalesOrder", json!({"number": done["order"]["number"]})).await);
            (so, done["payment"]["id"].as_str().and_then(|r| r.parse::<Uuid>().ok()))
        }
    };
    let card = || async { t.get("StoredValueAccount", uid(&account)).await };

    // ───────────── part held, the rest never paid: the card is let go, the order cancels ─────────────
    let (late, request) = with_card("logo-tee", "late@example.com", "gift-late-0001", Some("fakepay")).await;
    assert_eq!((dec(&card().await["held"]), dec(&card().await["balance"])), (n("472"), n("472")));
    expire_payment(&t, request.unwrap()).await;
    ferrum_app_commerce::maintenance(&t.k, t.ctx.tenant).await.expect("upkeep");
    assert_eq!(t.get("PaymentIntent", request.unwrap()).await["status"], json!("Expired"));
    assert_eq!(t.get("SalesOrder", late).await["docstatus"], json!(2), "cancelled by the upkeep: nothing was invoiced, so nothing stops it");
    assert_eq!((dec(&card().await["held"]), dec(&card().await["balance"])), (n("0"), n("472")), "the card's value is free again");
    assert_eq!(dec(&t.get("SalesOrder", late).await["commerce_card_held"]), n("0"));

    // ───────────── paid two ways, then cancelled: the card gets its value back, the gateway's part goes through it ─────────────
    let (two, request) = with_card("logo-tee", "two@example.com", "gift-two-0001", Some("fakepay")).await;
    pay(&t, &t.ctx, request.unwrap(), n("59"), "fp_two_1").await;
    assert_eq!(dec(&card().await["balance"]), n("0"));
    let cancelled = t.k.run_action(&t.ctx, "SalesOrder", two, "web_cancel", json!({})).await.expect("cancelled");
    assert_eq!(cancelled["refunds"].as_array().unwrap().len(), 2, "a refund for each payment: {cancelled}");
    assert_eq!(cancelled["cancelled"], json!(false), "the gateway's part is still on its way");
    assert_eq!(dec(&card().await["balance"]), n("0"), "the card waits for the part that goes through a provider, which can fail");
    let theirs = t.find_one("OrderRefund", json!({"sales_order": two.to_string(), "gateway": "fakepay"})).await;
    assert_eq!((theirs["status"].clone(), dec(&theirs["amount"])), (json!("Approved"), n("59")));
    t.k.run_action(&fakepay, "OrderRefund", uid(&theirs), "refund_failed", json!({"error": "the bank said later"})).await.expect("failed");
    assert_eq!(t.get("OrderRefund", uid(&theirs)).await["status"], json!("Refund Failed"), "recorded, and a person can try again");
    assert_eq!(t.get("SalesOrder", two).await["docstatus"], json!(1), "the order stands until both have gone back");
    t.k.run_action(&t.ctx, "OrderRefund", uid(&theirs), "approve_refund", json!({})).await.expect("again");
    t.k.run_action(&fakepay, "OrderRefund", uid(&theirs), "refund_done", json!({"refund_reference": "re_two"})).await.expect("done");
    let mine = t.find_one("OrderRefund", json!({"sales_order": two.to_string(), "gateway": "Gift Card"})).await;
    assert_eq!((mine["status"].clone(), mine["booked"].clone(), dec(&mine["amount"])), (json!("Refunded"), json!(true), n("472")), "{mine:?}");
    assert_eq!(dec(&card().await["balance"]), n("472"), "the card has its value back");
    let so = t.get("SalesOrder", two).await;
    assert_eq!((so["docstatus"].clone(), so["commerce_payment_status"].clone()), (json!(2), json!("Refunded")));
    assert_eq!(t.count("SalesInvoice", json!({"items.sales_order": two.to_string(), "docstatus": 1})).await, 0, "its invoice went with it");

    // ───────────── a card alone paid it: cancelled and given back in one go ─────────────
    let (alone, none) = with_card("blue-mug", "alone@example.com", "gift-alone-0001", None).await;
    let _ = none;
    assert_eq!(dec(&card().await["balance"]), n("118"), "354 of 472 taken");
    let cancelled = t.k.run_action(&t.ctx, "SalesOrder", alone, "web_cancel", json!({})).await.expect("cancelled");
    assert_eq!(cancelled["cancelled"], json!(true), "{cancelled}");
    assert_eq!(dec(&card().await["balance"]), n("472"));
    // Cancelled with nothing paid: held value goes with the order.
    let (unpaid, _) = with_card("logo-tee", "unpaid@example.com", "gift-unpaid-0001", Some("fakepay")).await;
    assert_eq!(dec(&card().await["held"]), n("472"));
    let cancelled = t.k.run_action(&t.ctx, "SalesOrder", unpaid, "web_cancel", json!({})).await.expect("cancelled");
    assert_eq!(cancelled["cancelled"], json!(true));
    assert_eq!((dec(&card().await["held"]), dec(&t.get("SalesOrder", unpaid).await["commerce_card_held"])), (n("0"), n("0")));
}

#[test]
fn fulfilment_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(fulfilment()).await.unwrap() });
}

/// An order ships in parts and from two warehouses: each line is reserved where its stock is (so
/// what the shop showed as available is what ships), the desk ships part of a line now from another
/// warehouse and the rest later, each shipment its own note with its own tracking and message, and
/// the order's fulfilment follows; the shipment that completes it invoices it.
async fn fulfilment() {
    let Shop { t, cid, stores, products, nos, selling, mug, .. } = small_shop("fulfilment").await;
    let c = cid.to_string();
    let annex = t.insert("Warehouse", json!({"warehouse_name": "Annex", "company": c})).await;
    let cap = uid(&t.insert("Item", json!({"item_code": "CAP", "item_name": "Cap", "item_group": products["id"], "stock_uom": nos["id"]})).await);
    t.insert("ItemPrice", json!({"item": cap.to_string(), "price_list": selling["id"], "rate": "150"})).await;
    t.insert("WebsiteItem", json!({"item": cap.to_string(), "published": true})).await;
    let opening = t
        .insert(
            "StockEntry",
            json!({"company": c, "purpose": "Opening Stock", "items": [
                {"item": cap.to_string(), "qty": "4", "basic_rate": "60", "target_warehouse": annex["id"]},
                {"item": mug.to_string(), "qty": "5", "basic_rate": "90", "target_warehouse": annex["id"]}]}),
        )
        .await;
    t.submit("StockEntry", uid(&opening)).await;
    let settings = t.find_one("StoreSettings", json!({})).await;
    t.k.update(&t.ctx, "StoreSettings", uid(&settings), obj(json!({"warehouses": [{"warehouse": stores["id"]}, {"warehouse": annex["id"]}]})), None)
        .await
        .unwrap();
    assert_eq!(t.available("cap").await, n("4"), "the cap is only in the annex, and the shop counts the annex");

    let placed = place(&t, json!([{"item": "blue-mug", "qty": 3}, {"item": "cap", "qty": 2}]), GUEST, "Cash on Delivery", "ship-parts-01").await;
    let so = t.get("SalesOrder", placed.so).await;
    let line = |item: Uuid| so["items"].as_array().unwrap().iter().find(|l| l["item"] == json!(item.to_string())).unwrap().clone();
    let (mug_line, cap_line) = (line(mug), line(cap));
    assert_eq!((mug_line["warehouse"].clone(), cap_line["warehouse"].clone()), (stores["id"].clone(), annex["id"].clone()), "each line where its stock is");
    assert_eq!(so["commerce_fulfilment_status"], json!("Unfulfilled"));

    // Part of the mugs now, from the annex (the desk's choice), with their own tracking.
    let bad = t.k.run_action(&t.ctx, "SalesOrder", placed.so, "web_ship", json!({"lines": [{"line": mug_line["id"], "qty": "9"}]})).await;
    assert!(matches!(&bad, Err(Error::Validation(f)) if f[0].message.contains("at most 3")), "{bad:?}");
    let first =
        t.k.run_action(
            &t.ctx,
            "SalesOrder",
            placed.so,
            "web_ship",
            json!({"lines": [{"line": mug_line["id"], "qty": "1", "warehouse": annex["id"]}], "carrier": "BlueDart", "tracking_number": "BD1"}),
        )
        .await
        .expect("first shipment");
    assert_eq!((first["fulfilment"].clone(), first["sales_invoice"].clone()), (json!("Partly Fulfilled"), Value::Null), "not invoiced until it is all out");
    let note = t.get("DeliveryNote", first["delivery_note"]["id"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!(note["items"].as_array().unwrap().len(), 1);
    assert_eq!((note["items"][0]["warehouse"].clone(), dec(&note["items"][0]["qty"])), (annex["id"].clone(), n("1")));
    assert_eq!(t.get("SalesOrder", placed.so).await["commerce_fulfilment_status"], json!("Partly Fulfilled"));

    // The rest, each line from where the order reserved it.
    let second = t.k.run_action(&t.ctx, "SalesOrder", placed.so, "web_ship", json!({"tracking_number": "BD2"})).await.expect("second shipment");
    assert_eq!(second["fulfilment"], json!("Fulfilled"));
    assert!(second["sales_invoice"]["id"].is_string(), "the shipment that completes the order invoices it");
    let note = t.get("DeliveryNote", second["delivery_note"]["id"].as_str().unwrap().parse().unwrap()).await;
    let from: Vec<(Value, Decimal)> = note["items"].as_array().unwrap().iter().map(|l| (l["warehouse"].clone(), dec(&l["qty"]))).collect();
    assert!(from.contains(&(stores["id"].clone(), n("2"))) && from.contains(&(annex["id"].clone(), n("2"))), "{from:?}");
    let so = t.get("SalesOrder", placed.so).await;
    assert_eq!(so["commerce_fulfilment_status"], json!("Fulfilled"));

    let shipped: Vec<_> = mails(&t, GUEST).await.into_iter().filter(|(s, _)| s.contains("has shipped")).collect();
    assert_eq!(shipped.len(), 2, "told of each shipment");
    assert!(shipped[0].1.contains("1 × Blue Mug") && shipped[0].1.contains("parcel BD1"), "{shipped:?}");
    assert!(shipped[1].1.contains("Its parcel is BD2") && shipped[1].1.contains("Cap"), "{shipped:?}");
    let order = t.ok(None, "POST", "/orders/lookup", &[], Some(json!({"number": placed.number, "email": GUEST, "token": placed.token}))).await["order"].clone();
    assert_eq!((order["fulfilment"].clone(), order["shipments"].as_array().map(Vec::len)), (json!("Fulfilled"), Some(2)), "{order}");
}

async fn refunds() {
    let Shop { t, tenant, mug, tee, .. } = small_shop("refunds").await;
    // ───────────── who is who ─────────────
    let person = |email: &'static str, roles: Vec<String>| {
        let (k, admin) = (t.k.clone(), t.ctx.clone());
        async move {
            let u = k.create_user(&admin, email, "Someone", Some("Correct-Horse-9"), &roles, false).await.unwrap();
            k.load_ctx(tenant, u, None, "it".into()).await.unwrap()
        }
    };
    let manager = person("manager@shop.test", vec!["Website Manager".into()]).await;
    let clerk = person("clerk@shop.test", vec!["Sales User".into()]).await;
    let stranger = person("stranger@example.com", vec![]).await;
    let gateway_user = |name: &'static str| {
        let (k, admin) = (t.k.clone(), t.ctx.clone());
        async move {
            let role = format!("plugin:{name}");
            for entity in ["OrderRefund"] {
                let p = PermissionDef { entity: entity.into(), read: true, write: true, ..Default::default() };
                k.set_role_permission(&admin, &role, &p).await.unwrap();
            }
            let u = k.create_user(&admin, &format!("{name}@plugins.ferrum.invalid"), &format!("Plugin: {name}"), None, &[role], false).await.unwrap();
            k.load_ctx(tenant, u, None, format!("plugin-{name}")).await.unwrap()
        }
    };
    let fakepay = gateway_user("fakepay").await;
    let otherpay = gateway_user("otherpay").await;

    // ───────────── an order is paid, and the store's manager ships it from the desk ─────────────
    // A first order is abandoned: cash on delivery, cancelled before anything happened.
    let a = place(&t, json!([{"item": "blue-mug", "qty": 1}]), "kiran@example.com", "Cash on Delivery", "refund-a-0001").await;
    t.k.cancel(&t.ctx, "SalesOrder", a.so, None).await.expect("cancelled");
    assert_eq!(t.available("blue-mug").await, n("10"), "its mug is free again");
    let seen_a = t.ok(None, "POST", "/orders/track", &[], Some(json!({"number": a.number, "token": a.token}))).await;
    assert_eq!(seen_a["order"]["status"], json!("Cancelled"), "a cancelled order can still be followed");

    let b = place(&t, json!([{"item": "blue-mug", "qty": 2}, {"item": "logo-tee", "qty": 1}]), GUEST, "fakepay", "refund-b-0001").await;
    assert_eq!(b.total, n("1121"), "950 of goods and delivery, 171 of VAT");
    // As the mailer sends it: the link is sealed while the mail waits.
    let thanked = opened_mails(&t, GUEST).await;
    assert!(
        thanked.iter().any(|(subject, html)| subject.starts_with(&format!("Your order {}", b.number)) && html.contains(&format!("n={}", b.number))),
        "the shopper is told of the order, with its link: {thanked:?}"
    );
    assert_eq!(t.get("SalesOrder", b.so).await["commerce_payment_method"], json!("fakepay"), "the order remembers how it is paid");
    pay(&t, &fakepay, b.request.unwrap(), b.total, "pi_b").await;
    assert_eq!(t.get("SalesOrder", b.so).await["commerce_payment_status"], json!("Paid"));
    let refused = t.k.run_action(&stranger, "SalesOrder", b.so, "web_ship", json!({})).await;
    assert!(matches!(refused, Err(Error::Forbidden(_))), "only the store's people ship: {refused:?}");
    let bad_link = t.k.run_action(&manager, "SalesOrder", b.so, "web_ship", json!({"tracking_url": "http://insecure.example/x"})).await;
    assert!(matches!(bad_link, Err(Error::Validation(_))), "tracking links are https: {bad_link:?}");
    let shipped =
        t.k.run_action(
            &manager,
            "SalesOrder",
            b.so,
            "web_ship",
            json!({"carrier": "BlueDart", "tracking_number": "BD123", "tracking_url": "https://track.example.com/BD123", "notify": "Yes", "invoice": "Yes"}),
        )
        .await
        .expect("a Website Manager ships and invoices without holding the Sales roles");
    let dn = shipped["delivery_note"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let dn_doc = t.get("DeliveryNote", dn).await;
    assert_eq!(
        (dn_doc["docstatus"].clone(), dn_doc["commerce_tracking_number"].clone(), dn_doc["transporter"].clone()),
        (json!(1), json!("BD123"), json!("BlueDart"))
    );
    let invoice = shipped["sales_invoice"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let si = t.get("SalesInvoice", invoice).await;
    assert_eq!((si["docstatus"].clone(), dec(&si["outstanding_amount"])), (json!(1), Decimal::ZERO), "the web payment is applied to the invoice");
    assert_eq!(dec(&t.get("SalesOrder", b.so).await["per_delivered"]), n("100"));
    let again = t.k.run_action(&manager, "SalesOrder", b.so, "web_ship", json!({})).await;
    assert!(again.is_err(), "nothing is left to ship: {again:?}");
    let told = events(&t, "commerce.order_shipped").await;
    let mine = told.iter().find(|e| e["number"] == json!(b.number)).expect("the shipment is announced");
    assert_eq!((mine["tracking_number"].clone(), mine["notify"].clone()), (json!("BD123"), json!(true)));
    assert!(mine.get("order_link").is_none() && !mine.to_string().contains(&b.token), "no event carries the order's token: {mine}");
    let sent = opened_mails(&t, GUEST).await;
    let shipped_mail = sent.iter().find(|(subject, _)| *subject == format!("Your order {} has shipped", b.number)).expect("the shopper is told it has shipped");
    assert!(
        shipped_mail.1.contains("BlueDart has it, parcel BD123") && shipped_mail.1.contains(&format!("t={}", b.token)),
        "the mail has the link: {shipped_mail:?}"
    );

    // ───────────── a shopper follows the order from a link, with no sign-in ─────────────
    let tracked = t.ok(None, "POST", "/orders/track", &[], Some(json!({"number": b.number, "token": b.token}))).await;
    let order = &tracked["order"];
    assert_eq!(order["shipments"][0]["tracking_number"], json!("BD123"));
    assert_eq!(order["shipments"][0]["tracking_url"], json!("https://track.example.com/BD123"));
    assert_eq!(order["steps"].as_array().unwrap().iter().map(|s| s["done"].as_bool().unwrap()).collect::<Vec<_>>(), vec![true, true, true]);
    let raw = tracked.to_string();
    for private in [GUEST, "MG Road", "Flat 4", "Asha Rao"] {
        assert!(!raw.contains(private), "the link holder is not shown {private}: {raw}");
    }
    assert_eq!(order["ship_to"], json!("Bengaluru, Karnataka 560001 · IN"));
    for (number, token) in [(b.number.as_str(), "AAAA"), ("SO-NOPE", b.token.as_str()), (b.number.as_str(), a.token.as_str())] {
        let miss = t.call(None, "POST", "/orders/track", &[], Some(json!({"number": number, "token": token}))).await;
        assert!(matches!(miss, Err(Error::NotFound(_))), "every wrong link looks the same: {miss:?}");
    }
    let link = t.k.run_action(&manager, "SalesOrder", b.so, "web_tracking_link", json!({})).await.unwrap();
    assert_eq!(link["link"], json!(format!("https://shop.example.com/order#n={}&t={}", b.number, b.token)), "the desk can copy it too");

    // ───────────── a return: one mug and the delivery charge ─────────────
    let so_b = t.get("SalesOrder", b.so).await;
    let line =
        |item: Uuid| so_b["items"].as_array().unwrap().iter().find(|l| l["item"] == json!(item.to_string())).unwrap()["id"].as_str().unwrap().to_string();
    let (mug_line, tee_line) = (line(mug), line(tee));
    // The desk asks what may come back before it asks for anything, and nothing is left behind.
    let plan = |body: Value| t.call(Some(&manager), "POST", "/desk/refund-plan", &[], Some(body));
    let plan0 = plan(json!({"sales_order": b.so.to_string()})).await.unwrap();
    assert_eq!(
        (plan0["payable"].clone(), plan0["payment"]["gateway"].clone(), plan0["payment"]["label"].clone()),
        (json!(true), json!("fakepay"), json!("Card"))
    );
    assert_eq!((dec(&plan0["payment"]["paid"]), dec(&plan0["payment"]["refundable"])), (n("1121"), n("1121")));
    assert_eq!(plan0["lines"].as_array().unwrap().len(), 2, "the delivery charge is not a line to send back");
    assert!(plan0["lines"].as_array().unwrap().iter().all(|l| l["invoiced"] == json!(true)));
    assert_eq!(dec(&plan0["lines"].as_array().unwrap().iter().find(|l| l["id"] == json!(mug_line)).unwrap()["returnable"]), n("2"));
    assert_eq!(
        (plan0["shipping"]["available"].clone(), plan0["cancel"]["allowed"].clone(), plan0["estimate"].clone()),
        (json!(true), json!(false), Value::Null),
        "it has shipped"
    );
    let plan1 = plan(json!({"sales_order": b.so.to_string(), "lines": [{"sales_order_line": mug_line, "qty": "1"}], "include_shipping": true})).await.unwrap();
    assert_eq!((dec(&plan1["estimate"]["amount"]), plan1["estimate"]["errors"].clone()), (n("354"), json!([])));
    let plan2 = plan(json!({"sales_order": b.so.to_string(), "lines": [{"sales_order_line": mug_line, "qty": "3"}]})).await.unwrap();
    assert!(plan2["estimate"]["errors"][0].as_str().unwrap().contains("at most 2 of Blue Mug"), "{plan2}");
    assert_eq!(t.count("SalesInvoice", json!({"is_return": true})).await, 0, "planning leaves no credit note behind");
    let nobody = t.call(Some(&stranger), "POST", "/desk/refund-plan", &[], Some(json!({"sales_order": b.so.to_string()}))).await;
    assert!(matches!(nobody, Err(Error::Forbidden(_))), "only the store's people plan refunds: {nobody:?}");
    assert!(matches!(t.call(None, "POST", "/desk/refund-plan", &[], Some(json!({"sales_order": b.so.to_string()}))).await, Err(Error::Unauthorized(_))));
    let reason = t.find_one("ReturnReason", json!({"reason": "Changed their mind"})).await;
    let ask = |lines: Value, shipping: bool| json!({"sales_order": b.so.to_string(), "kind": "Return", "reason": reason["id"], "lines": lines, "include_shipping": shipping});
    let over = t.k.insert(&manager, "OrderRefund", obj(ask(json!([{"sales_order_line": mug_line, "qty": "3"}]), false))).await;
    assert!(matches!(&over, Err(Error::Validation(f)) if f.iter().any(|x| x.message.contains("at most 2 of Blue Mug"))), "{over:?}");
    let strange = t.k.insert(&manager, "OrderRefund", obj(ask(json!([{"sales_order_line": Uuid::new_v4().to_string(), "qty": "1"}]), false))).await;
    assert!(matches!(&strange, Err(Error::Validation(_))), "a line that is not the order's: {strange:?}");
    let nothing = t.k.insert(&manager, "OrderRefund", obj(ask(json!([]), true))).await;
    assert!(nothing.is_err(), "choose what comes back: {nothing:?}");
    let twice =
        t.k.insert(&manager, "OrderRefund", obj(ask(json!([{"sales_order_line": mug_line, "qty": "1"}, {"sales_order_line": mug_line, "qty": "1"}]), false)))
            .await;
    assert!(matches!(&twice, Err(Error::Validation(_))), "the same line twice: {twice:?}");
    let mut sneaky = ask(json!([{"sales_order_line": mug_line, "qty": "1"}]), false);
    sneaky["amount"] = json!("1");
    match t.k.insert(&manager, "OrderRefund", obj(sneaky)).await {
        Err(Error::Validation(_)) => {}
        Ok(made) => {
            assert_eq!(dec(&made["amount"]), n("295"), "an amount from the caller is not taken");
            t.k.run_action(&manager, "OrderRefund", uid(&made), "decline", json!({})).await.unwrap();
        }
        other => panic!("{other:?}"),
    }
    let r1 = t.k.insert(&manager, "OrderRefund", obj(ask(json!([{"sales_order_line": mug_line, "qty": "1", "restock": true}]), true))).await;
    let r1 = r1.unwrap_or_else(|e| panic!("a return is asked for: {e:?}"));
    let r1id = uid(&r1);
    assert_eq!(dec(&r1["amount"]), n("354"), "(250 + 50 delivery) + 18% VAT, worked out by the server, not taken from the caller");
    assert_eq!(
        (r1["status"].clone(), r1["gateway"].clone(), r1["payment_reference"].clone(), r1["requested_by"].clone()),
        (json!("Requested"), json!("fakepay"), json!("pi_b"), json!("manager@shop.test"))
    );
    assert_eq!(r1["lines"][0]["item_name"], json!("Blue Mug"));
    assert!(r1["number"].as_str().unwrap().starts_with("REFUND-"));
    let more = t.k.insert(&manager, "OrderRefund", obj(ask(json!([{"sales_order_line": mug_line, "qty": "2"}]), false))).await;
    assert!(
        matches!(&more, Err(Error::Validation(f)) if f.iter().any(|x| x.message.contains("at most 1 of Blue Mug"))),
        "the one asked for is spoken for: {more:?}"
    );
    let edit = t.k.update(&manager, "OrderRefund", r1id, obj(json!({"include_shipping": false})), None).await;
    assert!(edit.is_err(), "a refund asked for is not edited: decline it and ask again: {edit:?}");

    // Who decides.
    let clerk_ask = t.k.insert(&clerk, "OrderRefund", obj(ask(json!([{"sales_order_line": tee_line, "qty": "1"}]), false))).await;
    let clerk_ask = clerk_ask.unwrap_or_else(|e| panic!("a Sales User asks: {e:?}"));
    let by_clerk = t.k.run_action(&clerk, "OrderRefund", uid(&clerk_ask), "approve_refund", json!({})).await;
    assert!(matches!(by_clerk, Err(Error::Forbidden(_))), "asking is not approving: {by_clerk:?}");
    t.k.run_action(&manager, "OrderRefund", uid(&clerk_ask), "decline", json!({"note": "Not eligible"})).await.expect("declined");
    assert_eq!(t.get("OrderRefund", uid(&clerk_ask)).await["status"], json!("Declined"));
    let by_gateway = t.k.run_action(&fakepay, "OrderRefund", r1id, "approve_refund", json!({})).await;
    assert!(matches!(by_gateway, Err(Error::Forbidden(_))), "a gateway never approves a refund: {by_gateway:?}");
    let early = t.k.run_action(&fakepay, "OrderRefund", r1id, "refund_done", json!({"refund_reference": "re_1"})).await;
    assert!(matches!(early, Err(Error::Conflict(_))), "nor reports one nobody approved: {early:?}");
    t.k.run_action(&manager, "OrderRefund", r1id, "approve_refund", json!({})).await.expect("a manager approves");
    let approved = t.get("OrderRefund", r1id).await;
    assert_eq!((approved["status"].clone(), approved["approved_by"].clone()), (json!("Approved"), json!("manager@shop.test")));
    let wrong = t.k.run_action(&otherpay, "OrderRefund", r1id, "refund_done", json!({"refund_reference": "re_1"})).await;
    assert!(matches!(wrong, Err(Error::Forbidden(_))), "only the gateway the order was paid with reports it: {wrong:?}");
    assert_eq!(t.available("blue-mug").await, n("8"), "nothing is back on the shelf until the refund is done");

    // The gateway refuses once, then sends it.
    t.k.run_action(&fakepay, "OrderRefund", r1id, "refund_failed", json!({"error": "card closed"})).await.expect("refused at the provider");
    let failed = t.get("OrderRefund", r1id).await;
    assert_eq!((failed["status"].clone(), failed["refund_error"].clone()), (json!("Refund Failed"), json!("card closed")));
    t.k.run_action(&manager, "OrderRefund", r1id, "approve_refund", json!({})).await.expect("approved again");
    let no_reference = t.k.run_action(&fakepay, "OrderRefund", r1id, "refund_done", json!({})).await;
    assert!(matches!(no_reference, Err(Error::Validation(_))), "the gateway says what it sent: {no_reference:?}");
    t.k.run_action(&fakepay, "OrderRefund", r1id, "refund_done", json!({"refund_reference": "re_b1"})).await.expect("refunded");
    t.k.run_action(&fakepay, "OrderRefund", r1id, "refund_done", json!({"refund_reference": "re_b1"})).await.expect("told twice, refunded once");
    let done = t.get("OrderRefund", r1id).await;
    assert_eq!(
        (done["status"].clone(), done["refund_reference"].clone(), done["booked"].clone(), done["booking_error"].clone()),
        (json!("Refunded"), json!("re_b1"), json!(true), Value::Null),
        "{done:?}"
    );
    assert_eq!(
        t.count("JournalEntry", json!({"remark": format!("Refund {} of web order {}", done["number"].as_str().unwrap(), b.number)})).await,
        1,
        "booked once"
    );

    // The books followed: the goods are back, the invoice credited, the money posted out and matched.
    assert_eq!(t.available("blue-mug").await, n("9"), "the returned mug is on the shelf");
    let back = t.get("DeliveryNote", done["delivery_note"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!((back["is_return"].clone(), back["docstatus"].clone(), back["return_against"].clone()), (json!(true), json!(1), json!(dn.to_string())));
    let credit = t.get("SalesInvoice", done["credit_note"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!((credit["is_return"].clone(), credit["docstatus"].clone(), dec(&credit["rounded_total"])), (json!(true), json!(1), n("-354")));
    assert_eq!(credit["items"].as_array().unwrap().len(), 2, "the mug and the delivery charge, not the tee");
    assert_eq!(outstanding(&t, uid(&credit)).await, Decimal::ZERO, "what the credit note owed the shopper has been paid back");
    let entry = t.get("JournalEntry", done["journal_entry"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!((entry["docstatus"].clone(), dec(&entry["total_debit"])), (json!(1), n("354")));
    assert_eq!(dec(&t.get("PaymentIntent", b.request.unwrap()).await["refunded_amount"]), n("354"));
    let so_after = t.get("SalesOrder", b.so).await;
    assert_eq!(
        (so_after["commerce_payment_status"].clone(), so_after["status"].clone()),
        (json!("Partly Refunded"), json!("Closed")),
        "nothing is left to ship, and it must not hold stock"
    );
    let told = events(&t, "commerce.order_refunded").await;
    assert_eq!((told[0]["amount"].clone(), told[0]["email"].clone(), told[0]["notify"].clone()), (json!("354"), json!(GUEST), json!(true)));
    let refund_mails = |all: Vec<(String, String)>| all.into_iter().filter(|(subject, _)| subject.contains("refunded for order")).count();
    assert_eq!(refund_mails(mails(&t, GUEST).await), 1, "the shopper is told the money is on its way back");
    let seen = t.ok(None, "POST", "/orders/track", &[], Some(json!({"number": b.number, "token": b.token}))).await;
    assert_eq!(
        (seen["order"]["refunds"][0]["status"].clone(), dec(&seen["order"]["refunds"][0]["amount"])),
        (json!("Refunded"), n("354")),
        "the shopper sees it"
    );
    let twice = t.k.run_action(&manager, "OrderRefund", r1id, "post_books", json!({})).await;
    assert!(matches!(twice, Err(Error::Invalid(_))), "nothing left to post: {twice:?}");

    // The rest comes back: the second mug and the tee. Together the refunds are the payment, no more.
    let rest =
        t.k.insert(
            &manager,
            "OrderRefund",
            obj(ask(json!([{"sales_order_line": mug_line, "qty": "1"}, {"sales_order_line": tee_line, "qty": "1", "restock": false}]), false)),
        )
        .await;
    let rest = rest.unwrap_or_else(|e| panic!("the rest is asked for: {e:?}"));
    assert_eq!(dec(&rest["amount"]), n("767"), "(250 + 400) + 18% VAT");
    let beyond = t.k.insert(&manager, "OrderRefund", obj(ask(json!([{"sales_order_line": mug_line, "qty": "1"}]), false))).await;
    assert!(matches!(&beyond, Err(Error::Validation(f)) if f.iter().any(|x| x.message.contains("all come back already"))), "{beyond:?}");
    let shipping_again = t.k.insert(&manager, "OrderRefund", obj(ask(json!([{"sales_order_line": tee_line, "qty": "1"}]), true))).await;
    assert!(shipping_again.is_err(), "the delivery charge went back with the first one, and the tee is spoken for: {shipping_again:?}");
    let rid = uid(&rest);
    t.k.run_action(&manager, "OrderRefund", rid, "approve_refund", json!({})).await.unwrap();
    t.k.run_action(&fakepay, "OrderRefund", rid, "refund_done", json!({"refund_reference": "re_b2"})).await.unwrap();
    let rest = t.get("OrderRefund", rid).await;
    assert_eq!((rest["booked"].clone(), rest["booking_error"].clone()), (json!(true), Value::Null), "{rest:?}");
    assert_eq!(t.available("blue-mug").await, n("10"), "both mugs are back; the tee was not restocked");
    assert_eq!(t.available("logo-tee").await, n("4"), "a tee that cannot be sold again stays out of stock");
    let invoice = t.get("SalesInvoice", credit["return_against"].as_str().unwrap().parse().unwrap()).await;
    assert!(
        invoice["items"].as_array().unwrap().iter().all(|l| dec(&l["returned_qty"]) == dec(&l["qty"])),
        "each credit note counted on the invoice line it gave back: {invoice:?}"
    );
    let sent = t.get("DeliveryNote", dn).await;
    let back_on = |item: &str| sent["items"].as_array().unwrap().iter().find(|l| l["item_name"] == json!(item)).map(|l| dec(&l["returned_qty"]));
    assert_eq!((back_on("Blue Mug"), back_on("Logo Tee")), (Some(n("2")), Some(n("0"))), "both mugs came back on the note that sent them, the tee did not");
    let so_end = t.get("SalesOrder", b.so).await;
    assert_eq!(so_end["commerce_payment_status"], json!("Refunded"), "1121 paid, 1121 sent back");
    assert_eq!(dec(&t.get("PaymentIntent", b.request.unwrap()).await["refunded_amount"]), n("1121"));

    // ───────────── an order cancelled before it shipped: the payment goes back whole ─────────────
    let c = place(&t, json!([{"item": "blue-mug", "qty": 1}]), "ravi@example.com", "fakepay", "refund-c-0001").await;
    let before_pay = t.k.insert(&manager, "OrderRefund", obj(json!({"sales_order": c.so.to_string(), "kind": "Cancellation", "reason": reason["id"]}))).await;
    assert!(before_pay.is_err(), "nothing was paid, so nothing goes back: {before_pay:?}");
    pay(&t, &fakepay, c.request.unwrap(), c.total, "pi_c").await;
    assert_eq!(t.available("blue-mug").await, n("9"), "the order holds a mug");
    let cancel =
        t.k.insert(
            &manager,
            "OrderRefund",
            obj(
                json!({"sales_order": c.so.to_string(), "kind": "Cancellation", "reason": reason["id"], "lines": [{"sales_order_line": mug_line, "qty": "1"}]}),
            ),
        )
        .await;
    let cancel = cancel.unwrap_or_else(|e| panic!("a cancellation is asked for: {e:?}"));
    assert_eq!((dec(&cancel["amount"]), cancel["lines"].as_array().unwrap().len()), (n("354"), 0), "the whole payment, whatever lines were sent");
    let cid_ = uid(&cancel);
    let second = t.k.insert(&manager, "OrderRefund", obj(json!({"sales_order": c.so.to_string(), "kind": "Cancellation", "reason": reason["id"]}))).await;
    assert!(second.is_err(), "the payment is spoken for: {second:?}");
    t.k.run_action(&manager, "OrderRefund", cid_, "approve_refund", json!({})).await.unwrap();
    t.k.run_action(&fakepay, "OrderRefund", cid_, "refund_done", json!({"refund_reference": "re_c"})).await.unwrap();
    let cancelled = t.get("OrderRefund", cid_).await;
    assert_eq!(
        (cancelled["status"].clone(), cancelled["booked"].clone(), cancelled["booking_error"].clone()),
        (json!("Refunded"), json!(true), Value::Null),
        "{cancelled:?}"
    );
    let so_c = t.get("SalesOrder", c.so).await;
    assert_eq!((so_c["docstatus"].clone(), so_c["status"].clone(), so_c["commerce_payment_status"].clone()), (json!(2), json!("Cancelled"), json!("Refunded")));
    assert_eq!(
        t.get("PaymentEntry", t.get("PaymentIntent", c.request.unwrap()).await["payment_entry"].as_str().unwrap().parse().unwrap()).await["docstatus"],
        json!(2),
        "the payment was reversed in the books"
    );
    assert_eq!(t.available("blue-mug").await, n("10"), "the cancelled order let its mug go");

    // ───────────── cash on delivery: paid at the door, returned, refunded by hand ─────────────
    let d_ = place(&t, json!([{"item": "logo-tee", "qty": 1}]), "meera@example.com", "Cash on Delivery", "refund-d-0001").await;
    assert_eq!(t.get("SalesOrder", d_.so).await["commerce_payment_method"], json!("Cash on Delivery"));
    t.k.run_action(&manager, "SalesOrder", d_.so, "web_ship", json!({"invoice": "Yes", "notify": "No"})).await.expect("shipped before it is paid");
    let d_line = t.get("SalesOrder", d_.so).await["items"][0]["id"].as_str().unwrap().to_string();
    let none_yet = plan(json!({"sales_order": d_.so.to_string()})).await.unwrap();
    assert_eq!(none_yet["payable"], json!(false), "no money came in: {none_yet}");
    let unpaid =
        t.k.insert(
            &manager,
            "OrderRefund",
            obj(json!({"sales_order": d_.so.to_string(), "kind": "Return", "reason": reason["id"], "lines": [{"sales_order_line": d_line, "qty": "1"}]})),
        )
        .await;
    assert!(unpaid.is_err(), "no money came in, so none goes back: {unpaid:?}");
    // The courier handed the cash over.
    pay(&t, &manager, d_.request.unwrap(), d_.total, "d-1").await;
    assert_eq!(t.get("SalesOrder", d_.so).await["commerce_payment_status"], json!("Paid"));
    let hand = t.k.insert(&manager, "OrderRefund", obj(json!({"sales_order": d_.so.to_string(), "kind": "Return", "reason": reason["id"], "lines": [{"sales_order_line": d_line, "qty": "1"}], "notify_customer": false}))).await;
    let hand = hand.unwrap_or_else(|e| panic!("a return of an order paid in cash: {e:?}"));
    assert_eq!(
        (hand["gateway"].clone(), dec(&hand["amount"])),
        (json!("Cash on Delivery"), d_.total - n("59")),
        "the tee and its VAT, not the delivery charge"
    );
    let hid = uid(&hand);
    let plugin = t.k.run_action(&fakepay, "OrderRefund", hid, "refund_done", json!({"refund_reference": "re_x"})).await;
    assert!(plugin.is_err(), "no plugin refunds cash");
    let no_note = t.k.run_action(&manager, "OrderRefund", hid, "mark_refunded", json!({})).await;
    assert!(matches!(no_note, Err(Error::Validation(_))), "say how it was refunded: {no_note:?}");
    t.k.run_action(&manager, "OrderRefund", hid, "mark_refunded", json!({"note": "Handed back in cash at the shop", "refund_reference": "receipt 17"}))
        .await
        .expect("refunded by hand");
    let hand = t.get("OrderRefund", hid).await;
    assert_eq!(
        (hand["status"].clone(), hand["booked"].clone(), hand["approved_by"].clone(), hand["decision_note"].clone()),
        (json!("Refunded"), json!(true), json!("manager@shop.test"), json!("Handed back in cash at the shop")),
        "{hand:?}"
    );
    assert_eq!(t.available("logo-tee").await, n("4"), "the tee is back (it went out with the order, and came back)");
    assert_eq!(events(&t, "commerce.order_refunded").await.last().unwrap()["notify"], json!(false), "the shopper was not to be told");
    assert_eq!(refund_mails(mails(&t, "meera@example.com").await), 0, "and is not mailed");
}

// ───────────────────────────── variants: sizes and colours ─────────────────────────────

#[test]
fn variants_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(variants()).await.unwrap() });
}

/// A storefront page as the platform hands the request to the package: (status, headers, body).
async fn html(t: &T, path: &str, query: &[(&str, &str)]) -> (u16, Vec<(String, String)>, String) {
    let mut headers = Map::new();
    headers.insert("x-ferrum-site-api".into(), json!("/api/site/variants/commerce"));
    headers.insert("x-ferrum-site-origin".into(), json!("https://shop.example.com"));
    let req = SiteRequest {
        tenant: t.ctx.tenant,
        user: None,
        method: "GET".into(),
        path: format!("/_site{path}"),
        query: query.iter().map(|(k, v)| (k.to_string(), json!(v))).collect(),
        headers,
        body: vec![],
        client_ip: "203.0.113.7".into(),
    };
    let r = t.site.handle(&t.k, req).await.unwrap_or_else(|e| panic!("GET {path}: {e:?}"));
    (r.status, r.headers, String::from_utf8(r.body).unwrap())
}

async fn variants() {
    let Shop { t, tenant: _, cid, stores, products, nos, selling, mug, tee } = small_shop("variants").await;
    // Three variants of the tee, each an item of its own with its own price and stock.
    let make = |code: &'static str, name: &'static str, rate: &'static str| {
        let (t, products, nos, selling) = (&t, &products, &nos, &selling);
        async move {
            let it = uid(&t.insert("Item", json!({"item_code": code, "item_name": name, "item_group": products["id"], "stock_uom": nos["id"]})).await);
            t.insert("ItemPrice", json!({"item": it.to_string(), "price_list": selling["id"], "rate": rate})).await;
            it
        }
    };
    let red_m = make("TEE-RED-M", "Logo Tee Red M", "400").await;
    let red_l = make("TEE-RED-L", "Logo Tee Red L", "420").await;
    let blue_m = make("TEE-BLUE-M", "Logo Tee Blue M", "390").await;
    let spare = make("SPARE", "Spare", "100").await;
    let stock = t
        .insert(
            "StockEntry",
            json!({"company": cid.to_string(), "purpose": "Opening Stock", "items": [
                {"item": red_m.to_string(), "qty": "5", "basic_rate": "150", "target_warehouse": stores["id"]},
                {"item": blue_m.to_string(), "qty": "3", "basic_rate": "150", "target_warehouse": stores["id"]}]}),
        )
        .await;
    t.submit("StockEntry", uid(&stock)).await;
    let parent = uid(&t.find_one("WebsiteItem", json!({"item": tee.to_string()})).await);
    let opts = |pairs: &[(&str, &str)]| Value::Array(pairs.iter().map(|(o, v)| json!({"option": o, "value": v})).collect());
    let variant =
        |item: Uuid, pairs: &[(&str, &str)]| json!({"item": item.to_string(), "published": true, "variant_of": parent.to_string(), "options": opts(pairs)});

    // ───────────── the rules ─────────────
    let first = t.insert("WebsiteItem", variant(red_m, &[("Colour", "Red"), ("Size", "M")])).await;
    assert_eq!((first["title"].clone(), first["slug"].clone()), (json!("Logo Tee — Red / M"), json!("logo-tee-red-m")), "named from the item and its choices");
    t.insert("WebsiteItem", variant(red_l, &[("Colour", "Red"), ("Size", "L")])).await;
    let bad = |label: &'static str, r: ferrum_kernel::Result<Doc>, field: &'static str, says: &'static str| match r {
        Err(Error::Validation(f)) if f.iter().any(|x| x.field == field && x.message.contains(says)) => {}
        other => panic!("{label}: expected {field} to say '{says}', got {other:?}"),
    };
    bad("twin", t.k.insert(&t.ctx, "WebsiteItem", obj(variant(spare, &[("colour", "RED"), ("size", "m")]))).await, "options", "already");
    bad("different options", t.k.insert(&t.ctx, "WebsiteItem", obj(variant(spare, &[("Colour", "Blue")]))).await, "options", "same options");
    bad(
        "no options",
        t.k.insert(&t.ctx, "WebsiteItem", obj(json!({"item": spare.to_string(), "variant_of": parent.to_string()}))).await,
        "options",
        "what makes",
    );
    bad("twice", t.k.insert(&t.ctx, "WebsiteItem", obj(variant(spare, &[("Size", "S"), ("size", "M")]))).await, "options", "twice");
    let of_a_variant = json!({"item": spare.to_string(), "variant_of": sid(&first), "options": [{"option": "Colour", "value": "Red"}]});
    bad("variant of a variant", t.k.insert(&t.ctx, "WebsiteItem", obj(of_a_variant)).await, "variant_of", "one level deep");
    bad("self", t.k.update(&t.ctx, "WebsiteItem", parent, obj(json!({"variant_of": parent.to_string()})), None).await, "variant_of", "own parent");
    let mug_wi = uid(&t.find_one("WebsiteItem", json!({"item": mug.to_string()})).await);
    bad(
        "a group that has variants joins another",
        t.k.update(&t.ctx, "WebsiteItem", parent, obj(json!({"variant_of": mug_wi.to_string(), "options": [{"option": "X", "value": "Y"}]})), None).await,
        "variant_of",
        "variants of its own",
    );
    t.insert("WebsiteItem", variant(blue_m, &[("Colour", "Blue"), ("Size", "M")])).await;

    // ───────────── browsing and search ─────────────
    let cat = t.get_pub("/catalog").await;
    let mut slugs: Vec<&str> = cat["items"].as_array().unwrap().iter().map(|c| c["slug"].as_str().unwrap()).collect();
    slugs.sort();
    assert_eq!(slugs, vec!["blue-mug", "logo-tee"], "a tee once, its variants under it: {cat}");
    let card = cat["items"].as_array().unwrap().iter().find(|c| c["slug"] == json!("logo-tee")).unwrap();
    assert_eq!(
        (card["from"].clone(), dec(&card["price"]["price"]), card["in_stock"].clone()),
        (json!(true), n("390"), json!(true)),
        "from the cheapest variant, its own price ignored"
    );
    assert!(card["available_qty"].is_null(), "no quantity of its own");
    for (query, found) in [
        ("q=red", 1),
        ("q=blue tee", 1),
        ("q=tee blue", 1),
        ("q=TEE-BLUE", 1),
        ("q=zzz", 0),
        ("q=mug", 1),
        ("min_price=380&max_price=395", 1),
        ("in_stock=1", 2),
    ] {
        assert_eq!(t.get_pub(&format!("/catalog?{query}")).await["items"].as_array().unwrap().len(), found, "{query}");
    }
    assert_eq!(t.get_pub("/catalog?sort=price_desc").await["items"][0]["slug"], json!("logo-tee"), "sorted by the group's price");
    assert_eq!(t.get_pub("/catalog?sort=price_asc").await["items"][0]["slug"], json!("blue-mug"));

    // ───────────── the item and its variants ─────────────
    let page = t.get_pub("/items/logo-tee").await;
    assert_eq!((page["variants"].as_array().unwrap().len(), page["purchasable"].clone()), (3, json!(false)), "sold through its variants");
    assert_eq!(page["variants"][0]["slug"], json!("logo-tee-red-m"));
    assert_eq!(page["variants"][0]["options"], json!([{"option": "Colour", "value": "Red"}, {"option": "Size", "value": "M"}]));
    assert_eq!((page["variants"][1]["in_stock"].clone(), page["variants"][2]["in_stock"].clone()), (json!(false), json!(true)), "red L has none");
    let one = t.get_pub("/items/logo-tee-red-m").await;
    assert_eq!((one["variant_of"]["slug"].clone(), one["purchasable"].clone()), (json!("logo-tee"), json!(true)));
    assert_eq!(t.available("logo-tee-red-m").await, n("5"));

    // ───────────── the page, and its choices as plain links ─────────────
    let (status, _, body) = html(&t, "/p/logo-tee", &[]).await;
    assert_eq!(status, 200);
    assert!(body.contains(r#"<legend>Colour: <strong>Red</strong></legend>"#) && body.contains(r#"<legend>Size: <strong>M</strong></legend>"#), "{body}");
    assert!(body.contains(r#"class="pick on" href="/p/logo-tee?v=logo-tee-red-m" aria-current="true" aria-label="Red">Red</a>"#), "{body}");
    assert!(body.contains(r#"class="pick off" href="/p/logo-tee?v=logo-tee-red-l" aria-label="L, sold out">L</a>"#), "sold out is said, not hidden: {body}");
    assert!(body.contains(r#"href="/p/logo-tee?v=logo-tee-blue-m""#), "blue keeps the size that exists");
    assert!(body.contains(r#"data-item="logo-tee-red-m""#) && body.contains(r#"<p class="variant-name">Red / M</p>"#) && body.contains("<h1>Logo Tee</h1>"));
    assert!(body.contains("INR 400.00"), "the chosen variant's price: {body}");
    let (_, _, blue) = html(&t, "/p/logo-tee", &[("v", "logo-tee-blue-m")]).await;
    assert!(blue.contains(r#"data-item="logo-tee-blue-m""#) && blue.contains("INR 390.00") && blue.contains("Blue / M"), "{blue}");
    let (_, _, sold_out) = html(&t, "/p/logo-tee", &[("v", "logo-tee-red-l")]).await;
    assert!(sold_out.contains(r#"<p class="out">Out of stock</p>"#) && !sold_out.contains(r#"class="add""#), "nothing to buy: {sold_out}");
    let (_, _, nonsense) = html(&t, "/p/logo-tee", &[("v", "<script>")]).await;
    assert!(
        nonsense.contains(r#"data-item="logo-tee-red-m""#) && !nonsense.contains("<script>"),
        "an unknown choice falls back to the first that can be bought"
    );
    let (status, headers, _) = html(&t, "/p/logo-tee-red-l", &[]).await;
    assert_eq!(
        (status, headers.iter().find(|(k, _)| k == "location").map(|(_, v)| v.as_str())),
        (301, Some("/p/logo-tee?v=logo-tee-red-l")),
        "a variant's address is its item's"
    );
    let (_, _, home) = html(&t, "/", &[]).await;
    assert!(home.contains(r#"<span class="from">From</span>"#) && !home.contains("logo-tee-red"), "{home}");
    let (_, _, map) = html(&t, "/sitemap.xml", &[]).await;
    assert!(map.contains("/p/logo-tee<") && !map.contains("logo-tee-red"), "variants are not pages of their own: {map}");

    // ───────────── listings say what to do next, and sorting is in the address ─────────────
    let (_, _, none) = html(&t, "/search", &[("q", "zzz")]).await;
    assert!(
        none.contains("<h2>No results for “zzz”</h2>") && none.contains(r#"class="refine""#) && none.contains(r#"<input type="hidden" name="q" value="zzz">"#),
        "{none}"
    );
    let (_, _, sorted) = html(&t, "/", &[("sort", "price_desc")]).await;
    assert!(
        sorted.contains(r#"<option value="price_desc" selected>"#) && sorted.contains(r#"<meta name="robots" content="noindex">"#),
        "a sorted page is not indexed: {sorted}"
    );
    let (_, _, plain) = html(&t, "/", &[]).await;
    assert!(!plain.contains(r#"<meta name="robots" content="noindex">"#), "the plain home is");
    let (_, _, stocked) = html(&t, "/", &[("in_stock", "1")]).await;
    assert!(stocked.contains(r#"name="in_stock" value="1" checked>"#), "{stocked}");
    let (_, _, cart_page) = html(&t, "/cart", &[]).await;
    assert!(
        cart_page.contains(r#"id="live""#)
            && cart_page.contains(r#"aria-busy="true""#)
            && cart_page.contains("Your cart, checkout and order work once it is on"),
        "{cart_page}"
    );

    // ───────────── buying one ─────────────
    let (cart, _) = t.new_cart(None, json!([{"item": "logo-tee-red-m", "qty": 2}])).await;
    assert_eq!(
        field_error(&t.cart(&cart, "POST", "/cart/items", Some(json!({"item": "logo-tee"}))).await, "item"),
        "choose one of its variants, such as a size or a colour"
    );
    assert_eq!(field_error(&t.cart(&cart, "POST", "/cart/items", Some(json!({"item": "logo-tee-red-l"}))).await, "qty"), "this item is out of stock");
    let view = t.cart_ok(&cart, "GET", "/cart", None).await;
    assert_eq!(view["items"][0]["title"], json!("Logo Tee — Red / M"));
    t.cart_ok(&cart, "PUT", "/cart/details", Some(details(GUEST, "Asha Rao", "IN"))).await;
    let placed = t.checkout(None, &cart, "variant-order-1", json!({"payment_method": "Cash on Delivery", "accept_terms": true})).await.expect("checkout");
    assert_eq!(placed["order"]["items"][0]["title"], json!("Logo Tee — Red / M"));
    assert_eq!(t.available("logo-tee-red-m").await, n("3"), "the order holds its two");
    assert_eq!(t.available("logo-tee-blue-m").await, n("3"), "the others are untouched");
    // Whoever bought a variant bought the item: the review of the item is a verified purchase.
    let review = t.insert("ItemReview", json!({"website_item": parent.to_string(), "rating": 5, "reviewer_name": "Asha", "reviewer_email": GUEST})).await;
    assert_eq!(review["verified_purchase"], json!(true));
    let stranger =
        t.insert("ItemReview", json!({"website_item": parent.to_string(), "rating": 4, "reviewer_name": "Zed", "reviewer_email": "zed@example.com"})).await;
    assert_eq!(stranger["verified_purchase"], json!(false));
}

#[test]
fn subscriptions_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(subscriptions()).await.unwrap() });
}

async fn subscriptions() {
    let Shop { t, tenant, cid, products, nos, selling, .. } = shop_with("subs", &["commerce", "finance", "commerce_subscriptions"]).await;
    let inr = t.find_one("Currency", json!({"code": "INR"})).await;
    // ───────────── a coffee club sold as a monthly plan ─────────────
    let club = uid(&t
        .insert("Item", json!({"item_code": "CLUB", "item_name": "Coffee Club", "item_group": products["id"], "stock_uom": nos["id"], "is_stock_item": false}))
        .await);
    t.insert("ItemPrice", json!({"item": club.to_string(), "price_list": selling["id"], "rate": "300"})).await;
    let plan = uid(&t
        .insert(
            "SubscriptionPlan",
            json!({"plan_name": "Coffee Monthly", "item": club.to_string(), "currency": inr["id"], "price": "300", "billing_interval": "Month"}),
        )
        .await);
    t.insert("WebsiteItem", json!({"item": club.to_string(), "published": true, "csub_plan": plan.to_string()})).await;
    let fakepay = gateway(&t, "fakepay").await;
    let mira = {
        let u = t.k.create_user(&t.ctx, "mira@example.com", "Customer", Some("Correct-Horse-9"), &[], false).await.unwrap();
        t.k.load_ctx(tenant, u, None, "portal".into()).await.unwrap()
    };

    // ───────────── the web order pays the first month; Finance bills from the second ─────────────
    let (cart, _) = t.new_cart(Some(&mira), json!([{"item": "coffee-club", "qty": "1"}])).await;
    t.ok(Some(&mira), "PUT", "/cart/details", &[("x-cart-token", cart.as_str())], Some(details("mira@example.com", "Mira Shah", "IN"))).await;
    let done = t.checkout(Some(&mira), &cart, "sub-order-0001", json!({"payment_method": "fakepay", "accept_terms": true})).await.expect("checkout");
    let request: Uuid = done["payment"]["id"].as_str().unwrap().parse().unwrap();
    pay(&t, &fakepay, request, dec(&done["order"]["totals"]["rounded_total"]), "pi_order").await;
    let so = uid(&t.find_one("SalesOrder", json!({"number": done["order"]["number"]})).await);
    let sub = t.get("Subscription", uid(&t.find_one("Subscription", json!({"csub_sales_order": so.to_string()})).await)).await;
    let today = chrono::Utc::now().date_naive();
    let next_month = today.checked_add_months(chrono::Months::new(1)).unwrap();
    assert_eq!(sub["prepaid_until"], json!((next_month - chrono::Duration::days(1)).to_string()), "the order paid the first month");
    assert_eq!((sub["plans"][0]["plan"].clone(), dec(&sub["plans"][0]["qty"])), (json!(plan.to_string()), n("1")));
    let customer: Uuid = sub["customer"].as_str().unwrap().parse().unwrap();

    // ───────────── a renewal: Finance's invoice is asked for through the order's method ─────────────
    // A month on, as far as the subscription knows: its billing starts today.
    let sub_id = uid(&sub);
    t.k.update(&t.ctx, "Subscription", sub_id, obj(json!({"start_date": today.to_string()})), None).await.expect("billing from today");
    t.k.run_action(&t.ctx, "Subscription", sub_id, "generate_invoices", json!({})).await.expect("renewal invoiced");
    let invoice = t.get("SalesInvoice", uid(&t.find_one("SalesInvoice", json!({"fin_subscription": sub_id.to_string()})).await)).await;
    let renewal = t.get("PaymentIntent", uid(&t.find_one("PaymentIntent", json!({"source_id": sid(&invoice)})).await)).await;
    assert_eq!(
        (renewal["source_entity"].clone(), dec(&renewal["amount"]), renewal["invoice"].clone(), renewal["purpose"].clone(), renewal["status"].clone()),
        (json!("SalesInvoice"), dec(&invoice["outstanding_amount"]), invoice["id"].clone(), json!("renewal"), json!("Open"))
    );
    assert!(dec(&renewal["amount"]) > Decimal::ZERO);
    let mine = t.ok(Some(&mira), "GET", "/subscriptions", &[], None).await;
    let mine = &mine["subscriptions"][0];
    assert_eq!(
        (mine["number"].clone(), mine["plans"][0]["plan"].clone(), mine["active"].clone()),
        (sub["number"].clone(), json!("Coffee Monthly"), json!(true))
    );
    assert_eq!(mine["to_pay"][0]["invoice"], invoice["number"]);
    assert_eq!(mine["to_pay"][0]["payment"]["id"], json!(sid(&renewal)));
    // Asking to pay it the same way gives the same request.
    let again = t
        .ok(
            Some(&mira),
            "POST",
            &format!("/subscriptions/{}/pay", sub["number"].as_str().unwrap()),
            &[],
            Some(json!({"invoice": invoice["number"], "payment_method": "fakepay"})),
        )
        .await;
    assert_eq!(again["payment"]["id"], json!(sid(&renewal)));
    let total = dec(&renewal["amount"]);
    pay(&t, &fakepay, uid(&renewal), total, "pi_renewal").await;
    let paid = t.get("SalesInvoice", uid(&invoice)).await;
    assert_eq!(dec(&paid["outstanding_amount"]), Decimal::ZERO, "the renewal's payment is the invoice's");
    assert_eq!(t.ok(Some(&mira), "GET", "/subscriptions", &[], None).await["subscriptions"][0]["to_pay"], json!([]));
    // ───────────── the customer cancels: it runs to the end of the month paid for ─────────────
    let number = sub["number"].as_str().unwrap().to_string();
    let path = format!("/subscriptions/{number}/cancel");
    let keyless = t.call(Some(&mira), "POST", &path, &[], Some(json!({}))).await;
    assert!(field_error(&keyless, "idempotency_key").contains("Idempotency-Key"), "{keyless:?}");
    // The body asks for today; a shopper's cancel runs to the end of the period whatever it says (Finance's customer rule
    // and Commerce's own `at_period_end: true`).
    let cancelled = t.ok(Some(&mira), "POST", &path, &[("idempotency-key", "cancel-0001")], Some(json!({"date": today.to_string()}))).await;
    assert_eq!(
        cancelled["date"].as_str().or(cancelled["cancellation_date"].as_str()),
        Some((next_month - chrono::Duration::days(1)).to_string().as_str()),
        "{cancelled}"
    );
    let theirs = t.call(None, "POST", &format!("/subscriptions/{number}/keep"), &[("idempotency-key", "keep-0001")], Some(json!({}))).await;
    assert!(matches!(theirs, Err(Error::Unauthorized(_))), "{theirs:?}");
    let others = t.call(None, "GET", "/subscriptions", &[], None).await;
    assert!(matches!(others, Err(Error::Unauthorized(_))), "{others:?}");

    // ───────────── an order cancelled before it is paid cancels what it started ─────────────
    let unpaid = place(&t, json!([{"item": "coffee-club", "qty": "2"}]), "omar@example.com", "Cash on Delivery", "sub-order-0002").await;
    let second = t.get("Subscription", uid(&t.find_one("Subscription", json!({"csub_sales_order": unpaid.so.to_string()})).await)).await;
    assert_eq!(dec(&second["plans"][0]["qty"]), n("2"));
    t.k.cancel(&t.ctx, "SalesOrder", unpaid.so, None).await.expect("order cancelled");
    assert!(!t.get("Subscription", uid(&second)).await["cancellation_date"].is_null(), "the subscription went with its order");
    let _ = cid;
}

fn sid(doc: &Doc) -> String {
    doc["id"].as_str().unwrap().to_string()
}

// ───────────────────────────── what Commerce offers other apps ─────────────────────────────

async fn person(t: &T, email: &str, roles: &[&str]) -> Ctx {
    let roles: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
    let u = t.k.create_user(&t.ctx, email, email, None, &roles, false).await.unwrap();
    t.k.load_ctx(t.ctx.tenant, u, None, "it".into()).await.unwrap()
}

/// The fields a capability says it returns, sorted.
fn returns(output: &Value) -> Vec<String> {
    let mut keys: Vec<String> = output["properties"].as_object().unwrap().keys().cloned().collect();
    keys.sort();
    keys
}

/// An action one package adds to another's entity is the adding package's: Commerce's, at Commerce's version.
#[test]
fn order_edits_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(order_edits()).await.unwrap() });
}

/// The desk changes an order before it is fulfilled: quantities, lines, the address. An unpaid order's
/// request is replaced; a paid one is asked for the difference, or sent it back; the shopper is told; what
/// has shipped cannot be taken off.
async fn order_edits() {
    let Shop { t, tenant, cid, tee, .. } = shop_with("order-edits", &["commerce", "crm"]).await;
    let output_tax = t.find_one("Account", json!({"account_name": "Output Tax", "company": cid.to_string()})).await;
    let reduced = t
        .insert(
            "TaxTemplate",
            json!({"title": "VAT 5%", "company": cid.to_string(), "kind": "Sales",
                   "rows": [{"charge_type": "On Net Total", "account": output_tax["id"], "description": "VAT", "rate": "5"}]}),
        )
        .await;
    ferrum_app_erp::localization::add(Arc::new(RegionTax(Mutex::new(Some(tenant)), uid(&reduced))));
    let fakepay = gateway(&t, "fakepay").await;
    let edit = |so: Uuid, params: Value| {
        let t = &t;
        async move { t.k.run_action(&t.ctx, "SalesOrder", so, "web_update_items", params).await }
    };

    // ───────────── unpaid: the request is replaced by one for the new total ─────────────
    let a = place(&t, json!([{"item": "blue-mug", "qty": 2}]), "edit@example.com", "fakepay", "edit-a-0001").await;
    assert_eq!(a.total, n("649"), "(500 + 50) at 18%");
    // declare-lists: a row key the action does not declare, a list given as text and an address that is not a row are refused
    // by the gate before the handler runs; a well-formed list is what the calls below send.
    for bad in [
        json!({"changes": [{"line": 1, "qty": "1", "price": "1"}]}),
        json!({"changes": r#"[{"line": 1, "qty": "1"}]"#}),
        json!({"changes": [{"line": 1}]}),
        json!({"address": [{"line1": "5 Marine Drive"}]}),
        json!({"address": {"line1": "5 Marine Drive", "city": "Mumbai", "country": "IN", "planet": "Earth"}}),
    ] {
        assert!(edit(a.so, bad.clone()).await.is_err(), "{bad}");
    }
    let done = edit(a.so, json!({"changes": [{"line": 1, "qty": "1"}]})).await.expect("edited");
    assert_eq!((dec(&done["total"]), dec(&done["difference"])), (n("354"), n("-295")));
    assert_eq!(t.get("PaymentIntent", a.request.unwrap()).await["status"], json!("Cancelled"), "the request for the old total is closed");
    let request = uid(&t.find_one("PaymentIntent", json!({"source_id": a.so.to_string(), "status": "Open"})).await);
    assert_eq!(dec(&t.get("PaymentIntent", request).await["amount"]), n("354"));
    let told = mails(&t, "edit@example.com").await;
    assert!(told.iter().any(|(s, h)| s.contains("was changed") && h.contains("354")), "{told:?}");
    assert_eq!(t.available("blue-mug").await, n("9"), "the mug taken off is free again");
    pay(&t, &t.ctx, request, n("354"), "fp_edit_1").await;

    // ───────────── paid, then more: asked for the difference through the same method ─────────────
    let more = edit(a.so, json!({"changes": [{"item": tee.to_string(), "qty": 1}]})).await.expect("added");
    assert_eq!((dec(&more["total"]), dec(&more["difference"])), (n("826"), n("472")), "(250 + 400 + 50) at 18%");
    let again = uid(&t.find_one("PaymentIntent", json!({"source_id": a.so.to_string(), "status": "Open"})).await);
    assert_eq!((dec(&t.get("PaymentIntent", again).await["amount"]), t.get("PaymentIntent", again).await["gateway"].clone()), (n("472"), json!("fakepay")));
    assert_eq!(dec(&t.get("SalesOrder", a.so).await["commerce_amount_owed"]), n("0"), "asked for, so not left owing");
    pay(&t, &t.ctx, again, n("472"), "fp_edit_2").await;
    assert_eq!(t.get("SalesOrder", a.so).await["commerce_payment_status"], json!("Paid"));

    // ───────────── paid, then less: sent back through the gateway, booked when it has gone ─────────────
    let less = edit(a.so, json!({"changes": [{"line": 3, "qty": "0"}]})).await.expect("removed (the delivery charge is line 2)");
    assert_eq!(dec(&less["difference"]), n("-472"));
    let refund = t.find_one("OrderRefund", json!({"sales_order": a.so.to_string(), "kind": "Adjustment"})).await;
    assert_eq!((refund["status"].clone(), dec(&refund["amount"]), refund["gateway"].clone()), (json!("Approved"), n("472"), json!("fakepay")));
    t.k.run_action(&fakepay, "OrderRefund", uid(&refund), "refund_done", json!({"refund_reference": "re_edit"})).await.expect("sent back");
    let refund = t.get("OrderRefund", uid(&refund)).await;
    assert_eq!((refund["status"].clone(), refund["booked"].clone()), (json!("Refunded"), json!(true)), "{refund:?}");
    assert_eq!(dec(&t.get("SalesOrder", a.so).await["commerce_amount_owed"]), n("0"));
    assert_eq!(t.get("SalesOrder", a.so).await["commerce_payment_status"], json!("Partly Refunded"));

    // ───────────── part shipped: what has gone cannot come off; the rest can change ─────────────
    let b = place(&t, json!([{"item": "blue-mug", "qty": 1}, {"item": "logo-tee", "qty": 2}]), "part@example.com", "Cash on Delivery", "edit-b-0001").await;
    let so = t.get("SalesOrder", b.so).await;
    let tee_line = so["items"].as_array().unwrap().iter().find(|l| l["item_name"] == json!("Logo Tee")).unwrap()["id"].as_str().unwrap().to_string();
    let stray =
        t.k.run_action(&t.ctx, "SalesOrder", b.so, "web_ship", json!({"lines": [{"line": tee_line.to_string(), "qty": "1", "weight": "2"}], "notify": "No"}))
            .await;
    assert!(stray.is_err(), "a row key web_ship does not declare is refused: {stray:?}");
    t.k.run_action(&t.ctx, "SalesOrder", b.so, "web_ship", json!({"lines": [{"line": tee_line.to_string(), "qty": "1"}], "notify": "No"}))
        .await
        .expect("shipped");
    let number_of = |name: &str| so["items"].as_array().unwrap().iter().position(|l| l["item_name"] == json!(name)).unwrap() + 1;
    let refused = edit(b.so, json!({"changes": [{"line": number_of("Logo Tee"), "qty": "0"}]})).await.unwrap_err().to_string();
    assert!(refused.contains("delivered") || refused.contains("shipped") || refused.contains("billed"), "refused in words: {refused}");
    edit(b.so, json!({"changes": [{"line": number_of("Blue Mug"), "qty": "0"}]})).await.expect("the mug that has not shipped can come off");
    assert_eq!(t.get("SalesOrder", b.so).await["commerce_fulfilment_status"], json!("Partly Fulfilled"));

    // ───────────── the address: tax follows where it now goes ─────────────
    let c = place(&t, json!([{"item": "blue-mug", "qty": 1}]), "move@example.com", "fakepay", "edit-c-0001").await;
    assert_eq!(c.total, n("354"));
    let moved = edit(c.so, json!({"address": {"line1": "5 Marine Drive", "city": "Mumbai", "state": "Maharashtra", "postal_code": "400001", "country": "IN"}}))
        .await
        .expect("moved");
    assert_eq!(dec(&moved["total"]), n("315"), "300 at 5% where the rule says");
    let so = t.get("SalesOrder", c.so).await;
    assert!(so["commerce_shipping_address"].as_str().unwrap().contains("Marine Drive"));
    let place_now = t.find_one("Address", json!({"id": so["ship_to"]})).await;
    assert_eq!(place_now["state"], json!("Maharashtra"));
    let refused = edit(c.so, json!({"address": {"line1": "1 Rue", "city": "Paris", "country": "FR"}})).await.unwrap_err().to_string();
    assert!(refused.contains("ship"), "{refused}");
}

#[test]
fn after_sales_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(after_sales()).await.unwrap() });
}

/// The token of the link in an order's confirmation (the address is a secret value: it is read from the
/// sealed mail, and the mail waiting in the outbox holds a placeholder).
async fn manage_token(t: &T, email: &str, nth: usize) -> String {
    let mail = opened_mails(t, email).await.into_iter().filter(|(s, _)| s.starts_with("Your order")).nth(nth).expect("a confirmation");
    let html = mail.1.replace("&#x2f;", "/");
    let at = html.find("/links/").expect("a link in the confirmation") + "/links/".len();
    html[at..].split('"').next().unwrap().to_string()
}

/// Shoppers cancel or ask to return from the link in their confirmation; the desk decides; the refund
/// goes back to the payment or as store credit; each step tells the shopper.
async fn after_sales() {
    let slug = "after-sales";
    let Shop { t, cid, products, nos, selling, .. } = shop_with(slug, &["commerce"]).await;
    let fakepay = gateway(&t, "fakepay").await;
    let c = cid.to_string();
    let current = t.find_one("Account", json!({"account_name": "Current Liabilities", "company": c})).await;
    let liability = t.insert("Account", json!({"account_name": "Store Credit", "company": c, "parent_account": current["id"], "root_type": "Liability"})).await;
    let goodwill = t.find_one("Account", json!({"account_name": "Administrative Expenses", "company": c})).await;
    let kind = t
        .insert(
            "StoredValueKind",
            json!({"kind_name": "Store Credit", "company": c, "liability_account": liability["id"], "adjustment_account": goodwill["id"]}),
        )
        .await;
    let _ = (&products, &nos, &selling);
    let settings = uid(&t.find_one("StoreSettings", json!({})).await);
    let set_policy = |v: Value| {
        let t = &t;
        async move { t.k.update(&t.ctx, "StoreSettings", settings, obj(v), None).await.unwrap() }
    };
    set_policy(json!({"restocking_fee_percent": "10", "return_shipping_paid_by": "Store"})).await;
    let use_link = |token: &str, action: &str, params: Value| {
        let (t, token, action) = (&t, token.to_string(), action.to_string());
        async move { t.k.use_link(slug, &token, &action, params.as_object().unwrap(), None).await }
    };

    // ───────────── a shopper cancels before anything shipped ─────────────
    let a = place(&t, json!([{"item": "blue-mug", "qty": 2}]), "cancel@example.com", "fakepay", "after-a-0001").await;
    pay(&t, &t.ctx, a.request.unwrap(), a.total, "fp_after_a").await;
    let link_a = manage_token(&t, "cancel@example.com", 0).await;
    let waiting = mails(&t, "cancel@example.com").await;
    assert!(waiting.iter().all(|(_, h)| !h.contains(&link_a)) && waiting[0].1.contains("••••••"), "the token is not in the clear in the outbox: {waiting:?}");
    let page = t.k.link_page(slug, &link_a).await.unwrap().expect("a page");
    let offered = page.actions.iter().map(|a| a.1.clone()).collect::<Vec<_>>().join(", ");
    assert!(offered.contains("Cancel My Order") && offered.contains("Return Something"), "the link offers both: {offered}");
    // What was bought, line by line, and the store's terms in the workspace's own words with its settings filled in.
    assert_eq!(page.tables.len(), 1, "the lines are shown: {:?}", page.tables);
    let (what, columns, lines) = &page.tables[0];
    assert!(!what.is_empty() && columns.len() == 4 && lines.iter().any(|r| r[0] == "Blue Mug" && r[1] == "2"), "{:?}", page.tables);
    let terms = page.fields.iter().find(|(l, _)| l.contains("Terms")).map(|f| f.1.clone()).expect("the terms are on the page");
    assert!(
        terms.contains("within 24 hours")
            && terms.contains("within 14 days")
            && terms.contains("10%")
            && terms.contains("Store")
            && terms.contains("Original Payment"),
        "{terms}"
    );
    let ends: chrono::DateTime<chrono::Utc> = {
        let mut tx = t.k.db.tenant_tx(t.ctx.tenant).await.unwrap();
        let at = sqlx::query_scalar("select min(expires_at) from action_link where tenant_id = $1 and record_id = $2")
            .bind(t.ctx.tenant)
            .bind(a.so)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        at
    };
    assert!(
        ends > chrono::Utc::now() + chrono::Duration::days(40) && ends < chrono::Utc::now() + chrono::Duration::days(46),
        "the longest window: a return 14 days after a delivery that may be a month off: {ends}"
    );
    // ───────────── a_reader_cannot_cancel_or_return_a_web_order: reading orders is not running them ─────────────
    let p = PermissionDef { entity: "SalesOrder".into(), read: true, ..Default::default() };
    t.k.set_role_permission(&t.ctx, "Order Reader", &p).await.unwrap();
    let reader = person(&t, "reader@after-sales.example", &["Order Reader"]).await;
    let refused = t.k.run_action(&reader, "SalesOrder", a.so, "web_shopper_cancel", json!({})).await;
    assert!(matches!(refused, Err(Error::Forbidden(_))), "a reader cannot cancel a web order: {refused:?}");
    assert_eq!(t.get("SalesOrder", a.so).await["docstatus"], json!(1), "still submitted");
    assert_eq!(t.count("OrderRefund", json!({"sales_order": a.so.to_string()})).await, 0, "nothing refunded");
    // ───────────── a_member_cannot_cancel_as_the_shopper (sharing K0-6): the shopper's cancel is the shopper's ─────────────
    let desk = person(&t, "desk@after-sales.example", &["Sales User"]).await;
    let refused = t.k.run_action(&desk, "SalesOrder", a.so, "web_shopper_cancel", json!({})).await;
    assert!(matches!(refused, Err(Error::Forbidden(_))), "the desk cancels with Cancel Web Order, not as the shopper: {refused:?}");
    // ───────────── a_reader_cannot_cancel_edit_or_resend_a_web_order: the store's manager reads orders, writes none ─────────────
    let manager = person(&t, "manager@after-sales.example", &["Website Manager"]).await;
    for (action, params) in [
        ("web_cancel", json!({})),
        ("web_update_items", json!({"changes": [{"line": 1, "qty": "1"}]})),
        ("web_resend_mail", json!({"mail": "Payment Received"})),
    ] {
        let refused = t.k.run_action(&manager, "SalesOrder", a.so, action, params).await;
        assert!(matches!(refused, Err(Error::Forbidden(_))), "{action} needs write on the order: {refused:?}");
    }
    assert_eq!(t.get("SalesOrder", a.so).await["docstatus"], json!(1), "still submitted");
    assert_eq!(t.count("OrderRefund", json!({"sales_order": a.so.to_string()})).await, 0, "nothing refunded");
    let out = use_link(&link_a, "web_shopper_cancel", json!({"reason": "bought twice"})).await.expect("cancelled").expect("an answer");
    assert_eq!(out["refunds"].as_array().unwrap().len(), 1, "{out}");
    let refund = t.find_one("OrderRefund", json!({"sales_order": a.so.to_string()})).await;
    assert_eq!(refund["status"], json!("Approved"), "approved with the cancellation, the gateway carries it out");
    t.k.run_action(&fakepay, "OrderRefund", uid(&refund), "refund_done", json!({"refund_reference": "re_after_a"})).await.expect("refunded");
    assert_eq!(t.get("SalesOrder", a.so).await["docstatus"], json!(2));
    let told: Vec<String> = mails(&t, "cancel@example.com").await.into_iter().map(|m| m.0).collect();
    assert!(told.iter().any(|s| s.contains("was cancelled")) && told.iter().any(|s| s.contains("refunded for order")), "{told:?}");
    let said = mails(&t, "cancel@example.com").await.into_iter().find(|m| m.0.contains("was cancelled")).unwrap().1;
    assert!(said.contains(&a.total.normalize().to_string()) && said.contains("Card"), "the mail says how much goes back and where: {said}");
    assert!(use_link(&link_a, "web_shopper_cancel", json!({})).await.is_err(), "a cancelled order cannot be cancelled again");

    // ───────────── the window: a cancellation too late is refused in words ─────────────
    let late = place(&t, json!([{"item": "blue-mug", "qty": 1}]), "late@example.com", "fakepay", "after-b-0001").await;
    t.sql(&format!("update e_sales_order set created_at = now() - interval '30 hours' where id = '{}'", late.so)).await;
    let link_late = manage_token(&t, "late@example.com", 0).await;
    let refused = use_link(&link_late, "web_shopper_cancel", json!({})).await.unwrap_err().to_string();
    assert!(refused.contains("24 hours") && refused.contains("passed"), "{refused}");

    // ───────────── a return: asked, approved, received, refunded to the payment less the fee ─────────────
    let b = place(&t, json!([{"item": "blue-mug", "qty": 2}, {"item": "logo-tee", "qty": 1}]), "return@example.com", "fakepay", "after-c-0001").await;
    pay(&t, &t.ctx, b.request.unwrap(), b.total, "fp_after_c").await;
    let link_b = manage_token(&t, "return@example.com", 0).await;
    let early = use_link(&link_b, "web_shopper_return", json!({})).await.unwrap_err().to_string();
    assert!(early.contains("delivered"), "nothing to send back before it is delivered: {early}");
    t.k.run_action(&t.ctx, "SalesOrder", b.so, "web_ship", json!({"notify": "No"})).await.expect("shipped and invoiced");
    let refused = t.k.run_action(&reader, "SalesOrder", b.so, "web_shopper_return", json!({})).await;
    assert!(matches!(refused, Err(Error::Forbidden(_))), "a reader cannot open a return on a web order: {refused:?}");
    assert_eq!(t.get("SalesOrder", b.so).await["docstatus"], json!(1), "still submitted");
    assert_eq!(t.count("ReturnRequest", json!({"sales_order": b.so.to_string()})).await, 0, "no return asked for");
    let too_many = use_link(&link_b, "web_shopper_return", json!({"lines": "1x5"})).await.unwrap_err().to_string();
    assert!(too_many.contains("at most 2"), "{too_many}");
    let made = use_link(&link_b, "web_shopper_return", json!({"lines": "1x1", "reason": "wrong item sent", "note": "the handle is chipped"}))
        .await
        .expect("asked")
        .unwrap();
    let request = uid(&t.find_one("ReturnRequest", json!({"sales_order": b.so.to_string()})).await);
    assert_eq!(made["return_request"], json!(request.to_string()));
    let rr = t.get("ReturnRequest", request).await;
    let reason = t.get("ReturnReason", rr["reason"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!(
        (rr["status"].clone(), reason["reason"].clone(), dec(&rr["restocking_fee_percent"]), rr["shipping_paid_by"].clone()),
        (json!("Requested"), json!("Wrong item sent"), n("10"), json!("Store"))
    );
    let again = use_link(&link_b, "web_shopper_return", json!({"lines": "1x2"})).await.unwrap_err().to_string();
    assert!(again.contains("at most 1"), "what is asked for already is not asked for twice: {again}");
    t.k.run_action(&t.ctx, "ReturnRequest", request, "approve_return", json!({"note": "Use the label in the box"})).await.expect("approved");
    t.k.run_action(&t.ctx, "ReturnRequest", request, "receive_return", json!({})).await.expect("received");
    let rr = t.get("ReturnRequest", request).await;
    let refund = t.get("OrderRefund", rr["refund"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!(
        (refund["kind"].clone(), dec(&refund["amount"]), refund["destination"].clone()),
        (json!("Return"), n("265.5"), json!("Original Payment")),
        "250 less 10%, at 18%: {refund:?}"
    );
    t.k.run_action(&t.ctx, "OrderRefund", uid(&refund), "approve_refund", json!({})).await.expect("approved");
    t.k.run_action(&fakepay, "OrderRefund", uid(&refund), "refund_done", json!({"refund_reference": "re_after_c"})).await.expect("refunded");
    assert_eq!(t.get("ReturnRequest", request).await["status"], json!("Refunded"));
    let told: Vec<String> = mails(&t, "return@example.com").await.into_iter().map(|m| m.0).collect();
    for part in ["We have your return request", "is approved", "refunded for order"] {
        assert!(told.iter().any(|s| s.contains(part)), "{part} in {told:?}");
    }
    let declined = use_link(&link_b, "web_shopper_return", json!({"lines": "logo tee x1"})).await.expect("the tee asked for, by its name");
    let unknown = use_link(&link_b, "web_shopper_return", json!({"lines": "Teapot"})).await.unwrap_err().to_string();
    assert!(unknown.contains("no item called Teapot"), "{unknown}");
    let tee_request = uid(&t.find_one("ReturnRequest", json!({"sales_order": b.so.to_string(), "status": "Requested"})).await);
    let _ = declined;
    assert!(t.k.run_action(&t.ctx, "ReturnRequest", tee_request, "decline_return", json!({})).await.is_err(), "a decline says why");
    t.k.run_action(&t.ctx, "ReturnRequest", tee_request, "decline_return", json!({"note": "worn"})).await.expect("declined");
    assert!(mails(&t, "return@example.com").await.iter().any(|m| m.0.contains("was not approved") && m.1.contains("worn")));

    // ───────────── store credit: the refund is a new card, its code sent once ─────────────
    set_policy(json!({"refund_destination": "Store Credit", "store_credit_kind": sid(&kind), "restocking_fee_percent": "0"})).await;
    let d = place(&t, json!([{"item": "blue-mug", "qty": 1}]), "credit@example.com", "fakepay", "after-d-0001").await;
    pay(&t, &t.ctx, d.request.unwrap(), d.total, "fp_after_d").await;
    let link_d = manage_token(&t, "credit@example.com", 0).await;
    t.k.run_action(&t.ctx, "SalesOrder", d.so, "web_ship", json!({"notify": "No"})).await.expect("shipped");
    use_link(&link_d, "web_shopper_return", json!({})).await.expect("asked");
    let request = uid(&t.find_one("ReturnRequest", json!({"sales_order": d.so.to_string()})).await);
    assert_eq!(t.get("ReturnRequest", request).await["resolution"], json!("Store Credit"));
    t.k.run_action(&t.ctx, "ReturnRequest", request, "approve_return", json!({})).await.expect("approved");
    t.k.run_action(&t.ctx, "ReturnRequest", request, "receive_return", json!({})).await.expect("received");
    let refund = uid(&t.find_one("OrderRefund", json!({"sales_order": d.so.to_string()})).await);
    t.k.run_action(&t.ctx, "OrderRefund", refund, "approve_refund", json!({})).await.expect("approved: done at once, no gateway carries store credit");
    let refund = t.get("OrderRefund", refund).await;
    assert_eq!((refund["status"].clone(), refund["booked"].clone(), dec(&refund["amount"])), (json!("Refunded"), json!(true), n("295")), "{refund:?}");
    let credit = t.find_one("StoredValueAccount", json!({"kind": sid(&kind)})).await;
    assert_eq!(dec(&credit["balance"]), n("295"));
    let sent = opened_mails(&t, "credit@example.com").await.into_iter().find(|m| m.0.contains("store credit")).expect("the code was sent");
    assert!(sent.1.contains("<strong>"), "{sent:?}");
    let waiting = mails(&t, "credit@example.com").await.into_iter().find(|m| m.0.contains("store credit")).unwrap();
    assert!(waiting.1.contains("••••••"), "kept sealed while it waits: {waiting:?}");
    assert_eq!(t.get("ReturnRequest", request).await["status"], json!("Refunded"));

    // ───────────── the window of a return ─────────────
    t.sql(&format!("update e_delivery_note set created_at = now() - interval '20 days' where id in (select parent_id from e_delivery_note__items where sales_order = '{}')", d.so)).await;
    let gone = use_link(&link_d, "web_shopper_return", json!({})).await.unwrap_err().to_string();
    assert!(gone.contains("14 days") && gone.contains("passed") || gone.contains("sent back"), "{gone}");

    // ───────────── the_desk_may_do_it_for_the_shopper: sales staff open a return on a delivered order ─────────────
    let e = place(&t, json!([{"item": "blue-mug", "qty": 1}]), "desk@example.com", "fakepay", "after-e-0001").await;
    pay(&t, &t.ctx, e.request.unwrap(), e.total, "fp_after_e").await;
    t.k.run_action(&t.ctx, "SalesOrder", e.so, "web_ship", json!({"notify": "No"})).await.expect("shipped");
    t.k.run_action(&desk, "SalesOrder", e.so, "web_shopper_return", json!({"reason": "phoned in"})).await.expect("the desk asks for the shopper");
    assert_eq!(t.count("ReturnRequest", json!({"sales_order": e.so.to_string()})).await, 1);

    // ───────────── the_desk_still_cancels_web_orders: those who write orders keep Cancel Web Order ─────────────
    let f = place(&t, json!([{"item": "blue-mug", "qty": 1}]), "deskcancel@example.com", "fakepay", "after-f-0001").await;
    let sales = person(&t, "sales@after-sales.example", &["Sales Manager"]).await;
    t.k.run_action(&sales, "SalesOrder", f.so, "web_cancel", json!({})).await.expect("the desk cancels");
    assert_eq!(t.get("SalesOrder", f.so).await["docstatus"], json!(2));
}

#[test]
fn shipping_zones_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(shipping_zones()).await.unwrap() });
}

/// Shipping rules are zones: countries, regions and postal ranges, with a free-over threshold; a recognised
/// customer is priced from their own price list.
async fn shipping_zones() {
    let Shop { t, tenant, mug, .. } = shop_with("shipping-zones", &["commerce"]).await;
    let metro = t
        .insert(
            "ShippingRule",
            json!({"label": "Metro courier", "basis": "Fixed", "amount": "30", "countries": [{"country_code": "IN"}], "regions": [{"region": "Karnataka"}],
                   "postal_ranges": [{"from_code": "560001", "to_code": "560099"}], "free_over": "1000"}),
        )
        .await;
    let options = |cart: String, state: &'static str, post: &'static str| {
        let t = &t;
        async move {
            let mut d = details("zone@example.com", "Zed Zone", "IN");
            d["shipping_address"]["state"] = json!(state);
            d["shipping_address"]["postal_code"] = json!(post);
            t.cart_ok(&cart, "PUT", "/cart/details", Some(d)).await;
            let o = t.cart_ok(&cart, "GET", "/cart/shipping-options", None).await;
            o["options"].as_array().unwrap().iter().map(|r| (r["label"].as_str().unwrap().to_string(), dec(&r["amount"]))).collect::<Vec<_>>()
        }
    };
    let (cart, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
    let in_zone = options(cart.clone(), "karnataka", "560 050").await;
    assert_eq!(in_zone, vec![("Standard".to_string(), n("50")), ("Metro courier".to_string(), n("30"))], "the zone's rate beside the country's");
    assert_eq!(options(cart.clone(), "Karnataka", "560100").await, vec![("Standard".to_string(), n("50"))], "outside the postal range");
    assert_eq!(options(cart.clone(), "Kerala", "560050").await, vec![("Standard".to_string(), n("50"))], "another region");
    let (big, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 5}])).await;
    let free = options(big, "Karnataka", "560001").await;
    assert_eq!(free[1], ("Metro courier".to_string(), n("0")), "1250 of goods: free over 1000: {free:?}");
    assert_eq!(t.get("ShippingRule", uid(&metro)).await["free_over"], json!("1000"));
    let bad = t
        .k
        .insert(&t.ctx, "ShippingRule", obj(json!({"label": "Bad", "basis": "Fixed", "amount": "1", "regions": [{"country_code": "India", "region": "Goa"}]})))
        .await;
    assert!(bad.is_err(), "a country code is two letters");

    // ───────────── a customer's own price list ─────────────
    let inr = t.find_one("Currency", json!({"code": "INR"})).await;
    let wholesale = t.insert("PriceList", json!({"price_list_name": "Wholesale", "currency": inr["id"], "selling": true})).await;
    t.insert("ItemPrice", json!({"item": mug.to_string(), "price_list": wholesale["id"], "rate": "200"})).await;
    t.insert("Customer", json!({"customer_name": "Trade Buyer", "email": "trade@example.com", "default_price_list": wholesale["id"]})).await;
    let trade = {
        let u = t.k.create_user(&t.ctx, "trade@example.com", "Trade Buyer", Some("Correct-Horse-9"), &[], false).await.unwrap();
        t.k.load_ctx(tenant, u, None, "portal".into()).await.unwrap()
    };
    let (mine, view) = t.new_cart(Some(&trade), json!([{"item": "blue-mug", "qty": 1}])).await;
    assert_eq!(dec(&view["totals"]["subtotal"]), n("200"), "their own price list, not the store's 250");
    let (guest, view) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
    assert_eq!(dec(&view["totals"]["subtotal"]), n("250"));
    let _ = (mine, guest);
    let seen = t.ok(Some(&trade), "GET", "/items/blue-mug", &[], None).await;
    assert_eq!(dec(&seen["price"]["price"]), n("200"), "{seen}");
}

#[test]
fn shopper_mails_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(shopper_mails()).await.unwrap() });
}

/// Each moment has its mail, a message template the workspace can edit, sent once.
async fn shopper_mails() {
    let Shop { t, cid, mug, stores, .. } = small_shop("shopper-mails").await;
    let fakepay = gateway(&t, "fakepay").await;
    let subjects = |to: &'static str| {
        let t = &t;
        async move { opened_mails(t, to).await.into_iter().map(|m| m.0).collect::<Vec<_>>() }
    };
    let has = |all: &[String], part: &str| all.iter().filter(|s| s.contains(part)).count();
    let settings = uid(&t.find_one("StoreSettings", json!({})).await);
    t.k.update(&t.ctx, "StoreSettings", settings, obj(json!({"out_for_delivery_words": "OUT_FOR_DELIVERY, with courier"})), None).await.unwrap();

    // ───────────── placed, failed (with a way to try again), paid ─────────────
    let a = place(&t, json!([{"item": "blue-mug", "qty": 1}]), "mails@example.com", "fakepay", "mails-a-0001").await;
    fail_payment(&t, a.request.unwrap()).await;
    let all = subjects("mails@example.com").await;
    assert_eq!((has(&all, "Your order SO-"), has(&all, "did not go through")), (1, 1), "{all:?}");
    let failed = opened_mails(&t, "mails@example.com").await.into_iter().find(|m| m.0.contains("did not go through")).unwrap();
    assert!(failed.1.contains("declined") && failed.1.contains("shop.example.com"), "{failed:?}");
    pay(&t, &t.ctx, a.request.unwrap(), a.total, "fp_mails_a").await;
    pay(&t, &t.ctx, a.request.unwrap(), a.total, "fp_mails_a").await;
    assert_eq!(has(&subjects("mails@example.com").await, "Payment received"), 1, "once, not again for a repeated notice");

    // ───────────── shipped, out for delivery, delivered: when the carrier says ─────────────
    t.k.run_action(&t.ctx, "SalesOrder", a.so, "web_ship", json!({"carrier": "Fast Couriers", "tracking_number": "FC123"})).await.expect("shipped");
    assert_eq!(has(&subjects("mails@example.com").await, "has shipped"), 1);
    let dn = uid(&t.find_one("DeliveryNote", json!({"items.sales_order": a.so.to_string()})).await);
    let connection = t
        .insert(
            "CarrierConnection",
            json!({"connection_name": "Test", "company": cid.to_string(), "test": true,
                   "description": {"rate": {"url": "https://carrier.example/rates", "rates_at": "/rates", "service_at": "/service", "amount_at": "/amount", "currency_at": "/currency"},
                                   "label": {"url": "https://carrier.example/label", "tracking_at": "/tracking", "label_url_at": "/label"},
                                   "track": {"url": "https://carrier.example/track", "status_at": "/status", "statuses": {"DELIVERED": "Delivered"}}},
                   "fixtures": {"track": {"status": "DELIVERED"}}}),
        )
        .await;
    let shipment = t
        .insert(
            "CarrierShipment",
            json!({"company": cid.to_string(), "carrier": sid(&connection), "delivery_note": dn.to_string(), "packages": [{"weight": "1"}]}),
        )
        .await;
    let carrier_says = |status: &'static str, said: &'static str| {
        let (t, id) = (&t, uid(&shipment));
        async move {
            t.sql(&format!("update e_carrier_shipment set status = '{status}', tracking_status = '{said}', last_tracked_at = now(), delivery_note = '{dn}' where id = '{id}'")).await;
            ferrum_app_commerce::maintenance(&t.k, t.ctx.tenant).await.expect("upkeep");
        }
    };
    carrier_says("In Transit", "somewhere").await;
    assert_eq!(has(&subjects("mails@example.com").await, "out for delivery"), 0, "not out for delivery yet");
    carrier_says("In Transit", "out_for_delivery").await;
    carrier_says("In Transit", "OUT_FOR_DELIVERY").await;
    assert_eq!(has(&subjects("mails@example.com").await, "out for delivery"), 1, "the carrier's word, in any case, once");
    carrier_says("Delivered", "delivered").await;
    carrier_says("Delivered", "delivered").await;
    assert_eq!(has(&subjects("mails@example.com").await, "was delivered"), 1);

    // ───────────── back in stock: asked for, told once ─────────────
    let out = t.k.insert(&t.ctx, "StockEntry", obj(json!({"company": cid.to_string(), "purpose": "Material Issue", "items": [{"item": mug.to_string(), "qty": "8", "basic_rate": "90", "source_warehouse": stores["id"]}]}))).await.unwrap();
    t.submit("StockEntry", uid(&out)).await;
    let asked = t.call(None, "POST", "/items/blue-mug/stock-alert", &[], Some(json!({"email": "wait@example.com"}))).await;
    assert!(asked.is_err(), "it still has one in stock: {asked:?}");
    let all_out = t.k.insert(&t.ctx, "StockEntry", obj(json!({"company": cid.to_string(), "purpose": "Material Issue", "items": [{"item": mug.to_string(), "qty": "1", "basic_rate": "90", "source_warehouse": stores["id"]}]}))).await.unwrap();
    t.submit("StockEntry", uid(&all_out)).await;
    t.ok(None, "POST", "/items/blue-mug/stock-alert", &[], Some(json!({"email": "Wait@Example.com"}))).await;
    t.ok(None, "POST", "/items/blue-mug/stock-alert", &[], Some(json!({"email": "wait@example.com"}))).await;
    assert_eq!(t.count("StockAlert", json!({"email": "wait@example.com"})).await, 1, "asking twice is one alert");
    ferrum_app_commerce::maintenance(&t.k, t.ctx.tenant).await.expect("upkeep");
    assert!(subjects("wait@example.com").await.is_empty(), "still out of stock");
    let back = t.k.insert(&t.ctx, "StockEntry", obj(json!({"company": cid.to_string(), "purpose": "Material Receipt", "items": [{"item": mug.to_string(), "qty": "5", "basic_rate": "90", "target_warehouse": stores["id"]}]}))).await.unwrap();
    t.submit("StockEntry", uid(&back)).await;
    ferrum_app_commerce::maintenance(&t.k, t.ctx.tenant).await.expect("upkeep");
    ferrum_app_commerce::maintenance(&t.k, t.ctx.tenant).await.expect("upkeep");
    let told = opened_mails(&t, "wait@example.com").await;
    assert_eq!(told.len(), 1, "told once: {told:?}");
    assert!(told[0].0.contains("Blue Mug") && told[0].1.contains("&#x2f;p&#x2f;blue-mug"), "{told:?}");

    // ───────────── an abandoned cart: the event carries the consent; the reminder goes only with it ─────────────
    let remind = |email: &'static str, consent: bool| {
        let t = &t;
        async move {
            let (cart, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
            let mut d = details(email, "Cart Leaver", "IN");
            d["reminder_consent"] = json!(consent);
            t.cart_ok(&cart, "PUT", "/cart/details", Some(d)).await;
        }
    };
    // a_visitors_typed_address_gets_no_reminder_or_consent (COM-T4): a visitor types any address, so their tick counts
    // for nothing: no reminder, and no consent other apps would act on.
    remind("may@example.com", true).await;
    remind("mayhem@example.com", false).await;
    // a_signed_in_shoppers_cart_is_reminded_at_their_own_address: the address a sign-in proved, whatever was typed.
    let member = {
        let u = t.k.create_user(&t.ctx, "member@example.com", "Member", Some("Correct-Horse-9"), &[], false).await.unwrap();
        t.k.load_ctx(t.ctx.tenant, u, None, "portal".into()).await.unwrap()
    };
    let (theirs, _) = t.new_cart(Some(&member), json!([{"item": "blue-mug", "qty": 1}])).await;
    let mut d = details("typed-by-member@example.com", "Member", "IN");
    d["reminder_consent"] = json!(true);
    t.ok(Some(&member), "PUT", "/cart/details", &[("x-cart-token", theirs.as_str())], Some(d)).await;
    t.sql("update e_shopping_cart set last_activity = now() - interval '3 days' where status = 'Open'").await;
    ferrum_app_commerce::maintenance(&t.k, t.ctx.tenant).await.expect("upkeep");
    let seen = events(&t, "commerce.cart_abandoned").await;
    let consent_of = |email: &str| seen.iter().find(|e| e["email"] == json!(email)).map(|e| e["consent"].clone());
    assert_eq!((consent_of("may@example.com"), consent_of("mayhem@example.com")), (Some(json!(false)), Some(json!(false))));
    let reminded = |to: &'static str| {
        let subjects = &subjects;
        async move { subjects(to).await.iter().filter(|s| s.contains("left something in your cart")).count() }
    };
    assert_eq!(reminded("may@example.com").await, 0, "a typed address is never reminded");
    assert!(subjects("mayhem@example.com").await.is_empty(), "no consent, no reminder");
    assert_eq!(consent_of("member@example.com"), Some(json!(true)), "{seen:?}");
    assert_eq!((reminded("member@example.com").await, reminded("typed-by-member@example.com").await), (1, 0), "the account's own address");
}

#[test]
fn variants_generated_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(variants_generated()).await.unwrap() });
}

/// A product with options is ERP's template item: its combinations are ERP's variants (items of their own),
/// each with a website item, a price and its own stock; the picker reads them; a value the store disables is
/// never sold.
async fn variants_generated() {
    let Shop { t, cid, tee, stores, .. } = shop_with("variants-generated", &["commerce", "stock_ops"]).await;
    let tee_site = t.find_one("WebsiteItem", json!({"item": tee.to_string()})).await;
    let generate = |params: Value| {
        let (t, id) = (&t, uid(&tee_site));
        async move { t.k.run_action(&t.ctx, "WebsiteItem", id, "generate_variants", params).await }
    };
    let none = generate(json!({})).await.unwrap_err().to_string();
    assert!(none.contains("what it comes in"), "{none}");
    let made = generate(json!({"options": [{"option": "Size", "value": "S"}, {"option": "Size", "value": "M"}, {"option": "Size", "value": "L"}, {"option": "Colour", "value": "Red"}], "disabled": [{"option": "Size", "value": "L"}]})).await.expect("generated");
    assert_eq!((made["website_items_made"].clone(), made["unpublished"].clone()), (json!(3), json!(1)), "{made}");
    let variants = t.count("Item", json!({"stk_variant_of": tee.to_string()})).await;
    assert_eq!(variants, 3, "ERP made the combinations");
    let sites = t.count("WebsiteItem", json!({"variant_of": tee_site["id"]})).await;
    assert_eq!(sites, 3);

    // Generated again, nothing more is made; a new value adds its combination only.
    let again = generate(json!({"options": [{"option": "Size", "value": "S"}, {"option": "Size", "value": "M"}, {"option": "Size", "value": "L"}, {"option": "Colour", "value": "Red"}]})).await.expect("again");
    assert_eq!(again["website_items_made"], json!(0), "{again}");
    let more = generate(json!({"options": [{"option": "Size", "value": "S"}, {"option": "Size", "value": "XL"}, {"option": "Colour", "value": "Red"}]}))
        .await
        .expect("a new size");
    assert_eq!(more["website_items_made"], json!(1), "{more}");
    assert_eq!(t.count("Item", json!({"stk_variant_of": tee.to_string()})).await, 4);

    // Each has the template's price, and the picker offers what is sold.
    let medium = t.find_one("WebsiteItem", json!({"variant_of": tee_site["id"], "options.value": "M"})).await;
    let medium_item = medium["item"].as_str().unwrap().parse::<Uuid>().unwrap();
    let price = t.find_one("ItemPrice", json!({"item": medium_item.to_string()})).await;
    assert_eq!(dec(&price["rate"]), n("400"));
    let page = t.get_pub("/items/logo-tee").await;
    let shown: Vec<String> = page["variants"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|v| v["options"].as_array().unwrap().iter().filter_map(|o| o["value"].as_str().map(str::to_string)))
        .collect();
    let shown = shown.join(" ");
    assert!(shown.contains(" M") || shown.contains("M "), "{shown}");
    assert!(
        shown.split(' ').any(|v| v == "S") && shown.split(' ').any(|v| v == "M") && !shown.split(' ').any(|v| v == "L"),
        "the picker offers what is sold, not what the store disabled: {shown}"
    );

    // Its own stock: the medium is stocked, the small is not.
    let opening = t
        .insert(
            "StockEntry",
            json!({"company": cid.to_string(), "purpose": "Opening Stock", "items": [{"item": medium_item.to_string(), "qty": "4", "basic_rate": "150", "target_warehouse": stores["id"]}]}),
        )
        .await;
    t.submit("StockEntry", uid(&opening)).await;
    let small = t.find_one("WebsiteItem", json!({"variant_of": tee_site["id"], "options.value": "S"})).await;
    let in_m = t.get_pub(&format!("/items/{}", medium["slug"].as_str().unwrap())).await;
    let in_s = t.get_pub(&format!("/items/{}", small["slug"].as_str().unwrap())).await;
    assert_eq!((in_m["in_stock"].clone(), in_s["in_stock"].clone()), (json!(true), json!(false)), "stock per combination");

    // declare-lists: the options are rows of an option and a value; another key, a map and a row without its value are refused.
    for bad in [
        json!({"options": [{"option": "Size", "value": "S", "price": "1"}]}),
        json!({"options": {"Size": ["S"]}}),
        json!({"options": [{"option": "Size"}]}),
        json!({"options": [{"option": "Size", "value": "S"}], "disabled": r#"{"Size": ["S"]}"#}),
    ] {
        assert!(generate(bad.clone()).await.is_err(), "{bad}");
    }
    // A disabled value cannot be published by hand.
    let large = t.find_one("WebsiteItem", json!({"variant_of": tee_site["id"], "options.value": "L"})).await;
    let refused = t.k.update(&t.ctx, "WebsiteItem", uid(&large), obj(json!({"published": true})), None).await.unwrap_err();
    assert!(format!("{refused:?}").contains("disabled"), "{refused:?}");
}

#[test]
fn updated_app_on_an_old_workspace_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(old_workspace()).await.unwrap() });
}

/// A workspace that has not been updated has none of what an update seeds (the return reasons) and none of
/// the new settings (their columns are empty): everything still works, from the defaults in the code, and the
/// upkeep and its new steps find nothing missing.
async fn old_workspace() {
    let slug = "old-workspace";
    let Shop { t, .. } = small_shop(slug).await;
    t.sql("delete from e_return_reason").await;
    // an_old_workspace_without_the_fields_sells_as_before: no back-order terms and no dates kept.
    t.sql("update e_website_item set backorder = false, backorder_limit = null, ships_from = null").await;
    t.sql("update e_store_settings set cancel_window_hours = null, cancel_refund = null, return_window_days = null, return_shipping_paid_by = null, restocking_fee_percent = null, refund_destination = null, store_credit_kind = null, out_for_delivery_words = null, after_sales_text = null, store_languages = null, resend_per_day = null").await;
    let fakepay = gateway(&t, "fakepay").await;

    // The desk cancels a paid order: the reason it needs is made when it is not there.
    let a = place(&t, json!([{"item": "blue-mug", "qty": 1}]), "old-a@example.com", "fakepay", "old-a-0001").await;
    pay(&t, &t.ctx, a.request.unwrap(), a.total, "fp_old_a").await;
    let out = t.k.run_action(&t.ctx, "SalesOrder", a.so, "web_cancel", json!({})).await.expect("cancelled without the seeded reason");
    let refund = uid(&t.find_one("OrderRefund", json!({"sales_order": a.so.to_string()})).await);
    t.k.run_action(&fakepay, "OrderRefund", refund, "refund_done", json!({"refund_reference": "re_old"})).await.expect("done");
    assert_eq!(t.get("SalesOrder", a.so).await["docstatus"], json!(2), "{out}");

    // A shopper cancels and asks to return from the link, with the windows of the defaults.
    let b = place(&t, json!([{"item": "blue-mug", "qty": 2}]), "old-b@example.com", "Cash on Delivery", "old-b-0001").await;
    let link = manage_token(&t, "old-b@example.com", 0).await;
    t.k.run_action(&t.ctx, "SalesOrder", b.so, "web_ship", json!({"notify": "No"})).await.expect("shipped");
    let asked = t.k.use_link(slug, &link, "web_shopper_return", &obj(json!({"reason": "never heard of it"})), None).await.expect("asked");
    assert!(asked.is_some());
    let request = t.find_one("ReturnRequest", json!({"sales_order": b.so.to_string()})).await;
    assert_eq!(
        (request["resolution"].clone(), request["shipping_paid_by"].clone(), dec(&request["restocking_fee_percent"])),
        (json!("Original Payment"), json!("Shopper"), n("0"))
    );
    let reason = t.get("ReturnReason", request["reason"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!(reason["reason"], json!("Other"), "no reason of that name: Other, made");

    // The edit's refund reason, and the upkeep's new steps.
    let c = place(&t, json!([{"item": "blue-mug", "qty": 2}]), "old-c@example.com", "fakepay", "old-c-0001").await;
    pay(&t, &t.ctx, c.request.unwrap(), c.total, "fp_old_c").await;
    t.k.run_action(&t.ctx, "SalesOrder", c.so, "web_update_items", json!({"changes": [{"line": 1, "qty": "1"}]}))
        .await
        .expect("edited without the seeded reason");
    assert_eq!(t.count("OrderRefund", json!({"sales_order": c.so.to_string(), "kind": "Adjustment"})).await, 1);
    t.sql("update e_shopping_cart set last_activity = now() - interval '3 days' where status = 'Open'").await;
    ferrum_app_commerce::maintenance(&t.k, t.ctx.tenant).await.expect("upkeep");

    // The pages are English with no setting for languages, the shopper's link shows the order without terms to say, and
    // the desk's mail again falls back to three a day.
    let (lang, _, words) = words_of(&page_in(&t, "/cart", &[], Some("hi")).await.2);
    assert_eq!((lang.as_str(), words["cart.empty"].clone()), ("en", json!("Your cart is empty")));
    let page = t.k.link_page(slug, &manage_token(&t, "old-b@example.com", 0).await).await.unwrap().expect("a page");
    assert!(page.fields.iter().all(|(l, _)| !l.contains("Terms")) && page.tables.len() == 1, "{:?}", page.fields);
    t.k.run_action(&t.ctx, "SalesOrder", c.so, "web_ship", json!({"notify": "No"})).await.expect("shipped");
    t.k.run_action(&t.ctx, "SalesOrder", c.so, "web_resend_mail", json!({"mail": "Shipped"})).await.expect("sent again");
}

/// A shop whose gift card holds 500: sold through the store and its code taken from the mail, as a shopper
/// would have it. Returns the shop, the kind's id, the code and the account.
async fn card_shop(slug: &str) -> (Shop, Uuid, String, Uuid) {
    let shop = small_shop(slug).await;
    let Shop { t, cid, products, nos, selling, .. } = &shop;
    let c = cid.to_string();
    let current = t.find_one("Account", json!({"account_name": "Current Liabilities", "company": c})).await;
    let liability = t.insert("Account", json!({"account_name": "Gift Cards", "company": c, "parent_account": current["id"], "root_type": "Liability"})).await;
    let goodwill = t.find_one("Account", json!({"account_name": "Administrative Expenses", "company": c})).await;
    let kind = t
        .insert("StoredValueKind", json!({"kind_name": "Gift Card", "company": c, "liability_account": liability["id"], "adjustment_account": goodwill["id"]}))
        .await;
    let settings = t.find_one("StoreSettings", json!({})).await;
    t.k.update(&t.ctx, "StoreSettings", uid(&settings), obj(json!({"gift_card_kind": sid(&kind)})), None).await.unwrap();
    let card_item = t
        .insert(
            "Item",
            json!({"item_code": "GIFT500", "item_name": "Gift Card 500", "item_group": products["id"], "stock_uom": nos["id"], "is_stock_item": false,
                   "stored_value_kind": sid(&kind)}),
        )
        .await;
    t.insert("ItemPrice", json!({"item": sid(&card_item), "price_list": selling["id"], "rate": "500"})).await;
    t.insert("WebsiteItem", json!({"item": sid(&card_item), "published": true})).await;
    let kind = uid(&kind);
    let (code, account) = buy_card(t, "card-buy-0001").await;
    (shop, kind, code, account)
}

/// Another card of 500, bought and paid for through the store: its code from the mail and its account.
async fn buy_card(t: &T, key: &str) -> (String, Uuid) {
    let giver = format!("{key}@giver.example.com");
    let before = t.count("StoredValueAccount", json!({})).await;
    let bought = place(t, json!([{"item": "gift-card-500", "qty": 1}]), &giver, "fakepay", key).await;
    pay(t, &t.ctx, bought.request.unwrap(), bought.total, &format!("fp_{key}")).await;
    let sent: Vec<_> = opened_mails(t, &giver).await.into_iter().filter(|(s, _)| s.contains("gift card")).collect();
    let code = sent[0].1.split("<strong>").nth(1).and_then(|r| r.split("</strong>").next()).unwrap().to_string();
    assert_eq!(t.count("StoredValueAccount", json!({})).await, before + 1);
    let q = ListQuery { sort: Some("created_at desc".into()), limit: Some(1), ..Default::default() };
    let account = t.k.list(&t.ctx, "StoredValueAccount", &q).await.unwrap().rows[0].clone();
    assert_eq!(dec(&account["balance"]), n("500"));
    (code, uid(&account))
}

/// An order the way 0.8.0 left one a gift card paid part of: invoiced at checkout, the card redeemed
/// against the invoice, and the rest still to pay (`rest` is the request of the rest, made by the caller).
async fn paid_part_the_old_way(t: &T, kind: Uuid, code: &str, placed: &Placed) {
    // The payment for the whole of it, which an earlier release never asked.
    let mgr = payments_manager(t).await;
    t.k.run_action(&mgr, "PaymentIntent", placed.request.unwrap(), "void", json!({})).await.expect("the whole payment goes");
    settle(t).await;
    let made = t.k.run_action(&t.ctx, "SalesOrder", placed.so, "make_sales_invoice", json!({})).await.expect("invoiced");
    let si: Uuid = made["id"].as_str().unwrap().parse().unwrap();
    t.submit("SalesInvoice", si).await;
    let mut tx = t.k.db.tenant_tx(t.ctx.tenant).await.unwrap();
    let out = ferrum_app_erp::stored_value::redeem(&t.k, &t.ctx, &mut tx, kind, code, None, si, None, None, &format!("old-way-{}", placed.so))
        .await
        .expect("redeemed");
    tx.commit().await.unwrap();
    let (amount, pe) = (out["amount"].as_str().unwrap().to_string(), out["payment"].as_str().unwrap().to_string());
    t.sql(&format!(
        "update e_sales_order set ext = ext || jsonb_build_object('commerce_paid_by_card', '{amount}', 'commerce_card_entry', '{pe}') where id = '{}'",
        placed.so
    ))
    .await;
    t.sql(&format!(
        "update e_payment_entry set ext = ext || jsonb_build_object('payments_source_entity', 'SalesOrder', 'payments_source_id', '{}') where id = '{pe}'",
        placed.so
    ))
    .await;
}

#[test]
fn the_rest_after_a_card_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(the_rest_after_a_card()).await.unwrap() });
}

/// A gift card paid part of an order and the rest's payment did not come: the shopper may try again for what
/// is left, and an order the rest of which never arrives cancels, the card getting its value back.
async fn the_rest_after_a_card() {
    let (Shop { t, .. }, kind, code, _) = card_shop("rest-after-card").await;
    let fakepay = gateway(&t, "fakepay").await;
    let card = |a: Uuid| {
        let t = &t;
        async move { t.get("StoredValueAccount", a).await }
    };
    let tt = &t;
    let again = |p: &Placed, email: &str, method: &str| {
        let body = json!({"number": p.number, "email": email, "token": p.token, "payment_method": method});
        async move { tt.call(None, "POST", "/orders/pay", &[], Some(body)).await }
    };

    // ───────────── as 0.8.0 left it: the card paid 500 at checkout, the rest's payment fails, the shopper tries again ─────────────
    let old = place(&t, json!([{"item": "logo-tee", "qty": 1}]), "old@example.com", "fakepay", "rest-old-0001").await;
    assert_eq!(old.total, n("531"));
    paid_part_the_old_way(&t, kind, &code, &old).await;
    let retry = again(&old, "old@example.com", "fakepay").await.expect("the shopper may pay the rest");
    assert_eq!((dec(&retry["payment"]["amount"]), retry["payment"]["status"].clone()), (n("31"), json!("Initiated")), "31 is left: {retry}");
    let request: Uuid = retry["payment"]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(t.get("SalesOrder", old.so).await["commerce_payment_status"], json!("Pending"));
    fail_payment(&t, request).await;
    assert_eq!(t.get("SalesOrder", old.so).await["commerce_payment_status"], json!("Failed"), "a card's part is not the order paid");
    let retry = again(&old, "old@example.com", "fakepay").await.expect("and again");
    assert_eq!(dec(&retry["payment"]["amount"]), n("31"));
    pay(&t, &t.ctx, retry["payment"]["id"].as_str().unwrap().parse().unwrap(), n("31"), "fp_old_rest").await;
    assert_eq!(t.get("SalesOrder", old.so).await["commerce_payment_status"], json!("Paid"));
    let done = again(&old, "old@example.com", "fakepay").await;
    assert!(matches!(done, Err(Error::Invalid(ref m)) if m.contains("already paid")), "nothing is left to pay: {done:?}");
    let invoice = t.find_one("SalesInvoice", json!({"items.sales_order": old.so.to_string(), "is_return": false})).await;
    assert_eq!(dec(&invoice["outstanding_amount"]), n("0"));

    // ───────────── the rest never arrives, as 0.8.0 left it: the upkeep cancels, the card has its value back ─────────────
    let (code, new) = buy_card(&t, "card-buy-0002").await;
    let account = new;
    let lost = place(&t, json!([{"item": "logo-tee", "qty": 1}]), "lost@example.com", "fakepay", "rest-lost-0001").await;
    paid_part_the_old_way(&t, kind, &code, &lost).await;
    assert_eq!(dec(&card(account).await["balance"]), n("0"));
    let rest = again(&lost, "lost@example.com", "fakepay").await.expect("asked for the rest");
    let rest_request: Uuid = rest["payment"]["id"].as_str().unwrap().parse().unwrap();
    expire_payment(&t, rest_request).await;
    ferrum_app_commerce::maintenance(&t.k, t.ctx.tenant).await.expect("upkeep");
    assert_eq!(t.get("PaymentIntent", rest_request).await["status"], json!("Expired"));
    let so = t.get("SalesOrder", lost.so).await;
    assert_eq!((so["docstatus"].clone(), so["commerce_payment_status"].clone()), (json!(2), json!("Refunded")), "cancelled by the upkeep");
    assert_eq!(dec(&card(account).await["balance"]), n("500"), "the card has what it paid back");
    assert_eq!(t.count("SalesInvoice", json!({"items.sales_order": lost.so.to_string(), "docstatus": 1})).await, 0);

    // ───────────── held, and the rest fails: the shopper tries again for what is left ─────────────
    let (cart, _) = t.new_cart(None, json!([{"item": "logo-tee", "qty": 1}])).await;
    t.cart_ok(&cart, "PUT", "/cart/details", Some(details("held2@example.com", "Held", "IN"))).await;
    let done = t
        .checkout(None, &cart, "rest-held-0002", json!({"payment_method": "fakepay", "accept_terms": true, "gift_card": {"code": code}}))
        .await
        .expect("checkout");
    let number = done["order"]["number"].as_str().unwrap().to_string();
    let token = done["order_token"].as_str().unwrap().to_string();
    let first: Uuid = done["payment"]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(dec(&card(account).await["held"]), n("500"));
    // What the card did, on the answer to checkout and on the order: what it holds, until when, what it has left; never its code.
    let card_says = &done["order"]["gift_card"];
    assert_eq!((dec(&card_says["held"]), dec(&card_says["paid"]), dec(&card_says["balance_left"])), (n("500"), n("0"), n("0")), "{card_says}");
    assert!(card_says["held_until"].is_string(), "{card_says}");
    assert!(!done.to_string().contains(&code), "the code is nowhere in the answer");
    fail_payment(&t, first).await;
    let body = json!({"number": number, "email": "held2@example.com", "token": token, "payment_method": "fakepay"});
    let retry = t.ok(None, "POST", "/orders/pay", &[], Some(body)).await;
    assert_eq!(dec(&retry["payment"]["amount"]), n("31"), "the card still holds its part: {retry}");
    pay(&t, &t.ctx, retry["payment"]["id"].as_str().unwrap().parse().unwrap(), n("31"), "fp_held_rest").await;
    assert_eq!(dec(&card(account).await["balance"]), n("0"), "paid: the invoice took the card's value");
    let order = t.ok(None, "POST", "/orders/lookup", &[], Some(json!({"number": number, "email": "held2@example.com", "token": token}))).await["order"].clone();
    let card_says = &order["gift_card"];
    assert_eq!(
        (dec(&card_says["paid"]), dec(&card_says["held"]), dec(&card_says["balance_left"]), card_says["held_until"].clone()),
        (n("500"), n("0"), n("0"), Value::Null),
        "{card_says}"
    );
    // Paid two ways: the form's cancellation asks for one payment's refund, so it points at the order's own, which asks for each.
    let reason = t.find_one("ReturnReason", json!({"reason": "Changed their mind"})).await;
    let so_held = uid(&t.find_one("SalesOrder", json!({"number": number})).await);
    let old_path = t.k.insert(&t.ctx, "OrderRefund", obj(json!({"sales_order": so_held.to_string(), "kind": "Cancellation", "reason": reason["id"]}))).await;
    assert!(matches!(&old_path, Err(Error::Validation(f)) if f.iter().any(|x| x.field == "kind" && x.message.contains("Cancel Web Order"))), "{old_path:?}");

    // ───────────── held, the rest expires, the store keeps the order: the card is free and the whole is asked ─────────────
    let (code, new) = buy_card(&t, "card-buy-0003").await;
    let account = new;
    let settings = t.find_one("StoreSettings", json!({})).await;
    t.k.update(&t.ctx, "StoreSettings", uid(&settings), obj(json!({"cancel_unpaid_orders": false})), None).await.unwrap();
    let (cart, _) = t.new_cart(None, json!([{"item": "logo-tee", "qty": 1}])).await;
    t.cart_ok(&cart, "PUT", "/cart/details", Some(details("kept@example.com", "Kept", "IN"))).await;
    let done = t
        .checkout(None, &cart, "rest-kept-0001", json!({"payment_method": "fakepay", "accept_terms": true, "gift_card": {"code": code}}))
        .await
        .expect("checkout");
    let request: Uuid = done["payment"]["id"].as_str().unwrap().parse().unwrap();
    expire_payment(&t, request).await;
    ferrum_app_commerce::maintenance(&t.k, t.ctx.tenant).await.expect("upkeep");
    assert_eq!(dec(&card(account).await["held"]), n("0"), "let go");
    let body = json!({"number": done["order"]["number"], "email": "kept@example.com", "token": done["order_token"], "payment_method": "fakepay"});
    let retry = t.ok(None, "POST", "/orders/pay", &[], Some(body)).await;
    assert_eq!(dec(&retry["payment"]["amount"]), n("531"), "the card holds nothing now: all of it is asked");
}

#[test]
fn change_preview_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(change_preview()).await.unwrap() });
}

/// What the desk is shown before saving a change is what saving does: the lines as priced (delivery again for
/// the value, weight and place), the difference and where it goes. Nothing is written by asking.
async fn change_preview() {
    let Shop { t, cid, .. } = small_shop("change-preview").await;
    let fakepay = gateway(&t, "fakepay").await;
    // Delivery by order value in Karnataka (free from 500), a flat charge in Maharashtra.
    let rule = t.find_one("ShippingRule", json!({"label": "Standard"})).await;
    t.k.update(
        &t.ctx,
        "ShippingRule",
        uid(&rule),
        obj(json!({"basis": "Order Amount", "bands": [{"from_value": "0", "to_value": "500", "amount": "60"}, {"from_value": "500", "to_value": "0", "amount": "0"}],
                   "regions": [{"region": "Karnataka"}]})),
        None,
    )
    .await
    .expect("rule");
    t.insert(
        "ShippingRule",
        json!({"label": "Western", "basis": "Fixed", "amount": "120", "countries": [{"country_code": "IN"}], "regions": [{"region": "Maharashtra"}]}),
    )
    .await;
    let _ = cid;
    let preview = |so: Uuid, mut body: Value| {
        let t = &t;
        async move {
            body["sales_order"] = json!(so.to_string());
            t.call(Some(&t.ctx), "POST", "/desk/change-preview", &[], Some(body)).await
        }
    };
    let save = |so: Uuid, body: Value| {
        let t = &t;
        async move { t.k.run_action(&t.ctx, "SalesOrder", so, "web_update_items", body).await.map_err(|e| format!("{e:?}")) }
    };
    // The same answer either way, but for the ids of what saving makes.
    let same = |seen: &Value, done: &Value| {
        let (mut a, mut b) = (seen.clone(), done.clone());
        for v in [&mut a, &mut b] {
            for k in ["payment", "refund", "preview"] {
                v.as_object_mut().unwrap().remove(k);
            }
            // A line the change adds is given its id when it is saved.
            for l in v["lines"].as_array_mut().unwrap() {
                l.as_object_mut().unwrap().remove("id");
            }
        }
        assert_eq!(a, b, "the preview and the save say the same");
    };
    let untouched = |so: Uuid, grand: Decimal, requests: usize| {
        let t = &t;
        async move {
            assert_eq!(dec(&t.get("SalesOrder", so).await["rounded_total"]), grand, "asking changed nothing on the order");
            assert_eq!(t.count("PaymentIntent", json!({"source_id": so.to_string()})).await, requests, "and made no request");
            assert_eq!(t.count("OrderRefund", json!({"sales_order": so.to_string()})).await, 0, "or refund");
        }
    };

    // ───────────── unpaid: two mugs ship free; one does not, and the request for the new total replaces the old ─────────────
    let a = place(&t, json!([{"item": "blue-mug", "qty": 2}]), "prev-a@example.com", "fakepay", "prev-a-0001").await;
    assert_eq!(a.total, n("590"), "500 at 18%, delivery free");
    let mails_before = mails(&t, "prev-a@example.com").await.len();
    let cut = json!({"changes": [{"line": 1, "qty": "1"}]});
    let seen = preview(a.so, cut.clone()).await.expect("previewed");
    untouched(a.so, a.total, 1).await;
    assert_eq!(mails(&t, "prev-a@example.com").await.len(), mails_before, "the shopper was told nothing");
    assert_eq!(
        (dec(&seen["total"]), dec(&seen["difference"]), seen["preview"].clone()),
        (n("365.8"), n("-224.2"), json!(true)),
        "(250 + 60 of delivery) at 18%: {seen}"
    );
    assert_eq!(seen["settlement"]["kind"], json!("charge"));
    assert_eq!(
        (dec(&seen["settlement"]["amount"]), seen["settlement"]["gateway"].clone(), seen["settlement"]["replaces_open_request"].clone()),
        (n("365.8"), json!("fakepay"), json!(true))
    );
    let delivery: Vec<_> = seen["lines"].as_array().unwrap().iter().filter(|l| l["delivery"] == json!(true)).collect();
    assert_eq!((delivery.len(), dec(&delivery[0]["amount"])), (1, n("60")), "delivery is priced again, a line that was not there");
    let done = save(a.so, cut).await.expect("saved");
    same(&seen, &done);
    let so = t.get("SalesOrder", a.so).await;
    assert_eq!(dec(&so["rounded_total"]), n("365.8"));
    assert_eq!(so["items"].as_array().unwrap().len(), 2);
    let request = uid(&t.find_one("PaymentIntent", json!({"source_id": a.so.to_string(), "status": "Open"})).await);
    assert_eq!(dec(&t.get("PaymentIntent", request).await["amount"]), n("365.8"));
    pay(&t, &t.ctx, request, n("365.8"), "fp_prev_a").await;

    // ───────────── paid, then to Maharashtra: another method, 120, the difference asked for through the card ─────────────
    let west = json!({"address": {"line1": "5 Marine Drive", "city": "Mumbai", "state": "Maharashtra", "postal_code": "400001", "country": "IN"}});
    let seen = preview(a.so, west.clone()).await.expect("previewed");
    untouched(a.so, n("365.8"), 2).await;
    assert_eq!((dec(&seen["total"]), dec(&seen["difference"])), (n("436.6"), n("70.8")), "(250 + 120) at 18%: {seen}");
    assert_eq!(
        (seen["settlement"]["kind"].clone(), seen["settlement"]["replaces_open_request"].clone(), dec(&seen["settlement"]["amount"])),
        (json!("charge"), json!(false), n("70.8"))
    );
    let done = save(a.so, west).await.expect("saved");
    same(&seen, &done);
    let so = t.get("SalesOrder", a.so).await;
    assert_eq!(so["commerce_shipping_rule"], json!(sid(&t.find_one("ShippingRule", json!({"label": "Western"})).await)));

    // ───────────── paid, then less: sent back to where it was paid ─────────────
    let b = place(&t, json!([{"item": "blue-mug", "qty": 1}, {"item": "logo-tee", "qty": 1}]), "prev-b@example.com", "fakepay", "prev-b-0001").await;
    assert_eq!(b.total, n("767"), "(250 + 400) at 18%, delivery free from 500: 650 + 0");
    pay(&t, &t.ctx, b.request.unwrap(), b.total, "fp_prev_b").await;
    let take = json!({"changes": [{"line": 2, "qty": "0"}]});
    let seen = preview(b.so, take.clone()).await.expect("previewed");
    untouched(b.so, b.total, 1).await;
    assert_eq!(seen["settlement"]["kind"], json!("refund"));
    assert_eq!((seen["settlement"]["gateway"].clone(), dec(&seen["settlement"]["amount"])), (json!("fakepay"), dec(&seen["difference"]).abs()));
    let done = save(b.so, take).await.expect("saved");
    same(&seen, &done);
    let refund = t.find_one("OrderRefund", json!({"sales_order": b.so.to_string(), "kind": "Adjustment"})).await;
    assert_eq!((dec(&refund["amount"]), refund["gateway"].clone()), (dec(&seen["settlement"]["amount"]), json!("fakepay")));
    t.k.run_action(&fakepay, "OrderRefund", uid(&refund), "refund_done", json!({"refund_reference": "re_prev"})).await.expect("sent back");

    // ───────────── what the save refuses, the preview refuses; and only the desk asks ─────────────
    let refused = preview(a.so, json!({"changes": [{"line": 1, "qty": "-1"}]})).await;
    assert!(matches!(refused, Err(Error::Validation(_))), "a change the save refuses, the preview refuses: {refused:?}");
    untouched(a.so, dec(&t.get("SalesOrder", a.so).await["rounded_total"]), 3).await;
    let far = preview(a.so, json!({"address": {"line1": "1 Rue", "city": "Goa", "state": "Goa", "postal_code": "403001", "country": "IN"}})).await;
    assert!(matches!(far, Err(Error::Validation(ref f)) if f[0].field == "address"), "no method of the store reaches Goa: {far:?}");
    // Only the desk asks.
    let shopper =
        t.k.load_ctx(t.ctx.tenant, t.k.create_user(&t.ctx, "nobody@shop.test", "Nobody", None, &[], false).await.unwrap(), None, "nobody".into())
            .await
            .unwrap();
    assert!(t.call(Some(&shopper), "POST", "/desk/change-preview", &[], Some(json!({"sales_order": a.so.to_string(), "changes": "[]"}))).await.is_err());
    assert!(t.call(None, "POST", "/desk/change-preview", &[], Some(json!({"sales_order": a.so.to_string()}))).await.is_err());
}

#[test]
fn desk_pieces_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(desk_pieces()).await.unwrap() });
}

/// The desk sends a shopper mail again (counted, limited, never one with a secret), and a store with no returns
/// has a link that lives as long as its cancellation window.
async fn desk_pieces() {
    let slug = "desk-pieces";
    let Shop { t, .. } = shop_with(slug, &["commerce"]).await;
    let settings = uid(&t.find_one("StoreSettings", json!({})).await);
    let a = place(&t, json!([{"item": "blue-mug", "qty": 1}]), "resend@example.com", "fakepay", "resend-a-0001").await;
    let again = |so: Uuid, mail: &'static str| {
        let t = &t;
        async move { t.k.run_action(&t.ctx, "SalesOrder", so, "web_resend_mail", json!({"mail": mail})).await }
    };
    assert!(again(a.so, "Shipped").await.is_err(), "nothing has shipped");
    assert!(again(a.so, "Payment Received").await.is_err(), "nothing was paid");
    pay(&t, &t.ctx, a.request.unwrap(), a.total, "fp_resend_a").await;
    t.k.run_action(&t.ctx, "SalesOrder", a.so, "web_ship", json!({"carrier": "Fast Couriers", "tracking_number": "FC123", "notify": "Yes"}))
        .await
        .expect("shipped");
    let count = |subject: &'static str| {
        let t = &t;
        async move { mails(t, "resend@example.com").await.iter().filter(|m| m.0.contains(subject)).count() }
    };
    assert_eq!((count("has shipped").await, count("Payment received").await), (1, 1));
    let out = again(a.so, "Shipped").await.expect("sent again");
    assert_eq!((out["sent"].clone(), out["resent"].clone(), out["left_today"].clone()), (json!(true), json!("1"), json!(1)), "{out}");
    let all = mails(&t, "resend@example.com").await;
    let shipped: Vec<_> = all.iter().filter(|m| m.0.contains("has shipped")).collect();
    assert!(shipped.len() == 2 && shipped[1].1.contains("FC123") && shipped[1].1.contains("Blue Mug"), "{shipped:?}");
    again(a.so, "Payment Received").await.expect("the payment, again");
    assert_eq!(count("Payment received").await, 2);
    again(a.so, "Shipped").await.expect("a third time is the limit, the first among them");
    let refused = again(a.so, "Shipped").await.unwrap_err().to_string();
    assert!(refused.contains("limit is 3"), "{refused}");
    assert_eq!(dec(&t.get("SalesOrder", a.so).await["commerce_mails_resent"]), n("3"), "counted on the order");
    for secret in ["Gift Card Issued", "Order Placed", "Store Credit Issued", "Cancelled"] {
        let e = again(a.so, secret).await.unwrap_err().to_string();
        assert!(e.contains("secret value"), "{secret}: {e}");
    }
    t.k.update(&t.ctx, "StoreSettings", settings, obj(json!({"resend_per_day": 4})), None).await.unwrap();
    again(a.so, "Shipped").await.expect("the limit is the store's");

    // ───────────── no returns: the link lives as long as the cancellation window ─────────────
    t.k.update(&t.ctx, "StoreSettings", settings, obj(json!({"return_window_days": 0})), None).await.unwrap();
    let b = place(&t, json!([{"item": "blue-mug", "qty": 1}]), "window@example.com", "fakepay", "resend-b-0001").await;
    let ends: chrono::DateTime<chrono::Utc> = {
        let mut tx = t.k.db.tenant_tx(t.ctx.tenant).await.unwrap();
        let at = sqlx::query_scalar("select expires_at from action_link where tenant_id = $1 and record_id = $2")
            .bind(t.ctx.tenant)
            .bind(b.so)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        at
    };
    assert!(ends < chrono::Utc::now() + chrono::Duration::days(3), "{ends}");
    let link = manage_token(&t, "window@example.com", 0).await;
    let page = t.k.link_page(slug, &link).await.unwrap().expect("a page");
    assert_eq!(page.actions.iter().map(|a| a.0.clone()).collect::<Vec<_>>(), ["web_shopper_cancel"], "only what the store allows is offered");
}

/// A storefront page as a visitor's browser asks for it: with what the browser says it speaks.
async fn page_in(t: &T, path: &str, query: &[(&str, &str)], accept: Option<&str>) -> (u16, Vec<(String, String)>, String) {
    let mut headers = Map::new();
    headers.insert("x-ferrum-site-api".into(), json!("/api/site/words/commerce"));
    headers.insert("x-ferrum-site-origin".into(), json!("https://shop.example.com"));
    if let Some(a) = accept {
        headers.insert("accept-language".into(), json!(a));
    }
    let req = SiteRequest {
        tenant: t.ctx.tenant,
        user: None,
        method: "GET".into(),
        path: format!("/_site{path}"),
        query: query.iter().map(|(k, v)| (k.to_string(), json!(v))).collect(),
        headers,
        body: vec![],
        client_ip: "203.0.113.7".into(),
    };
    let r = t.site.handle(&t.k, req).await.unwrap_or_else(|e| panic!("GET {path}: {e:?}"));
    (r.status, r.headers, String::from_utf8(r.body).unwrap())
}

/// The words a page carries, as the script reads them, and the language it says it is in.
fn words_of(html: &str) -> (String, String, Map<String, Value>) {
    let lang = html.split("<html lang=\"").nth(1).and_then(|r| r.split('"').next()).unwrap().to_string();
    let dir = html.split("dir=\"").nth(1).and_then(|r| r.split('"').next()).unwrap().to_string();
    let json = html
        .split("<script type=\"application/json\" id=\"store-words\">")
        .nth(1)
        .and_then(|r| r.split("</script>").next())
        .expect("the words are in the page");
    (lang, dir, serde_json::from_str::<Value>(json).unwrap().as_object().cloned().unwrap())
}

#[test]
fn storefront_words_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(storefront_words()).await.unwrap() });
}

/// Every page carries the words of one language, chosen by the store's languages and the visitor's preference,
/// from the app's English and a workspace's own words, English under every word a language lacks.
async fn storefront_words() {
    let Shop { t, .. } = small_shop("words").await;
    let settings = uid(&t.find_one("StoreSettings", json!({})).await);

    // ───────────── English, as it ships ─────────────
    let (status, headers, html) = page_in(&t, "/cart", &[], Some("hi-IN,hi;q=0.9")).await;
    let (lang, dir, en) = words_of(&html);
    assert_eq!((status, lang.as_str(), dir.as_str()), (200, "en", "ltr"), "the store offers English only");
    assert_eq!(en["cart.empty"], json!("Your cart is empty"));
    assert!(headers.iter().any(|(k, v)| k == "vary" && v == "accept-language"), "{headers:?}");

    // ───────────── a language the workspace writes ─────────────
    t.k.update(&t.ctx, "StoreSettings", settings, obj(json!({"store_languages": "en, hi, ar"})), None).await.unwrap();
    t.insert(
        "StorefrontWords",
        json!({"language": "HI", "words": {"cart.empty": "आपकी टोकरी खाली है", "cart.count_aria": "{n} आपकी टोकरी में", "cart.start": "</script><i>x</i>"}}),
    )
    .await;
    t.insert("StorefrontWords", json!({"language": "ar", "words": {"cart.empty": "سلتك فارغة"}})).await;
    let hindi = page_in(&t, "/cart", &[], Some("hi-IN,hi;q=0.9,en;q=0.5")).await.2;
    assert!(!hindi.contains("</script><i>"), "a word cannot end the script it is in");
    let (lang, dir, hi) = words_of(&hindi);
    assert_eq!(hi["cart.start"], json!("</script><i>x</i>"), "and reaches the script as written");
    assert_eq!((lang.as_str(), dir.as_str()), ("hi", "ltr"), "hi-IN is hi for a store that offers hi");
    assert_eq!(hi["cart.empty"], json!("आपकी टोकरी खाली है"));
    assert_eq!(hi["cart.checkout"], json!("Checkout"), "a word it lacks is the English one");
    assert_eq!(hi.len(), en.len(), "every word is there");
    let (lang, dir, _) = words_of(&page_in(&t, "/cart", &[("lang", "ar")], Some("hi")).await.2);
    assert_eq!((lang.as_str(), dir.as_str()), ("ar", "rtl"), "the visitor's own choice comes before the browser's, and Arabic reads right to left");
    let (lang, _, _) = words_of(&page_in(&t, "/", &[], Some("fr;q=1, de;q=0.8")).await.2);
    assert_eq!(lang, "en", "a language the store does not offer: its default");
    let (lang, _, _) = words_of(&page_in(&t, "/", &[], None).await.2);
    assert_eq!(lang, "en");

    // ───────────── the workspace changes the English too ─────────────
    t.insert("StorefrontWords", json!({"language": "en", "words": {"cart.checkout": "Pay now"}})).await;
    let (_, _, en2) = words_of(&page_in(&t, "/cart", &[], None).await.2);
    assert_eq!((en2["cart.checkout"].clone(), en2["cart.empty"].clone()), (json!("Pay now"), json!("Your cart is empty")));
    let (_, _, hi2) = words_of(&page_in(&t, "/cart", &[], Some("hi")).await.2);
    assert_eq!(hi2["cart.checkout"], json!("Checkout"), "one language's words are not another's");
    // Offered languages are the settings': one the store does not list is not served though it has words.
    t.insert("StorefrontWords", json!({"language": "ta", "words": {"cart.empty": "காலி"}})).await;
    assert_eq!(words_of(&page_in(&t, "/", &[("lang", "ta")], None).await.2).0, "en");

    // ───────────── what is refused ─────────────
    let typo = t.k.insert(&t.ctx, "StorefrontWords", obj(json!({"language": "de", "words": {"cart.emtpy": "Leer"}}))).await;
    assert!(matches!(&typo, Err(Error::Validation(f)) if f.iter().any(|x| x.field == "words" && x.message.contains("cart.emtpy"))), "{typo:?}");
    let place = t.k.insert(&t.ctx, "StorefrontWords", obj(json!({"language": "de", "words": {"cart.count_aria": "{count} im Warenkorb"}}))).await;
    assert!(matches!(&place, Err(Error::Validation(f)) if f.iter().any(|x| x.message.contains("{count}"))), "{place:?}");
    let code = t.k.insert(&t.ctx, "StorefrontWords", obj(json!({"language": "en_US", "words": {}}))).await;
    assert!(matches!(&code, Err(Error::Validation(f)) if f.iter().any(|x| x.field == "language")), "{code:?}");
    let twice = t.k.insert(&t.ctx, "StorefrontWords", obj(json!({"language": "hi", "words": {}}))).await;
    assert!(twice.is_err(), "one record a language");
}

// ───────────── four companies whose warehouses share names (browser walk 2, fault 1) ─────────────

#[test]
fn store_settings_in_a_workspace_of_four_companies() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(four_companies()).await.unwrap() });
}

async fn four_companies() {
    let k = fresh_kernel().await;
    let tenant = k
        .create_tenant(NewTenant {
            slug: "four".into(),
            name: "Four".into(),
            admin_email: "admin@four.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["payments".into(), "commerce".into()],
            settings: None,
        })
        .await
        .expect("tenant");
    let login = |k: Arc<Kernel>| async move {
        let session = k.login("four", "admin@four.test", "Correct-Horse-9").await.expect("login");
        k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx")
    };
    let site = k.hooks.site("commerce").cloned().expect("storefront registered");
    let mut t = T { k: k.clone(), ctx: login(k.clone()).await, site };

    // The field offers no one else's records and, with one company in the workspace, fills itself in.
    let schema = t.k.registry.schema(tenant).await.unwrap();
    let meta = schema.entity("StoreSettings").expect("StoreSettings").clone();
    let field = |name: &str| meta.def.fields.iter().find(|f| f.name == name).unwrap_or_else(|| panic!("StoreSettings.{name}")).clone();
    assert_eq!(field("company").default_expr.as_deref(), Some("user.default_company"));
    let from_company = json!({"from": "company"});
    assert_eq!(field("fulfilment_warehouse").link_filters.unwrap().get("company"), Some(&from_company));
    let table = schema.entity("StoreWarehouse").expect("StoreWarehouse").clone();
    let row = table.def.fields.iter().find(|f| f.name == "warehouse").unwrap();
    assert_eq!(row.link_filters.clone().unwrap().get("company"), Some(&json!({"from": "parent.company"})));
    let inr = t.find_one("Currency", json!({"code": "INR"})).await;
    assert_eq!(t.count("Company", json!({})).await, 0, "a new workspace has no company");
    let first = t.insert("Company", json!({"company_name": "Walk Co One", "abbr": "W1", "default_currency": inr["id"]})).await;
    k.invalidate_tenant_users(tenant); // a person's context is kept for half a minute
    t.ctx = login(k.clone()).await;
    assert_eq!(t.ctx.default_company, Some(uid(&first)), "one company: it is the default of Store Settings");

    let mut companies = vec![first];
    for (name, abbr) in [("Walk Co Two", "W2"), ("Walk Co Three", "W3"), ("Walk Co Four", "W4")] {
        companies.push(t.insert("Company", json!({"company_name": name, "abbr": abbr, "default_currency": inr["id"]})).await);
    }
    // Every company has its own "Stores": the names alone cannot tell them apart.
    assert_eq!(t.count("Warehouse", json!({"warehouse_name": "Stores"})).await, 4);
    let mut stores = vec![];
    for c in &companies {
        stores.push(t.find_one("Warehouse", json!({"warehouse_name": "Stores", "company": c["id"]})).await);
    }
    let selling = t.find_one("PriceList", json!({"price_list_name": "Standard Selling"})).await;
    let settings = |company: &Doc, fulfilment: &Doc, listed: &Doc| {
        json!({"store_name": "Shop", "company": company["id"], "currency": inr["id"], "price_list": selling["id"],
               "warehouses": [{"warehouse": listed["id"]}], "fulfilment_warehouse": fulfilment["id"]})
    };

    // The warehouses of another company are refused, by field, with the record and both companies named.
    let wrong = t.k.insert(&t.ctx, "StoreSettings", obj(settings(&companies[1], &stores[0], &stores[1]))).await;
    let m = field_error(&wrong.map(|d| json!(d)), "fulfilment_warehouse");
    assert_eq!(m, "Warehouse Stores belongs to Walk Co One; this record is for Walk Co Two");
    let wrong = t.k.insert(&t.ctx, "StoreSettings", obj(settings(&companies[1], &stores[1], &stores[3]))).await;
    match wrong {
        Err(Error::Validation(f)) => {
            let row = f.iter().find(|x| x.field == "warehouse").unwrap_or_else(|| panic!("{f:?}"));
            assert_eq!(
                (row.message.as_str(), row.row.as_ref().map(|r| r.0.as_str())),
                ("Warehouse Stores belongs to Walk Co Four; this line is for Walk Co Two", Some("warehouses"))
            );
        }
        other => panic!("another company's warehouse in the table was accepted: {other:?}"),
    }

    // Following the form with the chosen company's own warehouses saves.
    let ok = t.insert("StoreSettings", settings(&companies[1], &stores[1], &stores[1])).await;
    assert_eq!(ok["fulfilment_warehouse"], stores[1]["id"]);
}

#[test]
fn order_links_from_the_vault_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(order_links_from_the_vault()).await.unwrap() });
}

/// An order's token is signed with a key derived from Commerce's own key in the vault (src/keys.rs) and names the version
/// it came from. A new version signs from then on, and what the version before signed keeps opening its order; a token
/// that names no version is refused like any other malformed one, on every route that takes one.
async fn order_links_from_the_vault() {
    let Shop { t, tenant, .. } = small_shop("vault").await;
    let track = |number: String, token: String| {
        let t = &t;
        async move { t.call(None, "POST", "/orders/track", &[], Some(json!({"number": number, "token": token}))).await }
    };
    // What checkout signs names the version of Commerce's key, and opens the order.
    let a = place(&t, json!([{"item": "blue-mug", "qty": 1}]), GUEST, "Cash on Delivery", "vault-a-0001").await;
    assert!(a.token.starts_with("v1."), "{}", a.token);
    track(a.number.clone(), a.token.clone()).await.expect("its link opens it");
    let request = a.request.expect("a payment request");
    t.ok(None, "GET", &format!("/payment-requests/{request}"), &[("x-order-token", a.token.as_str())], None).await;
    // The same MAC without its version is refused, as anything malformed is: the link, the lookup and the payment request.
    let bare = a.token.strip_prefix("v1.").unwrap().to_string();
    let refused = [
        track(a.number.clone(), bare.clone()).await,
        t.call(None, "POST", "/orders/lookup", &[], Some(json!({"number": a.number, "email": GUEST, "token": bare}))).await,
        t.call(None, "GET", &format!("/payment-requests/{request}"), &[("x-order-token", bare.as_str())], None).await,
    ];
    for r in refused {
        assert!(matches!(r, Err(Error::NotFound(_))), "a token without its version: {r:?}");
    }
    // A new version of Commerce's key signs from then on, and what the version before signed still opens its order.
    assert_eq!(t.k.rotate_owner_key(ferrum_kernel::vault::Scope::Workspace(tenant), "commerce").await.expect("a new version"), 2);
    let b = place(&t, json!([{"item": "blue-mug", "qty": 1}]), GUEST, "Cash on Delivery", "vault-b-0001").await;
    assert!(b.token.starts_with("v2."), "{}", b.token);
    track(b.number.clone(), b.token.clone()).await.expect("the new version's token opens its order");
    track(a.number.clone(), a.token.clone()).await.expect("signed by the version before, still open");
    assert!(track(b.number.clone(), a.token.clone()).await.is_err(), "another order's token");
    // A sandbox of this workspace (a copy under another id, marked as the platform marks one) has keys of its own: the
    // live workspace's link opens nothing there.
    let copy =
        t.k.create_tenant(NewTenant {
            slug: "vault-try".into(),
            name: "Sandbox".into(),
            admin_email: "admin@shop.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["payments".into(), "commerce".into()],
            settings: None,
        })
        .await
        .expect("a workspace for the copy");
    {
        let mut tx = t.k.db.system_tx().await.unwrap();
        for q in [
            "alter table tenant disable trigger tenant_sandbox_kept",
            "update tenant set sandbox_of = $1, sandbox_from = 'here', sandbox_until = current_date + 30 where id = $2",
            "alter table tenant enable trigger tenant_sandbox_kept",
        ] {
            sqlx::query(q).bind(tenant).bind(copy).execute(&mut *tx).await.unwrap();
        }
        tx.commit().await.unwrap();
    }
    let body = json!({"number": a.number, "token": a.token}).to_string().into_bytes();
    let req = SiteRequest {
        tenant: copy,
        user: None,
        method: "POST".into(),
        path: "/orders/track".into(),
        query: Map::new(),
        headers: Map::new(),
        body,
        client_ip: "127.0.0.1".into(),
    };
    assert!(t.site.handle(&t.k, req).await.is_err(), "the live workspace's link opens nothing in the copy");

    // ── a replica whose vault is closed: Commerce refuses to sign or check, plainly, and signs nothing else ──
    let db = Db::connect(DbConfig { url: db_url(), max_connections: 8, ..Default::default() }).await.expect("connect");
    let closed = kernel(db).await;
    let ctx = closed.load_ctx(tenant, t.ctx.user, None, "it".into()).await.unwrap();
    let t = T { k: closed.clone(), ctx, site: closed.hooks.site("commerce").cloned().unwrap() };
    let (cart, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
    t.cart_ok(&cart, "PUT", "/cart/details", Some(details(GUEST, "Asha Rao", "IN"))).await;
    let refusals = [
        t.checkout(None, &cart, "vault-d-0001", json!({"payment_method": "Cash on Delivery", "accept_terms": true})).await.expect_err("no token"),
        t.call(None, "POST", "/orders/track", &[], Some(json!({"number": a.number, "token": a.token}))).await.expect_err("no check"),
    ];
    for e in refusals {
        assert_eq!(e.code(), "unavailable", "{e}");
        assert_eq!(e.to_string(), "Commerce cannot sign or check order links right now: its keys are unavailable", "plain");
    }
}

// ───────────────────────────── a store selling in another currency than its company's ─────────────────────────────

/// The small shop selling in dollars for its company, which keeps rupees: 84.5 rupees a dollar since long
/// ago, and no delivery charge.
async fn dollar_shop(slug: &str) -> Shop {
    let shop = small_shop(slug).await;
    let t = &shop.t;
    let (inr, usd) = (t.find_one("Currency", json!({"code": "INR"})).await, t.find_one("Currency", json!({"code": "USD"})).await);
    t.insert("ExchangeRate", json!({"from_currency": usd["id"], "to_currency": inr["id"], "rate": "84.5", "valid_from": "2000-01-01"})).await;
    let settings = t.find_one("StoreSettings", json!({})).await;
    // Payments takes dollars on dollar accounts.
    let pk = payments_for(t, shop.cid, "USD").await;
    let methods = json!([{"gateway": "fakepay", "label": "Card", "expiry_minutes": 30, "pay_account": pk.card},
                         {"gateway": "Cash on Delivery", "label": "Cash on delivery", "expiry_minutes": 0, "pay_account": pk.bank}]);
    t.k.update(&t.ctx, "StoreSettings", uid(&settings), obj(json!({"currency": usd["id"], "payment_methods": methods})), None)
        .await
        .expect("a store in dollars");
    let rule = t.find_one("ShippingRule", json!({})).await;
    t.k.update(&t.ctx, "ShippingRule", uid(&rule), obj(json!({"enabled": false})), None).await.expect("no delivery charge");
    shop
}

/// What a customer owes in the company's currency: by the ledger, on its open items' account, and by what
/// its open items have left.
async fn receivable(t: &T, customer: &Value) -> (Decimal, Decimal) {
    let customer: Uuid = customer.as_str().unwrap().parse().unwrap();
    let mut tx = t.k.db.tenant_tx(t.ctx.tenant).await.unwrap();
    let both = sqlx::query_as(
        "select (select coalesce(sum(debit - credit), 0) from journal_line where tenant_id = $1 and customer_id = $2 \
                 and account_id in (select account_id from open_item where tenant_id = $1 and customer_id = $2)), \
                (select coalesce(sum(base_outstanding), 0) from open_item where tenant_id = $1 and customer_id = $2)",
    )
    .bind(t.ctx.tenant)
    .bind(customer)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    both
}

/// The ledger's balance (debit less credit) on the company's account of that name.
async fn balance(t: &T, account: &str) -> Decimal {
    let mut tx = t.k.db.tenant_tx(t.ctx.tenant).await.unwrap();
    let v = sqlx::query_scalar(
        "select coalesce(sum(l.debit - l.credit), 0) from journal_line l join e_account a on a.tenant_id = l.tenant_id and a.id = l.account_id \
         where l.tenant_id = $1 and a.account_name = $2",
    )
    .bind(t.ctx.tenant)
    .bind(account)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    v
}

#[test]
fn advances_in_another_currency_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(advances_in_another_currency()).await.unwrap() });
}

/// A web order in dollars is paid first, an advance at the payment's rate, and invoiced when it ships, at
/// the order's rate. The advance settles the invoice, each giving up its own rupees, and what the two
/// differ by (the invoice's base rounded part by part, or the two rates) is an exchange difference: what
/// the ledger holds against the customer is what the open items say.
async fn advances_in_another_currency() {
    let Shop { t, .. } = dollar_shop("dollars").await;
    let fakepay = gateway(&t, "fakepay").await;
    let pay_and_ship = |placed: &Placed| {
        let (t, fakepay, request, so, total) = (&t, &fakepay, placed.request.unwrap(), placed.so, placed.total);
        async move {
            pay(t, fakepay, request, total, &format!("pi_{so}")).await;
            let pe = t.find_one("PaymentEntry", json!({"payments_source_id": so.to_string()})).await["id"].clone();
            let shipped = t.k.run_action(&t.ctx, "SalesOrder", so, "web_ship", json!({"notify": "No"})).await.expect("shipped and invoiced");
            let si = t.get("SalesInvoice", shipped["sales_invoice"]["id"].as_str().unwrap().parse().unwrap()).await;
            (si, pe.as_str().unwrap().parse::<Uuid>().unwrap())
        }
    };
    let losses = balance(&t, "Exchange Gain or Loss").await;

    // A tee: 400 rupees are 4.73 dollars, and 0.85 VAT makes 5.58. The invoice is booked part by part, 399.69
    // and 71.83 rupees: 471.52. Paid at the same rate, the 5.58 dollars are 471.51: a cent short.
    let a = place(&t, json!([{"item": "logo-tee", "qty": 1}]), "same-rate@example.com", "fakepay", "usd-same-0001").await;
    assert_eq!(a.total, n("5.58"));
    let (si, _) = pay_and_ship(&a).await;
    assert_eq!((dec(&si["base_rounded_total"]), dec(&si["outstanding_amount"]), si["status"].clone()), (n("471.52"), Decimal::ZERO, json!("Paid")));
    assert_eq!(receivable(&t, &si["customer"]).await, (Decimal::ZERO, Decimal::ZERO), "nothing owed in rupees, by the ledger or the open items");
    assert_eq!(balance(&t, "Exchange Gain or Loss").await - losses, n("0.01"), "the cent is a loss on exchange");

    // Ordered at 84.5, paid once the rate is 85: the advance's 474.30 rupees settle the invoice's 471.52, a gain of 2.78.
    let b = place(&t, json!([{"item": "logo-tee", "qty": 1}]), "later-rate@example.com", "fakepay", "usd-later-0001").await;
    let (inr, usd) = (t.find_one("Currency", json!({"code": "INR"})).await, t.find_one("Currency", json!({"code": "USD"})).await);
    let today = chrono::Utc::now().date_naive().to_string();
    t.insert("ExchangeRate", json!({"from_currency": usd["id"], "to_currency": inr["id"], "rate": "85", "valid_from": today})).await;
    let (si, pe) = pay_and_ship(&b).await;
    assert_eq!(dec(&t.get("PaymentEntry", pe).await["base_paid_amount"]), n("474.30"));
    assert_eq!(
        (dec(&si["conversion_rate"]), dec(&si["outstanding_amount"]), si["status"].clone()),
        (n("84.5"), Decimal::ZERO, json!("Paid")),
        "the advance settles it"
    );
    assert_eq!(receivable(&t, &si["customer"]).await, (Decimal::ZERO, Decimal::ZERO));
    assert_eq!(balance(&t, "Exchange Gain or Loss").await - losses, n("-2.77"), "a gain of 2.78 after the cent lost");

    // Cancelled, the payment takes back what it gave: the invoice is owed again, at its own rupees, and the gain is gone.
    t.k.cancel(&t.ctx, "PaymentEntry", pe, None).await.expect("cancel the payment");
    assert_eq!(dec(&t.get("SalesInvoice", uid(&si)).await["outstanding_amount"]), n("5.58"));
    assert_eq!(receivable(&t, &si["customer"]).await, (n("471.52"), n("471.52")));
    assert_eq!(balance(&t, "Exchange Gain or Loss").await - losses, n("0.01"));
}

#[test]
fn part_of_an_advance_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(part_of_an_advance()).await.unwrap() });
}

/// The part of an advance an invoice takes is converted as the company rounds. A mug and a tee are paid
/// together, 9.07 dollars (766.42 rupees), in a company that rounds half to even; the mug ships first and
/// is invoiced on its own: 3.49 dollars, which at 84.5 are 294.905 rupees, and the invoice is booked at
/// 294.90 (250.12 and 44.78). The advance gives up those 294.90 for it, not 294.91: the same rate on both
/// leaves no exchange difference, and the advance keeps 471.52.
async fn part_of_an_advance() {
    let Shop { t, cid, mug, .. } = dollar_shop("even-dollars").await;
    t.k.update(&t.ctx, "Company", cid, obj(json!({"rounding_mode": "Half Even"})), None).await.expect("rounds half to even");
    let fakepay = gateway(&t, "fakepay").await;
    let placed = place(&t, json!([{"item": "blue-mug", "qty": 1}, {"item": "logo-tee", "qty": 1}]), GUEST, "fakepay", "even-0001").await;
    assert_eq!(placed.total, n("9.07"));
    pay(&t, &fakepay, placed.request.unwrap(), n("9.07"), "usd-1").await;
    let so = t.get("SalesOrder", placed.so).await;
    let mug_line = so["items"].as_array().unwrap().iter().find(|l| l["item"] == json!(mug.to_string())).unwrap()["id"].clone();
    let shipped =
        t.k.run_action(&t.ctx, "SalesOrder", placed.so, "web_ship", json!({"lines": [{"line": mug_line}], "notify": "No"})).await.expect("the mug ships");
    let note: Uuid = shipped["delivery_note"]["id"].as_str().unwrap().parse().unwrap();
    let made = t.k.run_action(&t.ctx, "DeliveryNote", note, "make_sales_invoice", json!({})).await.expect("the mug's invoice");
    let losses = balance(&t, "Exchange Gain or Loss").await;
    let si = t.submit("SalesInvoice", made["id"].as_str().unwrap().parse().unwrap()).await;
    let si = t.get("SalesInvoice", uid(&si)).await;
    assert_eq!((dec(&si["base_rounded_total"]), dec(&si["outstanding_amount"])), (n("294.90"), Decimal::ZERO), "settled by the advance");
    assert_eq!(receivable(&t, &si["customer"]).await, (n("-471.52"), n("-471.52")), "766.42 received, 294.90 of it taken");
    assert_eq!(balance(&t, "Exchange Gain or Loss").await, losses, "one rate on both: no exchange difference");
}

#[test]
fn first_orders_at_once_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(first_orders_at_once()).await.unwrap() });
}

/// A signed-in shopper's first two orders, placed at once (two tabs), make one customer. The first holds the lock on her
/// address from finding no customer to its commit: here it is held on after making hers, by the mug's stock lock, which
/// the test takes first. The second waits for it, then finds the customer it made.
async fn first_orders_at_once() {
    let Shop { t, tenant, mug, .. } = small_shop("first-orders").await;
    let user = t.k.create_user(&t.ctx, "meena@example.com", "Meena", Some("Correct-Horse-9"), &[], false).await.unwrap();
    let meena = t.k.load_ctx(tenant, user, None, "portal".into()).await.unwrap();
    let mut carts = Vec::new();
    for item in ["blue-mug", "logo-tee"] {
        let (cart, _) = t.new_cart(Some(&meena), json!([{"item": item, "qty": 1}])).await;
        t.ok(Some(&meena), "PUT", "/cart/details", &[("x-cart-token", cart.as_str())], Some(details("meena@example.com", "Meena Iyer", "IN"))).await;
        carts.push(cart);
    }
    let checkout = |cart: String, key: &'static str| {
        let (k, site, user) = (t.k.clone(), t.site.clone(), meena.clone());
        tokio::spawn(async move {
            let req = SiteRequest {
                tenant,
                user: Some(user),
                method: "POST".into(),
                path: "/checkout".into(),
                query: Map::new(),
                headers: [("x-cart-token", cart.as_str()), ("idempotency-key", key)].iter().map(|(k, v)| (k.to_string(), json!(v))).collect(),
                body: json!({"payment_method": "Cash on Delivery", "accept_terms": true}).to_string().into_bytes(),
                client_ip: "203.0.113.7".into(),
            };
            site.handle(&k, req).await
        })
    };
    // The backend a pid holds up, if any.
    let blocked_by = |pid: i32| {
        let k = t.k.clone();
        async move {
            let found: Option<i32> = sqlx::query_scalar("select pid from pg_stat_activity where $1 = any(pg_blocking_pids(pid)) limit 1")
                .bind(pid)
                .fetch_optional(&k.db.pool)
                .await
                .unwrap();
            found
        }
    };
    let mut hold = t.k.db.tenant_tx(tenant).await.unwrap();
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))").bind(format!("commerce:stock:{tenant}:{mug}")).execute(&mut *hold).await.unwrap();
    let held: i32 = sqlx::query_scalar("select pg_backend_pid()").fetch_one(&mut *hold).await.unwrap();
    let first = checkout(carts[0].clone(), "first-order-01");
    let mut first_pid = None;
    for _ in 0..2400 {
        first_pid = blocked_by(held).await;
        if first_pid.is_some() || first.is_finished() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let first_pid = first_pid.expect("the first checkout made her customer and waits for the mug");
    let second = checkout(carts[1].clone(), "second-order-01");
    // Until the second waits for the first, or (without a lock) is done: either comes, however loaded the machine.
    let mut waited = false;
    for _ in 0..2400 {
        waited = blocked_by(first_pid).await.is_some();
        if waited || second.is_finished() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    hold.commit().await.unwrap();
    first.await.unwrap().expect("the first order");
    second.await.unwrap().expect("the second order");
    assert_eq!(t.count("Customer", json!({"email": "meena@example.com"})).await, 1, "two first orders at once, one customer");
    let customer = t.find_one("Customer", json!({"email": "meena@example.com"})).await;
    assert_eq!(t.count("SalesOrder", json!({"customer": customer["id"]})).await, 2, "both orders hers");
    assert!(waited, "the second checkout waited for the first one");
}

/// One mug ordered and paid by card, shipped and invoiced, then sent back and its money refunded to the card.
async fn returned_mug(t: &T, key: &str) -> Doc {
    let fakepay = gateway(t, "fakepay").await;
    let placed = place(t, json!([{"item": "blue-mug", "qty": 1}]), GUEST, "fakepay", key).await;
    pay(t, &fakepay, placed.request.unwrap(), placed.total, &format!("pi-{key}")).await;
    t.k.run_action(&t.ctx, "SalesOrder", placed.so, "web_ship", json!({"invoice": "Yes", "notify": "No"})).await.expect("shipped and invoiced");
    let line = t.get("SalesOrder", placed.so).await["items"][0]["id"].clone();
    let reason = t.find_one("ReturnReason", json!({"reason": "Changed their mind"})).await;
    let asked = t
        .insert(
            "OrderRefund",
            json!({"sales_order": placed.so.to_string(), "kind": "Return", "reason": reason["id"], "lines": [{"sales_order_line": line, "qty": "1"}]}),
        )
        .await;
    t.k.run_action(&t.ctx, "OrderRefund", uid(&asked), "approve_refund", json!({})).await.expect("approved");
    t.k.run_action(&fakepay, "OrderRefund", uid(&asked), "refund_done", json!({"refund_reference": format!("re-{key}")})).await.expect("refunded");
    let done = t.get("OrderRefund", uid(&asked)).await;
    assert_eq!((done["booked"].clone(), done["booking_error"].clone()), (json!(true), Value::Null), "{done:?}");
    done
}

#[test]
fn workspace_day_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(workspace_day()).await.unwrap() });
}

/// What the store books is dated on the workspace's day, not UTC's: the order, the payment its gateway confirms and the
/// refund's journal. The workspace is in a zone whose day is not UTC's at whatever hour this runs, as the platform's
/// suites pick one (Kolkata's day is not UTC's only from 18:30 UTC).
async fn workspace_day() {
    use chrono::Timelike;
    let zone = if chrono::Utc::now().hour() < 10 { "Pacific/Pago_Pago" } else { "Pacific/Kiritimati" };
    let Shop { t, .. } = shop_in("workspace-day", &["commerce"], json!({"fiscal_year_start_month": 4, "timezone": zone})).await;
    let today = json!(t.ctx.today().to_string());
    assert_ne!(today, json!(chrono::Utc::now().date_naive().to_string()), "{zone}'s day is not UTC's");
    // The prices start before both days, so the sale goes through whichever day the store reads them on.
    t.sql("update e_item_price set valid_from = valid_from - 2").await;
    let done = returned_mug(&t, "workspace-day-01").await;
    let at = |v: &Value| v.as_str().unwrap().parse::<Uuid>().unwrap();
    let so = t.get("SalesOrder", at(&done["sales_order"])).await;
    let pe = t.get("PaymentEntry", at(&t.get("PaymentIntent", at(&done["payment"])).await["payment_entry"])).await;
    let je = t.get("JournalEntry", at(&done["journal_entry"])).await;
    assert_eq!(
        [&so["posting_date"], &pe["posting_date"], &pe["reference_date"], &je["posting_date"]],
        [&today; 4],
        "the order, the payment its gateway confirmed (and its reference) and the refund's journal, in {zone}"
    );
}

#[test]
fn refunded_credit_note_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(refunded_credit_note()).await.unwrap() });
}

/// A refund paid out against its credit note leaves the note owing the shopper nothing, on the note as in the ledger.
async fn refunded_credit_note() {
    let Shop { t, .. } = small_shop("refunded-credit-note").await;
    let done = returned_mug(&t, "credit-note-01").await;
    let note: Uuid = done["credit_note"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        (dec(&t.get("SalesInvoice", note).await["outstanding_amount"]), outstanding(&t, note).await),
        (Decimal::ZERO, Decimal::ZERO),
        "the credit note's outstanding amount, and its open item's"
    );
}

#[test]
fn cart_operations_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(cart_operations()).await.unwrap() });
}

/// How many receipts a capability has.
async fn receipts(t: &T, capability: &str) -> i64 {
    let mut tx = t.k.db.tenant_tx(t.ctx.tenant).await.unwrap();
    let n: i64 = sqlx::query_scalar("select count(*) from logic_effect where tenant_id = $1 and capability = $2")
        .bind(t.ctx.tenant)
        .bind(capability)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    n
}

/// What a shopper does on the storefront is the store's operations: an agent fills a cart, leaves a review or asks
/// to be told when an item is back through the gate, and the public routes go through the same gate.
async fn cart_operations() {
    use ferrum_kernel::capability::Invocation;
    let Shop { t, tenant, cid, products, nos, selling, mug, .. } = small_shop("cartops").await;
    let web = person(&t, "web@cartops.test", &["Website Manager"]).await;
    let clerk = person(&t, "clerk@cartops.test", &["Sales User"]).await;
    let cart_ops = ["add_item", "set_quantity", "set_details", "apply_code", "remove_code", "set_shipping", "identify"];
    let op = |name: &str| format!("commerce.shopping_cart.{name}");
    let on = |cart: &Value, params: Value| json!({"id": cart["id"], "params": params});

    // ───────────── the_cart_operations_are_in_the_catalog ─────────────
    let catalog = t.k.catalog(&web);
    assert!(catalog.iter().any(|c| c.id == "commerce.shopping_cart.create"), "a cart is made by the record operation");
    for name in cart_ops {
        let c = catalog.iter().find(|c| c.id == op(name)).unwrap_or_else(|| panic!("{name} is in the catalog"));
        assert_eq!(serde_json::to_value(c.effect).unwrap(), json!("transactional_action"), "{name}");
        assert_eq!(c.permissions, vec!["ShoppingCart:write".to_string()], "{name}");
        assert!(!c.completion.ends_with("is done, committed with this receipt"), "{name}: {}", c.completion);
        assert_eq!(returns(&c.output), ["currency", "id", "item_count", "rounded_total", "status"], "{name}");
    }
    for (name, right) in [("submit_review", "WebsiteItem:write"), ("stock_alert", "WebsiteItem:read")] {
        let c = catalog.iter().find(|c| c.id == format!("commerce.website_item.{name}")).unwrap_or_else(|| panic!("{name} is in the catalog"));
        assert_eq!(serde_json::to_value(c.effect).unwrap(), json!("transactional_action"), "{name}");
        assert_eq!(c.permissions, vec![right.to_string()], "{name}");
        assert!(!c.completion.ends_with("is done, committed with this receipt"), "{name}: {}", c.completion);
    }

    // ───────────── an_agent_fills_a_cart_as_the_storefront_does ─────────────
    let mug_rule = t.insert("PricingRule", json!({"title": "10% off mugs", "apply_on": "Item", "item": mug.to_string(), "discount_percent": "10"})).await;
    t.insert("CouponCode", json!({"code": "MUG10", "pricing_rule": sid(&mug_rule)})).await;
    let standard = sid(&t.find_one("ShippingRule", json!({"label": "Standard"})).await);
    let made = t.k.invoke(&web, Invocation::new("commerce.shopping_cart.create", json!({"values": {}})).key("agent:cart")).await.expect("a cart");
    let cart = made.result.clone();
    let added = t.k.invoke(&web, Invocation::new(op("add_item"), on(&cart, json!({"item": "blue-mug", "qty": "2"}))).key("agent:1")).await.expect("added");
    assert_eq!((added.result["id"].clone(), dec(&added.result["item_count"])), (cart["id"].clone(), n("2")), "{}", added.result);
    let shopper = details(GUEST, "Asha Rao", "IN").to_string();
    let placed = t.k.invoke(&web, Invocation::new(op("set_details"), on(&cart, json!({"details": shopper}))).key("agent:2")).await.expect("details");
    let coupon = t.k.invoke(&web, Invocation::new(op("apply_code"), on(&cart, json!({"code": "mug10"}))).key("agent:3")).await.expect("coupon");
    assert!(dec(&coupon.result["rounded_total"]) < dec(&placed.result["rounded_total"]), "the code took something off: {}", coupon.result);
    t.k.invoke(&web, Invocation::new(op("remove_code"), on(&cart, json!({}))).key("agent:4")).await.expect("coupon off");
    t.k.invoke(&web, Invocation::new(op("set_shipping"), on(&cart, json!({"shipping_method": standard}))).key("agent:5")).await.expect("delivery");
    let (token, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 2}])).await;
    t.cart_ok(&token, "PUT", "/cart/details", Some(details("ravi@example.com", "Ravi", "IN"))).await;
    t.cart_ok(&token, "PUT", "/cart/shipping", Some(json!({"shipping_method": standard}))).await;
    let agents = t.get("ShoppingCart", cart["id"].as_str().unwrap().parse().unwrap()).await;
    let shops = t.find_one("ShoppingCart", json!({"email": "ravi@example.com"})).await;
    for f in ["grand_total", "total_taxes", "shipping_amount"] {
        assert_eq!(dec(&agents[f]), dec(&shops[f]), "{f}");
    }
    assert!(dec(&agents["shipping_amount"]) > Decimal::ZERO);

    // ───────────── a_person_without_the_right_is_refused ─────────────
    let refused = t.k.invoke(&clerk, Invocation::new(op("add_item"), on(&cart, json!({"item": "blue-mug"}))).key("clerk:1")).await;
    assert_eq!(refused.as_ref().map_err(Error::code).unwrap_err(), "forbidden", "{refused:?}");
    let cap = uid(&t.insert("Item", json!({"item_code": "CAP", "item_name": "Cap", "item_group": products["id"], "stock_uom": nos["id"]})).await);
    t.insert("ItemPrice", json!({"item": cap.to_string(), "price_list": selling["id"], "rate": "150"})).await;
    let cap_wi = t.insert("WebsiteItem", json!({"item": cap.to_string(), "published": true})).await;
    let alert =
        t.k.invoke(
            &clerk,
            Invocation::new("commerce.website_item.stock_alert", json!({"id": sid(&cap_wi), "params": {"email": "told@example.com"}})).key("clerk:2"),
        )
        .await
        .expect("a reader may ask to be told");
    assert_eq!(alert.result["status"], json!("Waiting"));
    assert_eq!(t.count("StockAlert", json!({"email": "told@example.com"})).await, 1);
    let review = |who: &Ctx, key: &str| {
        let (k, who, key, wi) = (t.k.clone(), who.clone(), key.to_string(), sid(&cap_wi));
        async move {
            k.invoke(
                &who,
                Invocation::new("commerce.website_item.submit_review", json!({"id": wi, "params": {"rating": 5, "name": "Asha", "email": GUEST}})).key(key),
            )
            .await
        }
    };
    let refused = review(&clerk, "clerk:3").await;
    assert_eq!(refused.as_ref().map_err(Error::code).unwrap_err(), "forbidden", "{refused:?}");
    let left = review(&web, "web:review").await.expect("a manager may");
    assert_eq!(left.result["status"], json!("Pending"));

    // ───────────── a_cart_act_is_done_once_per_key ─────────────
    let tee = t.k.invoke(&web, Invocation::new(op("add_item"), on(&cart, json!({"item": "logo-tee", "qty": "1"}))).key("agent:tee")).await.expect("added");
    let again = t.k.invoke(&web, Invocation::new(op("add_item"), on(&cart, json!({"item": "logo-tee", "qty": "1"}))).key("agent:tee")).await.expect("repeated");
    assert!(!tee.repeated && again.repeated);
    let lines = t.get("ShoppingCart", cart["id"].as_str().unwrap().parse().unwrap()).await;
    let tees: Vec<Decimal> = lines["items"].as_array().unwrap().iter().filter(|l| l["item_name"] == json!("Logo Tee")).map(|l| dec(&l["qty"])).collect();
    assert_eq!(tees, vec![n("1")], "done once");
    let other = t.k.invoke(&web, Invocation::new(op("add_item"), on(&cart, json!({"item": "logo-tee", "qty": "2"}))).key("agent:tee")).await;
    assert_eq!(other.as_ref().map_err(Error::code).unwrap_err(), "input_changed", "{other:?}");

    // ───────────── the_public_routes_go_through_the_gate ─────────────
    let before: Vec<i64> = {
        let mut v = vec![];
        for c in
            ["commerce.shopping_cart.create", &op("add_item"), &op("set_details"), "commerce.website_item.submit_review", "commerce.website_item.stock_alert"]
        {
            v.push(receipts(&t, c).await);
        }
        v
    };
    let (token, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
    t.cart_ok(&token, "POST", "/cart/items", Some(json!({"item": "logo-tee"}))).await;
    t.cart_ok(&token, "PUT", "/cart/details", Some(details(GUEST, "Asha Rao", "IN"))).await;
    let said = t
        .call(None, "POST", "/items/blue-mug/reviews", &[], Some(json!({"rating": 4, "name": "Asha", "email": "asha.r@example.com"})))
        .await
        .expect("reviewed");
    assert_eq!(said["status"], json!("Pending"));
    t.ok(None, "POST", "/items/cap/stock-alert", &[], Some(json!({"email": "later@example.com"}))).await;
    let caps =
        ["commerce.shopping_cart.create", &op("add_item"), &op("set_details"), "commerce.website_item.submit_review", "commerce.website_item.stock_alert"];
    for (c, was) in caps.into_iter().zip(before) {
        assert!(receipts(&t, c).await > was, "{c} has a receipt from the route");
    }

    // ───────────── a_storefront_request_sent_twice_is_done_once ─────────────
    let (token, _) = t.new_cart(None, json!([])).await;
    let twice = [("x-cart-token", token.as_str()), ("idempotency-key", "add-a-mug-0001")];
    let send = || t.call(None, "POST", "/cart/items", &twice, Some(json!({"item": "blue-mug"})));
    let first = send().await.expect("added");
    let second = send().await.expect("answered");
    assert_eq!(first, second);
    assert_eq!(dec(&first["items"][0]["qty"]), n("1"), "done once: {first}");

    // ───────────── no_contact_detail_is_kept_outside_the_cart: no receipt holds one ─────────────
    {
        let mut tx = t.k.db.tenant_tx(tenant).await.unwrap();
        let kept: i64 = sqlx::query_scalar(
            "select count(*) from logic_effect where tenant_id = $1 and (result::text like '%asha@example.com%' or result::text like '%MG Road%')",
        )
        .bind(tenant)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(kept, 0, "no receipt holds a contact detail");
    }

    // ───────────── a_signed_in_cart_is_the_customers_and_a_guests_again ─────────────
    let inr = t.find_one("Currency", json!({"code": "INR"})).await;
    let wholesale = t.insert("PriceList", json!({"price_list_name": "Wholesale", "currency": inr["id"], "selling": true})).await;
    t.insert("ItemPrice", json!({"item": mug.to_string(), "price_list": wholesale["id"], "rate": "200"})).await;
    let trader = t.insert("Customer", json!({"customer_name": "Trade Buyer", "email": "trade@example.com", "default_price_list": wholesale["id"]})).await;
    let trade = {
        let u = t.k.create_user(&t.ctx, "trade@example.com", "Trade Buyer", Some("Correct-Horse-9"), &[], false).await.unwrap();
        t.k.load_ctx(tenant, u, None, "portal".into()).await.unwrap()
    };
    let (token, _) = t.new_cart(Some(&trade), json!([])).await;
    let theirs = t.call(Some(&trade), "POST", "/cart/items", &[("x-cart-token", token.as_str())], Some(json!({"item": "blue-mug"}))).await.expect("added");
    assert_eq!(dec(&theirs["totals"]["subtotal"]), n("200"), "their own price: {theirs}");
    let held = t.find_one("ShoppingCart", json!({"user_email": "trade@example.com"})).await;
    assert_eq!(held["customer"], trader["id"]);
    let guests = t.cart_ok(&token, "POST", "/cart/items", Some(json!({"item": "logo-tee"}))).await;
    assert_eq!(dec(&guests["totals"]["subtotal"]), n("650"), "the store's prices once nobody is signed in: {guests}");
    let after = t.get("ShoppingCart", uid(&held)).await;
    assert_eq!((after["customer"].clone(), after["user_email"].clone()), (Value::Null, Value::Null));
    let _ = cid;
}

#[test]
fn checkout_operation_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(checkout_operation()).await.unwrap() });
}

/// Checkout is an operation: an agent places a web order as the storefront does, once per key and once per cart.
async fn checkout_operation() {
    use ferrum_kernel::capability::Invocation;
    const CHECKOUT: &str = "commerce.shopping_cart.checkout";
    let Shop { t, tenant, cid, products, nos, selling, .. } = small_shop("checkoutop").await;
    let web = person(&t, "web@checkoutop.test", &["Website Manager"]).await;
    let clerk = person(&t, "clerk@checkoutop.test", &["Sales User"]).await;
    let op = |name: &str| format!("commerce.shopping_cart.{name}");
    let agent_cart = |email: &'static str, key: &'static str| {
        let (k, web) = (t.k.clone(), web.clone());
        async move {
            let made = k.invoke(&web, Invocation::new("commerce.shopping_cart.create", json!({"values": {}})).key(format!("{key}:cart"))).await.unwrap();
            let id = made.result["id"].as_str().unwrap().to_string();
            let on = |params: Value| json!({"id": id, "params": params});
            k.invoke(&web, Invocation::new(op("add_item"), on(json!({"item": "blue-mug", "qty": "1"}))).key(format!("{key}:add"))).await.unwrap();
            let shopper = details(email, "Asha Rao", "IN").to_string();
            k.invoke(&web, Invocation::new(op("set_details"), on(json!({"details": shopper}))).key(format!("{key}:details"))).await.unwrap();
            id
        }
    };
    let ask = |cart: &str, method: &str, client: &str| json!({"id": cart, "params": {"payment_method": method, "accept_terms": true, "client_key": client}});

    // ───────────── checkout_is_in_the_catalog_with_its_contract ─────────────
    let catalog = t.k.catalog(&web);
    let c = catalog.iter().find(|c| c.id == CHECKOUT).expect("checkout is in the catalog");
    assert_eq!(serde_json::to_value(c.effect).unwrap(), json!("external_effect"));
    assert_eq!(c.permissions, vec!["ShoppingCart:write".to_string()]);
    // COM-API-1: through the gate the operation's own key stands in for the client key, which is no longer required.
    assert!(c.input["properties"]["params"]["required"].as_array().is_none_or(|r| !r.contains(&json!("client_key"))));
    assert_eq!(returns(&c.output), ["currency", "id", "number", "payment", "rounded_total", "sales_order"]);

    // ───────────── an_agent_places_a_web_order ─────────────
    let cart = agent_cart(GUEST, "agent-a").await;
    let first = t.k.invoke(&web, Invocation::new(CHECKOUT, ask(&cart, "Cash on Delivery", "agent-order-0001")).key("agent-a:checkout")).await.expect("ordered");
    let so = t.get("SalesOrder", first.result["sales_order"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!((so["docstatus"].clone(), so["commerce_web_order"].clone()), (json!(1), json!(true)));
    assert_eq!((dec(&first.result["rounded_total"]), first.result["number"].clone()), (dec(&so["rounded_total"]), so["number"].clone()));
    assert_eq!(first.result["currency"], json!("INR"));
    let number = so["number"].as_str().unwrap().to_string();
    let request = t.find_one("PaymentIntent", json!({"source_id": so["id"]})).await;
    assert_eq!((request["status"].clone(), first.result["payment"].clone()), (json!("Awaiting Payer"), request["id"].clone()));
    let held = t.get("ShoppingCart", cart.parse().unwrap()).await;
    assert_eq!((held["status"].clone(), dec(&held["rounded_total"])), (json!("Ordered"), dec(&so["rounded_total"])));
    assert!(events(&t, "commerce.order_placed").await.iter().any(|e| e["number"] == json!(number)), "the order's event is queued");

    // ───────────── a_repeat_places_one_order ─────────────
    let again =
        t.k.invoke(&web, Invocation::new(CHECKOUT, ask(&cart, "Cash on Delivery", "agent-order-0001")).key("agent-a:checkout")).await.expect("repeated");
    assert!(again.repeated);
    assert_eq!(t.count("SalesOrder", json!({"number": number})).await, 1);
    assert_eq!(t.count("PaymentIntent", json!({"source_id": so["id"]})).await, 1, "one payment");
    let changed = t.k.invoke(&web, Invocation::new(CHECKOUT, ask(&cart, "fakepay", "agent-order-0001")).key("agent-a:checkout")).await;
    assert_eq!(changed.as_ref().map_err(Error::code).unwrap_err(), "input_changed", "{changed:?}");
    let same_client =
        t.k.invoke(&web, Invocation::new(CHECKOUT, ask(&cart, "Cash on Delivery", "agent-order-0001")).key("agent-a:checkout:2")).await.expect("answered");
    assert_eq!(same_client.result["sales_order"], first.result["sales_order"], "the cart's own key answers the order it made");
    let other = t.k.invoke(&web, Invocation::new(CHECKOUT, ask(&cart, "Cash on Delivery", "agent-order-0002")).key("agent-a:checkout:3")).await;
    assert!(matches!(other, Err(Error::Conflict(_))), "{other:?}");
    let orders = t.count("SalesOrder", json!({})).await;

    // ───────────── a_person_without_the_right_cannot_check_out ─────────────
    let cart_b = agent_cart("bina@example.com", "agent-b").await;
    let refused = t.k.invoke(&clerk, Invocation::new(CHECKOUT, ask(&cart_b, "Cash on Delivery", "clerk-order-0001")).key("clerk:checkout")).await;
    assert_eq!(refused.as_ref().map_err(Error::code).unwrap_err(), "forbidden", "{refused:?}");
    assert_eq!(t.count("SalesOrder", json!({})).await, orders, "nothing made");
    assert_eq!(t.get("ShoppingCart", cart_b.parse().unwrap()).await["status"], json!("Open"));

    // ───────────── the_public_checkout_goes_through_the_gate ─────────────
    let before = receipts(&t, CHECKOUT).await;
    place(&t, json!([{"item": "blue-mug", "qty": 1}]), "gate@example.com", "fakepay", "gate-order-0001").await;
    assert_eq!(receipts(&t, CHECKOUT).await, before + 1, "the route's checkout has its receipt");

    // ───────────── a_card_and_details_never_reach_the_audit_trail ─────────────
    let c = cid.to_string();
    let current = t.find_one("Account", json!({"account_name": "Current Liabilities", "company": c})).await;
    let liability = t.insert("Account", json!({"account_name": "Gift Cards", "company": c, "parent_account": current["id"], "root_type": "Liability"})).await;
    let goodwill = t.find_one("Account", json!({"account_name": "Administrative Expenses", "company": c})).await;
    let kind = t
        .insert("StoredValueKind", json!({"kind_name": "Gift Card", "company": c, "liability_account": liability["id"], "adjustment_account": goodwill["id"]}))
        .await;
    let settings = t.find_one("StoreSettings", json!({})).await;
    t.k.update(&t.ctx, "StoreSettings", uid(&settings), obj(json!({"gift_card_kind": sid(&kind)})), None).await.unwrap();
    let card_item = t
        .insert(
            "Item",
            json!({"item_code": "GIFT500", "item_name": "Gift Card 500", "item_group": products["id"], "stock_uom": nos["id"], "is_stock_item": false,
                   "stored_value_kind": sid(&kind)}),
        )
        .await;
    t.insert("ItemPrice", json!({"item": sid(&card_item), "price_list": selling["id"], "rate": "500"})).await;
    t.insert("WebsiteItem", json!({"item": sid(&card_item), "published": true})).await;
    let bought = place(&t, json!([{"item": "gift-card-500", "qty": 1}]), "giver@example.com", "fakepay", "gift-buy-0001").await;
    let fakepay = gateway(&t, "fakepay").await;
    pay(&t, &fakepay, bought.request.unwrap(), bought.total, "fp_gift_1").await;
    let sent = opened_mails(&t, "giver@example.com").await.into_iter().find(|(s, _)| s.contains("gift card")).expect("the code was sent");
    let code = sent.1.split("<strong>").nth(1).and_then(|r| r.split("</strong>").next()).unwrap().to_string();
    let (token, _) = t.new_cart(None, json!([{"item": "logo-tee", "qty": 1}])).await;
    let body = json!({"payment_method": "fakepay", "accept_terms": true, "gift_card": {"code": code.to_lowercase()}, "details": details("card@example.com", "Ravi Rao", "IN")});
    t.checkout(None, &token, "gift-use-0001", body).await.expect("ordered with the card");
    let used = t.find_one("ShoppingCart", json!({"email": "card@example.com"})).await;
    let trail = t.k.audit_trail(&t.ctx, "ShoppingCart", uid(&used)).await.unwrap();
    let pressed: Vec<String> = trail["events"].as_array().unwrap().iter().filter(|e| e["action"] == json!("action:checkout")).map(|e| e.to_string()).collect();
    assert_eq!(pressed.len(), 1, "{trail}");
    for secret in [code.as_str(), &code.to_lowercase(), "card@example.com", "MG Road"] {
        assert!(!pressed[0].contains(secret), "{secret} in {}", pressed[0]);
    }

    // ───────────── two_checkouts_of_one_cart_make_one_order ─────────────
    let (token, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
    t.cart_ok(&token, "PUT", "/cart/details", Some(details("twice@example.com", "Two Tries", "IN"))).await;
    let go = |key: &'static str| {
        let (k, site, token) = (t.k.clone(), t.site.clone(), token.clone());
        tokio::spawn(async move {
            let req = SiteRequest {
                tenant,
                user: None,
                method: "POST".into(),
                path: "/checkout".into(),
                query: Map::new(),
                headers: [("x-cart-token", token.as_str()), ("idempotency-key", key)].iter().map(|(k, v)| (k.to_string(), json!(v))).collect(),
                body: json!({"payment_method": "Cash on Delivery", "accept_terms": true}).to_string().into_bytes(),
                client_ip: "203.0.113.7".into(),
            };
            site.handle(&k, req).await.map(|r| r.status)
        })
    };
    let (a, b) = (go("race-order-0001"), go("race-order-0002"));
    let (a, b) = (a.await.unwrap(), b.await.unwrap());
    let won = [&a, &b].iter().filter(|r| r.is_ok()).count();
    let lost = [&a, &b].iter().filter(|r| matches!(r, Err(Error::Conflict(_)))).count();
    assert_eq!((won, lost), (1, 1), "{a:?} {b:?}");
    let raced = t.find_one("ShoppingCart", json!({"email": "twice@example.com"})).await;
    assert_eq!(t.count("SalesOrder", json!({"id": raced["sales_order"]})).await, 1);
    assert_eq!(t.count("SalesOrder", json!({"commerce_contact_email": "twice@example.com"})).await, 1, "one order for the cart");

    // ───────────── a_signed_in_shopper_orders_as_their_customer_a_guest_never_does ─────────────
    let meera = t.insert("Customer", json!({"customer_name": "Meera Iyer", "email": "meera@example.com"})).await;
    let signed = {
        let u = t.k.create_user(&t.ctx, "meera@example.com", "Meera Iyer", Some("Correct-Horse-9"), &[], false).await.unwrap();
        t.k.load_ctx(tenant, u, None, "portal".into()).await.unwrap()
    };
    let (token, _) = t.new_cart(Some(&signed), json!([{"item": "blue-mug", "qty": 1}])).await;
    t.ok(Some(&signed), "PUT", "/cart/details", &[("x-cart-token", token.as_str())], Some(details("meera@example.com", "Meera Iyer", "IN"))).await;
    let mine =
        t.checkout(Some(&signed), &token, "meera-order-0001", json!({"payment_method": "Cash on Delivery", "accept_terms": true})).await.expect("ordered");
    let so = t.find_one("SalesOrder", json!({"number": mine["order"]["number"]})).await;
    assert_eq!(so["customer"], meera["id"], "her own customer");
    let (token, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
    t.cart_ok(&token, "PUT", "/cart/details", Some(details("meera@example.com", "Not Meera", "IN"))).await;
    let typed = t.checkout(None, &token, "fake-meera-0001", json!({"payment_method": "Cash on Delivery", "accept_terms": true})).await.expect("ordered");
    let so = t.find_one("SalesOrder", json!({"number": typed["order"]["number"]})).await;
    assert_ne!(so["customer"], meera["id"], "a guest typing her email is not her");
    let guest = t.get("Customer", so["customer"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!(guest["commerce_guest"], json!(true));
}

#[test]
fn backorders_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(backorders()).await.unwrap() });
}

/// Per store item: keep selling when out of stock (a back-order), up to a limit owed at once, and a day it ships from
/// (with a back-order, a pre-order). The store enforces stock and shows quantities; mugs: 10 in stock.
async fn backorders() {
    let Shop { t, tenant, products, nos, selling, .. } = small_shop("backorder").await;
    let item_of = |slug: &'static str| {
        let t = &t;
        async move { uid(&t.find_one("WebsiteItem", json!({"slug": slug})).await) }
    };
    let terms = |wi: Uuid, v: Value| {
        let t = &t;
        async move { t.k.update(&t.ctx, "WebsiteItem", wi, obj(v), None).await.expect("terms set") }
    };
    let buy = |token: String, email: &'static str, key: &'static str| {
        let t = &t;
        async move {
            t.cart_ok(&token, "PUT", "/cart/details", Some(details(email, "Asha Rao", "IN"))).await;
            t.checkout(None, &token, key, json!({"payment_method": "Cash on Delivery", "accept_terms": true})).await
        }
    };
    let mug = item_of("blue-mug").await;

    // ───────────── an_item_without_backorder_sells_only_what_is_there ─────────────
    let (cart, _) = t.new_cart(None, json!([])).await;
    let over = t.cart(&cart, "POST", "/cart/items", Some(json!({"item": "blue-mug", "qty": 11}))).await;
    assert_eq!(field_error(&over, "qty"), "only 10 available");

    // ───────────── a_backorder_item_sells_past_stock_up_to_its_limit ─────────────
    terms(mug, json!({"backorder": true, "backorder_limit": "2"})).await;
    let over = t.cart(&cart, "POST", "/cart/items", Some(json!({"item": "blue-mug", "qty": 13}))).await;
    assert_eq!(field_error(&over, "qty"), "only 12 available", "ten there and two owed at most");
    let taken = t.cart_ok(&cart, "POST", "/cart/items", Some(json!({"item": "blue-mug", "qty": 12}))).await;
    assert_eq!((taken["items"][0]["backorder"].clone(), taken["items"][0]["in_stock"].clone()), (json!(true), json!(true)), "{taken}");
    buy(cart, "early@example.com", "backorder-0001").await.expect("ordered past stock");
    let (more, _) = t.new_cart(None, json!([])).await;
    let used_up = t.cart(&more, "POST", "/cart/items", Some(json!({"item": "blue-mug", "qty": 1}))).await;
    assert_eq!(field_error(&used_up, "qty"), "this item is out of stock", "two already owed: the limit is used up");
    let page = t.get_pub("/items/blue-mug").await;
    assert_eq!((page["in_stock"].clone(), page["backorder"].clone()), (json!(false), json!(false)), "no room left");

    // ───────────── no_limit_means_any_quantity ─────────────
    terms(mug, json!({"backorder_limit": null})).await;
    let any = t.cart_ok(&more, "POST", "/cart/items", Some(json!({"item": "blue-mug", "qty": 40}))).await;
    assert_eq!(any["items"][0]["backorder"], json!(true), "{any}");
    let page = t.get_pub("/items/blue-mug").await;
    assert_eq!((page["in_stock"].clone(), page["backorder"].clone()), (json!(true), json!(true)));
    let card = t.get_pub("/catalog").await["items"].as_array().unwrap().iter().find(|c| c["slug"] == json!("blue-mug")).cloned().unwrap();
    assert_eq!((card["in_stock"].clone(), card["backorder"].clone()), (json!(true), json!(true)), "{card}");

    // ───────────── two_checkouts_cannot_owe_more_than_the_limit ─────────────
    let new_item = |code: &'static str, name: &'static str| {
        let t = &t;
        let (products, nos, selling) = (products.clone(), nos.clone(), selling.clone());
        async move {
            let item = t.insert("Item", json!({"item_code": code, "item_name": name, "item_group": products["id"], "stock_uom": nos["id"]})).await;
            t.insert("ItemPrice", json!({"item": sid(&item), "price_list": selling["id"], "rate": "150"})).await;
            uid(&t.insert("WebsiteItem", json!({"item": sid(&item), "published": true})).await)
        }
    };
    let cap = new_item("CAP", "Cap").await;
    terms(cap, json!({"backorder": true, "backorder_limit": "3"})).await;
    let (first, _) = t.new_cart(None, json!([{"item": "cap", "qty": 2}])).await;
    let (second, _) = t.new_cart(None, json!([{"item": "cap", "qty": 2}])).await;
    for (token, email) in [(&first, "one@example.com"), (&second, "two@example.com")] {
        t.cart_ok(token, "PUT", "/cart/details", Some(details(email, "Asha Rao", "IN"))).await;
    }
    let go = |token: String, key: &'static str| {
        let (k, site) = (t.k.clone(), t.site.clone());
        tokio::spawn(async move {
            let req = SiteRequest {
                tenant,
                user: None,
                method: "POST".into(),
                path: "/checkout".into(),
                query: Map::new(),
                headers: [("x-cart-token", token.as_str()), ("idempotency-key", key)].iter().map(|(k, v)| (k.to_string(), json!(v))).collect(),
                body: json!({"payment_method": "Cash on Delivery", "accept_terms": true}).to_string().into_bytes(),
                client_ip: "203.0.113.7".into(),
            };
            site.handle(&k, req).await.map(|r| r.status)
        })
    };
    let (a, b) = (go(first, "cap-order-0001"), go(second, "cap-order-0002"));
    let (a, b) = (a.await.unwrap(), b.await.unwrap());
    let refused: Vec<&ferrum_kernel::Result<u16>> = [&a, &b].into_iter().filter(|r| r.is_err()).collect();
    assert_eq!(refused.len(), 1, "one of two: {a:?} {b:?}");
    assert!(matches!(refused[0], Err(Error::Validation(f)) if f.iter().any(|x| x.field == "items")), "{refused:?}");

    // ───────────── a_preorder_says_when_it_ships ─────────────
    let hat = new_item("HAT", "Hat").await;
    let soon = (chrono::Utc::now().date_naive() + chrono::Duration::days(30)).to_string();
    terms(hat, json!({"backorder": true, "ships_from": soon})).await;
    let page = t.get_pub("/items/hat").await;
    assert_eq!((page["backorder"].clone(), page["ships_from"].clone()), (json!(true), json!(soon)), "{page}");
    let (_, _, html) = page_in(&t, "/p/hat", &[], None).await;
    assert!(html.contains(&format!("Pre-order: ships from {soon}")) && html.contains(r#"class="add""#) && html.contains("schema.org/PreOrder"), "{html}");
    let placed = place(&t, json!([{"item": "hat", "qty": 1}]), "hat@example.com", "Cash on Delivery", "hat-order-0001").await;
    let seen = t.ok(None, "POST", "/orders/lookup", &[], Some(json!({"number": placed.number, "email": "hat@example.com", "token": placed.token}))).await;
    assert_eq!(seen["order"]["items"][0]["ships_from"], json!(soon), "{seen}");
    let told = opened_mails(&t, "hat@example.com").await.into_iter().find(|m| m.0.starts_with("Your order")).expect("a confirmation").1;
    assert!(told.contains("These ship later") && told.contains("Hat"), "{told}");
    // ───────────── a_stock_alert_is_not_taken_for_an_item_on_backorder ─────────────
    let alert = t.call(None, "POST", "/items/hat/stock-alert", &[], Some(json!({"email": "wait@example.com"}))).await;
    assert!(matches!(alert, Err(Error::Invalid(_))), "it can be ordered now: {alert:?}");
    // A day already past is told nowhere.
    let past = (chrono::Utc::now().date_naive() - chrono::Duration::days(1)).to_string();
    terms(hat, json!({"ships_from": past})).await;
    assert_eq!(t.get_pub("/items/hat").await["ships_from"], Value::Null);
    let (_, _, html) = page_in(&t, "/p/hat", &[], None).await;
    assert!(
        !html.contains(r#"<p class="later">Pre-order"#)
            && !html.contains(r#"<p class="muted">Ships from"#)
            && html.contains(r#"<p class="later">Out of stock: order now"#),
        "a back-order with no day: {html}"
    );
    assert!(html.contains("schema.org/BackOrder"));
}

#[test]
fn no_order_token_leaves_commerce_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(no_order_token_leaves_commerce()).await.unwrap() });
}

/// A guest's order token is a bearer credential to the order: the shopper gets it in the checkout's answer and in the
/// mails (sealed while they wait, opened by the mailer), and nothing else keeps or carries it: no event (what webhooks
/// and the event feed deliver), no receipt of the gate, no audit entry.
async fn no_order_token_leaves_commerce() {
    use ferrum_kernel::capability::Invocation;
    let Shop { t, tenant, .. } = small_shop("tokens").await;
    let fakepay = gateway(&t, "fakepay").await;
    let placed = place(&t, json!([{"item": "blue-mug", "qty": 1}]), GUEST, "fakepay", "token-order-0001").await;
    pay(&t, &fakepay, placed.request.unwrap(), placed.total, "fp_token_1").await;
    t.k.run_action(&t.ctx, "SalesOrder", placed.so, "web_ship", json!({"notify": "Yes", "carrier": "BlueDart", "tracking_number": "BD9"}))
        .await
        .expect("shipped");
    let desk = person(&t, "desk@tokens.example", &["Sales Manager"]).await;
    let copied =
        t.k.invoke(&desk, Invocation::new("commerce.sales_order.web_tracking_link", json!({"id": placed.so.to_string(), "params": {}})).key("copy-link-1"))
            .await
            .expect("the desk copies the link");
    assert!(copied.result["link"].as_str().is_some_and(|l| l.contains(&placed.token)), "the desk is shown it: {}", copied.result);
    let held = |sql: &'static str| {
        let (t, token) = (&t, placed.token.clone());
        async move {
            let mut tx = t.k.db.tenant_tx(tenant).await.unwrap();
            let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).bind(tenant).bind(format!("%{token}%")).fetch_one(&mut *tx).await.unwrap();
            tx.commit().await.unwrap();
            n
        }
    };
    // The outbox: every event Commerce put there (order placed, paid, shipped) and the mails waiting.
    assert_eq!(held("select count(*) from outbox where tenant_id = $1 and payload::text like $2").await, 0, "no event or waiting mail carries the token");
    let placed_event = events(&t, "commerce.order_placed").await.into_iter().find(|e| e["number"] == json!(placed.number)).expect("the event");
    assert!(placed_event.get("order_token").is_none() && placed_event.get("order_link").is_none(), "{placed_event}");
    let shipped_event = events(&t, "commerce.order_shipped").await.into_iter().find(|e| e["number"] == json!(placed.number)).expect("the event");
    assert!(shipped_event.get("order_link").is_none(), "{shipped_event}");
    assert_eq!(
        held("select count(*) from logic_effect where tenant_id = $1 and (result::text like $2 or input_digest like $2)").await,
        0,
        "no receipt keeps it"
    );
    assert_eq!(held("select count(*) from audit_event where tenant_id = $1 and diff::text like $2").await, 0, "no audit entry keeps it");
    // The shopper still gets it, in the mail as the mailer sends it.
    let sent = opened_mails(&t, GUEST).await;
    assert!(sent.iter().any(|(s, h)| s.starts_with("Your order") && h.replace("&#x2f;", "/").contains(&format!("t={}", placed.token))), "{sent:?}");

    // ───────────── a_resent_mail_carries_a_working_link ─────────────
    t.k.run_action(&desk, "SalesOrder", placed.so, "web_resend_mail", json!({"mail": "Shipped"})).await.expect("sent again");
    let again =
        opened_mails(&t, GUEST).await.into_iter().rev().find(|(s, _)| s.contains("has shipped")).expect("the shipped mail again").1.replace("&#x2f;", "/");
    let at = again.find("&t=").or_else(|| again.find("&amp;t=").map(|i| i + 4)).expect("a link in the mail") + 3;
    let token: String = again[at..].chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')).collect();
    t.ok(None, "POST", "/orders/track", &[], Some(json!({"number": placed.number, "token": token}))).await;
    assert_eq!(held("select count(*) from outbox where tenant_id = $1 and payload::text like $2").await, 0, "the resent mail waits sealed too");
}

#[test]
fn attributes_and_facets_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(attributes_and_facets()).await.unwrap() });
}

/// Store items carry attributes; a listing filters by them, and says per value how many cards a choice would show
/// (a variant's options count for its item).
async fn attributes_and_facets() {
    let Shop { t, mug, tee, products, nos, selling, .. } = small_shop("facets").await;
    let wi = |item: Uuid| {
        let t = &t;
        async move { uid(&t.find_one("WebsiteItem", json!({"item": item.to_string()})).await) }
    };
    let (mug_wi, tee_wi) = (wi(mug).await, wi(tee).await);
    let attrs = |pairs: &[(&str, &str)]| Value::Array(pairs.iter().map(|(a, v)| json!({"attribute": a, "value": v})).collect());
    t.k.update(&t.ctx, "WebsiteItem", mug_wi, obj(json!({"attributes": attrs(&[("Material", "Ceramic"), ("Brand", "Acme")])})), None).await.expect("mug");
    t.k.update(&t.ctx, "WebsiteItem", tee_wi, obj(json!({"attributes": attrs(&[("Material", " Cotton "), ("Brand", "Acme")])})), None).await.expect("tee");
    let tee_m = uid(&t.insert("Item", json!({"item_code": "TEE-M", "item_name": "Logo Tee M", "item_group": products["id"], "stock_uom": nos["id"]})).await);
    t.insert("ItemPrice", json!({"item": tee_m.to_string(), "price_list": selling["id"], "rate": "400"})).await;
    t.insert(
        "WebsiteItem",
        json!({"item": tee_m.to_string(), "published": true, "variant_of": tee_wi.to_string(), "options": [{"option": "Size", "value": "M"}]}),
    )
    .await;
    let slugs = |path: &'static str| {
        let t = &t;
        async move {
            let mut s: Vec<String> = t.get_pub(path).await["items"].as_array().unwrap().iter().map(|c| c["slug"].as_str().unwrap().to_string()).collect();
            s.sort();
            s
        }
    };
    let both = vec!["blue-mug".to_string(), "logo-tee".to_string()];

    // ───────────── a_listing_filters_by_attribute ─────────────
    assert_eq!(slugs("/catalog?attr.Material=Ceramic").await, ["blue-mug"]);
    assert_eq!(slugs("/catalog?attr.material=ceramic").await, ["blue-mug"], "without case");
    assert_eq!(slugs("/catalog?attr.Material=Ceramic,Cotton").await, both, "values of one attribute are alternatives");
    assert_eq!(slugs("/catalog?attr.Material=Ceramic,Cotton&attr.Brand=Acme").await, both);
    assert!(slugs("/catalog?attr.Brand=Nobody").await.is_empty());
    // ───────────── a_variants_option_counts_for_its_item ─────────────
    assert_eq!(slugs("/catalog?attr.Size=M").await, ["logo-tee"]);

    // ───────────── facets_count_what_a_choice_would_show ─────────────
    let facets = |path: String| {
        let t = &t;
        async move { t.ok(None, "GET", &path, &[], None).await["facets"].clone() }
    };
    let flat = |f: &Value| -> Vec<(String, String, i64, bool)> {
        f.as_array()
            .unwrap()
            .iter()
            .flat_map(|a| {
                let name = a["attribute"].as_str().unwrap().to_string();
                a["values"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(move |v| (name.clone(), v["value"].as_str().unwrap().to_string(), v["count"].as_i64().unwrap(), v["selected"].as_bool().unwrap()))
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    let all = facets("/catalog".into()).await;
    let names: Vec<&str> = all.as_array().unwrap().iter().map(|a| a["attribute"].as_str().unwrap()).collect();
    assert_eq!(names, ["Brand", "Material", "Size"], "{all}");
    assert_eq!(
        flat(&all),
        [
            ("Brand".into(), "Acme".into(), 2, false),
            ("Material".into(), "Ceramic".into(), 1, false),
            ("Material".into(), "Cotton".into(), 1, false),
            ("Size".into(), "M".into(), 1, false)
        ]
    );
    for (name, value, count, _) in flat(&all) {
        let path = format!("/catalog?attr.{name}={value}");
        assert_eq!(t.get_pub(&path).await["items"].as_array().unwrap().len() as i64, count, "{path} shows what its facet said");
    }
    let chose = facets("/catalog?attr.Material=Ceramic".into()).await;
    let got = flat(&chose);
    assert!(got.contains(&("Material".into(), "Cotton".into(), 1, false)) && got.contains(&("Material".into(), "Ceramic".into(), 1, true)), "{chose}");
    assert!(got.contains(&("Brand".into(), "Acme".into(), 1, false)) && !got.iter().any(|f| f.0 == "Size"), "{chose}");
    assert!(t.get_pub("/catalog?limit=1").await["facets"].is_array());
    let next = t.get_pub("/catalog?limit=1").await["next_cursor"].as_str().unwrap().to_string();
    assert_eq!(t.get_pub(&format!("/catalog?limit=1&cursor={next}")).await["facets"], Value::Null, "later pages answer none");

    // ───────────── facets_follow_the_other_filters ─────────────
    let kitchen = t.insert("ItemCategory", json!({"category_name": "Kitchen", "published": true})).await;
    t.k.update(&t.ctx, "WebsiteItem", mug_wi, obj(json!({"categories": [{"category": sid(&kitchen)}]})), None).await.expect("in the kitchen");
    let in_kitchen = flat(&facets(format!("/catalog?category={}", kitchen["slug"].as_str().unwrap())).await);
    assert_eq!(in_kitchen, [("Brand".into(), "Acme".into(), 1, false), ("Material".into(), "Ceramic".into(), 1, false)]);
    let in_stock = flat(&facets("/catalog?in_stock=1".into()).await);
    assert!(
        !in_stock.iter().any(|f| f.0 == "Size") && in_stock.contains(&("Brand".into(), "Acme".into(), 1, false)),
        "the tee (its variant has none) is sold out: {in_stock:?}"
    );

    // ───────────── too_many_or_too_long_is_refused ─────────────
    let nine: String = (0..9).map(|i| format!("attr.a{i}=x")).collect::<Vec<_>>().join("&");
    assert!(matches!(t.call(None, "GET", &format!("/catalog?{nine}"), &[], None).await, Err(Error::Validation(_))));
    let long = "x".repeat(61);
    assert!(matches!(t.call(None, "GET", &format!("/catalog?attr.Material={long}"), &[], None).await, Err(Error::Validation(_))));

    // ───────────── the_same_attribute_value_twice_is_refused ─────────────
    let twice = t.k.update(&t.ctx, "WebsiteItem", mug_wi, obj(json!({"attributes": attrs(&[("Material", "Ceramic"), ("material", "CERAMIC")])})), None).await;
    assert!(matches!(&twice, Err(Error::Validation(f)) if f.iter().any(|x| x.field == "attributes" && x.message.contains("twice"))), "{twice:?}");

    // ───────────── the_listing_page_offers_the_facets_as_links ─────────────
    let (_, _, home) = page_in(&t, "/", &[], None).await;
    assert!(home.contains("attr.material=ceramic"), "a link per value: {home}");
    let (_, _, chosen) = page_in(&t, "/", &[("attr.Material", "Ceramic")], None).await;
    assert!(chosen.contains(r#"href="/p/blue-mug""#) && !chosen.contains(r#"href="/p/logo-tee""#), "{chosen}");
    assert!(chosen.contains(r#"aria-current="true""#) && chosen.contains(r#"<meta name="robots" content="noindex">"#), "{chosen}");
    assert!(chosen.contains(r#"<input type="hidden" name="attr.material" value="ceramic">"#) && chosen.contains(">Clear filters<"), "{chosen}");
    let (_, _, none) = page_in(&t, "/", &[("attr.Brand", "Nobody")], None).await;
    assert!(none.contains("<h2>Nothing matches these filters</h2>"), "{none}");

    // ───────────── an_unpublished_items_attributes_are_not_counted ─────────────
    t.k.update(&t.ctx, "WebsiteItem", tee_wi, obj(json!({"published": false})), None).await.expect("unpublished");
    let left = flat(&facets("/catalog".into()).await);
    assert!(!left.iter().any(|f| f.1 == "Cotton" || f.0 == "Size") && left.contains(&("Brand".into(), "Acme".into(), 1, false)), "{left:?}");
}

#[test]
fn site_session_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(site_session()).await.unwrap() });
}

/// A shopper signed in on the storefront's own host (S4-C1): the platform hands the package their customer self
/// (`Kernel::customer_ctx`: `outside`, portal roles only, a member who shops included). The public pages and the
/// public routes serve them as anyone; their own orders, invoices and account are read as them; the desk is not theirs.
async fn site_session() {
    let Shop { t, tenant, mug, .. } = small_shop("site-session").await;
    let customer_self = |email: &'static str, name: &'static str, roles: Vec<String>| {
        let (k, admin) = (t.k.clone(), t.ctx.clone());
        async move {
            let u = k.create_user(&admin, email, name, Some("Correct-Horse-9"), &roles, false).await.unwrap();
            k.customer_ctx(tenant, u, None, "site-session".into(), None).await.unwrap()
        }
    };
    let asha = customer_self("asha.s@example.com", "Asha Shah", vec![]).await;
    let ravi = customer_self("ravi.s@example.com", "Ravi Sen", vec![]).await;
    let member = customer_self("manager.s@shop.test", "Store Manager", vec!["Website Manager".to_string()]).await;
    assert!(asha.outside && ravi.outside && member.outside, "a customer self is outside, a member who shops included");
    let cod = json!({"payment_method": "Cash on Delivery", "accept_terms": true});
    let order = |who: &Ctx, email: &'static str, name: &'static str, key: &'static str| {
        let (t, cod, who) = (&t, cod.clone(), who.clone());
        async move {
            let (cart, _) = t.new_cart(Some(&who), json!([{"item": "blue-mug", "qty": 1}])).await;
            t.ok(Some(&who), "PUT", "/cart/details", &[("x-cart-token", cart.as_str())], Some(details(email, name, "IN"))).await;
            let done = t.checkout(Some(&who), &cart, key, cod).await.expect("a signed-in checkout");
            done["order"]["number"].as_str().unwrap().to_string()
        }
    };
    let asha_order = order(&asha, "asha.s@example.com", "Asha Shah", "site-asha-0001").await;
    let ravi_order = order(&ravi, "ravi.s@example.com", "Ravi Sen", "site-ravi-0001").await;

    // ───────────── site_session_shows_own_orders ─────────────
    let me = t.ok(Some(&asha), "GET", "/me", &[], None).await;
    assert_eq!((me["signed_in"].clone(), me["name"].clone()), (json!(true), json!("Asha Shah")), "{me}");
    assert_eq!(t.ok(None, "GET", "/me", &[], None).await["signed_in"], json!(false), "nobody signed in");
    let mine = t.ok(Some(&asha), "GET", "/orders", &[], None).await;
    let numbers: Vec<&Value> = mine["orders"].as_array().unwrap().iter().map(|o| &o["number"]).collect();
    assert_eq!(numbers, vec![&json!(asha_order)], "{mine}");
    let detail = t.ok(Some(&asha), "GET", &format!("/orders/{asha_order}"), &[], None).await;
    assert_eq!(detail["order"]["number"], json!(asha_order));
    assert_eq!(t.ok(Some(&asha), "GET", "/invoices", &[], None).await["invoices"], json!([]));
    assert!(matches!(t.call(None, "GET", "/orders", &[], None).await, Err(Error::Unauthorized(_))), "signed out: sign in");
    assert!(matches!(t.call(Some(&asha), "GET", "/subscriptions", &[], None).await, Err(Error::NotFound(_))), "Store Subscriptions is not installed");

    // ───────────── commerce_site_session_two_customers ─────────────
    for (who, other) in [(&asha, &ravi_order), (&ravi, &asha_order)] {
        let seen = t.call(Some(who), "GET", &format!("/orders/{other}"), &[], None).await;
        assert!(matches!(seen, Err(Error::NotFound(_))), "another customer's order is not found: {seen:?}");
        let again = t.call(Some(who), "POST", &format!("/orders/{other}/reorder"), &[], None).await;
        assert!(matches!(again, Err(Error::NotFound(_))), "nor reordered: {again:?}");
        let pay = t.call(Some(who), "POST", &format!("/orders/{other}/pay"), &[], Some(json!({"payment_method": "Cash on Delivery"}))).await;
        assert!(matches!(pay, Err(Error::NotFound(_))), "nor paid: {pay:?}");
    }
    let his = t.ok(Some(&ravi), "GET", "/orders", &[], None).await;
    assert_eq!(his["orders"].as_array().unwrap().len(), 1, "{his}");
    assert_eq!(his["orders"][0]["number"], json!(ravi_order));
    let staff_view = t.ok(Some(&member), "GET", "/orders", &[], None).await;
    assert_eq!(staff_view["orders"], json!([]), "a member who shops is a customer there: no staff reach to anyone's orders");

    // ───────────── desk_routes_refuse_customers_on_site_host ─────────────
    let manager = person(&t, "desk.s@shop.test", &["Website Manager"]).await;
    for route in ["/desk/refund-plan", "/desk/change-preview"] {
        for who in [&asha, &member] {
            let refused = t.call(Some(who), "POST", route, &[], Some(json!({"sales_order": Uuid::now_v7().to_string()}))).await;
            assert!(matches!(refused, Err(Error::Forbidden(_))), "{route} is the desk's: {refused:?}");
        }
        let desk = t.call(Some(&manager), "POST", route, &[], Some(json!({"sales_order": Uuid::now_v7().to_string()}))).await;
        assert!(!matches!(desk, Err(Error::Forbidden(_)) | Err(Error::Unauthorized(_))), "the desk's own member gets past the guard: {desk:?}");
        // The same desk member's session on the store's host is the customer self (`outside`): the desk refuses it even
        // though the person holds the desk's rights (the rights alone would let it through).
        let mut on_the_store = manager.clone();
        on_the_store.outside = true;
        let refused = t.call(Some(&on_the_store), "POST", route, &[], Some(json!({"sales_order": Uuid::now_v7().to_string()}))).await;
        assert!(matches!(refused, Err(Error::Forbidden(_))), "{route} refuses a session on the store's host: {refused:?}");
    }

    // ───────────── the public pages are the same for everyone ─────────────
    let page = |user: Option<&Ctx>, path: &str, languages: Option<&str>| {
        let mut headers = Map::new();
        headers.insert("x-ferrum-site-api".into(), json!("/api/site/site-session/commerce"));
        headers.insert("x-ferrum-site-origin".into(), json!("https://shop.example.com"));
        if let Some(l) = languages {
            headers.insert("x-ferrum-languages".into(), json!(l));
        }
        let req = SiteRequest {
            tenant,
            user: user.cloned(),
            method: "GET".into(),
            path: format!("/_site{path}"),
            query: Map::new(),
            headers,
            body: vec![],
            client_ip: "203.0.113.7".into(),
        };
        let (site, k) = (t.site.clone(), t.k.clone());
        async move {
            let r = site.handle(&k, req).await.expect("the page");
            (r.status, String::from_utf8(r.body).unwrap())
        }
    };
    for path in ["/", "/p/blue-mug", "/cart", "/account"] {
        let (a, b) = (page(None, path, None).await, page(Some(&asha), path, None).await);
        assert_eq!(a, b, "{path}: a signed-in customer is served the page as anyone, which a shared cache may keep");
    }
    let (_, account) = page(Some(&asha), "/account", None).await;
    assert!(
        account.contains(r#"data-view="account""#) && account.contains(r#"href="/_auth/sign-in?next=/account""#) && account.contains("data-account"),
        "{account}"
    );
    assert!(!account.contains("Asha Shah") && !account.contains("asha.s@example.com"), "no customer's name in a page");
    let (_, languages) = page(None, "/", Some("fr,en")).await;
    assert!(languages.contains(r#"<html lang="en""#), "the first of what the browser asked for that the store offers");

    // ───────────── the store's brand is on its pages ─────────────
    let brand = t.insert("Brand", json!({"brand_name": "Acme Shop", "primary_color": "#2f5bea"})).await;
    let settings = uid(&t.find_one("StoreSettings", json!({})).await);
    t.k.update(&t.ctx, "StoreSettings", settings, obj(json!({"brand": brand["id"]})), None).await.expect("a brand named");
    let (_, branded) = page(None, "/", None).await;
    assert!(branded.contains(&format!("/_brand/site-session/{}.css", sid(&brand))), "{branded}");

    // ───────────── signed_in_cart_gets_customer_prices ─────────────
    let inr = t.find_one("Currency", json!({"code": "INR"})).await;
    let wholesale = t.insert("PriceList", json!({"price_list_name": "Wholesale", "currency": inr["id"], "selling": true})).await;
    t.insert("ItemPrice", json!({"item": mug.to_string(), "price_list": wholesale["id"], "rate": "200"})).await;
    t.insert("Customer", json!({"customer_name": "Trade Buyer", "email": "trade.s@example.com", "default_price_list": wholesale["id"]})).await;
    let trade = customer_self("trade.s@example.com", "Trade Buyer", vec![]).await;
    let (_, view) = t.new_cart(Some(&trade), json!([{"item": "blue-mug", "qty": 1}])).await;
    assert_eq!(dec(&view["totals"]["subtotal"]), n("200"), "their own price list, not the store's 250");
    let (_, view) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
    assert_eq!(dec(&view["totals"]["subtotal"]), n("250"), "anyone else pays the store's");
    let (_, view) = t.new_cart(Some(&asha), json!([{"item": "blue-mug", "qty": 1}])).await;
    assert_eq!(dec(&view["totals"]["subtotal"]), n("250"), "a signed-in customer with no price list of their own pays the store's");
}

#[test]
fn report_choices_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(report_choices()).await.unwrap() });
}

/// K0-7: a report groups by, and shows, only what the caller may read.
async fn report_choices() {
    let Shop { t, cid, .. } = small_shop("report-choices").await;
    place(&t, json!([{"item": "blue-mug", "qty": 1}]), "k07@example.com", "Cash on Delivery", "k07-a-0001").await;
    let rule = |v: Value| serde_json::from_value::<PermissionDef>(v).unwrap();
    // Someone who runs the reports but whose rules hide an order's date and a cart's last activity.
    for r in [
        json!({"entity": "SalesOrder", "read": true, "hide": ["posting_date"]}),
        json!({"entity": "Company", "read": true}),
        json!({"entity": "Item", "read": true}),
        json!({"entity": "StoreSettings", "read": true}),
        json!({"entity": "ShoppingCart", "read": true, "hide": ["last_activity"]}),
        json!({"entity": "ItemCategory", "read": true}),
        json!({"entity": "WebsiteItem", "read": true}),
    ] {
        t.k.set_role_permission(&t.ctx, "Store Analyst", &rule(r)).await.expect("the analyst's rules");
    }
    let analyst = person(&t, "analyst.k07@shop.test", &["Store Analyst"]).await;
    let run = |who: &Ctx, name: &'static str, group: Option<&'static str>| {
        let (k, who, cid) = (t.k.clone(), who.clone(), cid.to_string());
        async move {
            let mut p: HashMap<String, String> = HashMap::from([("company".to_string(), cid)]);
            if let Some(g) = group {
                p.insert("group_by".into(), g.into());
            }
            ferrum_domain::reports::run(&k, &who, name, &p).await
        }
    };
    // a_report_refuses_grouping_by_a_field_the_caller_cannot_read
    let refused = run(&analyst, "web_sales", Some("Day")).await;
    assert!(matches!(refused, Err(Error::Forbidden(ref m)) if m.contains("posting_date")), "{refused:?}");
    run(&t.ctx, "web_sales", Some("Day")).await.expect("whoever reads the date groups by it");
    run(&analyst, "web_sales", Some("Item")).await.expect("an item's name they read");
    // a_report_s_default_falls_back_to_a_readable_grouping: none asked for, the first they may read.
    let theirs = run(&analyst, "web_sales", None).await.expect("by item");
    let names = |v: &Value| v["columns"].as_array().unwrap().iter().filter_map(|c| c["name"].as_str().map(str::to_string)).collect::<Vec<_>>();
    assert!(!names(&theirs).contains(&"day".to_string()) && names(&theirs).contains(&"name".to_string()), "{theirs}");
    let all = run(&t.ctx, "web_sales", Some("Item")).await.unwrap();
    assert_eq!(theirs["totals"]["revenue"], all["totals"]["revenue"], "the same sales, grouped by item");
    let by_default = run(&t.ctx, "web_sales", None).await.unwrap();
    assert!(names(&by_default).contains(&"day".to_string()), "whoever reads the date gets the day by default");
    // a_report_leaves_out_columns_the_caller_cannot_read
    t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
    t.sql("update e_shopping_cart set status = 'Abandoned', last_activity = now() where status = 'Open'").await;
    let carts = run(&analyst, "abandoned_carts", None).await.expect("abandoned carts");
    assert!(!names(&carts).contains(&"last_activity".to_string()) && names(&carts).contains(&"status".to_string()), "{carts}");
    assert!(carts["rows"].as_array().unwrap().iter().all(|r| r.get("last_activity").is_none()), "no activity in a row: {carts}");
    let full = run(&t.ctx, "abandoned_carts", None).await.unwrap();
    assert!(names(&full).contains(&"last_activity".to_string()) && full["rows"][0].get("last_activity").is_some(), "{full}");
}

#[test]
fn without_telecom_cash_on_delivery_is_offered_as_today_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(cash_on_delivery_without_telecom()).await.unwrap() });
}

/// COM-OTP, `without_telecom_cash_on_delivery_is_offered_as_today`: with the Telecom connector not installed the store
/// asks for no phone check, the phone-check operations refuse, and a cash-on-delivery order is placed as it always was.
async fn cash_on_delivery_without_telecom() {
    let Shop { t, .. } = small_shop("cod-without-telecom").await;
    assert_eq!(t.get_pub("/store").await["phone_check"], json!(false));
    let (cart, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
    t.cart_ok(&cart, "PUT", "/cart/details", Some(details("cod@example.com", "Asha Rao", "IN"))).await;
    let asked = t.cart(&cart, "POST", "/cart/phone-check", Some(json!({}))).await;
    assert!(asked.is_err(), "no phone check is asked for here: {asked:?}");
    let done = t.checkout(None, &cart, "cod-plain-0001", json!({"payment_method": "Cash on Delivery", "accept_terms": true})).await.expect("placed");
    let so = uid(&t.find_one("SalesOrder", json!({"number": done["order"]["number"]})).await);
    assert!(t.get("SalesOrder", so).await.get("commerce_phone_verification").is_none_or(Value::is_null));
}

#[test]
fn cash_on_delivery_needs_an_approved_verification_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(cash_on_delivery_with_telecom()).await.unwrap() });
}

/// Every job due, and those waiting for their moment too (one scenario at a time runs in this database).
async fn run_all_jobs(k: &Kernel) {
    for _ in 0..10 {
        let mut tx = k.db.system_tx().await.expect("tx");
        sqlx::query("update job set run_at = now() where status = 'queued' and run_at > now()").execute(&mut *tx).await.expect("jobs due");
        tx.commit().await.expect("commit");
        let mut ran = 0;
        while let Ok(n) = k.run_jobs_once(4).await {
            if n == 0 {
                break;
            }
            ran += n;
        }
        if ran == 0 {
            return;
        }
    }
}

/// `ctx` as a person at a screen (the platform's test kit's `at_screen`).
async fn at_screen(k: &Kernel, ctx: &Ctx) -> Ctx {
    use ferrum_kernel::zones::{Credential, Entry, Placed, Zones};
    let entry = Arc::new(Entry { zones: Arc::new(Zones::default()), placed: Placed::Nowhere, address: "10.1.2.3".into(), credential: Credential::Cookie });
    k.request_ctx_as(ctx.tenant, ctx.user, None, ctx.request_id.clone(), &entry, true).await.expect("at a screen")
}

/// The code Telecom's simulator sent for a verification, read as its sandbox console shows the text that went out.
async fn code_sent(t: &T, verification: &str) -> String {
    run_all_jobs(&t.k).await;
    let v = t.get("TelecomVerification", verification.parse().unwrap()).await;
    let role = "Telecom Manager".to_string();
    let email = format!("mgr-{}@shop.test", Uuid::now_v7().simple());
    let user = t.k.create_user(&t.ctx, &email, "Telecom Manager", None, &[role], false).await.expect("a manager");
    let mgr = t.k.load_ctx(t.ctx.tenant, user, None, "it".into()).await.expect("ctx");
    let mgr = at_screen(&t.k, &mgr).await;
    let site = t.k.hooks.site("telecom").cloned().expect("telecom's site");
    let req = SiteRequest {
        tenant: t.ctx.tenant,
        user: Some(mgr),
        method: "GET".into(),
        path: format!("/sim/messages/{}/as-sent", v["last_message"].as_str().expect("a message")),
        query: Map::new(),
        headers: Map::new(),
        body: vec![],
        client_ip: "10.1.2.3".into(),
    };
    let r = site.handle(&t.k, req).await.expect("the text as sent");
    let body: Value = serde_json::from_slice(&r.body).unwrap();
    body["text"].as_str().expect("its text").chars().filter(char::is_ascii_digit).collect()
}

/// COM-OTP, `cash_on_delivery_needs_an_approved_verification`: with Telecom and the Phone Check connector installed and
/// the store asking, cash on delivery is refused until the code sent to the cart's phone is approved; a wrong code does
/// not approve; a number changed after the check is refused; the order records the verification; one check places one
/// order (the cart reopened behind the store's back is refused a second order on the same check).
async fn cash_on_delivery_with_telecom() {
    ferrum_kernel::env::set(HashMap::from([("FERRUM_TELECOM_SIMULATOR_OPEN".to_string(), Some("true".to_string()))]));
    let k = fresh_kernel_with(true).await;
    let Shop { t, tenant, .. } =
        shop_on(k, "cod-telecom", &["commerce", "telecom", "commerce_telecom"], json!({"fiscal_year_start_month": 4, "timezone": "UTC"})).await;
    // The simulator, open on this installation, connected as the text channel by Telecom's upkeep (or by its administrator).
    ferrum_app_telecom::maintenance(&t.k, tenant).await.expect("telecom's upkeep");
    run_all_jobs(&t.k).await;
    let account = t.find_one("TelecomAccount", json!({})).await;
    if account["default_text_sender"].is_null() {
        let admin = at_screen(&t.k, &t.ctx).await;
        t.k.run_action(&admin, "TelecomAccount", uid(&account), "connect_channels", json!({"kinds": "text"})).await.expect("connect");
        run_all_jobs(&t.k).await;
    }
    let settings = t.find_one("StoreSettings", json!({})).await;
    t.k.update(&t.ctx, "StoreSettings", uid(&settings), obj(json!({"cotp_check_phone": true})), None).await.expect("the store asks");
    assert_eq!(t.get_pub("/store").await["phone_check"], json!(true));

    let phone = "+447700900300";
    let cod = json!({"payment_method": "Cash on Delivery", "accept_terms": true});
    let (cart, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
    let mut d = details("cod@example.com", "Asha Rao", "IN");
    d["phone"] = json!(phone);
    t.cart_ok(&cart, "PUT", "/cart/details", Some(d.clone())).await;
    let unchecked = t.checkout(None, &cart, "cod-tel-0001", cod.clone()).await;
    assert!(field_error(&unchecked, "phone_verification").contains("check your phone"), "{unchecked:?}");

    let asked = t.cart_ok(&cart, "POST", "/cart/phone-check", Some(json!({}))).await;
    let vid = asked["verification"].as_str().expect("a verification").to_string();
    let code = code_sent(&t, &vid).await;
    assert!(code.len() >= 4, "a code was sent: {code}");
    let wrong: String = code.chars().map(|c| if c == '9' { '0' } else { char::from(c as u8 + 1) }).collect();
    let no = t.cart_ok(&cart, "POST", "/cart/phone-check/code", Some(json!({"code": wrong}))).await;
    assert_eq!(no["approved"], json!(false), "{no}");
    let pending = t.checkout(None, &cart, "cod-tel-0002", cod.clone()).await;
    assert!(field_error(&pending, "phone_verification").contains("not been approved"), "{pending:?}");
    let yes = t.cart_ok(&cart, "POST", "/cart/phone-check/code", Some(json!({"code": code}))).await;
    assert_eq!(yes["approved"], json!(true), "{yes}");

    // The number changed after the check: refused until it is the number checked.
    let mut other = d.clone();
    other["phone"] = json!("+447700900301");
    t.cart_ok(&cart, "PUT", "/cart/details", Some(other)).await;
    let changed = t.checkout(None, &cart, "cod-tel-0003", cod.clone()).await;
    assert!(field_error(&changed, "phone_verification").contains("phone checked"), "{changed:?}");
    t.cart_ok(&cart, "PUT", "/cart/details", Some(d)).await;

    let done = t.checkout(None, &cart, "cod-tel-0004", cod.clone()).await.expect("placed once approved");
    let so = t.find_one("SalesOrder", json!({"number": done["order"]["number"]})).await;
    assert_eq!(so["commerce_phone_verification"], json!(vid), "the order records the check that approved it");

    // One check, one order: the same cart opened again behind the store's back is refused a second order on that check.
    let hash = {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(cart.as_bytes()))
    };
    t.sql(&format!("update e_shopping_cart set status = 'Open' where token_hash = '{hash}'")).await;
    let again = t.checkout(None, &cart, "cod-tel-0005", cod).await;
    assert!(field_error(&again, "phone_verification").contains("already placed an order"), "{again:?}");
    assert_eq!(t.count("SalesOrder", json!({"commerce_phone_verification": vid})).await, 1, "one order on one check");
}

// ───────────────────────────── M1a: a web order is paid through Payments ─────────────────────────────

fn run_one<F: std::future::Future<Output = ()> + Send + 'static>(scenario: F) {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario).await.unwrap() });
}

/// The order's payments as Payments holds them (the administrator reads Payments' records).
async fn intents_of(t: &T, so: Uuid) -> Vec<Doc> {
    let q = ListQuery { filters: ferrum_kernel::query::parse_filters(&json!({"source_id": so.to_string()})).unwrap(), limit: Some(50), ..Default::default() };
    t.k.list(&t.ctx, "PaymentIntent", &q).await.unwrap().rows
}

fn live(p: &Doc) -> bool {
    matches!(p["status"].as_str(), Some("Open" | "Awaiting Payer" | "Processing" | "Authorized"))
}

#[test]
fn checkout_creates_a_payment_and_the_order_is_paid_on_capture() {
    run_one(async {
        let Shop { t, .. } = small_shop("m1a-pay").await;
        let (cart, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 2}])).await;
        t.cart_ok(&cart, "PUT", "/cart/details", Some(details(GUEST, "Asha Rao", "IN"))).await;
        let body = json!({"payment_method": "fakepay", "accept_terms": true});
        let done = t.checkout(None, &cart, "m1a-pay-0001", body.clone()).await.expect("checkout");
        let total = dec(&done["order"]["totals"]["rounded_total"]);
        let so = uid(&t.find_one("SalesOrder", json!({"number": done["order"]["number"]})).await);
        let pays = intents_of(&t, so).await;
        assert_eq!(pays.len(), 1, "one payment");
        let p = &pays[0];
        assert_eq!(
            (dec(&p["amount"]), p["source_entity"].clone(), p["purpose"].clone(), p["requested_by_app"].clone()),
            (total, json!("SalesOrder"), json!("order"), json!("commerce"))
        );
        assert_eq!(t.get("SalesOrder", so).await["commerce_payment_status"], json!("Pending"));
        // The same checkout again: the same payment, no second one.
        let again = t.checkout(None, &cart, "m1a-pay-0001", body).await.expect("replayed");
        assert_eq!(again["payment"]["id"], p["id"]);
        assert_eq!(intents_of(&t, so).await.len(), 1, "the checkout repeated asks nothing new");
        pay(&t, &t.ctx, uid(p), total, "m1a-1").await;
        assert_eq!(t.get("SalesOrder", so).await["commerce_payment_status"], json!("Paid"));
        let receipt = t.find_one("PaymentEntry", json!({"payments_source_id": so.to_string()})).await;
        assert_eq!(dec(&receipt["paid_amount"]), total, "Payments booked the receipt, naming the order");
        let paid_events = |evs: Vec<Value>| evs.iter().filter(|e| e["sales_order"] == json!(so.to_string())).count();
        assert_eq!(paid_events(events(&t, "commerce.order_paid").await), 1, "order_paid once");
        // Payments' event handed out again (a redelivery): claimed already, nothing changes.
        t.sql("update outbox set dispatched_at = null where topic like 'payments.intent_%'").await;
        settle(&t).await;
        assert_eq!(paid_events(events(&t, "commerce.order_paid").await), 1, "a repeated event changes nothing");
    });
}

#[test]
fn web_status_follows_payments_and_gift_cards() {
    run_one(async {
        let (shop, _kind, code, account) = card_shop("m1a-card").await;
        let t = &shop.t;
        let card = |a: Uuid| async move { t.get("StoredValueAccount", a).await };
        // A tee (472 with tax and delivery) against a card of 500: the card holds 500? No: buy two tees so the card holds part.
        let (cart, _) = t.new_cart(None, json!([{"item": "logo-tee", "qty": 2}])).await;
        t.cart_ok(&cart, "PUT", "/cart/details", Some(details("split@example.com", "Split", "IN"))).await;
        let done = t
            .checkout(None, &cart, "m1a-card-0001", json!({"payment_method": "fakepay", "accept_terms": true, "gift_card": {"code": code}}))
            .await
            .expect("checkout");
        let so = uid(&t.find_one("SalesOrder", json!({"number": done["order"]["number"]})).await);
        assert_eq!(t.get("SalesOrder", so).await["commerce_payment_status"], json!("Pending"));
        assert_eq!(dec(&card(account).await["held"]), n("500"), "the card holds its part");
        let first: Uuid = done["payment"]["id"].as_str().unwrap().parse().unwrap();
        fail_payment(t, first).await;
        assert_eq!(t.get("SalesOrder", so).await["commerce_payment_status"], json!("Failed"));
        assert_eq!(dec(&card(account).await["held"]), n("0"), "the hold is let go when nothing is live");
        // Paid again (n = 2), without the card now: the whole is asked and taken.
        let token = done["order_token"].as_str().unwrap();
        let retry = t
            .ok(
                None,
                "POST",
                "/orders/pay",
                &[],
                Some(json!({"number": done["order"]["number"], "email": "split@example.com", "token": token, "payment_method": "fakepay"})),
            )
            .await;
        let second: Uuid = retry["payment"]["id"].as_str().unwrap().parse().unwrap();
        assert_ne!(second, first);
        pay(t, &t.ctx, second, Decimal::ZERO, "m1a-card-2").await;
        assert_eq!(t.get("SalesOrder", so).await["commerce_payment_status"], json!("Paid"));
    });
}

#[test]
fn an_edit_asks_the_balance_only_after_the_old_payment_ends() {
    run_one(async {
        let Shop { t, .. } = small_shop("m1a-edit").await;
        let a = place(&t, json!([{"item": "blue-mug", "qty": 1}]), GUEST, "fakepay", "m1a-edit-0001").await;
        settle(&t).await;
        let line = t.get("SalesOrder", a.so).await["items"][0]["idx"].clone();
        t.k.run_action(&t.ctx, "SalesOrder", a.so, "web_update_items", json!({"changes": [{"line": line, "qty": "2"}], "notify": "No"}))
            .await
            .expect("changed");
        let order = t.get("SalesOrder", a.so).await;
        let total = dec(&order["rounded_total"]);
        // The old payment is closing; nothing new is asked while it is.
        let pays = intents_of(&t, a.so).await;
        assert_eq!(pays.iter().filter(|p| live(p)).count(), 1, "no second live payment while the first closes: {pays:?}");
        assert_eq!(dec(&order["commerce_balance_due"]), total, "the balance waits on the order");
        // Payments confirms the void: the balance is asked now, once.
        settle(&t).await;
        let pays = intents_of(&t, a.so).await;
        let asked: Vec<&Doc> = pays.iter().filter(|p| live(p)).collect();
        assert_eq!(asked.len(), 1, "{pays:?}");
        assert_eq!((dec(&asked[0]["amount"]), asked[0]["purpose"].clone()), (total, json!("balance:2")));
        assert!(t.get("SalesOrder", a.so).await["commerce_balance_due"].is_null());
    });
}

#[test]
fn an_unpaid_order_is_cancelled_only_after_reading_its_payment() {
    run_one(async {
        let Shop { t, .. } = small_shop("m1a-unpaid").await;
        let settings = t.find_one("StoreSettings", json!({})).await;
        t.k.update(&t.ctx, "StoreSettings", uid(&settings), obj(json!({"cancel_unpaid_orders": true})), None).await.unwrap();
        let paid = place(&t, json!([{"item": "blue-mug", "qty": 1}]), GUEST, "fakepay", "m1a-unpaid-0001").await;
        settle(&t).await;
        // Taken at the provider, but neither Payments' read-back nor its event has reached Commerce.
        kit().fake.pay(&chosen(paid.request.unwrap(), 1));
        let mgr = payments_manager(&t).await;
        t.k.run_action(&mgr, "PaymentIntent", paid.request.unwrap(), "sync", Value::Null).await.expect("sync");
        t.sql(&format!("update e_sales_order set updated_at = now() - interval '20 minutes' where id = '{}'", paid.so)).await;
        ferrum_app_commerce::maintenance(&t.k, t.ctx.tenant).await.expect("upkeep");
        let so = t.get("SalesOrder", paid.so).await;
        assert_eq!((so["docstatus"].clone(), so["commerce_payment_status"].clone()), (json!(1), json!("Paid")), "read, not guessed: not cancelled");
        // Really expired: cancelled, its stock released.
        let before = t.available("blue-mug").await;
        let lost = place(&t, json!([{"item": "blue-mug", "qty": 1}]), "lost@example.com", "fakepay", "m1a-unpaid-0002").await;
        expire_payment(&t, lost.request.unwrap()).await;
        assert_eq!(t.get("SalesOrder", lost.so).await["docstatus"], json!(2));
        assert_eq!(t.available("blue-mug").await, before);
    });
}

#[test]
fn advances_reach_the_invoice_whenever_the_receipt_posts() {
    run_one(async {
        let Shop { t, .. } = small_shop("m1a-advance").await;
        // (a) Paid, then invoiced: the receipt is applied when the invoice is submitted.
        let a = place(&t, json!([{"item": "blue-mug", "qty": 1}]), GUEST, "fakepay", "m1a-adv-0001").await;
        pay(&t, &t.ctx, a.request.unwrap(), a.total, "adv-a").await;
        let shipped = t.k.run_action(&t.ctx, "SalesOrder", a.so, "web_ship", json!({"notify": "No"})).await.expect("shipped and invoiced");
        let si = t.get("SalesInvoice", uid(shipped["sales_invoice"].as_object().unwrap())).await;
        assert_eq!(dec(&si["outstanding_amount"]), Decimal::ZERO);
        // (b) Invoiced first (cash on delivery), the receipt posted after: applied when Payments says it posted.
        let b = place(&t, json!([{"item": "blue-mug", "qty": 1}]), "cod@example.com", "Cash on Delivery", "m1a-adv-0002").await;
        t.k.run_action(&t.ctx, "SalesOrder", b.so, "web_ship", json!({"notify": "No", "invoice": "No"})).await.expect("shipped");
        let made = t.k.run_action(&t.ctx, "SalesOrder", b.so, "web_invoice", json!({})).await.expect("invoiced");
        let si_b = uid(made["sales_invoice"].as_object().unwrap());
        assert!(dec(&t.get("SalesInvoice", si_b).await["outstanding_amount"]) > Decimal::ZERO, "nothing received yet");
        pay(&t, &t.ctx, b.request.unwrap(), b.total, "adv-b").await;
        assert_eq!(dec(&t.get("SalesInvoice", si_b).await["outstanding_amount"]), Decimal::ZERO, "applied on movement_posted");
    });
}

#[test]
fn a_method_without_a_payment_account_is_not_offered() {
    run_one(async {
        let Shop { t, .. } = small_shop("m1a-methods").await;
        let settings = t.find_one("StoreSettings", json!({})).await;
        let without = json!([{"gateway": "Manual", "label": "Bank transfer", "enabled": true}]);
        let refused = t.k.update(&t.ctx, "StoreSettings", uid(&settings), obj(json!({"payment_methods": without})), None).await;
        match refused {
            Err(Error::Validation(f)) => assert!(f.iter().any(|e| e.field == "pay_account" && e.message.contains("choose the payment account")), "{f:?}"),
            other => panic!("a method without a payment account is refused: {other:?}"),
        }
        // An old workspace's method (no account, written before this release): left out of what checkout offers.
        t.sql("update e_store_settings__payment_methods set pay_account = null where gateway = 'fakepay'").await;
        let store = t.get_pub("/store").await;
        assert!(store["payment_methods"].as_array().unwrap().iter().all(|m| m["gateway"] != json!("fakepay")), "{store}");
        let (cart, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
        t.cart_ok(&cart, "PUT", "/cart/details", Some(details(GUEST, "Asha Rao", "IN"))).await;
        let r = t.checkout(None, &cart, "m1a-methods-1", json!({"payment_method": "fakepay", "accept_terms": true})).await;
        assert!(field_error(&r, "payment_method").contains("choose how to pay"), "{r:?}");
    });
}

#[test]
fn capture_on_shipment() {
    run_one(async {
        let Shop { t, .. } = small_shop("m1a-held").await;
        let a = place(&t, json!([{"item": "blue-mug", "qty": 2}]), GUEST, "heldpay", "m1a-held-0001").await;
        pay(&t, &t.ctx, a.request.unwrap(), a.total, "held-1").await;
        assert_eq!(t.get("SalesOrder", a.so).await["commerce_payment_status"], json!("Authorized"), "held, not taken");
        let line = t.get("SalesOrder", a.so).await["items"][0]["id"].clone();
        t.k.run_action(&t.ctx, "SalesOrder", a.so, "web_ship", json!({"lines": [{"line": line, "qty": "1"}], "notify": "No", "invoice": "No"}))
            .await
            .expect("first parcel");
        t.k.run_action(&t.ctx, "SalesOrder", a.so, "web_ship", json!({"notify": "No", "invoice": "No"})).await.expect("second parcel");
        let route = format!("POST /payments/{}/capture", chosen(a.request.unwrap(), 1));
        assert_eq!(kit().fake.calls(&route), 1, "one capture, asked at the first shipment");
        settle(&t).await;
        assert_eq!(t.get("SalesOrder", a.so).await["commerce_payment_status"], json!("Paid"));
    });
}

#[test]
fn packages_are_valid_without_payment_requests() {
    let packages = ferrum_app_commerce::packages().expect("the three packages load");
    assert_eq!(packages.len(), 3);
    for p in &packages {
        for e in &p.entities {
            assert!(!matches!(e.name.as_str(), "PaymentRequest" | "PaymentException"), "{} still declares {}", p.name(), e.name);
        }
    }
    let commerce = packages.iter().find(|p| p.name() == "commerce").unwrap();
    assert!(commerce.manifest.uses.iter().any(|u| u.capability == "payments.payment_intent.create"), "Commerce asks Payments through uses");
}

// ───────────────────────────── M1b: refunds and returns go back through Payments ─────────────────────────────

/// Commerce's grant in Payments to approve its own refunds on the card account (an administrator at a screen).
async fn grant_refunds(t: &T, account: Uuid, up_to: &str, per_day: &str) {
    t.k.insert(&t.ctx, "PaymentGrant", obj(json!({"account": account, "app": "commerce", "grant": "Approve Its Refunds", "up_to": up_to, "per_day": per_day})))
        .await
        .expect("the grant");
}

/// A paid and shipped (invoiced) order of two mugs on the card account.
async fn paid_and_shipped(t: &T, key: &str) -> Placed {
    let a = place(t, json!([{"item": "blue-mug", "qty": 2}]), GUEST, "fakepay", key).await;
    pay(t, &t.ctx, a.request.unwrap(), a.total, key).await;
    t.k.run_action(&t.ctx, "SalesOrder", a.so, "web_ship", json!({"notify": "No"})).await.expect("shipped and invoiced");
    a
}

async fn return_one(t: &T, who: &Ctx, so: Uuid) -> ferrum_kernel::Result<(Uuid, Value)> {
    let line = t.get("SalesOrder", so).await["items"][0]["id"].clone();
    let reason = t.insert("ReturnReason", json!({"reason": format!("Changed mind {}", Uuid::now_v7().simple()), "restock": true})).await;
    let r =
        t.k.insert(
            who,
            "OrderRefund",
            obj(json!({"sales_order": so.to_string(), "kind": "Return", "reason": reason["id"], "lines": [{"sales_order_line": line, "qty": "1"}]})),
        )
        .await?;
    let rid = uid(&r);
    let out = t.k.run_action(who, "OrderRefund", rid, "approve_refund", json!({})).await?;
    Ok((rid, out))
}

#[test]
fn a_return_books_goods_then_refunds_through_payments() {
    run_one(async {
        let Shop { t, .. } = small_shop("m1b-return").await;
        let pk = kit();
        grant_refunds(&t, pk.card, "10000", "50000").await;
        let a = paid_and_shipped(&t, "m1b-ret-1").await;
        let (rid, out) = return_one(&t, &t.ctx, a.so).await.expect("approved at a screen");
        assert_eq!(out["status"], json!("Approved"), "{out}");
        let r = t.get("OrderRefund", rid).await;
        assert!(r["credit_note"].is_string() && r["delivery_note"].is_string(), "the goods' books come first: {r:?}");
        let pr: Uuid = r["payments_refund"].as_str().expect("asked of Payments").parse().unwrap();
        let p = t.get("PaymentRefund", pr).await;
        assert_eq!((p["status"].clone(), dec(&p["amount"]), p["credit_note"].clone()), (json!("Approved"), dec(&r["amount"]), r["credit_note"].clone()));
        settle(&t).await;
        let r = t.get("OrderRefund", rid).await;
        assert_eq!(r["status"], json!("Refunded"), "Payments' refund_succeeded, read back, finishes it: {r:?}");
        assert_eq!(
            dec(&t.get("SalesInvoice", uid(r["credit_note"].as_str().map(|c| json!({"id": c})).unwrap().as_object().unwrap())).await["outstanding_amount"]),
            Decimal::ZERO
        );
        assert_eq!(t.get("SalesOrder", a.so).await["commerce_payment_status"], json!("Partly Refunded"));
        assert_eq!(
            t.count("JournalEntry", json!({"remark": format!("Refund {} of web order {}", r["number"].as_str().unwrap(), a.number)})).await,
            0,
            "Commerce books no money out"
        );
        // Not at a screen (an API key's context): refused.
        let key = t.k.load_ctx(t.ctx.tenant, t.ctx.user, None, "api".into()).await.unwrap();
        let refused = return_one(&t, &key, a.so).await;
        assert!(matches!(refused, Err(Error::Forbidden(ref m)) if m.contains("at a screen")), "{refused:?}");
    });
}

#[test]
fn a_return_without_the_grant_waits_in_payments() {
    run_one(async {
        let Shop { t, .. } = small_shop("m1b-nogrant").await;
        let a = paid_and_shipped(&t, "m1b-ng-1").await;
        let (rid, out) = return_one(&t, &t.ctx, a.so).await.expect("approved");
        assert_eq!(out["waiting"], json!("Waiting for approval in Payments"), "{out}");
        let r = t.get("OrderRefund", rid).await;
        assert_eq!((r["status"].clone(), r["decision_note"].clone()), (json!("Approved"), json!("Waiting for approval in Payments")));
        let p = t.get("PaymentRefund", r["payments_refund"].as_str().unwrap().parse().unwrap()).await;
        assert_eq!(p["status"], json!("Requested"), "a person decides it in Payments");
        let declined = t.k.run_action(&t.ctx, "OrderRefund", rid, "decline", json!({})).await;
        assert!(matches!(declined, Err(Error::Invalid(ref m)) if m.contains("decline it in Payments")), "{declined:?}");
    });
}

#[test]
fn a_cancellation_refunds_each_payment_once() {
    run_one(async {
        let Shop { t, .. } = small_shop("m1b-cancel").await;
        let pk = kit();
        grant_refunds(&t, pk.card, "10000", "50000").await;
        let a = place(&t, json!([{"item": "blue-mug", "qty": 1}]), GUEST, "fakepay", "m1b-can-1").await;
        pay(&t, &t.ctx, a.request.unwrap(), a.total, "m1b-can-1").await;
        // An edit that owes more: the balance is a second payment.
        let line = t.get("SalesOrder", a.so).await["items"][0]["idx"].clone();
        t.k.run_action(&t.ctx, "SalesOrder", a.so, "web_update_items", json!({"changes": [{"line": line, "qty": "2"}], "notify": "No"}))
            .await
            .expect("changed");
        settle(&t).await;
        let balance = intents_of(&t, a.so).await.into_iter().find(live).expect("the balance asked");
        pay(&t, &t.ctx, uid(&balance), Decimal::ZERO, "m1b-can-2").await;
        let first = t.k.run_action(&t.ctx, "SalesOrder", a.so, "web_cancel", json!({})).await.expect("cancelled");
        assert_eq!(first["refunds"].as_array().unwrap().len(), 2, "one refund per payment: {first}");
        let again = t.k.run_action(&t.ctx, "SalesOrder", a.so, "web_cancel", json!({})).await;
        assert!(again.is_err(), "each payment once: {again:?}");
        settle(&t).await;
        settle(&t).await;
        assert_eq!(t.count("PaymentRefund", json!({})).await, 2, "two refunds in Payments, each once");
        let so = t.get("SalesOrder", a.so).await;
        assert_eq!((so["docstatus"].clone(), so["commerce_payment_status"].clone()), (json!(2), json!("Refunded")));
    });
}

#[test]
fn a_refund_failed_at_the_provider_shows_on_the_order_refund() {
    run_one(async {
        let Shop { t, .. } = small_shop("m1b-failed").await;
        let pk = kit();
        grant_refunds(&t, pk.card, "10000", "50000").await;
        let a = paid_and_shipped(&t, "m1b-fail-1").await;
        pk.fake.fault(
            "POST /refunds",
            fakepay::Fault::Answer(400, json!({"error": {"type": "invalid_request", "message": "the card was closed", "code": "card_closed"}})),
        );
        let (rid, _) = return_one(&t, &t.ctx, a.so).await.expect("approved");
        settle(&t).await;
        let r = t.get("OrderRefund", rid).await;
        assert_eq!(r["status"], json!("Refund Failed"), "{r:?}");
        assert!(r["refund_error"].is_string());
        let dead = r["payments_refund"].clone();
        assert!(dead.is_null(), "the failed refund is let go of: {r:?}");
        // Approved again: a NEW refund in Payments under the next attempt's key (the gate does not replay the dead one).
        pk.fake.fault("POST /refunds", fakepay::Fault::Pass);
        t.k.run_action(&t.ctx, "OrderRefund", rid, "approve_refund", json!({})).await.expect("approved again");
        let again = t.get("OrderRefund", rid).await;
        assert_eq!(again["payments_attempt"], json!(1));
        let second = again["payments_refund"].as_str().expect("asked anew").to_string();
        assert_eq!(t.count("PaymentRefund", json!({})).await, 2, "two refunds in Payments: the dead one and the new one");
        settle(&t).await;
        let done = t.get("OrderRefund", rid).await;
        assert_eq!((done["status"].clone(), done["payments_refund"].clone()), (json!("Refunded"), json!(second)), "the new refund is the one read back");
    });
}

#[test]
fn gift_card_refunds_unchanged() {
    run_one(async {
        let (shop, _kind, code, account) = card_shop("m1b-card").await;
        let t = &shop.t;
        let (cart, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
        t.cart_ok(&cart, "PUT", "/cart/details", Some(details("card@example.com", "Card", "IN"))).await;
        let done = t.checkout(None, &cart, "m1b-card-0001", json!({"accept_terms": true, "gift_card": {"code": code}})).await.expect("paid by the card");
        let so = uid(&t.find_one("SalesOrder", json!({"number": done["order"]["number"]})).await);
        assert!(intents_of(t, so).await.is_empty(), "a card alone asks Payments for nothing");
        let before = dec(&t.get("StoredValueAccount", account).await["balance"]);
        t.k.run_action(&t.ctx, "SalesOrder", so, "web_ship", json!({"notify": "No"})).await.expect("shipped");
        let (rid, _) = return_one(t, &t.ctx, so).await.expect("the card's part goes back");
        let r = t.get("OrderRefund", rid).await;
        assert_eq!((r["status"].clone(), r["payment"].clone()), (json!("Refunded"), Value::Null), "{r:?}");
        assert!(dec(&t.get("StoredValueAccount", account).await["balance"]) > before, "back onto the card");
        assert_eq!(t.count("PaymentRefund", json!({})).await, 0, "no refund in Payments for the card's part");
    });
}

// ───────────────────────────── S3-7: store subscriptions through Finance's operations ─────────────────────────────

/// A coffee club sold as a monthly plan, and a signed-in shopper.
async fn coffee(slug: &str) -> (Shop, Uuid, Ctx) {
    let shop = shop_with(slug, &["commerce", "finance", "commerce_subscriptions"]).await;
    let t = &shop.t;
    let inr = t.find_one("Currency", json!({"code": "INR"})).await;
    let club = uid(&t
        .insert(
            "Item",
            json!({"item_code": "CLUB", "item_name": "Coffee Club", "item_group": shop.products["id"], "stock_uom": shop.nos["id"], "is_stock_item": false}),
        )
        .await);
    t.insert("ItemPrice", json!({"item": club.to_string(), "price_list": shop.selling["id"], "rate": "300"})).await;
    let plan = uid(&t
        .insert(
            "SubscriptionPlan",
            json!({"plan_name": "Coffee Monthly", "item": club.to_string(), "currency": inr["id"], "price": "300", "billing_interval": "Month"}),
        )
        .await);
    t.insert("WebsiteItem", json!({"item": club.to_string(), "published": true, "csub_plan": plan.to_string()})).await;
    let u = t.k.create_user(&t.ctx, &format!("mira@{slug}.test"), "Customer", Some("Correct-Horse-9"), &[], false).await.unwrap();
    let mut mira = t.k.load_ctx(t.ctx.tenant, u, None, "portal".into()).await.unwrap();
    mira.outside = true;
    (shop, plan, mira)
}

async fn subscribe(t: &T, who: &Ctx, key: &str, qty: &str) -> (Uuid, Value) {
    let (cart, _) = t.new_cart(Some(who), json!([{"item": "coffee-club", "qty": qty}])).await;
    t.ok(Some(who), "PUT", "/cart/details", &[("x-cart-token", cart.as_str())], Some(details(&who.email, "Mira Shah", "IN"))).await;
    let done = t.checkout(Some(who), &cart, key, json!({"payment_method": "fakepay", "accept_terms": true})).await.expect("checkout");
    (uid(&t.find_one("SalesOrder", json!({"number": done["order"]["number"]})).await), done)
}

#[test]
fn a_web_order_starts_one_subscription_through_finance() {
    run_one(async {
        let (Shop { t, .. }, plan, mira) = coffee("s37-start").await;
        let (so, _) = subscribe(&t, &mira, "s37-start-1", "2").await;
        let subs =
            t.k.list(
                &t.ctx,
                "Subscription",
                &ListQuery { filters: ferrum_kernel::query::parse_filters(&json!({"csub_sales_order": so.to_string()})).unwrap(), ..Default::default() },
            )
            .await
            .unwrap()
            .rows;
        assert_eq!(subs.len(), 1, "one subscription for the line");
        let sub = t.get("Subscription", uid(&subs[0])).await;
        assert_eq!((sub["plans"][0]["plan"].clone(), dec(&sub["plans"][0]["qty"]), sub["autopay"].clone()), (json!(plan.to_string()), n("2"), json!(false)));
        // Made by Finance's operation under Commerce's key for the line: a receipt of it, none written by Commerce directly.
        let mut tx = t.k.db.tenant_tx(t.ctx.tenant).await.unwrap();
        let keyed: i64 = sqlx::query_scalar("select count(*) from logic_effect where tenant_id = $1 and effect_key like $2")
            .bind(t.ctx.tenant)
            .bind(format!("%sub:{so}:%"))
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(keyed, 1, "finance.subscription.create once, under sub:{{order}}:{{line}}");
    });
}

#[test]
fn renewals_are_not_asked_when_autopay_is_on() {
    run_one(async {
        let (Shop { t, .. }, _plan, mira) = coffee("s37-autopay").await;
        let (so, done) = subscribe(&t, &mira, "s37-auto-1", "1").await;
        pay(&t, &t.ctx, done["payment"]["id"].as_str().unwrap().parse().unwrap(), Decimal::ZERO, "auto-1").await;
        let sub = uid(&t.find_one("Subscription", json!({"csub_sales_order": so.to_string()})).await);
        t.k.update(&t.ctx, "Subscription", sub, obj(json!({"autopay": true})), None).await.expect("autopay");
        let today = chrono::Utc::now().date_naive();
        t.k.update(&t.ctx, "Subscription", sub, obj(json!({"prepaid_until": (today - chrono::Duration::days(1)).to_string()})), None).await.expect("due");
        t.k.run_action(&t.ctx, "Subscription", sub, "generate_invoices", json!({})).await.expect("renewal invoiced");
        let invoice = t.find_one("SalesInvoice", json!({"fin_subscription": sub.to_string()})).await;
        let asked = t.count("PaymentIntent", json!({"source_id": sid(&invoice)})).await;
        let collects = t.ctx.schema.packages.iter().any(|p| p == "finance_payments");
        assert_eq!(asked, usize::from(!collects), "asked by the store only when Finance does not collect it itself");
    });
}

#[test]
fn store_customers_cancel_at_period_end_through_the_operation() {
    run_one(async {
        let (Shop { t, .. }, _plan, mira) = coffee("s37-cancel").await;
        let (so, _) = subscribe(&t, &mira, "s37-cancel-1", "1").await;
        let sub = t.get("Subscription", uid(&t.find_one("Subscription", json!({"csub_sales_order": so.to_string()})).await)).await;
        let number = sub["number"].as_str().unwrap();
        let other = {
            let u = t.k.create_user(&t.ctx, "omar@s37-cancel.test", "Customer", Some("Correct-Horse-9"), &[], false).await.unwrap();
            let mut c = t.k.load_ctx(t.ctx.tenant, u, None, "portal".into()).await.unwrap();
            c.outside = true;
            c
        };
        let theirs = t.call(Some(&other), "POST", &format!("/subscriptions/{number}/cancel"), &[("idempotency-key", "omar-0001")], Some(json!({}))).await;
        assert!(matches!(theirs, Err(Error::NotFound(_))), "another shopper's subscription is not found: {theirs:?}");
        let today = chrono::Utc::now().date_naive();
        t.ok(Some(&mira), "POST", &format!("/subscriptions/{number}/cancel"), &[("idempotency-key", "mira-0001")], Some(json!({"date": today.to_string()})))
            .await;
        let after = t.get("Subscription", uid(&sub)).await;
        assert_ne!(after["cancellation_date"], json!(today.to_string()), "the body's date never reaches Finance");
        assert!(after["cancel_at_period_end"] == json!(true) || after["cancellation_date"] == sub["prepaid_until"], "{after:?}");
    });
}

#[test]
fn holds_replaces_entitled() {
    run_one(async {
        let (Shop { t, .. }, plan, mira) = coffee("s37-holds").await;
        let (so, done) = subscribe(&t, &mira, "s37-holds-1", "1").await;
        pay(&t, &t.ctx, done["payment"]["id"].as_str().unwrap().parse().unwrap(), Decimal::ZERO, "holds-1").await;
        let customer: Uuid = t.get("SalesOrder", so).await["customer"].as_str().unwrap().parse().unwrap();
        let access = uid(&t.find_one("SubscriptionAccess", json!({"plan": plan.to_string()})).await);
        let mut tx = t.k.db.tenant_tx(t.ctx.tenant).await.unwrap();
        assert!(ferrum_app_commerce::holds(&t.k, &t.ctx, &mut tx, customer, access).await.unwrap(), "Finance says the customer holds it");
        let stranger: Uuid = uid(&t.insert("Customer", json!({"customer_name": "Stranger"})).await);
        assert!(!ferrum_app_commerce::holds(&t.k, &t.ctx, &mut tx, stranger, access).await.unwrap());
        tx.commit().await.unwrap();
    });
}

#[test]
fn without_finance_store_subscriptions_is_left_out() {
    run_one(async {
        let Shop { t, .. } = small_shop("s37-without").await;
        let u = t.k.create_user(&t.ctx, "mira@s37-without.test", "Customer", Some("Correct-Horse-9"), &[], false).await.unwrap();
        let mira = t.k.load_ctx(t.ctx.tenant, u, None, "portal".into()).await.unwrap();
        assert!(matches!(t.call(Some(&mira), "GET", "/subscriptions", &[], None).await, Err(Error::NotFound(_))));
        let mut tx = t.k.db.tenant_tx(t.ctx.tenant).await.unwrap();
        assert!(!ferrum_app_commerce::holds(&t.k, &t.ctx, &mut tx, Uuid::now_v7(), Uuid::now_v7()).await.unwrap(), "no Finance, no access");
        tx.commit().await.unwrap();
    });
}

// ───────────────────────────── commerce-routes: the desk's previews are dry runs ─────────────────────────────

#[test]
fn a_preview_leaves_no_receipt() {
    run_one(async {
        let Shop { t, .. } = small_shop("routes-dry").await;
        let a = place(&t, json!([{"item": "blue-mug", "qty": 1}]), GUEST, "fakepay", "routes-dry-1").await;
        pay(&t, &t.ctx, a.request.unwrap(), a.total, "routes-1").await;
        let counted = |sql: &'static str| {
            let t = &t;
            async move {
                let mut tx = t.k.db.tenant_tx(t.ctx.tenant).await.unwrap();
                let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).bind(t.ctx.tenant).fetch_one(&mut *tx).await.unwrap();
                tx.commit().await.unwrap();
                n
            }
        };
        let receipts = "select count(*) from logic_effect where tenant_id = $1";
        let outbox = "select count(*) from outbox where tenant_id = $1";
        let (r0, o0) = (counted(receipts).await, counted(outbox).await);
        let line = t.get("SalesOrder", a.so).await["items"][0]["idx"].clone();
        let preview = t
            .ok(Some(&t.ctx), "POST", "/desk/change-preview", &[], Some(json!({"sales_order": a.so.to_string(), "changes": [{"line": line, "qty": "2"}]})))
            .await;
        assert_eq!(preview["preview"], json!(true), "{preview}");
        let plan = t.ok(Some(&t.ctx), "POST", "/desk/refund-plan", &[], Some(json!({"sales_order": a.so.to_string(), "kind": "Cancellation"}))).await;
        assert!(plan.get("payable").is_some(), "{plan}");
        assert_eq!((counted(receipts).await, counted(outbox).await), (r0, o0), "a dry run keeps no receipt and sends no event");
        assert_eq!(intents_of(&t, a.so).await.len(), 1, "nor asks Payments for anything");
        assert_eq!(t.count("OrderRefund", json!({"sales_order": a.so.to_string()})).await, 0);
    });
}

#[test]
fn the_desk_previews_are_no_debt() {
    // Both desk previews run the declared operation itself (`Invocation::dry_run`), so agent_parity lists no write route
    // of Commerce outside the gate but the public and portal ones.
    let site = include_str!("../src/site.rs");
    for route in [r#"["desk", "refund-plan"]"#, r#"["desk", "change-preview"]"#] {
        let at = site.find(route).unwrap_or_else(|| panic!("{route} is a route"));
        let arm = &site[at..at + 900];
        assert!(arm.contains(".dry_run()"), "{route} runs its operation as a dry run");
    }
    assert!(!site.contains("edit::preview") && !site.contains("refund::plan("), "the previews' own code is gone");
}

// ───────────────────────────── COM-T6: wrong coupon codes counted; a guard before the first cart ─────────────────────────────

/// A storefront request from `ip` (the test's `call` always comes from one address).
async fn from_ip(t: &T, ip: &str, method: &str, path: &str, headers: &[(&str, &str)], body: Value) -> Res {
    let req = SiteRequest {
        tenant: t.ctx.tenant,
        user: None,
        method: method.into(),
        path: path.into(),
        query: Map::new(),
        headers: headers.iter().map(|(k, v)| (k.to_string(), json!(v))).collect(),
        body: body.to_string().into_bytes(),
        client_ip: ip.into(),
    };
    let resp = t.site.handle(&t.k, req).await?;
    Ok(serde_json::from_slice(&resp.body).expect("json body"))
}

#[test]
fn wrong_coupon_codes_are_counted_on_both_paths() {
    run_one(async {
        let Shop { t, .. } = small_shop("t6-coupons").await;
        let (a, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
        for n in 0..20 {
            let r = from_ip(&t, "198.51.100.7", "PUT", "/cart/coupon", &[("x-cart-token", a.as_str())], json!({"code": format!("NOPE{n}")})).await;
            assert!(!matches!(r, Err(Error::TooManyRequests(_))), "the {n}th wrong code answers with the coupon's words: {r:?}");
        }
        let r = from_ip(&t, "198.51.100.7", "PUT", "/cart/coupon", &[("x-cart-token", a.as_str())], json!({"code": "NOPE21"})).await;
        assert!(matches!(r, Err(Error::TooManyRequests(ref m)) if m == "too many wrong codes: try again in an hour"), "{r:?}");
        let right = from_ip(&t, "198.51.100.7", "PUT", "/cart/coupon", &[("x-cart-token", a.as_str())], json!({"code": "MUG10"})).await;
        assert!(matches!(right, Err(Error::TooManyRequests(_))), "counted out: refused before the code is looked up: {right:?}");
        let (b, _) = t.new_cart(None, json!([{"item": "blue-mug", "qty": 1}])).await;
        let other = from_ip(&t, "203.0.113.99", "PUT", "/cart/coupon", &[("x-cart-token", b.as_str())], json!({"code": "NOPE"})).await;
        assert!(!matches!(other, Err(Error::TooManyRequests(_))), "another network is not counted out: {other:?}");
        // Through the gate (staff, agents): per cart.
        let staff = t.find_one("ShoppingCart", json!({"token_hash": { use sha2::Digest; hex::encode(sha2::Sha256::digest(b.as_bytes())) }})).await;
        let op = |code: String, n: usize| {
            let (t, id) = (&t, uid(&staff));
            async move {
                t.k.invoke(
                    &t.ctx,
                    ferrum_kernel::capability::Invocation::new("commerce.shopping_cart.apply_code", json!({"id": id, "params": {"code": code}}))
                        .key(format!("t6-{n}")),
                )
                .await
            }
        };
        for n in 1..20 {
            assert!(!matches!(op(format!("BAD{n}"), n).await, Err(Error::TooManyRequests(_))));
        }
        assert!(matches!(op("BAD21".into(), 21).await, Err(Error::TooManyRequests(_))), "the cart's 21st guess is refused");
    });
}

#[test]
fn the_storefronts_first_cart_needs_a_solved_challenge() {
    run_one(async {
        let Shop { t, .. } = small_shop("t6-guard").await;
        let none = t.call(None, "POST", "/cart", &[], Some(json!({"items": [{"item": "blue-mug", "qty": 1}]}))).await;
        assert!(field_error(&none, "guard").contains("challenge"), "{none:?}");
        let guard = t.solved().await;
        let made = t.ok(None, "POST", "/cart", &[], Some(json!({"items": [{"item": "blue-mug", "qty": 1}], "guard": guard.clone(), "website": ""}))).await;
        let token = made["token"].as_str().expect("a cart").to_string();
        let spent = t.call(None, "POST", "/cart", &[], Some(json!({"items": [], "guard": guard, "website": ""}))).await;
        assert!(spent.is_err(), "a token is used once: {spent:?}");
        let before = t.count("ShoppingCart", json!({})).await;
        let spam = t
            .ok(
                None,
                "POST",
                "/cart",
                &[],
                Some(json!({"items": [{"item": "blue-mug", "qty": 1}], "guard": t.solved().await, "website": "http://spam.example"})),
            )
            .await;
        assert!(spam["token"].is_null(), "answered as if made: {spam}");
        assert_eq!(t.count("ShoppingCart", json!({})).await, before, "and nothing was made");
        let more = t.cart(&token, "POST", "/cart/items", Some(json!({"item": "logo-tee"}))).await;
        assert!(more.is_ok(), "a cart that exists needs no guard: {more:?}");
    });
}

// ───────────────────────────── COM-API-1: the store's operations for custom frontends and agents ─────────────────────────────

/// An agent-style caller: an API key's context of a store manager (not at a screen).
async fn agent(t: &T) -> Ctx {
    let u =
        t.k.create_user(&t.ctx, &format!("agent-{}@shop.test", Uuid::now_v7().simple()), "Agent", None, &["Website Manager".to_string()], false).await.unwrap();
    t.k.load_ctx(t.ctx.tenant, u, None, "api".into()).await.unwrap()
}

async fn op(t: &T, who: &Ctx, capability: &str, input: Value, key: Option<&str>) -> ferrum_kernel::Result<ferrum_kernel::capability::Receipt> {
    let mut inv = ferrum_kernel::capability::Invocation::new(capability, input);
    if let Some(key) = key {
        inv = inv.key(key);
    }
    t.k.invoke(who, inv).await
}

/// A cart started and filled by operations only.
async fn agent_cart(t: &T, who: &Ctx, key: &str) -> String {
    let started = op(t, who, "commerce.shopping_cart.start", json!({"params": {}}), Some(&format!("{key}:start"))).await.expect("started");
    let cart = started.result["cart"].as_str().expect("a cart").to_string();
    let on = |params: Value| json!({"id": cart, "params": params});
    op(t, who, "commerce.shopping_cart.add_item", on(json!({"item": "blue-mug", "qty": "1"})), Some(&format!("{key}:add"))).await.expect("added");
    op(t, who, "commerce.shopping_cart.set_details", on(json!({"details": details(GUEST, "Asha Rao", "IN").to_string()})), Some(&format!("{key}:details")))
        .await
        .expect("details");
    cart
}

#[test]
fn undeclared_cart_params_are_refused() {
    run_one(async {
        let Shop { t, .. } = small_shop("api-params").await;
        let who = agent(&t).await;
        let started = op(&t, &who, "commerce.shopping_cart.start", json!({"params": {}}), Some("api-p-start")).await.expect("started");
        let cart = started.result["cart"].as_str().unwrap().to_string();
        let r =
            op(&t, &who, "commerce.shopping_cart.add_item", json!({"id": cart, "params": {"item": "blue-mug", "qty": "1", "price": "1"}}), Some("api-p-add"))
                .await;
        assert!(r.is_err(), "a parameter the operation does not declare is refused: {r:?}");
    });
}

#[test]
fn the_storefronts_own_pages_answer_as_before() {
    run_one(async {
        let Shop { t, .. } = small_shop("api-pages").await;
        let who = agent(&t).await;
        let page = t.get_pub("/store").await;
        let api = op(&t, &who, "commerce.store_settings.storefront", json!({"params": {}}), None).await.expect("the storefront").result;
        assert_eq!((api["name"].clone(), api["currency"].clone()), (page["name"].clone(), page["currency"].clone()));
        let listing = op(&t, &who, "commerce.website_item.browse", json!({"params": {"limit": 48}}), None).await.expect("browsed").result;
        let catalog = t.get_pub("/catalog").await;
        assert_eq!(listing["items"].as_array().map(Vec::len), catalog["items"].as_array().map(Vec::len), "the same items as the storefront lists");
    });
}

#[test]
fn checkout_reaches_payments_through_call_tx_and_nothing_else() {
    run_one(async {
        let Shop { t, .. } = small_shop("api-payments").await;
        let who = agent(&t).await;
        let cart = agent_cart(&t, &who, "api-pay").await;
        let done = op(
            &t,
            &who,
            "commerce.shopping_cart.checkout",
            json!({"id": cart, "params": {"payment_method": "fakepay", "accept_terms": true}}),
            Some("api-pay-checkout"),
        )
        .await
        .expect("checked out");
        let so: Uuid = done.result["sales_order"].as_str().unwrap().parse().unwrap();
        let pays = intents_of(&t, so).await;
        assert_eq!(pays.len(), 1);
        assert_eq!(pays[0]["requested_by_app"], json!("commerce"), "asked by Commerce through Payments' operation (call_tx), owned by it");
    });
}

#[test]
fn checkout_answers_only_its_returns_and_pay_url_once() {
    run_one(async {
        let Shop { t, .. } = small_shop("api-once").await;
        let who = agent(&t).await;
        let cart = agent_cart(&t, &who, "api-once").await;
        let input = json!({"id": cart, "params": {"payment_method": "fakepay", "accept_terms": true}});
        let first = op(&t, &who, "commerce.shopping_cart.checkout", input.clone(), Some("api-once-checkout")).await.expect("checked out");
        let keys: std::collections::BTreeSet<&str> = first.result.as_object().unwrap().keys().map(String::as_str).collect();
        assert!(keys.iter().all(|k| ["id", "sales_order", "number", "payment", "pay_url", "rounded_total", "currency"].contains(k)), "{keys:?}");
        let again = op(&t, &who, "commerce.shopping_cart.checkout", input, Some("api-once-checkout")).await.expect("answered again");
        assert!(again.repeated, "the same key answers the same order");
        assert!(again.result.get("pay_url").is_none_or(Value::is_null), "the pay link is given once: {}", again.result);
    });
}

#[test]
fn an_agent_shops_end_to_end() {
    run_one(async {
        let Shop { t, .. } = small_shop("api-agent").await;
        let who = agent(&t).await;
        let cart = agent_cart(&t, &who, "api-agent").await;
        let options = op(&t, &who, "commerce.shopping_cart.shipping_options", json!({"id": cart}), None).await.expect("options").result;
        let rule = options["options"][0]["id"].as_str().map(str::to_string);
        if let Some(rule) = rule {
            op(&t, &who, "commerce.shopping_cart.set_shipping", json!({"id": cart, "params": {"shipping_method": rule}}), Some("api-agent-ship"))
                .await
                .expect("delivery chosen");
        }
        let done = op(
            &t,
            &who,
            "commerce.shopping_cart.checkout",
            json!({"id": cart, "params": {"payment_method": "Cash on Delivery", "accept_terms": true}}),
            Some("api-agent-checkout"),
        )
        .await
        .expect("ordered");
        let so = done.result["sales_order"].as_str().unwrap().to_string();
        let tracked = op(&t, &who, "commerce.sales_order.track", json!({"id": so}), None).await.expect("tracked").result;
        assert_eq!(tracked["number"], done.result["number"]);
        assert!(!tracked.to_string().contains("provider_ref"), "never a provider's reference");
    });
}

#[test]
fn every_held_payment_of_an_order_is_captured_once() {
    run_one(async {
        let Shop { t, .. } = small_shop("c2-held").await;
        let pk = kit();
        let a = place(&t, json!([{"item": "blue-mug", "qty": 1}]), GUEST, "heldpay", "c2-held-0001").await;
        pay(&t, &t.ctx, a.request.unwrap(), a.total, "c2-1").await;
        // A second held payment of the same order (as an edit's balance would be), on the held account.
        let mgr = payments_manager(&t).await;
        let second = uid(&t
            .k
            .insert(
                &mgr,
                "PaymentIntent",
                obj(json!({"account": pk.held, "amount": "10", "description": "Balance", "source_entity": "SalesOrder",
                "source_id": a.so.to_string(), "purpose": "balance:2", "payer_email": GUEST})),
            )
            .await
            .expect("a second held payment"));
        pay(&t, &t.ctx, second, n("10"), "c2-2").await;
        t.k.run_action(&t.ctx, "SalesOrder", a.so, "web_ship", json!({"notify": "No", "invoice": "No"})).await.expect("shipped");
        for intent in [a.request.unwrap(), second] {
            let route = format!("POST /payments/{}/capture", chosen(intent, 1));
            assert_eq!(pk.fake.calls(&route), 1, "each held payment captured once, under its own key");
        }
    });
}

#[test]
fn a_redelivered_payment_event_is_followed_once() {
    // What only the sink's claim (`outbox::first_time`) prevents: a failed capture tells the managers once, however often
    // Payments' event is handed out (the order's status does not change on it, so nothing else stops a second notice).
    run_one(async {
        let Shop { t, tenant, .. } = small_shop("c3-once").await;
        let pk = kit();
        let a = place(&t, json!([{"item": "blue-mug", "qty": 1}]), GUEST, "heldpay", "c3-once-0001").await;
        pay(&t, &t.ctx, a.request.unwrap(), a.total, "c3-1").await;
        let route = format!("POST /payments/{}/capture", chosen(a.request.unwrap(), 1));
        pk.fake
            .fault(&route, fakepay::Fault::Answer(402, json!({"error": {"type": "card_error", "message": "the hold was released", "code": "capture_failed"}})));
        t.k.run_action(&t.ctx, "SalesOrder", a.so, "web_ship", json!({"notify": "No", "invoice": "No"})).await.expect("shipped");
        settle(&t).await;
        let told = || async {
            let mut tx = t.k.db.tenant_tx(tenant).await.unwrap();
            let n: i64 =
                sqlx::query_scalar("select count(*) from notification where tenant_id = $1 and title like 'The payment of order % could not be taken%'")
                    .bind(tenant)
                    .fetch_one(&mut *tx)
                    .await
                    .unwrap();
            tx.commit().await.unwrap();
            n
        };
        let first = told().await;
        assert!(first >= 1, "the managers are told the capture failed");
        t.sql("update outbox set dispatched_at = null where topic = 'payments.intent_capture_failed'").await;
        settle(&t).await;
        assert_eq!(told().await, first, "a redelivered event is claimed already: no second notice");
    });
}
