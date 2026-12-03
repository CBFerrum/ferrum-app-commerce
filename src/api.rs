//! The store's operations a custom frontend or an agent calls (design A11, COM-API-1, first slice): each a declared
//! action of Commerce's entities, through the gate, calling the same code as the storefront's own routes with only
//! its declared parameters. The audience, guard, rate and answer-once declarations sit on the actions' contracts;
//! the customer door that honours them for callers outside the workspace (platform API-4) is not built yet, so today
//! they serve staff and agents on what their roles reach.

use crate::catalog::{self, Listing, Sort};
use crate::store::Store;
use crate::{cart, orders, payment, token};
use async_trait::async_trait;
use ferrum_domain::util::{get, id, s, set, sys};
use ferrum_kernel::{Doc, DocHook, Error, HookCtx, Result};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::str::FromStr;

fn text<'a>(params: &'a Value, key: &str, max: usize) -> Result<Option<&'a str>> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(v)) if v.chars().count() <= max => Ok(Some(v.as_str()).filter(|v| !v.trim().is_empty())),
        Some(_) => Err(Error::field(key, format!("at most {max} characters of text"))),
    }
}

fn amount(params: &Value, key: &str) -> Result<Option<Decimal>> {
    text(params, key, 40)?.map(|v| Decimal::from_str(v.trim()).map_err(|_| Error::field(key, "must be a decimal"))).transpose()
}

/// The store's own collection queries: what the storefront shows of the store, and its listing.
pub struct StoreApi;

#[async_trait]
impl DocHook for StoreApi {
    async fn collection(&self, hc: &mut HookCtx<'_>, name: &str, _params: &Value) -> Result<Option<Value>> {
        Ok(match name {
            "storefront" => {
                let store = Store::load(hc.kernel, &sys(hc.ctx), hc.tx).await?;
                Some(store.view())
            }
            _ => None,
        })
    }
}

/// Website items: browse the listing, and one item's page.
pub struct ItemApi;

#[async_trait]
impl DocHook for ItemApi {
    async fn collection(&self, hc: &mut HookCtx<'_>, name: &str, params: &Value) -> Result<Option<Value>> {
        if name != "browse" {
            return Ok(None);
        }
        let q = text(params, "q", 100)?.map(str::to_string);
        let f = Listing {
            category: text(params, "category", 140)?.map(str::to_string),
            q,
            min_price: amount(params, "min_price")?,
            max_price: amount(params, "max_price")?,
            in_stock: params.get("in_stock").and_then(Value::as_bool).unwrap_or(false),
            ids: None,
            attrs: Default::default(),
        };
        let sort = Sort::parse(text(params, "sort", 20)?)?;
        let limit = params.get("limit").and_then(Value::as_i64).unwrap_or(24).clamp(1, 48);
        let sctx = sys(hc.ctx);
        let store = Store::load(hc.kernel, &sctx, hc.tx).await?;
        let (items, next) = catalog::cards(hc.kernel, &sctx, hc.tx, &store, &f, sort, limit, text(params, "cursor", 200)?, None).await?;
        Ok(Some(json!({"items": items, "next_cursor": next, "currency": store.currency_code})))
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, _params: &Value) -> Result<Option<Value>> {
        if name != "detail" {
            return Ok(None);
        }
        let sctx = sys(hc.ctx);
        let store = Store::load(hc.kernel, &sctx, hc.tx).await?;
        let slug = s(doc, "slug").ok_or_else(|| Error::NotFound("item".into()))?.to_string();
        Ok(Some(catalog::item_page(hc.kernel, &sctx, hc.tx, &store, &slug, None).await?))
    }
}

/// Carts made, read and priced for delivery through the gate.
pub struct CartApi;

#[async_trait]
impl DocHook for CartApi {
    async fn collection(&self, hc: &mut HookCtx<'_>, name: &str, _params: &Value) -> Result<Option<Value>> {
        if name != "start" {
            return Ok(None);
        }
        // A new cart: its token is answered once (the cart's bearer handle on the storefront), only its hash kept.
        let (cart_token, hash) = token::new_cart_token();
        let sctx = sys(hc.ctx);
        let mut values = Doc::new();
        set(&mut values, "token_hash", hash);
        set(&mut values, "items", Value::Array(vec![]));
        let made = hc.kernel.insert_tx(&sctx, hc.tx, "ShoppingCart", values).await?;
        let store = Store::load(hc.kernel, &sctx, hc.tx).await?;
        let view = cart::view(hc.kernel, &sctx, hc.tx, &store, &made).await?;
        Ok(Some(json!({"cart": id(&made, "id"), "token": cart_token, "view": view})))
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, _params: &Value) -> Result<Option<Value>> {
        let sctx = sys(hc.ctx);
        Ok(match name {
            "view" => {
                let store = Store::load(hc.kernel, &sctx, hc.tx).await?;
                Some(cart::view(hc.kernel, &sctx, hc.tx, &store, doc).await?)
            }
            "shipping_options" => {
                let options = cart::shipping_options(hc.kernel, &sctx, hc.tx, doc).await?;
                Some(json!({"options": options.iter().map(|(rule, charge)| rule.view(*charge)).collect::<Vec<_>>(), "selected": s(doc, "shipping_rule")}))
            }
            _ => None,
        })
    }
}

/// A web order tracked and paid again through the gate (Commerce's overlay actions on ERP's order).
pub struct OrderApi;

#[async_trait]
impl DocHook for OrderApi {
    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        if !matches!(name, "track" | "pay") {
            return Ok(None);
        }
        let sctx = sys(hc.ctx);
        let store = Store::load(hc.kernel, &sctx, hc.tx).await?;
        let so = get(hc.kernel, &sctx, hc.tx, "SalesOrder", id(doc, "id").ok_or_else(|| Error::internal("order without id"))?).await?;
        Ok(Some(match name {
            // Status, fulfilment, payments, lines and tracking: never a provider's reference (`payments::view`).
            "track" => orders::track_view(orders::order_view(hc.kernel, &sctx, hc.tx, &store, &so).await?),
            _ => {
                let gateway = payment::param_text(params, "payment_method", 40)?.ok_or_else(|| Error::field("payment_method", "choose how to pay"))?;
                let return_url = crate::checkout::return_url(&store, params.get("return_url"))?;
                let view = orders::pay_again(hc.kernel, hc.ctx, hc.tx, &store, &so, &gateway, return_url).await?;
                json!({"payment": view.get("id"), "status": view.get("status"), "pay_url": view.get("pay_url")})
            }
        }))
    }
}
