//! A PDF that shows only some of its pages.

use super::{Writer, intact, own_dict, page_tree, reference_str};
use crate::{Error, tail, verify};
use core::fmt::Write as _;
use hayro_syntax::Pdf;
use hayro_syntax::object::Dict;

/// What a page without them takes from the nodes above it.
const INHERITED: [&[u8]; 4] = [b"Resources", b"MediaBox", b"CropBox", b"Rotate"];

pub(crate) fn with_pages(pdf: &Pdf, first_free: u32, pages: &[usize]) -> Result<Vec<u8>, Error> {
    let tail = tail::read(pdf)?;
    let tree = page_tree(pdf, &tail)?;
    intact(pdf, &tree)?;
    let mut u = Writer::new(pdf, &tail, first_free, None);
    let mut kids = String::new();
    for &index in pages {
        let page = pdf.pages().get(index).ok_or(Error::PageOutOfRange(index))?;
        let id = own_dict(pdf, page)?;
        let mut d = b"<<\n".to_vec();
        u.entries(&mut d, id, page.raw(), |key| key != b"Parent")?;
        let mut missing = INHERITED.to_vec();
        missing.retain(|key| !page.raw().contains_key(*key));
        let mut above = tree.parents.get(&id);
        while let Some(node) = above.filter(|_| !missing.is_empty()) {
            let dict = pdf.xref().get::<Dict<'_>>(*node).ok_or(Error::Damaged)?;
            u.entries(&mut d, id, &dict, |key| missing.contains(&key))?;
            missing.retain(|key| !dict.contains_key(*key));
            above = tree.parents.get(node);
        }
        d.extend_from_slice(format!("/Parent {}\n>>", reference_str(tree.root)).as_bytes());
        if u.objects.insert(id, d).is_some() {
            return Err(Error::PageOutOfRange(index));
        }
        let _ = write!(kids, " {}", reference_str(id));
    }
    let root = format!("<< /Type /Pages /Count {} /Kids [{kids} ] >>", pages.len());
    u.objects.insert(tree.root, root.into_bytes());

    let mut out = pdf.data().as_ref().to_vec();
    let update = u.finish(&tail, out.len())?;
    out.extend(update);
    let read = verify::open(pdf, out.clone())?;
    let same = read.pages().len() == pages.len()
        && read.pages().iter().zip(pages).all(|(new, &old)| {
            let old = &pdf.pages()[old];
            new.raw().obj_id() == old.raw().obj_id()
                && new.render_dimensions() == old.render_dimensions()
                && new.initial_transform(false) == old.initial_transform(false)
        });
    match same && !read.xref().is_repaired() && !pdf.xref().is_repaired() {
        true => Ok(out),
        false => Err(Error::Damaged),
    }
}
