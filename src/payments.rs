//! A web order's money through the Payments app (design S1, slice M1a): Commerce asks for a payment, reads what became
//! of it, voids one it no longer wants and captures a held one, always through Payments' declared operations (the
//! package's `uses`, `Kernel::call_tx` under Commerce's handle), never Payments' tables. Payments is the payment: it
//! takes, books and returns money; Commerce keeps only the order's web status, worked out from what it reads here.
//!
//! The rules every caller keeps (S1 2.16): an event is a hint, so the sink reads the payment before acting; "unpaid"
//! is never decided without reading; a new payment is asked only once the old one ended; unwanted money is
//! Payments' to return.

use crate::store::{PaymentMethod, Store};
use ferrum_domain::util::{d, id, money, s, sys};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::value::parse_datetime;
use ferrum_kernel::{Ctx, Doc, Error, Kernel, Result, Tx};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use uuid::Uuid;

const CREATE: &str = "payments.payment_intent.create";
const LIST: &str = "payments.payment_intent.list";
const READ: &str = "payments.payment_intent.read";
const CAPTURE: &str = "payments.payment_intent.capture";
const VOID: &str = "payments.payment_intent.void";
pub(crate) const REFUND: &str = "payments.payment_intent.refund";
pub(crate) const REFUND_READ: &str = "payments.payment_refund.read";
const ACCOUNT_READ: &str = "payments.payment_account.read";

/// A payment as Commerce reads it (Payments' PaymentIntent; never its provider reference or the account's connection).
#[derive(Debug, Clone, Default)]
pub struct Pay {
    pub id: Uuid,
    pub number: String,
    pub status: String,
    pub closing: Option<String>,
    pub late: bool,
    pub amount: Decimal,
    pub captured: Decimal,
    pub reserved: Decimal,
    pub refunded: Decimal,
    pub purpose: String,
    pub pay_url: Option<String>,
    pub expires_at: Option<String>,
    pub account: Option<Uuid>,
    pub currency: Option<String>,
    pub method: Option<Uuid>,
    pub source_entity: Option<String>,
    pub source_id: Option<Uuid>,
}

impl Pay {
    fn from(v: &Value) -> Option<Pay> {
        let o = v.as_object()?;
        Some(Pay {
            id: id(o, "id")?,
            number: s(o, "number").unwrap_or_default().to_string(),
            status: s(o, "status").unwrap_or_default().to_string(),
            closing: s(o, "closing").map(str::to_string),
            late: o.get("late").and_then(Value::as_bool).unwrap_or(false),
            amount: d(o, "amount"),
            captured: d(o, "captured_amount"),
            reserved: d(o, "refund_reserved"),
            refunded: d(o, "refunded_amount"),
            purpose: s(o, "purpose").unwrap_or_default().to_string(),
            pay_url: s(o, "pay_url").map(str::to_string),
            expires_at: s(o, "expires_at").map(str::to_string),
            account: id(o, "account"),
            currency: s(o, "currency").map(str::to_string),
            method: id(o, "method"),
            source_entity: s(o, "source_entity").map(str::to_string),
            source_id: id(o, "source_id"),
        })
    }

    /// Still able to take money: open, waiting for the payer, being processed, or held.
    pub fn live(&self) -> bool {
        matches!(self.status.as_str(), "Open" | "Awaiting Payer" | "Processing" | "Authorized")
    }

    /// Ended without taking money.
    pub fn ended(&self) -> bool {
        matches!(self.status.as_str(), "Voided" | "Expired" | "Failed")
    }

    /// Money it took and still holds for the order (a late capture is Payments' to give back, not the order's).
    pub fn taken(&self) -> Decimal {
        if self.status == "Captured" && !self.late { self.captured } else { Decimal::ZERO }
    }

    /// What may still go back from it: taken, less what refunds already hold.
    pub fn refundable(&self) -> Decimal {
        (self.taken() - self.reserved).max(Decimal::ZERO)
    }
}

async fn call(k: &Kernel, ctx: &Ctx, tx: &mut Tx, invocation: Invocation) -> Result<Value> {
    Ok(k.call_tx(&crate::keys::handle()?, ctx, tx, &invocation).await?.result)
}

/// The order's payments, newest first, read as the system: Commerce's own bookkeeping question.
pub async fn of_order(k: &Kernel, ctx: &Ctx, tx: &mut Tx, so: Uuid) -> Result<Vec<Pay>> {
    of_source(k, ctx, tx, "SalesOrder", so).await
}

/// The payments of any record of Commerce's asking (an order, a renewal invoice), newest first.
pub async fn of_source(k: &Kernel, ctx: &Ctx, tx: &mut Tx, entity: &str, record: Uuid) -> Result<Vec<Pay>> {
    let input = json!({"filters": [["source_entity", "=", entity], ["source_id", "=", record.to_string()]], "sort": "created_at desc", "limit": 50});
    let answer = call(k, &sys(ctx), tx, Invocation::new(LIST, input)).await?;
    let rows = answer.get("rows").or_else(|| answer.get("items")).unwrap_or(&answer);
    Ok(rows.as_array().map(|a| a.iter().filter_map(Pay::from).collect()).unwrap_or_default())
}

/// One payment, read again.
pub async fn read(k: &Kernel, ctx: &Ctx, tx: &mut Tx, pay: Uuid) -> Result<Pay> {
    let answer = call(k, &sys(ctx), tx, Invocation::new(READ, json!({"id": pay}))).await?;
    Pay::from(&answer).ok_or_else(|| Error::internal("Payments answered no payment"))
}

/// A payment account's facts (never its connection's secrets): company, currency, whether manual, what it can do.
pub async fn account(k: &Kernel, ctx: &Ctx, tx: &mut Tx, account: Uuid) -> Result<Doc> {
    let answer = call(k, &sys(ctx), tx, Invocation::new(ACCOUNT_READ, json!({"id": account}))).await?;
    answer.as_object().cloned().ok_or_else(|| Error::internal("Payments answered no account"))
}

/// What is being asked: an order's whole or part (`purpose` "order" or "balance:<n>"), or a renewal invoice's.
pub struct Ask<'a> {
    pub method: &'a PaymentMethod,
    pub amount: Decimal,
    pub purpose: String,
    /// The n-th payment asked for this record: part of the key, so a retry of the same ask is the same payment.
    pub n: usize,
    pub return_url: Option<String>,
    /// A renewal: the invoice the receipt is allocated to.
    pub invoice: Option<Uuid>,
    /// Save the payer's method for renewals (a signed-in shopper who chose to: S3-7).
    pub save_method: bool,
}

/// Asks Payments for a payment of `so` (Y1), as `person` (so an outside caller stays outside), under the key
/// `order:{so}:{n}`. A second live payment of the same order and purpose is Payments' unique key: then the live one
/// is answered. On success the order reads Pending through this method.
pub async fn ask(k: &Kernel, person: &Ctx, tx: &mut Tx, store: &Store, so: &Doc, ask: Ask<'_>) -> Result<Pay> {
    let so_id = id(so, "id").ok_or_else(|| Error::internal("order without id"))?;
    let number = s(so, "number").unwrap_or_default();
    let mut values = json!({
        "description": format!("Order {number} at {}", store.name).chars().take(200).collect::<String>(),
        "customer": s(so, "customer"), "payer_email": s(so, "commerce_contact_email"), "payer_name": s(so, "customer_name"),
        "source_entity": "SalesOrder", "source_id": so_id.to_string(),
    });
    let until = crate::gift_card::held_until(tx, person.tenant, so_id).await?;
    match put(k, person, tx, store, &mut values, &ask, until).await? {
        Ok(pay) => {
            crate::payment::set_order_status(k, person, tx, so_id, "Pending", Some(&ask.method.gateway)).await?;
            Ok(pay)
        }
        // Payments' one live payment per record and purpose (`payments_one_live`): the live one is the answer.
        Err(e) => of_order(k, person, tx, so_id).await?.into_iter().find(|p| p.live() && p.purpose == ask.purpose).ok_or(e),
    }
}

/// A renewal invoice's payment (S3-7 step 4): the receipt is allocated to `invoice` by Payments.
pub async fn ask_invoice(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, invoice: &Doc, ask: Ask<'_>) -> Result<Pay> {
    let si = id(invoice, "id").ok_or_else(|| Error::internal("invoice without id"))?;
    let number = s(invoice, "number").unwrap_or_default();
    let mut values = json!({
        "description": format!("Invoice {number} at {}", store.name).chars().take(200).collect::<String>(),
        "customer": s(invoice, "customer"), "payer_name": s(invoice, "customer_name"),
        "source_entity": "SalesInvoice", "source_id": si.to_string(), "invoice": si.to_string(),
    });
    match put(k, ctx, tx, store, &mut values, &ask, None).await? {
        Ok(pay) => Ok(pay),
        Err(e) => of_source(k, ctx, tx, "SalesInvoice", si).await?.into_iter().find(|p| p.live() && p.purpose == ask.purpose).ok_or(e),
    }
}

/// The create call itself: `Ok(Err(conflict))` when Payments already holds a live payment of this record and purpose.
async fn put(
    k: &Kernel,
    ctx: &Ctx,
    tx: &mut Tx,
    store: &Store,
    values: &mut Value,
    ask: &Ask<'_>,
    until: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<std::result::Result<Pay, Error>> {
    let account_id = ask.method.pay_account.ok_or_else(|| Error::field("payment_method", "choose how to pay"))?;
    let acc = account(k, ctx, tx, account_id).await?;
    // Never shorter than the provider keeps a payment page; never longer than a gift card holds its part.
    let minutes = if ask.method.expiry_minutes > 0 { ask.method.expiry_minutes } else { 129_600 };
    let minutes = minutes.max(acc.get("min_page_minutes").and_then(Value::as_i64).unwrap_or(0));
    let mut at = crate::now() + chrono::Duration::minutes(minutes);
    if let Some(u) = until {
        at = at.min(u);
    }
    let v = values.as_object_mut().ok_or_else(|| Error::internal("values"))?;
    v.insert("account".into(), json!(account_id.to_string()));
    v.insert("amount".into(), json!(money(ask.amount)));
    v.insert("purpose".into(), json!(ask.purpose));
    v.insert("return_url".into(), json!(ask.return_url));
    v.insert("expires_at".into(), json!(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)));
    if ask.method.capture_on_shipment {
        v.insert("capture".into(), json!("Manual"));
    }
    if ask.save_method && acc.get("saves_methods").and_then(Value::as_bool).unwrap_or(false) {
        v.insert("payer_verified".into(), json!(true));
        v.insert("save_method".into(), json!(true));
        v.insert("default_method".into(), json!(true));
    }
    let record = v.get("source_id").and_then(Value::as_str).unwrap_or_default().to_string();
    let key = match ask.invoice {
        Some(si) => format!("renewal:{si}:{}", ask.n),
        None => format!("order:{record}:{}", ask.n),
    };
    let invocation = Invocation::new(CREATE, json!({"values": values})).key(key);
    match k.call_tx(&crate::keys::handle()?, ctx, tx, &invocation).await {
        Ok(r) => Ok(Ok(Pay::from(&r.result).ok_or_else(|| Error::internal("Payments answered no payment"))?)),
        Err(e @ Error::Conflict(_)) => Ok(Err(e)),
        Err(e) => Err(e),
    }
}

/// What voiding answered: it closes (Payments confirms with `intent_voided`), or money was already taken (ask a
/// refund instead: M1b).
pub enum Voided {
    Closing,
    Taken,
}

/// Voids a live payment (Y4) under `void:{intent}`.
pub async fn void(k: &Kernel, ctx: &Ctx, tx: &mut Tx, pay: &Pay, why: &str) -> Result<Voided> {
    let invocation = Invocation::new(VOID, json!({"id": pay.id, "params": {"reason": why}})).key(format!("void:{}", pay.id));
    match k.call_tx(&crate::keys::handle()?, &sys(ctx), tx, &invocation).await {
        Ok(_) => Ok(Voided::Closing),
        // Refused because money was taken: the caller asks a refund.
        Err(Error::Invalid(_) | Error::Conflict(_)) if read(k, ctx, tx, pay.id).await?.captured > Decimal::ZERO => Ok(Voided::Taken),
        Err(e) => Err(e),
    }
}

/// Takes a held payment (Y3) when the order's first parcel ships, under `capture:{intent}`: one key per payment, so an
/// order's second held payment (the balance after an edit) is captured too, each once.
pub async fn capture(k: &Kernel, ctx: &Ctx, tx: &mut Tx, pay: &Pay) -> Result<Value> {
    call(k, &sys(ctx), tx, Invocation::new(CAPTURE, json!({"id": pay.id, "params": {}})).key(format!("capture:{}", pay.id))).await
}

/// A payment as the shopper and the desk see it: never the provider's reference, never the account's id.
pub fn view(p: &Pay, method: Option<&PaymentMethod>) -> Value {
    let expired = p.expires_at.as_deref().and_then(|t| parse_datetime(t).ok()).is_some_and(|t| t <= crate::now());
    json!({
        "id": p.id, "number": p.number, "status": p.status, "closing": p.closing, "amount": money(p.amount),
        "captured": money(p.captured), "refunded": money(p.refunded),
        // Where the payer pays, while they still can (not once the payment is held or taken).
        "pay_url": if matches!(p.status.as_str(), "Open" | "Awaiting Payer") && !expired { p.pay_url.clone() } else { None },
        "offline": method.is_some_and(PaymentMethod::offline),
        "expires_at": p.expires_at,
        "method": method.map(|m| m.label.clone()),
        "instructions": method.filter(|m| m.offline()).and_then(|m| m.instructions.clone()),
    })
}
