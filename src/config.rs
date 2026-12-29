//! TOML configuration model and bounded expression evaluator (F1, S4 + S8).
//!
//! [`Document::parse`] turns declarative TOML into a typed AST: `[tokens]`
//! declares theme values, `[module.<id>]` declares bar modules, `[[slot]]`
//! composes ordered islands, `[bar]` carries geometry and style overrides and
//! `[notifications]` gates the opt-in notification daemon.
//! Values may be expressions, evaluated by a deliberately small whitelisted
//! language:
//!
//! ```toml
//! [tokens]
//! bg = "#1a1b26"          # hex color
//! accent = "#7aa2f7"
//! pad = 8                 # number
//! font = "Noto Sans"      # string
//! rounded = true          # bool
//!
//! [module.clock]
//! type = "clock"          # workspaces | clock | focused_app | tray
//! format = "%H:%M"
//! margin = "${token.pad * 2}"
//!
//! [bar]
//! height = 40
//! bg = "${token.bg}"
//!
//! [[slot]]
//! modules = ["clock"]
//! ```
//!
//! Expressions support token refs (`${token.bg}`), literals, arithmetic
//! (`+ - * /`), comparisons (`== != < > <= >=`), ternaries
//! (`${cond ? a : b}`) and string interpolation with several `${...}` in one
//! string. There are no function calls and no loops, and nesting is capped at
//! [`MAX_DEPTH`], so a config can never panic or hang the shell.
//!
//! Parsing is pure: [`Document::parse`] returns either a fresh [`Document`] or
//! a [`ConfigError`] and keeps no partial state, so rejected input stores
//! nothing.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use crate::desktop::{self, DesktopConfig};

/// Hard cap on expression nesting (parse and eval) and on token reference
/// chains. A config can nest deeper only by exceeding this limit, which is an
/// error instead of a stack overflow.
pub const MAX_DEPTH: usize = 16;

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

/// An 8-bit-per-channel RGBA color, opaque unless an alpha is given.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    /// Opaque color from components.
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// Color from components including alpha.
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Parses `#rgb`, `#rrggbb` or `#rrggbbaa` (case-insensitive).
    pub fn parse_hex(text: &str) -> Result<Self, String> {
        let digits = text
            .strip_prefix('#')
            .ok_or_else(|| format!("`{text}` is not a hex color (expected a leading `#`)"))?;
        if !digits.is_ascii() {
            return Err(format!("`{text}` is not a hex color (only 0-9 a-f are allowed)"));
        }
        if let Some(bad) = digits.chars().find(|c| !c.is_ascii_hexdigit()) {
            return Err(format!("`{text}` is not a hex color (`{bad}` is not a hex digit)"));
        }
        let byte = |i: usize| u8::from_str_radix(&digits[i..i + 2], 16).expect("validated hex");
        let nibble = |i: usize| {
            let n = u8::from_str_radix(&digits[i..i + 1], 16).expect("validated hex");
            n * 16 + n
        };
        match digits.len() {
            3 => Ok(Self::rgb(nibble(0), nibble(1), nibble(2))),
            6 => Ok(Self::rgb(byte(0), byte(2), byte(4))),
            8 => Ok(Self::rgba(byte(0), byte(2), byte(4), byte(6))),
            other => Err(format!(
                "`{text}` is not a hex color (found {other} hex digits, expected 3, 6 or 8)"
            )),
        }
    }

    /// `#rrggbb`, or `#rrggbbaa` when the color is not opaque.
    pub fn to_hex(self) -> String {
        if self.a == 255 {
            format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
        } else {
            format!("#{:02x}{:02x}{:02x}{:02x}", self.r, self.g, self.b, self.a)
        }
    }
}

impl fmt::Display for Color {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// A concrete config value: what a token or an expression evaluates to.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Color(Color),
    Str(String),
    Num(f64),
    Bool(bool),
}

/// Tokens and expressions share one value type (the frozen model's
/// `TokenValue`).
pub type TokenValue = Value;

impl Value {
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Color(_) => "color",
            Self::Str(_) => "string",
            Self::Num(_) => "number",
            Self::Bool(_) => "bool",
        }
    }

    pub fn as_color(&self) -> Option<Color> {
        match self {
            Self::Color(color) => Some(*color),
            _ => None,
        }
    }

    /// Text form used by string interpolation.
    fn render(&self) -> String {
        match self {
            Self::Color(color) => color.to_hex(),
            Self::Str(text) => text.clone(),
            Self::Num(number) => format_num(*number),
            Self::Bool(flag) => flag.to_string(),
        }
    }
}

fn format_num(number: f64) -> String {
    if number.is_finite() && number.fract() == 0.0 && number.abs() < 1e15 {
        format!("{}", number as i64)
    } else {
        format!("{number}")
    }
}

// ---------------------------------------------------------------------------
// AST
// ---------------------------------------------------------------------------

/// A literal written directly in the config.
#[derive(Clone, Debug, PartialEq)]
pub enum Lit {
    Color(Color),
    Str(String),
    Num(f64),
    Bool(bool),
}

impl Lit {
    fn to_value(&self) -> Value {
        match self {
            Self::Color(color) => Value::Color(*color),
            Self::Str(text) => Value::Str(text.clone()),
            Self::Num(number) => Value::Num(*number),
            Self::Bool(flag) => Value::Bool(*flag),
        }
    }
}

/// What a reference points at. v1 only knows theme tokens; module state is a
/// later seam, so the enum keeps the namespace explicit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefNamespace {
    Token,
}

impl RefNamespace {
    fn as_str(self) -> &'static str {
        match self {
            Self::Token => "token",
        }
    }
}

/// A reference like `${token.bg}`.
#[derive(Clone, Debug, PartialEq)]
pub struct TokenRef {
    pub namespace: RefNamespace,
    pub name: String,
}

impl fmt::Display for TokenRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.namespace.as_str(), self.name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
}

impl BinaryOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
}

impl CmpOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Eq => "==",
            Self::Ne => "!=",
            Self::Lt => "<",
            Self::Gt => ">",
            Self::Le => "<=",
            Self::Ge => ">=",
        }
    }
}

/// One piece of an interpolated string: literal text or an embedded
/// expression.
#[derive(Clone, Debug, PartialEq)]
pub enum InterpPart {
    Lit(String),
    Expr(Expr),
}

/// The bounded expression language (S8): no calls, no loops, no assignment.
#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Ref(TokenRef),
    Lit(Lit),
    Binary {
        op: BinaryOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    Cmp {
        op: CmpOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    Cond {
        cond: Box<Expr>,
        then: Box<Expr>,
        otherwise: Box<Expr>,
    },
    Interp(Vec<InterpPart>),
}

/// Module kinds the bar knows how to draw in v1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleKind {
    Workspaces,
    Clock,
    FocusedApp,
    Tray,
    /// F9: the notification-center bell (unseen badge, click opens it).
    Notifications,
    /// F10: the audio indicators (speaker + mic, live state).
    Audio,
    /// F11: the media island (MPRIS song + artist; hides while nothing
    /// plays).
    Media,
}

impl ModuleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Workspaces => "workspaces",
            Self::Clock => "clock",
            Self::FocusedApp => "focused_app",
            Self::Tray => "tray",
            Self::Notifications => "notifications",
            Self::Audio => "audio",
            Self::Media => "media",
        }
    }

    pub fn from_type(text: &str) -> Option<Self> {
        match text {
            "workspaces" => Some(Self::Workspaces),
            "clock" => Some(Self::Clock),
            "focused_app" => Some(Self::FocusedApp),
            "tray" => Some(Self::Tray),
            "notifications" => Some(Self::Notifications),
            "audio" => Some(Self::Audio),
            "media" => Some(Self::Media),
            _ => None,
        }
    }

    fn valid_list() -> &'static str {
        "workspaces, clock, focused_app, notifications, tray, audio"
    }
}

/// One `[module.<id>]` declaration: a kind plus free-form parameters.
#[derive(Clone, Debug, PartialEq)]
pub struct ModuleDecl {
    pub id: String,
    pub kind: ModuleKind,
    pub params: BTreeMap<String, Expr>,
}

impl ModuleDecl {
    /// Evaluates one parameter, if it is declared.
    pub fn param(&self, ctx: &EvalContext, key: &str) -> Result<Option<Value>, EvalError> {
        self.params.get(key).map(|expr| ctx.eval(expr)).transpose()
    }
}

/// One `[[slot]]`: an ordered island of modules.
#[derive(Clone, Debug, PartialEq)]
pub struct Slot {
    pub modules: Vec<String>,
}

/// `[bar]` geometry and style overrides.
#[derive(Clone, Debug, PartialEq)]
pub struct BarConfig {
    pub height: u32,
    pub gap: u32,
    pub style: BTreeMap<String, Expr>,
}

impl Default for BarConfig {
    fn default() -> Self {
        // height matches the F0 spike bar; gap matches its island spacing.
        Self { height: 40, gap: 10, style: BTreeMap::new() }
    }
}

/// `[notifications]` opt-in gate for the notification daemon.
///
/// Default is off: the daemon must never claim the D-Bus name unasked, so a
/// missing table behaves exactly like `enabled = false`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NotificationsConfig {
    pub enabled: bool,
}

/// `[behavior]` shell-level behavior switches (F6).
#[derive(Clone, Debug, PartialEq)]
pub struct BehaviorConfig {
    /// Hide the bar (collapse to a reveal strip) while the focused window
    /// spans the full workspace width. Default off.
    pub auto_hide: bool,
    /// Clicking a workspace chip switches to that workspace (F7 S2).
    /// Default on; keyboard binds are unaffected.
    pub workspace_click_switch: bool,
}

impl Default for BehaviorConfig {
    fn default() -> Self {
        Self { auto_hide: false, workspace_click_switch: true }
    }
}

/// `[dashboard]` — the framed desktop's dashboard tab (F17 T12).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DashboardConfig {
    /// The Open-Meteo weather card. Off = the module is inert: no
    /// thread, no request, no DNS, nothing (S16's disable option).
    pub weather: bool,
    /// The weather city. `None` falls back to the system timezone's
    /// city (S17: `America/Lima` → "Lima"), never IP geolocation.
    pub weather_city: Option<String>,
    /// The media card's bongo cat (the settings panel's toggle).
    pub bongo_cat: bool,
}

impl Default for DashboardConfig {
    fn default() -> Self {
        Self { weather: true, weather_city: None, bongo_cat: true }
    }
}

/// `[output."NAME"]` per-output settings: whether that monitor shows a
/// bar. Absent name = enabled (F6, per-output visibility).
#[derive(Clone, Debug, PartialEq)]
pub struct OutputConfig {
    pub enabled: bool,
}

impl Default for OutputConfig {
    fn default() -> Self {
        // Absent config: every output gets a bar.
        Self { enabled: true }
    }
}

/// A fully parsed config. Order is meaningful for `slots` and preserved for
/// the tables by `BTreeMap`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Document {
    /// Token declarations; values may reference other tokens.
    pub tokens: BTreeMap<String, Expr>,
    pub modules: BTreeMap<String, ModuleDecl>,
    /// Ordered islands, left to right.
    pub slots: Vec<Slot>,
    pub bar: BarConfig,
    /// Opt-in notification-daemon settings; defaults to disabled.
    pub notifications: NotificationsConfig,
    /// Shell behavior switches; default off.
    pub behavior: BehaviorConfig,
    /// Dashboard tab knobs (F17 T12): weather, city, bongo cat.
    pub dashboard: DashboardConfig,
    /// Per-output bar settings, keyed by output name.
    pub outputs: BTreeMap<String, OutputConfig>,
    /// Optional framed-desktop profile (F15); absent table = disabled, so
    /// the unchanged horizontal bar. Types live in [`crate::desktop`].
    pub desktop: DesktopConfig,
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// A config problem plus where it was found. `path` is the TOML path (for
/// example `module.clock.type`); `line`/`column` are filled in when the
/// location is cheap to derive (TOML syntax errors).
#[derive(Clone, Debug, PartialEq)]
pub struct ConfigError {
    pub problem: String,
    pub line: Option<usize>,
    pub column: Option<usize>,
    pub path: Option<String>,
}

impl ConfigError {
    pub fn new(problem: impl Into<String>) -> Self {
        Self { problem: problem.into(), line: None, column: None, path: None }
    }

    pub fn at_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    fn at_location(mut self, location: (Option<usize>, Option<usize>)) -> Self {
        (self.line, self.column) = location;
        self
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(path) = &self.path {
            write!(f, "at `{path}`: ")?;
        }
        f.write_str(&self.problem)?;
        if let Some(line) = self.line {
            write!(f, " (line {line}")?;
            if let Some(column) = self.column {
                write!(f, ", column {column}")?;
            }
            f.write_str(")")?;
        }
        Ok(())
    }
}

impl std::error::Error for ConfigError {}

/// A bounded-evaluation failure. Every variant is an error, never a panic.
#[derive(Clone, Debug, PartialEq)]
pub enum EvalError {
    DivisionByZero,
    DepthExceeded { limit: usize },
    UnknownToken { name: String },
    CyclicReference { cycle: Vec<String> },
    TypeMismatch { op: &'static str, lhs: &'static str, rhs: &'static str },
    ExpectedBool { found: &'static str },
    NonFinite { op: &'static str },
}

impl fmt::Display for EvalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DivisionByZero => f.write_str("division by zero"),
            Self::DepthExceeded { limit } => {
                write!(f, "expression nesting exceeded the depth limit of {limit}")
            }
            Self::UnknownToken { name } => write!(f, "unknown token `{name}`"),
            Self::CyclicReference { cycle } => {
                write!(f, "token reference cycle: {}", cycle.join(" -> "))
            }
            Self::TypeMismatch { op, lhs, rhs } => {
                write!(f, "cannot apply `{op}` to {lhs} and {rhs}")
            }
            Self::ExpectedBool { found } => {
                write!(f, "expected a bool condition, found {found}")
            }
            Self::NonFinite { op } => {
                write!(f, "`{op}` produced a non-finite number (overflow)")
            }
        }
    }
}

impl std::error::Error for EvalError {}

// ---------------------------------------------------------------------------
// TOML -> AST
// ---------------------------------------------------------------------------

impl Document {
    /// Parses a TOML document into the typed model.
    ///
    /// Pure: on error nothing is stored anywhere, and the returned error
    /// describes the problem.
    pub fn parse(src: &str) -> Result<Self, ConfigError> {
        let table: toml::Table = src
            .parse()
            .map_err(|err: toml::de::Error| toml_error(&err, src))?;
        let mut doc = Self::default();
        for (key, value) in &table {
            match key.as_str() {
                "tokens" => doc.tokens = parse_tokens(value)?,
                "module" => doc.modules = parse_modules(value)?,
                "slot" => doc.slots = parse_slots(value)?,
                "bar" => doc.bar = parse_bar(value)?,
                "notifications" => doc.notifications = parse_notifications(value)?,
                "behavior" => doc.behavior = parse_behavior(value)?,
                "dashboard" => doc.dashboard = parse_dashboard(value)?,
                "output" => doc.outputs = parse_output_tables(value)?,
                "desktop" => doc.desktop = desktop::parse_desktop_table(value)?,
                other => {
                    return Err(ConfigError::new(format!(
                        "unknown top-level key `{other}` \
                         (valid: tokens, module, slot, bar, notifications, behavior, dashboard, output, desktop)"
                    ))
                    .at_path(other));
                }
            }
        }
        validate_slot_refs(&doc)?;
        desktop::validate_module_refs(&doc.desktop, &doc.modules)?;
        Ok(doc)
    }

    /// Resolves every declared token into an evaluation context.
    pub fn eval_context(&self) -> Result<EvalContext, EvalError> {
        EvalContext::from_document(self)
    }

    /// Whether any slot actually composes a module of `kind` — or, while
    /// the desktop profile is enabled, any rail group.
    ///
    /// Usage is the contract, not declarations (F10 S5): a declared but
    /// never-composed module must not spawn backend work, so the audio
    /// backend exists exactly while some slot shows the indicators. F15
    /// T4: the rail composes modules too (`desktop.rail.group` entries
    /// reference declared ids), so an enabled profile's rail counts like
    /// a slot — a rail-only speaker still speaks for a live backend. A
    /// disabled profile ignores its rail entirely: nothing renders from
    /// it, and the horizontal path stays byte-identical.
    pub fn uses_kind(&self, kind: ModuleKind) -> bool {
        self.slots
            .iter()
            .flat_map(|slot| slot.modules.iter())
            .any(|id| self.modules.get(id).is_some_and(|decl| decl.kind == kind))
            || self.rail_uses_kind(kind)
    }

    /// Whether the enabled desktop rail composes a module of `kind`.
    fn rail_uses_kind(&self, kind: ModuleKind) -> bool {
        self.desktop.enabled
            && self
                .desktop
                .rail
                .groups
                .iter()
                .flat_map(|group| group.modules.iter())
                .any(|id| self.modules.get(id).is_some_and(|decl| decl.kind == kind))
    }
}

fn toml_error(err: &toml::de::Error, src: &str) -> ConfigError {
    let location = match err.span() {
        Some(span) => line_column(src, span.start),
        None => (None, None),
    };
    ConfigError::new(format!("invalid TOML: {}", err.message())).at_location(location)
}

fn line_column(src: &str, offset: usize) -> (Option<usize>, Option<usize>) {
    if offset > src.len() || !src.is_char_boundary(offset) {
        return (None, None);
    }
    let before = &src[..offset];
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().map(|text| text.chars().count() + 1).unwrap_or(1);
    (Some(line), Some(column))
}

fn parse_tokens(value: &toml::Value) -> Result<BTreeMap<String, Expr>, ConfigError> {
    let table = value.as_table().ok_or_else(|| {
        ConfigError::new(format!("`tokens` must be a table, found {}", value.type_str()))
            .at_path("tokens")
    })?;
    let mut tokens = BTreeMap::new();
    for (name, value) in table {
        let path = format!("tokens.{name}");
        tokens.insert(name.clone(), expr_from_toml(value, &path, true)?);
    }
    Ok(tokens)
}

fn parse_modules(value: &toml::Value) -> Result<BTreeMap<String, ModuleDecl>, ConfigError> {
    let table = value.as_table().ok_or_else(|| {
        ConfigError::new(format!(
            "`module` must be a table of modules, found {} (write [module.<id>])",
            value.type_str()
        ))
        .at_path("module")
    })?;
    let mut modules = BTreeMap::new();
    for (id, value) in table {
        if id.is_empty() {
            return Err(ConfigError::new("module ids must not be empty").at_path("module"));
        }
        let path = format!("module.{id}");
        let table = value.as_table().ok_or_else(|| {
            ConfigError::new(format!("module `{id}` must be a table, found {}", value.type_str()))
                .at_path(&path)
        })?;
        let type_path = format!("{path}.type");
        let type_value = table.get("type").ok_or_else(|| {
            ConfigError::new(format!(
                "module `{id}` is missing `type` (valid types: {})",
                ModuleKind::valid_list()
            ))
            .at_path(&type_path)
        })?;
        let type_text = type_value.as_str().ok_or_else(|| {
            ConfigError::new(format!(
                "module `{id}`: `type` must be a string, found {}",
                type_value.type_str()
            ))
            .at_path(&type_path)
        })?;
        let kind = ModuleKind::from_type(type_text).ok_or_else(|| {
            ConfigError::new(format!(
                "module `{id}` has unknown type `{type_text}` (valid types: {})",
                ModuleKind::valid_list()
            ))
            .at_path(&type_path)
        })?;
        let mut params = BTreeMap::new();
        for (key, param) in table {
            if key == "type" {
                continue;
            }
            params.insert(key.clone(), expr_from_toml(param, &format!("{path}.{key}"), false)?);
        }
        modules.insert(id.clone(), ModuleDecl { id: id.clone(), kind, params });
    }
    Ok(modules)
}

fn parse_slots(value: &toml::Value) -> Result<Vec<Slot>, ConfigError> {
    let array = value.as_array().ok_or_else(|| {
        ConfigError::new(format!(
            "`slot` must be an array of tables, found {} (write [[slot]])",
            value.type_str()
        ))
        .at_path("slot")
    })?;
    let mut slots = Vec::new();
    for (index, value) in array.iter().enumerate() {
        let path = format!("slot[{index}]");
        let table = value.as_table().ok_or_else(|| {
            ConfigError::new(format!(
                "slot {index} must be a table, found {} (write [[slot]])",
                value.type_str()
            ))
            .at_path(&path)
        })?;
        for key in table.keys() {
            if key != "modules" {
                return Err(ConfigError::new(format!(
                    "unknown slot key `{key}` (valid: modules)"
                ))
                .at_path(format!("{path}.{key}")));
            }
        }
        let modules_path = format!("{path}.modules");
        let modules_value = table.get("modules").ok_or_else(|| {
            ConfigError::new(format!("slot {index} is missing `modules` (a list of module ids)"))
                .at_path(&modules_path)
        })?;
        let modules_array = modules_value.as_array().ok_or_else(|| {
            ConfigError::new(format!(
                "slot {index}: `modules` must be an array of module ids, found {}",
                modules_value.type_str()
            ))
            .at_path(&modules_path)
        })?;
        let mut modules = Vec::new();
        for (position, module) in modules_array.iter().enumerate() {
            let id = module.as_str().ok_or_else(|| {
                ConfigError::new(format!(
                    "slot {index}: modules[{position}] must be a string, found {}",
                    module.type_str()
                ))
                .at_path(&modules_path)
            })?;
            modules.push(id.to_string());
        }
        slots.push(Slot { modules });
    }
    Ok(slots)
}

fn validate_slot_refs(doc: &Document) -> Result<(), ConfigError> {
    for (index, slot) in doc.slots.iter().enumerate() {
        for id in &slot.modules {
            if !doc.modules.contains_key(id) {
                let declared = if doc.modules.is_empty() {
                    "none".to_string()
                } else {
                    doc.modules.keys().cloned().collect::<Vec<_>>().join(", ")
                };
                return Err(ConfigError::new(format!(
                    "slot {index} references unknown module `{id}` (declared modules: {declared})"
                ))
                .at_path(format!("slot[{index}].modules")));
            }
        }
    }
    Ok(())
}

fn parse_bar(value: &toml::Value) -> Result<BarConfig, ConfigError> {
    let table = value.as_table().ok_or_else(|| {
        ConfigError::new(format!("`bar` must be a table, found {}", value.type_str())).at_path("bar")
    })?;
    let mut bar = BarConfig::default();
    for (key, value) in table {
        let path = format!("bar.{key}");
        match key.as_str() {
            "height" => bar.height = dimension(value, &path, "height")?,
            "gap" => bar.gap = dimension(value, &path, "gap")?,
            "style" => {
                let style = value.as_table().ok_or_else(|| {
                    ConfigError::new(format!(
                        "`style` must be a table of overrides, found {}",
                        value.type_str()
                    ))
                    .at_path(&path)
                })?;
                for (name, override_value) in style {
                    bar.style.insert(
                        name.clone(),
                        expr_from_toml(override_value, &format!("{path}.{name}"), false)?,
                    );
                }
            }
            // Any other key is a style override (`bg`, `fg`, `radius`, ...).
            _ => {
                bar.style.insert(key.clone(), expr_from_toml(value, &path, false)?);
            }
        }
    }
    Ok(bar)
}

fn parse_notifications(value: &toml::Value) -> Result<NotificationsConfig, ConfigError> {
    let table = value.as_table().ok_or_else(|| {
        ConfigError::new(format!(
            "`notifications` must be a table, found {}",
            value.type_str()
        ))
        .at_path("notifications")
    })?;
    let mut config = NotificationsConfig::default();
    for (key, value) in table {
        let path = format!("notifications.{key}");
        match key.as_str() {
            "enabled" => {
                config.enabled = value.as_bool().ok_or_else(|| {
                    ConfigError::new(format!(
                        "`enabled` must be a boolean, found {}",
                        value.type_str()
                    ))
                    .at_path(&path)
                })?;
            }
            other => {
                return Err(ConfigError::new(format!(
                    "unknown notifications key `{other}` (valid: enabled)"
                ))
                .at_path(path));
            }
        }
    }
    Ok(config)
}

fn parse_dashboard(value: &toml::Value) -> Result<DashboardConfig, ConfigError> {
    let table = value.as_table().ok_or_else(|| {
        ConfigError::new(format!(
            "`dashboard` must be a table, found {}",
            value.type_str()
        ))
        .at_path("dashboard")
    })?;
    let mut config = DashboardConfig::default();
    for (key, value) in table {
        let path = format!("dashboard.{key}");
        match key.as_str() {
            "weather" => {
                config.weather = value.as_bool().ok_or_else(|| {
                    ConfigError::new(format!(
                        "`weather` must be a boolean, found {}",
                        value.type_str()
                    ))
                    .at_path(&path)
                })?;
            }
            "weather_city" => {
                let city = value.as_str().ok_or_else(|| {
                    ConfigError::new(format!(
                        "`weather_city` must be a string, found {}",
                        value.type_str()
                    ))
                    .at_path(&path)
                })?;
                config.weather_city = Some(city.to_string());
            }
            "bongo_cat" => {
                config.bongo_cat = value.as_bool().ok_or_else(|| {
                    ConfigError::new(format!(
                        "`bongo_cat` must be a boolean, found {}",
                        value.type_str()
                    ))
                    .at_path(&path)
                })?;
            }
            other => {
                return Err(ConfigError::new(format!(
                    "unknown dashboard key `{other}` (valid: weather, weather_city, bongo_cat)"
                ))
                .at_path(path));
            }
        }
    }
    Ok(config)
}

fn parse_behavior(value: &toml::Value) -> Result<BehaviorConfig, ConfigError> {
    let table = value.as_table().ok_or_else(|| {
        ConfigError::new(format!(
            "`behavior` must be a table, found {}",
            value.type_str()
        ))
        .at_path("behavior")
    })?;
    let mut config = BehaviorConfig::default();
    for (key, value) in table {
        let path = format!("behavior.{key}");
        match key.as_str() {
            "auto_hide" => {
                config.auto_hide = value.as_bool().ok_or_else(|| {
                    ConfigError::new(format!(
                        "`auto_hide` must be a boolean, found {}",
                        value.type_str()
                    ))
                    .at_path(&path)
                })?;
            }
            "workspace_click_switch" => {
                config.workspace_click_switch = value.as_bool().ok_or_else(|| {
                    ConfigError::new(format!(
                        "`workspace_click_switch` must be a boolean, found {}",
                        value.type_str()
                    ))
                    .at_path(&path)
                })?;
            }
            other => {
                return Err(ConfigError::new(format!(
                    "unknown behavior key `{other}` (valid: auto_hide, workspace_click_switch)"
                ))
                .at_path(path));
            }
        }
    }
    Ok(config)
}

fn parse_output_tables(
    value: &toml::Value,
) -> Result<BTreeMap<String, OutputConfig>, ConfigError> {
    let table = value.as_table().ok_or_else(|| {
        ConfigError::new(format!("`output` must be a table, found {}", value.type_str()))
            .at_path("output")
    })?;
    let mut map = BTreeMap::new();
    for (name, value) in table {
        let inner = value.as_table().ok_or_else(|| {
            ConfigError::new(format!(
                "`output.{name}` must be a table, found {}",
                value.type_str()
            ))
            .at_path(format!("output.{name}"))
        })?;
        let mut cfg = OutputConfig::default();
        for (key, value) in inner {
            let path = format!("output.{name}.{key}");
            match key.as_str() {
                "enabled" => {
                    cfg.enabled = value.as_bool().ok_or_else(|| {
                        ConfigError::new(format!(
                            "`enabled` must be a boolean, found {}",
                            value.type_str()
                        ))
                        .at_path(&path)
                    })?;
                }
                other => {
                    return Err(ConfigError::new(format!(
                        "unknown output.{name} key `{other}` (valid: enabled)"
                    ))
                    .at_path(path));
                }
            }
        }
        map.insert(name.clone(), cfg);
    }
    Ok(map)
}

/// An integer knob in px; shared with the desktop table's bounded knobs.
pub(crate) fn dimension(value: &toml::Value, path: &str, name: &str) -> Result<u32, ConfigError> {
    let number = value.as_integer().ok_or_else(|| {
        ConfigError::new(format!("`{name}` must be an integer, found {}", value.type_str()))
            .at_path(path)
    })?;
    u32::try_from(number).map_err(|_| {
        ConfigError::new(format!(
            "`{name}` must be between 0 and {}, found {number}",
            u32::MAX
        ))
        .at_path(path)
    })
}

/// TOML scalar -> expression. `colors` is true only in `[tokens]`, where a
/// plain string starting with `#` is a hex color (the frozen model's rule);
/// everywhere else `#...` stays a string that the consumer may interpret.
fn expr_from_toml(
    value: &toml::Value,
    path: &str,
    colors: bool,
) -> Result<Expr, ConfigError> {
    match value {
        toml::Value::String(text) => parse_template(text, path, colors, 1),
        toml::Value::Integer(number) => Ok(Expr::Lit(Lit::Num(*number as f64))),
        toml::Value::Float(number) => Ok(Expr::Lit(Lit::Num(*number))),
        toml::Value::Boolean(flag) => Ok(Expr::Lit(Lit::Bool(*flag))),
        other => Err(ConfigError::new(format!(
            "unsupported value type {} (expected a string, number or bool)",
            other.type_str()
        ))
        .at_path(path)),
    }
}

// ---------------------------------------------------------------------------
// Expression parsing
// ---------------------------------------------------------------------------

/// Parses a TOML string as an expression template: plain text is a literal,
/// `${...}` embeds an expression, and a string that is exactly one `${...}`
/// collapses to that expression.
fn parse_template(
    src: &str,
    path: &str,
    colors: bool,
    depth: usize,
) -> Result<Expr, ConfigError> {
    if depth > MAX_DEPTH {
        return Err(ConfigError::new(format!(
            "nesting exceeds the depth limit of {MAX_DEPTH}"
        ))
        .at_path(path));
    }
    if !src.contains("${") {
        if colors && src.starts_with('#') {
            return Color::parse_hex(src)
                .map(|color| Expr::Lit(Lit::Color(color)))
                .map_err(|problem| ConfigError::new(problem).at_path(path));
        }
        return Ok(Expr::Lit(Lit::Str(src.to_string())));
    }
    let mut parts = Vec::new();
    let mut rest = src;
    while let Some(start) = rest.find("${") {
        let literal = &rest[..start];
        if !literal.is_empty() {
            parts.push(InterpPart::Lit(literal.to_string()));
        }
        let (inner, remaining) = split_braced(&rest[start + 2..]).ok_or_else(|| {
            ConfigError::new("unterminated `${` in string").at_path(path)
        })?;
        parts.push(InterpPart::Expr(parse_expr_text(inner, path, depth + 1)?));
        rest = remaining;
    }
    if !rest.is_empty() {
        parts.push(InterpPart::Lit(rest.to_string()));
    }
    if parts.len() == 1 {
        if let InterpPart::Expr(expr) = parts.pop().expect("one part") {
            return Ok(expr);
        }
    }
    Ok(Expr::Interp(parts))
}

/// Finds the `}` closing an interpolation, skipping quoted strings so a `}`
/// inside a nested string does not end it early. Returns the inner text and
/// what follows.
fn split_braced(src: &str) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (index, ch) in src.char_indices() {
        if let Some(open) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == open {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '{' => depth += 1,
            '}' => {
                if depth == 0 {
                    return Some((&src[..index], &src[index + 1..]));
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

fn parse_expr_text(src: &str, path: &str, depth: usize) -> Result<Expr, ConfigError> {
    let tokens = lex(src).map_err(|problem| expression_error(src, path, problem))?;
    let mut parser = ExprParser { src, path, tokens, pos: 0 };
    parser.parse(depth)
}

fn expression_error(src: &str, path: &str, problem: impl fmt::Display) -> ConfigError {
    ConfigError::new(format!("invalid expression `{src}`: {problem}")).at_path(path)
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Num(f64),
    Str(String),
    Ident(String),
    True,
    False,
    Plus,
    Minus,
    Star,
    Slash,
    Dot,
    EqEq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    Question,
    Colon,
    LParen,
    RParen,
}

impl Tok {
    fn text(&self) -> String {
        match self {
            Self::Num(number) => format_num(*number),
            Self::Str(text) => format!("\"{text}\""),
            Self::Ident(name) => name.clone(),
            Self::True => "true".to_string(),
            Self::False => "false".to_string(),
            Self::Plus => "+".to_string(),
            Self::Minus => "-".to_string(),
            Self::Star => "*".to_string(),
            Self::Slash => "/".to_string(),
            Self::Dot => ".".to_string(),
            Self::EqEq => "==".to_string(),
            Self::Ne => "!=".to_string(),
            Self::Lt => "<".to_string(),
            Self::Gt => ">".to_string(),
            Self::Le => "<=".to_string(),
            Self::Ge => ">=".to_string(),
            Self::Question => "?".to_string(),
            Self::Colon => ":".to_string(),
            Self::LParen => "(".to_string(),
            Self::RParen => ")".to_string(),
        }
    }
}

fn lex(src: &str) -> Result<Vec<Tok>, String> {
    let chars: Vec<char> = src.chars().collect();
    let mut tokens = Vec::new();
    let mut pos = 0;
    while pos < chars.len() {
        let ch = chars[pos];
        match ch {
            ch if ch.is_whitespace() => pos += 1,
            '0'..='9' => {
                let start = pos;
                while pos < chars.len() && chars[pos].is_ascii_digit() {
                    pos += 1;
                }
                if pos + 1 < chars.len() && chars[pos] == '.' && chars[pos + 1].is_ascii_digit() {
                    pos += 1;
                    while pos < chars.len() && chars[pos].is_ascii_digit() {
                        pos += 1;
                    }
                }
                let text: String = chars[start..pos].iter().collect();
                let number: f64 =
                    text.parse().map_err(|_| format!("invalid number `{text}`"))?;
                if !number.is_finite() {
                    return Err(format!("number `{text}` is out of range"));
                }
                tokens.push(Tok::Num(number));
            }
            ch if ch.is_alphabetic() || ch == '_' => {
                let start = pos;
                while pos < chars.len()
                    && (chars[pos].is_alphanumeric() || chars[pos] == '_')
                {
                    pos += 1;
                }
                let word: String = chars[start..pos].iter().collect();
                tokens.push(match word.as_str() {
                    "true" => Tok::True,
                    "false" => Tok::False,
                    _ => Tok::Ident(word),
                });
            }
            '"' | '\'' => tokens.push(Tok::Str(lex_string(&chars, &mut pos)?)),
            '+' => {
                pos += 1;
                tokens.push(Tok::Plus);
            }
            '-' => {
                pos += 1;
                tokens.push(Tok::Minus);
            }
            '*' => {
                pos += 1;
                tokens.push(Tok::Star);
            }
            '/' => {
                pos += 1;
                tokens.push(Tok::Slash);
            }
            '.' => {
                pos += 1;
                tokens.push(Tok::Dot);
            }
            '?' => {
                pos += 1;
                tokens.push(Tok::Question);
            }
            ':' => {
                pos += 1;
                tokens.push(Tok::Colon);
            }
            '(' => {
                pos += 1;
                tokens.push(Tok::LParen);
            }
            ')' => {
                pos += 1;
                tokens.push(Tok::RParen);
            }
            '=' => {
                if chars.get(pos + 1) == Some(&'=') {
                    pos += 2;
                    tokens.push(Tok::EqEq);
                } else {
                    return Err("unexpected `=` (comparisons use `==`)".to_string());
                }
            }
            '!' => {
                if chars.get(pos + 1) == Some(&'=') {
                    pos += 2;
                    tokens.push(Tok::Ne);
                } else {
                    return Err("unexpected `!` (not-equal is `!=`)".to_string());
                }
            }
            '<' => {
                if chars.get(pos + 1) == Some(&'=') {
                    pos += 2;
                    tokens.push(Tok::Le);
                } else {
                    pos += 1;
                    tokens.push(Tok::Lt);
                }
            }
            '>' => {
                if chars.get(pos + 1) == Some(&'=') {
                    pos += 2;
                    tokens.push(Tok::Ge);
                } else {
                    pos += 1;
                    tokens.push(Tok::Gt);
                }
            }
            other => return Err(format!("unexpected character `{other}`")),
        }
    }
    Ok(tokens)
}

fn lex_string(chars: &[char], pos: &mut usize) -> Result<String, String> {
    let quote = chars[*pos];
    *pos += 1;
    let mut out = String::new();
    while *pos < chars.len() {
        let ch = chars[*pos];
        *pos += 1;
        if ch == quote {
            return Ok(out);
        }
        if ch == '\\' {
            if *pos >= chars.len() {
                break;
            }
            let escaped = chars[*pos];
            *pos += 1;
            out.push(match escaped {
                'n' => '\n',
                't' => '\t',
                other => other,
            });
            continue;
        }
        out.push(ch);
    }
    Err("unterminated string literal".to_string())
}

struct ExprParser<'a> {
    src: &'a str,
    path: &'a str,
    tokens: Vec<Tok>,
    pos: usize,
}

impl ExprParser<'_> {
    fn parse(&mut self, depth: usize) -> Result<Expr, ConfigError> {
        let expr = self.parse_cond(depth)?;
        if let Some(token) = self.peek().cloned() {
            return Err(self.error(format!("unexpected `{}` after the expression", token.text())));
        }
        Ok(expr)
    }

    fn error(&self, problem: impl fmt::Display) -> ConfigError {
        expression_error(self.src, self.path, problem)
    }

    fn check_depth(&self, depth: usize) -> Result<(), ConfigError> {
        if depth > MAX_DEPTH {
            return Err(self.error(format!("nesting exceeds the depth limit of {MAX_DEPTH}")));
        }
        Ok(())
    }

    fn peek(&self) -> Option<&Tok> {
        self.tokens.get(self.pos)
    }

    fn bump(&mut self) -> Option<Tok> {
        let token = self.tokens.get(self.pos).cloned();
        if token.is_some() {
            self.pos += 1;
        }
        token
    }

    fn eat(&mut self, token: &Tok) -> bool {
        if self.peek() == Some(token) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, token: &Tok, what: &str) -> Result<(), ConfigError> {
        if self.eat(token) {
            return Ok(());
        }
        let found = match self.peek() {
            Some(token) => format!("`{}`", token.text()),
            None => "end of expression".to_string(),
        };
        Err(self.error(format!("expected {what}, found {found}")))
    }

    fn parse_cond(&mut self, depth: usize) -> Result<Expr, ConfigError> {
        self.check_depth(depth)?;
        let cond = self.parse_cmp(depth)?;
        if self.eat(&Tok::Question) {
            let then = self.parse_cond(depth + 1)?;
            self.expect(&Tok::Colon, "`:` to complete the ternary")?;
            let otherwise = self.parse_cond(depth + 1)?;
            return Ok(Expr::Cond {
                cond: Box::new(cond),
                then: Box::new(then),
                otherwise: Box::new(otherwise),
            });
        }
        Ok(cond)
    }

    fn parse_cmp(&mut self, depth: usize) -> Result<Expr, ConfigError> {
        self.check_depth(depth)?;
        let lhs = self.parse_sum(depth)?;
        let Some(op) = self.peek_cmp() else {
            return Ok(lhs);
        };
        self.bump();
        let rhs = self.parse_sum(depth + 1)?;
        if self.peek_cmp().is_some() {
            return Err(self.error("comparisons cannot be chained (wrap one in parentheses)"));
        }
        Ok(Expr::Cmp { op, lhs: Box::new(lhs), rhs: Box::new(rhs) })
    }

    fn peek_cmp(&self) -> Option<CmpOp> {
        match self.peek()? {
            Tok::EqEq => Some(CmpOp::Eq),
            Tok::Ne => Some(CmpOp::Ne),
            Tok::Lt => Some(CmpOp::Lt),
            Tok::Gt => Some(CmpOp::Gt),
            Tok::Le => Some(CmpOp::Le),
            Tok::Ge => Some(CmpOp::Ge),
            _ => None,
        }
    }

    fn parse_sum(&mut self, depth: usize) -> Result<Expr, ConfigError> {
        self.check_depth(depth)?;
        let mut lhs = self.parse_product(depth)?;
        loop {
            let op = match self.peek() {
                Some(Tok::Plus) => Some(BinaryOp::Add),
                Some(Tok::Minus) => Some(BinaryOp::Sub),
                _ => None,
            };
            let Some(op) = op else { break };
            self.bump();
            let rhs = self.parse_product(depth + 1)?;
            lhs = Expr::Binary { op, lhs: Box::new(lhs), rhs: Box::new(rhs) };
        }
        Ok(lhs)
    }

    fn parse_product(&mut self, depth: usize) -> Result<Expr, ConfigError> {
        self.check_depth(depth)?;
        let mut lhs = self.parse_unary(depth)?;
        loop {
            let op = match self.peek() {
                Some(Tok::Star) => Some(BinaryOp::Mul),
                Some(Tok::Slash) => Some(BinaryOp::Div),
                _ => None,
            };
            let Some(op) = op else { break };
            self.bump();
            let rhs = self.parse_unary(depth + 1)?;
            lhs = Expr::Binary { op, lhs: Box::new(lhs), rhs: Box::new(rhs) };
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self, depth: usize) -> Result<Expr, ConfigError> {
        self.check_depth(depth)?;
        if self.eat(&Tok::Minus) {
            let operand = self.parse_unary(depth + 1)?;
            // The frozen Expr node set has no unary node: `-x` is `0 - x`.
            return Ok(Expr::Binary {
                op: BinaryOp::Sub,
                lhs: Box::new(Expr::Lit(Lit::Num(0.0))),
                rhs: Box::new(operand),
            });
        }
        self.parse_primary(depth)
    }

    fn parse_primary(&mut self, depth: usize) -> Result<Expr, ConfigError> {
        self.check_depth(depth)?;
        let Some(token) = self.bump() else {
            return Err(self.error("unexpected end of expression"));
        };
        match token {
            Tok::Num(number) => Ok(Expr::Lit(Lit::Num(number))),
            Tok::True => Ok(Expr::Lit(Lit::Bool(true))),
            Tok::False => Ok(Expr::Lit(Lit::Bool(false))),
            Tok::Str(text) => parse_template(&text, self.path, false, depth + 1),
            Tok::Ident(name) => {
                if !self.eat(&Tok::Dot) {
                    if matches!(self.peek(), Some(Tok::LParen)) {
                        return Err(self
                            .error(format!("function calls are not allowed (`{name}(...)`)")));
                    }
                    return Err(self.error(format!(
                        "unknown identifier `{name}` (token refs look like `token.<name>`)"
                    )));
                }
                let Some(Tok::Ident(segment)) = self.bump() else {
                    return Err(self.error(format!("expected a token name after `{name}.`")));
                };
                if self.eat(&Tok::Dot) {
                    return Err(self.error("token refs are `token.<name>` (only one level)"));
                }
                if name != "token" {
                    return Err(self.error(format!(
                        "unknown reference namespace `{name}` (valid: token)"
                    )));
                }
                Ok(Expr::Ref(TokenRef { namespace: RefNamespace::Token, name: segment }))
            }
            Tok::LParen => {
                let inner = self.parse_cond(depth + 1)?;
                self.expect(&Tok::RParen, "`)` to close the group")?;
                Ok(inner)
            }
            other => Err(self.error(format!("unexpected `{}`", other.text()))),
        }
    }
}

// ---------------------------------------------------------------------------
// Bounded evaluation (S8)
// ---------------------------------------------------------------------------

/// A resolved token map plus the evaluator. Expressions can only read tokens
/// (v1); future module state plugs in behind the same `lookup` seam.
#[derive(Clone, Debug, Default)]
pub struct EvalContext {
    tokens: HashMap<String, TokenValue>,
}

impl EvalContext {
    pub fn new(tokens: HashMap<String, TokenValue>) -> Self {
        Self { tokens }
    }

    /// Resolves a document's token declarations (following token refs,
    /// rejecting cycles and over-deep chains).
    pub fn from_document(doc: &Document) -> Result<Self, EvalError> {
        Self::from_tokens(&doc.tokens)
    }

    /// Resolves token declarations eagerly: every token must resolve, so a
    /// broken or cyclic declaration is reported even when unused.
    pub fn from_tokens(tokens: &BTreeMap<String, Expr>) -> Result<Self, EvalError> {
        let mut resolver =
            Resolver { decls: tokens, stack: Vec::new(), resolved: HashMap::new() };
        for name in tokens.keys() {
            resolver.lookup(name, 0)?;
        }
        Ok(Self { tokens: resolver.resolved })
    }

    pub fn token(&self, name: &str) -> Option<&TokenValue> {
        self.tokens.get(name)
    }

    /// Evaluates one expression. Depth-limited and total: every failure is an
    /// [`EvalError`].
    pub fn eval(&self, expr: &Expr) -> Result<Value, EvalError> {
        eval_expr(expr, 0, &mut Resolved(&self.tokens))
    }
}

/// What an expression can read while it evaluates. The resolver implements it
/// while token declarations are being resolved; [`Resolved`] implements it for
/// a finished token map. Module state becomes another implementor later.
trait Lookup {
    fn lookup(&mut self, name: &str, depth: usize) -> Result<Value, EvalError>;
}

/// Lookup over an already-resolved token map.
struct Resolved<'a>(&'a HashMap<String, TokenValue>);

impl Lookup for Resolved<'_> {
    fn lookup(&mut self, name: &str, _depth: usize) -> Result<Value, EvalError> {
        self.0
            .get(name)
            .cloned()
            .ok_or_else(|| EvalError::UnknownToken { name: name.to_string() })
    }
}

/// Lookup while resolving declarations: detects cycles with the stack and
/// bounds the chain with [`MAX_DEPTH`].
struct Resolver<'a> {
    decls: &'a BTreeMap<String, Expr>,
    stack: Vec<String>,
    resolved: HashMap<String, TokenValue>,
}

impl Lookup for Resolver<'_> {
    fn lookup(&mut self, name: &str, depth: usize) -> Result<Value, EvalError> {
        if let Some(value) = self.resolved.get(name) {
            return Ok(value.clone());
        }
        if let Some(start) = self.stack.iter().position(|entry| entry == name) {
            let mut cycle = self.stack[start..].to_vec();
            cycle.push(name.to_string());
            return Err(EvalError::CyclicReference { cycle });
        }
        if depth > MAX_DEPTH {
            return Err(EvalError::DepthExceeded { limit: MAX_DEPTH });
        }
        let expr = self
            .decls
            .get(name)
            .cloned()
            .ok_or_else(|| EvalError::UnknownToken { name: name.to_string() })?;
        self.stack.push(name.to_string());
        let value = eval_expr(&expr, depth + 1, self);
        self.stack.pop();
        let value = value?;
        self.resolved.insert(name.to_string(), value.clone());
        Ok(value)
    }
}

fn eval_expr<L: Lookup + ?Sized>(
    expr: &Expr,
    depth: usize,
    lookup: &mut L,
) -> Result<Value, EvalError> {
    if depth > MAX_DEPTH {
        return Err(EvalError::DepthExceeded { limit: MAX_DEPTH });
    }
    match expr {
        Expr::Lit(lit) => Ok(lit.to_value()),
        Expr::Ref(token_ref) => lookup.lookup(&token_ref.name, depth),
        Expr::Binary { op, lhs, rhs } => {
            let lhs = eval_expr(lhs, depth + 1, lookup)?;
            let rhs = eval_expr(rhs, depth + 1, lookup)?;
            eval_binary(*op, lhs, rhs)
        }
        Expr::Cmp { op, lhs, rhs } => {
            let lhs = eval_expr(lhs, depth + 1, lookup)?;
            let rhs = eval_expr(rhs, depth + 1, lookup)?;
            eval_cmp(*op, lhs, rhs)
        }
        Expr::Cond { cond, then, otherwise } => match eval_expr(cond, depth + 1, lookup)? {
            Value::Bool(true) => eval_expr(then, depth + 1, lookup),
            Value::Bool(false) => eval_expr(otherwise, depth + 1, lookup),
            other => Err(EvalError::ExpectedBool { found: other.type_name() }),
        },
        Expr::Interp(parts) => {
            let mut text = String::new();
            for part in parts {
                match part {
                    InterpPart::Lit(literal) => text.push_str(literal),
                    InterpPart::Expr(expr) => {
                        text.push_str(&eval_expr(expr, depth + 1, lookup)?.render());
                    }
                }
            }
            Ok(Value::Str(text))
        }
    }
}

fn eval_binary(op: BinaryOp, lhs: Value, rhs: Value) -> Result<Value, EvalError> {
    let (lhs, rhs) = match (&lhs, &rhs) {
        (Value::Num(lhs), Value::Num(rhs)) => (*lhs, *rhs),
        _ => {
            return Err(EvalError::TypeMismatch {
                op: op.as_str(),
                lhs: lhs.type_name(),
                rhs: rhs.type_name(),
            });
        }
    };
    let value = match op {
        BinaryOp::Add => lhs + rhs,
        BinaryOp::Sub => lhs - rhs,
        BinaryOp::Mul => lhs * rhs,
        BinaryOp::Div => {
            if rhs == 0.0 {
                return Err(EvalError::DivisionByZero);
            }
            lhs / rhs
        }
    };
    if !value.is_finite() {
        return Err(EvalError::NonFinite { op: op.as_str() });
    }
    Ok(Value::Num(value))
}

fn eval_cmp(op: CmpOp, lhs: Value, rhs: Value) -> Result<Value, EvalError> {
    let ordering = match (&lhs, &rhs) {
        (Value::Num(lhs), Value::Num(rhs)) => lhs.partial_cmp(rhs),
        (Value::Str(lhs), Value::Str(rhs)) => Some(lhs.cmp(rhs)),
        (Value::Bool(lhs), Value::Bool(rhs)) => Some(lhs.cmp(rhs)),
        (Value::Color(lhs), Value::Color(rhs)) => Some(lhs.to_hex().cmp(&rhs.to_hex())),
        _ => {
            return Err(EvalError::TypeMismatch {
                op: op.as_str(),
                lhs: lhs.type_name(),
                rhs: rhs.type_name(),
            });
        }
    };
    let result = match op {
        CmpOp::Eq => lhs == rhs,
        CmpOp::Ne => lhs != rhs,
        CmpOp::Lt => ordering == Some(std::cmp::Ordering::Less),
        CmpOp::Gt => ordering == Some(std::cmp::Ordering::Greater),
        CmpOp::Le => matches!(ordering, Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)),
        CmpOp::Ge => {
            matches!(ordering, Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal))
        }
    };
    Ok(Value::Bool(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn behavior_auto_hide_parses_and_defaults_off() {
        let doc = Document::parse("[behavior]\nauto_hide = true\n").expect("valid");
        assert!(doc.behavior.auto_hide);
        // Default is off (the bar never hides unasked).
        assert!(!Document::parse("[bar]\nheight = 40\n").expect("valid").behavior.auto_hide);
        // Unknown keys and non-bools are config errors, not silently ignored.
        assert!(Document::parse("[behavior]\nnope = true\n").is_err());
        assert!(Document::parse("[behavior]\nauto_hide = 3\n").is_err());
    }

    #[test]
    fn behavior_click_switch_parses_and_defaults_on() {
        let doc =
            Document::parse("[behavior]\nworkspace_click_switch = false\n").expect("valid");
        assert!(!doc.behavior.workspace_click_switch);
        // Default is on: chips respond to clicks unless opted out.
        assert!(
            Document::parse("[bar]\nheight = 40\n")
                .expect("valid")
                .behavior
                .workspace_click_switch
        );
        // Non-bools and unknown keys stay config errors.
        assert!(Document::parse("[behavior]\nworkspace_click_switch = 1\n").is_err());
        assert!(Document::parse("[behavior]\nnope = true\n").is_err());
    }

    #[test]
    fn output_tables_parse_and_default_enabled() {
        let doc = Document::parse(
            "[output.\"HDMI-A-2\"]\nenabled = false\n\n[output.\"DP-2\"]\nenabled = true\n",
        )
        .expect("valid");
        assert!(!doc.outputs["HDMI-A-2"].enabled);
        assert!(doc.outputs["DP-2"].enabled);
        // An output not mentioned in the config: bar enabled (the default).
        assert!(!doc.outputs.contains_key("DP-3"));
        assert!(Document::parse("[output.\"X\"]\nnope = 1\n").is_err());
        assert!(Document::parse("[output]\nHDMI = 3\n").is_err());
    }

    const TOKENS: &str = r##"
[tokens]
bg = "#1a1b26"
fg = "#c0caf5"
accent = 7
on = true
off = false
label = "hi"
"##;

    fn parse_ok(src: &str) -> Document {
        Document::parse(src).unwrap_or_else(|err| panic!("expected `{src}` to parse, got: {err}"))
    }

    fn parse_err(src: &str) -> ConfigError {
        match Document::parse(src) {
            Ok(doc) => panic!("expected `{src}` to be rejected, parsed: {doc:?}"),
            Err(err) => err,
        }
    }

    fn eval_with(tokens: &str, expr_src: &str) -> Result<Value, EvalError> {
        let doc = parse_ok(tokens);
        let ctx = EvalContext::from_document(&doc).expect("tokens resolve");
        let expr = parse_template(expr_src, "test", false, 1).expect("expression parses");
        ctx.eval(&expr)
    }

    fn eval(expr_src: &str) -> Result<Value, EvalError> {
        eval_with(TOKENS, expr_src)
    }

    // -- T1: TOML semantic model -------------------------------------------

    const FULL: &str = r##"
[tokens]
bg = "#1a1b26"
fg = "#c0caf5"
accent = 7
font = "Noto Sans"
rounded = true

[module.workspaces]
type = "workspaces"
count = 4

[module.clock]
type = "clock"
format = "%H:%M"
padding = "${token.accent * 2}"

[module.focus]
type = "focused_app"
hide_empty = true

[bar]
height = 44
gap = 8
bg = "${token.bg}"

[bar.style]
radius = 15

[[slot]]
modules = ["workspaces"]

[[slot]]
modules = ["clock", "focus"]

[notifications]
enabled = true
"##;

    #[test]
    fn parses_the_full_document_into_a_typed_ast() {
        let doc = parse_ok(FULL);

        assert_eq!(doc.tokens.len(), 5);
        assert_eq!(doc.tokens["bg"], Expr::Lit(Lit::Color(Color::rgba(26, 27, 38, 255))));
        assert_eq!(doc.tokens["accent"], Expr::Lit(Lit::Num(7.0)));
        assert_eq!(doc.tokens["font"], Expr::Lit(Lit::Str("Noto Sans".into())));
        assert_eq!(doc.tokens["rounded"], Expr::Lit(Lit::Bool(true)));

        assert_eq!(doc.modules.len(), 3);
        assert_eq!(doc.modules["workspaces"].kind, ModuleKind::Workspaces);
        assert_eq!(doc.modules["clock"].kind, ModuleKind::Clock);
        assert_eq!(doc.modules["focus"].kind, ModuleKind::FocusedApp);
        assert_eq!(doc.modules["clock"].params["format"], Expr::Lit(Lit::Str("%H:%M".into())));
        assert!(matches!(
            doc.modules["clock"].params["padding"],
            Expr::Binary { op: BinaryOp::Mul, .. }
        ));

        assert_eq!(
            doc.slots,
            vec![
                Slot { modules: vec!["workspaces".into()] },
                Slot { modules: vec!["clock".into(), "focus".into()] },
            ]
        );

        assert_eq!(doc.bar.height, 44);
        assert_eq!(doc.bar.gap, 8);
        assert_eq!(doc.bar.style.len(), 2);
        assert_eq!(doc.bar.style["radius"], Expr::Lit(Lit::Num(15.0)));
        assert!(matches!(doc.bar.style["bg"], Expr::Ref(_)));
        assert_eq!(doc.notifications, NotificationsConfig { enabled: true });
    }

    #[test]
    fn empty_config_uses_defaults() {
        let doc = parse_ok("");
        assert_eq!(doc.bar.height, 40);
        assert_eq!(doc.bar.gap, 10);
        assert!(doc.bar.style.is_empty());
        assert!(doc.tokens.is_empty());
        assert!(doc.modules.is_empty());
        assert!(doc.slots.is_empty());
        assert_eq!(doc.notifications, NotificationsConfig::default());
        assert!(!doc.notifications.enabled);
    }

    #[test]
    fn module_params_can_be_token_refs_and_expressions() {
        let doc = parse_ok(
            "[tokens]\ngap = 4\n[module.clock]\ntype = \"clock\"\nmargin = \"${token.gap}\"\n\
             padding = \"${token.gap * 2 + 1}\"\nlabel = \"t ${token.gap}\"\n",
        );
        assert!(matches!(doc.modules["clock"].params["margin"], Expr::Ref(_)));
        assert!(matches!(doc.modules["clock"].params["padding"], Expr::Binary { .. }));
        assert!(matches!(doc.modules["clock"].params["label"], Expr::Interp(_)));
    }

    #[test]
    fn module_param_helper_evaluates() {
        let doc = parse_ok(
            "[tokens]\ngap = 4\n[module.clock]\ntype = \"clock\"\npadding = \"${token.gap * 2}\"\n",
        );
        let ctx = EvalContext::from_document(&doc).unwrap();
        assert_eq!(doc.modules["clock"].param(&ctx, "padding").unwrap(), Some(Value::Num(8.0)));
        assert_eq!(doc.modules["clock"].param(&ctx, "missing").unwrap(), None);
    }

    #[test]
    fn valid_hex_forms() {
        let doc = parse_ok(
            "[tokens]\na = \"#abc\"\nb = \"#1a1b26\"\nc = \"#1A1B26FF\"\nd = \"#1a1b2680\"\n",
        );
        assert_eq!(doc.tokens["a"], Expr::Lit(Lit::Color(Color::rgba(0xaa, 0xbb, 0xcc, 255))));
        assert_eq!(doc.tokens["b"], Expr::Lit(Lit::Color(Color::rgba(0x1a, 0x1b, 0x26, 255))));
        assert_eq!(doc.tokens["c"], Expr::Lit(Lit::Color(Color::rgba(0x1a, 0x1b, 0x26, 255))));
        assert_eq!(doc.tokens["d"], Expr::Lit(Lit::Color(Color::rgba(0x1a, 0x1b, 0x26, 0x80))));
        assert_eq!(Color::rgba(0x1a, 0x1b, 0x26, 0x80).to_hex(), "#1a1b2680");
        assert_eq!(Color::rgb(0x1a, 0x1b, 0x26).to_hex(), "#1a1b26");
    }

    #[test]
    fn non_hash_token_strings_stay_strings() {
        let doc = parse_ok("[tokens]\nfont = \"Noto Sans\"\n");
        assert_eq!(doc.tokens["font"], Expr::Lit(Lit::Str("Noto Sans".into())));
    }

    #[test]
    fn unknown_module_type_lists_valid_types() {
        let err = parse_err("[module.clock]\ntype = \"analog\"\n");
        assert!(err.problem.contains("unknown type `analog`"), "{err}");
        assert!(err.problem.contains("workspaces, clock, focused_app"), "{err}");
        assert_eq!(err.path.as_deref(), Some("module.clock.type"));
    }

    #[test]
    fn tray_module_type_and_params_are_accepted() {
        let doc = parse_ok(
            "[module.tray]\ntype = \"tray\"\nicon_size = 20\n\n[[slot]]\nmodules = [\"tray\"]\n",
        );
        assert_eq!(doc.modules["tray"].kind, ModuleKind::Tray);
        assert_eq!(doc.modules["tray"].params["icon_size"], Expr::Lit(Lit::Num(20.0)));
        assert_eq!(doc.slots, vec![Slot { modules: vec!["tray".into()] }]);
    }

    #[test]
    fn media_module_type_is_accepted_and_gated_by_slots() {
        // F11 S2: `media` parses like any module type; `uses_kind` follows
        // the F10 S5 contract — usage is the contract, so a declared but
        // never-slotted media module must not spawn backend work.
        let doc = parse_ok(
            "[module.clock]\ntype = \"clock\"\n[module.media]\ntype = \"media\"\n\n\
             [[slot]]\nmodules = [\"clock\"]\n",
        );
        assert_eq!(doc.modules["media"].kind, ModuleKind::Media);
        assert!(!doc.uses_kind(ModuleKind::Media), "declared alone is not used");

        let doc = parse_ok(
            "[module.clock]\ntype = \"clock\"\n[module.media]\ntype = \"media\"\n\n\
             [[slot]]\nmodules = [\"media\", \"clock\"]\n",
        );
        assert!(doc.uses_kind(ModuleKind::Media), "slotted means used");
    }

    #[test]
    fn audio_module_type_is_accepted() {
        let doc = parse_ok(
            "[module.audio]\ntype = \"audio\"\n\n[[slot]]\nmodules = [\"audio\"]\n",
        );
        assert_eq!(doc.modules["audio"].kind, ModuleKind::Audio);
        assert_eq!(doc.slots, vec![Slot { modules: vec!["audio".into()] }]);
    }

    #[test]
    fn uses_kind_reports_actual_slot_usage() {
        // Declared but never slotted: no usage, so no backend work (F10
        // gates the backend on slots, not declarations).
        let declared = parse_ok(
            "[module.clock]\ntype = \"clock\"\n[module.audio]\ntype = \"audio\"\n\n\
             [[slot]]\nmodules = [\"clock\"]\n",
        );
        assert!(declared.uses_kind(ModuleKind::Clock));
        assert!(!declared.uses_kind(ModuleKind::Audio));

        // Slotted: usage.
        let slotted = parse_ok(
            "[module.audio]\ntype = \"audio\"\n\n[[slot]]\nmodules = [\"audio\"]\n",
        );
        assert!(slotted.uses_kind(ModuleKind::Audio));
        assert!(!slotted.uses_kind(ModuleKind::Tray));
    }

    #[test]
    fn uses_kind_counts_enabled_rail_modules() {
        // F15 T4: a rail-only composition needs its backends exactly like
        // a slotted one — the rail's speaker/mic/note draw real state.
        let doc = parse_ok(
            "[module.audio]\ntype = \"audio\"\n\n[desktop]\nenabled = true\n\n\
             [[desktop.rail.group]]\nname = \"system\"\nmodules = [\"audio\"]\n",
        );
        assert!(doc.uses_kind(ModuleKind::Audio), "an enabled rail group counts");
        assert!(!doc.uses_kind(ModuleKind::Tray), "uncomposed kinds stay false");
    }

    #[test]
    fn uses_kind_ignores_rail_groups_while_the_desktop_is_disabled() {
        // The horizontal path is preserved: a disabled profile's rail
        // renders nothing, so it spawns nothing — even when the same
        // composition would count under `enabled = true`.
        let doc = parse_ok(
            "[module.clock]\ntype = \"clock\"\n[module.audio]\ntype = \"audio\"\n\n\
             [[slot]]\nmodules = [\"clock\"]\n\n[desktop]\n\n\
             [[desktop.rail.group]]\nname = \"system\"\nmodules = [\"audio\"]\n",
        );
        assert!(!doc.uses_kind(ModuleKind::Audio), "disabled rail spawns nothing");
        assert!(doc.uses_kind(ModuleKind::Clock), "slots keep deciding alone");
    }

    #[test]
    fn module_without_type_is_rejected() {
        let err = parse_err("[module.clock]\nformat = \"%H:%M\"\n");
        assert!(err.problem.contains("missing `type`"), "{err}");
        assert!(err.problem.contains("clock"), "{err}");
    }

    #[test]
    fn module_type_must_be_a_string() {
        let err = parse_err("[module.clock]\ntype = 3\n");
        assert!(err.problem.contains("`type` must be a string"), "{err}");
    }

    #[test]
    fn slot_must_reference_declared_modules() {
        let err =
            parse_err("[module.clock]\ntype = \"clock\"\n\n[[slot]]\nmodules = [\"clock\", \"ghost\"]\n");
        assert!(err.problem.contains("unknown module `ghost`"), "{err}");
        assert!(err.problem.contains("declared modules: clock"), "{err}");
        assert_eq!(err.path.as_deref(), Some("slot[0].modules"));
    }

    #[test]
    fn slot_must_be_an_array_of_tables() {
        let err = parse_err("[slot]\nmodules = []\n");
        assert!(err.problem.contains("[[slot]]"), "{err}");
    }

    #[test]
    fn slot_requires_modules() {
        let err = parse_err("[[slot]]\n");
        assert!(err.problem.contains("missing `modules`"), "{err}");
    }

    #[test]
    fn slot_rejects_unknown_keys() {
        let err = parse_err("[[slot]]\nmodule = [\"x\"]\n");
        assert!(err.problem.contains("unknown slot key `module`"), "{err}");
    }

    #[test]
    fn invalid_hex_token_is_rejected() {
        let err = parse_err("[tokens]\nbg = \"#zzz\"\n");
        assert!(err.problem.contains("#zzz"), "{err}");
        assert!(err.problem.contains("hex"), "{err}");
        assert_eq!(err.path.as_deref(), Some("tokens.bg"));
    }

    #[test]
    fn short_hex_token_is_rejected() {
        let err = parse_err("[tokens]\nbg = \"#12345\"\n");
        assert!(err.problem.contains("hex"), "{err}");
    }

    #[test]
    fn token_values_must_be_scalars() {
        let err = parse_err("[tokens]\nx = [1, 2]\n");
        assert!(err.problem.contains("unsupported value type"), "{err}");
    }

    #[test]
    fn unknown_top_level_key_is_rejected() {
        let err = parse_err("tokns = {}\n");
        assert!(err.problem.contains("unknown top-level key `tokns`"), "{err}");
        assert!(err.problem.contains("tokens, module, slot, bar"), "{err}");
    }

    #[test]
    fn notifications_table_parses_into_the_document() {
        let doc = parse_ok("[notifications]\nenabled = true\n");
        assert!(doc.notifications.enabled);

        let doc = parse_ok("[notifications]\nenabled = false\n");
        assert!(!doc.notifications.enabled);
    }

    #[test]
    fn the_dashboard_table_parses_and_defaults_honestly() {
        // Absent table: weather on (city = timezone fallback), bongo on.
        let doc = parse_ok("[bar]\nheight = 40\n");
        assert!(doc.dashboard.weather);
        assert_eq!(doc.dashboard.weather_city, None);
        assert!(doc.dashboard.bongo_cat);

        // Explicit values land as written.
        let doc = parse_ok(
            "[dashboard]\nweather = false\nweather_city = \"Lima\"\nbongo_cat = false\n",
        );
        assert!(!doc.dashboard.weather);
        assert_eq!(doc.dashboard.weather_city.as_deref(), Some("Lima"));
        assert!(!doc.dashboard.bongo_cat);

        // Wrong types are path-attributed errors, never silent defaults.
        let err = parse_err("[dashboard]\nweather = \"yes\"\n");
        assert!(err.problem.contains("boolean"), "{err}");
        assert_eq!(err.path.as_deref(), Some("dashboard.weather"));
        let err = parse_err("[dashboard]\nweather_city = 5\n");
        assert_eq!(err.path.as_deref(), Some("dashboard.weather_city"));
        // Unknown keys name the valid set.
        let err = parse_err("[dashboard]\nbongo = true\n");
        assert!(err.problem.contains("bongo_cat"), "{err}");
    }

    #[test]
    fn absent_notifications_table_defaults_to_disabled() {
        let doc = parse_ok("[bar]\nheight = 40\n");
        assert_eq!(doc.notifications, NotificationsConfig::default());
        assert!(!doc.notifications.enabled);
    }

    #[test]
    fn notifications_rejects_unknown_keys() {
        let err = parse_err("[notifications]\nenabled = true\nunknown = 1\n");
        assert!(err.problem.contains("unknown notifications key `unknown`"), "{err}");
        assert!(err.problem.contains("valid: enabled"), "{err}");
        assert_eq!(err.path.as_deref(), Some("notifications.unknown"));
    }

    #[test]
    fn notifications_enabled_must_be_a_bool() {
        let err = parse_err("[notifications]\nenabled = \"yes\"\n");
        assert!(err.problem.contains("`enabled` must be a boolean"), "{err}");
        assert!(err.problem.contains("string"), "{err}");
        assert_eq!(err.path.as_deref(), Some("notifications.enabled"));
    }

    #[test]
    fn notifications_must_be_a_table() {
        let err = parse_err("notifications = 3\n");
        assert!(err.problem.contains("`notifications` must be a table"), "{err}");
        assert_eq!(err.path.as_deref(), Some("notifications"));
    }

    #[test]
    fn bar_height_must_be_an_integer() {
        let err = parse_err("[bar]\nheight = \"40\"\n");
        assert!(err.problem.contains("must be an integer"), "{err}");
        assert_eq!(err.path.as_deref(), Some("bar.height"));
    }

    #[test]
    fn toml_syntax_error_carries_line_and_column() {
        let err = parse_err("[tokens]\na = 1\nb = @\n");
        assert!(err.problem.contains("invalid TOML"), "{err}");
        assert_eq!(err.line, Some(3));
        assert!(err.column.is_some());
        assert!(err.to_string().contains("line 3"), "{err}");
    }

    #[test]
    fn rejected_config_leaves_no_state() {
        let bad = "[module.clock]\ntype = \"nope\"\n";
        assert!(Document::parse(bad).is_err());
        // Pure function: the failure is returned by value, nothing is kept, and
        // the same input fails the same way twice (no hidden cache).
        assert_eq!(Document::parse(bad).unwrap_err(), Document::parse(bad).unwrap_err());
        // A following good parse starts from a clean default document.
        let doc = parse_ok("[bar]\nheight = 50\n");
        assert_eq!(doc.bar.height, 50);
        assert!(doc.modules.is_empty());
        assert!(doc.tokens.is_empty());
    }

    // -- T2: bounded expression evaluator ----------------------------------

    #[test]
    fn eval_token_ref() {
        assert_eq!(eval("${token.bg}").unwrap(), Value::Color(Color::rgba(26, 27, 38, 255)));
        assert_eq!(eval("${token.label}").unwrap(), Value::Str("hi".into()));
    }

    #[test]
    fn token_refs_inside_tokens_resolve() {
        let doc = parse_ok("[tokens]\nbase = \"#1a1b26\"\nbg = \"${token.base}\"\n");
        let ctx = EvalContext::from_document(&doc).unwrap();
        assert_eq!(ctx.token("bg"), Some(&Value::Color(Color::rgba(26, 27, 38, 255))));
    }

    #[test]
    fn eval_literals() {
        assert_eq!(eval("${42}").unwrap(), Value::Num(42.0));
        assert_eq!(eval("${1.5}").unwrap(), Value::Num(1.5));
        assert_eq!(eval("${true}").unwrap(), Value::Bool(true));
        assert_eq!(eval("${false}").unwrap(), Value::Bool(false));
        assert_eq!(eval("${'quoted'}").unwrap(), Value::Str("quoted".into()));
        assert_eq!(eval("plain").unwrap(), Value::Str("plain".into()));
    }

    #[test]
    fn eval_arithmetic_precedence() {
        assert_eq!(eval("${1 + 2 * 3}").unwrap(), Value::Num(7.0));
        assert_eq!(eval("${(1 + 2) * 3}").unwrap(), Value::Num(9.0));
        assert_eq!(eval("${10 - 4}").unwrap(), Value::Num(6.0));
        assert_eq!(eval("${10 / 4}").unwrap(), Value::Num(2.5));
        assert_eq!(eval("${-3 + 1}").unwrap(), Value::Num(-2.0));
        assert_eq!(eval("${2 * -3}").unwrap(), Value::Num(-6.0));
    }

    #[test]
    fn eval_comparisons() {
        let cases = [
            ("${1 < 2}", true),
            ("${2 <= 2}", true),
            ("${2 > 3}", false),
            ("${3 >= 3}", true),
            ("${1 == 1}", true),
            ("${1 != 1}", false),
            ("${\"a\" < \"b\"}", true),
            ("${token.on == true}", true),
            ("${token.bg == token.bg}", true),
        ];
        for (src, expected) in cases {
            assert_eq!(eval(src).unwrap(), Value::Bool(expected), "{src}");
        }
    }

    #[test]
    fn eval_ternary() {
        assert_eq!(eval("${token.on ? \"yes\" : \"no\"}").unwrap(), Value::Str("yes".into()));
        assert_eq!(eval("${token.off ? \"yes\" : \"no\"}").unwrap(), Value::Str("no".into()));
        assert_eq!(eval("${1 < 2 ? 1 < 3 ? 10 : 20 : 30}").unwrap(), Value::Num(10.0));
    }

    #[test]
    fn eval_cond_only_takes_one_branch() {
        // The untaken branch is never evaluated, so its division never runs.
        assert_eq!(eval("${true ? 1 : 1 / 0}").unwrap(), Value::Num(1.0));
    }

    #[test]
    fn eval_interpolation() {
        assert_eq!(eval("x ${1 + 1} y").unwrap(), Value::Str("x 2 y".into()));
        assert_eq!(
            eval("${token.bg} on ${token.on}").unwrap(),
            Value::Str("#1a1b26 on true".into())
        );
        assert_eq!(eval("n=${token.accent / 2}").unwrap(), Value::Str("n=3.5".into()));
    }

    #[test]
    fn eval_division_by_zero_is_an_error() {
        assert_eq!(eval("${1 / 0}").unwrap_err(), EvalError::DivisionByZero);
        assert_eq!(eval("${1 / (2 - 2)}").unwrap_err(), EvalError::DivisionByZero);
    }

    #[test]
    fn eval_unknown_token() {
        assert_eq!(
            eval("${token.missing}").unwrap_err(),
            EvalError::UnknownToken { name: "missing".into() }
        );
    }

    #[test]
    fn eval_type_mismatch() {
        assert!(matches!(eval("${\"a\" - 1}").unwrap_err(), EvalError::TypeMismatch { op: "-", .. }));
        assert!(matches!(eval("${1 < \"a\"}").unwrap_err(), EvalError::TypeMismatch { op: "<", .. }));
        assert!(matches!(eval("${1 == \"1\"}").unwrap_err(), EvalError::TypeMismatch { op: "==", .. }));
    }

    #[test]
    fn eval_non_bool_condition() {
        assert_eq!(eval("${1 ? 2 : 3}").unwrap_err(), EvalError::ExpectedBool { found: "number" });
    }

    #[test]
    fn eval_overflow_is_an_error() {
        let big = format!("1{}", "0".repeat(308));
        let src = format!("${{{big} * {big}}}");
        assert!(matches!(eval(&src).unwrap_err(), EvalError::NonFinite { op: "*" }));
    }

    #[test]
    fn eval_depth_cap_on_hand_built_ast() {
        let mut expr = Expr::Lit(Lit::Num(1.0));
        for _ in 0..MAX_DEPTH + 4 {
            expr = Expr::Binary {
                op: BinaryOp::Add,
                lhs: Box::new(expr),
                rhs: Box::new(Expr::Lit(Lit::Num(1.0))),
            };
        }
        let ctx = EvalContext::new(HashMap::new());
        assert_eq!(ctx.eval(&expr).unwrap_err(), EvalError::DepthExceeded { limit: MAX_DEPTH });
    }

    #[test]
    fn parse_accepts_moderate_nesting() {
        assert_eq!(eval("${((((1 + 1))))}").unwrap(), Value::Num(2.0));
    }

    #[test]
    fn parse_rejects_deep_nesting() {
        let nested = format!("${{{}}}", "(".repeat(MAX_DEPTH + 1) + "1" + &")".repeat(MAX_DEPTH + 1));
        let err = parse_err(&format!("[tokens]\nx = \"{nested}\"\n"));
        assert!(err.problem.contains("depth limit"), "{err}");
    }

    #[test]
    fn eval_cyclic_token_refs_error_instead_of_hanging() {
        let doc =
            parse_ok("[tokens]\na = \"${token.b}\"\nb = \"${token.c}\"\nc = \"${token.a}\"\n");
        let err = EvalContext::from_document(&doc).unwrap_err();
        assert_eq!(
            err,
            EvalError::CyclicReference {
                cycle: vec!["a".into(), "b".into(), "c".into(), "a".into()]
            }
        );
        assert!(err.to_string().contains("a -> b -> c -> a"), "{err}");
        // A second attempt fails the same way: nothing was cached by the failure.
        assert_eq!(EvalContext::from_document(&doc).unwrap_err(), err);
    }

    #[test]
    fn eval_self_referential_token() {
        let doc = parse_ok("[tokens]\na = \"${token.a}\"\n");
        assert_eq!(
            EvalContext::from_document(&doc).unwrap_err(),
            EvalError::CyclicReference { cycle: vec!["a".into(), "a".into()] }
        );
    }

    #[test]
    fn eval_token_chain_resolves() {
        let doc = parse_ok("[tokens]\na = \"${token.b}\"\nb = \"${token.c}\"\nc = 3\n");
        let ctx = EvalContext::from_document(&doc).unwrap();
        assert_eq!(ctx.token("a"), Some(&Value::Num(3.0)));
    }

    #[test]
    fn eval_long_token_chain_hits_the_depth_cap() {
        let count = MAX_DEPTH * 2;
        let mut src = String::from("[tokens]\n");
        for index in 0..count {
            if index + 1 < count {
                src.push_str(&format!("t{index} = \"${{token.t{}}}\"\n", index + 1));
            } else {
                src.push_str(&format!("t{index} = 1\n"));
            }
        }
        let doc = parse_ok(&src);
        assert_eq!(
            EvalContext::from_document(&doc).unwrap_err(),
            EvalError::DepthExceeded { limit: MAX_DEPTH }
        );
    }

    #[test]
    fn failed_evaluation_keeps_the_context_unchanged() {
        let doc = parse_ok("[tokens]\na = 1\nb = \"${token.a + 1}\"\n");
        let ctx = EvalContext::from_document(&doc).unwrap();
        let missing = parse_template("${token.missing}", "test", false, 1).unwrap();
        assert!(ctx.eval(&missing).is_err());
        assert!(ctx.token("missing").is_none());
        let b = parse_template("${token.b}", "test", false, 1).unwrap();
        assert_eq!(ctx.eval(&b).unwrap(), Value::Num(2.0));
    }

    // -- Rejected expression syntax ----------------------------------------

    #[test]
    fn parse_rejects_function_calls() {
        let err = parse_err("[tokens]\nx = \"${len(1)}\"\n");
        assert!(err.problem.contains("function calls are not allowed"), "{err}");
    }

    #[test]
    fn parse_rejects_unknown_namespace() {
        let err = parse_err("[tokens]\nx = \"${module.foo}\"\n");
        assert!(err.problem.contains("unknown reference namespace `module`"), "{err}");
        assert!(err.problem.contains("valid: token"), "{err}");
    }

    #[test]
    fn parse_rejects_unknown_identifier() {
        let err = parse_err("[tokens]\nx = \"${bg}\"\n");
        assert!(err.problem.contains("unknown identifier `bg`"), "{err}");
    }

    #[test]
    fn parse_rejects_unterminated_interpolation() {
        let err = parse_err("[tokens]\nx = \"${token.bg\"\n");
        assert!(err.problem.contains("unterminated"), "{err}");
    }

    #[test]
    fn parse_rejects_empty_interpolation() {
        let err = parse_err("[tokens]\nx = \"${}\"\n");
        assert!(err.problem.contains("unexpected end of expression"), "{err}");
    }

    #[test]
    fn parse_rejects_chained_comparisons() {
        let err = parse_err("[tokens]\nx = \"${1 < 2 < 3}\"\n");
        assert!(err.problem.contains("cannot be chained"), "{err}");
    }

    #[test]
    fn parse_rejects_unbalanced_parens() {
        let err = parse_err("[tokens]\nx = \"${(1 + 2}\"\n");
        assert!(err.problem.contains("expected `)`"), "{err}");
    }

    #[test]
    fn parse_rejects_bad_operator() {
        let err = parse_err("[tokens]\nx = \"${1 = 2}\"\n");
        assert!(err.problem.contains("comparisons use `==`"), "{err}");
    }

    #[test]
    fn interpolation_handles_braces_inside_strings() {
        assert_eq!(
            eval("${\"a\" == \"a\" ? \"x}y\" : \"z\"}").unwrap(),
            Value::Str("x}y".into())
        );
        assert_eq!(eval("pre ${1 + 1} post").unwrap(), Value::Str("pre 2 post".into()));
    }

    // ---------------------------------------------------------------
    // F15 T1: the optional `[desktop]` table (framed desktop profile)
    // ---------------------------------------------------------------

    #[test]
    fn desktop_table_parses_as_a_valid_top_level_table() {
        // The table is optional and generic: the same knobs under any
        // palette; the absent-table default is covered in the desktop
        // module tests.
        Document::parse("[desktop]\nenabled = true\n")
            .expect("[desktop] is a valid table");
    }

    #[test]
    fn desktop_rejects_unknown_keys_by_path() {
        let err = Document::parse("[desktop]\nnope = true\n")
            .expect_err("unknown desktop keys are errors, not silently ignored");
        assert_eq!(err.path.as_deref(), Some("desktop.nope"), "{err:?}");
    }

    #[test]
    fn desktop_knob_bounds_are_reported_with_paths() {
        for (src, path) in [
            ("[desktop.rail]\nwidth = 999\n", "desktop.rail.width"),
            ("[desktop.rail]\nwidth = 10\n", "desktop.rail.width"),
            ("[desktop.frame]\nborder = 99\n", "desktop.frame.border"),
            ("[desktop.frame]\nscreen_radius = 999\n", "desktop.frame.screen_radius"),
            ("[desktop.frame]\ndrawer_radius = 999\n", "desktop.frame.drawer_radius"),
            ("[desktop.motion]\nopen_ms = 5000\n", "desktop.motion.open_ms"),
            ("[desktop.motion]\nclose_ms = 5000\n", "desktop.motion.close_ms"),
            ("[desktop.motion]\nleave_ms = 5000\n", "desktop.motion.leave_ms"),
        ] {
            let err = Document::parse(src)
                .expect_err("out-of-range desktop knobs must be rejected");
            assert_eq!(err.path.as_deref(), Some(path), "for {src:?}: {err:?}");
        }
    }

    #[test]
    fn desktop_rail_groups_must_reference_declared_modules() {
        let err = Document::parse(
            "[desktop]\nenabled = true\n[[desktop.rail.group]]\nname = \"top\"\nmodules = [\"ghost\"]\n",
        )
        .expect_err("rail groups may only compose declared modules");
        assert!(err.problem.contains("ghost"), "{err:?}");
    }

    #[test]
    fn caelestia_ink_preset_parses_as_a_whole_document() {
        let doc = Document::parse(include_str!("caelestia_ink.toml"))
            .expect("the Caelestia Ink preset parses as one document");
        assert!(doc.desktop.enabled, "the preset enables the desktop profile");
    }

    #[test]
    fn absent_desktop_table_defaults_to_the_disabled_horizontal_profile() {
        // The F15 contract: no [desktop] table means the unchanged
        // horizontal bar — the default profile is disabled and carries no
        // groups.
        let doc = Document::parse("[bar]\nheight = 40\n").expect("valid");
        assert_eq!(doc.desktop, DesktopConfig::default());
        assert!(!doc.desktop.enabled);
        assert!(doc.desktop.rail.groups.is_empty());
    }
}
