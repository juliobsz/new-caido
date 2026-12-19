//! Proxy settings of the open project: an editable draft bound to
//! [`ProxySettings`], field-level validation, Save and Revert.
//!
//! The draft keeps every text field as typed, so an invalid value stays on
//! screen with its error next to it. [`SettingsDraft::compile`] turns it
//! into `ProxySettings` (or field errors keyed like the engine's
//! `SettingsError::field`, e.g. `dns_overrides[1].host`); Save then hands it
//! to `EngineHandle::set_settings`, which validates PEM material too,
//! persists it in the tool store and applies it to new connections.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};

use gpui_kit::*;
use workbench_core::ProxySettings;
use workbench_core::engine::{
    ClientCertificate, DnsOverride, HostPattern, ListenerSpec, SETTINGS_COLLECTION,
    SETTINGS_DOCUMENT, TlsOptions, UpstreamProxy, UpstreamProxyKind,
};

use super::{AppState, ToastLevel};

/// Listen address offered for a new listener.
pub(crate) const DEFAULT_BIND: &str = "127.0.0.1:8080";

/// Upstream proxy choice of the form.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum UpstreamChoice {
    #[default]
    None,
    Http,
    Socks5,
}

impl UpstreamChoice {
    pub(crate) const ALL: [UpstreamChoice; 3] = [Self::None, Self::Http, Self::Socks5];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Http => "HTTP",
            Self::Socks5 => "SOCKS5",
        }
    }
}

/// One listener row as typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ListenerDraft {
    /// Stable key of the row for runtime state; not persisted.
    pub key: u64,
    pub bind: String,
    pub allow_remote: bool,
    pub invisible: bool,
    pub invisible_tls_port: String,
    pub auto_start: bool,
}

impl ListenerDraft {
    pub(crate) fn from_spec(key: u64, spec: &ListenerSpec) -> Self {
        Self {
            key,
            bind: spec.bind.to_string(),
            allow_remote: spec.allow_remote,
            invisible: spec.invisible,
            invisible_tls_port: spec.invisible_tls_port.to_string(),
            auto_start: spec.auto_start,
        }
    }

    /// Parses the row; errors are keyed `listeners[i].<field>`.
    pub(crate) fn spec(&self, index: usize) -> Result<ListenerSpec, Vec<(String, String)>> {
        let mut errors = Vec::new();
        let bind = match parse_bind(&self.bind) {
            Ok(bind) => Some(bind),
            Err(reason) => {
                errors.push((format!("listeners[{index}].bind"), reason));
                None
            }
        };
        if let Some(bind) = bind
            && !bind.ip().is_loopback()
            && !self.allow_remote
        {
            errors.push((
                format!("listeners[{index}].bind"),
                "a non-loopback address needs \"Allow remote clients\"".to_string(),
            ));
        }
        let tls_port = match self.invisible_tls_port.trim().parse::<u16>() {
            Ok(port) if port > 0 => Some(port),
            _ if !self.invisible => Some(443),
            _ => {
                errors.push((
                    format!("listeners[{index}].invisible_tls_port"),
                    "enter a TLS port between 1 and 65535".to_string(),
                ));
                None
            }
        };
        match (bind, tls_port) {
            (Some(bind), Some(invisible_tls_port)) if errors.is_empty() => Ok(ListenerSpec {
                bind,
                allow_remote: self.allow_remote,
                invisible: self.invisible,
                invisible_tls_port,
                auto_start: self.auto_start,
            }),
            _ => Err(errors),
        }
    }
}

/// `127.0.0.1:8080`, `[::1]:8080`, `0.0.0.0:8080` or `localhost:8080`.
pub(crate) fn parse_bind(input: &str) -> Result<SocketAddr, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("enter an address such as 127.0.0.1:8080".to_string());
    }
    if let Some(port) = input.strip_prefix("localhost:") {
        return port
            .parse::<u16>()
            .map(|port| SocketAddr::from(([127, 0, 0, 1], port)))
            .map_err(|_| format!("'{port}' is not a port number"));
    }
    input
        .parse::<SocketAddr>()
        .map_err(|_| format!("'{input}' is not ip:port, such as 127.0.0.1:8080"))
}

/// One mTLS identity as entered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CertDraft {
    pub host: String,
    pub cert_pem: String,
    pub key_pem: String,
    /// File names the PEMs were read from, for display only.
    pub cert_file: Option<String>,
    pub key_file: Option<String>,
}

/// The whole settings form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SettingsDraft {
    pub listeners: Vec<ListenerDraft>,
    pub intercept: bool,
    pub trust_native_roots: bool,
    pub ignore_upstream_errors: bool,
    pub extra_roots_pem: String,
    pub pass_through: Vec<String>,
    pub upstream: UpstreamChoice,
    pub upstream_host: String,
    pub upstream_port: String,
    pub upstream_username: String,
    pub upstream_password: String,
    /// Comma- or newline-separated host patterns.
    pub upstream_bypass: String,
    pub dns: Vec<(String, String)>,
    pub client_certs: Vec<CertDraft>,
}

impl SettingsDraft {
    pub(crate) fn from_settings(settings: &ProxySettings, next_key: &mut u64) -> Self {
        let mut listeners: Vec<_> = settings
            .listeners
            .iter()
            .map(|spec| {
                *next_key += 1;
                ListenerDraft::from_spec(*next_key, spec)
            })
            .collect();
        if listeners.is_empty() {
            *next_key += 1;
            listeners.push(ListenerDraft::from_spec(
                *next_key,
                &ListenerSpec::default(),
            ));
        }
        let (upstream, host, port, user, pass, bypass) = match &settings.upstream_proxy {
            None => (
                UpstreamChoice::None,
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
            ),
            Some(p) => (
                match p.kind {
                    UpstreamProxyKind::Http => UpstreamChoice::Http,
                    UpstreamProxyKind::Socks5 => UpstreamChoice::Socks5,
                },
                p.host.clone(),
                p.port.to_string(),
                p.username.clone().unwrap_or_default(),
                p.password.clone().unwrap_or_default(),
                p.bypass.join(", "),
            ),
        };
        Self {
            listeners,
            intercept: settings.tls.intercept,
            trust_native_roots: settings.tls.trust_native_roots,
            ignore_upstream_errors: settings.tls.ignore_upstream_errors,
            extra_roots_pem: settings.tls.extra_roots_pem.join("\n"),
            pass_through: settings.pass_through.clone(),
            upstream,
            upstream_host: host,
            upstream_port: port,
            upstream_username: user,
            upstream_password: pass,
            upstream_bypass: bypass,
            dns: settings
                .dns_overrides
                .iter()
                .map(|d| (d.host.clone(), d.address.to_string()))
                .collect(),
            client_certs: settings
                .client_certificates
                .iter()
                .map(|c| CertDraft {
                    host: c.host.clone(),
                    cert_pem: c.cert_pem.clone(),
                    key_pem: c.key_pem.clone(),
                    cert_file: None,
                    key_file: None,
                })
                .collect(),
        }
    }

    /// Validates every field the desktop can check and builds the settings.
    /// Errors are keyed like the engine's `SettingsError::field`.
    pub(crate) fn compile(&self) -> Result<ProxySettings, BTreeMap<String, String>> {
        let mut errors = BTreeMap::new();
        let mut listeners = Vec::new();
        for (i, row) in self.listeners.iter().enumerate() {
            match row.spec(i) {
                Ok(spec) => {
                    if spec.bind.port() != 0
                        && listeners.iter().any(|l: &ListenerSpec| l.bind == spec.bind)
                    {
                        errors.insert(
                            format!("listeners[{i}].bind"),
                            format!("{} is used by another listener", spec.bind),
                        );
                    }
                    listeners.push(spec);
                }
                Err(errs) => errors.extend(errs),
            }
        }
        for (i, pattern) in self.pass_through.iter().enumerate() {
            if let Err(reason) = HostPattern::parse(pattern) {
                errors.insert(format!("pass_through[{i}]"), reason);
            }
        }
        let upstream_proxy = match self.upstream {
            UpstreamChoice::None => None,
            choice => {
                let host = self.upstream_host.trim().to_string();
                if host.is_empty() || host.contains(char::is_whitespace) {
                    errors.insert(
                        "upstream_proxy.host".into(),
                        "enter the proxy host name or IP address".into(),
                    );
                }
                let port = match self.upstream_port.trim().parse::<u16>() {
                    Ok(port) if port > 0 => port,
                    _ => {
                        errors.insert(
                            "upstream_proxy.port".into(),
                            "enter a port between 1 and 65535".into(),
                        );
                        0
                    }
                };
                let username =
                    Some(self.upstream_username.trim().to_string()).filter(|u| !u.is_empty());
                let password = Some(self.upstream_password.clone()).filter(|p| !p.is_empty());
                if password.is_some() && username.is_none() {
                    errors.insert(
                        "upstream_proxy.username".into(),
                        "a password needs a username".into(),
                    );
                }
                let bypass = split_list(&self.upstream_bypass);
                for pattern in &bypass {
                    if let Err(reason) = HostPattern::parse(pattern) {
                        errors.insert("upstream_proxy.bypass".into(), reason);
                    }
                }
                Some(UpstreamProxy {
                    kind: if choice == UpstreamChoice::Socks5 {
                        UpstreamProxyKind::Socks5
                    } else {
                        UpstreamProxyKind::Http
                    },
                    host,
                    port,
                    username,
                    password,
                    bypass,
                })
            }
        };
        let mut dns_overrides = Vec::new();
        for (i, (host, address)) in self.dns.iter().enumerate() {
            if let Err(reason) = HostPattern::parse(host) {
                errors.insert(format!("dns_overrides[{i}].host"), reason);
            }
            match address.trim().parse::<IpAddr>() {
                Ok(address) => dns_overrides.push(DnsOverride {
                    host: host.trim().to_string(),
                    address,
                }),
                Err(_) => {
                    errors.insert(
                        format!("dns_overrides[{i}].address"),
                        format!("'{}' is not an IPv4 or IPv6 address", address.trim()),
                    );
                }
            }
        }
        let mut client_certificates = Vec::new();
        for (i, cert) in self.client_certs.iter().enumerate() {
            if let Err(reason) = HostPattern::parse(&cert.host) {
                errors.insert(format!("client_certificates[{i}].host"), reason);
            }
            if !cert.cert_pem.contains("-----BEGIN") {
                errors.insert(
                    format!("client_certificates[{i}].cert_pem"),
                    "choose a PEM certificate file".into(),
                );
            }
            if !cert.key_pem.contains("-----BEGIN") {
                errors.insert(
                    format!("client_certificates[{i}].key_pem"),
                    "choose a PEM private key file".into(),
                );
            }
            client_certificates.push(ClientCertificate {
                host: cert.host.trim().to_string(),
                cert_pem: cert.cert_pem.clone(),
                key_pem: cert.key_pem.clone(),
            });
        }
        let extra = self.extra_roots_pem.trim();
        if !extra.is_empty() && !extra.contains("-----BEGIN CERTIFICATE-----") {
            errors.insert(
                "tls.extra_roots_pem".into(),
                "paste one or more PEM certificates (-----BEGIN CERTIFICATE-----)".into(),
            );
        }
        if !errors.is_empty() {
            return Err(errors);
        }
        Ok(ProxySettings {
            listeners,
            pass_through: self
                .pass_through
                .iter()
                .map(|p| p.trim().to_string())
                .collect(),
            upstream_proxy,
            dns_overrides,
            client_certificates,
            tls: TlsOptions {
                intercept: self.intercept,
                trust_native_roots: self.trust_native_roots,
                extra_roots_pem: if extra.is_empty() {
                    Vec::new()
                } else {
                    vec![extra.to_string()]
                },
                ignore_upstream_errors: self.ignore_upstream_errors,
            },
        })
    }
}

/// Splits a comma- or newline-separated list, dropping blanks.
pub(crate) fn split_list(input: &str) -> Vec<String> {
    input
        .split([',', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Settings form of the open project.
pub(crate) struct ProxySettingsState {
    /// The settings last loaded or saved.
    pub saved: ProxySettings,
    /// Draft form of `saved`, for dirty checks.
    pub baseline: SettingsDraft,
    pub draft: SettingsDraft,
    /// Field errors from the last Save, keyed like `SettingsError::field`.
    pub errors: BTreeMap<String, String>,
    pub saving: bool,
    pub load_error: Option<String>,
    /// Bumped whenever the draft changes on its own (load, revert), so pages
    /// re-sync their inputs.
    pub revision: u64,
    next_key: u64,
}

impl Default for ProxySettingsState {
    fn default() -> Self {
        let mut next_key = 0;
        let saved = ProxySettings::default();
        let draft = SettingsDraft::from_settings(&saved, &mut next_key);
        Self {
            saved,
            baseline: draft.clone(),
            draft,
            errors: BTreeMap::new(),
            saving: false,
            load_error: None,
            revision: 0,
            next_key,
        }
    }
}

impl ProxySettingsState {
    pub(crate) fn dirty(&self) -> bool {
        self.draft != self.baseline
    }

    pub(crate) fn next_key(&mut self) -> u64 {
        self.next_key += 1;
        self.next_key
    }

    fn replace(&mut self, settings: ProxySettings) {
        // Keep the keys of listener rows whose address is unchanged, so a
        // running listener stays attached to its row after a reload.
        let old = std::mem::take(&mut self.draft.listeners);
        let mut draft = SettingsDraft::from_settings(&settings, &mut self.next_key);
        for row in &mut draft.listeners {
            if let Some(prev) = old.iter().find(|p| p.bind == row.bind) {
                row.key = prev.key;
            }
        }
        self.saved = settings;
        self.baseline = draft.clone();
        self.draft = draft;
        self.errors.clear();
        self.revision += 1;
    }

    /// First error whose key starts with `prefix`.
    pub(crate) fn error(&self, prefix: &str) -> Option<String> {
        self.errors
            .iter()
            .find(|(key, _)| key.starts_with(prefix))
            .map(|(_, msg)| msg.clone())
    }
}

impl AppState {
    /// Forgets per-project proxy and automation state when a project job
    /// starts (the engine and its listeners go away with the project).
    pub(crate) fn reset_project_tools(&mut self) {
        self.listeners.reset();
        self.proxy = ProxySettingsState::default();
        self.automation = super::automation::AutomationState::default();
    }

    /// Loads per-project proxy and automation state after a project job,
    /// then starts the listeners marked to start with the project.
    pub(crate) fn project_tools_changed(&mut self, cx: &mut Context<Self>) {
        self.listeners.reset();
        if self.core.project_info().is_none() {
            self.proxy = ProxySettingsState::default();
            self.automation = super::automation::AutomationState::default();
            return;
        }
        self.load_proxy_settings();
        self.load_automation(cx);
        if !self.quit_requested {
            self.auto_start_listeners(cx);
        }
    }

    /// Reads the open project's proxy settings into the form.
    pub(crate) fn load_proxy_settings(&mut self) {
        let result = self
            .core
            .tool_store()
            .map_err(|e| e.to_string())
            .and_then(|store| {
                store
                    .get::<ProxySettings>(SETTINGS_COLLECTION, SETTINGS_DOCUMENT)
                    .map_err(|e| e.to_string())
            });
        match result {
            Ok(settings) => {
                self.proxy.replace(settings.unwrap_or_default());
                self.proxy.load_error = None;
            }
            Err(err) => {
                self.proxy.replace(ProxySettings::default());
                self.proxy.load_error = Some(format!("Could not read the proxy settings: {err}"));
            }
        }
    }

    /// Changes the draft through `f`; clears errors the edit may have fixed.
    pub(crate) fn edit_proxy_draft(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut SettingsDraft),
    ) {
        f(&mut self.proxy.draft);
        cx.notify();
    }

    /// Discards the draft.
    pub fn revert_proxy_settings(&mut self, cx: &mut Context<Self>) {
        self.proxy.draft = self.proxy.baseline.clone();
        self.proxy.errors.clear();
        self.proxy.revision += 1;
        cx.notify();
    }

    /// Validates the draft and persists it through the engine. Field errors
    /// stay inline; the draft is kept either way.
    pub fn save_proxy_settings(&mut self, cx: &mut Context<Self>) {
        if self.proxy.saving {
            return;
        }
        let settings = match self.proxy.draft.compile() {
            Ok(settings) => settings,
            Err(errors) => {
                let count = errors.len();
                self.proxy.errors = errors;
                self.toast(
                    ToastLevel::Error,
                    format!(
                        "Proxy settings not saved: {count} field{} need attention.",
                        if count == 1 { "" } else { "s" }
                    ),
                    cx,
                );
                return;
            }
        };
        let Some(engine) = self.engine() else {
            self.toast(
                ToastLevel::Error,
                "Open a project before saving proxy settings.",
                cx,
            );
            return;
        };
        self.proxy.saving = true;
        self.proxy.errors.clear();
        cx.notify();
        let to_save = settings.clone();
        let work = cx
            .background_executor()
            .spawn(async move { engine.set_settings(to_save) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| {
                this.proxy.saving = false;
                match result {
                    Ok(()) => {
                        let draft_listeners = this.proxy.draft.listeners.clone();
                        this.proxy.saved = settings;
                        // Keep row keys: the saved form is the draft.
                        this.proxy.draft.listeners = draft_listeners;
                        this.proxy.baseline = this.proxy.draft.clone();
                        this.toast(ToastLevel::Success, "Proxy settings saved.", cx);
                    }
                    Err(err) => {
                        let field = engine_field(&err.field);
                        this.proxy.errors.insert(field, err.reason.clone());
                        this.toast(
                            ToastLevel::Error,
                            format!("Proxy settings not saved: {err}"),
                            cx,
                        );
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

/// Maps an engine field to the form's key (extra roots are one text area).
fn engine_field(field: &str) -> String {
    if field.starts_with("tls.extra_roots_pem") {
        "tls.extra_roots_pem".to_string()
    } else if field == "upstream_proxy" {
        "upstream_proxy.host".to_string()
    } else {
        field.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_BIND, SettingsDraft, UpstreamChoice};
    use workbench_core::ProxySettings;
    use workbench_core::engine::{ListenerSpec, UpstreamProxyKind};

    fn draft() -> SettingsDraft {
        let mut key = 0;
        SettingsDraft::from_settings(&ProxySettings::default(), &mut key)
    }

    #[test]
    fn defaults_offer_one_loopback_listener_and_round_trip() {
        let d = draft();
        assert_eq!(d.listeners.len(), 1);
        assert_eq!(d.listeners[0].bind, DEFAULT_BIND);
        let settings = d.compile().unwrap();
        assert_eq!(settings.listeners, vec![ListenerSpec::default()]);
        assert!(settings.tls.intercept);
        let mut key = 10;
        assert_eq!(
            SettingsDraft::from_settings(&settings, &mut key)
                .compile()
                .unwrap(),
            settings
        );
    }

    #[test]
    fn invalid_fields_are_reported_with_engine_keys() {
        let mut d = draft();
        d.listeners[0].bind = "0.0.0.0:8080".into();
        d.pass_through = vec!["ok.test".into(), "bad*pattern".into()];
        d.upstream = UpstreamChoice::Socks5;
        d.upstream_port = "99999".into();
        d.upstream_password = "secret".into();
        d.dns = vec![("app.test".into(), "not-an-ip".into())];
        d.extra_roots_pem = "garbage".into();
        let errors = d.compile().unwrap_err();
        for key in [
            "listeners[0].bind",
            "pass_through[1]",
            "upstream_proxy.host",
            "upstream_proxy.port",
            "upstream_proxy.username",
            "dns_overrides[0].address",
            "tls.extra_roots_pem",
        ] {
            assert!(errors.contains_key(key), "missing {key}: {errors:?}");
        }
        d.listeners[0].allow_remote = true;
        assert!(!d.compile().unwrap_err().contains_key("listeners[0].bind"));
    }

    #[test]
    fn upstream_and_dns_compile() {
        let mut d = draft();
        d.upstream = UpstreamChoice::Http;
        d.upstream_host = "proxy.corp".into();
        d.upstream_port = "3128".into();
        d.upstream_bypass = "localhost, *.internal\n10.0.0.1".into();
        d.dns = vec![("api.test".into(), "127.0.0.1".into())];
        let s = d.compile().unwrap();
        let p = s.upstream_proxy.unwrap();
        assert_eq!(p.kind, UpstreamProxyKind::Http);
        assert_eq!(p.bypass, vec!["localhost", "*.internal", "10.0.0.1"]);
        assert_eq!(s.dns_overrides[0].address.to_string(), "127.0.0.1");
    }
}
