//! The controls the pad checks press one at a time: every button, each trigger pulled fully and
//! each stick pushed fully along each direction, with what a reader sees change for each.

use std::time::{Duration, Instant};

use alluno_input_core::{GamepadState, buttons};

const PRESS: Duration = Duration::from_millis(2000);

/// One control a check presses on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Button(u16),
    LeftTrigger,
    RightTrigger,
    LeftStick(i16, i16),
    RightStick(i16, i16),
}

/// The buttons in the order the checks press them, by the names they report them under.
pub const BUTTONS: [(u16, &str); 15] = [
    (buttons::A, "A"),
    (buttons::B, "B"),
    (buttons::X, "X"),
    (buttons::Y, "Y"),
    (buttons::LEFT_SHOULDER, "LB"),
    (buttons::RIGHT_SHOULDER, "RB"),
    (buttons::BACK, "Back"),
    (buttons::START, "Start"),
    (buttons::GUIDE, "Guide"),
    (buttons::LEFT_THUMB, "LS"),
    (buttons::RIGHT_THUMB, "RS"),
    (buttons::DPAD_UP, "Up"),
    (buttons::DPAD_DOWN, "Down"),
    (buttons::DPAD_LEFT, "Left"),
    (buttons::DPAD_RIGHT, "Right"),
];

const PUSHES: [(i16, i16); 4] = [(i16::MAX, 0), (i16::MIN, 0), (0, i16::MAX), (0, i16::MIN)];

/// Every control a check presses.
pub fn controls() -> Vec<Control> {
    let mut all: Vec<Control> = BUTTONS
        .iter()
        .map(|(bit, _)| Control::Button(*bit))
        .collect();
    all.extend([Control::LeftTrigger, Control::RightTrigger]);
    all.extend(PUSHES.map(|(x, y)| Control::LeftStick(x, y)));
    all.extend(PUSHES.map(|(x, y)| Control::RightStick(x, y)));
    all
}

impl Control {
    /// The report that presses only this control.
    pub fn state(self) -> GamepadState {
        let mut state = GamepadState::default();
        match self {
            Control::Button(bit) => state.buttons = bit,
            Control::LeftTrigger => state.left_trigger = 255,
            Control::RightTrigger => state.right_trigger = 255,
            Control::LeftStick(x, y) => (state.thumb_lx, state.thumb_ly) = (x, y),
            Control::RightStick(x, y) => (state.thumb_rx, state.thumb_ry) = (x, y),
        }
        state
    }

    pub fn name(self) -> String {
        let way = |x: i16, y: i16| match (x.signum(), y.signum()) {
            (1, _) => "right",
            (-1, _) => "left",
            (_, 1) => "up",
            _ => "down",
        };
        match self {
            Control::Button(bit) => BUTTONS
                .iter()
                .find(|(button, _)| *button == bit)
                .map_or_else(|| format!("{bit:#06x}"), |(_, name)| (*name).to_string()),
            Control::LeftTrigger => "LT".into(),
            Control::RightTrigger => "RT".into(),
            Control::LeftStick(x, y) => format!("left stick {}", way(x, y)),
            Control::RightStick(x, y) => format!("right stick {}", way(x, y)),
        }
    }
}

/// What moved between two readings: each input by name, and which way it went.
pub type Change = Vec<(String, i8)>;

/// Reads until `done` holds or `time` runs out, and returns the last reading.
pub fn settle<T>(mut read: impl FnMut() -> T, done: impl Fn(&T) -> bool, time: Duration) -> T {
    let until = Instant::now() + time;
    loop {
        let value = read();
        if done(&value) || Instant::now() >= until {
            return value;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Presses each of `controls` alone and lets it go, with `change` reading what moved since the pad
/// sat at rest, and returns what each control moved beside a line for everything wrong. A control
/// must move exactly what `wants` names, or anything when it names nothing, no two controls may
/// move the same thing, and every release must bring the pad back to rest.
pub fn sweep(
    controls: &[Control],
    mut submit: impl FnMut(&GamepadState),
    mut change: impl FnMut() -> Change,
    wants: impl Fn(Control) -> Option<Change>,
) -> (Vec<(Control, Change)>, Vec<String>) {
    let mut wrong = Vec::new();
    let mut seen: Vec<(Control, Change)> = Vec::new();
    for &control in controls {
        let want = wants(control);
        submit(&control.state());
        let got = settle(
            &mut change,
            |got| want.as_ref().map_or(!got.is_empty(), |want| got == want),
            PRESS,
        );
        match &want {
            Some(want) if &got != want => {
                wrong.push(format!("{} moves {got:?}, not {want:?}", control.name()))
            }
            None if got.is_empty() => wrong.push(format!("{} moves nothing", control.name())),
            _ => {}
        }
        if let Some((other, _)) = seen
            .iter()
            .find(|(_, earlier)| !got.is_empty() && *earlier == got)
        {
            wrong.push(format!(
                "{} and {} both move {got:?}",
                other.name(),
                control.name()
            ));
        }
        submit(&GamepadState::default());
        let back = settle(&mut change, Vec::is_empty, PRESS);
        if !back.is_empty() {
            wrong.push(format!(
                "after {} the pad stays at {back:?}",
                control.name()
            ));
        }
        seen.push((control, got));
    }
    (seen, wrong)
}
