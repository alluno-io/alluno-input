//! Guards every pad profile against a browser's Gamepad API, what a gamepad tester page shows: a
//! page served on 127.0.0.1 posts what `navigator.getGamepads()` reads and plays the rumble it is
//! told to, while the host plugs each profile. Needs the AllunoVHID bus, a desktop session and
//! Edge or Chrome at `BROWSER` (Edge by default).
//! Run: cargo test -p alluno-input-windows --test hw_browser -- --ignored --nocapture --test-threads=1

#![cfg(target_os = "windows")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alluno_input_core::{GamepadOutput, GamepadProfile, GamepadState, Host, Options, buttons};
use alluno_input_windows::Input;

const APPEAR: Duration = Duration::from_secs(10);
const SETTLE: Duration = Duration::from_millis(800);
const EDGE: &str = r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe";

const PAGE: &str = r#"<!DOCTYPE html><html><body><pre id="out">waiting for a pad</pre><script>
const out = document.getElementById('out');
function snapshot() {
  return Array.from(navigator.getGamepads()).filter(Boolean).map(p => ({
    index: p.index, id: p.id, mapping: p.mapping,
    buttons: p.buttons.map(b => Math.round(b.value * 100) / 100),
    axes: p.axes.map(a => Math.round(a * 100) / 100),
    rumble: !!(p.vibrationActuator && (p.vibrationActuator.effects || ['dual-rumble']).includes('dual-rumble')),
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
        const done = pad && pad.vibrationActuator
          ? await pad.vibrationActuator.playEffect('dual-rumble', { duration: 600, strongMagnitude: 1.0, weakMagnitude: 0.5 })
          : 'no actuator';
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

/// The browser window the checks read through, closed with every process on its profile, since
/// the browser hands itself off to another process when it starts, and its profile then removed.
struct Browser {
    child: Child,
    profile: PathBuf,
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = Command::new("taskkill")
            .args(["/PID", &self.child.id().to_string(), "/T", "/F"])
            .output();
        let name = self
            .profile
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let _ = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "Get-CimInstance Win32_Process | Where-Object {{ $_.ProcessId -ne $PID -and $_.CommandLine -like '*{name}*' }} | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }}"
                ),
            ])
            .output();
        let until = Instant::now() + Duration::from_secs(10);
        while self.profile.exists() && Instant::now() < until {
            if std::fs::remove_dir_all(&self.profile).is_err() {
                std::thread::sleep(Duration::from_millis(250));
            }
        }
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
            });
        }
        pads
    }
}

fn pressed() -> GamepadState {
    GamepadState {
        buttons: buttons::A | buttons::DPAD_UP | buttons::LEFT_SHOULDER | buttons::START,
        left_trigger: 0,
        right_trigger: 255,
        thumb_lx: i16::MAX,
        thumb_ly: 0,
        thumb_rx: 0,
        thumb_ry: i16::MIN,
    }
}

fn outputs_for(time: Duration, outputs: &Receiver<GamepadOutput>) -> Vec<GamepadOutput> {
    std::thread::sleep(time);
    outputs.try_iter().collect()
}

/// The buttons the page reads down, by standard mapping index.
fn down(pad: &serde_like::Pad) -> Vec<usize> {
    pad.buttons
        .iter()
        .enumerate()
        .filter(|(_, value)| **value > 0.5)
        .map(|(index, _)| index)
        .collect()
}

/// Whether a browser maps a profile to the standard gamepad, and whether it can rumble it: on
/// Windows Chromium rumbles XInput pads, the DualShock 4 and the Switch Pro, not the DualSense.
fn expected(profile: GamepadProfile) -> (bool, bool) {
    match profile {
        GamepadProfile::DualSense => (true, false),
        GamepadProfile::GenericHid => (false, false),
        _ => (true, true),
    }
}

#[test]
#[ignore = "requires the AllunoVHID bus, a desktop session and a browser"]
fn every_pad_profile_reaches_a_browser_as_a_standard_gamepad() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a local port");
    let port = listener.local_addr().unwrap().port();
    let shared = Arc::new(Mutex::new(Shared::default()));
    std::thread::spawn({
        let shared = Arc::clone(&shared);
        move || serve(listener, shared)
    });
    let browser = std::env::var("BROWSER").unwrap_or_else(|_| EDGE.to_string());
    let profile_dir = std::env::temp_dir().join(format!("alluno-pads-{}", std::process::id()));
    let _browser = Browser {
        child: Command::new(&browser)
            .arg(format!("--user-data-dir={}", profile_dir.display()))
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--new-window",
            ])
            .arg(format!("http://127.0.0.1:{port}/"))
            .spawn()
            .expect("the browser starts"),
        profile: profile_dir,
    };
    std::thread::sleep(Duration::from_secs(5));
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
        println!(
            "{profile:?}: {:?} mapping {:?} rumble {}",
            seen.id, seen.mapping, seen.rumble
        );
        if (seen.mapping == "standard") != standard || seen.rumble != rumbles {
            wrong.push(format!(
                "{profile:?}: mapping {:?} and rumble {}, not standard {standard} and rumble {rumbles}",
                seen.mapping, seen.rumble
            ));
        }
        pad.submit(&pressed()).expect("a pressed report");
        let until = Instant::now() + Duration::from_secs(3);
        let mut now = None;
        while Instant::now() < until {
            std::thread::sleep(Duration::from_millis(100));
            now = pads(&shared).into_iter().find(|p| p.index == seen.index);
            if now.as_ref().is_some_and(|pad| !down(pad).is_empty()) {
                break;
            }
        }
        if standard {
            let read = now.map(|pad| (down(&pad), pad.axes)).unwrap_or_default();
            if read.0 != [0, 4, 7, 9, 12]
                || read.1.first().is_none_or(|x| *x < 0.95)
                || read.1.get(3).is_none_or(|y| *y < 0.95)
            {
                wrong.push(format!("{profile:?}: pressed reads {read:?}"));
            }
        }
        pad.submit(&GamepadState::default())
            .expect("a neutral report");
        std::thread::sleep(SETTLE);
        let _ = outputs.try_iter().count();
        if rumbles {
            shared
                .lock()
                .unwrap()
                .commands
                .push(format!("rumble {}", seen.index));
            let heard = outputs_for(Duration::from_millis(1500), &outputs);
            if !heard.iter().any(
                |output| matches!(output, GamepadOutput::Rumble { large, .. } if *large >= 200),
            ) {
                wrong.push(format!(
                    "{profile:?}: the browser's rumble arrived as {heard:?}"
                ));
            }
        }
        drop(pad);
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
