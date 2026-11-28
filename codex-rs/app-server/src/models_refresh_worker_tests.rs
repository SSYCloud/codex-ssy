use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_config::CloudConfigBundleLoader;
use codex_config::LoaderOverrides;
use codex_config::test_support::CloudConfigBundleFixture;
use codex_http_client::HttpClientFactory;
use codex_models_manager::manager::ModelCatalogSettings;
use codex_models_manager::manager::ModelsEndpointClient;
use codex_models_manager::manager::ModelsEndpointFuture;
use codex_models_manager::manager::ModelsEndpointResponse;
use codex_models_manager::manager::SharedModelsManager;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CoreResult;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use tempfile::tempdir;
use tokio::sync::Notify;

use super::*;

fn test_thread_manager(
    config: &codex_core::config::Config,
    models_manager: Option<SharedModelsManager>,
    auth_manager: Arc<codex_login::AuthManager>,
) -> Arc<codex_core::ThreadManager> {
    let factory = match models_manager {
        Some(models) => codex_core::test_support::fixed_model_catalog(models),
        None => Arc::new(ModelCatalogSettings::disk(config.codex_home.to_path_buf())),
    };
    let startup = codex_core::build_startup_models(
        config,
        auth_manager,
        uuid::Uuid::new_v4().to_string(),
        factory,
    );
    Arc::new(codex_core::ThreadManager::new(
        config,
        startup,
        codex_core::CodexAppsToolsCache::default(),
        codex_protocol::protocol::SessionSource::Exec,
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
        codex_extension_api::empty_extension_registry(),
        Arc::new(codex_core::test_support::EmptyUserInstructionsProvider),
        /*analytics_events_client*/ None,
        codex_core::passthrough_image_store(),
        codex_core::ThreadStoreBuilder::from_config(config, /*state_db*/ None).build(),
        /*agent_graph_store*/ None,
        /*attestation_provider*/ None,
        /*external_time_provider*/ None,
    ))
}

#[derive(Debug)]
struct TestModelsEndpoint {
    fetch_count: AtomicUsize,
    fetched: Notify,
    release_second_fetch: Notify,
    originator_endpoint: Option<Arc<TestModelsEndpoint>>,
}

impl TestModelsEndpoint {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            fetch_count: AtomicUsize::new(0),
            fetched: Notify::new(),
            release_second_fetch: Notify::new(),
            originator_endpoint: None,
        })
    }

    async fn wait_for_fetch_count(&self, expected: usize) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while self.fetch_count.load(Ordering::SeqCst) < expected {
                self.fetched.notified().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("expected {expected} model fetches"));
    }
}

impl ModelsEndpointClient for TestModelsEndpoint {
    fn for_originator(
        &self,
        _originator: codex_models_manager::ModelCatalogOriginator,
    ) -> Option<Arc<dyn ModelsEndpointClient>> {
        self.originator_endpoint
            .clone()
            .map(|endpoint| endpoint as Arc<dyn ModelsEndpointClient>)
    }

    fn identity(&self) -> Option<String> {
        Some("test-provider".to_string())
    }

    fn has_command_auth(&self) -> bool {
        true
    }

    fn uses_codex_backend(&self) -> ModelsEndpointFuture<'_, bool> {
        Box::pin(async { false })
    }

    fn list_models<'a>(
        &'a self,
        _client_version: &'a str,
        _http_client_factory: HttpClientFactory,
    ) -> ModelsEndpointFuture<'a, CoreResult<ModelsEndpointResponse>> {
        Box::pin(async move {
            let fetch_index = self.fetch_count.fetch_add(1, Ordering::SeqCst);
            self.fetched.notify_one();
            if fetch_index == 0 {
                return Err(CodexErr::Io(std::io::Error::other("test failure")));
            }
            if fetch_index == 1 {
                self.release_second_fetch.notified().await;
            }
            Ok(ModelsEndpointResponse {
                models: Vec::new(),
                etag: None,
                identity: self.identity().expect("test endpoint identity"),
            })
        })
    }
}

/// A transient cloud failure must not pin the fallback catalog after policy recovers.
#[tokio::test]
async fn catalog_reload_recovers_after_cloud_failure() -> anyhow::Result<()> {
    let home = tempdir()?;
    let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let loader_failed = Arc::clone(&failed);
    let loader = CloudConfigBundleLoader::from_getter(move || {
        let failed = Arc::clone(&loader_failed);
        async move {
            if failed.load(Ordering::SeqCst) {
                Err(codex_config::CloudConfigBundleLoadError::new(
                    codex_config::CloudConfigBundleLoadErrorCode::RequestFailed,
                    /*status_code*/ None,
                    "test cloud timeout",
                ))
            } else {
                Ok(Some(
                    CloudConfigBundleFixture::enterprise_requirement("model_provider = 'ollama'")
                        .into_bundle(),
                ))
            }
        }
    });
    let manager = crate::config_manager::ConfigManager::new_for_tests(
        home.path().to_path_buf(),
        Vec::new(),
        LoaderOverrides::without_managed_config_for_tests(),
        loader,
    );
    let config = Arc::new(manager.load_non_project_config().await?);
    let auth = codex_login::AuthManager::shared_from_config(
        config.as_ref(),
        /*enable_codex_api_key_env*/ false,
    )
    .await?;
    let catalog = Arc::new(ModelCatalog::new(
        manager,
        /*startup_cwd*/ None,
        Arc::clone(&config),
        test_thread_manager(&config, /*models_manager*/ None, auth),
    ));
    failed.store(true, Ordering::SeqCst);
    catalog.invalidate().await;
    assert_eq!(catalog.current().await?.0.model_provider_id, "openai");
    assert!(catalog.list_models(RefreshStrategy::Offline).await.is_err());
    failed.store(false, Ordering::SeqCst);
    // Exercise the same online request used by the periodic background worker.
    catalog.list_models(RefreshStrategy::Online).await?;
    assert_eq!(catalog.current().await?.0.model_provider_id, "ollama");
    assert!(
        !catalog
            .list_models(RefreshStrategy::Offline)
            .await?
            .is_empty()
    );
    Ok(())
}

/// Repairing a project config after fallback must restore that project's local model catalog.
#[tokio::test]
async fn catalog_reload_recovers_original_project_after_startup_fallback() -> anyhow::Result<()> {
    let home = tempdir()?;
    let project = tempdir()?;
    let project_path = AbsolutePathBuf::from_absolute_path(project.path())?
        .canonicalize()?
        .to_path_buf();
    std::fs::create_dir(project_path.join(".codex"))?;
    std::fs::write(
        home.path().join("config.toml"),
        toml::to_string(&serde_json::json!({
            "projects": {project_path.to_string_lossy(): {"trust_level": "trusted"}}
        }))?,
    )?;
    let project_config = project_path.join(".codex/config.toml");
    std::fs::write(&project_config, "model_catalog_json = [")?;
    let manager = crate::config_manager::ConfigManager::without_managed_config_for_tests(
        home.path().to_path_buf(),
    );
    let startup = manager
        .load_startup_config(Some(project_path.clone()))
        .await?;
    assert!(startup.used_defaults);
    let config = Arc::new(startup.config);
    let auth = codex_login::AuthManager::shared_from_config(
        config.as_ref(),
        /*enable_codex_api_key_env*/ false,
    )
    .await?;
    let catalog = ModelCatalog::new(
        manager,
        Some(project_path.clone()),
        Arc::clone(&config),
        test_thread_manager(&config, /*models_manager*/ None, auth),
    );
    let mut model = codex_models_manager::bundled_models_response()?
        .models
        .remove(0);
    model.slug = "project-model".into();
    std::fs::write(
        project_path.join(".codex/catalog.json"),
        serde_json::to_vec(&serde_json::json!({"models": [model]}))?,
    )?;
    std::fs::write(&project_config, "model_catalog_json = 'catalog.json'")?;
    catalog.invalidate().await;
    let (config, _) = catalog.current().await?;
    assert_eq!(config.cwd.as_path(), project_path);
    let models = catalog.list_models(RefreshStrategy::Offline).await?;
    assert_eq!(
        models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["project-model"]
    );
    Ok(())
}
