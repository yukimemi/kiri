use anyhow::{Context, Result, ensure};
use kiri_core::{
    CaseSensitivity, FilesOptions, GrepOptions, GrepSession, MatcherMode, ProviderEvent, Session,
    SessionOptions, SortOrder, spawn_files,
};
use kiri_tui::{InputMode, ThemeConfig};
use serde::Deserialize;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
use teravars::{ConfigSource, Engine, discover_config_files, load_merged_sources, system_context};

use crate::{
    display::{self, DisplayFormat, DisplayPart},
    git_files,
    source::{BuiltinSource, SourceConfig},
};

const DEFAULT_CONFIG: &str = include_str!("../defaults.toml");

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    matcher: MatcherOptions,
    sorter: SorterOptions,
    pub max_results: usize,
    files: FilesOptions,
    pub history: HistoryConfig,
    pub update: UpdateConfig,
    pub ui: UiConfig,
    #[serde(default)]
    pickers: HashMap<String, PickerOptions>,
    #[serde(default)]
    sources: HashMap<String, SourceConfig>,
}

#[derive(Clone, Copy)]
pub(crate) enum PickerSource<'a> {
    Builtin(BuiltinSource),
    Configured(&'a SourceConfig),
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct MatcherOptions {
    mode: MatcherMode,
    case_sensitive: CaseSensitivity,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct SorterOptions {
    order: SortOrder,
    empty_query_order: SortOrder,
    history_weight: f64,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiConfig {
    pub initial_mode: InputMode,
    /// `[ui.theme]`: a preset plus optional per-color overrides.
    #[serde(default)]
    pub theme: ThemeConfig,
}

/// What the background update check does after an interactive command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateMode {
    /// Never check.
    Off,
    /// Print a banner pointing at `kiri self-update` when a release is newer.
    Notify,
    /// Download and swap in the newer binary silently; it takes effect on the next launch.
    Install,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateConfig {
    pub mode: UpdateMode,
    /// Minimum time between checks, e.g. "24h" or "1d".
    pub check_interval: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryConfig {
    pub enabled: bool,
    pub resume: bool,
    pub path: Option<PathBuf>,
    pub half_life_days: f64,
    pub max_entries: usize,
}

impl HistoryConfig {
    pub(crate) fn resume_enabled(&self) -> bool {
        self.enabled && self.resume
    }

    pub(crate) fn database_path(&self) -> Result<PathBuf> {
        match &self.path {
            Some(path) => expand_home(path),
            None => dirs::data_local_dir()
                .map(|dir| dir.join("kiri").join("history.sqlite3"))
                .context("cannot locate the local data directory; set history.path"),
        }
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PickerOptions {
    matcher: Option<MatcherOverride>,
    sorter: Option<SorterOverride>,
    max_results: Option<usize>,
    display_format: Option<String>,
    display_parts: Option<HashMap<String, DisplayPart>>,
    #[serde(skip)]
    display: Option<DisplayFormat>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct MatcherOverride {
    mode: Option<MatcherMode>,
    case_sensitive: Option<CaseSensitivity>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct SorterOverride {
    order: Option<SortOrder>,
    empty_query_order: Option<SortOrder>,
    history_weight: Option<f64>,
}

impl Config {
    pub(crate) fn source(&self, name: &str) -> Result<PickerSource<'_>> {
        if let Some(builtin) = BuiltinSource::from_name(name) {
            return Ok(PickerSource::Builtin(builtin));
        }
        self.sources
            .get(name)
            .map(PickerSource::Configured)
            .with_context(|| format!("unknown source {name:?}"))
    }

    pub(crate) fn start_configured(
        &self,
        name: &str,
        source: &SourceConfig,
        root: PathBuf,
        search: SessionOptions,
        display: bool,
    ) -> Session {
        let (session, input) = if let Some(format) = display.then(|| self.display(name)).flatten() {
            Session::start_with_candidate_display(search, move |candidate| {
                let mut context = teravars::Context::new();
                context.insert("text", &candidate.text);
                if candidate.file_target {
                    let path = kiri_tui::value_path(&candidate.value);
                    context.insert("path", &path.to_string_lossy());
                }
                format(&context)
            })
        } else {
            Session::start(search)
        };
        source.spawn(root, input);
        session
    }

    pub(crate) fn start_git_files(
        &self,
        root: PathBuf,
        search: SessionOptions,
        display: bool,
    ) -> Session {
        let (session, input) = self.start_candidates(display.then_some("git_files"), search);
        git_files::spawn(root, input);
        session
    }

    pub(crate) fn files_options(&self) -> FilesOptions {
        self.files.clone()
    }

    pub(crate) fn start_files(
        &self,
        root: PathBuf,
        files: FilesOptions,
        search: SessionOptions,
        display: bool,
    ) -> Session {
        let (session, input) = self.start_candidates(display.then_some("files"), search);
        spawn_files(root, files, input);
        session
    }

    pub(crate) fn start_candidates(
        &self,
        picker: Option<&str>,
        search: SessionOptions,
    ) -> (Session, tokio::sync::mpsc::Sender<ProviderEvent>) {
        if let Some(picker) = picker
            && let Some(format) = self.display(picker)
        {
            let field = match picker {
                "files" | "git_files" => "path",
                _ => "text",
            };
            let mut context = teravars::Context::new();
            return Session::start_with_styled_display(search, move |text| {
                context.insert(field, text);
                format(&context)
            });
        }
        Session::start(search)
    }

    pub(crate) fn start_grep(&self, options: GrepOptions, display: bool) -> GrepSession {
        let Some(format) = display.then(|| self.display("grep")).flatten() else {
            return GrepSession::start(options);
        };
        GrepSession::start_with_styled_display(options, move |path, location, text| {
            let mut context = teravars::Context::new();
            context.insert("path", path);
            context.insert("line", &location.line);
            context.insert("column", &location.column);
            context.insert("text", text);
            format(&context)
        })
    }

    fn display(&self, picker: &str) -> Option<DisplayFormat> {
        self.pickers.get(picker)?.display.clone()
    }

    pub fn session_options(
        &self,
        picker: &str,
        query: String,
        limit: Option<usize>,
    ) -> SessionOptions {
        let overrides = self.pickers.get(picker);
        // The legacy Git files picker inherited search settings from items.
        let fallback = if picker == "git_files" {
            self.pickers.get("items")
        } else {
            None
        };
        let mut sorters = [overrides, fallback]
            .into_iter()
            .flatten()
            .filter_map(|p| p.sorter.as_ref());
        let mut matchers = [overrides, fallback]
            .into_iter()
            .flatten()
            .filter_map(|p| p.matcher.as_ref());
        SessionOptions {
            query,
            matcher: matchers
                .clone()
                .find_map(|m| m.mode)
                .unwrap_or(self.matcher.mode),
            case_sensitive: matchers
                .find_map(|m| m.case_sensitive)
                .unwrap_or(self.matcher.case_sensitive),
            sort: sorters
                .clone()
                .find_map(|s| s.order.clone())
                .unwrap_or_else(|| self.sorter.order.clone()),
            empty_query_sort: sorters
                .clone()
                .find_map(|s| s.empty_query_order.clone())
                .unwrap_or_else(|| self.sorter.empty_query_order.clone()),
            history_weight: sorters
                .find_map(|s| s.history_weight)
                .unwrap_or(self.sorter.history_weight),
            limit: Some(
                limit
                    .or_else(|| overrides.and_then(|p| p.max_results))
                    .or_else(|| fallback.and_then(|p| p.max_results))
                    .unwrap_or(self.max_results),
            ),
        }
    }

    /// Live grep options for the `grep` picker: its matcher, case and result limit
    /// overrides, with file discovery settings shared with the files picker.
    pub fn grep_options(&self, root: PathBuf, query: String, limit: Option<usize>) -> GrepOptions {
        let session = self.session_options("grep", query, limit);
        GrepOptions {
            root,
            query: session.query,
            matcher: session.matcher,
            case_sensitive: session.case_sensitive,
            files: self.files_options(),
            limit: session.limit.unwrap_or(self.max_results),
            ..Default::default()
        }
    }

    fn prepare(&mut self) -> Result<()> {
        validate_search_options(self.max_results, self.sorter.history_weight)?;
        for (name, source) in &self.sources {
            ensure!(!name.is_empty(), "source name must not be empty");
            ensure!(
                BuiltinSource::from_name(name).is_none() && name != "items",
                "source name {name:?} is reserved"
            );
            source
                .validate()
                .with_context(|| format!("invalid options for source {name:?}"))?;
        }
        self.pickers.entry("files".into()).or_default();
        for (name, picker) in &mut self.pickers {
            validate_search_options(
                picker.max_results.unwrap_or(self.max_results),
                picker
                    .sorter
                    .as_ref()
                    .and_then(|s| s.history_weight)
                    .unwrap_or(self.sorter.history_weight),
            )
            .with_context(|| format!("invalid options for picker {name:?}"))?;
            ensure!(
                picker.display_parts.is_none() || picker.display_format.is_some(),
                "pickers.{name}.display_parts requires pickers.{name}.display_format"
            );
            if let Some(source) = picker.display_format.take() {
                picker.display = Some(display::compile(
                    name,
                    &source,
                    picker.display_parts.take(),
                )?);
            } else if name == "files" {
                picker.display = Some(display::default_files()?);
            }
        }
        let half_life = self.history.half_life_days * 86_400_000.0;
        ensure!(
            half_life.is_finite() && half_life > 0.0,
            "history.half_life_days must be finite and positive"
        );
        ensure!(
            self.history.max_entries > 0 && i64::try_from(self.history.max_entries).is_ok(),
            "history.max_entries must be a positive SQLite integer"
        );
        ensure!(
            self.history
                .path
                .as_ref()
                .is_none_or(|p| !p.as_os_str().is_empty()),
            "history.path must not be empty"
        );
        Ok(())
    }
}

fn validate_search_options(max_results: usize, history_weight: f64) -> Result<()> {
    ensure!(max_results > 0, "max_results must be positive");
    ensure!(
        (0.0..=1.0).contains(&history_weight),
        "history_weight must be between 0 and 1"
    );
    Ok(())
}

pub(crate) fn expand_home(path: &Path) -> Result<PathBuf> {
    if let Ok(rest) = path.strip_prefix("~") {
        return Ok(dirs::home_dir()
            .context("cannot expand ~: home directory is unknown")?
            .join(rest));
    }
    Ok(path.to_path_buf())
}

fn config_directory() -> Result<Option<PathBuf>> {
    // Allow a shared Unix-style configuration on Windows as well.
    if let Some(home) = dirs::home_dir() {
        let path = home.join(".config").join("kiri");
        if path
            .try_exists()
            .with_context(|| format!("cannot inspect {}", path.display()))?
        {
            return Ok(Some(path));
        }
    }
    Ok(dirs::config_dir().map(|dir| dir.join("kiri")))
}

fn discover() -> Result<Vec<PathBuf>> {
    let Some(dir) = config_directory()? else {
        return Ok(Vec::new());
    };
    if !dir
        .try_exists()
        .with_context(|| format!("cannot inspect {}", dir.display()))?
    {
        return Ok(Vec::new());
    }
    discover_config_files(&dir)
        .with_context(|| format!("cannot discover configuration in {}", dir.display()))
}

pub fn load(path: Option<&Path>) -> Result<Config> {
    let files = match path {
        Some(path) => vec![expand_home(path)?],
        None => discover()?,
    };
    let sources = std::iter::once(ConfigSource::string("<kiri defaults>", DEFAULT_CONFIG))
        .chain(files.iter().map(|path| ConfigSource::path(path.as_path())));
    let mut merged = load_merged_sources(sources, &mut Engine::new(), &system_context())
        .context("cannot load kiri configuration")?;
    merged.config.remove("vars");
    let mut config: Config = merged.config.try_into().with_context(|| {
        let names = files
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "invalid kiri configuration (embedded defaults{}{})",
            if names.is_empty() { "" } else { ", " },
            names
        )
    })?;
    config.prepare().context("invalid kiri configuration")?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn candidate_names_remain_available_to_config_conditionals() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "{% if path is defined %}max_results = 50{% else %}max_results = 100{% endif %}\n",
        )?;
        let config = load(Some(&path))?;
        assert_eq!(
            config.session_options("files", String::new(), None).limit,
            Some(100)
        );
        Ok(())
    }

    #[test]
    fn includes_render_and_merge_into_picker_overrides() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(
            dir.path().join("common.toml"),
            r#"
[vars]
ordering = "size"

[files]
hidden = true

[pickers.files]
max_results = 7

[pickers.files.sorter]
history_weight = 0.5
"#,
        )?;
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            r#"
include = ["common.toml"]
max_results = 31

[sorter]
order = "{{ vars.ordering }}"

[pickers.files]
max_results = 9

[pickers.files.sorter]
empty_query_order = "modified"
"#,
        )?;
        let config = load(Some(&path))?;
        assert!(config.files_options().hidden);
        assert!(config.files_options().respect_ignore);
        let files = config.session_options("files", "abc".into(), None);
        assert!(files.sort.needs_metadata());
        assert!(files.empty_query_sort.needs_metadata());
        assert_eq!(files.history_weight, 0.5);
        assert_eq!(files.limit, Some(9));
        let other = config.session_options("other", String::new(), None);
        assert_eq!(other.limit, Some(31));
        assert!(!other.empty_query_sort.needs_metadata());
        assert_eq!(
            config
                .session_options("files", String::new(), Some(4))
                .limit,
            Some(4)
        );
        Ok(())
    }

    #[test]
    fn explicit_missing_and_invalid_files_are_errors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        assert!(load(Some(&path)).is_err());
        fs::write(&path, "[pickers.files]\nmax_results = 0\n")?;
        let error = load(Some(&path)).err().expect("invalid picker limit");
        let description = format!("{error:#}");
        assert!(description.contains("files") && description.contains("max_results"));
        Ok(())
    }

    #[test]
    fn update_check_defaults_to_notify_and_is_configurable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        fs::write(&path, "[history]\nenabled = false\n")?;
        let config = load(Some(&path))?;
        assert_eq!(config.update.mode, UpdateMode::Notify);
        assert_eq!(config.update.check_interval, None);
        fs::write(
            &path,
            "[update]\nmode = \"install\"\ncheck_interval = \"6h\"\n",
        )?;
        let config = load(Some(&path))?;
        assert_eq!(config.update.mode, UpdateMode::Install);
        assert_eq!(config.update.check_interval.as_deref(), Some("6h"));
        fs::write(&path, "[update]\nmode = \"sometimes\"\n")?;
        assert!(load(Some(&path)).is_err());
        Ok(())
    }

    #[test]
    fn initial_mode_defaults_to_insert_and_can_be_overridden() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        fs::write(&path, "")?;
        assert_eq!(load(Some(&path))?.ui.initial_mode, InputMode::Insert);
        fs::write(&path, "[ui]\ninitial_mode = \"normal\"\n")?;
        assert_eq!(load(Some(&path))?.ui.initial_mode, InputMode::Normal);
        fs::write(&path, "[ui]\ninitial_mode = \"invalid\"\n")?;
        assert!(load(Some(&path)).is_err());
        Ok(())
    }

    #[test]
    fn theme_section_selects_a_preset_with_overrides() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        fs::write(&path, "")?;
        assert!(load(Some(&path))?.ui.theme.theme().is_ok());
        fs::write(
            &path,
            "[ui.theme]\npreset = \"nord\"\nyellow = \"#ffcc00\"\n",
        )?;
        let theme = load(Some(&path))?.ui.theme.theme()?;
        assert_eq!(
            theme.matched.fg,
            Some(kiri_tui::ratatui::style::Color::Rgb(0xff, 0xcc, 0x00))
        );
        fs::write(&path, "[ui.theme]\npreset = \"neon\"\n")?;
        assert!(load(Some(&path)).is_err());
        Ok(())
    }
}
