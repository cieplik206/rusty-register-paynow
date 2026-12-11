//! `GET /paynow/return/{reference}`: where Paynow sends the shopper back, and where the BLIK
//! waiting page refreshes. Only Paynow's status endpoint can tell that the order is paid; the
//! return itself, and anything in its query, settles nothing.

use laravel::prelude::*;
use serde_json::json;

use super::{payment_of, payments, to_success};
use crate::lang;
use crate::methods::Method;
use crate::models::{AttemptStatus, PaynowPayment};
use crate::payments::refresh;

pub async fn show(Params(reference): Params<String>, session: Session) -> laravel::Result<Response> {
    let payment = payment_of(&reference).await?;

    if payment.is_paid() {
        return to_success(&session, &payment);
    }

    let attempt = refresh(&payment).await?;
    let payment = PaynowPayment::find_or_fail(payment.id).await?;

    if payment.is_paid() {
        return to_success(&session, &payment);
    }

    let waiting = attempt.as_ref().is_some_and(|attempt| {
        attempt.operator_payment_id.is_some() && matches!(attempt.state(), AttemptStatus::New | AttemptStatus::Pending)
            || attempt.state() == AttemptStatus::Sending
    });

    if !waiting {
        session.flash("paynow_message", "not-paid");
        return Ok(Redirect::to(route!(payments::show, reference.as_str())?).into_response());
    }

    let blik = payment.method == Method::Blik.code();

    Ok(view(
        "paynow::wait",
        json!({
            "lang": lang::all(),
            "text": lang::get(if blik { "wait.blik" } else { "wait.redirect" }),
            "check_url": route!(show, reference.as_str())?,
            "pay_url": route!(payments::show, reference.as_str())?,
            "amount": payments::amount_text(payment.amount, &payment.currency),
            "redirect_url": attempt.and_then(|attempt| attempt.redirect_url).filter(|_| !blik),
        }),
    )
    .into_response())
}
