//! The Linux power status, from `/sys/class/power_supply`, and heat, from `/sys/class/thermal`
//! and the embedded controller's sensors in `/sys/class/hwmon`.
//!
//! Each supply is a directory with a `type`. A `Battery` has a `capacity` in percent and a
//! `status`, and other types, such as `Mains` or `USB`, have `online`. Supplies with
//! `scope` `Device` power a peripheral, such as a mouse, so they don't count.

use std::fs;
use std::io;
use std::iter;
use std::num::ParseIntError;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use thiserror::Error;

use super::{Heat, InvalidPercent, Percent, PowerStatus, Source};

const ROOT: &str = "/sys/class/power_supply";
const THERMAL: &str = "/sys/class/thermal";
const HWMON: &str = "/sys/class/hwmon";

#[derive(Debug, Error)]
pub(crate) enum SysfsError {
    #[error("can't read {}", .path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("battery {} reports no charge", .0.display())]
    NoCharge(PathBuf),

    #[error("thermal zone {} reports no temperature", .0.display())]
    NoTemp(PathBuf),

    #[error("embedded controller {} reports no temperature", .0.display())]
    NoEcTemp(PathBuf),

    #[error("trip point {} reports no temperature", .0.display())]
    NoTripTemp(PathBuf),

    #[error("invalid battery charge in {}", .path.display())]
    Charge {
        path: PathBuf,
        #[source]
        source: InvalidPercent,
    },

    #[error("invalid number in {}", .path.display())]
    Number {
        path: PathBuf,
        #[source]
        source: ParseIntError,
    },

    #[error("invalid value {value:?} in {}", .path.display())]
    Online { path: PathBuf, value: String },
}

pub(crate) fn power_status() -> Result<PowerStatus, SysfsError> {
    power_status_in(Path::new(ROOT))
}

fn power_status_in(root: &Path) -> Result<PowerStatus, SysfsError> {
    let mut supplies = Supplies::default();
    // No power supply class, such as in a VM, means nothing can drain.
    for dir in entries(root)? {
        read_supply(&dir, &mut supplies)?;
    }
    supplies.status()
}

/// The paths in the sysfs directory at `root`. Empty if the kernel has no such directory.
fn entries(root: &Path) -> Result<Vec<PathBuf>, SysfsError> {
    let read_error = |source| SysfsError::Read {
        path: root.to_owned(),
        source,
    };
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(read_error(err)),
    };
    entries
        .map(|entry| Ok(entry.map_err(read_error)?.path()))
        .collect()
}

fn read_supply(dir: &Path, supplies: &mut Supplies) -> Result<(), SysfsError> {
    if read(&dir.join("scope"))?.as_deref() == Some("Device") {
        return Ok(());
    }
    match read(&dir.join("type"))?.as_deref() {
        None => {}
        Some("Battery") => {
            // Skip a removed battery. Its driver reports present as 0.
            if read(&dir.join("present"))?.as_deref() != Some("0") {
                supplies.batteries.push(read_battery(dir)?);
            }
        }
        Some(_) => {
            if let Some(online) = read_online(dir)? {
                supplies.external = true;
                supplies.external_online |= online;
            }
        }
    }
    Ok(())
}

fn read_battery(dir: &Path) -> Result<Battery, SysfsError> {
    let size = match read_number(&dir.join("energy_full"))? {
        Some(value) => Some(Size {
            value,
            unit: Unit::Energy,
        }),
        None => read_number(&dir.join("charge_full"))?.map(|value| Size {
            value,
            unit: Unit::Charge,
        }),
    };
    let charge = read_charge(dir, size)?;
    let draining = match read(&dir.join("status"))?.as_deref() {
        Some("Discharging") => Some(true),
        Some("Charging" | "Full" | "Not charging") => Some(false),
        Some(_) | None => None,
    };
    Ok(Battery {
        dir: dir.to_owned(),
        charge,
        draining,
        size,
    })
}

/// Reads `capacity`. Some drivers have none. Then the charge is `energy_now` or `charge_now`,
/// whichever matches the size, as a share of the size. `None` if the battery reports neither.
fn read_charge(dir: &Path, size: Option<Size>) -> Result<Option<Percent>, SysfsError> {
    let path = dir.join("capacity");
    if let Some(capacity) = read(&path)? {
        return capacity
            .parse()
            .map(Some)
            .map_err(|source| SysfsError::Charge { path, source });
    }
    let Some(size) = size else {
        return Ok(None);
    };
    let now = match size.unit {
        Unit::Energy => "energy_now",
        Unit::Charge => "charge_now",
    };
    Ok(read_number(&dir.join(now))?.and_then(|now| Percent::from_ratio(now, size.value)))
}

/// Reads `online`. The kernel uses 2 for a programmable USB-PD supply that is online.
fn read_online(dir: &Path) -> Result<Option<bool>, SysfsError> {
    let path = dir.join("online");
    match read(&path)?.as_deref() {
        None => Ok(None),
        Some("0") => Ok(Some(false)),
        Some("1" | "2") => Ok(Some(true)),
        Some(value) => Err(SysfsError::Online {
            value: value.to_owned(),
            path,
        }),
    }
}

/// Some computers, such as Framework laptops, have no thermal zone with a passive trip point,
/// because their embedded controller slows them down. Its limits are in hwmon.
pub(crate) fn heat() -> Result<Heat, SysfsError> {
    heat_in(Path::new(THERMAL), Path::new(HWMON))
}

/// Reads `hwmon` only if no zone in `thermal` is hot.
fn heat_in(thermal: &Path, hwmon: &Path) -> Result<Heat, SysfsError> {
    let zones = iter::once_with(|| zones_heat(thermal));
    hottest(zones.chain(iter::once_with(|| ec_heat(hwmon))))
}

fn zones_heat(root: &Path) -> Result<Heat, SysfsError> {
    hottest(entries(root)?.iter().map(|dir| zone_heat(dir)))
}

fn ec_heat(root: &Path) -> Result<Heat, SysfsError> {
    hottest(entries(root)?.iter().map(|dir| chip_heat(dir)))
}

fn hottest(heats: impl IntoIterator<Item = Result<Heat, SysfsError>>) -> Result<Heat, SysfsError> {
    let mut hottest = Heat::Unknown;
    for heat in heats {
        match heat? {
            Heat::Hot => return Ok(Heat::Hot),
            Heat::Normal => hottest = Heat::Normal,
            Heat::Unknown => {}
        }
    }
    Ok(hottest)
}

fn heat_at(temp: i64, limit: i64) -> Heat {
    if temp >= limit {
        Heat::Hot
    } else {
        Heat::Normal
    }
}

/// Unknown unless the hwmon chip at `dir` is a ChromeOS-style embedded controller. Other chips'
/// thresholds may only raise an alarm.
///
/// The controller can't read a sensor without power, so this fails only if no sensor with a limit
/// has a reading.
fn chip_heat(dir: &Path) -> Result<Heat, SysfsError> {
    if read(&dir.join("name"))?.as_deref() != Some("cros_ec") {
        return Ok(Heat::Unknown);
    }
    let limits = sensor_limits(dir)?;
    let heat = hottest(limits.iter().map(|(input, limit)| {
        Ok(read_number::<i64>(input)?.map_or(Heat::Unknown, |temp| heat_at(temp, *limit)))
    }))?;
    if heat == Heat::Unknown && !limits.is_empty() {
        return Err(SysfsError::NoEcTemp(dir.to_owned()));
    }
    Ok(heat)
}

/// The `tempN_input` path and [`sensor_limit`] of each sensor that has a limit.
fn sensor_limits(chip: &Path) -> Result<Vec<(PathBuf, i64)>, SysfsError> {
    let mut limits = Vec::new();
    for input in entries(chip)? {
        let sensor = input
            .file_name()
            .and_then(|name| name.to_str()?.strip_suffix("_input"))
            .filter(|sensor| sensor.starts_with("temp"));
        if let Some(sensor) = sensor
            && let Some(limit) = sensor_limit(chip, sensor)?
        {
            limits.push((input, limit));
        }
    }
    Ok(limits)
}

/// The temperature where the controller starts to slow the CPU down, in thousandths of a degree
/// Celsius.
///
/// At `max`, the controller asks the system to slow the CPU down. At `crit`, it slows the CPU down
/// itself. Some boards set only `crit`. An unset threshold reads as -273000.
fn sensor_limit(chip: &Path, sensor: &str) -> Result<Option<i64>, SysfsError> {
    for threshold in ["max", "crit"] {
        let limit = read_number::<i64>(&chip.join(format!("{sensor}_{threshold}")))?;
        if let Some(limit) = limit.filter(|&limit| limit > 0) {
            return Ok(Some(limit));
        }
    }
    Ok(None)
}

/// Compares the `temp` of the thermal zone at `dir` with its [`passive_limit`]. Unknown if `dir`
/// isn't an enabled zone with a limit.
fn zone_heat(dir: &Path) -> Result<Heat, SysfsError> {
    let is_zone = dir
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with("thermal_zone"));
    if !is_zone || read(&dir.join("mode"))?.as_deref() == Some("disabled") {
        return Ok(Heat::Unknown);
    }
    let Some(limit) = passive_limit(dir)? else {
        return Ok(Heat::Unknown);
    };
    let temp =
        read_number::<i64>(&dir.join("temp"))?.ok_or_else(|| SysfsError::NoTemp(dir.to_owned()))?;
    Ok(heat_at(temp, limit))
}

/// The lowest `passive` trip point of `zone` that is a limit, in thousandths of a degree Celsius.
///
/// In a zone with cooling devices, a trip point is a limit if one is bound to it, because the
/// kernel slows the computer down there. Without cooling devices, firmware or thermald manages the
/// zone, and a trip point is a limit if user space can't set it. One that user space can set only
/// sends a notification, as on `x86_pkg_temp`, where thermald sets it just above the current
/// temperature.
///
/// Skips a limit at or below 0, which drivers report when they have none.
fn passive_limit(zone: &Path) -> Result<Option<i64>, SysfsError> {
    let passive = passive_trips(zone)?;
    if passive.is_empty() {
        return Ok(None);
    }
    let cooled = cooled_trips(zone)?;
    let mut limit: Option<i64> = None;
    for trip in passive {
        let path = zone.join(format!("trip_point_{trip}_temp"));
        let is_limit = if cooled.is_empty() {
            !is_writable(&path)?
        } else {
            cooled.contains(&trip)
        };
        if !is_limit {
            continue;
        }
        let temp = read_number::<i64>(&path)?.ok_or(SysfsError::NoTripTemp(path))?;
        if temp > 0 {
            limit = Some(limit.map_or(temp, |limit| limit.min(temp)));
        }
    }
    Ok(limit)
}

fn passive_trips(zone: &Path) -> Result<Vec<u32>, SysfsError> {
    let mut trips = Vec::new();
    for trip in 0_u32.. {
        let Some(kind) = read(&zone.join(format!("trip_point_{trip}_type")))? else {
            break;
        };
        if kind == "passive" {
            trips.push(trip);
        }
    }
    Ok(trips)
}

/// The numbers of the trip points of `zone` that a cooling device is bound to, from its
/// `cdevN_trip_point` files. An unbound cooling device has -1 there.
fn cooled_trips(zone: &Path) -> Result<Vec<u32>, SysfsError> {
    let mut trips = Vec::new();
    for path in entries(zone)? {
        let is_binding = path.file_name().is_some_and(|name| {
            let name = name.to_string_lossy();
            name.starts_with("cdev") && name.ends_with("_trip_point")
        });
        if is_binding {
            let trip = read_number::<i64>(&path)?;
            trips.extend(trip.and_then(|trip| u32::try_from(trip).ok()));
        }
    }
    Ok(trips)
}

/// Whether the file's mode lets anyone write it. The kernel sets that only on a trip point that
/// user space can set.
fn is_writable(path: &Path) -> Result<bool, SysfsError> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.permissions().mode() & 0o222 != 0),
        Err(err) if is_missing(&err) => Ok(false),
        Err(source) => Err(SysfsError::Read {
            path: path.to_owned(),
            source,
        }),
    }
}

fn read_number<T: FromStr<Err = ParseIntError>>(path: &Path) -> Result<Option<T>, SysfsError> {
    read(path)?
        .map(|value| value.parse())
        .transpose()
        .map_err(|source| SysfsError::Number {
            path: path.to_owned(),
            source,
        })
}

/// Reads a sysfs attribute without its trailing newline. `None` if the supply doesn't have it.
fn read(path: &Path) -> Result<Option<String>, SysfsError> {
    match fs::read_to_string(path) {
        Ok(value) => Ok(Some(value.trim().to_owned())),
        Err(err) if is_missing(&err) => Ok(None),
        Err(source) => Err(SysfsError::Read {
            path: path.to_owned(),
            source,
        }),
    }
}

/// Some drivers list an attribute but fail to read it with ENODATA or ENODEV when they have no
/// value.
fn is_missing(err: &io::Error) -> bool {
    use rustix::io::Errno;
    err.kind() == io::ErrorKind::NotFound
        || [Errno::NODATA, Errno::NODEV]
            .iter()
            .any(|errno| err.raw_os_error() == Some(errno.raw_os_error()))
}

#[derive(Debug, Default)]
struct Supplies {
    batteries: Vec<Battery>,
    /// Whether any external supply, such as `Mains` or `USB`, reports `online`.
    external: bool,
    /// Whether any external supply is plugged in.
    external_online: bool,
}

#[derive(Debug)]
struct Battery {
    dir: PathBuf,
    charge: Option<Percent>,
    /// `None` when the status is missing or unrecognized, such as `Unknown`.
    draining: Option<bool>,
    size: Option<Size>,
}

#[derive(Debug, Clone, Copy)]
struct Size {
    value: u64,
    unit: Unit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unit {
    /// `energy_full`, in µWh.
    Energy,
    /// `charge_full`, in µAh.
    Charge,
}

impl Supplies {
    fn status(&self) -> Result<PowerStatus, SysfsError> {
        // An online external supply means AC power, unless a battery still drains. An offline one
        // means battery power. Without one, use the batteries' status.
        let draining = self.batteries.iter().any(|b| b.draining == Some(true));
        let source = if self.batteries.is_empty() {
            Source::Ac
        } else if self.external_online {
            if draining {
                Source::WeakCharger
            } else {
                Source::Ac
            }
        } else if self.external || draining {
            Source::Battery
        } else if self.batteries.iter().all(|b| b.draining == Some(false)) {
            Source::Ac
        } else {
            Source::Unknown
        };
        // The battery limit needs every charge. On AC power, the limit doesn't apply.
        if source.may_drain()
            && let Some(battery) = self.batteries.iter().find(|b| b.charge.is_none())
        {
            return Err(SysfsError::NoCharge(battery.dir.clone()));
        }
        Ok(PowerStatus {
            source,
            battery: self.charge(),
        })
    }

    /// The charge of all batteries together, or `None` if one has none. Each battery counts by
    /// its size, or equally when a size is missing or the sizes have different units.
    fn charge(&self) -> Option<Percent> {
        let charges: Vec<Percent> = self
            .batteries
            .iter()
            .map(|b| b.charge)
            .collect::<Option<_>>()?;
        let unit = self
            .batteries
            .first()
            .and_then(|b| b.size)
            .map(|size| size.unit);
        let sizes: Option<Vec<u64>> = self
            .batteries
            .iter()
            .map(|b| {
                b.size
                    .filter(|size| Some(size.unit) == unit && size.value > 0)
                    .map(|size| size.value)
            })
            .collect();
        let sizes = sizes.unwrap_or_else(|| vec![1; self.batteries.len()]);
        let total: u64 = sizes.iter().sum();
        let stored: u64 = charges
            .iter()
            .zip(&sizes)
            .map(|(charge, size)| u64::from(charge.get()) * size)
            .sum();
        stored
            .checked_div(total)
            .and_then(|mean| u8::try_from(mean).ok())
            .and_then(Percent::new)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use tempfile::TempDir;

    use super::*;
    use crate::power::percent;

    /// A fake sysfs class with `dirs` of `(name, [(attribute, value)])`.
    fn sysfs(dirs: &[(&str, &[(&str, &str)])]) -> anyhow::Result<TempDir> {
        let root = tempfile::tempdir()?;
        for (name, attributes) in dirs {
            let dir = root.path().join(name);
            fs::create_dir(&dir)?;
            for (attribute, value) in *attributes {
                fs::write(dir.join(attribute), format!("{value}\n"))?;
            }
        }
        Ok(root)
    }

    const AC_OFFLINE: (&str, &[(&str, &str)]) = ("AC", &[("type", "Mains"), ("online", "0")]);

    #[test]
    fn laptop_on_battery() -> anyhow::Result<()> {
        let root = sysfs(&[
            AC_OFFLINE,
            (
                "BAT0",
                &[
                    ("type", "Battery"),
                    ("capacity", "42"),
                    ("status", "Discharging"),
                ],
            ),
        ])?;
        let status = power_status_in(root.path())?;
        assert_eq!(status.source, Source::Battery);
        assert_eq!(status.battery, Some(percent(42)?));
        Ok(())
    }

    #[test]
    fn laptop_plugged_in_by_usb_c() -> anyhow::Result<()> {
        for online in ["1", "2"] {
            let root = sysfs(&[
                AC_OFFLINE,
                (
                    "ucsi-source-psy-USBC000:001",
                    &[("type", "USB"), ("online", online)],
                ),
                (
                    "BAT0",
                    &[
                        ("type", "Battery"),
                        ("capacity", "80"),
                        ("status", "Not charging"),
                    ],
                ),
            ])?;
            let status = power_status_in(root.path())?;
            assert_eq!(status.source, Source::Ac, "online {online}");
            assert_eq!(status.battery, Some(percent(80)?));
        }
        Ok(())
    }

    #[test]
    fn a_battery_that_drains_on_a_charger_keeps_its_limit() -> anyhow::Result<()> {
        let root = sysfs(&[
            ("AC", &[("type", "Mains"), ("online", "1")]),
            (
                "BAT0",
                &[
                    ("type", "Battery"),
                    ("capacity", "15"),
                    ("status", "Discharging"),
                ],
            ),
        ])?;
        let status = power_status_in(root.path())?;
        assert_eq!(status.source, Source::WeakCharger);
        assert_eq!(status.below(percent(20)?), Some(percent(15)?));
        Ok(())
    }

    #[test]
    fn batteries_count_by_size() -> anyhow::Result<()> {
        let root = sysfs(&[
            AC_OFFLINE,
            (
                "BAT0",
                &[
                    ("type", "Battery"),
                    ("capacity", "10"),
                    ("energy_full", "23000000"),
                ],
            ),
            (
                "BAT1",
                &[
                    ("type", "Battery"),
                    ("capacity", "91"),
                    ("energy_full", "72000000"),
                ],
            ),
            (
                "hidpp_battery_0",
                &[("type", "Battery"), ("scope", "Device"), ("capacity", "1")],
            ),
            ("BAT2", &[("type", "Battery"), ("present", "0")]),
        ])?;
        let status = power_status_in(root.path())?;
        assert_eq!(status.source, Source::Battery);
        assert_eq!(status.battery, Some(percent(71)?));
        Ok(())
    }

    #[test]
    fn batteries_without_comparable_sizes_count_equally() -> anyhow::Result<()> {
        for bat0_size in [&[][..], &[("charge_full", "23000000")]] {
            let bat0 = [&[("type", "Battery"), ("capacity", "10")][..], bat0_size].concat();
            let root = sysfs(&[
                AC_OFFLINE,
                ("BAT0", &bat0),
                (
                    "BAT1",
                    &[
                        ("type", "Battery"),
                        ("capacity", "91"),
                        ("energy_full", "72000000"),
                    ],
                ),
            ])?;
            let battery = power_status_in(root.path())?.battery;
            assert_eq!(battery, Some(percent(50)?), "BAT0 size {bat0_size:?}");
        }
        Ok(())
    }

    #[test]
    fn without_an_external_supply_the_battery_status_decides() -> anyhow::Result<()> {
        for (status, source) in [
            ("Discharging", Source::Battery),
            ("Charging", Source::Ac),
            ("Unknown", Source::Unknown),
        ] {
            let root = sysfs(&[(
                "BAT0",
                &[("type", "Battery"), ("capacity", "30"), ("status", status)],
            )])?;
            assert_eq!(power_status_in(root.path())?.source, source, "{status}");
        }
        let root = sysfs(&[("BAT0", &[("type", "Battery"), ("capacity", "30")])])?;
        assert_eq!(power_status_in(root.path())?.source, Source::Unknown);
        Ok(())
    }

    #[test]
    fn desktop_and_missing_class() -> anyhow::Result<()> {
        let desktop = sysfs(&[])?;
        let status = power_status_in(desktop.path())?;
        assert_eq!(status.source, Source::Ac);
        assert_eq!(status.battery, None);
        let status = power_status_in(&desktop.path().join("missing"))?;
        assert_eq!(status.battery, None);
        Ok(())
    }

    #[test]
    fn without_capacity_the_charge_comes_from_now_and_full() -> anyhow::Result<()> {
        for (now, full) in [("energy_now", "energy_full"), ("charge_now", "charge_full")] {
            let root = sysfs(&[(
                "BAT0",
                &[
                    ("type", "Battery"),
                    ("status", "Discharging"),
                    (now, "36000000"),
                    (full, "48000000"),
                ],
            )])?;
            let status = power_status_in(root.path())?;
            assert_eq!(status.battery, Some(percent(75)?), "{now}");
        }
        Ok(())
    }

    #[test]
    fn a_battery_without_a_charge_only_matters_off_ac() -> anyhow::Result<()> {
        let battery: &[(&str, &str)] = &[("type", "Battery"), ("status", "Charging")];
        let on_ac = sysfs(&[
            ("BAT0", battery),
            ("AC", &[("type", "Mains"), ("online", "1")]),
        ])?;
        let status = power_status_in(on_ac.path())?;
        assert_eq!(status.source, Source::Ac);
        assert_eq!(status.battery, None);
        let unplugged = sysfs(&[
            ("BAT0", battery),
            ("AC", &[("type", "Mains"), ("online", "0")]),
        ])?;
        assert!(matches!(
            power_status_in(unplugged.path()),
            Err(SysfsError::NoCharge(_))
        ));
        Ok(())
    }

    /// Makes every trip point read-only, as the kernel does unless user space can set it.
    fn fix_trips(root: &TempDir) -> anyhow::Result<()> {
        for zone in fs::read_dir(root.path())? {
            for file in fs::read_dir(zone?.path())? {
                let file = file?;
                if file.file_name().to_string_lossy().ends_with("_temp") {
                    fs::set_permissions(file.path(), fs::Permissions::from_mode(0o444))?;
                }
            }
        }
        Ok(())
    }

    #[test]
    fn heat_from_passive_trip_points() -> anyhow::Result<()> {
        let zone = |temp| {
            [
                ("type", "acpitz"),
                ("temp", temp),
                ("trip_point_0_type", "critical"),
                ("trip_point_0_temp", "105000"),
                ("trip_point_1_type", "passive"),
                ("trip_point_1_temp", "95000"),
                ("trip_point_2_type", "passive"),
                ("trip_point_2_temp", "90000"),
            ]
        };
        for (temp, heat) in [("60000", Heat::Normal), ("90000", Heat::Hot)] {
            let root = sysfs(&[("thermal_zone0", &zone(temp)), ("cooling_device0", &[])])?;
            fix_trips(&root)?;
            assert_eq!(zones_heat(root.path())?, heat, "{temp}");
        }
        Ok(())
    }

    #[test]
    fn a_trip_point_that_user_space_sets_isnt_a_limit() -> anyhow::Result<()> {
        // thermald sets these just above the current temperature. `sysfs` leaves them writable.
        let root = sysfs(&[(
            "thermal_zone0",
            &[
                ("type", "x86_pkg_temp"),
                ("temp", "60000"),
                ("trip_point_0_type", "passive"),
                ("trip_point_0_temp", "55000"),
            ],
        )])?;
        assert_eq!(zones_heat(root.path())?, Heat::Unknown);
        Ok(())
    }

    #[test]
    fn with_cooling_devices_only_their_trip_points_are_limits() -> anyhow::Result<()> {
        // A devicetree zone. Its trip points are settable, or all fixed on older kernels.
        let zone = |temp| {
            [
                ("type", "cpu-thermal"),
                ("temp", temp),
                ("trip_point_0_type", "passive"),
                ("trip_point_0_temp", "40000"),
                ("trip_point_1_type", "passive"),
                ("trip_point_1_temp", "85000"),
                ("cdev0_trip_point", "1"),
                ("cdev1_trip_point", "-1"),
            ]
        };
        for (temp, heat) in [("60000", Heat::Normal), ("85000", Heat::Hot)] {
            for fixed in [false, true] {
                let root = sysfs(&[("thermal_zone0", &zone(temp))])?;
                if fixed {
                    fix_trips(&root)?;
                }
                assert_eq!(zones_heat(root.path())?, heat, "{temp}, fixed: {fixed}");
            }
        }
        Ok(())
    }

    #[test]
    fn a_limit_needs_a_temperature() -> anyhow::Result<()> {
        let root = sysfs(&[(
            "thermal_zone0",
            &[("temp", "60000"), ("trip_point_0_type", "passive")],
        )])?;
        assert!(matches!(
            zones_heat(root.path()),
            Err(SysfsError::NoTripTemp(path)) if path.ends_with("trip_point_0_temp")
        ));
        Ok(())
    }

    #[test]
    fn a_zone_with_a_limit_needs_a_temperature() -> anyhow::Result<()> {
        let root = sysfs(&[(
            "thermal_zone0",
            &[
                ("trip_point_0_type", "passive"),
                ("trip_point_0_temp", "95000"),
            ],
        )])?;
        fix_trips(&root)?;
        assert!(matches!(
            zones_heat(root.path()),
            Err(SysfsError::NoTemp(zone)) if zone.ends_with("thermal_zone0")
        ));
        Ok(())
    }

    #[test]
    fn zones_without_a_usable_limit_dont_count() -> anyhow::Result<()> {
        let root = sysfs(&[
            (
                "thermal_zone0",
                &[
                    ("temp", "99000"),
                    ("trip_point_0_type", "critical"),
                    ("trip_point_0_temp", "95000"),
                ],
            ),
            (
                "thermal_zone1",
                &[
                    ("temp", "99000"),
                    ("trip_point_0_type", "passive"),
                    ("trip_point_0_temp", "-274000"),
                ],
            ),
            (
                "thermal_zone2",
                &[
                    ("mode", "disabled"),
                    ("temp", "99000"),
                    ("trip_point_0_type", "passive"),
                    ("trip_point_0_temp", "50000"),
                ],
            ),
        ])?;
        fix_trips(&root)?;
        assert_eq!(zones_heat(root.path())?, Heat::Unknown);
        assert_eq!(zones_heat(&root.path().join("missing"))?, Heat::Unknown);
        Ok(())
    }

    fn cros_ec(cpu: &str) -> [(&str, &str); 7] {
        [
            ("name", "cros_ec"),
            ("temp1_input", "40000"),
            ("temp1_max", "70000"),
            ("temp1_crit", "80000"),
            ("temp2_input", cpu),
            ("temp2_max", "108000"),
            ("temp2_crit", "115000"),
        ]
    }

    #[test]
    fn heat_from_the_embedded_controller() -> anyhow::Result<()> {
        for (cpu, heat) in [("60000", Heat::Normal), ("108000", Heat::Hot)] {
            let root = sysfs(&[("hwmon0", &[("name", "ACAD")]), ("hwmon1", &cros_ec(cpu))])?;
            assert_eq!(ec_heat(root.path())?, heat, "{cpu}");
        }
        Ok(())
    }

    #[test]
    fn without_a_max_the_embedded_controller_s_limit_is_crit() -> anyhow::Result<()> {
        // A Hatch board sets no `max`.
        for (temp, heat) in [("60000", Heat::Normal), ("75000", Heat::Hot)] {
            let root = sysfs(&[(
                "hwmon0",
                &[
                    ("name", "cros_ec"),
                    ("temp1_input", temp),
                    ("temp1_max", "-273000"),
                    ("temp1_crit", "75000"),
                    ("temp1_emergency", "80000"),
                ],
            )])?;
            assert_eq!(ec_heat(root.path())?, heat, "{temp}");
        }
        Ok(())
    }

    #[test]
    fn heat_from_zones_and_the_embedded_controller() -> anyhow::Result<()> {
        // A Framework laptop's zones have no passive trip point.
        let zones = sysfs(&[(
            "thermal_zone0",
            &[
                ("type", "acpitz"),
                ("temp", "60000"),
                ("trip_point_0_type", "critical"),
                ("trip_point_0_temp", "170000"),
            ],
        )])?;
        let missing = zones.path().join("missing");
        assert_eq!(heat_in(zones.path(), &missing)?, Heat::Unknown);
        for (cpu, heat) in [("60000", Heat::Normal), ("108000", Heat::Hot)] {
            let hwmon = sysfs(&[("hwmon0", &cros_ec(cpu))])?;
            assert_eq!(heat_in(zones.path(), hwmon.path())?, heat, "{cpu}");
            assert_eq!(heat_in(&missing, hwmon.path())?, heat, "{cpu}, no zones");
        }
        Ok(())
    }

    #[test]
    fn a_hot_zone_needs_no_embedded_controller() -> anyhow::Result<()> {
        let zone = |temp| {
            [
                ("temp", temp),
                ("trip_point_0_type", "passive"),
                ("trip_point_0_temp", "95000"),
            ]
        };
        // Reading hwmon fails, because it is a file.
        let hwmon = tempfile::NamedTempFile::new()?;
        let hot = sysfs(&[("thermal_zone0", &zone("95000"))])?;
        fix_trips(&hot)?;
        assert_eq!(heat_in(hot.path(), hwmon.path())?, Heat::Hot);
        let normal = sysfs(&[("thermal_zone0", &zone("60000"))])?;
        fix_trips(&normal)?;
        assert!(matches!(
            heat_in(normal.path(), hwmon.path()),
            Err(SysfsError::Read { path, .. }) if path == hwmon.path()
        ));
        Ok(())
    }

    #[test]
    fn only_the_embedded_controller_has_limits() -> anyhow::Result<()> {
        // An SPD5118 memory sensor's `max` only raises an alarm.
        let root = sysfs(&[(
            "hwmon0",
            &[
                ("name", "spd5118"),
                ("temp1_input", "60000"),
                ("temp1_max", "55000"),
            ],
        )])?;
        assert_eq!(ec_heat(root.path())?, Heat::Unknown);
        assert_eq!(ec_heat(&root.path().join("missing"))?, Heat::Unknown);
        Ok(())
    }

    #[test]
    fn an_embedded_controller_without_limits_doesnt_count() -> anyhow::Result<()> {
        // Older kernels list no thresholds.
        for thresholds in [
            &[("temp1_max", "-273000"), ("temp1_crit", "-273000")][..],
            &[],
        ] {
            let sensor = [("name", "cros_ec"), ("temp1_input", "99000")];
            let root = sysfs(&[("hwmon0", &[&sensor[..], thresholds].concat())])?;
            assert_eq!(ec_heat(root.path())?, Heat::Unknown, "{thresholds:?}");
        }
        Ok(())
    }

    fn add_unreadable_sensor(root: &TempDir) -> anyhow::Result<()> {
        let chip = root.path().join("hwmon0");
        fs::write(chip.join("temp9_max"), "70000\n")?;
        // Reading a dangling link fails, as reading a sensor without power does.
        symlink(root.path().join("missing"), chip.join("temp9_input"))?;
        Ok(())
    }

    #[test]
    fn an_embedded_controller_sensor_without_a_reading_doesnt_count() -> anyhow::Result<()> {
        for (cpu, heat) in [("60000", Heat::Normal), ("108000", Heat::Hot)] {
            let root = sysfs(&[("hwmon0", &cros_ec(cpu))])?;
            add_unreadable_sensor(&root)?;
            assert_eq!(ec_heat(root.path())?, heat, "{cpu}");
        }
        Ok(())
    }

    #[test]
    fn an_embedded_controller_with_limits_needs_a_temperature() -> anyhow::Result<()> {
        let root = sysfs(&[(
            "hwmon0",
            &[
                ("name", "cros_ec"),
                ("temp1_input", "40000"),
                ("temp1_max", "-273000"),
            ],
        )])?;
        add_unreadable_sensor(&root)?;
        assert!(matches!(
            ec_heat(root.path()),
            Err(SysfsError::NoEcTemp(chip)) if chip.ends_with("hwmon0")
        ));
        Ok(())
    }

    #[test]
    fn only_the_embedded_controller_s_temperatures_count() -> anyhow::Result<()> {
        let fan = [("fan1_input", "9000"), ("fan1_max", "5000")];
        let root = sysfs(&[("hwmon0", &[&[("name", "cros_ec")][..], &fan].concat())])?;
        assert_eq!(ec_heat(root.path())?, Heat::Unknown);
        let root = sysfs(&[("hwmon0", &[&cros_ec("60000")[..], &fan].concat())])?;
        assert_eq!(ec_heat(root.path())?, Heat::Normal);
        Ok(())
    }

    #[test]
    fn enodata_and_enodev_mean_missing_but_other_errors_fail() {
        for errno in [rustix::io::Errno::NODATA, rustix::io::Errno::NODEV] {
            let err = io::Error::from_raw_os_error(errno.raw_os_error());
            assert!(is_missing(&err), "{errno:?}");
        }
        assert!(is_missing(&io::Error::from(io::ErrorKind::NotFound)));
        assert!(!is_missing(&io::Error::from(
            io::ErrorKind::PermissionDenied
        )));
    }

    #[test]
    fn rejects_bad_attributes() -> anyhow::Result<()> {
        type Case = (
            &'static [(&'static str, &'static str)],
            fn(&SysfsError) -> bool,
        );
        let cases: [Case; 5] = [
            (&[("type", "Battery"), ("capacity", "lots")], |err| {
                matches!(err, SysfsError::Charge { .. })
            }),
            (&[("type", "Battery"), ("status", "Discharging")], |err| {
                matches!(err, SysfsError::NoCharge(_))
            }),
            // The size is in µWh, so a reading in µAh can't give a share of it.
            (
                &[
                    ("type", "Battery"),
                    ("energy_full", "48000000"),
                    ("charge_now", "3600000"),
                ],
                |err| matches!(err, SysfsError::NoCharge(_)),
            ),
            (
                &[
                    ("type", "Battery"),
                    ("capacity", "50"),
                    ("energy_full", "big"),
                ],
                |err| matches!(err, SysfsError::Number { .. }),
            ),
            (&[("type", "Mains"), ("online", "3")], |err| {
                matches!(err, SysfsError::Online { .. })
            }),
        ];
        for (attributes, expected) in cases {
            let root = sysfs(&[("supply", attributes)])?;
            match power_status_in(root.path()) {
                Err(err) => assert!(expected(&err), "{attributes:?} gave {err:?}"),
                Ok(status) => anyhow::bail!("{attributes:?} parsed as {status:?}"),
            }
        }
        Ok(())
    }
}
