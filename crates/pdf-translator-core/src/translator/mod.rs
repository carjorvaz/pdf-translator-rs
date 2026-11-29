mod openai;
mod traits;

pub use openai::{OpenAiTranslator, ValidatedApiBase};
pub use traits::{Translator, TranslatorInfo};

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

/// Create a translator reusing a caller-supplied pooled HTTP client.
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
