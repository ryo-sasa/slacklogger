//! Bounded, byte-only OOXML subset. No filesystem, network or formula execution.
use crate::{
    ImportMapping,
    legacy_conversion::{
        LegacyCell, LegacyColumnMap, LegacyConversionBatch, LegacyDecodedRow, LegacyOriginalSource,
        LegacyUnusableCell, convert_legacy_rows,
    },
};
use archive_core::SlackTs;
use quick_xml::{Reader, events::Event};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    io::{Cursor, Read},
};
use uuid::Uuid;

const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOTAL: u64 = 32 * 1024 * 1024;
const MAX_ENTRY: u64 = 8 * 1024 * 1024;
const ROWS_PER_SHEET: u64 = 1_048_576;
const SPREADSHEET_NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const REL_NS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const OFFICE_REL_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const TYPES_NS: &str = "http://schemas.openxmlformats.org/package/2006/content-types";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum XlsxError {
    InvalidZip,
    UnsafeZip,
    LimitExceeded,
    InvalidXml,
    UnsupportedWorkbook,
    InvalidSelection,
    ConversionRejected,
}
impl XlsxError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidZip => "xlsx_invalid_zip",
            Self::UnsafeZip => "xlsx_unsafe_zip",
            Self::LimitExceeded => "xlsx_limit_exceeded",
            Self::InvalidXml => "xlsx_invalid_xml",
            Self::UnsupportedWorkbook => "xlsx_unsupported_workbook",
            Self::InvalidSelection => "xlsx_invalid_selection",
            Self::ConversionRejected => "xlsx_conversion_rejected",
        }
    }
}
impl fmt::Display for XlsxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}
impl std::error::Error for XlsxError {}

/// Zero-based workbook sheet index; inclusive original one-based row range.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct XlsxSelection {
    pub sheet_index: usize,
    pub first_row: u32,
    pub last_row: u32,
    pub column_count: usize,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct XlsxRowOrigin {
    pub sheet_index: usize,
    pub original_row: u32,
    pub row_ordinal: u64,
}
#[derive(Clone)]
pub struct XlsxDecoded {
    pub original_sha256: String,
    pub rows: Vec<LegacyDecodedRow>,
    pub origins: Vec<XlsxRowOrigin>,
}
impl fmt::Debug for XlsxDecoded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XlsxDecoded")
            .field("origins", &self.origins)
            .finish_non_exhaustive()
    }
}
#[derive(Clone, Debug)]
pub struct XlsxConversion {
    pub conversion: LegacyConversionBatch,
    pub origins: Vec<XlsxRowOrigin>,
}

struct Node {
    namespace: String,
    relationship_namespace: String,
    name: String,
    attrs: BTreeMap<String, String>,
    text: String,
    children: Vec<Node>,
}
impl Node {
    fn append(&mut self, text: &str) -> Result<(), XlsxError> {
        if self
            .text
            .len()
            .checked_add(text.len())
            .is_none_or(|n| n > 1024 * 1024)
        {
            return Err(XlsxError::LimitExceeded);
        }
        self.text.push_str(text);
        Ok(())
    }
    fn attr(&self, key: &str) -> Result<&str, XlsxError> {
        self.attrs
            .get(key)
            .map(String::as_str)
            .ok_or(XlsxError::UnsupportedWorkbook)
    }
    fn child(&self, key: &str) -> Option<&Node> {
        self.children.iter().find(|n| n.name == key)
    }
}
fn xml(bytes: &[u8]) -> Result<Node, XlsxError> {
    xml_mode(bytes, false)
}
// Ancillary XML is bounded and namespace-checked, never interpreted as cells.
fn xml_mode(bytes: &[u8], inert: bool) -> Result<Node, XlsxError> {
    let input = std::str::from_utf8(bytes).map_err(|_| XlsxError::InvalidXml)?;
    let mut reader = Reader::from_str(input);
    reader.config_mut().expand_empty_elements = true;
    let mut stack: Vec<Node> = Vec::new();
    let mut namespace_scopes: Vec<BTreeMap<String, String>> = Vec::new();
    let mut root = None;
    let mut nodes = 0;
    loop {
        match reader.read_event().map_err(|_| XlsxError::InvalidXml)? {
            Event::Start(e) => {
                nodes += 1;
                if nodes > 200_000 || stack.len() >= 32 {
                    return Err(XlsxError::LimitExceeded);
                }
                let mut name = e.name().as_ref().to_owned();
                if name.len() > 256 {
                    return Err(XlsxError::LimitExceeded);
                }
                if !inert && name.contains(':') {
                    return Err(XlsxError::UnsupportedWorkbook);
                }
                let mut attrs = BTreeMap::new();
                for a in e.attributes() {
                    let a = a.map_err(|_| XlsxError::InvalidXml)?;
                    let key = a.key.as_ref().to_owned();
                    let value = a
                        .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                        .map_err(|_| XlsxError::InvalidXml)?
                        .into_owned();
                    if key.len() > 256
                        || attrs.len() >= 128
                        || (key.starts_with("xmlns") && value.len() > 256)
                    {
                        return Err(XlsxError::LimitExceeded);
                    }
                    if attrs.insert(key, value).is_some() {
                        return Err(XlsxError::InvalidXml);
                    }
                }
                let mut namespace = attrs.get("xmlns").cloned().unwrap_or_else(|| {
                    stack
                        .last()
                        .map(|n| n.namespace.clone())
                        .unwrap_or_default()
                });
                let relationship_namespace = attrs.get("xmlns:r").cloned().unwrap_or_else(|| {
                    stack
                        .last()
                        .map(|n| n.relationship_namespace.clone())
                        .unwrap_or_default()
                });
                let mut bindings = namespace_scopes.last().cloned().unwrap_or_default();
                bindings.insert(
                    "xml".to_owned(),
                    "http://www.w3.org/XML/1998/namespace".to_owned(),
                );
                for (key, value) in &attrs {
                    if let Some(prefix) = key.strip_prefix("xmlns:") {
                        if prefix.is_empty() || prefix.contains(':') {
                            return Err(XlsxError::UnsupportedWorkbook);
                        }
                        bindings.insert(prefix.to_owned(), value.clone());
                    }
                }
                if attrs
                    .get("xmlns:xml")
                    .is_some_and(|v| v != "http://www.w3.org/XML/1998/namespace")
                    || attrs.contains_key("xmlns:xmlns")
                {
                    return Err(XlsxError::UnsupportedWorkbook);
                }
                if let Some(default) = attrs.get("xmlns") {
                    bindings.insert(String::new(), default.clone());
                }
                if bindings.len() > 32 {
                    return Err(XlsxError::LimitExceeded);
                }
                if inert {
                    namespace = bindings.get("").cloned().unwrap_or_default();
                    if let Some((prefix, local)) = name.split_once(':') {
                        if prefix.is_empty() || local.is_empty() || local.contains(':') {
                            return Err(XlsxError::UnsupportedWorkbook);
                        }
                        namespace = bindings
                            .get(prefix)
                            .filter(|v| !v.is_empty())
                            .ok_or(XlsxError::UnsupportedWorkbook)?
                            .clone();
                        name = local.to_owned();
                    }
                    for key in attrs.keys().filter(|k| !k.starts_with("xmlns:")) {
                        if let Some((prefix, _)) = key.split_once(':')
                            && bindings.get(prefix).is_none_or(|v| v.is_empty())
                        {
                            return Err(XlsxError::UnsupportedWorkbook);
                        }
                    }
                }
                if !inert
                    && (stack.last().is_some_and(|n| n.namespace != namespace)
                        || attrs.keys().any(|k| {
                            k.contains(':')
                                && !matches!(k.as_str(), "xmlns:r" | "r:id" | "xml:space")
                        })
                        || (attrs.contains_key("r:id") && relationship_namespace != OFFICE_REL_NS))
                {
                    return Err(XlsxError::UnsupportedWorkbook);
                }
                namespace_scopes.push(bindings);
                stack.push(Node {
                    namespace,
                    relationship_namespace,
                    name,
                    attrs,
                    text: String::new(),
                    children: Vec::new(),
                });
            }
            Event::End(_) => {
                namespace_scopes.pop().ok_or(XlsxError::InvalidXml)?;
                let n = stack.pop().ok_or(XlsxError::InvalidXml)?;
                if !inert && !n.children.is_empty() && !n.text.trim().is_empty() {
                    return Err(XlsxError::UnsupportedWorkbook);
                }
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(n);
                } else if root.replace(n).is_some() {
                    return Err(XlsxError::InvalidXml);
                }
            }
            Event::Text(e) => {
                let t = e.xml10_content();
                if let Some(n) = stack.last_mut() {
                    n.append(&t)?;
                } else if !t.trim().is_empty() {
                    return Err(XlsxError::InvalidXml);
                }
            }
            Event::GeneralRef(e) => {
                let value =
                    if let Some(c) = e.resolve_char_ref().map_err(|_| XlsxError::InvalidXml)? {
                        c.to_string()
                    } else {
                        match e.as_ref() {
                            "amp" => "&",
                            "lt" => "<",
                            "gt" => ">",
                            "quot" => "\"",
                            "apos" => "'",
                            _ => return Err(XlsxError::InvalidXml),
                        }
                        .to_owned()
                    };
                stack
                    .last_mut()
                    .ok_or(XlsxError::InvalidXml)?
                    .append(&value)?;
            }
            Event::Decl(e) => {
                if e.encoding()
                    .transpose()
                    .map_err(|_| XlsxError::InvalidXml)?
                    .is_some_and(|v| !v.eq_ignore_ascii_case("utf-8"))
                {
                    return Err(XlsxError::UnsupportedWorkbook);
                }
            }
            Event::Comment(_) => (),
            Event::Eof => break,
            _ => return Err(XlsxError::InvalidXml),
        }
    }
    if !stack.is_empty() {
        return Err(XlsxError::InvalidXml);
    }
    root.ok_or(XlsxError::InvalidXml)
}
fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && name.is_ascii()
        && !name.contains(['\\', ':', '\0'])
        && name
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != "..")
}
fn ancillary(name: &str) -> Option<(&'static str, &'static str, &'static str)> {
    match name {
        "docProps/core.xml" => Some((
            "coreProperties",
            "http://schemas.openxmlformats.org/package/2006/metadata/core-properties",
            "application/vnd.openxmlformats-package.core-properties+xml",
        )),
        "docProps/app.xml" => Some((
            "Properties",
            "http://schemas.openxmlformats.org/officeDocument/2006/extended-properties",
            "application/vnd.openxmlformats-officedocument.extended-properties+xml",
        )),
        "xl/theme/theme1.xml" => Some((
            "theme",
            "http://schemas.openxmlformats.org/drawingml/2006/main",
            "application/vnd.openxmlformats-officedocument.theme+xml",
        )),
        _ => None,
    }
}
fn members(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, XlsxError> {
    if bytes.len() > MAX_BYTES {
        return Err(XlsxError::LimitExceeded);
    }
    preflight_directory(bytes)?;
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| XlsxError::InvalidZip)?;
    if zip.len() > 256 {
        return Err(XlsxError::LimitExceeded);
    }
    let mut names = BTreeSet::new();
    let mut total = 0_u64;
    let mut spans = Vec::new();
    for i in 0..zip.len() {
        let f = zip.by_index(i).map_err(|_| XlsxError::UnsafeZip)?;
        let name = f.name().map_err(|_| XlsxError::UnsafeZip)?.into_owned();
        if !safe_name(&name)
            || !names.insert(name)
            || f.encrypted()
            || f.is_symlink()
            || !f.is_file()
            || !matches!(
                f.compression(),
                zip::CompressionMethod::Stored | zip::CompressionMethod::Deflated
            )
            || f.unix_mode()
                .is_some_and(|m| m & 0o170000 != 0 && m & 0o170000 != 0o100000)
        {
            return Err(XlsxError::UnsafeZip);
        }
        total = total
            .checked_add(f.size())
            .ok_or(XlsxError::LimitExceeded)?;
        if f.size() > MAX_ENTRY
            || total > MAX_TOTAL
            || f.size()
                > f.compressed_size()
                    .max(1)
                    .checked_mul(200)
                    .ok_or(XlsxError::LimitExceeded)?
        {
            return Err(XlsxError::LimitExceeded);
        }
        let end = f
            .data_start()
            .ok_or(XlsxError::UnsafeZip)?
            .checked_add(f.compressed_size())
            .ok_or(XlsxError::UnsafeZip)?;
        if end > bytes.len() as u64 || end > f.central_header_start() {
            return Err(XlsxError::UnsafeZip);
        }
        spans.push((f.header_start(), end));
    }
    spans.sort_unstable();
    if spans.windows(2).any(|p| p[0].1 > p[1].0) {
        return Err(XlsxError::UnsafeZip);
    }
    let mut result = BTreeMap::new();
    for i in 0..zip.len() {
        let mut f = zip.by_index(i).map_err(|_| XlsxError::InvalidZip)?;
        let name = f.name().map_err(|_| XlsxError::InvalidZip)?.into_owned();
        let expected = f.size();
        let mut data = Vec::new();
        (&mut f)
            .take(MAX_ENTRY + 1)
            .read_to_end(&mut data)
            .map_err(|_| XlsxError::InvalidZip)?;
        if data.len() as u64 != expected {
            return Err(XlsxError::InvalidZip);
        }
        if name.ends_with(".xml") || name.ends_with(".rels") {
            let document = xml_mode(&data, ancillary(&name).is_some())?;
            let expected = match name.as_str() {
                "[Content_Types].xml" => ("Types", TYPES_NS),
                "_rels/.rels" | "xl/_rels/workbook.xml.rels" => ("Relationships", REL_NS),
                "xl/workbook.xml" => ("workbook", SPREADSHEET_NS),
                "xl/sharedStrings.xml" => ("sst", SPREADSHEET_NS),
                "xl/styles.xml" => ("styleSheet", SPREADSHEET_NS),
                _ if ancillary(&name).is_some() => {
                    let (root, ns, _) = ancillary(&name).ok_or(XlsxError::UnsupportedWorkbook)?;
                    (root, ns)
                }
                _ if name.starts_with("xl/worksheets/") && name.ends_with(".xml") => {
                    ("worksheet", SPREADSHEET_NS)
                }
                _ => return Err(XlsxError::UnsupportedWorkbook),
            };
            if document.name != expected.0 || document.namespace != expected.1 {
                return Err(XlsxError::UnsupportedWorkbook);
            }
            if name.ends_with(".rels")
                && document
                    .children
                    .iter()
                    .any(|n| n.attrs.contains_key("TargetMode"))
            {
                return Err(XlsxError::UnsupportedWorkbook);
            }
        }
        if name.contains("vba")
            || name.contains("externalLink")
            || !(name.ends_with(".xml") || name.ends_with(".rels"))
        {
            return Err(XlsxError::UnsupportedWorkbook);
        }
        result.insert(name, data);
    }
    Ok(result)
}
// Bound central-directory work before handing attacker-controlled counts to ZIP.
// ZIP64, split archives, prepended/trailing containers and duplicate names are
// outside this deliberately narrow subset.
fn preflight_directory(bytes: &[u8]) -> Result<(), XlsxError> {
    let u16_at = |i: usize| -> Result<u16, XlsxError> {
        Ok(u16::from_le_bytes(
            bytes
                .get(i..i + 2)
                .ok_or(XlsxError::InvalidZip)?
                .try_into()
                .map_err(|_| XlsxError::InvalidZip)?,
        ))
    };
    let u32_at = |i: usize| -> Result<u32, XlsxError> {
        Ok(u32::from_le_bytes(
            bytes
                .get(i..i + 4)
                .ok_or(XlsxError::InvalidZip)?
                .try_into()
                .map_err(|_| XlsxError::InvalidZip)?,
        ))
    };
    if !bytes.starts_with(b"PK\x03\x04") {
        return Err(XlsxError::InvalidZip);
    }
    let end = (bytes.len().saturating_sub(65_557)..bytes.len().saturating_sub(21))
        .rev()
        .find(|&i| {
            bytes.get(i..i + 4) == Some(b"PK\x05\x06")
                && u16_at(i + 20).is_ok_and(|n| i + 22 + usize::from(n) == bytes.len())
        })
        .ok_or(XlsxError::InvalidZip)?;
    let count = usize::from(u16_at(end + 10)?);
    if count == 0 || count > 256 {
        return Err(XlsxError::LimitExceeded);
    }
    if u16_at(end + 4)? != 0 || u16_at(end + 6)? != 0 || usize::from(u16_at(end + 8)?) != count {
        return Err(XlsxError::UnsafeZip);
    }
    let mut cursor = u32_at(end + 16)? as usize;
    if cursor.checked_add(u32_at(end + 12)? as usize) != Some(end) {
        return Err(XlsxError::UnsafeZip);
    }
    let mut names = BTreeSet::new();
    for _ in 0..count {
        if bytes.get(cursor..cursor + 4) != Some(b"PK\x01\x02") {
            return Err(XlsxError::InvalidZip);
        }
        let name_len = usize::from(u16_at(cursor + 28)?);
        let extra_len = usize::from(u16_at(cursor + 30)?);
        let comment_len = usize::from(u16_at(cursor + 32)?);
        if u16_at(cursor + 8)? & 1 != 0
            || u16_at(cursor + 34)? != 0
            || u32_at(cursor + 20)? == u32::MAX
            || u32_at(cursor + 24)? == u32::MAX
        {
            return Err(XlsxError::UnsafeZip);
        }
        let name = std::str::from_utf8(
            bytes
                .get(cursor + 46..cursor + 46 + name_len)
                .ok_or(XlsxError::InvalidZip)?,
        )
        .map_err(|_| XlsxError::UnsafeZip)?;
        if !safe_name(name) || !names.insert(name) {
            return Err(XlsxError::UnsafeZip);
        }
        let local = u32_at(cursor + 42)? as usize;
        if local > end {
            return Err(XlsxError::UnsafeZip);
        }
        if bytes.get(local..local + 4) != Some(b"PK\x03\x04")
            || u16_at(local + 6)? != u16_at(cursor + 8)?
            || u16_at(local + 8)? != u16_at(cursor + 10)?
        {
            return Err(XlsxError::UnsafeZip);
        }
        let local_len = usize::from(u16_at(local + 26)?);
        if bytes.get(local + 30..local + 30 + local_len) != Some(name.as_bytes()) {
            return Err(XlsxError::UnsafeZip);
        }
        cursor += 46 + name_len + extra_len + comment_len;
        if cursor > end {
            return Err(XlsxError::InvalidZip);
        }
    }
    if cursor != end {
        return Err(XlsxError::InvalidZip);
    }
    Ok(())
}
fn part(parts: &BTreeMap<String, Vec<u8>>, name: &str) -> Result<Node, XlsxError> {
    let node = xml(parts.get(name).ok_or(XlsxError::UnsupportedWorkbook)?)?;
    let ns = if name.ends_with(".rels") {
        REL_NS
    } else if name == "[Content_Types].xml" {
        TYPES_NS
    } else {
        SPREADSHEET_NS
    };
    if node.namespace != ns {
        return Err(XlsxError::UnsupportedWorkbook);
    }
    Ok(node)
}
fn plain_string(n: &Node) -> Result<String, XlsxError> {
    if !n.text.trim().is_empty()
        || n.children.len() != 1
        || n.children[0].name != "t"
        || !n.children[0].children.is_empty()
    {
        return Err(XlsxError::UnsupportedWorkbook);
    }
    Ok(n.children[0].text.clone())
}
fn package_types(parts: &BTreeMap<String, Vec<u8>>) -> Result<BTreeMap<String, String>, XlsxError> {
    let root = part(parts, "_rels/.rels")?;
    if root.name != "Relationships" || !root.text.trim().is_empty() {
        return Err(XlsxError::UnsupportedWorkbook);
    }
    let mut root_ids = BTreeSet::new();
    let mut root_targets = BTreeSet::new();
    let mut office_count = 0;
    for rel in &root.children {
        let target = rel.attr("Target")?;
        if rel.name != "Relationship"
            || rel.attr("Id")?.is_empty()
            || !root_ids.insert(rel.attr("Id")?)
            || !root_targets.insert(target)
            || rel.attrs.contains_key("TargetMode")
            || !rel.children.is_empty()
            || !rel.text.trim().is_empty()
        {
            return Err(XlsxError::UnsupportedWorkbook);
        }
        match (rel.attr("Type")?, target) {
            (
                "http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument",
                "xl/workbook.xml",
            ) => office_count += 1,
            (
                "http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties",
                "docProps/core.xml",
            )
            | (
                "http://schemas.openxmlformats.org/officeDocument/2006/relationships/extended-properties",
                "docProps/app.xml",
            ) => {
                if !parts.contains_key(target) {
                    return Err(XlsxError::UnsupportedWorkbook);
                }
            }
            _ => return Err(XlsxError::UnsupportedWorkbook),
        }
    }
    if office_count != 1 {
        return Err(XlsxError::UnsupportedWorkbook);
    }
    let types = part(parts, "[Content_Types].xml")?;
    if types.name != "Types" || !types.text.trim().is_empty() {
        return Err(XlsxError::UnsupportedWorkbook);
    }
    let mut overrides = BTreeMap::new();
    let mut defaults = BTreeMap::new();
    for n in &types.children {
        if !n.children.is_empty() || !n.text.trim().is_empty() {
            return Err(XlsxError::UnsupportedWorkbook);
        }
        match n.name.as_str() {
            "Override" => {
                let path = n.attr("PartName")?;
                if !path.starts_with('/')
                    || !safe_name(&path[1..])
                    || overrides
                        .insert(path.to_owned(), n.attr("ContentType")?.to_owned())
                        .is_some()
                {
                    return Err(XlsxError::UnsupportedWorkbook);
                }
            }
            "Default" => {
                if defaults
                    .insert(
                        n.attr("Extension")?.to_owned(),
                        n.attr("ContentType")?.to_owned(),
                    )
                    .is_some()
                {
                    return Err(XlsxError::UnsupportedWorkbook);
                }
            }
            _ => return Err(XlsxError::UnsupportedWorkbook),
        }
    }
    if overrides.get("/xl/workbook.xml").map(String::as_str)
        != Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml")
        || defaults.get("rels").map(String::as_str)
            != Some("application/vnd.openxmlformats-package.relationships+xml")
    {
        return Err(XlsxError::UnsupportedWorkbook);
    }
    if defaults.iter().any(|(ext, mime)| {
        !matches!(
            (ext.as_str(), mime.as_str()),
            ("xml", "application/xml")
                | (
                    "rels",
                    "application/vnd.openxmlformats-package.relationships+xml"
                )
        )
    }) {
        return Err(XlsxError::UnsupportedWorkbook);
    }
    for name in parts
        .keys()
        .filter(|n| (n.starts_with("xl/") || ancillary(n).is_some()) && n.ends_with(".xml"))
    {
        if !overrides.contains_key(&format!("/{name}")) {
            return Err(XlsxError::UnsupportedWorkbook);
        }
    }
    for (name, mime) in &overrides {
        if let Some((_, _, expected_mime)) = ancillary(&name[1..]) {
            if mime != expected_mime || !parts.contains_key(&name[1..]) {
                return Err(XlsxError::UnsupportedWorkbook);
            }
            continue;
        }
        if !parts.contains_key(&name[1..])
            || !matches!(
                mime.as_str(),
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"
                    | "application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"
                    | "application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"
                    | "application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"
            )
        {
            return Err(XlsxError::UnsupportedWorkbook);
        }
    }
    Ok(overrides)
}
fn coordinate(value: &str) -> Result<(usize, u32), XlsxError> {
    let split = value
        .bytes()
        .position(|b| b.is_ascii_digit())
        .ok_or(XlsxError::UnsupportedWorkbook)?;
    let mut column = 0_usize;
    for b in value[..split].bytes() {
        if !b.is_ascii_uppercase() {
            return Err(XlsxError::UnsupportedWorkbook);
        }
        column = column
            .checked_mul(26)
            .and_then(|c| c.checked_add((b - b'A' + 1) as usize))
            .ok_or(XlsxError::LimitExceeded)?;
    }
    let row = value[split..]
        .parse::<u32>()
        .map_err(|_| XlsxError::UnsupportedWorkbook)?;
    if column == 0 || column > 1024 || row == 0 || u64::from(row) > ROWS_PER_SHEET {
        return Err(XlsxError::LimitExceeded);
    }
    Ok((column - 1, row))
}
fn cell(n: &Node, strings: &[String]) -> Result<LegacyCell, XlsxError> {
    let unusable = |unusable| LegacyCell::Unusable { unusable };
    if !n.text.trim().is_empty()
        || n.children.iter().any(|c| {
            !matches!(c.name.as_str(), "v" | "is" | "f")
                || (c.name != "is" && !c.children.is_empty())
        })
        || ["v", "is", "f"]
            .iter()
            .any(|name| n.children.iter().filter(|c| c.name == *name).count() > 1)
    {
        return Err(XlsxError::UnsupportedWorkbook);
    }
    if n.children.iter().any(|c| c.name == "f") {
        if n.child("is").is_some() {
            return Err(XlsxError::UnsupportedWorkbook);
        }
        return Ok(unusable(LegacyUnusableCell::Formula));
    }
    if n.children.iter().any(|c| c.name != "v" && c.name != "is") || n.children.len() > 1 {
        return Err(XlsxError::UnsupportedWorkbook);
    }
    let value = n.child("v").map(|v| v.text.as_str()).unwrap_or("");
    let kind = n.attrs.get("t").map(String::as_str).unwrap_or("n");
    if (kind == "inlineStr" && n.child("v").is_some())
        || (kind != "inlineStr" && n.child("is").is_some())
    {
        return Err(XlsxError::UnsupportedWorkbook);
    }
    match kind {
        "inlineStr" => Ok(LegacyCell::String(plain_string(
            n.child("is").ok_or(XlsxError::UnsupportedWorkbook)?,
        )?)),
        "s" => Ok(LegacyCell::String(
            strings
                .get(
                    value
                        .parse::<usize>()
                        .map_err(|_| XlsxError::UnsupportedWorkbook)?,
                )
                .ok_or(XlsxError::UnsupportedWorkbook)?
                .clone(),
        )),
        "n" if value.is_empty() => Ok(LegacyCell::Null),
        "n" => Ok(LegacyCell::Number(
            value.parse().map_err(|_| XlsxError::UnsupportedWorkbook)?,
        )),
        "b" => Ok(unusable(LegacyUnusableCell::Boolean)),
        "e" => Ok(unusable(LegacyUnusableCell::Error)),
        _ => Ok(unusable(LegacyUnusableCell::Unsupported)),
    }
}

pub fn decode_xlsx(bytes: &[u8], selections: &[XlsxSelection]) -> Result<XlsxDecoded, XlsxError> {
    if selections.is_empty()
        || selections.len() > 256
        || selections
            .windows(2)
            .any(|p| (p[0].sheet_index, p[0].last_row) >= (p[1].sheet_index, p[1].first_row))
        || selections.iter().any(|s| {
            s.first_row == 0
                || s.last_row < s.first_row
                || u64::from(s.last_row) > ROWS_PER_SHEET
                || s.column_count == 0
                || s.column_count > 1024
        })
    {
        return Err(XlsxError::InvalidSelection);
    }
    let parts = members(bytes)?;
    let types = package_types(&parts)?;
    let workbook = part(&parts, "xl/workbook.xml")?;
    if workbook.name != "workbook" {
        return Err(XlsxError::UnsupportedWorkbook);
    }
    if workbook
        .children
        .iter()
        .filter(|n| n.name == "sheets")
        .count()
        != 1
    {
        return Err(XlsxError::UnsupportedWorkbook);
    }
    let sheets = workbook
        .child("sheets")
        .ok_or(XlsxError::UnsupportedWorkbook)?;
    if !sheets.text.trim().is_empty() {
        return Err(XlsxError::UnsupportedWorkbook);
    }
    if sheets.children.len() > 64 {
        return Err(XlsxError::LimitExceeded);
    }
    let rels = part(&parts, "xl/_rels/workbook.xml.rels")?;
    if rels.name != "Relationships" || !rels.text.trim().is_empty() {
        return Err(XlsxError::UnsupportedWorkbook);
    }
    let mut targets = BTreeMap::new();
    let mut relationship_targets = BTreeSet::new();
    for rel in &rels.children {
        if rel.name != "Relationship" || rel.attrs.contains_key("TargetMode") {
            return Err(XlsxError::UnsupportedWorkbook);
        }
        let target = rel.attr("Target")?;
        if rel.attr("Id")?.is_empty() || !relationship_targets.insert(target.to_owned()) {
            return Err(XlsxError::UnsupportedWorkbook);
        }
        if !safe_name(target) {
            return Err(XlsxError::UnsafeZip);
        }
        let kind = rel.attr("Type")?;
        if !matches!(
            kind,
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet"
                | "http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings"
                | "http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles"
                | "http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme"
        ) || !rel.children.is_empty()
            || !rel.text.trim().is_empty()
        {
            return Err(XlsxError::UnsupportedWorkbook);
        }
        let mime = match kind.rsplit('/').next() {
            Some("worksheet") => {
                "application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"
            }
            Some("sharedStrings") => {
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"
            }
            Some("theme") => {
                if target != "theme/theme1.xml" {
                    return Err(XlsxError::UnsupportedWorkbook);
                }
                "application/vnd.openxmlformats-officedocument.theme+xml"
            }
            _ => "application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml",
        };
        if types.get(&format!("/xl/{target}")).map(String::as_str) != Some(mime)
            || !parts.contains_key(&format!("xl/{target}"))
        {
            return Err(XlsxError::UnsupportedWorkbook);
        }
        if targets
            .insert(
                rel.attr("Id")?.to_owned(),
                (target.to_owned(), rel.attr("Type")?.to_owned()),
            )
            .is_some()
        {
            return Err(XlsxError::UnsupportedWorkbook);
        }
    }
    let mut strings = Vec::new();
    let mut sheet_ids = BTreeSet::new();
    let mut sheet_targets = BTreeSet::new();
    for sheet in &sheets.children {
        let sheet_id = sheet
            .attr("sheetId")?
            .parse::<u32>()
            .map_err(|_| XlsxError::UnsupportedWorkbook)?;
        let (path, kind) = targets
            .get(sheet.attr("r:id")?)
            .ok_or(XlsxError::UnsupportedWorkbook)?;
        if sheet.name != "sheet"
            || sheet_id == 0
            || !sheet_ids.insert(sheet_id)
            || !sheet_targets.insert(path)
            || !path.starts_with("worksheets/")
            || kind != &format!("{OFFICE_REL_NS}/worksheet")
            || !sheet.children.is_empty()
            || !sheet.text.trim().is_empty()
        {
            return Err(XlsxError::UnsupportedWorkbook);
        }
    }
    if parts.contains_key("xl/sharedStrings.xml") {
        let table = part(&parts, "xl/sharedStrings.xml")?;
        if !targets.values().any(|(p, k)| {
            p == "sharedStrings.xml" && k == &format!("{OFFICE_REL_NS}/sharedStrings")
        }) {
            return Err(XlsxError::UnsupportedWorkbook);
        }
        if table.name != "sst" || !table.text.trim().is_empty() {
            return Err(XlsxError::UnsupportedWorkbook);
        }
        for n in &table.children {
            if n.name != "si" {
                return Err(XlsxError::UnsupportedWorkbook);
            }
            strings.push(plain_string(n)?);
            if strings.len() > 100_000 {
                return Err(XlsxError::LimitExceeded);
            }
        }
    }
    let mut rows = Vec::new();
    let mut origins = Vec::new();
    let mut decoded_bytes = 0_usize;
    let mut group_start = 0;
    while group_start < selections.len() {
        let sheet_index = selections[group_start].sheet_index;
        let group_end = group_start
            + selections[group_start..].partition_point(|s| s.sheet_index == sheet_index);
        let group = &selections[group_start..group_end];
        let selection = &group[0];
        let sheet = sheets
            .children
            .get(selection.sheet_index)
            .ok_or(XlsxError::InvalidSelection)?;
        if sheet.name != "sheet" {
            return Err(XlsxError::UnsupportedWorkbook);
        }
        let (path, kind) = targets
            .get(sheet.attr("r:id")?)
            .ok_or(XlsxError::UnsupportedWorkbook)?;
        if kind != "http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet"
            || !path.starts_with("worksheets/")
        {
            return Err(XlsxError::UnsupportedWorkbook);
        }
        let worksheet = part(&parts, &format!("xl/{path}"))?;
        if worksheet.name != "worksheet" {
            return Err(XlsxError::UnsupportedWorkbook);
        }
        if worksheet
            .children
            .iter()
            .filter(|n| n.name == "sheetData")
            .count()
            != 1
        {
            return Err(XlsxError::UnsupportedWorkbook);
        }
        let data = worksheet
            .child("sheetData")
            .ok_or(XlsxError::UnsupportedWorkbook)?;
        if !data.text.trim().is_empty() {
            return Err(XlsxError::UnsupportedWorkbook);
        }
        let mut previous = 0;
        for row in &data.children {
            if row.name != "row" || !row.text.trim().is_empty() {
                return Err(XlsxError::UnsupportedWorkbook);
            }
            let original_row = row
                .attr("r")?
                .parse::<u32>()
                .map_err(|_| XlsxError::UnsupportedWorkbook)?;
            if original_row <= previous || u64::from(original_row) > ROWS_PER_SHEET {
                return Err(XlsxError::UnsupportedWorkbook);
            }
            previous = original_row;
            let range_index = group.partition_point(|s| s.last_row < original_row);
            let selection = group
                .get(range_index)
                .filter(|s| original_row >= s.first_row);
            let selected = selection.is_some();
            let mut cells = if selected {
                vec![LegacyCell::Null; selection.ok_or(XlsxError::InvalidSelection)?.column_count]
            } else {
                Vec::new()
            };
            let mut previous_column = None;
            for n in &row.children {
                if n.name != "c" {
                    return Err(XlsxError::UnsupportedWorkbook);
                }
                let (column, r) = coordinate(n.attr("r")?)?;
                if r != original_row || previous_column.is_some_and(|p| column <= p) {
                    return Err(XlsxError::UnsupportedWorkbook);
                }
                previous_column = Some(column);
                let value = cell(n, &strings)?;
                if selected {
                    if column >= cells.len() {
                        return Err(XlsxError::InvalidSelection);
                    }
                    decoded_bytes += match &value {
                        LegacyCell::String(s) => s.len(),
                        LegacyCell::Number(_) => 32,
                        _ => 1,
                    };
                    if decoded_bytes > MAX_BYTES {
                        return Err(XlsxError::LimitExceeded);
                    }
                    cells[column] = value;
                }
            }
            if selected {
                if rows.len() >= 1000 {
                    return Err(XlsxError::LimitExceeded);
                }
                let row_ordinal = sheet_index as u64 * ROWS_PER_SHEET + u64::from(original_row - 1);
                rows.push(LegacyDecodedRow { row_ordinal, cells });
                origins.push(XlsxRowOrigin {
                    sheet_index,
                    original_row,
                    row_ordinal,
                });
            }
        }
        group_start = group_end;
    }
    Ok(XlsxDecoded {
        original_sha256: format!("{:x}", Sha256::digest(bytes)),
        rows,
        origins,
    })
}

pub fn convert_xlsx(
    bytes: &[u8],
    selections: &[XlsxSelection],
    columns: Option<&LegacyColumnMap>,
    target: &ImportMapping,
    source_id: Uuid,
    observed_at: SlackTs,
) -> Result<XlsxConversion, XlsxError> {
    let decoded = decode_xlsx(bytes, selections)?;
    let conversion = convert_legacy_rows(
        &decoded.rows,
        columns,
        target,
        LegacyOriginalSource {
            source_id,
            original_sha256: decoded.original_sha256,
            observed_at,
        },
    )
    .map_err(|_| XlsxError::ConversionRejected)?;
    Ok(XlsxConversion {
        conversion,
        origins: decoded.origins,
    })
}
