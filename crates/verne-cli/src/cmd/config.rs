//! `verne config path|show`.

use serde_json::json;
use verne_store::ReadMode;
use verne_store::config::{FILE_BACKED_ABOVE, MemoryBudget, StorageMode};
use verne_store::index::RootSource;

use super::Context;
use crate::output::{self, Format};

/// `verne config path`: where the config file is read from (it may not exist).
pub(crate) fn path(ctx: &Context) -> anyhow::Result<()> {
    let p = ctx.config_path.as_ref().map(|p| p.display().to_string());
    let exists = ctx.config_path.as_ref().is_some_and(|p| p.is_file());
    match ctx.format {
        Format::Json => output::json(&json!({
            "format": "verne-config-path/1",
            "path": p,
            "exists": exists,
        })),
        Format::Table => output::text(&format!(
            "{}\n",
            p.unwrap_or_else(|| "(no config directory)".to_owned())
        )),
    }
}

fn root_source(s: RootSource) -> &'static str {
    match s {
        RootSource::Explicit => "--index-dir",
        RootSource::Env => verne_store::index::INDEX_DIR_ENV,
        RootSource::Config => "config file",
        RootSource::Default => "default",
    }
}

fn budget(b: MemoryBudget) -> String {
    match b {
        MemoryBudget::Auto => format!("auto ({})", output::bytes(b.resolve())),
        MemoryBudget::Unlimited => "unlimited".to_owned(),
        MemoryBudget::Bytes(n) => output::bytes(n),
    }
}

fn storage(s: StorageMode) -> String {
    match s {
        StorageMode::Auto => format!(
            "auto (file-backed above {})",
            output::bytes(FILE_BACKED_ABOVE)
        ),
        StorageMode::Memory | StorageMode::File => s.to_string(),
    }
}

/// `verne config show`: the effective settings and where each came from.
pub(crate) fn show(ctx: &Context) -> anyhow::Result<()> {
    let c = &ctx.config;
    let threads = c.threads();
    let threads_from = if c.threads.is_some() {
        "config file"
    } else {
        "default"
    };
    let storage_from = if c.storage.is_some() {
        "config file"
    } else {
        "default"
    };
    let mmap_from = if c.mmap.is_some() {
        "config file"
    } else {
        "default"
    };
    // Read by the desktop app only; shown here like the other keys.
    let theme = c.theme.as_deref().unwrap_or("system");
    let theme_from = if c.theme.is_some() {
        "config file"
    } else {
        "default"
    };
    match ctx.format {
        Format::Json => output::json(&json!({
            "format": "verne-config-show/1",
            "config_file": ctx.config_path.as_ref().map(|p| p.display().to_string()),
            "index_dir": ctx.root.dir().display().to_string(),
            "index_dir_from": root_source(ctx.root.source()),
            "threads": threads,
            "threads_from": threads_from,
            "memory_budget_bytes": c.memory_budget.resolve(),
            "storage": c.storage().to_string(),
            "storage_from": storage_from,
            "mmap": c.read_mode() == ReadMode::Mapped,
            "mmap_from": mmap_from,
            "theme": theme,
            "theme_from": theme_from,
        })),
        Format::Table => output::text(&output::fields(&[
            (
                "config file",
                ctx.config_path
                    .as_ref()
                    .map_or_else(|| "(none)".to_owned(), |p| p.display().to_string()),
            ),
            (
                "index dir",
                format!(
                    "{} ({})",
                    ctx.root.dir().display(),
                    root_source(ctx.root.source())
                ),
            ),
            ("threads", format!("{threads} ({threads_from})")),
            ("memory budget", budget(c.memory_budget)),
            (
                "storage",
                format!("{} ({storage_from})", storage(c.storage())),
            ),
            (
                "mmap",
                format!("{} ({mmap_from})", c.read_mode() == ReadMode::Mapped),
            ),
            ("theme", format!("{theme} ({theme_from})")),
        ])),
    }
}
