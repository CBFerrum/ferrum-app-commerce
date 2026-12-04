//! Refunds and returns of web orders.
//!
//! A refund is a record, `OrderRefund`, of money going back to the shopper. It is one of two kinds:
//! a *return* (delivered goods come back: the goods go back into stock and the invoice is credited,
//! for the lines and quantities someone chose) or a *cancellation* (nothing shipped: the whole payment
//! goes back and the order is cancelled).
//!
//! The server works out what goes back (`amount`), by making the credit note and reading what it
//! comes to, and never takes the figure from the caller. A person at a screen approves it; the books of the
//! goods come first (stock returned by a return delivery note, the invoice credited), then the Payments app
//! gives the money back from the payment it took (`payments.payment_intent.refund`, design S1 M1b) and books
//! it, settling the credit note; its events, read back, finish the refund (`follow_refund`). A gift card's
//! part goes back onto the card (ERP's stored value) and store credit onto a new card, as before. If the books
//! refuse (a closed period, a missing account) the refund says why; `post_books` tries again once someone has
//! put that right.

use crate::payment::{param_text, refresh_order};
use crate::payments::{self, Pay};
use crate::store::{Store, notify_managers};
use async_trait::async_trait;
use ferrum_app_erp::ledger;
use ferrum_domain::util::{b, company, d, elevated, get, id, money, rows, s, set, sys};
use ferrum_kernel::{Action, Ctx, Doc, DocHook, Error, FieldError, HookCtx, Kernel, Result, Tx, outbox};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

/// What Commerce's own refunds hold of one payment (Payments' `refund_reserved` is the truth; this second sum keeps
/// two of Commerce's refunds of one order, under the order's lock, from both counting the same room).
async fn held_payment(tx: &mut Tx, tenant: Uuid, payment: Uuid, except: Option<Uuid>) -> Result<Decimal> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select coalesce(sum(amount), 0) from e_order_refund where tenant_id = $1 and payment = $2 and status in {HOLDING} and id is distinct from $3"
    )))
    .bind(tenant)
    .bind(payment.to_string())
    .bind(except)
    .fetch_one(&mut **tx)
    .await?)
}

/// What refunds hold of an order's gift card part (refunds naming no payment).
async fn held_card(tx: &mut Tx, tenant: Uuid, so: Uuid, except: Option<Uuid>) -> Result<Decimal> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select coalesce(sum(amount), 0) from e_order_refund where tenant_id = $1 and sales_order = $2 and payment is null and status in {HOLDING} \
         and id is distinct from $3"
    )))
    .bind(tenant)
    .bind(so)
    .bind(except)
    .fetch_one(&mut **tx)
    .await?)
}

/// A refund of a gift card's part: it names no payment of Payments.
fn is_card(doc: &Doc) -> bool {
    id(doc, "payment").is_none()
}

/// The refunds that hold part of an order's payment: asked for, approved, failed or done.
const HOLDING: &str = "('Requested', 'Approved', 'Refund Failed', 'Refunded')";

// ───────────────────────────── what can go back (pure) ─────────────────────────────

/// A line of a delivery note or an invoice, and how much of it can still go back.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Room {
    pub doc: Uuid,
    pub line: Uuid,
    pub qty: Decimal,
}

/// Takes `qty` out of the rooms, in order; `None` when they cannot hold it.
pub(crate) fn take(rooms: &[Room], qty: Decimal) -> Option<Vec<Room>> {
    let mut left = qty;
    let mut out = Vec::new();
    for r in rooms {
        if left <= Decimal::ZERO {
            break;
        }
        let q = left.min(r.qty);
        out.push(Room { qty: q, ..r.clone() });
        left -= q;
    }
    (left <= Decimal::ZERO).then_some(out)
}

/// Picks grouped by document, in the order the documents first appear.
pub(crate) fn group(picks: Vec<Room>) -> Vec<(Uuid, Vec<(Uuid, Decimal)>)> {
    let mut out: Vec<(Uuid, Vec<(Uuid, Decimal)>)> = Vec::new();
    for p in picks {
        let at = match out.iter().position(|(doc, _)| *doc == p.doc) {
            Some(at) => at,
            None => {
                out.push((p.doc, Vec::new()));
                out.len() - 1
            }
        };
        match out[at].1.iter_mut().find(|(line, _)| *line == p.line) {
            Some((_, q)) => *q += p.qty,
            None => out[at].1.push((p.line, p.qty)),
        }
    }
    out
}

/// How much of an order line may still come back. A delivery that came back lowers what the order
/// calls delivered, so what was restocked is added again; a credit note leaves what the order calls
/// billed alone; the units already asked for are taken off.
pub(crate) fn returnable(delivered: Decimal, billed: Decimal, restocked: Decimal, claimed: Decimal) -> Decimal {
    ((delivered + restocked).min(billed) - claimed).max(Decimal::ZERO)
}

/// A refund may not take back more than its payment still holds.
pub(crate) fn check_cap(paid: Decimal, held: Decimal, amount: Decimal, code: &str) -> Result<()> {
    if amount <= Decimal::ZERO {
        return Err(Error::invalid("there is nothing to send back"));
    }
    let left = (paid - held).max(Decimal::ZERO);
    if amount > left {
        return Err(Error::invalid(format!("at most {code} {} of this payment can still be sent back", left.normalize())));
    }
    Ok(())
}

/// What an error says, for a person.
fn explain(e: &Error) -> String {
    match e {
        Error::Validation(fields) => fields.iter().map(|f| f.message.clone()).collect::<Vec<_>>().join("; "),
        other => other.to_string(),
    }
}

/// A refusal of ERP's (on the credit note it drafts) as one sentence on the refund, not on fields of
/// a document the person never opened.
pub(crate) fn for_person(e: Error) -> Error {
    match e {
        Error::Validation(_) => Error::invalid(explain(&e)),
        other => other,
    }
}

// ───────────────────────────── reading the books ─────────────────────────────

#[derive(Default, Clone, Copy)]
pub(crate) struct Claims {
    pub all: Decimal,
    pub restocked: Decimal,
}

/// Units already asked to come back, per order line.
pub(crate) async fn claims(tx: &mut Tx, tenant: Uuid, so: Uuid, except: Option<Uuid>) -> Result<HashMap<String, Claims>> {
    let found: Vec<(String, Decimal, Decimal)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select l.sales_order_line, sum(l.qty), coalesce(sum(l.qty) filter (where r.booked and coalesce(l.restock, false)), 0) \
         from e_order_refund__lines l join e_order_refund r on r.tenant_id = l.tenant_id and r.id = l.parent_id \
         where r.tenant_id = $1 and r.sales_order = $2 and r.status in {HOLDING} and ($3::uuid is null or r.id <> $3) group by l.sales_order_line"
    )))
    .bind(tenant)
    .bind(so)
    .bind(except)
    .fetch_all(&mut **tx)
    .await?;
    Ok(found.into_iter().map(|(line, all, restocked)| (line, Claims { all, restocked })).collect())
}

/// Lines that are left once what came back is taken off (ERP keeps it on each line, `returned_qty`).
async fn left_on(tx: &mut Tx, sql: &str, tenant: Uuid, so: Uuid, line: Option<Uuid>, item: Option<Uuid>) -> Result<Vec<Room>> {
    let found: Vec<(Uuid, Uuid, Decimal)> =
        sqlx::query_as(sqlx::AssertSqlSafe(sql)).bind(tenant).bind(so).bind(line.map(|l| l.to_string())).bind(item).fetch_all(&mut **tx).await?;
    Ok(found.into_iter().map(|(doc, line, qty)| Room { doc, line, qty }).collect())
}

/// Invoice lines that billed an order line (or the order's lines of one item), newest invoice first,
/// with what credit notes have not taken back yet.
async fn invoice_rooms(tx: &mut Tx, tenant: Uuid, so: Uuid, line: Option<Uuid>, item: Option<Uuid>) -> Result<Vec<Room>> {
    left_on(
        tx,
        "select i.parent_id, i.id, i.qty - coalesce(i.returned_qty, 0) from e_sales_invoice__items i join e_sales_invoice s on s.tenant_id = i.tenant_id and s.id = i.parent_id \
         where i.tenant_id = $1 and s.docstatus = 1 and not coalesce(s.is_return, false) and i.sales_order = $2 \
         and ($3::text is null or i.so_line = $3) and ($4::uuid is null or i.item = $4) and i.qty - coalesce(i.returned_qty, 0) > 0 \
         order by s.posting_date desc, s.created_at desc, i.idx",
        tenant,
        so,
        line,
        item,
    )
    .await
}

/// Delivery note lines that delivered an order line, newest note first, less what came back.
async fn delivery_rooms(tx: &mut Tx, tenant: Uuid, so: Uuid, line: Uuid) -> Result<Vec<Room>> {
    left_on(
        tx,
        "select i.parent_id, i.id, i.qty - coalesce(i.returned_qty, 0) from e_delivery_note__items i join e_delivery_note n on n.tenant_id = i.tenant_id and n.id = i.parent_id \
         where i.tenant_id = $1 and n.docstatus = 1 and not coalesce(n.is_return, false) and i.sales_order = $2 and i.so_line = $3 \
         and ($4::uuid is null or i.item = $4) and i.qty - coalesce(i.returned_qty, 0) > 0 order by n.posting_date desc, n.created_at desc, i.idx",
        tenant,
        so,
        Some(line),
        None,
    )
    .await
}

/// Where an order's money goes back from: a gift card's part (its receipt), or one payment of Payments.
#[derive(Clone)]
enum Source {
    Card { entry: Uuid, paid: Decimal },
    Pay(Pay),
}

/// The order's sources of money, a gift card's first (money goes back where it came from, the card before the
/// rest), then its payments newest first; each with what it took and what is held of it, read now.
async fn sources(hc: &mut HookCtx<'_>, so: &Doc, except: Option<Uuid>) -> Result<Vec<(Source, Decimal, Decimal)>> {
    let so_id = id(so, "id").ok_or_else(|| Error::internal("order without id"))?;
    let mut out = Vec::new();
    let card = d(so, "commerce_paid_by_card");
    if card > Decimal::ZERO
        && let Some(entry) = id(so, "commerce_card_entry")
    {
        let held = held_card(hc.tx, hc.ctx.tenant, so_id, except).await?;
        out.push((Source::Card { entry, paid: card }, card, held));
    }
    for p in payments::of_order(hc.kernel, hc.ctx, hc.tx, so_id).await? {
        if p.taken() <= Decimal::ZERO {
            continue;
        }
        // Payments' reservation and Commerce's own, whichever holds more.
        let held = p.reserved.max(held_payment(hc.tx, hc.ctx.tenant, p.id, except).await?);
        out.push((Source::Pay(p.clone()), p.taken(), held));
    }
    Ok(out)
}

/// The source a new refund of `so` gives back from: the first with room left, else the first.
async fn paid_payment(hc: &mut HookCtx<'_>, so: &Doc) -> Result<(Source, Decimal, Decimal)> {
    let all = sources(hc, so, None).await?;
    let first = all.first().cloned().ok_or_else(|| Error::invalid("this order has no payment to send back"))?;
    Ok(all.into_iter().find(|(_, paid, held)| paid > held).unwrap_or(first))
}

/// Whether an order has begun to go out: delivered, or invoiced other than at checkout for a gift card.
fn started(so: &Doc) -> bool {
    let card_invoiced = d(so, "commerce_paid_by_card") > Decimal::ZERO;
    rows(so, "items").iter().any(|l| d(l, "delivered_qty") > Decimal::ZERO || (!card_invoiced && d(l, "billed_qty") > Decimal::ZERO))
}

/// How many ways an order was paid that hold money now (a gift card and a payment are two).
async fn payments_made(hc: &mut HookCtx<'_>, so: &Doc) -> Result<usize> {
    Ok(sources(hc, so, None).await?.len())
}

/// Sources of an order's money that no cancellation yet asks to send back.
async fn unclaimed_payments(hc: &mut HookCtx<'_>, so: &Doc) -> Result<usize> {
    let so_id = id(so, "id").unwrap_or_default();
    let claimed: Vec<Option<String>> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select payment from e_order_refund where tenant_id = $1 and sales_order = $2 and kind = 'Cancellation' and status in {HOLDING}"
    )))
    .bind(hc.ctx.tenant)
    .bind(so_id)
    .fetch_all(&mut **hc.tx)
    .await?;
    let all = sources(hc, so, None).await?;
    Ok(all
        .iter()
        .filter(|(src, _, _)| match src {
            Source::Card { .. } => !claimed.iter().any(Option::is_none),
            Source::Pay(p) => !claimed.iter().any(|c| c.as_deref() == Some(p.id.to_string().as_str())),
        })
        .count())
}

/// The cancellations of an order other than `this` that are not finished: (id, payment or "" for a card's, status).
async fn sibling_cancellations(tx: &mut Tx, tenant: Uuid, so: Uuid, this: Uuid) -> Result<Vec<(Uuid, String, String)>> {
    Ok(sqlx::query_as(
        "select id, coalesce(payment, ''), status from e_order_refund where tenant_id = $1 and sales_order = $2 and kind = 'Cancellation' and id <> $3 \
         and status in ('Requested', 'Approved', 'Refund Failed', 'Refunded') order by created_at",
    )
    .bind(tenant)
    .bind(so)
    .bind(this)
    .fetch_all(&mut **tx)
    .await?)
}

// ───────────────────────────── planning a return ─────────────────────────────

/// A line someone chose to send back.
#[derive(Debug, Clone)]
struct Asked {
    line: Uuid,
    qty: Decimal,
    restock: bool,
}

fn asked_lines(doc: &Doc) -> Vec<Asked> {
    rows(doc, "lines")
        .iter()
        .filter_map(|r| Some(Asked { line: s(r, "sales_order_line")?.parse().ok()?, qty: d(r, "qty"), restock: b(r, "restock") }))
        .collect()
}

/// What a return does to the books: the invoice lines to credit and the delivery note lines to
/// restock, and the lines to show.
struct Plan {
    /// Kept from what the credit notes credit, per cent (a restocking fee).
    fee: Decimal,
    shown: Vec<Value>,
    credit: Vec<(Uuid, Vec<(Uuid, Decimal)>)>,
    restock: Vec<(Uuid, Vec<(Uuid, Decimal)>)>,
}

async fn plan_return(hc: &mut HookCtx<'_>, so: &Doc, asked: &[Asked], shipping: bool, except: Option<Uuid>, fee: Decimal) -> Result<Plan> {
    let tenant = hc.ctx.tenant;
    let so_id = id(so, "id").ok_or_else(|| Error::internal("order without id"))?;
    if asked.is_empty() {
        return Err(Error::field("lines", "choose what comes back"));
    }
    let claimed = claims(hc.tx, tenant, so_id, except).await?;
    let order_lines = rows(so, "items");
    let (mut errors, mut shown, mut credit, mut restock) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut seen = HashSet::new();
    for (i, a) in asked.iter().enumerate() {
        let bad = |m: String| FieldError::new("qty", m).in_row("lines", i);
        let Some(row) = order_lines.iter().find(|r| id(r, "id") == Some(a.line)) else {
            errors.push(FieldError::new("sales_order_line", "is not a line of this order").in_row("lines", i));
            continue;
        };
        if !seen.insert(a.line) {
            errors.push(FieldError::new("sales_order_line", "is listed twice").in_row("lines", i));
            continue;
        }
        let name = s(row, "item_name").unwrap_or("this item").to_string();
        let have = claimed.get(&a.line.to_string()).copied().unwrap_or_default();
        let (delivered, billed) = (d(row, "delivered_qty"), d(row, "billed_qty"));
        if delivered.is_zero() {
            errors.push(bad(format!("{name} was not delivered; cancel the order instead")));
            continue;
        }
        if billed.is_zero() {
            errors.push(bad(format!("{name} is not invoiced yet: invoice the order first, a return credits an invoice")));
            continue;
        }
        let room = returnable(delivered, billed, have.restocked, have.all);
        if a.qty > room {
            errors.push(bad(if room.is_zero() {
                format!("{name} has all come back already")
            } else {
                format!("at most {} of {name} can still come back", room.normalize())
            }));
            continue;
        }
        let Some(from_invoices) = take(&invoice_rooms(hc.tx, tenant, so_id, Some(a.line), None).await?, a.qty) else {
            errors.push(bad(format!("the invoices do not cover {} of {name}", a.qty.normalize())));
            continue;
        };
        credit.extend(from_invoices);
        if a.restock {
            match take(&delivery_rooms(hc.tx, tenant, so_id, a.line).await?, a.qty) {
                Some(from_notes) => restock.extend(from_notes),
                None => {
                    errors.push(bad(format!("the deliveries do not cover {} of {name}", a.qty.normalize())));
                    continue;
                }
            }
        }
        shown.push(json!({"id": Uuid::now_v7().to_string(), "sales_order_line": a.line.to_string(), "item": s(row, "item"), "item_name": name, "qty": money(a.qty), "restock": a.restock}));
    }
    if shipping {
        let store = Store::load(hc.kernel, hc.ctx, hc.tx).await?;
        let charge = match store.shipping_item {
            Some(item) => take(&invoice_rooms(hc.tx, tenant, so_id, None, Some(item)).await?, Decimal::ONE),
            None => None,
        };
        match charge {
            Some(picks) => credit.extend(picks),
            None => errors.push(FieldError::new("include_shipping", "there is no delivery charge left to refund on this order")),
        }
    }
    if !errors.is_empty() {
        return Err(Error::Validation(errors));
    }
    Ok(Plan { fee, shown, credit: group(credit), restock: group(restock) })
}

/// The credit note for part of an invoice, as a draft: ERP's own `make_credit_note` (which carries
/// what is still returnable, each line naming the invoice line it gives back in `return_line`) cut
/// down to the lines and quantities that come back.
async fn credit_draft(hc: &mut HookCtx<'_>, actor: &Ctx, invoice: Uuid, picks: &[(Uuid, Decimal)], fee: Decimal) -> Result<Doc> {
    let si = get(hc.kernel, hc.ctx, hc.tx, "SalesInvoice", invoice).await?;
    let made = hc.kernel.run_action_tx(actor, hc.tx, "SalesInvoice", invoice, "make_credit_note", &json!({})).await?;
    let note = made.get("id").and_then(Value::as_str).and_then(|v| v.parse::<Uuid>().ok()).ok_or_else(|| Error::internal("no credit note was made"))?;
    let draft = get(hc.kernel, hc.ctx, hc.tx, "SalesInvoice", note).await?;
    let lines = rows(&draft, "items");
    let mut kept = Vec::new();
    for (line, q) in picks {
        let Some(now) = lines.iter().find(|l| id(l, "return_line") == Some(*line)) else {
            let name = rows(&si, "items").iter().find(|l| id(l, "id") == Some(*line)).and_then(|l| s(l, "item_name").map(str::to_string));
            let number = s(&si, "number").unwrap_or("the invoice");
            return Err(Error::invalid(format!("{} on {number} has already been credited in full", name.as_deref().unwrap_or("a line"))));
        };
        let mut row = json!({"id": now.get("id"), "qty": money(-*q)});
        if fee > Decimal::ZERO {
            // A restocking fee: the note credits what is left of each line's price after it.
            let hundred = Decimal::ONE_HUNDRED;
            row["discount_percent"] = money(hundred - (hundred - d(now, "discount_percent")) * (hundred - fee) / hundred);
        }
        kept.push(row);
    }
    let mut patch = Doc::new();
    set(&mut patch, "items", Value::Array(kept));
    // A fixed charge belongs to the whole invoice, not to a part of it.
    let taxes = rows(&draft, "taxes");
    if taxes.iter().any(|t| s(t, "charge_type") == Some("Actual")) {
        set(&mut patch, "taxes", Value::Array(taxes.into_iter().filter(|t| s(t, "charge_type") != Some("Actual")).map(Value::Object).collect()));
    }
    hc.kernel.update_tx(actor, hc.tx, "SalesInvoice", note, patch, None).await
}

async fn savepoint(tx: &mut Tx) -> Result<()> {
    sqlx::query("savepoint commerce_refund").execute(&mut **tx).await?;
    Ok(())
}

async fn release(tx: &mut Tx) -> Result<()> {
    sqlx::query("release savepoint commerce_refund").execute(&mut **tx).await?;
    Ok(())
}

async fn rollback(tx: &mut Tx) -> Result<()> {
    sqlx::query("rollback to savepoint commerce_refund").execute(&mut **tx).await?;
    release(tx).await
}

/// What the credit notes of a plan come to: made, read, and thrown away.
async fn estimate(hc: &mut HookCtx<'_>, plan: &Plan) -> Result<Decimal> {
    let actor = elevated(hc.ctx);
    savepoint(hc.tx).await?;
    let mut total = Decimal::ZERO;
    let mut failed = None;
    for (invoice, picks) in &plan.credit {
        match credit_draft(hc, &actor, *invoice, picks, plan.fee).await {
            Ok(note) => total += d(&note, "rounded_total").abs(),
            Err(e) => {
                failed = Some(for_person(e));
                break;
            }
        }
    }
    rollback(hc.tx).await?;
    failed.map_or(Ok(total), Err)
}

// ───────────────────────────── what the desk may ask for ─────────────────────────────

/// What a person may send back on an order, and what a choice comes to, for the desk's dialog: the lines that can
/// still come back and how many, the payment and what it still holds, whether the order can be cancelled with a refund
/// instead, and, when lines are chosen, the amount the server would work out. The declared collection action
/// `OrderRefund.plan`, which the desk only ever runs as a dry run (`Invocation::dry_run`): the transaction is rolled
/// back whatever it did, and its figures come from savepoints `plan_in` rolls back itself.
async fn plan_action(hc: &mut HookCtx<'_>, params: &Value) -> Result<Value> {
    hc.ctx.require("SalesOrder", Action::Read)?;
    let so =
        params.get("sales_order").and_then(Value::as_str).and_then(|v| v.parse::<Uuid>().ok()).ok_or_else(|| Error::field("sales_order", "is required"))?;
    let asked: Vec<Asked> = params
        .get("lines")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|l| l.as_object())
                .filter_map(|l| {
                    Some(Asked {
                        line: l.get("sales_order_line")?.as_str()?.parse().ok()?,
                        qty: d(l, "qty"),
                        restock: l.get("restock").and_then(Value::as_bool).unwrap_or(true),
                    })
                })
                .filter(|a| a.qty > Decimal::ZERO)
                .collect()
        })
        .unwrap_or_default();
    let cancel = params.get("kind").and_then(Value::as_str) == Some("Cancellation");
    let shipping = params.get("include_shipping").and_then(Value::as_bool).unwrap_or(false);
    plan_in(hc, so, &asked, shipping, cancel).await
}

async fn plan_in(hc: &mut HookCtx<'_>, so_id: Uuid, asked: &[Asked], shipping: bool, cancel: bool) -> Result<Value> {
    let tenant = hc.ctx.tenant;
    let so = hc.kernel.get_tx(&sys(hc.ctx), hc.tx, "SalesOrder", so_id, false).await?;
    if !b(&so, "commerce_web_order") {
        return Err(Error::NotFound("web order".into()));
    }
    let nothing = |why: &str| Ok(json!({"payable": false, "why": why}));
    if d(&so, "docstatus") != Decimal::ONE {
        return nothing("This order was cancelled.");
    }
    let (source, paid, already) = match paid_payment(hc, &so).await {
        Ok(p) => p,
        Err(Error::Invalid(_)) => return nothing("Nothing has been paid on this order, so there is no money to send back."),
        Err(e) => return Err(e),
    };
    let store = Store::load(hc.kernel, hc.ctx, hc.tx).await?;
    let code = store.currency_code.clone();
    let gateway = s(&so, "commerce_payment_method").unwrap_or_default().to_string();
    let (label, number, offline) = match &source {
        Source::Card { .. } => (Some(crate::gift_card::GIFT_CARD.to_string()), None, false),
        Source::Pay(p) => (store.method(&gateway).map(|m| m.label.clone()), Some(p.number.clone()), store.method(&gateway).is_some_and(|m| m.offline())),
    };
    let claimed = claims(hc.tx, tenant, so_id, None).await?;
    let lines: Vec<Value> = rows(&so, "items")
        .iter()
        .filter(|l| store.shipping_item.is_none() || id(l, "item") != store.shipping_item)
        .map(|l| {
            let have = claimed.get(s(l, "id").unwrap_or_default()).copied().unwrap_or_default();
            let room = if d(l, "billed_qty").is_zero() { Decimal::ZERO } else { returnable(d(l, "delivered_qty"), d(l, "billed_qty"), have.restocked, have.all) };
            json!({"id": s(l, "id"), "item": s(l, "item"), "name": s(l, "item_name"), "qty": money(d(l, "qty")), "delivered": money(d(l, "delivered_qty")), "invoiced": !d(l, "billed_qty").is_zero(),
                   "returnable": money(room), "rate": money(d(l, "rate"))})
        })
        .collect();
    let charge = match store.shipping_item {
        Some(item) => invoice_rooms(hc.tx, tenant, so_id, None, Some(item)).await?.first().map(|r| r.qty > Decimal::ZERO).unwrap_or(false),
        None => false,
    };
    let can_cancel = !started(&so) && unclaimed_payments(hc, &so).await? > 0;
    let estimate = if cancel {
        json!({"amount": money(if can_cancel { paid } else { Decimal::ZERO }), "errors": if can_cancel { json!([]) } else { json!(["Part of this order was delivered or invoiced, or its payment is already being sent back."]) }})
    } else if asked.is_empty() {
        Value::Null
    } else {
        match plan_return(hc, &so, asked, shipping, None, Decimal::ZERO).await {
            Ok(p) => match estimate(hc, &p).await {
                Ok(amount) => json!({"amount": money(amount), "errors": []}),
                Err(Error::Invalid(why)) => json!({"amount": money(Decimal::ZERO), "errors": [why]}),
                Err(e) => return Err(e),
            },
            Err(Error::Validation(f)) => json!({"amount": money(Decimal::ZERO), "errors": f.iter().map(|x| x.message.clone()).collect::<Vec<_>>()}),
            Err(e) => return Err(e),
        }
    };
    Ok(json!({
        "payable": true,
        "currency": code,
        "payment": {"gateway": gateway, "label": label, "number": number,
                    "paid": money(paid), "held": money(already), "refundable": money((paid - already).max(Decimal::ZERO)), "offline": offline},
        "cancel": {"allowed": can_cancel},
        "lines": lines,
        "shipping": {"available": charge},
        "estimate": estimate,
    }))
}

// ───────────────────────────── asking for a refund ─────────────────────────────

pub struct OrderRefundHook;

/// Fills a new refund: the order, the payment, the lines and what they come to.
async fn work_out(hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
    // The order is read with engine rights below: only someone who may read orders asks about one.
    hc.ctx.require("SalesOrder", Action::Read)?;
    let so_id = id(doc, "sales_order").ok_or_else(|| Error::field("sales_order", "is required"))?;
    // Locked, so two refunds of one order queue up and the second counts the first.
    let so = hc.kernel.get_tx(&sys(hc.ctx), hc.tx, "SalesOrder", so_id, true).await?;
    if !b(&so, "commerce_web_order") {
        return Err(Error::field("sales_order", "only web orders are refunded here"));
    }
    if d(&so, "docstatus") != Decimal::ONE {
        return Err(Error::field("sales_order", "this order was cancelled"));
    }
    let (source, paid, already) = paid_payment(hc, &so).await?;
    let store = Store::load(hc.kernel, &sys(hc.ctx), hc.tx).await?;
    let code = store.currency_code.clone();
    let amount = match s(doc, "kind") {
        Some("Cancellation") => {
            if started(&so) {
                return Err(Error::field("kind", "part of this order was delivered or invoiced: send back the goods instead"));
            }
            // An order paid two ways (a gift card and another) is cancelled by one refund for each, which only the
            // order's own Cancel Web Order asks for: the form asks for one payment's.
            if !hc.ctx.is_system && payments_made(hc, &so).await? > 1 {
                return Err(Error::field("kind", "this order was paid two ways: cancel it with Cancel Web Order on the order, which sends each payment back"));
            }
            if unclaimed_payments(hc, &so).await? == 0 {
                return Err(Error::invalid("this payment is already being sent back"));
            }
            set(doc, "lines", Value::Array(vec![]));
            set(doc, "include_shipping", false);
            paid - already
        }
        _ => {
            let asked: Vec<Asked> = asked_lines(doc);
            let plan = plan_return(hc, &so, &asked, b(doc, "include_shipping"), None, d(doc, "restocking_fee_percent")).await?;
            let amount = estimate(hc, &plan).await?;
            let lines: Vec<Value> = plan.shown;
            set(doc, "lines", Value::Array(lines));
            amount
        }
    };
    // Payments holds the truth of what the payment took and what refunds already hold (read above).
    check_cap(paid, already, amount, &code)?;
    set(doc, "company", s(&so, "company").unwrap_or_default());
    set(doc, "order_number", s(&so, "number").unwrap_or_default());
    set(doc, "customer", json!(s(&so, "customer")));
    set(
        doc,
        "payment",
        json!(match &source {
            Source::Pay(p) => Some(p.id.to_string()),
            Source::Card { .. } => None,
        }),
    );
    set(doc, "currency", json!(s(&so, "currency")));
    set(doc, "currency_code", code);
    set(doc, "amount", money(amount));
    set(doc, "requested_by", hc.ctx.email.clone());
    set(doc, "booked", false);
    Ok(())
}

#[async_trait]
impl DocHook for OrderRefundHook {
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        // Worked out once, when it is asked for; after that the server's figures stand.
        if s(doc, "currency_code").is_some() {
            return Ok(());
        }
        if s(doc, "kind") == Some("Payment") {
            return Err(Error::field("kind", "a payment's refund is asked for by the app that took the payment"));
        }
        work_out(hc, doc).await
    }

    async fn validate_change(&self, _hc: &mut HookCtx<'_>, old: Option<&Doc>, doc: &Doc) -> Result<()> {
        let Some(old) = old else { return Ok(()) };
        let lines = |d: &Doc| {
            rows(d, "lines")
                .iter()
                .map(|r| (s(r, "sales_order_line").map(str::to_string), r.get("qty").map(Value::to_string), b(r, "restock")))
                .collect::<Vec<_>>()
        };
        if ["sales_order", "kind", "reason", "include_shipping"].iter().any(|f| old.get(*f) != doc.get(*f)) || lines(old) != lines(doc) {
            return Err(Error::invalid("a refund cannot be changed once it is asked for: decline it and ask again"));
        }
        Ok(())
    }

    async fn after_save(&self, hc: &mut HookCtx<'_>, doc: &Doc, old: Option<&Doc>) -> Result<()> {
        if old.is_none()
            && let Some(refund) = id(doc, "id")
        {
            let what = match s(doc, "kind") {
                Some("Cancellation") => "cancelled order",
                Some("Payment") => "payment",
                Some("Adjustment") => "changed order",
                _ => "return",
            };
            let body = format!(
                "{} · {what} · {} {}",
                s(doc, "order_number").unwrap_or_default(),
                s(doc, "currency_code").unwrap_or_default(),
                d(doc, "amount").normalize()
            );
            notify_managers(hc.tx, hc.ctx.tenant, "A refund needs a decision", Some(&body), "OrderRefund", refund).await?;
        }
        Ok(())
    }

    async fn collection(&self, hc: &mut HookCtx<'_>, name: &str, params: &Value) -> Result<Option<Value>> {
        Ok(match name {
            "plan" => Some(plan_action(hc, params).await?),
            _ => None,
        })
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        let status = s(doc, "status").unwrap_or_default().to_string();
        let refund = id(doc, "id").ok_or_else(|| Error::internal("refund without id"))?;
        let sctx = sys(hc.ctx);
        Ok(Some(match name {
            "approve_refund" => {
                person(hc)?;
                // A refund is approved by a person at a screen (S1 2.6.2): Payments trusts Commerce's approval only
                // under its grant. The shopper's automatic cancellation (the system, `cancel_auto`) is the one path
                // without a person, and Payments honours it only under that grant.
                if !hc.ctx.is_system && !hc.ctx.at_screen() {
                    return Err(Error::Forbidden("a refund is approved by a person at a screen".into()));
                }
                if !matches!(status.as_str(), "Requested" | "Refund Failed") {
                    return Err(Error::Conflict(format!("this refund is {status}")));
                }
                let so = match id(doc, "sales_order") {
                    Some(so) => hc.kernel.get_tx(&sctx, hc.tx, "SalesOrder", so, true).await?,
                    None => return Err(Error::invalid("only a web order's refund is approved here")),
                };
                // Another refund may have been asked for since: the source must still hold this one.
                let room = sources(hc, &so, Some(refund)).await?.into_iter().find(|(src, _, _)| match src {
                    Source::Card { .. } => is_card(doc),
                    Source::Pay(p) => id(doc, "payment") == Some(p.id),
                });
                let (_, paid, already) = room.ok_or_else(|| Error::invalid("the payment it gives back from holds nothing now"))?;
                check_cap(paid, already, d(doc, "amount"), s(doc, "currency_code").unwrap_or_default())?;
                let mut v = Doc::new();
                set(&mut v, "status", "Approved");
                set(&mut v, "approved_by", hc.ctx.email.clone());
                set(&mut v, "approved_at", crate::now_str());
                set(&mut v, "refund_error", Value::Null);
                hc.kernel.set_values_tx(&sctx, hc.tx, "OrderRefund", refund, v).await?;
                // A gift card's part and store credit go back now (ERP's stored value), unless the order's other
                // payment is still on its way back: Payments can fail it, so the card waits for it (see `finish`).
                if is_card(doc) || s(doc, "destination") == Some("Store Credit") {
                    if s(doc, "kind") == Some("Cancellation")
                        && sibling_cancellations(hc.tx, hc.ctx.tenant, id(&so, "id").unwrap_or_default(), refund)
                            .await?
                            .iter()
                            .any(|(_, g, st)| !g.is_empty() && st != "Refunded")
                    {
                        return Ok(Some(json!({"status": "Approved", "waiting": "the order's other payment is being sent back first"})));
                    }
                    let approved = get(hc.kernel, hc.ctx, hc.tx, "OrderRefund", refund).await?;
                    return finish(hc, &approved, None, None).await.map(Some);
                }
                // The books of the goods first (return delivery, credit note), then Payments gives the money back.
                let approved = get(hc.kernel, hc.ctx, hc.tx, "OrderRefund", refund).await?;
                if s(doc, "kind") != Some("Cancellation") && !b(&approved, "booked") {
                    try_books(hc, &approved).await?;
                }
                let approved = get(hc.kernel, hc.ctx, hc.tx, "OrderRefund", refund).await?;
                ask_payments(hc, &approved, &so).await?
            }
            "decline" => {
                person(hc)?;
                // Asked of Payments already and waiting there for a person: decided there, not here.
                if id(doc, "payments_refund").is_some() && s(doc, "payments_refund_status") == Some("Requested") {
                    return Err(Error::invalid("decline it in Payments, where it waits"));
                }
                if !matches!(status.as_str(), "Requested" | "Refund Failed") {
                    return Err(Error::Conflict(format!("this refund is {status}")));
                }
                let note = param_text(params, "note", 2000)?;
                // A cancellation of an order paid two ways is one decision: declined for one payment, it is declined
                // for the other, unless that has already gone back (the order then stays cancelled by hand).
                let mut also = Vec::new();
                if s(doc, "kind") == Some("Cancellation")
                    && let Some(so) = id(doc, "sales_order")
                {
                    for (sib, _, st) in sibling_cancellations(hc.tx, hc.ctx.tenant, so, refund).await? {
                        if st == "Refunded" {
                            return Err(Error::invalid("the order's other payment has already gone back: finish this one too, or refund it another way"));
                        }
                        also.push(sib);
                    }
                }
                for r in std::iter::once(refund).chain(also) {
                    let mut v = Doc::new();
                    set(&mut v, "status", "Declined");
                    set(&mut v, "decision_note", json!(note));
                    hc.kernel.set_values_tx(&sctx, hc.tx, "OrderRefund", r, v).await?;
                }
                json!({"status": "Declined"})
            }
            "mark_refunded" => {
                person(hc)?;
                if !matches!(status.as_str(), "Requested" | "Approved" | "Refund Failed") {
                    return Err(Error::Conflict(format!("this refund is {status}")));
                }
                if matches!(s(doc, "payments_refund_status"), Some("Approved" | "Sent")) {
                    return Err(Error::invalid("Payments is sending it"));
                }
                let note = param_text(params, "note", 2000)?.ok_or_else(|| Error::field("note", "say how it was refunded"))?;
                finish(hc, doc, param_text(params, "refund_reference", 200)?, Some(note)).await?
            }
            "post_books" => {
                person(hc)?;
                if status != "Refunded" || b(doc, "booked") {
                    return Err(Error::Conflict("there is nothing left to post for this refund".into()));
                }
                let failed = try_books(hc, doc).await?;
                if let Some(so) = id(doc, "sales_order") {
                    refresh_order(hc.kernel, &sctx, hc.tx, so).await?;
                }
                if failed.is_none() {
                    release_waiting_card(hc, doc).await?;
                }
                json!({"booked": failed.is_none(), "error": failed})
            }
            _ => return Ok(None),
        }))
    }
}

/// Refunds are decided by people (a customer on the store's site is not the store's person).
fn person(hc: &HookCtx<'_>) -> Result<()> {
    if hc.ctx.outside {
        return Err(Error::Forbidden("a person at the store decides this".into()));
    }
    Ok(())
}

/// The words Payments refuses an app's approval with when no grant covers it: then the refund is asked without it
/// and waits in Payments for a person.
fn wants_a_grant(e: &Error) -> bool {
    matches!(e, Error::Forbidden(m) if m.contains("holds no grant") || m.contains("may decide at most"))
}

/// Asks Payments to give `doc` back from its payment (Y5), as the person approving it, under the refund's key; the
/// credit note named so Payments settles it. Without Commerce's grant the same call is made without approval and the
/// refund waits in Payments; any other refusal leaves it Refund Failed with Payments' words.
async fn ask_payments(hc: &mut HookCtx<'_>, doc: &Doc, so: &Doc) -> Result<Value> {
    let sctx = sys(hc.ctx);
    let refund = id(doc, "id").ok_or_else(|| Error::internal("refund without id"))?;
    let pay = id(doc, "payment").ok_or_else(|| Error::internal("refund without payment"))?;
    let number = s(so, "number").unwrap_or_default();
    let params = |approve: bool| {
        json!({"amount": money(d(doc, "amount")), "credit_note": s(doc, "credit_note"), "reason": "Requested by Customer",
               "note": format!("Order {number}: {}", s(doc, "kind").unwrap_or("Return")), "approve": approve})
    };
    let handle = crate::keys::handle()?;
    // The attempt is part of the key: a refund Payments read back Failed or Declined raised it (`failed`), so approving
    // again asks Payments anew instead of the gate replaying the dead refund's answer.
    let attempt = doc.get("payments_attempt").and_then(Value::as_i64).unwrap_or(0);
    let first = ferrum_kernel::capability::Invocation::new(payments::REFUND, json!({"id": pay, "params": params(true)}))
        .key(format!("order-refund:{refund}:{attempt}"));
    let mut waiting = false;
    let answer = match hc.kernel.call_tx(&handle, hc.ctx, hc.tx, &first).await {
        Ok(r) => Ok(r.result),
        Err(e) if wants_a_grant(&e) => {
            waiting = true;
            let ask = ferrum_kernel::capability::Invocation::new(payments::REFUND, json!({"id": pay, "params": params(false)}))
                .key(format!("order-refund:{refund}:{attempt}:ask"));
            hc.kernel.call_tx(&handle, hc.ctx, hc.tx, &ask).await.map(|r| r.result)
        }
        Err(e) => Err(e),
    };
    let mut v = Doc::new();
    let out = match answer {
        Ok(a) => {
            set(&mut v, "payments_refund", json!(a.get("refund").and_then(Value::as_str)));
            set(&mut v, "payments_refund_status", json!(a.get("status").and_then(Value::as_str)));
            if waiting {
                set(&mut v, "decision_note", "Waiting for approval in Payments");
            }
            json!({"status": "Approved", "payments": a.get("status"), "waiting": waiting.then_some("Waiting for approval in Payments")})
        }
        Err(e @ (Error::Invalid(_) | Error::Forbidden(_) | Error::Conflict(_) | Error::Validation(_))) => {
            let words = explain(&e).chars().take(2000).collect::<String>();
            set(&mut v, "status", "Refund Failed");
            set(&mut v, "refund_error", words.clone());
            json!({"status": "Refund Failed", "error": words})
        }
        Err(e) => return Err(e),
    };
    hc.kernel.set_values_tx(&sctx, hc.tx, "OrderRefund", refund, v).await?;
    Ok(out)
}

/// One of Payments' refund events (`refund_succeeded`, `refund_failed`, `refund_reversed`) about an order, claimed by
/// the sink: the OrderRefund found by `payments_refund` and locked, Payments' refund READ, the refund followed.
pub(crate) async fn follow_refund(k: &Kernel, ctx: &Ctx, tx: &mut Tx, payload: &Value) -> Result<()> {
    let Some(pr) = payload.get("refund").and_then(Value::as_str) else { return Ok(()) };
    let found: Option<Uuid> = sqlx::query_scalar("select id from e_order_refund where tenant_id = $1 and payments_refund = $2")
        .bind(ctx.tenant)
        .bind(pr)
        .fetch_optional(&mut **tx)
        .await?;
    let Some(refund) = found else { return Ok(()) };
    let doc = k.get_tx(ctx, tx, "OrderRefund", refund, true).await?;
    let read = k.call_tx(&crate::keys::handle()?, ctx, tx, &ferrum_kernel::capability::Invocation::new(payments::REFUND_READ, json!({"id": pr}))).await?.result;
    let status = read.get("status").and_then(Value::as_str).unwrap_or_default().to_string();
    let mut v = Doc::new();
    set(&mut v, "payments_refund_status", status.clone());
    k.set_values_tx(ctx, tx, "OrderRefund", refund, v).await?;
    let ent = k.entity(ctx, "OrderRefund")?;
    let mut hc = HookCtx { kernel: k, ctx, tx: &mut *tx, entity: &ent };
    match status.as_str() {
        "Succeeded" if s(&doc, "status") != Some("Refunded") => {
            let reference = read.get("provider_ref").and_then(Value::as_str).map(str::to_string);
            finish(&mut hc, &doc, reference, None).await?;
        }
        "Failed" | "Declined" if s(&doc, "status") == Some("Approved") => {
            let words = read.get("last_refusal").and_then(Value::as_str).unwrap_or("declined in Payments").to_string();
            failed(&mut hc, &doc, &words, true).await?;
        }
        "Reversed" if s(&doc, "status") == Some("Refunded") => {
            failed(&mut hc, &doc, "the refund came back", false).await?;
            if let Some(so) = id(&doc, "sales_order") {
                refresh_order(k, ctx, hc.tx, so).await?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// The refund did not reach the shopper: Refund Failed with the words, the managers told.
/// `ended`: Payments' refund ended without paying (Failed, Declined): the next approval is a new attempt.
async fn failed(hc: &mut HookCtx<'_>, doc: &Doc, words: &str, ended: bool) -> Result<()> {
    let refund = id(doc, "id").ok_or_else(|| Error::internal("refund without id"))?;
    let mut v = Doc::new();
    set(&mut v, "status", "Refund Failed");
    set(&mut v, "refund_error", words.chars().take(2000).collect::<String>());
    // Approving again asks Payments anew (its earlier refund ended, the amount freed), under the next attempt's key.
    set(&mut v, "payments_refund", Value::Null);
    if ended {
        set(&mut v, "payments_attempt", doc.get("payments_attempt").and_then(Value::as_i64).unwrap_or(0) + 1);
    }
    hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "OrderRefund", refund, v).await?;
    let body = format!("{}: {words}", s(doc, "order_number").unwrap_or_default());
    notify_managers(hc.tx, hc.ctx.tenant, "A refund could not be sent", Some(&body), "OrderRefund", refund).await
}

// ───────────────────────────── cancelling an order ─────────────────────────────

/// The reason a cancellation carries when nobody chose one: the seeded one, made when the workspace has
/// not been given it yet.
async fn cancel_reason(hc: &mut HookCtx<'_>) -> Result<Uuid> {
    reason_named(hc, "Cancelled before it shipped").await
}

/// The reason called `name`, made (never restocking) when the workspace has not been given it yet.
pub(crate) async fn reason_named(hc: &mut HookCtx<'_>, name: &str) -> Result<Uuid> {
    let sctx = sys(hc.ctx);
    if let Some(found) =
        ferrum_domain::util::find(hc.kernel, &sctx, hc.tx, "ReturnReason", vec![ferrum_kernel::Filter::eq("reason", name)], None, 1).await?.first()
    {
        return id(found, "id").ok_or_else(|| Error::internal("reason without id"));
    }
    let made = hc.kernel.insert_tx(&sctx, hc.tx, "ReturnReason", json!({"reason": name, "restock": false}).as_object().cloned().unwrap_or_default()).await?;
    id(&made, "id").ok_or_else(|| Error::internal("reason without id"))
}

/// Cancels a web order nothing of which has gone out: one that nothing was paid on is cancelled at once
/// (its requests close and a gift card's held value is let go); a paid one is cancelled by a refund for
/// each payment (a gift card's first), so the card gets its value back and the provider's part goes back
/// through its own path, and the order is cancelled when the last has gone. `approve` decides the refunds
/// as it asks for them: a card alone is then back in this transaction; a provider's refund is carried out by
/// the gateway and can fail, and then it is a refund in the state "Refund Failed" that a person retries.
pub async fn cancel_order(hc: &mut HookCtx<'_>, so: &Doc, reason: Option<Uuid>, note: Option<String>, approve: bool) -> Result<Value> {
    let so_id = id(so, "id").ok_or_else(|| Error::internal("order without id"))?;
    if d(so, "docstatus") != Decimal::ONE {
        return Err(Error::invalid("this order was cancelled already"));
    }
    if started(so) {
        return Err(Error::invalid("part of this order has been delivered or invoiced: it can no longer be cancelled, the goods can be sent back instead"));
    }
    let sctx = sys(hc.ctx);
    // Nothing taken but a payment still live: it is voided (M1a) and the order cancelled; one that took money in the
    // meantime is refunded like any other.
    for p in payments::of_order(hc.kernel, &sctx, hc.tx, so_id).await?.iter().filter(|p| p.live()) {
        payments::void(hc.kernel, &sctx, hc.tx, p, "the order was cancelled").await?;
    }
    let to_send = unclaimed_payments(hc, so).await?;
    if payments_made(hc, so).await? == 0 {
        hc.kernel.cancel_tx(&sctx, hc.tx, "SalesOrder", so_id, None).await?;
        return Ok(json!({"cancelled": true, "refunds": []}));
    }
    if to_send == 0 {
        return Err(Error::invalid("this order's payment is already being sent back"));
    }
    let reason = match reason {
        Some(r) => r,
        None => cancel_reason(hc).await?,
    };
    let mut made = Vec::new();
    for _ in 0..to_send {
        let refund = json!({"sales_order": so_id.to_string(), "kind": "Cancellation", "reason": reason.to_string(), "note": note, "notify_customer": true});
        let draft = hc.kernel.insert_tx(&sctx, hc.tx, "OrderRefund", refund.as_object().cloned().unwrap_or_default()).await?;
        made.push(id(&draft, "id").ok_or_else(|| Error::internal("refund without id"))?);
    }
    if approve {
        for r in &made {
            hc.kernel.run_action_tx(&sctx, hc.tx, "OrderRefund", *r, "approve_refund", &json!({})).await?;
        }
    }
    let mut out = Vec::new();
    for r in &made {
        let doc = get(hc.kernel, &sctx, hc.tx, "OrderRefund", *r).await?;
        out.push(json!({"id": r.to_string(), "payment": s(&doc, "payment"), "status": s(&doc, "status"), "amount": money(d(&doc, "amount"))}));
    }
    let after = get(hc.kernel, &sctx, hc.tx, "SalesOrder", so_id).await?;
    Ok(json!({"cancelled": d(&after, "docstatus") == Decimal::TWO, "refunds": out}))
}

/// The desk's "Cancel Web Order".
pub async fn web_cancel(hc: &mut HookCtx<'_>, so: &Doc, params: &Value) -> Result<Value> {
    crate::ship::guard(hc, so)?;
    let reason = param_text(params, "reason", 36)?.map(|r| r.parse::<Uuid>().map_err(|_| Error::field("reason", "choose one of the reasons"))).transpose()?;
    let approve = !matches!(param_text(params, "approve", 10)?.as_deref().map(str::to_ascii_lowercase).as_deref(), Some("no"));
    // Sending the money back now is a person's approval at a screen, as approving the refund itself is.
    if approve && !hc.ctx.at_screen() {
        return Err(Error::Forbidden("a refund is approved by a person at a screen: cancel with Send the money back now = No".into()));
    }
    cancel_order(hc, so, reason, param_text(params, "note", 2000)?, approve).await
}

// ───────────────────────────── the money is out ─────────────────────────────

/// The refund is done: noted on the refund and its payment, the books follow, the shopper is told.
async fn finish(hc: &mut HookCtx<'_>, doc: &Doc, reference: Option<String>, note: Option<String>) -> Result<Value> {
    let sctx = sys(hc.ctx);
    let refund = id(doc, "id").ok_or_else(|| Error::internal("refund without id"))?;
    let amount = d(doc, "amount");
    let mut v = Doc::new();
    set(&mut v, "status", "Refunded");
    set(&mut v, "refunded_at", crate::now_str());
    set(&mut v, "refund_error", Value::Null);
    if let Some(r) = reference {
        set(&mut v, "refund_reference", r);
    }
    if let Some(n) = note {
        set(&mut v, "decision_note", n);
    }
    // Refunded by a person without being approved first: that is the approval.
    if s(doc, "approved_by").is_none() && !hc.ctx.is_system {
        set(&mut v, "approved_by", hc.ctx.email.clone());
        set(&mut v, "approved_at", crate::now_str());
    }
    hc.kernel.set_values_tx(&sctx, hc.tx, "OrderRefund", refund, v).await?;
    let fresh = get(hc.kernel, hc.ctx, hc.tx, "OrderRefund", refund).await?;
    let failed = try_books(hc, &fresh).await?;
    match id(doc, "sales_order") {
        Some(so) => {
            refresh_order(hc.kernel, &sctx, hc.tx, so).await?;
            crate::edit::refresh_owed(hc.kernel, &sctx, hc.tx, so).await?;
            let order = get(hc.kernel, hc.ctx, hc.tx, "SalesOrder", so).await?;
            let event = json!({
                "sales_order": so, "number": s(doc, "order_number"), "refund": refund, "kind": s(doc, "kind"), "amount": money(amount), "currency": s(doc, "currency_code"),
                "payment": s(doc, "payment"), "email": s(&order, "commerce_contact_email"), "notify": b(doc, "notify_customer"),
            });
            outbox::enqueue(hc.tx, hc.ctx.tenant, "commerce.order_refunded", Some("SalesOrder"), Some(so), event).await?;
            if b(doc, "notify_customer") {
                let number = s(doc, "order_number").unwrap_or_default();
                let store = Store::load(hc.kernel, &sctx, hc.tx).await?;
                let mut values = serde_json::Map::new();
                values.insert("amount".into(), json!(crate::pages::money(s(doc, "currency_code").unwrap_or_default(), &amount.to_string(), store.precision)));
                values.insert("link".into(), json!(crate::tell::order_link(hc.kernel, hc.ctx.tenant, store.store_url.as_deref(), number, so).await?));
                crate::tell::message(hc.kernel, hc.tx, &sctx, "commerce.order_refunded", so, s(&order, "commerce_contact_email"), values, vec![]).await?;
            }
        }
        None => {}
    }
    if failed.is_none() {
        release_waiting_card(hc, doc).await?;
        if let Some(request) = id(doc, "return_request") {
            crate::shopper::refunded(hc.kernel, hc.ctx, hc.tx, request).await?;
        }
    }
    Ok(json!({"status": "Refunded", "booked": failed.is_none(), "booking_error": failed}))
}

/// The card's part of an order cancelled two ways goes back last, once the provider's part has gone and is
/// booked: the card refund that waited for it is finished now.
async fn release_waiting_card(hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
    let (Some(refund), Some(so)) = (id(doc, "id"), id(doc, "sales_order")) else { return Ok(()) };
    if s(doc, "kind") != Some("Cancellation") || is_card(doc) {
        return Ok(());
    }
    for (sib, payment, st) in sibling_cancellations(hc.tx, hc.ctx.tenant, so, refund).await? {
        if payment.is_empty() && st == "Approved" {
            let waiting = get(hc.kernel, hc.ctx, hc.tx, "OrderRefund", sib).await?;
            Box::pin(finish(hc, &waiting, None, None)).await?;
        }
    }
    Ok(())
}

/// Posts the books for a refunded refund, all or nothing. A refusal leaves it for a person (and
/// tells the managers): the money has gone either way.
async fn try_books(hc: &mut HookCtx<'_>, refund: &Doc) -> Result<Option<String>> {
    let sctx = sys(hc.ctx);
    let id_ = id(refund, "id").ok_or_else(|| Error::internal("refund without id"))?;
    savepoint(hc.tx).await?;
    let outcome = post_books(hc, refund).await;
    let mut v = Doc::new();
    let failed = match outcome {
        Ok(posted) => {
            release(hc.tx).await?;
            v = posted;
            set(&mut v, "booked", true);
            set(&mut v, "booking_error", Value::Null);
            None
        }
        Err(e) => {
            rollback(hc.tx).await?;
            let why = explain(&e).chars().take(1000).collect::<String>();
            set(&mut v, "booked", false);
            set(&mut v, "booking_error", why.clone());
            Some(why)
        }
    };
    hc.kernel.set_values_tx(&sctx, hc.tx, "OrderRefund", id_, v).await?;
    if let Some(why) = &failed {
        let body = format!("{}: {why}", s(refund, "order_number").unwrap_or_default());
        notify_managers(hc.tx, hc.ctx.tenant, "A refund could not be posted to the books", Some(&body), "OrderRefund", id_).await?;
    }
    Ok(failed)
}

/// The books of a refund: stock back, invoice credited, money out; or, for an order cancelled
/// before it shipped, its payment reversed and the order cancelled. Returns the fields to set.
async fn post_books(hc: &mut HookCtx<'_>, refund: &Doc) -> Result<Doc> {
    let actor = elevated(hc.ctx);
    let mut out = Doc::new();
    let so_id = id(refund, "sales_order").ok_or_else(|| Error::internal("refund without order"))?;
    // What an edit of the order took off it: Payments gives the surplus back and books it; no goods, no credit note.
    if s(refund, "kind") == Some("Adjustment") {
        return Ok(out);
    }
    if s(refund, "kind") == Some("Cancellation") {
        // A gift card's part cancelled gives its value back to the card (its receipt cancelled); a payment's part
        // Payments gives back and books itself.
        if is_card(refund) {
            let so = get(hc.kernel, hc.ctx, hc.tx, "SalesOrder", so_id).await?;
            if let Some(pe) = id(&so, "commerce_card_entry") {
                hc.kernel.cancel_tx(&actor, hc.tx, "PaymentEntry", pe, None).await?;
            }
        }
        // An order paid two ways is cancelled by the last of its refunds to finish (rule 6: never the invoice in the
        // transaction that voids: every payment here was taken and is refunded, none voided now).
        let open: i64 = sqlx::query_scalar(
            "select count(*) from e_order_refund where tenant_id = $1 and sales_order = $2 and kind = 'Cancellation' and status in ('Requested', 'Approved', 'Refund Failed') and id <> $3",
        )
        .bind(hc.ctx.tenant)
        .bind(so_id)
        .bind(id(refund, "id"))
        .fetch_one(&mut **hc.tx)
        .await?;
        if open > 0 {
            return Ok(out);
        }
        let invoices: Vec<Uuid> = sqlx::query_scalar(
            "select distinct v.id from e_sales_invoice v join e_sales_invoice__items i on i.tenant_id = v.tenant_id and i.parent_id = v.id \
             where v.tenant_id = $1 and i.sales_order = $2 and v.docstatus = 1 and not coalesce(v.is_return, false)",
        )
        .bind(hc.ctx.tenant)
        .bind(so_id)
        .fetch_all(&mut **hc.tx)
        .await?;
        for si in invoices {
            hc.kernel.cancel_tx(&actor, hc.tx, "SalesInvoice", si, None).await?;
        }
        hc.kernel.cancel_tx(&actor, hc.tx, "SalesOrder", so_id, None).await?;
        return Ok(out);
    }
    let so = get(hc.kernel, hc.ctx, hc.tx, "SalesOrder", so_id).await?;
    let asked = asked_lines(refund);
    let plan = plan_return(hc, &so, &asked, b(refund, "include_shipping"), id(refund, "id"), d(refund, "restocking_fee_percent")).await?;
    for (note, picks) in &plan.restock {
        let made = return_note(hc, &actor, *note, picks).await?;
        if out.get("delivery_note").is_none() {
            set(&mut out, "delivery_note", s(&made, "id").unwrap_or_default());
        }
    }
    let mut credits = Vec::new();
    for (invoice, picks) in &plan.credit {
        let draft = credit_draft(hc, &actor, *invoice, picks, plan.fee).await?;
        let note = id(&draft, "id").ok_or_else(|| Error::internal("credit note without id"))?;
        hc.kernel.submit_tx(&actor, hc.tx, "SalesInvoice", note, None).await?;
        credits.push(note);
    }
    if let Some(first) = credits.first() {
        set(&mut out, "credit_note", first.to_string());
    }
    if s(refund, "destination") == Some("Store Credit") {
        let entry = as_store_credit(hc, &actor, refund, &credits).await?;
        set(&mut out, "payment_entry", entry.to_string());
    } else if is_card(refund) {
        let so = get(hc.kernel, hc.ctx, hc.tx, "SalesOrder", so_id).await?;
        let pe_id = id(&so, "commerce_card_entry").ok_or_else(|| Error::internal("a gift card's part without its receipt"))?;
        let pe = get(hc.kernel, hc.ctx, hc.tx, "PaymentEntry", pe_id).await?;
        let entry = onto_card(hc, &actor, refund, &pe, &credits).await?;
        set(&mut out, "payment_entry", entry.to_string());
    }
    // A payment's part: Payments gives the money back and settles the credit note (named on its refund).
    close_if_done(hc, &actor, so_id, &asked).await?;
    Ok(out)
}

/// Delivery note that puts goods back: a return against the note that sent them.
async fn return_note(hc: &mut HookCtx<'_>, actor: &Ctx, note: Uuid, picks: &[(Uuid, Decimal)]) -> Result<Doc> {
    let from = get(hc.kernel, hc.ctx, hc.tx, "DeliveryNote", note).await?;
    let mut input = Doc::new();
    for f in
        ["company", "customer", "currency", "conversion_rate", "price_list", "tax_template", "set_warehouse", "ship_to", "customer_address", "discount_percent"]
    {
        if let Some(v) = from.get(f).filter(|v| !v.is_null()) {
            input.insert(f.to_string(), v.clone());
        }
    }
    set(&mut input, "is_return", true);
    set(&mut input, "return_against", note.to_string());
    let lines: Vec<Value> = rows(&from, "items")
        .iter()
        .filter_map(|l| {
            let (_, q) = picks.iter().find(|(line, _)| Some(*line) == id(l, "id"))?;
            let mut r = Doc::new();
            for f in ["item", "uom", "price_list_rate", "discount_percent", "warehouse", "batch_no", "serial_no", "sales_order", "so_line"] {
                if let Some(v) = l.get(f).filter(|v| !v.is_null()) {
                    r.insert(f.to_string(), v.clone());
                }
            }
            r.insert("qty".into(), money(*q));
            r.insert("return_line".into(), json!(s(l, "id")));
            Some(Value::Object(r))
        })
        .collect();
    set(&mut input, "items", Value::Array(lines));
    let draft = hc.kernel.insert_tx(actor, hc.tx, "DeliveryNote", input).await?;
    let id_ = id(&draft, "id").ok_or_else(|| Error::internal("return without id"))?;
    hc.kernel.submit_tx(actor, hc.tx, "DeliveryNote", id_, None).await
}

/// Puts a refund back onto the gift card that paid: a refund payment loading that card (ERP's stored
/// value), allocated to what the credit notes left owing the shopper.
async fn onto_card(hc: &mut HookCtx<'_>, actor: &Ctx, refund: &Doc, pe: &Doc, credits: &[Uuid]) -> Result<Uuid> {
    let account = id(pe, "stored_value_account").ok_or_else(|| Error::internal("a gift card's payment without its card"))?;
    let amount = d(refund, "amount");
    let mut left = amount;
    let mut references = Vec::new();
    for note in credits {
        let Some(item) = ledger::load_open_item(hc.tx, hc.ctx.tenant, *note, true).await? else { continue };
        let x = left.min(-item.outstanding);
        if x > Decimal::ZERO {
            references.push(json!({"invoice": note.to_string(), "allocated_amount": money(x)}));
            left -= x;
        }
    }
    if left > Decimal::ZERO {
        return Err(Error::invalid("the credit notes do not cover this refund: it goes back onto the card by hand"));
    }
    let remark =
        format!("Refund {} of web order {} onto its gift card", s(refund, "number").unwrap_or_default(), s(refund, "order_number").unwrap_or_default());
    let entry = json!({
        "company": s(refund, "company"), "posting_date": hc.ctx.today().to_string(), "payment_type": "Pay", "is_refund": true,
        "customer": s(pe, "customer"), "currency": s(pe, "currency"), "paid_amount": money(amount), "references": references,
        "stored_value_account": account.to_string(), "remarks": remark,
    });
    let draft = hc.kernel.insert_tx(actor, hc.tx, "PaymentEntry", entry.as_object().cloned().unwrap_or_default()).await?;
    let made = id(&draft, "id").ok_or_else(|| Error::internal("payment entry without id"))?;
    hc.kernel.submit_tx(actor, hc.tx, "PaymentEntry", made, None).await?;
    Ok(made)
}

/// A return refunded as store credit: the credit note's credit put onto a new store credit account (ERP's
/// stored value), whose code goes to the shopper once, as a secret value of its message.
async fn as_store_credit(hc: &mut HookCtx<'_>, actor: &Ctx, refund: &Doc, credits: &[Uuid]) -> Result<Uuid> {
    let store = Store::load(hc.kernel, &sys(hc.ctx), hc.tx).await?;
    let kind = store.policy.credit_kind.ok_or_else(|| Error::invalid("the store sets no store credit to refund to: refund it to the payment"))?;
    let note = credits.first().ok_or_else(|| Error::invalid("there is no credit note to put onto store credit"))?;
    let key = format!("commerce:store-credit:{}", id(refund, "id").unwrap_or_default());
    let out = ferrum_app_erp::stored_value::refund(hc.kernel, actor, hc.tx, kind, *note, None, None, Some(d(refund, "amount")), &key).await?;
    let payment =
        out.get("payment").and_then(Value::as_str).and_then(|p| p.parse::<Uuid>().ok()).ok_or_else(|| Error::internal("the store credit was not paid"))?;
    if let (Some(so), Some(code)) = (id(refund, "sales_order"), out.get("code").and_then(Value::as_str)) {
        let order = get(hc.kernel, hc.ctx, hc.tx, "SalesOrder", so).await?;
        let mut values = serde_json::Map::new();
        values.insert("code".into(), json!(code));
        values.insert("amount".into(), json!(crate::pages::money(&store.currency_code, &d(refund, "amount").to_string(), store.precision)));
        values.insert("store".into(), json!(store.name));
        crate::tell::message(
            hc.kernel,
            hc.tx,
            &sys(hc.ctx),
            "commerce.store_credit_issued",
            so,
            s(&order, "commerce_contact_email"),
            values,
            vec!["code".into()],
        )
        .await?;
    }
    Ok(payment)
}

/// Closes the order when nothing is left to ship once the returned goods are counted: otherwise the
/// returned units would show as still to deliver, and hold stock for a delivery nobody will make.
async fn close_if_done(hc: &mut HookCtx<'_>, actor: &Ctx, so_id: Uuid, this: &[Asked]) -> Result<()> {
    let so = get(hc.kernel, hc.ctx, hc.tx, "SalesOrder", so_id).await?;
    if matches!(s(&so, "status"), Some("Closed" | "Cancelled")) {
        return Ok(());
    }
    let before = claims(hc.tx, hc.ctx.tenant, so_id, None).await?;
    let nothing_left = rows(&so, "items").iter().all(|l| {
        let line = id(l, "id").unwrap_or_default();
        let back: Decimal = this.iter().filter(|a| a.line == line && a.restock).map(|a| a.qty).sum();
        // `before` already holds this refund's lines (it is not booked yet, so as claims only).
        let restocked = before.get(&line.to_string()).map(|c| c.restocked).unwrap_or_default() + back;
        d(l, "qty") - d(l, "delivered_qty") <= restocked
    });
    if nothing_left {
        hc.kernel.run_action_tx(actor, hc.tx, "SalesOrder", so_id, "close", &json!({})).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(v: &str) -> Decimal {
        v.parse().unwrap()
    }

    fn u(i: u128) -> Uuid {
        Uuid::from_u128(i)
    }

    #[test]
    fn a_quantity_is_taken_from_the_rooms_in_order() {
        let rs = vec![Room { doc: u(1), line: u(11), qty: n("2") }, Room { doc: u(2), line: u(21), qty: n("5") }];
        let took = take(&rs, n("3")).unwrap();
        assert_eq!(took.iter().map(|r| (r.doc, r.qty)).collect::<Vec<_>>(), vec![(u(1), n("2")), (u(2), n("1"))]);
        assert!(take(&rs, n("7")).is_some() && take(&rs, n("7.5")).is_none(), "seven fit, seven and a half do not");
        assert_eq!(group(took), vec![(u(1), vec![(u(11), n("2"))]), (u(2), vec![(u(21), n("1"))])]);
        let twice = group(vec![Room { doc: u(1), line: u(11), qty: n("1") }, Room { doc: u(1), line: u(11), qty: n("2") }]);
        assert_eq!(twice, vec![(u(1), vec![(u(11), n("3"))])], "the same line twice is one pick");
    }

    #[test]
    fn what_may_still_come_back() {
        // Two delivered and billed, none asked for: both may come back.
        assert_eq!(returnable(n("2"), n("2"), n("0"), n("0")), n("2"));
        // One came back and was restocked (the order now says one delivered): one is left.
        assert_eq!(returnable(n("1"), n("2"), n("1"), n("1")), n("1"));
        // One asked for and not booked yet: one is left.
        assert_eq!(returnable(n("2"), n("2"), n("0"), n("1")), n("1"));
        // Billed less than delivered: only what was billed can be credited.
        assert_eq!(returnable(n("3"), n("2"), n("0"), n("0")), n("2"));
        // Never below nothing.
        assert_eq!(returnable(n("1"), n("1"), n("0"), n("5")), Decimal::ZERO);
    }

    #[test]
    fn a_refund_may_not_take_more_than_the_payment_holds() {
        assert!(check_cap(n("100"), n("0"), n("100"), "INR").is_ok());
        assert!(check_cap(n("100"), n("40"), n("60"), "INR").is_ok());
        let over = check_cap(n("100"), n("40"), n("60.01"), "INR").unwrap_err().to_string();
        assert!(over.contains("INR 60"), "{over}");
        assert!(check_cap(n("100"), n("0"), Decimal::ZERO, "INR").is_err(), "nothing to send back");
        assert!(check_cap(n("100"), n("130"), n("1"), "INR").is_err(), "nothing left at all");
    }
}
