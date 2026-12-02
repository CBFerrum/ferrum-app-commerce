//! What the store asks of ERP's customers, through ERP's operations and not its code: the package declares them in
//! `uses` (version-checked, granted at install), each call is `Kernel::call_tx` in the caller's transaction, and where
//! ERP's Selling is not at the version Commerce was built for, the call is refused and says so. The operations are the
//! company's (`selling.company.*`), the store's company, and are asked as the system: whose orders a signed-in shopper
//! sees is decided by the address they proved, here and by the caller, never by what the caller of a route may read.

use crate::keys;
use ferrum_domain::util::sys;
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Ctx, Error, Kernel, Result, Tx};
use serde_json::{Value, json};
use uuid::Uuid;

const CUSTOMERS_OF: &str = "selling.company.customers_of";
const CUSTOMER_FOR: &str = "selling.company.customer_for";

/// One of ERP's customer operations on the store's company; `None` when no Store Settings name a company yet.
async fn ask(k: &Kernel, ctx: &Ctx, tx: &mut Tx, capability: &str, params: Value, key: Option<&str>) -> Result<Option<Value>> {
    let Some(company) = crate::store::company(k, ctx, tx).await? else { return Ok(None) };
    let mut invocation = Invocation::new(capability, json!({"id": company, "params": params}));
    if let Some(key) = key {
        invocation = invocation.key(key);
    }
    Ok(Some(k.call_tx(&keys::handle()?, &sys(ctx), tx, &invocation).await?.result))
}

/// The customers an address belongs to (the customer's own email or one of its contacts'), oldest first.
pub(crate) async fn customers_of(k: &Kernel, ctx: &Ctx, tx: &mut Tx, email: &str) -> Result<Vec<Uuid>> {
    let Some(answer) = ask(k, ctx, tx, CUSTOMERS_OF, json!({"email": email}), None).await? else { return Ok(vec![]) };
    Ok(answer["customers"].as_array().into_iter().flatten().filter_map(|c| c.as_str()?.parse().ok()).collect())
}

/// A person's customer: the oldest enabled one with this email (or phone), else an Individual customer made now (and
/// `true`). ERP holds a lock on the address to the end of the transaction, so two first orders at once make one. `key`
/// is the order's (a cart is checked out once): the call is made once, in the checkout's transaction.
pub(crate) async fn customer_for(k: &Kernel, ctx: &Ctx, tx: &mut Tx, key: &str, name: &str, email: Option<&str>, phone: Option<&str>) -> Result<(Uuid, bool)> {
    let answer = ask(k, ctx, tx, CUSTOMER_FOR, json!({"name": name, "email": email, "phone": phone}), Some(key))
        .await?
        .ok_or_else(|| Error::NotFound("store".into()))?;
    let customer = answer["customer"].as_str().and_then(|c| c.parse().ok()).ok_or_else(|| Error::internal("ERP's customer_for answered no customer"))?;
    Ok((customer, answer["created"].as_bool().unwrap_or(false)))
}
