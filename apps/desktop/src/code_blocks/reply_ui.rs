//! `ui` fences drawn as native, static views.
//!
//! The fence holds one JSON object whose `type` names the view: `bar`, `line`,
//! `pie`, `stacked_bar`, `stats`, `table`, `key_value` or `callout`. The README
//! documents the fields. [`parse`] accepts a spec only when all of it can be
//! drawn: an unknown field, a ragged row, or a number outside the range the app
//! shows leaves the fence an ordinary code block.
//!
//! A drawn view has no controls and no hover state of its own, and repeats every
//! charted value as text, so nothing depends on reading a color or a length.

use std::{fmt, marker::PhantomData};

use gpui_kit::component::{
    ActiveTheme, Icon, Sizable, StyledExt,
    alert::Alert,
    chart::{LineChart, PieChart},
    description_list::DescriptionList,
    h_flex,
    label::Label,
    table::{Table, TableBody, TableCell, TableHead, TableHeader, TableRow},
    v_flex,
};
use gpui_kit::{
    AnyElement, App, ElementId, Hsla, IntoElement, Role, SharedString, assets, div, prelude::*,
    relative,
};
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor, value::MapAccessDeserializer},
};

use crate::appearance::UiMetrics;

const REPLY_UI_LANGUAGE: &str = "ui";

const MAX_SOURCE_BYTES: usize = 32 * 1024;

/// Most bars, points, rows, tiles or pairs in one view.
const MAX_ITEMS: usize = 50;

/// Most pie slices or stacked series: one per color in [`series_colors`].
const MAX_SERIES: usize = 8;

/// Most columns in one table.
const MAX_COLUMNS: usize = 6;

/// Longest word, in characters, that widens its table column.
const MAX_COLUMN_WORD: usize = 16;

const MAX_SHORT_TEXT: usize = 120;
const MAX_LONG_TEXT: usize = 2000;

/// The largest integer up to which an `f64` holds every integer.
const MAX_NUMBER: f64 = 9_007_199_254_740_991.;

/// A smaller nonzero number would show as a long run of zeros.
const MIN_NUMBER: f64 = 1e-12;

pub(crate) fn is_reply_ui(language: &str) -> bool {
    language.trim().eq_ignore_ascii_case(REPLY_UI_LANGUAGE)
}

/// The view a fence describes, or `None` when it is to stay a code block.
pub(super) fn parse(language: &str, source: &str) -> Option<ReplyUi> {
    if !is_reply_ui(language) || source.len() > MAX_SOURCE_BYTES {
        return None;
    }

    let Object(view) = serde_json::from_str::<Object<ReplyUi>>(source).ok()?;

    (view.is_drawable() && !has_tiny_number(source)).then_some(view)
}

/// Check numeric tokens outside strings, since JSON decoding can round a tiny
/// nonzero number to zero before [`Number`] sees it.
fn has_tiny_number(json: &str) -> bool {
    let mut quoted = false;
    let mut escaped = false;

    json.split(|c: char| {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '"' {
            quoted = !quoted;
        }

        quoted || !matches!(c, '0'..='9' | '+' | '-' | '.' | 'e' | 'E')
    })
    .any(|token| {
        let digits = token.split(['e', 'E']).next().unwrap_or_default();

        digits.contains(|c| matches!(c, '1'..='9'))
            && token
                .parse::<f64>()
                .is_ok_and(|value| value.abs() < MIN_NUMBER)
    })
}

/// A `T` written as a JSON object. Serde's derived types also accept an array of
/// their field values, which is not part of the format.
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Fields<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for Fields<T> {
            type Value = Object<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, fields: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(fields)).map(Object)
            }
        }

        deserializer.deserialize_map(Fields(PhantomData))
    }
}

fn objects<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<T>, D::Error> {
    let objects = Vec::<Object<T>>::deserialize(deserializer)?;

    Ok(objects.into_iter().map(|Object(value)| value).collect())
}

/// One nonblank line: a title, label or column name.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(try_from = "String")]
pub(super) struct ShortText(SharedString);

impl TryFrom<String> for ShortText {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if text.trim().is_empty()
            || text.chars().count() > MAX_SHORT_TEXT
            || text.chars().any(char::is_control)
        {
            return Err("expected one short line of text");
        }

        Ok(Self(text.into()))
    }
}

/// Text that may be empty or span lines.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(try_from = "String")]
pub(super) struct LongText(SharedString);

impl TryFrom<String> for LongText {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if text.chars().count() > MAX_LONG_TEXT || text.chars().any(|c| c.is_control() && c != '\n')
        {
            return Err("expected bounded plain text");
        }

        Ok(Self(text.into()))
    }
}

/// A number in the range the views show as plain decimals. Digits beyond the
/// precision of an `f64` are rounded.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(try_from = "f64")]
pub(super) struct Number(f64);

impl TryFrom<f64> for Number {
    type Error = &'static str;

    fn try_from(number: f64) -> Result<Self, Self::Error> {
        if number == 0. {
            return Ok(Self(0.));
        }

        (MIN_NUMBER..=MAX_NUMBER)
            .contains(&number.abs())
            .then_some(Self(number))
            .ok_or("expected a number in the range that can be shown")
    }
}

impl Number {
    fn text(self) -> SharedString {
        self.0.to_string().into()
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(untagged)]
pub(super) enum Value {
    Number(Number),
    Text(LongText),
}

impl Value {
    fn text(&self) -> SharedString {
        match self {
            Self::Number(number) => number.text(),
            Self::Text(text) => text.0.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Datum {
    label: ShortText,
    value: Number,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Stack {
    label: ShortText,
    values: Vec<Number>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Stat {
    label: ShortText,
    value: Value,
    note: Option<LongText>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pair {
    label: ShortText,
    value: Value,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize)]
#[serde(try_from = "String")]
pub(super) enum Tone {
    #[default]
    Info,
    Success,
    Warning,
    Error,
}

impl TryFrom<String> for Tone {
    type Error = &'static str;

    fn try_from(tone: String) -> Result<Self, &'static str> {
        match tone.as_str() {
            "info" => Ok(Self::Info),
            "success" => Ok(Self::Success),
            "warning" => Ok(Self::Warning),
            "error" => Ok(Self::Error),
            _ => Err("expected info, success, warning or error"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum ReplyUi {
    Bar {
        title: Option<ShortText>,
        #[serde(deserialize_with = "objects")]
        data: Vec<Datum>,
    },
    StackedBar {
        title: Option<ShortText>,
        series: Vec<ShortText>,
        #[serde(deserialize_with = "objects")]
        data: Vec<Stack>,
    },
    Line {
        title: Option<ShortText>,
        #[serde(deserialize_with = "objects")]
        data: Vec<Datum>,
    },
    Pie {
        title: Option<ShortText>,
        #[serde(deserialize_with = "objects")]
        data: Vec<Datum>,
    },
    Stats {
        title: Option<ShortText>,
        #[serde(deserialize_with = "objects")]
        items: Vec<Stat>,
    },
    Table {
        title: Option<ShortText>,
        columns: Vec<ShortText>,
        rows: Vec<Vec<Value>>,
    },
    KeyValue {
        title: Option<ShortText>,
        #[serde(deserialize_with = "objects")]
        items: Vec<Pair>,
    },
    Callout {
        title: Option<ShortText>,
        #[serde(default)]
        tone: Tone,
        text: LongText,
    },
}

impl ReplyUi {
    fn is_drawable(&self) -> bool {
        let fits = |len: usize, most: usize| (1..=most).contains(&len);

        match self {
            Self::Bar { data, .. } => fits(data.len(), MAX_ITEMS),
            Self::StackedBar { series, data, .. } => {
                fits(series.len(), MAX_SERIES)
                    && fits(data.len(), MAX_ITEMS)
                    && data.iter().all(|stack| {
                        stack.values.len() == series.len()
                            && stack.values.iter().all(|value| value.0 >= 0.)
                    })
            }
            Self::Line { data, .. } => data.len() >= 2 && fits(data.len(), MAX_ITEMS),
            Self::Pie { data, .. } => {
                fits(data.len(), MAX_SERIES)
                    && data.iter().all(|slice| slice.value.0 >= 0.)
                    && data.iter().any(|slice| slice.value.0 > 0.)
            }
            Self::Stats { items, .. } => fits(items.len(), MAX_ITEMS),
            Self::Table { columns, rows, .. } => {
                fits(columns.len(), MAX_COLUMNS)
                    && fits(rows.len(), MAX_ITEMS)
                    && rows.iter().all(|row| row.len() == columns.len())
            }
            Self::KeyValue { items, .. } => fits(items.len(), MAX_ITEMS),
            Self::Callout { text, .. } => !text.0.trim().is_empty(),
        }
    }

    /// What the code card's header calls this view.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Bar { .. } => "Bar chart",
            Self::StackedBar { .. } => "Stacked bar chart",
            Self::Line { .. } => "Line chart",
            Self::Pie { .. } => "Pie chart",
            Self::Stats { .. } => "Stats",
            Self::Table { .. } => "Table",
            Self::KeyValue { .. } => "Details",
            Self::Callout { .. } => "Callout",
        }
    }

    fn title(&self) -> Option<&SharedString> {
        match self {
            Self::Bar { title, .. }
            | Self::StackedBar { title, .. }
            | Self::Line { title, .. }
            | Self::Pie { title, .. }
            | Self::Stats { title, .. }
            | Self::Table { title, .. }
            | Self::KeyValue { title, .. }
            | Self::Callout { title, .. } => title.as_ref().map(|title| &title.0),
        }
    }

    pub fn render(&self, cx: &App) -> AnyElement {
        let metrics = UiMetrics::read(cx);
        let name: SharedString = match self.title() {
            Some(title) => format!("{}: {title}", self.name()).into(),
            None => self.name().into(),
        };
        let view = match self {
            Self::Bar { data, .. } => bar_chart(name, data, cx),
            Self::StackedBar { series, data, .. } => stacked_bars(name, series, data, cx),
            Self::Line { data, .. } => line_chart(name, data, cx),
            Self::Pie { data, .. } => pie_chart(name, data, cx),
            Self::Stats { items, .. } => stat_tiles(items, cx),
            Self::Table { columns, rows, .. } => table(name, columns, rows),
            Self::KeyValue { items, .. } => key_values(items, cx),
            Self::Callout { tone, text, .. } => callout(*tone, text, cx),
        };

        v_flex()
            .id("reply-ui")
            .debug_selector(|| "reply-ui".to_owned())
            .w_full()
            .min_w_0()
            .p(metrics.spacing(8.))
            .gap(metrics.spacing(8.))
            .text_sm()
            .when_some(self.title().cloned(), |body, title| {
                body.child(text("title", title).font_semibold())
            })
            .child(view)
            .into_any_element()
    }
}

/// Wrapping text that assistive technology reads; `id` is unique among siblings.
fn text(id: impl Into<ElementId>, content: impl Into<SharedString>) -> Label {
    Label::new(content).id(id).min_w_0()
}

/// Theme hues that stay distinct in both appearances. Kit's own chart ramp is
/// five shades of one blue, too close to tell neighbors apart.
fn series_colors(cx: &App) -> [Hsla; MAX_SERIES] {
    let theme = cx.theme();

    [
        theme.chart_2,
        theme.yellow,
        theme.magenta,
        theme.green,
        theme.cyan,
        theme.red,
        theme.muted_foreground,
        theme.foreground,
    ]
}

/// A label and its value, with the color it is charted in.
struct ChartedValue {
    color: Option<Hsla>,
    label: SharedString,
    value: SharedString,
}

fn charted_values(values: impl IntoIterator<Item = ChartedValue>, cx: &App) -> AnyElement {
    let metrics = UiMetrics::read(cx);

    h_flex()
        .w_full()
        .flex_wrap()
        .gap_x(metrics.spacing(16.))
        .gap_y(metrics.spacing(4.))
        .children(values.into_iter().enumerate().map(|(index, charted)| {
            h_flex()
                .id(("charted-value", index))
                .max_w_full()
                .min_w_0()
                .gap(metrics.spacing(6.))
                .when_some(charted.color, |entry, color| {
                    entry.child(
                        div()
                            .size(metrics.text(8.))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(color),
                    )
                })
                .child(text("label", charted.label).text_color(cx.theme().muted_foreground))
                .child(text("value", charted.value).flex_shrink_0())
        }))
        .into_any_element()
}

/// Each value's bar under its label, all drawn from one zero line: negative
/// values to its left, positive ones to its right.
fn bar_chart(name: SharedString, data: &[Datum], cx: &App) -> AnyElement {
    let metrics = UiMetrics::read(cx);
    let lowest = data.iter().map(|bar| bar.value.0).fold(0., f64::min);
    let highest = data.iter().map(|bar| bar.value.0).fold(0., f64::max);
    let share = |length: f64| relative((length / (highest - lowest)) as f32);

    v_flex()
        .id("bars")
        .debug_selector(|| "reply-ui-bars".to_owned())
        .role(Role::Figure)
        .aria_label(name)
        .w_full()
        .gap(metrics.spacing(12.))
        .children(data.iter().enumerate().map(|(index, bar)| {
            let value = bar.value.0;

            v_flex()
                .id(("bar", index))
                .w_full()
                .gap(metrics.spacing(4.))
                .child(
                    h_flex()
                        .debug_selector(|| format!("reply-ui-bar-text-{index}"))
                        .w_full()
                        .flex_wrap()
                        .gap_x(metrics.spacing(8.))
                        .child(text("label", bar.label.0.clone()))
                        .child(text("value", bar.value.text()).ml_auto()),
                )
                .child(
                    div()
                        .w_full()
                        .h(metrics.text(14.))
                        .when(value != 0., |track| {
                            track.child(
                                div()
                                    .debug_selector(|| format!("reply-ui-bar-{index}"))
                                    .h_full()
                                    .ml(share(value.min(0.) - lowest))
                                    .w(share(value.abs()))
                                    .rounded_sm()
                                    .bg(cx.theme().chart_2),
                            )
                        }),
                )
        }))
        .into_any_element()
}

/// Each stack's bar, as long as its share of the largest total, over its values.
fn stacked_bars(name: SharedString, series: &[ShortText], data: &[Stack], cx: &App) -> AnyElement {
    let metrics = UiMetrics::read(cx);
    let colors = series_colors(cx);
    let largest = data
        .iter()
        .map(|stack| stack.values.iter().map(|value| value.0).sum::<f64>())
        .fold(0., f64::max);

    v_flex()
        .id("stacks")
        .debug_selector(|| "reply-ui-stacks".to_owned())
        .role(Role::Figure)
        .aria_label(name)
        .w_full()
        .gap(metrics.spacing(12.))
        .children(data.iter().enumerate().map(|(index, stack)| {
            let segments = stack
                .values
                .iter()
                .zip(colors)
                .filter(|(value, _)| value.0 > 0.)
                .map(|(value, color)| {
                    div()
                        .debug_selector(|| "reply-ui-segment".to_owned())
                        .h_full()
                        .w(relative((value.0 / largest) as f32))
                        .bg(color)
                });

            v_flex()
                .id(("stack", index))
                .w_full()
                .gap(metrics.spacing(4.))
                .child(text("label", stack.label.0.clone()))
                .child(
                    h_flex()
                        .w_full()
                        .h(metrics.text(14.))
                        .rounded_sm()
                        .overflow_hidden()
                        .children(segments),
                )
                .child(charted_values(
                    series
                        .iter()
                        .zip(&stack.values)
                        .zip(colors)
                        .map(|((series, value), color)| ChartedValue {
                            color: Some(color),
                            label: series.0.clone(),
                            value: value.text(),
                        }),
                    cx,
                ))
        }))
        .into_any_element()
}

fn line_chart(name: SharedString, data: &[Datum], cx: &App) -> AnyElement {
    let metrics = UiMetrics::read(cx);
    let all_zero = data.iter().all(|point| point.value.0 == 0.);
    let short_labels = data.iter().all(|point| point.label.0.chars().count() <= 5);
    let line = LineChart::new(data.to_vec())
        .id("line")
        .accessibility_label(name)
        .interactive(false)
        .appear(false)
        .x(|point| point.label.0.clone())
        .x_axis(short_labels)
        .y(|point| point.value.0)
        .linear()
        .dot()
        .x_tick_count(3)
        .y_axis(true)
        .y_tick_format(tick_label)
        .when(all_zero, |line| line.y_domain(0., 1.).y_padding(0., 0.));

    v_flex()
        .w_full()
        .gap(metrics.spacing(8.))
        .child(
            div()
                .debug_selector(|| "reply-ui-line".to_owned())
                .w_full()
                .h(metrics.text(160.))
                .child(line),
        )
        .child(charted_values(
            data.iter().map(|point| ChartedValue {
                color: None,
                label: point.label.0.clone(),
                value: point.value.text(),
            }),
            cx,
        ))
        .into_any_element()
}

/// Three significant digits, which keep the vertical axis narrow enough for a
/// plot beside it.
fn tick_label(value: f64) -> String {
    if value == 0. {
        return "0".to_owned();
    }

    let rounded = format!("{value:.2e}").parse().unwrap_or(value);
    let (unit, suffix) = match rounded.abs() {
        size if size < 0.01 => return format!("{rounded:e}"),
        size if size < 1e3 => (1., ""),
        size if size < 1e6 => (1e3, "K"),
        size if size < 1e9 => (1e6, "M"),
        size if size < 1e12 => (1e9, "B"),
        _ => (1e12, "T"),
    };

    format!("{}{suffix}", rounded / unit)
}

fn pie_chart(name: SharedString, data: &[Datum], cx: &App) -> AnyElement {
    let metrics = UiMetrics::read(cx);
    let total: f64 = data.iter().map(|slice| slice.value.0).sum();
    let share = move |value: f64| format!("{:.1}%", value / total * 100.);
    let slices = data
        .iter()
        .map(|slice| slice.value.0)
        .zip(series_colors(cx));
    let pie = PieChart::new(slices)
        .id("pie")
        .accessibility_label(name)
        .interactive(false)
        .appear(false)
        .value(move |(value, _)| (value / total) as f32)
        .color(|(_, color)| *color)
        .label(move |(value, _)| share(*value).into())
        .label_line_color({
            let line = cx.theme().muted_foreground;
            move |_| line
        });

    v_flex()
        .w_full()
        .gap(metrics.spacing(8.))
        .child(
            div()
                .debug_selector(|| "reply-ui-pie".to_owned())
                .w_full()
                .h(metrics.text(180.))
                .child(pie),
        )
        .child(charted_values(
            data.iter()
                .zip(series_colors(cx))
                .map(|(slice, color)| ChartedValue {
                    color: Some(color),
                    label: slice.label.0.clone(),
                    value: format!("{} ({})", slice.value.text(), share(slice.value.0)).into(),
                }),
            cx,
        ))
        .into_any_element()
}

fn stat_tiles(items: &[Stat], cx: &App) -> AnyElement {
    let metrics = UiMetrics::read(cx);
    let theme = cx.theme();

    h_flex()
        .w_full()
        .flex_wrap()
        .items_stretch()
        .gap(metrics.spacing(8.))
        .children(items.iter().enumerate().map(|(index, stat)| {
            v_flex()
                .id(("stat", index))
                .debug_selector(|| format!("reply-ui-stat-{index}"))
                .flex_1()
                .min_w(metrics.text(116.))
                .p(metrics.spacing(12.))
                .gap(metrics.spacing(4.))
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .child(text("label", stat.label.0.clone()).text_color(theme.muted_foreground))
                .child(
                    text("value", stat.value.text())
                        .text_size(metrics.text(20.))
                        .line_height(relative(1.25))
                        .font_semibold(),
                )
                .when_some(stat.note.as_ref(), |tile, note| {
                    tile.child(text("note", note.0.clone()).text_color(theme.muted_foreground))
                })
        }))
        .into_any_element()
}

/// Each column's share of the table's width, by its longest word or number, so
/// that a wide number is not broken while short columns have room to spare.
fn column_shares(columns: &[ShortText], rows: &[Vec<Value>]) -> Vec<f32> {
    /// The cell's side padding, in characters.
    const PADDING: usize = 2;

    let longest_word = |text: &str| {
        text.split_whitespace()
            .map(|word| word.chars().count())
            .max()
            .unwrap_or_default()
    };
    let widths: Vec<_> = columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            let longest = rows
                .iter()
                .map(|row| longest_word(&row[index].text()))
                .fold(longest_word(&column.0), usize::max);

            longest.min(MAX_COLUMN_WORD) + PADDING
        })
        .collect();
    let total: usize = widths.iter().sum();

    widths
        .into_iter()
        .map(|width| width as f32 / total as f32)
        .collect()
}

/// Kit's plain table, with columns that shrink to the reply instead of being cut
/// off at their usual minimum width, and all-number columns aligned right.
fn table(name: SharedString, columns: &[ShortText], rows: &[Vec<Value>]) -> AnyElement {
    let numeric: Vec<_> = (0..columns.len())
        .map(|column| {
            rows.iter()
                .all(|row| matches!(row[column], Value::Number(_)))
        })
        .collect();
    let shares = column_shares(columns, rows);
    let content = |row: usize, column: usize, content: SharedString| {
        div()
            .debug_selector(|| format!("reply-ui-cell-{row}-{column}"))
            .w_full()
            .min_w_0()
            .when(numeric[column], |cell| cell.text_right())
            .child(text("text", content))
    };

    Table::new()
        .id("table")
        .accessibility_label(name)
        .small()
        .child(
            TableHeader::new().child(TableRow::new().children(columns.iter().enumerate().map(
                |(index, column)| {
                    TableHead::new()
                        .flex_basis(relative(shares[index]))
                        .min_w_0()
                        .child(content(0, index, column.0.clone()).font_semibold())
                },
            ))),
        )
        .child(
            TableBody::new().children(rows.iter().enumerate().map(|(row_index, row)| {
                TableRow::new().children(row.iter().enumerate().map(|(index, value)| {
                    TableCell::new()
                        .flex_basis(relative(shares[index]))
                        .min_w_0()
                        .child(content(row_index + 1, index, value.text()))
                }))
            })),
        )
        .into_any_element()
}

fn key_values(items: &[Pair], cx: &App) -> AnyElement {
    let metrics = UiMetrics::read(cx);

    items
        .iter()
        .enumerate()
        .fold(
            DescriptionList::horizontal()
                .bordered(false)
                .columns(1)
                .label_width(relative(0.4)),
            |list, (index, pair)| {
                list.item(
                    text(("key", index), pair.label.0.clone())
                        .pr(metrics.spacing(12.))
                        .text_color(cx.theme().muted_foreground)
                        .into_any_element(),
                    text(("value", index), pair.value.text()).into_any_element(),
                    1,
                )
            },
        )
        .into_any_element()
}

/// Kit's alert, with its text in the reading color: the tone's own color is too
/// faint on a light card, so only the icon, border and tint carry it.
fn callout(tone: Tone, content: &LongText, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let message = content.0.clone();
    let (alert, icon, color) = match tone {
        Tone::Info => (
            Alert::info("callout", message),
            assets::IconName::Info,
            theme.info,
        ),
        Tone::Success => (
            Alert::success("callout", message),
            assets::IconName::CircleCheck,
            theme.success,
        ),
        Tone::Warning => (
            Alert::warning("callout", message),
            assets::IconName::TriangleAlert,
            theme.warning,
        ),
        Tone::Error => (
            Alert::error("callout", message),
            assets::IconName::CircleX,
            theme.danger,
        ),
    };

    alert
        .icon(Icon::new(icon).text_color(color))
        .text_color(theme.foreground)
        .into_any_element()
}

/// One valid spec per view, with text that its drawing must show.
#[cfg(test)]
pub(super) const FIXTURES: [(&str, &str, &[&str]); 8] = [
    (
        "Bar chart",
        r#"{"type":"bar","title":"Net change","data":[{"label":"North","value":12.5},{"label":"A region with a much longer name than the others","value":-4},{"label":"North","value":0}]}"#,
        &[
            "Net change",
            "North",
            "12.5",
            "A region with a much longer name than the others",
            "-4",
        ],
    ),
    (
        "Stacked bar chart",
        r#"{"type":"stacked_bar","title":"Users","series":["Web","App"],"data":[{"label":"Q1","values":[30,10]},{"label":"Q2","values":[20,0]}]}"#,
        &["Users", "Web", "App", "Q1", "30", "10", "Q2", "20", "0"],
    ),
    (
        "Line chart",
        r#"{"type":"line","title":"Latency (ms)","data":[{"label":"Mon","value":120},{"label":"Tue","value":95.5},{"label":"Wed","value":101}]}"#,
        &["Latency (ms)", "Mon", "120", "Tue", "95.5", "Wed", "101"],
    ),
    (
        "Pie chart",
        r#"{"type":"pie","title":"Disk","data":[{"label":"Apps","value":50},{"label":"Photos","value":30},{"label":"Free","value":20}]}"#,
        &[
            "Disk",
            "Apps",
            "50 (50.0%)",
            "Photos",
            "30 (30.0%)",
            "Free",
            "20 (20.0%)",
        ],
    ),
    (
        "Stats",
        r#"{"type":"stats","title":"This week","items":[{"label":"Revenue","value":"$1,200","note":"Up 8%"},{"label":"Orders","value":42},{"label":"Refunds","value":0}]}"#,
        &["This week", "Revenue", "$1,200", "Up 8%", "Orders", "42"],
    ),
    (
        "Table",
        r#"{"type":"table","title":"Plans","columns":["Plan","Notes","Price"],"rows":[["Free","One device",0],["Pro","Every device, with priority support",12.5]]}"#,
        &[
            "Plans",
            "Plan",
            "Notes",
            "Free",
            "Every device, with priority support",
            "12.5",
        ],
    ),
    (
        "Details",
        r#"{"type":"key_value","title":"Build","items":[{"label":"Commit","value":"45bd5dd"},{"label":"Tests","value":128}]}"#,
        &["Build", "Commit", "45bd5dd", "Tests", "128"],
    ),
    (
        "Callout",
        r#"{"type":"callout","title":"Before you start","tone":"warning","text":"Back up the database.\nThis cannot be undone."}"#,
        &[
            "Before you start",
            "Back up the database.\nThis cannot be undone.",
        ],
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn draws(source: &str) -> bool {
        parse("ui", source).is_some()
    }

    #[test]
    fn every_kind_of_view_parses_from_its_fence() {
        for (name, source, _) in FIXTURES {
            let view = parse("ui", source).unwrap_or_else(|| panic!("{name} parses"));

            assert_eq!(view.name(), name);
            assert_eq!(parse(" UI ", source), Some(view), "the language is lenient");
            assert_eq!(parse("json", source), None, "only ui fences are views");
        }
    }

    #[test]
    fn a_spec_that_is_malformed_or_has_unknown_parts_is_not_a_view() {
        for source in [
            "",
            "{",
            "[]",
            r#"{"type":"slider","title":"Volume"}"#,
            r#"{"data":[{"label":"a","value":1}]}"#,
            r#"{"type":"bar"}"#,
            r#"{"type":"bar","data":[{"label":"a","value":1}],"onClick":"x"}"#,
            r#"{"type":"bar","data":[{"label":"a","value":1,"href":"x"}]}"#,
            r#"{"type":"bar","data":[{"label":"a","value":1}]} trailing"#,
            r#"{"type":"callout","tone":"loud","text":"Hi"}"#,
            r#"{"type":"stats","items":[{"label":"a","value":null}]}"#,
            r#"{"type":"callout","tone":{"warning":null},"text":"Hi"}"#,
            r#"{"type":{"callout":null},"text":"Hi"}"#,
            r#"{"type":"callout","type":"callout","text":"Hi"}"#,
            r#"{"type":"callout","text":"Hi","text":"Bye"}"#,
            r#"{"type":"bar","data":[{"label":"a","label":"b","value":1}]}"#,
        ] {
            assert!(!draws(source), "{source}");
        }
    }

    #[test]
    fn arrays_of_field_values_do_not_stand_in_for_objects() {
        for source in [
            r#"["callout",null,"info","Hi"]"#,
            r#"["bar",null,[{"label":"a","value":1}]]"#,
            r#"{"type":"bar","data":[["a",1]]}"#,
            r#"{"type":"line","data":[["a",1],["b",2]]}"#,
            r#"{"type":"pie","data":[["a",1]]}"#,
            r#"{"type":"stacked_bar","series":["s"],"data":[["a",[1]]]}"#,
            r#"{"type":"stats","items":[["a",1,null]]}"#,
            r#"{"type":"key_value","items":[["a",1]]}"#,
        ] {
            assert!(!draws(source), "{source}");
        }
    }

    #[test]
    fn numbers_too_small_to_read_are_not_shown_as_zero() {
        let long = format!("0.{}1", "0".repeat(400));
        for number in ["1e-999", "-1E-999", "0.5e-400", "5e-324", long.as_str()] {
            for source in [
                format!(r#"{{"type":"bar","data":[{{"label":"a","value":{number}}}]}}"#),
                format!(r#"{{"type":"table","columns":["a"],"rows":[[{number}]]}}"#),
                format!(
                    r#"{{"type":"stacked_bar","series":["a","b"],"data":[{{"label":"x","values":[1, {number} ]}}]}}"#
                ),
            ] {
                assert!(!draws(&source), "{source}");
            }
        }

        let valid = r#"{"type":"table","columns":["a","b"],"rows":[
            [0e-999,0.000], ["1e-999","\"1e-999,"], ["\\","1e-999"], ["\u005c","é 1e-999"]
        ]}"#;
        assert!(draws(valid));
    }

    #[test]
    fn ragged_rows_and_series_are_not_views() {
        for source in [
            r#"{"type":"table","columns":["a","b"],"rows":[["1","2"],["3"]]}"#,
            r#"{"type":"table","columns":["a"],"rows":[["1","2"]]}"#,
            r#"{"type":"stacked_bar","series":["a","b"],"data":[{"label":"x","values":[1]}]}"#,
            r#"{"type":"stacked_bar","series":["a"],"data":[{"label":"x","values":[1,2]}]}"#,
        ] {
            assert!(!draws(source), "{source}");
        }
    }

    #[test]
    fn numbers_a_view_cannot_show_or_chart_are_not_views() {
        let bar = |value: &str| {
            draws(&format!(
                r#"{{"type":"bar","data":[{{"label":"a","value":{value}}}]}}"#
            ))
        };

        for value in ["0", "-0.0", "-3.25", "9007199254740991", "1e-12"] {
            assert!(bar(value), "{value}");
        }
        for value in [
            "9007199254740993",
            "1e999",
            "-1e300",
            "1e-300",
            "NaN",
            "\"5\"",
        ] {
            assert!(!bar(value), "{value}");
        }
        for source in [
            r#"{"type":"pie","data":[{"label":"a","value":3},{"label":"b","value":-1}]}"#,
            r#"{"type":"pie","data":[{"label":"a","value":0}]}"#,
            r#"{"type":"stacked_bar","series":["a"],"data":[{"label":"x","values":[-1]}]}"#,
            r#"{"type":"line","data":[{"label":"a","value":1}]}"#,
        ] {
            assert!(!draws(source), "{source}");
        }
    }

    #[test]
    fn views_are_bounded() {
        let pie = |slices: usize| {
            let data = vec![r#"{"label":"a","value":1}"#; slices].join(",");
            draws(&format!(r#"{{"type":"pie","data":[{data}]}}"#))
        };
        let details = |items: usize| {
            let items = vec![r#"{"label":"a","value":"b"}"#; items].join(",");
            draws(&format!(r#"{{"type":"key_value","items":[{items}]}}"#))
        };
        let callout =
            |text: &str| draws(&serde_json::json!({"type": "callout", "text": text}).to_string());
        let titled = |title: &str| {
            draws(&serde_json::json!({"type": "callout", "title": title, "text": "a"}).to_string())
        };

        assert!(!pie(0) && pie(MAX_SERIES) && !pie(MAX_SERIES + 1));
        assert!(!details(0) && details(MAX_ITEMS) && !details(MAX_ITEMS + 1));
        assert!(callout(&"a".repeat(MAX_LONG_TEXT)) && !callout(&"a".repeat(MAX_LONG_TEXT + 1)));
        assert!(!callout(" ") && !callout("bell \u{7}"));
        assert!(titled(&"a".repeat(MAX_SHORT_TEXT)) && !titled(&"a".repeat(MAX_SHORT_TEXT + 1)));
        assert!(!titled("") && !titled("two\nlines"));
        assert!(!draws(&format!(
            r#"{{"type":"callout","text":"a"}}{}"#,
            " ".repeat(MAX_SOURCE_BYTES)
        )));
    }

    #[test]
    fn axis_text_stays_short() {
        assert_eq!(tick_label(0.), "0");
        assert_eq!(tick_label(960.), "960");
        assert_eq!(tick_label(1500.), "1.5K");
        assert_eq!(tick_label(9682.), "9.68K");
        assert_eq!(tick_label(19_364.), "19.4K");
        assert_eq!(tick_label(-250_000.), "-250K");
        assert_eq!(tick_label(999_960.), "1M");
        assert_eq!(tick_label(2.5e9), "2.5B");
        assert_eq!(tick_label(25.25), "25.2");
        assert_eq!(tick_label(0.0512), "0.0512");
        assert_eq!(tick_label(3.21e-12), "3.21e-12");
        assert_eq!(tick_label(-1.23e15), "-1230T");
    }
}
