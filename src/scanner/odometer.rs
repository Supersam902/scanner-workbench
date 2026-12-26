use super::{model::unavailable, units::Units};
use crate::diagnostics::Reading;

pub(super) fn kilometers<'a>(rows: impl Iterator<Item = &'a Reading>) -> Option<f64> {
    let mut values = rows
        .filter(|reading| {
            reading.request == "01A6"
                && !unavailable(reading)
                && matches!(reading.unit.as_str(), "kilometers" | "km")
        })
        .filter_map(|reading| reading.numeric)
        .filter(|value| value.is_finite() && *value >= 0.0 && *value < 429_496_729.5);
    let first = values.next()?;
    values
        .all(|value| (value - first).abs() < 0.05)
        .then_some(first)
}

pub(super) fn canonical(kilometers: f64) -> String {
    format!("{kilometers:.1} km")
}

pub(super) fn display(value: &str, units: Units) -> String {
    let Some((number, unit)) = value.trim().rsplit_once(' ') else {
        return value.into();
    };
    if !matches!(unit, "km" | "mi") {
        return value.into();
    }
    let Some(number) = number
        .parse::<f64>()
        .ok()
        .filter(|number| number.is_finite() && *number >= 0.0)
    else {
        return value.into();
    };
    let conversion = units.conversion(unit);
    match conversion.apply(number) {
        Some(number) => format!("{number:.1} {}", units.distance.label()),
        None => value.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::units::Distance;
    use super::*;

    fn reading(request: &str, numeric: f64) -> Reading {
        Reading {
            source: Some(0x7e8),
            request: request.into(),
            name: "Odometer".into(),
            value: numeric.to_string(),
            numeric: Some(numeric),
            unit: "kilometers".into(),
            raw: "41A60012D687".into(),
            status: "ECU responded".into(),
            signal_failure: false,
        }
    }

    #[test]
    fn only_a_valid_agreed_vehicle_odometer_can_fill_the_report() {
        let a = reading("01A6", 123456.7);
        assert_eq!(kilometers([&a].into_iter()), Some(123456.7));
        let b = Reading {
            source: Some(0x7ea),
            ..a.clone()
        };
        assert_eq!(kilometers([&a, &b].into_iter()), Some(123456.7));
        let conflicting = reading("01A6", 123400.0);
        assert_eq!(kilometers([&a, &conflicting].into_iter()), None);
        for (request, value) in [
            ("0131", 1234.0),
            ("0121", 1234.0),
            ("01D3", 1234.0),
            ("01A6", -1.0),
            ("01A6", f64::NAN),
            ("01A6", 429_496_729.5),
        ] {
            assert_eq!(kilometers([&reading(request, value)].into_iter()), None);
        }
        let miles = Units::default();
        assert_eq!(display(&canonical(123456.7), miles), "76712.4 mi");
        let metric = Units {
            distance: Distance::Kilometers,
            ..miles
        };
        assert_eq!(display("123456.7 km", metric), "123456.7 km");
        assert_eq!(display("entered manually", miles), "entered manually");
    }
}
