use std::future::Future;
use std::pin::Pin;

use futures::stream::{self, StreamExt};

use crate::config::{Lang, TranslatorCacheIdentity};
use crate::error::{Error, Result};

const DEFAULT_BATCH_CONCURRENCY: usize = 4;

pub type TranslateFuture<'a> = Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>;
pub type TranslateBatchFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<String>>> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchTranslationItem<'a> {
    pub id: usize,
    pub text: &'a str,
    pub expected_line_count: Option<usize>,
}

impl<'a> BatchTranslationItem<'a> {
    #[must_use]
    pub const fn new(id: usize, text: &'a str, expected_line_count: Option<usize>) -> Self {
        Self {
            id,
            text,
            expected_line_count,
        }
    }
}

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

    fn supports_batch(&self) -> bool {
        false
    }

    fn translate<'a>(
        &'a self,
        text: &'a str,
        source: &'a Lang,
        target: &'a Lang,
    ) -> TranslateFuture<'a>;

    fn translate_batch<'a>(
        &'a self,
        items: &'a [BatchTranslationItem<'a>],
        source: &'a Lang,
        target: &'a Lang,
    ) -> TranslateBatchFuture<'a> {
        Box::pin(async move {
            let mut results: Vec<(usize, String)> = Vec::with_capacity(items.len());
            let mut stream = stream::iter(0..items.len())
                .map(|slot| async move {
                    let Some(item) = items.get(slot) else {
                        return Err(Error::TranslationInvalidResponse(
                            "batch item index out of bounds".to_string(),
                        ));
                    };
                    let translated = self.translate(item.text, source, target).await?;
                    Ok::<_, Error>((slot, translated))
                })
                .buffer_unordered(DEFAULT_BATCH_CONCURRENCY);
            while let Some(entry) = stream.next().await {
                results.push(entry?);
            }
            results.sort_unstable_by_key(|(slot, _)| *slot);
            Ok(results.into_iter().map(|(_, text)| text).collect())
        })
    }
}
