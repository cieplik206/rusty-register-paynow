//! The `PAYNOW_*` settings. The plugin stays out of checkout until `PAYNOW_ENABLED` is on and the
//! keys of a profile are set.

use laravel::config::Section;
use laravel::time::ExactDuration;

/// Paynow's API, its paywall, the two key profiles and the BLIK confirmation window.
#[derive(Clone, Section)]
pub struct PaynowConfig {
    /// Offer Paynow at checkout at all.
    #[env("PAYNOW_ENABLED", default = false)]
    pub enabled: bool,
    /// Talk to Paynow's sandbox rather than to production.
    #[env("PAYNOW_SANDBOX", default = true)]
    pub sandbox: bool,
    /// List BLIK, card and pay-by-link as three checkout methods instead of one redirect.
    #[env("PAYNOW_SEPARATE_METHODS", default = false)]
    pub separate_methods: bool,
    /// The API base URL, when it is neither production nor the sandbox (a local test double).
    #[env("PAYNOW_API_URL")]
    pub api_url: Option<String>,
    /// The paywall a redirect must lead to, when it is neither production's nor the sandbox's.
    #[env("PAYNOW_PAYWALL_URL")]
    pub paywall_url: Option<String>,
    /// The shop's Api-Key and Signature-Key for the redirect, card and pay-by-link payments.
    #[env("PAYNOW_API_KEY")]
    pub api_key: Option<String>,
    #[env("PAYNOW_SIGNATURE_KEY")]
    pub signature_key: Option<String>,
    /// The White Label point of sale BLIK Level 0 is paid through, with keys of its own.
    #[env("PAYNOW_BLIK_API_KEY")]
    pub blik_api_key: Option<String>,
    #[env("PAYNOW_BLIK_SIGNATURE_KEY")]
    pub blik_signature_key: Option<String>,
    /// How often the worker asks Paynow about a BLIK payment the shopper confirms in their bank app.
    #[env("PAYNOW_BLIK_POLL_EVERY", seconds, default = 10)]
    pub blik_poll_every: ExactDuration,
    /// How long after the code was sent the worker keeps asking.
    #[env("PAYNOW_BLIK_POLL_FOR", seconds, default = 600)]
    pub blik_poll_for: ExactDuration,
    /// How long a payment may be paid for, in seconds; Paynow's default when unset.
    #[env("PAYNOW_VALIDITY_TIME")]
    pub validity_time: Option<u32>,
}

/// Which key pair signs a payment's requests and notifications.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// The shop's redirect point of sale.
    General,
    /// The White Label point of sale for BLIK Level 0.
    Blik,
}

impl Profile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Blik => "blik",
        }
    }

    pub fn parse(profile: &str) -> Option<Self> {
        match profile {
            "general" => Some(Self::General),
            "blik" => Some(Self::Blik),
            _ => None,
        }
    }
}

/// An Api-Key and the Signature-Key that goes with it.
#[derive(Clone)]
pub struct Credentials {
    pub profile: Profile,
    pub api_key: String,
    pub signature_key: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Credentials")
            .field("profile", &self.profile)
            .finish_non_exhaustive()
    }
}

impl PaynowConfig {
    /// The current application's settings.
    pub fn current() -> Self {
        laravel::config().section::<Self>().clone()
    }

    pub fn api_base(&self) -> String {
        match &self.api_url {
            Some(url) if !url.is_empty() => url.trim_end_matches('/').to_owned(),
            _ if self.sandbox => "https://api.sandbox.paynow.pl".to_owned(),
            _ => "https://api.paynow.pl".to_owned(),
        }
    }

    pub fn paywall_base(&self) -> String {
        match &self.paywall_url {
            Some(url) if !url.is_empty() => url.clone(),
            _ if self.sandbox => "https://paywall.sandbox.paynow.pl/".to_owned(),
            _ => "https://paywall.paynow.pl/".to_owned(),
        }
    }

    /// The keys of the profile, when both are set.
    pub fn credentials(&self, profile: Profile) -> Option<Credentials> {
        let (api_key, signature_key) = match profile {
            Profile::General => (&self.api_key, &self.signature_key),
            Profile::Blik => (&self.blik_api_key, &self.blik_signature_key),
        };

        Some(Credentials {
            profile,
            api_key: filled(api_key)?,
            signature_key: filled(signature_key)?,
        })
    }

    /// Every profile whose keys are set, the ones a notification may be signed with.
    pub fn signing_profiles(&self) -> Vec<Credentials> {
        [Profile::General, Profile::Blik]
            .into_iter()
            .filter_map(|profile| self.credentials(profile))
            .collect()
    }
}

fn filled(value: &Option<String>) -> Option<String> {
    value
        .as_ref()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}
