//! The money side of web orders, now that Payments is the payment (design S1, M1a): the order's web status worked out
//! from what Payments says of its payments (`payments.rs`), cancelling a web order closes its payments, and a web
//! order's receipts (Payments books them on ERP's Payment Entry, naming the order) are applied to its invoice.

use crate::payments::{self, Pay};
use async_trait::async_trait;
use ferrum_app_erp::ledger::{self, Entry, Line};
use ferrum_domain::util::{b, company, d, id, money, rows, s, set, sys};
use ferrum_kernel::{Ctx, Doc, DocHook, Error, HookCtx, Kernel, Result, Tx};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::str::FromStr;
use uuid::Uuid;

/// Sets the order's web payment status, and the method it is paid with when a payment is asked.
pub(crate) async fn set_order_status(k: &Kernel, ctx: &Ctx, tx: &mut Tx, so: Uuid, status: &str, method: Option<&str>) -> Result<()> {
    let mut v = Doc::new();
    set(&mut v, "commerce_payment_status", status);
    if let Some(m) = method {
        set(&mut v, "commerce_payment_method", m);
    }
    k.set_values_tx(&sys(ctx), tx, "SalesOrder", so, v).await
}

/// A payment as one entry of `web_status`: (status, amount) in the words the order's status was always worked out in.
fn entry(p: &Pay) -> Option<(String, Decimal)> {
    let st = match p.status.as_str() {
        "Authorized" => "Authorized",
        "Open" | "Awaiting Payer" | "Processing" => "Initiated",
        // Taken after the order stopped wanting it: Payments gives it back, the order does not count it.
        "Captured" if p.late => return None,
        "Captured" => return Some(("Paid".into(), p.captured)),
        "Failed" => "Failed",
        "Expired" => "Expired",
        "Voided" => "Cancelled",
        _ => return None,
    };
    Some((st.into(), p.amount))
}

/// The order's web status from its payments (read from Payments now), its gift card's part and what refunds sent back.
pub async fn refresh_order(k: &Kernel, ctx: &Ctx, tx: &mut Tx, so: Uuid) -> Result<()> {
    let pays = payments::of_order(k, ctx, tx, so).await?;
    refresh_with(k, ctx, tx, so, &pays).await
}

/// The same, with the payments already read.
pub async fn refresh_with(k: &Kernel, ctx: &Ctx, tx: &mut Tx, so: Uuid, pays: &[Pay]) -> Result<()> {
    let sent: Decimal =
        sqlx::query_scalar("select coalesce(sum(amount), 0) from e_order_refund where tenant_id = $1 and sales_order = $2 and status = 'Refunded'")
            .bind(ctx.tenant)
            .bind(so)
            .fetch_one(&mut **tx)
            .await?;
    let order = k.get_tx(&sys(ctx), tx, "SalesOrder", so, false).await?;
    let (by_card, total) = (d(&order, "commerce_paid_by_card"), d(&order, "rounded_total"));
    let mut requests: Vec<(String, Decimal)> = pays.iter().filter_map(entry).collect();
    // The card paid first, at checkout: the oldest entry.
    if by_card > Decimal::ZERO {
        requests.push(("Paid".into(), by_card));
    }
    let captured = pays.iter().any(|p| p.taken() > Decimal::ZERO);
    let card_part = by_card > Decimal::ZERO && !captured && by_card < total;
    match web_status(&requests, sent, card_part) {
        Some(status) => set_order_status(k, ctx, tx, so, status, None).await,
        None => Ok(()),
    }
}

/// The status behind `refresh_order`: `requests` are (status, amount), newest first; `sent` is what refunds have
/// returned; `card_part` says a gift card paid part and nothing else paid yet.
pub(crate) fn web_status(requests: &[(String, Decimal)], sent: Decimal, card_part: bool) -> Option<&'static str> {
    let newest = requests.first().map(|(st, _)| st.as_str());
    // The rest of an order a gift card paid part of, still to pay.
    if newest == Some("Initiated") && sent.is_zero() {
        return Some("Pending");
    }
    // Held by the provider, to be taken at the first shipment; nothing taken yet (a card's part aside).
    if newest == Some("Authorized") && sent.is_zero() && (card_part || !requests.iter().any(|(st, _)| st == "Paid")) {
        return Some("Authorized");
    }
    let paid: Decimal = requests.iter().filter(|(st, _)| st == "Paid").map(|(_, a)| *a).sum();
    // A card that paid part and nothing else did: what became of the payment for the rest is the order's state.
    let rest = requests.iter().map(|(st, _)| st.as_str()).find(|st| *st != "Paid");
    if card_part
        && sent.is_zero()
        && let Some(st @ ("Failed" | "Expired" | "Cancelled")) = rest
    {
        return Some(match st {
            "Failed" => "Failed",
            "Expired" => "Expired",
            _ => "Cancelled",
        });
    }
    if requests.iter().any(|(st, _)| st == "Paid") {
        return Some(if sent <= Decimal::ZERO {
            "Paid"
        } else if sent >= paid {
            "Refunded"
        } else {
            "Partly Refunded"
        });
    }
    if sent > Decimal::ZERO {
        return Some("Refunded");
    }
    match newest {
        Some("Initiated") => Some("Pending"),
        Some("Authorized") => Some("Authorized"),
        Some("Failed") => Some("Failed"),
        Some("Expired") => Some("Expired"),
        Some("Cancelled") => Some("Cancelled"),
        _ => None,
    }
}

pub(crate) fn param_text(params: &Value, key: &str, max: usize) -> Result<Option<String>> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(v)) => {
            let v = v.trim();
            if v.chars().count() > max || v.chars().any(char::is_control) {
                return Err(Error::field(key, format!("at most {max} printable characters")));
            }
            Ok((!v.is_empty()).then(|| v.to_string()))
        }
        Some(_) => Err(Error::field(key, "must be text")),
    }
}

/// A decimal parameter given as text.
pub(crate) fn param_amount(params: &Value, key: &str) -> Result<Option<Decimal>> {
    param_text(params, key, 40)?.map(|a| Decimal::from_str(&a).map_err(|_| Error::field(key, "must be a decimal"))).transpose()
}

/// Web orders: the desk's and the shopper's actions; cancelling one closes its live payments (S1 2.16 rule 6: an
/// invoice is never cancelled in the transaction that voids), releases its coupon use and its gift card's hold.
pub struct WebOrderHook;

#[async_trait]
impl DocHook for WebOrderHook {
    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        Ok(Some(match name {
            "web_ship" => crate::ship::web_ship(hc, doc, params).await?,
            "web_invoice" => crate::ship::web_invoice(hc, doc).await?,
            "web_tracking_link" => crate::ship::tracking_link(hc, doc).await?,
            "web_cancel" => crate::refund::web_cancel(hc, doc, params).await?,
            "web_update_items" => crate::edit::web_update_items(hc, doc, params).await?,
            "web_resend_mail" => crate::resend::web_resend_mail(hc, doc, params).await?,
            "web_shopper_cancel" => crate::shopper::cancel(hc, doc, params).await?,
            "web_shopper_return" => crate::shopper::request_return(hc, doc, params).await?,
            _ => return Ok(None),
        }))
    }

    async fn before_cancel(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if !crate::installed(hc.ctx) || !b(doc, "commerce_web_order") {
            return Ok(());
        }
        let so = id(doc, "id").ok_or_else(|| Error::internal("order without id"))?;
        // Read from Payments, never decided from Commerce's own state: money taken goes back by a refund first.
        if payments::of_order(hc.kernel, hc.ctx, hc.tx, so).await?.iter().any(|p| p.taken() > Decimal::ZERO) {
            return Err(Error::invalid("this web order is paid: refund its payment before cancelling the order"));
        }
        Ok(())
    }

    async fn on_cancel(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if !crate::installed(hc.ctx) || !b(doc, "commerce_web_order") {
            return Ok(());
        }
        let so = id(doc, "id").ok_or_else(|| Error::internal("order without id"))?;
        let pays = payments::of_order(hc.kernel, hc.ctx, hc.tx, so).await?;
        for p in pays.iter().filter(|p| p.live()) {
            if let payments::Voided::Taken = payments::void(hc.kernel, hc.ctx, hc.tx, p, "the order was cancelled").await? {
                return Err(Error::invalid("a payment of this order was just taken: refund it before cancelling the order"));
            }
        }
        if let Some(coupon) = id(doc, "commerce_coupon") {
            crate::coupon::release(hc.tx, hc.ctx.tenant, coupon).await?;
        }
        // ERP lets go of value held for a cancelled order; the order forgets it was held.
        if d(doc, "commerce_card_held") > Decimal::ZERO {
            let mut v = Doc::new();
            set(&mut v, "commerce_card_held", money(Decimal::ZERO));
            set(&mut v, "commerce_card_hold", Value::Null);
            hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "SalesOrder", so, v).await?;
        }
        refresh_order(hc.kernel, &sys(hc.ctx), hc.tx, so).await
    }
}

/// A cancelled receipt of a web order (Payments' booking, naming the order) no longer pays it.
pub struct PaymentEntryHook;

#[async_trait]
impl DocHook for PaymentEntryHook {
    async fn on_cancel(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if !crate::installed(hc.ctx) || s(doc, "payments_source_entity") != Some("SalesOrder") {
            return Ok(());
        }
        let Some(so) = id(doc, "payments_source_id") else { return Ok(()) };
        refresh_order(hc.kernel, &sys(hc.ctx), hc.tx, so).await
    }
}

/// Applies a web order's receipts to its invoice when the invoice is submitted (and, from the sink, when a receipt
/// posts after the invoice), as if the receipt had referenced it (same receivable account). Each side gives up its own
/// base, the invoice at the rate it was raised at and the receipt at the rate it was received at, converted as the
/// company rounds; what the two differ by is an exchange difference cleared from the receivable, booked under the
/// receipt so cancelling it takes it back with the allocations.
pub struct AdvanceHook;

#[async_trait]
impl DocHook for AdvanceHook {
    async fn on_submit(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if !crate::installed(hc.ctx) || b(doc, "is_return") {
            return Ok(());
        }
        apply_advances(hc, doc).await
    }
}

/// The body of `AdvanceHook::on_submit`: the order's receipts (found by Payments' `payments_source_*` on ERP's
/// Payment Entry) applied to `doc`, a submitted invoice, oldest first.
pub(crate) async fn apply_advances(hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
    let mut orders: Vec<Uuid> = rows(doc, "items").iter().filter_map(|r| id(r, "sales_order")).collect();
    orders.sort();
    orders.dedup();
    let (Some(invoice), Some(customer), Some(company_id)) = (id(doc, "id"), id(doc, "customer"), id(doc, "company")) else { return Ok(()) };
    if orders.is_empty() {
        return Ok(());
    }
    let payments: Vec<Uuid> = sqlx::query_scalar(
        "select id from e_payment_entry where tenant_id = $1 and docstatus = 1 and customer = $2 \
         and ext->>'payments_source_entity' = 'SalesOrder' and nullif(ext->>'payments_source_id', '')::uuid = any($3) \
         order by posting_date, created_at",
    )
    .bind(hc.ctx.tenant)
    .bind(customer)
    .bind(&orders)
    .fetch_all(&mut **hc.tx)
    .await?;
    if payments.is_empty() {
        return Ok(());
    }
    let co = company(hc.kernel, &sys(hc.ctx), hc.tx, company_id).await?;
    let on = ferrum_domain::util::date(doc, "posting_date")?;
    for pe in payments {
        let Some(inv) = ledger::load_open_item(hc.tx, hc.ctx.tenant, invoice, true).await? else { break };
        if inv.outstanding <= Decimal::ZERO {
            break;
        }
        let Some(adv) = ledger::load_open_item(hc.tx, hc.ctx.tenant, pe, true).await? else { continue };
        if adv.status != "open" || adv.outstanding >= Decimal::ZERO || adv.currency != inv.currency || adv.account_id != inv.account_id {
            continue;
        }
        let amount = inv.outstanding.min(-adv.outstanding);
        let at = |rate: Decimal| ledger::round_as(amount * rate, co.precision, co.rounding);
        let base_inv = ledger::allocate(hc.kernel, hc.tx, hc.ctx, co.id, invoice, "PaymentEntry", pe, on, amount, at(inv.exchange_rate)).await?;
        let base_adv = -ledger::allocate(hc.kernel, hc.tx, hc.ctx, co.id, pe, "PaymentEntry", pe, on, -amount, -at(adv.exchange_rate)).await?;
        let diff = base_inv - base_adv;
        if !diff.is_zero() {
            let gl = co.require("exchange_gain_loss_account", "exchange gain/loss account")?;
            let mut entry = Entry::new(co.id, on, "PaymentEntry", pe, adv.number.clone());
            let (advance, against) = (adv.number.as_deref().unwrap_or_default(), s(doc, "number").unwrap_or_default());
            entry.memo = Some(format!("Exchange difference on advance {advance} against {against}"));
            entry.lines.push(
                Line::new(inv.account_id, -diff, &co.currency_code)
                    .txn(Decimal::ZERO, &inv.currency, Decimal::ONE)
                    .customer(inv.customer_id)
                    .against("SalesInvoice", invoice),
            );
            entry.lines.push(Line::new(gl, diff, &co.currency_code).remarks("Exchange difference"));
            ledger::post(hc.tx, hc.ctx, entry, co.precision).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_web_status_follows_the_payment_and_what_went_back() {
        let paid = |sent: &str| web_status(&[("Paid".into(), Decimal::from(100))], sent.parse().unwrap(), false);
        assert_eq!((paid("0"), paid("40"), paid("100")), (Some("Paid"), Some("Partly Refunded"), Some("Refunded")));
        assert_eq!(
            web_status(&[("Cancelled".into(), Decimal::from(100))], Decimal::from(100), false),
            Some("Refunded"),
            "a cancelled order's payment was reversed, not lost"
        );
        let open = |st: &str| web_status(&[(st.into(), Decimal::from(100))], Decimal::ZERO, false);
        assert_eq!(
            (open("Initiated"), open("Failed"), open("Expired"), open("Cancelled"), open("Odd")),
            (Some("Pending"), Some("Failed"), Some("Expired"), Some("Cancelled"), None)
        );
        // A paid payment anywhere in the list wins over a newer failed one.
        assert_eq!(web_status(&[("Failed".into(), Decimal::from(100)), ("Paid".into(), Decimal::from(100))], Decimal::ZERO, false), Some("Paid"));
        // A gift card paid part: the rest is still to pay; once paid, what went back counts against both.
        let split = |rest: &str, sent: i64| web_status(&[(rest.into(), Decimal::from(31)), ("Paid".into(), Decimal::from(500))], Decimal::from(sent), false);
        assert_eq!(
            (split("Initiated", 0), split("Paid", 0), split("Paid", 500), split("Paid", 531)),
            (Some("Pending"), Some("Paid"), Some("Partly Refunded"), Some("Refunded"))
        );
    }

    #[test]
    fn a_held_payment_is_authorized_until_it_is_taken() {
        let held = web_status(&[("Authorized".into(), Decimal::from(105))], Decimal::ZERO, false);
        assert_eq!(held, Some("Authorized"));
        // A card paid part and the rest is held: still Authorized, not Paid.
        assert_eq!(web_status(&[("Authorized".into(), Decimal::from(75)), ("Paid".into(), Decimal::from(30))], Decimal::ZERO, true), Some("Authorized"));
        // Taken: Paid.
        assert_eq!(web_status(&[("Paid".into(), Decimal::from(105))], Decimal::ZERO, false), Some("Paid"));
    }

    #[test]
    fn a_card_that_paid_part_is_not_the_order_paid() {
        let rest = |st: &str| web_status(&[(st.into(), Decimal::from(31)), ("Paid".into(), Decimal::from(500))], Decimal::ZERO, true);
        assert_eq!(
            (rest("Failed"), rest("Expired"), rest("Cancelled"), rest("Initiated"), rest("Paid")),
            (Some("Failed"), Some("Expired"), Some("Cancelled"), Some("Pending"), Some("Paid"))
        );
    }

    #[test]
    fn a_payment_maps_to_the_order_s_words() {
        let p = |status: &str, late: bool| Pay { status: status.into(), late, amount: Decimal::from(10), captured: Decimal::from(10), ..Default::default() };
        assert_eq!(entry(&p("Open", false)).unwrap().0, "Initiated");
        assert_eq!(entry(&p("Awaiting Payer", false)).unwrap().0, "Initiated");
        assert_eq!(entry(&p("Authorized", false)).unwrap().0, "Authorized");
        assert_eq!(entry(&p("Captured", false)).unwrap().0, "Paid");
        assert!(entry(&p("Captured", true)).is_none(), "a late capture is Payments' to give back");
        assert_eq!(entry(&p("Voided", false)).unwrap().0, "Cancelled");
    }
}
