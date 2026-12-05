//! Excel serial-date policy and semantic values.

use crate::error::InputError;
use crate::{XllError, XllResult};

/// Gregorian calendar components returned by an Excel serial-date conversion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct CalendarDate {
    /// Gregorian year.
    pub year: i16,
    /// Month in 1..=12.
    pub month: i8,
    /// Day of month in 1..=31.
    pub day: i8,
}

/// The workbook convention used to interpret an Excel serial date.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ExcelDateSystem {
    /// The workbook setting has not yet been resolved by the caller.
    #[default]
    Workbook,
    /// The 1900 system, including Excel's fictitious 1900-02-29.
    Windows1900,
    /// The 1904 system, whose serial zero is 1904-01-01.
    Mac1904,
}

/// A finite Excel serial paired with an explicit or unresolved date system.
///
/// The type retains the serial without converting it to a civil date. Calendar
/// conversion requires an explicit date system and supports Gregorian years
/// `1..=9999`; it rejects Excel's fictitious 1900-02-29.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExcelSerialDate {
    pub(super) serial: f64,
    pub(super) date_system: ExcelDateSystem,
}

impl ExcelSerialDate {
    /// Creates a serial date, rejecting non-finite numbers.
    pub fn new(serial: f64, date_system: ExcelDateSystem) -> XllResult<Self> {
        if !serial.is_finite() {
            return Err(XllError::input("date", InputError::NonFinite));
        }
        Ok(Self {
            serial,
            date_system,
        })
    }

    /// Creates a midnight serial from a Gregorian year, month, and day.
    ///
    /// Years must be in `1..=9999`, and the date must exist in the Gregorian
    /// calendar. `Workbook` is rejected because its epoch is unresolved.
    /// Dates preceding the selected epoch produce negative serials.
    /// Component types match Jiff's civil-date constructor.
    pub fn from_ymd(
        year: i16,
        month: i8,
        day: i8,
        date_system: ExcelDateSystem,
    ) -> XllResult<Self> {
        let epoch = date_epoch(date_system)?;
        if !(1..=9999).contains(&year)
            || !(1..=12).contains(&month)
            || day < 1
            || day > days_in_month(year, month)
        {
            return Err(date_out_of_range());
        }
        let ordinal = days_before_year(year)
            + DAYS_BEFORE_MONTH[month as usize - 1]
            + i32::from(month > 2 && is_leap_year(year))
            + i32::from(day)
            - 1;
        let fictitious_day =
            i32::from(date_system == ExcelDateSystem::Windows1900 && ordinal >= MARCH_1900);
        Self::new(f64::from(ordinal - epoch + fictitious_day), date_system)
    }

    /// Returns the Gregorian year, month, and day of the serial's floor.
    ///
    /// The fractional day is ignored, including for negative serials: `-0.25`
    /// belongs to the day preceding serial zero. An unresolved `Workbook`
    /// convention, the fictitious 1900 leap day, and dates outside years
    /// `1..=9999` return an error.
    /// The returned component types match [`Self::from_ymd`].
    pub fn to_ymd(self) -> XllResult<CalendarDate> {
        self.calendar_day()
            .map(|(year, month, day)| CalendarDate { year, month, day })
    }

    fn calendar_day(self) -> XllResult<(i16, i8, i8)> {
        let epoch = date_epoch(self.date_system)?;
        let serial_day = self.serial.floor();
        if self.is_fictitious_1900_leap_day() {
            return Err(XllError::input(
                "date",
                InputError::Malformed("1900-02-29 is not a Gregorian date"),
            ));
        }
        let fictitious_day =
            i32::from(self.date_system == ExcelDateSystem::Windows1900 && serial_day >= 61.0);
        let ordinal = serial_day + f64::from(epoch - fictitious_day);
        if !(0.0..f64::from(days_before_year(10000))).contains(&ordinal) {
            return Err(date_out_of_range());
        }
        let ordinal = ordinal as i32;
        // Find the containing year without narrowing an unchecked serial or
        // depending on a platform-sized integer.
        let mut year: i16 = 1;
        let mut end: i16 = 10000;
        while year + 1 < end {
            let middle = year + (end - year) / 2;
            if days_before_year(middle) <= ordinal {
                year = middle;
            } else {
                end = middle;
            }
        }
        let mut day = ordinal - days_before_year(year);
        let mut month = 1;
        while day >= i32::from(days_in_month(year, month)) {
            day -= i32::from(days_in_month(year, month));
            month += 1;
        }
        // Calendar decomposition bounds the one-based day to 1..=31 before
        // narrowing the remaining day count to a day-of-month component.
        Ok((year, month, (day + 1) as i8))
    }

    /// Creates a midnight serial from a Jiff civil date.
    ///
    /// This requires the `jiff` feature. The same explicit date-system and
    /// year-range rules as [`Self::from_ymd`] apply. Jiff dates in year zero or
    /// before the common era are rejected.
    #[cfg(feature = "jiff")]
    pub fn from_jiff(date: jiff::civil::Date, date_system: ExcelDateSystem) -> XllResult<Self> {
        Self::from_ymd(date.year(), date.month(), date.day(), date_system)
    }

    /// Converts the serial's calendar day to a Jiff civil date.
    ///
    /// This requires the `jiff` feature. The fractional day is discarded using
    /// floor, and the same failure rules as [`Self::to_ymd`] apply.
    ///
    /// ```
    /// # #[cfg(feature = "jiff")]
    /// # fn example() -> xlfn::XllResult<()> {
    /// use xlfn::value::{ExcelDateSystem, ExcelSerialDate};
    ///
    ///
    /// let calendar = jiff::civil::Date::new(2026, 10, 5).unwrap();
    /// let serial = ExcelSerialDate::from_jiff(calendar, ExcelDateSystem::Windows1900)?;
    /// assert_eq!(serial.serial(), 46300.0);
    /// assert_eq!(serial.to_jiff()?, calendar);
    /// # Ok(())
    /// # }
    /// # #[cfg(feature = "jiff")]
    /// # example().unwrap();
    /// ```
    #[cfg(feature = "jiff")]
    pub fn to_jiff(self) -> XllResult<jiff::civil::Date> {
        let date = self.to_ymd()?;
        jiff::civil::Date::new(date.year, date.month, date.day).map_err(|_| date_out_of_range())
    }

    /// Returns the original finite serial, including its fractional day.
    #[must_use]
    pub const fn serial(self) -> f64 {
        self.serial
    }

    /// Returns the date convention, which may still be unresolved.
    #[must_use]
    pub const fn date_system(self) -> ExcelDateSystem {
        self.date_system
    }

    /// Attaches a date convention without changing the serial.
    ///
    /// This reinterprets the stored number; it does not preserve a calendar date
    /// by shifting the serial between epochs. For a workbook setting, use
    /// [`MacroSheetContext::workbook_date_system`](crate::addin::MacroSheetContext::workbook_date_system).
    #[must_use]
    pub const fn with_date_system(mut self, date_system: ExcelDateSystem) -> Self {
        self.date_system = date_system;
        self
    }

    /// Detects the fictitious leap day in the 1900 system (serial day 60).
    #[must_use]
    pub fn is_fictitious_1900_leap_day(self) -> bool {
        self.date_system == ExcelDateSystem::Windows1900 && self.serial.floor() == 60.0
    }

    /// Returns the Euclidean remainder of the serial modulo one day.
    ///
    /// The result is normally in `[0, 1)`, including for negative serials.
    /// Floating-point rounding can yield `1.0` for a small negative serial.
    #[must_use]
    pub fn fractional_day(self) -> f64 {
        self.serial.rem_euclid(1.0)
    }
}

const DAYS_BEFORE_MONTH: [i32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
const MARCH_1900: i32 = days_before_year(1900) + 59;

const fn is_leap_year(year: i16) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

const fn days_before_year(year: i16) -> i32 {
    // Years remain i16 throughout calendar handling, but the cumulative day
    // count through year 9999 exceeds i16. Widen only this arithmetic.
    let previous = year as i32 - 1;
    365 * previous + previous / 4 - previous / 100 + previous / 400
}

const fn days_in_month(year: i16, month: i8) -> i8 {
    match month {
        2 if is_leap_year(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn date_epoch(date_system: ExcelDateSystem) -> XllResult<i32> {
    match date_system {
        ExcelDateSystem::Windows1900 => Ok(days_before_year(1900) - 1),
        ExcelDateSystem::Mac1904 => Ok(days_before_year(1904)),
        ExcelDateSystem::Workbook => Err(XllError::input(
            "date",
            InputError::Malformed("resolve the workbook date system before calendar conversion"),
        )),
    }
}

fn date_out_of_range() -> XllError {
    XllError::input("date", InputError::OutOfRange)
}

#[cfg(test)]
mod tests {
    use super::{CalendarDate, ExcelDateSystem, ExcelSerialDate};

    #[test]
    fn known_calendar_dates_cover_both_epochs_and_the_1900_gap() {
        for (system, dates) in [
            (
                ExcelDateSystem::Windows1900,
                [
                    ((1899, 12, 30), -1.0),
                    ((1899, 12, 31), 0.0),
                    ((1900, 1, 1), 1.0),
                    ((1900, 2, 28), 59.0),
                    ((1900, 3, 1), 61.0),
                    ((1904, 1, 1), 1462.0),
                    ((2026, 10, 5), 46300.0),
                ],
            ),
            (
                ExcelDateSystem::Mac1904,
                [
                    ((1899, 12, 30), -1462.0),
                    ((1899, 12, 31), -1461.0),
                    ((1900, 1, 1), -1460.0),
                    ((1900, 2, 28), -1402.0),
                    ((1900, 3, 1), -1401.0),
                    ((1904, 1, 1), 0.0),
                    ((2026, 10, 5), 44838.0),
                ],
            ),
        ] {
            for ((year, month, day), serial) in dates {
                let date = ExcelSerialDate::from_ymd(year, month, day, system).unwrap();
                assert_eq!(date.serial(), serial);
                assert_eq!(date.to_ymd().unwrap(), CalendarDate { year, month, day });
                assert_eq!(date.date_system(), system);
            }
        }
    }

    #[test]
    fn calendar_conversion_rejects_unresolved_and_fictitious_dates() {
        assert!(ExcelSerialDate::from_ymd(2026, 10, 5, ExcelDateSystem::Workbook).is_err());
        assert!(
            ExcelSerialDate::new(46300.0, ExcelDateSystem::Workbook)
                .unwrap()
                .to_ymd()
                .is_err()
        );
        for serial in [60.0, 60.5, 60.999_999] {
            let fake = ExcelSerialDate::new(serial, ExcelDateSystem::Windows1900).unwrap();
            assert!(fake.is_fictitious_1900_leap_day());
            assert!(fake.to_ymd().is_err());
        }
        assert!(ExcelSerialDate::from_ymd(1900, 2, 29, ExcelDateSystem::Windows1900).is_err());
        assert_eq!(
            ExcelSerialDate::new(60.5, ExcelDateSystem::Mac1904)
                .unwrap()
                .to_ymd()
                .unwrap(),
            CalendarDate {
                year: 1904,
                month: 3,
                day: 1
            }
        );
    }

    #[test]
    fn calendar_conversion_checks_dates_and_year_bounds_before_arithmetic() {
        for system in [ExcelDateSystem::Windows1900, ExcelDateSystem::Mac1904] {
            for (year, month, day) in [
                (i16::MIN, 1, 1),
                (i16::MAX, 1, 1),
                (0, 1, 1),
                (10000, 1, 1),
                (2026, 0, 1),
                (2026, i8::MIN, 1),
                (2026, i8::MAX, 1),
                (2026, 1, 0),
                (2026, 1, i8::MIN),
                (2026, 1, i8::MAX),
                (2026, 4, 31),
                (1900, 2, 29),
                (2100, 2, 29),
            ] {
                assert!(ExcelSerialDate::from_ymd(year, month, day, system).is_err());
            }
            assert_eq!(
                ExcelSerialDate::from_ymd(2000, 2, 29, system)
                    .unwrap()
                    .to_ymd()
                    .unwrap(),
                CalendarDate {
                    year: 2000,
                    month: 2,
                    day: 29
                }
            );
            let minimum = ExcelSerialDate::from_ymd(1, 1, 1, system).unwrap();
            let maximum = ExcelSerialDate::from_ymd(9999, 12, 31, system).unwrap();
            assert_eq!(
                minimum.to_ymd().unwrap(),
                CalendarDate {
                    year: 1,
                    month: 1,
                    day: 1
                }
            );
            assert_eq!(
                maximum.to_ymd().unwrap(),
                CalendarDate {
                    year: 9999,
                    month: 12,
                    day: 31
                }
            );
            for serial in [
                minimum.serial() - 1.0,
                maximum.serial() + 1.0,
                f64::MIN,
                f64::MAX,
            ] {
                assert!(
                    ExcelSerialDate::new(serial, system)
                        .unwrap()
                        .to_ymd()
                        .is_err()
                );
            }
            assert_eq!(
                ExcelSerialDate::new(maximum.serial() + 0.75, system)
                    .unwrap()
                    .to_ymd()
                    .unwrap(),
                CalendarDate {
                    year: 9999,
                    month: 12,
                    day: 31
                }
            );
        }
    }

    #[test]
    fn fractional_serials_use_floor_even_near_negative_zero() {
        for serial in [-0.25, -f64::EPSILON / 4.0] {
            let date = ExcelSerialDate::new(serial, ExcelDateSystem::Windows1900).unwrap();
            assert_eq!(
                date.to_ymd().unwrap(),
                CalendarDate {
                    year: 1899,
                    month: 12,
                    day: 30
                }
            );
        }
        assert_eq!(
            ExcelSerialDate::new(-f64::EPSILON / 4.0, ExcelDateSystem::Windows1900)
                .unwrap()
                .fractional_day(),
            1.0
        );
        assert_eq!(
            ExcelSerialDate::new(61.75, ExcelDateSystem::Windows1900)
                .unwrap()
                .to_ymd()
                .unwrap(),
            CalendarDate {
                year: 1900,
                month: 3,
                day: 1
            }
        );
    }

    #[test]
    fn explicit_argument_context_labels_every_calendar_failure() {
        for (serial, system) in [
            (1.0, ExcelDateSystem::Workbook),
            (60.5, ExcelDateSystem::Windows1900),
            (f64::MAX, ExcelDateSystem::Mac1904),
        ] {
            let date = ExcelSerialDate::new(serial, system).unwrap();
            assert!(matches!(
                (date
                    .to_ymd()
                    .map_err(|error| error.with_argument("settlement")))
                .as_ref()
                .map_err(crate::error::construct::view),
                Err(crate::error::construct::ErrorView::Input {
                    argument: "settlement",
                    ..
                })
            ));
            #[cfg(feature = "jiff")]
            assert!(matches!(
                (date
                    .to_jiff()
                    .map_err(|error| error.with_argument("settlement")))
                .as_ref()
                .map_err(crate::error::construct::view),
                Err(crate::error::construct::ErrorView::Input {
                    argument: "settlement",
                    ..
                })
            ));
        }
        let date = ExcelSerialDate::new(61.999_999, ExcelDateSystem::Windows1900).unwrap();
        assert_eq!(
            date.to_ymd()
                .map_err(|error| error.with_argument("settlement"))
                .unwrap(),
            CalendarDate {
                year: 1900,
                month: 3,
                day: 1
            }
        );
    }

    #[cfg(feature = "jiff")]
    #[test]
    fn jiff_conversion_matches_independent_calendar_arithmetic() {
        use jiff::civil::Date;

        let windows_epoch = Date::new(1899, 12, 31).unwrap();
        let mac_epoch = Date::new(1904, 1, 1).unwrap();
        let march_1900 = Date::new(1900, 3, 1).unwrap();
        for year in [
            1, 4, 99, 100, 400, 1600, 1700, 1899, 1900, 1904, 2000, 2026, 2100, 9999,
        ] {
            for month in 1..=12 {
                for day in 1..=31 {
                    let Ok(calendar) = Date::new(year, month, day) else {
                        continue;
                    };
                    for (system, epoch) in [
                        (ExcelDateSystem::Windows1900, windows_epoch),
                        (ExcelDateSystem::Mac1904, mac_epoch),
                    ] {
                        let expected = calendar.since(epoch).unwrap().get_days()
                            + i32::from(
                                system == ExcelDateSystem::Windows1900 && calendar >= march_1900,
                            );
                        let date = ExcelSerialDate::from_jiff(calendar, system).unwrap();
                        assert_eq!(date.serial(), f64::from(expected));
                        assert_eq!(date.to_jiff().unwrap(), calendar);
                    }
                }
            }
        }
    }

    #[cfg(feature = "jiff")]
    #[test]
    fn jiff_conversion_preserves_excel_date_policies() {
        use jiff::civil::Date;

        for system in [ExcelDateSystem::Windows1900, ExcelDateSystem::Mac1904] {
            for year in [-9999, -1, 0] {
                let calendar = Date::new(year, 1, 1).unwrap();
                assert!(ExcelSerialDate::from_jiff(calendar, system).is_err());
            }
            for calendar in [Date::new(1, 1, 1).unwrap(), Date::MAX] {
                let date = ExcelSerialDate::from_jiff(calendar, system).unwrap();
                assert_eq!(date.to_jiff().unwrap(), calendar);
                assert_eq!(
                    ExcelSerialDate::new(date.serial() + 0.75, system)
                        .unwrap()
                        .to_jiff()
                        .unwrap(),
                    calendar,
                );
            }
        }
        let calendar = Date::new(2026, 10, 5).unwrap();
        assert!(ExcelSerialDate::from_jiff(calendar, ExcelDateSystem::Workbook).is_err());
        assert!(
            ExcelSerialDate::new(46300.0, ExcelDateSystem::Workbook)
                .unwrap()
                .to_jiff()
                .is_err()
        );
        for serial in [60.0, 60.5, 60.999_999] {
            assert!(
                ExcelSerialDate::new(serial, ExcelDateSystem::Windows1900)
                    .unwrap()
                    .to_jiff()
                    .is_err()
            );
        }
        assert_eq!(
            ExcelSerialDate::new(60.5, ExcelDateSystem::Mac1904)
                .unwrap()
                .to_jiff()
                .unwrap(),
            Date::new(1904, 3, 1).unwrap()
        );
        for serial in [-0.25, -f64::EPSILON / 4.0] {
            assert_eq!(
                ExcelSerialDate::new(serial, ExcelDateSystem::Windows1900)
                    .unwrap()
                    .to_jiff()
                    .unwrap(),
                Date::new(1899, 12, 30).unwrap()
            );
        }
    }
}
