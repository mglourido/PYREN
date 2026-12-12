/**
 * Desired hardware state (what the user picked in the UI).
 *
 * Kept separate from `telemetry` on purpose: telemetry is what the machine
 * reports, this is what the user asked for. Writes are forwarded to the
 * daemon when it's reachable and always kept locally, so the UI stays
 * consistent while the daemon-side write paths are still being ported
 * (`fan.setMode` / `fan.setCurve` are not implemented yet - see
 * docs/01-ipc-protocol.md).
 */

import {
  daemon,
  DaemonRefusal,
  errorText,
  onDaemonEvent,
  type ApplyReport,
  type AutoConfig,
  type FanReferenceSensor,
  type FanSensorFailureAction,
  type FanStatus,
  type NetworkStatus,
  type PowerConfigReply,
  type PowerState,
} from "$lib/api/daemon";
import { tm } from "$lib/i18n/index.svelte";
import { DiskBacked } from "./persistence";

/** Coalesces a slider drag into one daemon call after it settles. */
const FAN_PUSH_DEBOUNCE_MS = 200;

/**
 * Longer wait for a curve edit: dragging one point, adding another and
 * nudging a third is one act of shaping, not three settings. The daemon
 * write (and the re-apply it triggers) waits until the shape has been left
 * alone for this long.
 */
const FAN_CURVE_PUSH_DEBOUNCE_MS = 3000;

/**
 * The 0-255 the driver takes. Never 0 for a positive percentage: `pwm1 = 0`
 * is the driver's "automatic" sentinel, not "off" - the daemon clamps this
 * too (`MIN_COMMANDED_PWM`), and the two must agree.
 */
function percentToPwm(percent: number): number {
  return Math.max(1, Math.min(255, Math.round((percent / 100) * 255)));
}

export type PowerMode = "eco" | "balanced" | "performance" | "unlimited";
export type FanMode = "auto" | "max" | "manual" | "curve";
export type GpuMode = "integrated" | "hybrid" | "discrete";
export type NetworkMode = "off" | "auto";

/** One point of the temperature -> fan speed curve. */
export type CurvePoint = { tempC: number; percent: number };

export type HardwareState = {
  powerMode: PowerMode;
  applyToOsPowerProfile: boolean;
  autoEco: boolean;
  autoPerformance: boolean;
  fanMode: FanMode;
  fanPercent: number;
  /** The shared curve: what a profile with none of its own falls back to,
   *  and the only one on a machine whose power module controls nothing. */
  fanCurve: CurvePoint[];
  /** One curve per power profile. Empty for a profile the user has never
   *  drawn, which then follows `fanCurve` - the same rule the daemon
   *  applies, and the two have to agree or the editor shows a shape the
   *  fans are not following. */
  fanCurves: Partial<Record<PowerMode, CurvePoint[]>>;
  /** The GPU fan's own curves and manual speed, used while the fans are
   *  driven apart. Empty and null follow the CPU fan's. */
  gpuFanCurves: Partial<Record<PowerMode, CurvePoint[]>>;
  gpuFanPercent: number | null;
  /** Which sensor the curve follows; `gpu` falls back to the CPU while
   *  the card is asleep. Mirrored from the daemon, which is the
   *  authority - this copy only exists so the first frame has a value. */
  fanReferenceSensor: FanReferenceSensor;
  smartBoostEnabled: boolean;
  smartBoostW: number;
  maxBatteryDrain: number;
  chassisTempLimit: number;
  pl1: number;
  pl2: number;
  pl4: number;
  gpuCoreOffset: number;
  gpuMemOffset: number;
  gpuMode: GpuMode;
  networkMode: NetworkMode | null;
};

/** Ranges are the ones the reference app exposes on an OMEN 16. */
export const LIMITS = {
  smartBoostW: { min: 0, max: 30 },
  maxBatteryDrain: { min: 10, max: 40 },
  chassisTempLimit: { min: 45, max: 55 },
  pl1: { min: 25, max: 77 },
  pl2: { min: 25, max: 77 },
  pl4: { min: 135, max: 168 },
  gpuCoreOffset: { min: -200, max: 300 },
  gpuMemOffset: { min: -500, max: 1500 },
};

function defaults(): HardwareState {
  return {
    powerMode: "balanced",
    applyToOsPowerProfile: false,
    autoEco: true,
    autoPerformance: true,
    fanMode: "auto",
    fanPercent: 50,
    fanReferenceSensor: "cpu",
    fanCurve: [
      { tempC: 40, percent: 0 },
      { tempC: 55, percent: 25 },
      { tempC: 70, percent: 55 },
      { tempC: 80, percent: 80 },
      { tempC: 90, percent: 100 },
    ],
    // Empty on purpose: every profile starts as the shared curve above and
    // gains one of its own the first time it is edited. Seeding four
    // identical copies here would only make an untouched profile look
    // deliberately chosen.
    fanCurves: {},
    gpuFanCurves: {},
    gpuFanPercent: null,
    smartBoostEnabled: true,
    smartBoostW: 30,
    maxBatteryDrain: 40,
    chassisTempLimit: 55,
    pl1: 77,
    pl2: 77,
    pl4: 168,
    gpuCoreOffset: 0,
    gpuMemOffset: 0,
    gpuMode: "hybrid",
    networkMode: "off",
  };
}

class HardwareStore {
  state = $state<HardwareState>(defaults());
  /** Last write error, shown inline instead of swallowed. */
  lastError = $state<string | null>(null);
  /** What the daemon actually changed on the last power-mode write. */
  lastApply = $state<ApplyReport | null>(null);
  /** Live power state from the daemon; null while it is unreachable. */
  power = $state<PowerState | null>(null);
  /**
   * `Date.now()` at the last successful power-state read. The daemon's
   * `autoOverrideSecondsLeft` is a snapshot, not a ticking value - the UI
   * ages it against this so the countdown counts down instead of sitting
   * frozen at ~599 until the next mode change re-reads it.
   */
  powerReadAt = $state(0);
  /** Live fan state from the daemon; null while it is unreachable. */
  fan = $state<FanStatus | null>(null);
  /** Live network-QoS state from the daemon; null while it is unreachable
   *  or `network` has no default-route interface to act on. */
  network = $state<NetworkStatus | null>(null);

  private disk = new DiskBacked<HardwareState>("ui", defaults);
  private fanPushTimer: ReturnType<typeof setTimeout> | null = null;
  /** The debounced fan write waiting to go out, kept so `flush()` can send
   *  it now rather than lose it if the window closes mid-wait. */
  private pendingFanPush: (() => Promise<FanStatus>) | null = null;
  /** Which fan the waiting write is for. A write for the other one must
   *  not replace it. */
  private pendingFanPushKey = "";
  private powerTuningTimer: ReturnType<typeof setTimeout> | null = null;

  /** Synchronous, for the first render. */
  loadCache() {
    this.state = this.disk.readCache();
  }

  /** Reads `~/.config/pyren/ui.json` and takes it as authoritative. */
  async hydrate() {
    const { values } = await this.disk.hydrate();
    this.state = values;
  }

  set<K extends keyof HardwareState>(key: K, value: HardwareState[K]) {
    this.state = { ...this.state, [key]: value };
    this.save();
  }

  reset() {
    this.state = defaults();
    this.save();
  }

  /**
   * Reads the machine's actual power state, so the UI opens showing the
   * mode the machine is really in rather than the last one this app chose.
   */
  async syncFromDaemon() {
    try {
      const power = await daemon.powerState();
      this.power = power;
      this.powerReadAt = Date.now();
      this.state = {
        ...this.state,
        powerMode: power.mode,
        applyToOsPowerProfile: power.applyToOsProfile,
        autoEco: power.auto.enabled && power.auto.ecoOnBattery,
        autoPerformance: power.auto.enabled && power.auto.performanceOnLoad,
      };
      this.lastError = null;
    } catch {
      // Daemon down: keep whatever was persisted locally. The layout
      // already tells the user the daemon is unreachable.
      this.power = null;
    }

    // Separate try: a daemon with no GPU MUX switch (`supported: false`,
    // or older still and the call itself fails) must not stop the power
    // read above from taking effect.
    try {
      const gpu = await daemon.gpuStatus();
      // `optimus` and an unrecognised `raw` both come back as a mode this
      // page's three cards do not offer - left as whatever was last
      // chosen here rather than shown wrong.
      if (gpu.supported && (gpu.mode === "integrated" || gpu.mode === "hybrid" || gpu.mode === "discrete")) {
        this.state = { ...this.state, gpuMode: gpu.mode };
      }
    } catch {
      // No GPU MUX switch reachable: leave the persisted choice alone.
    }

    // Same pattern as the GPU MUX read above: a daemon with no default
    // route to act on, or one too old to have this module, must not stop
    // the power read from taking effect.
    try {
      const network = await daemon.networkStatus();
      this.network = network;
      this.state = { ...this.state, networkMode: network.mode };
    } catch {
      this.network = null;
    }
  }

  /**
   * Re-reads the network mode. The daemon puts a remembered `auto` back by
   * itself, some seconds after it starts and again whenever the default
   * route moves, so what was read at launch can be out of date without
   * anything here having changed it.
   */
  async refreshNetwork() {
    try {
      const network = await daemon.networkStatus();
      this.network = network;
      this.state = { ...this.state, networkMode: network.mode };
    } catch {
      // Keep the last reading; the next refresh may do better.
    }
  }

  /**
   * Follows the machine when something else moves it, and returns the
   * function that stops following.
   *
   * The mode is not this app's to know: the performance key cycles it, the
   * on-screen display sets it, `pyren-ctl` sets it, and the daemon's
   * supervisor switches it on battery. Before this, the page went on
   * showing whichever mode it had last read - it was not wrong when it was
   * drawn, it simply had no way to hear that the machine had left.
   *
   * The re-read happens even for a change this app made itself. It costs
   * one local socket call, and the alternative - guessing which
   * announcements are our own - would be wrong the first time two windows
   * were open.
   */
  watchDaemon(): () => void {
    return onDaemonEvent((event) => {
      // `power.overridden`: another program changed something the daemon
      // set, without changing the mode - still news the page shows.
      if (event.topic === "power.mode" || event.topic === "power.overridden") {
        void this.syncFromDaemon();
      }
      // The widget and `pyren-ctl` move the fan mode too. Re-read rather
      // than wait for the next telemetry poll, so the fan page does not
      // sit a beat behind a change made in another window.
      if (event.topic === "fan.mode") void this.refreshFan();
    });
  }

  async refreshFan() {
    try {
      this.observeFan(await daemon.fanStatus());
    } catch {
      // Daemon down: the telemetry poll and the layout banner already say so.
    }
  }

  async setPowerMode(mode: PowerMode) {
    const previous = this.state.powerMode;
    this.set("powerMode", mode);
    // The fan mode is the user's choice in every power mode now, not just
    // Unlimited - the daemon keeps one curve and honours it whatever the
    // power mode is - so a mode change leaves `fanMode` alone.
    try {
      this.lastApply = await daemon.setPowerMode(mode);
      this.lastError = null;
      // A manual change suspends the daemon's supervisor, so re-read to
      // pick up the override countdown it now reports.
      void this.syncFromDaemon();
    } catch (e) {
      // The daemon answered and applied nothing, so the machine is still in
      // the previous mode: showing the new one would be a mode it is not
      // in. An unreachable daemon is different - the choice is kept
      // locally, like every other write here. A later click owns the
      // selection, so only this request's own mode is put back.
      if (e instanceof DaemonRefusal && this.state.powerMode === mode) {
        this.set("powerMode", previous);
      }
      this.lastError = errorText(e);
      this.lastApply = null;
    }
  }

  /**
   * Pushes the two home-screen auto-switch toggles to the daemon's
   * supervisor. The supervisor runs whenever either rule is on.
   */
  async setAutoSwitch(eco: boolean, performance: boolean) {
    this.set("autoEco", eco);
    this.set("autoPerformance", performance);

    const base = this.autoConfig();

    try {
      const reply = await daemon.setAutoConfig({
        ...base,
        enabled: eco || performance,
        ecoOnBattery: eco,
        performanceOnLoad: performance,
      });
      this.applyConfigReply(reply);
    } catch (e) {
      this.lastError = errorText(e);
    }
  }

  /**
   * The master switch. Off, nothing but the user changes the power mode -
   * the supervisor does not act at all, not even when the cable moves.
   *
   * Unlike the two per-source switches it keeps which of them were on, so
   * turning it back on restores the setup rather than a blank one. The
   * exception is a setup with both off, which would make "on" do nothing:
   * that one comes back with both on.
   */
  async setAutoEnabled(enabled: boolean) {
    const base = this.autoConfig();
    const noneOn = !base.ecoOnBattery && !base.performanceOnLoad;
    const next: AutoConfig =
      enabled && noneOn
        ? { ...base, enabled, ecoOnBattery: true, performanceOnLoad: true }
        : { ...base, enabled };
    try {
      this.applyConfigReply(await daemon.setAutoConfig(next));
      this.set("autoEco", next.enabled && next.ecoOnBattery);
      this.set("autoPerformance", next.enabled && next.performanceOnLoad);
    } catch (e) {
      this.lastError = errorText(e);
    }
  }

  /** The daemon's auto config, or its defaults while there is none to read.
   *  Every setter writes the whole object back, so it starts from this. */
  private autoConfig(): AutoConfig {
    return (
      this.power?.auto ?? {
        enabled: false,
        ecoOnBattery: true,
        performanceOnLoad: true,
        preferredOnBattery: "eco",
        preferredOnMains: "performance",
        loadHigh: 0.7,
        loadLow: 0.3,
        batteryLowPercent: 25,
        samplesToSwitch: 3,
        intervalSecs: 10,
        manualOverrideSecs: 600,
        backOffWhenHot: true,
        tempHighC: 85,
        tempLowC: 75,
      }
    );
  }

  /** Asks the daemon to re-apply the current mode after a reboot. */
  async setRestoreOnStart(enabled: boolean) {
    try {
      this.applyConfigReply(await daemon.setRestoreOnStart(enabled));
    } catch (e) {
      this.lastError = errorText(e);
    }
  }

  private applyConfigReply(reply: PowerConfigReply) {
    if (this.power) {
      this.power = {
        ...this.power,
        auto: reply.auto,
        restoreModeOnStart: reply.restoreModeOnStart,
        configSaveError: reply.saveError,
      };
    }
    // A setting that was applied but not written is worth saying out loud:
    // it silently reverts on the next daemon restart.
    this.lastError = reply.saved ? null : reply.saveError;
  }

  async setFanMode(mode: FanMode) {
    this.set("fanMode", mode);
    await this.pushFan(() => daemon.setFanMode(mode, percentToPwm(this.state.fanPercent)));
  }

  /**
   * The manual speed. Only reaches the daemon while manual is the mode in
   * force - moving the slider in any other mode is choosing a value for
   * later, not commanding the fans now.
   */
  setFanPercent(percent: number) {
    this.set("fanPercent", percent);
    if (this.state.fanMode !== "manual") return;
    this.pushFanSoon(() => daemon.setFanMode("manual", percentToPwm(percent)));
  }

  /**
   * The curve stored for one power profile.
   *
   * Falls back to the shared curve for a profile that has never been
   * edited, which is the same rule `FanConfig::curve_for` applies in the
   * daemon. The two must agree: this is what the editor draws, and that is
   * what the fans follow.
   */
  curveFor(profile: PowerMode): CurvePoint[] {
    const own = this.state.fanCurves[profile];
    return own && own.length > 0 ? own : this.state.fanCurve;
  }

  /**
   * The curve is stored daemon-side whatever the current fan mode is, so
   * that switching to `curve` later follows the shape the user drew rather
   * than an empty one.
   *
   * `profile` says which power profile is being edited; it defaults to the
   * one the machine is in. Editing a profile the machine is *not* in
   * changes a stored curve and nothing else until it switches - the page
   * says so rather than leaving it to be inferred.
   */
  setFanCurve(curve: CurvePoint[], profile?: PowerMode) {
    const target = profile ?? this.state.powerMode;
    this.set("fanCurves", { ...this.state.fanCurves, [target]: curve });
    // Held for 3 s after the last edit: the local state (and the graph) is
    // already up to date, so there is nothing to see by pushing sooner, and
    // a whole re-shaping session becomes one write instead of a dozen.
    this.pushFanSoon(
      () => daemon.setFanCurve(curve, undefined, this.state.fanReferenceSensor, target),
      FAN_CURVE_PUSH_DEBOUNCE_MS,
    );
  }

  /** Whether the GPU fan has an order of its own. A click, so sent now. */
  async setGpuFanSeparate(separate: boolean) {
    await this.pushFan(() => daemon.setGpuFan({ separate }));
  }

  /** The GPU fan's curve for one profile; the CPU fan's until one is drawn. */
  gpuCurveFor(profile: PowerMode): CurvePoint[] {
    const gpuFan = this.fan?.gpuFan;
    const own = this.state.gpuFanCurves[profile] ?? gpuFan?.profileCurves[profile];
    if (own && own.length > 0) return own;
    // The daemon's order, `FanConfig::gpu_curve_for`: the GPU fan's shared
    // curve comes before the CPU fan's.
    const shared = gpuFan?.sharedCurve;
    return shared && shared.length > 0 ? shared : this.curveFor(profile);
  }

  setGpuFanCurve(curve: CurvePoint[], profile?: PowerMode) {
    const target = profile ?? this.state.powerMode;
    this.set("gpuFanCurves", { ...this.state.gpuFanCurves, [target]: curve });
    this.pushFanSoon(
      () => daemon.setGpuFan({ curve, profile: target }),
      FAN_CURVE_PUSH_DEBOUNCE_MS,
      "gpu",
    );
  }

  /** The GPU fan's manual speed; the CPU fan's until one is set. */
  get gpuFanPercent(): number {
    return this.state.gpuFanPercent ?? this.state.fanPercent;
  }

  setGpuFanPercent(percent: number) {
    this.set("gpuFanPercent", percent);
    this.pushFanSoon(
      () => daemon.setGpuFan({ manualPwm: percentToPwm(percent) }),
      FAN_PUSH_DEBOUNCE_MS,
      "gpu",
    );
  }

  /**
   * Which sensor the curve follows. Sent with the curve rather than on its
   * own, because that is the one call the daemon has for the pair - and it
   * lands immediately rather than debounced: this is a click, not a drag.
   */
  async setFanReferenceSensor(sensor: FanReferenceSensor) {
    this.set("fanReferenceSensor", sensor);
    // Re-sends the running profile's own curve, unchanged. Sending the
    // shared one here would quietly overwrite that profile's curve with
    // the fallback - a sensor toggle is not an edit.
    const profile = this.state.powerMode;
    await this.pushFan(() =>
      daemon.setFanCurve(this.curveFor(profile), undefined, sensor, profile),
    );
  }

  /**
   * Changes some of the supervisor's settings. The daemon takes the whole
   * `AutoConfig`, so this starts from the one it last reported rather than
   * clobbering thresholds someone tuned elsewhere.
   *
   * Returns the refusal as text, or null when it took: the settings page
   * shows it next to the field that caused it, and a refused threshold
   * must not look saved.
   */
  async updateAuto(change: Partial<AutoConfig>): Promise<string | null> {
    const base = this.power?.auto;
    if (!base) return null;
    try {
      this.applyConfigReply(await daemon.setAutoConfig({ ...base, ...change }));
      return null;
    } catch (e) {
      const text = errorText(e);
      this.lastError = text;
      return text;
    }
  }

  /** Which mode the supervisor treats as home on one power source. */
  async setAutoPreference(source: "battery" | "mains", mode: PowerMode) {
    await this.updateAuto(
      source === "battery" ? { preferredOnBattery: mode } : { preferredOnMains: mode },
    );
  }

  /** The supervisor's thermal rule. */
  async setThermalBackOff(enabled: boolean) {
    await this.updateAuto({ backOffWhenHot: enabled });
  }

  /**
   * Whether picking a mode should also move the OS power profile, or only
   * the laptop's own. They are separate things - the firmware profile is
   * what moves the fan curve, the OS one is what the desktop's battery
   * menu shows - and wanting one without the other is reasonable.
   */
  async setApplyToOsProfile(enabled: boolean) {
    this.set("applyToOsPowerProfile", enabled);
    try {
      this.power = await daemon.setApplyToOsProfile(enabled);
      this.lastError = null;
    } catch (e) {
      this.lastError = errorText(e);
    }
  }

  /**
   * Switches the GPU MUX. Set locally first, same as every other control
   * here - a machine with no daemon reachable still lets the page record
   * a choice, even though nothing downstream of it moves. A refusal (no
   * `gpu_mux_mode` on this board, or this particular mode not in the
   * firmware's supported set) surfaces through `lastError` rather than
   * reverting the card: the picked card is what the user asked for, and
   * `syncFromDaemon` is what corrects it against reality on the next read.
   */
  async setGpuMode(mode: GpuMode) {
    this.set("gpuMode", mode);
    try {
      await daemon.setGpuMode(mode);
      this.lastError = null;
    } catch (e) {
      this.lastError = errorText(e);
    }
  }

  /**
   * Switches network smart queuing on or off. Set locally first, same as
   * `setGpuMode` - a refusal (no `tc`, no default-route interface, or a
   * kernel with neither `cake` nor `fq_codel`) surfaces through
   * `lastError` rather than reverting the toggle: `syncFromDaemon` is what
   * corrects it against reality on the next read.
   */
  async setNetworkMode(mode: NetworkMode) {
    this.set("networkMode", mode);
    try {
      this.network = await daemon.setNetworkMode(mode);
      this.lastError = null;
    } catch (e) {
      this.lastError = errorText(e);
    }
  }

  /**
   * Tunes the current mode's power envelope. Debounced like the fan
   * controls - these are sliders, and each change is a socket round trip
   * that re-applies the profile to the CPU.
   */
  setPowerTuning(tuning: { mode?: PowerMode; pl1W?: number; pl2W?: number; turbo?: boolean }) {
    // The local mirror is only ever the *current* mode's envelope - it is
    // what the rest of the UI reads for "the watts right now". Tuning a
    // mode the machine is not in changes a stored profile and nothing
    // else, so copying it here would show numbers nothing is applying.
    const forCurrentMode = tuning.mode === undefined || tuning.mode === this.state.powerMode;
    if (forCurrentMode) {
      if (tuning.pl1W !== undefined) this.set("pl1", Math.round(tuning.pl1W));
      if (tuning.pl2W !== undefined) this.set("pl2", Math.round(tuning.pl2W));
    }
    if (this.powerTuningTimer !== null) clearTimeout(this.powerTuningTimer);
    this.powerTuningTimer = setTimeout(() => {
      this.powerTuningTimer = null;
      void (async () => {
        try {
          this.power = await daemon.setPowerTuning(tuning);
          this.lastError = null;
        } catch (e) {
          this.lastError = errorText(e);
        }
      })();
    }, FAN_PUSH_DEBOUNCE_MS);
  }

  /** Asks the daemon to put the fans back where they were after a reboot. */
  async setFanRestoreOnStart(enabled: boolean) {
    await this.pushFan(() => daemon.setFanRestoreOnStart(enabled));
  }

  async setKeepDriverFloor(enabled: boolean) {
    await this.pushFan(() => daemon.setKeepDriverFloor(enabled));
  }

  async setThermalSafetyChecker(enabled: boolean) {
    await this.pushFan(() => daemon.setThermalSafetyChecker(enabled));
  }

  async setSensorFailureAction(action: FanSensorFailureAction) {
    await this.pushFan(() => daemon.setSensorFailureAction(action));
  }

  /**
   * The daemon's own view of the fans, from the telemetry poll. It is the
   * authority on what is actually in force - a machine that cannot do the
   * mode the UI is showing corrects it here rather than leaving a button
   * lit that nothing is honouring. Deliberately not saved to disk: this is
   * an observation, and the daemon persists its own mode.
   */
  observeFan(status: FanStatus) {
    this.fan = status;
    if (status.driverInstalled && status.mode !== this.state.fanMode) {
      this.state = { ...this.state, fanMode: status.mode };
    }
    if (status.referenceSensor && status.referenceSensor !== this.state.fanReferenceSensor) {
      this.state = { ...this.state, fanReferenceSensor: status.referenceSensor };
    }
  }

  private async pushFan(send: () => Promise<FanStatus>) {
    try {
      this.fan = await send();
      // The daemon is the authority on which mode is actually in force: a
      // machine that cannot do manual says so here rather than leaving the
      // UI showing a mode nothing is honouring.
      this.state = { ...this.state, fanMode: this.fan.mode };
      this.lastError = this.fan.error ? tm(this.fan.error) : null;
    } catch (e) {
      this.lastError = errorText(e);
    }
  }

  /**
   * Same, but coalesced: a slider drag or a dragged curve point fires on
   * every pixel, and each of these is a socket round trip. `delayMs`
   * defaults to a drag's settle time; a curve edit passes a longer one.
   */
  private pushFanSoon(
    send: () => Promise<FanStatus>,
    delayMs = FAN_PUSH_DEBOUNCE_MS,
    key = "",
  ) {
    if (this.fanPushTimer !== null) clearTimeout(this.fanPushTimer);
    // An edit to the other fan is a different write, not a newer one.
    if (this.pendingFanPush && this.pendingFanPushKey !== key) {
      void this.pushFan(this.pendingFanPush);
    }
    this.pendingFanPushKey = key;
    this.pendingFanPush = send;
    this.fanPushTimer = setTimeout(() => {
      this.fanPushTimer = null;
      this.pendingFanPush = null;
      void this.pushFan(send);
    }, delayMs);
  }

  /** Writes immediately, e.g. before the window closes. Also sends any
   *  debounced fan write still waiting, so a curve edit made in the last
   *  few seconds is not lost from the daemon. */
  flush() {
    if (this.fanPushTimer !== null) {
      clearTimeout(this.fanPushTimer);
      this.fanPushTimer = null;
    }
    if (this.pendingFanPush) {
      const send = this.pendingFanPush;
      this.pendingFanPush = null;
      void this.pushFan(send);
    }
    return this.disk.flush();
  }

  private save() {
    this.disk.save(this.state);
  }
}

export const hardware = new HardwareStore();

/** Fan percentage the current curve asks for at `tempC` (linear between points). */
export function curveValueAt(curve: CurvePoint[], tempC: number): number {
  if (curve.length === 0) return 0;
  const sorted = [...curve].sort((a, b) => a.tempC - b.tempC);
  if (tempC <= sorted[0].tempC) return sorted[0].percent;
  const last = sorted[sorted.length - 1];
  if (tempC >= last.tempC) return last.percent;

  for (let i = 0; i < sorted.length - 1; i++) {
    const a = sorted[i];
    const b = sorted[i + 1];
    if (tempC >= a.tempC && tempC <= b.tempC) {
      const ratio = (tempC - a.tempC) / (b.tempC - a.tempC);
      return a.percent + ratio * (b.percent - a.percent);
    }
  }
  return last.percent;
}
