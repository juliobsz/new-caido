//! Where a request goes: scheme toggle, host, port and an SNI override.
//!
//! [`TargetBar`] owns its inputs. Its page pushes the stored target with
//! [`TargetBar::set_target`] (a no-op when unchanged, so typing is never
//! undone) and listens for [`TargetBarEvent`]s. Fields may hold
//! `{{variables}}`; the page resolves them when it sends.

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme, Icon, Sizable, h_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use serde::{Deserialize, Serialize};

/// The target bar's fields as typed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetSpec {
    pub tls: bool,
    pub host: String,
    pub port: String,
    /// TLS server name override; empty uses the host.
    #[serde(default)]
    pub sni: String,
}

impl Default for TargetSpec {
    fn default() -> Self {
        Self {
            tls: true,
            host: String::new(),
            port: "443".into(),
            sni: String::new(),
        }
    }
}

impl TargetSpec {
    /// Scheme, host and port of an `http(s)://` URL.
    pub fn from_url(url: &str) -> Option<Self> {
        let url = url::Url::parse(url).ok()?;
        let tls = match url.scheme() {
            "https" => true,
            "http" => false,
            _ => return None,
        };
        let host = url
            .host_str()?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        Some(Self {
            tls,
            host,
            port: url.port_or_known_default()?.to_string(),
            sni: String::new(),
        })
    }
}

pub enum TargetBarEvent {
    Changed(TargetSpec),
    /// Enter in one of the fields.
    Submit,
}

pub struct TargetBar {
    id: SharedString,
    spec: TargetSpec,
    host: Entity<InputState>,
    port: Entity<InputState>,
    sni: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TargetBarEvent> for TargetBar {}

impl TargetBar {
    pub fn new(id: impl Into<SharedString>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let host = cx.new(|cx| InputState::new(window, cx).placeholder("Host, e.g. example.com"));
        let port = cx.new(|cx| InputState::new(window, cx).placeholder("Port"));
        let sni = cx.new(|cx| InputState::new(window, cx).placeholder("SNI (host)"));
        let mut subscriptions = Vec::new();
        for (input, field) in [(&host, 0), (&port, 1), (&sni, 2)] {
            subscriptions.push(cx.subscribe(
                input,
                move |this: &mut Self, input, event: &InputEvent, cx| match event {
                    InputEvent::Change => {
                        let value = input.read(cx).value().to_string();
                        let slot = match field {
                            0 => &mut this.spec.host,
                            1 => &mut this.spec.port,
                            _ => &mut this.spec.sni,
                        };
                        if *slot != value {
                            *slot = value;
                            cx.emit(TargetBarEvent::Changed(this.spec.clone()));
                        }
                    }
                    InputEvent::PressEnter { .. } => cx.emit(TargetBarEvent::Submit),
                    _ => {}
                },
            ));
        }
        Self {
            id: id.into(),
            spec: TargetSpec {
                tls: true,
                host: String::new(),
                port: String::new(),
                sni: String::new(),
            },
            host,
            port,
            sni,
            _subscriptions: subscriptions,
        }
    }

    /// Shows `spec`; does nothing when it is what the bar already holds.
    pub fn set_target(&mut self, spec: &TargetSpec, window: &mut Window, cx: &mut Context<Self>) {
        if &self.spec == spec {
            return;
        }
        self.spec = spec.clone();
        for (input, value) in [
            (&self.host, &spec.host),
            (&self.port, &spec.port),
            (&self.sni, &spec.sni),
        ] {
            if input.read(cx).value().as_ref() != value.as_str() {
                let value = value.clone();
                input.update(cx, |input, cx| input.set_value(value, window, cx));
            }
        }
        cx.notify();
    }

    fn set_tls(&mut self, tls: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.spec.tls == tls {
            return;
        }
        let mut spec = self.spec.clone();
        spec.tls = tls;
        match (tls, spec.port.trim()) {
            (true, "80") | (true, "") => spec.port = "443".into(),
            (false, "443") | (false, "") => spec.port = "80".into(),
            _ => {}
        }
        self.set_target(&spec, window, cx);
        cx.emit(TargetBarEvent::Changed(self.spec.clone()));
    }
}

impl Render for TargetBar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        h_flex()
            .id(self.id.clone())
            .flex_1()
            .min_w_0()
            .gap_2()
            .child(
                TabBar::new(SharedString::from(format!("{}-scheme", self.id)))
                    .segmented()
                    .small()
                    .selected_index(usize::from(self.spec.tls))
                    .child(Tab::new().label("HTTP"))
                    .child(Tab::new().label("HTTPS"))
                    .on_click(cx.listener(|this, ix: &usize, window, cx| {
                        this.set_tls(*ix == 1, window, cx);
                    })),
            )
            .child(
                div().flex_1().min_w(px(160.)).child(
                    Input::new(&self.host).small().prefix(
                        Icon::new(if self.spec.tls {
                            gpui_kit::assets::IconName::Lock
                        } else {
                            gpui_kit::assets::IconName::Globe
                        })
                        .small()
                        .text_color(muted),
                    ),
                ),
            )
            .child(
                div()
                    .w(px(76.))
                    .flex_shrink_0()
                    .child(Input::new(&self.port).small()),
            )
            .when(self.spec.tls, |this| {
                this.child(
                    div()
                        .w(px(150.))
                        .flex_shrink_0()
                        .child(Input::new(&self.sni).small()),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::TargetSpec;

    #[test]
    fn urls_fill_scheme_host_and_port() {
        let spec = TargetSpec::from_url("https://shop.example.test/api/login").unwrap();
        assert_eq!(
            (spec.tls, spec.host.as_str(), spec.port.as_str()),
            (true, "shop.example.test", "443")
        );
        let spec = TargetSpec::from_url("http://[::1]:8080/").unwrap();
        assert_eq!((spec.host.as_str(), spec.port.as_str()), ("::1", "8080"));
        assert!(TargetSpec::from_url("ftp://a/").is_none());
    }
}
