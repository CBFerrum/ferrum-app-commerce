//! Shopping carts: sales-shaped documents the hook prices on every change with the selling
//! engine (`pricing::calculate`: price list, pricing rules incl. coupon rules, taxes, totals), so
//! the client never sets a price. Shipping is a service line priced by the chosen rule.
//! Cart operations used by the storefront live here too; they take the cart row locked.

use crate::catalog::{self, available, stock_items, stock_view};
use crate::coupon;
use crate::shipping::{Place, Rule, enabled_rules};
use crate::store::{Store, valid_country};
use crate::token;
use async_trait::async_trait;
use ferrum_app_erp::pricing::{Side, calculate};
use ferrum_app_erp::promotion;
use ferrum_domain::util::{b, d, get, id, money, round, rows, s, set};
use ferrum_kernel::{Ctx, Doc, DocHook, Error, FieldError, HookCtx, Kernel, Result, Tx};
use ferrum_meta::EffEntity;
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use uuid::Uuid;

const PRICE_FIELDS: [&str; 8] =
    ["price_list_rate", "discount_percent", "promotion_percent", "rate", "amount", "net_amount", "base_net_amount", "item_tax_rates"];
/// Promotion codes one cart may carry at once.
const MAX_CODES: usize = 10;
const ADDRESS_PARTS: [&str; 6] = ["line1", "line2", "city", "state", "postal_code", "country"];

/// Goods lines (everything but the shipping charge).
pub fn goods(cart: &Doc) -> Vec<Doc> {
    rows(cart, "items").into_iter().filter(|r| !b(r, "is_shipping")).collect()
}

fn address_field(prefix: &str, part: &str) -> String {
    match part {
        "line1" | "line2" => format!("{prefix}_address_{part}"),
        other => format!("{prefix}_{other}"),
    }
}

/// A line a promotion added (a free item): priced and removed by the promotion, not by the shopper.
pub fn promoted(line: &Doc) -> bool {
    s(line, "added_by_promotion").is_some()
}

/// The promotion codes on a cart, as kept (capitals, commas between).
pub fn codes(cart: &Doc) -> Vec<String> {
    s(cart, "promotion_codes").unwrap_or_default().split(',').map(str::trim).filter(|c| !c.is_empty()).map(str::to_string).collect()
}

/// Multi-line postal form of the cart's shipping (`ship`) or billing (`bill`) address.
pub fn address_text(cart: &Doc, prefix: &str) -> Option<String> {
    let prefix = if prefix == "bill" && b(cart, "billing_same_as_shipping") { "ship" } else { prefix };
    let part = |p: &str| s(cart, &address_field(prefix, p));
    part("line1")?;
    let mut locality = [part("city"), part("state")].into_iter().flatten().collect::<Vec<_>>().join(", ");
    if let Some(pc) = part("postal_code") {
        if !locality.is_empty() {
            locality.push(' ');
        }
        locality.push_str(pc);
    }
    let lines = [s(cart, "contact_name"), part("line1"), part("line2"), Some(locality.as_str()).filter(|l| !l.is_empty()), part("country")];
    Some(lines.into_iter().flatten().collect::<Vec<_>>().join("\n"))
}

fn address_view(cart: &Doc, prefix: &str) -> Value {
    let mut m = Map::new();
    for p in ADDRESS_PARTS {
        m.insert(p.into(), json!(s(cart, &address_field(prefix, p))));
    }
    Value::Object(m)
}

/// What checkout still needs, as field names of the storefront API.
pub fn missing(cart: &Doc, shipping_rules_exist: bool) -> Vec<&'static str> {
    let mut out = Vec::new();
    if goods(cart).is_empty() {
        out.push("items");
    }
    if s(cart, "email").is_none() {
        out.push("email");
    }
    if s(cart, "contact_name").is_none() {
        out.push("name");
    }
    let complete = |prefix: &str| ["line1", "city", "country"].iter().all(|p| s(cart, &address_field(prefix, p)).is_some());
    if !complete("ship") {
        out.push("shipping_address");
    }
    if !b(cart, "billing_same_as_shipping") && !complete("bill") {
        out.push("billing_address");
    }
    if shipping_rules_exist && id(cart, "shipping_rule").is_none() {
        out.push("shipping_method");
    }
    out
}

pub async fn shipping_rules_exist(tx: &mut Tx, tenant: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar("select exists(select 1 from e_shipping_rule where tenant_id = $1 and enabled)").bind(tenant).fetch_one(&mut **tx).await?)
}

// ───────────────────────────── the hook ─────────────────────────────

pub struct CartHook;

#[async_trait]
impl DocHook for CartHook {
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        match s(doc, "status") {
            // Checked-out and expired carts are frozen; `validate` refuses the change.
            Some("Ordered" | "Expired") => return Ok(()),
            Some("Abandoned") => set(doc, "status", "Open"),
            _ => {}
        }
        let sctx = ferrum_domain::util::sys(hc.ctx);
        recalc(hc.kernel, &sctx, hc.tx, hc.entity, doc).await
    }

    async fn validate(&self, _hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        match s(doc, "status") {
            Some("Ordered") => Err(Error::Conflict("this cart has been checked out; start a new cart".into())),
            Some("Expired") => Err(Error::Conflict("this cart has expired; start a new cart".into())),
            _ => Ok(()),
        }
    }

    /// What a shopper does to the cart (`packages/commerce/entities/cart.yaml`): the storefront's routes and agents
    /// alike, as the system on the cart the kernel has locked. Answers the cart's id, status, count and total.
    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, cart: &Doc, params: &Value) -> Result<Option<Value>> {
        if name == "checkout" {
            return crate::checkout::place(hc, cart, params).await.map(Some);
        }
        if name == "request_phone_check" || name == "check_phone" {
            let sctx = ferrum_domain::util::sys(hc.ctx);
            let store = Store::load(hc.kernel, &sctx, hc.tx).await?;
            let done =
                if name == "check_phone" { crate::otp::check(hc, &store, cart, params).await? } else { crate::otp::request(hc, &store, cart, params).await? };
            return Ok(Some(done));
        }
        if !["add_item", "set_quantity", "set_details", "apply_code", "remove_code", "set_shipping", "identify"].contains(&name) {
            return Ok(None);
        }
        let sctx = ferrum_domain::util::sys(hc.ctx);
        let (k, ctx) = (hc.kernel, &sctx);
        let store = Store::load(k, ctx, hc.tx).await?;
        let text = |key: &str, max: usize| crate::payment::param_text(params, key, max);
        let required = |key: &str, max: usize| text(key, max)?.ok_or_else(|| Error::field(key, "is required"));
        let done = match name {
            "add_item" => add_item(k, ctx, hc.tx, &store, cart, &required("item", 200)?, qty_of(params.get("qty"), Some(Decimal::ONE))?).await?,
            "set_quantity" => set_qty(k, ctx, hc.tx, &store, cart, &required("line", 64)?, qty_of(params.get("qty"), None)?).await?,
            "set_details" => {
                let details = match params.get("details") {
                    Some(Value::Object(m)) => m.clone(),
                    Some(Value::String(t)) => match serde_json::from_str::<Value>(t) {
                        Ok(Value::Object(m)) => m,
                        _ => return Err(Error::field("details", "must be a JSON object")),
                    },
                    _ => return Err(Error::field("details", "must be a JSON object")),
                };
                set_details(k, ctx, hc.tx, &store, cart, &details).await?
            }
            "apply_code" => apply_coupon(k, ctx, hc.tx, &store, cart, &required("code", 64)?).await?,
            "remove_code" => remove_coupon(k, ctx, hc.tx, cart, text("code", 64)?.as_deref()).await?,
            "set_shipping" => set_shipping(k, ctx, hc.tx, cart, &required("shipping_method", 36)?).await?,
            _ => identify(k, ctx, hc.tx, cart, text("email", 254)?).await?,
        };
        Ok(Some(json!({
            "id": s(&done, "id"),
            "status": s(&done, "status"),
            "item_count": d(&done, "item_count").normalize().to_string(),
            "rounded_total": d(&done, "rounded_total").to_string(),
            "currency": store.currency_code,
        })))
    }
}

/// A quantity as a request gives it: a number or its text; `default` when left out (else it is required).
pub fn qty_of(v: Option<&Value>, default: Option<Decimal>) -> Result<Decimal> {
    let bad = || Error::field("qty", "must be a number");
    match v {
        None | Some(Value::Null) => default.ok_or_else(|| Error::field("qty", "is required")),
        Some(Value::String(v)) => v.trim().parse::<Decimal>().map_err(|_| bad()),
        Some(Value::Number(n)) => n.to_string().parse::<Decimal>().map_err(|_| bad()),
        Some(_) => Err(bad()),
    }
    .map(|q| q.normalize())
}

/// Whose cart it is: the email a shopper proved by signing in, and the customer linked to it (for their prices); none,
/// and it is a guest's again.
async fn identify(k: &Kernel, ctx: &Ctx, tx: &mut Tx, cart: &Doc, email: Option<String>) -> Result<Doc> {
    let mut patch = Doc::new();
    match email.map(|e| e.to_lowercase()) {
        // A guest's again: nothing of the customer's stays, their Address included (a guest is priced for the place they give).
        None => {
            patch.insert("user_email".into(), Value::Null);
            patch.insert("customer".into(), Value::Null);
            patch.insert("ship_to".into(), Value::Null);
        }
        Some(email) => {
            if id(cart, "customer").is_none()
                && let Some(c) = crate::erp::customers_of(k, ctx, tx, &email).await?.into_iter().next()
            {
                patch.insert("customer".into(), json!(c.to_string()));
            }
            patch.insert("user_email".into(), json!(email));
        }
    }
    save(k, ctx, tx, cart, patch).await
}

fn zero_totals(doc: &mut Doc) {
    for f in
        ["total", "total_discount", "net_total", "total_taxes", "grand_total", "rounding_adjustment", "rounded_total", "base_grand_total", "shipping_amount"]
    {
        set(doc, f, money(Decimal::ZERO));
    }
    set(doc, "taxes", Value::Array(vec![]));
    set(doc, "applied_promotions", Value::Array(vec![]));
}

fn clear_coupon(doc: &mut Doc) {
    for f in ["coupon", "coupon_code", "coupon_rule"] {
        set(doc, f, Value::Null);
    }
}

fn reset_prices(doc: &mut Doc) {
    let lines: Vec<Value> = goods(doc)
        .into_iter()
        .map(|mut l| {
            for f in PRICE_FIELDS {
                l.remove(f);
            }
            Value::Object(l)
        })
        .collect();
    set(doc, "items", Value::Array(lines));
    set(doc, "taxes", Value::Array(vec![]));
}

/// Prices the cart from scratch: store defaults, goods lines through the pricing engine, the
/// coupon (dropped when it lapsed), the shipping line, and the cart totals.
pub async fn recalc(k: &Kernel, ctx: &Ctx, tx: &mut Tx, ent: &EffEntity, doc: &mut Doc) -> Result<()> {
    // A recognised customer (the cart's, or the signed-in shopper's) is priced from their own price list.
    let customer = match (id(doc, "customer"), s(doc, "user_email")) {
        (Some(c), _) => Some(c),
        (None, Some(email)) => crate::erp::customers_of(k, ctx, tx, email).await?.into_iter().next(),
        _ => None,
    };
    let store = Store::load(k, ctx, tx).await?.for_customer(tx, ctx.tenant, customer).await?;
    let today = ctx.today().to_string();
    set(doc, "company", store.company.to_string());
    set(doc, "currency", store.currency.to_string());
    set(doc, "price_list", store.price_list.to_string());
    set(doc, "tax_template", json!(store.tax_template.map(|t| t.to_string())));
    set(doc, "set_warehouse", store.fulfilment_warehouse.to_string());
    set(doc, "channel", store.channel.clone());
    // Where it goes, as country rules read it, as soon as the shopper has said (before any Address exists):
    // the total shown is the total charged.
    if id(doc, "ship_to").is_none() {
        set(doc, "delivery_country", json!(s(doc, "ship_country")));
        set(doc, "delivery_region", json!(s(doc, "ship_state")));
    }
    set(doc, "posting_date", today.clone());
    set(doc, "conversion_rate", Value::Null);
    set(doc, "last_activity", crate::now_str());

    // Weights from the website items, refreshed on every change.
    let mut lines = goods(doc);
    let wis: Vec<Uuid> = lines.iter().filter_map(|l| id(l, "website_item")).collect();
    let weights: HashMap<Uuid, Decimal> =
        sqlx::query_as::<_, (Uuid, Decimal)>("select id, coalesce(weight_kg, 0) from e_website_item where tenant_id = $1 and id = any($2)")
            .bind(ctx.tenant)
            .bind(&wis)
            .fetch_all(&mut **tx)
            .await?
            .into_iter()
            .collect();
    let mut weight = Decimal::ZERO;
    for l in lines.iter_mut() {
        let w = id(l, "website_item").and_then(|wi| weights.get(&wi)).copied().unwrap_or_default() * d(l, "qty");
        weight += w;
        set(l, "weight_kg", money(w));
        set(l, "is_shipping", false);
    }
    set(doc, "items", Value::Array(lines.into_iter().map(Value::Object).collect()));
    reset_prices(doc);
    set(doc, "total_weight_kg", money(weight));

    // A coupon that lapsed (disabled, out of its dates) stops applying; limits are checked when
    // it is applied and again at checkout.
    if let Some(cid) = id(doc, "coupon") {
        let c = get(k, ctx, tx, "CouponCode", cid).await?;
        let lapsed = b(&c, "disabled") || s(&c, "valid_from").is_some_and(|f| f > today.as_str()) || s(&c, "valid_upto").is_some_and(|u| u < today.as_str());
        if lapsed {
            clear_coupon(doc);
        }
    }

    // Promotion codes that no longer open a promotion (used up, switched off) stop applying, as a
    // lapsed coupon does; ERP counts the uses when the order is submitted.
    let given = codes(doc);
    if !given.is_empty() {
        let (good, _) = promotion::check_codes(k, ctx, tx, &given).await?;
        set(doc, "promotion_codes", json!(good.iter().map(|c| c.code.as_str()).collect::<Vec<_>>().join(",")));
    }

    if goods(doc).is_empty() {
        zero_totals(doc);
        set(doc, "item_count", money(Decimal::ZERO));
        return Ok(());
    }
    calculate(k, ctx, tx, ent, doc, Side::Selling).await?;
    if let Some(cid) = id(doc, "coupon") {
        let min = d(&get(k, ctx, tx, "CouponCode", cid).await?, "min_order_amount");
        if min > Decimal::ZERO && list_subtotal(doc, store.precision) < min {
            clear_coupon(doc);
            reset_prices(doc);
            calculate(k, ctx, tx, ent, doc, Side::Selling).await?;
        }
    }

    // Shipping: the chosen rule if it still applies, else the only one that does.
    let subtotal: Decimal = goods(doc).iter().map(|l| d(l, "amount")).sum();
    let rules = enabled_rules(k, ctx, tx).await?;
    let place = Place::of_cart(doc);
    let applicable: Vec<(&Rule, Decimal)> = rules.iter().filter_map(|r| r.charge(&place, subtotal, weight).map(|c| (r, c))).collect();
    let chosen =
        id(doc, "shipping_rule").and_then(|rid| applicable.iter().find(|(r, _)| r.id == rid)).or(if applicable.len() == 1 { applicable.first() } else { None });
    set(doc, "shipping_rule", json!(chosen.map(|(r, _)| r.id.to_string())));
    let charge = chosen.map(|(_, c)| *c).unwrap_or_default();
    set(doc, "shipping_amount", money(charge));
    if charge > Decimal::ZERO {
        let item = store.shipping_item.ok_or_else(|| Error::Unavailable("shipping charges need the Shipping Item in Store Settings".into()))?;
        let mut items = rows(doc, "items");
        items.push(
            json!({"id": Uuid::now_v7().to_string(), "item": item.to_string(), "qty": "1", "price_list_rate": money(charge), "discount_percent": "0",
                   "is_shipping": true, "weight_kg": "0"})
            .as_object()
            .cloned()
            .unwrap_or_default(),
        );
        set(doc, "items", Value::Array(items.into_iter().map(Value::Object).collect()));
        calculate(k, ctx, tx, ent, doc, Side::Selling).await?;
        // What the shopper pays for delivery: the line's amount, after a free-delivery promotion.
        let line = rows(doc, "items").into_iter().find(|l| b(l, "is_shipping")).map(|l| d(&l, "amount")).unwrap_or_default();
        set(doc, "shipping_amount", money(line));
    }

    let lines = goods(doc);
    set(doc, "item_count", money(lines.iter().map(|l| d(l, "qty")).sum()));
    let charged: Decimal = lines.iter().map(|l| d(l, "amount")).sum();
    set(doc, "total_discount", money((list_subtotal(doc, store.precision) - charged).max(Decimal::ZERO)));
    Ok(())
}

/// Goods at list prices (before discounts), rounded per line like amounts are.
pub fn list_subtotal(cart: &Doc, precision: u32) -> Decimal {
    goods(cart).iter().map(|l| round(d(l, "price_list_rate") * d(l, "qty"), precision)).sum()
}

// ───────────────────────────── operations ─────────────────────────────

/// The cart behind a token, locked for this transaction.
pub async fn locate(k: &Kernel, ctx: &Ctx, tx: &mut Tx, cart_token: &str) -> Result<Doc> {
    if !token::well_formed(cart_token) {
        return Err(Error::NotFound("cart".into()));
    }
    let cid: Option<Uuid> = sqlx::query_scalar("select id from e_shopping_cart where tenant_id = $1 and token_hash = $2")
        .bind(ctx.tenant)
        .bind(token::hash(cart_token))
        .fetch_optional(&mut **tx)
        .await?;
    let cid = cid.ok_or_else(|| Error::NotFound("cart".into()))?;
    k.get_tx(ctx, tx, "ShoppingCart", cid, true).await
}

fn cart_id(cart: &Doc) -> Result<Uuid> {
    id(cart, "id").ok_or_else(|| Error::internal("cart without id"))
}

/// Rewrites kernel field errors in the storefront's terms (`ship_city` → `shipping_address.city`).
pub fn public_errors(e: Error) -> Error {
    match e {
        Error::Validation(fields) => Error::Validation(
            fields
                .into_iter()
                .map(|mut f| {
                    for (prefix, name) in [("ship", "shipping_address"), ("bill", "billing_address")] {
                        if let Some(part) = ADDRESS_PARTS.iter().find(|p| address_field(prefix, p) == f.field) {
                            f.field = format!("{name}.{part}");
                        }
                    }
                    if f.field == "contact_name" {
                        f.field = "name".into();
                    }
                    f.row = None;
                    f
                })
                .collect(),
        ),
        other => other,
    }
}

async fn save(k: &Kernel, ctx: &Ctx, tx: &mut Tx, cart: &Doc, patch: Doc) -> Result<Doc> {
    k.update_tx(ctx, tx, "ShoppingCart", cart_id(cart)?, patch, None).await.map_err(public_errors)
}

fn items_patch(lines: &[Doc]) -> Value {
    Value::Array(
        lines
            .iter()
            .map(|l| match s(l, "id") {
                Some(lid) => json!({"id": lid, "qty": l.get("qty")}),
                None => json!({"item": l.get("item"), "website_item": l.get("website_item"), "qty": l.get("qty")}),
            })
            .collect(),
    )
}

/// The website item behind a storefront reference (slug, or id), published with an enabled item.
pub async fn website_item(k: &Kernel, ctx: &Ctx, tx: &mut Tx, reference: &str) -> Result<Doc> {
    let unavailable = || Error::field("item", "this item is not available");
    let slug = match Uuid::parse_str(reference.trim()) {
        Ok(wid) => match get(k, ctx, tx, "WebsiteItem", wid).await {
            Ok(wi) => s(&wi, "slug").map(str::to_string).ok_or_else(unavailable)?,
            Err(Error::NotFound(_)) => return Err(unavailable()),
            Err(e) => return Err(e),
        },
        Err(_) => reference.trim().to_string(),
    };
    match catalog::published_by_slug(k, ctx, tx, &slug).await {
        Err(Error::NotFound(_)) => Err(unavailable()),
        other => other,
    }
}

/// List price of an item for the store today (price list, else the item's standard rate).
async fn has_price(tx: &mut Tx, ctx: &Ctx, store: &Store, item: Uuid) -> Result<bool> {
    let price: Option<Option<Decimal>> = sqlx::query_scalar(
        "select coalesce((select p.rate from e_item_price p where p.tenant_id = i.tenant_id and p.item = i.id and p.price_list = $3 \
           and p.valid_from <= $4 and (p.valid_upto is null or p.valid_upto >= $4) order by p.valid_from desc limit 1), nullif(i.standard_rate, 0)) \
         from e_item i where i.tenant_id = $1 and i.id = $2",
    )
    .bind(ctx.tenant)
    .bind(item)
    .bind(store.price_list)
    .bind(ctx.today())
    .fetch_optional(&mut **tx)
    .await?;
    Ok(price.flatten().is_some_and(|p| p > Decimal::ZERO))
}

/// Refuses quantities that are not positive, above the item's or store's limit, or fractional
/// for a whole-number unit.
pub async fn check_qty(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, wi: &Doc, qty: Decimal) -> Result<()> {
    if qty <= Decimal::ZERO {
        return Err(Error::field("qty", "must be greater than zero"));
    }
    let own = d(wi, "max_qty");
    let max = if own > Decimal::ZERO { own.min(store.max_qty_per_line) } else { store.max_qty_per_line };
    if qty > max {
        return Err(Error::field("qty", format!("at most {} per order", max.normalize())));
    }
    let item = get(k, ctx, tx, "Item", id(wi, "item").ok_or_else(|| Error::internal("website item without item"))?).await?;
    if let Some(uom) = id(&item, "stock_uom")
        && b(&get(k, ctx, tx, "Uom", uom).await?, "whole_number")
        && !qty.fract().is_zero()
    {
        return Err(Error::field("qty", "must be a whole number"));
    }
    Ok(())
}

/// Refuses a quantity of a stock item beyond what the store can sell (when it enforces stock).
/// Refuses more of a stock item than may be ordered now (`catalog::orderable`: what is there, and on back-order up
/// to its limit), when the store refuses quantities beyond stock.
pub async fn check_stock(tx: &mut Tx, ctx: &Ctx, store: &Store, item: Uuid, qty: Decimal) -> Result<()> {
    if !store.enforce_stock || !stock_items(tx, ctx.tenant, &[item]).await?.contains(&item) {
        return Ok(());
    }
    let have = available(tx, ctx.tenant, store, &[item]).await?.get(&item).copied().unwrap_or_default();
    let Some(avail) = catalog::orderable(have, catalog::later(tx, ctx, &[item]).await?.get(&item)) else { return Ok(()) };
    if qty <= avail {
        return Ok(());
    }
    Err(Error::field(
        "qty",
        if avail.is_zero() {
            "this item is out of stock".to_string()
        } else if store.show_stock_quantity {
            format!("only {} available", avail.normalize())
        } else {
            "not enough stock for this quantity".to_string()
        },
    ))
}

pub async fn add_item(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, cart: &Doc, reference: &str, qty: Decimal) -> Result<Doc> {
    let wi = website_item(k, ctx, tx, reference).await?;
    let item = id(&wi, "item").ok_or_else(|| Error::internal("website item without item"))?;
    // An item with variants is sold through them (a size, a colour), not by itself.
    let sold_by_variants: bool = sqlx::query_scalar("select exists(select 1 from e_website_item where tenant_id = $1 and variant_of = $2 and published)")
        .bind(ctx.tenant)
        .bind(id(&wi, "id"))
        .fetch_one(&mut **tx)
        .await?;
    if sold_by_variants {
        return Err(Error::field("item", "choose one of its variants, such as a size or a colour"));
    }
    if !has_price(tx, ctx, store, item).await? {
        return Err(Error::field("item", "this item is not for sale"));
    }
    let mut lines = goods(cart);
    let total = match lines.iter_mut().find(|l| id(l, "item") == Some(item)) {
        Some(line) => {
            let q = d(line, "qty") + qty;
            set(line, "qty", money(q));
            q
        }
        None => {
            if lines.len() >= store.max_cart_lines {
                return Err(Error::field("items", format!("a cart holds at most {} different items", store.max_cart_lines)));
            }
            lines.push(json!({"item": item.to_string(), "website_item": s(&wi, "id"), "qty": money(qty)}).as_object().cloned().unwrap_or_default());
            qty
        }
    };
    check_qty(k, ctx, tx, store, &wi, qty).await?;
    check_qty(k, ctx, tx, store, &wi, total).await?;
    check_stock(tx, ctx, store, item, total).await?;
    let mut patch = Doc::new();
    patch.insert("items".into(), items_patch(&lines));
    save(k, ctx, tx, cart, patch).await
}

/// Sets a line's quantity (0 removes it).
pub async fn set_qty(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, cart: &Doc, line: &str, qty: Decimal) -> Result<Doc> {
    let mut lines = goods(cart);
    let pos = lines.iter().position(|l| s(l, "id") == Some(line)).ok_or_else(|| Error::NotFound("cart line".into()))?;
    if qty.is_zero() {
        lines.remove(pos);
    } else {
        let wid = id(&lines[pos], "website_item").ok_or_else(|| Error::field("item", "this item is not available"))?;
        let wi = website_item(k, ctx, tx, &wid.to_string()).await?;
        check_qty(k, ctx, tx, store, &wi, qty).await?;
        let item = id(&lines[pos], "item").ok_or_else(|| Error::internal("cart line without item"))?;
        check_stock(tx, ctx, store, item, qty).await?;
        set(&mut lines[pos], "qty", money(qty));
    }
    let mut patch = Doc::new();
    patch.insert("items".into(), items_patch(&lines));
    save(k, ctx, tx, cart, patch).await
}

fn text(v: &Value, field: &str, max: usize) -> Result<Value> {
    match v {
        Value::Null => Ok(Value::Null),
        Value::String(t) => {
            let t = t.trim();
            if t.chars().count() > max {
                return Err(Error::field(field, format!("at most {max} characters")));
            }
            Ok(if t.is_empty() { Value::Null } else { json!(t) })
        }
        _ => Err(Error::field(field, "must be text")),
    }
}

/// Contact details and addresses. Keys left out stay as they are; an address replaces the
/// previous one whole.
pub async fn set_details(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, cart: &Doc, body: &Map<String, Value>) -> Result<Doc> {
    let mut patch = Doc::new();
    for (key, v) in body {
        match key.as_str() {
            "email" => {
                patch.insert("email".into(), text(v, "email", 254)?);
            }
            "phone" => {
                patch.insert("phone".into(), text(v, "phone", 40)?);
            }
            "name" => {
                patch.insert("contact_name".into(), text(v, "name", 140)?);
            }
            "notes" => {
                patch.insert("notes".into(), text(v, "notes", 2000)?);
            }
            // The shopper's consent to be reminded of a cart they leave (the abandoned cart reminder, and the
            // event other apps may act on); given or withdrawn here, at the details step of checkout.
            "reminder_consent" => {
                if ctx.schema.entity("ShoppingCart").is_some_and(|e| e.field("reminder_consent").is_some()) {
                    patch.insert("reminder_consent".into(), json!(v.as_bool().ok_or_else(|| Error::field(key, "must be true or false"))?));
                }
            }
            "billing_same_as_shipping" => {
                patch.insert("billing_same_as_shipping".into(), json!(v.as_bool().ok_or_else(|| Error::field(key, "must be true or false"))?));
            }
            "shipping_address" | "billing_address" => {
                let (prefix, name) = if key == "shipping_address" { ("ship", "shipping_address") } else { ("bill", "billing_address") };
                let addr = match v {
                    Value::Null => Map::new(),
                    Value::Object(m) => m.clone(),
                    _ => return Err(Error::field(name, "must be an object")),
                };
                if let Some(unknown) = addr.keys().find(|k| !ADDRESS_PARTS.contains(&k.as_str())) {
                    return Err(Error::field(format!("{name}.{unknown}"), "unknown field"));
                }
                for part in ADDRESS_PARTS {
                    let mut value = text(addr.get(part).unwrap_or(&Value::Null), &format!("{name}.{part}"), 200)?;
                    if part == "country"
                        && let Value::String(c) = &value
                    {
                        let code = c.to_uppercase();
                        if !valid_country(&code) {
                            return Err(Error::field(format!("{name}.country"), "use a two-letter ISO country code"));
                        }
                        if prefix == "ship" && !store.ships_to(&code) {
                            return Err(Error::field(format!("{name}.country"), "we do not ship to this country"));
                        }
                        value = json!(code);
                    }
                    patch.insert(address_field(prefix, part), value);
                }
                if prefix == "bill" && !body.contains_key("billing_same_as_shipping") {
                    patch.insert("billing_same_as_shipping".into(), json!(v.is_null()));
                }
            }
            other => return Err(Error::field(other, "unknown field")),
        }
    }
    // A known customer's orders go to an Address of theirs, and ERP resolves one for any document of a customer:
    // so that the cart is priced for the place just given (not the address they used last), it is that place's
    // Address (the one that says the same, else made, as at checkout).
    if let Some(customer) = id(cart, "customer")
        && patch.keys().any(|k| k.starts_with("ship_"))
    {
        let mut shape = cart.clone();
        shape.extend(patch.clone());
        if ["ship_address_line1", "ship_city", "ship_country"].iter().all(|f| s(&shape, f).is_some())
            && let Some(place) = crate::checkout::ship_to_address(k, ctx, tx, &shape, customer, false).await
        {
            patch.insert("ship_to".into(), json!(place.to_string()));
        }
    }
    save(k, ctx, tx, cart, patch).await
}

/// A code the shopper gives: the store's own coupon (one per cart, as before) or one of ERP's
/// promotion codes (several), priced by the same promotions as any sales order.
/// What a caller counted out of coupon guesses is told.
pub(crate) const TOO_MANY_CODES: &str = "too many wrong codes: try again in an hour";

pub async fn apply_coupon(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, cart: &Doc, code: &str) -> Result<Doc> {
    // Guesses are counted per cart on every path (staff, agents, custom frontends; the storefront also per network),
    // asked first so a counted-out caller is refused before the code is looked up.
    // ponytail: every attempt counts (Kernel::rate_limit has no peek), 20 an hour; one key with the network once the
    // platform's Trace::network() exists.
    let cart_key = format!("commerce:coupon:{}:cart:{}", ctx.tenant, s(cart, "id").unwrap_or_default());
    k.rate_limit(&cart_key, std::time::Duration::from_secs(3600), 20, TOO_MANY_CODES).await?;
    let code = coupon::normalize_code(code);
    let unknown = || Error::field("coupon_code", "this coupon code is not valid");
    if !coupon::valid_code(&code) {
        return Err(unknown());
    }
    let Some(c) = coupon::by_code(k, ctx, tx, &code).await? else {
        let mut given = codes(cart);
        if given.contains(&code) {
            return Ok(cart.clone());
        }
        // An unknown code and a used-up one get the same answer.
        if promotion::check_codes(k, ctx, tx, std::slice::from_ref(&code)).await?.0.is_empty() {
            return Err(unknown());
        }
        if given.len() >= MAX_CODES {
            return Err(Error::field("coupon_code", format!("a cart takes at most {MAX_CODES} codes")));
        }
        given.push(code);
        let mut patch = Doc::new();
        patch.insert("promotion_codes".into(), json!(given.join(",")));
        return save(k, ctx, tx, cart, patch).await;
    };
    let rule = id(&c, "pricing_rule").ok_or_else(unknown)?;
    let today = ctx.today().to_string();
    coupon::check(tx, ctx.tenant, &c, list_subtotal(cart, store.precision), id(cart, "customer"), s(cart, "email"), cart_id(cart)?, &today).await?;
    let before: Decimal = goods(cart).iter().map(|l| d(l, "amount")).sum();
    let mut patch = Doc::new();
    patch.insert("coupon".into(), json!(s(&c, "id")));
    patch.insert("coupon_code".into(), json!(code));
    patch.insert("coupon_rule".into(), json!(rule.to_string()));
    let updated = save(k, ctx, tx, cart, patch).await?;
    let after: Decimal = goods(&updated).iter().map(|l| d(l, "amount")).sum();
    if id(&updated, "coupon").is_none() || after >= before {
        return Err(Error::field("coupon_code", "this coupon does not apply to the items in your cart"));
    }
    Ok(updated)
}

/// Takes a code off the cart: the one given, or (none given) the store's coupon.
pub async fn remove_coupon(k: &Kernel, ctx: &Ctx, tx: &mut Tx, cart: &Doc, code: Option<&str>) -> Result<Doc> {
    let mut patch = Doc::new();
    match code.map(coupon::normalize_code) {
        Some(c) if s(cart, "coupon_code") != Some(c.as_str()) => {
            let left: Vec<String> = codes(cart).into_iter().filter(|x| *x != c).collect();
            patch.insert("promotion_codes".into(), json!(left.join(",")));
        }
        _ => clear_coupon(&mut patch),
    }
    save(k, ctx, tx, cart, patch).await
}

/// Shipping rules the cart can use now, with their charges.
pub async fn shipping_options(k: &Kernel, ctx: &Ctx, tx: &mut Tx, cart: &Doc) -> Result<Vec<(Rule, Decimal)>> {
    let subtotal: Decimal = goods(cart).iter().map(|l| d(l, "amount")).sum();
    let weight = d(cart, "total_weight_kg");
    let place = Place::of_cart(cart);
    Ok(enabled_rules(k, ctx, tx).await?.into_iter().filter_map(|r| r.charge(&place, subtotal, weight).map(|c| (r, c))).collect())
}

pub async fn set_shipping(k: &Kernel, ctx: &Ctx, tx: &mut Tx, cart: &Doc, rule: &str) -> Result<Doc> {
    let wanted = Uuid::parse_str(rule.trim()).map_err(|_| Error::field("shipping_method", "unknown shipping method"))?;
    if !shipping_options(k, ctx, tx, cart).await?.iter().any(|(r, _)| r.id == wanted) {
        return Err(Error::field("shipping_method", "this shipping method is not available for your cart and address"));
    }
    let mut patch = Doc::new();
    patch.insert("shipping_rule".into(), json!(wanted.to_string()));
    save(k, ctx, tx, cart, patch).await
}

/// The cart as the storefront sees it: no internal pricing fields, ids only where the UI needs
/// them (lines, shipping methods), stock as in/out unless the store shows quantities.
pub async fn view(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, cart: &Doc) -> Result<Value> {
    let lines = goods(cart);
    let wis: Vec<Uuid> = lines.iter().filter_map(|l| id(l, "website_item")).collect();
    let meta: HashMap<Uuid, (Option<String>, Option<String>, bool)> = sqlx::query_as::<_, (Uuid, Option<String>, Option<String>, bool)>(
        "select w.id, w.slug, w.title, coalesce(w.published, false) and not coalesce(i.disabled, false) from e_website_item w \
         join e_item i on i.tenant_id = w.tenant_id and i.id = w.item where w.tenant_id = $1 and w.id = any($2)",
    )
    .bind(ctx.tenant)
    .bind(&wis)
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .map(|(i, slug, title, sold)| (i, (slug, title, sold)))
    .collect();
    let images: HashMap<Uuid, (String, Option<String>)> = sqlx::query_as::<_, (Uuid, String, Option<String>)>(
        "select distinct on (parent_id) parent_id, image, alt_text from e_website_item__images where tenant_id = $1 and parent_id = any($2) order by parent_id, idx",
    )
    .bind(ctx.tenant)
    .bind(&wis)
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .map(|(p, url, alt)| (p, (url, alt)))
    .collect();
    let items: Vec<Uuid> = lines.iter().filter_map(|l| id(l, "item")).collect();
    let stock = stock_items(tx, ctx.tenant, &items).await?;
    let stocked: Vec<Uuid> = stock.iter().copied().collect();
    let avail = available(tx, ctx.tenant, store, &stocked).await?;
    let terms = catalog::later(tx, ctx, &items).await?;
    let m = |v: Decimal| v.normalize().to_string();
    let line_views: Vec<Value> = lines
        .iter()
        .map(|l| {
            let wi = id(l, "website_item");
            // An item unpublished (or deleted) since it was added: checkout refuses the line. A free
            // item a promotion added comes and goes with the promotion.
            let (slug, title, sold) = wi.and_then(|w| meta.get(&w)).cloned().unwrap_or((None, None, promoted(l)));
            let item = id(l, "item").unwrap_or_default();
            let have = avail.get(&item).copied().unwrap_or_default();
            let shown = stock_view(store, stock.contains(&item), have, terms.get(&item));
            let limited = stock.contains(&item) && store.enforce_stock;
            let enough = !limited || catalog::orderable(have, terms.get(&item)).is_none_or(|most| d(l, "qty") <= most);
            // More than is there, and taken: it ships when it is back.
            let backorder = limited && enough && d(l, "qty") > have.max(Decimal::ZERO);
            json!({
                "id": s(l, "id"),
                "item": slug,
                "title": title.or_else(|| s(l, "item_name").map(str::to_string)),
                "image": wi.and_then(|w| images.get(&w)).map(|(u, a)| json!({"url": u, "alt": a})),
                "qty": m(d(l, "qty")),
                "list_price": m(d(l, "price_list_rate")),
                "price": m(d(l, "rate")),
                "discount_percent": m(d(l, "discount_percent")),
                "promotion_percent": m(d(l, "promotion_percent")),
                "added_by_promotion": promoted(l),
                "amount": m(d(l, "amount")),
                "available": sold,
                "in_stock": shown.in_stock && enough,
                "backorder": backorder,
                "ships_from": shown.ships_from,
                "available_qty": shown.qty,
            })
        })
        .collect();
    let shipping = match id(cart, "shipping_rule") {
        Some(r) => {
            let rule = get(k, ctx, tx, "ShippingRule", r).await?;
            json!({"id": r, "label": s(&rule, "label"), "amount": m(d(cart, "shipping_amount"))})
        }
        None => Value::Null,
    };
    let taxes: Vec<Value> = rows(cart, "taxes")
        .iter()
        .filter(|t| !d(t, "tax_amount").is_zero())
        .map(|t| json!({"description": s(t, "description"), "amount": m(if b(t, "deduct") { -d(t, "tax_amount") } else { d(t, "tax_amount") })}))
        .collect();
    let subtotal: Decimal = lines.iter().map(|l| d(l, "amount")).sum();
    let applied = rows(cart, "applied_promotions");
    let mut promotions: Vec<(String, Decimal)> = Vec::new();
    for a in &applied {
        let title = s(a, "title").unwrap_or_default().to_string();
        match promotions.iter_mut().find(|(t, _)| *t == title) {
            Some((_, sum)) => *sum += d(a, "amount"),
            None => promotions.push((title, d(a, "amount"))),
        }
    }
    let code_views: Vec<Value> = codes(cart).iter().map(|c| json!({"code": c, "applied": applied.iter().any(|a| s(a, "code") == Some(c.as_str()))})).collect();
    let rules_exist = shipping_rules_exist(tx, ctx.tenant).await?;
    let status = match s(cart, "status") {
        Some("Abandoned") | None => "Open",
        Some(other) => other,
    };
    Ok(json!({
        "status": status,
        "currency": store.currency_code,
        "items": line_views,
        "item_count": m(d(cart, "item_count")),
        "coupon": s(cart, "coupon_code").map(|c| json!({"code": c})),
        "codes": code_views,
        "promotions": promotions.iter().map(|(t, a)| json!({"title": t, "amount": m(*a)})).collect::<Vec<_>>(),
        "shipping": shipping,
        "email": s(cart, "email"),
        "phone": s(cart, "phone"),
        "name": s(cart, "contact_name"),
        "notes": s(cart, "notes"),
        "shipping_address": address_view(cart, "ship"),
        "billing_same_as_shipping": b(cart, "billing_same_as_shipping"),
        "billing_address": address_view(cart, "bill"),
        "prices_include_tax": rows(cart, "taxes").iter().any(|t| b(t, "included_in_price")),
        "totals": {
            "subtotal": m(subtotal),
            "discount": m(d(cart, "total_discount")),
            "shipping": m(d(cart, "shipping_amount")),
            "taxes": taxes,
            "total_taxes": m(d(cart, "total_taxes")),
            "grand_total": m(d(cart, "grand_total")),
            "rounding_adjustment": m(d(cart, "rounding_adjustment")),
            "rounded_total": m(d(cart, "rounded_total")),
        },
        "missing": missing(cart, rules_exist),
    }))
}

/// Field errors naming what checkout still needs.
pub fn missing_error(missing: &[&str]) -> Error {
    Error::Validation(
        missing
            .iter()
            .map(|m| {
                FieldError::new(
                    *m,
                    match *m {
                        "items" => "your cart is empty",
                        "shipping_method" => "choose a shipping method available for your address",
                        _ => "is required to check out",
                    },
                )
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(v: Value) -> Doc {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn addresses_and_missing_details() {
        let mut cart = doc(json!({"contact_name": "Asha Rao", "ship_address_line1": "12 MG Road", "ship_city": "Bengaluru", "ship_state": "KA",
                                   "ship_postal_code": "560001", "ship_country": "IN", "billing_same_as_shipping": true,
                                   "items": [{"id": "a", "item": "x", "qty": "1"}, {"id": "s", "item": "ship", "is_shipping": true}]}));
        assert_eq!(address_text(&cart, "ship").unwrap(), "Asha Rao\n12 MG Road\nBengaluru, KA 560001\nIN");
        assert_eq!(address_text(&cart, "bill"), address_text(&cart, "ship"), "billing follows shipping");
        assert_eq!(goods(&cart).len(), 1, "the shipping line is not goods");
        assert_eq!(missing(&cart, true), vec!["email", "shipping_method"]);
        cart.insert("billing_same_as_shipping".into(), json!(false));
        cart.insert("email".into(), json!("a@x.in"));
        assert_eq!(missing(&cart, false), vec!["billing_address"]);
    }

    #[test]
    fn kernel_errors_speak_storefront() {
        let e = public_errors(Error::Validation(vec![FieldError::new("ship_city", "too long"), FieldError::new("contact_name", "x")]));
        let Error::Validation(f) = e else { panic!() };
        assert_eq!(f[0].field, "shipping_address.city");
        assert_eq!(f[1].field, "name");
    }
}
