use std::collections::HashSet;

use lopdf::{Document, Object, ObjectId};

use crate::error::{Error, Result};

/// Raw bounding box `(x0, y0, x1, y1)` in PDF/MuPDF coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoundingBox {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl BoundingBox {
    pub const fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self { x0, y0, x1, y1 }
    }

    pub fn width(&self) -> f32 {
        self.x1 - self.x0
    }

    pub fn height(&self) -> f32 {
        self.y1 - self.y0
    }

    pub const fn as_array(self) -> [f32; 4] {
        [self.x0, self.y0, self.x1, self.y1]
    }

    pub const fn from_rect(rect: mupdf::Rect) -> Self {
        Self {
            x0: rect.x0,
            y0: rect.y0,
            x1: rect.x1,
            y1: rect.y1,
        }
    }

    pub const fn from_quad(quad: &mupdf::Quad) -> Self {
        let x0 = quad.ul.x.min(quad.ur.x).min(quad.ll.x).min(quad.lr.x);
        let y0 = quad.ul.y.min(quad.ur.y).min(quad.ll.y).min(quad.lr.y);
        let x1 = quad.ul.x.max(quad.ur.x).max(quad.ll.x).max(quad.lr.x);
        let y1 = quad.ul.y.max(quad.ur.y).max(quad.ll.y).max(quad.lr.y);
        Self { x0, y0, x1, y1 }
    }
}

/// Non-empty, finite rectangle guaranteeing `x0 < x1` and `y0 < y1`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ValidRect {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

impl ValidRect {
    pub fn try_new(x0: f32, y0: f32, x1: f32, y1: f32) -> Option<Self> {
        let valid = x0.is_finite()
            && y0.is_finite()
            && x1.is_finite()
            && y1.is_finite()
            && x0 < x1
            && y0 < y1;
        valid.then_some(Self { x0, y0, x1, y1 })
    }

    pub fn from_bbox(bbox: BoundingBox) -> Option<Self> {
        Self::try_new(bbox.x0, bbox.y0, bbox.x1, bbox.y1)
    }

    pub fn from_array(values: [f32; 4]) -> Option<Self> {
        Self::try_new(values[0], values[1], values[2], values[3])
    }

    pub const fn x0(self) -> f32 {
        self.x0
    }

    pub const fn y0(self) -> f32 {
        self.y0
    }

    pub const fn x1(self) -> f32 {
        self.x1
    }

    pub const fn y1(self) -> f32 {
        self.y1
    }

    pub const fn width(self) -> f32 {
        self.x1 - self.x0
    }

    pub const fn height(self) -> f32 {
        self.y1 - self.y0
    }

    pub const fn center_x(self) -> f32 {
        f32::midpoint(self.x0, self.x1)
    }

    pub const fn as_array(self) -> [f32; 4] {
        [self.x0, self.y0, self.x1, self.y1]
    }

    pub const fn to_bbox(self) -> BoundingBox {
        BoundingBox {
            x0: self.x0,
            y0: self.y0,
            x1: self.x1,
            y1: self.y1,
        }
    }

    pub fn clip_to(self, max_width: f32, max_height: f32) -> Option<Self> {
        if !max_width.is_finite()
            || !max_height.is_finite()
            || max_width <= 0.0
            || max_height <= 0.0
        {
            return None;
        }
        Self::try_new(
            self.x0.clamp(0.0, max_width),
            self.y0.clamp(0.0, max_height),
            self.x1.clamp(0.0, max_width),
            self.y1.clamp(0.0, max_height),
        )
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    pub fn overlaps_significantly(self, other: Self, min_ratio: f32) -> bool {
        let width = (self.x1.min(other.x1) - self.x0.max(other.x0)).max(0.0);
        let height = (self.y1.min(other.y1) - self.y0.max(other.y0)).max(0.0);
        let intersection = width * height;
        let smaller = (self.width() * self.height()).min(other.width() * other.height());
        smaller > 0.0 && intersection / smaller >= min_ratio
    }
}

impl TryFrom<BoundingBox> for ValidRect {
    type Error = Error;

    fn try_from(value: BoundingBox) -> Result<Self> {
        Self::from_bbox(value).ok_or_else(|| {
            Error::PdfOverlay("Translation bounding box must be finite and non-empty".to_string())
        })
    }
}

impl From<ValidRect> for BoundingBox {
    fn from(value: ValidRect) -> Self {
        value.to_bbox()
    }
}

/// Effective clockwise PDF page rotation (ISO 32000-1 requires a multiple of 90).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PageRotation {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

impl PageRotation {
    pub const fn try_from_degrees(degrees: i64) -> Option<Self> {
        match degrees.rem_euclid(360) {
            0 => Some(Self::Deg0),
            90 => Some(Self::Deg90),
            180 => Some(Self::Deg180),
            270 => Some(Self::Deg270),
            _ => None,
        }
    }

    pub const fn as_degrees(self) -> i64 {
        match self {
            Self::Deg0 => 0,
            Self::Deg90 => 90,
            Self::Deg180 => 180,
            Self::Deg270 => 270,
        }
    }
}

/// Validated visible page bounds (`CropBox` or inherited `MediaBox`) and
/// clockwise rotation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageGeometry {
    visible_box: ValidRect,
    rotation: PageRotation,
}

impl PageGeometry {
    pub const fn new(visible_box: ValidRect, rotation: PageRotation) -> Self {
        Self {
            visible_box,
            rotation,
        }
    }

    pub const fn visible_box(self) -> ValidRect {
        self.visible_box
    }

    pub const fn rotation(self) -> PageRotation {
        self.rotation
    }

    /// Normalized visible-page box `[0, 0, width, height]` after rotation.
    pub const fn local_box(self) -> ValidRect {
        let width = self.visible_box.width();
        let height = self.visible_box.height();
        let (local_w, local_h) = match self.rotation {
            PageRotation::Deg90 | PageRotation::Deg270 => (height, width),
            PageRotation::Deg0 | PageRotation::Deg180 => (width, height),
        };
        ValidRect {
            x0: 0.0,
            y0: 0.0,
            x1: local_w,
            y1: local_h,
        }
    }

    /// Map normalized rotated MuPDF page space back to unrotated PDF user space.
    pub const fn content_matrix(self) -> [f32; 6] {
        let [left, bottom, right, top] = self.visible_box.as_array();
        match self.rotation {
            PageRotation::Deg0 => [1.0, 0.0, 0.0, 1.0, left, bottom],
            PageRotation::Deg90 => [0.0, 1.0, -1.0, 0.0, right, bottom],
            PageRotation::Deg180 => [-1.0, 0.0, 0.0, -1.0, right, top],
            PageRotation::Deg270 => [0.0, -1.0, 1.0, 0.0, left, top],
        }
    }

    /// Map a point in unrotated PDF user space into normalized rotated local space.
    pub const fn user_to_local(self, x: f32, y: f32) -> (f32, f32) {
        let [left, bottom, right, top] = self.visible_box.as_array();
        match self.rotation {
            PageRotation::Deg0 => (x - left, y - bottom),
            PageRotation::Deg90 => (y - bottom, right - x),
            PageRotation::Deg180 => (right - x, top - y),
            PageRotation::Deg270 => (top - y, x - left),
        }
    }

    /// Resolve inherited `CropBox`, `MediaBox`, and `Rotate` for `page_id`
    /// with cycle protection on the `/Parent` chain and indirect references.
    pub(crate) fn from_lopdf_page(doc: &Document, page_id: ObjectId) -> Result<Self> {
        let page_obj = doc
            .get_object(page_id)
            .map_err(|e| Error::Lopdf(format!("Failed to get page object: {e}")))?;
        Self::from_lopdf_object(doc, page_obj)
    }

    pub(crate) fn from_lopdf_object(doc: &Document, page_obj: &Object) -> Result<Self> {
        let mut current = page_obj;
        let mut visited = HashSet::new();
        let mut crop_box = None;
        let mut media_box = None;
        let mut rotation = None;

        loop {
            let Object::Dictionary(dictionary) = current else {
                return Err(Error::Lopdf(
                    "Page tree object is not a dictionary".to_string(),
                ));
            };

            if crop_box.is_none()
                && let Ok(value) = dictionary.get(b"CropBox")
            {
                crop_box = Some(parse_page_box(doc, value, "CropBox")?);
            }
            if media_box.is_none()
                && let Ok(value) = dictionary.get(b"MediaBox")
            {
                media_box = Some(parse_page_box(doc, value, "MediaBox")?);
            }
            if rotation.is_none()
                && let Ok(value) = dictionary.get(b"Rotate")
            {
                rotation = Some(parse_page_rotation(doc, value)?);
            }

            match dictionary.get(b"Parent").ok() {
                Some(Object::Reference(parent_id)) => {
                    if !visited.insert(*parent_id) {
                        return Err(Error::Lopdf(format!(
                            "Cycle in page Parent chain at {parent_id:?}"
                        )));
                    }
                    current = doc.get_object(*parent_id).map_err(|error| {
                        Error::Lopdf(format!("Failed to get Pages node {parent_id:?}: {error}"))
                    })?;
                }
                Some(_) => {
                    return Err(Error::Lopdf(
                        "Page Parent is not an indirect reference".to_string(),
                    ));
                }
                None => break,
            }
        }

        let visible_box = crop_box.or(media_box).ok_or_else(|| {
            Error::Lopdf("Page tree does not define an inherited MediaBox".to_string())
        })?;
        Ok(Self {
            visible_box,
            rotation: rotation.unwrap_or_default(),
        })
    }
}

fn parse_page_box<'a>(doc: &'a Document, mut object: &'a Object, name: &str) -> Result<ValidRect> {
    let mut visited = HashSet::new();
    while let Object::Reference(object_id) = object {
        if !visited.insert(*object_id) {
            return Err(Error::Lopdf(format!(
                "Cycle while resolving {name} at {object_id:?}"
            )));
        }
        object = doc.get_object(*object_id).map_err(|error| {
            Error::Lopdf(format!("Failed to resolve {name} {object_id:?}: {error}"))
        })?;
    }

    let Object::Array(values) = object else {
        return Err(Error::Lopdf(format!("{name} is not an array")));
    };
    if values.len() != 4 {
        return Err(Error::Lopdf(format!(
            "{name} must contain four numbers, found {}",
            values.len()
        )));
    }

    let mut parsed = [0.0_f32; 4];
    for (index, value) in values.iter().enumerate() {
        parsed[index] = match value {
            #[allow(clippy::cast_precision_loss)]
            Object::Integer(number) => *number as f32,
            Object::Real(number) => *number,
            _ => {
                return Err(Error::Lopdf(format!(
                    "{name} entry {} is not numeric",
                    index + 1
                )));
            }
        };
    }
    ValidRect::from_array(parsed)
        .ok_or_else(|| Error::Lopdf(format!("{name} does not define finite positive bounds")))
}

fn parse_page_rotation<'a>(doc: &'a Document, mut object: &'a Object) -> Result<PageRotation> {
    let mut visited = HashSet::new();
    while let Object::Reference(object_id) = object {
        if !visited.insert(*object_id) {
            return Err(Error::Lopdf(format!(
                "Cycle while resolving Rotate at {object_id:?}"
            )));
        }
        object = doc.get_object(*object_id).map_err(|error| {
            Error::Lopdf(format!("Failed to resolve Rotate {object_id:?}: {error}"))
        })?;
    }

    let Object::Integer(rotation) = object else {
        return Err(Error::Lopdf("Rotate is not an integer".to_string()));
    };
    PageRotation::try_from_degrees(*rotation)
        .ok_or_else(|| Error::Lopdf(format!("Rotate must be a multiple of 90, found {rotation}")))
}
