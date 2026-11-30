use std::future::Future;
use std::pin::Pin;

use crate::config::{Lang, TranslatorCacheIdentity};
use crate::error::Result;

pub type TranslateFuture<'a> = Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>;

#[derive(Debug, Clone)]
pub struct TranslatorInfo {
    pub name: &'static str,
}

pub trait Translator: Send + Sync {
    fn info(&self) -> TranslatorInfo;

    fn name(&self) -> &'static str {
        self.info().name
    }

    fn cache_identity(&self) -> TranslatorCacheIdentity;

    fn translate<'a>(
        &'a self,
        text: &'a str,
        source: &'a Lang,
        target: &'a Lang,
    ) -> TranslateFuture<'a>;
}
