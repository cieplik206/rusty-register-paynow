//! The worker that asks Paynow whether the shopper confirmed a BLIK payment in their bank app,
//! so the order is paid even when the shopper closed the page and no notification came.

use laravel::queue::{Attempt, Queueable, job};
use laravel::time::Timestamp;

use crate::client::Paynow;
use crate::config::{PaynowConfig, Profile};
use crate::models::{AttemptStatus, PaynowAttempt};
use crate::payments::apply_status;

/// Asks for the status of one attempt's BLIK payment until it ends or the window closes.
#[derive(Queueable)]
pub struct CheckBlikPayment {
    pub attempt_id: i64,
    /// The payment Paynow opened for the attempt; a job of an earlier payment touches nothing.
    pub operator_payment_id: String,
    /// The second after which the job stops asking.
    pub until: i64,
}

impl CheckBlikPayment {
    /// Queues the first check of the attempt, after the configured pause.
    pub async fn start(attempt: &PaynowAttempt, config: &PaynowConfig) -> laravel::Result<()> {
        let Some(operator_payment_id) = attempt.operator_payment_id.clone() else {
            return Ok(());
        };
        let now = laravel::now().timestamp().as_second();

        Self {
            attempt_id: attempt.id,
            operator_payment_id,
            until: now + seconds(config.blik_poll_for.as_secs()),
        }
        .dispatch()
        .delay(Timestamp::from_second(now + seconds(config.blik_poll_every.as_secs()))?)
        .await?;

        Ok(())
    }
}

#[job(retry_for = 2.hours(), max_errors = 5)]
impl CheckBlikPayment {
    async fn handle(self, attempt: &Attempt) -> laravel::Result<()> {
        let Some(row) = PaynowAttempt::find(self.attempt_id).await? else {
            return Ok(());
        };

        if row.operator_payment_id.as_deref() != Some(self.operator_payment_id.as_str()) || row.state().is_final() {
            return Ok(());
        }

        let config = PaynowConfig::current();
        let Some(credentials) = config.credentials(Profile::Blik) else {
            tracing::warn!(attempt = row.id, "paynow: BLIK keys are gone, the worker stops asking");
            return Ok(());
        };

        match Paynow::new(&config, credentials)
            .status(&self.operator_payment_id)
            .await
        {
            Ok(status) => {
                if let Some(status) = AttemptStatus::from_operator(&status) {
                    apply_status(row.id, &self.operator_payment_id, status).await?;
                }
            }
            Err(error) => tracing::warn!(attempt = row.id, %error, "paynow: BLIK status unavailable"),
        }

        let open = PaynowAttempt::find(row.id)
            .await?
            .is_some_and(|row| !row.state().is_final());
        let now = laravel::now().timestamp().as_second();

        if open && now < self.until {
            attempt.release(*config.blik_poll_every);
        } else if open {
            tracing::info!(
                attempt = row.id,
                "paynow: the BLIK window closed; a notification may still settle it"
            );
        }

        Ok(())
    }
}

fn seconds(secs: u64) -> i64 {
    i64::try_from(secs).unwrap_or(i64::MAX / 2)
}
