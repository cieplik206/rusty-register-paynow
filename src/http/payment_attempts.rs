//! `POST /paynow/pay/{reference}`: the shopper starts an attempt, or sends the open one again.

use laravel::prelude::*;

use super::{payment_of, payment_returns, payments, to_success};
use crate::payments::{Choice, Outcome, attempt};

#[laravel::input]
#[validate(anyone)]
pub struct NewAttempt {
    #[validate(required)]
    pub attempt: i32,
    pub method_id: Option<i64>,
    /// Never flashed back into the form: it is dropped with the request.
    #[validate(max_length(6))]
    pub blik_code: Option<String>,
}

pub async fn store(
    Params(reference): Params<String>,
    session: Session,
    Valid(input): Valid<NewAttempt>,
) -> laravel::Result<Response> {
    let payment = payment_of(&reference).await?;

    let outcome = attempt(
        &payment,
        Choice {
            number: input.attempt,
            method_id: input.method_id,
            blik_code: input.blik_code,
        },
    )
    .await?;

    let message = match outcome {
        Outcome::Redirect(url) => return Ok(Redirect::to(url).status(303).into_response()),
        Outcome::Paid => return to_success(&session, &payment),
        Outcome::Waiting => {
            return Ok(Redirect::to(route!(payment_returns::show, reference.as_str())?)
                .status(303)
                .into_response());
        }
        Outcome::CodeRefused => "code-refused",
        Outcome::Unknown => "unknown",
        Outcome::Failed => "failed",
        Outcome::Unavailable => "unavailable",
    };

    session.flash("paynow_message", message);

    Ok(Redirect::to(route!(payments::show, reference.as_str())?)
        .status(303)
        .into_response())
}
