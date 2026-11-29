//! 配置持久化：串口参数、显示选项、发送历史、窗口大小。
//!
//! 保存为 JSON，位置：`%APPDATA%\SerialDebugger\settings.json`
//! （非 Windows 平台退回 `$XDG_CONFIG_HOME` 或当前目录）。

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;

use serde::{Deserialize, Serialize};

use crate::console::LineEnding;
use crate::serial::PortConfig;

/// 最多记忆多少条发送历史。
pub const HISTORY_MAX: usize = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ThemeChoice {
    System,
    Dark,
    Light,
}

impl ThemeChoice {
    pub const ALL: [ThemeChoice; 3] = [ThemeChoice::System, ThemeChoice::Dark, ThemeChoice::Light];

    pub fn label(self) -> &'static str {
        match self {
            ThemeChoice::System => "跟随系统",
            ThemeChoice::Dark => "暗色",
            ThemeChoice::Light => "亮色",
        }
    }

    pub fn to_egui(self) -> eframe::egui::ThemePreference {
        match self {
            ThemeChoice::System => eframe::egui::ThemePreference::System,
            ThemeChoice::Dark => eframe::egui::ThemePreference::Dark,
            ThemeChoice::Light => eframe::egui::ThemePreference::Light,
        }
    }
}

/// 发送框里回车键的行为。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SendKey {
    /// Enter 发送，Ctrl+Enter 换行
    Enter,
    /// Ctrl+Enter 发送，Enter 换行
    CtrlEnter,
}

impl SendKey {
    pub const ALL: [SendKey; 2] = [SendKey::Enter, SendKey::CtrlEnter];

    /// 设置界面里的选项文字。
    pub fn label(self) -> &'static str {
        match self {
            SendKey::Enter => "Enter 发送，Ctrl+Enter 换行",
            SendKey::CtrlEnter => "Ctrl+Enter 发送，Enter 换行",
        }
    }

    /// 发送框下方的简短提示。
    pub fn hint(self) -> &'static str {
        match self {
            SendKey::Enter => "Enter 发送 · Ctrl+Enter 换行",
            SendKey::CtrlEnter => "Ctrl+Enter 发送 · Enter 换行",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub cfg: PortConfig,
    pub send_hex: bool,
    pub line_ending: LineEnding,
    pub auto_send_ms: u64,
    pub show_time: bool,
    pub hex_view: bool,
    pub split_lines: bool,
    pub auto_scroll: bool,
    pub theme: ThemeChoice,
    /// 发送框的回车行为，可在设置界面切换。
    pub send_key: SendKey,
    pub history: Vec<String>,
    /// 上次退出时的窗口逻辑尺寸。
    pub window_size: Option<[f32; 2]>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            cfg: PortConfig::default(),
            send_hex: false,
            line_ending: LineEnding::CrLf,
            auto_send_ms: 1000,
            show_time: true,
            hex_view: false,
            split_lines: true,
            auto_scroll: true,
            theme: ThemeChoice::System,
            send_key: SendKey::Enter,
            history: Vec::new(),
            window_size: None,
        }
    }
}

impl Settings {
    pub fn path() -> PathBuf {
        let base = if let Ok(appdata) = std::env::var("APPDATA") {
            PathBuf::from(appdata)
        } else if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            PathBuf::from(xdg)
        } else if let Ok(home) = std::env::var("HOME") {
            PathBuf::from(home).join(".config")
        } else {
            PathBuf::from(".")
        };
        base.join("SerialDebugger").join("settings.json")
    }

    /// 读取配置；文件不存在或损坏时返回默认值。
    pub fn load() -> Self {
        let path = Self::path();
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                // 手工编辑过的配置可能带 UTF-8 BOM（Windows 记事本、PowerShell
                // 的 Set-Content -Encoding UTF8 都会写），serde_json 不接受，先剥掉。
                let text = text.trim_start_matches('\u{feff}');
                match serde_json::from_str::<Settings>(text) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("配置文件解析失败（{path:?}）：{e}，使用默认配置");
                        Settings::default()
                    }
                }
            }
            Err(_) => Settings::default(),
        }
    }

    pub fn save(&self) -> Result<(), String> {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("创建配置目录失败：{e}"))?;
        }
        let text =
            serde_json::to_string_pretty(self).map_err(|e| format!("序列化配置失败：{e}"))?;
        std::fs::write(&path, text).map_err(|e| format!("写入配置失败：{e}"))
    }

    /// 记录一条发送历史（去重，最新在前）。
    pub fn push_history(&mut self, text: &str) {
        let text = text.to_owned();
        if text.trim().is_empty() {
            return;
        }
        if let Some(pos) = self.history.iter().position(|h| *h == text) {
            self.history.remove(pos);
        }
        self.history.insert(0, text);
        self.history.truncate(HISTORY_MAX);
    }
}

/// 后台写盘器：配置保存不占用 UI 线程。
///
/// `fs::write` 在杀软扫描 `%APPDATA%` 时能从 2 ms 涨到上百毫秒，
/// 之前它在 `persist` 里同步执行，表现为"发完一条命令过一下卡一下"。
pub struct SettingsSaver {
    tx: Sender<Settings>,
    result: Receiver<Result<(), String>>,
    worker: Option<JoinHandle<()>>,
}

impl Default for SettingsSaver {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsSaver {
    pub fn new() -> Self {
        Self::with_saver(|s| s.save())
    }

    /// 注入保存函数，便于测试时不去写真实配置文件。
    pub fn with_saver(save: impl Fn(&Settings) -> Result<(), String> + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel::<Settings>();
        let (res_tx, res_rx) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("settings-save".to_owned())
            .spawn(move || {
                while let Ok(mut latest) = rx.recv() {
                    // 排队期间又改过配置就只写最新的，不逐条落盘
                    while let Ok(next) = rx.try_recv() {
                        latest = next;
                    }
                    if res_tx.send(save(&latest)).is_err() {
                        break;
                    }
                }
            })
            .ok();
        Self {
            tx,
            result: res_rx,
            worker,
        }
    }

    /// 交一份配置去写盘，立即返回。
    pub fn request(&self, settings: Settings) {
        let _ = self.tx.send(settings);
    }

    /// 取一次写盘结果（非阻塞）。
    pub fn try_result(&self) -> Option<Result<(), String>> {
        self.result.try_recv().ok()
    }
}

impl Drop for SettingsSaver {
    fn drop(&mut self) {
        // 丢掉发送端，工作线程写完当前任务后退出；这里 join 保证退出前不丢配置。
        let (dead, _) = mpsc::channel();
        let _ = std::mem::replace(&mut self.tx, dead);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_roundtrip() {
        let s = Settings::default();
        let json = serde_json::to_string(&s).unwrap();
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(s, back);
    }

    #[test]
    fn partial_json_uses_defaults() {
        let back: Settings = serde_json::from_str(r#"{"hex_view":true}"#).unwrap();
        assert!(back.hex_view);
        assert_eq!(back.cfg.baud, 115200);
        assert_eq!(back.line_ending, LineEnding::CrLf);
    }

    #[test]
    fn send_key_defaults_to_enter_and_roundtrips() {
        assert_eq!(Settings::default().send_key, SendKey::Enter);
        for mode in SendKey::ALL {
            let s = Settings {
                send_key: mode,
                ..Settings::default()
            };
            let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
            assert_eq!(back.send_key, mode);
        }
        // 老配置文件没有这个字段时回落到默认值
        let old: Settings = serde_json::from_str(r#"{"theme":"Dark"}"#).unwrap();
        assert_eq!(old.send_key, SendKey::Enter);
    }

    #[test]
    fn bom_prefixed_json_is_accepted() {
        // 记事本 / PowerShell 写出的配置带 BOM，加载时应当无感兼容
        let text = "\u{feff}{\"theme\":\"Light\",\"cfg\":{\"baud\":9600}}";
        let stripped = text.trim_start_matches('\u{feff}');
        let s: Settings = serde_json::from_str(stripped).unwrap();
        assert_eq!(s.theme, ThemeChoice::Light);
        assert_eq!(s.cfg.baud, 9600);
        assert_eq!(s.cfg.data_bits, 8);
        // 未剥 BOM 时确实解析失败（说明这个兼容是必要的）
        assert!(serde_json::from_str::<Settings>(text).is_err());
    }

    /// 后台写盘器：交出去的配置要真的写到，且只写最新的那份。
    #[test]
    fn saver_writes_latest_and_reports_ok() {
        use std::sync::{Arc, Mutex};

        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let saver = SettingsSaver::with_saver(move |s| {
            sink.lock().unwrap().push(s.cfg.path.clone());
            Ok(())
        });

        for path in ["COM1", "COM9"] {
            let mut s = Settings::default();
            s.cfg.path = path.to_owned();
            saver.request(s);
        }

        let got = wait_result(&saver);
        assert!(got.is_ok(), "写盘应当成功：{got:?}");
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.last().map(String::as_str),
            Some("COM9"),
            "应当写最新配置，实际 {seen:?}"
        );
    }

    /// 写盘失败要能把错误回传给界面，否则用户的设置会静默丢掉。
    #[test]
    fn saver_reports_failure() {
        let saver = SettingsSaver::with_saver(|_| Err("磁盘只读".to_owned()));
        saver.request(Settings::default());
        let got = wait_result(&saver);
        assert_eq!(got.unwrap_err(), "磁盘只读");
    }

    /// 等一次写盘结果（最多 5 秒），避免测试里写死 sleep。
    fn wait_result(saver: &SettingsSaver) -> Result<(), String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(r) = saver.try_result() {
                return r;
            }
            assert!(std::time::Instant::now() < deadline, "写盘结果超时未回");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn history_dedups_and_caps() {
        let mut s = Settings::default();
        s.push_history("AT");
        s.push_history("AT+RST");
        s.push_history("AT");
        assert_eq!(s.history, vec!["AT".to_owned(), "AT+RST".to_owned()]);
        for i in 0..HISTORY_MAX + 5 {
            s.push_history(&format!("CMD{i}"));
        }
        assert_eq!(s.history.len(), HISTORY_MAX);
        assert_eq!(s.history[0], format!("CMD{}", HISTORY_MAX + 4));
    }
}
