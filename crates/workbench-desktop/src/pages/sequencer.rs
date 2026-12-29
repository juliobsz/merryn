//! Sequencer: manual/imported token analysis and live token capture with
//! entropy, character position, bit-level and FIPS 140-2 views.

use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::chart::BarChart;
use gpui_kit::component::input::{Editor, EditorState, Input, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme, ColorName, Disableable, Icon, Sizable, StyledExt, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::tasks::TaskState;
use workbench_core::tools::sequencer::{
    Analysis, Bit, Extraction, Fips, MAX_CONCURRENCY, MAX_DELAY_MS, MAX_TOKENS, Position,
    Representation,
};

use super::PageId;
use crate::state::AppState;
use crate::state::replay::editor_text;
use crate::state::send_to::SentItem;
use crate::state::sequencer::{CaptureRequest, parse_token_lines};
use crate::widgets::target_bar::{TargetBar, TargetBarEvent, TargetSpec};
use crate::widgets::utility::{caption, editor, set_text};
use crate::widgets::{
    MessageKind, empty_state, field_label, inline_message, page_header, section, text_color,
};

const CAVEAT: &str = "What these statistics cannot prove: passing entropy, chi-square, correlation, and FIPS 140-2 checks only rules out obvious bias or repetition in this sample. Deterministic generators (seeded PRNGs, timestamps, or hashed counters) can pass every test here and still be predictable — verify the generator in code.";

const MAX_CHART_BITS: usize = 128;

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| SequencerPage::new(window, cx)).into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceMode {
    Manual,
    Live,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExtractKind {
    Cookie,
    Header,
    Regex,
    Delimiters,
    JsonPath,
}

impl ExtractKind {
    const ALL: [Self; 5] = [
        Self::Cookie,
        Self::Header,
        Self::Regex,
        Self::Delimiters,
        Self::JsonPath,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Cookie => "Set-Cookie",
            Self::Header => "Response header",
            Self::Regex => "Body regex",
            Self::Delimiters => "Body delimiters",
            Self::JsonPath => "JSON path",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResultTab {
    Overview,
    Characters,
    Bits,
    Fips,
}

fn repr_label(repr: Representation) -> &'static str {
    match repr {
        Representation::Utf8 => "UTF-8 bytes",
        Representation::Hex => "Hex",
        Representation::Base64 => "Base64",
        Representation::Base64Url => "Base64URL",
    }
}

// --- Chart bar types --------------------------------------------------------

#[derive(Clone)]
struct CharBar {
    label: SharedString,
    entropy: f64,
    distinct: usize,
    samples: usize,
}

#[derive(Clone)]
struct BitBar {
    label: SharedString,
    entropy: f64,
    ones_pct: f64,
}

// --- Table delegates --------------------------------------------------------

#[derive(Clone, PartialEq)]
struct CharRow {
    index: usize,
    samples: usize,
    distinct: usize,
    entropy: String,
    chi_square: String,
    top_chars: String,
}

struct CharTableDelegate {
    rows: Vec<CharRow>,
}

impl TableDelegate for CharTableDelegate {
    fn columns_count(&self, _: &App) -> usize {
        6
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        match col_ix {
            0 => Column::new("pos", "Pos").width(px(64.)),
            1 => Column::new("samples", "Samples").width(px(86.)),
            2 => Column::new("distinct", "Distinct").width(px(86.)),
            3 => Column::new("entropy", "Entropy (bits)").width(px(116.)),
            4 => Column::new("chi", "Chi-square").width(px(110.)),
            _ => Column::new("top", "Most frequent characters").width(px(320.)),
        }
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let row = &self.rows[row_ix];
        let text = match col_ix {
            0 => row.index.to_string(),
            1 => row.samples.to_string(),
            2 => row.distinct.to_string(),
            3 => row.entropy.clone(),
            4 => row.chi_square.clone(),
            _ => row.top_chars.clone(),
        };
        div()
            .w_full()
            .min_w_0()
            .truncate()
            .text_xs()
            .font_family(cx.theme().mono_font_family.clone())
            .text_color(if col_ix == 5 {
                cx.theme().muted_foreground
            } else {
                cx.theme().foreground
            })
            .child(text)
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, _: &App) -> String {
        let Some(row) = self.rows.get(row_ix) else {
            return String::new();
        };
        match col_ix {
            0 => row.index.to_string(),
            1 => row.samples.to_string(),
            2 => row.distinct.to_string(),
            3 => row.entropy.clone(),
            4 => row.chi_square.clone(),
            _ => row.top_chars.clone(),
        }
    }
}

#[derive(Clone, PartialEq)]
struct BitRow {
    bit: usize,
    byte_bit: String,
    samples: usize,
    ones: usize,
    ones_pct: String,
    entropy: String,
}

struct BitTableDelegate {
    rows: Vec<BitRow>,
}

impl TableDelegate for BitTableDelegate {
    fn columns_count(&self, _: &App) -> usize {
        6
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        match col_ix {
            0 => Column::new("bit", "Bit").width(px(72.)),
            1 => Column::new("byte_bit", "Byte:Bit").width(px(104.)),
            2 => Column::new("samples", "Samples").width(px(90.)),
            3 => Column::new("ones", "Ones").width(px(90.)),
            4 => Column::new("pct", "Ones %").width(px(96.)),
            _ => Column::new("entropy", "Entropy (bits)").width(px(120.)),
        }
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let row = &self.rows[row_ix];
        let text = match col_ix {
            0 => row.bit.to_string(),
            1 => row.byte_bit.clone(),
            2 => row.samples.to_string(),
            3 => row.ones.to_string(),
            4 => row.ones_pct.clone(),
            _ => row.entropy.clone(),
        };
        div()
            .w_full()
            .min_w_0()
            .truncate()
            .text_xs()
            .font_family(cx.theme().mono_font_family.clone())
            .text_color(cx.theme().foreground)
            .child(text)
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, _: &App) -> String {
        let Some(row) = self.rows.get(row_ix) else {
            return String::new();
        };
        match col_ix {
            0 => row.bit.to_string(),
            1 => row.byte_bit.clone(),
            2 => row.samples.to_string(),
            3 => row.ones.to_string(),
            4 => row.ones_pct.clone(),
            _ => row.entropy.clone(),
        }
    }
}

#[derive(Clone, PartialEq)]
struct FipsRow {
    test: String,
    observed: String,
    expected: String,
    passed: bool,
}

struct FipsTableDelegate {
    rows: Vec<FipsRow>,
}

impl TableDelegate for FipsTableDelegate {
    fn columns_count(&self, _: &App) -> usize {
        4
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        match col_ix {
            0 => Column::new("test", "FIPS 140-2 test").width(px(220.)),
            1 => Column::new("observed", "Observed").width(px(160.)),
            2 => Column::new("expected", "Expected range").width(px(180.)),
            _ => Column::new("result", "Result").width(px(100.)),
        }
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let row = &self.rows[row_ix];
        if col_ix == 3 {
            return h_flex()
                .child(
                    Tag::color(if row.passed {
                        ColorName::Emerald
                    } else {
                        ColorName::Rose
                    })
                    .xsmall()
                    .child(if row.passed { "Pass" } else { "Fail" }),
                )
                .into_any_element();
        }
        let text = match col_ix {
            0 => row.test.clone(),
            1 => row.observed.clone(),
            _ => row.expected.clone(),
        };
        div()
            .w_full()
            .min_w_0()
            .truncate()
            .text_xs()
            .font_family(if col_ix == 0 {
                cx.theme().font_family.clone()
            } else {
                cx.theme().mono_font_family.clone()
            })
            .text_color(if col_ix == 2 {
                cx.theme().muted_foreground
            } else {
                cx.theme().foreground
            })
            .child(text)
            .into_any_element()
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, _: &App) -> String {
        let Some(row) = self.rows.get(row_ix) else {
            return String::new();
        };
        match col_ix {
            0 => row.test.clone(),
            1 => row.observed.clone(),
            2 => row.expected.clone(),
            _ => if row.passed { "Pass" } else { "Fail" }.into(),
        }
    }
}

fn format_char(c: char) -> String {
    match c {
        ' ' => "' '".into(),
        '\t' => "'\\t'".into(),
        '\n' => "'\\n'".into(),
        '\r' => "'\\r'".into(),
        c if c.is_control() => format!("U+{:04X}", c as u32),
        c => format!("'{c}'"),
    }
}

fn char_rows(positions: &[Position]) -> Vec<CharRow> {
    positions
        .iter()
        .enumerate()
        .map(|(index, pos)| {
            let mut ranked: Vec<(char, usize)> = pos.counts.iter().map(|(&c, &n)| (c, n)).collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let top_chars = ranked
                .iter()
                .take(5)
                .map(|(c, n)| format!("{} ({n})", format_char(*c)))
                .collect::<Vec<_>>()
                .join(", ");
            CharRow {
                index,
                samples: pos.samples,
                distinct: pos.counts.len(),
                entropy: format!("{:.3}", pos.entropy_bits),
                chi_square: format!("{:.2}", pos.chi_square),
                top_chars,
            }
        })
        .collect()
}

fn bit_rows(bits: &[Bit]) -> Vec<BitRow> {
    bits.iter()
        .enumerate()
        .map(|(bit, b)| {
            let pct = if b.samples > 0 {
                b.ones as f64 / b.samples as f64 * 100.0
            } else {
                0.0
            };
            BitRow {
                bit,
                byte_bit: format!("{}:{}", bit / 8, 7 - (bit % 8)),
                samples: b.samples,
                ones: b.ones,
                ones_pct: format!("{pct:.1}%"),
                entropy: format!("{:.3}", b.entropy_bits),
            }
        })
        .collect()
}

fn fips_rows(fips: &Fips) -> Vec<FipsRow> {
    let bounds = [
        ("1", 2315usize, 2685usize),
        ("2", 1114, 1386),
        ("3", 527, 723),
        ("4", 240, 384),
        ("5", 103, 209),
        ("6+", 103, 209),
    ];
    let mut rows = vec![
        FipsRow {
            test: "Monobit (ones in 20,000 bits)".into(),
            observed: fips.ones.to_string(),
            expected: "9,726 – 10,274".into(),
            passed: fips.monobit_pass,
        },
        FipsRow {
            test: "Poker (4-bit nibble χ²)".into(),
            observed: format!("{:.2}", fips.poker),
            expected: "2.16 – 46.17".into(),
            passed: fips.poker_pass,
        },
        FipsRow {
            test: "Long run (max consecutive bits)".into(),
            observed: fips.longest.to_string(),
            expected: "< 26".into(),
            passed: fips.long_run_pass,
        },
    ];
    for (bit_label, row_ix) in [("0-runs", 0usize), ("1-runs", 1usize)] {
        for (len_ix, (len_name, lo, hi)) in bounds.iter().enumerate() {
            let count = fips.runs[row_ix][len_ix];
            rows.push(FipsRow {
                test: format!("Runs ({bit_label}, length {len_name})"),
                observed: count.to_string(),
                expected: format!("{lo} – {hi}"),
                passed: (*lo..=*hi).contains(&count),
            });
        }
    }
    rows
}

pub struct SequencerPage {
    state: Entity<AppState>,
    pub(crate) mode: SourceMode,
    pub(crate) result_tab: ResultTab,
    pub(crate) representation: Representation,
    pub(crate) extract_kind: ExtractKind,
    pub(crate) manual_input: Entity<EditorState>,
    pub(crate) target_bar: Entity<TargetBar>,
    pub(crate) target_spec: TargetSpec,
    pub(crate) request_input: Entity<EditorState>,
    pub(crate) extract_primary: Entity<InputState>,
    pub(crate) extract_secondary: Entity<InputState>,
    pub(crate) count_input: Entity<InputState>,
    pub(crate) concurrency_input: Entity<InputState>,
    pub(crate) delay_input: Entity<InputState>,
    char_table: Entity<TableState<CharTableDelegate>>,
    bit_table: Entity<TableState<BitTableDelegate>>,
    fips_table: Entity<TableState<FipsTableDelegate>>,
    seen_import_rev: u64,
    seen_inbox_len: usize,
    seen_analysis_key: Option<(usize, usize, Representation)>,
    local_error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl SequencerPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let manual_input = editor("text", "Paste tokens, one per line", window, cx);
        let target_bar = cx.new(|cx| TargetBar::new("sequencer-target", window, cx));
        let request_input = editor(
            "text",
            "GET /session HTTP/1.1\nHost: example.com\n\n",
            window,
            cx,
        );
        let extract_primary = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value("session")
                .placeholder("Cookie name, header, regex, start delimiter, or $.path")
        });
        let extract_secondary = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value("1")
                .placeholder("Capture group or end delimiter")
        });
        let count_input = cx.new(|cx| InputState::new(window, cx).default_value("200"));
        let concurrency_input = cx.new(|cx| InputState::new(window, cx).default_value("4"));
        let delay_input = cx.new(|cx| InputState::new(window, cx).default_value("0"));

        let char_table = cx.new(|cx| {
            TableState::new(CharTableDelegate { rows: Vec::new() }, window, cx)
                .sortable(false)
                .col_movable(false)
                .row_selectable(true)
        });
        let bit_table = cx.new(|cx| {
            TableState::new(BitTableDelegate { rows: Vec::new() }, window, cx)
                .sortable(false)
                .col_movable(false)
                .row_selectable(true)
        });
        let fips_table = cx.new(|cx| {
            TableState::new(FipsTableDelegate { rows: Vec::new() }, window, cx)
                .sortable(false)
                .col_movable(false)
                .row_selectable(true)
        });

        let subscriptions = vec![
            cx.observe(&state, |_, state, cx| {
                state.update(cx, |s, cx| s.sequencer_maybe_auto_analyze(cx));
                cx.notify();
            }),
            cx.subscribe(&target_bar, |this, _, event: &TargetBarEvent, cx| {
                if let TargetBarEvent::Changed(spec) = event {
                    this.target_spec = spec.clone();
                    cx.notify();
                }
            }),
        ];

        Self {
            state,
            mode: SourceMode::Manual,
            result_tab: ResultTab::Overview,
            representation: Representation::Hex,
            extract_kind: ExtractKind::Cookie,
            manual_input,
            target_bar,
            target_spec: TargetSpec::default(),
            request_input,
            extract_primary,
            extract_secondary,
            count_input,
            concurrency_input,
            delay_input,
            char_table,
            bit_table,
            fips_table,
            seen_import_rev: 0,
            seen_inbox_len: 0,
            seen_analysis_key: None,
            local_error: None,
            _subscriptions: subscriptions,
        }
    }

    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Sync imported file text into the manual editor.
        let (import_rev, imported_text, inbox_len, latest_item, analysis_snapshot) = {
            let s = self.state.read(cx);
            let seq = &s.tools.sequencer;
            let items = s.inbox.items(PageId::Sequencer);
            let analysis_key = seq
                .analysis
                .as_ref()
                .map(|a| (a.samples, a.distinct, a.representation));
            (
                seq.imported_revision,
                seq.imported_text.clone(),
                items.len(),
                items.last().cloned(),
                (analysis_key, seq.analysis.clone()),
            )
        };
        if import_rev != self.seen_import_rev {
            self.seen_import_rev = import_rev;
            if let Some(text) = imported_text {
                set_text(&self.manual_input, text, window, cx);
                self.mode = SourceMode::Manual;
            }
        }
        // If a new exchange arrives from History and the live request editor is
        // still empty, load it directly without clobbering existing work.
        if inbox_len > self.seen_inbox_len {
            self.seen_inbox_len = inbox_len;
            if self.request_input.read(cx).value().trim().is_empty()
                && let Some(item) = latest_item
            {
                self.load_inbox_item(&item, window, cx);
            }
        } else if inbox_len < self.seen_inbox_len {
            self.seen_inbox_len = inbox_len;
        }

        // Sync tables when analysis updates.
        let (analysis_key, analysis) = analysis_snapshot;
        if analysis_key != self.seen_analysis_key {
            self.seen_analysis_key = analysis_key;
            let (c_rows, b_rows, f_rows) = match analysis.as_ref() {
                Some(a) => (
                    char_rows(&a.positions),
                    bit_rows(&a.bits),
                    a.fips.as_ref().map_or_else(Vec::new, fips_rows),
                ),
                None => (Vec::new(), Vec::new(), Vec::new()),
            };
            self.char_table.update(cx, |t, cx| {
                t.delegate_mut().rows = c_rows;
                t.refresh(cx);
            });
            self.bit_table.update(cx, |t, cx| {
                t.delegate_mut().rows = b_rows;
                t.refresh(cx);
            });
            self.fips_table.update(cx, |t, cx| {
                t.delegate_mut().rows = f_rows;
                t.refresh(cx);
            });
        }
    }

    pub(crate) fn load_inbox_item(
        &mut self,
        item: &SentItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let spec = TargetSpec::from_url(&item.url).unwrap_or_default();
        self.target_spec = spec.clone();
        self.target_bar
            .update(cx, |bar, cx| bar.set_target(&spec, window, cx));
        set_text(&self.request_input, editor_text(&item.request), window, cx);
        // Suggest a Set-Cookie name if one is visible in the recorded response.
        if let Some(resp) = item.response.as_deref()
            && let Some(name) = first_set_cookie_name(resp)
        {
            self.extract_kind = ExtractKind::Cookie;
            self.extract_primary
                .update(cx, |input, cx| input.set_value(name, window, cx));
        }
        self.mode = SourceMode::Live;
        self.local_error = None;
        cx.notify();
    }

    pub(crate) fn analyze_manual(&mut self, cx: &mut Context<Self>) {
        self.local_error = None;
        let text = self.manual_input.read(cx).value().to_string();
        let tokens = parse_token_lines(&text);
        let repr = self.representation;
        self.state
            .update(cx, |s, cx| s.sequencer_analyze(tokens, repr, cx));
    }

    fn build_extraction(&self, cx: &App) -> Result<Extraction, String> {
        let primary = self.extract_primary.read(cx).value().to_string();
        let secondary = self.extract_secondary.read(cx).value().to_string();
        match self.extract_kind {
            ExtractKind::Cookie => {
                let name = primary.trim().to_string();
                if name.is_empty() {
                    return Err("Enter the Set-Cookie name to extract.".into());
                }
                Ok(Extraction::Cookie(name))
            }
            ExtractKind::Header => {
                let name = primary.trim().to_string();
                if name.is_empty() {
                    return Err("Enter the response header name to extract.".into());
                }
                Ok(Extraction::Header(name))
            }
            ExtractKind::Regex => {
                if primary.is_empty() {
                    return Err("Enter a regular expression pattern.".into());
                }
                let group = secondary
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| "Capture group must be a non-negative integer.".to_string())?;
                Ok(Extraction::Regex {
                    pattern: primary,
                    group,
                })
            }
            ExtractKind::Delimiters => {
                if primary.is_empty() && secondary.is_empty() {
                    return Err("Enter a start delimiter, an end delimiter, or both.".into());
                }
                Ok(Extraction::Delimiters {
                    start: primary,
                    end: secondary,
                })
            }
            ExtractKind::JsonPath => {
                let path = primary.trim().to_string();
                if path.is_empty() {
                    return Err("Enter a JSON path (for example $.token or /data/token).".into());
                }
                Ok(Extraction::JsonPath(path))
            }
        }
    }

    pub(crate) fn start_capture(&mut self, cx: &mut Context<Self>) {
        self.local_error = None;
        let extraction = match self.build_extraction(cx) {
            Ok(rule) => rule,
            Err(err) => {
                self.local_error = Some(err);
                cx.notify();
                return;
            }
        };
        let count = match self.count_input.read(cx).value().trim().parse::<usize>() {
            Ok(n) if (1..=MAX_TOKENS).contains(&n) => n,
            _ => {
                self.local_error =
                    Some(format!("Sample count must be between 1 and {MAX_TOKENS}."));
                cx.notify();
                return;
            }
        };
        let concurrency = match self
            .concurrency_input
            .read(cx)
            .value()
            .trim()
            .parse::<usize>()
        {
            Ok(n) if (1..=MAX_CONCURRENCY).contains(&n) => n,
            _ => {
                self.local_error = Some(format!(
                    "Concurrency must be between 1 and {MAX_CONCURRENCY}."
                ));
                cx.notify();
                return;
            }
        };
        let delay_ms = match self.delay_input.read(cx).value().trim().parse::<u64>() {
            Ok(ms) if ms <= MAX_DELAY_MS => ms,
            _ => {
                self.local_error = Some(format!("Delay must be between 0 and {MAX_DELAY_MS} ms."));
                cx.notify();
                return;
            }
        };
        let req = CaptureRequest {
            target: self.target_spec.clone(),
            request: self.request_input.read(cx).value().to_string(),
            extraction,
            count,
            concurrency,
            delay_ms,
            representation: self.representation,
        };
        let _ = self
            .state
            .update(cx, |s, cx| s.sequencer_start_capture(req, cx));
    }

    fn set_representation(&mut self, repr: Representation, cx: &mut Context<Self>) {
        self.representation = repr;
        let has_tokens = !self.state.read(cx).tools.sequencer.tokens.is_empty();
        if has_tokens {
            let tokens = self.state.read(cx).tools.sequencer.tokens.clone();
            self.state
                .update(cx, |s, cx| s.sequencer_analyze(tokens, repr, cx));
        } else {
            cx.notify();
        }
    }

    fn set_extract_kind(&mut self, kind: ExtractKind, window: &mut Window, cx: &mut Context<Self>) {
        if self.extract_kind == kind {
            return;
        }
        self.extract_kind = kind;
        let (p, s) = match kind {
            ExtractKind::Cookie => ("session", ""),
            ExtractKind::Header => ("X-CSRF-Token", ""),
            ExtractKind::Regex => (r#"token["']?\s*[:=]\s*["']([^"']+)"#, "1"),
            ExtractKind::Delimiters => (r#"name="csrf" value=""#, r#"""#),
            ExtractKind::JsonPath => ("$.token", ""),
        };
        self.extract_primary
            .update(cx, |i, cx| i.set_value(p, window, cx));
        self.extract_secondary
            .update(cx, |i, cx| i.set_value(s, window, cx));
        cx.notify();
    }

    fn inbox_dropdown(
        &self,
        items: &[Arc<SentItem>],
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let weak = cx.weak_entity();
        let items = items.to_vec();
        Button::new("sequencer-inbox")
            .ghost()
            .small()
            .label(format!("From History ({})", items.len()))
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _, _| {
                for (ix, item) in items.iter().enumerate().rev() {
                    let item = item.clone();
                    let weak = weak.clone();
                    let url: String = item.url.chars().take(52).collect();
                    menu = menu.item(
                        PopupMenuItem::new(format!("{}  {}  {url}", ix + 1, item.method)).on_click(
                            move |_, window, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.load_inbox_item(&item, window, cx);
                                });
                            },
                        ),
                    );
                }
                menu.scrollable(true)
            })
    }

    fn repr_selector(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let weak = cx.weak_entity();
        let current = self.representation;
        Button::new("sequencer-repr")
            .outline()
            .small()
            .label(repr_label(current))
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _, _| {
                for repr in [
                    Representation::Hex,
                    Representation::Base64,
                    Representation::Base64Url,
                    Representation::Utf8,
                ] {
                    let weak = weak.clone();
                    menu = menu.item(
                        PopupMenuItem::new(repr_label(repr))
                            .checked(repr == current)
                            .on_click(move |_, _, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.set_representation(repr, cx);
                                });
                            }),
                    );
                }
                menu
            })
    }

    fn render_manual_panel(&self, items: &[Arc<SentItem>], cx: &Context<Self>) -> Div {
        let count = parse_token_lines(&self.manual_input.read(cx).value()).len();
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child("Tokens (one per line)"),
                    )
                    .child(caption(format!("{count} lines"), cx))
                    .when(!items.is_empty(), |row| {
                        row.child(self.inbox_dropdown(items, cx))
                    })
                    .child(div().flex_1())
                    .child(caption("Encoding:", cx))
                    .child(self.repr_selector(cx))
                    .child(
                        Button::new("sequencer-import")
                            .outline()
                            .small()
                            .icon(IconName::FileUp)
                            .label("Import file…")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.sequencer_prompt_import(cx));
                            })),
                    ),
            )
            .child(
                Editor::new(&self.manual_input)
                    .h(px(88.))
                    .aria_label("Token list"),
            )
    }

    fn render_live_panel(&self, items: &[Arc<SentItem>], cx: &Context<Self>) -> Div {
        let state = self.state.read(cx);
        let capture_state = state.sequencer_capture_state();
        let live = state.tools.sequencer.live_snapshot();
        let active = matches!(capture_state, Some(TaskState::Running | TaskState::Paused));
        let paused = capture_state == Some(TaskState::Paused);
        let project_open = state.project_open();
        let weak = cx.weak_entity();
        let kind = self.extract_kind;

        let kind_selector = Button::new("sequencer-extract-kind")
            .outline()
            .small()
            .label(kind.label())
            .dropdown_caret(true)
            .disabled(active)
            .dropdown_menu(move |mut menu, _, _| {
                for choice in ExtractKind::ALL {
                    let weak = weak.clone();
                    menu = menu.item(
                        PopupMenuItem::new(choice.label())
                            .checked(choice == kind)
                            .on_click(move |_, window, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.set_extract_kind(choice, window, cx);
                                });
                            }),
                    );
                }
                menu
            });

        let (primary_label, secondary_label) = match kind {
            ExtractKind::Cookie => ("Cookie name", None),
            ExtractKind::Header => ("Header name", None),
            ExtractKind::Regex => ("Regex pattern", Some("Group")),
            ExtractKind::Delimiters => ("Start delimiter", Some("End delimiter")),
            ExtractKind::JsonPath => ("JSON path", None),
        };

        let mut panel = v_flex()
            .gap_2()
            .when(!project_open, |p| {
                p.child(inline_message(
                    MessageKind::Warning,
                    "Open a project to send live capture requests. Manual paste and file import still work offline.",
                    cx,
                ))
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(self.target_bar.clone())
                    .when(!items.is_empty(), |row| {
                        row.child(self.inbox_dropdown(items, cx))
                    }),
            )
            .child(
                Editor::new(&self.request_input)
                    .h(px(110.))
                    .aria_label("Capture request"),
            )
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .items_end()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(field_label("Extract from", cx))
                            .child(kind_selector),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(180.))
                            .gap_1()
                            .child(field_label(primary_label, cx))
                            .child(Input::new(&self.extract_primary).small().disabled(active)),
                    )
                    .when_some(secondary_label, |row, label| {
                        row.child(
                            v_flex()
                                .w(if kind == ExtractKind::Regex {
                                    px(78.)
                                } else {
                                    px(180.)
                                })
                                .gap_1()
                                .child(field_label(label, cx))
                                .child(
                                    Input::new(&self.extract_secondary)
                                        .small()
                                        .disabled(active),
                                ),
                        )
                    })
                    .child(
                        v_flex()
                            .w(px(86.))
                            .gap_1()
                            .child(field_label("Count", cx))
                            .child(Input::new(&self.count_input).small().disabled(active)),
                    )
                    .child(
                        v_flex()
                            .w(px(86.))
                            .gap_1()
                            .child(field_label("Concurrency", cx))
                            .child(
                                Input::new(&self.concurrency_input)
                                    .small()
                                    .disabled(active),
                            ),
                    )
                    .child(
                        v_flex()
                            .w(px(86.))
                            .gap_1()
                            .child(field_label("Delay (ms)", cx))
                            .child(Input::new(&self.delay_input).small().disabled(active)),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(field_label("Encoding", cx))
                            .child(self.repr_selector(cx)),
                    ),
            );

        if let Some(live) = live {
            let pct = if live.requested > 0 {
                (live.completed as f32 / live.requested as f32 * 100.0).min(100.0)
            } else {
                0.0
            };
            let (tag_label, tag_color) = match capture_state {
                Some(TaskState::Running) => ("Capturing", ColorName::Sky),
                Some(TaskState::Paused) => ("Paused", ColorName::Amber),
                Some(TaskState::Cancelled) => ("Cancelled", ColorName::Gray),
                Some(TaskState::Failed(_)) => ("Failed", ColorName::Rose),
                Some(TaskState::Completed) => ("Completed", ColorName::Emerald),
                None if live.finished => ("Completed", ColorName::Emerald),
                None => ("Idle", ColorName::Gray),
            };
            panel = panel.child(
                v_flex()
                    .gap_2()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Tag::color(tag_color).xsmall().child(tag_label))
                            .child(div().text_xs().font_medium().child(format!(
                                "{} / {} tokens captured",
                                live.completed, live.requested
                            )))
                            .child(div().flex_1())
                            .when(active, |row| {
                                row.child(
                                    Button::new("sequencer-pause")
                                        .outline()
                                        .xsmall()
                                        .icon(if paused {
                                            IconName::Play
                                        } else {
                                            IconName::Pause
                                        })
                                        .label(if paused { "Resume" } else { "Pause" })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.state.update(cx, |s, cx| {
                                                if paused {
                                                    s.sequencer_resume_capture(cx);
                                                } else {
                                                    s.sequencer_pause_capture(cx);
                                                }
                                            });
                                        })),
                                )
                                .child(
                                    Button::new("sequencer-cancel")
                                        .danger()
                                        .xsmall()
                                        .icon(IconName::CircleStop)
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.state.update(cx, |s, cx| {
                                                s.sequencer_cancel_capture(cx);
                                            });
                                        })),
                                )
                            })
                            .when(live.completed > 0, |row| {
                                row.child(
                                    Button::new("sequencer-analyze-live")
                                        .outline()
                                        .xsmall()
                                        .label(if active {
                                            "Analyze so far"
                                        } else {
                                            "Re-analyze"
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let repr = this.representation;
                                            this.state.update(cx, |s, cx| {
                                                s.sequencer_analyze_live(repr, cx);
                                            });
                                        })),
                                )
                            }),
                    )
                    .child(
                        Progress::new("sequencer-capture-progress")
                            .small()
                            .value(pct),
                    ),
            );
        }
        panel
    }

    fn render_verdict(&self, analysis: &Analysis, cx: &Context<Self>) -> Div {
        let (badge, color) = if analysis.samples < 2 || analysis.distinct <= 1 {
            ("Weak / Insufficient", ColorName::Rose)
        } else if analysis.distinct < analysis.samples
            || analysis.effective_bits < 64.0
            || analysis.fips.as_ref().is_some_and(|f| !f.passed())
            || analysis.serial_correlation.is_some_and(|r| r.abs() > 0.2)
        {
            ("Patterns / Low Entropy", ColorName::Rose)
        } else if analysis.samples < 100 || !analysis.warnings.is_empty() {
            ("Preliminary", ColorName::Amber)
        } else {
            ("No Obvious Bias", ColorName::Emerald)
        };
        let theme = cx.theme();
        let mut card = v_flex()
            .gap_1p5()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(Tag::color(color).small().child(badge))
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .text_color(theme.foreground)
                            .child(analysis.verdict.clone()),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(CAVEAT),
            );
        if !analysis.warnings.is_empty() {
            let mut list = v_flex().gap_1().pt_1();
            for warning in &analysis.warnings {
                list = list.child(
                    h_flex()
                        .gap_1p5()
                        .text_xs()
                        .text_color(text_color(ColorName::Amber, cx))
                        .child(Icon::new(IconName::TriangleAlert).xsmall())
                        .child(warning.clone()),
                );
            }
            card = card.child(list);
        }
        card
    }

    fn render_kpis(&self, analysis: &Analysis, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let metric =
            |label: &'static str, value: String, sub: String, accent: Option<ColorName>| {
                v_flex()
                    .flex_1()
                    .min_w(px(150.))
                    .gap_0p5()
                    .p_2p5()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .child(caption(label, cx))
                    .child(
                        div()
                            .text_base()
                            .font_semibold()
                            .font_family(theme.mono_font_family.clone())
                            .text_color(accent.map_or(theme.foreground, |c| text_color(c, cx)))
                            .child(value),
                    )
                    .child(caption(sub, cx))
            };
        let corr = analysis
            .serial_correlation
            .map_or_else(|| "—".into(), |r| format!("{r:+.4}"));
        let (fips_val, fips_sub, fips_color) = match &analysis.fips {
            Some(f) if f.passed() => (
                "Pass".into(),
                format!("Monobit {} · Poker {:.1}", f.ones, f.poker),
                Some(ColorName::Emerald),
            ),
            Some(f) => {
                let failed = [
                    (!f.monobit_pass).then_some("monobit"),
                    (!f.poker_pass).then_some("poker"),
                    (!f.runs_pass).then_some("runs"),
                    (!f.long_run_pass).then_some("long run"),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(", ");
                (
                    "Fail".into(),
                    format!("Failed: {failed}"),
                    Some(ColorName::Rose),
                )
            }
            None => ("N/A".into(), "Requires ≥ 20,000 bits".into(), None),
        };
        h_flex()
            .gap_3()
            .flex_wrap()
            .child(metric(
                "Effective entropy",
                format!("{:.1} bits", analysis.effective_bits),
                format!("Upper estimate · {}", repr_label(analysis.representation)),
                Some(if analysis.effective_bits >= 64.0 {
                    ColorName::Emerald
                } else {
                    ColorName::Rose
                }),
            ))
            .child(metric(
                "Samples",
                analysis.samples.to_string(),
                format!(
                    "{} distinct ({} repeated)",
                    analysis.distinct,
                    analysis.samples.saturating_sub(analysis.distinct)
                ),
                None,
            ))
            .child(metric(
                "Byte chi-square",
                format!("{:.1}", analysis.byte_chi_square),
                "255 degrees of freedom".into(),
                None,
            ))
            .child(metric(
                "Serial correlation",
                corr,
                "Adjacent bytes (0 ideal)".into(),
                None,
            ))
            .child(metric("FIPS 140-2", fips_val, fips_sub, fips_color))
    }

    fn render_overview(&self, analysis: &Analysis, cx: &Context<Self>) -> Div {
        let char_data: Vec<CharBar> = analysis
            .positions
            .iter()
            .enumerate()
            .map(|(i, p)| CharBar {
                label: i.to_string().into(),
                entropy: p.entropy_bits,
                distinct: p.counts.len(),
                samples: p.samples,
            })
            .collect();
        let bit_count = analysis.bits.len();
        let bit_data: Vec<BitBar> = analysis
            .bits
            .iter()
            .take(MAX_CHART_BITS)
            .enumerate()
            .map(|(i, b)| BitBar {
                label: i.to_string().into(),
                entropy: b.entropy_bits,
                ones_pct: if b.samples > 0 {
                    b.ones as f64 / b.samples as f64 * 100.0
                } else {
                    0.0
                },
            })
            .collect();

        let char_ticks = char_data.len().clamp(2, 12);
        let bit_ticks = bit_data.len().clamp(2, 12);
        let good = text_color(ColorName::Emerald, cx);
        let mid = text_color(ColorName::Sky, cx);
        let low = text_color(ColorName::Amber, cx);
        let flat = text_color(ColorName::Rose, cx);

        let char_chart = BarChart::new(char_data)
            .id("sequencer-char-entropy-chart")
            .accessibility_label("Per-position character entropy in bits")
            .appear(false)
            .band(|d| d.label.clone())
            .value(|d| d.entropy)
            .value_axis(true)
            .value_tick_count(4)
            .band_tick_count(char_ticks)
            .value_tick_format(|v| format!("{v:.1}"))
            .fill(move |d, _, _, _| {
                if d.entropy < 0.5 {
                    flat
                } else if d.entropy < 2.0 {
                    low
                } else if d.entropy < 3.5 {
                    mid
                } else {
                    good
                }
            })
            .tooltip_title(|d| format!("Char position {}", d.label).into())
            .tooltip_value(|d, v| {
                format!(
                    "{v:.2} bits ({} distinct / {} samples)",
                    d.distinct, d.samples
                )
                .into()
            });

        let bit_chart = BarChart::new(bit_data)
            .id("sequencer-bit-entropy-chart")
            .accessibility_label("Bit-level entropy in bits")
            .appear(false)
            .band(|d| d.label.clone())
            .value(|d| d.entropy)
            .value_axis(true)
            .value_tick_count(3)
            .band_tick_count(bit_ticks)
            .value_tick_format(|v| format!("{v:.1}"))
            .fill(move |d, _, _, _| {
                if d.entropy < 0.25 {
                    flat
                } else if d.entropy < 0.8 {
                    low
                } else {
                    mid
                }
            })
            .tooltip_title(|d| format!("Bit {}", d.label).into())
            .tooltip_value(|d, v| format!("{v:.3} bits ({:.1}% ones)", d.ones_pct).into());

        let bit_desc = if bit_count > MAX_CHART_BITS {
            format!(
                "First {MAX_CHART_BITS} of {bit_count} bit positions (MSB first; see Bit Analysis tab for all)."
            )
        } else {
            format!("{bit_count} bit positions (MSB first; 1.00 bits = balanced 0/1).")
        };

        let fips_summary = match &analysis.fips {
            Some(f) => {
                let pill = |name: &'static str, detail: String, ok: bool| {
                    h_flex()
                        .flex_1()
                        .min_w(px(180.))
                        .gap_2()
                        .p_2()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(
                            Tag::color(if ok { ColorName::Emerald } else { ColorName::Rose })
                                .xsmall()
                                .child(if ok { "Pass" } else { "Fail" }),
                        )
                        .child(
                            v_flex()
                                .min_w_0()
                                .child(div().text_xs().font_semibold().child(name))
                                .child(caption(detail, cx)),
                        )
                };
                section(
                    "FIPS 140-2 battery (first 20,000 decoded bits)",
                    Some("Historical randomness checks; see the FIPS 140-2 tab for run-length counts.".into()),
                    cx,
                )
                .child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .child(pill(
                            "Monobit",
                            format!("{} ones (9,726–10,274)", f.ones),
                            f.monobit_pass,
                        ))
                        .child(pill(
                            "Poker",
                            format!("χ² = {:.2} (2.16–46.17)", f.poker),
                            f.poker_pass,
                        ))
                        .child(pill(
                            "Runs",
                            if f.runs_pass {
                                "All 0/1 run buckets in bounds".into()
                            } else {
                                "Run bucket out of bounds".into()
                            },
                            f.runs_pass,
                        ))
                        .child(pill(
                            "Long run",
                            format!("Longest = {} (< 26)", f.longest),
                            f.long_run_pass,
                        )),
                )
            }
            None => section(
                "FIPS 140-2 battery",
                None,
                cx,
            )
            .child(inline_message(
                MessageKind::Info,
                "FIPS 140-2 requires at least 20,000 decoded bits (2,500 bytes). Capture or paste more tokens to run Monobit, Poker, Runs, and Long Run tests.",
                cx,
            )),
        };

        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        div().flex_1().min_w_0().child(
                            section(
                                "Per-position character entropy (bits)",
                                Some(
                                    format!(
                                        "{} character positions in the raw token text.",
                                        analysis.positions.len()
                                    )
                                    .into(),
                                ),
                                cx,
                            )
                            .child(div().h(px(148.)).w_full().child(char_chart)),
                        ),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            section("Bit-level entropy (bits)", Some(bit_desc.into()), cx)
                                .child(div().h(px(148.)).w_full().child(bit_chart)),
                        ),
                    ),
            )
            .child(fips_summary)
    }

    fn render_results(&self, cx: &mut Context<Self>) -> AnyElement {
        let state = self.state.read(cx);
        let analyzing = state.tools.sequencer.analyzing;
        let analysis = state.tools.sequencer.analysis.as_ref();
        let Some(analysis) = analysis else {
            let (title, desc) = if analyzing {
                (
                    "Analyzing tokens…",
                    "Computing per-position entropy, bit balance and FIPS statistics.",
                )
            } else {
                (
                    "No token analysis yet",
                    "Paste or import tokens (one per line), or capture tokens live from a request, then run Analyze.",
                )
            };
            return empty_state(IconName::Dices, title, desc, cx).into_any_element();
        };

        let tab_idx = match self.result_tab {
            ResultTab::Overview => 0,
            ResultTab::Characters => 1,
            ResultTab::Bits => 2,
            ResultTab::Fips => 3,
        };
        let tabs = TabBar::new("sequencer-result-tabs")
            .underline()
            .small()
            .selected_index(tab_idx)
            .child(Tab::new().label("Overview & Charts"))
            .child(Tab::new().label(format!("Characters ({})", analysis.positions.len())))
            .child(Tab::new().label(format!("Bits ({})", analysis.bits.len())))
            .child(Tab::new().label(if analysis.fips.is_some() {
                "FIPS 140-2"
            } else {
                "FIPS 140-2 (need 20k bits)"
            }))
            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                this.result_tab = match *ix {
                    1 => ResultTab::Characters,
                    2 => ResultTab::Bits,
                    3 => ResultTab::Fips,
                    _ => ResultTab::Overview,
                };
                cx.notify();
            }));

        let tab_body: AnyElement = match self.result_tab {
            ResultTab::Overview => self.render_overview(analysis, cx).into_any_element(),
            ResultTab::Characters => div()
                .h(px(340.))
                .w_full()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().border)
                .overflow_hidden()
                .child(
                    DataTable::new(&self.char_table)
                        .small()
                        .stripe(true)
                        .bordered(false),
                )
                .into_any_element(),
            ResultTab::Bits => div()
                .h(px(340.))
                .w_full()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().border)
                .overflow_hidden()
                .child(
                    DataTable::new(&self.bit_table)
                        .small()
                        .stripe(true)
                        .bordered(false),
                )
                .into_any_element(),
            ResultTab::Fips => {
                if analysis.fips.is_some() {
                    div()
                        .h(px(380.))
                        .w_full()
                        .rounded_lg()
                        .border_1()
                        .border_color(cx.theme().border)
                        .overflow_hidden()
                        .child(
                            DataTable::new(&self.fips_table)
                                .small()
                                .stripe(true)
                                .bordered(false),
                        )
                        .into_any_element()
                } else {
                    inline_message(
                        MessageKind::Info,
                        "FIPS 140-2 tests require at least 20,000 decoded bits (2,500 bytes). Supply more tokens to populate the Monobit, Poker, Runs, and Long Run table.",
                        cx,
                    )
                    .into_any_element()
                }
            }
        };

        v_flex()
            .gap_3()
            .child(self.render_verdict(analysis, cx))
            .child(self.render_kpis(analysis, cx))
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .border_b_1()
                            .border_color(cx.theme().border)
                            .child(tabs),
                    )
                    .child(tab_body),
            )
            .into_any_element()
    }

    #[cfg(test)]
    pub(crate) fn example(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use sha2::{Digest, Sha256};
        // 160 x 16-byte (32-hex-char) tokens = 2,560 bytes = 20,480 bits (enough for FIPS 140-2).
        // First 2 hex chars are fixed ("7a") to show an interesting non-uniform position in the chart.
        let mut lines = Vec::with_capacity(160);
        for i in 0u32..160 {
            let digest = Sha256::digest(format!("merryn-sequencer-demo-{i}").as_bytes());
            let mut hex = String::with_capacity(32);
            hex.push_str("7a");
            for b in &digest[..15] {
                use std::fmt::Write;
                let _ = write!(hex, "{b:02x}");
            }
            lines.push(hex);
        }
        set_text(&self.manual_input, lines.join("\n"), window, cx);
        self.representation = Representation::Hex;
        self.mode = SourceMode::Manual;
        self.result_tab = ResultTab::Overview;
        self.analyze_manual(cx);
    }
}

fn first_set_cookie_name(raw_response: &str) -> Option<String> {
    for line in raw_response.lines() {
        if line.is_empty() {
            break;
        }
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("set-cookie")
            && let Some((cookie, _)) = val.trim().split_once('=')
        {
            let cookie = cookie.trim();
            if !cookie.is_empty() {
                return Some(cookie.to_string());
            }
        }
    }
    None
}

impl Render for SequencerPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync(window, cx);
        let meta = PageId::Sequencer.meta();
        let (items, error, analyzing, capturing) = {
            let s = self.state.read(cx);
            let active = matches!(
                s.sequencer_capture_state(),
                Some(TaskState::Running | TaskState::Paused)
            );
            (
                s.inbox.items(PageId::Sequencer).to_vec(),
                self.local_error
                    .clone()
                    .or_else(|| s.tools.sequencer.error.clone()),
                s.tools.sequencer.analyzing,
                active,
            )
        };
        let mode_bar = TabBar::new("sequencer-mode")
            .segmented()
            .small()
            .selected_index(usize::from(self.mode == SourceMode::Live))
            .child(Tab::new().label("Manual / Import"))
            .child(Tab::new().label("Live Capture"))
            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                this.mode = if *ix == 1 {
                    SourceMode::Live
                } else {
                    SourceMode::Manual
                };
                cx.notify();
            }));

        v_flex()
            .size_full()
            .child(
                page_header(meta.icon, meta.title, meta.summary, cx)
                    .child(mode_bar)
                    .child(
                        Button::new("sequencer-clear")
                            .small()
                            .outline()
                            .label("Clear")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.local_error = None;
                                set_text(&this.manual_input, "", window, cx);
                                this.state.update(cx, |s, cx| s.sequencer_clear(cx));
                            })),
                    )
                    .child(if self.mode == SourceMode::Manual {
                        Button::new("sequencer-analyze")
                            .small()
                            .primary()
                            .icon(IconName::Play)
                            .label("Analyze")
                            .disabled(analyzing)
                            .on_click(cx.listener(|this, _, _, cx| this.analyze_manual(cx)))
                    } else {
                        Button::new("sequencer-start-capture")
                            .small()
                            .primary()
                            .icon(IconName::Play)
                            .label("Start capture")
                            .disabled(capturing)
                            .on_click(cx.listener(|this, _, _, cx| this.start_capture(cx)))
                    }),
            )
            .child(
                v_flex()
                    .id("sequencer-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        v_flex()
                            .flex_shrink_0()
                            .gap_3()
                            .p_4()
                            .child(match self.mode {
                                SourceMode::Manual => self.render_manual_panel(&items, cx),
                                SourceMode::Live => self.render_live_panel(&items, cx),
                            })
                            .when_some(error, |p, err| {
                                p.child(inline_message(MessageKind::Error, err, cx))
                            })
                            .child(self.render_results(cx)),
                    ),
            )
    }
}
