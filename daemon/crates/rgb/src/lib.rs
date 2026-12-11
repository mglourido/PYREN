//! RGB lighting module - ported from the `omen-rgb-linux` Python project
//! (arfelious, GPL-3.0). The wire protocol and its three dialects are in
//! `docs/01-ipc-protocol.md` §"There is no single OMEN lighting protocol".
//!
//! | method | params | result |
//! |---|---|---|
//! | `rgb.getCapabilities` | none | a fresh probe of both hardware paths |
//! | `rgb.getStatus` | none | the probe, plus what this daemon last set |
//! | `rgb.setZones` | `{ "zones": [c, c, c, c], "brightness"?: 0-100 }` | the new status |
//! | `rgb.setStatic` | `{ "color": c, "brightness"?: 0-100 }` | the new status |
//! | `rgb.off` | none | the new status |
//! | `rgb.readZones` | none | the colours the firmware reports - three, not four, wherever `acpi_call` truncates the reply |
//! | `rgb.setRestoreOnStart` | `{ "enabled": bool }` | the new status |
//! | `rgb.setDialect` | `{ "dialect": "auto" \| id }` | the new status |
//! | `rgb.listEffects` | none | the effects, and the speed and fps ranges |
//! | `rgb.setEffect` | `{ "effect": e, "brightness"?: 0-100, "fps"?: 5-60 }` | the new status |
//! | `rgb.stopEffect` | none | the new status, the zones back on |
//! | `rgb.setBrightness` | `{ "brightness": 0-100 }` | the new status |
//! | `rgb.powerOn` | `{ "ifEnabled"?: bool }` | the new status, after the sweep in |
//! | `rgb.powerOff` | `{ "ifEnabled"?: bool }` | the new status, after the sweep out |
//! | `rgb.setPowerAnimation` | `{ "enabled": bool }` | the new status |
//! | `rgb.setBatteryFps` | `{ "fps": 0-60 }` | the new status; 0 pauses effects on battery |
//! | `rgb.setAllowTruncatedFourZone` | `{ "enabled": bool }` | the new status, after a fresh probe |
//! | `rgb.setForceBacklightOn` | `{ "enabled": bool }` | the new status; takes effect at the next daemon start |
//!
//! An effect `e` is `{ "kind", "colors"?, "speed"?: 1-10, "direction"? }`;
//! see [`effects`]. `setZones`, `setStatic` and `off` stop a running effect.
//!
//! A colour `c` is `"#rrggbb"` or `[r, g, b]`; see [`color`].
//!
//! ## There is no single OMEN lighting protocol
//!
//! There are three ways a machine of this family can be lit, they share
//! nothing but the vendor, and which one a laptop speaks is not decided by
//! its model name. All three are implemented in [`dialect`], all three are
//! probed, and the first that answers a **read** is used - with a setting
//! to pin one by hand when the automatic choice is wrong. That setting is
//! not decoration: auto can only pick a dialect this build can read, and
//! the person at the keyboard can see whether the lights actually changed.
//!
//! ## Only one of the two paths is here
//!
//! The source project drives two unrelated things, and which one a laptop
//! has is not decided by its model name: **per-key RGB** over USB HID
//! (`0d62:54bf`) and a **4-zone light strip** over ACPI-WMI. They share no
//! transport, no privileges and no detection. Both are *probed* - see
//! [`probe`] - and only the light strip is *driven*, because on the one
//! OMEN this project has run on, `lsusb` finds no `0d62` device at all
//! (`dev/FINDINGS.md` §"The test laptop has no per-key RGB keyboard"). The
//! per-key path is step 3 of the porting order, and blocked on hardware
//! rather than on time.
//!
//! ## Confirmed against the hardware (2026-09-04)
//!
//! On the one OMEN this has run on, the firmware speaks the [`fourzone`]
//! dialect: `rgb.readZones` reads back what the reply reaches. Two caveats,
//! both in `dev/FINDINGS.md`: the [`lightbar`] dialect this project ported
//! *first* answers `PASS` and does nothing here, and `acpi_call` truncates
//! the reply to 34 of its 128 bytes. A write sends the whole buffer back,
//! so a truncated read is **no longer written through** - that meant zeros
//! in 94 bytes nobody has identified; see [`fourzone`]. The dialect without
//! either problem is [`kernel_zones`], which needs the out-of-tree
//! `omen-rgb-keyboard` module. `rgb.getCapabilities` says in words which
//! dialects this machine answered.

use std::sync::{Arc, Mutex};

use pyren_config::{ConfigStore, LoadOutcome};
use pyren_core::{log_info, log_warn};
use pyren_core::{msg, ErrorKind, Module, ModuleError, ModuleResult, Msg};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub mod backlight;
pub mod color;
pub mod dialect;
pub mod effects;
pub mod fourzone;
pub mod kernel_zones;
pub mod lightbar;
pub mod probe;
pub mod reply;

pub use color::Rgb;
pub use dialect::{Dialect, DialectError, Policy, Selection};
pub use effects::{Animator, Effect, EffectKind, Transition};
pub use probe::Probe;

/// Four zones. Not a configurable number: every dialect's buffer has the
/// count and the twelve colour bytes baked into its layout.
pub const ZONES: usize = 4;

/// Brightness applied to the colours themselves.
///
/// Two of the three dialects have no brightness field - their reference
/// drivers scale in software and so does this - so scaling here is what
/// makes one brightness slider mean the same thing on all three. The
/// dialect that *does* have a field ([`Dialect::Lightbar`]) gets the
/// unscaled colours and the percentage, and lets the firmware do it.
pub fn scale(colors: &[Rgb], brightness: u8) -> Vec<Rgb> {
    let percent = u16::from(brightness.min(100));
    colors
        .iter()
        .map(|c| {
            let at = |v: u8| ((u16::from(v) * percent) / 100) as u8;
            Rgb::new(at(c.r), at(c.g), at(c.b))
        })
        .collect()
}

/// Brightness is a percentage in these protocols, not a 0-255 level.
pub fn clamp_brightness(value: i64) -> u8 {
    value.clamp(0, 100) as u8
}

/// What is persisted to `rgb.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RgbConfig {
    pub zones: Vec<Rgb>,
    /// A percentage, not a 0-255 level: that is what the protocol takes.
    pub brightness: u8,
    /// Which dialect to speak. `Auto` unless somebody has picked.
    pub dialect: Selection,
    /// On by default, unlike every other module's equivalent. The other
    /// modules restore something that can make a machine unusable if it
    /// comes back wrong - a fan curve, a power envelope, an offset - so
    /// they wait to be asked. Lighting cannot: the worst a restored colour
    /// does is be the wrong colour, and somebody who set their keyboard
    /// purple expects it purple at the next boot, not back to whatever the
    /// firmware felt like.
    ///
    /// It only ever restores a file somebody's settings actually reached;
    /// see the `Loaded` check in [`RgbModule::with_store`], which keeps a
    /// first run from writing the all-black default over a keyboard that
    /// was lit by the firmware.
    pub restore_on_start: bool,
    /// The running effect, or none for the static `zones`. Restored with
    /// the zones when `restore_on_start` is on.
    pub effect: Option<Effect>,
    /// Frames a second for an effect.
    pub fps: u8,
    /// Sweep the lights in when the daemon restores them and out when the
    /// machine shuts down or suspends. Off by default: it holds up startup
    /// for the length of the sweep, so it is opt-in even though the
    /// restore itself is not.
    pub power_animation: bool,
    /// The most frames a second an effect gets on battery; 0 pauses it
    /// there. Each frame is an EC transaction, and the cost scales with
    /// the rate (`dev/FINDINGS.md` §"Lighting effects").
    pub battery_fps: u8,
    /// Write four-zone colours through a reply `acpi_call` cut short to its
    /// layout's known truncated length, sending the bytes it cut off as
    /// zero. On by default: it is the only way the OMEN 16 this project
    /// runs on gets its colours without a kernel module. Off, only a whole
    /// buffer is ever written back. See `fourzone::Layout::truncated_len`.
    pub allow_truncated_four_zone: bool,
    /// Switch the keyboard backlight on when the daemon starts, in case
    /// the Fn key left it off - colours written to a keyboard switched off
    /// that way do not show. Only at start: turning it off from the keypad
    /// afterwards is left alone. Off by default. See [`backlight`].
    pub force_backlight_on: bool,
}

impl Default for RgbConfig {
    fn default() -> Self {
        Self {
            zones: vec![Rgb::BLACK; ZONES],
            brightness: 100,
            dialect: Selection::Auto,
            restore_on_start: true,
            effect: None,
            fps: effects::FPS_DEFAULT,
            power_animation: false,
            battery_fps: DEFAULT_BATTERY_FPS,
            allow_truncated_four_zone: true,
            force_backlight_on: false,
        }
    }
}

/// Half the default rate: still smooth on four zones, half the cost.
pub const DEFAULT_BATTERY_FPS: u8 = 15;

/// How long [`RgbModule::on_exit`] may hold up the daemon's exit.
pub const EXIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

/// What the machine is doing that bears on an animation. Told by the
/// daemon, which watches the charger and the lid - the power module owns
/// the first and neither is this module's business to poll.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Conditions {
    pub on_battery: bool,
    pub lid_closed: bool,
}

/// How the daemon reads [`Conditions`] when this module asks for them.
///
/// Both reads are ACPI methods the embedded controller answers - `_PSR`
/// for the adapter, `_LID` for the lid - and each wakes it for a couple of
/// interrupts. Read every two seconds whether anything was animating, they
/// kept the EC awake for nothing; so the daemon polls only while an effect
/// runs ([`RgbModule::wants_conditions`]) and otherwise this module asks
/// through here at the moments the answer is used.
pub type ConditionsSource = Arc<dyn Fn() -> Conditions + Send + Sync>;

struct State {
    config: RgbConfig,
    conditions: Conditions,
    /// Whether *this daemon* put the lights where they are. False until
    /// something is written, so `getStatus` never claims a colour the
    /// firmware chose as one we set.
    owned: bool,
    /// Put out by `powerOff`. What `powerOn` with `ifEnabled` checks, so a
    /// resume only lights a keyboard that a suspend darkened.
    dark: bool,
    /// The firmware's backlight switch reads off - the Fn key put it out -
    /// while an effect runs. Pauses the effect like a shut lid: every frame
    /// would be an EC transaction nobody can see. See
    /// [`RgbModule::poll_backlight`].
    backlight_off: bool,
    /// The firmware answered the backlight read with a refusal, so it does
    /// not have the switch. Not asked again until the daemon restarts.
    backlight_unsupported: bool,
    last_error: Option<Msg>,
    last_save_error: Option<String>,
}

/// Cheap to clone: every field is shared. The daemon keeps a clone for
/// its SIGTERM handler, which is the one caller outside the registry.
#[derive(Clone)]
pub struct RgbModule {
    /// The last probe taken, not a fresh one: `is_supported` is called for
    /// every `core.capabilities` and asking the firmware is an ACPI round
    /// trip on the file the fan cleaner shares.
    ///
    /// It is not frozen at startup either, because that made `getStatus`
    /// say "acpi_call is not installed" on a machine where it had been
    /// installed ten minutes ago. [`RgbModule::current_probe`] re-takes it
    /// when - and only when - the three interface facts have changed, all
    /// three of which are a `stat` rather than a call.
    probe: Arc<Mutex<Probe>>,
    store: ConfigStore,
    state: Arc<Mutex<State>>,
    /// Never locked while holding `state`: a failing animation takes the
    /// state lock from its own thread, and `stop` waits for that thread.
    animator: Arc<Mutex<Animator>>,
    /// The one writer. Held across stop → write or sweep → start by every
    /// path that touches the lights, so two socket connections, the
    /// suspend hook and the SIGTERM handler cannot interleave frames - and
    /// an effect cannot be left running after a write that cleared it.
    ///
    /// Taken first, before `animator` and `state`. The effect thread never
    /// takes it, so stopping the animation while holding it cannot hang.
    hw: Arc<Mutex<()>>,
    /// Set once by the daemon; `None` in tests, where conditions are only
    /// what [`RgbModule::set_conditions`] was told.
    conditions_source: Arc<Mutex<Option<ConditionsSource>>>,
}

/// The guard [`RgbModule::hw`] hands out; the `*_locked` methods take one
/// as proof it is held.
type Hw<'a> = std::sync::MutexGuard<'a, ()>;

impl RgbModule {
    pub fn new() -> Self {
        Self::with_store(ConfigStore::system())
    }

    pub fn with_store(store: ConfigStore) -> Self {
        let loaded = store.load::<RgbConfig>("rgb");
        match &loaded.outcome {
            LoadOutcome::Loaded => {
                log_info!("rgb config loaded from {}", store.path_for("rgb").display());
            }
            LoadOutcome::Missing => {}
            LoadOutcome::Recovered { backup, reason } => {
                log_warn!(
                    "rgb config was unreadable ({reason}); using defaults{}",
                    backup
                        .as_ref()
                        .map(|b| format!(", previous file kept at {}", b.display()))
                        .unwrap_or_default()
                );
            }
            LoadOutcome::TooNew { found } => {
                log_warn!(
                    "rgb config is version {found}, newer than this build \
                     understands; using defaults and leaving the file alone"
                );
            }
        }
        let mut config = loaded.value;
        // A file edited by hand, or written before ZONES was what it is,
        // must not reach the payload builder the wrong length.
        config.zones.resize(ZONES, Rgb::BLACK);
        config.brightness = config.brightness.min(100);
        config.fps = config.fps.clamp(effects::FPS_MIN, effects::FPS_MAX);
        config.battery_fps = config.battery_fps.min(effects::FPS_MAX);
        config.effect = config.effect.map(Effect::normalised);
        let probe = probe::probe_with(
            config.dialect.pinned(),
            Policy {
                allow_truncated_four_zone: config.allow_truncated_four_zone,
            },
        );

        // `Loaded`, not merely "the flag is on": the default config is
        // four black zones, and restoring that on a first run would put
        // out a keyboard the firmware had lit. Nothing to restore until
        // there is a file to restore from.
        let stored = matches!(loaded.outcome, LoadOutcome::Loaded);
        // Before the restore, so its first write lands on a lit keyboard.
        // Independent of it: somebody with restore off still asked for the
        // keyboard to come on.
        let keyboard = backlight::drives_keyboard(config.dialect.resolve(&probe.lighting.dialects));
        if config.force_backlight_on && keyboard && probe.lighting.acpi_call {
            match backlight::turn_on() {
                Ok(true) => log_info!("keyboard backlight was off; switched it on"),
                Ok(false) => {}
                Err(e) => log_warn!("could not switch the keyboard backlight on: {e}"),
            }
        }
        // A hand-over between users is not a boot: the lights on file are
        // the ones the person now in front of the machine had.
        let restoring = (config.restore_on_start || pyren_core::handover::in_progress())
            && stored
            && probe.lighting.present;
        let module = Self {
            probe: Arc::new(Mutex::new(probe)),
            store,
            state: Arc::new(Mutex::new(State {
                config,
                conditions: Conditions::default(),
                owned: restoring,
                dark: false,
                backlight_off: false,
                backlight_unsupported: false,
                last_error: None,
                last_save_error: None,
            })),
            animator: Arc::new(Mutex::new(Animator::new())),
            hw: Arc::new(Mutex::new(())),
            conditions_source: Arc::new(Mutex::new(None)),
        };

        if restoring {
            let state = lock(&module.state);
            let (zones, brightness) = (state.config.zones.clone(), state.config.brightness);
            let effect = state.config.effect.clone();
            let animate = state.config.power_animation;
            drop(state);
            // Through a dialect that answered its probe, pinned or not:
            // `resolve` gives nothing for one that did not.
            let chosen = module.chosen_dialect(&module.current_probe());
            let hw = module.hw();
            match (chosen, effect) {
                // Blocks startup for the length of the sweep, a second
                // and a bit. Worth it: the alternative is the socket
                // answering while the lights are still coming up, and a
                // `setZones` in that second landing under the sweep.
                (Some(_), _) if animate => {
                    if let Err(e) = module.power_on_locked(&hw) {
                        log_warn!("could not bring the lights up: {e}");
                    }
                }
                (Some(_), Some(effect)) => {
                    if let Err(e) = module.start_effect_locked(&hw, effect) {
                        log_warn!("could not restore the lighting effect: {e}");
                    }
                }
                (Some(dialect), None) => {
                    if let Err(e) = dialect.write_colors(&zones, brightness, module.policy()) {
                        log_warn!("could not restore the lights: {e}");
                        lock(&module.state).last_error = Some(e.to_msg());
                    }
                }
                (None, _) => log_warn!("not restoring the lights: no lighting dialect answered"),
            }
            drop(hw);
        }

        module
    }

    /// Takes the writer lock. See [`RgbModule::hw`].
    fn hw(&self) -> Hw<'_> {
        self.hw.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What lighting this machine has, re-asked only if something about
    /// the interfaces has moved since the last time. The daemon prints it
    /// at startup, which is the fastest way to answer "why is there no
    /// lighting page".
    ///
    /// The cheap half - is `hp-wmi` there, is `/proc/acpi/call` there, is
    /// the module installed - costs three `stat`s and is exactly what
    /// changes while the daemon runs. The expensive half is asking the
    /// firmware, and that only becomes a *different* question when the
    /// cheap half has changed. So this is a poll-safe accessor, and
    /// `getCapabilities` stays the one that always asks.
    pub fn probe(&self) -> Probe {
        self.current_probe()
    }

    fn current_probe(&self) -> Probe {
        let (pinned, policy) = (self.pinned(), self.policy());
        let mut cached = lock_probe(&self.probe);
        if probe::interfaces() != cached.lighting.interfaces() {
            *cached = probe::probe_with(pinned, policy);
        }
        cached.clone()
    }

    fn pinned(&self) -> Option<Dialect> {
        lock(&self.state).config.dialect.pinned()
    }

    fn policy(&self) -> Policy {
        Policy {
            allow_truncated_four_zone: lock(&self.state).config.allow_truncated_four_zone,
        }
    }

    /// A fresh probe, always, replacing the cached one. What
    /// `rgb.getCapabilities` is.
    fn reprobe(&self) -> Probe {
        let fresh = probe::probe_with(self.pinned(), self.policy());
        *lock_probe(&self.probe) = fresh.clone();
        fresh
    }

    fn status(&self) -> Value {
        // Before the state lock, not inside it: this can take the probe
        // lock and there is no reason to hold both.
        let probe = self.current_probe();
        // Both of these take the state lock, and this one is not
        // reentrant: resolving the dialect before the guard rather than
        // under it is the difference between a status read and a hang.
        let active = self.chosen_dialect(&probe);
        // How the active dialect writes, where it has more than one way.
        let write_mode = active.and_then(|d| {
            probe
                .lighting
                .dialects
                .iter()
                .find(|p| p.id == d.id())
                .and_then(|p| p.write_mode)
        });
        let animating = lock_animator(&self.animator).is_running();
        let state = lock(&self.state);
        json!({
            "capabilities": probe,
            // Which of the three ways of talking to the lights is in use,
            // and whether that was worked out or chosen. A UI that shows
            // only the first would leave a user unable to tell an
            // automatic pick from their own.
            "dialect": state.config.dialect.id(),
            "activeDialect": active.map(|d| d.id()),
            "zones": state.config.zones,
            "brightness": state.config.brightness,
            "restoreOnStart": state.config.restore_on_start,
            // What was asked for, and whether it is actually moving: an
            // effect whose writes kept failing stops itself and leaves
            // the reason in `error`.
            "effect": state.config.effect,
            "effectRunning": animating,
            // What was asked for, and what an effect actually gets once
            // the dialect's cap, the battery and the lid have had a say.
            "fps": state.config.fps,
            "effectiveFps": effective_fps(&state, active),
            "powerAnimation": state.config.power_animation,
            "allowTruncatedFourZone": state.config.allow_truncated_four_zone,
            "forceBacklightOn": state.config.force_backlight_on,
            // "full", "truncated" (four-zone writes through a cut-short
            // reply), or null where the active dialect has only one way.
            "writeMode": write_mode,
            // Put out by `powerOff` and not yet back.
            "dark": state.dark,
            // The Fn key has the backlight off; a running effect is paused.
            "backlightOff": state.backlight_off,
            "batteryFps": state.config.battery_fps,
            // Why an effect is running slower than `fps`, or not at all:
            // "brightness" (nothing drawn at 0 %), "lid" (paused),
            // "battery" (capped or paused), "dialect" (capped by what the
            // active dialect is sent), or null.
            "throttled": throttle_reason(&state, active),
            // What is reported is what we wrote, and only if we wrote it.
            // Reading the hardware back is `rgb.readZones`, which is a
            // separate call because it is four ACPI round trips.
            "owned": state.owned,
            "error": state.last_error,
            "saved": state.last_save_error.is_none(),
            "saveError": state.last_save_error,
        })
    }

    fn apply(&self, zones: Vec<Rgb>, brightness: u8) -> ModuleResult {
        let hw = self.hw();
        self.apply_locked(&hw, zones, brightness)?;
        drop(hw);
        Ok(self.status())
    }

    fn apply_locked(
        &self,
        _hw: &Hw<'_>,
        zones: Vec<Rgb>,
        brightness: u8,
    ) -> Result<(), ModuleError> {
        // A fresh probe rather than the startup one: the interesting case
        // is exactly the machine where `acpi_call` has just been installed
        // - or where the user has just pinned a different dialect.
        let probe = self.current_probe();
        let Some(dialect) = self.chosen_dialect(&probe) else {
            return Err(ModuleError::Unsupported);
        };
        // Before the write, or the effect's next frame lands on top of it.
        lock_animator(&self.animator).stop();

        match dialect.write_colors(&zones, brightness, self.policy()) {
            Ok(()) => {
                let mut state = lock(&self.state);
                state.config.zones = zones;
                state.config.brightness = brightness;
                state.config.effect = None;
                state.dark = false;
                state.owned = true;
                state.last_error = None;
                persist(&self.store, &mut state);
            }
            Err(e) => {
                lock(&self.state).last_error = Some(e.to_msg());
                return Err(dialect_error(e));
            }
        }
        Ok(())
    }

    /// Starts `effect` on the chosen dialect. Does not persist it; the
    /// callers that should, do.
    fn start_effect_locked(&self, _hw: &Hw<'_>, effect: Effect) -> Result<(), ModuleError> {
        let probe = self.current_probe();
        let dialect = self
            .chosen_dialect(&probe)
            .ok_or(ModuleError::Unsupported)?;
        let (brightness, fps) = {
            let state = lock(&self.state);
            (state.config.brightness, state.config.fps)
        };

        let mut animator = lock_animator(&self.animator);
        // Stopped before the sink is made: making the four-zone one is a
        // read, and a frame of the old effect must not be what it reads.
        animator.stop();
        let sink = dialect.frames(self.policy()).map_err(|e| {
            lock(&self.state).last_error = Some(e.to_msg());
            dialect_error(e)
        })?;

        let state = Arc::clone(&self.state);
        animator.start(effect, brightness, fps, sink, move |e| {
            log_warn!("the lighting effect stopped: {e}");
            lock(&state).last_error = Some(e.to_msg());
        });
        drop(animator);
        // The poll was idle while nothing animated, so what the throttle
        // holds may be from long ago.
        self.refresh_conditions();

        let mut state = lock(&self.state);
        state.owned = true;
        state.dark = false;
        state.last_error = None;
        Ok(())
    }

    /// Sweeps the lights in, from black to what the config says - the
    /// static zones, or the first frame of the effect, which then starts
    /// from exactly there.
    fn power_on_locked(&self, hw: &Hw<'_>) -> Result<(), ModuleError> {
        let probe = self.current_probe();
        let dialect = self
            .chosen_dialect(&probe)
            .ok_or(ModuleError::Unsupported)?;
        let (zones, brightness, effect) = {
            let state = lock(&self.state);
            let c = &state.config;
            (c.zones.clone(), c.brightness, c.effect.clone())
        };
        lock_animator(&self.animator).stop();

        let target = match &effect {
            Some(e) => effects::frame(e, 0.0),
            None => zones_array(&zones),
        };
        let mut sink = dialect.frames(self.policy()).map_err(|e| self.failed(e))?;
        let sweep = |k: f64, _: f64| Transition::PowerOn.apply(&target, k);
        match self.sweep_rate() {
            Some(fps) => effects::play(&mut sink, brightness, fps, Transition::DURATION, sweep),
            None => effects::jump(&mut sink, brightness, Transition::DURATION, sweep),
        }
        .map_err(|e| self.failed(e))?;
        drop(sink);

        match effect {
            Some(e) => self.start_effect_locked(hw, e)?,
            None => {
                let mut state = lock(&self.state);
                state.owned = true;
                state.dark = false;
                state.last_error = None;
            }
        }
        Ok(())
    }

    /// Sweeps the lights out to black. A running effect carries on moving
    /// under the sweep rather than freezing on the frame it was showing.
    ///
    /// The effect stays in the config: this is the lights going off, not
    /// somebody choosing a different colour, and `powerOn` brings it back.
    fn power_off_locked(&self, _hw: &Hw<'_>) -> Result<(), ModuleError> {
        let probe = self.current_probe();
        let dialect = self
            .chosen_dialect(&probe)
            .ok_or(ModuleError::Unsupported)?;
        let (zones, brightness) = {
            let state = lock(&self.state);
            (zones_array(&state.config.zones), state.config.brightness)
        };
        let rate = self.sweep_rate();
        let running = {
            let mut animator = lock_animator(&self.animator);
            let running = animator.current();
            animator.stop();
            running
        };

        let mut sink = dialect.frames(self.policy()).map_err(|e| self.failed(e))?;
        let sweep = |k: f64, t: f64| {
            let base = match &running {
                Some((effect, into)) => effects::frame(effect, into + t),
                None => zones,
            };
            Transition::PowerOff.apply(&base, k)
        };
        match rate {
            Some(fps) => effects::play(&mut sink, brightness, fps, Transition::DURATION, sweep),
            None => effects::jump(&mut sink, brightness, Transition::DURATION, sweep),
        }
        .map_err(|e| self.failed(e))?;

        let mut state = lock(&self.state);
        state.owned = true;
        state.dark = true;
        state.last_error = None;
        Ok(())
    }

    /// Records a hardware failure for `getStatus` and turns it into the
    /// socket's error.
    fn failed(&self, e: DialectError) -> ModuleError {
        lock(&self.state).last_error = Some(e.to_msg());
        dialect_error(e)
    }

    /// What the daemon does on its way out, called from its SIGTERM
    /// handler. Never fails: there is nobody left to tell.
    ///
    /// - The machine shutting down, with the power animation on: the
    ///   sweep out, which is the one the user asked for.
    /// - Anything else with an effect running - the service being stopped
    ///   or restarted: the static zones, so the keyboard is not left on
    ///   whichever frame the thread was killed in.
    /// - Otherwise nothing, like before there was a handler at all.
    ///
    /// Bounded by [`EXIT_TIMEOUT`]: the work runs on its own thread, and a
    /// firmware that does not answer is left behind rather than holding the
    /// daemon's exit - and the fans' hand-back after it - hostage.
    pub fn on_exit(&self, machine_stopping: bool) {
        let module = self.clone();
        let (done, finished) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("pyren-rgb-exit".into())
            .spawn(move || {
                module.exit_now(machine_stopping);
                let _ = done.send(());
            });
        match spawned {
            Ok(_) => {
                if finished.recv_timeout(EXIT_TIMEOUT).is_err() {
                    log_warn!(
                        "the lights did not settle within {} s of shutdown; leaving them",
                        EXIT_TIMEOUT.as_secs()
                    );
                }
            }
            Err(e) => log_warn!("could not tidy the lights on exit: {e}"),
        }
    }

    fn exit_now(&self, machine_stopping: bool) {
        let hw = self.hw();
        let animate = lock(&self.state).config.power_animation;
        if machine_stopping && animate {
            if let Err(e) = self.power_off_locked(&hw) {
                log_warn!("could not play the power-off sweep: {e}");
            }
            return;
        }
        let mut animator = lock_animator(&self.animator);
        if !animator.is_running() {
            return;
        }
        animator.stop();
        drop(animator);
        let (zones, brightness) = {
            let state = lock(&self.state);
            (state.config.zones.clone(), state.config.brightness)
        };
        if let Some(dialect) = self.chosen_dialect(&self.current_probe()) {
            if let Err(e) = dialect.write_colors(&zones, brightness, self.policy()) {
                log_warn!("could not put the static colours back: {e}");
            }
        }
    }

    /// `powerOn` / `powerOff`. With `ifEnabled` they are what the suspend
    /// hook calls: nothing unless the power animation is on, and a power
    /// on only after a power off.
    fn power(&self, on: bool, if_enabled: bool) -> ModuleResult {
        if if_enabled {
            let state = lock(&self.state);
            let wanted = state.config.power_animation && (!on || state.dark);
            drop(state);
            if !wanted {
                return Ok(self.status());
            }
        }
        let hw = self.hw();
        if on {
            self.power_on_locked(&hw)?;
        } else {
            self.power_off_locked(&hw)?;
        }
        drop(hw);
        Ok(self.status())
    }

    /// The daemon's watcher reports the charger and the lid here, every
    /// two seconds. Also where the backlight switch is polled, which is
    /// this module's own hardware; see [`Self::poll_backlight`]. Only a
    /// change does anything.
    /// Where fresh conditions come from when this module needs them
    /// outside the daemon's poll. See [`ConditionsSource`].
    pub fn set_conditions_source(&self, source: ConditionsSource) {
        *self
            .conditions_source
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(source);
    }

    /// Whether the conditions are worth polling: only a running effect
    /// changes with them. Everything else that reads them - a power sweep,
    /// an effect starting - asks for fresh ones itself.
    pub fn wants_conditions(&self) -> bool {
        lock_animator(&self.animator).is_running()
    }

    /// Reads the conditions through the source, if there is one, and
    /// takes them as [`Self::set_conditions`] would.
    pub fn refresh_conditions(&self) {
        let source = self
            .conditions_source
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(source) = source {
            self.set_conditions(source());
        }
    }

    pub fn set_conditions(&self, conditions: Conditions) {
        let backlight_off = self.poll_backlight(conditions);
        let mut state = lock(&self.state);
        if state.conditions == conditions && state.backlight_off == backlight_off {
            return;
        }
        if state.backlight_off != backlight_off {
            log_info!(
                "keyboard backlight {}; lighting effect {}",
                if backlight_off { "off" } else { "on" },
                if backlight_off { "paused" } else { "resumed" }
            );
        }
        state.conditions = conditions;
        state.backlight_off = backlight_off;
        drop(state);
        self.apply_throttle();
    }

    /// Whether the Fn key has the backlight off, asked only when the answer
    /// can save something: an effect running, with the lid open. The key
    /// never reaches Linux - the driver drops its WMI event - so asking is
    /// the only way to know.
    ///
    /// One ACPI call per watcher tick while an effect runs, against the
    /// thirty a second it stops while the keyboard is dark. Nothing at all
    /// with no effect, where the lights cost nothing to leave alone.
    ///
    /// Not asked means not off: an effect started later runs until the
    /// next tick says otherwise. A call that never reached the firmware
    /// keeps the last answer; a refusal means this firmware has no switch,
    /// and it is not asked again.
    fn poll_backlight(&self, conditions: Conditions) -> bool {
        let (previous, unsupported) = {
            let state = lock(&self.state);
            (state.backlight_off, state.backlight_unsupported)
        };
        let running = lock_animator(&self.animator).is_running();
        if unsupported || !running || conditions.lid_closed {
            return false;
        }
        // A `stat`, not a firmware call: the probe is cached.
        if !backlight::drives_keyboard(self.chosen_dialect(&self.current_probe())) {
            return false;
        }
        match backlight::read() {
            Ok(on) => !on,
            Err(e) if e.reached_the_firmware() => {
                log_info!("not watching the keyboard backlight switch: {e}");
                lock(&self.state).backlight_unsupported = true;
                false
            }
            Err(_) => previous,
        }
    }

    /// Hands the animator the limits that follow from the conditions and
    /// the battery setting.
    ///
    /// Brightness is deliberately **not** one of them, and the reason is
    /// worth keeping so nobody adds it: zero brightness does cost what a
    /// shut lid does, and it is already handled a layer down, twice. A
    /// running effect idles itself at zero (`effects.rs`, the `level == 0`
    /// arm) and a sweep collapses to a single write ([`effects::play`]).
    /// Pausing from out here would not be redundant but wrong - pausing
    /// returns before the one black frame that actually puts the keyboard
    /// out, so the last lit frame would stay on the keys.
    fn apply_throttle(&self) {
        let (conditions, battery_fps, backlight_off) = {
            let state = lock(&self.state);
            (
                state.conditions,
                state.config.battery_fps,
                state.backlight_off,
            )
        };
        let paused =
            conditions.lid_closed || backlight_off || (conditions.on_battery && battery_fps == 0);
        let limit = (conditions.on_battery && battery_fps > 0).then_some(battery_fps);
        let animator = lock_animator(&self.animator);
        animator.set_paused(paused);
        animator.set_limit(limit);
    }

    /// The frame rate a power sweep gets, or `None` for no frames at all -
    /// the same limits [`Self::apply_throttle`] puts on a running effect,
    /// which a sweep used to be exempt from for no better reason than
    /// being a different code path. A sweep is a second of writes at the
    /// full rate, which is the most expensive second the lights have, and
    /// it happens at exactly the moments that second is worth least: a
    /// suspend, a shutdown, a lid coming down.
    ///
    /// `None` is not "skip it": the end of the sweep is still written, in
    /// one go. The lights going out is the point of a power-off - it is
    /// the fade that nobody is there to see.
    fn sweep_rate(&self) -> Option<u8> {
        // Nothing polls them while no effect runs, and a sweep is exactly
        // the moment the lid or the charger has just changed.
        self.refresh_conditions();
        let state = lock(&self.state);
        let (fps, battery_fps) = (state.config.fps, state.config.battery_fps);
        let conditions = state.conditions;
        drop(state);
        // The lid is shut over the keyboard: whatever it shows, it shows
        // to nobody.
        if conditions.lid_closed {
            return None;
        }
        if conditions.on_battery {
            // 0 is the setting that means "no animation on battery".
            return (battery_fps > 0).then(|| fps.min(battery_fps));
        }
        Some(fps)
    }

    fn set_battery_fps(&self, fps: u8) -> ModuleResult {
        let mut state = lock(&self.state);
        state.config.battery_fps = fps.min(effects::FPS_MAX);
        persist(&self.store, &mut state);
        drop(state);
        self.apply_throttle();
        Ok(self.status())
    }

    /// The truncated four-zone setting. Re-probes, because whether
    /// `fourZone` is available depends on it, and restarts a running effect
    /// so its writer follows the new setting from the next frame.
    fn set_allow_truncated_four_zone(&self, enabled: bool) -> ModuleResult {
        let hw = self.hw();
        let effect = {
            let mut state = lock(&self.state);
            state.config.allow_truncated_four_zone = enabled;
            persist(&self.store, &mut state);
            state.config.effect.clone()
        };
        self.reprobe();
        let running = lock_animator(&self.animator).is_running();
        if let (true, Some(effect)) = (running, effect) {
            // Whatever the outcome, the setting is saved: a restart that
            // fails here is the setting doing its job, and leaves the reason
            // in `error`.
            if self.start_effect_locked(&hw, effect).is_err() {
                lock_animator(&self.animator).stop();
            }
        }
        drop(hw);
        Ok(self.status())
    }

    fn set_power_animation(&self, enabled: bool) -> ModuleResult {
        let mut state = lock(&self.state);
        state.config.power_animation = enabled;
        persist(&self.store, &mut state);
        drop(state);
        Ok(self.status())
    }

    fn set_effect(&self, effect: Effect, brightness: Option<u8>, fps: Option<u8>) -> ModuleResult {
        let effect = effect.normalised();
        let hw = self.hw();
        {
            let mut state = lock(&self.state);
            if let Some(b) = brightness {
                state.config.brightness = b;
            }
            if let Some(f) = fps {
                state.config.fps = f;
            }
        }
        self.start_effect_locked(&hw, effect.clone())?;
        let mut state = lock(&self.state);
        state.config.effect = Some(effect);
        persist(&self.store, &mut state);
        drop(state);
        drop(hw);
        Ok(self.status())
    }

    /// Back to the static zones, which are written again: the last frame
    /// of an effect is not a colour anybody chose.
    fn stop_effect(&self) -> ModuleResult {
        let (zones, brightness) = {
            let state = lock(&self.state);
            (state.config.zones.clone(), state.config.brightness)
        };
        self.apply(zones, brightness)
    }

    /// The brightness slider. With an effect set this moves it without
    /// restarting it; with none it is a write of the static zones.
    ///
    /// The one case worth spelling out is an effect that is *set* but not
    /// *moving* - its writes failed often enough that it gave up, or
    /// `powerOff` put the lights out under it. Sliding the brightness then
    /// used to fall through to [`Self::apply`], which clears
    /// `config.effect`: the effect the user chose disappeared from their
    /// settings because they touched a slider. So it is started again
    /// instead, at the new brightness, and a machine whose lighting really
    /// has gone away answers with that error rather than quietly becoming
    /// a static keyboard.
    fn set_brightness(&self, brightness: u8) -> ModuleResult {
        let hw = self.hw();
        let (effect, zones) = {
            let state = lock(&self.state);
            (state.config.effect.clone(), state.config.zones.clone())
        };
        let Some(effect) = effect else {
            self.apply_locked(&hw, zones, brightness)?;
            drop(hw);
            return Ok(self.status());
        };

        let animator = lock_animator(&self.animator);
        let moving = animator.is_running();
        if moving {
            animator.set_brightness(brightness);
        }
        drop(animator);

        {
            // Before the restart below, which reads the brightness from
            // the config rather than being handed it.
            let mut state = lock(&self.state);
            state.config.brightness = brightness;
            persist(&self.store, &mut state);
        }
        if !moving {
            self.start_effect_locked(&hw, effect)?;
        }
        drop(hw);
        Ok(self.status())
    }

    /// The dialect a call would go through: the user's if they pinned one,
    /// otherwise the first that answered.
    fn chosen_dialect(&self, probe: &Probe) -> Option<Dialect> {
        lock(&self.state)
            .config
            .dialect
            .resolve(&probe.lighting.dialects)
    }

    fn set_dialect(&self, choice: Selection) -> ModuleResult {
        let mut state = lock(&self.state);
        state.config.dialect = choice;
        persist(&self.store, &mut state);
        drop(state);
        // Re-probed, because pinning a dialect is exactly the moment
        // somebody wants to know whether it answers.
        self.reprobe();
        Ok(self.status())
    }

    /// Saved only. The switch happens at daemon start, not here.
    fn set_force_backlight_on(&self, enabled: bool) -> ModuleResult {
        let mut state = lock(&self.state);
        state.config.force_backlight_on = enabled;
        persist(&self.store, &mut state);
        drop(state);
        Ok(self.status())
    }

    fn set_restore_on_start(&self, enabled: bool) -> ModuleResult {
        let mut state = lock(&self.state);
        state.config.restore_on_start = enabled;
        persist(&self.store, &mut state);
        drop(state);
        Ok(self.status())
    }

    fn brightness_from(&self, params: &Value) -> u8 {
        match params.get("brightness").and_then(Value::as_i64) {
            Some(value) => clamp_brightness(value),
            None => lock(&self.state).config.brightness,
        }
    }
}

impl Default for RgbModule {
    fn default() -> Self {
        Self::new()
    }
}

impl Module for RgbModule {
    fn id(&self) -> &'static str {
        "rgb"
    }

    fn is_supported(&self) -> bool {
        self.current_probe().supported
    }

    fn call(&self, method: &str, params: Value) -> ModuleResult {
        match method {
            // Re-probed rather than cached, so that installing acpi_call
            // and asking again is a complete workflow.
            "getCapabilities" => serde_json::to_value(self.reprobe())
                .map_err(|e| ModuleError::Internal(e.to_string())),

            "getStatus" => Ok(self.status()),

            "setZones" => {
                let zones = params.get("zones").cloned().ok_or_else(|| {
                    ModuleError::localised(
                        ErrorKind::InvalidParams,
                        msg!(
                            "rgb.err.zonesRequired",
                            "params.zones is required: four colours, '#rrggbb' or [r, g, b]"
                        ),
                    )
                })?;
                let zones: Vec<Rgb> = serde_json::from_value(zones)
                    .map_err(|e| ModuleError::InvalidParams(format!("invalid zones: {e}")))?;
                if zones.is_empty() || zones.len() > ZONES {
                    return Err(ModuleError::localised(
                        ErrorKind::InvalidParams,
                        msg!(
                            "rgb.err.zonesCount",
                            { "max" => ZONES, "got" => zones.len() },
                            "params.zones takes 1 to {max} colours, not {got}"
                        ),
                    ));
                }
                let brightness = self.brightness_from(&params);
                // Short is padded here rather than in the payload builder,
                // so the stored config and the buffer say the same thing.
                let mut zones = zones;
                zones.resize(ZONES, Rgb::BLACK);
                self.apply(zones, brightness)
            }

            "setStatic" => {
                let color = params.get("color").cloned().ok_or_else(|| {
                    ModuleError::localised(
                        ErrorKind::InvalidParams,
                        msg!(
                            "rgb.err.colorRequired",
                            "params.color is required: '#rrggbb' or [r, g, b]"
                        ),
                    )
                })?;
                let color: Rgb = serde_json::from_value(color)
                    .map_err(|e| ModuleError::InvalidParams(format!("invalid colour: {e}")))?;
                let brightness = self.brightness_from(&params);
                self.apply(vec![color; ZONES], brightness)
            }

            // Brightness 0 as well as black: on some firmwares one alone
            // leaves a dim glow, and "off" should mean off.
            "off" => self.apply(vec![Rgb::BLACK; ZONES], 0),

            "readZones" => {
                let probe = self.current_probe();
                let dialect = self
                    .chosen_dialect(&probe)
                    .ok_or(ModuleError::Unsupported)?;
                // Under the writer lock: an effect's next frame must not
                // land between this read's write and read halves.
                let hw = self.hw();
                let colors = dialect.read_colors().map_err(dialect_error)?;
                drop(hw);
                Ok(json!({ "zones": colors, "dialect": dialect.id() }))
            }

            // Pinning one by hand. `auto` puts it back.
            "setDialect" => {
                let id = params
                    .get("dialect")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ModuleError::localised(
                            ErrorKind::InvalidParams,
                            msg!(
                                "rgb.err.dialectRequired",
                                "params.dialect is required: 'auto', or one of the ids in \
                             getCapabilities"
                            ),
                        )
                    })?;
                let choice = Selection::from_id(id).ok_or_else(|| {
                    ModuleError::localised(
                        ErrorKind::InvalidParams,
                        msg!(
                            "rgb.err.dialectUnknown",
                            { "got" => id.to_string() },
                            "there is no lighting dialect called {got}"
                        ),
                    )
                })?;
                self.set_dialect(choice)
            }

            "setRestoreOnStart" => {
                let enabled = params
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| {
                        ModuleError::InvalidParams("params.enabled must be a boolean".into())
                    })?;
                self.set_restore_on_start(enabled)
            }

            "listEffects" => Ok(json!({
                "effects": EffectKind::ALL.iter().map(|k| json!({
                    "id": k.id(),
                    "usesColors": k.uses_colors(),
                    "defaults": Effect::new(*k).normalised(),
                })).collect::<Vec<_>>(),
                "maxColors": effects::MAX_COLORS,
                "speed": { "min": effects::SPEED_MIN, "max": effects::SPEED_MAX, "default": effects::SPEED_DEFAULT },
                "fps": { "min": effects::FPS_MIN, "max": effects::FPS_MAX, "default": effects::FPS_DEFAULT },
            })),

            "setEffect" => {
                let effect = params.get("effect").cloned().ok_or_else(|| {
                    ModuleError::localised(
                        ErrorKind::InvalidParams,
                        msg!(
                            "rgb.err.effectRequired",
                            "params.effect is required: { kind, colors?, speed?, direction? }"
                        ),
                    )
                })?;
                let effect: Effect = serde_json::from_value(effect)
                    .map_err(|e| ModuleError::InvalidParams(format!("invalid effect: {e}")))?;
                let brightness = params
                    .get("brightness")
                    .and_then(Value::as_i64)
                    .map(clamp_brightness);
                let fps = params
                    .get("fps")
                    .and_then(Value::as_i64)
                    .map(effects::clamp_fps);
                self.set_effect(effect, brightness, fps)
            }

            "stopEffect" => self.stop_effect(),

            "powerOn" | "powerOff" => {
                let if_enabled = params
                    .get("ifEnabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.power(method == "powerOn", if_enabled)
            }

            "setBatteryFps" => {
                let fps = params.get("fps").and_then(Value::as_i64).ok_or_else(|| {
                    ModuleError::InvalidParams("params.fps must be a number, 0-60".into())
                })?;
                self.set_battery_fps(fps.clamp(0, i64::from(effects::FPS_MAX)) as u8)
            }

            "setPowerAnimation" => {
                let enabled = params
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| {
                        ModuleError::InvalidParams("params.enabled must be a boolean".into())
                    })?;
                self.set_power_animation(enabled)
            }

            "setForceBacklightOn" => {
                let enabled = params
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| {
                        ModuleError::InvalidParams("params.enabled must be a boolean".into())
                    })?;
                self.set_force_backlight_on(enabled)
            }

            "setAllowTruncatedFourZone" => {
                let enabled = params
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| {
                        ModuleError::InvalidParams("params.enabled must be a boolean".into())
                    })?;
                self.set_allow_truncated_four_zone(enabled)
            }

            "setBrightness" => {
                let brightness = params
                    .get("brightness")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| {
                        ModuleError::InvalidParams(
                            "params.brightness must be a number, 0-100".into(),
                        )
                    })?;
                self.set_brightness(clamp_brightness(brightness))
            }

            other => Err(ModuleError::UnknownMethod(other.to_string())),
        }
    }
}

/// Hardware failures, translated for the socket.
///
/// The one worth spelling out is `NotLoaded`: it is **not** `notCapable`,
/// which a client is entitled to read as "this machine will never do it".
/// A missing `acpi_call` is one `pacman -S` away, so it goes out as a
/// plain failure whose message names the package.
fn dialect_error(e: DialectError) -> ModuleError {
    use pyren_core::acpi::AcpiError;
    let kind = match &e {
        DialectError::Acpi(AcpiError::NotLoaded) => ErrorKind::Failed,
        DialectError::Acpi(AcpiError::PermissionDenied) => ErrorKind::PermissionDenied,
        DialectError::Acpi(AcpiError::Io(_)) => ErrorKind::Io,
        DialectError::NeedsRoot => ErrorKind::PermissionDenied,
        DialectError::Io(_) => ErrorKind::Io,
        // The call worked and the firmware said no. That is this machine
        // saying it does not speak *this dialect* - which is why it is
        // worth trying another before believing it about the hardware.
        DialectError::Refused(_) | DialectError::ReturnCode(_) => ErrorKind::NotCapable,
        DialectError::Unreadable(_) => ErrorKind::Failed,
        // Refused on this side, not the firmware's: a truncated buffer, an
        // unknown shape, a device owned by an unexpected driver. Often
        // fixable (another dialect, a kernel module), so not `notCapable`.
        DialectError::Unsafe(_) => ErrorKind::Failed,
    };
    ModuleError::localised(kind, e.to_msg())
}

fn persist(store: &ConfigStore, state: &mut State) {
    match store.save("rgb", &state.config) {
        Ok(()) => state.last_save_error = None,
        Err(e) => {
            log_warn!("could not save rgb config: {e}");
            state.last_save_error = Some(e.to_string());
        }
    }
}

fn lock(state: &Arc<Mutex<State>>) -> std::sync::MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

fn throttle_reason(state: &State, active: Option<Dialect>) -> Option<&'static str> {
    // First, because it outranks both: at zero nothing is drawn at all,
    // whatever the lid and the charger are doing.
    if state.config.brightness == 0 {
        Some("brightness")
    } else if state.conditions.lid_closed {
        Some("lid")
    } else if state.backlight_off {
        Some("backlight")
    } else if state.conditions.on_battery && state.config.battery_fps < state.config.fps {
        Some("battery")
    } else if active.is_some_and(|d| d.max_fps() < state.config.fps) {
        Some("dialect")
    } else {
        None
    }
}

/// The frames a second an effect actually gets: the rate asked for, under
/// the active dialect's cap and the battery setting, and none at all with
/// the lid shut or the brightness at zero. Mirrors what [`Animator`] does
/// with the same numbers.
fn effective_fps(state: &State, active: Option<Dialect>) -> u8 {
    if state.config.brightness == 0 || state.conditions.lid_closed || state.backlight_off {
        return 0;
    }
    let mut fps = state.config.fps;
    if let Some(dialect) = active {
        fps = fps.min(dialect.max_fps());
    }
    if state.conditions.on_battery {
        if state.config.battery_fps == 0 {
            return 0;
        }
        fps = fps.min(state.config.battery_fps);
    }
    fps
}

fn zones_array(zones: &[Rgb]) -> [Rgb; ZONES] {
    let mut out = [Rgb::BLACK; ZONES];
    for (slot, c) in out.iter_mut().zip(zones) {
        *slot = *c;
    }
    out
}

fn lock_animator(animator: &Mutex<Animator>) -> std::sync::MutexGuard<'_, Animator> {
    animator.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_probe(probe: &Mutex<Probe>) -> std::sync::MutexGuard<'_, Probe> {
    probe.lock().unwrap_or_else(|e| e.into_inner())
}

/// Test-only serialisation of `PYREN_ACPI_CALL`.
///
/// One test redirects the interface at a writable temp file to read back
/// exactly what went down the wire; several others ask what this machine
/// answers. The variable is process-global and the harness runs tests in
/// parallel threads, so on a machine with `acpi_call` loaded the second
/// group can run *while* the first has the interface pointed at a plain
/// file - and a plain file accepts everything, so "nobody was asked" and
/// "the firmware refused" swap places. Both groups take this lock: one to
/// redirect, one to be sure nothing is redirected under it.
#[cfg(test)]
pub(crate) mod testenv {
    use std::path::Path;
    use std::sync::{Mutex, MutexGuard};

    static LOCK: Mutex<()> = Mutex::new(());

    /// Holds the lock, and puts the variables back the way they were.
    pub(crate) struct AcpiEnv {
        // A test that panicked while holding the lock has already failed;
        // the next one still needs the redirection to work.
        _guard: MutexGuard<'static, ()>,
        /// Each variable this guard set, with what it held before.
        restore: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl AcpiEnv {
        fn set(&mut self, name: &'static str, value: &Path) {
            self.restore.push((name, std::env::var_os(name)));
            std::env::set_var(name, value);
        }
    }

    /// Points `acpi_call` at `path` for as long as the guard lives.
    pub(crate) fn redirect(path: &Path) -> AcpiEnv {
        let mut env = real();
        env.set("PYREN_ACPI_CALL", path);
        env
    }

    /// Points `acpi_call` at `acpi` and the kernel's zone files at `zones`:
    /// a whole machine of fixtures, for a test that drives the module.
    pub(crate) fn fixture(acpi: &Path, zones: &Path) -> AcpiEnv {
        let mut env = redirect(acpi);
        env.set("PYREN_RGB_ZONES_DIR", zones);
        env
    }

    /// Takes the lock without changing anything - what a test that asks
    /// the *real* machine needs, so no redirection is in force while it
    /// runs.
    pub(crate) fn real() -> AcpiEnv {
        let guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        AcpiEnv {
            _guard: guard,
            restore: Vec::new(),
        }
    }

    /// A directory of four zone files, all black.
    pub(crate) fn zone_files(dir: &Path) {
        std::fs::create_dir_all(dir).expect("a temp dir is writable");
        for zone in 0..crate::ZONES {
            std::fs::write(dir.join(format!("zone{zone:02}")), "000000").unwrap();
        }
    }

    impl Drop for AcpiEnv {
        fn drop(&mut self) {
            for (name, previous) in self.restore.drain(..).rev() {
                match previous {
                    Some(previous) => std::env::set_var(name, previous),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module() -> RgbModule {
        let dir = std::env::temp_dir().join(format!(
            "pyren-rgb-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        RgbModule::with_store(ConfigStore::at(dir))
    }

    #[test]
    fn capabilities_report_both_paths_whether_or_not_either_is_here() {
        // Reads the ACPI interface: no redirection may run under it.
        let _acpi = crate::testenv::real();
        let reply = module()
            .call("getCapabilities", Value::Null)
            .expect("probing cannot fail");
        assert!(
            reply.get("perKey").is_some(),
            "both paths are reported, not just the driven one"
        );
        assert!(reply.get("lighting").is_some());
        assert_eq!(reply["perKey"]["ported"], false);
        // Every dialect is listed even where none of them answered: a UI
        // offering the manual override has to be able to name the choices.
        let dialects = reply["lighting"]["dialects"]
            .as_array()
            .expect("a list of dialects");
        assert_eq!(dialects.len(), dialect::ORDER.len());
    }

    /// Bad arguments must be rejected before anything reaches
    /// `/proc/acpi/call`, so that a typo cannot become a hardware write.
    #[test]
    fn malformed_colours_are_refused_as_invalid_params() {
        // Reads the ACPI interface: no redirection may run under it.
        let _acpi = crate::testenv::real();
        let module = module();
        for (method, params) in [
            ("setZones", json!({})),
            ("setZones", json!({ "zones": [] })),
            (
                "setZones",
                json!({ "zones": ["#ff0000", "#00ff00", "#0000ff", "#fff", "#000"] }),
            ),
            ("setZones", json!({ "zones": ["not a colour"] })),
            ("setStatic", json!({})),
            ("setStatic", json!({ "color": "#zzz" })),
            ("setRestoreOnStart", json!({ "enabled": "yes" })),
            ("setEffect", json!({})),
            ("setEffect", json!({ "effect": { "kind": "disco" } })),
            (
                "setEffect",
                json!({ "effect": { "kind": "wave", "colors": ["nope"] } }),
            ),
            ("setBrightness", json!({})),
            ("setPowerAnimation", json!({ "enabled": "yes" })),
            ("setForceBacklightOn", json!({ "enabled": "yes" })),
            ("setBatteryFps", json!({ "fps": "fast" })),
        ] {
            let error = module
                .call(method, params.clone())
                .expect_err("should be refused");
            assert_eq!(
                error.kind(),
                pyren_core::ErrorKind::InvalidParams,
                "{method} {params}: {error}"
            );
        }
    }

    #[test]
    fn an_unknown_method_is_its_own_kind() {
        // Reads the ACPI interface: no redirection may run under it.
        let _acpi = crate::testenv::real();
        let error = module().call("rainbow", Value::Null).unwrap_err();
        assert_eq!(error.kind(), pyren_core::ErrorKind::UnknownMethod);
    }

    /// The config is what a hand-edited file could get wrong, and a
    /// three-zone list reaching the payload builder would silently leave
    /// zone four black rather than saying anything.
    #[test]
    fn a_config_with_the_wrong_number_of_zones_is_squared_up_on_load() {
        // Probes the real machine on load: no redirection may run under it.
        let _acpi = crate::testenv::real();
        let dir = std::env::temp_dir().join(format!("pyren-rgb-resize-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ConfigStore::at(&dir);
        store
            .save("rgb", &json!({ "zones": ["#ff0000"], "brightness": 240 }))
            .expect("a temp dir is writable");

        let module = RgbModule::with_store(store);
        let status = module.status();
        assert_eq!(status["zones"].as_array().unwrap().len(), ZONES);
        assert_eq!(status["zones"][0], "#ff0000");
        assert_eq!(status["zones"][3], "#000000");
        assert_eq!(status["brightness"], 100, "brightness is a percentage");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The bug this caught on the development laptop: `getStatus` handed
    /// back the probe taken when the daemon started, so it went on saying
    /// "acpi_call is not installed" for as long as the daemon lived after
    /// somebody installed it. A status read and a capabilities read must
    /// describe the same machine.
    #[test]
    fn a_status_read_does_not_describe_the_machine_as_it_was_at_startup() {
        // Reads the ACPI interface: no redirection may run under it.
        let _acpi = crate::testenv::real();
        let module = module();
        let fresh = module
            .call("getCapabilities", Value::Null)
            .expect("probing cannot fail");
        let status = module
            .call("getStatus", Value::Null)
            .expect("status cannot fail");
        assert_eq!(status["capabilities"], fresh);
    }

    /// The suspend hook runs on every suspend of every machine with the
    /// service installed. With the animation off it must not touch the
    /// lights at all - not even to read them.
    #[test]
    fn the_suspend_hook_does_nothing_while_the_power_animation_is_off() {
        let dir = std::env::temp_dir().join(format!("pyren-rgb-hook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("acpi_call");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&file, "").unwrap();
        let _acpi = crate::testenv::redirect(&file);

        let module = RgbModule::with_store(ConfigStore::at(dir.join("config")));
        std::fs::write(&file, "").unwrap();
        for method in ["powerOff", "powerOn"] {
            let status = module
                .call(method, json!({ "ifEnabled": true }))
                .expect("a no-op cannot fail");
            assert_eq!(status["dark"], false, "{method}");
            assert_eq!(status["owned"], false, "{method}");
        }
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "",
            "nothing reached acpi_call"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Lighting comes back on its own. Nothing in the power module -
    /// the auto-switch, `restoreModeOnStart`, the mode in force - is
    /// consulted here or reachable from here, and this pins that down: a
    /// stored config restores with no power state in the picture at all,
    /// and a machine with no stored config still has its lights left
    /// alone.
    #[test]
    fn stored_colours_come_back_without_anything_from_the_power_side() {
        let dir = std::env::temp_dir().join(format!("pyren-rgb-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("acpi_call");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&file, "").unwrap();
        let _acpi = crate::testenv::redirect(&file);

        let config = dir.join("config");
        let fresh = RgbModule::with_store(ConfigStore::at(&config));
        assert_eq!(
            fresh.status()["restoreOnStart"],
            true,
            "on without being asked"
        );
        assert_eq!(
            fresh.status()["owned"],
            false,
            "a first run leaves the lights alone"
        );

        let store = ConfigStore::at(&config);
        store
            .save(
                "rgb",
                &json!({ "zones": ["#c500fc", "#c500fc", "#c500fc", "#c500fc"] }),
            )
            .expect("a temp dir is writable");
        let restored = RgbModule::with_store(store);
        let status = restored.status();
        assert_eq!(status["restoreOnStart"], true);
        assert_eq!(
            status["owned"],
            restored.probe().lighting.present,
            "a stored config is restored wherever there are lights to restore it to"
        );
        assert_eq!(status["zones"][0], "#c500fc");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_status_says_why_an_effect_is_held_back() {
        let _acpi = crate::testenv::real();
        let module = module();
        // Null, or "dialect" on a machine whose lights answer an
        // unprivileged read and cap the default rate.
        let unthrottled = module.status()["throttled"].clone();
        assert!(
            unthrottled.is_null() || unthrottled == "dialect",
            "{unthrottled}"
        );
        module.set_conditions(Conditions {
            on_battery: true,
            lid_closed: false,
        });
        assert_eq!(
            module.status()["throttled"],
            "battery",
            "15 on battery is below the 30 asked for"
        );
        module.set_conditions(Conditions {
            on_battery: true,
            lid_closed: true,
        });
        assert_eq!(
            module.status()["throttled"],
            "lid",
            "the lid wins: nothing is written"
        );
        module.set_conditions(Conditions::default());
        assert_eq!(module.status()["throttled"], unthrottled);
    }

    /// Every path that touches the lights waits for the writer lock: while
    /// something holds it, none of them writes a byte.
    #[test]
    fn every_hardware_path_waits_for_the_writer_lock() {
        let dir = std::env::temp_dir().join(format!("pyren-rgb-hw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let zones = dir.join("rgb_zones");
        crate::testenv::zone_files(&zones);
        let _env = crate::testenv::fixture(&dir.join("no-acpi-call/call"), &zones);
        let module = RgbModule::with_store(ConfigStore::at(dir.join("config")));
        assert_eq!(module.status()["activeDialect"], "kernelZones");

        let zone0 = || std::fs::read_to_string(zones.join("zone00")).unwrap();
        for (method, params) in [
            ("setZones", json!({ "zones": ["#112233"] })),
            ("setStatic", json!({ "color": "#445566" })),
            ("powerOff", json!({})),
            ("powerOn", json!({})),
            ("readZones", json!({})),
            ("setEffect", json!({ "effect": { "kind": "spectrum" } })),
            ("setBrightness", json!({ "brightness": 50 })),
            ("setAllowTruncatedFourZone", json!({ "enabled": false })),
            ("off", json!({})),
        ] {
            let before = zone0();
            let held = module.hw();
            let worker = {
                let module = module.clone();
                std::thread::spawn(move || module.call(method, params))
            };
            std::thread::sleep(std::time::Duration::from_millis(150));
            assert!(
                !worker.is_finished(),
                "{method} ran while the writer lock was held"
            );
            // A running effect's own frames are not a hardware path of a
            // call: they are the thread the call would stop.
            if !module.status()["effectRunning"].as_bool().unwrap() {
                assert_eq!(
                    zone0(),
                    before,
                    "{method} wrote while the writer lock was held"
                );
            }
            drop(held);
            worker
                .join()
                .unwrap()
                .unwrap_or_else(|e| panic!("{method}: {e}"));
        }
        drop(module);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The setting is saved, reported, and refuses a non-boolean.
    #[test]
    fn the_truncated_four_zone_setting_is_on_by_default_and_saved() {
        let dir = std::env::temp_dir().join(format!("pyren-rgb-trunc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _acpi = crate::testenv::redirect(&dir.join("no-acpi-call/call"));
        let module = RgbModule::with_store(ConfigStore::at(&dir));
        assert_eq!(module.status()["allowTruncatedFourZone"], true);

        let err = module
            .call("setAllowTruncatedFourZone", json!({ "enabled": "no" }))
            .unwrap_err();
        assert_eq!(err.kind(), pyren_core::ErrorKind::InvalidParams);

        let status = module
            .call("setAllowTruncatedFourZone", json!({ "enabled": false }))
            .expect("a setting");
        assert_eq!(status["allowTruncatedFourZone"], false);
        let stored = ConfigStore::at(&dir).load::<RgbConfig>("rgb").value;
        assert!(!stored.allow_truncated_four_zone);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// With no effect running the switch is not asked: the watcher's tick
    /// must cost nothing where there is nothing to save.
    #[test]
    fn the_backlight_is_only_asked_while_an_effect_runs() {
        let dir = std::env::temp_dir().join(format!("pyren-rgb-bl-poll-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let call = dir.join("call");
        let _acpi = crate::testenv::redirect(&call);
        let module = RgbModule::with_store(ConfigStore::at(&dir));
        let _ = std::fs::remove_file(&call);

        module.set_conditions(Conditions::default());
        assert!(
            !call.exists(),
            "no effect, and the firmware was asked anyway"
        );
        assert_eq!(module.status()["backlightOff"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The Fn key's off pauses an effect like a shut lid, and says so.
    #[test]
    fn a_dark_backlight_pauses_the_effect_and_says_so() {
        let _acpi = crate::testenv::real();
        let module = module();
        lock(&module.state).backlight_off = true;
        module.apply_throttle();
        let status = module.status();
        assert_eq!(status["throttled"], "backlight");
        assert_eq!(status["effectiveFps"], 0);
        assert_eq!(status["backlightOff"], true);
    }

    /// Off by default, saved, reported - and saving it touches nothing:
    /// the switch only happens at daemon start.
    #[test]
    fn the_force_backlight_setting_is_off_by_default_and_saved() {
        let dir = std::env::temp_dir().join(format!("pyren-rgb-backlight-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _acpi = crate::testenv::redirect(&dir.join("no-acpi-call/call"));
        let module = RgbModule::with_store(ConfigStore::at(&dir));
        assert_eq!(module.status()["forceBacklightOn"], false);

        let status = module
            .call("setForceBacklightOn", json!({ "enabled": true }))
            .expect("a setting");
        assert_eq!(status["forceBacklightOn"], true);
        assert!(
            status["error"].is_null(),
            "saving it is not a hardware call"
        );
        let stored = ConfigStore::at(&dir).load::<RgbConfig>("rgb").value;
        assert!(stored.force_backlight_on);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What an effect actually gets, reported beside what was asked.
    #[test]
    fn the_effective_frame_rate_follows_the_dialect_battery_and_lid() {
        let _acpi = crate::testenv::real();
        let module = module();
        let state = lock(&module.state);
        let mut copy = State {
            config: state.config.clone(),
            conditions: Conditions::default(),
            owned: false,
            dark: false,
            backlight_off: false,
            backlight_unsupported: false,
            last_error: None,
            last_save_error: None,
        };
        drop(state);
        copy.config.fps = 30;
        assert_eq!(effective_fps(&copy, None), 30);
        assert_eq!(
            effective_fps(&copy, Some(Dialect::FourZone)),
            dialect::MAX_FPS_WMI
        );
        assert_eq!(
            effective_fps(&copy, Some(Dialect::KernelZones)),
            dialect::MAX_FPS_KERNEL_ZONES
        );
        copy.conditions.on_battery = true;
        copy.config.battery_fps = 10;
        assert_eq!(effective_fps(&copy, Some(Dialect::FourZone)), 10);
        copy.config.battery_fps = 0;
        assert_eq!(effective_fps(&copy, Some(Dialect::FourZone)), 0);
        copy.conditions = Conditions {
            on_battery: false,
            lid_closed: true,
        };
        assert_eq!(effective_fps(&copy, None), 0);
    }

    /// Nothing polls the charger and the lid while no effect runs, so a
    /// sweep has to ask for them itself - and with no effect running the
    /// daemon must be told there is nothing worth polling for.
    #[test]
    fn an_idle_module_asks_for_conditions_only_when_it_sweeps() {
        let _acpi = crate::testenv::real();
        let module = module();
        assert!(!module.wants_conditions(), "no effect, nothing to poll for");

        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&asked);
        module.set_conditions_source(Arc::new(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Conditions {
                on_battery: false,
                lid_closed: true,
            }
        }));
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0);

        assert_eq!(
            module.sweep_rate(),
            None,
            "the lid the source reports, not the default open one"
        );
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A sweep is the most expensive second the lights have, and it lands
    /// on a suspend, a shutdown or a lid coming down - so it answers to
    /// the same limits a running effect does.
    #[test]
    fn a_power_sweep_is_held_to_the_same_limits_as_an_effect() {
        let _acpi = crate::testenv::real();
        let module = module();
        let fps = module.status()["fps"].as_u64().unwrap() as u8;

        assert_eq!(
            module.sweep_rate(),
            Some(fps),
            "plugged in, lid up: the rate that was asked for"
        );

        module.set_conditions(Conditions {
            on_battery: true,
            lid_closed: false,
        });
        assert_eq!(
            module.sweep_rate(),
            Some(DEFAULT_BATTERY_FPS),
            "on battery it is capped like any other animation"
        );

        module
            .call("setBatteryFps", json!({ "fps": 0 }))
            .expect("0 is a setting");
        assert_eq!(
            module.sweep_rate(),
            None,
            "0 on battery means no animation at all"
        );

        module
            .call("setBatteryFps", json!({ "fps": 60 }))
            .expect("60 is a setting");
        assert_eq!(
            module.sweep_rate(),
            Some(fps),
            "and a cap above the rate does not raise it"
        );

        module.set_conditions(Conditions {
            on_battery: false,
            lid_closed: true,
        });
        assert_eq!(
            module.sweep_rate(),
            None,
            "a shut lid shows the sweep to nobody"
        );
    }

    /// The bug: an effect that had stopped - three failed writes, or a
    /// `powerOff` under it - was thrown away by the next nudge of the
    /// brightness slider, because that fell through to the static-colour
    /// path. Whether the restart can succeed depends on the machine; that
    /// the setting survives does not.
    #[test]
    fn the_brightness_slider_does_not_throw_away_a_stopped_effect() {
        // Probes the real machine on load: no redirection may run under it.
        let _acpi = crate::testenv::real();
        let dir = std::env::temp_dir().join(format!("pyren-rgb-slider-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ConfigStore::at(&dir);
        store
            .save(
                "rgb",
                &json!({ "effect": { "kind": "breathing", "colors": ["#ff0000"] }, "brightness": 60 }),
            )
            .expect("a temp dir is writable");

        let module = RgbModule::with_store(store);
        lock_animator(&module.animator).stop();
        assert!(
            !lock_animator(&module.animator).is_running(),
            "set, but not moving"
        );

        let _ = module.call("setBrightness", json!({ "brightness": 40 }));
        let status = module.status();
        assert_eq!(
            status["effect"]["kind"], "breathing",
            "the effect is still the one chosen"
        );
        assert_eq!(status["brightness"], 40, "and the slider moved");

        // And it is still in the file, not only in memory: the next boot
        // must not find a static keyboard either.
        let stored = ConfigStore::at(&dir).load::<RgbConfig>("rgb").value;
        assert!(stored.effect.is_some());
        assert_eq!(stored.brightness, 40);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Nothing is written to the lights until someone asks - the same rule
    /// the fan module follows about the fans.
    #[test]
    fn a_fresh_module_does_not_claim_to_own_the_lights() {
        // Reads the ACPI interface: no redirection may run under it.
        let _acpi = crate::testenv::real();
        let status = module().status();
        assert_eq!(status["owned"], false);
        assert_eq!(
            status["restoreOnStart"], true,
            "lighting comes back by default"
        );
    }
}
