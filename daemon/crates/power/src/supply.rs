//! Mains/battery state, from `/sys/class/power_supply`.

use std::fs;
use std::time::{Duration, Instant};

use serde::Serialize;

const POWER_SUPPLY: &str = "/sys/class/power_supply";

/// The power-supply class, or a fixture standing in for it
/// (`PYREN_POWER_SUPPLY`): a boot-time restore depends on whether the
/// machine is on battery, and a test must not depend on whether the
/// developer's laptop happens to be plugged in.
fn power_supply_root() -> std::path::PathBuf {
    std::env::var_os("PYREN_POWER_SUPPLY")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(POWER_SUPPLY))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PowerSupplyState {
    /// `None` on machines with no battery at all (desktops), which is not
    /// the same as "on battery" and must not be treated as such.
    pub on_battery: Option<bool>,
    pub battery_percent: Option<f64>,
    pub battery_status: Option<String>,
    pub has_battery: bool,
}

impl PowerSupplyState {
    pub fn read() -> Self {
        Self::read_with_mains().0
    }

    /// The state, and whether an adapter reading went into it. Without one
    /// "on battery" is judged by the battery's own status, which changes
    /// without any adapter event to say so - see [`SupplyCache`].
    fn read_with_mains() -> (Self, bool) {
        let Ok(entries) = fs::read_dir(power_supply_root()) else {
            let none = Self {
                on_battery: None,
                battery_percent: None,
                battery_status: None,
                has_battery: false,
            };
            return (none, false);
        };

        let mut mains_online: Option<bool> = None;
        let mut battery_percent = None;
        let mut battery_status = None;
        let mut has_battery = false;

        for entry in entries.filter_map(|e| e.ok()) {
            let dir = entry.path();
            let kind = read_trimmed(&dir, "type").unwrap_or_default();

            // Peripherals (wireless mice, keyboards, headsets) also register
            // as batteries here. `scope=Device` is what distinguishes them
            // from the machine's own battery - without this check a
            // discharging mouse looks like a laptop running on battery.
            if read_trimmed(&dir, "scope").as_deref() == Some("Device") {
                continue;
            }

            match kind.as_str() {
                "Mains" | "USB" | "USB_PD_DRP" => {
                    let online = read_trimmed(&dir, "online").as_deref() == Some("1");
                    // Any online adapter counts as on-mains.
                    mains_online = Some(mains_online.unwrap_or(false) || online);
                }
                "Battery" => {
                    has_battery = true;
                    battery_percent = battery_percent
                        .or_else(|| read_trimmed(&dir, "capacity")?.parse::<f64>().ok());
                    battery_status = battery_status.or_else(|| read_trimmed(&dir, "status"));
                }
                _ => {}
            }
        }

        // A machine with no battery is never "on battery"; one with a
        // battery but no adapter reading is judged by the battery's own
        // status, which is the only signal left.
        let on_battery = match (has_battery, mains_online) {
            (false, _) => None,
            (true, Some(online)) => Some(!online),
            (true, None) => battery_status.as_deref().map(|s| s == "Discharging"),
        };

        let state = Self {
            on_battery,
            battery_percent,
            battery_status,
            has_battery,
        };
        (state, mains_online.is_some())
    }
}

fn read_trimmed(dir: &std::path::Path, name: &str) -> Option<String> {
    let value = fs::read_to_string(dir.join(name)).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// The longest a held reading is trusted without the kernel having
/// announced a change. A battery driver that moves its level without a
/// uevent is read again at least this often.
pub(crate) const MAX_AGE: Duration = Duration::from_secs(60);

/// A reading held between supervisor passes, so the slow ACPI reads happen
/// when the supply changed and not on every tick.
///
/// Only trusted when something is listening for changes (`listening`);
/// otherwise every call reads, which is how the supervisor behaved before.
pub(crate) struct SupplyCache {
    listening: bool,
    held: Option<(PowerSupplyState, Instant)>,
    /// Whether the held reading had an adapter in it. One that did not is
    /// judged by the battery's status, which no adapter event announces.
    held_has_mains: bool,
}

impl SupplyCache {
    pub(crate) fn new(listening: bool) -> Self {
        Self {
            listening,
            held: None,
            held_has_mains: false,
        }
    }

    /// The kernel said the supply changed: read it again next time.
    pub(crate) fn invalidate(&mut self) {
        self.held = None;
    }

    pub(crate) fn read(&mut self) -> PowerSupplyState {
        if self.listening && self.held_has_mains {
            if let Some((state, at)) = &self.held {
                if at.elapsed() < MAX_AGE {
                    return state.clone();
                }
            }
        }
        let (state, has_mains) = PowerSupplyState::read_with_mains();
        self.held = Some((state.clone(), Instant::now()));
        self.held_has_mains = has_mains;
        state
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn a_deaf_cache_always_reads() {
        let mut cache = SupplyCache::new(false);
        cache.read();
        let first = cache.held.as_ref().unwrap().1;
        std::thread::sleep(Duration::from_millis(5));
        cache.read();
        assert!(cache.held.as_ref().unwrap().1 > first);
    }

    fn fixture() -> PowerSupplyState {
        PowerSupplyState {
            on_battery: Some(true),
            battery_percent: Some(50.0),
            battery_status: Some("Discharging".into()),
            has_battery: true,
        }
    }

    /// A cache already holding `fixture()`, as if read `age` ago.
    fn holding(has_mains: bool, age: Duration) -> SupplyCache {
        let mut cache = SupplyCache::new(true);
        cache.held = Some((fixture(), Instant::now() - age));
        cache.held_has_mains = has_mains;
        cache
    }

    #[test]
    fn a_listening_cache_serves_a_fresh_reading_without_reading() {
        let mut cache = holding(true, Duration::from_secs(1));
        let at = cache.held.as_ref().unwrap().1;
        let state = cache.read();
        assert_eq!(state.battery_percent, Some(50.0), "it read the machine instead");
        assert_eq!(cache.held.as_ref().unwrap().1, at);
    }

    #[test]
    fn a_change_or_old_age_means_reading_again() {
        let mut invalidated = holding(true, Duration::from_secs(1));
        invalidated.invalidate();
        assert!(invalidated.held.is_none());
        invalidated.read();
        assert!(invalidated.held.is_some());

        let mut old = holding(true, MAX_AGE + Duration::from_secs(1));
        let at = old.held.as_ref().unwrap().1;
        old.read();
        assert!(old.held.as_ref().unwrap().1 > at, "an old reading was trusted");
    }

    #[test]
    fn a_reading_without_an_adapter_is_never_trusted() {
        // "On battery" then comes from the battery's own status, which
        // changes with no adapter event to announce it.
        let mut cache = holding(false, Duration::from_secs(1));
        let at = cache.held.as_ref().unwrap().1;
        cache.read();
        assert!(cache.held.as_ref().unwrap().1 > at);
    }
}
