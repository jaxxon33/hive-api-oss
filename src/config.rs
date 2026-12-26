//! Configuration, from the environment only. Variable names prefer `HIVE_*`
//! and fall back to the names buzz-ui used so an existing env file keeps
//! working. Nothing here has a deployment-specific default.

use std::path::PathBuf;

use crate::error::{Error, Res};
use crate::hex_id::{assert_hex64, assert_uuid};

/// Everything the service needs to know about its deployment.
#[derive(Debug, Clone)]
pub struct Config {
    /// Postgres connection string for the relay database (read-only use).
    pub database_url: String,
    /// The relay's community id (lowercase UUID).
    pub community_id: String,
    /// Owner pubkey (lowercase hex).
    pub owner_pubkey: String,
    /// Extra pubkeys counted as the owner in triage (`HIVE_OWNER_ALIASES`,
    /// comma separated): devices with their own posting key, such as an Apple
    /// TV. Never owner for authentication.
    pub owner_aliases: Vec<String>,
    /// Agents the New Project screen offers as one "Core team" pick
    /// (`HIVE_CORE_AGENTS`, comma-separated hex pubkeys).
    pub core_agents: Vec<String>,
    /// Optional preferred display order for agent names (`HIVE_AGENT_ORDER`,
    /// comma-separated lowercase names). Remaining agents sort alphabetically.
    pub agent_order: Vec<String>,
    /// Display label for the owner in thread labels.
    pub owner_label: String,
    /// Public origins the API is served from, without trailing slashes.
    pub public_origins: Vec<String>,
    /// Relay websocket URL, returned by `/api/chat/config`.
    pub relay_url: String,
    /// Relay host, returned as `mediaHost`.
    pub relay_host: String,
    /// URL the apps sign NIP-98 events for when posting to the relay.
    pub nip98_events_url: String,
    /// Listen address.
    pub bind_host: String,
    /// Listen port.
    pub port: u16,
    /// Base state directory (before the community/owner subdirectories).
    pub state_base: PathBuf,
    /// Directory holding `buzz-acp-<name>.env` agent files.
    pub agents_dir: PathBuf,
    /// Home directory, used to discover agent model configuration.
    pub home: PathBuf,
    /// Optional quota feed URL.
    pub usage_source_url: Option<String>,
    /// Bearer token for [`Config::usage_source_url`].
    pub usage_source_token: Option<String>,
    /// Optional JSON file mapping agents to quota pools
    /// (`HIVE_AGENT_POOLS_FILE`), for the rings on agent tiles.
    pub agent_pools_file: Option<PathBuf>,
    /// Default OpenAI-compatible base URL shown for local agents.
    pub openai_compat_base_url: String,
    /// Base URL of the host-activity service behind `/api/gx10/system`.
    pub ui_base_url: String,
    /// Write thread titles with the OpenAI-compatible model (`HIVE_TITLES`,
    /// on unless `off`).
    pub titles_enabled: bool,
    /// Model for thread titles (`HIVE_TITLE_MODEL`); empty = the first listed.
    pub title_model: String,
    /// Relay media bucket (S3/MinIO), for `/api/triage/media`. `None` when
    /// `HIVE_MEDIA_S3_ENDPOINT` is unset.
    pub media_s3: Option<crate::media::S3Settings>,
    /// APNs settings for push notifications; `None` unless
    /// `HIVE_APNS_KEY_FILE`, `HIVE_APNS_KEY_ID` and `HIVE_APNS_TEAM_ID` are set.
    pub apns: Option<crate::push::ApnsSettings>,
    /// FCM settings for Android push; `None` unless
    /// `HIVE_FCM_SERVICE_ACCOUNT_FILE` is set.
    pub fcm: Option<crate::push::FcmSettings>,
    /// Google Drive video; `None` unless `HIVE_DRIVE_SERVICE_ACCOUNT_FILE` is set.
    pub drive: Option<crate::drive::DriveSettings>,
    /// Desktop live view over SSH; `None` unless `HIVE_DESKTOP_SSH_HOST`,
    /// `HIVE_DESKTOP_SSH_KEY` and `HIVE_DESKTOP_KNOWN_HOSTS` are all set.
    pub desktop: Option<crate::desktop::DesktopSettings>,
    /// Set when only some of the desktop variables are present (the feature
    /// stays off); `main` logs it.
    pub desktop_warning: Option<String>,
    /// `HIVE_DISPLAY_BRIDGE_URL`: the optional service that turns TVs on and off
    /// (see `docs/DISPLAYS.md`).
    pub display_bridge_url: Option<String>,
    /// `HIVE_DISPLAY_URL`: the address people open on a new display, when it is
    /// not the first public origin followed by `/tv`.
    pub display_url: Option<String>,
    /// HTTPS origin of the worker-side owner control service. Public metadata
    /// only: hive-api never proxies its cookies, pictures or typed input.
    pub desktop_control_origin: Option<String>,
    /// `HIVE_REQUIRE_AUTH=1`: every route except `/api/version` and
    /// `/api/auth/*` needs the owner or a paired device (self-hosted servers).
    pub require_auth: bool,
    /// `HIVE_REQUIRE_AUTH=report`: nothing is refused, but every kind of
    /// caller that `1` would refuse is logged once, so an existing deployment
    /// can find its unpaired clients before turning it on.
    pub auth_report: bool,
    /// Built web app served at `/hive/`; off when unset.
    pub web_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthMode {
    Open,
    Report,
    Require,
}

/// `HIVE_REQUIRE_AUTH`. A value that is not understood stops the server: it
/// must never quietly mean "open".
fn auth_mode(lookup: &dyn Fn(&str) -> Option<String>) -> Res<AuthMode> {
    let value = nonempty(lookup, "HIVE_REQUIRE_AUTH").unwrap_or_default().to_ascii_lowercase();
    match value.as_str() {
        "1" | "true" | "on" | "yes" => Ok(AuthMode::Require),
        "report" => Ok(AuthMode::Report),
        "" | "0" | "false" | "off" | "no" => Ok(AuthMode::Open),
        _ => Err(Error::new("HIVE_REQUIRE_AUTH must be 1, report or 0")),
    }
}

fn desktop_control_origin(lookup: &dyn Fn(&str) -> Option<String>) -> Res<Option<String>> {
    let Some(raw) = nonempty(lookup, "HIVE_DESKTOP_CONTROL_ORIGIN") else { return Ok(None) };
    let url = reqwest::Url::parse(&raw).map_err(|_| Error::new("invalid HIVE_DESKTOP_CONTROL_ORIGIN"))?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::new("HIVE_DESKTOP_CONTROL_ORIGIN must be an HTTPS origin"));
    }
    Ok(Some(url.origin().ascii_serialization()))
}

fn nonempty(lookup: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    lookup(name).map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn media_s3(lookup: &dyn Fn(&str) -> Option<String>) -> Res<Option<crate::media::S3Settings>> {
    let Some(endpoint) = nonempty(lookup, "HIVE_MEDIA_S3_ENDPOINT") else {
        return Ok(None);
    };
    let required = |name: &str| {
        nonempty(lookup, name).ok_or_else(|| Error::new(format!("{name} is required with HIVE_MEDIA_S3_ENDPOINT")))
    };
    Ok(Some(crate::media::S3Settings {
        endpoint,
        bucket: nonempty(lookup, "HIVE_MEDIA_S3_BUCKET").unwrap_or_else(|| "buzz-media".into()),
        region: nonempty(lookup, "HIVE_MEDIA_S3_REGION").unwrap_or_else(|| "us-east-1".into()),
        access_key: required("HIVE_MEDIA_S3_ACCESS_KEY")?,
        secret_key: required("HIVE_MEDIA_S3_SECRET_KEY")?,
    }))
}

fn apns(lookup: &dyn Fn(&str) -> Option<String>) -> Option<crate::push::ApnsSettings> {
    Some(crate::push::ApnsSettings {
        key_file: PathBuf::from(nonempty(lookup, "HIVE_APNS_KEY_FILE")?),
        key_id: nonempty(lookup, "HIVE_APNS_KEY_ID")?,
        team_id: nonempty(lookup, "HIVE_APNS_TEAM_ID")?,
        topic: nonempty(lookup, "HIVE_APNS_TOPIC").unwrap_or_else(|| "au.net.x.hive2pad".into()),
    })
}

fn drive(lookup: &dyn Fn(&str) -> Option<String>) -> Option<crate::drive::DriveSettings> {
    Some(crate::drive::DriveSettings {
        service_account_file: PathBuf::from(nonempty(lookup, "HIVE_DRIVE_SERVICE_ACCOUNT_FILE")?),
    })
}

fn fcm(lookup: &dyn Fn(&str) -> Option<String>) -> Option<crate::push::FcmSettings> {
    Some(crate::push::FcmSettings {
        service_account_file: PathBuf::from(nonempty(lookup, "HIVE_FCM_SERVICE_ACCOUNT_FILE")?),
    })
}

/// The desktop SSH settings. All of host, key and known-hosts file must be
/// set for the feature to be on; the user defaults to `hive-desktop`. Present
/// values are validated here because they end up in a fixed `ssh` argv.
fn desktop(lookup: &dyn Fn(&str) -> Option<String>) -> Res<(Option<crate::desktop::DesktopSettings>, Option<String>)> {
    let host = nonempty(lookup, "HIVE_DESKTOP_SSH_HOST");
    let key = nonempty(lookup, "HIVE_DESKTOP_SSH_KEY");
    let known_hosts = nonempty(lookup, "HIVE_DESKTOP_KNOWN_HOSTS");
    let user = nonempty(lookup, "HIVE_DESKTOP_SSH_USER");
    let (Some(host), Some(key), Some(known_hosts)) = (host.clone(), key.clone(), known_hosts.clone()) else {
        let any = host.is_some() || key.is_some() || known_hosts.is_some();
        let warning = any.then(|| {
            "desktop view is off: HIVE_DESKTOP_SSH_HOST, HIVE_DESKTOP_SSH_KEY and HIVE_DESKTOP_KNOWN_HOSTS must all be set"
                .to_string()
        });
        return Ok((None, warning));
    };
    let settings = crate::desktop::DesktopSettings::new(
        &host,
        user.as_deref().unwrap_or("hive-desktop"),
        PathBuf::from(key),
        PathBuf::from(known_hosts),
    )?;
    Ok((Some(settings), None))
}

/// A bad bridge address stops the start, like the other settings.
fn display_bridge(lookup: &dyn Fn(&str) -> Option<String>) -> Res<Option<String>> {
    let Some(url) = nonempty(lookup, "HIVE_DISPLAY_BRIDGE_URL") else { return Ok(None) };
    crate::displays::Bridge::new(&url).map(|_| Some(url))
}

fn first(lookup: &dyn Fn(&str) -> Option<String>, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| nonempty(lookup, name))
}

impl Config {
    /// Read the process environment.
    pub fn from_env() -> Res<Self> {
        Self::from_lookup(&|name| std::env::var(name).ok())
    }

    /// Build from any variable source (tests pass a map).
    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Res<Self> {
        let database_url = nonempty(lookup, "DATABASE_URL").ok_or_else(|| Error::new("DATABASE_URL is required"))?;
        let community_id = first(lookup, &["HIVE_COMMUNITY_ID", "BUZZ_COMMUNITY_ID"])
            .ok_or_else(|| Error::new("HIVE_COMMUNITY_ID is required"))
            .and_then(|v| assert_uuid(&v))?;
        let owner_pubkey = first(lookup, &["HIVE_OWNER_PUBKEY", "BUZZ_OWNER_PUBKEY"])
            .ok_or_else(|| Error::new("HIVE_OWNER_PUBKEY is required"))
            .and_then(|v| assert_hex64(&v, "owner pubkey"))?;
        let owner_aliases = nonempty(lookup, "HIVE_OWNER_ALIASES")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(|a| assert_hex64(a, "owner alias"))
            .collect::<Res<Vec<_>>>()?;
        let core_agents = nonempty(lookup, "HIVE_CORE_AGENTS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(|a| assert_hex64(a, "core agent"))
            .collect::<Res<Vec<_>>>()?;
        let agent_order = nonempty(lookup, "HIVE_AGENT_ORDER")
            .unwrap_or_default()
            .split(',')
            .map(|name| name.trim().to_ascii_lowercase())
            .filter(|name| !name.is_empty())
            .collect();
        let home = nonempty(lookup, "HOME").map(PathBuf::from);
        let state_base = match first(lookup, &["HIVE_STATE_DIR", "BUZZ_UI_STATE_DIR"]) {
            Some(dir) => PathBuf::from(dir),
            None => home
                .clone()
                .ok_or_else(|| Error::new("set HIVE_STATE_DIR (HOME is not set)"))?
                .join(".local")
                .join("state")
                .join("buzz-ui"),
        };
        let agents_dir = match first(lookup, &["HIVE_AGENTS_DIR", "BUZZ_AGENTS_DIR"]) {
            Some(dir) => PathBuf::from(dir),
            None => home.clone().unwrap_or_default().join(".config").join("buzz-agents"),
        };
        let relay_host = first(lookup, &["HIVE_RELAY_HOST", "BUZZ_RELAY_HOST"]).unwrap_or_default();
        let nip98_events_url =
            first(lookup, &["HIVE_NIP98_EVENTS_URL", "BUZZ_NIP98_EVENTS_URL"]).unwrap_or_else(|| {
                if relay_host.is_empty() {
                    String::new()
                } else {
                    format!("https://{relay_host}/events")
                }
            });
        let public_origins = first(lookup, &["HIVE_PUBLIC_ORIGINS", "BUZZ_UI_PUBLIC_ORIGINS"])
            .unwrap_or_default()
            .split(',')
            .map(|origin| origin.trim().trim_end_matches('/').to_string())
            .filter(|origin| !origin.is_empty())
            .collect();
        let port_text = first(lookup, &["HIVE_PORT", "PORT"]).unwrap_or_else(|| "3100".into());
        let port = port_text.parse::<u16>().map_err(|_| Error::new(format!("invalid port: {port_text}")))?;
        let (desktop, desktop_warning) = desktop(lookup)?;
        let auth_mode = auth_mode(lookup)?;
        Ok(Self {
            database_url,
            community_id,
            owner_pubkey,
            owner_aliases,
            core_agents,
            agent_order,
            owner_label: nonempty(lookup, "HIVE_OWNER_LABEL").unwrap_or_else(|| "Owner".into()),
            public_origins,
            relay_url: first(lookup, &["HIVE_RELAY_URL", "BUZZ_RELAY_URL"]).unwrap_or_default(),
            relay_host,
            nip98_events_url,
            bind_host: first(lookup, &["HIVE_BIND_HOST", "BUZZ_BIND_HOST"]).unwrap_or_else(|| "127.0.0.1".into()),
            port,
            state_base,
            agents_dir,
            home: home.unwrap_or_default(),
            usage_source_url: nonempty(lookup, "HIVE_USAGE_SOURCE_URL"),
            usage_source_token: nonempty(lookup, "HIVE_USAGE_SOURCE_TOKEN"),
            agent_pools_file: nonempty(lookup, "HIVE_AGENT_POOLS_FILE").map(PathBuf::from),
            openai_compat_base_url: first(lookup, &["HIVE_OPENAI_COMPAT_BASE_URL", "OPENAI_COMPAT_BASE_URL"])
                .unwrap_or_default(),
            ui_base_url: first(lookup, &["HIVE_UI_BASE_URL", "UI_BASE_URL"]).unwrap_or_default(),
            titles_enabled: nonempty(lookup, "HIVE_TITLES").is_none_or(|v| !v.eq_ignore_ascii_case("off")),
            title_model: nonempty(lookup, "HIVE_TITLE_MODEL").unwrap_or_default(),
            media_s3: media_s3(lookup)?,
            apns: apns(lookup),
            fcm: fcm(lookup),
            drive: drive(lookup),
            desktop,
            desktop_warning,
            desktop_control_origin: desktop_control_origin(lookup)?,
            display_bridge_url: display_bridge(lookup)?,
            display_url: nonempty(lookup, "HIVE_DISPLAY_URL"),
            require_auth: auth_mode == AuthMode::Require,
            auth_report: auth_mode == AuthMode::Report,
            web_dir: nonempty(lookup, "HIVE_WEB_DIR").map(PathBuf::from),
        })
    }

    /// `<base>/<community>/<owner>`: the directory buzz-ui keeps its files in.
    pub fn state_dir(&self) -> PathBuf {
        self.state_base.join(&self.community_id).join(&self.owner_pubkey)
    }

    /// `triage.json`.
    pub fn triage_store_path(&self) -> PathBuf {
        self.state_dir().join("triage.json")
    }

    /// `triage-auth.json`.
    pub fn auth_store_path(&self) -> PathBuf {
        self.state_dir().join("triage-auth.json")
    }

    /// `proposal-token.sha256`: sha256 of the beekeeper's bearer token.
    pub fn proposal_token_hash_path(&self) -> PathBuf {
        self.state_dir().join("proposal-token.sha256")
    }

    /// A config for tests, pointing at `state_base`.
    pub fn for_tests(state_base: PathBuf) -> Self {
        Self {
            database_url: String::new(),
            community_id: "00000000-0000-4000-8000-000000000001".into(),
            owner_pubkey: "7".repeat(64),
            owner_aliases: Vec::new(),
            core_agents: Vec::new(),
            agent_order: Vec::new(),
            owner_label: "Owner".into(),
            public_origins: vec!["https://hive.example.test".into()],
            relay_url: "wss://relay.example.test".into(),
            relay_host: "relay.example.test".into(),
            nip98_events_url: "https://relay.example.test/events".into(),
            bind_host: "127.0.0.1".into(),
            port: 3100,
            state_base,
            agents_dir: PathBuf::from("/nonexistent/agents"),
            home: PathBuf::from("/nonexistent/home"),
            usage_source_url: None,
            usage_source_token: None,
            agent_pools_file: None,
            openai_compat_base_url: "http://llm.example.test/v1".into(),
            ui_base_url: String::new(),
            titles_enabled: false,
            title_model: String::new(),
            media_s3: None,
            apns: None,
            fcm: None,
            drive: None,
            desktop: None,
            desktop_warning: None,
            desktop_control_origin: None,
            display_bridge_url: None,
            display_url: None,
            require_auth: false,
            auth_report: false,
            web_dir: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup(map: HashMap<&'static str, &'static str>) -> impl Fn(&str) -> Option<String> {
        move |name| map.get(name).map(|v| v.to_string())
    }

    const COMMUNITY: &str = "12345678-1234-4234-8234-123456789abc";

    #[test]
    fn an_unknown_sign_in_setting_is_an_error_not_open() {
        let mode = |value: &'static str| auth_mode(&lookup(HashMap::from([("HIVE_REQUIRE_AUTH", value)])));
        assert_eq!(mode("1"), Ok(AuthMode::Require));
        assert_eq!(mode("Yes"), Ok(AuthMode::Require));
        assert_eq!(mode("report"), Ok(AuthMode::Report));
        assert_eq!(mode("off"), Ok(AuthMode::Open));
        assert_eq!(auth_mode(&lookup(HashMap::new())), Ok(AuthMode::Open));
        assert!(mode("enable").is_err());
    }

    #[test]
    fn requires_database_community_and_owner() {
        let owner = "ab".repeat(32);
        let owner: &'static str = Box::leak(owner.into_boxed_str());
        let ok = lookup(HashMap::from([
            ("DATABASE_URL", "postgres://x"),
            ("HIVE_COMMUNITY_ID", COMMUNITY),
            ("HIVE_OWNER_PUBKEY", owner),
            ("HOME", "/home/svc"),
        ]));
        let cfg = Config::from_lookup(&ok).expect("config");
        assert_eq!(cfg.bind_host, "127.0.0.1");
        assert_eq!(cfg.port, 3100);
        assert_eq!(
            cfg.triage_store_path(),
            PathBuf::from(format!("/home/svc/.local/state/buzz-ui/{COMMUNITY}/{owner}/triage.json"))
        );
        assert!(Config::from_lookup(&lookup(HashMap::new())).is_err());
    }

    #[test]
    fn core_agents_are_parsed_and_checked() {
        let owner: &'static str = Box::leak("cd".repeat(32).into_boxed_str());
        let core: &'static str = Box::leak(format!("{}, {}", "AB".repeat(32), "ef".repeat(32)).into_boxed_str());
        let base = [
            ("DATABASE_URL", "postgres://x"),
            ("BUZZ_COMMUNITY_ID", COMMUNITY),
            ("HIVE_OWNER_PUBKEY", owner),
            ("HIVE_STATE_DIR", "/s"),
        ];
        let cfg = Config::from_lookup(&lookup(HashMap::from(base))).expect("config");
        assert!(cfg.core_agents.is_empty());
        let mut with_core = HashMap::from(base);
        with_core.insert("HIVE_CORE_AGENTS", core);
        let cfg = Config::from_lookup(&lookup(with_core.clone())).expect("config");
        assert_eq!(cfg.core_agents, vec!["ab".repeat(32), "ef".repeat(32)]);
        with_core.insert("HIVE_CORE_AGENTS", "not-a-key");
        assert!(Config::from_lookup(&lookup(with_core)).is_err());
    }

    #[test]
    fn hive_names_win_and_origins_are_normalized() {
        let owner = "cd".repeat(32);
        let owner: &'static str = Box::leak(owner.into_boxed_str());
        let cfg = Config::from_lookup(&lookup(HashMap::from([
            ("DATABASE_URL", "postgres://x"),
            ("BUZZ_COMMUNITY_ID", COMMUNITY),
            ("HIVE_OWNER_PUBKEY", owner),
            ("BUZZ_UI_STATE_DIR", "/old"),
            ("HIVE_STATE_DIR", "/new"),
            ("HIVE_PUBLIC_ORIGINS", "https://a.example:3100/, https://b.example"),
            ("BUZZ_RELAY_HOST", "relay.example"),
        ])))
        .expect("config");
        assert_eq!(cfg.state_base, PathBuf::from("/new"));
        assert_eq!(cfg.public_origins, vec!["https://a.example:3100", "https://b.example"]);
        assert_eq!(cfg.nip98_events_url, "https://relay.example/events");
    }

    #[test]
    fn desktop_is_off_unless_host_key_and_known_hosts_are_all_set() {
        let owner: &'static str = Box::leak("cd".repeat(32).into_boxed_str());
        let base = [
            ("DATABASE_URL", "postgres://x"),
            ("HIVE_COMMUNITY_ID", COMMUNITY),
            ("HIVE_OWNER_PUBKEY", owner),
            ("HIVE_STATE_DIR", "/s"),
        ];
        let cfg = Config::from_lookup(&lookup(HashMap::from(base))).expect("config");
        assert!(cfg.desktop.is_none() && cfg.desktop_warning.is_none());
        let mut partial = HashMap::from(base);
        partial.insert("HIVE_DESKTOP_SSH_HOST", "desktop.example");
        let cfg = Config::from_lookup(&lookup(partial.clone())).expect("config");
        assert!(cfg.desktop.is_none() && cfg.desktop_warning.is_some());
        partial.insert("HIVE_DESKTOP_SSH_KEY", "/var/lib/hive-api/desktop_owner_key");
        partial.insert("HIVE_DESKTOP_KNOWN_HOSTS", "/etc/hive-api/desktop_known_hosts");
        let cfg = Config::from_lookup(&lookup(partial.clone())).expect("config");
        let desktop = cfg.desktop.expect("on");
        assert_eq!((desktop.user.as_str(), desktop.host.as_str()), ("hive-desktop", "desktop.example"));
        partial.insert("HIVE_DESKTOP_SSH_USER", "viewer");
        let cfg = Config::from_lookup(&lookup(partial.clone())).expect("config");
        assert_eq!(cfg.desktop.map(|d| d.user), Some("viewer".to_string()));
        // Values that would change the argv are refused, not passed on.
        for (name, bad) in [
            ("HIVE_DESKTOP_SSH_HOST", "-oProxyCommand=x"),
            ("HIVE_DESKTOP_SSH_HOST", "a b"),
            ("HIVE_DESKTOP_SSH_USER", "root@evil"),
            ("HIVE_DESKTOP_SSH_KEY", "relative/key"),
            ("HIVE_DESKTOP_KNOWN_HOSTS", "/etc/x\nfoo"),
        ] {
            let mut env = partial.clone();
            env.insert(name, bad);
            assert!(Config::from_lookup(&lookup(env)).is_err(), "{name}={bad}");
        }
    }

    #[test]
    fn buzz_ui_state_dir_is_honoured() {
        let owner = "cd".repeat(32);
        let owner: &'static str = Box::leak(owner.into_boxed_str());
        let cfg = Config::from_lookup(&lookup(HashMap::from([
            ("DATABASE_URL", "postgres://x"),
            ("HIVE_COMMUNITY_ID", COMMUNITY),
            ("HIVE_OWNER_PUBKEY", owner),
            ("BUZZ_UI_STATE_DIR", "/old"),
        ])))
        .expect("config");
        assert_eq!(cfg.state_base, PathBuf::from("/old"));
    }

    #[test]
    fn owner_control_origin_is_https_only_and_optional() {
        assert!(desktop_control_origin(&|_| None).expect("unset").is_none());
        assert_eq!(
            desktop_control_origin(&|_| Some("https://worker.test/".into())).expect("origin"),
            Some("https://worker.test".into())
        );
        for bad in [
            "http://worker.test",
            "https://user:pass@worker.test",
            "https://worker.test/path",
            "https://worker.test/?query",
            "https://worker.test/#fragment",
        ] {
            assert!(desktop_control_origin(&|_| Some(bad.into())).is_err(), "{bad}");
        }
    }

    #[test]
    fn agent_order_parses_comma_separated_names() {
        let env = HashMap::from([
            ("DATABASE_URL", "postgres://x"),
            ("HIVE_COMMUNITY_ID", COMMUNITY),
            ("HIVE_OWNER_PUBKEY", "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd"),
            ("HIVE_STATE_DIR", "/s"),
            ("HIVE_AGENT_ORDER", " Worker-B , , worker-a "),
        ]);
        let cfg = Config::from_lookup(&lookup(env)).expect("config");
        assert_eq!(cfg.agent_order, vec!["worker-b", "worker-a"]);
    }
}
