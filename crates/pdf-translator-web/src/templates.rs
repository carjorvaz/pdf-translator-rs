//! Askama templates for full pages and HTMX fragments.

use askama::Template;
use askama_web::WebTemplate;
use pdf_translator_core::{LanguageOption, PageIndex, source_languages};

use crate::state::{JobState, ViewMode};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaginationSwap {
    Inline,
    OutOfBand,
}

impl PaginationSwap {
    pub const fn is_oob(self) -> bool {
        matches!(self, Self::OutOfBand)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageStatus {
    Untranslated,
    Translated,
}

impl PageStatus {
    pub const fn from_bool(translated: bool) -> Self {
        if translated {
            Self::Translated
        } else {
            Self::Untranslated
        }
    }

    pub const fn is_translated(self) -> bool {
        matches!(self, Self::Translated)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadStatus {
    Unavailable,
    Available,
}

impl DownloadStatus {
    pub const fn from_bool(available: bool) -> Self {
        if available {
            Self::Available
        } else {
            Self::Unavailable
        }
    }

    pub const fn is_available(self) -> bool {
        matches!(self, Self::Available)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoTranslateState {
    Disabled,
    Enabled,
}

impl AutoTranslateState {
    pub const fn from_bool(enabled: bool) -> Self {
        if enabled {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }

    pub const fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PageNav {
    page: usize,
    page_count: usize,
    swap: PaginationSwap,
}

impl PageNav {
    pub const fn new(page: usize, page_count: usize, swap: PaginationSwap) -> Self {
        Self {
            page,
            page_count,
            swap,
        }
    }

    pub const fn prev_page(&self) -> usize {
        self.page.saturating_sub(1)
    }

    pub const fn next_page(&self) -> usize {
        if self.page + 1 < self.page_count {
            self.page + 1
        } else {
            self.page
        }
    }

    pub const fn is_oob(&self) -> bool {
        self.swap.is_oob()
    }
}

#[derive(Template, WebTemplate)]
#[template(path = "index.html")]
pub struct IndexTemplate;

#[derive(Template, WebTemplate)]
#[template(path = "app.html")]
pub struct AppTemplate {
    pub session_id: String,
    pub filename: String,
    pub page_count: usize,
    pub page: usize,
    pub download: DownloadStatus,
    pub page_status: PageStatus,
    pub source_languages: Vec<LanguageOption>,
    pub target_languages: Vec<LanguageOption>,
    pub current_source: String,
    pub current_target: String,
    pub current_color: String,
    pub view_mode: ViewMode,
    pub auto_translate: AutoTranslateState,
    pub nav: PageNav,
}

impl AppTemplate {
    #[allow(clippy::too_many_arguments)]
    pub fn at_page(
        session_id: String,
        filename: String,
        page_count: usize,
        page: PageIndex,
        is_translated: bool,
        has_translations: bool,
        target_languages: Vec<LanguageOption>,
        current_source: String,
        current_target: String,
        current_color: String,
        view_mode: ViewMode,
        auto_translate: bool,
    ) -> Self {
        let page = page.as_usize();
        Self {
            session_id,
            filename,
            page_count,
            page,
            download: DownloadStatus::from_bool(has_translations),
            page_status: PageStatus::from_bool(is_translated),
            source_languages: source_languages(),
            target_languages,
            current_source,
            current_target,
            current_color,
            view_mode,
            auto_translate: AutoTranslateState::from_bool(auto_translate),
            nav: PageNav::new(page, page_count, PaginationSwap::Inline),
        }
    }

    pub const fn is_translated(&self) -> bool {
        self.page_status.is_translated()
    }

    pub const fn has_translations(&self) -> bool {
        self.download.is_available()
    }
}

#[derive(Template, WebTemplate)]
#[template(path = "partials/viewer_fragment.html")]
pub struct ViewerFragmentTemplate {
    pub session_id: String,
    pub page: usize,
    pub page_count: usize,
    pub page_status: PageStatus,
    pub download: DownloadStatus,
    pub view_mode: ViewMode,
    pub auto_translate: AutoTranslateState,
    pub nav: PageNav,
}

impl ViewerFragmentTemplate {
    pub const fn new(
        session_id: String,
        page: PageIndex,
        page_count: usize,
        is_translated: bool,
        has_any_translations: bool,
        view_mode: ViewMode,
        auto_translate: bool,
    ) -> Self {
        let page = page.as_usize();
        Self {
            session_id,
            page,
            page_count,
            page_status: PageStatus::from_bool(is_translated),
            download: DownloadStatus::from_bool(has_any_translations),
            view_mode,
            auto_translate: AutoTranslateState::from_bool(auto_translate),
            nav: PageNav::new(page, page_count, PaginationSwap::OutOfBand),
        }
    }

    pub const fn is_translated(&self) -> bool {
        self.page_status.is_translated()
    }

    pub const fn has_translations(&self) -> bool {
        self.download.is_available()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranslateOutcome {
    Succeeded {
        version: u64,
        from_cache: bool,
    },
    Failed {
        previous_version: Option<u64>,
        error: String,
    },
}

#[derive(Template, WebTemplate)]
#[template(path = "partials/translate_result.html")]
pub struct TranslateResultTemplate {
    pub session_id: String,
    pub page: usize,
    pub outcome: TranslateOutcome,
}

impl TranslateResultTemplate {
    pub const fn success(
        session_id: String,
        page: PageIndex,
        version: u64,
        from_cache: bool,
    ) -> Self {
        Self {
            session_id,
            page: page.as_usize(),
            outcome: TranslateOutcome::Succeeded {
                version,
                from_cache,
            },
        }
    }

    pub const fn error(
        session_id: String,
        page: PageIndex,
        previous_version: Option<u64>,
        error: String,
    ) -> Self {
        Self {
            session_id,
            page: page.as_usize(),
            outcome: TranslateOutcome::Failed {
                previous_version,
                error,
            },
        }
    }

    pub const fn is_error(&self) -> bool {
        matches!(self.outcome, TranslateOutcome::Failed { .. })
    }

    pub const fn is_translated(&self) -> bool {
        self.translated_version().is_some()
    }

    pub const fn translated_version(&self) -> Option<u64> {
        match &self.outcome {
            TranslateOutcome::Succeeded { version, .. } => Some(*version),
            TranslateOutcome::Failed {
                previous_version, ..
            } => *previous_version,
        }
    }

    pub const fn version(&self) -> u64 {
        match self.translated_version() {
            Some(version) => version,
            None => 0,
        }
    }

    pub const fn message(&self) -> &str {
        match &self.outcome {
            TranslateOutcome::Succeeded {
                from_cache: true, ..
            } => "Loaded from cache",
            TranslateOutcome::Succeeded {
                from_cache: false, ..
            } => "Translation complete",
            TranslateOutcome::Failed { error, .. } => error.as_str(),
        }
    }
}

#[derive(Template, WebTemplate, Default)]
#[template(path = "partials/settings_cleared.html")]
pub struct SettingsClearedTemplate;

#[derive(Template, WebTemplate)]
#[template(path = "partials/auto_translate_toggle.html")]
pub struct AutoTranslateToggleTemplate {
    pub session_id: String,
    pub auto_translate: AutoTranslateState,
}

/// Typed presentation states for batch translation progress and SSE events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgressView {
    /// Initial HTTP 202 response establishing the SSE connection.
    Connect { total: usize },
    /// In-flight SSE `progress` update.
    Running { completed: usize, total: usize },
    /// Terminal SSE `complete` event on success.
    Succeeded { completed: usize, total: usize },
    /// Terminal SSE `complete` event on error or cancellation.
    Failed {
        completed: usize,
        total: usize,
        error: String,
    },
}

impl ProgressView {
    pub fn from_job_state(state: &JobState) -> Self {
        match state {
            JobState::Idle => Self::Running {
                completed: 0,
                total: 0,
            },
            JobState::Running { completed, total } => Self::Running {
                completed: *completed,
                total: *total,
            },
            JobState::Succeeded { completed, total } => Self::Succeeded {
                completed: *completed,
                total: *total,
            },
            JobState::Failed {
                completed,
                total,
                error,
            } => Self::Failed {
                completed: *completed,
                total: *total,
                error: error.clone(),
            },
            JobState::Cancelled { completed, total } => Self::Failed {
                completed: *completed,
                total: *total,
                error: "Translation cancelled because settings changed".to_string(),
            },
        }
    }
}

#[derive(Template, WebTemplate)]
#[template(path = "partials/progress.html")]
pub struct ProgressTemplate {
    pub session_id: String,
    pub view: ProgressView,
}

impl ProgressTemplate {
    pub const fn connect(session_id: String, total: usize) -> Self {
        Self {
            session_id,
            view: ProgressView::Connect { total },
        }
    }

    pub fn from_job_state(session_id: String, state: &JobState) -> Self {
        Self {
            session_id,
            view: ProgressView::from_job_state(state),
        }
    }

    pub const fn connect_sse(&self) -> bool {
        matches!(self.view, ProgressView::Connect { .. })
    }

    pub const fn is_done(&self) -> bool {
        matches!(
            self.view,
            ProgressView::Succeeded { .. } | ProgressView::Failed { .. }
        )
    }

    pub const fn has_error(&self) -> bool {
        matches!(self.view, ProgressView::Failed { .. })
    }

    pub const fn event_name(&self) -> &'static str {
        if self.is_done() {
            "complete"
        } else {
            "progress"
        }
    }

    pub const fn percent(&self) -> usize {
        match &self.view {
            ProgressView::Connect { .. } => 0,
            ProgressView::Succeeded { .. } => 100,
            ProgressView::Running { completed, total }
            | ProgressView::Failed {
                completed, total, ..
            } => {
                if *total > 0 {
                    let pct = completed.saturating_mul(100) / *total;
                    if pct > 100 { 100 } else { pct }
                } else {
                    0
                }
            }
        }
    }

    pub fn message(&self) -> String {
        match &self.view {
            ProgressView::Connect { total } => format!("Translating page 1 of {total}..."),
            ProgressView::Running { completed, total } => {
                let next = (*completed + 1).min((*total).max(1));
                format!("Translating page {next} of {total}...")
            }
            ProgressView::Succeeded { completed, total } => {
                format!("Completed {completed} of {total} pages")
            }
            ProgressView::Failed { error, .. } => error.clone(),
        }
    }

    pub const fn toast_type(&self) -> &'static str {
        if self.has_error() { "error" } else { "success" }
    }

    pub fn toast_message(&self) -> String {
        match &self.view {
            ProgressView::Failed { error, .. } => error.clone(),
            ProgressView::Succeeded { completed, .. } | ProgressView::Running { completed, .. } => {
                format!("Translated {completed} pages")
            }
            ProgressView::Connect { .. } => "Translated 0 pages".to_string(),
        }
    }
}

#[derive(Template, WebTemplate)]
#[template(path = "partials/view_mode.html")]
pub struct ViewModeTemplate {
    pub session_id: String,
    pub page: usize,
    pub page_count: usize,
    pub page_status: PageStatus,
    pub auto_translate: AutoTranslateState,
    pub view_mode: ViewMode,
    pub nav: PageNav,
}

impl ViewModeTemplate {
    pub const fn new(
        session_id: String,
        page: PageIndex,
        page_count: usize,
        is_translated: bool,
        auto_translate: bool,
        view_mode: ViewMode,
    ) -> Self {
        let page = page.as_usize();
        Self {
            session_id,
            page,
            page_count,
            page_status: PageStatus::from_bool(is_translated),
            auto_translate: AutoTranslateState::from_bool(auto_translate),
            view_mode,
            nav: PageNav::new(page, page_count, PaginationSwap::OutOfBand),
        }
    }

    pub const fn is_translated(&self) -> bool {
        self.page_status.is_translated()
    }
}
