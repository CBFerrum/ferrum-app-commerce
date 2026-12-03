//! Online store on the same items, prices, stock and books as the rest of Ferrum.
//!
//! * Catalog: `ItemCategory` (a tree), `WebsiteItem` (the published face of an `Item`) and
//!   moderated `ItemReview`s.
//! * Carts (`ShoppingCart`) are sales-shaped documents priced by `ferrum_app_erp::pricing` on every
//!   change, so a cart, the sales order made from it and that order's invoice agree to the cent.
//!   Shipping is a service line priced by a `ShippingRule`; a `CouponCode` unlocks a pricing rule.
//! * Checkout turns a cart into a submitted `SalesOrder` and asks the Payments app for its payment
//!   (`payments.rs`); Payments takes and books the money, and its events (`sink.rs`), read back each
//!   time, move the order's web status. A receipt is applied to the order's invoice when that is
//!   submitted, or when the receipt posts later.
//! * The storefront is a `Site`: the public at `/api/site/{tenant}/commerce/...`, signed-in
//!   customers at `/api/app/commerce/...` — see `packages/commerce/README.md`.

// A release build works out the layout of the refund hooks' nested futures past the default depth of 128
// ("queries overflow the depth limit"); a debug build does not, so only the image showed it.
#![recursion_limit = "256"]

mod api;
mod cart;
mod catalog;
mod checkout;
mod coupon;
mod edit;
mod erp;
mod gift_card;
mod keys;
mod orders;
mod otp;
mod pages;
mod payment;
mod payments;
mod refund;
mod reports;
mod resend;
mod ship;
mod shipping;
mod shopper;
mod sink;
mod site;
mod store;
mod subscriptions;
mod tell;
mod token;
mod upkeep;
mod variants;
mod words;

use chrono::{DateTime, SecondsFormat, Utc};
use ferrum_domain::reports::ReportSource;
use ferrum_kernel::{Ctx, HookRegistry, Kernel, Result};
use std::sync::Arc;

/// Registers this package's document hooks and its storefront. The hooks on other packages'
/// entities (orders, invoices, payments, pricing rules) do nothing for tenants without commerce.
/// Call it inside the platform's registration of the app, `hooks.app("commerce", …)`: Commerce takes
/// its own vault handle there (its keys, `keys.rs`).
pub fn register(hooks: &mut HookRegistry) {
    keys::remember(hooks.vault());
    hooks
        .register("StoreSettings", Arc::new(store::SettingsHook))
        .register("ItemCategory", Arc::new(catalog::CategoryHook))
        .register("WebsiteItem", Arc::new(catalog::WebsiteItemHook))
        .register("ItemReview", Arc::new(catalog::ReviewHook))
        .register("StorefrontWords", Arc::new(words::StorefrontWordsHook))
        .register("ShoppingCart", Arc::new(cart::CartHook))
        .register("ShippingRule", Arc::new(shipping::ShippingRuleHook))
        .register("CouponCode", Arc::new(coupon::CouponHook))
        .register("PricingRule", Arc::new(coupon::PricingRuleGuard))
        .register("OrderRefund", Arc::new(refund::OrderRefundHook))
        .register("ReturnRequest", Arc::new(shopper::ReturnRequestHook))
        .register("DeliveryNote", Arc::new(ship::DeliveryHook))
        .register("SalesOrder", Arc::new(payment::WebOrderHook))
        .register("SalesInvoice", Arc::new(payment::AdvanceHook))
        .register("PaymentEntry", Arc::new(payment::PaymentEntryHook))
        // The store's operations for custom frontends and agents (A11, COM-API-1).
        .register("StoreSettings", Arc::new(api::StoreApi))
        .register("WebsiteItem", Arc::new(api::ItemApi))
        .register("ShoppingCart", Arc::new(api::CartApi))
        .register("SalesOrder", Arc::new(api::OrderApi))
        .add_event_sink(Arc::new(sink::PaymentEvents));
    // The connector with Finance: only where Store Subscriptions is installed.
    hooks.scoped(&[subscriptions::PACKAGE.to_string()], |h| {
        h.register("SalesOrder", Arc::new(subscriptions::OrderHook)).register("SalesInvoice", Arc::new(subscriptions::RenewalHook));
    });
    hooks.add_site("commerce", Arc::new(site::Storefront));
}

/// The manifest of the connector app with Finance (`connectors/subscriptions/app.yaml`): its package
/// is `commerce_subscriptions`, its code this crate's. It ships with Commerce.
pub const CONNECTOR_MANIFEST: &str = include_str!("../connectors/subscriptions/app.yaml");

/// The manifest of the connector app with Telecom (`connectors/telecom/app.yaml`): a phone check before cash on
/// delivery; its package is `commerce_telecom`, its code this crate's (`otp.rs`). It ships with Commerce.
pub const TELECOM_CONNECTOR_MANIFEST: &str = include_str!("../connectors/telecom/app.yaml");

/// Whether `customer` holds what Finance's subscription access `access` gives (asked of Finance; false where Store
/// Subscriptions or Finance is not installed), for apps that sell access through the store.
pub async fn holds(k: &Kernel, ctx: &Ctx, tx: &mut ferrum_kernel::Tx, customer: uuid::Uuid, access: uuid::Uuid) -> Result<bool> {
    subscriptions::holds(k, ctx, tx, customer, access).await
}

/// This package's reports.
pub fn reports() -> Vec<Arc<dyn ReportSource>> {
    vec![Arc::new(reports::CommerceReports)]
}

/// Periodic upkeep: every minute, on one replica at a time (advisory lock); must be idempotent and cheap.
/// Expires unpaid payment requests (cancelling their orders to release stock when the store says
/// so), marks idle carts abandoned and old ones expired.
pub async fn maintenance(k: &Kernel, tenant: uuid::Uuid) -> Result<()> {
    upkeep::run(k, tenant).await
}

/// Whether the tenant behind `ctx` installed this package (hooks on shared entities check it).
pub(crate) fn installed(ctx: &Ctx) -> bool {
    ctx.schema.packages.iter().any(|p| p == "commerce")
}

/// The instant, for timestamps and expiries. A date is the workspace's day, `ctx.today()`, never UTC's.
pub(crate) fn now() -> DateTime<Utc> {
    Utc::now()
}

pub(crate) fn now_str() -> String {
    now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

include!(concat!(env!("OUT_DIR"), "/packages.rs"));
include!(concat!(env!("OUT_DIR"), "/ui.rs"));

/// This app's manifest (`app.yaml`).
pub const MANIFEST: &str = include_str!("../app.yaml");

/// This app's metadata packages, embedded at build time.
pub fn packages() -> std::result::Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    ferrum_meta::catalog::load_embedded(EMBEDDED)
}

#[cfg(test)]
mod interface_tests {
    use super::*;

    #[test]
    fn the_telecom_connector_is_a_manifest_the_platform_takes() {
        let m = ferrum_apps::AppManifest::parse(TELECOM_CONNECTOR_MANIFEST).expect("connectors/telecom/app.yaml");
        assert_eq!(m.id, "commerce-telecom");
        assert!(TELECOM_CONNECTOR_MANIFEST.contains("packages: [commerce_telecom]"));
        assert!(packages().expect("packages").iter().any(|p| p.manifest.package == "commerce_telecom"), "its package ships in the crate");
    }

    #[test]
    fn the_interface_is_a_release_the_platform_takes() {
        let m = ferrum_apps::AppManifest::parse(MANIFEST).expect("app.yaml");
        assert_eq!(m.routes(), vec![("commerce".to_string(), vec![])]);
        let files = UI.iter().map(|(p, b)| (p.to_string(), b.to_vec())).collect();
        let ui = ferrum_apps::ui::prepare("commerce", files).expect("ui/dist is an interface release");
        assert!(UI.iter().any(|(p, _)| *p == "index.html") && !UI.iter().any(|(p, _)| p.starts_with('.')), "{}", ui.digest);
    }
}
