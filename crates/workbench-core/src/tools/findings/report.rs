//! Render selected rows without scripts, external styles, links or images.

use super::{Finding, Part, Severity};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReportFormat {
    #[default]
    Html,
    Markdown,
    Xml,
    Json,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct ReportOptions {
    pub format: ReportFormat,
    /// Replaces entire snippets for sensitive header fields. Free text,
    /// URLs and body evidence may still be sensitive.
    pub redact_sensitive_headers: bool,
}

impl Default for ReportOptions {
    fn default() -> Self {
        Self {
            format: ReportFormat::Html,
            redact_sensitive_headers: true,
        }
    }
}

#[derive(Serialize)]
struct Report {
    summary: BTreeMap<Severity, usize>,
    findings: Vec<Finding>,
}

/// Pass the ordered selection from [super::FindingStore::list] or any subset.
/// No captured text is used as markup, an attribute, or an active link.
pub fn render_report<'a>(
    selection: impl IntoIterator<Item = &'a Finding>,
    options: ReportOptions,
) -> Result<String, serde_json::Error> {
    use Severity::*;
    let mut report = Report {
        summary: [Critical, High, Medium, Low, Info]
            .into_iter()
            .map(|s| (s, 0))
            .collect(),
        findings: vec![],
    };
    for row in selection {
        let mut f = row.clone();
        if options.redact_sensitive_headers {
            for e in &mut f.evidence {
                if let Part::RequestHeader { name, .. } | Part::ResponseHeader { name, .. } =
                    &e.part
                    && crate::is_sensitive_header(name)
                {
                    e.snippet = "[redacted]".into();
                }
            }
        }
        *report.summary.entry(f.severity).or_default() += 1;
        report.findings.push(f);
    }
    use ReportFormat::*;
    let format = options.format;
    let mut out = match format {
        Json => return serde_json::to_string_pretty(&report),
        Html => String::from(
            r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'"><title>Findings report</title>
<style>
body{max-width:62rem;margin:auto;padding:2rem;color:#17233a;background:#f2f5fa;font:1rem/1.5 system-ui,sans-serif}
article{background:white;border:1px solid #d5deed;border-top:4px solid #27518a;border-radius:.4rem;padding:1.5rem;margin:1.5rem 0}
h2{margin-top:0}dt{font-weight:bold;color:#385278}dd{white-space:pre-wrap;overflow-wrap:anywhere;margin:0 0 .75rem;unicode-bidi:plaintext}
.summary{display:flex;flex-wrap:wrap;gap:1.25rem}pre{white-space:pre-wrap;overflow-wrap:anywhere;background:#eef3f8;padding:.75rem}
@media print{body{background:white;padding:0}h2,dt{break-after:avoid}}
</style></head><body><h1>Findings report</h1><div class="summary">"#,
        ),
        Markdown => "# Findings report\n\n".into(),
        Xml => "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<report><summary>".into(),
    };
    for (severity, count) in report.summary.iter().rev() {
        match format {
            Html => write!(out, "<span>{severity:?} <strong>{count}</strong></span>"),
            Markdown => writeln!(out, "- {severity:?} {count}"),
            Xml => write!(out, "<count severity=\"{severity:?}\">{count}</count>"),
            Json => unreachable!(),
        }
        .unwrap();
    }
    match format {
        Html => out.push_str("</div>"),
        Xml => out.push_str("</summary><findings>"),
        _ => (),
    }
    for f in &report.findings {
        match format {
            Html => write!(
                out,
                "<article><h2>#{0} · {1:?} · {2}</h2><dl>",
                f.id,
                f.severity,
                escape(&f.title)
            ),
            Markdown => writeln!(out, "\n## Finding #{} · {:?}\n", f.id, f.severity),
            Xml => write!(
                out,
                "<finding id=\"{}\" severity=\"{:?}\">",
                f.id, f.severity
            ),
            Json => unreachable!(),
        }
        .unwrap();
        let mut field = |key: &str, value: &str| {
            match format {
                Html if key == "title" => (),
                Html if key == "snippet" => {
                    write!(out, "<dt>snippet</dt><dd><pre>{}</pre></dd>", escape(value)).unwrap()
                }
                Html => write!(out, "<dt>{key}</dt><dd>{}</dd>", escape(value)).unwrap(),
                Xml => write!(out, "<{key}>{}</{key}>", escape(value)).unwrap(),
                Markdown => {
                    // Indent every physical line including CR-only breaks.
                    writeln!(out, "**{key}**\n").unwrap();
                    for line in value.replace("\r\n", "\n").split(['\n', '\r']) {
                        writeln!(out, "    {line}").unwrap();
                    }
                    out.push('\n');
                }
                Json => unreachable!(),
            }
        };
        field("title", &f.title);
        field("status", &format!("{:?}", f.status));
        field("confidence", &format!("{:?}", f.confidence));
        field("host", &f.host);
        field("url", &f.url);
        field("subject", &f.subject);
        field("description", &f.description);
        field("remediation", &f.remediation);
        field("notes", &f.notes);
        field("rule", &f.rule_id);
        field("version", &f.rule_version);
        field("created_ms", &f.created_at.to_string());
        field("updated_ms", &f.updated_at.to_string());
        if let Some(id) = f.cwe {
            field("cwe", &format!("CWE-{id}"));
        }
        for reference in &f.references {
            field("reference", reference);
        }
        for e in &f.evidence {
            let range = e
                .range
                .as_ref()
                .map_or_else(String::new, |r| format!(" bytes {}..{}", r.start, r.end));
            field(
                "evidence",
                &format!("Exchange {} · {:?}{range}", e.exchange_id, e.part),
            );
            field("snippet", &e.snippet);
        }
        match format {
            Html => out.push_str("</dl></article>"),
            Xml => out.push_str("</finding>"),
            _ => (),
        }
    }
    match format {
        Html => out.push_str("</body></html>"),
        Xml => out.push_str("</findings></report>"),
        _ => (),
    }
    Ok(out)
}

fn escape(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '\t' | '\n' | '\r' => out.push(ch),
            '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => out.push('\u{fffd}'),
            _ => out.push(ch),
        }
    }
    out
}
