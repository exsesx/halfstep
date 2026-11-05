use std::{collections::BTreeMap, fmt, sync::Arc};

use halfstep_core::{BackendError, FailureKind, Operation};
use serde::{Deserialize, Serialize};

use crate::failure;

const SERVICE: &str = "dev.exsesx.halfstep";
const ACCOUNT: &str = "provider-credentials-v1";
/// The OAuth scope that authorizes ChatGPT plan inference; also requested in `oauth::SCOPES`.
pub(crate) const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
/// `errSecItemNotFound`: nothing has been saved yet, which is not a failure.
#[cfg(target_os = "macos")]
const ITEM_NOT_FOUND: i32 = -25300;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Credentials {
    #[serde(default)]
    pub plan_notice_acknowledged: bool,
    pub host_id: Option<String>,
    pub active_client_id: Option<String>,
    pub accounts: Vec<Account>,
    pub api_keys: BTreeMap<String, String>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Credentials([redacted])")
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Account {
    pub client_id: String,
    pub subject: String,
    pub email: Option<String>,
    pub tokens: Option<Tokens>,
}

impl fmt::Debug for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Account([redacted])")
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Tokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub id_token: String,
    pub nonce: String,
    pub scopes: Vec<String>,
    pub expires_at: u64,
}

impl Tokens {
    pub fn plan_enabled(&self) -> bool {
        self.scopes.iter().any(|scope| scope == PLAN_SCOPE)
    }
}

impl fmt::Debug for Tokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Tokens([redacted])")
    }
}

pub(crate) trait Vault: Send + Sync {
    fn load(&self) -> Result<Credentials, BackendError>;
    fn save(&self, credentials: &Credentials) -> Result<(), BackendError>;
}

pub(crate) struct Keychain;

impl Vault for Keychain {
    fn load(&self) -> Result<Credentials, BackendError> {
        #[cfg(target_os = "macos")]
        {
            match security_framework::passwords::get_generic_password(SERVICE, ACCOUNT) {
                Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                    keychain_failure("Halfstep's saved credentials could not be read.")
                        .with_json(&error)
                }),
                Err(error) if error.code() == ITEM_NOT_FOUND => Ok(Credentials::default()),
                Err(error) => Err(keychain_failure(
                    "Allow Halfstep to access its credentials in Keychain, then try again.",
                )
                .with_os_status(error.code())),
            }
        }

        #[cfg(not(target_os = "macos"))]
        Err(keychain_failure(
            "Protected provider credentials require macOS Keychain.",
        ))
    }

    fn save(&self, credentials: &Credentials) -> Result<(), BackendError> {
        #[cfg(target_os = "macos")]
        {
            let bytes = serde_json::to_vec(credentials).map_err(|error| {
                keychain_failure("Halfstep could not prepare credentials for Keychain.")
                    .with_json(&error)
            })?;

            security_framework::passwords::set_generic_password(SERVICE, ACCOUNT, &bytes).map_err(
                |error| {
                    keychain_failure(
                        "Halfstep could not save credentials in Keychain. Allow access and try again.",
                    )
                    .with_os_status(error.code())
                },
            )
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = credentials;

            Err(keychain_failure(
                "Protected provider credentials require macOS Keychain.",
            ))
        }
    }
}

fn keychain_failure(message: &str) -> BackendError {
    failure(FailureKind::Credentials, message).during(Operation::Keychain)
}

pub(crate) async fn load(vault: &Arc<dyn Vault>) -> Result<Credentials, BackendError> {
    let vault = Arc::clone(vault);

    tokio::task::spawn_blocking(move || vault.load())
        .await
        .map_err(|_| {
            failure(
                FailureKind::Interrupted,
                "Credential access was interrupted.",
            )
        })?
}

pub(crate) async fn save(
    vault: &Arc<dyn Vault>,
    credentials: Credentials,
) -> Result<(), BackendError> {
    let vault = Arc::clone(vault);

    tokio::task::spawn_blocking(move || vault.save(&credentials))
        .await
        .map_err(|_| {
            failure(
                FailureKind::Interrupted,
                "Credential storage was interrupted.",
            )
        })?
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    pub(crate) struct MemoryVault(pub Mutex<Credentials>);

    impl Vault for MemoryVault {
        fn load(&self) -> Result<Credentials, BackendError> {
            Ok(self.0.lock().unwrap().clone())
        }

        fn save(&self, credentials: &Credentials) -> Result<(), BackendError> {
            *self.0.lock().unwrap() = credentials.clone();

            Ok(())
        }
    }

    #[test]
    fn credential_debug_never_contains_secrets() {
        let tokens = Tokens {
            access_token: "secret-access".into(),
            refresh_token: Some("secret-refresh".into()),
            id_token: "secret-identity".into(),
            nonce: "secret-nonce".into(),
            scopes: vec![],
            expires_at: 0,
        };
        let account = Account {
            client_id: "client".into(),
            subject: "private-subject".into(),
            email: Some("private@example.com".into()),
            tokens: Some(tokens.clone()),
        };
        let credentials = Credentials {
            accounts: vec![account.clone()],
            api_keys: BTreeMap::from([("openai".into(), "secret-key".into())]),
            ..Credentials::default()
        };

        for rendered in [
            format!("{tokens:?}"),
            format!("{account:?}"),
            format!("{credentials:?}"),
        ] {
            assert!(!rendered.contains("secret"));
            assert!(!rendered.contains("private"));
        }
    }
}
