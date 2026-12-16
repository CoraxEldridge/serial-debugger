use super::*;
impl Desk {
    pub(super) fn running(&self, id: u64) -> bool {
        self.ws.sessions.iter().any(|s| s.live.link.running(id))
    }
    pub(super) fn toggle_task(&self, id: u64, on: bool) -> Result<(), String> {
        let task = self
            .ws
            .tasks
            .iter()
            .find(|t| t.id == id)
            .ok_or("任务已删除")?;
        let link = &self
            .ws
            .port_record(&task.path)
            .ok_or("请先连接目标串口")?
            .live
            .link;
        if on && !link.is_open() {
            return Err(format!("请先连接 {}", task.path));
        }
        link.schedule(
            id,
            if on {
                Some((task.data()?, task.interval))
            } else {
                None
            },
        )
    }
    pub(super) fn task_dialog(&mut self, mut task: TimerTask, w: &mut Window, cx: &mut App) {
        self.set_field(0, task.name.clone(), w, cx);
        self.set_field(3, task.path.clone(), w, cx);
        self.set_field(4, task.interval.to_string(), w, cx);
        self.task_body.update(cx, |e, cx| {
            e.set_value(std::mem::take(&mut task.text), w, cx)
        });
        self.edit_task = task;
        self.panel = Some(Panel::Timer);
        self.fields[0].update(cx, |f, cx| f.focus(w, cx));
    }
    pub(super) fn save_task(
        &mut self,
        start: bool,
        w: &mut Window,
        cx: &mut App,
    ) -> Result<(), String> {
        let field = |n: usize| self.fields[n].read(cx).value().trim().to_string();
        let mut task = self.edit_task.clone();
        task.name = field(0);
        task.path = field(3);
        task.interval = field(4).parse().map_err(|_| "请输入毫秒间隔")?;
        task.text = self.task_body.read(cx).text().to_string();
        if task.path.is_empty() {
            return Err("请输入目标串口".into());
        }
        if task.name.is_empty() {
            task.name = format!("定时任务 {}", self.ws.tasks.len() + 1)
        }
        let data = task.data()?;
        let new = task.id == 0;
        if new {
            task.id = self.ws.next;
        }
        let running = self.running(task.id);
        if running && !same_port(&task.path, &self.edit_task.path) {
            return Err("请先停止任务再更换串口".into());
        }
        if start || running {
            self.ws
                .port_record(&task.path)
                .ok_or("请先连接目标串口")?
                .live
                .link
                .schedule(task.id, Some((data, task.interval)))?;
        }
        if new {
            self.ws.next += 1;
            self.ws.tasks.push(task);
        } else if let Some(old) = self.ws.tasks.iter_mut().find(|t| t.id == task.id) {
            *old = task
        }
        self.ws.tasks_folded = false;
        self.panel = None;
        self.task_body.update(cx, |e, cx| e.set_value("", w, cx));
        w.focus(&self.focus, cx);
        Ok(())
    }
    pub(super) fn connect(
        &mut self,
        path: String,
        open: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let id = self.ws.ensure_port(&path);
        let s = self.ws.sessions.iter_mut().find(|s| s.id == id).unwrap();
        if s.live.busy {
            return Err(format!("{path} 正在处理连接"));
        }
        if open == s.live.link.is_open() {
            return Ok(());
        }
        if !open {
            s.close();
            self.sync(false);
            return Ok(());
        }
        let cfg = self
            .ws
            .projects
            .iter()
            .find(|p| p.id == s.project)
            .unwrap()
            .cfg
            .clone();
        s.live.load_failed = false;
        s.live.busy = true;
        s.live.status.clear();
        self.store.request_rows(s);
        let job = cx.background_executor().spawn(async move {
            let mut link = serial::SerialLink::default();
            link.open(&cfg, Arc::new(|| {})).map(|_| (link, cfg))
        });
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(s) = this.ws.sessions.iter_mut().find(|s| s.id == id) {
                    s.live.busy = false;
                    match result {
                        Ok((link, cfg)) => {
                            s.live.link = link;
                            s.live.opened = Some(cfg);
                        }
                        Err(e) => {
                            s.live.status = e.clone();
                            this.notice = format!("{path} · {e}");
                        }
                    }
                    this.monitor.update(cx, |_, cx| cx.notify());
                    cx.notify();
                }
            });
        })
        .detach();
        Ok(())
    }
}
