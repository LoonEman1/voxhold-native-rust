//! Login, token rotation and logout.
//!
//! The response shapes come from `internal/account/http/response.go` at the
//! pinned backend revision: login answers `{user,session}` and refresh answers
//! the bare `{token,expires_at}` pair. Neither method logs the token or the
//! response body.

use super::*;

/// The login answer: the user row and the session pair. The token is kept here
/// once and never logged.
#[derive(Clone, PartialEq, Eq)]
pub struct LoginSession {
    pub user_id: i64,
    pub username: String,
    pub token: String,
    pub expires_at: i64,
}

/// A derived `Debug` would print the credential; diagnostics only need the
/// shape. The token is always shown as `<redacted>`.
impl std::fmt::Debug for LoginSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginSession")
            .field("user_id", &self.user_id)
            .field("username", &self.username)
            .field("token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// The `POST /api/v1/auth/refresh` answer, top-level `{token,expires_at}`.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionUpdate {
    pub token: String,
    pub expires_at: i64,
}

impl std::fmt::Debug for SessionUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionUpdate")
            .field("token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

pub const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
pub const WS_READY_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WsTimeouts {
    pub connect: Duration,
    pub ready: Duration,
}

impl Default for WsTimeouts {
    fn default() -> Self {
        Self {
            connect: WS_CONNECT_TIMEOUT,
            ready: WS_READY_TIMEOUT,
        }
    }
}

impl VoiceSocket {
    pub async fn send(&mut self, kind: &str, data: Value, id: Option<&str>) -> Result<()> {
        let mut v = json!({"type":kind,"data":data});
        if let Some(id) = id.filter(|s| !s.is_empty()) {
            v["request_id"] = json!(id);
        }
        tokio::time::timeout(
            Duration::from_secs(8),
            self.socket
                .send(tokio_tungstenite::tungstenite::Message::Text(
                    v.to_string().into(),
                )),
        )
        .await
        .map_err(|_| Error::Network)?
        .map_err(|e| Error::WebSocket(e.to_string()))
    }

    pub async fn refresh_auth(&mut self, token: &str, request_id: Option<&str>) -> Result<()> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return Err(Error::InvalidResponse("Пустой токен сессии."));
        }
        self.send("auth.refresh", json!({"token": trimmed}), request_id)
            .await
    }

    pub fn is_auth_refreshed(event: &RealtimeEvent, request_id: Option<&str>) -> bool {
        event.kind == "auth.refreshed"
            && request_id.is_none_or(|id| event.request_id.is_empty() || event.request_id == id)
    }

    pub fn is_unauthorized_error(event: &RealtimeEvent) -> Option<&str> {
        if event.kind == "error" && is_terminal_auth_error_code(event.data["code"].as_str()) {
            Some(
                event.data["message"]
                    .as_str()
                    .unwrap_or("invalid or expired session"),
            )
        } else {
            None
        }
    }

    pub async fn wait_ready(&mut self) -> Result<RealtimeEvent> {
        self.wait_ready_within(WS_READY_TIMEOUT).await
    }

    pub async fn wait_ready_within(&mut self, timeout: Duration) -> Result<RealtimeEvent> {
        let ready = tokio::time::timeout(timeout, self.read())
            .await
            .map_err(|_| Error::Network)??;
        if let Some(reason) = Self::is_unauthorized_error(&ready) {
            return Err(Error::WebSocketTerminal {
                reason: reason.to_owned(),
                user_message: ws_unauthorized_message(),
            });
        }
        if ready.kind != "ready" {
            return Err(Error::InvalidResponse(
                "Сервер не подтвердил WebSocket-сессию.",
            ));
        }
        Ok(ready)
    }

    pub async fn read(&mut self) -> Result<RealtimeEvent> {
        loop {
            let m = self
                .socket
                .next()
                .await
                .ok_or(Error::Network)?
                .map_err(|e| Error::WebSocket(e.to_string()))?;
            match m {
                tokio_tungstenite::tungstenite::Message::Text(s) => {
                    return Ok(serde_json::from_str(&s)?)
                }
                tokio_tungstenite::tungstenite::Message::Binary(b) => {
                    return Ok(serde_json::from_slice(&b)?)
                }
                tokio_tungstenite::tungstenite::Message::Close(frame) => {
                    return Err(close_frame_error(frame.as_ref()))
                }
                _ => {}
            }
        }
    }

    pub async fn close(&mut self) -> Result<()> {
        self.socket
            .close(None)
            .await
            .map_err(|e| Error::WebSocket(e.to_string()))
    }
}

/// Disposition of a WebSocket close frame (in particular `1008` Policy Violation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WsCloseDisposition {
    /// The server permanently invalidated this session or account. Reconnecting
    /// with the same credential cannot succeed; the client must stop
    /// reconnecting and transition the session out with `user_message`.
    Terminal {
        reason: String,
        user_message: &'static str,
    },
    /// A transient policy, rate-limit, or transport close (such as
    /// `event rate limit exceeded`). The client keeps the session and
    /// reconnects with backoff.
    Retryable { code: Option<u16>, reason: String },
}

/// Classify a WebSocket close frame according to the v2.7.3 backend contract.
pub fn classify_ws_close(code: Option<u16>, reason: &str) -> WsCloseDisposition {
    let normalized = reason.trim();
    if code == Some(1008) {
        let user_message = match normalized {
            "account banned" => Some("Аккаунт заблокирован."),
            "account deleted" => Some("Аккаунт удалён."),
            "session expired" => Some("Сессия истекла. Войдите снова."),
            "session revoked" => Some("Сессия завершена. Войдите снова."),
            "session expired or revoked" => Some("Сессия истекла или завершена. Войдите снова."),
            "invalid or expired session" => {
                Some("Сессия недействительна или истекла. Войдите снова.")
            }
            "authentication required"
            | "authentication must be the first event"
            | "invalid authentication payload"
            | "session token is required" => Some("Сессия недействительна. Войдите снова."),
            _ => None,
        };
        if let Some(user_message) = user_message {
            return WsCloseDisposition::Terminal {
                reason: normalized.to_owned(),
                user_message,
            };
        }
    }
    WsCloseDisposition::Retryable {
        code,
        reason: normalized.to_owned(),
    }
}

pub fn is_terminal_auth_error_code(code: Option<&str>) -> bool {
    code == Some("unauthorized")
}

pub(crate) fn ws_unauthorized_message() -> &'static str {
    "Сессия недействительна или истекла. Войдите снова."
}

pub(crate) fn close_frame_error(
    frame: Option<&tokio_tungstenite::tungstenite::protocol::CloseFrame<'_>>,
) -> Error {
    let code = frame.map(|f| u16::from(f.code));
    let reason = frame.map(|f| f.reason.as_ref()).unwrap_or("");
    match classify_ws_close(code, reason) {
        WsCloseDisposition::Terminal {
            reason,
            user_message,
        } => Error::WebSocketTerminal {
            reason,
            user_message,
        },
        WsCloseDisposition::Retryable { .. } => Error::Network,
    }
}

pub(crate) fn is_account_revoked_reason(reason: &str) -> bool {
    matches!(reason.trim(), "account banned" | "account deleted")
}

/// Bounded exponential backoff with deterministic proportional jitter for
/// transient WS reconnects: 500ms..5s for the first 15 attempts, then up to 30s.
pub fn ws_reconnect_delay(attempt: u32, seed: u64) -> Duration {
    let base_ms: u64 = if attempt < 15 {
        500u64
            .saturating_mul(1u64.checked_shl(attempt).unwrap_or(u64::MAX))
            .min(5_000)
    } else {
        let shift = (attempt - 15).min(10);
        5_000u64
            .saturating_mul(1u64.checked_shl(shift).unwrap_or(u64::MAX))
            .min(24_000)
    };
    let jitter_span = (base_ms / 4).max(250);
    let mut x = seed
        ^ (u64::from(attempt)
            .wrapping_add(1)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15));
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    Duration::from_millis(base_ms + (x % (jitter_span + 1)))
}

/// Credentials and the 401 signal shared by every clone of one client.
///
/// The token is interior-mutable on purpose: a rotation must reach the request
/// clones held by attachments, search, recordings and the voice panel without
/// rebuilding them. `unauthorized` keeps the token that the refused request
/// actually sent, so the application can tell a late 401 from an old token
/// apart from one that belongs to the current session.
pub(crate) struct AuthShared {
    token: std::sync::Mutex<std::sync::Arc<str>>,
    token_version: tokio::sync::watch::Sender<u64>,
    retry_after: std::sync::Mutex<Option<u64>>,
    refresh_in_flight: std::sync::atomic::AtomicBool,
    /// Bounded queue of refused tokens in arrival order. Keeping more than one
    /// matters when a current-token 401 and a late old-token 401 land inside the
    /// same application tick; the old one must not hide the current one.
    unauthorized: std::sync::Mutex<std::collections::VecDeque<String>>,
    unauthorized_notify: std::sync::Arc<tokio::sync::Notify>,
}

impl Default for AuthShared {
    fn default() -> Self {
        let (token_version, _) = tokio::sync::watch::channel(0);
        Self {
            token: std::sync::Mutex::new(std::sync::Arc::from("")),
            token_version,
            retry_after: std::sync::Mutex::new(None),
            refresh_in_flight: std::sync::atomic::AtomicBool::new(false),
            unauthorized: std::sync::Mutex::new(std::collections::VecDeque::new()),
            unauthorized_notify: std::sync::Arc::new(tokio::sync::Notify::new()),
        }
    }
}

const UNAUTHORIZED_QUEUE: usize = 8;

impl AuthShared {
    fn lock_token(&self) -> std::sync::MutexGuard<'_, std::sync::Arc<str>> {
        self.token
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_unauthorized(&self) -> std::sync::MutexGuard<'_, std::collections::VecDeque<String>> {
        self.unauthorized
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn token(&self) -> std::sync::Arc<str> {
        self.lock_token().clone()
    }

    pub(crate) fn set_token(&self, token: String) {
        let changed = {
            let mut guard = self.lock_token();
            if guard.as_ref() == token.as_str() {
                false
            } else {
                *guard = std::sync::Arc::from(token);
                true
            }
        };
        if changed {
            self.token_version
                .send_modify(|version| *version = version.wrapping_add(1));
        }
    }

    pub(crate) fn subscribe_token(&self) -> tokio::sync::watch::Receiver<u64> {
        self.token_version.subscribe()
    }

    pub(crate) fn token_version(&self) -> u64 {
        *self.token_version.borrow()
    }

    pub(crate) fn set_retry_after(&self, seconds: Option<u64>) {
        *self
            .retry_after
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = seconds;
    }

    pub(crate) fn take_retry_after(&self) -> Option<u64> {
        self.retry_after
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    pub(crate) fn set_refresh_in_flight(&self, in_flight: bool) {
        self.refresh_in_flight
            .store(in_flight, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn is_refresh_in_flight(&self) -> bool {
        self.refresh_in_flight
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn note_unauthorized(&self, token: &str) {
        if token.is_empty() {
            return;
        }
        {
            let mut queue = self.lock_unauthorized();
            if queue.len() >= UNAUTHORIZED_QUEUE {
                queue.pop_front();
            }
            queue.push_back(token.to_owned());
        }
        self.unauthorized_notify.notify_one();
    }

    pub(crate) fn take_unauthorized(&self) -> Option<String> {
        self.lock_unauthorized().pop_front()
    }

    /// The oldest refusal without removing it. The application peeks before
    /// deciding whether the event may be applied: a 401 of the current token
    /// that arrives during its own rotation must survive until the refresh
    /// answer settles the session.
    pub(crate) fn peek_unauthorized(&self) -> Option<String> {
        self.lock_unauthorized().front().cloned()
    }
}

impl Client {
    /// Rotate the token for this client and every clone made from it.
    pub fn set_token(&mut self, token: String) {
        self.auth.set_token(token);
    }

    pub fn token(&self) -> String {
        self.auth.token().to_string()
    }

    /// Watch stream incremented whenever the shared token changes.
    pub fn subscribe_token_updates(&self) -> tokio::sync::watch::Receiver<u64> {
        self.auth.subscribe_token()
    }

    /// Wake signal fired whenever a `401` refusal is queued.
    pub fn subscribe_unauthorized(&self) -> std::sync::Arc<tokio::sync::Notify> {
        self.auth.unauthorized_notify.clone()
    }

    /// Monotonic version of the shared token.
    pub fn token_version(&self) -> u64 {
        self.auth.token_version()
    }

    /// Take the latest HTTP 429 `Retry-After` delay in seconds, if provided.
    pub fn take_retry_after(&self) -> Option<u64> {
        self.auth.take_retry_after()
    }

    /// Mark whether an HTTP token rotation is currently in flight.
    pub fn set_refresh_in_flight(&self, in_flight: bool) {
        self.auth.set_refresh_in_flight(in_flight);
    }

    pub fn is_refresh_in_flight(&self) -> bool {
        self.auth.is_refresh_in_flight()
    }

    /// Wait briefly for an in-flight HTTP token rotation when a non-ban/delete
    /// terminal WS close arrives (backend revokes the old token synchronously
    /// before answering `/auth/refresh`). Returns `true` if a new token arrived.
    pub async fn wait_for_rotation_if_in_flight(
        &self,
        token_rx: &mut tokio::sync::watch::Receiver<u64>,
        reason: &str,
    ) -> bool {
        if is_account_revoked_reason(reason) || !self.is_refresh_in_flight() {
            return false;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while self.is_refresh_in_flight() && tokio::time::Instant::now() < deadline {
            if matches!(
                tokio::time::timeout(Duration::from_millis(100), token_rx.changed()).await,
                Ok(Ok(()))
            ) {
                let _ = token_rx.borrow_and_update();
                return true;
            }
        }
        if token_rx.has_changed().unwrap_or(false) {
            let _ = token_rx.borrow_and_update();
            return true;
        }
        false
    }

    pub async fn open_voice_socket(&self) -> Result<VoiceSocket> {
        Ok(self.open_voice_socket_with_token().await?.0)
    }

    /// Open the voice socket and return the exact token the `auth` event sent.
    ///
    /// A rotation may replace the shared token between the connect and the
    /// read of `Client::token()`. The caller must compare a later refused
    /// close with the credential this socket really authorized with, not with
    /// whatever the client holds now. The returned token is a credential: it
    /// is never logged.
    pub async fn open_voice_socket_with_token(&self) -> Result<(VoiceSocket, String)> {
        self.open_voice_socket_with_timeout(WS_CONNECT_TIMEOUT)
            .await
    }

    pub async fn open_voice_socket_with_timeout(
        &self,
        connect_timeout: Duration,
    ) -> Result<(VoiceSocket, String)> {
        let mut u = self.url("/api/v1/ws")?;
        u.set_scheme(if u.scheme() == "https" { "wss" } else { "ws" })
            .map_err(|_| Error::InvalidOrigin)?;
        let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
            max_message_size: Some(1 << 20),
            max_frame_size: Some(1 << 20),
            ..Default::default()
        };
        let (socket, _) = tokio::time::timeout(
            connect_timeout,
            tokio_tungstenite::connect_async_with_config(u.as_str(), Some(config), true),
        )
        .await
        .map_err(|_| Error::Network)?
        .map_err(|e| Error::WebSocket(e.to_string()))?;
        let token = self.auth.token();
        let mut s = VoiceSocket { socket };
        s.send(
            "auth",
            json!({"token":token.as_ref(),"multi_streams":true}),
            None,
        )
        .await?;
        Ok((s, token.to_string()))
    }

    /// Canonical origin without a trailing slash or default port; the login
    /// screen shows this value and the session records it.
    pub fn origin(&self) -> String {
        self.base.origin().ascii_serialization()
    }

    /// Take the token of the latest refused request (`401`). A late answer from
    /// a token that was already rotated away is still reported with that old
    /// token; the caller decides whether it still matches the session.
    pub fn take_unauthorized(&self) -> Option<String> {
        self.auth.take_unauthorized()
    }

    /// The oldest refused token without consuming it, so a caller can defer a
    /// `401` that belongs to a rotation still in flight.
    pub fn peek_unauthorized(&self) -> Option<String> {
        self.auth.peek_unauthorized()
    }

    /// `POST /api/v1/auth/login`. The answer is `{user,session}`; `expires_at`
    /// is Unix seconds. Nothing from the response is logged and the token is
    /// installed only after every required field was validated.
    pub async fn login(&mut self, username: &str, password: &str) -> Result<LoginSession> {
        let v: Value = self
            .request(
                Method::POST,
                "/api/v1/auth/login",
                Some(json!({"username":username,"password":password})),
            )
            .await?;
        let invalid = || Error::InvalidResponse("Сервер не вернул сессию.");
        let user_id = v["user"]["id"]
            .as_i64()
            .filter(|id| *id > 0)
            .ok_or_else(invalid)?;
        let username = v["user"]["username"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .ok_or_else(invalid)?;
        let token = v["session"]["token"]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or_else(invalid)?;
        let expires_at = v["session"]["expires_at"]
            .as_i64()
            .filter(|value| *value > 0)
            .ok_or_else(invalid)?;
        self.auth.set_token(token.clone());
        Ok(LoginSession {
            user_id,
            username,
            token,
            expires_at,
        })
    }

    /// `POST /api/v1/auth/refresh`. The backend rotates (revokes the old token
    /// and issues a new one), so this method never changes the local token:
    /// the owner must compare the generation first and apply the pair through
    /// `Session::apply_rotation`. A missing field is a format error and leaves
    /// the current session untouched.
    pub async fn refresh(&self) -> Result<SessionUpdate> {
        let v: Value = self
            .request(Method::POST, "/api/v1/auth/refresh", None)
            .await?;
        parse_session_update(v)
    }

    /// Refresh an explicit bearer token reusing this client's connection pool.
    pub async fn refresh_token(&self, token: &str) -> Result<SessionUpdate> {
        let bytes = self
            .bytes_with_token(Method::POST, "/api/v1/auth/refresh", token, None, 4 << 20)
            .await?;
        let v: Value = serde_json::from_slice(&bytes)?;
        parse_session_update(v)
    }

    /// `POST /api/v1/auth/logout` revokes the bearer token that this client
    /// holds. Callers end the local session first and treat the request as
    /// best effort.
    pub async fn logout(&self) -> Result<()> {
        self.action(Method::POST, "/api/v1/auth/logout", None).await
    }

    /// Revoke an explicit bearer token reusing this client's connection pool.
    pub async fn logout_token(&self, token: &str) -> Result<()> {
        self.bytes_with_token(Method::POST, "/api/v1/auth/logout", token, None, 4 << 20)
            .await?;
        Ok(())
    }
}

fn parse_session_update(v: Value) -> Result<SessionUpdate> {
    let invalid = || Error::InvalidResponse("Сервер не вернул сессию.");
    let token = v["token"]
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(invalid)?;
    let expires_at = v["expires_at"]
        .as_i64()
        .filter(|value| *value > 0)
        .ok_or_else(invalid)?;
    Ok(SessionUpdate { token, expires_at })
}

#[cfg(test)]
mod session_tests {
    use super::*;

    #[test]
    fn diagnostics_never_print_the_token() {
        let login = LoginSession {
            user_id: 7,
            username: "neva".into(),
            token: "token-secret".into(),
            expires_at: 1_700_003_600,
        };
        let debug = format!("{login:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("token-secret"), "{debug}");

        let update = SessionUpdate {
            token: "token-secret".into(),
            expires_at: 1_700_007_200,
        };
        let debug = format!("{update:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("token-secret"), "{debug}");
    }

    #[test]
    fn a_peeked_refusal_is_kept_until_it_is_taken() {
        let client = Client::new("http://127.0.0.1:1").expect("origin");
        client.auth.note_unauthorized("token-1");
        client.auth.note_unauthorized("token-2");
        assert_eq!(client.peek_unauthorized().as_deref(), Some("token-1"));
        assert_eq!(client.peek_unauthorized().as_deref(), Some("token-1"));
        assert_eq!(client.take_unauthorized().as_deref(), Some("token-1"));
        assert_eq!(client.peek_unauthorized().as_deref(), Some("token-2"));
        assert_eq!(client.take_unauthorized().as_deref(), Some("token-2"));
        assert_eq!(client.peek_unauthorized(), None);
    }
}
