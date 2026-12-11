//! Three orders, paid with BLIK, a card and a bank transfer, each through the storefront's
//! checkout, Paynow's answer for its own method, the signed confirmation, and the order paid.

use laravel::queue;
use laravel::testing::prelude::*;
use rusty_register::models::sales::Order;
use rusty_register_paynow::jobs::CheckBlikPayment;
use rusty_register_paynow::models::{AttemptStatus, PaynowPayment};
use serde_json::{Value, json};

use crate::mock::{BLIK, GENERAL, PAYNOW, PAYWALL};
use crate::support::{
    Shopper, attempts_of, evidence, notify, order_of, product, sell_in_pln, separate, transactions_of,
};

#[laravel::test(app = separate)]
async fn three_orders_are_paid_with_blik_a_card_and_a_bank_transfer(app: Application) -> laravel::Result<()> {
    let jobs = queue::fake();
    sell_in_pln().await?;
    let product = product(&app, "123.45").await?;

    // BLIK: the code is typed in the shop and confirmed in the bank app.
    let shopper = Shopper::new(&app);
    let listed = shopper.checkout_with(&product, "paynow_blik").await?;
    assert!(
        ["paynow_blik", "paynow_card", "paynow_transfer"]
            .iter()
            .all(|code| listed.contains(&code.to_string())),
        "{listed:?}"
    );
    assert!(!listed.contains(&"paynow".to_owned()), "{listed:?}");

    let page = shopper.place_order().await?;
    let (order, payment) = order_of(&page).await?;
    assert_eq!(order.status.as_deref(), Some(Order::STATUS_PENDING_PAYMENT));
    assert_eq!(payment.amount, 12_345);

    shopper
        .get(&page)
        .await
        .assert_ok()
        .assert_see("data-paynow-blik-code")
        .assert_see("Administratorem danych");
    let waiting = shopper
        .pay(&page, json!({ "method_id": 2007, "blik_code": "111111" }))
        .await?;
    waiting.assert_redirect_contains("/paynow/return/");
    shopper
        .get(waiting.header("location").unwrap())
        .await
        .assert_ok()
        .assert_see("data-paynow-waiting");

    let attempt = attempts_of(&payment).await?.remove(0);
    let blik_payment = PAYNOW.payment(attempt.operator_payment_id.as_deref().unwrap());
    let sent: Value = serde_json::from_str(
        &PAYNOW
            .requests()
            .into_iter()
            .rev()
            .find(|request| request.method == "POST" && request.body.contains(&attempt.external_id))
            .unwrap()
            .body,
    )
    .unwrap();
    assert_eq!(
        blik_payment.api_key, BLIK.0,
        "BLIK goes through the White Label point of sale"
    );
    assert_eq!(sent["paymentMethodId"], 2007);
    assert_eq!(sent["authorizationCode"], "111111");
    assert_eq!(sent["amount"], 12_345);
    assert_eq!(blik_payment.amount, 12_345, "Paynow holds the amount in grosze");
    assert_eq!(attempt.state(), AttemptStatus::Pending);
    jobs.assert_pushed::<CheckBlikPayment>();

    PAYNOW.set_status(&blik_payment.id, "CONFIRMED");
    notify(&app, &blik_payment.id, BLIK.1).await.assert_ok();
    settled(&order, &payment, &blik_payment.id).await?;
    evidence("blik", &order, &payment).await?;

    // Card: the card details are typed on Paynow's form.
    let shopper = Shopper::new(&app);
    shopper.checkout_with(&product, "paynow_card").await?;
    let page = shopper.place_order().await?;
    let (order, payment) = order_of(&page).await?;
    shopper
        .get(&page)
        .await
        .assert_ok()
        .assert_dont_see("data-paynow-blik-code");

    let paywall = shopper.pay(&page, json!({})).await?;
    paywall.assert_redirect_contains(PAYWALL);
    let card_payment = PAYNOW.payment(paywall.header("location").unwrap().trim_start_matches(PAYWALL));
    assert_eq!(card_payment.method_id, Some(2002), "the one-time card form");
    assert_eq!(card_payment.api_key, GENERAL.0);

    shopper
        .get(&format!(
            "/paynow/return/{}?status=CONFIRMED&paymentId={}",
            payment.reference, card_payment.id
        ))
        .await
        .assert_ok()
        .assert_see("data-paynow-waiting");
    assert!(
        !PaynowPayment::find_or_fail(payment.id).await?.is_paid(),
        "a return alone is no payment"
    );

    PAYNOW.set_status(&card_payment.id, "CONFIRMED");
    notify(&app, &card_payment.id, GENERAL.1).await.assert_ok();
    shopper
        .get(&format!("/paynow/return/{}", payment.reference))
        .await
        .assert_redirect_contains("/checkout/onepage/success");
    settled(&order, &payment, &card_payment.id).await?;
    evidence("card", &order, &payment).await?;

    // Bank transfer: the bank is chosen in the shop.
    let shopper = Shopper::new(&app);
    shopper.checkout_with(&product, "paynow_transfer").await?;
    let page = shopper.place_order().await?;
    let (order, payment) = order_of(&page).await?;
    shopper
        .get(&page)
        .await
        .assert_ok()
        .assert_see("data-paynow-bank=\"1000\"")
        .assert_see("data-paynow-bank=\"1001\"")
        .assert_dont_see("data-paynow-bank=\"1002\"");

    shopper
        .pay(&page, json!({ "method_id": 1002 }))
        .await?
        .assert_redirect_contains("/paynow/pay/");
    assert!(
        attempts_of(&payment).await?.is_empty(),
        "a bank Paynow does not offer is refused in the shop"
    );

    let paywall = shopper.pay(&page, json!({ "method_id": 1001 })).await?;
    paywall.assert_redirect_contains(PAYWALL);
    let transfer = PAYNOW.payment(paywall.header("location").unwrap().trim_start_matches(PAYWALL));
    assert_eq!(transfer.method_id, Some(1001), "the bank the shopper chose");

    PAYNOW.set_status(&transfer.id, "CONFIRMED");
    shopper
        .get(&format!("/paynow/return/{}", payment.reference))
        .await
        .assert_redirect_contains("/checkout/onepage/success");
    settled(&order, &payment, &transfer.id).await?;
    evidence("transfer", &order, &payment).await?;

    Ok(())
}

/// The order is paid once, by the payment: an invoice, Paynow's transaction, `processing`.
pub async fn settled(order: &Order, payment: &PaynowPayment, operator_payment_id: &str) -> laravel::Result<()> {
    let order = Order::find_or_fail(order.id).await?;
    let payment = PaynowPayment::find_or_fail(payment.id).await?;
    let transactions = transactions_of(&order).await?;

    assert!(payment.is_paid());
    assert_eq!(order.status.as_deref(), Some(Order::STATUS_PROCESSING));
    assert_eq!(transactions.len(), 1, "one transaction");
    assert_eq!(transactions[0].transaction_id, operator_payment_id);
    assert_eq!(transactions[0].amount, order.base_grand_total);
    assert_ne!(transactions[0].invoice_id, 0, "the order is invoiced");

    Ok(())
}
