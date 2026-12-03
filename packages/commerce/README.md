# Commerce — the online store

Sell online from the same items, prices, stock and books as the rest of Ferrum. Package
`commerce` (depends on `core`, `selling`, `inventory`, `accounting`); logic in
`src/` of this repository.

* **Catalog** — `ItemCategory` (a tree), `WebsiteItem` (the published face of an `Item`: slug,
  title, descriptions, images, categories, related items, SEO, ranking, weight, order limit) and
  moderated `ItemReview`s. A `WebsiteItem` can be a **variant** of another (`variant_of`, plus
  `options`: Size M, Colour Red): see "Variants".
* **Carts** — `ShoppingCart` is a sales-shaped document. Every change re-prices it with the
  selling engine (`ferrum_app_erp::pricing::calculate`: price list, pricing rules, tax template,
  rounding), so cart, sales order and invoice agree to the cent. Clients choose items,
  quantities and details — never prices, totals, customers or statuses.
* **Shipping** — `ShippingRule`: a fixed charge or bands over the cart subtotal or weight,
  limited to countries, regions and postal ranges. The charge is a service line (the store's *Shipping Item*), so it is
  taxed, invoiced and booked like any other line.
* **Coupons** — `CouponCode` unlocks a `PricingRule` (validity dates, total and per-customer
  limits, minimum order). Saving a coupon writes `doc.coupon_rule == '<rule id>'` into the rule's
  condition; only a cart carrying a validated coupon satisfies it, so the discount reaches
  nothing else (staff orders, other carts). The rule keeps that gate while coupons use it.
* **Checkout** — one transaction: customer, final pricing, stock re-check, a submitted
  `SalesOrder`, and its payment asked of the Payments app (`payments.payment_intent.create`).
  Idempotent per cart and client key.
* **Payments** — the Payments app takes and books the money; Commerce reads the payment back on
  each of Payments' events (`src/sink.rs`) and applies the receipt to the order's invoice when the
  invoice is submitted, or when the receipt posts later. Unwanted money is returned by Payments.

* **Subscriptions** (the connector app Store Subscriptions, package `commerce_subscriptions`, with
  Finance) — a `WebsiteItem` with `csub_plan` is sold as a Finance `SubscriptionPlan`. Its web order
  pays the first period; the `Subscription` it starts (`csub_sales_order`) is billed by Finance from
  the second. Each renewal invoice gets a payment in Payments (`invoice`, `source_entity: SalesInvoice`) through the order's
  payment method. Portal: `GET subscriptions`, `POST subscriptions/{number}/pay` (`invoice`,
  `payment_method`) and `POST subscriptions/{number}/cancel` (at the end of the period paid for).
  `ferrum_app_commerce::entitled(tx, tenant, customer, plan)` says whether a customer has it.

## Setting up a store

1. **Store Settings** (one per tenant): company, currency, selling price list, tax template
   (empty: the company's default sales template), *display prices with tax*, warehouses whose
   stock sells online (empty: all of the company's), fulfilment warehouse, *enforce stock*,
   *show stock quantity* (otherwise in/out only), guest checkout, default customer group,
   shipping item (a non-stock service item), allowed countries (ISO alpha-2; empty: any),
   payment methods, terms page, storefront URL, limits (quantity per item, items per cart),
   abandoned/expired cart thresholds, and *cancel unpaid orders* (releases stock when an online
   payment expires in Payments). The storefront answers `404` until settings exist.
2. **Payment methods** (child rows of the settings): `gateway` is a payment gateway plugin's
   name (e.g. `stripe`), `Manual` or `Cash on Delivery`; `label` and `instructions` are shown to
   customers; `payment_account` is the bank/cash account receipts are booked to (default: the
   company bank account); `expiry_minutes` (0 = never).
3. **Website Items** for the items to sell (published), **Item Categories**, **Shipping Rules**,
   **Coupon Codes** with their **Pricing Rules**.
4. Give staff the **Website Manager** role (catalog, settings, reviews, shipping, coupons,
   refunds; they also get notified of new web orders and payments). Sales users see
   web orders among sales orders (filter *Web Order*); orders carry *Web Payment* status,
   contact email/phone, ship-to/bill-to, shipping method, coupon and customer notes.

Images are stored as URLs. `/files/{id}` uploads need a signed-in user to download, so public
storefronts should use public (CDN) image URLs.

## Storefront API

| | Public (anyone) | Signed in (portal customers, staff) |
|---|---|---|
| Base | `/api/site/{tenant}/commerce` | `/api/app/commerce` with `Authorization: Bearer …` |

Both bases serve the same routes; the signed-in one adds the customer's own orders and invoices
and prices carts for the customer's account. Conventions:

* JSON bodies (at most 64 KB), JSON responses, `Cache-Control: no-store`.
* Decimals are **strings** (`"1149.88"`), dates `YYYY-MM-DD`, times RFC 3339 UTC.
* Cart endpoints need the cart token in **`X-Cart-Token`**; guest order endpoints the order
  token from checkout (in the body, or **`X-Order-Token`**). Keep both out of URLs.
* Errors: `{"error": code, "message": text, "fields"?: [{"field", "message", "row"?: ["items", i]}]}`
  with `422` (`validation_failed` / `invalid`), `404` (`not_found`), `409` (`conflict`),
  `403` (`forbidden`), `401` (`unauthorized`), `429` (rate limited per IP by the server), `503`.
  Field names are the API's (`shipping_address.city`, `qty`, `coupon_code`, …).
* Responses carry no costs, valuations or internal ids beyond what the UI needs (cart line
  ids, shipping method ids, payment ids), and exact stock only when the store shows it.
* What a route changes it changes through the platform's gate, by the operations an agent or a
  person with the right uses: `commerce.shopping_cart.create`, `.add_item`, `.set_quantity`,
  `.set_details`, `.apply_code`, `.remove_code`, `.set_shipping` and `.identify` (a signed-in
  shopper's cart is theirs, a signed-out request makes it a guest's again), and
  `commerce.website_item.submit_review` and `.stock_alert`; reorder is `create` then `add_item`
  per line. Cart, review and stock-alert routes take an **`Idempotency-Key`** header (8-200
  visible characters): sent again with the same key, a request is done once. Without one, each
  request is its own.

### Store and catalog

**`GET /store`** → `{name, currency, currency_precision, display_prices_with_tax,
show_stock_quantity, allow_guest_checkout, terms_url, countries: [{code, name}],
payment_methods: [{gateway, label, instructions, online}], max_qty_per_line, max_cart_lines}`.

**`GET /categories`** → `{categories: [{slug, name, image, description, seo: {title,
description}, children: [...]}]}` — published categories (an unpublished one hides its branch).

**`GET /catalog`** — query: `attr.<Attribute>=<Value>[,<Value>…]` (any of the values; every attribute named; a variant's options count; at most 8 attributes of 10 values), `category` (slug; includes subcategories), `q` (title, short
description or item code; ≤ 100 chars), `min_price`, `max_price` (list price in the store
currency, before tax and discounts), `in_stock=1`, `sort` (`ranking` (default: rank, then
newest), `price_asc`, `price_desc`, `newest`, `name`, `rating`), `limit` (1–48, default 24),
`cursor` (from `next_cursor`; valid for the same sort) →
`{items: [Card], next_cursor, currency, facets}`. Only published items of enabled items with a price.
`facets` (first page only, else `null`) = `[{attribute, values: [{value, count, selected}]}]`: each attribute of the
listed items (their own, and their published variants' options), the most common first (at most 12 of at most 20
values); `count` is how many cards the listing shows with that value added to the choice (the attribute's own choice
left out, so the other values of a chosen attribute still count).

`Card` = `{slug, title, short_description, image: {url, alt} | null, price: Price, from (true
for an item with variants: the price is its cheapest variant's),
in_stock, available_qty (string, only when the store shows quantities), rating: {average,
count}}` and `Price` = `{currency, list_price, price, discount_percent, price_with_tax | null}`
(`price` after automatic pricing rules for one unit; signed-in customers get their own;
`price_with_tax` when the store displays prices with tax). Errors: `404` unknown category,
`422` bad sort/limit/price/cursor.

**`GET /items/{slug}`** → `{slug, title, sku, short_description, description (markdown —
sanitize when rendering), images: [{url, alt}], categories: [{slug, name}], price: Price | null,
purchasable, in_stock, available_qty, unit: {name, whole_number}, max_qty, seo: {title,
description}, rating: {average, count}, reviews: [Review] (latest 10), reviews_next_cursor,
related: [Card], variant_of: {slug, title, published} | null, options: [{option, value}],
variants: [{slug, title, options, price, purchasable, in_stock, available_qty, image}]}`.
An item with variants is not `purchasable` itself (choose a variant: adding it to a cart is
refused); a variant says which item it is one of. `404` when the item is missing or unpublished.

**`GET /items/{slug}/reviews?cursor=&limit=`** (limit ≤ 50) → `{reviews: [Review], next_cursor}`,
`Review` = `{rating, title, review, reviewer_name, verified_purchase, date}` — approved reviews
only, newest first; reviewer emails are never shown.

**`POST /items/{slug}/reviews`** `{rating: 1-5, title?, review?, name, email}` (signed in: the
user's email and name) → `201 {status: "Pending", message}`. Held for moderation; *verified
purchase* is set when that email (or the signed-in customer) bought the item. Errors: `422`
rating/name/email, `409` this email already reviewed the item, `404` item.

**`POST /items/{slug}/stock-alert`** `{email}` → `201 {status: "Waiting"}`. A shopper asks to be told once, by e-mail,
when an out-of-stock item is back. The same address asking again for the same item changes nothing. `422` for a bad
e-mail address, an item that can be bought now, or an address already waiting for ten items; `404` item.

### Cart

**`POST /cart`** `{items?: [{item: slug | website item id, qty?: "1"}]}` (≤ 100) →
`201 {token, cart: Cart}`. The token is shown once (only its hash is stored); send it as
`X-Cart-Token` from now on. Signed-in callers' carts are priced for their customer account.

`Cart` = `{status: Open | Ordered | Expired, currency, items: [{id, item (slug), title, image, available,
qty, list_price, price, discount_percent, promotion_percent, added_by_promotion, amount, in_stock, available_qty}], item_count,
coupon: {code} | null, codes: [{code, applied}], promotions: [{title, amount}], shipping: {id, label, amount} | null, email, phone, name, notes,
shipping_address: Address, billing_same_as_shipping, billing_address: Address,
prices_include_tax, totals: {subtotal, discount, shipping, taxes: [{description, amount}],
total_taxes, grand_total, rounding_adjustment, rounded_total}, missing: [...]}` with
`Address` = `{line1, line2, city, state, postal_code, country}` (country: ISO alpha-2).
`missing` lists what checkout still needs: `items`, `email`, `name`, `shipping_address`,
`billing_address`, `shipping_method`. On a line, `available` is false when the item was
unpublished since (checkout refuses it; remove the line) and `in_stock` is false when its
quantity cannot be supplied.

Every cart call below returns the updated `Cart`:

| Call | Body | Notes and errors |
|---|---|---|
| `GET /cart` | — | `404` unknown token |
| `POST /cart/items` | `{item, qty?: "1"}` | Adds to an existing line of the item. `422` `item` (unknown, unpublished, no price), `qty` (≤ 0, above the item's or store's limit, fractional for a whole-number unit, beyond available stock when the store enforces stock), `items` (too many lines) |
| `PUT /cart/items/{line}` | `{qty}` | `qty: 0` removes; same checks; `404` unknown line |
| `DELETE /cart/items/{line}` | — | |
| `PUT /cart/details` | any of `{email, phone, name, notes, shipping_address, billing_address, billing_same_as_shipping}` | Keys left out stay; an address replaces the previous one (null clears); giving a `billing_address` turns off *same as shipping*. `422` unknown keys, invalid email/phone, lengths, `shipping_address.country` not shipped to |
| `PUT /cart/coupon` | `{code}` | The store's own coupon (one per cart), or one of ERP's promotion codes (up to ten): promotions price the cart as any sales order (amount or percent off the order or lines, buy and get, bundles, free delivery on the shipping item, free items added as lines with `added_by_promotion`). `422` `coupon_code`: not valid (an unknown and a used-up promotion code get the same answer), not yet valid, expired, used up, already used by this customer/email, below its minimum order, or not lowering this cart |
| `DELETE /cart/coupon` | — | Takes the store's coupon off |
| `DELETE /cart/codes/{code}` | — | Takes that code off (a promotion code or the coupon) |
| `GET /cart/shipping-options` | — | `{options: [{id, label, description, amount}], selected}` for the cart's country, subtotal and weight |
| `PUT /cart/shipping` | `{shipping_method: id}` | `422` not available for this cart; when exactly one method applies it is chosen automatically, and a method that stops applying is dropped |

Changing an ordered or expired cart is `409`.

### Checkout

**`POST /checkout`** — headers `X-Cart-Token`, **`Idempotency-Key`** (8–200 visible ASCII
characters; or `idempotency_key` in the body); body `{payment_method: gateway, accept_terms
(required when the store has a terms page), expected_total? (the rounded total the customer
saw), return_url? (must start with the store URL), details?: {same as PUT /cart/details},
gift_card?: {code, pin?}}` →
`{order: Order, order_token, order_link, payment: Payment | null}` (`null` when
nothing is to be paid). `order_link` is the shopper's tracking link (see "After checkout"), made when the
store has a storefront URL.

It re-prices the cart for the customer, re-checks every line (published, priced, within limits,
in stock — under per-item locks, so two checkouts cannot both take the last unit) and the
coupon, then creates a **submitted sales order** priced exactly like the cart and a
**payment** (asked of Payments). The customer: a signed-in user's linked customer (or a new one with their
email); a **guest always gets a new guest customer**, even when a customer with that email
exists — a guest never attaches to (or sees) another customer's account. The route runs the
operation `commerce.shopping_cart.checkout` through the gate (the same an agent with
`ShoppingCart: write` uses, `client_key` being the key), under the effect key
`{cart}:{Idempotency-Key}`. The same key and body return the same result again; the same key
with another body is `409` (`input_changed`); another key on an ordered cart is `409`. Errors: `422` (missing
details, `payment_method`, `accept_terms`, `return_url`, `shipping_address.country`, `items`
rows no longer available / out of stock, `coupon_code`), `409` (`expected_total` differs —
the message has the new total —, cart already ordered or expired), `403` guest checkout
disabled. Keep `order_token`: it is the guest's key to the order. It is `v{n}.{mac}`, an HMAC-SHA256 of the
order under a key derived from Commerce's own key in the platform's vault (`order-links`, version `n`), kept nowhere;
while the vault is closed, checkout and the order endpoints answer `503`. A new version of Commerce's key signs from
then on, and what an earlier version signed keeps opening its order while that version is kept. A token that names no
version is refused like any other that does not match (`404`).

With `gift_card`, the store's Gift Cards kind pays what it holds of the order (ERP's stored value, which
pays invoices: the order is invoiced at checkout, and the card is redeemed through ERP's prove step, its
code and PIN never kept); `payment_method` pays the rest and may be left out when the card covers it all.
`payment` is then the rest's payment; the card's own part (`commerce_paid_by_card`) is already
paid. `422` `gift_card` (unknown code, wrong PIN, blocked or used up; ERP's guessing limits apply).
An item that names a stored value kind sells a gift card: once its order is paid, the card is opened and
its code (and PIN) go to the shopper once in the `commerce.gift_card_issued` message.

`Order` = `{number, date, status (sales order status), delivered_percent, payment_status
(Pending | Paid | Failed | Expired | Cancelled | Not Required | Partly Refunded | Refunded),
payment_method, steps: [{key, label, done}] (placed, paid, shipped), shipments: [{date, carrier,
tracking_number, tracking_url}], refunds: [{status (Approved | Refunded), kind, amount, currency,
date}], currency, email,
shipping_address, billing_address (multi-line text), notes, items: [{item (slug), title, qty,
price, amount, delivered_qty}], shipping: {method, amount}, totals: {subtotal, shipping, taxes,
total_taxes, grand_total, rounding_adjustment, rounded_total}, payments: [Payment]}`.

`Payment` = `{id, number, status (Open | Awaiting Payer | Processing | Authorized | Captured | Voided | Expired | Failed),
closing, amount, captured, refunded, pay_url (while live and not expired), expires_at, method, instructions (an offline
method's)}`: Payments' payment, never its provider reference or account.

### After checkout

| Call | Who | Body / headers → response |
|---|---|---|
| `GET /payments/{id}` | anyone with the order token | `X-Order-Token` → `Payment`. Poll it after checkout until `pay_url` appears, then redirect the shopper there. `404` for any mismatch |
| `POST /orders/lookup` | guest | `{number, email, token}` → `{order: Order}`; `404` when any of the three is wrong |
| `POST /orders/track` | anyone with the tracking link | `{number, token}` → `{order: Order}` without `email`, `billing_address`, `notes` and the street: `ship_to` names only the town and country. `404` for any mismatch; a cancelled order answers, with its status |
| `POST /orders/pay` | guest | `{number, email, token, payment_method, return_url?}` → `{payment}`: pay again after a failed or expired payment, or switch method (a live payment of the same method is returned; one of another method is voided first and the answer is `409 {retry: true}` until it ended). `422` paid, closed or cancelled order
| `GET /orders?cursor=` | signed in | `{orders: [{number, date, status, payment_status, web_order, currency, grand_total}], next_cursor}` — 20 per page, newest first; `401` when not signed in |
| `GET /orders/{number}` | signed in | `{order: Order}`; `404` unless it is the user's |
| `POST /orders/{number}/pay` | signed in | as `/orders/pay` |
| `POST /orders/{number}/reorder` | signed in | `201 {token, cart: Cart, skipped: [titles]}` — a new cart with the order's goods at today's prices |
| `GET /invoices?cursor=` | signed in | `{invoices: [{number, date, due_date, status, currency, grand_total, outstanding}], next_cursor}` |

**The tracking link** is `{store_url}/order#n={number}&t={order_token}`. The token is in the address'
*fragment*, which browsers never send, so no server, log or `Referer` sees it; the order page reads it and
calls `/orders/track`. It comes with the checkout result (`order_link`), in the shopper's mails (sealed while
they wait in the outbox, opened only by the mailer), and from the desk (the read-only `web_tracking_link`
action on a web order, whose answer no receipt keeps). It is in no event: anyone who has the link can follow
the order, and events go to webhooks and the event feed.

A signed-in user's customers are those whose email is the user's (on the customer, or on a CRM
contact of the customer when the CRM package is installed) — never guest customers, whose
email nobody verified.

## Payments

A web order's payment is the Payments app's (`ferrum-app-payments`, design S1): Commerce calls its operations
through the package's `uses` and the platform's gate, never its tables.

- **Asked.** Checkout (and *pay again*) calls `payments.payment_intent.create` on the store method's payment account
  (`pay_account`), naming the order (`source_entity: SalesOrder`, `source_id`, `purpose` `order` or `balance:<n>`),
  under the key `order:{order}:{n}`, as the caller (a shopper on the store's host stays outside). A method without a
  payment account is not offered.
- **Followed.** One sink claims Payments' events once (`outbox::first_time`), locks the order, reads its payments and
  sets the web status from what they say now: Pending, Authorized (held, taken at the first shipment when the method
  says so), Paid, Failed, Expired, Cancelled, Partly Refunded, Refunded. A receipt Payments books names the order;
  Commerce applies it to the order's invoice when that is submitted, or when `movement_posted` says it posted later.
- **Replaced only once ended.** Pay again on another method, or an edit that leaves the order owing more, voids the
  live payment first; the new one is asked once Payments says it ended.
- **Never guessed.** The upkeep cancels an unpaid order only after reading its payments.
- **Refunds.** A person at a screen approves; the goods' books come first (return delivery, credit note), then
  `payments.payment_intent.refund` with the credit note, under `order-refund:{refund}`. Without Commerce's grant
  "Approve Its Refunds" on the account the refund waits in Payments for a person. Payments' refund events, read back,
  finish the OrderRefund (Refunded) or say why it failed. A gift card's part goes back onto the card, store credit
  onto a new card (ERP's stored value), as before.
- **Unwanted money** (taken after the order stopped wanting it) is returned by Payments.

## The store's desk

Three actions on web orders let the store's people (Website Manager, Sales Manager, Sales User, and
administrators) run them without the broader Sales rights: `web_ship` (one delivery note for everything
still to deliver, with `carrier`, `tracking_number`, `tracking_url`, `notify` and `invoice`, submitted,
and the invoice that applies the shopper's payment; all or nothing), `web_invoice` and
`web_tracking_link`. `DeliveryNote` carries the tracking fields and a *Tell the Customer* switch, and
`SalesOrder` the *Web Payment Method*. A queue, per order, is read from `status`, `per_delivered`,
`per_billed`, the web payment status and method; the admin's rules for it are in `ui/src/queues.ts`.

## After sales

* **Cancel Web Order** (desk) and the shopper's **Cancel My Order** make a cancellation refund for each payment of an order
  nothing of which shipped (a gift card's first: it is given back last, once the provider's part has gone). **Update Web
  Order** changes lines and address through ERP's Update Items and settles the difference through the payment (a new
  request, or an `Adjustment` refund, or an amount recorded as owed). **Return Something** is a `ReturnRequest` the desk
  approves or declines; **Receive Goods** makes the refund. All three of the shopper's links come from the order
  confirmation (a signed action link); Store Settings' After Sales tab holds the windows, the fee and where refunds go.
* A gift card that covers part of an order **holds** that part (ERP's stored value hold) until the rest is paid.
* Every mail to the shopper is a message template (`commerce.*`), editable in the workspace.
* **Generate Variants** on a website item makes ERP's item variants (Stock Operations) and their website items.

## Variants

`Item` has no variants, so a variant here is a `WebsiteItem` of its own, with its own `Item` (price, stock,
code), whose `variant_of` names the website item it is a variant of and whose `options` say what sets it
apart (`Colour` = `Red`, `Size` = `M`). Rules: variants go one level deep; every variant of an item names
the same options; no two have the same choices; an item with variants is sold only through them. Cart,
checkout, stock and orders need nothing more: a variant is an item, named "Logo Tee — Red / M" by default.
The storefront lists the parent once ("From" its cheapest published variant, in stock when one is), the
variant's address redirects to the parent's page with `?v=` choosing it, and search takes each word of a
query anywhere in an item, its variants and their choices. Reviews of the parent are verified by a
purchase of any variant.

## Events for mailers

Besides the usual document events, the outbox carries (for a comms package, webhooks or
automations): `commerce.order_placed` `{sales_order, number, customer, email, name, currency,
grand_total, payment_method, paid_by_gift_card, payment}`; `commerce.order_shipped` `{sales_order, number, delivery_note, email, carrier, tracking_number,
tracking_url, notify, ship_to}` (`notify` is the *Tell the Customer* switch). No event carries an order's
token or a link holding one: the shopper's mails are Commerce's message templates, which put the link in
themselves;
`commerce.order_refunded` `{sales_order, number, refund, kind, amount, currency, gateway, email, notify}`,
`commerce.order_paid`, `commerce.payment_failed`, `commerce.payment_expired`
and `commerce.cart_abandoned` `{cart, email, name, item_count, grand_total, currency}` (carts
with an email that went idle).

## Stock

Sellable quantity = stock on hand in the store's warehouses − what open (submitted, not
closed, not fully delivered) sales orders still have to deliver from them. So every order —
web or staff — reserves its stock until delivered, closed or cancelled; an unpaid web order
reserves until its payment expires in Payments (when the store cancels unpaid orders). With
*enforce stock*, carts and checkout refuse quantities beyond it; non-stock items never run out.

## Reports

`web_sales` (by day, item or category), `top_products`, `abandoned_carts` (value, items,
contactable), `conversion_funnel` (carts created → with items → checked out → paid) and
`coupon_usage` — under *Commerce* in the reports list; revenue in the company currency.

## Upkeep

Every minute (one replica at a time): follow web orders still Pending whose payments ended (cancelling unpaid orders, only after reading their payments,
as configured), mark carts with items idle for *abandon after hours* as `Abandoned` (a returning
shopper revives them) and carts idle for *cart expiry days* as `Expired` (frozen), remind shoppers who agreed to a
cart reminder, tell shoppers waiting for an item that it is back, and read ERP's carrier shipments to tell shoppers about
delivery.

## Known limits

* One store per tenant; prices come from one price list read as company-currency prices (the
  selling engine converts them to a foreign store currency at the day's rate).
* Item variants are not modelled by `Item`: each variant is a store item of its own (see "Variants"), made
  by Generate Variants. A default territory is not set on customers (core customers have no territory).
* Reports count orders as they were placed: refunds are not netted from `web_sales` or `top_products`.
* A refund is booked in the company's currency only (a payment in another currency is refunded, then
  posted by hand), and an order must be invoiced before goods can be returned. A tax template with fixed
  (`Actual`) charges is left out of a partial credit note.
* Expired carts are kept (with their contact details) until deleted by staff.
