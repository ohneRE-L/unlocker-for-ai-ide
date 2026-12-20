#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod desktop {
    use std::{
        collections::VecDeque,
        io,
        path::PathBuf,
        sync::{Arc, mpsc},
        thread,
    };

    use antigravity_route::{
        config::Config,
        relay::Reporter,
        session::{self, LaunchOptions},
        system_proxy,
    };
    use eframe::egui::{
        self, Button, Color32, Context, FontDefinitions, FontFamily, Frame, Layout, Margin,
        RichText, ScrollArea, Stroke, TextEdit, Ui, ViewportCommand,
    };
    use tokio::sync::oneshot;

    const BACKGROUND: Color32 = Color32::from_rgb(16, 23, 36);
    const PANEL: Color32 = Color32::from_rgb(25, 35, 53);
    const BORDER: Color32 = Color32::from_rgb(56, 71, 94);
    const TEXT: Color32 = Color32::from_rgb(238, 243, 251);
    const MUTED: Color32 = Color32::from_rgb(177, 192, 214);
    const BLUE: Color32 = Color32::from_rgb(104, 173, 255);
    const GREEN: Color32 = Color32::from_rgb(125, 225, 175);
    const RED: Color32 = Color32::from_rgb(255, 164, 167);

    #[derive(Clone, Copy)]
    enum Operation {
        Launch,
        Check,
        Demo,
    }

    enum Update {
        Line(String),
        Finished(Result<(), String>),
    }

    struct Worker {
        stop: Option<oneshot::Sender<()>>,
        thread: thread::JoinHandle<()>,
    }

    impl Worker {
        fn request_stop(&mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
        }
    }

    struct Desktop {
        config: Option<Config>,
        config_path: Option<PathBuf>,
        primary: String,
        backup: String,
        timeout_input: String,
        app_path: String,
        hosts_text: String,
        check_host: String,
        windows_proxy: bool,
        status: &'static str,
        status_color: Color32,
        journal: VecDeque<String>,
        worker: Option<Worker>,
        sender: mpsc::Sender<Update>,
        receiver: mpsc::Receiver<Update>,
        closing: bool,
    }

    impl Desktop {
        fn new() -> Self {
            let config = load_config();
            let (sender, receiver) = mpsc::channel();
            let mut app = Self {
                config: None,
                config_path: std::env::current_exe()
                    .ok()
                    .map(|path| path.with_file_name("routes.json")),
                primary: String::new(),
                backup: String::new(),
                timeout_input: "5".to_owned(),
                app_path: String::new(),
                hosts_text: String::new(),
                check_host: String::new(),
                windows_proxy: true,
                status: "Готов к запуску",
                status_color: GREEN,
                journal: VecDeque::new(),
                worker: None,
                sender,
                receiver,
                closing: false,
            };
            match config {
                Ok(config) => {
                    let mut routes = config.routes.iter();
                    app.primary = routes.next().map_or_else(String::new, |route| route.label());
                    app.backup = routes.next().map_or_else(String::new, |route| route.label());
                    app.timeout_input = config.timeout_seconds.to_string();
                    app.hosts_text = config
                        .hosts
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n");
                    app.check_host = config.check_host.clone();
                    app.config = Some(config);
                }
                Err(error) => app.show_error(format!("Не удалось прочитать routes.json. {error}")),
            }
            app
        }

        fn build_config(&self) -> io::Result<Config> {
            let mut config = self
                .config
                .clone()
                .ok_or_else(|| io::Error::other("Конфигурация не загружена."))?;
            config.timeout_seconds = self.timeout_input.trim().parse::<u64>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Укажите timeout_seconds от 1 до 60.",
                )
            })?;
            config.hosts = self
                .hosts_text
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect();
            config.check_host = self.check_host.trim().to_owned();
            config.with_route_fields(&self.primary, &self.backup)
        }

        fn start(&mut self, ctx: &Context, operation: Operation) {
            let Some(base_config) = self.config.clone() else {
                return;
            };
            let config = match operation {
                Operation::Demo => Ok(base_config),
                _ => self.build_config(),
            };
            let config = match config {
                Ok(config) => Arc::new(config),
                Err(error) => {
                    self.show_error(error.to_string());
                    return;
                }
            };
            self.journal.clear();
            self.status = match operation {
                Operation::Launch => "Запускаю Antigravity",
                Operation::Check => "Проверяю маршруты",
                Operation::Demo => "Готовлю тест отказа",
            };
            self.status_color = BLUE;
            let (stop, cancel) = oneshot::channel();
            let sender = self.sender.clone();
            let ctx = ctx.clone();
            let windows_proxy = self.windows_proxy;
            let app_override =
                (!self.app_path.trim().is_empty()).then(|| PathBuf::from(self.app_path.trim()));
            let thread = thread::spawn(move || {
                let log_sender = sender.clone();
                let log_ctx = ctx.clone();
                let report: Reporter = Arc::new(move |line| {
                    let _ = log_sender.send(Update::Line(line));
                    log_ctx.request_repaint();
                });
                let result = run_operation(
                    operation,
                    config,
                    app_override,
                    windows_proxy,
                    report,
                    cancel,
                );
                let _ = sender.send(Update::Finished(result));
                ctx.request_repaint();
            });
            self.worker = Some(Worker {
                stop: Some(stop),
                thread,
            });
        }

        fn stop(&mut self) {
            if let Some(worker) = &mut self.worker {
                worker.request_stop();
                self.status = "Останавливаю прокси";
                self.status_color = BLUE;
            }
        }

        fn save_routes(&mut self) {
            let Some(path) = self.config_path.clone() else {
                self.show_error("Не удалось определить путь к routes.json.".into());
                return;
            };
            let updated = match self.build_config() {
                Ok(config) => config,
                Err(error) => {
                    self.show_error(error.to_string());
                    return;
                }
            };
            match updated.save(&path) {
                Ok(()) => {
                    self.config = Some(updated);
                    self.status = "Маршруты сохранены";
                    self.status_color = GREEN;
                    self.log(format!("Сохранено в {}", path.display()));
                }
                Err(error) => self.show_error(format!("Не удалось сохранить routes.json. {error}")),
            }
        }

        fn restore(&mut self) {
            match system_proxy::recover() {
                Ok(restored) => {
                    self.status = if restored {
                        "Прокси Windows восстановлен"
                    } else {
                        "Восстанавливать нечего"
                    };
                    self.status_color = GREEN;
                    self.log(if restored {
                        "Применены сохранённые настройки Windows.".into()
                    } else {
                        "Незавершённых сеансов системного прокси нет.".into()
                    });
                }
                Err(error) => self.show_error(error.to_string()),
            }
        }

        fn poll_worker(&mut self) {
            while let Ok(update) = self.receiver.try_recv() {
                match update {
                    Update::Line(line) => {
                        if line.starts_with("Antigravity запущен.")
                            && self
                                .worker
                                .as_ref()
                                .is_some_and(|worker| worker.stop.is_some())
                        {
                            self.status = "Antigravity запущен";
                            self.status_color = GREEN;
                        }
                        self.log(line);
                    }
                    Update::Finished(result) => {
                        if let Some(worker) = self.worker.take() {
                            let _ = worker.thread.join();
                        }
                        match result {
                            Ok(()) => {
                                self.status = "Завершено";
                                self.status_color = GREEN;
                            }
                            Err(error) => self.show_error(error),
                        }
                    }
                }
            }
        }

        fn show_error(&mut self, error: String) {
            self.status = "Ошибка";
            self.status_color = RED;
            self.log(error);
        }

        fn log(&mut self, line: String) {
            if self.journal.len() == 240 {
                self.journal.pop_front();
            }
            self.journal.push_back(line);
        }

        fn dashboard(&mut self, ctx: &Context, ui: &mut Ui) {
            let busy = self.worker.is_some();
            let can_start = !busy && self.config.is_some();
            ui.horizontal(|ui| {
                ui.label(RichText::new("Antigravity Route").size(30.0).strong());
                ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                    let (dot, _) =
                        ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                    ui.painter()
                        .circle_filled(dot.center(), 4.0, self.status_color);
                    ui.label(RichText::new(self.status).color(self.status_color));
                });
            });
            ui.label(RichText::new("Основной и резервный прокси для Antigravity").color(MUTED));
            ui.add_space(16.0);

            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("Маршруты").size(19.0).strong());
                ui.add_space(6.0);
                ui.add_enabled_ui(!busy, |ui| {
                    ui.columns(2, |cols| {
                        route_field(
                            &mut cols[0],
                            "Основной",
                            &mut self.primary,
                            "user:pass@host:port, socks5://host:port или direct",
                        );
                        route_field(
                            &mut cols[1],
                            "Резервный",
                            &mut self.backup,
                            "user:pass@host:port, socks5://host:port или direct",
                        );
                    });
                    ui.label(
                        RichText::new(
                            "Поддерживаются HTTP-прокси (host:port или user:pass@host:port), SOCKS5 (socks5://host:port) и direct.",
                        )
                        .color(MUTED),
                    );
                    ui.add_space(6.0);
                    egui::CollapsingHeader::new("Дополнительные настройки").show(ui, |ui| {
                        ui.columns(2, |cols| {
                            route_field(
                                &mut cols[0],
                                "Тайм-аут попытки (сек)",
                                &mut self.timeout_input,
                                "1–60",
                            );
                            route_field(
                                &mut cols[1],
                                "Проверочный домен (check_host)",
                                &mut self.check_host,
                                "antigravity.google",
                            );
                        });
                        route_field(
                            ui,
                            "Путь к Antigravity.exe (пусто — автопоиск)",
                            &mut self.app_path,
                            "C:\\...\\Antigravity.exe",
                        );
                        let label = ui.label(RichText::new("Разрешённые домены (hosts)").strong());
                        ui.add(
                            TextEdit::multiline(&mut self.hosts_text)
                                .desired_rows(4)
                                .desired_width(ui.available_width()),
                        )
                        .labelled_by(label.id);
                    });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.checkbox(
                            &mut self.windows_proxy,
                            "Использовать системный HTTPS-прокси Windows",
                        );
                        ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_enabled(can_start, Button::new("Сохранить маршруты"))
                                .clicked()
                            {
                                self.save_routes();
                            }
                        });
                    });
                });
                ui.label(
                    RichText::new("Системный режим действует на время сеанса и может затронуть другие приложения.")
                        .small()
                        .color(MUTED),
                );
            });
            ui.add_space(13.0);

            ui.horizontal_wrapped(|ui| {
                let start_button = Button::new(
                    RichText::new("Запустить Antigravity")
                        .color(Color32::from_rgb(8, 24, 45))
                        .strong(),
                )
                .fill(BLUE);
                if ui.add_enabled(can_start, start_button).clicked() {
                    self.start(ctx, Operation::Launch);
                }
                if ui.add_enabled(can_start, Button::new("Проверить маршруты")).clicked() {
                    self.start(ctx, Operation::Check);
                }
                if ui
                    .add_enabled(can_start, Button::new("Тест отказа"))
                    .on_hover_text("Запускает Antigravity с недоступным основным и встроенным резервным HTTP-прокси.")
                    .clicked()
                {
                    self.start(ctx, Operation::Demo);
                }
                let stoppable = self.worker.as_ref().is_some_and(|worker| worker.stop.is_some());
                if ui.add_enabled(stoppable, Button::new("Остановить")).clicked() {
                    self.stop();
                }
            });

            ui.add_space(13.0);
            card().show(ui, |ui| {
                ui.set_min_size(egui::vec2(
                    ui.available_width(),
                    ui.available_height().max(108.0),
                ));
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Журнал маршрутов").size(19.0).strong());
                    ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(!self.journal.is_empty(), Button::new("Очистить"))
                            .clicked()
                        {
                            self.journal.clear();
                        }
                        if ui
                            .add_enabled(!self.journal.is_empty(), Button::new("Копировать"))
                            .clicked()
                        {
                            ctx.copy_text(
                                self.journal.iter().cloned().collect::<Vec<_>>().join("\n"),
                            );
                        }
                        if ui
                            .add_enabled(!busy, Button::new("Восстановить прокси Windows"))
                            .clicked()
                        {
                            self.restore();
                        }
                    });
                });
                ui.separator();
                ScrollArea::vertical().stick_to_bottom(true).show(ui, |ui| {
                    if self.journal.is_empty() {
                        ui.label(
                            RichText::new("Здесь появятся результаты проверки и переключения.")
                                .color(MUTED),
                        );
                    }
                    for line in &self.journal {
                        ui.label(RichText::new(line).color(MUTED));
                    }
                });
            });
        }
    }

    impl eframe::App for Desktop {
        fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
            self.poll_worker();
            if ctx.input(|input| input.viewport().close_requested()) && self.worker.is_some() {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                self.closing = true;
                self.stop();
            }
            if self.closing && self.worker.is_none() {
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            egui::CentralPanel::default()
                .frame(Frame::new().fill(BACKGROUND).inner_margin(Margin::same(23)))
                .show(ctx, |ui| self.dashboard(ctx, ui));
        }
    }

    impl Drop for Desktop {
        fn drop(&mut self) {
            if let Some(mut worker) = self.worker.take() {
                worker.request_stop();
                let _ = worker.thread.join();
            }
        }
    }

    fn load_config() -> io::Result<Config> {
        let path = std::env::current_exe()?.with_file_name("routes.json");
        match Config::load(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Config::parse(include_str!("../../routes.json"))
            }
            result => result,
        }
    }

    fn card() -> Frame {
        Frame::new()
            .fill(PANEL)
            .stroke(Stroke::new(1.0_f32, BORDER))
            .corner_radius(10)
            .inner_margin(Margin::same(16))
    }

    fn route_field(ui: &mut Ui, label: &str, value: &mut String, hint: &str) {
        let label = ui.label(RichText::new(label).strong());
        ui.add(
            TextEdit::singleline(value)
                .hint_text(hint)
                .desired_width(ui.available_width()),
        )
        .labelled_by(label.id);
    }

    fn run_operation(
        operation: Operation,
        config: Arc<Config>,
        app: Option<PathBuf>,
        windows_proxy: bool,
        report: Reporter,
        cancel: oneshot::Receiver<()>,
    ) -> Result<(), String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        runtime.block_on(async move {
            let stop = async {
                let _ = cancel.await;
            };
            match operation {
                Operation::Launch | Operation::Demo => {
                    let options = LaunchOptions {
                        app,
                        backend_proxy: true,
                        system_proxy: windows_proxy,
                        demo: matches!(operation, Operation::Demo),
                    };
                    session::launch(config, options, report, stop)
                        .await
                        .map_err(|error| error.to_string())
                }
                Operation::Check => {
                    tokio::select! {
                        result = session::check(config, report) => result.map_err(|error| error.to_string()),
                        _ = stop => Ok(()),
                    }
                }
            }
        })
    }

    pub fn run() -> eframe::Result {
        let options = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([850.0, 595.0])
                .with_min_inner_size([680.0, 525.0]),
            ..Default::default()
        };
        eframe::run_native(
            "Antigravity Route",
            options,
            Box::new(|creation| {
                let ctx = &creation.egui_ctx;
                let mut style = (*ctx.style()).clone();
                style.visuals = egui::Visuals::dark();
                style.visuals.override_text_color = Some(TEXT);
                style.visuals.extreme_bg_color = BACKGROUND;
                style.visuals.widgets.inactive.bg_fill = Color32::from_rgb(42, 57, 78);
                style.visuals.widgets.hovered.bg_fill = Color32::from_rgb(53, 71, 99);
                style.spacing.item_spacing = egui::vec2(10.0, 8.0);
                style.spacing.button_padding = egui::vec2(12.0, 8.0);
                ctx.set_style(style);

                if let Some(windows) = std::env::var_os("SystemRoot") {
                    let font_path = PathBuf::from(windows).join("Fonts").join("segoeui.ttf");
                    if let Ok(font) = std::fs::read(font_path) {
                        let mut fonts = FontDefinitions::default();
                        let name = "Segoe UI".to_owned();
                        fonts
                            .font_data
                            .insert(name.clone(), egui::FontData::from_owned(font).into());
                        fonts
                            .families
                            .entry(FontFamily::Proportional)
                            .or_default()
                            .insert(0, name);
                        ctx.set_fonts(fonts);
                    }
                }
                Ok(Box::new(Desktop::new()))
            }),
        )
    }
}

#[cfg(windows)]
fn main() -> eframe::Result {
    desktop::run()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("Графическое окно доступно в Windows.");
}
