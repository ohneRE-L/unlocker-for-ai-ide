use std::{
    fs,
    io::{self, Write},
    net::SocketAddr,
    path::PathBuf,
};

use serde::{Deserialize, Serialize};
use windows_registry::{CURRENT_USER, Key};
use windows_sys::Win32::{
    Foundation::CloseHandle,
    Networking::WinInet::{
        INTERNET_OPTION_REFRESH, INTERNET_OPTION_SETTINGS_CHANGED, InternetSetOptionW,
    },
    System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
};

const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const AUTOSTART_NAME: &str = "AntigravityRoute";
const BYPASS: &str = "<local>;localhost;127.*;[::1]";
pub const BACKGROUND_AUTOSTART_ARG: &str = "--background-at-login";

#[derive(Deserialize, Serialize)]
struct Snapshot {
    pid: u32,
    managed_server: String,
    enabled: Option<u32>,
    server: Option<String>,
    bypass: Option<String>,
}

pub struct Lease {
    snapshot: Snapshot,
    journal: PathBuf,
    active: bool,
}

impl Lease {
    pub fn activate(address: SocketAddr) -> io::Result<Self> {
        let journal = journal_path()?;
        if journal.exists() {
            return Err(io::Error::other(
                "Найден журнал предыдущего сеанса. Выполните restore-proxy.",
            ));
        }
        let key = internet_settings()?;
        let pac = optional(key.get_string("AutoConfigURL"))?;
        if pac.as_deref().is_some_and(|url| !url.is_empty()) {
            return Err(io::Error::other(
                "У пользователя уже настроен PAC. Используйте запуск для одного сеанса.",
            ));
        }
        let snapshot = Snapshot {
            pid: std::process::id(),
            managed_server: format!("https={address}"),
            enabled: optional(key.get_u32("ProxyEnable"))?,
            server: optional(key.get_string("ProxyServer"))?,
            bypass: optional(key.get_string("ProxyOverride"))?,
        };
        if snapshot.enabled == Some(1) {
            return Err(io::Error::other(
                "У пользователя уже включён системный прокси. Сеанс оставлен без изменений.",
            ));
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&journal)?;
        file.write_all(&serde_json::to_vec(&snapshot)?)?;
        file.sync_all()?;
        drop(file);
        let lease = Self {
            snapshot,
            journal,
            active: true,
        };
        key.set_string("ProxyServer", &lease.snapshot.managed_server)
            .map_err(reg_error)?;
        key.set_string("ProxyOverride", BYPASS).map_err(reg_error)?;
        key.set_u32("ProxyEnable", 1).map_err(reg_error)?;
        refresh()?;
        Ok(lease)
    }

    pub fn restore(mut self) -> io::Result<()> {
        self.finish()
    }

    fn finish(&mut self) -> io::Result<()> {
        restore_snapshot(&self.snapshot)?;
        fs::remove_file(&self.journal)?;
        self.active = false;
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.active {
            let _ = self.finish();
        }
    }
}

pub fn recover() -> io::Result<bool> {
    let path = journal_path()?;
    let snapshot: Snapshot = match fs::read(&path) {
        Ok(data) => serde_json::from_slice(&data)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if process_is_running(snapshot.pid) {
        return Err(io::Error::other(
            "Другой сеанс утилиты ещё запущен. Сначала завершите его.",
        ));
    }
    restore_snapshot(&snapshot)?;
    fs::remove_file(path)?;
    Ok(true)
}

fn restore_snapshot(snapshot: &Snapshot) -> io::Result<()> {
    let key = internet_settings()?;
    if optional(key.get_string("ProxyServer"))?.as_deref() == Some(&snapshot.managed_server) {
        if optional(key.get_u32("ProxyEnable"))? == Some(1) {
            match snapshot.enabled {
                Some(value) => key.set_u32("ProxyEnable", value).map_err(reg_error)?,
                None => remove_if_present(&key, "ProxyEnable")?,
            }
        }
        if optional(key.get_string("ProxyOverride"))?.as_deref() == Some(BYPASS) {
            restore_text(&key, "ProxyOverride", snapshot.bypass.as_deref())?;
        }
        restore_text(&key, "ProxyServer", snapshot.server.as_deref())?;
        refresh()?;
    }
    Ok(())
}

fn refresh() -> io::Result<()> {
    // Both flags take a null buffer and apply to the current user's Internet settings.
    for option in [INTERNET_OPTION_SETTINGS_CHANGED, INTERNET_OPTION_REFRESH] {
        if unsafe { InternetSetOptionW(std::ptr::null_mut(), option, std::ptr::null(), 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn internet_settings() -> io::Result<Key> {
    CURRENT_USER
        .options()
        .read()
        .write()
        .open(KEY)
        .map_err(reg_error)
}

fn journal_path() -> io::Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .ok_or_else(|| io::Error::other("Не найден LOCALAPPDATA."))?;
    let folder = PathBuf::from(base).join("AntigravityRoute");
    fs::create_dir_all(&folder)?;
    Ok(folder.join("proxy-restore.json"))
}

fn reg_error(error: windows_result::Error) -> io::Error {
    io::Error::other(error)
}

fn optional<T>(result: Result<T, windows_result::Error>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.code().0 == 0x8007_0002_u32 as i32 => Ok(None),
        Err(error) => Err(reg_error(error)),
    }
}

fn remove_if_present(key: &Key, name: &str) -> io::Result<()> {
    optional(key.remove_value(name)).map(|_| ())
}

fn restore_text(key: &Key, name: &str, value: Option<&str>) -> io::Result<()> {
    match value {
        Some(value) => key.set_string(name, value).map_err(reg_error),
        None => remove_if_present(key, name),
    }
}

fn process_is_running(pid: u32) -> bool {
    // Windows keeps the process object alive while this handle is held.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return false;
    }
    unsafe { CloseHandle(handle) };
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Autostart {
    Off,
    Window,
    Background,
}

pub fn autostart() -> Autostart {
    let registered = CURRENT_USER
        .options()
        .read()
        .open(RUN_KEY)
        .ok()
        .and_then(|key| optional(key.get_string(AUTOSTART_NAME)).ok().flatten());
    match registered.as_deref() {
        Some(command)
            if command
                .rsplit_once(' ')
                .is_some_and(|(_, arg)| arg == BACKGROUND_AUTOSTART_ARG) =>
        {
            Autostart::Background
        }
        Some(command) if !command.is_empty() => Autostart::Window,
        _ => Autostart::Off,
    }
}

pub fn set_autostart(mode: Autostart) -> io::Result<()> {
    let key = CURRENT_USER
        .options()
        .read()
        .write()
        .open(RUN_KEY)
        .map_err(reg_error)?;
    if mode == Autostart::Off {
        return remove_if_present(&key, AUTOSTART_NAME);
    }
    let exe = std::env::current_exe()?;
    let argument = match mode {
        Autostart::Background => format!(" {BACKGROUND_AUTOSTART_ARG}"),
        _ => String::new(),
    };
    key.set_string(AUTOSTART_NAME, &format!("\"{}\"{argument}", exe.display()))
        .map_err(reg_error)
}
