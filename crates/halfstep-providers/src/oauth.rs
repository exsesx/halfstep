use std::{
    borrow::Cow,
    fmt,
    str::FromStr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use halfstep_core::{BackendError, FailureKind, Operation, Provider, ProviderCode, ProviderError};
use openidconnect::{
    ClientId, CsrfToken, IssuerUrl, Nonce, PkceCodeChallenge, PkceCodeVerifier,
    core::{CoreIdToken, CoreIdTokenVerifier, CoreJsonWebKeySet},
};
use serde::Deserialize;
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};
use url::Url;

use crate::{
    AvailableModel, ConnectionStatus, Connections, connections,
    credentials::{self, Account, PLAN_SCOPE, Tokens},
    failure, network_failure,
    responses::api_error,
};

pub(crate) const ISSUER: &str = "https://auth.openai.com";
const AUTHORIZE: &str = "https://auth.openai.com/api/accounts/authorize";
const TOKEN_PATH: &str = "/api/accounts/oauth/token";
const RESOURCE: &str = "https://api.openai.com/v1";
const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const DYNAMIC_CLIENT: &str = "dynamic_agent_client";
/// Seconds an access token is trusted when the token response omits `expires_in`.
const DEFAULT_TOKEN_LIFETIME: u64 = 300;
/// Callback sockets read at once; further connections wait in the listener's backlog.
const CALLBACK_READ_LIMIT: usize = 16;
/// How long a silent callback socket, such as a browser preconnect, may hold a read slot.
const CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) enum LoginChoice {
    Selected,
    New,
}

/// A single browser sign-in attempt, canceled by dropping it or its finish future.
pub struct PendingLogin {
    /// Open only in the system browser; this URL can contain a sensitive identity hint.
    pub authorization_url: String,
    listener: TcpListener,
    connections: Connections,
    redirect_uri: String,
    state: CsrfToken,
    nonce: Nonce,
    verifier: PkceCodeVerifier,
    previous: Option<Account>,
}

impl fmt::Debug for PendingLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PendingLogin([authorization details redacted])")
    }
}

impl PendingLogin {
    /// Wait for the loopback callback, validate identity and scopes, then save in Keychain.
    ///
    /// Times out after ten minutes. Dropping the future closes the callback listener.
    ///
    /// # Errors
    /// Returns a presentable failure; no saved connection changes unless sign-in completes.
    pub async fn finish(self) -> Result<ConnectionStatus, ProviderError> {
        self.complete()
            .await
            .map_err(|error| error.during(Operation::SignIn).report())
    }

    async fn complete(self) -> Result<ConnectionStatus, BackendError> {
        let callback = tokio::time::timeout(Duration::from_secs(600), self.callback())
            .await
            .map_err(|_| {
                failure(
                    FailureKind::Authentication,
                    "ChatGPT sign-in timed out. Continue with ChatGPT to try again.",
                )
            })??;
        let token = token_request(
            &self.connections,
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &callback.client_id),
                ("code", &callback.code),
                ("code_verifier", self.verifier.secret()),
                ("redirect_uri", &self.redirect_uri),
                ("resource", RESOURCE),
            ],
        )
        .await?;
        let id_token = token.id_token.as_deref().ok_or_else(|| {
            failure(
                FailureKind::Authentication,
                "ChatGPT did not return an identity token. Sign in again.",
            )
        })?;
        let identity = validate_identity(
            &self.connections,
            id_token,
            &callback.client_id,
            &self.nonce,
            NoncePolicy::Required,
        )
        .await
        .map_err(|error| error.during(Operation::IdentityVerification))?;
        if self
            .previous
            .as_ref()
            .is_some_and(|account| account.subject != identity.subject)
        {
            return Err(failure(
                FailureKind::Authentication,
                "ChatGPT returned a different account. Use Add account to connect it separately.",
            ));
        }

        let tokens = token.into_tokens(self.nonce.secret().to_owned(), None)?;
        let account = Account {
            client_id: callback.client_id,
            subject: identity.subject,
            email: identity.email,
            tokens: Some(tokens),
        };
        let connections = self.connections.clone();
        self.connections
            .credential_task(async move {
                let _guard = connections.inner.credentials.lock().await;
                let mut saved = connections.load_credentials_locked().await?;
                saved.active_client_id = Some(account.client_id.clone());

                if let Some(existing) = saved
                    .accounts
                    .iter_mut()
                    .find(|existing| existing.client_id == account.client_id)
                {
                    if existing.subject != account.subject {
                        return Err(failure(
                            FailureKind::Authentication,
                            "The saved registration belongs to another ChatGPT identity. \
                            Add the account separately.",
                        ));
                    }

                    *existing = account;
                } else {
                    saved.accounts.push(account);
                }

                let status = connections::status(&saved, Provider::ChatGpt);
                connections.save_credentials_locked(saved).await?;

                Ok(status)
            })
            .await
    }

    async fn callback(&self) -> Result<Callback, BackendError> {
        let mut reads = JoinSet::new();

        loop {
            let read = tokio::select! {
                accepted = self.listener.accept(), if reads.len() < CALLBACK_READ_LIMIT => {
                    let (socket, peer) = accepted.map_err(|_| {
                        failure(
                            FailureKind::Interrupted,
                            "The sign-in callback listener stopped. Try again.",
                        )
                    })?;

                    if peer.ip().is_loopback() {
                        reads.spawn(read_callback_request(socket));
                    }

                    continue;
                }
                Some(read) = reads.join_next() => read,
            };

            let Ok(Some((mut socket, request))) = read else {
                continue;
            };

            let parsed = std::str::from_utf8(&request).ok().and_then(|request| {
                parse_callback(
                    request,
                    &self.redirect_uri,
                    self.state.secret(),
                    self.previous
                        .as_ref()
                        .map(|account| account.client_id.as_str()),
                )
            });
            let (status, body) = match &parsed {
                Some(Ok(_)) => (
                    "200 OK",
                    "Sign-in received. Return to Halfstep to finish connecting.",
                ),
                Some(Err(_)) => (
                    "200 OK",
                    "Sign-in did not finish. Return to Halfstep for details.",
                ),
                None => (
                    "400 Bad Request",
                    "Sign-in could not be verified. Return to Halfstep and try again.",
                ),
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ =
                tokio::time::timeout(Duration::from_secs(1), socket.write_all(reply.as_bytes()))
                    .await;
            let _ = socket.shutdown().await;
            if let Some(result) = parsed {
                return result;
            }
        }
    }
}

pub(crate) async fn begin(
    connections: &Connections,
    choice: LoginChoice,
) -> Result<PendingLogin, BackendError> {
    let owner = connections.clone();
    let (host_id, previous) = connections
        .credential_task(async move {
            let _guard = owner.inner.credentials.lock().await;
            let mut saved = owner.load_credentials_locked().await?;
            let previous = match choice {
                LoginChoice::New => None,
                LoginChoice::Selected => saved
                    .accounts
                    .iter()
                    .find(|account| Some(&account.client_id) == saved.active_client_id.as_ref())
                    .cloned(),
            };

            if let Some(host_id) = saved.host_id.clone() {
                return Ok((host_id, previous));
            }

            let host_id = format!("urn:uuid:{}", uuid::Uuid::new_v4());
            saved.host_id = Some(host_id.clone());
            owner.save_credentials_locked(saved).await?;

            Ok((host_id, previous))
        })
        .await?;
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|_| {
            failure(
                FailureKind::Other,
                "Halfstep could not open a local sign-in callback. Try again.",
            )
        })?;
    let address = listener.local_addr().map_err(|_| {
        failure(
            FailureKind::Other,
            "The sign-in callback address could not be read.",
        )
    })?;
    let redirect_uri = format!("http://127.0.0.1:{}/auth/callback", address.port());
    let state = CsrfToken::new_random();
    let nonce = Nonce::new_random();
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let mut url = Url::parse(AUTHORIZE).map_err(|_| {
        failure(
            FailureKind::Other,
            "The ChatGPT sign-in address is invalid.",
        )
    })?;
    {
        let mut query = url.query_pairs_mut();
        query.extend_pairs([
            (
                "client_id",
                previous
                    .as_ref()
                    .map_or(DYNAMIC_CLIENT, |account| account.client_id.as_str()),
            ),
            ("ext_agent_host_id", host_id.as_str()),
            ("response_type", "code"),
            ("redirect_uri", &redirect_uri),
            ("scope", SCOPES),
            ("resource", RESOURCE),
            ("state", state.secret()),
            ("nonce", nonce.secret()),
            ("code_challenge_method", "S256"),
            ("code_challenge", challenge.as_str()),
        ]);
        if let Some(account) = &previous {
            if let Some(tokens) = &account.tokens
                && !tokens.plan_enabled()
            {
                query.append_pair("prompt", "consent");
            }
            if let Some(email) = &account.email {
                query.append_pair("login_hint", email);
            }
        } else {
            query.append_pair("agent_name_hint", "Halfstep");
        }
    }

    Ok(PendingLogin {
        authorization_url: url.into(),
        listener,
        connections: connections.clone(),
        redirect_uri,
        state,
        nonce,
        verifier,
        previous,
    })
}

/// Only complete headers reach the sign-in attempt. Idle and incomplete sockets close silently.
async fn read_callback_request(mut socket: TcpStream) -> Option<(TcpStream, Vec<u8>)> {
    tokio::time::timeout(CALLBACK_READ_TIMEOUT, async move {
        let mut input = (&mut socket).take(8192);
        let mut request = Vec::with_capacity(1024);

        while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            if input.read_buf(&mut request).await.ok()? == 0 {
                return None;
            }
        }

        Some((socket, request))
    })
    .await
    .ok()?
}

struct Callback {
    code: String,
    client_id: String,
}

/// Reads one loopback request. `None` means it does not carry this attempt's state, so it
/// is ignored; once the state matches, the request is the provider's answer and an error
/// ends the attempt.
fn parse_callback(
    request: &str,
    redirect_uri: &str,
    state: &str,
    previous_client: Option<&str>,
) -> Option<Result<Callback, BackendError>> {
    let mut line = request.lines().next()?.split_whitespace();
    if line.next() != Some("GET") {
        return None;
    }
    let base = Url::parse(redirect_uri).ok()?;
    let url = base.join(line.next()?).ok()?;
    if url.origin() != base.origin() || url.path() != "/auth/callback" {
        return None;
    }
    let pairs = url.query_pairs().collect::<Vec<_>>();
    if query_field(&pairs, "state").ok()?.as_deref() != Some(state) {
        return None;
    }

    Some(matched_callback(&pairs, previous_client))
}

fn query_field(pairs: &[(Cow<str>, Cow<str>)], name: &str) -> Result<Option<String>, BackendError> {
    let values = pairs
        .iter()
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value.to_string())
        .collect::<Vec<_>>();
    if values.len() > 1 {
        return Err(failure(
            FailureKind::Authentication,
            "The sign-in callback contained duplicate fields.",
        ));
    }

    Ok(values.into_iter().next())
}

fn matched_callback(
    pairs: &[(Cow<str>, Cow<str>)],
    previous_client: Option<&str>,
) -> Result<Callback, BackendError> {
    let field = |name| query_field(pairs, name);
    if field("error")?.is_some() {
        return Err(failure(
            FailureKind::Authentication,
            "ChatGPT sign-in was declined or canceled. No connection was changed.",
        ));
    }
    let returned_client = field("client_id")?;
    let client_id = match (previous_client, returned_client) {
        (Some(previous), Some(returned)) if returned != previous => {
            return Err(failure(
                FailureKind::Authentication,
                "ChatGPT returned a different registration. No connection was changed.",
            ));
        }
        (Some(previous), _) => previous.to_owned(),
        (None, Some(returned)) if !returned.is_empty() && returned != DYNAMIC_CLIENT => returned,
        _ => {
            return Err(failure(
                FailureKind::Authentication,
                "ChatGPT did not issue a client registration. Continue with ChatGPT again.",
            ));
        }
    };
    let code = field("code")?
        .filter(|code| !code.is_empty())
        .ok_or_else(|| {
            failure(
                FailureKind::Authentication,
                "ChatGPT did not return an authorization code.",
            )
        })?;

    Ok(Callback { code, client_id })
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    jwks_uri: String,
    revocation_endpoint: Option<String>,
}

async fn discovery(connections: &Connections) -> Result<Discovery, BackendError> {
    let response = connections
        .inner
        .http
        .get(format!(
            "{}/.well-known/openid-configuration",
            connections.inner.auth_origin
        ))
        .send()
        .await
        .map_err(|error| network_failure(&error))?;
    if !response.status().is_success() {
        return Err(failure(
            FailureKind::ProviderUnavailable,
            "OpenAI's identity configuration is unavailable. Try signing in again later.",
        ));
    }
    let discovery: Discovery = response.json().await.map_err(|_| {
        failure(
            FailureKind::MalformedResponse,
            "OpenAI returned an invalid identity configuration.",
        )
    })?;
    if discovery.issuer != ISSUER || !trusted_identity_url(connections, &discovery.jwks_uri) {
        return Err(failure(
            FailureKind::Authentication,
            "OpenAI's identity configuration could not be verified.",
        ));
    }

    Ok(discovery)
}

/// Whether `value` is served by the identity server itself, with no credentials in it.
fn trusted_identity_url(connections: &Connections, value: &str) -> bool {
    let Ok(origin) = Url::parse(&connections.inner.auth_origin) else {
        return false;
    };

    Url::parse(value).is_ok_and(|url| {
        url.scheme() == origin.scheme()
            && url.host_str() == origin.host_str()
            && url.port_or_known_default() == origin.port_or_known_default()
            && url.username().is_empty()
            && url.password().is_none()
    })
}

struct Identity {
    subject: String,
    email: Option<String>,
}

enum NoncePolicy {
    Required,
    Refresh,
}

async fn validate_identity(
    connections: &Connections,
    raw: &str,
    client_id: &str,
    nonce: &Nonce,
    policy: NoncePolicy,
) -> Result<Identity, BackendError> {
    let keys = identity_keys(connections).await?;

    verify_identity(raw, client_id, nonce, policy, keys)
}

const IDENTITY_KEYS_TTL: Duration = Duration::from_secs(3600);

async fn identity_keys(connections: &Connections) -> Result<CoreJsonWebKeySet, BackendError> {
    if let Some((fetched_at, keys)) = connections
        .inner
        .cached_identity_keys
        .read()
        .unwrap()
        .as_ref()
        && fetched_at.elapsed() < IDENTITY_KEYS_TTL
    {
        return Ok(keys.clone());
    }

    fetch_identity_keys(connections).await
}

async fn fetch_identity_keys(connections: &Connections) -> Result<CoreJsonWebKeySet, BackendError> {
    let discovery = discovery(connections).await?;
    let response = connections
        .inner
        .http
        .get(discovery.jwks_uri)
        .send()
        .await
        .map_err(|error| network_failure(&error))?;
    if !response.status().is_success() {
        return Err(failure(
            FailureKind::ProviderUnavailable,
            "OpenAI's identity verification keys are unavailable. Try again later.",
        ));
    }

    let keys: CoreJsonWebKeySet = response.json().await.map_err(|_| {
        failure(
            FailureKind::MalformedResponse,
            "OpenAI returned invalid identity verification keys.",
        )
    })?;
    *connections.inner.cached_identity_keys.write().unwrap() =
        Some((std::time::Instant::now(), keys.clone()));

    Ok(keys)
}

fn verify_identity(
    raw: &str,
    client_id: &str,
    nonce: &Nonce,
    policy: NoncePolicy,
    keys: CoreJsonWebKeySet,
) -> Result<Identity, BackendError> {
    let issuer = IssuerUrl::new(ISSUER.into())
        .map_err(|_| failure(FailureKind::Other, "The OpenAI identity issuer is invalid."))?;
    let verifier =
        CoreIdTokenVerifier::new_public_client(ClientId::new(client_id.into()), issuer, keys);
    let token = CoreIdToken::from_str(raw).map_err(|_| {
        failure(
            FailureKind::MalformedResponse,
            "ChatGPT returned an unreadable identity token.",
        )
    })?;
    let claims = token
        .claims(&verifier, |actual: Option<&Nonce>| {
            if actual.is_some_and(|actual| actual.secret() == nonce.secret())
                || (matches!(policy, NoncePolicy::Refresh) && actual.is_none())
            {
                Ok(())
            } else {
                Err("The identity token nonce did not match.".into())
            }
        })
        .map_err(|_| {
            failure(
                FailureKind::Authentication,
                "ChatGPT's identity token could not be verified. Sign in again.",
            )
        })?;
    if claims.subject().as_str().is_empty() {
        return Err(failure(
            FailureKind::Authentication,
            "ChatGPT returned an empty account identity.",
        ));
    }

    Ok(Identity {
        subject: claims.subject().as_str().into(),
        email: claims.email().map(|email| email.as_str().into()),
    })
}

#[derive(Deserialize)]
struct TokenResponse {
    #[serde(default)]
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    token_type: Option<String>,
    expires_in: Option<u64>,
    scope: Option<String>,
}

impl TokenResponse {
    fn into_tokens(self, nonce: String, old: Option<&Tokens>) -> Result<Tokens, BackendError> {
        if !self.access_token.is_empty()
            && !self
                .token_type
                .as_deref()
                .is_some_and(|kind| kind.eq_ignore_ascii_case("bearer"))
        {
            return Err(failure(
                FailureKind::MalformedResponse,
                "ChatGPT returned an unsupported token type.",
            ));
        }
        let scopes = self
            .scope
            .map(|scope| scope.split_whitespace().map(str::to_owned).collect())
            .unwrap_or_else(|| old.map(|tokens| tokens.scopes.clone()).unwrap_or_default());
        let id_token = self
            .id_token
            .or_else(|| old.map(|tokens| tokens.id_token.clone()))
            .ok_or_else(|| {
                failure(
                    FailureKind::Authentication,
                    "ChatGPT did not return an identity token.",
                )
            })?;
        if scopes.iter().any(|scope| scope == PLAN_SCOPE) && self.access_token.is_empty() {
            return Err(failure(
                FailureKind::Authentication,
                "ChatGPT granted plan access but did not return an access token. Sign in again.",
            ));
        }

        Ok(Tokens {
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            id_token,
            nonce,
            scopes,
            expires_at: now().saturating_add(self.expires_in.unwrap_or(DEFAULT_TOKEN_LIFETIME)),
        })
    }
}

async fn token_request(
    connections: &Connections,
    form: &[(&str, &str)],
) -> Result<TokenResponse, BackendError> {
    let response = connections
        .inner
        .http
        .post(format!("{}{TOKEN_PATH}", connections.inner.auth_origin))
        .form(form)
        .send()
        .await
        .map_err(|error| network_failure(&error).during(Operation::TokenExchange))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.json::<Value>().await.unwrap_or(Value::Null);
        let code = body
            .get("error")
            .and_then(Value::as_str)
            .or_else(|| body.pointer("/error/code").and_then(Value::as_str));

        return Err(api_error(Some(status.as_u16()), code).during(Operation::TokenExchange));
    }

    response.json().await.map_err(|_| {
        failure(
            FailureKind::MalformedResponse,
            "ChatGPT returned an invalid token response. Sign in again.",
        )
        .during(Operation::TokenExchange)
    })
}

pub(crate) async fn access_token(
    connections: &Connections,
    account_id: &str,
) -> Result<String, BackendError> {
    if let Some(cached) = connections.inner.cached_credentials.read().unwrap().saved()
        && let Some(account) = cached
            .accounts
            .iter()
            .find(|account| account.client_id == account_id)
        && let Some(tokens) = account.tokens.as_ref()
        && tokens.plan_enabled()
        && tokens.expires_at > now().saturating_add(60)
    {
        return Ok(tokens.access_token.clone());
    }

    let owner = connections.clone();
    let account_id = account_id.to_owned();

    connections
        .credential_task(async move { renew_access_token(&owner, &account_id).await })
        .await
}

async fn renew_access_token(
    connections: &Connections,
    account_id: &str,
) -> Result<String, BackendError> {
    let _renewal = connections.inner.renewal.lock().await;
    let account = {
        let _guard = connections.inner.credentials.lock().await;
        connections
            .load_credentials_locked()
            .await?
            .accounts
            .into_iter()
            .find(|account| account.client_id == account_id)
            .ok_or_else(|| {
                failure(
                    FailureKind::Configuration,
                    "This message's ChatGPT account is no longer saved. \
                    Choose an account and model, then resume.",
                )
            })?
    };
    let old = account.tokens.as_ref().ok_or_else(|| {
        failure(
            FailureKind::Authentication,
            "This ChatGPT account is signed out. Continue with ChatGPT again.",
        )
    })?;
    if !old.plan_enabled() {
        return Err(failure(
            FailureKind::Permission,
            "ChatGPT plan usage is not enabled. Continue with ChatGPT again and grant plan access.",
        ));
    }
    if old.expires_at > now().saturating_add(60) {
        return Ok(old.access_token.clone());
    }
    let refresh = old.refresh_token.as_deref().ok_or_else(|| {
        failure(
            FailureKind::Authentication,
            "This ChatGPT session cannot renew. Continue with ChatGPT again.",
        )
    })?;
    let mut exchanged = false;
    let result = crate::network::bounded(async {
        let keys = identity_keys(connections)
            .await
            .map_err(|error| error.during(Operation::IdentityVerification))?;
        let response = token_request(
            connections,
            &[
                ("grant_type", "refresh_token"),
                ("client_id", &account.client_id),
                ("refresh_token", refresh),
                ("resource", RESOURCE),
            ],
        )
        .await?;
        exchanged = true;
        if response.refresh_token.is_none() {
            return Err(failure(
                FailureKind::Authentication,
                "ChatGPT did not return its replacement refresh token. Sign in again.",
            ));
        }
        if let Some(id_token) = &response.id_token {
            let identity = match verify_identity(
                id_token,
                &account.client_id,
                &Nonce::new(old.nonce.clone()),
                NoncePolicy::Refresh,
                keys,
            ) {
                Ok(identity) => identity,
                Err(_) => {
                    let fresh = fetch_identity_keys(connections)
                        .await
                        .map_err(|error| error.during(Operation::IdentityVerification))?;
                    verify_identity(
                        id_token,
                        &account.client_id,
                        &Nonce::new(old.nonce.clone()),
                        NoncePolicy::Refresh,
                        fresh,
                    )
                    .map_err(|error| error.during(Operation::IdentityVerification))?
                }
            };
            if identity.subject != account.subject {
                return Err(failure(
                    FailureKind::Authentication,
                    "ChatGPT token renewal changed account identity. Sign in again.",
                ));
            }
        }

        response.into_tokens(old.nonce.clone(), Some(old))
    })
    .await;
    let _guard = connections.inner.credentials.lock().await;
    let mut saved = match credentials::load(&connections.inner.vault).await {
        Ok(saved) => saved,
        Err(error) => {
            let tokens = result?;
            tracing::warn!(diagnostic = ?error.diagnostic(), "renewed credentials could not be saved");

            return usable_token(&tokens);
        }
    };
    let current = saved
        .accounts
        .iter_mut()
        .find(|current| current.client_id == account_id)
        .filter(|current| {
            current.tokens.as_ref().is_some_and(|tokens| {
                tokens.refresh_token == old.refresh_token && tokens.access_token == old.access_token
            })
        });
    let Some(current) = current else {
        return Err(failure(
            FailureKind::Interrupted,
            "The ChatGPT connection changed during renewal. Try again with the selected account.",
        ));
    };
    let tokens = match result {
        Ok(tokens) => tokens,
        Err(error) => {
            if exchanged
                || (error.kind() == FailureKind::MalformedResponse
                    && error.diagnostic().operation == Some(Operation::TokenExchange))
                || error
                    .diagnostic()
                    .provider_code
                    .is_some_and(ProviderCode::ends_session)
            {
                current.tokens = None;
                connections.save_credentials_locked(saved).await?;
            }

            return Err(error);
        }
    };
    let token = usable_token(&tokens);
    current.tokens = Some(tokens);
    if let Err(error) = connections.save_credentials_locked(saved).await {
        *connections.inner.cached_credentials.write().unwrap() = Default::default();
        tracing::warn!(diagnostic = ?error.diagnostic(), "renewed credentials could not be saved");
    }

    token
}

fn usable_token(tokens: &Tokens) -> Result<String, BackendError> {
    if !tokens.plan_enabled() {
        return Err(failure(
            FailureKind::Permission,
            "ChatGPT plan permission was removed. Continue with ChatGPT again.",
        ));
    }

    Ok(tokens.access_token.clone())
}

pub(crate) async fn models(
    connections: &Connections,
    account_id: Option<&str>,
) -> Result<Vec<AvailableModel>, BackendError> {
    let account_id = account_id.ok_or_else(|| {
        failure(
            FailureKind::Configuration,
            "Continue with ChatGPT before loading models.",
        )
    })?;

    crate::network::bounded(load_models(connections, account_id)).await
}

async fn load_models(
    connections: &Connections,
    account_id: &str,
) -> Result<Vec<AvailableModel>, BackendError> {
    let token = access_token(connections, account_id).await?;
    let response = connections
        .inner
        .http
        .get(format!("{}/models", connections.inner.resource_origin))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|error| network_failure(&error))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.json::<Value>().await.unwrap_or(Value::Null);

        return Err(api_error(
            Some(status.as_u16()),
            body.pointer("/error/code").and_then(Value::as_str),
        ));
    }
    let body: Value = response.json().await.map_err(|_| {
        failure(
            FailureKind::MalformedResponse,
            "ChatGPT returned an unreadable model catalog.",
        )
    })?;
    let models = body
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            failure(
                FailureKind::MalformedResponse,
                "ChatGPT did not return the account model catalog.",
            )
        })?;

    Ok(models
        .iter()
        .filter(|model| model.get("visibility").and_then(Value::as_str) == Some("list"))
        .filter_map(|model| {
            Some(AvailableModel {
                metadata: Default::default(),
                id: model.get("slug")?.as_str()?.into(),
                name: model.get("display_name")?.as_str()?.into(),
            })
        })
        .collect())
}

/// Signs out locally first, so a slow revocation cannot leave the account signed in.
pub(crate) async fn disconnect(connections: &Connections) -> Result<(), BackendError> {
    let guard = connections.inner.credentials.lock().await;
    let mut saved = connections.load_credentials_locked().await?;
    let Some(index) = saved
        .accounts
        .iter()
        .position(|account| Some(&account.client_id) == saved.active_client_id.as_ref())
    else {
        return Ok(());
    };
    let account = saved.accounts.remove(index);
    saved.active_client_id = None;
    let client_id = account.client_id;
    let refresh_token = account.tokens.and_then(|tokens| tokens.refresh_token);
    connections.save_credentials_locked(saved).await?;
    drop(guard);

    let Some(refresh_token) = refresh_token else {
        return Ok(());
    };

    crate::network::bounded(revoke(connections, &client_id, &refresh_token))
        .await
        .map_err(|_| {
            failure(
                FailureKind::Other,
                "Signed out locally. Remote revocation was not confirmed; \
                 disconnect Halfstep in ChatGPT Settings to end remote access.",
            )
            .during(Operation::Revocation)
        })
}

async fn revoke(
    connections: &Connections,
    client_id: &str,
    refresh_token: &str,
) -> Result<(), BackendError> {
    let endpoint = discovery(connections)
        .await?
        .revocation_endpoint
        .filter(|endpoint| trusted_identity_url(connections, endpoint))
        .ok_or_else(|| {
            failure(
                FailureKind::Other,
                "OpenAI did not publish a valid session revocation endpoint.",
            )
        })?;
    let response = connections
        .inner
        .http
        .post(endpoint)
        .form(&[
            ("token", refresh_token),
            ("token_type_hint", "refresh_token"),
            ("client_id", client_id),
        ])
        .send()
        .await
        .map_err(|error| network_failure(&error))?;
    if response.status().as_u16() != 200 {
        return Err(failure(
            FailureKind::Other,
            "ChatGPT did not confirm session revocation.",
        ));
    }

    Ok(())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::credentials::{Credentials, tests::MemoryVault};
    use std::sync::Arc;

    const CALLBACK: &str = "http://127.0.0.1:1234/auth/callback";

    #[test]
    fn callback_binds_state_registration_and_path() {
        let parse = |target: &str| {
            parse_callback(
                &format!("GET {target} HTTP/1.1\r\n\r\n"),
                CALLBACK,
                "expected",
                None,
            )
        };
        let accepted = parse("/auth/callback?state=expected&code=abc&client_id=oaiapp_new")
            .unwrap()
            .unwrap();
        assert_eq!(accepted.client_id, "oaiapp_new");
        assert_eq!(accepted.code, "abc");

        for unrelated in [
            "/auth/callback?state=wrong&code=abc&client_id=oaiapp_new",
            "/auth/callback?state=expected&state=expected&code=abc&client_id=oaiapp_new",
            "/callback?state=expected&code=abc&client_id=oaiapp_new",
            "http://evil.example/auth/callback?state=expected&code=abc&client_id=oaiapp_new",
        ] {
            assert!(parse(unrelated).is_none(), "answered {unrelated}");
        }

        for failed in [
            "/auth/callback?state=expected&code=abc",
            "/auth/callback?state=expected&code=abc&client_id=dynamic_agent_client",
            "/auth/callback?state=expected&code=abc&code=abc&client_id=oaiapp_new",
            "/auth/callback?state=expected&error=access_denied&code=abc&client_id=oaiapp_new",
        ] {
            assert!(
                matches!(parse(failed), Some(Err(_))),
                "did not end on {failed}"
            );
        }
    }

    #[test]
    fn returning_registration_cannot_be_replaced() {
        assert!(matches!(
            parse_callback(
                "GET /auth/callback?state=s&code=c&client_id=other HTTP/1.1",
                CALLBACK,
                "s",
                Some("original")
            ),
            Some(Err(_))
        ));
        assert_eq!(
            parse_callback(
                "GET /auth/callback?state=s&code=c HTTP/1.1",
                CALLBACK,
                "s",
                Some("original")
            )
            .unwrap()
            .unwrap()
            .client_id,
            "original"
        );
    }

    #[test]
    fn identity_urls_must_stay_on_the_identity_server() {
        let connections = Connections::with_vault(Arc::new(MemoryVault::default()))
            .unwrap()
            .with_auth_origin("https://auth.example".into());

        assert!(trusted_identity_url(
            &connections,
            "https://auth.example/.well-known/jwks.json"
        ));
        for untrusted in [
            "https://keys.example/.well-known/jwks.json",
            "https://auth.example.evil/oauth/revoke",
            "http://auth.example/oauth/revoke",
            "https://auth.example:8443/oauth/revoke",
            "https://user:secret@auth.example/oauth/revoke",
        ] {
            assert!(
                !trusted_identity_url(&connections, untrusted),
                "trusted {untrusted}"
            );
        }
    }

    #[test]
    fn identity_only_grant_does_not_enable_plan_access() {
        let response: TokenResponse = serde_json::from_value(
            serde_json::json!({"id_token":"validated elsewhere", "scope":"openid email"}),
        )
        .unwrap();
        let tokens = response.into_tokens("nonce".into(), None).unwrap();

        assert!(!tokens.plan_enabled());
    }

    #[test]
    fn unsigned_identity_is_rejected() {
        let token = "eyJhbGciOiJub25lIn0.eyJpc3MiOiJodHRwczovL2F1dGgub3BlbmFpLmNvbSIsInN1YiI6ImZha2UiLCJhdWQiOiJjbGllbnQiLCJleHAiOjQxMDI0NDQ4MDAsImlhdCI6MTcwMDAwMDAwMCwibm9uY2UiOiJuIn0.";

        assert!(
            verify_identity(
                token,
                "client",
                &Nonce::new("n".into()),
                NoncePolicy::Required,
                CoreJsonWebKeySet::new(vec![])
            )
            .is_err()
        );
    }

    #[test]
    fn signed_identity_requires_signature_issuer_audience_expiry_and_nonce() {
        use openidconnect::{
            PrivateSigningKey,
            core::{CoreIdTokenClaims, CoreJwsSigningAlgorithm},
        };

        let key = test_key();
        let claims = serde_json::json!({
            "iss": ISSUER, "aud": ["test-client"], "sub": "test-subject",
            "exp": now() + 3600, "iat": now(), "nonce": "test-nonce", "email": "test@example.invalid"
        });
        let sign = |claims: Value| {
            let claims: CoreIdTokenClaims = serde_json::from_value(claims).unwrap();

            CoreIdToken::new(
                claims,
                key,
                CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
                None,
                None,
            )
            .unwrap()
            .to_string()
        };
        let verify = |raw: &str, keys| {
            verify_identity(
                raw,
                "test-client",
                &Nonce::new("test-nonce".into()),
                NoncePolicy::Required,
                keys,
            )
        };
        let keys = || CoreJsonWebKeySet::new(vec![key.as_verification_key()]);
        let identity = verify(&sign(claims.clone()), keys()).unwrap();

        assert_eq!(identity.subject, "test-subject");
        assert_eq!(identity.email.as_deref(), Some("test@example.invalid"));
        assert!(verify(&sign(claims.clone()), CoreJsonWebKeySet::new(vec![])).is_err());

        for (field, value) in [
            ("iss", serde_json::json!("https://untrusted.example")),
            ("aud", serde_json::json!(["other-client"])),
            ("exp", serde_json::json!(now() - 60)),
            ("nonce", serde_json::json!("other-nonce")),
        ] {
            let mut invalid = claims.clone();
            invalid[field] = value;

            assert!(
                verify(&sign(invalid), keys()).is_err(),
                "accepted invalid {field}"
            );
        }
    }

    fn saved_account(id: &str, scopes: Vec<String>) -> Account {
        Account {
            client_id: id.into(),
            subject: format!("subject-{id}"),
            email: None,
            tokens: Some(Tokens {
                access_token: format!("access-{id}"),
                refresh_token: Some(format!("refresh-{id}")),
                id_token: "test-identity-hint".into(),
                nonce: "original-nonce".into(),
                scopes,
                expires_at: now() + 3600,
            }),
        }
    }

    #[tokio::test]
    async fn queued_account_binding_does_not_follow_the_active_picker() {
        let vault = Arc::new(MemoryVault(std::sync::Mutex::new(Credentials {
            active_client_id: Some("account-b".into()),
            accounts: vec![
                saved_account("account-a", vec!["chatgpt.tokens.use.direct".into()]),
                saved_account("account-b", vec!["chatgpt.tokens.use.direct".into()]),
            ],
            ..Credentials::default()
        })));
        let connections = Connections::with_vault(vault).unwrap();

        assert_eq!(
            access_token(&connections, "account-a").await.unwrap(),
            "access-account-a"
        );
        assert!(access_token(&connections, "removed-account").await.is_err());
        connections.select_account("account-a").await.unwrap();
        assert_eq!(
            access_token(&connections, "account-b").await.unwrap(),
            "access-account-b"
        );
    }

    #[tokio::test]
    async fn reauthorization_reuses_registration_and_requests_missing_plan_consent() {
        let vault = Arc::new(MemoryVault(std::sync::Mutex::new(Credentials {
            active_client_id: Some("issued-client".into()),
            accounts: vec![saved_account("issued-client", vec!["openid".into()])],
            ..Credentials::default()
        })));
        let connections = Connections::with_vault(vault.clone()).unwrap();
        let login = connections.begin_chatgpt_login().await.unwrap();
        let url = Url::parse(&login.authorization_url).unwrap();
        let query = url
            .query_pairs()
            .collect::<std::collections::HashMap<_, _>>();

        assert!(!query.contains_key("id_token_hint"));
        assert_eq!(query["client_id"], "issued-client");
        assert_eq!(query["prompt"], "consent");
        assert_eq!(query["resource"], RESOURCE);
        assert_eq!(query["scope"], SCOPES);
        assert_eq!(query["code_challenge_method"], "S256");
        assert!(!query.contains_key("agent_name_hint"));
        assert!(query["redirect_uri"].starts_with("http://127.0.0.1:"));
        assert!(query["redirect_uri"].ends_with("/auth/callback"));
        assert!(!format!("{login:?}").contains("test-identity-hint"));

        let host_id = query["ext_agent_host_id"].to_string();
        let second = connections.begin_add_chatgpt_account().await.unwrap();
        let url = Url::parse(&second.authorization_url).unwrap();
        let second_query = url
            .query_pairs()
            .collect::<std::collections::HashMap<_, _>>();

        assert_eq!(second_query["client_id"], DYNAMIC_CLIENT);
        assert_eq!(second_query["agent_name_hint"], "Halfstep");
        assert_eq!(second_query["ext_agent_host_id"], host_id);
        assert_ne!(query["state"], second_query["state"]);
        assert_ne!(query["nonce"], second_query["nonce"]);
        assert!(!second_query.contains_key("prompt"));
    }

    fn test_key() -> &'static openidconnect::core::CoreRsaPrivateSigningKey {
        use rsa::pkcs1::{EncodeRsaPrivateKey as _, LineEnding};
        use std::sync::OnceLock;

        static KEY: OnceLock<openidconnect::core::CoreRsaPrivateSigningKey> = OnceLock::new();

        KEY.get_or_init(|| {
            let private = rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).unwrap();
            let pem = private.to_pkcs1_pem(LineEnding::LF).unwrap();

            openidconnect::core::CoreRsaPrivateSigningKey::from_pem(&pem, None).unwrap()
        })
    }

    fn renewed_identity(subject: &str) -> String {
        use openidconnect::core::{CoreIdTokenClaims, CoreJwsSigningAlgorithm};

        let claims: CoreIdTokenClaims = serde_json::from_value(serde_json::json!({
            "iss": ISSUER, "aud": ["account-a"], "sub": subject,
            "exp": now() + 3600, "iat": now()
        }))
        .unwrap();

        CoreIdToken::new(
            claims,
            test_key(),
            CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
            None,
            None,
        )
        .unwrap()
        .to_string()
    }

    /// A loopback identity server: discovery, keys, and one fixed token answer.
    struct IdentityServer {
        origin: String,
        token_requests: Arc<std::sync::atomic::AtomicUsize>,
    }

    async fn identity_server(discovery_up: bool, token: (u16, Value)) -> IdentityServer {
        use openidconnect::PrivateSigningKey as _;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let keys = serde_json::to_value(CoreJsonWebKeySet::new(vec![
            test_key().as_verification_key(),
        ]))
        .unwrap();
        let discovery = serde_json::json!({"issuer": ISSUER, "jwks_uri": format!("{origin}/jwks")});
        let token_requests = Arc::new(AtomicUsize::new(0));
        let counter = token_requests.clone();

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let request = read_request(&mut stream).await;
                let path = request.split_whitespace().nth(1).unwrap_or_default();
                let (status, body) = match path {
                    "/.well-known/openid-configuration" if discovery_up => (200, discovery.clone()),
                    "/.well-known/openid-configuration" => (503, Value::Null),
                    "/jwks" => (200, keys.clone()),
                    TOKEN_PATH => {
                        counter.fetch_add(1, Ordering::SeqCst);
                        token.clone()
                    }
                    _ => (404, Value::Null),
                };
                let body = body.to_string();
                let response = format!(
                    "HTTP/1.1 {status} Test\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });

        IdentityServer {
            origin,
            token_requests,
        }
    }

    /// Reads one request's headers and its `content-length` body.
    async fn read_request(stream: &mut TcpStream) -> String {
        let mut request = Vec::new();
        let mut buffer = [0; 4096];

        loop {
            let read = stream.read(&mut buffer).await.unwrap_or(0);
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&request).to_lowercase();
            if let Some(end) = text.find("\r\n\r\n") {
                let length = text
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if request.len() >= end + 4 + length {
                    break;
                }
            }
        }

        String::from_utf8_lossy(&request).into_owned()
    }

    async fn expired_account(server: &IdentityServer) -> (Connections, Arc<MemoryVault>) {
        let mut account = saved_account("account-a", vec![PLAN_SCOPE.into()]);
        account.tokens.as_mut().unwrap().expires_at = now().saturating_sub(1);
        let vault = Arc::new(MemoryVault(std::sync::Mutex::new(Credentials {
            active_client_id: Some("account-a".into()),
            accounts: vec![account],
            ..Credentials::default()
        })));
        let connections = Connections::with_vault(vault.clone())
            .unwrap()
            .with_auth_origin(server.origin.clone());

        (connections, vault)
    }

    fn saved_tokens(vault: &MemoryVault) -> Option<Tokens> {
        vault.0.lock().unwrap().accounts[0].tokens.clone()
    }

    fn rotation(subject: &str) -> (u16, Value) {
        (
            200,
            serde_json::json!({
                "access_token": "access-new",
                "refresh_token": "refresh-new",
                "id_token": renewed_identity(subject),
                "token_type": "Bearer"
            }),
        )
    }

    #[tokio::test]
    async fn concurrent_expired_accesses_exchange_once() {
        let server = identity_server(true, rotation("subject-account-a")).await;
        let (connections, _) = expired_account(&server).await;
        let (first, second) = tokio::join!(
            access_token(&connections, "account-a"),
            access_token(&connections, "account-a")
        );

        assert_eq!(first.unwrap(), "access-new");
        assert_eq!(second.unwrap(), "access-new");
        assert_eq!(
            server
                .token_requests
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[tokio::test]
    async fn a_rotated_access_token_is_usable_when_the_vault_write_fails() {
        struct Unwritable(credentials::Credentials);
        impl credentials::Vault for Unwritable {
            fn load(&self) -> Result<credentials::Credentials, BackendError> {
                Ok(self.0.clone())
            }
            fn save(&self, _: &credentials::Credentials) -> Result<(), BackendError> {
                Err(failure(FailureKind::Credentials, "test save failure"))
            }
        }
        let server = identity_server(true, rotation("subject-account-a")).await;
        let (_, vault) = expired_account(&server).await;
        let connections =
            Connections::with_vault(Arc::new(Unwritable(vault.0.lock().unwrap().clone())))
                .unwrap()
                .with_auth_origin(server.origin);

        assert_eq!(
            access_token(&connections, "account-a").await.unwrap(),
            "access-new"
        );
    }

    #[tokio::test]
    async fn a_rotated_access_token_is_usable_when_the_vault_reload_fails() {
        struct Unreadable {
            memory: MemoryVault,
            loads: std::sync::atomic::AtomicUsize,
        }
        impl credentials::Vault for Unreadable {
            fn load(&self) -> Result<credentials::Credentials, BackendError> {
                if self.loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                    return Err(failure(FailureKind::Credentials, "test load failure"));
                }

                self.memory.load()
            }
            fn save(&self, credentials: &credentials::Credentials) -> Result<(), BackendError> {
                self.memory.save(credentials)
            }
        }
        let server = identity_server(true, rotation("subject-account-a")).await;
        let (_, vault) = expired_account(&server).await;
        let connections = Connections::with_vault(Arc::new(Unreadable {
            memory: MemoryVault(std::sync::Mutex::new(vault.0.lock().unwrap().clone())),
            loads: Default::default(),
        }))
        .unwrap()
        .with_auth_origin(server.origin);

        assert_eq!(
            access_token(&connections, "account-a").await.unwrap(),
            "access-new"
        );
    }

    #[tokio::test]
    async fn missing_token_type_after_rotation_clears_the_spent_session() {
        let mut token = rotation("subject-account-a");
        token.1.as_object_mut().unwrap().remove("token_type");
        let server = identity_server(true, token).await;
        let (connections, vault) = expired_account(&server).await;

        assert!(access_token(&connections, "account-a").await.is_err());
        assert!(saved_tokens(&vault).is_none());
    }

    #[tokio::test]
    async fn callback_ignores_unrelated_requests_until_matching_state_arrives() {
        let connections = Connections::with_vault(Arc::new(MemoryVault::default())).unwrap();
        let login = begin(&connections, LoginChoice::New).await.unwrap();
        let address = login.listener.local_addr().unwrap();
        let valid = valid_callback(&login);
        let task = tokio::spawn(async move { login.callback().await });

        for (target, status) in [
            ("/favicon.ico", "400"),
            (
                "/auth/callback?state=wrong&code=bad&client_id=issued",
                "400",
            ),
            (valid.as_str(), "200"),
        ] {
            let response = send_callback(address, target).await;
            assert!(response.starts_with(&format!("HTTP/1.1 {status}")));
        }

        assert_eq!(task.await.unwrap().unwrap().code, "valid");
    }

    async fn send_callback(address: std::net::SocketAddr, target: &str) -> String {
        let mut socket = TcpStream::connect(address).await.unwrap();
        socket
            .write_all(format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();

        response
    }

    fn valid_callback(login: &PendingLogin) -> String {
        format!(
            "/auth/callback?state={}&code=valid&client_id=issued",
            login.state.secret()
        )
    }

    async fn preconnect(address: std::net::SocketAddr, count: usize) -> Vec<TcpStream> {
        let mut sockets = Vec::new();
        for _ in 0..count {
            sockets.push(TcpStream::connect(address).await.unwrap());
        }

        sockets
    }

    async fn assert_closed_without_reply(sockets: Vec<TcpStream>) {
        for mut socket in sockets {
            assert_eq!(socket.read(&mut [0; 1]).await.unwrap(), 0);
        }
    }

    #[tokio::test]
    async fn idle_preconnects_do_not_delay_the_callback_and_close_with_it() {
        let connections = Connections::with_vault(Arc::new(MemoryVault::default())).unwrap();
        let login = begin(&connections, LoginChoice::New).await.unwrap();
        let address = login.listener.local_addr().unwrap();
        let target = valid_callback(&login);
        let idle = preconnect(address, CALLBACK_READ_LIMIT - 1).await;

        tokio::time::timeout(CALLBACK_READ_TIMEOUT / 2, async {
            let task = tokio::spawn(async move { login.callback().await });
            let response = send_callback(address, &target).await;

            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
            assert_eq!(task.await.unwrap().unwrap().code, "valid");
            assert_closed_without_reply(idle).await;
        })
        .await
        .expect("the callback finishes before any idle read expires");
    }

    #[tokio::test]
    async fn a_matching_request_without_complete_headers_cannot_finish_sign_in() {
        let connections = Connections::with_vault(Arc::new(MemoryVault::default())).unwrap();
        let login = begin(&connections, LoginChoice::New).await.unwrap();
        let address = login.listener.local_addr().unwrap();
        let target = valid_callback(&login);
        let task = tokio::spawn(async move { login.callback().await });

        tokio::time::timeout(CALLBACK_READ_TIMEOUT, async {
            let mut socket = TcpStream::connect(address).await.unwrap();
            let mut request = format!("GET {target} HTTP/1.1\r\nX-Padding: ");
            request.extend(std::iter::repeat_n('x', 8192 - request.len()));
            socket.write_all(request.as_bytes()).await.unwrap();
            assert_closed_without_reply(vec![socket]).await;

            let response = send_callback(address, &target).await;
            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
            assert_eq!(task.await.unwrap().unwrap().code, "valid");
        })
        .await
        .expect("an oversized header releases its slot without waiting for more data");
    }

    #[tokio::test]
    async fn canceling_sign_in_closes_outstanding_reads() {
        let connections = Connections::with_vault(Arc::new(MemoryVault::default())).unwrap();
        let login = begin(&connections, LoginChoice::New).await.unwrap();
        let address = login.listener.local_addr().unwrap();
        let idle = preconnect(address, CALLBACK_READ_LIMIT - 1).await;

        tokio::time::timeout(CALLBACK_READ_TIMEOUT / 2, async {
            let task = tokio::spawn(login.finish());
            let response = send_callback(address, "/favicon.ico").await;

            assert!(response.starts_with("HTTP/1.1 400"), "{response}");
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            assert_closed_without_reply(idle).await;
        })
        .await
        .expect("cancellation does not wait for idle reads to expire");
    }

    #[tokio::test]
    async fn a_callback_behind_saturated_reads_waits_for_one_read_timeout() {
        let connections = Connections::with_vault(Arc::new(MemoryVault::default())).unwrap();
        let login = begin(&connections, LoginChoice::New).await.unwrap();
        let address = login.listener.local_addr().unwrap();
        let target = valid_callback(&login);
        let idle = preconnect(address, CALLBACK_READ_LIMIT).await;
        let started = std::time::Instant::now();
        let task = tokio::spawn(async move { login.callback().await });

        tokio::time::timeout(CALLBACK_READ_TIMEOUT * 3, async {
            let response = send_callback(address, &target).await;

            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
            assert!(
                started.elapsed() >= CALLBACK_READ_TIMEOUT,
                "read more than {CALLBACK_READ_LIMIT} sockets at once"
            );
            assert_eq!(task.await.unwrap().unwrap().code, "valid");
            assert_closed_without_reply(idle).await;
        })
        .await
        .expect("expired reads release their slots together");
    }

    #[tokio::test]
    async fn a_declined_sign_in_ends_the_attempt() {
        let connections = Connections::with_vault(Arc::new(MemoryVault::default())).unwrap();
        let login = begin(&connections, LoginChoice::New).await.unwrap();
        let address = login.listener.local_addr().unwrap();
        let target = format!(
            "/auth/callback?state={}&error=access_denied",
            login.state.secret()
        );
        let task = tokio::spawn(async move { login.callback().await });

        assert!(
            send_callback(address, &target)
                .await
                .starts_with("HTTP/1.1 200")
        );
        let Err(error) = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the attempt ends")
            .unwrap()
        else {
            panic!("a declined sign-in must fail");
        };
        assert_eq!(error.kind(), FailureKind::Authentication);
        assert!(error.message().contains("declined"));
    }

    #[tokio::test]
    async fn sign_in_exchanges_the_code_verifies_identity_and_saves_the_account() {
        use openidconnect::core::{CoreIdTokenClaims, CoreJwsSigningAlgorithm};

        let claims: CoreIdTokenClaims = serde_json::from_value(serde_json::json!({
            "iss": ISSUER, "aud": ["issued-client"], "sub": "new-subject",
            "exp": now() + 3600, "iat": now(), "nonce": "login-nonce",
            "email": "test@example.invalid"
        }))
        .unwrap();
        let id_token = CoreIdToken::new(
            claims,
            test_key(),
            CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
            None,
            None,
        )
        .unwrap()
        .to_string();
        let server = identity_server(
            true,
            (
                200,
                serde_json::json!({
                    "access_token": "access-login",
                    "refresh_token": "refresh-login",
                    "id_token": id_token,
                    "token_type": "Bearer",
                    "scope": format!("openid email {PLAN_SCOPE}"),
                }),
            ),
        )
        .await;
        let vault = Arc::new(MemoryVault::default());
        let connections = Connections::with_vault(vault.clone())
            .unwrap()
            .with_auth_origin(server.origin.clone());
        let mut login = begin(&connections, LoginChoice::New).await.unwrap();
        login.nonce = Nonce::new("login-nonce".into());
        let address = login.listener.local_addr().unwrap();
        let target = format!(
            "/auth/callback?state={}&code=issued-code&client_id=issued-client",
            login.state.secret()
        );
        let task = tokio::spawn(login.complete());

        assert!(
            send_callback(address, &target)
                .await
                .starts_with("HTTP/1.1 200")
        );
        let ConnectionStatus::ChatGpt {
            account,
            plan_enabled,
        } = task.await.unwrap().unwrap()
        else {
            panic!("sign-in must connect ChatGPT");
        };
        assert_eq!(account.id, "issued-client");
        assert!(plan_enabled);

        let saved = vault.0.lock().unwrap().clone();
        assert_eq!(saved.active_client_id.as_deref(), Some("issued-client"));
        assert_eq!(saved.accounts[0].subject, "new-subject");
        let tokens = saved.accounts[0].tokens.as_ref().unwrap();
        assert_eq!(tokens.access_token, "access-login");
        assert_eq!(tokens.refresh_token.as_deref(), Some("refresh-login"));
        assert_eq!(tokens.nonce, "login-nonce");
        assert_eq!(
            server
                .token_requests
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[tokio::test]
    async fn renewal_does_not_hold_the_vault_lock_during_network_io() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = IdentityServer {
            origin: format!("http://{}", listener.local_addr().unwrap()),
            token_requests: Arc::default(),
        };
        let (connections, _) = expired_account(&server).await;
        let owner = connections.clone();
        let task = tokio::spawn(async move { access_token(&owner, "account-a").await });
        let mut socket = tokio::time::timeout(crate::network::LOOPBACK_TIMEOUT, async {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;

            socket
        })
        .await
        .expect("the renewal request reaches the server");

        assert!(connections.inner.credentials.try_lock().is_ok());
        socket
            .write_all(b"HTTP/1.1 503 Test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        assert!(task.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn sign_out_removes_account_identity_but_keeps_the_documented_host_identifier() {
        let mut account = saved_account("account-a", vec![PLAN_SCOPE.into()]);
        account.tokens.as_mut().unwrap().refresh_token = None;
        account.email = Some("private@example.invalid".into());
        let vault = Arc::new(MemoryVault(std::sync::Mutex::new(Credentials {
            active_client_id: Some("account-a".into()),
            host_id: Some("stable-host".into()),
            accounts: vec![account],
            ..Credentials::default()
        })));
        let connections = Connections::with_vault(vault.clone()).unwrap();
        disconnect(&connections).await.unwrap();
        let saved = vault.0.lock().unwrap();

        assert!(saved.accounts.is_empty());
        assert_eq!(saved.active_client_id, None);
        assert_eq!(saved.host_id.as_deref(), Some("stable-host"));
    }

    /// Answers one request per reply, in order, and returns their JSON bodies.
    pub(crate) async fn resource_server(
        replies: Vec<(u16, String)>,
    ) -> (String, tokio::task::JoinHandle<Vec<Value>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut bodies = vec![];
            for (status, body) in replies {
                let (mut socket, request) = tokio::time::timeout(Duration::from_secs(5), async {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let request = read_request(&mut socket).await;

                    (socket, request)
                })
                .await
                .expect("expected another loopback request");
                let body_start = request.find("\r\n\r\n").unwrap() + 4;
                bodies.push(serde_json::from_str(&request[body_start..]).unwrap_or(Value::Null));
                let response = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }

            bodies
        });

        (origin, task)
    }

    fn resource_connection(origin: String) -> Connections {
        let vault = Arc::new(MemoryVault(std::sync::Mutex::new(Credentials {
            active_client_id: Some("test-account".into()),
            accounts: vec![saved_account("test-account", vec![PLAN_SCOPE.into()])],
            ..Credentials::default()
        })));

        Connections::with_vault(vault)
            .unwrap()
            .with_resource_origin(origin)
    }

    #[tokio::test]
    async fn catalog_http_errors_are_classified_before_json_parsing() {
        for (status, kind) in [
            (401, FailureKind::Authentication),
            (503, FailureKind::ProviderUnavailable),
        ] {
            let (origin, server) =
                resource_server(vec![(status, "upstream unavailable".into())]).await;
            let connections = resource_connection(origin);
            let error = models(&connections, Some("test-account"))
                .await
                .unwrap_err();

            assert_eq!(error.kind(), kind);
            assert_eq!(error.diagnostic().http_status, Some(status));
            crate::network::join_server(server).await;
        }
        let (origin, server) = resource_server(vec![(200, serde_json::json!({"models":[{"slug":"new-model", "display_name":"New model", "visibility":"list"}, {"slug":"hidden", "display_name":"Hidden", "visibility":"hide"}]}).to_string())]).await;
        let connections = resource_connection(origin);
        let models = connections.models(Provider::ChatGpt).await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "new-model");
        crate::network::join_server(server).await;
    }

    #[tokio::test]
    async fn title_and_suggestion_purposes_use_auxiliary_encoding_and_retry_the_chat_model() {
        use futures_util::StreamExt;
        use halfstep_core::{Backend, RequestPurpose};
        for purpose in [RequestPurpose::Title, RequestPurpose::Suggestion] {
            for streamed_error in [false, true] {
                let failure = if streamed_error {
                    (200, "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"model_not_found\"}}}\n\n".into())
                } else {
                    (404, "{}".into())
                };
                let (origin, server) = resource_server(vec![
                    failure,
                    (200, "data: {\"type\":\"response.completed\"}\n\n".into()),
                ])
                .await;
                let connections = resource_connection(origin);
                connections.restore_catalog(
                    Provider::ChatGpt,
                    Some("test-account".into()),
                    vec![AvailableModel {
                        id: "gpt-6-luna".into(),
                        name: "Luna".into(),
                        metadata: Default::default(),
                    }],
                );
                let mut request = crate::responses::tests::request();
                request.purpose = purpose;
                request.selection.model = "gpt-6.1-sol".into();
                let events = connections
                    .stream(request)
                    .await
                    .unwrap()
                    .collect::<Vec<_>>()
                    .await;
                assert!(events.iter().all(Result::is_ok), "{events:?}");
                let bodies = crate::network::join_server(server).await;

                assert_eq!(bodies[0]["model"], "gpt-6-luna");
                assert_eq!(bodies[0]["reasoning"]["effort"], "none");
                assert_eq!(bodies[1]["model"], "gpt-6.1-sol");
                assert!(
                    bodies
                        .iter()
                        .all(|body| body.get("max_output_tokens").is_none())
                );
            }
        }
    }

    #[tokio::test]
    async fn renewal_spends_the_refresh_token_only_once_identity_keys_load() {
        let server = identity_server(false, rotation("subject-account-a")).await;
        let (connections, vault) = expired_account(&server).await;

        assert!(access_token(&connections, "account-a").await.is_err());

        assert_eq!(
            server
                .token_requests
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(
            saved_tokens(&vault).unwrap().refresh_token.as_deref(),
            Some("refresh-account-a")
        );
    }

    #[tokio::test]
    async fn renewal_saves_the_rotated_token_and_trusts_a_missing_lifetime_briefly() {
        let server = identity_server(true, rotation("subject-account-a")).await;
        let (connections, vault) = expired_account(&server).await;

        assert_eq!(
            access_token(&connections, "account-a").await.unwrap(),
            "access-new"
        );

        let saved = saved_tokens(&vault).unwrap();
        assert_eq!(saved.refresh_token.as_deref(), Some("refresh-new"));
        assert!(saved.expires_at <= now() + DEFAULT_TOKEN_LIFETIME);
        assert!(saved.expires_at > now() + 60, "the next request reuses it");
    }

    #[tokio::test]
    async fn rejected_renewals_sign_out_only_when_the_session_has_ended() {
        let ended = identity_server(
            true,
            (400, serde_json::json!({"error": "refresh_token_reused"})),
        )
        .await;
        let (connections, vault) = expired_account(&ended).await;

        assert!(access_token(&connections, "account-a").await.is_err());
        assert!(saved_tokens(&vault).is_none());

        let other_subject = identity_server(true, rotation("someone-else")).await;
        let mut missing_refresh = rotation("subject-account-a");
        missing_refresh
            .1
            .as_object_mut()
            .unwrap()
            .remove("refresh_token");
        let missing_refresh = identity_server(true, missing_refresh).await;

        for server in [other_subject, missing_refresh] {
            let (connections, vault) = expired_account(&server).await;

            assert!(access_token(&connections, "account-a").await.is_err());
            assert!(
                saved_tokens(&vault).is_none(),
                "a successful exchange has spent the old refresh token"
            );
        }
    }
}
