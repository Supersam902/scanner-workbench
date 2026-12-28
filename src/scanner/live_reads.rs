use crate::adapter::{DiagnosticAdapter, DiagnosticResponse, encode_hex};
use crate::diagnostics::{self, Query, Reading, SupportScan};
use std::collections::{BTreeMap, BTreeSet};

use super::model::unavailable;

const MAX_GROUP_PIDS: usize = 6;
const GROUP_TIMEOUT_MS: u64 = 1200;

type Sources = BTreeSet<Option<u32>>;
type Replies = BTreeMap<Option<u32>, Vec<Reading>>;

pub(super) fn reported_sources<'a>(query: &Query, scan: &'a SupportScan) -> Option<&'a Sources> {
    match (query.bytes.as_slice(), query.target) {
        ([1, pid], None) if *pid <= scan.support.checked_through => scan
            .pid_sources(*pid)
            .filter(|sources| !sources.contains(&None)),
        _ => None,
    }
}

// SAE J1979 Mode 01 records have no length field. Only group PIDs with
// known fixed widths. In particular, the support bitmaps are separate reads.
fn data_width(pid: u8) -> Option<usize> {
    match pid {
        0x01 | 0x24..=0x2b | 0x34..=0x3b => Some(4),
        0x03 | 0x14..=0x1b => Some(2),
        0x49 | 0x4c => Some(1),
        0x87 => Some(5), // supported channels and two big-endian pressure values
        0x04..=0x0b | 0x0d..=0x0f | 0x11 | 0x2f | 0x33 | 0x45 | 0x46 | 0x5c => Some(1),
        0x0c | 0x10 | 0x1f | 0x21 | 0x31 | 0x42 | 0x5e => Some(2),
        _ => None,
    }
}

pub(super) struct GroupPid<'a> {
    pub(super) query: &'a Query,
    width: usize,
    expected: Sources,
    replies: Replies,
}

impl GroupPid<'_> {
    pub(super) fn complete(&self) -> bool {
        self.expected.iter().all(|id| self.replies.contains_key(id))
    }

    pub(super) fn into_rows(self, single_rows: Option<Vec<Reading>>) -> Vec<Reading> {
        if let Some(single_rows) = single_rows {
            complete_replies(self.query, &self.expected, self.replies, single_rows)
        } else {
            self.replies.into_values().flatten().collect()
        }
    }
}

pub(super) struct Group<'a> {
    pub(super) bytes: Vec<u8>,
    pub(super) pids: Vec<GroupPid<'a>>,
}

impl<'a> Group<'a> {
    pub(super) fn new(queries: &'a [Query], scan: &'a SupportScan) -> Option<Self> {
        let mut bytes = vec![1];
        let mut pids = Vec::new();
        for query in queries.iter().take(MAX_GROUP_PIDS) {
            let Some(expected) = reported_sources(query, scan) else {
                break;
            };
            let pid = query.bytes[1];
            let Some(width) = data_width(pid) else { break };
            if bytes[1..].contains(&pid) {
                break;
            }
            bytes.push(pid);
            pids.push(GroupPid {
                query,
                width,
                expected: expected.clone(),
                replies: Replies::new(),
            });
        }
        (pids.len() >= 2).then_some(Self { bytes, pids })
    }

    pub(super) fn include_observed(&mut self, responders: &BTreeMap<[u8; 2], Sources>) {
        for pid in &mut self.pids {
            if let Some(observed) = responders.get(&[1, pid.query.bytes[1]]) {
                pid.expected.extend(observed);
            }
        }
    }

    pub(super) async fn read(&mut self, adapter: &mut impl DiagnosticAdapter) -> bool {
        let mut expected_sources = true;
        if let Ok(replies) = adapter.request(&self.bytes, GROUP_TIMEOUT_MS).await {
            for reply in replies {
                expected_sources &= self.accept_reply(&reply);
            }
        }
        adapter.delay(20).await;
        expected_sources && self.pids.iter().all(GroupPid::complete)
    }

    fn accept_reply(&mut self, reply: &DiagnosticResponse) -> bool {
        // The worker has one timestamp for the entire group. Do not assign
        // that time to separate logical packets from one ECU (even with
        // disjoint PIDs). ISO-TP fragments arrive reassembled. On failure,
        // retain individual display rows but exclude this poll from analysis.
        let Some(records) = self.split_reply(reply) else {
            return !self
                .pids
                .iter()
                .any(|pid| pid.expected.contains(&reply.source));
        };
        let mut valid = self
            .pids
            .iter()
            .all(|pid| !pid.replies.contains_key(&reply.source));
        for (index, rows) in records {
            let pid = &mut self.pids[index];
            valid &= pid.expected.contains(&reply.source);
            pid.replies.entry(reply.source).or_insert(rows);
        }
        valid
    }

    fn split_reply(&self, reply: &DiagnosticResponse) -> Option<Vec<(usize, Vec<Reading>)>> {
        if reply.transport_error.is_some() {
            return None;
        }
        let mut data = reply.payload.strip_prefix(&[0x41])?;
        let mut seen = BTreeSet::new();
        let mut records = Vec::new();
        while let Some((&pid, tail)) = data.split_first() {
            let index = self.bytes[1..].iter().position(|&id| id == pid)?;
            if !seen.insert(pid) {
                return None;
            }
            let record = &self.pids[index];
            let (value, rest) = tail.split_at_checked(record.width)?;
            let mut payload = vec![0x41, pid];
            payload.extend_from_slice(value);
            let single = DiagnosticResponse::new(reply.source, payload);
            records.push((
                index,
                diagnostics::decode(record.query, &single, true).ok()?,
            ));
            data = rest;
        }
        // A bad record invalidates this packet. Other ECUs' packets still count.
        Some(records)
    }
}

pub(super) fn individual_rows(
    query: &Query,
    expected: &Sources,
    rows: Vec<Reading>,
) -> Vec<Reading> {
    complete_replies(query, expected, Replies::new(), rows)
}

fn complete_replies(
    query: &Query,
    expected: &Sources,
    grouped: Replies,
    singles: Vec<Reading>,
) -> Vec<Reading> {
    let mut covered: Sources = grouped.keys().copied().collect();
    let mut rows = Vec::new();
    let mut request_error = None;
    for row in singles {
        if grouped.contains_key(&row.source) {
            continue;
        }
        if row.source.is_none() && unavailable(&row) && !row.is_signal_failure() {
            request_error = Some(row);
        } else {
            covered.insert(row.source);
            rows.push(row);
        }
    }
    rows.extend(grouped.into_values().flatten());
    let mut missing = expected.difference(&covered).peekable();
    if missing.peek().is_none() {
        rows.extend(request_error);
        return rows;
    }
    let status = request_error.map_or_else(
        || match query.bytes.as_slice() {
            [3 | 7 | 10] => "ECU did not return this code list".into(),
            [6, _] | [5, _, _] => "ECU did not return this monitor result".into(),
            [9, _] => "ECU did not return this information".into(),
            _ => "ECU did not return this PID".into(),
        },
        |row| row.status,
    );
    let request = encode_hex(&query.bytes);
    for &source in missing {
        rows.push(Reading {
            source,
            request: request.clone(),
            name: query.name.clone(),
            value: "Unavailable".into(),
            unit: String::new(),
            raw: String::new(),
            numeric: None,
            status: status.clone(),
            signal_failure: false,
        });
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_uses_one_can_request_and_stops_at_unknown_widths() {
        let mut scan = SupportScan::new(1, 0);
        scan.accept(Ok(vec![DiagnosticResponse::new(
            Some(0x7e8),
            vec![0x41, 0, 0xff, 0xff, 0xff, 0xfe],
        )]));
        let mut queries: Vec<_> = (4..=10)
            .map(|pid| Query {
                bytes: vec![1, pid],
                target: None,
                name: format!("PID {pid:02X}"),
                signals: vec![],
                verified: false,
            })
            .collect();
        let group = Group::new(&queries, &scan).unwrap();
        assert_eq!(group.bytes, [1, 4, 5, 6, 7, 8, 9]);
        assert_eq!(group.pids.len(), 6);

        queries[1].bytes[1] = 0x12;
        assert!(scan.pid_sources(0x12).is_some());
        assert!(Group::new(&queries, &scan).is_none());
    }

    fn map_group_inputs() -> (Vec<Query>, SupportScan) {
        let ecu = Some(0x7e8);
        let mut scan = SupportScan::new(1, 0);
        for base in [0x00, 0x20, 0x40, 0x60, 0x80] {
            let map = match base {
                0x00 => [0, 0x13, 0, 1], // RPM, IAT, MAF, next range
                0x80 => [2, 0, 0, 0],    // 0187
                _ => [0, 0, 0, 1],
            };
            let mut packet = vec![0x41, base];
            packet.extend(map);
            scan.accept(Ok(vec![DiagnosticResponse::new(ecu, packet)]));
        }
        let queries: Vec<_> = [0x0c, 0x87, 0x0f, 0x10]
            .into_iter()
            .map(|pid| {
                super::super::generic_catalog()
                    .iter()
                    .find(|q| q.bytes == [1, pid])
                    .unwrap()
                    .clone()
            })
            .collect();
        (queries, scan)
    }

    #[test]
    fn map_0187_split_replies_cannot_share_a_group_timestamp() {
        let (queries, scan) = map_group_inputs();
        let ecu = Some(0x7e8);
        let flow =
            DiagnosticResponse::new(ecu, vec![0x41, 0x0c, 0x1c, 0x20, 0x0f, 65, 0x10, 5, 0x78]);
        let map = DiagnosticResponse::new(ecu, vec![0x41, 0x87, 1, 2, 0x40, 0, 0]);
        for (first, second) in [(&flow, &map), (&map, &flow)] {
            let mut group = Group::new(&queries, &scan).unwrap();
            assert!(group.accept_reply(first));
            assert!(!group.accept_reply(second));
        }
        // One reassembled response per ECU is fine.
        let mut group = Group::new(&queries, &scan).unwrap();
        let mut packet = flow.payload.clone();
        packet.extend_from_slice(&map.payload[1..]);
        for pid in &mut group.pids {
            pid.expected.insert(Some(0x7e9));
        }
        for id in [0x7e8, 0x7e9] {
            assert!(group.accept_reply(&DiagnosticResponse::new(Some(id), packet.clone())));
        }
        assert!(group.pids.iter().all(GroupPid::complete));
    }

    #[test]
    fn grouped_0187_preserves_all_five_bytes_and_rejects_duplicate_or_short_map() {
        let ecu = Some(0x7e8);
        let (queries, scan) = map_group_inputs();
        let mut group = Group::new(&queries, &scan).unwrap();
        assert_eq!(group.bytes, [1, 0x0c, 0x87, 0x0f, 0x10]);
        let packet = DiagnosticResponse::new(
            ecu,
            vec![
                0x41, 0x0c, 0x1c, 0x20, 0x87, 2, 0, 0, 6, 0x41, 0x0f, 65, 0x10, 5, 0x78,
            ],
        );
        assert!(group.accept_reply(&packet));
        assert!(group.pids.iter().all(GroupPid::complete));
        let map = &group.pids[1].replies[&ecu][0];
        assert_eq!(map.raw, "41870200000641");
        assert_eq!(map.numeric, Some(50.03125));
        assert_eq!(group.pids[2].replies[&ecu][0].numeric, Some(25.0));
        assert_eq!(group.pids[3].replies[&ecu][0].numeric, Some(14.0));
        assert!(!group.accept_reply(&packet));
        assert!(!group.accept_reply(&DiagnosticResponse::new(ecu, vec![0x41, 0x87, 2, 0, 0, 6])));
    }

    #[test]
    fn separate_ecu_packets_are_never_synchronized_even_without_map() {
        let ecu = Some(0x7e8);
        let mut scan = SupportScan::new(1, 0);
        scan.accept(Ok(vec![DiagnosticResponse::new(
            ecu,
            vec![0x41, 0, 255, 255, 255, 254],
        )]));
        for (pids, a, b) in [
            (
                vec![4, 6, 7, 12],
                vec![0x41, 4, 90, 6, 132],
                vec![0x41, 7, 132, 12, 0x1c, 0x20],
            ),
            (
                vec![12, 16, 17],
                vec![0x41, 12, 0x1c, 0x20],
                vec![0x41, 16, 5, 0x78, 17, 51],
            ),
        ] {
            let queries = pids
                .iter()
                .map(|p| {
                    super::super::generic_catalog()
                        .iter()
                        .find(|q| q.bytes == [1, *p])
                        .unwrap()
                        .clone()
                })
                .collect::<Vec<_>>();
            let mut group = Group::new(&queries, &scan).unwrap();
            assert!(group.accept_reply(&DiagnosticResponse::new(ecu, a.clone())));
            assert!(!group.accept_reply(&DiagnosticResponse::new(ecu, b.clone())));
            let mut joined = a;
            joined.extend_from_slice(&b[1..]);
            let mut group = Group::new(&queries, &scan).unwrap();
            assert!(group.accept_reply(&DiagnosticResponse::new(ecu, joined)));
            assert!(group.pids.iter().all(GroupPid::complete));
        }
    }
}
