use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use super::codes::{Category, identifiers};
use super::model::{Snapshot, correct_recorded_monitor, html_escape, is_monitor_result};
use super::readiness::MonitorState;
use super::report_sections::{
    code_results, read_issues, readiness_qualification, readiness_reports, verified,
};

pub(super) fn append(html: &mut String, snapshot: &Snapshot) {
    let mut codes = BTreeSet::new();
    let mut stored: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    let mut pending = false;
    let mut permanent = false;
    let mut all_codes_read = true;
    // A pending list from one ECU cannot establish that a different
    // ECU with stored or permanent results was checked for pending codes.
    let mut coverage: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for category in Category::ALL {
        let mut read = false;
        for row in code_results(snapshot, category) {
            if !verified(snapshot, row) {
                all_codes_read = false;
                continue;
            }
            read = true;
            coverage
                .entry(row.reading.source)
                .or_default()
                .insert(category.request());
            for code in identifiers(&row.reading.value) {
                codes.insert(code);
                if category == Category::Stored {
                    stored.entry(row.reading.source).or_default().insert(code);
                }
                pending |= category == Category::Pending;
                permanent |= category == Category::Permanent;
            }
        }
        all_codes_read &= read && read_issues(snapshot, category.request()).next().is_none();
    }

    let reports = readiness_reports(snapshot);
    all_codes_read &= coverage.iter().all(|(source, kinds)| {
        source.is_some() && kinds.len() == Category::ALL.len() && reports.contains_key(source)
    });
    let mut light_on = false;
    let mut light_off = false;
    let mut readiness_unknown = reports.is_empty();
    let mut light_unknown = reports.is_empty();
    let mut complete = 0;
    let mut incomplete = 0;
    let mut code_count_mismatch = false;
    for periods in reports.values() {
        let Some(report) = &periods[0] else {
            readiness_unknown = true;
            light_unknown = true;
            continue;
        };
        if report.latest.is_none() || readiness_qualification(snapshot, report).is_some() {
            readiness_unknown = true;
            light_unknown = true;
            continue;
        }
        // Each computer reports its own confirmed count. A pending code or
        // a code from a different computer cannot account for a missing one.
        all_codes_read &= coverage.contains_key(&report.source);
        if let Some(count) = report.dtc_count.and_then(|n| n.parse::<usize>().ok()) {
            let listed = stored.get(&report.source).map_or(0, BTreeSet::len);
            code_count_mismatch |= count != listed;
        } else {
            readiness_unknown = true;
        }
        match report
            .mil
            .map(|value| value.to_ascii_lowercase())
            .as_deref()
        {
            Some("on" | "yes / on" | "1") => light_on = true,
            Some("off" | "no / off" | "0") => light_off = true,
            _ => light_unknown = true,
        }
        if report.monitors.is_empty() {
            readiness_unknown = true;
        }
        for monitor in &report.monitors {
            match monitor.state {
                MonitorState::Ready => complete += 1,
                MonitorState::NotReady => incomplete += 1,
                MonitorState::Unsupported => {}
                _ => readiness_unknown = true,
            }
        }
    }
    if complete + incomplete == 0 {
        readiness_unknown = true;
    }
    let failed_tests = snapshot
        .rows
        .iter()
        .filter(|row| {
            is_monitor_result(&row.reading)
                && verified(snapshot, row)
                && row.reading.status == "FAIL"
        })
        .count();
    let scan_unfinished = snapshot
        .emissions_scan
        .as_ref()
        .is_some_and(|scan| scan.state != super::emissions_scan::State::Finished);
    let unverified_tests = snapshot.rows.iter().chain(&snapshot.failures).any(|row| {
        is_monitor_result(&row.reading)
            && (!verified(snapshot, row)
                || correct_recorded_monitor(&row.reading).is_some()
                || !matches!(row.reading.status.as_str(), "PASS" | "FAIL"))
    });
    let missing_results = !all_codes_read
        || readiness_unknown
        || light_unknown
        || scan_unfinished
        || unverified_tests;
    let partial = code_count_mismatch || missing_results;
    let verdict = if light_on || !codes.is_empty() || failed_tests > 0 {
        "Items to discuss with your technician"
    } else if partial {
        "More checks are needed"
    } else if incomplete > 0 {
        "Emissions self-checks are not finished"
    } else {
        "No issues reported in the completed checks"
    };
    let light = if light_on {
        "On"
    } else if light_unknown || !light_off {
        "Not verified"
    } else {
        "Off"
    };
    let code_summary = if !codes.is_empty() {
        format!(
            "{} distinct code{} recorded",
            codes.len(),
            if codes.len() == 1 { "" } else { "s" }
        )
    } else if code_count_mismatch {
        "Code count needs verification".into()
    } else if all_codes_read {
        "None reported".into()
    } else {
        "Not fully checked".into()
    };
    let readiness = if incomplete > 0 {
        format!("{incomplete} incomplete · {complete} complete")
    } else if readiness_unknown {
        "Not fully checked".into()
    } else {
        format!("{complete} reported checks complete")
    };

    html.push_str("<section class=\"customer-summary\"><h2>At a glance</h2>");
    let _ = write!(
        html,
        "<p class=\"customer-verdict\">{verdict}</p><dl class=\"health-summary\">"
    );
    for (label, value) in [
        ("Check engine light", light),
        ("Trouble codes", code_summary.as_str()),
        ("Emissions self-checks", readiness.as_str()),
    ] {
        let _ = write!(
            html,
            "<div><dt>{label}</dt><dd>{}</dd></div>",
            html_escape(value)
        );
    }
    html.push_str("</dl><h3>What this means</h3><ul>");
    if light_on || !codes.is_empty() || failed_tests > 0 {
        html.push_str("<li>Have a technician review the findings and diagnose the cause before replacing parts.</li>");
    } else if !partial && incomplete == 0 {
        html.push_str("<li>No fault codes were reported in the completed code checks, and the reported emissions self-checks are complete.</li>");
    }
    if code_count_mismatch {
        html.push_str("<li>A vehicle computer reported a different number of confirmed codes than the scan retrieved. Recheck the stored codes.</li>");
    }
    if pending {
        html.push_str(
            "<li>A pending code is a possible fault that the vehicle has not yet confirmed.</li>",
        );
    }
    if permanent {
        html.push_str("<li>A permanent code may remain after a repair while the vehicle confirms the result with its own checks.</li>");
    }
    if failed_tests > 0 {
        let finding = if failed_tests == 1 {
            "One vehicle self-test was outside the reported limits.".to_owned()
        } else {
            format!("{failed_tests} vehicle self-tests were outside the reported limits.")
        };
        let _ = write!(
            html,
            "<li>{finding} See the detailed test results in the digital report.</li>"
        );
    }
    if incomplete > 0 {
        html.push_str("<li>Some emissions self-checks have not finished. Your technician can advise whether more driving or further checks are needed.</li>");
    }
    if missing_results {
        html.push_str("<li>Some results were unavailable, incomplete or from an earlier check. Recheck those items before drawing conclusions.</li>");
    }
    html.push_str("</ul></section>");
}

#[cfg(test)]
mod tests {
    use super::super::model::{Stamped, Vehicle, report};
    use super::*;
    use crate::{
        adapter::DiagnosticResponse,
        diagnostics::{self, Reading},
    };

    fn code(request: &str, value: &str) -> Stamped {
        Stamped {
            at_ms: 1000,
            reading: Reading {
                source: Some(0x7e8),
                request: request.into(),
                name: "Trouble codes".into(),
                value: value.into(),
                unit: String::new(),
                numeric: None,
                raw: "43".into(),
                status: "ECU responded".into(),
                signal_failure: false,
            },
        }
    }

    fn readiness(status: u8, supported: u8, incomplete: u8) -> Vec<Stamped> {
        let query = super::super::generic_catalog()
            .iter()
            .find(|query| query.bytes == [1, 1])
            .unwrap();
        diagnostics::decode(
            query,
            &DiagnosticResponse::new(Some(0x7e8), vec![0x41, 1, status, 7, supported, incomplete]),
            true,
        )
        .unwrap()
        .into_iter()
        .map(|reading| Stamped {
            at_ms: 1000,
            reading,
        })
        .collect()
    }

    fn snapshot() -> Snapshot {
        let mut rows = vec![
            code("03", "No DTCs"),
            code("07", "No DTCs"),
            code("0A", "No DTCs"),
        ];
        rows.extend(readiness(0, 1, 0));
        Snapshot {
            vehicle: Vehicle {
                year: "2020".into(),
                make: "Sample".into(),
                model: "Vehicle".into(),
                registration: "DEMO".into(),
                ..Default::default()
            },
            demo: true,
            at_ms: 1000,
            rows,
            failures: vec![],
            clear_requested_at_ms: None,
            emissions_scan: None,
        }
    }

    #[test]
    fn confirmed_code_counts_are_checked_per_computer_against_stored_codes_only() {
        let mut scan = snapshot();
        scan.rows.retain(|row| row.reading.request != "0101");
        scan.rows.extend(readiness(1, 1, 0));
        let html = report(&scan, None);
        assert!(html.contains("Code count needs verification"));
        assert!(html.contains("Recheck the stored codes"));
        assert!(!html.contains("No issues reported"));
        assert!(!html.contains("<dd>None reported</dd>"));

        scan.rows[1] = code("07", "P0133");
        scan.rows[0] = code("03", "P0133");
        scan.rows[0].reading.source = Some(0x7ea);
        assert!(report(&scan, None).contains("Recheck the stored codes"));
        scan.rows[0].reading.source = Some(0x7e8);
        assert!(!report(&scan, None).contains("Recheck the stored codes"));
    }

    #[test]
    fn an_old_incomplete_monitor_cannot_be_counted_as_a_pass() {
        let mut scan = snapshot();
        let mut test = code("0621", "0.0000 (min 0.0000, max 0.0000)");
        test.reading.name = "MID 21 / TID 01".into();
        test.reading.raw = "46210101000000000000".into();
        test.reading.status = "PASS".into();
        scan.rows.push(test);
        let html = report(&scan, None);
        assert!(html.contains("More checks are needed"));
        assert!(!html.contains("No issues reported"));
    }

    #[test]
    fn customer_summary_never_combines_partial_ecu_coverage_to_claim_no_issues() {
        let mut mixed = snapshot();
        mixed.rows[1].reading.source = Some(0x7e9);
        let mut extra = snapshot();
        for mut row in readiness(0, 1, 0) {
            row.reading.source = Some(0x7e9);
            extra.rows.push(row);
        }
        for scan in [&mixed, &extra] {
            let html = report(scan, None);
            assert!(!html.contains("No issues reported"));
            assert!(html.contains("More checks are needed"));
            assert!(html.contains("Not fully checked"));
        }
        for row in &snapshot().rows[..3] {
            let mut r = row.clone();
            r.reading.source = Some(0x7e9);
            extra.rows.push(r);
        }
        assert!(report(&extra, None).contains("No issues reported in the completed checks"));
    }

    #[test]
    fn customer_summary_distinguishes_complete_attention_and_unverified_results() {
        let clean = snapshot();
        let clean_html = report(&clean, None);
        assert!(clean_html.contains("No issues reported in the completed checks"));
        assert!(clean_html.contains("<dt>Check engine light</dt><dd>Off</dd>"));
        assert!(
            clean_html.find("At a glance").unwrap() < clean_html.find("<h2>Trouble codes").unwrap()
        );
        assert!(clean_html.contains("does not replace a complete mechanical inspection"));

        let mut attention = clean.clone();
        attention.vehicle.odometer = "123456.7 km".into();
        attention.rows[0] = code("03", "P0133");
        attention.rows[1] = code("07", "P0133");
        attention.rows[2] = code("0A", "P0420");
        attention.rows.retain(|row| row.reading.request != "0101");
        attention.rows.extend(readiness(0x81, 0x21, 0x20));
        attention.rows.push(code("020200", "P0133"));
        let mut temperature = code("020500", "88.0000");
        temperature.reading.name = "Engine coolant temperature".into();
        temperature.reading.unit = "celsius".into();
        temperature.reading.numeric = Some(88.0);
        temperature.reading.raw = "42050080".into();
        attention.rows.push(temperature);
        let attention_html = report(&attention, None);
        assert!(attention_html.contains("2 distinct codes recorded"));
        assert!(attention_html.contains("Items to discuss with your technician"));
        assert!(attention_html.contains("pending code is a possible fault"));
        assert!(attention_html.contains("permanent code may remain after a repair"));
        assert!(attention_html.contains("<dt>Check engine light</dt><dd>On</dd>"));
        assert!(attention_html.contains("1 incomplete"));

        let mut partial = clean.clone();
        partial.rows.retain(|row| row.reading.request != "07");
        let partial_html = report(&partial, None);
        assert!(partial_html.contains("More checks are needed"));
        assert!(partial_html.contains("Not fully checked"));
        assert!(!partial_html.contains("No issues reported in the completed checks"));

        let mut stale = clean.clone();
        stale.at_ms = 3000;
        stale.clear_requested_at_ms = Some(2000);
        let stale_html = report(&stale, None);
        assert!(stale_html.contains("More checks are needed"));
        assert!(stale_html.contains("<dt>Check engine light</dt><dd>Not verified</dd>"));
        assert!(!stale_html.contains("No issues reported in the completed checks"));

        if let Some(folder) = std::env::var_os("SCANNER_REPORT_SAMPLES") {
            let folder = std::path::PathBuf::from(folder);
            std::fs::create_dir_all(&folder).unwrap();
            for (name, mut snapshot) in [
                ("complete", clean),
                ("attention", attention),
                ("partial", partial),
            ] {
                let now = chrono::Utc::now().timestamp_millis() as u64;
                snapshot.at_ms = now;
                for row in &mut snapshot.rows {
                    row.at_ms = now;
                }
                let html = report(
                    &super::super::units::Units::default().snapshot(&snapshot),
                    None,
                );
                std::fs::write(folder.join(format!("customer-health-{name}.html")), html).unwrap();
            }
        }
    }
}
