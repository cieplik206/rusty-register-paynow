//! The shopper's payment pages and Paynow's notification endpoint, under `/paynow`.

pub mod notifications;
pub mod payment_attempts;
pub mod payment_returns;
pub mod payments;

use laravel::prelude::*;

use crate::models::PaynowPayment;

/// The payment a link names, or a 404.
async fn payment_of(reference: &str) -> laravel::Result<PaynowPayment> {
    PaynowPayment::query()
        .filter(PaynowPayment::reference.eq(reference))
        .first()
        .await?
        .or_abort(404)
}

/// The storefront's order confirmation, which shows the order flashed to it.
fn to_success(session: &Session, payment: &PaynowPayment) -> laravel::Result<Response> {
    session.flash("order_id", payment.order_id);

    Ok(rusty_register::support::routes::redirect("shop.checkout.onepage.success")?.into_response())
}
