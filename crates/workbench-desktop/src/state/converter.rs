//! Converter state: body and HTTP request conversion between JSON, XML and
//! application/x-www-form-urlencoded, plus opening results in Replay.

use gpui_kit::Context;
use workbench_core::net::ParsedRequest;
use workbench_core::tools::convert::{self, Format, Pretty};

use super::replay::{NewSession, SendSettings, editor_text};
use super::{AppState, ToastLevel};
use crate::pages::PageId;
use crate::widgets::target_bar::TargetSpec;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ConverterFormat {
    #[default]
    Json,
    Xml,
    Form,
}

impl ConverterFormat {
    pub(crate) const ALL: [Self; 3] = [Self::Json, Self::Xml, Self::Form];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Json => "JSON",
            Self::Xml => "XML",
            Self::Form => "Form-urlencoded",
        }
    }

    pub(crate) fn mime(self) -> &'static str {
        match self {
            Self::Json => "application/json",
            Self::Xml => "application/xml",
            Self::Form => "application/x-www-form-urlencoded",
        }
    }

    pub(crate) fn core(self) -> Format {
        match self {
            Self::Json => Format::Json,
            Self::Xml => Format::Xml,
            Self::Form => Format::Form,
        }
    }

    pub(crate) fn from_content_type(header: &str) -> Option<Self> {
        let essence = header.split(';').next()?.trim().to_ascii_lowercase();
        match essence.as_str() {
            "application/json" => Some(Self::Json),
            "application/xml" | "text/xml" => Some(Self::Xml),
            "application/x-www-form-urlencoded" => Some(Self::Form),
            s if s.ends_with("+json") => Some(Self::Json),
            s if s.ends_with("+xml") => Some(Self::Xml),
            _ => None,
        }
    }

    pub(crate) fn suggested_target(self) -> Self {
        match self {
            Self::Json => Self::Form,
            Self::Xml | Self::Form => Self::Json,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConversionOutput {
    pub(crate) text: String,
    pub(crate) content_type: String,
    pub(crate) content_length: usize,
    pub(crate) target_format: ConverterFormat,
    pub(crate) is_request: bool,
}

/// Per-project state, replaced by the default when the project changes.
#[derive(Default)]
pub(crate) struct ConverterState {
    pub(crate) last_output: Option<ConversionOutput>,
    pub(crate) last_error: Option<String>,
}

pub(crate) fn detect_body_format(input: &str) -> ConverterFormat {
    let trimmed = input.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        ConverterFormat::Json
    } else if trimmed.starts_with('<') {
        ConverterFormat::Xml
    } else {
        ConverterFormat::Form
    }
}

pub(crate) fn detect_request_format(raw: &str) -> Option<ConverterFormat> {
    let req = ParsedRequest::parse(raw.as_bytes()).ok()?;
    let ct = req.headers.get("content-type")?;
    ConverterFormat::from_content_type(ct)
}

pub(crate) fn format_error(err: &convert::Error) -> String {
    match err {
        convert::Error::ContentType => {
            "Unsupported or missing Content-Type header. Expected JSON, XML, or application/x-www-form-urlencoded.".into()
        }
        convert::Error::Encoded => {
            "This request uses Content-Encoding or Transfer-Encoding. Decode the body before converting.".into()
        }
        convert::Error::Utf8(pos) => format!("Input is not valid UTF-8 (byte {pos})."),
        convert::Error::Json(msg) => format!("Invalid JSON: {msg}"),
        convert::Error::Markup(msg) => format!("Invalid XML: {msg}"),
        convert::Error::Field(msg) => format!("Cannot convert form field: {msg}"),
        convert::Error::Multipart => "Invalid or unsupported multipart body.".into(),
        convert::Error::Limit => "Body exceeds the 1 MB size, nesting depth, or field limit.".into(),
    }
}

pub(crate) fn convert_body_text(
    input: &str,
    from: ConverterFormat,
    to: ConverterFormat,
    pretty_output: bool,
) -> Result<ConversionOutput, String> {
    if input.trim().is_empty() {
        return Err("Enter a body to convert first.".into());
    }
    let body =
        convert::convert(input.as_bytes(), from.mime(), to.core()).map_err(|e| format_error(&e))?;
    let bytes = if pretty_output {
        match to {
            ConverterFormat::Json => convert::pretty(&body.bytes, Pretty::Json)
                .map(String::into_bytes)
                .unwrap_or(body.bytes),
            ConverterFormat::Xml => convert::pretty(&body.bytes, Pretty::Xml)
                .map(String::into_bytes)
                .unwrap_or(body.bytes),
            ConverterFormat::Form => body.bytes,
        }
    } else {
        body.bytes
    };
    let len = bytes.len();
    let text = String::from_utf8(bytes).map_err(|e| {
        format!(
            "Converted output is not valid UTF-8 (byte {}).",
            e.utf8_error().valid_up_to()
        )
    })?;
    Ok(ConversionOutput {
        text,
        content_type: body.content_type,
        content_length: len,
        target_format: to,
        is_request: false,
    })
}

pub(crate) fn convert_http_request(
    raw: &str,
    to: ConverterFormat,
    pretty_output: bool,
) -> Result<ConversionOutput, String> {
    if raw.trim().is_empty() {
        return Err("Paste an HTTP request or select one from HTTP History.".into());
    }
    let mut req = ParsedRequest::parse(raw.as_bytes())
        .map_err(|e| format!("Could not parse HTTP request: {e}"))?;
    convert::rewrite(&mut req, to.core()).map_err(|e| format_error(&e))?;
    if pretty_output {
        let formatted = match to {
            ConverterFormat::Json => convert::pretty(&req.body, Pretty::Json).ok(),
            ConverterFormat::Xml => convert::pretty(&req.body, Pretty::Xml).ok(),
            ConverterFormat::Form => None,
        };
        if let Some(pretty_str) = formatted {
            req.body = pretty_str.into_bytes();
            req.headers
                .set("Content-Length", req.body.len().to_string());
        }
    }
    let content_type = req
        .headers
        .get("content-type")
        .unwrap_or(to.mime())
        .to_string();
    let content_length = req.body.len();
    let text = editor_text(&String::from_utf8_lossy(&req.to_bytes()));
    Ok(ConversionOutput {
        text,
        content_type,
        content_length,
        target_format: to,
        is_request: true,
    })
}

fn target_from_request(raw: &str) -> TargetSpec {
    if let Ok(req) = ParsedRequest::parse(raw.as_bytes())
        && let Some(host_header) = req.headers.get("host")
    {
        let host_header = host_header.trim();
        if let Some(spec) = TargetSpec::from_url(&format!("https://{host_header}/")) {
            return spec;
        }
    }
    TargetSpec {
        tls: true,
        host: "example.com".into(),
        port: "443".into(),
        sni: String::new(),
    }
}

fn session_name(request: &str) -> Option<String> {
    let line = request.lines().next()?.trim();
    let mut parts = line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next().unwrap_or("/");
    let path = target.split('?').next().unwrap_or(target);
    Some(format!("{method} {path}"))
}

impl AppState {
    /// Loads stored state after a project opens.
    pub(crate) fn load_converter(&mut self, _cx: &mut Context<Self>) {}

    pub(crate) fn converter_run(
        &mut self,
        input: &str,
        is_request: bool,
        from: ConverterFormat,
        to: ConverterFormat,
        pretty: bool,
        cx: &mut Context<Self>,
    ) -> Result<ConversionOutput, String> {
        let res = if is_request {
            convert_http_request(input, to, pretty)
        } else {
            convert_body_text(input, from, to, pretty)
        };
        match &res {
            Ok(out) => {
                self.tools.converter.last_output = Some(out.clone());
                self.tools.converter.last_error = None;
            }
            Err(err) => {
                self.tools.converter.last_output = None;
                self.tools.converter.last_error = Some(err.clone());
            }
        }
        cx.notify();
        res
    }

    /// Opens the converted result as a new session in Replay using the
    /// existing [`AppState::replay_open`] and [`AppState::navigate`] paths.
    pub(crate) fn converter_open_in_replay(
        &mut self,
        output: &ConversionOutput,
        target: Option<TargetSpec>,
        origin_exchange_id: Option<i64>,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        if !self.project_open() {
            let msg = "Open a project first to send the converted request to Replay.".to_string();
            self.toast(ToastLevel::Warning, msg.clone(), cx);
            return Err(msg);
        }
        let request = if output.is_request {
            output.text.clone()
        } else {
            let host = target
                .as_ref()
                .filter(|t| !t.host.trim().is_empty())
                .map(|t| t.host.clone())
                .unwrap_or_else(|| "example.com".into());
            format!(
                "POST / HTTP/1.1\nHost: {host}\nContent-Type: {}\nContent-Length: {}\n\n{}",
                output.content_type, output.content_length, output.text
            )
        };
        let target = target
            .filter(|t| !t.host.trim().is_empty())
            .unwrap_or_else(|| target_from_request(&request));
        let id = self.replay_open(
            NewSession {
                name: session_name(&request),
                target,
                request,
                settings: SendSettings::default(),
                origin_exchange_id,
            },
            cx,
        );
        self.toast(
            ToastLevel::Success,
            "Opened converted request in Replay.",
            cx,
        );
        self.navigate(PageId::Replay, cx);
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_bodies_between_json_xml_and_form() {
        let json = r#"{"user":"ada","role":"admin"}"#;
        let xml =
            convert_body_text(json, ConverterFormat::Json, ConverterFormat::Xml, false).unwrap();
        assert_eq!(xml.content_type, "application/xml");
        assert_eq!(xml.content_length, xml.text.len());
        assert!(xml.text.contains("<user"));

        let form = convert_body_text(
            &xml.text,
            ConverterFormat::Xml,
            ConverterFormat::Form,
            false,
        )
        .unwrap();
        assert_eq!(form.content_type, "application/x-www-form-urlencoded");
        assert!(form.text.contains("user=ada"));
        assert!(form.text.contains("role=admin"));

        let back = convert_body_text(
            &form.text,
            ConverterFormat::Form,
            ConverterFormat::Json,
            true,
        )
        .unwrap();
        assert_eq!(back.content_type, "application/json");
        assert_eq!(back.content_length, back.text.len());
        let parsed: serde_json::Value = serde_json::from_str(&back.text).unwrap();
        assert_eq!(parsed["user"], "ada");
        assert_eq!(parsed["role"], "admin");
    }

    #[test]
    fn converts_request_and_updates_content_type_and_length() {
        let raw = "POST /api/login HTTP/1.1\r\nHost: shop.test\r\nContent-Type: application/json\r\nContent-Length: 27\r\n\r\n{\"email\":\"a@b.c\",\"ok\":true}";
        let out = convert_http_request(raw, ConverterFormat::Form, false).unwrap();
        assert!(out.is_request);
        assert_eq!(out.content_type, "application/x-www-form-urlencoded");
        assert!(
            out.text
                .contains("Content-Type: application/x-www-form-urlencoded")
        );
        assert!(
            out.text
                .contains(&format!("Content-Length: {}", out.content_length))
        );
        assert!(out.text.contains("email=a%40b.c"));
    }

    #[test]
    fn rejects_invalid_and_encoded_requests_with_clear_errors() {
        let encoded = "POST / HTTP/1.1\r\nHost: a.test\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\n\r\n{}";
        let err = convert_http_request(encoded, ConverterFormat::Xml, false).unwrap_err();
        assert!(err.contains("Content-Encoding"));

        let bad_json =
            convert_body_text("{oops", ConverterFormat::Json, ConverterFormat::Xml, false)
                .unwrap_err();
        assert!(bad_json.contains("Invalid JSON"));
    }
}
