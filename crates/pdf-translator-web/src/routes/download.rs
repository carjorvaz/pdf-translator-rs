//! Combined translated PDF download route.

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Path, State},
    http::{StatusCode, header},
    response::Response,
};
use futures::stream::{self, StreamExt, TryStreamExt};
use tracing::{Instrument, error};

use crate::helpers::{OptionExt, ResultExt, RouteResult};
use crate::state::AppState;

const PAGE_READ_ERROR: &str = "Failed to read translated page";
const PDF_COMBINE_ERROR: &str = "Failed to combine translated PDF";
const MAX_CONCURRENT_DOWNLOAD_READS: usize = 8;

fn public_internal_error(message: &'static str) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, message.to_string())
}

fn sanitize_filename(filename: &str) -> String {
    let sanitized: String = filename
        .chars()
        .map(|character| {
            if character.is_control() || matches!(character, '/' | '\\') {
                '_'
            } else {
                character
            }
        })
        .collect();

    if sanitized.is_empty() {
        "document.pdf".to_string()
    } else {
        sanitized
    }
}

fn ascii_filename_fallback(filename: &str) -> String {
    filename
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

fn encode_rfc5987(filename: &str) -> String {
    let mut encoded = String::with_capacity(filename.len());
    for byte in filename.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
            )
        {
            encoded.push(char::from(byte));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

pub fn content_disposition(filename: &str) -> String {
    let sanitized = sanitize_filename(filename);
    let download_name = format!("translated_{sanitized}");
    let fallback = ascii_filename_fallback(&download_name);
    let encoded = encode_rfc5987(&download_name);
    format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

pub async fn download_pdf(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> RouteResult<Response> {
    let span = tracing::info_span!("download_pdf", %session_id);
    async move {
        let session = state
            .get_session(&session_id)
            .or_not_found("Session not found")?;

        let snapshot = session
            .download_snapshot()
            .await
            .or_not_found("Session not found")?;
        let page_snapshots = snapshot.page_snapshots;
        let page_count = snapshot.page_count;

        if page_snapshots.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                "No pages translated yet".to_string(),
            ));
        }

        let available: BTreeSet<usize> = page_snapshots
            .iter()
            .map(|page_snapshot| page_snapshot.page().as_usize())
            .collect();
        let missing: Vec<usize> = (0..page_count)
            .filter(|page| !available.contains(page))
            .collect();
        if !missing.is_empty() {
            let missing_list = missing
                .iter()
                .map(|page| (page + 1).to_string())
                .collect::<Vec<_>>()
                .join(", ");
            return Err((
                StatusCode::CONFLICT,
                format!(
                    "Translation incomplete: page(s) {missing_list} of {page_count} \
                     are not translated yet. Finish translating before downloading."
                ),
            ));
        }

        let page_fs = Arc::clone(state.page_fs());
        let read_targets: Vec<(usize, std::path::PathBuf)> = page_snapshots
            .iter()
            .enumerate()
            .map(|(index, stored)| (index, stored.path().to_path_buf()))
            .collect();
        let mut indexed_pages: Vec<(usize, Vec<u8>)> = stream::iter(read_targets)
            .map(|(index, path)| {
                let page_fs = Arc::clone(&page_fs);
                let session_id = session_id.clone();
                async move {
                    let data = page_fs.read_file(path).await.map_err(|read_error| {
                        error!(
                            session_id = %session_id,
                            page_index = index,
                            "Failed to read translated page for download: {read_error}"
                        );
                        public_internal_error(PAGE_READ_ERROR)
                    })?;
                    Ok::<_, (StatusCode, String)>((index, data))
                }
            })
            .buffer_unordered(MAX_CONCURRENT_DOWNLOAD_READS)
            .try_collect()
            .await?;

        indexed_pages.sort_unstable_by_key(|(index, _)| *index);
        let pages: Vec<Vec<u8>> = indexed_pages.into_iter().map(|(_, data)| data).collect();

        let combine_session_id = session_id.clone();
        let combined = tokio::task::spawn_blocking(move || {
            let result = pdf_translator_core::pdf::overlay::combine_pdfs(&pages);
            drop(page_snapshots);
            result
        })
        .await
        .map_err(|join_error| {
            error!(
                session_id = %combine_session_id,
                "PDF combine worker failed: {join_error}"
            );
            public_internal_error(PDF_COMBINE_ERROR)
        })?
        .map_err(|combine_error| {
            error!(
                session_id = %combine_session_id,
                "Failed to combine translated PDF: {combine_error}"
            );
            public_internal_error(PDF_COMBINE_ERROR)
        })?;

        let disposition = content_disposition(&snapshot.original_filename);

        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/pdf")
            .header(header::CONTENT_DISPOSITION, disposition)
            .body(Body::from(combined))
            .or_internal_error()
    }
    .instrument(span)
    .await
}
