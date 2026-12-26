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

use config::{CommandConfig, LauncherConfig, load_or_create, save};
use process::{Event, sleep_interruptible, start_one, stop_one};

const MAX_LOG_LINES: usize = 2000;
const MAX_LOG_BYTES: usize = 1_000_000;
const MAX_LINE_BYTES: usize = 4_096;
const LOG_ROW_HEIGHT: f32 = 18.0;
const TOOLBAR_HEIGHT: f32 = 32.0;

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
    keep_awake: bool,
    log_search: String,
    log_match_index: usize,
    log_jump_match: bool,
    focus_log_search: bool,
    log_selection: String,
    log_selection_index: usize,
    log_cursor_range: Option<egui::text::CCursorRange>,
    log_view_id: Option<egui::Id>,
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
            keep_awake: false,
            log_search: String::new(),
            log_match_index: 0,
            log_jump_match: false,
            focus_log_search: false,
            log_selection: String::new(),
            log_selection_index: 0,
            log_cursor_range: None,
            log_view_id: None,
        }
    }

    fn current_log_text(&self) -> String {
        self.runtimes
            .get(self.selected)
            .map(|runtime| join_logs(&runtime.logs))
            .unwrap_or_default()
    }

    fn copy_current_logs(&mut self, ctx: &egui::Context) {
        let text = self.current_log_text();
        if text.is_empty() {
            self.footer = "当前没有可复制的日志。".into();
            return;
        }
        let lines = text.lines().count().max(1);
        ctx.copy_text(text);
        self.footer = format!("已复制全部日志（{lines} 行）。");
    }

    fn toggle_keep_awake(&mut self) {
        let next = !self.keep_awake;
        if set_keep_awake(next) {
            self.keep_awake = next;
            self.footer = if next {
                "已阻止系统休眠。关闭程序后会恢复。".into()
            } else {
                "已恢复系统休眠。".into()
            };
        } else {
            self.footer = "无法切换休眠状态。".into();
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
        let snapshot = self
            .pids
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        for index in (0..commands.len()).rev() {
            if let Some(pid) = snapshot.get(index).copied().flatten() {
                stop_one(
                    index,
                    self.current_generation(index),
                    Some(pid),
                    &commands[index],
                    &self.tx,
                );
            }
        }
    }

    fn command_running(&self, index: usize) -> bool {
        self.runtimes.get(index).is_some_and(RuntimeCmd::is_running)
    }

    fn any_startable(&self) -> bool {
        self.config
            .commands
            .iter()
            .enumerate()
            .any(|(index, cmd)| cmd.enabled && !self.command_running(index))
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
        self.runtimes = self
            .config
            .commands
            .iter()
            .map(|_| RuntimeCmd::new())
            .collect();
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
        egui::TopBottomPanel::top("header")
            .frame(panel_frame())
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.heading(config::app_name());
                    ui.label(RichText::new("本地命令启动器").color(MUTED).size(13.0));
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
                        let keep_awake = if self.keep_awake {
                            primary_button(ui, "防止休眠：开", true)
                        } else {
                            ui.button("防止休眠")
                        };
                        let keep_awake = keep_awake.on_hover_text(if self.keep_awake {
                            "正在阻止系统因空闲进入睡眠。再点一次恢复。"
                        } else {
                            "点击后，电脑空闲时也不会睡眠。关闭程序后恢复。"
                        });
                        if keep_awake.clicked() {
                            self.toggle_keep_awake();
                        }
                        if ui
                            .add_enabled(!self.busy, egui::Button::new("重新启动"))
                            .clicked()
                        {
                            self.restart_all();
                        }
                        if ui
                            .add_enabled(!self.busy, egui::Button::new("全部停止"))
                            .clicked()
                        {
                            self.stop_all();
                        }
                        if primary_button(ui, "启动全部", !self.busy && self.any_startable())
                            .clicked()
                        {
                            self.start_all();
                        }
                    });
                });
                ui.add_space(4.0);
            });

        egui::TopBottomPanel::bottom("footer")
            .frame(panel_frame())
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&self.footer).color(MUTED));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("版本 {}", env!("CARGO_PKG_VERSION")))
                                .color(MUTED),
                        );
                    });
                });
            });

        egui::SidePanel::left("log_commands")
            .resizable(true)
            .default_width(220.0)
            .width_range(180.0..=320.0)
            .frame(panel_frame())
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.label(RichText::new("命令").color(MUTED).size(12.0));
                ui.add_space(4.0);
                let mut pending = None;
                if self.config.commands.is_empty() {
                    ui.label(RichText::new("还没有命令。打开配置页添加。").color(MUTED));
                } else {
                    ScrollArea::vertical().show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        for (index, cmd) in self.config.commands.iter().enumerate() {
                            let status = self
                                .runtimes
                                .get(index)
                                .map(|r| r.status.as_str())
                                .unwrap_or("未启动");
                            let running = self.command_running(index);
                            let selected = self.selected == index;
                            let response =
                                command_row(ui, &cmd.name, status, selected, cmd.enabled);
                            if response.clicked() || response.secondary_clicked() {
                                self.selected = index;
                            }
                            command_context_menu(response, self.busy, running, index, &mut pending);
                        }
                    });
                }
                apply_command_action(self, pending);
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("灰点未启动  绿点运行中  红点异常")
                            .color(MUTED)
                            .size(11.0),
                    );
                    ui.label(
                        RichText::new("点击查看日志，右键可单独操作")
                            .color(MUTED)
                            .size(11.0),
                    );
                });
            });

        egui::CentralPanel::default()
            .frame(content_frame())
            .show(ctx, |ui| {
                let Some(cmd) = self.config.commands.get(self.selected) else {
                    ui.centered_and_justified(|ui| {
                        ui.label(RichText::new("添加命令后，就可以在这里查看输出。").color(MUTED));
                    });
                    return;
                };
                let cmd_name = cmd.name.clone();
                let cmd_enabled = cmd.enabled;
                let status = self
                    .runtimes
                    .get(self.selected)
                    .map(|runtime| runtime.status.clone())
                    .unwrap_or_else(|| "未启动".into());
                let running = self.command_running(self.selected);
                let selected = self.selected;
                ui.horizontal(|ui| {
                    status_dot(ui, &status);
                    ui.heading(&cmd_name);
                    ui.label(RichText::new(&status).color(MUTED));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(!self.busy, egui::Button::new("重启"))
                            .clicked()
                        {
                            self.restart_command(selected);
                        }
                        if ui
                            .add_enabled(!self.busy && running, egui::Button::new("停止"))
                            .clicked()
                        {
                            self.stop_command(selected);
                        }
                        if primary_button(ui, "启动", !self.busy && !running && cmd_enabled)
                            .clicked()
                        {
                            self.start_command(selected);
                        }
                    });
                });
                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);

                if ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::F)) {
                    self.focus_log_search = true;
                }

                let log_text = self.current_log_text();
                let mut matches = find_log_matches(&log_text, &self.log_search);

                ui.horizontal(|ui| {
                    ui.set_min_height(TOOLBAR_HEIGHT);
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let previous_search = self.log_search.clone();
                    let search = ui.add_sized(
                        [280.0, TOOLBAR_HEIGHT],
                        egui::TextEdit::singleline(&mut self.log_search)
                            .id_salt("log_search")
                            .hint_text("搜索日志")
                            .background_color(INPUT_BG)
                            .margin(egui::Margin::symmetric(10, 6))
                            .vertical_align(egui::Align::Center),
                    );
                    if self.focus_log_search {
                        search.request_focus();
                        self.focus_log_search = false;
                    }
                    if self.log_search != previous_search {
                        matches = find_log_matches(&log_text, &self.log_search);
                        self.log_match_index = 0;
                        self.log_jump_match = !self.log_search.is_empty();
                    }
                    if self.log_match_index >= matches.len() {
                        self.log_match_index = matches.len().saturating_sub(1);
                    }
                    if search.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        search.request_focus();
                        if !matches.is_empty() {
                            if ui.input(|i| i.modifiers.shift) {
                                self.log_match_index = if self.log_match_index == 0 {
                                    matches.len() - 1
                                } else {
                                    self.log_match_index - 1
                                };
                            } else {
                                self.log_match_index = (self.log_match_index + 1) % matches.len();
                            }
                            self.log_jump_match = true;
                        }
                    }
                    if !self.log_search.is_empty() && matches.is_empty() {
                        ui.label(RichText::new("无匹配").color(MUTED).size(12.0));
                    } else if !matches.is_empty() {
                        ui.label(
                            RichText::new(format!(
                                "{}/{}",
                                self.log_match_index + 1,
                                matches.len()
                            ))
                            .color(MUTED)
                            .size(12.0),
                        );
                        if chevron_button(ui, true).on_hover_text("上一处").clicked() {
                            self.log_match_index = if self.log_match_index == 0 {
                                matches.len() - 1
                            } else {
                                self.log_match_index - 1
                            };
                            self.log_jump_match = true;
                        }
                        if chevron_button(ui, false).on_hover_text("下一处").clicked() {
                            self.log_match_index = (self.log_match_index + 1) % matches.len();
                            self.log_jump_match = true;
                        }
                    }
                });
                ui.add_space(10.0);

                if self.log_selection_index != selected {
                    self.log_selection.clear();
                    self.log_cursor_range = None;
                    self.log_view_id = None;
                    self.log_selection_index = selected;
                }
                let current_match = matches.get(self.log_match_index).copied();
                let log_height = ui.available_height();
                let jump_match = self.log_jump_match;
                let jump_line = current_match.map(|(start, _)| line_index_at(&log_text, start));
                let mut copied_selection = false;
                let keep_log_selection = ctx.input(|i| {
                    i.pointer.any_pressed()
                        || i.pointer.any_down()
                        || i.pointer.secondary_released()
                }) || ctx.is_popup_open();
                let preserve_log_highlight = ctx.input(|i| {
                    i.pointer.secondary_down()
                        || i.pointer.secondary_released()
                        || i.pointer.button_pressed(egui::PointerButton::Secondary)
                }) || ctx.is_popup_open();
                let log_panel = egui::Frame::new()
                    .fill(LOG_BG)
                    .corner_radius(8.0)
                    .inner_margin(12.0)
                    .show(ui, |ui| {
                        ui.set_min_height((log_height - 24.0).max(120.0));
                        if log_text.is_empty() {
                            ui.label(
                                RichText::new(if running {
                                    "正在等待输出…"
                                } else {
                                    "还没有输出。启动后，日志会显示在这里。"
                                })
                                .color(MUTED),
                            );
                            return;
                        }

                        ScrollArea::both()
                            .id_salt(("log_scroll", selected))
                            .stick_to_bottom(self.log_search.is_empty())
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                let mut text = log_text.as_str();
                                let match_snapshot = matches.clone();
                                let text_color = Color32::from_rgb(220, 226, 230);
                                let mut layouter =
                                    |ui: &egui::Ui,
                                     buf: &dyn egui::TextBuffer,
                                     _wrap_width: f32| {
                                        let job = log_layout_job(
                                            buf.as_str(),
                                            &match_snapshot,
                                            current_match,
                                            text_color,
                                        );
                                        ui.fonts_mut(|fonts| fonts.layout_job(job))
                                    };
                                let min_size = ui.available_size();
                                if preserve_log_highlight
                                    && let (Some(id), Some(range)) =
                                        (self.log_view_id, self.log_cursor_range)
                                    && let Some(mut state) =
                                        egui::TextEdit::load_state(ui.ctx(), id)
                                {
                                    state.cursor.set_char_range(Some(range));
                                    egui::TextEdit::store_state(ui.ctx(), id, state);
                                }
                                let output = egui::TextEdit::multiline(&mut text)
                                    .id_salt(("log_view", selected))
                                    .frame(false)
                                    .desired_width(f32::INFINITY)
                                    .min_size(min_size)
                                    .font(egui::FontId::monospace(13.5))
                                    .text_color(text_color)
                                    .layouter(&mut layouter)
                                    .show(ui);
                                let response = output.response;
                                self.log_view_id = Some(response.id);
                                if let Some(range) =
                                    output.cursor_range.filter(|range| !range.is_empty())
                                {
                                    self.log_selection = range.slice_str(&log_text).to_owned();
                                    self.log_cursor_range = Some(range);
                                } else if preserve_log_highlight {
                                    if let Some(range) = self.log_cursor_range {
                                        let mut state = output.state.clone();
                                        state.cursor.set_char_range(Some(range));
                                        state.store(ui.ctx(), response.id);
                                        if output
                                            .cursor_range
                                            .is_none_or(|current| current.is_empty())
                                        {
                                            let mut galley = output.galley.clone();
                                            egui::text_selection::visuals::paint_text_selection(
                                                &mut galley,
                                                ui.visuals(),
                                                &range,
                                                None,
                                            );
                                            ui.painter_at(output.text_clip_rect).galley(
                                                output.galley_pos,
                                                galley,
                                                text_color,
                                            );
                                        }
                                    }
                                } else if !keep_log_selection && !response.context_menu_opened() {
                                    self.log_selection.clear();
                                    self.log_cursor_range = None;
                                }
                                if jump_match && let Some(line) = jump_line {
                                    let y = response.rect.top() + line as f32 * LOG_ROW_HEIGHT;
                                    let rect = egui::Rect::from_min_size(
                                        egui::pos2(response.rect.left(), y),
                                        egui::vec2(response.rect.width().max(1.0), LOG_ROW_HEIGHT),
                                    );
                                    ui.scroll_to_rect(rect, Some(egui::Align::Center));
                                }
                                let selection = self.log_selection.clone();
                                response.context_menu(|ui| {
                                    if ui
                                        .add_enabled(
                                            !selection.is_empty(),
                                            egui::Button::new("复制"),
                                        )
                                        .clicked()
                                    {
                                        ui.ctx().copy_text(selection.clone());
                                        copied_selection = true;
                                        ui.close();
                                    }
                                });
                            });
                    });
                if floating_copy_button(ui, log_panel.response.rect, !log_text.is_empty()).clicked()
                {
                    self.copy_current_logs(ui.ctx());
                }
                if jump_match {
                    self.log_jump_match = false;
                }
                if copied_selection {
                    self.footer = "已复制选中日志。".into();
                }
            });
    }

    fn ui_settings(&mut self, ctx: &egui::Context) {
        let dirty = self.draft != self.config;
        egui::TopBottomPanel::top("settings_header")
            .frame(panel_frame())
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.heading("配置");
                    ui.label(
                        RichText::new(config::ini_path().display().to_string())
                            .color(MUTED)
                            .size(12.0),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if primary_button(ui, "保存", true).clicked() {
                            self.save_settings();
                        }
                        if ui.button("返回").clicked() {
                            self.page = Page::Logs;
                        }
                    });
                });
                ui.add_space(4.0);
            });

        egui::TopBottomPanel::bottom("settings_footer")
            .frame(panel_frame())
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if dirty {
                        ui.label(
                            RichText::new("有未保存的修改").color(Color32::from_rgb(210, 153, 34)),
                        );
                    } else {
                        ui.label(RichText::new("修改后记得保存").color(MUTED));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("版本 {}", env!("CARGO_PKG_VERSION")))
                                .color(MUTED),
                        );
                    });
                });
            });

        egui::SidePanel::left("command_list")
            .resizable(true)
            .default_width(240.0)
            .width_range(200.0..=340.0)
            .frame(panel_frame())
            .show(ctx, |ui| {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("命令列表").color(MUTED).size(12.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_sized([56.0, 28.0], egui::Button::new("添加"))
                            .clicked()
                        {
                            self.draft.commands.push(CommandConfig::default());
                            self.settings_index = self.draft.commands.len() - 1;
                        }
                    });
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let gap = 8.0;
                    let width = ((ui.available_width() - gap * 2.0) / 3.0).floor();
                    ui.spacing_mut().item_spacing.x = gap;
                    if ui
                        .add_enabled_ui(self.settings_index > 0, |ui| {
                            ui.add_sized([width, 28.0], egui::Button::new("上移"))
                        })
                        .inner
                        .clicked()
                    {
                        self.draft
                            .commands
                            .swap(self.settings_index, self.settings_index - 1);
                        self.settings_index -= 1;
                    }
                    if ui
                        .add_enabled_ui(self.settings_index + 1 < self.draft.commands.len(), |ui| {
                            ui.add_sized([width, 28.0], egui::Button::new("下移"))
                        })
                        .inner
                        .clicked()
                    {
                        self.draft
                            .commands
                            .swap(self.settings_index, self.settings_index + 1);
                        self.settings_index += 1;
                    }
                    if ui
                        .add_enabled_ui(!self.draft.commands.is_empty(), |ui| {
                            ui.add_sized([width, 28.0], egui::Button::new("删除"))
                        })
                        .inner
                        .clicked()
                        && self.settings_index < self.draft.commands.len()
                    {
                        self.draft.commands.remove(self.settings_index);
                        if self.settings_index >= self.draft.commands.len() {
                            self.settings_index = self.draft.commands.len().saturating_sub(1);
                        }
                    }
                });
                ui.add_space(10.0);
                ScrollArea::vertical().show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for (index, cmd) in self.draft.commands.iter().enumerate() {
                        let selected = self.settings_index == index;
                        let response = settings_row(ui, &cmd.name, selected, cmd.enabled);
                        if response.clicked() {
                            self.settings_index = index;
                        }
                    }
                });
            });

        egui::CentralPanel::default()
            .frame(content_frame())
            .show(ctx, |ui| {
                ScrollArea::vertical().show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.checkbox(&mut self.draft.auto_start, "打开程序后自动启动已启用的命令");
                    ui.add_space(16.0);
                    ui.separator();
                    ui.add_space(16.0);
                    if let Some(cmd) = self.draft.commands.get_mut(self.settings_index) {
                        ui.checkbox(&mut cmd.enabled, "启用这条命令");
                        ui.add_space(20.0);
                        labeled_edit(ui, "名称", &mut cmd.name);
                        labeled_edit(ui, "工作目录", &mut cmd.workdir);
                        labeled_multiline(ui, "启动前命令", &mut cmd.before);
                        labeled_multiline(ui, "启动命令", &mut cmd.command);
                        labeled_multiline(ui, "停止命令", &mut cmd.stop_command);
                        let mut delay = cmd.delay_ms.to_string();
                        labeled_edit(ui, "启动后等待（毫秒）", &mut delay);
                        if let Ok(value) = delay.parse() {
                            cmd.delay_ms = value;
                        }
                        ui.label(
                            RichText::new(
                                "工作目录留空时，使用程序所在目录。命令会在后台运行，不会弹出窗口。",
                            )
                            .color(MUTED)
                            .size(12.0),
                        );
                    } else {
                        ui.label(RichText::new("先在左侧添加一条命令。").color(MUTED));
                    }
                    if !self.settings_error.is_empty() {
                        ui.add_space(12.0);
                        ui.colored_label(Color32::from_rgb(248, 81, 73), &self.settings_error);
                    }
                });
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

        if self.keep_awake {
            let _ = set_keep_awake(true);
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
        let _ = set_keep_awake(false);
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

const MUTED: Color32 = Color32::from_rgb(154, 164, 172);
const ACCENT: Color32 = Color32::from_rgb(46, 160, 168);
const SELECTED: Color32 = Color32::from_rgb(32, 58, 68);
const PANEL: Color32 = Color32::from_rgb(22, 28, 34);
const CONTENT: Color32 = Color32::from_rgb(16, 20, 24);
const LOG_BG: Color32 = Color32::from_rgb(12, 16, 20);
const INPUT_BG: Color32 = Color32::from_rgb(28, 36, 44);

fn panel_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(PANEL)
        .inner_margin(egui::Margin::symmetric(12, 8))
}

fn content_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(CONTENT)
        .inner_margin(egui::Margin::symmetric(16, 12))
}

fn primary_button(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(label).color(Color32::WHITE)).fill(ACCENT),
    )
}

fn command_row(
    ui: &mut egui::Ui,
    name: &str,
    status: &str,
    selected: bool,
    enabled: bool,
) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 34.0), egui::Sense::click());
    paint_row_bg(ui, rect, selected, response.hovered());
    let dot_center = egui::pos2(rect.left() + 16.0, rect.center().y);
    ui.painter()
        .circle_filled(dot_center, 4.0, status_color(status));
    let text_color = if enabled {
        Color32::from_rgb(230, 234, 238)
    } else {
        MUTED
    };
    ui.painter().text(
        egui::pos2(rect.left() + 30.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        name,
        egui::FontId::proportional(14.0),
        text_color,
    );
    response.on_hover_text(status)
}

fn settings_row(ui: &mut egui::Ui, name: &str, selected: bool, enabled: bool) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 34.0), egui::Sense::click());
    paint_row_bg(ui, rect, selected, response.hovered());
    let text_color = if enabled {
        Color32::from_rgb(230, 234, 238)
    } else {
        MUTED
    };
    ui.painter().text(
        egui::pos2(rect.left() + 12.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        name,
        egui::FontId::proportional(14.0),
        text_color,
    );
    if !enabled {
        ui.painter().text(
            egui::pos2(rect.right() - 12.0, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            "停用",
            egui::FontId::proportional(12.0),
            MUTED,
        );
    }
    response
}

fn paint_row_bg(ui: &egui::Ui, rect: egui::Rect, selected: bool, hovered: bool) {
    let fill = if selected {
        SELECTED
    } else if hovered {
        Color32::from_rgb(28, 36, 44)
    } else {
        return;
    };
    ui.painter().rect_filled(rect, 8.0, fill);
}

fn status_color(status: &str) -> Color32 {
    match status {
        "运行中" | "启动中" => Color32::from_rgb(63, 185, 80),
        "失败" | "已退出" => Color32::from_rgb(248, 81, 73),
        _ => Color32::from_rgb(154, 154, 154),
    }
}

fn input_field(edit: egui::TextEdit<'_>) -> egui::TextEdit<'_> {
    edit.background_color(INPUT_BG)
        .margin(egui::Margin::symmetric(12, 8))
        .min_size(egui::vec2(0.0, 34.0))
}

fn chevron_button(ui: &mut egui::Ui, left: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(TOOLBAR_HEIGHT, TOOLBAR_HEIGHT),
        egui::Sense::click(),
    );
    let fill = if response.hovered() {
        Color32::from_rgb(36, 46, 54)
    } else {
        INPUT_BG
    };
    ui.painter().rect_filled(rect, 8.0, fill);
    ui.painter().rect_stroke(
        rect,
        8.0,
        egui::Stroke::new(1.0, Color32::from_rgb(58, 72, 82)),
        egui::StrokeKind::Inside,
    );
    paint_chevron(ui.painter(), rect, left, Color32::from_rgb(220, 226, 230));
    response
}

fn floating_copy_button(ui: &mut egui::Ui, panel: egui::Rect, enabled: bool) -> egui::Response {
    let size = egui::vec2(26.0, 26.0);
    let rect = egui::Rect::from_min_size(
        egui::pos2(panel.right() - size.x - 16.0, panel.top() + 8.0),
        size,
    );
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let response = ui.interact(rect, ui.id().with("copy_all_logs"), sense);
    let hovered = enabled && (response.hovered() || response.is_pointer_button_down_on());
    let fill = if hovered {
        Color32::from_rgba_unmultiplied(40, 52, 62, 170)
    } else {
        Color32::TRANSPARENT
    };
    if hovered {
        ui.painter().rect_filled(rect, 7.0, fill);
    }
    let icon = if !enabled {
        Color32::from_rgba_unmultiplied(154, 164, 172, 90)
    } else if hovered {
        Color32::from_rgb(220, 226, 230)
    } else {
        Color32::from_rgba_unmultiplied(154, 164, 172, 150)
    };
    let mask = if hovered { fill } else { LOG_BG };
    paint_copy_icon(ui.painter(), rect, mask, icon);
    response.on_hover_text(if enabled {
        "复制全部"
    } else {
        "当前没有可复制的日志"
    })
}

fn paint_copy_icon(painter: &egui::Painter, rect: egui::Rect, fill: Color32, color: Color32) {
    let stroke = egui::Stroke::new(1.4, color);
    let back = egui::Rect::from_center_size(
        rect.center() + egui::vec2(-2.2, -2.2),
        egui::vec2(10.0, 12.0),
    );
    let front =
        egui::Rect::from_center_size(rect.center() + egui::vec2(2.2, 2.2), egui::vec2(10.0, 12.0));
    painter.rect_stroke(back, 2.0, stroke, egui::StrokeKind::Inside);
    painter.rect_filled(front, 2.0, fill);
    painter.rect_stroke(front, 2.0, stroke, egui::StrokeKind::Inside);
}

fn paint_chevron(painter: &egui::Painter, rect: egui::Rect, left: bool, color: Color32) {
    let cx = rect.center().x;
    let cy = rect.center().y;
    let dir = if left { -1.0 } else { 1.0 };
    let points = [
        egui::pos2(cx - dir * 3.0, cy - 5.0),
        egui::pos2(cx + dir * 3.0, cy),
        egui::pos2(cx - dir * 3.0, cy + 5.0),
    ];
    painter.line_segment([points[0], points[1]], egui::Stroke::new(1.6, color));
    painter.line_segment([points[1], points[2]], egui::Stroke::new(1.6, color));
}

fn labeled_edit(ui: &mut egui::Ui, label: &str, value: &mut String) {
    ui.label(RichText::new(label).color(MUTED).size(12.0));
    ui.add_space(6.0);
    ui.add(input_field(
        egui::TextEdit::singleline(value).desired_width(f32::INFINITY),
    ));
    ui.add_space(20.0);
}

fn labeled_multiline(ui: &mut egui::Ui, label: &str, value: &mut String) {
    ui.label(RichText::new(label).color(MUTED).size(12.0));
    ui.add_space(6.0);
    ui.add(input_field(
        egui::TextEdit::multiline(value)
            .desired_width(f32::INFINITY)
            .desired_rows(3),
    ));
    ui.add_space(20.0);
}

fn status_dot(ui: &mut egui::Ui, status: &str) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter()
        .circle_filled(rect.center(), 4.0, status_color(status));
}

fn join_logs(logs: &VecDeque<String>) -> String {
    let mut out = String::new();
    for (index, line) in logs.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        out.push_str(line);
    }
    out
}

fn chars_eq_ignore_case(left: char, right: char) -> bool {
    left == right || left.to_lowercase().eq(right.to_lowercase())
}

fn find_log_matches(text: &str, query: &str) -> Vec<(usize, usize)> {
    let query_chars: Vec<char> = query.chars().collect();
    if query_chars.is_empty() || text.is_empty() {
        return Vec::new();
    }
    let haystack: Vec<(usize, char)> = text.char_indices().collect();
    if haystack.len() < query_chars.len() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    let mut index = 0;
    while index + query_chars.len() <= haystack.len() {
        let matched = query_chars.iter().enumerate().all(|(offset, query_char)| {
            chars_eq_ignore_case(haystack[index + offset].1, *query_char)
        });
        if matched {
            let start = haystack[index].0;
            let end = haystack
                .get(index + query_chars.len())
                .map(|(byte, _)| *byte)
                .unwrap_or(text.len());
            matches.push((start, end));
            index += query_chars.len();
        } else {
            index += 1;
        }
    }
    matches
}

fn line_index_at(text: &str, byte_index: usize) -> usize {
    text.get(..byte_index)
        .unwrap_or(text)
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count()
}

fn log_layout_job(
    text: &str,
    matches: &[(usize, usize)],
    current: Option<(usize, usize)>,
    text_color: Color32,
) -> egui::text::LayoutJob {
    let font = egui::FontId::monospace(13.5);
    let normal = egui::TextFormat {
        font_id: font.clone(),
        color: text_color,
        line_height: Some(LOG_ROW_HEIGHT),
        ..Default::default()
    };
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = f32::INFINITY;
    if text.is_empty() {
        return job;
    }
    if matches.is_empty() {
        job.append(text, 0.0, normal);
        return job;
    }
    let mut cursor = 0;
    for &(start, end) in matches {
        if start > cursor {
            job.append(&text[cursor..start], 0.0, normal.clone());
        }
        let is_current = current == Some((start, end));
        job.append(
            &text[start..end],
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color: if is_current {
                    Color32::from_rgb(12, 16, 20)
                } else {
                    text_color
                },
                background: if is_current {
                    ACCENT
                } else {
                    Color32::from_rgb(92, 74, 22)
                },
                line_height: Some(LOG_ROW_HEIGHT),
                ..Default::default()
            },
        );
        cursor = end;
    }
    if cursor < text.len() {
        job.append(&text[cursor..], 0.0, normal);
    }
    job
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
    style.spacing.button_padding = egui::vec2(12.0, 6.0);
    style.spacing.window_margin = egui::Margin::same(12);
    style.interaction.selectable_labels = false;
    ctx.set_style(style);

    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = PANEL;
    visuals.window_fill = PANEL;
    visuals.extreme_bg_color = INPUT_BG;
    visuals.faint_bg_color = Color32::from_rgb(28, 36, 44);
    visuals.widgets.inactive.bg_fill = INPUT_BG;
    visuals.widgets.inactive.weak_bg_fill = INPUT_BG;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, Color32::from_rgb(58, 72, 82));
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(36, 46, 54);
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, ACCENT);
    visuals.widgets.active.bg_fill = Color32::from_rgb(36, 46, 54);
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, ACCENT);
    visuals.widgets.inactive.corner_radius = 6.0.into();
    visuals.widgets.hovered.corner_radius = 6.0.into();
    visuals.widgets.active.corner_radius = 6.0.into();
    visuals.widgets.open.corner_radius = 6.0.into();
    visuals.selection.bg_fill = SELECTED;
    visuals.hyperlink_color = ACCENT;
    ctx.set_visuals(visuals);
}

fn set_keep_awake(enabled: bool) -> bool {
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
    const ES_CONTINUOUS: u32 = 0x8000_0000;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(es_flags: u32) -> u32;
    }
    let flags = if enabled {
        ES_CONTINUOUS | ES_SYSTEM_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    unsafe { SetThreadExecutionState(flags) != 0 }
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
    fn keep_awake_can_be_toggled() {
        assert!(set_keep_awake(true));
        assert!(set_keep_awake(false));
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

    #[test]
    fn joins_log_lines_for_copy() {
        let mut runtime = RuntimeCmd::new();
        runtime.push_log("alpha".into());
        runtime.push_log("beta".into());
        assert_eq!(join_logs(&runtime.logs), "alpha\nbeta");
    }

    #[test]
    fn finds_log_matches_ignoring_ascii_case() {
        let text = "Error: disk full\nok\nerror again";
        assert_eq!(find_log_matches(text, "error"), vec![(0, 5), (20, 25)]);
        assert_eq!(find_log_matches(text, "DISK"), vec![(7, 11)]);
        assert!(find_log_matches(text, "missing").is_empty());
        assert!(find_log_matches(text, "").is_empty());
    }

    #[test]
    fn finds_cjk_log_matches() {
        let text = "启动完成\n正在启动服务";
        let matches = find_log_matches(text, "启动");
        assert_eq!(matches.len(), 2);
        assert_eq!(&text[matches[0].0..matches[0].1], "启动");
        assert_eq!(&text[matches[1].0..matches[1].1], "启动");
        assert_eq!(line_index_at(text, matches[1].0), 1);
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
    let mutex_name = wide(&format!(
        "Local\\Harbor.{}",
        exe.replace(['\\', '/', ':'], "_")
    ));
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
