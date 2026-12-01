//! Scripted input for unattended runs: key presses and mouse clicks
//! injected as host events at given times, as if the user made them in
//! the window that has the keyboard focus.

use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};

use super::keymap::{self, Key};
use super::{HostEvent, push_event};

/// How long a key or button is held, and the pause after it.
const HOLD: Duration = Duration::from_millis(120);
const GAP: Duration = Duration::from_millis(400);

/// One scripted action.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Key(Key),
    /// Left click at client coordinates of the input window.
    Click { x: f64, y: f64 },
}

/// Actions to perform, in order, from a time after the start.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub at: Duration,
    pub actions: Vec<Action>,
}

/// Parses `<seconds>:<action>,<action>...`, where an action is a key name
/// (`down`, `return`, `escape`, `a`, `f1`...) or `click@x;y`.
pub fn parse(spec: &str) -> Result<Step> {
    let (at, list) = spec.split_once(':').ok_or_else(|| anyhow!("{spec}: expected <seconds>:<keys>"))?;
    let at = Duration::try_from_secs_f64(at.trim().parse().with_context(|| format!("{spec}: bad time"))?)?;
    let actions = list.split(',').map(|a| action(a.trim())).collect::<Result<Vec<_>>>()?;
    Ok(Step { at, actions })
}

fn action(name: &str) -> Result<Action> {
    if let Some(point) = name.strip_prefix("click@") {
        let (x, y) = point.split_once(';').ok_or_else(|| anyhow!("{name}: expected click@x;y"))?;
        return Ok(Action::Click { x: x.trim().parse()?, y: y.trim().parse()? });
    }
    let vk = virtual_key(name).ok_or_else(|| anyhow!("unknown key {name:?}"))?;
    match keymap::vk_to_scan(vk) {
        Some(key) => Ok(Action::Key(key)),
        None => bail!("key {name:?} has no scan code"),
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

/// Performs `steps` on a thread of their own, timed from now.
pub fn start(steps: Vec<Step>) -> Result<()> {
    let start = Instant::now();
    std::thread::Builder::new()
        .name("scripted-input".into())
        .spawn(move || {
            for step in steps {
                if let Some(wait) = step.at.checked_sub(start.elapsed()) {
                    std::thread::sleep(wait);
                }
                for action in step.actions {
                    perform(action);
                }
            }
        })
        .context("starting the scripted input thread")?;
    Ok(())
}

fn perform(action: Action) {
    let Some(hwnd) = super::input_window() else {
        eprintln!("xiii-recomp: scripted input {action:?}: no window to send it to");
        return;
    };
    println!("xiii-recomp: scripted input {action:?} to window {hwnd:#x}");
    match action {
        Action::Key(key) => {
            let text = keymap::us_char(key.vk, false, false, false).map(|c| char::from(c).to_string());
            push_event(HostEvent::Key { hwnd, key, down: true, repeat: false, text: text.unwrap_or_default() });
            std::thread::sleep(HOLD);
            push_event(HostEvent::Key { hwnd, key, down: false, repeat: false, text: String::new() });
        }
        Action::Click { x, y } => {
            push_event(HostEvent::MouseMove { hwnd, x, y, dx: 0.0, dy: 0.0 });
            push_event(HostEvent::MouseButton { hwnd, button: 0, down: true, x, y });
            std::thread::sleep(HOLD);
            push_event(HostEvent::MouseButton { hwnd, button: 0, down: false, x, y });
        }
    }
    std::thread::sleep(GAP);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_keys_and_clicks() {
        let step = parse("12.5:down,Return,f2,x,click@400;300").unwrap();
        assert_eq!(step.at, Duration::from_millis(12_500));
        let vks: Vec<u8> = step
            .actions
            .iter()
            .filter_map(|a| match a {
                Action::Key(k) => Some(k.vk),
                Action::Click { .. } => None,
            })
            .collect();
        assert_eq!(vks, [keymap::VK_DOWN, keymap::VK_RETURN, keymap::VK_F1 + 1, b'X']);
        assert_eq!(step.actions[4], Action::Click { x: 400.0, y: 300.0 });
        assert!(parse("5:nokey").is_err());
        assert!(parse("down").is_err());
    }
}
