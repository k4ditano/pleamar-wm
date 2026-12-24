//! pleamar-wm's own session: no compositor underneath. It is started from a
//! TTY of its own (`pleamar-wm session scene.plm`), takes the monitors and the
//! input through the seat (libseat: logind or seatd, no root), and paints each
//! monitor straight into buffers of the card that go to the screen with a page
//! flip. Programs connect to the compositor inside the scene as before.
//!
//! Ctrl+Alt+Backspace leaves at once; Ctrl+Alt+F1…F12 go to another TTY and
//! back. Everything it does is said on its output: run it with that going to
//! a file, so that if the screen stays black there is something to read.

use pleamar::scene::{Cursor, Mods, Screens, Surface, ToRender};
use pleamar::wgpu;
use crate::config;
use crate::cursor_theme::{self, Playing, Theme};
use crate::layers::{self, Gesture, MonitorInfo, ToLayers};
use crate::route::Route;
use crate::screen::{self, Hit, LayerFrames, LayerWindow, Output, Screen};
use pleamar::{NewSheet, Target, View};
use smithay::backend::drm::DrmDeviceFd;
use smithay::backend::input::{
    AbsolutePositionEvent, Axis, AxisSource, ButtonState, GestureBeginEvent, GestureEndEvent, GesturePinchUpdateEvent, GestureSwipeUpdateEvent, InputEvent, KeyState, KeyboardKeyEvent, PointerAxisEvent,
    PointerButtonEvent, PointerMotionEvent,
};
use smithay::backend::libinput::{LibinputInputBackend, LibinputSessionInterface};
use smithay::backend::session::libseat::LibSeatSession;
use smithay::backend::session::{Event as SessionEvent, Session as _};
use smithay::backend::udev::{all_gpus, primary_gpu, UdevBackend, UdevEvent};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{EventLoop, Interest, Mode as LoopMode, PostAction};
use smithay::reexports::drm::control::{connector, crtc, framebuffer, Device as ControlDevice, Event as DrmEvent, FbCmd2Flags, Mode, ModeTypeFlags, PageFlipFlags};
use smithay::reexports::gbm;
use smithay::reexports::input::Libinput;
use smithay::reexports::rustix::fs::OFlags;
use smithay::utils::DeviceFd;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use xkbcommon::xkb;

/// The platform that drives the monitors itself.
pub struct Session;

impl pleamar::Platform for Session {
    fn run(self: Box<Self>, surfaces: Vec<Surface>, _extra_height: u32, _instance: wgpu::Instance, to_render: Sender<ToRender>) {
        keep_ahead();
        if let Err(e) = run(surfaces, to_render.clone()) {
            eprintln!("session · {e}");
            let _ = to_render.send(ToRender::Quit);
            std::thread::sleep(Duration::from_millis(300));
            std::process::exit(1);
        }
        // Done: pleamar stops the render and leaves (see `provide_before_quit`).
    }
}

/// Which of a monitor's buffers is on screen and which is on its way.
#[derive(Default)]
struct Flips {
    on_screen: Option<usize>,
    pending: Option<usize>,
    /// Direct scanout: a program's buffer (by its number) on its way to the
    /// screen instead of one of ours.
    direct_pending: Option<u64>,
    /// Whether the monitor has been given its mode with a first frame.
    set: bool,
}

struct Monitor {
    name: String,
    /// What drives it on the card; none on the phone's monitor, which has no
    /// screen (see phone.rs).
    crtc: Option<crtc::Handle>,
    connector: Option<connector::Handle>,
    /// Lit, or dark (idle, or a program turned it off).
    on: bool,
    /// Its size upright, as it is seen: a monitor on its side is taller than wide.
    size: (u32, u32),
    /// Quarter turns it stands at (`transform`): its cursor is turned with it.
    turn: u8,
    /// Where it is on the desktop: its top left corner, in units.
    x: i32,
    y: i32,
    /// How many pixels a unit is on it (1, 1.25, 1.5, 2): from the configuration.
    scale: f64,
    /// What is shown on it: its surfaces, put together.
    screen: Screen,
    flips: Arc<Mutex<Flips>>,
    mhz: i32,
    /// How many steps its colour ramps have on the card (0: none to set), and
    /// whether a program's are on it now rather than its own.
    gamma: u32,
    tinted: bool,
    /// Its controller's colour table as a property (`GAMMA_LUT`), where it has
    /// one: set as a table on the card rather than through the old gamma call,
    /// which NVIDIA's driver does not offer (pleamar-wm #37). And the table
    /// set now, to be let go of when another replaces it (0: none).
    lut: Option<smithay::reexports::drm::control::property::Handle>,
    lut_blob: u32,
    /// The mode it is driven at; none on the phone's. And the ones its
    /// connector offers, and its size in mm, as the card says.
    mode: Option<Mode>,
    modes: Vec<Mode>,
    mm: (u32, u32),
}

/// A monitor's buffers on the card: three, what each frame is put together
/// in and shown with a page flip.
struct DrmOutput {
    drm: DrmDeviceFd,
    gbm: Arc<Mutex<gbm::Device<DrmDeviceFd>>>,
    connector: connector::Handle,
    crtc: crtc::Handle,
    mode: Mode,
    size: (u32, u32),
    name: String,
    buffers: Vec<Buffer>,
    refused: Refused,
    flips: Arc<Mutex<Flips>>,
    /// Direct scanout (only with it on): its primary plane, whether the card
    /// takes atomic commits (to test a buffer before flipping to it), and the
    /// programs' buffers made framebuffers so far, the last used last.
    plane: Option<smithay::reexports::drm::control::plane::Handle>,
    atomic: bool,
    direct: Vec<(u64, smithay::backend::drm::gbm::GbmFramebuffer)>,
}

struct Buffer {
    drm: DrmDeviceFd,
    _bo: gbm::BufferObject<()>,
    fb: framebuffer::Handle,
    texture: wgpu::Texture,
}

/// The handle is only a number: the card keeps the framebuffer, and its memory,
/// until told. NVIDIA's has room for about a hundred, and refuses any more.
impl Drop for Buffer {
    fn drop(&mut self) {
        let _ = self.drm.destroy_framebuffer(self.fb);
    }
}

/// Buffers the card refused are asked for again, but not at every frame.
#[derive(Default)]
struct Refused(Option<Instant>);

impl Refused {
    const WAIT: Duration = Duration::from_secs(1);

    fn wait(&self, now: Instant) -> bool {
        self.0.is_some_and(|at| now.saturating_duration_since(at) < Self::WAIT)
    }

    /// Refused now. Whether it is the first time in a row, the one to say.
    fn again(&mut self, now: Instant) -> bool {
        self.0.replace(now).is_none()
    }
}

impl Monitor {
    /// Its size in units of the desktop.
    fn units(&self) -> (i32, i32) {
        ((self.size.0 as f64 / self.scale).round() as i32, (self.size.1 as f64 / self.scale).round() as i32)
    }
}

impl DrmOutput {
    fn make_buffers(&mut self, device: &wgpu::Device, modifiers: &[u64]) -> Result<(), String> {
        let (w, h) = self.size;
        let wanted: Vec<u64> = if modifiers.is_empty() { vec![0] } else { modifiers.to_vec() };
        // On OpenGL (a card whose Vulkan driver names no layouts, see
        // pleamar's `Gpu::new`), the buffers are laid out as the driver likes,
        // without naming it, and EGL takes them the same way.
        // SAFETY: only asking which side the device runs on.
        let gl = unsafe { device.as_hal::<wgpu::hal::api::Gles>() }.is_some();
        // Kept only if the card takes all three.
        let mut buffers = Vec::with_capacity(3);
        for _ in 0..3 {
            let uses = gbm::BufferObjectFlags::SCANOUT | gbm::BufferObjectFlags::RENDERING;
            let made = if gl {
                self.gbm.lock().unwrap().create_buffer_object::<()>(w, h, gbm::Format::Xrgb8888, uses)
            } else {
                self.gbm.lock().unwrap().create_buffer_object_with_modifiers2::<()>(w, h, gbm::Format::Xrgb8888, wanted.iter().map(|m| gbm::Modifier::from(*m)), uses)
            };
            let bo = made.map_err(|e| format!("the card did not make a buffer of {w}×{h}: {e}"))?;
            let fd = bo.fd_for_plane(0).map_err(|e| format!("no handle for the buffer: {e}"))?;
            let modifier: u64 = bo.modifier().into();
            let texture = pleamar::gpu::Gpu::import_dmabuf(
                device,
                fd,
                (w, h),
                modifier,
                bo.stride_for_plane(0),
                bo.offset(0),
                wgpu::TextureUses::COLOR_TARGET,
                wgpu::TextureUsages::RENDER_ATTACHMENT,
                wgpu::TextureUses::UNINITIALIZED,
            )?;
            let flags = if bo.modifier() == gbm::Modifier::Invalid { FbCmd2Flags::empty() } else { FbCmd2Flags::MODIFIERS };
            let fb = self.drm.add_planar_framebuffer(&bo, flags).map_err(|e| format!("the monitor does not take the buffer: {e}"))?;
            buffers.push(Buffer { drm: self.drm.clone(), _bo: bo, fb, texture });
        }
        self.buffers = buffers;
        if gl {
            println!("session · {}: {w}×{h} at {} Hz, three buffers of the card, laid out as its driver likes (OpenGL)", self.name, self.mode.vrefresh());
        } else {
            println!("session · {}: {w}×{h} at {} Hz, three buffers of the card (modifier {:#x})", self.name, self.mode.vrefresh(), wanted[0]);
        }
        Ok(())
    }
}

impl DrmOutput {
    /// That program's buffer as a framebuffer of the card: made once, and kept
    /// while it is used (the last few; never one on screen or on its way).
    fn direct_fb(&mut self, number: u64, d: &smithay::backend::allocator::dmabuf::Dmabuf) -> Result<smithay::reexports::drm::control::framebuffer::Handle, String> {
        if let Some(k) = self.direct.iter().position(|(n, _)| *n == number) {
            let kept = self.direct.remove(k);
            let fb = *kept.1.as_ref();
            self.direct.push(kept);
            return Ok(fb);
        }
        // `true`: a buffer with alpha said to be opaque is read as its twin without (XR24 for AR24).
        let fb = smithay::backend::drm::gbm::framebuffer_from_dmabuf(&self.drm, &*self.gbm.lock().unwrap(), d, true, true).map_err(|e| format!("it cannot be made a framebuffer: {e}"))?;
        let handle = *fb.as_ref();
        self.direct.push((number, fb));
        // The oldest go, but not what may still be read.
        let read = crate::scanout::LENDING.lock().unwrap().on_screen(&self.name);
        let pending = self.flips.lock().unwrap().direct_pending;
        while self.direct.len() > 6 {
            let Some(k) = self.direct.iter().position(|(n, _)| Some(*n) != read && Some(*n) != pending && *n != number) else { break };
            self.direct.remove(k);
        }
        Ok(handle)
    }
}

impl Output for DrmOutput {
    fn plane_formats(&mut self) -> Vec<(u32, u64)> {
        use smithay::reexports::drm::ClientCapability;
        use smithay::reexports::drm::Device as _;
        // Only with direct scanout on: without it, the card is asked nothing new.
        if self.drm.set_client_capability(ClientCapability::UniversalPlanes, true).is_err() {
            return Vec::new();
        }
        self.atomic = self.drm.set_client_capability(ClientCapability::Atomic, true).is_ok();
        let Ok(res) = self.drm.resource_handles() else { return Vec::new() };
        let Ok(planes) = self.drm.plane_handles() else { return Vec::new() };
        let primary = planes.into_iter().find(|p| {
            let Ok(info) = self.drm.get_plane(*p) else { return false };
            res.filter_crtcs(info.possible_crtcs()).contains(&self.crtc) && property(&self.drm, *p, "type").map(|(_, v)| v) == Some(1)
        });
        let Some(plane) = primary else { return Vec::new() };
        self.plane = Some(plane);
        let blob = property(&self.drm, plane, "IN_FORMATS").and_then(|(_, id)| self.drm.get_property_blob(id).ok());
        match blob {
            Some(b) => crate::scanout::in_formats(&b),
            // An old driver says only formats: each in the linear layout.
            None => self.drm.get_plane(plane).map(|i| i.formats().iter().map(|f| (*f, 0)).collect()).unwrap_or_default(),
        }
    }

    fn test_direct(&mut self, number: u64, d: &smithay::backend::allocator::dmabuf::Dmabuf, _format: u32) -> Result<(), String> {
        use smithay::reexports::drm::control::{atomic::AtomicModeReq, property::Value, AtomicCommitFlags};
        let fb = self.direct_fb(number, d)?;
        let Some(plane) = self.plane else { return Err("its primary plane was not found".to_owned()) };
        if !self.atomic {
            // Without atomic commits nothing can be tried: the flip itself will say (and a refused one changes nothing on screen).
            return Ok(());
        }
        let (w, h) = self.size;
        let mut req = AtomicModeReq::new();
        let mut set = |name: &str, v: Value<'static>| -> Result<(), String> {
            let (h, _) = property(&self.drm, plane, name).ok_or_else(|| format!("its plane has no {name}"))?;
            req.add_property(plane, h, v);
            Ok(())
        };
        set("FB_ID", Value::Framebuffer(Some(fb)))?;
        set("CRTC_ID", Value::CRTC(Some(self.crtc)))?;
        set("SRC_X", Value::UnsignedRange(0))?;
        set("SRC_Y", Value::UnsignedRange(0))?;
        set("SRC_W", Value::UnsignedRange((w as u64) << 16))?;
        set("SRC_H", Value::UnsignedRange((h as u64) << 16))?;
        set("CRTC_X", Value::SignedRange(0))?;
        set("CRTC_Y", Value::SignedRange(0))?;
        set("CRTC_W", Value::UnsignedRange(w as u64))?;
        set("CRTC_H", Value::UnsignedRange(h as u64))?;
        self.drm.atomic_commit(AtomicCommitFlags::TEST_ONLY, req).map_err(|e| format!("{e}"))
    }

    fn show_direct(&mut self, number: u64, d: &smithay::backend::allocator::dmabuf::Dmabuf, _format: u32) -> Result<bool, String> {
        {
            let f = self.flips.lock().unwrap();
            if !f.set || f.pending.is_some() || f.direct_pending.is_some() {
                return Ok(false);
            }
        }
        let fb = self.direct_fb(number, d)?;
        // The program's frame is ready: its acquire point was waited for before it reached the render.
        self.drm.page_flip(self.crtc, fb, PageFlipFlags::EVENT, None).map_err(|e| format!("{e}"))?;
        self.flips.lock().unwrap().direct_pending = Some(number);
        crate::scanout::LENDING.lock().unwrap().flipping(&self.name, Some(number));
        Ok(true)
    }

    fn buffer(&mut self, device: &wgpu::Device, modifiers: &[u64]) -> Option<(usize, wgpu::Texture)> {
        if self.buffers.is_empty() {
            let now = Instant::now();
            if self.refused.wait(now) {
                return None;
            }
            if let Err(e) = self.make_buffers(device, modifiers) {
                if self.refused.again(now) {
                    eprintln!("session · {}: {e}; asked again every second", self.name);
                }
                return None;
            }
            self.refused = Refused::default();
        }
        let f = self.flips.lock().unwrap();
        (0..self.buffers.len()).find(|k| f.on_screen != Some(*k) && f.pending != Some(*k)).map(|k| (k, self.buffers[k].texture.clone()))
    }

    fn show(&mut self, which: usize, done: pleamar::Sent, device: &wgpu::Device, _: &wgpu::Queue, anew: bool) -> bool {
        // The monitor shows what is in the buffer when it flips: it has to be put together by then.
        done.wait(device, Duration::from_millis(100));
        let mut f = self.flips.lock().unwrap();
        if anew {
            *f = Flips::default();
        }
        let fb = self.buffers[which].fb;
        if !f.set {
            // Before the mode is set, but not with it: each property written
            // is a commit of its own (see `set_sdr`), and only one that
            // differs is written. One the driver refused gets one more go
            // once the connector has its CRTC and mode.
            let mut sdr = set_sdr(&self.drm, self.connector, &self.name);
            match self.drm.set_crtc(self.crtc, Some(fb), (0, 0), &[self.connector], Some(self.mode)) {
                Ok(()) => {
                    f.set = true;
                    f.on_screen = Some(which);
                    if sdr.is_err() {
                        sdr = set_sdr(&self.drm, self.connector, &self.name);
                    }
                    // Written either way when it is said: a CRTC keeps
                    // VRR_ENABLED from whoever drove it last.
                    if let Some(on) = vrr_at_first_frame(asked(&ASKED_VRR, &self.name), config::get().monitor(&self.name).map(|r| r.vrr)) {
                        let _ = set_vrr(&self.drm, self.connector, self.crtc, &self.name, on);
                    }
                }
                Err(e) => eprintln!("session · {}: the monitor did not take its first frame: {e}", self.name),
            }
            if let Err(e) = sdr {
                eprintln!("session · {}: {e}: the colours may be off", self.name);
            }
            false
        } else {
            match self.drm.page_flip(self.crtc, fb, PageFlipFlags::EVENT, None) {
                Ok(()) => {
                    f.pending = Some(which);
                    // What a program's buffer on screen is replaced with (direct scanout).
                    if crate::scanout::asked() {
                        crate::scanout::LENDING.lock().unwrap().flipping(&self.name, None);
                    }
                    true
                }
                Err(e) => {
                    eprintln!("session · {}: a frame did not go to the screen: {e}", self.name);
                    false
                }
            }
        }
    }
}

/// Everything the loop holds.
struct State {
    /// Where the cursor plane goes, moved by a thread of its own.
    mover: CursorMover,
    session: LibSeatSession,
    drm: DrmDeviceFd,
    monitors: Vec<Monitor>,
    libinput: Libinput,
    /// The keyboards plugged in, to light their Caps Lock, Num Lock and Scroll
    /// Lock as the keys are locked (#43); and what they were last told.
    keyboards: Vec<smithay::reexports::input::Device>,
    leds: smithay::reexports::input::Led,
    to_render: Sender<ToRender>,
    keymap: xkb::State,
    pointer: (f64, f64),
    /// Each picture of the theme read so far (a shape, or a transition between
    /// two), for each way a monitor stands (quarter turns) and each size the
    /// monitors' scales ask for: its frames on the card, each with its tip,
    /// both turned, and how long it shows; and what reading more needs.
    cursors: Vec<(String, u8, u32, Vec<CursorFrame>)>,
    cursor_theme: Theme,
    cursor_sizes: Vec<u32>,
    cursor_gbm: Option<Arc<Mutex<gbm::Device<DrmDeviceFd>>>>,
    /// The shape asked for, what is on screen on the way to it, and what was
    /// asked for while a transition played.
    shown: Option<Cursor>,
    playing: Option<Playing>,
    queued: Option<Cursor>,
    /// The frame on screen, how far into it the time is (ms), and the timer
    /// that turns it.
    frame: usize,
    frame_carry: f64,
    frame_timer: Option<smithay::reexports::calloop::RegistrationToken>,
    /// The picture on the plane, and when each of the theme's was last used
    /// (a count), so the least used of those beyond the usual shapes go.
    on_plane: Option<String>,
    cursor_used: std::collections::HashMap<String, u64>,
    cursor_clock: u64,
    /// A program under the pointer asked for none: off every monitor.
    hidden: bool,
    /// Or one it draws itself: on the card, with its tip, and as a picture.
    custom: Option<(gbm::BufferObject<()>, (i32, i32), std::sync::Arc<(Vec<u8>, (i32, i32))>)>,
    /// What the scene asks for, and what a program's surface under the pointer does.
    scene_cursor: Cursor,
    program_cursor: Cursor,
    scroll: f64,
    scroll_sideways: f64,
    /// A swipe on the touchpad under way: how many fingers, and how far they went;
    /// a pinch: how many, and how much bigger or smaller.
    swipe: Option<(u32, f64, f64)>,
    pinch: Option<(u32, f64)>,
    /// Whether that pinch is the program's under the pointer (two fingers).
    pinch_to_program: bool,
    last_touch: std::time::Instant,
    /// The last input, and whether the monitors went dark for lack of it.
    last_input: std::time::Instant,
    dark_for_idle: bool,
    /// Where the pointer and the keys go: the scene or a program's surface.
    route: Route,
    /// Each shape's picture as it is on the card, unturned, with its tip: for
    /// whoever puts the pointer into a picture (sharing the screen).
    cursor_pictures: Vec<(String, u32, Vec<std::sync::Arc<(Vec<u8>, (i32, i32))>>)>,
    /// The loop's handle: to start the timer of a key binding that repeats.
    handle: smithay::reexports::calloop::LoopHandle<'static, State>,
    /// What is needed to put monitors up when they are plugged in: the card's
    /// buffers, the scene's surfaces, and the sheets given to the render.
    gbm: Arc<Mutex<gbm::Device<DrmDeviceFd>>>,
    surfaces: Vec<Surface>,
    cursor_kind: Arc<Mutex<Cursor>>,
    sheets: Vec<u32>,
    next_sheet: u32,
    quit: bool,
    /// The mouse of this desk moved while the session was on the phone: how
    /// far in one go, to tell a hand on it from a table being bumped.
    desk_moved: f64,
    desk_moved_at: std::time::Instant,
}

fn run(surfaces: Vec<Surface>, to_render: Sender<ToRender>) -> Result<(), String> {
    let (mut session, notifier) = LibSeatSession::new().map_err(|e| format!("there is no seat to take ({e:?}): start it from a TTY of its own, logged in there"))?;
    let seat = session.seat();
    println!("session · seat {seat}");
    let card = primary_gpu(&seat)
        .ok()
        .flatten()
        .or_else(|| all_gpus(&seat).ok()?.into_iter().next())
        .ok_or("there is no graphics card")?;
    let fd = session.open(&card, OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK).map_err(|e| format!("{} could not be opened: {e:?}", card.display()))?;
    let drm = DrmDeviceFd::new(DeviceFd::from(fd));
    println!("session · card {}", card.display());
    let gbm = Arc::new(Mutex::new(gbm::Device::new(drm.clone()).map_err(|e| format!("no buffers on the card (gbm): {e}"))?));

    // The monitors that are connected, each with its preferred mode and a
    // controller of its own, left to right as `PLEAMAR_MONITORS` says.
    let mut monitors: Vec<Monitor> = Vec::new();
    for (name, conn, mode, crtcs) in connected(&drm) {
        let used: Vec<crtc::Handle> = monitors.iter().filter_map(|m| m.crtc).collect();
        let Some(crtc) = crtcs.into_iter().find(|c| !used.contains(c)) else { continue };
        monitors.push(make_monitor(&drm, &gbm, name, conn, mode, crtc));
    }
    if monitors.is_empty() {
        return Err("no monitor is connected".into());
    }
    place_monitors(&mut monitors);

    // The scene's surfaces on the monitors.
    let cursor_kind = Arc::new(Mutex::new(Cursor::Normal));
    let mut next_sheet = 1000;
    let sheets = give_sheets(&monitors, &surfaces, &to_render, &cursor_kind, &mut next_sheet);
    // A surface that changes level or edge while running (Marea's).
    {
        // The monitors as they are when it is asked, not as they were at the
        // start: one plugged in later, or put up again at another mode, is another screen.
        pleamar::provide_layer_hooks(pleamar::LayerHooks {
            relayer: Box::new(move |which, level| {
                for sc in &layers::screens() {
                    let mut st = sc.0.lock().unwrap();
                    let mut any = false;
                    for l in st.layers.iter_mut().filter(|l| l.surface == which) {
                        l.level = level;
                        any = true;
                    }
                    if any {
                        st.dirty = true;
                        st.changed_all = true;
                        sc.1.notify_all();
                    }
                }
            }),
            reanchor: Box::new(move |which, anchor| {
                for sc in &layers::screens() {
                    let mut st = sc.0.lock().unwrap();
                    let size = st.size;
                    let mut any = false;
                    for l in st.layers.iter_mut().filter(|l| l.surface == which && !l.main) {
                        l.anchor = anchor;
                        l.rect = screen::placed(l.units, anchor, l.margin, size, l.scale).1;
                        any = true;
                    }
                    if any {
                        st.dirty = true;
                        st.changed_all = true;
                        sc.1.notify_all();
                    }
                }
            }),
        });
    }

    // The keyboard as the system has it set up, for the scene and for its windows.
    let keymap = keymap()?;
    pleamar::set_host_keymap(keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1));
    let keymap = xkb::State::new(&keymap);
    let _ = to_render.send(ToRender::KeyboardFocus(true));
    // How keys repeat, for the scene's fields (the programs are told by the compositor).
    let (rate, delay) = config::get().repeat();
    let _ = to_render.send(ToRender::KeyRepeat(Some((delay, (1000 / rate).max(1)))));

    let mut libinput = Libinput::new_with_udev(LibinputSessionInterface::from(session.clone()));
    libinput.udev_assign_seat(&seat).map_err(|()| "the input devices could not be taken")?;
    let input = LibinputInputBackend::new(libinput.clone());

    let mut event_loop: EventLoop<State> = EventLoop::try_new().map_err(|e| e.to_string())?;
    let h = event_loop.handle();
    h.insert_source(input, |event, _, state: &mut State| state.input(event)).map_err(|e| e.to_string())?;
    // A monitor plugged in or out: the card's device changes.
    match UdevBackend::new(&seat) {
        Ok(udev) => {
            h.insert_source(udev, |event, _, state: &mut State| {
                if let UdevEvent::Changed { .. } = event {
                    state.rescan();
                }
            })
            .map_err(|e| e.to_string())?;
        }
        Err(e) => eprintln!("session · monitors plugged in later will not be seen ({e})"),
    }
    h.insert_source(notifier, |event, _, state: &mut State| state.session_event(event)).map_err(|e| e.to_string())?;
    h.insert_source(Generic::new(drm.clone(), Interest::READ, LoopMode::Level), |_, _, state: &mut State| {
        state.flipped();
        Ok(PostAction::Continue)
    })
    .map_err(|e| e.to_string())?;

    let first = monitors.first().map_or((0.0, 0.0), |m| (m.x as f64 + m.units().0 as f64 / 2.0, m.y as f64 + m.units().1 as f64 / 2.0));
    layers::set_card(drm.clone());
    layers::register(monitors.iter().map(|m| (monitor_info(m), m.screen.clone())).collect());
    let mover = CursorMover::new(drm.clone());
    let mut state = State { mover, session, drm, monitors, libinput, keyboards: Vec::new(), leds: smithay::reexports::input::Led::empty(), to_render: to_render.clone(), keymap, pointer: first, cursors: Vec::new(), cursor_theme: Theme::load(), cursor_sizes: Vec::new(), cursor_gbm: None, shown: None, playing: None, queued: None, frame: 0, frame_carry: 0.0, frame_timer: None, on_plane: None, cursor_used: Default::default(), cursor_clock: 0, hidden: false, custom: None, scene_cursor: Cursor::Normal, program_cursor: Cursor::Normal, scroll: 0.0, scroll_sideways: 0.0, swipe: None, pinch: None, pinch_to_program: false, last_touch: std::time::Instant::now(), last_input: std::time::Instant::now(), dark_for_idle: false, route: Route::new(to_render), cursor_pictures: Vec::new(), handle: event_loop.handle(), gbm: gbm.clone(), surfaces, cursor_kind, sheets, next_sheet, quit: false, desk_moved: 0.0, desk_moved_at: std::time::Instant::now() };
    state.make_cursors(&gbm);
    // The cursor the scene and the programs ask for, whenever it changes.
    let (cursor_tx, cursor_rx) = smithay::reexports::calloop::channel::channel::<(bool, Cursor)>();
    layers::set_cursor_sink(cursor_tx);
    event_loop
        .handle()
        .insert_source(cursor_rx, |event, _, state: &mut State| {
            if let smithay::reexports::calloop::channel::Event::Msg((from_program, c)) = event {
                if from_program {
                    state.program_cursor = c;
                } else {
                    state.scene_cursor = c;
                }
                state.show_cursor();
            }
        })
        .map_err(|e| e.to_string())?;
    // And none at all, as a program under the pointer asks.
    let (hidden_tx, hidden_rx) = smithay::reexports::calloop::channel::channel::<bool>();
    layers::set_cursor_hidden_sink(hidden_tx);
    event_loop
        .handle()
        .insert_source(hidden_rx, |event, _, state: &mut State| {
            if let smithay::reexports::calloop::channel::Event::Msg(hidden) = event {
                state.hidden = hidden;
                // Shown again as it was: its shape and its picture are told anew.
                state.shown = None;
                state.show_cursor();
            }
        })
        .map_err(|e| e.to_string())?;
    // And one a program draws itself, each time it draws it.
    let (custom_tx, custom_rx) = smithay::reexports::calloop::channel::channel::<Option<layers::CursorPicture>>();
    layers::set_custom_cursor_sink(custom_tx);
    let gbm_custom = gbm.clone();
    event_loop
        .handle()
        .insert_source(custom_rx, move |event, _, state: &mut State| {
            if let smithay::reexports::calloop::channel::Event::Msg(picture) = event {
                state.custom = picture.and_then(|p| custom_cursor(&gbm_custom, &p));
                state.shown = None;
                state.show_cursor();
            }
        })
        .map_err(|e| e.to_string())?;
    // Monitors on and off as a program asks (hypridle, wlopm).
    let (power_tx, power_rx) = smithay::reexports::calloop::channel::channel::<(Option<usize>, bool)>();
    layers::set_power_sink(power_tx);
    event_loop
        .handle()
        .insert_source(power_rx, |event, _, state: &mut State| {
            if let smithay::reexports::calloop::channel::Event::Msg((which, on)) = event {
                state.power(which, on);
            }
        })
        .map_err(|e| e.to_string())?;
    // Colour ramps as a program asks (wlsunset, gammastep).
    let (gamma_tx, gamma_rx) = smithay::reexports::calloop::channel::channel::<(usize, Option<Vec<u16>>)>();
    layers::set_gamma_sink(gamma_tx);
    event_loop
        .handle()
        .insert_source(gamma_rx, |event, _, state: &mut State| {
            if let smithay::reexports::calloop::channel::Event::Msg((which, ramps)) = event {
                state.gamma(which, ramps);
            }
        })
        .map_err(|e| e.to_string())?;
    // The phone's monitor, as `pleamar-wm remote` asks (docs/phone.md).
    let (phone_tx, phone_rx) = smithay::reexports::calloop::channel::channel::<Option<layers::PhoneWish>>();
    layers::set_phone_sink(Box::new(move |wish| phone_tx.send(wish).is_ok()));
    event_loop
        .handle()
        .insert_source(phone_rx, |event, _, state: &mut State| {
            if let smithay::reexports::calloop::channel::Event::Msg(wish) = event {
                state.phone(wish);
            }
        })
        .map_err(|e| e.to_string())?;
    // A monitor changed while it runs, as `pleamar-wm output` asks (output.rs).
    let (output_tx, output_rx) = smithay::reexports::calloop::channel::channel::<crate::output::Asked>();
    crate::output::set_sink(Box::new(move |asked| output_tx.send(asked).is_ok()));
    event_loop
        .handle()
        .insert_source(output_rx, |event, _, state: &mut State| {
            if let smithay::reexports::calloop::channel::Event::Msg((wishes, only_check, answer)) = event {
                let _ = answer.send(state.apply_outputs(&wishes, only_check));
            }
        })
        .map_err(|e| e.to_string())?;
    // A phone's fingers on its glass (`pleamar-wm remote`): what is under the
    // pointer moves with them, as with a touchpad's here.
    let (fingers_tx, fingers_rx) = smithay::reexports::calloop::channel::channel::<layers::Fingers>();
    layers::set_fingers_sink(Box::new(move |f| fingers_tx.send(f).is_ok()));
    event_loop
        .handle()
        .insert_source(fingers_rx, |event, _, state: &mut State| {
            if let smithay::reexports::calloop::channel::Event::Msg(f) = event {
                state.last_input = std::time::Instant::now();
                person_seen();
                state.route.fingers(f);
            }
        })
        .map_err(|e| e.to_string())?;
    // A program's virtual pointer (wlr-virtual-pointer: wlrctl, ydotool, wayvnc): what it says goes
    // where a mouse's would.
    let (virtual_tx, virtual_rx) = smithay::reexports::calloop::channel::channel::<layers::VirtualPointer>();
    layers::set_virtual_pointer_sink(Box::new(move |e| virtual_tx.send(e).is_ok()));
    event_loop
        .handle()
        .insert_source(virtual_rx, |event, _, state: &mut State| {
            if let smithay::reexports::calloop::channel::Event::Msg(e) = event {
                state.virtual_pointer(e);
            }
        })
        .map_err(|e| e.to_string())?;
    // Idleness, looked at once a second.
    event_loop
        .handle()
        .insert_source(smithay::reexports::calloop::timer::Timer::from_duration(Duration::from_secs(1)), |_, _, state: &mut State| {
            state.idle_check();
            smithay::reexports::calloop::timer::TimeoutAction::ToDuration(Duration::from_secs(1))
        })
        .map_err(|e| e.to_string())?;
    layers::set_powered(state.monitors.iter().map(|_| true).collect());
    state.move_pointer(0.0, 0.0);
    println!("session · running: Ctrl+Alt+Backspace leaves");
    while !state.quit {
        event_loop.dispatch(Some(Duration::from_millis(500)), &mut state).map_err(|e| e.to_string())?;
    }
    println!("session · leaving");
    Ok(())
}

/// The monitors connected to the card now and not turned off in the
/// configuration: their name (`DP-3`), connector, the mode asked for (or the
/// one they prefer) and the controllers that can drive them.
fn connected(drm: &DrmDeviceFd) -> Vec<(String, connector::Handle, Mode, Vec<crtc::Handle>)> {
    let Ok(res) = drm.resource_handles() else { return Vec::new() };
    let mut out = Vec::new();
    for &conn in res.connectors() {
        let Ok(info) = drm.get_connector(conn, true) else { continue };
        if info.state() != connector::State::Connected {
            continue;
        }
        let name = format!("{}-{}", info.interface().as_str(), info.interface_id());
        let rule = config::get().monitor(&name);
        if rule.is_some_and(|r| r.off) {
            continue;
        }
        let wish = asked(&ASKED_MODE, &name).or_else(|| rule.map(|r| r.mode));
        let Some(mode) = choose_mode(info.modes(), wish.as_ref()) else { continue };
        let crtcs: Vec<crtc::Handle> = info.encoders().iter().filter_map(|e| drm.get_encoder(*e).ok()).flat_map(|e| res.filter_crtcs(e.possible_crtcs())).collect();
        out.push((name, conn, mode, crtcs));
    }
    out
}

/// Its refresh in mHz, exactly (`vrefresh` rounds 164.997 up to 165).
fn refresh_mhz(m: &Mode) -> i32 {
    let (h, v) = (m.hsync().2 as i64, m.vsync().2 as i64);
    if h == 0 || v == 0 {
        return m.vrefresh() as i32 * 1000;
    }
    (m.clock() as i64 * 1_000_000 / (h * v)) as i32
}

/// A blob on the card with these bytes (a colour table): its number. (The drm
/// crate makes them only from a type of a size known beforehand.)
fn card_blob(drm: &DrmDeviceFd, bytes: &[u8]) -> std::io::Result<u32> {
    use std::os::fd::{AsFd, AsRawFd};
    #[repr(C)]
    struct CreateBlob {
        data: u64,
        length: u32,
        blob_id: u32,
    }
    // _IOWR('d', 0xBD, struct drm_mode_create_blob)
    const DRM_IOCTL_MODE_CREATEPROPBLOB: u64 = 0xC010_64BD;
    let mut b = CreateBlob { data: bytes.as_ptr() as u64, length: bytes.len() as u32, blob_id: 0 };
    if unsafe { libc::ioctl(drm.as_fd().as_raw_fd(), DRM_IOCTL_MODE_CREATEPROPBLOB as _, &mut b) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(b.blob_id)
}

/// A property of a connector or a controller by its name: its handle and value.
fn property(drm: &DrmDeviceFd, object: impl smithay::reexports::drm::control::ResourceHandle, name: &str) -> Option<(smithay::reexports::drm::control::property::Handle, u64)> {
    let props = drm.get_properties(object).ok()?;
    let (handles, values) = props.as_props_and_values();
    handles.iter().zip(values).find_map(|(h, v)| drm.get_property(*h).ok().filter(|p| p.name().to_str() == Ok(name)).map(|_| (*h, *v)))
}

/// Variable refresh, if the monitor can: the screen waits for the frame
/// instead of the frame for the screen (a game that does not reach 165).
/// Turned on or off: what was done, or why not.
fn set_vrr(drm: &DrmDeviceFd, conn: connector::Handle, crtc: crtc::Handle, name: &str, on: bool) -> Result<String, String> {
    let word = if on { "on" } else { "off" };
    let enabled = property(drm, crtc, "VRR_ENABLED");
    let change = crate::output::vrr_change(name, property(drm, conn, "vrr_capable").map(|(_, v)| v), enabled.map(|(_, v)| v), on);
    let done = match (change, enabled) {
        (Err(why), _) => {
            println!("session · {why}");
            return Err(why);
        }
        (Ok(None), _) => format!("{name}: variable refresh {word}"),
        (Ok(Some(v)), Some((h, _))) => match drm.set_property(crtc, h, v) {
            Ok(()) => format!("{name}: variable refresh {word}"),
            Err(e) => {
                let why = format!("{name}: variable refresh could not be turned {word}: {e}");
                eprintln!("session · {why}");
                return Err(why);
            }
        },
        (Ok(Some(_)), None) => unreachable!("a value to write is only given where VRR_ENABLED is"),
    };
    println!("session · {done}");
    Ok(done)
}

/// What `pleamar-wm output` asked while the session runs, by monitor: it
/// outranks the monitor's line in session.conf until the session ends, and
/// holds for a monitor plugged in again.
static ASKED_VRR: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());
/// Where, and whether `pleamar-wm output` asked it (true) or it was kept
/// where it was when another one moved (false).
static ASKED_AT: Mutex<Vec<(String, ((i32, i32), bool))>> = Mutex::new(Vec::new());
/// Its mode, its scale and how far it is turned, as asked while the session
/// runs (`pleamar-wm output`, or a program through output management): they
/// outrank its monitor line the same way, and hold if it is plugged in again.
static ASKED_MODE: Mutex<Vec<(String, config::ModeWish)>> = Mutex::new(Vec::new());
static ASKED_SCALE: Mutex<Vec<(String, f64)>> = Mutex::new(Vec::new());
static ASKED_TURN: Mutex<Vec<(String, u8)>> = Mutex::new(Vec::new());

/// How firmly a monitor is held where it is, firmest first: when two would
/// cover the same part of the desktop, the looser one joins the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Pin {
    Asked,
    Configured,
    Kept,
}

/// Each monitor's place, from its size in units and where it is held, if
/// anywhere: held ones where they are held unless a firmer one is there
/// already; the rest left to right at the top, after the right edge of
/// the held ones.
fn place_row(items: &[((i32, i32), Option<((i32, i32), Pin)>)]) -> Vec<(i32, i32)> {
    let mut held: Vec<usize> = (0..items.len()).filter(|k| items[*k].1.is_some()).collect();
    held.sort_by_key(|k| items[*k].1.map(|(_, pin)| pin));
    let mut out: Vec<Option<(i32, i32)>> = vec![None; items.len()];
    let mut taken: Vec<[i32; 4]> = Vec::new();
    for k in held {
        let ((w, h), Some(((x, y), _))) = items[k] else { continue };
        let b = [x, y, w, h];
        if taken.iter().any(|t| crate::output::overlapping(&[("", *t), ("", b)]).is_some()) {
            continue;
        }
        taken.push(b);
        out[k] = Some((x, y));
    }
    let mut x = taken.iter().map(|t| t[0] + t[2]).max().unwrap_or(0);
    items
        .iter()
        .zip(out)
        .map(|(((w, _), _), at)| {
            at.unwrap_or_else(|| {
                x += w;
                (x - w, 0)
            })
        })
        .collect()
}

/// A place kept for a monitor only because another moved goes with it:
/// plugged in again, it joins the row. One asked for stays.
fn forget_kept(present: &[&str]) {
    ASKED_AT.lock().unwrap().retain(|(n, (_, asked))| *asked || present.contains(&n.as_str()));
}

fn asked<T: Copy>(list: &Mutex<Vec<(String, T)>>, name: &str) -> Option<T> {
    list.lock().unwrap().iter().find(|(n, _)| n == name).map(|(_, v)| *v)
}

fn ask<T>(list: &Mutex<Vec<(String, T)>>, name: &str, value: T) {
    let mut list = list.lock().unwrap();
    list.retain(|(n, _)| n != name);
    list.push((name.to_owned(), value));
}

/// Variable refresh turned now on a monitor that shows frames, or kept for
/// its first one. The lock is held until the wish is kept: `DrmOutput::show`
/// reads it under the same lock as it sets the mode, so a first frame that
/// lands in between cannot miss it.
fn vrr_now_or_when_lit(flips: &Mutex<Flips>, name: &str, on: bool, now: impl FnOnce() -> Result<String, String>) -> Result<String, String> {
    let f = flips.lock().unwrap();
    let done = if f.set { now()? } else { format!("{name}: variable refresh {} once it lights", if on { "on" } else { "off" }) };
    ask(&ASKED_VRR, name, on);
    Ok(done)
}

/// What variable refresh is set to at a monitor's first frame: what was
/// asked, or else its monitor line's (with no `vrr`, off); with neither,
/// the CRTC is left as it is.
fn vrr_at_first_frame(asked: Option<bool>, line: Option<bool>) -> Option<bool> {
    asked.or(line)
}

/// The monitor told the frames are what they are, SDR in sRGB: pleamar-wm
/// never says otherwise, but the connector keeps what the last DRM master
/// to drive it set (a session in wide colour or HDR, a game), and a TV told
/// BT.2020 shows these colours as if they were.
///
/// Each property is read first and written only if it differs, so a
/// connector already at SDR costs no commit. On an atomic driver each
/// legacy `set_property` is an atomic commit of its own, with modesets
/// allowed (`set_property_atomic` in the kernel's `drm_mode_object.c`); a
/// driver that treats the change as a modeset (i915, amdgpu) does one.
/// What the driver refused comes back as the error, for the caller to say.
fn set_sdr(drm: &DrmDeviceFd, conn: connector::Handle, name: &str) -> Result<(), String> {
    let mut refused = Vec::new();
    for prop in ["Colorspace", "HDR_OUTPUT_METADATA"] {
        let Some((h, now)) = property(drm, conn, prop) else { continue };
        let enums: Vec<(u64, String)> = match drm.get_property(h).map(|p| p.value_type()) {
            Ok(smithay::reexports::drm::control::property::ValueType::Enum(e)) => {
                let (_, list) = e.values();
                list.iter().map(|v| (v.value(), v.name().to_string_lossy().into_owned())).collect()
            }
            _ => Vec::new(),
        };
        let Some(sdr) = sdr_value(prop, now, &enums) else { continue };
        match drm.set_property(conn, h, sdr) {
            Ok(()) => println!("session · {name}: {prop} {now} → {sdr} (SDR)"),
            Err(e) => refused.push(format!("{prop} {now} → {sdr} refused by the driver ({e})")),
        }
    }
    if refused.is_empty() { Ok(()) } else { Err(refused.join("; ")) }
}

/// What a connector's property has to be for SDR, if it is not already:
/// `Colorspace` its `Default` (by name: its number is the driver's), and no
/// `HDR_OUTPUT_METADATA` blob at all, as KWin and wlroots leave it outside
/// HDR (Hyprland instead attaches an all-zero, EOTF 0 blob).
fn sdr_value(prop: &str, now: u64, enums: &[(u64, String)]) -> Option<u64> {
    let sdr = match prop {
        "Colorspace" => enums.iter().find(|(_, n)| n == "Default")?.0,
        "HDR_OUTPUT_METADATA" => 0,
        _ => return None,
    };
    (now != sdr).then_some(sdr)
}

/// The mode asked for, among the ones the monitor has: that size at the
/// refresh closest to the one asked (the most it has, if none is asked), or
/// its biggest at its most, or the one it prefers.
fn choose_mode(modes: &[Mode], wish: Option<&config::ModeWish>) -> Option<Mode> {
    let preferred = modes.iter().find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED)).or(modes.first()).copied();
    match wish {
        Some(config::ModeWish::Exact(w, h, hz)) => {
            let same = modes.iter().filter(|m| m.size() == (*w as u16, *h as u16));
            let best = if *hz > 0.0 { same.min_by_key(|m| (refresh_mhz(m) - (hz * 1000.0) as i32).abs()) } else { same.max_by_key(|m| refresh_mhz(m)) };
            if best.is_none() {
                eprintln!("session · there is no {w}×{h} mode: the preferred one instead");
            }
            best.copied().or(preferred)
        }
        Some(config::ModeWish::Highest) => modes.iter().max_by_key(|m| (m.size().0 as u32 * m.size().1 as u32, refresh_mhz(m))).copied(),
        _ => preferred,
    }
}

/// The mode a wish names exactly: that size, at the refresh closest to the
/// one asked (within a hertz; 0, the most that size has). Unlike
/// `choose_mode`, never another one: what is asked while the session runs
/// is done as asked or not at all.
fn mode_for(modes: &[Mode], wish: &config::ModeWish) -> Option<Mode> {
    match wish {
        config::ModeWish::Exact(w, h, hz) => {
            let same = modes.iter().filter(|m| m.size() == (*w as u16, *h as u16));
            if *hz > 0.0 {
                same.min_by_key(|m| (refresh_mhz(m) - (hz * 1000.0) as i32).abs()).filter(|m| (refresh_mhz(m) - (hz * 1000.0) as i32).abs() <= 1000).copied()
            } else {
                same.max_by_key(|m| refresh_mhz(m)).copied()
            }
        }
        other => choose_mode(modes, Some(other)),
    }
}

fn mode_words(w: &config::ModeWish) -> String {
    match w {
        config::ModeWish::Exact(w, h, hz) if *hz > 0.0 => format!("{w}x{h}@{hz}"),
        config::ModeWish::Exact(w, h, _) => format!("{w}x{h}"),
        config::ModeWish::Highest => "highest".to_owned(),
        config::ModeWish::Preferred => "preferred".to_owned(),
    }
}

/// A program's own cursor on the card: its pixels in the plane's 64 × 64
/// (what is beyond, cut), its tip inside it.
fn custom_cursor(gbm: &Arc<Mutex<gbm::Device<DrmDeviceFd>>>, p: &layers::CursorPicture) -> Option<(gbm::BufferObject<()>, (i32, i32), std::sync::Arc<(Vec<u8>, (i32, i32))>)> {
    let (px, hot) = cursor_theme::program_picture(p)?;
    let mut bo = gbm.lock().unwrap().create_buffer_object::<()>(64, 64, gbm::Format::Argb8888, gbm::BufferObjectFlags::CURSOR | gbm::BufferObjectFlags::WRITE).ok()?;
    bo.write(&px).ok()?;
    Some((bo, hot, std::sync::Arc::new((px, hot))))
}

/// The cursor's size a monitor asks for, at its scale.
fn cursor_size(m: &Monitor) -> u32 {
    cursor_theme::size_at(m.scale)
}

/// Where a point of a monitor seen upright (`size` its upright size) falls
/// on it as it really is, turned `turn` quarter turns: the same turn
/// `screen::Turned` gives what is put together.
fn turned_point(turn: u8, (x, y): (f64, f64), (w, h): (f64, f64)) -> (f64, f64) {
    match turn % 4 {
        1 => (y, w - x),
        2 => (w - x, h - y),
        3 => (h - y, x),
        _ => (x, y),
    }
}

/// A monitor put up: its buffers on the card and the one that puts it together.
fn make_monitor(drm: &DrmDeviceFd, gbm: &Arc<Mutex<gbm::Device<DrmDeviceFd>>>, name: String, conn: connector::Handle, mode: Mode, crtc: crtc::Handle) -> Monitor {
    let (w, h) = mode.size();
    println!("session · monitor {name}: {w}×{h} at {:.2} Hz", refresh_mhz(&mode) as f64 / 1000.0);
    let real = (w as u32, h as u32);
    let flips: Arc<Mutex<Flips>> = Default::default();
    let output = DrmOutput { drm: drm.clone(), gbm: gbm.clone(), connector: conn, crtc, mode, size: real, name: name.clone(), buffers: Vec::new(), refused: Refused::default(), flips: flips.clone(), plane: None, atomic: false, direct: Vec::new() };
    // Standing on its side: everything else sees it upright, taller than wide.
    let turn = asked(&ASKED_TURN, &name).unwrap_or_else(|| config::get().monitor(&name).map_or(0, |r| r.transform)) % 4;
    let (size, output): ((u32, u32), Box<dyn screen::Output>) = if turn == 0 {
        (real, Box::new(output))
    } else {
        println!("session · {name}: turned {}°", turn as u32 * 90);
        let t = screen::Turned::new(Box::new(output), turn, real);
        (if turn % 2 == 1 { (real.1, real.0) } else { real }, Box::new(t))
    };
    let screen = screen::screen(name.clone(), size, output);
    let scale = asked(&ASKED_SCALE, &name).or_else(|| config::get().monitor(&name).and_then(|r| r.scale)).unwrap_or(1.0).clamp(0.5, 4.0);
    if scale != 1.0 {
        println!("session · {name}: scale {scale}");
    }
    // Its colour table: the controller's `GAMMA_LUT`, as the newer drivers have
    // it (NVIDIA's only has that); if not, the old gamma ramps.
    let (gamma, lut) = match (property(drm, crtc, "GAMMA_LUT"), property(drm, crtc, "GAMMA_LUT_SIZE")) {
        (Some((h, _)), Some((_, n))) if n > 0 => (n as u32, Some(h)),
        _ => (drm.get_crtc(crtc).map_or(0, |c| c.gamma_length()), None),
    };
    if gamma > 0 {
        println!("session · {name}: colour ramps of {gamma} steps{}", if lut.is_some() { " (GAMMA_LUT)" } else { "" });
    }
    let (modes, mm) = drm.get_connector(conn, false).map_or((Vec::new(), (0, 0)), |i| (i.modes().to_vec(), i.size().unwrap_or((0, 0))));
    Monitor { name, crtc: Some(crtc), connector: Some(conn), on: true, size, turn, x: 0, y: 0, scale, screen, flips, mhz: refresh_mhz(&mode), gamma, tinted: false, lut, lut_blob: 0, mode: Some(mode), modes, mm }
}

/// Ramps of `n` steps that leave every colour as it is: red, green and blue.
fn straight_ramps(n: usize) -> Vec<u16> {
    let one: Vec<u16> = (0..n).map(|k| if n > 1 { (k * 0xffff / (n - 1)) as u16 } else { 0xffff }).collect();
    [one.as_slice(), one.as_slice(), one.as_slice()].concat()
}

/// The monitors, in their order, for the rest of the session to read by
/// index: where each is, and whether it is lit. Both lists follow a re-sort
/// together, or a power control made after it reads another monitor's.
fn publish(monitors: &[Monitor]) {
    layers::register(monitors.iter().map(|m| (monitor_info(m), m.screen.clone())).collect());
    layers::set_powered(monitors.iter().map(|m| m.on).collect());
    layers::set_gamma_sizes(monitors.iter().map(|m| m.gamma).collect());
}

/// A monitor as the programs and whoever configures monitors see it.
fn monitor_info(m: &Monitor) -> MonitorInfo {
    MonitorInfo {
        name: m.name.clone(),
        size: m.size,
        x: m.x,
        y: m.y,
        mhz: m.mhz,
        scale: m.scale,
        modes: m.modes.iter().map(|o| (o.size().0 as u32, o.size().1 as u32, refresh_mhz(o), o.mode_type().contains(ModeTypeFlags::PREFERRED))).collect(),
        mode: m.mode.map(|o| (o.size().0 as u32, o.size().1 as u32, refresh_mhz(&o))),
        turn: m.turn,
        vrr: asked(&ASKED_VRR, &m.name).unwrap_or_else(|| config::get().monitor(&m.name).is_some_and(|r| r.vrr)),
        mm: m.mm,
    }
}

/// Where the configuration puts them; the ones it does not place, left to
/// right after them, as `PLEAMAR_MONITORS` says («DP-3,HDMI-A-1») and then in
/// the card's order. Numbered left to right, top to bottom.
fn place_monitors(monitors: &mut [Monitor]) {
    // The phone's monitor last, far to the right of the real ones.
    monitors.sort_by_key(|m| m.crtc.is_none());
    let real = monitors.iter().filter(|m| m.crtc.is_some()).count();
    let (monitors, phones) = monitors.split_at_mut(real);
    if let Ok(order) = std::env::var("PLEAMAR_MONITORS") {
        let names: Vec<&str> = order.split(',').map(str::trim).collect();
        monitors.sort_by_key(|m| names.iter().position(|n| *n == m.name).unwrap_or(names.len()));
    }
    forget_kept(&monitors.iter().map(|m| m.name.as_str()).collect::<Vec<_>>());
    let items: Vec<((i32, i32), Option<((i32, i32), Pin)>)> = monitors
        .iter()
        .map(|m| {
            let pin = match asked(&ASKED_AT, &m.name) {
                Some((at, true)) => Some((at, Pin::Asked)),
                kept => config::get().monitor(&m.name).and_then(|r| r.at).map(|at| (at, Pin::Configured)).or(kept.map(|(at, _)| (at, Pin::Kept))),
            };
            (m.units(), pin)
        })
        .collect();
    for ((m, (_, pin)), at) in monitors.iter_mut().zip(&items).zip(place_row(&items)) {
        if pin.is_some_and(|(p, _)| p != at) {
            println!("session · {}: its place is taken, so it joins the row", m.name);
        }
        (m.x, m.y) = at;
    }
    monitors.sort_by_key(|m| (m.x, m.y));
    let right = monitors.iter().map(|m| m.x + m.units().0).max().unwrap_or(0);
    for m in phones.iter_mut() {
        (m.x, m.y) = crate::phone::place(right);
    }
    println!("session · monitors: {}", monitors.iter().chain(phones.iter()).map(|m| format!("{} at {},{}", m.name, m.x, m.y)).collect::<Vec<_>>().join(", "));
}

/// The scene's surfaces on the monitors, as sheets for the render. Its own:
/// its copies (`screens: each`) one per monitor, in order; without copies, on
/// the first. The named ones —a bar, a corner, a panel—: where they say, and
/// put together over or under the scene's by their level.
fn give_sheets(monitors: &[Monitor], surfaces: &[Surface], to_render: &Sender<ToRender>, cursor_kind: &Arc<Mutex<Cursor>>, next: &mut u32) -> Vec<u32> {
    let mut given = Vec::new();
    let names: Vec<String> = monitors.iter().map(|m| m.name.clone()).collect();
    for (k, s) in surfaces.iter().enumerate() {
        let on: Vec<usize> = match &s.screens {
            Screens::Number(n) => vec![*n],
            Screens::Named(want) => names.iter().enumerate().filter(|(_, n)| want.contains(n)).map(|(i, _)| i).collect(),
            Screens::All if !s.name.is_empty() => (0..monitors.len()).collect(),
            Screens::All => vec![0],
        };
        for which in on {
            let Some(m) = monitors.get(which) else { continue };
            let taken = s.name.is_empty() && m.screen.0.lock().unwrap().layers.iter().any(|l| l.main);
            if taken {
                continue;
            }
            *next += 1;
            let id = *next;
            let layer = screen::layer(id, k, s, m.size, m.scale as f32);
            let size = (layer.rect[2] as u32, layer.rect[3] as u32);
            let units = layer.units;
            if !s.name.is_empty() {
                println!("session · the surface '{}' on {}: {}×{} at {},{}", s.name, m.name, size.0, size.1, layer.rect[0], layer.rect[1]);
            }
            m.screen.0.lock().unwrap().layers.push(layer);
            let _ = to_render.send(ToRender::Sheet(Box::new(NewSheet {
                id,
                target: Target::Frames(Box::new(LayerFrames::new(m.screen.clone(), id, size, to_render.clone()))),
                window: Box::new(LayerWindow { screen: m.screen.clone(), sheet: id, cursor: cursor_kind.clone() }),
                scale: m.scale as f32,
                size: units,
                mhz: m.mhz,
                name: m.name.clone(),
                view: View { surface: k, popup: None, origin: s.origin, size: (units.0 as f32, units.1 as f32) },
            })));
            given.push(id);
        }
    }
    given
}

/// The keyboard layout: the configuration's (or Hyprland's), else
/// `XKB_DEFAULT_LAYOUT`, else what `localectl` says the X11 layout is, else
/// the default one.
pub(crate) fn keymap() -> Result<xkb::Keymap, String> {
    let from_env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let k = &config::get().keyboard;
    let mut layout = k.layout.clone().or_else(|| from_env("XKB_DEFAULT_LAYOUT")).unwrap_or_default();
    let mut variant = k.variant.clone().or_else(|| from_env("XKB_DEFAULT_VARIANT")).unwrap_or_default();
    let options = k.options.clone().or_else(|| from_env("XKB_DEFAULT_OPTIONS"));
    if layout.is_empty() {
        if let Ok(out) = std::process::Command::new("localectl").arg("status").output() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                if let Some(v) = line.trim().strip_prefix("X11 Layout:") {
                    layout = v.trim().to_owned();
                }
                if let Some(v) = line.trim().strip_prefix("X11 Variant:") {
                    variant = v.trim().to_owned();
                }
            }
        }
    }
    println!("session · keyboard: {}{}", if layout.is_empty() { "the default" } else { &layout }, if variant.is_empty() { String::new() } else { format!(" ({variant})") });
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    xkb::Keymap::new_from_names(&context, "", "", &layout, &variant, options, xkb::COMPILE_NO_FLAGS).ok_or_else(|| format!("the keyboard layout '{layout}' could not be read"))
}

impl State {
    /// The monitors again, after one was plugged in or out: the ones that are
    /// still there go on as they were; a new one is put up, one that left is
    /// let go, and the scene's surfaces are given again for the new row
    /// (which copy is on which monitor may have changed).
    fn rescan(&mut self) {
        let now = connected(&self.drm);
        let names: Vec<&str> = now.iter().map(|c| c.0.as_str()).collect();
        let before: Vec<String> = self.monitors.iter().map(|m| m.name.clone()).collect();
        let (kept, gone): (Vec<Monitor>, Vec<Monitor>) = std::mem::take(&mut self.monitors).into_iter().partition(|m| m.crtc.is_none() || names.contains(&m.name.as_str()));
        self.monitors = kept;
        for m in gone {
            println!("session · monitor {} unplugged", m.name);
            if crate::scanout::asked() {
                let free = crate::scanout::LENDING.lock().unwrap().monitor_gone(&m.name);
                if !free.is_empty() {
                    crate::layers::tell(crate::layers::ToLayers::Released(free));
                }
            }
            let output = screen::stop(&m.screen);
            if let Some(crtc) = m.crtc {
                let _ = self.drm.set_crtc(crtc, None, (0, 0), &[], None);
            }
            // Its buffers, once the controller no longer shows them.
            drop(output);
        }
        for (name, conn, mode, crtcs) in now {
            if self.monitors.iter().any(|m| m.name == name) {
                continue;
            }
            let used: Vec<crtc::Handle> = self.monitors.iter().filter_map(|m| m.crtc).collect();
            let Some(crtc) = crtcs.into_iter().find(|c| !used.contains(c)) else {
                eprintln!("session · {name}: no controller left to drive it");
                continue;
            };
            let m = make_monitor(&self.drm, &self.gbm, name, conn, mode, crtc);
            println!("session · monitor {} plugged in", m.name);
            self.monitors.push(m);
        }
        if self.monitors.iter().map(|m| m.name.clone()).collect::<Vec<_>>() == before {
            return;
        }
        self.monitors_changed();
    }

    /// Monitors changed as `pleamar-wm output` asks, or a program's output
    /// configuration (several at once,
    /// see output_management.rs): every wish is checked before any is done, so
    /// one that cannot be done leaves them all as they were. `only_check`:
    /// checked and nothing done (the protocol's `test`).
    fn apply_outputs(&mut self, wishes: &[(String, crate::output::Wish)], only_check: bool) -> Result<String, String> {
        // What each would be, to check them together: its mode, its scale, its turn and where it goes.
        struct Plan {
            k: usize,
            mode: Mode,
            scale: f64,
            turn: u8,
            at: Option<(i32, i32)>,
            again: bool,
        }
        let mut plans: Vec<Plan> = Vec::new();
        for (name, wish) in wishes {
            let Some(k) = self.monitors.iter().position(|m| &m.name == name) else {
                let names: Vec<&str> = self.monitors.iter().filter(|m| m.crtc.is_some()).map(|m| m.name.as_str()).collect();
                return Err(format!("there is no monitor {name}; there are {}", names.join(", ")));
            };
            let m = &self.monitors[k];
            let (Some(conn), Some(_), Some(now)) = (m.connector, m.crtc, m.mode) else {
                return Err(format!("{name} is the phone's: `pleamar-wm remote` puts it where it goes"));
            };
            let mode = match &wish.mode {
                None => now,
                Some(w) => {
                    let modes = self.drm.get_connector(conn, false).map(|i| i.modes().to_vec()).unwrap_or_default();
                    mode_for(&modes, w).ok_or_else(|| format!("{name} has no mode {}; it has {}", mode_words(w), modes.iter().map(|m| format!("{}x{}@{:.3}", m.size().0, m.size().1, refresh_mhz(m) as f64 / 1000.0)).collect::<Vec<_>>().join(", ")))?
                }
            };
            let scale = match wish.scale {
                Some(s) if !(0.5..=4.0).contains(&s) => return Err(format!("{name}: a scale of {s} is out of 0.5 to 4")),
                Some(s) => s,
                None => m.scale,
            };
            let turn = wish.transform.map_or(m.turn, |t| t % 4);
            let again = mode != now || (scale - m.scale).abs() > 1e-6 || turn != m.turn;
            plans.push(Plan { k, mode, scale, turn, at: wish.at, again });
        }
        // Where they would all be: the moved ones where they are asked, the others where they are.
        let boxes: Vec<(String, [i32; 4])> = self
            .monitors
            .iter()
            .enumerate()
            .filter(|(_, o)| o.crtc.is_some())
            .map(|(k, o)| match plans.iter().find(|p| p.k == k) {
                Some(p) => {
                    let (w, h) = p.mode.size();
                    let upright = if p.turn % 2 == 1 { (h as f64, w as f64) } else { (w as f64, h as f64) };
                    let (x, y) = p.at.unwrap_or((o.x, o.y));
                    (o.name.clone(), [x, y, (upright.0 / p.scale).round() as i32, (upright.1 / p.scale).round() as i32])
                }
                None => {
                    let (w, h) = o.units();
                    (o.name.clone(), [o.x, o.y, w, h])
                }
            })
            .collect();
        if plans.iter().any(|p| p.at.is_some()) {
            let refs: Vec<(&str, [i32; 4])> = boxes.iter().map(|(n, b)| (n.as_str(), *b)).collect();
            if let Some((a, b)) = crate::output::overlapping(&refs) {
                return Err(format!("{a} and {b} would cover the same part of the desktop"));
            }
        }
        // Variable refresh can still be refused by the card: asked before anything moves.
        for ((name, wish), p) in wishes.iter().zip(&plans) {
            let m = &self.monitors[p.k];
            if let (Some(true), Some(conn), Some(crtc)) = (wish.vrr, m.connector, m.crtc) {
                crate::output::vrr_change(name, property(&self.drm, conn, "vrr_capable").map(|(_, v)| v), property(&self.drm, crtc, "VRR_ENABLED").map(|(_, v)| v), true)?;
            }
        }
        if only_check {
            return Ok("it can be done".to_owned());
        }
        let mut done = Vec::new();
        let mut moved = false;
        for ((name, wish), p) in wishes.iter().zip(&plans) {
            if let Some(on) = wish.vrr {
                let m = &self.monitors[p.k];
                if let (Some(conn), Some(crtc)) = (m.connector, m.crtc) {
                    done.push(vrr_now_or_when_lit(&m.flips, name, on, || set_vrr(&self.drm, conn, crtc, name, on))?);
                }
            }
            if p.again {
                let (w, h) = p.mode.size();
                ask(&ASKED_MODE, name, config::ModeWish::Exact(w as u32, h as u32, refresh_mhz(&p.mode) as f64 / 1000.0));
                ask(&ASKED_SCALE, name, p.scale);
                ask(&ASKED_TURN, name, p.turn);
                done.push(format!("{name} {w}x{h}@{:.3} scale {} transform {}", refresh_mhz(&p.mode) as f64 / 1000.0, p.scale, p.turn as u32 * 90));
            }
            if let Some(at) = p.at {
                // The others stay where they are: placed where they were, or the
                // row left to right would close up around the one moved.
                for o in self.monitors.iter().filter(|o| o.crtc.is_some() && &o.name != name) {
                    if asked(&ASKED_AT, &o.name).is_none() && config::get().monitor(&o.name).and_then(|r| r.at).is_none() {
                        ask(&ASKED_AT, &o.name, ((o.x, o.y), false));
                    }
                }
                ask(&ASKED_AT, name, (at, true));
                moved = true;
                done.push(format!("{name} at {},{}", at.0, at.1));
            }
        }
        // A new mode, scale or turn: the monitor is put up again, as if it had
        // been unplugged and plugged back in with them. Its pools stay: its
        // name never leaves the row.
        let again: Vec<usize> = plans.iter().filter(|p| p.again).map(|p| p.k).collect();
        let mut failed = Vec::new();
        for &k in &again {
            if let Err(e) = self.put_up_again(k) {
                eprintln!("session · {e}");
                failed.push(e);
            }
        }
        if moved || !again.is_empty() {
            self.monitors_changed();
        }
        if !failed.is_empty() {
            return Err(failed.join("; "));
        }
        if !moved && again.is_empty() && wishes.iter().any(|(_, w)| w.vrr.is_some()) {
            // Only variable refresh: nothing moves, but whoever configures monitors is told.
            publish(&self.monitors);
            layers::tell(ToLayers::Monitors);
        }
        Ok(done.join("; "))
    }

    /// The monitor `k` driven again with what is asked for it now: the one
    /// that puts it together stops, the controller is let go, and the new
    /// mode is set with its first frame. It keeps its screen, and with it the
    /// programs' surfaces on it.
    fn put_up_again(&mut self, k: usize) -> Result<(), String> {
        let (Some(conn), Some(crtc)) = (self.monitors[k].connector, self.monitors[k].crtc) else { return Ok(()) };
        let name = self.monitors[k].name.clone();
        let info = self.drm.get_connector(conn, false).map_err(|e| format!("{name}: the card does not say its modes: {e}"))?;
        let wish = asked(&ASKED_MODE, &name).or_else(|| config::get().monitor(&name).map(|r| r.mode));
        let mode = choose_mode(info.modes(), wish.as_ref()).ok_or_else(|| format!("{name} offers no mode"))?;
        // Made whole, as when it is plugged in, then its new output moved into the screen it had.
        let mut m = make_monitor(&self.drm, &self.gbm, name.clone(), conn, mode, crtc);
        let output = screen::take_output(&m.screen).ok_or_else(|| format!("{name}: nothing made to show it"))?;
        let old = self.monitors[k].screen.clone();
        // The controller let go of only once nothing of the old one can flip on it.
        let drm = self.drm.clone();
        if !screen::replace_output(&old, m.size, output, || {
            let _ = drm.set_crtc(crtc, None, (0, 0), &[], None);
        }) {
            return Err(format!("{name}: what puts it together did not stop in time; it stays as it was"));
        }
        m.screen = old;
        // Lit or dark, as it was; where it was, until it is placed again.
        (m.on, m.x, m.y) = (self.monitors[k].on, self.monitors[k].x, self.monitors[k].y);
        self.monitors[k] = m;
        Ok(())
    }

    /// The row of monitors is new (one plugged in or out, the phone's put up
    /// or taken down): placed again, and the scene's surfaces given again.
    fn monitors_changed(&mut self) {
        place_monitors(&mut self.monitors);
        if self.monitors.is_empty() {
            // Not one left (all asleep): the programs' side is told too, so it lets go of its outputs and
            // their surfaces; returning before it, the last monitor's stayed, and a scene made a second
            // surface on it when the monitors woke (#104, found and tested on real monitors by natepayn3).
            publish(&self.monitors);
            layers::tell(ToLayers::Monitors);
            return;
        }
        // The scene's surfaces, given again for the new row of monitors.
        for id in std::mem::take(&mut self.sheets) {
            let _ = self.to_render.send(ToRender::SheetGone(id));
        }
        for m in &self.monitors {
            let mut st = m.screen.0.lock().unwrap();
            st.layers.clear();
            st.changed_all = true;
            st.dirty = true;
        }
        self.sheets = give_sheets(&self.monitors, &self.surfaces, &self.to_render, &self.cursor_kind, &mut self.next_sheet);
        publish(&self.monitors);
        layers::tell(ToLayers::Monitors);
        // Which one is the phone's, for the scene (-1: none).
        let phone = self.monitors.iter().position(|m| m.crtc.is_none()).map_or(-1.0, |k| k as f32);
        let _ = self.to_render.send(ToRender::Fact(pleamar::scene::intern("phone"), phone));
        // The cursor on every monitor, and the pointer within them.
        self.shown = None;
        self.show_cursor();
        self.move_pointer(0.0, 0.0);
    }

    /// Back from the phone to this desk: the phone's monitor goes (its
    /// windows go back to where they were) and the session is locked —it was
    /// out of its owner's hands, and whoever is at the desk now has to say
    /// who they are—.
    fn take_back(&mut self) {
        println!("session · someone at the desk: the session comes back from the phone, locked");
        self.desk_moved = 0.0;
        self.phone(None);
        let lock = config::get().phone_lock.clone().unwrap_or_else(|| "marea lock".to_owned());
        if !lock.is_empty() && lock != "none" {
            layers::tell(ToLayers::Launch(lock));
        }
        let _ = self.to_render.send(ToRender::ExternalSignal(pleamar::scene::intern("phone_taken_back"), None));
    }

    /// The phone's monitor put up (of that size and scale: again if it
    /// changed, a phone turned on its side), or taken down.
    fn phone(&mut self, wish: Option<layers::PhoneWish>) {
        let now = self.monitors.iter().position(|m| m.crtc.is_none());
        if let (Some(k), Some(w)) = (now, wish) {
            let m = &self.monitors[k];
            if m.size == w.size && (m.scale - w.scale).abs() < 0.01 {
                return;
            }
        }
        if wish.is_none() && now.is_none() {
            return;
        }
        if let Some(k) = now {
            let m = self.monitors.remove(k);
            println!("session · the phone's monitor goes");
            let mut st = m.screen.0.lock().unwrap();
            st.quit = true;
            drop(st);
            m.screen.1.notify_all();
        }
        self.desk_moved = 0.0;
        if let Some(w) = wish {
            let screen = crate::phone::make(w.size, &self.to_render);
            let scale = w.scale.clamp(0.5, 4.0);
            println!("session · a monitor for the phone: {}×{} at scale {scale}", w.size.0, w.size.1);
            self.monitors.push(Monitor { name: layers::PHONE_NAME.to_owned(), crtc: None, connector: None, on: true, size: w.size, turn: 0, x: 0, y: 0, scale, screen, flips: Default::default(), mhz: crate::phone::PHONE_MHZ, gamma: 0, tinted: false, lut: None, lut_blob: 0, mode: None, modes: Vec::new(), mm: (0, 0) });
        }
        self.monitors_changed();
    }

    /// The pointer moved by that much: across the monitors as they are
    /// placed. Off all of them, it stays at the edge of the nearest.
    fn move_pointer(&mut self, dx: f64, dy: f64) {
        let (mut px, mut py) = (self.pointer.0 + dx, self.pointer.1 + dy);
        // Confined by a program: inside its window.
        if let Some(layers::Hold::Confined(Some(r))) = layers::pointer_hold() {
            px = px.clamp(r[0] as f64, (r[0] + r[2]).max(r[0] + 1) as f64 - 1.0);
            py = py.clamp(r[1] as f64, (r[1] + r[3]).max(r[1] + 1) as f64 - 1.0);
        }
        let clamp = |m: &Monitor| (px.clamp(m.x as f64, (m.x + m.units().0) as f64 - 1.0), py.clamp(m.y as f64, (m.y + m.units().1) as f64 - 1.0));
        let Some((on, (px, py))) = self
            .monitors
            .iter()
            .enumerate()
            .map(|(k, m)| (k, clamp(m)))
            .min_by(|a, b| {
                let d = |(x, y): (f64, f64)| (x - px).powi(2) + (y - py).powi(2);
                d(a.1).total_cmp(&d(b.1))
            })
        else {
            return;
        };
        self.pointer = (px, py);
        layers::move_drag((px, py));
        layers::set_pointer_at((px, py));
        self.place_cursor(on);
        let m = &self.monitors[on];
        let (mx, my) = ((px - m.x as f64) * m.scale, (py - m.y as f64) * m.scale);
        let screen = m.screen.clone();
        if self.route.pointer(&screen, (mx, my)) {
            self.show_cursor();
        }
    }

    /// The cursor plane where the pointer is, on monitor `on`, its tip (that of
    /// the frame shown, or of a program's own cursor) on it; off the others,
    /// and off all of them while a program asks for none. The monitor is put
    /// together in its pixels: from units to them, and on one standing on its
    /// side, turned the way it stands.
    fn place_cursor(&mut self, on: usize) {
        let (px, py) = self.pointer;
        for (k, m) in self.monitors.iter().enumerate() {
            let hot = match &self.custom {
                Some(c) => c.1,
                None => self.cursor_frame(m).map_or((0, 0), |f| f.hot),
            };
            let (cx, cy) = if k == on && !self.hidden {
                let (x, y) = turned_point(m.turn, ((px - m.x as f64) * m.scale, (py - m.y as f64) * m.scale), (m.size.0 as f64, m.size.1 as f64));
                (x as i32 - hot.0, y as i32 - hot.1)
            } else {
                (-256, -256)
            };
            if let Some(crtc) = m.crtc {
                self.mover.to(crtc, (cx, cy));
            }
        }
    }

    /// The monitor the pointer is on.
    fn pointer_monitor(&self) -> usize {
        let (px, py) = self.pointer;
        self.monitors
            .iter()
            .position(|m| px >= m.x as f64 && py >= m.y as f64 && px < (m.x + m.units().0) as f64 && py < (m.y + m.units().1) as f64)
            .unwrap_or(0)
    }

    /// Every monitor's picture, for the route to look at.
    fn screens(&self) -> Vec<Screen> {
        self.monitors.iter().map(|m| m.screen.clone()).collect()
    }

    /// The cursor's shapes, on the card's cursor plane: moving the mouse does
    /// not repaint anything. From the system's cursor theme (XCURSOR_THEME, or
    /// what ~/.icons/default inherits), at XCURSOR_SIZE (24) times each
    /// monitor's scale; an arrow of its own if there is none. The usual shapes
    /// are read now, any other (and the theme's transitions between two) the
    /// first time it is asked for.
    fn make_cursors(&mut self, gbm: &Arc<Mutex<gbm::Device<DrmDeviceFd>>>) {
        // As big as each monitor's scale asks (the plane holds up to 64).
        let mut sizes: Vec<u32> = self.monitors.iter().map(cursor_size).collect();
        if sizes.is_empty() {
            sizes.push(cursor_theme::size_at(1.0));
        }
        sizes.sort();
        sizes.dedup();
        self.cursor_sizes = sizes;
        self.cursor_theme = Theme::load();
        self.cursor_gbm = Some(gbm.clone());
        for c in cursor_theme::KINDS {
            self.load_cursor(c.name());
        }
        if !self.cursors.iter().any(|c| c.0 == "default") {
            let px = cursor_theme::arrow();
            self.cursor_theme.has("default");
            let sizes = self.cursor_sizes.clone();
            for size in sizes {
                self.put_cursor("default", size, vec![(px.clone(), (0, 0), 0)]);
            }
        }
        println!("session · cursor: {} at {:?} px ({} pictures)", self.cursor_theme.name.as_deref().unwrap_or("its own arrow"), self.cursor_sizes, self.cursors.len());
        self.show_cursor();
    }

    /// A picture of the theme on the card, by its name (`pointer`,
    /// `default-to-pointer`), read once, at each size the monitors ask for:
    /// whether it is there.
    fn load_cursor(&mut self, name: &str) -> bool {
        if self.cursors.iter().any(|c| c.0 == name) {
            return true;
        }
        let sizes = self.cursor_sizes.clone();
        let Some(each) = self.cursor_theme.frames(name, &sizes) else { return false };
        let mut any = false;
        for (size, frames) in each {
            any |= self.put_cursor(name, size, frames);
        }
        if !any {
            self.cursor_theme.lacks(name);
            return false;
        }
        self.touch_cursor(name);
        self.trim_cursors();
        true
    }

    /// That picture of the theme was used now.
    fn touch_cursor(&mut self, name: &str) {
        self.cursor_clock += 1;
        self.cursor_used.insert(name.to_owned(), self.cursor_clock);
    }

    /// Beyond the usual shapes, only the pictures used last stay on the card
    /// (`CURSOR_CACHE` of them): a theme with many shapes and transitions does
    /// not grow without end as more of them are played. Never the one on the
    /// plane, nor the shape asked for, nor what plays or waits to.
    fn trim_cursors(&mut self) {
        let busy: Vec<String> = [self.shown.map(|c| c.name().to_owned()), self.queued.map(|c| c.name().to_owned()), self.playing.as_ref().map(|p| p.asset.clone()), self.on_plane.clone()].into_iter().flatten().collect();
        let mut extra: Vec<(u64, String)> = Vec::new();
        for c in &self.cursors {
            if cursor_theme::KINDS.iter().any(|k| k.name() == c.0) || busy.contains(&c.0) || extra.iter().any(|e| e.1 == c.0) {
                continue;
            }
            extra.push((self.cursor_used.get(&c.0).copied().unwrap_or(0), c.0.clone()));
        }
        if extra.len() <= CURSOR_CACHE {
            return;
        }
        extra.sort();
        let gone: Vec<String> = extra[..extra.len() - CURSOR_CACHE].iter().map(|e| e.1.clone()).collect();
        self.cursors.retain(|c| !gone.contains(&c.0));
        self.cursor_pictures.retain(|c| !gone.contains(&c.0));
        for g in &gone {
            self.cursor_used.remove(g);
        }
    }

    /// Frames onto the card at a size, upright and turned for the monitors
    /// that stand on their side: whether they got there.
    fn put_cursor(&mut self, name: &str, size: u32, frames: Vec<(Vec<u8>, (i32, i32), u32)>) -> bool {
        let Some(gbm) = self.cursor_gbm.clone() else { return false };
        let mut turns: Vec<u8> = self.monitors.iter().map(|m| m.turn).collect();
        turns.push(0);
        turns.sort();
        turns.dedup();
        let mut any = false;
        for turn in turns {
            let mut done = Vec::new();
            for (px, hot, delay) in &frames {
                let (out, hot) = if turn == 0 {
                    (px.clone(), *hot)
                } else {
                    let mut out = vec![0u8; 64 * 64 * 4];
                    for y in 0..64usize {
                        for x in 0..64usize {
                            let (qx, qy) = turned_point(turn, (x as f64, y as f64), (63.0, 63.0));
                            let (i, o) = ((y * 64 + x) * 4, (qy as usize * 64 + qx as usize) * 4);
                            out[o..o + 4].copy_from_slice(&px[i..i + 4]);
                        }
                    }
                    let (hx, hy) = turned_point(turn, (hot.0 as f64, hot.1 as f64), (63.0, 63.0));
                    (out, (hx as i32, hy as i32))
                };
                let Ok(mut bo) = gbm.lock().unwrap().create_buffer_object::<()>(64, 64, gbm::Format::Argb8888, gbm::BufferObjectFlags::CURSOR | gbm::BufferObjectFlags::WRITE) else {
                    eprintln!("session · no cursor on the card: the pointer will not be seen");
                    return any;
                };
                if bo.write(&out).is_ok() {
                    done.push(CursorFrame { bo, hot, delay: *delay });
                }
            }
            if !done.is_empty() {
                self.cursors.push((name.to_owned(), turn, size, done));
                any = true;
            }
        }
        if any {
            self.cursor_pictures.push((name.to_owned(), size, frames.into_iter().map(|(px, hot, _)| std::sync::Arc::new((px, hot))).collect()));
        }
        any
    }

    /// The frames of a picture of the theme as that monitor shows it: turned as
    /// it stands (or not, if there is none turned), of the size closest to what
    /// its scale asks.
    fn cursor_frames(&self, asset: &str, m: &Monitor) -> Option<&[CursorFrame]> {
        let size = cursor_size(m);
        let turn = if self.cursors.iter().any(|c| c.0 == asset && c.1 == m.turn) { m.turn } else { 0 };
        self.cursors.iter().filter(|c| c.0 == asset && c.1 == turn).min_by_key(|c| c.2.abs_diff(size)).map(|c| c.3.as_slice())
    }

    /// Where in its frames the picture on screen is: a transition played
    /// backwards counts down, a shape goes round.
    fn frame_index(&self, len: usize) -> usize {
        self.playing.as_ref().map_or(self.frame % len.max(1), |p| p.index(self.frame, len))
    }

    /// The frame on screen, as that monitor shows it.
    fn cursor_frame(&self, m: &Monitor) -> Option<&CursorFrame> {
        let p = self.playing.as_ref()?;
        let frames = self.cursor_frames(&p.asset, m)?;
        frames.get(self.frame_index(frames.len()))
    }

    /// The cursor of whoever has the pointer, if it is not the one shown.
    fn show_cursor(&mut self) {
        use smithay::reexports::drm::buffer::Buffer;
        // A program's own, on every monitor (as it is: not turned). The
        // theme's stops turning meanwhile.
        if let Some((bo, hot, picture)) = &self.custom {
            let (image, hot) = (|| CursorImage { size: Buffer::size(bo), format: Buffer::format(bo), pitch: Buffer::pitch(bo), handle: Buffer::handle(bo) }, *hot);
            let crtcs: Vec<_> = self.monitors.iter().filter_map(|m| m.crtc).collect();
            layers::set_pointer_picture((!self.hidden).then(|| picture.clone()));
            for crtc in crtcs {
                self.mover.shape(crtc, image(), hot);
            }
            if let Some(t) = self.frame_timer.take() {
                self.handle.remove(t);
            }
            self.playing = None;
            self.queued = None;
            self.mover.sent.clear();
            self.move_pointer(0.0, 0.0);
            return;
        }
        let want = if matches!(self.route.hit, Hit::Client(..)) { self.program_cursor } else { self.scene_cursor };
        // A shape the theme lacks is shown as the arrow.
        let want = if self.load_cursor(want.name()) { want } else { Cursor::Normal };
        if !self.load_cursor(want.name()) || self.shown == Some(want) {
            self.queued = None;
            return;
        }
        // A transition is let finish; the last shape asked for meanwhile comes
        // after. One that is not playing (the cursor was hidden) is not waited for.
        if self.frame_timer.is_some() && self.playing.as_ref().is_some_and(|p| p.transition) {
            self.queued = Some(want);
            return;
        }
        self.change_to(want);
    }

    /// From the shape shown to another: through the theme's transition
    /// between the two if it has one, then the shape itself.
    fn change_to(&mut self, want: Cursor) {
        let from = self.shown.replace(want);
        self.queued = None;
        self.playing = Some(Playing { asset: want.name().to_owned(), reverse: false, transition: false });
        if let Some(from) = from.filter(|f| *f != want) {
            if let Some((asset, reverse)) = cursor_theme::transition_between(from.name(), want.name(), |n| self.load_cursor(n)) {
                self.playing = Some(Playing { asset, reverse, transition: true });
            }
        }
        self.frame = 0;
        self.frame_carry = 0.0;
        self.touch_cursor(want.name());
        if let Some(asset) = self.playing.as_ref().filter(|p| p.transition).map(|p| p.asset.clone()) {
            self.touch_cursor(&asset);
        }
        if let Some(t) = self.frame_timer.take() {
            self.handle.remove(t);
        }
        self.show_frame();
        self.next_frame_later();
        // Its tip where the pointer is (told again: a new shape may have
        // put the plane back anywhere).
        self.mover.sent.clear();
        self.move_pointer(0.0, 0.0);
    }

    /// The frame on screen, on every monitor's plane; and for a picture of the
    /// screen, the biggest, as sharp as any monitor's.
    fn show_frame(&mut self) {
        let Some(p) = &self.playing else { return };
        use smithay::reexports::drm::buffer::Buffer;
        for m in &self.monitors {
            let Some(crtc) = m.crtc else { continue };
            let Some(f) = self.cursor_frame(m) else { continue };
            let image = CursorImage { size: Buffer::size(&f.bo), format: Buffer::format(&f.bo), pitch: Buffer::pitch(&f.bo), handle: Buffer::handle(&f.bo) };
            self.mover.shape(crtc, image, f.hot);
        }
        // For a picture of each monitor, the frame of the size it shows; and,
        // for whoever does not say which, the biggest, as sharp as any.
        let frame_of = |c: &(String, u32, Vec<std::sync::Arc<(Vec<u8>, (i32, i32))>>)| c.2.get(self.frame_index(c.2.len())).cloned();
        let ours = || self.cursor_pictures.iter().filter(|c| c.0 == p.asset && !self.hidden);
        let biggest = ours().max_by_key(|c| c.1).and_then(frame_of);
        let each = self.monitors.iter().map(|m| ours().min_by_key(|c| c.1.abs_diff(cursor_size(m))).and_then(frame_of)).collect();
        layers::set_pointer_pictures(biggest, each);
        self.on_plane = Some(p.asset.clone());
    }

    /// How long the frame on screen shows, in ms.
    fn frame_delay(&self) -> f64 {
        self.monitors.get(self.pointer_monitor()).and_then(|m| self.cursor_frame(m)).map_or(1, |f| f.delay.max(1)) as f64
    }

    /// The next frame when this one's time is up: round and round for a
    /// shape of several, once through for a transition. Never sooner than
    /// the monitor under the pointer shows a new picture (each is a call to
    /// the driver that may wait for it): frames shorter than that are passed
    /// over, so the animation keeps its time. None while the cursor is hidden.
    fn next_frame_later(&mut self) {
        if self.hidden {
            return;
        }
        let Some(p) = &self.playing else { return };
        let len = self.cursors.iter().find(|c| c.0 == p.asset).map_or(0, |c| c.3.len());
        if len < 2 && !p.transition {
            return;
        }
        let refresh = self.monitors.get(self.pointer_monitor()).map(|m| m.mhz).filter(|mhz| *mhz > 0).map_or(8.0, |mhz| 1_000_000.0 / mhz as f64);
        let wait = (self.frame_delay() - self.frame_carry).max(refresh);
        self.frame_timer = self
            .handle
            .insert_source(smithay::reexports::calloop::timer::Timer::from_duration(Duration::from_secs_f64(wait / 1000.0)), move |_, _, state: &mut State| {
                state.frame_timer = None;
                if state.hidden {
                    return smithay::reexports::calloop::timer::TimeoutAction::Drop;
                }
                state.frame_carry += wait;
                while state.frame_carry >= state.frame_delay() {
                    state.frame_carry -= state.frame_delay();
                    state.frame += 1;
                    if state.playing.as_ref().is_some_and(|p| p.transition) && state.frame >= len {
                        // Played through: the shape it led to, or the one asked for since.
                        let next = state.queued.take().or(state.shown);
                        match (next, state.shown) {
                            (Some(q), Some(s)) if q != s => state.change_to(q),
                            (Some(n), _) => {
                                state.shown = None;
                                state.playing = None;
                                state.change_to(n);
                            }
                            (None, _) => {
                                state.playing = None;
                                state.show_cursor();
                            }
                        }
                        return smithay::reexports::calloop::timer::TimeoutAction::Drop;
                    }
                }
                state.show_frame();
                // Its tip may be elsewhere in this frame.
                state.mover.sent.clear();
                state.place_cursor(state.pointer_monitor());
                state.next_frame_later();
                smithay::reexports::calloop::timer::TimeoutAction::Drop
            })
            .ok();
    }

    /// Page flips done: the frame on its way is on screen, and the monitor can
    /// be put together again.
    fn flipped(&mut self) {
        let Ok(events) = self.drm.receive_events() else { return };
        for e in events {
            if let DrmEvent::PageFlip(e) = e {
                for m in self.monitors.iter().filter(|m| m.crtc == Some(e.crtc)) {
                    {
                        let mut f = m.flips.lock().unwrap();
                        if f.direct_pending.take().is_some() {
                            // A program's buffer is on screen: none of ours is.
                            f.on_screen = None;
                        } else if let Some(p) = f.pending.take() {
                            f.on_screen = Some(p);
                        }
                    }
                    // What that flip replaced may go back to its program now.
                    if crate::scanout::asked() {
                        let free = crate::scanout::LENDING.lock().unwrap().landed(&m.name);
                        if !free.is_empty() {
                            crate::layers::tell(crate::layers::ToLayers::Released(free));
                        }
                    }
                    // The card's own time for it: when the screen began to show it.
                    screen::landed(&m.screen, &self.to_render, Some((e.duration, true)));
                }
            }
        }
    }

    fn session_event(&mut self, e: SessionEvent) {
        match e {
            SessionEvent::PauseSession => {
                println!("session · another TTY has the screen");
                self.libinput.suspend();
                for m in &self.monitors {
                    {
                        let mut f = m.flips.lock().unwrap();
                        f.pending = None;
                        f.direct_pending = None;
                    }
                    // Another TTY shows its own: no program's buffer is read by this monitor.
                    if crate::scanout::asked() {
                        let free = crate::scanout::LENDING.lock().unwrap().monitor_gone(&m.name);
                        if !free.is_empty() {
                            crate::layers::tell(crate::layers::ToLayers::Released(free));
                        }
                    }
                    let mut st = m.screen.0.lock().unwrap();
                    st.paused = true;
                    st.idle = true;
                    m.screen.1.notify_all();
                }
            }
            SessionEvent::ActivateSession => {
                println!("session · the screen is ours again");
                if self.libinput.resume().is_err() {
                    eprintln!("session · the input devices did not come back");
                }
                for m in &self.monitors {
                    let mut st = m.screen.0.lock().unwrap();
                    st.paused = false;
                    st.anew = true;
                    st.dirty = true;
                    st.changed_all = true;
                    m.screen.1.notify_all();
                }
                // The cursor again: another TTY may have left its own.
                self.shown = None;
                self.show_cursor();
                let _ = self.to_render.send(ToRender::Repaint);
            }
        }
    }

    /// The pointer moved by that much, as a mouse says it (accelerated, and as
    /// the device itself did), at that time in microseconds.
    fn pointer_by(&mut self, dx: f64, dy: f64, ux: f64, uy: f64, utime: u64) {
        // As it moved, for a program that locked the pointer (a game).
        layers::tell(ToLayers::Relative { dx, dy, ux, uy, utime });
        match layers::pointer_hold() {
            // Locked: the pointer stays where it is; only the motion is told.
            Some(layers::Hold::Locked) => {}
            _ => self.move_pointer(dx, dy),
        }
    }

    /// The pointer put there, in units of the desktop.
    fn pointer_to(&mut self, x: f64, y: f64) {
        let (dx, dy) = (x - self.pointer.0, y - self.pointer.1);
        self.move_pointer(dx, dy);
    }

    /// The desktop as the monitors lay it out: left, top, right and bottom.
    fn desktop(&self) -> (i32, i32, i32, i32) {
        let x0 = self.monitors.iter().map(|m| m.x).min().unwrap_or(0);
        let y0 = self.monitors.iter().map(|m| m.y).min().unwrap_or(0);
        let x1 = self.monitors.iter().map(|m| m.x + m.units().0).max().unwrap_or(1);
        let y1 = self.monitors.iter().map(|m| m.y + m.units().1).max().unwrap_or(1);
        (x0, y0, x1, y1)
    }

    /// What a program's virtual pointer does (virtual_pointer.rs): as libinput's
    /// own events would, by the same roads.
    fn virtual_pointer(&mut self, event: layers::VirtualPointer) {
        use layers::VirtualPointer as V;
        // Someone, or something, is using the machine: it is not idle (nor dark).
        self.activity();
        match event {
            V::Motion { dx, dy, time } => self.pointer_by(dx, dy, dx, dy, time as u64 * 1000),
            V::Absolute { x, y, output } => {
                // Over the monitor it was made for, or all of the desktop.
                let (x0, y0, x1, y1) = output
                    .and_then(|n| self.monitors.iter().find(|m| m.name == n))
                    .map(|m| (m.x, m.y, m.x + m.units().0, m.y + m.units().1))
                    .unwrap_or_else(|| self.desktop());
                self.pointer_to(x0 as f64 + x * (x1 - x0) as f64, y0 as f64 + y * (y1 - y0) as f64);
            }
            V::Button { code, down } => self.button(code, down),
            V::Axis { source, vertical, horizontal } => {
                use smithay::backend::input::AxisSource;
                let source = match source {
                    layers::VirtualAxisSource::Wheel => AxisSource::Wheel,
                    layers::VirtualAxisSource::Finger => AxisSource::Finger,
                    layers::VirtualAxisSource::Continuous => AxisSource::Continuous,
                    layers::VirtualAxisSource::WheelTilt => AxisSource::WheelTilt,
                };
                // A stop is a finger lifted: libinput says it as an amount of nothing.
                let amount = |a: layers::VirtualAxis| if a.stop { Some(0.0) } else { a.amount };
                self.axis(source, (vertical.v120, amount(vertical)), (horizontal.v120, amount(horizontal)));
            }
        }
    }

    /// A button, by its evdev code.
    fn button(&mut self, code: u32, down: bool) {
        let screens = self.screens();
        if self.route.button(&screens, code, down) && !down {
            self.move_pointer(0.0, 0.0);
        }
    }

    /// A wheel's or a touchpad's: each axis in 120ths of a notch (a wheel) and in units (fingers).
    fn axis(&mut self, source: smithay::backend::input::AxisSource, (v120_v, amount_v): (Option<f64>, Option<f64>), (v120_h, amount_h): (Option<f64>, Option<f64>)) {
        // A wheel in notches; a touchpad, a notch every 15 px of finger.
        let fingers = matches!(source, AxisSource::Finger | AxisSource::Continuous);
        let notches = match (source, v120_v, amount_v) {
            (AxisSource::Wheel, Some(v), _) => -v / 120.0,
            (_, _, Some(a)) => {
                self.scroll += a;
                let n = (self.scroll / 15.0).trunc();
                self.scroll -= n * 15.0;
                -n
            }
            _ => 0.0,
        };
        let sideways = match (source, v120_h, amount_h) {
            (AxisSource::Wheel, Some(v), _) => -v / 120.0,
            (_, _, Some(a)) => {
                self.scroll_sideways += a;
                let n = (self.scroll_sideways / 15.0).trunc();
                self.scroll_sideways -= n * 15.0;
                -n
            }
            _ => 0.0,
        };
        if fingers {
            // Fingers: a program follows them as far as they went (the
            // scene, the same notches as ever); and, once they are
            // lifted (no way at all, said of each axis), it may go on.
            let (x, y) = (amount_h.unwrap_or(0.0), amount_v.unwrap_or(0.0));
            if x != 0.0 || y != 0.0 {
                self.route.scroll(x, y, (notches + sideways) as f32);
            } else if source == AxisSource::Finger {
                self.route.scroll_end();
            }
        } else {
            if notches != 0.0 {
                self.route.wheel(notches as f32);
            }
            if sideways != 0.0 {
                self.route.wheel_sideways(sideways as f32);
            }
        }
    }

    fn input(&mut self, event: InputEvent<LibinputInputBackend>) {
        // Anything but a device coming or going is someone there.
        if !matches!(event, InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. }) {
            self.touched();
        }
        // The session is on the phone and someone at this desk uses it: it
        // comes back here, locked (docs/phone.md). The phone's own taps come
        // through the remote's devices, and do not count.
        if self.monitors.iter().any(|m| m.crtc.is_none()) {
            use smithay::backend::input::Event;
            let here = |name: String| !name.starts_with("pleamar remote");
            // A key someone types with, not one a headset, a power button or
            // a remote sends by itself (volume, media, power, sleep): the
            // keyboard's own keys, its arrows and pad, and Super.
            let typed = |code: u32| code < 112 || code == 119 || (125..=127).contains(&code);
            let at_desk = match &event {
                InputEvent::Keyboard { event } => {
                    let code = event.key_code().raw().saturating_sub(8);
                    (event.state() == KeyState::Pressed && here(event.device().name().to_owned()) && typed(code)).then(|| format!("key {code} on «{}»", event.device().name()))
                }
                InputEvent::PointerButton { event } => (event.state() == ButtonState::Pressed && here(event.device().name().to_owned())).then(|| format!("button {} on «{}»", event.button_code(), event.device().name())),
                InputEvent::PointerMotion { event } if here(event.device().name().to_owned()) => {
                    // (Still for a second, it starts counting again.)
                    if self.desk_moved_at.elapsed() > Duration::from_secs(1) {
                        self.desk_moved = 0.0;
                    }
                    self.desk_moved_at = std::time::Instant::now();
                    self.desk_moved += event.delta_x().abs() + event.delta_y().abs();
                    (self.desk_moved > 60.0).then(|| format!("«{}» moved", event.device().name()))
                }
                _ => None,
            };
            if let Some(what) = at_desk {
                println!("session · at the desk: {what}");
                self.take_back();
                return;
            }
        }
        match event {
            InputEvent::PointerMotion { event } => {
                self.pointer_by(event.delta_x(), event.delta_y(), event.delta_x_unaccel(), event.delta_y_unaccel(), smithay::backend::input::Event::time(&event));
            }
            InputEvent::PointerMotionAbsolute { event } => {
                // A tablet or a virtual machine's pointer: over all of the desktop.
                let (x0, y0, x1, y1) = self.desktop();
                let p = event.position_transformed((x1 - x0, y1 - y0).into());
                self.pointer_to(p.x + x0 as f64, p.y + y0 as f64);
            }
            InputEvent::DeviceAdded { mut device } => {
                set_up_device(&mut device);
                if device.has_capability(smithay::reexports::input::DeviceCapability::Keyboard) {
                    // A keyboard plugged in (or back after the screen was away)
                    // shows the locks as they are.
                    device.led_update(self.leds);
                    self.keyboards.retain(|k| *k != device);
                    self.keyboards.push(device);
                }
            }
            InputEvent::DeviceRemoved { device } => self.keyboards.retain(|k| *k != device),
            InputEvent::PointerButton { event } => self.button(event.button_code(), event.state() == ButtonState::Pressed),
            InputEvent::PointerAxis { event } => {
                let (v, h) = (Axis::Vertical, Axis::Horizontal);
                self.axis(event.source(), (event.amount_v120(v), event.amount(v)), (event.amount_v120(h), event.amount(h)));
            }
            InputEvent::Keyboard { event } => self.key(event.key_code(), event.state() == KeyState::Pressed),
            // Swipes and pinches with three or more fingers are the scene's, by
            // name: `swipe3_down`, `swipe4_left`, `pinch3_in`… (two are the
            // programs' scrolling). One it does not declare does nothing.
            InputEvent::GestureSwipeBegin { event } => self.swipe = Some((event.fingers(), 0.0, 0.0)),
            InputEvent::GestureSwipeUpdate { event } => {
                if let Some(s) = &mut self.swipe {
                    s.1 += event.delta_x();
                    s.2 += event.delta_y();
                }
            }
            InputEvent::GestureSwipeEnd { event } => {
                if let Some((fingers, dx, dy)) = self.swipe.take() {
                    if !event.cancelled() && fingers >= 3 && dx.abs().max(dy.abs()) > 60.0 {
                        let way = if dx.abs() > dy.abs() { if dx > 0.0 { "right" } else { "left" } } else if dy > 0.0 { "down" } else { "up" };
                        self.gesture(format!("swipe{fingers}_{way}"));
                    }
                }
            }
            InputEvent::GesturePinchBegin { event } => {
                // Two fingers are the program's under the pointer (a browser's zoom);
                // three or more, the scene's.
                self.pinch_to_program = event.fingers() < 3 && !layers::locked();
                if self.pinch_to_program {
                    layers::tell(ToLayers::Gesture(Gesture::PinchBegin { fingers: event.fingers() }));
                }
                self.pinch = Some((event.fingers(), 1.0))
            }
            InputEvent::GesturePinchUpdate { event } => {
                if self.pinch_to_program {
                    layers::tell(ToLayers::Gesture(Gesture::PinchUpdate { dx: event.delta_x(), dy: event.delta_y(), scale: event.scale(), rotation: event.rotation() }));
                }
                if let Some(p) = &mut self.pinch {
                    p.1 = event.scale();
                }
            }
            // A finger held on the touchpad: the program stops its kinetic scrolling.
            InputEvent::GestureHoldBegin { event } if !layers::locked() => layers::tell(ToLayers::Gesture(Gesture::HoldBegin { fingers: event.fingers() })),
            InputEvent::GestureHoldEnd { event } if !layers::locked() => layers::tell(ToLayers::Gesture(Gesture::HoldEnd { cancelled: event.cancelled() })),
            InputEvent::GesturePinchEnd { event } => {
                if std::mem::take(&mut self.pinch_to_program) {
                    layers::tell(ToLayers::Gesture(Gesture::PinchEnd { cancelled: event.cancelled() }));
                }
                if let Some((fingers, scale)) = self.pinch.take() {
                    if !event.cancelled() && fingers >= 3 && !(0.8..=1.25).contains(&scale) {
                        self.gesture(format!("pinch{fingers}_{}", if scale < 1.0 { "in" } else { "out" }));
                    }
                }
            }
            _ => {}
        }
    }

    /// Every keyboard's lock lights as the keymap has them: one state for all
    /// the keyboards, so Caps Lock pressed on one lights it on the others too.
    fn light_locks(&mut self) {
        let leds = lit_locks(&self.keymap);
        if leds != self.leds {
            self.leds = leds;
            for k in &mut self.keyboards {
                k.led_update(leds);
            }
        }
    }

    fn key(&mut self, code: xkb::Keycode, down: bool) {
        let sym = self.keymap.key_get_one_sym(code);
        let name = xkb::keysym_get_name(sym);
        let typed = if down { Some(self.keymap.key_get_utf8(code)).filter(|t| !t.is_empty() && !t.chars().any(char::is_control)) } else { None };
        let active = |s: &xkb::State, m: &str| s.mod_name_is_active(m, xkb::STATE_MODS_EFFECTIVE);
        let mods = Mods { ctrl: active(&self.keymap, xkb::MOD_NAME_CTRL), alt: active(&self.keymap, xkb::MOD_NAME_ALT), shift: active(&self.keymap, xkb::MOD_NAME_SHIFT), logo: active(&self.keymap, xkb::MOD_NAME_LOGO) };
        self.keymap.update_key(code, if down { xkb::KeyDirection::Down } else { xkb::KeyDirection::Up });
        let locked = |s: &xkb::State, m: &str| s.mod_name_is_active(m, xkb::STATE_MODS_LOCKED);
        self.route.locks(locked(&self.keymap, xkb::MOD_NAME_CAPS), locked(&self.keymap, xkb::MOD_NAME_NUM));
        self.light_locks();
        let evdev = code.raw().saturating_sub(8);
        if down {
            // The way out, whatever the scene is doing.
            if mods.ctrl && mods.alt && name == "BackSpace" {
                self.quit = true;
                return;
            }
            // Ctrl+Alt+F1…F12: the keymap already says it as «switch to VT n».
            if let Some(vt) = name.strip_prefix("XF86Switch_VT_").and_then(|n| n.parse::<i32>().ok()) {
                if let Err(e) = self.session.change_vt(vt) {
                    eprintln!("session · could not go to TTY {vt}: {e:?}");
                }
                return;
            }
        }
        // The key's own symbol, as if nothing were held (for the bindings).
        let km = self.keymap.get_keymap();
        let base = km.key_get_syms_by_level(code, self.keymap.key_get_layout(code), 0).first().map(|s| xkb::keysym_get_name(*s));
        let screens = self.screens();
        self.route.key(&screens, &name, base.as_deref(), typed, mods, evdev, down);
        // Held, it acts again: after the keyboard's delay, at its rate.
        if let Some(held) = self.route.take_new_repeat() {
            let (rate, delay) = config::get().repeat();
            let every = Duration::from_millis((1000 / rate).max(1) as u64);
            let _ = self.handle.insert_source(smithay::reexports::calloop::timer::Timer::from_duration(Duration::from_millis(delay as u64)), move |_, _, state: &mut State| {
                if state.route.repeat(held) {
                    smithay::reexports::calloop::timer::TimeoutAction::ToDuration(every)
                } else {
                    smithay::reexports::calloop::timer::TimeoutAction::Drop
                }
            });
        }
    }

    /// Someone is there: the compositor tells whoever watches for idleness
    /// (not more than a few times a second).
    fn touched(&mut self) {
        person_seen();
        self.activity();
    }

    /// Something used the machine (a person, or a program's virtual input): it is not idle.
    fn activity(&mut self) {
        self.last_input = std::time::Instant::now();
        // Dark for lack of input: any input lights them again.
        if self.dark_for_idle {
            self.dark_for_idle = false;
            self.power(None, true);
        }
        if self.last_touch.elapsed() > Duration::from_millis(200) {
            self.last_touch = std::time::Instant::now();
            layers::tell(ToLayers::Activity);
        }
    }

    /// A monitor's colour ramps, a program's (red, green and blue, one after
    /// the other) or, with none, its own back: straight, as the card has them
    /// when nobody changed them.
    fn gamma(&mut self, which: usize, ramps: Option<Vec<u16>>) {
        let Some(m) = self.monitors.get_mut(which) else { return };
        let (Some(crtc), n) = (m.crtc, m.gamma as usize) else { return };
        if n == 0 {
            return;
        }
        let tinted = ramps.as_ref().is_some_and(|r| r.len() == 3 * n);
        if let Some(prop) = m.lut {
            // A table of red, green, blue and a spare, sixteen bits each; with none
            // (0), the card's straight one.
            let blob = match ramps.filter(|r| r.len() == 3 * n) {
                Some(r) => {
                    let table: Vec<u8> = (0..n).flat_map(|i| [r[i], r[n + i], r[2 * n + i], 0]).flat_map(u16::to_ne_bytes).collect();
                    match card_blob(&self.drm, &table) {
                        Ok(b) => b,
                        Err(e) => {
                            eprintln!("session · {}: its colour table could not be made: {e}", m.name);
                            return;
                        }
                    }
                }
                None => 0,
            };
            if let Err(e) = self.drm.set_property(crtc, prop, blob as u64) {
                eprintln!("session · {}: its colour ramps could not be set: {e}", m.name);
                if blob != 0 {
                    let _ = self.drm.destroy_property_blob(blob as u64);
                }
                return;
            }
            if m.lut_blob != 0 {
                let _ = self.drm.destroy_property_blob(m.lut_blob as u64);
            }
            m.lut_blob = blob;
        } else {
            let ramps = ramps.filter(|r| r.len() == 3 * n).unwrap_or_else(|| straight_ramps(n));
            if let Err(e) = self.drm.set_gamma(crtc, &ramps[..n], &ramps[n..2 * n], &ramps[2 * n..]) {
                eprintln!("session · {}: its colour ramps could not be set: {e}", m.name);
                return;
            }
        }
        if tinted != m.tinted {
            m.tinted = tinted;
            println!("session · {}: {}", m.name, if tinted { "a program sets its colour ramps" } else { "its own colour ramps back" });
        }
    }

    /// Monitors on or off (all, if none is said): off, dark (DPMS) and not
    /// put together; on, lit and put together again from the start.
    fn power(&mut self, which: Option<usize>, on: bool) {
        for (k, m) in self.monitors.iter_mut().enumerate() {
            // (The phone's goes on while the phone is there: someone reading
            // on it touches nothing for a while.)
            if which.is_some_and(|w| w != k) || m.on == on || (m.crtc.is_none() && !on) {
                continue;
            }
            m.on = on;
            if let Some((conn, (h, _))) = m.connector.and_then(|c| Some((c, property(&self.drm, c, "DPMS")?))) {
                // 0 on, 3 off.
                if let Err(e) = self.drm.set_property(conn, h, if on { 0 } else { 3 }) {
                    eprintln!("session · {}: could not turn it {}: {e}", m.name, if on { "on" } else { "off" });
                }
            }
            println!("session · {} {}", m.name, if on { "on" } else { "off" });
            let mut st = m.screen.0.lock().unwrap();
            if on {
                st.paused = false;
                st.anew = true;
                st.dirty = true;
                st.changed_all = true;
            } else {
                st.paused = true;
                st.idle = true;
                m.flips.lock().unwrap().pending = None;
            }
            drop(st);
            m.screen.1.notify_all();
        }
        layers::set_powered(self.monitors.iter().map(|m| m.on).collect());
        layers::tell(ToLayers::Power);
        if on {
            self.shown = None;
            self.show_cursor();
            let _ = self.to_render.send(ToRender::Repaint);
        }
    }

    /// Once a second: dark after `idle off-after` seconds without input,
    /// unless a program keeps the screen awake or `pleamar-wm idle hold` was said.
    fn idle_check(&mut self) {
        let Some(secs) = config::get().off_after else { return };
        if !self.dark_for_idle && !layers::inhibited() && !config::idle_hold_path().exists() && self.last_input.elapsed() > Duration::from_secs(secs) && self.monitors.iter().any(|m| m.on) {
            println!("session · {secs} s without input: the monitors go dark");
            self.dark_for_idle = true;
            self.power(None, false);
        }
    }

    /// A touchpad gesture, to the scene as the event of that name.
    fn gesture(&self, name: String) {
        if layers::locked() {
            return;
        }
        println!("session · gesture {name}");
        // Bound in keys.conf, its action; if not, the scene's event of that name.
        match crate::keys::get().gesture(&name) {
            Some(action) => self.route.perform(action),
            None => {
                let _ = self.to_render.send(ToRender::ExternalSignal(pleamar::scene::intern(&name), None));
            }
        }
    }
}

/// The person is here: `person-seen` says when (seconds since 1970), at most
/// every ten seconds, for whoever wants to know if they are away (the remote's
/// notices to the phone, push.rs).
fn person_seen() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static WRITTEN: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    if now.saturating_sub(WRITTEN.load(Ordering::Relaxed)) < 10 {
        return;
    }
    WRITTEN.store(now, Ordering::Relaxed);
    let run = std::env::var("XDG_RUNTIME_DIR").ok().filter(|d| !d.is_empty()).unwrap_or_else(|| "/tmp".into());
    let dir = format!("{run}/pleamar");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(format!("{dir}/person-seen"), now.to_string());
}

/// A mouse or a touchpad as the configuration says: its acceleration and
/// speed, and on a touchpad, tapping, natural scrolling and ignoring it while
/// typing.
/// The lock lights a keymap's state has on.
fn lit_locks(st: &xkb::State) -> smithay::reexports::input::Led {
    use smithay::reexports::input::Led;
    let mut leds = Led::empty();
    for (name, led) in [(xkb::LED_NAME_CAPS, Led::CAPSLOCK), (xkb::LED_NAME_NUM, Led::NUMLOCK), (xkb::LED_NAME_SCROLL, Led::SCROLLLOCK)] {
        if st.led_name_is_active(name) {
            leds |= led;
        }
    }
    leds
}

fn set_up_device(device: &mut smithay::reexports::input::Device) {
    use smithay::reexports::input::{AccelProfile, DeviceCapability};
    if !device.has_capability(DeviceCapability::Pointer) {
        return;
    }
    let touchpad = device.config_tap_finger_count() > 0;
    let c = config::get();
    let p = if touchpad { &c.touchpad } else { &c.pointer };
    match p.accel.as_deref() {
        Some("flat") => {
            let _ = device.config_accel_set_profile(AccelProfile::Flat);
        }
        Some("adaptive") => {
            let _ = device.config_accel_set_profile(AccelProfile::Adaptive);
        }
        _ => {}
    }
    if let Some(s) = p.speed {
        let _ = device.config_accel_set_speed(s.clamp(-1.0, 1.0));
    }
    if let Some(n) = p.natural {
        let _ = device.config_scroll_set_natural_scroll_enabled(n);
    }
    if touchpad {
        // Tapping on unless it is said otherwise, as most desktops do.
        let _ = device.config_tap_set_enabled(p.tap.unwrap_or(true));
        if let Some(d) = p.dwt {
            let _ = device.config_dwt_set_enabled(d);
        }
    }
    println!("session · {}: {}", device.name(), if touchpad { "a touchpad" } else { "a pointer" });
}

/// One frame of a picture of the cursor theme on the card: its buffer, its tip,
/// and how long it shows (milliseconds; a shape of one frame stays).
struct CursorFrame {
    bo: gbm::BufferObject<()>,
    hot: (i32, i32),
    delay: u32,
}

/// How many of the theme's pictures beyond the usual shapes stay on the card
/// (shapes and transitions; the last used).
const CURSOR_CACHE: usize = 24;

/// A cursor's picture as the card knows it: the buffer itself stays with the
/// session (`cursors`), which keeps it alive; this goes to the cursor thread.
#[derive(Clone, Copy)]
struct CursorImage {
    size: (u32, u32),
    format: smithay::reexports::drm::buffer::DrmFourcc,
    pitch: u32,
    handle: smithay::reexports::drm::buffer::Handle,
}

impl smithay::reexports::drm::buffer::Buffer for CursorImage {
    fn size(&self) -> (u32, u32) {
        self.size
    }
    fn format(&self) -> smithay::reexports::drm::buffer::DrmFourcc {
        self.format
    }
    fn pitch(&self) -> u32 {
        self.pitch
    }
    fn handle(&self) -> smithay::reexports::drm::buffer::Handle {
        self.handle
    }
}

/// What a monitor's cursor plane is to become: a new picture (with its tip), a new place.
#[derive(Default)]
struct CursorWant {
    image: Option<(CursorImage, (i32, i32))>,
    at: Option<(i32, i32)>,
}

/// The cursor plane, moved and changed from a thread of its own. Both are
/// calls to the card's driver that may wait for the monitor's next refresh
/// (NVIDIA's do): made from the loop that reads the mouse, a mouse that
/// speaks a thousand times a second —and a browser whose cursor changes on
/// every link— kept it behind (libinput: «lagging behind by 30 ms»), and with
/// it everything the loop does. Here the loop only leaves what it wants; the
/// thread takes the latest and does it, and what came in between is skipped.
struct CursorMover {
    wanted: Arc<(Mutex<std::collections::HashMap<crtc::Handle, CursorWant>>, std::sync::Condvar)>,
    /// Where each was last left, so a monitor the pointer is not on is not
    /// told again and again to hide it.
    sent: std::collections::HashMap<crtc::Handle, (i32, i32)>,
}

impl CursorMover {
    fn new(drm: DrmDeviceFd) -> CursorMover {
        let wanted: Arc<(Mutex<std::collections::HashMap<crtc::Handle, CursorWant>>, std::sync::Condvar)> = Arc::default();
        let shared = wanted.clone();
        let _ = std::thread::Builder::new().name("cursor".into()).spawn(move || {
            let (lock, cv) = &*shared;
            loop {
                let batch: Vec<(crtc::Handle, CursorWant)> = {
                    let mut w = lock.lock().unwrap();
                    while w.is_empty() {
                        w = cv.wait(w).unwrap();
                    }
                    w.drain().collect()
                };
                for (crtc, want) in batch {
                    if let Some((image, hot)) = want.image {
                        #[allow(deprecated)]
                        if let Err(e) = drm.set_cursor2(crtc, Some(&image), hot) {
                            eprintln!("session · no cursor ({e})");
                        }
                    }
                    if let Some(at) = want.at {
                        #[allow(deprecated)]
                        let _ = drm.move_cursor(crtc, at);
                    }
                }
            }
        });
        CursorMover { wanted, sent: Default::default() }
    }

    fn to(&mut self, crtc: crtc::Handle, at: (i32, i32)) {
        if self.sent.get(&crtc) == Some(&at) {
            return;
        }
        self.sent.insert(crtc, at);
        let (lock, cv) = &*self.wanted;
        lock.lock().unwrap().entry(crtc).or_default().at = Some(at);
        cv.notify_one();
    }

    fn shape(&mut self, crtc: crtc::Handle, image: CursorImage, hot: (i32, i32)) {
        let (lock, cv) = &*self.wanted;
        lock.lock().unwrap().entry(crtc).or_default().image = Some((image, hot));
        cv.notify_one();
    }
}

/// The threads a frame goes through —the input loop, the windows, the render,
/// each monitor's composing, the cursor— run ahead of the programs, as
/// Hyprland's do (round robin at priority 1). A browser loading a page keeps
/// every core busy, and a compositor at the same level as its threads waited
/// its turn in the middle of a frame: 15, 18, 25 ms where the frame had 6.
/// Only them, and never what they start (reset on fork): a program launched
/// from here runs as any other. The monitors' threads come when their first
/// frame does, so it looks again every couple of seconds.
fn keep_ahead() {
    let _ = std::thread::Builder::new().name("keep ahead".into()).spawn(|| {
        let ours = |name: &str| matches!(name, "pleamar-wm" | "render" | "windows" | "cursor") || name.starts_with("screen ");
        let mut done: std::collections::HashSet<i32> = Default::default();
        let mut told = false;
        loop {
            if let Ok(tasks) = std::fs::read_dir("/proc/self/task") {
                for t in tasks.flatten() {
                    let Some(tid) = t.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else { continue };
                    if done.contains(&tid) {
                        continue;
                    }
                    let name = std::fs::read_to_string(t.path().join("comm")).unwrap_or_default();
                    if !ours(name.trim()) {
                        continue;
                    }
                    let param = libc::sched_param { sched_priority: 1 };
                    // SAFETY: a thread of this process, by its id; the parameters are valid.
                    let r = unsafe { libc::sched_setscheduler(tid, libc::SCHED_RR | libc::SCHED_RESET_ON_FORK, &param) };
                    if r == 0 {
                        done.insert(tid);
                    } else if !told {
                        told = true;
                        eprintln!("session · the compositor's threads could not run ahead of the programs ({}): it may stutter under load", std::io::Error::last_os_error());
                    }
                }
            }
            if !told && !done.is_empty() {
                // Once is enough to say it.
                told = true;
                println!("session · the compositor's threads run ahead of the programs (round robin, priority 1)");
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{ask, asked, forget_kept, place_monitors, place_row, publish, Monitor, sdr_value, turned_point, vrr_at_first_frame, vrr_now_or_when_lit, Flips, Pin, Refused, ASKED_AT, ASKED_VRR};
    use crate::cursor_theme::transition_between;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// A shape change plays the theme's transition that way if it has one,
    /// else the one the other way round backwards, else none.
    #[test]
    fn transitions_play_either_way() {
        let theme = ["default-to-pointer", "pointer-to-text"];
        let has = |n: &str| theme.contains(&n);
        assert_eq!(transition_between("default", "pointer", has), Some(("default-to-pointer".into(), false)));
        assert_eq!(transition_between("pointer", "default", has), Some(("default-to-pointer".into(), true)));
        assert_eq!(transition_between("text", "pointer", has), Some(("pointer-to-text".into(), true)));
        assert_eq!(transition_between("default", "text", has), None);
    }

    /// `transform` goes the way wlroots' and Hyprland's does, anticlockwise: with
    /// 1, what is at the top left of the upright monitor is at the bottom left of
    /// the real one, and with 3 at its top right. (A real buffer is `h` wide and
    /// `w` tall when the upright monitor is `w` wide and `h` tall.)
    #[test]
    fn turns_go_anticlockwise() {
        let (w, h) = (1920.0, 1080.0);
        assert_eq!(turned_point(0, (0.0, 0.0), (w, h)), (0.0, 0.0));
        assert_eq!(turned_point(1, (0.0, 0.0), (w, h)), (0.0, w), "1: top left to bottom left");
        assert_eq!(turned_point(1, (w, 0.0), (w, h)), (0.0, 0.0), "1: top right to top left");
        assert_eq!(turned_point(2, (0.0, 0.0), (w, h)), (w, h), "2: top left to bottom right");
        assert_eq!(turned_point(3, (0.0, 0.0), (w, h)), (h, 0.0), "3: top left to top right");
        assert_eq!(turned_point(3, (w, 0.0), (w, h)), (h, w), "3: top right to bottom right");
    }

    /// A quarter one way and a quarter the other bring a point home.
    #[test]
    fn opposite_turns_cancel() {
        let (w, h) = (1920.0, 1080.0);
        let p = (300.0, 200.0);
        let there = turned_point(1, p, (w, h));
        assert_eq!(turned_point(3, there, (h, w)), p);
        let there = turned_point(3, p, (w, h));
        assert_eq!(turned_point(1, there, (h, w)), p);
    }

    /// What nvidia-drm left on an HDMI TV after Hyprland: BT2020_RGB and a
    /// metadata blob. Both go back; what is already SDR is not written again.
    #[test]
    fn sdr_resets_what_was_left() {
        let colorspace: Vec<(u64, String)> = [(0, "Default"), (9, "BT2020_RGB"), (10, "BT2020_YCC")].map(|(v, n)| (v, n.to_owned())).to_vec();
        assert_eq!(sdr_value("Colorspace", 9, &colorspace), Some(0));
        assert_eq!(sdr_value("Colorspace", 0, &colorspace), None);
        assert_eq!(sdr_value("HDR_OUTPUT_METADATA", 1234, &[]), Some(0));
        assert_eq!(sdr_value("HDR_OUTPUT_METADATA", 0, &[]), None);
    }

    /// A `Colorspace` with no `Default` is left alone, not given a guess.
    #[test]
    fn sdr_guesses_nothing() {
        let odd: Vec<(u64, String)> = vec![(9, "BT2020_RGB".to_owned())];
        assert_eq!(sdr_value("Colorspace", 9, &odd), None);
        assert_eq!(sdr_value("max bpc", 12, &[]), None);
    }

    /// A wish for a monitor not lit yet is kept for its first frame, and one
    /// for a lit monitor is done now and kept for the next time it is set.
    #[test]
    fn vrr_waits_for_the_first_frame_or_is_done() {
        let flips: Mutex<Flips> = Default::default();
        assert_eq!(vrr_now_or_when_lit(&flips, "TEST-A", true, || panic!("not lit: nothing to write")), Ok("TEST-A: variable refresh on once it lights".to_owned()));
        assert_eq!(asked(&ASKED_VRR, "TEST-A"), Some(true));
        flips.lock().unwrap().set = true;
        assert_eq!(vrr_now_or_when_lit(&flips, "TEST-A", false, || Ok("written".to_owned())), Ok("written".to_owned()));
        assert_eq!(asked(&ASKED_VRR, "TEST-A"), Some(false));
        // Refused by the card: not kept.
        assert!(vrr_now_or_when_lit(&flips, "TEST-A", true, || Err("refused".to_owned())).is_err());
        assert_eq!(asked(&ASKED_VRR, "TEST-A"), Some(false));
    }

    /// The first frame, as `DrmOutput::show` takes it (the lock, `set`, then
    /// the wish), racing a wish for that monitor: whichever goes first, the
    /// wish is either written by the wish's side or read by the frame's.
    #[test]
    fn a_first_frame_racing_a_wish_does_not_lose_it() {
        for k in 0..200 {
            let name = format!("TEST-RACE-{k}");
            let flips: Arc<Mutex<Flips>> = Default::default();
            let (f2, n2) = (flips.clone(), name.clone());
            let frame = std::thread::spawn(move || {
                let mut f = f2.lock().unwrap();
                f.set = true;
                asked(&ASKED_VRR, &n2) == Some(true)
            });
            let written = std::sync::atomic::AtomicBool::new(false);
            vrr_now_or_when_lit(&flips, &name, true, || {
                written.store(true, std::sync::atomic::Ordering::Relaxed);
                Ok(String::new())
            })
            .unwrap();
            let read_at_first_frame = frame.join().unwrap();
            assert!(written.into_inner() || read_at_first_frame, "{name}: the wish was neither written nor read");
        }
    }

    /// Off is written at the first frame too, asked or on the monitor's
    /// line: a CRTC lit with VRR before keeps VRR_ENABLED at 1 otherwise.
    #[test]
    fn vrr_off_is_written_at_the_first_frame() {
        assert_eq!(vrr_at_first_frame(Some(false), Some(true)), Some(false));
        assert_eq!(vrr_at_first_frame(None, Some(false)), Some(false));
        assert_eq!(vrr_at_first_frame(Some(true), None), Some(true));
        assert_eq!(vrr_at_first_frame(None, None), None);
        // And what that writes on a CRTC left at 1 by whoever was before.
        assert_eq!(crate::output::vrr_change("DP-3", Some(1), Some(1), false), Ok(Some(0)));
        assert_eq!(crate::output::vrr_change("DP-3", None, Some(1), false), Ok(Some(0)));
    }

    /// Two held on the same place: the firmer stays, the other joins the row
    /// after the held ones, never on top.
    #[test]
    fn a_place_already_taken_joins_the_row() {
        let w = (1920, 1080);
        let at = |x, y, pin| Some(((x, y), pin));
        assert_eq!(place_row(&[(w, None), (w, None)]), vec![(0, 0), (1920, 0)]);
        assert_eq!(place_row(&[(w, at(0, 0, Pin::Kept)), (w, at(0, 0, Pin::Asked))]), vec![(1920, 0), (0, 0)]);
        assert_eq!(place_row(&[(w, at(0, 0, Pin::Configured)), (w, at(500, 0, Pin::Kept)), (w, None)]), vec![(0, 0), (1920, 0), (3840, 0)]);
        assert_eq!(place_row(&[(w, at(0, 1080, Pin::Asked)), (w, None)]), vec![(0, 1080), (1920, 0)]);
    }

    /// B kept where it was when A moved, B unplugged: plugged in again it is
    /// placed as any new one; A's asked place stays.
    #[test]
    fn a_kept_place_goes_with_its_monitor() {
        ask(&ASKED_AT, "TEST-PIN-A", ((0, 1080), true));
        ask(&ASKED_AT, "TEST-PIN-B", ((0, 0), false));
        forget_kept(&["TEST-PIN-A"]);
        assert_eq!(asked(&ASKED_AT, "TEST-PIN-B"), None);
        forget_kept(&[]);
        assert_eq!(asked(&ASKED_AT, "TEST-PIN-A"), Some(((0, 1080), true)));
    }

    /// Buffers the card refuses are asked for again a second later, however
    /// many times it does, and said only the first (a monitor stayed black
    /// for good after one refusal).
    #[test]
    fn refused_buffers_are_asked_for_again() {
        let start = Instant::now();
        let mut r = Refused::default();
        assert!(!r.wait(start));
        assert!(r.again(start));
        for k in 1..5 {
            let then = start + Refused::WAIT * k;
            assert!(r.wait(then - Duration::from_millis(1)));
            assert!(!r.wait(then));
            assert!(!r.again(then));
        }
    }

    /// No screen: nothing is drawn in these tests.
    use pleamar::wgpu;
    struct Nowhere;
    impl crate::screen::Output for Nowhere {
        fn buffer(&mut self, _: &wgpu::Device, _: &[u64]) -> Option<(usize, wgpu::Texture)> {
            None
        }
        fn show(&mut self, _: usize, _: pleamar::Sent, _: &wgpu::Device, _: &wgpu::Queue, _: bool) -> bool {
            false
        }
    }

    fn monitor(name: &str, crtc: u32, on: bool, x: i32) -> Monitor {
        let crtc = smithay::reexports::drm::control::crtc::Handle::from(std::num::NonZeroU32::new(crtc).unwrap());
        let screen = crate::screen::screen(name.into(), (1920, 1080), Box::new(Nowhere));
        Monitor { name: name.into(), crtc: Some(crtc), connector: None, on, size: (1920, 1080), turn: 0, x, y: 0, scale: 1.0, screen, flips: Arc::new(Mutex::new(Flips::default())), mhz: 60000, gamma: 0, tinted: false, lut: None, lut_blob: 0, mode: None, modes: Vec::new(), mm: (0, 0) }
    }

    /// The right one dark, then moved left of the other: once re-sorted, the
    /// dark one is first, and what is read by index says so.
    #[test]
    fn being_off_follows_a_monitor_to_its_new_place() {
        let mut monitors = vec![monitor("TEST-POW-A", 1, true, 0), monitor("TEST-POW-B", 2, false, 1920)];
        ask(&ASKED_AT, "TEST-POW-B", ((-1920, 0), true));
        place_monitors(&mut monitors);
        publish(&monitors);
        assert_eq!(monitors.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["TEST-POW-B", "TEST-POW-A"]);
        assert!(!crate::layers::powered(0));
        assert!(crate::layers::powered(1));
        ASKED_AT.lock().unwrap().retain(|(n, _)| !n.starts_with("TEST-POW"));
    }

    /// Caps Lock and Num Lock light their keyboard's LED from the keymap's own
    /// indicators, on when locked and off when pressed again (#43).
    #[test]
    fn the_locks_light_their_leds() {
        use smithay::reexports::input::Led;
        use xkbcommon::xkb;
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let map = xkb::Keymap::new_from_names(&ctx, "evdev", "pc105", "us", "", None, xkb::KEYMAP_COMPILE_NO_FLAGS).expect("the us keymap");
        let mut st = xkb::State::new(&map);
        let lit = |st: &xkb::State| super::lit_locks(st);
        let tap = |st: &mut xkb::State, code: u32| {
            st.update_key(code.into(), xkb::KeyDirection::Down);
            st.update_key(code.into(), xkb::KeyDirection::Up);
        };
        assert_eq!(lit(&st), Led::empty());
        tap(&mut st, 66); // Caps Lock
        assert_eq!(lit(&st), Led::CAPSLOCK);
        tap(&mut st, 77); // Num Lock
        assert_eq!(lit(&st), Led::CAPSLOCK | Led::NUMLOCK);
        tap(&mut st, 66);
        assert_eq!(lit(&st), Led::NUMLOCK);
    }
}
