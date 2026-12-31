//! Ultrawide and any-resolution support, built into VODKA.
//!
//! This is VI-Ultrawide v0.1.9 by outcome (<https://github.com/outcome/VI-Ultrawide>,
//! commit 2368fc4), vendored as a library
//! with local changes for the options directory, image selection, VODKA's
//! Resolution option and memory budgets, and outcome's pause map fix (b97f616).
//! Its `dxgi.dll` proxy, Wine check and test pad are left out.
//!
//! [`start`] reads (or creates) `uw-options.ini` in the given folder and
//! starts the in-memory patcher, which waits for the title image to be mapped.
#![allow(unsafe_code, clippy::all)]
mod options;
mod patches;
mod sys;
mod window;

pub use patches::enable_ui_plane;
use std::path::PathBuf;

use sys::{SetEnvironmentVariableW, wide};

fn set_env(k: &str, v: &str) {
    unsafe { SetEnvironmentVariableW(wide(k).as_ptr(), wide(v).as_ptr()) };
}

/// What [`start`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    /// The resolution the title is patched for, when one is set (res_x/res_y or auto_res).
    pub res: Option<(u32, u32)>,
    /// UI target including hud_scale and the pause map adjustment.
    pub ui: Option<(u32, u32)>,
    /// VODKA owns the heap, alias pool and back-buffer sizes.
    pub hosted: bool,
    /// True when any memory patch was asked for (and the patcher thread started).
    pub patching: bool,
    /// The options file.
    pub ini: PathBuf,
}

fn resolve_options(custom: Option<(u32, u32)>, ini: impl FnOnce() -> options::Options) -> options::Options {
    if let Some(res) = custom {
        return options::Options { res: Some(res), hosted: true, ..Default::default() };
    }
    let o = ini();
    options::Options { hosted: patches::host_covers(&o), ..o }
}

/// Reads `uw-options.ini` in `dir` (created there on first start) and starts
/// the patcher and the borderless watcher it asks for. `game_dir` is the
/// title's folder, for the version check (its `MicrosoftGame.Config`).
/// Call once, before the title is mapped.
pub fn start(dir: PathBuf, game_dir: Option<PathBuf>) -> Started {
    start_at(dir, game_dir, None, || None)
}

fn setup_options(
    dir: PathBuf,
    game_dir: Option<PathBuf>,
    custom: Option<(u32, u32)>,
    screen: impl FnOnce() -> Option<(u32, u32)>,
) -> (options::Options, Option<(u32, u32)>, PathBuf) {
    let _ = std::fs::create_dir_all(&dir);
    let _ = sys::DIR.set(dir.clone());
    if let Some(game) = game_dir
        && std::env::var_os("VICTORY_GAME_DIR").is_none()
    {
        set_env("VICTORY_GAME_DIR", &game.to_string_lossy());
    }
    patches::restore_exe();
    let o = resolve_options(custom, || options::options(screen()));
    let ui = patches::ui_size(&o);
    if o.disable_upscaling != options::DisableUpscaling::Off {
        set_env("VICTORY_RENDER_SCALE", "1");
    }
    if o.borderless != options::Borderless::Off {
        let (mode, res) = (o.borderless, o.res);
        std::thread::Builder::new()
            .name("ultrawide-window".into())
            .spawn(move || window::borderless_watcher(mode, res))
            .ok();
    }
    (o, ui, dir.join("uw-options.ini"))
}

/// [`start`] uses VODKA's pools where they cover the ini settings. With
/// an explicit `custom` size, always use VODKA's pools and apply only
/// the resolution, aspect and UI patches at that size, for VODKA's own
/// Resolution option asking for a size the title does not list. The launcher
/// and Benchmark offer 24 sizes across 16:9, 16:10, 21:9, 32:9, 3:2 and 4:3.
/// An explicit size takes precedence over Ultrawide options (uw-options.ini).
/// `uw-options.ini` is then neither read nor made, and the back-buffer
/// block, the render-target heaps and the page pool are left to VODKA
/// ([`options::Options::hosted`]).
///
/// `screen` answers the physical size of the display the game opens on, for
/// `auto_res`; with `None` that is the primary one.
///
/// Preserves standalone background polling (`ultrawide-patcher` thread) for
/// external callers; VODKA's own host uses [`prepare_at`] + [`apply_and_settle`]
/// so ultrawide patching never races `larp_loader::load` or `run.rs` hooks.
pub fn start_at(
    dir: PathBuf,
    game_dir: Option<PathBuf>,
    custom: Option<(u32, u32)>,
    screen: impl FnOnce() -> Option<(u32, u32)>,
) -> Started {
    let (o, ui, ini) = setup_options(dir, game_dir, custom, screen);
    let patching = patches::wanted(&o) && {
        patches::arm();
        let o2 = o.clone();
        std::thread::Builder::new()
            .name("ultrawide-patcher".into())
            .spawn(move || patches::memory_patcher(o2))
            .is_ok()
    };
    Started { res: o.res, ui, hosted: o.hosted, patching, ini }
}

/// Like [`start_at`], but holds memory patching back until the host calls
/// [`apply_and_settle`] synchronously on the mapped title image base, avoiding
/// concurrent `VirtualProtect` races with `larp_loader::load` (`tls::redirect`,
/// `patch_clzero_loops`), `subrender::recording_threads`, and `run.rs` hooks.
pub fn prepare_at(
    dir: PathBuf,
    game_dir: Option<PathBuf>,
    custom: Option<(u32, u32)>,
    screen: impl FnOnce() -> Option<(u32, u32)>,
) -> Started {
    let (o, ui, ini) = setup_options(dir, game_dir, custom, screen);
    let patching = patches::wanted(&o);
    if patching {
        patches::set_pending(o.clone());
    }
    Started { res: o.res, ui, hosted: o.hosted, patching, ini }
}

/// Synchronously applies any patches prepared by [`prepare_at`] to `base` and
/// settles [`patches::GATE`]. Safe to call multiple times: subsequent calls
/// return the settled result immediately. Returns `false` if ultrawide patching
/// was not requested or did not match `base`.
pub fn apply_and_settle(base: usize) -> bool {
    if let Some(o) = patches::take_pending() {
        patches::apply_to_image(base, &o);
        return patches::GATE.settle();
    }
    if patches::is_armed() {
        return patches::GATE.settle();
    }
    false
}

/// VODKA: whether the patches [`start_at`] asked for are in the game, for
/// sizing memory from them: true once every patch of its list is written
/// (waiting while they are being written); otherwise false, and the
/// patcher then writes none for the rest of the run (no late patch to a
/// size the host has already gone without). Call once the game image is
/// loaded, before what depends on the answer.
pub fn settle() -> bool {
    patches::GATE.settle()
}

/// Whether the host can cover an explicit output with default patch options.
pub fn host_covers_size(res: (u32, u32)) -> bool {
    patches::host_covers(&options::Options { res: Some(res), ..Default::default() })
}

/// The size the UI is laid out at for a `res` output with the default
/// `hud_scale`, including the pause map adjustment, which the Series S
/// UI plane's target is sized to:
/// VODKA's back-buffer budget for a [`start_at`] `hosted` run makes room for it.
pub fn ui_size(res: (u32, u32)) -> (u32, u32) {
    let o = options::Options {
        res: Some(res),
        ..Default::default()
    };
    patches::ui_size(&o).unwrap_or(res)
}

#[cfg(test)]
mod tests {
    use super::{options, patches, resolve_options};

    #[test]
    fn toggle_path_is_hosted_while_preserving_ini_options() {
        let ini_opts = options::Options {
            res: Some((3440, 1440)),
            fov: Some(1.15),
            hud_scale: Some(0.8),
            loading_fill: true,
            hosted: false,
            ..Default::default()
        };
        let resolved = resolve_options(None, || ini_opts);
        assert!(resolved.hosted);
        assert_eq!(resolved.res, Some((3440, 1440)));
        assert_eq!(resolved.fov, Some(1.15));
        assert_eq!(resolved.hud_scale, Some(0.8));
        assert!(resolved.loading_fill);
        assert_eq!(patches::ui_size(&resolved), Some((6450, 2700)));
    }

    #[test]
    fn oversized_ui_keeps_the_mods_pools_and_scale() {
        let resolved = resolve_options(None, || options::Options {
            res: Some((5120, 2160)),
            hud_scale: Some(0.8),
            ..Default::default()
        });
        assert!(!resolved.hosted);
        assert_eq!(patches::ui_size(&resolved), Some((6400, 2700)));
    }

    #[test]
    fn explicit_hosted_size_ignores_ini_options() {
        let mut called = false;
        let resolved = resolve_options(Some((2560, 1600)), || {
            called = true;
            options::Options { res: Some((3440, 1440)), ..Default::default() }
        });
        assert!(!called);
        assert!(resolved.hosted);
        assert_eq!(resolved.res, Some((2560, 1600)));
        assert_eq!(resolved.hud_scale, None);
        assert_eq!(patches::ui_size(&resolved), Some((3840, 2400)));
    }
}
