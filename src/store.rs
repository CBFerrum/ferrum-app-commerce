//! Store Settings: the one store of a tenant (company, currency, price list, taxes, warehouses,
//! checkout rules and payment methods), read by every storefront request.

use async_trait::async_trait;
use ferrum_domain::util::{b, currency, d, get, id, rows, s, set, sys};
use ferrum_kernel::{Ctx, Doc, DocHook, Error, FieldError, HookCtx, Kernel, Result, Tx};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::HashSet;
use uuid::Uuid;

pub const MANUAL: &str = "Manual";
pub const CASH_ON_DELIVERY: &str = "Cash on Delivery";
/// The channel of a store that names none (a workspace from before Sales Channel).
pub const WEB_SHOP: &str = "Web Shop";

#[derive(Debug, Clone)]
pub struct PaymentMethod {
    pub gateway: String,
    pub label: String,
    /// Where Payments takes this method's money (a PaymentAccount); a method without one is not offered.
    pub pay_account: Option<Uuid>,
    pub expiry_minutes: i64,
    /// The payment is held at checkout and taken at the first shipment.
    pub capture_on_shipment: bool,
    pub instructions: Option<String>,
}

impl PaymentMethod {
    /// Manual and cash-on-delivery requests are settled by staff, not by a gateway plugin.
    pub fn offline(&self) -> bool {
        is_offline(&self.gateway)
    }

    pub fn view(&self) -> Value {
        json!({"gateway": self.gateway, "label": self.label, "instructions": self.instructions, "online": !self.offline()})
    }
}

pub fn is_offline(gateway: &str) -> bool {
    gateway == MANUAL || gateway == CASH_ON_DELIVERY
}

/// A gateway name a payment method may use: a plugin name, Manual or Cash on Delivery.
pub fn valid_gateway(g: &str) -> bool {
    is_offline(g)
        || ((2..=40).contains(&g.len())
            && g.starts_with(|c: char| c.is_ascii_lowercase())
            && g.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
}

pub fn valid_country(code: &str) -> bool {
    code.len() == 2 && code.bytes().all(|c| c.is_ascii_uppercase())
}

/// What the store lets shoppers do after buying, and on what terms (Store Settings' After-Sales tab). A
/// workspace from before these settings has none of the fields: it gets the defaults.
#[derive(Debug, Clone)]
pub struct Policy {
    /// Hours after the order is placed that a shopper may cancel it themselves (0: not at all).
    pub cancel_hours: i64,
    /// A shopper's cancellation is refunded without waiting for the desk.
    pub cancel_auto: bool,
    /// Days after delivery that a shopper may ask to send goods back (0: not at all).
    pub return_days: i64,
    /// The store pays to have goods sent back.
    pub store_pays_return_shipping: bool,
    /// Kept from what a return credits, per cent.
    pub restocking_fee: Decimal,
    /// Returns go back as store credit rather than to the payment.
    pub credit_by_default: bool,
    /// The stored value store credit is made as.
    pub credit_kind: Option<Uuid>,
    /// What a carrier says (in its own words) when a parcel is out for delivery.
    pub out_for_delivery_words: Vec<String>,
    /// The words the shopper's link page carries about these terms, the workspace's own (empty: none).
    pub page_text: Option<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            cancel_hours: 24,
            cancel_auto: true,
            return_days: 14,
            store_pays_return_shipping: false,
            restocking_fee: Decimal::ZERO,
            credit_by_default: false,
            credit_kind: None,
            out_for_delivery_words: vec![],
            page_text: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Store {
    pub name: String,
    pub company: Uuid,
    pub currency: Uuid,
    pub currency_code: String,
    pub precision: u32,
    pub price_list: Uuid,
    pub tax_template: Option<Uuid>,
    pub display_prices_with_tax: bool,
    /// Warehouses whose stock sells online (resolved: never empty for a company with warehouses).
    pub warehouses: Vec<Uuid>,
    pub fulfilment_warehouse: Uuid,
    pub enforce_stock: bool,
    pub show_stock_quantity: bool,
    pub allow_guest_checkout: bool,
    pub default_customer_group: Option<Uuid>,
    pub shipping_item: Option<Uuid>,
    pub countries: Vec<(String, Option<String>)>,
    pub payment_methods: Vec<PaymentMethod>,
    pub terms_url: Option<String>,
    pub store_url: Option<String>,
    /// The brand the storefront's pages wear (`Brand`, the platform's), if the store names one.
    pub brand: Option<Uuid>,
    pub max_qty_per_line: Decimal,
    pub max_cart_lines: usize,
    pub abandon_after_hours: i64,
    pub cart_expiry_days: i64,
    pub cancel_unpaid_orders: bool,
    /// The channel carts and orders name, as promotions list it.
    pub channel: String,
    /// The stored value kind taken at checkout and sold as gift cards.
    pub gift_card_kind: Option<Uuid>,
    pub policy: Policy,
    /// How many times one mail may go to the same order in a day, the first one among them.
    pub resend_per_day: i64,
    /// The languages the storefront's words come in, the first the default.
    pub languages: Vec<String>,
    /// Cash on delivery asks for a phone check first: the store says so and Telecom is installed (`otp.rs`).
    pub phone_check: bool,
}

/// The company Store Settings name; `None` while the store is not set up (a workspace that has just installed Commerce).
pub async fn company(k: &Kernel, ctx: &Ctx, tx: &mut Tx) -> Result<Option<Uuid>> {
    let found = k.find_tx(&sys(ctx), tx, "StoreSettings", &[], None, 1).await?;
    Ok(found.first().and_then(|r| id(r, "company")))
}

impl Store {
    /// The tenant's store; `NotFound` until Store Settings exist (the storefront is then closed).
    pub async fn load(k: &Kernel, ctx: &Ctx, tx: &mut Tx) -> Result<Store> {
        let sctx = sys(ctx);
        let found = k.find_tx(&sctx, tx, "StoreSettings", &[], None, 1).await?;
        let sid = found.first().and_then(|r| id(r, "id")).ok_or_else(|| Error::NotFound("store".into()))?;
        // Lists carry no child rows: read the settings whole.
        let doc = get(k, ctx, tx, "StoreSettings", sid).await?;
        let company = id(&doc, "company").ok_or_else(|| Error::NotFound("store".into()))?;
        let cur = id(&doc, "currency").ok_or_else(|| Error::NotFound("store".into()))?;
        let (currency_code, precision) = currency(k, ctx, tx, cur).await?;
        let mut warehouses: Vec<Uuid> = rows(&doc, "warehouses").iter().filter_map(|r| id(r, "warehouse")).collect();
        if warehouses.is_empty() {
            warehouses = sqlx::query_scalar(
                "select id from e_warehouse where tenant_id = $1 and company = $2 and not coalesce(is_group, false) and not coalesce(disabled, false)",
            )
            .bind(ctx.tenant)
            .bind(company)
            .fetch_all(&mut **tx)
            .await?;
        }
        let payment_methods = rows(&doc, "payment_methods")
            .iter()
            // What checkout offers: enabled methods paid into a payment account (an old workspace's method without one
            // is left out until someone chooses its account).
            .filter(|r| b(r, "enabled") && id(r, "pay_account").is_some())
            .filter_map(|r| {
                Some(PaymentMethod {
                    gateway: s(r, "gateway")?.to_string(),
                    label: s(r, "label").unwrap_or_else(|| s(r, "gateway").unwrap_or_default()).to_string(),
                    pay_account: id(r, "pay_account"),
                    capture_on_shipment: b(r, "capture_on_shipment"),
                    expiry_minutes: r.get("expiry_minutes").and_then(Value::as_i64).unwrap_or(60).max(0),
                    instructions: s(r, "instructions").map(str::to_string),
                })
            })
            .collect();
        let int = |k: &str, default: i64| doc.get(k).and_then(Value::as_i64).filter(|v| *v > 0).unwrap_or(default);
        let max_qty = d(&doc, "max_qty_per_line");
        Ok(Store {
            name: s(&doc, "store_name").unwrap_or_default().to_string(),
            company,
            currency: cur,
            currency_code,
            precision,
            price_list: id(&doc, "price_list").ok_or_else(|| Error::NotFound("store".into()))?,
            tax_template: id(&doc, "tax_template"),
            display_prices_with_tax: b(&doc, "display_prices_with_tax"),
            warehouses,
            fulfilment_warehouse: id(&doc, "fulfilment_warehouse").ok_or_else(|| Error::NotFound("store".into()))?,
            enforce_stock: b(&doc, "enforce_stock"),
            show_stock_quantity: b(&doc, "show_stock_quantity"),
            allow_guest_checkout: b(&doc, "allow_guest_checkout"),
            default_customer_group: id(&doc, "default_customer_group"),
            shipping_item: id(&doc, "shipping_item"),
            countries: rows(&doc, "allowed_countries")
                .iter()
                .filter_map(|r| Some((s(r, "country_code")?.to_string(), s(r, "country_name").map(str::to_string))))
                .collect(),
            payment_methods,
            terms_url: s(&doc, "terms_url").map(str::to_string),
            store_url: s(&doc, "store_url").map(str::to_string),
            brand: id(&doc, "brand"),
            max_qty_per_line: if max_qty > Decimal::ZERO { max_qty } else { Decimal::ONE_HUNDRED },
            max_cart_lines: int("max_cart_lines", 50) as usize,
            abandon_after_hours: int("abandon_after_hours", 24),
            cart_expiry_days: int("cart_expiry_days", 30),
            cancel_unpaid_orders: b(&doc, "cancel_unpaid_orders"),
            channel: s(&doc, "sales_channel").unwrap_or(WEB_SHOP).to_string(),
            gift_card_kind: id(&doc, "gift_card_kind"),
            languages: crate::words::offered(s(&doc, "store_languages")),
            phone_check: b(&doc, "cotp_check_phone") && ctx.schema.entity("TelecomVerification").is_some(),
            resend_per_day: doc
                .get("resend_per_day")
                .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|t| t.parse().ok())))
                .filter(|n| *n >= 1)
                .unwrap_or(3),
            policy: {
                let was = Policy::default();
                let count = |f: &str, default: i64| {
                    doc.get(f).and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|t| t.parse().ok()))).filter(|n| *n >= 0).unwrap_or(default)
                };
                Policy {
                    cancel_hours: count("cancel_window_hours", was.cancel_hours),
                    cancel_auto: s(&doc, "cancel_refund").map_or(was.cancel_auto, |v| v != "Desk Approves"),
                    return_days: count("return_window_days", was.return_days),
                    store_pays_return_shipping: s(&doc, "return_shipping_paid_by") == Some("Store"),
                    restocking_fee: d(&doc, "restocking_fee_percent").clamp(Decimal::ZERO, Decimal::ONE_HUNDRED),
                    credit_by_default: s(&doc, "refund_destination") == Some("Store Credit"),
                    credit_kind: id(&doc, "store_credit_kind"),
                    out_for_delivery_words: s(&doc, "out_for_delivery_words")
                        .unwrap_or_default()
                        .split(',')
                        .map(|w| w.trim().to_string())
                        .filter(|w| !w.is_empty())
                        .collect(),
                    page_text: s(&doc, "after_sales_text").map(str::to_string),
                }
            },
        })
    }

    /// The store as a recognised customer sees it: their own selling price list where they have one (an
    /// enabled one in the store's currency), else the store's.
    pub async fn for_customer(mut self, tx: &mut Tx, tenant: Uuid, customer: Option<Uuid>) -> Result<Store> {
        let Some(customer) = customer else { return Ok(self) };
        let own: Option<Uuid> = sqlx::query_scalar(
            "select p.id from e_customer c join e_price_list p on p.tenant_id = c.tenant_id and p.id = c.default_price_list \
             where c.tenant_id = $1 and c.id = $2 and coalesce(p.selling, false) and coalesce(p.enabled, true) and (p.currency is null or p.currency = $3)",
        )
        .bind(tenant)
        .bind(customer)
        .bind(self.currency)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some(list) = own {
            self.price_list = list;
        }
        Ok(self)
    }

    pub fn method(&self, gateway: &str) -> Option<&PaymentMethod> {
        self.payment_methods.iter().find(|m| m.gateway == gateway)
    }

    pub fn ships_to(&self, country: &str) -> bool {
        self.countries.is_empty() || self.countries.iter().any(|(c, _)| c == country)
    }

    /// What the storefront may know about the store.
    pub fn view(&self) -> Value {
        json!({
            "name": self.name,
            "currency": self.currency_code,
            "currency_precision": self.precision,
            "display_prices_with_tax": self.display_prices_with_tax,
            "show_stock_quantity": self.show_stock_quantity,
            "allow_guest_checkout": self.allow_guest_checkout,
            "terms_url": self.terms_url,
            "countries": self.countries.iter().map(|(c, n)| json!({"code": c, "name": n})).collect::<Vec<_>>(),
            "payment_methods": self.payment_methods.iter().map(PaymentMethod::view).collect::<Vec<_>>(),
            "max_qty_per_line": self.max_qty_per_line.normalize().to_string(),
            "max_cart_lines": self.max_cart_lines,
            "gift_cards": self.gift_card_kind.is_some(),
            "phone_check": self.phone_check,
        })
    }
}

pub struct SettingsHook;

#[async_trait]
impl DocHook for SettingsHook {
    async fn before_validate(&self, _hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        let mut seen = HashSet::new();
        let countries: Vec<Value> = rows(doc, "allowed_countries")
            .into_iter()
            .filter_map(|mut r| {
                let code = s(&r, "country_code")?.trim().to_uppercase();
                set(&mut r, "country_code", code.clone());
                seen.insert(code).then_some(Value::Object(r))
            })
            .collect();
        set(doc, "allowed_countries", Value::Array(countries));
        Ok(())
    }

    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let sctx = sys(hc.ctx);
        let (k, tx) = (hc.kernel, &mut *hc.tx);
        let Some(company) = id(doc, "company") else { return Ok(()) };
        let co = ferrum_domain::util::company(k, &sctx, tx, company).await?;
        let mut errors = Vec::new();
        if let Some(pl) = id(doc, "price_list") {
            let list = get(k, &sctx, tx, "PriceList", pl).await?;
            if !b(&list, "enabled") {
                errors.push(FieldError::new("price_list", "this price list is disabled"));
            }
            // The pricing engine reads price lists as company-currency prices and converts them.
            if id(doc, "currency") != Some(co.currency_id) && id(&list, "currency").is_some_and(|c| c != co.currency_id) {
                errors.push(FieldError::new(
                    "price_list",
                    format!("a store selling in another currency needs a price list in the company currency ({})", co.currency_code),
                ));
            }
        }
        if let Some(t) = id(doc, "tax_template") {
            let tpl = get(k, &sctx, tx, "TaxTemplate", t).await?;
            if s(&tpl, "kind") != Some("Sales") {
                errors.push(FieldError::new("tax_template", "choose a sales tax template"));
            }
        }
        let listed: Vec<Uuid> = rows(doc, "warehouses").iter().filter_map(|r| id(r, "warehouse")).collect();
        // A warehouse of another company is refused by the links' company filters before this runs.
        if let Some(w) = id(doc, "fulfilment_warehouse")
            && !listed.is_empty()
            && !listed.contains(&w)
        {
            errors.push(FieldError::new("fulfilment_warehouse", "must be one of the store's warehouses"));
        }
        if let Some(item) = id(doc, "shipping_item") {
            let it = get(k, &sctx, tx, "Item", item).await?;
            if b(&it, "is_stock_item") || b(&it, "disabled") {
                errors.push(FieldError::new("shipping_item", "use an enabled non-stock (service) item"));
            }
        }
        for (i, r) in rows(doc, "allowed_countries").iter().enumerate() {
            if !s(r, "country_code").is_some_and(valid_country) {
                errors.push(FieldError::new("country_code", "use a two-letter ISO country code").in_row("allowed_countries", i));
            }
        }
        let mut gateways = HashSet::new();
        for (i, r) in rows(doc, "payment_methods").iter().enumerate() {
            let g = s(r, "gateway").unwrap_or_default();
            if !valid_gateway(g) {
                errors.push(
                    FieldError::new("gateway", format!("use {MANUAL}, {CASH_ON_DELIVERY} or a short lowercase name for an online method"))
                        .in_row("payment_methods", i),
                );
            } else if !gateways.insert(g.to_string()) {
                errors.push(FieldError::new("gateway", "listed twice").in_row("payment_methods", i));
            }
            if !b(r, "enabled") {
                continue;
            }
            // Payments takes the money: the method's account is read from Payments (never its connection).
            let Some(acc) = id(r, "pay_account") else {
                errors.push(
                    FieldError::new("pay_account", "choose the payment account this method is paid into (Payments, Payment Accounts)")
                        .in_row("payment_methods", i),
                );
                continue;
            };
            let a = crate::payments::account(k, &sctx, tx, acc).await?;
            let manual = a.get("connection_id").is_none_or(Value::is_null);
            let why = if id(&a, "company") != Some(company) {
                Some("is another company's")
            } else if id(&a, "currency") != id(doc, "currency").or(Some(co.currency_id)) {
                Some("is in another currency than the store")
            } else if b(&a, "disabled") {
                Some("is switched off")
            } else if is_offline(g) && !manual {
                Some("Manual and Cash on Delivery need a manual payment account")
            } else if !is_offline(g) && manual {
                Some("an online method needs a provider's payment account")
            } else if b(r, "capture_on_shipment") && !b(&a, "holds_money") {
                Some("this payment account cannot hold a payment until shipment")
            } else {
                None
            };
            if let Some(why) = why {
                errors.push(FieldError::new("pay_account", why).in_row("payment_methods", i));
            }
        }
        if errors.is_empty() {
            return Ok(());
        }
        Err(Error::Validation(errors))
    }

    async fn after_save(&self, hc: &mut HookCtx<'_>, doc: &Doc, _old: Option<&Doc>) -> Result<()> {
        mark_delivery_charge(hc.tx, hc.ctx.tenant, id(doc, "shipping_item")).await
    }
}

/// The store's shipping item is a delivery charge, so promotions treat it as one (only free delivery
/// takes it off). Run on saving the settings and by the upkeep, so a store from before needs nothing.
pub async fn mark_delivery_charge(tx: &mut Tx, tenant: Uuid, item: Option<Uuid>) -> Result<()> {
    if let Some(item) = item {
        sqlx::query(
            "update e_item set is_delivery_charge = true, updated_at = now() where tenant_id = $1 and id = $2 and not coalesce(is_delivery_charge, false)",
        )
        .bind(tenant)
        .bind(item)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Website Managers, who hear about new web orders and payments.
pub async fn managers(tx: &mut Tx, tenant: Uuid) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "select u.id from app_user u join user_role r on r.tenant_id = u.tenant_id and r.user_id = u.id \
         where u.tenant_id = $1 and r.role = 'Website Manager' and u.is_active order by u.created_at limit 25",
    )
    .bind(tenant)
    .fetch_all(&mut **tx)
    .await?)
}

/// Notifies the store's managers in the caller's transaction (delivered at commit).
pub async fn notify_managers(tx: &mut Tx, tenant: Uuid, title: &str, body: Option<&str>, entity: &str, record: Uuid) -> Result<()> {
    for user in managers(tx, tenant).await? {
        ferrum_kernel::notify::send(tx, tenant, user, title, body, Some(entity), Some(record)).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_and_country_names() {
        for ok in ["Manual", "Cash on Delivery", "stripe", "razorpay-in", "pay2"] {
            assert!(valid_gateway(ok), "{ok}");
        }
        for bad in ["", "x", "Stripe", "pay pal", "-x", "cash on delivery", &"a".repeat(41)] {
            assert!(!valid_gateway(bad), "{bad}");
        }
        assert!(valid_country("IN") && !valid_country("in") && !valid_country("IND") && !valid_country("I1"));
        assert!(is_offline(MANUAL) && is_offline(CASH_ON_DELIVERY) && !is_offline("stripe"));
    }
}
