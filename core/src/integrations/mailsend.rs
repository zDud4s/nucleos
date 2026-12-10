//! The one route in this daemon that puts a message beyond recall.
//!
//! Everything else the email pillar does is a read; a message that has left the submission server
//! is gone, under the mailbox owner's own address. Hence sending is its own module, with its
//! refusal logic in a pure function that can be asserted against a table.
//!
//! `validate` decides whether a request is a message at all (total, synchronous, unaware of the
//! sidecar). `post_email_send` decides whether this daemon can send one and hands the bytes to the
//! sidecar that owns SMTP: the núcleo never opens a socket to a mail server, and
//! `sidecars/email/send` frames the message itself.
//!
//! Nothing in this module logs: `to`, `subject` and `body` are the most private strings the daemon
//! holds and must not reach a log file.

use crate::state::AppState;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

/// How long the sidecar gets to hand a message to the submission server.
///
/// Generous (TLS handshake, authentication, upload over a home connection) but finite, so the
/// sender learns whether it went.
const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// One message, as the shell hands it over.
///
/// Deliberately three fields: Cc, Bcc and reply-to are header lines a caller could smuggle through
/// `to`, so add a field and a rule in `validate` rather than widening what a recipient may contain.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct SendRequest {
    pub to: String,
    pub subject: String,
    pub body: String,
}

/// PURE: whether these two strings are a message at all.
///
/// Total and synchronous. The rule is a header's, not an address's: a header ends at the first line
/// break, so a `\r` or `\n` in `to` or `subject` ends that header and starts one nobody approved.
/// `Err` carries a reason fit to hand back to the caller.
///
/// Not an address validator (RFC 5322 disagrees with real mail servers): it only requires someone
/// to send to, around exactly one `@`.
pub fn validate(to: &str, subject: &str) -> Result<(), &'static str> {
    if to.contains(['\r', '\n']) {
        return Err("a recipient must not contain a line break");
    }
    if subject.contains(['\r', '\n']) {
        return Err("a subject must not contain a line break");
    }
    if to.is_empty() {
        return Err("a message needs somebody to send it to");
    }
    // Exactly one `@`, with something either side: zero is not an address, and with two this code
    // must not guess which half is the domain.
    match to.split_once('@') {
        Some((local, domain))
            if !local.is_empty() && !domain.is_empty() && !domain.contains('@') => {}
        _ => return Err("a recipient is a name and a domain either side of exactly one @"),
    }
    Ok(())
}

/// Why a message did not go.
///
/// Three variants, not a string: the route maps them to three status codes and `team.rs` writes the
/// sentence into a row.
#[derive(Debug)]
pub enum SendFailure {
    /// The request is not a message. The caller's mistake, and fixable by the caller.
    Invalid(&'static str),
    /// This daemon is not in a position to send one. **Nothing was attempted** — no submission host,
    /// or no key minted for the sidecar. The deployment is at fault rather than the caller.
    NotConfigured(&'static str),
    /// The sidecar was asked and something went wrong there. Bytes may have left this process.
    Sidecar(&'static str),
}

impl std::fmt::Display for SendFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(reason) | Self::NotConfigured(reason) | Self::Sidecar(reason) => {
                formatter.write_str(reason)
            }
        }
    }
}

/// Sends one message, or says which of the three ways it did not.
///
/// Shared by the route below and the teams pillar (which executes an approved `send_email` from
/// `team_tick`), so there is one answer to *whose key goes to the process that parses MIME written
/// by strangers*.
pub async fn send(state: &AppState, message: &SendRequest) -> Result<(), SendFailure> {
    validate(&message.to, &message.subject).map_err(SendFailure::Invalid)?;

    if state.email.smtp_host.trim().is_empty() {
        return Err(SendFailure::NotConfigured(
            "no submission host is configured — set smtp_host in ~/.nucleos/email.yaml",
        ));
    }

    // The sidecar's OWN key, and no fallback: `state.token` is the control token and must never go
    // to the process that parses MIME written by strangers.
    let Some(sidecar_token) = state.email.sidecar_token.as_deref() else {
        return Err(SendFailure::NotConfigured(
            "the email sidecar has no key of its own — it was not started",
        ));
    };

    let Ok(client) = reqwest::Client::builder().timeout(SEND_TIMEOUT).build() else {
        return Err(SendFailure::Sidecar("no http client could be built"));
    };
    // The same loopback address the attachment fetches use.
    let response = client
        .post(format!("http://{}/send", crate::sidecar::EMAIL_FETCH_ADDR))
        .bearer_auth(sidecar_token)
        .json(message)
        .send()
        .await;

    match response {
        Ok(response) if response.status().is_success() => Ok(()),
        // Both arms are the same answer on purpose: either way it did not go.
        _ => Err(SendFailure::Sidecar(
            "the email sidecar could not send the message",
        )),
    }
}

/// `POST /email/send` — Admin-only, and the only route in this daemon that cannot be undone.
///
/// - **400** — the request is not a message (`validate`); the caller's mistake.
/// - **503** — no submission host, or no key minted for the sidecar. Nothing was attempted; a
///   person fixes the deployment, a retry will not.
/// - **502** — the sidecar was asked and something went wrong there.
///
/// The last two are distinct on purpose: a 502 means bytes may have left this process.
pub async fn post_email_send(
    State(state): State<AppState>,
    Json(body): Json<SendRequest>,
) -> Response {
    match send(&state, &body).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(failure @ SendFailure::Invalid(_)) => {
            (StatusCode::BAD_REQUEST, failure.to_string()).into_response()
        }
        Err(failure @ SendFailure::NotConfigured(_)) => {
            (StatusCode::SERVICE_UNAVAILABLE, failure.to_string()).into_response()
        }
        // 502 and not 500: bytes may have left this process; `NotConfigured` is a different code.
        Err(failure @ SendFailure::Sidecar(_)) => {
            (StatusCode::BAD_GATEWAY, failure.to_string()).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Token;
    use crate::execution::runner::FakeCommandRunner;
    use crate::state::{AppState, EmailRuntime};
    use axum::Json;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use std::sync::Arc;

    /// A recipient and a subject are headers, and a header ends at the first line break.
    ///
    /// `to` and `subject` relay a model's output, the least trustworthy strings in the pillar. A
    /// `\r` or `\n` in either ENDS the header, so `"a@b.com\r\nBcc: …"` is a recipient the approver
    /// never saw. The sidecar refuses this too (`send.Build`); the duplication is deliberate, as
    /// this side answers 400 and a guard across a process boundary is one an in-process caller skips.
    ///
    /// The `@` rule: exactly one, as zero is not an address and two is a guess about the domain.
    #[test]
    fn a_header_break_in_a_recipient_or_subject_is_refused() {
        const REFUSED: &[(&str, &str, &str)] = &[
            // A carriage return, a newline, and the pair, in the recipient.
            ("a\r@b.com", "hello", "CR in the recipient"),
            ("a\n@b.com", "hello", "LF in the recipient"),
            ("a\r\n@b.com", "hello", "CRLF in the recipient"),
            (
                "a@b.com\r\nBcc: someone@else.example",
                "hello",
                "a smuggled Bcc header",
            ),
            // The same three in the subject, with an otherwise fine recipient.
            ("a@b.com", "hel\rlo", "CR in the subject"),
            ("a@b.com", "hel\nlo", "LF in the subject"),
            ("a@b.com", "hel\r\nlo", "CRLF in the subject"),
            (
                "a@b.com",
                "hello\r\nBcc: someone@else.example",
                "a smuggled Bcc header in the subject",
            ),
            // Nobody to send to.
            ("", "hello", "an empty recipient"),
            // Not exactly one `@`.
            ("a@b@c", "hello", "two at-signs"),
            ("a@b@c@d", "hello", "three at-signs"),
            ("noatsign", "hello", "no at-sign at all"),
            ("@", "hello", "an at-sign and nothing else"),
        ];

        for (to, subject, why) in REFUSED {
            assert!(
                validate(to, subject).is_err(),
                "{why}: validate({to:?}, {subject:?}) should have been refused"
            );
        }

        // The positive half: a `validate` that refused everything would pass every assertion above.
        assert!(
            validate("someone@example.com", "a perfectly ordinary subject").is_ok(),
            "an ordinary message must still go out"
        );
        // An empty subject is not a header injection. Terse is not malformed.
        assert!(
            validate("someone@example.com", "").is_ok(),
            "a subject nobody wrote is still a message"
        );
    }

    /// Minting failed, or startup never got that far: stop, do not substitute.
    ///
    /// `main.rs` mints the sidecar its own key so the MIME-parsing process never holds the control
    /// token. If the mint fails the sidecar never starts, and falling back to `state.token.0` would
    /// hand the full key to that process. So: 503, nothing attempted.
    ///
    /// `smtp_host` is set on purpose: an unconfigured host is the OTHER 503.
    #[tokio::test]
    async fn an_unminted_sidecar_token_is_service_unavailable_not_the_control_token() {
        let state = test_state(EmailRuntime {
            smtp_host: "smtp.example.com".to_string(),
            sidecar_token: None,
            ..EmailRuntime::default()
        })
        .await;

        let status = post_email_send(
            State(state),
            Json(SendRequest {
                to: "someone@example.com".to_string(),
                subject: "hello".to_string(),
                body: "a message a person would have typed".to_string(),
            }),
        )
        .await
        .into_response()
        .status();

        // 503 and not 502: a 502 would mean something went to the sidecar.
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "with no minted key the send must stop here, not fall back to the control token"
        );
    }

    async fn test_state(email: EmailRuntime) -> AppState {
        let pool = crate::testdb::fresh_pool().await;
        AppState {
            startup_config: Default::default(),
            // Recognisable on purpose: this is the value a fallback would reach for.
            token: Token("control-token".into()),
            pool,
            channels: Default::default(),
            runner: Arc::new(FakeCommandRunner::default()),
            triage_runner: None,
            local_triage_disabled: None,
            utility_model: None,
            assistants: std::sync::Arc::new(crate::assistants::NoAssistants),
            run_handles: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            run_messages: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            run_tails: Default::default(),
            fleet: Default::default(),
            turns: Default::default(),
            files_root: None,
            files_trash: None,
            workflow_library: None,
            machine_config_root: None,
            secrets: std::sync::Arc::new(crate::secrets::InMemorySecrets::default()),
            email: Arc::new(email),
            voice: Arc::new(crate::integrations::voice::VoiceRuntime::default()),
            browser: Arc::new(crate::browser::BrowserRuntime::disabled()),
            github: Arc::new(crate::integrations::github::GithubRuntime::default()),
            web: Arc::new(crate::integrations::web::WebRuntime::disabled()),
            quota: Arc::new(crate::quota::QuotaRuntime::disabled()),
            judge: Arc::new(crate::judge::JudgeRuntime::disabled()),
            calendar: Arc::new(crate::integrations::calendar::CalendarRuntime::default()),
            council: std::sync::Arc::new(crate::council::CouncilRuntime::default()),
            progress_timeout: crate::state::DEFAULT_PROGRESS_TIMEOUT,
            run_timeout: crate::state::DEFAULT_RUN_TIMEOUT,
        }
    }
}
