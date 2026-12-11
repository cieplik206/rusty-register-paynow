# rusty-register-paynow

Paynow (mBank) payments for [Rusty Register](https://github.com/cieplik206/rusty-register) shops on Laravel for Rust and PostgreSQL.

The plugin has its own migrations, configuration, views, translations (Polish and English), queue job, and tests. It is **off by default**.

## Two ways to pay

| `PAYNOW_SEPARATE_METHODS` | Checkout lists | Where the shopper pays |
|---|---|---|
| `false` (default) | `paynow` | Paynow's paywall, where the shopper chooses BLIK, card or bank. |
| `true` | `paynow_blik` | BLIK Level 0. The shopper types the 6-digit code in the shop and confirms in the bank app. |
| | `paynow_card` | Paynow's card form. Card data never reaches the shop. |
| | `paynow_transfer` | The shopper chooses a bank in the shop, then pays on Paynow. |

Each method is shown only when all of these hold:

- the plugin is enabled and has the keys of the method's point of sale;
- the cart is in PLN and totals at least 1.00;
- for the three separate methods, Paynow currently enables something to pay with. This is asked afresh from `GET /v3/payments/paymentmethods`. If Paynow can't be reached, the method is not offered.

The server checks the bank or method the shopper chose against Paynow's current list. The payment page also shows Paynow's data processing notices, as White Label payments require.

## Installing

1. Add the crate next to the core:

   ```toml
   [dependencies]
   rusty-register = "0.1"
   rusty-register-paynow = "0.1"
   ```

   Use a core version compatible with the plugin's (`0.1.x`) and run `cargo generate-lockfile` for a new app or `cargo check` to update an existing lockfile.

2. Register the provider after the core's in `src/app.rs`:

   ```rust
   .with_providers(|providers| {
       providers.add(rusty_register::RustyRegisterServiceProvider);
       providers.add(rusty_register_paynow::PaynowServiceProvider);
   })
   ```

3. Migrate. This creates `paynow_payments`, `paynow_attempts` and `paynow_notifications`:

   ```bash
   cargo run --locked -- migrate
   ```

4. Configure the plugin from [`examples/paynow.env.example`](examples/paynow.env.example). Every value in that file is fictitious. Keep real keys in the shop's environment, never in Git.

5. In the Paynow merchant panel, set the notification URL to `https://<shop>/paynow/notifications` for **both** points of sale (the shop's and the BLIK White Label one).

6. Run a queue worker (`queue:work`). It confirms BLIK payments that the shopper approved in the bank app after closing the page.

`tools/install-check.sh` repeats this whole sequence in an empty directory, outside this repository. It uses a minimal host (`host/`: the core and this plugin only), publishes the core's views, migrates an empty database, and runs the host's tests:

```bash
DATABASE_URL=postgres://postgres:postgres@127.0.0.1:5432/paynow_host \
TEST_DATABASE_URL=postgres://postgres:postgres@127.0.0.1:5432/paynow_host_testing \
PLUGIN_GIT=https://github.com/cieplik206/rusty-register-paynow.git PLUGIN_REV=$(git rev-parse HEAD) \
tools/install-check.sh
```

The host's tests check two things: that checkout leaves Paynow out until it is enabled, and that a simple product can be bought through the storefront and the (local) paywall.

## Routes

| Route | What it does |
|---|---|
| `GET /paynow/pay/{reference}` | The payment page: BLIK code, bank list, card or redirect button, and the notices. |
| `POST /paynow/pay/{reference}` | Starts an attempt or resends the open one. Throttled to 12 a minute. |
| `GET /paynow/return/{reference}` | The shopper's return. It reads the status from Paynow's API; query parameters are never trusted. |
| `POST /paynow/notifications` | Paynow's signed notifications. No CSRF. |

The `reference` is `{order id}-{uuid}`, and the uuid makes it unguessable.

## How a payment is kept

There are three separate states:

- **The order's status** (the core's):
  - `pending_payment` while the shopper pays;
  - `processing` once the order is paid.
- **The payment's state:** `awaiting` or `paid`. There is one payment per order, enforced by a unique `order_id`.
- **Each attempt's status:**
  - the plugin's own statuses while a request is out: `sending`, `uncertain`, `refused`, `failed`;
  - after that, Paynow's statuses: `new`, `pending`, `confirmed`, `rejected`, `error`, `expired`, `abandoned`.

The amount is stored in grosze (`bigint`). It is converted exactly from the order's decimal total.

- **An attempt** has its own `Idempotency-Key` and `externalId` (`{reference}-{number}`).
- **Retrying** after a lost or ambiguous answer (timeout, 5xx, 409, 429) sends *the same attempt* again under the same key, so Paynow cannot create a second payment.
- **A new attempt** has its own identity. A shopper starts one deliberately: a new BLIK code, or paying again after a rejection or expiry.
- **A double click** submits the same page twice and gets the first attempt's outcome, because each form carries the number of the attempt it offers.
- **Late events for an older attempt** stay bound to it by Paynow's `paymentId`.
- **A recovered payment** stays linked too. When the shopper retries on Paynow's status page, Paynow opens a new `paymentId` under the same `externalId`. That payment joins the attempt as a recovery attempt (`recovered_from_id`).
- **Settling** happens once, under row locks on the payment and the order:
  - invoice the remaining quantity;
  - record one `order_transactions` row (`transaction_id` = Paynow's `paymentId`, `type` = `paynow`);
  - move the order to `processing`;
  - add a comment.
- **Unusual confirmations** are commented on, for a refund in Paynow's panel. This covers a second confirmed attempt of a paid order, and a confirmed payment of a canceled order.
- **Status changes** move only forward, and a confirmation is never taken back.
- **Notifications:**
  - the signature (HMAC-SHA256 of the raw body) is checked against both points of sale;
  - a notification counts only for a payment opened under the point of sale whose key signed it, so the shop's key cannot confirm a BLIK payment and the BLIK key cannot confirm a card;
  - a bad signature gets 401, the wrong point of sale gets 403;
  - notifications that are unknown or name another attempt's payment are stored and ignored.
- **Returning** from the paywall settles nothing by itself. The return reads the status from Paynow's API.
- **The BLIK job** (`CheckBlikPayment`) asks for the status of *its own attempt's* `paymentId` every `PAYNOW_BLIK_POLL_EVERY` seconds, for `PAYNOW_BLIK_POLL_FOR` seconds. A job holding a stale `paymentId` changes nothing.
- **Mode changes** don't affect stored payments. A payment keeps the method it was opened with, so it stays payable and settleable after the variant changes.

### What is never stored or logged

- **BLIK code:** it lives only in the request that sends it, and is never stored, flashed or logged.
- **Card data:** it never reaches the shop.
- **Keys:** they are never logged. `Credentials`' `Debug` redacts them.
- **Logs** carry only the order id, attempt id, `externalId`, Paynow's `paymentId` and status, so an attempt can be tied to its order.

## Operator protocol (Paynow API v3)

- `POST /v3/payments` sends the amount in grosze, `PLN`, and `externalId`, `description`, `buyer` (email, name, locale), `continueUrl`, `paymentMethodId`, `authorizationCode` (BLIK) and optionally `validityTime`.
- `GET /v3/payments/{paymentId}/status`, `GET /v3/payments/paymentmethods` and `GET /v3/payments/dataprocessing/notices`.
- Requests carry `Api-Key`, `Idempotency-Key` and `Signature`. The signature is Base64 HMAC-SHA256 of `{"headers":{"Api-Key":…,"Idempotency-Key":…},"parameters":{},"body":"<body>"}`.
- The unit tests check the signatures against the vectors in Paynow's documentation.

## Sandbox

With `PAYNOW_SANDBOX=true` (the default), the plugin talks to `api.sandbox.paynow.pl` and expects redirects to `paywall.sandbox.paynow.pl`. Use the sandbox keys from the Paynow sandbox panel. Paynow's documented sandbox BLIK codes:

| Code | Result |
|---|---|
| `111111` | Confirmed |
| `222222` | Stays pending |
| `333333` | Invalid |
| `333334` | Expired |
| `333335` | Already used |

The card `4444 4444 4444 4000` with CVC `111` is a sandbox test card. Never use real cards or accounts for tests.

## Tests

```bash
TEST_DATABASE_URL=postgres://postgres:postgres@127.0.0.1:5432/paynow_testing cargo test --locked
```

Every test runs through the real provider on PostgreSQL. Paynow is played by a local HTTP server in `tests/paynow/mock.rs`, so no request leaves the machine. The mock:

- checks each request's `Api-Key` and `Signature`;
- replays answers per idempotency key;
- answers the documented sandbox BLIK codes;
- lets a test confirm, reject, expire or recover a payment, or lose an answer.

| Module | Covers |
|---|---|
| `checkout` | BLIK, card and transfer orders, each paid through checkout. |
| `blik` | Invalid, refused and expired codes; retries; the worker with the browser closed; stale jobs; separate signing keys. |
| `retries` | Double click, a lost answer, repeated and concurrent confirmations. |
| `notifications` | Bad signature, crossed payment, unknown reference, return without payment, a payment recovered on Paynow's status page. |
| `availability` | Disabled plugin, missing keys, nothing enabled, the single redirect, and payments opened under the other mode. |

### CI

CI runs `cargo fmt`, Clippy, the tests above against a PostgreSQL service, and `cargo package --list`. A second job runs `tools/install-check.sh` with the plugin pinned to the commit under test. No secrets are needed.

Lines starting with `EVIDENCE` (shown with `-- --nocapture`) print, for each money scenario, the order number, amount, attempt, `externalId`, Paynow `paymentId`, transaction id and final order status.

## License

MIT
