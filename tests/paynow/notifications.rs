//! Notifications that must leave the order as it is: a bad signature, a payment of another
//! attempt, an unknown reference, a return from the paywall without a confirmed payment.

use laravel::testing::prelude::*;
use rusty_register::models::sales::Order;
use rusty_register_paynow::client::sign;
use rusty_register_paynow::models::{PaynowAttempt, PaynowNotification, PaynowPayment};
use serde_json::json;

use crate::checkout::settled;
use crate::mock::{GENERAL, PAYNOW};
use crate::support::{
    attempts_of, notify, notify_raw, order_with, paynow_payment_of, product, sell_in_pln, separate, transactions_of,
};

#[laravel::test(app = separate)]
async fn forged_or_misdirected_notifications_settle_nothing(app: Application) -> laravel::Result<()> {
    sell_in_pln().await?;
    let product = product(&app, "30.00").await?;
    let (shopper_a, page_a, order_a, payment_a) = order_with(&app, &product, "paynow_card").await?;
    let (shopper_b, page_b, order_b, payment_b) = order_with(&app, &product, "paynow_card").await?;
    let paynow_a = paynow_payment_of(&shopper_a.pay(&page_a, json!({})).await?);
    let paynow_b = paynow_payment_of(&shopper_b.pay(&page_b, json!({})).await?);
    PAYNOW.set_status(&paynow_b, "CONFIRMED");
    let external_a = attempts_of(&payment_a).await?.remove(0).external_id;

    // A bad signature.
    let (body, _) = PAYNOW.notification(&paynow_b, GENERAL.1);
    notify_raw(&app, body.clone(), &sign("not-the-key", body.as_bytes()))
        .await
        .assert_status(401);
    notify_raw(&app, body, "").await.assert_status(401);

    // Order B's confirmed payment, reported for order A's attempt.
    let crossed = json!({ "paymentId": paynow_b, "externalId": external_a, "status": "CONFIRMED", "modifiedAt": "2026-12-10T10:00:00" }).to_string();
    let signature = sign(GENERAL.1, crossed.as_bytes());
    notify_raw(&app, crossed, &signature).await.assert_ok();

    // A reference no order has.
    let stranger = json!({ "paymentId": "ABCD-123-456-789", "externalId": "999999-unknown-1", "status": "CONFIRMED", "modifiedAt": "2026-12-10T10:00:00" }).to_string();
    let signature = sign(GENERAL.1, stranger.as_bytes());
    notify_raw(&app, stranger, &signature).await.assert_ok();

    // The shopper of A comes back from the paywall with a made-up confirmation.
    shopper_a
        .get(&format!(
            "/paynow/return/{}?status=CONFIRMED&paymentId={paynow_b}",
            payment_a.reference
        ))
        .await
        .assert_ok()
        .assert_see("data-paynow-waiting");

    for (order, payment) in [(&order_a, &payment_a), (&order_b, &payment_b)] {
        assert!(!PaynowPayment::find_or_fail(payment.id).await?.is_paid());
        assert_eq!(
            Order::find_or_fail(order.id).await?.status.as_deref(),
            Some(Order::STATUS_PENDING_PAYMENT)
        );
        assert!(transactions_of(order).await?.is_empty());
    }
    let outcomes: Vec<String> = PaynowNotification::query()
        .get()
        .await?
        .into_iter()
        .map(|notification| notification.outcome)
        .collect();
    assert_eq!(outcomes, ["ignored_mismatch", "ignored_unknown"]);

    // Order B's own notification still settles B, and only B.
    notify(&app, &paynow_b, GENERAL.1).await.assert_ok();
    settled(&order_b, &payment_b, &paynow_b).await?;
    assert!(!PaynowPayment::find_or_fail(payment_a.id).await?.is_paid());
    assert!(
        PaynowAttempt::query()
            .filter(PaynowAttempt::operator_payment_id.eq(paynow_a.as_str()))
            .first()
            .await?
            .is_some()
    );

    Ok(())
}

#[laravel::test(app = separate)]
async fn a_payment_retried_on_paynows_status_page_settles_the_order(app: Application) -> laravel::Result<()> {
    sell_in_pln().await?;
    let product = product(&app, "30.00").await?;
    let (shopper, page, order, payment) = order_with(&app, &product, "paynow_transfer").await?;
    let first = paynow_payment_of(&shopper.pay(&page, json!({ "method_id": 1000 })).await?);
    PAYNOW.set_status(&first, "REJECTED");
    notify(&app, &first, GENERAL.1).await.assert_ok();

    let recovered = PAYNOW.recover(&first);
    notify(&app, &first, GENERAL.1).await.assert_ok();
    PAYNOW.set_status(&recovered.id, "CONFIRMED");
    notify(&app, &recovered.id, GENERAL.1).await.assert_ok();

    let attempts = attempts_of(&payment).await?;
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[1].recovered_from_id, Some(attempts[0].id));
    assert_eq!(attempts[1].external_id, attempts[0].external_id);
    settled(&order, &payment, &recovered.id).await?;

    Ok(())
}
