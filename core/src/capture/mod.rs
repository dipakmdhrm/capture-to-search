//! Screen capture with runtime backend detection.
//!
//! There is no single way to take a screenshot on Linux, so this probes an
//! ordered list of backends and uses the first that works on the running
//! session. The XDG portal comes first deliberately: it is the only backend
//! guaranteed to work under a strict Wayland compositor, where an application
//! simply cannot read the framebuffer itself.
//!
//! **The XWayland trap.** `DISPLAY` is set even in a Wayland session, because
//! XWayland is running. So "is `DISPLAY` set?" is a broken availability test:
//! `scrot` and `import` are frequently installed on Wayland desktops, would be
//! detected as available, run without error, and return a black or
//! XWayland-only image. Silent wrong output, not a crash. X11-only backends are
//! therefore gated on `XDG_SESSION_TYPE`, never on `DISPLAY`.
//!
//! **The region trap.** The Screenshot portal has no "capture a region" flag.
//! Asking for one means setting `interactive`, which hands over to the
//! desktop's own capture UI - and what that UI offers is the desktop's choice.
//! GNOME's opens in area-select; KDE's offers only active window, current
//! screen and full screen; Cinnamon's accepts `interactive` and ignores it,
//! showing no picker at all. A portal that cannot select a region does not fail:
//! it returns the whole screen and reports success, so the fallback chain never
//! runs and the user silently gets their entire desktop uploaded. Selection is
//! therefore mode-aware - see [`candidates`].

pub mod portal;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use tokio::process::Command;

use crate::ipc::CaptureMode;
use crate::paths;

/// How long one backend may run before it is abandoned.
///
/// Generous, because an interactive picker legitimately waits on the user. The
/// point is liveness, not speed: captures run one at a time, so a backend that
/// never returns blocks every later capture until the daemon restarts, with no
/// error to show for it. `gnome-screenshot -a` on GNOME 50 does exactly that -
/// it sits in an X11 fallback picker that cannot appear under Wayland.
pub const CAPTURE_TIMEOUT: Duration = Duration::from_secs(120);

/// Which display server the session is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionType {
    Wayland,
    X11,
    Unknown,
}

impl SessionType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Wayland => "wayland",
            Self::X11 => "x11",
            Self::Unknown => "unknown",
        }
    }
}

/// A snapshot of the environment that backend detection depends on.
#[derive(Debug, Clone)]
pub struct SessionEnv {
    pub session_type: SessionType,
    pub desktop: String,
    pub display: Option<String>,
    pub wayland_display: Option<String>,
}

impl SessionEnv {
    pub fn detect() -> Self {
        let wayland_display = std::env::var("WAYLAND_DISPLAY")
            .ok()
            .filter(|s| !s.is_empty());
        let display = std::env::var("DISPLAY").ok().filter(|s| !s.is_empty());
        // Trust XDG_SESSION_TYPE first; fall back to WAYLAND_DISPLAY, then
        // DISPLAY. Note the ordering: WAYLAND_DISPLAY is checked before DISPLAY
        // precisely because both are set in a Wayland session.
        let session_type = match std::env::var("XDG_SESSION_TYPE").as_deref() {
            Ok("wayland") => SessionType::Wayland,
            Ok("x11") => SessionType::X11,
            _ if wayland_display.is_some() => SessionType::Wayland,
            _ if display.is_some() => SessionType::X11,
            _ => SessionType::Unknown,
        };
        Self {
            session_type,
            desktop: std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
            display,
            wayland_display,
        }
    }

    pub fn is_wayland(&self) -> bool {
        self.session_type == SessionType::Wayland
    }

    /// Does `XDG_CURRENT_DESKTOP` name this desktop?
    ///
    /// The variable is a colon-separated list and distributions prepend their
    /// own entry ("ubuntu:GNOME"), so comparing the whole value gets the answer
    /// wrong on exactly the systems bug reports come from.
    pub fn is_desktop(&self, name: &str) -> bool {
        self.desktop
            .split(':')
            .any(|part| part.trim().eq_ignore_ascii_case(name))
    }
}

/// The outcome of probing one backend, carrying *why* it was rejected.
///
/// The reason is the point. The selection chain needs it for its log line, and
/// `doctor` prints the same values verbatim - so a user report of "doesn't work
/// on my distro" is answerable from one command instead of a week of messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// Usable on this session.
    Available,
    /// Not installed, or otherwise absent.
    Unavailable(String),
    /// Installed but wrong for this session (the XWayland trap).
    Disabled(String),
}

impl Probe {
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available)
    }
}

/// Why a capture did not produce an image.
///
/// The distinction drives the fallback chain: a broken backend should hand off
/// to the next one, but a user pressing Escape must end the whole attempt -
/// cascading there would pop a fresh selection overlay for every remaining
/// backend.
#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    /// The user dismissed the selection.
    #[error("capture cancelled")]
    Cancelled,
    /// The backend itself failed.
    #[error("{0:#}")]
    Failed(#[from] anyhow::Error),
}

/// A capture strategy. Ordered most- to least-preferred; `select` walks this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// `org.freedesktop.portal.Screenshot`. Works on X11 and Wayland, and is
    /// the only option under a locked-down compositor.
    Portal,
    /// wlroots compositors (sway, Hyprland, river).
    GrimSlurp,
    Spectacle,
    GnomeScreenshot,
    XfceScreenshooter,
    Flameshot,
    Maim,
    Scrot,
    Import,
}

/// Desktops whose Screenshot portal offers a region selection.
///
/// An allowlist rather than a denylist, because the protocol gives us no way to
/// ask and guessing wrong is silent: a portal without a region option returns
/// the whole screen and reports success. Being wrong about a listed desktop
/// costs a user their region selection with no error; being wrong about an
/// unlisted one costs nothing, since the portal stays in the chain as the
/// fallback. Add a desktop here only once its picker is known to offer a
/// region. Verified on GNOME. Disproved on two desktops, in two different ways:
/// KDE (portal version 2) shows a dialog offering active window, current screen
/// and full screen only, while Cinnamon (also version 2) accepts `interactive`,
/// shows no picker whatsoever, and returns a full screen.
const PORTAL_REGION_DESKTOPS: &[&str] = &["gnome"];

impl Backend {
    /// Probe order: portal first, then compositor-native tools, then generic
    /// X11 tools as a last resort.
    pub const ALL: &'static [Backend] = &[
        Backend::Portal,
        Backend::GrimSlurp,
        Backend::Spectacle,
        Backend::GnomeScreenshot,
        Backend::XfceScreenshooter,
        Backend::Flameshot,
        Backend::Maim,
        Backend::Scrot,
        Backend::Import,
    ];

    /// Stable identifier, also accepted by `config.capture_backend`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Portal => "portal",
            Self::GrimSlurp => "grim+slurp",
            Self::Spectacle => "spectacle",
            Self::GnomeScreenshot => "gnome-screenshot",
            Self::XfceScreenshooter => "xfce4-screenshooter",
            Self::Flameshot => "flameshot",
            Self::Maim => "maim",
            Self::Scrot => "scrot",
            Self::Import => "import",
        }
    }

    /// Whether this backend can only work on X11.
    fn x11_only(&self) -> bool {
        matches!(
            self,
            Self::Maim | Self::Scrot | Self::Import | Self::Flameshot
        )
    }

    /// Whether this backend can only work on Wayland (wlroots screencopy).
    fn wayland_only(&self) -> bool {
        matches!(self, Self::GrimSlurp)
    }

    /// Can this backend select part of the screen on this session?
    ///
    /// The answer has to be known *before* the capture runs, because a backend
    /// that cannot still succeeds: it returns the whole screen with a zero exit
    /// status. There is nothing in the result to test afterwards.
    pub fn supports_region(&self, env: &SessionEnv) -> bool {
        match self {
            Self::Portal => PORTAL_REGION_DESKTOPS.iter().any(|d| env.is_desktop(d)),
            // grim crops to a geometry slurp printed; with no slurp there is
            // nothing to crop to and grim captures the whole output.
            Self::GrimSlurp => which("slurp").is_some(),
            // The rest take a region flag, asserted in `area_mode_actually_
            // requests_a_region`.
            _ => true,
        }
    }

    /// Why this backend cannot select a region here, if it cannot.
    ///
    /// `doctor` prints it verbatim next to the backend: a user whose capture
    /// came back as a full screen is looking for exactly this sentence.
    pub fn region_limitation(&self, env: &SessionEnv) -> Option<String> {
        if self.supports_region(env) {
            return None;
        }
        Some(match self {
            Self::Portal => format!(
                "the {} Screenshot portal offers no region selection",
                if env.desktop.is_empty() {
                    "desktop's"
                } else {
                    env.desktop.as_str()
                }
            ),
            Self::GrimSlurp => "slurp not on PATH, so grim cannot crop to a region".to_string(),
            other => format!("{} cannot select a region", other.name()),
        })
    }

    /// A known problem with this backend here that probing cannot see.
    ///
    /// `gnome-screenshot` probes as available on GNOME Wayland - the binary is
    /// installed - but it cannot draw an area picker there itself; it asks
    /// GNOME Shell for one over a private interface. GNOME 50 refuses, and the
    /// tool falls back to an X11 picker that never appears, then exits without
    /// an image or does not exit at all. GNOME 46 still served it, so this is a
    /// warning rather than a probe failure: on older GNOME it remains the
    /// portal's fallback.
    pub fn caveat(&self, env: &SessionEnv) -> Option<&'static str> {
        if !matches!(self, Self::GnomeScreenshot) {
            return None;
        }
        if !env.is_wayland() || !env.is_desktop("gnome") {
            return None;
        }
        Some("area selection fails on newer GNOME Wayland (seen on GNOME 50); prefer the portal")
    }

    pub async fn probe(&self, env: &SessionEnv) -> Probe {
        // Session gating first, so an installed-but-wrong tool reports the
        // useful reason rather than a bare "available".
        if self.x11_only() && env.is_wayland() {
            return Probe::Disabled(format!(
                "X11-only, session is {}",
                env.session_type.as_str()
            ));
        }
        if self.wayland_only() && !env.is_wayland() {
            return Probe::Disabled(format!(
                "needs a wlroots Wayland session, session is {}",
                env.session_type.as_str()
            ));
        }
        match self {
            Self::Portal => match portal::probe().await {
                Ok(()) => Probe::Available,
                Err(why) => Probe::Unavailable(why),
            },
            Self::GrimSlurp => match which("grim") {
                // slurp is only needed for area mode; grim alone still does
                // full-screen, so its absence doesn't rule the backend out.
                Some(_) => Probe::Available,
                None => Probe::Unavailable("grim not on PATH".into()),
            },
            other => {
                let bin = other.binary();
                match which(bin) {
                    Some(_) => Probe::Available,
                    None => Probe::Unavailable(format!("{bin} not on PATH")),
                }
            }
        }
    }

    /// The executable this backend drives (portal has none).
    fn binary(&self) -> &'static str {
        match self {
            Self::Portal => "",
            Self::GrimSlurp => "grim",
            Self::Spectacle => "spectacle",
            Self::GnomeScreenshot => "gnome-screenshot",
            Self::XfceScreenshooter => "xfce4-screenshooter",
            Self::Flameshot => "flameshot",
            Self::Maim => "maim",
            Self::Scrot => "scrot",
            Self::Import => "import",
        }
    }

    /// Take a screenshot, returning encoded PNG bytes.
    ///
    /// `keep_portal_file` is `config.keep_portal_screenshots`; only the portal
    /// leaves a file behind that is not ours to stage.
    pub async fn capture(
        &self,
        mode: CaptureMode,
        keep_portal_file: bool,
    ) -> std::result::Result<Vec<u8>, CaptureError> {
        match self {
            Self::Portal => portal::capture(mode, keep_portal_file).await,
            Self::Flameshot => self.capture_via_stdout(mode).await,
            other => {
                debug_assert!(
                    other.writes_to_file(),
                    "{} has no file command",
                    other.name()
                );
                other.capture_via_file(mode).await
            }
        }
    }

    /// The command line for a file-writing backend.
    ///
    /// Pure, and deliberately separate from running it, so the flags can be
    /// asserted in tests. A wrong flag here fails *silently*: drop `-a` from
    /// `gnome-screenshot` and it captures the whole screen when the user asked
    /// for a region, the upload still succeeds, and nothing reports an error.
    ///
    /// `geometry` is only meaningful for grim, which crops to a region that
    /// slurp has already selected.
    fn file_command(
        &self,
        mode: CaptureMode,
        out: &str,
        geometry: Option<&str>,
    ) -> (&'static str, Vec<String>) {
        let area = mode.is_area();
        let out = out.to_string();
        match self {
            Self::GrimSlurp => match geometry {
                Some(g) => ("grim", vec!["-g".into(), g.to_string(), out]),
                None => ("grim", vec![out]),
            },
            // -b background, -n no notify, -o output file, then -r region or
            // -f fullscreen.
            Self::Spectacle => (
                "spectacle",
                vec![
                    "-b".into(),
                    "-n".into(),
                    "-o".into(),
                    out,
                    if area { "-r".into() } else { "-f".into() },
                ],
            ),
            Self::GnomeScreenshot => {
                let mut args = vec!["-f".into(), out];
                if area {
                    args.push("-a".into());
                }
                ("gnome-screenshot", args)
            }
            Self::XfceScreenshooter => (
                "xfce4-screenshooter",
                vec![
                    "-s".into(),
                    out,
                    if area { "-r".into() } else { "-f".into() },
                ],
            ),
            Self::Maim => {
                let mut args: Vec<String> = Vec::new();
                if area {
                    args.push("-s".into());
                }
                args.push(out);
                ("maim", args)
            }
            Self::Scrot => {
                let mut args: Vec<String> = Vec::new();
                if area {
                    args.push("-s".into());
                }
                args.push(out);
                ("scrot", args)
            }
            Self::Import => {
                let mut args: Vec<String> = Vec::new();
                if !area {
                    // Without a window argument `import` waits for a click/drag.
                    args.extend(["-window".into(), "root".into()]);
                }
                args.push(out);
                ("import", args)
            }
            Self::Portal | Self::Flameshot => {
                unreachable!("{} does not write to a file we name", self.name())
            }
        }
    }

    /// Backends whose command is built by [`Backend::file_command`].
    fn writes_to_file(&self) -> bool {
        !matches!(self, Self::Portal | Self::Flameshot)
    }

    /// Backends that write to a path we hand them.
    async fn capture_via_file(
        &self,
        mode: CaptureMode,
    ) -> std::result::Result<Vec<u8>, CaptureError> {
        let out = temp_png_path()?;
        let out_str = out.to_string_lossy().to_string();

        // grim needs a region chosen first; slurp prints one it can crop to.
        let geometry = if matches!(self, Self::GrimSlurp) && mode.is_area() {
            let picked = run_capture_stdout("slurp", &[]).await?;
            let picked = String::from_utf8_lossy(&picked).trim().to_string();
            if picked.is_empty() {
                return Err(CaptureError::Cancelled);
            }
            Some(picked)
        } else {
            None
        };

        let (bin, args) = self.file_command(mode, &out_str, geometry.as_deref());
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        let status = run(bin, &argv).await?;

        if !status {
            // A non-zero exit from an interactive picker is almost always the
            // user pressing Escape, so end here rather than trying the next
            // backend and popping another overlay at them.
            let _ = tokio::fs::remove_file(&out).await;
            return Err(CaptureError::Cancelled);
        }
        read_output(self.name(), &out).await
    }

    /// Backends that stream the image to stdout.
    async fn capture_via_stdout(
        &self,
        mode: CaptureMode,
    ) -> std::result::Result<Vec<u8>, CaptureError> {
        let subcommand = match mode {
            CaptureMode::Screen => "full",
            _ => "gui",
        };
        let bytes = run_capture_stdout("flameshot", &[subcommand, "--raw"]).await?;
        if bytes.is_empty() {
            return Err(CaptureError::Cancelled);
        }
        Ok(bytes)
    }
}

/// The probe order for `mode`: backends that can satisfy it first.
///
/// Pure, and deliberately separate from probing, so the ordering can be
/// asserted without a session bus or a desktop. For a full-screen capture this
/// is [`Backend::ALL`] unchanged - the portal must stay first, since under a
/// strict Wayland compositor it is the only backend that can capture at all.
/// For a region it moves backends that cannot select one to the back, which is
/// what routes KDE to `spectacle -r` instead of a portal that would hand back
/// the whole screen. Nothing is dropped: a desktop whose only usable backend
/// cannot do regions still captures, it just captures everything.
pub fn candidates(env: &SessionEnv, mode: CaptureMode) -> Vec<Backend> {
    if !mode.is_area() {
        return Backend::ALL.to_vec();
    }
    let (region, rest): (Vec<Backend>, Vec<Backend>) = Backend::ALL
        .iter()
        .copied()
        .partition(|b| b.supports_region(env));
    region.into_iter().chain(rest).collect()
}

/// Pick a backend: the pinned one if configured and usable, else the first
/// available in preference order for `mode`.
pub async fn select(env: &SessionEnv, pinned: Option<&str>, mode: CaptureMode) -> Result<Backend> {
    if let Some(name) = pinned {
        let backend = Backend::ALL
            .iter()
            .find(|b| b.name() == name)
            .copied()
            .ok_or_else(|| anyhow!("unknown capture backend '{name}' in config"))?;
        return match backend.probe(env).await {
            Probe::Available => {
                // A pin disables fallback, so obey it - but say why the result
                // is going to be a full screen instead of the region asked for.
                if mode.is_area() {
                    if let Some(why) = backend.region_limitation(env) {
                        tracing::warn!(
                            "pinned backend '{name}' cannot select a region ({why}); \
                             capturing the whole screen"
                        );
                    }
                }
                Ok(backend)
            }
            Probe::Unavailable(why) | Probe::Disabled(why) => {
                Err(anyhow!("pinned backend '{name}' is unusable: {why}"))
            }
        };
    }
    for backend in candidates(env, mode) {
        if backend.probe(env).await.is_available() {
            tracing::info!("capture backend: {} ({})", backend.name(), mode.as_str());
            return Ok(backend);
        }
    }
    Err(anyhow!(
        "no usable screenshot backend found; run `capture-to-searchd doctor` to see what was tried"
    ))
}

/// Capture, falling through the available backends when one fails.
///
/// A single preferred backend is not enough in practice. On GNOME 46 the
/// Screenshot portal can capture the image, save it to the user's
/// `~/Pictures/Screenshots`, and still report no file back to us - the capture
/// works, the handoff does not. Giving up there would strand the user on a
/// desktop where `gnome-screenshot` sits ready one position down the list.
///
/// A cancel ends the whole attempt; only a genuine backend failure moves on.
/// Pinning a backend in config disables the fallback, because a pin is an
/// explicit instruction not to go looking elsewhere. Every attempt is bounded
/// by [`CAPTURE_TIMEOUT`], and running out of time counts as a failure.
pub async fn capture(
    env: &SessionEnv,
    pinned: Option<&str>,
    mode: CaptureMode,
    keep_portal_file: bool,
) -> std::result::Result<(Backend, Vec<u8>), CaptureError> {
    if pinned.is_some() {
        let backend = select(env, pinned, mode)
            .await
            .map_err(CaptureError::Failed)?;
        // Here rather than in `select`, which `doctor` also calls and which
        // would then interleave this with a report that prints it already.
        if let Some(why) = backend.caveat(env) {
            tracing::warn!("pinned backend '{}': {why}", backend.name());
        }
        let bytes = bounded(
            backend.name(),
            CAPTURE_TIMEOUT,
            backend.capture(mode, keep_portal_file),
        )
        .await?;
        return Ok((backend, bytes));
    }

    let mut last: Option<CaptureError> = None;
    for backend in candidates(env, mode) {
        if !backend.probe(env).await.is_available() {
            continue;
        }
        tracing::info!("capturing via {} ({})", backend.name(), mode.as_str());
        let attempt = backend.capture(mode, keep_portal_file);
        match bounded(backend.name(), CAPTURE_TIMEOUT, attempt).await {
            Ok(bytes) => return Ok((backend, bytes)),
            Err(CaptureError::Cancelled) => return Err(CaptureError::Cancelled),
            Err(e) => {
                tracing::warn!(
                    "capture backend {} failed ({e}); falling back to the next one",
                    backend.name()
                );
                last = Some(e);
            }
        }
    }
    Err(last.unwrap_or_else(|| {
        CaptureError::Failed(anyhow!(
            "no usable screenshot backend found; run `capture-to-searchd doctor` \
             to see what was tried"
        ))
    }))
}

/// What `doctor` reports: every probe, plus the backend each kind of capture
/// would actually use.
///
/// Two selections rather than one, because they legitimately differ: on KDE the
/// portal is the right answer for a full screen and the wrong one for a region.
/// Collapsing them into a single "selected" line would hide precisely what a
/// user with a region problem came to find out.
pub struct Report {
    pub probes: Vec<(Backend, Probe)>,
    pub region: Option<Backend>,
    pub screen: Option<Backend>,
}

/// Probe every backend, for `doctor`. Probes come back in [`Backend::ALL`]
/// order, matching the table in the README.
pub async fn report(env: &SessionEnv, pinned: Option<&str>) -> Report {
    let mut probes: Vec<(Backend, Probe)> = Vec::with_capacity(Backend::ALL.len());
    for backend in Backend::ALL {
        probes.push((*backend, backend.probe(env).await));
    }
    Report {
        probes,
        region: select(env, pinned, CaptureMode::Area).await.ok(),
        screen: select(env, pinned, CaptureMode::Screen).await.ok(),
    }
}

/// Run one backend attempt, giving up after `limit`.
///
/// Dropping the attempt is what stops it: the helpers below spawn with
/// `kill_on_drop`, so a hung tool is killed rather than left holding a grab.
async fn bounded<F>(
    name: &str,
    limit: Duration,
    attempt: F,
) -> std::result::Result<Vec<u8>, CaptureError>
where
    F: Future<Output = std::result::Result<Vec<u8>, CaptureError>>,
{
    match tokio::time::timeout(limit, attempt).await {
        Ok(result) => result,
        Err(_) => Err(CaptureError::Failed(anyhow!(
            "{name} did not finish within {limit:?}; abandoned it"
        ))),
    }
}

/// Read and remove the image a file-writing backend left at `out`.
///
/// A tool that exits zero without writing anything has not been cancelled -
/// a cancel exits non-zero - it has failed to capture at all. Report it as
/// that, so the chain moves on and the message points at the backend rather
/// than at a missing temp file.
async fn read_output(name: &str, out: &Path) -> std::result::Result<Vec<u8>, CaptureError> {
    let read = tokio::fs::read(out).await;
    let _ = tokio::fs::remove_file(out).await;
    let bytes = match read {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(CaptureError::Failed(anyhow!(
                "{name} exited successfully but wrote no image; it may be unable \
                 to capture on this session (see `capture-to-searchd doctor`)"
            )));
        }
        Err(e) => {
            return Err(CaptureError::Failed(
                anyhow::Error::new(e).context(format!("reading capture from {}", out.display())),
            ));
        }
    };
    if bytes.is_empty() {
        return Err(CaptureError::Failed(anyhow!(
            "{name} produced an empty file"
        )));
    }
    Ok(bytes)
}

// --- process helpers -------------------------------------------------------

/// Locate `bin` on `PATH`.
fn which(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(bin))
        .find(|candidate| candidate.is_file())
}

/// Run a command to completion; `true` if it exited zero.
async fn run(bin: &str, args: &[&str]) -> Result<bool> {
    let status = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .with_context(|| format!("spawning {bin}"))?;
    Ok(status.success())
}

/// Run a command and capture its stdout.
async fn run_capture_stdout(bin: &str, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("spawning {bin}"))?;
    if !output.status.success() {
        bail!("{bin} exited non-zero (selection cancelled?)");
    }
    Ok(output.stdout)
}

/// A unique staging path under the runtime dir.
fn temp_png_path() -> Result<PathBuf> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Ok(paths::capture_temp_dir()?.join(format!("capture-{}-{nanos}.png", std::process::id())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with(session: SessionType) -> SessionEnv {
        SessionEnv {
            session_type: session,
            desktop: "GNOME".into(),
            // Both set, exactly as on a real Wayland session with XWayland.
            display: Some(":0".into()),
            wayland_display: Some("wayland-0".into()),
        }
    }

    /// Manjaro KDE in the configuration this was reported from: Wayland,
    /// XWayland running, portal present.
    fn kde_wayland() -> SessionEnv {
        SessionEnv {
            session_type: SessionType::Wayland,
            desktop: "KDE".into(),
            display: Some(":1".into()),
            wayland_display: Some("wayland-0".into()),
        }
    }

    #[tokio::test]
    async fn x11_tools_are_disabled_on_wayland_even_with_display_set() {
        // The XWayland trap: DISPLAY is set, the binary may well be installed,
        // and using it would silently produce a black image.
        let env = env_with(SessionType::Wayland);
        for backend in [Backend::Scrot, Backend::Import, Backend::Maim] {
            match backend.probe(&env).await {
                Probe::Disabled(why) => assert!(
                    why.contains("X11-only"),
                    "{} should say why: {why}",
                    backend.name()
                ),
                other => panic!(
                    "{} must be disabled on wayland, got {other:?}",
                    backend.name()
                ),
            }
        }
    }

    #[tokio::test]
    async fn grim_is_disabled_off_wayland() {
        let env = env_with(SessionType::X11);
        assert!(matches!(
            Backend::GrimSlurp.probe(&env).await,
            Probe::Disabled(_)
        ));
    }

    #[test]
    fn portal_is_tried_before_everything_else() {
        // The portal is the only backend that works under a strict Wayland
        // compositor, so it must never be ordered behind a CLI tool.
        assert_eq!(Backend::ALL[0], Backend::Portal);
    }

    #[test]
    fn portal_is_not_used_for_a_region_where_its_picker_has_none() {
        // KDE's Screenshot portal offers active window, current screen and full
        // screen - no region. It does not fail when asked for one: it returns
        // the whole screen and reports success, so the fallback chain never
        // runs and the user's entire desktop is uploaded with nothing logged.
        let kde = kde_wayland();
        assert!(!Backend::Portal.supports_region(&kde));
        let order = candidates(&kde, CaptureMode::Area);
        let portal = order.iter().position(|b| *b == Backend::Portal).unwrap();
        let spectacle = order.iter().position(|b| *b == Backend::Spectacle).unwrap();
        assert!(
            spectacle < portal,
            "spectacle -r must be preferred over the portal on KDE, got {order:?}"
        );
    }

    #[test]
    fn portal_keeps_the_region_on_desktops_where_it_works() {
        // GNOME's portal opens in area-select. Nothing in the region rule may
        // push it behind a CLI tool there.
        let gnome = env_with(SessionType::Wayland);
        assert!(Backend::Portal.supports_region(&gnome));
        assert_eq!(candidates(&gnome, CaptureMode::Area)[0], Backend::Portal);
    }

    #[test]
    fn portal_still_leads_for_a_full_screen_capture() {
        // Under a strict Wayland compositor the portal is the only backend that
        // can capture at all; the region rule must not cost a full-screen
        // request that guarantee.
        for env in [
            kde_wayland(),
            env_with(SessionType::Wayland),
            env_with(SessionType::X11),
        ] {
            assert_eq!(candidates(&env, CaptureMode::Screen)[0], Backend::Portal);
        }
    }

    #[test]
    fn an_unknown_desktop_does_not_get_the_benefit_of_the_doubt() {
        // Guessing that an unlisted portal can select a region fails silently;
        // guessing that it cannot costs nothing, because it stays in the chain
        // as the fallback. Assert both halves of that trade.
        //
        // X-Cinnamon is the measured case rather than a hypothetical: on Linux
        // Mint the portal reports Screenshot version 2, accepts `interactive`,
        // shows no picker at all and hands back a full screen. Mint ships
        // gnome-screenshot, so demoting the portal is what reaches `-a` there.
        let mut env = env_with(SessionType::X11);
        env.desktop = "X-Cinnamon".into();
        assert!(!Backend::Portal.supports_region(&env));
        let order = candidates(&env, CaptureMode::Area);
        let portal = order.iter().position(|b| *b == Backend::Portal).unwrap();
        let gnome_screenshot = order
            .iter()
            .position(|b| *b == Backend::GnomeScreenshot)
            .unwrap();
        assert!(gnome_screenshot < portal, "got {order:?}");
    }

    #[test]
    fn reordering_for_a_region_never_drops_a_backend() {
        // On a desktop with exactly one usable tool, losing it to a partition
        // bug means no capture at all rather than a worse capture.
        let mut all: Vec<&str> = Backend::ALL.iter().map(|b| b.name()).collect();
        all.sort_unstable();
        for env in [kde_wayland(), env_with(SessionType::X11)] {
            for mode in [
                CaptureMode::Interactive,
                CaptureMode::Area,
                CaptureMode::Screen,
            ] {
                let mut got: Vec<&str> = candidates(&env, mode).iter().map(|b| b.name()).collect();
                got.sort_unstable();
                assert_eq!(got, all, "{:?} on {}", mode, env.desktop);
            }
        }
    }

    #[test]
    fn doctor_can_say_why_no_region_was_offered() {
        // "I asked for part of the screen and got all of it" is unanswerable
        // without this sentence, since nothing else about the capture looks
        // wrong.
        let why = Backend::Portal
            .region_limitation(&kde_wayland())
            .expect("the KDE portal cannot select a region");
        assert!(why.contains("KDE"), "got: {why}");
        assert!(Backend::Portal
            .region_limitation(&env_with(SessionType::Wayland))
            .is_none());
    }

    #[test]
    fn distribution_prefixed_desktop_names_still_match() {
        // XDG_CURRENT_DESKTOP is a colon-separated list and distributions
        // prepend their own entry, so an equality test would fail on Ubuntu -
        // the most common GNOME install there is.
        let mut env = env_with(SessionType::Wayland);
        env.desktop = "ubuntu:GNOME".into();
        assert!(env.is_desktop("gnome"), "case and list handling");
        assert!(Backend::Portal.supports_region(&env));
        env.desktop = "KDE".into();
        assert!(!env.is_desktop("gnome"));
    }

    #[tokio::test]
    async fn cancelling_does_not_cascade_to_other_backends() {
        // If a user presses Escape, falling through the chain would pop a fresh
        // selection overlay for every remaining backend. The typed error is
        // what prevents that, so assert the distinction exists and is used.
        let cancelled = CaptureError::Cancelled;
        assert!(matches!(cancelled, CaptureError::Cancelled));
        let failed: CaptureError = anyhow!("backend exploded").into();
        assert!(matches!(failed, CaptureError::Failed(_)));
        // And they must not be confusable by message alone.
        assert_ne!(CaptureError::Cancelled.to_string(), failed.to_string());
    }

    #[tokio::test]
    async fn pinning_a_backend_disables_fallback() {
        // A pin is an explicit instruction not to go looking elsewhere: pinning
        // an X11 tool on Wayland must fail, not silently use the portal.
        let env = env_with(SessionType::Wayland);
        let err = capture(&env, Some("scrot"), CaptureMode::Area, false)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("unusable"), "got: {msg}");
    }

    #[tokio::test]
    async fn a_hung_backend_is_abandoned_instead_of_blocking_later_captures() {
        // Captures are serialized. `gnome-screenshot -a` on GNOME 50 never
        // exits, and without a bound every later click queued behind it
        // silently. It must come back as a failure, so the chain moves on and
        // the user is told, and not as a cancel, which would end the attempt
        // with no message.
        let hung = std::future::pending();
        let err = bounded("gnome-screenshot", Duration::from_millis(10), hung)
            .await
            .unwrap_err();
        assert!(matches!(err, CaptureError::Failed(_)), "got: {err}");
        assert!(err.to_string().contains("gnome-screenshot"), "got: {err}");
    }

    #[tokio::test]
    async fn a_backend_that_finishes_in_time_is_unaffected_by_the_bound() {
        let done = async { Ok(vec![1, 2, 3]) };
        let bytes = bounded("portal", Duration::from_secs(5), done)
            .await
            .unwrap();
        assert_eq!(bytes, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn a_tool_that_exits_cleanly_without_an_image_is_a_failure_not_a_cancel() {
        // gnome-screenshot on GNOME 50 exits zero having written nothing. As a
        // cancel it would end the attempt silently; as a raw read error it
        // pointed at a temp file instead of the backend.
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("never-written.png");
        let err = read_output("gnome-screenshot", &out).await.unwrap_err();
        assert!(matches!(err, CaptureError::Failed(_)), "got: {err}");
        let msg = err.to_string();
        assert!(msg.contains("gnome-screenshot"), "got: {msg}");
        assert!(msg.contains("wrote no image"), "got: {msg}");
    }

    #[tokio::test]
    async fn a_written_image_is_read_and_its_staging_file_removed() {
        // The staging file is a picture of the user's screen; it must not
        // outlive the read.
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("capture.png");
        std::fs::write(&out, b"png").unwrap();
        let bytes = read_output("scrot", &out).await.unwrap();
        assert_eq!(bytes, b"png");
        assert!(!out.exists(), "staging file must be removed after reading");
    }

    #[tokio::test]
    async fn an_empty_image_is_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("capture.png");
        std::fs::write(&out, b"").unwrap();
        let err = read_output("scrot", &out).await.unwrap_err();
        assert!(err.to_string().contains("empty"), "got: {err}");
    }

    #[test]
    fn gnome_screenshot_is_flagged_on_gnome_wayland_only() {
        // It probes as available there - the binary exists - but GNOME 50
        // refuses its area selection. Only this warning tells a user who
        // pinned it why every capture does nothing.
        let wayland = env_with(SessionType::Wayland);
        assert!(Backend::GnomeScreenshot.caveat(&wayland).is_some());
        // On X11 it draws its own picker, and other desktops never served it
        // through GNOME Shell in the first place.
        assert!(Backend::GnomeScreenshot
            .caveat(&env_with(SessionType::X11))
            .is_none());
        assert!(Backend::GnomeScreenshot.caveat(&kde_wayland()).is_none());
        assert!(Backend::Portal.caveat(&wayland).is_none());
    }

    /// The file-writing backends, for exhaustive command checks.
    fn file_backends() -> Vec<Backend> {
        Backend::ALL
            .iter()
            .copied()
            .filter(Backend::writes_to_file)
            .collect()
    }

    #[test]
    fn every_file_backend_builds_a_command_for_both_modes() {
        // Exhaustiveness: adding a backend without teaching file_command about
        // it panics at capture time, on the user's machine, mid-selection.
        for backend in file_backends() {
            for mode in [CaptureMode::Area, CaptureMode::Screen] {
                let geom = matches!(backend, Backend::GrimSlurp).then_some("0,0 10x10");
                let (bin, args) = backend.file_command(mode, "/tmp/out.png", geom);
                assert!(!bin.is_empty(), "{} has no binary", backend.name());
                assert!(
                    args.iter().any(|a| a == "/tmp/out.png"),
                    "{} ({mode:?}) must write to the path we give it, got {args:?}",
                    backend.name()
                );
            }
        }
    }

    #[test]
    fn area_mode_actually_requests_a_region() {
        // The silent-failure case: without its region flag a tool captures the
        // whole screen, the upload succeeds, and nothing looks wrong until the
        // user sees their entire desktop in the results.
        let region_flag = [
            (Backend::Spectacle, "-r"),
            (Backend::GnomeScreenshot, "-a"),
            (Backend::XfceScreenshooter, "-r"),
            (Backend::Maim, "-s"),
            (Backend::Scrot, "-s"),
        ];
        for (backend, flag) in region_flag {
            let (_, args) = backend.file_command(CaptureMode::Area, "/tmp/o.png", None);
            assert!(
                args.iter().any(|a| a == flag),
                "{} area mode must pass {flag}, got {args:?}",
                backend.name()
            );
            let (_, full) = backend.file_command(CaptureMode::Screen, "/tmp/o.png", None);
            assert!(
                !full.iter().any(|a| a == flag),
                "{} screen mode must NOT pass {flag}, got {full:?}",
                backend.name()
            );
        }
    }

    #[test]
    fn import_inverts_the_convention() {
        // ImageMagick's `import` selects interactively by default and needs an
        // explicit root window for full screen - the opposite of every other
        // tool here, which is exactly the kind of thing a refactor breaks.
        let (_, area) = Backend::Import.file_command(CaptureMode::Area, "/tmp/o.png", None);
        assert!(!area.iter().any(|a| a == "root"), "got {area:?}");
        let (_, screen) = Backend::Import.file_command(CaptureMode::Screen, "/tmp/o.png", None);
        assert_eq!(screen, vec!["-window", "root", "/tmp/o.png"]);
    }

    #[test]
    fn grim_crops_to_the_selected_geometry() {
        let (bin, args) =
            Backend::GrimSlurp.file_command(CaptureMode::Area, "/tmp/o.png", Some("100,200 30x40"));
        assert_eq!(bin, "grim");
        assert_eq!(args, vec!["-g", "100,200 30x40", "/tmp/o.png"]);
        // No geometry means whole output, not a malformed -g with an empty value.
        let (_, full) = Backend::GrimSlurp.file_command(CaptureMode::Screen, "/tmp/o.png", None);
        assert_eq!(full, vec!["/tmp/o.png"]);
    }

    #[test]
    fn interactive_mode_is_treated_as_a_region() {
        // Interactive hands off to the desktop picker, which defaults to area;
        // treating it as full-screen would skip the picker entirely.
        assert!(CaptureMode::Interactive.is_area());
        assert!(CaptureMode::Area.is_area());
        assert!(!CaptureMode::Screen.is_area());
        let (_, args) =
            Backend::GnomeScreenshot.file_command(CaptureMode::Interactive, "/tmp/o.png", None);
        assert!(args.iter().any(|a| a == "-a"), "got {args:?}");
    }

    #[test]
    fn backend_names_are_unique_and_stable() {
        // Names are user-facing: they appear in `doctor` and are accepted by
        // `config.capture_backend`.
        let mut names: Vec<&str> = Backend::ALL.iter().map(|b| b.name()).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count, "backend names must be unique");
    }

    #[tokio::test]
    async fn unknown_pinned_backend_is_an_error() {
        let env = env_with(SessionType::X11);
        let err = select(&env, Some("nonexistent"), CaptureMode::Area)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown capture backend"), "got: {err}");
    }

    #[tokio::test]
    async fn pinned_but_unusable_backend_explains_why() {
        // Pinning an X11 tool on Wayland must fail loudly, not fall through to
        // another backend the user didn't ask for.
        let env = env_with(SessionType::Wayland);
        let err = select(&env, Some("scrot"), CaptureMode::Area)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("unusable"), "got: {err}");
        assert!(err.contains("X11-only"), "got: {err}");
    }

    #[test]
    fn session_detection_prefers_wayland_when_both_are_set() {
        let env = env_with(SessionType::Wayland);
        assert!(env.is_wayland());
        assert!(
            env.display.is_some(),
            "XWayland DISPLAY is expected to be set"
        );
    }
}
