//! Hardware keyboard support through `UIPress` (iOS 13.4+).
//!
//! Text typed while the view is first responder keeps arriving through `UIKeyInput`, so presses
//! that UIKit turns into text are left to the responder chain in that case. Modifier changes,
//! Command/Control shortcuts and non-text keys (arrows, Escape, function keys, ...) are delivered
//! here. When no text input is active, every key is delivered here.

use std::cell::{Cell, RefCell};

use objc2::rc::Retained;
use objc2::ClassType;
use objc2_foundation::{MainThreadMarker, NSSet};
use objc2_ui_kit::{UIKey, UIPress};

use super::app_state::{self, EventWrapper};
use crate::event::{ElementState, Event, KeyEvent, Modifiers, WindowEvent};
use crate::keyboard::{
    Key, KeyCode, KeyLocation, ModifiersState, NamedKey, NativeKey, NativeKeyCode, PhysicalKey,
};
use crate::platform_impl::platform::DEVICE_ID;
use crate::platform_impl::KeyEventExtra;
use crate::window::WindowId as RootWindowId;

// `UIKeyModifierFlags`.
const FLAG_SHIFT: isize = 1 << 17;
const FLAG_CONTROL: isize = 1 << 18;
const FLAG_ALTERNATE: isize = 1 << 19;
const FLAG_COMMAND: isize = 1 << 20;

#[derive(Debug, Default)]
pub(crate) struct KeyboardState {
    modifiers: Cell<ModifiersState>,
    /// HID usages whose press was delivered, so the release is delivered too.
    delivered: RefCell<Vec<isize>>,
}

impl KeyboardState {
    /// Handles presses and returns those that should continue along the responder chain.
    pub(crate) fn handle_presses(
        &self,
        mtm: MainThreadMarker,
        window_id: RootWindowId,
        presses: &NSSet<UIPress>,
        state: ElementState,
        text_input_active: bool,
    ) -> Vec<Retained<UIPress>> {
        let mut events = Vec::new();
        let mut unhandled = Vec::new();
        for press in presses.iter() {
            let Some(key) = (unsafe { press.key(mtm) }) else {
                unhandled.push(press.retain());
                continue;
            };
            let usage = unsafe { key.keyCode() }.0 as isize;
            let flags = unsafe { key.modifierFlags() }.0;
            let modifier = modifier_for_usage(usage);
            self.update_modifiers(window_id, flags, modifier, state, &mut events);
            if modifier.is_some() {
                // Modifier presses never produce text; let UIKit see them as well.
                self.push_key(window_id, &key, usage, flags, state, &mut events);
                unhandled.push(press.retain());
                continue;
            }

            let deliver = match state {
                ElementState::Pressed => {
                    let shortcut = flags & (FLAG_COMMAND | FLAG_CONTROL) != 0;
                    let deliver = !text_input_active || shortcut || is_non_text_key(usage);
                    if deliver {
                        self.delivered.borrow_mut().push(usage);
                    }
                    deliver
                },
                ElementState::Released => {
                    let mut delivered = self.delivered.borrow_mut();
                    let index = delivered.iter().position(|&pressed| pressed == usage);
                    index.map(|index| delivered.swap_remove(index)).is_some()
                },
            };
            if deliver {
                self.push_key(window_id, &key, usage, flags, state, &mut events);
            } else {
                unhandled.push(press.retain());
            }
        }
        app_state::handle_nonuser_events(mtm, events);
        unhandled
    }

    /// Releases delivered keys and clears modifiers, e.g. when the window loses focus.
    pub(crate) fn reset(&self, mtm: MainThreadMarker, window_id: RootWindowId) {
        let mut events = Vec::new();
        for usage in self.delivered.take() {
            let (physical_key, logical_key, location) = describe(usage, None);
            events.push(key_event(
                window_id,
                physical_key,
                logical_key,
                location,
                None,
                ElementState::Released,
            ));
        }
        if !self.modifiers.get().is_empty() {
            self.modifiers.set(ModifiersState::empty());
            events.push(modifiers_event(window_id, ModifiersState::empty()));
        }
        app_state::handle_nonuser_events(mtm, events);
    }

    fn update_modifiers(
        &self,
        window_id: RootWindowId,
        flags: isize,
        modifier: Option<ModifiersState>,
        state: ElementState,
        events: &mut Vec<EventWrapper>,
    ) {
        let mut modifiers = ModifiersState::empty();
        modifiers.set(ModifiersState::SHIFT, flags & FLAG_SHIFT != 0);
        modifiers.set(ModifiersState::CONTROL, flags & FLAG_CONTROL != 0);
        modifiers.set(ModifiersState::ALT, flags & FLAG_ALTERNATE != 0);
        modifiers.set(ModifiersState::SUPER, flags & FLAG_COMMAND != 0);
        // The flags of a modifier key's own press may not reflect that key yet.
        if let Some(modifier) = modifier {
            modifiers.set(modifier, state == ElementState::Pressed);
        }
        if self.modifiers.replace(modifiers) != modifiers {
            events.push(modifiers_event(window_id, modifiers));
        }
    }

    fn push_key(
        &self,
        window_id: RootWindowId,
        key: &UIKey,
        usage: isize,
        flags: isize,
        state: ElementState,
        events: &mut Vec<EventWrapper>,
    ) {
        let shortcut = flags & (FLAG_COMMAND | FLAG_CONTROL) != 0;
        let characters = unsafe {
            if shortcut {
                key.charactersIgnoringModifiers()
            } else {
                key.characters()
            }
        }
        .to_string();
        let (physical_key, logical_key, location) = describe(usage, Some(&characters));
        let text = match (&logical_key, state) {
            (Key::Character(text), ElementState::Pressed) if !shortcut => Some(text.clone()),
            _ => None,
        };
        events.push(key_event(window_id, physical_key, logical_key, location, text, state));
    }
}

fn key_event(
    window_id: RootWindowId,
    physical_key: PhysicalKey,
    logical_key: Key,
    location: KeyLocation,
    text: Option<smol_str::SmolStr>,
    state: ElementState,
) -> EventWrapper {
    EventWrapper::StaticEvent(Event::WindowEvent {
        window_id,
        event: WindowEvent::KeyboardInput {
            device_id: DEVICE_ID,
            event: KeyEvent {
                physical_key,
                logical_key,
                text,
                location,
                state,
                repeat: false,
                platform_specific: KeyEventExtra {},
            },
            is_synthetic: false,
        },
    })
}

fn modifiers_event(window_id: RootWindowId, state: ModifiersState) -> EventWrapper {
    EventWrapper::StaticEvent(Event::WindowEvent {
        window_id,
        event: WindowEvent::ModifiersChanged(Modifiers::from(state)),
    })
}

fn modifier_for_usage(usage: isize) -> Option<ModifiersState> {
    match usage {
        0xe0 | 0xe4 => Some(ModifiersState::CONTROL),
        0xe1 | 0xe5 => Some(ModifiersState::SHIFT),
        0xe2 | 0xe6 => Some(ModifiersState::ALT),
        0xe3 | 0xe7 => Some(ModifiersState::SUPER),
        _ => None,
    }
}

/// Keys that UIKit does not turn into `UIKeyInput` text.
///
/// This includes Return and keypad Enter: UIKit does not call `insertText:` for a hardware Return
/// on a view that only adopts `UIKeyInput`, so it is delivered as `NamedKey::Enter` with the
/// current modifiers (e.g. Shift) instead of being passed along the responder chain.
fn is_non_text_key(usage: isize) -> bool {
    matches!(usage, 0x28 | 0x29 | 0x3a..=0x45 | 0x49..=0x52 | 0x58)
}

/// Maps a `UIKeyboardHIDUsage` and the key's characters to winit keys.
fn describe(usage: isize, characters: Option<&str>) -> (PhysicalKey, Key, KeyLocation) {
    use KeyCode::*;
    let code = match usage {
        0x04..=0x1d => {
            const LETTERS: [KeyCode; 26] = [
                KeyA, KeyB, KeyC, KeyD, KeyE, KeyF, KeyG, KeyH, KeyI, KeyJ, KeyK, KeyL, KeyM, KeyN,
                KeyO, KeyP, KeyQ, KeyR, KeyS, KeyT, KeyU, KeyV, KeyW, KeyX, KeyY, KeyZ,
            ];
            Some(LETTERS[(usage - 0x04) as usize])
        },
        0x1e..=0x27 => {
            const DIGITS: [KeyCode; 10] =
                [Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9, Digit0];
            Some(DIGITS[(usage - 0x1e) as usize])
        },
        0x3a..=0x45 => {
            const FUNCTION: [KeyCode; 12] = [F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12];
            Some(FUNCTION[(usage - 0x3a) as usize])
        },
        0x59..=0x61 => {
            const KEYPAD: [KeyCode; 9] =
                [Numpad1, Numpad2, Numpad3, Numpad4, Numpad5, Numpad6, Numpad7, Numpad8, Numpad9];
            Some(KEYPAD[(usage - 0x59) as usize])
        },
        0x28 => Some(Enter),
        0x29 => Some(Escape),
        0x2a => Some(Backspace),
        0x2b => Some(Tab),
        0x2c => Some(Space),
        0x2d => Some(Minus),
        0x2e => Some(Equal),
        0x2f => Some(BracketLeft),
        0x30 => Some(BracketRight),
        0x31 => Some(Backslash),
        0x33 => Some(Semicolon),
        0x34 => Some(Quote),
        0x35 => Some(Backquote),
        0x36 => Some(Comma),
        0x37 => Some(Period),
        0x38 => Some(Slash),
        0x39 => Some(CapsLock),
        0x49 => Some(Insert),
        0x4a => Some(Home),
        0x4b => Some(PageUp),
        0x4c => Some(Delete),
        0x4d => Some(End),
        0x4e => Some(PageDown),
        0x4f => Some(ArrowRight),
        0x50 => Some(ArrowLeft),
        0x51 => Some(ArrowDown),
        0x52 => Some(ArrowUp),
        0x53 => Some(NumLock),
        0x54 => Some(NumpadDivide),
        0x55 => Some(NumpadMultiply),
        0x56 => Some(NumpadSubtract),
        0x57 => Some(NumpadAdd),
        0x58 => Some(NumpadEnter),
        0x62 => Some(Numpad0),
        0x63 => Some(NumpadDecimal),
        0xe0 => Some(ControlLeft),
        0xe1 => Some(ShiftLeft),
        0xe2 => Some(AltLeft),
        0xe3 => Some(SuperLeft),
        0xe4 => Some(ControlRight),
        0xe5 => Some(ShiftRight),
        0xe6 => Some(AltRight),
        0xe7 => Some(SuperRight),
        _ => None,
    };
    let location = match usage {
        0xe0..=0xe3 => KeyLocation::Left,
        0xe4..=0xe7 => KeyLocation::Right,
        0x53..=0x63 => KeyLocation::Numpad,
        _ => KeyLocation::Standard,
    };
    let named = code.and_then(named_key);
    let logical_key = match (named, characters) {
        (Some(named), _) => Key::Named(named),
        (None, Some(characters)) if !characters.is_empty() => {
            Key::Character(smol_str::SmolStr::new(characters))
        },
        _ => Key::Unidentified(NativeKey::Unidentified),
    };
    let physical_key = match code {
        Some(code) => PhysicalKey::Code(code),
        None => PhysicalKey::Unidentified(NativeKeyCode::Unidentified),
    };
    (physical_key, logical_key, location)
}

fn named_key(code: KeyCode) -> Option<NamedKey> {
    use KeyCode::*;
    Some(match code {
        Enter | NumpadEnter => NamedKey::Enter,
        Escape => NamedKey::Escape,
        Backspace => NamedKey::Backspace,
        Tab => NamedKey::Tab,
        Space => NamedKey::Space,
        CapsLock => NamedKey::CapsLock,
        NumLock => NamedKey::NumLock,
        Insert => NamedKey::Insert,
        Home => NamedKey::Home,
        PageUp => NamedKey::PageUp,
        Delete => NamedKey::Delete,
        End => NamedKey::End,
        PageDown => NamedKey::PageDown,
        ArrowRight => NamedKey::ArrowRight,
        ArrowLeft => NamedKey::ArrowLeft,
        ArrowDown => NamedKey::ArrowDown,
        ArrowUp => NamedKey::ArrowUp,
        ControlLeft | ControlRight => NamedKey::Control,
        ShiftLeft | ShiftRight => NamedKey::Shift,
        AltLeft | AltRight => NamedKey::Alt,
        SuperLeft | SuperRight => NamedKey::Super,
        F1 => NamedKey::F1,
        F2 => NamedKey::F2,
        F3 => NamedKey::F3,
        F4 => NamedKey::F4,
        F5 => NamedKey::F5,
        F6 => NamedKey::F6,
        F7 => NamedKey::F7,
        F8 => NamedKey::F8,
        F9 => NamedKey::F9,
        F10 => NamedKey::F10,
        F11 => NamedKey::F11,
        F12 => NamedKey::F12,
        _ => return None,
    })
}
