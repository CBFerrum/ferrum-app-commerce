//! Subscriptions sold in the store (the `commerce_subscriptions` connector, with Finance; design S3-7). A website item
//! with a plan starts a subscription when its web order is placed, through Finance's operations
//! (`finance.subscription.create`, `uses`, `Kernel::call_tx`), never its tables: the order pays the first period, so
//! Finance bills from the second. A renewal invoice is asked of the Payments app through the order's method unless
//! Finance collects it itself (autopay with `finance_payments`); the customer sees, pays, changes, keeps and cancels
//! their own subscriptions from the store, each through Finance's operation with Finance's customer rules.

use crate::erp::customers_of;
use crate::payments::{self, Ask, Pay};
use crate::store::Store;
use async_trait::async_trait;
use chrono::{Duration, Months, NaiveDate};
use ferrum_domain::util::{b, d, elevated, find, get, id, rows, s, sys};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::value::parse_date;
use ferrum_kernel::{Ctx, Doc, DocHook, Error, Filter, HookCtx, Kernel, Op, Result, Tx};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) const PACKAGE: &str = "commerce_subscriptions";
/// Finance's connector that collects renewals from a saved method itself.
const FINANCE_PAYMENTS: &str = "finance_payments";

/// The first day after the period of `interval` × `count` that starts on `on`.
pub(crate) fn next_period(on: NaiveDate, interval: &str, count: u32) -> NaiveDate {
    match interval {
        "Day" => on + Duration::days(count.into()),
        "Week" => on + Duration::weeks(count.into()),
        "Year" => on.checked_add_months(Months::new(12 * count)).unwrap_or(on),
        _ => on.checked_add_months(Months::new(count)).unwrap_or(on),
    }
}

/// The last day the order's own payment covers: the day before the next period.
pub(crate) fn prepaid_until(ordered: NaiveDate, interval: &str, count: u32) -> NaiveDate {
    next_period(ordered, interval, count) - Duration::days(1)
}

fn day(doc: &Doc, k: &str) -> Option<NaiveDate> {
    s(doc, k).and_then(|v| parse_date(&v[..v.len().min(10)]).ok())
}

/// One of Finance's subscription operations, by Commerce's handle, under `key` when it changes something.
async fn finance(k: &Kernel, ctx: &Ctx, tx: &mut Tx, capability: &str, input: Value, key: Option<String>) -> Result<Value> {
    let mut inv = Invocation::new(capability, input);
    if let Some(key) = key {
        inv = inv.key(key);
    }
    Ok(k.call_tx(&crate::keys::handle()?, ctx, tx, &inv).await?.result)
}

fn has(ctx: &Ctx, package: &str) -> bool {
    ctx.schema.packages.iter().any(|p| p == package)
}

/// A web order line's plan: the website item's `csub_plan` (Commerce's own overlay field).
async fn plan_of(tx: &mut Tx, tenant: Uuid, item: Uuid) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar("select csub_plan from e_website_item where tenant_id = $1 and item = $2 and csub_plan is not null order by created_at limit 1")
        .bind(tenant)
        .bind(item)
        .fetch_optional(&mut **tx)
        .await?)
}

/// What a plan's first period comes to for an order placed on `ordered`: (prepaid until, interval, count).
async fn first_period(k: &Kernel, ctx: &Ctx, tx: &mut Tx, plan: Uuid, ordered: NaiveDate) -> Result<NaiveDate> {
    let p = get(k, &elevated(ctx), tx, "SubscriptionPlan", plan).await?;
    let count = p.get("interval_count").and_then(Value::as_u64).unwrap_or(1).clamp(1, 1000) as u32;
    Ok(prepaid_until(ordered, s(&p, "billing_interval").unwrap_or("Month"), count))
}

/// The subscriptions a web order started (Finance's records, read through the kernel).
async fn started_by(k: &Kernel, ctx: &Ctx, tx: &mut Tx, so: Uuid) -> Result<Vec<Doc>> {
    find(k, &elevated(ctx), tx, "Subscription", vec![Filter::eq("csub_sales_order", so.to_string())], None, 100).await
}

/// On web orders: each subscription line starts one subscription through Finance; cancelling the order cancels them.
pub struct OrderHook;

#[async_trait]
impl DocHook for OrderHook {
    async fn on_submit(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if !b(doc, "commerce_web_order") {
            return Ok(());
        }
        let (Some(so), Some(customer), Some(company)) = (id(doc, "id"), id(doc, "customer"), id(doc, "company")) else { return Ok(()) };
        let ordered = day(doc, "transaction_date").unwrap_or_else(|| hc.ctx.today());
        let sctx = sys(hc.ctx);
        for line in rows(doc, "items") {
            let (Some(item), Some(line_id)) = (id(&line, "item"), id(&line, "id")) else { continue };
            let Some(plan) = plan_of(hc.tx, hc.ctx.tenant, item).await? else { continue };
            let until = first_period(hc.kernel, &sctx, hc.tx, plan, ordered).await?;
            // Autopay turns on later, when the first payment saved a method (the sink, `autopay`).
            let values = json!({
                "customer": customer.to_string(), "company": company.to_string(), "start_date": ordered.to_string(), "billing_anchor": ordered.to_string(),
                "prepaid_until": until.to_string(), "plans": [{"plan": plan.to_string(), "qty": line.get("qty")}],
                "billing_email": doc.get("commerce_contact_email"), "autopay": false, "csub_sales_order": so.to_string(),
                "csub_payment_method": doc.get("commerce_payment_method"), "csub_email": doc.get("commerce_contact_email"),
            });
            finance(hc.kernel, &sctx, hc.tx, "finance.subscription.create", json!({"values": values}), Some(format!("sub:{so}:{line_id}"))).await?;
        }
        Ok(())
    }

    async fn on_cancel(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let Some(so) = id(doc, "id") else { return Ok(()) };
        let sctx = sys(hc.ctx);
        for sub in started_by(hc.kernel, &sctx, hc.tx, so).await? {
            if s(&sub, "cancellation_date").is_some() || s(&sub, "status") == Some("Completed") {
                continue;
            }
            let Some(sid) = id(&sub, "id") else { continue };
            // The store cancels at once (staff rule): the order that paid for it is gone.
            let input = json!({"id": sid, "params": {"at_period_end": false, "reason": "the order was cancelled"}});
            finance(hc.kernel, &sctx, hc.tx, "finance.subscription.cancel_subscription", input, Some(format!("sub-cancel:{sid}"))).await?;
        }
        Ok(())
    }
}

/// The order's subscription lines on its draft invoice carry the first period's service dates (`service_start_date` =
/// the order's day, `service_end_date` = the day before the next period). True when a line was dated.
pub(crate) async fn service_dates(k: &Kernel, ctx: &Ctx, tx: &mut Tx, so: Uuid, invoice: Uuid) -> Result<bool> {
    if !has(ctx, PACKAGE) {
        return Ok(false);
    }
    let order = get(k, &sys(ctx), tx, "SalesOrder", so).await?;
    let ordered = day(&order, "transaction_date").unwrap_or_else(|| ctx.today());
    let draft = get(k, ctx, tx, "SalesInvoice", invoice).await?;
    let mut items = rows(&draft, "items");
    let mut dated = false;
    for line in items.iter_mut() {
        let Some(item) = id(line, "item") else { continue };
        let Some(plan) = plan_of(tx, ctx.tenant, item).await? else { continue };
        let until = first_period(k, ctx, tx, plan, ordered).await?;
        line.insert("service_start_date".into(), json!(ordered.to_string()));
        line.insert("service_end_date".into(), json!(until.to_string()));
        dated = true;
    }
    if dated {
        let mut patch = Doc::new();
        patch.insert("items".into(), Value::Array(items.into_iter().map(Value::Object).collect()));
        k.update_tx(ctx, tx, "SalesInvoice", invoice, patch, None).await?;
    }
    Ok(dated)
}

/// The sink, on a web order's payment captured: when the payment saved a method (Payments 0.1.8) and Finance's
/// `finance_payments` is installed, the order's subscriptions turn autopay on (Finance collects their renewals).
pub(crate) async fn autopay(k: &Kernel, ctx: &Ctx, tx: &mut Tx, so: Uuid, pays: &[Pay]) -> Result<()> {
    if !has(ctx, PACKAGE) || !has(ctx, FINANCE_PAYMENTS) || !pays.iter().any(|p| p.taken() > Decimal::ZERO && p.method.is_some()) {
        return Ok(());
    }
    for sub in started_by(k, ctx, tx, so).await? {
        if b(&sub, "autopay") {
            continue;
        }
        let Some(sid) = id(&sub, "id") else { continue };
        let input = json!({"id": sid, "values": {"autopay": true}});
        finance(k, ctx, tx, "finance.subscription.update", input, Some(format!("sub-autopay:{sid}"))).await?;
    }
    Ok(())
}

/// The method a subscription's renewals are asked through, and where the ask goes: its own, else its web order's.
async fn renewal_terms(k: &Kernel, ctx: &Ctx, tx: &mut Tx, sub: &Doc) -> Result<(Option<String>, Option<String>)> {
    let order = match id(sub, "csub_sales_order") {
        Some(so) => Some(get(k, ctx, tx, "SalesOrder", so).await?),
        None => None,
    };
    let method = s(sub, "csub_payment_method").or_else(|| order.as_ref().and_then(|o| s(o, "commerce_payment_method"))).map(str::to_string);
    let email = s(sub, "csub_email").or_else(|| order.as_ref().and_then(|o| s(o, "commerce_contact_email"))).map(str::to_string);
    Ok((method, email))
}

/// A renewal invoice's payment asked of Payments (the receipt allocated to the invoice), `n`-th for it.
async fn ask_renewal(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, inv: &Doc, gateway: &str, n: usize) -> Result<Option<Pay>> {
    // A method the store no longer offers leaves the invoice to be paid from the portal.
    let Some(method) = store.method(gateway).cloned() else { return Ok(None) };
    let (si, due) = (id(inv, "id").ok_or_else(|| Error::internal("invoice without id"))?, d(inv, "outstanding_amount"));
    if due <= Decimal::ZERO {
        return Ok(None);
    }
    let ask = Ask { method: &method, amount: due, purpose: "renewal".into(), n, return_url: None, invoice: Some(si), save_method: false };
    Ok(Some(payments::ask_invoice(k, ctx, tx, store, inv, ask).await?))
}

/// On sales invoices: a store subscription's renewal invoice is asked for through the store, unless Finance collects
/// it itself (autopay with `finance_payments`).
pub struct RenewalHook;

#[async_trait]
impl DocHook for RenewalHook {
    async fn on_submit(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let Some(sid) = id(doc, "fin_subscription") else { return Ok(()) };
        let sctx = sys(hc.ctx);
        let sub = get(hc.kernel, &elevated(&sctx), hc.tx, "Subscription", sid).await?;
        if id(&sub, "csub_sales_order").is_none() {
            return Ok(());
        }
        if b(&sub, "autopay") && has(hc.ctx, FINANCE_PAYMENTS) {
            return Ok(());
        }
        let (Some(gateway), _) = renewal_terms(hc.kernel, &sctx, hc.tx, &sub).await? else { return Ok(()) };
        let store = Store::load(hc.kernel, &sctx, hc.tx).await?;
        ask_renewal(hc.kernel, &sctx, hc.tx, &store, doc, &gateway, 1).await?;
        Ok(())
    }
}

/// Whether `customer` holds what access `access` gives (Finance's `subscription_access.holds`, asked by Commerce for a
/// named customer under an elevated context). Finance unavailable or the connector not installed: false.
pub async fn holds(k: &Kernel, ctx: &Ctx, tx: &mut Tx, customer: Uuid, access: Uuid) -> Result<bool> {
    if !has(ctx, PACKAGE) {
        return Ok(false);
    }
    let inv = Invocation::new("finance.subscription_access.holds", json!({"id": access, "params": {"customer": customer}}));
    match k.call_tx(&crate::keys::handle()?, &elevated(ctx), tx, &inv).await {
        Ok(r) => Ok(r.result.get("holds").and_then(Value::as_bool).unwrap_or(false)),
        Err(Error::NotFound(_) | Error::Unavailable(_) | Error::Forbidden(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The signed-in user's store subscriptions, read as the user's elevated context and only those of customers the
/// address proved: each with its plans, status, period and its renewal invoices still to pay with their payment.
pub async fn own(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, user: &Ctx) -> Result<Value> {
    let customers = customers_of(k, ctx, tx, &user.email).await?;
    if customers.is_empty() {
        return Ok(json!({"subscriptions": []}));
    }
    let mine = Filter { field: "customer".into(), op: Op::In, value: json!(customers.iter().map(Uuid::to_string).collect::<Vec<_>>()) };
    let reader = elevated(user);
    let subs = find(
        k,
        &reader,
        tx,
        "Subscription",
        vec![mine, Filter { field: "csub_sales_order".into(), op: Op::Is, value: json!("set") }],
        Some("created_at desc"),
        100,
    )
    .await?;
    let mut out = Vec::new();
    for sub in subs {
        let sid = id(&sub, "id").unwrap_or_default();
        let mut plans = Vec::new();
        for line in rows(&sub, "plans") {
            let Some(plan) = id(&line, "plan") else { continue };
            let p = get(k, &reader, tx, "SubscriptionPlan", plan).await?;
            plans.push(json!({"plan": s(&p, "plan_name"), "qty": d(&line, "qty").normalize().to_string(), "price": d(&p, "price").normalize().to_string(),
                              "every": format!("{} {}", p.get("interval_count").and_then(Value::as_u64).unwrap_or(1), s(&p, "billing_interval").unwrap_or("Month"))}));
        }
        let mut to_pay = Vec::new();
        for inv in unpaid(k, &reader, tx, sid).await? {
            let (si, number, outstanding, due) = (id(&inv, "id").unwrap_or_default(), s(&inv, "number"), d(&inv, "outstanding_amount"), day(&inv, "due_date"));
            let live = payments::of_source(k, ctx, tx, "SalesInvoice", si).await?.into_iter().find(Pay::live);
            let payment = live.map(|p| crate::orders::payment_view(&p, store));
            to_pay.push(json!({"invoice": number, "outstanding": outstanding.normalize().to_string(), "due_date": due, "payment": payment}));
        }
        let status = s(&sub, "status").unwrap_or_default();
        out.push(json!({
            "number": s(&sub, "number"), "status": status, "active": matches!(status, "Trialling" | "Active"), "plans": plans,
            "start_date": s(&sub, "start_date"), "current_period_start": s(&sub, "current_period_start"), "current_period_end": s(&sub, "current_period_end"),
            "next_invoice_date": s(&sub, "next_invoice_date"), "cancel_at_period_end": b(&sub, "cancel_at_period_end"), "cancellation_date": s(&sub, "cancellation_date"),
            "autopay": b(&sub, "autopay"), "to_pay": to_pay,
        }));
    }
    Ok(json!({"subscriptions": out}))
}

/// A subscription's submitted invoices with something left to pay, oldest first.
async fn unpaid(k: &Kernel, ctx: &Ctx, tx: &mut Tx, sub: Uuid) -> Result<Vec<Doc>> {
    let all = find(k, ctx, tx, "SalesInvoice", vec![Filter::eq("fin_subscription", sub.to_string())], Some("posting_date asc"), 500).await?;
    Ok(all.into_iter().filter(|i| i.get("docstatus").and_then(Value::as_i64) == Some(1) && d(i, "outstanding_amount") > Decimal::ZERO).collect())
}

/// One of the signed-in user's store subscriptions, by number: another's is not found.
async fn own_one(k: &Kernel, ctx: &Ctx, tx: &mut Tx, user: &Ctx, number: &str) -> Result<Doc> {
    let customers = customers_of(k, ctx, tx, &user.email).await?;
    let found = find(k, &elevated(user), tx, "Subscription", vec![Filter::eq("number", number)], None, 1).await?;
    found
        .into_iter()
        .find(|sub| id(sub, "customer").is_some_and(|c| customers.contains(&c)) && id(sub, "csub_sales_order").is_some())
        .ok_or_else(|| Error::NotFound("subscription".into()))
}

/// What a shopper asks of their own subscription from the store: cancel (always at the period's end), change its
/// plans (from the next period), keep it. Run as the shopper's own context elevated, so `outside` travels and
/// Finance applies its customer rules; the key is the shopper's request's.
pub async fn shopper_op(
    k: &Kernel,
    ctx: &Ctx,
    tx: &mut Tx,
    user: &Ctx,
    number: &str,
    op: &str,
    body: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Value> {
    let sub = own_one(k, ctx, tx, user, number).await?;
    let sid = id(&sub, "id").ok_or_else(|| Error::internal("subscription without id"))?;
    let (capability, params) = match op {
        // At the end of the period paid for, whatever the body says: a shopper cannot end it today.
        "cancel" => ("finance.subscription.cancel_subscription", json!({"at_period_end": true, "reason": body.get("reason").and_then(Value::as_str)})),
        "plan" => ("finance.subscription.change_plans", json!({"plans": body.get("plans").cloned().unwrap_or(Value::Null), "when": "Next Period"})),
        "keep" => ("finance.subscription.keep_subscription", json!({})),
        _ => return Err(Error::NotFound("subscription operation".into())),
    };
    let input = json!({"id": sid, "params": params});
    finance(k, &elevated(user), tx, capability, input, Some(format!("portal:{number}:{op}:{key}"))).await
}

/// The customer pays a renewal invoice through one of the store's methods: the live payment of that method, else a
/// new one (a live one of another method is voided first, and the shopper tries again once it ended).
pub async fn pay(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, user: &Ctx, number: &str, invoice: &str, gateway: &str) -> Result<Value> {
    let sub = own_one(k, ctx, tx, user, number).await?;
    let method = store.method(gateway).cloned().ok_or_else(|| Error::field("payment_method", "choose one of the store's payment methods"))?;
    let sid = id(&sub, "id").ok_or_else(|| Error::internal("subscription without id"))?;
    let inv = unpaid(k, &elevated(user), tx, sid)
        .await?
        .into_iter()
        .find(|i| s(i, "number") == Some(invoice))
        .ok_or_else(|| Error::field("invoice", "is not an unpaid invoice of this subscription"))?;
    let si = id(&inv, "id").unwrap_or_default();
    let pays = payments::of_source(k, ctx, tx, "SalesInvoice", si).await?;
    if let Some(live) = pays.iter().find(|p| p.live()) {
        if live.account.is_some() && live.account == method.pay_account {
            return Ok(json!({"payment": crate::orders::payment_view(live, store)}));
        }
        payments::void(k, ctx, tx, live, "the payer chose another way to pay").await?;
        return Err(Error::Conflict(crate::orders::CLOSING.into()));
    }
    let p = ask_renewal(k, ctx, tx, store, &inv, gateway, pays.len() + 1).await?.ok_or_else(|| Error::invalid("nothing is due on this invoice"))?;
    Ok(json!({"payment": crate::orders::payment_view(&p, store)}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_period_is_prepaid_not_invoiced() {
        let d = |y, m, dd| NaiveDate::from_ymd_opt(y, m, dd).unwrap();
        // Ordered 31 January on a monthly plan: the next period starts 28 February, so the order paid to the 27th.
        assert_eq!(prepaid_until(d(2026, 1, 31), "Month", 1), d(2026, 2, 27));
        assert_eq!(prepaid_until(d(2026, 3, 15), "Year", 1), d(2027, 3, 14));
    }

    #[test]
    fn the_first_period_is_the_orders() {
        let d = |y, m, dd| NaiveDate::from_ymd_opt(y, m, dd).unwrap();
        assert_eq!(next_period(d(2026, 1, 31), "Month", 1), d(2026, 2, 28), "a month end stays in its month");
        assert_eq!(next_period(d(2026, 3, 15), "Month", 3), d(2026, 6, 15));
        assert_eq!(next_period(d(2024, 2, 29), "Year", 1), d(2025, 2, 28));
        assert_eq!(next_period(d(2026, 3, 15), "Week", 2), d(2026, 3, 29));
        assert_eq!(next_period(d(2026, 3, 15), "Day", 10), d(2026, 3, 25));
    }
}
