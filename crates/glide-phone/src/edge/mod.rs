//! Share input devices from the computer (KDE Connect's `shareinputdevices`) without the
//! `InputCapture` portal: a 1 px transparent layer-shell strip on the chosen screen edge notices
//! the pointer arriving there. The pointer is then locked to the strip (pointer constraints),
//! keyboard focus and shortcuts are taken, and relative motion, buttons, scrolling and keys go
//! to the phone until it hands the cursor back. Two ways back never need the phone: Ctrl+Alt+Esc,
//! and pushing the cursor back towards this screen well past where the phone would let it go.
//!
//! The Wayland side runs on its own thread; [`Translator`] turns what it reports into KDE
//! Connect packets and is pure, so it is unit-tested.

mod strip;
#[cfg(test)]
mod tests;

use serde_json::json;
use xkbcommon::xkb;

pub use self::strip::EdgeCapture;
use crate::plugins::mousepad::PACKET_TYPE_MOUSEPAD_REQUEST;
use crate::protocol::packet::NetworkPacket;

pub const PACKET_TYPE_SHAREINPUTDEVICES: &str = "kdeconnect.shareinputdevices";
pub const PACKET_TYPE_SHAREINPUTDEVICES_REQUEST: &str = "kdeconnect.shareinputdevices.request";

/// The side of this computer's screen the phone sits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    pub const ALL: [Self; 4] = [Self::Left, Self::Right, Self::Top, Self::Bottom];

    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.name() == name)
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Top => "top",
            Self::Bottom => "bottom",
        }
    }

    /// `Qt::Edge` of the side the cursor leaves this screen by. The phone reads the same bits
    /// mirrored (Qt's `LeftEdge` 0x2 is Android's `RIGHT_EDGE` 0x2), so it enters on its far side.
    #[must_use]
    pub fn kde(self) -> i64 {
        match self {
            Self::Top => 0x1,
            Self::Left => 0x2,
            Self::Right => 0x4,
            Self::Bottom => 0x8,
        }
    }

    fn vertical(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }
}

/// What the strip noticed while the phone has the cursor.
#[derive(Debug, Clone, PartialEq)]
pub enum Captured {
    /// The pointer reached the edge at `along` pixels from its start (top or left).
    Entered {
        along: i32,
    },
    Motion {
        dx: f64,
        dy: f64,
    },
    /// Linux button code (`BTN_LEFT` = 0x110, ...).
    Button {
        code: u32,
        pressed: bool,
    },
    Scroll {
        dx: f64,
        dy: f64,
    },
    /// A key press: its keysym, the text it types now, the text without modifiers.
    Key {
        sym: u32,
        text: String,
        base: String,
        ctrl: bool,
        alt: bool,
        shift: bool,
        logo: bool,
    },
    /// The user took the cursor back (Ctrl+Alt+Esc, pushing back) or the compositor ended the lock.
    TakenBack,
    /// The compositor removed the strip (its screen went away).
    Closed,
}

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;

/// KDE Connect's special key number for a keysym.
#[must_use]
pub fn special_key(sym: u32) -> Option<u64> {
    Some(match sym {
        xkb::keysyms::KEY_BackSpace => 1,
        xkb::keysyms::KEY_Tab | xkb::keysyms::KEY_ISO_Left_Tab => 2,
        xkb::keysyms::KEY_Left => 4,
        xkb::keysyms::KEY_Up => 5,
        xkb::keysyms::KEY_Right => 6,
        xkb::keysyms::KEY_Down => 7,
        xkb::keysyms::KEY_Page_Up => 8,
        xkb::keysyms::KEY_Page_Down => 9,
        xkb::keysyms::KEY_Home => 10,
        xkb::keysyms::KEY_End => 11,
        xkb::keysyms::KEY_Return | xkb::keysyms::KEY_KP_Enter => 12,
        xkb::keysyms::KEY_Delete => 13,
        xkb::keysyms::KEY_Escape => 14,
        xkb::keysyms::KEY_Print | xkb::keysyms::KEY_Sys_Req => 15,
        xkb::keysyms::KEY_Scroll_Lock => 16,
        f @ xkb::keysyms::KEY_F1..=xkb::keysyms::KEY_F12 => 21 + u64::from(f - xkb::keysyms::KEY_F1),
        _ => return None,
    })
}

/// Turns captured input into packets for the phone.
#[derive(Debug, Default)]
pub struct Translator {
    left_down: bool,
    dragging: bool,
    /// Motion below a whole pixel, kept for the next event (the phone rounds every delta
    /// away from zero, so fractions sent as they come would make its cursor run ahead).
    rest: (f64, f64),
}

impl Translator {
    pub fn finish(&mut self) -> Option<NetworkPacket> {
        std::mem::take(self)
            .dragging
            .then(|| NetworkPacket::new(PACKET_TYPE_MOUSEPAD_REQUEST, json!({ "singlerelease": true })))
    }

    #[must_use]
    pub fn packets(&mut self, event: &Captured, edge: Edge) -> Vec<NetworkPacket> {
        let pad = |body: serde_json::Value| NetworkPacket::new(PACKET_TYPE_MOUSEPAD_REQUEST, body);
        match event {
            Captured::Entered { along } => {
                *self = Self::default();
                let (dx, dy) = if edge.vertical() { (0, *along) } else { (*along, 0) };
                vec![NetworkPacket::new(
                    PACKET_TYPE_SHAREINPUTDEVICES_REQUEST,
                    json!({ "exitEdge": edge.kde(), "deltax": dx, "deltay": dy }),
                )]
            }
            Captured::Motion { dx, dy } => {
                let mut out = Vec::new();
                // A press that moves is a drag: hold, move, release (the phone's swipe).
                if self.left_down && !self.dragging {
                    self.dragging = true;
                    out.push(pad(json!({ "singlehold": true })));
                }
                self.rest.0 += dx;
                self.rest.1 += dy;
                let (x, y) = (self.rest.0.trunc(), self.rest.1.trunc());
                self.rest = (self.rest.0 - x, self.rest.1 - y);
                if x != 0.0 || y != 0.0 {
                    #[allow(clippy::cast_possible_truncation)]
                    out.push(pad(json!({ "dx": x as i64, "dy": y as i64 })));
                }
                out
            }
            Captured::Button { code, pressed } => match (*code, *pressed) {
                (BTN_LEFT, true) => {
                    self.left_down = true;
                    Vec::new()
                }
                (BTN_LEFT, false) => {
                    let was_drag = std::mem::take(&mut self.dragging);
                    self.left_down = false;
                    vec![pad(if was_drag { json!({ "singlerelease": true }) } else { json!({ "singleclick": true }) })]
                }
                (BTN_RIGHT, true) => vec![pad(json!({ "rightclick": true }))],
                (BTN_MIDDLE, true) => vec![pad(json!({ "middleclick": true }))],
                (BTN_SIDE, true) => vec![pad(json!({ "backclick": true }))],
                (BTN_EXTRA, true) => vec![pad(json!({ "forwardclick": true }))],
                _ => Vec::new(),
            },
            Captured::Scroll { dx, dy } => vec![pad(json!({ "scroll": true, "dx": dx, "dy": dy }))],
            Captured::Key { sym, text, base, ctrl, alt, shift, logo } => {
                let mods = |mut body: serde_json::Value| {
                    for (name, on) in [("ctrl", *ctrl), ("alt", *alt), ("shift", *shift), ("super", *logo)] {
                        if on {
                            body[name] = json!(true);
                        }
                    }
                    body
                };
                let printable = |t: &str| !t.is_empty() && !t.chars().any(char::is_control);
                if let Some(code) = special_key(*sym) {
                    vec![pad(mods(json!({ "specialKey": code })))]
                } else if (*ctrl || *alt || *logo) && printable(base) {
                    // Shortcuts go by the key itself (Ctrl+C, not the control character).
                    vec![pad(mods(json!({ "key": base.to_lowercase() })))]
                } else if printable(text) {
                    vec![pad(json!({ "key": text }))]
                } else {
                    Vec::new() // modifiers alone, dead keys, ...
                }
            }
            Captured::TakenBack | Captured::Closed => Vec::new(),
        }
    }
}

/// Motion `(dx, dy)` measured into the phone: negative goes back towards this screen.
#[must_use]
pub fn into_phone(edge: Edge, dx: f64, dy: f64) -> f64 {
    match edge {
        Edge::Left => -dx,
        Edge::Right => dx,
        Edge::Top => -dy,
        Edge::Bottom => dy,
    }
}

/// Pixels pushed back past the entry point after which this computer takes the cursor back
/// itself. A phone that answers lets go at the entry point already, so only a phone that is
/// locked, asleep or gone ever gets here.
// shortcut: depth is not capped at the phone's far side (its size is unknown here), so motion
// past that side must be pushed back too; send the screen size in the request if that bites.
pub const TAKE_BACK_PUSH: f64 = 150.0;
