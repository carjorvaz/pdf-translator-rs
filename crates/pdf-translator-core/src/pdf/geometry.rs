use std::collections::HashSet;
use std::fmt::Write as _;

use hayro_syntax::{
    object::{Dict, MaybeRef, Number, Object, ObjectIdentifier},
    page::Page,
    xref::XRef,
};

use crate::error::{Error, Result};

pub(super) const MAX_INDIRECT_CHAIN_DEPTH: usize = 64;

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
}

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
            && y0 < y1
            && (x1 - x0).is_finite()
            && (y1 - y0).is_finite();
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
    pub fn try_union(self, other: Self) -> Option<Self> {
        Self::try_new(
            self.x0.min(other.x0),
            self.y0.min(other.y0),
            self.x1.max(other.x1),
            self.y1.max(other.y1),
        )
    }

    #[must_use]
    pub fn intersect(self, other: Self) -> Option<Self> {
        Self::try_new(
            self.x0.max(other.x0),
            self.y0.max(other.y0),
            self.x1.min(other.x1),
            self.y1.min(other.y1),
        )
    }

    pub fn overlaps_significantly(self, other: Self, min_ratio: f32) -> bool {
        // Compute areas in f64 so valid f32 extents never underflow to 0 or overflow to inf.
        let inter_w =
            (f64::from(self.x1.min(other.x1)) - f64::from(self.x0.max(other.x0))).max(0.0);
        let inter_h =
            (f64::from(self.y1.min(other.y1)) - f64::from(self.y0.max(other.y0))).max(0.0);
        let inter_area = inter_w * inter_h;
        let area_self =
            (f64::from(self.x1) - f64::from(self.x0)) * (f64::from(self.y1) - f64::from(self.y0));
        let area_other = (f64::from(other.x1) - f64::from(other.x0))
            * (f64::from(other.y1) - f64::from(other.y0));
        let smaller = area_self.min(area_other);
        smaller > 0.0 && inter_area / smaller >= f64::from(min_ratio)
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

    pub const fn content_matrix(self) -> [f32; 6] {
        let [left, bottom, right, top] = self.visible_box.as_array();
        match self.rotation {
            PageRotation::Deg0 => [1.0, 0.0, 0.0, 1.0, left, bottom],
            PageRotation::Deg90 => [0.0, 1.0, -1.0, 0.0, right, bottom],
            PageRotation::Deg180 => [-1.0, 0.0, 0.0, -1.0, right, top],
            PageRotation::Deg270 => [0.0, -1.0, 1.0, 0.0, left, top],
        }
    }

    pub const fn user_to_local(self, x: f32, y: f32) -> (f32, f32) {
        let [left, bottom, right, top] = self.visible_box.as_array();
        match self.rotation {
            PageRotation::Deg0 => (x - left, y - bottom),
            PageRotation::Deg90 => (y - bottom, right - x),
            PageRotation::Deg180 => (right - x, top - y),
            PageRotation::Deg270 => (top - y, x - left),
        }
    }

    pub(crate) fn from_hayro_page(page: &Page<'_>) -> Result<Self> {
        Self::from_hayro_dict(page.xref(), page.raw())
    }

    pub(crate) fn from_hayro_dict(xref: &XRef, page_dict: &Dict<'_>) -> Result<Self> {
        let mut current = page_dict.clone();
        let mut visited: HashSet<ObjectIdentifier> = HashSet::new();
        let mut depth = 0_usize;
        let mut crop_box = None;
        let mut media_box = None;
        let mut rotation = None;

        loop {
            if crop_box.is_none() && current.contains_key(b"CropBox") {
                let raw = current
                    .get_raw::<Object<'_>>(b"CropBox")
                    .ok_or_else(|| Error::PdfStructure("CropBox is not an array".to_string()))?;
                if !matches!(raw, MaybeRef::NotRef(Object::Null(_))) {
                    crop_box = Some(parse_page_box(xref, &raw, "CropBox")?);
                }
            }
            if media_box.is_none() && current.contains_key(b"MediaBox") {
                let raw = current
                    .get_raw::<Object<'_>>(b"MediaBox")
                    .ok_or_else(|| Error::PdfStructure("MediaBox is not an array".to_string()))?;
                if !matches!(raw, MaybeRef::NotRef(Object::Null(_))) {
                    media_box = Some(parse_page_box(xref, &raw, "MediaBox")?);
                }
            }
            if rotation.is_none() && current.contains_key(b"Rotate") {
                let raw = current
                    .get_raw::<Object<'_>>(b"Rotate")
                    .ok_or_else(|| Error::PdfStructure("Rotate is not an integer".to_string()))?;
                if !matches!(raw, MaybeRef::NotRef(Object::Null(_))) {
                    rotation = Some(parse_page_rotation(xref, &raw)?);
                }
            }

            match current.get_raw::<Object<'_>>(b"Parent") {
                Some(MaybeRef::Ref(parent_ref)) => {
                    depth += 1;
                    if depth > MAX_INDIRECT_CHAIN_DEPTH {
                        return Err(Error::PdfStructure(format!(
                            "Page Parent chain exceeded maximum depth ({MAX_INDIRECT_CHAIN_DEPTH})"
                        )));
                    }
                    let parent_id = ObjectIdentifier::from(parent_ref);
                    if !visited.insert(parent_id) {
                        return Err(Error::PdfStructure(format!(
                            "Cycle in page Parent chain at {parent_id:?}"
                        )));
                    }
                    let Some(resolved) = xref.get::<Object<'_>>(parent_id) else {
                        return Err(Error::PdfStructure(format!(
                            "Failed to get Pages node {parent_id:?}: object not found"
                        )));
                    };
                    let Object::Dict(parent_dict) = resolved else {
                        return Err(Error::PdfStructure(
                            "Page tree object is not a dictionary".to_string(),
                        ));
                    };
                    current = parent_dict;
                }
                Some(MaybeRef::NotRef(Object::Null(_))) | None => break,
                Some(MaybeRef::NotRef(_)) => {
                    return Err(Error::PdfStructure(
                        "Page Parent is not an indirect reference".to_string(),
                    ));
                }
            }
        }

        // ISO 32000-1 §14.11.2.1: visible area is CropBox clipped to MediaBox.
        let visible_box = match (crop_box, media_box) {
            (Some(crop), Some(media)) => crop.intersect(media).ok_or_else(|| {
                Error::PdfStructure("CropBox does not intersect MediaBox".to_string())
            })?,
            (None, Some(media)) => media,
            (Some(crop), None) => crop,
            (None, None) => {
                return Err(Error::PdfStructure(
                    "Page tree does not define an inherited MediaBox".to_string(),
                ));
            }
        };
        Ok(Self {
            visible_box,
            rotation: rotation.unwrap_or_default(),
        })
    }
}

fn resolve_hayro_object<'a>(
    xref: &'a XRef,
    raw: &MaybeRef<Object<'a>>,
    label: &str,
) -> Result<Object<'a>> {
    match raw {
        MaybeRef::Ref(obj_ref) => {
            let id = ObjectIdentifier::from(*obj_ref);
            xref.get::<Object<'a>>(id).ok_or_else(|| {
                Error::PdfStructure(format!(
                    "Failed to resolve {label} {id:?}: object not found"
                ))
            })
        }
        MaybeRef::NotRef(object) => Ok(object.clone()),
    }
}

fn parse_page_box(xref: &XRef, raw: &MaybeRef<Object<'_>>, name: &str) -> Result<ValidRect> {
    let object = resolve_hayro_object(xref, raw, name)?;
    let Object::Array(array) = object else {
        return Err(Error::PdfStructure(format!("{name} is not an array")));
    };

    let mut parsed = [0.0_f32; 4];
    let mut count = 0_usize;
    for item in array.raw_iter() {
        if count >= 4 {
            return Err(Error::PdfStructure(format!(
                "{name} must contain four numbers, found more than 4"
            )));
        }
        let resolved = resolve_hayro_object(xref, &item, name)?;
        let Object::Number(number) = resolved else {
            return Err(Error::PdfStructure(format!(
                "{name} entry {} is not numeric",
                count + 1
            )));
        };
        parsed[count] = number.as_f32();
        count += 1;
    }
    if count != 4 {
        return Err(Error::PdfStructure(format!(
            "{name} must contain four numbers, found {count}"
        )));
    }

    // ISO 32000-1 §7.9.5 permits any two diagonally opposite corners; normalize
    // to [llx, lly, urx, ury] before validating non-empty bounds.
    let normalized = [
        parsed[0].min(parsed[2]),
        parsed[1].min(parsed[3]),
        parsed[0].max(parsed[2]),
        parsed[1].max(parsed[3]),
    ];
    ValidRect::from_array(normalized).ok_or_else(|| {
        Error::PdfStructure(format!("{name} does not define finite positive bounds"))
    })
}

fn number_is_integer(number: Number) -> bool {
    let mut buf = String::new();
    let _ = write!(buf, "{number}");
    !buf.bytes()
        .any(|b| matches!(b, b'.' | b'e' | b'E' | b'N' | b'i'))
}

fn parse_page_rotation(xref: &XRef, raw: &MaybeRef<Object<'_>>) -> Result<PageRotation> {
    let object = resolve_hayro_object(xref, raw, "Rotate")?;
    let Object::Number(number) = object else {
        return Err(Error::PdfStructure("Rotate is not an integer".to_string()));
    };
    if !number_is_integer(number) {
        return Err(Error::PdfStructure("Rotate is not an integer".to_string()));
    }
    let rotation = number.as_i64();
    PageRotation::try_from_degrees(rotation).ok_or_else(|| {
        Error::PdfStructure(format!("Rotate must be a multiple of 90, found {rotation}"))
    })
}
