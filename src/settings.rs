//! 配置持久化：串口参数、显示选项、发送历史、窗口大小。
//!
//! 保存为 JSON，位置：`%APPDATA%\SerialDebugger\settings.json`
//! （非 Windows 平台退回 `$XDG_CONFIG_HOME` 或当前目录）。

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::console::LineEnding;
use crate::serial::PortConfig;

/// 最多记忆多少条发送历史。
pub const HISTORY_MAX: usize = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
