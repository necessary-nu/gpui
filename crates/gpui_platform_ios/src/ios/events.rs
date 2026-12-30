//! Conversion from UIKit events to GPUI input events.

use std::time::Duration;

use gpui::{
    BackGestureEvent, BackGesturePhase, Capslock, Instant, KeyDownEvent, KeyUpEvent, Keystroke,
    Modifiers, MouseExitEvent, MouseMoveEvent, PinchEvent, Pixels, Point, ScrollDelta, ScrollEvent,
    ScrollSource, TouchId, TouchPhase, px,
};
use objc2::MainThreadMarker;
use objc2_core_foundation::CGPoint;
use objc2_foundation::NSProcessInfo;
use objc2_ui_kit::{
    UIGestureRecognizerState, UIHoverGestureRecognizer, UIKey, UIKeyModifierFlags,
    UIKeyboardHIDUsage, UIPanGestureRecognizer, UIPinchGestureRecognizer, UIPress, UIRectEdge,
    UIScreenEdgePanGestureRecognizer, UITouch, UITouchPhase, UIView,
};

/// A release faster than this, in points per second toward going back, commits
/// a back gesture regardless of how far it travelled.
const BACK_COMMIT_VELOCITY: f64 = 300.;

/// Converts a step of the screen-edge back gesture, whose `Started` phase was
/// already delivered when the recognizer asked to begin.
///
/// Like `UINavigationController`, a release commits when the gesture is past
/// halfway without flicking back, or when it flicks forward quickly. Returns
/// `None` for states that carry no step.
pub(super) fn back_event(
    recognizer: &UIScreenEdgePanGestureRecognizer,
    view: &UIView,
    start_position: Point<Pixels>,
) -> Option<BackGestureEvent> {
    // Gestures from the right edge move content leftward toward going back.
    let direction = if recognizer.edges() == UIRectEdge::Right {
        -1.
    } else {
        1.
    };
    let width = view.bounds().size.width.max(1.);
    let travel = recognizer.translationInView(Some(view)).x * direction;
    let progress = (travel / width).clamp(0., 1.);
    let phase = match recognizer.state() {
        UIGestureRecognizerState::Began | UIGestureRecognizerState::Changed => {
            BackGesturePhase::Progressed
        }
        UIGestureRecognizerState::Ended => {
            let velocity = recognizer.velocityInView(Some(view)).x * direction;
            if velocity > BACK_COMMIT_VELOCITY
                || (progress > 0.5 && velocity > -BACK_COMMIT_VELOCITY)
            {
                BackGesturePhase::Committed
            } else {
                BackGesturePhase::Cancelled
            }
        }
        UIGestureRecognizerState::Cancelled | UIGestureRecognizerState::Failed => {
            BackGesturePhase::Cancelled
        }
        _ => return None,
    };
    Some(BackGestureEvent {
        phase,
        start_position,
        progress: progress as f32,
    })
}

pub(super) fn touch_location_in_view(touch: &UITouch, view: &UIView) -> Point<Pixels> {
    let location = touch.locationInView(Some(view));
    Point::new(px(location.x as f32), px(location.y as f32))
}

pub(super) fn touch_phase(touch: &UITouch) -> TouchPhase {
    match touch.phase() {
        UITouchPhase::Began => TouchPhase::Started,
        UITouchPhase::Moved | UITouchPhase::Stationary => TouchPhase::Moved,
        UITouchPhase::Ended => TouchPhase::Ended,
        _ => TouchPhase::Cancelled,
    }
}

pub(super) fn touch_id(touch: &UITouch) -> TouchId {
    TouchId(touch as *const UITouch as usize as u64)
}

/// Converts one step of a trackpad or mouse-wheel scroll gesture.
///
/// The recognizer's translation is reset after each step, so every event carries
/// only the movement since the previous one. UIKit reports the translation in
/// the direction the content should move, which matches GPUI's pixel deltas.
/// Returns `None` for states that carry no scroll.
pub(super) fn scroll_event(
    recognizer: &UIPanGestureRecognizer,
    view: &UIView,
) -> Option<ScrollEvent> {
    let touch_phase = match recognizer.state() {
        UIGestureRecognizerState::Began => TouchPhase::Started,
        UIGestureRecognizerState::Changed => TouchPhase::Moved,
        UIGestureRecognizerState::Ended => TouchPhase::Ended,
        UIGestureRecognizerState::Cancelled | UIGestureRecognizerState::Failed => {
            TouchPhase::Cancelled
        }
        _ => return None,
    };
    let translation = recognizer.translationInView(Some(view));
    recognizer.setTranslation_inView(CGPoint::ZERO, Some(view));
    let location = recognizer.locationInView(Some(view));
    Some(ScrollEvent {
        position: Point::new(px(location.x as f32), px(location.y as f32)),
        delta: ScrollDelta::Pixels(Point::new(
            px(translation.x as f32),
            px(translation.y as f32),
        )),
        modifiers: modifiers(recognizer.modifierFlags()),
        touch_phase,
        source: ScrollSource::Pointer,
    })
}

pub(super) fn modifiers(flags: UIKeyModifierFlags) -> Modifiers {
    Modifiers {
        control: flags.contains(UIKeyModifierFlags::Control),
        alt: flags.contains(UIKeyModifierFlags::Alternate),
        shift: flags.contains(UIKeyModifierFlags::Shift),
        platform: flags.contains(UIKeyModifierFlags::Command),
        function: false,
    }
}

pub(super) fn capslock(flags: UIKeyModifierFlags) -> Capslock {
    Capslock {
        on: flags.contains(UIKeyModifierFlags::AlphaShift),
    }
}

/// Converts one step of a two-finger pinch gesture into a [`PinchEvent`].
///
/// Updates `last_scale` in place so each event carries the incremental
/// magnification delta relative to the previous step, matching macOS
/// `NSEvent::magnification`.
pub(super) fn pinch_event(
    recognizer: &UIPinchGestureRecognizer,
    view: &UIView,
    last_scale: &mut f64,
) -> Option<PinchEvent> {
    let scale = recognizer.scale();
    let (phase, delta) = match recognizer.state() {
        UIGestureRecognizerState::Began => {
            *last_scale = scale.max(1e-4);
            (TouchPhase::Started, 0.0)
        }
        UIGestureRecognizerState::Changed => {
            let previous = (*last_scale).max(1e-4);
            let delta = ((scale / previous) - 1.0) as f32;
            *last_scale = scale.max(1e-4);
            (
                TouchPhase::Moved,
                if delta.is_finite() { delta } else { 0.0 },
            )
        }
        UIGestureRecognizerState::Ended => {
            *last_scale = 1.0;
            (TouchPhase::Ended, 0.0)
        }
        UIGestureRecognizerState::Cancelled | UIGestureRecognizerState::Failed => {
            *last_scale = 1.0;
            (TouchPhase::Cancelled, 0.0)
        }
        _ => return None,
    };
    let location = recognizer.locationInView(Some(view));
    Some(PinchEvent {
        position: Point::new(px(location.x as f32), px(location.y as f32)),
        delta,
        modifiers: modifiers(recognizer.modifierFlags()),
        phase,
    })
}

pub(super) enum HoverUpdate {
    Entered(MouseMoveEvent),
    Moved(MouseMoveEvent),
    Exited(MouseExitEvent),
}

/// Converts a pointer or Apple Pencil hover recognizer callback into a
/// mouse-move or mouse-exit event.
pub(super) fn hover_update(
    recognizer: &UIHoverGestureRecognizer,
    view: &UIView,
) -> Option<HoverUpdate> {
    let location = recognizer.locationInView(Some(view));
    let position = Point::new(px(location.x as f32), px(location.y as f32));
    let modifiers = modifiers(recognizer.modifierFlags());
    match recognizer.state() {
        UIGestureRecognizerState::Began => Some(HoverUpdate::Entered(MouseMoveEvent {
            position,
            pressed_button: None,
            modifiers,
        })),
        UIGestureRecognizerState::Changed => Some(HoverUpdate::Moved(MouseMoveEvent {
            position,
            pressed_button: None,
            modifiers,
        })),
        UIGestureRecognizerState::Ended
        | UIGestureRecognizerState::Cancelled
        | UIGestureRecognizerState::Failed => Some(HoverUpdate::Exited(MouseExitEvent {
            position,
            pressed_button: None,
            modifiers,
        })),
        _ => None,
    }
}

pub(super) enum HardwareKeyEvent {
    ModifiersOnly {
        modifiers: Modifiers,
        capslock: Capslock,
    },
    KeyDown {
        event: KeyDownEvent,
        modifiers: Modifiers,
        capslock: Capslock,
    },
    KeyUp {
        event: KeyUpEvent,
        modifiers: Modifiers,
        capslock: Capslock,
    },
}

/// Converts a hardware keyboard `UIPress` into a GPUI key or modifier event.
pub(super) fn hardware_key_event(
    press: &UIPress,
    is_down: bool,
    mtm: MainThreadMarker,
) -> Option<HardwareKeyEvent> {
    let key = press.key(mtm)?;
    let flags = key.modifierFlags();
    let mods = modifiers(flags);
    let caps = capslock(flags);
    let usage = key.keyCode();

    if is_modifier_usage(usage) {
        return Some(HardwareKeyEvent::ModifiersOnly {
            modifiers: mods,
            capslock: caps,
        });
    }

    let keystroke = keystroke_from_ui_key(&key, mods)?;
    if is_down {
        Some(HardwareKeyEvent::KeyDown {
            event: KeyDownEvent {
                keystroke,
                is_held: false,
                prefer_character_input: false,
            },
            modifiers: mods,
            capslock: caps,
        })
    } else {
        Some(HardwareKeyEvent::KeyUp {
            event: KeyUpEvent { keystroke },
            modifiers: mods,
            capslock: caps,
        })
    }
}

fn is_modifier_usage(usage: UIKeyboardHIDUsage) -> bool {
    matches!(
        usage,
        UIKeyboardHIDUsage::KeyboardCapsLock
            | UIKeyboardHIDUsage::KeyboardLeftControl
            | UIKeyboardHIDUsage::KeyboardLeftShift
            | UIKeyboardHIDUsage::KeyboardLeftAlt
            | UIKeyboardHIDUsage::KeyboardLeftGUI
            | UIKeyboardHIDUsage::KeyboardRightControl
            | UIKeyboardHIDUsage::KeyboardRightShift
            | UIKeyboardHIDUsage::KeyboardRightAlt
            | UIKeyboardHIDUsage::KeyboardRightGUI
    )
}

fn keystroke_from_ui_key(key: &UIKey, mut modifiers: Modifiers) -> Option<Keystroke> {
    let usage = key.keyCode();
    let chars = key.characters().to_string();
    let chars_no_mods = key.charactersIgnoringModifiers().to_string();

    let named = hid_usage_to_key_name(usage);
    let (key_name, key_char) = if let Some(named) = named {
        let key_char = match named {
            "space" if !modifiers.control && !modifiers.platform => Some(" ".to_string()),
            _ => None,
        };
        (named.to_string(), key_char)
    } else {
        let raw_key = if !chars_no_mods.is_empty() {
            chars_no_mods
        } else if !chars.is_empty() {
            chars.clone()
        } else {
            return None;
        };
        // GPUI keystrokes use lowercase key names with `modifiers.shift` carrying shift.
        let key_name = raw_key.to_lowercase();
        let key_char = if !chars.is_empty()
            && !modifiers.control
            && !modifiers.platform
            && chars.chars().all(|ch| !ch.is_control())
        {
            Some(chars)
        } else {
            None
        };
        if key_name.chars().count() == 1
            && key_name.chars().next().is_some_and(|ch| {
                !ch.is_alphabetic() && key_char.as_deref() == Some(key_name.as_str())
            })
        {
            modifiers.shift = false;
        }
        (key_name, key_char)
    };

    Some(Keystroke {
        modifiers,
        key: key_name,
        key_char,
    })
}

fn hid_usage_to_key_name(usage: UIKeyboardHIDUsage) -> Option<&'static str> {
    match usage {
        UIKeyboardHIDUsage::KeyboardReturnOrEnter | UIKeyboardHIDUsage::KeypadEnter => {
            Some("enter")
        }
        UIKeyboardHIDUsage::KeyboardEscape => Some("escape"),
        UIKeyboardHIDUsage::KeyboardDeleteOrBackspace => Some("backspace"),
        UIKeyboardHIDUsage::KeyboardTab => Some("tab"),
        UIKeyboardHIDUsage::KeyboardSpacebar => Some("space"),
        UIKeyboardHIDUsage::KeyboardDeleteForward => Some("delete"),
        UIKeyboardHIDUsage::KeyboardInsert => Some("insert"),
        UIKeyboardHIDUsage::KeyboardHome => Some("home"),
        UIKeyboardHIDUsage::KeyboardEnd => Some("end"),
        UIKeyboardHIDUsage::KeyboardPageUp => Some("pageup"),
        UIKeyboardHIDUsage::KeyboardPageDown => Some("pagedown"),
        UIKeyboardHIDUsage::KeyboardRightArrow => Some("right"),
        UIKeyboardHIDUsage::KeyboardLeftArrow => Some("left"),
        UIKeyboardHIDUsage::KeyboardDownArrow => Some("down"),
        UIKeyboardHIDUsage::KeyboardUpArrow => Some("up"),
        UIKeyboardHIDUsage::KeyboardF1 => Some("f1"),
        UIKeyboardHIDUsage::KeyboardF2 => Some("f2"),
        UIKeyboardHIDUsage::KeyboardF3 => Some("f3"),
        UIKeyboardHIDUsage::KeyboardF4 => Some("f4"),
        UIKeyboardHIDUsage::KeyboardF5 => Some("f5"),
        UIKeyboardHIDUsage::KeyboardF6 => Some("f6"),
        UIKeyboardHIDUsage::KeyboardF7 => Some("f7"),
        UIKeyboardHIDUsage::KeyboardF8 => Some("f8"),
        UIKeyboardHIDUsage::KeyboardF9 => Some("f9"),
        UIKeyboardHIDUsage::KeyboardF10 => Some("f10"),
        UIKeyboardHIDUsage::KeyboardF11 => Some("f11"),
        UIKeyboardHIDUsage::KeyboardF12 => Some("f12"),
        UIKeyboardHIDUsage::KeyboardF13 => Some("f13"),
        UIKeyboardHIDUsage::KeyboardF14 => Some("f14"),
        UIKeyboardHIDUsage::KeyboardF15 => Some("f15"),
        UIKeyboardHIDUsage::KeyboardF16 => Some("f16"),
        UIKeyboardHIDUsage::KeyboardF17 => Some("f17"),
        UIKeyboardHIDUsage::KeyboardF18 => Some("f18"),
        UIKeyboardHIDUsage::KeyboardF19 => Some("f19"),
        UIKeyboardHIDUsage::KeyboardF20 => Some("f20"),
        _ => None,
    }
}

/// When UIKit sampled `touch`, as an [`Instant`].
///
/// `UITouch.timestamp` counts from system boot, as
/// `NSProcessInfo.systemUptime` does, so their difference is the sample's
/// age, which is taken off [`Instant::now`].
pub(super) fn touch_sampled_at(touch: &UITouch) -> Option<Instant> {
    let age = NSProcessInfo::processInfo().systemUptime() - touch.timestamp();
    let age = Duration::try_from_secs_f64(age.max(0.)).ok()?;
    Instant::now().checked_sub(age)
}

pub(super) fn touch_force(touch: &UITouch) -> Option<f32> {
    let maximum_force = touch.maximumPossibleForce();
    if maximum_force <= 0.0 {
        return None;
    }
    Some((touch.force() / maximum_force).clamp(0.0, 1.0) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hid_key_names_and_modifier_flags_map_cleanly() {
        assert_eq!(
            hid_usage_to_key_name(UIKeyboardHIDUsage::KeyboardReturnOrEnter),
            Some("enter")
        );
        assert_eq!(
            hid_usage_to_key_name(UIKeyboardHIDUsage::KeyboardDeleteOrBackspace),
            Some("backspace")
        );
        assert_eq!(
            hid_usage_to_key_name(UIKeyboardHIDUsage::KeyboardUpArrow),
            Some("up")
        );
        assert!(is_modifier_usage(UIKeyboardHIDUsage::KeyboardLeftGUI));
        assert!(!is_modifier_usage(UIKeyboardHIDUsage::KeyboardA));

        let flags = UIKeyModifierFlags::Command
            | UIKeyModifierFlags::Shift
            | UIKeyModifierFlags::AlphaShift;
        let mods = modifiers(flags);
        assert!(mods.platform && mods.shift && !mods.control && !mods.alt);
        assert!(capslock(flags).on);
    }
}
