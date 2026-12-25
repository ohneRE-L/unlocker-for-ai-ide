#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod desktop {
    use std::{
        collections::VecDeque,
        io,
        path::PathBuf,
        sync::{Arc, atomic::Ordering, mpsc},
        thread,
        time::{Duration, Instant},
    };

    use antigravity_route::{
        config::{Config, split_http_proxy, split_proxy_auth},
        profile::Profile,
        relay::{RelayStats, Reporter},
        session::{self, BACKGROUND_PROXY_PORT, ClientProfile, LaunchOptions},
        system_proxy::{self, Autostart},
    };
    use eframe::egui::{
        self, Button, Color32, Context, FontDefinitions, FontFamily, Frame, Layout, Margin,
        RichText, ScrollArea, Stroke, TextEdit, Ui, ViewportCommand,
    };
    use tokio::sync::{mpsc as async_mpsc, oneshot};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
    };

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
    const STATUS_FADE: Duration = Duration::from_millis(220);
    const COPY_FADE: Duration = Duration::from_millis(150);
    const COPY_NOTICE: Duration = Duration::from_millis(1400);

    #[derive(Clone, Copy)]
    enum Operation {
        Launch,
        Background,
        Check,
        Demo,
        FlushDns,
        CheckUpdate,
    }

    impl Operation {
        fn can_stop(self) -> bool {
            matches!(
                self,
                Self::Launch | Self::Background | Self::Check | Self::Demo
            )
        }
    }

    enum Update {
        Line(String),
        BackgroundReady,
        Finished(Result<(), String>),
    }

    struct WorkerUpdates {
        sender: mpsc::Sender<Update>,
        ctx: Context,
    }

    impl WorkerUpdates {
        fn send(&self, update: Update) {
            let _ = self.sender.send(update);
            self.ctx.request_repaint();
        }
    }

    struct Worker {
        operation: Operation,
        stop: Option<oneshot::Sender<()>>,
        launch_client: Option<async_mpsc::Sender<()>>,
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
        profile: Option<Profile>,
        routes: Vec<String>,
        client: ClientProfile,
        hide_passwords: bool,
        timeout_input: String,
        app_path: String,
        hosts_text: String,
        check_host: String,
        windows_proxy: bool,
        autostart: Autostart,
        status: &'static str,
        status_color: Color32,
        journal: VecDeque<String>,
        stats: Arc<RelayStats>,
        motion: bool,
        failover_number: Option<usize>,
        failover_at: Option<Instant>,
        copied_at: Option<Instant>,
        worker: Option<Worker>,
        sender: mpsc::Sender<Update>,
        receiver: mpsc::Receiver<Update>,
        closing: bool,
        background_ready: bool,
        minimize_on_ready: bool,
    }

    impl Desktop {
        fn new(motion: bool) -> Self {
            let profile = Profile::open(None);
            let (sender, receiver) = mpsc::channel();
            let mut app = Self {
                config: None,
                profile: None,
                routes: vec!["direct".to_owned()],
                client: ClientProfile::App,
                hide_passwords: false,
                timeout_input: "5".to_owned(),
                app_path: String::new(),
                hosts_text: String::new(),
                check_host: String::new(),
                windows_proxy: true,
                autostart: system_proxy::autostart(),
                status: "Готов к запуску",
                status_color: GREEN,
                journal: VecDeque::new(),
                stats: Arc::new(RelayStats::default()),
                motion,
                failover_number: None,
                failover_at: None,
                copied_at: None,
                worker: None,
                sender,
                receiver,
                closing: false,
                background_ready: false,
                minimize_on_ready: false,
            };
            match profile {
                Ok((profile, config)) => {
                    app.profile = Some(profile);
                    app.routes = config.routes.iter().map(|route| route.label()).collect();
                    if app.routes.is_empty() {
                        app.routes.push("direct".to_owned());
                    }
                    app.timeout_input = config.timeout_seconds.to_string();
                    app.hosts_text = config
                        .hosts
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n");
                    app.check_host = config.check_host.clone();
                    app.windows_proxy = config.system_proxy;
                    app.client = ClientProfile::parse_cli(&config.client).unwrap_or_default();
                    app.config = Some(config);
                }
                Err(error) => app.show_error(format!("Не удалось открыть настройки. {error}")),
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
            config.system_proxy = self.windows_proxy;
            config.client = self.client.cli_name().to_owned();
            config.with_routes(&self.routes)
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
                Operation::Demo | Operation::FlushDns | Operation::CheckUpdate => Ok(base_config),
                _ => self.build_config(),
            };
            let config = match config {
                Ok(config) => Arc::new(config),
                Err(error) => {
                    self.show_error(error.to_string());
                    return;
                }
            };
            if matches!(
                operation,
                Operation::Launch | Operation::Background | Operation::Check | Operation::Demo
            ) {
                self.journal.clear();
                self.stats = Arc::new(RelayStats::default());
                self.failover_number = None;
                self.failover_at = None;
                self.copied_at = None;
            }
            self.status = match operation {
                Operation::Launch => "Запускаю клиент",
                Operation::Background => "Включаю обход",
                Operation::Check => "Проверяю маршруты",
                Operation::Demo => "Тест отказа",
                Operation::FlushDns => "Сбрасываю DNS",
                Operation::CheckUpdate => "Проверяю обновления",
            };
            self.status_color = BLUE;
            let (stop, cancel) = oneshot::channel();
            let (launch_client, launch_requests) = async_mpsc::channel(1);
            let updates = Arc::new(WorkerUpdates {
                sender: self.sender.clone(),
                ctx: ctx.clone(),
            });
            let client = self.client;
            let windows_proxy = self.windows_proxy;
            let stats = Arc::clone(&self.stats);
            let app_override =
                (!self.app_path.trim().is_empty()).then(|| PathBuf::from(self.app_path.trim()));
            let thread = thread::spawn(move || {
                let log_updates = Arc::clone(&updates);
                let report: Reporter = Arc::new(move |line| {
                    log_updates.send(Update::Line(line));
                });
                let result = run_operation(
                    operation,
                    config,
                    client,
                    app_override,
                    windows_proxy,
                    stats,
                    report,
                    cancel,
                    launch_requests,
                    &updates,
                );
                updates.send(Update::Finished(result));
            });
            self.worker = Some(Worker {
                operation,
                stop: operation.can_stop().then_some(stop),
                launch_client: matches!(operation, Operation::Background).then_some(launch_client),
                thread,
            });
        }

        fn stop(&mut self) {
            if let Some(worker) = &mut self.worker
                && worker.stop.is_some()
            {
                worker.request_stop();
                self.status = "Останавливаю";
                self.status_color = AMBER;
            }
        }

        fn save_routes(&mut self) {
            let Some(profile) = &self.profile else {
                self.show_error("Не удалось открыть профиль пользователя.".into());
                return;
            };
            let updated = match self.build_config() {
                Ok(config) => config,
                Err(error) => {
                    self.show_error(error.to_string());
                    return;
                }
            };
            match profile.save(&updated) {
                Ok(()) => {
                    self.config = Some(updated);
                    self.status = "Сохранено";
                    self.status_color = GREEN;
                    self.log("Маршруты сохранены в профиле пользователя.".into());
                }
                Err(error) => self.show_error(format!("Не удалось сохранить настройки. {error}")),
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

        fn poll_worker(&mut self, ctx: &Context) {
            while let Ok(update) = self.receiver.try_recv() {
                match update {
                    Update::Line(line) => {
                        if line.contains(" запущен. PAC:")
                            && self
                                .worker
                                .as_ref()
                                .is_some_and(|worker| {
                                    worker.stop.is_some()
                                        && !matches!(worker.operation, Operation::Background)
                                })
                        {
                            self.status = "Запущен";
                            self.status_color = GREEN;
                        }
                        self.log(line);
                    }
                    Update::BackgroundReady => {
                        if self.worker.as_ref().is_some_and(|worker| worker.stop.is_some()) {
                            self.background_ready = true;
                            self.status = "Обход включён";
                            self.status_color = GREEN;
                            if self.minimize_on_ready {
                                ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
                            }
                        }
                        self.minimize_on_ready = false;
                    }
                    Update::Finished(result) => {
                        self.background_ready = false;
                        self.minimize_on_ready = false;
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
                        RichText::new(
                            "Обход для всех программ через HTTP/SOCKS5-маршруты с резервированием",
                        )
                        .size(13.0)
                        .color(MUTED),
                    );
                });
                ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                    status_pill(ui, self.status, self.status_color);
                });
            });
        }

        fn routes_card(&mut self, ui: &mut Ui, busy: bool) {
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Маршруты ({}/8)", self.routes.len()))
                            .size(17.0)
                            .strong()
                            .color(TEXT),
                    );
                    ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(!busy, Button::new("Сохранить"))
                            .on_hover_text("Записать настройки в профиль пользователя")
                            .clicked()
                        {
                            self.save_routes();
                        }
                        if ui
                            .add_enabled(!busy && self.routes.len() < 8, Button::new("+ Добавить"))
                            .on_hover_text("Добавить резервный маршрут (максимум 8)")
                            .clicked()
                        {
                            self.routes.push(String::new());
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
                    let mut remove_idx: Option<usize> = None;
                    let mut swap_pair: Option<(usize, usize)> = None;
                    let count = self.routes.len();
                    for idx in 0..count {
                        let role = match idx {
                            0 => "1 · Основной".to_owned(),
                            _ => format!("{} · Резервный", idx + 1),
                        };
                        let (kind, kind_color) = route_kind_badge(&self.routes[idx]);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&role).small().strong().color(MUTED));
                            badge(ui, kind, kind_color);
                            ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                                if count > 1
                                    && ui
                                        .small_button("×")
                                        .on_hover_text("Удалить маршрут")
                                        .clicked()
                                {
                                    remove_idx = Some(idx);
                                }
                                if idx + 1 < count
                                    && ui
                                        .small_button("↓")
                                        .on_hover_text("Опустить ниже")
                                        .clicked()
                                {
                                    swap_pair = Some((idx, idx + 1));
                                }
                                if idx > 0
                                    && ui
                                        .small_button("↑")
                                        .on_hover_text("Поднять выше")
                                        .clicked()
                                {
                                    swap_pair = Some((idx - 1, idx));
                                }
                            });
                        });
                        ui.add(
                            TextEdit::singleline(&mut self.routes[idx])
                                .password(self.hide_passwords)
                                .font(egui::TextStyle::Monospace)
                                .hint_text("host:port, user:pass@host:port, socks5://... или direct")
                                .margin(egui::vec2(10.0, 7.0))
                                .desired_width(ui.available_width()),
                        );
                        if idx + 1 < count {
                            ui.add_space(4.0);
                        }
                    }
                    if let Some((a, b)) = swap_pair {
                        self.routes.swap(a, b);
                    }
                    if let Some(idx) = remove_idx {
                        self.routes.remove(idx);
                    }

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
                            RichText::new("socks5://user:pass@host:port")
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

                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Клиент:").color(MUTED));
                        let prev_client = self.client;
                        egui::ComboBox::from_id_salt("client_profile")
                            .selected_text(self.client.label())
                            .show_ui(ui, |ui| {
                                for profile in ClientProfile::ALL {
                                    ui.selectable_value(&mut self.client, profile, profile.label());
                                }
                            });
                        if self.client != prev_client
                            && let (Some(config), Some(profile)) =
                                (self.config.as_mut(), self.profile.as_ref())
                        {
                            config.client = self.client.cli_name().to_owned();
                            if let Err(error) = profile.save(config) {
                                self.show_error(format!(
                                    "Не удалось сохранить настройки. {error}"
                                ));
                            }
                        }
                        ui.add_space(8.0);
                        if ui
                            .checkbox(
                                &mut self.windows_proxy,
                                RichText::new("Системный прокси для отдельного клиента").color(TEXT),
                            )
                            .on_hover_text("Влияет только на кнопку запуска одного клиента. «Запустить обход» всегда включает прокси для всех программ.")
                            .changed()
                        {
                            if let (Some(config), Some(profile)) =
                                (self.config.as_mut(), self.profile.as_ref())
                            {
                                config.system_proxy = self.windows_proxy;
                                if let Err(error) = profile.save(config) {
                                    self.show_error(format!(
                                        "Не удалось сохранить настройки. {error}"
                                    ));
                                }
                            }
                        }
                        let modes = [
                            (Autostart::Off, "Выключен"),
                            (Autostart::Window, "Открывать окно"),
                            (Autostart::Background, "Включать обход"),
                        ];
                        let previous = self.autostart;
                        ui.label(RichText::new("При входе в Windows").color(MUTED));
                        egui::ComboBox::from_id_salt("autostart")
                            .selected_text(match previous {
                                Autostart::Off => "Выключен",
                                Autostart::Window => "Открывать окно",
                                Autostart::Background => "Включать обход",
                            })
                            .show_ui(ui, |ui| {
                                for (mode, label) in modes {
                                    ui.selectable_value(&mut self.autostart, mode, label);
                                }
                            });
                        if self.autostart != previous
                            && let Err(error) = system_proxy::set_autostart(self.autostart)
                        {
                            self.autostart = previous;
                            self.show_error(format!("Не удалось изменить автозапуск. {error}"));
                        }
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
                                "Свой путь к исполняемому файлу (пусто — автопоиск)",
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
            });
        }

        fn actions_bar(&mut self, ctx: &Context, ui: &mut Ui, can_start: bool) {
            ui.horizontal_wrapped(|ui| {
                let start_all_button = Button::new(
                    RichText::new("  Запустить обход  ")
                        .color(BLUE_DARK)
                        .strong(),
                )
                .fill(BLUE)
                .min_size(egui::vec2(0.0, 40.0))
                .corner_radius(7);
                if ui
                    .add_enabled(can_start, start_all_button)
                    .on_hover_text("Включает прокси для всех программ на 127.0.0.1:53141. Домены из списка идут через маршруты, остальные — напрямую.")
                    .clicked()
                {
                    self.start(ctx, Operation::Background);
                }

                let stoppable = self
                    .worker
                    .as_ref()
                    .is_some_and(|worker| worker.stop.is_some());
                let stop_button = if stoppable {
                    Button::new(RichText::new("Остановить").color(RED).strong())
                        .fill(RED.linear_multiply(0.14))
                        .stroke(Stroke::new(1.0_f32, RED.linear_multiply(0.5)))
                } else {
                    Button::new("Остановить")
                };
                if ui
                    .add_enabled(
                        stoppable,
                        stop_button.min_size(egui::vec2(0.0, 40.0)).corner_radius(7),
                    )
                    .clicked()
                {
                    self.stop();
                }

                let check_button = Button::new(RichText::new("Проверить маршруты").strong())
                    .corner_radius(7);
                if ui.add_enabled(can_start, check_button).clicked() {
                    self.start(ctx, Operation::Check);
                }

                let background_launcher = self.worker.as_ref().and_then(|worker| {
                    if self.background_ready && worker.stop.is_some() {
                        worker.launch_client.as_ref()
                    } else {
                        None
                    }
                });
                let client_button =
                    Button::new(format!("Запустить {}", self.client.label())).corner_radius(7);
                if ui
                    .add_enabled(can_start || background_launcher.is_some(), client_button)
                    .on_hover_text("Дополнительно запускает выбранный клиент напрямую через прокси.")
                    .clicked()
                {
                    if let Some(launch_client) = background_launcher {
                        let _ = launch_client.try_send(());
                    } else {
                        self.start(ctx, Operation::Launch);
                    }
                }

                if ui
                    .add_enabled(can_start, Button::new("Сбросить DNS").corner_radius(7))
                    .on_hover_text("Выполнить ipconfig /flushdns")
                    .clicked()
                {
                    self.start(ctx, Operation::FlushDns);
                }

                if ui
                    .add_enabled(can_start, Button::new("Обновления").corner_radius(7))
                    .on_hover_text("Проверить последний релиз на GitHub")
                    .clicked()
                {
                    self.start(ctx, Operation::CheckUpdate);
                }

                let demo_button = Button::new("Тест отказа").corner_radius(7);
                if ui
                    .add_enabled(can_start, demo_button)
                    .on_hover_text(
                        "Запускает клиент с недоступным основным и встроенным резервным HTTP-прокси.",
                    )
                    .clicked()
                {
                    self.start(ctx, Operation::Demo);
                }
            });
        }

        fn failover_status(&mut self, ctx: &Context, ui: &mut Ui) {
            ui.horizontal_wrapped(|ui| {
                ui.set_min_height(32.0);
                let Some(failover) = self.stats.last_failover() else {
                    let message = if self
                        .worker
                        .as_ref()
                        .is_some_and(|worker| matches!(worker.operation, Operation::Demo))
                    {
                        "Тест отказа · ожидаю открытия резервного туннеля"
                    } else if self
                        .routes
                        .iter()
                        .skip(1)
                        .all(|route| route.trim().is_empty())
                    {
                        "Резервный маршрут не настроен"
                    } else {
                        "Переключений на резерв пока не было"
                    };
                    ui.label(RichText::new(message).color(MUTED));
                    return;
                };
                if self.failover_number != Some(failover.route_number) {
                    self.failover_number = Some(failover.route_number);
                    self.failover_at = Some(Instant::now());
                }
                let opacity = feedback_opacity(ctx, self.motion, self.failover_at, STATUS_FADE);
                ui.scope(|ui| {
                    ui.multiply_opacity(opacity);
                    status_pill(
                        ui,
                        &format!("Сработал резерв №{}", failover.route_number),
                        AMBER,
                    );
                });
                ui.label(
                    RichText::new(format!("Последний резервный туннель · {}", failover.host))
                        .color(MUTED),
                );
            });
        }

        fn journal_card(&mut self, ctx: &Context, ui: &mut Ui, busy: bool) {
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("Журнал маршрутов")
                            .size(17.0)
                            .strong()
                            .color(TEXT),
                    );
                    if !self.journal.is_empty() {
                        badge(ui, &format!("{}", self.journal.len()), DIM);
                    }
                    let active = self.stats.active.load(Ordering::Relaxed);
                    let total = self.stats.total.load(Ordering::Relaxed);
                    let bytes = self.stats.bytes.load(Ordering::Relaxed);
                    if total > 0 || active > 0 {
                        badge(
                            ui,
                            &format!("Активно: {active} · {}", format_bytes(bytes)),
                            BLUE,
                        );
                    }
                    if ui
                        .add_enabled(!busy, Button::new("Восстановить прокси"))
                        .on_hover_text("Вернуть системные настройки HTTPS-прокси Windows")
                        .clicked()
                    {
                        self.restore();
                    }
                    self.copy_button(ctx, ui);
                    if ui
                        .add_enabled(!self.journal.is_empty(), Button::new("Очистить"))
                        .clicked()
                    {
                        self.journal.clear();
                        self.copied_at = None;
                    }
                });
                ui.add_space(6.0);

                Frame::new()
                    .fill(PANEL_ALT)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(7)
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ScrollArea::vertical()
                            .stick_to_bottom(true)
                            .min_scrolled_height(132.0)
                            .max_height(150.0)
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

        fn copy_button(&mut self, ctx: &Context, ui: &mut Ui) {
            let mut label = RichText::new("Копировать");
            if let Some(at) = self.copied_at
                && let Some(remaining) = COPY_NOTICE.checked_sub(at.elapsed())
            {
                ctx.request_repaint_after(remaining);
                let opacity = feedback_opacity(ctx, self.motion, Some(at), COPY_FADE);
                label = RichText::new("Скопировано").color(GREEN.gamma_multiply(opacity));
            }
            if ui
                .add_enabled(
                    !self.journal.is_empty(),
                    Button::new(label).min_size(egui::vec2(106.0, 0.0)),
                )
                .clicked()
            {
                ctx.copy_text(self.journal.iter().cloned().collect::<Vec<_>>().join("\n"));
                self.copied_at = Some(Instant::now());
                ctx.request_repaint();
            }
        }
    }

    impl eframe::App for Desktop {
        fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
            self.poll_worker(ctx);
            if self.worker.is_some() {
                ctx.request_repaint_after(Duration::from_millis(500));
            }
            if ctx.input(|input| input.viewport().close_requested()) && self.worker.is_some() {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                self.closing = true;
                self.stop();
            }
            if self.closing && self.worker.is_none() {
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            egui::TopBottomPanel::top("session_controls")
                .frame(
                    Frame::new()
                        .fill(BACKGROUND)
                        .inner_margin(Margin::symmetric(22, 14)),
                )
                .show(ctx, |ui| {
                    self.header(ui);
                    ui.add_space(8.0);
                    self.actions_bar(ctx, ui, self.worker.is_none() && self.config.is_some());
                    self.failover_status(ctx, ui);
                });
            egui::CentralPanel::default()
                .frame(
                    Frame::new()
                        .fill(BACKGROUND)
                        .inner_margin(Margin::symmetric(22, 10)),
                )
                .show(ctx, |ui| {
                    ScrollArea::vertical().id_salt("dashboard").show(ui, |ui| {
                        let busy = self.worker.is_some();
                        self.routes_card(ui, busy);
                        ui.add_space(12.0);
                        self.journal_card(ctx, ui, busy);
                    });
                });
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
        } else if let Some(rest) = trimmed
            .strip_prefix("socks5://")
            .or_else(|| trimmed.strip_prefix("SOCKS5://"))
        {
            match split_proxy_auth(rest) {
                Some((_, Some(_))) => ("SOCKS5+AUTH", AMBER),
                Some((_, None)) => ("SOCKS5", AMBER),
                None => ("ПРОВЕРЬТЕ", RED),
            }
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

    fn feedback_opacity(
        ctx: &Context,
        motion: bool,
        started: Option<Instant>,
        duration: Duration,
    ) -> f32 {
        if let Some(started) = started
            && motion
        {
            let progress = started.elapsed().as_secs_f32() / duration.as_secs_f32();
            if progress < 1.0 {
                ctx.request_repaint();
                return 1.0 - 0.24 * (1.0 - progress).powi(3);
            }
        }
        1.0
    }

    fn windows_animations_enabled() -> bool {
        let mut enabled = 0i32;
        // This read-only option writes a BOOL to the supplied pointer.
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                (&mut enabled as *mut i32).cast(),
                0,
            )
        };
        ok != 0 && enabled != 0
    }

    fn card() -> Frame {
        Frame::new()
            .fill(PANEL)
            .stroke(Stroke::new(1.0_f32, BORDER))
            .corner_radius(10)
            .inner_margin(Margin::same(16))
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

    fn format_bytes(bytes: u64) -> String {
        if bytes >= 1024 * 1024 {
            format!("{:.1} МБ", bytes as f64 / (1024.0 * 1024.0))
        } else if bytes >= 1024 {
            format!("{:.1} КБ", bytes as f64 / 1024.0)
        } else {
            format!("{bytes} Б")
        }
    }

    fn run_operation(
        operation: Operation,
        config: Arc<Config>,
        client: ClientProfile,
        app: Option<PathBuf>,
        windows_proxy: bool,
        stats: Arc<RelayStats>,
        report: Reporter,
        cancel: oneshot::Receiver<()>,
        mut launch_requests: async_mpsc::Receiver<()>,
        updates: &WorkerUpdates,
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
                Operation::Background => {
                    let listener = session::bind_proxy(BACKGROUND_PROXY_PORT, &config)
                        .await
                        .map_err(|error| format!(
                            "Не удалось открыть 127.0.0.1:{BACKGROUND_PROXY_PORT}. {error}"
                        ))?;
                    let address = listener.local_addr().map_err(|error| error.to_string())?;
                    let lease = session::activate_system_proxy(true, address, &report)
                        .map_err(|error| error.to_string())?;
                    report(format!("Обход включён для всех программ: http://{address}"));
                    report("Домены из списка идут через маршруты, остальные — напрямую.".into());
                    updates.send(Update::BackgroundReady);
                    let relay = antigravity_route::relay::serve_with_stats(
                        listener, config, true, stats, Arc::clone(&report),
                    );
                    tokio::pin!(relay, stop);
                    let result = loop {
                        tokio::select! {
                            biased;
                            _ = &mut stop => {
                                report("Обход остановлен.".into());
                                break Ok(());
                            }
                            result = &mut relay => break result.map_err(|error| error.to_string()),
                            request = launch_requests.recv() => {
                                if request.is_none() {
                                    break Ok(());
                                }
                                if let Err(error) = session::open_client_through_proxy(
                                    app.clone(), client, address, &report,
                                ).await {
                                    report(format!("Ошибка запуска клиента. {error}"));
                                }
                            }
                        }
                    };
                    let restore = session::restore_system_proxy(lease, &report)
                        .map_err(|error| error.to_string());
                    result.and(restore)
                }
                Operation::Launch | Operation::Demo => {
                    let options = LaunchOptions {
                        app,
                        client,
                        backend_proxy: true,
                        system_proxy: windows_proxy,
                        demo: matches!(operation, Operation::Demo),
                        stats: Some(stats),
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
                Operation::FlushDns => {
                    let msg = session::flush_dns().await.map_err(|error| error.to_string())?;
                    report(msg);
                    Ok(())
                }
                Operation::CheckUpdate => {
                    let msg = session::check_update()
                        .await
                        .map_err(|error| error.to_string())?;
                    report(msg);
                    Ok(())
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
                let motion = windows_animations_enabled();
                let mut style = (*ctx.style()).clone();
                if !motion {
                    style.animation_time = 0.0;
                }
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
                let mut desktop = Desktop::new(motion);
                if std::env::args_os()
                    .skip(1)
                    .any(|arg| arg == system_proxy::BACKGROUND_AUTOSTART_ARG)
                {
                    desktop.minimize_on_ready = true;
                    desktop.start(ctx, Operation::Background);
                }
                Ok(Box::new(desktop))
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
