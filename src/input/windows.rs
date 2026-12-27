use std::mem::size_of;

use anyhow::Result;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC,
    MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEINPUT, MapVirtualKeyW, SendInput, VIRTUAL_KEY, VK_0, VK_1, VK_2, VK_3, VK_4, VK_5, VK_6,
    VK_7, VK_8, VK_9, VK_A, VK_B, VK_BACK, VK_C, VK_CONTROL, VK_D, VK_DELETE, VK_DOWN, VK_E,
    VK_END, VK_ESCAPE, VK_F, VK_F1, VK_F2, VK_F3, VK_F4, VK_F5, VK_F6, VK_F7, VK_F8, VK_F9,
    VK_F10, VK_F11, VK_F12, VK_G, VK_H, VK_HOME, VK_I, VK_J, VK_K, VK_L, VK_LEFT, VK_LWIN, VK_M,
    VK_MENU, VK_N, VK_NEXT, VK_O, VK_P, VK_PRIOR, VK_Q, VK_R, VK_RETURN, VK_RIGHT, VK_S, VK_SHIFT,
    VK_SPACE, VK_T, VK_TAB, VK_U, VK_UP, VK_V, VK_W, VK_X, VK_Y, VK_Z,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::input::{InputError, InputInjector, normalized_to_virtual_abs};
use crate::protocol::{InputEvent, MonitorRect, MouseButton, RemoteKey};

pub fn init_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

pub struct WindowsInputInjector;

impl WindowsInputInjector {
    pub fn new() -> Self {
        Self
    }
}

fn virtual_screen_rect() -> MonitorRect {
    unsafe {
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let width = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let height = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        MonitorRect {
            left,
            top,
            right: left + width,
            bottom: top + height,
        }
    }
}

fn send_inputs(inputs: &[INPUT]) -> Result<()> {
    if inputs.is_empty() {
        return Ok(());
    }
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent == 0 {
        return Err(InputError::BlockedByUipi.into());
    }
    Ok(())
}

fn make_mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn make_abs_move_input(x: f32, y: f32, target: MonitorRect) -> Option<INPUT> {
    let vscreen = virtual_screen_rect();
    let (dx, dy) = normalized_to_virtual_abs(x, y, target, vscreen)?;
    Some(make_mouse_input(
        dx,
        dy,
        0,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    ))
}

fn make_key_input(vk: VIRTUAL_KEY, extended: bool, key_up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(u32::from(vk.0), MAPVK_VK_TO_VSC) as u16 };
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn map_remote_key(key: RemoteKey) -> (VIRTUAL_KEY, bool) {
    match key {
        RemoteKey::Enter => (VK_RETURN, false),
        RemoteKey::Backspace => (VK_BACK, false),
        RemoteKey::Tab => (VK_TAB, false),
        RemoteKey::Escape => (VK_ESCAPE, false),
        RemoteKey::Delete => (VK_DELETE, true),
        RemoteKey::Space => (VK_SPACE, false),
        RemoteKey::ArrowUp => (VK_UP, true),
        RemoteKey::ArrowDown => (VK_DOWN, true),
        RemoteKey::ArrowLeft => (VK_LEFT, true),
        RemoteKey::ArrowRight => (VK_RIGHT, true),
        RemoteKey::Home => (VK_HOME, true),
        RemoteKey::End => (VK_END, true),
        RemoteKey::PageUp => (VK_PRIOR, true),
        RemoteKey::PageDown => (VK_NEXT, true),
        RemoteKey::Control => (VK_CONTROL, false),
        RemoteKey::Alt => (VK_MENU, false),
        RemoteKey::Shift => (VK_SHIFT, false),
        RemoteKey::Meta => (VK_LWIN, true),
        RemoteKey::F1 => (VK_F1, false),
        RemoteKey::F2 => (VK_F2, false),
        RemoteKey::F3 => (VK_F3, false),
        RemoteKey::F4 => (VK_F4, false),
        RemoteKey::F5 => (VK_F5, false),
        RemoteKey::F6 => (VK_F6, false),
        RemoteKey::F7 => (VK_F7, false),
        RemoteKey::F8 => (VK_F8, false),
        RemoteKey::F9 => (VK_F9, false),
        RemoteKey::F10 => (VK_F10, false),
        RemoteKey::F11 => (VK_F11, false),
        RemoteKey::F12 => (VK_F12, false),
        RemoteKey::KeyA => (VK_A, false),
        RemoteKey::KeyB => (VK_B, false),
        RemoteKey::KeyC => (VK_C, false),
        RemoteKey::KeyD => (VK_D, false),
        RemoteKey::KeyE => (VK_E, false),
        RemoteKey::KeyF => (VK_F, false),
        RemoteKey::KeyG => (VK_G, false),
        RemoteKey::KeyH => (VK_H, false),
        RemoteKey::KeyI => (VK_I, false),
        RemoteKey::KeyJ => (VK_J, false),
        RemoteKey::KeyK => (VK_K, false),
        RemoteKey::KeyL => (VK_L, false),
        RemoteKey::KeyM => (VK_M, false),
        RemoteKey::KeyN => (VK_N, false),
        RemoteKey::KeyO => (VK_O, false),
        RemoteKey::KeyP => (VK_P, false),
        RemoteKey::KeyQ => (VK_Q, false),
        RemoteKey::KeyR => (VK_R, false),
        RemoteKey::KeyS => (VK_S, false),
        RemoteKey::KeyT => (VK_T, false),
        RemoteKey::KeyU => (VK_U, false),
        RemoteKey::KeyV => (VK_V, false),
        RemoteKey::KeyW => (VK_W, false),
        RemoteKey::KeyX => (VK_X, false),
        RemoteKey::KeyY => (VK_Y, false),
        RemoteKey::KeyZ => (VK_Z, false),
        RemoteKey::Digit0 => (VK_0, false),
        RemoteKey::Digit1 => (VK_1, false),
        RemoteKey::Digit2 => (VK_2, false),
        RemoteKey::Digit3 => (VK_3, false),
        RemoteKey::Digit4 => (VK_4, false),
        RemoteKey::Digit5 => (VK_5, false),
        RemoteKey::Digit6 => (VK_6, false),
        RemoteKey::Digit7 => (VK_7, false),
        RemoteKey::Digit8 => (VK_8, false),
        RemoteKey::Digit9 => (VK_9, false),
    }
}

impl InputInjector for WindowsInputInjector {
    fn apply(&mut self, event: &InputEvent, target: MonitorRect) -> Result<()> {
        match event {
            InputEvent::MouseMove { x, y } => {
                if let Some(inp) = make_abs_move_input(*x, *y, target) {
                    send_inputs(&[inp])?;
                }
                Ok(())
            }
            InputEvent::MouseMoveRel { dx, dy } => {
                let inp = make_mouse_input(*dx, *dy, 0, MOUSEEVENTF_MOVE);
                send_inputs(&[inp])
            }
            InputEvent::MouseDown { button, x, y } => {
                let mut batch = Vec::with_capacity(2);
                if let (Some(xv), Some(yv)) = (*x, *y)
                    && let Some(mv) = make_abs_move_input(xv, yv, target)
                {
                    batch.push(mv);
                }
                let flag = match button {
                    MouseButton::Left => MOUSEEVENTF_LEFTDOWN,
                    MouseButton::Right => MOUSEEVENTF_RIGHTDOWN,
                    MouseButton::Middle => MOUSEEVENTF_MIDDLEDOWN,
                };
                batch.push(make_mouse_input(0, 0, 0, flag));
                send_inputs(&batch)
            }
            InputEvent::MouseUp { button, x, y } => {
                let mut batch = Vec::with_capacity(2);
                if let (Some(xv), Some(yv)) = (*x, *y)
                    && let Some(mv) = make_abs_move_input(xv, yv, target)
                {
                    batch.push(mv);
                }
                let flag = match button {
                    MouseButton::Left => MOUSEEVENTF_LEFTUP,
                    MouseButton::Right => MOUSEEVENTF_RIGHTUP,
                    MouseButton::Middle => MOUSEEVENTF_MIDDLEUP,
                };
                batch.push(make_mouse_input(0, 0, 0, flag));
                send_inputs(&batch)
            }
            InputEvent::MouseClick {
                button,
                x,
                y,
                modifiers,
            } => {
                let mut batch = Vec::with_capacity(modifiers.len() * 2 + 3);
                if let (Some(xv), Some(yv)) = (*x, *y)
                    && let Some(mv) = make_abs_move_input(xv, yv, target)
                {
                    batch.push(mv);
                }
                for &m in modifiers {
                    let (vk, ext) = map_remote_key(m);
                    batch.push(make_key_input(vk, ext, false));
                }
                let (down_flag, up_flag) = match button {
                    MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
                    MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                    MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
                };
                batch.push(make_mouse_input(0, 0, 0, down_flag));
                batch.push(make_mouse_input(0, 0, 0, up_flag));
                for &m in modifiers.iter().rev() {
                    let (vk, ext) = map_remote_key(m);
                    batch.push(make_key_input(vk, ext, true));
                }
                send_inputs(&batch)
            }
            InputEvent::MouseWheel { dx, dy, x, y } => {
                let mut batch = Vec::with_capacity(3);
                if let (Some(xv), Some(yv)) = (*x, *y)
                    && let Some(mv) = make_abs_move_input(xv, yv, target)
                {
                    batch.push(mv);
                }
                if *dy != 0 {
                    batch.push(make_mouse_input(0, 0, *dy as u32, MOUSEEVENTF_WHEEL));
                }
                if *dx != 0 {
                    batch.push(make_mouse_input(0, 0, *dx as u32, MOUSEEVENTF_HWHEEL));
                }
                send_inputs(&batch)
            }
            InputEvent::KeyDown { code } => {
                let (vk, ext) = map_remote_key(*code);
                send_inputs(&[make_key_input(vk, ext, false)])
            }
            InputEvent::KeyUp { code } => {
                let (vk, ext) = map_remote_key(*code);
                send_inputs(&[make_key_input(vk, ext, true)])
            }
            InputEvent::KeyCombo { keys } => {
                // Atomic press-and-release batch so modifiers are already released in Windows
                // before elevated apps like Task Manager (Ctrl+Shift+Esc) take foreground focus.
                let mut batch = Vec::with_capacity(keys.len() * 2);
                for &k in keys {
                    let (vk, ext) = map_remote_key(k);
                    batch.push(make_key_input(vk, ext, false));
                }
                for &k in keys.iter().rev() {
                    let (vk, ext) = map_remote_key(k);
                    batch.push(make_key_input(vk, ext, true));
                }
                send_inputs(&batch)
            }
            InputEvent::Text { value } => {
                let units: Vec<u16> = value.encode_utf16().collect();
                let mut batch = Vec::with_capacity(units.len() * 2);
                for u in units {
                    batch.push(INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: VIRTUAL_KEY(0),
                                wScan: u,
                                dwFlags: KEYEVENTF_UNICODE,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    });
                    batch.push(INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: VIRTUAL_KEY(0),
                                wScan: u,
                                dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    });
                }
                send_inputs(&batch)
            }
            InputEvent::ReleaseAll => Ok(()),
        }
    }
}
