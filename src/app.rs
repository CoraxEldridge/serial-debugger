use crate::{
    console::{self, LineEnding},
    serial::{self, FlowKind, ParityKind, PortConfig, PortScanner},
    settings::{SendKey, Settings, ThemeChoice},
    workspace::{Store, Workspace},
};
use gpui::{prelude::*, *};
use gpui_component::{
    Theme, ThemeMode,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
};
use gpui_kit_assets::IconName as I;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
mod table;
mod view;
fn material(value: u8) -> WindowBackgroundAppearance {
    match value {
        0 => WindowBackgroundAppearance::Blurred,
        1 => WindowBackgroundAppearance::MicaBackdrop,
        _ => WindowBackgroundAppearance::Opaque,
    }
}
pub fn run(settings: Settings) {
    let (ws, store) = match Store::open(settings) {
        Ok(pair) => pair,
        Err(e) => {
            crate::show_message("工作区加载失败", &e.to_string());
            return;
        }
    };
    gpui_platform::application()
        .with_assets(gpui_kit_assets::AllAssets)
        .run(move |cx| {
            gpui_component::init(cx);
            let [w, h] = ws.defaults.window_size.unwrap_or([1220., 810.]);
            let bounds = Bounds::centered(
                None,
                size(px(w.clamp(900., 4096.)), px(h.clamp(560., 2400.))),
                cx,
            );
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit()
                }
            })
            .detach();
            let window = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(900.), px(560.))),
                    titlebar: Some(TitlebarOptions {
                        title: Some("串口调试工具".into()),
                        appears_transparent: cfg!(windows),
                        ..Default::default()
                    }),
                    window_background: material(ws.material),
                    ..Default::default()
                },
                move |window, cx| {
                    let view = cx.new(|cx| Desk::new(ws, store, window, cx));
                    cx.new(|cx| gpui_base::Root::new(view, window, cx))
                },
            );
            cx.spawn(async move |cx| {
                if let Err(e) = window.await {
                    crate::show_message("启动失败", &e.to_string());
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
            cx.activate(true);
        });
}
#[derive(Clone, Copy, PartialEq)]
enum Panel {
    Config,
    Manual,
    Settings,
    History,
    Forget,
    Clear,
    Records,
    Timer,
}
#[derive(Clone)]
enum Cmd {
    Menu(Panel),
    Dismiss,
    Apply,
    Select(u64),
    Choose(String),
    Refresh,
    Sidebar,
    Connect,
    Send,
    Pause,
    Hex,
    Time,
    Split,
    Follow,
    Latest,
    Copy,
    Export,
    Encoding,
    Ending,
    History(usize),
    Timer,
    Theme(ThemeChoice),
    Material(u8),
    Opacity(u8),
    SendKey(SendKey),
    Dtr,
    Rts,

    Baud(usize),
    Bits(u8),
    Parity(ParityKind),
    Stop(u8),
    Flow(FlowKind),
    Min,
    Max,
    Close,
}
struct Desk {
    ws: Workspace,
    store: Store,
    editor: Entity<TextareaState>,
    fields: Vec<Entity<InputState>>,
    panel: Option<Panel>,
    config: PortConfig,
    scanner: PortScanner,
    ports: Vec<serial::PortDesc>,
    last_scan: Instant,
    last_save: Instant,
    dirty: bool,
    list: ListState,
    table: table::Table,
    dark: bool,
    notice: String,
    narrow: bool,
    focus: FocusHandle,
    resizing: bool,
    offsets: std::collections::HashMap<u64, ListOffset>,
}
impl Drop for Desk {
    fn drop(&mut self) {
        for s in &mut self.ws.sessions {
            s.close()
        }
        if let Err(e) = self.store.save(&mut self.ws, true) {
            let _ = crate::write_crash_log(&e);
        }
    }
}
impl Desk {
    fn new(ws: Workspace, store: Store, w: &mut Window, cx: &mut Context<Self>) -> Self {
        let editor = cx.new(|cx| {
            TextareaState::new(w, cx)
                .auto_grow(2, 7)
                .submit_on_enter(true)
                .placeholder("输入要发送的内容…")
                .default_value(ws.sessions[ws.index()].draft.clone())
        });
        cx.subscribe_in(&editor, w, |this, editor, event: &InputEvent, w, cx| {
            if this.panel.is_some() {
                return;
            }
            match event {
                InputEvent::Change => {
                    let i = this.ws.index();
                    this.ws.sessions[i].draft = editor.read(cx).value().to_string();
                    this.dirty = true;
                    cx.notify()
                }
                InputEvent::PressEnter {
                    secondary,
                    shift: false,
                } if !editor.read(cx).is_composing() => {
                    if *secondary == (this.ws.defaults.send_key == SendKey::CtrlEnter) {
                        this.action(Cmd::Send, w, cx)
                    } else {
                        editor.update(cx, |e, cx| e.insert("\n", w, cx))
                    }
                }
                _ => {}
            }
        })
        .detach();
        let fields = (0..5)
            .map(|_| cx.new(|cx| InputState::new(w, cx)))
            .collect::<Vec<_>>();
        for f in &fields {
            cx.observe(f, |_, _, cx| cx.notify()).detach();
        }
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(delay) = this.update(cx, |this, cx| this.tick(cx)) else {
                    break;
                };
                cx.background_executor()
                    .timer(Duration::from_millis(delay))
                    .await;
            }
        })
        .detach();
        let focus = cx.focus_handle();
        w.focus(&focus, cx);
        let mut desk = Self {
            focus,
            ws,
            store,
            editor,
            fields,
            panel: None,
            config: PortConfig::default(),
            scanner: PortScanner::new(),
            ports: vec![],
            last_scan: Instant::now() - Duration::from_secs(3),
            last_save: Instant::now(),
            dirty: true,
            list: ListState::new(0, ListAlignment::Top, px(400.)),
            table: table::Table::default(),
            dark: false,
            notice: String::new(),
            narrow: false,
            resizing: false,
            offsets: Default::default(),
        };
        desk.theme(w, cx);
        desk.sync(true);
        desk
    }
    fn theme(&mut self, w: &Window, cx: &mut App) {
        self.dark = match self.ws.defaults.theme {
            ThemeChoice::System => matches!(
                w.appearance(),
                WindowAppearance::Dark | WindowAppearance::VibrantDark
            ),
            ThemeChoice::Dark => true,
            _ => false,
        };
        Theme::change(
            if self.dark {
                ThemeMode::Dark
            } else {
                ThemeMode::Light
            },
            None,
            cx,
        );
        Theme::global_mut(cx).tokens.background = transparent_black().into();
    }
    fn sync(&mut self, reset: bool) {
        let s = &self.ws.sessions[self.ws.index()];
        let rows = s.live.frozen.as_ref().unwrap_or(&s.live.console.rows);
        let old = self.table.len();
        let (drop, changed, added) = self.table.update(rows, reset);
        if reset || drop == old {
            self.list.reset(self.table.len());
            self.list.set_follow_mode(if s.options.auto_scroll {
                FollowMode::Tail
            } else {
                FollowMode::Normal
            });
        } else {
            if drop > 0 {
                self.list.splice(0..drop, 0);
            }
            let kept = old - drop;
            if added > 0 || changed > 0 {
                self.list.splice(kept - changed..kept, added);
            }
        }
    }
    fn tick(&mut self, cx: &mut Context<Self>) -> u64 {
        let mut redraw = false;
        let mut delay = 120;
        if self.last_scan.elapsed().as_secs() >= 2 {
            self.scanner.request();
            self.last_scan = Instant::now();
        }
        if let Some(result) = self.scanner.try_result() {
            match result {
                Ok(list) => {
                    redraw |= self.ports != list;
                    self.ports = list;
                    if self.ws.projects.len() == 1
                        && self.ws.projects[0].cfg.path.is_empty()
                        && let Some(port) = self.ports.first()
                    {
                        self.ws.projects[0].cfg.path = port.name.clone();
                        self.dirty = true;
                        redraw = true
                    }
                }
                Err(e) => {
                    self.notice = e;
                    redraw = true
                }
            }
            redraw |= self.panel.is_some();
        }
        let dt = self.last_save.elapsed().as_secs_f64();
        for s in &mut self.ws.sessions {
            if !s.live.link.is_open() {
                continue;
            }
            delay = if s.live.auto.is_some() {
                5
            } else {
                delay.min(20)
            };
            if s.tick(self.ws.selected == s.id) {
                redraw = true;
                self.dirty = true
            }
            if dt >= 1. {
                let c = &s.live.console;
                let (rx, tx) = s.live.last;
                s.live.rates = ((c.rx_bytes - rx) as f64 / dt, (c.tx_bytes - tx) as f64 / dt);
                s.live.last = (c.rx_bytes, c.tx_bytes);
                s.live.modem = s.live.link.modem_lines();
                redraw = true;
            }
        }
        if dt >= 1. {
            self.last_save = Instant::now();
            if let Some(e) = self.store.failed() {
                for s in &mut self.ws.sessions {
                    s.live.saved = 0;
                }
                self.dirty = true;
                self.notice = format!("保存失败，正在重试 · {e}");
                redraw = true;
            }
            if self.dirty {
                match self.store.save(&mut self.ws, false) {
                    Ok(()) => self.dirty = false,
                    Err(e) => {
                        self.notice = e;
                        redraw = true
                    }
                }
            }
        }
        if redraw {
            self.sync(false);
            cx.notify()
        }
        delay
    }
    fn set_field(&self, i: usize, text: String, w: &mut Window, cx: &mut App) {
        self.fields[i].update(cx, |f, cx| f.set_value(text, w, cx))
    }
    fn select(&mut self, id: u64, w: &mut Window, cx: &mut App) {
        self.ws.selected = id;
        w.focus(&self.focus, cx);
        let i = self.ws.index();
        let s = &mut self.ws.sessions[i];
        s.live.unread = 0;
        let pid = s.project;
        if let Some(p) = self.ws.projects.iter_mut().find(|p| p.id == pid) {
            p.folded = false;
        }
        self.editor
            .update(cx, |e, cx| e.set_value(s.draft.clone(), w, cx));
        self.panel = None;
        self.sync(true);
        if let Some(offset) = self.offsets.get(&id) {
            self.list.pause_following_tail();
            self.list.scroll_to(*offset);
        }
    }
    fn action(&mut self, cmd: Cmd, w: &mut Window, cx: &mut Context<Self>) {
        if matches!(cmd, Cmd::Select(_) | Cmd::Choose(_) | Cmd::Apply) {
            if !self.list.is_following_tail() {
                self.offsets
                    .insert(self.ws.selected, self.list.logical_scroll_top());
            } else {
                self.offsets.remove(&self.ws.selected);
            }
        }
        if matches!(
            cmd,
            Cmd::Select(_) | Cmd::Choose(_) | Cmd::Apply | Cmd::Hex | Cmd::Split | Cmd::Pause
        ) {
            gpui_base::TextSelection::clear(w, cx);
        }
        self.notice.clear();
        self.dirty = true;
        if let Err(e) = self.execute(cmd, w, cx) {
            self.notice = e
        }
        cx.notify()
    }
    fn execute(&mut self, cmd: Cmd, w: &mut Window, cx: &mut Context<Self>) -> Result<(), String> {
        use Cmd::*;
        let i = self.ws.index();
        let p = self.ws.project();
        let field = |n: usize| self.fields[n].read(cx).value().trim().to_string();
        let s = &mut self.ws.sessions[i];
        let project = &mut self.ws.projects[p];
        match cmd {
            Menu(panel) => {
                self.panel = Some(panel);
                w.focus(&self.focus, cx);
                self.config = project.cfg.clone();
                let values = [
                    String::new(),
                    String::new(),
                    self.config.baud.to_string(),
                    String::new(),
                    s.options.auto_send_ms.to_string(),
                ];
                for (n, v) in values.into_iter().enumerate() {
                    self.set_field(n, v, w, cx)
                }
                if let Some(n) = match panel {
                    Panel::Manual => Some(1),
                    Panel::Timer => Some(4),
                    _ => None,
                } {
                    self.fields[n].update(cx, |f, cx| f.focus(w, cx));
                }
            }
            Dismiss => {
                self.panel = None;
                w.focus(&self.focus, cx);
            }
            Apply => {
                match self.panel {
                    Some(Panel::Manual) => {
                        let path = field(1);
                        if path.is_empty() {
                            return Err("请输入串口名称".into());
                        }
                        let id = self.ws.choose_port(&path);
                        self.select(id, w, cx);
                    }
                    Some(Panel::Config) => {
                        self.config.baud = field(2)
                            .parse::<u32>()
                            .ok()
                            .filter(|b| (50..=12_000_000).contains(b))
                            .ok_or("波特率范围为 50 至 12000000")?;
                        project.cfg = self.config.clone();
                        self.notice = if s.live.link.is_open()
                            && s.live.opened.as_ref() != Some(&project.cfg)
                        {
                            "已保存，重新连接后生效".into()
                        } else {
                            "串口参数已保存".into()
                        };
                    }
                    Some(Panel::Timer) => {
                        s.options.auto_send_ms = field(4)
                            .parse::<u64>()
                            .ok()
                            .filter(|v| (10..=3600000).contains(v))
                            .ok_or("间隔应为 10 至 3600000 ms")?;
                        s.payload()?;
                        if !s.live.link.is_open() {
                            return Err("请先连接串口".into());
                        }
                        s.live.auto =
                            Some(Instant::now() + Duration::from_millis(s.options.auto_send_ms));
                    }
                    Some(Panel::Clear) => {
                        s.live.console.clear();
                        s.live.frozen = None;
                        s.live.unread = 0;
                        self.sync(true)
                    }
                    Some(Panel::Forget) => {
                        self.ws.delete(true)?;
                        self.select(self.ws.selected, w, cx)
                    }
                    _ => {}
                }
                self.panel = None;
                w.focus(&self.focus, cx);
            }
            Select(id) => self.select(id, w, cx),
            Choose(path) => {
                let id = self.ws.choose_port(&path);
                self.select(id, w, cx)
            }
            Refresh => {
                self.scanner.request();
                self.last_scan = Instant::now();
            }
            Sidebar => self.ws.sidebar ^= true,
            Connect => {
                if s.live.link.is_open() {
                    s.close();
                    self.sync(false)
                } else {
                    let cfg = project.cfg.clone();
                    if cfg.path.is_empty() {
                        return self.execute(Menu(Panel::Manual), w, cx);
                    }
                    if let Some(other) = self.ws.sessions.iter().find(|o| {
                        o.live.link.is_open()
                            && o.live.link.path.eq_ignore_ascii_case(cfg.path.trim())
                    }) {
                        return Err(format!("端口正由「{}」使用", other.title));
                    }
                    let rt = &mut self.ws.sessions[i].live;
                    rt.link.open(&cfg, Arc::new(|| {}))?;
                    rt.opened = Some(cfg);
                    rt.status.clear();
                }
            }
            Send => {
                s.draft = self.editor.read(cx).value().to_string();
                s.send()?;
                s.live.status.clear()
            }
            Pause => {
                s.live.frozen = if s.live.frozen.is_some() {
                    s.live.unread = 0;
                    None
                } else {
                    Some(s.live.console.rows.clone())
                };
                self.sync(true)
            }
            Hex => {
                s.options.hex_view ^= true;
                self.sync(true)
            }
            Time => {
                s.options.show_time ^= true;
                self.sync(true)
            }
            Split => {
                s.live.console.flush_partial();
                s.options.split_lines ^= true;
                s.live.console.split_lines = s.options.split_lines;
                self.sync(false)
            }
            Follow => {
                s.options.auto_scroll ^= true;
                self.sync(true)
            }
            Latest => {
                self.list.set_follow_mode(FollowMode::Tail);
                self.list.scroll_to_end();
                s.options.auto_scroll = true
            }
            Copy => {
                let mut text = String::new();
                for r in s.live.frozen.as_ref().unwrap_or(&s.live.console.rows) {
                    if s.options.show_time {
                        text.push_str(&r.time)
                    }
                    let (d, b) = if let Some(b) = &r.rx {
                        (" RX ", b)
                    } else {
                        (" TX ", r.tx.as_ref().unwrap())
                    };
                    text.push_str(d);
                    text.push_str(&if s.options.hex_view {
                        console::format_hex(b)
                    } else {
                        console::format_text(b)
                    });
                    text.push('\n');
                }
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                self.notice = "已复制".into()
            }
            Export => {
                let path = Settings::path().with_file_name(format!(
                    "serial-{}.txt",
                    chrono::Local::now().format("%Y%m%d-%H%M%S-%3f")
                ));
                std::fs::write(&path, s.live.console.export_log()).map_err(|e| e.to_string())?;
                self.notice = format!("已保存 {}", path.display())
            }
            Encoding => s.options.send_hex ^= true,
            Ending => s.options.line_ending = next(&LineEnding::ALL, s.options.line_ending),
            History(n) => {
                let v = s.options.history[n].clone();
                s.draft = v.clone();
                self.editor.update(cx, |e, cx| e.set_value(v, w, cx));
                self.panel = None;
                self.editor.update(cx, |e, cx| e.focus(w, cx));
            }
            Timer => {
                if s.live.auto.take().is_none() {
                    self.execute(Menu(Panel::Timer), w, cx)?
                }
            }
            Theme(choice) => {
                self.ws.defaults.theme = choice;
                self.theme(w, cx)
            }
            Material(m) => {
                self.ws.material = m;
                w.set_background_appearance(material(m))
            }
            Opacity(v) => self.ws.opacity = v,
            SendKey(key) => self.ws.defaults.send_key = key,
            Dtr => s.live.link.set_dtr(!s.live.link.dtr)?,
            Rts => s.live.link.set_rts(!s.live.link.rts)?,
            Baud(n) => self.set_field(2, serial::BAUD_PRESETS[n].to_string(), w, cx),
            Bits(value) => self.config.data_bits = value,
            Parity(value) => self.config.parity = value,
            Stop(value) => self.config.stop_bits = value,
            Flow(value) => self.config.flow = value,
            Min => w.minimize_window(),
            Max => w.zoom_window(),
            Close => w.remove_window(),
        }
        Ok(())
    }
}
fn next<T: Copy + PartialEq>(values: &[T], current: T) -> T {
    values[(values.iter().position(|v| *v == current).unwrap_or(0) + 1) % values.len()]
}
