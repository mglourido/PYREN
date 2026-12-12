# Changelog

All notable changes to Pyren are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

While Pyren is pre-1.0, minor versions may still make breaking changes to
the IPC protocol and on-disk config.

This file starts at 0.4.1. Earlier history is in the git log.

## [Unreleased]

### Added

- **The performance page says when the firmware profile is skipped.** With
  the GPU in integrated-only mode, the laptop's firmware refuses its own
  power profile. The page now shows a note about it, with a button that
  switches the GPU to hybrid and a reminder that this needs a sign-out or
  a reboot. `power.getState` and `power.setMode` report it as
  `firmwareBlockedByGpu`.
- **The daemon's systemd unit is hardened as far as the daemon allows.**
  `NoNewPrivileges`, `LockPersonality`, `RestrictRealtime`,
  `RestrictSUIDSGID`, `ProtectHostname`, `ProtectClock`,
  `SystemCallArchitectures=native` and `RestrictAddressFamilies` for the
  four families it uses. The directives the daemon cannot live with
  (kernel tunables, modules and log, cgroups, system and home, private
  tmp, `MemoryDenyWriteExecute`) stay off, and the unit's source says why.

### Fixed

- **Per-process networking works again.** The programs were attached with
  `BPF_F_ALLOW_MULTI`, which the kernel refuses when a link is created, so
  every start logged `bpf_link_create failed: Invalid argument` and the
  per-process table stayed empty. The attach now passes no flags (a cgroup
  link already allows several programs), and an attach that fails names
  the program it failed on.
- **Automatic power switching works with the GPU in integrated-only mode.**
  The firmware refuses every profile there, and when nothing else changed
  the daemon counted the switch as refused, so no mode, chosen by hand or
  by the supervisor, was ever adopted and the fan curve of the new mode
  never followed. A mode is now adopted when only the firmware profile is
  blocked by the GPU, and the start-up log says so as information instead
  of a warning.
- **Journal priorities are real.** Every line reached the journal at the
  same priority, so `journalctl -p warning` found nothing. Lines now carry
  their level when the journal is on the other end, are written in one
  call, and a failed write no longer panics. A refused restore of the
  saved mode at start-up gives a reason instead of ending in a bare colon,
  and per-process networking being unavailable is logged as a warning.

### Changed

- **The power supervisor reads the battery and the adapter only when the
  kernel reports a change.** Reading them goes through ACPI and sleeps on
  the embedded controller, and the supervisor did it every ten seconds. It
  now listens for `power_supply` uevents, ignores the battery's own
  once-a-second updates while charging, and re-reads at least every 60
  seconds. A switch the firmware refuses is no longer retried by starting
  the OS power managers on every pass. The sample count that confirms a
  switch means what it did.

## [0.4.1] — 2026-12-12

### Fixed

- **A mode the daemon refuses no longer stays selected in the app.** The
  power mode was shown as chosen before the daemon answered, and a refusal
  left the wrong one on screen. The previous mode is put back, unless a
  later click already changed the selection. An unreachable daemon still
  keeps the local choice, as every other write does.
- **Modes take effect when integrated-only blocks the firmware.** Some HP
  firmware refuses every platform profile with `EINVAL` while the GPU is
  in integrated-only mode. The apply rolled back the OS profile and
  skipped the CPU limits, so no mode had any effect. It now leaves the
  firmware profile as it is and still applies the OS profile, the energy
  hint, the package limits and turbo. Any other firmware refusal still
  rolls the mode back.

### Changed

- **Lower background cost in the app.** Tauri runs on two async workers
  instead of one per CPU (16 on a 16-thread laptop); the lighting preview
  clock runs only while an effect is selected, instead of waking the
  webview 60 times a second to draw nothing; and live telemetry (system
  metrics, the process table, the history) pauses while the window is
  hidden in the tray or minimised. The fan status keeps polling every 15
  seconds, so the daemon-down notification and the fan-floor bell still
  work.
- **The daemon's malloc arenas are capped.** The unit sets
  `MALLOC_ARENA_MAX=2`: the daemon runs about a dozen mostly idle threads,
  and glibc no longer gives each one an arena of its own, so freed pages
  stop lingering in the resident set.

[Unreleased]: https://github.com/mglourido/PYREN/compare/v0.4.1...HEAD
[0.4.1]: https://github.com/mglourido/PYREN/releases/tag/v0.4.1
