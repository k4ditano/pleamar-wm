//! A monitor of pleamar-wm's own session, and what is shown on it: the
//! surfaces of the scene —the scene's own, and the named ones: a bar, a
//! corner, a panel— each painted by the render in textures of its own, and
//! put together here, in their places and in the order of their levels, into
//! the buffer that goes to the screen. What layer-shell and the compositor
//! underneath did, done by hand.
//!
//! Each surface paints on its own (and only where something changed); the
//! monitor is put together at most once per refresh, on a thread of its own,
//! when something new has been painted. Where it ends up —the card's buffers
//! with page flips, or textures for a picture with no screen— is its `Output`.

use crate::layers::{self, ClientLayer, ToLayers};
use crate::scanout;
use pleamar::scene::{Cursor, Keyboard, Level, PieceContent, Surface, SurfaceAnchor, ToRender};
use pleamar::wgpu;
use pleamar::{Frames, PlatformWindow};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use smithay::backend::allocator::dmabuf::Dmabuf;

/// Where a monitor's frames end up.
pub trait Output: Send {
    /// A buffer to put the next frame together in, and which one; none if all
    /// are still on screen or on their way.
    fn buffer(&mut self, device: &wgpu::Device, modifiers: &[u64]) -> Option<(usize, wgpu::Texture)>;
    /// Show that one once `done` has been done. Whether a flip is now on its
    /// way —its landing will be told— or it is already shown.
    fn show(&mut self, which: usize, done: pleamar::Sent, device: &wgpu::Device, queue: &wgpu::Queue, anew: bool) -> bool;
    /// Direct scanout (`scanout.rs`): the formats and layouts its primary plane
    /// takes; none, a monitor that cannot show a program's buffer itself.
    fn plane_formats(&mut self) -> Vec<(u32, u64)> {
        Vec::new()
    }
    /// Whether the card would show that program's buffer, read as `format`,
    /// on the primary plane (an atomic commit with `TEST_ONLY`).
    fn test_direct(&mut self, _number: u64, _d: &Dmabuf, _format: u32) -> Result<(), String> {
        Err("this monitor does not show a program's buffer itself".to_owned())
    }
    /// Flip to that program's buffer. Whether the flip is on its way (false: one
    /// is still on its way, try again when it lands).
    fn show_direct(&mut self, _number: u64, _d: &Dmabuf, _format: u32) -> Result<bool, String> {
        Err("this monitor does not show a program's buffer itself".to_owned())
    }
}

/// A monitor standing on its side (or upside down): everything is put
/// together upright, in a buffer of the size the monitor has once turned,
/// and turned into the real one at the end. One more pass, and only on that
/// monitor; nothing before it knows the monitor is turned. `turn` in quarter
/// turns, the way wlroots' and Hyprland's `transform` goes (anticlockwise): 1
/// puts what is upright's top left corner in the real buffer's bottom left.
pub struct Turned {
    inner: Box<dyn Output>,
    turn: u8,
    /// Its size upright, as everything else sees it.
    size: (u32, u32),
    /// One upright buffer for each of the real ones: each keeps what it had,
    /// so only what changed is put together again, as on any monitor.
    upright: Vec<Option<(wgpu::Texture, wgpu::Texture)>>,
    pass: Option<(wgpu::RenderPipeline, wgpu::Sampler, wgpu::Buffer)>,
}

impl Turned {
    /// `size`: the monitor's own, as its mode says; what is put together is
    /// that turned, if the turn is a quarter or three.
    pub fn new(inner: Box<dyn Output>, turn: u8, size: (u32, u32)) -> Turned {
        let size = if turn % 2 == 1 { (size.1, size.0) } else { size };
        Turned { inner, turn: turn % 4, size, upright: Vec::new(), pass: None }
    }
}

/// From the real buffer's point to the upright one's, in 0..1.
const TURN: &str = "
struct Turn { turn: u32, _a: u32, _b: u32, _c: u32 };
@group(0) @binding(0) var upright: texture_2d<f32>;
@group(0) @binding(1) var nearest: sampler;
@group(0) @binding(2) var<uniform> t: Turn;
struct Out { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> };
@vertex
fn vs(@builtin(vertex_index) v: u32) -> Out {
    let p = vec2<f32>(f32((v << 1u) & 2u), f32(v & 2u));
    var o: Out;
    o.pos = vec4<f32>(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0);
    o.uv = p;
    return o;
}
@fragment
fn fs(o: Out) -> @location(0) vec4<f32> {
    let u = o.uv.x;
    let v = o.uv.y;
    var q = vec2<f32>(u, v);
    if (t.turn == 1u) { q = vec2<f32>(1.0 - v, u); }
    if (t.turn == 2u) { q = vec2<f32>(1.0 - u, 1.0 - v); }
    if (t.turn == 3u) { q = vec2<f32>(v, 1.0 - u); }
    return textureSampleLevel(upright, nearest, q, 0.0);
}
";

impl Output for Turned {
    fn buffer(&mut self, device: &wgpu::Device, modifiers: &[u64]) -> Option<(usize, wgpu::Texture)> {
        let (which, real) = self.inner.buffer(device, modifiers)?;
        if self.upright.len() <= which {
            self.upright.resize_with(which + 1, || None);
        }
        // A new real buffer (the monitor was set up again): a new upright one too.
        let stale = self.upright[which].as_ref().is_none_or(|(_, r)| *r != real);
        if stale {
            let up = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("upright monitor"),
                size: wgpu::Extent3d { width: self.size.0, height: self.size.1, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Bgra8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            self.upright[which] = Some((up, real.clone()));
        }
        let (up, _) = self.upright[which].as_ref()?;
        Some((which, up.clone()))
    }

    fn show(&mut self, which: usize, done: pleamar::Sent, device: &wgpu::Device, queue: &wgpu::Queue, anew: bool) -> bool {
        let Some((up, real)) = self.upright.get(which).and_then(|u| u.clone()) else { return self.inner.show(which, done, device, queue, anew) };
        let (pipeline, sampler, uniform) = self.pass.get_or_insert_with(|| {
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("turn"), source: wgpu::ShaderSource::Wgsl(TURN.into()) });
            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("turn"),
                layout: None,
                vertex: wgpu::VertexState { module: &module, entry_point: Some("vs"), compilation_options: Default::default(), buffers: &[] },
                primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fs"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState { format: wgpu::TextureFormat::Bgra8Unorm, blend: None, write_mask: wgpu::ColorWrites::ALL })],
                }),
                multiview_mask: None,
                cache: None,
            });
            let sampler = device.create_sampler(&wgpu::SamplerDescriptor { mag_filter: wgpu::FilterMode::Nearest, min_filter: wgpu::FilterMode::Nearest, ..Default::default() });
            let uniform = device.create_buffer(&wgpu::BufferDescriptor { label: None, size: 16, usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
            (pipeline, sampler, uniform)
        });
        queue.write_buffer(uniform, 0, &[self.turn as u32, 0, 0, 0].iter().flat_map(|v: &u32| v.to_ne_bytes()).collect::<Vec<u8>>());
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&up.create_view(&Default::default())) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(sampler) },
                wgpu::BindGroupEntry { binding: 2, resource: uniform.as_entire_binding() },
            ],
        });
        let view = real.create_view(&Default::default());
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("turn"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &view, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store } })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rp.set_pipeline(pipeline);
            rp.set_bind_group(0, &group, &[]);
            rp.draw(0..3, 0..1);
        }
        drop(done);
        queue.submit(Some(encoder.finish()));
        self.inner.show(which, pleamar::Sent::after(queue), device, queue, anew)
    }
}

/// One surface of the scene on a monitor.
pub struct Layer {
    pub sheet: u32,
    pub surface: usize,
    /// Where it looks from in the scene's plane.
    pub origin: (f32, f32),
    /// Where it is on the monitor: x, y, width, height, in its pixels.
    pub rect: [i32; 4],
    /// Its size in the scene's units, and how many pixels each is (the
    /// monitor's scale): the render paints `units` × `scale` pixels.
    pub units: (u32, u32),
    pub scale: f32,
    pub level: Level,
    pub main: bool,
    pub anchor: SurfaceAnchor,
    pub margin: [i32; 4],
    /// The last frame it painted.
    pub latest: Option<wgpu::Texture>,
    /// Where it takes the pointer, from its corner (its zones).
    pub region: Vec<[i32; 4]>,
    /// Of those, the zones that yield (`yields:`): a widget on the desktop under them gets the press first.
    pub yielding: Vec<[i32; 4]>,
    /// `captures: hidden`: on the monitor, not in the pictures taken of it.
    pub unshared: bool,
}

pub struct ScreenState {
    pub name: String,
    pub size: (u32, u32),
    pub layers: Vec<Layer>,
    /// Something new has been painted since the last time it was put together.
    pub dirty: bool,
    /// No flip on its way.
    pub idle: bool,
    pub paused: bool,
    /// Back from another TTY: the monitor has to be given its mode again.
    pub anew: bool,
    /// The sheets whose new frame goes with the next flip, and the ones
    /// waiting for the flip on its way to land.
    pub fresh: Vec<u32>,
    pub on_flip: Vec<u32>,
    pub modifiers: Vec<u64>,
    /// The programs' surfaces on it (layer-shell): Marea, a bar, a wallpaper.
    pub clients: Vec<ClientLayer>,
    /// The programs' buffers it read the last time it was put together: lent
    /// until it no longer shows them.
    pub held: Vec<u64>,
    /// Buffers the programs destroyed, to drop what was kept of them.
    pub forget: Vec<u64>,
    /// What has changed on it since it was last put together, on the monitor
    /// (x, y, w, h); `changed_all` when all of it may have.
    /// And whose each change is (0, the scene's).
    pub changed: Vec<([i32; 4], u64)>,
    pub changed_all: bool,
    /// Pictures programs asked for: which, and of what piece.
    /// With `true`, not before something in that piece changes.
    /// And the program that asked: its own changes do not count for it.
    pub captures: Vec<(u64, [i32; 4], bool, u64)>,
    /// Programs' surfaces to read back on their own (`layers::read_clients`).
    pub reads: Vec<(Vec<u64>, Sender<Vec<layers::ClientPicture>>)>,
    output: Option<Box<dyn Output>>,
    pub quit: bool,
    /// Whether the one that puts it together is running: started with the
    /// first frame, and gone after `quit`.
    running: bool,
    /// A window is fullscreen on this monitor: other programs' bars (their
    /// `top` layer) are not shown over it, as on any desktop.
    pub fullscreen: bool,
    /// Direct scanout (`scanout.rs`), only ever used with it on.
    pub direct: Direct,
}

/// What a monitor knows of showing a program's buffer itself.
#[derive(Default)]
pub struct Direct {
    /// The formats and layouts its primary plane takes (none: it cannot).
    pub plane: Vec<(u32, u64)>,
    /// The buffer it shows now instead of a frame put together.
    pub now: Option<(scanout::Plan, String)>,
    /// One to try on the card before going straight (`TEST_ONLY`), and what
    /// the card said of each format and layout tried.
    pub test: Option<scanout::Plan>,
    pub tested: Vec<((u32, u64), Result<(), String>)>,
    /// The last one flipped to.
    pub shown: Option<u64>,
    /// Left from the monitor's side: the scene's frame is stale until the render paints one.
    pub stale: bool,
    pub said: scanout::Said,
}

impl ScreenState {
    /// Something changed there. Only putting the monitor together reads these,
    /// and an off monitor (DPMS, another TTY) is not put together: past a few
    /// hundred, «all of it» says the same, and the list stops growing all night.
    pub fn note_change(&mut self, rect: [i32; 4], owner: u64) {
        if self.changed_all {
            return;
        }
        if self.changed.len() >= 512 {
            self.changed.clear();
            self.changed_all = true;
            return;
        }
        self.changed.push((rect, owner));
    }
}

pub type Screen = Arc<(Mutex<ScreenState>, Condvar)>;

pub fn screen(name: String, size: (u32, u32), mut output: Box<dyn Output>) -> Screen {
    // What its plane takes is only asked with direct scanout on: off, nothing changes.
    let direct = Direct { plane: if crate::scanout::asked() { output.plane_formats() } else { Vec::new() }, ..Default::default() };
    if crate::scanout::asked() {
        if direct.plane.is_empty() {
            println!("scanout · {name}: this monitor cannot show a program's buffer itself (turned, headless, or its card does not say what its plane takes)");
        } else {
            println!("scanout · {name}: its primary plane takes {} formats and layouts", direct.plane.len());
        }
    }
    Arc::new((
        Mutex::new(ScreenState { name, size, layers: Vec::new(), dirty: false, idle: true, paused: false, anew: true, fresh: Vec::new(), on_flip: Vec::new(), modifiers: Vec::new(), clients: Vec::new(), held: Vec::new(), forget: Vec::new(), changed: Vec::new(), changed_all: true, captures: Vec::new(), reads: Vec::new(), output: Some(output), quit: false, running: false, fullscreen: false, direct }),
        Condvar::new(),
    ))
}

/// What would show a screen that has not shown a frame yet: taken out of it.
pub fn take_output(screen: &Screen) -> Option<Box<dyn Output>> {
    screen.0.lock().unwrap().output.take()
}

/// The one that puts it together told to stop, and waited for (a second at
/// most; `running` says whether it did). What shows it is back in the screen then.
fn stop_locked(screen: &Screen) -> std::sync::MutexGuard<'_, ScreenState> {
    let (lock, cv) = &**screen;
    let mut st = lock.lock().unwrap();
    st.quit = true;
    cv.notify_all();
    cv.wait_timeout_while(st, Duration::from_secs(1), |st| st.running).unwrap().0
}

/// A monitor that is gone: nothing is put together for it any more, and what
/// showed it is given back, for the controller to be let go of before its
/// buffers are. None if it did not stop in time: it goes with the screen.
pub fn stop(screen: &Screen) -> Option<Box<dyn Output>> {
    stop_locked(screen).output.take()
}

/// The same monitor driven another way (a new mode, scale or turn): the one
/// that puts it together stops, and what shows it is replaced, at its new
/// size; the next frame starts another. It stays the same screen, with the
/// programs' surfaces on it: a bar on a monitor whose mode changed is not
/// told it is closed. False if the old one did not stop in time (nothing
/// is changed then).
/// `between`: done once the old one has stopped and before the new one is
/// in, under the screen's lock, so no frame can start the new one first
/// (letting go of the monitor's controller).
pub fn replace_output(screen: &Screen, size: (u32, u32), output: Box<dyn Output>, between: impl FnOnce()) -> bool {
    let mut st = stop_locked(screen);
    st.quit = false;
    if st.running {
        return false;
    }
    between();
    // Only now is the old one let go of: its buffers are freed once nothing shows them.
    st.output = Some(output);
    st.size = size;
    // No flip of the old one is on its way any more, and the new one sets its mode.
    st.idle = true;
    st.anew = true;
    st.on_flip.clear();
    st.fresh.clear();
    st.changed_all = true;
    st.dirty = true;
    true
}

/// Where a surface goes on a monitor of that size: its size (0 is all of
/// it, minus the margins) and its anchor, with the margins from the edges
/// it is attached to. Top, right, bottom, left.
pub fn place(s_size: (u32, u32), anchor: SurfaceAnchor, margin: [i32; 4], (mw, mh): (u32, u32)) -> [i32; 4] {
    let [top, right, bottom, left] = margin;
    let w = if s_size.0 == 0 { mw as i32 - left - right } else { s_size.0 as i32 };
    let h = if s_size.1 == 0 { mh as i32 - top - bottom } else { s_size.1 as i32 };
    let [l, t, r, b] = anchor.attached_edges();
    let x = if l { left } else if r { mw as i32 - w - right } else { (mw as i32 - w) / 2 };
    let y = if t { top } else if b { mh as i32 - h - bottom } else { (mh as i32 - h) / 2 };
    [x, y, w.max(1), h.max(1)]
}

pub fn level_rank(l: Level) -> u8 {
    match l {
        Level::Background => 0,
        Level::Below => 1,
        Level::Above => 2,
        Level::Overlay => 3,
    }
}

/// A layer for a surface of the scene on a monitor of that many pixels, at
/// that scale: laid out in units, placed in pixels.
pub fn layer(sheet: u32, k: usize, s: &Surface, monitor: (u32, u32), scale: f32) -> Layer {
    let main = s.name.is_empty();
    let (units, rect) = placed((s.width, s.height), s.anchor, s.margin, monitor, scale);
    Layer { sheet, surface: k, origin: s.origin, rect, units, scale, level: s.level, main, anchor: s.anchor, margin: s.margin, latest: None, region: Vec::new(), yielding: Vec::new(), unshared: s.hidden_from_captures }
}

/// Where a surface goes, laid out in units on a monitor of that many pixels:
/// its size in units, and its box in pixels.
pub fn placed(s_size: (u32, u32), anchor: SurfaceAnchor, margin: [i32; 4], monitor: (u32, u32), scale: f32) -> ((u32, u32), [i32; 4]) {
    let logical = ((monitor.0 as f32 / scale).round() as u32, (monitor.1 as f32 / scale).round() as u32);
    let r = place(s_size, anchor, margin, logical);
    let px = |v: i32| (v as f32 * scale).round() as i32;
    ((r[2] as u32, r[3] as u32), [px(r[0]), px(r[1]), px(r[2]).max(1), px(r[3]).max(1)])
}

/// Who takes the pointer at a point of a monitor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hit {
    /// The scene, at that point of its plane (none: nowhere).
    Scene(Option<(f32, f32)>),
    /// A program's surface, at that point of it.
    Client(u64, (f64, f64)),
}

/// What is put together on a monitor, bottom to top: by level; within a
/// level the scene's own surface, then its named ones in the order they were
/// declared, then the programs' in the order they came (at the overlay
/// level the scene's named ones go last, over the programs' menus).
enum Item {
    Scene(usize),
    Client(usize),
}

fn stacked(st: &ScreenState) -> Vec<Item> {
    let mut all: Vec<((u8, u8, usize), Item)> = Vec::new();
    // Locked, only the lock screen: nothing else is seen or touched.
    if layers::locked() {
        return st.clients.iter().enumerate().filter(|(_, c)| c.level >= 4).map(|(k, _)| Item::Client(k)).collect();
    }
    for (k, l) in st.layers.iter().enumerate() {
        // A named surface of the scene at the overlay level goes over the
        // programs' of that level too (their menus): the agent's cursors.
        let over = !l.main && level_rank(l.level) == 3;
        all.push(((level_rank(l.level), if l.main { 0 } else if over { 3 } else { 1 }, l.surface), Item::Scene(k)));
    }
    for (k, c) in st.clients.iter().enumerate() {
        if !c.drawn || (st.fullscreen && c.level == 2) {
            continue;
        }
        all.push(((c.level, 2, k), Item::Client(k)));
    }
    all.sort_by_key(|(key, _)| *key);
    all.into_iter().map(|(_, i)| i).collect()
}

/// The pointer at that point of a monitor: the highest surface that takes
/// it there —a named one only where it has zones, a program's where its
/// input region says—; the scene's own takes whatever is left above it,
/// except where it has neither a window nor a zone and a program's widget
/// on the desktop level (under the windows) takes it.
pub fn pointer_at(st: &ScreenState, (x, y): (f64, f64)) -> Hit {
    let inside = |r: &[i32; 4], px: f64, py: f64| px >= r[0] as f64 && py >= r[1] as f64 && px < (r[0] + r[2]) as f64 && py < (r[1] + r[3]) as f64;
    let scene = |l: &Layer| Hit::Scene(Some((l.origin.0 + (x - l.rect[0] as f64) as f32 / l.scale, l.origin.1 + (y - l.rect[1] as f64) as f32 / l.scale)));
    let stack = stacked(st);
    for (i, item) in stack.iter().enumerate().rev() {
        match item {
            Item::Scene(k) => {
                let l = &st.layers[*k];
                if l.main {
                    // A widget a program keeps on the desktop (layer-shell's
                    // bottom level) is under the scene's own surface: it took
                    // every click there, and a clock or a timer on the desktop
                    // could not be pressed even with nothing over it. Not the
                    // wallpaper's level: the desktop's own clicks stay the scene's.
                    let (lx, ly) = ((x - l.rect[0] as f64) / l.scale as f64, (y - l.rect[1] as f64) / l.scale as f64);
                    // (A zone that yields —`yields:`— is not: what is under it takes the press first.)
                    let over = |b: &[i32; 4]| lx >= b[0] as f64 && ly >= b[1] as f64 && lx < b[2] as f64 && ly < b[3] as f64;
                    let its_own = layers::window_at(&st.name, x, y) || l.region.iter().any(|b| over(b) && !l.yielding.contains(b));
                    if !its_own {
                        let under = stack[..i]
                            .iter()
                            .rev()
                            .find_map(|it| match it {
                                Item::Client(c) if st.clients[*c].level == 1 && st.clients[*c].takes(x, y) => Some(&st.clients[*c]),
                                _ => None,
                            })
                            // A widget the scene draws itself (a `desk` slot): not put together here,
                            // but where the scene yields it takes the press, as one on the desktop does.
                            .or_else(|| st.clients.iter().rev().find(|c| c.ghost && c.level == 1 && c.takes(x, y)));
                        if let Some(c) = under {
                            return Hit::Client(c.id, c.local(x, y));
                        }
                    }
                    return scene(l);
                }
                let (lx, ly) = ((x - l.rect[0] as f64) / l.scale as f64, (y - l.rect[1] as f64) / l.scale as f64);
                if l.latest.is_some() && inside(&l.rect, x, y) && l.region.iter().any(|b| lx >= b[0] as f64 && ly >= b[1] as f64 && lx < b[2] as f64 && ly < b[3] as f64) {
                    return scene(l);
                }
            }
            Item::Client(k) => {
                let c = &st.clients[*k];
                if c.takes(x, y) {
                    return Hit::Client(c.id, c.local(x, y));
                }
            }
        }
    }
    Hit::Scene(None)
}

/// The program's surface that takes all the keyboard on this monitor, if one does.
pub fn keyboard_taker(st: &ScreenState) -> Option<u64> {
    // The highest that asks for it: the lock screen over everything.
    let locked = layers::locked();
    st.clients.iter().rev().filter(|c| c.keyboard == 1 && c.level >= 2 && !c.pieces.is_empty() && (!locked || c.level >= 4)).max_by_key(|c| c.level).map(|c| c.id)
}

/// Whether that program's surface takes the keyboard when clicked.
pub fn takes_keyboard_on_click(st: &ScreenState, id: u64) -> bool {
    st.clients.iter().any(|c| c.id == id && c.keyboard != 0)
}

/// A surface's frames: two textures of its own, lent in turn to the render;
/// the last one painted is what the monitor puts together.
pub struct LayerFrames {
    pub screen: Screen,
    pub sheet: u32,
    pub size: (u32, u32),
    pub to_render: Sender<ToRender>,
    textures: Vec<wgpu::Texture>,
    latest: Option<usize>,
}

impl LayerFrames {
    pub fn new(screen: Screen, sheet: u32, size: (u32, u32), to_render: Sender<ToRender>) -> Self {
        LayerFrames { screen, sheet, size, to_render, textures: Vec::new(), latest: None }
    }
}

impl Frames for LayerFrames {
    fn acquire(&mut self, device: &wgpu::Device, modifiers: &[u64]) -> Option<(usize, wgpu::Texture)> {
        {
            let mut st = self.screen.0.lock().unwrap();
            if st.paused {
                return None;
            }
            if st.modifiers.is_empty() {
                st.modifiers = modifiers.to_vec();
            }
        }
        if self.textures.is_empty() {
            for _ in 0..2 {
                self.textures.push(device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("a surface's frame"),
                    size: wgpu::Extent3d { width: self.size.0.max(1), height: self.size.1.max(1), depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Bgra8Unorm,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                }));
            }
        }
        let k = self.latest.map_or(0, |l| 1 - l);
        Some((k, self.textures[k].clone()))
    }

    fn present(&mut self, which: usize, _done: wgpu::SubmissionIndex, device: &wgpu::Device, queue: &wgpu::Queue, changed: Option<[u32; 4]>) {
        self.latest = Some(which);
        let (lock, cv) = &*self.screen;
        let mut st = lock.lock().unwrap();
        let mut piece = None;
        if let Some(l) = st.layers.iter_mut().find(|l| l.sheet == self.sheet) {
            // Its first frame changes all it covers.
            let first = l.latest.is_none();
            l.latest = Some(self.textures[which].clone());
            piece = match changed {
                Some(c) if !first => Some([l.rect[0] + c[0] as i32, l.rect[1] + c[1] as i32, c[2] as i32, c[3] as i32]),
                _ => Some(l.rect),
            };
        }
        match piece {
            Some(p) if p[2] > 0 && p[3] > 0 => st.note_change(p, 0),
            Some(_) => {}
            None => st.changed_all = true,
        }
        // Once: a monitor that is off does not take them, and the scene goes on painting.
        if !st.fresh.contains(&self.sheet) {
            st.fresh.push(self.sheet);
        }
        st.dirty = true;
        // The first frame starts the one that puts the monitor together (a late
        // one, for a monitor that is gone, does not).
        if !st.quit && let Some(mut output) = st.output.take() {
            let (screen, device, queue, to_render) = (self.screen.clone(), device.clone(), queue.clone(), self.to_render.clone());
            let name = st.name.clone();
            st.running = true;
            let _ = std::thread::Builder::new().name(format!("screen {name}")).spawn(move || {
                let this = screen.clone();
                compose_loop(screen, &mut *output, device, queue, to_render);
                let mut st = this.0.lock().unwrap();
                st.output = Some(output);
                st.running = false;
                drop(st);
                this.1.notify_all();
            });
        }
        cv.notify_all();
    }

    fn wants_sole(&self) -> bool {
        if !scanout::asked() {
            return false;
        }
        let st = self.screen.0.lock().unwrap();
        !st.direct.plane.is_empty() && st.layers.iter().any(|l| l.sheet == self.sheet && l.main)
    }

    fn sole_window(&mut self, sole: Result<pleamar::SoleWindow, &'static str>) -> bool {
        let (lock, cv) = &*self.screen;
        let mut st = lock.lock().unwrap();
        let name = st.name.clone();
        let known = sole.ok().and_then(|s| scanout::known(s.buffer));
        let what = known.as_ref().map(|k| k.2.clone());
        let screen = scanout::Screen { name: name.clone(), size: st.size, turned: false, copied: false };
        let mut d = match (sole, direct_here(&st, self.sheet)) {
            (Err(e), _) => Err(scanout::Why::Scene(e.to_owned())),
            (Ok(_), Err(w)) => Err(scanout::Why::Scene(w)),
            (Ok(s), Ok(())) => {
                let mut b = known.as_ref().map(|k| k.1.clone());
                if let Some(b) = &mut b {
                    b.opaque |= s.opaque;
                }
                scanout::decide(&screen, Ok(&scanout::Sole { buffer: s.buffer, what: what.clone().unwrap_or_default() }), b.as_ref(), &st.direct.plane)
            }
        };
        // What the card said of that format and layout, if it was tried.
        let tried = d.as_ref().ok().and_then(|p| st.direct.tested.iter().find(|(k, _)| *k == (p.format, p.modifier)).map(|(_, r)| r.clone()));
        if let Some(Err(e)) = &tried {
            d = Err(scanout::Why::Refused(e.clone()));
        }
        match d {
            Ok(p) if tried.is_some() => {
                if let Some(l) = st.direct.said.line(&name, &Ok(p.clone()), what.as_deref()) {
                    println!("{l}");
                }
                give_back(scanout::LENDING.lock().unwrap().choose(&name, Some(p.buffer)));
                st.direct.now = Some((p, what.unwrap_or_default()));
                st.direct.stale = false;
                st.dirty = true;
                cv.notify_all();
                true
            }
            Ok(p) => {
                // Not tried on the card yet: once, by the monitor's thread; meanwhile put together.
                if st.direct.test.is_none() {
                    println!("scanout · {name}: {} could go straight to the screen: asking the card first ({}, layout {:#x})", what.as_deref().unwrap_or("a window"), scanout::name(p.format), p.modifier);
                    st.direct.test = Some(p);
                    st.dirty = true;
                    cv.notify_all();
                }
                leave_direct(&mut st, &scanout::Why::Scene("waiting for the card's word".to_owned()));
                false
            }
            Err(w) => {
                leave_direct(&mut st, &w);
                false
            }
        }
    }
}

/// Direct scanout, as the monitor sees it: the scene's main surface covers it,
/// nothing is stacked over that surface, and nobody is copying the monitor.
fn direct_here(st: &ScreenState, sheet: u32) -> Result<(), String> {
    let Some(k) = st.layers.iter().position(|l| l.sheet == sheet) else { return Err("the scene's surface is not on it".to_owned()) };
    let l = &st.layers[k];
    if !l.main || l.rect != [0, 0, st.size.0 as i32, st.size.1 as i32] {
        return Err("the scene's surface does not cover the monitor".to_owned());
    }
    let order = stacked(st);
    let Some(at) = order.iter().position(|i| matches!(i, Item::Scene(j) if *j == k)) else { return Err("the scene's surface is not shown".to_owned()) };
    for item in &order[at + 1..] {
        match item {
            Item::Scene(j) if st.layers[*j].latest.is_some() => return Err("another surface of the scene is over it".to_owned()),
            Item::Client(c) if st.clients[*c].drawn && !st.clients[*c].pieces.is_empty() => return Err("a program's surface is over it (a bar, a notification)".to_owned()),
            _ => {}
        }
    }
    if !st.captures.is_empty() || !st.reads.is_empty() {
        return Err(scanout::Why::Copied.to_string());
    }
    Ok(())
}

/// What a monitor's thread does next about direct scanout.
#[derive(Debug, PartialEq)]
enum DirectStep {
    /// Ask the card about that format and layout (`TEST_ONLY`).
    Test(scanout::Plan),
    /// Flip to that program's buffer.
    Flip(scanout::Plan, String),
    /// Nothing to put together now (the buffer is on screen, or the scene has
    /// not painted since leaving); `repaint`: the render has to paint again.
    Wait { repaint: bool },
    /// Put the frame together, as always.
    Compose,
}

/// The next step, with what changed noted: leaving because of something only
/// the monitor sees (stacked over it, a capture, given back by another TTY).
fn direct_step(st: &mut ScreenState) -> DirectStep {
    // Seen: what follows waits for the next change, not for this one again.
    st.dirty = false;
    if let Some(p) = st.direct.test.take() {
        return DirectStep::Test(p);
    }
    let sheet = st.layers.iter().find(|l| l.main).map(|l| l.sheet);
    if let Some((p, what)) = st.direct.now.clone() {
        let here = sheet.map_or(Err("the scene's surface is not on it".to_owned()), |k| direct_here(st, k)).and_then(|_| if st.anew { Err("the monitor was given back".to_owned()) } else { Ok(()) });
        if let Err(why) = here {
            leave_direct(st, &scanout::Why::Scene(why));
            st.direct.stale = true;
            return DirectStep::Wait { repaint: true };
        }
        if st.direct.shown != Some(p.buffer) {
            return DirectStep::Flip(p, what);
        }
        return DirectStep::Wait { repaint: false };
    }
    // Left from the monitor's side: what the scene last presented is older than
    // what was on screen, so nothing is put together until it presents again.
    if st.direct.stale {
        if !sheet.is_some_and(|k| st.fresh.contains(&k)) {
            return DirectStep::Wait { repaint: false };
        }
        st.direct.stale = false;
    }
    st.direct.shown = None;
    DirectStep::Compose
}

/// What the card said of a format and layout, kept for the rest of the session.
fn after_test(st: &mut ScreenState, p: &scanout::Plan, r: Result<(), String>) {
    match &r {
        Ok(()) => println!("scanout · {}: the card takes {} with layout {:#x} on its plane", st.name, scanout::name(p.format), p.modifier),
        Err(e) => eprintln!("scanout · {}: off — the card refused {} with layout {:#x}: {e}", st.name, scanout::name(p.format), p.modifier),
    }
    st.direct.tested.push(((p.format, p.modifier), r));
}

/// After a flip to a program's buffer: on its way (the render hears when it
/// lands), not yet (one still on its way), or refused (put together again, and
/// that format not tried again). Whether the render has to paint again.
fn after_flip(st: &mut ScreenState, p: &scanout::Plan, what: &str, r: Result<bool, String>) -> bool {
    match r {
        Ok(true) => {
            st.idle = false;
            st.direct.shown = Some(p.buffer);
            let sheet = st.layers.iter().find(|l| l.main).map(|l| l.sheet);
            st.on_flip.extend(sheet);
            false
        }
        Ok(false) => {
            st.dirty = true;
            false
        }
        Err(e) => {
            eprintln!("scanout · {}: the flip to {what} failed: {e}", st.name);
            st.direct.tested.retain(|(k, _)| *k != (p.format, p.modifier));
            st.direct.tested.push(((p.format, p.modifier), Err(e.clone())));
            leave_direct(st, &scanout::Why::Refused(e));
            st.direct.stale = true;
            true
        }
    }
}

/// What the monitors no longer read goes back to its programs.
fn give_back(numbers: Vec<u64>) {
    if !numbers.is_empty() {
        layers::tell(ToLayers::Released(numbers));
    }
}

/// It stops showing a program's buffer itself: the next frame is put together whole.
fn leave_direct(st: &mut ScreenState, why: &scanout::Why) {
    let name = st.name.clone();
    if let Some(l) = st.direct.said.line(&name, &Err(why.clone()), None) {
        println!("{l}");
    }
    if st.direct.now.take().is_some() {
        st.changed_all = true;
        give_back(scanout::LENDING.lock().unwrap().choose(&name, None));
    }
}

/// A surface's sheet as the render sees it: its zones are where it takes the
/// pointer; the rest goes to what is below.
pub struct LayerWindow {
    pub screen: Screen,
    pub sheet: u32,
    pub cursor: Arc<Mutex<Cursor>>,
}

impl PlatformWindow for LayerWindow {
    fn update_input_region(&self, boxes: &[[i32; 4]]) {
        let mut st = self.screen.0.lock().unwrap();
        if let Some(l) = st.layers.iter_mut().find(|l| l.sheet == self.sheet) {
            l.region = boxes.to_vec();
        }
    }
    fn update_yielding_region(&self, boxes: &[[i32; 4]]) {
        let mut st = self.screen.0.lock().unwrap();
        if let Some(l) = st.layers.iter_mut().find(|l| l.sheet == self.sheet) {
            l.yielding = boxes.to_vec();
        }
    }
    fn cursor(&self, c: Cursor) {
        *self.cursor.lock().unwrap() = c;
        layers::cursor(false, c);
    }
    fn keyboard(&self, _: Keyboard) {}
}

const SHADER: &str = r#"
struct Rect { r: vec4<f32>, f: vec4<f32> };
@group(0) @binding(0) var t: texture_2d<f32>;
@group(0) @binding(1) var s: sampler;
@group(0) @binding(2) var<uniform> q: Rect;
struct V { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> };
@vertex fn vs(@builtin(vertex_index) i: u32) -> V {
    let c = vec2<f32>(f32(i & 1u), f32((i >> 1u) & 1u));
    let p = mix(q.r.xy, q.r.zw, c);
    var v: V;
    v.pos = vec4<f32>(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0);
    v.uv = c;
    return v;
}
@fragment fn fs(v: V) -> @location(0) vec4<f32> {
    let c = textureSample(t, s, v.uv);
    // A buffer without alpha (XRGB) covers, whatever its fourth byte holds.
    return select(c, vec4<f32>(c.rgb, 1.0), q.f.x > 0.5);
}
"#;

/// Dual-Kawase blur: down to half the size with five taps (the middle and
/// the four diagonals), as many times as it has passes, and back up with eight
/// (a diamond round each pixel); `k.up` says which way.
const BLUR: &str = r#"
struct K { texel: vec2<f32>, offset: f32, up: f32 };
@group(0) @binding(0) var t: texture_2d<f32>;
@group(0) @binding(1) var s: sampler;
@group(0) @binding(2) var<uniform> k: K;
struct V { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> };
@vertex fn vs(@builtin(vertex_index) i: u32) -> V {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var v: V;
    v.pos = vec4<f32>(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0);
    v.uv = p;
    return v;
}
@fragment fn fs(v: V) -> @location(0) vec4<f32> {
    let h = 0.5 * k.texel * k.offset;
    let uv = v.uv;
    if (k.up < 0.5) {
        let c = textureSample(t, s, uv) * 4.0
              + textureSample(t, s, uv - h) + textureSample(t, s, uv + h)
              + textureSample(t, s, uv + vec2<f32>(h.x, -h.y)) + textureSample(t, s, uv - vec2<f32>(h.x, -h.y));
        return vec4<f32>((c / 8.0).rgb, 1.0);
    }
    let c = textureSample(t, s, uv + vec2<f32>(-h.x * 2.0, 0.0)) + textureSample(t, s, uv + vec2<f32>(h.x * 2.0, 0.0))
          + textureSample(t, s, uv + vec2<f32>(0.0, h.y * 2.0)) + textureSample(t, s, uv + vec2<f32>(0.0, -h.y * 2.0))
          + (textureSample(t, s, uv + vec2<f32>(-h.x, h.y)) + textureSample(t, s, uv + vec2<f32>(h.x, h.y))
          + textureSample(t, s, uv + vec2<f32>(h.x, -h.y)) + textureSample(t, s, uv + vec2<f32>(-h.x, -h.y))) * 2.0;
    return vec4<f32>((c / 12.0).rgb, 1.0);
}
"#;

/// What is blurred, onto the monitor where the glass is: its colour (`q.f.y`
/// saturation, `q.f.z` brightness) and a grain that stays put (`q.f.x`). Drawn
/// over `q.m`; cut by `mask`'s alpha where `q.k.x` (how opaque it must be) is
/// more than 0 and the mask has alpha (`q.k.y` 0).
const GLASS: &str = r#"
struct Rect { r: vec4<f32>, f: vec4<f32>, m: vec4<f32>, k: vec4<f32> };
@group(0) @binding(0) var t: texture_2d<f32>;
@group(0) @binding(1) var s: sampler;
@group(0) @binding(2) var<uniform> q: Rect;
@group(0) @binding(3) var mask: texture_2d<f32>;
struct V { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32>, @location(1) muv: vec2<f32> };
@vertex fn vs(@builtin(vertex_index) i: u32) -> V {
    let c = vec2<f32>(f32(i & 1u), f32((i >> 1u) & 1u));
    let p = mix(q.m.xy, q.m.zw, c);
    var v: V;
    v.pos = vec4<f32>(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0);
    v.uv = (p - q.r.xy) / (q.r.zw - q.r.xy);
    v.muv = c;
    return v;
}
fn grain(p: vec2<f32>) -> f32 {
    return fract(sin(dot(floor(p), vec2<f32>(12.9898, 78.233))) * 43758.5453) - 0.5;
}
@fragment fn fs(v: V) -> @location(0) vec4<f32> {
    let c = textureSample(t, s, v.uv).rgb;
    let a = textureSample(mask, s, v.muv).a;
    let grey = vec3<f32>(dot(c, vec3<f32>(0.2126, 0.7152, 0.0722)));
    let tinted = clamp(mix(grey, c, q.f.y) * q.f.z + vec3<f32>(grain(v.pos.xy) * q.f.x), vec3<f32>(0.0), vec3<f32>(1.0));
    // Fully from the threshold up, fading out just below it, so a rounded
    // corner keeps its smooth edge.
    var m = 1.0;
    if q.k.x > 0.0 && q.k.y < 0.5 {
        m = smoothstep(max(q.k.x - 0.1, 0.0), q.k.x, a);
    }
    return vec4<f32>(tinted * m, m);
}
"#;

/// Where a quad takes its pixels from.
enum Source {
    Texture(wgpu::Texture),
    /// A program's buffer on the card, by number.
    Buffer(u64),
    /// A program's pixels, copied into a texture of the surface's.
    Pixels(u64),
}

/// A bind group already made for a texture at a place: remade only when
/// either changes, not every time the monitor is put together.
struct Bound {
    texture: wgpu::Texture,
    uniform: [f32; 8],
    group: wgpu::BindGroup,
    /// The last time it was put together with it.
    used: u64,
}

/// Puts the monitor together whenever something new has been painted and
/// the last flip has landed: at most once per refresh.
fn compose_loop(screen: Screen, output: &mut dyn Output, device: wgpu::Device, queue: wgpu::Queue, to_render: Sender<ToRender>) {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("screen"), source: wgpu::ShaderSource::Wgsl(SHADER.into()) });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("screen"),
        layout: None,
        vertex: wgpu::VertexState { module: &module, entry_point: Some("vs"), compilation_options: Default::default(), buffers: &[] },
        primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            // What the render paints is premultiplied, and so is what the programs hand over.
            targets: &[Some(wgpu::ColorTargetState { format: wgpu::TextureFormat::Bgra8Unorm, blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING), write_mask: wgpu::ColorWrites::ALL })],
        }),
        multiview_mask: None,
        cache: None,
    });
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor { mag_filter: wgpu::FilterMode::Nearest, min_filter: wgpu::FilterMode::Nearest, ..Default::default() });
    let smooth = device.create_sampler(&wgpu::SamplerDescriptor {
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        address_mode_u: wgpu::AddressMode::ClampToEdge,
        address_mode_v: wgpu::AddressMode::ClampToEdge,
        ..Default::default()
    });
    let layout = pipeline.get_bind_group_layout(0);
    let mut frost = Frost::new(&device);
    let mut bound: Vec<Bound> = Vec::new();
    let mut readback = Readback::default();
    let mut round = 0u64;
    // What changed in each of the last times it was put together, and when
    // each of the output's buffers was last put together: each is only put
    // together again where something changed since then.
    let mut changes: std::collections::VecDeque<(u64, Option<[i32; 4]>)> = Default::default();
    let mut last_in: Vec<Option<u64>> = Vec::new();
    let mut time_no = 0u64;
    // Black, to empty the piece put together again.
    let black = client_texture(&device, (1, 1));
    queue.write_texture(
        wgpu::TexelCopyTextureInfo { texture: &black, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
        &[0, 0, 0, 255],
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4), rows_per_image: None },
        wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
    );
    let black_group = {
        let buffer = device.create_buffer(&wgpu::BufferDescriptor { label: None, size: 32, usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
        queue.write_buffer(&buffer, 0, as_bytes(&[0.0, 0.0, 1.0, 1.0, 1.0, 0.0, 0.0, 0.0]));
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&black.create_view(&Default::default())) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&sampler) },
                wgpu::BindGroupEntry { binding: 2, resource: buffer.as_entire_binding() },
            ],
        })
    };
    // `PLEAMAR_TIMING=1`: how many times a second it is put together, how long
    // it waits for the card, and the CPU each time costs.
    let timing = std::env::var_os("PLEAMAR_TIMING").is_some();
    let mut tally = (std::time::Instant::now(), 0u32, 0f64, 0f64);
    // The CPU of each part: gathering, reading what programs brought, recording,
    // sending, showing (the wait and the flip), and the rest.
    let mut parts = [0f64; 6];
    let mut mark = if timing { thread_cpu_ms() } else { 0.0 };
    let mut part = |k: usize, parts: &mut [f64; 6]| {
        if timing {
            let now = thread_cpu_ms();
            parts[k] += now - mark;
            mark = now;
        }
    };
    // The programs' buffers read so far, and each surface's copied pixels.
    let mut buffers: std::collections::HashMap<u64, wgpu::Texture> = Default::default();
    let mut pixels: std::collections::HashMap<u64, wgpu::Texture> = Default::default();
    // Programs' video buffers (NV12) as they are; `buffers` has them as RGB.
    let mut frames: std::collections::HashMap<u64, wgpu::Texture> = Default::default();
    let mut yuv: Option<pleamar::dmabuf::YuvToRgb> = None;
    let debug = std::env::var_os("PLEAMAR_DEBUG_SCREEN").is_some();
    let (lock, cv) = &*screen;
    // The programs that were handed a picture of this monitor lately, and what changed since.
    let mut handed: std::collections::HashMap<u64, Handed> = Default::default();
    loop {
        let (quads, blurs, size, modifiers, fresh, anew, arrived, forget, shows, drew_clients, surfaces, changed, captures, unshared, reads, owners, this_round) = {
            let mut st = lock.lock().unwrap();
            while !st.quit && !(st.dirty && st.idle && !st.paused) {
                st = cv.wait_timeout(st, Duration::from_millis(500)).unwrap().0;
            }
            if st.quit {
                return;
            }
            // Direct scanout (`scanout.rs`): only a monitor whose plane was asked
            // about, which is only with it on. Off, this is never entered.
            if !st.direct.plane.is_empty() {
                let mut skip = false;
                loop {
                    match direct_step(&mut st) {
                        DirectStep::Test(p) => {
                            drop(st);
                            let r = match scanout::known(p.buffer) {
                                Some((d, _, _)) => output.test_direct(p.buffer, &d, p.format),
                                None => Err("its program let the buffer go".to_owned()),
                            };
                            st = lock.lock().unwrap();
                            after_test(&mut st, &p, r);
                        }
                        DirectStep::Flip(p, what) => {
                            drop(st);
                            let r = match scanout::known(p.buffer) {
                                Some((d, _, _)) => output.show_direct(p.buffer, &d, p.format),
                                None => Err("its program let the buffer go".to_owned()),
                            };
                            st = lock.lock().unwrap();
                            if after_flip(&mut st, &p, &what, r) {
                                let _ = to_render.send(ToRender::Repaint);
                            }
                            skip = true;
                            break;
                        }
                        DirectStep::Wait { repaint } => {
                            if repaint {
                                let _ = to_render.send(ToRender::Repaint);
                            }
                            skip = true;
                            break;
                        }
                        DirectStep::Compose => break,
                    }
                }
                if skip {
                    continue;
                }
            }
            if capture_debug() {
                eprintln!("capture · {:.1} {} composing ({} pictures asked)", wall_ms(), st.name, st.captures.len());
            }
            st.dirty = false;
            let mut quads: Vec<(Source, [i32; 4], bool)> = Vec::new();
            // The quads left out of the pictures taken of the monitor.
            let mut unshared: Vec<usize> = Vec::new();
            // Whose each quad is (0: the scene's own): a program's picture
            // leaves out what is stacked above its own surfaces.
            let mut owners: Vec<u64> = Vec::new();
            // Before which quad what is behind gets blurred, and where (a program's glass).
            let mut blurs: Vec<Glass> = Vec::new();
            let mut arrived: Vec<(u64, Option<u64>, (u32, u32), PieceContent)> = Vec::new();
            let mut shows: Vec<u64> = Vec::new();
            let order = stacked(&st);
            for item in &order {
                match item {
                    Item::Scene(k) => {
                        let l = &st.layers[*k];
                        if let Some(t) = &l.latest {
                            if l.unshared {
                                unshared.push(quads.len());
                            }
                            quads.push((Source::Texture(t.clone()), l.rect, false));
                            owners.push(0);
                        }
                    }
                    Item::Client(k) => {
                        let c = &st.clients[*k];
                        if !c.blur.is_empty() && !c.pieces.is_empty() {
                            let z = c.zoom;
                            let rects = c.blur.iter().map(|b| [c.rect[0] + (b[0] as f64 * z).round() as i32, c.rect[1] + (b[1] as f64 * z).round() as i32, (b[2] as f64 * z).ceil() as i32, (b[3] as f64 * z).ceil() as i32]).collect();
                            blurs.push(Glass { at: quads.len(), rects, cut: c.blur_cut, pieces: c.pieces.len() });
                        }
                        for p in &c.pieces {
                            let r = c.piece_rect(p);
                            let source = match p.buffer {
                                Some(b) => Source::Buffer(b),
                                None => Source::Pixels(p.key),
                            };
                            quads.push((source, r, p.opaque));
                            owners.push(c.owner);
                        }
                    }
                }
            }
            // The copied pixels of every surface still there are kept, drawn
            // now or not: a wallpaper does not send them again after a lock.
            let mut surfaces: Vec<u64> = Vec::new();
            for c in &mut st.clients {
                for p in &mut c.pieces {
                    if let Some(content) = p.content.take() {
                        arrived.push((p.key, p.buffer, p.px, content));
                    }
                    shows.extend(p.buffer);
                    surfaces.push(p.key);
                }
            }
            if debug {
                eprintln!("screen · {}: {} surfaces of the scene, {} of programs, {} new", st.name, st.layers.len(), st.clients.len(), arrived.len());
            }
            let anew = std::mem::take(&mut st.anew);
            // (One not drawn is not told it was: a hidden window's menu.)
            let drew_clients = st.clients.iter().any(|c| c.drawn);
            // What changed, as one box (none: all of it).
            // `PLEAMAR_FULL_COMPOSE=1`: all of it every time, to compare.
            // `PLEAMAR_FULL_COMPOSE=1`: all of it every time, to compare.
            let mut changed = if std::mem::take(&mut st.changed_all) || anew || std::env::var_os("PLEAMAR_FULL_COMPOSE").is_some() {
                st.changed.clear();
                None
            } else {
                let b = st.changed.iter().fold([i32::MAX, i32::MAX, i32::MIN, i32::MIN], |a, (r, _)| [a[0].min(r[0]), a[1].min(r[1]), a[2].max(r[0] + r[2]), a[3].max(r[1] + r[3])]);
                Some(b)
            };
            let changes = std::mem::take(&mut st.changed);
            // What this round changes, for the damage the pictures say (before a picture asked for
            // makes it «all of it»): with glass, all of it, as the monitor itself is put together.
            let this_round = match changed {
                _ if !blurs.is_empty() => Damage::All,
                None => Damage::All,
                Some(b) if b[2] <= b[0] || b[3] <= b[1] => Damage::Nothing,
                Some(b) => Damage::Box(b),
            };
            // The pictures due now: the plain ones, and the ones waiting for a
            // change once something changed where they look.
            // Waiting for a change: someone else's, where it looks. A program's
            // own frame is not «what is behind changed»: counted, its glass
            // watched itself and painted again, sixty times a second.
            let (due, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut st.captures).into_iter().partition(|(_, p, on_change, owner)| {
                !on_change || changed.is_none() || changes.iter().any(|(r, who)| who != owner && p[0] < r[0] + r[2] && p[0] + p[2] > r[0] && p[1] < r[1] + r[3] && p[1] + p[3] > r[1])
            });
            st.captures = waiting;
            // One picture for each program each time: a recorder that asks for
            // the next one ahead (so as not to miss a time) gets it the next
            // time something changes, not this same picture twice.
            let mut each = std::collections::HashSet::new();
            let (due, later): (Vec<_>, Vec<_>) = due.into_iter().partition(|c| each.insert(c.3));
            // (A plain one —not waiting for a change— is due at once: again.)
            if later.iter().any(|c| !c.2) {
                st.dirty = true;
            }
            st.captures.extend(later);
            // A picture is taken of all of it: put together whole.
            if !due.is_empty() {
                changed = None;
            }
            // The surfaces asked to be read on their own: each one's size and
            // its pieces, from its corner.
            let reads: Vec<(Vec<(u64, (u32, u32), Vec<(Source, [i32; 4], bool)>)>, Sender<Vec<layers::ClientPicture>>)> = std::mem::take(&mut st.reads)
                .into_iter()
                .map(|(ids, to)| {
                    let asked = st.clients.iter().filter(|c| ids.contains(&c.id)).map(|c| {
                        let pieces = c.pieces.iter().map(|p| {
                            let r = c.piece_rect(p);
                            (p.buffer.map_or(Source::Pixels(p.key), Source::Buffer), [r[0] - c.rect[0], r[1] - c.rect[1], r[2], r[3]], p.opaque)
                        });
                        (c.id, (c.rect[2].max(0) as u32, c.rect[3].max(0) as u32), pieces.collect())
                    });
                    (asked.collect(), to)
                })
                .collect();
            (quads, blurs, st.size, st.modifiers.clone(), std::mem::take(&mut st.fresh), anew, arrived, std::mem::take(&mut st.forget), shows, drew_clients, surfaces, changed, due, unshared, reads, owners, this_round)
        };
        part(0, &mut parts);
        for b in &forget {
            buffers.remove(b);
            frames.remove(b);
        }
        // What the programs brought since the last time: their buffers on the
        // card are read where they are; their pixels, copied.
        for (key, buffer, (w, h), content) in arrived {
            match content {
                PieceContent::Dmabuf(d) => {
                    let Some(b) = buffer else { continue };
                    let video = d.fourcc == pleamar::dmabuf::NV12;
                    // RGB is read where it is, once; video is painted as RGB
                    // into a texture of its own every time it brings a frame.
                    if !video && buffers.contains_key(&b) {
                        continue;
                    }
                    if video {
                        if !frames.contains_key(&b) {
                            match pleamar::dmabuf::import(&device, d, (w, h), wgpu::TextureUses::RESOURCE, wgpu::TextureUsages::TEXTURE_BINDING, wgpu::TextureUses::RESOURCE) {
                                Ok(t) => {
                                    frames.insert(b, t);
                                    buffers.insert(b, rgb_texture(&device, (w, h)));
                                }
                                Err(e) => {
                                    eprintln!("screen · a program's video could not be read: {e}");
                                    continue;
                                }
                            }
                        }
                        let (Some(frame), Some(rgb)) = (frames.get(&b), buffers.get(&b)) else { continue };
                        let yuv = yuv.get_or_insert_with(|| pleamar::dmabuf::YuvToRgb::new(&device, wgpu::TextureFormat::Bgra8Unorm));
                        let mut encoder = device.create_command_encoder(&Default::default());
                        yuv.convert(&device, &mut encoder, frame, &rgb.create_view(&Default::default()), (w, h));
                        queue.submit(Some(encoder.finish()));
                        continue;
                    }
                    match pleamar::dmabuf::import(&device, d, (w, h), wgpu::TextureUses::RESOURCE, wgpu::TextureUsages::TEXTURE_BINDING, wgpu::TextureUses::RESOURCE) {
                        Ok(t) => {
                            buffers.insert(b, t);
                        }
                        Err(e) => eprintln!("screen · a program's buffer could not be read: {e}"),
                    }
                }
                PieceContent::Pixels(data) => {
                    if data.len() < (w * h * 4) as usize {
                        continue;
                    }
                    let t = pixels.entry(key).or_insert_with(|| client_texture(&device, (w, h)));
                    if t.size().width != w || t.size().height != h {
                        *t = client_texture(&device, (w, h));
                    }
                    queue.write_texture(
                        wgpu::TexelCopyTextureInfo { texture: t, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
                        &data,
                        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(w * 4), rows_per_image: None },
                        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                    );
                }
                PieceContent::Kept => {}
            }
        }
        // A buffer destroyed in the same round it arrived: forgotten before it
        // was read, it was read after, and its texture was kept for good
        // (buffer numbers are never used again).
        for b in &forget {
            buffers.remove(b);
            frames.remove(b);
        }
        for (asked, to) in reads {
            let asked = asked.into_iter().map(|(id, size, pieces)| {
                let pieces = pieces.into_iter().filter_map(|(source, r, opaque)| {
                    let texture = match source {
                        Source::Texture(t) => Some(t),
                        Source::Buffer(b) => buffers.get(&b).cloned(),
                        Source::Pixels(k) => pixels.get(&k).cloned(),
                    };
                    Some((texture?, r, opaque))
                });
                (id, size, pieces.collect())
            });
            read_clients(&device, &queue, &pipeline, &sampler, asked.collect(), to);
        }
        part(1, &mut parts);
        let Some((which, target)) = output.buffer(&device, &modifiers) else {
            // Nothing to put it together in yet: again as soon as there is, with
            // all it had to do (what changed and the pictures asked for).
            let mut st = lock.lock().unwrap();
            st.dirty = true;
            st.fresh.extend(fresh);
            match changed {
                Some(b) if b[2] > b[0] && b[3] > b[1] => st.note_change([b[0], b[1], b[2] - b[0], b[3] - b[1]], 0),
                Some(_) => {}
                None => st.changed_all = true,
            }
            st.captures.extend(captures);
            drop(st);
            std::thread::sleep(Duration::from_millis(2));
            continue;
        };
        let view = target.create_view(&Default::default());
        let mut encoder = device.create_command_encoder(&Default::default());
        // The piece of this buffer to put together again: what changed since it
        // was last put together, if that is known; all of it with glass (the
        // blur reads around it) or the first time.
        time_no += 1;
        changes.push_back((time_no, changed));
        while changes.len() > 8 {
            changes.pop_front();
        }
        if last_in.len() <= which {
            last_in.resize(which + 1, None);
        }
        let since = last_in[which].replace(time_no);
        let piece: Option<[i32; 4]> = if !blurs.is_empty() {
            None
        } else {
            since.and_then(|p| {
                let complete = changes.front().is_some_and(|(n, _)| *n <= p + 1);
                complete.then(|| changes.iter().filter(|(n, _)| *n > p).try_fold([i32::MAX, i32::MAX, i32::MIN, i32::MIN], |a, (_, b)| b.map(|b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])))?
            })
        };
        // In pixels of the monitor, within it; empty if nothing changed.
        let scissor: Option<[u32; 4]> = piece.map(|b| {
            let x0 = b[0].clamp(0, size.0 as i32);
            let y0 = b[1].clamp(0, size.1 as i32);
            let x1 = b[2].clamp(x0, size.0 as i32);
            let y1 = b[3].clamp(y0, size.1 as i32);
            [x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32]
        });
        let touches = |r: &[i32; 4]| scissor.is_none_or(|s| r[0] < (s[0] + s[2]) as i32 && r[0] + r[2] > s[0] as i32 && r[1] < (s[1] + s[3]) as i32 && r[1] + r[3] > s[1] as i32);
        round += 1;
        // Each quad's bind group, if what it shows is there.
        let mut groups: Vec<Option<usize>> = Vec::new();
        for (source, r, opaque) in &quads {
            let texture = match source {
                Source::Texture(t) => Some(t),
                Source::Buffer(b) => buffers.get(b),
                Source::Pixels(k) => pixels.get(k),
            };
            // Nothing of it falls where it is put together again: not drawn.
            let Some(texture) = texture.filter(|_| touches(r)) else {
                groups.push(None);
                continue;
            };
            let (w, h) = (size.0 as f32, size.1 as f32);
            let uniform = [r[0] as f32 / w, r[1] as f32 / h, (r[0] + r[2]) as f32 / w, (r[1] + r[3]) as f32 / h, if *opaque { 1.0 } else { 0.0 }, 0.0, 0.0, 0.0];
            let k = match bound.iter().position(|b| b.used != round && &b.texture == texture && b.uniform == uniform) {
                Some(k) => k,
                None => {
                    let buffer = device.create_buffer(&wgpu::BufferDescriptor { label: None, size: 32, usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
                    queue.write_buffer(&buffer, 0, as_bytes(&uniform));
                    let tv = texture.create_view(&Default::default());
                    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: None,
                        layout: &layout,
                        entries: &[
                            wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&tv) },
                            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&sampler) },
                            wgpu::BindGroupEntry { binding: 2, resource: buffer.as_entire_binding() },
                        ],
                    });
                    bound.push(Bound { texture: texture.clone(), uniform, group, used: round });
                    bound.len() - 1
                }
            };
            bound[k].used = round;
            groups.push(Some(k));
        }
        // In stretches: up to each glass, what is below it is put together; then
        // that is blurred where the glass asks, and the rest goes on top.
        let mut from = 0;
        // Put together again only in a piece: what is there stays, and the
        // piece is emptied to black first (a clear would empty all of it).
        let mut load = if scissor.is_some() { wgpu::LoadOp::Load } else { wgpu::LoadOp::Clear(wgpu::Color::BLACK) };
        let mut empty_first = scissor.is_some();
        let blank = scissor.is_some_and(|s| s[2] == 0 || s[3] == 0);
        let black_group = empty_first.then_some(&black_group);
        for (upto, glass) in blurs.iter().map(|g| (g.at, Some(g))).chain(std::iter::once((quads.len(), None))) {
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("screen"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &view, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load, store: wgpu::StoreOp::Store } })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&pipeline);
                if blank {
                    from = upto;
                    continue;
                }
                if let Some(sc) = scissor {
                    pass.set_scissor_rect(sc[0], sc[1], sc[2], sc[3]);
                    if std::mem::take(&mut empty_first) {
                        if let Some(g) = &black_group {
                            pass.set_bind_group(0, *g, &[]);
                            pass.draw(0..4, 0..1);
                        }
                    }
                }
                for k in groups[from..upto].iter().flatten() {
                    pass.set_bind_group(0, &bound[*k].group, &[]);
                    pass.draw(0..4, 0..1);
                }
            }
            load = wgpu::LoadOp::Load;
            from = upto;
            let Some(glass) = glass else { continue };
            let below: Vec<(&wgpu::Texture, [i32; 4], bool)> = quads[..upto].iter().zip(&groups).filter_map(|((_, r, opaque), g)| Some((&bound[(*g)?].texture, *r, *opaque))).collect();
            let pieces: Vec<(&wgpu::Texture, [i32; 4], bool)> = (upto..upto + glass.pieces).filter_map(|i| Some((&bound[groups.get(i).copied().flatten()?].texture, quads[i].1, quads[i].2))).collect();
            frost.apply(&device, &queue, &mut encoder, &pipeline, &smooth, &below, glass, &pieces, &view, size);
        }
        part(2, &mut parts);
        queue.submit(Some(encoder.finish()));
        let done = pleamar::Sent::after(&queue);
        part(3, &mut parts);
        // The pictures asked for: what was just put together, again, whole,
        // into a texture of its own, and read back.
        if capture_debug() && !captures.is_empty() {
            let t = std::time::Instant::now();
            done.wait(&device, Duration::from_secs(1));
            eprintln!("capture ·   the putting together took the card {:.1} ms more", t.elapsed().as_secs_f64() * 1000.0);
        }
        // What each program has not been told since its last picture of this monitor: from its first on.
        let now_at = std::time::Instant::now();
        for owner in layers::take_lost_damage() {
            handed.remove(&owner);
        }
        for h in handed.values_mut() {
            h.since.add(this_round);
        }
        handed.retain(|_, h| now_at.duration_since(h.at) < Duration::from_secs(10));
        for (id, piece, _, owner) in &captures {
            let told = match handed.get_mut(owner) {
                Some(h) if h.piece == *piece => std::mem::replace(&mut h.since, Damage::Nothing),
                _ => Damage::All,
            };
            handed.insert(*owner, Handed { piece: *piece, since: Damage::Nothing, at: now_at });
            if capture_debug() {
                eprintln!("capture · {:.1} picture {id} of {owner}: this round {this_round:?}, since its last {told:?}", wall_ms());
            }
            if let Some(r) = told.within(*piece) {
                layers::set_damage(*id, r);
            }
        }
        for (id, piece, _, owner) in &captures {
            let t = std::time::Instant::now();
            let (upto, without) = below_owner(&owners, *owner);
            if without != 0 {
                layers::drawn_without_owner(*id);
            }
            let drawn = Drawn { pipeline: &pipeline, groups: &groups, upto, without, owners: &owners, unshared: &unshared, bound: &bound, rects: &quads.iter().map(|q| (q.1, q.2)).collect::<Vec<_>>(), blurs: &blurs, smooth: &smooth };
            capture(&device, &queue, &drawn, &mut frost, size, *piece, Some(&target), &mut readback, *id);
            if capture_debug() {
                eprintln!("capture · {:.1} picture asked of the card in {:.1} ms", wall_ms(), t.elapsed().as_secs_f64() * 1000.0);
            }
        }
        // What has not been shown for a while is not kept (a surface's frames
        // take turns, so one that was not used this time may be the next).
        // Only now: `groups` points into `bound` by place, and the pictures
        // above still draw with it.
        bound.retain(|b| round - b.used < 8);
        let shown_at = std::time::Instant::now();
        // A flip on its way from before it is asked for: its landing may be told
        // before `show` returns (at once, headless; a fast event from the card),
        // and marking it after that left the monitor waiting for a flip that had
        // already landed —half a second, until the wait ran out—.
        lock.lock().unwrap().idle = false;
        let flying = output.show(which, done, &device, &queue, anew);
        if !flying {
            lock.lock().unwrap().idle = true;
        }
        part(4, &mut parts);
        if timing {
            tally.1 += 1;
            tally.2 += shown_at.elapsed().as_secs_f64() * 1000.0;
            tally.3 = thread_cpu_ms();
            if tally.1 >= 300 {
                let secs = tally.0.elapsed().as_secs_f64();
                let name = lock.lock().unwrap().name.clone();
                println!("screen · {name}: put together {:.0} times a second, {:.2} ms waiting for the card each, {:.2} ms of CPU each", tally.1 as f64 / secs, tally.2 / tally.1 as f64, (tally.3 - CPU_AT.with(|c| c.get())) / tally.1 as f64);
                let n = tally.1 as f64;
                println!("screen · {name}: CPU each time: gathering {:.2} · reading programs' frames {:.2} · recording {:.2} · sending {:.2} · showing {:.2} · the rest {:.2} ms", parts[0] / n, parts[1] / n, parts[2] / n, parts[3] / n, parts[4] / n, parts[5] / n);
                // What it keeps: over a long session, none of these should only grow.
                println!("screen · {name}: kept: {} programs' buffers, {} video frames, {} copied surfaces", buffers.len(), frames.len(), pixels.len());
                parts = [0.0; 6];
                CPU_AT.with(|c| c.set(tally.3));
                tally = (std::time::Instant::now(), 0, 0.0, tally.3);
            }
        }
        // The buffers read before and no longer shown go back to their programs
        // (`show` waited for the card to finish with them).
        let released: Vec<u64> = {
            let mut st = lock.lock().unwrap();
            let gone: Vec<u64> = st.held.iter().copied().filter(|b| !shows.contains(b)).collect();
            st.held = shows;
            // The surfaces whose frame went into this may paint the next one now,
            // not when the flip lands: the card has read their texture already
            // (`show` waited for it), and the next goes into their other one.
            // Waiting for the flip too put a whole refresh into each frame's
            // way, and a terminal that asked for 50 got 32.
            for id in fresh {
                let _ = to_render.send(ToRender::Frame(id));
            }
            gone
        };
        // What was read of a buffer given back is kept: the program draws into
        // it again in a moment (it goes round two or three), and reading it
        // anew each time was most of what a monitor cost. It goes when the
        // program destroys it (`forget`).
        pixels.retain(|k, _| surfaces.contains(k));
        if !released.is_empty() {
            layers::tell(ToLayers::Released(released));
        }
        if drew_clients {
            let name = lock.lock().unwrap().name.clone();
            layers::tell(ToLayers::FrameDone(name));
        }
        part(5, &mut parts);
    }
}

/// What changed on a monitor, as far as is known: nothing, a box (x0, y0, x1, y1), or all of it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Damage {
    Nothing,
    Box([i32; 4]),
    All,
}

impl Damage {
    pub fn add(&mut self, other: Damage) {
        *self = match (*self, other) {
            (Damage::All, _) | (_, Damage::All) => Damage::All,
            (d, Damage::Nothing) | (Damage::Nothing, d) => d,
            (Damage::Box(a), Damage::Box(b)) => Damage::Box([a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]),
        };
    }

    /// Where it is within a picture of that piece (x, y, w, h), in the picture's own pixels, if
    /// it is known and something of it is in the picture: none says «all of it».
    pub fn within(&self, piece: [i32; 4]) -> Option<[i32; 4]> {
        let Damage::Box(b) = self else { return None };
        let (x0, y0) = (b[0].max(piece[0]), b[1].max(piece[1]));
        let (x1, y1) = (b[2].min(piece[0] + piece[2]), b[3].min(piece[1] + piece[3]));
        (x1 > x0 && y1 > y0).then(|| [x0 - piece[0], y0 - piece[1], x1 - x0, y1 - y0])
    }
}

/// A program that was handed a picture of a monitor: of what piece, what changed
/// since, and when (the ones not heard of for a while are forgotten).
struct Handed {
    piece: [i32; 4],
    since: Damage,
    at: std::time::Instant,
}

/// `PLEAMAR_DEBUG_CAPTURE=1`: when a monitor is put together and its pictures
/// read back, on the wall clock (ms), to follow one change to a recorder.
pub fn capture_debug() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PLEAMAR_DEBUG_CAPTURE").is_some())
}

pub fn wall_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

/// Where the pictures of a monitor are read back: kept while its size holds
/// (made anew each time, a picture of a big monitor spent most of its time
/// making them).
#[derive(Default)]
struct Readback {
    texture: Option<wgpu::Texture>,
    /// The programs' buffers on the card that pictures are written into, as this
    /// device's textures, by the buffer (device and inode of its memory).
    cards: Vec<((u64, u64), wgpu::Texture)>,
    /// Each with whether it is still being read (a picture on its way).
    buffers: Vec<(u64, wgpu::Buffer, Arc<std::sync::atomic::AtomicBool>)>,
}

/// Where a program's surface blurs what is below it: before which quad, the
/// boxes, and, cut by its alpha (`cut` above 0), how many quads from `at` are
/// its own pieces.
struct Glass {
    at: usize,
    rects: Vec<[i32; 4]>,
    cut: f32,
    pieces: usize,
}

/// What a monitor was put together from, for a picture of it drawn again
/// (`capture`): its quads' groups, which are only for the monitor, their
/// places, and where glass blurs what is below it.
struct Drawn<'a> {
    pipeline: &'a wgpu::RenderPipeline,
    groups: &'a [Option<usize>],
    /// Only the quads before this one are in the picture: what is stacked
    /// above the surfaces of the program that asked is not (`below_owner`).
    upto: usize,
    /// The program whose own surfaces are left out of the picture too (0:
    /// none): it gets what is behind them, not itself on top of it.
    without: u64,
    owners: &'a [u64],
    unshared: &'a [usize],
    bound: &'a [Bound],
    rects: &'a [([i32; 4], bool)],
    blurs: &'a [Glass],
    smooth: &'a wgpu::Sampler,
}

/// The blur behind a program's glass (`blur` in session.conf): its pipelines,
/// and its textures, each half the one before (the first, half the box behind
/// the glass), kept while their size holds.
struct Frost {
    blur_pipeline: wgpu::RenderPipeline,
    blur_layout: wgpu::BindGroupLayout,
    glass_pipeline: wgpu::RenderPipeline,
    glass_layout: wgpu::BindGroupLayout,
    room: Vec<wgpu::Texture>,
    blur: crate::config::Blur,
}

impl Frost {
    fn new(device: &wgpu::Device) -> Frost {
        let made = |label: &str, source: &str, topology: wgpu::PrimitiveTopology, blend: Option<wgpu::BlendState>| {
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some(label), source: wgpu::ShaderSource::Wgsl(source.into()) });
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: None,
                vertex: wgpu::VertexState { module: &module, entry_point: Some("vs"), compilation_options: Default::default(), buffers: &[] },
                primitive: wgpu::PrimitiveState { topology, ..Default::default() },
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fs"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState { format: wgpu::TextureFormat::Bgra8Unorm, blend, write_mask: wgpu::ColorWrites::ALL })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let blur_pipeline = made("blur", BLUR, wgpu::PrimitiveTopology::TriangleList, None);
        // Over what is there: a glass cut by its alpha leaves it be where it is clear.
        let glass_pipeline = made("glass", GLASS, wgpu::PrimitiveTopology::TriangleStrip, Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING));
        Frost {
            blur_layout: blur_pipeline.get_bind_group_layout(0),
            glass_layout: glass_pipeline.get_bind_group_layout(0),
            blur_pipeline,
            glass_pipeline,
            room: Vec::new(),
            blur: crate::config::get().blur.clone(),
        }
    }

    /// What is `below` the glass (each quad's texture, place and whether it
    /// is opaque) blurred, and put onto `view` where the `glass` is, with its
    /// grain and colour; with a cut, only through its own `pieces` where they
    /// are opaque enough.
    #[allow(clippy::too_many_arguments)]
    fn apply(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, encoder: &mut wgpu::CommandEncoder, pipeline: &wgpu::RenderPipeline, smooth: &wgpu::Sampler, below: &[(&wgpu::Texture, [i32; 4], bool)], glass: &Glass, pieces: &[(&wgpu::Texture, [i32; 4], bool)], view: &wgpu::TextureView, size: (u32, u32)) {
        let (w, h) = (size.0 as f32, size.1 as f32);
        // The box around the glass, on the monitor.
        let b = glass.rects.iter().fold([i32::MAX, i32::MAX, i32::MIN, i32::MIN], |a, r| [a[0].min(r[0]), a[1].min(r[1]), a[2].max(r[0] + r[2]), a[3].max(r[1] + r[3])]);
        let b = [b[0].max(0), b[1].max(0), b[2].min(size.0 as i32), b[3].min(size.1 as i32)];
        let (bw, bh) = (b[2] - b[0], b[3] - b[1]);
        if bw <= 0 || bh <= 0 {
            return;
        }
        let blur = &self.blur;
        let sizes: Vec<(u32, u32)> = (0..=blur.passes).map(|n| ((bw as u32 >> (n + 1)).max(1), (bh as u32 >> (n + 1)).max(1))).collect();
        if self.room.len() != sizes.len() || self.room[0].size().width != sizes[0].0 || self.room[0].size().height != sizes[0].1 {
            self.room = sizes
                .iter()
                .map(|&(w, h)| {
                    device.create_texture(&wgpu::TextureDescriptor {
                        label: Some("blur"),
                        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: wgpu::TextureFormat::Bgra8Unorm,
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                        view_formats: &[],
                    })
                })
                .collect();
        }
        let views: Vec<wgpu::TextureView> = self.room.iter().map(|t| t.create_view(&Default::default())).collect();
        let layout = pipeline.get_bind_group_layout(0);
        // What is below, again, smaller: only the box.
        let groups: Vec<wgpu::BindGroup> = below
            .iter()
            .map(|(t, r, opaque)| {
                let (fx, fy) = (bw as f32, bh as f32);
                let u = [(r[0] - b[0]) as f32 / fx, (r[1] - b[1]) as f32 / fy, (r[0] + r[2] - b[0]) as f32 / fx, (r[1] + r[3] - b[1]) as f32 / fy, if *opaque { 1.0 } else { 0.0 }, 0.0, 0.0, 0.0];
                bind(device, queue, &layout, &t.create_view(&Default::default()), smooth, &u)
            })
            .collect();
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("behind the glass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &views[0], depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store } })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(pipeline);
            for g in &groups {
                pass.set_bind_group(0, g, &[]);
                pass.draw(0..4, 0..1);
            }
        }
        // Down, half the size each time, and back up as many.
        let steps = (1..views.len()).map(|n| (n - 1, n, false)).chain((1..views.len()).rev().map(|n| (n, n - 1, true)));
        for (from, to, up) in steps {
            let texel = [1.0 / sizes[from].0 as f32, 1.0 / sizes[from].1 as f32];
            let g = bind(device, queue, &self.blur_layout, &views[from], smooth, &[texel[0], texel[1], blur.offset, if up { 1.0 } else { 0.0 }, 0.0, 0.0, 0.0, 0.0]);
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("blur"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &views[to], depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store } })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.blur_pipeline);
            pass.set_bind_group(0, &g, &[]);
            pass.draw(0..3, 0..1);
        }
        // And onto the picture, only where the glass is, with its grain and
        // colour: over the whole box, or through each of its pieces when cut.
        let uv = |r: [i32; 4]| [r[0] as f32 / w, r[1] as f32 / h, (r[0] + r[2]) as f32 / w, (r[1] + r[3]) as f32 / h];
        let back = uv([b[0], b[1], bw, bh]);
        let through: Vec<wgpu::BindGroup> = if glass.cut > 0.0 {
            pieces.iter().map(|(t, r, opaque)| glass_bind(device, queue, &self.glass_layout, &views[0], &t.create_view(&Default::default()), smooth, back, [blur.noise, blur.saturation, blur.brightness], uv(*r), glass.cut, *opaque)).collect()
        } else {
            vec![glass_bind(device, queue, &self.glass_layout, &views[0], &views[0], smooth, back, [blur.noise, blur.saturation, blur.brightness], back, 0.0, true)]
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("glass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment { view, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store } })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&self.glass_pipeline);
        for r in &glass.rects {
            let x0 = r[0].clamp(0, size.0 as i32);
            let y0 = r[1].clamp(0, size.1 as i32);
            let x1 = (r[0] + r[2]).clamp(0, size.0 as i32);
            let y1 = (r[1] + r[3]).clamp(0, size.1 as i32);
            if x1 > x0 && y1 > y0 {
                pass.set_scissor_rect(x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32);
                for g in &through {
                    pass.set_bind_group(0, g, &[]);
                    pass.draw(0..4, 0..1);
                }
            }
        }
    }
}

/// The glass's bind group: what is blurred over the box `back`, its grain and
/// colour, drawn over `at`, and the `mask` whose alpha cuts it (`cut` 0, or
/// an `opaque` mask: not cut).
#[allow(clippy::too_many_arguments)]
fn glass_bind(device: &wgpu::Device, queue: &wgpu::Queue, layout: &wgpu::BindGroupLayout, blurred: &wgpu::TextureView, mask: &wgpu::TextureView, sampler: &wgpu::Sampler, back: [f32; 4], look: [f32; 3], at: [f32; 4], cut: f32, opaque: bool) -> wgpu::BindGroup {
    let uniform = [back[0], back[1], back[2], back[3], look[0], look[1], look[2], 0.0, at[0], at[1], at[2], at[3], cut, if opaque { 1.0 } else { 0.0 }, 0.0, 0.0];
    let buffer = device.create_buffer(&wgpu::BufferDescriptor { label: None, size: 64, usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
    queue.write_buffer(&buffer, 0, as_bytes(&uniform));
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout,
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(blurred) },
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(sampler) },
            wgpu::BindGroupEntry { binding: 2, resource: buffer.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(mask) },
        ],
    })
}

/// A texture, a sampler and eight numbers, as the shaders here take them.
fn bind(device: &wgpu::Device, queue: &wgpu::Queue, layout: &wgpu::BindGroupLayout, view: &wgpu::TextureView, sampler: &wgpu::Sampler, uniform: &[f32; 8]) -> wgpu::BindGroup {
    let buffer = device.create_buffer(&wgpu::BufferDescriptor { label: None, size: 32, usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
    queue.write_buffer(&buffer, 0, as_bytes(uniform));
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout,
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(view) },
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(sampler) },
            wgpu::BindGroupEntry { binding: 2, resource: buffer.as_entire_binding() },
        ],
    })
}

/// What a picture for `owner` has: the quads below its own topmost surface
/// (how many, from the bottom), and whose surfaces are left out of those (0:
/// nobody's). A program with surfaces on this monitor gets what is behind
/// them, without them and without anything above them: a glass wants what is
/// behind it. Before, it got itself on top and worked the background out as
/// «picture = its own + (1 - its alpha) · background»: that cannot be done
/// under its opaque parts (a grid of pictures left holes, which a dome then
/// magnified into view), and another program's surface on top of it (a
/// Vitreus add-on's panel) was taken for background. The picture says so
/// (`WITHOUT_YOU` in its flags). A program with nothing on this monitor
/// (grim, a recorder) gets all of it, as before.
fn below_owner(owners: &[u64], owner: u64) -> (usize, u64) {
    if owner == 0 {
        return (owners.len(), 0);
    }
    owners.iter().rposition(|o| *o == owner).map_or((owners.len(), 0), |k| (k + 1, owner))
}

/// A piece of the monitor as it has just been put together (what the
/// programs and the scene show; not the cursor, which is on its own plane),
/// read back: BGRA, rows with no padding. Copied straight from what was put
/// together when all of it is for pictures too (`direct`); drawn again
/// without what is only for the monitor if not. Read on a thread of its own
/// and handed to whoever asked from there (`ToLayers::Captured`): the
/// monitor goes on meanwhile, instead of waiting for the card.
#[allow(clippy::too_many_arguments)]
fn capture(device: &wgpu::Device, queue: &wgpu::Queue, d: &Drawn, frost: &mut Frost, size: (u32, u32), piece: [i32; 4], target: Option<&wgpu::Texture>, room: &mut Readback, id: u64) {
    let (groups, unshared, bound) = (d.groups, d.unshared, d.bound);
    let x0 = piece[0].clamp(0, size.0 as i32) as u32;
    let y0 = piece[1].clamp(0, size.1 as i32) as u32;
    let x1 = (piece[0] + piece[2]).clamp(x0 as i32, size.0 as i32) as u32;
    let y1 = (piece[1] + piece[3]).clamp(y0 as i32, size.1 as i32) as u32;
    let (w, h) = (x1 - x0, y1 - y0);
    if w == 0 || h == 0 {
        layers::tell(ToLayers::Captured { id, pixels: None });
        return;
    }
    let t_made = std::time::Instant::now();
    let mut encoder = device.create_command_encoder(&Default::default());
    let direct = target.filter(|t| unshared.is_empty() && d.upto >= groups.len() && d.without == 0 && t.usage().contains(wgpu::TextureUsages::COPY_SRC) && t.size().width == size.0 && t.size().height == size.1);
    let source = match direct {
        Some(t) => t.clone(),
        None => {
            if room.texture.as_ref().is_none_or(|t| t.size().width != size.0 || t.size().height != size.1) {
                room.texture = Some(device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("a picture"),
                    size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Bgra8Unorm,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                }));
            }
            let texture = room.texture.clone().unwrap();
            let view = texture.create_view(&Default::default());
            // In the same stretches as the monitor, and with its glass: what is
            // behind a glass that is for pictures too is blurred here as well.
            let mut load = wgpu::LoadOp::Clear(wgpu::Color::BLACK);
            let mut from = 0;
            for (upto, glass) in d.blurs.iter().map(|g| (g.at, Some(g))).filter(|g| g.0 < d.upto && (d.without == 0 || d.owners.get(g.0) != Some(&d.without))).chain(std::iter::once((d.upto.min(groups.len()), None))) {
                {
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("a picture"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &view, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load, store: wgpu::StoreOp::Store } })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    pass.set_pipeline(d.pipeline);
                    pass.set_scissor_rect(x0, y0, w, h);
                    // All that was put together but what is only for the monitor.
                    for k in (from..upto).filter(|i| !unshared.contains(i) && (d.without == 0 || d.owners.get(*i) != Some(&d.without))).filter_map(|i| groups[i]) {
                        pass.set_bind_group(0, &bound[k].group, &[]);
                        pass.draw(0..4, 0..1);
                    }
                }
                load = wgpu::LoadOp::Load;
                from = upto;
                // A glass whose own surface is only for the monitor is not in the picture either.
                let Some(glass) = glass.filter(|_| !unshared.contains(&upto)) else { continue };
                let below: Vec<(&wgpu::Texture, [i32; 4], bool)> = (0..upto).filter(|i| !unshared.contains(i) && (d.without == 0 || d.owners.get(*i) != Some(&d.without))).filter_map(|i| Some((&bound[groups[i]?].texture, d.rects[i].0, d.rects[i].1))).collect();
                let pieces: Vec<(&wgpu::Texture, [i32; 4], bool)> = (upto..upto + glass.pieces).filter_map(|i| Some((&bound[groups.get(i).copied().flatten()?].texture, d.rects[i].0, d.rects[i].1))).collect();
                frost.apply(device, queue, &mut encoder, d.pipeline, d.smooth, &below, glass, &pieces, &view, size);
            }
            texture
        }
    };
    // Into the program's own buffer on the card, with nothing read back.
    if let Some(card) = layers::take_card_target(id) {
        copy_to_card(device, queue, encoder, &source, [x0, y0, w, h], card, room, id);
        return;
    }
    let row = (w * 4).div_ceil(256) * 256;
    let bytes = (row * h) as u64;
    use std::sync::atomic::Ordering::{Acquire, Release};
    room.buffers.retain(|b| b.0 == bytes);
    let (out, busy) = match room.buffers.iter().find(|b| !b.2.load(Acquire)) {
        Some(b) => (b.1.clone(), b.2.clone()),
        None => {
            let b = device.create_buffer(&wgpu::BufferDescriptor { label: Some("a picture, read back"), size: bytes, usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false });
            let busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
            // A few kept; more at once (a slow card) are made and let go.
            if room.buffers.len() < 3 {
                room.buffers.push((bytes, b.clone(), busy.clone()));
            }
            (b, busy)
        }
    };
    busy.store(true, Release);
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo { texture: &source, mip_level: 0, origin: wgpu::Origin3d { x: x0, y: y0, z: 0 }, aspect: wgpu::TextureAspect::All },
        wgpu::TexelCopyBufferInfo { buffer: &out, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: None } },
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
    queue.submit(Some(encoder.finish()));
    let mapped = map_read(&out);
    let t_sub = std::time::Instant::now();
    let direct = direct.is_some();
    let device = device.clone();
    std::thread::spawn(move || {
        wait_mapped(&device, std::slice::from_ref(&mapped), Duration::from_secs(2));
        if mapped.load(Acquire) != MAPPED {
            // (Still mapping, or it failed: that buffer is not used again.)
            layers::tell(ToLayers::Captured { id, pixels: None });
            return;
        }
        let t_map = std::time::Instant::now();
        let pixels = out.slice(..).get_mapped_range().ok().map(|data| {
            let mut pixels = Vec::with_capacity((w * h * 4) as usize);
            if row == w * 4 {
                pixels.extend_from_slice(&data[..(w * h * 4) as usize]);
            } else {
                for y in 0..h {
                    pixels.extend_from_slice(&data[(y * row) as usize..(y * row + w * 4) as usize]);
                }
            }
            pixels
        });
        out.unmap();
        busy.store(false, Release);
        if capture_debug() {
            let ms = |a: std::time::Instant, b: std::time::Instant| (b - a).as_secs_f64() * 1000.0;
            eprintln!("capture ·   {} recorded {:.1} · card {:.1} · copied {:.1} ms", if direct { "direct," } else { "drawn again," }, ms(t_made, t_sub), ms(t_sub, t_map), t_map.elapsed().as_secs_f64() * 1000.0);
        }
        layers::tell(ToLayers::Captured { id, pixels });
    });
}

/// A picture, copied by the card from what was put together into a program's
/// buffer on the card (linux-dmabuf screencopy): told once the card has done it.
/// A glass that bends what is behind it asks like this, many times a second.
#[allow(clippy::too_many_arguments)]
fn copy_to_card(device: &wgpu::Device, queue: &wgpu::Queue, mut encoder: wgpu::CommandEncoder, source: &wgpu::Texture, [x0, y0, w, h]: [u32; 4], card: pleamar::scene::DmabufPiece, room: &mut Readback, id: u64) {
    let refuse = |why: &str| {
        eprintln!("capture · a picture could not go onto the card: {why}");
        layers::tell(ToLayers::CapturedOnCard { id, ok: false });
    };
    let Some(first) = card.planes.first() else { return refuse("the buffer has no memory") };
    // SAFETY: a plain stat of a file descriptor we own.
    let key = unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(std::os::fd::AsRawFd::as_raw_fd(&first.fd), &mut st) != 0 {
            return refuse("the buffer could not be told apart");
        }
        (st.st_dev as u64, st.st_ino as u64)
    };
    let known = room.cards.iter().position(|(k, t)| *k == key && t.size().width == w && t.size().height == h);
    let target = match known {
        Some(k) => room.cards[k].1.clone(),
        None => {
            // (A few kept: a program asks into the same buffer again and again.)
            room.cards.retain(|(k, _)| *k != key);
            if room.cards.len() >= 8 {
                room.cards.remove(0);
            }
            match pleamar::dmabuf::import(device, card, (w, h), wgpu::TextureUses::COPY_DST, wgpu::TextureUsages::COPY_DST, wgpu::TextureUses::UNINITIALIZED) {
                Ok(t) => {
                    room.cards.push((key, t.clone()));
                    t
                }
                Err(e) => return refuse(&e),
            }
        }
    };
    encoder.copy_texture_to_texture(
        wgpu::TexelCopyTextureInfo { texture: source, mip_level: 0, origin: wgpu::Origin3d { x: x0, y: y0, z: 0 }, aspect: wgpu::TextureAspect::All },
        target.as_image_copy(),
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
    queue.submit(Some(encoder.finish()));
    let done = pleamar::Sent::after(queue);
    let device = device.clone();
    std::thread::spawn(move || {
        done.wait(&device, Duration::from_secs(2));
        layers::tell(ToLayers::CapturedOnCard { id, ok: done.finished() });
    });
}

/// Programs' surfaces, each put together on its own over transparent (its
/// pieces from its corner) and read back: a window's menus, for its
/// picture. Answered from a thread of its own once the card has them.
fn read_clients(device: &wgpu::Device, queue: &wgpu::Queue, pipeline: &wgpu::RenderPipeline, sampler: &wgpu::Sampler, asked: Vec<(u64, (u32, u32), Vec<(wgpu::Texture, [i32; 4], bool)>)>, to: Sender<Vec<layers::ClientPicture>>) {
    let layout = pipeline.get_bind_group_layout(0);
    let mut encoder = device.create_command_encoder(&Default::default());
    let mut reads = Vec::new();
    for (id, (w, h), pieces) in asked {
        if w == 0 || h == 0 || pieces.is_empty() {
            continue;
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("a program's surface, read"),
            size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let groups: Vec<wgpu::BindGroup> = pieces
            .iter()
            .map(|(t, r, opaque)| {
                let (fw, fh) = (w as f32, h as f32);
                let uniform = [r[0] as f32 / fw, r[1] as f32 / fh, (r[0] + r[2]) as f32 / fw, (r[1] + r[3]) as f32 / fh, if *opaque { 1.0 } else { 0.0 }, 0.0, 0.0, 0.0];
                let buffer = device.create_buffer(&wgpu::BufferDescriptor { label: None, size: 32, usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
                queue.write_buffer(&buffer, 0, as_bytes(&uniform));
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: None,
                    layout: &layout,
                    entries: &[
                        wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&t.create_view(&Default::default())) },
                        wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(sampler) },
                        wgpu::BindGroupEntry { binding: 2, resource: buffer.as_entire_binding() },
                    ],
                })
            })
            .collect();
        {
            let view = texture.create_view(&Default::default());
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("a program's surface, read"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &view, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store } })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(pipeline);
            for g in &groups {
                pass.set_bind_group(0, g, &[]);
                pass.draw(0..4, 0..1);
            }
        }
        let row = (w * 4).div_ceil(256) * 256;
        let out = device.create_buffer(&wgpu::BufferDescriptor { label: Some("a program's surface, read back"), size: (row * h) as u64, usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo { texture: &texture, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            wgpu::TexelCopyBufferInfo { buffer: &out, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: None } },
            wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        );
        reads.push((id, (w, h), row, out));
    }
    if reads.is_empty() {
        let _ = to.send(Vec::new());
        return;
    }
    queue.submit(Some(encoder.finish()));
    let mapped: Vec<_> = reads.iter().map(|(.., out)| map_read(out)).collect();
    let device = device.clone();
    std::thread::spawn(move || {
        wait_mapped(&device, &mapped, Duration::from_secs(2));
        // Each one that came: one late or failed leaves out only itself.
        let pictures = reads.into_iter().zip(&mapped).filter(|(_, m)| m.load(std::sync::atomic::Ordering::Acquire) == MAPPED).filter_map(|((id, (w, h), row, out), _)| {
            let pixels = {
                let data = out.slice(..).get_mapped_range().ok()?;
                (0..h).flat_map(|y| data[(y * row) as usize..(y * row + w * 4) as usize].to_vec()).collect()
            };
            out.unmap();
            Some(layers::ClientPicture { id, size: (w, h), pixels })
        });
        let _ = to.send(pictures.collect());
    });
}

/// A mapping asked for: 0 while it is on its way, `MAPPED`, or `FAILED`.
const MAPPED: u8 = 1;
const FAILED: u8 = 2;

/// A buffer the card copies into, mapped to be read once it has.
fn map_read(out: &wgpu::Buffer) -> Arc<std::sync::atomic::AtomicU8> {
    let flag = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let set = flag.clone();
    out.slice(..).map_async(wgpu::MapMode::Read, move |r| set.store(if r.is_ok() { MAPPED } else { FAILED }, std::sync::atomic::Ordering::Release));
    flag
}

/// Until none of those mappings is on its way, or that long. The card is
/// asked less often the longer it takes (from a fifth of a millisecond to
/// two): asking costs, and a picture takes it a few milliseconds.
fn wait_mapped(device: &wgpu::Device, mapped: &[Arc<std::sync::atomic::AtomicU8>], most: Duration) {
    let start = std::time::Instant::now();
    let mut step = Duration::from_micros(200);
    let _ = device.poll(wgpu::PollType::Poll);
    while mapped.iter().any(|m| m.load(std::sync::atomic::Ordering::Acquire) == 0) && start.elapsed() < most {
        std::thread::sleep(step);
        step = (step * 2).min(Duration::from_millis(2));
        let _ = device.poll(wgpu::PollType::Poll);
    }
}

/// Where a program's video frame is painted as RGB, to be put together from.
fn rgb_texture(device: &wgpu::Device, (w, h): (u32, u32)) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("a program's video, as RGB"),
        size: wgpu::Extent3d { width: w.max(1), height: h.max(1), depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    })
}

fn client_texture(device: &wgpu::Device, (w, h): (u32, u32)) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("a program's pixels"),
        size: wgpu::Extent3d { width: w.max(1), height: h.max(1), depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

/// A flip has landed on this monitor: the sheets whose frame it carried may
/// paint the next one, and the monitor can be put together again.
/// `at`: when the screen began to show it, on the monotonic clock, and whether
/// that is the card's own time for it (a flip) or a monitor's beat (no screen).
pub fn landed(screen: &Screen, to_render: &Sender<ToRender>, at: Option<(Duration, bool)>) {
    let (lock, cv) = &**screen;
    let mut st = lock.lock().unwrap();
    st.idle = true;
    for id in st.on_flip.drain(..) {
        let _ = to_render.send(ToRender::Frame(id));
    }
    let name = st.name.clone();
    cv.notify_all();
    drop(st);
    layers::tell(ToLayers::Landed(name, at));
}

/// Now on the monotonic clock (the one wp_presentation tells times on).
pub fn monotonic_now() -> Duration {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: a valid timespec for the call to fill.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

fn as_bytes<const N: usize>(v: &[f32; N]) -> &[u8] {
    // SAFETY: N f32 are 4 * N bytes, laid out as the uniform wants them.
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, 4 * N) }
}

thread_local! {
    /// The thread's CPU when the last tally was written.
    static CPU_AT: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
}

/// The CPU this thread has used, in milliseconds.
fn thread_cpu_ms() -> f64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: a valid clock and a timespec of our own to fill.
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) } == 0 {
        return t.tv_sec as f64 * 1000.0 + t.tv_nsec as f64 / 1e6;
    }
    0.0
}

#[cfg(test)]
mod below_owner_tests {
    use super::below_owner;

    #[test]
    fn a_picture_leaves_out_what_is_above_the_program_that_asked() {
        // wallpaper (scene), a window, the shell (7) twice, an add-on (9) above it.
        let owners = [0, 3, 7, 7, 9];
        assert_eq!(below_owner(&owners, 7), (4, 7));
        assert_eq!(below_owner(&owners, 9), (5, 9));
        // grim, with nothing on the monitor, and the scene itself: all of it.
        assert_eq!(below_owner(&owners, 5), (5, 0));
        assert_eq!(below_owner(&owners, 0), (5, 0));
    }
}

/// Direct scanout as the monitor decides it, without a card: what the render says,
/// what is stacked on the monitor, and what the card answered.
#[cfg(test)]
mod direct_tests {
    use super::*;
    use pleamar::SoleWindow;

    struct Nowhere;
    impl Output for Nowhere {
        fn buffer(&mut self, _: &wgpu::Device, _: &[u64]) -> Option<(usize, wgpu::Texture)> {
            None
        }
        fn show(&mut self, _: usize, _: pleamar::Sent, _: &wgpu::Device, _: &wgpu::Queue, _: bool) -> bool {
            false
        }
    }

    /// Says when it is let go of, as `DrmOutput` frees its buffers then.
    struct Kept(std::sync::Arc<Mutex<Vec<&'static str>>>);
    impl Output for Kept {
        fn buffer(&mut self, _: &wgpu::Device, _: &[u64]) -> Option<(usize, wgpu::Texture)> {
            None
        }
        fn show(&mut self, _: usize, _: pleamar::Sent, _: &wgpu::Device, _: &wgpu::Queue, _: bool) -> bool {
            false
        }
    }
    impl Drop for Kept {
        fn drop(&mut self) {
            self.0.lock().unwrap().push("buffers freed");
        }
    }

    /// A screen being put together, by one that takes a moment to stop.
    fn running(said: &std::sync::Arc<Mutex<Vec<&'static str>>>) -> Screen {
        let sc = screen("A".into(), (1920, 1080), Box::new(Kept(said.clone())));
        let output = {
            let mut st = sc.0.lock().unwrap();
            st.running = true;
            st.output.take()
        };
        let (this, said) = (sc.clone(), said.clone());
        std::thread::spawn(move || {
            let st = this.0.lock().unwrap();
            drop(this.1.wait_while(st, |st| !st.quit).unwrap());
            std::thread::sleep(Duration::from_millis(30));
            said.lock().unwrap().push("stopped");
            let mut st = this.0.lock().unwrap();
            st.output = output;
            st.running = false;
            drop(st);
            this.1.notify_all();
        });
        sc
    }

    /// A monitor unplugged: its buffers are freed (each re-plug left three on
    /// the card, until it took no more), and only once its controller is off.
    #[test]
    fn a_monitor_that_goes_frees_its_buffers_after_its_controller() {
        let said = Default::default();
        let sc = running(&said);
        let output = stop(&sc);
        said.lock().unwrap().push("controller off");
        drop(output);
        assert_eq!(*said.lock().unwrap(), ["stopped", "controller off", "buffers freed"]);
    }

    /// The same when it is driven another way (a new mode, scale or turn).
    #[test]
    fn a_monitor_put_up_again_frees_its_old_buffers_after_its_controller() {
        let said: std::sync::Arc<Mutex<Vec<&'static str>>> = Default::default();
        let sc = running(&said);
        assert!(replace_output(&sc, (1280, 720), Box::new(Nowhere), || said.lock().unwrap().push("controller off")));
        assert_eq!(*said.lock().unwrap(), ["stopped", "controller off", "buffers freed"]);
        assert!(!sc.0.lock().unwrap().quit);
    }

    /// A monitor of 1920×1080 with the scene's main surface over all of it, and a
    /// program's buffer of that size known as `number`.
    fn monitor(name: &str, number: u64) -> (Screen, LayerFrames) {
        use smithay::backend::allocator::{dmabuf::DmabufFlags, Fourcc, Modifier};
        let (tx, _rx) = std::sync::mpsc::channel();
        let sc = screen(name.into(), (1920, 1080), Box::new(Nowhere));
        {
            let mut st = sc.0.lock().unwrap();
            st.direct.plane = vec![(scanout::XRGB8888, 0)];
            // Its first frame was put together (that gives the monitor its mode).
            st.anew = false;
            let mut l = layer(1, 0, &Surface::default(), (1920, 1080), 1.0);
            l.main = true;
            l.rect = [0, 0, 1920, 1080];
            st.layers.push(l);
        }
        let fd: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let mut b = Dmabuf::builder((1920, 1080), Fourcc::Xrgb8888, Modifier::Linear, DmabufFlags::empty());
        b.add_plane(fd, 0, 0, 1920 * 4);
        let buffer = scanout::Buffer { size: (1920, 1080), format: scanout::XRGB8888, modifier: 0, planes: 1, opaque: true };
        scanout::note(number, scanout::Known { dmabuf: b.build().unwrap(), buffer, what: "window 1 (mpv)".into() });
        (sc.clone(), LayerFrames::new(sc, 1, (1920, 1080), tx))
    }
    fn alone(buffer: u64) -> Result<SoleWindow, &'static str> {
        Ok(SoleWindow { buffer, opaque: true })
    }
    fn card_says(sc: &Screen, yes: bool) {
        let mut st = sc.0.lock().unwrap();
        let p = st.direct.test.take().expect("the card was to be asked");
        st.direct.tested.push(((p.format, p.modifier), if yes { Ok(()) } else { Err("EINVAL".into()) }));
    }

    #[test]
    fn a_window_alone_goes_straight_once_the_card_said_yes_and_leaving_puts_it_all_together() {
        let (sc, mut lf) = monitor("TEST-1", 9101);
        assert!(!lf.sole_window(alone(9101)), "first the card is asked; meanwhile it is put together");
        card_says(&sc, true);
        assert!(lf.sole_window(alone(9101)));
        assert_eq!(sc.0.lock().unwrap().direct.now.as_ref().map(|n| n.0.buffer), Some(9101));
        // The card is not asked again for the same format and layout.
        assert!(lf.sole_window(alone(9101)));
        assert!(sc.0.lock().unwrap().direct.test.is_none());
        // Something of the scene over it: put together again, all of it.
        sc.0.lock().unwrap().changed_all = false;
        assert!(!lf.sole_window(Err("the scene draws over the window")));
        let st = sc.0.lock().unwrap();
        assert!(st.direct.now.is_none() && st.changed_all);
    }

    #[test]
    fn a_refusal_a_capture_or_a_programs_surface_over_it_keep_it_put_together() {
        let (sc, mut lf) = monitor("TEST-2", 9201);
        assert!(!lf.sole_window(alone(9201)));
        card_says(&sc, false);
        assert!(!lf.sole_window(alone(9201)), "the card said no: never again for that format");
        assert!(sc.0.lock().unwrap().direct.test.is_none());

        let (sc, mut lf) = monitor("TEST-3", 9301);
        lf.sole_window(alone(9301));
        card_says(&sc, true);
        sc.0.lock().unwrap().captures.push((1, [0, 0, 10, 10], false, 5));
        assert!(!lf.sole_window(alone(9301)), "somebody is copying the monitor");
        sc.0.lock().unwrap().captures.clear();
        assert!(lf.sole_window(alone(9301)));
        // A buffer it does not know (shared memory) or of another size.
        assert!(!lf.sole_window(alone(424242)));
        // The scene's surface not covering the monitor.
        sc.0.lock().unwrap().layers[0].rect = [0, 0, 1920, 1000];
        assert!(!lf.sole_window(alone(9301)));
    }

    #[test]
    fn the_monitors_thread_flips_waits_and_puts_it_together_again_whole() {
        let (sc, mut lf) = monitor("TEST-4", 9401);
        lf.sole_window(alone(9401));
        let mut st = sc.0.lock().unwrap();
        let p = match direct_step(&mut st) {
            DirectStep::Test(p) => p,
            other => panic!("the card first: {other:?}"),
        };
        after_test(&mut st, &p, Ok(()));
        assert_eq!(direct_step(&mut st), DirectStep::Compose, "this frame was painted: put together");
        drop(st);
        assert!(lf.sole_window(alone(9401)));
        let mut st = sc.0.lock().unwrap();
        let DirectStep::Flip(p, _) = direct_step(&mut st) else { panic!("a flip to it") };
        assert!(!after_flip(&mut st, &p, "window 1", Ok(true)));
        assert!(!st.idle && st.on_flip == vec![1]);
        // Already on screen: nothing to do until something changes.
        assert_eq!(direct_step(&mut st), DirectStep::Wait { repaint: false });
        // A notification over it (only the monitor sees it): left, and the render paints again.
        st.changed_all = false;
        st.captures.push((1, [0, 0, 1, 1], false, 5));
        assert_eq!(direct_step(&mut st), DirectStep::Wait { repaint: true });
        assert!(st.direct.now.is_none() && st.changed_all);
        // Until the scene presents a fresh frame, the old one is not put together.
        assert_eq!(direct_step(&mut st), DirectStep::Wait { repaint: false });
        st.fresh.push(1);
        assert_eq!(direct_step(&mut st), DirectStep::Compose);
        assert_eq!(st.direct.shown, None);
    }

    #[test]
    fn a_refused_flip_leaves_and_is_not_tried_again() {
        let (sc, mut lf) = monitor("TEST-5", 9501);
        lf.sole_window(alone(9501));
        card_says(&sc, true);
        assert!(lf.sole_window(alone(9501)));
        let mut st = sc.0.lock().unwrap();
        let DirectStep::Flip(p, _) = direct_step(&mut st) else { panic!("a flip to it") };
        st.changed_all = false;
        assert!(after_flip(&mut st, &p, "window 1", Err("EINVAL".into())), "the render paints again");
        assert!(st.direct.now.is_none() && st.changed_all && st.direct.stale);
        drop(st);
        assert!(!lf.sole_window(alone(9501)), "that format is refused now");
        // Given back by another TTY while it went straight: left.
        let (sc, mut lf) = monitor("TEST-6", 9601);
        lf.sole_window(alone(9601));
        card_says(&sc, true);
        assert!(lf.sole_window(alone(9601)));
        let mut st = sc.0.lock().unwrap();
        st.anew = true;
        assert_eq!(direct_step(&mut st), DirectStep::Wait { repaint: true });
    }
}
