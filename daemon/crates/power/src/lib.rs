//! Power mode module: the Eco / Balanced / Performance / Unlimited switch,
//! plus the background supervisor that can drive it automatically.
//!
//! On an HP laptop the firmware's ACPI platform profile is the real thing
//! this drives (the same switch as Fn+P). Elsewhere it falls back to the
//! OS's power manager (power-profiles-daemon, TLP, auto-cpufreq) and the
//! CPU's energy-performance hint, which makes the module useful - and
//! testable - on ordinary Linux machines too.
//!
//! | method | params | result |
//! |---|---|---|
//! | `power.getState` | none | current mode, backend state, battery, auto-switch config |
//! | `power.setMode` | `{ "mode": "eco"\|"balanced"\|"performance"\|"unlimited" }` | what was applied |
//! | `power.setAutoConfig` | [`AutoConfig`] | the stored config, and whether it reached disk |
//! | `power.setRestoreOnStart` | `{ "enabled": bool }` | as above |
//! | `power.setApplyToOsProfile` | `{ "enabled": bool }` | as `getState` |
//! | `power.setTuning` | `{ "mode"?, "pl1W"?, "pl2W"?, "turbo"? }` | as `getState`; defaults to the current mode, and refuses a mode it does not know, a value of the wrong type or PL1 above PL2 |
//!
//! A **mode is a profile**, and it has three parts that are applied
//! separately because they belong to different owners:
//!
//! | part | mechanism | optional? |
//! |---|---|---|
//! | the laptop's own profile | ACPI `platform_profile` | no |
//! | the OS profile | power-profiles-daemon / TLP / auto-cpufreq | yes - `applyToOsProfile` |
//! | the power envelope | powercap PL1/PL2 + turbo | only if someone set it |
//!
//! The first is the one that matters most and the one this project cannot
//! replicate: changing it changes the EC's own temperature-to-RPM curve,
//! so Eco makes the fans start *later* rather than merely turn slower, and
//! it moves internal power states (PCIe and friends) that no userspace
//! knob reaches.
//!
//! The envelope ships untouched. See [`Tuning::default_for`] for why
//! guessing at it would be worse than leaving it alone, and nothing ever
//! asks for more than stock - raising a limit past what the firmware
//! shipped is overclocking, and is a separate feature with separate
//! consent.
//!
//! Whatever else writes those knobs is watched for rather than fought -
//! see [`watch`]: a firmware profile moved by Fn+P, the desktop or a power
//! manager is followed, and anything else overwritten is reported.
//!
//! Settings live in `power.json` (see `pyren-config`), so the
//! supervisor keeps running with the user's rules after a reboot - which
//! is the whole point of it being a daemon rather than part of the app.

mod auto;
mod backend;
mod limits;
mod supply;
mod supply_events;
mod watch;

use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use pyren_config::{ConfigStore, LoadOutcome};
use pyren_core::{log_info, log_warn};
use pyren_core::{msg, ErrorKind, EventBus, Module, ModuleError, ModuleResult, Msg};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[cfg(test)]
static POWER_ENV_LOCK: Mutex<()> = Mutex::new(());
#[cfg(test)]
type BeforePublish = Arc<dyn Fn(PowerMode) + Send + Sync>;

pub use auto::{AutoConfig, AutoInputs, AutoSwitcher, HeatLatch, Sensors};
pub use backend::{ApplyReport, BackendState};
pub use limits::{Limits, LockSource, ModeTuning, Tuning};
pub use supply::PowerSupplyState;
pub use watch::Override;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PowerMode {
    Eco,
    Balanced,
    Performance,
    Unlimited,
}

impl PowerMode {
    /// Least to most, and the order the performance key steps through.
    ///
    /// The same order the app lists them in - a widget that highlights the
    /// current one has to agree with the key that moves the highlight, so
    /// there is one list and this is it.
    pub const ALL: &'static [Self] = &[
        Self::Eco,
        Self::Balanced,
        Self::Performance,
        Self::Unlimited,
    ];

    /// The next mode round the loop, wrapping back to Eco.
    pub fn next(self) -> Self {
        let at = Self::ALL.iter().position(|m| *m == self).unwrap_or(0);
        Self::ALL[(at + 1) % Self::ALL.len()]
    }

    fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "eco" => Some(Self::Eco),
            "balanced" => Some(Self::Balanced),
            "performance" => Some(Self::Performance),
            "unlimited" => Some(Self::Unlimited),
            _ => None,
        }
    }

    /// The name this mode goes out under, and the same string serde writes
    /// for it.
    ///
    /// The two must not drift: the `power.mode` event carries the serde
    /// form, and the fan module keys its per-profile curves off whatever
    /// arrives there. A daemon that seeded a curve under `Eco` and then
    /// looked it up under `eco` would lose it on the first mode change -
    /// `the_wire_name_is_the_serde_name` is the test that pins this.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Eco => "eco",
            Self::Balanced => "balanced",
            Self::Performance => "performance",
            Self::Unlimited => "unlimited",
        }
    }
}

/// What is persisted to `power.json`. Every default is "leave the machine
/// alone": no restore at boot, no OS profile, no envelope.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PowerConfig {
    pub auto: AutoConfig,
    /// Last mode that took effect, remembered for `restore_mode_on_start`.
    pub mode: Option<PowerMode>,
    /// Re-apply `mode` when the daemon starts. Off by default: silently
    /// changing the machine's power behaviour at boot should be something
    /// the user opted into.
    pub restore_mode_on_start: bool,
    /// Whether changing the performance mode should also change the OS
    /// power profile (power-profiles-daemon, TLP, auto-cpufreq - see
    /// `backend`), or only the laptop's own
    /// firmware profile.
    ///
    /// The two are separate on purpose: the firmware profile is what moves
    /// the EC's fan curve and its internal power states, while the OS
    /// profile is what the desktop's battery menu shows. Wanting the first
    /// without the second is a reasonable thing to want, and the app has
    /// had a switch for it since before the daemon honoured it.
    ///
    /// Off unless the user turns it on: the OS profile belongs to whatever
    /// power manager the user installed, and a fresh install should not
    /// start overriding it.
    pub apply_to_os_profile: bool,
    /// The machine's own power limits, captured before this daemon ever
    /// wrote one.
    ///
    /// Persisted, and never lowered once recorded, because it is the
    /// ceiling everything else is measured against: re-reading it at
    /// startup while Eco was in force would make Eco's reduced limit the
    /// new "stock", and the machine would ratchet down a little on every
    /// boot. It *is* raised if the hardware ever reports more than what is
    /// stored, since a higher value can only have come from the firmware.
    pub stock_limits: Option<Limits>,
    /// Each mode's share of that envelope.
    pub tuning: ModeTuning,
    /// Whether the limits and turbo on the machine are this daemon's -
    /// written for a mode someone tuned - rather than the firmware's.
    ///
    /// A mode whose tuning is untouched writes nothing (see
    /// [`Tuning::is_default`]), with one exception this remembers: leaving
    /// a tuned mode has to put the stock envelope back, or its cap would
    /// outlive it. Persisted, because that cap outlives a daemon restart.
    pub envelope_owned: bool,
}

/// Where a mode change is announced, so that anything watching the daemon
/// hears about it however it happened.
///
/// The mode is the one piece of this module's state that moves *without*
/// the app asking: the performance key cycles it, the supervisor switches
/// it, `pyren-ctl` sets it, and the widget clicks it. Every one of those
/// used to leave an open app showing a mode the machine was no longer in
/// until something else made it re-read.
///
/// It is a bus rather than a call into another module: this announces what
/// happened and does not know or care who is listening, which is the one
/// shape that does not turn into modules calling each other.
///
/// Empty until the daemon binary fills it in - `pyren-check` and the tests
/// build a `PowerModule` with nobody listening, and publishing has to be a
/// no-op there rather than a reason to require a bus.
#[derive(Clone, Default)]
pub struct Announcer(Arc<OnceLock<Arc<EventBus>>>);

impl Announcer {
    fn publish(&self, mode: PowerMode, source: &str, generation: u64) {
        if let Some(bus) = self.0.get() {
            bus.publish(
                "power.mode",
                json!({ "mode": mode, "source": source, "generation": generation }),
            );
        }
    }

    /// Something another program changed that did not move the mode, so
    /// `power.mode` will not carry it to an open app.
    fn overridden(&self, finding: &Override) {
        if let Some(bus) = self.0.get() {
            bus.publish("power.overridden", json!(finding));
        }
    }
}

/// What one press of the performance key did.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Cycled {
    pub from: PowerMode,
    /// The mode the machine ended up in - the same as `asked_for` when the
    /// change took, and unchanged from `from` when nothing did.
    pub to: PowerMode,
    pub asked_for: PowerMode,
    pub report: ApplyReport,
}

impl Cycled {
    pub fn changed(&self) -> bool {
        !self.report.is_empty()
    }
}

/// An auto-switch, and the circumstances that decide whether trying it
/// again could go differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AutoAttempt {
    mode: PowerMode,
    on_battery: Option<bool>,
    /// Whether the firmware profile exists: a driver installed or reloaded
    /// since is a reason to try again.
    firmware_profile: bool,
}

/// Shared between the IPC handlers and the supervisor thread.
#[derive(Debug)]
struct State {
    mode: PowerMode,
    mode_generation: u64,
    config: PowerConfig,
    switcher: AutoSwitcher,
    /// When the user last set a mode by hand; the supervisor stays out of
    /// the way for `manual_override_secs` after that.
    manual_override_at: Option<Instant>,
    last_auto_switch: Option<Msg>,
    /// The last apply left the firmware profile alone because the GPU is
    /// integrated-only. The mode is in force without that half.
    firmware_blocked: bool,
    /// The last auto-switch failure written to the log, so a supervisor
    /// that keeps deciding the same thing logs it once rather than every
    /// tick. Cleared by a switch that takes effect.
    last_auto_failure: Option<String>,
    /// The last auto-switch the machine refused, and what it looked like
    /// then. The same switch is not tried again until one of those
    /// changes: on board 8D2F with the dGPU hidden, every attempt runs a
    /// firmware method that aborts on a missing ACPI symbol, so retrying
    /// each tick only spammed the kernel log and woke the EC for nothing.
    refused_auto: Option<AutoAttempt>,
    /// Set when the last write to disk failed, so the UI can say the
    /// setting will not survive a restart instead of quietly losing it.
    last_save_error: Option<String>,
    /// What the knobs this daemon writes itself were left at, and when -
    /// the reference the watcher holds the machine to.
    expected: watch::Knobs,
    expected_at: Instant,
    /// Knobs another program changed since this daemon last applied a
    /// mode, one entry per knob, latest finding wins.
    overrides: Vec<Override>,
    /// The last mode the machine was found in without this daemon putting
    /// it there.
    last_external: Option<Msg>,
}

impl State {
    /// Takes a finished apply as the new reference. Everything found
    /// overridden until now was overridden relative to the *previous*
    /// mode, so it is forgotten with it.
    fn record_apply(&mut self, report: &ApplyReport) {
        self.expected = report.expected.clone();
        self.expected_at = Instant::now();
        self.overrides.clear();
        self.firmware_blocked = report.refused_without_dgpu;
        // News from before the mode this daemon just applied.
        self.last_external = None;
    }
}

/// Cloning shares one module - the same state, the same supervisor thread
/// and the same config file - so the daemon binary can hold on to a handle
/// after registering it. Constructing a *second* one would start a second
/// supervisor, which is why this is a clone and not a `new`.
#[derive(Clone)]
pub struct PowerModule {
    state: Arc<Mutex<State>>,
    store: ConfigStore,
    limits: limits::LimitPaths,
    announce: Announcer,
    /// Discovered once - see [`Sensors`] - and shared with the supervisor
    /// thread, which is the only reason a status read has a temperature to
    /// show at all.
    sensors: Sensors,
    /// Held by every clone and by nothing else: the watcher stops once the
    /// last one is gone. It writes on its own - the envelope of a mode it
    /// follows - so a module a test has dropped must not keep doing that to
    /// whichever fixture the next test put in place.
    _alive: Arc<()>,
    #[cfg(test)]
    before_publish: Arc<Mutex<Option<BeforePublish>>>,
}

impl PowerModule {
    pub fn new() -> Self {
        Self::with_store(ConfigStore::system())
    }

    /// Builds the module against an explicit config store. Tests use this
    /// to keep out of the real `/etc`.
    pub fn with_store(store: ConfigStore) -> Self {
        let loaded = store.load::<PowerConfig>("power");
        match &loaded.outcome {
            LoadOutcome::Loaded => {
                log_info!(
                    "power config loaded from {}",
                    store.path_for("power").display()
                );
            }
            LoadOutcome::Missing => {}
            LoadOutcome::Recovered { backup, reason } => {
                log_warn!(
                    "power config was unreadable ({reason}); using defaults{}",
                    backup
                        .as_ref()
                        .map(|b| format!(", previous file kept at {}", b.display()))
                        .unwrap_or_default()
                );
            }
            LoadOutcome::TooNew { found } => {
                log_warn!(
                    "power config is version {found}, newer than this \
                     build understands; using defaults and leaving the file alone"
                );
            }
        }
        let mut config = loaded.value;

        // `setAutoConfig` refuses crossed thresholds, but a file from an
        // older build or edited by hand never went through it - and a
        // supervisor running on `loadLow >= loadHigh` flips modes forever.
        if let Some(problem) = config.auto.problem() {
            if config.auto.enabled {
                log_warn!("power auto-switch config is invalid ({problem}); auto-switching is off until it is fixed");
                config.auto.enabled = false;
            }
        }

        // Read the envelope before anything has had a chance to change it.
        let limit_paths = limits::LimitPaths::discover();
        let observed = limits::read(&limit_paths);
        config.stock_limits = Some(sane_stock(config.stock_limits, observed));

        // Start from whatever the machine is already set to rather than
        // assuming Balanced, so the first supervisor tick compares against
        // reality.
        let mut mode = current_mode().unwrap_or(PowerMode::Balanced);
        // Nothing written yet, so only the firmware profile is anyone's to
        // follow: the machine is in it, whoever chose it.
        let mut expected = watch::Knobs {
            platform_profile: backend::read_platform_profile(),
            ..watch::Knobs::default()
        };

        // Whether the last apply left the firmware profile alone because the
        // GPU is integrated-only: shown by the app as a note, with the way out.
        let mut firmware_blocked = false;

        // A hand-over between users is not a boot: the mode on file is the
        // one the person now in front of the machine was running.
        if config.restore_mode_on_start || pyren_core::handover::in_progress() {
            if let Some(saved) = config.mode {
                let saved = boot_mode(saved, &config, PowerSupplyState::read().on_battery);
                let before = backend::read_state();
                let report = apply_profile(&before, saved, &mut config, &limit_paths);
                expected = report.expected.clone();
                firmware_blocked = report.refused_without_dgpu;
                if !report.took_effect() {
                    // `failed` is empty when nothing was refused by a
                    // write but nothing could be applied either: no
                    // mechanism on this machine, the same words as a
                    // refused auto-switch.
                    let why = auto_switch_failure(saved, &report.failed);
                    log_warn!("could not restore the saved power mode - {}", why.text);
                } else {
                    if firmware_blocked {
                        log_info!("restored power mode {saved:?} without the firmware profile (GPU integrated-only)");
                    } else {
                        log_info!("restored power mode {saved:?}");
                    }
                    mode = saved;
                }
            }
        }

        let state = Arc::new(Mutex::new(State {
            mode,
            mode_generation: 0,
            config,
            switcher: AutoSwitcher::default(),
            manual_override_at: None,
            last_auto_switch: None,
            firmware_blocked,
            last_auto_failure: None,
            refused_auto: None,
            last_save_error: None,
            expected,
            expected_at: Instant::now(),
            overrides: Vec::new(),
            last_external: None,
        }));

        let announce = Announcer::default();
        let sensors = Sensors::discover();
        spawn_supervisor(
            Arc::clone(&state),
            store.clone(),
            limit_paths.clone(),
            announce.clone(),
            sensors.clone(),
        );
        let alive = Arc::new(());
        spawn_watcher(
            Arc::clone(&state),
            store.clone(),
            limit_paths.clone(),
            announce.clone(),
            Arc::downgrade(&alive),
        );
        Self {
            state,
            store,
            limits: limit_paths,
            announce,
            sensors,
            _alive: alive,
            #[cfg(test)]
            before_publish: Arc::new(Mutex::new(None)),
        }
    }

    /// One look at the machine, as the watcher thread takes every
    /// [`watch::INTERVAL`]: follows a firmware profile something else
    /// moved, and records whatever else was overwritten. Returns the mode
    /// it followed the machine into, if it did.
    ///
    /// Public so a test can take the look itself instead of sleeping until
    /// the thread does.
    pub fn check_external(&self) -> Option<PowerMode> {
        watch_once(&self.state, &self.store, &self.limits, &self.announce)
    }

    /// Hands the module the bus to announce mode changes on. Called once,
    /// by the daemon binary, after the registry exists.
    pub fn publish_to(&self, events: Arc<EventBus>) {
        let _ = self.announce.0.set(events);
    }

    /// Path of the file this module reads and writes, for diagnostics.
    pub fn config_path(&self) -> std::path::PathBuf {
        self.store.path_for("power")
    }

    /// The mode the machine is in.
    pub fn mode(&self) -> PowerMode {
        lock(&self.state).mode
    }

    /// Mode and commit generation from one snapshot, for subscribers that
    /// must not regress if an older publication arrives late.
    pub fn mode_snapshot(&self) -> (PowerMode, u64) {
        let state = lock(&self.state);
        (state.mode, state.mode_generation)
    }

    /// Steps to the next mode, as the laptop's performance key does.
    ///
    /// Counts as a manual change - the supervisor stays out of the way
    /// afterwards, exactly as it does when someone clicks a mode in the
    /// app. A key press *is* the user choosing.
    ///
    /// The report is returned rather than logged because the caller has to
    /// say what happened: on a machine with no mechanism at all nothing is
    /// applied, the mode does not move, and a widget that had already
    /// slid its highlight across would be lying.
    pub fn cycle(&self) -> Cycled {
        let from = self.mode();
        let to = from.next();
        let report = self.choose(to, "hotkey");
        Cycled {
            from,
            to: self.mode(),
            asked_for: to,
            report,
        }
    }

    /// A mode the user picked - in the app, from `pyren-ctl` or with the
    /// performance key. Beyond pausing the supervisor, it becomes what the
    /// supervisor works around once the pause is over (see
    /// [`AutoSwitcher::adopt`]).
    ///
    /// Separate from `set_mode(.., true, ..)` because the other manual
    /// callers only *re-apply* the mode in force - a tuning edit, the OS
    /// profile switch - and must not turn a mode the supervisor chose into
    /// one the user did.
    fn choose(&self, mode: PowerMode, source: &str) -> ApplyReport {
        let report = self.set_mode(mode, true, source);
        if report.took_effect() {
            lock(&self.state).switcher.adopt(mode);
        }
        report
    }

    /// `source` says who asked, and travels with the announcement: a UI
    /// that made the change itself can tell it apart from one made behind
    /// its back, which is the difference between a redundant re-read and a
    /// necessary one.
    fn set_mode(&self, mode: PowerMode, manual: bool, source: &str) -> ApplyReport {
        // Read before the lock: it starts processes, and even bounded by
        // their timeouts that is not something to hold everyone up for.
        let before = backend::read_state();
        // Applied and recorded under one lock, so the watcher can never see
        // the machine already in the new mode while the daemon still
        // expects the old one - which it would take for someone else's
        // change, and follow.
        let mut state = lock(&self.state);
        let report = apply_profile(&before, mode, &mut state.config, &self.limits);
        state.record_apply(&report);
        // Only record the mode if something actually took effect; otherwise
        // the UI would show a mode the machine isn't in.
        let took_effect = report.took_effect();
        if took_effect {
            state.mode = mode;
            state.mode_generation = state
                .mode_generation
                .checked_add(1)
                .expect("power generation exhausted");
            state.config.mode = Some(mode);
        }
        let generation = state.mode_generation;
        if manual {
            state.manual_override_at = Some(Instant::now());
            state.switcher.reset();
            // Whatever the machine refused before, the user has just
            // asked for something; the supervisor may try again.
            state.refused_auto = None;
        }
        persist(&self.store, &mut state);
        drop(state);

        // Announced only when the machine actually moved, and after the
        // state is recorded: a listener's first reaction is to ask for the
        // state, and it must not race with this.
        if took_effect {
            #[cfg(test)]
            let before_publish = self.before_publish.lock().unwrap().clone();
            #[cfg(test)]
            if let Some(hook) = before_publish {
                hook(mode);
            }
            self.announce.publish(mode, source, generation);
        }
        report
    }

    fn state_json(&self) -> Value {
        // Everything that reads the machine happens before the lock: the
        // backend read starts processes, and a status poll must never make
        // a mode change wait on it.
        let backend = backend::read_state();
        let supply = PowerSupplyState::read();
        let current_limits = limits::read(&self.limits);
        let turbo = limits::read_turbo(&self.limits);
        let locked = limits::locked(&self.limits);
        let state = lock(&self.state);
        let override_remaining = state
            .manual_override_at
            .map(|at| {
                Duration::from_secs(state.config.auto.manual_override_secs)
                    .saturating_sub(at.elapsed())
                    .as_secs()
            })
            .filter(|remaining| *remaining > 0);

        json!({
            "mode": state.mode,
            "generation": state.mode_generation,
            "backend": backend,
            "limits": {
                "available": self.limits.has_limits(),
                "turboAvailable": self.limits.has_turbo(),
                "stock": state.config.stock_limits,
                "current": current_limits,
                // `"msr"` or `"sysfs"` when the firmware locked PL1/PL2 -
                // the limits cannot change until reboot, whatever is tuned.
                "locked": locked,
                "turbo": turbo,
                "tuning": state.config.tuning,
            },
            "supply": supply,
            "auto": state.config.auto,
            "restoreModeOnStart": state.config.restore_mode_on_start,
            "applyToOsProfile": state.config.apply_to_os_profile,
            "autoOverrideSecondsLeft": override_remaining,
            // The mode the user picked by hand that the supervisor is
            // working around instead of the configured preference, until
            // the power source next changes. `null` when it is following
            // the preference.
            "autoManualBaseline": state.switcher.manual_baseline(
                &state.config.auto,
                state.switcher.on_battery().or(supply.on_battery).unwrap_or(false),
            ),
            // What the supervisor's thermal rule can see and what it
            // currently thinks. `hot` is latched, so it is not a
            // comparison a client could redo from `tempC` - which is the
            // reason it is reported rather than left to be inferred.
            "thermal": {
                "available": self.sensors.any(),
                "tempC": self.sensors.hottest_c_now(),
                "hot": state.switcher.is_hot(),
            },
            "lastAutoSwitch": state.last_auto_switch,
            "firmwareBlockedByGpu": state.firmware_blocked,
            // What another program changed since this daemon last applied
            // a mode - see `watch`. Not rewritten, only reported.
            "overrides": state.overrides,
            "lastExternal": state.last_external,
            "configPath": self.store.path_for("power"),
            "configSaveError": state.last_save_error,
        })
    }
}

impl PowerModule {
    /// Writes the mode the machine is in into the config, if the file says
    /// another.
    ///
    /// With `restoreModeOnStart` off neither a start nor the auto-switcher
    /// records the mode, so the file can name one the machine left long
    /// ago. A hand-over between users (see `pyren_core::handover`) applies
    /// the mode on file as "what this person was running" - so the daemon
    /// calls this before it leaves, and before a user's settings are put
    /// aside.
    pub fn remember_mode(&self) {
        let mut state = lock(&self.state);
        if state.config.mode != Some(state.mode) {
            state.config.mode = Some(state.mode);
            persist(&self.store, &mut state);
        }
    }

    /// What the daemon undoes on its way out.
    ///
    /// auto-cpufreq keeps a `--force` override in its own state, so a mode
    /// pyren put there would outlive pyren and quietly keep the machine in
    /// it. The firmware profile and the limits are left alone: they are
    /// where the user put the machine, and the firmware resets the limits
    /// at the next boot anyway.
    pub fn on_exit(&self) {
        if !lock(&self.state).config.apply_to_os_profile {
            return;
        }
        match backend::release_auto_cpufreq() {
            Some(Ok(())) => log_info!("power: handed auto-cpufreq back its own control"),
            Some(Err(e)) => log_warn!("power: could not reset auto-cpufreq's override: {e}"),
            None => {}
        }
    }
}

impl Default for PowerModule {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether the machine offers any way at all to change its power behaviour.
///
/// A free function rather than a method because callers that only want the
/// answer - the compatibility verdict, `pyren-check` - must not have to
/// build a `PowerModule` to get it: constructing one loads config and
/// starts the supervisor, which is a thread that can change the machine's
/// power mode on its own. A question should not have side effects.
pub fn power_mode_available() -> bool {
    !backend::read_state().available.is_empty()
}

/// What power surface this machine offers, for a compatibility report.
///
/// A narrow accessor rather than making `backend` and `limits` public:
/// `pyren-check` needs to *describe* what is here, not drive it, and a
/// reporting tool with write access to the internals is a tool that will
/// eventually write.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PowerSurface {
    /// Mechanisms that answered, e.g. `platform_profile`.
    pub mechanisms: Vec<String>,
    pub platform_profile: Option<String>,
    pub platform_profile_choices: Vec<String>,
    /// The firmware's package limits, empty when there is no RAPL zone.
    pub limits: Limits,
    pub has_turbo: bool,
}

pub fn surface() -> PowerSurface {
    let state = backend::read_state();
    let paths = limits::LimitPaths::discover();
    PowerSurface {
        mechanisms: state.available.iter().map(|m| m.to_string()).collect(),
        platform_profile: state.platform_profile,
        platform_profile_choices: state.platform_profile_choices,
        limits: limits::read(&paths),
        has_turbo: paths.has_turbo(),
    }
}

impl Module for PowerModule {
    fn id(&self) -> &'static str {
        "power"
    }

    /// On hardware with no mechanism at all the UI should show the modes as
    /// unavailable rather than pretending they work.
    fn is_supported(&self) -> bool {
        power_mode_available()
    }

    fn call(&self, method: &str, params: Value) -> ModuleResult {
        match method {
            "getState" => Ok(self.state_json()),

            "setMode" => {
                let mode = params
                    .get("mode")
                    .and_then(Value::as_str)
                    .and_then(PowerMode::parse)
                    .ok_or_else(|| {
                        ModuleError::localised(
                            ErrorKind::InvalidParams,
                            msg!(
                                "power.err.badMode",
                                "params.mode must be one of eco, balanced, performance, unlimited"
                            ),
                        )
                    })?;

                let report = self.choose(mode, "request");
                if !report.took_effect() {
                    // Every mechanism needs root; an unprivileged daemon
                    // failing here is the expected case in development, so
                    // say which one and why rather than a bare "failed".
                    return Err(ModuleError::localised(
                        ErrorKind::PermissionDenied,
                        msg!(
                            "power.err.applyFailed",
                            { "detail" => report.failed.join("; ") },
                            "no power mechanism could be applied: {detail}"
                        ),
                    ));
                }
                serde_json::to_value(report).map_err(|e| ModuleError::Internal(e.to_string()))
            }

            "setAutoConfig" => {
                let auto: AutoConfig = serde_json::from_value(params)
                    .map_err(|e| ModuleError::InvalidParams(format!("invalid auto config: {e}")))?;
                if let Some(problem) = auto.problem() {
                    return Err(ModuleError::localised(ErrorKind::InvalidParams, problem));
                }
                let mut state = lock(&self.state);
                if auto.enabled && !state.config.auto.enabled {
                    // Switched back on: start from nothing, as at startup.
                    // The supervisor was not sampling while it was off, so
                    // its idea of the power source is however old the
                    // switch-off is - a cable moved in the meantime would
                    // read as one moved just now and switch the mode on the
                    // first tick. Same for a hand-picked baseline, which
                    // belonged to a power source it can no longer vouch
                    // for, and a heat latch nobody has fed since.
                    state.switcher = AutoSwitcher::default();
                } else {
                    state.switcher.reset();
                }
                state.config.auto = auto;
                state.refused_auto = None;
                persist(&self.store, &mut state);
                Ok(saved_response(&state))
            }

            "setTuning" => {
                let mode = match params.get("mode") {
                    None | Some(Value::Null) => lock(&self.state).mode,
                    // A mode that is named and not understood is refused
                    // rather than read as "the current one": tuning the
                    // wrong mode is a change nobody can see happen.
                    Some(value) => value.as_str().and_then(PowerMode::parse).ok_or_else(|| {
                        ModuleError::localised(
                            ErrorKind::InvalidParams,
                            msg!(
                                "power.err.badMode",
                                "params.mode must be one of eco, balanced, performance, unlimited"
                            ),
                        )
                    })?,
                };
                let watts = |key: &str| match params.get(key) {
                    None | Some(Value::Null) => Ok(None),
                    Some(value) => value.as_f64().map(Some).ok_or_else(|| {
                        ModuleError::localised(
                            ErrorKind::InvalidParams,
                            msg!(
                                "power.err.wattsNumber",
                                { "key" => key },
                                "params.{key} must be a number of watts"
                            ),
                        )
                    }),
                };
                let pl1_watts = watts("pl1W")?;
                let pl2_watts = watts("pl2W")?;
                // A limit the firmware locked would be stored, applied,
                // accepted by the kernel and then not happen. Said now, not
                // discovered as a read-back failure on every mode change.
                if pl1_watts.is_some() || pl2_watts.is_some() {
                    if let Some(source) = limits::locked(&self.limits) {
                        return Err(ModuleError::localised(
                            ErrorKind::NotCapable,
                            msg!(
                                "power.err.limitsLocked",
                                { "source" => match source {
                                    LockSource::Msr => "msr",
                                    LockSource::Sysfs => "sysfs",
                                } },
                                "the firmware has locked this machine's power limits ({source}); they cannot be changed until it reboots"
                            ),
                        ));
                    }
                }
                let turbo = match params.get("turbo") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(value.as_bool().ok_or_else(|| {
                        ModuleError::localised(
                            ErrorKind::InvalidParams,
                            msg!("power.err.turboBool", "params.turbo must be a boolean"),
                        )
                    })?),
                };

                let mut state = lock(&self.state);
                let previous = state.config.tuning.get(mode);
                let mut tuning = previous;
                let stock = state.config.stock_limits.unwrap_or_default();

                // Watts on the wire, because that is what the user is
                // shown; percentages on disk, because that is what
                // survives being restored onto different hardware.
                if let Some(watts) = pl1_watts {
                    tuning.pl1_percent = percent_of(watts, stock.pl1_uw)?;
                }
                if let Some(watts) = pl2_watts {
                    tuning.pl2_percent = percent_of(watts, stock.pl2_uw)?;
                }
                if let Some(turbo) = turbo {
                    tuning.turbo = turbo;
                }
                let asked = tuning.target(stock);
                if let (Some(pl1), Some(pl2)) = (asked.pl1_uw, asked.pl2_uw) {
                    if pl1 > pl2 {
                        return Err(ModuleError::localised(
                            ErrorKind::InvalidParams,
                            msg!(
                                "power.err.limitsCrossed",
                                {
                                    "pl1" => (pl1 / 1_000_000).to_string(),
                                    "pl2" => (pl2 / 1_000_000).to_string()
                                },
                                "the sustained limit ({pl1} W) cannot be above the boost limit ({pl2} W)"
                            ),
                        ));
                    }
                }
                if tuning == previous {
                    drop(state);
                    return Ok(self.state_json());
                }
                state.config.tuning.set(mode, tuning);
                let applies_now = state.mode == mode;
                persist(&self.store, &mut state);
                drop(state);

                // Tuning the mode the machine is in should be audible
                // straight away, not after the next mode switch. Not a
                // manual choice of mode, though: editing a number must not
                // pause the supervisor as if the user had picked one.
                if applies_now {
                    self.set_mode(mode, false, "tuning");
                }
                Ok(self.state_json())
            }

            "setApplyToOsProfile" => {
                let enabled = params
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| {
                        ModuleError::localised(
                            ErrorKind::InvalidParams,
                            msg!("power.err.enabledBool", "params.enabled must be a boolean"),
                        )
                    })?;
                let (mode, was) = {
                    let mut state = lock(&self.state);
                    let was = state.config.apply_to_os_profile;
                    state.config.apply_to_os_profile = enabled;
                    persist(&self.store, &mut state);
                    (state.mode, was)
                };
                // Switched off: the OS profile is the power manager's again,
                // and auto-cpufreq's override is the one piece of pyren's
                // choice that would otherwise stay in its state.
                if was && !enabled {
                    if let Some(Err(e)) = backend::release_auto_cpufreq() {
                        log_warn!("power: could not reset auto-cpufreq's override: {e}");
                    }
                }
                // Re-apply so the answer takes effect now rather than at
                // the next mode change - turning it on and seeing nothing
                // happen would look broken.
                self.set_mode(mode, true, "osProfile");
                Ok(self.state_json())
            }

            "setRestoreOnStart" => {
                let enabled = params
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| {
                        ModuleError::localised(
                            ErrorKind::InvalidParams,
                            msg!("power.err.enabledBool", "params.enabled must be a boolean"),
                        )
                    })?;
                let mut state = lock(&self.state);
                state.config.restore_mode_on_start = enabled;
                // Remember the current mode straight away, so enabling this
                // and rebooting restores what the user can see right now.
                if enabled {
                    state.config.mode = Some(state.mode);
                }
                persist(&self.store, &mut state);
                Ok(saved_response(&state))
            }

            other => Err(ModuleError::UnknownMethod(other.to_string())),
        }
    }
}

/// The supervisor loop.
///
/// Runs on its own thread rather than being driven by IPC calls, because it
/// has to keep working when nothing is connected - the whole point is that
/// it manages the machine while the app is closed.
fn spawn_supervisor(
    state: Arc<Mutex<State>>,
    store: ConfigStore,
    paths: limits::LimitPaths,
    announce: Announcer,
    sensors: Sensors,
) {
    std::thread::spawn(move || {
        // Listening for the supply changing is what lets a pass skip the
        // ACPI reads of the adapter and battery; see `supply_events`.
        let events = supply_events::SupplyEvents::open();
        let mut supply = supply::SupplyCache::new(events.is_some());
        loop {
            // One pass at a time behind `catch_unwind`: a panic in a sensor
            // read or a parse must cost one tick, not auto-switching for the
            // rest of the daemon's life. The lock recovers from poisoning, so
            // the state a panicking pass held is still usable.
            let pass = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                supervise_once(&state, &store, &paths, &announce, &sensors, &mut supply)
            }));
            let interval = pass.unwrap_or_else(|_| {
                log_warn!("power supervisor pass panicked; carrying on at the next tick");
                Duration::from_secs(lock(&state).config.auto.interval_secs.max(1))
            });
            match &events {
                Some(events) => {
                    if events.wait(interval) {
                        supply.invalidate();
                    }
                }
                None => std::thread::sleep(interval),
            }
        }
    });
}

/// One supervisor pass; returns how long to wait before the next.
fn supervise_once(
    state: &Arc<Mutex<State>>,
    store: &ConfigStore,
    paths: &limits::LimitPaths,
    announce: &Announcer,
    sensors: &Sensors,
    supply_cache: &mut supply::SupplyCache,
) -> Duration {
    let (interval, decision, on_battery) = {
        let mut guard = lock(state);
        let interval = Duration::from_secs(guard.config.auto.interval_secs.max(1));

        if !guard.config.auto.enabled {
            (interval, None, None)
        } else {
            let supply = supply_cache.read();
            let inputs = AutoInputs::sample(supply.on_battery, supply.battery_percent, sensors);
            let current = guard.mode;
            let config = guard.config.auto.clone();
            let decision = guard.switcher.observe(inputs, &config, current);

            // A manual choice suspends *refinement*, but not the answer
            // to the power source changing: plugging the machine in is
            // the user speaking too, and more recently.
            let decision = match decision {
                Some(d) if d.from_transition || d.from_heat => Some(d),
                // While hot, don't reset: that would wipe the in-progress
                // heat-confirmation count every tick and the step-down
                // decision could never accumulate enough samples to fire.
                other if manual_override_active(&guard) && !guard.switcher.is_hot() => {
                    guard.switcher.reset();
                    let _ = other;
                    None
                }
                other => other,
            };
            (interval, decision, supply.on_battery)
        }
    };

    if let Some(decision) = decision {
        let mode = decision.mode;
        // The whole profile, not just its OS half: a mode has to mean
        // the same thing whether the user picked it or the supervisor
        // did, or "Eco" would quietly be two different settings.
        //
        // Whether to try at all is settled first, from one sysfs read.
        // `read_state` starts processes (the OS power managers are asked
        // what they are doing), and a refused switch is decided again on
        // every pass the conditions hold: paying for that to find out it
        // is not worth trying made this the supervisor's biggest cost.
        let attempt = AutoAttempt {
            mode,
            on_battery,
            firmware_profile: backend::read_platform_profile().is_some(),
        };
        if !worth_trying(lock(state).refused_auto, attempt) {
            return interval;
        }
        let before = backend::read_state();
        let mut guard = lock(state);
        if !worth_trying(guard.refused_auto, attempt) {
            return interval;
        }
        let report = apply_profile(&before, mode, &mut guard.config, paths);
        guard.record_apply(&report);
        if report.took_effect() {
            guard.mode = mode;
            guard.mode_generation = guard
                .mode_generation
                .checked_add(1)
                .expect("power generation exhausted");
            let generation = guard.mode_generation;
            log_info!("power auto-switch -> {mode:?} ({})", decision.reason);
            guard.last_auto_switch = Some(decision.reason);
            guard.last_auto_failure = None;
            guard.refused_auto = None;
            // Only worth a disk write when the mode is meant to survive
            // a reboot; otherwise the supervisor would rewrite the file
            // every time conditions change.
            if guard.config.restore_mode_on_start {
                guard.config.mode = Some(mode);
                persist(store, &mut guard);
            }
            // The one mode change nobody asked for. An open app has no
            // other way to learn about it, and this is the case where
            // it is most likely to be sitting there showing the wrong
            // one - the supervisor switches while the user watches.
            drop(guard);
            announce.publish(mode, "auto", generation);
        } else {
            guard.refused_auto = Some(attempt);
            let failure = auto_switch_failure(mode, &report.failed);
            let text = failure.text.clone();
            guard.last_auto_switch = Some(failure);
            // The supervisor decides the same thing every tick while the
            // conditions hold, so the same failure would be logged every
            // tick for as long as they do.
            if guard.last_auto_failure.as_deref() != Some(text.as_str()) {
                log_warn!("power auto-switch: {text}");
                guard.last_auto_failure = Some(text);
            }
        }
    }

    interval
}

/// Whether the supervisor should try `attempt`, given the last switch the
/// machine refused. Not the same switch under the same circumstances: a
/// firmware that refused Eco on battery with no driver change will refuse
/// it again, and every try runs the failing firmware method once more.
/// A different mode, a different power source or a firmware profile that
/// has appeared or gone since are all worth one more try.
fn worth_trying(refused: Option<AutoAttempt>, attempt: AutoAttempt) -> bool {
    refused != Some(attempt)
}

/// Why an auto-switch to `mode` did not take effect.
///
/// An apply that neither applied nor failed anything had nothing to apply
/// with: no firmware profile, and the OS profile left alone by the user's
/// choice. That is not a failure of any write, and it used to be reported
/// as one with an empty reason ("power auto-switch to Eco failed: ").
fn auto_switch_failure(mode: PowerMode, failed: &[String]) -> Msg {
    if failed.is_empty() {
        msg!(
            "power.autoSwitch.unavailable",
            { "mode" => format!("{mode:?}") },
            "{mode}: nothing on this machine switches power modes (no firmware profile, \
             and changing the OS profile is off)"
        )
    } else {
        msg!(
            "power.autoSwitch.failed",
            { "mode" => format!("{mode:?}"), "failed" => failed.join("; ") },
            "{mode} failed: {failed}"
        )
    }
}

/// The watcher loop: [`watch_once`] every [`watch::INTERVAL`], for as long
/// as any handle on the module exists.
///
/// A thread of the daemon rather than of the app for the same reason the
/// supervisor is: the other writers do not wait for a window to be open,
/// and the fan curve has to follow Fn+P with nobody looking.
fn spawn_watcher(
    state: Arc<Mutex<State>>,
    store: ConfigStore,
    paths: limits::LimitPaths,
    announce: Announcer,
    alive: Weak<()>,
) {
    std::thread::spawn(move || loop {
        std::thread::sleep(watch::INTERVAL);
        // Held for the look, so a module dropped mid-way finishes it first.
        let Some(_alive) = alive.upgrade() else {
            return;
        };
        watch_once(&state, &store, &paths, &announce);
    });
}

fn watch_once(
    state: &Arc<Mutex<State>>,
    store: &ConfigStore,
    paths: &limits::LimitPaths,
    announce: &Announcer,
) -> Option<PowerMode> {
    let mut guard = lock(state);
    let now = watch::Knobs::read(paths, &guard.expected);
    let found = watch::examine(
        guard.mode,
        &guard.expected,
        &now,
        guard.expected_at.elapsed(),
    );

    if let Some(profile) = found.same_mode_profile {
        guard.expected.platform_profile = Some(profile);
    }

    // Announced once the lock is released: a listener's first move is to
    // ask for the state, and it must not have to wait on this.
    let mut news = Vec::new();
    for finding in found.overrides {
        let known = guard.overrides.iter().position(|o| o.knob == finding.knob);
        if known.is_some_and(|at| guard.overrides[at] == finding) {
            continue;
        }
        log_warn!(
            "power: {} was changed by another program ({} -> {}{})",
            finding.knob,
            finding.expected,
            finding.found,
            if finding.reverted {
                ", straight after pyren set it"
            } else {
                ""
            }
        );
        news.push(finding.clone());
        match known {
            Some(at) => guard.overrides[at] = finding,
            None => guard.overrides.push(finding),
        }
    }

    let Some((mode, profile)) = found.adopt else {
        drop(guard);
        news.iter().for_each(|finding| announce.overridden(finding));
        return None;
    };
    let from = guard.mode;
    // The envelope belongs to the mode, whoever picked it; the OS profile
    // is left alone - see `watch` for why pushing it back is a loop.
    let envelope = apply_envelope(mode, &mut guard.config, paths);
    guard.mode = mode;
    guard.mode_generation = guard
        .mode_generation
        .checked_add(1)
        .expect("power generation exhausted");
    let generation = guard.mode_generation;
    guard.config.mode = Some(mode);
    guard.expected = watch::Knobs {
        platform_profile: Some(profile.clone()),
        ..envelope.expected
    };
    guard.expected_at = Instant::now();
    // Someone other than the supervisor picked this, which is what a
    // manual choice is: the supervisor stands back, then works around it.
    guard.manual_override_at = Some(Instant::now());
    guard.switcher.reset();
    guard.switcher.adopt(mode);
    guard.last_external = Some(msg!(
        "power.external.followed",
        { "profile" => profile.clone(), "mode" => mode.as_str() },
        "another program set the firmware profile to {profile}; pyren followed it into {mode}"
    ));
    persist(store, &mut guard);
    drop(guard);

    log_info!(
        "power: firmware profile changed to {profile} elsewhere, following {from:?} -> {mode:?}"
    );
    news.iter().for_each(|finding| announce.overridden(finding));
    announce.publish(mode, "external", generation);
    Some(mode)
}

fn manual_override_active(state: &State) -> bool {
    let Some(at) = state.manual_override_at else {
        return false;
    };
    at.elapsed() < Duration::from_secs(state.config.auto.manual_override_secs)
}

/// Writes the current config, recording rather than propagating a failure:
/// a setting that could not be saved has still been applied, and the user
/// needs to be told it won't survive a restart - not to have the call fail.
/// Applies a whole profile: the OS-level preference, then the power
/// envelope the fans actually feel.
///
/// Both halves are best-effort and both are reported, because on any given
/// machine either can be missing - board 8D2F has no firmware platform
/// profile at all, and its profiles are entirely the envelope half.
///
/// Deliberately does **not** touch the fans. A lower power limit makes the
/// fans spin less because there is less heat, which is the honest way to
/// get there; reaching across into the fan module to also command a fan
/// mode would put two owners on one piece of hardware.
fn apply_profile(
    before: &BackendState,
    mode: PowerMode,
    config: &mut PowerConfig,
    paths: &limits::LimitPaths,
) -> ApplyReport {
    let mut report = backend::apply(before, mode, config.apply_to_os_profile);
    // The firmware refused the mode and the OS half was put back: capping
    // the CPU for a mode the machine is not in would be a third state.
    if report.rolled_back {
        return report;
    }
    let envelope = apply_envelope(mode, config, paths);
    report.applied.extend(envelope.applied);
    report.failed.extend(envelope.failed);
    report.expected.turbo = envelope.expected.turbo;
    report.expected.limits = envelope.expected.limits;
    report
}

/// The half of a profile that is this daemon's alone - the package limits
/// and turbo - and the one a mode followed from outside still gets.
///
/// What it leaves in `expected` is what the machine reads afterwards, for
/// each knob it was meant to set and did not fail to: a value the kernel
/// clamped is the value to watch, and one this daemon could not write is
/// not its to watch at all.
///
/// A mode nobody tuned writes nothing at all, unless the envelope on the
/// machine is still one this daemon wrote for a tuned mode - then the stock
/// envelope is put back once, and the knobs are the firmware's again (see
/// `PowerConfig::envelope_owned`).
fn apply_envelope(
    mode: PowerMode,
    config: &mut PowerConfig,
    paths: &limits::LimitPaths,
) -> ApplyReport {
    let mut report = ApplyReport {
        applied: Vec::new(),
        failed: Vec::new(),
        expected: watch::Knobs::default(),
        rolled_back: false,
        refused_without_dgpu: false,
    };

    let tuning = config.tuning.get(mode);
    if tuning.is_default() && !config.envelope_owned {
        return report;
    }

    let stock = config.stock_limits.unwrap_or_default();
    let target = tuning.target(stock).clamp_to_stock(stock);

    if !target.is_empty() {
        let (applied, failed) = limits::apply(paths, target);
        let now = limits::read(paths);
        let refused = |label: &str| failed.iter().any(|f: &String| f.starts_with(label));
        let keep = |wanted: Option<u64>, now: Option<u64>, label| {
            wanted.and(now).filter(|_| !refused(label))
        };
        report.expected.limits = Limits {
            pl1_uw: keep(target.pl1_uw, now.pl1_uw, "PL1"),
            pl2_uw: keep(target.pl2_uw, now.pl2_uw, "PL2"),
            pl4_uw: keep(target.pl4_uw, now.pl4_uw, "PL4"),
        };
        report.applied.extend(applied);
        report.failed.extend(failed);
    }

    match limits::apply_turbo(paths, tuning.turbo) {
        Some(Ok(message)) => {
            report.expected.turbo = limits::read_turbo(paths);
            report.applied.push(message);
        }
        Some(Err(e)) => report.failed.push(e),
        // Already where it was asked to be - which is still this daemon's
        // setting to watch.
        None => report.expected.turbo = limits::read_turbo(paths),
    }

    // Owned while a tuned mode is in force; handed back once the stock
    // envelope is really back, and kept otherwise so the next mode change
    // tries again rather than leaving a cap nobody will ever lift.
    config.envelope_owned = !tuning.is_default() || !report.failed.is_empty();
    report
}

/// The stock envelope to trust: [`highest`] of what is on file and what the
/// machine reads, after throwing out what cannot be a real ceiling.
///
/// - Values no laptop has (see [`Limits::without_absurd`]) are dropped from
///   both, so a hand-edited `pl1Uw: 200000000000` is not a licence.
/// - A stored PL4 above the one read now is not believed: nothing here
///   ever lowers PL4, so the firmware's own value is the reading.
/// - PL1 and PL2 are held under PL4, and PL1 under PL2
///   ([`Limits::ordered`]): a sustained limit above the instantaneous one
///   is a corrupt file or another tool's leftovers, not what shipped.
///
/// `constraint_*_max_power_uw` is deliberately not a ceiling here either;
/// see [`Limits::clamp_to_stock`] for the machine where it reads a third of
/// the real limit.
fn sane_stock(stored: Option<Limits>, observed: Limits) -> Limits {
    let observed = observed.without_absurd();
    let mut stored = stored.unwrap_or_default().without_absurd();
    if let (Some(on_file), Some(now)) = (stored.pl4_uw, observed.pl4_uw) {
        stored.pl4_uw = Some(on_file.min(now));
    }
    highest(Some(stored), observed).ordered()
}

/// The mode a restore at boot actually applies.
///
/// A machine that booted on battery does not get Performance or Unlimited
/// back just because that was the last mode on mains: with nobody at the
/// keyboard yet, the battery preference is the honest guess, and the
/// supervisor or the user can raise it within seconds.
fn boot_mode(saved: PowerMode, config: &PowerConfig, on_battery: Option<bool>) -> PowerMode {
    match (saved, on_battery) {
        (PowerMode::Performance | PowerMode::Unlimited, Some(true)) => {
            let battery = config.auto.preferred(true);
            log_info!("power: booted on battery, restoring {battery:?} instead of {saved:?}");
            battery
        }
        _ => saved,
    }
}

/// Keeps the larger of each recorded limit.
///
/// See `PowerConfig::stock_limits`: a value higher than the one on file can
/// only have come from the firmware, so it replaces ours; a lower one is
/// most likely our own cap still in force from the last session, and must
/// not be mistaken for the machine's ceiling.
fn highest(stored: Option<Limits>, observed: Limits) -> Limits {
    let stored = stored.unwrap_or_default();
    fn pick(a: Option<u64>, b: Option<u64>) -> Option<u64> {
        match (a, b) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (some, None) | (None, some) => some,
        }
    }
    Limits {
        pl1_uw: pick(stored.pl1_uw, observed.pl1_uw),
        pl2_uw: pick(stored.pl2_uw, observed.pl2_uw),
        pl4_uw: pick(stored.pl4_uw, observed.pl4_uw),
    }
}

fn persist(store: &ConfigStore, state: &mut State) {
    match store.save("power", &state.config) {
        Ok(()) => state.last_save_error = None,
        Err(e) => {
            log_warn!("could not save power config: {e}");
            state.last_save_error = Some(e.to_string());
        }
    }
}

fn saved_response(state: &State) -> Value {
    json!({
        "auto": state.config.auto,
        "restoreModeOnStart": state.config.restore_mode_on_start,
        "saved": state.last_save_error.is_none(),
        "saveError": state.last_save_error,
    })
}

/// Best guess at the mode the machine is already in, from whichever
/// mechanism is present.
fn current_mode() -> Option<PowerMode> {
    let state = backend::read_state();
    let name = state
        .platform_profile
        .or(state.power_profiles_daemon)
        .or(state.tlp)?;
    mode_for_profile(&name)
}

/// The mode a firmware or OS profile name belongs to.
pub(crate) fn mode_for_profile(name: &str) -> Option<PowerMode> {
    match name {
        "low-power" | "quiet" | "cool" | "power-saver" => Some(PowerMode::Eco),
        "balanced" => Some(PowerMode::Balanced),
        "balanced-performance" | "performance" => Some(PowerMode::Performance),
        _ => None,
    }
}

/// A panicking supervisor must not take the whole daemon down with it.
/// Watts, as a percentage of a stock limit in microwatts.
///
/// Refused rather than guessed when the machine's stock is unknown: a
/// percentage of nothing would be applied as a limit of nothing.
fn percent_of(watts: f64, stock_uw: Option<u64>) -> Result<u8, ModuleError> {
    let stock_uw = stock_uw.ok_or_else(|| {
        ModuleError::localised(
            ErrorKind::NotCapable,
            msg!(
                "power.err.noPackageLimit",
                "this machine exposes no package power limit, so there is nothing to tune"
            ),
        )
    })?;
    if !watts.is_finite() || watts <= 0.0 {
        return Err(ModuleError::localised(
            ErrorKind::InvalidParams,
            msg!(
                "power.err.wattsPositive",
                "power limits must be a positive number of watts"
            ),
        ));
    }
    let percent = (watts * 1_000_000.0 / stock_uw as f64 * 100.0).round();
    Ok(percent.clamp(1.0, 100.0) as u8)
}

fn lock(state: &Arc<Mutex<State>>) -> std::sync::MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyren_fan::FanModule;

    const W: u64 = 1_000_000;

    /// A refused auto-switch is tried again only when something that could
    /// change the answer has changed.
    #[test]
    fn a_refused_auto_switch_waits_for_something_to_change() {
        let refused = AutoAttempt {
            mode: PowerMode::Eco,
            on_battery: Some(true),
            firmware_profile: true,
        };
        assert!(worth_trying(None, refused), "nothing refused yet");
        assert!(
            !worth_trying(Some(refused), refused),
            "same switch, same machine"
        );
        assert!(worth_trying(
            Some(refused),
            AutoAttempt {
                on_battery: Some(false),
                ..refused
            }
        ));
        assert!(worth_trying(
            Some(refused),
            AutoAttempt {
                mode: PowerMode::Balanced,
                ..refused
            }
        ));
        assert!(worth_trying(
            Some(refused),
            AutoAttempt {
                firmware_profile: false,
                ..refused
            }
        ));
    }

    /// An apply with nothing to apply with is not a failed write, and must
    /// not be reported as one with an empty reason - the log line that
    /// said "auto-switch to Eco failed: " every tick on a machine whose
    /// firmware profile had not registered.
    #[test]
    fn an_auto_switch_with_nothing_to_apply_says_so() {
        let msg = auto_switch_failure(PowerMode::Eco, &[]);
        assert_eq!(msg.key, "power.autoSwitch.unavailable");
        assert!(
            msg.text.starts_with("Eco: nothing on this machine"),
            "{}",
            msg.text
        );

        let msg = auto_switch_failure(PowerMode::Eco, &["tlp: refused".to_string()]);
        assert_eq!(msg.key, "power.autoSwitch.failed");
        assert_eq!(msg.text, "Eco failed: tlp: refused");
    }

    /// `as_str` is what seeds a fan curve's profile key at startup and
    /// serde is what the `power.mode` event carries. If they ever disagree,
    /// a curve drawn for a profile stops being found the moment the mode
    /// changes - silently, and looking exactly like "the curve reset
    /// itself". Cheap to pin, miserable to debug.
    #[test]
    fn the_wire_name_is_the_serde_name() {
        for mode in PowerMode::ALL {
            let serde_name = serde_json::to_value(mode).unwrap();
            assert_eq!(serde_name, json!(mode.as_str()), "{mode:?}");
            assert_eq!(PowerMode::parse(mode.as_str()), Some(*mode));
        }
    }

    /// The ratchet this guards against: reading the envelope at startup
    /// while Eco is in force would otherwise record Eco's reduced limit as
    /// the machine's ceiling, and every boot would shave a little more off.
    #[test]
    fn a_capped_machine_does_not_become_its_own_new_ceiling() {
        let stored = Limits {
            pl1_uw: Some(77 * W),
            pl2_uw: Some(77 * W),
            pl4_uw: None,
        };
        let while_capped = Limits {
            pl1_uw: Some(34 * W),
            pl2_uw: Some(42 * W),
            pl4_uw: None,
        };

        assert_eq!(highest(Some(stored), while_capped), stored);
    }

    /// A value above what is on file can only have come from the firmware.
    #[test]
    fn a_higher_reading_replaces_the_recorded_stock() {
        let stored = Limits {
            pl1_uw: Some(45 * W),
            ..Default::default()
        };
        let observed = Limits {
            pl1_uw: Some(77 * W),
            pl4_uw: Some(168 * W),
            ..Default::default()
        };

        let merged = highest(Some(stored), observed);
        assert_eq!(merged.pl1_uw, Some(77 * W));
        assert_eq!(
            merged.pl4_uw,
            Some(168 * W),
            "a limit seen for the first time is recorded"
        );
    }

    /// A hand-edited or corrupt `stockLimits` is not a licence: an absurd
    /// value is dropped, a PL4 above the machine's own is not believed, and
    /// PL1/PL2 are held under it.
    #[test]
    fn a_stored_ceiling_no_machine_could_have_is_not_trusted() {
        let observed = Limits {
            pl1_uw: Some(45 * W),
            pl2_uw: Some(60 * W),
            pl4_uw: Some(168 * W),
        };
        let edited = Limits {
            pl1_uw: Some(200 * W),
            pl2_uw: Some(90_000 * W),
            pl4_uw: Some(400 * W),
        };
        assert_eq!(
            sane_stock(Some(edited), observed),
            Limits {
                // The absurd PL2 on file is dropped for the 60 W read now,
                // and the stored 200 W PL1 is lowered under it.
                pl1_uw: Some(60 * W),
                pl2_uw: Some(60 * W),
                pl4_uw: Some(168 * W),
            }
        );

        let crossed = Limits {
            pl1_uw: Some(90 * W),
            pl2_uw: Some(77 * W),
            pl4_uw: None,
        };
        assert_eq!(
            sane_stock(Some(crossed), Limits::default()).pl1_uw,
            Some(77 * W),
            "PL1 above PL2 is lowered to it"
        );
    }

    #[test]
    fn booting_on_battery_does_not_restore_a_mains_only_mode() {
        let config = PowerConfig::default();
        let battery = config.auto.preferred(true);
        assert_eq!(
            boot_mode(PowerMode::Unlimited, &config, Some(true)),
            battery
        );
        assert_eq!(
            boot_mode(PowerMode::Performance, &config, Some(true)),
            battery
        );
        assert_eq!(
            boot_mode(PowerMode::Performance, &config, Some(false)),
            PowerMode::Performance
        );
        assert_eq!(
            boot_mode(PowerMode::Eco, &config, Some(true)),
            PowerMode::Eco
        );
        assert_eq!(
            boot_mode(PowerMode::Unlimited, &config, None),
            PowerMode::Unlimited,
            "a desktop has no battery to protect"
        );
    }

    #[test]
    fn the_os_profile_is_left_to_its_manager_unless_asked() {
        assert!(!PowerConfig::default().apply_to_os_profile);
        let old: PowerConfig = serde_json::from_value(json!({ "applyToOsProfile": true })).unwrap();
        assert!(old.apply_to_os_profile, "a stored choice is kept");
    }

    #[test]
    fn watts_become_a_percentage_of_this_machines_own_limit() {
        assert_eq!(percent_of(38.5, Some(77 * W)).unwrap(), 50);
        assert_eq!(percent_of(77.0, Some(77 * W)).unwrap(), 100);
    }

    #[test]
    fn a_request_above_stock_is_capped_rather_than_refused() {
        assert_eq!(percent_of(200.0, Some(77 * W)).unwrap(), 100);
    }

    #[test]
    fn tuning_a_machine_with_no_power_limit_is_an_error_not_a_no_op() {
        assert!(percent_of(30.0, None).is_err());
        assert!(percent_of(-5.0, Some(77 * W)).is_err());
        assert!(percent_of(f64::NAN, Some(77 * W)).is_err());
    }

    /// A machine with no powercap still gets the half of the profile it
    /// does have, and says so.
    ///
    /// `apply_profile` is the one function here that writes, so it is
    /// pointed at a directory that contains nothing first. Without that
    /// this test changes the machine it is running on - under `sudo cargo
    /// test` it would leave the developer's laptop in Eco - and what it
    /// asserts would depend on what that laptop happens to offer.
    /// `tests/profiles.rs` is where the writing half is exercised against
    /// a machine it is allowed to change.
    #[test]
    fn a_profile_on_a_machine_without_powercap_still_applies_the_os_half() {
        let _guard = POWER_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let nowhere =
            std::env::temp_dir().join(format!("pyren-power-nowhere-{}", std::process::id()));
        std::env::set_var("PYREN_PLATFORM_PROFILE", nowhere.join("platform_profile"));
        std::env::set_var("PYREN_CPU_ROOT", nowhere.join("cpu"));
        std::env::set_var("PYREN_TOOLS_DIR", nowhere.join("bin"));

        let mut config = PowerConfig::default();
        let before = backend::read_state();
        let report = apply_profile(
            &before,
            PowerMode::Eco,
            &mut config,
            &limits::LimitPaths::default(),
        );

        assert!(!report.applied.iter().any(|a| a.starts_with("PL")));
        assert!(!report.applied.iter().any(|a| a.starts_with("turbo")));

        for name in [
            "PYREN_PLATFORM_PROFILE",
            "PYREN_CPU_ROOT",
            "PYREN_TOOLS_DIR",
        ] {
            std::env::remove_var(name);
        }
    }

    #[test]
    fn modes_parse_case_insensitively_and_reject_junk() {
        assert_eq!(PowerMode::parse("ECO"), Some(PowerMode::Eco));
        assert_eq!(PowerMode::parse("unlimited"), Some(PowerMode::Unlimited));
        assert_eq!(PowerMode::parse("turbo"), None);
    }

    /// The announcement is what keeps an open app in step with a mode
    /// changed behind its back, so its shape is part of the contract.
    #[test]
    fn a_mode_change_is_announced_with_who_asked_for_it() {
        let bus = Arc::new(EventBus::new());
        let announce = Announcer::default();
        announce
            .0
            .set(Arc::clone(&bus))
            .expect("a fresh announcer is empty");

        announce.publish(PowerMode::Performance, "hotkey", 1);

        let batch = bus.read_since(0, Duration::from_millis(0));
        assert_eq!(batch.events.len(), 1);
        assert_eq!(batch.events[0].topic, "power.mode");
        assert_eq!(batch.events[0].payload["mode"], "performance");
        assert_eq!(batch.events[0].payload["source"], "hotkey");
    }

    #[test]
    fn a_late_old_power_event_cannot_restore_an_old_fan_profile() {
        let _guard = POWER_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root =
            std::env::temp_dir().join(format!("pyren-power-event-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("platform_profile"), "balanced").unwrap();
        std::fs::write(
            root.join("platform_profile_choices"),
            "low-power balanced performance",
        )
        .unwrap();
        for (name, path) in [
            ("PYREN_PLATFORM_PROFILE", root.join("platform_profile")),
            ("PYREN_CPU_ROOT", root.join("cpu")),
            ("PYREN_POWERCAP", root.join("powercap")),
            ("PYREN_TOOLS_DIR", root.join("bin")),
            ("PYREN_POWER_SUPPLY", root.join("supply")),
            ("PYREN_MSR_ROOT", root.join("msr")),
        ] {
            std::env::set_var(name, path);
        }
        let power = PowerModule::with_store(ConfigStore::at(root.join("power-config")));
        let fan = FanModule::with_store(ConfigStore::at(root.join("fan-config")));
        let bus = Arc::new(EventBus::new());
        power.publish_to(Arc::clone(&bus));
        let fan_listener = fan.clone();
        bus.subscribe(move |topic, payload| {
            if topic == "power.mode" {
                fan_listener.set_active_profile_versioned(
                    payload["mode"].as_str().unwrap(),
                    payload["generation"].as_u64().unwrap(),
                );
            }
        });
        let (initial_mode, initial_generation) = power.mode_snapshot();
        fan.set_active_profile_versioned(initial_mode.as_str(), initial_generation);
        let (committed_tx, committed_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        *power.before_publish.lock().unwrap() = Some(Arc::new(move |mode| {
            if mode == PowerMode::Eco {
                committed_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
            }
        }));
        let first = power.clone();
        let worker = std::thread::spawn(move || first.call("setMode", json!({"mode":"eco"})));
        committed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        power
            .call("setMode", json!({"mode":"performance"}))
            .unwrap();
        assert_eq!(
            power.call("getState", Value::Null).unwrap()["generation"],
            2
        );
        assert_eq!(
            fan.call("getStatus", Value::Null).unwrap()["activeProfile"],
            "performance"
        );
        release_tx.send(()).unwrap();
        worker.join().unwrap().unwrap();
        assert_eq!(power.mode(), PowerMode::Performance);
        assert_eq!(
            fan.call("getStatus", Value::Null).unwrap()["activeProfile"],
            power.mode().as_str()
        );
        for name in [
            "PYREN_PLATFORM_PROFILE",
            "PYREN_CPU_ROOT",
            "PYREN_POWERCAP",
            "PYREN_TOOLS_DIR",
            "PYREN_POWER_SUPPLY",
            "PYREN_MSR_ROOT",
        ] {
            std::env::remove_var(name);
        }
    }

    /// A fake machine for the supervisor's passes: a power-supply class
    /// the test can change, a firmware profile (or none), and a `busctl`
    /// that does nothing but count how often the backends were asked.
    /// Holds the environment lock, and undoes the environment on drop.
    struct Machine {
        root: std::path::PathBuf,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    const MACHINE_ENV: [&str; 7] = [
        "PYREN_GPU_MUX_PATH",
        "PYREN_PLATFORM_PROFILE",
        "PYREN_CPU_ROOT",
        "PYREN_POWERCAP",
        "PYREN_TOOLS_DIR",
        "PYREN_POWER_SUPPLY",
        "PYREN_MSR_ROOT",
    ];

    impl Machine {
        fn new(tag: &str, firmware_profile: bool) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let guard = POWER_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let root = std::env::temp_dir()
                .join(format!("pyren-power-pass-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("bin")).unwrap();
            if firmware_profile {
                std::fs::write(root.join("platform_profile"), "balanced").unwrap();
                std::fs::write(
                    root.join("platform_profile_choices"),
                    "low-power balanced performance",
                )
                .unwrap();
            }
            let busctl = root.join("bin/busctl");
            std::fs::write(
                &busctl,
                format!("#!/bin/sh\necho asked >> {}\nexit 1\n", root.join("busctl.log").display()),
            )
            .unwrap();
            std::fs::set_permissions(&busctl, std::fs::Permissions::from_mode(0o755)).unwrap();
            for (name, path) in [
                ("PYREN_PLATFORM_PROFILE", root.join("platform_profile")),
                ("PYREN_CPU_ROOT", root.join("cpu")),
                ("PYREN_POWERCAP", root.join("powercap")),
                ("PYREN_TOOLS_DIR", root.join("bin")),
                ("PYREN_POWER_SUPPLY", root.join("supply")),
                ("PYREN_MSR_ROOT", root.join("msr")),
            ] {
                std::env::set_var(name, path);
            }
            Self {
                root,
                _guard: guard,
            }
        }

        /// The firmware refusing every profile with `EINVAL` while the GPU
        /// MUX says integrated-only: the profile file becomes a link to a
        /// file the kernel rejects any text written to, and the MUX file
        /// says integrated.
        fn firmware_blocked_by_integrated_gpu(&self) {
            let profile = self.root.join("platform_profile");
            let _ = std::fs::remove_file(&profile);
            std::os::unix::fs::symlink("/proc/self/oom_score_adj", &profile).unwrap();
            let mux = self.root.join("gpu_mux_mode");
            std::fs::write(&mux, "3").unwrap();
            std::env::set_var("PYREN_GPU_MUX_PATH", &mux);
        }

        /// The adapter and battery as the kernel would show them.
        fn supply(&self, adapter_online: bool, battery_percent: u8) {
            let dir = self.root.join("supply");
            for (name, kind, files) in [
                (
                    "ADP1",
                    "Mains",
                    vec![("online", if adapter_online { "1" } else { "0" }.to_string())],
                ),
                (
                    "BAT0",
                    "Battery",
                    vec![
                        ("capacity", battery_percent.to_string()),
                        (
                            "status",
                            if adapter_online { "Charging" } else { "Discharging" }.to_string(),
                        ),
                    ],
                ),
            ] {
                std::fs::create_dir_all(dir.join(name)).unwrap();
                std::fs::write(dir.join(name).join("type"), kind).unwrap();
                for (file, value) in files {
                    std::fs::write(dir.join(name).join(file), value).unwrap();
                }
            }
        }

        /// How many times the backends were asked what they were doing.
        fn backends_asked(&self) -> usize {
            std::fs::read_to_string(self.root.join("busctl.log"))
                .map(|log| log.lines().count())
                .unwrap_or(0)
        }

        fn firmware_profile(&self) -> String {
            std::fs::read_to_string(self.root.join("platform_profile"))
                .unwrap_or_default()
                .trim()
                .to_string()
        }
    }

    impl Drop for Machine {
        fn drop(&mut self) {
            for name in MACHINE_ENV {
                std::env::remove_var(name);
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// A module with auto-switching on and a confirmation of one sample, so
    /// a pass either acts or visibly does not. Its own supervisor thread
    /// is parked behind a long interval: the test drives the passes.
    fn auto_module(machine: &Machine) -> PowerModule {
        let module = PowerModule::with_store(ConfigStore::at(machine.root.join("power-config")));
        lock(&module.state).config.auto = AutoConfig {
            enabled: true,
            samples_to_switch: 1,
            interval_secs: 3600,
            ..AutoConfig::default()
        };
        module
    }

    /// One supervisor pass, the way the thread makes it, with no sensors so
    /// the host's own temperature cannot decide anything.
    fn one_pass(module: &PowerModule, supply: &mut supply::SupplyCache) {
        supervise_once(
            &module.state,
            &module.store,
            &module.limits,
            &module.announce,
            &Sensors::default(),
            supply,
        );
    }

    /// A nearly empty battery is Eco whatever the load, so this is the one
    /// decision a pass makes the same way on any machine running the test.
    #[test]
    fn a_pass_on_a_nearly_empty_battery_switches_to_eco() {
        let machine = Machine::new("eco", true);
        machine.supply(false, 5);
        let module = auto_module(&machine);
        let mut supply = supply::SupplyCache::new(false);

        for _ in 0..3 {
            one_pass(&module, &mut supply);
        }

        assert_eq!(module.mode(), PowerMode::Eco);
        assert_ne!(machine.firmware_profile(), "balanced", "the firmware was not asked");
    }

    /// The cache is what saves the ACPI reads, so a pass must really serve
    /// from it until told the supply changed - and then see the change.
    #[test]
    fn a_pass_trusts_the_held_supply_until_told_it_changed() {
        let machine = Machine::new("cache", true);
        machine.supply(false, 80);
        let module = auto_module(&machine);
        let mut supply = supply::SupplyCache::new(true);

        one_pass(&module, &mut supply);
        assert_eq!(supply.read().on_battery, Some(true));

        machine.supply(true, 80); // the cable goes in
        one_pass(&module, &mut supply);
        assert_eq!(
            supply.read().on_battery,
            Some(true),
            "re-read the supply with no event to say it changed"
        );

        supply.invalidate(); // what the kernel's uevent does
        one_pass(&module, &mut supply);
        assert_eq!(
            supply.read().on_battery,
            Some(false),
            "an event did not make the next pass see the new source"
        );
    }

    /// The requirement behind this one: the automatic switching must not go
    /// dead because the discrete GPU is not there. The firmware refuses
    /// every profile then, but the mode is still the daemon's to hold - the
    /// fan curve follows it - so it is adopted, announced, and the skipped
    /// firmware half is reported as a note and not as a failure.
    #[test]
    fn an_auto_switch_still_happens_when_the_gpu_is_integrated_only() {
        let machine = Machine::new("integrated", true);
        machine.firmware_blocked_by_integrated_gpu();
        machine.supply(false, 5);
        let module = auto_module(&machine);
        let mut supply = supply::SupplyCache::new(false);

        for _ in 0..3 {
            one_pass(&module, &mut supply);
        }

        // Read straight away: the file this fixture calls the firmware
        // profile never reads as a profile name, so the watcher - a second
        // later - takes it for somebody else moving it.
        assert_eq!(module.mode(), PowerMode::Eco);
        {
            let state = lock(&module.state);
            assert!(state.refused_auto.is_none(), "it was recorded as refused");
            assert!(state.last_auto_failure.is_none(), "it was logged as a failure");
            // At least one, not exactly one: the module's own supervisor
            // thread can make a pass of its own while this one runs.
            assert!(state.mode_generation >= 1, "the switch was never announced");
        }
        assert_eq!(
            module.call("getState", Value::Null).unwrap()["firmwareBlockedByGpu"],
            true,
            "the app is not told the firmware half was left out"
        );
    }

    /// Same machine, asked by hand: the same answer, so the app's button and
    /// the supervisor never disagree about what the GPU mode allows.
    #[test]
    fn a_manual_mode_is_accepted_when_the_gpu_is_integrated_only() {
        let machine = Machine::new("integrated-manual", true);
        machine.firmware_blocked_by_integrated_gpu();
        machine.supply(true, 90);
        let module = PowerModule::with_store(ConfigStore::at(machine.root.join("power-config")));

        let reply = module
            .call("setMode", json!({ "mode": "eco" }))
            .expect("a mode the firmware cannot take for want of the GPU is still a mode");

        assert_eq!(reply["firmwareBlockedByGpu"], true);
        assert_eq!(module.mode(), PowerMode::Eco);
    }

    /// The regression this guards: a switch the firmware refuses is decided
    /// again on every pass the conditions hold, and each time the backends
    /// were asked (processes started) before it was found not worth trying.
    #[test]
    fn a_refused_switch_does_not_ask_the_backends_again() {
        let machine = Machine::new("refused", false); // no firmware profile
        machine.supply(false, 5);
        let module = auto_module(&machine);
        let mut supply = supply::SupplyCache::new(false);

        for _ in 0..3 {
            one_pass(&module, &mut supply);
        }
        assert!(
            lock(&module.state).refused_auto.is_some(),
            "nothing could be applied, so the switch should be on record as refused"
        );
        let asked = machine.backends_asked();
        assert!(asked > 0, "the attempt itself reads the backends once");

        for _ in 0..5 {
            one_pass(&module, &mut supply);
        }
        assert_eq!(
            machine.backends_asked(),
            asked,
            "a pass asked the backends about a switch it had already been refused"
        );
    }

    /// `pyren-check` and every test here build a module with nobody
    /// listening. Publishing into that must be a no-op, not a panic.
    #[test]
    fn announcing_with_nobody_listening_does_nothing_at_all() {
        Announcer::default().publish(PowerMode::Eco, "request", 1);
    }

    /// The performance key steps through every mode and comes back round.
    /// Unlimited is in the loop because a key press is the user choosing -
    /// what the supervisor may not pick on its own is a different rule.
    #[test]
    fn the_modes_cycle_in_the_order_the_app_shows_them() {
        assert_eq!(PowerMode::Eco.next(), PowerMode::Balanced);
        assert_eq!(PowerMode::Balanced.next(), PowerMode::Performance);
        assert_eq!(PowerMode::Performance.next(), PowerMode::Unlimited);
        assert_eq!(PowerMode::Unlimited.next(), PowerMode::Eco);

        let mut seen = vec![PowerMode::Eco];
        while seen.len() < PowerMode::ALL.len() {
            seen.push(seen[seen.len() - 1].next());
        }
        assert_eq!(
            seen,
            PowerMode::ALL,
            "every mode is reachable by pressing the key"
        );
    }

    #[test]
    fn modes_serialize_as_the_names_the_frontend_sends() {
        assert_eq!(
            serde_json::to_string(&PowerMode::Performance).unwrap(),
            "\"performance\""
        );
    }

    /// A store under the temp dir, so tests never touch the real /etc.
    fn test_store(tag: &str) -> ConfigStore {
        let root =
            std::env::temp_dir().join(format!("pyren-power-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        ConfigStore::at(root)
    }

    #[test]
    fn auto_config_survives_a_daemon_restart() {
        let store = test_store("restart");

        let module = PowerModule::with_store(store.clone());
        let wanted = AutoConfig {
            enabled: true,
            load_high: 0.42,
            ..AutoConfig::default()
        };
        module
            .call("setAutoConfig", serde_json::to_value(&wanted).unwrap())
            .expect("setAutoConfig should succeed");

        // A second module over the same store stands in for a restart.
        let restarted = PowerModule::with_store(store);
        let state = lock(&restarted.state);
        assert!(state.config.auto.enabled);
        assert_eq!(state.config.auto.load_high, 0.42);
    }

    /// Turning the supervisor back on must not act on anything that
    /// happened while it was off - above all a hand-picked baseline or a
    /// power source it last saw hours ago.
    #[test]
    fn switching_auto_back_on_starts_the_supervisor_from_scratch() {
        let module = PowerModule::with_store(test_store("re-enable"));
        let off = AutoConfig {
            enabled: false,
            ..AutoConfig::default()
        };
        module
            .call("setAutoConfig", serde_json::to_value(&off).unwrap())
            .unwrap();
        lock(&module.state).switcher.adopt(PowerMode::Unlimited);

        let on = AutoConfig {
            enabled: true,
            ..off
        };
        module
            .call("setAutoConfig", serde_json::to_value(&on).unwrap())
            .unwrap();

        let state = lock(&module.state);
        // Only the baseline is asserted: the supervisor thread is live, and
        // may already have taken a real sample of the power source - which
        // is a first sample, and so cannot bring a baseline back.
        assert_eq!(
            state.switcher.manual_baseline(&state.config.auto, false),
            None
        );
        assert_eq!(
            state.switcher.manual_baseline(&state.config.auto, true),
            None
        );
    }

    /// A config the supervisor cannot run on is refused, and the stored
    /// one is left as it was.
    #[test]
    fn an_auto_config_with_crossed_thresholds_is_refused() {
        let module = PowerModule::with_store(test_store("crossed"));
        let crossed = AutoConfig {
            load_low: 0.9,
            load_high: 0.5,
            ..AutoConfig::default()
        };
        assert!(module
            .call("setAutoConfig", serde_json::to_value(&crossed).unwrap())
            .is_err());
        assert_eq!(
            lock(&module.state).config.auto.load_low,
            AutoConfig::default().load_low
        );
    }

    #[test]
    fn restore_on_start_records_the_current_mode() {
        let store = test_store("restore-flag");
        let module = PowerModule::with_store(store.clone());

        module
            .call("setRestoreOnStart", json!({ "enabled": true }))
            .expect("setRestoreOnStart should succeed");

        let saved = store.load::<PowerConfig>("power");
        assert!(saved.is_from_disk());
        assert!(saved.value.restore_mode_on_start);
        // Enabling it should capture a mode straight away, so a reboot
        // restores what the user could see when they ticked the box.
        assert!(saved.value.mode.is_some());
    }

    #[test]
    fn remember_mode_writes_down_a_mode_nothing_else_recorded() {
        let store = test_store("remember-mode");
        let module = PowerModule::with_store(store.clone());
        {
            // Where an auto-switch with `restoreModeOnStart` off leaves
            // things: the machine in one mode, the file naming another.
            let mut state = lock(&module.state);
            state.config.mode = Some(PowerMode::Eco);
            state.mode = PowerMode::Performance;
        }

        module.remember_mode();

        let saved = store.load::<PowerConfig>("power").value;
        assert_eq!(saved.mode, Some(PowerMode::Performance));
        assert!(
            !saved.restore_mode_on_start,
            "writing the mode down must not turn restoring at boot on"
        );
    }

    #[test]
    fn a_bad_enabled_parameter_is_rejected() {
        let module = PowerModule::with_store(test_store("bad-param"));
        assert!(module
            .call("setRestoreOnStart", json!({ "enabled": "yes" }))
            .is_err());
    }
}
