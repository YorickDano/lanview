#[cfg(windows)]
pub mod windows;

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};

use anyhow::Result;
use thiserror::Error;
use tracing::{debug, warn};

use crate::protocol::{InputEvent, MonitorRect, MouseButton, RemoteKey};

const INPUT_QUEUE_CAPACITY: usize = 128;
pub const MAX_TEXT_CHARS: usize = 64;
pub const MAX_COMBO_KEYS: usize = 6;
pub const MAX_REL_DELTA: i32 = 2000;
pub const MAX_WHEEL_DELTA: i32 = 1200;

#[derive(Debug, Error)]
pub enum InputError {
    #[error("input blocked by Windows UIPI (foreground window requires Administrator privileges)")]
    BlockedByUipi,
}

/// Platform-specific input injection backend.
pub trait InputInjector: Send {
    fn apply(&mut self, event: &InputEvent, target: MonitorRect) -> Result<()>;
}

/// Initializes process-level DPI awareness on supported platforms (Windows Per-Monitor V2)
/// so monitor coordinates and `SendInput` desktop bounds stay pixel-accurate on scaled displays.
pub fn init_dpi_awareness() {
    #[cfg(windows)]
    windows::init_dpi_awareness();
}

#[cfg(windows)]
pub fn default_injector() -> Box<dyn InputInjector> {
    Box::new(windows::WindowsInputInjector::new())
}

#[cfg(not(windows))]
pub fn default_injector() -> Box<dyn InputInjector> {
    Box::new(NoopInjector)
}

#[cfg(not(windows))]
struct NoopInjector;

#[cfg(not(windows))]
impl InputInjector for NoopInjector {
    fn apply(&mut self, _event: &InputEvent, _target: MonitorRect) -> Result<()> {
        Ok(())
    }
}

/// Maps normalized monitor coordinates `(nx, ny) in [0.0, 1.0]` to Windows `SendInput`
/// absolute virtual-desktop coordinates (`0..=65535`).
///
/// Works with multi-monitor layouts including negative-offset secondary displays.
pub fn normalized_to_virtual_abs(
    nx: f32,
    ny: f32,
    monitor: MonitorRect,
    virtual_screen: MonitorRect,
) -> Option<(i32, i32)> {
    if !nx.is_finite() || !ny.is_finite() {
        return None;
    }
    let mw = monitor.width();
    let mh = monitor.height();
    let vw = virtual_screen.width();
    let vh = virtual_screen.height();
    if mw <= 0 || mh <= 0 || vw <= 0 || vh <= 0 {
        return None;
    }

    let clamped_x = f64::from(nx.clamp(0.0, 1.0));
    let clamped_y = f64::from(ny.clamp(0.0, 1.0));

    let px = f64::from(monitor.left) + clamped_x * f64::from((mw - 1).max(0));
    let py = f64::from(monitor.top) + clamped_y * f64::from((mh - 1).max(0));

    let dx = (((px - f64::from(virtual_screen.left)) + 0.5) * 65536.0 / f64::from(vw)).floor();
    let dy = (((py - f64::from(virtual_screen.top)) + 0.5) * 65536.0 / f64::from(vh)).floor();

    Some((
        (dx as i32).clamp(0, 65535),
        (dy as i32).clamp(0, 65535),
    ))
}

/// Sanitizes an incoming `InputEvent` before dispatch. Returns `None` if malformed/invalid.
pub fn sanitize_event(event: InputEvent) -> Option<InputEvent> {
    match event {
        InputEvent::MouseMove { x, y } => {
            if !x.is_finite() || !y.is_finite() {
                return None;
            }
            Some(InputEvent::MouseMove {
                x: x.clamp(0.0, 1.0),
                y: y.clamp(0.0, 1.0),
            })
        }
        InputEvent::MouseMoveRel { dx, dy } => {
            let dx = dx.clamp(-MAX_REL_DELTA, MAX_REL_DELTA);
            let dy = dy.clamp(-MAX_REL_DELTA, MAX_REL_DELTA);
            if dx == 0 && dy == 0 {
                return None;
            }
            Some(InputEvent::MouseMoveRel { dx, dy })
        }
        InputEvent::MouseDown { button, x, y } => {
            let (x, y) = sanitize_opt_coords(x, y)?;
            Some(InputEvent::MouseDown { button, x, y })
        }
        InputEvent::MouseUp { button, x, y } => {
            let (x, y) = sanitize_opt_coords(x, y)?;
            Some(InputEvent::MouseUp { button, x, y })
        }
        InputEvent::MouseClick {
            button,
            x,
            y,
            modifiers,
        } => {
            let (x, y) = sanitize_opt_coords(x, y)?;
            let modifiers: Vec<RemoteKey> = modifiers.into_iter().take(MAX_COMBO_KEYS).collect();
            Some(InputEvent::MouseClick {
                button,
                x,
                y,
                modifiers,
            })
        }
        InputEvent::MouseWheel { dx, dy, x, y } => {
            let (x, y) = sanitize_opt_coords(x, y)?;
            let dx = dx.clamp(-MAX_WHEEL_DELTA, MAX_WHEEL_DELTA);
            let dy = dy.clamp(-MAX_WHEEL_DELTA, MAX_WHEEL_DELTA);
            if dx == 0 && dy == 0 {
                return None;
            }
            Some(InputEvent::MouseWheel { dx, dy, x, y })
        }
        InputEvent::KeyDown { code } => Some(InputEvent::KeyDown { code }),
        InputEvent::KeyUp { code } => Some(InputEvent::KeyUp { code }),
        InputEvent::KeyCombo { keys } => {
            let keys: Vec<RemoteKey> = keys.into_iter().take(MAX_COMBO_KEYS).collect();
            if keys.is_empty() {
                return None;
            }
            Some(InputEvent::KeyCombo { keys })
        }
        InputEvent::Text { value } => {
            let cleaned: String = value
                .chars()
                .filter(|c| !c.is_control())
                .take(MAX_TEXT_CHARS)
                .collect();
            if cleaned.is_empty() {
                return None;
            }
            Some(InputEvent::Text { value: cleaned })
        }
        InputEvent::ReleaseAll => Some(InputEvent::ReleaseAll),
    }
}

fn sanitize_opt_coords(x: Option<f32>, y: Option<f32>) -> Option<(Option<f32>, Option<f32>)> {
    match (x, y) {
        (Some(xv), Some(yv)) => {
            if !xv.is_finite() || !yv.is_finite() {
                return None;
            }
            Some((Some(xv.clamp(0.0, 1.0)), Some(yv.clamp(0.0, 1.0))))
        }
        (None, None) => Some((None, None)),
        _ => None,
    }
}

/// Tracks currently held mouse buttons and keys so we can guarantee clean release
/// on disconnect, host pause, lock screen, kick, or mode switch.
#[derive(Debug, Default)]
pub struct PressedState {
    buttons: HashSet<MouseButton>,
    keys: HashSet<RemoteKey>,
}

impl PressedState {
    pub fn apply(
        &mut self,
        injector: &mut dyn InputInjector,
        event: &InputEvent,
        target: MonitorRect,
    ) -> Result<()> {
        match event {
            InputEvent::ReleaseAll => {
                self.release_all(injector, target);
                Ok(())
            }
            InputEvent::MouseDown { button, .. } => {
                self.buttons.insert(*button);
                injector.apply(event, target)
            }
            InputEvent::MouseUp { button, .. } => {
                self.buttons.remove(button);
                injector.apply(event, target)
            }
            InputEvent::KeyDown { code } => {
                self.keys.insert(*code);
                injector.apply(event, target)
            }
            InputEvent::KeyUp { code } => {
                self.keys.remove(code);
                injector.apply(event, target)
            }
            _ => injector.apply(event, target),
        }
    }

    pub fn release_all(&mut self, injector: &mut dyn InputInjector, target: MonitorRect) {
        for button in self.buttons.drain() {
            let up = InputEvent::MouseUp {
                button,
                x: None,
                y: None,
            };
            if let Err(err) = injector.apply(&up, target) {
                debug!("failed to release mouse button {button:?}: {err}");
            }
        }
        for code in self.keys.drain() {
            let up = InputEvent::KeyUp { code };
            if let Err(err) = injector.apply(&up, target) {
                debug!("failed to release key {code:?}: {err}");
            }
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.buttons.is_empty() && self.keys.is_empty()
    }
}

enum InputCommand {
    Apply {
        event: InputEvent,
        target: MonitorRect,
    },
    ReleaseAll {
        target: MonitorRect,
    },
    Shutdown,
}

/// Asynchronous-friendly dispatcher backed by a dedicated OS thread so `SendInput`
/// calls execute sequentially and never block Tokio worker threads.
pub struct InputDispatcher {
    tx: SyncSender<InputCommand>,
    release_pending: Arc<AtomicBool>,
    _worker: Option<JoinHandle<()>>,
}

impl InputDispatcher {
    pub fn spawn(
        mut injector: Box<dyn InputInjector>,
        on_uipi_blocked: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let (tx, rx) = mpsc::sync_channel::<InputCommand>(INPUT_QUEUE_CAPACITY);
        let release_pending = Arc::new(AtomicBool::new(false));
        let release_flag = Arc::clone(&release_pending);

        let worker = thread::Builder::new()
            .name("lanview-input".to_string())
            .spawn(move || {
                let mut pressed = PressedState::default();
                let mut last_target = MonitorRect {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1080,
                };

                while let Ok(cmd) = rx.recv() {
                    if release_flag.swap(false, Ordering::SeqCst) {
                        pressed.release_all(&mut *injector, last_target);
                    }
                    match cmd {
                        InputCommand::Apply { event, target } => {
                            last_target = target;
                            if let Err(err) = pressed.apply(&mut *injector, &event, target) {
                                if err.downcast_ref::<InputError>().is_some() {
                                    if let Some(cb) = &on_uipi_blocked {
                                        cb();
                                    }
                                    debug!("{err}");
                                } else {
                                    warn!("input injection failed: {err}");
                                }
                            }
                        }
                        InputCommand::ReleaseAll { target } => {
                            last_target = target;
                            pressed.release_all(&mut *injector, target);
                        }
                        InputCommand::Shutdown => {
                            pressed.release_all(&mut *injector, last_target);
                            break;
                        }
                    }
                }
                pressed.release_all(&mut *injector, last_target);
            })
            .expect("failed to spawn lanview-input OS thread");

        Self {
            tx,
            release_pending,
            _worker: Some(worker),
        }
    }

    pub fn dispatch(&self, event: InputEvent, target: MonitorRect) {
        let Some(event) = sanitize_event(event) else {
            return;
        };
        let is_droppable = matches!(
            event,
            InputEvent::MouseMove { .. }
                | InputEvent::MouseMoveRel { .. }
                | InputEvent::MouseWheel { .. }
        );
        match self.tx.try_send(InputCommand::Apply { event, target }) {
            Ok(()) => {}
            Err(TrySendError::Full(cmd)) => {
                if !is_droppable {
                    // Never drop state-changing Up/Down/Key/Release events.
                    let _ = self.tx.send(cmd);
                }
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    pub fn release_all(&self, target: MonitorRect) {
        self.release_pending.store(true, Ordering::SeqCst);
        let _ = self.tx.try_send(InputCommand::ReleaseAll { target });
    }

    pub fn shutdown(&self) {
        self.release_pending.store(true, Ordering::SeqCst);
        let _ = self.tx.try_send(InputCommand::Shutdown);
    }
}

impl Drop for InputDispatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct RecordingInjector {
        events: Vec<InputEvent>,
    }

    impl InputInjector for RecordingInjector {
        fn apply(&mut self, event: &InputEvent, _target: MonitorRect) -> Result<()> {
            self.events.push(event.clone());
            Ok(())
        }
    }

    #[test]
    fn single_monitor_mapping_hits_edges_and_center() {
        let m = MonitorRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let (x0, y0) = normalized_to_virtual_abs(0.0, 0.0, m, m).unwrap();
        let (xc, yc) = normalized_to_virtual_abs(0.5, 0.5, m, m).unwrap();
        let (x1, y1) = normalized_to_virtual_abs(1.0, 1.0, m, m).unwrap();

        assert_eq!((x0 * 1920) / 65536, 0);
        assert_eq!((y0 * 1080) / 65536, 0);
        assert!(((xc * 1920) / 65536 - 960).abs() <= 1);
        assert!(((yc * 1080) / 65536 - 540).abs() <= 1);
        assert_eq!((x1 * 1920) / 65536, 1919);
        assert_eq!((y1 * 1080) / 65536, 1079);
    }

    #[test]
    fn dual_monitor_with_negative_left_display_maps_exact_pixels() {
        let left_mon = MonitorRect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let primary_mon = MonitorRect {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1440,
        };
        let vscreen = MonitorRect {
            left: -1920,
            top: 0,
            right: 2560,
            bottom: 1440,
        };

        // Top-left of negative left monitor -> pixel (-1920, 0)
        let (lx0, ly0) = normalized_to_virtual_abs(0.0, 0.0, left_mon, vscreen).unwrap();
        assert_eq!(-1920 + (lx0 * 4480) / 65536, -1920);
        assert_eq!((ly0 * 1440) / 65536, 0);

        // Bottom-right of left monitor -> pixel (-1, 1079)
        let (lx1, ly1) = normalized_to_virtual_abs(1.0, 1.0, left_mon, vscreen).unwrap();
        assert_eq!(-1920 + (lx1 * 4480) / 65536, -1);
        assert_eq!((ly1 * 1440) / 65536, 1079);

        // Top-left of primary monitor -> pixel (0, 0)
        let (px0, py0) = normalized_to_virtual_abs(0.0, 0.0, primary_mon, vscreen).unwrap();
        assert_eq!(-1920 + (px0 * 4480) / 65536, 0);
        assert_eq!((py0 * 1440) / 65536, 0);

        // Bottom-right of primary monitor -> pixel (2559, 1439)
        let (px1, py1) = normalized_to_virtual_abs(1.0, 1.0, primary_mon, vscreen).unwrap();
        assert_eq!(-1920 + (px1 * 4480) / 65536, 2559);
        assert_eq!((py1 * 1440) / 65536, 1439);
    }

    #[test]
    fn non_finite_coordinates_are_rejected() {
        let m = MonitorRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        assert!(normalized_to_virtual_abs(f32::NAN, 0.5, m, m).is_none());
        assert!(normalized_to_virtual_abs(0.5, f32::INFINITY, m, m).is_none());
        assert!(sanitize_event(InputEvent::MouseMove {
            x: f32::NAN,
            y: 0.2
        })
        .is_none());
    }

    #[test]
    fn pressed_state_releases_all_held_buttons_and_keys_idempotently() {
        let mut inj = RecordingInjector::default();
        let mut pressed = PressedState::default();
        let rect = MonitorRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };

        pressed
            .apply(
                &mut inj,
                &InputEvent::MouseDown {
                    button: MouseButton::Left,
                    x: Some(0.5),
                    y: Some(0.5),
                },
                rect,
            )
            .unwrap();
        pressed
            .apply(
                &mut inj,
                &InputEvent::KeyDown {
                    code: RemoteKey::Control,
                },
                rect,
            )
            .unwrap();
        assert!(!pressed.is_empty());

        pressed.release_all(&mut inj, rect);
        assert!(pressed.is_empty());
        assert!(inj.events.contains(&InputEvent::MouseUp {
            button: MouseButton::Left,
            x: None,
            y: None,
        }));
        assert!(inj.events.contains(&InputEvent::KeyUp {
            code: RemoteKey::Control,
        }));

        let count_after_first = inj.events.len();
        pressed.release_all(&mut inj, rect);
        assert_eq!(inj.events.len(), count_after_first);
    }
}
