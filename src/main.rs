#![windows_subsystem = "windows"]

mod config;
mod process;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;

use eframe::egui::{self, Color32, FontData, FontDefinitions, FontFamily, RichText, ScrollArea};
use eframe::{App, Frame, NativeOptions};

use config::{load_or_create, save, CommandConfig, LauncherConfig};
use process::{sleep_interruptible, start_one, stop_one, Event};

const MAX_LOG_LINES: usize = 2000;
const MAX_LOG_BYTES: usize = 1_000_000;
const MAX_LINE_BYTES: usize = 4_096;
const LOG_ROW_HEIGHT: f32 = 18.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Logs,
    Settings,
}

struct RuntimeCmd {
    status: String,
    logs: VecDeque<String>,
    log_bytes: usize,
    pid: Option<u32>,
    generation: u64,
}

impl RuntimeCmd {
    fn new() -> Self {
        Self {
            status: "未启动".into(),
            logs: VecDeque::new(),
            log_bytes: 0,
            pid: None,
            generation: 0,
        }
    }

    fn is_running(&self) -> bool {
        self.status == "运行中" || self.status == "启动中" || self.pid.is_some()
    }

    fn begin_run(&mut self) -> u64 {
        self.generation = self.generation.saturating_add(1);
        self.clear_logs();
        self.status = "启动中".into();
        self.pid = None;
        self.generation
    }

    fn push_log(&mut self, mut line: String) {
        if line.len() > MAX_LINE_BYTES {
            let mut end = MAX_LINE_BYTES;
            while end > 0 && !line.is_char_boundary(end) {
                end -= 1;
            }
            line.truncate(end);
            line.push_str(" …");
        }
        self.log_bytes += line.len();
        self.logs.push_back(line);
        while self.logs.len() > MAX_LOG_LINES || self.log_bytes > MAX_LOG_BYTES {
            if let Some(old) = self.logs.pop_front() {
                self.log_bytes = self.log_bytes.saturating_sub(old.len());
            } else {
                self.log_bytes = 0;
                break;
            }
        }
    }

    fn clear_logs(&mut self) {
        self.logs.clear();
        self.log_bytes = 0;
    }
}

struct LauncherApp {
    config: LauncherConfig,
    draft: LauncherConfig,
    runtimes: Vec<RuntimeCmd>,
    page: Page,
    selected: usize,
    settings_index: usize,
    footer: String,
    busy: bool,
    started_once: bool,
    confirm_exit: bool,
    confirm_settings: bool,
    allow_close: bool,
    pending_exit: bool,
    abort: Arc<AtomicBool>,
    jobs: Arc<AtomicUsize>,
    pids: Arc<Mutex<Vec<Option<u32>>>>,
    tx: SyncSender<Event>,
    rx: Receiver<Event>,
    settings_error: String,
}

impl LauncherApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        setup_fonts(&cc.egui_ctx);
        setup_style(&cc.egui_ctx);
        let config = load_or_create().unwrap_or_else(|_| LauncherConfig::default());
        let (tx, rx) = mpsc::sync_channel(4096);
        let runtimes = config.commands.iter().map(|_| RuntimeCmd::new()).collect();
        let pids = Arc::new(Mutex::new(vec![None; config.commands.len()]));
        Self {
            draft: config.clone(),
            runtimes,
            config,
            page: Page::Logs,
            selected: 0,
            settings_index: 0,
            footer: "准备启动…".into(),
            busy: false,
            started_once: false,
            confirm_exit: false,
            confirm_settings: false,
            allow_close: false,
            pending_exit: false,
            abort: Arc::new(AtomicBool::new(false)),
            jobs: Arc::new(AtomicUsize::new(0)),
            pids,
            tx,
            rx,
            settings_error: String::new(),
        }
    }

    fn any_running(&self) -> bool {
        self.runtimes.iter().any(RuntimeCmd::is_running)
    }

    fn spawn_job(&self, work: impl FnOnce() + Send + 'static) {
        self.jobs.fetch_add(1, Ordering::SeqCst);
        let jobs = self.jobs.clone();
        thread::spawn(move || {
            let _guard = JobGuard(jobs);
            work();
        });
    }

    fn needs_stop_before_close(&self) -> bool {
        self.busy || self.any_running() || self.jobs.load(Ordering::SeqCst) > 0
    }

    fn begin_exit(&mut self) {
        if self.pending_exit {
            return;
        }
        self.pending_exit = true;
        self.confirm_exit = false;
        if !self.needs_stop_before_close() {
            self.allow_close = true;
            return;
        }
        self.abort.store(true, Ordering::SeqCst);
        self.busy = true;
        self.footer = "正在停止命令，完成后关闭窗口…".into();
        let commands = self.config.commands.clone();
        let generations: Vec<u64> = (0..commands.len())
            .map(|index| self.current_generation(index))
            .collect();
        let tx = self.tx.clone();
        let pids = self.pids.clone();
        let jobs = self.jobs.clone();
        self.spawn_job(move || {
            while jobs.load(Ordering::SeqCst) > 1 {
                thread::sleep(std::time::Duration::from_millis(50));
            }
            let snapshot = pids.lock().map(|guard| guard.clone()).unwrap_or_default();
            for index in (0..commands.len()).rev() {
                let pid = snapshot.get(index).copied().flatten();
                stop_one(index, generations[index], pid, &commands[index], &tx);
            }
            if let Ok(mut guard) = pids.lock() {
                guard.fill(None);
            }
            let _ = tx.send(Event::ExitReady);
        });
    }

    fn stop_leftover_processes(&self) {
        let commands = self.config.commands.clone();
        let snapshot = self.pids.lock().map(|guard| guard.clone()).unwrap_or_default();
        for index in (0..commands.len()).rev() {
            if let Some(pid) = snapshot.get(index).copied().flatten() {
                stop_one(index, self.current_generation(index), Some(pid), &commands[index], &self.tx);
            }
        }
    }

    fn command_running(&self, index: usize) -> bool {
        self.runtimes.get(index).is_some_and(RuntimeCmd::is_running)
    }

    fn any_startable(&self) -> bool {
        self.config.commands.iter().enumerate().any(|(index, cmd)| {
            cmd.enabled && !self.command_running(index)
        })
    }

    fn current_generation(&self, index: usize) -> u64 {
        self.runtimes
            .get(index)
            .map(|runtime| runtime.generation)
            .unwrap_or(0)
    }

    fn drain_events(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                Event::Log {
                    index,
                    generation,
                    line,
                } => {
                    if let Some(runtime) = self.runtimes.get_mut(index)
                        && runtime.generation == generation
                    {
                        runtime.push_log(line);
                    }
                }
                Event::Status {
                    index,
                    generation,
                    status,
                } => {
                    if let Some(runtime) = self.runtimes.get_mut(index)
                        && runtime.generation == generation
                    {
                        runtime.status = status;
                        if runtime.status != "运行中" && runtime.status != "启动中" {
                            runtime.pid = None;
                        }
                    }
                }
                Event::Pid {
                    index,
                    generation,
                    pid,
                } => {
                    if let Some(runtime) = self.runtimes.get_mut(index)
                        && runtime.generation == generation
                    {
                        runtime.pid = Some(pid);
                        if let Ok(mut pids) = self.pids.lock()
                            && index < pids.len()
                        {
                            pids[index] = Some(pid);
                        }
                    }
                }
                Event::Footer(text) => self.footer = text,
                Event::Idle => {
                    if !self.pending_exit {
                        self.busy = false;
                    }
                }
                Event::ExitReady => {
                    self.busy = false;
                    if self.pending_exit {
                        self.allow_close = true;
                    }
                }
            }
        }
    }

    fn rebuild_runtimes(&mut self) {
        self.runtimes = self.config.commands.iter().map(|_| RuntimeCmd::new()).collect();
        if let Ok(mut pids) = self.pids.lock() {
            *pids = vec![None; self.config.commands.len()];
        }
        if self.selected >= self.runtimes.len() {
            self.selected = self.runtimes.len().saturating_sub(1);
        }
    }

    fn start_all(&mut self) {
        if self.busy {
            return;
        }
        if self.config.commands.iter().all(|cmd| !cmd.enabled) {
            self.footer = "还没有可启动的命令，请先在配置页添加。".into();
            return;
        }
        if !self.any_startable() {
            self.footer = "命令已在运行，不会重复启动。".into();
            return;
        }
        self.abort.store(false, Ordering::SeqCst);
        self.busy = true;
        self.footer = "正在依次启动…".into();
        let mut generations = vec![0; self.config.commands.len()];
        let mut skip = vec![false; self.config.commands.len()];
        for (index, cmd) in self.config.commands.iter().enumerate() {
            if !cmd.enabled || self.command_running(index) {
                skip[index] = true;
                generations[index] = self.current_generation(index);
                continue;
            }
            if let Some(runtime) = self.runtimes.get_mut(index) {
                generations[index] = runtime.begin_run();
            }
        }
        let commands = self.config.commands.clone();
        let tx = self.tx.clone();
        let abort = self.abort.clone();
        let pids = self.pids.clone();
        self.spawn_job(move || {
            let total = commands
                .iter()
                .enumerate()
                .filter(|(index, cmd)| cmd.enabled && !skip[*index])
                .count();
            let mut started = 0usize;
            for (index, cmd) in commands.iter().enumerate() {
                if abort.load(Ordering::SeqCst) {
                    break;
                }
                if skip[index] {
                    if !cmd.enabled {
                        let _ = tx.send(Event::Status {
                            index,
                            generation: generations[index],
                            status: "已跳过".into(),
                        });
                    }
                    continue;
                }
                started += 1;
                let _ = tx.send(Event::Footer(format!(
                    "正在启动 {}（{}/{}）…",
                    cmd.name, started, total
                )));
                match start_one(index, generations[index], commands.len(), cmd, &tx) {
                    Ok(pid) => {
                        if let Ok(mut guard) = pids.lock()
                            && index < guard.len()
                        {
                            guard[index] = Some(pid);
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Event::Footer(err));
                    }
                }
                if cmd.delay_ms > 0
                    && !sleep_interruptible(cmd.delay_ms, &|| abort.load(Ordering::SeqCst))
                {
                    break;
                }
            }
            if !abort.load(Ordering::SeqCst) {
                let _ = tx.send(Event::Footer(
                    "启动流程已结束。关闭本窗口会停止这些命令。".into(),
                ));
            }
            let _ = tx.send(Event::Idle);
        });
    }

    fn start_command(&mut self, index: usize) {
        if self.busy {
            return;
        }
        let Some(cmd) = self.config.commands.get(index).cloned() else {
            return;
        };
        if self.command_running(index) {
            self.footer = format!("{} 已在运行，不会重复启动。", cmd.name);
            return;
        }
        if cmd.command.trim().is_empty() {
            self.footer = format!("{} 没有配置启动命令。", cmd.name);
            return;
        }
        self.abort.store(false, Ordering::SeqCst);
        self.busy = true;
        self.footer = format!("正在启动 {}…", cmd.name);
        let generation = self
            .runtimes
            .get_mut(index)
            .map(RuntimeCmd::begin_run)
            .unwrap_or(0);
        let total = self.config.commands.len();
        let tx = self.tx.clone();
        let pids = self.pids.clone();
        self.spawn_job(move || {
            match start_one(index, generation, total, &cmd, &tx) {
                Ok(pid) => {
                    if let Ok(mut guard) = pids.lock()
                        && index < guard.len()
                    {
                        guard[index] = Some(pid);
                    }
                    let _ = tx.send(Event::Footer(format!("{} 已启动。", cmd.name)));
                }
                Err(err) => {
                    let _ = tx.send(Event::Footer(err));
                }
            }
            let _ = tx.send(Event::Idle);
        });
    }

    fn stop_command(&mut self, index: usize) {
        if self.busy {
            return;
        }
        let Some(cmd) = self.config.commands.get(index).cloned() else {
            return;
        };
        if !self.command_running(index) {
            self.footer = format!("{} 当前没有在运行。", cmd.name);
            return;
        }
        self.busy = true;
        self.footer = format!("正在停止 {}…", cmd.name);
        let generation = self.current_generation(index);
        let tx = self.tx.clone();
        let pids = self.pids.clone();
        self.spawn_job(move || {
            let pid = pids
                .lock()
                .ok()
                .and_then(|guard| guard.get(index).copied().flatten());
            stop_one(index, generation, pid, &cmd, &tx);
            if let Ok(mut guard) = pids.lock()
                && index < guard.len()
            {
                guard[index] = None;
            }
            let _ = tx.send(Event::Footer(format!("{} 已停止。", cmd.name)));
            let _ = tx.send(Event::Idle);
        });
    }

    fn restart_command(&mut self, index: usize) {
        if self.busy {
            return;
        }
        let Some(cmd) = self.config.commands.get(index).cloned() else {
            return;
        };
        if cmd.command.trim().is_empty() {
            self.footer = format!("{} 没有配置启动命令。", cmd.name);
            return;
        }
        self.abort.store(false, Ordering::SeqCst);
        self.busy = true;
        self.footer = format!("正在重启 {}…", cmd.name);
        let generation = self
            .runtimes
            .get_mut(index)
            .map(RuntimeCmd::begin_run)
            .unwrap_or(0);
        let total = self.config.commands.len();
        let tx = self.tx.clone();
        let pids = self.pids.clone();
        self.spawn_job(move || {
            let pid = pids
                .lock()
                .ok()
                .and_then(|guard| guard.get(index).copied().flatten());
            if pid.is_some() || !cmd.stop_command.trim().is_empty() {
                stop_one(index, generation, pid, &cmd, &tx);
            }
            if let Ok(mut guard) = pids.lock()
                && index < guard.len()
            {
                guard[index] = None;
            }
            match start_one(index, generation, total, &cmd, &tx) {
                Ok(pid) => {
                    if let Ok(mut guard) = pids.lock()
                        && index < guard.len()
                    {
                        guard[index] = Some(pid);
                    }
                    let _ = tx.send(Event::Footer(format!("{} 已重启。", cmd.name)));
                }
                Err(err) => {
                    let _ = tx.send(Event::Footer(err));
                }
            }
            let _ = tx.send(Event::Idle);
        });
    }

    fn stop_all(&mut self) {
        if self.busy {
            self.abort.store(true, Ordering::SeqCst);
        }
        self.abort.store(true, Ordering::SeqCst);
        self.busy = true;
        self.footer = "正在停止全部命令…".into();
        let commands = self.config.commands.clone();
        let generations: Vec<u64> = (0..commands.len())
            .map(|index| self.current_generation(index))
            .collect();
        let tx = self.tx.clone();
        let pids = self.pids.clone();
        self.spawn_job(move || {
            let snapshot = pids.lock().map(|g| g.clone()).unwrap_or_default();
            for index in (0..commands.len()).rev() {
                let pid = snapshot.get(index).copied().flatten();
                stop_one(index, generations[index], pid, &commands[index], &tx);
            }
            if let Ok(mut guard) = pids.lock() {
                guard.fill(None);
            }
            let _ = tx.send(Event::Footer("全部命令已停止。".into()));
            let _ = tx.send(Event::Idle);
        });
    }

    fn restart_all(&mut self) {
        if self.busy {
            return;
        }
        self.abort.store(true, Ordering::SeqCst);
        self.busy = true;
        self.footer = "正在重新启动…".into();
        let commands = self.config.commands.clone();
        let mut generations = vec![0; commands.len()];
        for (index, cmd) in commands.iter().enumerate() {
            if cmd.enabled {
                if let Some(runtime) = self.runtimes.get_mut(index) {
                    generations[index] = runtime.begin_run();
                }
            } else {
                generations[index] = self.current_generation(index);
            }
        }
        let tx = self.tx.clone();
        let pids = self.pids.clone();
        let abort = self.abort.clone();
        self.spawn_job(move || {
            let snapshot = pids.lock().map(|g| g.clone()).unwrap_or_default();
            for index in (0..commands.len()).rev() {
                let pid = snapshot.get(index).copied().flatten();
                stop_one(index, generations[index], pid, &commands[index], &tx);
            }
            if let Ok(mut guard) = pids.lock() {
                guard.fill(None);
            }
            abort.store(false, Ordering::SeqCst);
            for (index, cmd) in commands.iter().enumerate() {
                if abort.load(Ordering::SeqCst) {
                    break;
                }
                if !cmd.enabled {
                    continue;
                }
                if let Ok(pid) = start_one(index, generations[index], commands.len(), cmd, &tx) {
                    if let Ok(mut guard) = pids.lock()
                        && index < guard.len()
                    {
                        guard[index] = Some(pid);
                    }
                }
                if cmd.delay_ms > 0
                    && !sleep_interruptible(cmd.delay_ms, &|| abort.load(Ordering::SeqCst))
                {
                    break;
                }
            }
            let _ = tx.send(Event::Footer(
                "启动流程已结束。关闭本窗口会停止这些命令。".into(),
            ));
            let _ = tx.send(Event::Idle);
        });
    }

    fn open_settings(&mut self) {
        if self.any_running() {
            self.confirm_settings = true;
            self.footer = "请先停止全部命令，再修改配置。".into();
            return;
        }
        self.draft = self.config.clone();
        self.settings_index = self
            .settings_index
            .min(self.draft.commands.len().saturating_sub(1));
        self.settings_error.clear();
        self.page = Page::Settings;
    }

    fn save_settings(&mut self) {
        if self.any_running() {
            self.settings_error = "请先停止全部命令，再保存配置。".into();
            return;
        }
        match save(&self.draft) {
            Ok(()) => {
                self.config = self.draft.clone();
                self.rebuild_runtimes();
                self.settings_error.clear();
                self.footer = format!("配置已保存到 {}", config::ini_path().display());
                self.page = Page::Logs;
            }
            Err(err) => self.settings_error = format!("保存失败: {err}"),
        }
    }

    fn ui_logs(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("header").show(ctx, |ui| {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.heading(config::app_name());
                ui.label(
                    RichText::new(format!(
                        "启动命令来自同目录 {}.ini，可在配置页修改",
                        config::app_name()
                    ))
                    .color(Color32::from_rgb(154, 154, 154)),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let settings = ui.add_enabled(!self.busy, egui::Button::new("配置"));
                    let settings = if self.any_running() {
                        settings.on_hover_text("请先停止全部命令，再修改配置。")
                    } else {
                        settings
                    };
                    if settings.clicked() {
                        self.open_settings();
                    }
                    if ui
                        .add_enabled(!self.busy, egui::Button::new("全部停止"))
                        .clicked()
                    {
                        self.stop_all();
                    }
                    if ui
                        .add_enabled(!self.busy, egui::Button::new("重新启动"))
                        .clicked()
                    {
                        self.restart_all();
                    }
                    if ui
                        .add_enabled(!self.busy && self.any_startable(), egui::Button::new("启动全部"))
                        .clicked()
                    {
                        self.start_all();
                    }
                });
            });
            ui.add_space(6.0);
            let mut pending = None;
            ui.horizontal_wrapped(|ui| {
                for (index, cmd) in self.config.commands.iter().enumerate() {
                    let status = self
                        .runtimes
                        .get(index)
                        .map(|r| r.status.as_str())
                        .unwrap_or("未启动");
                    let running = self.command_running(index);
                    let selected = self.selected == index;
                    let fill = if selected {
                        Color32::from_rgb(36, 64, 82)
                    } else {
                        Color32::TRANSPARENT
                    };
                    let chip = egui::Frame::group(ui.style())
                        .fill(fill)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                status_dot(ui, status);
                                ui.add(egui::Label::new(&cmd.name).sense(egui::Sense::click()))
                            })
                            .inner
                        });
                    let response = chip
                        .response
                        .interact(egui::Sense::click())
                        .union(chip.inner)
                        .on_hover_text(status);
                    if response.clicked() || response.secondary_clicked() {
                        self.selected = index;
                    }
                    command_context_menu(response, self.busy, running, index, &mut pending);
                }
            });
            apply_command_action(self, pending);
            ui.add_space(6.0);
        });

        egui::TopBottomPanel::bottom("footer").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(&self.footer).color(Color32::from_rgb(154, 154, 154)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("版本 {}", env!("CARGO_PKG_VERSION")))
                            .color(Color32::from_rgb(154, 154, 154)),
                    );
                });
            });
            ui.add_space(4.0);
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            let logs = self.runtimes.get(self.selected).map(|r| &r.logs);
            let log_count = logs.map(|items| items.len()).unwrap_or(0);
            ScrollArea::both()
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .show_rows(ui, LOG_ROW_HEIGHT, log_count.max(1), |ui, row_range| {
                    ui.style_mut().override_font_id = Some(egui::FontId::monospace(14.0));
                    if log_count == 0 {
                        ui.label(
                            RichText::new("暂无输出")
                                .color(Color32::from_rgb(154, 154, 154)),
                        );
                        return;
                    }
                    if let Some(logs) = logs {
                        for row in row_range {
                            if let Some(line) = logs.get(row) {
                                ui.label(line);
                            }
                        }
                    }
                });
        });
    }

    fn ui_settings(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("settings_header").show(ctx, |ui| {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.heading("启动命令配置");
                ui.label(
                    RichText::new(config::ini_path().display().to_string())
                        .color(Color32::from_rgb(154, 154, 154)),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("保存").clicked() {
                        self.save_settings();
                    }
                    if ui.button("返回").clicked() {
                        self.page = Page::Logs;
                    }
                });
            });
            ui.add_space(6.0);
        });

        egui::TopBottomPanel::bottom("settings_footer").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("版本 {}", env!("CARGO_PKG_VERSION")))
                            .color(Color32::from_rgb(154, 154, 154)),
                    );
                });
            });
            ui.add_space(4.0);
        });

        egui::SidePanel::left("command_list")
            .resizable(true)
            .default_width(240.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if ui.button("添加").clicked() {
                        self.draft.commands.push(CommandConfig::default());
                        self.settings_index = self.draft.commands.len() - 1;
                    }
                    if ui
                        .add_enabled(!self.draft.commands.is_empty(), egui::Button::new("删除"))
                        .clicked()
                    {
                        if self.settings_index < self.draft.commands.len() {
                            self.draft.commands.remove(self.settings_index);
                            if self.settings_index >= self.draft.commands.len() {
                                self.settings_index = self.draft.commands.len().saturating_sub(1);
                            }
                        }
                    }
                });
                ui.horizontal(|ui| {
                    if ui.button("上移").clicked() && self.settings_index > 0 {
                        self.draft
                            .commands
                            .swap(self.settings_index, self.settings_index - 1);
                        self.settings_index -= 1;
                    }
                    if ui.button("下移").clicked()
                        && self.settings_index + 1 < self.draft.commands.len()
                    {
                        self.draft
                            .commands
                            .swap(self.settings_index, self.settings_index + 1);
                        self.settings_index += 1;
                    }
                });
                ui.separator();
                ScrollArea::vertical().show(ui, |ui| {
                    for (index, cmd) in self.draft.commands.iter().enumerate() {
                        let label = if cmd.enabled {
                            cmd.name.clone()
                        } else {
                            format!("{}（停用）", cmd.name)
                        };
                        if ui
                            .selectable_label(self.settings_index == index, label)
                            .clicked()
                        {
                            self.settings_index = index;
                        }
                    }
                });
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.checkbox(&mut self.draft.auto_start, "打开程序后自动启动");
            ui.separator();
            if let Some(cmd) = self.draft.commands.get_mut(self.settings_index) {
                ui.checkbox(&mut cmd.enabled, "启用这条命令");
                labeled_edit(ui, "名称", &mut cmd.name);
                labeled_edit(ui, "工作目录", &mut cmd.workdir);
                labeled_multiline(ui, "启动前命令", &mut cmd.before);
                labeled_multiline(ui, "启动命令", &mut cmd.command);
                labeled_multiline(ui, "停止命令", &mut cmd.stop_command);
                ui.horizontal(|ui| {
                    ui.label("启动后等待(毫秒)");
                    let mut delay = cmd.delay_ms.to_string();
                    if ui.text_edit_singleline(&mut delay).changed() {
                        cmd.delay_ms = delay.parse().unwrap_or(0);
                    }
                });
                ui.label(
                    RichText::new("工作目录留空时，使用 exe 所在目录。命令通过隐藏的 cmd 执行，不会弹出窗口。")
                        .color(Color32::from_rgb(154, 154, 154)),
                );
            } else {
                ui.label("请先添加一条启动命令。");
            }
            if !self.settings_error.is_empty() {
                ui.colored_label(Color32::from_rgb(248, 81, 73), &self.settings_error);
            }
        });
    }
}

impl App for LauncherApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut Frame) {
        self.drain_events();
        if !self.started_once {
            self.started_once = true;
            if self.config.auto_start {
                self.start_all();
            } else {
                self.footer = "已读取配置。点击“启动全部”开始。".into();
            }
        }

        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_close {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if self.pending_exit {
                self.footer = "正在停止命令，完成后关闭窗口…".into();
            } else if self.needs_stop_before_close() {
                self.confirm_exit = true;
            } else {
                self.allow_close = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }

        if self.pending_exit && self.allow_close {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        match self.page {
            Page::Logs => self.ui_logs(ctx),
            Page::Settings => self.ui_settings(ctx),
        }

        if self.confirm_exit {
            egui::Window::new("退出")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label("关闭窗口将停止当前已启动的命令。确定退出？");
                    ui.horizontal(|ui| {
                        if ui.button("取消").clicked() {
                            self.confirm_exit = false;
                        }
                        if ui.button("退出").clicked() {
                            self.begin_exit();
                        }
                    });
                });
        }

        if self.confirm_settings {
            egui::Window::new("无法修改配置")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label("当前还有命令在运行。请先停止全部命令，再修改配置。");
                    if ui.button("知道了").clicked() {
                        self.confirm_settings = false;
                    }
                });
        }

        ctx.request_repaint_after(std::time::Duration::from_millis(80));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop_leftover_processes();
    }
}

struct JobGuard(Arc<AtomicUsize>);

impl Drop for JobGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn command_context_menu(
    response: egui::Response,
    busy: bool,
    running: bool,
    index: usize,
    pending: &mut Option<(usize, u8)>,
) {
    response.context_menu(|ui| {
        if ui
            .add_enabled(!busy && !running, egui::Button::new("启动"))
            .clicked()
        {
            *pending = Some((index, 0));
            ui.close();
        }
        if ui
            .add_enabled(!busy && running, egui::Button::new("停止"))
            .clicked()
        {
            *pending = Some((index, 1));
            ui.close();
        }
        if ui.add_enabled(!busy, egui::Button::new("重启")).clicked() {
            *pending = Some((index, 2));
            ui.close();
        }
    });
}

fn apply_command_action(app: &mut LauncherApp, pending: Option<(usize, u8)>) {
    match pending {
        Some((index, 0)) => app.start_command(index),
        Some((index, 1)) => app.stop_command(index),
        Some((index, 2)) => app.restart_command(index),
        _ => {}
    }
}

fn labeled_edit(ui: &mut egui::Ui, label: &str, value: &mut String) {
    ui.horizontal(|ui| {
        ui.label(label);
        ui.add(egui::TextEdit::singleline(value).desired_width(f32::INFINITY));
    });
}

fn labeled_multiline(ui: &mut egui::Ui, label: &str, value: &mut String) {
    ui.label(label);
    ui.add(
        egui::TextEdit::multiline(value)
            .desired_width(f32::INFINITY)
            .desired_rows(2),
    );
}

fn status_dot(ui: &mut egui::Ui, status: &str) {
    let color = match status {
        "运行中" | "启动中" => Color32::from_rgb(63, 185, 80),
        "失败" | "已退出" => Color32::from_rgb(248, 81, 73),
        _ => Color32::from_rgb(154, 154, 154),
    };
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, color);
}

fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let candidates = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut data = FontData::from_owned(bytes);
            data.index = 0;
            fonts.font_data.insert("cjk".into(), data.into());
            if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
                family.insert(0, "cjk".into());
            }
            if let Some(family) = fonts.families.get_mut(&FontFamily::Monospace) {
                family.insert(0, "cjk".into());
            }
            break;
        }
    }
    ctx.set_fonts(fonts);
}

fn setup_style(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 6.0);
    ctx.set_style(style);
    ctx.set_visuals(egui::Visuals::dark());
}

fn enable_dpi_awareness() {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetProcessDpiAwarenessContext(value: isize) -> i32;
    }
    const PER_MONITOR_AWARE_V2: isize = -4;
    unsafe {
        let _ = SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2);
    }
}

#[cfg(test)]
mod log_limit_tests {
    use super::*;

    #[test]
    fn drops_old_lines_when_over_limit() {
        let mut runtime = RuntimeCmd::new();
        for i in 0..(MAX_LOG_LINES + 50) {
            runtime.push_log(format!("line-{i}"));
        }
        assert_eq!(runtime.logs.len(), MAX_LOG_LINES);
        assert_eq!(runtime.logs.front().map(String::as_str), Some("line-50"));
        assert!(runtime.log_bytes <= MAX_LOG_BYTES);
    }

    #[test]
    fn truncates_overlong_line_and_caps_bytes() {
        let mut runtime = RuntimeCmd::new();
        runtime.push_log("x".repeat(MAX_LINE_BYTES + 100));
        assert!(runtime.logs[0].ends_with(" …"));
        assert!(runtime.logs[0].len() <= MAX_LINE_BYTES + " …".len());

        let chunk = "y".repeat(MAX_LINE_BYTES);
        for _ in 0..400 {
            runtime.push_log(chunk.clone());
        }
        assert!(runtime.log_bytes <= MAX_LOG_BYTES);
        assert!(runtime.logs.len() <= MAX_LOG_LINES);
    }
}

struct SingleInstance {
    handle: *mut std::ffi::c_void,
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateMutexW(
        mutex_attributes: *mut std::ffi::c_void,
        initial_owner: i32,
        name: *const u16,
    ) -> *mut std::ffi::c_void;
    fn GetLastError() -> u32;
    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn FindWindowW(class_name: *const u16, window_name: *const u16) -> *mut std::ffi::c_void;
    fn ShowWindow(hwnd: *mut std::ffi::c_void, cmd_show: i32) -> i32;
    fn SetForegroundWindow(hwnd: *mut std::ffi::c_void) -> i32;
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn claim_single_instance(title: &str) -> Option<SingleInstance> {
    let exe = std::env::current_exe()
        .map(|path| path.to_string_lossy().to_lowercase())
        .unwrap_or_else(|_| title.to_lowercase());
    let mutex_name = wide(&format!("Local\\Harbor.{}", exe.replace(['\\', '/', ':'], "_")));
    unsafe {
        let handle = CreateMutexW(std::ptr::null_mut(), 0, mutex_name.as_ptr());
        if handle.is_null() {
            return Some(SingleInstance { handle });
        }
        if GetLastError() == 183 {
            let window_name = wide(title);
            let hwnd = FindWindowW(std::ptr::null(), window_name.as_ptr());
            if !hwnd.is_null() {
                ShowWindow(hwnd, 9);
                SetForegroundWindow(hwnd);
            }
            CloseHandle(handle);
            return None;
        }
        Some(SingleInstance { handle })
    }
}

fn main() -> eframe::Result {
    enable_dpi_awareness();
    let title = config::app_name();
    let Some(_instance) = claim_single_instance(&title) else {
        return Ok(());
    };
    let _ = load_or_create();
    let options = NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(&title)
            .with_inner_size([1200.0, 800.0])
            .with_min_inner_size([900.0, 600.0])
            .with_icon(egui::IconData {
                rgba: include_bytes!("../assets/harbor-64.rgba").to_vec(),
                width: 64,
                height: 64,
            }),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        &title,
        options,
        Box::new(|cc| Ok(Box::new(LauncherApp::new(cc)))),
    )
}
