use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use crate::diagnostics::Reading;

macro_rules! choice {
    ($name:ident, $first:ident => $label:literal $(, $variant:ident => $other:literal)* $(,)?) => {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { #[default] $first, $($variant,)* }
        impl $name {
            pub const ALL: &'static [Self] = &[Self::$first, $(Self::$variant,)*];
            pub fn label(self) -> &'static str {
                match self { Self::$first => $label, $(Self::$variant => $other,)* }
            }
        }
    };
}

choice!(Speed, Mph => "mph", Kmh => "km/h");
choice!(MassFlow, GramsPerSecond => "g/s", KilogramsPerHour => "kg/h", PoundsPerMinute => "lb/min");
choice!(Temperature, Fahrenheit => "°F", Celsius => "°C");
choice!(Pressure, Psi => "psi", Kpa => "kPa", Bar => "bar");
choice!(Distance, Miles => "mi", Kilometers => "km");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Units {
    pub speed: Speed,
    pub mass_flow: MassFlow,
    pub temperature: Temperature,
    pub pressure: Pressure,
    pub distance: Distance,
}

#[derive(Clone, Copy)]
pub(super) struct Conversion {
    scale: f64,
    offset: f64,
    unit: Option<&'static str>,
}

impl Conversion {
    pub(super) const IDENTITY: Self = Self {
        scale: 1.0,
        offset: 0.0,
        unit: None,
    };

    pub(super) fn apply(self, value: f64) -> Option<f64> {
        let value = value * self.scale + self.offset;
        value.is_finite().then_some(value)
    }

    pub(super) fn unit(self, original: &str) -> &str {
        self.unit.unwrap_or(original)
    }
}

impl Units {
    pub(super) fn summary(self) -> String {
        format!(
            "{} · {} · {} · {} · {}",
            self.speed.label(),
            self.mass_flow.label(),
            self.temperature.label(),
            self.pressure.label(),
            self.distance.label()
        )
    }

    pub(super) fn conversion(self, unit: &str) -> Conversion {
        if let Some(source) = temperature_unit(unit) {
            let (scale, offset) = if source == Temperature::Fahrenheit {
                (5.0 / 9.0, -32.0 * 5.0 / 9.0)
            } else {
                (1.0, 0.0)
            };
            return if self.temperature == Temperature::Fahrenheit {
                Conversion {
                    scale: scale * 1.8,
                    offset: offset * 1.8 + 32.0,
                    unit: Some("°F"),
                }
            } else {
                Conversion {
                    scale,
                    offset,
                    unit: Some("°C"),
                }
            };
        }
        let linear = |source: f64, target: f64, unit| Conversion {
            scale: source / target,
            offset: 0.0,
            unit: Some(unit),
        };
        match unit {
            "kilometersPerHour" | "km/h" | "kph" | "milesPerHour" | "mph" => {
                let source = if matches!(unit, "milesPerHour" | "mph") {
                    1.609344
                } else {
                    1.0
                };
                linear(
                    source,
                    if self.speed == Speed::Mph {
                        1.609344
                    } else {
                        1.0
                    },
                    self.speed.label(),
                )
            }
            "gramsPerSecond" | "g/s" | "kilogramsPerHour" | "kg/h" | "kg/s" | "lb/min"
            | "poundsPerMinute" => {
                let source = match unit {
                    "kilogramsPerHour" | "kg/h" => 1.0 / 3.6,
                    "kg/s" => 1000.0,
                    "lb/min" | "poundsPerMinute" => 453.59237 / 60.0,
                    _ => 1.0,
                };
                let target = match self.mass_flow {
                    MassFlow::GramsPerSecond => 1.0,
                    MassFlow::KilogramsPerHour => 1.0 / 3.6,
                    MassFlow::PoundsPerMinute => 453.59237 / 60.0,
                };
                linear(source, target, self.mass_flow.label())
            }
            "kilopascal" | "kPa" | "Pa" | "bar" | "psi" | "poundsPerSquareInch" => {
                let source = match unit {
                    "Pa" => 0.001,
                    "bar" => 100.0,
                    "psi" | "poundsPerSquareInch" => 6.894_757_293_168,
                    _ => 1.0,
                };
                let target = match self.pressure {
                    Pressure::Kpa => 1.0,
                    Pressure::Psi => 6.894_757_293_168,
                    Pressure::Bar => 100.0,
                };
                linear(source, target, self.pressure.label())
            }
            "kilometers" | "km" | "meters" | "m" | "miles" | "mi" => {
                let source = match unit {
                    "meters" | "m" => 0.001,
                    "miles" | "mi" => 1.609344,
                    _ => 1.0,
                };
                linear(
                    source,
                    if self.distance == Distance::Miles {
                        1.609344
                    } else {
                        1.0
                    },
                    self.distance.label(),
                )
            }
            _ => Conversion::IDENTITY,
        }
    }

    pub(super) fn reading<'a>(self, reading: &'a Reading) -> Cow<'a, Reading> {
        let conversion = self.conversion(&reading.unit);
        if conversion.unit.is_none() {
            return Cow::Borrowed(reading);
        }
        if conversion.scale == 1.0 && conversion.offset == 0.0 {
            if conversion.unit(&reading.unit) == reading.unit {
                return Cow::Borrowed(reading);
            }
            let mut display = reading.clone();
            display.unit = conversion.unit(&reading.unit).to_owned();
            return Cow::Owned(display);
        }
        let limits = if super::model::is_monitor_result(reading) {
            monitor_limits(&reading.value)
        } else {
            None
        };
        let parsed = reading.value.parse::<f64>().ok();
        // Convert a recognized monitor measurement and both bounds together.
        // Unrecognized annotations retain their original units and text.
        if parsed.is_none()
            && limits.is_none()
            && (reading.numeric.is_some() || !super::model::unavailable(reading))
        {
            return Cow::Borrowed(reading);
        }
        let mut display = reading.clone();
        display.unit = conversion.unit(&reading.unit).to_owned();
        if let Some((minimum, maximum)) = limits {
            let measurement = reading
                .numeric
                .or_else(|| reading.value.split_once(" (min ")?.0.parse().ok());
            let converted = measurement
                .and_then(|number| conversion.apply(number))
                .zip(conversion.apply(minimum))
                .zip(conversion.apply(maximum));
            let Some(((number, minimum), maximum)) = converted else {
                return Cow::Borrowed(reading);
            };
            display.numeric = reading.numeric.map(|_| number);
            display.value = format!(
                "{} (min {}, max {})",
                format_number(number),
                format_number(minimum),
                format_number(maximum)
            );
        } else if let Some(number) = reading.numeric.or(parsed) {
            if let Some(number) = conversion.apply(number) {
                display.numeric = reading.numeric.map(|_| number);
                display.value = format_number(number);
            } else {
                display.numeric = None;
                display.value = "Outside display range".into();
            }
        }
        Cow::Owned(display)
    }

    pub(super) fn snapshot(self, snapshot: &super::model::Snapshot) -> super::model::Snapshot {
        let mut display = snapshot.clone();
        display.vehicle.odometer = super::odometer::display(&snapshot.vehicle.odometer, self);
        for row in display.rows.iter_mut().chain(&mut display.failures) {
            row.reading = self.reading(&row.reading).into_owned();
        }
        display
    }
}

fn temperature_unit(unit: &str) -> Option<Temperature> {
    match unit.trim().to_ascii_lowercase().as_str() {
        "celsius" | "degreescelsius" | "degrees celsius" | "degc" | "deg c" | "c" | "°c"
        | "° c" | "℃" => Some(Temperature::Celsius),
        "fahrenheit" | "degreesfahrenheit" | "degrees fahrenheit" | "degf" | "deg f" | "f"
        | "°f" | "° f" | "℉" => Some(Temperature::Fahrenheit),
        _ => None,
    }
}

fn monitor_limits(value: &str) -> Option<(f64, f64)> {
    let (_, bounds) = value.split_once(" (min ")?;
    let (minimum, maximum) = bounds.strip_suffix(')')?.split_once(", max ")?;
    Some((minimum.parse().ok()?, maximum.parse().ok()?))
}

pub(super) fn format_number(number: f64) -> String {
    let rounded = format!("{number:.2}");
    if number != 0.0 && rounded.parse() == Ok(0.0) {
        format!("{number:.6e}")
    } else {
        rounded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn psi_defaults_only_when_pressure_is_unspecified() {
        use super::super::profiles::UserProfile;
        use serde_json::json;

        assert_eq!(Pressure::default(), Pressure::Psi);
        assert_eq!(UserProfile::default().units.pressure, Pressure::Psi);
        let missing: UserProfile =
            serde_json::from_value(json!({"units": {"temperature": "celsius"}})).unwrap();
        assert_eq!(missing.units.pressure, Pressure::Psi);
        assert_eq!(missing.units.temperature, Temperature::Celsius);
        for (key, pressure, label, expected) in [
            ("psi", Pressure::Psi, "psi", 14.503_773_773),
            ("kpa", Pressure::Kpa, "kPa", 100.0),
            ("bar", Pressure::Bar, "bar", 1.0),
        ] {
            let profile: UserProfile =
                serde_json::from_value(json!({"units": {"pressure": key}})).unwrap();
            assert_eq!(profile.units.pressure, pressure);
            let saved = serde_json::to_value(&profile).unwrap();
            assert_eq!(saved["units"]["pressure"], key);
            assert_eq!(
                serde_json::from_value::<UserProfile>(saved).unwrap(),
                profile
            );
            let conversion = profile.units.conversion("kilopascal");
            assert_eq!(conversion.unit("kilopascal"), label);
            assert!((conversion.apply(100.0).unwrap() - expected).abs() < 1e-8);
        }
    }

    #[test]
    fn bundled_kg_per_hour_pids_follow_airflow_preferences_without_rewriting_samples() {
        use crate::adapter::DiagnosticResponse;

        // Each mass flow field decodes to 3.6 kg/h, including both EGR channels.
        let replies: &[&[u8]] = &[
            &[0x41, 0x9e, 0, 18],
            &[0x41, 0xac, 3, 0, 0x2e, 0xe0],
            &[0x41, 0xaf, 0, 72],
            &[0x41, 0xb0, 3, 0, 72, 0, 72],
            &[0x41, 0xd7, 7, 0, 0, 0x2e, 0xe0],
        ];
        let mut tested = 0;
        for payload in replies {
            let query = super::super::generic_catalog()
                .iter()
                .find(|query| query.bytes == [1, payload[1]])
                .unwrap();
            let reply = DiagnosticResponse::new(Some(0x7e8), payload.to_vec());
            let rows = crate::diagnostics::decode(query, &reply, true).unwrap();
            for row in rows.iter().filter(|r| r.unit == "kilogramsPerHour") {
                tested += 1;
                let original = row.clone();
                assert_eq!(row.numeric, Some(3.6));
                for (mass_flow, label, expected) in [
                    (MassFlow::GramsPerSecond, "g/s", 1.0),
                    (MassFlow::PoundsPerMinute, "lb/min", 60.0 / 453.59237),
                    (MassFlow::KilogramsPerHour, "kg/h", 3.6),
                ] {
                    let units = Units {
                        mass_flow,
                        ..Default::default()
                    };
                    let display = units.reading(row);
                    assert_eq!(display.unit, label);
                    assert!((display.numeric.unwrap() - expected).abs() < 1e-10);
                    assert_eq!(display.raw, original.raw);
                    assert_eq!(row, &original);
                }
            }
        }
        assert_eq!(tested, 6);
    }

    #[test]
    fn profile_units_convert_speed_flow_temperature_pressure_and_distance() {
        let units = Units {
            speed: Speed::Mph,
            mass_flow: MassFlow::PoundsPerMinute,
            temperature: Temperature::Fahrenheit,
            pressure: Pressure::Psi,
            distance: Distance::Miles,
        };
        let close = |actual: Option<f64>, expected: f64| {
            assert!((actual.unwrap() - expected).abs() < 0.000_001)
        };
        close(
            units.conversion("kilometersPerHour").apply(100.0),
            62.1371192237,
        );
        close(
            units.conversion("gramsPerSecond").apply(453.59237 / 60.0),
            1.0,
        );
        close(units.conversion("celsius").apply(-40.0), -40.0);
        close(units.conversion("celsius").apply(100.0), 212.0);
        close(units.conversion("kilopascal").apply(100.0), 14.503773773);
        close(units.conversion("kilometers").apply(1.609344), 1.0);
        let metric = Units {
            speed: Speed::Kmh,
            temperature: Temperature::Celsius,
            distance: Distance::Kilometers,
            ..Default::default()
        };
        close(metric.conversion("mph").apply(1.0), 1.609344);
        close(metric.conversion("°F").apply(212.0), 100.0);
        close(
            Units {
                mass_flow: MassFlow::KilogramsPerHour,
                ..Default::default()
            }
            .conversion("g/s")
            .apply(10.0),
            36.0,
        );
        assert!(units.conversion("km/h").apply(f64::MAX).is_some());
        assert!(metric.conversion("mph").apply(f64::MAX).is_none());
    }

    #[test]
    fn display_conversion_preserves_original_evidence_and_structured_limits() {
        let reading = Reading {
            source: Some(0x7e8),
            request: "010D".into(),
            name: "Vehicle speed".into(),
            value: "100".into(),
            unit: "kilometersPerHour".into(),
            numeric: Some(100.0),
            raw: "410D64".into(),
            status: "ECU responded".into(),
            signal_failure: false,
        };
        let units = Units {
            speed: Speed::Mph,
            ..Default::default()
        };
        let display = units.reading(&reading);
        assert_eq!(display.value, "62.14");
        assert_eq!(display.unit, "mph");
        assert_eq!(display.raw, reading.raw);
        assert_eq!(reading.value, "100");
        let again = units.reading(&display);
        assert_eq!(again.value, "62.14");
        let structured = Reading {
            value: "100 [limits 90..110]".into(),
            ..reading.clone()
        };
        assert_eq!(units.reading(&structured).value, structured.value);
        assert_eq!(units.reading(&structured).unit, structured.unit);
        let missing = Reading {
            value: "Unavailable".into(),
            numeric: None,
            ..reading
        };
        assert_eq!(units.reading(&missing).value, "Unavailable");
        assert_eq!(units.reading(&missing).unit, "mph");
        assert_ne!(format_number(0.000_000_1), "0.00");
    }

    #[test]
    fn numeric_monitor_values_use_the_selected_units() {
        let units = Units {
            pressure: Pressure::Psi,
            ..Default::default()
        };
        let monitor = Reading {
            source: Some(0x7e8),
            request: "0621".into(),
            name: "Pressure monitor".into(),
            value: "100".into(),
            unit: "kilopascal".into(),
            numeric: Some(100.0),
            raw: "4621".into(),
            status: "PASS".into(),
            signal_failure: false,
        };
        assert_eq!(units.reading(&monitor).value, "14.50");
        assert_eq!(units.reading(&monitor).unit, "psi");
    }

    #[test]
    fn fahrenheit_converts_aliases_legacy_values_and_monitor_limits_together() {
        let units = Units::default();
        let original = Reading {
            source: Some(0x7e8),
            request: "0105".into(),
            name: "Coolant".into(),
            value: "88.0000".into(),
            unit: "celsius".into(),
            numeric: Some(88.0),
            raw: "410580".into(),
            status: "ECU responded".into(),
            signal_failure: false,
        };
        for unit in ["celsius", "Celsius", " °C ", "degreesCelsius", "deg C", "℃"] {
            let mut reading = original.clone();
            reading.unit = unit.into();
            for numeric in [Some(88.0), None] {
                reading.numeric = numeric;
                let display = units.reading(&reading);
                assert_eq!(display.value, "190.40", "{unit}");
                assert_eq!(display.unit, "°F");
                assert_eq!(display.raw, original.raw);
                assert_eq!(display.numeric.is_some(), numeric.is_some());
            }
        }
        let monitor = Reading {
            request: "0621".into(),
            value: "88.0000 (min -40.0000, max 150.0000)".into(),
            status: "PASS".into(),
            ..original.clone()
        };
        let display = units.reading(&monitor);
        assert_eq!(display.value, "190.40 (min -40.00, max 302.00)");
        assert_eq!(display.unit, "°F");
        assert_eq!(display.status, "PASS");
        assert_eq!(monitor.unit, "celsius");
        assert_eq!(original.value, "88.0000");
        let metric = Units {
            temperature: Temperature::Celsius,
            ..units
        };
        let converted_back = metric.reading(&display);
        assert_eq!(converted_back.value, "88.00 (min -40.00, max 150.00)");
        assert_eq!(converted_back.unit, "°C");
    }

    #[test]
    fn converted_temperature_graphs_keep_gaps_and_correct_ranges() {
        use super::super::model::GraphPoint;
        let points = [
            GraphPoint {
                at_ms: 0,
                value: Some(-40.0),
            },
            GraphPoint {
                at_ms: 1,
                value: None,
            },
            GraphPoint {
                at_ms: 2,
                value: Some(100.0),
            },
        ];
        let conversion = Units {
            temperature: Temperature::Fahrenheit,
            ..Default::default()
        }
        .conversion("celsius");
        let trace = super::super::graphs::Trace::new(
            points.iter().map(|point| GraphPoint {
                at_ms: point.at_ms,
                value: point.value.and_then(|value| conversion.apply(value)),
            }),
            0,
            2,
        );
        assert_eq!(trace.range, Some((-40.0, 212.0)));
        assert_eq!(trace.runs.len(), 2);
        assert!(trace.point_near(1, 0).is_none());
        assert_eq!(points[2].value, Some(100.0));
    }
}
