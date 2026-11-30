mod background;
mod document;
pub(crate) mod font;
mod geometry;
mod layout;
pub mod overlay;
mod page_index;
mod render;
mod stext;
pub mod subset;
mod text;
pub mod writer;

pub use background::PageBackground;
pub use document::{MAX_PAGE_COUNT, MAX_PDF_BYTES, PdfDocument};
pub use geometry::{BoundingBox, PageGeometry, PageRotation, ValidRect};
pub use layout::PositionedLine;
pub use overlay::{
    OverlayOptions, PdfOverlay, PlacedLine, TranslationOverlay, combine_pdfs,
    extract_single_page_from_document, extract_single_page_pdf,
};
pub use page_index::PageIndex;
pub use render::{
    PageRenderer, PageSize, render_page_from_bytes, render_single_page_png,
    render_single_page_png_owned,
};
#[cfg(feature = "webp")]
pub use render::{render_single_page_webp, render_single_page_webp_owned};
pub use subset::{SubsetFont, SubsetOutcome, SubsetTag, subset_truetype_font};
pub use text::{LineStructure, SourceLineStructure, TextAlignment, TextBlock, TextExtractor};
