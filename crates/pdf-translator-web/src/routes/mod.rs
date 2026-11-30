pub mod batch;
pub mod download;
pub mod pages;
pub mod settings;
pub mod translate;
pub mod upload;
pub mod viewer;

pub use batch::{start_translate_all, translate_all_stream};
pub use download::download_pdf;
pub use pages::{index, view_page, view_page_redirect};
pub use settings::{toggle_auto_translate, update_settings};
pub use translate::{prefetch_page, translate_page};
pub use upload::upload_pdf;
pub use viewer::{get_page_image, get_page_view, get_page_view_query, set_view_mode};

use pdf_translator_core::PageIndex;
use serde::Deserialize as SerdeDeserialize;

use crate::helpers::{OneBasedPage, SessionId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageVariant {
    Original,
    Translated,
}

impl PageVariant {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::Translated => "translated",
        }
    }
}

#[derive(SerdeDeserialize, Default)]
pub struct PageImageQuery {
    #[serde(default)]
    pub translated: Option<String>,
}

impl PageImageQuery {
    pub const fn variant(&self) -> PageVariant {
        if self.translated.is_some() {
            PageVariant::Translated
        } else {
            PageVariant::Original
        }
    }
}

#[derive(SerdeDeserialize, Default)]
pub struct PageViewQuery {
    #[serde(default)]
    pub page: Option<OneBasedPage>,
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(SerdeDeserialize, Default)]
pub struct ViewPageQuery {
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(SerdeDeserialize, Default)]
pub struct TranslateForm {
    #[serde(default)]
    pub force: Option<String>,
}

impl TranslateForm {
    pub const fn is_forced(&self) -> bool {
        self.force.is_some()
    }
}

#[derive(SerdeDeserialize)]
pub struct SettingsForm {
    pub source_lang: Option<String>,
    pub target_lang: Option<String>,
    pub text_color: Option<String>,
}

const PREFETCH_BACKWARD: usize = 1;
const PREFETCH_FORWARD: usize = 2;

pub fn prefetch_links(session_id: SessionId, page: PageIndex, page_count: usize) -> Option<String> {
    let page = page.as_usize();
    let start = page.saturating_sub(PREFETCH_BACKWARD);
    let end = (page + PREFETCH_FORWARD + 1).min(page_count);

    let links: Vec<_> = (start..end)
        .filter(|&p| p != page)
        .map(|p| format!("</api/page/{session_id}/{p}>; rel=prefetch; as=image"))
        .collect();

    (!links.is_empty()).then(|| links.join(", "))
}
