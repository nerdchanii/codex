use chrono::DateTime;
use chrono::Utc;
use codex_protocol::openai_models::ModelInfo;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::io;
use std::io::ErrorKind;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use tokio::fs;
use tracing::error;
use tracing::info;

/// Manages loading and saving of models cache to disk.
#[derive(Debug)]
pub(crate) struct ModelsCacheManager {
    codex_home: PathBuf,
    cache_ttl: Duration,
}

impl ModelsCacheManager {
    /// Create a new cache manager with the given Codex home and TTL.
    pub(crate) fn new(codex_home: PathBuf, cache_ttl: Duration) -> Self {
        Self {
            codex_home,
            cache_ttl,
        }
    }

    /// Attempt to load a fresh cache entry. Returns `None` if the cache doesn't exist or is stale.
    pub(crate) async fn load_fresh(
        &self,
        expected_version: &str,
        expected_originator: &str,
    ) -> Option<ModelsCache> {
        let cache_path = self.cache_path(expected_originator);
        info!(
            cache_path = %cache_path.display(),
            expected_version,
            expected_originator,
            "models cache: attempting load_fresh"
        );
        let cache = match self.load(expected_originator).await {
            Ok(cache) => cache?,
            Err(err) => {
                error!("failed to load models cache: {err}");
                return None;
            }
        };
        info!(
            cache_path = %cache_path.display(),
            cached_version = ?cache.client_version,
            cached_originator = ?cache.originator,
            fetched_at = %cache.fetched_at,
            "models cache: loaded cache file"
        );
        if cache.originator.as_deref() != Some(expected_originator) {
            info!(
                cache_path = %cache_path.display(),
                expected_originator,
                cached_originator = ?cache.originator,
                "models cache: cache originator mismatch"
            );
            return None;
        }
        if cache.client_version.as_deref() != Some(expected_version) {
            info!(
                cache_path = %cache_path.display(),
                expected_version,
                cached_version = ?cache.client_version,
                "models cache: cache version mismatch"
            );
            return None;
        }
        if !cache.is_fresh(self.cache_ttl) {
            info!(
                cache_path = %cache_path.display(),
                cache_ttl_secs = self.cache_ttl.as_secs(),
                fetched_at = %cache.fetched_at,
                "models cache: cache is stale"
            );
            return None;
        }
        info!(
            cache_path = %cache_path.display(),
            cache_ttl_secs = self.cache_ttl.as_secs(),
            "models cache: cache hit"
        );
        Some(cache)
    }

    /// Persist the cache to disk, creating parent directories as needed.
    pub(crate) async fn persist_cache(
        &self,
        models: &[ModelInfo],
        etag: Option<String>,
        client_version: String,
        originator: String,
    ) {
        let cache = ModelsCache {
            fetched_at: Utc::now(),
            etag,
            client_version: Some(client_version),
            originator: Some(originator.clone()),
            models: models.to_vec(),
        };
        if let Err(err) = self.save_internal(&cache, &originator).await {
            error!("failed to write models cache: {err}");
        }
    }

    /// Renew the cache TTL by updating the fetched_at timestamp to now.
    pub(crate) async fn renew_cache_ttl(&self, expected_originator: &str) -> io::Result<()> {
        let mut cache = match self.load(expected_originator).await? {
            Some(cache) => cache,
            None => return Err(io::Error::new(ErrorKind::NotFound, "cache not found")),
        };
        if cache.originator.as_deref() != Some(expected_originator) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "models cache originator mismatch",
            ));
        }
        cache.fetched_at = Utc::now();
        self.save_internal(&cache, expected_originator).await
    }

    async fn load(&self, originator: &str) -> io::Result<Option<ModelsCache>> {
        match fs::read(self.cache_path(originator)).await {
            Ok(contents) => {
                let cache = serde_json::from_slice(&contents)
                    .map_err(|err| io::Error::new(ErrorKind::InvalidData, err.to_string()))?;
                Ok(Some(cache))
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    async fn save_internal(&self, cache: &ModelsCache, originator: &str) -> io::Result<()> {
        let cache_path = self.cache_path(originator);
        if let Some(parent) = cache_path.parent() {
            fs::create_dir_all(parent).await?;
        }
        let json = serde_json::to_vec_pretty(cache)
            .map_err(|err| io::Error::new(ErrorKind::InvalidData, err.to_string()))?;
        tokio::task::spawn_blocking(move || write_atomically(&cache_path, &json))
            .await
            .map_err(io::Error::other)?
    }

    fn cache_path(&self, originator: &str) -> PathBuf {
        models_cache_path(&self.codex_home, originator)
    }

    #[cfg(test)]
    /// Set the cache TTL.
    pub(crate) fn set_ttl(&mut self, ttl: Duration) {
        self.cache_ttl = ttl;
    }

    #[cfg(test)]
    /// Manipulate cache file for testing. Allows setting a custom fetched_at timestamp.
    pub(crate) async fn manipulate_cache_for_test<F>(
        &self,
        originator: &str,
        f: F,
    ) -> io::Result<()>
    where
        F: FnOnce(&mut DateTime<Utc>),
    {
        let mut cache = match self.load(originator).await? {
            Some(cache) => cache,
            None => return Err(io::Error::new(ErrorKind::NotFound, "cache not found")),
        };
        f(&mut cache.fetched_at);
        self.save_internal(&cache, originator).await
    }

    #[cfg(test)]
    /// Mutate the full cache contents for testing.
    pub(crate) async fn mutate_cache_for_test<F>(&self, originator: &str, f: F) -> io::Result<()>
    where
        F: FnOnce(&mut ModelsCache),
    {
        let mut cache = match self.load(originator).await? {
            Some(cache) => cache,
            None => return Err(io::Error::new(ErrorKind::NotFound, "cache not found")),
        };
        f(&mut cache);
        self.save_internal(&cache, originator).await
    }
}

pub(crate) fn models_cache_path(codex_home: &Path, originator: &str) -> PathBuf {
    let digest = Sha256::digest(originator.as_bytes());
    codex_home
        .join("models_cache")
        .join(format!("{digest:x}.json"))
}

fn write_atomically(path: &Path, contents: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!("models cache path {} has no parent", path.display()),
        )
    })?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(contents)?;
    temporary.as_file_mut().flush()?;
    temporary.persist(path).map_err(|err| err.error)?;
    Ok(())
}

/// Serialized snapshot of models and metadata cached on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ModelsCache {
    pub(crate) fetched_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) client_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) originator: Option<String>,
    pub(crate) models: Vec<ModelInfo>,
}

impl ModelsCache {
    /// Returns `true` when the cache entry has not exceeded the configured TTL.
    fn is_fresh(&self, ttl: Duration) -> bool {
        if ttl.is_zero() {
            return false;
        }
        let Ok(ttl_duration) = chrono::Duration::from_std(ttl) else {
            return false;
        };
        let age = Utc::now().signed_duration_since(self.fetched_at);
        age <= ttl_duration
    }
}
