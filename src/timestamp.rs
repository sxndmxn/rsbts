//! Catalog timestamp conversion.

use std::time::SystemTime;

use crate::{Error, Result, Timestamp};

/// Format a UTC timestamp with the precision and offset of existing catalogs.
#[must_use]
pub fn format_timestamp(timestamp: Timestamp) -> String {
    let fraction = timestamp.subsec_nanosecond();
    let precision = if fraction == 0 {
        0
    } else if fraction % 1_000_000 == 0 {
        3
    } else if fraction % 1_000 == 0 {
        6
    } else {
        9
    };
    let mut value = format!("{timestamp:.precision$}");
    value.pop();
    value.push_str("+00:00");
    value
}

pub fn file_timestamp(time: SystemTime) -> Result<Timestamp> {
    Timestamp::try_from(time).map_err(|error| {
        Error::Import(format!(
            "The file timestamp is outside the supported range. {error}"
        ))
    })
}

pub fn valid_calendar_date(year: i32, month: u8, day: u8) -> bool {
    let (Ok(year), Ok(month), Ok(day)) =
        (i16::try_from(year), i8::try_from(month), i8::try_from(day))
    else {
        return false;
    };
    jiff::civil::Date::new(year, month, day).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_timestamps_keep_their_original_precision() -> Result<()> {
        for value in [
            "2024-01-01T00:00:00+00:00",
            "2024-01-01T00:00:00.120+00:00",
            "2024-01-01T00:00:00.123400+00:00",
            "2024-01-01T00:00:00.123456700+00:00",
            "1969-12-31T23:59:59.999999999+00:00",
        ] {
            let parsed = value
                .parse()
                .map_err(|error| Error::Import(format!("{error}")))?;
            assert_eq!(format_timestamp(parsed), value);
        }
        Ok(())
    }
}
