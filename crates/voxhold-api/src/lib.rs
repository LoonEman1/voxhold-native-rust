mod channel;
mod client_extra;
mod conversations;
mod recordings;
mod session;
pub use conversations::{
    valid_cursor, ConversationNotification, ConversationPage, ConversationSearchHit,
    ConversationSearchPage, MAX_LIMIT, MAX_NAME_RUNES, MAX_QUERY_RUNES, MAX_USERS,
};
use futures_util::{SinkExt, StreamExt};
pub use recordings::{
    Recording, RecordingList, RECORDING_DELETED, RECORDING_FAILED, RECORDING_LOCAL_ONLY,
    RECORDING_READY, RECORDING_STARTED, RECORDING_UPLOADING,
};
use reqwest::{Method, Url};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use session::is_account_revoked_reason;
use session::AuthShared;
pub use session::{
    classify_ws_close, is_terminal_auth_error_code, ws_reconnect_delay, LoginSession,
    SessionUpdate, WsCloseDisposition, WsTimeouts, WS_CONNECT_TIMEOUT, WS_READY_TIMEOUT,
};
use std::{fmt, net::IpAddr, time::Duration};

#[derive(Debug)]
pub enum Error {
    InvalidOrigin,
    InvalidResponse(&'static str),
    Http(u16),
    RateLimited {
        retry_after: Option<u64>,
    },
    /// A local file or pipe problem with a ready user-facing text.
    Local(String),
    Network,
    Json(serde_json::Error),
    WebSocket(String),
    WebSocketTerminal {
        reason: String,
        user_message: &'static str,
    },
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidOrigin => write!(
                f,
                "Укажите HTTPS адрес сервера (HTTP разрешён только для localhost)."
            ),
            Self::InvalidResponse(s) => write!(f, "{s}"),
            Self::Http(s) => write!(f, "Сервер вернул ошибку {s}."),
            Self::RateLimited { .. } => write!(f, "Сервер вернул ошибку 429."),
            Self::Local(s) => write!(f, "{s}"),
            Self::Network => write!(f, "Не удалось связаться с сервером."),
            Self::Json(_) => write!(f, "Некорректный ответ сервера."),
            Self::WebSocket(_) => write!(f, "Соединение с сервером прервано."),
            Self::WebSocketTerminal { user_message, .. } => write!(f, "{user_message}"),
        }
    }
}
impl Error {
    /// HTTP status of a refused request, used by retry gates and `429`
    /// backoff. Local and transport errors have no status.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Http(status) => Some(*status),
            Self::RateLimited { .. } => Some(429),
            _ => None,
        }
    }

    /// Per-response `Retry-After` delay in seconds when present on a `429`.
    pub fn retry_after(&self) -> Option<u64> {
        match self {
            Self::RateLimited { retry_after } => *retry_after,
            _ => None,
        }
    }

    pub fn terminal_ws_message(&self) -> Option<&'static str> {
        match self {
            Self::WebSocketTerminal { user_message, .. } => Some(*user_message),
            _ => None,
        }
    }

    pub fn terminal_ws_reason(&self) -> Option<&str> {
        match self {
            Self::WebSocketTerminal { reason, .. } => Some(reason.as_str()),
            _ => None,
        }
    }
}
impl std::error::Error for Error {}
impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}
pub type Result<T> = std::result::Result<T, Error>;

const INVALID_ID_PATH: &str = "invalid://id";
const INVALID_ID_PREFIX: &str = "invalid://id/";

fn require_id(id: i64) -> Result<i64> {
    if id > 0 {
        Ok(id)
    } else {
        Err(Error::InvalidResponse("Некорректный идентификатор."))
    }
}

fn parse_base_url(raw: &str) -> Result<Url> {
    let mut base = Url::parse(raw.trim()).map_err(|_| Error::InvalidOrigin)?;
    if !base.username().is_empty()
        || base.password().is_some()
        || base.query().is_some()
        || base.fragment().is_some()
        || base.path() != "/"
    {
        return Err(Error::InvalidOrigin);
    }
    let Some(host) = base.host_str() else {
        return Err(Error::InvalidOrigin);
    };
    let local = host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if base.scheme() != "https" && !(base.scheme() == "http" && local) {
        return Err(Error::InvalidOrigin);
    }
    base.set_path("/");
    Ok(base)
}

/// Validate and normalize an origin string without initializing an HTTP/TLS pool.
pub fn canonicalize_origin(raw: &str) -> Result<String> {
    Ok(parse_base_url(raw)?.origin().ascii_serialization())
}

#[derive(Clone)]
pub struct Client {
    base: Url,
    http: reqwest::Client,
    auth: std::sync::Arc<AuthShared>,
}
impl Client {
    pub fn new(raw: &str) -> Result<Self> {
        let base = parse_base_url(raw)?;
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .tcp_keepalive(Some(Duration::from_secs(30)))
            .pool_idle_timeout(Some(Duration::from_secs(45)))
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|_| Error::Network)?;
        Ok(Self {
            base,
            http,
            auth: std::sync::Arc::new(AuthShared::default()),
        })
    }
    /// Attach the current token and return it so a refusal can name the exact
    /// credential that the server rejected.
    fn authorized(
        &self,
        request: reqwest::RequestBuilder,
    ) -> (reqwest::RequestBuilder, std::sync::Arc<str>) {
        let token = self.auth.token();
        let request = if token.is_empty() {
            request
        } else {
            request.bearer_auth(token.as_ref())
        };
        (request, token)
    }
    /// Record a `401` against the token that was actually sent. The response
    /// body is never read here, so no personal content reaches a log.
    fn refused(&self, status: u16, token: &str) -> Error {
        if status == 401 {
            self.auth.note_unauthorized(token);
        }
        Error::Http(status)
    }
    fn url(&self, path: &str) -> Result<Url> {
        if path == INVALID_ID_PATH || path.starts_with(INVALID_ID_PREFIX) {
            return Err(Error::InvalidResponse("Некорректный идентификатор."));
        }
        if !path.starts_with('/') || path.starts_with("//") {
            return Err(Error::InvalidOrigin);
        }
        let url = self.base.join(path).map_err(|_| Error::InvalidOrigin)?;
        if url.origin() != self.base.origin() {
            return Err(Error::InvalidOrigin);
        }
        Ok(url)
    }
    async fn bytes(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        max: usize,
    ) -> Result<Vec<u8>> {
        self.bytes_with_etag(method, path, body, max)
            .await
            .map(|(body, _)| body)
    }

    async fn bytes_with_etag(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        max: usize,
    ) -> Result<(Vec<u8>, Option<String>)> {
        self.bytes_with_options(method, path, body, max, None).await
    }

    async fn bytes_with_options(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        max: usize,
        timeout: Option<Duration>,
    ) -> Result<(Vec<u8>, Option<String>)> {
        let (mut r, token) = self.authorized(self.http.request(method, self.url(path)?));
        if let Some(timeout) = timeout {
            r = r.timeout(timeout);
        }
        if let Some(b) = body {
            r = r.json(&b);
        }
        let mut response = r.send().await.map_err(|_| Error::Network)?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            if status == 429 {
                let retry_after = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok());
                if let Some(delay) = retry_after {
                    self.auth.set_retry_after(Some(delay));
                }
            }
            return Err(self.refused(status, &token));
        }
        let etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        if let Some(len) = response.content_length() {
            if len > max as u64 {
                return Err(Error::InvalidResponse(
                    "Ответ сервера превышает допустимый размер.",
                ));
            }
        }
        let initial = response
            .content_length()
            .map_or(0, |len| (len as usize).min(max).min(1024 * 1024));
        let mut out = Vec::with_capacity(initial);
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::Network)? {
            if out.len().saturating_add(chunk.len()) > max {
                return Err(Error::InvalidResponse(
                    "Ответ сервера превышает допустимый размер.",
                ));
            }
            out.extend_from_slice(&chunk);
        }
        Ok((out, etag))
    }

    pub(crate) async fn bytes_with_token(
        &self,
        method: Method,
        path: &str,
        token: &str,
        body: Option<Value>,
        max: usize,
    ) -> Result<Vec<u8>> {
        let mut r = self.http.request(method, self.url(path)?);
        if !token.is_empty() {
            r = r.bearer_auth(token);
        }
        if let Some(b) = body {
            r = r.json(&b);
        }
        let mut response = r.send().await.map_err(|_| Error::Network)?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            return Err(self.refused(status, token));
        }
        if let Some(len) = response.content_length() {
            if len > max as u64 {
                return Err(Error::InvalidResponse(
                    "Ответ сервера превышает допустимый размер.",
                ));
            }
        }
        let initial = response
            .content_length()
            .map_or(0, |len| (len as usize).min(max).min(1024 * 1024));
        let mut out = Vec::with_capacity(initial);
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::Network)? {
            if out.len().saturating_add(chunk.len()) > max {
                return Err(Error::InvalidResponse(
                    "Ответ сервера превышает допустимый размер.",
                ));
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }
    pub async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<T> {
        Ok(serde_json::from_slice(
            &self.bytes(method, path, body, 4 << 20).await?,
        )?)
    }
    pub async fn action(&self, method: Method, path: &str, body: Option<Value>) -> Result<()> {
        self.bytes(method, path, body, 4 << 20).await?;
        Ok(())
    }
    pub async fn servers(&self) -> Result<Vec<Server>> {
        self.request(Method::GET, "/api/v1/me/servers", None).await
    }
    pub async fn channels(&self, sid: i64) -> Result<Vec<Channel>> {
        let sid = require_id(sid)?;
        self.request(
            Method::GET,
            &format!("/api/v1/servers/{sid}/channels"),
            None,
        )
        .await
    }
    pub async fn members(&self, sid: i64) -> Result<Vec<Member>> {
        let sid = require_id(sid)?;
        self.request(Method::GET, &format!("/api/v1/servers/{sid}/members"), None)
            .await
    }
    pub async fn channel_members(&self, sid: i64, cid: i64) -> Result<Vec<i64>> {
        #[derive(Deserialize)]
        struct Members {
            #[serde(default, deserialize_with = "null_default")]
            user_ids: Vec<i64>,
        }
        let path = try_channel_path(sid, cid)?;
        let members: Members = self
            .request(Method::GET, &format!("{path}/members"), None)
            .await?;
        Ok(members.user_ids)
    }
    async fn page(&self, path: &str, before: i64) -> Result<MessagePage> {
        let path = format!(
            "{path}?limit=50{}",
            if before > 0 {
                format!("&before_id={before}")
            } else {
                String::new()
            }
        );
        let page: MessagePage = self.request(Method::GET, &path, None).await?;
        if page.pagination.has_more
            && (page
                .pagination
                .next_before_id
                .is_none_or(|id| id <= 0 || (before > 0 && id >= before))
                || page.messages.is_empty())
        {
            return Err(Error::InvalidResponse("Некорректный курсор истории."));
        }
        Ok(page)
    }
    pub async fn messages_page(&self, sid: i64, cid: i64, before: i64) -> Result<MessagePage> {
        self.page(&format!("{}/messages", try_channel_path(sid, cid)?), before)
            .await
    }
    pub async fn thread_messages(
        &self,
        sid: i64,
        cid: i64,
        root: i64,
        before: i64,
    ) -> Result<MessagePage> {
        let page = self
            .page(
                &format!("{}/comments", try_message_path(sid, cid, root)?),
                before,
            )
            .await?;
        // Comments must belong to the requested root and channel; a responder
        // that mixes the main timeline into a thread is rejected.
        if page.messages.iter().any(|message| {
            message.id <= 0 || message.channel_id != cid || message.thread_root_id != Some(root)
        }) {
            return Err(Error::InvalidResponse("Некорректный ответ обсуждения."));
        }
        Ok(page)
    }
    pub async fn send_message(&self, sid: i64, cid: i64, content: &str) -> Result<Message> {
        self.request(
            Method::POST,
            &format!("{}/messages", try_channel_path(sid, cid)?),
            Some(json!({"content":content})),
        )
        .await
    }
    pub async fn reply_message(
        &self,
        sid: i64,
        cid: i64,
        id: i64,
        content: &str,
    ) -> Result<Message> {
        let id = require_id(id)?;
        self.request(
            Method::POST,
            &format!("{}/messages", try_channel_path(sid, cid)?),
            Some(json!({"content":content,"reply_to_message_id":id})),
        )
        .await
    }
    pub async fn edit_message(
        &self,
        sid: i64,
        cid: i64,
        id: i64,
        content: &str,
    ) -> Result<Message> {
        self.request(
            Method::PATCH,
            &try_message_path(sid, cid, id)?,
            Some(json!({"content":content})),
        )
        .await
    }
    pub async fn delete_message(&self, sid: i64, cid: i64, id: i64) -> Result<()> {
        self.action(Method::DELETE, &try_message_path(sid, cid, id)?, None)
            .await
    }
    pub async fn mark_read(&self, sid: i64, cid: i64, id: i64) -> Result<()> {
        let id = require_id(id)?;
        self.action(
            Method::PUT,
            &format!("{}/read", try_channel_path(sid, cid)?),
            Some(json!({"last_read_message_id":id})),
        )
        .await
    }
    pub async fn mark_thread_read(&self, cid: i64, root: i64, id: i64) -> Result<()> {
        let (cid, root, id) = (require_id(cid)?, require_id(root)?, require_id(id)?);
        self.action(
            Method::PUT,
            &format!("/api/v1/channels/{cid}/threads/{root}"),
            Some(json!({"last_read_id":id})),
        )
        .await
    }
    /// The popup/rail keeps the R04 single-page view; the paged personal index
    /// uses `conversations_page` instead.
    pub async fn recent_conversations(&self) -> Result<Vec<Conversation>> {
        let page = self.conversations_page(13, None).await?;
        Ok(page
            .conversations
            .into_iter()
            .filter(|c| c.id > 0 && !c.saved)
            .take(12)
            .collect())
    }
    /// Personal history. The backend returns the newest 50 rows first; the
    /// client keeps an ascending window so merge/anchor rules match channels.
    pub async fn conversation_messages(&self, id: i64, before: i64) -> Result<MessagePage> {
        if id <= 0 || before < 0 {
            return Err(Error::InvalidResponse("Некорректный диалог."));
        }
        let v: Value = self
            .request(
                Method::GET,
                &format!(
                    "/api/v1/conversations/{id}/messages{}",
                    if before > 0 {
                        format!("?before={before}")
                    } else {
                        String::new()
                    }
                ),
                None,
            )
            .await?;
        let mut messages: Vec<Message> = serde_json::from_value(v["messages"].clone())?;
        if messages.iter().any(|message| {
            message.id <= 0 || message.conversation_id != id || message.channel_id != 0
        }) {
            return Err(Error::InvalidResponse("Некорректный ответ истории."));
        }
        messages.sort_by_key(|message| message.id);
        let next_before_id = messages.first().map(|message| message.id);
        let has_more = v["has_more"].as_bool().unwrap_or(false);
        if has_more && (next_before_id.is_none_or(|id| id <= 0) || messages.is_empty()) {
            return Err(Error::InvalidResponse("Некорректный курсор истории."));
        }
        Ok(MessagePage {
            messages,
            pagination: Pagination {
                next_before_id,
                has_more,
            },
        })
    }
    pub async fn create_conversation_message(
        &self,
        id: i64,
        content: &str,
        key: &str,
        attachments: &[String],
    ) -> Result<Message> {
        let id = require_id(id)?;
        self.request(
            Method::POST,
            &format!("/api/v1/conversations/{id}/messages"),
            Some(json!({"content":content,"client_message_id":key,"attachment_ids":attachments})),
        )
        .await
    }
    pub async fn mark_conversation_read(&self, id: i64, message_id: i64) -> Result<()> {
        let (id, message_id) = (require_id(id)?, require_id(message_id)?);
        self.action(
            Method::PUT,
            &format!("/api/v1/conversations/{id}/read"),
            Some(json!({"message_id":message_id})),
        )
        .await
    }
    pub async fn search_messages(&self, sid: i64, query: &str, before: i64) -> Result<SearchPage> {
        if sid <= 0 || query.trim().is_empty() || query.chars().count() > 200 {
            return Err(Error::InvalidResponse("Введите корректный запрос."));
        }
        let mut u = self.url(&format!("/api/v1/servers/{sid}/messages/search"))?;
        {
            let mut q = u.query_pairs_mut();
            q.append_pair("q", query).append_pair("limit", "25");
            if before > 0 {
                q.append_pair("before_id", &before.to_string());
            }
        }
        let page: SearchPage = self
            .request(
                Method::GET,
                &format!("{}?{}", u.path(), u.query().unwrap_or("")),
                None,
            )
            .await?;
        if page
            .messages
            .iter()
            .any(|hit| hit.message.id <= 0 || hit.message.channel_id <= 0)
        {
            // Search answers are channel rows; a comment or a foreign row is
            // not a valid jump target.
            return Err(Error::InvalidResponse("Некорректный ответ поиска."));
        }
        if page.pagination.has_more
            && page
                .pagination
                .next_before_id
                .is_none_or(|id| id <= 0 || (before > 0 && id >= before))
        {
            return Err(Error::InvalidResponse("Некорректный курсор поиска."));
        }
        Ok(page)
    }
    pub async fn webrtc_config(&self) -> Result<WebRtcConfig> {
        let v: WebRtcConfig = self
            .request(Method::GET, "/api/v1/webrtc/config", None)
            .await?;
        if v.ice_servers.iter().any(|s| {
            s.urls.is_empty()
                || s.urls.iter().any(|u| u.trim().is_empty())
                || s.username.is_empty() != s.credential.is_empty()
        }) {
            return Err(Error::InvalidResponse("invalid ICE server"));
        }
        Ok(v)
    }
}
pub fn try_channel_path(sid: i64, cid: i64) -> Result<String> {
    let (sid, cid) = (require_id(sid)?, require_id(cid)?);
    Ok(format!("/api/v1/servers/{sid}/channels/{cid}"))
}
pub fn try_message_path(sid: i64, cid: i64, id: i64) -> Result<String> {
    let id = require_id(id)?;
    Ok(format!("{}/messages/{id}", try_channel_path(sid, cid)?))
}
pub fn channel_path(sid: i64, cid: i64) -> String {
    try_channel_path(sid, cid).unwrap_or_else(|_| INVALID_ID_PATH.to_owned())
}
pub fn message_path(sid: i64, cid: i64, id: i64) -> String {
    try_message_path(sid, cid, id).unwrap_or_else(|_| INVALID_ID_PATH.to_owned())
}

fn null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}
macro_rules! dto {
    ($(#[$dto_attr:meta])* $name:ident { $($(#[$attr:meta])* $field:ident : $ty:ty),* $(,)? }) => {
        $(#[$dto_attr])*
        #[derive(Debug, Clone, Default, Serialize, Deserialize)]
        #[serde(default)]
        pub struct $name {
            $(
                $(#[$attr])*
                #[serde(default, deserialize_with = "null_default")]
                pub $field: $ty
            ),*
        }
    };
}
dto!(Server {
    id: i64,
    name: String,
    role: String
});
dto!(Channel {
    id: i64,
    name: String,
    kind: String,
    position: i64,
    permissions: i32,
    access_restricted: bool,
    e2ee_required: bool,
    comments_enabled: bool,
    can_publish: bool,
    unread_count: i64
});
dto!(
    #[derive(PartialEq)]
    Author {
        user_id: i64,
        username: String
    }
);
dto!(
    #[derive(PartialEq)]
    MessageReference {
        message_id: i64,
        author: Author,
        content: String,
        deleted: bool
    }
);
dto!(
    #[derive(PartialEq)]
    Reaction {
        emoji: String,
        count: i32,
        me: bool
    }
);
dto!(
    #[derive(PartialEq)]
    Attachment {
        id: String,
        filename: String,
        mime_type: String,
        size_bytes: i64,
        width: i32,
        height: i32,
        deleted: bool
    }
);
// Channel forwards can return the Go domain struct directly. Its top-level
// field names differ from the regular message DTO, while nested data agrees.
dto!(#[derive(PartialEq)]
Message {
    #[serde(alias = "ID")]
    id: i64,
    #[serde(alias = "ChannelID")]
    channel_id: i64,
    conversation_id: i64,
    #[serde(alias = "Content")]
    content: String,
    #[serde(alias = "Author")]
    author: Author,
    #[serde(alias = "CreatedAt")]
    created_at: i64,
    #[serde(alias = "EditedAt")]
    edited_at: Option<i64>,
    #[serde(alias = "Revision")]
    revision: i64,
    #[serde(alias = "CommentCount")]
    comment_count: i64,
    #[serde(alias = "ThreadRootID")]
    thread_root_id: Option<i64>,
    #[serde(alias = "ClientMessageID")]
    client_message_id: String,
    #[serde(alias = "Reply")]
    reply: Option<MessageReference>,
    #[serde(alias = "Forward")]
    forward: Option<MessageReference>,
    #[serde(alias = "Reactions")]
    reactions: Vec<Reaction>,
    #[serde(alias = "ReactionsRevision")]
    reactions_revision: i64,
    #[serde(alias = "Attachments")]
    attachments: Vec<Attachment>,
    poll: Value,
});
dto!(Pagination { next_before_id:Option<i64>, has_more:bool });
dto!(MessagePage { messages:Vec<Message>, pagination:Pagination });
dto!(Member { avatar_version:Option<String>, country_code:Option<String>, user_id:i64, username:String, role:String, last_seen_at:Option<i64> });
dto!(Conversation { id:i64, name:String, direct:bool, members:Vec<Author>, unread_count:i64, saved:bool, muted:bool, last_message_id:i64 });
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchResult {
    #[serde(flatten)]
    pub message: Message,
    #[serde(default)]
    pub channel_name: String,
}
dto!(SearchPage { messages:Vec<SearchResult>, pagination:Pagination });
dto!(PinnedMessage {
    message: Message,
    pinned_by: Author,
    pinned_at: i64
});
dto!(ReactionsUpdate { channel_id:i64, message_id:i64, revision:i64, reactions:Vec<Reaction> });
dto!(DirectReactions { revision:i64, reactions:Vec<Reaction> });
dto!(ForwardDestination {
    kind: String,
    id: i64,
    name: String,
    server_id: i64
});
dto!(MessageContext { messages:Vec<Message>, target_message_id:i64, target_index:usize });
dto!(Profile { user_id:i64, username:String, about:String, country_code:Option<String>, created_at:i64 });
dto!(AccountSession { id:i64, user_agent:String, client_ip:String, current:bool, created_at:i64, last_used_at:Option<i64> });
dto!(MessagePrivacy { mode:String, blocked_user_ids:Vec<i64> });
dto!(ChannelAccess { restricted:bool, user_ids:Vec<i64>, roles:Vec<String> });
dto!(NewsSettings { publisher_ids:Vec<i64>, comments_enabled:bool });
dto!(StorageCategory {
    quota_bytes: i64,
    used_bytes: i64
});
dto!(StorageState { available_bytes:i64, capacity_bytes:i64, reserve_percent:i32, categories:std::collections::HashMap<String,StorageCategory> });
dto!(CleanupPlan {
    category: String,
    before: i64,
    bytes: i64,
    count: i32,
    token: String
});
dto!(ServerBan {
    user_id: i64,
    username: String,
    reason: String,
    created_at: i64
});
dto!(CustomRole { id:i64, name:String, color:String, permissions:i32, user_ids:Vec<i64> });
dto!(RolePreview {
    name: String,
    permissions: i32,
    can_publish: bool
});
dto!(LinkPreview {
    url: String,
    title: String,
    description: String,
    site_name: String,
    image_path: String,
    unavailable: bool
});
dto!(ChannelRead {
    server_id: i64,
    channel_id: i64,
    user_id: i64,
    last_read_message_id: i64
});
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RealtimeEvent {
    #[serde(rename = "type")]
    pub kind: String,
    pub data: Value,
    pub request_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChannelSubscription {
    pub server_id: i64,
    pub channel_id: i64,
    pub generation: u64,
}

/// Timing of the application-level heartbeat on the account socket. The
/// browser sends one check every 25 seconds and abandons the socket when the
/// matching `pong` does not arrive within 10 seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeartbeatConfig {
    pub interval: Duration,
    pub timeout: Duration,
}

impl Default for HeartbeatConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(25),
            timeout: Duration::from_secs(10),
        }
    }
}

impl ChannelSubscription {
    fn payload(self) -> Value {
        json!({"server_id":self.server_id,"channel_id":self.channel_id})
    }

    fn request_id(self) -> String {
        format!("native-channel-{}", self.generation)
    }
}
dto!(IceServer { urls:Vec<String>, username:String, credential:String });
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebRtcConfig {
    pub ice_servers: Vec<IceServer>,
    #[serde(default)]
    pub ice_transport_policy: String,
}

pub struct VoiceSocket {
    pub(crate) socket: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
}
impl Client {
    pub async fn subscribe<F: FnMut(RealtimeEvent)>(
        &self,
        sid: i64,
        cid: i64,
        mut receive: F,
    ) -> Result<()> {
        let mut socket = self.open_voice_socket().await?;
        loop {
            let event = socket.read().await?;
            if event.kind == "ready" && cid != 0 {
                socket
                    .send(
                        "channel.subscribe",
                        json!({"server_id":sid,"channel_id":cid}),
                        Some("native-channel-subscribe"),
                    )
                    .await?;
            }
            if event.kind == "error" {
                if event.request_id == "native-channel-subscribe"
                    && event.data["code"].as_str() == Some("forbidden")
                {
                    return Err(Error::Http(403));
                }
                return Ok(());
            }
            receive(event);
        }
    }

    /// Keep account events on the same socket when the selected channel changes.
    pub async fn subscribe_channels(
        &self,
        desired: tokio::sync::watch::Receiver<Option<ChannelSubscription>>,
        receive: impl FnMut(RealtimeEvent),
    ) -> Result<()> {
        self.subscribe_channels_with(desired, receive, HeartbeatConfig::default())
            .await
    }

    /// `subscribe_channels` with configurable heartbeat timing for tests.
    pub async fn subscribe_channels_with(
        &self,
        desired: tokio::sync::watch::Receiver<Option<ChannelSubscription>>,
        receive: impl FnMut(RealtimeEvent),
        heartbeat: HeartbeatConfig,
    ) -> Result<()> {
        self.subscribe_channels_with_timeouts(desired, receive, heartbeat, WsTimeouts::default())
            .await
    }

    /// `subscribe_channels` with configurable heartbeat and handshake timeouts.
    pub async fn subscribe_channels_with_timeouts(
        &self,
        mut desired: tokio::sync::watch::Receiver<Option<ChannelSubscription>>,
        mut receive: impl FnMut(RealtimeEvent),
        heartbeat: HeartbeatConfig,
        timeouts: WsTimeouts,
    ) -> Result<()> {
        let minimum = Duration::from_millis(10);
        let heartbeat = HeartbeatConfig {
            interval: heartbeat.interval.max(minimum),
            timeout: heartbeat.timeout.max(minimum),
        };
        let mut token_rx = self.auth.subscribe_token();
        let (mut socket, sent_raw) = self
            .open_voice_socket_with_timeout(timeouts.connect)
            .await?;
        let mut confirmed_token: std::sync::Arc<str> = std::sync::Arc::from(sent_raw);
        let ready = socket.wait_ready_within(timeouts.ready).await?;
        receive(ready);

        let mut subscribed: Option<ChannelSubscription> = None;
        let mut next_ping_at = tokio::time::Instant::now() + heartbeat.interval;
        let mut pending_pong: Option<(String, tokio::time::Instant)> = None;
        let mut ping_seq: u64 = 0;
        let mut pending_auth_refresh: Option<(String, std::sync::Arc<str>)> = None;
        let mut refresh_seq: u64 = 0;
        // If the token rotated between `auth` and `ready`, send `auth.refresh` now.
        let latest = self.auth.token();
        if !latest.is_empty() && latest.as_ref() != confirmed_token.as_ref() {
            let req_id = format!("native-auth-refresh-{refresh_seq}");
            refresh_seq = refresh_seq.wrapping_add(1);
            socket.refresh_auth(&latest, Some(&req_id)).await?;
            pending_auth_refresh = Some((req_id, latest));
        }
        loop {
            let next = *desired.borrow_and_update();
            if next != subscribed {
                if let Some(previous) = subscribed {
                    socket
                        .send("channel.unsubscribe", previous.payload(), None)
                        .await?;
                }
                if let Some(next) = next {
                    socket
                        .send(
                            "channel.subscribe",
                            next.payload(),
                            Some(&next.request_id()),
                        )
                        .await?;
                }
                subscribed = next;
            }

            // The timer waits for the outstanding `pong` when one exists, and
            // for the next `ping` otherwise. Recomputing the absolute deadline
            // on every pass keeps an unrelated event from postponing it.
            let deadline = pending_pong
                .as_ref()
                .map(|(_, deadline)| *deadline)
                .unwrap_or(next_ping_at);

            tokio::select! {
                changed = desired.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                }
                token_changed = token_rx.changed() => {
                    if token_changed.is_ok() {
                        let next_token = self.auth.token();
                        if !next_token.is_empty()
                            && next_token.as_ref() != confirmed_token.as_ref()
                            && pending_auth_refresh
                                .as_ref()
                                .is_none_or(|(_, pending)| pending.as_ref() != next_token.as_ref())
                        {
                            let req_id = format!("native-auth-refresh-{refresh_seq}");
                            refresh_seq = refresh_seq.wrapping_add(1);
                            socket.refresh_auth(&next_token, Some(&req_id)).await?;
                            pending_auth_refresh = Some((req_id, next_token));
                        }
                    }
                }
                event = socket.read() => {
                    let mut event = match event {
                        Ok(event) => event,
                        Err(Error::WebSocketTerminal { reason, user_message }) => {
                            if !is_account_revoked_reason(&reason)
                                && self.auth.token().as_ref() != confirmed_token.as_ref()
                            {
                                // A rotation already replaced the confirmed token of this socket.
                                return Err(Error::Network);
                            }
                            return Err(Error::WebSocketTerminal { reason, user_message });
                        }
                        Err(err) => return Err(err),
                    };
                    if VoiceSocket::is_auth_refreshed(
                        &event,
                        pending_auth_refresh.as_ref().map(|(id, _)| id.as_str()),
                    ) {
                        if let Some((_, next)) = pending_auth_refresh.take() {
                            confirmed_token = next;
                        }
                        continue;
                    }
                    let is_refresh_reply = pending_auth_refresh
                        .as_ref()
                        .is_some_and(|(id, _)| id.as_str() == event.request_id.as_str());
                    if let Some(reason) = VoiceSocket::is_unauthorized_error(&event) {
                        if !is_refresh_reply
                            && self.auth.token().as_ref() != confirmed_token.as_ref()
                        {
                            return Err(Error::Network);
                        }
                        return Err(Error::WebSocketTerminal {
                            reason: reason.to_owned(),
                            user_message: session::ws_unauthorized_message(),
                        });
                    }
                    if event.kind == "error" && is_refresh_reply {
                        // Backend rejected or does not support in-place `auth.refresh`:
                        // reconnect cleanly so the socket opens with the rotated token.
                        return Err(Error::Network);
                    }
                    // A heartbeat answer belongs to the network loop. A
                    // matching id clears the one wait; a foreign one is still
                    // swallowed and does not extend the deadline. An `error`
                    // with the heartbeat id is also an answer: older backends
                    // treat an unknown application event that way, and the
                    // browser accepts both.
                    let heartbeat_answer = (event.kind == "pong" || event.kind == "error")
                        && pending_pong
                            .as_ref()
                            .is_some_and(|(id, _)| id.as_str() == event.request_id.as_str());
                    if heartbeat_answer {
                        pending_pong = None;
                        next_ping_at = tokio::time::Instant::now() + heartbeat.interval;
                        continue;
                    }
                    if event.kind == "pong" {
                        continue;
                    }
                    if event.kind == "channel.subscribed" {
                        let Some(channel) = subscribed.filter(|channel| event.request_id == channel.request_id()) else {
                            continue;
                        };
                        if event.data["server_id"].as_i64() != Some(channel.server_id)
                            || event.data["channel_id"].as_i64() != Some(channel.channel_id)
                        {
                            continue;
                        }
                        event.data["generation"] = json!(channel.generation);
                    }
                    if event.kind == "error" {
                        if let Some(channel) = subscribed.filter(|channel| event.request_id == channel.request_id()) {
                            if event.data["code"].as_str() == Some("forbidden") {
                                event.kind = "native.subscription_forbidden".into();
                                event.data = channel.payload();
                                event.data["generation"] = json!(channel.generation);
                            }
                        }
                    }
                    receive(event);
                }
                _ = tokio::time::sleep_until(deadline) => {
                    if pending_pong.is_some() {
                        // The deadline is the unanswered ping, not the next
                        // scheduled check. The outer loop opens a fresh socket.
                        return Err(Error::Network);
                    }
                    let request_id = format!("native-heartbeat-{ping_seq}");
                    ping_seq = ping_seq.wrapping_add(1);
                    socket.send("ping", json!({}), Some(&request_id)).await?;
                    let sent = tokio::time::Instant::now();
                    pending_pong = Some((request_id, sent + heartbeat.timeout));
                    next_ping_at = sent + heartbeat.interval;
                }
            }
        }
    }
    pub async fn image(&self, path: &str, max_edge: u32) -> Result<image::DynamicImage> {
        let bytes = self.bytes(Method::GET, path, None, 4 << 20).await?;
        Self::decode_image(&bytes, max_edge, 4_000_000)
    }

    fn decode_image(bytes: &[u8], max_edge: u32, max_pixels: u64) -> Result<image::DynamicImage> {
        let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|_| Error::InvalidResponse("invalid image"))?;
        let format = reader.format();
        let (w, h) = reader
            .into_dimensions()
            .map_err(|_| Error::InvalidResponse("invalid image"))?;
        if w == 0
            || h == 0
            || w > max_edge
            || h > max_edge
            || u64::from(w) * u64::from(h) > max_pixels
        {
            return Err(Error::InvalidResponse("invalid image dimensions"));
        }
        image::load_from_memory_with_format(
            bytes,
            format.ok_or(Error::InvalidResponse("invalid image"))?,
        )
        .map_err(|_| Error::InvalidResponse("invalid image"))
    }
    pub async fn avatar(&self, id: i64, version: &str) -> Result<image::DynamicImage> {
        if id <= 0 || !valid_id(version, 64) {
            return Err(Error::InvalidResponse(
                "Некорректный ID или версия аватара.",
            ));
        }
        let path = format!("/api/v1/users/{id}/avatar?v={version}");
        let (bytes, etag) = self
            .bytes_with_etag(Method::GET, &path, None, 4 << 20)
            .await?;
        if etag
            .as_deref()
            .and_then(|tag| tag.strip_prefix('"')?.strip_suffix('"'))
            != Some(version)
        {
            return Err(Error::InvalidResponse("Версия аватара изменилась."));
        }
        Self::decode_image(&bytes, 256, 4_000_000)
    }
    pub async fn attachment_thumbnail(&self, id: &str) -> Result<image::DynamicImage> {
        if !valid_id(id, 32) {
            return Err(Error::InvalidResponse("invalid attachment id"));
        }
        self.image(&format!("/api/v1/attachments/{id}/thumbnail"), 512)
            .await
    }
    /// Original chat picture for the viewer. Go limits: 48 MiB compressed,
    /// 8192 px per side and 40 megapixels decoded.
    pub async fn attachment_content_image(&self, id: &str) -> Result<image::DynamicImage> {
        if !valid_id(id, 32) {
            return Err(Error::InvalidResponse("invalid attachment id"));
        }
        let (bytes, _) = self
            .bytes_with_options(
                Method::GET,
                &format!("/api/v1/attachments/{id}/content"),
                None,
                48 << 20,
                Some(Duration::from_secs(60)),
            )
            .await?;
        Self::decode_image(&bytes, 8192, 40_000_000)
    }
    pub async fn link_preview_image(&self, path: &str) -> Result<image::DynamicImage> {
        let prefix = "/api/v1/link-preview/images/";
        if !path.strip_prefix(prefix).is_some_and(|s| valid_id(s, 64)) {
            return Err(Error::InvalidResponse("invalid preview image path"));
        }
        self.image(path, 1024).await
    }
}

fn valid_id(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod compat_tests;
#[cfg(test)]
mod lib_tests;
