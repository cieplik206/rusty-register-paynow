//! The four checkout methods: `paynow` (one redirect to the paywall), or `paynow_blik`,
//! `paynow_card` and `paynow_transfer` when `PAYNOW_SEPARATE_METHODS` is on, registered with the
//! core's payment gateway registry.

use std::sync::Arc;

use laravel::container::Registrar;
use laravel::numeric::Decimal;
use rusty_register::checkout::cart::Cart;
use rusty_register::models::sales::Order;
use rusty_register::payment::gateways::{self, Gateway, GatewayFuture, Listing};

use crate::client::{ApiError, PaymentMethod, Paynow};
use crate::config::{PaynowConfig, Profile};
use crate::{lang, payments};

/// A Paynow checkout method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Redirect,
    Blik,
    Card,
    Transfer,
}

impl Method {
    pub const ALL: [Self; 4] = [Self::Redirect, Self::Blik, Self::Card, Self::Transfer];

    pub fn code(self) -> &'static str {
        match self {
            Self::Redirect => "paynow",
            Self::Blik => "paynow_blik",
            Self::Card => "paynow_card",
            Self::Transfer => "paynow_transfer",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|method| method.code() == code)
    }

    /// BLIK Level 0 goes through the White Label point of sale; the rest through the shop's own.
    pub fn profile(self) -> Profile {
        match self {
            Self::Blik => Profile::Blik,
            _ => Profile::General,
        }
    }

    /// Whether the settings offer the method: the plugin is on, the method belongs to the chosen
    /// variant and its profile has keys.
    pub fn is_offered(self, config: &PaynowConfig) -> bool {
        config.enabled
            && (self == Self::Redirect) != config.separate_methods
            && config.credentials(self.profile()).is_some()
    }

    /// The client of the method's profile.
    pub fn client(self, config: &PaynowConfig) -> Result<Paynow, ApiError> {
        let credentials = config.credentials(self.profile()).ok_or(ApiError::NotConfigured)?;

        Ok(Paynow::new(config, credentials))
    }

    /// The methods Paynow enables for this one now, by id: the bank list of pay-by-link, the
    /// BLIK code method, the one-time card form. Empty for the redirect, which picks on the paywall.
    pub async fn choices(self, config: &PaynowConfig) -> Result<Vec<PaymentMethod>, ApiError> {
        let (group, authorization) = match self {
            Self::Redirect => return Ok(Vec::new()),
            Self::Blik => ("BLIK", "CODE"),
            Self::Card => ("CARD", "REDIRECT"),
            Self::Transfer => ("PBL", "REDIRECT"),
        };

        let groups = self.client(config)?.payment_methods().await?;

        Ok(groups
            .into_iter()
            .filter(|candidate| candidate.r#type == group)
            .flat_map(|group| group.payment_methods)
            .filter(|method| method.status == "ENABLED" && method.authorization_type == authorization)
            .filter(|method| self != Self::Card || method.id == ONE_TIME_CARD)
            .collect())
    }
}

/// Paynow's one-time card payment (`2002`); `2202` is the recurring one.
const ONE_TIME_CARD: i64 = 2002;

/// The smallest payment Paynow takes, 1.00 PLN.
const MINIMUM_AMOUNT: i64 = 100;

/// Registers the four methods with checkout.
pub fn register(app: &Registrar) {
    for method in Method::ALL {
        gateways::register(app, Arc::new(PaynowGateway(method)));
    }
}

/// A [`Method`] as the core's checkout sees it.
pub struct PaynowGateway(pub Method);

impl Gateway for PaynowGateway {
    fn code(&self) -> &str {
        self.0.code()
    }

    fn is_available<'a>(&'a self, cart: &'a Cart) -> GatewayFuture<'a, bool> {
        Box::pin(async move { is_available(self.0, cart).await })
    }

    fn listing(&self) -> GatewayFuture<'_, Listing> {
        Box::pin(async move {
            Ok(Listing {
                title: lang::get(&format!("{}.title", self.0.code())),
                description: lang::get(&format!("{}.description", self.0.code())),
                image: laravel::url::vendor_asset("paynow", &format!("images/{}.svg", self.0.code())),
                sort: match self.0 {
                    Method::Redirect | Method::Blik => 0,
                    Method::Card => 1,
                    Method::Transfer => 2,
                },
            })
        })
    }

    fn checkout_redirect<'a>(&'a self, order: &'a Order) -> GatewayFuture<'a, String> {
        Box::pin(async move { payments::open(self.0, order).await })
    }
}

/// Offered by the settings, for a cart in PLN of at least 1.00, and for a separate method only
/// while Paynow enables something to pay with.
async fn is_available(method: Method, cart: &Cart) -> laravel::Result<bool> {
    let config = PaynowConfig::current();

    if !method.is_offered(&config) {
        return Ok(false);
    }

    let Some(model) = cart.get_cart().await? else {
        return Ok(false);
    };

    let in_pln = model.cart_currency_code.as_deref() == Some("PLN");
    let amount = model.grand_total.as_ref().and_then(minor_units).unwrap_or(0);

    if !in_pln || amount < MINIMUM_AMOUNT {
        return Ok(false);
    }

    if method == Method::Redirect {
        return Ok(true);
    }

    match method.choices(&config).await {
        Ok(choices) => Ok(!choices.is_empty()),
        Err(error) => {
            tracing::warn!(method = method.code(), %error, "paynow: payment methods unavailable");
            Ok(false)
        }
    }
}

/// An amount in grosze, rounded half up from the four decimals the core keeps.
pub fn minor_units(amount: &Decimal) -> Option<i64> {
    let text = amount.with_scale(4).to_string();
    let (whole, fraction) = text.split_once('.').unwrap_or((&text, "0000"));

    if whole.starts_with('-') {
        return None;
    }

    let whole: i64 = whole.parse().ok()?;
    let digits: Vec<i64> = fraction
        .chars()
        .map(|digit| digit.to_digit(10).map(i64::from))
        .collect::<Option<_>>()?;
    let grosze = digits.first().copied().unwrap_or(0) * 10 + digits.get(1).copied().unwrap_or(0);
    let round_up = i64::from(digits.get(2).copied().unwrap_or(0) >= 5);

    whole.checked_mul(100)?.checked_add(grosze + round_up)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decimal(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    #[test]
    fn counts_grosze_exactly_and_rounds_half_up() {
        assert_eq!(minor_units(&decimal("123.45")), Some(12345));
        assert_eq!(minor_units(&decimal("123.4500")), Some(12345));
        assert_eq!(minor_units(&decimal("0.01")), Some(1));
        assert_eq!(minor_units(&decimal("10")), Some(1000));
        assert_eq!(minor_units(&decimal("19.9949")), Some(1999));
        assert_eq!(minor_units(&decimal("19.9950")), Some(2000));
        assert_eq!(minor_units(&decimal("-1.00")), None);
    }

    #[test]
    fn offers_one_variant_at_a_time_and_only_with_keys() {
        let mut config = PaynowConfig {
            enabled: true,
            sandbox: true,
            separate_methods: false,
            api_url: None,
            paywall_url: None,
            api_key: Some("api".into()),
            signature_key: Some("secret".into()),
            blik_api_key: None,
            blik_signature_key: None,
            blik_poll_every: std::time::Duration::from_secs(10).into(),
            blik_poll_for: std::time::Duration::from_secs(600).into(),
            validity_time: None,
        };

        assert!(Method::Redirect.is_offered(&config));
        assert!(!Method::Card.is_offered(&config));

        config.separate_methods = true;
        assert!(!Method::Redirect.is_offered(&config));
        assert!(Method::Card.is_offered(&config));
        assert!(Method::Transfer.is_offered(&config));
        assert!(!Method::Blik.is_offered(&config), "BLIK needs its own White Label keys");

        config.blik_api_key = Some("blik".into());
        config.blik_signature_key = Some("blik-secret".into());
        assert!(Method::Blik.is_offered(&config));

        config.enabled = false;
        assert!(Method::ALL.iter().all(|method| !method.is_offered(&config)));
    }
}
