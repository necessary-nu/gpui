//! Composites native `UIView`s beneath a window's GPUI Metal layer.
//!
//! Matches the macOS native-view architecture: each attached `UIView` is hosted
//! inside a clipping container `UIView` placed below `MetalView` in the
//! view controller's root container view. When `MetalRenderer` draws a
//! `PaintNativeView`, it punches a transparent cutout in the Metal layer so
//! the native view shows through while GPUI overlays (popovers, sheets, toasts)
//! composite above it.

use gpui::{Bounds, KeyDownEvent, NativeViewId, Pixels, Point, ScaledPixels, Scene};
use gpui_platform_apple::main_thread_marker;
use objc2::{MainThreadOnly, rc::Retained};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_ui_kit::UIView;
use std::{
    any::Any,
    cell::RefCell,
    ffi::c_void,
    ptr::NonNull,
    rc::{Rc, Weak},
};

type HitTestCallback = Box<dyn FnMut(Point<Pixels>) -> Option<NativeViewId>>;

/// Where a native view is positioned, as `[x, y, width, height]` frames in UIKit points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Placement {
    /// Visible clipped frame in the host view's coordinate space.
    pub(crate) container: [f64; 4],
    /// Full view frame relative to `container`.
    pub(crate) view: [f64; 4],
}

impl Placement {
    /// Computes the UIKit point frames for `bounds` clipped to `content_mask`.
    /// Returns `None` if clipping leaves no visible area.
    pub(crate) fn new(
        bounds: Bounds<ScaledPixels>,
        content_mask: Bounds<ScaledPixels>,
        scale_factor: f64,
    ) -> Option<Self> {
        let visible = bounds.intersect(&content_mask);
        if visible.is_empty() {
            return None;
        }
        let scale = scale_factor.max(1e-4);
        let to_rect = |rect: Bounds<ScaledPixels>| {
            [
                f64::from(rect.origin.x) / scale,
                f64::from(rect.origin.y) / scale,
                f64::from(rect.size.width) / scale,
                f64::from(rect.size.height) / scale,
            ]
        };
        let container = to_rect(visible);
        let full = to_rect(bounds);
        Some(Self {
            container,
            view: [
                full[0] - container[0],
                full[1] - container[1],
                full[2],
                full[3],
            ],
        })
    }
}

struct AttachedView {
    id: NativeViewId,
    view: Retained<UIView>,
    container: Retained<UIView>,
    placement: Option<Placement>,
}

#[derive(Default)]
pub(super) struct NativeViews {
    views: Vec<AttachedView>,
    focused: Option<NativeViewId>,
    pub(super) hit_test_callback: Option<HitTestCallback>,
    pub(super) focused_callback: Option<Box<dyn FnMut(NativeViewId)>>,
    pub(super) key_down_before_callback: Option<Box<dyn FnMut(KeyDownEvent) -> bool>>,
}

struct Attachment {
    id: NativeViewId,
    native_views: Weak<RefCell<NativeViews>>,
}

impl Drop for Attachment {
    fn drop(&mut self) {
        if let Some(native_views) = self.native_views.upgrade() {
            native_views.borrow_mut().detach(self.id);
        }
    }
}

impl NativeViews {
    /// Attaches a caller-owned `UIView` pointer beneath `metal_view` inside `host_view`.
    ///
    /// # Safety
    /// The caller must pass a valid, non-null `UIView` pointer on the main thread that
    /// currently has no superview.
    pub(super) unsafe fn attach(
        native_views: &Rc<RefCell<Self>>,
        host_view: &UIView,
        metal_view: &UIView,
        id: NativeViewId,
        raw_view: NonNull<c_void>,
    ) -> Option<Box<dyn Any>> {
        let mtm = main_thread_marker()?;
        // SAFETY: The caller guarantees `raw_view` points to a live `UIView` object.
        let view = unsafe { Retained::retain(raw_view.as_ptr().cast::<UIView>()) }?;

        let container = UIView::initWithFrame(UIView::alloc(mtm), CGRect::ZERO);
        container.setClipsToBounds(true);
        container.setHidden(true);
        container.addSubview(&view);
        host_view.insertSubview_belowSubview(&container, metal_view);

        native_views.borrow_mut().views.push(AttachedView {
            id,
            view,
            container,
            placement: None,
        });

        Some(Box::new(Attachment {
            id,
            native_views: Rc::downgrade(native_views),
        }))
    }

    fn detach(&mut self, id: NativeViewId) {
        if let Some(index) = self.views.iter().position(|entry| entry.id == id) {
            let attached = self.views.remove(index);
            attached.view.removeFromSuperview();
            attached.container.removeFromSuperview();
        }
        if self.focused == Some(id) {
            self.focused = None;
        }
    }

    pub(super) fn apply_scene(
        &mut self,
        scene: &Scene,
        scale_factor: f64,
        host_view: &UIView,
        metal_view: &UIView,
    ) -> bool {
        let mut any_visible = false;

        for attached in &mut self.views {
            let next_placement = scene
                .native_views
                .iter()
                .find(|nv| nv.id == attached.id)
                .and_then(|nv| Placement::new(nv.bounds, nv.content_mask.bounds, scale_factor));

            if let Some(placement) = next_placement {
                any_visible = true;
                if attached.placement != Some(placement) {
                    attached.container.setFrame(cg_rect(placement.container));
                    attached.view.setFrame(cg_rect(placement.view));
                    attached.placement = Some(placement);
                }
                attached.container.setHidden(false);
            } else if attached.placement.is_some() {
                attached.placement = None;
                attached.container.setHidden(true);
            }
        }

        // Preserve back-to-front stacking order from the scene beneath `metal_view`.
        for native_view in &scene.native_views {
            if let Some(attached) = self
                .views
                .iter()
                .find(|entry| entry.id == native_view.id && entry.placement.is_some())
            {
                host_view.insertSubview_belowSubview(&attached.container, metal_view);
            }
        }

        any_visible
    }

    pub(super) fn set_focused(&mut self, id: Option<NativeViewId>) {
        if self.focused == id {
            return;
        }
        if let Some(previous) = self.focused
            && let Some(attached) = self.views.iter().find(|entry| entry.id == previous)
            && attached.view.isFirstResponder()
        {
            let _ = attached.view.resignFirstResponder();
        }
        self.focused = id;
        if let Some(next) = id
            && let Some(attached) = self.views.iter().find(|entry| entry.id == next)
            && attached.placement.is_some()
        {
            let _ = attached.view.becomeFirstResponder();
        }
    }

    pub(super) fn focused_id(&self) -> Option<NativeViewId> {
        self.focused
    }

    pub(super) fn is_showing_any(&self) -> bool {
        self.views.iter().any(|entry| entry.placement.is_some())
    }
}

fn cg_rect([x, y, width, height]: [f64; 4]) -> CGRect {
    CGRect::new(CGPoint::new(x, y), CGSize::new(width, height))
}

#[cfg(test)]
mod tests {
    use super::Placement;
    use gpui::{Bounds, Point, ScaledPixels, size};

    #[test]
    fn placement_clips_view_and_converts_to_logical_points() {
        let bounds = Bounds::new(
            Point::new(ScaledPixels(40.), ScaledPixels(60.)),
            size(ScaledPixels(200.), ScaledPixels(100.)),
        );
        let mask = Bounds::new(
            Point::new(ScaledPixels(80.), ScaledPixels(60.)),
            size(ScaledPixels(120.), ScaledPixels(100.)),
        );
        let placement = Placement::new(bounds, mask, 2.0).expect("partially visible view");
        assert_eq!(placement.container, [40.0, 30.0, 60.0, 50.0]);
        assert_eq!(placement.view, [-20.0, 0.0, 100.0, 50.0]);

        let disjoint_mask = Bounds::new(
            Point::new(ScaledPixels(500.), ScaledPixels(500.)),
            size(ScaledPixels(20.), ScaledPixels(20.)),
        );
        assert_eq!(Placement::new(bounds, disjoint_mask, 2.0), None);
    }
}
