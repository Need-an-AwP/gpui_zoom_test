// todo("windows"): remove
#![cfg_attr(windows, allow(dead_code))]

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    AtlasTextureId, AtlasTile, Background, Bounds, ContentMask, Corners, Edges, HitboxId, Hsla,
    NativeViewId, Path, PathTiles, Pixels, Point, Radians, ScaledPixels, Size, TimedTransformation,
    bounds_tree::BoundsTree,
};
use smallvec::SmallVec;
use std::{
    collections::VecDeque, fmt::Debug, iter::Peekable, ops::Range, rc::Rc, slice, time::Duration,
};

#[expect(missing_docs)]
pub type DrawOrder = u32;

/// A boolean stored as a `u32` so that GPU-facing structs contain no
/// compiler-inserted padding bytes, which would be undefined behavior to
/// reinterpret as `&[u8]` when writing instance buffers. Guaranteed to be
/// `0` or `1` by construction; shaders read it as a `u32`/`uint`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(transparent)]
pub struct PaddedBool32(u32);

impl From<bool> for PaddedBool32 {
    fn from(value: bool) -> Self {
        PaddedBool32(value as u32)
    }
}

impl PaddedBool32 {
    /// The wrapped boolean.
    pub fn as_bool(self) -> bool {
        self.0 != 0
    }
}

/// Spatial bounds and draw-order span recorded for a cached paint range.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SceneReplayMeta {
    pub(crate) bounds: Bounds<ScaledPixels>,
    pub(crate) min_order: DrawOrder,
    pub(crate) span: u32,
}

/// Recorded `with_opacity_paint` range inside `primitive_log`, replayed onto render lists
/// when an outer cached view hits cache while keeping `primitive_log` colors unmultiplied.
#[derive(Clone, Copy, Debug)]
struct OpacityLogEntry {
    start: SceneCheckpoint,
    end: SceneCheckpoint,
    opacity: f32,
}

/// Insertion-ordered primitives as they were recorded, before `scale_since` or `finish`.
#[derive(Default)]
struct PrimitiveReplay {
    shadows: Vec<Shadow>,
    quads: Vec<Quad>,
    paths: Vec<PaintedPath>,
    underlines: Vec<Underline>,
    monochrome_sprites: Vec<MonochromeSprite>,
    subpixel_sprites: Vec<SubpixelSprite>,
    polychrome_sprites: Vec<PolychromeSprite>,
    surfaces: Vec<PaintSurface>,
    native_views: Vec<PaintNativeView>,
}

impl PrimitiveReplay {
    fn clear(&mut self) {
        self.shadows.clear();
        self.quads.clear();
        self.paths.clear();
        self.underlines.clear();
        self.monochrome_sprites.clear();
        self.subpixel_sprites.clear();
        self.polychrome_sprites.clear();
        self.surfaces.clear();
        self.native_views.clear();
    }
}

#[inline]
fn shift_order(order: DrawOrder, delta: i64) -> DrawOrder {
    debug_assert!((order as i64) + delta >= 0);
    ((order as i64) + delta) as DrawOrder
}

fn extend_log_and_render<T: Clone>(
    render: &mut Vec<T>,
    log: &mut Vec<T>,
    src: &[T],
    delta: i64,
    mut apply_delta: impl FnMut(&mut T, i64),
) {
    if src.is_empty() {
        return;
    }
    let render_start = render.len();
    let log_start = log.len();
    render.extend_from_slice(src);
    log.extend_from_slice(src);
    if delta != 0 {
        for item in &mut render[render_start..] {
            apply_delta(item, delta);
        }
        for item in &mut log[log_start..] {
            apply_delta(item, delta);
        }
    }
}

struct Layer {
    primitives: SmallVec<[Range<usize>; 1]>,
    bounds: Bounds<ScaledPixels>,
    max_kind: PrimitiveKind,
    max_shared_kind: PrimitiveKind,
    /// Whether a native view was painted in the layer, which then can't be
    /// drawn as one: what was painted after the view has to cover it.
    has_native_view: bool,
}

#[derive(Default)]
#[expect(missing_docs)]
pub struct Scene {
    pub(crate) paint_operations: Vec<PaintOperation>,
    primitive_bounds: BoundsTree,
    layer_stack: Vec<usize>,
    layers: VecDeque<Layer>,
    pub shadows: Vec<Shadow>,
    pub quads: Vec<Quad>,
    pub paths: Vec<PaintedPath>,
    pub underlines: Vec<Underline>,
    pub monochrome_sprites: Vec<MonochromeSprite>,
    pub subpixel_sprites: Vec<SubpixelSprite>,
    pub polychrome_sprites: Vec<PolychromeSprite>,
    pub surfaces: Vec<PaintSurface>,
    pub native_views: Vec<PaintNativeView>,
    animations: Vec<SpriteAnimation>,
    primitive_log: PrimitiveReplay,
    opacity_log: Vec<OpacityLogEntry>,
}

#[expect(missing_docs)]
impl Scene {
    pub fn clear(&mut self) {
        self.paint_operations.clear();
        self.primitive_bounds.clear();
        self.layer_stack.clear();
        self.layers.clear();
        self.paths.clear();
        self.shadows.clear();
        self.quads.clear();
        self.underlines.clear();
        self.monochrome_sprites.clear();
        self.subpixel_sprites.clear();
        self.polychrome_sprites.clear();
        self.surfaces.clear();
        self.native_views.clear();
        self.animations.clear();
        self.primitive_log.clear();
        self.opacity_log.clear();
    }

    /// Inserts a sprite that [`Self::advance_animations`] keeps moving. The
    /// sprite's color is taken as its color before the animation's alpha.
    pub(crate) fn insert_animated_sprite(
        &mut self,
        mut sprite: MonochromeSprite,
        mut animation: SpriteAnimation,
    ) {
        sprite.animation = SpriteAnimationId(self.animations.len() as u32);
        animation.base_color = sprite.color;
        if self.try_insert_primitive(sprite.into()) {
            self.animations.push(animation);
        }
    }

    /// How long the window may wait between presents of this scene while only
    /// its animations need a frame: `None` when nothing in it animates, and
    /// zero when an animation wants every frame.
    pub(crate) fn animation_frame_interval(&self) -> Option<Duration> {
        self.animations
            .iter()
            .map(|animation| {
                animation
                    .transformation
                    .min_frame_interval()
                    .unwrap_or_default()
            })
            .min()
    }

    /// Moves every animated sprite to its pose at `elapsed` time on the app's
    /// synced animation clock, without the scene being rebuilt.
    pub(crate) fn advance_animations(&mut self, elapsed: Duration) {
        for animation in &self.animations {
            let Some(sprite) = self.monochrome_sprites.get_mut(animation.sprite_index) else {
                continue;
            };
            let pose = animation.transformation.at(elapsed);
            sprite.transformation = pose.into_matrix(animation.center, animation.scale_factor);
            sprite.color = animation.base_color.opacity(pose.alpha_factor());
        }
    }

    pub fn len(&self) -> usize {
        self.paint_operations.len()
    }

    pub fn push_layer(&mut self) {
        self.layer_stack.push(self.layers.len());
        self.layers.push_back(Layer {
            primitives: SmallVec::new(),
            bounds: Bounds::default(),
            max_kind: PrimitiveKind::Shadow,
            max_shared_kind: PrimitiveKind::NativeView,
            has_native_view: false,
        });
        self.paint_operations.push(PaintOperation::StartLayer);
    }

    pub fn pop_layer(&mut self) {
        self.layer_stack.pop();
        if self.layer_stack.is_empty() {
            while let Some(layer) = self.layers.pop_front() {
                self.insert_layer(layer);
            }
        }
        self.paint_operations.push(PaintOperation::EndLayer);
    }

    fn insert_layer(&mut self, layer: Layer) {
        if layer.primitives.is_empty() {
            return;
        }
        if layer.has_native_view {
            self.insert_layer_around_native_views(layer);
            return;
        }
        let order =
            self.primitive_bounds
                .insert(layer.bounds, layer.max_kind, layer.max_shared_kind);
        for index in layer.primitives.into_iter().flatten() {
            if let PaintOperation::Primitive(primitive) = &self.paint_operations[index] {
                let primitive = primitive.clone();
                self.push_primitive(primitive, order);
            }
        }
    }

    /// Inserts a layer that a native view was painted in.
    ///
    /// A layer's primitives share one place in the drawing order, where they
    /// are drawn by kind and not in the order they were painted. A native
    /// view erases what is drawn before it, so the layer is inserted in parts:
    /// what was painted before each view, the view, and what was painted after.
    fn insert_layer_around_native_views(&mut self, layer: Layer) {
        let mut part = Vec::new();
        for index in layer.primitives.into_iter().flatten() {
            let PaintOperation::Primitive(primitive) = &self.paint_operations[index] else {
                continue;
            };
            let primitive = primitive.clone();
            if primitive.kind() == PrimitiveKind::NativeView {
                self.insert_layer_part(std::mem::take(&mut part));
                self.insert_layer_part(vec![primitive]);
            } else {
                part.push(primitive);
            }
        }
        self.insert_layer_part(part);
    }

    fn insert_layer_part(&mut self, primitives: Vec<Primitive>) {
        let Some(first) = primitives.first() else {
            return;
        };
        let mut bounds = first.clipped_bounds();
        let mut max_kind = PrimitiveKind::Shadow;
        let mut max_shared_kind = PrimitiveKind::NativeView;
        for primitive in &primitives {
            let kind = primitive.kind();
            bounds = bounds.join(&primitive.clipped_bounds());
            max_kind = max_kind.max(kind);
            max_shared_kind = max_shared_kind.min(kind.max_shared_kind());
        }
        let order = self
            .primitive_bounds
            .insert(bounds, max_kind, max_shared_kind);
        for primitive in primitives {
            self.push_primitive(primitive, order);
        }
    }

    pub fn insert_primitive(&mut self, primitive: impl Into<Primitive>) {
        self.try_insert_primitive(primitive.into());
    }

    /// Seals `bounds` in `primitive_bounds` at the highest order emitted so far so
    /// subsequent screen-space primitives sort above a transformed subtree.
    pub fn seal_bounds(&mut self, bounds: Bounds<ScaledPixels>) {
        if bounds.is_empty() {
            return;
        }
        let max_order = self.primitive_bounds.max_order();
        self.primitive_bounds.insert_barrier(bounds, max_order);
    }

    /// Returns whether the primitive was kept, rather than clipped away.
    fn try_insert_primitive(&mut self, primitive: Primitive) -> bool {
        let clipped_bounds = primitive.clipped_bounds();
        if clipped_bounds.is_empty() {
            return false;
        }

        let kind = primitive.kind();
        if let Some(&layer) = self.layer_stack.last()
            && let Some(layer) = self.layers.get_mut(layer)
        {
            layer.bounds = layer.bounds.join(&clipped_bounds);
            layer.max_kind = layer.max_kind.max(kind);
            layer.max_shared_kind = layer.max_shared_kind.min(kind.max_shared_kind());
            layer.has_native_view |= kind == PrimitiveKind::NativeView;
            let index = self.paint_operations.len();
            match layer.primitives.last_mut() {
                Some(range) if range.end == index => range.end += 1,
                _ => layer.primitives.push(index..index + 1),
            }
        } else {
            let order = self
                .primitive_bounds
                .insert(clipped_bounds, kind, kind.max_shared_kind());
            self.push_primitive(primitive.clone(), order);
        }
        self.paint_operations
            .push(PaintOperation::Primitive(primitive));
        true
    }

    fn push_primitive(&mut self, primitive: Primitive, order: DrawOrder) {
        match primitive {
            Primitive::Shadow(shadow) => {
                let shadow = Shadow { order, ..shadow };
                self.shadows.push(shadow);
                self.primitive_log.shadows.push(shadow);
            }
            Primitive::Quad(quad) => {
                let quad = Quad { order, ..quad };
                self.quads.push(quad);
                self.primitive_log.quads.push(quad);
            }
            Primitive::Path(mut path) => {
                path.order = order;
                self.primitive_log.paths.push(path.clone());
                self.paths.push(path);
            }
            Primitive::Underline(underline) => {
                let underline = Underline { order, ..underline };
                self.underlines.push(underline);
                self.primitive_log.underlines.push(underline);
            }
            Primitive::MonochromeSprite(sprite) => {
                let sprite = MonochromeSprite { order, ..sprite };
                self.monochrome_sprites.push(sprite);
                self.primitive_log.monochrome_sprites.push(sprite);
            }
            Primitive::SubpixelSprite(sprite) => {
                let sprite = SubpixelSprite { order, ..sprite };
                self.subpixel_sprites.push(sprite);
                self.primitive_log.subpixel_sprites.push(sprite);
            }
            Primitive::PolychromeSprite(sprite) => {
                let sprite = PolychromeSprite { order, ..sprite };
                self.polychrome_sprites.push(sprite);
                self.primitive_log.polychrome_sprites.push(sprite);
            }
            Primitive::Surface(mut surface) => {
                surface.order = order;
                self.primitive_log.surfaces.push(surface.clone());
                self.surfaces.push(surface);
            }
            Primitive::NativeView(native_view) => {
                let native_view = PaintNativeView {
                    order,
                    ..native_view
                };
                self.native_views.push(native_view);
                self.primitive_log.native_views.push(native_view);
            }
        }
    }

    /// Length of [`Self::opacity_log`] for nested `with_opacity_paint` replay.
    pub(crate) fn replay_opacity_len(&self) -> usize {
        self.opacity_log.len()
    }

    /// Pre-scale primitive counts. Safe to store across `scale_since` and `finish`.
    pub(crate) fn replay_checkpoint(&self) -> SceneCheckpoint {
        let log = &self.primitive_log;
        SceneCheckpoint {
            shadows: log.shadows.len(),
            quads: log.quads.len(),
            paths: log.paths.len(),
            underlines: log.underlines.len(),
            monochrome_sprites: log.monochrome_sprites.len(),
            subpixel_sprites: log.subpixel_sprites.len(),
            polychrome_sprites: log.polychrome_sprites.len(),
            surfaces: log.surfaces.len(),
            native_views: log.native_views.len(),
        }
    }

    /// Computes spatial bounds and draw-order span for a freshly painted `primitive_log` range.
    pub(crate) fn replay_meta_for(&self, primitives: Range<SceneCheckpoint>) -> SceneReplayMeta {
        if !self.layer_stack.is_empty() {
            return SceneReplayMeta::default();
        }
        let start = primitives.start;
        let end = primitives.end;
        let log = &self.primitive_log;

        let mut min_order = DrawOrder::MAX;
        let mut max_order: DrawOrder = 0;
        let mut union_bounds: Option<Bounds<ScaledPixels>> = None;

        let mut record =
            |order: DrawOrder, bounds: Bounds<ScaledPixels>, mask: Bounds<ScaledPixels>| {
                min_order = min_order.min(order);
                max_order = max_order.max(order);
                let clipped = bounds.intersect(&mask);
                if !clipped.is_empty() {
                    union_bounds = Some(match union_bounds {
                        Some(existing) => existing.union(&clipped),
                        None => clipped,
                    });
                }
            };

        for p in &log.shadows[start.shadows..end.shadows] {
            record(p.order, p.bounds, p.content_mask.bounds);
        }
        for p in &log.quads[start.quads..end.quads] {
            record(p.order, p.bounds, p.content_mask.bounds);
        }
        for p in &log.paths[start.paths..end.paths] {
            record(p.order, p.bounds, p.paint.content_mask.bounds);
        }
        for p in &log.underlines[start.underlines..end.underlines] {
            record(p.order, p.bounds, p.content_mask.bounds);
        }
        for p in &log.monochrome_sprites[start.monochrome_sprites..end.monochrome_sprites] {
            let bounds = p.transformation.transform_bounds(p.bounds);
            record(p.order, bounds, p.content_mask.bounds);
        }
        for p in &log.subpixel_sprites[start.subpixel_sprites..end.subpixel_sprites] {
            let bounds = p.transformation.transform_bounds(p.bounds);
            record(p.order, bounds, p.content_mask.bounds);
        }
        for p in &log.polychrome_sprites[start.polychrome_sprites..end.polychrome_sprites] {
            record(p.order, p.bounds, p.content_mask.bounds);
        }
        for p in &log.surfaces[start.surfaces..end.surfaces] {
            record(p.order, p.bounds, p.content_mask.bounds);
        }
        for p in &log.native_views[start.native_views..end.native_views] {
            record(p.order, p.bounds, p.content_mask.bounds);
        }

        if min_order == DrawOrder::MAX {
            return SceneReplayMeta::default();
        }

        SceneReplayMeta {
            bounds: union_bounds.unwrap_or_default(),
            min_order,
            span: max_order - min_order + 1,
        }
    }

    /// Rebuild a cached subtree from the previous frame's replay log.
    ///
    /// Reserves `[base_order, base_order + meta.span - 1]` with a single `BoundsTree`
    /// insertion, copies primitives with `extend_from_slice`, and shifts `order` by
    /// `base_order - meta.min_order` only when `delta != 0`.
    pub(crate) fn replay_cached(
        &mut self,
        prev_scene: &Scene,
        primitives: Range<SceneCheckpoint>,
        opacity_ops: Range<usize>,
        op_range: Range<usize>,
        meta: SceneReplayMeta,
    ) -> SceneReplayMeta {
        if !self.layer_stack.is_empty() || (meta.span == 0 && !op_range.is_empty()) {
            self.replay(op_range, prev_scene);
            return SceneReplayMeta::default();
        }
        if meta.span == 0 {
            return meta;
        }

        let render_base = self.checkpoint();
        let log_base = self.replay_checkpoint();

        let base_order = self.primitive_bounds.insert_with_span(meta.bounds, meta.span);
        let delta = base_order as i64 - meta.min_order as i64;

        let start = primitives.start;
        let end = primitives.end;
        let src = &prev_scene.primitive_log;

        extend_log_and_render(
            &mut self.shadows,
            &mut self.primitive_log.shadows,
            &src.shadows[start.shadows..end.shadows],
            delta,
            |p, d| p.order = shift_order(p.order, d),
        );
        extend_log_and_render(
            &mut self.quads,
            &mut self.primitive_log.quads,
            &src.quads[start.quads..end.quads],
            delta,
            |p, d| p.order = shift_order(p.order, d),
        );
        extend_log_and_render(
            &mut self.paths,
            &mut self.primitive_log.paths,
            &src.paths[start.paths..end.paths],
            delta,
            |p, d| p.order = shift_order(p.order, d),
        );
        extend_log_and_render(
            &mut self.underlines,
            &mut self.primitive_log.underlines,
            &src.underlines[start.underlines..end.underlines],
            delta,
            |p, d| p.order = shift_order(p.order, d),
        );

        let mono_src = &src.monochrome_sprites[start.monochrome_sprites..end.monochrome_sprites];
        if !mono_src.is_empty() {
            let render_start = self.monochrome_sprites.len();
            let log_start = self.primitive_log.monochrome_sprites.len();
            self.monochrome_sprites.extend_from_slice(mono_src);
            self.primitive_log
                .monochrome_sprites
                .extend_from_slice(mono_src);
            for (offset, p) in self.monochrome_sprites[render_start..]
                .iter_mut()
                .enumerate()
            {
                if delta != 0 {
                    p.order = shift_order(p.order, delta);
                }
                if p.animation != SpriteAnimationId::NONE
                    && let Some(animation) = prev_scene.animations.get(p.animation.0 as usize)
                {
                    let new_id = SpriteAnimationId(self.animations.len() as u32);
                    self.animations.push(*animation);
                    p.animation = new_id;
                    self.primitive_log.monochrome_sprites[log_start + offset].animation = new_id;
                }
            }
            if delta != 0 {
                for p in &mut self.primitive_log.monochrome_sprites[log_start..] {
                    p.order = shift_order(p.order, delta);
                }
            }
        }

        extend_log_and_render(
            &mut self.subpixel_sprites,
            &mut self.primitive_log.subpixel_sprites,
            &src.subpixel_sprites[start.subpixel_sprites..end.subpixel_sprites],
            delta,
            |p, d| p.order = shift_order(p.order, d),
        );
        extend_log_and_render(
            &mut self.polychrome_sprites,
            &mut self.primitive_log.polychrome_sprites,
            &src.polychrome_sprites[start.polychrome_sprites..end.polychrome_sprites],
            delta,
            |p, d| p.order = shift_order(p.order, d),
        );
        extend_log_and_render(
            &mut self.surfaces,
            &mut self.primitive_log.surfaces,
            &src.surfaces[start.surfaces..end.surfaces],
            delta,
            |p, d| p.order = shift_order(p.order, d),
        );

        let native_views_src = &src.native_views[start.native_views..end.native_views];
        if !native_views_src.is_empty() {
            extend_log_and_render(
                &mut self.native_views,
                &mut self.primitive_log.native_views,
                native_views_src,
                delta,
                |p, d| p.order = shift_order(p.order, d),
            );
            for nv in native_views_src {
                self.paint_operations
                    .push(PaintOperation::Primitive(Primitive::NativeView(*nv)));
            }
        }

        for entry in &prev_scene.opacity_log[opacity_ops] {
            let rel_start = entry.start.sub(start);
            let rel_end = entry.end.sub(start);
            let mapped_render_start = render_base.add(rel_start);
            let mapped_render_end = render_base.add(rel_end);
            self.apply_opacity_range(mapped_render_start, mapped_render_end, entry.opacity);
            self.opacity_log.push(OpacityLogEntry {
                start: log_base.add(rel_start),
                end: log_base.add(rel_end),
                opacity: entry.opacity,
            });
        }

        SceneReplayMeta {
            min_order: base_order,
            ..meta
        }
    }

    pub fn replay(&mut self, range: Range<usize>, prev_scene: &Scene) {
        for operation in &prev_scene.paint_operations[range] {
            match operation {
                PaintOperation::Primitive(primitive) => {
                    // Animation ids index the scene they were inserted into.
                    if let Primitive::MonochromeSprite(sprite) = primitive
                        && let Some(animation) =
                            prev_scene.animations.get(sprite.animation.0 as usize)
                    {
                        self.insert_animated_sprite(*sprite, *animation);
                    } else {
                        self.insert_primitive(primitive.clone());
                    }
                }
                PaintOperation::StartLayer => self.push_layer(),
                PaintOperation::EndLayer => self.pop_layer(),
            }
        }
    }

    pub fn finish(&mut self) {
        debug_assert!(self.layer_stack.is_empty(), "unbalanced scene layers");
        let keys = &mut Vec::new();
        sort_in_place(&mut self.shadows, keys, |shadow| (shadow.order, 0));
        sort_in_place(&mut self.quads, keys, |quad| (quad.order, 0));
        self.paths.sort_by_key(|path| path.order);
        sort_in_place(&mut self.underlines, keys, |underline| (underline.order, 0));
        sort_in_place(&mut self.monochrome_sprites, keys, |sprite| {
            (sprite.order, sprite.tile.texture_id.index)
        });
        sort_in_place(&mut self.subpixel_sprites, keys, |sprite| {
            (sprite.order, sprite.tile.texture_id.index)
        });
        sort_in_place(&mut self.polychrome_sprites, keys, |sprite| {
            (sprite.order, sprite.tile.texture_id.index)
        });
        self.surfaces.sort_by_key(|surface| surface.order);
        self.native_views
            .sort_by_key(|native_view| native_view.order);
        self.keep_first_painted_native_views();

        // Sorting moved the sprites, so animations learn where theirs ended up.
        if !self.animations.is_empty() {
            for (index, sprite) in self.monochrome_sprites.iter().enumerate() {
                if let Some(animation) = self.animations.get_mut(sprite.animation.0 as usize) {
                    animation.sprite_index = index;
                }
            }
        }
    }

    /// Drops every occurrence of a native view but the one painted first,
    /// because a platform view can only be in one place.
    ///
    /// That is the occurrence whose hitbox takes the view's mouse input. It
    /// isn't always the first in the drawing order, which depends on what each
    /// occurrence overlaps.
    fn keep_first_painted_native_views(&mut self) {
        let native_views = &self.native_views;
        let is_repeated = native_views.iter().enumerate().any(|(index, native_view)| {
            native_views[..index]
                .iter()
                .any(|earlier| earlier.id == native_view.id)
        });
        if !is_repeated {
            return;
        }
        let mut first_painted: Vec<(NativeViewId, HitboxId)> = Vec::new();
        for operation in &self.paint_operations {
            if let PaintOperation::Primitive(Primitive::NativeView(native_view)) = operation
                && !first_painted.iter().any(|(id, _)| *id == native_view.id)
            {
                first_painted.push((native_view.id, native_view.hitbox_id));
            }
        }
        self.native_views
            .retain(|native_view| first_painted.contains(&(native_view.id, native_view.hitbox_id)));
    }

    #[cfg_attr(
        all(
            any(target_os = "linux", target_os = "freebsd"),
            not(any(feature = "x11", feature = "wayland"))
        ),
        allow(dead_code)
    )]
    pub fn batches(&self) -> impl Iterator<Item = PrimitiveBatch> + '_ {
        BatchIterator {
            shadows_start: 0,
            shadows_iter: self.shadows.iter().peekable(),
            quads_start: 0,
            quads_iter: self.quads.iter().peekable(),
            paths_start: 0,
            paths_iter: self.paths.iter().peekable(),
            underlines_start: 0,
            underlines_iter: self.underlines.iter().peekable(),
            monochrome_sprites_start: 0,
            monochrome_sprites_iter: self.monochrome_sprites.iter().peekable(),
            subpixel_sprites_start: 0,
            subpixel_sprites_iter: self.subpixel_sprites.iter().peekable(),
            polychrome_sprites_start: 0,
            polychrome_sprites_iter: self.polychrome_sprites.iter().peekable(),
            surfaces_start: 0,
            surfaces_iter: self.surfaces.iter().peekable(),
            native_views_start: 0,
            native_views_iter: self.native_views.iter().peekable(),
        }
    }
}

/// Records primitive vector lengths before painting a subtree, for post-paint scaling.
#[derive(Clone, Copy, Debug, Default)]
pub struct SceneCheckpoint {
    pub shadows: usize,
    pub quads: usize,
    pub paths: usize,
    pub underlines: usize,
    pub monochrome_sprites: usize,
    pub subpixel_sprites: usize,
    pub polychrome_sprites: usize,
    pub surfaces: usize,
    pub native_views: usize,
}

impl SceneCheckpoint {
    #[inline]
    fn add(self, rhs: Self) -> Self {
        Self {
            shadows: self.shadows + rhs.shadows,
            quads: self.quads + rhs.quads,
            paths: self.paths + rhs.paths,
            underlines: self.underlines + rhs.underlines,
            monochrome_sprites: self.monochrome_sprites + rhs.monochrome_sprites,
            subpixel_sprites: self.subpixel_sprites + rhs.subpixel_sprites,
            polychrome_sprites: self.polychrome_sprites + rhs.polychrome_sprites,
            surfaces: self.surfaces + rhs.surfaces,
            native_views: self.native_views + rhs.native_views,
        }
    }

    #[inline]
    fn sub(self, rhs: Self) -> Self {
        Self {
            shadows: self.shadows - rhs.shadows,
            quads: self.quads - rhs.quads,
            paths: self.paths - rhs.paths,
            underlines: self.underlines - rhs.underlines,
            monochrome_sprites: self.monochrome_sprites - rhs.monochrome_sprites,
            subpixel_sprites: self.subpixel_sprites - rhs.subpixel_sprites,
            polychrome_sprites: self.polychrome_sprites - rhs.polychrome_sprites,
            surfaces: self.surfaces - rhs.surfaces,
            native_views: self.native_views - rhs.native_views,
        }
    }
}

#[inline]
fn scale_point(
    p: Point<ScaledPixels>,
    pivot: Point<ScaledPixels>,
    k: f32,
    offset: Point<ScaledPixels>,
) -> Point<ScaledPixels> {
    Point {
        x: ScaledPixels(pivot.x.0 + (p.x.0 - pivot.x.0) * k + offset.x.0),
        y: ScaledPixels(pivot.y.0 + (p.y.0 - pivot.y.0) * k + offset.y.0),
    }
}

#[inline]
fn scale_bounds(
    b: Bounds<ScaledPixels>,
    pivot: Point<ScaledPixels>,
    k: f32,
    offset: Point<ScaledPixels>,
) -> Bounds<ScaledPixels> {
    Bounds {
        origin: scale_point(b.origin, pivot, k, offset),
        size: Size {
            width: ScaledPixels(b.size.width.0 * k),
            height: ScaledPixels(b.size.height.0 * k),
        },
    }
}

impl Scene {
    pub fn checkpoint(&self) -> SceneCheckpoint {
        SceneCheckpoint {
            shadows: self.shadows.len(),
            quads: self.quads.len(),
            paths: self.paths.len(),
            underlines: self.underlines.len(),
            monochrome_sprites: self.monochrome_sprites.len(),
            subpixel_sprites: self.subpixel_sprites.len(),
            polychrome_sprites: self.polychrome_sprites.len(),
            surfaces: self.surfaces.len(),
            native_views: self.native_views.len(),
        }
    }

    /// Scales all primitives appended after `cp`, around `pivot`, by factor `k`, and translates by `offset`.
    pub fn scale_since(
        &mut self,
        cp: SceneCheckpoint,
        pivot: Point<ScaledPixels>,
        k: f32,
        offset: Point<ScaledPixels>,
    ) {
        if (k - 1.0).abs() <= f32::EPSILON
            && offset.x.0.abs() <= f32::EPSILON
            && offset.y.0.abs() <= f32::EPSILON
        {
            return;
        }
        for q in &mut self.quads[cp.quads..] {
            q.bounds = scale_bounds(q.bounds, pivot, k, offset);
            q.content_mask.bounds = scale_bounds(q.content_mask.bounds, pivot, k, offset);
            q.corner_radii = q.corner_radii.map(|r| ScaledPixels(r.0 * k));
            q.border_widths = q.border_widths.map(|w| ScaledPixels(w.0 * k));
        }
        for s in &mut self.shadows[cp.shadows..] {
            s.bounds = scale_bounds(s.bounds, pivot, k, offset);
            s.content_mask.bounds = scale_bounds(s.content_mask.bounds, pivot, k, offset);
            s.corner_radii = s.corner_radii.map(|r| ScaledPixels(r.0 * k));
            s.shape_bounds = scale_bounds(s.shape_bounds, pivot, k, offset);
            s.shape_corner_radii = s.shape_corner_radii.map(|r| ScaledPixels(r.0 * k));
            s.blur_radius = ScaledPixels(s.blur_radius.0 * k);
        }
        for m in &mut self.monochrome_sprites[cp.monochrome_sprites..] {
            m.bounds = scale_bounds(m.bounds, pivot, k, offset);
            m.content_mask.bounds = scale_bounds(m.content_mask.bounds, pivot, k, offset);
        }
        for m in &mut self.subpixel_sprites[cp.subpixel_sprites..] {
            m.bounds = scale_bounds(m.bounds, pivot, k, offset);
            m.content_mask.bounds = scale_bounds(m.content_mask.bounds, pivot, k, offset);
        }
        for p in &mut self.polychrome_sprites[cp.polychrome_sprites..] {
            p.bounds = scale_bounds(p.bounds, pivot, k, offset);
            p.content_mask.bounds = scale_bounds(p.content_mask.bounds, pivot, k, offset);
            p.corner_radii = p.corner_radii.map(|r| ScaledPixels(r.0 * k));
        }
        for u in &mut self.underlines[cp.underlines..] {
            u.bounds = scale_bounds(u.bounds, pivot, k, offset);
            u.content_mask.bounds = scale_bounds(u.content_mask.bounds, pivot, k, offset);
            u.thickness = ScaledPixels(u.thickness.0 * k);
        }
        for path in &mut self.paths[cp.paths..] {
            path.scale_and_offset(pivot, k, offset);
        }
        for surface in &mut self.surfaces[cp.surfaces..] {
            surface.bounds = scale_bounds(surface.bounds, pivot, k, offset);
            surface.content_mask.bounds =
                scale_bounds(surface.content_mask.bounds, pivot, k, offset);
        }
        for nv in &mut self.native_views[cp.native_views..] {
            nv.bounds = scale_bounds(nv.bounds, pivot, k, offset);
            nv.content_mask.bounds = scale_bounds(nv.content_mask.bounds, pivot, k, offset);
        }
    }

    /// Multiplies opacity into all render-list primitives appended after `cp`, without
    /// modifying `primitive_log` so cached views can be replayed with their original colors.
    pub fn apply_opacity_since(&mut self, cp: SceneCheckpoint, opacity: f32) {
        let end = self.checkpoint();
        self.apply_opacity_range(cp, end, opacity);
    }

    pub(crate) fn apply_opacity_since_logged(
        &mut self,
        cp: SceneCheckpoint,
        log_cp: SceneCheckpoint,
        opacity: f32,
    ) {
        let factor = opacity.clamp(0.0, 1.0);
        if (factor - 1.0).abs() <= f32::EPSILON {
            return;
        }
        let end = self.checkpoint();
        let log_end = self.replay_checkpoint();
        self.apply_opacity_range(cp, end, factor);
        self.opacity_log.push(OpacityLogEntry {
            start: log_cp,
            end: log_end,
            opacity: factor,
        });
    }

    fn apply_opacity_range(
        &mut self,
        start: SceneCheckpoint,
        end: SceneCheckpoint,
        opacity: f32,
    ) {
        let factor = opacity.clamp(0.0, 1.0);
        if (factor - 1.0).abs() <= f32::EPSILON {
            return;
        }
        for q in &mut self.quads[start.quads..end.quads] {
            q.background = q.background.opacity(factor);
            q.border_color = q.border_color.opacity(factor);
        }
        for s in &mut self.shadows[start.shadows..end.shadows] {
            s.color = s.color.opacity(factor);
        }
        for path in &mut self.paths[start.paths..end.paths] {
            path.paint.color = path.paint.color.opacity(factor);
        }
        for u in &mut self.underlines[start.underlines..end.underlines] {
            u.color = u.color.opacity(factor);
        }
        for m in &mut self.monochrome_sprites[start.monochrome_sprites..end.monochrome_sprites] {
            m.color = m.color.opacity(factor);
            if m.animation != SpriteAnimationId::NONE
                && let Some(animation) = self.animations.get_mut(m.animation.0 as usize)
            {
                animation.base_color = animation.base_color.opacity(factor);
            }
        }
        for m in &mut self.subpixel_sprites[start.subpixel_sprites..end.subpixel_sprites] {
            m.color = m.color.opacity(factor);
        }
        for p in &mut self.polychrome_sprites[start.polychrome_sprites..end.polychrome_sprites] {
            p.opacity *= factor;
        }
        for nv in &mut self.native_views[start.native_views..end.native_views] {
            nv.background = nv.background.opacity(factor);
        }
    }
}

/// Sorts small `(key, index)` pairs instead of the primitives themselves, then moves each
/// primitive into place once. Primitives are large, so a comparison sort that shuffles them
/// directly spends most of its time copying. Ties keep insertion order, as `sort_by_key`
/// does, because the index is part of what is sorted.
fn sort_in_place<T: Copy>(
    primitives: &mut [T],
    keys: &mut Vec<(u64, u32)>,
    key: impl Fn(&T) -> (u32, u32),
) {
    if primitives.is_sorted_by_key(&key) {
        return;
    }
    keys.clear();
    keys.extend(primitives.iter().enumerate().map(|(index, primitive)| {
        let (major, minor) = key(primitive);
        ((major as u64) << 32 | minor as u64, index as u32)
    }));
    keys.sort_unstable();

    // `keys[target].1` is the source index for `target`. Follow each cycle of that
    // permutation, marking visited slots by pointing them at themselves.
    for start in 0..primitives.len() {
        if keys[start].1 as usize == start {
            continue;
        }
        let displaced = primitives[start];
        let mut target = start;
        loop {
            let source = keys[target].1 as usize;
            keys[target].1 = target as u32;
            if source == start {
                primitives[target] = displaced;
                break;
            }
            primitives[target] = primitives[source];
            target = source;
        }
    }
}

/// The depth step between consecutive quads in a frame with `quad_count` quads.
pub fn quad_depth_scale(quad_count: usize) -> f32 {
    let denominator = (quad_count.min((1 << 24) - 1) + 1).next_power_of_two();
    1.0 / denominator as f32
}

/// Maps a quad's index in [`Scene::quads`] to depth, with greater values closer.
pub fn quad_depth(quad_id: u32, scale: f32) -> f32 {
    ((quad_id + 1) as f32 * scale).min(1.0)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Default)]
#[cfg_attr(
    all(
        any(target_os = "linux", target_os = "freebsd"),
        not(any(feature = "x11", feature = "wayland"))
    ),
    allow(dead_code)
)]
pub(crate) enum PrimitiveKind {
    Shadow,
    #[default]
    Quad,
    Path,
    Underline,
    MonochromeSprite,
    SubpixelSprite,
    PolychromeSprite,
    Surface,
    NativeView,
}

impl PrimitiveKind {
    /// We guarantee that overlapping primitives are drawn in paint order.
    /// But, to improve GPU draw batching, the renderer sorts primitives that
    /// share a draw order by kind, then by atlas texture, and only then in
    /// paint order. So, a primitive can only share the draw order of the
    /// topmost primitive it overlaps if that primitive's kind is at most the
    /// one returned here. Otherwise, it needs a new draw order.
    fn max_shared_kind(self) -> Self {
        match self {
            Self::MonochromeSprite => Self::Underline,
            Self::SubpixelSprite => Self::MonochromeSprite,
            Self::PolychromeSprite => Self::SubpixelSprite,
            kind => kind,
        }
    }
}

pub(crate) enum PaintOperation {
    Primitive(Primitive),
    StartLayer,
    EndLayer,
}

#[derive(Clone)]
#[expect(missing_docs)]
pub enum Primitive {
    Shadow(Shadow),
    Quad(Quad),
    Path(PaintedPath),
    Underline(Underline),
    MonochromeSprite(MonochromeSprite),
    SubpixelSprite(SubpixelSprite),
    PolychromeSprite(PolychromeSprite),
    Surface(PaintSurface),
    NativeView(PaintNativeView),
}

#[expect(missing_docs)]
impl Primitive {
    pub(crate) fn kind(&self) -> PrimitiveKind {
        match self {
            Primitive::Shadow(_) => PrimitiveKind::Shadow,
            Primitive::Quad(_) => PrimitiveKind::Quad,
            Primitive::Path(_) => PrimitiveKind::Path,
            Primitive::Underline(_) => PrimitiveKind::Underline,
            Primitive::MonochromeSprite(_) => PrimitiveKind::MonochromeSprite,
            Primitive::SubpixelSprite(_) => PrimitiveKind::SubpixelSprite,
            Primitive::PolychromeSprite(_) => PrimitiveKind::PolychromeSprite,
            Primitive::Surface(_) => PrimitiveKind::Surface,
            Primitive::NativeView(_) => PrimitiveKind::NativeView,
        }
    }

    pub fn bounds(&self) -> &Bounds<ScaledPixels> {
        match self {
            Primitive::Shadow(shadow) => &shadow.bounds,
            Primitive::Quad(quad) => &quad.bounds,
            Primitive::Path(path) => &path.bounds,
            Primitive::Underline(underline) => &underline.bounds,
            Primitive::MonochromeSprite(sprite) => &sprite.bounds,
            Primitive::SubpixelSprite(sprite) => &sprite.bounds,
            Primitive::PolychromeSprite(sprite) => &sprite.bounds,
            Primitive::Surface(surface) => &surface.bounds,
            Primitive::NativeView(native_view) => &native_view.bounds,
        }
    }

    fn transformation(&self) -> TransformationMatrix {
        match self {
            Primitive::MonochromeSprite(sprite) => sprite.transformation,
            Primitive::SubpixelSprite(sprite) => sprite.transformation,
            _ => TransformationMatrix::unit(),
        }
    }

    fn clipped_bounds(&self) -> Bounds<ScaledPixels> {
        self.transformation()
            .transform_bounds(*self.bounds())
            .intersect(&self.content_mask().bounds)
    }

    pub fn content_mask(&self) -> &ContentMask<ScaledPixels> {
        match self {
            Primitive::Shadow(shadow) => &shadow.content_mask,
            Primitive::Quad(quad) => &quad.content_mask,
            Primitive::Path(path) => &path.paint.content_mask,
            Primitive::Underline(underline) => &underline.content_mask,
            Primitive::MonochromeSprite(sprite) => &sprite.content_mask,
            Primitive::SubpixelSprite(sprite) => &sprite.content_mask,
            Primitive::PolychromeSprite(sprite) => &sprite.content_mask,
            Primitive::Surface(surface) => &surface.content_mask,
            Primitive::NativeView(native_view) => &native_view.content_mask,
        }
    }
}

#[cfg_attr(
    all(
        any(target_os = "linux", target_os = "freebsd"),
        not(any(feature = "x11", feature = "wayland"))
    ),
    allow(dead_code)
)]
struct BatchIterator<'a> {
    shadows_start: usize,
    shadows_iter: Peekable<slice::Iter<'a, Shadow>>,
    quads_start: usize,
    quads_iter: Peekable<slice::Iter<'a, Quad>>,
    paths_start: usize,
    paths_iter: Peekable<slice::Iter<'a, PaintedPath>>,
    underlines_start: usize,
    underlines_iter: Peekable<slice::Iter<'a, Underline>>,
    monochrome_sprites_start: usize,
    monochrome_sprites_iter: Peekable<slice::Iter<'a, MonochromeSprite>>,
    subpixel_sprites_start: usize,
    subpixel_sprites_iter: Peekable<slice::Iter<'a, SubpixelSprite>>,
    polychrome_sprites_start: usize,
    polychrome_sprites_iter: Peekable<slice::Iter<'a, PolychromeSprite>>,
    surfaces_start: usize,
    surfaces_iter: Peekable<slice::Iter<'a, PaintSurface>>,
    native_views_start: usize,
    native_views_iter: Peekable<slice::Iter<'a, PaintNativeView>>,
}

impl<'a> Iterator for BatchIterator<'a> {
    type Item = PrimitiveBatch;

    fn next(&mut self) -> Option<Self::Item> {
        let mut orders_and_kinds = [
            (
                self.shadows_iter.peek().map(|s| s.order),
                PrimitiveKind::Shadow,
            ),
            (self.quads_iter.peek().map(|q| q.order), PrimitiveKind::Quad),
            (
                self.paths_iter.peek().map(|path| path.order),
                PrimitiveKind::Path,
            ),
            (
                self.underlines_iter.peek().map(|u| u.order),
                PrimitiveKind::Underline,
            ),
            (
                self.monochrome_sprites_iter.peek().map(|s| s.order),
                PrimitiveKind::MonochromeSprite,
            ),
            (
                self.subpixel_sprites_iter.peek().map(|s| s.order),
                PrimitiveKind::SubpixelSprite,
            ),
            (
                self.polychrome_sprites_iter.peek().map(|s| s.order),
                PrimitiveKind::PolychromeSprite,
            ),
            (
                self.surfaces_iter.peek().map(|s| s.order),
                PrimitiveKind::Surface,
            ),
            (
                self.native_views_iter
                    .peek()
                    .map(|native_view| native_view.order),
                PrimitiveKind::NativeView,
            ),
        ];
        orders_and_kinds.sort_by_key(|(order, kind)| (order.unwrap_or(u32::MAX), *kind));

        let first = orders_and_kinds[0];
        let second = orders_and_kinds[1];
        let (batch_kind, max_order_and_kind) = if first.0.is_some() {
            (first.1, (second.0.unwrap_or(u32::MAX), second.1))
        } else {
            return None;
        };

        match batch_kind {
            PrimitiveKind::Shadow => {
                let shadows_start = self.shadows_start;
                let mut shadows_end = shadows_start + 1;
                self.shadows_iter.next();
                while self
                    .shadows_iter
                    .next_if(|shadow| (shadow.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    shadows_end += 1;
                }
                self.shadows_start = shadows_end;
                Some(PrimitiveBatch::Shadows(shadows_start..shadows_end))
            }
            PrimitiveKind::Quad => {
                let quads_start = self.quads_start;
                let mut quads_end = quads_start + 1;
                self.quads_iter.next();
                while self
                    .quads_iter
                    .next_if(|quad| (quad.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    quads_end += 1;
                }
                self.quads_start = quads_end;
                Some(PrimitiveBatch::Quads(quads_start..quads_end))
            }
            PrimitiveKind::Path => {
                let paths_start = self.paths_start;
                let mut paths_end = paths_start + 1;
                self.paths_iter.next();
                while self
                    .paths_iter
                    .next_if(|path| (path.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    paths_end += 1;
                }
                self.paths_start = paths_end;
                Some(PrimitiveBatch::Paths(paths_start..paths_end))
            }
            PrimitiveKind::Underline => {
                let underlines_start = self.underlines_start;
                let mut underlines_end = underlines_start + 1;
                self.underlines_iter.next();
                while self
                    .underlines_iter
                    .next_if(|underline| (underline.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    underlines_end += 1;
                }
                self.underlines_start = underlines_end;
                Some(PrimitiveBatch::Underlines(underlines_start..underlines_end))
            }
            PrimitiveKind::MonochromeSprite => {
                let texture_id = self.monochrome_sprites_iter.peek().unwrap().tile.texture_id;
                let sprites_start = self.monochrome_sprites_start;
                let mut sprites_end = sprites_start + 1;
                self.monochrome_sprites_iter.next();
                while self
                    .monochrome_sprites_iter
                    .next_if(|sprite| {
                        (sprite.order, batch_kind) < max_order_and_kind
                            && sprite.tile.texture_id == texture_id
                    })
                    .is_some()
                {
                    sprites_end += 1;
                }
                self.monochrome_sprites_start = sprites_end;
                Some(PrimitiveBatch::MonochromeSprites {
                    texture_id,
                    range: sprites_start..sprites_end,
                })
            }
            PrimitiveKind::SubpixelSprite => {
                let texture_id = self.subpixel_sprites_iter.peek().unwrap().tile.texture_id;
                let sprites_start = self.subpixel_sprites_start;
                let mut sprites_end = sprites_start + 1;
                self.subpixel_sprites_iter.next();
                while self
                    .subpixel_sprites_iter
                    .next_if(|sprite| {
                        (sprite.order, batch_kind) < max_order_and_kind
                            && sprite.tile.texture_id == texture_id
                    })
                    .is_some()
                {
                    sprites_end += 1;
                }
                self.subpixel_sprites_start = sprites_end;
                Some(PrimitiveBatch::SubpixelSprites {
                    texture_id,
                    range: sprites_start..sprites_end,
                })
            }
            PrimitiveKind::PolychromeSprite => {
                let texture_id = self.polychrome_sprites_iter.peek().unwrap().tile.texture_id;
                let sprites_start = self.polychrome_sprites_start;
                let mut sprites_end = sprites_start + 1;
                self.polychrome_sprites_iter.next();
                while self
                    .polychrome_sprites_iter
                    .next_if(|sprite| {
                        (sprite.order, batch_kind) < max_order_and_kind
                            && sprite.tile.texture_id == texture_id
                    })
                    .is_some()
                {
                    sprites_end += 1;
                }
                self.polychrome_sprites_start = sprites_end;
                Some(PrimitiveBatch::PolychromeSprites {
                    texture_id,
                    range: sprites_start..sprites_end,
                })
            }
            PrimitiveKind::Surface => {
                let surfaces_start = self.surfaces_start;
                let mut surfaces_end = surfaces_start + 1;
                self.surfaces_iter.next();
                while self
                    .surfaces_iter
                    .next_if(|surface| (surface.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    surfaces_end += 1;
                }
                self.surfaces_start = surfaces_end;
                Some(PrimitiveBatch::Surfaces(surfaces_start..surfaces_end))
            }
            PrimitiveKind::NativeView => {
                let native_views_start = self.native_views_start;
                let mut native_views_end = native_views_start + 1;
                self.native_views_iter.next();
                while self
                    .native_views_iter
                    .next_if(|native_view| (native_view.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    native_views_end += 1;
                }
                self.native_views_start = native_views_end;
                Some(PrimitiveBatch::NativeViews(
                    native_views_start..native_views_end,
                ))
            }
        }
    }
}

#[derive(Debug)]
#[cfg_attr(
    all(
        any(target_os = "linux", target_os = "freebsd"),
        not(any(feature = "x11", feature = "wayland"))
    ),
    allow(dead_code)
)]
#[allow(missing_docs)]
pub enum PrimitiveBatch {
    Shadows(Range<usize>),
    Quads(Range<usize>),
    Paths(Range<usize>),
    Underlines(Range<usize>),
    MonochromeSprites {
        texture_id: AtlasTextureId,
        range: Range<usize>,
    },
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    SubpixelSprites {
        texture_id: AtlasTextureId,
        range: Range<usize>,
    },
    PolychromeSprites {
        texture_id: AtlasTextureId,
        range: Range<usize>,
    },
    Surfaces(Range<usize>),
    NativeViews(Range<usize>),
}

impl PrimitiveBatch {
    #[expect(missing_docs)]
    pub fn label(&self) -> String {
        match self {
            Self::Shadows(range) => format!("shadows ({})", range.len()),
            Self::Quads(range) => format!("quads ({})", range.len()),
            Self::Paths(range) => format!("paths ({})", range.len()),
            Self::Underlines(range) => format!("underlines ({})", range.len()),
            Self::MonochromeSprites { texture_id, range } => {
                format!(
                    "monochrome sprites ({}) on atlas {}",
                    range.len(),
                    texture_id.index
                )
            }
            Self::SubpixelSprites { texture_id, range } => {
                format!(
                    "subpixel sprites ({}) on atlas {}",
                    range.len(),
                    texture_id.index
                )
            }
            Self::PolychromeSprites { texture_id, range } => {
                format!(
                    "polychrome sprites ({}) on atlas {}",
                    range.len(),
                    texture_id.index
                )
            }
            Self::Surfaces(range) => format!("surfaces ({})", range.len()),
            Self::NativeViews(range) => format!("native views ({})", range.len()),
        }
    }
}

#[derive(Default, Debug, Copy, Clone)]
#[repr(C)]
#[expect(missing_docs)]
pub struct Quad {
    pub order: DrawOrder,
    pub border_style: BorderStyle,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub background: Background,
    pub border_color: Hsla,
    pub corner_radii: Corners<ScaledPixels>,
    pub border_widths: Edges<ScaledPixels>,
}

impl From<Quad> for Primitive {
    fn from(quad: Quad) -> Self {
        Primitive::Quad(quad)
    }
}

#[derive(Debug, Copy, Clone)]
#[repr(C)]
#[expect(missing_docs)]
pub struct Underline {
    pub order: DrawOrder,
    pub pad: u32, // align to 8 bytes
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub color: Hsla,
    pub thickness: ScaledPixels,
    pub wavy: PaddedBool32,
}

impl From<Underline> for Primitive {
    fn from(underline: Underline) -> Self {
        Primitive::Underline(underline)
    }
}

#[derive(Debug, Copy, Clone)]
#[repr(C)]
#[expect(missing_docs)]
pub struct Shadow {
    pub order: DrawOrder,
    pub blur_radius: ScaledPixels,
    pub bounds: Bounds<ScaledPixels>,
    pub corner_radii: Corners<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub color: Hsla,
    pub shape_bounds: Bounds<ScaledPixels>,
    pub shape_corner_radii: Corners<ScaledPixels>,
    pub inset: PaddedBool32,
    pub pad: u32, // align to 8 bytes
}

impl From<Shadow> for Primitive {
    fn from(shadow: Shadow) -> Self {
        Primitive::Shadow(shadow)
    }
}

/// The style of a border.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[repr(C)]
pub enum BorderStyle {
    /// A solid border.
    #[default]
    Solid = 0,
    /// A dashed border.
    Dashed = 1,
}

/// A data type representing a 2 dimensional transformation that can be applied to an element.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct TransformationMatrix {
    /// 2x2 matrix containing rotation and scale,
    /// stored row-major
    pub rotation_scale: [[f32; 2]; 2],
    /// translation vector
    pub translation: [f32; 2],
}

impl Eq for TransformationMatrix {}

impl TransformationMatrix {
    /// The unit matrix, has no effect.
    pub fn unit() -> Self {
        Self {
            rotation_scale: [[1.0, 0.0], [0.0, 1.0]],
            translation: [0.0, 0.0],
        }
    }

    /// Move the origin by a given point
    pub fn translate(self, point: Point<ScaledPixels>) -> Self {
        self.compose(Self {
            rotation_scale: [[1.0, 0.0], [0.0, 1.0]],
            translation: [point.x.0, point.y.0],
        })
    }

    /// Clockwise rotation in radians around the origin
    pub fn rotate(self, angle: Radians) -> Self {
        self.compose(Self {
            rotation_scale: [
                [angle.0.cos(), -angle.0.sin()],
                [angle.0.sin(), angle.0.cos()],
            ],
            translation: [0.0, 0.0],
        })
    }

    /// Scale around the origin
    pub fn scale(self, size: Size<f32>) -> Self {
        self.compose(Self {
            rotation_scale: [[size.width, 0.0], [0.0, size.height]],
            translation: [0.0, 0.0],
        })
    }

    /// Perform matrix multiplication with another transformation
    /// to produce a new transformation that is the result of
    /// applying both transformations: first, `other`, then `self`.
    #[inline]
    pub fn compose(self, other: TransformationMatrix) -> TransformationMatrix {
        if other == Self::unit() {
            return self;
        }
        // Perform matrix multiplication
        TransformationMatrix {
            rotation_scale: [
                [
                    self.rotation_scale[0][0] * other.rotation_scale[0][0]
                        + self.rotation_scale[0][1] * other.rotation_scale[1][0],
                    self.rotation_scale[0][0] * other.rotation_scale[0][1]
                        + self.rotation_scale[0][1] * other.rotation_scale[1][1],
                ],
                [
                    self.rotation_scale[1][0] * other.rotation_scale[0][0]
                        + self.rotation_scale[1][1] * other.rotation_scale[1][0],
                    self.rotation_scale[1][0] * other.rotation_scale[0][1]
                        + self.rotation_scale[1][1] * other.rotation_scale[1][1],
                ],
            ],
            translation: [
                self.translation[0]
                    + self.rotation_scale[0][0] * other.translation[0]
                    + self.rotation_scale[0][1] * other.translation[1],
                self.translation[1]
                    + self.rotation_scale[1][0] * other.translation[0]
                    + self.rotation_scale[1][1] * other.translation[1],
            ],
        }
    }

    /// The smallest bounds that contain `bounds` once it is transformed.
    pub(crate) fn transform_bounds(&self, bounds: Bounds<ScaledPixels>) -> Bounds<ScaledPixels> {
        if *self == Self::unit() {
            return bounds;
        }
        let [[xx, xy], [yx, yy]] = self.rotation_scale;
        let [translate_x, translate_y] = self.translation;
        let corners = [
            bounds.origin,
            bounds.top_right(),
            bounds.bottom_left(),
            bounds.bottom_right(),
        ]
        .map(|corner| {
            Point::new(
                ScaledPixels(xx * corner.x.0 + xy * corner.y.0 + translate_x),
                ScaledPixels(yx * corner.x.0 + yy * corner.y.0 + translate_y),
            )
        });
        let [first, rest @ ..] = corners;
        let top_left = rest.iter().fold(first, |min, corner| min.min(corner));
        let bottom_right = rest.iter().fold(first, |max, corner| max.max(corner));
        Bounds::from_corners(top_left, bottom_right)
    }

    /// Apply transformation to a point, mainly useful for debugging
    pub fn apply(&self, point: Point<Pixels>) -> Point<Pixels> {
        let input = [point.x.0, point.y.0];
        let mut output = self.translation;
        for (i, output_cell) in output.iter_mut().enumerate() {
            for (k, input_cell) in input.iter().enumerate() {
                *output_cell += self.rotation_scale[i][k] * *input_cell;
            }
        }
        Point::new(output[0].into(), output[1].into())
    }
}

impl Default for TransformationMatrix {
    fn default() -> Self {
        Self::unit()
    }
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
#[expect(missing_docs)]
pub struct MonochromeSprite {
    pub order: DrawOrder,
    pub animation: SpriteAnimationId,
    pub tile: AtlasTile,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub color: Hsla,
    pub transformation: TransformationMatrix,
}

/// Refers to an animation of the scene a sprite is inserted into.
///
/// A single `u32` so it fits the sprite's existing padding and leaves the
/// instance layout unchanged on every backend; renderers ignore it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct SpriteAnimationId(u32);

impl SpriteAnimationId {
    /// No animation.
    pub const NONE: Self = Self(u32::MAX);
}

impl Default for SpriteAnimationId {
    fn default() -> Self {
        Self::NONE
    }
}

/// A [`TimedTransformation`] the window applies to a sprite right before
/// every present, so the scene can be presented again without being redrawn.
#[derive(Copy, Clone, Debug)]
pub(crate) struct SpriteAnimation {
    transformation: TimedTransformation,
    center: Point<Pixels>,
    scale_factor: f32,
    base_color: Hsla,
    sprite_index: usize,
}

impl SpriteAnimation {
    pub(crate) fn new(
        transformation: TimedTransformation,
        center: Point<Pixels>,
        scale_factor: f32,
    ) -> Self {
        Self {
            transformation,
            center,
            scale_factor,
            base_color: Hsla::default(),
            sprite_index: usize::MAX,
        }
    }
}

impl From<MonochromeSprite> for Primitive {
    fn from(sprite: MonochromeSprite) -> Self {
        Primitive::MonochromeSprite(sprite)
    }
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
#[expect(missing_docs)]
pub struct SubpixelSprite {
    pub order: DrawOrder,
    pub pad: u32, // align to 8 bytes
    pub tile: AtlasTile,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub color: Hsla,
    pub transformation: TransformationMatrix,
}

impl From<SubpixelSprite> for Primitive {
    fn from(sprite: SubpixelSprite) -> Self {
        Primitive::SubpixelSprite(sprite)
    }
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
#[expect(missing_docs)]
pub struct PolychromeSprite {
    pub order: DrawOrder,
    pub pad: u32,
    pub tile: AtlasTile,
    pub grayscale: PaddedBool32,
    pub opacity: f32,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub corner_radii: Corners<ScaledPixels>,
}

impl From<PolychromeSprite> for Primitive {
    fn from(sprite: PolychromeSprite) -> Self {
        Primitive::PolychromeSprite(sprite)
    }
}

#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct PaintSurface {
    pub order: DrawOrder,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    pub image_buffer: objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>,
}

impl From<PaintSurface> for Primitive {
    fn from(surface: PaintSurface) -> Self {
        Primitive::Surface(surface)
    }
}

/// Where a platform view shows through the scene.
///
/// The view sits beneath the window's rendered content, so the renderer
/// erases everything painted earlier within these bounds, and everything
/// painted later covers the view. The view is therefore treated as opaque.
#[derive(Clone, Copy, Debug)]
pub struct PaintNativeView {
    /// The view's position among the scene's other primitives.
    pub order: DrawOrder,
    /// The view these bounds belong to.
    pub id: NativeViewId,
    /// The hitbox that decides whether a mouse position reaches the view.
    pub hitbox_id: HitboxId,
    /// Where the view is laid out, before clipping.
    pub bounds: Bounds<ScaledPixels>,
    /// The clip applied to the view.
    pub content_mask: ContentMask<ScaledPixels>,
    /// The color to show where the view has not caught up with these bounds,
    /// or a transparent color for none.
    pub background: Hsla,
}

impl From<PaintNativeView> for Primitive {
    fn from(native_view: PaintNativeView) -> Self {
        Primitive::NativeView(native_view)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
#[expect(missing_docs)]
pub struct PathCurve {
    pub p0: Point<f32>,
    pub p1: Point<f32>,
    pub a: Point<f32>,
    pub b: Point<f32>,
    pub sign: f32,
    pub pad: u32, // align to 8 bytes
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
#[expect(missing_docs)]
pub struct PathPaint {
    /// The path's bounds, in device pixels.
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub color: Background,
    pub even_odd: PaddedBool32,
    pub pad: u32, // align to 8 bytes
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
#[expect(missing_docs)]
pub struct PathTile {
    pub paint: u32,
    pub curve_start: u32,
    pub curve_count: u32,
    pub backdrop: i32,
    pub top_left: Point<f32>,
    pub bottom_right: Point<f32>,
    pub reference: Point<f32>,
    pub curves_top_left: Point<f32>,
    pub curves_bottom_right: Point<f32>,
}

#[derive(Clone, Debug)]
#[expect(missing_docs)]
pub struct PaintedPath {
    order: DrawOrder,
    bounds: Bounds<ScaledPixels>,
    tiles: Rc<PathTiles>,
    paint: PathPaint,
}

#[expect(missing_docs)]
impl PaintedPath {
    /// Bins `path` into tiles, to be filled with `color` within `content_mask`.
    pub fn new(
        path: Path,
        scale_factor: f32,
        content_mask: ContentMask<Pixels>,
        color: Background,
    ) -> Self {
        let content_mask = content_mask.scale(scale_factor);
        let mut tiles = path.bin(scale_factor);
        tiles.retain_visible(content_mask.bounds);
        let paint = PathPaint {
            bounds: tiles.bounds(),
            content_mask,
            color,
            even_odd: path.even_odd().into(),
            pad: 0,
        };
        Self {
            order: 0,
            bounds: tiles.painted_bounds(),
            tiles: Rc::new(tiles),
            paint,
        }
    }

    pub fn tile_count(&self) -> usize {
        self.tiles.tiles().len()
    }

    pub fn append_to(
        &self,
        paints: &mut Vec<PathPaint>,
        curves: &mut Vec<PathCurve>,
        tiles: &mut Vec<PathTile>,
    ) {
        let paint_index = paints.len() as u32;
        let curve_start = curves.len() as u32;
        paints.push(self.paint);
        curves.extend_from_slice(self.tiles.curves());
        tiles.extend(self.tiles.tiles().iter().map(|tile| PathTile {
            paint: paint_index,
            curve_start: curve_start + tile.curve_start,
            ..*tile
        }));
    }

    /// Scales path bounds, content mask, and tile/curve geometry around `pivot` by `k`
    /// and translates by `offset`. Clones `tiles` on write so `primitive_log` stays unscaled.
    pub(crate) fn scale_and_offset(
        &mut self,
        pivot: Point<ScaledPixels>,
        k: f32,
        offset: Point<ScaledPixels>,
    ) {
        self.bounds = scale_bounds(self.bounds, pivot, k, offset);
        self.paint.bounds = scale_bounds(self.paint.bounds, pivot, k, offset);
        self.paint.content_mask.bounds =
            scale_bounds(self.paint.content_mask.bounds, pivot, k, offset);
        Rc::make_mut(&mut self.tiles).scale_and_offset(pivot, k, offset);
    }
}

impl From<PaintedPath> for Primitive {
    fn from(path: PaintedPath) -> Self {
        Primitive::Path(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{point, size};

    fn square(x: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: point(ScaledPixels(x), ScaledPixels(0.)),
            size: size(ScaledPixels(10.), ScaledPixels(10.)),
        }
    }

    fn quad(x: f32) -> Quad {
        Quad {
            bounds: square(x),
            content_mask: ContentMask { bounds: square(x) },
            ..Default::default()
        }
    }

    fn underline(x: f32) -> Underline {
        Underline {
            order: 0,
            pad: 0,
            bounds: square(x),
            content_mask: ContentMask { bounds: square(x) },
            color: Hsla::default(),
            thickness: ScaledPixels(1.),
            wavy: false.into(),
        }
    }

    fn batch_labels(scene: &mut Scene) -> Vec<String> {
        scene.finish();
        scene.batches().map(|batch| batch.label()).collect()
    }

    #[test]
    fn a_native_view_in_a_layer_is_covered_by_what_the_layer_paints_after_it() {
        let mut scene = Scene::default();
        scene.push_layer();
        scene.insert_primitive(quad(0.));
        scene.insert_primitive(PaintNativeView {
            order: 0,
            id: NativeViewId::for_test(1),
            hitbox_id: HitboxId::placeholder(),
            bounds: square(0.),
            content_mask: ContentMask { bounds: square(0.) },
            background: Hsla::default(),
        });
        scene.insert_primitive(quad(0.));
        // A quad beside the view shares nothing with it, so it isn't held back.
        scene.insert_primitive(quad(20.));
        scene.pop_layer();
        assert_eq!(
            batch_labels(&mut scene),
            ["quads (1)", "native views (1)", "quads (2)"]
        );
    }

    #[test]
    fn a_native_view_painted_twice_is_kept_where_it_was_painted_first() {
        let native_view = |hitbox_id: HitboxId, x: f32| PaintNativeView {
            order: 0,
            id: NativeViewId::for_test(1),
            hitbox_id,
            bounds: square(x),
            content_mask: ContentMask { bounds: square(x) },
            background: Hsla::default(),
        };
        let first_hitbox = HitboxId::placeholder();
        let second_hitbox = first_hitbox.next();
        let mut scene = Scene::default();
        // The quad can't be drawn with the underline it covers, so the first
        // occurrence, painted over both, is drawn after the second, which
        // overlaps nothing.
        scene.insert_primitive(underline(0.));
        scene.insert_primitive(quad(0.));
        scene.insert_primitive(native_view(first_hitbox, 0.));
        scene.insert_primitive(native_view(second_hitbox, 20.));
        scene.finish();

        let shown = scene
            .native_views
            .iter()
            .map(|native_view| native_view.bounds)
            .collect::<Vec<_>>();
        assert_eq!(shown, [square(0.)]);
    }

    #[test]
    fn layers_are_drawn_in_paint_order() {
        // A quad painted after a layer goes above it.
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0.));
        scene.push_layer();
        scene.insert_primitive(underline(0.));
        scene.insert_primitive(underline(5.));
        scene.pop_layer();
        scene.insert_primitive(quad(5.));
        assert_eq!(
            batch_labels(&mut scene),
            ["quads (1)", "underlines (2)", "quads (1)"]
        );

        // A layer goes above the layer painted before it.
        let mut scene = Scene::default();
        scene.push_layer();
        scene.insert_primitive(underline(0.));
        scene.pop_layer();
        scene.push_layer();
        scene.insert_primitive(quad(5.));
        scene.pop_layer();
        assert_eq!(batch_labels(&mut scene), ["underlines (1)", "quads (1)"]);
    }

    #[test]
    fn nested_layers_are_drawn_above_their_parents() {
        // A layer has one draw order, so what it paints after a nested layer
        // still goes below that layer.
        let mut scene = Scene::default();
        scene.push_layer();
        scene.insert_primitive(underline(0.));
        scene.push_layer();
        scene.insert_primitive(quad(5.));
        scene.pop_layer();
        scene.insert_primitive(underline(5.));
        scene.pop_layer();
        assert_eq!(batch_labels(&mut scene), ["underlines (2)", "quads (1)"]);

        // The same holds when the nested layer shares its parent's order.
        let mut scene = Scene::default();
        scene.push_layer();
        scene.insert_primitive(quad(0.));
        scene.push_layer();
        scene.insert_primitive(quad(5.));
        scene.pop_layer();
        scene.insert_primitive(quad(8.));
        scene.pop_layer();
        assert_eq!(batch_labels(&mut scene), ["quads (3)"]);
        assert_eq!(
            scene
                .quads
                .iter()
                .map(|quad| quad.bounds)
                .collect::<Vec<_>>(),
            [square(0.), square(8.), square(5.)]
        );

        // A layer goes above the layers nested in the layer before it.
        let mut scene = Scene::default();
        scene.push_layer();
        scene.push_layer();
        scene.insert_primitive(underline(0.));
        scene.pop_layer();
        scene.pop_layer();
        scene.push_layer();
        scene.insert_primitive(quad(5.));
        scene.pop_layer();
        assert_eq!(batch_labels(&mut scene), ["underlines (1)", "quads (1)"]);
    }
}
