//! egui 界面层。

use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, Pos2, Response, RichText, Sense, Shape, Stroke,
    StrokeKind, TextStyle, Ui,
};

use crate::console::{self, Console, Dir, Entry, LineEnding};
use crate::serial::{self, FlowKind, ParityKind, PortConfig, PortDesc, RxEvent, SerialLink, Waker};
use crate::settings::{Settings, ThemeChoice};

/// 端口列表自动刷新周期。
const PORTS_REFRESH: Duration = Duration::from_secs(2);
/// 配置写盘的防抖时间。
const SAVE_DEBOUNCE: Duration = Duration::from_secs(1);
/// 状态提示保留时长。
const STATUS_TTL: Duration = Duration::from_secs(8);
/// 调制解调器信号采样周期。
const MODEM_REFRESH: Duration = Duration::from_millis(300);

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
    last_log_path: String,
    /// 最近一次成功保存到磁盘的配置。
    saved: Settings,
    dirty_at: Option<Instant>,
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
            last_log_path: String::new(),
            saved: settings,
            dirty_at: None,
        };
        app.refresh_ports();
        if app.cfg.path.is_empty()
            && let Some(first) = app.ports.first()
        {
            app.cfg.path = first.name.clone();
        }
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

    fn refresh_ports(&mut self) {
        match serial::list_ports() {
            Ok(list) => {
                self.ports = list;
                self.port_err = None;
            }
            Err(e) => self.port_err = Some(e),
        }
        self.ports_at = Instant::now();
    }

    /// 把读线程的数据搬进显示区。
    fn drain_serial(&mut self) {
        let events = self.link.poll(1024);
        if events.is_empty() {
            return;
        }
        for ev in events {
            match ev {
                RxEvent::Data(bytes) => self.console.push_rx(&bytes),
                RxEvent::Error(e) => {
                    self.set_status(Kind::Error, format!("串口读取中断：{e}（已关闭）"));
                    self.link.close();
                    self.rate
                        .reset(self.console.rx_bytes, self.console.tx_bytes);
                    self.modem = None;
                }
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
        match self.link.write(&bytes) {
            Ok(()) => {
                self.console.push_tx(&bytes);
                let text = self.send_text.clone();
                self.saved.push_history(&text);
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
        for e in &self.console.entries {
            if self.console.show_time {
                out.push_str(&e.time);
                out.push(' ');
            }
            out.push_str(e.dir.label());
            out.push(' ');
            out.push_str(&self.console.render_body(e));
            out.push('\n');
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
            self.refresh_ports();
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
                        .desired_rows(2)
                        .desired_width(f32::INFINITY)
                        .font(TextStyle::Monospace)
                        .hint_text("输入要发送的内容…（Ctrl+Enter 发送）"),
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
                    let history = self.saved.history.clone();
                    egui::ComboBox::from_id_salt("history")
                        .width(150.0)
                        .selected_text(if history.is_empty() {
                            "历史（空）"
                        } else {
                            "历史记录"
                        })
                        .show_ui(ui, |ui| {
                            for item in &history {
                                if ui.selectable_label(false, item).clicked() {
                                    self.send_text = item.clone();
                                }
                            }
                        });
                    if ui.button("清空输入").clicked() {
                        self.send_text.clear();
                    }
                    ui.label(
                        RichText::new(format!(
                            "待发 {} 字节",
                            self.build_payload().map(|b| b.len()).unwrap_or(0)
                        ))
                        .weak(),
                    );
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
                ui.label(RichText::new(format!("{} 行", self.console.entries.len())).weak());
                if self.console.has_partial() {
                    ui.label(RichText::new("（有未成行数据）").weak());
                }
                ui.separator();
                egui::ComboBox::from_id_salt("theme")
                    .width(84.0)
                    .selected_text(self.theme.label())
                    .show_ui(ui, |ui| {
                        for t in ThemeChoice::ALL {
                            ui.selectable_value(&mut self.theme, t, t.label());
                        }
                    });
            });
            ui.separator();
            self.console_list(ui);
        });
    }

    fn console_list(&mut self, ui: &mut Ui) {
        if self.console.entries.is_empty() {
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

        let row_h = ui.text_style_height(&TextStyle::Monospace) + 2.0;
        let total = self.console.entries.len();
        let stick = self.console.auto_scroll;
        let console = &self.console;

        egui::ScrollArea::both()
            .auto_shrink([false, false])
            .stick_to_bottom(stick)
            .show_rows(ui, row_h, total, |ui, range| {
                for idx in range {
                    if let Some(entry) = console.entries.get(idx) {
                        console_row(ui, console, entry);
                    }
                }
            });
    }

    fn handle_shortcuts(&mut self, ui: &mut Ui) {
        let send = ui.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::Enter));
        let clear = ui.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::L));
        let open = ui.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::O));
        let pause = ui.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::P));

        if open {
            let ctx = ui.ctx().clone();
            self.toggle_open(&ctx);
        }
        if clear {
            self.clear_console();
        }
        if pause {
            self.console.paused = !self.console.paused;
        }
        if send {
            self.do_send();
        }
    }

    fn persist(&mut self, ctx: &egui::Context) {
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
            history: self.saved.history.clone(),
            window_size: Some([size.x, size.y]),
        };

        if snap == self.saved {
            self.dirty_at = None;
            return;
        }
        let since = *self.dirty_at.get_or_insert_with(Instant::now);
        if since.elapsed() < SAVE_DEBOUNCE {
            return;
        }
        match snap.save() {
            Ok(()) => {
                self.saved = snap;
                self.dirty_at = None;
            }
            Err(e) => {
                self.set_status(Kind::Error, e);
                self.dirty_at = Some(Instant::now());
            }
        }
    }
}

impl eframe::App for SerialApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        if self.ports_at.elapsed() >= PORTS_REFRESH {
            self.refresh_ports();
        }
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

        self.persist(&ctx);
        // 保证计时类界面（时长、速率、定时发送）持续推进。
        ctx.request_repaint_after(Duration::from_millis(100));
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

/// 单行 console 渲染：时间 | 方向 | 内容，固定行高，超宽时横向滚动。
fn console_row(ui: &mut Ui, console: &Console, entry: &Entry) {
    let font = TextStyle::Monospace.resolve(ui.style());
    let dark = ui.visuals().dark_mode;

    let (dir_color, body_color) = match entry.dir {
        Dir::Rx => (
            if dark {
                Color32::from_rgb(150, 210, 255)
            } else {
                Color32::from_rgb(0, 100, 170)
            },
            ui.visuals().text_color(),
        ),
        Dir::Tx => (
            if dark {
                Color32::from_rgb(140, 230, 160)
            } else {
                Color32::from_rgb(0, 130, 60)
            },
            if dark {
                Color32::from_rgb(215, 255, 225)
            } else {
                Color32::from_rgb(0, 80, 40)
            },
        ),
    };

    let mut job = egui::text::LayoutJob::default();
    if console.show_time {
        job.append(
            &format!("{} ", entry.time),
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color: ui.visuals().weak_text_color(),
                ..Default::default()
            },
        );
    }
    job.append(
        &format!("{} ", entry.dir.label()),
        0.0,
        egui::TextFormat {
            font_id: font.clone(),
            color: dir_color,
            ..Default::default()
        },
    );
    job.append(
        &console.render_body(entry),
        0.0,
        egui::TextFormat {
            font_id: font,
            color: body_color,
            ..Default::default()
        },
    );

    // extend：不换行，配合 ScrollArea::both 横向滚动。
    ui.add(egui::Label::new(job).extend());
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
}
