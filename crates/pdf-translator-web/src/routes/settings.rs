//! Session settings routes.

use std::sync::Arc;

use axum::extract::{Form, Path, State};
use axum::http::StatusCode;
use pdf_translator_core::{Lang, NormalizedRgb, source_languages};
use tracing::Instrument;

use super::SettingsForm;
use crate::helpers::{OptionExt, RouteResult};
use crate::state::{AppState, SettingsUpdate};
use crate::templates::{AutoTranslateState, AutoTranslateToggleTemplate, SettingsClearedTemplate};

pub async fn update_settings(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Form(update): Form<SettingsForm>,
) -> RouteResult<SettingsClearedTemplate> {
    let span = tracing::info_span!("update_settings", %session_id);
    async move {
        let source_lang = match update.source_lang {
            Some(source)
                if source_languages()
                    .iter()
                    .any(|language| language.code == source) =>
            {
                Some(Lang::new(source))
            }
            Some(_) => {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Invalid source language".to_string(),
                ));
            }
            None => None,
        };
        let target_lang = match update.target_lang {
            Some(target)
                if state
                    .target_languages
                    .iter()
                    .any(|language| language.code == target) =>
            {
                Some(Lang::new(target))
            }
            Some(_) => {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Invalid target language".to_string(),
                ));
            }
            None => None,
        };
        let text_color = match update.text_color {
            Some(color) => Some(
                NormalizedRgb::from_name(&color)
                    .ok_or_else(|| (StatusCode::BAD_REQUEST, "Invalid text color".to_string()))?,
            ),
            None => None,
        };

        let session = state
            .get_session(&session_id)
            .or_not_found("Session not found")?;
        session
            .update_settings(SettingsUpdate {
                source_lang,
                target_lang,
                text_color,
            })
            .await
            .or_not_found("Session not found")?;

        Ok(SettingsClearedTemplate)
    }
    .instrument(span)
    .await
}

pub async fn toggle_auto_translate(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> RouteResult<AutoTranslateToggleTemplate> {
    let span = tracing::info_span!("toggle_auto_translate", %session_id);
    async move {
        let session = state
            .get_session(&session_id)
            .or_not_found("Session not found")?;
        let enabled = session
            .toggle_auto_translate()
            .await
            .or_not_found("Session not found")?;
        Ok(AutoTranslateToggleTemplate {
            session_id,
            auto_translate: AutoTranslateState::from_bool(enabled),
        })
    }
    .instrument(span)
    .await
}
