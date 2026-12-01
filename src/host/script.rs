//! Scripted input for unattended runs: key presses, mouse motion and
//! clicks injected as host events at given times, as if the user made them
//! in the window that has the keyboard focus.
//!
//! Each step runs on its own thread from its start time, so steps may
//! overlap (a key held while the mouse turns the view). The pointer is
//! tracked from the client origin: motion and clicks report both the new
//! position and the relative motion that leads there, as a real mouse
//! does, so that games steering their own cursor with relative input
//! (DirectInput) see it move.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};

use super::keymap::{self, Key};
use super::{HostEvent, push_event};

/// How long a key or button is held by default, and the pause after it.
const HOLD: Duration = Duration::from_millis(120);
const GAP: Duration = Duration::from_millis(400);
/// Mouse motion is delivered in steps of at most this many points, one
/// every `MOVE_INTERVAL`, as a hand-moved mouse reports it.
const MOVE_STEP: f64 = 8.0;
const MOVE_INTERVAL: Duration = Duration::from_millis(10);

/// One scripted action.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    /// A key pressed and held for `hold`.
    Key { key: Key, hold: Duration },
    /// A click of `button` (0 left, 1 right) at client coordinates of the
    /// input window; the pointer moves there first.
    Click { button: u8, x: f64, y: f64 },
    /// The mouse moved by (`dx`, `dy`) points.
    Move { dx: f64, dy: f64 },
}

/// Actions to perform, in order, from a time after the start.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub at: Duration,
    pub actions: Vec<Action>,
}

/// Parses `<seconds>:<action>,<action>...`, where an action is a key name
/// (`down`, `return`, `escape`, `a`, `f1`...) optionally held for a time
/// (`w~1.5`), `click@x;y`, `rclick@x;y` or `move@dx;dy`.
pub fn parse(spec: &str) -> Result<Step> {
    let (at, list) = spec.split_once(':').ok_or_else(|| anyhow!("{spec}: expected <seconds>:<actions>"))?;
    let at = Duration::try_from_secs_f64(at.trim().parse().with_context(|| format!("{spec}: bad time"))?)?;
    let actions = list.split(',').map(|a| action(a.trim())).collect::<Result<Vec<_>>>()?;
    Ok(Step { at, actions })
}

fn pair(name: &str, text: &str) -> Result<(f64, f64)> {
    let (x, y) = text.split_once(';').ok_or_else(|| anyhow!("{name}: expected two numbers separated by ';'"))?;
    Ok((x.trim().parse().with_context(|| format!("{name}: bad number"))?, y.trim().parse().with_context(|| format!("{name}: bad number"))?))
}

fn action(name: &str) -> Result<Action> {
    if let Some(point) = name.strip_prefix("click@") {
        let (x, y) = pair(name, point)?;
        return Ok(Action::Click { button: 0, x, y });
    }
    if let Some(point) = name.strip_prefix("rclick@") {
        let (x, y) = pair(name, point)?;
        return Ok(Action::Click { button: 1, x, y });
    }
    if let Some(motion) = name.strip_prefix("move@") {
        let (dx, dy) = pair(name, motion)?;
        return Ok(Action::Move { dx, dy });
    }
    let (key_name, hold) = match name.split_once('~') {
        Some((key, secs)) => {
            let secs: f64 = secs.trim().parse().with_context(|| format!("{name}: bad hold time"))?;
            (key, Duration::try_from_secs_f64(secs).with_context(|| format!("{name}: bad hold time"))?)
        }
        None => (name, HOLD),
    };
    let vk = virtual_key(key_name).ok_or_else(|| anyhow!("unknown key {key_name:?}"))?;
    match keymap::vk_to_scan(vk) {
        Some(key) => Ok(Action::Key { key, hold }),
        None => bail!("key {key_name:?} has no scan code"),
    }
}

fn virtual_key(name: &str) -> Option<u8> {
    let lower = name.to_ascii_lowercase();
    let vk = match lower.as_str() {
        "up" => keymap::VK_UP,
        "down" => keymap::VK_DOWN,
        "left" => keymap::VK_LEFT,
        "right" => keymap::VK_RIGHT,
        "return" | "enter" => keymap::VK_RETURN,
        "escape" | "esc" => keymap::VK_ESCAPE,
        "space" => keymap::VK_SPACE,
        "tab" => keymap::VK_TAB,
        "backspace" => keymap::VK_BACK,
        "pageup" => keymap::VK_PRIOR,
        "pagedown" => keymap::VK_NEXT,
        "home" => keymap::VK_HOME,
        "end" => keymap::VK_END,
        "shift" => keymap::VK_SHIFT,
        "ctrl" | "control" => keymap::VK_CONTROL,
        "alt" => keymap::VK_MENU,
        _ => {
            if let Some(n) = lower.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
                return (1..=12).contains(&n).then(|| keymap::VK_F1 + n - 1);
            }
            let bytes = lower.as_bytes();
            return match bytes {
                [c @ (b'a'..=b'z' | b'0'..=b'9')] => Some(c.to_ascii_uppercase()),
                _ => None,
            };
        }
    };
    Some(vk)
}

/// Where the scripted pointer is, in client coordinates.
static POINTER: Mutex<(f64, f64)> = Mutex::new((0.0, 0.0));

/// Performs `steps`, each on a thread of its own, timed from now.
pub fn start(steps: Vec<Step>) -> Result<()> {
    let start = Instant::now();
    for step in steps {
        std::thread::Builder::new()
            .name("scripted-input".into())
            .spawn(move || {
                if let Some(wait) = step.at.checked_sub(start.elapsed()) {
                    std::thread::sleep(wait);
                }
                for action in step.actions {
                    perform(action);
                }
            })
            .context("starting a scripted input thread")?;
    }
    Ok(())
}

/// The relative motions, of at most `MOVE_STEP` points each, that add up
/// to (`dx`, `dy`).
fn motion_steps(dx: f64, dy: f64) -> Vec<(f64, f64)> {
    let n = (dx.abs().max(dy.abs()) / MOVE_STEP).ceil().max(1.0) as usize;
    (0..n).map(|_| (dx / n as f64, dy / n as f64)).collect()
}

/// Moves the scripted pointer by (`dx`, `dy`), reporting each step.
fn move_pointer(hwnd: u32, dx: f64, dy: f64) {
    for (sx, sy) in motion_steps(dx, dy) {
        let (x, y) = {
            let mut p = POINTER.lock().unwrap();
            p.0 += sx;
            p.1 += sy;
            *p
        };
        push_event(HostEvent::MouseMove { hwnd, x, y, dx: sx, dy: sy });
        std::thread::sleep(MOVE_INTERVAL);
    }
}

fn perform(action: Action) {
    let Some(hwnd) = super::input_window() else {
        eprintln!("xiii-recomp: scripted input {action:?}: no window to send it to");
        return;
    };
    println!("xiii-recomp: scripted input {action:?} to window {hwnd:#x}");
    match action {
        Action::Key { key, hold } => {
            let text = keymap::us_char(key.vk, false, false, false).map(|c| char::from(c).to_string());
            push_event(HostEvent::Key { hwnd, key, down: true, repeat: false, text: text.unwrap_or_default() });
            std::thread::sleep(hold);
            push_event(HostEvent::Key { hwnd, key, down: false, repeat: false, text: String::new() });
        }
        Action::Click { button, x, y } => {
            let from = *POINTER.lock().unwrap();
            move_pointer(hwnd, x - from.0, y - from.1);
            *POINTER.lock().unwrap() = (x, y);
            push_event(HostEvent::MouseButton { hwnd, button, down: true, x, y });
            std::thread::sleep(HOLD);
            push_event(HostEvent::MouseButton { hwnd, button, down: false, x, y });
        }
        Action::Move { dx, dy } => move_pointer(hwnd, dx, dy),
    }
    std::thread::sleep(GAP);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_keys_clicks_holds_and_motion() {
        let step = parse("12.5:down,Return,f2,x,click@400;300,w~1.5,rclick@1;2,move@-30;4.5,shift").unwrap();
        assert_eq!(step.at, Duration::from_millis(12_500));
        let vks: Vec<u8> = step
            .actions
            .iter()
            .filter_map(|a| match a {
                Action::Key { key, .. } => Some(key.vk),
                _ => None,
            })
            .collect();
        assert_eq!(vks, [keymap::VK_DOWN, keymap::VK_RETURN, keymap::VK_F1 + 1, b'X', b'W', keymap::VK_SHIFT]);
        assert_eq!(step.actions[4], Action::Click { button: 0, x: 400.0, y: 300.0 });
        assert!(matches!(step.actions[5], Action::Key { hold, .. } if hold == Duration::from_millis(1500)));
        assert!(matches!(step.actions[0], Action::Key { hold, .. } if hold == HOLD));
        assert_eq!(step.actions[6], Action::Click { button: 1, x: 1.0, y: 2.0 });
        assert_eq!(step.actions[7], Action::Move { dx: -30.0, dy: 4.5 });
        assert!(parse("5:nokey").is_err());
        assert!(parse("5:w~x").is_err());
        assert!(parse("5:move@3").is_err());
        assert!(parse("down").is_err());
    }

    #[test]
    fn motion_is_split_into_small_steps_that_add_up() {
        let steps = motion_steps(-30.0, 4.5);
        assert_eq!(steps.len(), 4);
        assert!(steps.iter().all(|&(x, y)| x.abs() <= MOVE_STEP && y.abs() <= MOVE_STEP));
        let (sx, sy) = steps.iter().fold((0.0, 0.0), |(a, b), &(x, y)| (a + x, b + y));
        assert!((sx + 30.0).abs() < 1e-9 && (sy - 4.5).abs() < 1e-9);
        assert_eq!(motion_steps(0.0, 0.0).len(), 1);
    }
}
