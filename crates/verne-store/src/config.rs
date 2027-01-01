//! User configuration: `config.toml` in the OS config directory.
//!
//! ```toml
//! index_dir = "/data/verne-indexes"   # where indexes live (default: OS cache directory)
//! memory_budget = "auto"              # "auto" (half of RAM), "unlimited", or a size: "2GiB"
//! threads = 8                         # worker threads (default: one per physical core)
//! mmap = false                        # read dumps without mapping them (default: true)
//! ```
//!
//! `mmap = false` (or `--no-mmap` on a command) reads dumps with positional reads instead of
//! mapping them: for dumps on network file systems, where page faults on a mapping are slow and
//! a server that goes away can stall the process.
//!
//! Every key is optional and a missing file means all defaults. Unknown keys are an error, so a
//! misspelt key is reported instead of silently ignored.

use std::fmt;
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// Qualifier of the application identifier (reverse domain).
pub const APP_QUALIFIER: &str = "com.github";
/// Organization part of the application identifier.
pub const APP_ORGANIZATION: &str = "bakageddy";
/// Name of the application: binary, and folder name on Linux.
pub const APP_NAME: &str = "verne";
/// The full application identifier, `qualifier.organization.name`: the folder name on macOS,
/// and the application id for the desktop app.
pub const APP_ID: &str = "com.github.bakageddy.verne";

/// Budget assumed for `auto` when physical memory cannot be determined.
pub const FALLBACK_BUDGET: u64 = 2 << 30;

/// Parsed `config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Root folder for indexes; `None` uses the default (see `IndexRoot`).
    pub index_dir: Option<PathBuf>,
    /// Bound on the anonymous memory the indexer may use.
    pub memory_budget: MemoryBudget,
    /// Worker threads; `None` means one per physical core.
    pub threads: Option<NonZero<usize>>,
    /// Whether to map dumps (`None`: yes). See [`Config::read_mode`].
    pub mmap: Option<bool>,
}

/// Errors reading the configuration.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConfigError {
    #[error("cannot read config file {}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid config file {}", path.display())]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
}

impl Config {
    /// Parses configuration text. `path` is only used in the error.
    pub fn parse(text: &str, path: &Path) -> Result<Self, ConfigError> {
        toml::from_str(text).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })
    }

    /// Reads the file at `path`; a missing file gives the defaults.
    pub fn load_from(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text, path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(ConfigError::Read {
                path: path.to_path_buf(),
                source,
            }),
        }
    }

    /// Reads the file at [`config_path`]; defaults when there is no file or no config directory.
    pub fn load() -> Result<Self, ConfigError> {
        config_path().map_or_else(|| Ok(Self::default()), |p| Self::load_from(&p))
    }

    /// How to read dumps: mapped unless `mmap = false`.
    pub fn read_mode(&self) -> crate::ReadMode {
        if self.mmap == Some(false) {
            crate::ReadMode::Positional
        } else {
            crate::ReadMode::Mapped
        }
    }

    /// The configured thread count, or one per physical core.
    pub fn threads(&self) -> usize {
        self.threads
            .map_or_else(crate::cpu::physical_cores, NonZero::get)
    }
}

/// Environment variable naming the config file, instead of the one in the OS config
/// directory (for tests and for running several configurations side by side).
pub const CONFIG_ENV: &str = "VERNE_CONFIG";

/// Path of the config file: `VERNE_CONFIG` if set (and not empty), else `config.toml` in the
/// OS config directory (`~/.config/verne/config.toml` on Linux); `None` when neither exists
/// (no home directory, and always on wasm32).
pub fn config_path() -> Option<PathBuf> {
    config_path_with(|k| std::env::var_os(k))
}

/// [`config_path`] reading the environment through `env`.
pub fn config_path_with(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    if let Some(p) = env(CONFIG_ENV).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p));
    }
    dirs::config_dir().map(|d| d.join("config.toml"))
}

/// The OS directories of the application, laid out as the `directories` crate's
/// `ProjectDirs::from(APP_QUALIFIER, APP_ORGANIZATION, APP_NAME)` lays them out:
///
/// | | config | cache |
/// |---|---|---|
/// | Linux and other Unix | `$XDG_CONFIG_HOME/verne` | `$XDG_CACHE_HOME/verne` |
/// | macOS | `~/Library/Application Support/com.github.bakageddy.verne` | `~/Library/Caches/com.github.bakageddy.verne` |
/// | Windows | `%APPDATA%\bakageddy\verne\config` | `%LOCALAPPDATA%\bakageddy\verne\cache` |
///
/// The base folders come from `directories::BaseDirs`; the part below them is built here from
/// a given base, so tests can check it without the real home directory.
#[cfg(not(target_family = "wasm"))]
pub(crate) mod dirs {
    use std::path::{Path, PathBuf};

    pub(crate) fn config_dir() -> Option<PathBuf> {
        directories::BaseDirs::new().map(|b| config_dir_in(b.config_dir()))
    }

    pub(crate) fn cache_dir() -> Option<PathBuf> {
        directories::BaseDirs::new().map(|b| cache_dir_in(b.cache_dir()))
    }

    /// The application's config folder under the OS config base folder.
    pub(crate) fn config_dir_in(base: &Path) -> PathBuf {
        app_dir_in(base, "config")
    }

    /// The application's cache folder under the OS cache base folder.
    pub(crate) fn cache_dir_in(base: &Path) -> PathBuf {
        app_dir_in(base, "cache")
    }

    #[cfg(target_os = "macos")]
    fn app_dir_in(base: &Path, _kind: &str) -> PathBuf {
        base.join(super::APP_ID)
    }

    #[cfg(windows)]
    fn app_dir_in(base: &Path, kind: &str) -> PathBuf {
        base.join(super::APP_ORGANIZATION)
            .join(super::APP_NAME)
            .join(kind)
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    fn app_dir_in(base: &Path, _kind: &str) -> PathBuf {
        base.join(super::APP_NAME)
    }
}

#[cfg(target_family = "wasm")]
pub(crate) mod dirs {
    use std::path::PathBuf;

    pub(crate) fn config_dir() -> Option<PathBuf> {
        None
    }
}

/// The `memory_budget` setting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MemoryBudget {
    /// Half of physical memory.
    #[default]
    Auto,
    /// No bound: every array stays in RAM.
    Unlimited,
    /// A fixed number of bytes.
    Bytes(u64),
}

impl MemoryBudget {
    /// The budget in bytes. `Unlimited` is `u64::MAX`; `Auto` is half of
    /// [`physical_memory`](crate::mem::physical_memory), or [`FALLBACK_BUDGET`] when unknown.
    pub fn resolve(self) -> u64 {
        self.resolve_with(crate::mem::physical_memory())
    }

    /// [`resolve`](Self::resolve) with a given physical memory size.
    pub fn resolve_with(self, physical: Option<u64>) -> u64 {
        match self {
            Self::Auto => physical.map_or(FALLBACK_BUDGET, |p| p / 2),
            Self::Unlimited => u64::MAX,
            Self::Bytes(n) => n,
        }
    }
}

/// A `memory_budget` value that is not `auto`, `unlimited` or a size.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "invalid memory budget {0:?}: expected \"auto\", \"unlimited\", or a positive size such as \
     \"2GiB\", \"512MiB\" or \"1.5GB\""
)]
pub struct BudgetParseError(pub String);

const UNITS: &[(&str, u64)] = &[
    ("", 1),
    ("b", 1),
    ("k", 1 << 10),
    ("kib", 1 << 10),
    ("kb", 1_000),
    ("m", 1 << 20),
    ("mib", 1 << 20),
    ("mb", 1_000_000),
    ("g", 1 << 30),
    ("gib", 1 << 30),
    ("gb", 1_000_000_000),
    ("t", 1 << 40),
    ("tib", 1 << 40),
    ("tb", 1_000_000_000_000),
];

/// Parses a size such as `2GiB`, `512 MiB`, `1.5GB` or `1048576` into bytes. Binary units
/// (`KiB`, `MiB`, `GiB`, `TiB`, and the bare letters) are powers of 1024, decimal units (`KB`,
/// `MB`, ...) powers of 1000; case is ignored.
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (number, unit) = s.split_at(split);
    let unit = unit.trim().to_ascii_lowercase();
    let &(_, scale) = UNITS.iter().find(|(u, _)| *u == unit)?;
    match number.split_once('.') {
        None => number.parse::<u64>().ok()?.checked_mul(scale),
        Some((whole, frac)) => {
            if whole.is_empty() && frac.is_empty() {
                return None;
            }
            // Exact decimal arithmetic: whole * scale + frac * scale / 10^digits.
            let whole: u64 = if whole.is_empty() {
                0
            } else {
                whole.parse().ok()?
            };
            let digits = u32::try_from(frac.len()).ok().filter(|&d| d <= 18)?;
            let frac_val: u64 = if frac.is_empty() {
                0
            } else {
                frac.parse().ok()?
            };
            let frac_bytes = u128::from(frac_val) * u128::from(scale) / 10u128.pow(digits);
            whole
                .checked_mul(scale)?
                .checked_add(u64::try_from(frac_bytes).ok()?)
        }
    }
}

impl FromStr for MemoryBudget {
    type Err = BudgetParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "unlimited" => Ok(Self::Unlimited),
            _ => parse_size(s)
                .filter(|&n| n > 0)
                .map(Self::Bytes)
                .ok_or_else(|| BudgetParseError(s.to_owned())),
        }
    }
}

impl fmt::Display for MemoryBudget {
    /// Writes a form that [`FromStr`] reads back: `auto`, `unlimited`, or the size with the
    /// largest binary unit that divides it exactly.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Auto => f.write_str("auto"),
            Self::Unlimited => f.write_str("unlimited"),
            Self::Bytes(n) => {
                for (unit, scale) in [("TiB", 1u64 << 40), ("GiB", 1 << 30), ("MiB", 1 << 20)] {
                    if n >= scale && n % scale == 0 {
                        return write!(f, "{}{unit}", n / scale);
                    }
                }
                write!(f, "{n}B")
            }
        }
    }
}

impl<'de> serde::Deserialize<'de> for MemoryBudget {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = MemoryBudget;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("\"auto\", \"unlimited\", a size such as \"2GiB\", or a byte count")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<MemoryBudget, E> {
                v.parse().map_err(E::custom)
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<MemoryBudget, E> {
                if v == 0 {
                    return Err(E::custom(BudgetParseError("0".to_owned())));
                }
                Ok(MemoryBudget::Bytes(v))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<MemoryBudget, E> {
                let v = u64::try_from(v).map_err(|_| E::custom(BudgetParseError(v.to_string())))?;
                self.visit_u64(v)
            }
        }
        d.deserialize_any(Visitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Config, ConfigError> {
        Config::parse(text, Path::new("config.toml"))
    }

    #[test]
    fn empty_config_is_defaults() {
        assert_eq!(parse("").unwrap(), Config::default());
        assert_eq!(Config::default().memory_budget, MemoryBudget::Auto);
    }

    #[test]
    fn full_config_parses() {
        let c = parse("index_dir = \"/tmp/idx\"\nmemory_budget = \"2GiB\"\nthreads = 8\n").unwrap();
        assert_eq!(c.index_dir.as_deref(), Some(Path::new("/tmp/idx")));
        assert_eq!(c.memory_budget, MemoryBudget::Bytes(2 << 30));
        assert_eq!(c.threads(), 8);
        let c = parse("memory_budget = \"unlimited\"").unwrap();
        assert_eq!(c.memory_budget, MemoryBudget::Unlimited);
        let c = parse("memory_budget = 1048576").unwrap();
        assert_eq!(c.memory_budget, MemoryBudget::Bytes(1 << 20));
        assert!(parse("").unwrap().threads() >= 1);
        assert_eq!(parse("").unwrap().read_mode(), crate::ReadMode::Mapped);
        assert_eq!(
            parse("mmap = true").unwrap().read_mode(),
            crate::ReadMode::Mapped
        );
        let c = parse("mmap = false").unwrap();
        assert_eq!(c.read_mode(), crate::ReadMode::Positional);
    }

    #[test]
    fn bad_config_is_an_error() {
        for text in [
            "memory_budget = \"lots\"",
            "memory_budget = \"-1GiB\"",
            "memory_budget = 0",
            "memory_budget = -5",
            "threads = 0",
            "threads = \"many\"",
            "mmap = \"no\"",
            "index_dirr = \"/x\"",
            "this is not toml",
        ] {
            assert!(
                matches!(parse(text), Err(ConfigError::Parse { .. })),
                "{text}"
            );
        }
    }

    #[test]
    fn missing_file_is_defaults_and_unreadable_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert_eq!(Config::load_from(&path).unwrap(), Config::default());
        std::fs::write(&path, "threads = 3\n").unwrap();
        assert_eq!(Config::load_from(&path).unwrap().threads(), 3);
        assert!(matches!(
            Config::load_from(dir.path()),
            Err(ConfigError::Read { .. })
        ));
    }

    #[test]
    fn config_path_can_come_from_the_environment() {
        let env = |k: &str| (k == CONFIG_ENV).then(|| std::ffi::OsString::from("/x/verne.toml"));
        assert_eq!(config_path_with(env), Some(PathBuf::from("/x/verne.toml")));
        let empty = |k: &str| (k == CONFIG_ENV).then(std::ffi::OsString::new);
        assert_eq!(
            config_path_with(empty),
            dirs::config_dir().map(|d| d.join("config.toml"))
        );
    }

    #[test]
    fn app_id_is_its_parts() {
        assert_eq!(
            APP_ID,
            format!("{APP_QUALIFIER}.{APP_ORGANIZATION}.{APP_NAME}")
        );
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn app_dirs_sit_under_the_base_folders() {
        let base = Path::new("base");
        let (config, cache) = (dirs::config_dir_in(base), dirs::cache_dir_in(base));
        if cfg!(target_os = "macos") {
            assert_eq!(config, base.join("com.github.bakageddy.verne"));
            assert_eq!(cache, base.join("com.github.bakageddy.verne"));
        } else if cfg!(windows) {
            assert_eq!(config, base.join("bakageddy").join("verne").join("config"));
            assert_eq!(cache, base.join("bakageddy").join("verne").join("cache"));
        } else {
            assert_eq!(config, base.join("verne"));
            assert_eq!(cache, base.join("verne"));
        }
    }

    /// The layout above is the one `directories` uses for this identifier. Only compares
    /// paths; reads the environment, writes nothing.
    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn app_dirs_match_the_directories_crate() {
        let (Some(base), Some(project)) = (
            directories::BaseDirs::new(),
            directories::ProjectDirs::from(APP_QUALIFIER, APP_ORGANIZATION, APP_NAME),
        ) else {
            return;
        };
        assert_eq!(dirs::config_dir_in(base.config_dir()), project.config_dir());
        assert_eq!(dirs::cache_dir_in(base.cache_dir()), project.cache_dir());
    }

    #[test]
    fn sizes_parse() {
        let cases: &[(&str, Option<u64>)] = &[
            ("2GiB", Some(2 << 30)),
            ("2gib", Some(2 << 30)),
            ("512 MiB", Some(512 << 20)),
            ("1.5GiB", Some(3 << 29)),
            ("1.5GB", Some(1_500_000_000)),
            ("0.5k", Some(512)),
            ("1048576", Some(1 << 20)),
            ("10B", Some(10)),
            ("3T", Some(3 << 40)),
            ("", None),
            ("GiB", None),
            (".", None),
            ("1.2.3GiB", None),
            ("2 GiBs", None),
            ("-1GiB", None),
            ("99999999999TiB", None),
        ];
        for &(s, want) in cases {
            assert_eq!(parse_size(s), want, "{s}");
        }
    }

    #[test]
    fn budgets_resolve_and_print() {
        assert_eq!(MemoryBudget::Auto.resolve_with(Some(16 << 30)), 8 << 30);
        assert_eq!(MemoryBudget::Auto.resolve_with(None), FALLBACK_BUDGET);
        assert_eq!(MemoryBudget::Unlimited.resolve_with(Some(1)), u64::MAX);
        assert_eq!(MemoryBudget::Bytes(5).resolve_with(Some(1)), 5);
        assert!(MemoryBudget::Auto.resolve() > 0);
        for b in [
            MemoryBudget::Auto,
            MemoryBudget::Unlimited,
            MemoryBudget::Bytes(2 << 30),
            MemoryBudget::Bytes(3 << 20),
            MemoryBudget::Bytes(12_345),
        ] {
            assert_eq!(b.to_string().parse::<MemoryBudget>(), Ok(b));
        }
        assert_eq!(MemoryBudget::Bytes(2 << 30).to_string(), "2GiB");
        assert!("0".parse::<MemoryBudget>().is_err());
    }
}
