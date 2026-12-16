use crate::{
    console::{self, LineEnding},
    serial::{self, FlowKind, ParityKind, PortConfig, PortScanner},
    settings::{SendKey, Settings, ThemeChoice},
    workspace::{Store, TimerTask, Workspace, same_port},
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
mod tasks;
mod view;
#[cfg(windows)]
mod windows_frame;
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
                    #[cfg(windows)]
                    windows_frame::extend_client_area(window);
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
    RemoveTask,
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
    PortConnect(String, bool),
    PortConfigMenu(String),
    NewTask(String),
    EditTask(u64, bool),
    ToggleTask(u64, bool),
    RemoveTask(u64),
    FoldTasks,
    TaskHex(bool),
    TaskEnding(LineEnding),
    TaskCopy,
    SaveStart,
    KeepInput(bool),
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
    logs_dirty: bool,
    export: Option<std::thread::JoinHandle<Result<String, String>>>,
    pending_draft: Option<ropey::Rope>,
    list: ListState,
    table: table::Table,
    dark: bool,
    notice: String,
    narrow: bool,
    focus: FocusHandle,
    resizing: bool,
    views: std::collections::HashMap<u64, (ListState, table::Table)>,
    active_view: u64,
    edit_task: TimerTask,
    task_body: Entity<TextareaState>,
    config_target: Option<u64>,
    last_badges: Instant,
    badges_dirty: bool,
    next_poll: usize,
    preview: Result<usize, String>,
    preview_due: Option<Instant>,
    monitor: Entity<view::Monitor>,
    formats: std::cell::RefCell<view::Formats>,
}
impl Drop for Desk {
    fn drop(&mut self) {
        self.flush_draft();
        if let Some(job) = self.export.take() {
            let _ = job.join();
        }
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
                    let s = &mut this.ws.sessions[i];
                    s.live.revision += 1;
                    let text = editor.read(cx).text();
                    this.pending_draft = Some(text.clone());
                    let previous = this.preview.clone();
                    let waiting = this.preview_due.is_some();
                    if s.options.send_hex && text.len() > 4096 {
                        this.preview_due = Some(Instant::now() + Duration::from_millis(60));
                        this.preview = Ok(0);
                    } else {
                        this.preview_payload();
                    }
                    this.dirty = true;
                    if previous != this.preview || waiting != this.preview_due.is_some() {
                        cx.notify()
                    }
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
        let fields = (0..6)
            .map(|_| cx.new(|cx| InputState::new(w, cx)))
            .collect::<Vec<_>>();
        cx.observe(&fields[2], |_, _, cx| cx.notify()).detach();
        let task_body = cx.new(|cx| {
            TextareaState::new(w, cx)
                .auto_grow(3, 7)
                .placeholder("输入定时发送的内容…")
        });
        let owner = cx.weak_entity();
        let monitor = cx.new(|_| view::Monitor(owner));
        // A cold port switch should not wait for the idle polling interval.
        let loaded = store.loaded.clone();
        cx.spawn(async move |this, cx| {
            while loaded.recv().await.is_ok() {
                if this
                    .update(cx, |this, cx| {
                        if this.store.receive(&mut this.ws) {
                            this.sync(false);
                            this.monitor.update(cx, |_, cx| cx.notify());
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        cx.spawn_in(w, async move |this, cx| {
            loop {
                let Ok(delay) = this.update_in(cx, |this, w, cx| this.tick(w, cx)) else {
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
            active_view: ws.selected,
            edit_task: Default::default(),
            task_body,
            config_target: None,
            last_badges: Instant::now(),
            badges_dirty: false,
            next_poll: 0,
            preview: Ok(0),
            preview_due: None,
            monitor,
            formats: Default::default(),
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
            logs_dirty: false,
            export: None,
            pending_draft: None,
            list: ListState::new(0, ListAlignment::Top, px(400.)),
            table: table::Table::default(),
            dark: false,
            notice: String::new(),
            narrow: false,
            resizing: false,
            views: Default::default(),
        };
        desk.theme(w, cx);
        desk.sync(true);
        desk.preview_payload();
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
    // InputState stores a persistent rope. Flatten only at string consumers.
    fn flush_draft(&mut self) {
        if let Some(text) = self.pending_draft.take() {
            let i = self.ws.index();
            self.ws.sessions[i].draft = text.to_string();
        }
    }
    fn preview_payload(&mut self) {
        self.preview_due = None;
        let i = self.ws.index();
        if self.ws.sessions[i].options.send_hex {
            self.flush_draft();
        }
        let s = &self.ws.sessions[i];
        let len = if s.options.send_hex {
            console::hex_len(&s.draft)
        } else {
            Ok(self
                .pending_draft
                .as_ref()
                .map_or_else(|| s.draft.len(), |text| text.len()))
        };
        self.preview = len.and_then(|n| {
            let total = n + s.options.line_ending.bytes().len();
            if total == 0 {
                Err("发送内容为空".into())
            } else {
                Ok(total)
            }
        });
    }
    fn tick(&mut self, w: &mut Window, cx: &mut Context<Self>) -> u64 {
        let mut redraw = false;
        let mut delay = 120;
        if self.export.as_ref().is_some_and(|job| job.is_finished()) {
            self.notice = match self.export.take().unwrap().join() {
                Ok(Ok(msg)) | Ok(Err(msg)) => msg,
                Err(_) => "日志导出失败".into(),
            };
            redraw = true;
        }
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
        if self.preview_due.is_some_and(|due| Instant::now() >= due) {
            self.preview_payload();
            redraw = true;
        }
        let dt = self.last_save.elapsed().as_secs_f64();
        let mut stream_dirty = self.store.receive(&mut self.ws);
        redraw |= stream_dirty;
        let start = Instant::now();
        let count = self.ws.sessions.len();
        let mut cleared = false;
        for _ in 0..count {
            let i = self.next_poll % count;
            self.next_poll = (i + 1) % count;
            let s = &mut self.ws.sessions[i];
            let visible = s.id == self.ws.selected;
            if s.live.cold.is_some() && (visible || s.live.link.is_open()) {
                if !s.live.load_failed {
                    self.store.request_rows(s);
                    delay = delay.min(10);
                }
                continue;
            }
            if !s.live.link.is_open() {
                continue;
            }
            delay = delay.min(16);
            if s.tick(visible) {
                self.logs_dirty = true;
                self.dirty |= s.live.clear.is_some();
                self.badges_dirty = true;
                if visible {
                    stream_dirty |= s.live.frozen.is_none();
                    if let Some(rev) = s.live.clear.take()
                        && rev == s.live.revision
                        && !self.editor.read(cx).is_composing()
                    {
                        self.editor.update(cx, |e, cx| e.set_value("", w, cx));
                        cleared = true;
                    }
                    redraw |= cleared || !s.live.link.is_open();
                } else {
                    s.live.clear = None;
                }
            }
            if start.elapsed() >= Duration::from_millis(4) {
                delay = 1;
                break;
            }
        }
        if cleared {
            self.preview_payload();
        }
        if stream_dirty {
            self.sync(false);
            self.monitor.update(cx, |_, cx| cx.notify());
        }
        if self.badges_dirty && self.last_badges.elapsed() >= Duration::from_millis(200) {
            self.badges_dirty = false;
            self.last_badges = Instant::now();
            redraw = true;
        }
        if dt >= 1. {
            self.evict();
            for s in &mut self.ws.sessions {
                if !s.live.link.is_open() {
                    continue;
                }
                let c = &s.live.console;
                let (rx, tx) = s.live.last;
                s.live.rates = ((c.rx_bytes - rx) as f64 / dt, (c.tx_bytes - tx) as f64 / dt);
                s.live.last = (c.rx_bytes, c.tx_bytes);
                if self.panel == Some(Panel::Config) && self.config_target == Some(s.id) {
                    s.live.modem = s.live.link.modem_lines();
                }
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
            if self.dirty || self.logs_dirty {
                self.flush_draft();
                match self.store.persist(&mut self.ws, false, self.dirty) {
                    Ok(()) => {
                        self.dirty = false;
                        self.logs_dirty = false;
                    }
                    Err(e) => {
                        self.notice = e;
                        redraw = true
                    }
                }
            }
        }
        if redraw {
            cx.notify()
        }
        delay
    }
    fn set_field(&self, i: usize, text: String, w: &mut Window, cx: &mut App) {
        self.fields[i].update(cx, |f, cx| f.set_value(text, w, cx))
    }
    fn select(&mut self, id: u64, w: &mut Window, cx: &mut App) {
        if id == self.active_view && !self.ws.sessions[self.ws.index()].live.load_failed {
            self.panel = None;
            return;
        }
        if let Some(old) = self
            .ws
            .sessions
            .iter_mut()
            .find(|s| s.id == self.active_view)
        {
            old.live.cursor = self.editor.read(cx).cursor();
            old.live.visited = Some(Instant::now());
            self.views
                .insert(old.id, (self.list.clone(), std::mem::take(&mut self.table)));
        }
        self.ws.selected = id;
        self.active_view = id;
        w.focus(&self.focus, cx);
        let i = self.ws.index();
        let s = &mut self.ws.sessions[i];
        s.live.unread = 0;
        if s.live.cold.is_some() {
            s.live.status.clear();
            s.live.load_failed = false;
            self.store.request_rows(s);
        }
        self.editor.update(cx, |e, cx| {
            e.set_value(s.draft.clone(), w, cx);
            let pos = s.live.cursor.min(s.draft.len());
            if s.draft.is_char_boundary(pos) {
                e.set_selected_range(pos..pos, cx)
            }
        });
        self.panel = None;
        self.formats.borrow_mut().clear();
        if let Some((list, table)) = self.views.remove(&id) {
            self.list = list;
            self.table = table;
            self.sync(false);
        } else {
            self.list = ListState::new(0, ListAlignment::Top, px(400.));
            self.table = Default::default();
            self.sync(true);
        }
        self.preview_payload();
    }
    fn evict(&mut self) {
        let mut idle: Vec<_> = self
            .ws
            .sessions
            .iter_mut()
            .filter(|s| {
                let r = &s.live;
                s.id != self.ws.selected
                    && !r.link.is_open()
                    && !r.busy
                    && r.cold.is_none()
                    && r.frozen.is_none()
                    && r.committed == Some((r.console.seq, r.console.rows.len()))
            })
            .collect();
        idle.sort_by_key(|s| std::cmp::Reverse(s.live.visited));
        for (n, s) in idle.into_iter().enumerate() {
            if n < 2
                && s.live
                    .visited
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
            {
                continue;
            }
            let rt = &mut s.live;
            rt.cold = Some(rt.console.rows.len());
            rt.console.clear();
            rt.console.rows = Default::default();
            self.views.remove(&s.id);
        }
    }
    fn action(&mut self, cmd: Cmd, w: &mut Window, cx: &mut Context<Self>) {
        if matches!(
            cmd,
            Cmd::Select(_) | Cmd::Choose(_) | Cmd::Apply | Cmd::Hex | Cmd::Split | Cmd::Pause
        ) {
            gpui_base::TextSelection::clear(w, cx);
        }
        self.flush_draft();
        self.notice.clear();
        self.dirty = true;
        if let Err(e) = self.execute(cmd, w, cx) {
            self.notice = e
        }
        self.monitor.update(cx, |_, cx| cx.notify());
        cx.notify()
    }
    fn execute(&mut self, cmd: Cmd, w: &mut Window, cx: &mut Context<Self>) -> Result<(), String> {
        use Cmd::*;
        let i = self.ws.index();
        if self.ws.sessions[i].live.cold.is_some()
            && matches!(cmd, Copy | Export | Pause | Menu(Panel::Clear))
        {
            return Err("请等待历史记录加载完成".into());
        }
        let i = if matches!(self.panel, Some(Panel::Config | Panel::Forget))
            && !matches!(cmd, Menu(Panel::Config))
        {
            self.config_target
                .and_then(|id| self.ws.sessions.iter().position(|s| s.id == id))
                .unwrap_or(i)
        } else {
            i
        };
        let p = self
            .ws
            .projects
            .iter()
            .position(|p| p.id == self.ws.sessions[i].project)
            .unwrap();
        let field = |n: usize| self.fields[n].read(cx).value().trim().to_string();
        let s = &mut self.ws.sessions[i];
        let project = &mut self.ws.projects[p];
        match cmd {
            Menu(panel) => {
                self.panel = Some(panel);
                w.focus(&self.focus, cx);
                if panel == Panel::Config {
                    self.config_target = Some(s.id);
                    self.config = project.cfg.clone();
                }
                if panel == Panel::Forget {
                    return Ok(());
                }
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
                        if self.config_target.is_none() {
                            let id = self.ws.ensure_port(&self.config.path);
                            let pid = self
                                .ws
                                .sessions
                                .iter()
                                .find(|s| s.id == id)
                                .unwrap()
                                .project;
                            self.ws
                                .projects
                                .iter_mut()
                                .find(|p| p.id == pid)
                                .unwrap()
                                .cfg = self.config.clone();
                            self.panel = None;
                            w.focus(&self.focus, cx);
                            return Ok(());
                        }
                        project.cfg = self.config.clone();
                        self.notice = if s.live.link.is_open()
                            && s.live.opened.as_ref() != Some(&project.cfg)
                        {
                            "已保存，重新连接后生效".into()
                        } else {
                            "串口参数已保存".into()
                        };
                    }
                    Some(Panel::Timer) => return self.save_task(false, w, cx),
                    Some(Panel::RemoveTask) => {
                        let id = self.edit_task.id;
                        if self.running(id) {
                            self.toggle_task(id, false)?;
                        }
                        self.ws.tasks.retain(|t| t.id != id);
                    }
                    Some(Panel::Clear) => {
                        s.live.console.clear();
                        s.live.frozen = None;
                        s.live.unread = 0;
                        self.sync(true)
                    }
                    Some(Panel::Forget) => {
                        let previous = self.ws.selected;
                        self.ws.selected = s.id;
                        if let Err(e) = self.ws.delete(true) {
                            self.ws.selected = previous;
                            return Err(e);
                        }
                        if self.ws.sessions.iter().any(|s| s.id == previous) {
                            self.ws.selected = previous;
                        }
                        self.views
                            .retain(|id, _| self.ws.sessions.iter().any(|s| s.id == *id));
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
                if project.cfg.path.is_empty() {
                    return self.execute(Menu(Panel::Manual), w, cx);
                }
                let path = project.cfg.path.clone();
                let open = !s.live.link.is_open();
                self.connect(path, open, cx)?;
            }
            PortConnect(path, open) => self.connect(path, open, cx)?,
            PortConfigMenu(path) => {
                let record = self.ws.port_record(&path);
                self.config_target = record.map(|s| s.id);
                self.config = record
                    .and_then(|s| self.ws.projects.iter().find(|p| p.id == s.project))
                    .map(|p| p.cfg.clone())
                    .unwrap_or_else(|| PortConfig {
                        path,
                        ..self.ws.defaults.cfg.clone()
                    });
                self.set_field(2, self.config.baud.to_string(), w, cx);
                self.panel = Some(Panel::Config);
                w.focus(&self.focus, cx);
            }
            Send => {
                if self.editor.read(cx).is_composing() {
                    return Ok(());
                }
                s.send(self.ws.keep_input)?;
                self.editor.update(cx, |e, cx| e.focus(w, cx));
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
                if self.export.is_some() {
                    return Err("正在导出日志".into());
                }
                let snapshot = s.live.console.snapshot();
                self.export = Some(
                    std::thread::Builder::new()
                        .name("log-export".into())
                        .spawn(move || {
                            let file = std::fs::File::create(&path).map_err(|e| e.to_string())?;
                            snapshot
                                .write_log(std::io::BufWriter::new(file))
                                .map_err(|e| e.to_string())?;
                            Ok(format!("已保存 {}", path.display()))
                        })
                        .map_err(|e| e.to_string())?,
                );
                self.notice = "正在导出日志…".into()
            }
            Encoding => {
                s.options.send_hex ^= true;
                self.preview_payload()
            }
            Ending => {
                s.options.line_ending = next(&LineEnding::ALL, s.options.line_ending);
                self.preview_payload()
            }
            History(n) => {
                let v = s.options.history[n].clone();
                s.draft = v.clone();
                s.live.revision += 1;
                self.preview_payload();
                self.editor.update(cx, |e, cx| e.set_value(v, w, cx));
                self.panel = None;
                self.editor.update(cx, |e, cx| e.focus(w, cx));
            }
            KeepInput(keep) => self.ws.keep_input = keep,
            FoldTasks => self.ws.tasks_folded ^= true,
            TaskHex(hex) => self.edit_task.hex = hex,
            TaskEnding(ending) => self.edit_task.ending = ending,
            TaskCopy => {
                self.edit_task.hex = s.options.send_hex;
                self.edit_task.ending = s.options.line_ending;
                self.task_body
                    .update(cx, |e, cx| e.set_value(s.draft.clone(), w, cx));
            }
            NewTask(path) => self.task_dialog(
                TimerTask {
                    path,
                    interval: 1000,
                    ..Default::default()
                },
                w,
                cx,
            ),
            Timer => {
                let t = TimerTask {
                    path: project.cfg.path.clone(),
                    interval: s.options.auto_send_ms,
                    text: s.draft.clone(),
                    hex: s.options.send_hex,
                    ending: s.options.line_ending,
                    ..Default::default()
                };
                self.task_dialog(t, w, cx)
            }
            EditTask(id, duplicate) => {
                let mut task = self
                    .ws
                    .tasks
                    .iter()
                    .find(|t| t.id == id)
                    .ok_or("任务已删除")?
                    .clone();
                if duplicate {
                    task.id = 0;
                    task.name.push_str(" 副本");
                }
                self.task_dialog(task, w, cx)
            }
            RemoveTask(id) => {
                self.edit_task.id = id;
                self.panel = Some(Panel::RemoveTask);
                w.focus(&self.focus, cx);
            }
            ToggleTask(id, on) => self.toggle_task(id, on)?,
            SaveStart => return self.save_task(true, w, cx),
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
