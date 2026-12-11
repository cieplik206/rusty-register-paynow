//! The storefront the tests shop in: the core and this plugin only, a PLN channel, a simple product
//! created through the admin catalog, and a guest who checks out through the storefront's API.

use std::sync::Mutex;

use laravel::Application;
use laravel::db::{self, col};
use laravel::model::{create, update};
use laravel::testing::TestResponse;
use laravel::testing::prelude::*;
use rusty_register::http::auth;
use rusty_register::models::core::{Channel, Currency};
use rusty_register::models::product::Product;
use rusty_register::models::sales::{Order, OrderTransaction};
use rusty_register::models::user::Admin;
use rusty_register::support::routes;
use rusty_register_paynow::PaynowServiceProvider;
use rusty_register_paynow::models::{PaynowAttempt, PaynowPayment};
use serde_json::{Value, json};

use crate::mock::{BARE, BLIK, GENERAL, PAYNOW, PAYWALL};

/// The settings of a storefront paying through the local Paynow, with `envs` over them.
pub fn paynow_envs(envs: &[(&str, &str)]) -> Vec<(String, String)> {
    let url = PAYNOW.url.clone();
    let mut all: Vec<(String, String)> = vec![
        ("PAYNOW_ENABLED".into(), "true".into()),
        ("PAYNOW_SANDBOX".into(), "true".into()),
        ("PAYNOW_SEPARATE_METHODS".into(), "true".into()),
        ("PAYNOW_API_URL".into(), url),
        ("PAYNOW_PAYWALL_URL".into(), PAYWALL.into()),
        ("PAYNOW_API_KEY".into(), GENERAL.0.into()),
        ("PAYNOW_SIGNATURE_KEY".into(), GENERAL.1.into()),
        ("PAYNOW_BLIK_API_KEY".into(), BLIK.0.into()),
        ("PAYNOW_BLIK_SIGNATURE_KEY".into(), BLIK.1.into()),
    ];

    for (name, value) in envs {
        all.retain(|(existing, _)| existing != name);
        all.push(((*name).into(), (*value).into()));
    }

    all
}

fn storefront(envs: &[(&str, &str)]) -> Application {
    rusty_register::testing::configure()
        .with_providers(|providers| {
            providers.add(PaynowServiceProvider);
        })
        .with_envs(paynow_envs(envs))
        .create()
}

/// BLIK, card and pay-by-link as three methods.
pub fn separate() -> Application {
    storefront(&[])
}

/// One redirect to the paywall.
pub fn single() -> Application {
    storefront(&[("PAYNOW_SEPARATE_METHODS", "false")])
}

/// Installed, not enabled.
pub fn disabled() -> Application {
    storefront(&[("PAYNOW_ENABLED", "false")])
}

/// Enabled without any keys.
pub fn without_keys() -> Application {
    storefront(&[
        ("PAYNOW_API_KEY", ""),
        ("PAYNOW_SIGNATURE_KEY", ""),
        ("PAYNOW_BLIK_API_KEY", ""),
        ("PAYNOW_BLIK_SIGNATURE_KEY", ""),
    ])
}

/// A point of sale that has nothing enabled.
pub fn nothing_enabled() -> Application {
    storefront(&[
        ("PAYNOW_API_KEY", BARE.0),
        ("PAYNOW_SIGNATURE_KEY", BARE.1),
        ("PAYNOW_BLIK_API_KEY", ""),
    ])
}

/// The channel sells in PLN, the currency Paynow takes.
pub async fn sell_in_pln() -> laravel::Result<()> {
    let currency = match Currency::query().filter(Currency::code.eq("PLN")).first().await? {
        Some(currency) => currency,
        None => {
            create!(Currency {
                code: "PLN".to_owned(),
                name: "Polish Zloty".to_owned(),
                symbol: Some("zł".to_owned()),
                currency_position: None,
            })
            .await?
        }
    };

    let channel = Channel::query()
        .filter(Channel::code.eq("default"))
        .first()
        .await?
        .expect("the default channel");
    let channel_id = channel.id;
    let mut channel = channel;
    update!(channel {
        base_currency_id: currency.id
    })
    .await?;

    db::table("channel_currencies")
        .filter(col("channel_id").eq(channel_id))
        .delete()
        .await?;
    db::table("channel_currencies")
        .insert(
            db::Values::new()
                .set("channel_id", channel_id)
                .set("currency_id", currency.id),
        )
        .await?;

    Ok(())
}

/// A simple product, priced in the channel's currency, created and filled in by an admin through
/// the catalog's endpoints, with stock in the default inventory source.
pub async fn product(app: &Application, price: &str) -> laravel::Result<Product> {
    let admin = Admin::factory().create().await?;
    let session = json!({ auth::admin::SESSION_KEY: admin.id });
    let sku = format!("paynow-test-{}", laravel::str::uuid().simple());

    app.post(routes::url("admin.catalog.products.store", vec![])?)
        .with_session(session.clone())
        .header("accept", "application/json")
        .json(json!({ "type": "simple", "attribute_family_id": 1, "sku": sku }))
        .await
        .assert_successful();

    let product = Product::query()
        .filter(Product::sku.eq(sku.as_str()))
        .first()
        .await?
        .expect("the product is created");

    app.put(routes::url("admin.catalog.products.update", vec![product.id.into()])?)
        .with_session(session)
        .json(json!({
            "sku": sku,
            "url_key": sku,
            "name": "Paynow test product",
            "short_description": "A product for Paynow tests.",
            "description": "A product for Paynow tests.",
            "price": price,
            "weight": 1,
            "channel": "default",
            "locale": "en",
            "status": 1,
            "visible_individually": 1,
            "new": 0,
            "featured": 0,
            "guest_checkout": 1,
            "inventories": { "1": 100 },
        }))
        .await
        .assert_redirect();

    Ok(product)
}

/// A guest shopping in one browser session.
pub struct Shopper<'a> {
    app: &'a Application,
    session: Mutex<Option<String>>,
}

impl<'a> Shopper<'a> {
    pub fn new(app: &'a Application) -> Self {
        Self {
            app,
            session: Mutex::new(None),
        }
    }

    fn cookie_name(&self) -> String {
        self.app.config().session.cookie.clone()
    }

    fn keep(&self, response: TestResponse) -> TestResponse {
        if let Some(session) = response.cookie(&self.cookie_name()) {
            *self.session.lock().unwrap() = Some(session);
        }
        response
    }

    fn with_session(&self, request: laravel::testing::TestRequest) -> laravel::testing::TestRequest {
        match self.session.lock().unwrap().clone() {
            Some(session) => request.cookie(&self.cookie_name(), session),
            None => request,
        }
    }

    pub async fn get(&self, url: &str) -> TestResponse {
        let request = self.with_session(self.app.get(url));
        self.keep(request.await)
    }

    pub async fn post_json(&self, url: &str, body: Value) -> TestResponse {
        let request = self.with_session(self.app.post(url).header("accept", "application/json").json(body));
        self.keep(request.await)
    }

    pub async fn post_form(&self, url: &str, body: Value) -> TestResponse {
        let request = self.with_session(self.app.post(url).form(body));
        self.keep(request.await)
    }

    /// The product in the cart, the address, free shipping, and the payment method chosen. Returns
    /// the codes checkout listed.
    pub async fn checkout_with(&self, product: &Product, method: &str) -> laravel::Result<Vec<String>> {
        let listed = self.prepare(product).await?;

        self.choose(method).await.assert_ok();

        Ok(listed)
    }

    /// The cart up to the payment step; the methods checkout lists.
    pub async fn prepare(&self, product: &Product) -> laravel::Result<Vec<String>> {
        self.post_json(
            &routes::url("shop.api.checkout.cart.store", vec![])?,
            json!({ "product_id": product.id, "quantity": 1, "is_buy_now": 0 }),
        )
        .await
        .assert_ok();

        let address = json!({
            "first_name": "Jan",
            "last_name": "Testowy",
            "email": "shopper@example.test",
            "address": ["ul. Testowa 1"],
            "city": "Warszawa",
            "postcode": "00-001",
            "phone": "500600700",
            "country": "PL",
            "state": "MZ",
        });
        let mut billing = address.clone();
        billing["use_for_shipping"] = json!(true);

        self.post_json(
            &routes::url("shop.checkout.onepage.addresses.store", vec![])?,
            json!({ "billing": billing, "shipping": address }),
        )
        .await
        .assert_ok();

        let methods = self
            .post_json(
                &routes::url("shop.checkout.onepage.shipping_methods.store", vec![])?,
                json!({ "shipping_method": "free_free" }),
            )
            .await;
        methods.assert_ok();

        Ok(methods.json()["payment_methods"]
            .as_array()
            .map(|methods| {
                methods
                    .iter()
                    .filter_map(|method| method["method"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default())
    }

    pub async fn choose(&self, method: &str) -> TestResponse {
        let url = routes::url("shop.checkout.onepage.payment_methods.store", vec![]).unwrap();
        self.post_json(&url, json!({ "payment": { "method": method } })).await
    }

    /// Places the order; returns where checkout sends the shopper.
    pub async fn place_order(&self) -> laravel::Result<String> {
        let response = self
            .post_json(&routes::url("shop.checkout.onepage.orders.store", vec![])?, json!({}))
            .await;
        response.assert_ok();

        Ok(response.json()["data"]["redirect_url"]
            .as_str()
            .unwrap_or_default()
            .to_owned())
    }

    /// Submits the payment page's form as it stands, with the shopper's choice.
    pub async fn pay(&self, page_url: &str, choice: Value) -> laravel::Result<TestResponse> {
        let page = self.get(page_url).await;
        page.assert_ok();
        let html = page.text();
        let attempt = attribute_after(&html, "name=\"attempt\" value=\"").expect("the page offers an attempt");

        let mut form = json!({ "attempt": attempt });
        for (key, value) in choice.as_object().into_iter().flatten() {
            form[key] = value.clone();
        }

        Ok(self.post_form(page_url, form).await)
    }
}

/// The value of an attribute the html writes after `prefix`.
pub fn attribute_after(html: &str, prefix: &str) -> Option<String> {
    let start = html.find(prefix)? + prefix.len();
    let end = html[start..].find('"')? + start;
    Some(html[start..end].to_owned())
}

/// The order checkout placed for the payment page, and its Paynow payment.
pub async fn order_of(page_url: &str) -> laravel::Result<(Order, PaynowPayment)> {
    let reference = page_url.rsplit('/').next().unwrap_or_default();
    let payment = PaynowPayment::query()
        .filter(PaynowPayment::reference.eq(reference))
        .first()
        .await?
        .expect("checkout opened a Paynow payment");
    let order = Order::find_or_fail(u32::try_from(payment.order_id).unwrap()).await?;

    Ok((order, payment))
}

pub async fn attempts_of(payment: &PaynowPayment) -> laravel::Result<Vec<PaynowAttempt>> {
    PaynowAttempt::query()
        .filter(PaynowAttempt::payment_id.eq(payment.id))
        .order_by(PaynowAttempt::number)
        .get()
        .await
}

pub async fn transactions_of(order: &Order) -> laravel::Result<Vec<OrderTransaction>> {
    OrderTransaction::query()
        .filter(OrderTransaction::order_id.eq(order.id))
        .get()
        .await
}

/// Paynow's notification, signed with `key`, delivered to the storefront.
pub async fn notify(app: &Application, payment_id: &str, key: &str) -> TestResponse {
    let (body, signature) = PAYNOW.notification(payment_id, key);

    notify_raw(app, body, &signature).await
}

pub async fn notify_raw(app: &Application, body: String, signature: &str) -> TestResponse {
    app.post("/paynow/notifications")
        .header("content-type", "application/json")
        .header("signature", signature)
        .body(body)
        .await
}

/// The money evidence of a settled order, printed for the report.
pub async fn evidence(scenario: &str, order: &Order, payment: &PaynowPayment) -> laravel::Result<()> {
    let order = Order::find_or_fail(order.id).await?;
    let payment = PaynowPayment::find_or_fail(payment.id).await?;
    let attempt = match payment.paid_attempt_id {
        Some(id) => PaynowAttempt::find(id).await?,
        None => None,
    };
    let transactions = transactions_of(&order).await?;

    println!(
        "EVIDENCE scenario={scenario} order=#{} order_id={} amount={} grosze ({} {}) payment_state={} attempt={} external_id={} paynow_payment_id={} transaction_ids={:?} order_status={}",
        order.increment_id,
        order.id,
        payment.amount,
        order.grand_total.map(|total| total.to_string()).unwrap_or_default(),
        payment.currency,
        payment.state,
        attempt.as_ref().map(|attempt| attempt.number).unwrap_or_default(),
        attempt
            .as_ref()
            .map(|attempt| attempt.external_id.clone())
            .unwrap_or_default(),
        attempt
            .and_then(|attempt| attempt.operator_payment_id)
            .unwrap_or_default(),
        transactions
            .iter()
            .map(|transaction| transaction.transaction_id.clone())
            .collect::<Vec<_>>(),
        order.status.unwrap_or_default(),
    );

    Ok(())
}

/// A guest's order placed with the method; the payment page checkout sent them to.
pub async fn order_with<'a>(
    app: &'a Application,
    product: &Product,
    method: &str,
) -> laravel::Result<(Shopper<'a>, String, Order, PaynowPayment)> {
    let shopper = Shopper::new(app);
    shopper.checkout_with(product, method).await?;
    let page = shopper.place_order().await?;
    let (order, payment) = order_of(&page).await?;

    Ok((shopper, page, order, payment))
}

/// The Paynow payment an attempt's form submission opened.
pub fn paynow_payment_of(response: &TestResponse) -> String {
    response
        .header("location")
        .unwrap_or_default()
        .trim_start_matches(crate::mock::PAYWALL)
        .to_owned()
}
