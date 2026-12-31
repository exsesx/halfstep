use std::{
    collections::HashMap,
    fmt,
    future::Future,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use halfstep_core::{
    Backend, BackendError, BackendFuture, ChatRequest, CredentialId, FailureKind, Operation,
    Provider, ProviderError, RequestPurpose,
};
use tokio::sync::{Mutex, Notify};

use crate::{
    credentials::{self, Vault},
    failure, oauth, responses,
    rig_backend::{self, OpenRouterRouting},
    suggestions,
};

/// A model returned by the explicitly selected provider's live catalog.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AvailableModel {
    /// Exact identifier sent in inference requests.
    pub id: String,
    /// Provider-supplied display name, falling back to the identifier.
    pub name: String,
    /// Limits and capabilities published by the provider; absent in older caches.
    #[serde(default)]
    pub metadata: crate::ModelMetadata,
}

/// A saved ChatGPT registration, without credentials or identity-token contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedAccount {
    /// The issued client ID identifies this account/workspace registration.
    pub id: String,
    /// A stable recognizable label including the registration suffix.
    pub label: String,
    /// Whether this registration is selected for ChatGPT requests.
    pub active: bool,
    /// Whether credentials remain locally available.
    pub connected: bool,
}

/// Local connection state; checking it makes no network requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionStatus {
    /// No credentials have been saved for this provider.
    Disconnected,
    /// An explicitly saved API key is present; validity is checked on use.
    ApiKeySaved,
    /// A validated ChatGPT identity and its plan permission are saved.
    ChatGpt {
        /// Selected account/workspace registration.
        account: SavedAccount,
        /// Whether the granted scopes authorize ChatGPT plan inference.
        plan_enabled: bool,
    },
}

/// One local credential snapshot for the explicitly opened Connections screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionOverview {
    /// Local status of each supported provider, without a network validity check.
    pub statuses: [(Provider, ConnectionStatus); Provider::ALL.len()],
    /// Saved ChatGPT registrations associated with these statuses.
    pub accounts: Vec<SavedAccount>,
}

impl ConnectionStatus {
    /// Whether inference may be attempted; API-key validity is checked by the provider on use.
    pub fn is_connected(&self) -> bool {
        matches!(
            self,
            Self::ApiKeySaved
                | Self::ChatGpt {
                    plan_enabled: true,
                    ..
                }
        )
    }

    /// A concise description suitable for the Connections screen.
    pub fn label(&self) -> String {
        match self {
            Self::Disconnected => "Not connected".into(),
            Self::ApiKeySaved => "API key saved".into(),
            Self::ChatGpt {
                account,
                plan_enabled: true,
            } => account.label.clone(),
            Self::ChatGpt {
                account,
                plan_enabled: false,
            } => format!("{} (plan usage not enabled)", account.label),
        }
    }
}

/// Provider connections shared between the desktop controls and session actor.
#[derive(Clone)]
pub struct Connections {
    pub(crate) inner: Arc<Inner>,
}

type ModelCatalogs = HashMap<(Provider, Option<String>), Vec<AvailableModel>>;

pub(crate) struct CredentialCache {
    saved: Option<credentials::Credentials>,
    ids: HashMap<&'static str, CredentialId>,
}

impl Default for CredentialCache {
    fn default() -> Self {
        let ids = Provider::ALL
            .into_iter()
            .filter_map(|provider| api_key_name(provider).ok())
            .map(|name| (name, CredentialId::new()))
            .collect();

        Self { saved: None, ids }
    }
}

impl CredentialCache {
    pub(crate) fn saved(&self) -> Option<&credentials::Credentials> {
        self.saved.as_ref()
    }

    fn replace(&mut self, saved: credentials::Credentials) {
        if let Some(previous) = &self.saved {
            for (&name, id) in &mut self.ids {
                if previous.api_keys.get(name) != saved.api_keys.get(name) {
                    *id = CredentialId::new();
                }
            }
        }

        self.saved = Some(saved);
    }

    fn api_key(&self, name: &str, expected: CredentialId) -> Result<Option<String>, BackendError> {
        if self.ids.get(name) != Some(&expected) {
            return Err(api_key_changed());
        }

        let Some(saved) = &self.saved else {
            return Ok(None);
        };
        let key = saved.api_keys.get(name).ok_or_else(missing_api_key)?;

        Ok(Some(key.clone()))
    }
}

pub(crate) struct Inner {
    pub http: reqwest::Client,
    /// ChatGPT streams; shares the same connection pool as `http`.
    pub streams: reqwest::Client,
    /// Rig reply streams; shares the same connection pool as `streams`.
    pub inference: rig_reqwest::ReqwestClient,
    pub vault: Arc<dyn Vault>,
    /// Origin of the ChatGPT identity server; tests point it at a loopback server.
    pub auth_origin: String,
    pub resource_origin: String,
    /// OpenRouter's API; tests point it at a loopback server.
    openrouter_url: String,
    openrouter_zero_data_retention: AtomicBool,
    pub catalogs: RwLock<ModelCatalogs>,
    pub cached_credentials: RwLock<CredentialCache>,
    /// Cached OpenID identity verification keys to avoid two extra HTTPS round-trips
    /// on every token refresh.
    pub cached_identity_keys:
        RwLock<Option<(std::time::Instant, openidconnect::core::CoreJsonWebKeySet)>>,
    pub credentials: Mutex<()>,
    pub renewal: Mutex<()>,
    pending_credentials: Arc<PendingCredentials>,
}

#[derive(Default)]
struct PendingCredentials {
    count: AtomicUsize,
    finished: Notify,
}

struct CredentialCompletion(Arc<PendingCredentials>);

impl Drop for CredentialCompletion {
    fn drop(&mut self) {
        self.0.count.fetch_sub(1, Ordering::AcqRel);
        self.0.finished.notify_waiters();
    }
}

impl fmt::Debug for Connections {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Connections([credentials redacted])")
    }
}

impl Connections {
    /// Prepare clients without reading credentials, opening a browser, or making network requests.
    ///
    /// # Errors
    /// Returns an error if the local HTTP client cannot be initialized.
    #[cfg(target_os = "macos")]
    pub fn new() -> Result<Self, ProviderError> {
        Self::with_vault(Arc::new(credentials::keychain::Keychain)).map_err(BackendError::report)
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn with_vault(vault: Arc<dyn Vault>) -> Result<Self, BackendError> {
        let unavailable = |_| {
            failure(
                FailureKind::Other,
                "Halfstep could not initialize its network client.",
            )
        };
        let shared = crate::network::stream_client().map_err(unavailable)?;
        let http = shared.clone();
        let streams = shared.clone();
        let inference = shared.into();

        Ok(Self {
            inner: Arc::new(Inner {
                http,
                streams,
                inference,
                vault,
                auth_origin: crate::oauth::ISSUER.to_owned(),
                resource_origin: "https://api.openai.com/v1".to_owned(),
                openrouter_url: rig_core::providers::openai::wire::OPENROUTER
                    .base_url
                    .to_owned(),
                openrouter_zero_data_retention: AtomicBool::new(false),
                catalogs: RwLock::default(),
                cached_credentials: RwLock::default(),
                cached_identity_keys: RwLock::default(),
                credentials: Mutex::new(()),
                renewal: Mutex::new(()),
                pending_credentials: Arc::default(),
            }),
        })
    }

    /// The same connections, with the identity server at `origin`.
    #[cfg(test)]
    pub(crate) fn with_auth_origin(self, origin: String) -> Self {
        let inner = Arc::into_inner(self.inner).expect("connections are not shared yet");

        Self {
            inner: Arc::new(Inner {
                auth_origin: origin,
                ..inner
            }),
        }
    }

    /// Restore an account's cached catalog without contacting its provider.
    pub fn restore_catalog(
        &self,
        provider: Provider,
        account_id: Option<String>,
        models: Vec<AvailableModel>,
    ) {
        self.inner
            .catalogs
            .write()
            .unwrap()
            .insert((provider, account_id), models);
    }

    /// The loaded metadata for this exact provider, account, and model.
    pub fn model_metadata(
        &self,
        selection: &halfstep_core::ModelSelection,
    ) -> crate::ModelMetadata {
        let catalogs = self.inner.catalogs.read().unwrap();
        catalogs
            .iter()
            .find(|((provider, account), _)| {
                *provider == selection.provider
                    && account.as_deref() == selection.account_id.as_deref()
            })
            .and_then(|(_, models)| models.iter().find(|model| model.id == selection.model))
            .map(|model| model.metadata.clone())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn with_resource_origin(self, origin: String) -> Self {
        let inner = Arc::into_inner(self.inner).expect("connections are not shared yet");

        Self {
            inner: Arc::new(Inner {
                resource_origin: origin,
                ..inner
            }),
        }
    }

    /// Limits later OpenRouter requests to zero data retention providers, or lifts the limit.
    ///
    /// Each reply, title, summary, or suggestion reads this once, so a retry on another
    /// model keeps the limit its first attempt had.
    pub fn set_openrouter_zero_data_retention(&self, enabled: bool) {
        self.inner
            .openrouter_zero_data_retention
            .store(enabled, Ordering::Release);
    }

    fn openrouter_routing(&self) -> OpenRouterRouting {
        if self
            .inner
            .openrouter_zero_data_retention
            .load(Ordering::Acquire)
        {
            OpenRouterRouting::ZeroRetention
        } else {
            OpenRouterRouting::AccountDefault
        }
    }

    /// Wait for already-started credential writes and token renewal before shutting down the runtime.
    ///
    /// Stop inference before calling this method. A sign-in still waiting on the
    /// browser is not credential work, so it keeps running until the caller cancels it.
    pub async fn settle_credentials(&self) {
        loop {
            let finished = self.inner.pending_credentials.finished.notified();
            if self.inner.pending_credentials.count.load(Ordering::Acquire) == 0 {
                return;
            }
            finished.await;
        }
    }

    pub(crate) async fn credential_task<T: Send + 'static>(
        &self,
        future: impl Future<Output = Result<T, BackendError>> + Send + 'static,
    ) -> Result<T, BackendError> {
        self.inner
            .pending_credentials
            .count
            .fetch_add(1, Ordering::AcqRel);
        let completion = CredentialCompletion(Arc::clone(&self.inner.pending_credentials));

        tokio::spawn(async move {
            let _completion = completion;

            future.await
        })
        .await
        .map_err(|_| {
            failure(
                FailureKind::Interrupted,
                "Credential update was interrupted. Reconnect before sending.",
            )
        })?
    }

    pub(crate) async fn load_credentials(&self) -> Result<credentials::Credentials, BackendError> {
        if let Some(cached) = self.inner.cached_credentials.read().unwrap().saved() {
            return Ok(cached.clone());
        }

        let _guard = self.inner.credentials.lock().await;

        self.load_credentials_locked().await
    }

    /// Loads credentials while the caller already holds `self.inner.credentials`.
    pub(crate) async fn load_credentials_locked(
        &self,
    ) -> Result<credentials::Credentials, BackendError> {
        if let Some(cached) = self.inner.cached_credentials.read().unwrap().saved() {
            return Ok(cached.clone());
        }

        let saved = credentials::load(&self.inner.vault).await?;
        self.inner
            .cached_credentials
            .write()
            .unwrap()
            .replace(saved.clone());

        Ok(saved)
    }

    /// Saves credentials while the caller already holds `self.inner.credentials`.
    pub(crate) async fn save_credentials_locked(
        &self,
        saved: credentials::Credentials,
    ) -> Result<(), BackendError> {
        credentials::save(&self.inner.vault, saved.clone()).await?;
        self.inner
            .cached_credentials
            .write()
            .unwrap()
            .replace(saved);

        Ok(())
    }

    async fn load_credentials_or_report(&self) -> Result<credentials::Credentials, ProviderError> {
        self.load_credentials().await.map_err(BackendError::report)
    }

    /// Read only Halfstep's protected connection state, without contacting a provider.
    pub async fn status(&self, provider: Provider) -> Result<ConnectionStatus, ProviderError> {
        let saved = self.load_credentials_or_report().await?;

        Ok(status(&saved, provider))
    }

    /// Read all local connection metadata once when the user opens Connections.
    pub async fn overview(&self) -> Result<ConnectionOverview, ProviderError> {
        let saved = self.load_credentials_or_report().await?;

        Ok(ConnectionOverview {
            statuses: Provider::ALL.map(|provider| (provider, status(&saved, provider))),
            accounts: saved
                .accounts
                .iter()
                .map(|account| account_info(account, &saved))
                .collect(),
        })
    }

    /// Save an API key after the user explicitly chooses Save in Providers.
    ///
    /// This never verifies the key or submits a billed inference request.
    pub async fn save_api_key(
        &self,
        provider: Provider,
        key: String,
    ) -> Result<ConnectionStatus, ProviderError> {
        let name = api_key_name(provider).map_err(BackendError::report)?;
        let key = key.trim();

        if key.is_empty() || reqwest::header::HeaderValue::from_str(key).is_err() {
            return Err(failure(
                FailureKind::Configuration,
                "Enter a nonempty API key without line breaks.",
            )
            .report());
        }

        let key = key.to_owned();
        let connections = self.clone();
        self.credential_task(async move {
            let _guard = connections.inner.credentials.lock().await;
            let mut saved = connections.load_credentials_locked().await?;
            saved.api_keys.insert(name.into(), key);
            connections.save_credentials_locked(saved).await?;

            Ok(ConnectionStatus::ApiKeySaved)
        })
        .await
        .map_err(BackendError::report)
    }

    /// Remove the selected credential; ChatGPT also attempts renewable-session revocation.
    ///
    /// An unconfirmed remote revocation is reported after local tokens are cleared.
    pub async fn disconnect(&self, provider: Provider) -> Result<(), ProviderError> {
        let connections = self.clone();
        self.credential_task(async move {
            if provider == Provider::ChatGpt {
                return oauth::disconnect(&connections).await;
            }

            let _guard = connections.inner.credentials.lock().await;
            let mut saved = connections.load_credentials_locked().await?;
            saved.api_keys.remove(api_key_name(provider)?);

            connections.save_credentials_locked(saved).await
        })
        .await
        .map_err(BackendError::report)
    }

    /// List saved ChatGPT registrations without network access.
    pub async fn accounts(&self) -> Result<Vec<SavedAccount>, ProviderError> {
        let saved = self.load_credentials_or_report().await?;

        Ok(saved
            .accounts
            .iter()
            .map(|account| account_info(account, &saved))
            .collect())
    }

    /// Whether the first successful ChatGPT plan sign-in still needs its usage explanation.
    pub async fn needs_plan_notice(&self) -> Result<bool, ProviderError> {
        let saved = self.load_credentials_or_report().await?;

        Ok(!saved.plan_notice_acknowledged && status(&saved, Provider::ChatGpt).is_connected())
    }

    /// Remember that the user dismissed the first ChatGPT plan usage explanation.
    pub async fn acknowledge_plan_notice(&self) -> Result<(), ProviderError> {
        let connections = self.clone();
        self.credential_task(async move {
            let _guard = connections.inner.credentials.lock().await;
            let mut saved = connections.load_credentials_locked().await?;
            saved.plan_notice_acknowledged = true;

            connections.save_credentials_locked(saved).await
        })
        .await
        .map_err(BackendError::report)
    }

    /// Select a saved registration; model discovery remains an explicit separate action.
    pub async fn select_account(&self, id: &str) -> Result<ConnectionStatus, ProviderError> {
        let id = id.to_owned();
        let connections = self.clone();
        self.credential_task(async move {
            let _guard = connections.inner.credentials.lock().await;
            let mut saved = connections.load_credentials_locked().await?;
            if !saved.accounts.iter().any(|account| account.client_id == id) {
                return Err(failure(
                    FailureKind::Configuration,
                    "That ChatGPT connection is no longer saved.",
                ));
            }
            saved.active_client_id = Some(id);
            let selected = status(&saved, Provider::ChatGpt);
            connections.save_credentials_locked(saved).await?;

            Ok(selected)
        })
        .await
        .map_err(BackendError::report)
    }

    /// Start user-requested sign-in for the selected account, or register the first account.
    ///
    /// Open the returned URL in the system browser, then await `PendingLogin::finish`.
    pub async fn begin_chatgpt_login(&self) -> Result<oauth::PendingLogin, ProviderError> {
        oauth::begin(self, oauth::LoginChoice::Selected)
            .await
            .map_err(|error| error.during(Operation::SignIn).report())
    }

    /// Start a separate account/workspace registration without replacing the active account.
    pub async fn begin_add_chatgpt_account(&self) -> Result<oauth::PendingLogin, ProviderError> {
        oauth::begin(self, oauth::LoginChoice::New)
            .await
            .map_err(|error| error.during(Operation::SignIn).report())
    }

    /// Fetch a live catalog only in response to an explicit connect or model-selection action.
    pub async fn models(&self, provider: Provider) -> Result<Vec<AvailableModel>, ProviderError> {
        let account_id = if provider == Provider::ChatGpt {
            self.load_credentials_or_report().await?.active_client_id
        } else {
            None
        };

        let models = if provider == Provider::ChatGpt {
            oauth::models(self, account_id.as_deref()).await
        } else {
            match self.api_key(provider, self.credential_id(provider)).await {
                Ok(key) => crate::catalog::models(provider, &key, &self.inner.http).await,
                Err(error) => Err(error),
            }
        }
        .map_err(|error| error.during(Operation::ModelCatalog).report())?;
        self.restore_catalog(provider, account_id, models.clone());

        Ok(models)
    }

    /// The best available fast sibling, restricted to this connection's loaded catalog.
    pub fn suggestion_model(
        &self,
        chat: &halfstep_core::ModelSelection,
    ) -> halfstep_core::ModelSelection {
        let catalogs = self.inner.catalogs.read().unwrap();
        let models = catalogs
            .iter()
            .find(|((provider, account), _)| {
                *provider == chat.provider && account.as_deref() == chat.account_id.as_deref()
            })
            .map(|(_, models)| models.as_slice())
            .unwrap_or_default();

        suggestions::suggestion_model(chat, models)
    }

    async fn api_key(
        &self,
        provider: Provider,
        credential_id: Option<CredentialId>,
    ) -> Result<String, BackendError> {
        let name = api_key_name(provider)?;
        let expected = credential_id.ok_or_else(api_key_changed)?;
        let lookup = || {
            self.inner
                .cached_credentials
                .read()
                .unwrap()
                .api_key(name, expected)
        };

        if let Some(key) = lookup()? {
            return Ok(key);
        }

        self.load_credentials().await?;

        lookup()?.ok_or_else(missing_api_key)
    }
}

impl Backend for Connections {
    fn stream(&self, request: ChatRequest) -> BackendFuture<'_> {
        Box::pin(async move {
            if matches!(
                request.purpose,
                RequestPurpose::Title | RequestPurpose::Suggestion
            ) {
                return self.stream_fast_suggestion(request).await;
            }

            self.send_request(&request, false, self.openrouter_routing())
                .await
                .map_err(|error| error.during(Operation::Inference))
        })
    }

    fn credential_id(&self, provider: Provider) -> Option<CredentialId> {
        let name = api_key_name(provider).ok()?;

        self.inner
            .cached_credentials
            .read()
            .unwrap()
            .ids
            .get(name)
            .copied()
    }

    fn context_window(&self, selection: &halfstep_core::ModelSelection) -> Option<usize> {
        self.model_metadata(selection)
            .context_window
            .or_else(|| crate::context_window(selection))
    }

    /// Keep the original chat model so auxiliary routing can retry it if needed.
    fn title_model(
        &self,
        chat: &halfstep_core::ModelSelection,
    ) -> Option<halfstep_core::ModelSelection> {
        Some(chat.clone())
    }
}

impl Connections {
    async fn send_request(
        &self,
        request: &ChatRequest,
        auxiliary: bool,
        openrouter_routing: OpenRouterRouting,
    ) -> Result<halfstep_core::ChatStream, BackendError> {
        if request.selection.model.trim().is_empty() {
            return Err(failure(
                FailureKind::Configuration,
                "Choose a model in Providers before sending.",
            ));
        }
        let metadata = self.model_metadata(&request.selection);
        if request.selection.provider == Provider::ChatGpt {
            let account_id = request.selection.account_id.as_deref().ok_or_else(|| {
                failure(
                    FailureKind::Configuration,
                    "Choose a ChatGPT account and model in Providers before sending.",
                )
            })?;
            let token = oauth::access_token(self, account_id).await?;
            let body = if auxiliary {
                suggestions::responses_body(request)?
            } else {
                responses::reply_body(request, &metadata)?
            };

            return responses::stream_body(
                &self.inner.streams,
                &format!("{}/responses", self.inner.resource_origin),
                &token,
                body,
            )
            .await;
        }
        let key = self
            .api_key(request.selection.provider, request.credential_id)
            .await?;
        let completion = prepare_completion(request, auxiliary, &metadata)?;

        rig_backend::send(
            &request.selection,
            key,
            completion,
            &self.inner.inference,
            &self.inner.openrouter_url,
            openrouter_routing,
        )
    }

    async fn send_auxiliary(
        &self,
        request: &ChatRequest,
        openrouter_routing: OpenRouterRouting,
    ) -> Result<halfstep_core::ChatStream, BackendError> {
        self.send_request(request, true, openrouter_routing)
            .await
            .map_err(|error| error.during(Operation::Inference))
    }

    /// Streams a title or suggestion on exactly the requested model with reduced reasoning.
    ///
    /// # Errors
    /// Returns connection, authentication, request, or provider errors.
    pub async fn stream_suggestion(
        &self,
        request: ChatRequest,
    ) -> Result<halfstep_core::ChatStream, BackendError> {
        self.send_auxiliary(&request, self.openrouter_routing())
            .await
    }

    /// Uses an available fast sibling; an unavailable sibling retries once on the chat model.
    /// The retry is limited to model rejection before any output, on the same account.
    ///
    /// # Errors
    /// Returns connection, authentication, request, or provider errors.
    pub async fn stream_fast_suggestion(
        &self,
        request: ChatRequest,
    ) -> Result<halfstep_core::ChatStream, BackendError> {
        use futures_util::StreamExt;
        let suggested = self.suggestion_model(&request.selection);
        let different = suggested.model != request.selection.model;
        if !different {
            return self.stream_suggestion(request).await;
        }
        let mut fast = request.clone();
        fast.selection = suggested;
        let owner = self.clone();
        let routing = self.openrouter_routing();

        Ok(Box::pin(async_stream::try_stream! {
            let mut retried = false;
            let mut stream = match owner.send_auxiliary(&fast, routing).await {
                Ok(stream) => stream,
                Err(error) if error.kind() == FailureKind::ModelUnavailable => {
                    retried = true;
                    owner.send_auxiliary(&request, routing).await?
                }
                Err(error) => Err(error)?,
            };
            let mut received = false;
            while let Some(event) = stream.next().await {
                match event {
                    Err(error) if !received && !retried && error.kind() == FailureKind::ModelUnavailable => {
                        retried = true;
                        stream = owner.send_auxiliary(&request, routing).await?;
                    }
                    event => {
                        let event = event?;
                        received = true;
                        yield event;
                    }
                }
            }
        }))
    }
}

fn prepare_completion(
    request: &ChatRequest,
    auxiliary: bool,
    metadata: &crate::ModelMetadata,
) -> Result<rig_core::completion::CompletionRequest, BackendError> {
    let mut completion = if auxiliary {
        suggestions::completion(request, metadata)?
    } else {
        rig_backend::reply_completion(request, metadata)?
    };
    let short_auxiliary =
        auxiliary && completion.max_tokens == Some(suggestions::MAX_OUTPUT_TOKENS);
    let needs_cap = request.selection.provider == Provider::Anthropic && !short_auxiliary;
    if needs_cap && let Some(limit) = metadata.max_output_tokens {
        completion = completion.max_tokens(limit);
    }

    Ok(completion)
}

pub(crate) fn status(saved: &credentials::Credentials, provider: Provider) -> ConnectionStatus {
    if provider != Provider::ChatGpt {
        return if api_key_name(provider).is_ok_and(|key| saved.api_keys.contains_key(key)) {
            ConnectionStatus::ApiKeySaved
        } else {
            ConnectionStatus::Disconnected
        };
    }

    saved
        .accounts
        .iter()
        .find(|account| Some(&account.client_id) == saved.active_client_id.as_ref())
        .and_then(|account| {
            account
                .tokens
                .as_ref()
                .map(|tokens| ConnectionStatus::ChatGpt {
                    account: account_info(account, saved),
                    plan_enabled: tokens.plan_enabled(),
                })
        })
        .unwrap_or(ConnectionStatus::Disconnected)
}

fn account_info(account: &credentials::Account, saved: &credentials::Credentials) -> SavedAccount {
    let suffix = account
        .client_id
        .chars()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<String>();

    SavedAccount {
        id: account.client_id.clone(),
        label: format!(
            "{} ({suffix})",
            account.email.as_deref().unwrap_or("ChatGPT account")
        ),
        active: saved.active_client_id.as_ref() == Some(&account.client_id),
        connected: account.tokens.is_some(),
    }
}

fn api_key_name(provider: Provider) -> Result<&'static str, BackendError> {
    match provider {
        Provider::OpenAi => Ok("openai"),
        Provider::Anthropic => Ok("anthropic"),
        Provider::Gemini => Ok("gemini"),
        Provider::OpenRouter => Ok("openrouter"),
        Provider::ChatGpt => Err(failure(
            FailureKind::Configuration,
            "ChatGPT uses Continue with ChatGPT, not an API key.",
        )),
    }
}

fn api_key_changed() -> BackendError {
    failure(
        FailureKind::Configuration,
        "The API key for this request is no longer available. Check the key in Providers.",
    )
}

fn missing_api_key() -> BackendError {
    failure(
        FailureKind::Configuration,
        "Save an API key for the selected provider in Providers.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::tests::MemoryVault;

    #[test]
    fn live_metadata_drives_context_and_output_without_crossing_accounts() {
        let connections =
            Connections::with_vault(Arc::new(crate::credentials::tests::MemoryVault::default()))
                .unwrap();
        let mut request = crate::responses::tests::request();
        request.selection.provider = Provider::Anthropic;
        request.selection.model = "claude-fable-5-2".into();
        let metadata = crate::ModelMetadata {
            context_window: Some(2_000_000),
            max_output_tokens: Some(256_000),
            ..Default::default()
        };
        connections.restore_catalog(
            Provider::Anthropic,
            request.selection.account_id.clone(),
            vec![AvailableModel {
                id: request.selection.model.clone(),
                name: "Fable".into(),
                metadata: metadata.clone(),
            }],
        );

        assert_eq!(
            connections.context_window(&request.selection),
            Some(2_000_000)
        );
        assert_eq!(
            prepare_completion(&request, false, &metadata)
                .unwrap()
                .max_tokens,
            Some(256_000)
        );
        for provider in [Provider::OpenRouter, Provider::OpenAi] {
            request.selection.provider = provider;
            assert_eq!(
                prepare_completion(&request, false, &metadata)
                    .unwrap()
                    .max_tokens,
                None,
                "{provider:?} needs no output cap"
            );
        }
        request.selection.provider = Provider::Anthropic;

        request.selection.account_id = Some("different-account".into());
        assert_eq!(
            connections.context_window(&request.selection),
            Some(1_000_000)
        );
        assert_eq!(
            connections.suggestion_model(&request.selection),
            request.selection
        );
    }

    const ROUTER_REPLY: &str = "data: {\"id\":\"gen-1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    const ROUTER_PARTIAL: &str = "data: {\"id\":\"gen-1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hi\"},\"finish_reason\":null}]}\n\n";

    fn router_error(code: u16) -> String {
        serde_json::json!({"error": {"code": code, "message": "private-body-marker"}}).to_string()
    }

    /// Connections with only an OpenRouter key, sending to a loopback `url`.
    fn router_connections(url: String) -> Connections {
        let vault = MemoryVault::default();
        vault
            .0
            .lock()
            .unwrap()
            .api_keys
            .insert("openrouter".into(), "test-key".into());

        let mut connections = Connections::with_vault(Arc::new(vault)).unwrap();
        let inner = Arc::get_mut(&mut connections.inner).expect("new connections");
        inner.openrouter_url = url;
        inner.inference = crate::network::builder().no_proxy().build().unwrap().into();

        connections
    }

    fn assert_router_reply(events: &[Result<halfstep_core::StreamEvent, BackendError>]) {
        use halfstep_core::StreamEvent::{Completed, TextDelta};

        assert!(
            matches!(events, [Ok(TextDelta(text)), Ok(Completed)] if text == "Hi"),
            "{events:?}"
        );
    }

    fn router_request(connections: &Connections, purpose: RequestPurpose) -> ChatRequest {
        let mut request = crate::responses::tests::request();
        request.selection = halfstep_core::ModelSelection {
            provider: Provider::OpenRouter,
            model: "anthropic/claude-opus-5.5".into(),
            account_id: None,
            display_name: None,
        };
        request.purpose = purpose;
        request.credential_id = connections.credential_id(Provider::OpenRouter);

        request
    }

    #[tokio::test]
    async fn zero_data_retention_limits_every_openrouter_request_and_its_pdf_reading() {
        use futures_util::StreamExt;

        for enabled in [false, true] {
            for purpose in [
                RequestPurpose::Reply,
                RequestPurpose::Summary,
                RequestPurpose::Title,
                RequestPurpose::Suggestion,
            ] {
                for pdf in [false, true] {
                    let (url, server) =
                        oauth::tests::resource_server(vec![(200, ROUTER_REPLY.into())]).await;
                    let connections = router_connections(url);
                    let backend = connections.clone();
                    connections.set_openrouter_zero_data_retention(enabled);

                    let mut request = router_request(&connections, purpose);
                    if purpose == RequestPurpose::Reply {
                        request.web = halfstep_core::WebAccess::Search;
                    }

                    if pdf {
                        request.messages[1]
                            .images
                            .push(crate::images::tests::pdf_fixture());
                    }

                    let events: Vec<_> = backend.stream(request).await.unwrap().collect().await;
                    let body = server.await.unwrap().remove(0);

                    assert_router_reply(&events);
                    assert!(body.get("tools").is_none());
                    assert_eq!(
                        body.get("cache_control").is_some(),
                        purpose == RequestPurpose::Reply
                    );
                    assert_eq!(
                        body.get("provider").cloned(),
                        enabled
                            .then(|| serde_json::json!({"data_collection": "deny", "zdr": true})),
                        "{purpose:?}"
                    );
                    assert_eq!(
                        body.get("plugins").cloned(),
                        (enabled && pdf).then(|| {
                            serde_json::json!([{"id": "file-parser", "pdf": {"engine": "native"}}])
                        }),
                        "{purpose:?}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn a_fast_sibling_retry_keeps_the_zero_data_retention_it_started_with() {
        use futures_util::StreamExt;

        for purpose in [RequestPurpose::Title, RequestPurpose::Suggestion] {
            for failure in [
                (404, router_error(404)),
                (200, format!("data: {}\n\n", router_error(404))),
            ] {
                let (url, server) =
                    oauth::tests::resource_server(vec![failure, (200, ROUTER_REPLY.into())]).await;
                let connections = router_connections(url);
                connections.restore_catalog(
                    Provider::OpenRouter,
                    None,
                    vec![AvailableModel {
                        id: "anthropic/claude-haiku-5.5".into(),
                        name: "Haiku".into(),
                        metadata: Default::default(),
                    }],
                );
                connections.set_openrouter_zero_data_retention(true);
                let stream = connections
                    .stream(router_request(&connections, purpose))
                    .await
                    .unwrap();
                connections.set_openrouter_zero_data_retention(false);

                let events: Vec<_> = stream.collect().await;
                let bodies = server.await.unwrap();

                assert_router_reply(&events);
                assert_eq!(bodies[0]["model"], "anthropic/claude-haiku-5.5");
                assert_eq!(bodies[1]["model"], "anthropic/claude-opus-5.5");
                for body in bodies {
                    assert_eq!(
                        body["provider"],
                        serde_json::json!({"data_collection": "deny", "zdr": true})
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn unroutable_openrouter_requests_mention_zero_data_retention_only_while_it_is_on() {
        use futures_util::StreamExt;

        for (code, kind, retryable, routing) in [
            (404, FailureKind::ModelUnavailable, false, true),
            (503, FailureKind::ProviderUnavailable, true, true),
            (401, FailureKind::Authentication, false, false),
        ] {
            let streamed = format!("data: {}\n\n", router_error(code));
            for reply in [
                (code, router_error(code)),
                (200, streamed.clone()),
                (200, format!("{ROUTER_PARTIAL}{streamed}")),
            ] {
                for enabled in [false, true] {
                    let (url, server) = oauth::tests::resource_server(vec![reply.clone()]).await;
                    let connections = router_connections(url);
                    connections.set_openrouter_zero_data_retention(enabled);

                    let events: Vec<_> = connections
                        .stream(router_request(&connections, RequestPurpose::Reply))
                        .await
                        .unwrap()
                        .collect()
                        .await;
                    server.await.unwrap();
                    let error = events.last().unwrap().as_ref().unwrap_err();

                    assert_eq!(error.kind(), kind);
                    assert_eq!(error.is_retryable(), retryable);
                    assert_eq!(error.diagnostic().http_status, Some(code));
                    assert_eq!(
                        error.message().contains("zero data retention"),
                        enabled && routing,
                        "{error}"
                    );
                    assert!(!format!("{events:?}").contains("private-body-marker"));
                }
            }
        }
    }

    #[tokio::test]
    async fn explicitly_saved_keys_are_separate_and_removable() {
        let vault = Arc::new(MemoryVault::default());
        let connections = Connections::with_vault(vault.clone()).unwrap();
        assert!(vault.0.lock().unwrap().api_keys.is_empty());

        connections
            .save_api_key(Provider::OpenAi, "test-openai-key".into())
            .await
            .unwrap();
        connections
            .save_api_key(Provider::Anthropic, "test-anthropic-key".into())
            .await
            .unwrap();

        assert_eq!(
            connections.status(Provider::OpenAi).await.unwrap(),
            ConnectionStatus::ApiKeySaved
        );
        assert_eq!(
            connections.status(Provider::ChatGpt).await.unwrap(),
            ConnectionStatus::Disconnected
        );
        assert_eq!(
            connections.status(Provider::OpenRouter).await.unwrap(),
            ConnectionStatus::Disconnected
        );
        assert!(
            connections
                .save_api_key(Provider::ChatGpt, "invalid-route".into())
                .await
                .is_err()
        );
        assert!(!format!("{connections:?}").contains("test-openai-key"));

        connections.disconnect(Provider::OpenAi).await.unwrap();

        assert_eq!(
            connections.status(Provider::OpenAi).await.unwrap(),
            ConnectionStatus::Disconnected
        );
        assert_eq!(
            connections.status(Provider::Anthropic).await.unwrap(),
            ConnectionStatus::ApiKeySaved
        );
    }

    #[tokio::test]
    async fn requests_reject_stale_credentials_even_if_the_same_key_is_saved_again() {
        let mut saved = credentials::Credentials::default();
        saved.api_keys.insert("openai".into(), "old-key".into());
        let vault = MemoryVault(std::sync::Mutex::new(saved));
        let connections = Connections::with_vault(Arc::new(vault)).unwrap();
        let provider = Provider::OpenAi;
        let initial = connections.credential_id(provider);
        assert_eq!(
            connections.api_key(provider, initial).await.unwrap(),
            "old-key"
        );

        connections
            .save_api_key(Provider::Anthropic, "anthropic-key".into())
            .await
            .unwrap();
        connections
            .save_api_key(provider, "old-key".into())
            .await
            .unwrap();
        assert_eq!(
            connections.api_key(provider, initial).await.unwrap(),
            "old-key"
        );

        connections
            .save_api_key(provider, "new-key".into())
            .await
            .unwrap();
        let replacement = connections.credential_id(provider);
        assert_eq!(
            connections.api_key(provider, replacement).await.unwrap(),
            "new-key"
        );
        assert!(connections.api_key(provider, initial).await.is_err());

        connections.disconnect(provider).await.unwrap();
        connections
            .save_api_key(provider, "new-key".into())
            .await
            .unwrap();

        let mut request = crate::responses::tests::request();
        request.selection.provider = provider;
        request.selection.model = "gpt-4.1".into();
        request.selection.account_id = None;
        request.messages.clear();

        for credential_id in [None, initial, replacement] {
            request.credential_id = credential_id;
            let Err(error) = connections.stream(request.clone()).await else {
                panic!("an unbound or stale request started");
            };
            assert_eq!(error.kind(), FailureKind::Configuration);
            assert_eq!(error.message(), api_key_changed().message());
        }
    }

    #[tokio::test]
    async fn canceling_a_save_waiter_does_not_release_the_write_lock_or_lose_another_key() {
        use std::sync::{Condvar, Mutex as SyncMutex, atomic::AtomicBool};

        struct SlowVault {
            memory: MemoryVault,
            first: AtomicBool,
            started: Notify,
            release: (SyncMutex<bool>, Condvar),
        }

        impl Vault for SlowVault {
            fn load(&self) -> Result<credentials::Credentials, BackendError> {
                self.memory.load()
            }

            fn save(&self, credentials: &credentials::Credentials) -> Result<(), BackendError> {
                if self.first.swap(false, Ordering::AcqRel) {
                    self.started.notify_one();
                    let (lock, ready) = &self.release;
                    let mut released = lock.lock().unwrap();
                    while !*released {
                        released = ready.wait(released).unwrap();
                    }
                }

                self.memory.save(credentials)
            }
        }

        let vault = Arc::new(SlowVault {
            memory: MemoryVault::default(),
            first: AtomicBool::new(true),
            started: Notify::new(),
            release: (SyncMutex::new(false), Condvar::new()),
        });
        let connections = Connections::with_vault(vault.clone()).unwrap();
        let writer = connections.clone();
        let first = tokio::spawn(async move {
            writer
                .save_api_key(Provider::OpenAi, "first-key".into())
                .await
        });
        vault.started.notified().await;
        first.abort();
        let writer = connections.clone();
        let second = tokio::spawn(async move {
            writer
                .save_api_key(Provider::Anthropic, "second-key".into())
                .await
        });
        tokio::task::yield_now().await;
        let waiter = connections.clone();
        let settling = tokio::spawn(async move { waiter.settle_credentials().await });
        tokio::task::yield_now().await;

        assert!(
            !second.is_finished(),
            "the first transaction must keep its credential lock"
        );
        assert!(
            !settling.is_finished(),
            "shutdown must wait for the pending write"
        );

        *vault.release.0.lock().unwrap() = true;
        vault.release.1.notify_one();
        second.await.unwrap().unwrap();
        settling.await.unwrap();

        let saved = vault.memory.load().unwrap();
        assert_eq!(saved.api_keys["openai"], "first-key");
        assert_eq!(saved.api_keys["anthropic"], "second-key");
    }

    #[tokio::test]
    async fn inference_failures_are_categorized_and_tagged_without_network_access() {
        use halfstep_core::{FailureKind, ModelSelection};

        let connections = Connections::with_vault(Arc::new(MemoryVault::default())).unwrap();
        let mut request = crate::responses::tests::request();
        request.selection = ModelSelection {
            provider: Provider::Anthropic,
            model: "fixture-model".into(),
            account_id: None,
            display_name: None,
        };
        request.credential_id = connections.credential_id(Provider::Anthropic);

        let Err(error) = connections.stream(request).await else {
            panic!("no API key is saved");
        };

        assert_eq!(error.kind(), FailureKind::Configuration);
        assert_eq!(error.message(), missing_api_key().message());
        assert_eq!(error.diagnostic().operation, Some(Operation::Inference));
        assert_eq!(
            ProviderError::from(error.clone()).message,
            error.message(),
            "the Connections error keeps the same wording"
        );
    }

    #[tokio::test]
    async fn connection_boundary_emits_one_keychain_diagnostic_without_mock_secret_data() {
        use std::io::{self, Write};
        use std::sync::Mutex as SyncMutex;
        use tracing::instrument::WithSubscriber as _;

        struct FailingVault;

        impl Vault for FailingVault {
            fn load(&self) -> Result<credentials::Credentials, BackendError> {
                Err(BackendError::new(
                    FailureKind::Credentials,
                    "sk-secret-marker private-user-marker https://private.invalid/callback",
                )
                .during(Operation::Keychain)
                .with_os_status(-25293)
                .with_provider_code("private-provider-code-marker"))
            }

            fn save(&self, _: &credentials::Credentials) -> Result<(), BackendError> {
                panic!("overview must never write credentials");
            }
        }

        #[derive(Clone)]
        struct Capture(Arc<SyncMutex<Vec<u8>>>);

        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0
                    .lock()
                    .expect("capture lock")
                    .extend_from_slice(bytes);

                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let output = Arc::new(SyncMutex::new(Vec::new()));
        let writer = Capture(Arc::clone(&output));
        // Keep both contexts registered so another test cannot cache this callsite
        // as disabled through tracing's single-dispatcher fast path.
        let _unsubscribed = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let subscriber = tracing::Dispatch::new(
            tracing_subscriber::fmt()
                .with_ansi(false)
                .without_time()
                .with_writer(move || writer.clone())
                .finish(),
        );
        // A parallel test can initialize the shared callsite without a subscriber.
        std::thread::spawn(|| {
            let _ = BackendError::new(FailureKind::Other, "unsubscribed-test-marker").report();
        })
        .join()
        .expect("unsubscribed fixture thread");
        let connections = Connections::with_vault(Arc::new(FailingVault)).expect("offline client");

        let _error = connections
            .overview()
            .with_subscriber(subscriber)
            .await
            .expect_err("synthetic credential failure");
        let output = String::from_utf8(output.lock().expect("capture lock").clone())
            .expect("UTF-8 diagnostic");

        assert_eq!(
            output.lines().count(),
            1,
            "one event at the public Connections boundary"
        );
        for expected in [
            "halfstep::diagnostics",
            "kind=Credentials",
            "retryable=false",
            "operation=Keychain",
            "os_status=-25293",
            "provider_code=Unrecognized",
        ] {
            assert!(output.contains(expected), "missing {expected}: {output}");
        }
        for marker in [
            "sk-secret-marker",
            "private-user-marker",
            "private.invalid",
            "private-provider-code-marker",
        ] {
            assert!(
                !output.contains(marker),
                "diagnostics exposed {marker}: {output}"
            );
        }
    }
}
