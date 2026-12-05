//! egui 界面层。

use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Pos2, Response, RichText, Sense, Shape, Stroke,
    StrokeKind, TextStyle, Ui,
};

use crate::console::{self, Console, Dir, LineEnding, Row};
use crate::serial::{
    self, FlowKind, LinkEvent, ParityKind, PortConfig, PortDesc, PortScanner, SerialLink, Waker,
};
use crate::settings::{SendKey, Settings, SettingsSaver, ThemeChoice};

/// 端口列表自动刷新周期。
const PORTS_REFRESH: Duration = Duration::from_secs(2);
/// 配置写盘的防抖时间。
const SAVE_DEBOUNCE: Duration = Duration::from_secs(1);
/// 状态提示保留时长。
const STATUS_TTL: Duration = Duration::from_secs(8);
/// 调制解调器信号采样周期。
const MODEM_REFRESH: Duration = Duration::from_millis(300);
/// 每帧最多补测多少行高度：接收洪水或拖动窗口时，别让排版占满整帧。
const MEASURE_BUDGET: usize = 256;
/// 拖动窗口 / 调整 HEX 布局后，等尺寸稳定再启动批量行高重排。
const LAYOUT_SETTLE: Duration = Duration::from_millis(140);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Info,
    Ok,
    Warn,
    Error,
}

impl Kind {
    fn color(self) -> Color32 {
        match self {
            Kind::Info => Color32::from_rgb(120, 170, 240),
            Kind::Ok => Color32::from_rgb(90, 200, 120),
            Kind::Warn => Color32::from_rgb(230, 180, 70),
            Kind::Error => Color32::from_rgb(235, 100, 90),
        }
    }
}

struct Status {
    text: String,
    kind: Kind,
    at: Instant,
}

/// 收发速率统计。
struct Rate {
    last: Instant,
    rx0: u64,
    tx0: u64,
    rx: f64,
    tx: f64,
}

impl Default for Rate {
    fn default() -> Self {
        Self {
            last: Instant::now(),
            rx0: 0,
            tx0: 0,
            rx: 0.0,
            tx: 0.0,
        }
    }
}

impl Rate {
    fn update(&mut self, rx: u64, tx: u64) {
        let dt = self.last.elapsed().as_secs_f64();
        if dt < 0.4 {
            return;
        }
        self.rx = (rx.saturating_sub(self.rx0)) as f64 / dt;
        self.tx = (tx.saturating_sub(self.tx0)) as f64 / dt;
        self.rx0 = rx;
        self.tx0 = tx;
        self.last = Instant::now();
    }

    fn reset(&mut self, rx: u64, tx: u64) {
        self.rx0 = rx;
        self.tx0 = tx;
        self.rx = 0.0;
        self.tx = 0.0;
        self.last = Instant::now();
    }
}

pub struct SerialApp {
    cfg: PortConfig,
    ports: Vec<PortDesc>,
    ports_at: Instant,
    port_err: Option<String>,
    link: SerialLink,
    /// 成功打开时使用的参数，用于提示“参数已改动需重开”。
    opened_with: Option<PortConfig>,
    console: Console,
    send_text: String,
    send_hex: bool,
    line_ending: LineEnding,
    auto_send: bool,
    auto_send_ms: u64,
    last_auto_send: Instant,
    status: Option<Status>,
    rate: Rate,
    modem: Option<(bool, bool)>,
    modem_at: Instant,
    theme: ThemeChoice,
    theme_applied: Option<ThemeChoice>,
    /// 发送框的回车行为。
    send_key: SendKey,
    /// 设置窗口是否展开。
    show_settings: bool,
    last_log_path: String,
    /// 最近一次成功保存到磁盘的配置。
    saved: Settings,
    dirty_at: Option<Instant>,
    /// 上次提交写盘的配置指纹（替代"每帧克隆整份配置再深比较"）。
    saved_key: Option<u64>,
    /// 发送历史的修改次数：历史只在 `push_history` 里变，用计数判脏最省。
    history_rev: u64,
    /// 后台端口枚举器：SetupAPI/注册表枚举不能占 UI 线程。
    scanner: PortScanner,
    /// 后台写盘器：`fs::write` 遇到杀软扫描能到上百毫秒。
    saver: SettingsSaver,
    /// 复用的行高 / 前缀和缓冲，避免每帧重新分配 40 KB。
    heights_buf: Vec<f32>,
    prefix_buf: Vec<f32>,
    /// "待发 N 字节"的缓存，避免每帧重新解析 HEX 输入。
    payload_cache: Option<PayloadCache>,
    /// 当前监视区布局键与最后变化时间，供 resize debounce 使用。
    measure_layout_key: Option<(u32, bool)>,
    layout_changed_at: Option<Instant>,
}

/// 待发字节数的缓存条目。
struct PayloadCache {
    key: u64,
    result: Result<usize, String>,
}

/// 输入文本 + 发送模式的指纹，用来判断"待发字节数要不要重算"。
fn payload_key(text: &str, hex: bool, ending: LineEnding) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    hex.hash(&mut h);
    ending.hash(&mut h);
    h.finish()
}

/// 判断本帧是否要执行监视区行高重排。
///
/// - 首次布局、切换 HEX/文本：立即重排，用户马上看到正确排版；
/// - 列宽变化（拖动窗口）：只记下变化时间并跳过，等宽度稳定
///   [`LAYOUT_SETTLE`] 后再重排，避免每跨一个 4 px 量化档就把
///   全部行高缓存作废、在 UI 线程里反复排版。
fn measure_due(
    seen: &mut Option<(u32, bool)>,
    changed_at: &mut Option<Instant>,
    key: (u32, bool),
    hex: bool,
    now: Instant,
) -> bool {
    match *seen {
        None => {
            *seen = Some(key);
            *changed_at = None;
            true
        }
        // HEX / 文本切换会改变文字内容，必须当场重排。
        Some((_, previous_hex)) if previous_hex != hex => {
            *seen = Some(key);
            *changed_at = None;
            true
        }
        Some(previous) if previous != key => {
            *seen = Some(key);
            *changed_at = Some(now);
            false
        }
        Some(_) => match *changed_at {
            Some(at) if now.saturating_duration_since(at) < LAYOUT_SETTLE => false,
            Some(_) => {
                *changed_at = None;
                true
            }
            None => true,
        },
    }
}

impl SerialApp {
    pub fn new(cc: &eframe::CreationContext<'_>, settings: Settings) -> Self {
        let mut console = Console::default();
        console.show_time = settings.show_time;
        console.hex_view = settings.hex_view;
        console.split_lines = settings.split_lines;
        console.auto_scroll = settings.auto_scroll;

        let mut app = Self {
            cfg: settings.cfg.clone(),
            ports: Vec::new(),
            ports_at: Instant::now() - PORTS_REFRESH,
            port_err: None,
            link: SerialLink::default(),
            opened_with: None,
            console,
            send_text: String::new(),
            send_hex: settings.send_hex,
            line_ending: settings.line_ending,
            auto_send: false,
            auto_send_ms: settings.auto_send_ms.max(10),
            last_auto_send: Instant::now(),
            status: None,
            rate: Rate::default(),
            modem: None,
            modem_at: Instant::now(),
            theme: settings.theme,
            theme_applied: None,
            send_key: settings.send_key,
            show_settings: false,
            last_log_path: String::new(),
            saved: settings,
            dirty_at: None,
            saved_key: None,
            history_rev: 0,
            scanner: PortScanner::new(),
            saver: SettingsSaver::new(),
            heights_buf: Vec::new(),
            prefix_buf: Vec::new(),
            payload_cache: None,
            measure_layout_key: None,
            layout_changed_at: None,
        };
        app.request_ports();
        app.apply_theme(&cc.egui_ctx);
        app
    }

    // ---------- 基础设施 ----------

    fn set_status(&mut self, kind: Kind, text: impl Into<String>) {
        self.status = Some(Status {
            text: text.into(),
            kind,
            at: Instant::now(),
        });
    }

    fn apply_theme(&mut self, ctx: &egui::Context) {
        if self.theme_applied == Some(self.theme) {
            return;
        }
        ctx.set_theme(self.theme.to_egui());
        self.theme_applied = Some(self.theme);
    }

    /// 请求一次后台枚举，立即返回。
    fn request_ports(&mut self) {
        if self.scanner.request() {
            self.ports_at = Instant::now();
        }
    }

    /// 收取后台枚举结果；到期再发起下一次。
    fn poll_ports(&mut self) {
        while let Some(result) = self.scanner.try_result() {
            match result {
                Ok(list) => {
                    self.ports = list;
                    self.port_err = None;
                    // 首次拿到列表时补一个默认端口，输入框不会一直空着
                    if self.cfg.path.is_empty()
                        && let Some(first) = self.ports.first()
                    {
                        self.cfg.path = first.name.clone();
                    }
                }
                Err(e) => self.port_err = Some(e),
            }
        }
        if self.ports_at.elapsed() >= PORTS_REFRESH {
            self.request_ports();
        }
    }

    /// 把读/写线程的事件搬进界面。
    fn drain_serial(&mut self) {
        let events = self.link.poll(1024);
        if events.is_empty() {
            return;
        }
        for ev in events {
            match ev {
                LinkEvent::Data(bytes) => self.console.push_rx(&bytes),
                LinkEvent::ReadError(e) => {
                    self.set_status(Kind::Error, format!("串口读取中断：{e}（已关闭）"));
                    self.link.close();
                    self.rate
                        .reset(self.console.rx_bytes, self.console.tx_bytes);
                    self.modem = None;
                }
                // 那行 TX 在入队时就显示了，成功不必再打扰用户
                LinkEvent::Sent { .. } => {}
                LinkEvent::SendFailed(e) => self.set_status(Kind::Error, e),
            }
        }
    }

    fn update_modem(&mut self) {
        if self.modem_at.elapsed() < MODEM_REFRESH {
            return;
        }
        self.modem_at = Instant::now();
        self.modem = self.link.modem_lines();
    }

    fn maybe_auto_send(&mut self) {
        if !self.auto_send || !self.link.is_open() {
            return;
        }
        if self.last_auto_send.elapsed() < Duration::from_millis(self.auto_send_ms.max(10)) {
            return;
        }
        self.last_auto_send = Instant::now();
        self.do_send();
    }

    // ---------- 动作 ----------

    fn toggle_open(&mut self, ctx: &egui::Context) {
        if self.link.is_open() {
            self.link.close();
            self.modem = None;
            self.opened_with = None;
            self.auto_send = false;
            self.set_status(Kind::Info, "串口已关闭");
            return;
        }
        let ctx = ctx.clone();
        let waker: Waker = Arc::new(move || ctx.request_repaint());
        match self.link.open(&self.cfg, waker) {
            Ok(()) => {
                self.console.clear();
                self.rate
                    .reset(self.console.rx_bytes, self.console.tx_bytes);
                self.last_auto_send = Instant::now();
                self.opened_with = Some(self.cfg.clone());
                self.set_status(Kind::Ok, format!("已打开 {}", self.cfg.summary()));
            }
            Err(e) => self.set_status(Kind::Error, e),
        }
    }

    fn build_payload(&self) -> Result<Vec<u8>, String> {
        let mut bytes = if self.send_hex {
            console::parse_hex(&self.send_text)?
        } else {
            self.send_text.clone().into_bytes()
        };
        bytes.extend_from_slice(self.line_ending.bytes());
        Ok(bytes)
    }

    /// 待发字节数（带缓存）：输入没变就不重新解析。
    ///
    /// 之前这里每帧调一次 `build_payload`，HEX 模式下等于每帧把整段输入
    /// parse 一遍，粘贴大段 HEX 时输入框会明显发涩。
    fn pending_len(&mut self) -> Result<usize, String> {
        let key = payload_key(&self.send_text, self.send_hex, self.line_ending);
        if let Some(cache) = &self.payload_cache
            && cache.key == key
        {
            return cache.result.clone();
        }
        let result = self.build_payload().map(|b| b.len());
        self.payload_cache = Some(PayloadCache {
            key,
            result: result.clone(),
        });
        result
    }

    fn do_send(&mut self) {
        if !self.link.is_open() {
            self.set_status(Kind::Warn, "串口未打开，无法发送");
            return;
        }
        let bytes = match self.build_payload() {
            Ok(b) => b,
            Err(e) => {
                self.set_status(Kind::Error, e);
                return;
            }
        };
        if bytes.is_empty() {
            self.set_status(Kind::Warn, "发送内容为空");
            return;
        }
        // 只入队，真正的 write_all 在写线程里跑：界面不会被发送阻塞。
        // 4 KB 经 USB CDC 要 40 ms，9600 波特发 100 字节要 103 ms，
        // 放在渲染线程上就是肉眼可见的卡顿。
        match self.link.send(&bytes) {
            Ok(()) => {
                self.console.push_tx(&bytes);
                self.saved.push_history(&self.send_text);
                self.history_rev += 1;
            }
            Err(e) => self.set_status(Kind::Error, e),
        }
    }

    fn clear_console(&mut self) {
        self.console.clear();
        self.link.clear_buffers();
    }

    fn console_text(&self) -> String {
        let mut out = String::new();
        for row in &self.console.rows {
            for (label, bytes) in [("RX", row.rx.as_deref()), ("TX", row.tx.as_deref())] {
                let Some(bytes) = bytes else { continue };
                if self.console.show_time {
                    out.push_str(&row.time);
                    out.push(' ');
                }
                out.push_str(label);
                out.push(' ');
                out.push_str(&self.console.render_body(bytes));
                out.push('\n');
            }
        }
        out
    }

    fn save_log(&mut self) {
        let dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .filter(|d| d.is_dir())
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let path = if self.last_log_path.is_empty() {
            dir.join(format!(
                "serial-log-{}.txt",
                chrono::Local::now().format("%Y%m%d-%H%M%S")
            ))
        } else {
            std::path::PathBuf::from(&self.last_log_path)
        };
        match std::fs::write(&path, self.console.export_log()) {
            Ok(()) => {
                let abs = std::fs::canonicalize(&path).unwrap_or(path);
                self.last_log_path = abs.display().to_string();
                let msg = format!("日志已保存：{}", self.last_log_path);
                self.set_status(Kind::Ok, msg);
            }
            Err(e) => self.set_status(Kind::Error, format!("保存日志失败：{e}")),
        }
    }

    // ---------- 界面 ----------

    fn top_bar(&mut self, ui: &mut Ui) {
        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                self.settings_row(ui);
            });
            ui.add_space(3.0);
            ui.horizontal_wrapped(|ui| {
                self.status_row(ui);
            });
            ui.add_space(4.0);
        });
    }

    fn settings_row(&mut self, ui: &mut Ui) {
        // ---- 端口 ----
        ui.label("串口");
        let ports = self.ports.clone();
        let current = self.cfg.path.clone();
        egui::ComboBox::from_id_salt("port_pick")
            .width(132.0)
            .selected_text(if current.is_empty() {
                "选择串口".to_owned()
            } else {
                current.clone()
            })
            .show_ui(ui, |ui| {
                if ports.is_empty() {
                    ui.weak("未发现串口");
                }
                for p in &ports {
                    let selected = p.name == current;
                    let resp = ui.selectable_label(selected, &p.name);
                    let resp = if p.detail.is_empty() {
                        resp
                    } else {
                        resp.on_hover_text(&p.detail)
                    };
                    if resp.clicked() {
                        self.cfg.path = p.name.clone();
                    }
                }
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("手动输入");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.cfg.path)
                            .desired_width(150.0)
                            .hint_text("COM3 / /dev/ttyUSB0"),
                    );
                });
            });
        // 端口不在枚举列表里（或列表为空）时，才额外显示手输框，避免同一个名字出现两次。
        let known = ports.iter().any(|p| p.name == current);
        if !known {
            ui.add(
                egui::TextEdit::singleline(&mut self.cfg.path)
                    .desired_width(140.0)
                    .hint_text("COM3 / /dev/ttyUSB0"),
            )
            .on_hover_text("可输入任意端口名，例如 COM12、/dev/ttyUSB0、/dev/tty.usbserial-1420");
        }
        if ui
            .button("刷新")
            .on_hover_text("重新枚举串口（每 2 秒自动刷新）")
            .clicked()
        {
            self.request_ports();
        }
        if let Some(err) = &self.port_err {
            // 直接用文字提示，不画警告符号字形
            ui.label(RichText::new("枚举失败").color(Kind::Error.color()).small())
                .on_hover_text(err.clone());
        }

        ui.separator();

        // ---- 参数 ----
        ui.label("波特率");
        egui::ComboBox::from_id_salt("baud")
            .width(86.0)
            .selected_text(self.cfg.baud.to_string())
            .show_ui(ui, |ui| {
                for &b in serial::BAUD_PRESETS {
                    ui.selectable_value(&mut self.cfg.baud, b, b.to_string());
                }
            });
        ui.add(
            egui::DragValue::new(&mut self.cfg.baud)
                .range(50..=12_000_000)
                .speed(100.0),
        )
        .on_hover_text("可直接输入非标准波特率");

        ui.label("数据位");
        egui::ComboBox::from_id_salt("data_bits")
            .width(52.0)
            .selected_text(self.cfg.data_bits.to_string())
            .show_ui(ui, |ui| {
                for bits in [5u8, 6, 7, 8] {
                    ui.selectable_value(&mut self.cfg.data_bits, bits, bits.to_string());
                }
            });

        ui.label("校验");
        egui::ComboBox::from_id_salt("parity")
            .width(64.0)
            .selected_text(self.cfg.parity.label())
            .show_ui(ui, |ui| {
                for p in ParityKind::ALL {
                    ui.selectable_value(&mut self.cfg.parity, p, p.label());
                }
            });

        ui.label("停止位");
        egui::ComboBox::from_id_salt("stop_bits")
            .width(52.0)
            .selected_text(self.cfg.stop_bits.to_string())
            .show_ui(ui, |ui| {
                for s in [1u8, 2] {
                    ui.selectable_value(&mut self.cfg.stop_bits, s, s.to_string());
                }
            });

        ui.label("流控");
        egui::ComboBox::from_id_salt("flow")
            .width(126.0)
            .selected_text(self.cfg.flow.label())
            .show_ui(ui, |ui| {
                for f in FlowKind::ALL {
                    ui.selectable_value(&mut self.cfg.flow, f, f.label());
                }
            });

        ui.separator();

        // ---- 开始 / 结束（图标自绘，见 power_button）----
        let open = self.link.is_open();
        if power_button(ui, open).clicked() {
            self.toggle_open(ui.ctx());
        }
    }

    fn status_row(&mut self, ui: &mut Ui) {
        let open = self.link.is_open();
        let (dot, text) = if open {
            (Color32::from_rgb(90, 200, 120), self.cfg.summary())
        } else {
            (Color32::from_gray(130), "未连接".to_owned())
        };
        // 状态圆点用 painter 画，避免依赖字体里的 ● 字形
        let dot_rect = ui
            .allocate_exact_size(
                egui::vec2(9.0, ui.spacing().interact_size.y),
                Sense::hover(),
            )
            .0;
        ui.painter().circle_filled(dot_rect.center(), 4.0, dot);
        ui.label(RichText::new(text).monospace());
        if open && self.opened_with.as_ref() != Some(&self.cfg) {
            ui.label(
                RichText::new("参数已改动，需重新打开生效")
                    .color(Kind::Warn.color())
                    .small(),
            );
        }
        if let Some(up) = self.link.uptime() {
            ui.separator();
            ui.label(format!("时长 {}", console::format_duration(up.as_secs())));
        }
        ui.separator();
        ui.label(format!(
            "RX {} ({})",
            console::human_bytes(self.console.rx_bytes),
            console::human_rate(self.rate.rx)
        ));
        ui.label(format!(
            "TX {} ({})",
            console::human_bytes(self.console.tx_bytes),
            console::human_rate(self.rate.tx)
        ));

        ui.separator();
        ui.add_enabled_ui(open, |ui| {
            let mut dtr = self.link.dtr;
            if ui
                .checkbox(&mut dtr, "DTR")
                .on_hover_text("数据终端就绪，很多开发板靠它触发复位")
                .changed()
                && let Err(e) = self.link.set_dtr(dtr)
            {
                self.set_status(Kind::Error, e);
            }
            let mut rts = self.link.rts;
            if ui
                .checkbox(&mut rts, "RTS")
                .on_hover_text("请求发送，硬件流控时为输出信号")
                .changed()
                && let Err(e) = self.link.set_rts(rts)
            {
                self.set_status(Kind::Error, e);
            }
        });
        match self.modem {
            Some((cts, dsr)) => {
                let mark = |v: bool| if v { "1" } else { "0" };
                ui.label(
                    RichText::new(format!("CTS {}  DSR {}", mark(cts), mark(dsr)))
                        .monospace()
                        .weak(),
                );
            }
            None if open => {
                ui.label(RichText::new("CTS -  DSR -").monospace().weak());
            }
            None => {}
        }

        if let Some(status) = &self.status
            && status.at.elapsed() < STATUS_TTL
        {
            ui.separator();
            ui.label(RichText::new(&status.text).color(status.kind.color()));
        }
    }

    fn send_area(&mut self, ui: &mut Ui) {
        egui::Panel::bottom("send_panel")
            .resizable(true)
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.add(
                    egui::TextEdit::multiline(&mut self.send_text)
                        .id(send_box_id())
                        .desired_rows(2)
                        .desired_width(f32::INFINITY)
                        .font(TextStyle::Monospace)
                        .hint_text(format!("输入要发送的内容…（{}）", self.send_key.hint())),
                );

                ui.horizontal_wrapped(|ui| {
                    let open = self.link.is_open();
                    let send = egui::Button::new(RichText::new("发送").strong())
                        .min_size(egui::vec2(70.0, 22.0));
                    if ui.add_enabled(open, send).clicked() {
                        self.do_send();
                    }

                    ui.checkbox(&mut self.send_hex, "HEX 发送");
                    ui.label("末尾");
                    egui::ComboBox::from_id_salt("line_ending")
                        .width(88.0)
                        .selected_text(self.line_ending.label())
                        .show_ui(ui, |ui| {
                            for le in LineEnding::ALL {
                                ui.selectable_value(&mut self.line_ending, le, le.label());
                            }
                        });

                    ui.separator();
                    ui.checkbox(&mut self.auto_send, "定时发送");
                    ui.add(
                        egui::DragValue::new(&mut self.auto_send_ms)
                            .range(10..=3_600_000)
                            .speed(10.0)
                            .suffix(" ms"),
                    )
                    .on_hover_text("按固定间隔重复发送上面的内容");

                    ui.separator();
                    // 直接借用历史列表，不再每帧克隆一整份 Vec<String>
                    egui::ComboBox::from_id_salt("history")
                        .width(150.0)
                        .selected_text(if self.saved.history.is_empty() {
                            "历史（空）"
                        } else {
                            "历史记录"
                        })
                        .show_ui(ui, |ui| {
                            for item in &self.saved.history {
                                if ui.selectable_label(false, item).clicked() {
                                    let picked = item.clone();
                                    self.send_text = picked;
                                }
                            }
                        });
                    if ui.button("清空输入").clicked() {
                        self.send_text.clear();
                    }
                    match self.pending_len() {
                        Ok(n) => {
                            ui.label(RichText::new(format!("待发 {n} 字节")).weak());
                        }
                        // 以前这里用 unwrap_or(0) 把 HEX 解析错误吞掉了
                        Err(e) => {
                            ui.label(
                                RichText::new("待发 —（HEX 有误）")
                                    .color(Kind::Warn.color())
                                    .weak(),
                            )
                            .on_hover_text(e);
                        }
                    }
                });
                ui.add_space(2.0);
            });
    }

    fn console_area(&mut self, ui: &mut Ui) {
        egui::CentralPanel::default_margins().show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("显示");
                ui.selectable_value(&mut self.console.hex_view, false, "文本");
                ui.selectable_value(&mut self.console.hex_view, true, "HEX");
                ui.separator();
                ui.checkbox(&mut self.console.show_time, "时间戳");
                ui.checkbox(&mut self.console.split_lines, "按行拆分")
                    .on_hover_text("按 \\n 把接收数据切成多行显示");
                ui.checkbox(&mut self.console.auto_scroll, "自动滚动");
                ui.separator();
                let pause = if self.console.paused {
                    "继续显示"
                } else {
                    "暂停显示"
                };
                if ui.button(pause).clicked() {
                    self.console.paused = !self.console.paused;
                }
                if ui.button("清空").on_hover_text("Ctrl+L").clicked() {
                    self.clear_console();
                }
                if ui.button("复制").clicked() {
                    let text = self.console_text();
                    ui.ctx().copy_text(text);
                    self.set_status(Kind::Ok, "已复制到剪贴板");
                }
                if ui.button("保存日志").clicked() {
                    self.save_log();
                }
                ui.separator();
                ui.label(RichText::new(format!("{} 行", self.console.rows.len())).weak());
                if self.console.has_partial() {
                    ui.label(RichText::new("（有未成行数据）").weak());
                }
                ui.separator();
                if ui
                    .button("设置")
                    .on_hover_text("主题、发送按键等偏好")
                    .clicked()
                {
                    self.show_settings = true;
                }
            });
            ui.separator();
            self.console_list(ui);
        });
    }

    fn console_list(&mut self, ui: &mut Ui) {
        // 表头与数据行用同一套列宽计算，左右两列才能严格对齐。
        let layout = ConsoleLayout::new(ui, self.console.show_time);

        // 折行交给 egui，行高用它的真实排版结果量出来：
        // "算出来的高度"就是"画出来的高度"，变高虚拟滚动不会行压行。
        {
            let hex = self.console.hex_view;
            let wrap_w = layout.cell_w;
            let should_measure = measure_due(
                &mut self.measure_layout_key,
                &mut self.layout_changed_at,
                (wrap_w.to_bits(), hex),
                hex,
                Instant::now(),
            );
            // 拖动中只跳过重排，保留已有行高缓存；后头的绘制照常进行。
            if should_measure {
                let painter = ui.painter().clone();
                let font = layout.font.clone();
                let (rx_color, tx_color) = column_colors(ui.visuals());
                // 测量必须用"绘制时的同一个颜色和同一套排版参数"，否则字体缓存里
                // 同一段文字会存两份 galley（内存翻倍、且每次都要重新排版）。
                self.console
                    .ensure_heights(wrap_w, hex, MEASURE_BUDGET, |text, dir| {
                        let color = match dir {
                            Dir::Rx => rx_color,
                            Dir::Tx => tx_color,
                        };
                        painter
                            .layout(text.to_owned(), font.clone(), color, wrap_w)
                            .size()
                            .y
                    });
            }
        }

        self.console_header(ui, &layout);
        ui.separator();

        if self.console.rows.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new(if self.link.is_open() {
                        "等待数据…"
                    } else {
                        "打开串口后，这里显示收发内容"
                    })
                    .weak(),
                );
            });
            return;
        }

        let console = &self.console;
        let n = console.rows.len();

        // 每行高度不同，先算前缀和，滚动时用它定位可见区间。
        // 缓冲复用，避免每帧重新分配（5000 行时是 40 KB/帧）。
        let mut heights = std::mem::take(&mut self.heights_buf);
        let mut prefix = std::mem::take(&mut self.prefix_buf);
        heights.clear();
        prefix.clear();
        prefix.push(0.0f32);
        for row in &console.rows {
            let h = layout.row_height(row.height);
            heights.push(h);
            let last = *prefix.last().unwrap();
            prefix.push(last + h);
        }
        let total_h = *prefix.last().unwrap();

        let stick = console.auto_scroll;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .stick_to_bottom(stick)
            .show_viewport(ui, |ui, viewport| {
                ui.set_height(total_h);
                let content = ui.max_rect();
                let top = content.top();

                // 二分找到第一个可见行；多画一行避免半行滚动时上方露白
                let first = prefix
                    .partition_point(|&y| y < viewport.min.y)
                    .saturating_sub(1)
                    .min(n - 1);

                // 每行都用绝对矩形定位，不依赖父级光标的推进量，
                // 避免累计误差把下面几行叠在一起。
                for idx in first..n {
                    if prefix[idx] >= viewport.max.y + layout.line_h {
                        break;
                    }
                    let row_rect = egui::Rect::from_min_size(
                        Pos2::new(content.left(), top + prefix[idx]),
                        egui::vec2(content.width(), heights[idx]),
                    );
                    ui.scope_builder(
                        egui::UiBuilder::new()
                            .max_rect(row_rect)
                            .layout(egui::Layout::top_down(egui::Align::LEFT)),
                        |ui| {
                            console_row(ui, console, &console.rows[idx], &layout, heights[idx]);
                        },
                    );
                }
            });

        // 缓冲还回去，下一帧继续复用
        self.heights_buf = heights;
        self.prefix_buf = prefix;
    }

    /// 双列表头：时间 | 接收 | 发送。
    fn console_header(&self, ui: &mut Ui, layout: &ConsoleLayout) {
        let (rx_color, tx_color) = column_colors(ui.visuals());
        // 表头字号与正文一致，只靠颜色和粗细区分
        let header_h = ui.text_style_height(&TextStyle::Body) + 4.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = layout.gap;
            if self.console.show_time {
                header_cell(ui, layout.time_w, header_h, RichText::new("时间").weak());
            }
            header_cell(
                ui,
                layout.cell_w,
                header_h,
                RichText::new("接收 RX").strong().color(rx_color),
            );
            header_cell(
                ui,
                layout.cell_w,
                header_h,
                RichText::new("发送 TX").strong().color(tx_color),
            );
        });
    }

    fn handle_shortcuts(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let box_id = send_box_id();

        // 回车相关：先把按键事件吃掉，TextEdit 就看不到它，
        // 这样"发送"不会顺带插入换行，"换行"也不用事后撤销。
        let (send_by_enter, newline_by_enter) = match self.send_key {
            SendKey::Enter => (
                ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)),
                ui.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::Enter)),
            ),
            SendKey::CtrlEnter => (
                ui.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::Enter)),
                false,
            ),
        };

        if newline_by_enter {
            insert_at_cursor(&ctx, box_id, &mut self.send_text, '\n');
        }

        let clear = ui.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::L));
        let open = ui.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::O));
        let pause = ui.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::P));

        if send_by_enter {
            self.do_send();
        }
        if open {
            self.toggle_open(&ctx);
        }
        if clear {
            self.clear_console();
        }
        if pause {
            self.console.paused = !self.console.paused;
        }
    }

    /// 设置窗口：主题、发送按键等偏好都放这里，工具栏只留一个入口。
    fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }
        let mut open = self.show_settings;
        egui::Window::new("设置")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_min_width(360.0);

                ui.label(RichText::new("主题").strong());
                for choice in ThemeChoice::ALL {
                    ui.radio_value(&mut self.theme, choice, choice.label());
                }

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);

                ui.label(RichText::new("发送框回车行为").strong());
                for mode in SendKey::ALL {
                    ui.radio_value(&mut self.send_key, mode, mode.label());
                }
                ui.label(
                    RichText::new("单行指令用 Enter 发送更顺手；要写多行文本就选另一项。")
                        .small()
                        .weak(),
                );

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(6.0);
                ui.label(RichText::new("其它快捷键").strong());
                ui.label(RichText::new("Ctrl+O 打开 / 关闭串口").small().weak());
                ui.label(RichText::new("Ctrl+L 清空监视区").small().weak());
                ui.label(RichText::new("Ctrl+P 暂停 / 继续显示").small().weak());
            });
        self.show_settings = open;
    }

    /// 当前配置的指纹，用来判断"是否真的变了"。
    ///
    /// 以前这里每帧克隆整份配置（含 30 条历史字符串）再深比较，
    /// 只为得到一个 bool；现在只算一个 u64。
    fn persist_key(&self, ctx: &egui::Context) -> u64 {
        use std::hash::{Hash, Hasher};

        let size = ctx.content_rect().size();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.cfg.hash(&mut h);
        self.send_hex.hash(&mut h);
        self.line_ending.hash(&mut h);
        self.auto_send_ms.hash(&mut h);
        self.console.show_time.hash(&mut h);
        self.console.hex_view.hash(&mut h);
        self.console.split_lines.hash(&mut h);
        self.console.auto_scroll.hash(&mut h);
        self.theme.hash(&mut h);
        self.send_key.hash(&mut h);
        self.history_rev.hash(&mut h);
        size.x.to_bits().hash(&mut h);
        size.y.to_bits().hash(&mut h);
        h.finish()
    }

    fn persist(&mut self, ctx: &egui::Context) {
        // 写盘结果回收：失败要重试，否则用户的设置会静默丢掉
        while let Some(result) = self.saver.try_result() {
            if let Err(e) = result {
                self.set_status(Kind::Error, format!("保存配置失败：{e}"));
                self.saved_key = None;
                self.dirty_at = Some(Instant::now());
            }
        }

        let key = self.persist_key(ctx);
        if self.saved_key == Some(key) {
            self.dirty_at = None;
            return;
        }
        let since = *self.dirty_at.get_or_insert_with(Instant::now);
        if since.elapsed() < SAVE_DEBOUNCE {
            return;
        }

        let size = ctx.content_rect().size();
        let snap = Settings {
            cfg: self.cfg.clone(),
            send_hex: self.send_hex,
            line_ending: self.line_ending,
            auto_send_ms: self.auto_send_ms,
            show_time: self.console.show_time,
            hex_view: self.console.hex_view,
            split_lines: self.console.split_lines,
            auto_scroll: self.console.auto_scroll,
            theme: self.theme,
            send_key: self.send_key,
            history: self.saved.history.clone(),
            window_size: Some([size.x, size.y]),
        };
        // 交给后台线程写，UI 立刻继续
        self.saver.request(snap);
        self.saved_key = Some(key);
        self.dirty_at = None;
    }
}

impl eframe::App for SerialApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        // 界面已经真的跑起来了：之后再 panic 才值得弹窗
        crate::mark_ui_alive();

        let ctx = ui.ctx().clone();

        self.poll_ports();
        self.drain_serial();
        self.rate
            .update(self.console.rx_bytes, self.console.tx_bytes);
        self.update_modem();
        self.maybe_auto_send();
        self.apply_theme(&ctx);
        self.handle_shortcuts(ui);

        self.top_bar(ui);
        self.send_area(ui);
        self.console_area(ui);
        self.settings_window(&ctx);

        self.persist(&ctx);
        // 保证计时类界面（时长、速率、定时发送）持续推进。
        // 空闲时降到 2 Hz：串口没开、也没有正在淡出的提示，没必要每秒画 10 次。
        let idle = !self.link.is_open() && self.status.is_none();
        ctx.request_repaint_after(if idle {
            Duration::from_millis(500)
        } else {
            Duration::from_millis(100)
        });
    }
}

/// 自绘的开始 / 结束按钮。
///
/// 图标全部由 [`egui::Painter`] 现画，不依赖字体里的 ▶ / ■ 等现成字形，
/// 因此不会随字体或系统 emoji 字体变化，缩放时也是矢量清晰度：
/// - 未连接：实心三角形（播放形状），点击开始
/// - 已连接：实心圆角方块（停止形状），点击结束
fn power_button(ui: &mut Ui, running: bool) -> Response {
    let label = if running { "结束" } else { "开始" };
    let hint = if running {
        "关闭串口"
    } else {
        "打开串口"
    };

    let font = TextStyle::Body.resolve(ui.style());
    // 先量文本宽度，再据此分配按钮尺寸，保证自绘内容与响应区完全一致。
    let text_width = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), Color32::WHITE)
        .size()
        .x;

    let icon = 11.0;
    let gap = 6.0;
    let pad_x = 10.0;
    let height = 24.0;
    let response = ui.allocate_response(
        egui::vec2(pad_x * 2.0 + icon + gap + text_width, height),
        Sense::click(),
    );
    let rect = response.rect;

    let accent = if running {
        Color32::from_rgb(232, 112, 102)
    } else {
        Color32::from_rgb(96, 196, 128)
    };
    let active = response.hovered() || response.is_pointer_button_down_on();
    let base = if active {
        ui.visuals().widgets.hovered.bg_fill
    } else {
        ui.visuals().widgets.inactive.bg_fill
    };
    let fill = base.lerp_to_gamma(accent, if active { 0.35 } else { 0.18 });
    let outline = base.lerp_to_gamma(accent, if active { 1.0 } else { 0.65 });

    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(4), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(4),
        Stroke::new(1.0, outline),
        StrokeKind::Inside,
    );

    // ---- 图标 ----
    let icon_rect = egui::Rect::from_center_size(
        Pos2::new(rect.left() + pad_x + icon * 0.5, rect.center().y),
        egui::vec2(icon, icon),
    );
    let ink = if active {
        accent
    } else {
        accent.lerp_to_gamma(ui.visuals().strong_text_color(), 0.15)
    };
    if running {
        // 停止：圆角方块。面积比三角形大，缩小比例取小一些才显得等重。
        painter.rect_filled(icon_rect.shrink(icon * 0.08), CornerRadius::same(2), ink);
    } else {
        // 开始：右向三角形，略微右移让视觉重心居中
        let r = icon_rect
            .shrink(icon * 0.06)
            .translate(egui::vec2(icon * 0.05, 0.0));
        painter.add(Shape::convex_polygon(
            vec![
                Pos2::new(r.left(), r.top()),
                Pos2::new(r.right(), r.center().y),
                Pos2::new(r.left(), r.bottom()),
            ],
            ink,
            Stroke::NONE,
        ));
    }

    // ---- 文字 ----
    painter.text(
        Pos2::new(icon_rect.right() + gap, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font,
        ink,
    );

    // 自绘控件手动补上无障碍信息，屏幕阅读器仍能读到按钮名。
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label));
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(hint)
}

/// 发送框的固定 id，快捷键与光标操作都要用到它。
fn send_box_id() -> egui::Id {
    // Id::new 已在 0.37 标记弃用，这里要的是一个全局唯一的固定 id
    egui::Id::unique("send_text_box")
}

/// 在发送框的光标处插入一个字符，并把光标后移一位。
///
/// 没有焦点 / 没有光标信息时退化为追加到末尾，保证按键总是有效果。
fn insert_at_cursor(ctx: &egui::Context, id: egui::Id, text: &mut String, ch: char) {
    let state = egui::text_edit::TextEditState::load(ctx, id);
    let char_count = text.chars().count();
    let at = state
        .as_ref()
        .and_then(|s| s.cursor.char_range())
        .map(|range| range.primary.index.0.min(char_count))
        .unwrap_or(char_count);

    let byte = text
        .char_indices()
        .nth(at)
        .map(|(b, _)| b)
        .unwrap_or(text.len());
    text.insert(byte, ch);

    if let Some(mut state) = state {
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(
                egui::text::CCursor::new(at + 1),
            )));
        state.store(ctx, id);
    }
}

/// 监视区列间距。
const CELL_GAP: f32 = 10.0;
/// 给浮动滚动条和亚像素误差留的余量，避免列宽溢出触发横向滚动。
const WIDTH_MARGIN: f32 = 6.0;
/// 单元格上下留白。
const ROW_PAD: f32 = 2.0;
/// 列宽量化步长：拖动窗口时不会每移动一个像素就把全部行高作废重排。
const COLUMN_STEP: f32 = 4.0;

/// 双列监视区的列宽与基准行高。
///
/// 表头和数据行都从同一个实例取值，保证上下严格对齐；两列等宽，
/// 时间列独立在最左边，成为接收与发送共享的那条时间轴。
struct ConsoleLayout {
    time_w: f32,
    cell_w: f32,
    /// 单行文字高度，用于估算可见行范围
    line_h: f32,
    gap: f32,
    /// 正文（等宽）字体，测量与绘制共用，保证两边排版完全一致
    font: FontId,
}

impl ConsoleLayout {
    fn new(ui: &Ui, show_time: bool) -> Self {
        let gap = CELL_GAP;
        let mono = TextStyle::Monospace.resolve(ui.style());

        // 单行高度直接用样式给的值，和 egui 排版用的一致
        let line_h = ui.text_style_height(&TextStyle::Monospace);

        let avail = ui.available_width() - WIDTH_MARGIN;
        // 时间列宽度按实际字宽量出来，换字体 / 改 DPI / 改字号都不会截断
        let time_w = if show_time {
            let sample = ui
                .painter()
                .layout_no_wrap("00:00:00.000".to_owned(), mono.clone(), Color32::WHITE)
                .size()
                .x;
            sample + 12.0
        } else {
            0.0
        };

        // 两列等分剩余宽度；窗口太窄时给个下限，宁可挤一点也别把列压没。
        // 宽度量化到 4px 的整数倍：拖动窗口改变宽度时，只有跨过整档才需要
        // 重新测量行高，否则 5000 行 × 每像素一次重排会把界面拖死。
        let cell_w = ((avail - time_w - gap * 2.0) / 2.0).max(60.0);
        let cell_w = (cell_w / COLUMN_STEP).floor() * COLUMN_STEP;

        Self {
            time_w,
            cell_w,
            line_h,
            gap,
            font: mono,
        }
    }

    /// 加上下留白后的整行高度。
    fn row_height(&self, content_h: f32) -> f32 {
        content_h.max(self.line_h) + ROW_PAD
    }
}

/// 表头格子：在固定尺寸的格子里左对齐放一个文本控件。
///
/// 关键点：
/// - 先 `allocate_exact_size` 占住整格，列宽才稳，不会被内容挤压；
/// - 用 `new_child` 在这个矩形内绘制，它不会像 `scope_builder` 那样
///   结束时把父级光标收回到内容宽度（`advance_cursor_after_rect(child.min_rect())`）；
/// - 不能换回 `add_sized` / `put`：那两者会把控件在格子里居中，
///   表头和数据行都会歪。
fn header_cell(ui: &mut Ui, width: f32, height: f32, text: RichText) -> Response {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), Sense::hover());
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::TOP)),
    );
    child.add(egui::Label::new(text).halign(egui::Align::LEFT).wrap())
}

/// 数据格子：按列宽折行、超出行框的部分裁掉。
///
/// 直接用 `painter.layout` 出 galley 再 `painter.galley` 画，而不是交给 `Label`：
/// 这样"测量"和"绘制"是**同一次排版**，行高必然一致（`Label` 会自己再建一份
/// LayoutJob，同一个文本在字体缓存里就成了两份 galley）；
/// 另外 `with_clip_rect` 保证内容绝不越过本行下边界，重测期间也不会压到下一行。
fn paint_cell(ui: &mut Ui, width: f32, height: f32, text: String, color: Color32, font: &FontId) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), Sense::hover());
    if text.is_empty() {
        return;
    }
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    let galley = painter.layout(text, font.clone(), color, width);
    painter.galley(rect.min, galley, color);
}

/// 接收 / 发送两列的主色，兼作表头颜色。
fn column_colors(visuals: &egui::Visuals) -> (Color32, Color32) {
    if visuals.dark_mode {
        (
            Color32::from_rgb(150, 210, 255),
            Color32::from_rgb(140, 230, 160),
        )
    } else {
        (
            Color32::from_rgb(0, 100, 170),
            Color32::from_rgb(0, 130, 60),
        )
    }
}

/// 渲染一行：时间 + 接收单元格 + 发送单元格，中间画一条分隔线。
fn console_row(ui: &mut Ui, console: &Console, row: &Row, layout: &ConsoleLayout, height: f32) {
    let (rx_color, tx_color) = column_colors(ui.visuals());
    let time_color = ui.visuals().weak_text_color();

    let response = ui
        .horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = layout.gap;
            if console.show_time {
                paint_cell(
                    ui,
                    layout.time_w,
                    height,
                    row.time.clone(),
                    time_color,
                    &layout.font,
                );
            }
            console_cell(
                ui,
                console,
                row.rx.as_deref(),
                layout.cell_w,
                height,
                rx_color,
                &layout.font,
            );
            console_cell(
                ui,
                console,
                row.tx.as_deref(),
                layout.cell_w,
                height,
                tx_color,
                &layout.font,
            );
        })
        .response;

    // 两列之间画一条淡竖线，空单元格时也能一眼看出左右归属
    if console.show_time {
        let x =
            response.rect.left() + layout.time_w + layout.gap + layout.cell_w + layout.gap * 0.5;
        let line = Stroke::new(1.0, ui.visuals().weak_text_color().gamma_multiply(0.25));
        ui.painter().line_segment(
            [
                Pos2::new(x, response.rect.top() + 1.0),
                Pos2::new(x, response.rect.bottom() - 1.0),
            ],
            line,
        );
    }
}

/// 画一个单元格：按列宽折行，放不下就自动换行，而不是截断。
fn console_cell(
    ui: &mut Ui,
    console: &Console,
    bytes: Option<&[u8]>,
    width: f32,
    height: f32,
    color: Color32,
    font: &FontId,
) {
    let text = match bytes {
        Some(bytes) => console.render_body(bytes),
        None => String::new(),
    };
    paint_cell(ui, width, height, text, color, font);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 主题映射必须真的改变 egui 的当前视觉，否则“亮色”只是下拉框上的文字。
    #[test]
    fn theme_choice_switches_visuals() {
        let ctx = egui::Context::default();
        for (choice, expect_dark) in [
            (ThemeChoice::Light, false),
            (ThemeChoice::Dark, true),
            (ThemeChoice::Light, false),
        ] {
            ctx.set_theme(choice.to_egui());
            let mut dark = None;
            let mut out = ctx.run_ui(Default::default(), |ui| {
                dark = Some(ui.visuals().dark_mode);
            });
            out.textures_delta.clear();
            assert_eq!(dark, Some(expect_dark), "{:?} 未生效", choice);
        }
    }

    /// 拖动窗口：宽度连续变化时不应每帧重排，稳定后才补一次。
    #[test]
    fn resize_is_debounced_until_width_settles() {
        let mut seen = None;
        let mut changed_at = None;
        let t0 = Instant::now();

        // 首次布局立即测。
        assert!(measure_due(
            &mut seen,
            &mut changed_at,
            (640, false),
            false,
            t0
        ));

        // 拖动：宽度一变就跳过，并记下时间，不重排。
        assert!(!measure_due(
            &mut seen,
            &mut changed_at,
            (636, false),
            false,
            t0 + Duration::from_millis(10)
        ));
        assert!(!measure_due(
            &mut seen,
            &mut changed_at,
            (632, false),
            false,
            t0 + Duration::from_millis(30)
        ));
        assert!(!measure_due(
            &mut seen,
            &mut changed_at,
            (628, false),
            false,
            t0 + Duration::from_millis(60)
        ));

        // 宽度稳定但还没到等待时间：仍然不测。
        assert!(!measure_due(
            &mut seen,
            &mut changed_at,
            (628, false),
            false,
            t0 + Duration::from_millis(150)
        ));

        // 稳定超过 LAYOUT_SETTLE：补一次，随后回归正常。
        let settled = t0 + Duration::from_millis(70) + LAYOUT_SETTLE;
        assert!(measure_due(
            &mut seen,
            &mut changed_at,
            (628, false),
            false,
            settled
        ));
        assert!(measure_due(
            &mut seen,
            &mut changed_at,
            (628, false),
            false,
            settled + Duration::from_millis(16)
        ));
    }

    /// 切 HEX / 文本要当场重排，不能等 debounce。
    #[test]
    fn hex_toggle_measures_immediately() {
        let mut seen = None;
        let mut changed_at = None;
        let t0 = Instant::now();
        assert!(measure_due(
            &mut seen,
            &mut changed_at,
            (640, false),
            false,
            t0
        ));
        assert!(measure_due(
            &mut seen,
            &mut changed_at,
            (640, true),
            true,
            t0 + Duration::from_millis(5)
        ));
    }

    /// 拖动窗口 120 帧的对比基线（手动运行）：
    /// cargo test --release app::tests::perf_resize_remeasure -- --ignored --nocapture
    #[test]
    #[ignore = "manual performance baseline"]
    fn perf_resize_remeasure() {
        use std::hint::black_box;

        const ROWS: usize = 5000;
        const FRAMES: u32 = 120;
        let payloads: Vec<Vec<u8>> = (0..ROWS)
            .map(|i| format!("T={i:04} RH={:02}% 这是第 {i} 行数据", i % 100).into_bytes())
            .collect();
        let build = || {
            let mut c = Console::default();
            for bytes in &payloads {
                c.push_tx_at(bytes, "t");
            }
            c
        };
        // 假装拖动：每 2 帧宽度变 4px，与 ConsoleLayout 的量化档一致。
        let width_at = |frame: u32| 640.0 - (frame / 2) as f32 * 4.0;

        let ctx = egui::Context::default();
        let font = egui::FontId::monospace(13.0);
        // 用真实 galley 排版作为测量函数：宽度一变，缓存全未命中。
        let run_ui = |c: &mut Console, debounced: bool| {
            let mut seen = None;
            let mut changed_at = None;
            let t0 = Instant::now();
            let mut total = Duration::ZERO;
            let mut out = ctx.run_ui(Default::default(), |ui| {
                let painter = ui.painter().clone();
                let started = Instant::now();
                for frame in 0..FRAMES {
                    let width = width_at(frame);
                    let due = if debounced {
                        let now = t0 + Duration::from_millis(16 * frame as u64);
                        measure_due(
                            &mut seen,
                            &mut changed_at,
                            (width.to_bits(), false),
                            false,
                            now,
                        )
                    } else {
                        true
                    };
                    if due {
                        c.ensure_heights(width, false, MEASURE_BUDGET, |text, _| {
                            painter
                                .layout(text.to_owned(), font.clone(), egui::Color32::WHITE, width)
                                .size()
                                .y
                        });
                    }
                    black_box(c.rows.len());
                }
                total = started.elapsed();
            });
            out.textures_delta.clear();
            total
        };

        // 预热字体缓存（宽度预热到拖动起点）。
        {
            let mut warm = build();
            let mut out = ctx.run_ui(Default::default(), |ui| {
                let painter = ui.painter().clone();
                warm.ensure_heights(640.0, false, MEASURE_BUDGET, |text, _| {
                    painter
                        .layout(text.to_owned(), font.clone(), egui::Color32::WHITE, 640.0)
                        .size()
                        .y
                });
            });
            out.textures_delta.clear();
        }

        let mut c = build();
        let old = run_ui(&mut c, false);
        eprintln!("PERF resize old 120 frames: {old:?}");

        let mut c = build();
        let new = run_ui(&mut c, true);
        eprintln!("PERF resize new 120 frames: {new:?}");
    }

    /// 真实 egui 排版成本：拖动时旧逻辑每帧最多补测 256 行。
    /// cargo test --release app::tests::perf_real_layout_cost -- --ignored --nocapture
    #[test]
    #[ignore = "manual performance baseline"]
    fn perf_real_layout_cost() {
        use std::hint::black_box;

        let ctx = egui::Context::default();
        let font = egui::FontId::monospace(13.0);
        let rows: Vec<String> = (0..MEASURE_BUDGET)
            .map(|i| {
                format!(
                    "T={:02}.{}C RH={:02}% 这是第 {i} 行",
                    i % 40,
                    i % 10,
                    30 + i % 60
                )
            })
            .collect();

        let layout_all = |ctx: &egui::Context, rows: &[String], width: f32| {
            let mut elapsed = std::time::Duration::ZERO;
            let mut out = ctx.run_ui(Default::default(), |ui| {
                let painter = ui.painter().clone();
                let started = Instant::now();
                for text in rows {
                    let galley =
                        painter.layout(text.clone(), font.clone(), egui::Color32::WHITE, width);
                    black_box(galley.size().y);
                }
                elapsed = started.elapsed();
            });
            out.textures_delta.clear();
            elapsed
        };

        // 预热：先在一个宽度上建好字形缓存。
        let _ = layout_all(&ctx, &rows, 300.0);
        // 宽度变了 = 每行 galley 缓存全部未命中，正是拖动窗口时发生的事。
        let elapsed = layout_all(&ctx, &rows, 304.0);
        eprintln!(
            "PERF cold layout {} rows: {:?} ({:.1} us/row)",
            MEASURE_BUDGET,
            elapsed,
            elapsed.as_secs_f64() * 1_000_000.0 / MEASURE_BUDGET as f64
        );
    }
}
