use std::{
    collections::BTreeMap,
    env, fmt, fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use ratatui::style::Color;
use serde::Deserialize;

static CONFIG_WRITE_COUNTER: AtomicUsize = AtomicUsize::new(0);

const DEFAULT_CONFIG_TEMPLATE: &str = "# p2pmux local configuration\n#\n# display_name is visible to peers.\n# display_name = \"your-name\"\n#\n# Telemetry is not configured here. It is one file and one command, so that\n# revoking it is one thing to delete rather than a key to find:\n#   p2pmux telemetry show    print the exact line this machine would send\n#   p2pmux telemetry off     stop sending it\n# The answer lives beside this file, in telemetry.json.\n\n# UI chrome is local to this client and is never shared with session peers.\n[ui]\n# Draw the panes nobody is reading dimmed, so a glance finds the one you are in.\n# Off by default: how faint SGR 2 renders is your terminal's choice, not ours.\n# The pane under the pointer, one scrolled back, one a peer is driving and one\n# whose agent wants you are never dimmed -- those are panes somebody is reading.\n# dim_unfocused_panes = false\n#\n# Let a program in a pane on this machine, such as an editor, put text on your clipboard (OSC 52).\n# Off by default: a file you print can do it too. Reading the clipboard is never allowed.\n# program_clipboard = false\n\n[ui.theme]\n# Named colors: black, red, green, yellow, blue, magenta, cyan, white, gray, dark_gray, light_red, light_green, light_yellow, light_blue, light_magenta, light_cyan\n# Hex colors: #RRGGBB\n#\n# footer_background = \"#1e1e1e\"\n# footer_muted = \"white\"\n# footer_accent = \"#dc322f\"\n# footer_orange = \"#ff7846\"\n# tab_active_background = \"#dc322f\"\n# tab_foreground = \"white\"\n# tab_separator = \"dark_gray\"\n# copy_feedback_accent = \"#ff4500\"\n# agent_overlay_chrome = \"#ff4500\"\n# agent_overlay_selected_background = \"#2a2a2a\"\n# agent_overlay_muted = \"#919db4\"\n# agent_overlay_warm = \"#ffb84d\"\n# agent_overlay_attention = \"#ffb000\"\n# agent_overlay_error = \"#dc322f\"\n# agent_overlay_foreground = \"white\"\n# agent_overlay_secondary = \"gray\"\n# pane_border_free_focused = \"white\"\n# pane_border_unknown_focused = \"yellow\"\n# pane_border_chord_focused = \"#ff1a1a\"\n# pane_border_hovered = \"gray\"\n# pane_border_idle = \"dark_gray\"\n# pane_border_remote_control = \"#ff4500\"\n#\n# One color per member, in join order, identifying who is watching which tab and pane,\n# and coloring the border of any pane that member is driving.\n# List up to 8; the slots you leave out keep their built-in color.\n# member_colors = [\"#ff6a13\", \"#7ed67e\", \"#f06292\", \"#7986cb\", \"#4db6ac\", \"#ba68c8\", \"#c0ca33\", \"#90a4ae\"]\n";

#[derive(Debug)]
pub enum ConfigError {
    MissingHome,
    InvalidName(&'static str),
    Io(io::Error),
    Parse(toml::de::Error),
    /// Something wrong with the config file at this path.
    File(PathBuf, Box<ConfigError>),
}

impl ConfigError {
    /// Name the file the problem is in, which is the first thing to know about it.
    fn in_file(self, path: &Path) -> Self {
        Self::File(path.to_owned(), Box::new(self))
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingHome => f.write_str("could not resolve config directory"),
            Self::InvalidName(message) => f.write_str(message),
            Self::Io(error) => error.fmt(f),
            Self::Parse(error) => error.fmt(f),
            Self::File(path, error) => write!(f, "{}: {error}", path.display()),
        }
    }
}

impl std::error::Error for ConfigError {}

impl From<io::Error> for ConfigError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config {
    pub display_name: Option<String>,
    pub ui: UiConfig,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UiConfig {
    pub theme: UiTheme,
    /// Whether panes nobody is reading are drawn dimmed.
    ///
    /// Off by default, and opt-in is what every mature implementation of this
    /// ships: kitty's `inactive_text_alpha` is 1.0, tmux leaves
    /// `window-active-style` unset, Neovim leaves `NormalNC` unstyled. The
    /// reason is the same in all four places. Reduced intensity is SGR 2, whose
    /// strength belongs to the terminal and not to us -- Ghostty, iTerm2,
    /// Alacritty and Terminal.app each pick their own, and on the ones that
    /// lean into it a pane is genuinely hard to read while you are watching it
    /// work. It also stacks: grey log lines and muted TUI chrome are already
    /// low-contrast, and faint on top of faint is where reading breaks.
    ///
    /// Turning it on dims only the panes nobody is reading -- see
    /// [`crate::tui::render::panes`] for which panes that leaves out -- because
    /// the pane you are watching is very often not the pane you are typing
    /// into, and watching a pane on someone else's machine is what this program
    /// is for.
    pub dim_unfocused_panes: bool,
    /// Whether a program in a pane on this machine may put text on the clipboard (`OSC 52`).
    ///
    /// Off by default: printing a file somebody else wrote is enough to send the sequence, and
    /// what it leaves on the clipboard is pasted into a shell later.
    pub program_clipboard: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiTheme {
    pub footer_background: Color,
    pub footer_muted: Color,
    pub footer_accent: Color,
    pub footer_orange: Color,
    pub tab_active_background: Color,
    pub tab_foreground: Color,
    pub tab_separator: Color,
    pub copy_feedback_accent: Color,
    pub agent_overlay_chrome: Color,
    pub agent_overlay_selected_background: Color,
    pub agent_overlay_muted: Color,
    pub agent_overlay_warm: Color,
    pub agent_overlay_attention: Color,
    pub agent_overlay_error: Color,
    pub agent_overlay_foreground: Color,
    pub agent_overlay_secondary: Color,
    pub pane_border_free_focused: Color,
    pub pane_border_unknown_focused: Color,
    pub pane_border_chord_focused: Color,
    pub pane_border_hovered: Color,
    pub pane_border_idle: Color,
    pub pane_border_remote_control: Color,
    /// One color per member slot, used to identify who is where and who is driving
    /// what: a pane held by a member takes that member's color for its border. No entry
    /// here may collide with `pane_border_remote_control`, which is what a pane falls
    /// back to when its controller has left the member list and has no slot left.
    pub member_colors: [Color; MEMBER_COLOR_SLOTS],
}

/// One color per admitted member, so a live session never has to recycle a slot.
/// Kept in step with `crate::layout::MAX_MEMBERS` by a unit test.
pub const MEMBER_COLOR_SLOTS: usize = 8;

/// Slot one is a vivid red-orange so the session host stands out; the rest are cool hues,
/// which keeps them clear of the colors that mean something else: the active tab is
/// `#dc322f`, a departed controller's pane border is `#ff4500`, and a chord-armed pane
/// border is `#ff1a1a`. Slot one stays a readable step off all three. Every color here
/// also carries the member's initial at the call site, so the palette never has to
/// survive on hue alone.
const DEFAULT_MEMBER_COLORS: [Color; MEMBER_COLOR_SLOTS] = [
    Color::Rgb(255, 106, 19),
    Color::Rgb(126, 214, 126),
    Color::Rgb(240, 98, 146),
    Color::Rgb(121, 134, 203),
    Color::Rgb(77, 182, 172),
    Color::Rgb(186, 104, 200),
    Color::Rgb(192, 202, 51),
    Color::Rgb(144, 164, 174),
];

impl Default for UiTheme {
    fn default() -> Self {
        Self {
            footer_background: Color::Rgb(30, 30, 30),
            footer_muted: Color::White,
            footer_accent: Color::Rgb(220, 50, 47),
            footer_orange: Color::Rgb(255, 120, 70),
            tab_active_background: Color::Rgb(220, 50, 47),
            tab_foreground: Color::White,
            tab_separator: Color::DarkGray,
            copy_feedback_accent: Color::Rgb(255, 69, 0),
            agent_overlay_chrome: Color::Rgb(255, 69, 0),
            agent_overlay_selected_background: Color::Rgb(42, 42, 42),
            agent_overlay_muted: Color::Rgb(145, 157, 180),
            agent_overlay_warm: Color::Rgb(255, 184, 77),
            agent_overlay_attention: Color::Rgb(255, 176, 0),
            agent_overlay_error: Color::Rgb(220, 50, 47),
            agent_overlay_foreground: Color::White,
            agent_overlay_secondary: Color::Gray,
            pane_border_free_focused: Color::White,
            pane_border_unknown_focused: Color::Yellow,
            pane_border_chord_focused: Color::Rgb(255, 26, 26),
            pane_border_hovered: Color::Gray,
            pane_border_idle: Color::DarkGray,
            pane_border_remote_control: Color::Rgb(255, 69, 0),
            member_colors: DEFAULT_MEMBER_COLORS,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct ConfigFile {
    display_name: Option<String>,
    #[serde(default)]
    ui: UiConfigFile,
    #[serde(flatten)]
    unknown: BTreeMap<String, toml::Value>,
}

#[derive(Debug, Default, Deserialize)]
struct UiConfigFile {
    #[serde(default)]
    theme: UiThemeFile,
    dim_unfocused_panes: Option<bool>,
    program_clipboard: Option<bool>,
    #[serde(flatten)]
    unknown: BTreeMap<String, toml::Value>,
}

#[derive(Debug, Default, Deserialize)]
struct UiThemeFile {
    footer_background: Option<String>,
    footer_muted: Option<String>,
    footer_accent: Option<String>,
    footer_orange: Option<String>,
    tab_active_background: Option<String>,
    tab_foreground: Option<String>,
    tab_separator: Option<String>,
    copy_feedback_accent: Option<String>,
    agent_overlay_chrome: Option<String>,
    agent_overlay_selected_background: Option<String>,
    agent_overlay_muted: Option<String>,
    agent_overlay_warm: Option<String>,
    agent_overlay_attention: Option<String>,
    agent_overlay_error: Option<String>,
    agent_overlay_foreground: Option<String>,
    agent_overlay_secondary: Option<String>,
    pane_border_free_focused: Option<String>,
    pane_border_unknown_focused: Option<String>,
    pane_border_chord_focused: Option<String>,
    pane_border_hovered: Option<String>,
    pane_border_idle: Option<String>,
    pane_border_remote_control: Option<String>,
    member_colors: Option<Vec<String>>,
    #[serde(flatten)]
    unknown: BTreeMap<String, toml::Value>,
}

pub fn config_path() -> Result<PathBuf, ConfigError> {
    let base = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or(ConfigError::MissingHome)?;
    Ok(base.join("p2pmux").join("config.toml"))
}

pub fn validate_display_name(name: &str) -> Result<String, ConfigError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(ConfigError::InvalidName("display name must not be empty"));
    }
    if name.chars().count() > 32 {
        return Err(ConfigError::InvalidName(
            "display name must be at most 32 characters",
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(ConfigError::InvalidName(
            "display name must not contain control characters",
        ));
    }
    Ok(name.to_owned())
}

pub fn load_from(path: &Path) -> Result<Option<String>, ConfigError> {
    Ok(load_config_from(path)?.display_name)
}

pub fn load_config_from(path: &Path) -> Result<Config, ConfigError> {
    let (config, warnings) = load_config_reporting(path)?;
    for warning in &warnings {
        eprintln!("warning: {warning}");
    }
    Ok(config)
}

/// The config, and everything in the file that had no effect, each naming it.
///
/// An unknown key is reported rather than refused, so a config written for a
/// newer p2pmux still loads.
///
/// A bad colour used to fail every command, including `config get`, so the file
/// could not be fixed from the CLI. The value falls back to the built-in colour
/// and the warning is what `doctor` repeats.
pub(crate) fn load_config_reporting(path: &Path) -> Result<(Config, Vec<String>), ConfigError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((Config::default(), Vec::new()));
        }
        Err(error) => return Err(ConfigError::Io(error).in_file(path)),
    };
    let config: ConfigFile =
        toml::from_str(&text).map_err(|error| ConfigError::Parse(error).in_file(path))?;
    let display_name = config
        .display_name
        .map(|name| validate_display_name(&name))
        .transpose()
        .map_err(|error| error.in_file(path))?;
    let mut warnings = Vec::new();
    for (section, unknown) in [
        ("", &config.unknown),
        ("ui", &config.ui.unknown),
        ("ui.theme", &config.ui.theme.unknown),
    ] {
        for key in unknown.keys() {
            warnings.push(unknown_key_warning(path, section, key));
        }
    }
    let mut theme = UiTheme::default();
    let mut apply = |color: &mut Color, value: Option<String>, key: &'static str| {
        apply_color(color, value, key, path, &mut warnings);
    };
    apply(
        &mut theme.footer_background,
        config.ui.theme.footer_background,
        "footer_background",
    );
    apply(
        &mut theme.footer_muted,
        config.ui.theme.footer_muted,
        "footer_muted",
    );
    apply(
        &mut theme.footer_accent,
        config.ui.theme.footer_accent,
        "footer_accent",
    );
    apply(
        &mut theme.footer_orange,
        config.ui.theme.footer_orange,
        "footer_orange",
    );
    apply(
        &mut theme.tab_active_background,
        config.ui.theme.tab_active_background,
        "tab_active_background",
    );
    apply(
        &mut theme.tab_foreground,
        config.ui.theme.tab_foreground,
        "tab_foreground",
    );
    apply(
        &mut theme.tab_separator,
        config.ui.theme.tab_separator,
        "tab_separator",
    );
    apply(
        &mut theme.copy_feedback_accent,
        config.ui.theme.copy_feedback_accent,
        "copy_feedback_accent",
    );
    apply(
        &mut theme.agent_overlay_chrome,
        config.ui.theme.agent_overlay_chrome,
        "agent_overlay_chrome",
    );
    apply(
        &mut theme.agent_overlay_selected_background,
        config.ui.theme.agent_overlay_selected_background,
        "agent_overlay_selected_background",
    );
    apply(
        &mut theme.agent_overlay_muted,
        config.ui.theme.agent_overlay_muted,
        "agent_overlay_muted",
    );
    apply(
        &mut theme.agent_overlay_warm,
        config.ui.theme.agent_overlay_warm,
        "agent_overlay_warm",
    );
    apply(
        &mut theme.agent_overlay_attention,
        config.ui.theme.agent_overlay_attention,
        "agent_overlay_attention",
    );
    apply(
        &mut theme.agent_overlay_error,
        config.ui.theme.agent_overlay_error,
        "agent_overlay_error",
    );
    apply(
        &mut theme.agent_overlay_foreground,
        config.ui.theme.agent_overlay_foreground,
        "agent_overlay_foreground",
    );
    apply(
        &mut theme.agent_overlay_secondary,
        config.ui.theme.agent_overlay_secondary,
        "agent_overlay_secondary",
    );
    apply(
        &mut theme.pane_border_free_focused,
        config.ui.theme.pane_border_free_focused,
        "pane_border_free_focused",
    );
    apply(
        &mut theme.pane_border_unknown_focused,
        config.ui.theme.pane_border_unknown_focused,
        "pane_border_unknown_focused",
    );
    apply(
        &mut theme.pane_border_chord_focused,
        config.ui.theme.pane_border_chord_focused,
        "pane_border_chord_focused",
    );
    apply(
        &mut theme.pane_border_hovered,
        config.ui.theme.pane_border_hovered,
        "pane_border_hovered",
    );
    apply(
        &mut theme.pane_border_idle,
        config.ui.theme.pane_border_idle,
        "pane_border_idle",
    );
    apply(
        &mut theme.pane_border_remote_control,
        config.ui.theme.pane_border_remote_control,
        "pane_border_remote_control",
    );
    apply_member_colors(
        &mut theme.member_colors,
        config.ui.theme.member_colors,
        path,
        &mut warnings,
    );
    Ok((
        Config {
            display_name,
            ui: UiConfig {
                theme,
                dim_unfocused_panes: config.ui.dim_unfocused_panes.unwrap_or(false),
                program_clipboard: config.ui.program_clipboard.unwrap_or(false),
            },
        },
        warnings,
    ))
}

/// Lines `p2pmux doctor` prints for this config file.
pub(crate) fn doctor_config_lines(path: &Path) -> Vec<String> {
    match load_config_reporting(path) {
        Ok((_, warnings)) => warnings,
        Err(error) => vec![error.to_string()],
    }
}

/// Every key a config file can hold, each with the section it belongs in.
///
/// Read from the template `p2pmux config init` writes, which shows them all.
fn known_keys() -> Vec<(&'static str, &'static str)> {
    let mut section = "";
    let mut keys = Vec::new();
    for line in DEFAULT_CONFIG_TEMPLATE.lines() {
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']'))
        {
            section = name;
        } else if let Some((key, _)) = line
            .strip_prefix("# ")
            .and_then(|line| line.split_once(" = "))
        {
            keys.push((section, key));
        }
    }
    keys
}

fn unknown_key_warning(path: &Path, section: &str, key: &str) -> String {
    let place = |section: &str| match section {
        "" => String::from("at the top of the file"),
        section => format!("under [{section}]"),
    };
    let keys = known_keys();
    let hint = if let Some((home, _)) = keys.iter().find(|(_, known)| *known == key) {
        format!("; it belongs {}", place(home))
    } else {
        keys.iter()
            .filter(|(home, _)| *home == section)
            // `name` is what `p2pmux config set` calls it.
            .find(|(_, known)| key == "name" && *known == "display_name")
            .or_else(|| {
                keys.iter()
                    .filter(|(home, _)| *home == section)
                    .min_by_key(|(_, known)| edit_distance(key, known))
                    .filter(|(_, known)| edit_distance(key, known) <= 1 + known.len() / 6)
            })
            .map(|(_, known)| format!("; did you mean `{known}`?"))
            .unwrap_or_default()
    };
    format!(
        "{}: unknown key `{key}` {} is ignored{hint}",
        path.display(),
        place(section)
    )
}

/// How many single-character edits turn `left` into `right`.
fn edit_distance(left: &str, right: &str) -> usize {
    let right: Vec<char> = right.chars().collect();
    let mut row: Vec<usize> = (0..=right.len()).collect();
    for (i, from) in left.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, to) in right.iter().enumerate() {
            let substituted = diagonal + usize::from(from != *to);
            diagonal = row[j + 1];
            row[j + 1] = substituted.min(row[j] + 1).min(diagonal + 1);
        }
    }
    row[right.len()]
}

fn apply_color(
    color: &mut Color,
    value: Option<String>,
    key: &'static str,
    path: &Path,
    warnings: &mut Vec<String>,
) {
    let Some(value) = value else {
        return;
    };
    match parse_color(&value) {
        Some(parsed) => *color = parsed,
        None => warnings.push(format!(
            "{}: invalid color for {key}: {value}; using the default",
            path.display()
        )),
    }
}

/// Override member colors from the front of the list, so a short list keeps the
/// built-in colors for the slots it does not mention -- the same "omitted keys keep
/// today's colors" rule every other theme key follows.
fn apply_member_colors(
    colors: &mut [Color; MEMBER_COLOR_SLOTS],
    values: Option<Vec<String>>,
    path: &Path,
    warnings: &mut Vec<String>,
) {
    let Some(values) = values else {
        return;
    };
    if values.len() > MEMBER_COLOR_SLOTS {
        warnings.push(format!(
            "{}: invalid color for member_colors: at most {MEMBER_COLOR_SLOTS} colors, got {}; using the default",
            path.display(),
            values.len()
        ));
        return;
    }
    for (slot, value) in colors.iter_mut().zip(values) {
        match parse_color(&value) {
            Some(parsed) => *slot = parsed,
            None => warnings.push(format!(
                "{}: invalid color for member_colors: {value}; using the default",
                path.display()
            )),
        }
    }
}

fn parse_color(value: &str) -> Option<Color> {
    match value {
        "black" => Some(Color::Black),
        "red" => Some(Color::Red),
        "green" => Some(Color::Green),
        "yellow" => Some(Color::Yellow),
        "blue" => Some(Color::Blue),
        "magenta" => Some(Color::Magenta),
        "cyan" => Some(Color::Cyan),
        "white" => Some(Color::White),
        "gray" | "grey" => Some(Color::Gray),
        "dark_gray" | "dark_grey" => Some(Color::DarkGray),
        "light_red" => Some(Color::LightRed),
        "light_green" => Some(Color::LightGreen),
        "light_yellow" => Some(Color::LightYellow),
        "light_blue" => Some(Color::LightBlue),
        "light_magenta" => Some(Color::LightMagenta),
        "light_cyan" => Some(Color::LightCyan),
        _ => {
            let hex = value.strip_prefix('#')?;
            if hex.len() != 6 {
                return None;
            }
            Some(Color::Rgb(
                u8::from_str_radix(&hex[0..2], 16).ok()?,
                u8::from_str_radix(&hex[2..4], 16).ok()?,
                u8::from_str_radix(&hex[4..6], 16).ok()?,
            ))
        }
    }
}

pub fn save_to(path: &Path, name: &str) -> Result<String, ConfigError> {
    let display_name = validate_display_name(name)?;
    let mut document = match fs::read_to_string(path) {
        Ok(text) => text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
            .map_err(|error| ConfigError::Io(error).in_file(path))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => toml_edit::DocumentMut::new(),
        Err(error) => return Err(ConfigError::Io(error).in_file(path)),
    };
    document["display_name"] = toml_edit::value(display_name.as_str());
    atomic_write(path, &document.to_string())?;
    Ok(display_name)
}

fn create_directory(directory: &Path) -> Result<(), ConfigError> {
    fs::create_dir_all(directory).map_err(|error| {
        crate::session_store::unusable_directory("config", directory, "XDG_CONFIG_HOME", &error)
            .into()
    })
}

/// Make sure there is a directory to keep this machine's name and identity in.
pub fn check_usable() -> Result<(), ConfigError> {
    create_directory(config_path()?.parent().ok_or(ConfigError::MissingHome)?)
}

fn atomic_write(path: &Path, text: &str) -> Result<(), ConfigError> {
    let parent = path.parent().ok_or(ConfigError::MissingHome)?;
    create_directory(parent)?;
    let file_name = path.file_name().ok_or(ConfigError::MissingHome)?;
    let temporary = parent.join(format!(
        ".{}.{}.{}",
        file_name.to_string_lossy(),
        std::process::id(),
        CONFIG_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed),
    ));
    fs::write(&temporary, text)?;
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error.into());
    }
    Ok(())
}

pub fn load() -> Result<Option<String>, ConfigError> {
    load_from(&config_path()?)
}

pub fn load_config() -> Result<Config, ConfigError> {
    load_config_from(&config_path()?)
}

pub fn save(name: &str) -> Result<String, ConfigError> {
    save_to(&config_path()?, name)
}

pub fn init() -> Result<(), ConfigError> {
    init_to(&config_path()?)
}

pub fn init_to(path: &Path) -> Result<(), ConfigError> {
    if path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("config file already exists: {}", path.display()),
        )
        .into());
    }
    atomic_write(path, DEFAULT_CONFIG_TEMPLATE)
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    use ratatui::style::Color;

    use super::*;

    fn temp_config_path() -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir()
            .join(format!("p2pmux-config-{unique}-{seq}"))
            .join("config.toml")
    }

    #[test]
    fn absent_file_uses_defaults() {
        let path = temp_config_path();
        assert_eq!(load_config_from(&path).unwrap(), Config::default());
    }

    #[test]
    fn partial_theme_override_keeps_other_defaults() {
        let path = temp_config_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "[ui.theme]\nfooter_background = \"#010203\"\n").unwrap();

        let config = load_config_from(&path).unwrap();
        assert_eq!(config.ui.theme.footer_background, Color::Rgb(1, 2, 3));
        assert_eq!(
            config.ui.theme.footer_accent,
            UiTheme::default().footer_accent
        );

        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn default_agent_overlay_selection_background_is_soft_gray() {
        assert_eq!(
            UiTheme::default().agent_overlay_selected_background,
            Color::Rgb(42, 42, 42)
        );
        assert!(
            DEFAULT_CONFIG_TEMPLATE.contains("agent_overlay_selected_background = \"#2a2a2a\"")
        );
    }

    #[test]
    fn chord_focused_pane_border_defaults_to_vivid_red_and_is_configurable() {
        assert_eq!(
            UiTheme::default().pane_border_chord_focused,
            Color::Rgb(255, 26, 26)
        );
        assert!(DEFAULT_CONFIG_TEMPLATE.contains("pane_border_chord_focused = \"#ff1a1a\""));

        let path = temp_config_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "[ui.theme]\npane_border_chord_focused = \"#010203\"\n",
        )
        .unwrap();

        assert_eq!(
            load_config_from(&path)
                .unwrap()
                .ui
                .theme
                .pane_border_chord_focused,
            Color::Rgb(1, 2, 3)
        );

        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    fn lines_for(text: &[u8]) -> (PathBuf, Vec<String>) {
        let path = temp_config_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        let lines = doctor_config_lines(&path);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
        (path, lines)
    }

    /// Issue #163: a misspelled key was accepted in silence and did nothing.
    #[test]
    fn a_key_that_does_nothing_is_named_with_the_one_it_was_meant_to_be() {
        for (text, problem) in [
            (
                "display_nmae = \"box\"\n",
                "unknown key `display_nmae` at the top of the file is ignored; did you mean `display_name`?",
            ),
            (
                "name = \"box\"\n",
                "unknown key `name` at the top of the file is ignored; did you mean `display_name`?",
            ),
            (
                "dim_unfocused_panes = true\n",
                "unknown key `dim_unfocused_panes` at the top of the file is ignored; it belongs under [ui]",
            ),
            (
                "[ui.theme]\nfooter_acent = \"red\"\n",
                "unknown key `footer_acent` under [ui.theme] is ignored; did you mean `footer_accent`?",
            ),
            (
                "[network]\nport = 1\n",
                "unknown key `network` at the top of the file is ignored",
            ),
        ] {
            let (path, lines) = lines_for(text.as_bytes());
            assert_eq!(lines, [format!("{}: {problem}", path.display())]);
        }
    }

    #[test]
    fn a_file_that_cannot_be_read_is_named_once() {
        for text in [&b"display_name = \"box\n"[..], b"display_name = \"\xff\"\n"] {
            let (path, lines) = lines_for(text);
            assert_eq!(lines.len(), 1);
            assert_eq!(
                lines[0].matches(&path.display().to_string()).count(),
                1,
                "{}",
                lines[0]
            );
        }
    }

    /// The template is where the suggestions come from, so every key has to be
    /// in it and every key in it has to be one that loads.
    #[test]
    fn the_template_lists_every_key_and_no_other() {
        let uncommented: String = DEFAULT_CONFIG_TEMPLATE
            .lines()
            .map(|line| match line.strip_prefix("# ") {
                Some(setting) if setting.contains(" = ") => setting,
                _ => line,
            })
            .flat_map(|line| [line, "\n"])
            .collect();
        let (_, lines) = lines_for(uncommented.as_bytes());
        assert!(lines.is_empty(), "{lines:?}");
        // Three outside the theme, and one per theme field.
        let theme_fields = format!("{:?}", UiThemeFile::default())
            .matches(": None")
            .count();
        assert_eq!(known_keys().len(), 3 + theme_fields);
    }

    #[test]
    fn member_color_slots_cover_every_admissible_member() {
        assert_eq!(MEMBER_COLOR_SLOTS, crate::layout::MAX_MEMBERS);
    }

    #[test]
    fn member_colors_override_from_the_front_and_keep_the_rest() {
        assert!(DEFAULT_CONFIG_TEMPLATE.contains("# member_colors = [\"#ff6a13\""));

        let path = temp_config_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "[ui.theme]\nmember_colors = [\"#010203\", \"yellow\"]\n",
        )
        .unwrap();

        let colors = load_config_from(&path).unwrap().ui.theme.member_colors;
        assert_eq!(colors[0], Color::Rgb(1, 2, 3));
        assert_eq!(colors[1], Color::Yellow);
        assert_eq!(
            colors[2],
            UiTheme::default().member_colors[2],
            "slots the file leaves out keep their built-in color"
        );

        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn member_colors_reject_an_oversized_list_and_a_bad_entry() {
        let path = temp_config_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let too_many = ["\"white\""; MEMBER_COLOR_SLOTS + 1].join(", ");
        fs::write(&path, format!("[ui.theme]\nmember_colors = [{too_many}]\n")).unwrap();
        let (config, warnings) = super::load_config_reporting(&path).unwrap();
        assert_eq!(
            config.ui.theme.member_colors,
            UiTheme::default().member_colors
        );
        assert!(warnings[0].contains("member_colors"));
        assert!(warnings[0].contains(&path.display().to_string()));

        fs::write(&path, "[ui.theme]\nmember_colors = [\"#gggggg\"]\n").unwrap();
        let (config, warnings) = super::load_config_reporting(&path).unwrap();
        assert_eq!(
            config.ui.theme.member_colors,
            UiTheme::default().member_colors
        );
        assert!(warnings[0].contains("#gggggg"));

        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn named_and_hex_colors_parse() {
        let path = temp_config_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "[ui.theme]\nfooter_muted = \"white\"\nfooter_accent = \"#aBcDeF\"\n",
        )
        .unwrap();

        let config = load_config_from(&path).unwrap();
        assert_eq!(config.ui.theme.footer_muted, Color::White);
        assert_eq!(config.ui.theme.footer_accent, Color::Rgb(171, 205, 239));

        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn common_color_names_load_and_a_bad_value_names_the_file() {
        let path = temp_config_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "[ui.theme]\nfooter_accent = \"red\"\ntab_foreground = \"green\"\nfooter_background = \"blue\"\n",
        )
        .unwrap();
        let (config, warnings) = super::load_config_reporting(&path).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(config.ui.theme.footer_accent, Color::Red);
        assert_eq!(config.ui.theme.tab_foreground, Color::Green);
        assert_eq!(config.ui.theme.footer_background, Color::Blue);

        fs::write(&path, "[ui.theme]\ntab_foreground = \"#12345\"\n").unwrap();
        let (config, warnings) = super::load_config_reporting(&path).unwrap();
        assert_eq!(
            config.ui.theme.tab_foreground,
            UiTheme::default().tab_foreground
        );
        let warning = warnings.into_iter().next().expect("a warning");
        assert!(warning.contains("tab_foreground"));
        assert!(warning.contains("#12345"));
        assert!(warning.contains(&path.display().to_string()));
        assert_eq!(super::doctor_config_lines(&path), vec![warning]);
        // The command itself still starts. A bad colour used to exit first.
        assert!(load_config_from(&path).is_ok());

        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn display_name_validation_still_works() {
        assert_eq!(validate_display_name("  pelazas  ").unwrap(), "pelazas");
        assert!(validate_display_name("\n").is_err());
    }

    #[test]
    fn save_name_preserves_theme_and_comments() {
        let path = temp_config_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "# keep this comment\n[ui.theme]\nfooter_background = \"#010203\"\nunknown = \"value\"\n",
        )
        .unwrap();

        save_to(&path, "pelazas").unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep this comment"));
        assert!(text.contains("[ui.theme]"));
        assert!(text.contains("footer_background = \"#010203\""));
        assert!(text.contains("unknown = \"value\""));

        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn init_creates_default_template_only_when_missing() {
        let path = temp_config_path();

        init_to(&path).unwrap();
        assert_eq!(load_config_from(&path).unwrap(), Config::default());
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# footer_background"));

        let error = init_to(&path).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("config file already exists: {}", path.display())
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), text);

        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
