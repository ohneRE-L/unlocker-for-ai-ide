use std::{
    future::Future,
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use tokio::{
    net::{TcpListener, TcpSocket, lookup_host},
    process::Command,
    time::timeout,
};

use crate::{
    config::{Config, Route, split_http_proxy, split_proxy_auth},
    relay::{self, RelayStats, Reporter},
};

const GITHUB_RELEASE_API: &str =
    "https://api.github.com/repos/ohneRE-L/unlocker-for-ai-ide/releases/latest";
pub const BACKGROUND_PROXY_PORT: u16 = 53141;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClientProfile {
    #[default]
    App,
    Ide,
    VsCode,
    Cursor,
    Windsurf,
    Codex,
    Claude,
    ClaudeDesktop,
}

impl ClientProfile {
    pub const ALL: [Self; 8] = [
        Self::App,
        Self::Ide,
        Self::VsCode,
        Self::Cursor,
        Self::Windsurf,
        Self::Codex,
        Self::Claude,
        Self::ClaudeDesktop,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::App => "Antigravity App",
            Self::Ide => "Antigravity IDE",
            Self::VsCode => "VS Code",
            Self::Cursor => "Cursor",
            Self::Windsurf => "Windsurf",
            Self::Codex => "Codex CLI",
            Self::Claude => "Claude Code",
            Self::ClaudeDesktop => "Claude Desktop",
        }
    }

    pub fn cli_name(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Ide => "ide",
            Self::VsCode => "vscode",
            Self::Cursor => "cursor",
            Self::Windsurf => "windsurf",
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::ClaudeDesktop => "claude-desktop",
        }
    }

    pub fn is_cli(self) -> bool {
        matches!(self, Self::Codex | Self::Claude)
    }

    pub fn parse_cli(value: &str) -> io::Result<Self> {
        match value.to_ascii_lowercase().as_str() {
            "app" | "antigravity" => Ok(Self::App),
            "ide" | "antigravity-ide" => Ok(Self::Ide),
            "vscode" | "code" => Ok(Self::VsCode),
            "cursor" => Ok(Self::Cursor),
            "windsurf" => Ok(Self::Windsurf),
            "codex" => Ok(Self::Codex),
            "claude" | "claude-code" => Ok(Self::Claude),
            "claude-desktop" => Ok(Self::ClaudeDesktop),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Укажите --client app, ide, vscode, cursor, windsurf, codex, claude или claude-desktop.",
            )),
        }
    }
}

#[derive(Default)]
pub struct LaunchOptions {
    pub app: Option<PathBuf>,
    pub client: ClientProfile,
    pub backend_proxy: bool,
    pub system_proxy: bool,
    pub demo: bool,
    pub stats: Option<Arc<RelayStats>>,
}

pub async fn launch(
    config: Arc<Config>,
    options: LaunchOptions,
    report: Reporter,
    stop: impl Future<Output = ()>,
) -> io::Result<()> {
    let LaunchOptions {
        app,
        client,
        backend_proxy,
        system_proxy,
        demo,
        stats,
    } = options;
    let stats = stats.unwrap_or_default();
    let app = client_executable(client, app).await?;

    let demo = if demo {
        Some(DemoRoutes::start(&config, &report).await?)
    } else {
        None
    };
    let config = match &demo {
        Some(demo) => Arc::clone(&demo.config),
        None => config,
    };
    let listener = bind_proxy(0, &config).await?;
    let address = listener.local_addr()?;
    let lease = activate_system_proxy(system_proxy, address, &report)?;

    let mut child = spawn_client(app, client, address, backend_proxy || system_proxy, &report)?;
    if backend_proxy || system_proxy {
        report("Прокси задан для сетевого процесса Antigravity на время сеанса.".into());
    }

    let result = tokio::select! {
        result = relay::serve_with_stats(listener, config, system_proxy, stats, report.clone()) => result,
        _ = stop => {
            report("Локальный прокси остановлен. Перезапустите Antigravity для обычного режима.".into());
            Ok(())
        }
        result = child.wait() => {
            match result {
                Ok(status) if status.success() => Ok(()),
                Ok(status) => Err(io::Error::other(format!("Antigravity завершил работу. {status}"))),
                Err(error) => Err(error),
            }
        }
    };
    let restore = restore_system_proxy(lease, &report);
    result.and(restore)
}

#[cfg(windows)]
pub type SystemProxyLease = crate::system_proxy::Lease;
#[cfg(not(windows))]
pub type SystemProxyLease = ();

pub fn activate_system_proxy(
    enabled: bool,
    address: SocketAddr,
    report: &Reporter,
) -> io::Result<Option<SystemProxyLease>> {
    if !enabled {
        return Ok(None);
    }
    #[cfg(windows)]
    {
        let lease = crate::system_proxy::Lease::activate(address)?;
        report("Системный HTTPS-прокси Windows включён для всех программ.".into());
        if lease.env_enabled() {
            report("Переменные HTTPS_PROXY и NO_PROXY заданы для новых процессов.".into());
        } else {
            report(
                "Переменная HTTPS_PROXY уже задана пользователем и оставлена без изменений."
                    .into(),
            );
        }
        Ok(Some(lease))
    }
    #[cfg(not(windows))]
    {
        let _ = (address, report);
        Err(io::Error::other("Системный режим доступен в Windows."))
    }
}

pub fn restore_system_proxy(lease: Option<SystemProxyLease>, report: &Reporter) -> io::Result<()> {
    #[cfg(windows)]
    if let Some(lease) = lease {
        lease.restore()?;
        report("Настройки HTTPS-прокси Windows восстановлены.".into());
    }
    #[cfg(not(windows))]
    let _ = (lease, report);
    Ok(())
}

pub async fn bind_proxy(port: u16, config: &Config) -> io::Result<TcpListener> {
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    check_proxy_loop(listener.local_addr()?, config)?;
    Ok(listener)
}

pub async fn open_client_through_proxy(
    app: Option<PathBuf>,
    client: ClientProfile,
    address: SocketAddr,
    report: &Reporter,
) -> io::Result<()> {
    let app = client_executable(client, app).await?;
    spawn_client(app, client, address, true, report)?;
    Ok(())
}

async fn client_executable(client: ClientProfile, app: Option<PathBuf>) -> io::Result<PathBuf> {
    let app = app.or_else(|| find_client(client)).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("Не найден {}. Укажите путь через --app.", client.label()),
        )
    })?;
    if !app.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Файл приложения отсутствует: {}", app.display()),
        ));
    }
    let app = std::path::absolute(app)?;
    if !client.is_cli() {
        ensure_closed(&app).await?;
    }
    Ok(app)
}

fn spawn_client(
    app: PathBuf,
    client: ClientProfile,
    address: SocketAddr,
    backend_proxy: bool,
    report: &Reporter,
) -> io::Result<tokio::process::Child> {
    let proxy = format!("http://{address}");
    let pac = format!("{proxy}/proxy.pac");
    let mut command = Command::new(app);
    if !client.is_cli() {
        command.arg(format!("--proxy-pac-url={pac}"));
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if backend_proxy || client.is_cli() {
        command
            .env("HTTPS_PROXY", &proxy)
            .env("HTTP_PROXY", &proxy)
            .env("AGY_LLM_GATEWAY_PROXY_URL", &proxy)
            .env("NO_PROXY", "localhost,127.0.0.1,::1");
    }
    let child = command.spawn()?;
    report(format!("{} запущен. PAC: {pac}", client.label()));
    Ok(child)
}

struct DemoRoutes {
    config: Arc<Config>,
    _refused: TcpSocket,
    reserve: tokio::task::JoinHandle<io::Result<()>>,
}

impl DemoRoutes {
    async fn start(config: &Config, report: &Reporter) -> io::Result<Self> {
        let refused = TcpSocket::new_v4()?;
        refused.bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
        let primary = refused.local_addr()?;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let backup = listener.local_addr()?;
        let mut reserve_config = config.clone();
        reserve_config.routes = vec![Route::Direct];
        let reserve = tokio::spawn(relay::serve(
            listener,
            Arc::new(reserve_config),
            false,
            Arc::new(|_| {}),
        ));
        let config = config
            .clone()
            .with_route_fields(&primary.to_string(), &backup.to_string())?;
        report(format!(
            "Демонстрация отказа. Основной {primary} не принимает соединения."
        ));
        report(format!(
            "Резерв {backup} — отдельный HTTP-прокси с обычным выходом в интернет."
        ));
        Ok(Self {
            config: Arc::new(config),
            _refused: refused,
            reserve,
        })
    }
}

impl Drop for DemoRoutes {
    fn drop(&mut self) {
        self.reserve.abort();
    }
}

pub async fn check(
    config: Arc<Config>,
    report: Reporter,
) -> Result<(), Box<dyn std::error::Error>> {
    let host = &config.check_host;
    let dns = timeout(config.route_timeout(), lookup_host((host.as_str(), 443))).await;
    match dns {
        Ok(Ok(addresses)) => {
            let addresses = addresses
                .map(|address| address.ip().to_string())
                .collect::<Vec<_>>();
            report(format!("Системный DNS: {host} → {}", addresses.join(", ")));
        }
        Ok(Err(error)) => report(format!("Системный DNS: {error}")),
        Err(_) => report("Системный DNS: тайм-аут".into()),
    }
    let mut working = 0usize;
    for (index, route) in config.routes.iter().enumerate() {
        let mut single = (*config).clone();
        single.routes = vec![route.clone()];
        let label = route.safe_label();
        let started = tokio::time::Instant::now();
        match probe_via_relay(Arc::new(single), host).await {
            Ok((status, ip)) => {
                working += 1;
                let ip_note = ip
                    .map(|ip| format!(" · IP: {ip}"))
                    .unwrap_or_default();
                report(format!(
                    "Проверка маршрута {} ({label}): HTTP {status}, {} мс{ip_note}",
                    index + 1,
                    started.elapsed().as_millis()
                ));
            }
            Err(error) => report(format!(
                "Проверка маршрута {} ({label}): ошибка — {error}",
                index + 1
            )),
        }
    }
    if working == 0 {
        return Err(io::Error::other("Ни один маршрут не ответил на проверку HTTPS.").into());
    }
    report(format!(
        "Доступно маршрутов: {working} из {}.",
        config.routes.len()
    ));
    Ok(())
}

async fn probe_via_relay(
    mut config: Arc<Config>,
    host: &str,
) -> Result<(u16, Option<String>), Box<dyn std::error::Error>> {
    // Allow api.ipify.org inside the probe relay to show the exit IP for each route.
    let mut cfg = (*config).clone();
    cfg.hosts.insert("api.ipify.org".to_owned());
    config = Arc::new(cfg);

    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    check_proxy_loop(address, &config)?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .proxy(reqwest::Proxy::all(format!("http://{address}"))?)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(config.route_timeout() + Duration::from_secs(6))
        .build()?;
    let request = async {
        let status = client.head(format!("https://{host}/")).send().await?.status().as_u16();
        let ip = match client.get("https://api.ipify.org/").send().await {
            Ok(resp) if resp.status().is_success() => resp
                .text()
                .await
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty() && s.len() <= 64),
            _ => None,
        };
        Ok::<_, Box<dyn std::error::Error>>((status, ip))
    };
    tokio::select! {
        result = relay::serve(listener, config, false, Arc::new(|_| {})) => {
            result?;
            Err(io::Error::other("локальный прокси завершился раньше ответа").into())
        }
        res = request => res,
    }
}

pub fn check_proxy_loop(address: SocketAddr, config: &Config) -> io::Result<()> {
    for route in &config.routes {
        let endpoint = match route {
            Route::Direct => continue,
            Route::HttpProxy { address: proxy } => {
                split_http_proxy(proxy).map(|(endpoint, _)| endpoint)
            }
            Route::Socks5 { address: proxy } => {
                split_proxy_auth(proxy).map(|(endpoint, _)| endpoint)
            }
        };
        if let Some(proxy) = endpoint {
            let (host, port) = proxy.rsplit_once(':').expect("validated proxy address");
            if port.parse::<u16>().ok() == Some(address.port())
                && (host.eq_ignore_ascii_case("localhost")
                    || host
                        .parse::<std::net::Ipv4Addr>()
                        .is_ok_and(|addr| addr.is_loopback()))
            {
                return Err(io::Error::other(
                    "Маршрут указывает на этот же локальный прокси.",
                ));
            }
        }
    }
    Ok(())
}

fn find_in_path(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(windows)]
pub fn find_client(client: ClientProfile) -> Option<PathBuf> {
    let local = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    let candidates: Vec<PathBuf> = match client {
        ClientProfile::App => vec![local.join("Programs").join("antigravity").join("Antigravity.exe")],
        ClientProfile::Ide => vec![
            local.join("Programs").join("Antigravity IDE").join("Antigravity IDE.exe"),
            local.join("Programs").join("Antigravity IDE").join("Antigravity.exe"),
        ],
        ClientProfile::VsCode => {
            let mut list = vec![local.join("Programs").join("Microsoft VS Code").join("Code.exe")];
            if let Some(pf) = std::env::var_os("ProgramFiles") {
                list.push(PathBuf::from(pf).join("Microsoft VS Code").join("Code.exe"));
            }
            list
        }
        ClientProfile::Cursor => vec![local.join("Programs").join("cursor").join("Cursor.exe")],
        ClientProfile::Windsurf => vec![local.join("Programs").join("Windsurf").join("Windsurf.exe")],
        ClientProfile::ClaudeDesktop => {
            vec![local.join("AnthropicClaude").join("claude.exe")]
        }
        ClientProfile::Codex => {
            return find_in_path(&["codex.exe", "codex.cmd"]);
        }
        ClientProfile::Claude => {
            return find_in_path(&["claude.exe", "claude.cmd"]).or_else(|| {
                let p = local.join("Programs").join("claude").join("claude.exe");
                p.is_file().then_some(p)
            });
        }
    };
    candidates.into_iter().find(|path| path.is_file())
}

#[cfg(target_os = "macos")]
pub fn find_client(client: ClientProfile) -> Option<PathBuf> {
    let path = match client {
        ClientProfile::App | ClientProfile::Ide => {
            PathBuf::from("/Applications/Antigravity.app/Contents/MacOS/Antigravity")
        }
        ClientProfile::VsCode => {
            PathBuf::from("/Applications/Visual Studio Code.app/Contents/MacOS/Electron")
        }
        ClientProfile::Cursor => PathBuf::from("/Applications/Cursor.app/Contents/MacOS/Cursor"),
        ClientProfile::Windsurf => {
            PathBuf::from("/Applications/Windsurf.app/Contents/MacOS/Windsurf")
        }
        ClientProfile::ClaudeDesktop => {
            PathBuf::from("/Applications/Claude.app/Contents/MacOS/Claude")
        }
        ClientProfile::Codex => return find_in_path(&["codex"]),
        ClientProfile::Claude => return find_in_path(&["claude"]),
    };
    path.is_file().then_some(path)
}

#[cfg(all(not(windows), not(target_os = "macos")))]
pub fn find_client(client: ClientProfile) -> Option<PathBuf> {
    let candidates: &[&str] = match client {
        ClientProfile::App | ClientProfile::Ide => {
            &["/usr/bin/antigravity", "/opt/antigravity/antigravity"]
        }
        ClientProfile::VsCode => &["/usr/bin/code", "/snap/bin/code"],
        ClientProfile::Cursor => &["/usr/bin/cursor", "/opt/cursor/cursor"],
        ClientProfile::Windsurf => &["/usr/bin/windsurf", "/opt/windsurf/windsurf"],
        ClientProfile::ClaudeDesktop => &["/usr/bin/claude-desktop"],
        ClientProfile::Codex => return find_in_path(&["codex"]),
        ClientProfile::Claude => return find_in_path(&["claude"]),
    };
    candidates.iter().map(PathBuf::from).find(|p| p.is_file())
}

pub async fn flush_dns() -> io::Result<String> {
    #[cfg(windows)]
    {
        let ipconfig =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()))
                .join("System32")
                .join("ipconfig.exe");
        let output = Command::new(ipconfig).arg("/flushdns").output().await?;
        if !output.status.success() {
            return Err(io::Error::other("Не удалось очистить кэш DNS."));
        }
        Ok("Кэш системного DNS Windows очищен (ipconfig /flushdns).".to_owned())
    }
    #[cfg(not(windows))]
    {
        Err(io::Error::other(
            "Сброс DNS через кнопку доступен только в Windows.",
        ))
    }
}

pub async fn check_update() -> Result<String, Box<dyn std::error::Error>> {
    let current = env!("CARGO_PKG_VERSION");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()?;
    let response = client
        .get(GITHUB_RELEASE_API)
        .header("User-Agent", format!("antigravity-route/{current}"))
        .send()
        .await?;
    if response.status().as_u16() == 404 {
        return Ok(format!(
            "Текущая версия: v{current}. Релизы на GitHub пока не опубликованы."
        ));
    }
    if !response.status().is_success() {
        return Err(io::Error::other(format!(
            "GitHub API вернул HTTP {}.",
            response.status().as_u16()
        ))
        .into());
    }
    let body: serde_json::Value = serde_json::from_str(&response.text().await?)?;
    let tag = body
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("неизвестно");
    let url = body
        .get("html_url")
        .and_then(|v| v.as_str())
        .unwrap_or("https://github.com/ohneRE-L/unlocker-for-ai-ide/releases");
    let normalized = tag.trim_start_matches('v');
    if normalized == current {
        Ok(format!("У вас актуальная версия v{current}."))
    } else {
        Ok(format!(
            "Доступно обновление: {tag} (текущая v{current}) — {url}"
        ))
    }
}

#[cfg(windows)]
async fn ensure_closed(app: &Path) -> io::Result<()> {
    let name = app.file_name().unwrap_or_default().to_string_lossy();
    let tasklist =
        PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()))
            .join("System32")
            .join("tasklist.exe");
    let output = Command::new(tasklist)
        .args(["/FI", &format!("IMAGENAME eq {name}"), "/FO", "CSV", "/NH"])
        .output()
        .await?;
    if !output.status.success() {
        return Err(io::Error::other(
            "Не удалось проверить запущенные экземпляры Antigravity.",
        ));
    }
    let prefix = format!("\"{}\",", name.to_ascii_lowercase());
    if String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line.to_ascii_lowercase().starts_with(&prefix))
    {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Закройте уже запущенный Antigravity, чтобы новый сеанс получил настройки маршрута.",
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
async fn ensure_closed(_app: &Path) -> io::Result<()> {
    Ok(())
}
