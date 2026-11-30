use std::fmt;

use crate::error::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageIndex(i32);

impl PageIndex {
    #[must_use]
    pub const fn new(index: u16) -> Self {
        Self(index as i32)
    }

    #[must_use]
    pub const fn as_i32(self) -> i32 {
        self.0
    }

    #[must_use]
    #[allow(clippy::cast_sign_loss)] // Every constructor enforces non-negative values.
    pub const fn as_usize(self) -> usize {
        self.0 as usize
    }

    pub fn try_from_page_num(page_num: usize, total_pages: usize) -> Result<Self, Error> {
        if page_num >= total_pages {
            return Err(Error::PdfInvalidPage {
                page: page_num,
                total: total_pages,
            });
        }

        let index = i32::try_from(page_num)
            .ok()
            .filter(|&index| index < i32::MAX)
            .ok_or(Error::PdfInvalidPage {
                page: page_num,
                total: total_pages,
            })?;

        Ok(Self(index))
    }
}

impl TryFrom<usize> for PageIndex {
    type Error = Error;

    fn try_from(value: usize) -> Result<Self, Self::Error> {
        let index = i32::try_from(value)
            .ok()
            .filter(|&index| index < i32::MAX)
            .ok_or(Error::PdfInvalidPage {
                page: value,
                total: 0,
            })?;
        Ok(Self(index))
    }
}

impl From<PageIndex> for i32 {
    fn from(index: PageIndex) -> Self {
        index.0
    }
}

impl fmt::Display for PageIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
