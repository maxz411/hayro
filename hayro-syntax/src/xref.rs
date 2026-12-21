//! Reading and querying the xref table of a PDF file.

use crate::crypto::{DecryptionError, DecryptionTarget, Decryptor, Secret};
use crate::data::Data;
use crate::metadata::Metadata;
use crate::object::Name;
use crate::object::ObjectIdentifier;
use crate::object::Stream;
use crate::object::dict::keys::{
    AUTHOR, CREATION_DATE, CREATOR, ENCRYPT, FIRST, ID, INDEX, INFO, KEYWORDS, METADATA, MOD_DATE,
    N, OCPROPERTIES, PAGES, PREV, PRODUCER, ROOT, SIZE, SUBJECT, TITLE, TYPE, VERSION, W, XREF_STM,
};
use crate::object::dict::probe_dict;
use crate::object::indirect::IndirectObject;
use crate::object::{Array, MaybeRef};
use crate::object::{DateTime, Dict};
use crate::object::{Object, ObjectLike};
use crate::pdf::PdfVersion;
use crate::reader::Reader;
use crate::reader::{Readable, ReaderContext, ReaderExt};
use crate::sync::{Arc, FxHashMap, OnceLock};
use crate::trivia::is_white_space_character;
use crate::util::findr_needle;
use crate::{PdfData, object};
use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::max;
use core::iter;
use core::ops::{Deref, Range};

pub(crate) const XREF_ENTRY_LEN: usize = 20;

#[derive(Debug, Copy, Clone)]
pub(crate) enum XRefError {
    Unknown,
    Encryption(DecryptionError),
}

pub(crate) fn root_xref(data: PdfData, password: &Secret) -> Result<XRef, XRefError> {
    let mut xref_map = FxHashMap::default();
    let xref_pos = find_last_xref_pos(data.as_ref()).ok_or(XRefError::Unknown)?;
    let (trailer, xref_depth) =
        populate_xref_impl(data.as_ref(), xref_pos, &mut xref_map).ok_or(XRefError::Unknown)?;

    XRef::new(
        data.clone(),
        xref_map,
        XRefInput::TrailerDictData(trailer),
        false,
        Some(xref_pos),
        Some(xref_depth),
        password,
    )
}

pub(crate) fn fallback(data: PdfData, password: &Secret) -> Option<XRef> {
    let (xref_map, xref_input) = fallback_xref_map(&data, password);

    if let Some(xref_input) = xref_input {
        XRef::new(
            data.clone(),
            xref_map,
            xref_input,
            true,
            None,
            None,
            password,
        )
        .ok()
    } else {
        None
    }
}

fn fallback_xref_map<'a>(data: &'a PdfData, password: &Secret) -> (XrefMap, Option<XRefInput<'a>>) {
    fallback_xref_map_inner(data, ReaderContext::dummy(), true, password)
}

fn fallback_xref_map_inner<'a>(
    data: &'a PdfData,
    mut dummy_ctx: ReaderContext<'a>,
    recurse: bool,
    password: &Secret,
) -> (XrefMap, Option<XRefInput<'a>>) {
    let mut xref_map = FxHashMap::default();
    let mut trailer_dicts = vec![];
    let mut root_ref = None;

    let mut r = Reader::new(data.as_ref());

    let mut last_obj_num = None;

    loop {
        let cur_pos = r.offset();

        let mut old_r = r.clone();

        if r.peek_byte().is_some_and(|b: u8| b.is_ascii_digit()) {
            if let Some(obj_id) = r.read::<ObjectIdentifier>(&dummy_ctx) {
                let mut cloned = r.clone();
                cloned.skip_white_spaces_and_comments();
                if cloned.skip::<Object<'_>>(false).is_some() {
                    xref_map.insert(obj_id, EntryType::Normal(cur_pos));
                    last_obj_num = Some(obj_id);
                    dummy_ctx.set_obj_number(obj_id);
                }
            } else {
                r.forward_while(|b| !is_white_space_character(b));
            }
        } else {
            let mut probe_reader = r.clone();
            if r.peek_bytes(2).is_some_and(|b| b == b"<<")
                && let Some(probe) =
                    { probe_dict(&mut probe_reader, &dummy_ctx, Some(b"<<"), b">>") }
            {
                r = probe_reader;
                if probe.has_root || probe.has_type {
                    let mut dict_reader = Reader::new(probe.data);
                    if let Some(dict) = dict_reader.read_with_context::<Dict<'_>>(&dummy_ctx) {
                        if probe.has_root && dict.contains_key(ROOT) {
                            trailer_dicts.push(dict.clone());
                        }

                        if dict
                            .get::<Name<'_>>(TYPE)
                            .is_some_and(|n| n.as_str() == "Catalog")
                        {
                            root_ref = last_obj_num;
                        }

                        if dict.get::<Name<'_>>(TYPE).as_deref() == Some(b"ObjStm")
                            && {
                                let mut after_dict = r.clone();
                                after_dict.skip_white_spaces_and_comments();
                                after_dict.forward_tag(b"stream").is_some()
                            }
                            && let Some(stream) = old_r.read_indirect::<Stream<'_>>(&dummy_ctx)
                            && let Some(last_obj_num) = last_obj_num
                            && let Some(obj_stream) = ObjectStream::new(&stream)
                        {
                            for (idx, (obj_num, range)) in obj_stream.members.iter().enumerate() {
                                if range.is_none() {
                                    continue;
                                }

                                let id = ObjectIdentifier::new(*obj_num, 0);
                                if xref_map
                                    .get(&id)
                                    .is_none_or(|e| !matches!(e, &EntryType::Normal(_)))
                                {
                                    xref_map.insert(
                                        id,
                                        EntryType::ObjStream(last_obj_num.obj_number, idx as u32),
                                    );
                                }
                            }
                        }
                    }
                }
            } else {
                let old_pos = r.offset;
                r.forward_while(|b| !is_white_space_character(b));
                if r.offset == old_pos {
                    r.read_byte();
                }
            }
        }

        if r.at_end() {
            break;
        }
    }

    let mut trailer_dict = None;

    for dict in trailer_dicts {
        if let Some(root_id) = dict.get_raw::<Dict<'_>>(ROOT) {
            let check = |dict: &Dict<'_>| -> bool { dict.contains_key(PAGES) };

            match root_id {
                MaybeRef::Ref(r) => match xref_map.get(&r.into()) {
                    Some(EntryType::Normal(offset)) => {
                        let mut reader = Reader::new(&data.as_ref()[*offset..]);

                        if let Some(obj) =
                            reader.read_with_context::<IndirectObject<Dict<'_>>>(&dummy_ctx)
                            && {
                                let obj = obj.get();
                                check(&obj)
                            }
                        {
                            trailer_dict = Some(dict);
                        }
                    }
                    Some(EntryType::ObjStream(obj_num, idx)) => {
                        if let Some(EntryType::Normal(offset)) =
                            xref_map.get(&ObjectIdentifier::new(*obj_num, 0))
                        {
                            let mut reader = Reader::new(&data.as_ref()[*offset..]);

                            if let Some(stream) =
                                reader.read_with_context::<IndirectObject<Stream<'_>>>(&dummy_ctx)
                                && {
                                    if let Some(object_stream) = ObjectStream::new(&stream.get())
                                        && let Some(obj) =
                                            object_stream.get::<Dict<'_>>(*idx, &dummy_ctx)
                                    {
                                        check(&obj)
                                    } else {
                                        false
                                    }
                                }
                            {
                                trailer_dict = Some(dict);
                            }
                        }
                    }
                    _ => {}
                },
                MaybeRef::NotRef(d) => {
                    if check(&d) {
                        trailer_dict = Some(dict);
                    }
                }
            }
        }
    }

    let has_encryption = trailer_dict
        .as_ref()
        .is_some_and(|t| t.contains_key(ENCRYPT));

    if has_encryption && recurse {
        // Redo with a decrypting context to find objects in encrypted object streams.
        if let Ok(xref) = XRef::new(
            data.clone(),
            xref_map.clone(),
            XRefInput::TrailerDictData(trailer_dict.as_ref().map(|d| d.data()).unwrap()),
            true,
            None,
            None,
            password,
        ) {
            let ctx = ReaderContext::new(&xref, false);
            let (patched_map, _) = fallback_xref_map_inner(data, ctx, false, password);
            xref_map = patched_map;
        }
    }

    if let Some(trailer_dict_data) = trailer_dict.map(|d| d.data()) {
        (
            xref_map,
            Some(XRefInput::TrailerDictData(trailer_dict_data)),
        )
    } else if let Some(root_ref) = root_ref {
        (xref_map, Some(XRefInput::RootRef(root_ref)))
    } else {
        (xref_map, None)
    }
}

const DUMMY_XREF: XRef = XRef(Inner::Dummy);

/// An xref table.
#[derive(Debug, Clone)]
pub struct XRef(Inner);

impl XRef {
    fn new(
        data: PdfData,
        xref_map: XrefMap,
        input: XRefInput<'_>,
        repaired: bool,
        last_xref_pos: Option<usize>,
        xref_depth: Option<usize>,
        password: &Secret,
    ) -> Result<Self, XRefError> {
        // The trailer can only be resolved once the xref exists.
        let trailer_data = TrailerData::dummy();
        let trailer = match input {
            XRefInput::TrailerDictData(dict) => {
                let start = (dict.as_ptr() as usize).wrapping_sub(data.as_ref().as_ptr() as usize);
                let end = start.wrapping_add(dict.len());
                (end <= data.as_ref().len() && start <= end).then_some(start..end)
            }
            XRefInput::RootRef(_) => None,
        };

        let mut xref = Self(Inner::Some(Arc::new(SomeRepr {
            data: Arc::new(Data::new(data)),
            map: Arc::new(MapRepr::new(xref_map, repaired)),
            repaired: OnceLock::new(),
            decryptor: None,
            has_ocgs: false,
            metadata: Arc::new(Metadata::default()),
            trailer_data,
            trailer,
            last_xref_pos,
            xref_depth,
            overlay: None,
            password: password.clone(),
        })));

        // Read the trailer twice so the catalog can be in an encrypted object stream.

        let mut decryptor = {
            match input {
                XRefInput::TrailerDictData(trailer_dict_data) => {
                    let mut r = Reader::new(trailer_dict_data);

                    let trailer_dict = r
                        .read_with_context::<Dict<'_>>(&ReaderContext::new(&xref, false))
                        .ok_or(XRefError::Unknown)?;

                    get_decryptor(&trailer_dict, password)?
                }
                XRefInput::RootRef(_) => None,
            }
        };

        match &mut xref.0 {
            Inner::Dummy => unreachable!(),
            Inner::Some(r) => {
                let mutable = Arc::get_mut(r).unwrap();
                mutable.decryptor = decryptor.clone().map(Arc::new);
            }
        }

        let (trailer_data, has_ocgs, metadata) = match input {
            XRefInput::TrailerDictData(trailer_dict_data) => {
                let mut r = Reader::new(trailer_dict_data);

                let trailer_dict = r
                    .read_with_context::<Dict<'_>>(&ReaderContext::new(&xref, false))
                    .ok_or(XRefError::Unknown)?;

                let root_ref = trailer_dict.get_ref(ROOT).ok_or(XRefError::Unknown)?;
                let root = trailer_dict
                    .get::<Dict<'_>>(ROOT)
                    .ok_or(XRefError::Unknown)?;
                let metadata = trailer_dict
                    .get::<Dict<'_>>(INFO)
                    .map(|d| parse_metadata(&d))
                    .unwrap_or_default();
                let pages_ref = root.get_ref(PAGES).ok_or(XRefError::Unknown)?;
                let has_ocgs = root.get::<Dict<'_>>(OCPROPERTIES).is_some();

                if let Some(decryptor) = &mut decryptor
                    && let Some(metadata_ref) = root.get_ref(METADATA)
                {
                    decryptor.set_metadata_id(metadata_ref.into());
                }

                let version = root
                    .get::<Name<'_>>(VERSION)
                    .and_then(|v| PdfVersion::from_bytes(v.deref()));

                let td = TrailerData {
                    pages_ref: pages_ref.into(),
                    root_ref: root_ref.into(),
                    version,
                };

                (td, has_ocgs, metadata)
            }
            XRefInput::RootRef(root_ref) => {
                let root = xref.get::<Dict<'_>>(root_ref).ok_or(XRefError::Unknown)?;
                let pages_ref = root.get_ref(PAGES).ok_or(XRefError::Unknown)?;
                let has_ocgs = root.get::<Dict<'_>>(OCPROPERTIES).is_some();

                let td = TrailerData {
                    pages_ref: pages_ref.into(),
                    root_ref,
                    version: None,
                };

                (td, has_ocgs, Metadata::default())
            }
        };

        match &mut xref.0 {
            Inner::Dummy => unreachable!(),
            Inner::Some(r) => {
                let mutable = Arc::get_mut(r).unwrap();
                mutable.trailer_data = trailer_data;
                mutable.decryptor = decryptor.map(Arc::new);
                mutable.has_ocgs = has_ocgs;
                mutable.metadata = Arc::new(metadata);
            }
        }

        Ok(xref)
    }

    /// Whether this cross-reference table is an incremental overlay over a base
    /// PDF whose appended bytes are stored separately from [`Pdf::data`](crate::Pdf::data).
    pub fn is_overlay(&self) -> bool {
        matches!(&self.0, Inner::Some(r) if r.overlay.is_some())
    }

    pub(crate) fn full_bytes_len(&self) -> usize {
        match &self.0 {
            Inner::Dummy => 0,
            Inner::Some(r) => match &r.overlay {
                Some(ov) => ov.offset.saturating_add(ov.data.get().as_ref().len()),
                None => r.data.get().as_ref().len(),
            },
        }
    }

    pub(crate) fn combined_bytes(&self) -> Option<Vec<u8>> {
        let Inner::Some(r) = &self.0 else {
            return None;
        };
        let ov = r.overlay.as_ref()?;
        Some(combined_overlay_bytes(r.data.get().as_ref(), ov))
    }

    pub(crate) fn with_update(base: &Self, update: PdfData, offset: usize) -> Option<Self> {
        let Inner::Some(base_repr) = &base.0 else {
            return None;
        };
        if base_repr.overlay.is_some() {
            return None;
        }
        let base_last_xref_pos = base_repr.last_xref_pos?;
        let new_depth = base_repr.xref_depth?.checked_add(1)?;
        if new_depth > MAX_XREF_CHAIN_DEPTH {
            return None;
        }
        let base_len = base_repr.data.get().as_ref().len();
        if offset < base_len {
            return None;
        }
        if base_repr.map.repaired || base_repr.repaired.get().is_some() {
            return None;
        }

        let update_bytes = update.as_ref();
        let xref_pos = find_last_xref_pos(update_bytes)?;
        let local_xref_pos = xref_pos.checked_sub(offset)?;
        if local_xref_pos >= update_bytes.len() {
            return None;
        }

        let mut reader = Reader::new(update_bytes);
        reader.jump(local_xref_pos);
        reader.skip_white_spaces_and_comments();

        let mut delta_map = FxHashMap::default();
        let (trailer_bytes, prev_pos) = if reader
            .clone()
            .read_without_context::<ObjectIdentifier>()
            .is_some()
        {
            parse_incremental_xref_stream(&mut reader, &mut delta_map, offset, update_bytes)?
        } else {
            parse_incremental_xref_table(&mut reader, &mut delta_map, offset, update_bytes)?
        };

        if prev_pos != base_last_xref_pos {
            return None;
        }

        let old_trailer = base.trailer()?;
        let new_trailer =
            Reader::new(trailer_bytes).read_with_context::<Dict<'_>>(&ReaderContext::dummy())?;
        for key in [ROOT, INFO, ENCRYPT, ID] {
            if !same_raw_entry(&old_trailer, &new_trailer, key) {
                return None;
            }
        }

        let protected = [
            Some(base_repr.trailer_data.root_ref.obj_number),
            Some(base_repr.trailer_data.pages_ref.obj_number),
            old_trailer.get_ref(INFO).map(|r| r.obj_number),
            old_trailer.get_ref(ENCRYPT).map(|r| r.obj_number),
        ];
        if delta_map.keys().any(|id| {
            protected.contains(&Some(id.obj_number)) || base_repr.map.is_obj_stream(id.obj_number)
        }) {
            return None;
        }

        let start = (trailer_bytes.as_ptr() as usize).wrapping_sub(update_bytes.as_ptr() as usize);
        let end = start.wrapping_add(trailer_bytes.len());
        if end > update_bytes.len() || start > end {
            return None;
        }

        let overlay = Arc::new(OverlayRepr {
            data: Arc::new(Data::new(update)),
            offset,
            xref_map: delta_map,
            trailer: start..end,
        });

        Some(Self(Inner::Some(Arc::new(SomeRepr {
            data: base_repr.data.clone(),
            map: base_repr.map.clone(),
            repaired: OnceLock::new(),
            metadata: base_repr.metadata.clone(),
            decryptor: base_repr.decryptor.clone(),
            has_ocgs: base_repr.has_ocgs,
            password: base_repr.password.clone(),
            trailer_data: base_repr.trailer_data,
            trailer: None,
            last_xref_pos: Some(xref_pos),
            xref_depth: Some(new_depth),
            overlay: Some(overlay),
        }))))
    }

    pub(crate) fn overlay_info(
        &self,
    ) -> Option<(
        &XrefMap,
        impl Fn(ObjectIdentifier) -> bool + '_,
        Option<u32>,
    )> {
        let Inner::Some(r) = &self.0 else {
            return None;
        };
        let ov = r.overlay.as_ref()?;
        let base_map = &r.map;
        Some((
            &ov.xref_map,
            move |id| base_map.xref_map.contains_key(&id),
            base_map.highest_obj_num,
        ))
    }

    /// When `self` is an unrepaired incremental overlay sharing `base`'s
    /// cross-reference table, return the set of `base` object identifiers that
    /// were rewritten into the update (`offset >= base_len`), in time
    /// proportional to the update rather than the whole file.
    pub fn overlay_rewritten_base_objects(
        &self,
        base: &Self,
        base_len: usize,
    ) -> Option<BTreeSet<ObjectIdentifier>> {
        let (Inner::Some(sr), Inner::Some(br)) = (&self.0, &base.0) else {
            return None;
        };
        let ov = sr.overlay.as_ref()?;
        if !Arc::ptr_eq(&sr.map, &br.map) || self.is_repaired() || base.is_repaired() {
            return None;
        }
        if ov.offset < base_len {
            return None;
        }
        let base_map = &br.map;
        if base_map.max_offset >= base_len {
            return None;
        }
        let mut rewritten = BTreeSet::new();
        for id in ov.xref_map.keys() {
            if base_map.is_obj_stream(id.obj_number) {
                // Rewriting an object stream takes every object in it along: fall back.
                return None;
            }
            if base_map.xref_map.contains_key(id) {
                rewritten.insert(*id);
            } else if base_map
                .highest_obj_num
                .is_some_and(|max| id.obj_number <= max)
            {
                // Possible cross-generation override or hole fill: fall back to full scan.
                return None;
            }
        }
        Some(rewritten)
    }

    pub(crate) fn dummy() -> &'static Self {
        &DUMMY_XREF
    }

    pub(crate) fn len(&self) -> usize {
        match &self.0 {
            Inner::Dummy => 0,
            Inner::Some(r) => {
                if let Some(rep) = r.repaired.get() {
                    return rep.map.xref_map.len();
                }
                match &r.overlay {
                    None => r.map.xref_map.len(),
                    Some(ov) => {
                        let extra = ov
                            .xref_map
                            .keys()
                            .filter(|k| !r.map.xref_map.contains_key(k))
                            .count();
                        r.map.xref_map.len() + extra
                    }
                }
            }
        }
    }

    pub(crate) fn trailer_data(&self) -> &TrailerData {
        match &self.0 {
            Inner::Dummy => unreachable!(),
            Inner::Some(r) => &r.trailer_data,
        }
    }

    pub(crate) fn metadata(&self) -> &Metadata {
        match &self.0 {
            Inner::Dummy => unreachable!(),
            Inner::Some(r) => &r.metadata,
        }
    }

    /// Return the object ID of the root dictionary.
    pub fn root_id(&self) -> ObjectIdentifier {
        self.trailer_data().root_ref
    }

    /// Whether the cross-reference data had to be rebuilt by scanning the
    /// file, because the file's own was missing or broken.
    pub fn is_repaired(&self) -> bool {
        match &self.0 {
            Inner::Dummy => false,
            Inner::Some(r) => r.map.repaired || r.repaired.get().is_some(),
        }
    }

    /// The newest trailer dictionary, or `None` when the cross-reference
    /// data was rebuilt without one.
    pub fn trailer(&self) -> Option<Dict<'_>> {
        let Inner::Some(r) = &self.0 else {
            return None;
        };
        let data = if let Some(ov) = &r.overlay {
            ov.data.get().as_ref().get(ov.trailer.clone())?
        } else {
            r.data.get().as_ref().get(r.trailer.clone()?)?
        };
        Reader::new(data).read_with_context::<Dict<'_>>(&ReaderContext::new(self, false))
    }

    /// Where each object the cross-reference data indexes is stored.
    pub fn locations(&self) -> Vec<(ObjectIdentifier, ObjectLocation)> {
        match &self.0 {
            Inner::Dummy => Vec::new(),
            Inner::Some(r) => {
                let to_loc = |(id, entry): (&ObjectIdentifier, &EntryType)| {
                    let location = match *entry {
                        EntryType::Normal(offset) => ObjectLocation::Offset(offset),
                        EntryType::ObjStream(stream, index) => {
                            ObjectLocation::InStream { stream, index }
                        }
                    };
                    (*id, location)
                };
                if let Some(rep) = r.repaired.get() {
                    return rep.map.xref_map.iter().map(to_loc).collect();
                }
                match &r.overlay {
                    None => r.map.xref_map.iter().map(to_loc).collect(),
                    Some(ov) => {
                        let mut out = Vec::with_capacity(r.map.xref_map.len() + ov.xref_map.len());
                        out.extend(
                            r.map
                                .xref_map
                                .iter()
                                .filter(|(id, _)| !ov.xref_map.contains_key(id))
                                .map(to_loc),
                        );
                        out.extend(ov.xref_map.iter().map(to_loc));
                        out
                    }
                }
            }
        }
    }

    /// The highest object number the cross-reference data indexes.
    pub fn highest_object_number(&self) -> Option<u32> {
        match &self.0 {
            Inner::Dummy => None,
            Inner::Some(r) => {
                if let Some(rep) = r.repaired.get() {
                    return rep.map.highest_obj_num;
                }
                let base_max = r.map.highest_obj_num;
                match &r.overlay {
                    None => base_max,
                    Some(ov) => {
                        let ov_max = ov.xref_map.keys().map(|id| id.obj_number).max();
                        match (base_max, ov_max) {
                            (Some(a), Some(b)) => Some(a.max(b)),
                            (a, b) => a.or(b),
                        }
                    }
                }
            }
        }
    }

    /// Whether the PDF has optional content groups.
    pub fn has_optional_content_groups(&self) -> bool {
        match &self.0 {
            Inner::Dummy => false,
            Inner::Some(r) => r.has_ocgs,
        }
    }

    pub(crate) fn objects(&self) -> impl IntoIterator<Item = Object<'_>> + '_ {
        match &self.0 {
            Inner::Dummy => unimplemented!(),
            Inner::Some(r) => {
                let (base_map, ov_map) = match r.repaired.get() {
                    Some(rep) => (&rep.map, None),
                    None => (&*r.map, r.overlay.as_ref().map(|ov| &ov.xref_map)),
                };
                let mut elements = base_map
                    .xref_map
                    .iter()
                    .filter(|(id, _)| ov_map.is_none_or(|m| !m.contains_key(id)))
                    .map(|(id, e)| {
                        let offset = match e {
                            EntryType::Normal(o) => (*o, 0),
                            EntryType::ObjStream(id, index) => {
                                if let Some(EntryType::Normal(offset)) =
                                    base_map.xref_map.get(&ObjectIdentifier::new(*id, 0))
                                {
                                    (*offset, *index)
                                } else {
                                    (usize::MAX, 0)
                                }
                            }
                        };

                        (*id, offset)
                    })
                    .collect::<Vec<_>>();

                if let Some(m) = ov_map {
                    elements.extend(m.iter().map(|(id, e)| {
                        let offset = match e {
                            EntryType::Normal(o) => (*o, 0),
                            EntryType::ObjStream(_, index) => (usize::MAX, *index),
                        };
                        (*id, offset)
                    }));
                }

                elements.sort_by_key(|e1| e1.1);

                let mut iter = elements.into_iter();

                iter::from_fn(move || {
                    for next in iter.by_ref() {
                        if let Some(obj) = self.get_with(next.0, &ReaderContext::new(self, false)) {
                            return Some(obj);
                        } else {
                            continue;
                        }
                    }

                    None
                })
            }
        }
    }

    pub(crate) fn repair(&self) {
        let Inner::Some(r) = &self.0 else {
            unreachable!();
        };

        if r.map.repaired {
            return;
        }

        let _ = r.repaired.get_or_init(|| {
            let full_data: PdfData = match &r.overlay {
                Some(ov) => combined_overlay_bytes(r.data.get().as_ref(), ov).into(),
                None => r.data.get().clone(),
            };
            let (xref_map, _) = fallback_xref_map(&full_data, &r.password);
            RepairedState {
                data: Arc::new(Data::new(full_data)),
                map: MapRepr::new(xref_map, true),
            }
        });
    }

    pub(crate) fn encryption(&self) -> Option<crate::crypto::Encryption> {
        match &self.0 {
            Inner::Dummy => None,
            Inner::Some(r) => r.decryptor.clone().map(crate::crypto::Encryption),
        }
    }

    #[inline]
    pub(crate) fn needs_decryption(&self, ctx: &ReaderContext<'_>) -> bool {
        match &self.0 {
            Inner::Dummy => false,
            Inner::Some(r) => {
                r.decryptor.is_some() && !ctx.in_content_stream() && !ctx.in_object_stream()
            }
        }
    }

    #[inline]
    pub(crate) fn decrypt(
        &self,
        id: ObjectIdentifier,
        data: &[u8],
        target: DecryptionTarget<'_>,
    ) -> Option<Vec<u8>> {
        match &self.0 {
            Inner::Dummy => Some(data.to_vec()),
            Inner::Some(r) => match &r.decryptor {
                Some(decryptor) => decryptor.decrypt(id, data, target),
                None => Some(data.to_vec()),
            },
        }
    }

    /// Return the object with the given identifier.
    #[allow(private_bounds)]
    pub fn get<'a, T>(&'a self, id: ObjectIdentifier) -> Option<T>
    where
        T: ObjectLike<'a>,
    {
        let ctx = ReaderContext::new(self, false);
        self.get_with(id, &ctx)
    }

    /// Return the object with the given identifier, or `None` where the
    /// cross-reference data doesn't lead to it, without rebuilding that data
    /// the way [`XRef::get`] does then.
    #[allow(private_bounds)]
    pub fn get_unrepaired<'a, T>(&'a self, id: ObjectIdentifier) -> Option<T>
    where
        T: ObjectLike<'a>,
    {
        self.get_inner(id, &ReaderContext::new(self, false), false)
    }

    #[allow(private_bounds)]
    pub(crate) fn get_with<'a, T>(
        &'a self,
        id: ObjectIdentifier,
        ctx: &ReaderContext<'a>,
    ) -> Option<T>
    where
        T: ObjectLike<'a>,
    {
        self.get_inner(id, ctx, true)
    }

    fn get_inner<'a, T>(
        &'a self,
        id: ObjectIdentifier,
        ctx: &ReaderContext<'a>,
        may_repair: bool,
    ) -> Option<T>
    where
        T: ObjectLike<'a>,
    {
        let Inner::Some(repr) = &self.0 else {
            return None;
        };

        let caller_ctx = ctx;
        let mut ctx = ctx.clone();
        ctx.set_obj_number(id);
        ctx.set_in_content_stream(false);

        let (data, map, was_repaired) = if let Some(rep) = repr.repaired.get() {
            (&rep.data, &rep.map, true)
        } else {
            if let Some(ov) = &repr.overlay
                && let Some(&EntryType::Normal(virtual_offset)) = ov.xref_map.get(&id)
            {
                let local_offset = virtual_offset.checked_sub(ov.offset)?;
                let mut r = Reader::new(ov.data.get().as_ref());
                ctx.set_in_object_stream(false);
                r.jump(local_offset);

                if let Some(object) = r.read_with_context::<IndirectObject<T>>(&ctx) {
                    if object.id() == &id {
                        return Some(object.get());
                    }
                } else if r.skip::<IndirectObject<Object<'_>>>(false).is_some() {
                    return None;
                }

                return self.repair_and_get(id, caller_ctx, !may_repair);
            }

            (&repr.data, &*repr.map, repr.map.repaired)
        };

        let entry = *map.xref_map.get(&id)?;
        let mut r = Reader::new(data.get().as_ref());

        match entry {
            EntryType::Normal(offset) => {
                ctx.set_in_object_stream(false);
                r.jump(offset);

                if let Some(object) = r.read_with_context::<IndirectObject<T>>(&ctx) {
                    if object.id() == &id {
                        return Some(object.get());
                    }
                } else {
                    // A valid object of another type needs no repair.
                    if r.skip::<IndirectObject<Object<'_>>>(false).is_some() {
                        return None;
                    }
                };

                self.repair_and_get(id, caller_ctx, was_repaired || !may_repair)
            }
            EntryType::ObjStream(obj_stram_gen_num, index) => {
                let obj_stream_id = ObjectIdentifier::new(obj_stram_gen_num, 0);

                if obj_stream_id == id || ctx.parent_chain_contains(&id) {
                    return None;
                }

                if !matches!(map.xref_map.get(&obj_stream_id), Some(EntryType::Normal(_))) {
                    return None;
                }

                ctx.parent_chain_push(id);

                let object_stream = data.object_stream(obj_stream_id, &ctx)?;

                if object_stream.obj_number(index) == Some(id.obj_number) {
                    return object_stream.get(index, &ctx);
                }

                self.repair_and_get(id, caller_ctx, was_repaired || !may_repair)
            }
        }
    }

    fn repair_and_get<'a, T>(
        &'a self,
        id: ObjectIdentifier,
        ctx: &ReaderContext<'a>,
        was_repaired: bool,
    ) -> Option<T>
    where
        T: ObjectLike<'a>,
    {
        if was_repaired {
            None
        } else {
            self.repair();

            self.get_with::<T>(id, ctx)
        }
    }
}

#[derive(Debug, Copy, Clone)]
pub(crate) enum XRefInput<'a> {
    TrailerDictData(&'a [u8]),
    RootRef(ObjectIdentifier),
}

pub(crate) fn find_last_xref_pos(data: &[u8]) -> Option<usize> {
    let needle = b"startxref";
    let pos = findr_needle(data, needle)?;
    let mut finder = Reader::new(data);
    finder.jump(pos);
    finder.forward_tag(needle)?;
    finder.skip_white_spaces_and_comments();
    finder.read_without_context::<usize>()
}

/// Where an object is stored, by the cross-reference data.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ObjectLocation {
    /// At a byte offset of the file.
    Offset(usize),
    /// In an object stream.
    InStream {
        /// The object number of the object stream.
        stream: u32,
        /// The object's index in it.
        index: u32,
    },
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum EntryType {
    Normal(usize),
    ObjStream(u32, u32),
}

pub(crate) type XrefMap = FxHashMap<ObjectIdentifier, EntryType>;

#[derive(Debug)]
struct MapRepr {
    xref_map: XrefMap,
    repaired: bool,
    highest_obj_num: Option<u32>,
    max_offset: usize,
    /// Sorted, deduplicated object numbers of object streams referenced by
    /// `EntryType::ObjStream` entries in `xref_map`.
    obj_streams: Box<[u32]>,
}

impl MapRepr {
    fn new(xref_map: XrefMap, repaired: bool) -> Self {
        let mut highest_obj_num = None;
        let mut max_offset = 0;
        let mut obj_streams = Vec::new();
        for (id, entry) in &xref_map {
            highest_obj_num =
                Some(highest_obj_num.map_or(id.obj_number, |m: u32| m.max(id.obj_number)));
            match *entry {
                EntryType::Normal(off) => max_offset = max_offset.max(off),
                EntryType::ObjStream(stream, _) => obj_streams.push(stream),
            }
        }
        obj_streams.sort_unstable();
        obj_streams.dedup();
        Self {
            xref_map,
            repaired,
            highest_obj_num,
            max_offset,
            obj_streams: obj_streams.into_boxed_slice(),
        }
    }

    fn is_obj_stream(&self, obj_num: u32) -> bool {
        self.obj_streams.binary_search(&obj_num).is_ok()
    }
}

#[derive(Debug)]
struct RepairedState {
    data: Arc<Data>,
    map: MapRepr,
}

#[derive(Debug)]
struct OverlayRepr {
    data: Arc<Data>,
    offset: usize,
    xref_map: XrefMap,
    trailer: Range<usize>,
}

fn combined_overlay_bytes(base_bytes: &[u8], ov: &OverlayRepr) -> Vec<u8> {
    let update_bytes = ov.data.get().as_ref();
    let mut combined = Vec::with_capacity(ov.offset.saturating_add(update_bytes.len()));
    combined.extend_from_slice(base_bytes);
    combined.resize(ov.offset, b' ');
    combined.extend_from_slice(update_bytes);
    combined
}

#[derive(Debug, Copy, Clone)]
pub(crate) struct TrailerData {
    pub(crate) pages_ref: ObjectIdentifier,
    pub(crate) root_ref: ObjectIdentifier,
    pub(crate) version: Option<PdfVersion>,
}

impl TrailerData {
    pub(crate) fn dummy() -> Self {
        Self {
            pages_ref: ObjectIdentifier::new(0, 0),
            root_ref: ObjectIdentifier::new(0, 0),
            version: None,
        }
    }
}

#[derive(Debug)]
struct SomeRepr {
    data: Arc<Data>,
    map: Arc<MapRepr>,
    repaired: OnceLock<RepairedState>,
    metadata: Arc<Metadata>,
    decryptor: Option<Arc<Decryptor>>,
    has_ocgs: bool,
    password: Secret,
    trailer_data: TrailerData,
    /// Where the newest trailer dictionary sits in the data.
    trailer: Option<Range<usize>>,
    /// Virtual offset of the newest xref section, when opened from valid xref data.
    last_xref_pos: Option<usize>,
    /// Number of cross-reference sections in the `/Prev` / `/XRefStm` chain.
    xref_depth: Option<usize>,
    /// Incremental revision layered on top of `data` and `map`.
    overlay: Option<Arc<OverlayRepr>>,
}

#[derive(Debug, Clone)]
enum Inner {
    Dummy,
    Some(Arc<SomeRepr>),
}

#[derive(Debug)]
struct XRefEntry {
    offset: usize,
    gen_number: i32,
    used: bool,
}

impl XRefEntry {
    pub(crate) fn read(data: &[u8]) -> Option<Self> {
        #[inline(always)]
        fn parse_u32(data: &[u8]) -> Option<u32> {
            let mut accum = 0_u32;

            for byte in data {
                accum = accum.checked_mul(10)?;

                match *byte {
                    b'0'..=b'9' => accum = accum.checked_add((*byte - b'0') as u32)?,
                    _ => return None,
                }
            }

            Some(accum)
        }

        let offset = parse_u32(&data[0..10])? as usize;
        let gen_number = i32::try_from(parse_u32(&data[11..16])?).ok()?;

        let used = data[17] == b'n';

        Some(Self {
            offset,
            gen_number,
            used,
        })
    }
}

fn populate_xref_impl<'a>(
    data: &'a [u8],
    pos: usize,
    xref_map: &mut XrefMap,
) -> Option<(&'a [u8], usize)> {
    let mut visited = BTreeSet::new();
    let trailer = populate_xref_impl_inner(data, pos, xref_map, &mut visited)?;
    Some((trailer, visited.len()))
}

const MAX_XREF_CHAIN_DEPTH: usize = 256;

fn populate_xref_impl_inner<'a>(
    data: &'a [u8],
    pos: usize,
    xref_map: &mut XrefMap,
    visited: &mut BTreeSet<usize>,
) -> Option<&'a [u8]> {
    if !visited.insert(pos) {
        return None;
    }

    if visited.len() > MAX_XREF_CHAIN_DEPTH {
        return None;
    }

    let mut reader = Reader::new(data);
    reader.jump(pos);
    // In case the position points to before the object number of a xref stream.
    reader.skip_white_spaces_and_comments();

    let mut r2 = reader.clone();
    if reader
        .clone()
        .read_without_context::<ObjectIdentifier>()
        .is_some()
    {
        populate_from_xref_stream(data, &mut r2, xref_map, visited)
    } else {
        populate_from_xref_table(data, &mut r2, xref_map, visited)
    }
}

pub(super) struct SubsectionHeader {
    pub(super) start: u32,
    pub(super) num_entries: u32,
}

impl Readable<'_> for SubsectionHeader {
    fn read(r: &mut Reader<'_>, _: &ReaderContext<'_>) -> Option<Self> {
        r.skip_white_spaces();
        let start = r.read_without_context::<u32>()?;
        r.skip_white_spaces();
        let num_entries = r.read_without_context::<u32>()?;
        r.skip_white_spaces();

        Some(Self { start, num_entries })
    }
}

fn populate_from_xref_table<'a>(
    data: &'a [u8],
    reader: &mut Reader<'a>,
    insert_map: &mut XrefMap,
    visited: &mut BTreeSet<usize>,
) -> Option<&'a [u8]> {
    let trailer = {
        let mut reader = reader.clone();
        read_xref_table_trailer(&mut reader, &ReaderContext::dummy())?
    };

    reader.skip_white_spaces();
    reader.forward_tag(b"xref")?;
    reader.skip_white_spaces();

    let mut max_obj = 0;

    if let Some(prev) = trailer.get::<usize>(PREV) {
        populate_xref_impl_inner(data, prev, insert_map, visited)?;
    }

    // In hybrid files, `XRefStm` entries override `Prev` ones.
    if let Some(xref_stm) = trailer.get::<usize>(XREF_STM) {
        populate_xref_impl_inner(data, xref_stm, insert_map, visited)?;
    }

    while let Some(header) = reader.read_without_context::<SubsectionHeader>() {
        reader.skip_white_spaces();

        let start = header.start;
        let end = start.checked_add(header.num_entries)?;

        for obj_number in start..end {
            max_obj = max(max_obj, obj_number);
            let bytes = reader.read_bytes(XREF_ENTRY_LEN)?;
            let entry = XRefEntry::read(bytes)?;

            // Entries beyond `Size` are not ignored.
            if entry.used {
                insert_map.insert(
                    ObjectIdentifier::new(obj_number, entry.gen_number),
                    EntryType::Normal(entry.offset),
                );
            } else if entry.gen_number > 0 {
                let id = ObjectIdentifier::new(obj_number, entry.gen_number - 1);
                // Hybrid files list objects of the `XRefStm` as free here.
                if matches!(insert_map.get(&id), Some(EntryType::Normal(_))) {
                    insert_map.remove(&id);
                }
            }
        }
    }

    Some(trailer.data())
}

fn populate_from_xref_stream<'a>(
    data: &'a [u8],
    reader: &mut Reader<'a>,
    insert_map: &mut XrefMap,
    visited: &mut BTreeSet<usize>,
) -> Option<&'a [u8]> {
    let stream = reader
        .read_with_context::<IndirectObject<Stream<'_>>>(&ReaderContext::dummy())?
        .get();

    if let Some(prev) = stream.dict().get::<usize>(PREV) {
        let _ = populate_xref_impl_inner(data, prev, insert_map, visited)?;
    }

    let size = stream.dict().get::<u32>(SIZE)?;

    let [f1_len, f2_len, f3_len] = stream.dict().get::<[u8; 3]>(W)?;

    if f2_len == 0 || f2_len > size_of::<u64>() as u8 {
        return None;
    }

    let xref_data = stream.decoded_data().ok()?;
    let mut xref_reader = Reader::new(xref_data.as_ref());

    if let Some(arr) = stream.dict().get::<Array<'_>>(INDEX) {
        let iter = arr.iter::<(u32, u32)>();

        for (start, num_elements) in iter {
            xref_stream_subsection(
                &mut xref_reader,
                start,
                num_elements,
                f1_len,
                f2_len,
                f3_len,
                insert_map,
            )?;
        }
    } else {
        xref_stream_subsection(
            &mut xref_reader,
            0,
            size,
            f1_len,
            f2_len,
            f3_len,
            insert_map,
        )?;
    }

    Some(stream.dict().data())
}

fn xref_stream_num(data: &[u8]) -> Option<u32> {
    Some(match data.len() {
        0 => return None,
        1 => u8::from_be(data[0]) as u32,
        2 => u16::from_be_bytes(data[0..2].try_into().ok()?) as u32,
        3 => u32::from_be_bytes([0, data[0], data[1], data[2]]),
        4 => u32::from_be_bytes(data[0..4].try_into().ok()?),
        8 => {
            if let Ok(num) = u32::try_from(u64::from_be_bytes(data[0..8].try_into().ok()?)) {
                return Some(num);
            } else {
                return None;
            }
        }
        _n => {
            return None;
        }
    })
}

fn xref_stream_subsection<'a>(
    xref_reader: &mut Reader<'a>,
    start: u32,
    num_elements: u32,
    f1_len: u8,
    f2_len: u8,
    f3_len: u8,
    insert_map: &mut XrefMap,
) -> Option<()> {
    for i in 0..num_elements {
        let f_type = if f1_len == 0 {
            1
        } else {
            xref_stream_num(xref_reader.read_bytes(f1_len as usize)?)?
        };

        let obj_number = start.checked_add(i)?;

        match f_type {
            0 => {
                xref_reader.skip_bytes(f2_len as usize)?;
                let next_gen = if f3_len > 0 {
                    xref_stream_num(xref_reader.read_bytes(f3_len as usize)?)?
                } else {
                    0
                };

                if let Some(gen_number) = next_gen.checked_sub(1) {
                    insert_map.remove(&ObjectIdentifier::new(obj_number, gen_number as i32));
                }
            }
            1 => {
                let offset = if f2_len > 0 {
                    let data = xref_reader.read_bytes(f2_len as usize)?;
                    xref_stream_num(data)?
                } else {
                    0
                };

                let gen_number = if f3_len > 0 {
                    let data = xref_reader.read_bytes(f3_len as usize)?;
                    xref_stream_num(data)?
                } else {
                    0
                };

                insert_map.insert(
                    ObjectIdentifier::new(obj_number, gen_number as i32),
                    EntryType::Normal(offset as usize),
                );
            }
            2 => {
                let obj_stream_number = {
                    let data = xref_reader.read_bytes(f2_len as usize)?;
                    xref_stream_num(data)?
                };
                let gen_number = 0;
                let index = if f3_len > 0 {
                    let data = xref_reader.read_bytes(f3_len as usize)?;
                    xref_stream_num(data)?
                } else {
                    0
                };

                insert_map.insert(
                    ObjectIdentifier::new(obj_number, gen_number),
                    EntryType::ObjStream(obj_stream_number, index),
                );
            }
            _ => {
                return None;
            }
        }
    }

    Some(())
}

fn read_xref_table_trailer<'a>(
    reader: &mut Reader<'a>,
    ctx: &ReaderContext<'a>,
) -> Option<Dict<'a>> {
    reader.skip_white_spaces();
    reader.forward_tag(b"xref")?;
    reader.skip_white_spaces();

    while let Some(header) = reader.read_without_context::<SubsectionHeader>() {
        let len = XREF_ENTRY_LEN.checked_mul(header.num_entries as usize)?;
        reader.jump(reader.offset().checked_add(len)?);
    }

    reader.skip_white_spaces();
    reader.forward_tag(b"trailer")?;
    reader.skip_white_spaces();

    reader.read_with_context::<Dict<'_>>(ctx)
}

fn get_decryptor(
    trailer_dict: &Dict<'_>,
    password: &Secret,
) -> Result<Option<Decryptor>, XRefError> {
    let Some(encryption_dict) = trailer_dict.get::<Dict<'_>>(ENCRYPT) else {
        return Ok(None);
    };

    let id = trailer_dict
        .get::<Array<'_>>(ID)
        .and_then(|a| a.flex_iter().next::<object::String<'_>>())
        .map(|id| id.to_vec())
        .unwrap_or_default();

    Decryptor::new(&encryption_dict, &id, password)
        .map(Some)
        .map_err(XRefError::Encryption)
}

pub(crate) struct ObjectStream {
    data: Vec<u8>,
    members: Vec<(u32, Option<Range<usize>>)>,
}

impl ObjectStream {
    pub(crate) fn new(stream: &Stream<'_>) -> Option<Self> {
        let data = stream.decoded_data().ok()?.into_owned();
        let members = Self::read_members(stream, &data).unwrap_or_default();

        Some(Self { data, members })
    }

    fn read_members(stream: &Stream<'_>, data: &[u8]) -> Option<Vec<(u32, Option<Range<usize>>)>> {
        let num_objects = stream.dict().get::<usize>(N)?;
        let first_offset = stream.dict().get::<usize>(FIRST)?;

        let mut r = Reader::new(data.get(..first_offset)?);
        let mut members = vec![];
        let mut last_start = None;

        for _ in 0..num_objects {
            r.skip_white_spaces_and_comments();
            let obj_num = r.read_without_context::<u32>()?;
            r.skip_white_spaces_and_comments();
            let relative_offset = r.read_without_context::<usize>()?;

            // Offsets must strictly increase, or members could overlap.
            let start = first_offset
                .checked_add(relative_offset)
                .filter(|&start| start < data.len() && last_start.is_none_or(|last| start > last));
            last_start = start.or(last_start);
            members.push((obj_num, start.map(|start| start..data.len())));
        }

        let mut end = data.len();
        for (_, member) in members.iter_mut().rev() {
            if let Some(range) = member.take() {
                let mut r = Reader::new(&data[range.start..end]);
                r.skip_white_spaces_and_comments();
                if !r.at_end() {
                    *member = Some(range.start + r.offset()..end);
                }
                end = range.start;
            }
        }

        Some(members)
    }

    fn obj_number(&self, index: u32) -> Option<u32> {
        Some(self.members.get(index as usize)?.0)
    }

    fn get<'a, T>(&'a self, index: u32, ctx: &ReaderContext<'a>) -> Option<T>
    where
        T: ObjectLike<'a>,
    {
        let range = self.members.get(index as usize)?.1.clone()?;
        let mut r = Reader::new(&self.data[range]);

        let mut ctx = ctx.clone();
        ctx.set_in_object_stream(true);

        r.read_with_context::<T>(&ctx)
    }
}

fn parse_incremental_xref_table<'a>(
    reader: &mut Reader<'a>,
    delta_map: &mut XrefMap,
    offset: usize,
    update_bytes: &'a [u8],
) -> Option<(&'a [u8], usize)> {
    let trailer = {
        let mut trailer_reader = reader.clone();
        read_xref_table_trailer(&mut trailer_reader, &ReaderContext::dummy())?
    };

    if trailer.contains_key(XREF_STM) {
        return None;
    }

    let prev = trailer.get::<usize>(PREV)?;

    reader.skip_white_spaces();
    reader.forward_tag(b"xref")?;
    reader.skip_white_spaces();

    while let Some(header) = reader.read_without_context::<SubsectionHeader>() {
        reader.skip_white_spaces();
        let start = header.start;
        let end = start.checked_add(header.num_entries)?;

        for obj_number in start..end {
            let bytes = reader.read_bytes(XREF_ENTRY_LEN)?;
            let entry = XRefEntry::read(bytes)?;

            if !entry.used {
                // Any non-zero free entry may delete an older object: fall back to full open.
                if obj_number != 0 {
                    return None;
                }
                continue;
            }

            let local_off = entry.offset.checked_sub(offset)?;
            if local_off >= update_bytes.len() {
                return None;
            }
            let id = ObjectIdentifier::new(obj_number, entry.gen_number);
            let mut probe = Reader::new(&update_bytes[local_off..]);
            if probe.read_without_context::<ObjectIdentifier>() != Some(id) {
                return None;
            }
            delta_map.insert(id, EntryType::Normal(entry.offset));
        }
    }

    Some((trailer.data(), prev))
}

fn parse_incremental_xref_stream<'a>(
    reader: &mut Reader<'a>,
    delta_map: &mut XrefMap,
    offset: usize,
    update_bytes: &'a [u8],
) -> Option<(&'a [u8], usize)> {
    let stream = reader
        .read_with_context::<IndirectObject<Stream<'_>>>(&ReaderContext::dummy())?
        .get();

    if stream.dict().contains_key(XREF_STM) {
        return None;
    }

    let prev = stream.dict().get::<usize>(PREV)?;
    let size = stream.dict().get::<u32>(SIZE)?;
    let [f1_len, f2_len, f3_len] = stream.dict().get::<[u8; 3]>(W)?;

    if f2_len == 0 || f2_len > size_of::<u64>() as u8 {
        return None;
    }

    let xref_data = stream.decoded_data().ok()?;
    let mut xref_reader = Reader::new(xref_data.as_ref());

    let mut parse_subsection = |start: u32, num_elements: u32| -> Option<()> {
        for i in 0..num_elements {
            let f_type = if f1_len == 0 {
                1
            } else {
                xref_stream_num(xref_reader.read_bytes(f1_len as usize)?)?
            };

            let obj_number = start.checked_add(i)?;
            match f_type {
                0 => {
                    xref_reader.skip_bytes(f2_len as usize + f3_len as usize)?;
                    // Any non-zero free entry may delete an older object: fall back to full open.
                    if obj_number != 0 {
                        return None;
                    }
                }
                1 => {
                    let entry_offset = if f2_len > 0 {
                        xref_stream_num(xref_reader.read_bytes(f2_len as usize)?)? as usize
                    } else {
                        0
                    };
                    let gen_number = if f3_len > 0 {
                        xref_stream_num(xref_reader.read_bytes(f3_len as usize)?)? as i32
                    } else {
                        0
                    };

                    let local_off = entry_offset.checked_sub(offset)?;
                    if local_off >= update_bytes.len() {
                        return None;
                    }
                    let id = ObjectIdentifier::new(obj_number, gen_number);
                    let mut probe = Reader::new(&update_bytes[local_off..]);
                    if probe.read_without_context::<ObjectIdentifier>() != Some(id) {
                        return None;
                    }
                    delta_map.insert(id, EntryType::Normal(entry_offset));
                }
                _ => return None,
            }
        }
        Some(())
    };

    if let Some(arr) = stream.dict().get::<Array<'_>>(INDEX) {
        for (start, num_elements) in arr.iter::<(u32, u32)>() {
            parse_subsection(start, num_elements)?;
        }
    } else {
        parse_subsection(0, size)?;
    }

    Some((stream.dict().data(), prev))
}

pub(crate) fn same_raw_entry(a: &Dict<'_>, b: &Dict<'_>, key: &[u8]) -> bool {
    match (a.get_raw::<Object<'_>>(key), b.get_raw::<Object<'_>>(key)) {
        (Some(x), Some(y)) => same_raw_value(&x, &y),
        (None, None) => true,
        _ => false,
    }
}

pub(crate) fn same_dict_except(a: &Dict<'_>, b: &Dict<'_>, except: &[u8]) -> bool {
    let entries_a: Vec<(Name<'_>, MaybeRef<Object<'_>>)> =
        a.entries().filter(|(k, _)| k.as_ref() != except).collect();
    let entries_b: Vec<(Name<'_>, MaybeRef<Object<'_>>)> =
        b.entries().filter(|(k, _)| k.as_ref() != except).collect();
    entries_a.len() == entries_b.len()
        && entries_a
            .iter()
            .zip(&entries_b)
            .all(|((ka, va), (kb, vb))| ka == kb && same_raw_value(va, vb))
}

fn same_raw_value(a: &MaybeRef<Object<'_>>, b: &MaybeRef<Object<'_>>) -> bool {
    match (a, b) {
        (MaybeRef::Ref(x), MaybeRef::Ref(y)) => x == y,
        (MaybeRef::NotRef(x), MaybeRef::NotRef(y)) => match (x, y) {
            (Object::Dict(x), Object::Dict(y)) => same_dict_except(x, y, b""),
            (Object::Array(x), Object::Array(y)) => {
                let (x, y): (Vec<_>, Vec<_>) = (x.raw_iter().collect(), y.raw_iter().collect());
                x.len() == y.len() && x.iter().zip(&y).all(|(a, b)| same_raw_value(a, b))
            }
            (Object::Stream(_), _) | (_, Object::Stream(_)) => false,
            (x, y) => x == y,
        },
        _ => false,
    }
}

fn parse_metadata(info_dict: &Dict<'_>) -> Metadata {
    Metadata {
        creation_date: info_dict
            .get::<object::String<'_>>(CREATION_DATE)
            .and_then(|c| DateTime::from_bytes(&c)),
        modification_date: info_dict
            .get::<object::String<'_>>(MOD_DATE)
            .and_then(|c| DateTime::from_bytes(&c)),
        title: info_dict
            .get::<object::String<'_>>(TITLE)
            .map(|t| Box::from(t.as_bytes())),
        author: info_dict
            .get::<object::String<'_>>(AUTHOR)
            .map(|t| Box::from(t.as_bytes())),
        subject: info_dict
            .get::<object::String<'_>>(SUBJECT)
            .map(|t| Box::from(t.as_bytes())),
        keywords: info_dict
            .get::<object::String<'_>>(KEYWORDS)
            .map(|t| Box::from(t.as_bytes())),
        creator: info_dict
            .get::<object::String<'_>>(CREATOR)
            .map(|t| Box::from(t.as_bytes())),
        producer: info_dict
            .get::<object::String<'_>>(PRODUCER)
            .map(|t| Box::from(t.as_bytes())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    fn object_stream(count: usize, header: &str, body: &str) -> ObjectStream {
        let first = header.len();
        let len = first + body.len();
        let data = format!(
            "<< /N {count} /First {first} /Length {len} >> stream\n{header}{body}\nendstream"
        );
        let stream = Reader::new(data.as_bytes())
            .read_indirect::<Stream<'_>>(&ReaderContext::dummy())
            .unwrap();
        ObjectStream::new(&stream).unwrap()
    }

    #[test]
    fn object_stream_header_ends_at_first() {
        let objects = object_stream(2, "1 0 ", "2 4 42");
        assert!(objects.obj_number(1).is_none());
    }

    #[test]
    fn object_stream_member_ends_at_next_start() {
        let objects = object_stream(2, "1 0 2 3 ", "(a 42)");
        let ctx = ReaderContext::dummy();
        assert!(objects.get::<object::String<'_>>(0, &ctx).is_none());
        assert_eq!(objects.get::<u32>(1, &ctx), Some(42));
    }

    #[test]
    fn object_stream_duplicate_and_empty_slots() {
        let objects = object_stream(4, "1 0 2 0 3 2 4 4 ", "11  42");
        let ctx = ReaderContext::dummy();
        assert_eq!(objects.get::<u32>(0, &ctx), Some(11));
        assert!(objects.get::<Object<'_>>(1, &ctx).is_none());
        assert!(objects.get::<Object<'_>>(2, &ctx).is_none());
        assert_eq!(objects.get::<u32>(3, &ctx), Some(42));
    }

    #[test]
    fn circular_prev_chain() {
        let mut pdf = b"%PDF-1.0\n1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_vec();
        let expected_xref_pos = pdf.len();
        pdf.extend_from_slice(
            format!(
                "xref\n\
                 0 1\n\
                 0000000000 65535 f \r\n\
                 trailer\n<< /Size 1 /Root 1 0 R /Prev {expected_xref_pos} >>\n\
                 startxref\n{expected_xref_pos}\n%%EOF"
            )
            .as_bytes(),
        );

        let mut xref_map = FxHashMap::default();
        let xref_pos = find_last_xref_pos(pdf.as_ref()).unwrap();
        let _result = populate_xref_impl(pdf.as_ref(), xref_pos, &mut xref_map);
    }

    #[test]
    fn find_last_xref_uses_last_startxref() {
        let pdf = b"%PDF-1.0\nstartxref\n5\n%%EOF\nstartxref\n42\n%%EOF";
        assert_eq!(find_last_xref_pos(pdf), Some(42));
    }

    #[test]
    fn xref_table_trailer_rejects_overflowing_entry_skip() {
        let data = b"xref\n0 999999999999999999999\ntrailer\n<<>>";
        let mut reader = Reader::new(data);
        assert!(read_xref_table_trailer(&mut reader, &ReaderContext::dummy()).is_none());
    }

    #[test]
    fn xref_stream_subsection_rejects_overflowing_object_number() {
        let data = [1, 0, 1, 0];
        let mut xref_map = FxHashMap::default();
        let result =
            xref_stream_subsection(&mut Reader::new(&data), u32::MAX, 2, 1, 1, 0, &mut xref_map);
        assert!(result.is_none());
        assert!(xref_map.contains_key(&ObjectIdentifier::new(u32::MAX, 0)));
    }
}
