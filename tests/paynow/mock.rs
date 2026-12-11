//! A local stand-in for Paynow's v3 API over real HTTP: the plugin's client talks to it as it
//! would to Paynow. It checks each request's `Api-Key` and `Signature`, keeps payments by
//! idempotency key, answers BLIK codes as Paynow's sandbox documents them, and lets a test play
//! the shopper or the bank (confirm, reject, expire) and lose an answer on the way back.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use rusty_register_paynow::client::{request_signature, sign};
use rusty_register_paynow::config::{Credentials, Profile};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// The shop's redirect point of sale.
pub const GENERAL: (&str, &str) = ("test-general-api-key", "test-general-signature-key");
/// The White Label point of sale BLIK Level 0 is paid through.
pub const BLIK: (&str, &str) = ("test-blik-api-key", "test-blik-signature-key");
/// A point of sale with nothing enabled.
pub const BARE: (&str, &str) = ("test-bare-api-key", "test-bare-signature-key");

pub const PAYWALL: &str = "http://paywall.paynow.test/";

/// The one server of the test binary, started on first use.
pub static PAYNOW: LazyLock<Mock> = LazyLock::new(Mock::start);

#[derive(Clone, Debug)]
pub struct Payment {
    pub id: String,
    pub external_id: String,
    pub amount: i64,
    pub method_id: Option<i64>,
    pub api_key: String,
    pub status: String,
}

#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    pub api_key: String,
    pub idempotency_key: String,
    pub body: String,
}

#[derive(Default)]
struct State {
    payments: Vec<Payment>,
    answers: HashMap<String, (u16, String)>,
    requests: Vec<Recorded>,
    /// External ids whose next creation is carried out and its answer lost.
    lose_answer: Vec<String>,
}

pub struct Mock {
    pub url: String,
    state: Arc<Mutex<State>>,
}

impl Mock {
    fn start() -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let (sender, receiver) = std::sync::mpsc::channel();
        let shared = Arc::clone(&state);

        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("the mock's runtime starts");

            runtime.block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.expect("the mock binds a port");
                sender
                    .send(listener.local_addr().expect("the mock has an address"))
                    .expect("the test waits for the mock");

                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        continue;
                    };
                    let state = Arc::clone(&shared);
                    tokio::spawn(async move { serve(stream, state).await });
                }
            });
        });

        let address = receiver.recv().expect("the mock starts");

        Self {
            url: format!("http://{address}"),
            state,
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The payments Paynow holds for an `externalId` prefix (a payment reference).
    pub fn payments_of(&self, reference: &str) -> Vec<Payment> {
        self.state()
            .payments
            .iter()
            .filter(|payment| payment.external_id.starts_with(reference))
            .cloned()
            .collect()
    }

    pub fn payment(&self, id: &str) -> Payment {
        self.state()
            .payments
            .iter()
            .find(|payment| payment.id == id)
            .cloned()
            .expect("Paynow holds the payment")
    }

    /// The shopper or the bank moves the payment on.
    pub fn set_status(&self, id: &str, status: &str) {
        if let Some(payment) = self.state().payments.iter_mut().find(|payment| payment.id == id) {
            payment.status = status.to_owned();
        }
    }

    /// Paynow opens a new payment for the same `externalId` when the shopper retries on its
    /// status page, and abandons the first.
    pub fn recover(&self, id: &str) -> Payment {
        let mut state = self.state();
        let original = state
            .payments
            .iter_mut()
            .find(|payment| payment.id == id)
            .expect("Paynow holds the payment");
        original.status = "ABANDONED".to_owned();
        let mut recovered = original.clone();
        recovered.id = payment_id(state.payments.len() + 1);
        recovered.status = "NEW".to_owned();
        state.payments.push(recovered.clone());
        recovered
    }

    /// The next creation for the `externalId` is carried out and its answer never arrives.
    pub fn lose_next_answer(&self, external_id: &str) {
        self.state().lose_answer.push(external_id.to_owned());
    }

    /// Every request carrying a key of the point of sale.
    pub fn requests(&self) -> Vec<Recorded> {
        self.state().requests.clone()
    }

    /// The body of a notification of the payment's status, and its `Signature` under `key`.
    pub fn notification(&self, id: &str, key: &str) -> (String, String) {
        let payment = self.payment(id);
        let body = json!({
            "paymentId": payment.id,
            "externalId": payment.external_id,
            "status": payment.status,
            "modifiedAt": "2026-12-10T10:00:00",
        })
        .to_string();
        let signature = sign(key, body.as_bytes());

        (body, signature)
    }
}

/// Paynow's id format, `XXXX-XXX-XXX-XXX`.
fn payment_id(number: usize) -> String {
    format!(
        "PNWT-{:03}-{:03}-{:03}",
        number / 1_000_000 % 1000,
        number / 1000 % 1000,
        number % 1000
    )
}

fn credentials(api_key: &str) -> Option<Credentials> {
    [
        (GENERAL, Profile::General),
        (BLIK, Profile::Blik),
        (BARE, Profile::General),
    ]
    .into_iter()
    .find(|((key, _), _)| *key == api_key)
    .map(|((api_key, signature_key), profile)| Credentials {
        profile,
        api_key: api_key.to_owned(),
        signature_key: signature_key.to_owned(),
    })
}

struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

async fn serve(mut stream: TcpStream, state: Arc<Mutex<State>>) {
    let Some(request) = read(&mut stream).await else { return };

    let (status, body) = {
        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
        match answer(&mut state, &request) {
            Some(answer) => answer,
            None => return,
        }
    };

    let response = format!(
        "HTTP/1.1 {status} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        if status < 300 { "OK" } else { "Error" },
        body.len(),
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn read(stream: &mut TcpStream) -> Option<Request> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];

    let head_end = loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
    };

    let head = String::from_utf8_lossy(&buffer[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut start = lines.next()?.split(' ');
    let method = start.next()?.to_owned();
    let path = start.next()?.to_owned();
    let headers: HashMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();

    let length: usize = headers
        .get("content-length")
        .and_then(|length| length.parse().ok())
        .unwrap_or(0);
    let mut body = buffer[head_end + 4..].to_vec();

    while body.len() < length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }

    Some(Request {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).to_string(),
    })
}

fn error(status: u16, error_type: &str) -> Option<(u16, String)> {
    Some((
        status,
        json!({ "statusCode": status, "errors": [{ "errorType": error_type, "message": error_type }] }).to_string(),
    ))
}

/// Paynow's answer, or `None` for an answer lost on the way back.
fn answer(state: &mut State, request: &Request) -> Option<(u16, String)> {
    let header = |name: &str| request.headers.get(name).cloned().unwrap_or_default();
    let (api_key, idempotency_key) = (header("api-key"), header("idempotency-key"));

    let Some(credentials) = credentials(&api_key) else {
        return error(401, "UNAUTHORIZED");
    };

    if header("signature") != request_signature(&credentials, &idempotency_key, &request.body) {
        return error(401, "UNAUTHORIZED");
    }

    state.requests.push(Recorded {
        method: request.method.clone(),
        api_key: api_key.clone(),
        idempotency_key: idempotency_key.clone(),
        body: request.body.clone(),
    });

    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/v3/payments/paymentmethods") => Some((200, methods(&api_key).to_string())),
        ("GET", "/v3/payments/dataprocessing/notices") => Some((
            200,
            json!([{
                "title": "Administrator danych",
                "content": "<p>Administratorem danych jest operator płatności. <a href=\"https://example.test/privacy\">Polityka</a><script>alert(1)</script></p>",
                "locale": "pl-PL",
            }])
            .to_string(),
        )),
        ("POST", "/v3/payments") => create(state, &api_key, &idempotency_key, &request.body),
        ("GET", path) if path.starts_with("/v3/payments/") && path.ends_with("/status") => {
            let id = path.trim_start_matches("/v3/payments/").trim_end_matches("/status");
            match state.payments.iter().find(|payment| payment.id == id && payment.api_key == api_key) {
                Some(payment) => Some((200, json!({ "paymentId": payment.id, "status": payment.status }).to_string())),
                None => error(404, "NOT_FOUND"),
            }
        }
        _ => error(404, "NOT_FOUND"),
    }
}

fn methods(api_key: &str) -> Value {
    let method = |id: i64, name: &str, status: &str, authorization: &str| {
        json!({
            "id": id,
            "name": name,
            "description": name,
            "image": format!("https://static.paynow.test/{id}.png"),
            "status": status,
            "authorizationType": authorization,
        })
    };

    match api_key {
        key if key == GENERAL.0 => json!([
            { "type": "PBL", "paymentMethods": [
                method(1000, "mTransfer", "ENABLED", "REDIRECT"),
                method(1001, "Bank Testowy", "ENABLED", "REDIRECT"),
                method(1002, "Bank Wyłączony", "DISABLED", "REDIRECT"),
            ]},
            { "type": "CARD", "paymentMethods": [
                method(2002, "Karta płatnicza", "ENABLED", "REDIRECT"),
                method(2202, "Karta cykliczna", "ENABLED", "REDIRECT"),
            ]},
            { "type": "BLIK", "paymentMethods": [method(2007, "BLIK", "ENABLED", "REDIRECT")] },
        ]),
        key if key == BLIK.0 => json!([
            { "type": "BLIK", "paymentMethods": [method(2007, "BLIK", "ENABLED", "CODE")] },
        ]),
        _ => json!([
            { "type": "PBL", "paymentMethods": [method(1000, "mTransfer", "DISABLED", "REDIRECT")] },
            { "type": "CARD", "paymentMethods": [] },
        ]),
    }
}

fn create(state: &mut State, api_key: &str, idempotency_key: &str, body: &str) -> Option<(u16, String)> {
    if let Some((status, answer)) = state.answers.get(idempotency_key) {
        return Some((*status, answer.clone()));
    }

    let request: Value = serde_json::from_str(body).ok()?;
    let external_id = request["externalId"].as_str().unwrap_or_default().to_owned();
    let amount = request["amount"].as_i64().unwrap_or_default();

    if amount < 100 || request["currency"] != "PLN" || request["buyer"]["email"].as_str().unwrap_or_default().is_empty()
    {
        return error(400, "VALIDATION_ERROR");
    }

    if state
        .payments
        .iter()
        .any(|payment| payment.external_id == external_id && payment.api_key == api_key)
    {
        return error(409, "CONFLICT");
    }

    let code = request["authorizationCode"].as_str();
    let refusal = match code {
        Some("333333") => Some("AUTHORIZATION_CODE_INVALID"),
        Some("333334") => Some("AUTHORIZATION_CODE_EXPIRED"),
        Some("333335") => Some("AUTHORIZATION_CODE_USED"),
        _ => None,
    };

    if let Some(refusal) = refusal {
        let answer = json!({ "statusCode": 400, "errors": [{ "errorType": refusal, "message": refusal }] }).to_string();
        state.answers.insert(idempotency_key.to_owned(), (400, answer.clone()));
        return Some((400, answer));
    }

    let payment = Payment {
        id: payment_id(state.payments.len() + 1),
        external_id: external_id.clone(),
        amount,
        method_id: request["paymentMethodId"].as_i64(),
        api_key: api_key.to_owned(),
        status: if code.is_some() { "PENDING" } else { "NEW" }.to_owned(),
    };
    state.payments.push(payment.clone());

    let answer = json!({
        "paymentId": payment.id,
        "status": payment.status,
        "redirectUrl": code.is_none().then(|| format!("{PAYWALL}{}", payment.id)),
    })
    .to_string();
    state.answers.insert(idempotency_key.to_owned(), (201, answer.clone()));

    if let Some(position) = state.lose_answer.iter().position(|lost| *lost == external_id) {
        state.lose_answer.remove(position);
        return None;
    }

    Some((201, answer))
}
