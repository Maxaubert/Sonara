//! The keymap: hotkey actions, their default chords, `keymap.json` in the
//! home, and the Windows key tables (ported from the Python `keymap.py` and
//! `platform/windows/keytables.py`).
//!
//! `keymap.json` holds only the user's overrides (`{"mute": {"key": "k",
//! "mods": ["ctrl", "alt"]}}`); a binding with no key is an explicit
//! unbind. Loading never fails: a missing or corrupt file gives the
//! defaults (a corrupt one is reported, `file_problem`, and copied to
//! `keymap.json.bad` before it is replaced), unknown actions are ignored
//! and kept, and an entry naming a key or modifier this table lacks is
//! reported and skipped instead of taking every hotkey down (#38). `bind`
//! validates before anything is written.
//!
//! The Windows virtual-key codes and `MOD_*` bits are the internal ids on
//! every platform (macOS translates them when it registers, `crate::mac`),
//! so `keymap.json` is the same everywhere; only the labels differ.
use crate::platform::KeyboardLayout;
use crate::state_file;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// What a hotkey does. The host maps each action to protocol controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Action {
    /// Up: a tap goes back one section (a sentence, a code line, a
    /// question; #299, #307), a hold reads the message again from the top
    /// (`control restart`).
    Restart,
    /// Down (#309): a tap goes on one section, a hold flushes: stops only
    /// the session being read (`control flush`, #228; `control stop`
    /// without channels).
    Flush,
    /// Pause or resume (`control toggle`).
    Pause,
    /// Mute: a tap toggles muted, a hold is super muted (agent mute levels
    /// 0, 1, 2; else core mute and unmute).
    Mute,
    /// Switch to the next channel (`control next_channel`).
    NextChannel,
    /// Speak faster (rate + 25).
    Faster,
    /// Speak slower (rate - 25).
    Slower,
    /// Unbound by default since #309 (Ctrl+Alt+Left in 0.22 to 0.30; named
    /// for #283's question navigation, kept so saved keymaps still apply):
    /// a tap goes back one section, a hold reads the message again from
    /// the top, as Up.
    PreviousQuestion,
    /// Unbound by default since #309 (Ctrl+Alt+Right before): a tap goes on
    /// one section, a hold skips the rest of the message (to question 1 of
    /// a set that follows, else as a flush, #307).
    NextQuestion,
}

impl Action {
    /// Every action. Its order is the registration id (`id`): a new
    /// action is appended, so the ids of the others never move.
    pub const ALL: [Action; 9] = [
        Action::Restart,
        Action::Flush,
        Action::Pause,
        Action::Mute,
        Action::NextChannel,
        Action::Faster,
        Action::Slower,
        Action::PreviousQuestion,
        Action::NextQuestion,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Action::Restart => "restart",
            Action::Flush => "flush",
            Action::Pause => "pause",
            Action::Mute => "mute",
            Action::NextChannel => "next_channel",
            Action::Faster => "faster",
            Action::Slower => "slower",
            Action::PreviousQuestion => "previous_question",
            Action::NextQuestion => "next_question",
        }
    }

    /// The action of a name. The Python plugin's names (`nav_start`,
    /// `next_session`) are accepted too, so its keymap carries over.
    pub fn parse(name: &str) -> Option<Action> {
        Some(match name {
            "restart" | "nav_start" => Action::Restart,
            "flush" => Action::Flush,
            "pause" => Action::Pause,
            "mute" => Action::Mute,
            "next_channel" | "next_session" => Action::NextChannel,
            "faster" => Action::Faster,
            "slower" => Action::Slower,
            "previous_question" => Action::PreviousQuestion,
            "next_question" => Action::NextQuestion,
            _ => return None,
        })
    }

    /// Held past `hotkeys::HOLD` it does something else (#299, #307, #309:
    /// a tap moves one section; held, Up restarts the message and Down
    /// flushes it; a tap on mute toggles muted, held it is super muted).
    pub fn holdable(&self) -> bool {
        matches!(
            self,
            Action::Restart
                | Action::Flush
                | Action::PreviousQuestion
                | Action::NextQuestion
                | Action::Mute
        )
    }

    /// A rapid repeat of a toggle is ignored (pause and mute).
    pub fn debounced(&self) -> bool {
        matches!(self, Action::Pause | Action::Mute)
    }

    /// The id the hotkey is registered under (1-based, stable).
    pub fn id(&self) -> i32 {
        Action::ALL.iter().position(|a| a == self).unwrap_or(0) as i32 + 1
    }

    pub fn from_id(id: i32) -> Option<Action> {
        usize::try_from(id - 1)
            .ok()
            .and_then(|i| Action::ALL.get(i).copied())
    }
}

/// RegisterHotKey's MOD_NOREPEAT, added at registration (holding a key does
/// not repeat the action).
pub const MOD_NOREPEAT: u32 = 0x4000;
pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CTRL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;

/// The default chord (#160, user decision 2026-10-02): Ctrl+Alt. Windows
/// owns Win+Alt+Up/Down/M/P. Ctrl+Alt is AltGr on many European layouts,
/// so a clash is a warning whose fix is a rebind with Win. macOS uses the
/// same chord, Ctrl+Option (user decision 2026-11-11); it is VoiceOver's
/// modifier, so the settings page and doctor say to rebind with Cmd when
/// VoiceOver is in use.
pub const DEFAULT_MODS: [&str; 2] = ["ctrl", "alt"];

/// Action -> default key; pause, faster, slower and the Left/Right
/// actions ship unbound. Up and Down move one section, held to the top or
/// a flush (#309); Intel graphics drivers may own Ctrl+Alt+arrows (screen
/// rotation): a clash is a doctor and settings warning whose fix is
/// turning that off or a rebind.
pub const DEFAULT_KEYS: [(Action, &str); 4] = [
    (Action::Restart, "up"),
    (Action::Flush, "down"),
    (Action::Mute, "m"),
    (Action::NextChannel, "p"),
];

/// The label of the key that goes on one section (the step hint, #295):
/// Down, else a bound Right.
pub fn next_section_label(km: &Keymap) -> Option<String> {
    label(km, Action::Flush).or_else(|| label(km, Action::NextQuestion))
}

/// Named keys and their virtual-key codes (letters and digits are added by
/// `key_code`: their codes are their ASCII values).
const NAMED_KEYS: &[(&str, u32)] = &[
    ("period", 0xBE),
    (".", 0xBE),
    ("rightbracket", 0xDD),
    ("]", 0xDD),
    ("leftbracket", 0xDB),
    ("[", 0xDB),
    ("left", 0x25),
    ("leftarrow", 0x25),
    ("up", 0x26),
    ("uparrow", 0x26),
    ("right", 0x27),
    ("rightarrow", 0x27),
    ("down", 0x28),
    ("downarrow", 0x28),
    ("home", 0x24),
    ("end", 0x23),
    ("pageup", 0x21),
    ("pagedown", 0x22),
];

const MODS: &[(&str, u32)] = &[
    ("alt", MOD_ALT),
    ("option", MOD_ALT),
    ("ctrl", MOD_CTRL),
    ("control", MOD_CTRL),
    ("shift", MOD_SHIFT),
    ("win", MOD_WIN),
    ("cmd", MOD_WIN),
];

/// The virtual-key code of a key name (case-insensitive).
pub fn key_code(name: &str) -> Option<u32> {
    let n = name.to_ascii_lowercase();
    if let Some((_, vk)) = NAMED_KEYS.iter().find(|(k, _)| *k == n) {
        return Some(*vk);
    }
    let mut chars = n.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_lowercase() => Some(c.to_ascii_uppercase() as u32),
        (Some(c), None) if c.is_ascii_digit() => Some(c as u32),
        _ => None,
    }
}

pub fn mod_mask(name: &str) -> Option<u32> {
    let n = name.to_ascii_lowercase();
    MODS.iter().find(|(m, _)| *m == n).map(|(_, v)| *v)
}

/// Every bindable key name, sorted (the settings page validates a capture
/// against it).
pub fn key_names() -> Vec<String> {
    let mut v: Vec<String> = NAMED_KEYS.iter().map(|(k, _)| k.to_string()).collect();
    v.extend(('a'..='z').map(|c| c.to_string()));
    v.extend(('0'..='9').map(|c| c.to_string()));
    v.sort();
    v
}

pub fn mod_names() -> Vec<String> {
    let mut v: Vec<String> = MODS.iter().map(|(m, _)| m.to_string()).collect();
    v.sort();
    v
}

/// One action's chord: `key` `None` (or empty) is unbound.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Binding {
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub mods: Vec<String>,
}

impl Binding {
    pub fn new(key: &str, mods: &[&str]) -> Self {
        Binding {
            key: Some(key.to_string()),
            mods: mods.iter().map(|m| m.to_string()).collect(),
        }
    }

    pub fn unbound() -> Self {
        Binding::default()
    }

    pub fn is_bound(&self) -> bool {
        self.key.as_deref().is_some_and(|k| !k.is_empty())
    }
}

/// Every action with its binding, in `Action::ALL` order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    pub bindings: Vec<(Action, Binding)>,
}

impl Keymap {
    pub fn get(&self, action: Action) -> &Binding {
        &self
            .bindings
            .iter()
            .find(|(a, _)| *a == action)
            .expect("every action has a binding")
            .1
    }

    fn set(&mut self, action: Action, b: Binding) {
        if let Some(slot) = self.bindings.iter_mut().find(|(a, _)| *a == action) {
            slot.1 = b;
        }
    }
}

fn default_binding(action: Action) -> Binding {
    DEFAULT_KEYS
        .iter()
        .find(|(a, _)| *a == action)
        .map(|(_, k)| Binding::new(k, &DEFAULT_MODS))
        .unwrap_or_default()
}

/// The default keymap: Ctrl+Alt+Up/Down/M/P (Ctrl+Option on macOS), the
/// rest unbound.
pub fn defaults() -> Keymap {
    Keymap {
        bindings: Action::ALL
            .iter()
            .map(|a| (*a, default_binding(*a)))
            .collect(),
    }
}

type Entries = serde_json::Map<String, serde_json::Value>;

/// The entries of `keymap.json` as they are, or why it cannot be read (it
/// is not there: no entries).
fn read_entries(path: &Path) -> Result<Entries, String> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Entries::new()),
        Err(e) => return Err(format!("the file cannot be read ({e})")),
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| "the file is not UTF-8 text")?;
    // An editor may save it with a byte order mark.
    match serde_json::from_str(text.trim_start_matches('\u{feff}')) {
        Ok(serde_json::Value::Object(m)) => Ok(m),
        Ok(_) => Err("the file is not a JSON object".into()),
        Err(e) => Err(format!("the file is not valid JSON ({e})")),
    }
}

/// Why `keymap.json` as a whole is not used (the default hotkeys are), for
/// the `problems` of `get hotkeys`.
pub fn file_problem(path: &Path) -> Option<String> {
    read_entries(path)
        .err()
        .map(|e| format!("{e}; the default hotkeys are used"))
}

/// The entries of `keymap.json` for a change of it. A file that cannot be
/// read is copied to `keymap.json.bad` first; while that fails it is not
/// replaced.
fn entries_to_change(path: &Path) -> Result<Entries, String> {
    read_entries(path).or_else(|why| {
        let mut bad = path.as_os_str().to_owned();
        bad.push(".bad");
        match std::fs::copy(path, &bad) {
            Ok(_) => Ok(Entries::new()),
            Err(e) => Err(format!(
                "{} is not changed: {why}, and it cannot be copied to {}: {e}",
                path.display(),
                Path::new(&bad).display()
            )),
        }
    })
}

/// The user's overrides, keyed by the current action names; unknown actions
/// and entries that are not `{key, mods}` are left out.
fn read_overrides(path: &Path) -> Vec<(Action, Binding)> {
    let mut out: Vec<(Action, Binding)> = Vec::new();
    for (name, v) in read_entries(path).unwrap_or_default() {
        let Some(action) = Action::parse(&name) else {
            continue;
        };
        let Ok(b) = serde_json::from_value::<Binding>(v) else {
            continue;
        };
        // The current name wins over a legacy alias for the same action.
        let current = action.as_str() == name;
        match out.iter_mut().find(|(a, _)| *a == action) {
            Some(slot) if current => slot.1 = b,
            Some(_) => {}
            None => out.push((action, b)),
        }
    }
    out
}

fn write_entries(path: &Path, entries: &Entries) -> Result<(), String> {
    state_file::write(path, entries).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Replace the override of `action` (its legacy names included) and leave
/// every other entry as it is, also one this build does not know.
fn change(path: &Path, action: Action, to: Option<Binding>) -> Result<(), String> {
    let mut entries = entries_to_change(path)?;
    entries.retain(|name, _| Action::parse(name) != Some(action));
    if let Some(b) = to {
        entries.insert(action.as_str().into(), entry(&b));
    }
    write_entries(path, &entries)
}

fn entry(b: &Binding) -> serde_json::Value {
    serde_json::json!({"key": b.key, "mods": b.mods})
}

/// The defaults with the user's overrides from `path` on top.
pub fn load(path: &Path) -> Keymap {
    let mut km = defaults();
    for (a, b) in read_overrides(path) {
        km.set(a, b);
    }
    km
}

/// A binding ready to register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolved {
    pub action: Action,
    pub vk: u32,
    /// Modifier mask without MOD_NOREPEAT.
    pub mods: u32,
}

/// Whether a global hotkey with this mask leaves plain typing alone: it
/// holds Ctrl, Alt or Win (E13).
fn holds_modifier(mask: u32) -> bool {
    mask & (MOD_CTRL | MOD_ALT | MOD_WIN) != 0
}

fn needs_modifier() -> String {
    let needed = match Labels::OS {
        Labels::Windows => "Ctrl, Alt or Win",
        Labels::Mac => "Ctrl, Option or Cmd",
    };
    format!("a hotkey needs {needed}: without one it would take that key away from every app")
}

/// The bound actions as key codes and masks. An entry with an unknown key
/// or modifier, or without Ctrl, Alt and Win, is skipped and reported,
/// never fatal for the others.
pub fn resolve(km: &Keymap) -> (Vec<Resolved>, Vec<String>) {
    let mut out = Vec::new();
    let mut problems = Vec::new();
    for (action, b) in &km.bindings {
        if !b.is_bound() {
            continue;
        }
        let key = b.key.as_deref().unwrap_or_default();
        let Some(vk) = key_code(key) else {
            problems.push(format!("{}: unknown key '{key}'", action.as_str()));
            continue;
        };
        let mut mask = 0;
        let mut ok = true;
        for m in &b.mods {
            match mod_mask(m) {
                Some(v) => mask |= v,
                None => {
                    problems.push(format!("{}: unknown modifier '{m}'", action.as_str()));
                    ok = false;
                }
            }
        }
        if ok && !holds_modifier(mask) {
            problems.push(format!("{}: {}", action.as_str(), needs_modifier()));
            ok = false;
        }
        if ok {
            out.push(Resolved {
                action: *action,
                vk,
                mods: mask,
            });
        }
    }
    (out, problems)
}

/// Bind `action` to `key` + `mods` in `path`. Validated first, so a bad
/// binding never reaches the file (#38): the key and modifiers must exist
/// and at least one of Ctrl, Alt or Win is held, since a global hotkey
/// without one takes that key away from every app (E13).
pub fn bind(path: &Path, action: Action, key: &str, mods: &[String]) -> Result<(), String> {
    let key = key.trim().to_ascii_lowercase();
    if key.is_empty() {
        return Err("empty key".into());
    }
    if key_code(&key).is_none() {
        return Err(format!("unsupported key '{key}'"));
    }
    let mut held = 0;
    let mut clean: Vec<String> = Vec::new();
    for m in mods {
        let mask = mod_mask(m).ok_or_else(|| format!("unsupported modifier '{m}'"))?;
        held |= mask;
        let m = m.to_ascii_lowercase();
        if !clean.contains(&m) {
            clean.push(m);
        }
    }
    if !holds_modifier(held) {
        return Err(needs_modifier());
    }
    // Two actions on one chord: the second would never fire, and Windows
    // reports it like a chord another program owns (#43).
    let vk = key_code(&key).unwrap_or_default();
    let (resolved, _) = resolve(&load(path));
    if let Some(other) = resolved
        .iter()
        .find(|r| r.action != action && r.vk == vk && r.mods == held)
    {
        return Err(format!(
            "{} is already bound to {}: unbind it there first",
            combo_label(held, vk),
            other.action.as_str()
        ));
    }
    let b = Binding {
        key: Some(key),
        mods: clean,
    };
    change(path, action, Some(b))
}

/// No hotkey for `action`: an explicit unbound override when it has a
/// default binding, else its user binding is dropped.
pub fn unbind(path: &Path, action: Action) -> Result<(), String> {
    let explicit = default_binding(action).is_bound().then(Binding::unbound);
    change(path, action, explicit)
}

/// Replace the user's overrides with the default bindings (#160); every
/// override, explicit unbinds included, is dropped.
pub fn reset(path: &Path) -> Result<(), String> {
    entries_to_change(path)?;
    let entries = defaults()
        .bindings
        .iter()
        .filter(|(_, b)| b.is_bound())
        .map(|(a, b)| (a.as_str().to_string(), entry(b)))
        .collect();
    write_entries(path, &entries)
}

/// The chord bound to `action`, as `combo_label` writes it; `None` when
/// it is unbound or cannot be registered.
pub fn label(km: &Keymap, action: Action) -> Option<String> {
    resolve(km)
        .0
        .into_iter()
        .find(|r| r.action == action)
        .map(|r| combo_label(r.mods, r.vk))
}

/// How chords are written: as Windows writes them, or as macOS does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Labels {
    /// `Win+Ctrl+Shift+Alt+Up` (Win first).
    Windows,
    /// `Ctrl+Option+Shift+Cmd+Up`: Alt is Option and Win is Cmd, in the
    /// order macOS menus list them. Words, not the menu glyphs, so speech
    /// and screen readers read them.
    Mac,
}

impl Labels {
    /// The style of the platform this runtime was built for.
    pub const OS: Labels = if cfg!(target_os = "macos") {
        Labels::Mac
    } else {
        Labels::Windows
    };
}

/// How a chord reads on this platform: `Ctrl+Alt+Up` on Windows,
/// `Ctrl+Option+Up` on macOS.
pub fn combo_label(mods: u32, vk: u32) -> String {
    combo_label_for(Labels::OS, mods, vk)
}

/// How a chord reads in `style`.
pub fn combo_label_for(style: Labels, mods: u32, vk: u32) -> String {
    let order: [(u32, &str); 4] = match style {
        Labels::Windows => [
            (MOD_WIN, "Win"),
            (MOD_CTRL, "Ctrl"),
            (MOD_SHIFT, "Shift"),
            (MOD_ALT, "Alt"),
        ],
        Labels::Mac => [
            (MOD_CTRL, "Ctrl"),
            (MOD_ALT, "Option"),
            (MOD_SHIFT, "Shift"),
            (MOD_WIN, "Cmd"),
        ],
    };
    let mut parts: Vec<String> = order
        .iter()
        .filter(|(m, _)| mods & m != 0)
        .map(|(_, n)| n.to_string())
        .collect();
    let named = [
        (0xBE, "."),
        (0xDD, "]"),
        (0xDB, "["),
        (0x25, "Left"),
        (0x26, "Up"),
        (0x27, "Right"),
        (0x28, "Down"),
        (0x24, "Home"),
        (0x23, "End"),
        (0x21, "PageUp"),
        (0x22, "PageDown"),
    ];
    let label = match named.iter().find(|(v, _)| *v == vk) {
        Some((_, n)) => n.to_string(),
        None if (0x41..=0x5A).contains(&vk) || (0x30..=0x39).contains(&vk) => {
            char::from_u32(vk).map(String::from).unwrap_or_default()
        }
        None => format!("key{vk}"),
    };
    parts.push(label);
    parts.join("+")
}

/// A Ctrl+Alt hotkey that is AltGr typing a character on this layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AltGr {
    pub action: Action,
    pub combo: String,
    pub character: String,
}

/// Each Ctrl+Alt hotkey (without Win) that is AltGr typing a character on
/// the current layout (German AltGr+M types the micro sign): that hotkey
/// takes the character away from every app (E16).
pub fn altgr_conflicts(resolved: &[Resolved], layout: &dyn KeyboardLayout) -> Vec<AltGr> {
    let ctrl_alt = MOD_CTRL | MOD_ALT;
    resolved
        .iter()
        .filter(|r| r.mods & ctrl_alt == ctrl_alt && r.mods & MOD_WIN == 0)
        .filter_map(|r| {
            layout
                .altgr_char(r.vk, r.mods & MOD_SHIFT != 0)
                .map(|ch| AltGr {
                    action: r.action,
                    combo: combo_label(r.mods, r.vk),
                    character: ch,
                })
        })
        .collect()
}
