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
        let Ok(entries) = fs::read_dir(power_supply_root()) else {
            return Self {
                on_battery: None,
                battery_percent: None,
                battery_status: None,
                has_battery: false,
            };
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

        Self {
            on_battery,
            battery_percent,
            battery_status,
            has_battery,
        }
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
}

impl SupplyCache {
    pub(crate) fn new(listening: bool) -> Self {
        Self {
            listening,
            held: None,
        }
    }

    /// The kernel said the supply changed: read it again next time.
    pub(crate) fn invalidate(&mut self) {
        self.held = None;
    }

    pub(crate) fn read(&mut self) -> PowerSupplyState {
        if self.listening {
            if let Some((state, at)) = &self.held {
                if at.elapsed() < MAX_AGE {
                    return state.clone();
                }
            }
        }
        let state = PowerSupplyState::read();
        self.held = Some((state.clone(), Instant::now()));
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

    #[test]
    fn a_listening_cache_holds_until_told_or_old() {
        let mut cache = SupplyCache::new(true);
        cache.read();
        let first = cache.held.as_ref().unwrap().1;
        std::thread::sleep(Duration::from_millis(5));
        cache.read();
        assert_eq!(cache.held.as_ref().unwrap().1, first, "re-read without cause");

        cache.invalidate();
        cache.read();
        assert!(cache.held.as_ref().unwrap().1 > first, "not re-read after a change");

        let (state, _) = cache.held.take().unwrap();
        cache.held = Some((state, Instant::now() - MAX_AGE - Duration::from_secs(1)));
        let stale = cache.held.as_ref().unwrap().1;
        cache.read();
        assert!(cache.held.as_ref().unwrap().1 > stale, "an old reading was trusted");
    }
}
