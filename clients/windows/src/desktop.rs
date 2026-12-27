//! OS-neutral rules for the desktop presence: settings, the global shortcut,
//! orb state, placement and pixels. `crate::floating` turns these into Win32.

use crate::voice::{VoiceSettings, session::State as VoiceState};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    /// Windows virtual-key code.
    pub key: u32,
}

const NAMED: [(&str, u32); 2] = [("Space", 0x20), ("Enter", 0x0D)];

impl Hotkey {
    pub fn parse(text: &str) -> Option<Self> {
        let mut h = Hotkey {
            ctrl: false,
            alt: false,
            shift: false,
            win: false,
            key: 0,
        };
        for part in text.split('+').map(str::trim) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" => h.ctrl = true,
                "alt" => h.alt = true,
                "shift" => h.shift = true,
                "win" => h.win = true,
                other => {
                    if h.key != 0 {
                        return None;
                    }
                    h.key = key_code(other)?;
                }
            }
        }
        // Shift alone would swallow ordinary typing in every application.
        (h.key != 0 && (h.ctrl || h.alt || h.win)).then_some(h)
    }

    pub fn label(&self) -> String {
        let mut parts: Vec<String> = [
            (self.ctrl, "Ctrl"),
            (self.alt, "Alt"),
            (self.shift, "Shift"),
            (self.win, "Win"),
        ]
        .into_iter()
        .filter(|(on, _)| *on)
        .map(|(_, name)| name.to_string())
        .collect();
        parts.push(match NAMED.iter().find(|(_, code)| *code == self.key) {
            Some((name, _)) => (*name).to_string(),
            None if (0x70..=0x87).contains(&self.key) => format!("F{}", self.key - 0x6F),
            None => char::from_u32(self.key).unwrap_or('?').to_string(),
        });
        parts.join("+")
    }
}

impl Default for Hotkey {
    fn default() -> Self {
        Hotkey {
            ctrl: true,
            alt: false,
            shift: true,
            win: false,
            key: 0x20,
        }
    }
}

fn key_code(name: &str) -> Option<u32> {
    if let Some((_, code)) = NAMED.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
        return Some(*code);
    }
    let bytes = name.as_bytes();
    if bytes.len() == 1 && bytes[0].is_ascii_alphanumeric() {
        return Some(u32::from(bytes[0].to_ascii_uppercase()));
    }
    let n: u32 = name.strip_prefix('f')?.parse().ok()?;
    (1..=24).contains(&n).then(|| 0x6F + n)
}

/// The system calls behind the shortcut, faked in tests.
pub trait Keyboard {
    fn register(&mut self, key: &Hotkey) -> bool;
    fn unregister(&mut self);
}

/// Keeps at most one shortcut registered.
#[derive(Default)]
pub struct Shortcut {
    active: Option<Hotkey>,
}

impl Shortcut {
    /// Switches to `next`. On a conflict the previous shortcut stays.
    pub fn set(&mut self, system: &mut dyn Keyboard, next: Hotkey) -> Result<(), String> {
        if self.active.as_ref() == Some(&next) {
            return Ok(());
        }
        let previous = self.active.take();
        if previous.is_some() {
            system.unregister();
        }
        if system.register(&next) {
            self.active = Some(next);
            return Ok(());
        }
        if let Some(old) = previous
            && system.register(&old)
        {
            self.active = Some(old);
        }
        Err(format!(
            "{} is already used by Windows or another app. Choose another shortcut in Settings.",
            next.label()
        ))
    }

    pub fn release(&mut self, system: &mut dyn Keyboard) {
        if self.active.take().is_some() {
            system.unregister();
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CaptureDuration {
    #[default]
    AskEveryTime,
    Minutes(u16),
    CustomMinutes(u16),
}
impl CaptureDuration {
    pub fn seconds(&self) -> Option<u64> {
        match self {
            Self::AskEveryTime => None,
            Self::Minutes(m) => Some(u64::from(*m) * 60),
            Self::CustomMinutes(m) if (1..=1440).contains(m) => Some(u64::from(*m) * 60),
            Self::CustomMinutes(_) => None,
        }
    }
    pub fn setting_value(&self) -> String {
        match self {
            Self::AskEveryTime => "ask".into(),
            Self::Minutes(m) => m.to_string(),
            Self::CustomMinutes(_) => "custom".into(),
        }
    }
    pub fn parse(value: &str, custom: u16) -> Self {
        match value {
            "5" => Self::Minutes(5),
            "10" => Self::Minutes(10),
            "15" => Self::Minutes(15),
            "30" => Self::Minutes(30),
            "60" => Self::Minutes(60),
            "custom" if (1..=1440).contains(&custom) => Self::CustomMinutes(custom),
            _ => Self::AskEveryTime,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub model: Option<String>,
    pub hotkey: Hotkey,
    pub orb: bool,
    pub orb_position: Option<(i32, i32)>,
    /// The shortcut and orb open the main window instead of the prompt.
    pub open_main: bool,
    /// Put away pop-ups in apps that Primus opens for the user.
    pub close_popups: bool,
    /// Let chat replies look things up with Google Search.
    pub web_search: bool,
    pub capture_duration: CaptureDuration,
    pub voice: VoiceSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            model: None,
            hotkey: Hotkey::default(),
            orb: true,
            orb_position: None,
            open_main: false,
            close_popups: true,
            web_search: true,
            capture_duration: CaptureDuration::AskEveryTime,
            voice: VoiceSettings::default(),
        }
    }
}

impl Settings {
    pub fn parse(text: &str) -> Self {
        let mut s = Settings::default();
        let (mut x, mut y, mut capture, mut custom) = (None, None, "ask", 10u16);
        for (name, value) in text.lines().filter_map(|l| l.split_once('=')) {
            match name {
                "model" => s.model = Some(value.to_string()),
                "hotkey" => s.hotkey = Hotkey::parse(value).unwrap_or_default(),
                "orb" => s.orb = value != "hidden",
                "orb_x" => x = value.parse().ok(),
                "orb_y" => y = value.parse().ok(),
                "activation" => s.open_main = value == "main",
                "popups" => s.close_popups = value != "leave",
                "web_search" => s.web_search = value != "off",
                "capture_duration" => capture = value,
                "capture_custom_minutes" => custom = value.parse().unwrap_or(10),
                _ => s.voice.read(name, value),
            }
        }
        s.orb_position = x.zip(y);
        s.capture_duration = CaptureDuration::parse(capture, custom);
        s
    }

    pub fn serialize(&self) -> String {
        let mut out = String::new();
        if let Some(model) = &self.model {
            out += &format!("model={model}\n");
        }
        out += &format!("hotkey={}\n", self.hotkey.label());
        out += &format!("orb={}\n", if self.orb { "shown" } else { "hidden" });
        if let Some((x, y)) = self.orb_position {
            out += &format!("orb_x={x}\norb_y={y}\n");
        }
        out += &format!("activation={}\n", if self.open_main { "main" } else { "prompt" });
        out += &format!("popups={}\n", if self.close_popups { "close" } else { "leave" });
        out += &format!("web_search={}\n", if self.web_search { "on" } else { "off" });
        out += &format!("capture_duration={}\n", self.capture_duration.setting_value());
        if let CaptureDuration::CustomMinutes(minutes) = &self.capture_duration {
            out += &format!("capture_custom_minutes={minutes}\n");
        }
        out + &self.voice.serialize()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Orb {
    #[default]
    Idle,
    Activated,
    AwaitingApproval,
    Capturing,
    Processing,
    Responding,
    Error,
    Paused,
    Authorized,
    AwaitingControl,
    Executing,
    Listening,
    Transcribing,
    Speaking,
    MicUnavailable,
}

/// What is true right now; the orb shows the most important of these.
#[derive(Clone, Copy, Debug, Default)]
pub struct Facts {
    pub prompt_open: bool,
    pub approving: bool,
    pub capturing: bool,
    pub busy: bool,
    pub replying: bool,
    pub failed: bool,
    pub paused: bool,
    pub screen_authorized: bool,
    pub control_awaiting: bool,
    pub control_executing: bool,
    pub voice: VoiceState,
}

impl Orb {
    pub fn from_facts(f: Facts) -> Self {
        match f {
            _ if f.approving => Orb::AwaitingApproval,
            _ if f.capturing => Orb::Capturing,
            _ if f.control_awaiting => Orb::AwaitingControl,
            _ if f.control_executing => Orb::Executing,
            _ if f.voice == VoiceState::Confirming => Orb::AwaitingApproval,
            _ if f.voice == VoiceState::Listening || f.voice == VoiceState::FollowUp => Orb::Listening,
            _ if f.voice == VoiceState::Transcribing => Orb::Transcribing,
            _ if f.voice == VoiceState::Speaking => Orb::Speaking,
            _ if f.busy && f.replying => Orb::Responding,
            _ if f.busy => Orb::Processing,
            _ if f.failed => Orb::Error,
            _ if f.voice == VoiceState::MicUnavailable => Orb::MicUnavailable,
            _ if f.screen_authorized => Orb::Authorized,
            _ if f.paused => Orb::Paused,
            _ if f.prompt_open => Orb::Activated,
            _ => Orb::Idle,
        }
    }
}

/// A screen area: left, top, right, bottom.
pub type Area = (i32, i32, i32, i32);

/// Keeps a window of `size` inside `area`.
pub fn clamp(position: (i32, i32), size: (i32, i32), area: Area) -> (i32, i32) {
    let fit = |p: i32, len: i32, low: i32, high: i32| p.min(high - len).max(low);
    (
        fit(position.0, size.0, area.0, area.2),
        fit(position.1, size.1, area.1, area.3),
    )
}

/// Right edge, two thirds down: clear of title bars and the taskbar.
pub fn default_position(size: i32, area: Area) -> (i32, i32) {
    let margin = size / 3;
    clamp(
        (area.2 - size - margin, area.1 + (area.3 - area.1) * 2 / 3),
        (size, size),
        area,
    )
}

/// The orb at `t` seconds as premultiplied ARGB, `size` pixels square.
pub fn orb_pixels(state: Orb, t: f32, size: usize) -> Vec<u32> {
    use std::f32::consts::TAU;
    let accent: [f32; 3] = match state {
        Orb::Idle | Orb::Activated | Orb::Processing | Orb::Responding => [128.0, 140.0, 255.0],
        Orb::Authorized => [100.0, 205.0, 160.0],
        Orb::AwaitingControl => [235.0, 150.0, 90.0],
        Orb::Executing => [90.0, 190.0, 235.0],
        Orb::AwaitingApproval => [255.0, 190.0, 80.0],
        Orb::Capturing => [80.0, 220.0, 200.0],
        Orb::Error => [255.0, 100.0, 100.0],
        Orb::Listening => [255.0, 90.0, 140.0],
        Orb::Transcribing => [190.0, 120.0, 255.0],
        Orb::Speaking => [110.0, 220.0, 120.0],
        Orb::MicUnavailable => [200.0, 130.0, 60.0],
        Orb::Paused => [130.0, 130.0, 140.0],
    };
    let wave = |period: f32| 0.5 + 0.5 * (t * TAU / period).sin();
    let glow = match state {
        Orb::Idle => 0.20 + 0.20 * wave(4.0),
        Orb::AwaitingApproval => 0.25 + 0.45 * wave(1.6),
        Orb::AwaitingControl => 0.2 + 0.35 * wave(2.1),
        Orb::Executing => 0.3 + 0.2 * wave(1.4),
        Orb::Responding => 0.30 + 0.30 * wave(0.9),
        Orb::Paused => 0.05,
        Orb::Listening => 0.35 + 0.35 * wave(1.2),
        Orb::Speaking => 0.30 + 0.25 * wave(0.7),
        Orb::Authorized => 0.18,
        _ => 0.45,
    };
    let half = size as f32 / 2.0;
    let mut out = Vec::with_capacity(size * size);
    for y in 0..size {
        for x in 0..size {
            // Unit coordinates: the window edge is at distance 1.
            let (dx, dy) = ((x as f32 + 0.5 - half) / half, (y as f32 + 0.5 - half) / half);
            let d = (dx * dx + dy * dy).sqrt();
            let edge = |radius: f32| ((radius - d) * half + 0.5).clamp(0.0, 1.0);
            let body = edge(0.70);
            // Dark glass, lit from the upper left, with an accent core.
            let light = (1.0 - ((dx + 0.25).powi(2) + (dy + 0.3).powi(2)).sqrt()).max(0.0);
            let core = (1.0 - d / 0.62).max(0.0).powi(2);
            let rim = (1.0 - ((d - 0.66) * 14.0).abs()).max(0.0);
            let mut rgb = [22.0, 22.0, 34.0];
            for (c, a) in rgb.iter_mut().zip(accent) {
                *c += a * (0.35 * light * light + 0.55 * core + 0.45 * rim);
            }
            let angle = dy.atan2(dx);
            let mark = match state {
                // A rotating arc.
                Orb::Processing | Orb::Transcribing => {
                    let turn = (angle - t * TAU / 1.2).rem_euclid(TAU) / TAU;
                    if (d - 0.50).abs() < 0.06 { turn * turn } else { 0.0 }
                }
                // Three moving bars.
                Orb::Responding | Orb::Speaking => (-1..=1)
                    .map(|i| {
                        let height = 0.10 + 0.20 * (t * 7.0 + i as f32 * 1.7).sin().abs();
                        f32::from((dx - i as f32 * 0.19).abs() < 0.05 && dy.abs() < height)
                    })
                    .fold(0.0, f32::max),
                // A pulsing centre dot.
                Orb::Capturing => edge(0.16 + 0.08 * wave(0.8)),
                // Exclamation mark.
                Orb::AwaitingApproval | Orb::Error | Orb::MicUnavailable => {
                    f32::from(dx.abs() < 0.06 && ((-0.32..0.08).contains(&dy) || (0.18..0.30).contains(&dy)))
                }
                // A ring that opens and closes.
                Orb::Listening => (1.0 - ((d - 0.28 - 0.12 * wave(1.2)) * 16.0).abs()).max(0.0),
                Orb::AwaitingControl => (1.0 - ((d - 0.34) * 16.0).abs()).max(0.0),
                Orb::Executing => {
                    let turn = (angle - t * TAU / 1.7).rem_euclid(TAU) / TAU;
                    if (d - 0.5).abs() < 0.06 { turn * turn } else { 0.0 }
                }
                // Pause bars.
                Orb::Paused => f32::from((dx.abs() - 0.13).abs() < 0.05 && dy.abs() < 0.22),
                Orb::Activated => (1.0 - ((d - 0.34) * 16.0).abs()).max(0.0),
                Orb::Idle => edge(0.12) * (0.55 + 0.35 * wave(4.0)),
                Orb::Authorized => edge(0.12) * 0.7,
            };
            for c in &mut rgb {
                *c += (245.0 - *c) * mark;
            }
            let dim = if state == Orb::Paused { 0.7 } else { 1.0 };
            let halo = ((1.0 - d) / 0.30).clamp(0.0, 1.0).powi(2) * glow * (1.0 - body);
            let alpha = (body * 0.96 + halo) * dim;
            let channel =
                |i: usize| ((rgb[i].min(255.0) * body * 0.96 + accent[i] * halo) * dim).min(255.0 * alpha) as u32;
            out.push(((alpha * 255.0) as u32) << 24 | channel(0) << 16 | channel(1) << 8 | channel(2));
        }
    }
    out
}

/// A red dot, upper right, shown for as long as the microphone is open.
pub fn mic_dot(pixels: &mut [u32], size: usize) {
    let half = size as f32 / 2.0;
    let radius = size as f32 * 0.14;
    let centre = (size as f32 - radius - 1.0, radius + 1.0);
    for (i, pixel) in pixels.iter_mut().enumerate() {
        let (x, y) = ((i % size) as f32 + 0.5, (i / size) as f32 + 0.5);
        let d = ((x - centre.0).powi(2) + (y - centre.1).powi(2)).sqrt();
        if d <= radius.min(half) {
            *pixel = 0xFFFF_3B30;
        }
    }
}

/// Centre and radius of the talk button on the orb, bottom right.
fn talk_button(size: usize) -> (f32, f32) {
    let radius = size as f32 * 0.19;
    (size as f32 - radius - 1.0, radius)
}

/// Whether a click at `(x, y)` on an orb `size` pixels wide is on the talk button.
pub fn on_talk_button(x: i32, y: i32, size: usize) -> bool {
    let (centre, radius) = talk_button(size);
    let (dx, dy) = (x as f32 + 0.5 - centre, y as f32 + 0.5 - centre);
    dx * dx + dy * dy <= (radius + 2.0) * (radius + 2.0)
}

/// Draws the talk button: a microphone on a disc, red while one is open.
pub fn talk_badge(pixels: &mut [u32], size: usize, open: bool) {
    let (centre, radius) = talk_button(size);
    let disc: [f32; 3] = if open { [255.0, 59.0, 48.0] } else { [58.0, 60.0, 92.0] };
    for (i, pixel) in pixels.iter_mut().enumerate() {
        let (x, y) = ((i % size) as f32 + 0.5, (i / size) as f32 + 0.5);
        let cover = (radius - ((x - centre).powi(2) + (y - centre).powi(2)).sqrt() + 0.5).clamp(0.0, 1.0);
        if cover == 0.0 {
            continue;
        }
        // The microphone, in units of the radius.
        let (u, v) = ((x - centre) / radius, (y - centre) / radius);
        let capsule = u.hypot(v - v.clamp(-0.38, -0.06)) <= 0.22;
        let ring = v >= -0.08 && (u.hypot(v + 0.08) - 0.44).abs() <= 0.09;
        let stem = u.abs() <= 0.09 && (0.36..=0.66).contains(&v);
        let colour = if capsule || ring || stem { [255.0; 3] } else { disc };
        let under = *pixel;
        let channel = |shift: u32| (under >> shift & 255) as f32 * (1.0 - cover);
        let mix = |c: f32, shift: u32| ((c * cover + channel(shift)).round() as u32).min(255) << shift;
        *pixel = mix(255.0, 24) | mix(colour[0], 16) | mix(colour[1], 8) | mix(colour[2], 0);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_orb_says_what_the_voice_is_doing_and_approvals_come_first() {
        let speaking = Facts {
            busy: true,
            voice: VoiceState::Speaking,
            ..Default::default()
        };
        assert_eq!(Orb::from_facts(speaking), Orb::Speaking);
        assert_eq!(
            Orb::from_facts(Facts {
                control_awaiting: true,
                ..speaking
            }),
            Orb::AwaitingControl
        );
        let mut pixels = orb_pixels(Orb::Idle, 0.0, 60);
        let before = pixels.clone();
        mic_dot(&mut pixels, 60);
        assert_ne!(pixels, before);
    }

    use super::*;

    #[derive(Default)]
    struct Fake {
        taken: Vec<Hotkey>,
        now: Option<Hotkey>,
        released: u32,
    }
    impl Keyboard for Fake {
        fn register(&mut self, key: &Hotkey) -> bool {
            let free = !self.taken.contains(key);
            if free {
                self.now = Some(key.clone());
            }
            free
        }
        fn unregister(&mut self) {
            self.now = None;
            self.released += 1;
        }
    }

    #[test]
    fn hotkeys_parse_and_round_trip() {
        assert_eq!(Hotkey::parse("Ctrl+Shift+Space"), Some(Hotkey::default()));
        for text in ["Ctrl+Alt+P", "Win+F12", "Alt+7"] {
            assert_eq!(Hotkey::parse(text).unwrap().label(), text);
        }
        for bad in ["", "A", "Shift+A", "Ctrl", "Ctrl+A+B", "Ctrl+F25"] {
            assert_eq!(Hotkey::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_conflict_keeps_the_old_shortcut_and_exit_releases_it() {
        let busy = Hotkey::parse("Ctrl+Alt+P").unwrap();
        let mut system = Fake {
            taken: vec![busy.clone()],
            ..Fake::default()
        };
        let mut shortcut = Shortcut::default();
        shortcut.set(&mut system, Hotkey::default()).unwrap();
        assert!(shortcut.set(&mut system, busy).unwrap_err().contains("Ctrl+Alt+P"));
        assert_eq!(system.now, Some(Hotkey::default()));
        shortcut.release(&mut system);
        shortcut.release(&mut system);
        assert_eq!((system.now.clone(), system.released), (None, 2));
    }

    #[test]
    fn settings_persist_and_bad_values_fall_back() {
        let s = Settings {
            model: Some("gemini-2.5-flash".into()),
            hotkey: Hotkey::parse("Ctrl+Alt+J").unwrap(),
            orb: false,
            orb_position: Some((-1900, 40)),
            open_main: true,
            close_popups: false,
            web_search: false,
            capture_duration: CaptureDuration::AskEveryTime,
            voice: VoiceSettings {
                wake: true,
                microphone: "Headset".into(),
                ..Default::default()
            },
        };
        assert_eq!(Settings::parse(&s.serialize()), s);
        assert_eq!(Settings::parse("hotkey=nonsense\norb_x=4"), Settings::default());
    }

    #[test]
    fn capture_duration_settings_round_trip_and_reject_invalid_values() {
        let settings = Settings {
            capture_duration: CaptureDuration::CustomMinutes(73),
            ..Settings::default()
        };
        assert_eq!(Settings::parse(&settings.serialize()), settings);
        assert_eq!(CaptureDuration::parse("custom", 0), CaptureDuration::AskEveryTime);
        assert_eq!(CaptureDuration::parse("custom", 1441), CaptureDuration::AskEveryTime);
        assert_eq!(CaptureDuration::parse("30", 10), CaptureDuration::Minutes(30));
    }

    #[test]
    fn orb_shows_the_most_important_fact() {
        let mut f = Facts::default();
        assert_eq!(Orb::from_facts(f), Orb::Idle);
        f.prompt_open = true;
        assert_eq!(Orb::from_facts(f), Orb::Activated);
        f.paused = true;
        assert_eq!(Orb::from_facts(f), Orb::Paused);
        f.busy = true;
        assert_eq!(Orb::from_facts(f), Orb::Processing);
        f.replying = true;
        assert_eq!(Orb::from_facts(f), Orb::Responding);
        f.capturing = true;
        assert_eq!(Orb::from_facts(f), Orb::Capturing);
        f.approving = true;
        assert_eq!(Orb::from_facts(f), Orb::AwaitingApproval);
    }

    #[test]
    fn placement_stays_on_screen_including_left_monitors() {
        let left = (-1920, 0, 0, 1040);
        assert_eq!(clamp((500, -50), (56, 56), left), (-56, 0));
        let (x, y) = default_position(56, left);
        assert!(x >= left.0 && x + 56 <= left.2 && y + 56 <= left.3);
    }

    #[test]
    fn the_talk_button_is_drawn_where_it_is_clicked() {
        let plain = orb_pixels(Orb::Idle, 0.0, 60);
        let mut pixels = plain.clone();
        talk_badge(&mut pixels, 60, false);
        let changed: Vec<usize> = (0..pixels.len()).filter(|&i| pixels[i] != plain[i]).collect();
        assert!(!changed.is_empty());
        assert!(
            changed
                .iter()
                .all(|&i| on_talk_button((i % 60) as i32, (i / 60) as i32, 60))
        );
        // The middle of the orb still opens the prompt.
        assert!(!on_talk_button(30, 30, 60));
        assert!(pixels.iter().all(|p| {
            let a = p >> 24;
            (p >> 16 & 255) <= a && (p >> 8 & 255) <= a && (p & 255) <= a
        }));
    }

    #[test]
    fn orb_pixels_are_premultiplied_with_clear_corners() {
        for state in [Orb::Idle, Orb::Processing, Orb::Error, Orb::Paused] {
            let pixels = orb_pixels(state, 1.3, 56);
            assert_eq!(pixels.len(), 56 * 56);
            assert_eq!(pixels[0], 0);
            assert!(pixels.iter().all(|p| {
                let a = p >> 24;
                (p >> 16 & 255) <= a && (p >> 8 & 255) <= a && (p & 255) <= a
            }));
        }
    }
}
