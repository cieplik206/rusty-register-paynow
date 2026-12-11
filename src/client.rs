//! Paynow's API v3: the signed requests the plugin sends and the signed notifications it receives.
//!
//! Every request carries `Api-Key`, `Idempotency-Key` and a `Signature`: the Base64 HMAC-SHA256,
//! under the Signature-Key, of `{"headers":{"Api-Key":..,"Idempotency-Key":..},"parameters":{},"body":".."}`.
//! A notification is signed over its raw body.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use hmac::{Hmac, KeyInit, Mac};
use laravel::http::client;
use laravel::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;

use crate::config::{Credentials, PaynowConfig};

/// A payment method group of `GET /v3/payments/paymentmethods`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MethodGroup {
    pub r#type: String,
    #[serde(rename = "paymentMethods", default)]
    pub payment_methods: Vec<PaymentMethod>,
}

/// One method of a group.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct PaymentMethod {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub image: String,
    pub status: String,
    #[serde(rename = "authorizationType")]
    pub authorization_type: String,
}

/// A GDPR clause the shopper must see before paying White Label.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Notice {
    pub title: String,
    pub content: String,
}

/// What `POST /v3/payments` answers.
#[derive(Clone, Debug, Deserialize)]
pub struct CreatedPayment {
    #[serde(rename = "paymentId")]
    pub payment_id: String,
    #[serde(rename = "redirectUrl")]
    pub redirect_url: Option<String>,
    pub status: Option<String>,
}

/// The payment `POST /v3/payments` creates.
#[derive(Clone, Debug, Serialize)]
pub struct NewPayment {
    pub amount: i64,
    pub currency: String,
    #[serde(rename = "externalId")]
    pub external_id: String,
    pub description: String,
    pub buyer: Buyer,
    #[serde(rename = "continueUrl", skip_serializing_if = "Option::is_none")]
    pub continue_url: Option<String>,
    #[serde(rename = "paymentMethodId", skip_serializing_if = "Option::is_none")]
    pub payment_method_id: Option<i64>,
    #[serde(rename = "authorizationCode", skip_serializing_if = "Option::is_none")]
    pub authorization_code: Option<String>,
    #[serde(rename = "validityTime", skip_serializing_if = "Option::is_none")]
    pub validity_time: Option<u32>,
}

/// `buyer`.
#[derive(Clone, Debug, Serialize)]
pub struct Buyer {
    pub email: String,
    #[serde(rename = "firstName", skip_serializing_if = "Option::is_none")]
    pub first_name: Option<String>,
    #[serde(rename = "lastName", skip_serializing_if = "Option::is_none")]
    pub last_name: Option<String>,
    pub locale: String,
}

/// Why a request to Paynow did not give an answer the plugin can use.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    /// Paynow refused the BLIK code (`AUTHORIZATION_CODE_INVALID`, `_EXPIRED`, `_USED`).
    #[error("Paynow refused the BLIK code ({0}).")]
    BlikCode(String),
    /// Paynow refused the request itself, so resending it cannot succeed.
    #[error("Paynow refused the request with HTTP {status} ({error_type}).")]
    Refused { status: u16, error_type: String },
    /// No answer, or one that says nothing about the request: it may have been carried out.
    #[error("Paynow's answer is unknown: {0}")]
    Uncertain(String),
    /// The keys of the profile are not set.
    #[error("Paynow is not configured for this payment.")]
    NotConfigured,
}

impl ApiError {
    pub fn is_uncertain(&self) -> bool {
        matches!(self, Self::Uncertain(_))
    }
}

/// A client of one key profile.
pub struct Paynow {
    base: String,
    credentials: Credentials,
}

impl Paynow {
    pub fn new(config: &PaynowConfig, credentials: Credentials) -> Self {
        Self {
            base: config.api_base(),
            credentials,
        }
    }

    /// `GET /v3/payments/paymentmethods`, asked afresh before every payment as White Label requires.
    pub async fn payment_methods(&self) -> Result<Vec<MethodGroup>, ApiError> {
        self.get("/v3/payments/paymentmethods").await
    }

    /// `GET /v3/payments/dataprocessing/notices`.
    pub async fn notices(&self) -> Result<Vec<Notice>, ApiError> {
        self.get("/v3/payments/dataprocessing/notices").await
    }

    /// `POST /v3/payments` under the attempt's idempotency key, so resending after an unknown
    /// answer cannot create a second payment.
    pub async fn create_payment(
        &self,
        payment: &NewPayment,
        idempotency_key: &str,
    ) -> Result<CreatedPayment, ApiError> {
        let body = ascii_json(&serde_json::to_value(payment).map_err(|error| ApiError::Uncertain(error.to_string()))?);
        let timeout = if payment.authorization_code.is_some() { 45 } else { 15 };

        let response = self
            .signed(client::post(self.url("/v3/payments")), idempotency_key, &body)
            .body(body, "application/json")
            .timeout(timeout.seconds())
            .await;

        let created: CreatedPayment = decode(response)?;

        if created.payment_id.is_empty() {
            return Err(ApiError::Uncertain("the answer names no payment".into()));
        }

        Ok(created)
    }

    /// `GET /v3/payments/{paymentId}/status`: the status Paynow holds, when it is of that payment.
    pub async fn status(&self, payment_id: &str) -> Result<String, ApiError> {
        let path = format!("/v3/payments/{}/status", encode_segment(payment_id));
        let answer: Value = self.get(&path).await?;

        if answer["paymentId"].as_str() != Some(payment_id) {
            return Err(ApiError::Uncertain("the status is of another payment".into()));
        }

        answer["status"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| ApiError::Uncertain("the answer holds no status".into()))
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        let key = laravel::str::uuid().to_string();
        let response = self
            .signed(client::get(self.url(path)), &key, "")
            .timeout(15.seconds())
            .await;

        decode(response)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn signed(&self, request: client::PendingRequest, idempotency_key: &str, body: &str) -> client::PendingRequest {
        request
            .header("Api-Key", self.credentials.api_key.as_str())
            .header("Idempotency-Key", idempotency_key)
            .header("Signature", request_signature(&self.credentials, idempotency_key, body))
            .header("Accept-Language", "pl")
            .accept_json()
    }
}

/// The `Signature` of a request with no query parameters.
pub fn request_signature(credentials: &Credentials, idempotency_key: &str, body: &str) -> String {
    let text = |value: &str| ascii_json(&Value::String(value.to_owned()));
    let payload = format!(
        r#"{{"headers":{{"Api-Key":{},"Idempotency-Key":{}}},"parameters":{{}},"body":{}}}"#,
        text(&credentials.api_key),
        text(idempotency_key),
        text(body),
    );

    sign(&credentials.signature_key, payload.as_bytes())
}

/// Base64 of the HMAC-SHA256 of the message under the key.
pub fn sign(signature_key: &str, message: &[u8]) -> String {
    let mut mac =
        <Hmac<Sha256> as KeyInit>::new_from_slice(signature_key.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(message);

    BASE64.encode(mac.finalize().into_bytes())
}

/// Whether the notification's raw body was signed with the key, compared in constant time.
pub fn verifies(signature_key: &str, body: &[u8], signature: &str) -> bool {
    let Ok(given) = BASE64.decode(signature.trim()) else {
        return false;
    };
    let mut mac =
        <Hmac<Sha256> as KeyInit>::new_from_slice(signature_key.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(body);

    mac.verify_slice(&given).is_ok()
}

/// Compact JSON with every character past ASCII written as `\uXXXX`, so the body and the signed
/// payload read the same whatever JSON library Paynow parses them with. The signed payload itself
/// is written by hand, so its keys keep the documented order whatever order a map keeps...
pub fn ascii_json(value: &Value) -> String {
    let json = value.to_string();
    let mut out = String::with_capacity(json.len());

    for character in json.chars() {
        if character.is_ascii() {
            out.push(character);
            continue;
        }

        let mut units = [0u16; 2];
        for unit in character.encode_utf16(&mut units) {
            out.push_str(&format!("\\u{unit:04x}"));
        }
    }

    out
}

fn decode<T: serde::de::DeserializeOwned>(response: Result<client::Response, client::Error>) -> Result<T, ApiError> {
    let response = response.map_err(|error| ApiError::Uncertain(error.to_string()))?;

    if response.successful() {
        return response.json().map_err(|error| ApiError::Uncertain(error.to_string()));
    }

    let status = response.status().as_u16();
    let error_type = response
        .json::<Value>()
        .ok()
        .and_then(|body| body["errors"][0]["errorType"].as_str().map(str::to_owned))
        .unwrap_or_default();

    if response.client_error() && error_type.starts_with("AUTHORIZATION_CODE_") {
        return Err(ApiError::BlikCode(error_type));
    }

    if response.server_error() || matches!(status, 408 | 409 | 429) {
        return Err(ApiError::Uncertain(format!("HTTP {status} {error_type}")));
    }

    Err(ApiError::Refused { status, error_type })
}

/// A path segment, which Paynow's payment ids (`NOLV-8F9-08K-WGD`) never need escaping in, kept
/// to the characters they use.
fn encode_segment(segment: &str) -> String {
    segment
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || *character == '-')
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::config::Profile;

    fn documented_credentials() -> Credentials {
        Credentials {
            profile: Profile::General,
            api_key: "97a55694-5478-43b5-b406-fb49ebfdd2b5".into(),
            signature_key: "b305b996-bca5-4404-a0b7-2ccea3d2b64b".into(),
        }
    }

    #[test]
    fn signs_a_request_as_the_documentation_shows() {
        let signature = request_signature(&documented_credentials(), "d243fdb3-c287-484a-bb9c-58536f2794c1", "");

        assert_eq!(signature, "fXwLZRwo0WiGll90PPl5oULX9VKA0gpFA/3+E+NRp5E=");
    }

    #[test]
    fn verifies_a_notification_as_the_documentation_signs_it() {
        let body = br#"{"id":"evt_f1a2b3c4-d5e6-5789-8012-3456789abcde","object":"event","type":"card.subscription.created","data":{"subscription":{"id":"e4d1c2e2-9e5a-4d3a-8b9f-1a2b3c4d5e6f","status":"ACTIVE","initialOperation":{"type":"PAYMENT","id":"NOLV-8F9-08K-WGD","externalId":"order-cit-001"},"externalBuyerId":"9328","action":"REGISTER_TOKEN_AND_CHARGE","savedInstrument":{"token":"6a70bc18-1b93-4973-bbee-061eafcf4b6a","status":"ACTIVE","name":"xxxx xxxx xxxx 1234","expirationDate":"08/29","brand":"VISA","image":"https://static.sandbox.paynow.pl/payment-method-icons/visa.svg"}}},"createdAt":"2026-07-08T12:15:30Z"}"#;
        let key = "b305b996-bca5-4404-a0b7-2ccea3d2b64b";

        assert!(verifies(key, body, "sPZUD63tOmDRtS823oeOpznWwcPlqiruqV1BBDh5Lp8="));
        assert!(!verifies(
            key,
            &body[1..],
            "sPZUD63tOmDRtS823oeOpznWwcPlqiruqV1BBDh5Lp8="
        ));
        assert!(!verifies(
            "another-key",
            body,
            "sPZUD63tOmDRtS823oeOpznWwcPlqiruqV1BBDh5Lp8="
        ));
        assert!(!verifies(key, body, "not base64"));
    }

    #[test]
    fn writes_bodies_in_ascii_and_keeps_slashes() {
        let value = json!({ "description": "Zamówienie 1/2 😀" });

        assert_eq!(
            ascii_json(&value),
            r#"{"description":"Zam\u00f3wienie 1/2 \ud83d\ude00"}"#
        );
        assert_eq!(serde_json::from_str::<Value>(&ascii_json(&value)).unwrap(), value);
    }

    #[test]
    fn serializes_a_blik_payment_with_the_fields_paynow_names() {
        let payment = NewPayment {
            amount: 12345,
            currency: "PLN".into(),
            external_id: "7-abc-1".into(),
            description: "Order 7".into(),
            buyer: Buyer {
                email: "buyer@example.com".into(),
                first_name: Some("Ann".into()),
                last_name: None,
                locale: "pl-PL".into(),
            },
            continue_url: None,
            payment_method_id: Some(2007),
            authorization_code: Some("111111".into()),
            validity_time: None,
        };

        let value = serde_json::to_value(&payment).unwrap();

        assert_eq!(value["amount"], 12345);
        assert_eq!(value["externalId"], "7-abc-1");
        assert_eq!(value["paymentMethodId"], 2007);
        assert_eq!(value["authorizationCode"], "111111");
        assert_eq!(value["buyer"]["firstName"], "Ann");
        assert!(value.get("continueUrl").is_none());
        assert!(value["buyer"].get("lastName").is_none());
    }

    #[test]
    fn keeps_payment_ids_to_their_characters() {
        assert_eq!(encode_segment("NOLV-8F9-08K-WGD"), "NOLV-8F9-08K-WGD");
        assert_eq!(encode_segment("../x?y"), "xy");
    }
}
