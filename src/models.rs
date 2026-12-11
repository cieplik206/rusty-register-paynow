//! The plugin's records: the Paynow payment of an order, each attempt to pay it, and the
//! notifications Paynow sent about them.
//!
//! Three states stay apart: the order's status belongs to the core (`pending_payment`, then
//! `processing`), the payment's state says whether the order is paid, and each attempt keeps the
//! status Paynow last gave its own payment id.

use laravel::model::model;
use laravel::time::Timestamp;

/// The payment of one order through Paynow.
#[model(table = "paynow_payments")]
pub struct PaynowPayment {
    pub id: i64,
    pub order_id: i32,
    pub method: String,
    pub profile: String,
    /// The reference in the shopper's payment links, `{order id}-{uuid}`.
    pub reference: String,
    /// The amount in grosze.
    pub amount: i64,
    pub currency: String,
    #[default]
    pub state: String,
    pub current_attempt_id: Option<i64>,
    pub paid_attempt_id: Option<i64>,
    pub paid_at: Option<Timestamp>,
    pub created_at: Option<Timestamp>,
    pub updated_at: Option<Timestamp>,
}

impl PaynowPayment {
    pub const AWAITING: &str = "awaiting";
    pub const PAID: &str = "paid";

    pub fn is_paid(&self) -> bool {
        self.state == Self::PAID
    }
}

/// One request to Paynow for the payment, with its own idempotency key and `externalId`.
#[model(table = "paynow_attempts")]
pub struct PaynowAttempt {
    pub id: i64,
    pub payment_id: i64,
    pub order_id: i32,
    pub number: i32,
    /// Paynow's `externalId`, shared by the payments Paynow opens when the shopper retries on its
    /// status page.
    pub external_id: String,
    /// The attempt whose payment the shopper retried on Paynow's status page.
    pub recovered_from_id: Option<i64>,
    pub idempotency_key: String,
    pub method_id: Option<i64>,
    pub operator_payment_id: Option<String>,
    pub status: String,
    pub redirect_url: Option<String>,
    pub status_at: Option<Timestamp>,
    pub created_at: Option<Timestamp>,
    pub updated_at: Option<Timestamp>,
}

/// The status of an attempt: the plugin's own while the request is out, Paynow's afterwards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttemptStatus {
    /// The request is being sent.
    Sending,
    /// The request went out and no usable answer came back: it is sent again under the same key.
    Uncertain,
    /// Paynow refused the BLIK code; a new code starts a new attempt.
    Refused,
    /// Paynow refused the request itself.
    Failed,
    New,
    Pending,
    Confirmed,
    Rejected,
    Error,
    Expired,
    Abandoned,
}

impl AttemptStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sending => "sending",
            Self::Uncertain => "uncertain",
            Self::Refused => "refused",
            Self::Failed => "failed",
            Self::New => "new",
            Self::Pending => "pending",
            Self::Confirmed => "confirmed",
            Self::Rejected => "rejected",
            Self::Error => "error",
            Self::Expired => "expired",
            Self::Abandoned => "abandoned",
        }
    }

    pub fn parse(status: &str) -> Option<Self> {
        Some(match status {
            "sending" => Self::Sending,
            "uncertain" => Self::Uncertain,
            "refused" => Self::Refused,
            "failed" => Self::Failed,
            "new" => Self::New,
            "pending" => Self::Pending,
            "confirmed" => Self::Confirmed,
            "rejected" => Self::Rejected,
            "error" => Self::Error,
            "expired" => Self::Expired,
            "abandoned" => Self::Abandoned,
            _ => return None,
        })
    }

    /// A status as Paynow names it (`CONFIRMED`).
    pub fn from_operator(status: &str) -> Option<Self> {
        Self::parse(&status.to_ascii_lowercase()).filter(|status| status.is_operator())
    }

    pub fn is_operator(self) -> bool {
        matches!(
            self,
            Self::New
                | Self::Pending
                | Self::Confirmed
                | Self::Rejected
                | Self::Error
                | Self::Expired
                | Self::Abandoned
        )
    }

    /// No later answer changes the attempt.
    pub fn is_final(self) -> bool {
        matches!(
            self,
            Self::Refused
                | Self::Failed
                | Self::Confirmed
                | Self::Rejected
                | Self::Error
                | Self::Expired
                | Self::Abandoned
        )
    }

    /// The request is out or Paynow still waits for the shopper: the attempt is resumed, not
    /// replaced.
    pub fn is_open(self) -> bool {
        matches!(self, Self::Sending | Self::Uncertain | Self::New | Self::Pending)
    }
}

impl PaynowAttempt {
    pub fn state(&self) -> AttemptStatus {
        AttemptStatus::parse(&self.status).unwrap_or(AttemptStatus::Uncertain)
    }
}

/// A notification Paynow sent, and what the plugin did with it.
#[model(table = "paynow_notifications")]
pub struct PaynowNotification {
    pub id: i64,
    pub attempt_id: Option<i64>,
    pub order_id: Option<i32>,
    pub operator_payment_id: String,
    pub external_id: String,
    pub status: String,
    pub signed_with: Option<String>,
    pub outcome: String,
    pub created_at: Option<Timestamp>,
    pub updated_at: Option<Timestamp>,
}
