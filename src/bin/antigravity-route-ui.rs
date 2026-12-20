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
        config::{Config, split_http_proxy},
        relay::Reporter,
        session::{self, LaunchOptions},
        system_proxy,
    };
    use eframe::egui::{
        self, Button, Color32, Context, FontDefinitions, FontFamily, Frame, Layout, Margin,
        RichText, ScrollArea, Stroke, TextEdit, Ui, ViewportCommand,
    };
    use tokio::sync::oneshot;

    const BACKGROUND: Color32 = Color32::from_rgb(15, 20, 29);
    const PANEL: Color32 = Color32::from_rgb(22, 29, 42);
    const PANEL_ALT: Color32 = Color32::from_rgb(17, 23, 34);
    const BORDER: Color32 = Color32::from_rgb(38, 50, 68);
    const BORDER_STRONG: Color32 = Color32::from_rgb(56, 73, 99);
    const TEXT: Color32 = Color32::from_rgb(238, 242, 247);
    const MUTED: Color32 = Color32::from_rgb(154, 168, 190);
    const DIM: Color32 = Color32::from_rgb(110, 126, 150);
    const BLUE: Color32 = Color32::from_rgb(78, 161, 255);
    const BLUE_DARK: Color32 = Color32::from_rgb(8, 22, 41);
    const GREEN: Color32 = Color32::from_rgb(62, 213, 152);
    const AMBER: Color32 = Color32::from_rgb(245, 183, 73);
    const RED: Color32 = Color32::from_rgb(248, 113, 113);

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
        hide_passwords: bool,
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
                hide_passwords: false,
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

        fn host_count(&self) -> usize {
            self.hosts_text
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .count()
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
                Operation::Demo => "Тест отказа",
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
                self.status = "Останавливаю";
                self.status_color = AMBER;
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
                    self.status = "Сохранено";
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
                        "Прокси восстановлен"
                    } else {
                        "Настройки чисты"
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
                                self.status = "Готово";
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

        fn header(&self, ui: &mut Ui) {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Antigravity Route")
                                .size(26.0)
                                .strong()
                                .color(TEXT),
                        );
                        badge(ui, concat!("v", env!("CARGO_PKG_VERSION")), DIM);
                    });
                    ui.label(
                        RichText::new("Локальная маршрутизация HTTPS с резервированием")
                            .size(13.0)
                            .color(MUTED),
                    );
                });
                ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                    status_pill(ui, self.status, self.status_color);
                });
            });
        }

        fn routes_card(&mut self, ui: &mut Ui, busy: bool, can_start: bool) {
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Маршруты").size(17.0).strong().color(TEXT));
                    ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(!busy, Button::new("Сохранить"))
                            .on_hover_text("Записать настройки в routes.json")
                            .clicked()
                        {
                            self.save_routes();
                        }
                        if ui
                            .add_enabled(!busy, Button::new("⇄ Поменять"))
                            .on_hover_text("Поменять местами основной и резервный маршруты")
                            .clicked()
                        {
                            std::mem::swap(&mut self.primary, &mut self.backup);
                        }
                        let mask_label = if self.hide_passwords {
                            "Показать"
                        } else {
                            "Скрыть"
                        };
                        if ui
                            .add(Button::new(mask_label))
                            .on_hover_text("Скрыть или показать содержимое полей маршрутов")
                            .clicked()
                        {
                            self.hide_passwords = !self.hide_passwords;
                        }
                    });
                });
                ui.add_space(8.0);

                ui.add_enabled_ui(!busy, |ui| {
                    ui.columns(2, |cols| {
                        route_box(
                            &mut cols[0],
                            "Основной маршрут",
                            &mut self.primary,
                            "user:pass@host:port или socks5://...",
                            self.hide_passwords,
                        );
                        route_box(
                            &mut cols[1],
                            "Резервный маршрут",
                            &mut self.backup,
                            "direct или второй прокси",
                            self.hide_passwords,
                        );
                    });

                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Форматы:").small().color(DIM));
                        ui.label(RichText::new("host:port").small().monospace().color(MUTED));
                        ui.label(RichText::new("·").small().color(DIM));
                        ui.label(
                            RichText::new("user:pass@host:port")
                                .small()
                                .monospace()
                                .color(MUTED),
                        );
                        ui.label(RichText::new("·").small().color(DIM));
                        ui.label(
                            RichText::new("socks5://host:port")
                                .small()
                                .monospace()
                                .color(MUTED),
                        );
                        ui.label(RichText::new("·").small().color(DIM));
                        ui.label(RichText::new("direct").small().monospace().color(MUTED));
                    });

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        ui.checkbox(
                            &mut self.windows_proxy,
                            RichText::new("Системный HTTPS-прокси Windows").color(TEXT),
                        );
                        ui.label(
                            RichText::new("действует только на время сеанса")
                                .small()
                                .color(DIM),
                        );
                    });

                    ui.add_space(4.0);
                    let header_title = format!(
                        "Дополнительные настройки · {} доменов · {} с",
                        self.host_count(),
                        self.timeout_input.trim()
                    );
                    egui::CollapsingHeader::new(RichText::new(header_title).color(MUTED))
                        .show(ui, |ui| {
                            ui.add_space(4.0);
                            ui.columns(2, |cols| {
                                text_field(
                                    &mut cols[0],
                                    "Тайм-аут попытки (сек)",
                                    &mut self.timeout_input,
                                    "1–60",
                                );
                                text_field(
                                    &mut cols[1],
                                    "Проверочный домен (check_host)",
                                    &mut self.check_host,
                                    "antigravity.google",
                                );
                            });
                            ui.add_space(4.0);
                            text_field(
                                ui,
                                "Путь к Antigravity.exe (пусто — автопоиск)",
                                &mut self.app_path,
                                "C:\\...\\Antigravity.exe",
                            );
                            ui.add_space(4.0);
                            let label =
                                ui.label(RichText::new("Разрешённые домены (hosts)").strong());
                            ui.add(
                                TextEdit::multiline(&mut self.hosts_text)
                                    .font(egui::TextStyle::Monospace)
                                    .desired_rows(4)
                                    .desired_width(ui.available_width()),
                            )
                            .labelled_by(label.id);
                        });
                });

                let _ = can_start;
            });
        }

        fn actions_bar(&mut self, ctx: &Context, ui: &mut Ui, can_start: bool) {
            ui.horizontal_wrapped(|ui| {
                let start_button = Button::new(
                    RichText::new("  Запустить Antigravity  ")
                        .color(BLUE_DARK)
                        .strong(),
                )
                .fill(BLUE)
                .corner_radius(7);
                if ui.add_enabled(can_start, start_button).clicked() {
                    self.start(ctx, Operation::Launch);
                }

                let check_button = Button::new(RichText::new("Проверить маршруты").strong())
                    .corner_radius(7);
                if ui.add_enabled(can_start, check_button).clicked() {
                    self.start(ctx, Operation::Check);
                }

                let demo_button = Button::new("Тест отказа").corner_radius(7);
                if ui
                    .add_enabled(can_start, demo_button)
                    .on_hover_text(
                        "Запускает Antigravity с недоступным основным и встроенным резервным HTTP-прокси.",
                    )
                    .clicked()
                {
                    self.start(ctx, Operation::Demo);
                }

                let stoppable = self
                    .worker
                    .as_ref()
                    .is_some_and(|worker| worker.stop.is_some());
                let stop_button = if stoppable {
                    Button::new(RichText::new("Остановить").color(RED).strong())
                        .fill(RED.linear_multiply(0.14))
                        .stroke(Stroke::new(1.0_f32, RED.linear_multiply(0.5)))
                        .corner_radius(7)
                } else {
                    Button::new("Остановить").corner_radius(7)
                };
                if ui.add_enabled(stoppable, stop_button).clicked() {
                    self.stop();
                }
            });
        }

        fn journal_card(&mut self, ctx: &Context, ui: &mut Ui, busy: bool) {
            card().show(ui, |ui| {
                ui.set_min_size(egui::vec2(
                    ui.available_width(),
                    ui.available_height().max(150.0),
                ));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Журнал маршрутов")
                            .size(17.0)
                            .strong()
                            .color(TEXT),
                    );
                    if !self.journal.is_empty() {
                        badge(ui, &format!("{}", self.journal.len()), DIM);
                    }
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
                            .add_enabled(!busy, Button::new("Восстановить прокси"))
                            .on_hover_text("Вернуть системные настройки HTTPS-прокси Windows")
                            .clicked()
                        {
                            self.restore();
                        }
                    });
                });
                ui.add_space(6.0);

                Frame::new()
                    .fill(PANEL_ALT)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(7)
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_min_size(egui::vec2(
                            ui.available_width(),
                            ui.available_height().max(110.0),
                        ));
                        ScrollArea::vertical()
                            .stick_to_bottom(true)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                if self.journal.is_empty() {
                                    ui.label(
                                        RichText::new(
                                            "Здесь появятся результаты проверки маршрутов, DNS и переключений.",
                                        )
                                        .color(DIM),
                                    );
                                }
                                for line in &self.journal {
                                    let color = log_line_color(line);
                                    ui.label(
                                        RichText::new(line)
                                            .monospace()
                                            .size(12.5)
                                            .color(color),
                                    );
                                }
                            });
                    });
            });
        }

        fn dashboard(&mut self, ctx: &Context, ui: &mut Ui) {
            let busy = self.worker.is_some();
            let can_start = !busy && self.config.is_some();

            self.header(ui);
            ui.add_space(16.0);
            self.routes_card(ui, busy, can_start);
            ui.add_space(12.0);
            self.actions_bar(ctx, ui, can_start);
            ui.add_space(12.0);
            self.journal_card(ctx, ui, busy);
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
                .frame(Frame::new().fill(BACKGROUND).inner_margin(Margin::same(22)))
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

    fn route_kind_badge(value: &str) -> (&'static str, Color32) {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            ("ПУСТО", DIM)
        } else if trimmed.eq_ignore_ascii_case("direct") {
            ("DIRECT", GREEN)
        } else if trimmed.starts_with("socks5://") || trimmed.starts_with("SOCKS5://") {
            ("SOCKS5", AMBER)
        } else if let Some((_, auth)) = split_http_proxy(trimmed) {
            if auth.is_some() {
                ("HTTP+AUTH", BLUE)
            } else {
                ("HTTP", BLUE)
            }
        } else {
            ("ПРОВЕРЬТЕ", RED)
        }
    }

    fn log_line_color(line: &str) -> Color32 {
        let lower = line.to_lowercase();
        if lower.contains("ошибка")
            || lower.contains("10061")
            || lower.contains("ни один маршрут")
            || lower.contains("exit code: 1")
            || lower.contains("http 5")
        {
            RED
        } else if lower.contains("тайм-аут")
            || lower.contains("отклонён")
            || lower.contains("http 403")
            || lower.contains("http 429")
            || lower.contains("остановлен")
        {
            AMBER
        } else if lower.contains("открыт")
            || lower.contains("http 200")
            || lower.contains("http 204")
            || lower.contains("http 301")
            || lower.contains("http 302")
            || lower.contains("доступно маршрутов")
            || lower.contains("восстановлен")
            || lower.contains("сохранено")
            || lower.contains("запущен")
        {
            GREEN
        } else if lower.contains("системный dns:") || lower.contains("pac:") {
            BLUE
        } else {
            MUTED
        }
    }

    fn badge(ui: &mut Ui, text: &str, color: Color32) {
        Frame::new()
            .fill(color.linear_multiply(0.14))
            .stroke(Stroke::new(1.0_f32, color.linear_multiply(0.35)))
            .corner_radius(5)
            .inner_margin(Margin::symmetric(6, 2))
            .show(ui, |ui| {
                ui.label(RichText::new(text).size(10.5).strong().color(color));
            });
    }

    fn status_pill(ui: &mut Ui, text: &str, color: Color32) {
        Frame::new()
            .fill(color.linear_multiply(0.14))
            .stroke(Stroke::new(1.0_f32, color.linear_multiply(0.4)))
            .corner_radius(255)
            .inner_margin(Margin::symmetric(12, 6))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let (dot, _) =
                        ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                    ui.painter().circle_filled(dot.center(), 4.0, color);
                    ui.label(RichText::new(text).size(12.5).strong().color(color));
                });
            });
    }

    fn card() -> Frame {
        Frame::new()
            .fill(PANEL)
            .stroke(Stroke::new(1.0_f32, BORDER))
            .corner_radius(10)
            .inner_margin(Margin::same(16))
    }

    fn route_box(
        ui: &mut Ui,
        label_text: &str,
        value: &mut String,
        hint: &str,
        password: bool,
    ) {
        let (kind, kind_color) = route_kind_badge(value);
        ui.horizontal(|ui| {
            ui.label(RichText::new(label_text).strong().color(TEXT));
            ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                badge(ui, kind, kind_color);
            });
        });
        ui.add_space(2.0);
        ui.add(
            TextEdit::singleline(value)
                .password(password)
                .font(egui::TextStyle::Monospace)
                .hint_text(hint)
                .margin(egui::vec2(10.0, 8.0))
                .desired_width(ui.available_width()),
        );
    }

    fn text_field(ui: &mut Ui, label: &str, value: &mut String, hint: &str) {
        let label = ui.label(RichText::new(label).strong().color(TEXT));
        ui.add(
            TextEdit::singleline(value)
                .hint_text(hint)
                .margin(egui::vec2(8.0, 6.0))
                .desired_width(ui.available_width()),
        )
        .labelled_by(label.id);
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

    fn install_fonts(ctx: &Context) {
        let Some(windows) = std::env::var_os("SystemRoot") else {
            return;
        };
        let fonts_dir = PathBuf::from(windows).join("Fonts");
        let mut fonts = FontDefinitions::default();
        if let Ok(ui_font) = std::fs::read(fonts_dir.join("segoeui.ttf")) {
            let name = "Segoe UI".to_owned();
            fonts
                .font_data
                .insert(name.clone(), egui::FontData::from_owned(ui_font).into());
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, name);
        }
        if let Ok(mono_font) = std::fs::read(fonts_dir.join("consola.ttf")) {
            let name = "Consolas".to_owned();
            fonts
                .font_data
                .insert(name.clone(), egui::FontData::from_owned(mono_font).into());
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .insert(0, name);
        }
        ctx.set_fonts(fonts);
    }

    pub fn run() -> eframe::Result {
        let options = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([920.0, 680.0])
                .with_min_inner_size([720.0, 560.0]),
            ..Default::default()
        };
        eframe::run_native(
            "Antigravity Route",
            options,
            Box::new(|creation| {
                let ctx = &creation.egui_ctx;
                let mut style = (*ctx.style()).clone();
                let mut visuals = egui::Visuals::dark();
                visuals.override_text_color = Some(TEXT);
                visuals.panel_fill = BACKGROUND;
                visuals.extreme_bg_color = PANEL_ALT;
                visuals.selection.bg_fill = BLUE.linear_multiply(0.32);
                visuals.selection.stroke = Stroke::new(1.0_f32, BLUE);
                visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
                visuals.widgets.inactive.bg_fill = Color32::from_rgb(31, 41, 58);
                visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
                visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(6);
                visuals.widgets.hovered.bg_fill = Color32::from_rgb(41, 55, 78);
                visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, BORDER_STRONG);
                visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(6);
                visuals.widgets.active.bg_fill = Color32::from_rgb(49, 66, 94);
                visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, BLUE);
                visuals.widgets.active.corner_radius = egui::CornerRadius::same(6);
                style.visuals = visuals;
                style.spacing.item_spacing = egui::vec2(10.0, 8.0);
                style.spacing.button_padding = egui::vec2(12.0, 7.0);
                ctx.set_style(style);

                install_fonts(ctx);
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
