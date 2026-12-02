//! With `agent on`, the agent's seats (`cua-agent`, `cua-agent-2`) are announced only to the
//! pleamar programs, which tell them from yours by name. Any other program sees your seat alone:
//! Zed takes the last seat announced and GTK 3 the last one for its clipboard and selection, so
//! with the agent's after yours they listened to the agent's (no click, no key, no copy of yours).
//! A screenless session (`pleamar-wm headless`) with `agent on`, and this file's own client,
//! run once as it is and once copied as `pleamar-seat-probe`.
//! Without a card to paint with, the session says so and the test passes without trying.

use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_registry::WlRegistry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle};

#[derive(Default)]
struct App {
    names: Vec<String>,
}
impl Dispatch<WlRegistry, GlobalListContents> for App {
    fn event(_: &mut Self, _: &WlRegistry, _: wayland_client::protocol::wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_seat::WlSeat, ()> for App {
    fn event(app: &mut Self, _: &wl_seat::WlSeat, event: wl_seat::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_seat::Event::Name { name } = event {
            app.names.push(name);
        }
    }
}

/// The names of the seats a program connecting to `socket` is told of, in the order announced.
fn seats_seen(socket: &Path) -> Vec<String> {
    let conn = Connection::from_socket(UnixStream::connect(socket).unwrap()).unwrap();
    let (globals, mut queue) = registry_queue_init::<App>(&conn).unwrap();
    let qh = queue.handle();
    let seats: Vec<(u32, u32)> = globals.contents().with_list(|l| l.iter().filter(|g| g.interface == "wl_seat").map(|g| (g.name, g.version)).collect());
    for (name, version) in &seats {
        let _: wl_seat::WlSeat = globals.registry().bind(*name, (*version).min(9), &qh, ());
    }
    let mut app = App::default();
    queue.roundtrip(&mut app).unwrap();
    queue.roundtrip(&mut app).unwrap();
    app.names
}

/// Run as `pleamar-seat-probe` by the test below: says the seats it was told of, and nothing else.
#[test]
#[ignore = "run by a_program_that_is_not_pleamar_sees_your_seat_alone"]
fn probe() {
    if let Some(socket) = std::env::var_os("SEAT_PROBE_SOCKET") {
        println!("seats: {}", seats_seen(Path::new(&socket)).join(","));
    }
}

/// The socket programs connect to, as the session says it, once it has painted.
fn socket_of(log: &Path, run: &Path, limit: Duration) -> Option<PathBuf> {
    let start = Instant::now();
    while start.elapsed() < limit {
        let mut text = String::new();
        let _ = std::fs::File::open(log).and_then(|mut f| f.read_to_string(&mut text));
        if let Some(name) = text.lines().find_map(|l| l.split("WAYLAND_DISPLAY=").nth(1)).filter(|_| text.contains("first frame")) {
            let path = run.join(name.trim());
            if path.exists() {
                return Some(path);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

#[test]
fn a_program_that_is_not_pleamar_sees_your_seat_alone() {
    let dir = std::env::temp_dir().join(format!("as-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (home, run) = (dir.join("home"), dir.join("run"));
    for d in [home.join(".config/pleamar"), home.join(".cache"), home.join(".local/share"), home.join(".local/state"), run.clone()] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(home.join(".config/pleamar/session.conf"), "agent on\n").unwrap();
    let log = dir.join("session.log");
    let mut c = Command::new(env!("CARGO_BIN_EXE_pleamar-wm"));
    c.env_clear();
    for keep in ["PATH", "LD_LIBRARY_PATH", "VK_ICD_FILENAMES", "VK_DRIVER_FILES", "LIBGL_ALWAYS_SOFTWARE", "WGPU_BACKEND", "WGPU_ADAPTER_NAME"] {
        if let Some(v) = std::env::var_os(keep) {
            c.env(keep, v);
        }
    }
    c.env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("XDG_RUNTIME_DIR", &run)
        .env("PLEAMAR_SOCKETS", run.join("pleamar"))
        .env("PLEAMAR_NO_SKILL_REFRESH", "1")
        .env("PLEAMAR_HEADLESS_AT", "999999")
        .env("PLEAMAR_HEADLESS_PNG", dir.join("shot.png"))
        .arg("headless")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/virtual-pointer.plm"))
        .args(["--seconds", "60"])
        .stdout(std::fs::File::create(&log).unwrap())
        .stderr(Stdio::null());
    let mut wm = c.spawn().expect("pleamar-wm runs");
    let result = std::panic::catch_unwind(|| {
        let Some(socket) = socket_of(&log, &run, Duration::from_secs(60)) else {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            assert!(text.contains("no graphics driver"), "the session never listened: {text}");
            eprintln!("no card to paint with: not tried");
            return;
        };
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(text.contains("agent · computer use"), "the agent's seats were not made: {text}");
        // This test's own program: not pleamar.
        assert_eq!(seats_seen(&socket), vec!["pleamar".to_owned()], "a program that is not pleamar sees your seat alone");
        // The same program called `pleamar-seat-probe`: a pleamar is told of the agent's too.
        let probe = dir.join("pleamar-seat-probe");
        std::fs::copy(std::env::current_exe().unwrap(), &probe).unwrap();
        let out = Command::new(&probe).env("SEAT_PROBE_SOCKET", &socket).args(["--exact", "probe", "--ignored", "--nocapture", "--test-threads", "1"]).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        let seats = said.lines().find_map(|l| l.split_once("seats: ").map(|(_, s)| s.trim())).unwrap_or_else(|| panic!("the probe said nothing: {said}"));
        assert_eq!(seats, "pleamar,cua-agent,cua-agent-2", "a pleamar sees yours first and the agent's after it");
    });
    let _ = wm.kill();
    let _ = wm.wait();
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}
