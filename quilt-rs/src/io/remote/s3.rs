use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::Path;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use aws_config::BehaviorVersion;
use aws_credential_types::Credentials;
use aws_credential_types::provider::ProvideCredentials;
use aws_credential_types::provider::error::CredentialsError;
use aws_credential_types::provider::future;
use aws_sdk_s3::error::ProvideErrorMetadata;
use aws_sdk_s3::error::SdkError;
use aws_sdk_s3::primitives::ByteStream;
use aws_types::region::Region;
use tokio::sync::Mutex as AsyncMutex;
use tracing::debug;
use tracing::info;
use tracing::trace;
use tracing::warn;

use crate::Error;
use crate::Res;
use crate::auth;
use crate::auth::OAuthParams;
use crate::auth::RoleInfo;
use crate::error::LoginError;
use crate::error::RemoteCatalogError;
use crate::error::S3Error;
use crate::error::S3ErrorKind;
use crate::io::remote::HostChecksums;
use crate::io::remote::HostConfig;
use crate::io::remote::HttpClient;
use crate::io::remote::PublishedRevision;
use crate::io::remote::Remote;
use crate::io::remote::describe_sdk_error;
use crate::io::remote::host::fetch_host_config;
use crate::io::remote::object::multipart_upload_and_sha256_chunksum;
use crate::io::remote::object::put_and_request_checksum;
use crate::io::remote::recover_absent_session;
use crate::io::storage::LocalStorage;
use crate::io::storage::auth::OAuthClient;
use crate::object_hash::ObjectHash;
use crate::paths::DomainPaths;
use quilt_uri::Host;
use quilt_uri::Namespace;
use quilt_uri::S3Uri;

use crate::io::manifest::bytestream_to_string;
use crate::io::remote::ConditionalPut;
use crate::io::remote::RemoteObjectStream;
use crate::io::remote::WriteCondition;
use quilt_uri::Tag;
use quilt_uri::is_top_hash;
use quilt_uri::paths::TAGS_PREFIX;
use quilt_uri::paths::get_manifest_key;
use quilt_uri::paths::tag_key;

mod response_timeout;

/// The folders directly under `prefix`, each as a prefix ending in `/`,
/// listed page by page.
async fn folders_under(
    client: &aws_sdk_s3::Client,
    host: Option<&Host>,
    bucket: &str,
    prefix: &str,
) -> Res<Vec<String>> {
    let mut pages = client
        .list_objects_v2()
        .bucket(bucket)
        .prefix(prefix)
        .delimiter("/")
        .into_paginator()
        .send();
    let mut folders = Vec::new();
    while let Some(page) = pages.next().await {
        let page =
            page.map_err(|err| s3_error_or_session_loss(err, host, S3ErrorKind::ListObjects))?;
        folders.extend(
            page.common_prefixes()
                .iter()
                .filter_map(|folder| folder.prefix())
                .map(str::to_string),
        );
    }
    Ok(folders)
}

/// A key under `prefix` names a revision when it is a timestamp: not
/// `latest`, which only names one of them, as the registry lists them.
fn is_revision_pointer(key: &str, prefix: &str) -> bool {
    key.strip_prefix(prefix)
        .is_some_and(|name| matches!(name.parse(), Ok(Tag::Timestamp(_))))
}

/// The time a revision pointer under `prefix` is named for.
pub(crate) fn pointer_time(key: &str, prefix: &str) -> Option<jiff::Timestamp> {
    match key.strip_prefix(prefix)?.parse() {
        Ok(Tag::Timestamp(seconds)) => jiff::Timestamp::from_second(seconds.0).ok(),
        _ => None,
    }
}

/// S3's HEAD-bucket endpoint returns `x-amz-bucket-region` for any bucket
/// that exists and is addressable, regardless of permissions. A missing
/// header means the bucket name didn't resolve — typo, malformed name,
/// or the bucket genuinely doesn't exist. We surface a single domain
/// error instead of the raw HTTP artifact, since from the caller's
/// perspective the distinction doesn't matter: the bucket is unusable.
async fn find_bucket_region(client: &impl HttpClient, bucket: &str) -> Res<String> {
    let headers = client
        .head(&format!("https://s3.amazonaws.com/{bucket}"))
        .await?;
    let region = headers
        .get("x-amz-bucket-region")
        .ok_or_else(|| RemoteCatalogError::BucketUnreachable(bucket.to_string()))?;
    Ok(region.to_str()?.into())
}

/// Error codes for keys AWS refused: unknown, expired or not matching their
/// secret. Read off S3's answer, and off STS's inside a credential provider.
const CREDENTIAL_REJECTED: [&str; 5] = [
    "InvalidAccessKeyId",
    "ExpiredToken",
    "InvalidToken",
    "InvalidClientTokenId",
    "SignatureDoesNotMatch",
];

/// Map an AWS error onto a typed kind.
///
/// The codes that must NOT read as a role denial are named first, because the
/// arm below them treats any remaining 403 as one. `ExpiredToken` and
/// `InvalidAccessKeyId` are 403 too and call for a credential re-vend, not a
/// role switch, so their arm has to win.
///
/// After those, a 403 is a refusal whatever it called itself. `AccessDenied`
/// is the common shape but not the only one — `KMS.AccessDeniedException` for
/// an object encrypted under a key the role cannot use, `AllAccessDisabled`
/// for an account-level block — and a bodyless 403 names nothing at all
/// (`HeadObject`: a HEAD response carries no payload, so S3 has nowhere to put
/// the `<Code>AccessDenied</Code>` document every other operation returns).
/// Keying on the code alone left every one of those untyped, and an untyped
/// denial reaches the user as "sign in again", whose re-vend hands back the
/// same denied role — the unrecoverable loop `RoleDenied` exists to prevent
/// (`commands/package_list.rs`, `commands/main_page.rs`).
///
/// The trade this makes: a 403 that is not really about access — a badly
/// skewed clock answers `RequestTimeTooSkewed` — is now named as a denial
/// rather than as a generic failure. Both are wrong about the cause; only one
/// of them sends the user round the re-login loop.
///
/// Only a denial, a credential failure or a missing object changes the kind.
/// Everything else is handed to `fallback`, so a call site keeps the
/// operation-specific kind it would have produced anyway — a failed put stays
/// [`S3ErrorKind::PutObject`] rather than collapsing into an undiagnosable
/// [`S3ErrorKind::Raw`].
pub(super) fn classify_s3_error(
    code: Option<&str>,
    status: Option<u16>,
    described: &str,
    fallback: fn(String) -> S3ErrorKind,
) -> S3ErrorKind {
    match code {
        Some(code) if CREDENTIAL_REJECTED.contains(&code) => {
            S3ErrorKind::InvalidCredentials(described.to_string())
        }
        // Only codes meaning a missing *object* belong here. `push` reads
        // `is_not_found` on a package's `latest` tag as "no revisions yet, so
        // this is a first push" (flow/push.rs), so a code that means a missing
        // bucket would send it to write into one that does not exist.
        Some("NoSuchKey" | "NotFound") => S3ErrorKind::NotFound(described.to_string()),
        Some("AccessDenied") => S3ErrorKind::AccessDenied(described.to_string()),
        _ if status == Some(403) => S3ErrorKind::AccessDenied(described.to_string()),
        _ => fallback(described.to_string()),
    }
}

/// Our error for a failed AWS call: a refused vend re-raised as `NoSession`
/// (see [`recover_absent_session`]), anything else classified as S3 trouble.
/// The wrap chain goes to the log, not the message.
///
/// Every vending path uses this — unlike a denial, a missing session means the
/// same thing on all of them.
pub(super) fn s3_error_or_session_loss<E>(
    err: SdkError<E>,
    host: Option<&Host>,
    fallback: fn(String) -> S3ErrorKind,
) -> Error
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    if let Some(login) = recover_absent_session(&err) {
        warn!(
            host = ?host,
            "❌ Signed out — the credential provider refused: {}",
            describe_sdk_error(err)
        );
        return login;
    }
    if host.is_none() && ambient_credentials_failed(&err) {
        warn!(
            "❌ The AWS credentials on this computer are not usable: {}",
            describe_sdk_error(err)
        );
        return Error::Login(LoginError::NoSession(None));
    }
    Error::S3(S3Error {
        host: host.cloned(),
        kind: classify_sdk_error(err, fallback),
    })
}

/// What `aws-config` says when an SSO profile with an `sso-session` has no
/// cached token, or one that expired and cannot be refreshed: `aws sso login`
/// is the remedy.
const SSO_TOKEN_UNUSABLE: [&str; 2] = [
    "failed to load the cached SSO token",
    "the SSO token has expired",
];

/// The SDK's default chain (`~/.aws`, env vars, SSO, instance metadata)
/// found no credentials, or a profile it cannot use. Not a provider that timed
/// out or failed, such as SSO or assume-role offline: that may work next time.
/// The SDK wraps it as a dispatch failure, so, like [`recover_absent_session`],
/// this walks `source()`.
fn ambient_credentials_failed(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(err);
    let mut loading_credentials = false;
    while let Some(e) = current {
        // Not the first `CredentialsError` alone: a role profile whose source
        // has no credentials wraps "not loaded" in a provider error.
        if matches!(
            e.downcast_ref::<CredentialsError>(),
            Some(
                CredentialsError::CredentialsNotLoaded(_)
                    | CredentialsError::InvalidConfiguration(_)
            )
        ) {
            return true;
        }
        // An SSO profile with no usable sign-in. The SDK's error types for it
        // are private, so its words are matched; a test pins them.
        let words = e.to_string();
        if SSO_TOKEN_UNUSABLE.iter().any(|w| words.contains(w)) {
            return true;
        }
        loading_credentials |= e.is::<CredentialsError>();
        // While loading credentials: a file that is not there (a legacy SSO
        // profile's cached token), the SSO portal refusing the sign-in, or STS
        // refusing an assume-role profile's source keys.
        if loading_credentials
            && (e
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
                || words.contains("UnauthorizedException")
                || CREDENTIAL_REJECTED.iter().any(|code| words.contains(code)))
        {
            return true;
        }
        current = e.source();
    }
    false
}

/// Classify an `SdkError` straight off an AWS call.
///
/// [`describe_sdk_error`] consumes the error, so the code and status have to
/// be lifted out first; doing it here keeps every call site from repeating
/// that ordering constraint (and from getting it wrong).
pub(super) fn classify_sdk_error<E>(
    err: SdkError<E>,
    fallback: fn(String) -> S3ErrorKind,
) -> S3ErrorKind
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    let code = err
        .as_service_error()
        .and_then(ProvideErrorMetadata::code)
        .map(str::to_owned);
    let status = err.raw_response().map(|raw| raw.status().as_u16());
    classify_s3_error(code.as_deref(), status, &describe_sdk_error(err), fallback)
}

async fn get_object_stream(
    client: &aws_sdk_s3::Client,
    s3_uri: &S3Uri,
    host: Option<&Host>,
) -> Res<RemoteObjectStream> {
    let result = client.get_object().bucket(&s3_uri.bucket).key(&s3_uri.key);
    let result = match &s3_uri.version {
        Some(version) => result.version_id(version),
        None => result,
    };

    let result = result.send().await.map_err(|err| match &err {
        SdkError::ServiceError(svc) if svc.err().is_no_such_key() => Error::S3(S3Error {
            host: host.cloned(),
            kind: S3ErrorKind::NotFound(s3_uri.to_string()),
        }),
        // The host separates a deployment session, whose remedy is signing in,
        // from ambient `~/.aws` credentials, whose remedy is `~/.aws` or `aws sso login`. A `None`
        // here is read downstream as the latter.
        _ => s3_error_or_session_loss(err, host, S3ErrorKind::Raw),
    })?;
    let uri_versioned = S3Uri {
        version: result.version_id,
        ..s3_uri.clone()
    };
    Ok(RemoteObjectStream {
        body: result.body,
        uri: uri_versioned,
        etag: result.e_tag,
    })
}

/// Whether a failed conditional write failed on its condition: S3 answers 412
/// when the object no longer matches, `NoSuchKey` when it was deleted, and 409
/// when another conditional write to the same key was in flight. Either way
/// the object is not as the caller last read it, so nothing was written.
fn is_condition_failure<E>(err: &SdkError<E>) -> bool
where
    E: ProvideErrorMetadata,
{
    let code = err.as_service_error().and_then(ProvideErrorMetadata::code);
    let status = err.raw_response().map(|raw| raw.status().as_u16());
    matches!(
        code,
        Some("PreconditionFailed" | "ConditionalRequestConflict" | "NoSuchKey")
    ) || matches!(status, Some(412 | 409))
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CredsRef {
    region: Region,
    host: Option<Host>,
}

/// Adapter that lets the AWS SDK pull fresh credentials from our `Auth`
/// layer on every request, instead of holding a static
/// `aws_credential_types::Credentials` that ages out.
///
/// The SDK wraps this in its own caching layer with TTL and async
/// prefetch, so we just need to return the *current* credentials on
/// each call — `get_credentials_or_refresh` already handles the
/// "token expired → refresh → new STS creds" flow.
///
/// Generic over `HttpClient` so tests can inject a mock; production
/// code instantiates it with [`ReqwestClient`].
#[derive(Clone, Debug)]
struct QuiltCredentialsProvider<H> {
    auth: auth::Auth,
    http: H,
    host: Host,
}

impl<H> ProvideCredentials for QuiltCredentialsProvider<H>
where
    H: HttpClient + Clone + std::fmt::Debug + Send + Sync + 'static,
{
    fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
    where
        Self: 'a,
    {
        future::ProvideCredentials::new(async move {
            let c = self
                .auth
                .get_credentials_or_refresh(&self.http, &self.host)
                .await
                .map_err(CredentialsError::provider_error)?;
            Ok(Credentials::new(
                c.access_key,
                c.secret_key,
                Some(c.token),
                std::time::SystemTime::try_from(c.expires_at).ok(),
                "quilt-registry",
            ))
        })
    }
}

/// Implementation of the `Remote` trait for S3
#[derive(Debug)]
pub struct RemoteS3 {
    auth: auth::Auth,
    http: crate::io::remote::client::ReqwestClient,
    s3: RwLock<HashMap<CredsRef, aws_sdk_s3::Client>>,
    /// One construction lock per credentials key, so concurrent misses build
    /// one client instead of N. Held across the build, which awaits.
    client_locks: RwLock<HashMap<CredsRef, Arc<AsyncMutex<()>>>>,
    /// Bumped by every invalidation, so a builder that started before one
    /// cannot write its pre-invalidation client back.
    client_cache_generation: AtomicU64,
    regions: RwLock<HashMap<String, Region>>,
}

impl RemoteS3 {
    #[must_use]
    pub fn new(paths: DomainPaths, storage: LocalStorage) -> Self {
        RemoteS3 {
            http: crate::io::remote::client::ReqwestClient::new(),
            s3: RwLock::new(HashMap::new()),
            client_locks: RwLock::new(HashMap::new()),
            client_cache_generation: AtomicU64::new(0),
            regions: RwLock::new(HashMap::new()),
            auth: auth::Auth::new(paths, Arc::new(storage)),
        }
    }

    pub async fn login(&self, host: &Host, refresh_token: String) -> Res {
        self.auth.login(&self.http, host, refresh_token).await
    }

    pub async fn login_oauth(&self, host: &Host, params: OAuthParams) -> Res {
        self.auth.login_oauth(&self.http, host, params).await
    }

    pub async fn get_or_register_client(
        &self,
        host: &Host,
        redirect_uri: &str,
    ) -> Res<OAuthClient> {
        self.auth
            .get_or_register_client(&self.http, host, redirect_uri)
            .await
    }

    /// Read the active role and reconcile the credential cache.
    ///
    /// See [`Auth::refresh_roles`] for the flush contract — in particular
    /// that expiring credentials does not invalidate this remote's cached
    /// S3 clients. Callers that hold a client cache must clear it too.
    ///
    /// [`Auth::refresh_roles`]: crate::auth::Auth::refresh_roles
    pub async fn refresh_roles(&self, host: &Host) -> Res<RoleInfo> {
        self.auth.refresh_roles(&self.http, host).await
    }

    /// Make `role_name` the user's primary role.
    ///
    /// The change is server-side and global. Locally this expires the
    /// host's cached credentials, but **not** this remote's cached S3
    /// clients — call [`RemoteS3::clear_client_cache`] for `host`
    /// afterwards or the old role keeps signing until its own expiry.
    pub async fn switch_role(&self, host: &Host, role_name: &str) -> Res<RoleInfo> {
        self.auth.switch_role(&self.http, host, role_name).await
    }

    /// The buckets the active role can read. An optimistic hint: it
    /// over-reports for unmanaged roles and anonymous-access stacks, and
    /// never distinguishes read from write.
    pub async fn readable_buckets(&self, host: &Host) -> Res<Vec<String>> {
        self.auth.readable_buckets(&self.http, host).await
    }

    /// Expire the host's cached STS credentials, keeping the login token.
    ///
    /// **Not sufficient on its own.** An already-built `aws_sdk_s3::Client`
    /// holds its own resolved credentials in the SDK's lazy identity cache,
    /// so the old role keeps signing until they expire (~1h) — call
    /// [`RemoteS3::clear_client_cache`] for the same host afterwards.
    pub async fn expire_credentials(&self, host: &Host) -> Res {
        self.auth.expire_credentials(host).await
    }

    async fn get_region_for_bucket(&self, bucket: &str) -> Res<Region> {
        {
            if let Some(region) = self
                .regions
                .read()
                .map_err(|e| S3Error::new(S3ErrorKind::PoisonLock(e.to_string())))?
                .get(bucket)
            {
                return Ok(region.clone());
            }
        }

        let region = find_bucket_region(&self.http, bucket).await?;

        let mut map = self
            .regions
            .write()
            .map_err(|e| S3Error::new(S3ErrorKind::PoisonLock(e.to_string())))?;
        match map.entry(bucket.to_owned()) {
            Entry::Occupied(entry) => Ok(entry.get().clone()),
            Entry::Vacant(entry) => Ok(entry.insert(Region::new(region)).clone()),
        }
    }

    /// `aws_config::defaults` already applies 3-attempt standard retry
    /// (exponential backoff + jitter) and a 3.1 s connect timeout. On top,
    /// [`response_timeout::s3_client`] fails a call when S3 stays silent for
    /// 60 s after the request is sent. There is no overall operation timeout,
    /// so a slow upload or download that keeps moving is never cut off.
    ///
    /// For the `Some(host)` branch, credential freshness is handled by
    /// [`QuiltCredentialsProvider`] on every S3 request — the cached
    /// client itself holds the provider, not a frozen access key, so
    /// it stays usable across STS rotations.
    async fn get_client_for_region(
        &self,
        host: Option<&Host>,
        region: aws_types::region::Region,
    ) -> Res<aws_sdk_s3::Client> {
        let creds_ref = CredsRef {
            region: region.clone(),
            host: host.cloned(),
        };

        let cached_client = {
            let map = self
                .s3
                .read()
                .map_err(|e| S3Error::new(S3ErrorKind::PoisonLock(e.to_string())))?;
            map.get(&creds_ref).cloned()
        };
        if let Some(client) = cached_client {
            info!("✔️ Using cached S3 client for region {:?}", region);
            return Ok(client);
        }

        // Cache misses for the same principal can arrive together when a package
        // opens. Share one construction lock across every cloned RemoteS3 handle,
        // then recheck the shared cache after waiting.
        let client_lock = {
            let mut locks = self
                .client_locks
                .write()
                .map_err(|e| S3Error::new(S3ErrorKind::PoisonLock(e.to_string())))?;
            locks
                .entry(creds_ref.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        };
        let _client_guard = client_lock.lock().await;
        if let Some(client) = self
            .s3
            .read()
            .map_err(|e| S3Error::new(S3ErrorKind::PoisonLock(e.to_string())))?
            .get(&creds_ref)
            .cloned()
        {
            info!("✔️ Using cached S3 client for region {:?}", region);
            return Ok(client);
        }
        let cache_generation = self.client_cache_generation.load(Ordering::SeqCst);

        // `debug`, and worth reading as a signal rather than noise: a *new* client
        // per fetch means the client cache is not being hit, which is TLS and config
        // work repeated for nothing. The line stays so that stays visible.
        debug!("⏳ Creating new S3 client for region {:?}", region);
        let config = match host {
            None => {
                info!("⏳ No `&catalog=`, so we use credentials in ~/.aws");
                let config = aws_config::defaults(BehaviorVersion::latest())
                    .region(region.clone())
                    .load()
                    .await;

                // Check if we have valid credentials
                if config.credentials_provider().is_none() {
                    return Err(Error::Login(LoginError::NoSession(None)));
                }
                config
            }
            Some(host) => {
                // Smoke-test eagerly so `Login required` surfaces now rather
                // than inside a later S3 call. The provider below handles
                // subsequent refreshes per-request.
                self.auth
                    .get_credentials_or_refresh(&self.http, host)
                    .await?;
                trace!("✔️ Got credentials for host {:?}", host);
                aws_config::defaults(BehaviorVersion::latest())
                    .region(region.clone())
                    .credentials_provider(QuiltCredentialsProvider {
                        auth: self.auth.clone(),
                        http: self.http.clone(),
                        host: host.clone(),
                    })
                    .load()
                    .await
            }
        };
        let client = response_timeout::s3_client(&config);
        // The construction is already announced above; this only says it finished.
        trace!("✔️ created new S3 client for region {:?}", region);

        self.cache_client_if_current(creds_ref, client, cache_generation)
    }

    fn cache_client_if_current(
        &self,
        creds_ref: CredsRef,
        client: aws_sdk_s3::Client,
        cache_generation: u64,
    ) -> Res<aws_sdk_s3::Client> {
        let mut map = self
            .s3
            .write()
            .map_err(|e| S3Error::new(S3ErrorKind::PoisonLock(e.to_string())))?;

        // Invalidation takes this same write lock before advancing the
        // generation. If it ran while the async client was being built, the
        // client may serve its already in-flight caller but must not repopulate
        // the shared cache with pre-invalidation state.
        if self.client_cache_generation.load(Ordering::SeqCst) != cache_generation {
            return Ok(client);
        }

        match map.entry(creds_ref) {
            Entry::Occupied(mut entry) => {
                // Replace existing client with new one
                entry.insert(client.clone());
                Ok(client)
            }
            Entry::Vacant(entry) => Ok(entry.insert(client).clone()),
        }
    }

    /// Drop cached S3 clients so the next request rebuilds them with a
    /// fresh credential provider. Called on logout: a cached client still
    /// holds the STS credentials minted before logout (valid ~1h), so
    /// without this the running app keeps serving reads/writes after the
    /// on-disk auth token is erased.
    ///
    /// `Some(host)` clears only the clients for that catalog host;
    /// `None` (global logout) clears every cached client.
    ///
    /// The `regions` cache is left intact: it is keyed by bucket name and
    /// holds only public HEAD-bucket region lookups — no credentials — so
    /// it never goes stale on logout.
    pub fn clear_client_cache(&self, host: Option<&Host>) {
        match host {
            Some(host) => self.retain_clients(|creds_ref| creds_ref.host.as_ref() != Some(host)),
            None => self.retain_clients(|_| false),
        }
    }

    /// After the AWS credentials on this computer were missing or refused,
    /// drop the clients that use them. A client reads `~/.aws` once and keeps
    /// the keys it was given, so only a new one sees a fixed file.
    ///
    /// A denial with no host counts too: a HEAD has no body, so bad keys there
    /// are a bare 403, and a rebuilt client is cheap.
    fn forget_ambient_clients_on(&self, err: Error) -> Error {
        if err.is_ambient_session_absent() || (err.is_access_denied() && err.s3_host().is_none()) {
            self.retain_clients(|creds_ref| creds_ref.host.is_some());
        }
        err
    }

    fn retain_clients(&self, keep: impl Fn(&CredsRef) -> bool) {
        // On a poisoned lock, recover the guard and clear anyway: dropping
        // stale clients on logout is the safe outcome, never leaving
        // credentials cached.
        let mut map = match self.s3.write() {
            Ok(map) => map,
            Err(poisoned) => poisoned.into_inner(),
        };
        self.client_cache_generation.fetch_add(1, Ordering::SeqCst);
        map.retain(|creds_ref, _| keep(creds_ref));
        // Keep the per-principal construction locks for the lifetime of this
        // shared cache. Removing one during invalidation would let a request
        // already holding the old lock race a later miss holding a newly
        // created lock; the pre-invalidation request could then overwrite the
        // fresh client. The key space is bounded by the hosts and regions used
        // by this RemoteS3 instance.
    }

    /// [`Remote::published_revisions`] with no catalog: the timestamped
    /// pointers under `.quilt/named_packages/<namespace>/`, listed page by
    /// page on this computer's AWS credentials, then each one read. A pointer
    /// gone before it is read is no longer a revision.
    async fn bucket_revisions(&self, bucket: &str, namespace: &Namespace) -> Res<Vec<String>> {
        let listed = self.bucket_revision_history(bucket, namespace).await?;
        Ok(listed.into_iter().map(|revision| revision.hash).collect())
    }

    /// [`RemoteS3::bucket_revisions`], each with the time its pointer is
    /// named for.
    async fn bucket_revision_history(
        &self,
        bucket: &str,
        namespace: &Namespace,
    ) -> Res<Vec<PublishedRevision>> {
        let client = self.get_client_for_bucket(None, bucket).await?;
        let prefix = tag_key(namespace, "");
        let mut pages = client
            .list_objects_v2()
            .bucket(bucket)
            .prefix(&prefix)
            .delimiter("/")
            .into_paginator()
            .send();
        let mut pointers = Vec::new();
        while let Some(page) = pages.next().await {
            let page =
                page.map_err(|err| s3_error_or_session_loss(err, None, S3ErrorKind::ListObjects))?;
            pointers.extend(
                page.contents()
                    .iter()
                    .filter_map(|object| object.key())
                    .filter(|key| is_revision_pointer(key, &prefix))
                    .map(|key| S3Uri {
                        bucket: bucket.to_string(),
                        key: key.to_string(),
                        version: None,
                    }),
            );
        }

        let mut revisions = Vec::new();
        for pointer in pointers {
            match get_object_stream(&client, &pointer, None).await {
                Ok(stream) => revisions.push(PublishedRevision {
                    hash: bytestream_to_string(stream.body).await?,
                    modified: pointer_time(&pointer.key, &prefix),
                    message: None,
                }),
                Err(e) if e.is_not_found() => {}
                Err(e) => return Err(e),
            }
        }
        Ok(revisions)
    }

    /// [`Remote::package_tags`]: each object right under the package's tag
    /// folder, listed page by page, then read.
    async fn package_tags_listed(
        &self,
        host: Option<&Host>,
        bucket: &str,
        namespace: &Namespace,
    ) -> Res<Vec<(String, String)>> {
        let client = self.get_client_for_bucket(host, bucket).await?;
        let prefix = tag_key(namespace, "");
        let mut pages = client
            .list_objects_v2()
            .bucket(bucket)
            .prefix(&prefix)
            .delimiter("/")
            .into_paginator()
            .send();
        let mut names = Vec::new();
        while let Some(page) = pages.next().await {
            let page =
                page.map_err(|err| s3_error_or_session_loss(err, host, S3ErrorKind::ListObjects))?;
            names.extend(
                page.contents()
                    .iter()
                    .filter_map(|object| object.key()?.strip_prefix(&prefix))
                    .filter(|name| !name.is_empty())
                    .map(str::to_string),
            );
        }

        let mut tags = Vec::new();
        for name in names {
            let tag = S3Uri {
                bucket: bucket.to_string(),
                key: format!("{prefix}{name}"),
                version: None,
            };
            match get_object_stream(&client, &tag, host).await {
                Ok(stream) => {
                    let hash = bytestream_to_string(stream.body).await?;
                    tags.push((name, hash.trim().to_string()));
                }
                // Deleted since it was listed.
                Err(e) if e.is_not_found() => {}
                Err(e) => return Err(e),
            }
        }
        Ok(tags)
    }

    /// [`Remote::manifest_hashes_with_prefix`]: the keys under
    /// `.quilt/packages/` that start with `prefix`, listed page by page.
    async fn manifest_hashes_listed(
        &self,
        host: Option<&Host>,
        bucket: &str,
        prefix: &str,
    ) -> Res<Vec<String>> {
        let client = self.get_client_for_bucket(host, bucket).await?;
        let directory = get_manifest_key("");
        let mut pages = client
            .list_objects_v2()
            .bucket(bucket)
            .prefix(format!("{directory}{prefix}"))
            .into_paginator()
            .send();
        let mut hashes = Vec::new();
        while let Some(page) = pages.next().await {
            let page =
                page.map_err(|err| s3_error_or_session_loss(err, host, S3ErrorKind::ListObjects))?;
            hashes.extend(
                page.contents()
                    .iter()
                    .filter_map(|object| object.key())
                    .filter_map(|key| key.strip_prefix(&directory))
                    .filter(|name| is_top_hash(name))
                    .map(str::to_string),
            );
        }
        Ok(hashes)
    }

    /// [`Remote::latest_hashes`]: the owners under `.quilt/named_packages/`,
    /// then each owner's packages, then each package's `latest`, one read
    /// per package. A folder that is no namespace, a package with no
    /// `latest`, and a `latest` that holds no top hash have none.
    async fn latest_hashes_listed(
        &self,
        host: Option<&Host>,
        bucket: &str,
    ) -> Res<Vec<(Namespace, String)>> {
        let client = self.get_client_for_bucket(host, bucket).await?;
        let mut latest = Vec::new();
        for owner in folders_under(&client, host, bucket, TAGS_PREFIX).await? {
            for package in folders_under(&client, host, bucket, &owner).await? {
                let name = package
                    .strip_prefix(TAGS_PREFIX)
                    .and_then(|name| name.strip_suffix('/'))
                    .unwrap_or_default();
                let Ok(namespace) = Namespace::try_from(name) else {
                    debug!("Skipping {package}, which names no package");
                    continue;
                };
                let pointer = S3Uri {
                    bucket: bucket.to_string(),
                    key: tag_key(&namespace, "latest"),
                    version: None,
                };
                let hash = match get_object_stream(&client, &pointer, host).await {
                    Ok(stream) => match bytestream_to_string(stream.body).await {
                        Ok(hash) => hash,
                        Err(Error::Utf8(_)) => String::new(),
                        Err(e) => return Err(e),
                    },
                    Err(e) if e.is_not_found() => continue,
                    Err(e) => return Err(e),
                };
                if is_top_hash(&hash) {
                    latest.push((namespace, hash));
                } else {
                    warn!("Skipping {pointer}, which holds no top hash");
                }
            }
        }
        Ok(latest)
    }

    async fn get_client_for_bucket(
        &self,
        host: Option<&Host>,
        bucket: &str,
    ) -> Res<aws_sdk_s3::Client> {
        let region = self.get_region_for_bucket(bucket).await?.clone();
        self.get_client_for_region(host, region)
            .await
            .map_err(|e| match e {
                Error::Login(LoginError::NoSession(_)) | Error::S3(_) => e,
                _ => Error::S3(S3Error {
                    host: host.cloned(),
                    kind: S3ErrorKind::Client(e.to_string()),
                }),
            })
    }
}

impl Remote for RemoteS3 {
    async fn exists(&self, host: Option<&Host>, s3_uri: &S3Uri) -> Res<bool> {
        debug!(
            "⏳ Checking if object exists - host: {:?}, uri: {}",
            host, s3_uri
        );
        let client = self.get_client_for_bucket(host, &s3_uri.bucket).await?;
        let result = client.head_object().bucket(&s3_uri.bucket).key(&s3_uri.key);
        let result = match &s3_uri.version {
            Some(version) => result.version_id(version),
            None => result,
        };
        match result.send().await {
            Ok(_) => {
                info!("✔️ Object exists at {}", s3_uri);
                Ok(true)
            }
            Err(SdkError::ServiceError(err)) if err.err().is_not_found() => {
                info!("ℹ️ Object does not exist at {}", s3_uri);
                Ok(false)
            }
            // A denial is typed distinctly — this is the push gate's first S3
            // call (`.quilt/workflows/config.yml`), so collapsing it into a
            // generic existence failure is what makes a no-read role's Push
            // read as an unexplained S3 error instead of a role problem.
            // Anything else stays a plain existence failure.
            Err(err) => {
                warn!("❌ Failed to check object existence at {}: {}", s3_uri, err);
                Err(self.forget_ambient_clients_on(s3_error_or_session_loss(
                    err,
                    host,
                    S3ErrorKind::Exists,
                )))
            }
        }
    }

    async fn get_object_stream(
        &self,
        host: Option<&Host>,
        s3_uri: &S3Uri,
    ) -> Res<RemoteObjectStream> {
        debug!(
            "⏳ Getting object stream - host: {:?}, uri: {}",
            host, s3_uri
        );
        let client = self.get_client_for_bucket(host, &s3_uri.bucket).await?;
        match get_object_stream(&client, s3_uri, host)
            .await
            .map_err(|e| self.forget_ambient_clients_on(e))
        {
            Ok(stream) => {
                debug!("✔️ Created stream for object {}", s3_uri);
                Ok(stream)
            }
            Err(e) if e.is_not_found() => {
                info!("ℹ️ Object not found: {}", s3_uri);
                Err(e)
            }
            // Pass the typed denial straight through: re-wrapping it as a
            // generic stream failure would erase the one bit callers branch
            // on — that the active role, not the session, is the problem.
            Err(e) if e.is_access_denied() => {
                warn!("❌ Access denied reading {}: {}", s3_uri, e);
                Err(e)
            }
            // A rejected credential says the session is dead, not that this
            // read failed: autosync raises the login affordance on it rather
            // than backing off. Re-wrapped, it is indistinguishable from a
            // network fault.
            Err(e) if e.is_session_absent() => {
                warn!("❌ Credentials rejected reading {}: {}", s3_uri, e);
                Err(e)
            }
            Err(e) => {
                warn!("❌ Failed to create stream for {}: {}", s3_uri, e);
                Err(Error::S3(S3Error {
                    host: host.cloned(),
                    kind: S3ErrorKind::GetObjectStream(e.to_string()),
                }))
            }
        }
    }

    async fn put_object(
        &self,
        host: Option<&Host>,
        s3_uri: &S3Uri,
        contents: impl Into<ByteStream>,
    ) -> Res {
        self.get_client_for_bucket(host, &s3_uri.bucket)
            .await?
            .put_object()
            .bucket(&s3_uri.bucket)
            .key(&s3_uri.key)
            .body(contents.into())
            .send()
            .await
            // A denial is typed distinctly so the push path can say "this role
            // cannot write here"; anything else stays a plain put failure.
            .map_err(|err| {
                self.forget_ambient_clients_on(s3_error_or_session_loss(
                    err,
                    host,
                    S3ErrorKind::PutObject,
                ))
            })?;

        Ok(())
    }

    async fn put_object_if(
        &self,
        host: Option<&Host>,
        s3_uri: &S3Uri,
        contents: impl Into<ByteStream>,
        condition: &WriteCondition,
    ) -> Res<ConditionalPut> {
        let request = self
            .get_client_for_bucket(host, &s3_uri.bucket)
            .await?
            .put_object()
            .bucket(&s3_uri.bucket)
            .key(&s3_uri.key)
            .body(contents.into());
        let request = match condition {
            WriteCondition::Absent => request.if_none_match("*"),
            WriteCondition::Matches(etag) => request.if_match(etag),
        };
        match request.send().await {
            Ok(_) => Ok(ConditionalPut::Written),
            Err(err) if is_condition_failure(&err) => {
                info!("ℹ️ {s3_uri} changed since it was read; not written");
                Ok(ConditionalPut::Moved)
            }
            Err(err) => Err(self.forget_ambient_clients_on(s3_error_or_session_loss(
                err,
                host,
                S3ErrorKind::PutObject,
            ))),
        }
    }

    async fn resolve_url(&self, host: Option<&Host>, s3_uri: &S3Uri) -> Res<S3Uri> {
        let client = self.get_client_for_bucket(host, &s3_uri.bucket).await?;
        let result = client.head_object().bucket(&s3_uri.bucket).key(&s3_uri.key);
        let result = match &s3_uri.version {
            Some(version) => result.version_id(version),
            None => result,
        };
        match result.send().await {
            Ok(head) => Ok(S3Uri {
                version: head.version_id,
                ..s3_uri.clone()
            }),
            // Same reasoning as [`Remote::exists`]: only a genuine denial
            // changes the kind, everything else stays a resolve failure.
            Err(err) => Err(self.forget_ambient_clients_on(s3_error_or_session_loss(
                err,
                host,
                S3ErrorKind::ResolveUrl,
            ))),
        }
    }

    // NOTE: For 0-byte Chunked uploads, the checksum is sha256(''), NOT sha256(sha256(''))
    //       So we use the S3 checksum directly without hashing it again
    async fn upload_file(
        &self,
        host_config: &HostConfig,
        source_path: impl AsRef<Path>,
        dest_uri: &S3Uri,
        size: u64,
    ) -> Res<(S3Uri, ObjectHash)> {
        let client = self
            .get_client_for_bucket(host_config.host.as_ref(), &dest_uri.bucket)
            .await?;

        if host_config.checksums == HostChecksums::Sha256Chunked && size != 0 {
            multipart_upload_and_sha256_chunksum(
                client,
                source_path,
                dest_uri,
                size,
                host_config.host.as_ref(),
            )
            .await
        } else {
            put_and_request_checksum(client, source_path, dest_uri, host_config).await
        }
        .map_err(|e| self.forget_ambient_clients_on(e))
    }

    async fn host_config(&self, host: Option<&Host>) -> Res<HostConfig> {
        fetch_host_config(&self.http, host).await
    }

    async fn verify_bucket(&self, bucket: &str) -> Res {
        self.get_region_for_bucket(bucket).await?;
        Ok(())
    }

    async fn published_revisions(
        &self,
        host: Option<&Host>,
        bucket: &str,
        namespace: &Namespace,
    ) -> Res<Vec<String>> {
        match host {
            Some(host) => {
                self.auth
                    .package_revisions(&self.http, host, bucket, namespace)
                    .await
            }
            None => self
                .bucket_revisions(bucket, namespace)
                .await
                .map_err(|e| self.forget_ambient_clients_on(e)),
        }
    }

    async fn published_revision_history(
        &self,
        host: Option<&Host>,
        bucket: &str,
        namespace: &Namespace,
    ) -> Res<Vec<PublishedRevision>> {
        match host {
            Some(host) => {
                self.auth
                    .package_revision_history(&self.http, host, bucket, namespace)
                    .await
            }
            None => self
                .bucket_revision_history(bucket, namespace)
                .await
                .map_err(|e| self.forget_ambient_clients_on(e)),
        }
    }

    async fn manifest_hashes_with_prefix(
        &self,
        host: Option<&Host>,
        bucket: &str,
        prefix: &str,
    ) -> Res<Vec<String>> {
        self.manifest_hashes_listed(host, bucket, prefix)
            .await
            .map_err(|e| self.forget_ambient_clients_on(e))
    }

    async fn latest_hashes(
        &self,
        host: Option<&Host>,
        bucket: &str,
    ) -> Res<Vec<(Namespace, String)>> {
        if let Some(registry_host) = host {
            match self
                .auth
                .latest_hashes(&self.http, registry_host, bucket)
                .await
            {
                Ok(listed) => return Ok(listed),
                Err(reason) => {
                    info!("Listing {bucket} in S3, as its registry's search could not: {reason}");
                }
            }
        }
        self.latest_hashes_listed(host, bucket)
            .await
            .map_err(|e| self.forget_ambient_clients_on(e))
    }

    async fn package_tags(
        &self,
        host: Option<&Host>,
        bucket: &str,
        namespace: &Namespace,
    ) -> Res<Vec<(String, String)>> {
        self.package_tags_listed(host, bucket, namespace)
            .await
            .map_err(|e| self.forget_ambient_clients_on(e))
    }

    async fn delete_object(&self, host: Option<&Host>, s3_uri: &S3Uri) -> Res {
        // S3 answers a delete of a missing key with success.
        self.get_client_for_bucket(host, &s3_uri.bucket)
            .await?
            .delete_object()
            .bucket(&s3_uri.bucket)
            .key(&s3_uri.key)
            .send()
            .await
            .map_err(|err| {
                self.forget_ambient_clients_on(s3_error_or_session_loss(
                    err,
                    host,
                    S3ErrorKind::Raw,
                ))
            })?;
        Ok(())
    }

    fn clear_client_cache(&self, host: Option<&Host>) {
        RemoteS3::clear_client_cache(self, host);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quilt_uri::fixtures;
    use test_log::test;

    use std::io::Write;

    use async_trait::async_trait;
    use reqwest::header::HeaderMap;
    use tempfile::NamedTempFile;

    use crate::fixtures::objects::MORE_THAN_8MB_HASH_B64;
    use crate::fixtures::objects::ZERO_HASH_B64;
    use crate::fixtures::objects::more_than_8mb;
    use crate::fixtures::objects::zero_bytes;
    use crate::io::storage::LocalStorage;
    use crate::paths::DomainPaths;

    #[test(tokio::test)]
    async fn live_write_multipart_upload() -> Res<()> {
        // Create a temporary file with multi-part (>8 MiB) test content
        let payload = more_than_8mb();
        let mut temp_file = NamedTempFile::new()?;
        temp_file.write_all(&payload)?;
        let temp_path = temp_file.path();

        // Set up the S3 client
        let paths = DomainPaths::default();
        let storage = LocalStorage::new();
        let remote = RemoteS3::new(paths, storage);

        // Create host config for SHA256 chunked checksums
        let host_config = HostConfig {
            checksums: HostChecksums::Sha256Chunked,
            host: None,
        };

        // Parse the S3 URI
        let s3_uri =
            S3Uri::try_from("s3://data-yaml-spec-tests/test_quilt_rs/multipart-upload.txt")?;

        // Get the file size
        let size = payload.len() as u64;

        // Test the upload
        let result = remote
            .upload_file(&host_config, temp_path, &s3_uri, size)
            .await;

        // Verify the upload succeeded
        assert!(result.is_ok());
        let (uploaded_uri, object_hash) = result?;

        // Verify we got a versioned URI back
        assert!(uploaded_uri.version.is_some());

        // Verify we got a hash back
        assert_eq!(object_hash.to_string(), MORE_THAN_8MB_HASH_B64);

        Ok(())
    }

    /// With no catalog, the fixture package's revisions come from its
    /// pointers in the bucket: the old revision and the latest one.
    #[test(tokio::test)]
    async fn live_bucket_revisions() -> Res<()> {
        let remote = RemoteS3::new(DomainPaths::default(), LocalStorage::new());

        let hashes = remote
            .published_revisions(None, "data-yaml-spec-tests", &("scale", "10u").into())
            .await?;

        for hash in [
            "f8216f57739c9824f22f1f7a1f8ded59fd50791c92bf9c317d06376811ecbfef",
            "ae239090f2a01de382e8af719fe4a451ef1d1fa4a3ef7b21c6b36513d42c6630",
        ] {
            assert!(hashes.iter().any(|h| h == hash), "{hash} in {hashes:?}");
        }
        Ok(())
    }

    /// The fixture bucket's packages are listed with what `latest` names for
    /// each, the fixture package's included.
    #[test(tokio::test)]
    async fn live_latest_hashes() -> Res<()> {
        let remote = RemoteS3::new(DomainPaths::default(), LocalStorage::new());
        let namespace: Namespace = ("scale", "10u").into();

        let listed = remote.latest_hashes(None, "data-yaml-spec-tests").await?;

        let pointer = S3Uri {
            bucket: "data-yaml-spec-tests".to_string(),
            key: tag_key(&namespace, "latest"),
            version: None,
        };
        let latest = bytestream_to_string(remote.get_object_stream(None, &pointer).await?.body)
            .await?
            .trim()
            .to_string();
        assert!(
            listed.contains(&(namespace, latest)),
            "the fixture's latest in {listed:?}"
        );
        assert!(listed.len() > 1, "more than one package: {listed:?}");
        Ok(())
    }

    /// A short prefix finds the fixture package's old revision in the
    /// bucket's `.quilt/packages/`, and `resolve_hash` turns it into the
    /// whole hash.
    #[test(tokio::test)]
    async fn live_manifest_hashes_with_prefix() -> Res<()> {
        let remote = RemoteS3::new(DomainPaths::default(), LocalStorage::new());
        let hash = "f8216f57739c9824f22f1f7a1f8ded59fd50791c92bf9c317d06376811ecbfef";

        let listed = remote
            .manifest_hashes_with_prefix(None, "data-yaml-spec-tests", &hash[..12])
            .await?;
        assert_eq!(listed, vec![hash.to_string()]);

        let resolved =
            crate::flow::resolve_hash(&remote, None, "data-yaml-spec-tests", &hash[..8]).await?;
        assert_eq!(resolved, hash);

        let none = remote
            .manifest_hashes_with_prefix(None, "data-yaml-spec-tests", "ffffffffffff")
            .await?;
        assert!(none.is_empty(), "{none:?}");
        Ok(())
    }

    #[test]
    fn only_timestamp_pointers_are_revisions() {
        let prefix = ".quilt/named_packages/team/data/";
        assert!(is_revision_pointer(
            ".quilt/named_packages/team/data/1758500000",
            prefix
        ));
        // A pointer named past what a time can hold is still a revision.
        let far = ".quilt/named_packages/team/data/99999999999999";
        assert!(is_revision_pointer(far, prefix));
        assert_eq!(pointer_time(far, prefix), None);
        assert!(!is_revision_pointer(
            ".quilt/named_packages/team/data/latest",
            prefix
        ));
        assert!(!is_revision_pointer(
            ".quilt/named_packages/team/data/notes.txt",
            prefix
        ));
        assert!(!is_revision_pointer(
            ".quilt/named_packages/team/other/1758500000",
            prefix
        ));
    }

    /// S3 refuses a conditional write to an object changed or deleted since
    /// the read its `ETag` came from, and creates an object only when there
    /// is none.
    /// The key is new on each run, so concurrent runs do not share it.
    #[test(tokio::test)]
    async fn live_write_conditional_put_refuses_a_moved_object() -> Res<()> {
        let remote = RemoteS3::new(DomainPaths::default(), LocalStorage::new());
        let key = format!(
            "test_quilt_rs/conditional-put/{}",
            jiff::Timestamp::now().as_nanosecond()
        );
        let s3_uri = S3Uri::try_from(format!("s3://data-yaml-spec-tests/{key}").as_str())?;

        let created = remote
            .put_object_if(None, &s3_uri, b"first".to_vec(), &WriteCondition::Absent)
            .await?;
        assert_eq!(created, ConditionalPut::Written);
        let again = remote
            .put_object_if(None, &s3_uri, b"second".to_vec(), &WriteCondition::Absent)
            .await?;
        assert_eq!(again, ConditionalPut::Moved);

        let read = remote.get_object_stream(None, &s3_uri).await?;
        let etag = read.etag.expect("S3 returns an ETag");
        let matched = remote
            .put_object_if(
                None,
                &s3_uri,
                b"third".to_vec(),
                &WriteCondition::Matches(etag.clone()),
            )
            .await?;
        assert_eq!(matched, ConditionalPut::Written);
        let stale = remote
            .put_object_if(
                None,
                &s3_uri,
                b"fourth".to_vec(),
                &WriteCondition::Matches(etag),
            )
            .await?;
        assert_eq!(stale, ConditionalPut::Moved);

        let read = remote.get_object_stream(None, &s3_uri).await?;
        let etag = read.etag.expect("S3 returns an ETag");
        assert_eq!(read.body.collect().await?.to_vec(), b"third");

        remote
            .get_client_for_bucket(None, &s3_uri.bucket)
            .await?
            .delete_object()
            .bucket(&s3_uri.bucket)
            .key(&s3_uri.key)
            .send()
            .await
            .expect("the test deletes its own key");
        let deleted = remote
            .put_object_if(
                None,
                &s3_uri,
                b"fifth".to_vec(),
                &WriteCondition::Matches(etag),
            )
            .await;
        assert_eq!(deleted.ok(), Some(ConditionalPut::Moved));
        Ok(())
    }

    #[test(tokio::test)]
    async fn live_write_zero_bytes_upload() -> Res<()> {
        // Create a temporary file with zero bytes
        let mut temp_file = NamedTempFile::new()?;
        temp_file.write_all(zero_bytes())?;
        let temp_path = temp_file.path();

        // Set up the S3 client
        let paths = DomainPaths::default();
        let storage = LocalStorage::new();
        let remote = RemoteS3::new(paths, storage);

        // Create host config for SHA256 chunked checksums
        let host_config = HostConfig {
            checksums: HostChecksums::Sha256Chunked,
            host: None,
        };

        // Parse the S3 URI
        let s3_uri =
            S3Uri::try_from("s3://data-yaml-spec-tests/test_quilt_rs/zero-bytes-file.txt")?;

        // Get the file size (should be 0)
        let size = zero_bytes().len() as u64;
        assert_eq!(size, 0);

        // Test the upload
        let result = remote
            .upload_file(&host_config, temp_path, &s3_uri, size)
            .await;

        // Verify the upload succeeded
        assert!(result.is_ok());
        let (uploaded_uri, object_hash) = result?;

        // Verify we got a versioned URI back
        assert!(uploaded_uri.version.is_some());

        // Verify we got the correct hash for zero bytes
        assert_eq!(object_hash.to_string(), ZERO_HASH_B64);

        Ok(())
    }

    #[test(tokio::test)]
    async fn live_write_crc64_upload() -> Res<()> {
        // Read the fixture file content
        let fixture_path = std::path::Path::new("fixtures/user-settings.mkfg");
        let file_content = std::fs::read(fixture_path)?;

        // Create a temporary file with the fixture content
        let mut temp_file = NamedTempFile::new()?;
        temp_file.write_all(&file_content)?;
        let temp_path = temp_file.path();

        // Set up the S3 client
        let paths = DomainPaths::default();
        let storage = LocalStorage::new();
        let remote = RemoteS3::new(paths, storage);

        // Create host config for CRC64 checksums
        let host_config = HostConfig {
            checksums: HostChecksums::Crc64,
            host: None,
        };

        // Parse the S3 URI
        let s3_uri = S3Uri::try_from("s3://data-yaml-spec-tests/test_quilt_rs/crc64.txt")?;

        // Get the file size
        let size = file_content.len() as u64;

        // Test the upload
        let result = remote
            .upload_file(&host_config, temp_path, &s3_uri, size)
            .await;

        // Verify the upload succeeded
        assert!(result.is_ok());
        let (uploaded_uri, object_hash) = result?;

        // Verify we got a versioned URI back
        assert!(uploaded_uri.version.is_some());

        // Verify we got the correct CRC64 hash
        assert_eq!(object_hash.to_string(), "LZmmpqbBItw=");

        Ok(())
    }

    /// `AccessDenied` must be typed distinctly so the roster and autosync can
    /// branch on "this role can't reach the bucket" instead of collapsing it
    /// into a generic error that reads as "sign in again".
    #[test]
    fn access_denied_code_classifies_as_access_denied() {
        let err = classify_s3_error(
            Some("AccessDenied"),
            Some(403),
            "AccessDenied: forbidden",
            S3ErrorKind::Raw,
        );
        assert_eq!(
            err,
            S3ErrorKind::AccessDenied("AccessDenied: forbidden".to_string())
        );
        assert!(S3Error::new(err).is_access_denied());
    }

    /// A denial outranks the caller's fallback: the upload sites ask for
    /// `PutObject`/`UploadFile`, but the one code the push path branches on
    /// still has to come through typed.
    #[test]
    fn upload_denial_classifies_as_access_denied() {
        let err = classify_s3_error(
            Some("AccessDenied"),
            Some(403),
            "AccessDenied: forbidden",
            S3ErrorKind::PutObject,
        );
        assert_eq!(
            err,
            S3ErrorKind::AccessDenied("AccessDenied: forbidden".to_string())
        );
    }

    /// The mirror image: everything that is *not* a denial keeps the kind the
    /// call site would have produced on its own. Flattening these to `Raw`
    /// would cost every upload failure its "which operation broke" detail.
    #[test]
    fn non_denial_codes_keep_the_callers_fallback_kind() {
        assert_eq!(
            classify_s3_error(
                Some("SlowDown"),
                Some(503),
                "SlowDown: throttled",
                S3ErrorKind::PutObject
            ),
            S3ErrorKind::PutObject("SlowDown: throttled".to_string())
        );
        assert_eq!(
            classify_s3_error(
                None,
                Some(500),
                "HTTP 500 (no error body)",
                S3ErrorKind::UploadFile
            ),
            S3ErrorKind::UploadFile("HTTP 500 (no error body)".to_string())
        );
    }

    /// Credential failures are also HTTP 403, which is exactly why we key on
    /// the code: they mean "re-vend credentials", not "wrong role".
    #[test]
    fn credential_codes_classify_as_invalid_credentials() {
        for code in [
            "ExpiredToken",
            "InvalidAccessKeyId",
            "InvalidToken",
            "InvalidClientTokenId",
            // A wrong secret key: the request was not signed by the key it names.
            "SignatureDoesNotMatch",
        ] {
            let err = classify_s3_error(
                Some(code),
                Some(403),
                &format!("{code}: nope"),
                S3ErrorKind::Raw,
            );
            assert!(
                !S3Error::new(err).is_access_denied(),
                "{code} must not be read as a role denial"
            );
            let err = classify_s3_error(
                Some(code),
                Some(403),
                &format!("{code}: nope"),
                S3ErrorKind::Raw,
            );
            assert!(
                S3Error::new(err).is_invalid_credentials(),
                "{code} must be shown as a credential failure"
            );
        }
    }

    /// A bucket that is not there is not "the object is not there".
    ///
    /// `push` reads `is_not_found` on the `latest` tag as "first push for this
    /// package"; classifying `NoSuchBucket` as `NotFound` would make a
    /// misspelled bucket take that branch instead of failing.
    #[test]
    fn missing_bucket_does_not_classify_as_not_found() {
        let err = classify_s3_error(
            Some("NoSuchBucket"),
            Some(404),
            "NoSuchBucket: no-such-bucket",
            S3ErrorKind::Raw,
        );
        assert!(
            !S3Error::new(err).is_not_found(),
            "a missing bucket must not read as a missing object"
        );
    }

    #[test]
    fn missing_objects_classify_as_not_found() {
        let err = classify_s3_error(
            Some("NoSuchKey"),
            Some(404),
            "NoSuchKey: missing",
            S3ErrorKind::GetObject,
        );
        assert_eq!(err, S3ErrorKind::NotFound("NoSuchKey: missing".to_string()));
    }

    #[test]
    fn unknown_codes_stay_raw() {
        let err = classify_s3_error(
            Some("SlowDown"),
            Some(503),
            "SlowDown: throttled",
            S3ErrorKind::Raw,
        );
        assert_eq!(err, S3ErrorKind::Raw("SlowDown: throttled".to_string()));
    }

    #[test]
    fn missing_code_stays_raw() {
        let err = classify_s3_error(
            None,
            Some(500),
            "HTTP 500 (no error body)",
            S3ErrorKind::Raw,
        );
        assert_eq!(
            err,
            S3ErrorKind::Raw("HTTP 500 (no error body)".to_string())
        );
    }

    /// A `HeadObject` refusal is a bodyless 403: HEAD responses carry no
    /// payload, so S3 cannot send the `<Code>AccessDenied</Code>` document.
    /// Without the status arm the `exists` gate on the push path — the first
    /// S3 call a push makes — reports an untyped error and the user is told
    /// to sign in again for a bucket their role simply cannot read.
    #[test]
    fn a_bodyless_403_classifies_as_access_denied() {
        let err = classify_s3_error(
            None,
            Some(403),
            "HTTP 403 (no error body)",
            S3ErrorKind::Exists,
        );
        assert_eq!(
            err,
            S3ErrorKind::AccessDenied("HTTP 403 (no error body)".to_string())
        );
    }

    /// A refusal that names a code we do not recognise is still a refusal.
    ///
    /// `AccessDenied` is not the only 403 S3 sends for "this role cannot have
    /// it": a bucket whose objects are encrypted under a key the role cannot
    /// use answers `KMS.AccessDeniedException`, and an account-level block
    /// answers `AllAccessDisabled`. Both used to fall through to the caller's
    /// fallback kind, which `is_access_denied` reads as false — so v1 drops the
    /// row to `UpstreamState::Error` ("sign in again"), and re-vending hands
    /// back the same denied role. That is the loop `RoleDenied` exists to stop.
    #[test]
    fn a_403_naming_an_unrecognised_code_classifies_as_access_denied() {
        for code in [
            "KMS.AccessDeniedException",
            "AllAccessDisabled",
            "AccountProblem",
            "InvalidPayer",
        ] {
            let described = format!("{code}: forbidden");
            let err =
                classify_s3_error(Some(code), Some(403), &described, S3ErrorKind::ListObjects);
            assert_eq!(
                err,
                S3ErrorKind::AccessDenied(described.clone()),
                "{code} is a refusal, not a generic {:?} failure",
                S3ErrorKind::ListObjects(String::new())
            );
        }
    }

    /// The widening stops at the credential codes: those are 403 too, and they
    /// are the ones a re-vend does fix, so they must not be swept into a role
    /// denial by the status arm sitting below them.
    #[test]
    fn a_credential_code_outranks_the_403_status_arm() {
        for code in [
            "ExpiredToken",
            "InvalidAccessKeyId",
            "InvalidToken",
            "InvalidClientTokenId",
        ] {
            let described = format!("{code}: nope");
            let err = classify_s3_error(Some(code), Some(403), &described, S3ErrorKind::Raw);
            assert_eq!(err, S3ErrorKind::InvalidCredentials(described));
        }
    }

    /// The status arm is narrow on purpose: only 403. A 404 or 500 keeps the
    /// call site's own kind whether or not it named a code.
    #[test]
    fn other_bodyless_statuses_keep_the_callers_fallback_kind() {
        for status in [404u16, 500, 503] {
            let described = format!("HTTP {status} (no error body)");
            assert_eq!(
                classify_s3_error(None, Some(status), &described, S3ErrorKind::ResolveUrl),
                S3ErrorKind::ResolveUrl(described.clone()),
                "HTTP {status} is not a denial"
            );
        }
    }

    /// Answer every connection with the same canned HTTP response, so an
    /// `aws_sdk_s3::Client` pointed at the returned address gets a real S3
    /// error document off the wire instead of a hand-built `SdkError`.
    ///
    /// The whole request is read before answering. Answering after the first
    /// `read` raced the client: when the body had not arrived yet, the socket
    /// closed under the client's body write, and the client saw a broken pipe
    /// instead of the response.
    async fn spawn_canned_s3_endpoint(response: Vec<u8>) -> std::net::SocketAddr {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let response = response.clone();
                tokio::spawn(async move {
                    if read_http_request(&mut stream).await.is_err() {
                        return;
                    }
                    let _ = stream.write_all(&response).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        addr
    }

    /// Read one HTTP/1.1 request: the headers, then `Content-Length` bytes of
    /// body. The SDK frames every request the stub sees that way, a bodiless
    /// one included.
    pub(super) async fn read_http_request(
        stream: &mut tokio::net::TcpStream,
    ) -> std::io::Result<()> {
        use tokio::io::AsyncReadExt;

        let mut request = Vec::new();
        let mut buf = [0u8; 8192];
        let header_end = loop {
            if let Some(i) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            request.extend_from_slice(&buf[..n]);
        };
        let body_len = String::from_utf8_lossy(&request[..header_end])
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        while request.len() < header_end + body_len {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            request.extend_from_slice(&buf[..n]);
        }
        Ok(())
    }

    /// The bucket every access-denied test addresses; the stub endpoint
    /// refuses each request regardless of operation, bucket or key.
    const DENIED_BUCKET: &str = "locked";

    /// A [`RemoteS3`] whose region and client caches are pre-seeded with a
    /// client aimed at a stub endpoint that answers every request with S3's
    /// 403 `AccessDenied` document — so calls resolve without a live region
    /// lookup or a credential vend, and every operation comes back denied.
    async fn access_denied_remote() -> RemoteS3 {
        let body = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <Error><Code>AccessDenied</Code><Message>Access Denied</Message>\
             <RequestId>REQ</RequestId><HostId>HID</HostId></Error>";
        let addr = spawn_canned_s3_endpoint(
            format!(
                "HTTP/1.1 403 Forbidden\r\n\
                 Content-Type: application/xml\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes(),
        )
        .await;

        let region = Region::new("us-east-1");
        let denied_client = aws_sdk_s3::Client::from_conf(
            aws_sdk_s3::Config::builder()
                .behavior_version(BehaviorVersion::latest())
                .region(region.clone())
                .credentials_provider(Credentials::new("AK", "SK", None, None, "test"))
                .endpoint_url(format!("http://{addr}"))
                .force_path_style(true)
                .build(),
        );

        let remote = RemoteS3::new(DomainPaths::default(), LocalStorage::new());
        remote
            .regions
            .write()
            .unwrap()
            .insert(DENIED_BUCKET.to_string(), region.clone());
        remote
            .s3
            .write()
            .unwrap()
            .insert(CredsRef { region, host: None }, denied_client);
        remote
    }

    /// A registry that cannot list the bucket, here because no one is logged
    /// in to it, leaves the listing to S3 on the host's credentials: a stub
    /// endpoint holding no packages, reached only through the host's client.
    #[test(tokio::test)]
    async fn latest_hashes_lists_s3_where_the_registry_cannot() -> Res<()> {
        let body = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
             <Name>listed</Name><Prefix>.quilt/named_packages/</Prefix>\
             <KeyCount>0</KeyCount><MaxKeys>1000</MaxKeys><Delimiter>/</Delimiter>\
             <IsTruncated>false</IsTruncated></ListBucketResult>";
        let addr = spawn_canned_s3_endpoint(
            format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/xml\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes(),
        )
        .await;
        let region = Region::new("us-east-1");
        let client = aws_sdk_s3::Client::from_conf(
            aws_sdk_s3::Config::builder()
                .behavior_version(BehaviorVersion::latest())
                .region(region.clone())
                .credentials_provider(Credentials::new("AK", "SK", None, None, "test"))
                .endpoint_url(format!("http://{addr}"))
                .force_path_style(true)
                .build(),
        );
        let temp = tempfile::TempDir::new()?;
        let remote = RemoteS3::new(
            DomainPaths::new(temp.path().to_path_buf()),
            LocalStorage::new(),
        );
        let host = fixtures::host();
        remote
            .regions
            .write()
            .unwrap()
            .insert("listed".to_string(), region.clone());
        remote.s3.write().unwrap().insert(
            CredsRef {
                region,
                host: Some(host.clone()),
            },
            client,
        );

        let listed = remote.latest_hashes(Some(&host), "listed").await;

        assert!(
            matches!(&listed, Ok(latest) if latest.is_empty()),
            "expected the bucket's empty listing, got {listed:?}"
        );
        Ok(())
    }

    /// The typed denial has to survive the `Remote` **method**, not just the
    /// free helper underneath it: the method re-wraps anything it does not
    /// recognise, so without the passthrough arm a locked bucket surfaces as
    /// a generic stream failure and `is_access_denied()` answers `false`.
    #[test(tokio::test)]
    async fn get_object_stream_method_preserves_access_denied() -> Res<()> {
        let remote = access_denied_remote().await;

        let Err(err) =
            Remote::get_object_stream(&remote, None, &S3Uri::try_from("s3://locked/x")?).await
        else {
            panic!("the stub endpoint always refuses");
        };

        assert!(
            err.is_access_denied(),
            "the method must not re-wrap the denial, got: {err}"
        );
        Ok(())
    }

    /// `exists` is the push gate's **first** S3 call: `fetch_workflows_config`
    /// heads `.quilt/workflows/config.yml` before a single byte is uploaded.
    /// A role that cannot read the bucket is refused right there, so if this
    /// method swallows the denial the user is shown a raw S3 error on a row
    /// the roster has already marked as out of reach.
    #[test(tokio::test)]
    async fn exists_method_preserves_access_denied() -> Res<()> {
        let remote = access_denied_remote().await;

        let Err(err) = Remote::exists(&remote, None, &S3Uri::try_from("s3://locked/x")?).await
        else {
            panic!("the stub endpoint always refuses");
        };

        assert!(
            err.is_access_denied(),
            "the existence check must not re-wrap the denial, got: {err}"
        );
        Ok(())
    }

    /// `resolve_url` heads the same way `exists` does, and is reached while
    /// resolving a manifest entry, so it has the same obligation.
    #[test(tokio::test)]
    async fn resolve_url_method_preserves_access_denied() -> Res<()> {
        let remote = access_denied_remote().await;

        let Err(err) = Remote::resolve_url(&remote, None, &S3Uri::try_from("s3://locked/x")?).await
        else {
            panic!("the stub endpoint always refuses");
        };

        assert!(
            err.is_access_denied(),
            "the resolve path must not re-wrap the denial, got: {err}"
        );
        Ok(())
    }

    /// Drives the real `put_object` method against a canned 403, so the
    /// wiring is covered and not just the classifier: a write denial has to
    /// reach the push path typed, or the user is told to sign in again when
    /// the real problem is that their role cannot write here.
    #[test(tokio::test)]
    async fn put_object_method_preserves_access_denied() -> Res<()> {
        let remote = access_denied_remote().await;

        let Err(err) = Remote::put_object(
            &remote,
            None,
            &S3Uri::try_from("s3://locked/x")?,
            ByteStream::from_static(b"payload"),
        )
        .await
        else {
            panic!("the stub endpoint always refuses");
        };

        assert!(
            err.is_access_denied(),
            "the upload path must not re-wrap the denial, got: {err}"
        );
        Ok(())
    }

    /// Same guarantee for the single-shot upload path, which builds its own
    /// error with an `UploadFile` kind rather than going through `put_object`.
    #[test(tokio::test)]
    async fn upload_file_method_preserves_access_denied() -> Res<()> {
        let remote = access_denied_remote().await;
        let mut temp_file = NamedTempFile::new()?;
        temp_file.write_all(b"payload")?;

        let host_config = HostConfig {
            checksums: HostChecksums::Crc64,
            host: None,
        };
        let Err(err) = remote
            .upload_file(
                &host_config,
                temp_file.path(),
                &S3Uri::try_from("s3://locked/x")?,
                7,
            )
            .await
        else {
            panic!("the stub endpoint always refuses");
        };

        assert!(
            err.is_access_denied(),
            "the upload path must not re-wrap the denial, got: {err}"
        );
        Ok(())
    }

    /// And for the multipart path, whose first call — `CreateMultipartUpload`
    /// — is where a write denial shows up.
    #[test(tokio::test)]
    async fn multipart_upload_preserves_access_denied() -> Res<()> {
        let remote = access_denied_remote().await;
        let mut temp_file = NamedTempFile::new()?;
        temp_file.write_all(b"payload")?;

        let host_config = HostConfig {
            checksums: HostChecksums::Sha256Chunked,
            host: None,
        };
        let Err(err) = remote
            .upload_file(
                &host_config,
                temp_file.path(),
                &S3Uri::try_from("s3://locked/x")?,
                7,
            )
            .await
        else {
            panic!("the stub endpoint always refuses");
        };

        assert!(
            err.is_access_denied(),
            "the multipart path must not re-wrap the denial, got: {err}"
        );
        Ok(())
    }

    /// Building a real, offline `aws_sdk_s3::Client` for a region so the
    /// cache-clearing test exercises the actual `s3` map, not a stand-in.
    fn dummy_client(region: &str) -> aws_sdk_s3::Client {
        let conf = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(region.to_string()))
            .build();
        aws_sdk_s3::Client::from_conf(conf)
    }

    /// `clear_client_cache(Some(host))` drops only that host's clients and
    /// keeps the rest; `clear_client_cache(None)` empties the whole cache.
    #[test]
    fn test_clear_client_cache_filters_by_host() {
        let host_a = fixtures::one_host();
        let host_b = fixtures::another_host();

        let remote = RemoteS3::new(DomainPaths::default(), LocalStorage::new());

        {
            let mut map = remote.s3.write().unwrap();
            map.insert(
                CredsRef {
                    region: Region::new("us-east-1"),
                    host: Some(host_a.clone()),
                },
                dummy_client("us-east-1"),
            );
            map.insert(
                CredsRef {
                    region: Region::new("us-west-2"),
                    host: Some(host_b.clone()),
                },
                dummy_client("us-west-2"),
            );
            map.insert(
                CredsRef {
                    region: Region::new("eu-west-1"),
                    host: None,
                },
                dummy_client("eu-west-1"),
            );
        }

        // Clearing host_a leaves host_b and the host-less entry.
        remote.clear_client_cache(Some(&host_a));
        {
            let map = remote.s3.read().unwrap();
            assert_eq!(map.len(), 2);
            assert!(!map.keys().any(|k| k.host.as_ref() == Some(&host_a)));
            assert!(map.keys().any(|k| k.host.as_ref() == Some(&host_b)));
        }

        // Clearing None empties everything.
        remote.clear_client_cache(None);
        assert!(remote.s3.read().unwrap().is_empty());
    }

    /// A host-less call that found the AWS credentials on this computer
    /// unusable drops the host-less clients, so a fixed `~/.aws` is read by
    /// the next call. Deployment clients and other failures keep the cache.
    #[test]
    fn an_ambient_credentials_failure_drops_the_host_less_clients() {
        let host = fixtures::host();
        let remote = RemoteS3::new(DomainPaths::default(), LocalStorage::new());
        let fill = || {
            let mut map = remote.s3.write().unwrap();
            for host in [Some(host.clone()), None] {
                map.insert(
                    CredsRef {
                        region: Region::new("us-east-1"),
                        host,
                    },
                    dummy_client("us-east-1"),
                );
            }
        };
        let hosts = || {
            let map = remote.s3.read().unwrap();
            let mut hosts: Vec<_> = map.keys().map(|k| k.host.clone()).collect();
            hosts.sort_by_key(|h| h.as_ref().map(ToString::to_string));
            hosts
        };

        fill();
        let failed = Error::S3(S3Error::new(S3ErrorKind::GetObject("boom".to_string())));
        remote.forget_ambient_clients_on(failed);
        assert_eq!(
            hosts(),
            vec![None, Some(host.clone())],
            "an outage keeps them"
        );

        let refused = Error::S3(S3Error::new(S3ErrorKind::InvalidCredentials(
            "refused".to_string(),
        )));
        remote.forget_ambient_clients_on(refused);
        assert_eq!(hosts(), vec![Some(host.clone())]);

        // A HEAD has no body, so bad keys there are a bare 403: a denial that
        // cannot be told from a missing permission.
        fill();
        remote.forget_ambient_clients_on(Error::S3(S3Error::new(S3ErrorKind::AccessDenied(
            "HTTP 403".to_string(),
        ))));
        assert_eq!(hosts(), vec![Some(host.clone())]);
        // A deployment's denial is about its role, not keys on this computer.
        let denied = Error::S3(S3Error {
            host: Some(host.clone()),
            kind: S3ErrorKind::AccessDenied("HTTP 403".to_string()),
        });
        fill();
        assert!(remote.forget_ambient_clients_on(denied).is_access_denied());
        assert_eq!(hosts(), vec![None, Some(host.clone())]);

        fill();
        let missing = Error::Login(LoginError::NoSession(None));
        remote.forget_ambient_clients_on(missing);
        assert_eq!(hosts(), vec![Some(host.clone())]);
    }

    /// Every `InstalledPackage` a domain hands out must reach *the* caches,
    /// not a copy of them. A per-package copy starts empty, discards whatever
    /// it builds, and — the part that matters beyond wasted work — puts the
    /// clients holding vended STS credentials outside the reach of the
    /// `clear_client_cache` that logout depends on.
    ///
    /// Asserted through the domain rather than on a clone helper, so it holds
    /// for *every* cache on the remote and cannot pass while one is left
    /// behind.
    #[test]
    fn packages_share_the_domain_caches() {
        use crate::local_domain::LocalDomain;

        let temp = tempfile::TempDir::new().unwrap();
        let domain = LocalDomain::new(temp.path());
        let first = domain.create_installed_package(("acme", "demo").into());
        let second = domain.create_installed_package(("acme", "other").into());

        let key = CredsRef {
            region: Region::new("us-east-1"),
            host: None,
        };
        first
            .remote
            .s3
            .write()
            .unwrap()
            .insert(key.clone(), dummy_client("us-east-1"));
        first
            .remote
            .regions
            .write()
            .unwrap()
            .insert("some-bucket".to_string(), Region::new("us-east-1"));

        assert!(
            second.remote.s3.read().unwrap().contains_key(&key),
            "a client built by one package must be visible to the next"
        );
        assert!(
            second
                .remote
                .regions
                .read()
                .unwrap()
                .contains_key("some-bucket"),
            "a region resolved by one package must be visible to the next"
        );
        assert!(
            domain.get_remote().s3.read().unwrap().contains_key(&key),
            "and to the domain the packages came from"
        );

        // The reason this matters on logout: the flush must reach what the
        // packages built, not just what the domain built itself.
        domain.get_remote().clear_client_cache(None);
        assert!(
            first.remote.s3.read().unwrap().is_empty(),
            "clear_client_cache must reach clients cached through a package"
        );
    }

    #[test]
    fn invalidation_rejects_a_client_built_by_an_older_generation() {
        let remote = RemoteS3::new(DomainPaths::default(), LocalStorage::new());
        let key = CredsRef {
            region: Region::new("us-east-1"),
            host: None,
        };
        let stale_generation = remote.client_cache_generation.load(Ordering::SeqCst);

        remote.clear_client_cache(None);
        remote
            .cache_client_if_current(key.clone(), dummy_client("us-east-1"), stale_generation)
            .unwrap();
        assert!(!remote.s3.read().unwrap().contains_key(&key));

        let current_generation = remote.client_cache_generation.load(Ordering::SeqCst);
        remote
            .cache_client_if_current(key.clone(), dummy_client("us-east-1"), current_generation)
            .unwrap();
        assert!(remote.s3.read().unwrap().contains_key(&key));
    }

    /// Never called: compiling these calls is the proof that the three
    /// networked role delegations exist on `RemoteS3` with these shapes.
    /// They cannot be driven here — each one talks to a registry.
    async fn role_api_shapes(remote: &RemoteS3, host: &Host) -> Res<()> {
        let _: RoleInfo = remote.refresh_roles(host).await?;
        let _: RoleInfo = remote.switch_role(host, "ReadOnly").await?;
        let _: Vec<String> = remote.readable_buckets(host).await?;
        let _: Vec<String> = remote
            .published_revisions(Some(host), "bucket", &("team", "dataset").into())
            .await?;
        Ok(())
    }

    /// The delegations must pass the remote's own http client through to
    /// `Auth`, the same way `login` does — otherwise the role calls cannot
    /// reach the registry at all. `expire_credentials` needs no network, so
    /// it is the one we can actually drive.
    #[test(tokio::test)]
    async fn remote_exposes_the_role_api() -> Res<()> {
        use tempfile::TempDir;

        let _ = role_api_shapes;

        let temp = TempDir::new()?;
        let remote = RemoteS3::new(
            DomainPaths::new(temp.path().to_path_buf()),
            LocalStorage::new(),
        );
        let host = fixtures::host();

        remote.expire_credentials(&host).await?;
        Ok(())
    }

    /// When storage holds valid credentials, the provider must surface them
    /// as `aws_credential_types::Credentials` on every call. This proves
    /// the async plumbing compiles and runs, and that the quilt-side
    /// credential fields map correctly to the SDK ones.
    #[test(tokio::test)]
    async fn test_quilt_credentials_provider_returns_stored_creds() -> Res<()> {
        use tempfile::TempDir;

        use crate::io::storage::auth::AuthIo;
        use crate::io::storage::auth::Credentials as QuiltCreds;

        let temp = TempDir::new()?;
        let paths = DomainPaths::new(temp.path().to_path_buf());
        let storage = Arc::new(LocalStorage::new());
        let host = fixtures::host();

        let stored = QuiltCreds {
            access_key: "AKIAEXAMPLE".to_string(),
            secret_key: "secret".to_string(),
            token: "session-token".to_string(),
            expires_at: jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1),
        };
        let auth_io = AuthIo::new(Arc::clone(&storage), paths.auth_host(&host));
        auth_io.write_credentials(&stored).await?;

        let provider = QuiltCredentialsProvider {
            auth: auth::Auth::new(paths, storage),
            http: crate::io::remote::client::ReqwestClient::new(),
            host,
        };

        let sdk_creds = provider.provide_credentials().await.unwrap();
        assert_eq!(sdk_creds.access_key_id(), stored.access_key);
        assert_eq!(sdk_creds.secret_access_key(), stored.secret_key);
        assert_eq!(sdk_creds.session_token(), Some(stored.token.as_str()));
        Ok(())
    }

    /// Serves a stack config plus freshly minted STS credentials, so the
    /// credentials-refresh path can be exercised without a live registry.
    #[derive(Clone, Debug)]
    struct RefreshMock {
        refreshed_access_key: String,
    }

    #[async_trait]
    impl HttpClient for RefreshMock {
        async fn get<T: serde::de::DeserializeOwned>(
            &self,
            url: &str,
            auth_token: Option<&str>,
        ) -> Res<T> {
            if url.ends_with("/config.json") {
                let body = serde_json::json!({
                    "registryUrl": "https://registry.quilt.test",
                });
                return Ok(serde_json::from_value(body)?);
            }
            if url.contains("/api/auth/get_credentials") {
                assert_eq!(auth_token, Some("fresh-access-token"));
                let body = serde_json::json!({
                    "AccessKeyId": self.refreshed_access_key,
                    "SecretAccessKey": "refreshed-secret",
                    "SessionToken": "refreshed-session",
                    "Expiration": (jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1))
                        .to_string(),
                });
                return Ok(serde_json::from_value(body)?);
            }
            panic!("unexpected GET: {url}");
        }
        async fn head(&self, _url: &str) -> Res<HeaderMap> {
            unimplemented!("head not used")
        }
        async fn post<T: serde::de::DeserializeOwned>(
            &self,
            _url: &str,
            _form_data: &HashMap<String, String>,
        ) -> Res<T> {
            unimplemented!("fresh tokens → no token refresh")
        }
        async fn post_json<T: serde::de::DeserializeOwned, B: serde::Serialize + Send + Sync>(
            &self,
            _url: &str,
            _body: &B,
        ) -> Res<T> {
            unimplemented!("post_json not used")
        }
        async fn post_json_auth<
            T: serde::de::DeserializeOwned,
            B: serde::Serialize + Send + Sync,
        >(
            &self,
            _url: &str,
            _body: &B,
            _auth_token: &str,
        ) -> Res<T> {
            unimplemented!("post_json_auth not used")
        }
    }

    /// The core of the `ExpiredToken` fix: when on-disk credentials are
    /// expired but the access token is still fresh, `provide_credentials`
    /// must call the registry to mint new STS creds and return *those*,
    /// not the stale on-disk ones.
    #[test(tokio::test)]
    async fn test_quilt_credentials_provider_refreshes_when_expired() -> Res<()> {
        use tempfile::TempDir;

        use crate::io::storage::auth::AuthIo;
        use crate::io::storage::auth::Credentials as QuiltCreds;
        use crate::io::storage::auth::Tokens;

        let temp = TempDir::new()?;
        let paths = DomainPaths::new(temp.path().to_path_buf());
        let storage = Arc::new(LocalStorage::new());
        let host = fixtures::host();

        let auth_io = AuthIo::new(Arc::clone(&storage), paths.auth_host(&host));
        // Expired credentials — force the refresh path.
        auth_io
            .write_credentials(&QuiltCreds {
                access_key: "STALE".to_string(),
                secret_key: "stale-secret".to_string(),
                token: "stale-session".to_string(),
                expires_at: jiff::Timestamp::now() - jiff::SignedDuration::from_hours(1),
            })
            .await?;
        // Fresh access token — skip the OAuth refresh leg.
        auth_io
            .write_tokens(&Tokens {
                access_token: "fresh-access-token".to_string(),
                refresh_token: "refresh-token".to_string(),
                expires_at: jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1),
            })
            .await?;

        let provider = QuiltCredentialsProvider {
            auth: auth::Auth::new(paths, storage),
            http: RefreshMock {
                refreshed_access_key: "REFRESHED".to_string(),
            },
            host,
        };

        let sdk_creds = provider.provide_credentials().await.unwrap();
        assert_eq!(sdk_creds.access_key_id(), "REFRESHED");
        assert_eq!(sdk_creds.secret_access_key(), "refreshed-secret");
        assert_eq!(sdk_creds.session_token(), Some("refreshed-session"));
        Ok(())
    }

    /// Behavioural on purpose: what the recovery depends on is the SDK keeping
    /// our boxed error reachable through `source()`, which only a real call can
    /// show. A shape assertion would pass over a severed chain.
    #[test(tokio::test)]
    async fn an_absent_session_survives_the_sdk_wrap() -> Res<()> {
        use tempfile::TempDir;

        // An empty domain: no tokens on disk, so the provider has nothing to
        // refresh from and refuses with `LoginError::NoSession`.
        let temp = TempDir::new()?;
        let paths = DomainPaths::new(temp.path().to_path_buf());
        let storage = Arc::new(LocalStorage::new());
        let host = fixtures::host();

        let provider = QuiltCredentialsProvider {
            auth: auth::Auth::new(paths, storage),
            http: crate::io::remote::client::ReqwestClient::new(),
            host: host.clone(),
        };

        let config = aws_config::defaults(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .credentials_provider(provider)
            .load()
            .await;
        let client = aws_sdk_s3::Client::new(&config);

        let err = client
            .head_object()
            .bucket("bucket")
            .key("key")
            .send()
            .await
            .expect_err("an unauthenticated vend cannot produce a response");

        let recovered =
            recover_absent_session(&err).expect("the absent session must survive the SDK wrap");
        assert_eq!(
            recovered.to_string(),
            format!("No session for {host}"),
            "recovered the wrong error out of the chain"
        );

        // And the call-site helper must hand back the typed error rather than
        // classifying it as storage trouble — the whole point of the fix.
        assert!(
            matches!(
                s3_error_or_session_loss(err, Some(&host), S3ErrorKind::Exists),
                Error::Login(LoginError::NoSession(Some(h))) if h == host
            ),
            "the call-site helper classified a signed-out session as an S3 error"
        );
        Ok(())
    }

    #[derive(Debug)]
    struct Failing(fn() -> CredentialsError);
    impl ProvideCredentials for Failing {
        fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
        where
            Self: 'a,
        {
            future::ProvideCredentials::ready(Err((self.0)()))
        }
    }

    /// A call whose credential provider fails with `error`, as classified for
    /// `host`.
    async fn classified(error: fn() -> CredentialsError, host: Option<&Host>) -> Error {
        let config = aws_config::defaults(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .credentials_provider(Failing(error))
            .load()
            .await;
        let err = aws_sdk_s3::Client::new(&config)
            .head_object()
            .bucket("bucket")
            .key("key")
            .send()
            .await
            .expect_err("no credentials, so no request");
        s3_error_or_session_loss(err, host, S3ErrorKind::Exists)
    }

    fn host_less_absent(err: &Error) -> bool {
        matches!(err, Error::Login(LoginError::NoSession(None)))
    }

    /// The machine's own credential chain finding nothing is a host-less
    /// absent session, not an outage: without this, a status read on a bare
    /// bucket swallows it and answers "unreachable" from the last-known tip.
    #[test(tokio::test)]
    async fn an_empty_ambient_chain_is_a_host_less_absent_session() {
        let not_loaded = || CredentialsError::not_loaded("no credentials found in chain");
        assert!(
            host_less_absent(&classified(not_loaded, None).await),
            "an empty ambient chain was classified as storage trouble"
        );
        // A deployment's provider reports its own `NoSession`; a bare
        // credentials error there stays what it was.
        assert!(
            matches!(
                classified(not_loaded, Some(&fixtures::host())).await,
                Error::S3(_)
            ),
            "a deployment's credentials error was retyped as host-less"
        );
        // A broken profile is as unusable as a missing one.
        assert!(host_less_absent(
            &classified(
                || CredentialsError::invalid_configuration("bad profile"),
                None
            )
            .await
        ));
        // A role profile whose source has none wraps "not loaded".
        assert!(host_less_absent(
            &classified(
                || {
                    CredentialsError::provider_error(CredentialsError::not_loaded(
                        "no source credentials",
                    ))
                },
                None
            )
            .await
        ));
    }

    /// A provider's own call refused: the SSO portal refusing the sign-in (a
    /// legacy profile's expired token, which the SDK does not check itself),
    /// or STS refusing an assume-role profile's source keys. A provider that
    /// timed out or failed (SSO or assume-role, offline) may work next time:
    /// an outage, so the read falls back to the tip.
    #[test(tokio::test)]
    async fn a_refused_provider_call_is_unusable_and_a_failed_one_an_outage() {
        let refused: [fn() -> CredentialsError; 3] = [
            || {
                CredentialsError::provider_error(std::io::Error::other(
                    "UnauthorizedException: Session token not found or invalid",
                ))
            },
            || {
                CredentialsError::provider_error(std::io::Error::other(
                    "InvalidClientTokenId: The security token included in the request is invalid",
                ))
            },
            || {
                CredentialsError::provider_error(std::io::Error::other(
                    "ExpiredToken: The security token included in the request is expired",
                ))
            },
        ];
        for error in refused {
            let err = classified(error, None).await;
            assert!(host_less_absent(&err), "{err}");
        }

        let transient: [fn() -> CredentialsError; 2] = [
            || CredentialsError::provider_timed_out(std::time::Duration::from_secs(5)),
            || CredentialsError::provider_error("sso portal unreachable"),
        ];
        for error in transient {
            assert!(
                matches!(classified(error, None).await, Error::S3(_)),
                "a transient provider failure was read as unusable credentials"
            );
        }
    }

    /// An SSO profile with no cached token, or an expired one, is unusable
    /// until `aws sso login`. Through the real default chain, on a fake home,
    /// so an SDK that rewords these errors fails here.
    #[test(tokio::test)]
    async fn an_sso_profile_without_a_usable_token_is_a_host_less_absent_session() -> Res<()> {
        use aws_types::os_shim_internal::Env;
        use aws_types::os_shim_internal::Fs;

        const CONFIG: &str = "[profile default]
sso_session = dev
sso_account_id = 123456789012
sso_role_name = Reader

[sso-session dev]
sso_start_url = https://example.awsapps.com/start
sso_region = us-east-1
";
        // `sha1("dev")`: the cache file the SDK reads for this session.
        const CACHE: &str = "/home/me/.aws/sso/cache/34c6fceca75e456f25e7e99531e2425c6c1de443.json";
        const EXPIRED: &str = r#"{"accessToken": "token", "expiresAt": "2020-01-01T00:00:00Z", "region": "us-east-1", "startUrl": "https://example.awsapps.com/start"}"#;

        // A legacy profile names the start URL itself, with no `sso-session`.
        const LEGACY: &str = "[profile default]
sso_start_url = https://example.awsapps.com/start
sso_region = us-east-1
sso_account_id = 123456789012
sso_role_name = Reader
";
        for files in [
            vec![("/home/me/.aws/config", CONFIG)],
            vec![("/home/me/.aws/config", CONFIG), (CACHE, EXPIRED)],
            vec![("/home/me/.aws/config", LEGACY)],
        ] {
            let config = aws_config::defaults(BehaviorVersion::latest())
                .region(Region::new("us-east-1"))
                .env(Env::from_slice(&[
                    ("HOME", "/home/me"),
                    ("AWS_EC2_METADATA_DISABLED", "true"),
                ]))
                .fs(Fs::from_slice(&files))
                .load()
                .await;
            let err = aws_sdk_s3::Client::new(&config)
                .head_object()
                .bucket("bucket")
                .key("key")
                .send()
                .await
                .expect_err("no usable SSO token, so no request");
            let described = aws_smithy_types::error::display::DisplayErrorContext(&err).to_string();
            assert!(
                matches!(
                    s3_error_or_session_loss(err, None, S3ErrorKind::Exists),
                    Error::Login(LoginError::NoSession(None))
                ),
                "{} file(s): {described}",
                files.len()
            );
        }
        Ok(())
    }

    /// The negative half: a dispatch failure with no absent session behind it
    /// must keep its operation-specific S3 kind. Without this, the recovery
    /// could type every transport fault as "signed out" and pass the test
    /// above while making the classification strictly worse.
    #[test(tokio::test)]
    async fn a_plain_transport_failure_stays_an_s3_error() -> Res<()> {
        let host = fixtures::host();
        let config = aws_config::defaults(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .credentials_provider(Credentials::for_tests())
            // A port nothing listens on: the request is dispatched with valid
            // credentials and fails in transport, so the chain carries no
            // error of ours.
            .endpoint_url("http://127.0.0.1:1")
            .retry_config(aws_config::retry::RetryConfig::disabled())
            .load()
            .await;
        let client = aws_sdk_s3::Client::new(&config);

        let err = client
            .head_object()
            .bucket("bucket")
            .key("key")
            .send()
            .await
            .expect_err("nothing is listening on that port");

        assert!(
            recover_absent_session(&err).is_none(),
            "a transport fault was mistaken for an absent session"
        );
        assert!(
            matches!(
                s3_error_or_session_loss(err, Some(&host), S3ErrorKind::Exists),
                Error::S3(S3Error {
                    kind: S3ErrorKind::Exists(_),
                    ..
                })
            ),
            "a transport fault lost its operation-specific kind"
        );
        Ok(())
    }
}
