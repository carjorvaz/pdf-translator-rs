use async_trait::async_trait;

use crate::config::{Lang, TranslatorCacheIdentity};
use crate::error::Result;

#[derive(Debug, Clone)]
pub struct TranslatorInfo {
    pub name: &'static str,
}

#[async_trait]
pub trait Translator: Send + Sync {
    fn info(&self) -> TranslatorInfo;

    fn name(&self) -> &'static str {
        self.info().name
    }

    fn cache_identity(&self) -> TranslatorCacheIdentity;

    async fn translate(&self, text: &str, source: &Lang, target: &Lang) -> Result<String>;
}
