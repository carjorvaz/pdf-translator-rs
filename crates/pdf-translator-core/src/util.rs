use std::path::PathBuf;

pub fn config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
}

pub fn cache_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
}

pub fn translation_cache_path() -> PathBuf {
    cache_dir()
        .unwrap_or_else(|| PathBuf::from(".cache"))
        .join("pdf-translator")
}

pub fn clear_translation_cache() -> Result<usize, String> {
    let cache_path = translation_cache_path();

    if !cache_path.exists() {
        return Ok(0);
    }

    let cache = crate::cache::DiskCache::new(&cache_path)
        .map_err(|error| format!("Failed to open cache: {error}"))?;
    let mut count = cache.len();
    cache
        .clear()
        .map_err(|error| format!("Failed to clear cache: {error}"))?;

    let block_cache_path = cache_path.join("blocks");
    if block_cache_path.exists() {
        let block_cache = crate::cache::BlockDiskCache::new(&block_cache_path)
            .map_err(|error| format!("Failed to open block cache: {error}"))?;
        count = count.saturating_add(block_cache.len());
        block_cache
            .clear()
            .map_err(|error| format!("Failed to clear block cache: {error}"))?;
    }

    Ok(count)
}
