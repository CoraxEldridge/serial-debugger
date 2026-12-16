//! 串口层：端口枚举、打开/关闭、后台读/写线程、调制解调器信号线控制。
//!
//! 线程模型：
//! - **读线程**只做"读 + 投递"，不持有 UI 状态。
//! - **写线程**独占一个写句柄，`write_all` 在这里阻塞，UI 线程只入队。
//!   这很重要：Windows 上 `WriteFile` 会阻塞到驱动收下字节，USB CDC 约 10 µs/字节
//!   （4 KB 要 40 ms），UART 桥则是"字节数 × 10 / 波特率"（9600 发 100 字节 = 103 ms）。
//!   在 UI 线程上做这件事就是肉眼可见的卡顿。
//! - 两者的事件共用一条 `mpsc` 回传，UI 每帧 `poll` 一次。

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serialport::{DataBits, FlowControl, Parity, SerialPort, SerialPortType, StopBits};

/// 读超时：决定关闭串口时读线程多快能退出，也影响最小发送延迟。
const READ_TIMEOUT: Duration = Duration::from_millis(30);

/// 发送队列上限。设备不接收时宁可报错，也不能让待发数据无限堆积。
const TX_QUEUE: usize = 32;

/// 发送总时限的下限 / 上限。实际时限按"字节数 × 10 / 波特率"再留 3 秒余量。
const TX_BUDGET_MIN: Duration = Duration::from_secs(3);
const TX_BUDGET_MAX: Duration = Duration::from_secs(60);

/// 常用波特率。
pub const BAUD_PRESETS: &[u32] = &[
    1200, 2400, 4800, 9600, 19200, 38400, 57600, 115200, 230400, 460800, 921600, 1_000_000,
    1_500_000, 2_000_000, 3_000_000,
];

/// 唤醒 UI 的回调（数据到达时立即重绘，而不是靠轮询）。
pub type Waker = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Hash, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq)]
pub struct PortDesc {
    pub name: String,
    pub detail: String,
}

/// 枚举系统串口。
///
/// 注意：Windows 上走 SetupAPI/注册表，可能耗时几毫秒到几十毫秒，
/// 因此界面不要直接调用，用 [`PortScanner`] 在后台线程扫。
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

/// 后台端口扫描器：枚举动作在独立线程里做，避免阻塞界面。
pub struct PortScanner {
    request: Sender<()>,
    result: Receiver<Result<Vec<PortDesc>, String>>,
    in_flight: bool,
    worker: Option<JoinHandle<()>>,
}

impl Default for PortScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl PortScanner {
    pub fn new() -> Self {
        let (req_tx, req_rx) = mpsc::channel::<()>();
        let (res_tx, res_rx) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("port-scan".to_owned())
            .spawn(move || {
                while req_rx.recv().is_ok() {
                    if res_tx.send(list_ports()).is_err() {
                        break;
                    }
                }
            })
            .ok();
        Self {
            request: req_tx,
            result: res_rx,
            in_flight: false,
            worker,
        }
    }

    /// 请求一次扫描；已有扫描在跑时返回 `false`（不排队，避免积压）。
    pub fn request(&mut self) -> bool {
        if self.in_flight {
            return false;
        }
        match self.request.send(()) {
            Ok(()) => {
                self.in_flight = true;
                true
            }
            Err(_) => false,
        }
    }

    /// 取一次扫描结果（非阻塞）。
    pub fn try_result(&mut self) -> Option<Result<Vec<PortDesc>, String>> {
        match self.result.try_recv() {
            Ok(r) => {
                self.in_flight = false;
                Some(r)
            }
            Err(_) => None,
        }
    }
}

impl Drop for PortScanner {
    fn drop(&mut self) {
        // 丢掉请求端，工作线程在 recv 返回 Err 后自行退出
        let (dead, _) = mpsc::channel();
        let _ = std::mem::replace(&mut self.request, dead);
        if let Some(h) = self.worker.take()
            && h.is_finished()
        {
            let _ = h.join();
        }
    }
}

/// 链路事件：读线程与写线程共用一条通道回传界面。
#[derive(Debug)]
pub enum LinkEvent {
    /// 收到一段数据。
    Data(Vec<u8>),
    /// 读取中断（通常是设备被拔掉）。
    ReadError(String),
    /// 一条发送完成。
    Sent {
        len: usize,
        elapsed: Duration,
        bytes: Arc<[u8]>,
        task: Option<u64>,
    },
    /// 一条发送失败。
    SendFailed(String, Option<u64>),
}

/// 一条待发送任务。
struct Schedule {
    bytes: Arc<[u8]>,
    period: Duration,
    due: Instant,
}
type Schedules = Arc<Mutex<BTreeMap<u64, Schedule>>>;

struct TxJob {
    bytes: Arc<[u8]>,
    /// 同步发送（自检用）拿结果的地方；异步发送为 `None`。
    ack: Option<SyncSender<Result<(), String>>>,
}

/// 串口连接。
pub struct SerialLink {
    /// 界面侧句柄，只用来做 DTR/RTS、信号线、清缓冲区，不参与写数据。
    port: Option<Box<dyn SerialPort>>,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    /// 发送队列（有界）。
    jobs: Option<SyncSender<TxJob>>,
    schedules: Schedules,
    writer: Option<JoinHandle<()>>,
    events: Option<Receiver<LinkEvent>>,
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
            jobs: None,
            schedules: Default::default(),
            writer: None,
            events: None,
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
        // 上一个写线程可能还在收尾（它持有旧句柄），此时立刻重开会被系统拒绝。
        let contention = self.writer.as_ref().is_some_and(|h| !h.is_finished());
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

        let mut port = open_port(cfg, path, data_bits, stop_bits, contention)?;

        let reader_port = port
            .try_clone()
            .map_err(|e| format!("创建读句柄失败：{e}"))?;
        let writer_port = port
            .try_clone()
            .map_err(|e| format!("创建写句柄失败：{e}"))?;

        // Bound queued RX payloads to at most 4 MiB per session.
        let (event_tx, event_rx) = mpsc::sync_channel(512);
        let (job_tx, job_rx) = mpsc::sync_channel(TX_QUEUE);
        let stop = Arc::new(AtomicBool::new(false));

        let reader = std::thread::Builder::new()
            .name("serial-reader".to_owned())
            .spawn({
                let stop = Arc::clone(&stop);
                let event_tx = event_tx.clone();
                move || read_loop(reader_port, event_tx, stop, waker)
            })
            .map_err(|e| format!("启动读线程失败：{e}"))?;

        let baud = cfg.baud;
        self.schedules = Default::default();
        let timers = self.schedules.clone();
        let writer = std::thread::Builder::new()
            .name("serial-writer".to_owned())
            .spawn({
                let stop = Arc::clone(&stop);
                move || write_loop(writer_port, job_rx, event_tx, stop, baud, timers)
            })
            .map_err(|e| format!("启动写线程失败：{e}"))?;

        // 默认拉住 DTR/RTS（多数调试工具的行为），失败不致命。
        let _ = port.write_data_terminal_ready(true);
        let _ = port.write_request_to_send(true);

        self.port = Some(port);
        self.stop = stop;
        self.reader = Some(reader);
        self.jobs = Some(job_tx);
        self.writer = Some(writer);
        self.events = Some(event_rx);
        self.path = path.to_owned();
        self.opened_at = Some(Instant::now());
        self.dtr = true;
        self.rts = true;
        Ok(())
    }

    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
    pub fn close(&mut self) {
        self.request_stop();
        self.schedules.lock().unwrap().clear();
        // 丢掉自己的句柄，读线程会在下一个超时周期退出。
        self.port = None;
        // 关掉发送队列：写线程收完当前任务后退出。
        self.jobs = None;
        // Wake a producer blocked on a full channel before waiting for it.
        self.events = None;
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
        // 写线程可能正卡在一次写里（设备停收），不能 join —— 那会把 UI 卡住。
        // 它会在自己的时限内退出并释放句柄；open() 会为重开留重试窗口。
        if let Some(handle) = self.writer.take()
            && handle.is_finished()
        {
            let _ = handle.join();
        }

        self.opened_at = None;
    }

    pub fn schedule(&self, id: u64, payload: Option<(Vec<u8>, u64)>) -> Result<(), String> {
        let jobs = self.jobs.as_ref().ok_or("请先连接目标串口")?;
        let mut timers = self.schedules.lock().unwrap();
        if let Some((bytes, ms)) = payload {
            let period = Duration::from_millis(ms.clamp(10, 3600000));
            timers.insert(
                id,
                Schedule {
                    bytes: bytes.into(),
                    period,
                    due: Instant::now() + period,
                },
            );
        } else {
            timers.remove(&id);
        }
        drop(timers);
        // An empty job wakes recv_timeout. A full queue already wakes the worker.
        if let Err(mpsc::TrySendError::Disconnected(_)) = jobs.try_send(TxJob {
            bytes: Arc::from([]),
            ack: None,
        }) {
            self.schedules.lock().unwrap().remove(&id);
            return Err("串口已关闭".into());
        }
        Ok(())
    }
    pub fn running(&self, id: u64) -> bool {
        self.schedules.lock().unwrap().contains_key(&id)
    }
    /// 把数据交给写线程，立即返回（界面永不被写操作阻塞）。
    pub fn send(&mut self, data: &[u8]) -> Result<(), String> {
        self.enqueue(data, None)
    }

    /// 同步发送：等写线程写完才返回。给 `--selftest` 这类非界面路径用。
    pub fn write(&mut self, data: &[u8]) -> Result<(), String> {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        self.enqueue(data, Some(ack_tx))?;
        match ack_rx.recv_timeout(TX_BUDGET_MAX + Duration::from_secs(1)) {
            Ok(r) => r,
            Err(_) => Err("发送等待超时".to_owned()),
        }
    }

    fn enqueue(
        &mut self,
        data: &[u8],
        ack: Option<SyncSender<Result<(), String>>>,
    ) -> Result<(), String> {
        let jobs = self.jobs.as_ref().ok_or_else(|| "串口未打开".to_owned())?;
        let job = TxJob {
            bytes: data.into(),
            ack,
        };
        match jobs.try_send(job) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(_)) => Err(format!(
                "发送队列已满（{} 条待发），设备可能没在接收数据",
                TX_QUEUE
            )),
            Err(mpsc::TrySendError::Disconnected(_)) => Err("串口已关闭".to_owned()),
        }
    }

    /// 将最多 `max` 个事件追加到调用方复用的缓冲区，避免每次轮询分配新 Vec。
    pub fn poll_into(&mut self, max: usize, out: &mut Vec<LinkEvent>) {
        out.clear();
        let Some(rx) = self.events.as_ref() else {
            return;
        };
        for _ in 0..max {
            match rx.try_recv() {
                Ok(ev) => out.push(ev),
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    /// 兼容非热路径调用。
    pub fn poll(&mut self, max: usize) -> Vec<LinkEvent> {
        let mut out = Vec::new();
        self.poll_into(max, &mut out);
        out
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
}

impl Drop for SerialLink {
    fn drop(&mut self) {
        self.close();
    }
}

fn open_port(
    cfg: &PortConfig,
    path: &str,
    data_bits: DataBits,
    stop_bits: StopBits,
    retry: bool,
) -> Result<Box<dyn SerialPort>, String> {
    let mut attempts = if retry { 6 } else { 1 };
    loop {
        let opened = serialport::new(path, cfg.baud)
            .data_bits(data_bits)
            .parity(cfg.parity.to_serial())
            .stop_bits(stop_bits)
            .flow_control(cfg.flow.to_serial())
            .timeout(READ_TIMEOUT)
            .open();
        match opened {
            Ok(port) => return Ok(port),
            Err(e) => {
                attempts -= 1;
                if attempts == 0 {
                    return Err(format!("打开 {path} 失败：{e}"));
                }
                // 上一个写线程还攥着句柄，稍等它释放
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// 一次发送的时间预算：按 10 位/字节估算传输时间，再留 3 秒余量。
fn tx_budget(baud: u32, len: usize) -> Duration {
    let baud = baud.max(1) as f64;
    let secs = len as f64 * 10.0 / baud + 3.0;
    let d = Duration::from_secs_f64(secs);
    d.clamp(TX_BUDGET_MIN, TX_BUDGET_MAX)
}

fn read_loop(
    mut port: Box<dyn SerialPort>,
    events: SyncSender<LinkEvent>,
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
                if events.send(LinkEvent::Data(buf[..n].to_vec())).is_err() {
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
                let _ = events.send(LinkEvent::ReadError(e.to_string()));
                waker();
                break;
            }
        }
    }
}

fn write_loop(
    mut port: Box<dyn SerialPort>,
    jobs: Receiver<TxJob>,
    events: SyncSender<LinkEvent>,
    stop: Arc<AtomicBool>,
    baud: u32,
    timers: Schedules,
) {
    let mut last_timed = false;
    while !stop.load(Ordering::Relaxed) {
        // Give a queued manual send a turn even under timer overload.
        let manual = if last_timed {
            jobs.try_recv().ok()
        } else {
            None
        };
        let mut task = None;
        let job = if let Some(job) = manual {
            job
        } else {
            let mut map = timers.lock().unwrap();
            let next = map.iter_mut().min_by_key(|(_, t)| t.due);
            let wait = next
                .as_ref()
                .map(|(_, t)| t.due.saturating_duration_since(Instant::now()));
            if let Some((&id, t)) = next.filter(|(_, t)| t.due <= Instant::now()) {
                t.due = Instant::now() + t.period;
                task = Some(id);
                TxJob {
                    bytes: t.bytes.clone(),
                    ack: None,
                }
            } else {
                drop(map);
                match jobs.recv_timeout(wait.unwrap_or(Duration::from_secs(3600))) {
                    Ok(job) => job,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(_) => break,
                }
            }
        };
        let TxJob { bytes, ack } = job;
        if bytes.is_empty() && ack.is_none() {
            continue;
        }
        last_timed = task.is_some();
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let started = Instant::now();
        let result = write_all_until(
            |chunk| port.write(chunk),
            &bytes,
            started + tx_budget(baud, bytes.len()),
        );
        if let Some(ack) = ack {
            let _ = ack.try_send(result.clone());
        }
        if let Some(id) = task {
            let mut map = timers.lock().unwrap();
            if let Some(t) = map.get_mut(&id).filter(|t| Arc::ptr_eq(&t.bytes, &bytes)) {
                if result.is_err() {
                    map.remove(&id);
                } else if t.due <= Instant::now() {
                    t.due = Instant::now() + t.period;
                }
            }
        }
        let event = match result {
            Ok(()) => LinkEvent::Sent {
                len: bytes.len(),
                elapsed: started.elapsed(),
                bytes,
                task,
            },
            Err(e) => LinkEvent::SendFailed(e, task),
        };
        if events.send(event).is_err() {
            break;
        }
    }
}

/// 把整段字节写完：对"写超时 / 被打断 / 写进 0 字节"重试，超过截止时间才算失败。
///
/// 不用 `write_all` 是因为 Windows 上 `WriteTotalTimeoutConstant` 只有 30 ms，
/// 慢波特率下 `WriteFile` 会分批返回，而 `write_all` 遇到 `Ok(0)` 会直接报 WriteZero。
fn write_all_until(
    mut write: impl FnMut(&[u8]) -> std::io::Result<usize>,
    bytes: &[u8],
    deadline: Instant,
) -> Result<(), String> {
    if bytes.is_empty() {
        return Ok(());
    }
    let mut sent = 0usize;
    while sent < bytes.len() {
        if Instant::now() >= deadline {
            return Err(format!(
                "发送超时（已发 {sent} / {} 字节），设备可能停止接收",
                bytes.len()
            ));
        }
        match write(&bytes[sent..]) {
            Ok(0) => std::thread::sleep(Duration::from_millis(1)),
            Ok(n) => sent += n.min(bytes.len() - sent),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                        | std::io::ErrorKind::WouldBlock
                ) =>
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => return Err(format!("发送失败：{e}")),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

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

    #[test]
    fn sending_without_open_is_rejected() {
        let mut link = SerialLink::default();
        assert_eq!(link.send(b"x").unwrap_err(), "串口未打开");
        assert_eq!(link.write(b"x").unwrap_err(), "串口未打开");
        assert!(link.poll(8).is_empty());
    }

    /// 时间预算要随波特率变大：9600 发 1 KB 约 1 秒，115200 发 1 KB 约 0.09 秒。
    #[test]
    fn tx_budget_scales_with_baud_and_size() {
        let slow = tx_budget(9600, 1024);
        let fast = tx_budget(115_200, 1024);
        assert!(slow > fast, "slow {slow:?} fast {fast:?}");
        assert!(slow >= Duration::from_secs(3));
        assert!(tx_budget(9600, 0) == TX_BUDGET_MIN);
        // 极端小波特率不能超过上限
        assert_eq!(tx_budget(1, 1_000_000), TX_BUDGET_MAX);
    }

    /// 写超时要重试，而不是像 write_all 那样当成 WriteZero 失败。
    #[test]
    fn write_retries_timeouts_and_short_writes() {
        let bytes = b"hello world";
        let mut calls = 0;
        let ok = write_all_until(
            |chunk| {
                calls += 1;
                match calls {
                    1 => Err(io::Error::from(io::ErrorKind::TimedOut)),
                    2 => Ok(0),
                    // 分批写：每次只吃 3 字节
                    _ => Ok(chunk.len().min(3)),
                }
            },
            bytes,
            Instant::now() + Duration::from_secs(5),
        );
        assert!(ok.is_ok(), "{ok:?}");
        assert!(calls >= 5, "应多次重试，实际 {calls} 次");
    }

    #[test]
    fn write_reports_hard_errors() {
        let err = write_all_until(
            |_| Err(io::Error::from(io::ErrorKind::BrokenPipe)),
            b"abc",
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap_err();
        assert!(err.contains("发送失败"), "{err}");
    }

    /// 设备一直不收数据时必须在截止时间收手，不能永远卡住。
    #[test]
    fn write_gives_up_at_deadline() {
        let started = Instant::now();
        let err =
            write_all_until(|_| Ok(0), b"abc", started + Duration::from_millis(30)).unwrap_err();
        assert!(err.contains("发送超时"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    /// 空数据不该触发任何写调用。
    #[test]
    fn empty_payload_writes_nothing() {
        let mut calls = 0;
        write_all_until(
            |_| {
                calls += 1;
                Ok(1)
            },
            b"",
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(calls, 0);
    }

    /// 端口枚举必须在后台线程完成：请求后立刻返回，结果随后可取。
    #[test]
    fn port_scanner_is_async() {
        let mut scanner = PortScanner::new();
        let started = Instant::now();
        assert!(scanner.request(), "首次请求应被接受");
        // 重复请求不会排队
        assert!(!scanner.request(), "扫描在跑时不应重复请求");
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "请求本身必须极快，实际 {:?}",
            started.elapsed()
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut result = None;
        while Instant::now() < deadline {
            if let Some(r) = scanner.try_result() {
                result = Some(r);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let result = result.expect("扫描结果应在 10 秒内回来");
        assert!(result.is_ok(), "枚举不应失败：{result:?}");
        // 结果回来之后可以再次请求
        assert!(scanner.request());
    }
}
