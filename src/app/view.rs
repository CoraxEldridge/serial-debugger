use super::*;
use gpui_component::menu::{ContextMenuExt, PopupMenuItem};
pub(super) struct Monitor(pub WeakEntity<Desk>);
impl Render for Monitor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let owner = self.0.upgrade().unwrap();
        owner.read(cx).stream(owner.clone())
    }
}
#[derive(Default)]
pub(super) struct Formats {
    entries: std::collections::HashMap<(u64, bool), SharedString>,
    bytes: usize,
}
impl Formats {
    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
    fn text(&mut self, event: &console::Row, hex: bool) -> SharedString {
        let key = (event.seq, hex);
        if let Some(t) = self.entries.get(&key) {
            return t.clone();
        }
        let bytes = event.rx.as_ref().or(event.tx.as_ref()).unwrap();
        let mut text = if hex {
            console::format_hex(bytes)
        } else {
            console::format_text(bytes)
        };
        if event.truncated {
            text.insert_str(0, "[已截断] ")
        }
        let text: SharedString = text.into();
        const LIMIT: usize = 2 * 1024 * 1024;
        if self.bytes + text.len() > LIMIT || self.entries.len() >= 1024 {
            self.clear()
        }
        if text.len() <= LIMIT {
            self.bytes += text.len();
            self.entries.insert(key, text.clone());
        }
        text
    }
}
fn menu_item(title: &'static str, cmd: Cmd, owner: WeakEntity<Desk>) -> PopupMenuItem {
    PopupMenuItem::new(title).on_click(move |_, w, cx| {
        let _ = owner.update(cx, |this, cx| this.action(cmd.clone(), w, cx));
    })
}

use Cmd::*;
fn row() -> Div {
    div().flex().items_center()
}
fn col() -> Div {
    div().flex().flex_col()
}
/// Windows uses native caption hit testing, not start_window_move.
/// Keep the hitbox confined to the spacer so adjacent buttons retain their clicks.
fn title_drag_area() -> Div {
    let area = div().flex_1().h_full();
    #[cfg(windows)]
    {
        area.window_control_area(WindowControlArea::Drag)
    }
    #[cfg(not(windows))]
    {
        area.on_mouse_down(MouseButton::Left, |_, w, _| w.start_window_move())
    }
}

fn icon(name: I) -> impl IntoElement {
    gpui_component::Icon::default()
        .path(name.path())
        .size(px(17.))
}
fn muted(text: impl Into<SharedString>) -> Div {
    div().text_size(px(12.)).opacity(0.66).child(text.into())
}
fn button(cx: &Context<Desk>, id: impl Into<SharedString>, cmd: Cmd) -> Stateful<Div> {
    row()
        .id(id.into())
        .flex_none()
        .h(px(31.))
        .px_2()
        .gap_2()
        .rounded(px(8.))
        .cursor_pointer()
        .hover(|v| v.bg(rgba(0x88888828)))
        .active(|v| v.bg(rgba(0x88888844)))
        .on_click(cx.listener(move |this, _, w, cx| this.action(cmd.clone(), w, cx)))
}
fn label(cx: &Context<Desk>, text: impl Into<SharedString>, cmd: Cmd) -> Stateful<Div> {
    let text = text.into();
    button(cx, text.clone(), cmd).child(text)
}
fn ctl(cx: &Context<Desk>, name: I, cmd: Cmd) -> Stateful<Div> {
    button(cx, name.path(), cmd).child(icon(name))
}
fn chip(
    cx: &Context<Desk>,
    text: impl Into<SharedString>,
    cmd: Cmd,
    active: bool,
) -> Stateful<Div> {
    label(cx, text, cmd)
        .when(active, |d| d.bg(rgba(0x88888824)))
        .text_size(px(13.))
}
impl Desk {
    fn bg(&self) -> Rgba {
        rgb(if self.dark { 0x202020 } else { 0xffffff })
    }
    fn ink(&self) -> Rgba {
        rgb(if self.dark { 0xf1f1f1 } else { 0x202020 })
    }
    fn task_group(&self, cx: &Context<Self>) -> impl IntoElement {
        let path = self.ws.projects[self.ws.project()].cfg.path.clone();
        let folded = self.ws.tasks_folded;
        let mut group = col().flex_none().max_h(relative(0.35)).child(
            row()
                .flex_none()
                .child(
                    button(cx, "fold-tasks", FoldTasks)
                        .flex_1()
                        .child(icon(I::Timer))
                        .child("定时任务")
                        .child(icon(if folded {
                            I::ChevronRight
                        } else {
                            I::ChevronDown
                        })),
                )
                .child(ctl(cx, I::Plus, NewTask(path))),
        );
        if !folded && !self.ws.tasks.is_empty() {
            let mut items = col().id("tasks").min_h_0().overflow_y_scroll().gap_1();
            for task in &self.ws.tasks {
                let id = task.id;
                let on = self.running(id);
                let owner = cx.weak_entity();
                items = items.child(
                    row()
                        .flex_none()
                        .id(format!("task-{id}"))
                        .rounded(px(8.))
                        .hover(|d| d.bg(rgba(0x88888820)))
                        .child(
                            button(cx, format!("edit-{id}"), EditTask(id, false))
                                .flex_1()
                                .min_w_0()
                                .h(px(47.))
                                .child(
                                    col()
                                        .min_w_0()
                                        .child(div().truncate().child(task.name.clone()))
                                        .child(
                                            muted(format!("{} · {} ms", task.path, task.interval))
                                                .truncate(),
                                        ),
                                ),
                        )
                        .child(
                            button(cx, format!("run-{id}"), ToggleTask(id, !on))
                                .child(icon(if on { I::Pause } else { I::Play }))
                                .when(on, |d| d.text_color(rgb(0x20aa70))),
                        )
                        .context_menu(move |m, _, _| {
                            m.item(menu_item("编辑", EditTask(id, false), owner.clone()))
                                .item(menu_item("复制任务", EditTask(id, true), owner.clone()))
                                .item(menu_item("删除任务…", RemoveTask(id), owner.clone()))
                        }),
                );
            }
            group = group.child(items);
        }
        group
    }
    fn sidebar(&self, cx: &Context<Self>) -> impl IntoElement {
        let alpha = if self.ws.material == 2 {
            255
        } else {
            self.ws.opacity as u32 * 255 / 100
        };
        let current = &self.ws.projects[self.ws.project()].cfg.path;
        let mut tree = col()
            .id("ports")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .gap_1();
        let mut paths = Vec::<&str>::new();
        for (path, detail) in self
            .ports
            .iter()
            .map(|p| (p.name.as_str(), Some(p.detail.as_str())))
            .chain(self.ws.projects.iter().map(|p| (p.cfg.path.as_str(), None)))
        {
            if path.is_empty()
                || paths
                    .iter()
                    .any(|seen| crate::workspace::same_port(path, seen))
            {
                continue;
            }
            paths.push(path);
            let active = crate::workspace::same_port(path, current);
            let record = self.ws.port_record(path);
            let open = record.is_some_and(|s| s.live.link.is_open());
            let unread = record.map_or(0, |s| s.live.unread);
            let description = if record.is_some_and(|s| s.live.busy) {
                "正在连接…"
            } else if open {
                "已连接"
            } else {
                match detail {
                    None => "未检测到 · 已保存",
                    Some("" | "类型未知") => "串行端口",
                    Some(d) => d,
                }
            };
            let description = description.to_owned();
            let owner = cx.weak_entity();
            let target = path.to_string();
            tree = tree.child(
                button(cx, format!("port-{path}"), Choose(path.to_owned()))
                    .w_full()
                    .h(px(57.))
                    .px_3()
                    .when(active, |d| d.bg(rgba(0x88888832)))
                    .child(icon(I::Cable))
                    .child(
                        col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(path.to_owned()),
                            )
                            .child(muted(description.clone()).truncate()),
                    )
                    .when(
                        self.ws
                            .tasks
                            .iter()
                            .any(|t| same_port(&t.path, path) && self.running(t.id)),
                        |d| d.child(icon(I::Timer)),
                    )
                    .when(unread > 0, |d| d.child(muted(unread.to_string())))
                    .when(open, |d| {
                        d.child(div().size(px(7.)).rounded_full().bg(rgb(0x24ad78)))
                    })
                    .tooltip(move |w, cx| {
                        gpui_component::tooltip::Tooltip::new(description.clone()).build(w, cx)
                    })
                    .context_menu(move |menu, _, _| {
                        menu.item(menu_item(
                            if open { "断开串口" } else { "连接串口" },
                            PortConnect(target.clone(), !open),
                            owner.clone(),
                        ))
                        .item(menu_item(
                            "串口参数",
                            PortConfigMenu(target.clone()),
                            owner.clone(),
                        ))
                        .item(menu_item(
                            "新建定时任务",
                            NewTask(target.clone()),
                            owner.clone(),
                        ))
                    }),
            );
        }
        if paths.is_empty() {
            tree = tree.child(muted("未发现串口，请连接设备或手动输入。").p_3())
        }
        col()
            .w(px(self.ws.width))
            .flex_none()
            .h_full()
            .bg(rgba(
                (if self.dark { 0x13131300 } else { 0xf4f4f500 }) | alpha,
            ))
            .px(px(11.))
            .pb_3()
            .child(
                row()
                    .h(px(54.))
                    .child(ctl(cx, I::PanelLeft, Sidebar))
                    .child(title_drag_area()),
            )
            .child(self.task_group(cx))
            .child(
                button(cx, "manual", Menu(Panel::Manual))
                    .h(px(38.))
                    .child(icon(I::Plus))
                    .child("手动输入串口"),
            )
            .child(
                row()
                    .flex_none()
                    .mt_2()
                    .justify_between()
                    .px_2()
                    .mb_2()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("选择串口"))
                    .child(
                        button(cx, "refresh", Refresh)
                            .child(icon(I::RefreshCw))
                            .child("刷新"),
                    ),
            )
            .child(tree)
            .child(
                button(cx, "prefs", Menu(Panel::Settings))
                    .h(px(38.))
                    .child(icon(I::Settings))
                    .child("设置"),
            )
    }
    fn columns(&self, stamp: Option<String>, rx: Div, tx: Div) -> Div {
        row()
            .w_full()
            .px_5()
            .when_some(stamp, |d, t| {
                d.child(
                    div()
                        .w(px(118.))
                        .flex_none()
                        .text_size(px(13.))
                        .opacity(0.62)
                        .child(t),
                )
            })
            .child(rx.flex_1().min_w_0().pr_3().text_color(rgb(if self.dark {
                0x9fd5ff
            } else {
                0x0066ab
            })))
            .child(
                tx.flex_1()
                    .min_w_0()
                    .pl_3()
                    .border_l_1()
                    .border_color(rgba(0x88888844))
                    .text_color(rgb(if self.dark { 0x91e4ae } else { 0x067539 })),
            )
    }
    fn stream(&self, entity: Entity<Self>) -> AnyElement {
        let s = &self.ws.sessions[self.ws.index()];
        if self.table.len() == 0 {
            return col()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(muted(if s.live.cold.is_some() {
                    "正在加载历史…"
                } else if s.live.link.is_open() {
                    "等待接收数据…"
                } else {
                    "选择串口并连接后，在这里查看收发数据"
                }))
                .into_any_element();
        }
        list(self.list.clone(), move |idx, _, cx| {
            let this = entity.read(cx);
            let s = &this.ws.sessions[this.ws.index()];
            let rows = s.live.frozen.as_ref().unwrap_or(&s.live.console.rows);
            let Some((a, b)) = this.table.get(rows, idx) else {
                return div().into_any_element();
            };
            let cell = |rx: bool| {
                let Some(event) = std::iter::once(a).chain(b).find(|e| e.rx.is_some() == rx) else {
                    return div();
                };
                let text = this.formats.borrow_mut().text(event, s.options.hex_view);
                div()
                    .cursor_text()
                    .child(gpui_base::SelectableText::new(
                        SharedString::from(format!("serial-{}-{}", s.id, event.seq)),
                        text.clone(),
                    ))
                    .on_mouse_down(MouseButton::Right, move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()))
                    })
            };
            this.columns(
                s.options.show_time.then(|| a.time.to_string()),
                cell(true),
                cell(false),
            )
            .items_stretch()
            .font_family(if cfg!(windows) {
                "Consolas"
            } else {
                "monospace"
            })
            .text_size(px(14.))
            .line_height(px(21.))
            .min_h(px(23.))
            .hover(|d| d.bg(rgba(0x88888812)))
            .into_any_element()
        })
        .size_full()
        .min_h_0()
        .into_any_element()
    }
    fn composer(&self, cx: &Context<Self>) -> impl IntoElement {
        let s = &self.ws.sessions[self.ws.index()];
        let o = &s.options;
        let payload = &self.preview;
        let enabled = s.live.link.is_open() && payload.is_ok();
        let hint = match payload {
            Ok(_) if self.preview_due.is_some() => "校验中…".into(),
            Ok(v) => format!("{v} B"),
            Err(e) if !s.draft.is_empty() => e.clone(),
            _ => String::new(),
        };
        let mut send = row()
            .id("send")
            .size(px(34.))
            .justify_center()
            .rounded_full()
            .bg(self.ink())
            .text_color(self.bg())
            .child(
                svg()
                    .path(I::ArrowUp.path())
                    .size(px(19.))
                    .text_color(self.bg()),
            );
        if enabled {
            send = send
                .cursor_pointer()
                .on_click(cx.listener(|this, _, w, cx| this.action(Send, w, cx)))
        } else {
            send = send.opacity(0.28)
        }
        col()
            .flex_none()
            .mx_5()
            .mt_2()
            .p_3()
            .rounded(px(21.))
            .border_1()
            .border_color(rgba(0x88888855))
            .shadow_sm()
            .bg(rgb(if self.dark { 0x2b2b2b } else { 0xffffff }))
            .child(
                Textarea::new(&self.editor)
                    .appearance(false)
                    .bordered(false),
            )
            .child(
                row()
                    .gap_1()
                    .mt_2()
                    .child(ctl(cx, I::Clock, Menu(Panel::History)))
                    .child(chip(
                        cx,
                        if o.send_hex {
                            "HEX 发送"
                        } else {
                            "文本发送"
                        },
                        Encoding,
                        o.send_hex,
                    ))
                    .child(chip(
                        cx,
                        format!("末尾 {}", o.line_ending.label()),
                        Ending,
                        false,
                    ))
                    .child(
                        button(cx, "timer", Timer)
                            .child(icon(I::Timer))
                            .child("定时"),
                    )
                    .child(div().flex_1().truncate().child(muted(hint)))
                    .child(send),
            )
    }
    fn dialog(&self, mode: Panel, w: &Window, cx: &Context<Self>) -> impl IntoElement {
        let target = if matches!(mode, Panel::Config | Panel::Forget) {
            self.config_target
        } else {
            None
        };
        let s = target
            .and_then(|id| self.ws.sessions.iter().find(|s| s.id == id))
            .unwrap_or(&self.ws.sessions[self.ws.index()]);
        let project = self.ws.projects.iter().find(|p| p.id == s.project).unwrap();
        let title = match mode {
            Panel::Manual => "手动输入串口",
            Panel::Config => "串口参数",
            Panel::Settings => "设置",
            Panel::Records => "历史记录",
            Panel::Timer => {
                if self.edit_task.id == 0 {
                    "新建定时任务"
                } else {
                    "编辑定时任务"
                }
            }
            Panel::RemoveTask => "删除定时任务？",
            Panel::History => "发送历史",
            Panel::Clear => "清空当前收发记录？",
            Panel::Forget => "移除已保存的串口？",
        };
        let mut content = col()
            .id("dialog-content")
            .overflow_y_scroll()
            .min_h_0()
            .gap_3();
        let line = |name: &'static str| {
            row()
                .flex_none()
                .gap_2()
                .child(div().w(px(94.)).flex_none().child(name))
        };
        let field = |name, n: usize| {
            let state = &self.fields[n];
            let focused = state.read(cx).focus_handle(cx).is_focused(w);
            let theme = gpui_component::Theme::global(cx);
            let border = if focused { theme.ring } else { theme.input };
            // The scroll container clips the outside focus ring. Tint the existing border instead.
            let input = Input::new(state).focus_bordered(false).border_color(border);
            line(name).child(div().flex_1().child(input))
        };
        let choices = |name: &'static str, items: Vec<(String, Cmd, bool)>| {
            let mut group = row().flex_wrap().gap_1().flex_1();
            for (i, (text, cmd, selected)) in items.into_iter().enumerate() {
                group = group.child(
                    button(cx, format!("{name}-{i}"), cmd)
                        .text_size(px(13.))
                        .rounded(px(7.))
                        .px_3()
                        .when(selected, |d| d.bg(self.ink()).text_color(self.bg()))
                        .when(!selected, |d| d.bg(rgba(0x88888818)))
                        .child(text),
                );
            }
            line(name).child(group)
        };
        let heading = |text: &'static str| {
            div()
                .flex_none()
                .pt_2()
                .border_t_1()
                .border_color(rgba(0x88888839))
                .font_weight(FontWeight::SEMIBOLD)
                .child(text)
        };
        match mode {
            Panel::Config => {
                let c = &self.config;
                content = content
                    .child(line("当前串口").child(c.path.clone()))
                    .child(field("波特率", 2));
                let baud = self.fields[2].read(cx).value().trim().parse::<u32>().ok();
                content = content
                    .child(choices(
                        "常用速率",
                        serial::BAUD_PRESETS
                            .iter()
                            .enumerate()
                            .map(|(n, b)| (b.to_string(), Baud(n), Some(*b) == baud))
                            .collect(),
                    ))
                    .child(choices(
                        "数据位",
                        [5u8, 6, 7, 8]
                            .map(|v| (v.to_string(), Bits(v), c.data_bits == v))
                            .to_vec(),
                    ))
                    .child(choices(
                        "校验位",
                        ParityKind::ALL
                            .map(|v| (v.label().into(), Parity(v), c.parity == v))
                            .to_vec(),
                    ))
                    .child(choices(
                        "停止位",
                        [1u8, 2]
                            .map(|v| (v.to_string(), Stop(v), c.stop_bits == v))
                            .to_vec(),
                    ))
                    .child(choices(
                        "流控",
                        FlowKind::ALL
                            .map(|v| (v.label().into(), Flow(v), c.flow == v))
                            .to_vec(),
                    ));
                if target.is_some() && s.live.link.is_open() {
                    content = content
                        .child(muted("保存的参数在下次连接时生效。"))
                        .child(heading("信号线 · 立即生效"))
                        .child(
                            row()
                                .gap_3()
                                .child(chip(
                                    cx,
                                    if s.live.link.dtr {
                                        "DTR 开"
                                    } else {
                                        "DTR 关"
                                    },
                                    Dtr,
                                    s.live.link.dtr,
                                ))
                                .child(chip(
                                    cx,
                                    if s.live.link.rts {
                                        "RTS 开"
                                    } else {
                                        "RTS 关"
                                    },
                                    Rts,
                                    s.live.link.rts,
                                ))
                                .child(muted(
                                    s.live.modem.map_or("CTS —   DSR —".into(), |(a, b)| {
                                        format!("CTS {}   DSR {}", a as u8, b as u8)
                                    }),
                                )),
                        );
                } else if target.is_some() {
                    content = content.child(row().child(
                        label(cx, "移除此串口记录…", Menu(Panel::Forget)).text_color(rgb(0xe06560)),
                    ));
                }
            }
            Panel::Settings => {
                content = content
                    .child(heading("外观"))
                    .child(choices(
                        "主题",
                        ThemeChoice::ALL
                            .map(|v| (v.label().into(), Theme(v), self.ws.defaults.theme == v))
                            .to_vec(),
                    ))
                    .child(choices(
                        "侧栏背景",
                        ["毛玻璃", "云母", "纯色"]
                            .iter()
                            .enumerate()
                            .filter(|(n, _)| *n != 1 || cfg!(windows))
                            .map(|(n, t)| {
                                (
                                    t.to_string(),
                                    Material(n as u8),
                                    self.ws.material == n as u8,
                                )
                            })
                            .collect(),
                    ));
                if self.ws.material != 2 {
                    content = content.child(choices(
                        "不透明度",
                        [56, 66, 76, 86, 96]
                            .map(|v| (format!("{v}%"), Opacity(v), v == self.ws.opacity))
                            .to_vec(),
                    ));
                }
                content = content
                    .child(heading("发送与快捷键"))
                    .child(choices(
                        "发送键",
                        crate::settings::SendKey::ALL
                            .map(|v| (v.label().into(), SendKey(v), v == self.ws.defaults.send_key))
                            .to_vec(),
                    ))
                    .child(choices("发送后",vec![("清空输入框".into(),KeepInput(false),!self.ws.keep_input),("保留输入内容".into(),KeepInput(true),self.ws.keep_input)]))
                    .child(muted(
                        "Ctrl+O  连接或断开      Ctrl+P  暂停或继续      Ctrl+L  清空记录",
                    ))
                    .child(muted(
                        "设置即时保存，适用于所有串口。串口参数在主窗口单独设置。",
                    ))
                    .child(
                        row().justify_end().child(
                            label(cx, "完成", Dismiss)
                                .bg(self.ink())
                                .text_color(self.bg())
                                .px_4(),
                        ),
                    );
            }
            Panel::Manual => {
                content = content.child(field("端口名称", 1)).child(muted(
                    "例如 COM12 或 /dev/ttyUSB0。选中后点击连接即可打开。",
                ))
            }
            Panel::Records => {
                for item in self.ws.for_port(&project.cfg.path) {
                    let title = format!("{}  ·  {} 条", item.title, item.live.cold.unwrap_or(item.live.console.rows.len()));
                    content = content.child(
                        button(cx, format!("record-{}", item.id), Select(item.id))
                            .child(title)
                            .when(item.id == s.id, |d| d.child(muted("当前")))
                            .when(item.live.link.is_open(), |d| d.child(muted("已连接"))),
                    );
                }
            }
            Panel::Forget => {
                content = content.child(format!(
                    "将删除 {} 的这组参数、草稿及历史记录。移除该端口的最后一组记录时也会删除关联定时任务。此操作无法撤销。",
                    project.cfg.path
                ))
            }
            Panel::History => {
                if s.options.history.is_empty() {
                    content = content.child(muted("暂无发送历史"))
                }
                for (n, t) in s.options.history.iter().enumerate() {
                    content = content.child(
                        button(cx, format!("history-{n}"), History(n))
                            .child(div().truncate().child(t.clone())),
                    )
                }
            }
            Panel::RemoveTask=>{content=content.child(format!("将停止并删除「{}」。",self.ws.tasks.iter().find(|t|t.id==self.edit_task.id).map(|t|t.name.as_str()).unwrap_or("")))}
            Panel::Timer => {
                let task=&self.edit_task;
                content=content.child(field("任务名称",0)).child(field("目标串口",3))
                    .child(field("间隔 (ms)",4))
                    .child(choices("发送格式",vec![("文本".into(),TaskHex(false),!task.hex),("HEX".into(),TaskHex(true),task.hex)]))
                    .child(choices("末尾字符",LineEnding::ALL.map(|e|(e.label().into(),TaskEnding(e),e==task.ending)).to_vec()))
                    .child(row().justify_between().child("发送内容").child(label(cx,"从发送框复制",TaskCopy)))
                    .child(Textarea::new(&self.task_body));
            }
            _ => content = content.child("记录将从本机删除，此操作无法撤销。"),
        }
        let confirm = !matches!(mode, Panel::Settings | Panel::History | Panel::Records);
        div()
            .absolute()
            .inset_0()
            .id("modal")
            .occlude()
            .bg(rgba(0x00000055))
            .flex()
            .items_center()
            .justify_center()
            .child(
                col()
                    .w(px(560.))
                    .max_h(relative(0.92))
                    .p_5()
                    .rounded(px(18.))
                    .bg(self.bg())
                    .shadow_lg()
                    .gap_3()
                    .child(
                        row()
                            .justify_between()
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(17.))
                                    .child(title),
                            )
                            .child(ctl(cx, I::X, Dismiss)),
                    )
                    .child(content)
                    .when(!self.notice.is_empty(), |d| {
                        d.child(muted(self.notice.clone()))
                    })
                    .when(confirm, |d| {
                        d.child(
                            row()
                                .justify_end()
                                .gap_2()
                                .child(label(cx, "取消", Dismiss))
                                .when(
                                    mode == Panel::Timer && !self.running(self.edit_task.id),
                                    |d| d.child(label(cx, "保存并启动", SaveStart)),
                                )
                                .child(
                                    label(
                                        cx,
                                        match mode {
                                            Panel::Timer => "保存",
                                            Panel::RemoveTask => "删除",
                                            Panel::Config => "保存参数",
                                            Panel::Manual => "选择",
                                            Panel::Forget => "移除",
                                            Panel::Clear => "清空",
                                            _ => "确定",
                                        },
                                        Apply,
                                    )
                                    .rounded_full()
                                    .px_4()
                                    .bg(self.ink())
                                    .text_color(self.bg()),
                                ),
                        )
                    }),
            )
    }
}
impl Render for Desk {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::mark_ui_alive();
        if self.ws.defaults.theme == ThemeChoice::System
            && self.dark
                != matches!(
                    w.appearance(),
                    WindowAppearance::Dark | WindowAppearance::VibrantDark
                )
        {
            self.theme(w, cx);
        }

        let size = w.viewport_size();
        let narrow = size.width < px(1050.);
        if narrow != self.narrow {
            self.ws.sidebar = !narrow;
            self.narrow = narrow
        }
        let dims = [f32::from(size.width), f32::from(size.height)];
        if self.ws.defaults.window_size != Some(dims) {
            self.ws.defaults.window_size = Some(dims);
            self.dirty = true
        }
        let s = &self.ws.sessions[self.ws.index()];
        let p = &self.ws.projects[self.ws.project()];
        let rt = &s.live;
        let o = &s.options;
        let c = &rt.console;
        let open = rt.link.is_open();
        let cfg = rt.opened.as_ref().unwrap_or(&p.cfg);
        let mut head = row()
            .h(px(54.))
            .flex_none()
            .pl_3()
            .gap_1()
            .when(!self.ws.sidebar, |d| {
                d.child(ctl(cx, I::PanelLeft, Sidebar))
            })
            .child(
                button(
                    cx,
                    "port-config",
                    Menu(if cfg.path.is_empty() {
                        Panel::Manual
                    } else {
                        Panel::Config
                    }),
                )
                .max_w(relative(0.4))
                .min_w_0()
                .child(div().truncate().font_weight(FontWeight::SEMIBOLD).child(
                    if cfg.path.is_empty() {
                        "选择串口".into()
                    } else {
                        cfg.summary()
                    },
                ))
                .child(icon(I::ChevronDown)),
            )
            .when(self.ws.for_port(&p.cfg.path).count() > 1, |d| {
                d.child(label(cx, "历史记录", Menu(Panel::Records)))
            })
            .child(title_drag_area())
            .when(!self.ws.sidebar, |d| {
                d.child(ctl(cx, I::Settings, Menu(Panel::Settings)))
            })
            .child(
                button(
                    cx,
                    "params",
                    Menu(if cfg.path.is_empty() {
                        Panel::Manual
                    } else {
                        Panel::Config
                    }),
                )
                .child(icon(I::SlidersHorizontal))
                .child("串口参数"),
            )
            .child(
                button(cx, "connect", Connect)
                    .rounded_full()
                    .px_3()
                    .mr_2()
                    .bg(self.ink())
                    .text_color(self.bg())
                    .child(icon(I::Plug))
                    .child(if rt.busy {
                        "连接中…"
                    } else if open {
                        "断开"
                    } else {
                        "连接"
                    }),
            );
        if cfg!(windows) {
            head = head
                .child(ctl(cx, I::Minus, Min))
                .child(ctl(cx, I::Square, Max))
                .child(ctl(cx, I::X, Close).mr_2())
        }
        let controls = row()
            .px_5()
            .flex_wrap()
            .gap_1()
            .child(chip(cx, if o.hex_view { "HEX" } else { "文本" }, Hex, true))
            .child(chip(cx, "时间戳", Time, o.show_time))
            .child(chip(cx, "按行拆分", Split, o.split_lines))
            .child(chip(cx, "自动滚动", Follow, o.auto_scroll))
            .child(div().flex_1())
            .child(if rt.frozen.is_some() {
                label(cx, format!("继续 · {}", rt.unread), Pause)
            } else {
                ctl(cx, I::Pause, Pause)
            })
            .child(ctl(cx, I::Copy, Copy))
            .child(ctl(cx, I::Download, Export))
            .child(ctl(cx, I::Trash, Menu(Panel::Clear)));
        let status = if !self.notice.is_empty() {
            self.notice.clone()
        } else if !rt.status.is_empty() {
            rt.status.clone()
        } else if *cfg != p.cfg {
            "参数已修改，重新连接生效".into()
        } else if c.has_partial() {
            "等待换行".into()
        } else {
            self.ws.defaults.send_key.hint().into()
        };
        let foot = row()
            .px_6()
            .h(px(37.))
            .flex_none()
            .gap_3()
            .child(div().size(px(7.)).rounded_full().bg(rgb(if open {
                0x23ae78
            } else {
                0x929292
            })))
            .child(
                muted(if cfg.path.is_empty() {
                    "未选择串口".into()
                } else {
                    cfg.summary()
                })
                .max_w(relative(0.3))
                .truncate(),
            )
            .child(muted(format!(
                "RX {} · {}    TX {} · {}",
                console::human_bytes(c.rx_bytes),
                console::human_rate(rt.rates.0),
                console::human_bytes(c.tx_bytes),
                console::human_rate(rt.rates.1)
            )))
            .child(
                muted(status.clone())
                    .flex_1()
                    .truncate()
                    .id("status")
                    .tooltip(move |w, cx| {
                        gpui_component::tooltip::Tooltip::new(status.clone()).build(w, cx)
                    }),
            )
            .when_some(rt.link.uptime(), |d, t| {
                d.child(muted(console::format_duration(t.as_secs())))
            });
        let main = col()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(self.bg())
            .child(head)
            .child(controls)
            .child(
                self.columns(
                    o.show_time.then(|| "时间".into()),
                    div().child("接收  RX"),
                    div().child("发送  TX"),
                )
                .flex_none()
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .mt_2()
                .py_2()
                .border_b_1()
                .border_color(rgba(0x88888840)),
            )
            .child(
                self.monitor
                    .clone()
                    .cached(StyleRefinement::default().flex_1().w_full().min_h_0()),
            )
            .when(
                !self.list.is_following_tail() && self.table.len() > 0,
                |d| {
                    d.child(
                        row().justify_center().child(
                            button(cx, "bottom", Latest)
                                .child(icon(I::ArrowDown))
                                .child("回到最新"),
                        ),
                    )
                },
            )
            .child(self.composer(cx))
            .child(foot);
        row()
            .id("desk")
            .track_focus(&self.focus)
            .size_full()
            .relative()
            .text_size(px(14.))
            .text_color(self.ink())
            .capture_key_down(cx.listener(|this, e: &KeyDownEvent, w, cx| {
                let key = &e.keystroke;
                // Keep leading and trailing spaces in protocol fields.
                if this.panel.is_none()
                    && key.key == "c"
                    && (key.modifiers.control || key.modifiers.platform)
                    && !this.editor.focus_handle(cx).is_focused(w)
                {
                    let selected = gpui_base::TextSelection::selected_text(w, cx);
                    if !selected.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(selected));
                        cx.stop_propagation();
                        return;
                    }
                }
                let cmd = if this.panel.is_some() {
                    (key.key == "escape").then_some(Dismiss)
                } else if key.modifiers.control {
                    match key.key.as_str() {
                        "o" => Some(Connect),
                        "p" => Some(Pause),
                        "l" => Some(Menu(Panel::Clear)),
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(cmd) = cmd {
                    cx.stop_propagation();
                    this.action(cmd.clone(), w, cx)
                }
            }))
            .when(self.ws.sidebar, |d| d.child(self.sidebar(cx)))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if this.resizing && event.pressed_button == Some(MouseButton::Left) {
                    this.ws.width = f32::from(event.position.x).clamp(206., 340.);
                    this.dirty = true;
                    cx.notify()
                } else {
                    this.resizing = false;
                }
            }))
            .child(main)
            .when(self.ws.sidebar, |d| {
                d.child(
                    div()
                        .absolute()
                        .left(px(self.ws.width - 3.))
                        .w(px(6.))
                        .h_full()
                        .cursor_col_resize()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, _| this.resizing = true),
                        ),
                )
            })
            .when_some(self.panel, |d, mode| d.child(self.dialog(mode, w, cx)))
    }
}
