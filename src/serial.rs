//! 串口层：端口枚举、打开/关闭、后台读线程、调制解调器信号线控制。
//!
//! 读线程只做“读+投递”，不持有 UI 状态；数据通过 mpsc 交给界面层。

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serialport::{
    ClearBuffer, DataBits, FlowControl, Parity, SerialPort, SerialPortType, StopBits,
};

/// 读超时：决定关闭串口时读线程多快能退出，也影响最小发送延迟。
const READ_TIMEOUT: Duration = Duration::from_millis(30);

/// 常用波特率。
pub const BAUD_PRESETS: &[u32] = &[
    1200, 2400, 4800, 9600, 19200, 38400, 57600, 115200, 230400, 460800, 921600, 1_000_000,
    1_500_000, 2_000_000, 3_000_000,
];

/// 唤醒 UI 的回调（数据到达时立即重绘，而不是靠轮询）。
pub type Waker = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ParityKind {
    None,
    Odd,
    Even,
}

impl ParityKind {
    pub const ALL: [ParityKind; 3] = [ParityKind::None, ParityKind::Odd, ParityKind::Even];

    pub fn label(self) -> &'static str {
        match self {
            ParityKind::None => "无",
            ParityKind::Odd => "奇",
            ParityKind::Even => "偶",
        }
    }

    pub fn letter(self) -> char {
        match self {
            ParityKind::None => 'N',
            ParityKind::Odd => 'O',
            ParityKind::Even => 'E',
        }
    }

    fn to_serial(self) -> Parity {
        match self {
            ParityKind::None => Parity::None,
            ParityKind::Odd => Parity::Odd,
            ParityKind::Even => Parity::Even,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlowKind {
    None,
    Software,
    Hardware,
}

impl FlowKind {
    pub const ALL: [FlowKind; 3] = [FlowKind::None, FlowKind::Software, FlowKind::Hardware];

    pub fn label(self) -> &'static str {
        match self {
            FlowKind::None => "无",
            FlowKind::Software => "软件 XON/XOFF",
            FlowKind::Hardware => "硬件 RTS/CTS",
        }
    }

    fn to_serial(self) -> FlowControl {
        match self {
            FlowKind::None => FlowControl::None,
            FlowKind::Software => FlowControl::Software,
            FlowKind::Hardware => FlowControl::Hardware,
        }
    }
}

/// 串口参数。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PortConfig {
    pub path: String,
    pub baud: u32,
    pub data_bits: u8,
    pub parity: ParityKind,
    pub stop_bits: u8,
    pub flow: FlowKind,
}

impl Default for PortConfig {
    fn default() -> Self {
        Self {
            path: String::new(),
            baud: 115200,
            data_bits: 8,
            parity: ParityKind::None,
            stop_bits: 1,
            flow: FlowKind::None,
        }
    }
}

impl PortConfig {
    /// 形如 `COM3 115200 8N1`。
    pub fn summary(&self) -> String {
        format!(
            "{} {} {}{}{}",
            if self.path.is_empty() {
                "<未选择>"
            } else {
                &self.path
            },
            self.baud,
            self.data_bits,
            self.parity.letter(),
            self.stop_bits
        )
    }
}

/// 一个可选串口的描述。
#[derive(Debug, Clone)]
pub struct PortDesc {
    pub name: String,
    pub detail: String,
}

/// 枚举系统串口。
pub fn list_ports() -> Result<Vec<PortDesc>, String> {
    let ports = serialport::available_ports().map_err(|e| format!("枚举串口失败：{e}"))?;
    let mut out: Vec<PortDesc> = ports
        .into_iter()
        .map(|p| PortDesc {
            detail: describe(&p.port_type),
            name: p.port_name,
        })
        .collect();
    // COM10 等要按数字排序才自然
    out.sort_by_key(|p| port_sort_key(&p.name));
    Ok(out)
}

fn port_sort_key(name: &str) -> (u32, String) {
    let digits: String = name.chars().filter(|c| c.is_ascii_digit()).collect();
    (
        digits.parse::<u32>().unwrap_or(u32::MAX),
        name.to_ascii_uppercase(),
    )
}

fn describe(kind: &SerialPortType) -> String {
    match kind {
        SerialPortType::UsbPort(usb) => {
            let mut parts: Vec<String> = Vec::new();
            if let Some(m) = &usb.manufacturer {
                parts.push(m.clone());
            }
            if let Some(p) = &usb.product {
                parts.push(p.clone());
            }
            let mut s = format!("USB {:04X}:{:04X}", usb.vid, usb.pid);
            if !parts.is_empty() {
                s.push(' ');
                s.push_str(&parts.join(" "));
            }
            if let Some(sn) = &usb.serial_number {
                s.push_str(&format!(" SN {sn}"));
            }
            s
        }
        SerialPortType::PciPort => "板载 / PCI 串口".to_owned(),
        SerialPortType::BluetoothPort => "蓝牙串口".to_owned(),
        SerialPortType::Unknown => "类型未知".to_owned(),
    }
}

/// 读线程投递的事件。
#[derive(Debug)]
pub enum RxEvent {
    Data(Vec<u8>),
    Error(String),
}

/// 串口连接。
pub struct SerialLink {
    port: Option<Box<dyn SerialPort>>,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    rx: Option<Receiver<RxEvent>>,
    /// 当前（或最后一次）打开的端口名。
    pub path: String,
    pub opened_at: Option<Instant>,
    pub dtr: bool,
    pub rts: bool,
}

impl Default for SerialLink {
    fn default() -> Self {
        Self {
            port: None,
            stop: Arc::new(AtomicBool::new(false)),
            reader: None,
            rx: None,
            path: String::new(),
            opened_at: None,
            dtr: false,
            rts: false,
        }
    }
}

impl SerialLink {
    pub fn is_open(&self) -> bool {
        self.port.is_some()
    }

    /// 已连接时长。
    pub fn uptime(&self) -> Option<Duration> {
        self.opened_at.map(|t| t.elapsed())
    }

    pub fn open(&mut self, cfg: &PortConfig, waker: Waker) -> Result<(), String> {
        self.close();

        let path = cfg.path.trim();
        if path.is_empty() {
            return Err("请先选择串口".to_owned());
        }
        #[cfg(windows)]
        if path.contains('/') {
            // Windows 上不存在 `/dev/...`，给出明确提示而不是难懂的系统错误。
            return Err(format!("`{path}` 不是 Windows 串口名，应形如 COM3"));
        }

        let data_bits = match cfg.data_bits {
            5 => DataBits::Five,
            6 => DataBits::Six,
            7 => DataBits::Seven,
            _ => DataBits::Eight,
        };
        let stop_bits = if cfg.stop_bits == 2 {
            StopBits::Two
        } else {
            StopBits::One
        };

        let mut port = serialport::new(path, cfg.baud)
            .data_bits(data_bits)
            .parity(cfg.parity.to_serial())
            .stop_bits(stop_bits)
            .flow_control(cfg.flow.to_serial())
            .timeout(READ_TIMEOUT)
            .open()
            .map_err(|e| format!("打开 {path} 失败：{e}"))?;

        let reader_port = port
            .try_clone()
            .map_err(|e| format!("创建读句柄失败：{e}"))?;

        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let reader = std::thread::Builder::new()
            .name("serial-reader".to_owned())
            .spawn(move || read_loop(reader_port, tx, stop_for_thread, waker))
            .map_err(|e| format!("启动读线程失败：{e}"))?;

        // 默认拉住 DTR/RTS（多数调试工具的行为），失败不致命。
        let _ = port.write_data_terminal_ready(true);
        let _ = port.write_request_to_send(true);

        self.port = Some(port);
        self.stop = stop;
        self.reader = Some(reader);
        self.rx = Some(rx);
        self.path = path.to_owned();
        self.opened_at = Some(Instant::now());
        self.dtr = true;
        self.rts = true;
        Ok(())
    }

    pub fn close(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // 丢掉自己的句柄，读线程会在下一个超时周期退出。
        self.port = None;
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
        self.rx = None;
        self.opened_at = None;
    }

    /// 取出最多 `max` 条待处理事件。
    pub fn poll(&mut self, max: usize) -> Vec<RxEvent> {
        let mut out = Vec::new();
        let Some(rx) = self.rx.as_ref() else {
            return out;
        };
        for _ in 0..max {
            match rx.try_recv() {
                Ok(ev) => out.push(ev),
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
        out
    }

    pub fn write(&mut self, data: &[u8]) -> Result<(), String> {
        let port = self.port.as_mut().ok_or_else(|| "串口未打开".to_owned())?;
        port.write_all(data)
            .and_then(|()| port.flush())
            .map_err(|e| format!("发送失败：{e}"))
    }

    pub fn set_dtr(&mut self, on: bool) -> Result<(), String> {
        let port = self.port.as_mut().ok_or_else(|| "串口未打开".to_owned())?;
        port.write_data_terminal_ready(on)
            .map_err(|e| format!("设置 DTR 失败：{e}"))?;
        self.dtr = on;
        Ok(())
    }

    pub fn set_rts(&mut self, on: bool) -> Result<(), String> {
        let port = self.port.as_mut().ok_or_else(|| "串口未打开".to_owned())?;
        port.write_request_to_send(on)
            .map_err(|e| format!("设置 RTS 失败：{e}"))?;
        self.rts = on;
        Ok(())
    }

    /// `(CTS, DSR)`；未打开时返回 `None`。
    pub fn modem_lines(&mut self) -> Option<(bool, bool)> {
        let port = self.port.as_mut()?;
        Some((
            port.read_clear_to_send().ok()?,
            port.read_data_set_ready().ok()?,
        ))
    }

    /// 清空驱动缓冲区（接收/发送）。
    pub fn clear_buffers(&mut self) {
        if let Some(port) = self.port.as_mut() {
            let _ = port.clear(ClearBuffer::All);
        }
    }
}

impl Drop for SerialLink {
    fn drop(&mut self) {
        self.close();
    }
}

fn read_loop(
    mut port: Box<dyn SerialPort>,
    tx: Sender<RxEvent>,
    stop: Arc<AtomicBool>,
    waker: Waker,
) {
    let mut buf = vec![0u8; 8192];
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match port.read(&mut buf) {
            // 超时读到的 0 字节：串口没有 EOF 语义，继续等。
            Ok(0) => std::thread::sleep(Duration::from_millis(2)),
            Ok(n) => {
                if tx.send(RxEvent::Data(buf[..n].to_vec())).is_err() {
                    break;
                }
                waker();
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted
                ) => {}
            Err(e) => {
                // 设备被拔出 / 句柄失效：把错误交给界面提示。
                let _ = tx.send(RxEvent::Error(e.to_string()));
                waker();
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_summary_and_defaults() {
        let mut cfg = PortConfig::default();
        assert_eq!(cfg.summary(), "<未选择> 115200 8N1");
        cfg.path = "COM7".to_owned();
        cfg.baud = 9600;
        cfg.parity = ParityKind::Even;
        cfg.stop_bits = 2;
        assert_eq!(cfg.summary(), "COM7 9600 8E2");
    }

    #[test]
    fn port_sorting_is_numeric() {
        let mut names = vec!["COM10", "COM2", "COM1"];
        names.sort_by_key(|n| port_sort_key(n));
        assert_eq!(names, vec!["COM1", "COM2", "COM10"]);
    }

    #[test]
    fn usb_port_description() {
        let kind = SerialPortType::UsbPort(serialport::UsbPortInfo {
            vid: 0x1a86,
            pid: 0x7523,
            serial_number: Some("SN123".to_owned()),
            manufacturer: Some("wch.cn".to_owned()),
            product: Some("USB-SERIAL CH340".to_owned()),
        });
        let d = describe(&kind);
        assert!(d.contains("1A86:7523"));
        assert!(d.contains("CH340"));
    }

    #[test]
    fn list_ports_does_not_panic() {
        // 没有串口也能正常返回
        let _ = list_ports();
    }
}
