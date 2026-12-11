//! `GET /paynow/pay/{reference}`: the page an order's payment is made from.

use laravel::prelude::*;
use rusty_register::models::sales::Order;
use serde_json::{Value, json};

use super::{payment_of, payment_returns, to_success};
use crate::client::Paynow;
use crate::config::{PaynowConfig, Profile};
use crate::lang;
use crate::methods::Method;
use crate::models::AttemptStatus;
use crate::payments::current_attempt;

/// The method's choices asked afresh from Paynow, the data processing notices White Label
/// payments must show, and the attempt the form starts or sends again. A payment keeps the method
/// it was opened with, whatever the settings say now.
pub async fn show(Params(reference): Params<String>, session: Session) -> laravel::Result<Response> {
    let payment = payment_of(&reference).await?;

    if payment.is_paid() {
        return to_success(&session, &payment);
    }

    let method = Method::from_code(&payment.method).or_abort(404)?;
    let attempt = current_attempt(&payment).await?;

    if let Some(attempt) = &attempt
        && method == Method::Blik
        && attempt.operator_payment_id.is_some()
        && matches!(attempt.state(), AttemptStatus::New | AttemptStatus::Pending)
    {
        return Ok(Redirect::to(route!(payment_returns::show, reference.as_str())?).into_response());
    }

    let number = match &attempt {
        Some(attempt) if matches!(attempt.state(), AttemptStatus::Sending | AttemptStatus::Uncertain) => attempt.number,
        Some(attempt) => attempt.number + 1,
        None => 1,
    };

    let config = PaynowConfig::current();
    let (choices, notices, available) = offer(method, &config).await;
    let order = Order::find_or_fail(u32::try_from(payment.order_id).unwrap_or_default()).await?;
    let message = session
        .get::<String>("paynow_message")
        .map(|key| lang::get(&format!("message.{key}")));

    Ok(view(
        "paynow::pay",
        json!({
            "lang": lang::all(),
            "title": lang::get_with("payment.title", &[("order", &order.increment_id)]),
            "method": method.code(),
            "amount": amount_text(payment.amount, &payment.currency),
            "action": route!(super::payment_attempts::store, reference.as_str())?,
            "attempt": number,
            "choices": choices,
            "notices": notices,
            "available": available,
            "message": message,
            "cart_url": rusty_register::support::routes::url("shop.checkout.cart.index", vec![])?,
        }),
    )
    .into_response())
}

/// What the method offers now. Fails closed: with Paynow unreachable nothing is offered.
async fn offer(method: Method, config: &PaynowConfig) -> (Vec<Value>, Vec<Value>, bool) {
    if method == Method::Redirect {
        return (Vec::new(), Vec::new(), config.credentials(Profile::General).is_some());
    }

    let choices = match method.choices(config).await {
        Ok(choices) => choices,
        Err(error) => {
            tracing::warn!(method = method.code(), %error, "paynow: payment methods unavailable");
            return (Vec::new(), Vec::new(), false);
        }
    };

    let notices = match method.client(config) {
        Ok(client) => notices(&client).await,
        Err(_) => Vec::new(),
    };

    let choices: Vec<Value> = choices
        .into_iter()
        .map(|choice| json!({ "id": choice.id, "name": choice.name, "image": safe_image(&choice.image) }))
        .collect();
    let available = !choices.is_empty();

    (choices, notices, available)
}

/// Paynow's notices in the shopper's language, reduced to text, links and line breaks.
async fn notices(client: &Paynow) -> Vec<Value> {
    let notices = match client.notices().await {
        Ok(notices) => notices,
        Err(error) => {
            tracing::warn!(%error, "paynow: data processing notices unavailable");
            return Vec::new();
        }
    };

    notices
        .into_iter()
        .map(|notice| {
            json!({
                "title": notice.title,
                "content": ammonia::Builder::new()
                    .tags(["a", "br", "ul", "li", "p"].into())
                    .link_rel(Some("noopener noreferrer nofollow"))
                    .clean(&notice.content)
                    .to_string(),
            })
        })
        .collect()
}

fn safe_image(url: &str) -> Option<String> {
    url.starts_with("https://").then(|| url.to_owned())
}

/// `123.45 PLN`, from grosze.
pub fn amount_text(amount: i64, currency: &str) -> String {
    format!("{}.{:02} {currency}", amount / 100, amount % 100)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_grosze_as_zloty() {
        assert_eq!(amount_text(12_305, "PLN"), "123.05 PLN");
        assert_eq!(amount_text(100, "PLN"), "1.00 PLN");
    }
}
