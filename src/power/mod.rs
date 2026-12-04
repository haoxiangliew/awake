pub(crate) mod linux;
pub(crate) mod macos;

use std::fmt;
use std::str::FromStr;

use thiserror::Error;

use crate::system::Platform;

#[derive(Debug, Error)]
pub(crate) enum PowerError {
    #[error(transparent)]
    MacOs(#[from] macos::BatteryError),

    #[error(transparent)]
    Linux(#[from] linux::SysfsError),

    #[error(transparent)]
    MacOsHeat(#[from] macos::HeatError),
}

pub(crate) fn status(platform: Platform) -> Result<PowerStatus, PowerError> {
    match platform {
        Platform::MacOs => Ok(macos::power_status()?),
        Platform::Linux => Ok(linux::power_status()?),
    }
}

/// How hot the computer is, by the system's own limits. A field is `None` if the system doesn't
/// report that limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Heat {
    /// Whether the system slows the computer down to cool it. Common under load, or with the lid
    /// closed.
    pub(crate) hot: Option<bool>,
    /// Whether slowing the computer down isn't enough, so the system may soon force it to sleep or
    /// shut down.
    pub(crate) overheating: Option<bool>,
}

impl Heat {
    /// The heat of two sources together. A limit counts if either source reports it, and is
    /// reached if either source reached it.
    pub(crate) fn merge(self, other: Self) -> Self {
        Self {
            hot: self.hot.max(other.hot),
            overheating: self.overheating.max(other.overheating),
        }
    }
}

pub(crate) fn heat(platform: Platform) -> Result<Heat, PowerError> {
    match platform {
        Platform::MacOs => Ok(macos::heat()?),
        Platform::Linux => Ok(linux::heat()?),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Percent(u8);

impl Percent {
    const MAX: u8 = 100;

    pub(crate) fn new(value: u8) -> Option<Self> {
        (value <= Self::MAX).then_some(Self(value))
    }

    /// `value`, or 100% if it is more.
    pub(crate) fn capped(value: u8) -> Self {
        Self(value.min(Self::MAX))
    }

    pub(crate) fn get(self) -> u8 {
        self.0
    }

    pub(crate) fn checked_sub(self, other: Self) -> Option<Self> {
        self.0.checked_sub(other.0).map(Self)
    }

    /// `now` as a share of `full`, capped at 100%, because a worn battery can report more than
    /// its full charge. `None` when `full` is 0.
    pub(crate) fn from_ratio(now: u64, full: u64) -> Option<Self> {
        let value = now.saturating_mul(100).checked_div(full)?;
        Self::new(u8::try_from(value.min(u64::from(Self::MAX))).ok()?)
    }
}

impl fmt::Display for Percent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}%", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0:?} is not a percentage from 0 to 100")]
pub(crate) struct InvalidPercent(String);

impl FromStr for Percent {
    type Err = InvalidPercent;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let digits = s.strip_suffix('%').unwrap_or(s);
        digits
            .parse()
            .ok()
            .and_then(Self::new)
            .ok_or_else(|| InvalidPercent(s.to_owned()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Ac,
    /// A charger that is plugged in, but the battery still drains. The battery limit applies,
    /// but the `--unplugged` count restarts.
    WeakCharger,
    Battery,
    /// An external UPS. The internal battery, if any, doesn't drain.
    Ups,
    /// The battery doesn't say whether it drains, and no charger is listed. The battery limit
    /// applies, in case it drains.
    Unknown,
}

impl Source {
    pub(crate) fn may_drain(self) -> bool {
        match self {
            Self::WeakCharger | Self::Battery | Self::Unknown => true,
            Self::Ac | Self::Ups => false,
        }
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Ac => "AC power",
            Self::WeakCharger => "a weak charger",
            Self::Battery => "battery power",
            Self::Ups => "UPS power",
            Self::Unknown => "an unknown power source",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PowerStatus {
    pub(crate) source: Source,
    /// `None` without a battery, or on AC power when a battery reports no charge. Always `Some`
    /// when the battery may be draining.
    pub(crate) battery: Option<Percent>,
}

impl PowerStatus {
    pub(crate) fn below(self, min: Percent) -> Option<Percent> {
        self.battery
            .filter(|&charge| self.source.may_drain() && charge < min)
    }
}

impl fmt::Display for PowerStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.battery {
            Some(charge) => write!(f, "on {}, {charge}", self.source),
            None => write!(f, "on {}", self.source),
        }
    }
}

#[cfg(test)]
pub(crate) fn percent(value: u8) -> anyhow::Result<Percent> {
    Percent::new(value).ok_or_else(|| anyhow::anyhow!("{value} is out of range"))
}

#[cfg(test)]
pub(crate) fn heat_of(hot: Option<bool>, overheating: Option<bool>) -> Heat {
    Heat { hot, overheating }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_parses_with_or_without_sign() -> anyhow::Result<()> {
        assert_eq!("0".parse::<Percent>()?, percent(0)?);
        assert_eq!("85%".parse::<Percent>()?, percent(85)?);
        assert_eq!("100".parse::<Percent>()?, percent(100)?);
        for bad in ["", "%", "101", "-1", "50%%", " 50", "5.5", "abc"] {
            assert!(bad.parse::<Percent>().is_err(), "{bad:?} parsed");
        }
        Ok(())
    }

    #[test]
    fn percent_from_a_ratio() -> anyhow::Result<()> {
        assert_eq!(Percent::from_ratio(36, 48), Some(percent(75)?));
        assert_eq!(Percent::from_ratio(50, 48), Some(percent(100)?));
        assert_eq!(Percent::from_ratio(0, 48), Some(percent(0)?));
        assert_eq!(Percent::from_ratio(10, 0), None);
        Ok(())
    }

    #[test]
    fn a_capped_percent_is_at_most_full() -> anyhow::Result<()> {
        assert_eq!(Percent::capped(0), percent(0)?);
        assert_eq!(Percent::capped(100), percent(100)?);
        assert_eq!(Percent::capped(101), percent(100)?);
        Ok(())
    }

    #[test]
    fn percent_subtracts_down_to_zero() -> anyhow::Result<()> {
        assert_eq!(percent(85)?.checked_sub(percent(20)?), Some(percent(65)?));
        assert_eq!(percent(20)?.checked_sub(percent(20)?), Some(percent(0)?));
        assert_eq!(percent(19)?.checked_sub(percent(20)?), None);
        Ok(())
    }

    #[test]
    fn only_a_battery_that_may_drain_hits_the_limit() -> anyhow::Result<()> {
        let min = percent(20)?;
        let status = |source, charge| PowerStatus {
            source,
            battery: Some(charge),
        };

        assert_eq!(
            status(Source::Battery, percent(19)?).below(min),
            Some(percent(19)?)
        );
        assert_eq!(
            status(Source::Unknown, percent(19)?).below(min),
            Some(percent(19)?)
        );
        assert_eq!(status(Source::Battery, percent(20)?).below(min), None);
        assert_eq!(status(Source::Ac, percent(5)?).below(min), None);
        assert_eq!(status(Source::Ups, percent(5)?).below(min), None);
        let desktop = PowerStatus {
            source: Source::Ac,
            battery: None,
        };
        assert_eq!(desktop.below(min), None);
        Ok(())
    }

    #[test]
    fn status_display() -> anyhow::Result<()> {
        let laptop = PowerStatus {
            source: Source::Battery,
            battery: Some(percent(85)?),
        };
        assert_eq!(laptop.to_string(), "on battery power, 85%");
        let desktop = PowerStatus {
            source: Source::Ac,
            battery: None,
        };
        assert_eq!(desktop.to_string(), "on AC power");
        Ok(())
    }
}
