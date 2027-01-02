//! The node side of the link: joining a central with a pairing code and holding the credential
//! that comes out of it. The session lives in the OS credential store (never in the database, never
//! in a log); `schema_meta` only records which origin this node is linked to.

use std::time::Duration;

use reqwest::header::{COOKIE, HeaderMap, HeaderValue, ORIGIN, SET_COOKIE};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::role::{self, Role};
use super::rules::{self, Rules};
use super::{LINK_KEY, PROTOCOL_VERSION, SESSION_REFUSED_KEY, meta_get, meta_set};

/// The credential-store key holding the serialized [`NodeLink`].
pub const CREDENTIAL_KEY: &str = "central-node-link";

/// The cookie the gateway sets on a successful pairing.
const SESSION_COOKIE: &str = "__Host-nucleos_session";
const CSRF_HEADER: &str = "X-Nucleos-Csrf";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Where this node is linked and the session it holds there.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NodeLink {
    pub origin: String,
    pub session: String,
}

// The session is a credential: `Debug` never prints it.
impl std::fmt::Debug for NodeLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeLink")
            .field("origin", &self.origin)
            .field("session", &"<redacted>")
            .finish()
    }
}

/// Where the node keeps its link between runs.
pub trait NodeCredentials: Send + Sync {
    fn load(&self) -> Result<Option<NodeLink>, String>;
    fn store(&self, link: &NodeLink) -> Result<(), String>;
    fn forget(&self) -> Result<(), String>;
}

/// The real one: the OS credential store, one entry holding the link as JSON.
pub struct OsNodeCredentials;

impl NodeCredentials for OsNodeCredentials {
    fn load(&self) -> Result<Option<NodeLink>, String> {
        let Some(text) = crate::secrets::load_secret(CREDENTIAL_KEY).map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|_| "the stored node link is unreadable".to_owned())
    }

    fn store(&self, link: &NodeLink) -> Result<(), String> {
        let text = serde_json::to_string(link).map_err(|e| e.to_string())?;
        crate::secrets::store_secret(CREDENTIAL_KEY, &text).map_err(|e| e.to_string())
    }

    fn forget(&self) -> Result<(), String> {
        crate::secrets::delete_secret(CREDENTIAL_KEY).map_err(|e| e.to_string())
    }
}

/// Write-side adapter over the daemon's `SecretStore` (which by design cannot read a secret back):
/// the join and unjoin routes only store and forget. `load` is refused: the pusher reads the link
/// through [`OsNodeCredentials`].
pub struct StoreCredentials<'a>(pub &'a dyn crate::secrets::SecretStore);

impl NodeCredentials for StoreCredentials<'_> {
    fn load(&self) -> Result<Option<NodeLink>, String> {
        Err("the secret store cannot read the node link back".to_owned())
    }

    fn store(&self, link: &NodeLink) -> Result<(), String> {
        let text = serde_json::to_string(link).map_err(|e| e.to_string())?;
        self.0.store(CREDENTIAL_KEY, &text)
    }

    fn forget(&self) -> Result<(), String> {
        self.0.forget(CREDENTIAL_KEY)
    }
}

/// For tests: the link in a mutex.
#[derive(Default)]
pub struct InMemoryNodeCredentials {
    link: std::sync::Mutex<Option<NodeLink>>,
}

impl NodeCredentials for InMemoryNodeCredentials {
    fn load(&self) -> Result<Option<NodeLink>, String> {
        Ok(self.link.lock().unwrap().clone())
    }

    fn store(&self, link: &NodeLink) -> Result<(), String> {
        *self.link.lock().unwrap() = Some(link.clone());
        Ok(())
    }

    fn forget(&self) -> Result<(), String> {
        *self.link.lock().unwrap() = None;
        Ok(())
    }
}

/// The central this machine is linked to.
pub async fn origin(pool: &SqlitePool) -> sqlx::Result<Option<String>> {
    meta_get(pool, LINK_KEY).await
}

/// Records whether the central still accepts this node's session. Writes only on a change, because
/// the sender says it on every exchange.
pub async fn note_session_refused(pool: &SqlitePool, refused: bool) -> sqlx::Result<()> {
    if session_refused(pool).await? == refused {
        return Ok(());
    }
    if refused {
        return meta_set(pool, SESSION_REFUSED_KEY, "1").await;
    }
    sqlx::query("DELETE FROM schema_meta WHERE key = ?")
        .bind(SESSION_REFUSED_KEY)
        .execute(pool)
        .await?;
    Ok(())
}

/// Whether the central last answered this node's session with 401.
pub async fn session_refused(pool: &SqlitePool) -> sqlx::Result<bool> {
    Ok(meta_get(pool, SESSION_REFUSED_KEY).await?.is_some())
}

/// What a successful join leaves behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinOutcome {
    pub origin: String,
    pub rules: Rules,
}

#[derive(Debug)]
pub enum JoinError {
    /// The address is not a plain `https://host[:port]` origin.
    InvalidOrigin,
    /// The gateway could not be reached.
    Unreachable(String),
    /// The gateway refused the code (any non-success status).
    PairingRefused(u16),
    /// The pairing succeeded but no session cookie came with it.
    NoSession,
    /// The central refused the hello (status), or its answer was not the rules.
    HelloRefused(u16),
    Credentials(String),
    Storage(sqlx::Error),
}

impl std::fmt::Display for JoinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidOrigin => {
                f.write_str("the central address must be a plain https:// origin")
            }
            Self::Unreachable(why) => write!(f, "the central could not be reached: {why}"),
            Self::PairingRefused(status) => write!(f, "the central refused the code ({status})"),
            Self::NoSession => f.write_str("the central did not issue a session"),
            Self::HelloRefused(status) => write!(f, "the central refused the hello ({status})"),
            Self::Credentials(why) => write!(f, "the credential store failed: {why}"),
            Self::Storage(error) => write!(f, "storage: {error}"),
        }
    }
}

impl std::error::Error for JoinError {}

impl From<sqlx::Error> for JoinError {
    fn from(error: sqlx::Error) -> Self {
        Self::Storage(error)
    }
}

/// The client every call of this module uses: a redirect is never followed, because a followed one
/// could carry the session to an origin it was not issued for.
pub fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|error| format!("could not start the network client: {error}"))
}

/// Reduces what the owner typed to `https://host[:port]`, or refuses it. Same rule as the shell's
/// `machines.rs`, copied: plain http is allowed only to loopback and only under test.
pub fn canonical_origin(origin: &str) -> Result<String, JoinError> {
    let url = url::Url::parse(origin.trim()).map_err(|_| JoinError::InvalidOrigin)?;
    let host = url.host_str().ok_or(JoinError::InvalidOrigin)?;
    #[cfg(test)]
    let scheme_ok = url.scheme() == "https" || (url.scheme() == "http" && host == "127.0.0.1");
    #[cfg(not(test))]
    let scheme_ok = url.scheme() == "https";
    let bare = url.username().is_empty()
        && url.password().is_none()
        && matches!(url.path(), "" | "/")
        && url.query().is_none()
        && url.fragment().is_none();
    if !scheme_ok || !bare || host.is_empty() {
        return Err(JoinError::InvalidOrigin);
    }
    Ok(url.origin().ascii_serialization())
}

fn session_from_headers(headers: &HeaderMap) -> Option<String> {
    let prefix = format!("{SESSION_COOKIE}=");
    headers.get_all(SET_COOKIE).iter().find_map(|value| {
        value
            .to_str()
            .ok()?
            .split(';')
            .next()?
            .trim()
            .strip_prefix(prefix.as_str())
            .filter(|session| !session.is_empty())
            .map(ToOwned::to_owned)
    })
}

/// The headers every call to the gateway carries: its `Origin` and the CSRF marker, plus the
/// session cookie once there is one (marked sensitive, so it is never printed).
fn gateway_headers(origin: &str, session: Option<&str>) -> Result<HeaderMap, JoinError> {
    let mut headers = HeaderMap::new();
    headers.insert(
        ORIGIN,
        HeaderValue::from_str(origin).map_err(|_| JoinError::InvalidOrigin)?,
    );
    headers.insert(CSRF_HEADER, HeaderValue::from_static("1"));
    if let Some(session) = session {
        let mut cookie = HeaderValue::from_str(&format!("{SESSION_COOKIE}={session}"))
            .map_err(|_| JoinError::NoSession)?;
        cookie.set_sensitive(true);
        headers.insert(COOKIE, cookie);
    }
    Ok(headers)
}

/// The headers of a node's steady-state calls through the gateway: the CSRF marker and the session
/// cookie, and deliberately NO `Origin`. The remote gateway (`sidecars/remote/serve/security.go`)
/// rejects only an `Origin` that is present and wrong, and a native client has no page origin to
/// state, so sending none is the correct form.
pub(super) fn node_headers(session: &str) -> Result<HeaderMap, ()> {
    let mut headers = HeaderMap::new();
    headers.insert(CSRF_HEADER, HeaderValue::from_static("1"));
    let mut cookie =
        HeaderValue::from_str(&format!("{SESSION_COOKIE}={session}")).map_err(|_| ())?;
    cookie.set_sensitive(true);
    headers.insert(COOKIE, cookie);
    Ok(headers)
}

/// Joins a central: exchanges the pairing `code` for a session, keeps the session in `creds`, says
/// hello with this machine's id and protocol, then records the rules it got back (as a copy, never
/// as authored rules), the origin and the `node` role. Nothing is left behind when a step fails:
/// the credential is forgotten again if the hello does not go through.
pub async fn join(
    pool: &SqlitePool,
    creds: &dyn NodeCredentials,
    http: &reqwest::Client,
    origin: &str,
    code: &str,
) -> Result<JoinOutcome, JoinError> {
    let origin = canonical_origin(origin)?;

    let paired = http
        .post(format!("{origin}/auth/pair"))
        .headers(gateway_headers(&origin, None)?)
        .json(&serde_json::json!({ "code": code }))
        .send()
        .await
        .map_err(|error| JoinError::Unreachable(error.without_url().to_string()))?;
    if !paired.status().is_success() {
        return Err(JoinError::PairingRefused(paired.status().as_u16()));
    }
    let session = session_from_headers(paired.headers()).ok_or(JoinError::NoSession)?;

    creds
        .store(&NodeLink {
            origin: origin.clone(),
            session: session.clone(),
        })
        .map_err(JoinError::Credentials)?;

    match hello(pool, http, &origin, &session).await {
        Ok(received) => {
            rules::store_copy(pool, &received).await?;
            meta_set(pool, LINK_KEY, &origin).await?;
            role::set(pool, Role::Node).await?;
            note_session_refused(pool, false).await?;
            // A new or restored central knows none of this node's projects: announce them again.
            super::registry::reset_descriptors(pool).await?;
            // Its context sequence may restart lower: pull every project from the start.
            sqlx::query("DELETE FROM context_cursor")
                .execute(pool)
                .await?;
            // What this machine already holds (runs, devtime, quota, workflow records) is replicated
            // once now; the triggers only see the changes from here on.
            super::outbox::enqueue_history(pool).await?;
            Ok(JoinOutcome {
                origin,
                rules: received,
            })
        }
        Err(error) => {
            // The pairing is spent either way; do not keep a credential for a link that was not made.
            let _ = creds.forget();
            Err(error)
        }
    }
}

async fn hello(
    pool: &SqlitePool,
    http: &reqwest::Client,
    origin: &str,
    session: &str,
) -> Result<Rules, JoinError> {
    let machine_id = crate::machine_id::get_or_create(pool).await?;
    let response = http
        .post(format!("{origin}/api/central/hello"))
        .headers(gateway_headers(origin, Some(session))?)
        .json(&serde_json::json!({ "machine_id": machine_id, "protocol": PROTOCOL_VERSION }))
        .send()
        .await
        .map_err(|error| JoinError::Unreachable(error.without_url().to_string()))?;
    let status = response.status();
    if !status.is_success() {
        return Err(JoinError::HelloRefused(status.as_u16()));
    }
    response
        .json::<Rules>()
        .await
        .map_err(|_| JoinError::HelloRefused(status.as_u16()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::http::{HeaderMap as AxumHeaders, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;

    fn rules() -> Rules {
        Rules {
            protocol: PROTOCOL_VERSION,
            min_protocol: PROTOCOL_VERSION,
            max_protocol: PROTOCOL_VERSION,
            workflow_bundle: "bundle".to_owned(),
            central_machine_id: "central-1".to_owned(),
        }
    }

    /// A local stand-in for the gateway: `/auth/pair` answers `pair_status` (with the session cookie
    /// when it is a success) and `/api/central/hello` answers the rules to a request that carries
    /// that cookie. Returns its origin.
    async fn gateway(pair_status: StatusCode) -> String {
        let app = Router::new()
            .route(
                "/auth/pair",
                post(move || async move {
                    if pair_status.is_success() {
                        (
                            pair_status,
                            [(
                                "set-cookie",
                                "__Host-nucleos_session=sess-1; Path=/; Secure; HttpOnly",
                            )],
                            "{}",
                        )
                            .into_response()
                    } else {
                        (pair_status, "{}").into_response()
                    }
                }),
            )
            .route(
                "/api/central/hello",
                post(|headers: AxumHeaders| async move {
                    let cookie = headers
                        .get("cookie")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    if cookie == "__Host-nucleos_session=sess-1" {
                        (StatusCode::OK, axum::Json(rules())).into_response()
                    } else {
                        (StatusCode::UNAUTHORIZED, "{}").into_response()
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://127.0.0.1:{port}")
    }

    #[tokio::test]
    async fn join_stores_the_link_and_marks_the_role_node() {
        let pool = crate::testdb::fresh_pool().await;
        let origin = gateway(StatusCode::OK).await;
        let creds = InMemoryNodeCredentials::default();
        let outcome = join(&pool, &creds, &client().unwrap(), &origin, "ABCDE-FGHIJ")
            .await
            .unwrap();
        assert_eq!(outcome.origin, origin);
        assert_eq!(outcome.rules, rules());
        assert_eq!(
            creds.load().unwrap(),
            Some(NodeLink {
                origin: origin.clone(),
                session: "sess-1".to_owned()
            })
        );
        assert_eq!(role::get(&pool).await.unwrap(), Role::Node);
        assert_eq!(rules::stored_copy(&pool).await, Some(rules()));
        assert_eq!(
            super::super::meta_get(&pool, LINK_KEY).await.unwrap(),
            Some(origin)
        );
    }

    #[tokio::test]
    async fn joining_queues_the_history_the_node_already_holds() {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query("INSERT INTO runs (prompt, status, created_at) VALUES ('p', 'done', 't')")
            .execute(&pool)
            .await
            .unwrap();
        let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(before, 0, "nothing is queued before the join");
        let origin = gateway(StatusCode::OK).await;
        let creds = InMemoryNodeCredentials::default();
        join(&pool, &creds, &client().unwrap(), &origin, "ABCDE-FGHIJ")
            .await
            .unwrap();
        let kinds: Vec<String> = sqlx::query_scalar("SELECT kind FROM outbox WHERE kind = 'runs'")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(kinds.len(), 1);
    }

    #[tokio::test]
    async fn joining_clears_the_context_cursors() {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query("INSERT INTO context_cursor (project_uid, after_seq) VALUES ('uid-1', 40)")
            .execute(&pool)
            .await
            .unwrap();
        let origin = gateway(StatusCode::OK).await;
        let creds = InMemoryNodeCredentials::default();
        join(&pool, &creds, &client().unwrap(), &origin, "ABCDE-FGHIJ")
            .await
            .unwrap();
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM context_cursor")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn a_failed_pairing_stores_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        let origin = gateway(StatusCode::UNAUTHORIZED).await;
        let creds = InMemoryNodeCredentials::default();
        let error = join(&pool, &creds, &client().unwrap(), &origin, "ABCDE-FGHIJ")
            .await
            .unwrap_err();
        assert!(matches!(error, JoinError::PairingRefused(401)), "{error}");
        assert_eq!(creds.load().unwrap(), None);
        assert_eq!(role::get(&pool).await.unwrap(), Role::Unset);
        assert_eq!(rules::stored_copy(&pool).await, None);
    }

    #[test]
    fn the_origin_is_reduced_and_anything_else_refused() {
        assert_eq!(
            canonical_origin("https://tower.example/").unwrap(),
            "https://tower.example"
        );
        assert!(canonical_origin("http://tower.example").is_err());
        assert!(canonical_origin("https://tower.example/path").is_err());
        assert!(canonical_origin("https://user@tower.example").is_err());
    }

    #[test]
    fn the_session_never_shows_in_debug() {
        let link = NodeLink {
            origin: "https://tower.example".to_owned(),
            session: "secret-value".to_owned(),
        };
        assert!(!format!("{link:?}").contains("secret-value"));
    }
}
