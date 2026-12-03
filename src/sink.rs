//! Payments' events about web orders (design S1 2.16): each is a hint. It is claimed once (`outbox::first_time`), the
//! order is locked, its payments are READ from Payments, and the order follows what they say now, never the event's
//! own status. So an event delivered twice, late or out of order changes nothing it should not.

use crate::payment::{refresh_with, set_order_status};
use crate::payments::{self, Ask, Pay};
use crate::store::{Store, notify_managers};
use async_trait::async_trait;
use ferrum_domain::util::{d, id, money, s, set, sys};
use ferrum_kernel::outbox::{self, Event};
use ferrum_kernel::{Ctx, Doc, EventSink, HookCtx, Kernel, Result, Tx, with_retry};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use uuid::Uuid;

/// Who claims Payments' events here.
const CONSUMER: &str = "commerce.payments";

const INTENT_TOPICS: [&str; 8] = [
    "intent_authorized",
    "intent_captured",
    "intent_capture_failed",
    "intent_capture_reversed",
    "intent_failed",
    "intent_expired",
    "intent_voided",
    "intent_closing",
];

pub struct PaymentEvents;

#[async_trait]
impl EventSink for PaymentEvents {
    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        let Some(topic) = ev.topic.strip_prefix("payments.") else { return Ok(()) };
        let source = ev.payload.get("source_entity").and_then(Value::as_str);
        let refund_topic = matches!(topic, "refund_succeeded" | "refund_failed" | "refund_reversed");
        let ours = INTENT_TOPICS.contains(&topic) || topic == "movement_posted" || refund_topic;
        if !ours || source != Some("SalesOrder") {
            return Ok(());
        }
        let schema = k.registry.schema(ev.tenant_id).await?;
        let ctx = Ctx::system(ev.tenant_id, schema);
        if !crate::installed(&ctx) {
            return Ok(());
        }
        let Some(so) = ev.payload.get("source_id").and_then(Value::as_str).and_then(|v| v.parse::<Uuid>().ok()) else { return Ok(()) };
        let cancel = with_retry(|| async {
            let mut tx = k.db.tenant_tx(ev.tenant_id).await?;
            let mut cancel = false;
            if outbox::first_time(&mut tx, ev.tenant_id, CONSUMER, ev.id).await? {
                cancel = if refund_topic {
                    // A refund of the order's payment: its OrderRefund follows what Payments says of it now.
                    crate::refund::follow_refund(k, &ctx, &mut tx, &ev.payload).await?;
                    false
                } else {
                    follow(k, &ctx, &mut tx, so, topic, &ev.payload).await?
                };
            }
            tx.commit().await?;
            Ok(cancel)
        })
        .await?;
        // Releasing the stock of an order nobody will pay: its own transaction, after this one committed.
        if cancel && let Err(e) = crate::upkeep::cancel_unpaid(k, &ctx, so).await {
            tracing::info!(%so, "unpaid web order left open: {e}");
        }
        Ok(())
    }
}

/// One intent event of order `so`, claimed: the order locked, its payments read, the order followed. Answers whether
/// the order is now one nobody will pay that the store cancels.
async fn follow(k: &Kernel, ctx: &Ctx, tx: &mut Tx, so: Uuid, topic: &str, payload: &Value) -> Result<bool> {
    let before = k.get_tx(ctx, tx, "SalesOrder", so, true).await?;
    if d(&before, "docstatus") != Decimal::ONE {
        return Ok(false);
    }
    let Ok(store) = Store::load(k, ctx, tx).await else { return Ok(false) };
    let pays = payments::of_order(k, ctx, tx, so).await?;
    // 1. The order's status, from what Payments says now.
    refresh_with(k, ctx, tx, so, &pays).await?;
    let after = k.get_tx(ctx, tx, "SalesOrder", so, false).await?;
    let (was, now) = (s(&before, "commerce_payment_status"), s(&after, "commerce_payment_status"));
    let number = s(&after, "number").unwrap_or_default().to_string();
    // 2. Paid now and not before: the card's part redeemed, the gift cards it bought sent, the shopper and the world told.
    if now == Some("Paid") && was != Some("Paid") {
        paid(k, ctx, tx, &store, &after, &pays).await?;
    }
    // 3. Paid before and not now: the capture came back. Nothing shipped is undone; people decide.
    if was == Some("Paid") && now != Some("Paid") && topic == "intent_capture_reversed" {
        set_order_status(k, ctx, tx, so, "Pending", None).await?;
        notify_managers(tx, ctx.tenant, &format!("Payment of order {number} did not happen after all"), None, "SalesOrder", so).await?;
    }
    if topic == "intent_capture_failed" {
        let why = payload.get("reason").and_then(Value::as_str).unwrap_or("the provider refused");
        notify_managers(tx, ctx.tenant, &format!("The payment of order {number} could not be taken: {why}"), None, "SalesOrder", so).await?;
    }
    // 4. Nothing live, nothing taken: the balance an edit waits to ask, or the order is one nobody will pay.
    let unpaid = ended(k, ctx, tx, &store, so, &pays, Some(topic)).await?;
    // S3-7: a subscription's first payment saved a method: Finance collects the renewals.
    if topic == "intent_captured" {
        crate::subscriptions::autopay(k, ctx, tx, so, &pays).await?;
    }
    // 5. A receipt booked after the order's invoice: applied to it now.
    if topic == "movement_posted" && payload.get("kind").and_then(Value::as_str) == Some("charge") {
        apply_to_invoices(k, ctx, tx, so).await?;
    }
    Ok(unpaid && store.cancel_unpaid_orders)
}

/// Every payment of `so` ended and none took money. Asks the balance an edit left waiting (in the order's lock) and
/// answers false; else lets go of the card's hold, says the payment expired, and answers true. False while anything
/// is live or taken.
pub(crate) async fn ended(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, so: Uuid, pays: &[Pay], topic: Option<&str>) -> Result<bool> {
    if pays.is_empty() || pays.iter().any(|p| p.live() || p.taken() > Decimal::ZERO) {
        return Ok(false);
    }
    let order = k.get_tx(ctx, tx, "SalesOrder", so, true).await?;
    let due = d(&order, "commerce_balance_due");
    if due > Decimal::ZERO {
        // The edit's balance, asked only now that the old payment ended (rule 4).
        let method = s(&order, "commerce_payment_method").and_then(|g| store.method(g)).cloned();
        if let Some(method) = method {
            let n = pays.len() + 1;
            payments::ask(
                k,
                ctx,
                tx,
                store,
                &order,
                Ask { method: &method, amount: due, purpose: format!("balance:{n}"), n, return_url: None, invoice: None, save_method: false },
            )
            .await?;
            let mut v = Doc::new();
            set(&mut v, "commerce_balance_due", Value::Null);
            k.set_values_tx(&sys(ctx), tx, "SalesOrder", so, v).await?;
            return Ok(false);
        }
    }
    crate::gift_card::unhold(k, ctx, tx, store, so).await?;
    let newest = &pays[0];
    if newest.status == "Expired" && topic.is_none_or(|t| t == "intent_expired") {
        let event = json!({"sales_order": so, "number": s(&order, "number"), "payment": newest.id, "email": s(&order, "commerce_contact_email")});
        outbox::enqueue(tx, ctx.tenant, "commerce.payment_expired", Some("SalesOrder"), Some(so), event).await?;
    }
    if newest.status == "Failed" && topic == Some("intent_failed") {
        let event = json!({"sales_order": so, "number": s(&order, "number"), "payment": newest.id, "email": s(&order, "commerce_contact_email")});
        outbox::enqueue(tx, ctx.tenant, "commerce.payment_failed", Some("SalesOrder"), Some(so), event).await?;
    }
    Ok(true)
}

/// The order became Paid: what `mark_paid` did once a payment arrived, but the receipt is Payments' to book.
pub(crate) async fn paid(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, so: &Doc, pays: &[Pay]) -> Result<()> {
    let so_id = id(so, "id").unwrap_or_default();
    // The rest of an order a gift card holds part of: now it is paid, it is invoiced and the card redeemed.
    crate::gift_card::settle(k, ctx, tx, store, so_id).await?;
    crate::edit::refresh_owed(k, ctx, tx, so_id).await?;
    crate::gift_card::send_sold(k, ctx, tx, store, so_id).await?;
    let amount: Decimal = pays.iter().map(Pay::taken).sum::<Decimal>() + d(so, "commerce_paid_by_card");
    let gateway = s(so, "commerce_payment_method").unwrap_or_default().to_string();
    let number = s(so, "number").unwrap_or_default().to_string();
    notify_managers(
        tx,
        ctx.tenant,
        "Payment received for web order",
        Some(&format!("{} {} via {gateway}", store.currency_code, amount.normalize())),
        "SalesOrder",
        so_id,
    )
    .await?;
    let mut values = serde_json::Map::new();
    values.insert("amount".into(), json!(crate::pages::money(&store.currency_code, &amount.to_string(), store.precision)));
    values.insert("method".into(), json!(store.method(&gateway).map(|m| m.label.clone()).unwrap_or_else(|| gateway.clone())));
    values.insert("link".into(), json!(crate::tell::order_link(k, ctx.tenant, store.store_url.as_deref(), &number, so_id).await?));
    crate::tell::message(k, tx, ctx, "commerce.payment_received", so_id, s(so, "commerce_contact_email"), values, vec![]).await?;
    let payment = pays.iter().find(|p| p.taken() > Decimal::ZERO).map(|p| p.id);
    let event = json!({"sales_order": so_id, "number": number, "payment": payment, "amount": money(amount), "currency": store.currency_code,
                       "gateway": gateway, "email": s(so, "commerce_contact_email")});
    outbox::enqueue(tx, ctx.tenant, "commerce.order_paid", Some("SalesOrder"), Some(so_id), event).await
}

/// A receipt Payments booked for `so` after its invoice was submitted: applied to each submitted invoice of the order
/// that still has something outstanding.
async fn apply_to_invoices(k: &Kernel, ctx: &Ctx, tx: &mut Tx, so: Uuid) -> Result<()> {
    let invoices: Vec<Uuid> = sqlx::query_scalar(
        "select distinct si.id from e_sales_invoice si join e_sales_invoice__items it on it.tenant_id = si.tenant_id and it.parent_id = si.id \
         where si.tenant_id = $1 and si.docstatus = 1 and not coalesce(si.is_return, false) and si.outstanding_amount > 0 and it.sales_order = $2",
    )
    .bind(ctx.tenant)
    .bind(so)
    .fetch_all(&mut **tx)
    .await?;
    let ent = k.entity(ctx, "SalesInvoice")?;
    for si in invoices {
        let doc = k.get_tx(ctx, tx, "SalesInvoice", si, true).await?;
        let mut hc = HookCtx { kernel: k, ctx, tx: &mut *tx, entity: &ent };
        crate::payment::apply_advances(&mut hc, &doc).await?;
    }
    Ok(())
}
