//! A phone check before cash on delivery (COM-OTP, Ferrum design S17 7.4). Cash on delivery has no payment to prove a
//! shopper is real, so, where the store asks for it (`cotp_check_phone`, the connector's setting) and the Telecom app is installed, the shopper
//! has a one-time code sent to the phone on the cart and enters it before the order is placed.
//!
//! The code is Telecom's: `request_phone_check` creates a verification (`telecom.telecom_verification.create`) and
//! `check_phone` checks a code against it (`.check`), each by `Kernel::call_tx` in the cart's own transaction under the
//! package's `uses` (the `commerce_telecom` connector), and Telecom sends after the commit. Commerce never sees a code
//! again once it has passed it on: the parameter is secret, so no receipt or log holds it.
//!
//! Telecom's answer to `check` is not taken on trust: checkout reads the verification itself and places the order only
//! when it is `Approved`, for this cart (`client_ref`), for cash on delivery (`purpose`) and for the number on the cart
//! now (a changed number starts again), and has not already placed another order (one check, one order: a lock on the
//! verification and the order's own record of it). Without Telecom, or with the setting off, nothing is asked and cash
//! on delivery is offered as it was.

use crate::payment::param_text;
use crate::store::Store;
use ferrum_domain::util::{get, id, s, set, sys};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Ctx, Doc, Error, HookCtx, Kernel, Result, Tx};
use serde_json::{Value, json};
use uuid::Uuid;

/// What an approved verification proves: the words Commerce names it with, which Telecom keeps and checkout compares.
pub(crate) const PURPOSE: &str = "checkout.cash_on_delivery";
const CREATE: &str = "telecom.telecom_verification.create";
const CHECK: &str = "telecom.telecom_verification.check";

/// A number's digits, so that `+91 98450 00000` and `+919845000000` are one number.
fn digits(phone: &str) -> String {
    phone.chars().filter(char::is_ascii_digit).collect()
}

async fn call(hc: &mut HookCtx<'_>, invocation: Invocation) -> Result<Value> {
    Ok(hc.kernel.call_tx(&crate::keys::handle()?, &sys(hc.ctx), hc.tx, &invocation).await?.result)
}

/// "Send a Code to My Phone": a verification of the cart's phone for cash on delivery, kept on the cart.
pub async fn request(hc: &mut HookCtx<'_>, store: &Store, cart: &Doc, params: &Value) -> Result<Value> {
    if !store.phone_check {
        return Err(Error::invalid("this store does not check phones before cash on delivery"));
    }
    let cart_id = id(cart, "id").ok_or_else(|| Error::internal("cart without id"))?;
    let phone = s(cart, "phone").filter(|p| digits(p).len() >= 7).ok_or_else(|| Error::field("phone", "give your phone number first: the code goes to it"))?;
    let channel = match param_text(params, "channel", 20)?.as_deref() {
        None | Some("sms") => "sms",
        Some("whatsapp") => "whatsapp",
        Some(_) => return Err(Error::field("channel", "text (sms) or whatsapp")),
    };
    let mut asked =
        Invocation::new(CREATE, json!({"values": {"to_address": phone, "channel": channel, "purpose": PURPOSE, "client_ref": cart_id.to_string()}}));
    // The caller's key makes a retry the same request: Telecom's create is once per key.
    if let Some(key) = hc.ctx.effect_key.as_deref() {
        asked = asked.key(format!("otp:{key}"));
    }
    let made = call(hc, asked).await?;
    let verification = made["id"].as_str().and_then(|v| v.parse::<Uuid>().ok()).ok_or_else(|| Error::internal("Telecom's create answered no verification"))?;
    let mut patch = Doc::new();
    set(&mut patch, "phone_verification", verification.to_string());
    hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "ShoppingCart", cart_id, patch).await?;
    Ok(json!({"verification": verification, "state": made["state"]}))
}

/// "Check the Code": one attempt at the code Telecom sent for this cart. Whether it approved is Telecom's answer; checkout
/// reads the verification itself.
pub async fn check(hc: &mut HookCtx<'_>, store: &Store, cart: &Doc, params: &Value) -> Result<Value> {
    if !store.phone_check {
        return Err(Error::invalid("this store does not check phones before cash on delivery"));
    }
    let verification = s(cart, "phone_verification").ok_or_else(|| Error::invalid("ask for a code first"))?;
    let code = params.get("code").and_then(Value::as_str).map(str::trim).filter(|c| !c.is_empty() && c.len() <= 12);
    let code = code.ok_or_else(|| Error::field("code", "enter the digits you were sent"))?;
    // A check counts an attempt (it changes the verification), so Telecom takes it only under a key: the caller's, so a
    // retried request is the same attempt and not a second one.
    let key = hc.ctx.effect_key.as_deref().ok_or_else(|| Error::invalid("checking a code needs an Idempotency-Key"))?;
    let asked = Invocation::new(CHECK, json!({"id": verification, "params": {"code": code}})).key(format!("otp-check:{key}"));
    let answer = call(hc, asked).await?;
    Ok(json!({"approved": answer["approved"].as_bool().unwrap_or(false), "state": answer["state"]}))
}

/// Why a verification does not approve this cart's cash-on-delivery order; `None` when it does. Everything it holds is
/// compared with what is being approved: its state, what it proves, which cart asked, and the number then and now.
fn why_not(verification: &Doc, cart: &Doc) -> Option<&'static str> {
    let cart_id = s(cart, "id");
    if s(verification, "state") != Some("Approved") || s(verification, "approved_at").is_none() {
        Some("the code has not been approved: check your phone and enter it")
    } else if s(verification, "purpose") != Some(PURPOSE) || s(verification, "client_ref") != cart_id {
        Some("that check was not made for cash on delivery on this order: ask for a code again")
    } else if s(cart, "phone").map(digits).filter(|d| !d.is_empty()) != s(verification, "to_address").map(digits) {
        Some("the phone checked is not the phone on this order: ask for a code again")
    } else {
        None
    }
}

/// Before an order is placed: for cash on delivery in a store that asks, the verification that approves it (None when
/// nothing is asked). It refuses, with the reason in words, when there is none or it does not approve this order.
pub async fn approved(k: &Kernel, ctx: &Ctx, tx: &mut Tx, store: &Store, cart: &Doc, gateway: &str) -> Result<Option<Uuid>> {
    if !store.phone_check || gateway != crate::store::CASH_ON_DELIVERY {
        return Ok(None);
    }
    let refuse = |why: &str| Error::field("phone_verification", why.to_string());
    let asked = s(cart, "phone_verification").and_then(|v| v.parse::<Uuid>().ok());
    let Some(vid) = asked else { return Err(refuse("check your phone first: cash on delivery needs a code sent to it")) };
    let verification = get(k, &sys(ctx), tx, "TelecomVerification", vid).await.map_err(|e| match e {
        Error::NotFound(_) => refuse("check your phone first: ask for a code"),
        e => e,
    })?;
    if let Some(why) = why_not(&verification, cart) {
        return Err(refuse(why));
    }
    // One check places one order: held to the end of this transaction, so two checkouts at once cannot both have it.
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))").bind(format!("commerce:otp:{}:{vid}", ctx.tenant)).execute(&mut **tx).await?;
    // The field is an overlay kept in `ext`. ponytail: a scan of the workspace's orders per cash-on-delivery checkout; an
    // expression index on it if a store's order count makes that slow.
    let used: bool = sqlx::query_scalar("select exists(select 1 from e_sales_order where tenant_id = $1 and ext->>'commerce_phone_verification' = $2)")
        .bind(ctx.tenant)
        .bind(vid.to_string())
        .fetch_one(&mut **tx)
        .await?;
    if used {
        return Err(refuse("that check already placed an order: ask for a code again"));
    }
    Ok(Some(vid))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(v: Value) -> Doc {
        v.as_object().cloned().unwrap()
    }

    fn approved_for(cart: &Doc) -> Doc {
        doc(json!({"state": "Approved", "approved_at": "2026-11-20T10:00:00Z", "purpose": PURPOSE, "client_ref": s(cart, "id"), "to_address": "+919845000000"}))
    }

    #[test]
    fn a_number_is_its_digits() {
        assert_eq!(digits("+91 98450 00000"), "919845000000");
        assert_eq!(digits("+91 98450 00000"), digits("+919845000000"));
    }

    #[test]
    fn com_otp_refuses_a_verification_of_another_number_or_purpose() {
        let cart = doc(json!({"id": "c1", "phone": "+91 98450 00000"}));
        assert_eq!(why_not(&approved_for(&cart), &cart), None, "the same number, purpose and cart, approved");
        let mut other_number = approved_for(&cart);
        other_number.insert("to_address".into(), json!("+919845011111"));
        assert!(why_not(&other_number, &cart).unwrap().contains("phone checked"));
        let mut other_purpose = approved_for(&cart);
        other_purpose.insert("purpose".into(), json!("login"));
        assert!(why_not(&other_purpose, &cart).unwrap().contains("cash on delivery"));
        let mut other_cart = approved_for(&cart);
        other_cart.insert("client_ref".into(), json!("c2"));
        assert!(why_not(&other_cart, &cart).unwrap().contains("cash on delivery"), "a check of another cart");
        for state in ["Pending", "Expired", "Canceled", "Max Attempts Reached", "Failed"] {
            let mut v = approved_for(&cart);
            v.insert("state".into(), json!(state));
            assert!(why_not(&v, &cart).unwrap().contains("not been approved"), "{state}");
        }
        let changed = doc(json!({"id": "c1", "phone": "+91 70000 00000"}));
        assert!(why_not(&approved_for(&cart), &changed).unwrap().contains("phone checked"), "a number changed since the check");
        let none = doc(json!({"id": "c1"}));
        assert!(why_not(&approved_for(&cart), &none).is_some(), "no number on the cart");
    }
}
