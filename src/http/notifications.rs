//! `POST /paynow/notifications`: Paynow's status notifications, outside CSRF protection. The
//! signature over the raw body is checked with the keys of both profiles, and the notification
//! counts only for an attempt of a payment opened under the profile whose key signed it, so a
//! notification signed with the shop's key cannot confirm a BLIK payment, nor the reverse.

use laravel::model::create;
use laravel::prelude::*;
use serde::Deserialize;

use crate::client::verifies;
use crate::config::PaynowConfig;
use crate::models::{AttemptStatus, PaynowNotification};
use crate::payments::{Notified, notify};

#[derive(Deserialize)]
struct Notification {
    #[serde(rename = "paymentId")]
    payment_id: String,
    #[serde(rename = "externalId")]
    external_id: String,
    status: String,
}

pub async fn store(request: Request) -> laravel::Result<Response> {
    let body = request.content().map(|body| body.to_vec()).unwrap_or_default();
    let signature = request.header("Signature").unwrap_or_default();

    let Some(profile) = PaynowConfig::current()
        .signing_profiles()
        .into_iter()
        .find(|credentials| verifies(&credentials.signature_key, &body, signature))
        .map(|credentials| credentials.profile)
    else {
        tracing::warn!("paynow: a notification with a bad signature was refused");
        return Ok(StatusCode::UNAUTHORIZED.into_response());
    };

    let Ok(notification) = serde_json::from_slice::<Notification>(&body) else {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    };

    let Some(status) = AttemptStatus::from_operator(&notification.status) else {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    };

    let (notified, attempt) = notify(profile, &notification.payment_id, &notification.external_id, status).await?;

    create!(PaynowNotification {
        attempt_id: attempt.as_ref().map(|attempt| attempt.id),
        order_id: attempt.as_ref().map(|attempt| attempt.order_id),
        operator_payment_id: notification.payment_id.chars().take(32).collect::<String>(),
        external_id: notification.external_id.chars().take(100).collect::<String>(),
        status: status.as_str().to_owned(),
        signed_with: Some(profile.as_str().to_owned()),
        outcome: notified.as_str().to_owned(),
    })
    .await?;

    tracing::info!(
        attempt = attempt.as_ref().map(|attempt| attempt.id),
        order_id = attempt.as_ref().map(|attempt| attempt.order_id),
        status = status.as_str(),
        signed_with = profile.as_str(),
        outcome = notified.as_str(),
        "paynow: notification"
    );

    Ok(match notified {
        Notified::WrongProfile => StatusCode::FORBIDDEN.into_response(),
        _ => StatusCode::OK.into_response(),
    })
}
