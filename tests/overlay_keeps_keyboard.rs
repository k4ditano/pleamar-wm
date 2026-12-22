//! A program's surface that holds all of the keyboard (`keyboard: exclusive`: a screenshot tool, a
//! launcher) keeps it when another window becomes the focused one under it —the mouse passed over
//! it, one closed—, and the window has it once the surface lets go.
//! A screenless session (`pleamar-wm headless`) whose scene focuses window 0 when it is told, and
//! as programs in it a window (`tests/overlay-keys-window.plm`) and an overlay
//! (`tests/overlay-keys.plm`), each counting the keys it hears.
//! Without a card to paint with, the session says so and the test passes without trying.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn keep_env(c: &mut Command) {
    c.env_clear();
    for keep in ["PATH", "LD_LIBRARY_PATH", "VK_ICD_FILENAMES", "VK_DRIVER_FILES", "LIBGL_ALWAYS_SOFTWARE", "WGPU_BACKEND", "WGPU_ADAPTER_NAME"] {
        if let Some(v) = std::env::var_os(keep) {
            c.env(keep, v);
        }
    }
}

/// The program's own socket folder, once its scene answers there.
fn scene_sockets(run: &Path, limit: Duration) -> Option<PathBuf> {
    let start = Instant::now();
    while start.elapsed() < limit {
        if let Ok(dirs) = std::fs::read_dir(run) {
            for d in dirs.flatten() {
                if d.path().join("overlay-keys.sock").exists() {
                    return Some(d.path());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    None
}

#[test]
fn an_overlay_that_holds_the_keyboard_keeps_it_when_a_window_is_focused_under_it() {
    let dir = std::env::temp_dir().join(format!("ok-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (home, run, bin) = (dir.join("home"), dir.join("run"), dir.join("bin"));
    for d in [home.join(".config"), home.join(".cache"), home.join(".local/share"), home.join(".local/state"), run.clone(), bin.clone()] {
        std::fs::create_dir_all(d).unwrap();
    }
    // pleamar-wm called `pleamar` is pleamar: the program the session starts.
    let pleamar = bin.join("pleamar");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_pleamar-wm"), &pleamar).unwrap();
    let scenes = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    std::fs::write(dir.join("autostart"), format!("{0} --scene {1}/overlay-keys-window.plm --no-hud\n{0} --scene {1}/overlay-keys.plm --no-hud\n", pleamar.display(), scenes.display())).unwrap();
    let log = dir.join("session.log");
    let fifo = run.join("hand");
    let mut c = Command::new(env!("CARGO_BIN_EXE_pleamar-wm"));
    keep_env(&mut c);
    c.env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("XDG_RUNTIME_DIR", &run)
        .env("PLEAMAR_SOCKETS", run.join("pleamar"))
        .env("PLEAMAR_NO_SKILL_REFRESH", "1")
        .env("PLEAMAR_WM_AUTOSTART", dir.join("autostart"))
        .env("PLEAMAR_HEADLESS_AT", "999999")
        .env("PLEAMAR_HEADLESS_PNG", dir.join("shot.png"))
        .env("PLEAMAR_HEADLESS_INPUT_FIFO", &fifo)
        .arg("headless")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/overlay-keys-desk.plm"))
        .args(["--seconds", "90"])
        .stdout(std::fs::File::create(&log).unwrap())
        // (The program's own lines —its surfaces, on which monitor— come on its stderr.)
        .stderr(std::fs::OpenOptions::new().append(true).open(&log).unwrap());
    let mut wm = c.spawn().expect("pleamar-wm runs");
    let result = std::panic::catch_unwind(|| {
        let Some(sockets) = scene_sockets(&run, Duration::from_secs(60)) else {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            assert!(text.contains("no graphics driver"), "the program's scene never answered: {text}");
            eprintln!("no card to paint with: not tried");
            return;
        };
        let say = |who: &str, what: &str| -> String {
            let out = Command::new(&pleamar).env("XDG_RUNTIME_DIR", &run).env("PLEAMAR_SOCKETS", &sockets).args(["--say", who, what]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        // Until the session and the program have painted (once each, whatever their surfaces).
        let start = Instant::now();
        while std::fs::read_to_string(&log).unwrap_or_default().matches("first frame").count() < 3 {
            assert!(start.elapsed() < Duration::from_secs(60), "the programs never painted: {}", std::fs::read_to_string(&log).unwrap_or_default());
            std::thread::sleep(Duration::from_millis(200));
        }
        std::thread::sleep(Duration::from_secs(2));
        let mut hand = std::fs::OpenOptions::new().write(true).open(&fifo).expect("the session's hand");
        let mut step = |s: &str, wait: u64| {
            writeln!(hand, "{s}").unwrap();
            hand.flush().unwrap();
            std::thread::sleep(Duration::from_millis(wait));
        };
        let count = |name: &str, want: &str| {
            let start = Instant::now();
            while say(name, "get heard") != want && start.elapsed() < Duration::from_secs(4) {
                std::thread::sleep(Duration::from_millis(100));
            }
            say(name, "get heard")
        };
        // The session's own scene answers in the folder it was given, or in the one of its display.
        let desk_at = [run.join("pleamar"), sockets.clone()].iter().flat_map(|d| [d.join("wm.sock"), d.join("overlay-keys-desk.sock")]).find(|f| f.exists());
        let desk_at = desk_at.unwrap_or_else(|| panic!("the session's scene has no socket: {:?} {:?}", std::fs::read_dir(run.join("pleamar")).map(|d| d.flatten().map(|f| f.path()).collect::<Vec<_>>()), std::fs::read_dir(&sockets).map(|d| d.flatten().map(|f| f.path()).collect::<Vec<_>>())));
        let focus_window = || {
            let out = Command::new(&pleamar).env("XDG_RUNTIME_DIR", &run).env("PLEAMAR_SOCKETS", desk_at.parent().unwrap()).args(["--say", desk_at.file_stem().unwrap().to_str().unwrap(), "emit focus_it"]).output().unwrap();
            assert!(out.status.success(), "the session's scene: {}", String::from_utf8_lossy(&out.stderr));
            std::thread::sleep(Duration::from_millis(500));
        };
        // The window has the keyboard, as any window.
        focus_window();
        step("key:F5:63", 300);
        let before = (count("overlay-keys-window", "1"), count("overlay-keys", "0"));
        // The overlay opens and takes all of it; then the window is focused under it.
        say("overlay-keys", "fact open true");
        std::thread::sleep(Duration::from_millis(1000));
        step("key:F5:63", 300);
        let opened = (count("overlay-keys-window", "1"), count("overlay-keys", "1"));
        focus_window();
        step("key:F5:63", 300);
        let under = (count("overlay-keys-window", "1"), count("overlay-keys", "2"));
        // It closes: the window's again.
        say("overlay-keys", "fact open false");
        std::thread::sleep(Duration::from_millis(1000));
        step("key:F5:63", 300);
        let closed = (count("overlay-keys-window", "2"), count("overlay-keys", "2"));
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        assert_eq!(before, pair("1", "0"), "the window alone (window, overlay)");
        assert_eq!(opened, pair("1", "1"), "the overlay opened (window, overlay)");
        assert_eq!(under, pair("1", "2"), "the window focused under the overlay (window, overlay)");
        assert_eq!(closed, pair("2", "2"), "the overlay closed (window, overlay)");
    });
    let _ = wm.kill();
    let _ = wm.wait();
    // The program it started, by its socket's folder (only ours).
    let _ = Command::new("pkill").arg("-f").arg(format!("{} --scene", dir.join("bin").display())).status();
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}
