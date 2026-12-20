// game-module-cfg: target_os = "android"
//! Android: native mods (docs/starling-native-mods.md). A native mod is compiled into the game, so
//! playing with one is playing another build of this version's game library, made by GitHub
//! (native-mods.yml) and published as assets of the native-builds release, the organisation's
//! repository's and Starling's own both asked (starling_releases). This card lists the
//! builds for this version, downloads one (its SHA-256 checked against the build's JSON), and
//! chooses it for the next start: StarlingActivity loads it in place of the APK's library
//! (NativeMods.java). It also stops using one, asks GitHub for another set (an issue the player
//! submits), and says when the activity set a build aside. The Mods page says, above the mods,
//! which game runs and which the next start runs (`native_game`).
use crate::game::native_hooks;
use super::Game;
use horizon_client::{
    hud::HudBatch,
    lang::tr,
    mod_list::{NativeGame, NativeGameAct},
    starling_releases::{self as releases, NativeBuild as Build},
    ui_theme::{Face, Ui, color},
};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use winit::event::{Touch, TouchPhase};

/// The mod build service (packaging/android/mod_build_server.py), while the file that says where it
/// is now (`releases::BUILD_SERVER_URL`) has never been read.
const BUILD_SERVER: &str = "https://191-234-193-205.sslip.io";
/// Beside the builds: the player's own build server (StarlingActivity.askBuildServer), and the last
/// address the project published.
const CUSTOM_SERVER: &str = "build-server";
const PUBLISHED_SERVER: &str = "published-build-server";
/// In the folder of a build from the player's own server: which one.
const CAME_FROM: &str = "server";
/// The button that compiles on GitHub's machines (`Act::CompileOnGithub`).
const USE_GITHUB: &str = "Use GitHub (slower)";
/// What the service takes in one request (`MAX_BODY`).
const LARGEST_REQUEST: usize = 32 << 20;
/// A build's folder here starts with this, and a new one takes the place of the last.
const COMPILED: &str = "compiled-";
/// The service's waits: between looks at the job, and how long it may go on at all.
const POLL: Duration = Duration::from_secs(2);
const LONGEST: Duration = Duration::from_secs(40 * 60);
/// GitHub's machines have fewer cores, and there may be a line for them.
const LONGEST_ON_GITHUB: Duration = Duration::from_secs(90 * 60);
const WAKING: Duration = Duration::from_secs(5 * 60);
/// Tries in a row that brought nothing before a look or a download gives up.
const QUIET_TRIES: u32 = 15;

/// The library's name in a build's folder, as NativeMods.java loads it.
const LIBRARY: &str = "libhorizon_android.so";
/// Beside it: the install of the APK it was made under, the only one that loads it
/// (NativeMods.stamp, which StarlingActivity puts in [`APK_STAMP`]).
const APK: &str = "apk";
const APK_STAMP: &str = "STARLING_APK";
/// Rows of builds the card shows.
const SHOWN: usize = 4;
/// Options > Mods' row that opens the card, after the native mods' own rows: a native mod's page
/// with one button. (Not in native_hooks.rs, which keeps no `cfg`.)
const ID: &str = "starling-native-builds";

// The hosted build service and prebuilt libraries currently target ARM64 only.
const SERVICE_SUPPORTED: bool = cfg!(target_arch = "aarch64");
fn unsupported() -> String {
    horizon_client::lang::tr("starling.native_builds.arm64_only", &[])
}

#[derive(Clone, PartialEq)]
enum Stage {
    Loading,
    List,
    Downloading(String),
    /// Chosen: it plays from the next start.
    Chosen(String),
    Failed(String),
    /// What compiling mod `.0` means, before it starts.
    Warn(String),
    /// On the