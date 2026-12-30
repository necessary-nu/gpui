//! Haptic feedback helpers backed by UIKit's `UIFeedbackGenerator` subclasses.

use gpui_platform_apple::main_thread_marker;
use objc2::MainThreadOnly;
use objc2_ui_kit::{
    UIImpactFeedbackGenerator, UIImpactFeedbackStyle, UINotificationFeedbackGenerator,
    UINotificationFeedbackType, UISelectionFeedbackGenerator,
};

/// Impact intensity for [`trigger_haptic_impact`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HapticImpactStyle {
    /// Light physical impact.
    Light,
    /// Medium physical impact.
    Medium,
    /// Heavy physical impact.
    Heavy,
    /// Soft, low-rigidity impact.
    Soft,
    /// Rigid, crisp impact.
    Rigid,
}

/// Outcome category for [`trigger_haptic_notification`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HapticNotificationType {
    /// Task or action succeeded.
    Success,
    /// Task or action produced a warning.
    Warning,
    /// Task or action failed.
    Error,
}

/// Triggers a tactile impact pulse on the main thread.
pub fn trigger_haptic_impact(style: HapticImpactStyle) {
    let Some(mtm) = main_thread_marker() else {
        log::warn!("GPUI iOS: trigger_haptic_impact must be called on the main thread");
        return;
    };
    let ui_style = match style {
        HapticImpactStyle::Light => UIImpactFeedbackStyle::Light,
        HapticImpactStyle::Medium => UIImpactFeedbackStyle::Medium,
        HapticImpactStyle::Heavy => UIImpactFeedbackStyle::Heavy,
        HapticImpactStyle::Soft => UIImpactFeedbackStyle::Soft,
        HapticImpactStyle::Rigid => UIImpactFeedbackStyle::Rigid,
    };
    #[expect(
        deprecated,
        reason = "iOS 15–17.4 requires initWithStyle before view-bound feedback generators"
    )]
    let generator =
        UIImpactFeedbackGenerator::initWithStyle(UIImpactFeedbackGenerator::alloc(mtm), ui_style);
    generator.prepare();
    generator.impactOccurred();
}

/// Triggers a subtle selection-change tick on the main thread.
pub fn trigger_haptic_selection() {
    let Some(mtm) = main_thread_marker() else {
        log::warn!("GPUI iOS: trigger_haptic_selection must be called on the main thread");
        return;
    };
    let generator = UISelectionFeedbackGenerator::new(mtm);
    generator.prepare();
    generator.selectionChanged();
}

/// Triggers a notification haptic pattern (success, warning, or error) on the main thread.
pub fn trigger_haptic_notification(kind: HapticNotificationType) {
    let Some(mtm) = main_thread_marker() else {
        log::warn!("GPUI iOS: trigger_haptic_notification must be called on the main thread");
        return;
    };
    let ui_kind = match kind {
        HapticNotificationType::Success => UINotificationFeedbackType::Success,
        HapticNotificationType::Warning => UINotificationFeedbackType::Warning,
        HapticNotificationType::Error => UINotificationFeedbackType::Error,
    };
    let generator = UINotificationFeedbackGenerator::new(mtm);
    generator.prepare();
    generator.notificationOccurred(ui_kind);
}
