//! The life of an order's Paynow payment: opened when checkout places the order, attempted once
//! or more on Paynow, and settled once, whichever of Paynow's notification, the shopper's return
//! or the BLIK worker first learns that an attempt is confirmed.
//!
//! Every write that decides an outcome runs under a lock of the payment row, taken before the
//! lock of an attempt, so concurrent notifications, returns and jobs line up.

use laravel::db;
use laravel::model::{create, update};
use laravel::prelude::*;
use rusty_register::http::handlers::gateways::{add_comment, invoice};
use rusty_register::models::sales::{Invoice, Order, OrderTransaction};

use crate::client::{ApiError, Buyer, CreatedPayment, NewPayment};
use crate::config::{PaynowConfig, Profile};
use crate::http::{payment_returns, payments as payment_pages};
use crate::jobs::CheckBlikPayment;
use crate::lang;
use crate::methods::{Method, minor_units};
use crate::models::{AttemptStatus, PaynowAttempt, PaynowPayment};

/// The order's Paynow payment, opened in the transaction that places the order: its amount in
/// grosze, and the order awaiting it. Returns where the shopper pays.
pub async fn open(method: Method, order: &Order) -> laravel::Result<String> {
    let existing = PaynowPayment::query()
        .filter(PaynowPayment::order_id.eq(order_key(order.id)?))
        .first()
        .await?;

    let payment = match existing {
        Some(payment) => payment,
        None => {
            if order.order_currency_code.as_deref() != Some("PLN") {
                return Err(laravel::Error::msg("Paynow takes payments in PLN only."));
            }

            let amount = order
                .grand_total
                .as_ref()
                .and_then(minor_units)
                .filter(|amount| *amount >= 1)
                .ok_or_else(|| laravel::Error::msg("The order has no amount to pay."))?;

            let payment = create!(PaynowPayment {
                order_id: order_key(order.id)?,
                method: method.code().to_owned(),
                profile: method.profile().as_str().to_owned(),
                reference: format!("{}-{}", order.id, laravel::str::uuid()),
                amount,
                currency: "PLN".to_owned(),
                state: PaynowPayment::AWAITING.to_owned(),
            })
            .await?;

            update!(Order::query().filter(Order::id.eq(order.id)) {
                status: Order::STATUS_PENDING_PAYMENT.to_owned(),
            })
            .await?;

            tracing::info!(
                order_id = order.id,
                payment = payment.id,
                method = method.code(),
                amount,
                "paynow: payment opened"
            );

            payment
        }
    };

    route!(payment_pages::show, payment.reference.as_str())
}

/// What the shopper chose on the payment page.
pub struct Choice {
    /// The attempt the page offered: the open one to send again, or the next one.
    pub number: i32,
    pub method_id: Option<i64>,
    /// Lives only in this request: it is sent and dropped, never stored nor logged.
    pub blik_code: Option<String>,
}

/// Where an attempt leaves the shopper.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// On to Paynow's paywall.
    Redirect(String),
    /// Paynow waits for the shopper, or for the bank app, to confirm.
    Waiting,
    Paid,
    /// Paynow refused the BLIK code; the shopper may type a new one.
    CodeRefused,
    /// Paynow's answer was lost; sending again repeats the same attempt.
    Unknown,
    /// Paynow refused the payment, or it ended unpaid; the shopper may start a new attempt.
    Failed,
    /// The method or the bank cannot be paid with now.
    Unavailable,
}

/// Starts the attempt the shopper chose, or sends the open one again, and asks Paynow for the
/// payment. A submission of a page whose attempt already went out gives that attempt's outcome.
pub async fn attempt(payment: &PaynowPayment, choice: Choice) -> laravel::Result<Outcome> {
    let config = PaynowConfig::current();
    let Some(method) = Method::from_code(&payment.method) else {
        return Ok(Outcome::Unavailable);
    };

    let Ok(client) = method.client(&config) else {
        return Ok(Outcome::Unavailable);
    };

    if method == Method::Blik && !choice.blik_code.as_deref().is_some_and(is_blik_code) {
        return Ok(Outcome::CodeRefused);
    }

    let method_id = match pick(method, &config, choice.method_id).await {
        Ok(method_id) => method_id,
        Err(error) => {
            tracing::warn!(payment = payment.id, %error, "paynow: payment methods unavailable");
            return Ok(Outcome::Unavailable);
        }
    };

    if method != Method::Redirect && method_id.is_none() {
        return Ok(Outcome::Unavailable);
    }

    let attempt = match claim(payment.id, choice.number, method_id).await? {
        Claim::Paid => return Ok(Outcome::Paid),
        Claim::Unavailable => return Ok(Outcome::Unavailable),
        Claim::Existing(attempt) => return Ok(outcome_of(method, &attempt)),
        Claim::Send(attempt) => attempt,
    };

    let order = Order::find_or_fail(order_id(payment)?).await?;
    let request = NewPayment {
        amount: payment.amount,
        currency: payment.currency.clone(),
        external_id: attempt.external_id.clone(),
        description: lang::get_with("payment.description", &[("order", &order.increment_id)]),
        buyer: Buyer {
            email: order.customer_email.clone().unwrap_or_default(),
            first_name: order.customer_first_name.clone().filter(|name| !name.is_empty()),
            last_name: order.customer_last_name.clone().filter(|name| !name.is_empty()),
            locale: if lang::locale() == "pl" { "pl-PL" } else { "en-US" }.to_owned(),
        },
        continue_url: Some(route!(payment_returns::show, payment.reference.as_str())?),
        payment_method_id: attempt.method_id,
        authorization_code: if method == Method::Blik { choice.blik_code } else { None },
        validity_time: config.validity_time,
    };

    tracing::info!(
        order_id = order.id,
        attempt = attempt.id,
        external_id = %attempt.external_id,
        number = attempt.number,
        "paynow: sending payment request"
    );

    let answer = client.create_payment(&request, &attempt.idempotency_key).await;
    drop(request);

    record_answer(method, &config, payment.id, attempt.id, answer).await
}

/// Paynow's methods of the kind the shopper may pay with now, asked afresh, and the one chosen.
async fn pick(method: Method, config: &PaynowConfig, chosen: Option<i64>) -> Result<Option<i64>, ApiError> {
    if method == Method::Redirect {
        return Ok(None);
    }

    let choices = method.choices(config).await?;

    Ok(match (method, chosen) {
        (Method::Transfer, Some(chosen)) => choices
            .iter()
            .find(|choice| choice.id == chosen)
            .map(|choice| choice.id),
        (Method::Transfer, None) => None,
        (_, Some(chosen)) => choices
            .iter()
            .find(|choice| choice.id == chosen)
            .map(|choice| choice.id),
        (_, None) => choices.first().map(|choice| choice.id),
    })
}

enum Claim {
    Paid,
    Unavailable,
    Existing(PaynowAttempt),
    Send(PaynowAttempt),
}

/// Under the payment's lock: the open attempt again when the page offered it, a new attempt when
/// the page offered the next one, or the attempt a duplicate submission already started.
async fn claim(payment_id: i64, number: i32, method_id: Option<i64>) -> laravel::Result<Claim> {
    db::transaction(async |_| {
        let payment = lock_payment(payment_id).await?;

        if payment.is_paid() {
            return Ok(Claim::Paid);
        }

        let latest = current_attempt(&payment).await?;
        let latest_number = latest.as_ref().map_or(0, |attempt| attempt.number);

        if let Some(mut attempt) = latest {
            let resend = matches!(attempt.state(), AttemptStatus::Sending | AttemptStatus::Uncertain);

            if number == attempt.number && resend {
                update!(attempt {
                    status: AttemptStatus::Sending.as_str().to_owned()
                })
                .await?;
                return Ok(Claim::Send(attempt));
            }

            if number <= attempt.number || resend {
                return Ok(Claim::Existing(attempt));
            }
        }

        if number != latest_number + 1 {
            return Ok(Claim::Unavailable);
        }

        let attempt = create!(PaynowAttempt {
            payment_id: payment.id,
            order_id: payment.order_id,
            number,
            external_id: format!("{}-{number}", payment.reference),
            recovered_from_id: None,
            idempotency_key: laravel::str::uuid().to_string(),
            method_id,
            operator_payment_id: None,
            status: AttemptStatus::Sending.as_str().to_owned(),
            redirect_url: None,
            status_at: None,
        })
        .await?;

        let mut payment = payment;
        update!(payment {
            current_attempt_id: Some(attempt.id)
        })
        .await?;

        Ok(Claim::Send(attempt))
    })
    .await
}

/// Records Paynow's answer to the attempt's request. An answer never overrides what a
/// notification already told about the attempt.
async fn record_answer(
    method: Method,
    config: &PaynowConfig,
    payment_id: i64,
    attempt_id: i64,
    answer: Result<CreatedPayment, ApiError>,
) -> laravel::Result<Outcome> {
    let paywall = config.paywall_base();

    db::transaction(async |_| {
        let payment = lock_payment(payment_id).await?;
        let mut attempt = lock_attempt(attempt_id).await?;
        let sending = matches!(attempt.state(), AttemptStatus::Sending | AttemptStatus::Uncertain);

        match answer {
            Ok(created) => {
                let status = created
                    .status
                    .as_deref()
                    .and_then(AttemptStatus::from_operator)
                    .unwrap_or(AttemptStatus::New);
                let redirect = created.redirect_url.filter(|url| url.starts_with(&paywall));

                if method != Method::Blik && redirect.is_none() {
                    tracing::error!(attempt = attempt.id, "paynow: the payment leads off the paywall");
                }

                if attempt.redirect_url.is_none() && redirect.is_some() {
                    update!(attempt { redirect_url: redirect }).await?;
                }

                let applied = apply_locked(&payment, &mut attempt, &created.payment_id, status).await?;

                tracing::info!(
                    order_id = attempt.order_id,
                    attempt = attempt.id,
                    operator_payment_id = %created.payment_id,
                    status = attempt.status.as_str(),
                    "paynow: payment request accepted"
                );

                if sending && method == Method::Blik && applied != Applied::Mismatch && attempt.state().is_open() {
                    CheckBlikPayment::start(&attempt, config).await?;
                }
            }
            Err(error) => {
                let next = match &error {
                    ApiError::Uncertain(_) => AttemptStatus::Uncertain,
                    ApiError::BlikCode(_) => AttemptStatus::Refused,
                    ApiError::Refused { .. } | ApiError::NotConfigured => AttemptStatus::Failed,
                };

                tracing::warn!(attempt = attempt.id, %error, "paynow: payment request not accepted");

                if sending && attempt.operator_payment_id.is_none() {
                    update!(attempt {
                        status: next.as_str().to_owned()
                    })
                    .await?;
                }
            }
        }

        Ok(outcome_of(method, &attempt))
    })
    .await
}

/// Where the attempt as it stands leaves the shopper.
pub fn outcome_of(method: Method, attempt: &PaynowAttempt) -> Outcome {
    match attempt.state() {
        AttemptStatus::Confirmed => Outcome::Paid,
        AttemptStatus::New | AttemptStatus::Pending => match &attempt.redirect_url {
            Some(url) if method != Method::Blik => Outcome::Redirect(url.clone()),
            _ => Outcome::Waiting,
        },
        AttemptStatus::Sending => Outcome::Waiting,
        AttemptStatus::Uncertain => Outcome::Unknown,
        AttemptStatus::Refused => Outcome::CodeRefused,
        AttemptStatus::Failed
        | AttemptStatus::Rejected
        | AttemptStatus::Error
        | AttemptStatus::Expired
        | AttemptStatus::Abandoned => Outcome::Failed,
    }
}

/// What a status did to the attempt it was reported for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    /// The attempt is confirmed and the order is paid by it.
    Settled,
    /// The attempt took the status, or already had it.
    Recorded,
    /// The status names a payment of another attempt.
    Mismatch,
}

impl Applied {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Settled => "settled",
            Self::Recorded => "recorded",
            Self::Mismatch => "ignored_mismatch",
        }
    }
}

/// Paynow's status of the attempt's own payment, read from the status endpoint by the shopper's
/// return or the BLIK worker.
pub async fn apply_status(
    attempt_id: i64,
    operator_payment_id: &str,
    status: AttemptStatus,
) -> laravel::Result<Applied> {
    let Some(attempt) = PaynowAttempt::find(attempt_id).await? else {
        return Ok(Applied::Mismatch);
    };

    db::transaction(async |_| {
        let payment = lock_payment(attempt.payment_id).await?;
        let mut attempt = lock_attempt(attempt_id).await?;

        apply_locked(&payment, &mut attempt, operator_payment_id, status).await
    })
    .await
}

/// Takes a status for the attempt when it is of the attempt's payment. Statuses only move
/// forward, a confirmation overrides any other, and a confirmation settles the order.
async fn apply_locked(
    payment: &PaynowPayment,
    attempt: &mut PaynowAttempt,
    operator_payment_id: &str,
    status: AttemptStatus,
) -> laravel::Result<Applied> {
    match attempt.operator_payment_id.as_deref() {
        Some(bound) if bound != operator_payment_id => {
            tracing::warn!(attempt = attempt.id, "paynow: a status of another payment was ignored");
            return Ok(Applied::Mismatch);
        }
        Some(_) => {}
        None => {
            if PaynowAttempt::query()
                .filter(PaynowAttempt::operator_payment_id.eq(operator_payment_id))
                .first()
                .await?
                .is_some()
            {
                return Ok(Applied::Mismatch);
            }

            update!(*attempt {
                operator_payment_id: Some(operator_payment_id.to_owned())
            })
            .await?;
        }
    }

    let current = attempt.state();
    let moves = match status {
        AttemptStatus::Confirmed => current != AttemptStatus::Confirmed,
        _ => !current.is_final() && rank(status) > rank(current),
    };

    if moves {
        update!(*attempt {
            status: status.as_str().to_owned(),
            status_at: Some(laravel::now()),
        })
        .await?;

        tracing::info!(
            order_id = attempt.order_id,
            attempt = attempt.id,
            operator_payment_id,
            status = status.as_str(),
            "paynow: attempt status changed"
        );
    }

    if attempt.state() == AttemptStatus::Confirmed {
        settle(payment, attempt).await?;
        return Ok(Applied::Settled);
    }

    Ok(Applied::Recorded)
}

fn rank(status: AttemptStatus) -> u8 {
    match status {
        AttemptStatus::Sending | AttemptStatus::Uncertain => 0,
        AttemptStatus::New => 1,
        AttemptStatus::Pending => 2,
        _ => 3,
    }
}

/// Marks the order paid by the confirmed attempt, once: the invoice of what is left to invoice,
/// the transaction of Paynow's payment, and the order on to processing. A second confirmed
/// attempt of a paid order is left for a refund.
async fn settle(payment: &PaynowPayment, attempt: &PaynowAttempt) -> laravel::Result<()> {
    let Some(mut payment) = PaynowPayment::query()
        .filter(PaynowPayment::id.eq(payment.id))
        .lock_for_update()
        .first()
        .await?
    else {
        return Ok(());
    };

    let order = Order::query()
        .filter(Order::id.eq(order_id(&payment)?))
        .lock_for_update()
        .first()
        .await?
        .ok_or_else(|| laravel::Error::msg("The order of the payment is gone."))?;
    let operator_payment_id = attempt.operator_payment_id.clone().unwrap_or_default();

    if payment.is_paid() {
        if payment.paid_attempt_id != Some(attempt.id) {
            tracing::error!(
                order_id = order.id,
                attempt = attempt.id,
                paid_attempt = payment.paid_attempt_id,
                "paynow: a second payment of a paid order is confirmed"
            );
            add_comment(
                &order,
                &lang::get_with("comment.second-payment", &[("payment", &operator_payment_id)]),
            )
            .await?;
        }

        return Ok(());
    }

    update!(payment {
        state: PaynowPayment::PAID.to_owned(),
        paid_attempt_id: Some(attempt.id),
        paid_at: Some(laravel::now()),
    })
    .await?;

    if order.status.as_deref() == Some(Order::STATUS_CANCELED) {
        tracing::error!(
            order_id = order.id,
            attempt = attempt.id,
            "paynow: a canceled order was paid"
        );
        add_comment(
            &order,
            &lang::get_with("comment.canceled-paid", &[("payment", &operator_payment_id)]),
        )
        .await?;
        return Ok(());
    }

    let invoice = if order.can_invoice().await? {
        Some(invoice(&order).await?)
    } else {
        Invoice::query()
            .filter(Invoice::order_id.eq(order.id))
            .order_by(Invoice::id.desc())
            .first()
            .await?
    };

    create!(OrderTransaction {
        transaction_id: operator_payment_id.clone(),
        status: Some("paid".to_owned()),
        r#type: Some("paynow".to_owned()),
        amount: order.base_grand_total,
        payment_method: Some(payment.method.clone()),
        data: Some(serde_json::json!({
            "external_id": attempt.external_id,
            "attempt": attempt.number,
            "amount": payment.amount,
            "currency": payment.currency,
        })),
        invoice_id: invoice.map_or(0, |invoice| invoice.id),
        order_id: order.id,
    })
    .await?;

    let order = Order::find_or_fail(order.id).await?;

    if matches!(
        order.status.as_deref(),
        Some(Order::STATUS_PENDING | Order::STATUS_PENDING_PAYMENT)
    ) {
        update!(Order::query().filter(Order::id.eq(order.id)) {
            status: Order::STATUS_PROCESSING.to_owned(),
        })
        .await?;
    }

    add_comment(
        &order,
        &lang::get_with("comment.paid", &[("payment", &operator_payment_id)]),
    )
    .await?;

    tracing::info!(
        order_id = order.id,
        attempt = attempt.id,
        operator_payment_id = %operator_payment_id,
        amount = payment.amount,
        "paynow: order paid"
    );

    Ok(())
}

/// What a signed notification did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notified {
    Applied(Applied),
    /// No attempt has the `externalId`.
    Unknown,
    /// The attempt's payment is signed with the other key profile.
    WrongProfile,
}

impl Notified {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Applied(applied) => applied.as_str(),
            Self::Unknown => "ignored_unknown",
            Self::WrongProfile => "ignored_profile",
        }
    }
}

/// A notification signed with the key of `profile`: the status of Paynow's payment
/// `operator_payment_id`, opened for `external_id`. A payment Paynow opened when the shopper
/// retried on its status page shares the `externalId` and joins it as an attempt of its own.
pub async fn notify(
    profile: Profile,
    operator_payment_id: &str,
    external_id: &str,
    status: AttemptStatus,
) -> laravel::Result<(Notified, Option<PaynowAttempt>)> {
    let Some(first) = PaynowAttempt::query()
        .filter(PaynowAttempt::external_id.eq(external_id))
        .order_by(PaynowAttempt::number)
        .first()
        .await?
    else {
        return Ok((Notified::Unknown, None));
    };

    db::transaction(async |_| {
        let payment = lock_payment(first.payment_id).await?;

        if payment.profile != profile.as_str() {
            return Ok((Notified::WrongProfile, Some(first.clone())));
        }

        let sharing = PaynowAttempt::query()
            .filter(PaynowAttempt::external_id.eq(external_id))
            .order_by(PaynowAttempt::number)
            .get()
            .await?;

        let known = sharing
            .iter()
            .find(|attempt| attempt.operator_payment_id.as_deref() == Some(operator_payment_id))
            .or_else(|| sharing.iter().find(|attempt| attempt.operator_payment_id.is_none()));

        let attempt_id = match known {
            Some(attempt) => attempt.id,
            None => match recover(&payment, &first, operator_payment_id).await? {
                Some(recovered) => recovered.id,
                None => return Ok((Notified::Applied(Applied::Mismatch), Some(first.clone()))),
            },
        };

        let mut attempt = lock_attempt(attempt_id).await?;
        let applied = apply_locked(&payment, &mut attempt, operator_payment_id, status).await?;

        Ok((Notified::Applied(applied), Some(attempt)))
    })
    .await
}

/// The attempt of a payment Paynow opened for the `externalId` of `original`, unless the
/// payment belongs to another attempt already.
async fn recover(
    payment: &PaynowPayment,
    original: &PaynowAttempt,
    operator_payment_id: &str,
) -> laravel::Result<Option<PaynowAttempt>> {
    let taken = PaynowAttempt::query()
        .filter(PaynowAttempt::operator_payment_id.eq(operator_payment_id))
        .first()
        .await?
        .is_some();

    if taken {
        return Ok(None);
    }

    let number = PaynowAttempt::query()
        .filter(PaynowAttempt::payment_id.eq(payment.id))
        .order_by(PaynowAttempt::number.desc())
        .first()
        .await?
        .map_or(1, |latest| latest.number + 1);

    let recovered = create!(PaynowAttempt {
        payment_id: payment.id,
        order_id: payment.order_id,
        number,
        external_id: original.external_id.clone(),
        recovered_from_id: Some(original.id),
        idempotency_key: format!("recovered-{operator_payment_id}"),
        method_id: original.method_id,
        operator_payment_id: Some(operator_payment_id.to_owned()),
        status: AttemptStatus::New.as_str().to_owned(),
        redirect_url: None,
        status_at: None,
    })
    .await?;

    if payment.current_attempt_id == Some(original.id) {
        let mut payment = payment.clone();
        update!(payment {
            current_attempt_id: Some(recovered.id)
        })
        .await?;
    }

    tracing::info!(
        order_id = payment.order_id,
        attempt = recovered.id,
        recovered_from = original.id,
        "paynow: the shopper retried the payment on Paynow"
    );

    Ok(Some(recovered))
}

/// Reads Paynow's status of the payment's current attempt, as the shopper comes back.
pub async fn refresh(payment: &PaynowPayment) -> laravel::Result<Option<PaynowAttempt>> {
    let Some(attempt) = current_attempt(payment).await? else {
        return Ok(None);
    };

    let Some(operator_payment_id) = attempt.operator_payment_id.clone() else {
        return Ok(Some(attempt));
    };

    if attempt.state().is_final() {
        return Ok(Some(attempt));
    }

    let config = PaynowConfig::current();
    let Some(credentials) = Profile::parse(&payment.profile).and_then(|profile| config.credentials(profile)) else {
        return Ok(Some(attempt));
    };

    match crate::client::Paynow::new(&config, credentials)
        .status(&operator_payment_id)
        .await
    {
        Ok(status) => {
            if let Some(status) = AttemptStatus::from_operator(&status) {
                apply_status(attempt.id, &operator_payment_id, status).await?;
            }
        }
        Err(error) => tracing::warn!(attempt = attempt.id, %error, "paynow: status unavailable"),
    }

    PaynowAttempt::find(attempt.id).await
}

pub async fn current_attempt(payment: &PaynowPayment) -> laravel::Result<Option<PaynowAttempt>> {
    match payment.current_attempt_id {
        Some(id) => PaynowAttempt::find(id).await,
        None => Ok(None),
    }
}

pub fn is_blik_code(code: &str) -> bool {
    code.len() == 6 && code.bytes().all(|byte| byte.is_ascii_digit())
}

async fn lock_payment(id: i64) -> laravel::Result<PaynowPayment> {
    PaynowPayment::query()
        .filter(PaynowPayment::id.eq(id))
        .lock_for_update()
        .first()
        .await?
        .ok_or_else(|| laravel::Error::msg("The Paynow payment is gone."))
}

async fn lock_attempt(id: i64) -> laravel::Result<PaynowAttempt> {
    PaynowAttempt::query()
        .filter(PaynowAttempt::id.eq(id))
        .lock_for_update()
        .first()
        .await?
        .ok_or_else(|| laravel::Error::msg("The Paynow attempt is gone."))
}

fn order_key(id: u32) -> laravel::Result<i32> {
    i32::try_from(id).map_err(|_| laravel::Error::msg("The order id is out of range."))
}

fn order_id(payment: &PaynowPayment) -> laravel::Result<u32> {
    u32::try_from(payment.order_id).map_err(|_| laravel::Error::msg("The order id is out of range."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blik_code_is_six_digits() {
        assert!(is_blik_code("123456"));
        assert!(!is_blik_code("12345"));
        assert!(!is_blik_code("1234567"));
        assert!(!is_blik_code("12a456"));
        assert!(!is_blik_code("１２３４５６"));
    }

    #[test]
    fn statuses_only_move_forward() {
        assert!(rank(AttemptStatus::Pending) > rank(AttemptStatus::New));
        assert!(rank(AttemptStatus::Expired) > rank(AttemptStatus::Pending));
        assert!(rank(AttemptStatus::New) > rank(AttemptStatus::Uncertain));
    }
}
