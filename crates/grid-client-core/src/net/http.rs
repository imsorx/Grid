use crate::error::{ClientError, Result};
use crate::net::tls::{build_tls_config, extract_tls_client_error, TlsTrustPolicy};
use crate::store::secrets::StoredSessionTokens;
use grid_proto::{
    ApiError, AttachmentId, AuditLogDto, AuditLogQuery, AuthTokens, CategoryDto, CategoryId,
    ChannelDto, ChannelId, ChannelMemberDto, ChannelMemberOverrideDto, ChannelRoleOverrideDto,
    CreateCategoryRequest, CreateChannelRequest, CreateDmRequest, CreateInviteRequest,
    CreateMessageRequest, CreateRoleRequest, CreateUploadRequest, DeviceId, DeviceKeysRequest,
    EncryptionMode, InviteDto, InviteId, LoginRequest, LoginResponse, LogoutRequest,
    MessageDto, MessageEditDto, MessageId, ModerationActionDto, ModerationRequest, Page,
    PageQuery, PinDto, ReadStateDto, RefreshRequest, RegisterRequest, RegisterResponse, RoleDto,
    RoleId, SearchFileHitDto, SearchFilesQuery, SearchMessageHitDto, SearchMessagesQuery,
    ServerInfoResponse, SessionDto, SessionId, SetPermissionOverrideRequest, StorageStatsDto,
    ThreadResponse, TotpDisableRequest, TotpEnableRequest, TotpEnableResponse, TotpSetupResponse,
    TotpVerifyRequest, UpdateCategoryRequest, UpdateChannelMemberRequest, UpdateChannelRequest,
    UpdateMeRequest, UpdateMessageRequest, UpdateReadStateRequest, UpdateRoleRequest,
    UpdateUserRolesRequest, UpdateWorkspaceRequest, UploadChunkResponse, UploadSessionDto,
    UserId, UserProfile, UserSummary, WorkspaceSettingsDto,
};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, SeekFrom};
use tokio::sync::{Mutex, RwLock};
use url::Url;
use uuid::Uuid;

const API_PREFIX: &str = "/api/v1";
const UPLOAD_CHUNK_MAX_ATTEMPTS: usize = 3;
const HASH_BUF_BYTES: usize = 64 * 1024;

/// Attachment metadata returned when completing a chunked upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentDto {
    pub id: AttachmentId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<ChannelId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<MessageId>,
    pub uploader_id: UserId,
    pub filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_mime: Option<String>,
    pub size_bytes: i64,
    pub sha256: String,
    pub encryption: EncryptionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption_meta: Option<serde_json::Value>,
    pub has_thumbnail: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<i32>,
    pub is_avatar: bool,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// Progress update emitted after each chunk is uploaded (or skipped on resume).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadProgress {
    pub session_id: Uuid,
    pub chunk_index: u32,
    pub total_chunks: u32,
    pub bytes_uploaded: u64,
    pub total_bytes: u64,
}

/// Optional callback invoked whenever tokens are updated or cleared.
pub type TokenRefreshHook = Arc<dyn Fn(Option<&StoredSessionTokens>) + Send + Sync>;

/// Typed HTTP client for the Grid v3 REST API with single-flight token refresh.
#[derive(Clone)]
pub struct GridHttpClient {
    http: Client,
    base_url: String,
    tokens: Arc<RwLock<Option<StoredSessionTokens>>>,
    refresh_lock: Arc<Mutex<()>>,
    token_hook: Option<TokenRefreshHook>,
}

impl std::fmt::Debug for GridHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GridHttpClient")
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

impl GridHttpClient {
    /// Creates a new [`GridHttpClient`] using the given TLS trust policy and optional initial tokens.
    pub fn new(
        base_url: Url,
        tls_policy: TlsTrustPolicy,
        initial_tokens: Option<StoredSessionTokens>,
    ) -> Result<Self> {
        let tls_config = build_tls_config(tls_policy)?;
        let http = Client::builder()
            .use_preconfigured_tls(tls_config)
            .no_proxy()
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| ClientError::Network(format!("failed to build HTTP client: {e}")))?;

        Ok(Self {
            http,
            base_url: base_url.as_str().trim_end_matches('/').to_string(),
            tokens: Arc::new(RwLock::new(initial_tokens)),
            refresh_lock: Arc::new(Mutex::new(())),
            token_hook: None,
        })
    }

    /// Attaches a hook invoked whenever session tokens are updated.
    pub fn with_token_hook(mut self, hook: TokenRefreshHook) -> Self {
        self.token_hook = Some(hook);
        self
    }

    /// Returns a snapshot of the current session tokens, if any.
    pub async fn tokens(&self) -> Option<StoredSessionTokens> {
        self.tokens.read().await.clone()
    }

    /// Replaces the current session tokens in memory and notifies the token hook.
    pub async fn set_tokens(&self, tokens: Option<StoredSessionTokens>) {
        let _guard = self.refresh_lock.lock().await;
        self.set_tokens_locked(tokens).await;
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{API_PREFIX}{path}", self.base_url)
    }

    async fn set_tokens_locked(&self, tokens: Option<StoredSessionTokens>) {
        {
            let mut guard = self.tokens.write().await;
            *guard = tokens.clone();
        }
        if let Some(ref hook) = self.token_hook {
            hook(tokens.as_ref());
        }
    }

    async fn send_raw(&self, req: RequestBuilder) -> Result<Response> {
        req.send().await.map_err(|err| {
            if let Some(tls_err) = extract_tls_client_error(&err) {
                tls_err
            } else {
                ClientError::Network(err.to_string())
            }
        })
    }

    async fn check_error(resp: Response) -> Result<Response> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let body = resp.bytes().await.unwrap_or_default();
        let api = serde_json::from_slice::<ApiError>(&body).ok();
        Err(ClientError::Http {
            status: status.as_u16(),
            api,
        })
    }

    async fn decode_json<T: DeserializeOwned>(resp: Response) -> Result<T> {
        let resp = Self::check_error(resp).await?;
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| ClientError::Network(format!("failed to read response body: {e}")))?;
        serde_json::from_slice(&bytes)
            .map_err(|e| ClientError::Protocol(format!("invalid JSON response: {e}")))
    }

    async fn refresh_single_flight(&self, failed_access_token: &str) -> Result<String> {
        let _guard = self.refresh_lock.lock().await;

        let current = self.tokens.read().await.clone();
        let Some(current) = current else {
            return Err(ClientError::AuthRequired);
        };
        if current.access_token != failed_access_token {
            return Ok(current.access_token);
        }

        let resp = self
            .send_raw(
                self.http
                    .post(self.endpoint("/auth/refresh"))
                    .json(&RefreshRequest {
                        refresh_token: current.refresh_token.clone(),
                    }),
            )
            .await?;

        if resp.status() == StatusCode::UNAUTHORIZED || resp.status() == StatusCode::FORBIDDEN {
            self.set_tokens_locked(None).await;
            return Err(ClientError::AuthRequired);
        }

        let new_tokens: AuthTokens = Self::decode_json(resp).await?;
        let updated = StoredSessionTokens::from_auth_tokens(&new_tokens, current.user_id);
        let access = updated.access_token.clone();
        self.set_tokens_locked(Some(updated)).await;
        Ok(access)
    }

    async fn send_authed(
        &self,
        make_req: impl Fn(&Client) -> RequestBuilder,
    ) -> Result<Response> {
        let access_token = self
            .tokens
            .read()
            .await
            .as_ref()
            .map(|t| t.access_token.clone())
            .ok_or(ClientError::AuthRequired)?;

        let resp = self
            .send_raw(make_req(&self.http).bearer_auth(&access_token))
            .await?;

        if resp.status() != StatusCode::UNAUTHORIZED {
            return Self::check_error(resp).await;
        }

        let fresh_access = self.refresh_single_flight(&access_token).await?;
        let retry_resp = self
            .send_raw(make_req(&self.http).bearer_auth(&fresh_access))
            .await?;
        Self::check_error(retry_resp).await
    }

    async fn authed_json<T: DeserializeOwned>(
        &self,
        make_req: impl Fn(&Client) -> RequestBuilder,
    ) -> Result<T> {
        let resp = self.send_authed(make_req).await?;
        Self::decode_json(resp).await
    }

    async fn authed_empty(&self, make_req: impl Fn(&Client) -> RequestBuilder) -> Result<()> {
        let _ = self.send_authed(make_req).await?;
        Ok(())
    }

    // --- Server Info ---

    pub async fn get_server_info(&self) -> Result<ServerInfoResponse> {
        let resp = self
            .send_raw(self.http.get(self.endpoint("/server/info")))
            .await?;
        Self::decode_json(resp).await
    }

    // --- Auth ---

    pub async fn register(&self, req: &RegisterRequest) -> Result<RegisterResponse> {
        let _guard = self.refresh_lock.lock().await;
        let resp = self
            .send_raw(self.http.post(self.endpoint("/auth/register")).json(req))
            .await?;
        let out: RegisterResponse = Self::decode_json(resp).await?;
        if let Some(ref tokens) = out.tokens {
            self.set_tokens_locked(Some(StoredSessionTokens::from_auth_tokens(
                tokens,
                Some(out.user.id),
            )))
            .await;
        }
        Ok(out)
    }

    pub async fn login(&self, req: &LoginRequest) -> Result<LoginResponse> {
        let _guard = self.refresh_lock.lock().await;
        let resp = self
            .send_raw(self.http.post(self.endpoint("/auth/login")).json(req))
            .await?;
        let out: LoginResponse = Self::decode_json(resp).await?;
        if let Some(ref tokens) = out.tokens {
            self.set_tokens_locked(Some(StoredSessionTokens::from_auth_tokens(
                tokens,
                out.user.as_ref().map(|u| u.id),
            )))
            .await;
        }
        Ok(out)
    }

    pub async fn totp_verify(&self, req: &TotpVerifyRequest) -> Result<LoginResponse> {
        let _guard = self.refresh_lock.lock().await;
        let resp = self
            .send_raw(
                self.http
                    .post(self.endpoint("/auth/totp/verify"))
                    .json(req),
            )
            .await?;
        let out: LoginResponse = Self::decode_json(resp).await?;
        if let Some(ref tokens) = out.tokens {
            self.set_tokens_locked(Some(StoredSessionTokens::from_auth_tokens(
                tokens,
                out.user.as_ref().map(|u| u.id),
            )))
            .await;
        }
        Ok(out)
    }

    pub async fn refresh(&self, req: &RefreshRequest) -> Result<AuthTokens> {
        let _guard = self.refresh_lock.lock().await;
        let current = self.tokens.read().await.clone();
        if let Some(ref cur) = current {
            if cur.refresh_token != req.refresh_token {
                let expires_in_secs = cur
                    .access_expires_at
                    .map(|exp| (exp - OffsetDateTime::now_utc()).whole_seconds().max(0) as u64)
                    .unwrap_or(0);
                return Ok(AuthTokens {
                    access_token: cur.access_token.clone(),
                    refresh_token: cur.refresh_token.clone(),
                    expires_in_secs,
                    session_id: cur.session_id,
                    device_id: cur.device_id,
                });
            }
        }

        let resp = self
            .send_raw(self.http.post(self.endpoint("/auth/refresh")).json(req))
            .await?;
        if resp.status() == StatusCode::UNAUTHORIZED || resp.status() == StatusCode::FORBIDDEN {
            self.set_tokens_locked(None).await;
            return Err(ClientError::AuthRequired);
        }
        let out: AuthTokens = Self::decode_json(resp).await?;
        let user_id = current.and_then(|t| t.user_id);
        self.set_tokens_locked(Some(StoredSessionTokens::from_auth_tokens(&out, user_id)))
            .await;
        Ok(out)
    }

    pub async fn logout(&self) -> Result<()> {
        let _guard = self.refresh_lock.lock().await;
        let current = self
            .tokens
            .read()
            .await
            .clone()
            .ok_or(ClientError::AuthRequired)?;
        let body = LogoutRequest {
            refresh_token: Some(current.refresh_token),
        };
        let resp = self
            .send_raw(
                self.http
                    .post(self.endpoint("/auth/logout"))
                    .bearer_auth(&current.access_token)
                    .json(&body),
            )
            .await;
        self.set_tokens_locked(None).await;
        let resp = resp?;
        Self::check_error(resp).await?;
        Ok(())
    }

    // --- Me & Sessions & TOTP & Avatar ---

    pub async fn get_me(&self) -> Result<UserProfile> {
        self.authed_json(|c| c.get(self.endpoint("/me"))).await
    }

    pub async fn update_me(&self, req: &UpdateMeRequest) -> Result<UserProfile> {
        self.authed_json(|c| c.patch(self.endpoint("/me")).json(req))
            .await
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionDto>> {
        self.authed_json(|c| c.get(self.endpoint("/me/sessions")))
            .await
    }

    pub async fn revoke_session(&self, session_id: SessionId) -> Result<()> {
        let url = self.endpoint(&format!("/me/sessions/{session_id}"));
        self.authed_empty(|c| c.delete(&url)).await
    }

    pub async fn put_device_keys(
        &self,
        device_id: DeviceId,
        req: &DeviceKeysRequest,
    ) -> Result<()> {
        let url = self.endpoint(&format!("/me/devices/{device_id}/keys"));
        self.authed_empty(|c| c.put(&url).json(req)).await
    }

    pub async fn totp_setup(&self) -> Result<TotpSetupResponse> {
        self.authed_json(|c| c.post(self.endpoint("/me/totp/setup")))
            .await
    }

    pub async fn totp_enable(&self, req: &TotpEnableRequest) -> Result<TotpEnableResponse> {
        self.authed_json(|c| c.post(self.endpoint("/me/totp/enable")).json(req))
            .await
    }

    pub async fn totp_disable(&self, req: &TotpDisableRequest) -> Result<()> {
        self.authed_empty(|c| c.post(self.endpoint("/me/totp/disable")).json(req))
            .await
    }

    pub async fn upload_avatar(&self, image_bytes: Vec<u8>) -> Result<UserProfile> {
        let url = self.endpoint("/me/avatar");
        self.authed_json(|c| c.post(&url).body(image_bytes.clone()))
            .await
    }

    // --- Users & Moderation ---

    pub async fn list_users(&self, query: &PageQuery) -> Result<Page<UserSummary>> {
        let url = self.endpoint("/users");
        self.authed_json(|c| c.get(&url).query(query)).await
    }

    pub async fn get_user(&self, user_id: UserId) -> Result<UserProfile> {
        let url = self.endpoint(&format!("/users/{user_id}"));
        self.authed_json(|c| c.get(&url)).await
    }

    pub async fn update_user_roles(
        &self,
        user_id: UserId,
        req: &UpdateUserRolesRequest,
    ) -> Result<UserProfile> {
        let url = self.endpoint(&format!("/users/{user_id}/roles"));
        self.authed_json(|c| c.patch(&url).json(req)).await
    }

    pub async fn kick_user(
        &self,
        user_id: UserId,
        req: Option<&ModerationRequest>,
    ) -> Result<ModerationActionDto> {
        let url = self.endpoint(&format!("/users/{user_id}/kick"));
        self.authed_json(|c| match req {
            Some(r) => c.post(&url).json(r),
            None => c.post(&url),
        })
        .await
    }

    pub async fn ban_user(
        &self,
        user_id: UserId,
        req: Option<&ModerationRequest>,
    ) -> Result<ModerationActionDto> {
        let url = self.endpoint(&format!("/users/{user_id}/ban"));
        self.authed_json(|c| match req {
            Some(r) => c.post(&url).json(r),
            None => c.post(&url),
        })
        .await
    }

    pub async fn unban_user(&self, user_id: UserId) -> Result<ModerationActionDto> {
        let url = self.endpoint(&format!("/users/{user_id}/ban"));
        self.authed_json(|c| c.delete(&url)).await
    }

    pub async fn timeout_user(
        &self,
        user_id: UserId,
        req: &ModerationRequest,
    ) -> Result<ModerationActionDto> {
        let url = self.endpoint(&format!("/users/{user_id}/timeout"));
        self.authed_json(|c| c.post(&url).json(req)).await
    }

    // --- Categories, Channels, DMs, Overrides ---

    pub async fn list_categories(&self) -> Result<Vec<CategoryDto>> {
        self.authed_json(|c| c.get(self.endpoint("/categories")))
            .await
    }

    pub async fn create_category(&self, req: &CreateCategoryRequest) -> Result<CategoryDto> {
        self.authed_json(|c| c.post(self.endpoint("/categories")).json(req))
            .await
    }

    pub async fn update_category(
        &self,
        category_id: CategoryId,
        req: &UpdateCategoryRequest,
    ) -> Result<CategoryDto> {
        let url = self.endpoint(&format!("/categories/{category_id}"));
        self.authed_json(|c| c.patch(&url).json(req)).await
    }

    pub async fn delete_category(&self, category_id: CategoryId) -> Result<()> {
        let url = self.endpoint(&format!("/categories/{category_id}"));
        self.authed_empty(|c| c.delete(&url)).await
    }

    pub async fn list_channels(&self) -> Result<Vec<ChannelDto>> {
        self.authed_json(|c| c.get(self.endpoint("/channels")))
            .await
    }

    pub async fn create_channel(&self, req: &CreateChannelRequest) -> Result<ChannelDto> {
        self.authed_json(|c| c.post(self.endpoint("/channels")).json(req))
            .await
    }

    pub async fn get_channel(&self, channel_id: ChannelId) -> Result<ChannelDto> {
        let url = self.endpoint(&format!("/channels/{channel_id}"));
        self.authed_json(|c| c.get(&url)).await
    }

    pub async fn update_channel(
        &self,
        channel_id: ChannelId,
        req: &UpdateChannelRequest,
    ) -> Result<ChannelDto> {
        let url = self.endpoint(&format!("/channels/{channel_id}"));
        self.authed_json(|c| c.patch(&url).json(req)).await
    }

    pub async fn delete_channel(&self, channel_id: ChannelId) -> Result<()> {
        let url = self.endpoint(&format!("/channels/{channel_id}"));
        self.authed_empty(|c| c.delete(&url)).await
    }

    pub async fn join_channel(&self, channel_id: ChannelId) -> Result<ChannelMemberDto> {
        let url = self.endpoint(&format!("/channels/{channel_id}/join"));
        self.authed_json(|c| c.post(&url)).await
    }

    pub async fn leave_channel(&self, channel_id: ChannelId) -> Result<()> {
        let url = self.endpoint(&format!("/channels/{channel_id}/leave"));
        self.authed_empty(|c| c.post(&url)).await
    }

    pub async fn get_channel_member(
        &self,
        channel_id: ChannelId,
        user_id: UserId,
    ) -> Result<ChannelMemberDto> {
        let url = self.endpoint(&format!("/channels/{channel_id}/members/{user_id}"));
        self.authed_json(|c| c.get(&url)).await
    }

    pub async fn upsert_channel_member(
        &self,
        channel_id: ChannelId,
        user_id: UserId,
        req: &UpdateChannelMemberRequest,
    ) -> Result<ChannelMemberDto> {
        let url = self.endpoint(&format!("/channels/{channel_id}/members/{user_id}"));
        self.authed_json(|c| c.put(&url).json(req)).await
    }

    pub async fn remove_channel_member(
        &self,
        channel_id: ChannelId,
        user_id: UserId,
    ) -> Result<()> {
        let url = self.endpoint(&format!("/channels/{channel_id}/members/{user_id}"));
        self.authed_empty(|c| c.delete(&url)).await
    }

    pub async fn set_role_override(
        &self,
        channel_id: ChannelId,
        role_id: RoleId,
        req: &SetPermissionOverrideRequest,
    ) -> Result<ChannelRoleOverrideDto> {
        let url = self.endpoint(&format!("/channels/{channel_id}/overrides/roles/{role_id}"));
        self.authed_json(|c| c.put(&url).json(req)).await
    }

    pub async fn set_member_override(
        &self,
        channel_id: ChannelId,
        user_id: UserId,
        req: &SetPermissionOverrideRequest,
    ) -> Result<ChannelMemberOverrideDto> {
        let url = self.endpoint(&format!("/channels/{channel_id}/overrides/users/{user_id}"));
        self.authed_json(|c| c.put(&url).json(req)).await
    }

    pub async fn create_dm(&self, req: &CreateDmRequest) -> Result<ChannelDto> {
        self.authed_json(|c| c.post(self.endpoint("/dms")).json(req))
            .await
    }

    // --- Messages, Threads, Reactions, Pins, Read State ---

    pub async fn list_messages(
        &self,
        channel_id: ChannelId,
        query: &PageQuery,
    ) -> Result<Page<MessageDto>> {
        let url = self.endpoint(&format!("/channels/{channel_id}/messages"));
        self.authed_json(|c| c.get(&url).query(query)).await
    }

    pub async fn create_message(
        &self,
        channel_id: ChannelId,
        req: &CreateMessageRequest,
    ) -> Result<MessageDto> {
        let url = self.endpoint(&format!("/channels/{channel_id}/messages"));
        self.authed_json(|c| c.post(&url).json(req)).await
    }

    pub async fn get_message(&self, message_id: MessageId) -> Result<MessageDto> {
        let url = self.endpoint(&format!("/messages/{message_id}"));
        self.authed_json(|c| c.get(&url)).await
    }

    pub async fn update_message(
        &self,
        message_id: MessageId,
        req: &UpdateMessageRequest,
    ) -> Result<MessageDto> {
        let url = self.endpoint(&format!("/messages/{message_id}"));
        self.authed_json(|c| c.patch(&url).json(req)).await
    }

    pub async fn delete_message(&self, message_id: MessageId) -> Result<()> {
        let url = self.endpoint(&format!("/messages/{message_id}"));
        self.authed_empty(|c| c.delete(&url)).await
    }

    pub async fn list_message_edits(&self, message_id: MessageId) -> Result<Vec<MessageEditDto>> {
        let url = self.endpoint(&format!("/messages/{message_id}/edits"));
        self.authed_json(|c| c.get(&url)).await
    }

    pub async fn get_thread(
        &self,
        message_id: MessageId,
        query: &PageQuery,
    ) -> Result<ThreadResponse> {
        let url = self.endpoint(&format!("/messages/{message_id}/thread"));
        self.authed_json(|c| c.get(&url).query(query)).await
    }

    fn reaction_url(&self, message_id: MessageId, emoji: &str) -> Result<Url> {
        let mut url = Url::parse(&self.endpoint(&format!("/messages/{message_id}/reactions")))
            .map_err(|e| ClientError::Protocol(format!("invalid reaction URL: {e}")))?;
        url.path_segments_mut()
            .map_err(|_| ClientError::Protocol("cannot modify reaction URL path".into()))?
            .push(emoji);
        Ok(url)
    }

    pub async fn add_reaction(&self, message_id: MessageId, emoji: &str) -> Result<()> {
        let url = self.reaction_url(message_id, emoji)?;
        self.authed_empty(|c| c.request(Method::PUT, url.clone()))
            .await
    }

    pub async fn remove_reaction(
        &self,
        message_id: MessageId,
        emoji: &str,
        user_id: Option<UserId>,
    ) -> Result<()> {
        let url = self.reaction_url(message_id, emoji)?;
        self.authed_empty(|c| {
            let req = c.request(Method::DELETE, url.clone());
            match user_id {
                Some(uid) => req.query(&[("user_id", uid)]),
                None => req,
            }
        })
        .await
    }

    pub async fn list_pins(&self, channel_id: ChannelId) -> Result<Vec<PinDto>> {
        let url = self.endpoint(&format!("/channels/{channel_id}/pins"));
        self.authed_json(|c| c.get(&url)).await
    }

    pub async fn pin_message(
        &self,
        channel_id: ChannelId,
        message_id: MessageId,
    ) -> Result<PinDto> {
        let url = self.endpoint(&format!("/channels/{channel_id}/pins/{message_id}"));
        self.authed_json(|c| c.put(&url)).await
    }

    pub async fn unpin_message(
        &self,
        channel_id: ChannelId,
        message_id: MessageId,
    ) -> Result<()> {
        let url = self.endpoint(&format!("/channels/{channel_id}/pins/{message_id}"));
        self.authed_empty(|c| c.delete(&url)).await
    }

    pub async fn update_read_state(
        &self,
        channel_id: ChannelId,
        req: &UpdateReadStateRequest,
    ) -> Result<ReadStateDto> {
        let url = self.endpoint(&format!("/channels/{channel_id}/read"));
        self.authed_json(|c| c.post(&url).json(req)).await
    }

    // --- Search ---

    pub async fn search_messages(
        &self,
        query: &SearchMessagesQuery,
    ) -> Result<Page<SearchMessageHitDto>> {
        let url = self.endpoint("/search/messages");
        self.authed_json(|c| c.get(&url).query(query)).await
    }

    pub async fn search_files(&self, query: &SearchFilesQuery) -> Result<Page<SearchFileHitDto>> {
        let url = self.endpoint("/search/files");
        self.authed_json(|c| c.get(&url).query(query)).await
    }

    // --- Uploads & Attachments ---

    pub async fn create_upload(&self, req: &CreateUploadRequest) -> Result<UploadSessionDto> {
        self.authed_json(|c| c.post(self.endpoint("/uploads")).json(req))
            .await
    }

    pub async fn get_upload(&self, upload_id: Uuid) -> Result<UploadSessionDto> {
        let url = self.endpoint(&format!("/uploads/{upload_id}"));
        self.authed_json(|c| c.get(&url)).await
    }

    pub async fn put_upload_chunk(
        &self,
        upload_id: Uuid,
        chunk_index: u32,
        chunk_bytes: Vec<u8>,
    ) -> Result<UploadChunkResponse> {
        let url = self.endpoint(&format!("/uploads/{upload_id}/chunks/{chunk_index}"));
        self.authed_json(|c| c.put(&url).body(chunk_bytes.clone()))
            .await
    }

    pub async fn complete_upload(&self, upload_id: Uuid) -> Result<AttachmentDto> {
        let url = self.endpoint(&format!("/uploads/{upload_id}/complete"));
        self.authed_json(|c| c.post(&url)).await
    }

    /// Streams `path` to compute its SHA-256 digest, creates an upload session, uploads missing
    /// chunks with transient retry, and completes the upload.
    pub async fn upload_file_chunked<F>(
        &self,
        channel_id: Option<ChannelId>,
        filename: &str,
        path: &Path,
        encryption: Option<EncryptionMode>,
        encryption_meta: Option<serde_json::Value>,
        mut on_progress: F,
    ) -> Result<AttachmentDto>
    where
        F: FnMut(UploadProgress),
    {
        let mut file = tokio::fs::File::open(path)
            .await
            .map_err(|e| ClientError::Storage(format!("open upload file {}: {e}", path.display())))?;
        let total_bytes = file
            .metadata()
            .await
            .map_err(|e| ClientError::Storage(format!("stat upload file {}: {e}", path.display())))?
            .len();

        let expected_size = i64::try_from(total_bytes)
            .map_err(|_| ClientError::Protocol("file size exceeds i64::MAX".into()))?;

        let sha256_hex = compute_file_sha256(&mut file).await?;
        file.seek(SeekFrom::Start(0))
            .await
            .map_err(|e| ClientError::Storage(format!("seek upload file: {e}")))?;

        let session = self
            .create_upload(&CreateUploadRequest {
                channel_id,
                filename: filename.to_string(),
                expected_size,
                expected_sha256: Some(sha256_hex.clone()),
                encryption,
                encryption_meta,
            })
            .await?;

        let chunk_size = usize::try_from(session.chunk_size_bytes)
            .ok()
            .filter(|&s| s > 0)
            .ok_or_else(|| {
                ClientError::Protocol(format!(
                    "invalid server chunk_size_bytes: {}",
                    session.chunk_size_bytes
                ))
            })?;

        let mut bytes_uploaded = 0u64;
        for chunk_index in 0..session.total_chunks {
            let remaining = total_bytes.saturating_sub(bytes_uploaded);
            let target_len = usize::try_from(remaining.min(chunk_size as u64)).unwrap_or(chunk_size);
            let mut buf = vec![0u8; target_len];
            file.read_exact(&mut buf)
                .await
                .map_err(|e| ClientError::Storage(format!("read chunk {chunk_index}: {e}")))?;

            if !session.received_chunks.contains(&chunk_index) {
                let expected_chunk_sha = hex::encode(Sha256::digest(&buf));
                let chunk_resp = self
                    .put_upload_chunk_with_retry(session.id, chunk_index, &buf)
                    .await?;
                if chunk_resp.sha256 != expected_chunk_sha {
                    return Err(ClientError::Protocol(format!(
                        "chunk {chunk_index} SHA-256 mismatch: expected {expected_chunk_sha}, got {}",
                        chunk_resp.sha256
                    )));
                }
            }

            bytes_uploaded += target_len as u64;
            on_progress(UploadProgress {
                session_id: session.id,
                chunk_index,
                total_chunks: session.total_chunks,
                bytes_uploaded,
                total_bytes,
            });
        }

        let attachment = self.complete_upload(session.id).await?;
        if attachment.sha256 != sha256_hex {
            return Err(ClientError::Protocol(format!(
                "completed attachment SHA-256 mismatch: expected {sha256_hex}, got {}",
                attachment.sha256
            )));
        }
        Ok(attachment)
    }

    async fn put_upload_chunk_with_retry(
        &self,
        upload_id: Uuid,
        chunk_index: u32,
        payload: &[u8],
    ) -> Result<UploadChunkResponse> {
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            match self
                .put_upload_chunk(upload_id, chunk_index, payload.to_vec())
                .await
            {
                Ok(resp) => return Ok(resp),
                Err(err) if attempt < UPLOAD_CHUNK_MAX_ATTEMPTS && is_retryable(&err) => {
                    tokio::time::sleep(Duration::from_millis(100 * attempt as u64)).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Streams an attachment's bytes directly into `writer` without buffering the whole payload.
    pub async fn download_attachment_to_writer<W>(
        &self,
        attachment_id: AttachmentId,
        writer: &mut W,
    ) -> Result<u64>
    where
        W: AsyncWrite + Unpin,
    {
        let url = self.endpoint(&format!("/attachments/{attachment_id}"));
        let mut resp = self.send_authed(|c| c.get(&url)).await?;
        let mut total = 0u64;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| ClientError::Network(format!("failed to read attachment chunk: {e}")))?
        {
            writer
                .write_all(&chunk)
                .await
                .map_err(|e| ClientError::Storage(format!("failed to write attachment: {e}")))?;
            total += chunk.len() as u64;
        }
        writer
            .flush()
            .await
            .map_err(|e| ClientError::Storage(format!("failed to flush attachment: {e}")))?;
        Ok(total)
    }

    pub async fn get_attachment(&self, attachment_id: AttachmentId) -> Result<Vec<u8>> {
        let url = self.endpoint(&format!("/attachments/{attachment_id}"));
        let resp = self.send_authed(|c| c.get(&url)).await?;
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| ClientError::Network(format!("failed to read attachment: {e}")))?;
        Ok(bytes.to_vec())
    }

    pub async fn get_attachment_thumb(&self, attachment_id: AttachmentId) -> Result<Vec<u8>> {
        let url = self.endpoint(&format!("/attachments/{attachment_id}/thumb"));
        let resp = self.send_authed(|c| c.get(&url)).await?;
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| ClientError::Network(format!("failed to read thumbnail: {e}")))?;
        Ok(bytes.to_vec())
    }

    // --- Admin ---

    pub async fn get_workspace(&self) -> Result<WorkspaceSettingsDto> {
        self.authed_json(|c| c.get(self.endpoint("/admin/workspace")))
            .await
    }

    pub async fn update_workspace(
        &self,
        req: &UpdateWorkspaceRequest,
    ) -> Result<WorkspaceSettingsDto> {
        self.authed_json(|c| c.patch(self.endpoint("/admin/workspace")).json(req))
            .await
    }

    pub async fn list_roles(&self) -> Result<Vec<RoleDto>> {
        self.authed_json(|c| c.get(self.endpoint("/admin/roles")))
            .await
    }

    pub async fn create_role(&self, req: &CreateRoleRequest) -> Result<RoleDto> {
        self.authed_json(|c| c.post(self.endpoint("/admin/roles")).json(req))
            .await
    }

    pub async fn update_role(&self, role_id: RoleId, req: &UpdateRoleRequest) -> Result<RoleDto> {
        let url = self.endpoint(&format!("/admin/roles/{role_id}"));
        self.authed_json(|c| c.patch(&url).json(req)).await
    }

    pub async fn delete_role(&self, role_id: RoleId) -> Result<()> {
        let url = self.endpoint(&format!("/admin/roles/{role_id}"));
        self.authed_empty(|c| c.delete(&url)).await
    }

    pub async fn list_invites(&self) -> Result<Vec<InviteDto>> {
        self.authed_json(|c| c.get(self.endpoint("/admin/invites")))
            .await
    }

    pub async fn create_invite(&self, req: &CreateInviteRequest) -> Result<InviteDto> {
        self.authed_json(|c| c.post(self.endpoint("/admin/invites")).json(req))
            .await
    }

    pub async fn revoke_invite(&self, invite_id: InviteId) -> Result<()> {
        let url = self.endpoint(&format!("/admin/invites/{invite_id}"));
        self.authed_empty(|c| c.delete(&url)).await
    }

    pub async fn list_pending_users(&self) -> Result<Vec<UserSummary>> {
        self.authed_json(|c| c.get(self.endpoint("/admin/pending-users")))
            .await
    }

    pub async fn approve_pending_user(&self, user_id: UserId) -> Result<UserProfile> {
        let url = self.endpoint(&format!("/admin/pending-users/{user_id}/approve"));
        self.authed_json(|c| c.post(&url)).await
    }

    pub async fn reject_pending_user(&self, user_id: UserId) -> Result<()> {
        let url = self.endpoint(&format!("/admin/pending-users/{user_id}/reject"));
        self.authed_empty(|c| c.post(&url)).await
    }

    pub async fn list_audit_logs(&self, query: &AuditLogQuery) -> Result<Page<AuditLogDto>> {
        let url = self.endpoint("/admin/audit-logs");
        self.authed_json(|c| c.get(&url).query(query)).await
    }

    pub async fn get_storage_stats(&self) -> Result<StorageStatsDto> {
        self.authed_json(|c| c.get(self.endpoint("/admin/storage")))
            .await
    }
}

async fn compute_file_sha256(file: &mut tokio::fs::File) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_BUF_BYTES];
    loop {
        let n = file
            .read(&mut buf)
            .await
            .map_err(|e| ClientError::Storage(format!("hash upload file: {e}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn is_retryable(err: &ClientError) -> bool {
    match err {
        ClientError::Network(_) => true,
        ClientError::Http { status, .. } => *status == 429 || *status >= 500,
        _ => false,
    }
}
