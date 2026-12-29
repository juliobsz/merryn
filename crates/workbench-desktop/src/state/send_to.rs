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
use workbench_core::net::{HeaderList, ParsedRequest, Target, encoding::decode_body};
use workbench_core::tools::curl;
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

/// URL of an exchange. Exchanges recorded before the scheme was stored, and
/// opaque tunnels, have none: there the usual TLS ports mean `https`.
pub fn exchange_url(scheme: Option<&str>, authority: &str, path: &str) -> String {
    let guess = if authority.ends_with(":443") || authority.ends_with(":8443") {
        "https"
    } else {
        "http"
    };
    let scheme = scheme.unwrap_or(guess);
    let default_port = if scheme == "https" { ":443" } else { ":80" };
    let authority = authority.strip_suffix(default_port).unwrap_or(authority);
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

/// Raw HTTP/1.1 text of a stored message, its body content-decoded where
/// possible and read lossily, with headers that fit the shown body. A request
/// that does not decode completely stays encoded: it may be sent as shown.
pub fn raw_message(
    detail: &ExchangeDetail,
    revision: &MessageRevision,
    body: Option<&LoadedBody>,
) -> String {
    let mut headers = HeaderList(
        revision
            .headers
            .iter()
            .map(|h| {
                (
                    h.name.clone(),
                    String::from_utf8_lossy(&h.value).into_owned(),
                )
            })
            .collect(),
    );
    let mut bytes = body.map(|b| b.bytes.to_vec()).unwrap_or_default();
    if let Some(decoded) = decode_body(&headers, &bytes)
        && (decoded.complete || revision.direction == workbench_core::MessageDirection::Response)
    {
        bytes = decoded.bytes;
        headers.remove("content-encoding");
        if headers.get("content-length").is_some() {
            headers.set("Content-Length", bytes.len().to_string());
        }
    }
    let mut out = start_line(detail, revision);
    out.push_str("\r\n");
    for (name, value) in headers.iter() {
        out.push_str(name);
        out.push_str(": ");
        out.push_str(value);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    out.push_str(&String::from_utf8_lossy(&bytes));
    out
}

/// `curl` command line that repeats the request with its exact body bytes.
pub fn curl_command(detail: &ExchangeDetail, body: Option<&LoadedBody>) -> Result<String, String> {
    let summary = &detail.summary;
    let url = exchange_url(summary.scheme.as_deref(), &summary.authority, "/");
    let url = url::Url::parse(&url).map_err(|e| e.to_string())?;
    let target = Target::new(
        url.host_str()
            .unwrap_or_default()
            .trim_matches(['[', ']'])
            .to_string(),
        url.port_or_known_default().unwrap_or(80),
        url.scheme() == "https",
    );
    let request = ParsedRequest {
        method: summary.method.clone(),
        target: summary.path.clone(),
        version: detail.request.protocol_version.clone(),
        headers: HeaderList(
            detail
                .request
                .headers
                .iter()
                .filter(|h| {
                    // curl computes these for the body it is given.
                    !["content-length", "transfer-encoding", "proxy-connection"]
                        .iter()
                        .any(|n| h.name.eq_ignore_ascii_case(n))
                })
                .map(|h| {
                    (
                        h.name.clone(),
                        String::from_utf8_lossy(&h.value).into_owned(),
                    )
                })
                .collect(),
        ),
        body: body.map(|b| b.bytes.to_vec()).unwrap_or_default(),
    };
    Ok(curl::copy_as_curl(&request, &target))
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
        let epoch = self.project_epoch;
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
            this.update(cx, |this, cx| {
                // A project switch clears the inbox while this read may still be pending.
                if this.project_epoch != epoch {
                    return;
                }
                match result {
                    Ok((detail, request, response)) => {
                        this.finish_exchange_action(&detail, request, response, action, cx)
                    }
                    Err(err) => this.toast(
                        ToastLevel::Error,
                        format!("Could not read exchange {exchange_id}: {err}"),
                        cx,
                    ),
                }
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
        let summary = &detail.summary;
        let url = exchange_url(summary.scheme.as_deref(), &summary.authority, &summary.path);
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
            ExchangeAction::CopyCurl => match curl_command(detail, request.as_ref()) {
                Ok(command) => copy(command, "the request as cURL", self, cx),
                Err(err) => self.toast(
                    ToastLevel::Warning,
                    format!("Could not write a cURL command: {err}"),
                    cx,
                ),
            },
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
    use super::exchange_url;

    #[test]
    fn urls_use_the_stored_scheme_and_guess_only_without_one() {
        let url = exchange_url;
        assert_eq!(url(Some("https"), "a.test", "/x"), "https://a.test/x");
        assert_eq!(
            url(Some("https"), "a.test:9102", "/"),
            "https://a.test:9102/"
        );
        assert_eq!(url(Some("http"), "a.test:443", "/"), "http://a.test:443/");
        assert_eq!(url(None, "a.test:443", "/x"), "https://a.test/x");
        assert_eq!(url(None, "a.test:80", "/x?y"), "http://a.test/x?y");
        assert_eq!(url(None, "127.0.0.1:8080", "/"), "http://127.0.0.1:8080/");
    }
}
