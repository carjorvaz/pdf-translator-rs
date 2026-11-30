use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};

use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use hayro_syntax::{
    Pdf,
    object::{
        Dict as HayroDict, MaybeRef, Number as HayroNumber, ObjRef, Object as HayroObject,
        ObjectIdentifier,
    },
    page::Page as HayroPage,
    xref::XRef,
};
use sha2::{Digest, Sha256};

use super::geometry::{MAX_INDIRECT_CHAIN_DEPTH, PageGeometry};
use super::page_index::PageIndex;
use crate::error::{Error, Result};

pub const MAX_PDF_OBJECT_DEPTH: usize = 128;
pub const MAX_SERIALIZE_DEPTH: usize = 512;
pub const MAX_COMBINED_OBJECTS: usize = 2_000_000;
pub const MAX_DECOMPRESSED_STREAM_BYTES: usize = 64 * 1024 * 1024;
pub const MIN_STREAM_COMPRESS_BYTES: usize = 64;

const MAX_XREF_OFFSET: usize = 9_999_999_999;
const INHERITABLE_PAGE_KEYS: [&[u8]; 4] = [b"Resources", b"MediaBox", b"CropBox", b"Rotate"];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PdfDict(BTreeMap<Vec<u8>, PdfVal>);

impl PdfDict {
    #[must_use]
    pub const fn new() -> Self {
        Self(BTreeMap::new())
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[must_use]
    pub fn get(&self, key: &[u8]) -> Option<&PdfVal> {
        self.0.get(key)
    }

    pub fn get_mut(&mut self, key: &[u8]) -> Option<&mut PdfVal> {
        self.0.get_mut(key)
    }

    #[must_use]
    pub fn contains_key(&self, key: &[u8]) -> bool {
        self.0.contains_key(key)
    }

    pub fn set(&mut self, key: impl Into<Vec<u8>>, value: PdfVal) {
        self.0.insert(key.into(), value);
    }

    pub fn remove(&mut self, key: &[u8]) -> Option<PdfVal> {
        self.0.remove(key)
    }

    pub fn iter(&self) -> std::collections::btree_map::Iter<'_, Vec<u8>, PdfVal> {
        self.0.iter()
    }

    pub fn iter_mut(&mut self) -> std::collections::btree_map::IterMut<'_, Vec<u8>, PdfVal> {
        self.0.iter_mut()
    }

    #[must_use]
    pub fn is_type(&self, expected: &[u8]) -> bool {
        matches!(self.get(b"Type"), Some(PdfVal::Name(name)) if name.as_slice() == expected)
    }
}

impl<K: Into<Vec<u8>>> FromIterator<(K, PdfVal)> for PdfDict {
    fn from_iter<T: IntoIterator<Item = (K, PdfVal)>>(iter: T) -> Self {
        let mut map = BTreeMap::new();
        for (key, value) in iter {
            map.insert(key.into(), value);
        }
        Self(map)
    }
}

impl<'a> IntoIterator for &'a PdfDict {
    type Item = (&'a Vec<u8>, &'a PdfVal);
    type IntoIter = std::collections::btree_map::Iter<'a, Vec<u8>, PdfVal>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<'a> IntoIterator for &'a mut PdfDict {
    type Item = (&'a Vec<u8>, &'a mut PdfVal);
    type IntoIter = std::collections::btree_map::IterMut<'a, Vec<u8>, PdfVal>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter_mut()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PdfStream {
    pub dict: PdfDict,
    pub data: Vec<u8>,
    pub allows_compression: bool,
}

impl PdfStream {
    #[must_use]
    pub const fn new(dict: PdfDict, data: Vec<u8>) -> Self {
        Self {
            dict,
            data,
            allows_compression: true,
        }
    }

    #[must_use]
    pub const fn raw(dict: PdfDict, data: Vec<u8>) -> Self {
        Self {
            dict,
            data,
            allows_compression: false,
        }
    }

    #[must_use]
    pub fn compressed(mut dict: PdfDict, plain: &[u8]) -> Self {
        if let Ok(encoded) = flate_compress(plain) {
            dict.set(b"Filter", PdfVal::name(b"FlateDecode"));
            Self {
                dict,
                data: encoded,
                allows_compression: false,
            }
        } else {
            Self {
                dict,
                data: plain.to_vec(),
                allows_compression: true,
            }
        }
    }

    pub fn compress_in_place(&mut self) -> bool {
        if !self.allows_compression
            || self.dict.contains_key(b"Filter")
            || self.dict.contains_key(b"F")
        {
            return false;
        }
        if let Ok(encoded) = flate_compress(&self.data) {
            self.dict.set(b"Filter", PdfVal::name(b"FlateDecode"));
            self.data = encoded;
            self.allows_compression = false;
            true
        } else {
            false
        }
    }

    pub fn flate_decode_bounded(&self, max_bytes: usize) -> Result<Vec<u8>> {
        match self.dict.get(b"Filter") {
            None | Some(PdfVal::Null) => {
                if self.data.len() > max_bytes {
                    return Err(Error::PdfStructure(format!(
                        "Uncompressed stream ({} bytes) exceeds limit ({max_bytes} bytes)",
                        self.data.len()
                    )));
                }
                Ok(self.data.clone())
            }
            Some(PdfVal::Name(name)) if name.as_slice() == b"FlateDecode" => {
                if self.dict.contains_key(b"DecodeParms") {
                    return Err(Error::PdfStructure(
                        "FlateDecode stream with DecodeParms is not supported".to_string(),
                    ));
                }
                flate_decompress_bounded(&self.data, max_bytes)
            }
            Some(PdfVal::Array(filters))
                if filters.len() == 1
                    && matches!(filters.first(), Some(PdfVal::Name(n)) if n.as_slice() == b"FlateDecode") =>
            {
                if self.dict.contains_key(b"DecodeParms") {
                    return Err(Error::PdfStructure(
                        "FlateDecode stream with DecodeParms is not supported".to_string(),
                    ));
                }
                flate_decompress_bounded(&self.data, max_bytes)
            }
            Some(_) => Err(Error::PdfStructure(
                "Unsupported stream Filter for bounded FlateDecode".to_string(),
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PdfVal {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Name(Vec<u8>),
    Str(Vec<u8>),
    HexStr(Vec<u8>),
    Array(Vec<Self>),
    Dict(PdfDict),
    Stream(PdfStream),
    Ref(u32),
}

impl Drop for PdfVal {
    fn drop(&mut self) {
        // Drain nested containers iteratively so deep adversarial ASTs never overflow the stack.
        let mut stack: Vec<Self> = Vec::new();
        self.take_children(&mut stack);
        while let Some(mut item) = stack.pop() {
            item.take_children(&mut stack);
        }
    }
}

impl PdfVal {
    fn take_children(&mut self, stack: &mut Vec<Self>) {
        match self {
            Self::Array(items) => stack.extend(std::mem::take(items)),
            Self::Dict(dict) => {
                for (_, value) in std::mem::take(&mut dict.0) {
                    stack.push(value);
                }
            }
            Self::Stream(stream) => {
                for (_, value) in std::mem::take(&mut stream.dict.0) {
                    stack.push(value);
                }
            }
            Self::Null
            | Self::Bool(_)
            | Self::Int(_)
            | Self::Real(_)
            | Self::Name(_)
            | Self::Str(_)
            | Self::HexStr(_)
            | Self::Ref(_) => {}
        }
    }

    #[must_use]
    pub fn name(bytes: impl Into<Vec<u8>>) -> Self {
        Self::Name(bytes.into())
    }

    #[must_use]
    pub fn lit_str(bytes: impl Into<Vec<u8>>) -> Self {
        Self::Str(bytes.into())
    }

    #[must_use]
    pub fn hex_str(bytes: impl Into<Vec<u8>>) -> Self {
        Self::HexStr(bytes.into())
    }

    #[must_use]
    pub const fn as_dict(&self) -> Option<&PdfDict> {
        match self {
            Self::Dict(dict) => Some(dict),
            _ => None,
        }
    }

    pub const fn as_dict_mut(&mut self) -> Option<&mut PdfDict> {
        match self {
            Self::Dict(dict) => Some(dict),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_stream(&self) -> Option<&PdfStream> {
        match self {
            Self::Stream(stream) => Some(stream),
            _ => None,
        }
    }

    pub const fn as_stream_mut(&mut self) -> Option<&mut PdfStream> {
        match self {
            Self::Stream(stream) => Some(stream),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_array(&self) -> Option<&[Self]> {
        match self {
            Self::Array(items) => Some(items.as_slice()),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_ref_id(&self) -> Option<u32> {
        match self {
            Self::Ref(id) => Some(*id),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_name(&self) -> Option<&[u8]> {
        match self {
            Self::Name(bytes) => Some(bytes.as_slice()),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(value) => Some(*value),
            _ => None,
        }
    }
}

impl From<bool> for PdfVal {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i32> for PdfVal {
    fn from(value: i32) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<i64> for PdfVal {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<f32> for PdfVal {
    fn from(value: f32) -> Self {
        Self::Real(f64::from(value))
    }
}

impl From<f64> for PdfVal {
    fn from(value: f64) -> Self {
        Self::Real(value)
    }
}

impl From<PdfDict> for PdfVal {
    fn from(value: PdfDict) -> Self {
        Self::Dict(value)
    }
}

impl From<PdfStream> for PdfVal {
    fn from(value: PdfStream) -> Self {
        Self::Stream(value)
    }
}

impl From<Vec<Self>> for PdfVal {
    fn from(value: Vec<Self>) -> Self {
        Self::Array(value)
    }
}

#[derive(Debug, Clone)]
pub struct PdfDoc {
    objects: BTreeMap<u32, PdfVal>,
    trailer: PdfDict,
    next_id: u32,
}

impl Default for PdfDoc {
    fn default() -> Self {
        Self::new()
    }
}

impl PdfDoc {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            objects: BTreeMap::new(),
            trailer: PdfDict::new(),
            next_id: 1,
        }
    }

    pub fn alloc_id(&mut self) -> Result<u32> {
        if self.objects.len() >= MAX_COMBINED_OBJECTS {
            return Err(Error::PdfOverlay(format!(
                "PDF exceeds maximum object limit of {MAX_COMBINED_OBJECTS}"
            )));
        }
        let id = self.next_id;
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or_else(|| Error::PdfOverlay("PDF exceeds the object id range".to_string()))?;
        Ok(id)
    }

    pub fn add_object(&mut self, value: impl Into<PdfVal>) -> Result<u32> {
        let id = self.alloc_id()?;
        self.objects.insert(id, value.into());
        Ok(id)
    }

    pub fn insert_object(&mut self, id: u32, value: impl Into<PdfVal>) {
        self.objects.insert(id, value.into());
        if id >= self.next_id {
            self.next_id = id.saturating_add(1);
        }
    }

    #[must_use]
    pub fn get(&self, id: u32) -> Option<&PdfVal> {
        self.objects.get(&id)
    }

    pub fn get_mut(&mut self, id: u32) -> Option<&mut PdfVal> {
        self.objects.get_mut(&id)
    }

    pub fn remove(&mut self, id: u32) -> Option<PdfVal> {
        self.objects.remove(&id)
    }

    #[must_use]
    pub const fn objects(&self) -> &BTreeMap<u32, PdfVal> {
        &self.objects
    }

    pub const fn objects_mut(&mut self) -> &mut BTreeMap<u32, PdfVal> {
        &mut self.objects
    }

    #[must_use]
    pub const fn trailer(&self) -> &PdfDict {
        &self.trailer
    }

    pub const fn trailer_mut(&mut self) -> &mut PdfDict {
        &mut self.trailer
    }

    pub fn set_root(&mut self, catalog_id: u32) {
        self.trailer.set(b"Root", PdfVal::Ref(catalog_id));
    }

    pub fn resolve_indirect_id(&self, mut id: u32, label: &str) -> Result<u32> {
        let mut visited = HashSet::new();
        let mut depth = 0_usize;
        loop {
            depth += 1;
            if depth > MAX_INDIRECT_CHAIN_DEPTH {
                return Err(Error::PdfStructure(format!(
                    "{label} indirect reference chain exceeded maximum depth ({MAX_INDIRECT_CHAIN_DEPTH})"
                )));
            }
            if !visited.insert(id) {
                return Err(Error::PdfStructure(format!(
                    "Cycle while resolving {label} at ({id}, 0)"
                )));
            }
            let obj = self.objects.get(&id).ok_or_else(|| {
                Error::PdfStructure(format!(
                    "Failed to resolve {label} ({id}, 0): object not found"
                ))
            })?;
            match obj {
                PdfVal::Ref(next_id) => id = *next_id,
                _ => return Ok(id),
            }
        }
    }

    pub fn resolve_object(&self, id: u32, label: &str) -> Result<&PdfVal> {
        let resolved = self.resolve_indirect_id(id, label)?;
        self.objects.get(&resolved).ok_or_else(|| {
            Error::PdfStructure(format!(
                "Failed to resolve {label} ({resolved}, 0): object not found"
            ))
        })
    }

    pub fn resolve_val<'a>(&'a self, val: &'a PdfVal, label: &str) -> Result<&'a PdfVal> {
        match val {
            PdfVal::Ref(id) => self.resolve_object(*id, label),
            _ => Ok(val),
        }
    }

    pub fn apply_replacements<S: std::hash::BuildHasher>(
        &mut self,
        replacements: &HashMap<u32, u32, S>,
    ) {
        if replacements.is_empty() {
            return;
        }
        for object in self.objects.values_mut() {
            remap_val_references(object, replacements);
        }
        for (_, value) in &mut self.trailer {
            remap_val_references(value, replacements);
        }
        for duplicate in replacements.keys() {
            self.objects.remove(duplicate);
        }
    }

    pub fn prune_unreachable(&mut self, root_id: u32) -> usize {
        let before = self.objects.len();
        let mut reachable: HashSet<u32> = HashSet::with_capacity(before);
        let mut queue: VecDeque<u32> = VecDeque::new();
        let mut scratch: Vec<u32> = Vec::new();

        if reachable.insert(root_id) {
            queue.push_back(root_id);
        }
        for (_, value) in &self.trailer {
            collect_val_references(value, &mut scratch);
        }
        for &id in &scratch {
            if reachable.insert(id) {
                queue.push_back(id);
            }
        }
        scratch.clear();

        while let Some(current_id) = queue.pop_front() {
            let Some(object) = self.objects.get(&current_id) else {
                continue;
            };
            scratch.clear();
            collect_val_references(object, &mut scratch);
            for &child_id in &scratch {
                if reachable.insert(child_id) {
                    queue.push_back(child_id);
                }
            }
        }

        self.objects.retain(|id, _| reachable.contains(id));
        before.saturating_sub(self.objects.len())
    }

    pub fn compact_ids(&mut self) -> Result<()> {
        let count = self.objects.len();
        let max_id = u32::try_from(count)
            .map_err(|_| Error::PdfOverlay("PDF exceeds the object id range".to_string()))?;
        let mut remap: HashMap<u32, u32> = HashMap::with_capacity(count);
        let mut next_id = 1_u32;
        let mut needs_remap = false;
        for &old_id in self.objects.keys() {
            if old_id != next_id {
                needs_remap = true;
            }
            remap.insert(old_id, next_id);
            next_id = next_id
                .checked_add(1)
                .ok_or_else(|| Error::PdfOverlay("PDF exceeds the object id range".to_string()))?;
        }
        if !needs_remap {
            self.next_id = max_id.saturating_add(1);
            return Ok(());
        }

        let old_objects = std::mem::take(&mut self.objects);
        for (old_id, mut object) in old_objects {
            remap_val_references(&mut object, &remap);
            let new_id = remap.get(&old_id).copied().unwrap_or(old_id);
            self.objects.insert(new_id, object);
        }
        for (_, value) in &mut self.trailer {
            remap_val_references(value, &remap);
        }
        self.next_id = max_id.saturating_add(1);
        Ok(())
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(self.objects.len().saturating_mul(256).max(512));
        self.write_to(&mut out)?;
        Ok(out)
    }

    pub fn write_to(&self, out: &mut Vec<u8>) -> Result<()> {
        out.extend_from_slice(b"%PDF-1.5\n%\xE2\xE3\xCF\xD3\n");

        let mut offsets: Vec<(u32, usize)> = Vec::with_capacity(self.objects.len());
        for (&id, value) in &self.objects {
            if id == 0 {
                return Err(Error::PdfSave(
                    "PDF indirect object id 0 is reserved".to_string(),
                ));
            }
            let offset = out.len();
            if offset > MAX_XREF_OFFSET {
                return Err(Error::PdfSave(
                    "PDF byte offset exceeds 10-digit xref limit".to_string(),
                ));
            }
            offsets.push((id, offset));
            write_u32_ascii(out, id);
            out.extend_from_slice(b" 0 obj\n");
            write_val(out, value)?;
            out.extend_from_slice(b"\nendobj\n");
        }

        let xref_offset = out.len();
        if xref_offset > MAX_XREF_OFFSET {
            return Err(Error::PdfSave(
                "PDF xref offset exceeds 10-digit limit".to_string(),
            ));
        }

        out.extend_from_slice(b"xref\n");
        let max_id = offsets.last().map_or(0, |&(id, _)| id);
        let size = max_id
            .checked_add(1)
            .ok_or_else(|| Error::PdfSave("PDF xref /Size overflow".to_string()))?;

        let dense = !offsets.is_empty()
            && usize::try_from(max_id).ok() == Some(offsets.len())
            && offsets
                .iter()
                .enumerate()
                .all(|(idx, &(id, _))| usize::try_from(id).ok() == Some(idx + 1));

        if dense {
            write_xref_subsection_header(out, 0, size);
            out.extend_from_slice(b"0000000000 65535 f \n");
            for &(_, offset) in &offsets {
                write_xref_in_use_entry(out, offset);
            }
        } else {
            out.extend_from_slice(b"0 1\n0000000000 65535 f \n");
            let mut idx = 0_usize;
            while idx < offsets.len() {
                let run_start_id = offsets[idx].0;
                let mut run_end = idx + 1;
                while run_end < offsets.len()
                    && offsets[run_end].0 == offsets[run_end - 1].0.saturating_add(1)
                {
                    run_end += 1;
                }
                let run_len = u32::try_from(run_end - idx).map_err(|_| {
                    Error::PdfSave("PDF xref subsection count overflow".to_string())
                })?;
                write_xref_subsection_header(out, run_start_id, run_len);
                for &(_, offset) in &offsets[idx..run_end] {
                    write_xref_in_use_entry(out, offset);
                }
                idx = run_end;
            }
        }

        out.extend_from_slice(b"trailer\n<<");
        out.extend_from_slice(b" /Size ");
        write_u32_ascii(out, size);
        for (key, value) in &self.trailer {
            if key.as_slice() == b"Size" {
                continue;
            }
            out.push(b' ');
            write_pdf_name(out, key);
            out.push(b' ');
            write_val(out, value)?;
        }
        out.extend_from_slice(b" >>\nstartxref\n");
        write_usize_ascii(out, xref_offset);
        out.extend_from_slice(b"\n%%EOF\n");
        Ok(())
    }
}

pub fn flate_compress(data: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::with_capacity(data.len() / 2), Compression::default());
    encoder
        .write_all(data)
        .map_err(|error| Error::PdfSave(format!("Flate compression failed: {error}")))?;
    encoder
        .finish()
        .map_err(|error| Error::PdfSave(format!("Flate compression finish failed: {error}")))
}

pub fn flate_decompress_bounded(compressed: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let mut decoder = ZlibDecoder::new(compressed);
    let mut out = Vec::new();
    decoder
        .by_ref()
        .take(limit.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|error| Error::PdfStructure(format!("FlateDecode failed: {error}")))?;
    if out.len() > max_bytes {
        return Err(Error::PdfStructure(format!(
            "FlateDecode stream exceeded maximum size ({max_bytes} bytes)"
        )));
    }
    Ok(out)
}

pub fn collect_val_references(object: &PdfVal, out: &mut Vec<u32>) {
    let mut stack: Vec<(&PdfVal, usize)> = vec![(object, 0)];
    while let Some((current, depth)) = stack.pop() {
        if depth > MAX_SERIALIZE_DEPTH {
            continue;
        }
        match current {
            PdfVal::Ref(id) => out.push(*id),
            PdfVal::Array(items) => {
                for item in items {
                    stack.push((item, depth + 1));
                }
            }
            PdfVal::Dict(dict) => {
                for (_, value) in dict {
                    stack.push((value, depth + 1));
                }
            }
            PdfVal::Stream(stream) => {
                for (_, value) in &stream.dict {
                    stack.push((value, depth + 1));
                }
            }
            PdfVal::Null
            | PdfVal::Bool(_)
            | PdfVal::Int(_)
            | PdfVal::Real(_)
            | PdfVal::Name(_)
            | PdfVal::Str(_)
            | PdfVal::HexStr(_) => {}
        }
    }
}

pub fn remap_val_references<S: std::hash::BuildHasher>(
    object: &mut PdfVal,
    replacements: &HashMap<u32, u32, S>,
) {
    let mut stack: Vec<(&mut PdfVal, usize)> = vec![(object, 0)];
    while let Some((current, depth)) = stack.pop() {
        if depth > MAX_SERIALIZE_DEPTH {
            continue;
        }
        match current {
            PdfVal::Ref(id) => {
                if let Some(&replacement) = replacements.get(id) {
                    *id = replacement;
                }
            }
            PdfVal::Array(items) => {
                for item in items {
                    stack.push((item, depth + 1));
                }
            }
            PdfVal::Dict(dict) => {
                for (_, value) in dict {
                    stack.push((value, depth + 1));
                }
            }
            PdfVal::Stream(stream) => {
                for (_, value) in &mut stream.dict {
                    stack.push((value, depth + 1));
                }
            }
            PdfVal::Null
            | PdfVal::Bool(_)
            | PdfVal::Int(_)
            | PdfVal::Real(_)
            | PdfVal::Name(_)
            | PdfVal::Str(_)
            | PdfVal::HexStr(_) => {}
        }
    }
}

fn consume_hash_field(context: &mut Sha256, value: &[u8]) {
    context.update(u64::try_from(value.len()).unwrap_or(u64::MAX).to_be_bytes());
    context.update(value);
}

enum HashWork<'a> {
    Val(&'a PdfVal, usize),
    Dict(&'a PdfDict, usize),
    Key(&'a [u8]),
    Bytes(&'a [u8]),
}

fn consume_pdf_work(context: &mut Sha256, initial: HashWork<'_>) {
    let mut stack: Vec<HashWork<'_>> = vec![initial];
    while let Some(item) = stack.pop() {
        match item {
            HashWork::Key(bytes) | HashWork::Bytes(bytes) => consume_hash_field(context, bytes),
            HashWork::Dict(dict, depth) => {
                if depth > MAX_PDF_OBJECT_DEPTH {
                    context.update([0xFF]);
                    continue;
                }
                context.update(u64::try_from(dict.len()).unwrap_or(u64::MAX).to_be_bytes());
                for (key, value) in dict.iter().rev() {
                    stack.push(HashWork::Val(value, depth + 1));
                    stack.push(HashWork::Key(key.as_slice()));
                }
            }
            HashWork::Val(val, depth) => {
                if depth > MAX_PDF_OBJECT_DEPTH {
                    context.update([0xFF]);
                    continue;
                }
                match val {
                    PdfVal::Null => context.update([0]),
                    PdfVal::Bool(value) => context.update([1, u8::from(*value)]),
                    PdfVal::Int(value) => {
                        context.update([2]);
                        context.update(value.to_be_bytes());
                    }
                    PdfVal::Real(value) => {
                        context.update([3]);
                        context.update(value.to_bits().to_be_bytes());
                    }
                    PdfVal::Name(value) => {
                        context.update([4]);
                        consume_hash_field(context, value);
                    }
                    PdfVal::Str(value) => {
                        context.update([5, 0]);
                        consume_hash_field(context, value);
                    }
                    PdfVal::HexStr(value) => {
                        context.update([5, 1]);
                        consume_hash_field(context, value);
                    }
                    PdfVal::Array(values) => {
                        context.update([6]);
                        context.update(
                            u64::try_from(values.len())
                                .unwrap_or(u64::MAX)
                                .to_be_bytes(),
                        );
                        for value in values.iter().rev() {
                            stack.push(HashWork::Val(value, depth + 1));
                        }
                    }
                    PdfVal::Dict(dict) => {
                        context.update([7]);
                        stack.push(HashWork::Dict(dict, depth + 1));
                    }
                    PdfVal::Stream(stream) => {
                        context.update([8]);
                        stack.push(HashWork::Bytes(&stream.data));
                        stack.push(HashWork::Dict(&stream.dict, depth + 1));
                    }
                    PdfVal::Ref(id) => {
                        context.update([9]);
                        context.update(id.to_be_bytes());
                    }
                }
            }
        }
    }
}

pub(crate) fn consume_pdf_dict(context: &mut Sha256, dict: &PdfDict) {
    consume_pdf_work(context, HashWork::Dict(dict, 0));
}

pub(crate) fn consume_pdf_val(context: &mut Sha256, val: &PdfVal) {
    consume_pdf_work(context, HashWork::Val(val, 0));
}

fn hayro_dict_is_type(dict: &HayroDict<'_>, expected: &[u8]) -> bool {
    dict.get::<hayro_syntax::object::Name<'_>>(b"Type")
        .is_some_and(|name| name.as_ref() == expected)
}

struct StackBuf {
    buf: [u8; 64],
    len: usize,
}

impl StackBuf {
    const fn new() -> Self {
        Self {
            buf: [0; 64],
            len: 0,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl std::fmt::Write for StackBuf {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let bytes = s.as_bytes();
        let remaining = self.buf.len().saturating_sub(self.len);
        let take = bytes.len().min(remaining);
        self.buf[self.len..self.len + take].copy_from_slice(&bytes[..take]);
        self.len += take;
        Ok(())
    }
}

fn convert_hayro_number(number: HayroNumber) -> PdfVal {
    // hayro-syntax hides InternalNumber; Display emits '.' or 'e'/'E' iff Real.
    let mut buf = StackBuf::new();
    let _ = write!(buf, "{number}");
    let is_real = buf
        .as_bytes()
        .iter()
        .any(|&b| matches!(b, b'.' | b'e' | b'E' | b'N' | b'i'));
    if is_real {
        let value = number.as_f64();
        if value.is_finite() {
            PdfVal::Real(if value == 0.0 { 0.0 } else { value })
        } else {
            PdfVal::Null
        }
    } else {
        PdfVal::Int(number.as_i64())
    }
}

enum ConvertFrame<'a> {
    Array {
        iter: hayro_syntax::object::array::ArrayIter<'a>,
        items: Vec<PdfVal>,
    },
    Dict {
        entries: Vec<(Vec<u8>, MaybeRef<HayroObject<'a>>)>,
        dict: PdfDict,
        pending_key: Option<Vec<u8>>,
    },
    Stream {
        entries: Vec<(Vec<u8>, MaybeRef<HayroObject<'a>>)>,
        dict: PdfDict,
        pending_key: Option<Vec<u8>>,
        data: Vec<u8>,
        allows_compression: bool,
    },
}

struct GraphCopier<'a, 'doc> {
    xref: &'a XRef,
    doc: &'doc mut PdfDoc,
    id_map: HashMap<ObjectIdentifier, u32>,
    queue: VecDeque<(ObjectIdentifier, u32)>,
}

impl<'a, 'doc> GraphCopier<'a, 'doc> {
    fn new(xref: &'a XRef, doc: &'doc mut PdfDoc) -> Self {
        Self {
            xref,
            doc,
            id_map: HashMap::new(),
            queue: VecDeque::new(),
        }
    }

    fn reserve_mapped_id(&mut self, src_id: ObjectIdentifier, dst_id: u32) {
        self.id_map.insert(src_id, dst_id);
    }

    fn resolve_or_enqueue(&mut self, obj_ref: ObjRef) -> Result<PdfVal> {
        let id = ObjectIdentifier::from(obj_ref);
        if let Some(&mapped) = self.id_map.get(&id) {
            return Ok(PdfVal::Ref(mapped));
        }
        let Some(target) = self.xref.get::<HayroObject<'a>>(id) else {
            return Ok(PdfVal::Null);
        };
        // Exclude sibling /Page and /Pages nodes so single-page extraction never
        // pulls unreachable pages or their images through cross-page annotations.
        if let HayroObject::Dict(ref dict) = target
            && (hayro_dict_is_type(dict, b"Page") || hayro_dict_is_type(dict, b"Pages"))
        {
            return Ok(PdfVal::Null);
        }
        let projected = self.doc.objects.len().saturating_add(self.queue.len());
        if projected >= MAX_COMBINED_OBJECTS {
            return Err(Error::PdfOverlay(format!(
                "PDF exceeds maximum object limit of {MAX_COMBINED_OBJECTS}"
            )));
        }
        let new_id = self.doc.alloc_id()?;
        self.id_map.insert(id, new_id);
        self.queue.push_back((id, new_id));
        Ok(PdfVal::Ref(new_id))
    }

    fn convert_maybe_ref(&mut self, initial: MaybeRef<HayroObject<'a>>) -> Result<PdfVal> {
        let mut stack: Vec<ConvertFrame<'a>> = Vec::new();
        let mut current: Option<MaybeRef<HayroObject<'a>>> = Some(initial);

        loop {
            let mut completed: Option<PdfVal> = None;

            if let Some(item) = current.take() {
                match item {
                    MaybeRef::Ref(obj_ref) => {
                        completed = Some(self.resolve_or_enqueue(obj_ref)?);
                    }
                    MaybeRef::NotRef(obj) => match obj {
                        HayroObject::Null(_) => completed = Some(PdfVal::Null),
                        HayroObject::Boolean(value) => completed = Some(PdfVal::Bool(value)),
                        HayroObject::Number(number) => {
                            completed = Some(convert_hayro_number(number));
                        }
                        HayroObject::Name(name) => {
                            completed = Some(PdfVal::Name(name.as_ref().to_vec()));
                        }
                        HayroObject::String(string) => {
                            completed = Some(PdfVal::Str(string.as_bytes().to_vec()));
                        }
                        HayroObject::Array(array) => {
                            if stack.len() >= MAX_SERIALIZE_DEPTH {
                                completed = Some(PdfVal::Null);
                            } else {
                                stack.push(ConvertFrame::Array {
                                    iter: array.raw_iter(),
                                    items: Vec::new(),
                                });
                            }
                        }
                        HayroObject::Dict(dict) => {
                            if stack.len() >= MAX_SERIALIZE_DEPTH {
                                completed = Some(PdfVal::Null);
                            } else {
                                let mut entries: Vec<_> = dict
                                    .entries()
                                    .map(|(k, v)| (k.as_ref().to_vec(), v))
                                    .collect();
                                entries.reverse();
                                stack.push(ConvertFrame::Dict {
                                    entries,
                                    dict: PdfDict::new(),
                                    pending_key: None,
                                });
                            }
                        }
                        HayroObject::Stream(stream) => {
                            if stack.len() >= MAX_SERIALIZE_DEPTH {
                                completed = Some(PdfVal::Null);
                            } else {
                                let stream_dict = stream.dict();
                                let has_filter = stream_dict.contains_key(b"Filter")
                                    || stream_dict.contains_key(b"F");
                                // Skip /Length so stale indirect /Length refs are not copied;
                                // the serializer emits exact direct /Length from raw_data.len().
                                let mut entries: Vec<_> = stream_dict
                                    .entries()
                                    .filter(|(k, _)| k.as_ref() != b"Length")
                                    .map(|(k, v)| (k.as_ref().to_vec(), v))
                                    .collect();
                                entries.reverse();
                                stack.push(ConvertFrame::Stream {
                                    entries,
                                    dict: PdfDict::new(),
                                    pending_key: None,
                                    data: stream.raw_data().into_owned(),
                                    allows_compression: !has_filter,
                                });
                            }
                        }
                    },
                }
            }

            while let Some(val) = completed.take() {
                match stack.last_mut() {
                    None => return Ok(val),
                    Some(ConvertFrame::Array { items, .. }) => items.push(val),
                    Some(
                        ConvertFrame::Dict {
                            dict, pending_key, ..
                        }
                        | ConvertFrame::Stream {
                            dict, pending_key, ..
                        },
                    ) => {
                        if let Some(key) = pending_key.take() {
                            dict.set(key, val);
                        }
                    }
                }
            }

            let Some(top) = stack.last_mut() else {
                return Ok(PdfVal::Null);
            };
            match top {
                ConvertFrame::Array { iter, .. } => {
                    if let Some(next_item) = iter.next() {
                        current = Some(next_item);
                    } else if let Some(ConvertFrame::Array { items, .. }) = stack.pop() {
                        let finished = PdfVal::Array(items);
                        if stack.is_empty() {
                            return Ok(finished);
                        }
                        attach_completed(&mut stack, finished);
                    }
                }
                ConvertFrame::Dict {
                    entries,
                    pending_key,
                    ..
                } => {
                    if let Some((key, next_item)) = entries.pop() {
                        *pending_key = Some(key);
                        current = Some(next_item);
                    } else if let Some(ConvertFrame::Dict { dict, .. }) = stack.pop() {
                        let finished = PdfVal::Dict(dict);
                        if stack.is_empty() {
                            return Ok(finished);
                        }
                        attach_completed(&mut stack, finished);
                    }
                }
                ConvertFrame::Stream {
                    entries,
                    pending_key,
                    ..
                } => {
                    if let Some((key, next_item)) = entries.pop() {
                        *pending_key = Some(key);
                        current = Some(next_item);
                    } else if let Some(ConvertFrame::Stream {
                        dict,
                        data,
                        allows_compression,
                        ..
                    }) = stack.pop()
                    {
                        let finished = PdfVal::Stream(PdfStream {
                            dict,
                            data,
                            allows_compression,
                        });
                        if stack.is_empty() {
                            return Ok(finished);
                        }
                        attach_completed(&mut stack, finished);
                    }
                }
            }
        }
    }

    fn drain_queue(&mut self) -> Result<()> {
        while let Some((src_id, dst_id)) = self.queue.pop_front() {
            let value = match self.xref.get::<HayroObject<'a>>(src_id) {
                Some(obj) => self.convert_maybe_ref(MaybeRef::NotRef(obj))?,
                None => PdfVal::Null,
            };
            self.doc.insert_object(dst_id, value);
        }
        Ok(())
    }

    fn build_materialized_page(
        &mut self,
        page_dict: &HayroDict<'a>,
        pages_id: u32,
        inherited: BTreeMap<&'static [u8], MaybeRef<HayroObject<'a>>>,
    ) -> Result<PdfDict> {
        let mut out_page = PdfDict::new();
        for (key, value) in page_dict.entries() {
            let key_bytes = key.as_ref();
            if key_bytes == b"Parent" || key_bytes == b"Type" {
                continue;
            }
            if matches!(value, MaybeRef::NotRef(HayroObject::Null(_)))
                && inherited.contains_key(key_bytes)
            {
                continue;
            }
            let converted = self.convert_maybe_ref(value)?;
            out_page.set(key_bytes.to_vec(), converted);
        }
        for (key, value) in inherited {
            if !out_page.contains_key(key) {
                let converted = self.convert_maybe_ref(value)?;
                out_page.set(key.to_vec(), converted);
            }
        }
        out_page.set(b"Type", PdfVal::name(b"Page"));
        out_page.set(b"Parent", PdfVal::Ref(pages_id));
        Ok(out_page)
    }
}

fn attach_completed(stack: &mut [ConvertFrame<'_>], val: PdfVal) {
    if let Some(parent) = stack.last_mut() {
        match parent {
            ConvertFrame::Array { items, .. } => items.push(val),
            ConvertFrame::Dict {
                dict, pending_key, ..
            }
            | ConvertFrame::Stream {
                dict, pending_key, ..
            } => {
                if let Some(key) = pending_key.take() {
                    dict.set(key, val);
                }
            }
        }
    }
}

fn indirect_page_obj_id(xref: &XRef, page_dict: &HayroDict<'_>) -> Option<ObjectIdentifier> {
    let id = page_dict.obj_id()?;
    // Inline /Page dicts inside /Pages /Kids inherit the /Pages node's obj_id;
    // only treat id as the page's own indirect ID when xref[id] is not /Pages.
    let resolved = xref.get::<HayroDict<'_>>(id)?;
    (!hayro_dict_is_type(&resolved, b"Pages")).then_some(id)
}

fn collect_inheritable_page_attributes<'a>(
    xref: &'a XRef,
    page_dict: &HayroDict<'a>,
) -> Result<BTreeMap<&'static [u8], MaybeRef<HayroObject<'a>>>> {
    let mut values: BTreeMap<&'static [u8], MaybeRef<HayroObject<'a>>> = BTreeMap::new();
    let mut visited: HashSet<ObjectIdentifier> = HashSet::new();
    let mut current = page_dict.clone();
    let mut depth = 0_usize;

    loop {
        for key in INHERITABLE_PAGE_KEYS {
            if !values.contains_key(key)
                && let Some(raw) = current.get_raw::<HayroObject<'a>>(key)
                && !matches!(raw, MaybeRef::NotRef(HayroObject::Null(_)))
            {
                values.insert(key, raw);
            }
        }

        match current.get_raw::<HayroObject<'a>>(b"Parent") {
            Some(MaybeRef::Ref(parent_ref)) => {
                depth += 1;
                if depth > MAX_INDIRECT_CHAIN_DEPTH {
                    return Err(Error::PdfStructure(format!(
                        "Page Parent chain exceeds maximum depth of {MAX_INDIRECT_CHAIN_DEPTH}"
                    )));
                }
                let parent_id = ObjectIdentifier::from(parent_ref);
                if !visited.insert(parent_id) {
                    return Err(Error::PdfStructure(format!(
                        "Cycle in page Parent chain at {parent_id:?}"
                    )));
                }
                let Some(parent_obj) = xref.get::<HayroObject<'a>>(parent_id) else {
                    return Err(Error::PdfStructure(format!(
                        "Failed to get page tree object {parent_id:?}: object not found"
                    )));
                };
                let HayroObject::Dict(parent_dict) = parent_obj else {
                    return Err(Error::PdfStructure(
                        "Page tree object is not a dictionary".to_string(),
                    ));
                };
                current = parent_dict;
            }
            Some(MaybeRef::NotRef(HayroObject::Null(_))) | None => break,
            Some(MaybeRef::NotRef(_)) => {
                return Err(Error::PdfStructure(
                    "Page Parent is not an indirect reference".to_string(),
                ));
            }
        }
    }

    Ok(values)
}

pub(crate) struct ExtractedSinglePage {
    pub doc: PdfDoc,
    pub catalog_id: u32,
    pub page_id: u32,
}

pub(crate) fn extract_single_page_doc(
    pdf: &Pdf,
    page_index: PageIndex,
) -> Result<ExtractedSinglePage> {
    let pages = pdf.pages();
    let page_num = page_index.as_usize();
    let hayro_page = pages.get(page_num).ok_or(Error::PdfInvalidPage {
        page: page_num,
        total: pages.len(),
    })?;
    extract_single_hayro_page(hayro_page)
}

pub(crate) fn extract_single_page_with_geometry(
    pdf: &Pdf,
    page_index: PageIndex,
) -> Result<(ExtractedSinglePage, PageGeometry)> {
    let pages = pdf.pages();
    let page_num = page_index.as_usize();
    let hayro_page = pages.get(page_num).ok_or(Error::PdfInvalidPage {
        page: page_num,
        total: pages.len(),
    })?;
    let geometry = PageGeometry::from_hayro_page(hayro_page)?;
    let extracted = extract_single_hayro_page(hayro_page)?;
    Ok((extracted, geometry))
}

fn extract_single_hayro_page(hayro_page: &HayroPage<'_>) -> Result<ExtractedSinglePage> {
    let xref = hayro_page.xref();
    let page_dict = hayro_page.raw();
    let inherited = collect_inheritable_page_attributes(xref, page_dict)?;

    // Allocate distinct Catalog, Pages, and Page IDs up front so malformed
    // source object-ID aliasing (e.g. Catalog == Pages) is unrepresentable.
    let mut doc = PdfDoc::new();
    let catalog_id = doc.alloc_id()?;
    let tree_id = doc.alloc_id()?;
    let page_id = doc.alloc_id()?;

    let mut copier = GraphCopier::new(xref, &mut doc);
    if let Some(src_page_id) = indirect_page_obj_id(xref, page_dict) {
        copier.reserve_mapped_id(src_page_id, page_id);
    }

    let materialized_page = copier.build_materialized_page(page_dict, tree_id, inherited)?;
    copier.drain_queue()?;

    doc.insert_object(page_id, PdfVal::Dict(materialized_page));
    doc.insert_object(
        tree_id,
        PdfVal::Dict(PdfDict::from_iter([
            (b"Type".as_slice(), PdfVal::name(b"Pages")),
            (
                b"Kids".as_slice(),
                PdfVal::Array(vec![PdfVal::Ref(page_id)]),
            ),
            (b"Count".as_slice(), PdfVal::Int(1)),
        ])),
    );
    doc.insert_object(
        catalog_id,
        PdfVal::Dict(PdfDict::from_iter([
            (b"Type".as_slice(), PdfVal::name(b"Catalog")),
            (b"Pages".as_slice(), PdfVal::Ref(tree_id)),
        ])),
    );
    doc.set_root(catalog_id);

    Ok(ExtractedSinglePage {
        doc,
        catalog_id,
        page_id,
    })
}

pub(crate) fn import_pdf_pages_into(
    pdf: &Pdf,
    target_doc: &mut PdfDoc,
    placeholder_pages_id: u32,
) -> Result<Vec<u32>> {
    let source_pages = pdf.pages();
    let xref = pdf.xref();

    let mut dst_page_ids = Vec::with_capacity(source_pages.len());
    let mut src_to_dst_pages: Vec<(Option<ObjectIdentifier>, u32)> =
        Vec::with_capacity(source_pages.len());
    for page in source_pages.iter() {
        let dst_id = target_doc.alloc_id()?;
        dst_page_ids.push(dst_id);
        src_to_dst_pages.push((indirect_page_obj_id(xref, page.raw()), dst_id));
    }

    let mut copier = GraphCopier::new(xref, target_doc);
    for &(src_id, dst_id) in &src_to_dst_pages {
        if let Some(src_id) = src_id {
            copier.reserve_mapped_id(src_id, dst_id);
        }
    }

    let mut materialized_pages: Vec<(u32, PdfDict)> = Vec::with_capacity(source_pages.len());
    for (page, &dst_page_id) in source_pages.iter().zip(&dst_page_ids) {
        let page_dict = page.raw();
        let inherited = collect_inheritable_page_attributes(xref, page_dict)?;
        let materialized =
            copier.build_materialized_page(page_dict, placeholder_pages_id, inherited)?;
        materialized_pages.push((dst_page_id, materialized));
    }

    copier.drain_queue()?;
    for (dst_page_id, page_dict) in materialized_pages {
        target_doc.insert_object(dst_page_id, PdfVal::Dict(page_dict));
    }

    Ok(dst_page_ids)
}

enum WriteStep<'a> {
    Val(&'a PdfVal, usize),
    Bytes(&'static [u8]),
    Name(&'a [u8]),
    StreamTail(&'a [u8]),
}

fn write_val(out: &mut Vec<u8>, root: &PdfVal) -> Result<()> {
    let mut stack: Vec<WriteStep<'_>> = vec![WriteStep::Val(root, 0)];
    while let Some(step) = stack.pop() {
        match step {
            WriteStep::Bytes(bytes) => out.extend_from_slice(bytes),
            WriteStep::Name(name) => write_pdf_name(out, name),
            WriteStep::StreamTail(data) => {
                out.extend_from_slice(b"\nstream\n");
                out.extend_from_slice(data);
                out.extend_from_slice(b"\nendstream");
            }
            WriteStep::Val(val, depth) => match val {
                PdfVal::Null => out.extend_from_slice(b"null"),
                PdfVal::Bool(true) => out.extend_from_slice(b"true"),
                PdfVal::Bool(false) => out.extend_from_slice(b"false"),
                PdfVal::Int(v) => write_i64_ascii(out, *v),
                PdfVal::Real(v) => write_pdf_real(out, *v)?,
                PdfVal::Name(bytes) => write_pdf_name(out, bytes),
                PdfVal::Str(bytes) => write_pdf_literal_string(out, bytes),
                PdfVal::HexStr(bytes) => write_pdf_hex_string(out, bytes),
                PdfVal::Ref(id) => {
                    write_u32_ascii(out, *id);
                    out.extend_from_slice(b" 0 R");
                }
                PdfVal::Array(items) => {
                    if depth > MAX_SERIALIZE_DEPTH {
                        out.extend_from_slice(b"null");
                        continue;
                    }
                    out.push(b'[');
                    stack.push(WriteStep::Bytes(b"]"));
                    for (idx, item) in items.iter().enumerate().rev() {
                        stack.push(WriteStep::Val(item, depth + 1));
                        if idx > 0 {
                            stack.push(WriteStep::Bytes(b" "));
                        }
                    }
                }
                PdfVal::Dict(dict) => {
                    if depth > MAX_SERIALIZE_DEPTH {
                        out.extend_from_slice(b"null");
                        continue;
                    }
                    out.extend_from_slice(b"<<");
                    if dict.is_empty() {
                        out.extend_from_slice(b">>");
                        continue;
                    }
                    stack.push(WriteStep::Bytes(b" >>"));
                    for (key, item) in dict.iter().rev() {
                        stack.push(WriteStep::Val(item, depth + 1));
                        stack.push(WriteStep::Bytes(b" "));
                        stack.push(WriteStep::Name(key.as_slice()));
                        stack.push(WriteStep::Bytes(b" "));
                    }
                }
                PdfVal::Stream(stream) => {
                    if depth > MAX_SERIALIZE_DEPTH {
                        out.extend_from_slice(b"null");
                        continue;
                    }
                    out.extend_from_slice(b"<< /Length ");
                    write_usize_ascii(out, stream.data.len());
                    stack.push(WriteStep::StreamTail(&stream.data));
                    stack.push(WriteStep::Bytes(b" >>"));
                    for (key, item) in stream.dict.iter().rev() {
                        if key.as_slice() == b"Length" {
                            continue;
                        }
                        stack.push(WriteStep::Val(item, depth + 1));
                        stack.push(WriteStep::Bytes(b" "));
                        stack.push(WriteStep::Name(key.as_slice()));
                        stack.push(WriteStep::Bytes(b" "));
                    }
                }
            },
        }
    }
    Ok(())
}

fn write_pdf_real(out: &mut Vec<u8>, value: f64) -> Result<()> {
    if !value.is_finite() {
        return Err(Error::PdfSave(format!(
            "Cannot serialize non-finite PDF real number: {value}"
        )));
    }
    if value == 0.0 {
        out.push(b'0');
        return Ok(());
    }
    let abs = value.abs();
    let mut buf = String::new();
    if (1e-4..1e15).contains(&abs) {
        let _ = write!(buf, "{value}");
        if !buf.contains(['e', 'E']) {
            out.extend_from_slice(buf.as_bytes());
            return Ok(());
        }
        buf.clear();
    }
    // ISO 32000-1 §7.3.3 forbids scientific notation in PDF real numbers.
    if abs >= 1e15 {
        let _ = write!(buf, "{value:.0}");
    } else {
        let _ = write!(buf, "{value:.10}");
        if buf.contains('.') {
            while buf.ends_with('0') {
                buf.pop();
            }
            if buf.ends_with('.') {
                buf.pop();
            }
        }
        if buf == "-0" || buf.is_empty() {
            buf.clear();
            buf.push('0');
        }
    }
    out.extend_from_slice(buf.as_bytes());
    Ok(())
}

fn write_pdf_name(out: &mut Vec<u8>, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out.push(b'/');
    for &byte in bytes {
        let regular = (0x21..=0x7E).contains(&byte)
            && !matches!(
                byte,
                b'#' | b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
            );
        if regular {
            out.push(byte);
        } else {
            out.push(b'#');
            out.push(HEX[usize::from(byte >> 4)]);
            out.push(HEX[usize::from(byte & 0x0F)]);
        }
    }
}

fn write_pdf_literal_string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'(');
    for &byte in bytes {
        match byte {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'(' => out.extend_from_slice(b"\\("),
            b')' => out.extend_from_slice(b"\\)"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\n' => out.extend_from_slice(b"\\n"),
            other => out.push(other),
        }
    }
    out.push(b')');
}

fn write_pdf_hex_string(out: &mut Vec<u8>, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out.push(b'<');
    for &byte in bytes {
        out.push(HEX[usize::from(byte >> 4)]);
        out.push(HEX[usize::from(byte & 0x0F)]);
    }
    out.push(b'>');
}

fn write_u32_ascii(out: &mut Vec<u8>, value: u32) {
    let mut buf = StackBuf::new();
    let _ = write!(buf, "{value}");
    out.extend_from_slice(buf.as_bytes());
}

fn write_i64_ascii(out: &mut Vec<u8>, value: i64) {
    let mut buf = StackBuf::new();
    let _ = write!(buf, "{value}");
    out.extend_from_slice(buf.as_bytes());
}

fn write_usize_ascii(out: &mut Vec<u8>, value: usize) {
    let mut buf = StackBuf::new();
    let _ = write!(buf, "{value}");
    out.extend_from_slice(buf.as_bytes());
}

fn write_xref_subsection_header(out: &mut Vec<u8>, start: u32, count: u32) {
    write_u32_ascii(out, start);
    out.push(b' ');
    write_u32_ascii(out, count);
    out.push(b'\n');
}

fn write_xref_in_use_entry(out: &mut Vec<u8>, offset: usize) {
    // ISO 32000-1 §7.5.4: every xref entry must be exactly 20 bytes.
    let mut buf = StackBuf::new();
    let _ = writeln!(buf, "{offset:010} 00000 n ");
    debug_assert_eq!(buf.as_bytes().len(), 20);
    out.extend_from_slice(buf.as_bytes());
}
