//! The "Send to" bus: pages hand a captured exchange to another tool page
//! through the app state, never directly.
//!
//! [`AppState::send_exchange`] reads the exchange's request and response,
//! drops a [`SentItem`] into the target page's inbox and navigates there.
//! Each tool page drains or shows its inbox; until a tool exists, its
//! placeholder page lists what it received.

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::*;
use workbench_core::{ExchangeDetail, ExchangeId, MessageRevision};

use super::history::run_read;
use super::message::{LoadedBody, read_body};
use super::{AppState, ToastLevel};
use crate::pages::PageId;

/// A captured exchange handed to a tool page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentItem {
    pub exchange_id: ExchangeId,
    pub method: String,
    pub url: String,
    /// The request as raw HTTP/1.1 text (body decoded lossily).
    pub request: String,
    /// The response as raw HTTP/1.1 text, if one was recorded.
    pub response: Option<String>,
}

/// Items waiting for each page, oldest first.
#[derive(Default)]
pub(crate) struct Inbox {
    items: HashMap<PageId, Vec<Arc<SentItem>>>,
}

impl Inbox {
    pub(crate) fn clear(&mut self) {
        self.items.clear();
    }

    pub fn items(&self, page: PageId) -> &[Arc<SentItem>] {
        self.items.get(&page).map_or(&[], Vec::as_slice)
    }

    /// Removes and returns the items waiting for `page`.
    pub(crate) fn take(&mut self, page: PageId) -> Vec<Arc<SentItem>> {
        self.items.remove(&page).unwrap_or_default()
    }

    fn push(&mut self, page: PageId, item: SentItem) {
        self.items.entry(page).or_default().push(Arc::new(item));
    }
}

/// What a history row's context menu does with its exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExchangeAction {
    SendTo(PageId),
    CopyUrl,
    CopyCurl,
    CopyRequest,
    CopyResponse,
}

/// Best-effort URL of an exchange. Summaries have no scheme yet, so the
/// usual TLS ports are shown as `https`.
pub fn exchange_url(authority: &str, path: &str) -> String {
    let tls = authority.ends_with(":443") || authority.ends_with(":8443");
    let scheme = if tls { "https" } else { "http" };
    let authority = authority.strip_suffix(":443").unwrap_or(authority);
    let authority = if tls {
        authority
    } else {
        authority.strip_suffix(":80").unwrap_or(authority)
    };
    format!("{scheme}://{authority}{path}")
}

/// Start line of a stored message.
pub fn start_line(detail: &ExchangeDetail, revision: &MessageRevision) -> String {
    match revision.direction {
        workbench_core::MessageDirection::Request => format!(
            "{} {} {}",
            detail.summary.method, detail.summary.path, revision.protocol_version
        ),
        workbench_core::MessageDirection::Response => format!(
            "{} {}{}",
            revision.protocol_version,
            revision
                .status_code
                .map_or_else(|| "-".to_string(), |c| c.to_string()),
            revision
                .reason_phrase
                .as_deref()
                .map_or_else(String::new, |r| format!(" {r}"))
        ),
    }
}

/// Raw HTTP/1.1 text of a stored message with its body decoded lossily.
pub fn raw_message(
    detail: &ExchangeDetail,
    revision: &MessageRevision,
    body: Option<&LoadedBody>,
) -> String {
    let mut out = start_line(detail, revision);
    out.push_str("\r\n");
    for header in &revision.headers {
        out.push_str(&header.name);
        out.push_str(": ");
        out.push_str(&String::from_utf8_lossy(&header.value));
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    if let Some(body) = body {
        out.push_str(&String::from_utf8_lossy(&body.bytes[..]));
    }
    out
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// `curl` command line that repeats the request.
pub fn curl_command(detail: &ExchangeDetail, body: Option<&LoadedBody>) -> String {
    let url = exchange_url(&detail.summary.authority, &detail.summary.path);
    let mut out = format!("curl -X {} {}", detail.summary.method, shell_quote(&url));
    for header in &detail.request.headers {
        let name = header.name.to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "host" | "content-length" | "proxy-connection"
        ) {
            continue;
        }
        let value = String::from_utf8_lossy(&header.value);
        out.push_str(" \\\n  -H ");
        out.push_str(&shell_quote(&format!("{}: {value}", header.name)));
    }
    if let Some(body) = body.filter(|b| !b.bytes.is_empty()) {
        out.push_str(" \\\n  --data-binary ");
        out.push_str(&shell_quote(&String::from_utf8_lossy(&body.bytes[..])));
    }
    out
}

impl AppState {
    /// Runs a history row action on `exchange_id`: reads what it needs off
    /// the UI thread, then sends, or copies to the clipboard.
    pub fn run_exchange_action(
        &mut self,
        exchange_id: ExchangeId,
        action: ExchangeAction,
        cx: &mut Context<Self>,
    ) {
        let Some(reader) = self.messages.reader() else {
            self.toast(ToastLevel::Warning, "Open a project first.", cx);
            return;
        };
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let read = run_read(executor, reader, move |r| {
                let detail = r.read_exchange(exchange_id)?;
                let request = read_body(r, Some(&detail.request))?;
                let response = read_body(r, detail.response.as_ref())?;
                Ok::<_, workbench_core::ProjectError>((detail, request, response))
            });
            let Some((result, _)) = read.await else {
                return;
            };
            this.update(cx, |this, cx| match result {
                Ok((detail, request, response)) => {
                    this.finish_exchange_action(&detail, request, response, action, cx)
                }
                Err(err) => this.toast(
                    ToastLevel::Error,
                    format!("Could not read exchange {exchange_id}: {err}"),
                    cx,
                ),
            })
            .ok();
        })
        .detach();
    }

    fn finish_exchange_action(
        &mut self,
        detail: &ExchangeDetail,
        request: Option<LoadedBody>,
        response: Option<LoadedBody>,
        action: ExchangeAction,
        cx: &mut Context<Self>,
    ) {
        let url = exchange_url(&detail.summary.authority, &detail.summary.path);
        let request_text = raw_message(detail, &detail.request, request.as_ref());
        let response_text = detail
            .response
            .as_ref()
            .map(|r| raw_message(detail, r, response.as_ref()));
        let copy = |text: String, what: &str, this: &mut Self, cx: &mut Context<Self>| {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            this.toast(ToastLevel::Info, format!("Copied {what}."), cx);
        };
        match action {
            ExchangeAction::SendTo(page) => {
                self.inbox.push(
                    page,
                    SentItem {
                        exchange_id: detail.summary.id,
                        method: detail.summary.method.clone(),
                        url,
                        request: request_text,
                        response: response_text,
                    },
                );
                self.toast(
                    ToastLevel::Success,
                    format!(
                        "Sent exchange #{} to {}.",
                        detail.summary.seq,
                        page.meta().title
                    ),
                    cx,
                );
                self.navigate(page, cx);
            }
            ExchangeAction::CopyUrl => copy(url, "the URL", self, cx),
            ExchangeAction::CopyCurl => copy(
                curl_command(detail, request.as_ref()),
                "the request as cURL",
                self,
                cx,
            ),
            ExchangeAction::CopyRequest => copy(request_text, "the request", self, cx),
            ExchangeAction::CopyResponse => match response_text {
                Some(text) => copy(text, "the response", self, cx),
                None => self.toast(ToastLevel::Warning, "No response was recorded.", cx),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{exchange_url, shell_quote};

    #[test]
    fn urls_guess_tls_ports_and_drop_default_ports() {
        assert_eq!(exchange_url("a.test:443", "/x"), "https://a.test/x");
        assert_eq!(exchange_url("a.test:80", "/x?y"), "http://a.test/x?y");
        assert_eq!(
            exchange_url("127.0.0.1:8080", "/"),
            "http://127.0.0.1:8080/"
        );
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }
}
