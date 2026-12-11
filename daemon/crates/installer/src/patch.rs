//! Patching the driver's C source before it is built.
//!
//! Ported from `_patch_driver_source` in the Python original. It is plain
//! text substitution rather than a diff, and it always works from a
//! pristine `hp-wmi.c.orig` snapshot so re-running never patches an
//! already-patched file.
//!
//! These are pure string functions on purpose: this is the one part of the
//! installer whose correctness can be checked without a kernel, a build
//! toolchain, or HP hardware.

use std::fs;
use std::path::Path;

use serde::Serialize;

/// Fan-ceiling constants the driver falls back to when its hardware query
/// returns nothing. Values are in hundreds of RPM (`60` means 6000 rpm).
///
/// Note this does **not** match the source project's own documentation,
/// which describes a single `OMEN_MAX_RPM`. The shipped `hp-wmi.c` splits
/// it per fan, and the source is what gets compiled - patching by the
/// documented name silently does nothing and leaves an uncalibrated
/// ceiling. The legacy name is still tried as a fallback so older driver
/// checkouts keep working.
const CPU_MAX_RPM_DEFINE: &str = "#define OMEN_CPU_MAX_RPM";
const GPU_MAX_RPM_DEFINE: &str = "#define OMEN_GPU_MAX_RPM";
const LEGACY_MAX_RPM_DEFINE: &str = "#define OMEN_MAX_RPM";

/// Where the runtime override is spliced in, and where it is called from.
///
/// The `#define`s above are the driver's *last* fallback: it asks the
/// firmware for a ceiling first, and on a board that answers - which is
/// most of them, once the board is in `hp_wmi_feature_boards` - a patched
/// constant is overwritten during probe and the measured value is silently
/// discarded. Measured on board 8D2F: the fan table reports 5200 and the
/// patched `#define` never reached `priv`.
///
/// So the measurement is applied *after* those queries instead, from a
/// module parameter. That also makes it a value that can be changed
/// without rebuilding anything - a reload is enough - and one that
/// survives a DKMS rebuild, because it lives in `/etc/modprobe.d` rather
/// than in the source.
const PARAM_ANCHOR: &str = "#define OMEN_GPU_MAX_RPM";
const PARAM_CALL_ANCHOR: &str =
    "\tret = hp_wmi_setup_fan_settings(priv);\n\tif (ret)\n\t\treturn ret;\n";

/// The module parameters' names, which `/etc/modprobe.d` has to agree with.
pub const CPU_RPM_PARAM: &str = "cpu_max_rpm_measured";
pub const GPU_RPM_PARAM: &str = "gpu_max_rpm_measured";

const PARAM_SOURCE: &str = r#"
/*
 * Pyren: the fan ceilings as *measured* on this machine, in hundreds of
 * RPM. Zero means no measurement has been taken, and the driver's own
 * answer is left alone.
 *
 * Applied after the firmware queries in hp_wmi_setup_fan_settings, not
 * instead of the fallback #defines above: a ceiling the firmware merely
 * claims is not evidence about the fan actually fitted, and on boards that
 * answer that query the #defines never survive probe.
 */
static u8 cpu_max_rpm_measured;
static u8 gpu_max_rpm_measured;
module_param(cpu_max_rpm_measured, byte, 0444);
MODULE_PARM_DESC(cpu_max_rpm_measured,
		 "Measured CPU fan ceiling, in hundreds of RPM (0: use the firmware's)");
module_param(gpu_max_rpm_measured, byte, 0444);
MODULE_PARM_DESC(gpu_max_rpm_measured,
		 "Measured GPU fan ceiling, in hundreds of RPM (0: use the firmware's)");

static void hp_wmi_apply_measured_max_rpm(struct hp_wmi_hwmon_priv *priv)
{
	if (cpu_max_rpm_measured)
		priv->cpu_max_rpm = cpu_max_rpm_measured;
	if (gpu_max_rpm_measured)
		priv->gpu_max_rpm = gpu_max_rpm_measured;
}
"#;

/// The clamp every manual speed passes through, as upstream has it.
///
/// `priv->min_rpm` is the slowest entry of the firmware's fan table - the
/// bottom of its *automatic* curve, not the slowest the fans can turn.
/// Measured on board 8D2F with this clamp removed: the fans hold every
/// speed down to 600 rpm exactly, and only stall below ~500. The table
/// says 1800.
const MIN_RPM_CLAMP: &str = "rpm = clamp_val(rpm, priv->min_rpm, max_rpm);";
const MIN_RPM_CLAMP_PATCHED: &str = "rpm = clamp_val(rpm, hp_wmi_min_rpm(priv, max_rpm), max_rpm);";

/// Module parameters the daemon reads and writes to set the fans' floor.
pub const MIN_RPM_TABLE_PARAM: &str = "min_rpm_table";
pub const MIN_RPM_OVERRIDE_PARAM: &str = "min_rpm_override";

const MIN_RPM_SOURCE: &str = r#"
/*
 * Pyren: the slowest speed a manual write may command.
 *
 * min_rpm_table reports the fan table's slowest entry, which is the floor
 * the upstream driver enforces. min_rpm_override replaces it when
 * non-zero, and is writable at runtime so the choice between the two
 * needs no reload. Both in hundreds of RPM. The override still clamps:
 * below the fans' own minimum they stall and restart in a loop, and no
 * writer should be able to ask for that.
 */
static u8 min_rpm_table;
module_param(min_rpm_table, byte, 0444);
MODULE_PARM_DESC(min_rpm_table,
		 "Slowest entry of the firmware's fan table, in hundreds of RPM (report only)");
static u8 min_rpm_override;
module_param(min_rpm_override, byte, 0644);
MODULE_PARM_DESC(min_rpm_override,
		 "Slowest manual fan speed, in hundreds of RPM (0: the fan table's)");

static void hp_wmi_record_min_rpm(struct hp_wmi_hwmon_priv *priv)
{
	min_rpm_table = priv->min_rpm;
}

static u8 hp_wmi_min_rpm(struct hp_wmi_hwmon_priv *priv, u8 max_rpm)
{
	u8 override = READ_ONCE(min_rpm_override);

	return min_t(u8, override ? override : priv->min_rpm, max_rpm);
}
"#;

/// The driver's two PWM <-> RPM conversions, exactly as upstream has them.
///
/// Both truncate, and a manual write runs through three of them - pwm to
/// rpm to clamp it, rpm to pwm to store it, pwm to rpm again to send it -
/// so every setting but full speed reached the firmware one step (100 rpm)
/// below what was asked. Measured on board 8D2F: `pwm1 = 128` of a 5300
/// rpm fan sent 2500 rather than 2700, and the table's slowest entry of
/// 1800 went out as 1700.
const RPM_CONVERSION_ORIGINAL: &str = "static inline u8 rpm_to_pwm(u8 rpm, u8 max_rpm)
{
\treturn fixp_linear_interpolate(0, 0, max_rpm, U8_MAX, clamp_val(rpm, 0, max_rpm));
}

static inline u8 pwm_to_rpm(u8 pwm, u8 max_rpm)
{
\treturn fixp_linear_interpolate(0, 0, U8_MAX, max_rpm, clamp_val(pwm, 0, U8_MAX));
}
";

/// Rounded instead. With `max_rpm` under 255 a stored pwm is always within
/// half a step of the rpm it came from, so the round trip is exact.
const RPM_CONVERSION_ROUNDED: &str = "/*
 * Pyren: rounded rather than truncated. A manual write converts
 * pwm -> rpm -> pwm -> rpm on its way to the firmware, and truncating at
 * each step sent one step (100 rpm) below the speed asked for.
 */
static inline u8 rpm_to_pwm(u8 rpm, u8 max_rpm)
{
\tif (!max_rpm)
\t\treturn 0;
\treturn DIV_ROUND_CLOSEST((unsigned int)clamp_val(rpm, 0, max_rpm) * U8_MAX, max_rpm);
}

static inline u8 pwm_to_rpm(u8 pwm, u8 max_rpm)
{
\treturn DIV_ROUND_CLOSEST((unsigned int)pwm * max_rpm, U8_MAX);
}
";

/// The OMEN branch of `thermal_profile_setup` as upstream ships it: the
/// initial write that re-syncs the firmware with its own profile is fatal.
///
/// On board 8D2F (BIOS F.13, GPU MUX in integrated-only mode) the firmware
/// answers that write with `HPWMI_RET_INVALID_PARAMETERS`: its WMI method
/// reads `\_SB.NPCF.DBAC`, the NVIDIA power controller's device, which is
/// absent while the dGPU is off, and aborts with `AE_NOT_FOUND`. Every
/// later profile write fails the same way, on mains or battery. The setup
/// then returns `-EINVAL`, and the probe ignores the error - so the machine
/// has no `/sys/firmware/acpi/platform_profile` at all for the rest of the boot,
/// even once the charger is plugged in, and nothing in the log says why.
/// Traced with `ftrace` on 2026-12-11: `platform_profile_omen_set_ec` →
/// `hp_wmi_perform_query` ret `0x5` → `-22`.
const OMEN_PROFILE_SYNC_ORIGINAL: &str = "\t\t/*
\t\t * call thermal profile write command to ensure that the
\t\t * firmware correctly sets the OEM variables
\t\t */
\t\terr = platform_profile_omen_set_ec(active_platform_profile);
\t\tif (err < 0)
\t\t\treturn err;

\t\tops = &platform_profile_omen_ops;
";

/// The same write, no longer fatal. The profile it would have re-applied
/// is the one the EC already reports, so a refusal costs nothing but the
/// re-sync; the handler is registered and later writes get their own
/// answer from the firmware.
const OMEN_PROFILE_SYNC_TOLERANT: &str = "\t\t/*
\t\t * call thermal profile write command to ensure that the
\t\t * firmware correctly sets the OEM variables
\t\t *
\t\t * Pyren: not fatal. Some firmware refuses this write while the
\t\t * discrete GPU is switched off (HPWMI_RET_INVALID_PARAMETERS), and
\t\t * failing here left the machine without a platform profile for the
\t\t * whole boot.
\t\t */
\t\terr = platform_profile_omen_set_ec(active_platform_profile);
\t\tif (err < 0)
\t\t\tpr_warn(\"initial thermal profile write refused (%d); registering anyway\\n\", err);

\t\tops = &platform_profile_omen_ops;
";

#[derive(Debug, thiserror::Error)]
pub enum PatchError {
    #[error("io error on {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("could not find `{0}` in the driver source; it may have changed shape upstream")]
    AnchorMissing(String),
    #[error(
        "{0:?} is not a board id: expected 1 to 16 ASCII letters or digits, like the 8D2F \
         in /sys/class/dmi/id/board_name"
    )]
    InvalidBoardName(String),
}

/// Longest board id accepted. HP's are four hex digits; the headroom is for
/// other vendors' DMI names, not for anything that needs punctuation.
pub const MAX_BOARD_NAME_LEN: usize = 16;

/// Refuses anything that is not plainly a DMI board id.
///
/// The name is pasted between double quotes in `hp-wmi.c`, which is then
/// compiled into a kernel module and loaded as root. A quote, backslash or
/// newline in it would let whoever sent it write C of their choosing into
/// the kernel, so the only safe answer is an allow-list that cannot close
/// a string literal: every id in the driver's tables is alphanumeric.
pub fn validate_board_name(board_name: &str) -> Result<(), PatchError> {
    let plausible = !board_name.is_empty()
        && board_name.len() <= MAX_BOARD_NAME_LEN
        && board_name.bytes().all(|b| b.is_ascii_alphanumeric());
    if plausible {
        Ok(())
    } else {
        Err(PatchError::InvalidBoardName(board_name.to_string()))
    }
}

/// The board-parameter variants `hp_wmi_feature_boards` entries point at.
///
/// They differ in which EC offset holds the current thermal profile, so
/// picking the wrong one gives a driver that loads and then misreads the
/// hardware - this is the choice a user has to make deliberately when
/// enabling an untested board.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BoardParams {
    VictusS,
    OmenV1,
    OmenV1Legacy,
    OmenV1NoEc,
}

impl BoardParams {
    fn symbol(self) -> &'static str {
        match self {
            Self::VictusS => "victus_s_board_params",
            Self::OmenV1 => "omen_v1_board_params",
            Self::OmenV1Legacy => "omen_v1_legacy_board_params",
            Self::OmenV1NoEc => "omen_v1_no_ec_board_params",
        }
    }
}

/// Which table in `hp-wmi.c` an untested board should be added to.
///
/// The source project's documentation describes a
/// `victus_s_thermal_profile_boards` array; the shipped driver has no such
/// symbol. The real equivalent is the `hp_wmi_feature_boards` DMI table,
/// whose entries also select a [`BoardParams`] variant. Following the docs
/// here would produce an installer that always fails to patch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", tag = "table", content = "params")]
pub enum BoardTable {
    /// `omen_thermal_profile_boards[]`
    OmenThermalProfile,
    /// `omen_thermal_profile_force_v0_boards[]`
    OmenForceV0,
    /// `omen_timed_thermal_profile_boards[]`
    OmenTimed,
    /// `victus_thermal_profile_boards[]`
    VictusThermalProfile,
    /// `hp_wmi_feature_boards[]`, a `dmi_system_id` table.
    Features(BoardParams),
}

impl BoardTable {
    /// Name of the C array the board id has to be inserted into.
    pub fn array_name(self) -> &'static str {
        match self {
            Self::OmenThermalProfile => "omen_thermal_profile_boards",
            Self::OmenForceV0 => "omen_thermal_profile_force_v0_boards",
            Self::OmenTimed => "omen_timed_thermal_profile_boards",
            Self::VictusThermalProfile => "victus_thermal_profile_boards",
            Self::Features(_) => "hp_wmi_feature_boards",
        }
    }

    /// The C source of one entry for this table.
    fn entry_for(self, board_name: &str) -> String {
        match self {
            Self::Features(params) => format!(
                "\t{{\n\t\t.matches = {{DMI_MATCH(DMI_BOARD_NAME, \"{board_name}\")}},\n\
                 \t\t.driver_data = (void *)&{},\n\t}},\n",
                params.symbol()
            ),
            _ => format!("\t\"{board_name}\",\n"),
        }
    }

    /// Whether the table ends in an empty sentinel entry that must stay last.
    fn has_sentinel(self) -> bool {
        matches!(self, Self::Features(_))
    }
}

/// Calibrated fan ceilings, in RPM. Either may be left unset, in which
/// case the driver keeps its own fallback for that fan.
#[derive(Debug, Clone, Copy, Default)]
pub struct MaxRpm {
    pub cpu: Option<u32>,
    pub gpu: Option<u32>,
}

impl MaxRpm {
    pub fn is_empty(&self) -> bool {
        self.cpu.is_none() && self.gpu.is_none()
    }
}

/// Replaces the driver's fallback max-RPM constants with calibrated values.
///
/// The driver stores hundreds of RPM, so 6000 RPM is written as `60`.
/// Returns the patched source and a description of what was changed.
pub fn patch_max_rpm(source: &str, max_rpm: MaxRpm) -> Result<(String, Vec<String>), PatchError> {
    let mut patched = source.to_string();
    let mut applied = Vec::new();

    for (define, rpm) in [
        (CPU_MAX_RPM_DEFINE, max_rpm.cpu),
        (GPU_MAX_RPM_DEFINE, max_rpm.gpu),
    ] {
        let Some(rpm) = rpm else { continue };
        if let Some(updated) = replace_define_value(&patched, define, rpm / 100) {
            patched = updated;
            applied.push(format!("{define} = {} ({rpm} rpm)", rpm / 100));
        }
    }

    // Older driver checkouts have one shared constant instead of two.
    if applied.is_empty() {
        if let Some(rpm) = max_rpm.cpu.or(max_rpm.gpu) {
            if let Some(updated) = replace_define_value(&patched, LEGACY_MAX_RPM_DEFINE, rpm / 100)
            {
                patched = updated;
                applied.push(format!(
                    "{LEGACY_MAX_RPM_DEFINE} = {} ({rpm} rpm)",
                    rpm / 100
                ));
            }
        }
    }

    if applied.is_empty() && !max_rpm.is_empty() {
        // Never fail silently here: an unpatched ceiling means the fan
        // curve is calibrated against a number the driver doesn't use.
        return Err(PatchError::AnchorMissing(format!(
            "{CPU_MAX_RPM_DEFINE} / {GPU_MAX_RPM_DEFINE} / {LEGACY_MAX_RPM_DEFINE}"
        )));
    }

    Ok((patched, applied))
}

/// Splices the measured-ceiling module parameters into the driver.
///
/// Idempotent by inspection rather than by luck: the caller always starts
/// from the pristine `hp-wmi.c.orig`, and this checks anyway, so patching
/// a tree twice cannot produce two definitions of the same symbol.
pub fn add_measured_rpm_params(source: &str) -> Result<(String, Option<String>), PatchError> {
    if source.contains(CPU_RPM_PARAM) {
        return Ok((source.to_string(), None));
    }

    // After the #define block, so the parameters sit with the constants
    // they stand in for, and after `struct hp_wmi_hwmon_priv`, which the
    // apply function takes a pointer to.
    let define_start = find_define(source, PARAM_ANCHOR)
        .ok_or_else(|| PatchError::AnchorMissing(PARAM_ANCHOR.to_string()))?;
    let line_end = source[define_start..]
        .find('\n')
        .map(|i| define_start + i + 1)
        .unwrap_or(source.len());

    let call_anchor = PARAM_CALL_ANCHOR;
    if !source.contains(call_anchor) {
        return Err(PatchError::AnchorMissing(
            "the hp_wmi_setup_fan_settings call in hwmon init".to_string(),
        ));
    }

    let mut patched = String::with_capacity(source.len() + PARAM_SOURCE.len() + 64);
    patched.push_str(&source[..line_end]);
    patched.push_str(PARAM_SOURCE);
    patched.push_str(&source[line_end..]);
    let patched = patched.replacen(
        call_anchor,
        &format!("{call_anchor}\thp_wmi_apply_measured_max_rpm(priv);\n"),
        1,
    );

    Ok((
        patched,
        Some(format!(
            "{CPU_RPM_PARAM}/{GPU_RPM_PARAM} module parameters added"
        )),
    ))
}

/// Makes the manual-speed floor a runtime choice: reports the fan table's,
/// and lets the daemon replace it (see [`MIN_RPM_SOURCE`]).
pub fn add_min_rpm_params(source: &str) -> Result<(String, Option<String>), PatchError> {
    if source.contains(MIN_RPM_OVERRIDE_PARAM) {
        return Ok((source.to_string(), None));
    }
    let define_start = find_define(source, PARAM_ANCHOR)
        .ok_or_else(|| PatchError::AnchorMissing(PARAM_ANCHOR.to_string()))?;
    let line_end = source[define_start..]
        .find('\n')
        .map(|i| define_start + i + 1)
        .unwrap_or(source.len());
    if !source.contains(PARAM_CALL_ANCHOR) {
        return Err(PatchError::AnchorMissing(
            "the hp_wmi_setup_fan_settings call in hwmon init".to_string(),
        ));
    }
    if source.matches(MIN_RPM_CLAMP).count() != 1 {
        return Err(PatchError::AnchorMissing(MIN_RPM_CLAMP.to_string()));
    }

    let mut patched = String::with_capacity(source.len() + MIN_RPM_SOURCE.len() + 128);
    patched.push_str(&source[..line_end]);
    patched.push_str(MIN_RPM_SOURCE);
    patched.push_str(&source[line_end..]);
    // Recorded after the fan table has been read, which is inside the
    // setup call; the recorded value is what `priv` ended up with.
    let patched = patched
        .replacen(
            PARAM_CALL_ANCHOR,
            &format!("{PARAM_CALL_ANCHOR}\thp_wmi_record_min_rpm(priv);\n"),
            1,
        )
        .replacen(MIN_RPM_CLAMP, MIN_RPM_CLAMP_PATCHED, 1);

    Ok((
        patched,
        Some(format!(
            "{MIN_RPM_TABLE_PARAM}/{MIN_RPM_OVERRIDE_PARAM} module parameters added"
        )),
    ))
}

/// Swaps the driver's truncating PWM <-> RPM conversions for rounding ones.
/// See [`RPM_CONVERSION_ORIGINAL`] for what the truncation cost.
pub fn round_rpm_conversions(source: &str) -> Result<(String, Option<String>), PatchError> {
    if source.contains(RPM_CONVERSION_ROUNDED) {
        return Ok((source.to_string(), None));
    }
    if !source.contains(RPM_CONVERSION_ORIGINAL) {
        return Err(PatchError::AnchorMissing(
            "the rpm_to_pwm/pwm_to_rpm conversions".to_string(),
        ));
    }
    Ok((
        source.replacen(RPM_CONVERSION_ORIGINAL, RPM_CONVERSION_ROUNDED, 1),
        Some("pwm/rpm conversions rounded rather than truncated".to_string()),
    ))
}

/// Makes the OMEN profile setup survive a refused initial write. See
/// [`OMEN_PROFILE_SYNC_ORIGINAL`].
pub fn tolerate_refused_profile_sync(source: &str) -> Result<(String, Option<String>), PatchError> {
    if source.contains(OMEN_PROFILE_SYNC_TOLERANT) {
        return Ok((source.to_string(), None));
    }
    if source.matches(OMEN_PROFILE_SYNC_ORIGINAL).count() != 1 {
        return Err(PatchError::AnchorMissing(
            "the OMEN initial thermal profile write in thermal_profile_setup".to_string(),
        ));
    }
    Ok((
        source.replacen(OMEN_PROFILE_SYNC_ORIGINAL, OMEN_PROFILE_SYNC_TOLERANT, 1),
        Some(
            "a refused initial OMEN profile write no longer drops the platform profile".to_string(),
        ),
    ))
}

/// Rewrites the value of `#define <name> <value>`, keeping the rest of the
/// line. Returns `None` when the define isn't present.
fn replace_define_value(source: &str, define: &str, value: u32) -> Option<String> {
    let start = find_define(source, define)?;
    let line_end = source[start..]
        .find('\n')
        .map(|offset| start + offset)
        .unwrap_or(source.len());

    let mut patched = String::with_capacity(source.len());
    patched.push_str(&source[..start]);
    patched.push_str(&format!("{define} {value}"));
    patched.push_str(&source[line_end..]);
    Some(patched)
}

/// Finds a define, making sure the match is the whole macro name.
///
/// Without this, searching for `#define OMEN_MAX_RPM` would happily match
/// inside `#define OMEN_MAX_RPM_SOMETHING`, and searching for the legacy
/// name would match the CPU/GPU ones on a driver that has both.
fn find_define(source: &str, define: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(offset) = source[from..].find(define) {
        let start = from + offset;
        let after = source[start + define.len()..].chars().next();
        match after {
            Some(c) if c.is_ascii_alphanumeric() || c == '_' => from = start + define.len(),
            _ => return Some(start),
        }
    }
    None
}

/// Byte range of a table's body, between its braces.
fn table_body(source: &str, table: BoardTable) -> Result<(usize, usize), PatchError> {
    let array = table.array_name();
    let Some(array_start) = source.find(array) else {
        return Err(PatchError::AnchorMissing(array.to_string()));
    };
    let Some(open) = source[array_start..].find('{').map(|o| array_start + o) else {
        return Err(PatchError::AnchorMissing(format!(
            "opening brace of {array}"
        )));
    };
    let Some(close) = find_matching_brace(source, open) else {
        return Err(PatchError::AnchorMissing(format!(
            "closing brace of {array}"
        )));
    };
    Ok((open, close))
}

/// Whether the driver already knows this board in the given table.
///
/// This is what decides whether an install needs to patch a board in at
/// all: a board the driver already lists needs no experimental entry, and
/// adding one would be a no-op the user was asked to authorise for nothing.
pub fn board_in_table(
    source: &str,
    table: BoardTable,
    board_name: &str,
) -> Result<bool, PatchError> {
    let (open, close) = table_body(source, table)?;
    Ok(source[open + 1..close].contains(&format!("\"{board_name}\"")))
}

/// Adds a board id to a thermal-profile table so an untested board takes an
/// existing code path.
///
/// Returns the source unchanged if the board is already listed, which makes
/// the whole patch step idempotent.
pub fn inject_board(
    source: &str,
    table: BoardTable,
    board_name: &str,
) -> Result<String, PatchError> {
    // Checked here as well as at the IPC boundary, because this is the one
    // place the name turns into C: an autodetected DMI name, or any future
    // caller, gets the same guarantee as a request off the socket.
    validate_board_name(board_name)?;
    let (open, close) = table_body(source, table)?;

    if board_in_table(source, table, board_name)? {
        return Ok(source.to_string());
    }

    // A dmi_system_id table is scanned until its empty `{}` entry, so a
    // board added after the sentinel would never be matched. Plain string
    // arrays have no sentinel and simply take one more entry at the end.
    let insert_at = if table.has_sentinel() {
        find_sentinel(source, open + 1, close).unwrap_or(close)
    } else {
        close
    };

    let entry = table.entry_for(board_name);

    let mut patched = String::with_capacity(source.len() + entry.len());
    patched.push_str(&source[..insert_at]);
    patched.push_str(&entry);
    patched.push_str(&source[insert_at..]);
    Ok(patched)
}

/// Byte offset of the brace matching the one at `open`.
fn find_matching_brace(source: &str, open: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut depth = 0usize;
    for (index, byte) in bytes.iter().enumerate().skip(open) {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// Offset where an entry must be inserted to land before the trailing `{}`
/// sentinel of a dmi_system_id table: the **start of the sentinel's line**,
/// not the `{}` itself.
///
/// Inserting at the `{}` would splice the new entry into the middle of that
/// line, after its leading tab - which compiles, but leaves the entry
/// double-indented and the sentinel with no indentation at all. This file
/// is upstream kernel code that someone may well read or send back, so it
/// should come out looking like the entries already in it.
fn find_sentinel(source: &str, from: usize, to: usize) -> Option<usize> {
    let body = &source[from..to];
    let sentinel = from + body.rfind("{}")?;
    Some(match source[..sentinel].rfind('\n') {
        Some(newline) => newline + 1,
        None => sentinel,
    })
}

/// Applies every patch to the driver tree on disk, in place.
///
/// `hp-wmi.c.orig` is snapshotted on first run and is the input every time
/// after that, so patching twice gives the same result as patching once.
pub fn patch_driver_tree(
    driver_dir: &Path,
    max_rpm: MaxRpm,
    experimental_board: Option<(BoardTable, &str)>,
) -> Result<Vec<String>, PatchError> {
    let source_path = driver_dir.join("hp-wmi-omen/hp-wmi.c");
    let pristine_path = driver_dir.join("hp-wmi-omen/hp-wmi.c.orig");

    let read = |path: &Path| {
        fs::read_to_string(path).map_err(|source| PatchError::Io {
            path: path.display().to_string(),
            source,
        })
    };

    if !pristine_path.exists() {
        let current = read(&source_path)?;
        fs::write(&pristine_path, &current).map_err(|source| PatchError::Io {
            path: pristine_path.display().to_string(),
            source,
        })?;
    }

    let mut source = read(&pristine_path)?;
    let mut applied = Vec::new();

    // Unconditional: a driver that understands the parameter can be given
    // a measurement later without being rebuilt, which is the whole point.
    // Doing it only when a measurement already exists would leave every
    // first install - the one case where there cannot be one yet - unable
    // to accept the calibration that follows it.
    let (patched, change) = add_measured_rpm_params(&source)?;
    source = patched;
    applied.extend(change);

    let (patched, change) = round_rpm_conversions(&source)?;
    source = patched;
    applied.extend(change);

    let (patched, change) = add_min_rpm_params(&source)?;
    source = patched;
    applied.extend(change);

    let (patched, change) = tolerate_refused_profile_sync(&source)?;
    source = patched;
    applied.extend(change);

    if !max_rpm.is_empty() {
        let (patched, changes) = patch_max_rpm(&source, max_rpm)?;
        source = patched;
        applied.extend(changes);
    }

    if let Some((table, board)) = experimental_board {
        let before = source.len();
        source = inject_board(&source, table, board)?;
        applied.push(if source.len() == before {
            format!("board {board} was already listed in {}", table.array_name())
        } else {
            format!("board {board} added to {}", table.array_name())
        });
    }

    fs::write(&source_path, source).map_err(|source| PatchError::Io {
        path: source_path.display().to_string(),
        source,
    })?;

    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = r#"
/* fallback */
#define OMEN_CPU_MAX_RPM 60
#define OMEN_GPU_MAX_RPM 58

static const char * const omen_thermal_profile_boards[] = {
	"8607", "8746", "8747",
};

static const struct dmi_system_id hp_wmi_feature_boards[] __initconst = {
	{
		.matches = {DMI_MATCH(DMI_BOARD_NAME, "8C99")},
		.driver_data = (void *)&victus_s_board_params,
	},
	{},
};
"#;

    #[test]
    fn max_rpm_is_written_in_hundreds_of_rpm() {
        let (patched, applied) = patch_max_rpm(
            SOURCE,
            MaxRpm {
                cpu: Some(6400),
                gpu: Some(5800),
            },
        )
        .unwrap();
        assert!(patched.contains("#define OMEN_CPU_MAX_RPM 64"));
        assert!(patched.contains("#define OMEN_GPU_MAX_RPM 58"));
        assert_eq!(applied.len(), 2);
    }

    #[test]
    fn each_fan_can_be_calibrated_on_its_own() {
        let (patched, applied) = patch_max_rpm(
            SOURCE,
            MaxRpm {
                cpu: Some(7000),
                gpu: None,
            },
        )
        .unwrap();
        assert!(patched.contains("#define OMEN_CPU_MAX_RPM 70"));
        // The GPU fan keeps the driver's own fallback.
        assert!(patched.contains("#define OMEN_GPU_MAX_RPM 58"));
        assert_eq!(applied.len(), 1);
    }

    #[test]
    fn a_driver_with_the_old_single_constant_still_patches() {
        let legacy = "#define OMEN_MAX_RPM 60\n";
        let (patched, applied) = patch_max_rpm(
            legacy,
            MaxRpm {
                cpu: Some(6400),
                gpu: None,
            },
        )
        .unwrap();
        assert_eq!(patched, "#define OMEN_MAX_RPM 64\n");
        assert_eq!(applied.len(), 1);
    }

    #[test]
    fn the_legacy_name_does_not_match_the_per_fan_constants() {
        // "#define OMEN_MAX_RPM" is not a prefix of the CPU/GPU names, but
        // a sloppy search could still mangle the wrong line.
        let (patched, _) = patch_max_rpm(
            SOURCE,
            MaxRpm {
                cpu: Some(6400),
                gpu: None,
            },
        )
        .unwrap();
        assert!(patched.contains("#define OMEN_GPU_MAX_RPM 58"));
    }

    #[test]
    fn a_prefix_match_is_not_mistaken_for_the_define() {
        let source = "#define OMEN_CPU_MAX_RPM_LIMIT 99\n";
        // Only a longer macro is present, so there is nothing to patch and
        // the caller must be told rather than shipping an unpatched driver.
        assert!(patch_max_rpm(
            source,
            MaxRpm {
                cpu: Some(6000),
                gpu: None
            }
        )
        .is_err());
    }

    #[test]
    fn a_missing_anchor_is_an_error_rather_than_a_silent_no_op() {
        // If upstream renames the constants, the build must not quietly
        // produce a driver with the wrong fan ceiling.
        assert!(patch_max_rpm(
            "int main(void) { return 0; }",
            MaxRpm {
                cpu: Some(6000),
                gpu: None
            }
        )
        .is_err());
    }

    #[test]
    fn asking_for_no_calibration_is_not_an_error() {
        let (patched, applied) = patch_max_rpm(SOURCE, MaxRpm::default()).unwrap();
        assert_eq!(patched, SOURCE);
        assert!(applied.is_empty());
    }

    #[test]
    fn a_board_is_appended_to_the_plain_string_table() {
        let patched = inject_board(SOURCE, BoardTable::OmenThermalProfile, "8D41").unwrap();
        assert!(patched.contains("\"8D41\""));
        // ...inside the right array, before its closing brace.
        let array = patched
            .split("omen_thermal_profile_boards[] = {")
            .nth(1)
            .unwrap()
            .split("};")
            .next()
            .unwrap();
        assert!(array.contains("\"8D41\""));
    }

    /// The board name ends up between quotes in C that is built into a
    /// kernel module, so anything that could close the literal must be
    /// refused rather than pasted in.
    #[test]
    fn a_board_name_that_could_escape_its_string_literal_is_refused() {
        for hostile in [
            "x\"}; evil(); //",
            "8D2F\\",
            "8D2F\n",
            "8D 2F",
            "",
            "0123456789ABCDEFG",
            "8D2F\u{e9}",
        ] {
            for table in [
                BoardTable::OmenThermalProfile,
                BoardTable::Features(BoardParams::VictusS),
            ] {
                assert!(
                    matches!(
                        inject_board(SOURCE, table, hostile),
                        Err(PatchError::InvalidBoardName(_))
                    ),
                    "{hostile:?} should have been refused"
                );
            }
        }
        for real in ["8D2F", "8BAD", "8A14", "0123456789ABCDEF"] {
            assert!(
                validate_board_name(real).is_ok(),
                "{real} is a real-shaped id"
            );
        }
    }

    #[test]
    fn injecting_a_board_twice_changes_nothing() {
        let once = inject_board(SOURCE, BoardTable::OmenThermalProfile, "8D41").unwrap();
        let twice = inject_board(&once, BoardTable::OmenThermalProfile, "8D41").unwrap();
        assert_eq!(once, twice);
    }

    #[test]
    fn a_board_is_recognised_in_the_table_that_lists_it() {
        assert!(board_in_table(SOURCE, BoardTable::OmenThermalProfile, "8746").unwrap());
        assert!(!board_in_table(SOURCE, BoardTable::OmenThermalProfile, "8D41").unwrap());
        // Listed in one table says nothing about another: 8C99 has feature
        // data but is not an omen thermal-profile board.
        assert!(
            board_in_table(SOURCE, BoardTable::Features(BoardParams::VictusS), "8C99").unwrap()
        );
        assert!(!board_in_table(SOURCE, BoardTable::OmenThermalProfile, "8C99").unwrap());
    }

    #[test]
    fn an_already_listed_board_is_left_alone() {
        let patched = inject_board(SOURCE, BoardTable::OmenThermalProfile, "8746").unwrap();
        assert_eq!(patched, SOURCE);
    }

    #[test]
    fn the_victus_s_sentinel_stays_last() {
        let patched =
            inject_board(SOURCE, BoardTable::Features(BoardParams::VictusS), "8D41").unwrap();
        let table = patched
            .split("hp_wmi_feature_boards[] __initconst = {")
            .nth(1)
            .unwrap();
        let new_entry = table.find("8D41").unwrap();
        let sentinel = table.find("{}").unwrap();
        // A dmi_system_id table is scanned until the empty entry, so a board
        // added after it would never be matched.
        assert!(
            new_entry < sentinel,
            "the board must come before the {{}} sentinel"
        );
    }

    /// The injected entry has to look like the ones already there: this is
    /// upstream kernel source, and a double-indented entry next to a
    /// de-indented sentinel is the kind of thing that gets noticed when the
    /// file is pasted into a bug report.
    #[test]
    fn an_injected_entry_keeps_the_tables_indentation() {
        let patched =
            inject_board(SOURCE, BoardTable::Features(BoardParams::VictusS), "8D2F").unwrap();

        assert!(
            patched.contains("\t{\n\t\t.matches = {DMI_MATCH(DMI_BOARD_NAME, \"8D2F\")},"),
            "the entry should open at one tab:\n{patched}"
        );
        // ...and the sentinel keeps its own line and its own indentation.
        assert!(
            patched.contains("\t},\n\t{},\n"),
            "sentinel lost its line:\n{patched}"
        );
    }

    #[test]
    fn boards_go_into_the_table_the_profile_names() {
        let patched =
            inject_board(SOURCE, BoardTable::Features(BoardParams::VictusS), "8ABC").unwrap();
        let omen_table = patched
            .split("omen_thermal_profile_boards[] = {")
            .nth(1)
            .unwrap()
            .split("};")
            .next()
            .unwrap();
        assert!(!omen_table.contains("8ABC"));
    }

    #[test]
    fn an_unknown_table_is_reported_rather_than_guessed_at() {
        let source = "static const char * const something_else[] = { \"1\" };";
        assert!(inject_board(source, BoardTable::OmenThermalProfile, "8D41").is_err());
    }
}

/// Checks the patcher against the real upstream driver source rather than
/// only against the synthetic snippet above - anchors that exist in a test
/// fixture but not in the actual file would otherwise go unnoticed until
/// someone tried to install.
///
/// Skips when the sources aren't checked out; see `detect::find_driver_source`.
#[cfg(test)]
mod upstream_source_tests {
    use super::*;

    fn real_source() -> Option<String> {
        let dir = crate::detect::Environment::detect().driver_source?;
        fs::read_to_string(dir.join("hp-wmi-omen/hp-wmi.c.orig"))
            .or_else(|_| fs::read_to_string(dir.join("hp-wmi-omen/hp-wmi.c")))
            .ok()
    }

    /// The parameter patch is spliced into C by string surgery, so both
    /// of its anchors have to be checked against the file that actually
    /// gets compiled - a function renamed upstream must fail a test here
    /// rather than an install on somebody's laptop.
    #[test]
    fn the_measured_rpm_parameters_splice_into_the_real_driver() {
        let Some(source) = real_source() else {
            eprintln!("skipped: driver sources not found");
            return;
        };

        let (patched, change) =
            add_measured_rpm_params(&source).expect("parameter anchors missing");
        assert!(
            change.is_some(),
            "the pristine source has no parameters yet"
        );
        assert_eq!(
            patched.matches("module_param(cpu_max_rpm_measured").count(),
            1
        );
        assert_eq!(
            patched
                .matches("hp_wmi_apply_measured_max_rpm(priv);")
                .count(),
            1
        );

        // The definition has to come before the call, or it will not
        // compile - and it has to be after the priv struct it takes.
        let struct_at = patched
            .find("struct hp_wmi_hwmon_priv {")
            .expect("priv struct");
        let defined_at = patched
            .find("static void hp_wmi_apply_measured_max_rpm")
            .unwrap();
        let called_at = patched
            .find("\thp_wmi_apply_measured_max_rpm(priv);")
            .unwrap();
        assert!(struct_at < defined_at, "the override takes a priv pointer");
        assert!(defined_at < called_at);

        // The override must run after the firmware queries, not before:
        // that ordering is the whole reason it exists.
        let queries_at = patched
            .find("HPWMI_FAN_SPEED_MAX_GET_QUERY, HPWMI_GM")
            .unwrap();
        assert!(
            queries_at < called_at,
            "a measurement has to outrank the firmware's claim"
        );
    }

    /// Installing twice must not define the same symbol twice. The caller
    /// always works from the pristine snapshot, but this is cheap to hold.
    #[test]
    fn splicing_the_parameters_twice_changes_nothing_the_second_time() {
        let Some(source) = real_source() else {
            eprintln!("skipped: driver sources not found");
            return;
        };
        let (once, _) = add_measured_rpm_params(&source).unwrap();
        let (twice, change) = add_measured_rpm_params(&once).unwrap();
        assert_eq!(once, twice);
        assert!(change.is_none(), "nothing to report when nothing changed");
    }

    /// The conversions are replaced whole, so the anchor is the exact text
    /// upstream ships; a reformat there must fail here, not on install.
    #[test]
    fn the_rpm_conversions_are_rounded_in_the_real_driver() {
        let Some(source) = real_source() else {
            eprintln!("skipped: driver sources not found");
            return;
        };

        let (patched, change) = round_rpm_conversions(&source).expect("conversion anchor missing");
        assert!(change.is_some());
        assert!(!patched.contains("fixp_linear_interpolate(0, 0, U8_MAX, max_rpm"));
        assert_eq!(patched.matches("static inline u8 pwm_to_rpm").count(), 1);

        let (twice, change) = round_rpm_conversions(&patched).unwrap();
        assert_eq!(twice, patched, "rounding twice changes nothing");
        assert!(change.is_none());
    }

    /// Replaced whole, like the conversions: the anchor is upstream's exact
    /// text, and it must name exactly one place (the power-source handler
    /// makes the same call and must keep failing loudly).
    #[test]
    fn the_omen_profile_sync_is_made_non_fatal_in_the_real_driver() {
        let Some(source) = real_source() else {
            eprintln!("skipped: driver sources not found");
            return;
        };

        let (patched, change) =
            tolerate_refused_profile_sync(&source).expect("profile sync anchor missing");
        assert!(change.is_some());
        assert!(patched.contains("registering anyway"));
        assert_eq!(
            patched
                .matches("platform_profile_omen_set_ec(active_platform_profile)")
                .count(),
            source
                .matches("platform_profile_omen_set_ec(active_platform_profile)")
                .count(),
            "only the setup's handling changes, not the calls"
        );

        let (twice, change) = tolerate_refused_profile_sync(&patched).unwrap();
        assert_eq!(twice, patched, "patching twice changes nothing");
        assert!(change.is_none());
    }

    /// The floor parameters touch three places; all three have to land,
    /// in an order that compiles, and the clamp must no longer read the
    /// table directly.
    #[test]
    fn the_floor_parameters_splice_into_the_real_driver() {
        let Some(source) = real_source() else {
            eprintln!("skipped: driver sources not found");
            return;
        };
        // After the ceiling patch, as patch_driver_tree applies them: both
        // splice after the same line and must not trip over each other.
        let (with_max, _) = add_measured_rpm_params(&source).unwrap();
        let (patched, change) = add_min_rpm_params(&with_max).expect("floor anchors missing");

        assert!(change.is_some());
        assert_eq!(
            patched
                .matches("module_param(min_rpm_override, byte, 0644)")
                .count(),
            1
        );
        assert_eq!(patched.matches("\thp_wmi_record_min_rpm(priv);").count(), 1);
        assert_eq!(
            patched
                .matches("\thp_wmi_apply_measured_max_rpm(priv);")
                .count(),
            1
        );
        assert!(
            !patched.contains(MIN_RPM_CLAMP),
            "the clamp still reads the table directly"
        );

        let helper_at = patched.find("static u8 hp_wmi_min_rpm").unwrap();
        let used_at = patched.find(MIN_RPM_CLAMP_PATCHED).unwrap();
        let struct_at = patched.find("struct hp_wmi_hwmon_priv {").unwrap();
        assert!(struct_at < helper_at && helper_at < used_at);

        let (twice, change) = add_min_rpm_params(&patched).unwrap();
        assert_eq!(twice, patched);
        assert!(change.is_none());
    }

    #[test]
    fn every_anchor_exists_in_the_real_driver() {
        let Some(source) = real_source() else {
            eprintln!("skipped: driver sources not found");
            return;
        };

        let (_, applied) = patch_max_rpm(
            &source,
            MaxRpm {
                cpu: Some(6000),
                gpu: Some(5800),
            },
        )
        .expect("max-rpm anchors missing");
        assert_eq!(
            applied.len(),
            2,
            "expected both per-fan constants: {applied:?}"
        );
        for table in [
            BoardTable::OmenThermalProfile,
            BoardTable::OmenForceV0,
            BoardTable::OmenTimed,
            BoardTable::VictusThermalProfile,
            BoardTable::Features(BoardParams::VictusS),
        ] {
            assert!(
                inject_board(&source, table, "FFFF").is_ok(),
                "{} table not found in the real driver",
                table.array_name()
            );
        }
    }

    #[test]
    fn patching_the_real_driver_changes_exactly_one_line() {
        let Some(source) = real_source() else {
            eprintln!("skipped: driver sources not found");
            return;
        };

        let (patched, _) = patch_max_rpm(
            &source,
            MaxRpm {
                cpu: Some(6400),
                gpu: None,
            },
        )
        .unwrap();
        let differing = source
            .lines()
            .zip(patched.lines())
            .filter(|(a, b)| a != b)
            .count();
        assert_eq!(
            differing, 1,
            "patching the cpu ceiling should touch one line only"
        );
        assert_eq!(source.lines().count(), patched.lines().count());
    }

    #[test]
    fn a_board_injected_into_the_real_driver_lands_inside_its_table() {
        let Some(source) = real_source() else {
            eprintln!("skipped: driver sources not found");
            return;
        };

        let patched = inject_board(&source, BoardTable::OmenThermalProfile, "FFFF").unwrap();
        let table_start = patched.find("omen_thermal_profile_boards").unwrap();
        let open = patched[table_start..].find('{').unwrap() + table_start;
        let close = find_matching_brace(&patched, open).unwrap();
        let inserted = patched.find("\"FFFF\"").expect("board should be present");
        assert!(open < inserted && inserted < close);
    }
}
