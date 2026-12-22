use super::{
    AppError, Identity, MAX_AUTH_RESPONSE, Result, SecretStore, SystemSecretStore, Zeroizing,
};
use async_trait::async_trait;
use security_framework::passwords::{
    delete_generic_password, get_generic_password, set_generic_password,
};

const SERVICE: &str = "com.github.gutopardini.teams-mcp-rs.refresh-token";
const ITEM_NOT_FOUND: i32 = -25300;

fn account(id: &Identity) -> String {
    format!("{}:{}:{}", id.tenant_id, id.client_id, id.account_id)
}

async fn blocking<T: Send + 'static>(
    job: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(job)
        .await
        .map_err(|_| AppError::CredentialStore)?
}

#[async_trait]
impl SecretStore for SystemSecretStore {
    async fn load(&self, identity: &Identity) -> Result<Zeroizing<String>> {
        let key = account(identity);
        blocking(move || {
            let bytes = Zeroizing::new(get_generic_password(SERVICE, &key).map_err(|err| {
                if err.code() == ITEM_NOT_FOUND {
                    AppError::AuthenticationRequired
                } else {
                    AppError::CredentialStore
                }
            })?);
            if bytes.is_empty() || bytes.len() > MAX_AUTH_RESPONSE {
                return Err(AppError::CredentialStore);
            }
            Ok(Zeroizing::new(
                std::str::from_utf8(&bytes)
                    .map_err(|_| AppError::CredentialStore)?
                    .to_owned(),
            ))
        })
        .await
    }

    async fn save(&self, identity: &Identity, refresh_token: &str) -> Result<()> {
        if refresh_token.is_empty() || refresh_token.len() > MAX_AUTH_RESPONSE {
            return Err(AppError::CredentialStore);
        }
        let key = account(identity);
        let secret = Zeroizing::new(refresh_token.to_owned());
        blocking(move || {
            set_generic_password(SERVICE, &key, secret.as_bytes())
                .map_err(|_| AppError::CredentialStore)
        })
        .await
    }

    async fn clear(&self, identity: &Identity) -> Result<()> {
        let key = account(identity);
        blocking(move || match delete_generic_password(SERVICE, &key) {
            Ok(()) => Ok(()),
            Err(err) if err.code() == ITEM_NOT_FOUND => Ok(()),
            Err(_) => Err(AppError::CredentialStore),
        })
        .await
    }
}

#[cfg(test)]
#[tokio::test]
#[ignore = "uses a unique temporary item in the login keychain"]
async fn keychain_roundtrip() {
    let random = || uuid::Uuid::from_u128(rand::random());
    let id = Identity {
        tenant_id: random(),
        account_id: random(),
        client_id: random(),
    };
    let store = SystemSecretStore;
    assert!(matches!(
        store.load(&id).await,
        Err(AppError::AuthenticationRequired)
    ));
    for value in ["fictional-a", "fictional-b"] {
        store.save(&id, value).await.unwrap();
        assert!(store.load(&id).await.unwrap().as_str() == value);
    }
    store.clear(&id).await.unwrap();
    store.clear(&id).await.unwrap();
    assert!(matches!(
        store.load(&id).await,
        Err(AppError::AuthenticationRequired)
    ));
}
