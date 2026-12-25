use std::{path::PathBuf, sync::Arc};

use antigravity_route::{
    profile::Profile,
    relay::{self, Reporter},
    session::{self, ClientProfile, LaunchOptions},
};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    version,
    about = "Локальная маршрутизация HTTPS для всех программ и AI-клиентов"
)]
struct Cli {
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// Запустить Antigravity с локальным прокси.
    Launch {
        #[arg(long)]
        app: Option<PathBuf>,
        /// Профиль клиента: app, ide, vscode, cursor, windsurf, codex, claude или claude-desktop.
        #[arg(long, default_value = "app")]
        client: String,
        /// Передать прокси процессам Antigravity через окружение.
        #[arg(long)]
        backend_proxy: bool,
        /// Временно включить системный HTTPS-прокси Windows.
        #[arg(long)]
        system_proxy: bool,
        /// Запустить тестовый резерв и имитацию недоступного основного прокси.
        #[arg(long)]
        demo: bool,
    },
    /// Проверить DNS и HTTPS через все настроенные маршруты.
    Check,
    /// Показать маршруты или сохранить новый список в профиле пользователя.
    Routes {
        #[arg(value_name = "ROUTE")]
        routes: Vec<String>,
    },
    /// Очистить кэш системного DNS Windows.
    FlushDns,
    /// Проверить наличие новой версии на GitHub.
    CheckUpdate,
    /// Запустить прокси для всех программ (без запуска отдельного клиента).
    Serve {
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Временно включить системный HTTPS-прокси и переменные окружения Windows.
        #[arg(long)]
        system_proxy: bool,
    },
    #[cfg(windows)]
    /// Восстановить настройки Windows после аварийного завершения.
    RestoreProxy,
}

#[tokio::main]
async fn main() {
    if let Err(error) = run(Cli::parse()).await {
        eprintln!("Ошибка. {error}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    let action = cli.command.unwrap_or(Action::Serve {
        port: session::BACKGROUND_PROXY_PORT,
        system_proxy: cfg!(windows),
    });
    #[cfg(windows)]
    if matches!(action, Action::RestoreProxy) {
        let restored = antigravity_route::system_proxy::recover()?;
        println!(
            "{}",
            if restored {
                "Прокси Windows восстановлен."
            } else {
                "Журнал восстановления отсутствует."
            }
        );
        return Ok(());
    }
    if matches!(action, Action::FlushDns) {
        println!("{}", session::flush_dns().await?);
        return Ok(());
    }
    if matches!(action, Action::CheckUpdate) {
        println!("{}", session::check_update().await?);
        return Ok(());
    }

    let (profile, config) = Profile::open(cli.config)?;
    let report: Reporter = Arc::new(|message| println!("{message}"));
    match action {
        Action::Check => session::check(Arc::new(config), report).await,
        Action::Routes { routes } => {
            let config = if routes.is_empty() {
                config
            } else {
                let updated = config.with_routes(&routes)?;
                profile.save(&updated)?;
                updated
            };
            for route in &config.routes {
                println!("{}", route.safe_label());
            }
            Ok(())
        }
        Action::Serve { port, system_proxy } => {
            let listener = session::bind_proxy(port, &config).await?;
            let address = listener.local_addr()?;
            let lease = session::activate_system_proxy(system_proxy, address, &report)?;
            println!("HTTP CONNECT: http://{address}");
            println!("PAC: http://{address}/proxy.pac");
            if system_proxy {
                println!("Домены из списка идут через маршруты, остальные — напрямую.");
            }
            let result = tokio::select! {
                result = relay::serve(listener, Arc::new(config), system_proxy, report.clone()) => result,
                result = tokio::signal::ctrl_c() => result,
            };
            let restore = session::restore_system_proxy(lease, &report);
            result.and(restore)?;
            Ok(())
        }
        Action::Launch {
            app,
            client,
            backend_proxy,
            system_proxy,
            demo,
        } => {
            let client = ClientProfile::parse_cli(&client)?;
            session::launch(
                Arc::new(config),
                LaunchOptions {
                    app,
                    client,
                    backend_proxy,
                    system_proxy,
                    demo,
                    stats: None,
                },
                report,
                async {
                    let _ = tokio::signal::ctrl_c().await;
                },
            )
            .await?;
            Ok(())
        }
        Action::FlushDns | Action::CheckUpdate => unreachable!(),
        #[cfg(windows)]
        Action::RestoreProxy => unreachable!(),
    }
}
