//! `verne serve`: the browser build's page and, when given, a dump, on 127.0.0.1 only.
//!
//! With a dump everything is under a random token, which is what keeps the dump from anyone
//! who can reach the port and from other pages in the same browser. Paths (everything else,
//! a wrong token included, is an empty 404):
//! - `/<token>/` and the site's files (`.br` / `.gz` siblings sent when accepted);
//! - `/<token>/dump`: the dump, with HTTP Range;
//! - `/<token>/dump.json`: its file name and length.
//!
//! Without a dump there is nothing secret to guard, so there is no token: the site is at `/`,
//! and `/dump` and `/dump.json` are 404.
//!
//! A `Host` other than `127.0.0.1:<port>` or `localhost:<port>` gets 403 (DNS rebinding).
//! Nothing about requests is logged: the dump can hold secrets.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse as _, Response};
use axum::serve::ListenerExt as _;
use tower_http::services::{ServeDir, ServeFile};

use crate::output;

/// The environment variable naming the site directory.
const WEB_DIR_ENV: &str = "VERNE_WEB_DIR";

/// Bytes read from the dump at a time.
const DUMP_CHUNK: usize = 1 << 20;

/// What `verne serve` was given.
#[derive(Debug)]
pub(crate) struct Args<'a> {
    pub(crate) dump: Option<&'a Path>,
    pub(crate) port: u16,
    pub(crate) site: Option<&'a Path>,
}

/// The site directory: `--site`, else `VERNE_WEB_DIR`, else `web` next to the executable.
fn site_dir(flag: Option<&Path>) -> anyhow::Result<PathBuf> {
    if let Some(p) = flag {
        return Ok(p.to_path_buf());
    }
    if let Some(p) = std::env::var_os(WEB_DIR_ENV).filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    let exe = std::env::current_exe().context("finding the executable")?;
    Ok(exe
        .parent()
        .map_or_else(|| PathBuf::from("web"), |d| d.join("web")))
}

/// 128 random bits from the OS, in hex.
fn token() -> anyhow::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no random bytes from the OS: {e}"))?;
    let mut s = String::with_capacity(32);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    Ok(s)
}

/// What every request is checked against.
#[derive(Debug)]
struct Guard {
    /// The `Host` values a request may carry.
    hosts: [HeaderValue; 2],
    /// `/<token>` without its slash, which the nested site would otherwise answer (`None`
    /// when there is no token).
    bare_root: Option<String>,
    /// The `Cache-Control` of every response: `no-store` with a dump, so nothing of it is
    /// kept; `no-cache` without one, so the browser keeps the site's files and asks whether
    /// they changed instead of fetching them again.
    cache: HeaderValue,
}

/// Refuses requests for another host (403) and adds the headers every response carries.
async fn guard(State(g): State<Arc<Guard>>, req: Request, next: Next) -> Response {
    let known = req
        .headers()
        .get(header::HOST)
        .is_some_and(|h| g.hosts.contains(h));
    let mut res = if !known {
        StatusCode::FORBIDDEN.into_response()
    } else if g.bare_root.as_deref() == Some(req.uri().path()) {
        StatusCode::NOT_FOUND.into_response()
    } else {
        next.run(req).await
    };
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, g.cache.clone());
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    res
}

/// The served dump: its path and its `dump.json`.
#[derive(Debug)]
struct Dump<'a> {
    path: &'a Path,
    json: String,
}

/// The dump's `dump.json`, after checking that it is a readable file.
fn describe(path: &Path) -> anyhow::Result<String> {
    let meta = std::fs::File::open(path)
        .and_then(|f| f.metadata())
        .with_context(|| format!("reading {}", path.display()))?;
    if !meta.is_file() {
        anyhow::bail!("not a file: {}", path.display());
    }
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    Ok(serde_json::json!({ "name": name, "bytes": meta.len() }).to_string())
}

/// The routes: with a dump, everything under `/<token>/`; without one, the site at `/` (it
/// holds nothing secret, so there is nothing for a token to guard).
fn router(token: &str, site: &Path, dump: Option<Dump<'_>>, hosts: [HeaderValue; 2]) -> Router {
    let state = Arc::new(Guard {
        hosts,
        bare_root: dump.is_some().then(|| format!("/{token}")),
        cache: HeaderValue::from_static(if dump.is_some() {
            "no-store"
        } else {
            "no-cache"
        }),
    });
    let index = ServeFile::new(site.join("index.html"))
        .precompressed_br()
        .precompressed_gzip();
    // Directories are not listed and get no index: only the root has one.
    let files = ServeDir::new(site)
        .append_index_html_on_directories(false)
        .precompressed_br()
        .precompressed_gzip();
    // A router as the nested service sees the path after the token: `/` is the root.
    let site = Router::new()
        .route_service("/", index)
        .fallback_service(files);
    let routes = if let Some(Dump { path, json }) = dump {
        let info = move || {
            let body = json.clone();
            async move { ([(header::CONTENT_TYPE, "application/json")], body) }
        };
        Router::new()
            .route_service(
                &format!("/{token}/dump"),
                ServeFile::new(path).with_buf_chunk_size(DUMP_CHUNK),
            )
            .route(&format!("/{token}/dump.json"), axum::routing::get(info))
            .nest_service(&format!("/{token}"), site)
    } else {
        // Not left to the site, whose files could answer these paths.
        let none = || async { StatusCode::NOT_FOUND };
        site.route("/dump", axum::routing::any(none))
            .route("/dump.json", axum::routing::any(none))
    };
    routes.layer(middleware::from_fn_with_state(state, guard))
}

/// `verne serve [<dump>] [--port N] [--site DIR]`: serves until killed.
pub(crate) fn run(args: &Args<'_>) -> anyhow::Result<()> {
    let site = site_dir(args.site)?;
    if !site.join("index.html").is_file() {
        anyhow::bail!(
            "no index.html in {}: the site has to be built first (or give --site or {WEB_DIR_ENV})",
            site.display()
        );
    }
    let dump = match args.dump {
        Some(path) => Some(Dump {
            path,
            json: describe(path)?,
        }),
        None => None,
    };
    let token = token()?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .context("starting the server's runtime")?;
    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", args.port))
            .await
            .with_context(|| format!("listening on 127.0.0.1:{}", args.port))?;
        let port = listener.local_addr()?.port();
        let hosts = [
            HeaderValue::from_str(&format!("127.0.0.1:{port}"))?,
            HeaderValue::from_str(&format!("localhost:{port}"))?,
        ];
        let url = if dump.is_some() {
            format!("http://127.0.0.1:{port}/{token}/\n")
        } else {
            format!("http://127.0.0.1:{port}/ (no dump served)\n")
        };
        let app = router(&token, &site, dump, hosts);
        output::text(&url)?;
        // Without TCP_NODELAY each small response waits for the client's delayed ACK: about
        // 40 ms per Range request.
        let listener = listener.tap_io(|tcp| {
            let _ = tcp.set_nodelay(true);
        });
        axum::serve(listener, app).await.context("serving")?;
        Ok(())
    })
}
