//! Reading the pages of a PDF document.

use crate::content::{TypedIter, UntypedIter};
use crate::object::array::ArrayIter;
use crate::object::dict::keys::*;
use crate::object::{Array, Dict, MaybeRef, Name, Object, Rect, Stream};
use crate::reader::ReaderContext;
use crate::sync::{Arc, FxHashSet, OnceLock};
use crate::transform::Transform;
use crate::util::FloatExt;
use crate::xref::XRef;
use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Deref;

#[derive(Debug, Clone)]
struct PagesContext<'a> {
    media_box: Option<Rect>,
    crop_box: Option<Rect>,
    rotate: Option<i32>,
    resources: Dict<'a>,
}

impl PagesContext<'_> {
    fn new() -> Self {
        Self {
            media_box: None,
            crop_box: None,
            rotate: None,
            resources: Dict::empty(),
        }
    }
}

/// A structure holding the pages of a PDF document.
pub struct Pages<'a> {
    pages: Vec<Page<'a>>,
    xref: &'a XRef,
    brute_force: bool,
}

impl<'a> Pages<'a> {
    pub(crate) fn new(
        pages_dict: &Dict<'a>,
        ctx: &ReaderContext<'a>,
        xref: &'a XRef,
    ) -> Option<Self> {
        let mut pages = vec![];
        let pages_ctx = PagesContext::new();
        resolve_pages(pages_dict, &mut pages, pages_ctx, ctx)?;

        Some(Self {
            pages,
            xref,
            brute_force: false,
        })
    }

    pub(crate) fn new_brute_force(ctx: &ReaderContext<'a>, xref: &'a XRef) -> Option<Self> {
        let mut pages = vec![];

        for object in xref.objects() {
            if let Some(dict) = object.into_dict()
                && let Some(page) = Page::new(&dict, &PagesContext::new(), ctx, true)
            {
                pages.push(page);
            }
        }

        if pages.is_empty() {
            return None;
        }

        Some(Self {
            pages,
            xref,
            brute_force: true,
        })
    }

    /// Return the xref table (of the document the pages belong to).
    pub fn xref(&self) -> &'a XRef {
        self.xref
    }
}

impl<'a> Deref for Pages<'a> {
    type Target = [Page<'a>];

    fn deref(&self) -> &Self::Target {
        &self.pages
    }
}

struct PageTreeFrame<'a> {
    kids: ArrayIter<'a>,
    ctx: PagesContext<'a>,
}

impl<'a> PageTreeFrame<'a> {
    fn new(dict: &Dict<'a>, mut ctx: PagesContext<'a>) -> Option<Self> {
        ctx.media_box = dict.get::<Rect>(MEDIA_BOX).or(ctx.media_box);
        ctx.crop_box = dict.get::<Rect>(CROP_BOX).or(ctx.crop_box);
        ctx.rotate = dict.get::<i32>(ROTATE).or(ctx.rotate);
        if let Some(resources) = dict.get::<Dict<'a>>(RESOURCES) {
            ctx.resources = resources;
        }

        Some(Self {
            kids: dict.get::<Array<'a>>(KIDS)?.raw_iter(),
            ctx,
        })
    }
}

fn resolve_pages<'a>(
    pages_dict: &Dict<'a>,
    entries: &mut Vec<Page<'a>>,
    ctx: PagesContext<'a>,
    reader_ctx: &ReaderContext<'a>,
) -> Option<()> {
    let mut visited = FxHashSet::default();

    if let Some(id) = pages_dict.obj_id() {
        visited.insert(id);
    }

    let mut stack = vec![PageTreeFrame::new(pages_dict, ctx)?];

    while let Some(frame) = stack.last_mut() {
        let Some(kid) = frame.kids.next() else {
            stack.pop();

            continue;
        };

        let dict = match kid {
            MaybeRef::Ref(id) => {
                if !visited.insert(id.into()) {
                    continue;
                }

                reader_ctx
                    .xref()
                    .get_with::<Dict<'a>>(id.into(), reader_ctx)
            }
            MaybeRef::NotRef(object) => object.into_dict(),
        };

        let Some(dict) = dict else {
            continue;
        };

        match dict.get::<Name<'_>>(TYPE).as_deref() {
            Some(PAGES) => {
                if let Some(child) = PageTreeFrame::new(&dict, frame.ctx.clone()) {
                    stack.push(child);
                }
            }
            // Lenient: treat a missing or unknown `Type` as a page (corpus 0083781).
            _ => {
                if let Some(page) = Page::new(&dict, &frame.ctx, reader_ctx, false) {
                    entries.push(page);
                }
            }
        }
    }

    Some(())
}

/// The rotation of the page.
#[derive(Debug, Copy, Clone)]
pub enum Rotation {
    /// No rotation.
    None,
    /// A rotation of 90 degrees.
    Horizontal,
    /// A rotation of 180 degrees.
    Flipped,
    /// A rotation of 270 degrees.
    FlippedHorizontal,
}

/// A PDF page.
pub struct Page<'a> {
    inner: Dict<'a>,
    media_box: Rect,
    crop_box: Rect,
    rotation: Rotation,
    page_streams: Arc<OnceLock<Option<Box<[u8]>>>>,
    resources: Resources<'a>,
    ctx: ReaderContext<'a>,
}

impl<'a> Page<'a> {
    fn new(
        dict: &Dict<'a>,
        ctx: &PagesContext<'a>,
        reader_ctx: &ReaderContext<'a>,
        brute_force: bool,
    ) -> Option<Self> {
        if brute_force && !dict.contains_key(CONTENTS) {
            return None;
        }

        let media_box = dict.get::<Rect>(MEDIA_BOX).or(ctx.media_box).unwrap_or(A4);

        let crop_box = dict
            .get::<Rect>(CROP_BOX)
            .or(ctx.crop_box)
            .unwrap_or(media_box);

        let rotation = match dict
            .get::<i32>(ROTATE)
            .or(ctx.rotate)
            .unwrap_or(0)
            .rem_euclid(360)
        {
            0 => Rotation::None,
            90 => Rotation::Horizontal,
            180 => Rotation::Flipped,
            270 => Rotation::FlippedHorizontal,
            _ => Rotation::None,
        };

        let resources = Resources::new(
            dict.get::<Dict<'a>>(RESOURCES)
                .unwrap_or_else(|| ctx.resources.clone()),
        );

        Some(Self {
            inner: dict.clone(),
            media_box,
            crop_box,
            rotation,
            page_streams: Arc::new(OnceLock::new()),
            resources,
            ctx: reader_ctx.clone(),
        })
    }

    /// Rebind an untouched page to a new overlay `XRef` that keeps the base data alive.
    ///
    /// # Safety
    /// Every byte slice borrowed by `self.inner` and `self.resources` must remain valid for `'b`.
    unsafe fn rebind_xref<'b>(&self, root_ctx: &ReaderContext<'b>) -> Page<'b> {
        // SAFETY: caller guarantees backing data lives for `'b`.
        let inner = unsafe { self.inner.rebind_xref(root_ctx, None) };
        let reused = Some((self.inner.ctx(), inner.ctx()));
        // SAFETY: caller guarantees backing data lives for `'b`.
        let resources = unsafe { self.resources.rebind_xref(root_ctx, reused) };
        Page {
            inner,
            media_box: self.media_box,
            crop_box: self.crop_box,
            rotation: self.rotation,
            page_streams: Arc::clone(&self.page_streams),
            resources,
            ctx: root_ctx.clone(),
        }
    }

    fn operations_impl(&self) -> Option<UntypedIter<'_>> {
        let stream = self.page_stream()?;
        let iter = UntypedIter::new(stream);

        Some(iter)
    }

    /// Return the decoded content stream of the page.
    pub fn page_stream(&self) -> Option<&[u8]> {
        self.page_streams
            .get_or_init(|| {
                let convert_single = |s: Stream<'_>| {
                    let data = s.decoded_data().ok()?;
                    Some(data.into_owned())
                };

                if let Some(stream) = self.inner.get::<Stream<'_>>(CONTENTS) {
                    convert_single(stream)
                } else if let Some(array) = self.inner.get::<Array<'_>>(CONTENTS) {
                    let mut collected = Vec::new();

                    for stream in array.filter_iter::<Stream<'_>>() {
                        if let Ok(data) = stream.decoded_data() {
                            collected.extend_from_slice(&data);
                            // An end-of-line also ends a trailing comment.
                            collected.push(b'\n');
                        }
                    }

                    Some(collected)
                } else {
                    None
                }
                .map(Vec::into_boxed_slice)
            })
            .as_deref()
    }

    /// Get the resources of the page.
    pub fn resources(&self) -> &Resources<'a> {
        &self.resources
    }

    /// Get the media box of the page.
    pub fn media_box(&self) -> Rect {
        self.media_box
    }

    /// Get the rotation of the page.
    pub fn rotation(&self) -> Rotation {
        self.rotation
    }

    /// Get the crop box of the page.
    pub fn crop_box(&self) -> Rect {
        self.crop_box
    }

    /// Return the intersection of crop box and media box.
    pub fn intersected_crop_box(&self) -> Rect {
        self.crop_box().intersect(self.media_box())
    }

    /// Return the dimensions of the intersected crop box, or A4 for zero-area pages.
    pub fn base_dimensions(&self) -> (f32, f32) {
        let crop_box = self.intersected_crop_box();

        if (crop_box.width() as f32).is_nearly_zero() || (crop_box.height() as f32).is_nearly_zero()
        {
            (A4.width() as f32, A4.height() as f32)
        } else {
            (
                crop_box.width().max(1.0) as f32,
                crop_box.height().max(1.0) as f32,
            )
        }
    }

    /// Return the rotated width and height of the page.
    pub fn render_dimensions(&self) -> (f32, f32) {
        let (mut base_width, mut base_height) = self.base_dimensions();

        if matches!(
            self.rotation(),
            Rotation::Horizontal | Rotation::FlippedHorizontal
        ) {
            core::mem::swap(&mut base_width, &mut base_height);
        }

        (base_width, base_height)
    }

    /// Return an untyped iterator over the operators of the page's content stream.
    pub fn operations(&self) -> UntypedIter<'_> {
        self.operations_impl().unwrap_or(UntypedIter::empty())
    }

    /// Get the raw dictionary of the page.
    pub fn raw(&self) -> &Dict<'a> {
        &self.inner
    }

    /// Get the xref table (of the document the page belongs to).
    pub fn xref(&self) -> &'a XRef {
        self.ctx.xref()
    }

    /// Return a typed iterator over the operators of the page's content stream.
    pub fn typed_operations(&self) -> TypedIter<'_> {
        TypedIter::from_untyped(self.operations())
    }

    /// Return the initial transform for rendering the page.
    pub fn initial_transform(&self, invert_y: bool) -> Transform {
        let crop_box = self.intersected_crop_box();
        let (_, base_height) = self.base_dimensions();
        let (width, height) = self.render_dimensions();

        let horizontal_t = Transform::ROTATE_CW_90 * Transform::translate((0.0, -width as f64));
        let flipped_horizontal_t =
            Transform::translate((0.0, height as f64)) * Transform::ROTATE_CCW_90;

        let rotation_transform = match self.rotation() {
            Rotation::None => Transform::IDENTITY,
            Rotation::Horizontal => {
                if invert_y {
                    horizontal_t
                } else {
                    flipped_horizontal_t
                }
            }
            Rotation::Flipped => {
                Transform::scale(-1.0) * Transform::translate((-width as f64, -height as f64))
            }
            Rotation::FlippedHorizontal => {
                if invert_y {
                    flipped_horizontal_t
                } else {
                    horizontal_t
                }
            }
        };

        let inversion_transform = if invert_y {
            Transform::new([1.0, 0.0, 0.0, -1.0, 0.0, base_height as f64])
        } else {
            Transform::IDENTITY
        };

        rotation_transform
            * inversion_transform
            * Transform::translate((-crop_box.x0, -crop_box.y0))
    }
}

/// A structure keeping track of the resources of a page.
#[derive(Clone, Debug)]
pub struct Resources<'a> {
    /// The raw dictionary of external graphics states.
    pub ext_g_states: Dict<'a>,
    /// The raw dictionary of fonts.
    pub fonts: Dict<'a>,
    /// The raw dictionary of properties.
    pub properties: Dict<'a>,
    /// The raw dictionary of color spaces.
    pub color_spaces: Dict<'a>,
    /// The raw dictionary of x objects.
    pub x_objects: Dict<'a>,
    /// The raw dictionary of patterns.
    pub patterns: Dict<'a>,
    /// The raw dictionary of shadings.
    pub shadings: Dict<'a>,
}

impl<'a> Resources<'a> {
    /// Create a new `Resources` object.
    pub fn new(resources: Dict<'a>) -> Self {
        let ext_g_states = resources.get::<Dict<'_>>(EXT_G_STATE).unwrap_or_default();
        let fonts = resources.get::<Dict<'_>>(FONT).unwrap_or_default();
        let color_spaces = resources.get::<Dict<'_>>(COLORSPACE).unwrap_or_default();
        let x_objects = resources.get::<Dict<'_>>(XOBJECT).unwrap_or_default();
        let patterns = resources.get::<Dict<'_>>(PATTERN).unwrap_or_default();
        let shadings = resources.get::<Dict<'_>>(SHADING).unwrap_or_default();
        let properties = resources.get::<Dict<'_>>(PROPERTIES).unwrap_or_default();

        Self {
            ext_g_states,
            fonts,
            color_spaces,
            properties,
            x_objects,
            patterns,
            shadings,
        }
    }

    /// Get an external graphics state by name.
    pub fn get_ext_g_state(&self, name: &Name<'_>) -> Option<Dict<'a>> {
        self.ext_g_states.get(name)
    }

    /// Get a color space by name.
    pub fn get_color_space(&self, name: &Name<'_>) -> Option<Object<'a>> {
        self.color_spaces.get(name)
    }

    /// Get a font by name.
    pub fn get_font(&self, name: &Name<'_>) -> Option<Dict<'a>> {
        self.fonts.get(name)
    }

    /// Get a pattern by name.
    pub fn get_pattern(&self, name: &Name<'_>) -> Option<Object<'a>> {
        self.patterns.get(name)
    }

    /// Get an x object by name.
    pub fn get_x_object(&self, name: &Name<'_>) -> Option<Stream<'a>> {
        self.x_objects.get(name)
    }

    /// Get a shading by name.
    pub fn get_shading(&self, name: &Name<'_>) -> Option<Object<'a>> {
        self.shadings.get(name)
    }

    /// Rebind resource dictionaries to a new overlay `XRef`.
    ///
    /// # Safety
    /// Every byte slice borrowed by the resource dictionaries must remain valid for `'b`.
    unsafe fn rebind_xref<'b>(
        &self,
        root_ctx: &ReaderContext<'b>,
        reused: Option<(&ReaderContext<'a>, &ReaderContext<'b>)>,
    ) -> Resources<'b> {
        // SAFETY: caller guarantees backing data lives for `'b`.
        unsafe {
            Resources {
                ext_g_states: self.ext_g_states.rebind_xref(root_ctx, reused),
                fonts: self.fonts.rebind_xref(root_ctx, reused),
                properties: self.properties.rebind_xref(root_ctx, reused),
                color_spaces: self.color_spaces.rebind_xref(root_ctx, reused),
                x_objects: self.x_objects.rebind_xref(root_ctx, reused),
                patterns: self.patterns.rebind_xref(root_ctx, reused),
                shadings: self.shadings.rebind_xref(root_ctx, reused),
            }
        }
    }
}

const POINTS_PER_INCH: f64 = 72.0;
const POINTS_PER_MM: f64 = 1.0 / (10.0 * 2.54) * POINTS_PER_INCH;

/// The dimension of an A4 page.
pub const A4: Rect = Rect {
    x0: 0.0,
    y0: 0.0,
    x1: 210.0 * POINTS_PER_MM,
    y1: 297.0 * POINTS_PER_MM,
};

pub(crate) mod cached {
    use super::{Page, Pages};
    use crate::object::dict::keys::{
        ANNOTS, CONTENTS, CROP_BOX, MEDIA_BOX, PARENT, RESOURCES, TYPE,
    };
    use crate::object::{Array, Dict, MaybeRef, Name, ObjectIdentifier};
    use crate::reader::ReaderContext;
    use crate::sync::FxHashSet;
    use crate::xref::{XRef, same_dict_except};
    use alloc::vec::Vec;
    use core::ops::Deref;

    // Keep in sync with the `sync` module.
    #[cfg(feature = "std")]
    pub(crate) use std::sync::Arc;

    #[cfg(not(feature = "std"))]
    pub(crate) use alloc::rc::Rc as Arc;

    pub(crate) struct CachedPages {
        pages: Pages<'static>,
        // Must come after `pages`, which borrows from it.
        _xref: Arc<XRef>,
    }

    impl CachedPages {
        pub(crate) fn new(xref: Arc<XRef>) -> Option<Self> {
            // SAFETY:
            // - The XRef's location is stable in memory:
            //   - We wrapped it in a `Arc` (or `Rc` in `no_std`), which implements `StableDeref`.
            //   - The struct owns the `Arc`, ensuring that the inner value is not dropped during the whole
            //     duration.
            // - The internal 'static lifetime is not leaked because its rewritten
            //   to the self-lifetime in `pages()`.
            let xref_reference: &'static XRef = unsafe { core::mem::transmute(xref.deref()) };

            let ctx = ReaderContext::new(xref_reference, false);
            let pages = xref_reference
                .get_with(xref.trailer_data().pages_ref, &ctx)
                .and_then(|p| Pages::new(&p, &ctx, xref_reference))
                .or_else(|| Pages::new_brute_force(&ctx, xref_reference))?;

            Some(Self { pages, _xref: xref })
        }

        pub(crate) fn new_incremental(base: &Self, xref: Arc<XRef>) -> Option<Self> {
            if base.pages.brute_force || xref.is_repaired() {
                return None;
            }

            // SAFETY: `xref` is owned by the returned `CachedPages` (dropped after `pages`),
            // and its backing `Arc<Data>` is shared from `base._xref`, keeping all base slices
            // alive for the lifetime of the returned `CachedPages`.
            let xref_reference: &'static XRef = unsafe { core::mem::transmute(xref.deref()) };
            let (delta_map, base_contains, base_highest_obj_num) = xref_reference.overlay_info()?;

            let delta_obj_nums: FxHashSet<u32> = delta_map.keys().map(|id| id.obj_number).collect();
            let touches_base = |id: ObjectIdentifier| {
                base_contains(id) || base_highest_obj_num.is_some_and(|max| id.obj_number <= max)
            };
            let root_ctx = ReaderContext::new(xref_reference, false);

            let mut pages = Vec::with_capacity(base.pages.pages.len());
            let mut allowed_rewritten: FxHashSet<ObjectIdentifier> = FxHashSet::default();

            for old_page in &base.pages.pages {
                let raw = old_page.raw();
                let page_id = raw.obj_id()?;
                // If the update touches any indirect structural/content/resource reference of a
                // page, fall back to a full open so cached resources/streams cannot go stale.
                for key in [PARENT, RESOURCES, CONTENTS, MEDIA_BOX, CROP_BOX] {
                    if let Some(r) = raw.get_ref(key)
                        && delta_obj_nums.contains(&r.obj_number)
                    {
                        return None;
                    }
                }
                if !delta_obj_nums.contains(&page_id.obj_number) {
                    // SAFETY: `xref_reference` owns a clone of `base`'s `Arc<Data>`, so all
                    // slices borrowed by `old_page` remain valid for as long as `xref` lives.
                    pages.push(unsafe { old_page.rebind_xref(&root_ctx) });
                    continue;
                }

                if !delta_map.contains_key(&page_id) {
                    return None;
                }

                let new_dict = xref_reference.get_with::<Dict<'static>>(page_id, &root_ctx)?;
                if !same_dict_except(raw, &new_dict, ANNOTS) {
                    return None;
                }

                allowed_rewritten.insert(page_id);

                let old_annots_ref = raw.get_ref(ANNOTS).map(ObjectIdentifier::from);
                if let Some(annots_ref) = new_dict.get_ref(ANNOTS) {
                    let annots_id: ObjectIdentifier = annots_ref.into();
                    if delta_map.contains_key(&annots_id) {
                        if touches_base(annots_id) && old_annots_ref != Some(annots_id) {
                            return None;
                        }
                        // Ensure a rewritten indirect /Annots resolves to an Array.
                        let _ = xref_reference.get_with::<Array<'static>>(annots_id, &root_ctx)?;
                        allowed_rewritten.insert(annots_id);
                    }
                }

                let old_annot_refs: FxHashSet<ObjectIdentifier> = raw
                    .get::<Array<'_>>(ANNOTS)
                    .map(|arr| {
                        arr.raw_iter()
                            .filter_map(|entry| match entry {
                                MaybeRef::Ref(r) => Some(ObjectIdentifier::from(r)),
                                MaybeRef::NotRef(_) => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                if let Some(annots_arr) = new_dict.get::<Array<'static>>(ANNOTS) {
                    for entry in annots_arr.raw_iter() {
                        if let MaybeRef::Ref(r) = entry {
                            let annot_id: ObjectIdentifier = r.into();
                            if delta_map.contains_key(&annot_id) {
                                // Only allow rewriting an existing base object if it was already an
                                // annotation on this page; never let an update smuggle an unrelated
                                // base object (e.g. an intermediate /Pages node or resource) via /Annots.
                                if touches_base(annot_id) && !old_annot_refs.contains(&annot_id) {
                                    return None;
                                }
                                let annot_dict = xref_reference
                                    .get_with::<Dict<'static>>(annot_id, &root_ctx)?;
                                if let Some(ty) = annot_dict.get::<Name<'_>>(TYPE)
                                    && matches!(
                                        ty.as_ref(),
                                        b"ObjStm" | b"Page" | b"Pages" | b"Catalog" | b"XRef"
                                    )
                                {
                                    return None;
                                }
                                allowed_rewritten.insert(annot_id);
                            }
                        }
                    }
                }

                // SAFETY: `old_page.resources` borrows only from `base`'s `Arc<Data>`,
                // kept alive by `xref_reference`.
                let resources = unsafe { old_page.resources.rebind_xref(&root_ctx, None) };
                pages.push(Page {
                    inner: new_dict,
                    media_box: old_page.media_box,
                    crop_box: old_page.crop_box,
                    rotation: old_page.rotation,
                    page_streams: Arc::clone(&old_page.page_streams),
                    resources,
                    ctx: root_ctx.clone(),
                });
            }

            // Every rewritten base object (or object number within the base range) must be
            // an edited page, its original indirect /Annots array, or an annotation object
            // already on an edited page.
            for &id in delta_map.keys() {
                if touches_base(id) && !allowed_rewritten.contains(&id) {
                    return None;
                }
            }

            if xref_reference.is_repaired() {
                return None;
            }

            Some(Self {
                pages: Pages {
                    pages,
                    xref: xref_reference,
                    brute_force: false,
                },
                _xref: xref,
            })
        }

        pub(crate) fn get(&self) -> &Pages<'_> {
            &self.pages
        }
    }
}
