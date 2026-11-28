//! Native materials on iOS: each material scope is hosted in a UIKit effect
//! view, and the GPU content around and inside it is drawn into Metal layers
//! stacked with those views, in scene order.

use anyhow::{Context as _, Result};
use gpui::{
    Bounds, DrawOrder, Pixels, Point, Rgba, Scene, WindowAppearance,
    native_material::{MaterialStyle, NativeMaterial},
};
use gpui_apple::metal_renderer::MetalRenderer;
use objc2::{MainThreadMarker, MainThreadOnly, Message, rc::Retained, runtime::AnyClass};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_quartz_core::{CALayer, CAMetalLayer, CAShapeLayer, CATransaction};
use objc2_ui_kit::{
    UIBlurEffect, UIBlurEffectStyle, UIColor, UICornerConfiguration, UICornerRadius,
    UIGlassContainerEffect, UIGlassEffect, UIGlassEffectStyle, UITraitEnvironment,
    UIUserInterfaceStyle, UIView, UIVisualEffect, UIVisualEffectView,
};
use std::rc::Rc;

/// What a material is drawn with, and the parameters it was last given.
#[derive(Clone, Copy, PartialEq)]
enum Effect {
    Glass {
        clear: bool,
        tint: Option<Rgba>,
        interactive: bool,
    },
    Group {
        spacing: f32,
    },
    Blur,
}

impl Effect {
    fn of(style: MaterialStyle) -> Self {
        match style {
            MaterialStyle::Glass {
                clear,
                tint,
                interactive,
                ..
            } if glass_available() => Self::Glass {
                clear,
                tint: tint.map(Rgba::from),
                interactive,
            },
            MaterialStyle::Group { spacing } if glass_available() => Self::Group {
                spacing: f32::from(spacing),
            },
            _ => Self::Blur,
        }
    }

    fn make(self, mtm: MainThreadMarker) -> Option<Retained<UIVisualEffect>> {
        match self {
            Self::Glass {
                clear,
                tint,
                interactive,
            } => {
                let effect = UIGlassEffect::effectWithStyle(
                    if clear {
                        UIGlassEffectStyle::Clear
                    } else {
                        UIGlassEffectStyle::Regular
                    },
                    mtm,
                );
                effect.setInteractive(interactive);
                let tint = tint.map(|color| {
                    UIColor::colorWithRed_green_blue_alpha(
                        color.r as f64,
                        color.g as f64,
                        color.b as f64,
                        color.a as f64,
                    )
                });
                effect.setTintColor(tint.as_deref());
                Some(Retained::into_super(effect))
            }
            Self::Group { spacing } => {
                let effect = UIGlassContainerEffect::new(mtm);
                effect.setSpacing(spacing as f64);
                Some(Retained::into_super(effect))
            }
            Self::Blur => Some(Retained::into_super(UIBlurEffect::effectWithStyle(
                UIBlurEffectStyle::SystemMaterial,
                mtm,
            ))),
        }
    }
}

/// Liquid Glass exists from iOS 26.
fn glass_available() -> bool {
    AnyClass::get(c"UIGlassEffect").is_some()
}

fn rect(bounds: Bounds<Pixels>) -> CGRect {
    CGRect::new(
        CGPoint::new(f64::from(bounds.origin.x), f64::from(bounds.origin.y)),
        CGSize::new(f64::from(bounds.size.width), f64::from(bounds.size.height)),
    )
}

/// A view that lays out nothing and takes no touches: the GPUI view under
/// the composition receives them all.
fn plain_view(mtm: MainThreadMarker) -> Retained<UIView> {
    let view = UIView::new(mtm);
    view.setUserInteractionEnabled(false);
    view.setAutoresizesSubviews(false);
    view
}

struct MaterialHost {
    source: NativeMaterial,
    /// Clips to the scene's content mask; owns the material's opacity.
    clip: Retained<UIView>,
    view: Retained<UIVisualEffectView>,
    effect: Effect,
}

impl MaterialHost {
    fn new(source: &NativeMaterial, mtm: MainThreadMarker) -> Self {
        let clip = plain_view(mtm);
        clip.setClipsToBounds(true);
        let effect = Effect::of(source.style);
        let view = UIVisualEffectView::initWithEffect(
            UIVisualEffectView::alloc(mtm),
            effect.make(mtm).as_deref(),
        );
        view.setUserInteractionEnabled(false);
        view.contentView().setUserInteractionEnabled(false);
        clip.addSubview(&view);
        Self {
            source: source.clone(),
            clip,
            view,
            effect,
        }
    }

    fn update(
        &mut self,
        source: &NativeMaterial,
        scale: f32,
        parent_origin: Point<Pixels>,
        mtm: MainThreadMarker,
        changed: &Rc<dyn Fn()>,
    ) {
        let bounds = source.bounds.map(|value| gpui::px(value.0 / scale));
        let mask = source
            .content_mask
            .bounds
            .map(|value| gpui::px(value.0 / scale));
        self.clip
            .setFrame(rect(Bounds::new(mask.origin - parent_origin, mask.size)));
        self.clip.setAlpha(source.opacity as f64);
        let path = gpui_apple::clip_path::rounded(source.content_mask, mask.origin, scale);
        let shape = CAShapeLayer::new();
        shape.setPath(Some(&path));
        // SAFETY: the mask is a new layer, not an ancestor of the clipped layer.
        unsafe { self.clip.layer().setMask(Some(&shape)) };

        self.view
            .setFrame(rect(Bounds::new(bounds.origin - mask.origin, bounds.size)));
        let effect = Effect::of(source.style);
        if effect != self.effect {
            self.view.setEffect(effect.make(mtm).as_deref());
            self.effect = effect;
        }
        let radius = match source.style {
            MaterialStyle::Glass { corner_radius, .. }
            | MaterialStyle::Popover { corner_radius } => f64::from(corner_radius),
            MaterialStyle::Group { .. } => 0.,
        };
        self.view
            .setCornerConfiguration(&UICornerConfiguration::configurationWithRadius(
                &UICornerRadius::fixedRadius(radius),
            ));
        if matches!(effect, Effect::Blur) {
            self.view.layer().setCornerRadius(radius);
            self.view.setClipsToBounds(true);
        }

        // The foreground drawn on the material follows the appearance UIKit
        // gives the effect's content.
        // SAFETY: a trait collection UIKit hands out is read on the main thread.
        let style = unsafe {
            self.view
                .contentView()
                .traitCollection()
                .userInterfaceStyle()
        };
        let appearance = match style {
            UIUserInterfaceStyle::Dark => WindowAppearance::Dark,
            _ => WindowAppearance::Light,
        };
        if source.state.set_appearance(appearance) {
            changed();
        }
        self.source = source.clone();
    }
}

impl Drop for MaterialHost {
    fn drop(&mut self) {
        self.clip.removeFromSuperview();
    }
}

struct Overlay {
    view: Retained<UIView>,
    layer: Retained<CAMetalLayer>,
}

pub(crate) struct Compositor {
    root: Retained<UIView>,
    materials: Vec<MaterialHost>,
    overlays: Vec<Overlay>,
    changed: Rc<dyn Fn()>,
}

struct Frame<'a> {
    parent: &'a UIView,
    renderer: &'a mut MetalRenderer,
    scene: &'a Scene,
    scale: f32,
    mtm: MainThreadMarker,
    base: &'a CAMetalLayer,
    materials: Vec<usize>,
    overlays: usize,
}

impl Compositor {
    /// `changed` asks for another frame, when a material's foreground
    /// appearance changes.
    pub(crate) fn new(parent: &UIView, changed: Rc<dyn Fn()>, mtm: MainThreadMarker) -> Self {
        let root = plain_view(mtm);
        parent.addSubview(&root);
        Self {
            root,
            materials: Vec::new(),
            overlays: Vec::new(),
            changed,
        }
    }

    /// Takes the composition down, for a scene with no native materials.
    pub(crate) fn clear(&mut self) {
        self.root.setHidden(true);
        for view in self.root.subviews() {
            view.removeFromSuperview();
        }
        self.materials.clear();
        self.overlays.clear();
    }

    pub(crate) fn draw(
        &mut self,
        parent: &UIView,
        renderer: &mut MetalRenderer,
        scene: &Scene,
        scale: f32,
    ) -> Result<()> {
        anyhow::ensure!(
            scale.is_finite() && scale > 0.,
            "invalid native composition scale"
        );
        anyhow::ensure!(
            scene.backdrop_blurs.is_empty(),
            "backdrop sampling across native views is unavailable"
        );
        anyhow::ensure!(
            scene.native_views.is_empty(),
            "native views are unavailable on iOS"
        );
        scene.check_native_materials()?;
        let mtm =
            MainThreadMarker::new().context("native composition must run on the main thread")?;
        let base = renderer
            .layer()
            .context("native composition requires a window renderer")?
            .retain();
        let previous_transaction = renderer.presents_with_transaction();
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        renderer.set_presents_with_transaction(true);
        self.root.setFrame(parent.bounds());
        self.root.setHidden(false);
        let mut frame = Frame {
            parent,
            renderer,
            scene,
            scale,
            mtm,
            base: &base,
            materials: Vec::new(),
            overlays: 0,
        };
        let root = self.root.clone();
        let result = self.draw_scope(None, &root, Point::default(), &mut frame);
        if result.is_ok() {
            self.overlays.truncate(frame.overlays);
            for index in (0..self.materials.len()).rev() {
                if !frame.materials.contains(&index) {
                    self.materials.remove(index);
                }
            }
        }
        CATransaction::commit();
        frame
            .renderer
            .set_presents_with_transaction(previous_transaction);
        result
    }

    /// Arranges `target`'s subviews: the GPU content of `scope` between its
    /// child materials, each followed by its own scope.
    fn draw_scope(
        &mut self,
        scope: Option<usize>,
        target: &UIView,
        origin: Point<Pixels>,
        frame: &mut Frame<'_>,
    ) -> Result<()> {
        let scene = frame.scene;
        let scale = frame.scale;
        let mtm = frame.mtm;
        let mut start = scope.map_or(0, |index| scene.native_materials[index].order + 1);
        let end = scope.map(|index| scene.native_materials[index].end_order);
        let mut children: Vec<_> = scene
            .native_materials
            .iter()
            .enumerate()
            .filter(|(_, material)| material.parent == scope)
            .map(|(index, material)| (material.order, index))
            .collect();
        children.sort_by_key(|(order, _)| *order);
        let mut arranged = Vec::new();
        let mut base_pending = scope.is_none();
        for (order, index) in children {
            self.draw_gpu(
                start,
                Some(order),
                &mut base_pending,
                origin,
                frame,
                &mut arranged,
            )?;
            let source = &scene.native_materials[index];
            let slot = match self.materials.iter().position(|material| {
                material.source.id == source.id
                    && std::mem::discriminant(&material.source.style)
                        == std::mem::discriminant(&source.style)
            }) {
                Some(slot) => slot,
                None => {
                    self.materials.push(MaterialHost::new(source, mtm));
                    self.materials.len() - 1
                }
            };
            frame.materials.push(slot);
            let changed = self.changed.clone();
            let host = &mut self.materials[slot];
            host.update(source, scale, origin, mtm, &changed);
            let content = host.view.contentView();
            let clip = host.clip.clone();
            let child_origin = source.bounds.origin.map(|value| gpui::px(value.0 / scale));
            self.draw_scope(Some(index), &content, child_origin, frame)?;
            arranged.push(clip);
            start = source.end_order + 1;
        }
        self.draw_gpu(start, end, &mut base_pending, origin, frame, &mut arranged)?;
        let current = target.subviews();
        let unchanged = current.len() == arranged.len()
            && current
                .iter()
                .zip(&arranged)
                .all(|(view, wanted)| std::ptr::eq(&*view, &**wanted));
        if !unchanged {
            for view in current.iter() {
                view.removeFromSuperview();
            }
            for view in &arranged {
                target.addSubview(view);
            }
        }
        Ok(())
    }

    /// Draws the scene's GPU content in `start..end` into the window's own
    /// layer when nothing has been drawn yet, or else into an overlay layer
    /// above what `arranged` holds so far.
    fn draw_gpu(
        &mut self,
        start: DrawOrder,
        end: Option<DrawOrder>,
        base_pending: &mut bool,
        origin: Point<Pixels>,
        frame: &mut Frame<'_>,
        arranged: &mut Vec<Retained<UIView>>,
    ) -> Result<()> {
        let scene = frame.scene;
        let scale = frame.scale;
        let renderer = &mut *frame.renderer;
        let end = end.map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded);
        let orders = (std::ops::Bound::Included(start), end);
        if std::mem::take(base_pending) {
            return renderer.draw_layer(scene, frame.base, orders, !frame.base.isOpaque());
        }
        if scene.batches_in(orders).next().is_none() {
            return Ok(());
        }
        let index = frame.overlays;
        frame.overlays += 1;
        if self.overlays.len() <= index {
            let layer = renderer.create_layer();
            let view = plain_view(frame.mtm);
            let host: &CALayer = &view.layer();
            host.addSublayer(&layer);
            self.overlays.push(Overlay { view, layer });
        }
        let overlay = &self.overlays[index];
        let size = frame.parent.bounds().size;
        let bounds = CGRect::new(
            CGPoint::new(-f64::from(origin.x), -f64::from(origin.y)),
            size,
        );
        overlay.view.setFrame(bounds);
        overlay.layer.setFrame(CGRect::new(CGPoint::ZERO, size));
        overlay.layer.setContentsScale(scale as f64);
        overlay.layer.setDrawableSize(CGSize::new(
            size.width * scale as f64,
            size.height * scale as f64,
        ));
        renderer.draw_layer(scene, &overlay.layer, orders, true)?;
        arranged.push(overlay.view.clone());
        Ok(())
    }
}

impl Drop for Compositor {
    fn drop(&mut self) {
        self.root.removeFromSuperview();
    }
}
