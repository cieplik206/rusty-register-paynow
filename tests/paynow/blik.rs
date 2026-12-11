//! BLIK Level 0: the code typed in the shop, refused, expired or confirmed in the bank app,
//! retried as a new attempt, and the worker that settles the order with the browser closed.

use laravel::queue;
use laravel::testing::prelude::*;
use rusty_register_paynow::jobs::CheckBlikPayment;
use rusty_register_paynow::models::{AttemptStatus, PaynowAttempt, PaynowNotification, PaynowPayment};
use serde_json::json;

use crate::checkout::settled;
use crate::mock::{BLIK, GENERAL, PAYNOW};
use crate::support::{attempts_of, evidence, notify, order_with, product, sell_in_pln, separate, transactions_of};

fn job(attempt: &PaynowAttempt, until: i64) -> CheckBlikPayment {
    CheckBlikPayment {
        attempt_id: attempt.id,
        operator_payment_id: attempt.operator_payment_id.clone().expect("Paynow opened a payment"),
        until,
    }
}

fn later() -> i64 {
    laravel::now().timestamp().as_second() + 600
}

#[laravel::test(app = separate)]
async fn refused_codes_start_new_attempts_and_the_worker_settles_with_the_browser_closed(
    app: Application,
) -> laravel::Result<()> {
    let jobs = queue::fake();
    sell_in_pln().await?;
    let product = product(&app, "49.99").await?;
    let (shopper, page, order, payment) = order_with(&app, &product, "paynow_blik").await?;

    // Not six digits: refused in the shop, nothing goes to Paynow.
    shopper
        .pay(&page, json!({ "blik_code": "12a45" }))
        .await?
        .assert_redirect_contains("/paynow/pay/");
    assert!(attempts_of(&payment).await?.is_empty());
    shopper.get(&page).await.assert_see("BLIK code was not accepted");

    // Paynow refuses an invalid, then an expired code: each is an attempt of its own.
    shopper
        .pay(&page, json!({ "blik_code": "333333" }))
        .await?
        .assert_redirect_contains("/paynow/pay/");
    shopper
        .pay(&page, json!({ "blik_code": "333334" }))
        .await?
        .assert_redirect_contains("/paynow/pay/");
    let attempts = attempts_of(&payment).await?;
    assert_eq!(
        attempts.iter().map(|attempt| attempt.state()).collect::<Vec<_>>(),
        [AttemptStatus::Refused, AttemptStatus::Refused]
    );
    assert_ne!(attempts[0].idempotency_key, attempts[1].idempotency_key);
    assert_ne!(attempts[0].external_id, attempts[1].external_id);

    // A good code waits for the bank app; the shopper closes the page.
    shopper
        .pay(&page, json!({ "blik_code": "111111" }))
        .await?
        .assert_redirect_contains("/paynow/return/");
    let attempt = attempts_of(&payment).await?.remove(2);
    assert_eq!(attempt.state(), AttemptStatus::Pending);
    jobs.assert_pushed_where::<CheckBlikPayment>(|queued| queued.attempt_id == attempt.id);

    app.job(job(&attempt, later()))
        .await
        .assert_released_after(10.seconds());
    assert!(!PaynowPayment::find_or_fail(payment.id).await?.is_paid());

    PAYNOW.set_status(attempt.operator_payment_id.as_deref().unwrap(), "CONFIRMED");
    app.job(job(&attempt, later())).await.assert_succeeded();

    settled(&order, &payment, attempt.operator_payment_id.as_deref().unwrap()).await?;
    assert_eq!(
        PaynowPayment::find_or_fail(payment.id).await?.paid_attempt_id,
        Some(attempt.id)
    );
    let blik_requests = PAYNOW
        .requests()
        .into_iter()
        .filter(|request| request.body.contains(&payment.reference) && request.api_key == BLIK.0)
        .count();
    assert_eq!(blik_requests, 3, "three codes, three payment requests");
    assert!(
        !PaynowAttempt::query()
            .get()
            .await?
            .iter()
            .any(|attempt| format!("{attempt:?}").contains("111111")),
        "the code is not stored"
    );
    evidence("blik-worker", &order, &payment).await?;

    Ok(())
}

#[laravel::test(app = separate)]
async fn a_rejected_payment_is_retried_and_a_job_of_the_old_payment_settles_nothing(
    app: Application,
) -> laravel::Result<()> {
    let _jobs = queue::fake();
    sell_in_pln().await?;
    let product = product(&app, "20.00").await?;
    let (shopper, page, order, payment) = order_with(&app, &product, "paynow_blik").await?;

    shopper.pay(&page, json!({ "blik_code": "111111" })).await?;
    let first = attempts_of(&payment).await?.remove(0);
    let first_payment = first.operator_payment_id.clone().unwrap();

    // The shopper declines in the bank app.
    PAYNOW.set_status(&first_payment, "REJECTED");
    app.job(job(&first, later())).await.assert_succeeded();
    assert_eq!(
        PaynowAttempt::find_or_fail(first.id).await?.state(),
        AttemptStatus::Rejected
    );
    shopper
        .get(&page)
        .await
        .assert_ok()
        .assert_see("name=\"attempt\" value=\"2\"");

    // A new code is a new attempt, with its own identity.
    shopper
        .pay(&page, json!({ "blik_code": "111111" }))
        .await?
        .assert_redirect_contains("/paynow/return/");
    let second = attempts_of(&payment).await?.remove(1);
    let second_payment = second.operator_payment_id.clone().unwrap();
    assert_ne!(first_payment, second_payment);

    // A job carrying the old payment cannot touch the new attempt, even when the old payment is
    // reported confirmed.
    PAYNOW.set_status(&first_payment, "CONFIRMED");
    let stale = CheckBlikPayment {
        attempt_id: second.id,
        operator_payment_id: first_payment.clone(),
        until: later(),
    };
    app.job(stale).await.assert_succeeded();
    assert_eq!(
        PaynowAttempt::find_or_fail(second.id).await?.state(),
        AttemptStatus::Pending
    );
    assert!(!PaynowPayment::find_or_fail(payment.id).await?.is_paid());

    PAYNOW.set_status(&first_payment, "REJECTED");
    PAYNOW.set_status(&second_payment, "CONFIRMED");
    app.job(job(&second, later())).await.assert_succeeded();
    settled(&order, &payment, &second_payment).await?;

    // Later news of the first payment stays with the first attempt and pays nothing twice.
    PAYNOW.set_status(&first_payment, "CONFIRMED");
    notify(&app, &first_payment, BLIK.1).await.assert_ok();
    assert_eq!(
        PaynowAttempt::find_or_fail(first.id).await?.state(),
        AttemptStatus::Confirmed
    );
    assert_eq!(
        PaynowPayment::find_or_fail(payment.id).await?.paid_attempt_id,
        Some(second.id)
    );
    assert_eq!(transactions_of(&order).await?.len(), 1);
    app.assert_database_has("order_comments", json!({ "order_id": order.id, "comment": format!("Paynow confirmed another payment {first_payment} of an order already paid; refund it in the Paynow panel.") })).await;
    evidence("blik-retry", &order, &payment).await?;

    Ok(())
}

#[laravel::test(app = separate)]
async fn an_expired_payment_stops_the_worker_and_the_window_closes(app: Application) -> laravel::Result<()> {
    let _jobs = queue::fake();
    sell_in_pln().await?;
    let product = product(&app, "20.00").await?;
    let (shopper, page, _order, payment) = order_with(&app, &product, "paynow_blik").await?;

    shopper.pay(&page, json!({ "blik_code": "111111" })).await?;
    let attempt = attempts_of(&payment).await?.remove(0);

    let past = laravel::now().timestamp().as_second() - 1;
    app.job(job(&attempt, past)).await.assert_succeeded();
    assert_eq!(
        PaynowAttempt::find_or_fail(attempt.id).await?.state(),
        AttemptStatus::Pending,
        "the worker stopped asking"
    );

    PAYNOW.set_status(attempt.operator_payment_id.as_deref().unwrap(), "EXPIRED");
    app.job(job(&attempt, later())).await.assert_succeeded();
    assert_eq!(
        PaynowAttempt::find_or_fail(attempt.id).await?.state(),
        AttemptStatus::Expired
    );
    assert!(!PaynowPayment::find_or_fail(payment.id).await?.is_paid());
    shopper
        .get(&format!("/paynow/return/{}", payment.reference))
        .await
        .assert_redirect_contains("/paynow/pay/");

    Ok(())
}

#[laravel::test(app = separate)]
async fn the_shops_key_cannot_confirm_blik_nor_the_blik_key_a_card(app: Application) -> laravel::Result<()> {
    let _jobs = queue::fake();
    sell_in_pln().await?;
    let product = product(&app, "20.00").await?;

    let (blik_shopper, blik_page, blik_order, blik_payment) = order_with(&app, &product, "paynow_blik").await?;
    blik_shopper.pay(&blik_page, json!({ "blik_code": "111111" })).await?;
    let blik_id = attempts_of(&blik_payment).await?.remove(0).operator_payment_id.unwrap();
    PAYNOW.set_status(&blik_id, "CONFIRMED");

    let (card_shopper, card_page, card_order, card_payment) = order_with(&app, &product, "paynow_card").await?;
    let card_id = crate::support::paynow_payment_of(&card_shopper.pay(&card_page, json!({})).await?);
    PAYNOW.set_status(&card_id, "CONFIRMED");

    notify(&app, &blik_id, GENERAL.1).await.assert_status(403);
    notify(&app, &card_id, BLIK.1).await.assert_status(403);
    assert!(!PaynowPayment::find_or_fail(blik_payment.id).await?.is_paid());
    assert!(!PaynowPayment::find_or_fail(card_payment.id).await?.is_paid());
    assert_eq!(
        PaynowNotification::query()
            .filter(PaynowNotification::outcome.eq("ignored_profile"))
            .get()
            .await?
            .len(),
        2
    );

    notify(&app, &blik_id, BLIK.1).await.assert_ok();
    notify(&app, &card_id, GENERAL.1).await.assert_ok();
    settled(&blik_order, &blik_payment, &blik_id).await?;
    settled(&card_order, &card_payment, &card_id).await?;

    Ok(())
}
