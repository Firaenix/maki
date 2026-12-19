use std::cmp::Reverse;
use std::sync::Arc;

use maki_agent::SpanStyle;
use mlua::{Result as LuaResult, Table, Value as LuaValue};

use crate::api::ui::buf::parse_style;
use crate::api::util::convert::{TableExt, reject_unknown_fields};

const STATUS_BAR_FN: &str = "status_bar";
const TOP_KEYS: &[&str] = &["separator", "truncate_prefix", "tiers"];
const TIER_KEYS: &[&str] = &["min_width", "separator", "left", "right"];
const ITEM_KEYS: &[&str] = &[
    "kind",
    "text",
    "id",
    "icon",
    "icons",
    "style",
    "format",
    "max_width",
    "min_width",
    "prefix",
    "suffix",
    "sep",
    "precision",
    "strip_provider",
];
const MODE_ICON_KEYS: &[&str] = &["build", "plan", "bash"];

const EMPTY_TIERS_ERR: &str = "status_bar: 'tiers' must be a non-empty list";
const ITEM_SHAPE_ERR: &str = "status_bar: item must be a string or table";
const ITEM_KIND_ERR: &str =
    "status_bar: item must specify one of 'kind', 'text', or 'id', not more than one";
const UNKNOWN_KIND_ERR: &str = "status_bar: unknown segment kind";
const UNKNOWN_FORMAT_ERR: &str = "status_bar: unknown format";
const DEFAULT_SEPARATOR: &str = " ";
const DEFAULT_TRUNCATE_PREFIX: &str = "\u{2026}";
const DEFAULT_COST_PRECISION: u8 = 2;
const MAX_COST_PRECISION: u8 = 4;

/// Built-in status bar segment identifiers that a plugin layout can place and style.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusBarBuiltin {
    Mode,
    ChatName,
    AutoScroll,
    Cwd,
    Model,
    Thinking,
    Fast,
    Workflow,
    Restricted,
    Yolo,
    Plugins,
    Context,
    Cost,
    Subsidy,
    GlobalCost,
}

impl StatusBarBuiltin {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "mode" => Some(Self::Mode),
            "chat_name" => Some(Self::ChatName),
            "auto_scroll" => Some(Self::AutoScroll),
            "cwd" => Some(Self::Cwd),
            "model" => Some(Self::Model),
            "thinking" => Some(Self::Thinking),
            "fast" => Some(Self::Fast),
            "workflow" => Some(Self::Workflow),
            "restricted" => Some(Self::Restricted),
            "yolo" => Some(Self::Yolo),
            "plugins" => Some(Self::Plugins),
            "context" => Some(Self::Context),
            "cost" => Some(Self::Cost),
            "subsidy" => Some(Self::Subsidy),
            "global_cost" => Some(Self::GlobalCost),
            _ => None,
        }
    }
}

/// Optional display format for a built-in status bar segment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StatusBarFormat {
    #[default]
    Default,
    IconOnly,
    Short,
    Percent,
    Tokens,
}

impl StatusBarFormat {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "full" | "default" => Some(Self::Default),
            "icon_only" => Some(Self::IconOnly),
            "short" => Some(Self::Short),
            "percent" => Some(Self::Percent),
            "tokens" => Some(Self::Tokens),
            _ => None,
        }
    }
}

/// Per-mode icon overrides on a `mode` segment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModeIcons {
    pub build: Option<String>,
    pub plan: Option<String>,
    pub bash: Option<String>,
}

/// What one entry in a tier's `left` or `right` list renders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusBarItemKind {
    Builtin(StatusBarBuiltin),
    Literal(String),
    PluginSegment(String),
}

/// One segment in a plugin-defined status bar tier.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusBarItem {
    pub kind: StatusBarItemKind,
    pub icon: Option<String>,
    pub mode_icons: ModeIcons,
    pub style: Option<SpanStyle>,
    pub format: StatusBarFormat,
    pub max_width: Option<u16>,
    pub min_width: Option<u16>,
    pub prefix: Option<String>,
    pub suffix: Option<String>,
    pub sep: Option<String>,
    pub precision: Option<u8>,
    pub strip_provider: bool,
}

/// Width-keyed layout tier. The renderer picks the widest tier whose
/// `min_width <= area.width`.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusBarTier {
    pub min_width: u16,
    pub separator: Option<String>,
    pub left: Vec<StatusBarItem>,
    pub right: Vec<StatusBarItem>,
}

/// Declarative status bar layout registered by a plugin via `maki.ui.status_bar`.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusBarLayout {
    pub plugin: Arc<str>,
    pub separator: String,
    pub truncate_prefix: String,
    /// Sorted by `min_width` descending so the first matching tier wins.
    pub tiers: Vec<StatusBarTier>,
}

impl StatusBarLayout {
    /// Picks the widest tier whose `min_width <= width`, falling back to the
    /// narrowest declared tier if every tier asks for more space.
    pub fn tier_for_width(&self, width: u16) -> Option<&StatusBarTier> {
        self.tiers
            .iter()
            .find(|t| width >= t.min_width)
            .or_else(|| self.tiers.last())
    }
}

pub(crate) fn parse_status_bar_layout(plugin: Arc<str>, tbl: &Table) -> LuaResult<StatusBarLayout> {
    reject_unknown_fields(tbl, TOP_KEYS, STATUS_BAR_FN)?;
    let separator = tbl
        .opt::<String>("separator")?
        .unwrap_or_else(|| DEFAULT_SEPARATOR.to_owned());
    let truncate_prefix = tbl
        .opt::<String>("truncate_prefix")?
        .unwrap_or_else(|| DEFAULT_TRUNCATE_PREFIX.to_owned());
    let tiers_tbl: Table = tbl
        .opt("tiers")?
        .ok_or_else(|| mlua::Error::runtime(EMPTY_TIERS_ERR))?;
    let mut tiers = Vec::new();
    for entry in tiers_tbl.sequence_values::<Table>() {
        tiers.push(parse_tier(&entry?)?);
    }
    if tiers.is_empty() {
        return Err(mlua::Error::runtime(EMPTY_TIERS_ERR));
    }
    // Sort descending by min_width while preserving declaration order for ties.
    tiers.sort_by_key(|t| Reverse(t.min_width));
    Ok(StatusBarLayout {
        plugin,
        separator,
        truncate_prefix,
        tiers,
    })
}

fn parse_tier(tbl: &Table) -> LuaResult<StatusBarTier> {
    reject_unknown_fields(tbl, TIER_KEYS, STATUS_BAR_FN)?;
    let min_width = tbl.opt::<u16>("min_width")?.unwrap_or(0);
    let separator = tbl.opt::<String>("separator")?;
    let left = parse_items(tbl.opt::<Table>("left")?)?;
    let right = parse_items(tbl.opt::<Table>("right")?)?;
    Ok(StatusBarTier {
        min_width,
        separator,
        left,
        right,
    })
}

fn parse_items(tbl: Option<Table>) -> LuaResult<Vec<StatusBarItem>> {
    let Some(tbl) = tbl else {
        return Ok(Vec::new());
    };
    let mut items = Vec::new();
    for val in tbl.sequence_values::<LuaValue>() {
        items.push(parse_item(&val?)?);
    }
    Ok(items)
}

fn parse_item(val: &LuaValue) -> LuaResult<StatusBarItem> {
    match val {
        LuaValue::String(s) => {
            let raw = s.to_str().map_err(mlua::Error::external)?;
            let builtin = StatusBarBuiltin::parse(&raw)
                .ok_or_else(|| mlua::Error::runtime(format!("{UNKNOWN_KIND_ERR}: {raw:?}")))?;
            Ok(StatusBarItem {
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
            })
        }
        LuaValue::Table(t) => {
            reject_unknown_fields(t, ITEM_KEYS, STATUS_BAR_FN)?;
            let kind_str = t.opt::<String>("kind")?;
            let text_str = t.opt::<String>("text")?;
            let id_str = t.opt::<String>("id")?;
            let kind = match (kind_str, text_str, id_str) {
                (Some(raw), None, None) => {
                    let builtin = StatusBarBuiltin::parse(&raw).ok_or_else(|| {
                        mlua::Error::runtime(format!("{UNKNOWN_KIND_ERR}: {raw:?}"))
                    })?;
                    StatusBarItemKind::Builtin(builtin)
                }
                (None, Some(text), None) => StatusBarItemKind::Literal(text),
                (None, None, Some(id)) => StatusBarItemKind::PluginSegment(id),
                _ => return Err(mlua::Error::runtime(ITEM_KIND_ERR)),
            };
            let format = match t.opt::<String>("format")? {
                Some(raw) => StatusBarFormat::parse(&raw).ok_or_else(|| {
                    mlua::Error::runtime(format!("{UNKNOWN_FORMAT_ERR}: {raw:?}"))
                })?,
                None => StatusBarFormat::Default,
            };
            let style_val: LuaValue = t.raw_get("style")?;
            let style = match &style_val {
                LuaValue::Nil => None,
                v if v.is_null() => None,
                other => Some(parse_style(other)?),
            };
            let mode_icons = match t.opt::<Table>("icons")? {
                Some(icons_tbl) => {
                    reject_unknown_fields(&icons_tbl, MODE_ICON_KEYS, STATUS_BAR_FN)?;
                    ModeIcons {
                        build: icons_tbl.opt("build")?,
                        plan: icons_tbl.opt("plan")?,
                        bash: icons_tbl.opt("bash")?,
                    }
                }
                None => ModeIcons::default(),
            };
            let precision = t.opt::<u8>("precision")?.map(|p| p.min(MAX_COST_PRECISION));
            Ok(StatusBarItem {
                kind,
                icon: t.opt("icon")?,
                mode_icons,
                style,
                format,
                max_width: t.opt("max_width")?,
                min_width: t.opt("min_width")?,
                prefix: t.opt("prefix")?,
                suffix: t.opt("suffix")?,
                sep: t.opt("sep")?,
                precision,
                strip_provider: t.opt_bool("strip_provider").unwrap_or(false),
            })
        }
        _ => Err(mlua::Error::runtime(ITEM_SHAPE_ERR)),
    }
}

pub const fn default_cost_precision() -> u8 {
    DEFAULT_COST_PRECISION
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlua::Lua;
    use test_case::test_case;

    fn parse_lua(src: &str) -> LuaResult<StatusBarLayout> {
        let lua = Lua::new();
        let tbl: Table = lua.load(src).eval()?;
        parse_status_bar_layout(Arc::from("test"), &tbl)
    }

    #[test]
    fn parses_shorthand_and_table_items_and_sorts_tiers_descending() {
        let layout = parse_lua(
            r##"{
                separator = " · ",
                truncate_prefix = "…",
                tiers = {
                    { min_width = 0, left = { "mode" }, right = { "context" } },
                    {
                        min_width = 100,
                        left = {
                            { kind = "mode", icons = { build = "B", plan = "P", bash = "S" } },
                            { text = "sep", style = "dim" },
                        },
                        right = {
                            { kind = "model", strip_provider = true, max_width = 24, min_width = 6 },
                            { id = "jobs", icon = "J", style = "accent" },
                            { kind = "cost", precision = 2, style = { fg = "#ffffff", bold = true } },
                        },
                    },
                },
            }"##,
        )
        .unwrap();

        assert_eq!(layout.separator, " · ");
        assert_eq!(layout.truncate_prefix, "…");
        assert_eq!(layout.tiers.len(), 2);
        assert_eq!(layout.tiers[0].min_width, 100);
        assert_eq!(layout.tiers[1].min_width, 0);
        assert_eq!(layout.tier_for_width(120).unwrap().min_width, 100);
        assert_eq!(layout.tier_for_width(80).unwrap().min_width, 0);
        assert_eq!(
            layout.tiers[0].left[0].mode_icons.build.as_deref(),
            Some("B")
        );
        assert_eq!(
            layout.tiers[0].right[1].kind,
            StatusBarItemKind::PluginSegment("jobs".into())
        );
        assert_eq!(layout.tiers[0].right[0].max_width, Some(24));
        assert_eq!(layout.tiers[0].right[0].min_width, Some(6));
        assert!(layout.tiers[0].right[0].strip_provider);
    }

    #[test_case("{ tiers = {} }" ; "empty_tiers")]
    #[test_case("{}" ; "missing_tiers")]
    #[test_case("{ tiers = { { left = { 'unknown_kind' } } } }" ; "unknown_builtin_shorthand")]
    #[test_case("{ tiers = { { left = { { kind = 'mode', text = 'hi' } } } } }" ; "ambiguous_item_kind")]
    #[test_case("{ tiers = { { left = { {} } } } }" ; "missing_item_kind")]
    #[test_case("{ tiers = { { left = { { kind = 'mode', format = 'bogus' } } } } }" ; "unknown_format")]
    #[test_case("{ bogus = true, tiers = { { left = { 'mode' } } } }" ; "unknown_top_field")]
    fn rejects_invalid_layouts(src: &str) {
        assert!(parse_lua(src).is_err(), "expected error for {src}");
    }
}
