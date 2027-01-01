//! Canonical source-path resolver for operator-owned session artifacts.
//!
//! Catalog reads, source indexing, and migration identity manifests must open
//! only paths that resolve under approved roots after canonicalize. This is the
//! containment boundary that closes path-traversal taint at runtime.
//!
//! Approved roots (when present on the machine):
//! - `~/.claude/projects`
//! - `~/.codex/sessions`
//! - `~/.cursor/projects`
//! - `~/.grok/sessions`
//! - `~/.gemini/tmp`
//! - `~/.gemini/antigravity-cli/conversations` (Antigravity CLI / agy)
//! - `~/.gemini/antigravity/conversations` (Antigravity IDE / agy)
//! - `~/.junie/sessions`
//! - `~/.kimi-code/sessions`
//! - `~/.copilot/session-state`
//! - `~/.omp/agent/sessions`
//! - `~/.pi/agent/sessions`
//! - `~/.vibecrafted/control_plane/runtime_runs`
//! - `~/.x9bus/agent-bridge/buses` (x9bus bus ledgers)
//! - `~/.x9bus/transcriptions` (x9bus dictated takes)
//! - `~/.codescribe/agent-bridge/buses` and `~/.codescribe/transcriptions`
//!   (the same, recorded before the rename to x9bus)
//! - the active AICX home (`$AICX_HOME` / `~/.aicx`)
//!
//! Unit tests register their tempfile roots explicitly via [`SourceAllowlist::from_roots`]
//! or [`SourceAllowlist::for_operator`] with a scratch `user_home` / `aicx_home`.

use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow};

/// Default relative roots under the operator home that may host session sources.
pub const DEFAULT_SOURCE_ROOT_RELATIVE: &[&str] = &[
    ".claude/projects",
    ".codex/sessions",
    ".codex/archived_sessions",
    ".cursor/projects",
    ".grok/sessions",
    ".gemini/tmp",
    ".gemini/antigravity-cli/conversations",
    ".gemini/antigravity/conversations",
    ".junie/sessions",
    ".kimi-code/sessions",
    ".copilot/session-state",
    ".omp/agent/sessions",
    ".pi/agent/sessions",
    ".vibecrafted/control_plane/runtime_runs",
    // `importers::codescribe_bus::BUS_ROOTS_RELATIVE` and
    // `importers::codescribe::TRANSCRIPTIONS_ROOTS_RELATIVE`; tests pin them.
    ".x9bus/agent-bridge/buses",
    ".x9bus/transcriptions",
    ".codescribe/agent-bridge/buses",
    ".codescribe/transcriptions",
];

/// Where the active session source root came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceRootOrigin {
    Cli,
    Env,
    Config,
    OsHomeImplicit,
}

impl SourceRootOrigin {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "--source-root",
            Self::Env => "AICX_SOURCE_ROOT",
            Self::Config => "[sources].root",
            Self::OsHomeImplicit => "OS home (implicit)",
        }
    }
}

#[derive(Debug, Clone)]
struct ConfiguredSourceRoot {
    path: PathBuf,
    origin: SourceRootOrigin,
    isolate: bool,
}

static SOURCE_ROOT: std::sync::OnceLock<ConfiguredSourceRoot> = std::sync::OnceLock::new();
static IMPLICIT_HOME_NOTICE_EMITTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn emit_implicit_home_notice_once(aicx_home: &Path, os_home: Option<&Path>) {
    let Some(real_home) = os_home else {
        return;
    };
    if IMPLICIT_HOME_NOTICE_EMITTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    eprintln!(
        "aicx: note: AICX_HOME is set to {}, but session sources still read from OS home {} (origin: {}); to isolate sources set AICX_SOURCE_ROOT=<abs path> or [sources].root in {}/config.toml",
        aicx_home.display(),
        real_home.display(),
        SourceRootOrigin::OsHomeImplicit.as_str(),
        aicx_home.display(),
    );
}

/// Resolve the session source layout once at CLI or server startup.
pub fn configure_source_root(cli: Option<PathBuf>) -> Result<()> {
    let configured = if let Some(path) = cli {
        Some((path, SourceRootOrigin::Cli, true))
    } else if let Some(path) = std::env::var_os("AICX_SOURCE_ROOT")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        Some((path, SourceRootOrigin::Env, true))
    } else {
        let aicx_home = crate::aicx_home::resolve()?;
        let isolate = configured_source_isolation_for(&aicx_home)?;
        configured_source_root_for(&aicx_home)?
            .map(|path| (path, SourceRootOrigin::Config, isolate))
    };
    let Some((path, origin, isolate)) = configured else {
        return Ok(());
    };
    reject_traversal(&path)?;
    anyhow::ensure!(
        path.is_absolute(),
        "source root must be absolute: {}",
        path.display()
    );
    // A configured volume can disappear between runs. Keep its absolute
    // name for the catalog, but register read access only to present roots.
    let root = match path.canonicalize() {
        Ok(root) => root,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => path,
        Err(e) => return Err(e).context("source root is unavailable"),
    };
    anyhow::ensure!(
        !root.try_exists()? || root.is_dir(),
        "source root is not a directory: {}",
        root.display()
    );

    let mut provider_roots = Vec::new();
    let mut missing_relatives = Vec::new();
    for relative in DEFAULT_SOURCE_ROOT_RELATIVE {
        let candidate = root.join(relative);
        if provider_unavailable(&candidate) {
            if matches!(candidate.try_exists(), Ok(false)) {
                missing_relatives.push(*relative);
            }
            continue;
        }
        let canonical = candidate.canonicalize()?;
        anyhow::ensure!(
            canonical.starts_with(&root) && canonical.is_dir(),
            "provider directory escapes source root or is not a directory: {}",
            candidate.display()
        );
        provider_roots.push(canonical);
    }
    if origin == SourceRootOrigin::Config && !isolate {
        if let Some(os_home) = crate::os_user_home()
            && let Ok(os_root) = os_home.canonicalize()
            && os_root != root
        {
            for relative in missing_relatives {
                let fallback = os_root.join(relative);
                if fallback.try_exists().unwrap_or(false)
                    && let Ok(canonical) = fallback.canonicalize()
                    && canonical.starts_with(&os_root)
                    && canonical.is_dir()
                    && !provider_roots.contains(&canonical)
                {
                    provider_roots.push(canonical);
                }
            }
        }
        let copilot_base = crate::os_user_home()
            .and_then(|h| h.canonicalize().ok())
            .unwrap_or_else(|| root.clone());
        let primary_copilot_exists = root.join(".copilot/session-state").try_exists()?;
        if copilot_base == root || !primary_copilot_exists {
            let copilot_fb = crate::session_catalog::copilot_session_root(&copilot_base);
            if copilot_fb.try_exists().unwrap_or(false)
                && let Ok(canonical) = copilot_fb.canonicalize()
                && canonical.is_dir()
                && !provider_roots.contains(&canonical)
            {
                provider_roots.push(canonical);
            }
        }
    }
    if provider_roots.is_empty() {
        #[cfg(feature = "app")]
        let cataloged = {
            let linked_root = offline_link_target(&root);
            crate::catalog::read_entries_at(&crate::aicx_home::resolve()?)?
                .iter()
                .any(|entry| {
                    let path = Path::new(&entry.source_path);
                    DEFAULT_SOURCE_ROOT_RELATIVE.iter().any(|rel| {
                        path.starts_with(root.join(rel))
                            || linked_root
                                .as_ref()
                                .is_some_and(|target| path.starts_with(target.join(rel)))
                    })
                })
        };
        #[cfg(not(feature = "app"))]
        let cataloged = false;
        anyhow::ensure!(
            cataloged,
            "no recognized provider directories under source root: {}",
            root.display()
        );
    }
    aicx_parser::sanitize::register_session_read_roots(provider_roots)?;
    SOURCE_ROOT
        .set(ConfiguredSourceRoot {
            path: root,
            origin,
            isolate,
        })
        .map_err(|_| anyhow!("source root has already been configured"))
}

/// Non-mutating lookup of `[sources].isolate` in `<aicx_home>/config.toml`.
/// Defaults to `false` so `[sources].root` falls back per missing provider
/// store to the OS home unless strict isolation is requested.
pub fn configured_source_isolation_for(aicx_home: &Path) -> Result<bool> {
    let config = aicx_home.join("config.toml");
    if !config.try_exists()? {
        return Ok(false);
    }
    let body = read_under_aicx_home(aicx_home, &config)?;
    let value: toml::Value = toml::from_str(&body).context("parse AICX source configuration")?;
    let Some(isolate) = value
        .get("sources")
        .and_then(|sources| sources.get("isolate"))
    else {
        return Ok(false);
    };
    isolate
        .as_bool()
        .context("[sources].isolate must be a boolean")
}

/// Non-mutating lookup of `[sources].root` in `<aicx_home>/config.toml`.
pub fn configured_source_root_for(aicx_home: &Path) -> Result<Option<PathBuf>> {
    let config = aicx_home.join("config.toml");
    if !config.try_exists()? {
        return Ok(None);
    }
    let body = read_under_aicx_home(aicx_home, &config)?;
    let value: toml::Value = toml::from_str(&body).context("parse AICX source configuration")?;
    let Some(root) = value.get("sources").and_then(|sources| sources.get("root")) else {
        return Ok(None);
    };
    let root = root
        .as_str()
        .context("[sources].root must be an absolute path")?;
    let trimmed = root.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(trimmed);
    reject_traversal(&path)?;
    anyhow::ensure!(
        path.is_absolute(),
        "[sources].root must be an absolute path: {}",
        path.display()
    );
    Ok(Some(path))
}

fn explicit_source_root() -> Option<&'static ConfiguredSourceRoot> {
    SOURCE_ROOT.get()
}

/// Return the active source root and its origin when explicitly configured or
/// resolvable from `[sources].root` / OS home.
pub fn active_source_root_origin() -> SourceRootOrigin {
    if let Some(configured) = SOURCE_ROOT.get() {
        return configured.origin;
    }
    if crate::aicx_home::resolve()
        .ok()
        .and_then(|home| configured_source_root_for(&home).ok().flatten())
        .is_some()
    {
        return SourceRootOrigin::Config;
    }
    SourceRootOrigin::OsHomeImplicit
}

/// The home-shaped source layout, independent of the AICX output directory.
pub fn discovery_home() -> Option<PathBuf> {
    SOURCE_ROOT
        .get()
        .map(|configured| configured.path.clone())
        .or_else(|| {
            crate::aicx_home::resolve()
                .ok()
                .and_then(|home| configured_source_root_for(&home).ok().flatten())
        })
        .or_else(|| {
            let os_home = crate::os_user_home();
            if crate::aicx_home::is_explicit_env()
                && let Ok(aicx_home) = crate::aicx_home::resolve()
            {
                emit_implicit_home_notice_once(&aicx_home, os_home.as_deref());
            }
            os_home
        })
}

pub fn source_root_is_explicit() -> bool {
    SOURCE_ROOT.get().is_some()
}

/// True when the active source root forbids falling back to OS home for
/// unmirrored provider stores (`--source-root`, `AICX_SOURCE_ROOT`, or
/// `[sources].isolate = true`).
pub fn source_root_is_strict_isolation() -> bool {
    SOURCE_ROOT.get().is_some_and(|configured| {
        matches!(
            configured.origin,
            SourceRootOrigin::Cli | SourceRootOrigin::Env
        ) || configured.isolate
    })
}

fn paths_equal(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn os_home_fallback_for(home: &Path) -> Option<PathBuf> {
    let os_home = crate::os_user_home()?;
    if paths_equal(home, &os_home) {
        return None;
    }
    if let Some(configured) = SOURCE_ROOT.get() {
        return (configured.origin == SourceRootOrigin::Config
            && !configured.isolate
            && paths_equal(home, &configured.path))
        .then_some(os_home);
    }
    let aicx_home = crate::aicx_home::resolve().ok()?;
    let cfg_root = configured_source_root_for(&aicx_home).ok().flatten()?;
    let isolate = configured_source_isolation_for(&aicx_home).unwrap_or(false);
    (!isolate && paths_equal(home, &cfg_root)).then_some(os_home)
}

/// Resolve one relative provider store against `home`, falling back to OS home
/// only when `home` is a non-isolated `[sources].root` (`SourceRootOrigin::Config`)
/// that lacks `relative`.
pub fn resolve_relative_root(home: &Path, relative: &str) -> PathBuf {
    let primary = home.join(relative);
    match primary.try_exists() {
        Ok(true) | Err(_) => return primary,
        Ok(false) => {}
    }
    if let Some(os_home) = os_home_fallback_for(home) {
        let fallback = os_home.join(relative);
        match fallback.try_exists() {
            Ok(true) | Err(_) => return fallback,
            Ok(false) => {}
        }
    }
    primary
}

/// Resolve a list of relative provider stores against `home` with per-store
/// OS-home fallback when `home` is a non-isolated `[sources].root`.
pub fn resolve_relative_roots(home: &Path, relatives: &[&str]) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(relatives.len());
    for relative in relatives {
        let candidate = resolve_relative_root(home, relative);
        if !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    out
}

/// True when an existing catalog `source_path` belongs to `primary_home` or an
/// active OS-home fallback store under `[sources].root`.
pub fn catalog_path_matches_active_roots(path: &Path, primary_home: &Path) -> bool {
    if path.starts_with(primary_home) {
        return true;
    }
    if let Ok(canonical_home) = primary_home.canonicalize()
        && path.starts_with(&canonical_home)
    {
        return true;
    }
    // Keep catalog rows recorded under the canonical destination of a
    // disconnected source home. This check grants no source read access.
    #[cfg(feature = "app")]
    if provider_unavailable(primary_home)
        && offline_link_target(primary_home).is_some_and(|target| path.starts_with(target))
    {
        return true;
    }
    if let Some(os_home) = os_home_fallback_for(primary_home) {
        let os_canonical = os_home.canonicalize().unwrap_or_else(|_| os_home.clone());
        for rel in DEFAULT_SOURCE_ROOT_RELATIVE {
            if !primary_home.join(rel).try_exists().unwrap_or(false)
                && (path.starts_with(os_home.join(rel)) || path.starts_with(os_canonical.join(rel)))
            {
                return true;
            }
        }
        if !primary_home
            .join(".copilot/session-state")
            .try_exists()
            .unwrap_or(false)
        {
            let copilot_fb = crate::session_catalog::copilot_session_root(&os_home);
            if path.starts_with(&copilot_fb) {
                return true;
            }
            if let Ok(copilot_canonical) = copilot_fb.canonicalize()
                && path.starts_with(&copilot_canonical)
            {
                return true;
            }
        }
    } else if !source_root_is_strict_isolation() {
        let copilot_fb = crate::session_catalog::copilot_session_root(primary_home);
        if path.starts_with(&copilot_fb) {
            return true;
        }
        if let Ok(copilot_canonical) = copilot_fb.canonicalize()
            && path.starts_with(&copilot_canonical)
        {
            return true;
        }
    }
    false
}

pub fn provider_roots(agent: crate::session_catalog::AgentKind, home: &Path) -> Vec<PathBuf> {
    use crate::session_catalog::AgentKind;
    match agent {
        AgentKind::Claude => vec![resolve_relative_root(home, ".claude/projects")],
        AgentKind::Codex => {
            resolve_relative_roots(home, &[".codex/sessions", ".codex/archived_sessions"])
        }
        AgentKind::Gemini => vec![resolve_relative_root(home, ".gemini/tmp")],
        AgentKind::Grok => vec![resolve_relative_root(home, ".grok/sessions")],
        AgentKind::Junie => vec![resolve_relative_root(home, ".junie/sessions")],
        AgentKind::Kimi => vec![resolve_relative_root(home, ".kimi-code/sessions")],
        AgentKind::Cursor => vec![resolve_relative_root(home, ".cursor/projects")],
        AgentKind::Copilot => {
            if source_root_is_strict_isolation() {
                return vec![home.join(".copilot/session-state")];
            }
            if let Some(os_home) = os_home_fallback_for(home) {
                let primary = home.join(".copilot/session-state");
                match primary.try_exists() {
                    Ok(true) | Err(_) => vec![primary],
                    Ok(false) => {
                        let fallback = crate::session_catalog::copilot_session_root(&os_home);
                        match fallback.try_exists() {
                            Ok(true) | Err(_) => vec![fallback],
                            Ok(false) => vec![primary],
                        }
                    }
                }
            } else {
                vec![crate::session_catalog::copilot_session_root(home)]
            }
        }
        AgentKind::Omp => {
            resolve_relative_roots(home, &[".omp/agent/sessions", ".pi/agent/sessions"])
        }
        AgentKind::Agy => resolve_relative_roots(
            home,
            &[
                ".gemini/antigravity-cli/conversations",
                ".gemini/antigravity/conversations",
            ],
        ),
    }
}

/// A missing directory and a file blocking its path both hide the subtree.
/// Permission and other I/O errors are not evidence of an offline volume.
pub(crate) fn provider_unavailable(root: &Path) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    match root.metadata() {
        Ok(meta) => !meta.is_dir(),
        Err(error) => matches!(error.kind(), NotFound | NotADirectory),
    }
}

/// Maximum number of symlink hops followed while tracing an offline source root.
#[cfg(feature = "app")]
const MAX_OFFLINE_LINK_HOPS: usize = 40;

/// Owned path component for iterative symlink-chain resolution.
#[cfg(feature = "app")]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum OwnedComponent {
    Prefix(std::ffi::OsString),
    RootDir,
    CurDir,
    ParentDir,
    Normal(std::ffi::OsString),
}

#[cfg(feature = "app")]
impl OwnedComponent {
    fn from_component(component: Component<'_>) -> Self {
        match component {
            Component::Prefix(prefix) => Self::Prefix(prefix.as_os_str().to_os_string()),
            Component::RootDir => Self::RootDir,
            Component::CurDir => Self::CurDir,
            Component::ParentDir => Self::ParentDir,
            Component::Normal(part) => Self::Normal(part.to_os_string()),
        }
    }
}

/// A pre-upgrade catalog can contain only the canonical path. Recover its
/// prefix by following symlink chains along the path, even when links are
/// above the provider, stopping on loops or after `MAX_OFFLINE_LINK_HOPS`.
#[cfg(feature = "app")]
pub(crate) fn offline_link_target(root: &Path) -> Option<PathBuf> {
    use std::collections::{HashSet, VecDeque};

    let mut pending: VecDeque<OwnedComponent> = if root.is_absolute() {
        root.components()
            .map(OwnedComponent::from_component)
            .collect()
    } else {
        std::env::current_dir()
            .ok()?
            .join(root)
            .components()
            .map(OwnedComponent::from_component)
            .collect()
    };

    let mut resolved = PathBuf::new();
    let mut seen: HashSet<(PathBuf, Vec<OwnedComponent>)> = HashSet::new();
    let mut hops = 0usize;

    while let Some(component) = pending.pop_front() {
        match component {
            OwnedComponent::Prefix(prefix) => resolved.push(prefix),
            OwnedComponent::RootDir => resolved.push(std::path::MAIN_SEPARATOR_STR),
            OwnedComponent::CurDir => {}
            OwnedComponent::ParentDir => {
                resolved.pop();
            }
            OwnedComponent::Normal(part) => {
                resolved.push(&part);
                if let Ok(target) = resolved.read_link() {
                    if hops >= MAX_OFFLINE_LINK_HOPS {
                        return None;
                    }
                    let state = (resolved.clone(), pending.iter().cloned().collect());
                    if !seen.insert(state) {
                        return None;
                    }
                    hops += 1;
                    if target.is_absolute() {
                        resolved.clear();
                    } else {
                        resolved.pop();
                    }
                    let target_components: Vec<OwnedComponent> = target
                        .components()
                        .map(OwnedComponent::from_component)
                        .collect();
                    for comp in target_components.into_iter().rev() {
                        pending.push_front(comp);
                    }
                }
            }
        }
    }

    if hops == 0 {
        return None;
    }
    resolved.parent()?;
    Some(resolved)
}

/// Allowlist of approved roots for readable session/catalog artifacts.
#[derive(Debug, Clone)]
pub struct SourceAllowlist {
    /// Existing roots, preferred as already-canonical paths when possible.
    roots: Vec<PathBuf>,
    // Previous canonical destinations are evidence of absence only. They
    // must never become read roots for contains() or resolve_file().
    #[cfg(feature = "app")]
    unavailable_targets: Vec<PathBuf>,
    active_root: Option<PathBuf>,
    origin: Option<SourceRootOrigin>,
    aicx_home: Option<PathBuf>,
}

impl SourceAllowlist {
    /// Build the production allowlist for one operator user + one AICX home.
    pub fn for_operator(user_home: &Path, aicx_home: &Path) -> Self {
        let (effective_root, origin, isolate) = if let Some(configured) = explicit_source_root() {
            (
                configured.path.clone(),
                configured.origin,
                configured.isolate,
            )
        } else if let Ok(Some(configured_root)) = configured_source_root_for(aicx_home) {
            let canonical = configured_root.canonicalize().unwrap_or(configured_root);
            let isolate = configured_source_isolation_for(aicx_home).unwrap_or(false);
            (canonical, SourceRootOrigin::Config, isolate)
        } else {
            (
                user_home.to_path_buf(),
                SourceRootOrigin::OsHomeImplicit,
                false,
            )
        };
        let fallback_home = if origin == SourceRootOrigin::Config && !isolate {
            if !paths_equal(user_home, &effective_root) {
                Some(user_home.to_path_buf())
            } else {
                crate::os_user_home().filter(|os| !paths_equal(os, &effective_root))
            }
        } else {
            None
        };
        let mut roots = Vec::with_capacity(DEFAULT_SOURCE_ROOT_RELATIVE.len() * 2 + 3);
        for rel in DEFAULT_SOURCE_ROOT_RELATIVE {
            let primary = effective_root.join(rel);
            let primary_present = primary.try_exists().unwrap_or(false);
            roots.push(primary);
            if !primary_present && let Some(ref fb) = fallback_home {
                roots.push(fb.join(rel));
            }
        }
        if origin == SourceRootOrigin::OsHomeImplicit
            || (origin == SourceRootOrigin::Config && !isolate && fallback_home.is_none())
        {
            roots.push(crate::session_catalog::copilot_session_root(
                &effective_root,
            ));
        } else if let Some(ref fb) = fallback_home
            && !effective_root
                .join(".copilot/session-state")
                .try_exists()
                .unwrap_or(false)
        {
            roots.push(crate::session_catalog::copilot_session_root(fb));
        }
        roots.push(aicx_home.to_path_buf());
        let mut allow = Self::from_roots(roots);
        allow.active_root = Some(effective_root);
        allow.origin = Some(origin);
        allow.aicx_home = Some(aicx_home.to_path_buf());
        allow
    }

    /// Explicit roots (tests, narrow catalog-only reads under AICX home).
    pub fn from_roots(roots: impl IntoIterator<Item = PathBuf>) -> Self {
        let mut seen = Vec::new();
        for root in roots {
            if !seen.iter().any(|existing: &PathBuf| existing == &root) {
                seen.push(root);
            }
        }
        Self {
            roots: seen,
            #[cfg(feature = "app")]
            unavailable_targets: Vec::new(),
            active_root: None,
            origin: None,
            aicx_home: None,
        }
    }

    /// Roots currently configured (may not exist yet).
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    #[cfg(feature = "app")]
    pub(crate) fn remember_unavailable_target(&mut self, target: PathBuf) {
        self.unavailable_targets.push(target);
    }

    /// Only an unavailable provider directory (including a dangling mount link)
    /// makes the status of its descendants unknown. A missing child, denied
    /// access or a link outside a present root does not authorize reuse.
    #[cfg(feature = "app")]
    pub(crate) fn unavailable_root(&self, path: impl AsRef<Path>) -> Option<&Path> {
        let path = path.as_ref();
        reject_traversal(path).ok()?;
        self.roots
            .iter()
            .filter(|root| path != *root && path.starts_with(root) && provider_unavailable(root))
            .chain(
                self.unavailable_targets
                    .iter()
                    .filter(|target| path.starts_with(target)),
            )
            .max_by_key(|root| root.as_os_str().len())
            .map(PathBuf::as_path)
    }

    /// Distinguish deletion under a source root from denied access, a broken
    /// link or a path that the operator no longer allows.
    pub(crate) fn missing_under_root(&self, path: &Path) -> bool {
        if reject_traversal(path).is_err() {
            return false;
        }
        for ancestor in path.ancestors() {
            match ancestor.symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Ok(_) if ancestor != path => {
                    return ancestor.canonicalize().is_ok_and(|parent| {
                        parent.is_dir() && self.contains(&parent).unwrap_or(false)
                    });
                }
                _ => return false,
            }
        }
        false
    }

    /// Canonicalize `candidate`, require a regular file, and prove containment
    /// under one approved root. Rejects `..` components, missing paths, non-files,
    /// and symlink escapes that land outside the allowlist.
    pub fn resolve_file<P: AsRef<Path>>(&self, candidate: P) -> Result<PathBuf> {
        let candidate = candidate.as_ref();
        reject_traversal(candidate)?;
        let canonical = candidate.canonicalize().map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                anyhow!("source path does not exist: {}", candidate.display())
            } else {
                anyhow::Error::new(err)
                    .context(format!("canonicalize source path {}", candidate.display()))
            }
        })?;
        if !canonical.is_file() {
            return Err(anyhow!(
                "source path is not a regular file: {}",
                canonical.display()
            ));
        }
        if !self.contains(&canonical)? {
            let (active_root_display, origin) = match (&self.active_root, self.origin) {
                (Some(root), Some(origin)) => (root.display().to_string(), origin),
                _ => match explicit_source_root() {
                    Some(configured) => (configured.path.display().to_string(), configured.origin),
                    None => (
                        self.roots
                            .first()
                            .map(|root| root.display().to_string())
                            .unwrap_or_else(|| "<none>".to_string()),
                        SourceRootOrigin::OsHomeImplicit,
                    ),
                },
            };
            let config_path_display = self
                .aicx_home
                .as_deref()
                .map(|home| home.join("config.toml").display().to_string())
                .unwrap_or_else(|| "<AICX_HOME>/config.toml".to_string());
            return Err(anyhow!(
                "source path escapes approved roots: {} (active root: {} [origin: {:?} / {}]; remediate with --source-root <abs path>, AICX_SOURCE_ROOT=<abs path>, or `[sources]\\nroot = \"<abs path>\"` in {})",
                canonical.display(),
                active_root_display,
                origin,
                origin.as_str(),
                config_path_display,
            ));
        }
        Ok(canonical)
    }

    /// Open a readable file only after [`Self::resolve_file`].
    pub fn open_file<P: AsRef<Path>>(&self, candidate: P) -> Result<File> {
        let validated = self.resolve_file(candidate)?;
        open_validated_canonical(validated)
    }

    /// Read an entire file as UTF-8 after validation.
    pub fn read_to_string<P: AsRef<Path>>(&self, candidate: P) -> Result<String> {
        let validated = self.resolve_file(candidate)?;
        let mut file = open_validated_canonical(validated.clone())?;
        let mut buf = String::new();
        file.read_to_string(&mut buf)
            .with_context(|| format!("read validated source {}", validated.display()))?;
        Ok(buf)
    }

    /// Read raw bytes after validation (catalog fingerprint, binary-safe).
    pub fn read_bytes<P: AsRef<Path>>(&self, candidate: P) -> Result<Vec<u8>> {
        let validated = self.resolve_file(candidate)?;
        let mut file = open_validated_canonical(validated.clone())?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)
            .with_context(|| format!("read validated source {}", validated.display()))?;
        Ok(buf)
    }

    fn contains(&self, canonical_path: &Path) -> Result<bool> {
        // Strict containment only. Temp paths are accepted solely when an
        // explicit root under tempfile was registered (unit tests pass their
        // scratch aicx_home / agent roots). A bare `/tmp` free-for-all would
        // re-open symlink and outside-root escapes.
        for root in &self.roots {
            if is_path_within_root(canonical_path, root)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Convenience: resolve + open using the live operator home + AICX home.
pub fn open_operator_source(candidate: &Path) -> Result<File> {
    let user_home = discovery_home().context("resolve source home")?;
    let aicx_home = crate::aicx_home::resolve()?;
    SourceAllowlist::for_operator(&user_home, &aicx_home).open_file(candidate)
}

/// Convenience: resolve a catalog entry source path under the live allowlist.
pub fn resolve_operator_source(candidate: &Path) -> Result<PathBuf> {
    let user_home = discovery_home().context("resolve source home")?;
    let aicx_home = crate::aicx_home::resolve()?;
    SourceAllowlist::for_operator(&user_home, &aicx_home).resolve_file(candidate)
}

/// Resolve a path that must live under a single AICX home (catalog, extracts,
/// migration manifests). Narrower than the full operator allowlist.
pub fn resolve_under_aicx_home(aicx_home: &Path, candidate: &Path) -> Result<PathBuf> {
    SourceAllowlist::from_roots([aicx_home.to_path_buf()]).resolve_file(candidate)
}

pub fn open_under_aicx_home(aicx_home: &Path, candidate: &Path) -> Result<File> {
    SourceAllowlist::from_roots([aicx_home.to_path_buf()]).open_file(candidate)
}

pub fn read_under_aicx_home(aicx_home: &Path, candidate: &Path) -> Result<String> {
    SourceAllowlist::from_roots([aicx_home.to_path_buf()]).read_to_string(candidate)
}

pub fn read_bytes_under_aicx_home(aicx_home: &Path, candidate: &Path) -> Result<Vec<u8>> {
    SourceAllowlist::from_roots([aicx_home.to_path_buf()]).read_bytes(candidate)
}

/// Open a path that has already passed [`SourceAllowlist::resolve_file`].
///
/// Re-canonicalize immediately before open so static path-traversal analysis
/// treats the open target as a sanitizer output (canonical absolute path under
/// an already-proven allowlist root), not the original candidate string.
fn open_validated_canonical(validated: PathBuf) -> Result<File> {
    let display = validated.display().to_string();
    let canonical = validated
        .canonicalize()
        .with_context(|| format!("re-canonicalize validated source {display}"))?;
    std::fs::OpenOptions::new()
        .read(true)
        .open(&canonical)
        .with_context(|| format!("open validated source {}", canonical.display()))
}

fn reject_traversal(path: &Path) -> Result<()> {
    let text = path.to_string_lossy();
    if text.split(['/', '\\']).any(|segment| segment == "..") {
        return Err(anyhow!(
            "path contains traversal segment: {}",
            path.display()
        ));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(anyhow!(
            "path contains parent-dir component: {}",
            path.display()
        ));
    }
    Ok(())
}

/// True when `canonical_path` is the root itself or a descendant after both
/// sides are canonicalized (symlink-safe containment).
fn is_path_within_root(canonical_path: &Path, root: &Path) -> Result<bool> {
    if !root.exists() {
        return Ok(false);
    }
    let canonical_root = root
        .canonicalize()
        .with_context(|| format!("canonicalize approved root {}", root.display()))?;
    Ok(canonical_path.starts_with(&canonical_root))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_dir(label: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "aicx-source-path-{label}-{}-{n}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[cfg(all(unix, feature = "app"))]
    #[test]
    fn offline_link_target_preserves_suffix_and_stops_at_forty_links() {
        use std::os::unix::fs::symlink;

        // Canonicalize first so a system temporary directory alias does not
        // count as one of the links under test.
        let root = test_dir("offline-depth").canonicalize().unwrap();
        let missing = root.join("offline");
        assert_eq!(offline_link_target(&missing), None);
        symlink("/", root.join("root")).unwrap();
        assert_eq!(offline_link_target(&root.join("root")), None);

        let mut target = missing.clone();
        for hop in 1..=41 {
            let link = root.join(format!("link-{hop}"));
            if hop % 2 == 0 {
                symlink(target.file_name().unwrap(), &link).unwrap();
            } else {
                symlink(&target, &link).unwrap();
            }
            assert_eq!(
                offline_link_target(&link.join("logs/sessions")),
                (hop <= 40).then(|| missing.join("logs/sessions")),
                "hop {hop}"
            );
            target = link;
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(all(unix, feature = "app"))]
    #[test]
    fn offline_link_target_rejects_cycles() {
        use std::os::unix::fs::symlink;

        let root = test_dir("offline-cycle");
        for (link, target) in [("a", "b"), ("b", "a"), ("self", "self")] {
            symlink(target, root.join(link)).unwrap();
        }
        for link in ["a", "b", "self"] {
            assert_eq!(offline_link_target(&root.join(link)), None);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn accepts_file_under_approved_root() {
        let root = test_dir("ok");
        let aicx = root.join(".aicx");
        let src_root = root.join(".claude").join("projects");
        fs::create_dir_all(&src_root).unwrap();
        let file = src_root.join("session.jsonl");
        fs::write(&file, b"hello").unwrap();
        let allow = SourceAllowlist::for_operator(&root, &aicx);
        let resolved = allow.resolve_file(&file).unwrap();
        assert_eq!(fs::read_to_string(&resolved).unwrap(), "hello");
        let body = allow.read_to_string(&file).unwrap();
        assert_eq!(body, "hello");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn accepts_kimi_wire_under_approved_root() {
        // Regression (kimi_unindexed=N on 0.13.1): the allowlist lacking
        // `.kimi-code/sessions` made `aicx index` skip every kimi lane at the
        // containment boundary, so search coverage reported them unindexed
        // forever no matter how often the index was rebuilt.
        let root = test_dir("kimi");
        let aicx = root.join(".aicx");
        let wire = root
            .join(".kimi-code")
            .join("sessions")
            .join("wd_proj_deadbeef")
            .join("session_019f0000-1111-7111-8111-000000000001")
            .join("agents")
            .join("main")
            .join("wire.jsonl");
        fs::create_dir_all(wire.parent().unwrap()).unwrap();
        fs::write(&wire, b"{}\n").unwrap();
        let allow = SourceAllowlist::for_operator(&root, &aicx);
        let resolved = allow.resolve_file(&wire).unwrap();
        assert_eq!(fs::read_to_string(&resolved).unwrap(), "{}\n");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn copilot_sources_are_allowed_but_global_telemetry_is_outside_the_root() {
        let root = test_dir("copilot");
        let aicx = root.join(".aicx");
        let session = root.join(".copilot/session-state/11111111-2222-4333-8444-555555555555");
        fs::create_dir_all(&session).unwrap();
        let events = session.join("events.jsonl");
        fs::write(&events, b"{}\n").unwrap();
        let telemetry = root.join(".copilot/events.jsonl");
        fs::write(&telemetry, b"{}\n").unwrap();
        let allow = SourceAllowlist::for_operator(&root, &aicx);
        assert!(allow.resolve_file(events).is_ok());
        assert!(allow.resolve_file(telemetry).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn omp_and_pi_session_stores_are_allowed_and_sibling_trees_are_not() {
        let root = test_dir("omp");
        let aicx = root.join(".aicx");
        let omp = root.join(".omp/agent/sessions/encoded/2026-10-21T12-00-00-000Z_01999999-aaaa-7666-8666-111111111111.jsonl");
        fs::create_dir_all(omp.parent().unwrap()).unwrap();
        fs::write(&omp, b"{}\n").unwrap();
        // Tool logs live beside the session file, still inside the store.
        // Catalog admission, not this allowlist, refuses them as sessions.
        let nested = omp
            .parent()
            .unwrap()
            .join("2026-10-21T12-00-00-000Z_01999999-aaaa-7666-8666-111111111111/1.bash.log");
        fs::create_dir_all(nested.parent().unwrap()).unwrap();
        fs::write(&nested, b"log\n").unwrap();
        let outside = root.join(".omp/agent/logs/not-a-session.jsonl");
        fs::create_dir_all(outside.parent().unwrap()).unwrap();
        fs::write(&outside, b"{}\n").unwrap();
        let pi = root.join(".pi/agent/sessions/encoded/2026-10-21T12-00-00-000Z_01999999-aaaa-7666-8666-222222222222.jsonl");
        fs::create_dir_all(pi.parent().unwrap()).unwrap();
        fs::write(&pi, b"{}\n").unwrap();
        let allow = SourceAllowlist::for_operator(&root, &aicx);
        assert!(allow.resolve_file(&omp).is_ok());
        assert!(allow.resolve_file(&pi).is_ok());
        assert!(allow.resolve_file(&nested).is_ok());
        assert!(allow.resolve_file(&outside).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn agy_conversation_stores_are_allowed_and_gemini_siblings_are_not() {
        // Same containment miss as kimi: `aicx index` skips every cataloged
        // agy database when the conversation roots are absent from this list.
        // `.gemini/tmp` stays the Gemini export root and must not be widened
        // to the whole `.gemini` tree.
        let root = test_dir("agy");
        let aicx = root.join(".aicx");
        let cli = root
            .join(".gemini/antigravity-cli/conversations/11111111-1111-4111-8111-111111111111.db");
        let ide =
            root.join(".gemini/antigravity/conversations/22222222-2222-4222-8222-222222222222.db");
        for db in [&cli, &ide] {
            fs::create_dir_all(db.parent().unwrap()).unwrap();
            fs::write(db, b"sqlite").unwrap();
        }
        let sibling = root.join(".gemini/antigravity-cli/brain/note.pb");
        fs::create_dir_all(sibling.parent().unwrap()).unwrap();
        fs::write(&sibling, b"legacy").unwrap();
        let legacy_pb = root.join(".gemini/antigravity/conversations/old.pb");
        fs::write(&legacy_pb, b"pb").unwrap();
        let allow = SourceAllowlist::for_operator(&root, &aicx);
        assert!(allow.resolve_file(&cli).is_ok());
        assert!(allow.resolve_file(&ide).is_ok());
        // A `.pb` sitting in the conversation directory is still a file under
        // the approved root. Catalog admission, not this allowlist, keeps it
        // off the agy lane. A sibling tree outside `conversations` is refused.
        assert!(allow.resolve_file(&legacy_pb).is_ok());
        assert!(allow.resolve_file(&sibling).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_path_outside_approved_roots() {
        let root = test_dir("outside");
        let aicx = root.join(".aicx");
        let outsider = root.join("not-a-source").join("secret.txt");
        fs::create_dir_all(outsider.parent().unwrap()).unwrap();
        fs::write(&outsider, b"nope").unwrap();
        let allow = SourceAllowlist::for_operator(&root, &aicx);
        let err = allow.resolve_file(&outsider).unwrap_err();
        assert!(
            err.to_string().contains("escapes approved roots"),
            "got {err}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_traversal_components_before_open() {
        let root = test_dir("trav");
        let aicx = root.join(".aicx");
        let src_root = root.join(".codex").join("sessions");
        fs::create_dir_all(&src_root).unwrap();
        let evil = root.join("evil.txt");
        fs::write(&evil, b"secret").unwrap();
        // Candidate still carries a `..` segment in the path string.
        let sneaky = src_root.join("..").join("evil.txt");
        let allow = SourceAllowlist::for_operator(&root, &aicx);
        let err = allow.resolve_file(&sneaky).unwrap_err();
        assert!(
            err.to_string().contains("traversal") || err.to_string().contains("parent-dir"),
            "got {err}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_symlink_escape_outside_allowlist() {
        let root = test_dir("symlink");
        let aicx = root.join(".aicx");
        let src_root = root.join(".grok").join("sessions");
        fs::create_dir_all(&src_root).unwrap();
        let outside_dir = root.join("outside");
        fs::create_dir_all(&outside_dir).unwrap();
        let secret = outside_dir.join("secret.jsonl");
        fs::write(&secret, b"leaked").unwrap();
        let link = src_root.join("escaped.jsonl");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&secret, &link).unwrap();
            let allow = SourceAllowlist::for_operator(&root, &aicx);
            let err = allow.resolve_file(&link).unwrap_err();
            assert!(
                err.to_string().contains("escapes approved roots"),
                "symlink escape must fail containment; got {err}"
            );
        }
        #[cfg(not(unix))]
        {
            let _ = (aicx, link, secret);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_directory_targets() {
        let root = test_dir("dir");
        let aicx = root.join(".aicx");
        let src_root = root.join(".gemini").join("tmp");
        fs::create_dir_all(&src_root).unwrap();
        let allow = SourceAllowlist::for_operator(&root, &aicx);
        let err = allow.resolve_file(&src_root).unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "got {err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn catalog_path_under_aicx_home_is_readable() {
        let root = test_dir("catalog");
        let aicx = root.join(".aicx");
        let catalog = aicx.join("catalog");
        fs::create_dir_all(&catalog).unwrap();
        let sessions = catalog.join("sessions.jsonl");
        let mut f = File::create(&sessions).unwrap();
        writeln!(f, r#"{{"schema":"aicx.catalog.session.v1","session_id":"s","agent":"claude","source_path":"/x"}}"#).unwrap();
        let body = read_under_aicx_home(&aicx, &sessions).unwrap();
        assert!(body.contains("session_id"));
        let _ = fs::remove_dir_all(&root);
    }
}
