use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Multipart, State, multipart::MultipartError},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use pdf_translator_core::PdfDocument;
use tracing::{Instrument, error, info};

use crate::UPLOAD_BODY_LIMIT;
use crate::helpers::{ResultExt, RouteResult, spawn_blocking_traced};
use crate::state::{AppState, CreateSessionError};

const MAX_MULTIPART_FIELDS: usize = 16;
const MAX_FILENAME_BYTES: usize = 255;

pub fn sanitize_for_log(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .collect()
}

fn truncate_filename(value: &str) -> String {
    if value.len() <= MAX_FILENAME_BYTES {
        return value.to_string();
    }
    let mut end = MAX_FILENAME_BYTES;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

fn public_multipart_error(error: &MultipartError) -> (StatusCode, String) {
    let status = error.status();
    error!("Failed to read multipart upload: {error}");
    let message = if status == StatusCode::PAYLOAD_TOO_LARGE {
        "Upload exceeds the 64 MiB limit"
    } else {
        "Invalid multipart upload"
    };
    (status, message.to_string())
}

fn map_create_session_error(error: &CreateSessionError) -> (StatusCode, String) {
    error!("Failed to create session: {error}");
    match error {
        CreateSessionError::SessionLimit => (
            StatusCode::TOO_MANY_REQUESTS,
            "Too many active sessions".to_string(),
        ),
        CreateSessionError::StorageLimit => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "PDF storage limit exceeded".to_string(),
        ),
        CreateSessionError::PageStore(_) | CreateSessionError::ShuttingDown => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create session".to_string(),
        ),
    }
}

pub async fn upload_pdf(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> RouteResult<Response> {
    let span = tracing::info_span!("upload_pdf");
    async move {
        let _upload_permit = state.upload_semaphore().acquire().await.map_err(|_| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Server is shutting down".to_string(),
            )
        })?;

        // Reserve a session slot before reading up to 64 MiB from the client.
        let slot = state
            .try_acquire_session_slot()
            .map_err(|error| map_create_session_error(&error))?;

        let mut field_count = 0usize;
        loop {
            let Some(field) = multipart
                .next_field()
                .await
                .map_err(|error| public_multipart_error(&error))?
            else {
                break;
            };
            field_count += 1;
            if field_count > MAX_MULTIPART_FIELDS {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Too many multipart fields".to_string(),
                ));
            }
            if field.name() == Some("file") {
                let filename = truncate_filename(field.file_name().unwrap_or("document.pdf"));

                let data = field
                    .bytes()
                    .await
                    .map_err(|error| public_multipart_error(&error))?;
                if data.len() > UPLOAD_BODY_LIMIT {
                    return Err((
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "Upload exceeds the 64 MiB limit".to_string(),
                    ));
                }

                // Reserve source byte budget before spawning PDF parsing.
                let source_reservation = state
                    .try_reserve_source_bytes(data.len())
                    .map_err(|error| map_create_session_error(&error))?;

                let data = Vec::from(data);
                let doc = spawn_blocking_traced(move || PdfDocument::from_bytes(data))
                    .await
                    .map_err(|error| {
                        error!("PDF parsing task panicked: {error}");
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "PDF parsing failed".to_string(),
                        )
                    })?
                    .map_err(|error| {
                        error!("Failed to parse PDF: {error}");
                        (StatusCode::BAD_REQUEST, "Invalid PDF document".to_string())
                    })?;

                let page_count = doc.page_count();
                let session_id = state
                    .create_session_with_reservations(
                        doc,
                        filename.clone(),
                        slot,
                        source_reservation,
                    )
                    .await
                    .map_err(|error| map_create_session_error(&error))?;

                info!(
                    "Created session {} for {} ({} pages)",
                    session_id,
                    sanitize_for_log(&filename),
                    page_count
                );

                let redirect_url = format!("/view/{session_id}/1");
                if headers.get("HX-Request").is_some() {
                    return Response::builder()
                        .status(StatusCode::OK)
                        .header("HX-Redirect", redirect_url)
                        .body(Body::empty())
                        .or_internal_error();
                }

                return Response::builder()
                    .status(StatusCode::SEE_OTHER)
                    .header(header::LOCATION, redirect_url)
                    .body(Body::empty())
                    .or_internal_error();
            }
        }

        Err((StatusCode::BAD_REQUEST, "No file uploaded".to_string()))
    }
    .instrument(span)
    .await
}
