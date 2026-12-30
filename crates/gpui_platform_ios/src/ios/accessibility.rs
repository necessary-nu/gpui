//! VoiceOver and Switch Control accessibility bridge for iOS.
//!
//! Translates GPUI's AccessKit `TreeUpdate` stream into UIKit
//! `UIAccessibilityElement` instances attached to the window's `MetalView`,
//! and forwards VoiceOver actions (activate, focus, increment, decrement)
//! back through [`gpui::A11yCallbacks`].

use super::window::IosWindowState;
use accesskit::{Action, ActionRequest, Node, NodeId, Role, Toggled, TreeId, TreeUpdate};
use block2::RcBlock;
use gpui::{A11yCallbacks, ForegroundExecutor};
use gpui_platform_apple::main_thread_marker;
use gpui_util::collections::FxHashMap;
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, Bool, ProtocolObject},
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSArray, NSNotification, NSNotificationCenter, NSObjectProtocol, NSString};
use objc2_ui_kit::{
    NSObjectUIAccessibility, NSObjectUIAccessibilityContainer, UIAccessibilityElement,
    UIAccessibilityIdentification, UIAccessibilityIsSwitchControlRunning,
    UIAccessibilityIsVoiceOverRunning, UIAccessibilityLayoutChangedNotification,
    UIAccessibilityPostNotification, UIAccessibilitySwitchControlStatusDidChangeNotification,
    UIAccessibilityTraitAdjustable, UIAccessibilityTraitButton, UIAccessibilityTraitHeader,
    UIAccessibilityTraitImage, UIAccessibilityTraitLink, UIAccessibilityTraitNone,
    UIAccessibilityTraitNotEnabled, UIAccessibilityTraitSearchField, UIAccessibilityTraitSelected,
    UIAccessibilityTraitStaticText, UIAccessibilityTraitTabBar, UIAccessibilityTraitToggleButton,
    UIAccessibilityTraitUpdatesFrequently, UIAccessibilityTraits,
    UIAccessibilityVoiceOverStatusDidChangeNotification, UIView,
};
use std::{
    cell::RefCell,
    ptr::NonNull,
    rc::{Rc, Weak},
};

struct A11yElementIvars {
    node_id: NodeId,
    window: Weak<IosWindowState>,
}

define_class!(
    #[unsafe(super = UIAccessibilityElement)]
    #[thread_kind = MainThreadOnly]
    #[name = "GPUIIosAccessibilityElement"]
    #[ivars = A11yElementIvars]
    struct GpuiAccessibilityElement;

    unsafe impl NSObjectProtocol for GpuiAccessibilityElement {}

    impl GpuiAccessibilityElement {
        #[unsafe(method(accessibilityActivate))]
        fn accessibility_activate(&self) -> Bool {
            let Some(window) = self.ivars().window.upgrade() else {
                return Bool::NO;
            };
            Bool::new(window.dispatch_a11y_action(self.ivars().node_id, Action::Click))
        }

        #[unsafe(method(accessibilityIncrement))]
        fn accessibility_increment(&self) {
            if let Some(window) = self.ivars().window.upgrade() {
                window.dispatch_a11y_action(self.ivars().node_id, Action::Increment);
            }
        }

        #[unsafe(method(accessibilityDecrement))]
        fn accessibility_decrement(&self) {
            if let Some(window) = self.ivars().window.upgrade() {
                window.dispatch_a11y_action(self.ivars().node_id, Action::Decrement);
            }
        }

        #[unsafe(method(accessibilityElementDidBecomeFocused))]
        fn accessibility_element_did_become_focused(&self) {
            if let Some(window) = self.ivars().window.upgrade() {
                window.dispatch_a11y_action(self.ivars().node_id, Action::Focus);
            }
        }
    }
);

impl GpuiAccessibilityElement {
    fn new(
        container: &UIView,
        node_id: NodeId,
        window: Weak<IosWindowState>,
        mtm: MainThreadMarker,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(A11yElementIvars { node_id, window });
        let container_obj: &AnyObject = container;
        // SAFETY: `initWithAccessibilityContainer:` is the designated initializer of
        // `UIAccessibilityElement`, and `container` is a live `UIView`.
        unsafe { msg_send![super(this), initWithAccessibilityContainer: container_obj] }
    }
}

/// Pure-data accessibility tree state built from incremental AccessKit updates.
pub(crate) struct A11yTreeState {
    nodes: FxHashMap<NodeId, Node>,
    root_id: Option<NodeId>,
    focus_id: Option<NodeId>,
    tree_id: TreeId,
}

impl Default for A11yTreeState {
    fn default() -> Self {
        Self {
            nodes: FxHashMap::default(),
            root_id: None,
            focus_id: None,
            tree_id: TreeId::ROOT,
        }
    }
}

impl A11yTreeState {
    pub(crate) fn apply_update(&mut self, update: TreeUpdate) {
        self.tree_id = update.tree_id;
        if let Some(tree) = update.tree {
            self.root_id = Some(tree.root);
        }
        self.focus_id = Some(update.focus);
        for (id, node) in update.nodes {
            self.nodes.insert(id, node);
        }
        // Prune nodes no longer reachable from root to avoid leaking stale entries.
        if let Some(root) = self.root_id {
            let mut reachable = Vec::new();
            let mut stack = vec![root];
            while let Some(id) = stack.pop() {
                reachable.push(id);
                if let Some(node) = self.nodes.get(&id) {
                    for &child in node.children() {
                        stack.push(child);
                    }
                }
            }
            if reachable.len() < self.nodes.len() {
                let mut next = FxHashMap::default();
                for id in reachable {
                    if let Some(node) = self.nodes.remove(&id) {
                        next.insert(id, node);
                    }
                }
                self.nodes = next;
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        self.nodes.clear();
        self.root_id = None;
        self.focus_id = None;
    }

    pub(crate) fn flattened_nodes(&self) -> Vec<(NodeId, CGRect)> {
        let Some(root) = self.root_id else {
            return Vec::new();
        };
        let mut out = Vec::new();
        self.collect_visible(root, (0.0, 0.0), &mut out);
        out
    }

    fn collect_visible(&self, id: NodeId, offset: (f64, f64), out: &mut Vec<(NodeId, CGRect)>) {
        let Some(node) = self.nodes.get(&id) else {
            return;
        };
        if node.is_hidden() {
            return;
        }
        let next_offset = if let Some(bounds) = node.bounds() {
            let origin_x = offset.0 + bounds.x0;
            let origin_y = offset.1 + bounds.y0;
            let width = (bounds.x1 - bounds.x0).max(0.0);
            let height = (bounds.y1 - bounds.y0).max(0.0);
            let rect = CGRect::new(CGPoint::new(origin_x, origin_y), CGSize::new(width, height));
            if is_exposed_element(node) && width > 0.0 && height > 0.0 {
                out.push((id, rect));
            }
            (origin_x, origin_y)
        } else {
            offset
        };

        // If an interactive control (such as a button or link) exposes its own label,
        // avoid emitting redundant duplicate child text nodes underneath it.
        if is_atomic_control(node) && self.resolved_label(id).is_some() {
            return;
        }

        for &child in node.children() {
            self.collect_visible(child, next_offset, out);
        }
    }

    fn resolved_label(&self, id: NodeId) -> Option<String> {
        let node = self.nodes.get(&id)?;
        if let Some(label) = node.label()
            && !label.is_empty()
        {
            return Some(label.to_owned());
        }
        if is_atomic_control(node) {
            let mut text = String::new();
            self.collect_text(id, &mut text);
            if !text.is_empty() {
                return Some(text);
            }
        }
        None
    }

    fn collect_text(&self, id: NodeId, out: &mut String) {
        let Some(node) = self.nodes.get(&id) else {
            return;
        };
        if node.is_hidden() {
            return;
        }
        if let Some(value) = node.label().or_else(|| node.value())
            && !value.is_empty()
        {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(value);
            return;
        }
        for &child in node.children() {
            self.collect_text(child, out);
        }
    }
}

fn is_atomic_control(node: &Node) -> bool {
    matches!(
        node.role(),
        Role::Button
            | Role::DefaultButton
            | Role::Link
            | Role::CheckBox
            | Role::Switch
            | Role::RadioButton
            | Role::Tab
            | Role::MenuItem
            | Role::MenuItemCheckBox
            | Role::MenuItemRadio
    )
}

fn is_exposed_element(node: &Node) -> bool {
    if matches!(
        node.role(),
        Role::Window | Role::RootWebArea | Role::GenericContainer | Role::Group
    ) {
        return false;
    }
    is_atomic_control(node)
        || matches!(
            node.role(),
            Role::Label
                | Role::Heading
                | Role::TextInput
                | Role::MultilineTextInput
                | Role::SearchInput
                | Role::PasswordInput
                | Role::NumberInput
                | Role::Slider
                | Role::ProgressIndicator
                | Role::Image
                | Role::Status
                | Role::Alert
                | Role::TabList
                | Role::ListItem
                | Role::Cell
                | Role::Row
        )
        || node.label().is_some_and(|label| !label.is_empty())
        || node.value().is_some_and(|value| !value.is_empty())
}

#[derive(Default)]
pub(super) struct IosA11yBridge {
    callbacks: RefCell<Option<Rc<A11yCallbacks>>>,
    active: RefCell<bool>,
    tree: RefCell<A11yTreeState>,
    elements: RefCell<Vec<Retained<GpuiAccessibilityElement>>>,
    observers: RefCell<Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>>,
}

impl IosA11yBridge {
    pub(super) fn init(
        &self,
        callbacks: A11yCallbacks,
        window: &Rc<IosWindowState>,
        view: &UIView,
        executor: &ForegroundExecutor,
    ) {
        *self.callbacks.borrow_mut() = Some(Rc::new(callbacks));
        self.install_status_observers(window, executor);

        if is_assistive_tech_running() {
            let weak_window = Rc::downgrade(window);
            executor
                .spawn(async move {
                    if let Some(window) = weak_window.upgrade() {
                        window.sync_a11y_active_state();
                    }
                })
                .detach();
        } else if let Some(mtm) = main_thread_marker() {
            // SAFETY: Clearing accessibility elements on the main thread when inactive.
            unsafe {
                view.setIsAccessibilityElement(false, mtm);
                view.setAccessibilityElements(None, mtm);
            }
        }
    }

    fn install_status_observers(&self, window: &Rc<IosWindowState>, executor: &ForegroundExecutor) {
        if !self.observers.borrow().is_empty() {
            return;
        }
        let center = NSNotificationCenter::defaultCenter();
        let weak_window = Rc::downgrade(window);
        let executor = executor.clone();
        let block = RcBlock::new(move |_notification: NonNull<NSNotification>| {
            let weak_window = weak_window.clone();
            // Defer entering GPUI until the UIKit notification unwinds.
            executor
                .spawn(async move {
                    if let Some(window) = weak_window.upgrade() {
                        window.sync_a11y_active_state();
                    }
                })
                .detach();
        });
        // SAFETY: Notification names are immutable UIKit constants; observers are removed on drop.
        unsafe {
            for name in [
                UIAccessibilityVoiceOverStatusDidChangeNotification,
                UIAccessibilitySwitchControlStatusDidChangeNotification,
            ] {
                let observer = center.addObserverForName_object_queue_usingBlock(
                    Some(name),
                    None,
                    None,
                    &block,
                );
                self.observers.borrow_mut().push(observer);
            }
        }
    }

    pub(super) fn sync_active_state(&self, window: &Rc<IosWindowState>, view: &UIView) {
        let should_be_active = is_assistive_tech_running();
        let was_active = *self.active.borrow();
        if should_be_active == was_active {
            return;
        }
        *self.active.borrow_mut() = should_be_active;
        let callbacks = self.callbacks.borrow().clone();
        if should_be_active {
            if let Some(callbacks) = callbacks
                && let Some(initial) = (callbacks.activation)()
            {
                self.apply_update(initial, window, view);
            }
        } else {
            self.tree.borrow_mut().clear();
            self.elements.borrow_mut().clear();
            if let Some(mtm) = main_thread_marker() {
                // SAFETY: Clearing accessibility elements on the main thread.
                unsafe {
                    view.setAccessibilityElements(None, mtm);
                }
            }
            if let Some(callbacks) = callbacks {
                (callbacks.deactivation)();
            }
        }
    }

    pub(super) fn apply_update(
        &self,
        update: TreeUpdate,
        window: &Rc<IosWindowState>,
        view: &UIView,
    ) {
        let Some(mtm) = main_thread_marker() else {
            return;
        };

        let previous_focus = self.tree.borrow().focus_id;
        self.tree.borrow_mut().apply_update(update);
        let tree = self.tree.borrow();
        let entries = tree.flattened_nodes();
        let focus_id = tree.focus_id;

        let mut elements = Vec::with_capacity(entries.len());
        let mut focused_element: Option<Retained<GpuiAccessibilityElement>> = None;

        for (node_id, rect) in entries {
            let Some(node) = tree.nodes.get(&node_id) else {
                continue;
            };
            let element = GpuiAccessibilityElement::new(view, node_id, Rc::downgrade(window), mtm);
            element.setIsAccessibilityElement(true);
            element.setAccessibilityFrameInContainerSpace(rect);
            element.setAccessibilityTraits(traits_for_node(node));

            if let Some(label) = tree.resolved_label(node_id) {
                element.setAccessibilityLabel(Some(&NSString::from_str(&label)));
            }
            if let Some(value) = value_for_node(node) {
                element.setAccessibilityValue(Some(&NSString::from_str(&value)));
            }
            if let Some(hint) = node.description().or_else(|| node.placeholder())
                && !hint.is_empty()
            {
                element.setAccessibilityHint(Some(&NSString::from_str(hint)));
            }
            if let Some(author_id) = node.author_id()
                && !author_id.is_empty()
            {
                element.setAccessibilityIdentifier(Some(&NSString::from_str(author_id)));
            }
            if focus_id == Some(node_id) {
                focused_element = Some(element.clone());
            }
            elements.push(element);
        }

        let objects: Vec<&AnyObject> = elements
            .iter()
            .map(|element| element.as_ref() as &AnyObject)
            .collect();
        let array = NSArray::from_slice(&objects);
        // SAFETY: `view` is a live `UIView` on the main thread and `array` contains valid
        // `UIAccessibilityElement` instances.
        unsafe {
            view.setIsAccessibilityElement(false, mtm);
            view.setAccessibilityElements(Some(&array), mtm);
        }

        *self.elements.borrow_mut() = elements;

        // SAFETY: `UIAccessibilityLayoutChangedNotification` is a UIKit constant, and
        // `focus_arg` (when `Some`) is a live `GpuiAccessibilityElement` retained in `self.elements`.
        unsafe {
            let notification = UIAccessibilityLayoutChangedNotification;
            let focus_arg = (focus_id != previous_focus)
                .then_some(focused_element.as_deref().map(|el| el as &AnyObject))
                .flatten();
            UIAccessibilityPostNotification(notification, focus_arg);
        }
    }

    pub(super) fn dispatch_action(&self, node_id: NodeId, action: Action) -> bool {
        let callbacks = self.callbacks.borrow().clone();
        let Some(callbacks) = callbacks else {
            return false;
        };
        let tree_id = self.tree.borrow().tree_id;
        (callbacks.action)(ActionRequest {
            action,
            target_tree: tree_id,
            target_node: node_id,
            data: None,
        });
        true
    }
}

impl Drop for IosA11yBridge {
    fn drop(&mut self) {
        let center = NSNotificationCenter::defaultCenter();
        for observer in self.observers.borrow_mut().drain(..) {
            // SAFETY: Removing observers previously added to `defaultCenter`.
            unsafe { center.removeObserver((&*observer).as_ref()) };
        }
    }
}

fn is_assistive_tech_running() -> bool {
    UIAccessibilityIsVoiceOverRunning() || UIAccessibilityIsSwitchControlRunning()
}

fn value_for_node(node: &Node) -> Option<String> {
    if let Some(value) = node.value()
        && !value.is_empty()
    {
        return Some(value.to_owned());
    }
    if let Some(toggled) = node.toggled() {
        return Some(
            match toggled {
                Toggled::True => "on",
                Toggled::False => "off",
                Toggled::Mixed => "mixed",
            }
            .to_owned(),
        );
    }
    node.numeric_value().map(|n| format!("{n}"))
}

fn traits_for_node(node: &Node) -> UIAccessibilityTraits {
    // SAFETY: All `UIAccessibilityTrait*` statics are immutable UIKit constants.
    unsafe {
        let mut traits = match node.role() {
            Role::Button | Role::DefaultButton | Role::MenuItem => UIAccessibilityTraitButton,
            Role::CheckBox
            | Role::Switch
            | Role::RadioButton
            | Role::MenuItemCheckBox
            | Role::MenuItemRadio => UIAccessibilityTraitToggleButton | UIAccessibilityTraitButton,
            Role::Link => UIAccessibilityTraitLink,
            Role::Heading => UIAccessibilityTraitHeader,
            Role::SearchInput => UIAccessibilityTraitSearchField,
            Role::Image => UIAccessibilityTraitImage,
            Role::Label => UIAccessibilityTraitStaticText,
            Role::Slider => UIAccessibilityTraitAdjustable,
            Role::ProgressIndicator | Role::Status => UIAccessibilityTraitUpdatesFrequently,
            Role::TabList => UIAccessibilityTraitTabBar,
            _ => UIAccessibilityTraitNone,
        };
        if node.is_disabled() {
            traits |= UIAccessibilityTraitNotEnabled;
        }
        if node.is_selected() == Some(true) || node.toggled() == Some(Toggled::True) {
            traits |= UIAccessibilityTraitSelected;
        }
        if node.supports_action(Action::Increment) || node.supports_action(Action::Decrement) {
            traits |= UIAccessibilityTraitAdjustable;
        }
        traits
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use accesskit::{Rect, TreeInfo};

    #[test]
    fn a11y_tree_flattens_nested_bounds_and_prunes_stale_nodes() {
        let mut state = A11yTreeState::default();

        let mut root = Node::new(Role::Window);
        root.set_bounds(Rect::new(0.0, 0.0, 400.0, 800.0));
        root.set_children(vec![NodeId(1), NodeId(2)]);

        let mut panel = Node::new(Role::GenericContainer);
        panel.set_bounds(Rect::new(20.0, 40.0, 320.0, 200.0));
        panel.set_children(vec![NodeId(3)]);

        let mut button = Node::new(Role::Button);
        button.set_bounds(Rect::new(10.0, 15.0, 110.0, 55.0));
        button.set_children(vec![NodeId(4)]);

        let mut label = Node::new(Role::Label);
        label.set_label("Save");
        label.set_bounds(Rect::new(0.0, 0.0, 100.0, 40.0));

        let mut hidden = Node::new(Role::Button);
        hidden.set_label("Hidden");
        hidden.set_bounds(Rect::new(0.0, 0.0, 50.0, 30.0));
        hidden.set_hidden();

        state.apply_update(TreeUpdate {
            nodes: vec![
                (NodeId(0), root),
                (NodeId(1), panel),
                (NodeId(2), hidden),
                (NodeId(3), button),
                (NodeId(4), label),
            ],
            tree: Some(TreeInfo::new(NodeId(0))),
            tree_id: TreeId::ROOT,
            focus: NodeId(3),
        });

        let flattened = state.flattened_nodes();
        assert_eq!(flattened.len(), 1);
        assert_eq!(flattened[0].0, NodeId(3));
        assert_eq!(flattened[0].1.origin.x, 30.0);
        assert_eq!(flattened[0].1.origin.y, 55.0);
        assert_eq!(flattened[0].1.size.width, 100.0);
        assert_eq!(flattened[0].1.size.height, 40.0);
        assert_eq!(state.resolved_label(NodeId(3)).as_deref(), Some("Save"));

        // Removing NodeId(2) from root's children should prune it from `nodes`.
        let mut root_v2 = Node::new(Role::Window);
        root_v2.set_bounds(Rect::new(0.0, 0.0, 400.0, 800.0));
        root_v2.set_children(vec![NodeId(1)]);
        state.apply_update(TreeUpdate {
            nodes: vec![(NodeId(0), root_v2)],
            tree: None,
            tree_id: TreeId::ROOT,
            focus: NodeId(3),
        });
        assert!(!state.nodes.contains_key(&NodeId(2)));
    }
}
