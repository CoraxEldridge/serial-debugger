//! 数据视图模型：收发记录、HEX / 文本格式化、行切分与日志导出。
//!
//! 这里只做纯数据处理，不依赖 GUI 与串口，方便单元测试。

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

/// 监视区的一行。
///
/// 接收与发送共用同一条时间轴：同一毫秒内发生的两个方向会合并到同一行，
/// 因此左右两列的表头时间戳天然一致，可以横向对上"发了什么 / 回了什么"。
/// 单元格内容始终是单行（换行在入库时就已切开），这样界面才能按固定行高虚拟滚动。
#[derive(Debug, Clone)]
pub struct Row {
    pub time: String,
    pub rx: Option<Vec<u8>>,
    pub tx: Option<Vec<u8>>,
    /// 折行后这一行实际需要的高度（像素，取接收 / 发送两列的较大者）。
    /// 由 [`Console::ensure_heights`] 用 egui 的真实排版结果填充并缓存；
    /// `0.0` 表示还没量过。
    pub height: f32,
}

impl Row {
    fn new(time: &str) -> Self {
        Self {
            time: time.to_owned(),
            rx: None,
            tx: None,
            height: 0.0,
        }
    }

    /// 这一行占用的原始字节数（用于总量上限）。
    fn bytes(&self) -> usize {
        self.rx.as_ref().map_or(0, Vec::len) + self.tx.as_ref().map_or(0, Vec::len)
    }
}

/// 单元格所处方向，界面层据此决定用哪种字体颜色去测量。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    Rx,
    Tx,
}

/// 发送时追加的换行符。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

/// 默认保留的原始字节总量上限：行数上限之外的兜底，
/// 避免"8192 字节的巨行 × 5000 行"吃掉几百 MB。
pub const DEFAULT_MAX_BYTES: usize = 6 * 1024 * 1024;

/// 控制台数据模型。
pub struct Console {
    /// 按时间升序排列的行，接收与发送分列在同一行上。
    pub rows: VecDeque<Row>,
    /// 最多保留多少行，超出丢最旧的。
    pub max_rows: usize,
    /// 最多保留多少原始字节，超出从最旧的行开始丢。
    pub max_bytes: usize,
    /// 当前保留的原始字节数（与 `rows` 同步维护）。
    held_bytes: usize,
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
    /// 高度缓存对应的 (列宽位模式, 是否 HEX 显示)。
    wrap_key: Option<(u32, bool)>,
    /// 当前布局下尚未测量的行数；0 时 `ensure_heights` 可 O(1) 返回。
    unmeasured_heights: usize,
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
            paused: false,
            split_lines: true,
            show_time: true,
            hex_view: false,
            auto_scroll: true,
            partial: Vec::new(),
            wrap_key: None,
            unmeasured_heights: 0,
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
        self.unmeasured_heights = 0;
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
                self.add_rx(stamp, data.to_vec());
            }
            return;
        }

        // 追加到未完成行，再按换行切分出完整行。
        //
        // 这里必须只扫一遍、只搬一次：设备一次回几百行时，如果每切一行都
        // "从头 position 再 drain"，代价是 O(行数 × 字节数)，921600 波特下
        // 光切行就能把 UI 线程占满。
        self.partial.extend_from_slice(data);
        let mut start = 0usize;
        while let Some(rel) = self.partial[start..].iter().position(|&b| b == b'\n') {
            let end = start + rel;
            let mut line: Vec<u8> = self.partial[start..end].to_vec();
            if line.last() == Some(&b'\r') {
                line.pop(); // 兼容 CRLF
            }
            self.add_rx(stamp, line);
            start = end + 1;
        }
        if start > 0 {
            self.partial.drain(..start);
        }
        if self.partial.len() > MAX_PARTIAL {
            let line = std::mem::take(&mut self.partial);
            self.add_rx(stamp, line);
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
        self.add_tx(stamp, data.to_vec());
    }

    /// 写入接收列。
    ///
    /// 只有"同一时间戳 + 该方向还空着"才并到上一行；同方向再来一条
    /// （比如一个数据块被切成多行）就另起一行，避免把多行糊成一格。
    fn add_rx(&mut self, stamp: &str, bytes: Vec<u8>) {
        if let Some(last) = self.rows.back_mut()
            && last.time == stamp
            && last.rx.is_none()
        {
            self.held_bytes += bytes.len();
            last.rx = Some(bytes);
            if last.height > 0.0 {
                last.height = 0.0;
                if self.wrap_key.is_some() {
                    self.unmeasured_heights += 1;
                }
            }
            return;
        }
        let mut row = Row::new(stamp);
        row.rx = Some(bytes);
        self.push_row(row);
    }

    /// 写入发送列，合并规则同 [`Self::add_rx`]。
    fn add_tx(&mut self, stamp: &str, bytes: Vec<u8>) {
        if let Some(last) = self.rows.back_mut()
            && last.time == stamp
            && last.tx.is_none()
        {
            self.held_bytes += bytes.len();
            last.tx = Some(bytes);
            if last.height > 0.0 {
                last.height = 0.0;
                if self.wrap_key.is_some() {
                    self.unmeasured_heights += 1;
                }
            }
            return;
        }
        let mut row = Row::new(stamp);
        row.tx = Some(bytes);
        self.push_row(row);
    }

    fn push_row(&mut self, row: Row) {
        // 高度交给 ensure_heights 用真实排版量，这里先标记为未测量
        self.held_bytes += row.bytes();
        self.rows.push_back(row);
        if self.wrap_key.is_some() {
            self.unmeasured_heights += 1;
        }
        // 行数与字节数双重上限：至少保留刚写进来的这一行
        while self.rows.len() > 1
            && (self.rows.len() > self.max_rows || self.held_bytes > self.max_bytes)
        {
            let Some(front) = self.rows.pop_front() else {
                break;
            };
            self.held_bytes = self.held_bytes.saturating_sub(front.bytes());
            if self.wrap_key.is_some() && front.height <= 0.0 {
                self.unmeasured_heights = self.unmeasured_heights.saturating_sub(1);
            }
        }
    }

    /// 用真实排版结果刷新每行的高度缓存。
    ///
    /// `measure` 由界面层提供（拿 egui 的 galley 高度），必须用**绘制时的同一个颜色**，
    /// 否则字体缓存里同一段文字会存两份 galley（内存翻倍且永远命中不了）。
    ///
    /// `budget` 限制单帧最多补测多少行：一次收到几百行、或拖动窗口改变列宽时，
    /// 不会让整帧都被排版占满。补测顺序是**从新到旧**，所以自动滚动到底部时，
    /// 用户正在看的那几行永远是最准的。
    pub fn ensure_heights(
        &mut self,
        wrap_width: f32,
        hex: bool,
        budget: usize,
        measure: impl Fn(&str, Dir) -> f32,
    ) {
        let key = (wrap_width.to_bits(), hex);
        if self.wrap_key != Some(key) {
            self.wrap_key = Some(key);
            for row in &mut self.rows {
                row.height = 0.0;
            }
            self.unmeasured_heights = self.rows.len();
        }
        // Once every row is measured, avoid scanning the entire retained history on
        // every repaint (up to 5000 rows, even while the monitor is otherwise idle).
        if budget == 0 || self.unmeasured_heights == 0 {
            return;
        }

        // 待测数量已知。倒序找最新的未测行，避免每帧 enumerate/filter 扫描全部历史。
        let mut pending = Vec::with_capacity(budget.min(self.unmeasured_heights));
        for idx in (0..self.rows.len()).rev() {
            if self.rows[idx].height <= 0.0 {
                pending.push(idx);
                if pending.len() >= budget {
                    break;
                }
            }
        }
        if pending.is_empty() {
            return;
        }

        let measured: Vec<(usize, f32)> = pending
            .into_iter()
            .map(|idx| {
                let row = &self.rows[idx];
                let mut h = 0.0f32;
                if let Some(bytes) = &row.rx {
                    h = h.max(measure(&body_text(bytes, hex), Dir::Rx));
                }
                if let Some(bytes) = &row.tx {
                    h = h.max(measure(&body_text(bytes, hex), Dir::Tx));
                }
                (idx, h.max(1.0))
            })
            .collect();
        for (idx, h) in measured {
            self.rows[idx].height = h;
            self.unmeasured_heights = self.unmeasured_heights.saturating_sub(1);
        }
    }

    /// 把一列字节转成当前显示模式下的文本。
    pub fn render_body(&self, bytes: &[u8]) -> String {
        body_text(bytes, self.hex_view)
    }

    /// 导出为日志文本（同时包含 HEX 与可读文本，便于事后排查）。
    ///
    /// 保持"一个方向一行"的扁平格式，方便 grep 与对 diff；双列只是界面呈现方式。
    pub fn export_log(&self) -> String {
        let mut out = String::with_capacity(self.rows.len() * 80);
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
        out
    }
}

/// 按当前显示模式把字节转成文本。
fn body_text(bytes: &[u8], hex: bool) -> String {
    if hex {
        format_hex(bytes)
    } else {
        format_text(bytes)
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
    fn paused_counts_bytes_but_hides_rows() {
        let mut c = Console {
            paused: true,
            ..Console::default()
        };
        c.push_rx_at(b"12345", "T");
        assert!(c.rows.is_empty());
        assert_eq!(c.rx_bytes, 5);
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
    fn same_timestamp_merges_into_one_row() {
        let mut c = Console::default();
        c.push_tx_at(b"AT", "12:00:00.100");
        c.push_rx_at(b"OK\n", "12:00:00.100");
        assert_eq!(c.rows.len(), 1);
        let row = &c.rows[0];
        assert_eq!(row.time, "12:00:00.100");
        assert_eq!(row.tx.as_deref(), Some(&b"AT"[..]));
        assert_eq!(row.rx.as_deref(), Some(&b"OK"[..]));
    }

    /// 不同时刻的收发各占一行，时间列严格递增，便于按时间轴对读。
    #[test]
    fn different_timestamps_create_separate_rows() {
        let mut c = Console::default();
        c.push_tx_at(b"AT", "12:00:00.100");
        c.push_rx_at(b"OK\n", "12:00:00.140");
        c.push_tx_at(b"AT+CSQ", "12:00:00.200");
        assert_eq!(c.rows.len(), 3);
        assert!(c.rows[0].rx.is_none());
        assert!(c.rows[1].tx.is_none());
        assert_eq!(c.rows[2].time, "12:00:00.200");
    }

    /// 同方向同一时间戳的多行（一个数据块被切开）不能被糊成一行。
    #[test]
    fn same_direction_never_merges() {
        let mut c = Console::default();
        c.push_rx_at(b"line1\nline2\n", "12:00:00.100");
        assert_eq!(c.rows.len(), 2);
        assert!(c.rows.iter().all(|r| r.rx.is_some() && r.tx.is_none()));
    }

    /// 接收方同一毫秒内先到两条行数据，随后的发送接在最后一行而不是第一行。
    #[test]
    fn tx_merges_into_latest_row_only() {
        let mut c = Console::default();
        c.push_rx_at(b"a\nb\n", "12:00:00.100");
        c.push_tx_at(b"X", "12:00:00.100");
        assert_eq!(c.rows.len(), 2);
        assert!(c.rows[0].tx.is_none());
        assert_eq!(c.rows[1].tx.as_deref(), Some(&b"X"[..]));
    }

    #[test]
    fn heights_are_cached_and_invalidated() {
        let mut c = Console::default();
        c.push_rx_at(b"first\n", "T1");
        c.push_tx_at(b"second", "T2");

        // 假测量：每个字符 10px 高，便于验证取两列的较大者
        let measure = |text: &str, _dir: Dir| text.chars().count() as f32 * 10.0;
        c.ensure_heights(100.0, false, 64, measure);
        assert!(c.rows[0].height >= 50.0, "first 高度 {}", c.rows[0].height);
        assert!(c.rows[1].height >= 60.0, "second 高度 {}", c.rows[1].height);

        // 同宽同模式再调用不会重算（高度保持不变）
        let before = c.rows[0].height;
        c.ensure_heights(100.0, false, 64, |_, _| 999.0);
        assert_eq!(c.rows[0].height, before);

        // 列宽变化后失效并重算
        c.ensure_heights(50.0, false, 64, |_, _| 123.0);
        assert_eq!(c.rows[0].height, 123.0);

        // 同一毫秒合并进来新内容时，该行高度要重新测量，且待测计数保持同步。
        c.push_tx_at(b"x", "T1");
        assert_eq!(c.unmeasured_heights, 1);
        c.ensure_heights(50.0, false, 64, |_, _| 7.0);
        assert_eq!(c.rows.back().unwrap().height, 7.0);
        assert_eq!(c.unmeasured_heights, 0);

        // 内容再次合并时，计数回到 1，重复/空闲测量不漏行。
        c.push_tx_at(b"y", "T1");
        assert_eq!(c.unmeasured_heights, 1);
        c.ensure_heights(50.0, false, 64, |_, _| 8.0);
        assert_eq!(c.rows.back().unwrap().height, 8.0);
        assert_eq!(c.unmeasured_heights, 0);
    }

    /// 测量预算要生效，而且优先补给最新的行（自动滚动时用户看的就是底部）。
    #[test]
    fn measure_budget_prefers_newest_rows() {
        let mut c = Console::default();
        // 用发送列构造多行：接收列默认按换行符切行，单字节进去还留在 partial 里
        for i in 0..10u8 {
            c.push_tx_at(&[b'a' + i], "T");
        }
        c.ensure_heights(100.0, false, 3, |_, _| 10.0);
        let measured: Vec<usize> = c
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.height > 0.0)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(measured, vec![7, 8, 9], "应当只测最新的三行");

        // 下一帧继续从剩下的最新行开始补
        c.ensure_heights(100.0, false, 3, |_, _| 10.0);
        let measured: Vec<usize> = c
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.height > 0.0)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(measured, vec![4, 5, 6, 7, 8, 9]);
        assert_eq!(c.unmeasured_heights, 4);
    }

    /// 换列宽时全部失效，但每帧只补一部分，不会一帧量五千行。
    #[test]
    fn resize_invalidates_but_measuring_is_budgeted() {
        let mut c = Console {
            max_rows: 100,
            ..Console::default()
        };
        for i in 0..100u8 {
            c.push_tx_at(&[b'a' + (i % 26)], "T");
        }
        c.ensure_heights(100.0, false, 1000, |_, _| 5.0);
        assert!(c.rows.iter().all(|r| r.height > 0.0));

        c.ensure_heights(80.0, false, 8, |_, _| 6.0);
        let done = c.rows.iter().filter(|r| r.height > 0.0).count();
        assert_eq!(done, 8, "换宽后这一帧只该量 8 行，实际 {done}");
        assert_eq!(c.unmeasured_heights, 92);

        // 先按后续帧预算补完缓存，再确认空闲帧 O(1) 返回。
        while c.rows.iter().any(|row| row.height <= 0.0) {
            c.ensure_heights(80.0, false, 8, |_, _| 6.0);
        }
        let calls = std::cell::Cell::new(0);
        assert_eq!(c.unmeasured_heights, 0);
        c.ensure_heights(80.0, false, 8, |_, _| {
            calls.set(calls.get() + 1);
            6.0
        });
        assert_eq!(calls.get(), 0, "已测量的行不应在空闲帧重复排版");

        // 如果淘汰的是未测量行，计数随之减少，不能导致之后漏测。
        c.max_rows = 8;
        for i in 0..10u8 {
            c.push_tx_at(&[b'x' + (i % 10)], "new");
        }
        assert_eq!(c.rows.len(), 8);
        assert_eq!(c.unmeasured_heights, 8);
        c.ensure_heights(80.0, false, 3, |_, _| 9.0);
        assert_eq!(c.unmeasured_heights, 5);
    }

    /// 切行必须是线性的：一次回很多行时不能有 O(行数 × 字节数) 的退化。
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

        let mut measured = Console::default();
        for i in 0..5000 {
            measured.push_tx_at(
                &line,
                if i % 2 == 0 {
                    "12:34:56.789"
                } else {
                    "12:34:56.790"
                },
            );
        }
        measured.ensure_heights(640.0, false, usize::MAX, |text, _| text.len() as f32);
        report("old cached scan 5000 rows", 1000, || {
            black_box(measured.rows.iter().filter(|row| row.height <= 0.0).count());
        });
        report("new cached ensure 5000 rows", 1000, || {
            measured.ensure_heights(640.0, false, 256, |text, _| text.len() as f32);
            black_box(measured.rows.len());
        });

        // Cold measurement: each iteration includes all 5000 row measurements.
        report("ensure heights cold 5000 rows", 100, || {
            let mut frame = Console::default();
            for i in 0..5000 {
                frame.push_tx_at(
                    &line,
                    if i % 2 == 0 {
                        "12:34:56.789"
                    } else {
                        "12:34:56.790"
                    },
                );
            }
            frame.ensure_heights(640.0, false, usize::MAX, |text, _| text.len() as f32);
            black_box(frame.rows.len());
        });
    }
}
