//! 插件进程的 STA 窗口线程。脚本只将增量写入有界队列，绘图期间不持锁。
use super::*;
use std::sync::{Arc, Mutex};
use windows::core::w;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::System::Threading::{CreateEventW, SetEvent};

pub(crate) enum Output {
    Input(String),
    Notice(Notice),
}
pub(super) struct Bridge(Box<dyn Fn(Output) + Send>);
impl Bridge {
    pub(super) fn input(&self, data: String) {
        (self.0)(Output::Input(data));
    }
    pub(super) fn notice(&self, n: Notice) {
        (self.0)(Output::Notice(n));
    }
}

pub(super) fn interactive(active: bool) {
    use windows::Win32::System::Threading::*;
    let class = if active {
        NORMAL_PRIORITY_CLASS
    } else {
        BELOW_NORMAL_PRIORITY_CLASS
    };
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), class);
    }
}

struct Start {
    id: String,
    dir: std::path::PathBuf,
    wide: bool,
    files: bool,
    bridge: Bridge,
}
#[derive(Default)]
struct Pending {
    layout: Option<Layout>,
    peers: std::collections::HashMap<String, Vec<crate::live::PeerLayer>>,
    patches: Vec<Put>,
    canvases: Vec<crate::raster::Request>,
    commands: Vec<(String, String)>,
    stop: bool,
}
struct Mail {
    pending: Mutex<Pending>,
    event: isize,
}
impl Drop for Mail {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(HANDLE(self.event as _));
        }
    }
}
impl Mail {
    fn wake(&self) {
        unsafe {
            let _ = SetEvent(HANDLE(self.event as _));
        }
    }
}
pub(crate) struct Renderer {
    start: Option<Start>,
    mail: Arc<Mail>,
}
impl Drop for Renderer {
    fn drop(&mut self) {
        self.mail.pending.lock().unwrap().stop = true;
        self.mail.wake();
    }
}
impl Renderer {
    pub fn new(
        id: String,
        dir: std::path::PathBuf,
        wide: bool,
        files: bool,
        layout: Layout,
        send: impl Fn(Output) + Send + 'static,
    ) -> Option<Self> {
        let event = unsafe { CreateEventW(None, false, false, None).ok()?.0 as isize };
        let pending = Mutex::new(Pending {
            layout: Some(layout),
            ..Default::default()
        });
        Some(Self {
            start: Some(Start {
                id,
                dir,
                wide,
                files,
                bridge: Bridge(Box::new(send)),
            }),
            mail: Arc::new(Mail { pending, event }),
        })
    }
    fn ensure(&mut self) {
        if let Some(init) = self.start.take() {
            let mail = self.mail.clone();
            std::thread::Builder::new()
                .name("plugin-render".into())
                .spawn(move || {
                    if let Err(e) = unsafe { run(init, mail) } {
                        crate::config::log(&format!("插件窗口初始化失败: {e}"));
                        // 只结束当前插件，主程序按该实例的重启次数处理。
                        std::process::exit(1);
                    }
                })
                .expect("plugin render thread");
        }
        self.mail.wake();
    }
    pub fn submit(&mut self, mut p: Put) {
        {
            let mut q = self.mail.pending.lock().unwrap();
            if q.patches
                .iter_mut()
                .rev()
                .find(|v| v.name == p.name)
                .is_some_and(|v| v.join(&mut p))
            {
                return;
            }
            if q.patches.len() >= 64 {
                // 删除是顺序屏障，不能跨过删除合并。
                if p.gone {
                    q.patches.retain(|old| old.name != p.name);
                }
                if q.patches.len() >= 64 {
                    return;
                }
            }
            q.patches.push(p);
        }
        self.ensure();
    }
    pub fn peer(&self, id: &str, items: &[crate::live::PeerLayer]) {
        self.mail
            .pending
            .lock()
            .unwrap()
            .peers
            .insert(id.into(), items.to_vec());
        if self.start.is_none() {
            self.mail.wake();
        }
    }
    pub fn paint(&mut self, q: crate::raster::Request) {
        let mut mail = self.mail.pending.lock().unwrap();
        if mail.canvases.len() < 12 {
            mail.canvases.push(q);
        }
        drop(mail);
        self.ensure();
    }
    pub fn command(&mut self, name: &str, data: &str) {
        {
            let mut q = self.mail.pending.lock().unwrap();
            if name == "@layout" {
                q.layout = serde_json::from_str(data).ok();
            } else if self.start.is_none() && q.commands.len() < 64 {
                q.commands.push((name.into(), data.into()));
            }
        }
        if self.start.is_none() {
            self.mail.wake();
        }
    }
}

impl Scene {
    fn layout(&mut self, layout: Layout, ctl: HWND) {
        // 按住时也可能切进游戏。不能等到窗口收到松手才把插件降回后台。
        if self.game_first != layout.game_first {
            self.game_first = layout.game_first;
            if self.layers.iter().any(|l| l.down) { interactive(!self.game_first); }
        }
        let before = self.cfg.render;
        self.cfg.o = layout.opts;
        self.cfg.tones = layout.tones;
        self.tall = layout.tall;
        self.displays = layout
            .screens
            .into_iter()
            .enumerate()
            .map(|(i, d)| {
                let [left, top, right, bottom] = d.rect;
                (
                    d.tag,
                    Spot {
                        at: i.checked_sub(1),
                        mon: d.mon,
                        rect: RECT {
                            left,
                            top,
                            right,
                            bottom,
                        },
                        scale: d.scale,
                        hz: d.hz,
                        full: d.full,
                    },
                )
            })
            .collect();
        if before != self.cfg.render && self.g.revive(self.cfg.render).is_ok() {
            self.icons.clear();
            self.layer_reset_device();
        }
        crate::app::look(&mut self.g, &self.cfg, &mut self.layers);
        self.g.dark = layout.dark;
        self.wall(ctl);
        self.layer_tick();
        self.layer_redraw();
    }
    fn wall(&self, ctl: HWND) {
        if self.cfg.accent_auto
            || self
                .layers
                .iter()
                .any(|l| l.deep && self.cfg.desk_ink || l.glass.is_some())
        {
            crate::wall::load(
                ctl,
                self.displays
                    .iter()
                    .map(|(_, p)| (p.mon, p.rect, (self.cfg.bar_total() * p.scale) as i32))
                    .collect(),
            );
        }
    }
    fn control(&mut self, name: &str, data: &str, ctl: HWND) {
        match name {
            "@redraw" => {
                crate::app::sync_glass(&mut self.g, &self.cfg, &mut self.layers);
                self.wall(ctl);
                self.layer_redraw();
            }
            "@pick" => {
                if let Ok((name, active)) = serde_json::from_str::<(String, bool)>(data) {
                    if let Some(l) = self.layers.iter_mut().find(|l| l.name == name) {
                        l.pick = active.then(Instant::now);
                        l.dirty = true;
                        self.layer_draw();
                    }
                }
            }
            "@place" => {
                if let Ok((name, to)) = serde_json::from_str::<(String, (f32, f32))>(data) {
                    if let Some(k) = self.layers.iter().position(|l| l.name == name) {
                        let p = self.spot_or(&self.layers[k].screen);
                        let l = &mut self.layers[k];
                        l.off = (l.off.0 + to.0 - l.at.0, l.off.1 + to.1 - l.at.1);
                        (l.at, l.place, l.dirty) = (to, Some(to), true);
                        let (x, y) = p.pos(to);
                        l.surf.shift(x, y);
                        self.bridge.input(format!(
                            "{{\"name\":{},\"type\":\"place\",\"x\":{:.1},\"y\":{:.1}}}",
                            crate::live::quote(&name),
                            to.0,
                            to.1
                        ));
                        self.layer_draw();
                    }
                }
            }
            "@raise" => {
                if let Some(l) = self
                    .layers
                    .iter()
                    .find(|l| l.name == data && !l.deep && l.surf.shown.get())
                {
                    l.surf.raise();
                }
            }
            #[cfg(feature = "shot")]
            "@shot" => self.shot(data),
            _ => {}
        }
    }
    #[cfg(feature = "shot")]
    fn shot(&mut self, data: &str) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
            return;
        };
        let Some(l) = self
            .layers
            .iter()
            .find(|l| Some(l.name.as_str()) == v["name"].as_str())
        else {
            return;
        };
        let h = l.surf.hwnd.0 as isize;
        if let Some(path) = v["save"].as_str() {
            l.surf.save(std::path::Path::new(path));
        } else if let Some(d) = v["wheel"].as_i64() {
            self.layer_wheel(h, d as i32);
        } else if let Some(kind) = v["kind"].as_str() {
            *crate::shot::CURSOR.lock().unwrap() = serde_json::from_value(v["pt"].clone()).ok();
            self.layer_mouse(h, kind, v["button"].as_u64().unwrap_or_default() as u8);
            *crate::shot::CURSOR.lock().unwrap() = None;
        }
    }
    fn input(&mut self, e: crate::Ev, more: &mut bool) {
        use crate::Ev::*;
        match e {
            Move(h, _, _) => {
                self.layer_mouse(h, "move", 0);
            }
            Leave(h) => {
                self.layer_mouse(h, "leave", 0);
            }
            Down(h, b, _, _) => {
                self.layer_mouse(h, "down", b);
            }
            Up(h, b, _, _) => {
                self.layer_mouse(h, "up", b);
            }
            Cancel(h) => {
                self.layer_mouse(h, "cancel", 0);
            }
            Wheel(h, d) => {
                self.layer_wheel(h, d);
            }
            Drop(h, files, _, _) if self.files => {
                if let Some(l) = self
                    .layers
                    .iter()
                    .find(|l| l.surf.hwnd.0 as isize == h && l.takes_files)
                {
                    let paths = files
                        .into_iter()
                        .filter(|f| f.len() < 4096)
                        .take(16)
                        .collect();
                    self.bridge.notice(Notice::Drop(l.name.clone(), paths));
                }
            }
            Note(crate::NOTE_ICON) => *more = true,
            Note(crate::NOTE_WALL) => {
                if self.cfg.accent_auto {
                    if let Some(w) = crate::wall::get() {
                        self.g.accent = rgba(w.tone, 1.);
                    }
                }
                self.layer_redraw();
            }
            _ => {}
        }
    }
    // 分层位图在插件自己的设备上离屏绘制。帧头和像素共用一次 stdout 锁，
    // 不会与 JS 的 JSON 行交错；主进程的管道线程负责完整读出后再通知 UI。
    fn paint(&self, surface: &mut Option<Surface>, req: &crate::raster::Request) -> bool {
        use std::io::Write;
        let Some((w, h, scale)) = req.extent() else {
            return true;
        };
        if surface.is_none() {
            *surface = Surface::bare(crate::SURF_CLASS, false, scale).ok();
        }
        let Some(buf) = surface else { return true };
        let mut files = std::collections::HashMap::new();
        for (f, n) in canvas::pics(&req.ops, req.zoom, req.scale) {
            let image = files.entry((f, n)).or_insert_with(|| {
                crate::panel::pic_file(&self.id, &self.dir, f).map_or(AppIcon::Missing, |p| {
                    self.icons.picture(&p.to_string_lossy(), n, true)
                })
            });
            if matches!(image, AppIcon::Wait) {
                return false;
            }
        }
        buf.scale = scale;
        buf.place(0, 0, w as i32, h as i32);
        let ok = buf.draw_hidden(&self.g, 255, |g| {
            g.ink.set(req.ink);
            canvas::draw(
                g,
                R::new(0., 0., req.size[0], req.size[1]),
                req.zoom,
                req.scale,
                &req.ops,
                |f, n| match files.get(&(f, n)) {
                    Some(AppIcon::Ready(b)) => Some(b.clone()),
                    _ => None,
                },
            );
            g.ink.set(0);
        });
        if !ok {
            return true;
        }
        if let Some(px) = buf
            .pixels()
            .filter(|b| Some(b.len()) == crate::raster::bytes(w, h))
        {
            let mut o = std::io::stdout().lock();
            let _ = writeln!(o, "DGPIX {} {w} {h}", req.ticket)
                .and_then(|_| o.write_all(&px))
                .and_then(|_| o.flush());
        }
        true
    }
    fn windows(&self) -> Vec<Window> {
        self.layers
            .iter()
            .map(|l| Window {
                name: l.name.clone(),
                at: l.at,
                size: l.size,
                screen: l.screen.clone(),
                hit: l.hit,
                deep: l.deep,
                shown: l.surf.shown.get(),
                files: l.takes_files,
                hwnd: l.surf.hwnd.0 as isize,
                x: l.surf.x,
                y: l.surf.y,
                w: l.surf.w,
                h: l.surf.h,
                scale: l.surf.scale,
            })
            .collect()
    }
}

const TRIM_AFTER: Duration = Duration::from_secs(5);

// 只使用嵌入画布的插件不需要检查鼠标和桌面窗口。资源清理完毕后可一直等消息。
fn wait_ms(now: Instant, deadlines: [Option<Instant>; 3], more: bool, painting: bool) -> u32 {
    let timeout = if more { 1 } else if painting { 6 } else { u32::MAX };
    let Some(at) = deadlines.into_iter().flatten().min() else { return timeout };
    let ms = at.saturating_duration_since(now).as_nanos().div_ceil(1_000_000);
    ms.clamp(1, timeout as u128) as u32
}

fn frame_rate(game_first: bool, hz: u32) -> u32 {
    if game_first { 20 } else { hz.clamp(60, 240) }
}

unsafe fn run(init: Start, mail: Arc<Mail>) -> windows::core::Result<()> {
    OleInitialize(None)?;
    let hi: HINSTANCE = GetModuleHandleW(None)?.into();
    RegisterClassW(&WNDCLASSW {
        lpfnWndProc: Some(crate::surf_proc),
        hInstance: hi,
        lpszClassName: crate::SURF_CLASS,
        ..Default::default()
    });
    RegisterClassW(&WNDCLASSW {
        lpfnWndProc: Some(crate::ctl_proc),
        hInstance: hi,
        lpszClassName: crate::CTL_CLASS,
        ..Default::default()
    });
    let ctl = crate::ctl_window(w!("plugin-render"))?;
    let initial = mail.pending.lock().unwrap().layout.take().unwrap();
    let mut scene = Scene {
        id: init.id,
        dir: init.dir,
        bridge: init.bridge,
        wide: init.wide,
        files: init.files,
        displays: vec![],
        game_first: false,
        tall: 0,
        peers: Default::default(),
        layers: vec![],
        icons: Icons::new(ctl),
        g: Gfx::new(initial.opts.render)?,
        cfg: crate::config::Config {
            o: initial.opts,
            ..Default::default()
        },
        layer_due: false,
        layer_schedule: Default::default(),
    };
    scene.layout(initial, ctl);
    let mut windows = vec![];
    let mut surface = None;
    let mut canvases = std::collections::VecDeque::new();
    let mut more = false;
    let mut next = Instant::now();
    let mut tick = next;
    let mut trim = Some(next + TRIM_AFTER);
    let mut last_canvas = None;
    let handles = [HANDLE(mail.event as _)];
    loop {
        // 窗口回调重入时只入队，回到循环再处理。
        let mut m = MSG::default();
        for _ in 0..64 {
            if !PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                break;
            }
            if m.message == WM_QUIT {
                break;
            }
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
        let pending = std::mem::take(&mut *mail.pending.lock().unwrap());
        if pending.stop {
            break;
        }
        if let Some(layout) = pending.layout {
            scene.layout(layout, ctl);
        }
        for (id, items) in pending.peers {
            if items.is_empty() {
                scene.peers.remove(&id);
            } else {
                scene.peers.insert(id, items);
            }
        }
        if !pending.patches.is_empty() {
            let had_wall = scene.layers.iter().any(|l| l.deep || l.glass.is_some());
            scene.layer_put(pending.patches);
            if !had_wall && scene.layers.iter().any(|l| l.deep || l.glass.is_some()) {
                scene.wall(ctl);
            }
        }
        for q in pending.canvases {
            if canvases.len() < 16 {
                canvases.push_back(q);
            }
        }
        for (name, data) in pending.commands {
            scene.control(&name, &data, ctl);
        }
        while let Some(e) = crate::QUEUE.with(|q| q.borrow_mut().pop_front()) {
            scene.input(e, &mut more);
        }
        if more {
            more = scene.icons.drain_layer_pics(&scene.g);
            scene.layer_draw();
        }
        let now = Instant::now();
        if !scene.layers.is_empty() && now >= tick {
            scene.layer_tick();
            tick = now + Duration::from_millis(LOOK as u64);
        }
        if scene.g.lost.get() {
            scene.g.revive(scene.cfg.render)?;
            scene.icons.clear();
            scene.layer_reset_device();
            scene.layer_redraw();
        }
        if !scene.layers.is_empty() || !canvases.is_empty() {
            trim.get_or_insert(now + TRIM_AFTER);
        }
        if trim.is_some_and(|t| now >= t) {
            if canvases.is_empty() && last_canvas.is_some_and(|t| now.saturating_duration_since(t) >= TRIM_AFTER) {
                surface = None;
                last_canvas = None;
            }
            let idle = scene.layers.is_empty() && canvases.is_empty() && last_canvas.is_none();
            if idle {
                scene.icons.clear();
            } else {
                scene.icons.pics_trim(&[], false);
            }
            let again = scene.g.slim();
            if idle && !again {
                scene.g.relax();
                trim = None;
            } else {
                trim = Some(now + TRIM_AFTER);
            }
        }
        if scene.layer_due && now >= next {
            scene.layer_frame();
            let hz = scene
                .displays
                .iter()
                .map(|(_, p)| p.hz)
                .max()
                .unwrap_or(60);
            next = now + Duration::from_secs_f64(1. / frame_rate(scene.game_first, hz) as f64);
            if let Some(resume) = scene.layer_schedule.resume {
                next = next.max(resume);
            }
        }
        for _ in 0..canvases.len().min(3) {
            let q = canvases.pop_front().unwrap();
            last_canvas = Some(Instant::now());
            if !scene.paint(&mut surface, &q) {
                canvases.push_back(q);
            }
        }
        let snapshot = scene.windows();
        if windows != snapshot {
            windows = snapshot;
            scene.bridge.notice(Notice::Windows(windows.clone()));
        }
        if !crate::QUEUE.with(|q| q.borrow().is_empty()) {
            continue;
        }
        let wait = wait_ms(
            Instant::now(),
            [(!scene.layers.is_empty()).then_some(tick), scene.layer_due.then_some(next), trim],
            more,
            !canvases.is_empty(),
        );
        MsgWaitForMultipleObjectsEx(Some(&handles), wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
    }
    if scene.layers.iter().any(|l| l.down) {
        interactive(false);
    }
    drop(surface);
    drop(scene);
    let _ = DestroyWindow(ctl);
    OleUninitialize();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_limits_plugin_frames_and_old_layouts_default_to_desktop() {
        let mut layout = serde_json::to_value(test_layout()).unwrap();
        layout.as_object_mut().unwrap().remove("game_first");
        let old: Layout = serde_json::from_value(layout.clone()).unwrap();
        assert!(!old.game_first);
        assert_eq!(frame_rate(old.game_first, 144), 144);
        layout["game_first"] = true.into();
        let playing: Layout = serde_json::from_value(layout).unwrap();
        assert_ne!(playing, old);
        assert_eq!(frame_rate(playing.game_first, 240), 20);
        assert_eq!(frame_rate(playing.game_first, 60), 20);
        assert_eq!(frame_rate(old.game_first, 360), 240);
    }

    #[test]
    fn idle_canvas_waits_for_messages_without_polling() {
        let now = Instant::now();
        let tick = now + Duration::from_millis(LOOK.into());
        let next = now + Duration::from_millis(8);
        let trim = now + TRIM_AFTER;
        assert_eq!(wait_ms(now, [None; 3], false, false), u32::MAX);
        assert_eq!(wait_ms(now, [None, None, Some(trim)], false, false), 5000);
        assert_eq!(wait_ms(now, [Some(tick), None, Some(trim)], false, false), LOOK);
        assert_eq!(wait_ms(now, [Some(tick), Some(next), Some(trim)], false, false), 8);
        assert_eq!(wait_ms(now, [None; 3], false, true), 6);
        assert_eq!(wait_ms(now, [None; 3], true, false), 1);
    }
}
