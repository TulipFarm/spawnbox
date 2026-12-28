use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use super::{Capacity, ReadyTemplate};
use crate::model::BASE_TEMPLATE;
use crate::tenancy::{Isolation, Quotas, Usage};

const KEEP_MS: i64 = 90_000;
const RETRY_GAP_MS: i64 = 10_000;
const MAX_ENTRIES: usize = 2_000;
const MAX_MISSES: u32 = 3;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Caller {
    pub tenant: String,
    pub key: Option<String>,
    pub request: Vec<u8>,
}

impl Caller {
    fn slot(&self) -> Slot {
        Slot {
            tenant: self.tenant.clone(),
            name: self.key.clone().ok_or_else(|| self.request.clone()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Want {
    pub template: String,
    pub build: Option<String>,
    pub vcpus: u8,
    pub memory_mib: u32,
    pub custom: bool,
    pub isolation: Isolation,
    pub backend: Option<String>,
    pub pinned: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Slot {
    tenant: String,
    name: Result<String, Vec<u8>>,
}

#[derive(Clone, Debug)]
pub struct Entry {
    slot: Slot,
    want: Want,
    first: i64,
    distrust: bool,
    trying: bool,
}

#[derive(Debug)]
struct Held {
    want: Want,
    request: Vec<u8>,
    first: i64,
    last: i64,
    replaced: bool,
    refusals: u32,
    expected_at: u32,
    misses: u32,
}

#[derive(Debug, Default)]
pub struct Demand(HashMap<Slot, Held>, HashMap<Slot, usize>);

impl Demand {
    pub fn refused(&mut self, caller: Caller, want: Want, now: i64) {
        self.prune(now);
        let slot = caller.slot();
        if let Some(held) = self.0.get_mut(&slot) {
            if held.expected_at == held.refusals {
                held.misses += 1;
            } else if held.misses < MAX_MISSES {
                held.misses = 0;
            }
            held.refusals += 1;
            held.last = now;
            held.want = want;
            held.replaced = false;
            return;
        }
        let earlier = self
            .0
            .iter_mut()
            .filter(|(s, h)| {
                s.tenant == slot.tenant
                    && h.request == caller.request
                    && !h.replaced
                    && now - h.last >= RETRY_GAP_MS
            })
            .min_by_key(|(_, h)| h.last);
        if let Some((_, held)) = earlier {
            held.replaced = true;
        }
        if self.0.len() < MAX_ENTRIES {
            self.0.insert(
                slot,
                Held {
                    want,
                    request: caller.request,
                    first: now,
                    last: now,
                    replaced: false,
                    refusals: 1,
                    expected_at: 0,
                    misses: 0,
                },
            );
        }
    }

    pub fn began(&mut self, caller: &Caller) {
        *self.1.entry(caller.slot()).or_default() += 1;
    }

    pub fn ended(&mut self, caller: &Caller) {
        let slot = caller.slot();
        if let Some(tries) = self.1.get_mut(&slot) {
            *tries -= 1;
            if *tries == 0 {
                self.1.remove(&slot);
            }
        }
    }

    pub fn settled(&mut self, caller: &Caller) {
        self.0.remove(&caller.slot());
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn entries(&mut self, now: i64) -> Vec<Entry> {
        self.prune(now);
        self.0
            .iter()
            .filter(|(_, h)| !h.replaced)
            .map(|(slot, h)| Entry {
                slot: slot.clone(),
                want: h.want.clone(),
                first: h.first,
                distrust: h.misses >= MAX_MISSES,
                trying: self.1.contains_key(slot),
            })
            .collect()
    }

    pub fn learn(&mut self, plan: &Plan) {
        for slot in &plan.expected {
            if let Some(held) = self.0.get_mut(slot) {
                held.expected_at = held.refusals;
            }
        }
    }

    fn prune(&mut self, now: i64) {
        self.0.retain(|_, h| now - h.last < KEEP_MS);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Size {
    pub slots: usize,
    pub memory_mib: u64,
    pub backend: String,
}

impl Size {
    pub fn of(capacity: &Capacity) -> Option<Self> {
        let memory_mib = match capacity.memory_limit_mib {
            0 => capacity.memory_total_mib,
            limit => limit,
        };
        (capacity.slots > 0 && memory_mib > 0 && !capacity.backend.is_empty()).then(|| Self {
            slots: capacity.slots,
            memory_mib,
            backend: capacity.backend.clone(),
        })
    }

    pub fn room(&self) -> Room {
        Room {
            slots: self.slots,
            memory_mib: self.memory_mib,
            backend: self.backend.clone(),
            any: true,
            ..Room::default()
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Room {
    pub slots: usize,
    pub memory_mib: u64,
    pub backend: String,
    pub primary: bool,
    pub any: bool,
    pub ready: Vec<ReadyTemplate>,
    pub building: Vec<ReadyTemplate>,
}

#[derive(Clone, Copy, PartialEq)]
enum Fit {
    Now,
    Later,
}

impl Room {
    fn asked(&self, want: &Want) -> u64 {
        let overhead = if self.backend == "gvisor" {
            spawn_node::GVISOR_MEMORY_OVERHEAD_MIB
        } else {
            0
        };
        u64::from(want.memory_mib) + overhead
    }

    fn fits(&self, want: &Want, distrust: bool) -> Option<Fit> {
        if self.slots == 0
            || self.memory_mib < self.asked(want)
            || !want.isolation.allows(&self.backend)
            || want.backend.as_ref().is_some_and(|b| *b != self.backend)
            || (want.custom && self.backend == "firecracker")
        {
            return None;
        }
        let current = |t: &ReadyTemplate| {
            t.key == want.template
                && (self.primary
                    || t.key == BASE_TEMPLATE
                    || want.build.as_ref() == Some(&t.spec_sha256))
        };
        if self.ready.iter().any(current) && !distrust {
            return Some(Fit::Now);
        }
        (self.any || self.building.iter().any(current)).then_some(Fit::Later)
    }

    fn take(&mut self, want: &Want) {
        self.memory_mib -= self.asked(want);
        self.slots -= 1;
    }
}

#[derive(Debug, Default)]
pub struct Plan {
    pub waiting: usize,
    pub unplaced: usize,
    pub launch: usize,
    expected: HashSet<Slot>,
}

pub fn plan(
    mut entries: Vec<Entry>,
    mut rooms: Vec<Room>,
    size: Option<&Size>,
    spare: usize,
    mut quotas: impl FnMut(&str) -> Option<(Quotas, Usage)>,
) -> Plan {
    let empty = size.map(Size::room);
    entries.retain(|e| {
        !e.want.pinned
            && empty
                .as_ref()
                .is_none_or(|room| room.fits(&e.want, false).is_some())
    });
    let trying = entries.iter().filter(|e| e.trying).count();
    entries.retain(|e| !e.trying);
    entries.sort_by_key(|e| (Reverse((e.want.memory_mib, e.want.vcpus)), e.first));
    let mut used: HashMap<String, Option<(Quotas, Usage)>> = HashMap::new();
    entries.retain(|e| {
        let tenant = &e.slot.tenant;
        let limit = used
            .entry(tenant.clone())
            .or_insert_with(|| quotas(tenant.as_str()));
        let Some((quotas, usage)) = limit else {
            return true;
        };
        let (vcpus, memory) = (u64::from(e.want.vcpus), u64::from(e.want.memory_mib));
        let admitted = quotas.admit(*usage, vcpus, memory).is_ok();
        if admitted {
            usage.add(vcpus, memory);
        }
        admitted
    });
    rooms.sort_by_key(|room| room.any);
    let mut found = Plan {
        waiting: entries.len() + trying,
        ..Plan::default()
    };
    let mut new: Vec<Room> = Vec::new();
    for Entry {
        slot,
        want,
        distrust,
        ..
    } in entries
    {
        let place = |rooms: &mut [Room]| {
            rooms.iter_mut().find_map(|room| {
                let fit = room.fits(&want, distrust)?;
                room.take(&want);
                Some(fit)
            })
        };
        if let Some(fit) = place(&mut rooms) {
            if fit == Fit::Now {
                found.expected.insert(slot);
            }
            continue;
        }
        found.unplaced += 1;
        if place(&mut new).is_none()
            && new.len() < spare
            && let Some(room) = &empty
        {
            let mut room = room.clone();
            room.take(&want);
            new.push(room);
        }
    }
    found.launch = new.len();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(key: &str, request: &str) -> Caller {
        Caller {
            tenant: "acme".into(),
            key: (!key.is_empty()).then(|| key.into()),
            request: request.as_bytes().to_vec(),
        }
    }

    fn want(memory_mib: u32) -> Want {
        Want {
            template: "computer".into(),
            build: Some("v1".into()),
            vcpus: 1,
            memory_mib,
            custom: false,
            isolation: Isolation::Any,
            backend: None,
            pinned: false,
        }
    }

    fn template(key: &str, build: &str) -> ReadyTemplate {
        ReadyTemplate {
            key: key.into(),
            spec_sha256: build.into(),
            vcpus: 1,
            memory_mib: 2048,
        }
    }

    fn size() -> Size {
        Size {
            slots: 32,
            memory_mib: 7_168,
            backend: "gvisor".into(),
        }
    }

    fn full() -> Room {
        Room {
            slots: 10,
            memory_mib: 100,
            ready: vec![template("computer", "v1")],
            ..size().room()
        }
    }

    fn host(ready: &[&str], building: &[&str]) -> Room {
        let all = |keys: &[&str]| keys.iter().map(|k| template(k, "v1")).collect();
        Room {
            any: false,
            ready: all(ready),
            building: all(building),
            ..size().room()
        }
    }

    fn burst(n: usize) -> Demand {
        let mut demand = Demand::default();
        for i in 0..n {
            demand.refused(caller(&format!("k{i}"), &format!("r{i}")), want(2048), 0);
        }
        demand
    }

    fn open(_: &str) -> Option<(Quotas, Usage)> {
        None
    }

    fn launches(demand: &mut Demand, rooms: Vec<Room>, now: i64) -> usize {
        plan(demand.entries(now), rooms, Some(&size()), 4, open).launch
    }

    #[test]
    fn one_client_that_retries_gets_one_worker() {
        let mut demand = Demand::default();
        for turn in 0..20 {
            demand.refused(caller("k", "r"), want(2048), turn * 15_000);
        }
        assert_eq!(launches(&mut demand, vec![full()], 300_000), 1);
        assert_eq!(
            launches(&mut demand, vec![full(), size().room()], 300_000),
            0
        );
    }

    #[test]
    fn a_burst_gets_every_worker_it_needs_at_once() {
        assert_eq!(launches(&mut burst(3), vec![full()], 0), 1);
        assert_eq!(launches(&mut burst(4), vec![full()], 0), 2);
        assert_eq!(launches(&mut burst(10), vec![full()], 0), 4);
        let got = plan(burst(30).entries(0), vec![full()], Some(&size()), 4, open);
        assert_eq!((got.launch, got.waiting, got.unplaced), (4, 30, 30));
        let got = plan(burst(30).entries(0), vec![full()], Some(&size()), 0, open);
        assert_eq!((got.launch, got.waiting), (0, 30));
    }

    #[test]
    fn slots_limit_a_worker_as_memory_does() {
        let small = Size {
            slots: 2,
            memory_mib: u64::MAX,
            ..size()
        };
        assert_eq!(
            plan(burst(5).entries(0), vec![], Some(&small), 9, open).launch,
            3
        );
    }

    #[test]
    fn large_requests_are_placed_first() {
        let mut demand = Demand::default();
        for (i, memory) in [1024, 1024, 1024, 5_600].into_iter().enumerate() {
            demand.refused(caller(&format!("k{i}"), &format!("r{i}")), want(memory), 0);
        }
        assert_eq!(launches(&mut demand, vec![], 0), 2);
        assert_eq!(launches(&mut demand, vec![size().room()], 0), 1);
    }

    #[test]
    fn a_retry_under_way_is_not_counted_on_top_of_the_room_it_takes() {
        let mut demand = burst(1);
        let retry = caller("k0", "r0");
        demand.began(&retry);
        let got = plan(demand.entries(1), vec![full()], Some(&size()), 4, open);
        assert_eq!((got.launch, got.waiting, got.unplaced), (0, 1, 0));
        demand.ended(&retry);
        demand.refused(retry, want(2048), 2);
        assert_eq!(launches(&mut demand, vec![full()], 2), 1);
    }

    #[test]
    fn a_create_counts_again_only_when_no_try_of_it_is_under_way() {
        let mut demand = burst(1);
        let retry = caller("k0", "r0");
        demand.began(&retry);
        demand.began(&retry);
        demand.ended(&retry);
        assert_eq!(launches(&mut demand, vec![full()], 1), 0);
        demand.ended(&retry);
        assert_eq!(launches(&mut demand, vec![full()], 1), 1);
    }

    #[test]
    fn a_try_under_way_hides_no_other_create() {
        let mut demand = burst(4);
        demand.began(&caller("k0", "r0"));
        demand.began(&caller("new", "r9"));
        let got = plan(demand.entries(1), vec![full()], Some(&size()), 4, open);
        assert_eq!((got.launch, got.waiting, got.unplaced), (1, 4, 3));
    }

    #[test]
    fn a_client_that_gives_up_or_is_served_stops_counting() {
        let mut demand = burst(4);
        demand.settled(&caller("k0", "r0"));
        assert_eq!(launches(&mut demand, vec![], 0), 1);
        demand.refused(caller("k1", "r1"), want(2048), 60_000);
        assert_eq!(demand.entries(KEEP_MS - 1).len(), 3);
        assert_eq!(demand.entries(KEEP_MS).len(), 1);
        assert_eq!(demand.entries(60_000 + KEEP_MS).len(), 0);
    }

    #[test]
    fn a_client_with_a_new_key_for_each_try_counts_once() {
        let mut demand = Demand::default();
        for turn in 0..6 {
            demand.refused(
                caller(&format!("k{turn}"), "same"),
                want(2048),
                turn * 15_000,
            );
            assert_eq!(demand.entries(turn * 15_000).len(), 1);
        }
    }

    #[test]
    fn equal_requests_from_two_clients_both_count_once_each_has_retried() {
        let mut demand = Demand::default();
        demand.refused(caller("a", "same"), want(2048), 0);
        demand.refused(caller("b", "same"), want(2048), 1_000);
        assert_eq!(demand.entries(1_000).len(), 2);
        demand.refused(caller("c", "same"), want(2048), 14_000);
        assert_eq!(demand.entries(14_000).len(), 2);
        demand.refused(caller("a", "same"), want(2048), 20_000);
        demand.refused(caller("b", "same"), want(2048), 21_000);
        assert_eq!(demand.entries(21_000).len(), 3);
    }

    #[test]
    fn without_a_key_equal_requests_are_one_client() {
        let mut demand = Demand::default();
        demand.refused(caller("", "one"), want(2048), 0);
        demand.refused(caller("", "one"), want(2048), 1);
        demand.refused(caller("", "two"), want(2048), 1);
        let mut other = caller("", "one");
        other.tenant = "globex".into();
        demand.refused(other, want(2048), 1);
        assert_eq!(demand.entries(1).len(), 3);
    }

    #[test]
    fn the_list_cannot_grow_without_end() {
        assert_eq!(burst(MAX_ENTRIES + 50).entries(0).len(), MAX_ENTRIES);
    }

    #[test]
    fn a_host_that_builds_the_template_counts_only_with_room() {
        let count = |room: Room| launches(&mut burst(1), vec![room], 0);
        assert_eq!(count(host(&[], &["computer"])), 0);
        assert_eq!(count(host(&[], &["other"])), 1);
        assert_eq!(
            count(Room {
                slots: 0,
                ..host(&[], &["computer"])
            }),
            1
        );
        assert_eq!(
            count(Room {
                memory_mib: 2_303,
                ..host(&[], &["computer"])
            }),
            1
        );
        assert_eq!(
            launches(&mut burst(4), vec![host(&[], &["computer"])], 0),
            1
        );
    }

    #[test]
    fn an_old_build_of_the_template_counts_only_on_the_primary() {
        let old = Room {
            ready: vec![template("computer", "v0")],
            ..host(&[], &[])
        };
        assert_eq!(launches(&mut burst(1), vec![old.clone()], 0), 1);
        let primary = Room {
            primary: true,
            ..old
        };
        assert_eq!(launches(&mut burst(1), vec![primary], 0), 0);
    }

    #[test]
    fn a_request_no_new_worker_could_hold_adds_none() {
        let mut cases = [want(7_000), want(2048), want(2048), want(2048)];
        cases[1].isolation = Isolation::MicrovmOnly;
        cases[2].backend = Some("firecracker".into());
        cases[3].pinned = true;
        for (i, want) in cases.into_iter().enumerate() {
            let mut demand = Demand::default();
            demand.refused(caller("k", "r"), want, 0);
            let got = plan(demand.entries(0), vec![full()], Some(&size()), 4, open);
            assert_eq!((got.launch, got.waiting), (0, 0), "{i}");
        }
        let mut demand = Demand::default();
        let custom = Want {
            custom: true,
            ..want(2048)
        };
        demand.refused(caller("k", "r"), custom, 0);
        assert_eq!(launches(&mut demand, vec![], 0), 1);
        let firecracker = Size {
            backend: "firecracker".into(),
            ..size()
        };
        assert_eq!(
            plan(demand.entries(0), vec![], Some(&firecracker), 4, open).launch,
            0
        );
    }

    #[test]
    fn a_tenant_counts_only_up_to_its_quota() {
        let quotas = Quotas {
            running_sandboxes: Some(5),
            ..Quotas::default()
        };
        let used = |n: usize| {
            let mut usage = Usage::default();
            (0..n).for_each(|_| usage.add(1, 2048));
            usage
        };
        let count = |n: usize| {
            plan(burst(10).entries(0), vec![], Some(&size()), 4, |_| {
                Some((quotas, used(n)))
            })
        };
        assert_eq!((count(0).launch, count(0).waiting), (2, 5));
        assert_eq!((count(3).launch, count(3).waiting), (1, 2));
        assert_eq!((count(5).launch, count(5).waiting), (0, 0));
    }

    #[test]
    fn an_unknown_worker_size_asks_for_no_number() {
        let got = plan(burst(10).entries(0), vec![full()], None, 4, open);
        assert_eq!((got.launch, got.unplaced, got.waiting), (0, 10, 10));
        assert_eq!(Size::of(&Capacity::default()), None);
    }

    #[test]
    fn a_host_that_keeps_refusing_what_it_has_room_for_stops_counting() {
        let mut demand = Demand::default();
        let mut launched = Vec::new();
        for turn in 0..6 {
            let now = turn * 15_000;
            demand.refused(caller("k", "r"), want(2048), now);
            for _ in 0..3 {
                let got = plan(
                    demand.entries(now),
                    vec![host(&["computer"], &[])],
                    Some(&size()),
                    4,
                    open,
                );
                demand.learn(&got);
                launched.push(got.launch);
            }
        }
        assert_eq!(launched[..7], [0; 7]);
        assert_eq!(launched[17], 1);
        let got = plan(
            demand.entries(75_000),
            vec![host(&["computer"], &[]), size().room()],
            Some(&size()),
            4,
            open,
        );
        assert_eq!(got.launch, 0);
    }

    #[test]
    fn a_host_that_builds_the_template_counts_however_often_it_refuses() {
        let mut demand = Demand::default();
        for turn in 0..40 {
            let now = turn * 15_000;
            demand.refused(caller("k", "r"), want(2048), now);
            let rooms = vec![host(&[], &["computer"])];
            let got = plan(demand.entries(now), rooms, Some(&size()), 4, open);
            demand.learn(&got);
            assert_eq!(got.launch, 0, "{turn}");
        }
    }
}
