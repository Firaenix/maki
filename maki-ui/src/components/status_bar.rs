use std::borrow::Cow;
use std::collections::{HashSet, VecDeque};
use std::env;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::{Duration, Instant};

use super::tool_display::resolve_span_style;
use super::{RetryInfo, Status};

use crate::animation::spinner_frame;
use crate::repaint::{Cadence, Dirty};
use crate::theme;

use maki_config::StatusBarSegment;
use maki_lua::{
    StatusBarBuiltin, StatusBarFormat, StatusBarItem, StatusBarItemKind, StatusBarLayout,
    StatusBarTier, default_cost_precision,
};
use maki_providers::format_tokens;
use notify::{Config, Error, Event, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use tracing::warn;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const TRUNCATE_PREFIX: &str = "..";
const CWD_MODEL_SEPARATOR: &str = "  ";
const FAST_LABEL: &str = " [fast]";
const WORKFLOW_LABEL: &str = " [workflow]";
const RESTRICTED_LABEL: &str = " [restricted]";
const YOLO_LABEL: &str = " [yolo]";
const YOLO_DIM_FACTOR: f32 = 0.15;

const MODE_BUILD_TEXT: &str = "[BUILD]";
const MODE_PLAN_TEXT: &str = "[PLAN]";
const MODE_BASH_TEXT: &str = "[BASH]";
const MODE_BUILD_SHORT: &str = "build";
const MODE_PLAN_SHORT: &str = "plan";
const MODE_BASH_SHORT: &str = "bash";
const AUTO_SCROLL_LABEL: &str = "auto-scroll paused";
const FAST_SHORT_LABEL: &str = "fast";
const WORKFLOW_SHORT_LABEL: &str = "workflow";
const RESTRICTED_SHORT_LABEL: &str = "restricted";
const YOLO_SHORT_LABEL: &str = "yolo";
const THINKING_ADAPTIVE_LABEL: &str = "adaptive";
const THINKING_TOKENS_SUFFIX: &str = " tokens";
const SUBSIDY_TILDE: char = '~';
const SIGMA: char = '\u{03a3}';
const PICKING_ARROW: &str = " \u{2192} ";
const DEFAULT_FLEX_MIN_WIDTH: usize = 4;

pub struct UsageStats {
    /// The whole session's bill, drawn next to the focused chat's own once
    /// subagents make the two differ.
    pub global_cost: Option<f64>,
    pub context_size: u32,
    pub cost: Option<f64>,
    /// What this chat's turns would have cost at the provider's published list
    /// price, shown next to `cost` only when the model is subsidised.
    pub list_cost: Option<f64>,
    pub subsidy_source: Option<Arc<str>>,
    pub context_window: u32,
    pub show_global: bool,
}

/// Everything in the bar that changes with the clock. Both the renderer and
/// the cadence asks for frames from it, so a spinner can't freeze and an idle
/// bar can't keep painting.
pub struct Motion<'a> {
    pub working: bool,
    pub restoring: bool,
    pub retry: Option<&'a RetryInfo>,
}

pub struct StatusBarContext<'a> {
    pub status: &'a Status,
    pub motion: Motion<'a>,
    pub mode_label: Cow<'static, str>,
    pub mode_style: Style,
    pub model_id: &'a str,
    pub stats: UsageStats,
    pub auto_scroll: bool,
    pub chat_name: Option<&'a str>,
    pub thinking_label: Option<Cow<'static, str>>,
    pub fast: bool,
    pub workflow: bool,
    /// The folder has a trust question nobody answered with a yes. Sourced from
    /// the question, not from `!is_trusted()`, which is true in every folder
    /// with no `.maki` at all.
    pub restricted: bool,
    pub yolo: bool,
    /// `(id, text, style)` from `maki.ui.status_segment`.
    pub plugin_segments: Vec<(String, String, String)>,
    /// Active plugin layout from `maki.ui.status_bar`, or `None` for the
    /// built-in text bar.
    pub layout: Option<&'a StatusBarLayout>,
}

pub struct StatusBar {
    flash: Option<(String, Instant)>,
    /// Messages waiting for the line, oldest first.
    queued: VecDeque<String>,
    started_at: Instant,
    cwd_branch: String,
    pub flash_duration: Duration,
    hidden: HashSet<StatusBarSegment>,
    branch_update_rx: Option<Receiver<()>>,
    /// Nobody reads this. It is here so it dies with the bar, and dropping it
    /// stops notify's event thread and closes the inotify fd. Every session
    /// builds its own bar, so a watcher that outlives it leaks a thread.
    _branch_watcher: Option<RecommendedWatcher>,
}

struct RenderedChunk {
    text: String,
    style: Style,
    flexible: bool,
    max_width: Option<usize>,
    min_width: usize,
    sep_override: Option<String>,
}

impl StatusBar {
    #[cfg(test)]
    pub fn new(flash_duration: Duration) -> Self {
        Self::with_hidden(flash_duration, HashSet::new())
    }

    pub fn with_hidden(flash_duration: Duration, hidden: HashSet<StatusBarSegment>) -> Self {
        let (branch_update_rx, branch_watcher) = watch_branch().unzip();
        Self {
            flash: None,
            queued: VecDeque::new(),
            started_at: Instant::now(),
            cwd_branch: cwd_branch_label(),
            flash_duration,
            hidden,
            branch_update_rx,
            _branch_watcher: branch_watcher,
        }
    }

    /// Shows {msg} now, replacing whatever was showing. It answers something
    /// the user just did, and they want the latest state, not the one before.
    pub fn flash(&mut self, msg: String) {
        self.flash = Some((msg, Instant::now()));
    }

    /// Shows {msg} once the line is free, behind anything already waiting.
    /// Startup warnings come in a batch, and [`Self::flash`] would keep only
    /// the last of them.
    pub fn queue_flash(&mut self, msg: String) {
        if self.flash.is_some() {
            self.queued.push_back(msg);
            return;
        }
        self.flash = Some((msg, Instant::now()));
    }

    #[cfg(test)]
    pub fn flash_text(&self) -> Option<&str> {
        self.flash.as_ref().map(|(s, _)| s.as_str())
    }

    pub fn refresh_cwd(&mut self) {
        self.cwd_branch = cwd_branch_label();
        (self.branch_update_rx, self._branch_watcher) = watch_branch().unzip();
    }

    pub fn poll_branch_update(&mut self) -> Dirty {
        let Some(rx) = &self.branch_update_rx else {
            return Dirty::NO;
        };
        if rx.try_iter().next().is_none() {
            return Dirty::NO;
        }
        let branch = cwd_branch_label();
        let changed = branch != self.cwd_branch;
        self.cwd_branch = branch;
        Dirty::from(changed)
    }

    /// Takes down what is showing and hands the line to the next waiting
    /// message. The queue is kept on purpose: a turn ending makes a hint like
    /// "press esc again" stale, but not a startup warning nobody read yet.
    pub fn clear_flash(&mut self) {
        self.show_next();
    }

    pub fn clear_expired_hint(&mut self) -> Dirty {
        if self
            .flash
            .as_ref()
            .is_none_or(|(_, t)| t.elapsed() < self.flash_duration)
        {
            return Dirty::NO;
        }
        self.show_next();
        Dirty::YES
    }

    /// The one way a message leaves the line, so none can leave it without
    /// handing it to the next.
    fn show_next(&mut self) {
        self.flash = self.queued.pop_front().map(|msg| (msg, Instant::now()));
    }

    /// A queue claims frames too. Startup fills it and then the UI sits idle,
    /// so without frames the next message would never get its turn.
    pub fn cadence(&self, motion: &Motion) -> Cadence {
        Cadence::when(
            motion.working || motion.restoring || motion.retry.is_some() || !self.queued.is_empty(),
            Cadence::SPINNER,
        )
    }

    pub fn view(&self, frame: &mut Frame, area: Rect, ctx: &StatusBarContext) {
        if let Some(layout) = ctx.layout
            && let Some(tier) = layout.tier_for_width(area.width)
        {
            self.view_plugin_layout(frame, area, ctx, layout, tier);
            return;
        }
        self.view_default(frame, area, ctx);
    }

    fn view_default(&self, frame: &mut Frame, area: Rect, ctx: &StatusBarContext) {
        let mut left_spans = Vec::new();
        self.push_spinners(&mut left_spans, &ctx.motion);

        left_spans.push(Span::styled(format!(" {}", ctx.mode_label), ctx.mode_style));

        if let Some(name) = ctx.chat_name {
            left_spans.push(Span::styled(
                format!(" [{name}]"),
                theme::current().status_dim,
            ));
        }

        if !ctx.auto_scroll {
            left_spans.push(Span::styled(
                format!(" {AUTO_SCROLL_LABEL}"),
                theme::current().status_dim,
            ));
        }

        push_retry_spans(&mut left_spans, ctx.motion.retry);

        let mut right_spans = Vec::new();

        // A flash answers what the user just did, while the path and the
        // model sit there all day. So they shrink to make room for it, one
        // space away, or a cut path reads like the end of the message.
        let flash_span = self
            .flash
            .as_ref()
            .map(|(msg, _)| Span::styled(format!(" {msg} "), theme::current().status_notice));

        // An error takes the whole bar over. The label saying the agent
        // approves everything has to survive that, so it is built out here
        // and both arms place it.
        let yolo_span = ctx.yolo.then(default_yolo_span);

        match ctx.status {
            Status::Error { message: e, .. } => {
                left_spans.push(Span::styled(format!(" {e}"), theme::current().error));
                right_spans.extend(yolo_span);
            }
            _ => {
                let left_width: usize = left_spans
                    .iter()
                    .chain(flash_span.iter())
                    .map(Span::width)
                    .sum();
                right_spans = self.render_right_segments(ctx, yolo_span, area.width, left_width);
            }
        }

        left_spans.extend(flash_span);
        render_bar_sides(frame, area, left_spans, right_spans);
    }

    fn view_plugin_layout(
        &self,
        frame: &mut Frame,
        area: Rect,
        ctx: &StatusBarContext,
        layout: &StatusBarLayout,
        tier: &StatusBarTier,
    ) {
        let mut left_spans = Vec::new();
        self.push_spinners(&mut left_spans, &ctx.motion);

        let left_chunks = self.build_side_chunks(&tier.left, ctx, false);
        let left_sep = tier.separator.as_deref().unwrap_or(&layout.separator);
        let sep_style = theme::current().status_dim;
        for (idx, chunk) in left_chunks.into_iter().enumerate() {
            if idx == 0 {
                left_spans.push(Span::raw(" "));
            } else {
                let sep = chunk.sep_override.as_deref().unwrap_or(left_sep);
                if !sep.is_empty() {
                    left_spans.push(Span::styled(sep.to_owned(), sep_style));
                }
            }
            let text = match chunk.max_width {
                Some(cap) => {
                    truncate_tail_with(&chunk.text, cap, &layout.truncate_prefix).into_owned()
                }
                None => chunk.text,
            };
            left_spans.push(Span::styled(text, chunk.style));
        }

        push_retry_spans(&mut left_spans, ctx.motion.retry);

        let flash_span = self
            .flash
            .as_ref()
            .map(|(msg, _)| Span::styled(format!(" {msg} "), theme::current().status_notice));

        let yolo_item = find_builtin_item(tier, StatusBarBuiltin::Yolo);
        let restricted_item = find_builtin_item(tier, StatusBarBuiltin::Restricted);

        let mut right_spans = Vec::new();
        match ctx.status {
            Status::Error { message: e, .. } => {
                left_spans.push(Span::styled(format!(" {e}"), theme::current().error));
                if ctx.restricted {
                    right_spans.push(render_safety_badge(
                        StatusBarBuiltin::Restricted,
                        restricted_item,
                        theme::current().status_dim,
                    ));
                    right_spans.push(Span::raw(" "));
                }
                if ctx.yolo {
                    right_spans.push(render_safety_badge(
                        StatusBarBuiltin::Yolo,
                        yolo_item,
                        default_yolo_style(),
                    ));
                    right_spans.push(Span::raw(" "));
                }
            }
            _ => {
                let left_width: usize = left_spans
                    .iter()
                    .chain(flash_span.iter())
                    .map(Span::width)
                    .sum();
                let mut right_chunks = self.build_side_chunks(&tier.right, ctx, true);

                // Safety badges are always visible when active, even if the
                // active tier omitted them.
                if ctx.restricted && restricted_item.is_none() {
                    right_chunks.push(RenderedChunk {
                        text: RESTRICTED_LABEL.trim().to_owned(),
                        style: theme::current().status_dim,
                        flexible: false,
                        max_width: None,
                        min_width: 0,
                        sep_override: None,
                    });
                }
                if ctx.yolo && yolo_item.is_none() {
                    right_chunks.push(RenderedChunk {
                        text: YOLO_LABEL.trim().to_owned(),
                        style: default_yolo_style(),
                        flexible: false,
                        max_width: None,
                        min_width: 0,
                        sep_override: None,
                    });
                }

                right_spans = layout_right_chunks(
                    right_chunks,
                    left_sep,
                    sep_style,
                    &layout.truncate_prefix,
                    area.width,
                    left_width,
                );
            }
        }

        left_spans.extend(flash_span);
        render_bar_sides(frame, area, left_spans, right_spans);
    }

    fn push_spinners(&self, spans: &mut Vec<Span<'_>>, motion: &Motion) {
        if motion.working {
            let ch = spinner_frame(self.started_at.elapsed().as_millis());
            spans.push(Span::styled(format!(" {ch}"), theme::current().spinner));
        }
        if motion.restoring {
            let ch = spinner_frame(self.started_at.elapsed().as_millis());
            spans.push(Span::styled(
                format!(" {ch}"),
                theme::current().status_notice,
            ));
        }
    }

    fn build_side_chunks(
        &self,
        items: &[StatusBarItem],
        ctx: &StatusBarContext,
        allow_flexible: bool,
    ) -> Vec<RenderedChunk> {
        let mut out = Vec::new();
        for item in items {
            match &item.kind {
                StatusBarItemKind::Builtin(StatusBarBuiltin::Plugins) => {
                    if self.hidden.contains(&StatusBarSegment::Plugins) {
                        continue;
                    }
                    for (_, text, style_name) in &ctx.plugin_segments {
                        let style = item
                            .style
                            .as_ref()
                            .map(resolve_span_style)
                            .unwrap_or_else(|| theme::style_by_name(style_name));
                        let formatted = wrap_item_text(item, text);
                        if !formatted.is_empty() {
                            out.push(RenderedChunk {
                                text: formatted,
                                style,
                                flexible: false,
                                max_width: item.max_width.map(usize::from),
                                min_width: item.min_width.map_or(0, usize::from),
                                sep_override: item.sep.clone(),
                            });
                        }
                    }
                }
                StatusBarItemKind::PluginSegment(id) => {
                    if self.hidden.contains(&StatusBarSegment::Plugins) {
                        continue;
                    }
                    for (seg_id, text, style_name) in &ctx.plugin_segments {
                        if seg_id != id {
                            continue;
                        }
                        let style = item
                            .style
                            .as_ref()
                            .map(resolve_span_style)
                            .unwrap_or_else(|| theme::style_by_name(style_name));
                        let formatted = wrap_item_text(item, text);
                        if !formatted.is_empty() {
                            out.push(RenderedChunk {
                                text: formatted,
                                style,
                                flexible: false,
                                max_width: item.max_width.map(usize::from),
                                min_width: item.min_width.map_or(0, usize::from),
                                sep_override: item.sep.clone(),
                            });
                        }
                    }
                }
                StatusBarItemKind::Literal(text) => {
                    let formatted = wrap_item_text(item, text);
                    if !formatted.is_empty() {
                        let style = item
                            .style
                            .as_ref()
                            .map(resolve_span_style)
                            .unwrap_or(theme::current().status_dim);
                        out.push(RenderedChunk {
                            text: formatted,
                            style,
                            flexible: false,
                            max_width: item.max_width.map(usize::from),
                            min_width: item.min_width.map_or(0, usize::from),
                            sep_override: item.sep.clone(),
                        });
                    }
                }
                StatusBarItemKind::Builtin(builtin) => {
                    if let Some(chunk) =
                        self.render_builtin_chunk(*builtin, item, ctx, allow_flexible)
                    {
                        out.push(chunk);
                    }
                }
            }
        }
        out
    }

    fn render_builtin_chunk(
        &self,
        builtin: StatusBarBuiltin,
        item: &StatusBarItem,
        ctx: &StatusBarContext,
        allow_flexible: bool,
    ) -> Option<RenderedChunk> {
        if let Some(seg) = builtin_hide_key(builtin)
            && self.hidden.contains(&seg)
        {
            return None;
        }
        let dim = theme::current().status_dim;
        let fg = Style::new().fg(theme::current().foreground);

        let (raw_text, default_style, is_flexible): (String, Style, bool) = match builtin {
            StatusBarBuiltin::Mode => (
                format_mode_item(&ctx.mode_label, item),
                ctx.mode_style,
                false,
            ),
            StatusBarBuiltin::ChatName => {
                let name = ctx.chat_name?;
                (wrap_item_text(item, name), dim, false)
            }
            StatusBarBuiltin::AutoScroll => {
                if ctx.auto_scroll {
                    return None;
                }
                let text = format_flag_item(item, AUTO_SCROLL_LABEL);
                (text, dim, false)
            }
            StatusBarBuiltin::Cwd => {
                let cwd = format_cwd_item(&self.cwd_branch, item);
                (cwd, dim, allow_flexible)
            }
            StatusBarBuiltin::Model => {
                let model = if item.strip_provider {
                    short_model_id(ctx.model_id)
                } else {
                    Cow::Borrowed(ctx.model_id)
                };
                (wrap_item_text(item, &model), dim, allow_flexible)
            }
            StatusBarBuiltin::Thinking => {
                let label = ctx.thinking_label.as_deref()?;
                let body = match item.format {
                    StatusBarFormat::IconOnly => String::new(),
                    StatusBarFormat::Short => short_thinking_label(label).into_owned(),
                    _ => label.to_owned(),
                };
                (join_icon_and_body(item, &body), dim, false)
            }
            StatusBarBuiltin::Fast => {
                if !ctx.fast {
                    return None;
                }
                (format_flag_item(item, FAST_SHORT_LABEL), dim, false)
            }
            StatusBarBuiltin::Workflow => {
                if !ctx.workflow {
                    return None;
                }
                (format_flag_item(item, WORKFLOW_SHORT_LABEL), dim, false)
            }
            StatusBarBuiltin::Restricted => {
                if !ctx.restricted {
                    return None;
                }
                (format_flag_item(item, RESTRICTED_SHORT_LABEL), dim, false)
            }
            StatusBarBuiltin::Yolo => {
                if !ctx.yolo {
                    return None;
                }
                (
                    format_flag_item(item, YOLO_SHORT_LABEL),
                    default_yolo_style(),
                    false,
                )
            }
            StatusBarBuiltin::Context => {
                let pct = context_percent(ctx.stats.context_size, ctx.stats.context_window);
                let body = match item.format {
                    StatusBarFormat::Percent => format!("{pct}%"),
                    StatusBarFormat::Tokens => format!(
                        "{}/{}",
                        format_tokens(ctx.stats.context_size),
                        format_tokens(ctx.stats.context_window),
                    ),
                    StatusBarFormat::Short => format!(
                        "{}/{} {pct}%",
                        format_tokens(ctx.stats.context_size),
                        format_tokens(ctx.stats.context_window),
                    ),
                    _ => format!(
                        "{}/{} ({pct}%)",
                        format_tokens(ctx.stats.context_size),
                        format_tokens(ctx.stats.context_window),
                    ),
                };
                (wrap_item_text(item, &body), fg, false)
            }
            StatusBarBuiltin::Cost => {
                let cost = ctx.stats.cost?;
                let prec = usize::from(item.precision.unwrap_or(default_cost_precision()));
                let body = format!("${cost:.prec$}");
                (wrap_item_text(item, &body), fg, false)
            }
            StatusBarBuiltin::Subsidy => {
                if self.hidden.contains(&StatusBarSegment::Cost) {
                    return None;
                }
                let _cost = ctx.stats.cost?;
                let list = ctx.stats.list_cost.filter(|&v| v > 0.0)?;
                let source = ctx.stats.subsidy_source.as_deref()?;
                let prec = usize::from(item.precision.unwrap_or(default_cost_precision()));
                let body = match item.format {
                    StatusBarFormat::Short => format!("{SUBSIDY_TILDE}${list:.prec$} {source}"),
                    _ => format!("({SUBSIDY_TILDE}${list:.prec$} {source})"),
                };
                (wrap_item_text(item, &body), fg, false)
            }
            StatusBarBuiltin::GlobalCost => {
                let global = ctx.stats.global_cost.filter(|_| ctx.stats.show_global)?;
                let prec = usize::from(item.precision.unwrap_or(default_cost_precision()));
                let body = format!("{SIGMA}${global:.prec$}");
                (wrap_item_text(item, &body), fg, false)
            }
            StatusBarBuiltin::Plugins => return None,
        };

        if raw_text.is_empty() {
            return None;
        }
        let style = item
            .style
            .as_ref()
            .map(resolve_span_style)
            .unwrap_or(default_style);
        let min_width = item.min_width.map(usize::from).unwrap_or(if is_flexible {
            DEFAULT_FLEX_MIN_WIDTH
        } else {
            0
        });
        Some(RenderedChunk {
            text: raw_text,
            style,
            flexible: is_flexible,
            max_width: item.max_width.map(usize::from),
            min_width,
            sep_override: item.sep.clone(),
        })
    }

    fn render_right_segments<'a>(
        &'a self,
        ctx: &'a StatusBarContext<'a>,
        yolo_span: Option<Span<'static>>,
        area_width: u16,
        left_width: usize,
    ) -> Vec<Span<'a>> {
        let show = |seg| !self.hidden.contains(&seg);
        let dim = theme::current().status_dim;
        let fg = Style::new().fg(theme::current().foreground);

        let mut rest_spans = Vec::new();

        if show(StatusBarSegment::Thinking)
            && let Some(ref label) = ctx.thinking_label
        {
            rest_spans.push(Span::styled(format!(" [{label}]"), dim));
        }
        if show(StatusBarSegment::Fast) && ctx.fast {
            rest_spans.push(Span::styled(FAST_LABEL, dim));
        }
        if show(StatusBarSegment::Workflow) && ctx.workflow {
            rest_spans.push(Span::styled(WORKFLOW_LABEL, dim));
        }
        if ctx.restricted {
            rest_spans.push(Span::styled(RESTRICTED_LABEL, dim));
        }
        if show(StatusBarSegment::Plugins) {
            for (_, text, style) in &ctx.plugin_segments {
                rest_spans.push(Span::styled(
                    format!(" [{text}]"),
                    theme::style_by_name(style),
                ));
            }
        }
        rest_spans.extend(yolo_span);

        let mut metrics = String::new();
        if show(StatusBarSegment::Context) {
            let pct = context_percent(ctx.stats.context_size, ctx.stats.context_window);
            metrics.push_str(&format!(
                "  {}/{} ({}%)",
                format_tokens(ctx.stats.context_size),
                format_tokens(ctx.stats.context_window),
                pct,
            ));
        }
        if show(StatusBarSegment::Cost)
            && let Some(cost) = ctx.stats.cost
        {
            metrics.push_str(&format!(" ${cost:.3}"));
            if show(StatusBarSegment::Subsidy)
                && let (Some(list), Some(source)) = (ctx.stats.list_cost, &ctx.stats.subsidy_source)
                && list > 0.0
            {
                metrics.push_str(&format!(" ({SUBSIDY_TILDE}${list:.3} {source})"));
            }
        }
        if !metrics.is_empty() {
            metrics.push(' ');
            rest_spans.push(Span::styled(metrics, fg));
        }

        if show(StatusBarSegment::GlobalCost)
            && let Some(global) = ctx.stats.global_cost.filter(|_| ctx.stats.show_global)
        {
            let prefix = if rest_spans.last().is_some_and(|s| s.content.ends_with(' ')) {
                " "
            } else {
                "  "
            };
            rest_spans.push(Span::styled(format!("{prefix}{SIGMA}${global:.3} "), fg));
        }

        let show_cwd = show(StatusBarSegment::Cwd);
        let show_model = show(StatusBarSegment::Model);
        let has_cwd_model_sep = show_cwd && show_model;
        let has_trailing_space = (show_cwd || show_model || !rest_spans.is_empty())
            && !rest_spans.last().is_some_and(|s| s.content.ends_with(' '));

        let reserved = left_width
            + rest_spans.iter().map(Span::width).sum::<usize>()
            + if has_cwd_model_sep {
                CWD_MODEL_SEPARATOR.width()
            } else {
                0
            }
            + usize::from(has_trailing_space);
        let available = (area_width as usize).saturating_sub(reserved);

        let mut spans = Vec::new();
        match (show_cwd, show_model) {
            (true, true) => {
                let model = truncate_tail(ctx.model_id, available / 2);
                let cwd = truncate_tail(&self.cwd_branch, available.saturating_sub(model.width()));
                spans.push(Span::styled(cwd, dim));
                spans.push(Span::raw(CWD_MODEL_SEPARATOR));
                spans.push(Span::styled(model, dim));
            }
            (true, false) => {
                let cwd = truncate_tail(&self.cwd_branch, available);
                spans.push(Span::styled(cwd, dim));
            }
            (false, true) => {
                let model = truncate_tail(ctx.model_id, available);
                spans.push(Span::styled(model, dim));
            }
            (false, false) => {}
        }
        spans.append(&mut rest_spans);
        if has_trailing_space {
            spans.push(Span::raw(" "));
        }
        spans
    }
}

fn default_yolo_style() -> Style {
    theme::dim_style(theme::current().error, YOLO_DIM_FACTOR)
}

fn default_yolo_span() -> Span<'static> {
    Span::styled(YOLO_LABEL, default_yolo_style())
}

fn push_retry_spans(left_spans: &mut Vec<Span<'_>>, retry: Option<&RetryInfo>) {
    let Some(retry) = retry else {
        return;
    };
    left_spans.push(Span::styled(
        format!(" {}", retry.message),
        theme::current().status_retry_error,
    ));
    // A fresh API key, or a smaller ask, waits for nothing. With no countdown
    // to run, a frozen "in 0s" would only look stuck, so the banner just stands
    // until the next attempt says something.
    let secs = retry
        .deadline
        .saturating_duration_since(Instant::now())
        .as_secs();
    let countdown = if secs > 0 {
        format!(" in {secs}s")
    } else {
        String::new()
    };
    left_spans.push(Span::styled(
        format!(" \u{00b7} retrying{countdown} (#{})", retry.attempt),
        theme::current().status_retry_info,
    ));
}

fn render_bar_sides(
    frame: &mut Frame,
    area: Rect,
    left_spans: Vec<Span<'_>>,
    right_spans: Vec<Span<'_>>,
) {
    let [left_area, right_area] = Layout::horizontal([
        Constraint::Min(0),
        Constraint::Length(right_spans.iter().map(|s| s.width() as u16).sum()),
    ])
    .areas(area);

    frame.render_widget(Paragraph::new(Line::from(left_spans)), left_area);
    frame.render_widget(
        Paragraph::new(Line::from(right_spans)).right_aligned(),
        right_area,
    );
}

fn context_percent(context_size: u32, context_window: u32) -> u32 {
    if context_window > 0 {
        (context_size as f64 / context_window as f64 * 100.0) as u32
    } else {
        0
    }
}

fn builtin_hide_key(builtin: StatusBarBuiltin) -> Option<StatusBarSegment> {
    match builtin {
        StatusBarBuiltin::Cwd => Some(StatusBarSegment::Cwd),
        StatusBarBuiltin::Model => Some(StatusBarSegment::Model),
        StatusBarBuiltin::Thinking => Some(StatusBarSegment::Thinking),
        StatusBarBuiltin::Fast => Some(StatusBarSegment::Fast),
        StatusBarBuiltin::Workflow => Some(StatusBarSegment::Workflow),
        StatusBarBuiltin::Plugins => Some(StatusBarSegment::Plugins),
        StatusBarBuiltin::Context => Some(StatusBarSegment::Context),
        StatusBarBuiltin::Cost => Some(StatusBarSegment::Cost),
        StatusBarBuiltin::Subsidy => Some(StatusBarSegment::Subsidy),
        StatusBarBuiltin::GlobalCost => Some(StatusBarSegment::GlobalCost),
        StatusBarBuiltin::Mode
        | StatusBarBuiltin::ChatName
        | StatusBarBuiltin::AutoScroll
        | StatusBarBuiltin::Restricted
        | StatusBarBuiltin::Yolo => None,
    }
}

fn find_builtin_item(tier: &StatusBarTier, builtin: StatusBarBuiltin) -> Option<&StatusBarItem> {
    tier.left
        .iter()
        .chain(tier.right.iter())
        .find(|item| item.kind == StatusBarItemKind::Builtin(builtin))
}

fn render_safety_badge(
    builtin: StatusBarBuiltin,
    item: Option<&StatusBarItem>,
    fallback_style: Style,
) -> Span<'static> {
    let fallback_label = match builtin {
        StatusBarBuiltin::Yolo => YOLO_LABEL.trim(),
        StatusBarBuiltin::Restricted => RESTRICTED_LABEL.trim(),
        _ => "",
    };
    let Some(item) = item else {
        return Span::styled(fallback_label.to_owned(), fallback_style);
    };
    let short = match builtin {
        StatusBarBuiltin::Yolo => YOLO_SHORT_LABEL,
        StatusBarBuiltin::Restricted => RESTRICTED_SHORT_LABEL,
        _ => fallback_label,
    };
    let text = format_flag_item(item, short);
    let style = item
        .style
        .as_ref()
        .map(resolve_span_style)
        .unwrap_or(fallback_style);
    Span::styled(text, style)
}

fn chunk_sep<'a>(idx: usize, chunk: &'a RenderedChunk, default_sep: &'a str) -> &'a str {
    if idx == 0 {
        ""
    } else {
        chunk.sep_override.as_deref().unwrap_or(default_sep)
    }
}

fn layout_right_chunks(
    chunks: Vec<RenderedChunk>,
    default_sep: &str,
    sep_style: Style,
    truncate_prefix: &str,
    area_width: u16,
    left_width: usize,
) -> Vec<Span<'static>> {
    if chunks.is_empty() {
        return Vec::new();
    }

    let mut fixed_width = 1usize; // trailing space
    let mut flex_indices = Vec::new();
    for (idx, chunk) in chunks.iter().enumerate() {
        fixed_width += chunk_sep(idx, chunk, default_sep).width();
        if chunk.flexible {
            flex_indices.push(idx);
        } else {
            let natural = chunk.text.width();
            fixed_width += chunk.max_width.map_or(natural, |cap| natural.min(cap));
        }
    }

    let available_for_flex = (area_width as usize).saturating_sub(left_width + fixed_width);
    let mut flex_budgets: Vec<(usize, Option<usize>)> = Vec::with_capacity(flex_indices.len());
    if !flex_indices.is_empty() {
        let mut remaining = available_for_flex;
        let mut count_left = flex_indices.len();
        // Give later flexible items (e.g. model) priority over earlier ones
        // (e.g. cwd) when space is scarce, matching the default bar.
        for &idx in flex_indices.iter().rev() {
            let chunk = &chunks[idx];
            let natural = chunk.text.width();
            let capped = chunk.max_width.map_or(natural, |cap| natural.min(cap));
            let fair_share = remaining / count_left.max(1);
            let desired = fair_share.max(chunk.min_width).min(capped);
            let budget = if remaining >= chunk.min_width && desired > 0 {
                let grant = desired.min(remaining);
                remaining = remaining.saturating_sub(grant);
                Some(grant)
            } else {
                None
            };
            flex_budgets.push((idx, budget));
            count_left -= 1;
        }
        // Any leftover room from items shorter than their fair share flows to
        // earlier flexible items (e.g. cwd gets the slack when model is short).
        if remaining > 0 {
            for (idx, budget_opt) in flex_budgets.iter_mut().rev() {
                if remaining == 0 {
                    break;
                }
                let chunk = &chunks[*idx];
                let natural = chunk.text.width();
                let capped = chunk.max_width.map_or(natural, |cap| natural.min(cap));
                if let Some(budget) = budget_opt {
                    let extra = capped.saturating_sub(*budget).min(remaining);
                    *budget += extra;
                    remaining -= extra;
                } else if remaining >= chunk.min_width {
                    let grant = capped.min(remaining);
                    *budget_opt = Some(grant);
                    remaining -= grant;
                }
            }
        }
    }

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut emitted = 0usize;
    for (idx, chunk) in chunks.into_iter().enumerate() {
        let text = if chunk.flexible {
            let budget = flex_budgets
                .iter()
                .find(|(i, _)| *i == idx)
                .and_then(|(_, b)| *b);
            let Some(budget) = budget else {
                continue;
            };
            truncate_tail_with(&chunk.text, budget, truncate_prefix).into_owned()
        } else if let Some(cap) = chunk.max_width {
            truncate_tail_with(&chunk.text, cap, truncate_prefix).into_owned()
        } else {
            chunk.text
        };
        if text.is_empty() {
            continue;
        }
        if emitted > 0 {
            let sep = chunk.sep_override.as_deref().unwrap_or(default_sep);
            if !sep.is_empty() {
                spans.push(Span::styled(sep.to_owned(), sep_style));
            }
        }
        spans.push(Span::styled(text, chunk.style));
        emitted += 1;
    }

    if !spans.is_empty() {
        spans.push(Span::raw(" "));
    }
    spans
}

fn format_mode_item(mode_label: &str, item: &StatusBarItem) -> String {
    let (mode_icon, short_name) = match mode_label {
        MODE_BUILD_TEXT => (item.mode_icons.build.as_deref(), MODE_BUILD_SHORT),
        MODE_PLAN_TEXT => (item.mode_icons.plan.as_deref(), MODE_PLAN_SHORT),
        MODE_BASH_TEXT => (item.mode_icons.bash.as_deref(), MODE_BASH_SHORT),
        other => (None, other),
    };
    let icon = mode_icon.or(item.icon.as_deref());
    let body = match item.format {
        StatusBarFormat::IconOnly => {
            if icon.is_some() {
                ""
            } else {
                short_name
            }
        }
        StatusBarFormat::Short => short_name,
        _ => {
            if icon.is_some() {
                short_name
            } else {
                mode_label
            }
        }
    };
    join_with_affixes(item.prefix.as_deref(), icon, body, item.suffix.as_deref())
}

fn format_cwd_item(cwd_branch: &str, item: &StatusBarItem) -> String {
    let (path, branch) = match cwd_branch.rsplit_once(':') {
        Some((p, b)) => (p, Some(b)),
        None => (cwd_branch, None),
    };
    let dir = match item.format {
        StatusBarFormat::Short => path.rsplit('/').find(|s| !s.is_empty()).unwrap_or(path),
        _ => path,
    };
    let body = match (branch, item.icon.as_deref()) {
        (Some(b), Some(icon)) => format!("{dir} {icon} {b}"),
        (Some(b), None) => format!("{dir}:{b}"),
        (None, _) => dir.to_owned(),
    };
    join_with_affixes(item.prefix.as_deref(), None, &body, item.suffix.as_deref())
}

fn format_flag_item(item: &StatusBarItem, fallback_word: &str) -> String {
    let body = match item.format {
        StatusBarFormat::IconOnly => {
            if item.icon.is_some() {
                ""
            } else {
                fallback_word
            }
        }
        _ => {
            if item.icon.is_some() {
                ""
            } else {
                fallback_word
            }
        }
    };
    // Explicit `format = "full"` or `"short"` shows the word alongside the icon.
    let body = match item.format {
        StatusBarFormat::Short => fallback_word,
        _ => body,
    };
    join_icon_and_body(item, body)
}

fn wrap_item_text(item: &StatusBarItem, body: &str) -> String {
    join_with_affixes(
        item.prefix.as_deref(),
        item.icon.as_deref(),
        body,
        item.suffix.as_deref(),
    )
}

fn join_icon_and_body(item: &StatusBarItem, body: &str) -> String {
    join_with_affixes(
        item.prefix.as_deref(),
        item.icon.as_deref(),
        body,
        item.suffix.as_deref(),
    )
}

fn join_with_affixes(
    prefix: Option<&str>,
    icon: Option<&str>,
    body: &str,
    suffix: Option<&str>,
) -> String {
    let mut out = String::new();
    if let Some(p) = prefix {
        out.push_str(p);
    }
    match (icon, body.is_empty()) {
        (Some(i), true) => out.push_str(i),
        (Some(i), false) => {
            out.push_str(i);
            if !i.ends_with(' ') && !body.starts_with(' ') {
                out.push(' ');
            }
            out.push_str(body);
        }
        (None, _) => out.push_str(body),
    }
    if let Some(s) = suffix {
        out.push_str(s);
    }
    out
}

fn short_thinking_label(label: &str) -> Cow<'_, str> {
    if label == THINKING_ADAPTIVE_LABEL {
        return Cow::Borrowed("");
    }
    if let Some(tokens) = label.strip_suffix(THINKING_TOKENS_SUFFIX) {
        return Cow::Borrowed(tokens);
    }
    Cow::Borrowed(label)
}

fn short_model_id(model_id: &str) -> Cow<'_, str> {
    if let Some((from, to)) = model_id.split_once(PICKING_ARROW) {
        return Cow::Owned(format!(
            "{}{PICKING_ARROW}{}",
            strip_provider_prefix(from),
            strip_provider_prefix(to)
        ));
    }
    Cow::Borrowed(strip_provider_prefix(model_id))
}

fn strip_provider_prefix(model_id: &str) -> &str {
    model_id.rsplit_once('/').map_or(model_id, |(_, tail)| tail)
}

fn truncate_tail(s: &str, max_width: usize) -> Cow<'_, str> {
    truncate_tail_with(s, max_width, TRUNCATE_PREFIX)
}

fn truncate_tail_with<'a>(s: &'a str, max_width: usize, prefix: &str) -> Cow<'a, str> {
    if s.width() <= max_width {
        return Cow::Borrowed(s);
    }
    let budget = max_width.saturating_sub(prefix.width());
    let mut used = 0;
    let mut start = s.len();
    for (i, c) in s.char_indices().rev() {
        let w = c.width().unwrap_or(0);
        if used + w > budget {
            break;
        }
        used += w;
        start = i;
    }
    Cow::Owned(format!("{prefix}{}", &s[start..]))
}

fn collapse_home(path: &str) -> String {
    let Some(home) = maki_storage::paths::home() else {
        return path.to_string();
    };
    collapse_home_with(path, &home.to_string_lossy())
}

fn collapse_home_with(path: &str, home: &str) -> String {
    path.strip_prefix(home)
        .map(|rest| format!("~{rest}"))
        .unwrap_or_else(|| path.to_string())
}

fn cwd_branch_label() -> String {
    let cwd = env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".into());
    let label = collapse_home(&cwd);
    match detect_branch(&cwd) {
        Some(branch) => format!("{label}:{branch}"),
        None => label,
    }
}

fn detect_branch(cwd: &str) -> Option<String> {
    let head = std::fs::read_to_string(find_git_dir(Path::new(cwd))?.join("HEAD")).ok()?;
    let head = head.trim();
    head.strip_prefix("ref: refs/heads/")
        .map(str::to_string)
        .or_else(|| Some(head.get(..7)?.to_string()))
}

fn find_git_dir(cwd: &Path) -> Option<std::path::PathBuf> {
    let mut dir = cwd;
    loop {
        let git = dir.join(".git");
        if git.is_dir() {
            return Some(git);
        }
        if let Ok(contents) = std::fs::read_to_string(&git) {
            let path = contents.trim().strip_prefix("gitdir: ")?.trim_start();
            let path = Path::new(path);
            return Some(if path.is_absolute() {
                path.to_path_buf()
            } else {
                dir.join(path)
            });
        }
        dir = dir.parent()?;
    }
}

/// Access events are left out. Reading `HEAD` is one, so a watcher that
/// took them would wake the poll that reads it, and that read would wake
/// it again, every tick for as long as the app runs.
fn watch_branch() -> Option<(Receiver<()>, RecommendedWatcher)> {
    let cwd = env::current_dir().ok()?;
    let git_dir = find_git_dir(&cwd)?;
    let (tx, rx) = sync_channel(1);
    let on_event = move |res: Result<Event, _>| {
        if res.is_ok_and(|e| e.paths.iter().any(|p| p.ends_with("HEAD"))) {
            let _ = tx.try_send(());
        }
    };
    let config = Config::default().with_event_kinds(EventKindMask::CORE);
    let unavailable = |e: &Error| {
        warn!(error = %e, git_dir = %git_dir.display(), "git branch watcher unavailable");
    };
    let mut watcher = RecommendedWatcher::new(on_event, config)
        .inspect_err(unavailable)
        .ok()?;
    watcher
        .watch(&git_dir, RecursiveMode::NonRecursive)
        .inspect_err(unavailable)
        .ok()?;
    Some((rx, watcher))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::repaint::expect::QUIET;
    use maki_lua::ModeIcons;
    use tempfile::TempDir;
    use test_case::test_case;

    const FLASH_TTL: Duration = Duration::from_secs(3600);
    const FLASH_MSG: &str = "Copied";
    const EXPECT_FLASH: &str = "a queued message has to reach the bar";
    const EXPECT_EVERY_MESSAGE: &str = "every flashed message has to be shown, in order";
    const EXPECT_DRAINS: &str = "the bar has to end up empty";
    const EXPECT_IDLE: &str = "nothing waiting means no frames to claim";
    const EXPECT_TICKING: &str = "a waiting message has to claim the frames that advance it";
    const EXPECT_NEWEST: &str = "a flash answers the user's last action, not an earlier one";
    const STALE_BRANCH: &str = "/nowhere:gone";
    const LONG_CWD: &str = "~/projects/a/rather/deep/folder/for/this/repository:feature/branch";
    const LONG_FLASH: &str =
        "a plugin wrote part of this shell line: retype it yourself in a fresh input";
    const SHORT_CWD: &str = "~/repo:main";
    const LONG_MODEL: &str =
        "a-very-long-model-identifier-that-would-otherwise-be-truncated-in-half";
    const THINKING_LABEL: &str = "high";
    const THINKING_BADGE: &str = "[high]";
    const PLUGIN_ID: &str = "jobs";
    const PLUGIN_TEXT: &str = "p1";
    const PLUGIN_BADGE: &str = "[p1]";
    const SUBSIDY_COST: f64 = 0.5;
    const SUBSIDY_SOURCE: &str = "Max";
    const CONTEXT_TEXT: &str = "12.0k/200.0k (6%)";
    const WIDE_BAR_WIDTH: u16 = 160;
    const BAR_WIDTH: u16 = 120;
    const MEDIUM_BAR_WIDTH: u16 = 90;
    const COMPACT_BAR_WIDTH: u16 = 60;
    const MINIMAL_BAR_WIDTH: u16 = 40;
    const PREFIXED_MODEL_ID: &str = "cliproxy/claude-opus-5";
    const SHORT_MODEL_NAME: &str = "claude-opus-5";
    const MODEL_ID: &str = "test-model";
    const CONTEXT_SIZE: u32 = 12_000;
    const CHAT_COST: f64 = 0.25;
    const CHAT_COST_TEXT: &str = "$0.250";
    const SESSION_COST: f64 = 1.5;
    const SESSION_COST_TEXT: &str = "\u{03a3}$1.500";
    const RETRY_MESSAGE: &str = "rate limited";
    const RETRY_ATTEMPT: u32 = 2;
    const COUNTDOWN: &str = "retrying in";
    const STILL: Motion = Motion {
        working: false,
        restoring: false,
        retry: None,
    };
    /// Long enough that the countdown cannot lapse mid-render.
    const RETRY_DELAY: Duration = Duration::from_secs(600);

    const TEST_BUILD_ICON: &str = "\u{eb6d}";
    const TEST_PLAN_ICON: &str = "\u{eab3}";
    const TEST_BASH_ICON: &str = "\u{ea85}";
    const TEST_BRANCH_ICON: &str = "\u{ea68}";
    const TEST_PAUSED_ICON: &str = "\u{ead1}";
    const TEST_RESTRICTED_ICON: &str = "\u{ea75}";
    const TEST_YOLO_ICON: &str = "\u{ea6c}";

    fn render(global_cost: Option<f64>, show_global: bool, yolo: bool) -> String {
        render_status(&Status::Idle, global_cost, show_global, yolo)
    }

    fn render_status(
        status: &Status,
        global_cost: Option<f64>,
        show_global: bool,
        yolo: bool,
    ) -> String {
        draw(&context(status, global_cost, show_global, yolo))
    }

    fn draw(ctx: &StatusBarContext<'_>) -> String {
        draw_bar(&StatusBar::new(FLASH_TTL), ctx)
    }

    fn draw_bar(bar: &StatusBar, ctx: &StatusBarContext<'_>) -> String {
        draw_bar_width(bar, ctx, BAR_WIDTH)
    }

    fn draw_bar_width(bar: &StatusBar, ctx: &StatusBarContext<'_>, width: u16) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 1)).unwrap();
        terminal.draw(|f| bar.view(f, f.area(), ctx)).unwrap();
        crate::components::buffer_text(terminal.backend().buffer())
    }

    fn context<'a>(
        status: &'a Status,
        global_cost: Option<f64>,
        show_global: bool,
        yolo: bool,
    ) -> StatusBarContext<'a> {
        StatusBarContext {
            status,
            motion: STILL,
            mode_label: "build".into(),
            mode_style: Style::new(),
            model_id: MODEL_ID,
            stats: UsageStats {
                global_cost,
                context_size: CONTEXT_SIZE,
                cost: Some(CHAT_COST),
                list_cost: None,
                subsidy_source: None,
                context_window: crate::components::TEST_CONTEXT_WINDOW,
                show_global,
            },
            auto_scroll: true,
            chat_name: None,
            thinking_label: None,
            fast: false,
            workflow: false,
            restricted: false,
            yolo,
            plugin_segments: Vec::new(),
            layout: None,
        }
    }

    fn full_context<'a>(status: &'a Status) -> StatusBarContext<'a> {
        let mut ctx = context(status, Some(SESSION_COST), true, true);
        ctx.thinking_label = Some(THINKING_LABEL.into());
        ctx.fast = true;
        ctx.workflow = true;
        ctx.restricted = true;
        ctx.plugin_segments = vec![(PLUGIN_ID.into(), PLUGIN_TEXT.into(), "status_dim".into())];
        ctx.stats.list_cost = Some(SUBSIDY_COST);
        ctx.stats.subsidy_source = Some(Arc::from(SUBSIDY_SOURCE));
        ctx
    }

    fn builtin_item(builtin: StatusBarBuiltin) -> StatusBarItem {
        StatusBarItem {
            kind: StatusBarItemKind::Builtin(builtin),
            icon: None,
            mode_icons: ModeIcons::default(),
            style: None,
            format: StatusBarFormat::Default,
            max_width: None,
            min_width: None,
            prefix: None,
            suffix: None,
            sep: None,
            precision: None,
            strip_provider: false,
        }
    }

    /// A restricted folder says so for the whole session: the startup card is
    /// long gone by the time the user wonders why their project config did
    /// nothing.
    #[test_case(true  => true  ; "restricted")]
    #[test_case(false => false ; "trusted")]
    fn restricted_badge_tracks_trust(restricted: bool) -> bool {
        let mut ctx = context(&Status::Idle, None, false, false);
        ctx.restricted = restricted;
        draw(&ctx).contains(RESTRICTED_LABEL.trim())
    }

    #[test_case(Some(SESSION_COST), true  => true  ; "subagent_open")]
    #[test_case(Some(SESSION_COST), false => false ; "main_chat_only")]
    #[test_case(None,               true  => false ; "no_cost_recorded")]
    fn global_cost_shown_only_with_subagents(global_cost: Option<f64>, show_global: bool) -> bool {
        render(global_cost, show_global, false).contains(SIGMA)
    }

    #[test_case(Status::Idle,                                                     true  => true  ; "yolo_idle")]
    #[test_case(Status::Idle,                                                     false => false ; "normal_idle")]
    #[test_case(Status::Error { message: "boom".into(), since: Instant::now() }, true  => true  ; "yolo_survives_error")]
    #[test_case(Status::Error { message: "boom".into(), since: Instant::now() }, false => false ; "normal_error")]
    fn yolo_badge_visibility(status: Status, yolo: bool) -> bool {
        render_status(&status, None, false, yolo).contains(YOLO_LABEL.trim())
    }

    /// Yolo must remain visible even when an error takes over the bar.
    #[test]
    fn an_error_does_not_hide_yolo() {
        let status = Status::Error {
            message: "boom".into(),
            since: Instant::now(),
        };
        let text = render_status(&status, None, false, true);
        assert!(text.contains("boom"), "{text}");
        assert!(text.contains(YOLO_LABEL.trim()), "{text}");
    }

    #[test]
    fn plugin_segments_render_with_their_style() {
        let mut ctx = context(&Status::Idle, None, false, false);
        ctx.plugin_segments = vec![("jobs".into(), "2 running".into(), "error".into())];

        let text = draw(&ctx);
        assert!(text.contains("[2 running]"), "{text}");
    }

    /// A flash takes priority over the static path/model on the right.
    #[test]
    fn flash_survives_a_long_cwd() {
        let mut bar = StatusBar::new(FLASH_TTL);
        bar.cwd_branch = LONG_CWD.into();
        bar.flash(LONG_FLASH.into());
        let ctx = context(&Status::Idle, None, false, false);

        assert!(draw_bar(&bar, &ctx).contains(LONG_FLASH));
    }

    #[test_case("hello", 10, "hello" ; "fits")]
    #[test_case("hello", 5, "hello" ; "exact")]
    #[test_case("hello world", 7, "..world" ; "truncated")]
    #[test_case("hello", 2, ".." ; "min_width")]
    #[test_case("a/日本語/file", 9, "..語/file" ; "wide_chars")]
    fn truncate_tail_cases(input: &str, max_width: usize, expected: &str) {
        assert_eq!(truncate_tail(input, max_width), expected);
    }

    #[test_case("/home/alice/proj", "/home/alice", "~/proj" ; "under_home")]
    #[test_case("/home/alice", "/home/alice", "~" ; "exact_home")]
    #[test_case("/tmp/other", "/home/alice", "/tmp/other" ; "outside_home")]
    fn collapse_home_cases(path: &str, home: &str, expected: &str) {
        assert_eq!(collapse_home_with(path, home), expected);
    }

    fn git_repo(head: Option<&str>) -> TempDir {
        let dir = TempDir::new().unwrap();
        if let Some(content) = head {
            let git = dir.path().join(".git");
            fs::create_dir(&git).unwrap();
            fs::write(git.join("HEAD"), content).unwrap();
        }
        dir
    }

    #[test]
    fn detect_branch_from_worktree() {
        let dir = TempDir::new().unwrap();
        let gitdir = dir.path().join("actual_git");
        fs::create_dir(&gitdir).unwrap();
        fs::write(gitdir.join("HEAD"), "ref: refs/heads/wt-branch\n").unwrap();
        let wt = dir.path().join("wt");
        fs::create_dir(&wt).unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        assert_eq!(
            detect_branch(&wt.to_string_lossy()),
            Some("wt-branch".into())
        );
    }

    #[test_case(Some("ref: refs/heads/main\n"), Some("main") ; "branch")]
    #[test_case(Some("abcdef1234567890\n"), Some("abcdef1") ; "detached_head")]
    #[test_case(None, None ; "no_git_dir")]
    fn detect_branch_cases(head: Option<&str>, expected: Option<&str>) {
        let dir = git_repo(head);
        let path = dir.path().to_string_lossy();
        assert_eq!(detect_branch(&path), expected.map(String::from));
    }

    #[test]
    fn detect_branch_from_subdirectory() {
        let dir = git_repo(Some("ref: refs/heads/feat/sub\n"));
        let sub = dir.path().join("a/b/c");
        fs::create_dir_all(&sub).unwrap();
        assert_eq!(
            detect_branch(&sub.to_string_lossy()),
            Some("feat/sub".into())
        );
    }

    #[test_case(false, Duration::ZERO => Dirty::NO  ; "idle")]
    #[test_case(true,  FLASH_TTL      => Dirty::NO  ; "still_showing")]
    #[test_case(true,  Duration::ZERO => Dirty::YES ; "expired")]
    fn clear_expired_hint_owes_the_frame_only_once(flashing: bool, ttl: Duration) -> Dirty {
        let mut bar = StatusBar::new(ttl);
        if flashing {
            bar.flash(FLASH_MSG.into());
        }

        let first = bar.clear_expired_hint();
        assert_eq!(bar.clear_expired_hint(), Dirty::NO, "{QUIET}");
        first
    }

    #[test]
    fn flashing_replaces_what_is_showing() {
        let mut bar = StatusBar::new(FLASH_TTL);

        bar.flash("enabled".into());
        bar.flash("disabled".into());

        assert_eq!(bar.flash_text(), Some("disabled"), "{EXPECT_NEWEST}");
        assert_eq!(bar.cadence(&STILL), Cadence::IDLE, "{EXPECT_IDLE}");
    }

    #[test]
    fn every_queued_message_gets_its_turn() {
        let mut bar = StatusBar::new(Duration::ZERO);
        let msgs = ["first", "second", "third"];

        for msg in msgs {
            bar.queue_flash((*msg).into());
        }

        let mut seen = Vec::new();
        for _ in 0..msgs.len() {
            seen.push(bar.flash_text().expect(EXPECT_FLASH).to_owned());
            let _ = bar.clear_expired_hint();
        }

        assert_eq!(seen, msgs, "{EXPECT_EVERY_MESSAGE}");
        assert_eq!(bar.flash_text(), None, "{EXPECT_DRAINS}");
    }

    #[test]
    fn a_queue_claims_frames() {
        let mut bar = StatusBar::new(FLASH_TTL);
        bar.queue_flash(FLASH_MSG.into());
        assert_eq!(bar.cadence(&STILL), Cadence::IDLE, "{EXPECT_IDLE}");

        bar.queue_flash(FLASH_MSG.into());

        assert_eq!(bar.cadence(&STILL), Cadence::SPINNER, "{EXPECT_TICKING}");
    }

    #[test]
    fn clearing_hands_the_line_to_what_is_waiting() {
        let mut bar = StatusBar::new(FLASH_TTL);
        bar.queue_flash("first".into());
        bar.queue_flash("second".into());

        bar.clear_flash();
        assert_eq!(bar.flash_text(), Some("second"), "{EXPECT_EVERY_MESSAGE}");

        bar.clear_flash();
        assert_eq!(bar.flash_text(), None, "{EXPECT_DRAINS}");
        assert_eq!(bar.cadence(&STILL), Cadence::IDLE, "{EXPECT_IDLE}");
    }

    #[test_case(false => Dirty::NO  ; "unchanged_branch")]
    #[test_case(true  => Dirty::YES ; "switched_branch")]
    fn poll_branch_update_reports_only_real_changes(stale: bool) -> Dirty {
        let label = cwd_branch_label();
        let (tx, rx) = sync_channel(1);
        let mut bar = StatusBar::new(FLASH_TTL);
        bar.cwd_branch = if stale {
            STALE_BRANCH.into()
        } else {
            label.clone()
        };
        bar.branch_update_rx = Some(rx);
        tx.send(()).unwrap();

        let first = bar.poll_branch_update();
        assert_eq!(bar.poll_branch_update(), Dirty::NO, "{QUIET}");
        assert_eq!(bar.cwd_branch, label);
        first
    }

    #[test_case(RETRY_DELAY    => true  ; "waiting_for_backoff")]
    #[test_case(Duration::ZERO => false ; "immediate_retry")]
    fn the_retry_banner_counts_down_only_when_there_is_a_wait(delay: Duration) -> bool {
        let retry = RetryInfo {
            attempt: RETRY_ATTEMPT,
            message: RETRY_MESSAGE.into(),
            deadline: Instant::now() + delay,
        };
        let mut ctx = context(&Status::Streaming, None, false, false);
        ctx.motion.retry = Some(&retry);

        let text = draw(&ctx);
        assert!(text.contains(RETRY_MESSAGE), "{text}");
        assert!(
            text.contains(&format!("(#{RETRY_ATTEMPT})")),
            "the attempt number survives either way: {text}"
        );
        text.contains(COUNTDOWN)
    }

    #[test_case(false, false ; "still")]
    #[test_case(true,  false ; "working")]
    #[test_case(false, true  ; "restoring")]
    fn a_spinner_is_drawn_exactly_while_the_bar_claims_frames(working: bool, restoring: bool) {
        let bar = StatusBar::new(FLASH_TTL);
        let still = context(&Status::Idle, None, false, false);
        let mut ctx = context(&Status::Idle, None, false, false);
        ctx.motion = Motion {
            working,
            restoring,
            retry: None,
        };
        let drawn = draw_bar(&bar, &ctx) != draw_bar(&bar, &still);
        let ticking = bar.cadence(&ctx.motion) == Cadence::SPINNER;
        let moving = working || restoring;
        assert_eq!((drawn, ticking), (moving, moving));
    }

    #[test]
    fn clear_flash_removes_flash() {
        let mut bar = StatusBar::new(Duration::from_secs(999));
        bar.flash("Copied".into());
        bar.clear_flash();
        assert!(bar.flash.is_none());
    }

    #[test_case(
        &[],
        &[SHORT_CWD, MODEL_ID, THINKING_BADGE, FAST_LABEL, WORKFLOW_LABEL, RESTRICTED_LABEL, PLUGIN_BADGE, YOLO_LABEL, CONTEXT_TEXT, CHAT_COST_TEXT, SUBSIDY_SOURCE, SESSION_COST_TEXT],
        &[]
        ; "default_shows_every_segment"
    )]
    #[test_case(
        &[StatusBarSegment::Subsidy, StatusBarSegment::GlobalCost],
        &[SHORT_CWD, MODEL_ID, RESTRICTED_LABEL, YOLO_LABEL, CONTEXT_TEXT, CHAT_COST_TEXT],
        &[SUBSIDY_SOURCE, SESSION_COST_TEXT]
        ; "hides_subsidy_and_global_cost"
    )]
    #[test_case(
        &[StatusBarSegment::Cwd, StatusBarSegment::Thinking, StatusBarSegment::Fast, StatusBarSegment::Workflow, StatusBarSegment::Plugins],
        &[MODEL_ID, RESTRICTED_LABEL, YOLO_LABEL, CONTEXT_TEXT, CHAT_COST_TEXT],
        &[SHORT_CWD, THINKING_BADGE, FAST_LABEL, WORKFLOW_LABEL, PLUGIN_BADGE]
        ; "hides_cwd_and_optional_badges_while_keeping_safety_badges"
    )]
    #[test_case(
        &[StatusBarSegment::Context, StatusBarSegment::Cost],
        &[SHORT_CWD, MODEL_ID, RESTRICTED_LABEL, YOLO_LABEL, SESSION_COST_TEXT],
        &[CONTEXT_TEXT, CHAT_COST_TEXT, SUBSIDY_SOURCE]
        ; "hiding_cost_also_hides_subsidy"
    )]
    #[test_case(
        StatusBarSegment::ALL,
        &[RESTRICTED_LABEL, YOLO_LABEL],
        &[SHORT_CWD, MODEL_ID, CONTEXT_TEXT, CHAT_COST_TEXT, SUBSIDY_SOURCE, SESSION_COST_TEXT]
        ; "hiding_all_segments_keeps_safety_badges"
    )]
    fn status_bar_hide_filters_segments(
        hidden: &[StatusBarSegment],
        present: &[&str],
        absent: &[&str],
    ) {
        let mut bar = StatusBar::with_hidden(FLASH_TTL, hidden.iter().copied().collect());
        bar.cwd_branch = SHORT_CWD.into();
        let ctx = full_context(&Status::Idle);

        let text = draw_bar_width(&bar, &ctx, WIDE_BAR_WIDTH);
        for needle in present {
            assert!(text.contains(needle), "expected {needle:?} in {text:?}");
        }
        for needle in absent {
            assert!(
                !text.contains(needle),
                "did not expect {needle:?} in {text:?}"
            );
        }
    }

    #[test]
    fn default_spacing_matches_expected_layout() {
        let mut bar = StatusBar::new(FLASH_TTL);
        bar.cwd_branch = SHORT_CWD.into();
        let ctx = full_context(&Status::Idle);

        let text = draw_bar_width(&bar, &ctx, WIDE_BAR_WIDTH);
        let expected_right = format!(
            "{SHORT_CWD}{CWD_MODEL_SEPARATOR}{MODEL_ID} {THINKING_BADGE}{FAST_LABEL}{WORKFLOW_LABEL}{RESTRICTED_LABEL} {PLUGIN_BADGE}{YOLO_LABEL}  {CONTEXT_TEXT} {CHAT_COST_TEXT} (~${SUBSIDY_COST:.3} {SUBSIDY_SOURCE})  {SESSION_COST_TEXT} "
        );
        assert!(
            text.ends_with(&expected_right),
            "expected suffix:\n{expected_right:?}\ngot:\n{text:?}"
        );
    }

    #[test_case(&[]                       => false ; "with_cwd_truncates_model")]
    #[test_case(&[StatusBarSegment::Cwd]  => true  ; "hiding_cwd_gives_full_budget_to_model")]
    fn hiding_cwd_expands_model_budget(hidden: &[StatusBarSegment]) -> bool {
        let mut bar = StatusBar::with_hidden(FLASH_TTL, hidden.iter().copied().collect());
        bar.cwd_branch = LONG_CWD.into();
        let mut ctx = context(&Status::Idle, None, false, false);
        ctx.model_id = LONG_MODEL;
        draw_bar(&bar, &ctx).contains(LONG_MODEL)
    }

    fn responsive_test_layout() -> StatusBarLayout {
        let mode_wide = StatusBarItem {
            mode_icons: ModeIcons {
                build: Some(TEST_BUILD_ICON.into()),
                plan: Some(TEST_PLAN_ICON.into()),
                bash: Some(TEST_BASH_ICON.into()),
            },
            ..builtin_item(StatusBarBuiltin::Mode)
        };
        let mode_icon_only = StatusBarItem {
            format: StatusBarFormat::IconOnly,
            ..mode_wide.clone()
        };
        let cwd_wide = StatusBarItem {
            icon: Some(TEST_BRANCH_ICON.into()),
            ..builtin_item(StatusBarBuiltin::Cwd)
        };
        let cwd_short = StatusBarItem {
            format: StatusBarFormat::Short,
            ..cwd_wide.clone()
        };
        let model_short = StatusBarItem {
            strip_provider: true,
            min_width: Some(6),
            ..builtin_item(StatusBarBuiltin::Model)
        };
        let ctx_wide = StatusBarItem {
            format: StatusBarFormat::Short,
            ..builtin_item(StatusBarBuiltin::Context)
        };
        let ctx_pct = StatusBarItem {
            format: StatusBarFormat::Percent,
            ..builtin_item(StatusBarBuiltin::Context)
        };
        let paused = StatusBarItem {
            icon: Some(TEST_PAUSED_ICON.into()),
            format: StatusBarFormat::IconOnly,
            ..builtin_item(StatusBarBuiltin::AutoScroll)
        };
        let restricted = StatusBarItem {
            icon: Some(TEST_RESTRICTED_ICON.into()),
            format: StatusBarFormat::IconOnly,
            ..builtin_item(StatusBarBuiltin::Restricted)
        };
        let yolo = StatusBarItem {
            icon: Some(TEST_YOLO_ICON.into()),
            format: StatusBarFormat::IconOnly,
            ..builtin_item(StatusBarBuiltin::Yolo)
        };
        let cost = StatusBarItem {
            precision: Some(2),
            ..builtin_item(StatusBarBuiltin::Cost)
        };
        let subsidy = StatusBarItem {
            format: StatusBarFormat::Short,
            precision: Some(2),
            ..builtin_item(StatusBarBuiltin::Subsidy)
        };

        StatusBarLayout {
            plugin: Arc::from("test"),
            separator: " \u{00b7} ".into(),
            truncate_prefix: "\u{2026}".into(),
            tiers: vec![
                StatusBarTier {
                    min_width: 115,
                    separator: None,
                    left: vec![mode_wide, paused.clone()],
                    right: vec![
                        cwd_wide,
                        model_short.clone(),
                        builtin_item(StatusBarBuiltin::Plugins),
                        restricted.clone(),
                        yolo.clone(),
                        ctx_wide,
                        cost.clone(),
                        subsidy,
                    ],
                },
                StatusBarTier {
                    min_width: 80,
                    separator: None,
                    left: vec![mode_icon_only.clone(), paused.clone()],
                    right: vec![
                        cwd_short,
                        model_short.clone(),
                        restricted.clone(),
                        yolo.clone(),
                        ctx_pct.clone(),
                        cost.clone(),
                    ],
                },
                StatusBarTier {
                    min_width: 0,
                    separator: None,
                    left: vec![mode_icon_only, paused],
                    right: vec![restricted, yolo, ctx_pct],
                },
            ],
        }
    }

    #[test_case(
        WIDE_BAR_WIDTH,
        &[TEST_BUILD_ICON, MODE_BUILD_SHORT, "~/repo", TEST_BRANCH_ICON, "main", SHORT_MODEL_NAME, PLUGIN_TEXT, TEST_RESTRICTED_ICON, TEST_YOLO_ICON, "12.0k/200.0k 6%", "$0.25", "~$0.50 Max"],
        &[MODE_BUILD_TEXT, "cliproxy/"]
        ; "wide_tier"
    )]
    #[test_case(
        MEDIUM_BAR_WIDTH,
        &[TEST_BUILD_ICON, "repo", TEST_BRANCH_ICON, "main", SHORT_MODEL_NAME, TEST_RESTRICTED_ICON, TEST_YOLO_ICON, "6%", "$0.25"],
        &[MODE_BUILD_SHORT, "~/repo", "~$0.50 Max", PLUGIN_TEXT]
        ; "medium_tier"
    )]
    #[test_case(
        MINIMAL_BAR_WIDTH,
        &[TEST_BUILD_ICON, TEST_RESTRICTED_ICON, TEST_YOLO_ICON, "6%"],
        &[SHORT_MODEL_NAME, TEST_BRANCH_ICON, "$0.25"]
        ; "minimal_tier"
    )]
    fn plugin_layout_picks_tier_by_width(width: u16, present: &[&str], absent: &[&str]) {
        let layout = responsive_test_layout();
        let mut bar = StatusBar::new(FLASH_TTL);
        bar.cwd_branch = SHORT_CWD.into();
        let mut ctx = full_context(&Status::Idle);
        ctx.mode_label = MODE_BUILD_TEXT.into();
        ctx.model_id = PREFIXED_MODEL_ID;
        ctx.layout = Some(&layout);

        let text = draw_bar_width(&bar, &ctx, width);
        for needle in present {
            assert!(
                text.contains(needle),
                "width {width}: expected {needle:?} in {text:?}"
            );
        }
        for needle in absent {
            assert!(
                !text.contains(needle),
                "width {width}: did not expect {needle:?} in {text:?}"
            );
        }
    }

    /// Even if a plugin omits `restricted` and `yolo` from its tier (including
    /// the narrowest tier), Rust forces them visible whenever active.
    #[test_case(WIDE_BAR_WIDTH    ; "wide_width")]
    #[test_case(COMPACT_BAR_WIDTH ; "compact_width")]
    #[test_case(MINIMAL_BAR_WIDTH ; "minimal_width")]
    fn plugin_layout_forces_safety_badges_when_omitted(width: u16) {
        let layout = StatusBarLayout {
            plugin: Arc::from("test"),
            separator: " ".into(),
            truncate_prefix: "\u{2026}".into(),
            tiers: vec![StatusBarTier {
                min_width: 0,
                separator: None,
                left: vec![builtin_item(StatusBarBuiltin::Mode)],
                right: vec![StatusBarItem {
                    format: StatusBarFormat::Percent,
                    ..builtin_item(StatusBarBuiltin::Context)
                }],
            }],
        };
        let bar = StatusBar::new(FLASH_TTL);
        let mut ctx = context(&Status::Idle, None, false, true);
        ctx.restricted = true;
        ctx.layout = Some(&layout);

        let text = draw_bar_width(&bar, &ctx, width);
        assert!(
            text.contains(RESTRICTED_LABEL.trim()),
            "width {width}: restricted must be forced visible in {text:?}"
        );
        assert!(
            text.contains(YOLO_LABEL.trim()),
            "width {width}: yolo must be forced visible in {text:?}"
        );
    }

    #[test_case(true, false ; "restricted")]
    #[test_case(false, true ; "yolo")]
    #[test_case(true, true ; "both_badges")]
    fn plugin_layout_keeps_error_and_active_safety_icons(restricted: bool, yolo: bool) {
        let layout = responsive_test_layout();
        let bar = StatusBar::new(FLASH_TTL);
        let status = Status::Error {
            message: "boom".into(),
            since: Instant::now(),
        };
        let mut ctx = context(&status, None, false, yolo);
        ctx.restricted = restricted;
        ctx.mode_label = MODE_BUILD_TEXT.into();
        ctx.auto_scroll = false;
        ctx.motion.working = true;
        ctx.layout = Some(&layout);

        let text = draw_bar_width(&bar, &ctx, COMPACT_BAR_WIDTH);
        assert!(text.contains("boom"), "{text:?}");
        assert!(text.contains(TEST_PAUSED_ICON), "{text:?}");
        assert_eq!(text.contains(TEST_RESTRICTED_ICON), restricted, "{text:?}");
        assert_eq!(text.contains(TEST_YOLO_ICON), yolo, "{text:?}");
    }

    #[test]
    fn plugin_layout_renders_literal_and_named_plugin_segment() {
        let layout = StatusBarLayout {
            plugin: Arc::from("test"),
            separator: " | ".into(),
            truncate_prefix: "\u{2026}".into(),
            tiers: vec![StatusBarTier {
                min_width: 0,
                separator: None,
                left: vec![StatusBarItem {
                    kind: StatusBarItemKind::Literal("custom".into()),
                    ..builtin_item(StatusBarBuiltin::Mode)
                }],
                right: vec![StatusBarItem {
                    kind: StatusBarItemKind::PluginSegment(PLUGIN_ID.into()),
                    icon: Some("J".into()),
                    ..builtin_item(StatusBarBuiltin::Plugins)
                }],
            }],
        };
        let bar = StatusBar::new(FLASH_TTL);
        let mut ctx = context(&Status::Idle, None, false, false);
        ctx.plugin_segments = vec![(PLUGIN_ID.into(), PLUGIN_TEXT.into(), "accent".into())];
        ctx.layout = Some(&layout);

        let text = draw_bar_width(&bar, &ctx, BAR_WIDTH);
        assert!(text.contains("custom"), "{text:?}");
        assert!(text.contains(&format!("J {PLUGIN_TEXT}")), "{text:?}");
    }

    #[test_case("cliproxy/claude-opus-5", "claude-opus-5" ; "strips_provider")]
    #[test_case("openrouter/google/gemini-4", "gemini-4"  ; "strips_nested_provider")]
    #[test_case("bare-model", "bare-model"                ; "keeps_bare_model")]
    #[test_case(
        "cliproxy/claude-opus-5 \u{2192} openrouter/google/gemini-4",
        "claude-opus-5 \u{2192} gemini-4"
        ; "strips_both_sides_of_picker_preview"
    )]
    fn short_model_id_cases(input: &str, expected: &str) {
        assert_eq!(short_model_id(input), expected);
    }

    #[test_case("adaptive", ""       ; "adaptive_omits_word")]
    #[test_case("high", "high"       ; "effort_keeps_word")]
    #[test_case("16k tokens", "16k"  ; "budget_drops_tokens_unit")]
    fn short_thinking_label_cases(input: &str, expected: &str) {
        assert_eq!(short_thinking_label(input), expected);
    }
}
