//! The installed plugin in the host: off by default, then a simple product bought through the
//! storefront's checkout and Paynow's paywall, on the host's migrated PostgreSQL database.

#[path = "../../tests/paynow/mock.rs"]
#[allow(dead_code)]
mod mock;
#[path = "../../tests/paynow/support.rs"]
#[allow(dead_code)]
mod support;

use laravel::testing::prelude::*;
use rusty_register::models::sales::Order;
use rusty_register_paynow::models::PaynowPayment;
use serde_json::json;

use mock::{GENERAL, PAYNOW, PAYWALL};
use support::{Shopper, order_with, paynow_envs, paynow_payment_of, product, sell_in_pln};

fn host(envs: Vec<(String, String)>) -> Application {
    let database = std::env::var("TEST_DATABASE_URL").ok();

    host::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs(database.iter().map(|url| ("DATABASE_URL", url.as_str())))
        .with_envs([
            ("APP_ENV", "testing"),
            ("BCRYPT_ROUNDS", "4"),
            ("BROADCAST_CONNECTION", "discard"),
            ("CACHE_STORE", "memory"),
            ("FEATURE_STORE", "memory"),
            ("MAIL_MAILER", "log"),
            ("OTEL_SDK_DISABLED", "true"),
            ("QUEUE_CONNECTION", "sync"),
            ("SEARCH_ENGINE", "database"),
            ("SESSION_DRIVER", "memory"),
            ("SMS_SENDER", "log"),
            ("WORKFLOW_STORE", "memory"),
        ])
        .with_envs(envs)
        .refresh_database()
        .seed_once(rusty_register::seeders::bagisto)
        .create()
}

/// The host as installed: no `PAYNOW_*` settings at all.
fn installed() -> Application {
    host(Vec::new())
}

/// Enabled as one redirect, with keys.
fn enabled() -> Application {
    host(paynow_envs(&[("PAYNOW_SEPARATE_METHODS", "false")]))
}

#[laravel::test(app = installed)]
async fn the_installed_plugin_stays_out_of_checkout_until_enabled(app: Application) -> laravel::Result<()> {
    app.assert_database_count("paynow_payments", 0).await;
    sell_in_pln().await?;
    let product = product(&app, "19.99").await?;
    let shopper = Shopper::new(&app);

    let listed = shopper.prepare(&product).await?;
    assert!(!listed.iter().any(|code| code.starts_with("paynow")), "{listed:?}");
    shopper.choose("paynow").await.assert_status(403);

    shopper.choose("cashondelivery").await.assert_ok();
    let next = shopper.place_order().await?;
    assert!(next.contains("/checkout/onepage/success"), "{next}");
    let order = Order::query().first().await?.expect("the order is placed");
    println!("EVIDENCE scenario=host-disabled order=#{} status={}", order.increment_id, order.status.unwrap_or_default());

    Ok(())
}

#[laravel::test(app = enabled)]
async fn a_simple_product_is_bought_with_paynow(app: Application) -> laravel::Result<()> {
    sell_in_pln().await?;
    let product = product(&app, "19.99").await?;

    let (shopper, page, order, payment) = order_with(&app, &product, "paynow").await?;
    let paywall = shopper.pay(&page, json!({})).await?;
    paywall.assert_redirect_contains(PAYWALL);
    let paynow_id = paynow_payment_of(&paywall);
    assert_eq!(PAYNOW.payment(&paynow_id).amount, 1999);

    PAYNOW.set_status(&paynow_id, "CONFIRMED");
    support::notify(&app, &paynow_id, GENERAL.1).await.assert_ok();
    shopper
        .get(&format!("/paynow/return/{}", payment.reference))
        .await
        .assert_redirect_contains("/checkout/onepage/success");

    assert!(PaynowPayment::find_or_fail(payment.id).await?.is_paid());
    assert_eq!(Order::find_or_fail(order.id).await?.status.as_deref(), Some(Order::STATUS_PROCESSING));
    support::evidence("host-purchase", &order, &payment).await?;

    Ok(())
}
