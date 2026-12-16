use crate::console::LineEnding;
use crate::{
    console::{Console, Row},
    serial::{LinkEvent, PortConfig, SerialLink},
    settings::Settings,
};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, sync::mpsc, time::Instant};

#[derive(Serialize, Deserialize)]
pub struct Project {
    pub id: u64,
    pub name: String,
    pub cfg: PortConfig,
    pub folded: bool,
}
#[derive(Default)]
pub struct Runtime {
    pub console: Console,
    pub link: SerialLink,
    pub opened: Option<PortConfig>,
    pub pending: VecDeque<(usize, Option<u64>)>,
    pub revision: u64,
    pub clear: Option<u64>,
    pub busy: bool,
    pub cold: Option<usize>,
    pub loading: bool,
    pub load_failed: bool,
    pub visited: Option<Instant>,
    pub committed: Option<(u64, usize)>,
    pub cursor: usize,
    pub events: Vec<LinkEvent>,
    pub unread: usize,
    pub status: String,

    pub modem: Option<(bool, bool)>,
    pub frozen: Option<VecDeque<Row>>,
    pub saved: u64,
    pub rates: (f64, f64),
    pub last: (u64, u64),
}
#[derive(Serialize, Deserialize)]
pub struct Session {
    pub id: u64,
    pub project: u64,
    pub title: String,
    pub options: Settings,
    pub draft: String,
    #[serde(skip)]
    pub live: Runtime,
}
#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
pub struct TimerTask {
    pub id: u64,
    pub name: String,
    pub path: String,
    pub text: String,
    pub hex: bool,
    pub ending: LineEnding,
    pub interval: u64,
}
pub fn payload(text: &str, hex: bool, ending: LineEnding) -> Result<Vec<u8>, String> {
    let mut data = if hex {
        crate::console::parse_hex(text)?
    } else {
        text.as_bytes().to_vec()
    };
    data.extend_from_slice(ending.bytes());
    if data.is_empty() {
        return Err("发送内容为空".into());
    }
    Ok(data)
}
impl TimerTask {
    pub fn data(&self) -> Result<Vec<u8>, String> {
        if !(10..=3600000).contains(&self.interval) {
            return Err("间隔应为 10 至 3600000 ms".into());
        }
        payload(&self.text, self.hex, self.ending)
    }
}
impl Session {
    pub fn payload(&self) -> Result<Vec<u8>, String> {
        payload(&self.draft, self.options.send_hex, self.options.line_ending)
    }
    pub fn send(&mut self, keep: bool) -> Result<(), String> {
        let data = self.payload()?;
        let queued: usize = self.live.pending.iter().map(|p| p.0).sum();
        if queued > 0 && queued.saturating_add(data.len()) > 4 * 1024 * 1024 {
            return Err("发送队列字节已满".into());
        }
        self.live.link.send(&data)?;
        self.live
            .pending
            .push_back((data.len(), (!keep).then_some(self.live.revision)));
        if self.options.history.first() != Some(&self.draft) {
            self.options.push_history(&self.draft)
        }
        Ok(())
    }
    pub fn close(&mut self) {
        let mut link = std::mem::take(&mut self.live.link);
        if link.is_open() {
            link.request_stop();
            std::thread::spawn(move || link.close());
        }
        self.live.opened = None;
        self.live.modem = None;
        self.live.pending.clear();
        self.live.console.flush_partial();
    }
    pub fn tick(&mut self, visible: bool) -> bool {
        let mut changed = false;
        let before = self.live.console.seq;
        let mut events = std::mem::take(&mut self.live.events);
        self.live.link.poll_into(32, &mut events);
        for ev in events.drain(..) {
            changed = true;
            match ev {
                LinkEvent::Data(d) => self.live.console.push_rx(&d),
                LinkEvent::Sent { bytes, task, .. } => {
                    if task.is_none()
                        && let Some((_, Some(rev))) = self.live.pending.pop_front()
                        && rev == self.live.revision
                    {
                        self.draft.clear();
                        self.live.clear = Some(rev);
                    }
                    self.live.console.push_sent(bytes);
                }
                LinkEvent::SendFailed(e, task) => {
                    if task.is_none() {
                        self.live.pending.pop_front();
                    }
                    self.live.status = e;
                }
                LinkEvent::ReadError(e) => {
                    self.close();
                    self.live.status = e;
                    break;
                }
            }
        }
        self.live.events = events;
        if !visible || self.live.frozen.is_some() {
            self.live.unread += (self.live.console.seq - before) as usize;
        }
        changed
    }
}
#[derive(Serialize, Deserialize)]
pub struct Workspace {
    #[serde(default)]
    pub tasks: Vec<TimerTask>,
    #[serde(default)]
    pub tasks_folded: bool,
    #[serde(default)]
    pub keep_input: bool,
    pub projects: Vec<Project>,
    pub sessions: Vec<Session>,
    pub selected: u64,
    pub next: u64,
    pub defaults: Settings,
    pub sidebar: bool,
    pub material: u8,
    pub opacity: u8,
    #[serde(default = "sidebar_width")]
    pub width: f32,
}
fn sidebar_width() -> f32 {
    258.
}
pub fn same_port(a: &str, b: &str) -> bool {
    #[cfg(windows)]
    {
        a.trim().eq_ignore_ascii_case(b.trim())
    }
    #[cfg(not(windows))]
    {
        a.trim() == b.trim()
    }
}
impl Workspace {
    // Use the existing IDs so old logs and drafts remain reachable after upgrading.
    pub fn for_port(&self, path: &str) -> impl Iterator<Item = &Session> {
        let path = path.to_owned();
        self.sessions.iter().filter(move |s| {
            self.projects
                .iter()
                .any(|p| p.id == s.project && same_port(&p.cfg.path, &path))
        })
    }
    pub fn port_record(&self, path: &str) -> Option<&Session> {
        self.for_port(path).max_by_key(|s| {
            (
                s.live.link.is_open(),
                s.live.busy,
                s.id == self.selected,
                s.id,
            )
        })
    }
    pub fn ensure_port(&mut self, path: &str) -> u64 {
        if let Some(s) = self.port_record(path) {
            return s.id;
        }
        let selected = self.selected;
        self.add_project(
            path.into(),
            PortConfig {
                path: path.into(),
                ..self.defaults.cfg.clone()
            },
        );
        let id = self.selected;
        self.selected = selected;
        id
    }
    pub fn choose_port(&mut self, path: &str) -> u64 {
        if let Some(s) = self.port_record(path) {
            return s.id;
        }
        let p = self.project();
        if self.projects[p].cfg.path.is_empty() {
            self.projects[p].cfg.path = path.into();
            self.projects[p].name = path.into();
        } else {
            self.add_project(
                path.into(),
                PortConfig {
                    path: path.into(),
                    ..self.defaults.cfg.clone()
                },
            );
        }
        self.selected
    }

    pub fn new(defaults: Settings) -> Self {
        let mut state = Self {
            tasks: vec![],
            tasks_folded: false,
            keep_input: false,
            projects: vec![],
            sessions: vec![],
            selected: 0,
            next: 1,
            defaults,
            sidebar: true,
            material: 0,
            opacity: 76,
            width: sidebar_width(),
        };
        state.add_project("未选择串口".into(), state.defaults.cfg.clone());
        state.sessions[0].options.history = std::mem::take(&mut state.defaults.history);
        state
    }
    pub fn add_project(&mut self, name: String, cfg: PortConfig) {
        let id = self.next;
        self.next += 1;
        self.projects.insert(
            0,
            Project {
                id,
                name,
                cfg,
                folded: false,
            },
        );
        self.add_session(id);
    }
    pub fn add_session(&mut self, project: u64) {
        let id = self.next;
        self.next += 1;
        self.selected = id;
        let p = self.projects.iter_mut().find(|p| p.id == project).unwrap();
        p.folded = false;
        let mut options = self.defaults.clone();
        options.cfg = p.cfg.clone();
        options.history.clear();
        let mut live = Runtime::default();
        live.console.split_lines = options.split_lines;
        self.sessions.insert(
            0,
            Session {
                id,
                project,
                title: chrono::Local::now()
                    .format("调试  %m/%d %H:%M:%S")
                    .to_string(),
                draft: String::new(),
                options,
                live,
            },
        );
    }
    pub fn index(&self) -> usize {
        self.sessions
            .iter()
            .position(|s| s.id == self.selected)
            .unwrap()
    }
    pub fn project(&self) -> usize {
        let id = self.sessions[self.index()].project;
        self.projects.iter().position(|p| p.id == id).unwrap()
    }
    pub fn delete(&mut self, project: bool) -> Result<(), String> {
        let pid = self.projects[self.project()].id;
        if self.sessions.iter().any(|s| {
            (s.live.link.is_open() || s.live.busy)
                && (s.id == self.selected || project && s.project == pid)
        }) {
            return Err("请先断开串口".into());
        }
        self.sessions
            .retain(|s| s.id != self.selected && (!project || s.project != pid));
        if project {
            let path = self
                .projects
                .iter()
                .find(|p| p.id == pid)
                .unwrap()
                .cfg
                .path
                .clone();
            self.projects.retain(|p| p.id != pid);
            if self.port_record(&path).is_none() {
                self.tasks.retain(|t| !same_port(&t.path, &path));
            }
        }
        if self.projects.is_empty() {
            self.add_project("未选择串口".into(), PortConfig::default())
        } else if !project && !self.sessions.iter().any(|s| s.project == pid) {
            self.add_session(pid)
        } else {
            self.selected = self.sessions[0].id
        }
        Ok(())
    }
}
type Error = Box<dyn std::error::Error + Send + Sync>;
struct Batch {
    saved: Vec<(u64, u64, usize)>,
    meta: Option<String>,
    logs: Vec<(u64, u64, Vec<Row>)>,
}
impl Batch {
    fn write(self, conn: &mut Connection) -> Result<(), Error> {
        let tx = conn.transaction()?;
        if let Some(meta) = self.meta {
            tx.execute("INSERT OR REPLACE INTO workspace VALUES(1,?1)", [meta])?;
            tx.execute("DELETE FROM messages WHERE session NOT IN (SELECT json_extract(value,'$.id') FROM workspace,json_each(workspace.data,'$.sessions'))",[])?;
        }
        for (id, first, rows) in self.logs {
            tx.execute(
                "DELETE FROM messages WHERE session=?1 AND seq<?2",
                params![id as i64, first as i64],
            )?;
            let mut insert =
                tx.prepare_cached("INSERT OR REPLACE INTO messages VALUES (?,?,?,?,?,?)")?;
            for r in rows {
                insert.execute(params![
                    id as i64,
                    r.seq as i64,
                    r.time.as_ref(),
                    r.rx.is_some(),
                    r.rx.or(r.tx).as_deref(),
                    r.truncated
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}
enum Request {
    Save(Batch),
    Load(u64),
}
enum Reply {
    Saved(Vec<(u64, u64, usize)>),
    Loaded(u64, Result<Console, String>),
}
fn load_rows(db: &Connection, id: u64) -> Result<Console, rusqlite::Error> {
    let mut c = Console::default();
    let mut q = db
        .prepare("SELECT seq,time,rx,bytes,truncated FROM messages WHERE session=? ORDER BY seq")?;
    let mut it = q.query([id as i64])?;
    while let Some(r) = it.next()? {
        let bytes = r.get_ref(3)?.as_blob()?;
        let (rx, tx) = if r.get(2)? {
            c.rx_bytes += bytes.len() as u64;
            (Some(bytes.into()), None)
        } else {
            c.tx_bytes += bytes.len() as u64;
            (None, Some(bytes.into()))
        };
        c.restore(Row {
            seq: r.get::<_, i64>(0)? as u64,
            time: c.timestamp(r.get_ref(1)?.as_str()?),
            rx,
            tx,
            truncated: r.get(4)?,
        });
    }
    Ok(c)
}
pub struct Store {
    pub loaded: async_channel::Receiver<()>,
    replies: mpsc::Receiver<Reply>,
    tx: Option<mpsc::SyncSender<Request>>,
    errors: mpsc::Receiver<String>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Store {
    pub fn open(settings: Settings) -> Result<(Workspace, Self), Error> {
        let path = Settings::path().with_file_name("workspace.sqlite3");
        std::fs::create_dir_all(path.parent().unwrap())?;
        let db = Connection::open(path)?;
        // Multiple workspace writers would otherwise overwrite one another's metadata.
        db.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT;")?;
        Self::load(db, settings)
    }
    fn load(mut db: Connection, settings: Settings) -> Result<(Workspace, Self), Error> {
        use rusqlite::OptionalExtension;
        db.execute_batch("PRAGMA cache_size=-512; CREATE TABLE IF NOT EXISTS workspace(id INTEGER PRIMARY KEY,data TEXT);
 CREATE TABLE IF NOT EXISTS messages(session INTEGER,seq INTEGER,time TEXT,rx INTEGER,bytes BLOB,truncated INTEGER,PRIMARY KEY(session,seq));")?;
        let meta: Option<String> = db
            .query_row("SELECT data FROM workspace WHERE id=1", [], |r| r.get(0))
            .optional()?;
        let mut state = match meta {
            Some(text) => serde_json::from_str(&text)?,
            None => Workspace::new(settings),
        };
        let mut counts = std::collections::HashMap::new();
        {
            let mut q = db.prepare("SELECT session,count(*) FROM messages GROUP BY session")?;
            let mut rows = q.query([])?;
            while let Some(row) = rows.next()? {
                counts.insert(row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as usize);
            }
        }
        for s in &mut state.sessions {
            let rt = &mut s.live;
            if s.id == state.selected {
                rt.console = load_rows(&db, s.id)?;
                rt.saved = rt.console.seq;
                rt.last = (rt.console.rx_bytes, rt.console.tx_bytes);
                rt.committed = Some((rt.saved, rt.console.rows.len()));
            } else {
                rt.cold = counts.get(&s.id).copied();
            }
            rt.console.split_lines = s.options.split_lines;
        }
        let (tx, rx) = mpsc::sync_channel::<Request>(1);
        let (done, replies) = mpsc::channel();
        let (wake, loaded) = async_channel::bounded(1);
        let (err, errors) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            while let Ok(req) = rx.recv() {
                match req {
                    Request::Save(mut batch) => {
                        let saved = std::mem::take(&mut batch.saved);
                        match batch.write(&mut db) {
                            Ok(()) => {
                                let _ = done.send(Reply::Saved(saved));
                            }
                            Err(e) => {
                                let _ = err.send(e.to_string());
                            }
                        }
                    }
                    Request::Load(id) => {
                        let _ = done.send(Reply::Loaded(
                            id,
                            load_rows(&db, id).map_err(|e| e.to_string()),
                        ));
                        let _ = wake.try_send(());
                    }
                }
            }
        });
        Ok((
            state,
            Self {
                loaded,
                replies,
                tx: Some(tx),
                errors,
                thread: Some(thread),
            },
        ))
    }
    pub fn request_rows(&self, s: &mut Session) {
        if s.live.cold.is_some() && !s.live.loading {
            s.live.loading = self
                .tx
                .as_ref()
                .unwrap()
                .try_send(Request::Load(s.id))
                .is_ok();
        }
    }
    pub fn receive(&self, ws: &mut Workspace) -> bool {
        let mut changed = false;
        while let Ok(reply) = self.replies.try_recv() {
            match reply {
                Reply::Saved(items) => {
                    for (id, seq, count) in items {
                        if let Some(s) = ws.sessions.iter_mut().find(|s| s.id == id) {
                            s.live.committed = Some((seq, count));
                        }
                    }
                }
                Reply::Loaded(id, result) => {
                    let Some(s) = ws.sessions.iter_mut().find(|s| s.id == id) else {
                        continue;
                    };
                    let rt = &mut s.live;
                    rt.loading = false;
                    match result {
                        Ok(mut c) => {
                            c.split_lines = s.options.split_lines;
                            if rt.saved > 0 {
                                c.seq = c.seq.max(rt.saved);
                                c.rx_bytes = rt.console.rx_bytes;
                                c.tx_bytes = rt.console.tx_bytes;
                            }
                            rt.last = (c.rx_bytes, c.tx_bytes);
                            rt.saved = c.seq;
                            rt.committed = Some((c.seq, c.rows.len()));
                            rt.console = c;
                            rt.cold = None;
                        }
                        Err(e) => {
                            rt.load_failed = true;
                            rt.status = format!("历史读取失败：{e}");
                            s.close();
                        }
                    }
                    changed |= ws.selected == id;
                }
            }
        }
        changed
    }
    pub fn failed(&self) -> Option<String> {
        self.errors.try_recv().ok()
    }
    pub fn save(&self, state: &mut Workspace, exit: bool) -> Result<(), String> {
        self.persist(state, exit, true)
    }
    pub fn persist(&self, state: &mut Workspace, exit: bool, metadata: bool) -> Result<(), String> {
        if let Ok(e) = self.errors.try_recv() {
            for s in &mut state.sessions {
                s.live.saved = 0
            }
            if !exit {
                return Err(e);
            }
        }
        let meta = metadata
            .then(|| serde_json::to_string(state))
            .transpose()
            .map_err(|e| e.to_string())?;
        let logs = state
            .sessions
            .iter()
            .filter(|s| {
                s.live.cold.is_none()
                    && (exit
                        || s.live.committed
                            != Some((s.live.console.seq, s.live.console.rows.len())))
            })
            .map(|s| {
                let c = &s.live.console;
                let first = c.rows.front().map_or(c.seq + 1, |r| r.seq);
                (
                    s.id,
                    first,
                    c.rows
                        .iter()
                        .rev()
                        .take_while(|r| exit || r.seq > s.live.saved)
                        .cloned()
                        .collect(),
                )
            })
            .collect();
        let saved = state
            .sessions
            .iter()
            .filter(|s| {
                s.live.cold.is_none()
                    && (exit
                        || s.live.committed
                            != Some((s.live.console.seq, s.live.console.rows.len())))
            })
            .map(|s| (s.id, s.live.console.seq, s.live.console.rows.len()))
            .collect();
        let batch = Batch { meta, logs, saved };
        let tx = self.tx.as_ref().unwrap();
        if exit {
            tx.send(Request::Save(batch)).map_err(|e| e.to_string())?
        } else {
            tx.try_send(Request::Save(batch))
                .map_err(|e| e.to_string())?
        }
        for s in &mut state.sessions {
            if s.live.cold.is_none() {
                s.live.saved = s.live.console.seq;
            }
        }
        Ok(())
    }
}
impl Drop for Store {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_selection_reuses_records_without_mixing_drafts() {
        let mut ws = Workspace::new(Settings::default());
        let a = ws.choose_port("COM1");
        ws.selected = a;
        ws.sessions[0].draft = "first".into();
        let b = ws.choose_port("COM2");
        ws.selected = b;
        assert_ne!(a, b);
        assert_eq!(ws.choose_port("COM1"), a);
        assert_eq!(ws.port_record("COM1").unwrap().draft, "first");
        assert!(ws.port_record("COM2").unwrap().draft.is_empty());
        ws.add_session(ws.projects[0].id);
        assert_eq!(ws.for_port("COM2").count(), 2);
    }
    #[test]
    fn imports_history_once_and_isolates_sessions() {
        let mut settings = Settings::default();
        settings.push_history("AT");
        let mut ws = Workspace::new(settings);
        ws.sessions[0].draft = "one".into();
        ws.add_session(ws.projects[0].id);
        assert!(ws.sessions[0].draft.is_empty());
        assert!(ws.sessions[0].options.history.is_empty());
        assert_eq!(ws.sessions[1].options.history, ["AT"]);
        assert_eq!(ws.sessions[1].draft, "one");
    }
    #[test]
    fn deleting_last_project_leaves_a_valid_selection() {
        let mut ws = Workspace::new(Settings::default());
        ws.delete(true).unwrap();
        assert_eq!(
            ws.sessions[ws.index()].project,
            ws.projects[ws.project()].id
        );
        ws.delete(false).unwrap();
        assert_eq!(ws.sessions.len(), 1);
    }
    #[test]
    fn payloads_use_session_options() {
        let mut ws = Workspace::new(Settings::default());
        let s = &mut ws.sessions[0];
        s.draft = "AA FF".into();
        s.options.send_hex = true;
        assert_eq!(s.payload().unwrap(), [170, 255, 13, 10]);
        s.draft = "XYZ".into();
        assert!(s.payload().is_err());
        assert!(s.live.pending.is_empty());
    }
    #[test]
    fn traffic_only_saves_preserve_metadata_and_cold_history() {
        let file = std::env::temp_dir().join(format!(
            "serial-cold-{}.db",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let open = || Store::load(Connection::open(&file).unwrap(), Settings::default()).unwrap();
        let (mut ws, store) = open();
        ws.sessions[0].draft = "saved".into();
        ws.sessions[0].live.console.push_tx_at(b"background", "1");
        ws.add_project("other".into(), PortConfig::default());
        store.save(&mut ws, true).unwrap();
        drop(store);
        let (mut ws, store) = open();
        assert_eq!(ws.sessions[1].live.cold, Some(1));
        assert!(ws.sessions[1].live.console.rows.is_empty());
        ws.sessions[1].draft = "unsaved".into();
        ws.sessions[0].live.console.push_rx_at(b"new\n", "2");
        store.persist(&mut ws, false, false).unwrap();
        drop(store);
        let (mut ws, store) = open();
        assert_eq!(ws.sessions[1].draft, "saved");
        assert_eq!(
            ws.sessions[0].live.console.rows[0].rx.as_deref(),
            Some(b"new".as_slice())
        );
        ws.selected = ws.sessions[1].id;
        store.request_rows(&mut ws.sessions[1]);
        assert!(ws.sessions[1].live.loading);
        store.loaded.recv_blocking().unwrap();
        assert!(store.receive(&mut ws));
        assert_eq!(
            ws.sessions[1].live.console.rows[0].tx.as_deref(),
            Some(b"background".as_slice())
        );
        drop(store);
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn database_roundtrip_eviction_clear_and_delete() {
        let file = std::env::temp_dir().join(format!(
            "serial-test-{}-{}.db",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let open = || Store::load(Connection::open(&file).unwrap(), Settings::default()).unwrap();
        let (mut ws, store) = open();
        let s = &mut ws.sessions[0];
        s.draft = "中文".into();

        s.live.console.push_tx_at(&[0xff, 0], "t");
        s.live.console.push_rx_at(b"OK\n", "t");
        store.save(&mut ws, false).unwrap();
        drop(store);
        let (mut ws, store) = open();
        let s = &mut ws.sessions[0];
        assert_eq!(s.draft, "中文");
        assert!(s.live.pending.is_empty());
        assert_eq!(s.live.console.rows[0].tx.as_deref(), Some(&[255, 0][..]));
        assert_eq!(s.live.console.rows[1].rx.as_deref(), Some(&b"OK"[..]));
        s.live.console.max_rows = 1;
        s.live.console.push_tx_at(b"new", "t");
        store.save(&mut ws, false).unwrap();
        drop(store);
        let (mut ws, store) = open();
        assert_eq!(ws.sessions[0].live.console.rows.len(), 1);
        ws.sessions[0].live.console.clear();
        ws.add_project("other".into(), PortConfig::default());
        ws.sessions[0].live.console.push_tx_at(b"test", "t");
        store.save(&mut ws, true).unwrap();
        drop(store);
        let (mut ws, store) = open();
        assert!(ws.sessions[1].live.console.rows.is_empty());
        ws.delete(true).unwrap();
        store.save(&mut ws, true).unwrap();
        drop(store);
        let db = Connection::open(&file).unwrap();
        assert_eq!(
            db.query_row("SELECT count(*) FROM messages", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        drop(db);
        std::fs::remove_file(file).unwrap();
    }
}
