//! 数据视图模型：收发记录、HEX / 文本格式化、行切分与日志导出。
//!
//! 这里只做纯数据处理，不依赖 GUI 与串口，方便单元测试。

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

/// 收发方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    Rx,
    Tx,
}

impl Dir {
    pub fn label(self) -> &'static str {
        match self {
            Dir::Rx => "RX",
            Dir::Tx => "TX",
        }
    }
}

/// 一条收发记录。始终只包含单行内容（换行在入库时就已切开），
/// 这样界面才能按固定行高做虚拟滚动。
#[derive(Debug, Clone)]
pub struct Entry {
    pub dir: Dir,
    pub time: String,
    pub bytes: Vec<u8>,
}

/// 发送时追加的换行符。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineEnding {
    None,
    Cr,
    Lf,
    CrLf,
}

impl LineEnding {
    pub const ALL: [LineEnding; 4] = [
        LineEnding::None,
        LineEnding::Cr,
        LineEnding::Lf,
        LineEnding::CrLf,
    ];

    pub fn label(self) -> &'static str {
        match self {
            LineEnding::None => "无",
            LineEnding::Cr => "CR (\\r)",
            LineEnding::Lf => "LF (\\n)",
            LineEnding::CrLf => "CRLF",
        }
    }

    pub fn bytes(self) -> &'static [u8] {
        match self {
            LineEnding::None => b"",
            LineEnding::Cr => b"\r",
            LineEnding::Lf => b"\n",
            LineEnding::CrLf => b"\r\n",
        }
    }
}

/// 单行最多保留的原始字节数，防止设备不换行时缓冲区无限增长。
const MAX_PARTIAL: usize = 8192;

/// 控制台数据模型。
pub struct Console {
    pub entries: VecDeque<Entry>,
    pub max_entries: usize,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    /// 收到的数据不再进入显示区（仍计数、仍参与按行拆分）。
    pub paused: bool,
    /// 按 `\n` 把接收数据拆成多行显示。
    pub split_lines: bool,
    /// 显示时间戳列。
    pub show_time: bool,
    /// 以 HEX 显示（否则按文本显示）。
    pub hex_view: bool,
    /// 新数据到来时自动滚动到底部。
    pub auto_scroll: bool,
    /// 未成行的残余字节（按行模式使用）。
    partial: Vec<u8>,
}

impl Default for Console {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            max_entries: 5000,
            rx_bytes: 0,
            tx_bytes: 0,
            paused: false,
            split_lines: true,
            show_time: true,
            hex_view: false,
            auto_scroll: true,
            partial: Vec::new(),
        }
    }
}

impl Console {
    /// 当前本地时间，格式 `HH:MM:SS.mmm`。
    pub fn now_stamp() -> String {
        chrono::Local::now().format("%H:%M:%S%.3f").to_string()
    }

    /// 是否处于“有一行收了一半”的状态。
    pub fn has_partial(&self) -> bool {
        !self.partial.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.partial.clear();
    }

    /// 记录一段接收数据。
    pub fn push_rx(&mut self, data: &[u8]) {
        self.push_rx_at(data, &Self::now_stamp());
    }

    pub fn push_rx_at(&mut self, data: &[u8], stamp: &str) {
        self.rx_bytes = self.rx_bytes.saturating_add(data.len() as u64);
        if self.paused {
            return;
        }
        if !self.split_lines {
            if !data.is_empty() {
                self.push_entry(Entry {
                    dir: Dir::Rx,
                    time: stamp.to_owned(),
                    bytes: data.to_vec(),
                });
            }
            return;
        }

        // 追加到未完成行，再按 '\n' 切分出完整行。
        self.partial.extend_from_slice(data);
        while let Some(pos) = self.partial.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = self.partial.drain(..=pos).collect();
            line.pop(); // 去掉 '\n'
            if line.last() == Some(&b'\r') {
                line.pop(); // 兼容 CRLF
            }
            self.push_entry(Entry {
                dir: Dir::Rx,
                time: stamp.to_owned(),
                bytes: line,
            });
        }
        if self.partial.len() > MAX_PARTIAL {
            let line: Vec<u8> = std::mem::take(&mut self.partial);
            self.push_entry(Entry {
                dir: Dir::Rx,
                time: stamp.to_owned(),
                bytes: line,
            });
        }
    }

    /// 记录一段发送数据（发送内容本身就按单条记录显示）。
    pub fn push_tx(&mut self, data: &[u8]) {
        self.push_tx_at(data, &Self::now_stamp());
    }

    pub fn push_tx_at(&mut self, data: &[u8], stamp: &str) {
        self.tx_bytes = self.tx_bytes.saturating_add(data.len() as u64);
        if self.paused || data.is_empty() {
            return;
        }
        self.push_entry(Entry {
            dir: Dir::Tx,
            time: stamp.to_owned(),
            bytes: data.to_vec(),
        });
    }

    fn push_entry(&mut self, entry: Entry) {
        self.entries.push_back(entry);
        while self.entries.len() > self.max_entries {
            self.entries.pop_front();
        }
    }

    /// 某条记录在当前显示模式下的主体文本。
    pub fn render_body(&self, entry: &Entry) -> String {
        if self.hex_view {
            format_hex(&entry.bytes)
        } else {
            format_text(&entry.bytes)
        }
    }

    /// 导出为日志文本（同时包含 HEX 与可读文本，便于事后排查）。
    pub fn export_log(&self) -> String {
        let mut out = String::with_capacity(self.entries.len() * 64);
        out.push_str("# 串口调试日志\n");
        out.push_str(&format!(
            "# 导出时间: {}  记录数: {}  RX {} 字节  TX {} 字节\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            self.entries.len(),
            self.rx_bytes,
            self.tx_bytes
        ));
        out.push_str("# 格式: [时间] 方向 HEX |文本|\n");
        for e in &self.entries {
            out.push_str(&format!(
                "[{}] {} {} |{}|\n",
                e.time,
                e.dir.label(),
                format_hex(&e.bytes),
                format_text(&e.bytes)
            ));
        }
        out
    }
}

/// 字节转成 `AA BB CC` 形式的 HEX 字符串。
pub fn format_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        s.push(HEX_UPPER[(b >> 4) as usize] as char);
        s.push(HEX_UPPER[(b & 0x0f) as usize] as char);
    }
    s
}

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

/// 字节按 UTF-8 解码为文本，不可打印字符用 `·` 占位，保证单行显示。
pub fn format_text(bytes: &[u8]) -> String {
    let lossy = String::from_utf8_lossy(bytes);
    let mut s = String::with_capacity(lossy.len());
    for ch in lossy.chars() {
        if ch == '\t' {
            s.push(' ');
        } else if ch.is_control() {
            s.push('·');
        } else {
            s.push(ch);
        }
    }
    s
}

/// 解析用户输入的 HEX 字符串。
///
/// 支持 `0D0A`、`0D 0A`、`0D,0A`、`0x0D 0x0A`、`0d-0a` 以及多行输入；
/// 每个字节必须是两个十六进制字符。
pub fn parse_hex(input: &str) -> Result<Vec<u8>, String> {
    let mut digits = Vec::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '0' && matches!(chars.peek(), Some('x') | Some('X')) {
            chars.next();
            continue;
        }
        if c.is_ascii_hexdigit() {
            digits.push(c);
        } else if c.is_whitespace() || matches!(c, ',' | ';' | ':' | '-' | '_' | '|') {
            // 分隔符，忽略
        } else {
            return Err(format!("HEX 输入中存在非法字符 `{c}`"));
        }
    }
    if digits.len() % 2 != 0 {
        return Err(format!(
            "HEX 输入位数为奇数（{} 个十六进制字符），每字节需要两位",
            digits.len()
        ));
    }
    let mut out = Vec::with_capacity(digits.len() / 2);
    for pair in digits.chunks(2) {
        let hi = hex_val(pair[0])?;
        let lo = hex_val(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_val(c: char) -> Result<u8, String> {
    c.to_digit(16)
        .map(|v| v as u8)
        .ok_or_else(|| format!("非法十六进制字符 `{c}`"))
}

/// 人类可读的字节数。
pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = n as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[unit])
    }
}

/// 人类可读的速率。
pub fn human_rate(bytes_per_sec: f64) -> String {
    if bytes_per_sec < 1024.0 {
        format!("{bytes_per_sec:.0} B/s")
    } else {
        format!("{:.1} KB/s", bytes_per_sec / 1024.0)
    }
}

/// 把秒数格式化为 `HH:MM:SS`。
pub fn format_duration(secs: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip() {
        assert_eq!(format_hex(&[0x00, 0x1f, 0xab, 0xff]), "00 1F AB FF");
        assert_eq!(format_hex(&[]), "");
        assert_eq!(parse_hex("00 1F AB FF").unwrap(), vec![0, 0x1f, 0xab, 0xff]);
        assert_eq!(parse_hex("00,1f,AB,ff").unwrap(), vec![0, 0x1f, 0xab, 0xff]);
        assert_eq!(parse_hex("0x0D 0x0A").unwrap(), vec![0x0d, 0x0a]);
        assert_eq!(parse_hex("0D0A").unwrap(), vec![0x0d, 0x0a]);
        assert_eq!(parse_hex("0d-0a").unwrap(), vec![0x0d, 0x0a]);
        assert_eq!(parse_hex("  0D\n0A  ").unwrap(), vec![0x0d, 0x0a]);
    }

    #[test]
    fn hex_rejects_bad_input() {
        assert!(parse_hex("0D 0").is_err());
        assert!(parse_hex("ZZ").is_err());
        assert!(parse_hex("41 X").is_err());
        // 只有前缀、没有数据：视为空输入
        assert_eq!(parse_hex("0x").unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn text_is_single_line_and_printable() {
        assert_eq!(format_text(b"Hello\r\n"), "Hello··");
        assert_eq!(format_text(b"a\tb"), "a b");
        // 合法 UTF-8 保留原样
        assert_eq!(format_text("温度".as_bytes()), "温度");
    }

    #[test]
    fn line_ending_bytes() {
        assert_eq!(LineEnding::None.bytes(), b"");
        assert_eq!(LineEnding::Cr.bytes(), b"\r");
        assert_eq!(LineEnding::Lf.bytes(), b"\n");
        assert_eq!(LineEnding::CrLf.bytes(), b"\r\n");
    }

    #[test]
    fn split_lines_keeps_partial() {
        let mut c = Console::default();
        c.push_rx_at(b"OK\r\nREADY\r\nhalf", "T");
        let lines: Vec<String> = c.entries.iter().map(|e| format_text(&e.bytes)).collect();
        assert_eq!(lines, vec!["OK".to_string(), "READY".to_string()]);
        assert!(c.has_partial());
        c.push_rx_at(b"-line\n", "T");
        assert_eq!(format_text(&c.entries.back().unwrap().bytes), "half-line");
        assert!(!c.has_partial());
        assert_eq!(c.rx_bytes, 21);
    }

    #[test]
    fn chunk_mode_keeps_one_entry_per_write() {
        let mut c = Console {
            split_lines: false,
            ..Console::default()
        };
        c.push_rx_at(b"A\r\nB", "T");
        assert_eq!(c.entries.len(), 1);
        assert_eq!(format_text(&c.entries[0].bytes), "A··B");
    }

    #[test]
    fn paused_counts_bytes_but_hides_entries() {
        let mut c = Console {
            paused: true,
            ..Console::default()
        };
        c.push_rx_at(b"12345", "T");
        assert!(c.entries.is_empty());
        assert_eq!(c.rx_bytes, 5);
    }

    #[test]
    fn entries_are_capped() {
        let mut c = Console {
            max_entries: 3,
            ..Console::default()
        };
        for i in 0..10u8 {
            c.push_tx_at(&[i], "T");
        }
        assert_eq!(c.entries.len(), 3);
        assert_eq!(c.entries.front().unwrap().bytes, vec![7]);
        assert_eq!(c.tx_bytes, 10);
    }

    #[test]
    fn long_line_is_flushed() {
        let mut c = Console::default();
        c.push_rx_at(&vec![b'a'; MAX_PARTIAL + 10], "T");
        assert_eq!(c.entries.len(), 1);
        assert!(!c.has_partial());
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024), "1.0 KB");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(format_duration(3661), "01:01:01");
    }
}
