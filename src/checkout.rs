//! Checkout: the cart's action `checkout` (`commerce.shopping_cart.checkout`), in its caller's transaction, turns a
//! cart into a customer, a submitted sales order and a payment request. It is done once per cart and client key: a
//! repeat with the same key answers the same order, another key gets a conflict. Prices, totals, the customer and
//! every status come from the server; the caller only chooses (payment method, details).

use crate::cart::{self, address_text, goods};
use crate::catalog::{allocate, available, available_by_warehouse, stock_items};
use crate::store::Store;
use crate::{coupon, gift_card, orders, payment, payments, token};
use ferrum_domain::util::{b, d, get, id, money, rows, s, set, sys};
use ferrum_kernel::vault::Derived;
use ferrum_kernel::{Ctx, Doc, Error, FieldError, Filter, HookCtx, Kernel, Result, Tx, outbox};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::str::FromStr;
use uuid::Uuid;

/// Idempotency keys: 8-200 visible ASCII characters.
pub fn valid_key(key: &str) -> bool {
    (8..=200).contains(&key.len()) && key.bytes().all(|c| c.is_ascii_graphic())
}

/// A payment return address must lie under the storefront's own URL.
pub fn return_url(store: &Store, raw: Option<&Value>) -> Result<Option<String>> {
    let Some(raw) = raw.filter(|v| !v.is_null()) else { return Ok(None) };
    let url = raw.as_str().map(str::trim).ok_or_else(|| Error::field("return_url", "must be text"))?;
    let base = store.store_url.as_deref().ok_or_else(|| Error::field("return_url", "the store has no storefront URL to return to"))?;
    let base = base.trim_end_matches('/');
    let under = url.len() <= 2000 && (url == base || url.starts_with(&format!("{base}/")) || url.starts_with(&format!("{base}?")));
    if !under || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(Error::field("return_url", "must be an address on the storefront"));
    }
    Ok(Some(url.to_string()))
}

fn split_name(full: &str) -> (String, Option<String>) {
    match full.trim().split_once(' ') {
        Some((first, last)) if !last.trim().is_empty() => (first.to_string(), Some(last.trim().to_string())),
        _ => (full.trim().to_string(), None),
    }
}

/// What a customer made at checkout takes from the cart and the store: its addresses and the store's group.
fn from_cart(store: &Store, cart: &Doc) -> Doc {
    let mut c = Doc::new();
    set(&mut c, "shipping_address", json!(address_text(cart, "ship")));
    set(&mut c, "billing_address", json!(address_text(cart, "bill")));
    set(&mut c, "customer_group", json!(store.default_customer_group.map(|g| g.to_string())));
    c
}

/// The customer an order belongs to, and whether it was made now. A signed-in shopper proved their email (`proven`, the
/// cart's `user_email`, which only `identify` sets): a customer it
/// is linked to, else theirs, found or made by ERP under a lock on the address held to the end of this transaction, so
/// two first orders at once make one customer; only the one made now takes the cart's addresses and the store's group.
/// A guest never attaches to an existing customer (that would hand them its history and addresses), so every guest
/// checkout makes a new guest customer.
async fn resolve_customer(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, cart: &Doc, proven: Option<&str>) -> Result<(Uuid, bool)> {
    if let Some(email) = proven {
        if let Some(c) = crate::erp::customers_of(k, ctx, tx, email).await?.first() {
            return Ok((*c, false));
        }
        let (c, made) = crate::erp::customer_for(
            k,
            ctx,
            tx,
            &format!("customer-for:{}", s(cart, "id").unwrap_or_default()),
            s(cart, "contact_name").unwrap_or(email),
            Some(email),
            s(cart, "phone"),
        )
        .await?;
        if made {
            k.set_values_tx(ctx, tx, "Customer", c, from_cart(store, cart)).await?;
        }
        return Ok((c, made));
    }
    let email = s(cart, "email").ok_or_else(|| Error::field("email", "is required to check out"))?;
    let mut c = from_cart(store, cart);
    set(&mut c, "customer_name", s(cart, "contact_name").unwrap_or(email).to_string());
    set(&mut c, "customer_type", "Individual");
    set(&mut c, "email", email.to_lowercase());
    set(&mut c, "phone", json!(s(cart, "phone")));
    set(&mut c, "commerce_guest", true);
    let doc = k.insert_tx(ctx, tx, "Customer", c).await?;
    Ok((id(&doc, "id").ok_or_else(|| Error::internal("customer without id"))?, true))
}

/// CRM contact and addresses for a new customer when the tenant runs the CRM package. Best
/// effort inside a savepoint: the order never fails because of them.
async fn crm_records(k: &Kernel, ctx: &Ctx, tx: &mut Tx, customer: Uuid, cart: &Doc) {
    if ctx.schema.entity("Contact").is_none() && ctx.schema.entity("Address").is_none() {
        return;
    }
    if sqlx::query("savepoint commerce_crm").execute(&mut **tx).await.is_err() {
        return;
    }
    let result = crm_inserts(k, ctx, tx, customer, cart).await;
    let end = if let Err(e) = &result {
        tracing::warn!(%customer, "web checkout could not create CRM contact/addresses: {e}");
        "rollback to savepoint commerce_crm"
    } else {
        "release savepoint commerce_crm"
    };
    let _ = sqlx::query(end).execute(&mut **tx).await;
}

/// The customer's Address for where this order goes, as country rules read it (country code,
/// region, postcode): one of theirs that says the same (type, lines, city, region, postcode and
/// country, ignoring case and spaces), else a new one, the new customer's primary. It is set on the
/// cart as well as on the order, so both are priced for the same delivery region. None when the
/// tenant has no Address entity or it cannot be made: the order never fails because of it.
pub(crate) async fn ship_to_address(k: &Kernel, ctx: &Ctx, tx: &mut Tx, cart: &Doc, customer: Uuid, primary: bool) -> Option<Uuid> {
    ctx.schema.entity("Address")?;
    let norm = |v: Option<&str>| v.unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let country = |v: Option<&str>| ferrum_domain::countries::code_for(v.unwrap_or_default()).map_or_else(|| norm(v), str::to_lowercase);
    let want = |a: &Doc| {
        let mine = |part: &str| norm(s(cart, &format!("ship_{part}")));
        norm(s(a, "address_line1")) == norm(s(cart, "ship_address_line1"))
            && norm(s(a, "address_line2")) == norm(s(cart, "ship_address_line2"))
            && ["city", "state", "postal_code"].iter().all(|p| norm(s(a, p)) == mine(p))
            && country(s(a, "country")) == country(s(cart, "ship_country"))
    };
    let own = [Filter::eq("customer", customer.to_string()), Filter::eq("address_type", "Shipping")];
    if let Ok(found) = k.find_tx(ctx, tx, "Address", &own, Some("created_at asc"), 200).await
        && let Some(same) = found.iter().find(|a| want(a))
    {
        return id(same, "id");
    }
    sqlx::query("savepoint commerce_ship_to").execute(&mut **tx).await.ok()?;
    let mut a = Doc::new();
    set(&mut a, "address_type", "Shipping");
    set(&mut a, "customer", customer.to_string());
    set(&mut a, "is_primary", primary);
    set(&mut a, "address_title", json!(s(cart, "contact_name")));
    set(&mut a, "address_line1", json!(s(cart, "ship_address_line1")));
    set(&mut a, "address_line2", json!(s(cart, "ship_address_line2")));
    for part in ["city", "state", "postal_code", "country"] {
        set(&mut a, part, json!(s(cart, &format!("ship_{part}"))));
    }
    let made = k.insert_tx(ctx, tx, "Address", a).await;
    let (end, out) = match made {
        Ok(doc) => ("release savepoint commerce_ship_to", id(&doc, "id")),
        Err(e) => {
            tracing::warn!("web checkout could not record the delivery address: {e}");
            ("rollback to savepoint commerce_ship_to", None)
        }
    };
    let _ = sqlx::query(end).execute(&mut **tx).await;
    out
}

async fn crm_inserts(k: &Kernel, ctx: &Ctx, tx: &mut Tx, customer: Uuid, cart: &Doc) -> Result<()> {
    if ctx.schema.entity("Contact").is_some() {
        let (first, last) = split_name(s(cart, "contact_name").unwrap_or_default());
        let mut c = Doc::new();
        set(&mut c, "first_name", first);
        set(&mut c, "last_name", json!(last));
        set(&mut c, "customer", customer.to_string());
        if let Some(e) = s(cart, "email") {
            set(&mut c, "emails", json!([{"email": e, "is_primary": true}]));
        }
        if let Some(p) = s(cart, "phone") {
            set(&mut c, "phones", json!([{"phone": p, "is_primary": true}]));
        }
        k.insert_tx(ctx, tx, "Contact", c).await?;
    }
    if ctx.schema.entity("Address").is_some() {
        let same = b(cart, "billing_same_as_shipping");
        // The shipping address is the order's own, made before the order (`ship_to_address`).
        for (kind, prefix) in [("Billing", if same { "ship" } else { "bill" })] {
            let mut a = Doc::new();
            set(&mut a, "address_type", kind);
            set(&mut a, "address_line1", json!(s(cart, &format!("{prefix}_address_line1"))));
            set(&mut a, "address_line2", json!(s(cart, &format!("{prefix}_address_line2"))));
            for part in ["city", "state", "postal_code", "country"] {
                set(&mut a, part, json!(s(cart, &format!("{prefix}_{part}"))));
            }
            set(&mut a, "email", json!(s(cart, "email")));
            set(&mut a, "phone", json!(s(cart, "phone")));
            set(&mut a, "is_primary", true);
            set(&mut a, "customer", customer.to_string());
            k.insert_tx(ctx, tx, "Address", a).await?;
        }
    }
    Ok(())
}

/// Re-checks every line against the catalog as it is now: published, priced, within limits and,
/// when the store enforces stock, available — under per-item locks, so two checkouts cannot both
/// take the last unit.
async fn verify_lines(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, cart: &Doc) -> Result<()> {
    let lines = goods(cart);
    let mut errors = Vec::new();
    let mut wanted: BTreeMap<Uuid, Decimal> = BTreeMap::new();
    for (i, l) in lines.iter().enumerate() {
        let name = s(l, "item_name").unwrap_or("an item").to_string();
        // A promotion's free item is the promotion's: only its stock is checked.
        if cart::promoted(l) {
            if let Some(item) = id(l, "item") {
                *wanted.entry(item).or_default() += d(l, "qty");
            }
            continue;
        }
        let wi = match id(l, "website_item") {
            Some(w) => cart::website_item(k, ctx, tx, &w.to_string()).await,
            None => Err(Error::NotFound("item".into())),
        };
        let wi = match wi {
            Ok(wi) => wi,
            Err(Error::Validation(_) | Error::NotFound(_)) => {
                errors.push(FieldError::new("items", format!("{name} is no longer available; remove it from the cart")).in_row("items", i));
                continue;
            }
            Err(e) => return Err(e),
        };
        if d(l, "price_list_rate") <= Decimal::ZERO {
            errors.push(FieldError::new("items", format!("{name} is not for sale")).in_row("items", i));
        }
        if let Err(Error::Validation(f)) = cart::check_qty(k, ctx, tx, store, &wi, d(l, "qty")).await {
            errors.extend(f.into_iter().map(|f| FieldError::new("items", format!("{name}: {}", f.message)).in_row("items", i)));
        }
        if let Some(item) = id(l, "item") {
            *wanted.entry(item).or_default() += d(l, "qty");
        }
    }
    if store.enforce_stock {
        let items: Vec<Uuid> = wanted.keys().copied().collect();
        let stocked = stock_items(tx, ctx.tenant, &items).await?;
        // Sorted (BTreeMap) so concurrent checkouts take the locks in the same order.
        for item in wanted.keys().filter(|i| stocked.contains(i)) {
            sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(format!("commerce:stock:{}:{item}", ctx.tenant))
                .execute(&mut **tx)
                .await?;
        }
        let ids: Vec<Uuid> = stocked.iter().copied().collect();
        let avail = available(tx, ctx.tenant, store, &ids).await?;
        // The terms are read under the locks: a back-order switched off meanwhile counts for this checkout.
        let terms = crate::catalog::later(tx, ctx, &ids).await?;
        for (i, l) in lines.iter().enumerate() {
            let Some(item) = id(l, "item").filter(|it| stocked.contains(it)) else { continue };
            let Some(have) = crate::catalog::orderable(avail.get(&item).copied().unwrap_or_default(), terms.get(&item)) else { continue };
            if wanted.get(&item).copied().unwrap_or_default() > have {
                let name = s(l, "item_name").unwrap_or("an item");
                let msg = if have.is_zero() {
                    format!("{name} is out of stock")
                } else if store.show_stock_quantity {
                    format!("only {} of {name} available", have.normalize())
                } else {
                    format!("not enough stock of {name}")
                };
                errors.push(FieldError::new("items", msg).in_row("items", i));
            }
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(Error::Validation(errors)) }
}

async fn create_order(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, cart: &Doc, customer: Uuid, ship_to: Option<Uuid>) -> Result<Doc> {
    // Each stock line from a warehouse that holds it (`catalog::allocate`), so what the shop counted
    // as available is where the line is reserved and shipped from.
    let lines: Vec<Doc> = rows(cart, "items").into_iter().filter(|l| !cart::promoted(l)).collect();
    let wanted: Vec<Uuid> = lines.iter().filter_map(|l| id(l, "item")).collect();
    let stocked = stock_items(tx, ctx.tenant, &wanted).await?;
    let mut left = available_by_warehouse(tx, ctx.tenant, store, &wanted).await?;
    let mut from = Vec::new();
    for l in &lines {
        from.push(match id(l, "item").filter(|i| stocked.contains(i)) {
            Some(item) => allocate(store, &mut left, item, d(l, "qty")),
            None => store.fulfilment_warehouse,
        });
    }
    // A promotion's free items are added by the order's own promotions, as they were on the cart.
    let items: Vec<Value> = lines
        .iter()
        .zip(&from)
        .map(|(l, warehouse)| {
            // Explicit prices and discounts: the order is priced exactly like the cart was.
            let discount = if l.get("discount_percent").is_none_or(Value::is_null) { money(Decimal::ZERO) } else { money(d(l, "discount_percent")) };
            json!({"item": s(l, "item"), "qty": money(d(l, "qty")), "price_list_rate": money(d(l, "price_list_rate")), "discount_percent": discount,
                   "warehouse": warehouse.to_string()})
        })
        .collect();
    let paid_online = d(cart, "rounded_total") > Decimal::ZERO;
    let mut so = Doc::new();
    for f in ["company", "currency", "conversion_rate", "price_list", "tax_template", "channel", "promotion_codes"] {
        so.insert(f.into(), cart.get(f).cloned().unwrap_or(Value::Null));
    }
    set(&mut so, "customer", customer.to_string());
    set(&mut so, "posting_date", ctx.today().to_string());
    set(&mut so, "set_warehouse", store.fulfilment_warehouse.to_string());
    set(&mut so, "items", Value::Array(items));
    if let Some(a) = ship_to {
        set(&mut so, "ship_to", a.to_string());
    }
    set(&mut so, "commerce_web_order", true);
    set(&mut so, "commerce_payment_status", if paid_online { "Pending" } else { "Not Required" });
    set(&mut so, "commerce_fulfilment_status", "Unfulfilled");
    set(&mut so, "commerce_contact_email", json!(s(cart, "email")));
    set(&mut so, "commerce_contact_phone", json!(s(cart, "phone")));
    set(&mut so, "commerce_shipping_address", json!(address_text(cart, "ship")));
    set(&mut so, "commerce_billing_address", json!(address_text(cart, "bill")));
    set(&mut so, "commerce_shipping_rule", json!(s(cart, "shipping_rule")));
    set(&mut so, "commerce_coupon", json!(s(cart, "coupon")));
    set(&mut so, "commerce_notes", json!(s(cart, "notes")));
    let draft = k.insert_tx(ctx, tx, "SalesOrder", so).await?;
    let so_id = id(&draft, "id").ok_or_else(|| Error::internal("order without id"))?;
    k.submit_tx(ctx, tx, "SalesOrder", so_id, None).await
}

/// "Check Out" (`commerce.shopping_cart.checkout`): the cart, locked by the kernel, becomes a submitted web order.
/// `client_key` is kept on the cart: checking it out again with the same key answers the order made, with another is
/// refused. Any refusal after a write returns the error, and the caller's transaction takes it all back.
pub async fn place(hc: &mut HookCtx<'_>, cart: &Doc, params: &Value) -> Result<Value> {
    // The storefront passes its own key; through the gate (a custom frontend, an agent) the gate's effect key is it.
    let given = params.get("client_key").and_then(Value::as_str).map(str::to_string).or_else(|| hc.ctx.effect_key.as_deref().map(str::to_string));
    let client_key = match given {
        Some(key) if valid_key(&key) => key,
        _ => return Err(Error::field("idempotency_key", "send an Idempotency-Key of 8-200 characters")),
    };
    let expected = match params.get("expected_total") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_number().map(|n| n.to_string()))
                .and_then(|t| Decimal::from_str(t.trim()).ok())
                .ok_or_else(|| Error::field("expected_total", "must be a decimal string"))?,
        ),
    };
    let sctx = sys(hc.ctx);
    // The checkout's caller: the payment is asked as them (an outside shopper stays outside in Payments).
    let person: &Ctx = hc.ctx;
    let (k, ctx) = (hc.kernel, &sctx);
    let tx = &mut *hc.tx;
    let store = Store::load(k, ctx, tx).await?;
    let mut cart = cart.clone();
    let cart_id = id(&cart, "id").ok_or_else(|| Error::internal("cart without id"))?;
    match s(&cart, "status") {
        Some("Ordered") if s(&cart, "checkout_key") == Some(client_key.as_str()) => {
            let so = id(&cart, "sales_order").ok_or_else(|| Error::internal("ordered cart without order"))?;
            let so = get(k, ctx, tx, "SalesOrder", so).await?;
            return Ok(placed(cart_id, &so, s(&cart, "payment"), &store));
        }
        Some("Ordered") => return Err(Error::Conflict("this cart has already been checked out".into())),
        Some("Expired") => return Err(Error::Conflict("this cart has expired; start a new cart".into())),
        _ => {}
    }
    let proven = s(&cart, "user_email").map(str::to_string);
    if proven.is_none() && !store.allow_guest_checkout {
        return Err(Error::Forbidden("sign in to check out".into()));
    }
    match params.get("details") {
        None | Some(Value::Null) => {}
        Some(Value::Object(details)) => cart = cart::set_details(k, ctx, tx, &store, &cart, details).await?,
        Some(Value::String(text)) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(details)) => cart = cart::set_details(k, ctx, tx, &store, &cart, &details).await?,
            _ => return Err(Error::field("details", "must be an object")),
        },
        Some(_) => return Err(Error::field("details", "must be an object")),
    }
    if store.terms_url.is_some() && params.get("accept_terms").and_then(Value::as_bool) != Some(true) {
        return Err(Error::field("accept_terms", "accept the terms to place the order"));
    }
    // A card given is the code (and PIN) as the shopper typed them; an empty code is refused as a missing one.
    let card = match params.get("gift_card_code").filter(|v| !v.is_null()) {
        Some(code) => {
            let mut given = Map::new();
            given.insert("gift_card".into(), json!({"code": code, "pin": params.get("gift_card_pin")}));
            gift_card::parse(&given)?
        }
        None => None,
    };
    let gateway = params.get("payment_method").and_then(Value::as_str).unwrap_or_default();
    // A gift card may pay all of it, with no other method.
    let method = match store.method(gateway) {
        Some(m) => Some(m.clone()),
        None if card.is_some() && gateway.is_empty() => None,
        None => return Err(Error::field("payment_method", "choose one of the store's payment methods")),
    };
    let return_url = return_url(&store, params.get("return_url"))?;
    let rules_exist = cart::shipping_rules_exist(tx, ctx.tenant).await?;
    let missing = cart::missing(&cart, rules_exist);
    if !missing.is_empty() {
        return Err(cart::missing_error(&missing));
    }
    if !s(&cart, "ship_country").is_some_and(|country| store.ships_to(country)) {
        return Err(Error::field("shipping_address.country", "we do not ship to this country"));
    }

    // The customer, then a final pricing pass for them (their pricing rules, today's prices).
    let (customer, new_customer) = resolve_customer(k, ctx, tx, &store, &cart, proven.as_deref()).await?;
    let mut patch = Doc::new();
    set(&mut patch, "customer", customer.to_string());
    // Before the cart's final pricing, so the cart and its order are taxed for the same place.
    let ship_to = ship_to_address(k, ctx, tx, &cart, customer, new_customer).await;
    if let Some(a) = ship_to {
        set(&mut patch, "ship_to", a.to_string());
    }
    let cart = k.update_tx(ctx, tx, "ShoppingCart", cart_id, patch, None).await.map_err(cart::public_errors)?;
    let missing = cart::missing(&cart, rules_exist);
    if !missing.is_empty() {
        return Err(cart::missing_error(&missing));
    }
    let phone_check = crate::otp::approved(k, ctx, tx, &store, &cart, gateway).await?;
    verify_lines(k, ctx, tx, &store, &cart).await?;
    if let Some(cid) = id(&cart, "coupon") {
        let locked = k.get_tx(ctx, tx, "CouponCode", cid, true).await?;
        let today = ctx.today().to_string();
        coupon::check(tx, ctx.tenant, &locked, cart::list_subtotal(&cart, store.precision), Some(customer), s(&cart, "email"), cart_id, &today).await?;
    }
    if let Some(exp) = expected
        && exp != d(&cart, "rounded_total")
    {
        return Err(Error::Conflict(format!(
            "the cart total is now {} {} (you saw {}): review the cart and try again",
            store.currency_code,
            d(&cart, "rounded_total").normalize(),
            exp.normalize()
        )));
    }

    let so = create_order(k, ctx, tx, &store, &cart, customer, ship_to).await?;
    let so_id = id(&so, "id").ok_or_else(|| Error::internal("order without id"))?;
    if d(&so, "rounded_total") != d(&cart, "rounded_total") || d(&so, "grand_total") != d(&cart, "grand_total") {
        return Err(Error::Conflict(format!(
            "the order total ({}) differs from the cart total ({}) after taxes were re-determined; review the cart",
            d(&so, "rounded_total").normalize(),
            d(&cart, "rounded_total").normalize()
        )));
    }
    if let Some(verification) = phone_check {
        let mut v = Doc::new();
        set(&mut v, "commerce_phone_verification", verification.to_string());
        k.set_values_tx(ctx, tx, "SalesOrder", so_id, v).await?;
    }
    let by_card = match &card {
        Some(card) => gift_card::pay(k, ctx, tx, &store, &so, card, &client_key).await?,
        None => Decimal::ZERO,
    };
    let rest = d(&so, "rounded_total") - by_card;
    // S3-7: a signed-in shopper (their own customer, on the store's host) may keep the method for renewals; Payments
    // saves it only where the account saves methods.
    let save_method = params.get("save_method").and_then(Value::as_bool).unwrap_or(false) && person.outside && proven.is_some();
    let request = match &method {
        // Asked of Payments as the checkout's caller, so an outside shopper stays outside there.
        Some(m) if rest > Decimal::ZERO => Some(
            payments::ask(
                k,
                person,
                tx,
                &store,
                &so,
                payments::Ask { method: m, amount: rest, purpose: "order".into(), n: 1, return_url, invoice: None, save_method },
            )
            .await?,
        ),
        Some(m) => {
            let status = if by_card > Decimal::ZERO { "Paid" } else { "Not Required" };
            payment::set_order_status(k, ctx, tx, so_id, status, Some(&m.gateway)).await?;
            None
        }
        None if by_card < d(&so, "rounded_total") => {
            return Err(Error::field("payment_method", "the gift card does not cover the order: choose how to pay the rest"));
        }
        None => {
            let mut v = Doc::new();
            set(&mut v, "commerce_payment_status", "Paid");
            set(&mut v, "commerce_payment_method", gift_card::GIFT_CARD);
            k.set_values_tx(ctx, tx, "SalesOrder", so_id, v).await?;
            None
        }
    };
    if request.is_none() {
        gift_card::send_sold(k, ctx, tx, &store, so_id).await?;
    }
    let method_label = method.as_ref().map_or(gift_card::GIFT_CARD.to_string(), |m| m.label.clone());
    let mut done = Doc::new();
    set(&mut done, "status", "Ordered");
    set(&mut done, "sales_order", so_id.to_string());
    set(&mut done, "payment", json!(request.as_ref().map(|p| p.id.to_string())));
    set(&mut done, "checkout_key", client_key.as_str());
    set(&mut done, "ordered_at", crate::now_str());
    k.set_values_tx(ctx, tx, "ShoppingCart", cart_id, done).await?;
    if let Some(cid) = id(&cart, "coupon") {
        coupon::redeem(tx, ctx.tenant, cid).await?;
    }
    if new_customer {
        crm_records(k, ctx, tx, customer, &cart).await;
    }

    let number = s(&so, "number").unwrap_or_default().to_string();
    let total = format!("{} {}", store.currency_code, d(&so, "rounded_total").normalize());
    crate::store::notify_managers(
        tx,
        ctx.tenant,
        &format!("New web order {number}"),
        Some(&format!("{} · {total} · {method_label}", s(&so, "customer_name").unwrap_or_default())),
        "SalesOrder",
        so_id,
    )
    .await?;
    // The key an order's token is signed with: the vault answers on a connection of its own.
    let key = crate::keys::current(k, ctx.tenant, crate::keys::ORDERS).await?;
    // The event is the order's id and facts: it goes to webhooks and the event feed, so it carries no token and no link
    // that holds one (a bearer credential to the order). The shopper's link goes only in the mail, sealed while it waits.
    let order_link = store.store_url.as_deref().map(|url| orders::tracking_url(url, &number, &token::order_token(&key, so_id)));
    let event = json!({
        "sales_order": so_id, "number": number, "customer": customer, "email": s(&cart, "email"), "name": s(&cart, "contact_name"),
        "currency": store.currency_code, "grand_total": money(d(&so, "rounded_total")), "payment_method": method.as_ref().map(|m| m.gateway.clone()), "paid_by_gift_card": money(by_card),
        "payment": request.as_ref().map(|p| p.id),
    });
    outbox::enqueue(tx, ctx.tenant, "commerce.order_placed", Some("SalesOrder"), Some(so_id), event).await?;
    let amount = crate::pages::money(&store.currency_code, &d(&so, "rounded_total").to_string(), store.precision);
    // What the shopper may do next (cancel, return) is a signed link, kept sealed while the mail waits.
    let manage = crate::shopper::manage_link(k, ctx, tx, &store, so_id, s(&cart, "email")).await;
    let mut values = Map::new();
    values.insert("store".into(), json!(store.name));
    values.insert("total".into(), json!(amount));
    values.insert("method".into(), json!(method_label));
    values.insert("instructions".into(), json!(method.as_ref().and_then(|m| m.instructions.clone())));
    values.insert("link".into(), json!(order_link));
    values.insert("manage_start".into(), json!(manage.as_ref().map(|m| m.0.clone())));
    values.insert("manage_token".into(), json!(manage.as_ref().map(|m| m.1.clone())));
    // What ships later: each line whose item has a ships-from date still to come.
    let items: Vec<Uuid> = goods(&cart).iter().filter_map(|l| id(l, "item")).collect();
    let terms = crate::catalog::later(tx, ctx, &items).await?;
    let later: Vec<String> = goods(&cart)
        .iter()
        .filter_map(|l| {
            let date = terms.get(&id(l, "item")?)?.ships_from?;
            Some(format!("{}: {date}", s(l, "item_name").unwrap_or("an item")))
        })
        .collect();
    values.insert("later".into(), json!((!later.is_empty()).then_some(later)));
    // The order's link and the manage link hold tokens: sealed while the mail waits.
    let mut secret = vec!["link".to_string()];
    if manage.is_some() {
        secret.push("manage_token".to_string());
    }
    crate::tell::message(k, tx, ctx, "commerce.order_placed", so_id, s(&cart, "email"), values, secret).await?;
    let payment = request.as_ref().map(|p| p.id.to_string());
    Ok(placed_paying(cart_id, &so, payment.as_deref(), request.as_ref().and_then(|p| p.pay_url.as_deref()), &store))
}

/// What checking out answers: the cart, its order and what is left to pay, as the contract declares.
fn placed(cart: Uuid, so: &Doc, payment: Option<&str>, store: &Store) -> Value {
    placed_paying(cart, so, payment, None, store)
}

/// The same, with where the payer pays (given once: the contract's `answer_once`).
fn placed_paying(cart: Uuid, so: &Doc, payment: Option<&str>, pay_url: Option<&str>, store: &Store) -> Value {
    json!({
        "pay_url": pay_url,
        "id": cart,
        "sales_order": s(so, "id"),
        "number": s(so, "number"),
        "payment": payment,
        "rounded_total": d(so, "rounded_total").to_string(),
        "currency": store.currency_code,
    })
}

/// What the storefront answers a checkout (also a repeat with the same key): the order as the shopper sees it, its
/// token and link, and the payment still to pay.
pub async fn response(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, so_id: Uuid, key: &Derived) -> Result<Value> {
    let so = get(k, ctx, tx, "SalesOrder", so_id).await?;
    let view = orders::order_view(k, &sys(ctx), tx, store, &so).await?;
    // The one still to pay (beside a gift card's, already paid), else the latest.
    let payments = view["payments"].as_array().cloned().unwrap_or_default();
    let active = payments.iter().find(|p| p["pay_url"].is_string()).or(payments.first()).cloned().unwrap_or(Value::Null);
    let token = token::order_token(key, so_id);
    let link = s(&so, "number").zip(store.store_url.as_deref()).map(|(number, url)| orders::tracking_url(url, number, &token));
    Ok(json!({"order": view, "order_token": token, "order_link": link, "payment": active}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(url: Option<&str>) -> Store {
        Store {
            name: "S".into(),
            company: Uuid::nil(),
            currency: Uuid::nil(),
            currency_code: "INR".into(),
            precision: 2,
            price_list: Uuid::nil(),
            tax_template: None,
            display_prices_with_tax: false,
            warehouses: vec![],
            fulfilment_warehouse: Uuid::nil(),
            enforce_stock: true,
            show_stock_quantity: false,
            allow_guest_checkout: true,
            default_customer_group: None,
            shipping_item: None,
            countries: vec![],
            payment_methods: vec![],
            terms_url: None,
            store_url: url.map(str::to_string),
            brand: None,
            max_qty_per_line: Decimal::ONE_HUNDRED,
            max_cart_lines: 50,
            abandon_after_hours: 24,
            cart_expiry_days: 30,
            cancel_unpaid_orders: true,
            channel: "Web Shop".into(),
            gift_card_kind: None,
            policy: crate::store::Policy::default(),
            resend_per_day: 3,
            languages: vec!["en".into()],
            phone_check: false,
        }
    }

    #[test]
    fn return_urls_stay_on_the_storefront() {
        let st = store(Some("https://shop.example.com/"));
        assert_eq!(return_url(&st, Some(&json!("https://shop.example.com/thanks?o=1"))).unwrap().as_deref(), Some("https://shop.example.com/thanks?o=1"));
        assert!(return_url(&st, None).unwrap().is_none());
        for bad in ["https://shop.example.com.evil.io/x", "https://evil.io/?https://shop.example.com/", "javascript:alert(1)", "https://shop.example.com/ x"] {
            assert!(return_url(&st, Some(&json!(bad))).is_err(), "{bad}");
        }
        assert!(return_url(&store(None), Some(&json!("https://shop.example.com/"))).is_err(), "no storefront URL configured");
    }

    #[test]
    fn keys_and_names() {
        assert!(valid_key("order-2026-0001") && !valid_key("short") && !valid_key("has space in it"));
        assert_eq!(split_name(" Asha  Rao "), ("Asha".to_string(), Some("Rao".to_string())));
        assert_eq!(split_name("Cher"), ("Cher".to_string(), None));
    }
}
