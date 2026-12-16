//! 数据视图模型：收发记录、HEX / 文本格式化、行切分与日志导出。
//!
//! 这里只做纯数据处理，不依赖 GUI 与串口，方便单元测试。

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use std::sync::Arc;
#[derive(Debug, Clone)]
pub struct Row {
    pub seq: u64,
    pub time: Arc<str>,
    pub rx: Option<Arc<[u8]>>,
    pub tx: Option<Arc<[u8]>>,
    pub truncated: bool,
}
impl Row {
    pub fn bytes(&self) -> usize {
        self.rx.as_ref().or(self.tx.as_ref()).map_or(0, |b| b.len())
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum LineEnding {
    None,
    Cr,
    Lf,
    #[default]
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

/// 默认保留的原始字节总量上限：行数上限之外的兜底，
/// 避免"8192 字节的巨行 × 5000 行"吃掉几百 MB。
pub const DEFAULT_MAX_BYTES: usize = 6 * 1024 * 1024;

/// 控制台数据模型。
pub struct Console {
    /// 按事件顺序排列的消息。
    pub rows: VecDeque<Row>,
    /// 最多保留多少行，超出丢最旧的。
    pub max_rows: usize,
    /// 最多保留多少原始字节，超出从最旧的行开始丢。
    pub max_bytes: usize,
    /// 当前保留的原始字节数（与 `rows` 同步维护）。
    held_bytes: usize,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub seq: u64,
    /// 按 `\n` 把接收数据拆成多行显示。
    pub split_lines: bool,
    /// 未成行的残余字节（按行模式使用）。
    partial: Vec<u8>,
}
impl Default for Console {
    fn default() -> Self {
        Self {
            rows: VecDeque::new(),
            max_rows: 5000,
            max_bytes: DEFAULT_MAX_BYTES,
            held_bytes: 0,
            rx_bytes: 0,
            tx_bytes: 0,
            seq: 0,
            split_lines: true,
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
        self.rows.clear();
        self.partial.clear();
        self.held_bytes = 0;
    }

    /// 记录一段接收数据。
    pub fn push_rx(&mut self, data: &[u8]) {
        self.push_rx_at(data, &Self::now_stamp());
    }

    pub fn push_rx_at(&mut self, data: &[u8], stamp: &str) {
        self.rx_bytes = self.rx_bytes.saturating_add(data.len() as u64);

        if !self.split_lines {
            if !data.is_empty() {
                self.add(stamp, data, true);
            }
            return;
        }

        // Complete lines borrow the read buffer. Only a line spanning reads needs staging.
        let mut rest = data;
        while let Some(end) = rest.iter().position(|&b| b == b'\n') {
            let line = &rest[..end];
            if self.partial.is_empty() {
                self.add(stamp, line.strip_suffix(b"\r").unwrap_or(line), true);
            } else {
                let mut buf = std::mem::take(&mut self.partial);
                buf.extend_from_slice(line);
                self.add(stamp, buf.strip_suffix(b"\r").unwrap_or(&buf), true);
                buf.clear();
                if buf.capacity() <= MAX_PARTIAL {
                    self.partial = buf;
                }
            }
            rest = &rest[end + 1..];
        }
        if self.partial.is_empty() && rest.len() > MAX_PARTIAL {
            self.add(stamp, rest, true);
        } else {
            self.partial.extend_from_slice(rest);
            if self.partial.len() > MAX_PARTIAL {
                let line = std::mem::take(&mut self.partial);
                self.add(stamp, &line, true);
            }
        }
    }

    /// 记录一段发送数据（发送内容本身就按单条记录显示）。
    pub fn push_tx(&mut self, data: &[u8]) {
        self.push_tx_at(data, &Self::now_stamp());
    }

    pub fn push_tx_at(&mut self, data: &[u8], stamp: &str) {
        self.tx_bytes = self.tx_bytes.saturating_add(data.len() as u64);
        if data.is_empty() {
            return;
        }
        self.add(stamp, data, false);
    }
    fn add(&mut self, stamp: &str, bytes: &[u8], rx: bool) {
        self.seq += 1;
        let offset = bytes.len().saturating_sub(self.max_bytes);
        self.add_shared(stamp, Arc::from(&bytes[offset..]), rx, offset > 0);
    }
    pub fn timestamp(&self, stamp: &str) -> Arc<str> {
        match self.rows.back() {
            Some(last) if &*last.time == stamp => last.time.clone(),
            _ => stamp.into(),
        }
    }
    pub fn push_sent(&mut self, bytes: Arc<[u8]>) {
        if bytes.len() > self.max_bytes {
            self.push_tx(&bytes);
            return;
        }
        self.tx_bytes += bytes.len() as u64;
        self.seq += 1;
        self.add_shared(&Self::now_stamp(), bytes, false, false);
    }
    fn add_shared(&mut self, stamp: &str, bytes: Arc<[u8]>, rx: bool, truncated: bool) {
        let (rx, tx) = if rx {
            (Some(bytes), None)
        } else {
            (None, Some(bytes))
        };
        self.restore(Row {
            seq: self.seq,
            time: self.timestamp(stamp),
            rx,
            tx,
            truncated,
        });
    }
    pub fn restore(&mut self, row: Row) {
        self.seq = row.seq;
        let bytes = row.bytes();
        if self.max_rows == 0 || bytes > self.max_bytes {
            self.rows.clear();
            self.held_bytes = 0;
            return;
        }
        // Evict before insertion. Growing a full 5000-row deque would otherwise
        // allocate space for thousands of entries that can never be used.
        while self.rows.len() >= self.max_rows || self.held_bytes > self.max_bytes - bytes {
            self.held_bytes -= self.rows.pop_front().unwrap().bytes();
        }
        let cap = self.rows.capacity();
        if self.rows.len() == cap && cap.saturating_mul(2) > self.max_rows {
            self.rows.reserve_exact(self.max_rows - cap);
        }
        self.held_bytes += bytes;
        self.rows.push_back(row);
    }
    pub fn flush_partial(&mut self) {
        if !self.partial.is_empty() {
            let line = std::mem::take(&mut self.partial);
            self.add(&Self::now_stamp(), &line, true);
        }
    }
    /// 导出为日志文本（同时包含 HEX 与可读文本，便于事后排查）。
    ///
    /// 每条消息一行，便于搜索和对比。
    pub fn export_log(&self) -> String {
        let mut buf = Vec::new();
        self.write_log(&mut buf).expect("writing to Vec");
        String::from_utf8(buf).expect("formatted log is UTF-8")
    }

    pub fn snapshot(&self) -> Self {
        Self {
            rows: self.rows.clone(),
            held_bytes: self.held_bytes,
            rx_bytes: self.rx_bytes,
            tx_bytes: self.tx_bytes,
            seq: self.seq,
            ..Default::default()
        }
    }

    pub fn write_log(&self, mut writer: impl std::io::Write) -> std::io::Result<()> {
        let mut out = String::with_capacity(8192);
        use std::fmt::Write as _;
        out.push_str("# 串口调试日志\n");
        let _ = writeln!(
            out,
            "# 导出时间: {}  行数: {}  RX {} 字节  TX {} 字节",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            self.rows.len(),
            self.rx_bytes,
            self.tx_bytes
        );
        out.push_str("# 格式: [时间] 方向 HEX |文本|\n");
        for row in &self.rows {
            if out.len() >= 8192 {
                writer.write_all(out.as_bytes())?;
                out.clear();
            }
            if row.truncated {
                out.push_str("# 本条仅保留尾部\n");
            }
            if let Some(bytes) = &row.rx {
                let _ = write!(out, "[{}] RX ", row.time);
                write_hex_to(&mut out, bytes);
                out.push_str(" |");
                let lossy = String::from_utf8_lossy(bytes);
                write_text_to(&mut out, &lossy);
                out.push_str("|\n");
            }
            if let Some(bytes) = &row.tx {
                let _ = write!(out, "[{}] TX ", row.time);
                write_hex_to(&mut out, bytes);
                out.push_str(" |");
                let lossy = String::from_utf8_lossy(bytes);
                write_text_to(&mut out, &lossy);
                out.push_str("|\n");
            }
        }
        writer.write_all(out.as_bytes())?;
        writer.flush()
    }
}

/// 字节转成 `AA BB CC` 形式的 HEX 字符串。
pub fn format_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 3);
    write_hex_to(&mut s, bytes);
    s
}

/// Append HEX to an existing output buffer without a second temporary allocation.
fn write_hex_to(out: &mut String, bytes: &[u8]) {
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push(HEX_UPPER[(b >> 4) as usize] as char);
        out.push(HEX_UPPER[(b & 0x0f) as usize] as char);
    }
}

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

/// 字节按 UTF-8 解码为文本，不可打印字符用 `·` 占位，保证单行显示。
pub fn format_text(bytes: &[u8]) -> String {
    let lossy = String::from_utf8_lossy(bytes);
    let mut s = String::with_capacity(lossy.len());
    write_text_to(&mut s, &lossy);
    s
}

/// Append the printable text projection into an existing String.
fn write_text_to(out: &mut String, text: &str) {
    for ch in text.chars() {
        if ch == '\t' {
            out.push(' ');
        } else if ch.is_control() {
            out.push('·');
        } else {
            out.push(ch);
        }
    }
}

/// 解析用户输入的 HEX 字符串。
///
/// 支持 `0D0A`、`0D 0A`、`0D,0A`、`0x0D 0x0A`、`0d-0a` 以及多行输入；
/// 每个字节必须是两个十六进制字符。
pub fn parse_hex(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() / 2);
    let count = scan_hex(input, |byte| out.push(byte))?;
    debug_assert_eq!(out.len(), count);
    Ok(out)
}

pub fn hex_len(input: &str) -> Result<usize, String> {
    scan_hex(input, |_| {})
}

fn scan_hex(input: &str, mut emit: impl FnMut(u8)) -> Result<usize, String> {
    let mut high = None;
    let mut count = 0;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '0' && matches!(chars.peek(), Some('x') | Some('X')) {
            chars.next();
            continue;
        }
        if c.is_ascii_hexdigit() {
            let value = hex_val(c)?;
            if let Some(hi) = high.take() {
                emit((hi << 4) | value);
                count += 1;
            } else {
                high = Some(value);
            }
        } else if c.is_whitespace() || matches!(c, ',' | ';' | ':' | '-' | '_' | '|') {
            // 分隔符，忽略
        } else {
            return Err(format!("HEX 输入中存在非法字符 `{c}`"));
        }
    }
    if high.is_some() {
        return Err(format!(
            "HEX 输入位数为奇数（{} 个十六进制字符），每字节需要两位",
            count * 2 + 1
        ));
    }
    Ok(count)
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
    fn preview_matches_encoding() {
        for text in ["", "0xA0-0xff", " 0X00, 12\n34", "abc", "9g", "中文"] {
            assert_eq!(hex_len(text), parse_hex(text).map(|bytes| bytes.len()));
        }
    }

    #[test]
    fn split_preserves_crlf_at_every_boundary() {
        let data = b"first\r\n\nsecond\r\r\nthird\nlast";
        for split in 0..=data.len() {
            let mut c = Console::default();
            c.push_rx_at(&data[..split], "now");
            c.push_rx_at(&data[split..], "now");
            assert!(Arc::ptr_eq(&c.rows[0].time, &c.rows[3].time));
            c.flush_partial();
            let rows: Vec<_> = c.rows.iter().map(|r| r.rx.as_deref().unwrap()).collect();
            assert_eq!(
                rows,
                [b"first".as_slice(), b"", b"second\r", b"third", b"last"]
            );
            assert_eq!(c.rx_bytes, data.len() as u64);
        }
    }

    #[test]
    fn export_snapshot_survives_clear_and_propagates_errors() {
        let mut c = Console::default();
        c.push_tx_at(&[65; 4096], "before");
        c.push_rx_at(b"next\n", "after");
        let snapshot = c.snapshot();
        assert!(Arc::ptr_eq(
            c.rows[0].tx.as_ref().unwrap(),
            snapshot.rows[0].tx.as_ref().unwrap()
        ));
        c.clear();
        let text = snapshot.export_log();
        assert!(text.contains("[before] TX 41 41"));
        assert!(text.contains("[after] RX 6E 65 78 74"));
        assert!(snapshot.write_log(&mut [0u8; 5][..]).is_err());
    }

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
        let lines: Vec<String> = c
            .rows
            .iter()
            .map(|r| format_text(r.rx.as_deref().unwrap()))
            .collect();
        assert_eq!(lines, vec!["OK".to_string(), "READY".to_string()]);
        assert!(c.has_partial());
        c.push_rx_at(b"-line\n", "T");
        let last = c.rows.back().unwrap();
        assert_eq!(format_text(last.rx.as_deref().unwrap()), "half-line");
        assert!(!c.has_partial());
        assert_eq!(c.rx_bytes, 21);
    }

    #[test]
    fn chunk_mode_keeps_one_row_per_write() {
        let mut c = Console {
            split_lines: false,
            ..Console::default()
        };
        c.push_rx_at(b"A\r\nB", "T");
        assert_eq!(c.rows.len(), 1);
        assert_eq!(format_text(c.rows[0].rx.as_deref().unwrap()), "A··B");
    }

    #[test]
    fn full_ring_stays_bounded_through_wraparound() {
        let mut c = Console::default();
        for _ in 0..15000 {
            c.push_rx_at(b"x\n", "t");
        }
        assert_eq!(c.rows.len(), 5000);
        assert_eq!(c.rows.front().unwrap().seq, 10001);
        assert_eq!(c.held_bytes, 5000);
        assert!(c.rows.capacity() <= 5000);
        c.max_rows = 0;
        c.push_rx_at(b"y\n", "t");
        assert!(c.rows.is_empty());
        assert_eq!(c.held_bytes, 0);
    }

    #[test]
    fn rows_are_capped() {
        let mut c = Console {
            max_rows: 3,
            ..Console::default()
        };
        for i in 0..10u8 {
            c.push_tx_at(&[i], "T");
        }
        assert_eq!(c.rows.len(), 3);
        assert_eq!(c.rows.front().unwrap().tx.as_deref(), Some(&[7u8][..]));
        assert_eq!(c.tx_bytes, 10);
    }

    #[test]
    fn long_line_is_flushed() {
        let mut c = Console::default();
        c.push_rx_at(&vec![b'a'; MAX_PARTIAL + 10], "T");
        assert_eq!(c.rows.len(), 1);
        assert!(!c.has_partial());
    }

    /// 同一毫秒的收发要落在同一行上，这样左右两列的时间戳天然一致。
    #[test]
    fn order_and_limit() {
        let mut c = Console::default();
        c.push_tx_at(b"hello", "t");
        c.push_rx_at(b"ok\n", "t");
        assert_eq!(c.rows.len(), 2);
        assert!(c.rows[0].tx.is_some());
        c.max_bytes = 3;
        c.push_tx_at(b"abcdef", "t");
        assert_eq!(c.rows.len(), 1);
        assert!(c.rows[0].truncated);
        assert_eq!(c.rows[0].tx.as_deref(), Some(&b"def"[..]));
    }
    #[test]
    fn many_lines_in_one_chunk() {
        let mut c = Console::default();
        let chunk: Vec<u8> = (0..500).flat_map(|_| b"OK\r\n".to_vec()).collect();
        c.push_rx_at(&chunk, "T");
        assert_eq!(c.rows.len(), 500);
        assert!(!c.has_partial());
        assert!(c.rows.iter().all(|r| r.rx.as_deref() == Some(&b"OK"[..])));
        assert_eq!(c.rx_bytes, chunk.len() as u64);
    }

    /// 一行的两半分两次到（CRLF 被切开）时也要拼对。
    #[test]
    fn crlf_split_across_chunks() {
        let mut c = Console::default();
        c.push_rx_at(b"AB\r", "T");
        assert_eq!(c.rows.len(), 0, "只有 \\r 还不该成行");
        c.push_rx_at(b"\nCD", "T");
        assert_eq!(c.rows.len(), 1);
        assert_eq!(c.rows[0].rx.as_deref(), Some(&b"AB"[..]));
        assert!(c.has_partial());
        c.push_rx_at(b"\r\n", "T");
        assert_eq!(c.rows.len(), 2);
        assert_eq!(c.rows[1].rx.as_deref(), Some(&b"CD"[..]));
        assert!(!c.has_partial());
    }

    /// 字节总量上限：总量超了从最旧的行开始丢，行数上限仍独立生效。
    #[test]
    fn byte_budget_evicts_oldest_rows() {
        let mut c = Console {
            max_rows: 1000,
            max_bytes: 250,
            ..Console::default()
        };
        for _ in 0..10 {
            c.push_tx_at(&[b'x'; 100], "T");
        }
        assert!(c.rows.len() <= 3, "只该留 3 行，实际 {}", c.rows.len());
        assert!(c.rows.len() >= 2, "至少留两行，不能把刚写的一行也丢掉");
        // 计数不受丢行影响
        assert_eq!(c.tx_bytes, 1000);
    }

    #[test]
    fn export_log_covers_both_directions() {
        let mut c = Console::default();
        c.push_tx_at(b"AT", "12:00:00.100");
        c.push_rx_at(b"OK\n", "12:00:00.150");
        let log = c.export_log();
        assert!(log.contains("[12:00:00.100] TX 41 54 |AT|"), "{log}");
        assert!(log.contains("[12:00:00.150] RX 4F 4B |OK|"), "{log}");
        assert!(log.contains("行数: 2"), "{log}");
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024), "1.0 KB");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(format_duration(3661), "01:01:01");
    }

    /// Repeatable hot-path baseline. Run with:
    /// cargo test --release console::tests::perf_console_hot_paths -- --ignored --nocapture
    #[test]
    #[ignore = "manual performance baseline"]
    fn perf_console_hot_paths() {
        use std::hint::black_box;
        use std::time::Instant;

        fn report(label: &str, iterations: usize, f: impl FnMut()) {
            let mut f = f;
            f(); // warm-up
            let start = Instant::now();
            for _ in 0..iterations {
                f();
            }
            let elapsed = start.elapsed();
            eprintln!(
                "PERF {label}: total={:.2}ms, per_iter={:.2}us ({:.1}ns), iterations={iterations}",
                elapsed.as_secs_f64() * 1000.0,
                elapsed.as_secs_f64() * 1_000_000.0 / iterations as f64,
                elapsed.as_nanos() as f64 / iterations as f64,
            );
        }

        let stamp = "12:34:56.789";
        let line = vec![b'A'; 96];
        let mut chunk = Vec::with_capacity(99 * 1024);
        for _ in 0..1024 {
            chunk.extend_from_slice(&line);
            chunk.push(b'\n');
        }
        report("rx 99KiB / 1024 lines", 150, || {
            let mut c = Console::default();
            c.push_rx_at(black_box(&chunk), stamp);
            black_box(c.rows.len());
        });

        let mut many_chunks = Vec::with_capacity(97 * 4096);
        for _ in 0..4096 {
            many_chunks.extend_from_slice(&line);
            many_chunks.push(b'\n');
        }
        report("rx 4096 chunks / ~379KiB", 40, || {
            let mut c = Console::default();
            for part in many_chunks.chunks(97) {
                c.push_rx_at(black_box(part), stamp);
            }
            black_box(c.rows.len());
        });

        let binary: Vec<u8> = (0..4096).map(|i| (i % 256) as u8).collect();
        report("format HEX 4KiB", 1000, || {
            black_box(format_hex(black_box(&binary)));
        });
        report("format text 4KiB", 1000, || {
            black_box(format_text(black_box(&binary)));
        });

        let mut c = Console::default();
        for i in 0..5000 {
            c.push_rx_at(
                &line,
                if i % 2 == 0 {
                    "12:34:56.789"
                } else {
                    "12:34:56.790"
                },
            );
        }
        let log_start = Instant::now();
        for _ in 0..100 {
            black_box(c.export_log());
        }
        let log_elapsed = log_start.elapsed();
        eprintln!(
            "PERF export log 5000 rows: total={:.2}ms, per_iter={:.2}us ({:.1}ns), iterations=100",
            log_elapsed.as_secs_f64() * 1000.0,
            log_elapsed.as_secs_f64() * 10.0,
            log_elapsed.as_nanos() as f64 / 100.0,
        );
    }
}
