use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use tempfile::NamedTempFile;

use crate::config::Config;

/// User settings are shared by the GUI, autostart, and the CLI.
pub struct Profile {
    path: PathBuf,
}

impl Profile {
    pub fn open(explicit: Option<PathBuf>) -> io::Result<(Self, Config)> {
        if let Some(path) = explicit {
            let config = load(&path)?;
            return Ok((Self { path }, config));
        }

        let legacy = env::current_exe()?.with_file_name("routes.json");
        Self::open_default(profile_path()?, &legacy)
    }

    fn open_default(path: PathBuf, legacy: &Path) -> io::Result<(Self, Config)> {
        let profile = Self { path };
        match load(&profile.path) {
            Ok(config) => return Ok((profile, config)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }

        // Import a settings file from an older release only when no profile exists.
        let config = match load(legacy) {
            Ok(config) => config,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok((profile, Config::default()));
            }
            Err(error) => return Err(error),
        };
        let config = match profile.write(&config, false) {
            Ok(()) => config,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => load(&profile.path)?,
            Err(error) => return Err(error),
        };
        Ok((profile, config))
    }

    pub fn save(&self, config: &Config) -> io::Result<()> {
        self.write(config, true)
    }

    fn write(&self, config: &Config, replace: bool) -> io::Result<()> {
        let folder = self
            .path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(folder)?;
        let mut file = NamedTempFile::new_in(folder)?;
        serde_json::to_writer_pretty(&mut file, config)?;
        file.write_all(b"\n")?;
        file.as_file().sync_all()?;
        if replace {
            file.persist(&self.path)
        } else {
            file.persist_noclobber(&self.path)
        }
        .map(|_| ())
        .map_err(|error| error.error)
    }
}

fn load(path: &Path) -> io::Result<Config> {
    Config::load(path)
        .map_err(|error| io::Error::new(error.kind(), format!("{} · {error}", path.display())))
}

fn profile_path() -> io::Result<PathBuf> {
    #[cfg(windows)]
    let path = env_path("LOCALAPPDATA").map(|base| base.join("AntigravityRoute"));

    #[cfg(not(windows))]
    let path = env_path("XDG_CONFIG_HOME")
        .or_else(|| env_path("HOME").map(|home| home.join(".config")))
        .map(|base| base.join("antigravity-route"));

    path.map(|base| base.join("settings.dat")).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "Не найден каталог настроек пользователя.",
        )
    })
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Route;

    #[test]
    fn runs_with_built_in_settings_and_persists_updates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("user").join("settings.dat");
        let legacy = dir.path().join("routes.json");
        let (profile, config) = Profile::open_default(path.clone(), &legacy).unwrap();
        assert_eq!(config.routes, vec![Route::Direct]);
        assert!(!path.exists());

        let config = config
            .with_route_fields("direct", "socks5://127.0.0.1:1080")
            .unwrap();
        profile.save(&config).unwrap();
        profile.save(&config).unwrap();
        let (_, reloaded) = Profile::open_default(path, &legacy).unwrap();
        assert_eq!(reloaded.routes, config.routes);
    }

    #[test]
    fn imports_previous_release_once() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("routes.json");
        let path = dir.path().join("settings.dat");
        let old = Config::default()
            .with_route_fields("127.0.0.1:8080", "direct")
            .unwrap();
        Profile {
            path: legacy.clone(),
        }
        .save(&old)
        .unwrap();
        let (profile, imported) = Profile::open_default(path.clone(), &legacy).unwrap();
        assert_eq!(imported.routes, old.routes);

        let new = Config::default();
        profile.save(&new).unwrap();
        let (_, reloaded) = Profile::open_default(path, &legacy).unwrap();
        assert_eq!(reloaded.routes, new.routes);
        assert_eq!(Config::load(&legacy).unwrap().routes, old.routes);
    }
}
