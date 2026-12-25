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
    UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    },
};

const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";
const ENV_KEY: &str = r"Environment";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const AUTOSTART_NAME: &str = "AntigravityRoute";
const BYPASS: &str = "<local>;localhost;127.*;[::1]";
const ENV_NO_PROXY_DEFAULTS: [&str; 3] = ["localhost", "127.0.0.1", "::1"];
pub const BACKGROUND_AUTOSTART_ARG: &str = "--background-at-login";

#[derive(Deserialize, Serialize)]
struct Snapshot {
    pid: u32,
    managed_server: String,
    enabled: Option<u32>,
    server: Option<String>,
    bypass: Option<String>,
    #[serde(default)]
    managed_env_proxy: Option<String>,
    #[serde(default)]
    env_https_proxy: Option<String>,
    #[serde(default)]
    managed_env_gateway: Option<String>,
    #[serde(default)]
    env_gateway_proxy: Option<String>,
    #[serde(default)]
    managed_env_no_proxy: Option<String>,
    #[serde(default)]
    env_no_proxy: Option<String>,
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
        let enabled = optional(key.get_u32("ProxyEnable"))?;
        if enabled == Some(1) {
            return Err(io::Error::other(
                "У пользователя уже включён системный прокси. Сеанс оставлен без изменений.",
            ));
        }
        let env_key = user_environment()?;
        let env_https_proxy = optional(env_key.get_string("HTTPS_PROXY"))?;
        let env_gateway_proxy = optional(env_key.get_string("AGY_LLM_GATEWAY_PROXY_URL"))?;
        let env_no_proxy = optional(env_key.get_string("NO_PROXY"))?;
        let proxy_url = format!("http://{address}");
        let managed_env_proxy = env_https_proxy
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
            .then(|| proxy_url.clone());
        let managed_env_gateway = (managed_env_proxy.is_some()
            && env_gateway_proxy
                .as_deref()
                .is_none_or(|value| value.trim().is_empty()))
        .then_some(proxy_url);
        let managed_env_no_proxy = if managed_env_proxy.is_some() {
            let merged = merge_no_proxy(env_no_proxy.as_deref());
            (env_no_proxy.as_deref() != Some(merged.as_str())).then_some(merged)
        } else {
            None
        };
        let snapshot = Snapshot {
            pid: std::process::id(),
            managed_server: format!("https={address}"),
            enabled,
            server: optional(key.get_string("ProxyServer"))?,
            bypass: optional(key.get_string("ProxyOverride"))?,
            managed_env_proxy,
            env_https_proxy,
            managed_env_gateway,
            env_gateway_proxy,
            managed_env_no_proxy,
            env_no_proxy,
        };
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
        let mut env_changed = false;
        if let Some(value) = &lease.snapshot.managed_env_proxy {
            env_key
                .set_string("HTTPS_PROXY", value)
                .map_err(reg_error)?;
            env_changed = true;
        }
        if let Some(value) = &lease.snapshot.managed_env_gateway {
            env_key
                .set_string("AGY_LLM_GATEWAY_PROXY_URL", value)
                .map_err(reg_error)?;
            env_changed = true;
        }
        if let Some(value) = &lease.snapshot.managed_env_no_proxy {
            env_key.set_string("NO_PROXY", value).map_err(reg_error)?;
            env_changed = true;
        }
        if env_changed {
            broadcast_env_change();
        }
        Ok(lease)
    }

    pub fn env_enabled(&self) -> bool {
        self.snapshot.managed_env_proxy.is_some()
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
    let has_env = snapshot.managed_env_proxy.is_some()
        || snapshot.managed_env_gateway.is_some()
        || snapshot.managed_env_no_proxy.is_some();
    if has_env {
        let env_key = user_environment()?;
        let mut changed = false;
        changed |= restore_if_managed(
            &env_key,
            "HTTPS_PROXY",
            snapshot.managed_env_proxy.as_deref(),
            snapshot.env_https_proxy.as_deref(),
        )?;
        changed |= restore_if_managed(
            &env_key,
            "AGY_LLM_GATEWAY_PROXY_URL",
            snapshot.managed_env_gateway.as_deref(),
            snapshot.env_gateway_proxy.as_deref(),
        )?;
        changed |= restore_if_managed(
            &env_key,
            "NO_PROXY",
            snapshot.managed_env_no_proxy.as_deref(),
            snapshot.env_no_proxy.as_deref(),
        )?;
        if changed {
            broadcast_env_change();
        }
    }
    Ok(())
}

fn restore_if_managed(
    key: &Key,
    name: &str,
    managed: Option<&str>,
    original: Option<&str>,
) -> io::Result<bool> {
    if let Some(managed) = managed
        && optional(key.get_string(name))?.as_deref() == Some(managed)
    {
        restore_text(key, name, original)?;
        return Ok(true);
    }
    Ok(false)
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

fn broadcast_env_change() {
    let section: Vec<u16> = "Environment\0".encode_utf16().collect();
    let mut _result = 0usize;
    // Notify Explorer and shells about HKCU\Environment changes without blocking on hung windows.
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            section.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            2000,
            &mut _result,
        );
    }
}

fn merge_no_proxy(existing: Option<&str>) -> String {
    let Some(existing) = existing.map(str::trim).filter(|value| !value.is_empty()) else {
        return ENV_NO_PROXY_DEFAULTS.join(",");
    };
    let mut entries: Vec<String> = existing
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect();
    let mut changed = false;
    for default in ENV_NO_PROXY_DEFAULTS {
        if !entries.iter().any(|entry| entry.eq_ignore_ascii_case(default)) {
            entries.push(default.to_owned());
            changed = true;
        }
    }
    if changed {
        entries.join(",")
    } else {
        existing.to_owned()
    }
}

fn internet_settings() -> io::Result<Key> {
    CURRENT_USER
        .options()
        .read()
        .write()
        .open(KEY)
        .map_err(reg_error)
}

fn user_environment() -> io::Result<Key> {
    CURRENT_USER
        .options()
        .read()
        .write()
        .open(ENV_KEY)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_no_proxy_preserves_existing_and_adds_loopback() {
        assert_eq!(merge_no_proxy(None), "localhost,127.0.0.1,::1");
        assert_eq!(merge_no_proxy(Some("   ")), "localhost,127.0.0.1,::1");
        assert_eq!(
            merge_no_proxy(Some("corp.local, 127.0.0.1")),
            "corp.local,127.0.0.1,localhost,::1"
        );
        assert_eq!(
            merge_no_proxy(Some("corp.local,localhost,127.0.0.1,::1")),
            "corp.local,localhost,127.0.0.1,::1"
        );
    }

    #[test]
    fn old_snapshot_json_without_env_fields_still_deserializes() {
        let json = r#"{"pid":1,"managed_server":"https=127.0.0.1:53141","enabled":0,"server":null,"bypass":null}"#;
        let snapshot: Snapshot = serde_json::from_str(json).unwrap();
        assert_eq!(snapshot.managed_env_proxy, None);
        assert_eq!(snapshot.managed_env_gateway, None);
        assert_eq!(snapshot.managed_env_no_proxy, None);
    }
}
