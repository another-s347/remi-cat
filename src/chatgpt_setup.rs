//! Host-facing ChatGPT setup primitives shared with the CLI implementation.
//! OAuth attempts and callback codes stay in the native process.
use crate::command::chatgpt_login::{open_browser, CallbackHost, CallbackServer};
use anyhow::{ensure, Context, Result};
use bot_core::chatgpt::{ChatGptAuthManager, LoginAttempt};
use std::{path::Path, time::Duration};

pub const DEFAULT_CONTEXT_TOKENS: u32 = 256_000;

pub struct ChatGptLoginSession {
    auth: ChatGptAuthManager,
    server: CallbackServer,
    attempt: LoginAttempt,
}
impl ChatGptLoginSession {
    pub async fn begin(data_dir: &Path, new_account: bool) -> Result<Self> {
        Self::begin_with_host(data_dir, new_account, CallbackHost::Auto).await
    }
    async fn begin_with_host(
        data_dir: &Path,
        new_account: bool,
        host: CallbackHost,
    ) -> Result<Self> {
        let server = CallbackServer::bind(host, 0).await?;
        let auth = ChatGptAuthManager::new(data_dir);
        let attempt = if new_account {
            auth.begin_login_new_account(server.port()?).await?
        } else {
            auth.begin_login(server.port()?).await?
        };
        Ok(Self {
            auth,
            server,
            attempt,
        })
    }
    pub async fn open_browser(&self) -> bool {
        open_browser(&self.attempt.authorization_url, self.server.is_windows()).await
    }
    pub async fn complete(mut self) -> Result<()> {
        let callback = tokio::time::timeout(
            Duration::from_secs(1800),
            self.server.receive(self.attempt.callback_state()),
        )
        .await;
        self.server.stop().await;
        let callback = callback.context("ChatGPT login timed out")??;
        self.auth.finish_login(self.attempt, callback).await
    }
}

pub async fn open_usage() -> bool {
    open_browser(bot_core::chatgpt::USAGE_URL, cfg!(windows)).await
}

/// Optional context capacity advertised by a model catalog. Unknown capacities
/// remain unknown; a local budget must not be presented as a provider limit.
pub fn catalog_context_window(entry: &serde_json::Value) -> Option<u32> {
    ["context_window", "context_tokens"]
        .into_iter()
        .filter_map(|key| entry.get(key).and_then(serde_json::Value::as_u64))
        .filter_map(|value| u32::try_from(value).ok())
        .find(|value| *value > 1)
}

/// Filter the account catalog; never substitute a hard-coded model slug.
pub fn available_models(catalog: &serde_json::Value) -> Result<Vec<serde_json::Value>> {
    Ok(crate::command::chatgpt::visible_models(catalog)?
        .into_iter()
        .map(|entry| {
            serde_json::json!({
                "slug": entry["slug"], "display_name": entry["display_name"],
                "supports_images": entry["supports_images"].as_bool().unwrap_or(false),
            "context_window": catalog_context_window(entry),
            "default_context_tokens": catalog_context_window(entry).unwrap_or(DEFAULT_CONTEXT_TOKENS),
            })
        })
        .collect())
}

/// Build a provider configuration using the same defaults and contract as CLI setup.
/// Existing IDs may only be reused for the same subscription model.
pub fn model_configuration(
    models_dir: &Path,
    catalog: &serde_json::Value,
    id: &str,
    slug: &str,
    context_tokens: u32,
    max_output_tokens: u32,
) -> Result<crate::ModelProfileConfig> {
    ensure!(
        !id.is_empty()
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'),
        "invalid model profile ID"
    );
    let entries = crate::command::chatgpt::visible_models(catalog)?;
    let entry = entries
        .into_iter()
        .find(|entry| entry["slug"].as_str() == Some(slug))
        .context("selected model is not listed for this account")?;
    if let Some(limit) = catalog_context_window(entry) {
        ensure!(
            context_tokens <= limit,
            "context budget exceeds the model's advertised capacity ({limit})"
        );
    }
    let registry = bot_core::ModelProfileRegistry::load(models_dir)?;
    let model = if let Some(existing) = registry.get(id) {
        ensure!(
            existing.provider.as_deref() == Some("chatgpt") && existing.model == slug,
            "model profile ID is already used by another model"
        );
        let mut model = existing.clone();
        model.context_tokens = context_tokens;
        model.max_output_tokens = max_output_tokens;
        model
    } else {
        crate::command::chatgpt::subscription_model(
            entry,
            id,
            slug,
            context_tokens,
            max_output_tokens,
        )
    };
    model.validate()?;
    ensure!(
        model.max_output_tokens < model.context_tokens,
        "max_output_tokens must be less than context_tokens"
    );
    Ok(model)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn cancelling_native_login_releases_listener_without_authorizing() {
        let dir = tempfile::tempdir().unwrap();
        let session = ChatGptLoginSession::begin_with_host(dir.path(), false, CallbackHost::Local)
            .await
            .unwrap();
        let port = session.server.port().unwrap();
        let task = tokio::spawn(session.complete());
        tokio::task::yield_now().await;
        task.abort();
        let _ = task.await;
        assert!(
            tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
                .await
                .is_ok()
        );
        assert!(
            !ChatGptAuthManager::new(dir.path())
                .status()
                .unwrap()
                .signed_in
        );
    }
    #[test]
    fn context_defaults_use_valid_metadata_and_preserve_unknown_capacity() {
        let catalog = serde_json::json!({"models":[
            {"slug":"known","visibility":"list","context_window":262144},
            {"slug":"unknown","visibility":"list"}
        ]});
        let models = available_models(&catalog).unwrap();
        assert_eq!(models[0]["context_window"], 262144);
        assert_eq!(models[0]["default_context_tokens"], 262144);
        assert!(models[1]["context_window"].is_null());
        assert_eq!(models[1]["default_context_tokens"], 256000);
        assert_eq!(
            catalog_context_window(&serde_json::json!({"context_window":-1})),
            None
        );
        assert_eq!(
            catalog_context_window(&serde_json::json!({"context_window":4294967296_u64})),
            None
        );
    }
    #[test]
    fn existing_subscription_budget_updates_without_discarding_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = serde_json::json!({"models":[{"slug":"account-model","visibility":"list","context_window":262144}]});
        let mut model = model_configuration(
            dir.path(),
            &catalog,
            "existing",
            "account-model",
            32768,
            4096,
        )
        .unwrap();
        model
            .extra_options
            .insert("reasoning".into(), serde_json::json!({"effort":"high"}));
        let path = dir.path().join("custom.yaml");
        std::fs::write(&path, serde_yaml::to_string(&model).unwrap()).unwrap();
        let updated = model_configuration(
            dir.path(),
            &catalog,
            "existing",
            "account-model",
            262144,
            8192,
        )
        .unwrap();
        assert_eq!(updated.context_tokens, 262144);
        assert_eq!(updated.max_output_tokens, 8192);
        assert_eq!(updated.extra_options["reasoning"]["effort"], "high");
        assert!(model_configuration(
            dir.path(),
            &catalog,
            "existing",
            "account-model",
            262145,
            8192
        )
        .is_err());
        let stored = bot_core::ModelProfileRegistry::load(dir.path()).unwrap();
        assert_eq!(stored.get("existing").unwrap().context_tokens, 32768);
    }
    #[test]
    fn existing_model_id_cannot_overwrite_another_provider() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = serde_json::json!({"models":[{"slug":"account-model","visibility":"list"}]});
        let mut model = model_configuration(
            dir.path(),
            &catalog,
            "existing",
            "account-model",
            32768,
            4096,
        )
        .unwrap();
        model.provider = Some("openai".into());
        let path = dir.path().join("custom-name.yaml");
        let original = serde_yaml::to_string(&model).unwrap();
        std::fs::write(&path, &original).unwrap();
        assert!(model_configuration(
            dir.path(),
            &catalog,
            "existing",
            "account-model",
            32768,
            4096
        )
        .is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), original);
    }
    #[test]
    fn catalog_and_configuration_share_cli_contract_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = serde_json::json!({"models":[
            {"slug":"account-model","display_name":"Account model","visibility":"list","supports_images":true},
            {"slug":"hidden","visibility":"hidden"}
        ]});
        assert_eq!(available_models(&catalog).unwrap().len(), 1);
        let model = model_configuration(
            dir.path(),
            &catalog,
            "chatgpt-main",
            "account-model",
            32768,
            4096,
        )
        .unwrap();
        assert_eq!(model.provider.as_deref(), Some("chatgpt"));
        assert!(model.supports_images);
        assert!(
            model_configuration(dir.path(), &catalog, "../bad", "account-model", 32768, 4096)
                .is_err()
        );
        assert!(model_configuration(dir.path(), &catalog, "valid", "hidden", 32768, 4096).is_err());
        assert!(
            model_configuration(dir.path(), &catalog, "valid", "account-model", 4096, 4096)
                .is_err()
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
