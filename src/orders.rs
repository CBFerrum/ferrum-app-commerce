//! Orders as customers see them: guest lookup (order number + email + the signed token from
//! checkout), signed-in customers' orders and invoices, reordering and paying again after a
//! failed or expired payment.
//!
//! A signed-in user acts for the customers ERP's portal finds for their address
//! (`erp::customers_of`, ERP's operation: the customer's own email, or one of its contacts'), never a guest
//! customer, whose email was never verified, so whoever typed it must not inherit (or expose)
//! those orders.

use crate::store::{Store, valid_gateway};
use crate::{payment, token};
use crate::erp::customers_of;
use ferrum_domain::util::{b, currency, d, find, get, id, rows, s};
use ferrum_kernel::vault::Derived;
use ferrum_kernel::{Ctx, Doc, Error, Filter, Kernel, ListQuery, Op, Result, Tx};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::HashMap;
use uuid::Uuid;

pub fn request_view(pr: &Doc, store: &Store) -> Value {
    let gateway = s(pr, "gateway").unwrap_or_default();
    let method = store.method(gateway);
    let open = s(pr, "status") == Some("Initiated");
    json!({
        "id": s(pr, "id"),
        "status": s(pr, "status"),
        "amount": d(pr, "amount").normalize().to_string(),
        "currency": s(pr, "currency_code"),
        "gateway": gateway,
        "label": method.map(|m| m.label.clone()).unwrap_or_else(|| gateway.to_string()),
        "instructions": method.and_then(|m| m.instructions.clone()),
        "payment_url": if open { s(pr, "payment_url") } else { None },
        "expires_at": s(pr, "expires_at"),
        "paid_at": s(pr, "paid_at"),
    })
}

/// An order for its customer: lines (shipping apart), totals, addresses, payments.
pub async fn order_view(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, so: &Doc) -> Result<Value> {
    let so_id = id(so, "id").ok_or_else(|| Error::internal("order without id"))?;
    let lines = rows(so, "items");
    let is_shipping = |l: &Doc| store.shipping_item.is_some() && id(l, "item") == store.shipping_item;
    let items: Vec<Uuid> = lines.iter().filter_map(|l| id(l, "item")).collect();
    // A workspace not yet updated has no ships-from date to read.
    let dated = ctx.schema.entity("WebsiteItem").is_some_and(|e| e.field("ships_from").is_some());
    let sql = if dated {
        "select item, slug, title, ships_from from e_website_item where tenant_id = $1 and item = any($2)"
    } else {
        "select item, slug, title, null::date from e_website_item where tenant_id = $1 and item = any($2)"
    };
    let today = ctx.today();
    let pages: HashMap<Uuid, (Option<String>, Option<String>, Option<chrono::NaiveDate>)> =
        sqlx::query_as::<_, (Uuid, Option<String>, Option<String>, Option<chrono::NaiveDate>)>(sql)
            .bind(ctx.tenant)
            .bind(&items)
            .fetch_all(&mut **tx)
            .await?
            .into_iter()
            .map(|(i, slug, title, ships)| (i, (slug, title, ships.filter(|d| *d > today))))
            .collect();
    let m = |v: Decimal| v.normalize().to_string();
    let goods: Vec<Value> = lines
        .iter()
        .filter(|l| !is_shipping(l))
        .map(|l| {
            let (slug, title, ships) = id(l, "item").and_then(|i| pages.get(&i)).cloned().unwrap_or_default();
            // A line still to deliver says when it ships, while that day is to come.
            let ships_from = ships.filter(|_| d(l, "delivered_qty") < d(l, "qty")).map(|d| d.to_string());
            json!({"item": slug, "title": title.or_else(|| s(l, "item_name").map(str::to_string)), "qty": m(d(l, "qty")), "price": m(d(l, "rate")),
                   "amount": m(d(l, "amount")), "delivered_qty": m(d(l, "delivered_qty")), "ships_from": ships_from})
        })
        .collect();
    let subtotal: Decimal = lines.iter().filter(|l| !is_shipping(l)).map(|l| d(l, "amount")).sum();
    let shipping_amount: Decimal = lines.iter().filter(|l| is_shipping(l)).map(|l| d(l, "amount")).sum();
    // A rule deleted since keeps the order readable.
    let shipping_label = match id(so, "commerce_shipping_rule") {
        Some(r) => match get(k, ctx, tx, "ShippingRule", r).await {
            Ok(rule) => s(&rule, "label").map(str::to_string),
            Err(Error::NotFound(_)) => None,
            Err(e) => return Err(e),
        },
        None => None,
    };
    let code = match id(so, "currency") {
        Some(c) => currency(k, ctx, tx, c).await?.0,
        None => store.currency_code.clone(),
    };
    let requests = find(k, ctx, tx, "PaymentRequest", vec![Filter::eq("sales_order", so_id.to_string())], Some("created_at desc"), 20).await?;
    let notes = find(
        k,
        ctx,
        tx,
        "DeliveryNote",
        vec![Filter::eq("items.sales_order", so_id.to_string()), Filter::eq("docstatus", 1), Filter::eq("is_return", false)],
        Some("posting_date asc"),
        20,
    )
    .await?;
    let shipments: Vec<Value> = notes
        .iter()
        .map(|n| {
            json!({"date": s(n, "posting_date"), "carrier": s(n, "transporter"), "tracking_number": s(n, "commerce_tracking_number"),
                   "tracking_url": s(n, "commerce_tracking_url").filter(|u| u.starts_with("https://"))})
        })
        .collect();
    // What the shopper may hear of refunds: those on their way and those done.
    let sent = find(
        k,
        ctx,
        tx,
        "OrderRefund",
        vec![Filter::eq("sales_order", so_id.to_string()), Filter { field: "status".into(), op: Op::In, value: json!(["Approved", "Refunded"]) }],
        Some("created_at asc"),
        20,
    )
    .await?;
    let refunds: Vec<Value> = sent
        .iter()
        .map(|r| json!({"status": s(r, "status"), "kind": s(r, "kind"), "amount": m(d(r, "amount")), "currency": s(r, "currency_code"), "date": s(r, "refunded_at").or(s(r, "approved_at")).map(|t| t.chars().take(10).collect::<String>())}))
        .collect();
    let taxes: Vec<Value> = rows(so, "taxes")
        .iter()
        .filter(|t| !d(t, "tax_amount").is_zero())
        .map(|t| json!({"description": s(t, "description"), "amount": m(if b(t, "deduct") { -d(t, "tax_amount") } else { d(t, "tax_amount") })}))
        .collect();
    Ok(json!({
        "number": s(so, "number"),
        "date": s(so, "posting_date"),
        "status": s(so, "status"),
        "delivered_percent": m(d(so, "per_delivered")),
        "fulfilment": crate::ship::fulfilment(d(so, "per_delivered")),
        "payment_status": s(so, "commerce_payment_status"),
        "payment_method": s(so, "commerce_payment_method"),
        "steps": steps(s(so, "commerce_payment_status"), s(so, "commerce_payment_method"), !shipments.is_empty()),
        "shipments": shipments,
        "refunds": refunds,
        "currency": code,
        "email": s(so, "commerce_contact_email"),
        "shipping_address": s(so, "commerce_shipping_address"),
        "billing_address": s(so, "commerce_billing_address"),
        "notes": s(so, "commerce_notes"),
        "items": goods,
        "shipping": {"method": shipping_label, "amount": m(shipping_amount)},
        "totals": {"subtotal": m(subtotal), "shipping": m(shipping_amount), "taxes": taxes, "total_taxes": m(d(so, "total_taxes")),
                   "grand_total": m(d(so, "grand_total")), "rounding_adjustment": m(d(so, "rounding_adjustment")), "rounded_total": m(d(so, "rounded_total"))},
        "payments": requests.iter().map(|r| request_view(r, store)).collect::<Vec<_>>(),
        "gift_card": crate::gift_card::view(tx, ctx.tenant, so).await?,
    }))
}

/// The address a shopper opens to follow an order, with no sign-in. The token rides in the fragment,
/// which a browser never sends to a server, so no log keeps it; the order page reads it from there.
pub fn tracking_url(store_url: &str, number: &str, order_token: &str) -> String {
    format!("{}/order#n={}&t={}", store_url.trim_end_matches('/'), crate::pages::enc(number), order_token)
}

/// The stages of an order as a shopper follows it, each done or not.
pub(crate) fn steps(payment: Option<&str>, method: Option<&str>, shipped: bool) -> Vec<Value> {
    let paid = matches!(payment, Some("Paid" | "Partly Refunded" | "Refunded" | "Not Required"));
    let label = match (payment, method) {
        (Some("Not Required"), _) => "Nothing to pay",
        (_, Some("Cash on Delivery")) if !paid => "Pay on delivery",
        _ => "Payment received",
    };
    vec![
        json!({"key": "placed", "label": "Order placed", "done": true}),
        json!({"key": "paid", "label": label, "done": paid}),
        json!({"key": "shipped", "label": "Shipped", "done": shipped}),
    ]
}

/// An order as the holder of its tracking link sees it: what was bought, what is due, where it
/// stands, and only the town it goes to. The link proves the order is theirs to follow, not that
/// the email or the street are theirs to read.
pub(crate) fn track_view(mut order: Value) -> Value {
    if let Some(m) = order.as_object_mut() {
        let town = m.get("shipping_address").and_then(Value::as_str).map(|a| {
            // The postal form ends with the locality and the country.
            let lines: Vec<&str> = a.lines().collect();
            lines.iter().rev().take(2).rev().copied().collect::<Vec<_>>().join(" · ")
        });
        for private in ["email", "billing_address", "notes", "shipping_address"] {
            m.remove(private);
        }
        m.insert("ship_to".into(), json!(town));
    }
    order
}

/// An order by number and its token alone (the tracking link). Every failure looks the same.
pub async fn tracked_order(k: &Kernel, ctx: &Ctx, tx: &mut Tx, number: &str, order_token: &str, key: Option<&Derived>) -> Result<Doc> {
    let hidden = || Error::NotFound("order".into());
    let so = web_order(k, ctx, tx, number).await?.ok_or_else(hidden)?;
    let so_id = id(&so, "id").ok_or_else(hidden)?;
    if !token::order_token_valid(so_id, order_token, key) {
        return Err(hidden());
    }
    Ok(so)
}

/// A web order by number, whole.
async fn web_order(k: &Kernel, ctx: &Ctx, tx: &mut Tx, number: &str) -> Result<Option<Doc>> {
    let number = number.trim();
    if number.is_empty() || number.len() > 64 {
        return Ok(None);
    }
    let found = find(k, ctx, tx, "SalesOrder", vec![Filter::eq("number", number), Filter::eq("commerce_web_order", true)], None, 1).await?;
    match found.first().and_then(|o| id(o, "id")) {
        Some(o) => Ok(Some(get(k, ctx, tx, "SalesOrder", o).await?)),
        None => Ok(None),
    }
}

/// Guest access: the order number, its contact email and its token must all match. Every
/// failure looks the same, so the endpoint reveals nothing about which part was wrong.
pub async fn guest_order(k: &Kernel, ctx: &Ctx, tx: &mut Tx, number: &str, email: &str, order_token: &str, key: Option<&Derived>) -> Result<Doc> {
    let hidden = || Error::NotFound("order".into());
    let so = web_order(k, ctx, tx, number).await?.ok_or_else(hidden)?;
    let so_id = id(&so, "id").ok_or_else(hidden)?;
    let email_ok = s(&so, "commerce_contact_email").is_some_and(|e| e.eq_ignore_ascii_case(email.trim()));
    let token_ok = token::order_token_valid(so_id, order_token, key);
    if !(email_ok && token_ok) {
        return Err(hidden());
    }
    Ok(so)
}

/// A signed-in customer's own order by number.
pub async fn own_order(k: &Kernel, ctx: &Ctx, tx: &mut Tx, user: &Ctx, number: &str) -> Result<Doc> {
    let so = web_order_any(k, ctx, tx, number).await?.ok_or_else(|| Error::NotFound("order".into()))?;
    let mine = customers_of(k, ctx, tx, &user.email).await?;
    if !id(&so, "customer").is_some_and(|c| mine.contains(&c)) {
        return Err(Error::NotFound("order".into()));
    }
    Ok(so)
}

/// Any submitted or cancelled order by number (portal customers also see orders taken by staff).
async fn web_order_any(k: &Kernel, ctx: &Ctx, tx: &mut Tx, number: &str) -> Result<Option<Doc>> {
    let number = number.trim();
    if number.is_empty() || number.len() > 64 {
        return Ok(None);
    }
    let found =
        find(k, ctx, tx, "SalesOrder", vec![Filter::eq("number", number), Filter { field: "docstatus".into(), op: Op::Gt, value: json!(0) }], None, 1).await?;
    match found.first().and_then(|o| id(o, "id")) {
        Some(o) => Ok(Some(get(k, ctx, tx, "SalesOrder", o).await?)),
        None => Ok(None),
    }
}

/// The payment request behind `id`, if the order token is the request's order's token.
pub async fn request_for_token(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, request: &str, order_token: &str, key: Option<&Derived>) -> Result<Value> {
    let hidden = || Error::NotFound("payment request".into());
    let pr_id = Uuid::parse_str(request.trim()).map_err(|_| hidden())?;
    let pr = match get(k, ctx, tx, "PaymentRequest", pr_id).await {
        Ok(pr) => pr,
        Err(Error::NotFound(_)) => return Err(hidden()),
        Err(e) => return Err(e),
    };
    let so = id(&pr, "sales_order").ok_or_else(hidden)?;
    if !token::order_token_valid(so, order_token, key) {
        return Err(hidden());
    }
    Ok(request_view(&pr, store))
}

/// A new payment request for an unpaid order (after a failed, expired or abandoned payment). An
/// open request of the same method is returned instead of a second one.
pub async fn pay_again(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, so: &Doc, gateway: &str, return_url: Option<String>) -> Result<Value> {
    if !valid_gateway(gateway) {
        return Err(Error::field("payment_method", "choose one of the store's payment methods"));
    }
    let method = store.method(gateway).cloned().ok_or_else(|| Error::field("payment_method", "choose one of the store's payment methods"))?;
    if d(so, "docstatus") != Decimal::ONE || matches!(s(so, "status"), Some("Closed" | "Cancelled")) {
        return Err(Error::invalid("this order can no longer be paid"));
    }
    let so_id = id(so, "id").ok_or_else(|| Error::internal("order without id"))?;
    let requests = find(k, ctx, tx, "PaymentRequest", vec![Filter::eq("sales_order", so_id.to_string())], Some("created_at desc"), 50).await?;
    // What is left to pay: the total less everything paid (a gift card's part among it) and less what a card
    // holds for the order until the rest is paid. A card that paid part leaves the rest payable.
    let paid: Decimal = requests.iter().filter(|r| s(r, "status") == Some("Paid") && d(r, "docstatus") == Decimal::ONE).map(|r| d(r, "amount")).sum();
    let held = d(so, "commerce_card_held");
    let due = d(so, "rounded_total") - paid - held;
    if due <= Decimal::ZERO {
        return Err(Error::invalid("this order is already paid"));
    }
    let now = crate::now();
    let open = |r: &&Doc| {
        s(r, "status") == Some("Initiated")
            && s(r, "expires_at").and_then(|t| ferrum_kernel::value::parse_datetime(t).ok()).is_none_or(|t| t > now)
            && d(r, "docstatus") == Decimal::ONE
    };
    if let Some(current) = requests.iter().find(open) {
        if s(current, "gateway") == Some(gateway) {
            return Ok(request_view(current, store));
        }
        // Switching methods: the old request stops being payable.
        k.cancel_tx(ctx, tx, "PaymentRequest", id(current, "id").unwrap_or_default(), None).await?;
    }
    Ok(request_view(&payment::open_request(k, ctx, tx, store, so, &method, return_url, due).await?, store))
}

async fn code_of(k: &Kernel, ctx: &Ctx, tx: &mut Tx, cache: &mut HashMap<Uuid, String>, cur: Option<Uuid>) -> Result<Option<String>> {
    let Some(c) = cur else { return Ok(None) };
    if let Some(code) = cache.get(&c) {
        return Ok(Some(code.clone()));
    }
    let code = currency(k, ctx, tx, c).await?.0;
    cache.insert(c, code.clone());
    Ok(Some(code))
}

/// A page of the signed-in customer's orders (newest first) or invoices.
pub async fn own_documents(k: &Kernel, ctx: &Ctx, user: &Ctx, entity: &str, cursor: Option<String>) -> Result<Value> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let mine = customers_of(k, ctx, &mut tx, &user.email).await?;
    let key = if entity == "SalesOrder" { "orders" } else { "invoices" };
    if mine.is_empty() {
        tx.commit().await?;
        return Ok(json!({key: [], "next_cursor": null}));
    }
    let statuses: Vec<i64> = if entity == "SalesOrder" { vec![1, 2] } else { vec![1] };
    let q = ListQuery {
        filters: vec![
            Filter { field: "customer".into(), op: Op::In, value: json!(mine.iter().map(Uuid::to_string).collect::<Vec<_>>()) },
            Filter { field: "docstatus".into(), op: Op::In, value: json!(statuses) },
        ],
        sort: Some("created_at desc".into()),
        limit: Some(20),
        cursor,
        ..Default::default()
    };
    let page = k.list(ctx, entity, &q).await?;
    let mut cache = HashMap::new();
    let mut out = Vec::with_capacity(page.rows.len());
    for r in &page.rows {
        let code = code_of(k, ctx, &mut tx, &mut cache, id(r, "currency")).await?;
        let m = |f: &str| d(r, f).normalize().to_string();
        out.push(if entity == "SalesOrder" {
            json!({"number": s(r, "number"), "date": s(r, "posting_date"), "status": s(r, "status"), "payment_status": s(r, "commerce_payment_status"),
                   "web_order": b(r, "commerce_web_order"), "currency": code, "grand_total": m("rounded_total")})
        } else {
            json!({"number": s(r, "number"), "date": s(r, "posting_date"), "due_date": s(r, "due_date"), "status": s(r, "status"), "currency": code,
                   "grand_total": m("rounded_total"), "outstanding": m("outstanding_amount")})
        });
    }
    tx.commit().await?;
    Ok(json!({key: out, "next_cursor": page.next_cursor}))
}

/// What reordering an earlier order puts in a new cart, line by line: the website item still published (none:
/// no longer sold), the quantity and the item's name. The shipping line is not one.
pub async fn reorder_lines(tx: &mut Tx, tenant: Uuid, store: &Store, so: &Doc) -> Result<Vec<(Option<Uuid>, Decimal, String)>> {
    let mut out = Vec::new();
    for l in rows(so, "items") {
        let Some(item) = id(&l, "item") else { continue };
        if store.shipping_item == Some(item) {
            continue;
        }
        let wid: Option<Uuid> = sqlx::query_scalar("select id from e_website_item where tenant_id = $1 and item = $2 and published")
            .bind(tenant)
            .bind(item)
            .fetch_optional(&mut **tx)
            .await?;
        out.push((wid, d(&l, "qty"), s(&l, "item_name").unwrap_or("an item").to_string()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tracking_link_keeps_its_token_out_of_the_request() {
        assert_eq!(tracking_url("https://shop.example.com/", "SO-2026-00001", "abc_DEF-123"), "https://shop.example.com/order#n=SO-2026-00001&t=abc_DEF-123");
        assert!(tracking_url("https://shop.example.com", "A B", "t").contains("#n=A%20B&"), "the number is encoded");
    }

    #[test]
    fn a_shopper_follows_three_steps() {
        let done = |v: Vec<Value>| v.iter().map(|s| s["done"].as_bool().unwrap()).collect::<Vec<_>>();
        assert_eq!(done(steps(Some("Pending"), Some("stripe"), false)), vec![true, false, false]);
        assert_eq!(done(steps(Some("Paid"), Some("stripe"), true)), vec![true, true, true]);
        assert_eq!(steps(Some("Pending"), Some("Cash on Delivery"), false)[1]["label"], json!("Pay on delivery"));
        assert_eq!(steps(Some("Paid"), Some("Cash on Delivery"), true)[1]["label"], json!("Payment received"));
        assert_eq!(steps(Some("Not Required"), None, false)[1]["label"], json!("Nothing to pay"));
    }

    #[test]
    fn the_link_holder_sees_the_town_not_the_street_or_the_email() {
        let order = json!({"number": "SO-1", "email": "asha@example.com", "billing_address": "x", "notes": "gate code 1234",
                           "shipping_address": "Asha Rao\n12 MG Road\nFlat 4\nBengaluru, Karnataka 560001\nIN", "items": [{"title": "Mug"}]});
        let seen = track_view(order);
        let raw = seen.to_string();
        for private in ["asha@example.com", "MG Road", "gate code", "Flat 4", "Asha Rao"] {
            assert!(!raw.contains(private), "{private} leaks: {raw}");
        }
        assert_eq!(seen["ship_to"], json!("Bengaluru, Karnataka 560001 · IN"));
        assert_eq!(seen["items"][0]["title"], json!("Mug"));
    }
}
