mod openai;
mod traits;

pub(crate) use openai::validate_http_url;
pub use openai::{OpenAiTranslator, PooledHttpClient, ValidatedApiBase};
pub use traits::{TranslateFuture, Translator, TranslatorInfo};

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
