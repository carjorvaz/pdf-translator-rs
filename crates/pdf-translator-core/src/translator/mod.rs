mod openai;
mod traits;

pub use openai::{
    MAX_BATCH_BLOCKS, MAX_BATCH_INPUT_CHARS, OpenAiTranslator, PooledHttpClient, ValidatedApiBase,
};
pub(crate) use openai::{partition_batch_ranges, validate_http_url};
pub use traits::{
    BatchTranslationItem, TranslateBatchFuture, TranslateFuture, Translator, TranslatorInfo,
};

use std::sync::Arc;

use crate::config::TranslatorConfig;
use crate::error::Result;

pub fn create_translator(config: &TranslatorConfig) -> Result<Arc<dyn Translator>> {
    let translator = OpenAiTranslator::try_new(
        &config.api_base,
        config.api_key.clone(),
        config.model.clone(),
        config.retry_count,
        config.retry_delay_ms,
    )?;

    Ok(Arc::new(translator))
}

pub fn create_translator_with_client(
    config: &TranslatorConfig,
    client: reqwest::Client,
) -> Result<Arc<dyn Translator>> {
    let translator = OpenAiTranslator::try_with_client(
        client,
        &config.api_base,
        config.api_key.clone(),
        config.model.clone(),
        config.retry_count,
        config.retry_delay_ms,
    )?;

    Ok(Arc::new(translator))
}

pub fn create_translator_with_pooled_client(
    config: &TranslatorConfig,
    client: &PooledHttpClient,
) -> Result<Arc<dyn Translator>> {
    let translator = OpenAiTranslator::try_with_pooled_client(
        client,
        &config.api_base,
        config.api_key.clone(),
        config.model.clone(),
        config.retry_count,
        config.retry_delay_ms,
    )?;

    Ok(Arc::new(translator))
}
