use std::collections::BTreeMap;
use std::io::Write;
use std::time::Duration;

use flate2::Compression;
use flate2::write::GzEncoder;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use ureq::http::{HeaderMap, Response, Uri, header};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::{Agent, Body};

use crate::error::SyncError;
use crate::tls;
use crate::wire::Page;

pub(crate) const PROTOCOL: u32 = 2;
const API: &str = "/api/v1";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ANSWER_BYTES: u64 = 64 << 20;
const MAX_PUSH_BYTES: usize = 16 << 20;
const MAX_MESSAGE_CHARS: usize = 300;
const DEFAULT_WAIT_SECS: u64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Call {
    Info,
    Login,
    Logout,
    Push,
    Changes,
}

impl Call {
    fn path(self) -> &'static str {
        match self {
            Call::Info => "/info",
            Call::Login => "/login",
            Call::Logout => "/logout",
            Call::Push => "/push",
            Call::Changes => "/changes",
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct Info {
    pub protocol: u32,
    #[serde(default)]
    pub setup_required: bool,
}

#[derive(Serialize)]
struct Login<'a> {
    username: &'a str,
    password: &'a str,
    device: &'a str,
}

#[derive(Deserialize)]
struct LoggedIn {
    token: String,
}

#[derive(Deserialize)]
pub(crate) struct Pushed {
    pub sessions: u64,
    pub events: u64,
    pub messages: u64,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Deserialize)]
struct ErrorDetail {
    code: String,
    #[serde(default)]
    message: String,
}

pub(crate) struct Client {
    agent: Agent,
    base: String,
    token: String,
}

impl Client {
    pub fn new(base: &str, token: &str, trusted: Option<&str>) -> Client {
        let config = Agent::config_builder()
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(REQUEST_TIMEOUT))
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .build();
        let connector = tls::connector(base, trusted);
        Client {
            agent: Agent::with_parts(config, connector, DefaultResolver::default()),
            base: base.to_owned(),
            token: token.to_owned(),
        }
    }

    pub fn info(&self) -> Result<Info, SyncError> {
        let answer = self.agent.get(self.url(Call::Info)).call();
        parse(&self.read(Call::Info, answer, "")?)
    }

    pub fn compatible_info(&self) -> Result<Info, SyncError> {
        let info = self.info().map_err(|e| match e {
            SyncError::BadRequest { .. } | SyncError::Unauthorized | SyncError::DeviceRequired => {
                SyncError::UnexpectedAnswer
            }
            e => e,
        })?;
        match info.protocol {
            PROTOCOL => Ok(info),
            other => Err(SyncError::WrongProtocol(other)),
        }
    }

    pub fn login(&self, username: &str, password: &str, device: &str) -> Result<String, SyncError> {
        let body = to_json(&Login {
            username,
            password,
            device,
        })?;
        let answer = self
            .agent
            .post(self.url(Call::Login))
            .content_type("application/json")
            .send(&body[..]);
        let LoggedIn { token } = parse(&self.read(Call::Login, answer, password)?)?;
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(SyncError::UnexpectedAnswer);
        }
        Ok(token)
    }

    pub fn logout(&self) -> Result<(), SyncError> {
        let answer = self
            .agent
            .post(self.url(Call::Logout))
            .header(header::AUTHORIZATION, self.bearer())
            .send_empty();
        self.read(Call::Logout, answer, &self.token).map(drop)
    }

    pub fn push<T: Serialize>(&self, list: &str, records: &[T]) -> Result<Pushed, SyncError> {
        let body = to_json(&BTreeMap::from([(list, records)]))?;
        if body.len() > MAX_PUSH_BYTES {
            return Err(SyncError::TooLarge);
        }
        let answer = self
            .agent
            .post(self.url(Call::Push))
            .header(header::AUTHORIZATION, self.bearer())
            .header(header::CONTENT_ENCODING, "gzip")
            .content_type("application/json")
            .send(&gzip(&body)?[..]);
        parse(&self.read(Call::Push, answer, &self.token)?)
    }

    pub fn changes(&self, since: i64, limit: usize) -> Result<Page, SyncError> {
        let answer = self
            .agent
            .get(self.url(Call::Changes))
            .query("since", since.to_string())
            .query("limit", limit.to_string())
            .header(header::AUTHORIZATION, self.bearer())
            .call();
        parse(&self.read(Call::Changes, answer, &self.token)?)
    }

    fn url(&self, call: Call) -> String {
        format!("{}{API}{}", self.base, call.path())
    }

    fn bearer(&self) -> String {
        format!("Bearer {}", self.token)
    }

    fn read(
        &self,
        call: Call,
        answer: Result<Response<Body>, ureq::Error>,
        secret: &str,
    ) -> Result<Vec<u8>, SyncError> {
        let mut answer = answer.map_err(transport_error)?;
        let status = answer.status().as_u16();
        let body = answer
            .body_mut()
            .with_config()
            .limit(MAX_ANSWER_BYTES)
            .read_to_vec();
        match status {
            200..=299 => body.map_err(transport_error),
            300..=399 => Err(self.redirected(call, answer.headers())),
            _ => {
                let detail = body
                    .ok()
                    .and_then(|b| serde_json::from_slice::<ErrorBody>(&b).ok())
                    .map(|b| b.error);
                let mut error = refusal(call, status, detail.as_ref(), answer.headers());
                if let SyncError::Invalid(message) | SyncError::BadRequest { message, .. } =
                    &mut error
                {
                    *message = clean(message, secret);
                }
                Err(error)
            }
        }
    }

    fn redirected(&self, call: Call, headers: &HeaderMap) -> SyncError {
        let target = headers
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(|l| l.split(['?', '#']).next().unwrap_or(l))
            .map(|l| match l.starts_with('/') && !l.starts_with("//") {
                true => format!("{}{l}", origin(&self.base)),
                false => l.to_owned(),
            })
            .and_then(|l| {
                let base = l.trim_end_matches('/').strip_suffix(call.path())?;
                normalize_url(base).ok()
            });
        match target {
            Some(url) if url != self.base => SyncError::Redirected(url),
            _ => SyncError::UnexpectedAnswer,
        }
    }
}

fn refusal(
    call: Call,
    status: u16,
    detail: Option<&ErrorDetail>,
    headers: &HeaderMap,
) -> SyncError {
    let message = detail.map(|d| d.message.clone()).unwrap_or_default();
    let too_many = || SyncError::TooManyAttempts {
        seconds: headers
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()?.trim().parse().ok())
            .unwrap_or(DEFAULT_WAIT_SECS),
    };
    match detail.map_or("", |d| d.code.as_str()) {
        "unauthorized" => SyncError::Unauthorized,
        "bad_credentials" => SyncError::BadCredentials,
        "device_required" => SyncError::DeviceRequired,
        "setup_required" => SyncError::SetupRequired,
        "cursor_ahead" => SyncError::CursorAhead,
        "too_many_records" => SyncError::TooLarge,
        "invalid" => SyncError::Invalid(message),
        "too_many_attempts" => too_many(),
        "internal" => SyncError::Server { status },
        "proxy_needs_tls_off" => SyncError::ProxyNeedsTlsOff,
        "bad_request" if matches!(status, 400 | 422) && call == Call::Push => {
            SyncError::Invalid(message)
        }
        "bad_request" if status != 413 => SyncError::BadRequest { status, message },
        _ => match (status, call) {
            (401, Call::Login) => SyncError::BadCredentials,
            (401, _) => SyncError::Unauthorized,
            (403, _) => SyncError::DeviceRequired,
            (409, Call::Login) => SyncError::SetupRequired,
            (409, Call::Changes) => SyncError::CursorAhead,
            (413, _) => SyncError::TooLarge,
            (422, _) => SyncError::Invalid(message),
            (429, _) => too_many(),
            (500.., _) => SyncError::Server { status },
            _ => SyncError::BadRequest { status, message },
        },
    }
}

fn transport_error(e: ureq::Error) -> SyncError {
    if let Some(fingerprint) = tls::untrusted(&e) {
        return SyncError::UntrustedCertificate { fingerprint };
    }
    match e {
        ureq::Error::BodyExceedsLimit(_)
        | ureq::Error::Protocol(_)
        | ureq::Error::Decompress(..)
        | ureq::Error::LargeResponseHeader(..) => SyncError::UnexpectedAnswer,
        e => SyncError::Unreachable(e.to_string()),
    }
}

fn clean(message: &str, secret: &str) -> String {
    let message = match secret {
        "" => message.to_owned(),
        secret => message.replace(secret, "…"),
    };
    let message: String = message
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_MESSAGE_CHARS)
        .collect();
    match message.is_empty() {
        true => "no details".to_owned(),
        false => message,
    }
}

fn to_json(value: &impl Serialize) -> Result<Vec<u8>, SyncError> {
    serde_json::to_vec(value).map_err(|_| SyncError::Store("a record cannot be sent".to_owned()))
}

fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, SyncError> {
    serde_json::from_slice(body).map_err(|_| SyncError::UnexpectedAnswer)
}

fn gzip(body: &[u8]) -> Result<Vec<u8>, SyncError> {
    let mut out = GzEncoder::new(Vec::new(), Compression::default());
    out.write_all(body)
        .and_then(|()| out.finish())
        .map_err(|e| SyncError::Store(e.to_string()))
}

fn origin(base: &str) -> &str {
    let host = base.find("://").map_or(0, |i| i + 3);
    base[host..].find('/').map_or(base, |i| &base[..host + i])
}

pub(crate) fn normalize_url(url: &str) -> Result<String, SyncError> {
    let url = url.trim().trim_end_matches('/');
    let url = url.strip_suffix(API).unwrap_or(url).trim_end_matches('/');
    let parsed: Uri = url.parse().map_err(|_| SyncError::InvalidUrl)?;
    let http = matches!(parsed.scheme_str(), Some("http" | "https"));
    let plain_host = parsed
        .authority()
        .is_some_and(|a| !a.host().is_empty() && !a.as_str().contains('@'));
    if !http || !plain_host || url.contains(['?', '#']) {
        return Err(SyncError::InvalidUrl);
    }
    Ok(url.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detail(code: &str) -> Option<ErrorDetail> {
        Some(ErrorDetail {
            code: code.into(),
            message: "why".into(),
        })
    }

    #[test]
    fn urls_are_normalized() {
        for (input, want) in [
            (" https://sync.example.com/ ", "https://sync.example.com"),
            ("http://nas:8080/api/v1/", "http://nas:8080"),
            ("https://example.com/tbt/api/v1", "https://example.com/tbt"),
            ("http://[::1]:8080//", "http://[::1]:8080"),
        ] {
            assert_eq!(normalize_url(input).as_deref(), Ok(want));
        }
        for bad in [
            "",
            "sync.example.com",
            "ftp://example.com",
            "https://",
            "https://me:secret@example.com",
            "https://example.com/?a=b",
            "https://example.com/#a",
            "https://exa mple.com",
        ] {
            assert_eq!(normalize_url(bad), Err(SyncError::InvalidUrl), "{bad}");
        }
    }

    #[test]
    fn errors_follow_the_code_and_then_the_status() {
        let none = HeaderMap::new();
        let invalid = SyncError::Invalid("why".into());
        let bad = |status| SyncError::BadRequest {
            status,
            message: "why".into(),
        };
        for (call, status, code, want) in [
            (Call::Push, 401, "unauthorized", SyncError::Unauthorized),
            (
                Call::Login,
                401,
                "bad_credentials",
                SyncError::BadCredentials,
            ),
            (
                Call::Push,
                403,
                "device_required",
                SyncError::DeviceRequired,
            ),
            (Call::Login, 409, "setup_required", SyncError::SetupRequired),
            (Call::Changes, 409, "cursor_ahead", SyncError::CursorAhead),
            (Call::Push, 413, "too_many_records", SyncError::TooLarge),
            (Call::Push, 413, "bad_request", SyncError::TooLarge),
            (Call::Push, 422, "invalid", invalid.clone()),
            (Call::Push, 422, "bad_request", invalid),
            (Call::Changes, 400, "bad_request", bad(400)),
            (Call::Push, 415, "bad_request", bad(415)),
            (
                Call::Push,
                500,
                "internal",
                SyncError::Server { status: 500 },
            ),
            (Call::Info, 404, "not_found", bad(404)),
            (
                Call::Info,
                500,
                "proxy_needs_tls_off",
                SyncError::ProxyNeedsTlsOff,
            ),
        ] {
            let got = refusal(call, status, detail(code).as_ref(), &none);
            assert_eq!(got, want, "{status} {code}");
        }
        for (call, status, want) in [
            (Call::Changes, 401, SyncError::Unauthorized),
            (Call::Login, 401, SyncError::BadCredentials),
            (Call::Changes, 409, SyncError::CursorAhead),
            (Call::Push, 413, SyncError::TooLarge),
            (Call::Push, 502, SyncError::Server { status: 502 }),
        ] {
            assert_eq!(refusal(call, status, None, &none), want, "{status}");
        }
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, 7.into());
        assert_eq!(
            refusal(Call::Login, 429, None, &headers),
            SyncError::TooManyAttempts { seconds: 7 }
        );
    }

    #[test]
    fn server_messages_never_repeat_a_secret() {
        assert_eq!(clean("bad\n tbts_1 here", "tbts_1"), "bad … here");
        assert_eq!(clean("", ""), "no details");
    }
}
