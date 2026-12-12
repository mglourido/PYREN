//! Hearing that the power supply changed, instead of asking every tick.
//!
//! Reading the adapter's `online` and the battery's `capacity` goes through
//! ACPI to the embedded controller: about a millisecond each, and the
//! thread sleeps while it waits. Doing that every supervisor pass for a
//! state that changes a few times a day is most of what that pass costs.
//!
//! The kernel announces a change on the uevent socket, where the adapter
//! being plugged in or out, and the battery changing level or status, show
//! up as `SUBSYSTEM=power_supply`. This listens for those (the adapter's,
//! not the battery's, which chatter while charging), and the
//! supervisor re-reads the supply only after one (or after
//! [`crate::supply::MAX_AGE`], for a battery that changes level without
//! saying so).
//!
//! It takes the kernel's own broadcast (netlink group 1), not udev's, so it
//! works without udev running and sees the event as the driver raises it.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

/// A bound uevent socket.
pub(crate) struct SupplyEvents(OwnedFd);

impl SupplyEvents {
    /// `None` where the socket cannot be had (no netlink, a sandbox that
    /// forbids it); the supervisor then reads the supply on every pass, as
    /// it did before this existed.
    pub(crate) fn open() -> Option<Self> {
        // SAFETY: no pointers; the fd is owned from here on.
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                libc::NETLINK_KOBJECT_UEVENT,
            )
        };
        if fd < 0 {
            return None;
        }
        // SAFETY: socket returned a fresh fd nobody else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };

        // SAFETY: an all-zero sockaddr_nl is valid; the fields set are
        // the whole of what bind reads.
        let mut address: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        address.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        address.nl_groups = 1; // the kernel's own events
        // SAFETY: `address` is valid for the length passed.
        let bound = unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&raw const address).cast(),
                std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        (bound == 0).then_some(Self(fd))
    }

    /// Sleeps for `timeout`, and says whether a power-supply change was
    /// announced meanwhile. It always waits the whole time: an early return
    /// would make the supervisor sample more often than its interval, and
    /// the switcher counts passes, not seconds.
    pub(crate) fn wait(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut changed = false;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return changed;
            }
            let mut watched = libc::pollfd {
                fd: self.0.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let millis = left.as_millis().saturating_add(1).min(i32::MAX as u128) as i32;
            // SAFETY: one valid pollfd, count 1.
            let ready = unsafe { libc::poll(&mut watched, 1, millis) };
            if ready > 0 {
                changed |= self.drain();
            }
            // 0 is the timeout; negative is EINTR. Either way the deadline
            // above decides whether to go round again.
        }
    }

    /// Reads every pending message; true if one was about a power supply.
    fn drain(&self) -> bool {
        let mut buffer = [0u8; 8192];
        let mut about_supply = false;
        loop {
            // SAFETY: the buffer is valid for its length; the socket is
            // non-blocking, so this ends at EAGAIN.
            let read = unsafe {
                libc::recv(self.0.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len(), 0)
            };
            if read <= 0 {
                return about_supply;
            }
            about_supply |= is_power_supply(&buffer[..read as usize]);
        }
    }
}

/// A kernel uevent is `action@devpath`, then NUL-separated `KEY=value`
/// pairs.
///
/// Only a change to something that is *not* the battery counts: the
/// adapter or a USB-C source being plugged or unplugged is what moves
/// "on battery". The battery itself reports a change about once a second
/// while it charges (the controller's rate moves), and treating each as
/// news would re-read the supply on every pass - the very cost this avoids.
/// The battery's level is covered by [`crate::supply::MAX_AGE`] instead.
fn is_power_supply(message: &[u8]) -> bool {
    let mut about_supply = false;
    for field in message.split(|b| *b == 0) {
        match field {
            b"SUBSYSTEM=power_supply" => about_supply = true,
            b"POWER_SUPPLY_TYPE=Battery" => return false,
            _ => {}
        }
    }
    about_supply
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_power_supply_event_is_recognised() {
        let message = b"change@/devices/LNXSYSTM:00/ACPI0003:00/power_supply/ADP1\0ACTION=change\0SUBSYSTEM=power_supply\0POWER_SUPPLY_ONLINE=0\0";
        assert!(is_power_supply(message));
    }

    #[test]
    fn the_battery_reporting_its_rate_is_not_news() {
        let message = b"change@/devices/LNXSYSTM:00/PNP0C0A:00/power_supply/BAT0\0ACTION=change\0SUBSYSTEM=power_supply\0POWER_SUPPLY_TYPE=Battery\0POWER_SUPPLY_STATUS=Charging\0";
        assert!(!is_power_supply(message));
    }

    #[test]
    fn other_subsystems_are_not() {
        let message = b"add@/devices/pci0000:00/usb1\0ACTION=add\0SUBSYSTEM=usb\0";
        assert!(!is_power_supply(message));
    }

    #[test]
    fn a_value_that_merely_contains_the_name_is_not() {
        let message = b"change@/x\0SUBSYSTEM=power_supply_extra\0DEVNAME=SUBSYSTEM=power_supply\0";
        assert!(!is_power_supply(message));
    }

    #[test]
    fn waiting_with_nothing_to_hear_waits_the_whole_time_and_says_no() {
        let Some(events) = SupplyEvents::open() else {
            return; // no netlink here; nothing to test
        };
        let started = Instant::now();
        // Quiet for 50 ms is the rule on a desktop, not a guarantee; only
        // the elapsed time is asserted.
        let _ = events.wait(Duration::from_millis(50));
        assert!(started.elapsed() >= Duration::from_millis(50));
    }
}
