use aes_gcm::{
    Aes256Gcm, KeyInit,
    aead::{Aead, Payload},
};
use anyhow::{Context, bail};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use chrono::{DateTime, SecondsFormat, Utc};
use cultcache_rs::DatabaseEntry;
use cultmesh_rs::{CultMesh, CultMeshNodeOptions, CultMeshRudpSnapshotOptions};
use cultnet_rs::{
    CULTNET_OPERATION_CONNECTION_ID, CultNetMessage, CultNetRudpSocketTransportConnection,
    CultNetRudpSocketTransportOptions,
};
use hmac::{Hmac, Mac};
use jsonwebtoken::{
    Algorithm, DecodingKey, Validation, decode, decode_header,
    jwk::{Jwk, JwkSet},
};
use rand::RngCore;
use reqwest::Client;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    net::{SocketAddr, UdpSocket},
    path::PathBuf,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

const APP_SLUG: &str = "ghostlight";
const PRIVATE_SERVICE: &str = "heimdall.private.commands";
const PRIVATE_ENVELOPE_SCHEMA: &str = "heimdall.private_command_envelope.v1";

/// Heimdall answered a private command with status denied. Distinct from a
/// transport failure so the refresh loop never reads a message string.
#[derive(Debug, thiserror::Error)]
#[error("Heimdall denied the private command: {diagnostics}")]
pub(crate) struct HeimdallDenied {
    pub(crate) diagnostics: String,
}

/// Heimdall's signing keys could not be fetched, so a receipt could not be
/// judged either way. Distinct from a receipt that positively fails
/// verification: the refresh loop keeps the receipt for this and revokes for
/// that. It carries an error class and never the fetch error itself, whose
/// text names the key-set URL: an error never echoes an input value.
#[derive(Debug, thiserror::Error)]
#[error("Heimdall signing keys unavailable: the key-set fetch {class}")]
pub(crate) struct VerificationUnavailable {
    class: &'static str,
}

impl VerificationUnavailable {
    fn of_fetch(error: &reqwest::Error) -> Self {
        let class = if error.is_timeout() {
            "timed out"
        } else if error.is_connect() {
            "could not connect"
        } else if error.is_status() {
            "returned an error status"
        } else if error.is_decode() {
            "returned an unreadable key set"
        } else {
            "failed"
        };
        Self { class }
    }

    #[cfg(test)]
    pub(crate) fn new(class: &'static str) -> Self {
        Self { class }
    }
}

/// How long a fetched signing-key set is trusted before it is fetched again.
const JWKS_TTL: Duration = Duration::from_secs(300);

/// The last fetched signing-key set and when it was fetched.
#[derive(Default)]
pub(crate) struct JwksCache {
    fetched: Option<(Instant, JwkSet)>,
}

impl JwksCache {
    /// The key published under `kid`, if the cached set is still fresh and
    /// holds it. A miss on a fresh set still refetches, so a rotated key is
    /// found.
    pub(crate) fn key(&self, kid: &str, now: Instant) -> Option<Jwk> {
        let (fetched_at, set) = self.fetched.as_ref()?;
        if now.saturating_duration_since(*fetched_at) >= JWKS_TTL {
            return None;
        }
        set.find(kid).cloned()
    }

    pub(crate) fn store(&mut self, set: JwkSet, now: Instant) {
        self.fetched = Some((now, set));
    }
}

/// The two Heimdall calls the refresh loop makes, as a port so a scripted
/// Heimdall can stand in for the real one.
#[async_trait::async_trait]
pub(crate) trait SessionRefresher {
    async fn refresh(
        &self,
        refresh_token: &str,
        idempotency_key: &str,
    ) -> anyhow::Result<AuthCompletionReceipt>;

    async fn verify_refresh(
        &self,
        completion: AuthCompletionReceipt,
    ) -> anyhow::Result<VerifiedSessionRefresh>;
}

#[async_trait::async_trait]
impl SessionRefresher for HeimdallClient {
    async fn refresh(
        &self,
        refresh_token: &str,
        idempotency_key: &str,
    ) -> anyhow::Result<AuthCompletionReceipt> {
        HeimdallClient::refresh(self, refresh_token, idempotency_key).await
    }

    async fn verify_refresh(
        &self,
        completion: AuthCompletionReceipt,
    ) -> anyhow::Result<VerifiedSessionRefresh> {
        HeimdallClient::verify_refresh(self, completion).await
    }
}

/// A sign-in provider Heimdall may be asked to authenticate with. The Dungeon
/// owns which of them it offers; Heimdall's app profile owns which it accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthProvider {
    Google,
    Discord,
    Twitch,
}

impl AuthProvider {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "google" => Some(Self::Google),
            "discord" => Some(Self::Discord),
            "twitch" => Some(Self::Twitch),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Google => "google",
            Self::Discord => "discord",
            Self::Twitch => "twitch",
        }
    }

    /// The offered set from `GHOSTLIGHT_AUTH_PROVIDERS`, a comma list. An
    /// unnamed provider is a startup error, not a silent drop.
    fn set_from(value: &str) -> anyhow::Result<Vec<Self>> {
        let mut set = Vec::new();
        for name in value.split(',').map(str::trim).filter(|name| !name.is_empty()) {
            let provider = Self::parse(name)
                .with_context(|| format!("GHOSTLIGHT_AUTH_PROVIDERS names an unknown provider {name:?}"))?;
            if !set.contains(&provider) {
                set.push(provider);
            }
        }
        anyhow::ensure!(!set.is_empty(), "GHOSTLIGHT_AUTH_PROVIDERS names no provider");
        Ok(set)
    }
}

/// The sign-in half of Heimdall the HTTP handlers use, as a port so a scripted
/// Heimdall can stand in for the real one. The refresh loop's half is the
/// supertrait.
#[async_trait::async_trait]
pub(crate) trait HeimdallPort: SessionRefresher + Send + Sync {
    /// The provider named, if the Dungeon offers it.
    fn offered(&self, name: &str) -> Option<AuthProvider>;

    async fn begin(
        &self,
        provider: AuthProvider,
        idempotency_key: &str,
    ) -> anyhow::Result<AuthBeginReceipt>;

    async fn complete(
        &self,
        handle: &str,
        idempotency_key: &str,
    ) -> anyhow::Result<AuthCompletionReceipt>;

    async fn verify_completion(
        &self,
        completion: AuthCompletionReceipt,
    ) -> anyhow::Result<VerifiedSessionAdmission>;

    async fn logout(
        &self,
        refresh_token: &str,
        idempotency_key: &str,
    ) -> anyhow::Result<AuthLogoutReceipt>;
}

#[async_trait::async_trait]
impl HeimdallPort for HeimdallClient {
    fn offered(&self, name: &str) -> Option<AuthProvider> {
        AuthProvider::parse(name).filter(|provider| self.providers.contains(provider))
    }

    async fn begin(
        &self,
        provider: AuthProvider,
        idempotency_key: &str,
    ) -> anyhow::Result<AuthBeginReceipt> {
        HeimdallClient::begin(self, provider, idempotency_key).await
    }

    async fn complete(
        &self,
        handle: &str,
        idempotency_key: &str,
    ) -> anyhow::Result<AuthCompletionReceipt> {
        HeimdallClient::complete(self, handle, idempotency_key).await
    }

    async fn verify_completion(
        &self,
        completion: AuthCompletionReceipt,
    ) -> anyhow::Result<VerifiedSessionAdmission> {
        HeimdallClient::verify_completion(self, completion).await
    }

    async fn logout(
        &self,
        refresh_token: &str,
        idempotency_key: &str,
    ) -> anyhow::Result<AuthLogoutReceipt> {
        HeimdallClient::logout(self, refresh_token, idempotency_key).await
    }
}
#[derive(Clone)]
struct DiscordGate {
    guild_id: String,
    role_id: String,
}

impl DiscordGate {
    fn policy(&self) -> DiscordRolePolicy<'_> {
        DiscordRolePolicy {
            kind: "discord_role_access",
            guild_id: &self.guild_id,
            allowed_role_ids: [&self.role_id],
        }
    }
}


#[derive(Clone)]
pub struct HeimdallClient {
    http: Client,
    issuer: String,
    public_app_url: String,
    providers: Vec<AuthProvider>,
    /// The Discord guild-role policy Heimdall's ghostlight profile demands with a
    /// Discord sign-in. It gates Discord only; the Dungeon's invite and account
    /// gate every other provider.
    discord: Option<DiscordGate>,
    boundary_locator: HeimdallBoundaryLocator,
    runtime_id: String,
    shared_secret: String,
    jwks: Arc<StdMutex<JwksCache>>,
}

/// Idunn's projection of a managed Heimdall dependency, when Heimdall is a
/// v2-managed target (it is not, as of this cut: every v2 deploy of it has
/// failed and it still runs as the legacy `heimdall.service`, so
/// `runtime.rs` always passes `None` here). Not an Idunn dependency in
/// `deployment/idunn/recipe.toml` right now, but the type stays owned here
/// so `require_expected_heimdall_boundary` below can resume checking a
/// discovered boundary against it the moment Heimdall returns as a managed
/// dependency, without re-deriving this shape from scratch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HeimdallDependencyBinding {
    pub(crate) provider_id: String,
    pub(crate) endpoint: SocketAddr,
}

#[derive(Clone)]
enum HeimdallBoundaryLocator {
    Odin {
        endpoint: SocketAddr,
        expected: Option<HeimdallDependencyBinding>,
    },
    #[cfg(test)]
    Fixed(ResolvedHeimdallBoundary),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ResolvedHeimdallBoundary {
    endpoint: SocketAddr,
    daemon_id: String,
    operations: Vec<String>,
}

#[derive(Clone, Debug, DatabaseEntry)]
#[cultcache(
    type = "heimdall.command_boundary",
    schema = "heimdall.command_boundary.v1"
)]
struct HeimdallCommandBoundaryCatalogEntry {
    #[cultcache(key = 0)]
    value: serde_json::Value,
}

/// Heimdall owns this document and the receipts below; Dungeon reads the
/// fields it needs and ignores the rest. Only the signed `PrivateEnvelope`,
/// whose shape both sides fix, rejects unknown fields.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HeimdallCommandBoundaryRecord {
    schema: String,
    boundary_id: String,
    daemon_id: String,
    provider_id: String,
    updated_at: String,
    commands: Vec<HeimdallBoundaryCommand>,
    private_route: HeimdallPrivateRoute,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HeimdallBoundaryCommand {
    operation: String,
    request_schema: String,
    response_schema: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HeimdallPrivateRoute {
    endpoint: String,
    exposure: String,
    authentication: String,
    secret_bearing: bool,
}

cultmesh_rs::cultmesh_documents!(HeimdallDiscoveryDocuments {
    HeimdallCommandBoundaryCatalogEntry => "heimdall.command_boundary.v1",
});

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct PrivateEnvelope {
    schema: String,
    app_slug: String,
    operation: String,
    content_schema: String,
    issued_at: String,
    expires_at: String,
    nonce: String,
    idempotency_key: String,
    iv: String,
    ciphertext: String,
    auth_tag: String,
    signature: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BeginCommand<'a> {
    provider: &'a str,
    mode: &'a str,
    return_to: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    entitlement_policy: Option<DiscordRolePolicy<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RefreshCommand<'a> {
    schema: &'static str,
    refresh_token: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    entitlement_policy: Option<DiscordRolePolicy<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LogoutCommand<'a> {
    schema: &'static str,
    refresh_token: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DiscordRolePolicy<'a> {
    kind: &'a str,
    guild_id: &'a str,
    allowed_role_ids: [&'a str; 1],
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthBeginReceipt {
    pub status: String,
    pub handle: String,
    pub expires_at: String,
    pub navigation: AuthNavigation,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthNavigation {
    pub url: String,
    pub allowed_origins: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthCompletionReceipt {
    pub status: String,
    pub handle: Option<String>,
    pub error: Option<String>,
    pub account: Option<AccountSummary>,
    pub session: Option<HeimdallSession>,
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub refresh: Option<RefreshSummary>,
    #[serde(default)]
    pub shared_capabilities: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AccountSummary {
    pub id: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeimdallSession {
    pub account_id: String,
    pub session_id: String,
    pub app_slug: String,
    pub access_revision: u64,
    pub expires_at: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshSummary {
    pub expires_at: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthLogoutReceipt {
    pub status: String,
    pub session_id: String,
    pub access_revision: u64,
    pub revoked_at: String,
}

#[derive(Debug, Deserialize)]
pub struct AccessClaims {
    pub iss: String,
    pub aud: String,
    pub sub: String,
    pub sid: String,
    pub exp: u64,
    pub typ: String,
    pub account_id: String,
    pub access_revision: u64,
    pub capabilities: Vec<String>,
    pub app: AppClaim,
}

#[derive(Debug, Deserialize)]
pub struct AppClaim {
    pub slug: String,
}

/// Opaque session material admitted only after a signed Heimdall completion
/// and its response envelope agree exactly.
pub(crate) struct VerifiedSessionAdmission(VerifiedSessionMaterial);

/// Opaque refresh material admitted only after a signed Heimdall refresh and
/// its response envelope agree exactly.
pub(crate) struct VerifiedSessionRefresh(VerifiedSessionMaterial);

struct VerifiedSessionMaterial {
    account_id: String,
    heimdall_session_id: String,
    access_revision: u64,
    capabilities: Vec<String>,
    access_expires_at: DateTime<Utc>,
    refresh_expires_at: DateTime<Utc>,
    refresh_claim: String,
}

macro_rules! verified_session_accessors {
    ($name:ident) => {
        impl $name {
            pub(crate) fn account_id(&self) -> &str {
                &self.0.account_id
            }

            pub(crate) fn heimdall_session_id(&self) -> &str {
                &self.0.heimdall_session_id
            }

            pub(crate) fn access_revision(&self) -> u64 {
                self.0.access_revision
            }

            pub(crate) fn capabilities(&self) -> &[String] {
                &self.0.capabilities
            }

            pub(crate) fn access_expires_at(&self) -> DateTime<Utc> {
                self.0.access_expires_at.to_owned()
            }

            pub(crate) fn refresh_expires_at(&self) -> DateTime<Utc> {
                self.0.refresh_expires_at.to_owned()
            }

            pub(crate) fn refresh_claim(&self) -> &str {
                &self.0.refresh_claim
            }
        }
    };
}

verified_session_accessors!(VerifiedSessionAdmission);
verified_session_accessors!(VerifiedSessionRefresh);

#[cfg(test)]
impl VerifiedSessionAdmission {
    pub(crate) fn fixture(
        account_id: impl Into<String>,
        heimdall_session_id: impl Into<String>,
        access_revision: u64,
        access_expires_at: DateTime<Utc>,
        refresh_expires_at: DateTime<Utc>,
        refresh_claim: impl Into<String>,
    ) -> Self {
        Self(VerifiedSessionMaterial {
            account_id: account_id.into(),
            heimdall_session_id: heimdall_session_id.into(),
            access_revision,
            capabilities: vec!["app_access".into()],
            access_expires_at,
            refresh_expires_at,
            refresh_claim: refresh_claim.into(),
        })
    }
}

#[cfg(test)]
impl VerifiedSessionRefresh {
    pub(crate) fn fixture(
        account_id: impl Into<String>,
        heimdall_session_id: impl Into<String>,
        access_revision: u64,
        access_expires_at: DateTime<Utc>,
        refresh_expires_at: DateTime<Utc>,
        refresh_claim: impl Into<String>,
    ) -> Self {
        Self(VerifiedSessionMaterial {
            account_id: account_id.into(),
            heimdall_session_id: heimdall_session_id.into(),
            access_revision,
            capabilities: vec!["app_access".into()],
            access_expires_at,
            refresh_expires_at,
            refresh_claim: refresh_claim.into(),
        })
    }
}

impl HeimdallClient {
    pub fn from_env(
        runtime_id: &str,
        odin_endpoint: SocketAddr,
        expected: Option<HeimdallDependencyBinding>,
    ) -> anyhow::Result<Self> {
        if runtime_id.is_empty() || runtime_id.trim() != runtime_id {
            bail!("Ghostlight runtime identity is not canonical");
        }
        let secret_path = std::env::var_os("GHOSTLIGHT_HEIMDALL_APP_SECRET_FILE")
            .map(PathBuf::from)
            .context("GHOSTLIGHT_HEIMDALL_APP_SECRET_FILE is required")?;
        let shared_secret = std::fs::read_to_string(&secret_path)
            .with_context(|| format!("failed to read {}", secret_path.display()))?
            .trim()
            .to_owned();
        if shared_secret.is_empty() {
            bail!("Ghostlight's Heimdall app secret is empty");
        }
        let providers = AuthProvider::set_from(
            &std::env::var("GHOSTLIGHT_AUTH_PROVIDERS").unwrap_or_else(|_| "discord".into()),
        )?;
        // Heimdall's ghostlight profile demands the Discord role policy on
        // every begin and refresh, so it is required when Discord is offered
        // and still carried on refresh when it is configured without it.
        let discord = if providers.contains(&AuthProvider::Discord) {
            Some(DiscordGate {
                guild_id: required_env("GHOSTLIGHT_DISCORD_GUILD_ID")?,
                role_id: required_env("GHOSTLIGHT_DISCORD_ROLE_ID")?,
            })
        } else {
            match (
                required_env("GHOSTLIGHT_DISCORD_GUILD_ID"),
                required_env("GHOSTLIGHT_DISCORD_ROLE_ID"),
            ) {
                (Ok(guild_id), Ok(role_id)) => Some(DiscordGate { guild_id, role_id }),
                _ => None,
            }
        };
        Ok(Self {
            http: Client::builder().timeout(Duration::from_secs(10)).build()?,
            issuer: std::env::var("GHOSTLIGHT_HEIMDALL_BASE_URL")
                .unwrap_or_else(|_| "https://heimdall.gamecult.org".into())
                .trim_end_matches('/')
                .into(),
            public_app_url: std::env::var("GHOSTLIGHT_PUBLIC_APP_URL")
                .unwrap_or_else(|_| "https://yggdrasil.gamecult.org/ghostlight/".into()),
            providers,
            discord,
            boundary_locator: HeimdallBoundaryLocator::Odin {
                endpoint: odin_endpoint,
                expected,
            },
            runtime_id: runtime_id.into(),
            shared_secret,
            jwks: Arc::default(),
        })
    }

    #[cfg(test)]
    pub fn fixture() -> Self {
        Self {
            http: Client::new(),
            issuer: "https://heimdall.invalid".into(),
            public_app_url: "https://ghostlight.invalid/".into(),
            providers: vec![AuthProvider::Google, AuthProvider::Discord, AuthProvider::Twitch],
            discord: Some(DiscordGate {
                guild_id: "guild-kltst".into(),
                role_id: "role-kltst".into(),
            }),
            boundary_locator: HeimdallBoundaryLocator::Fixed(ResolvedHeimdallBoundary {
                endpoint: "127.0.0.1:9".parse().unwrap(),
                daemon_id: "yggdrasil-heimdall".into(),
                operations: vec![
                    "heimdall.auth.begin".into(),
                    "heimdall.auth.complete".into(),
                    "heimdall.auth.refresh".into(),
                    "heimdall.auth.logout".into(),
                ],
            }),
            runtime_id: "ghostlight-test-runtime".into(),
            shared_secret: "fixture-secret".into(),
            jwks: Arc::default(),
        }
    }

    /// The same client against another issuer, for tests that stand up their own.
    #[cfg(test)]
    pub(crate) fn with_issuer(mut self, issuer: impl Into<String>) -> Self {
        self.issuer = issuer.into();
        self
    }

    fn begin_command(&self, provider: AuthProvider) -> BeginCommand<'_> {
        BeginCommand {
            provider: provider.as_str(),
            mode: "sign_in",
            return_to: &self.public_app_url,
            // The Discord role gate rides the Discord sign-in only.
            entitlement_policy: self
                .discord
                .as_ref()
                .filter(|_| provider == AuthProvider::Discord)
                .map(DiscordGate::policy),
        }
    }

    pub async fn begin(
        &self,
        provider: AuthProvider,
        idempotency_key: &str,
    ) -> anyhow::Result<AuthBeginReceipt> {
        let payload = self.begin_command(provider);
        self.invoke(
            "heimdall.auth.begin",
            "heimdall.auth_begin_command.v1",
            idempotency_key,
            &payload,
            "heimdall.auth_begin_receipt.v1",
        )
        .await
    }

    pub async fn complete(
        &self,
        handle: &str,
        idempotency_key: &str,
    ) -> anyhow::Result<AuthCompletionReceipt> {
        self.invoke(
            "heimdall.auth.complete",
            "heimdall.auth_complete_command.v1",
            idempotency_key,
            &serde_json::json!({"handle": handle}),
            "heimdall.auth_completion_receipt.v1",
        )
        .await
    }

    pub async fn refresh(
        &self,
        refresh_token: &str,
        idempotency_key: &str,
    ) -> anyhow::Result<AuthCompletionReceipt> {
        let payload = RefreshCommand {
            schema: "heimdall.auth_refresh_command.v1",
            refresh_token,
            entitlement_policy: self.discord.as_ref().map(DiscordGate::policy),
        };
        self.invoke(
            "heimdall.auth.refresh",
            "heimdall.auth_refresh_command.v1",
            idempotency_key,
            &payload,
            "heimdall.auth_refresh_receipt.v1",
        )
        .await
    }

    pub async fn logout(
        &self,
        refresh_token: &str,
        idempotency_key: &str,
    ) -> anyhow::Result<AuthLogoutReceipt> {
        let payload = LogoutCommand {
            schema: "heimdall.auth_logout_command.v1",
            refresh_token,
        };
        self.invoke(
            "heimdall.auth.logout",
            "heimdall.auth_logout_command.v1",
            idempotency_key,
            &payload,
            "heimdall.auth_logout_receipt.v1",
        )
        .await
    }

    pub async fn verify_completion(
        &self,
        completion: AuthCompletionReceipt,
    ) -> anyhow::Result<VerifiedSessionAdmission> {
        if completion.status != "authenticated" {
            bail!("Heimdall completion is not authenticated");
        }
        let token = completion
            .access_token
            .as_deref()
            .context("Heimdall omitted the access token")?;
        let claims = self.verify_access(token).await?;
        verify_claim_binding(&completion, &claims, true)?;
        Ok(VerifiedSessionAdmission(verified_session_material(
            completion, claims,
        )?))
    }

    pub async fn verify_refresh(
        &self,
        completion: AuthCompletionReceipt,
    ) -> anyhow::Result<VerifiedSessionRefresh> {
        if completion.status != "authenticated" {
            bail!("Heimdall refresh is not authenticated");
        }
        let token = completion
            .access_token
            .as_deref()
            .context("Heimdall refresh omitted the access token")?;
        let claims = self.verify_access(token).await?;
        verify_claim_binding(&completion, &claims, false)?;
        Ok(VerifiedSessionRefresh(verified_session_material(
            completion, claims,
        )?))
    }

    async fn fetch_jwks(&self) -> Result<JwkSet, reqwest::Error> {
        self.http
            .get(format!("{}/.well-known/jwks.json", self.issuer))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }

    async fn verify_access(&self, token: &str) -> anyhow::Result<AccessClaims> {
        let header = decode_header(token)?;
        if header.alg != Algorithm::EdDSA {
            bail!("Heimdall used an unsupported signing algorithm");
        }
        let kid = header.kid.context("Heimdall token omitted kid")?;
        let cached = self.jwks.lock().expect("jwks cache").key(&kid, Instant::now());
        let jwk = match cached {
            Some(jwk) => jwk,
            None => {
                let set = self
                    .fetch_jwks()
                    .await
                    .map_err(|error| VerificationUnavailable::of_fetch(&error))?;
                let jwk = set.find(&kid).cloned();
                self.jwks
                    .lock()
                    .expect("jwks cache")
                    .store(set, Instant::now());
                jwk.context("Heimdall signing key was not published")?
            }
        };
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.set_audience(&[APP_SLUG]);
        validation.set_issuer(&[self.issuer.as_str()]);
        let claims =
            decode::<AccessClaims>(token, &DecodingKey::from_jwk(&jwk)?, &validation)?.claims;
        if claims.typ != "heimdall_access"
            || claims.aud != APP_SLUG
            || claims.iss != self.issuer
            || claims.sub != claims.account_id
            || claims.app.slug != APP_SLUG
            || !claims
                .capabilities
                .iter()
                .any(|value| value == "app_access")
        {
            bail!("Heimdall claim did not grant Ghostlight app_access");
        }
        Ok(claims)
    }

    async fn invoke<T: DeserializeOwned>(
        &self,
        operation: &str,
        content_schema: &str,
        idempotency_key: &str,
        payload: &impl Serialize,
        expected_schema: &str,
    ) -> anyhow::Result<T> {
        let envelope = seal_envelope(
            operation,
            content_schema,
            idempotency_key,
            &self.shared_secret,
            payload,
        )?;
        let boundary_locator = self.boundary_locator.clone();
        let runtime_id = self.runtime_id.clone();
        let operation = operation.to_owned();
        let request_payload = STANDARD.encode(rmp_serde::to_vec_named(&envelope)?);
        let transport_operation = operation.clone();
        let response = tokio::task::spawn_blocking(move || {
            let boundary = boundary_locator.resolve(&runtime_id, &transport_operation)?;
            invoke_operation(
                boundary.endpoint,
                &boundary.daemon_id,
                &runtime_id,
                &transport_operation,
                request_payload,
            )
        })
        .await??;
        let CultNetMessage::OperationResponse {
            status,
            payload_schema,
            payload_encoding,
            payload,
            diagnostics,
            ..
        } = response
        else {
            bail!("Heimdall returned a non-operation response");
        };
        refuse_denied(&status, &diagnostics)?;
        if payload_schema != PRIVATE_ENVELOPE_SCHEMA || payload_encoding != "messagepack-base64" {
            bail!("Heimdall returned the wrong private response contract");
        }
        let sealed: PrivateEnvelope = rmp_serde::from_slice(&STANDARD.decode(payload)?)?;
        validate_private_response_binding(&sealed, &operation, expected_schema, idempotency_key)?;
        open_envelope(&sealed, &self.shared_secret)
    }
}

/// A response with status denied is Heimdall's answer, not a transport
/// failure: it becomes the typed `HeimdallDenied`.
fn refuse_denied(status: &str, diagnostics: &[String]) -> anyhow::Result<()> {
    if status == "denied" {
        return Err(HeimdallDenied {
            diagnostics: diagnostics.join("; "),
        }
        .into());
    }
    Ok(())
}

fn validate_private_response_binding(
    envelope: &PrivateEnvelope,
    operation: &str,
    content_schema: &str,
    idempotency_key: &str,
) -> anyhow::Result<()> {
    if envelope.app_slug != APP_SLUG {
        bail!("Heimdall private response belongs to another app");
    }
    if envelope.operation != operation || envelope.content_schema != content_schema {
        bail!("Heimdall private response disagrees with the requested operation");
    }
    if envelope.idempotency_key != idempotency_key {
        bail!("Heimdall private response belongs to another request");
    }
    Ok(())
}

fn verify_claim_binding(
    completion: &AuthCompletionReceipt,
    claims: &AccessClaims,
    require_account_summary: bool,
) -> anyhow::Result<()> {
    if require_account_summary && completion.account.is_none() {
        bail!("Heimdall omitted the account");
    }
    if completion
        .account
        .as_ref()
        .is_some_and(|account| account.id != claims.account_id)
    {
        bail!("Heimdall account summary disagrees with its signed claim");
    }
    let session = completion
        .session
        .as_ref()
        .context("Heimdall omitted the session")?;
    if session.account_id != claims.account_id
        || session.session_id != claims.sid
        || session.access_revision != claims.access_revision
        || session.app_slug != APP_SLUG
    {
        bail!("Heimdall session fields disagree with its signed claim");
    }
    Ok(())
}

fn verified_session_material(
    completion: AuthCompletionReceipt,
    claims: AccessClaims,
) -> anyhow::Result<VerifiedSessionMaterial> {
    if !completion
        .shared_capabilities
        .iter()
        .any(|value| value == "app_access")
    {
        bail!("Heimdall response did not expose signed app_access");
    }
    let session = completion
        .session
        .as_ref()
        .context("Heimdall omitted the verified session")?;
    let access_expiry = i64::try_from(claims.exp).context("Heimdall access expiry is too large")?;
    let access_expires_at =
        DateTime::from_timestamp(access_expiry, 0).context("Heimdall access expiry is invalid")?;
    // Heimdall's session record lives as long as its refresh token, so the
    // session expiry it reports is the refresh expiry (Heimdall
    // `issueAccessClaim`: `session.expiresAt` and `refresh.expiresAt` are both
    // the record's `expiresAt`); only the signed access claim carries the
    // shorter access expiry.
    let session_expires_at: DateTime<Utc> = session
        .expires_at
        .parse()
        .context("Heimdall session expiry is invalid")?;
    let refresh_expires_at: DateTime<Utc> = completion
        .refresh
        .as_ref()
        .context("Heimdall omitted refresh expiry")?
        .expires_at
        .parse()
        .context("Heimdall refresh expiry is invalid")?;
    if session_expires_at != refresh_expires_at {
        bail!("Heimdall session expiry disagrees with its refresh expiry");
    }
    if refresh_expires_at <= access_expires_at {
        bail!("Heimdall refresh expiry does not outlive access");
    }
    let refresh_claim = completion
        .refresh_token
        .context("Heimdall omitted its refresh claim")?;
    if refresh_claim.is_empty() || refresh_claim.trim() != refresh_claim {
        bail!("Heimdall refresh claim is empty or noncanonical");
    }
    Ok(VerifiedSessionMaterial {
        account_id: claims.account_id,
        heimdall_session_id: claims.sid,
        access_revision: claims.access_revision,
        capabilities: claims.capabilities,
        access_expires_at,
        refresh_expires_at,
        refresh_claim,
    })
}

fn invoke_operation(
    endpoint: SocketAddr,
    target_runtime_id: &str,
    runtime_id: &str,
    operation: &str,
    payload: String,
) -> anyhow::Result<CultNetMessage> {
    let socket = UdpSocket::bind("127.0.0.1:0")?;
    socket.set_read_timeout(Some(Duration::from_millis(25)))?;
    let mut options = CultNetRudpSocketTransportOptions::client(
        runtime_id.to_owned(),
        socket,
        endpoint,
        CULTNET_OPERATION_CONNECTION_ID,
    );
    options.max_fragment_bytes = Some(2_048);
    let mut transport = CultNetRudpSocketTransportConnection::new(options)?;
    transport.connect(Vec::new())?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !transport.connected() && Instant::now() < deadline {
        let _ = transport.receive_once()?;
        transport.poll_resends()?;
    }
    if !transport.connected() {
        bail!("Heimdall private CultNet connection timed out");
    }
    let message_id = uuid::Uuid::new_v4().to_string();
    transport.send_schema_message(&CultNetMessage::OperationRequest {
        message_id: message_id.clone(),
        service_id: PRIVATE_SERVICE.into(),
        operation: operation.into(),
        payload_schema: PRIVATE_ENVELOPE_SCHEMA.into(),
        payload_encoding: "messagepack-base64".into(),
        payload,
        source_runtime_id: Some(runtime_id.into()),
        target_runtime_id: Some(target_runtime_id.into()),
    })?;
    while Instant::now() < deadline {
        if let Some(response) = transport.receive_schema_message_once()? {
            if matches!(&response, CultNetMessage::OperationResponse { message_id: value, .. } if value == &message_id)
            {
                return Ok(response);
            }
        }
        transport.poll_resends()?;
    }
    bail!("Heimdall private command timed out")
}

impl HeimdallBoundaryLocator {
    fn resolve(
        &self,
        runtime_id: &str,
        operation: &str,
    ) -> anyhow::Result<ResolvedHeimdallBoundary> {
        let boundary = match self {
            Self::Odin { endpoint, expected } => {
                let boundary = discover_heimdall_boundary(*endpoint, runtime_id)?;
                if let Some(expected) = expected {
                    require_expected_heimdall_boundary(&boundary, expected)?;
                }
                boundary
            }
            #[cfg(test)]
            Self::Fixed(boundary) => boundary.clone(),
        };
        if !boundary
            .operations
            .iter()
            .any(|candidate| candidate == operation)
        {
            bail!("Odin's Heimdall boundary does not advertise {operation}");
        }
        Ok(boundary)
    }
}

fn require_expected_heimdall_boundary(
    boundary: &ResolvedHeimdallBoundary,
    expected: &HeimdallDependencyBinding,
) -> anyhow::Result<()> {
    if boundary.daemon_id != expected.provider_id || boundary.endpoint != expected.endpoint {
        bail!("discovered Heimdall boundary differs from Expected");
    }
    Ok(())
}

fn discover_heimdall_boundary(
    odin_endpoint: SocketAddr,
    runtime_id: &str,
) -> anyhow::Result<ResolvedHeimdallBoundary> {
    let store_path = std::env::temp_dir().join(format!(
        "ghostlight-heimdall-discovery-{}.cc",
        uuid::Uuid::new_v4()
    ));
    let result = (|| {
        let mut node = CultMesh::create_node(
            &store_path,
            HeimdallDiscoveryDocuments,
            CultMeshNodeOptions {
                runtime_id: format!("{runtime_id}:heimdall-discovery"),
                pull_on_start: false,
            },
        )?;
        let mut options = CultMeshRudpSnapshotOptions::odin(
            odin_endpoint,
            format!("{runtime_id}:heimdall-discovery"),
        );
        options.schema_ids = Some(vec!["heimdall.command_boundary.v1".into()]);
        options.record_keys = Some(vec!["heimdall:command-boundary".into()]);
        let applied = node.pull_rudp_catalog_snapshot(options)?;
        if applied != 1 {
            bail!("Odin did not return exactly one Heimdall command boundary");
        }
        let envelope = node
            .cache()
            .snapshot()
            .into_iter()
            .find(|entry| {
                entry.key == "heimdall:command-boundary"
                    && entry.r#type == "heimdall.command_boundary"
                    && entry.schema_id.as_deref() == Some("heimdall.command_boundary.v1")
            })
            .context("Odin omitted the exact Heimdall command boundary envelope")?;
        validate_heimdall_boundary(rmp_serde::from_slice(&envelope.payload)?)
    })();
    let _ = std::fs::remove_file(&store_path);
    result
}

fn validate_heimdall_boundary(
    boundary: HeimdallCommandBoundaryRecord,
) -> anyhow::Result<ResolvedHeimdallBoundary> {
    if boundary.schema != "heimdall.command_boundary.v1"
        || boundary.boundary_id != "heimdall"
        || boundary.provider_id != "heimdall"
        || boundary.daemon_id.trim().is_empty()
        || boundary.updated_at.trim().is_empty()
    {
        bail!("Odin returned a foreign or malformed Heimdall command boundary");
    }
    if boundary.private_route.exposure != "loopback-only"
        || boundary.private_route.secret_bearing
        || boundary.private_route.authentication != "app-bound HMAC + AES-256-GCM envelope"
    {
        bail!("Odin returned an unsafe Heimdall private route");
    }
    let endpoint_text = boundary
        .private_route
        .endpoint
        .strip_prefix("rudp://")
        .context("Heimdall's discovered private route is not RUDP")?;
    let endpoint: SocketAddr = endpoint_text
        .parse()
        .context("Heimdall's discovered private route is not a socket address")?;
    if !endpoint.ip().is_loopback() {
        bail!("Heimdall's discovered private route is not loopback-only");
    }
    if boundary.commands.is_empty()
        || boundary.commands.iter().any(|command| {
            command.operation.trim().is_empty()
                || command.request_schema.trim().is_empty()
                || command.response_schema.trim().is_empty()
        })
    {
        bail!("Heimdall's discovered command catalog is malformed");
    }
    let operations = boundary
        .commands
        .into_iter()
        .map(|command| command.operation)
        .collect();
    Ok(ResolvedHeimdallBoundary {
        endpoint,
        daemon_id: boundary.daemon_id,
        operations,
    })
}

fn seal_envelope(
    operation: &str,
    content_schema: &str,
    idempotency_key: &str,
    secret: &str,
    payload: &impl Serialize,
) -> anyhow::Result<PrivateEnvelope> {
    let issued = Utc::now();
    let expires = issued + chrono::Duration::seconds(30);
    let mut nonce_bytes = [0_u8; 16];
    let mut iv = [0_u8; 12];
    rand::rng().fill_bytes(&mut nonce_bytes);
    rand::rng().fill_bytes(&mut iv);
    let mut envelope = PrivateEnvelope {
        schema: PRIVATE_ENVELOPE_SCHEMA.into(),
        app_slug: APP_SLUG.into(),
        operation: operation.into(),
        content_schema: content_schema.into(),
        issued_at: issued.to_rfc3339_opts(SecondsFormat::Millis, true),
        expires_at: expires.to_rfc3339_opts(SecondsFormat::Millis, true),
        nonce: URL_SAFE_NO_PAD.encode(nonce_bytes),
        idempotency_key: idempotency_key.into(),
        iv: URL_SAFE_NO_PAD.encode(iv),
        ciphertext: String::new(),
        auth_tag: String::new(),
        signature: String::new(),
    };
    let key = Sha256::digest(
        [
            b"heimdall.private-command.v1\0".as_slice(),
            secret.as_bytes(),
        ]
        .concat(),
    );
    let ciphertext_and_tag = Aes256Gcm::new_from_slice(&key)?
        .encrypt(
            (&iv).into(),
            Payload {
                msg: &rmp_serde::to_vec_named(payload)?,
                aad: envelope.aad().as_bytes(),
            },
        )
        .map_err(|_| anyhow::anyhow!("failed to encrypt Heimdall private command"))?;
    let split = ciphertext_and_tag
        .len()
        .checked_sub(16)
        .context("AES-GCM output omitted its tag")?;
    envelope.ciphertext = URL_SAFE_NO_PAD.encode(&ciphertext_and_tag[..split]);
    envelope.auth_tag = URL_SAFE_NO_PAD.encode(&ciphertext_and_tag[split..]);
    envelope.signature = sign(&envelope, secret)?;
    Ok(envelope)
}

fn open_envelope<T: DeserializeOwned>(
    envelope: &PrivateEnvelope,
    secret: &str,
) -> anyhow::Result<T> {
    if envelope.schema != PRIVATE_ENVELOPE_SCHEMA {
        bail!("unsupported Heimdall private envelope");
    }
    let now = Utc::now();
    let issued: DateTime<Utc> = envelope.issued_at.parse()?;
    let expires: DateTime<Utc> = envelope.expires_at.parse()?;
    if issued > now + chrono::Duration::seconds(30)
        || expires <= now
        || expires <= issued
        || expires - issued > chrono::Duration::seconds(120)
    {
        bail!("Heimdall private response is outside its accepted clock window");
    }
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes())?;
    mac.update(envelope.authenticated_fields().as_bytes());
    mac.verify_slice(&URL_SAFE_NO_PAD.decode(&envelope.signature)?)
        .map_err(|_| anyhow::anyhow!("Heimdall private response signature is invalid"))?;
    let key = Sha256::digest(
        [
            b"heimdall.private-command.v1\0".as_slice(),
            secret.as_bytes(),
        ]
        .concat(),
    );
    let iv = URL_SAFE_NO_PAD.decode(&envelope.iv)?;
    let mut ciphertext = URL_SAFE_NO_PAD.decode(&envelope.ciphertext)?;
    ciphertext.extend(URL_SAFE_NO_PAD.decode(&envelope.auth_tag)?);
    let plaintext = Aes256Gcm::new_from_slice(&key)?
        .decrypt(
            iv.as_slice().into(),
            Payload {
                msg: &ciphertext,
                aad: envelope.aad().as_bytes(),
            },
        )
        .map_err(|_| anyhow::anyhow!("failed to decrypt Heimdall private response"))?;
    Ok(rmp_serde::from_slice(&plaintext)?)
}

fn sign(envelope: &PrivateEnvelope, secret: &str) -> anyhow::Result<String> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes())?;
    mac.update(envelope.authenticated_fields().as_bytes());
    Ok(URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

impl PrivateEnvelope {
    fn aad(&self) -> String {
        [
            self.schema.as_str(),
            self.app_slug.as_str(),
            self.operation.as_str(),
            self.content_schema.as_str(),
            self.issued_at.as_str(),
            self.expires_at.as_str(),
            self.nonce.as_str(),
            self.idempotency_key.as_str(),
        ]
        .join("\n")
    }

    fn authenticated_fields(&self) -> String {
        [
            self.aad(),
            self.iv.clone(),
            self.ciphertext.clone(),
            self.auth_tag.clone(),
        ]
        .join("\n")
    }
}

fn required_env(name: &str) -> anyhow::Result<String> {
    let value = std::env::var(name).with_context(|| format!("{name} is required"))?;
    let value = value.trim();
    if value.is_empty() {
        bail!("{name} must not be empty");
    }
    Ok(value.to_owned())
}

/// A local stand-in for Heimdall's issuer: it serves the key set (or a 5xx)
/// on a loopback port and counts the requests it receives. The key is the
/// RFC 8037 appendix A.1 Ed25519 test key.
#[cfg(test)]
pub(crate) mod test_issuer {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    pub(crate) const KID: &str = "k1";
    const PRIVATE_D: &str = "nWGxne_9WmC6hEr0kuwsxERJxWl7MmkZcDusAxyuf2A";
    const PUBLIC_X: &str = "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo";

    #[derive(Clone, Copy)]
    pub(crate) enum Answer {
        KeySet,
        ServerError,
    }

    pub(crate) struct Issuer {
        pub(crate) url: String,
        fetches: Arc<AtomicUsize>,
    }

    impl Issuer {
        pub(crate) async fn start(answer: Answer) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let fetches = Arc::new(AtomicUsize::new(0));
            let counted = fetches.clone();
            let key_set = serde_json::json!({
                "keys": [{"kty": "OKP", "crv": "Ed25519", "kid": KID, "x": PUBLIC_X}]
            })
            .to_string();
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let mut request = Vec::new();
                    let mut chunk = [0_u8; 1024];
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(read) => request.extend_from_slice(&chunk[..read]),
                        }
                    }
                    counted.fetch_add(1, Ordering::SeqCst);
                    let (status, body) = match answer {
                        Answer::KeySet => ("200 OK", key_set.as_str()),
                        Answer::ServerError => ("503 Service Unavailable", ""),
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
            });
            Self { url, fetches }
        }

        pub(crate) fn fetches(&self) -> usize {
            self.fetches.load(Ordering::SeqCst)
        }

        /// The URL of a loopback port nothing listens on.
        pub(crate) fn closed_url() -> String {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        }
    }

    /// An access token Heimdall's key signs for `issuer`, with the claims
    /// `verify_access` demands.
    pub(crate) fn signed_token(issuer: &str) -> String {
        let mut der = vec![
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        der.extend(URL_SAFE_NO_PAD.decode(PRIVATE_D).unwrap());
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            STANDARD.encode(der)
        );
        let mut header = jsonwebtoken::Header::new(Algorithm::EdDSA);
        header.kid = Some(KID.into());
        let claims = serde_json::json!({
            "iss": issuer, "aud": APP_SLUG, "sub": "account-1", "sid": "session-1",
            "exp": Utc::now().timestamp() + 300, "typ": "heimdall_access",
            "account_id": "account-1", "access_revision": 1,
            "capabilities": ["app_access"], "app": {"slug": APP_SLUG},
        });
        jsonwebtoken::encode(
            &header,
            &claims,
            &jsonwebtoken::EncodingKey::from_ed_pem(pem.as_bytes()).unwrap(),
        )
        .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::test_issuer::{Answer, Issuer, signed_token};

    #[tokio::test]
    async fn a_key_fetch_failure_is_typed_unavailable_and_names_no_url() {
        let closed = Issuer::closed_url();
        let failing = Issuer::start(Answer::ServerError).await;
        for (base, class) in [
            (closed, "could not connect"),
            (failing.url.clone(), "returned an error status"),
        ] {
            let canary = format!("{base}/canary-q7x1");
            let client = HeimdallClient::fixture().with_issuer(canary.clone());
            let error = client
                .verify_access(&signed_token(&canary))
                .await
                .unwrap_err();
            assert!(error.downcast_ref::<VerificationUnavailable>().is_some(), "{error:#}");
            for text in [format!("{error}"), format!("{error:#}"), format!("{error:?}")] {
                assert!(text.contains("signing keys unavailable"), "{text}");
                assert!(text.contains(class), "{text}");
                for leaked in [canary.as_str(), base.as_str(), "canary-q7x1", "127.0.0.1"] {
                    assert!(!text.contains(leaked), "{leaked} leaked into {text}");
                }
            }
        }
    }

    #[tokio::test]
    async fn the_key_set_is_fetched_once_within_its_ttl_and_again_after_it() {
        let issuer = Issuer::start(Answer::KeySet).await;
        let client = HeimdallClient::fixture().with_issuer(issuer.url.clone());
        let token = signed_token(&issuer.url);
        client.verify_access(&token).await.unwrap();
        assert_eq!(issuer.fetches(), 1);
        client.verify_access(&token).await.unwrap();
        assert_eq!(issuer.fetches(), 1, "a second verify within the ttl reads the cache");
        let age = |seconds: u64| {
            client.jwks.lock().unwrap().fetched.as_mut().unwrap().0 =
                Instant::now().checked_sub(Duration::from_secs(seconds)).unwrap();
        };
        age(299);
        client.verify_access(&token).await.unwrap();
        assert_eq!(issuer.fetches(), 1, "299 s old is still fresh");
        age(301);
        client.verify_access(&token).await.unwrap();
        assert_eq!(issuer.fetches(), 2, "301 s old is fetched again");
        client.verify_access(&token).await.unwrap();
        assert_eq!(issuer.fetches(), 2, "and the new fetch is cached");
    }

    #[tokio::test]
    async fn a_token_signed_under_any_other_algorithm_is_refused_before_any_key_fetch() {
        let issuer = Issuer::start(Answer::KeySet).await;
        let client = HeimdallClient::fixture().with_issuer(issuer.url.clone());
        let part = |text: &str| URL_SAFE_NO_PAD.encode(text);
        for alg in [
            "none", "HS256", "HS384", "HS512", "RS256", "RS384", "PS256", "ES256", "ES384",
        ] {
            let token = format!(
                "{}.{}.{}",
                part(&format!(r#"{{"alg":"{alg}","typ":"JWT","kid":"k1"}}"#)),
                part(r#"{"sub":"account-1"}"#),
                URL_SAFE_NO_PAD.encode([0xAB_u8; 32]),
            );
            let error = client.verify_access(&token).await.unwrap_err();
            assert!(error.downcast_ref::<VerificationUnavailable>().is_none(), "{alg}");
            if alg != "none" {
                assert!(
                    error.to_string().contains("unsupported signing algorithm"),
                    "{alg}: {error:#}"
                );
            }
            assert_eq!(issuer.fetches(), 0, "{alg} reached the key fetch");
        }
    }

    fn boundary(endpoint: &str) -> HeimdallCommandBoundaryRecord {
        HeimdallCommandBoundaryRecord {
            schema: "heimdall.command_boundary.v1".into(),
            boundary_id: "heimdall".into(),
            daemon_id: "yggdrasil-heimdall".into(),
            provider_id: "heimdall".into(),
            updated_at: "2026-08-22T12:00:00.000Z".into(),
            commands: vec![HeimdallBoundaryCommand {
                operation: "heimdall.auth.begin".into(),
                request_schema: "heimdall.private_command_envelope.v1".into(),
                response_schema: "heimdall.auth_begin_receipt.v1".into(),
            }],
            private_route: HeimdallPrivateRoute {
                endpoint: endpoint.into(),
                exposure: "loopback-only".into(),
                authentication: "app-bound HMAC + AES-256-GCM envelope".into(),
                secret_bearing: false,
            },
        }
    }

    fn key_set(kid: &str) -> JwkSet {
        serde_json::from_value(serde_json::json!({
            "keys": [{"kty": "OKP", "crv": "Ed25519", "kid": kid,
                      "x": "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"}]
        }))
        .unwrap()
    }

    #[test]
    fn a_cached_key_set_serves_until_its_ttl_and_misses_an_unpublished_kid() {
        let start = Instant::now();
        let mut cache = JwksCache::default();
        assert!(cache.key("k1", start).is_none(), "an empty cache has no key");
        cache.store(key_set("k1"), start);
        assert!(cache.key("k1", start + Duration::from_secs(299)).is_some());
        assert!(cache.key("k2", start).is_none(), "a rotated-in kid refetches");
        assert!(cache.key("k1", start + JWKS_TTL).is_none(), "stale at the ttl");
    }

    #[test]
    fn a_denied_status_is_the_typed_denial_and_any_other_status_passes() {
        let diagnostics = vec!["Idempotency key was reused".to_owned()];
        let denial = refuse_denied("denied", &diagnostics).unwrap_err();
        assert!(denial.downcast_ref::<HeimdallDenied>().is_some());
        assert!(denial.to_string().contains("Idempotency key was reused"));
        refuse_denied("accepted", &diagnostics).unwrap();
    }

    #[test]
    fn private_responses_are_bound_to_the_exact_app_and_request() {
        let secret = "fixture-shared-secret";
        let operation = "heimdall.auth.begin";
        let content_schema = "heimdall.auth_begin_receipt.v1";
        let exact = seal_envelope(operation, content_schema, "request-a", secret, &"receipt")
            .expect("fixture response should seal");
        validate_private_response_binding(&exact, operation, content_schema, "request-a")
            .expect("exact response binding should be accepted");

        let replayed_other_request =
            seal_envelope(operation, content_schema, "request-b", secret, &"receipt")
                .expect("other request should seal validly");
        assert!(
            validate_private_response_binding(
                &replayed_other_request,
                operation,
                content_schema,
                "request-a",
            )
            .unwrap_err()
            .to_string()
            .contains("another request")
        );

        let mut other_app = exact;
        other_app.app_slug = "another-app".into();
        other_app.signature = sign(&other_app, secret).expect("other app response should sign");
        assert!(
            validate_private_response_binding(&other_app, operation, content_schema, "request-a",)
                .unwrap_err()
                .to_string()
                .contains("another app")
        );
    }

    #[test]
    fn reads_heimdalls_published_documents_with_fields_dungeon_does_not_use() {
        // Shapes as Heimdall emits them: buildCommandBoundary in
        // Heimdall/src/verse-state.ts and the receipts in
        // Heimdall/src/private-command-plane.ts.
        let boundary = rmp_serde::to_vec_named(&serde_json::json!({
            "schema": "heimdall.command_boundary.v1",
            "boundaryId": "heimdall",
            "daemonId": "yggdrasil-heimdall",
            "providerId": "heimdall",
            "updatedAt": "2026-09-23T12:00:00.000Z",
            "owner": "Heimdall auth runtime",
            "lifecycleAuthority": "idunn.yggdrasil-source-app.deploy",
            "healthPublication": {"contract": "x", "transport": "cultcache-store"},
            "commands": [{
                "operation": "heimdall.auth.begin",
                "requestSchema": "heimdall.private_command_envelope.v1",
                "responseSchema": "heimdall.auth_begin_receipt.v1"
            }],
            "privateRoute": {
                "endpoint": "rudp://127.0.0.1:4101",
                "exposure": "loopback-only",
                "authentication": "app-bound HMAC + AES-256-GCM envelope",
                "secretBearing": false
            },
            "forbiddenWriters": ["Odin and Idunn may observe Heimdall boundary state"],
            "compatibility": {"httpHealth": "/healthz"}
        }))
        .unwrap();
        let boundary: HeimdallCommandBoundaryRecord = rmp_serde::from_slice(&boundary)
            .expect("Heimdall's published boundary should decode");
        validate_heimdall_boundary(boundary).expect("Heimdall's published boundary should resolve");

        let begin: AuthBeginReceipt = serde_json::from_value(serde_json::json!({
            "schema": "heimdall.auth_begin_receipt.v1",
            "status": "pending",
            "handle": "h",
            "expiresAt": "2026-09-23T12:10:00.000Z",
            "navigation": {"url": "https://discord.com/x", "allowedOrigins": ["https://discord.com"]}
        }))
        .expect("Heimdall's begin receipt should decode");
        assert_eq!(begin.status, "pending");
        let completion: AuthCompletionReceipt = serde_json::from_value(serde_json::json!({
            "schema": "heimdall.auth_completion_receipt.v1",
            "status": "pending",
            "handle": "h"
        }))
        .expect("Heimdall's completion receipt should decode");
        assert_eq!(completion.status, "pending");
        let logout: AuthLogoutReceipt = serde_json::from_value(serde_json::json!({
            "schema": "heimdall.auth_logout_receipt.v1",
            "status": "revoked",
            "sessionId": "s",
            "accessRevision": 2,
            "revokedAt": "2026-09-23T12:20:00.000Z"
        }))
        .expect("Heimdall's logout receipt should decode");
        assert_eq!(logout.access_revision, 2);
    }

    #[test]
    fn accepts_only_the_discovered_loopback_private_boundary() {
        let resolved = validate_heimdall_boundary(boundary("rudp://127.0.0.1:4101"))
            .expect("canonical boundary should resolve");
        assert_eq!(resolved.endpoint, "127.0.0.1:4101".parse().unwrap());
        assert_eq!(resolved.daemon_id, "yggdrasil-heimdall");
        assert_eq!(resolved.operations, vec!["heimdall.auth.begin"]);
        let expected = HeimdallDependencyBinding {
            provider_id: "yggdrasil-heimdall".into(),
            endpoint: "127.0.0.1:4101".parse().unwrap(),
        };
        require_expected_heimdall_boundary(&resolved, &expected)
            .expect("exact Expected Heimdall should match discovery");
        let substitute = HeimdallDependencyBinding {
            provider_id: "another-heimdall".into(),
            endpoint: expected.endpoint,
        };
        assert!(require_expected_heimdall_boundary(&resolved, &substitute).is_err());
    }

    #[test]
    fn rejects_non_loopback_or_secret_bearing_routes() {
        assert!(
            validate_heimdall_boundary(boundary("rudp://10.77.0.2:4101"))
                .unwrap_err()
                .to_string()
                .contains("not loopback-only")
        );
        let mut secret_bearing = boundary("rudp://127.0.0.1:4101");
        secret_bearing.private_route.secret_bearing = true;
        assert!(
            validate_heimdall_boundary(secret_bearing)
                .unwrap_err()
                .to_string()
                .contains("unsafe")
        );
    }

    #[test]
    fn refuses_operations_not_advertised_by_odin() {
        let locator = HeimdallBoundaryLocator::Fixed(
            validate_heimdall_boundary(boundary("rudp://127.0.0.1:4101")).unwrap(),
        );
        assert!(
            locator
                .resolve("ghostlight-test", "heimdall.auth.logout")
                .unwrap_err()
                .to_string()
                .contains("does not advertise")
        );
    }

    #[test]
    fn refresh_binding_uses_signed_claim_and_exact_session_without_account_summary() {
        let claims = AccessClaims {
            iss: "https://heimdall.invalid".into(),
            aud: APP_SLUG.into(),
            sub: "account-1".into(),
            sid: "session-1".into(),
            exp: 1,
            typ: "heimdall_access".into(),
            account_id: "account-1".into(),
            access_revision: 4,
            capabilities: vec!["app_access".into()],
            app: AppClaim {
                slug: APP_SLUG.into(),
            },
        };
        let receipt = AuthCompletionReceipt {
            status: "authenticated".into(),
            handle: None,
            error: None,
            account: None,
            session: Some(HeimdallSession {
                account_id: "account-1".into(),
                session_id: "session-1".into(),
                app_slug: APP_SLUG.into(),
                access_revision: 4,
                expires_at: "2026-09-22T00:00:00Z".into(),
            }),
            access_token: Some("private".into()),
            refresh_token: Some("private".into()),
            refresh: Some(RefreshSummary {
                expires_at: "2026-09-22T00:00:00Z".into(),
            }),
            shared_capabilities: vec!["app_access".into()],
        };

        verify_claim_binding(&receipt, &claims, false).unwrap();
        assert!(
            verify_claim_binding(&receipt, &claims, true)
                .unwrap_err()
                .to_string()
                .contains("omitted the account")
        );
    }

    /// The shape Heimdall's `issueAccessClaim` returns: the access claim
    /// expires first; session and refresh share the longer record expiry.
    fn issued_completion(session_expiry: &str, refresh_expiry: &str) -> AuthCompletionReceipt {
        AuthCompletionReceipt {
            status: "authenticated".into(),
            handle: None,
            error: None,
            account: None,
            session: Some(HeimdallSession {
                account_id: "account-1".into(),
                session_id: "session-1".into(),
                app_slug: APP_SLUG.into(),
                access_revision: 1,
                expires_at: session_expiry.into(),
            }),
            access_token: Some("private".into()),
            refresh_token: Some("refresh".into()),
            refresh: Some(RefreshSummary {
                expires_at: refresh_expiry.into(),
            }),
            shared_capabilities: vec!["app_access".into()],
        }
    }

    fn access_claims(exp: u64) -> AccessClaims {
        AccessClaims {
            iss: "https://heimdall.invalid".into(),
            aud: APP_SLUG.into(),
            sub: "account-1".into(),
            sid: "session-1".into(),
            exp,
            typ: "heimdall_access".into(),
            account_id: "account-1".into(),
            access_revision: 1,
            capabilities: vec!["app_access".into()],
            app: AppClaim {
                slug: APP_SLUG.into(),
            },
        }
    }

    #[test]
    fn a_session_as_heimdall_issues_it_is_admitted() {
        // Access expires at 2026-09-23T20:00:00Z; the session record and its
        // refresh token last thirty days.
        let access_exp = 1_790_193_600;
        let material = verified_session_material(
            issued_completion("2026-10-23T20:00:00.000Z", "2026-10-23T20:00:00.000Z"),
            access_claims(access_exp),
        )
        .expect("Heimdall's issued session should be admitted");
        assert_eq!(material.access_expires_at.timestamp(), access_exp as i64);
        assert!(material.refresh_expires_at > material.access_expires_at);

        assert!(
            verified_session_material(
                issued_completion("2026-10-22T20:00:00.000Z", "2026-10-23T20:00:00.000Z"),
                access_claims(access_exp),
            )
            .err()
            .expect("Heimdall shape should be refused")
            .to_string()
            .contains("disagrees with its refresh expiry")
        );
        assert!(
            verified_session_material(
                issued_completion("2026-09-23T19:00:00.000Z", "2026-09-23T19:00:00.000Z"),
                access_claims(access_exp),
            )
            .err()
            .expect("Heimdall shape should be refused")
            .to_string()
            .contains("does not outlive access")
        );
    }
}

#[cfg(test)]
mod provider_tests {
    use super::*;

    #[test]
    fn the_discord_role_policy_rides_the_discord_begin_alone() {
        let client = HeimdallClient::fixture();
        let discord = serde_json::to_value(client.begin_command(AuthProvider::Discord)).unwrap();
        assert_eq!(
            discord,
            serde_json::json!({
                "provider": "discord",
                "mode": "sign_in",
                "returnTo": "https://ghostlight.invalid/",
                "entitlementPolicy": {
                    "kind": "discord_role_access",
                    "guildId": "guild-kltst",
                    "allowedRoleIds": ["role-kltst"],
                },
            })
        );
        for (provider, name) in [(AuthProvider::Google, "google"), (AuthProvider::Twitch, "twitch")] {
            let command = serde_json::to_value(client.begin_command(provider)).unwrap();
            assert_eq!(
                command,
                serde_json::json!({
                    "provider": name,
                    "mode": "sign_in",
                    "returnTo": "https://ghostlight.invalid/",
                }),
                "the Discord role gate must not gate {name}"
            );
        }
    }

    #[test]
    fn the_offered_set_is_the_configured_set() {
        let mut client = HeimdallClient::fixture();
        client.providers = vec![AuthProvider::Discord, AuthProvider::Google];
        assert_eq!(client.offered("google"), Some(AuthProvider::Google));
        assert_eq!(client.offered("discord"), Some(AuthProvider::Discord));
        assert_eq!(client.offered("twitch"), None);
        assert_eq!(client.offered("Google"), None);
        assert_eq!(client.offered("patreon"), None);
    }

    #[test]
    fn the_provider_list_names_only_known_providers_and_at_least_one() {
        assert_eq!(
            AuthProvider::set_from("google, discord,google").unwrap(),
            vec![AuthProvider::Google, AuthProvider::Discord]
        );
        assert_eq!(AuthProvider::set_from("twitch").unwrap(), vec![AuthProvider::Twitch]);
        for bad in ["", " , ", "github", "discord,patreon"] {
            assert!(AuthProvider::set_from(bad).is_err(), "{bad:?}");
        }
        for provider in [AuthProvider::Google, AuthProvider::Discord, AuthProvider::Twitch] {
            assert_eq!(AuthProvider::parse(provider.as_str()), Some(provider));
        }
    }
}
