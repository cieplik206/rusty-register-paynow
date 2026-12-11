//! A double click, an answer lost on the way back, and confirmations delivered again and at once:
//! one Paynow payment per attempt, one settlement per order.

use laravel::testing::prelude::*;
use rusty_register_paynow::models::{AttemptStatus, PaynowNotification, PaynowPayment};
use serde_json::json;

use crate::checkout::settled;
use crate::mock::{GENERAL, PAYNOW, PAYWALL};
use crate::support::{
    attempts_of, attribute_after, evidence, notify, order_with, paynow_payment_of, product, sell_in_pln, separate,
};

#[laravel::test(app = separate)]
async fn a_double_click_opens_one_payment(app: Application) -> laravel::Result<()> {
    sell_in_pln().await?;
    let product = product(&app, "77.70").await?;
    let (shopper, page, order, payment) = order_with(&app, &product, "paynow_card").await?;

    let form = shopper.get(&page).await;
    let attempt = attribute_after(&form.text(), "name=\"attempt\" value=\"").unwrap();
    let submit = || shopper.post_form(&page, json!({ "attempt": attempt, "method_id": 2002 }));
    let (first, second) = tokio::join!(submit(), submit());

    assert_eq!(
        PAYNOW.payments_of(&payment.reference).len(),
        1,
        "Paynow holds one payment"
    );
    assert_eq!(attempts_of(&payment).await?.len(), 1);
    for response in [&first, &second] {
        let location = response.header("location").unwrap_or_default();
        assert!(
            location.starts_with(PAYWALL) || location.contains("/paynow/return/"),
            "{location}"
        );
    }

    let paynow_id = PAYNOW.payments_of(&payment.reference)[0].id.clone();
    PAYNOW.set_status(&paynow_id, "CONFIRMED");
    notify(&app, &paynow_id, GENERAL.1).await.assert_ok();
    settled(&order, &payment, &paynow_id).await?;
    evidence("double-click", &order, &payment).await?;

    Ok(())
}

#[laravel::test(app = separate)]
async fn a_lost_answer_is_sent_again_under_the_same_attempt(app: Application) -> laravel::Result<()> {
    sell_in_pln().await?;
    let product = product(&app, "15.00").await?;
    let (shopper, page, order, payment) = order_with(&app, &product, "paynow_transfer").await?;

    PAYNOW.lose_next_answer(&format!("{}-1", payment.reference));
    shopper
        .pay(&page, json!({ "method_id": 1000 }))
        .await?
        .assert_redirect_contains("/paynow/pay/");

    let attempt = attempts_of(&payment).await?.remove(0);
    assert_eq!(attempt.state(), AttemptStatus::Uncertain);
    shopper
        .get(&page)
        .await
        .assert_see("you will not be charged twice")
        .assert_see("name=\"attempt\" value=\"1\"");

    let paywall = shopper.pay(&page, json!({ "method_id": 1000 })).await?;
    paywall.assert_redirect_contains(PAYWALL);

    let sent: Vec<_> = PAYNOW
        .requests()
        .into_iter()
        .filter(|request| request.body.contains(&attempt.external_id))
        .collect();
    assert_eq!(sent.len(), 2);
    assert!(
        sent.iter()
            .all(|request| request.idempotency_key == attempt.idempotency_key),
        "the same attempt, the same key"
    );
    assert_eq!(PAYNOW.payments_of(&payment.reference).len(), 1);
    assert_eq!(attempts_of(&payment).await?.len(), 1);

    let paynow_id = paynow_payment_of(&paywall);
    PAYNOW.set_status(&paynow_id, "CONFIRMED");
    shopper
        .get(&format!("/paynow/return/{}", payment.reference))
        .await
        .assert_redirect_contains("/checkout/onepage/success");
    settled(&order, &payment, &paynow_id).await?;
    evidence("lost-answer", &order, &payment).await?;

    Ok(())
}

#[laravel::test(app = separate)]
async fn a_lost_answer_is_settled_by_the_notification_alone(app: Application) -> laravel::Result<()> {
    sell_in_pln().await?;
    let product = product(&app, "15.00").await?;
    let (shopper, page, order, payment) = order_with(&app, &product, "paynow_card").await?;

    PAYNOW.lose_next_answer(&format!("{}-1", payment.reference));
    shopper.pay(&page, json!({})).await?;
    let paynow_id = PAYNOW.payments_of(&payment.reference)[0].id.clone();

    PAYNOW.set_status(&paynow_id, "CONFIRMED");
    notify(&app, &paynow_id, GENERAL.1).await.assert_ok();

    let attempt = attempts_of(&payment).await?.remove(0);
    assert_eq!(
        attempt.operator_payment_id.as_deref(),
        Some(paynow_id.as_str()),
        "the notification binds the payment"
    );
    settled(&order, &payment, &paynow_id).await?;

    Ok(())
}

#[laravel::test(app = separate)]
async fn repeated_and_concurrent_confirmations_settle_once(app: Application) -> laravel::Result<()> {
    sell_in_pln().await?;
    let product = product(&app, "10.01").await?;
    let (shopper, page, order, payment) = order_with(&app, &product, "paynow_card").await?;
    let paynow_id = paynow_payment_of(&shopper.pay(&page, json!({})).await?);
    PAYNOW.set_status(&paynow_id, "CONFIRMED");

    let return_url = format!("/paynow/return/{}", payment.reference);
    let (first, second, third) = tokio::join!(
        notify(&app, &paynow_id, GENERAL.1),
        notify(&app, &paynow_id, GENERAL.1),
        shopper.get(&return_url),
    );
    first.assert_ok();
    second.assert_ok();
    third.assert_redirect_contains("/checkout/onepage/success");
    notify(&app, &paynow_id, GENERAL.1).await.assert_ok();

    // A late PENDING does not take the confirmation back.
    PAYNOW.set_status(&paynow_id, "PENDING");
    notify(&app, &paynow_id, GENERAL.1).await.assert_ok();

    settled(&order, &payment, &paynow_id).await?;
    assert_eq!(attempts_of(&payment).await?[0].state(), AttemptStatus::Confirmed);
    assert_eq!(
        rusty_register::models::sales::Invoice::query()
            .filter(rusty_register::models::sales::Invoice::order_id.eq(order.id))
            .get()
            .await?
            .len(),
        1
    );
    assert_eq!(
        PaynowNotification::query()
            .filter(PaynowNotification::order_id.eq(payment.order_id))
            .get()
            .await?
            .len(),
        4
    );
    assert!(PaynowPayment::find_or_fail(payment.id).await?.is_paid());
    evidence("repeated-callbacks", &order, &payment).await?;

    Ok(())
}
