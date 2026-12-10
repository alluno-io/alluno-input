//! Guards every pad profile against a browser's Gamepad API, what a gamepad tester page shows: a
//! page served on 127.0.0.1 posts what `navigator.getGamepads()` reads and plays the rumble it is
//! told to, while the host plugs each profile and presses every button, trigger and stick
//! direction alone, each of which must move only its own place in the standard layout. Both
//! triggers are pulled halfway once first, as a hand would: Chromium hides an axis until it has
//! read near zero once, which a raw trigger resting at its end only does on its way. Needs write access to /dev/uhid, a desktop session
//! and a Chromium browser, the command in `BROWSER` (`flatpak run com.google.Chrome` by default).
//! Run: cargo test -p alluno-input-linux --test hw_browser -- --ignored --nocapture --test-threads=1

#![cfg(target_os = "linux")]

mod controls;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alluno_input_core::{GamepadOutput, GamepadProfile, GamepadState, Host, Options, buttons};
use alluno_input_linux::Input;
use controls::{Change, Control, sweep};

const APPEAR: Duration = Duration::from_secs(10);
const SETTLE: Duration = Duration::from_millis(800);
const CHROME: &str = "flatpak run com.google.Chrome";

const PAGE: &str = r#"<!DOCTYPE html><html><body><pre id="out">waiting for a pad</pre><script>
const out = document.getElementById('out');
function snapshot() {
  return Array.from(navigator.getGamepads()).filter(Boolean).map(p => ({
    index: p.index, id: p.id, mapping: p.mapping,
    buttons: p.buttons.map(b => Math.round(b.value * 100) / 100),
    axes: p.axes.map(a => Math.round(a * 100) / 100),
    rumble: !!(p.vibrationActuator && (p.vibrationActuator.effects || ['dual-rumble']).includes('dual-rumble')),
    actuator: p.vibrationActuator ? (p.vibrationActuator.effects || ['dual-rumble']).join('+') || 'no effects' : 'none',
  }));
}
async function report() {
  const pads = snapshot();
  out.textContent = JSON.stringify(pads, null, 1);
  try { await fetch('/state', { method: 'POST', body: JSON.stringify(pads) }); } catch (e) {}
}
async function commands() {
  for (;;) {
    try {
      const reply = await fetch('/command');
      const text = await reply.text();
      const [verb, index] = text.split(' ');
      if (verb === 'rumble') {
        const pad = navigator.getGamepads()[Number(index)];
        let done = 'no actuator';
        try {
          if (pad && pad.vibrationActuator) {
            done = await pad.vibrationActuator.playEffect('dual-rumble', { duration: 600, strongMagnitude: 1.0, weakMagnitude: 0.5 });
          }
        } catch (e) { done = 'refused: ' + e.name; }
        await fetch('/state', { method: 'POST', body: JSON.stringify({ played: String(done) }) });
      }
    } catch (e) { await new Promise(r => setTimeout(r, 200)); }
  }
}
setInterval(report, 100);
commands();
</script></body></html>"#;

/// What the page last posted, and the commands waiting for it.
#[derive(Default)]
struct Shared {
    pads: String,
    played: Vec<String>,
    commands: Vec<String>,
}

fn serve(listener: TcpListener, shared: Arc<Mutex<Shared>>) {
    for stream in listener.incoming().flatten() {
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || {
            let _ = answer(stream, &shared);
        });
    }
}

fn answer(stream: TcpStream, shared: &Mutex<Shared>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let mut length = 0usize;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header)?;
        if header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    let body = String::from_utf8_lossy(&body).into_owned();
    let path = request.split_whitespace().nth(1).unwrap_or("/");
    let reply = match path {
        "/state" => {
            let mut shared = shared.lock().unwrap();
            if body.starts_with("{\"played\"") {
                shared.played.push(body);
            } else {
                shared.pads = body;
            }
            String::new()
        }
        "/command" => {
            let until = Instant::now() + Duration::from_secs(20);
            loop {
                if let Some(command) = shared.lock().unwrap().commands.pop() {
                    break command;
                }
                if Instant::now() > until {
                    break String::new();
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        _ => PAGE.to_string(),
    };
    let kind = if path == "/" {
        "text/html"
    } else {
        "text/plain"
    };
    let mut stream = stream;
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    )
}

/// The browser window the checks read through, closed with every process on its profile, since a
/// flatpak browser runs under processes of its own, and its profile then removed.
struct Browser {
    child: Child,
    profile: PathBuf,
}

impl Drop for Browser {
    fn drop(&mut self) {
        let name = self
            .profile
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let running = || {
            Command::new("pgrep")
                .args(["-f", &name])
                .output()
                .is_ok_and(|output| !output.stdout.is_empty())
        };
        let _ = Command::new("pkill").args(["-TERM", "-f", &name]).output();
        let until = Instant::now() + Duration::from_secs(10);
        while running() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(250));
        }
        let _ = Command::new("pkill").args(["-KILL", "-f", &name]).output();
        let _ = self.child.kill();
        let _ = self.child.wait();
        let until = Instant::now() + Duration::from_secs(10);
        while self.profile.exists() && Instant::now() < until {
            if std::fs::remove_dir_all(&self.profile).is_err() {
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }
}

/// Where the browser's throwaway profile goes: a flatpak browser writes only to its own data
/// folder, which it sees at the same path as the host does.
fn profile_dir(command: &[String]) -> PathBuf {
    let name = format!("alluno-pads-{}", std::process::id());
    let app = command
        .first()
        .filter(|program| program.ends_with("flatpak"))
        .and_then(|_| {
            command
                .iter()
                .skip_while(|word| *word != "run")
                .skip(1)
                .find(|word| !word.starts_with('-'))
        });
    match (app, std::env::var_os("HOME")) {
        (Some(app), Some(home)) => PathBuf::from(home).join(".var/app").join(app).join(name),
        _ => std::env::temp_dir().join(name),
    }
}

fn pads(shared: &Mutex<Shared>) -> Vec<serde_like::Pad> {
    serde_like::parse(&shared.lock().unwrap().pads)
}

/// Just enough JSON reading for the page's own snapshot.
mod serde_like {
    #[derive(Debug, Clone)]
    pub struct Pad {
        pub index: usize,
        pub id: String,
        pub mapping: String,
        pub buttons: Vec<f32>,
        pub axes: Vec<f32>,
        pub rumble: bool,
        pub actuator: String,
    }

    pub fn parse(json: &str) -> Vec<Pad> {
        let mut pads = Vec::new();
        for object in json.split("{\"index\":").skip(1) {
            let index = object
                .split(',')
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            let string = |key: &str| {
                object
                    .split(&format!("\"{key}\":\""))
                    .nth(1)
                    .and_then(|rest| rest.split('"').next())
                    .unwrap_or("")
                    .to_string()
            };
            let numbers = |key: &str| {
                object
                    .split(&format!("\"{key}\":["))
                    .nth(1)
                    .and_then(|rest| rest.split(']').next())
                    .map(|list| list.split(',').filter_map(|n| n.parse().ok()).collect())
                    .unwrap_or_default()
            };
            pads.push(Pad {
                index,
                id: string("id"),
                mapping: string("mapping"),
                buttons: numbers("buttons"),
                axes: numbers("axes"),
                rumble: object.contains("\"rumble\":true"),
                actuator: string("actuator"),
            });
        }
        pads
    }
}

fn outputs_for(time: Duration, outputs: &Receiver<GamepadOutput>) -> Vec<GamepadOutput> {
    std::thread::sleep(time);
    outputs.try_iter().collect()
}

/// What moved between two of the page's readings of one pad.
fn moved(rest: &serde_like::Pad, now: &serde_like::Pad) -> Change {
    let mut change: Change = Vec::new();
    for (index, (before, after)) in rest.buttons.iter().zip(&now.buttons).enumerate() {
        if (after - before).abs() > 0.5 {
            change.push((format!("button {index}"), (after - before).signum() as i8));
        }
    }
    for (index, (before, after)) in rest.axes.iter().zip(&now.axes).enumerate() {
        if (after - before).abs() > 0.5 {
            change.push((format!("axis {index}"), (after - before).signum() as i8));
        }
    }
    change.sort();
    change
}

/// The place one control takes in the standard layout, or, on a pad the browser has no layout
/// for, the button number the kernel gives each button, the face buttons first.
fn place(standard: bool, control: Control) -> Option<Change> {
    let button = |index: usize| Some(vec![(format!("button {index}"), 1)]);
    let axis = |index: usize, way: i8| Some(vec![(format!("axis {index}"), way)]);
    let stick = |x_axis: usize, x: i16, y: i16| {
        if x != 0 {
            axis(x_axis, x.signum() as i8)
        } else {
            axis(x_axis + 1, -(y.signum() as i8))
        }
    };
    if !standard {
        return match control {
            Control::Button(bit) => [
                buttons::A,
                buttons::B,
                buttons::X,
                buttons::Y,
                buttons::LEFT_SHOULDER,
                buttons::RIGHT_SHOULDER,
                buttons::BACK,
                buttons::START,
                buttons::GUIDE,
                buttons::LEFT_THUMB,
                buttons::RIGHT_THUMB,
            ]
            .iter()
            .position(|button| *button == bit)
            .and_then(button),
            _ => None,
        };
    }
    match control {
        Control::Button(bit) => match bit {
            buttons::A => button(0),
            buttons::B => button(1),
            buttons::X => button(2),
            buttons::Y => button(3),
            buttons::LEFT_SHOULDER => button(4),
            buttons::RIGHT_SHOULDER => button(5),
            buttons::BACK => button(8),
            buttons::START => button(9),
            buttons::LEFT_THUMB => button(10),
            buttons::RIGHT_THUMB => button(11),
            buttons::DPAD_UP => button(12),
            buttons::DPAD_DOWN => button(13),
            buttons::DPAD_LEFT => button(14),
            buttons::DPAD_RIGHT => button(15),
            _ => button(16),
        },
        Control::LeftTrigger => button(6),
        Control::RightTrigger => button(7),
        Control::LeftStick(x, y) => stick(0, x, y),
        Control::RightStick(x, y) => stick(2, x, y),
    }
}

/// Whether a browser maps a profile to the standard gamepad, and whether it rumbles it: on Linux
/// Chromium rumbles every pad whose kernel driver plays force feedback, and drives the Switch Pro
/// over HID itself. A page sees a pad's rumble once the pad has sent input after Chromium found its
/// force feedback, which the presses before the rumble see to.
fn expected(profile: GamepadProfile) -> (bool, bool) {
    match profile {
        GamepadProfile::GenericHid => (false, false),
        _ => (true, true),
    }
}

#[test]
#[ignore = "requires /dev/uhid, a desktop session and a browser"]
fn every_pad_profile_reaches_a_browser_as_a_standard_gamepad() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a local port");
    let port = listener.local_addr().unwrap().port();
    let shared = Arc::new(Mutex::new(Shared::default()));
    std::thread::spawn({
        let shared = Arc::clone(&shared);
        move || serve(listener, shared)
    });
    let command: Vec<String> = std::env::var("BROWSER")
        .unwrap_or_else(|_| CHROME.to_string())
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let profile_dir = profile_dir(&command);
    std::fs::create_dir_all(&profile_dir).expect("the profile folder");
    let _browser = Browser {
        child: Command::new(&command[0])
            .args(&command[1..])
            .arg(format!("--user-data-dir={}", profile_dir.display()))
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--password-store=basic",
                "--disable-background-networking",
                "--new-window",
            ])
            .arg(format!("http://127.0.0.1:{port}/"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the browser starts"),
        profile: profile_dir,
    };
    let until = Instant::now() + Duration::from_secs(30);
    while shared.lock().unwrap().pads.is_empty() {
        assert!(Instant::now() < until, "the browser never loaded the page");
        std::thread::sleep(Duration::from_millis(100));
    }
    let input = Input::open(Options::default()).expect("the host opens");
    let mut wrong = Vec::new();
    for profile in GamepadProfile::ALL.iter().copied() {
        let (standard, rumbles) = expected(profile);
        let before: Vec<usize> = pads(&shared).iter().map(|pad| pad.index).collect();
        let mut pad = input.gamepad(profile).expect("the profile plugs");
        let (tx, outputs) = channel();
        pad.on_output(Box::new(move |output| {
            let _ = tx.send(output);
        }))
        .expect("the pad takes an output sink");
        let until = Instant::now() + APPEAR;
        let mut seen = None;
        while Instant::now() < until && seen.is_none() {
            pad.submit(&GamepadState {
                buttons: buttons::A,
                ..GamepadState::default()
            })
            .expect("a press");
            std::thread::sleep(Duration::from_millis(100));
            pad.submit(&GamepadState::default()).expect("a release");
            std::thread::sleep(Duration::from_millis(200));
            seen = pads(&shared)
                .into_iter()
                .find(|pad| !before.contains(&pad.index));
        }
        let Some(seen) = seen else {
            wrong.push(format!("{profile:?}: the browser saw no new gamepad"));
            continue;
        };
        println!("{profile:?}: {:?} mapping {:?}", seen.id, seen.mapping);
        if (seen.mapping == "standard") != standard {
            wrong.push(format!(
                "{profile:?}: mapping {:?}, not standard {standard}",
                seen.mapping
            ));
        }
        pad.submit(&GamepadState {
            left_trigger: 128,
            right_trigger: 128,
            ..GamepadState::default()
        })
        .expect("a half pull");
        std::thread::sleep(SETTLE);
        pad.submit(&GamepadState::default())
            .expect("a neutral report");
        std::thread::sleep(SETTLE);
        let Some(rest) = pads(&shared).into_iter().find(|p| p.index == seen.index) else {
            wrong.push(format!("{profile:?}: the pad left the page"));
            continue;
        };
        let (_, lines) = sweep(
            &controls::controls(),
            |state| pad.submit(state).expect("a report"),
            || {
                std::thread::sleep(Duration::from_millis(30));
                pads(&shared)
                    .into_iter()
                    .find(|p| p.index == seen.index)
                    .map_or_else(|| vec![("gone".to_string(), 0)], |now| moved(&rest, &now))
            },
            |control| place(standard, control),
        );
        wrong.extend(lines.into_iter().map(|line| format!("{profile:?}: {line}")));
        let _ = outputs.try_iter().count();
        let until = Instant::now() + Duration::from_secs(5);
        let mut settled = pads(&shared).into_iter().find(|p| p.index == seen.index);
        while rumbles && !settled.as_ref().is_some_and(|pad| pad.rumble) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(100));
            settled = pads(&shared).into_iter().find(|p| p.index == seen.index);
        }
        let rumble = settled.as_ref().is_some_and(|pad| pad.rumble);
        let actuator = settled.map(|pad| pad.actuator).unwrap_or_default();
        shared.lock().unwrap().played.clear();
        shared
            .lock()
            .unwrap()
            .commands
            .push(format!("rumble {}", seen.index));
        let heard = outputs_for(Duration::from_millis(1500), &outputs);
        let played = shared.lock().unwrap().played.join(" ");
        println!("   actuator {actuator:?}, played {played}, heard {heard:?}");
        if rumbles && !rumble {
            wrong.push(format!(
                "{profile:?}: the browser offers no rumble (actuator {actuator:?})"
            ));
        }
        if rumble
            && !heard.iter().any(
                |output| matches!(output, GamepadOutput::Rumble { large, .. } if *large >= 200),
            )
        {
            wrong.push(format!(
                "{profile:?}: the browser's rumble arrived as {heard:?}"
            ));
        }
        drop(pad);
        let until = Instant::now() + APPEAR;
        while pads(&shared).iter().any(|pad| pad.index == seen.index) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    assert!(
        wrong.is_empty(),
        "{}",
        wrong.join(
            "
"
        )
    );
}
