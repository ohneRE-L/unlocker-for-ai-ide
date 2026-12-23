use std::{collections::BTreeSet, fs, io, net::IpAddr, path::Path, time::Duration};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Route {
    Direct,
    HttpProxy { address: String },
    Socks5 { address: String },
}

impl Route {
    pub fn label(&self) -> String {
        match self {
            Self::Direct => "direct".to_owned(),
            Self::HttpProxy { address } => address.clone(),
            Self::Socks5 { address } => format!("socks5://{address}"),
        }
    }

    pub fn safe_label(&self) -> String {
        match self {
            Self::HttpProxy { address } => mask_proxy_address(address),
            Self::Socks5 { address } => format!("socks5://{}", mask_socks5_address(address)),
            Self::Direct => "direct".to_owned(),
        }
    }

    pub fn parse_field(value: &str) -> Self {
        let value = value.trim();
        if value.eq_ignore_ascii_case("direct") {
            Self::Direct
        } else if let Some(address) = value
            .strip_prefix("socks5://")
            .or_else(|| value.strip_prefix("SOCKS5://"))
        {
            Self::Socks5 {
                address: address.trim().to_owned(),
            }
        } else {
            let address = value
                .strip_prefix("http://")
                .or_else(|| value.strip_prefix("HTTP://"))
                .unwrap_or(value);
            Self::HttpProxy {
                address: address.trim().to_owned(),
            }
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_client() -> String {
    "app".to_owned()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub hosts: BTreeSet<String>,
    pub check_host: String,
    pub timeout_seconds: u64,
    #[serde(default = "default_true")]
    pub system_proxy: bool,
    #[serde(default = "default_client")]
    pub client: String,
    pub routes: Vec<Route>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hosts: [
                "antigravity.google",
                "accounts.google.com",
                "*.googleapis.com",
                "*.googleusercontent.com",
                "*.openai.com",
                "chatgpt.com",
                "*.anthropic.com",
                "claude.ai",
                "antigravity-hub-auto-updater-974169037036.us-central1.run.app",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            check_host: "antigravity.google".to_owned(),
            timeout_seconds: 5,
            system_proxy: default_true(),
            client: default_client(),
            routes: vec![Route::Direct],
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> io::Result<Self> {
        let contents = fs::read_to_string(path)?;
        Self::parse(&contents)
    }

    pub fn parse(contents: &str) -> io::Result<Self> {
        let config: Self = serde_json::from_str(contents.trim_start_matches('\u{feff}'))?;
        config.validate()
    }

    pub fn with_routes(mut self, values: &[String]) -> io::Result<Self> {
        self.routes = values
            .iter()
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(Route::parse_field)
            .collect();
        self.validate()
    }

    pub fn with_route_fields(mut self, primary: &str, backup: &str) -> io::Result<Self> {
        let primary = primary.trim();
        if primary.is_empty() {
            return Err(invalid("Укажите основной маршрут, например direct."));
        }
        let extra = self.routes.into_iter().skip(2);
        self.routes = [primary, backup.trim()]
            .into_iter()
            .filter(|value| !value.is_empty())
            .map(Route::parse_field)
            .chain(extra)
            .collect();
        self.validate()
    }

    fn validate(mut self) -> io::Result<Self> {
        self.hosts = self
            .hosts
            .iter()
            .map(|host| {
                host_pattern(host).ok_or_else(|| {
                    invalid("Укажите в hosts точные DNS-имена или маски вида *.googleapis.com.")
                })
            })
            .collect::<Result<_, _>>()?;
        self.check_host = hostname(&self.check_host)
            .filter(|host| host_matches(host, &self.hosts))
            .ok_or_else(|| invalid("Имя check_host должно входить в hosts (или подходить под маску)."))?;
        if !(1..=60).contains(&self.timeout_seconds) {
            return Err(invalid("Укажите timeout_seconds от 1 до 60."));
        }
        if self.routes.is_empty() || self.routes.len() > 8 {
            return Err(invalid("Укажите от одного до восьми маршрутов."));
        }
        for route in &self.routes {
            match route {
                Route::Direct => {}
                Route::HttpProxy { address } => {
                    if split_http_proxy(address).is_none() {
                        return Err(invalid(
                            "Для http_proxy укажите host:port или user:pass@host:port.",
                        ));
                    }
                }
                Route::Socks5 { address } => {
                    if split_proxy_auth(address).is_none() {
                        return Err(invalid(
                            "Для socks5 укажите host:port или user:pass@host:port.",
                        ));
                    }
                }
            }
        }
        Ok(self)
    }

    pub fn route_timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_seconds)
    }
}

fn is_valid_endpoint(address: &str) -> bool {
    address.rsplit_once(':').is_some_and(|(host, port)| {
        let is_host = hostname(host).is_some()
            || host
                .strip_prefix('[')
                .and_then(|host| host.strip_suffix(']'))
                .is_some_and(|host| host.parse::<std::net::Ipv6Addr>().is_ok());
        port.parse::<u16>().is_ok_and(|port| is_host && port > 0)
    })
}

/// Splits a proxy value (`host:port` or `user:pass@host:port`) into
/// `(endpoint, Option<(username, password)>)`, rejecting CR/LF and empty usernames.
pub fn split_proxy_auth(raw: &str) -> Option<(&str, Option<(&str, &str)>)> {
    let (auth, endpoint) = match raw.rsplit_once('@') {
        Some((userinfo, endpoint)) => {
            let (user, pass) = userinfo.split_once(':')?;
            let has_ctl = |s: &str| s.bytes().any(|b| b == b'\r' || b == b'\n');
            if user.is_empty() || has_ctl(user) || has_ctl(pass) {
                return None;
            }
            (Some((user, pass)), endpoint)
        }
        None => (None, raw),
    };
    is_valid_endpoint(endpoint).then_some((endpoint, auth))
}

/// Splits an HTTP proxy value (`host:port`, `user:pass@host:port`, or with `http://`)
/// into `(endpoint, Option<(username, password)>)`.
pub fn split_http_proxy(raw: &str) -> Option<(&str, Option<(&str, &str)>)> {
    let raw = raw
        .strip_prefix("http://")
        .or_else(|| raw.strip_prefix("HTTP://"))
        .unwrap_or(raw);
    split_proxy_auth(raw)
}

pub fn mask_proxy_address(address: &str) -> String {
    match split_http_proxy(address) {
        Some((endpoint, Some(_))) => format!("***@{endpoint}"),
        Some((endpoint, None)) => endpoint.to_owned(),
        None => address.to_owned(),
    }
}

pub fn mask_socks5_address(address: &str) -> String {
    match split_proxy_auth(address) {
        Some((endpoint, Some(_))) => format!("***@{endpoint}"),
        Some((endpoint, None)) => endpoint.to_owned(),
        None => address.to_owned(),
    }
}

pub fn hostname(name: &str) -> Option<String> {
    let name = name.trim_end_matches('.');
    let valid = !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        });
    valid.then(|| name.to_ascii_lowercase())
}

pub fn host_pattern(pattern: &str) -> Option<String> {
    let trimmed = pattern.trim();
    if let Some(base) = trimmed.strip_prefix("*.") {
        hostname(base).map(|base| format!("*.{base}"))
    } else {
        hostname(trimmed)
    }
}

pub fn host_matches(host: &str, patterns: &BTreeSet<String>) -> bool {
    if patterns.contains(host) {
        return true;
    }
    patterns.iter().any(|pattern| {
        pattern
            .strip_prefix("*.")
            .is_some_and(|base| host.len() > base.len() && host.ends_with(base) && host.as_bytes()[host.len() - base.len() - 1] == b'.')
    })
}

pub fn connect_target(authority: &str, hosts: &BTreeSet<String>) -> Option<String> {
    let (host, port) = authority.rsplit_once(':')?;
    let host = hostname(host)?;
    (port == "443" && host.parse::<IpAddr>().is_err() && host_matches(&host, hosts)).then_some(host)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_profile_allows_google_userinfo_host() {
        let config = Config::default().validate().unwrap();
        assert_eq!(
            connect_target("www.googleapis.com:443", &config.hosts).as_deref(),
            Some("www.googleapis.com")
        );
        assert_eq!(
            connect_target("jetski-webchannel.googleapis.com:443", &config.hosts).as_deref(),
            Some("jetski-webchannel.googleapis.com")
        );
        assert!(connect_target("unconfigured.example.com:443", &config.hosts).is_none());
    }

    #[test]
    fn route_fields_preserve_extra_routes_and_roundtrip() {
        let mut config = Config::default();
        config.routes = vec![
            Route::HttpProxy {
                address: "127.0.0.1:8001".into(),
            },
            Route::HttpProxy {
                address: "127.0.0.1:8002".into(),
            },
            Route::Direct,
        ];
        let updated = config
            .with_route_fields("proxy.example.com:3128", "direct")
            .unwrap();
        assert_eq!(updated.routes.len(), 3);
        assert_eq!(updated.routes[0].label(), "proxy.example.com:3128");
        assert_eq!(updated.routes[1], Route::Direct);
        assert_eq!(updated.routes[2], Route::Direct);
        let parsed = Config::parse(&serde_json::to_string(&updated).unwrap()).unwrap();
        assert_eq!(parsed.routes, updated.routes);
    }

    #[test]
    fn route_fields_reject_invalid_proxy() {
        let config = Config::default();
        assert!(config.clone().with_route_fields("not-a-proxy", "").is_err());
        assert!(config.clone().with_route_fields("socks5://bad", "").is_err());
        assert!(config.with_route_fields("", "direct").is_err());
    }

    #[test]
    fn route_fields_parse_socks5_and_direct() {
        let config = Config::default();
        let updated = config
            .with_route_fields("socks5://127.0.0.1:1080", "direct")
            .unwrap();
        assert_eq!(
            updated.routes[0],
            Route::Socks5 {
                address: "127.0.0.1:1080".into()
            }
        );
        assert_eq!(updated.routes[0].label(), "socks5://127.0.0.1:1080");
        assert_eq!(updated.routes[1], Route::Direct);
    }

    #[test]
    fn http_proxy_auth_parses_and_masks_password() {
        let config = Config::default();
        let updated = config
            .with_route_fields("http://alice:p@ss:word@proxy.example.com:8080", "direct")
            .unwrap();
        let Route::HttpProxy { ref address } = updated.routes[0] else {
            panic!("expected http_proxy");
        };
        assert_eq!(
            split_http_proxy(address),
            Some(("proxy.example.com:8080", Some(("alice", "p@ss:word"))))
        );
        assert_eq!(updated.routes[0].safe_label(), "***@proxy.example.com:8080");

        let base = Config::default();
        assert!(base.clone().with_route_fields(":nopass@127.0.0.1:8080", "").is_err());
        assert!(base.clone().with_route_fields("user@127.0.0.1:8080", "").is_err());
        assert!(base.with_route_fields("user:pa\r\nss@127.0.0.1:8080", "").is_err());
    }

    #[test]
    fn socks5_auth_parses_and_masks_password() {
        let config = Config::default();
        let updated = config
            .with_route_fields("socks5://bob:s3cr3t@127.0.0.1:1080", "direct")
            .unwrap();
        assert_eq!(
            updated.routes[0].safe_label(),
            "socks5://***@127.0.0.1:1080"
        );
        let Route::Socks5 { ref address } = updated.routes[0] else {
            panic!("expected socks5");
        };
        assert_eq!(
            split_proxy_auth(address),
            Some(("127.0.0.1:1080", Some(("bob", "s3cr3t"))))
        );
    }

    #[test]
    fn wildcard_hosts_match_subdomains_only() {
        let hosts = BTreeSet::from(["*.googleapis.com".to_owned(), "antigravity.google".to_owned()]);
        assert_eq!(
            connect_target("jetski-webchannel.googleapis.com:443", &hosts).as_deref(),
            Some("jetski-webchannel.googleapis.com")
        );
        assert_eq!(
            connect_target("a.b.googleapis.com:443", &hosts).as_deref(),
            Some("a.b.googleapis.com")
        );
        assert_eq!(
            connect_target("antigravity.google:443", &hosts).as_deref(),
            Some("antigravity.google")
        );
        assert!(connect_target("evilgoogleapis.com:443", &hosts).is_none());
        assert!(connect_target("googleapis.com:443", &hosts).is_none());
    }
}
