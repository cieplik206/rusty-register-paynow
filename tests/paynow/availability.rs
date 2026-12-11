//! When checkout offers Paynow: off by default, never without keys or with nothing enabled at
//! Paynow, one redirect or three methods, and a payment opened under the other setting kept.

use laravel::testing::prelude::*;
use rusty_register::payment::gateways;
use rusty_register_paynow::models::PaynowPayment;
use serde_json::json;

use crate::checkout::settled;
use crate::mock::{GENERAL, PAYNOW, PAYWALL};
use crate::support::{
    Shopper, disabled, evidence, nothing_enabled, notify, order_of, order_with, paynow_payment_of, product,
    sell_in_pln, separate, single, without_keys,
};

const CODES: [&str; 4] = ["paynow", "paynow_blik", "paynow_card", "paynow_transfer"];

async fn listed(app: &Application) -> laravel::Result<(Shopper<'_>, Vec<String>)> {
    sell_in_pln().await?;
    let product = product(app, "25.00").await?;
    let shopper = Shopper::new(app);
    let listed = shopper.prepare(&product).await?;

    Ok((shopper, listed))
}

async fn offers_nothing(app: &Application) -> laravel::Result<()> {
    let (shopper, listed) = listed(app).await?;
    assert!(listed.iter().all(|code| !CODES.contains(&code.as_str())), "{listed:?}");
    assert!(
        listed.contains(&"cashondelivery".to_owned()),
        "the core's methods stay: {listed:?}"
    );

    for code in CODES {
        shopper.choose(code).await.assert_status(403);
    }

    Ok(())
}

#[laravel::test(app = disabled)]
async fn an_installed_plugin_offers_nothing_until_enabled(app: Application) -> laravel::Result<()> {
    offers_nothing(&app).await
}

#[laravel::test(app = without_keys)]
async fn an_enabled_plugin_without_keys_offers_nothing(app: Application) -> laravel::Result<()> {
    offers_nothing(&app).await
}

#[laravel::test(app = nothing_enabled)]
async fn methods_paynow_does_not_enable_are_not_offered(app: Application) -> laravel::Result<()> {
    offers_nothing(&app).await
}

#[laravel::test(app = single)]
async fn one_redirect_lets_the_shopper_choose_on_the_paywall(app: Application) -> laravel::Result<()> {
    let (_, listed) = listed(&app).await?;
    assert!(listed.contains(&"paynow".to_owned()), "{listed:?}");
    assert!(!listed.iter().any(|code| code.starts_with("paynow_")), "{listed:?}");

    let product = product(&app, "25.00").await?;
    let (shopper, page, order, payment) = order_with(&app, &product, "paynow").await?;
    shopper.get(&page).await.assert_ok().assert_see("Paynow payment page");
    let paywall = shopper.pay(&page, json!({})).await?;
    paywall.assert_redirect_contains(PAYWALL);
    let paynow_id = paynow_payment_of(&paywall);
    assert_eq!(PAYNOW.payment(&paynow_id).method_id, None, "Paynow's own choice");

    PAYNOW.set_status(&paynow_id, "CONFIRMED");
    notify(&app, &paynow_id, GENERAL.1).await.assert_ok();
    settled(&order, &payment, &paynow_id).await?;
    evidence("single-redirect", &order, &payment).await?;

    Ok(())
}

/// An order placed with a core method, given the Paynow payment checkout opens for `method`.
async fn payment_opened_as(
    app: &Application,
    method: rusty_register_paynow::methods::Method,
) -> laravel::Result<(String, PaynowPayment)> {
    sell_in_pln().await?;
    let product = product(app, "25.00").await?;
    let shopper = Shopper::new(app);
    shopper.checkout_with(&product, "cashondelivery").await?;
    shopper.place_order().await?;
    let order = rusty_register::models::sales::Order::query()
        .order_by(rusty_register::models::sales::Order::id.desc())
        .first()
        .await?
        .unwrap();

    let gateway = gateways::find(method.code()).expect("the plugin registered the method");
    let page = gateway.checkout_redirect(&order).await?;
    let (_, payment) = order_of(&page).await?;

    Ok((page, payment))
}

#[laravel::test(app = single)]
async fn a_card_payment_opened_under_separate_methods_stays_payable(app: Application) -> laravel::Result<()> {
    let (page, payment) = payment_opened_as(&app, rusty_register_paynow::methods::Method::Card).await?;
    let shopper = Shopper::new(&app);
    shopper
        .get(&page)
        .await
        .assert_ok()
        .assert_see("data-paynow-method=\"paynow_card\"");

    let paywall = shopper.pay(&page, json!({})).await?;
    let paynow_id = paynow_payment_of(&paywall);
    assert_eq!(PAYNOW.payment(&paynow_id).method_id, Some(2002));
    PAYNOW.set_status(&paynow_id, "CONFIRMED");
    notify(&app, &paynow_id, GENERAL.1).await.assert_ok();
    assert!(PaynowPayment::find_or_fail(payment.id).await?.is_paid());

    Ok(())
}

#[laravel::test(app = separate)]
async fn a_redirect_payment_opened_under_one_method_stays_payable(app: Application) -> laravel::Result<()> {
    let (page, payment) = payment_opened_as(&app, rusty_register_paynow::methods::Method::Redirect).await?;
    let shopper = Shopper::new(&app);
    shopper
        .get(&page)
        .await
        .assert_ok()
        .assert_see("data-paynow-method=\"paynow\"");

    let paynow_id = paynow_payment_of(&shopper.pay(&page, json!({})).await?);
    PAYNOW.set_status(&paynow_id, "CONFIRMED");
    shopper
        .get(&format!("/paynow/return/{}", payment.reference))
        .await
        .assert_redirect_contains("/checkout/onepage/success");
    assert!(PaynowPayment::find_or_fail(payment.id).await?.is_paid());

    Ok(())
}

#[laravel::test(app = separate)]
async fn the_plugin_registers_its_methods_with_checkout(_app: Application) -> laravel::Result<()> {
    let mut codes: Vec<String> = gateways::all()
        .iter()
        .map(|gateway| gateway.code().to_owned())
        .collect();
    codes.sort();
    assert_eq!(codes, CODES);

    Ok(())
}
