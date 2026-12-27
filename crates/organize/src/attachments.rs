//! Document-level file attachments (`/Names /EmbeddedFiles`, ISO 32000-2 §7.11.4): add a file,
//! delete one, and change its description. The name tree is rewritten flat and sorted, keeping
//! every other entry (and every other name tree in `/Names`) as it was.

use pdfcraft_cos::{Dict, Document, ObjRef, Object, PdfString, Stream};

use crate::OrganizeError;

/// Largest file that can be attached (bytes), well under the decoded-stream ceiling.
pub const MAX_ATTACHMENT: usize = 512 << 20;
/// Longest attachment name or description (characters).
const MAX_TEXT: usize = 1024;

/// A document-level attachment: its key in the name tree (as text) and its description.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentEntry {
    pub name: String,
    pub description: Option<String>,
}

/// The catalog's `/Names` dictionary, and the object holding it when it is indirect.
fn names_dict(doc: &Document) -> Result<(ObjRef, Option<ObjRef>, Dict), OrganizeError> {
    let root = doc.root().ok_or(OrganizeError::NoPageTree)?;
    let catalog = doc.get(root);
    let Some(c) = catalog.as_dict() else { return Err(OrganizeError::Invalid("the document catalog is not a dictionary".into())) };
    match c.get(b"Names") {
        Some(Object::Ref(r)) => Ok((root, Some(*r), doc.get(*r).as_dict().cloned().unwrap_or_default())),
        Some(Object::Dict(d)) => Ok((root, None, d.clone())),
        _ => Ok((root, None, Dict::new())),
    }
}

/// The `/EmbeddedFiles` entries, flattened in tree order.
fn entries(doc: &Document) -> Result<Vec<(Vec<u8>, Object)>, OrganizeError> {
    let (_, _, names) = names_dict(doc)?;
    let mut out = Vec::new();
    if let Some(tree) = names.get(b"EmbeddedFiles") {
        crate::import::name_tree_entries(doc, tree, 0, &mut out);
    }
    Ok(out)
}

/// Write `entries` back as a flat, sorted `/EmbeddedFiles` tree (removed when empty).
fn write_entries(doc: &mut Document, mut list: Vec<(Vec<u8>, Object)>) -> Result<(), OrganizeError> {
    let (root, indirect, mut names) = names_dict(doc)?;
    if list.is_empty() {
        names.remove(b"EmbeddedFiles");
    } else {
        list.sort_by_cached_key(|e| key_text(&e.0));
        let mut arr = Vec::with_capacity(list.len().saturating_mul(2));
        for (k, v) in list {
            arr.push(Object::String(PdfString::literal(k)));
            arr.push(v);
        }
        let mut tree = Dict::new();
        tree.set(b"Names".to_vec(), Object::Array(arr));
        let tree = doc.add(tree);
        names.set(b"EmbeddedFiles".to_vec(), Object::Ref(tree));
    }
    match indirect {
        Some(r) => doc.update_dict(r, move |d| *d = names)?,
        None => doc.update_dict(root, move |c| {
            if names.is_empty() {
                c.remove(b"Names");
            } else {
                c.set(b"Names".to_vec(), Object::Dict(names));
            }
        })?,
    }
    Ok(())
}

fn key_text(bytes: &[u8]) -> String {
    PdfString::literal(bytes.to_vec()).to_text()
}

fn clean(cmd: &str, s: &str) -> Result<String, OrganizeError> {
    let s: String = s.chars().filter(|c| !c.is_control()).collect();
    let s = s.trim();
    if s.chars().count() > MAX_TEXT {
        return Err(OrganizeError::Invalid(format!("{cmd}: at most {MAX_TEXT} characters")));
    }
    Ok(s.to_string())
}

/// The document-level attachments, sorted by name.
pub fn document_attachments(doc: &Document) -> Result<Vec<AttachmentEntry>, OrganizeError> {
    let mut out: Vec<AttachmentEntry> = entries(doc)?
        .into_iter()
        .map(|(k, v)| {
            let spec = doc.resolve(&v);
            let description = spec.as_dict().and_then(|d| d.get(b"Desc")).and_then(|o| doc.resolve(o).as_string().map(PdfString::to_text));
            AttachmentEntry { name: key_text(&k), description }
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Attach `data` as `file_name` (a free name is chosen when it is taken: "a (2).txt"), with an
/// optional description. Returns the name it was stored under.
pub fn add_attachment(doc: &mut Document, file_name: &str, data: &[u8], description: Option<&str>) -> Result<String, OrganizeError> {
    let base = clean("attachment name", file_name.rsplit(['/', '\\']).next().unwrap_or(file_name))?;
    if base.is_empty() {
        return Err(OrganizeError::Invalid("an attachment needs a file name".into()));
    }
    if data.len() > MAX_ATTACHMENT {
        return Err(OrganizeError::Invalid(format!("attachments are limited to {} MB", MAX_ATTACHMENT >> 20)));
    }
    let description = match description {
        Some(d) => Some(clean("description", d)?).filter(|d| !d.is_empty()),
        None => None,
    };
    let mut list = entries(doc)?;
    let taken: std::collections::HashSet<String> = list.iter().map(|(k, _)| key_text(k)).collect();
    let (stem, ext) = match base.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (base.clone(), String::new()),
    };
    let mut name = base.clone();
    let mut n = 2u32;
    while taken.contains(&name) {
        name = format!("{stem} ({n}){ext}");
        n = n.saturating_add(1);
    }
    let mut params = Dict::new();
    params.set(b"Size".to_vec(), Object::Int(i64::try_from(data.len()).unwrap_or(i64::MAX)));
    let mut sd = Dict::new();
    sd.set(b"Type".to_vec(), Object::name("EmbeddedFile"));
    sd.set(b"Params".to_vec(), Object::Dict(params));
    let file = doc.add(Object::Stream(Stream::flate(sd, data)));
    let mut ef = Dict::new();
    ef.set(b"F".to_vec(), Object::Ref(file));
    ef.set(b"UF".to_vec(), Object::Ref(file));
    let mut spec = Dict::new();
    spec.set(b"Type".to_vec(), Object::name("Filespec"));
    spec.set(b"F".to_vec(), PdfString::text(&ascii_name(&name)));
    spec.set(b"UF".to_vec(), PdfString::text(&name));
    spec.set(b"EF".to_vec(), Object::Dict(ef));
    if let Some(d) = &description {
        spec.set(b"Desc".to_vec(), PdfString::text(d));
    }
    let spec = doc.add(spec);
    list.push((PdfString::text(&name).bytes, Object::Ref(spec)));
    write_entries(doc, list)?;
    Ok(name)
}

/// `/F` wants a portable name: non-ASCII characters become `_` (`/UF` keeps the real one).
fn ascii_name(name: &str) -> String {
    name.chars().map(|c| if (' '..='~').contains(&c) { c } else { '_' }).collect()
}

/// The index in `list` of the attachment named `name`.
fn find(list: &[(Vec<u8>, Object)], name: &str) -> Result<usize, OrganizeError> {
    list.iter().position(|(k, _)| key_text(k) == name).ok_or_else(|| OrganizeError::Invalid(format!("no attachment named “{name}”")))
}

/// Remove the attachment named `name` (its file data goes with the next full save).
pub fn delete_attachment(doc: &mut Document, name: &str) -> Result<(), OrganizeError> {
    let mut list = entries(doc)?;
    let i = find(&list, name)?;
    list.remove(i);
    write_entries(doc, list)
}

/// Set (or, when empty, remove) the description of the attachment named `name`.
pub fn set_attachment_description(doc: &mut Document, name: &str, description: &str) -> Result<(), OrganizeError> {
    let description = clean("description", description)?;
    let mut list = entries(doc)?;
    let i = find(&list, name)?;
    let Some((_, v)) = list.get_mut(i) else { return Err(OrganizeError::Invalid(format!("no attachment named “{name}”"))) };
    let set = |d: &mut Dict| {
        if description.is_empty() {
            d.remove(b"Desc");
        } else {
            d.set(b"Desc".to_vec(), PdfString::text(&description));
        }
    };
    match v {
        Object::Ref(r) => {
            let r = *r;
            if doc.get(r).as_dict().is_none() {
                return Err(OrganizeError::Invalid(format!("the attachment “{name}” has no file specification")));
            }
            doc.update_dict(r, set)?;
            Ok(())
        }
        Object::Dict(d) => {
            set(d);
            write_entries(doc, list)
        }
        _ => Err(OrganizeError::Invalid(format!("the attachment “{name}” has no file specification"))),
    }
}
