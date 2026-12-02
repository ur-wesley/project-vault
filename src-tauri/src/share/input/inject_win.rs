//! Persistent Win32 `SendInput` injector thread:
//! - No per-event `Enigo::new` overhead.
//! - Uses `KEYEVENTF_SCANCODE` + `KEYEVENTF_EXTENDEDKEY` resolved from USB HID
//!   usage ID (`keys.rs`) so non-US layouts (QWERTZ/AZERTY) and AltGr/arrows work.
//! - Detects UIPI (`SendInput` returning 0 with `ERROR_ACCESS_DENIED`) when
//!   targeting an elevated foreground window and surfaces `uipi_blocked`.

use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::GetLastError;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL,
    MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, VIRTUAL_KEY,
};

use super::{note_button_edge, note_key_edge, set_uipi_blocked, InputEvent, MouseButton};
use crate::error::{codes, StableError};

struct InjectMsg {
    ev: InputEvent,
    swap_ctrl_cmd: bool,
}

static INJECTOR_TX: OnceLock<Mutex<Option<SyncSender<InjectMsg>>>> = OnceLock::new();

fn ensure_injector_tx() -> Result<SyncSender<InjectMsg>, StableError> {
    let slot = INJECTOR_TX.get_or_init(|| Mutex::new(None));
    let mut guard = slot
        .lock()
        .map_err(|_| StableError::new(codes::INTERNAL, "injector lock poisoned"))?;
    if let Some(tx) = guard.as_ref() {
        return Ok(tx.clone());
    }
    let (tx, rx) = sync_channel::<InjectMsg>(512);
    std::thread::Builder::new()
        .name("vault-share-win-inject".into())
        .spawn(move || {
            let mut batch: Vec<InjectMsg> = Vec::with_capacity(32);
            while let Ok(first) = rx.recv() {
                batch.clear();
                batch.push(first);
                while batch.len() < 32 {
                    match rx.try_recv() {
                        Ok(next) => batch.push(next),
                        Err(_) => break,
                    }
                }
                let mut i = 0;
                while i < batch.len() {
                    if let InputEvent::MouseRel { dx, dy } = batch[i].ev {
                        let mut sum_dx = dx;
                        let mut sum_dy = dy;
                        let swap = batch[i].swap_ctrl_cmd;
                        i += 1;
                        while i < batch.len() {
                            if let InputEvent::MouseRel { dx: ndx, dy: ndy } = batch[i].ev {
                                sum_dx = sum_dx.saturating_add(ndx);
                                sum_dy = sum_dy.saturating_add(ndy);
                                i += 1;
                            } else {
                                break;
                            }
                        }
                        if sum_dx != 0 || sum_dy != 0 {
                            let _ = perform_send_input(
                                &InputEvent::MouseRel {
                                    dx: sum_dx,
                                    dy: sum_dy,
                                },
                                swap,
                            );
                        }
                    } else {
                        let msg = &batch[i];
                        let _ = perform_send_input(&msg.ev, msg.swap_ctrl_cmd);
                        i += 1;
                    }
                }
            }
        })
        .map_err(|e| StableError::new(codes::INTERNAL, format!("injector thread: {e}")))?;
    *guard = Some(tx.clone());
    Ok(tx)
}

pub fn inject(ev: &InputEvent, swap_ctrl_cmd: bool) -> Result<(), StableError> {
    let tx = ensure_injector_tx()?;
    if tx
        .try_send(InjectMsg {
            ev: ev.clone(),
            swap_ctrl_cmd,
        })
        .is_err()
    {
        // Only drop redundant MouseRel under extreme backlog; return Ok so Tokio reader stays non-blocking.
        if !matches!(ev, InputEvent::MouseRel { .. }) {
            return Err(StableError::new(codes::INTERNAL, "share inject queue full"));
        }
    }
    Ok(())
}

fn send_inputs(inputs: &[INPUT]) -> Result<(), String> {
    if inputs.is_empty() {
        return Ok(());
    }
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        let err = unsafe { GetLastError().0 };
        // ERROR_ACCESS_DENIED (5) indicates UIPI blocked injection into an elevated window.
        if err == 5 {
            set_uipi_blocked(true);
            return Err("share inject blocked by Windows UIPI (elevated window focused)".into());
        }
        return Err(format!("share SendInput failed (GetLastError={err})"));
    }
    set_uipi_blocked(false);
    Ok(())
}

fn perform_send_input(ev: &InputEvent, swap_ctrl_cmd: bool) -> Result<(), String> {
    match ev {
        InputEvent::MouseRel { dx, dy } => {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: *dx,
                        dy: *dy,
                        dwFlags: MOUSEEVENTF_MOVE,
                        ..Default::default()
                    },
                },
            };
            send_inputs(&[input])
        }
        InputEvent::MouseDown { button } | InputEvent::MouseUp { button } => {
            let down = matches!(ev, InputEvent::MouseDown { .. });
            let (flags, data) = match (button, down) {
                (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
                (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
                (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, 1),
                (MouseButton::Back, false) => (MOUSEEVENTF_XUP, 1),
                (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, 2),
                (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, 2),
            };
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        mouseData: data,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            };
            send_inputs(&[input])?;
            note_button_edge(*button, down);
            Ok(())
        }
        InputEvent::Wheel { dx, dy } => {
            let mut list = Vec::new();
            if *dy != 0 {
                list.push(INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            mouseData: (*dy * 120) as u32,
                            dwFlags: MOUSEEVENTF_WHEEL,
                            ..Default::default()
                        },
                    },
                });
            }
            if *dx != 0 {
                list.push(INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            mouseData: (*dx * 120) as u32,
                            dwFlags: MOUSEEVENTF_HWHEEL,
                            ..Default::default()
                        },
                    },
                });
            }
            send_inputs(&list)
        }
        InputEvent::KeyDown {
            keycode,
            text,
            hid,
            scancode,
            extended,
        }
        | InputEvent::KeyUp {
            keycode,
            text,
            hid,
            scancode,
            extended,
        } => {
            let down = matches!(ev, InputEvent::KeyDown { .. });
            let mapped_hid = if *hid != 0 {
                crate::share::keys::map_hid_modifiers(*hid, swap_ctrl_cmd)
            } else {
                0
            };
            if mapped_hid != 0 {
                if let Some((sc, ext, vk)) = crate::share::keys::win_from_hid(mapped_hid) {
                    let mut flags = KEYEVENTF_SCANCODE;
                    if ext {
                        flags |= KEYEVENTF_EXTENDEDKEY;
                    }
                    if !down {
                        flags |= KEYEVENTF_KEYUP;
                    }
                    let input = INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: VIRTUAL_KEY(0),
                                wScan: sc,
                                dwFlags: flags,
                                ..Default::default()
                            },
                        },
                    };
                    send_inputs(&[input])?;
                    note_key_edge(vk, mapped_hid, down);
                    return Ok(());
                }
            }
            if *scancode != 0 {
                let mut flags = KEYEVENTF_SCANCODE;
                if *extended {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                if !down {
                    flags |= KEYEVENTF_KEYUP;
                }
                let input = INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: *scancode,
                            dwFlags: flags,
                            ..Default::default()
                        },
                    },
                };
                send_inputs(&[input])?;
                note_key_edge(*keycode, *hid, down);
                return Ok(());
            }
            if *keycode != 0 {
                let flags = if down { Default::default() } else { KEYEVENTF_KEYUP };
                let input = INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(*keycode),
                            wScan: 0,
                            dwFlags: flags,
                            ..Default::default()
                        },
                    },
                };
                send_inputs(&[input])?;
                note_key_edge(*keycode, *hid, down);
                return Ok(());
            }
            if !text.is_empty() && down {
                let mut inputs = Vec::new();
                for u in text.encode_utf16() {
                    inputs.push(INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: VIRTUAL_KEY(0),
                                wScan: u,
                                dwFlags: KEYEVENTF_UNICODE,
                                ..Default::default()
                            },
                        },
                    });
                    inputs.push(INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: VIRTUAL_KEY(0),
                                wScan: u,
                                dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                                ..Default::default()
                            },
                        },
                    });
                }
                return send_inputs(&inputs);
            }
            Ok(())
        }
        InputEvent::MouseMove { .. } | InputEvent::Enter { .. } | InputEvent::Leave { .. } => Ok(()),
    }
}
