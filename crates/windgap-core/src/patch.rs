//! The difference between two snapshots, so a small change does not cost a
//! whole snapshot on the wire.
//!
//! A patch names positions, not keys: it says which listeners and routes of
//! the base go away and where the new ones go in. The order of routes decides
//! ties between them, and positions keep it exact.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::snapshot::{Listener, Route, Snapshot};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patch {
    /// Version of the snapshot this changes.
    pub base: String,
    /// Version of the snapshot it makes.
    pub version: String,
    /// Positions in the base's listeners that go away, ascending.
    pub remove: Vec<u32>,
    /// Whole listeners that go in after the removals, each with its position
    /// in the new list, ascending.
    pub put: Vec<(u32, Listener)>,
    /// Route changes in listeners that stay.
    pub routes: Vec<RoutesPatch>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutesPatch {
    /// Position of the listener in the new list.
    pub listener: u32,
    /// Positions in the listener's routes that go away, ascending.
    pub remove: Vec<u32>,
    /// Routes that go in after the removals, each with its position in the
    /// new list, ascending.
    pub put: Vec<(u32, Arc<Route>)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PatchError {
    /// The patch is for another snapshot than the one at hand.
    Base { wanted: String, have: String },
    /// A position is outside its list or out of order.
    Position,
}

impl std::fmt::Display for PatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Base { wanted, have } => write!(f, "the patch is for snapshot {wanted}, not {have}"),
            Self::Position => f.write_str("the patch names a position that does not exist"),
        }
    }
}

impl std::error::Error for PatchError {}

impl Patch {
    /// The patch that turns `old` into `new`. Routes count as kept only when
    /// both snapshots share the allocation. `None` when the change does not
    /// fit a patch; send the whole snapshot then.
    pub fn between(old: &Snapshot, new: &Snapshot) -> Option<Self> {
        let old_index: HashMap<&str, usize> =
            old.listeners.iter().enumerate().map(|(i, l)| (l.name.as_str(), i)).collect();
        if old_index.len() != old.listeners.len() {
            return None;
        }
        let same = |a: &Listener, b: &Listener| a.port == b.port && a.hostname == b.hostname && a.tls == b.tls;

        let mut kept_old = HashSet::new();
        let mut last_kept = None;
        let mut put = Vec::new();
        let mut routes = Vec::new();
        for (position, listener) in new.listeners.iter().enumerate() {
            let before = old_index.get(listener.name.as_str()).map(|i| (*i, &old.listeners[*i]));
            match before {
                Some((old_position, before)) if same(before, listener) => {
                    // Kept listeners have to stay in their order.
                    if last_kept.is_some_and(|last| last >= old_position) {
                        return None;
                    }
                    last_kept = Some(old_position);
                    kept_old.insert(old_position);
                    let (remove, put) = edits(&before.routes, &listener.routes)?;
                    if !remove.is_empty() || !put.is_empty() {
                        routes.push(RoutesPatch { listener: u32::try_from(position).ok()?, remove, put });
                    }
                }
                _ => put.push((u32::try_from(position).ok()?, listener.clone())),
            }
        }
        let remove = (0..old.listeners.len())
            .filter(|i| !kept_old.contains(i))
            .map(|i| u32::try_from(i).ok())
            .collect::<Option<_>>()?;
        Some(Self { base: old.version.clone(), version: new.version.clone(), remove, put, routes })
    }

    /// Routes this patch carries, to weigh it against a whole snapshot.
    pub fn routes_carried(&self) -> usize {
        let in_listeners: usize = self.put.iter().map(|(_, l)| l.routes.len()).sum();
        in_listeners + self.routes.iter().map(|r| r.put.len()).sum::<usize>()
    }

    /// The snapshot this patch makes of `base`.
    pub fn apply(&self, base: &Snapshot) -> Result<Snapshot, PatchError> {
        if base.version != self.base {
            return Err(PatchError::Base { wanted: self.base.clone(), have: base.version.clone() });
        }
        let mut listeners = splice(&base.listeners, &self.remove, &self.put)?;
        for patch in &self.routes {
            let listener = listeners.get_mut(patch.listener as usize).ok_or(PatchError::Position)?;
            listener.routes = splice(&listener.routes, &patch.remove, &patch.put)?;
        }
        Ok(Snapshot { version: self.version.clone(), listeners })
    }

    /// Like [`Self::apply`], in the snapshot itself: a patch that only
    /// changes routes moves the ones that stay and copies nothing. On an
    /// error the snapshot is as it was.
    pub fn apply_to(&self, snapshot: &mut Snapshot) -> Result<(), PatchError> {
        let one_change_each = ascending(self.routes.iter().map(|patch| patch.listener));
        if !self.remove.is_empty() || !self.put.is_empty() || !one_change_each {
            *snapshot = self.apply(snapshot)?;
            return Ok(());
        }
        if snapshot.version != self.base {
            return Err(PatchError::Base { wanted: self.base.clone(), have: snapshot.version.clone() });
        }
        for patch in &self.routes {
            let listener = snapshot.listeners.get(patch.listener as usize).ok_or(PatchError::Position)?;
            fits(listener.routes.len(), &patch.remove, patch.put.iter().map(|(at, _)| *at))?;
        }
        for patch in &self.routes {
            let routes = &mut snapshot.listeners[patch.listener as usize].routes;
            let mut removed = patch.remove.iter().peekable();
            let mut kept = std::mem::take(routes).into_iter().enumerate().filter_map(|(position, route)| {
                let gone = removed.next_if(|at| **at as usize == position).is_some();
                (!gone).then_some(route)
            });
            for (at, route) in &patch.put {
                while routes.len() < *at as usize {
                    routes.extend(kept.next());
                }
                routes.push(route.clone());
            }
            routes.extend(kept);
        }
        snapshot.version = self.version.clone();
        Ok(())
    }
}

type Edits = (Vec<u32>, Vec<(u32, Arc<Route>)>);

/// The removals and insertions that turn `old` into `new`, by allocation.
/// `None` when the routes both lists share are not in the same order, or
/// when one list holds a route twice.
fn edits(old: &[Arc<Route>], new: &[Arc<Route>]) -> Option<Edits> {
    let same_place = old.len() == new.len() && old.iter().zip(new).all(|(a, b)| Arc::ptr_eq(a, b));
    if same_place {
        return Some((Vec::new(), Vec::new()));
    }
    let in_old: HashSet<*const Route> = old.iter().map(Arc::as_ptr).collect();
    let in_new: HashSet<*const Route> = new.iter().map(Arc::as_ptr).collect();
    if in_old.len() != old.len() || in_new.len() != new.len() {
        return None;
    }
    let mut remove = Vec::new();
    let mut put = Vec::new();
    let mut kept_old = old.iter().enumerate().filter(|(_, route)| in_new.contains(&Arc::as_ptr(route)));
    for (position, route) in old.iter().enumerate() {
        if !in_new.contains(&Arc::as_ptr(route)) {
            remove.push(u32::try_from(position).ok()?);
        }
    }
    for (position, route) in new.iter().enumerate() {
        if in_old.contains(&Arc::as_ptr(route)) {
            let (_, before) = kept_old.next()?;
            if !Arc::ptr_eq(before, route) {
                return None;
            }
        } else {
            put.push((u32::try_from(position).ok()?, route.clone()));
        }
    }
    Some((remove, put))
}

fn ascending(positions: impl Iterator<Item = u32>) -> bool {
    let mut last = None;
    positions.into_iter().all(|p| last.replace(p).is_none_or(|before| before < p))
}

/// Whether `remove` and then insertions at `put` fit a list of `len` items.
fn fits(len: usize, remove: &[u32], put: impl Iterator<Item = u32> + Clone) -> Result<(), PatchError> {
    if !ascending(remove.iter().copied()) || !ascending(put.clone()) {
        return Err(PatchError::Position);
    }
    if remove.last().is_some_and(|last| *last as usize >= len) {
        return Err(PatchError::Position);
    }
    // An insertion needs every position before it filled, by an item that
    // stays or by an insertion before it.
    let kept = len - remove.len();
    if put.enumerate().any(|(earlier, at)| at as usize - earlier > kept) {
        return Err(PatchError::Position);
    }
    Ok(())
}

/// `items` without the positions in `remove`, then with `put` at its positions.
fn splice<T: Clone>(items: &[T], remove: &[u32], put: &[(u32, T)]) -> Result<Vec<T>, PatchError> {
    fits(items.len(), remove, put.iter().map(|(at, _)| *at))?;
    let mut removed = remove.iter().peekable();
    let mut kept =
        items.iter().enumerate().filter(|(position, _)| removed.next_if(|at| **at as usize == *position).is_none());
    let mut result = Vec::with_capacity(items.len() - remove.len() + put.len());
    for (at, item) in put {
        while result.len() < *at as usize {
            let (_, before) = kept.next().ok_or(PatchError::Position)?;
            result.push(before.clone());
        }
        result.push(item.clone());
    }
    result.extend(kept.map(|(_, item)| item.clone()));
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{HeaderModifier, PathMatch, RouteMatch, Timeouts, Tls};

    fn route(name: &str, path: &str) -> Arc<Route> {
        Arc::new(Route {
            name: name.to_string(),
            hostnames: vec![],
            matches: vec![RouteMatch { path: PathMatch::Prefix(path.to_string()), method: None, headers: vec![] }],
            request_headers: HeaderModifier::default(),
            response_headers: HeaderModifier::default(),
            redirect: None,
            backends: vec![],
            timeouts: Timeouts::default(),
            retry: None,
        })
    }

    fn listener(name: &str, port: u16, routes: Vec<Arc<Route>>) -> Listener {
        Listener { name: name.to_string(), port, hostname: None, tls: None, routes }
    }

    fn snapshot(version: &str, listeners: Vec<Listener>) -> Snapshot {
        Snapshot { version: version.to_string(), listeners }
    }

    /// A small generator, so the test needs no crate for random numbers.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            ((self.0 >> 33) as usize) % n.max(1)
        }
    }

    #[test]
    fn a_patch_carries_only_what_changed() {
        let (a, b, c) = (route("a", "/a"), route("b", "/b"), route("c", "/c"));
        let old = snapshot("1", vec![listener("http", 80, vec![a.clone(), b.clone(), c.clone()])]);
        let changed = route("b", "/b2");
        let added = route("d", "/d");
        let new = snapshot("2", vec![listener("http", 80, vec![a.clone(), changed.clone(), added.clone()])]);

        let patch = Patch::between(&old, &new).unwrap();
        assert!(patch.remove.is_empty() && patch.put.is_empty());
        assert_eq!(
            patch.routes,
            [RoutesPatch { listener: 0, remove: vec![1, 2], put: vec![(1, changed), (2, added)] }]
        );
        assert_eq!(patch.routes_carried(), 2);
        assert_eq!(patch.apply(&old).unwrap(), new);

        // Nothing changed but the version.
        let same = snapshot("3", old.listeners.clone());
        let patch = Patch::between(&old, &same).unwrap();
        assert!(patch.routes.is_empty());
        assert_eq!(patch.apply(&old).unwrap(), same);
    }

    #[test]
    fn listeners_come_go_and_change() {
        let (a, b) = (route("a", "/a"), route("b", "/b"));
        let old = snapshot(
            "1",
            vec![
                listener("one", 80, vec![a.clone()]),
                listener("two", 81, vec![b.clone()]),
                listener("three", 82, vec![]),
            ],
        );
        let mut moved = listener("two", 8081, vec![b.clone()]);
        moved.tls = Some(Tls { certificate: "c".into(), private_key: "k".into() });
        let new = snapshot(
            "2",
            vec![listener("zero", 79, vec![b.clone()]), listener("one", 80, vec![a.clone(), b.clone()]), moved.clone()],
        );

        let patch = Patch::between(&old, &new).unwrap();
        assert_eq!(patch.remove, [1, 2]);
        assert_eq!(
            patch.put.iter().map(|(at, l)| (*at, l.name.as_str())).collect::<Vec<_>>(),
            [(0, "zero"), (2, "two")]
        );
        assert_eq!(patch.routes, [RoutesPatch { listener: 1, remove: vec![], put: vec![(1, b.clone())] }]);
        assert_eq!(patch.routes_carried(), 3);
        assert_eq!(patch.apply(&old).unwrap(), new);
    }

    #[test]
    fn what_does_not_fit_a_patch_is_refused() {
        let (a, b) = (route("a", "/a"), route("b", "/b"));
        let old = snapshot("1", vec![listener("one", 80, vec![a.clone(), b.clone()]), listener("two", 81, vec![])]);

        // Kept routes in another order.
        let swapped = snapshot("2", vec![listener("one", 80, vec![b.clone(), a.clone()]), listener("two", 81, vec![])]);
        assert_eq!(Patch::between(&old, &swapped), None);
        // Kept listeners in another order.
        let turned = snapshot("2", vec![listener("two", 81, vec![]), listener("one", 80, vec![a.clone(), b.clone()])]);
        assert_eq!(Patch::between(&old, &turned), None);
        // One route twice.
        let twice = snapshot("2", vec![listener("one", 80, vec![a.clone(), a.clone()]), listener("two", 81, vec![])]);
        assert_eq!(Patch::between(&old, &twice), None);
    }

    #[test]
    fn a_patch_for_another_snapshot_or_with_bad_positions_fails() {
        let a = route("a", "/a");
        let old = snapshot("1", vec![listener("one", 80, vec![a.clone()])]);
        let new = snapshot("2", vec![listener("one", 80, vec![a.clone(), route("b", "/b")])]);
        let patch = Patch::between(&old, &new).unwrap();

        let other = snapshot("0", old.listeners.clone());
        assert_eq!(patch.apply(&other), Err(PatchError::Base { wanted: "1".into(), have: "0".into() }));

        let broken = |change: &dyn Fn(&mut Patch)| {
            let mut patch = patch.clone();
            change(&mut patch);
            // In place it fails the same way and leaves the snapshot alone.
            let mut in_place = old.clone();
            assert_eq!(patch.apply_to(&mut in_place).err(), patch.apply(&old).err());
            assert_eq!(in_place, old);
            patch.apply(&old)
        };
        assert_eq!(broken(&|p| p.remove = vec![1]), Err(PatchError::Position));
        assert_eq!(broken(&|p| p.remove = vec![0, 0]), Err(PatchError::Position));
        assert_eq!(broken(&|p| p.routes[0].listener = 1), Err(PatchError::Position));
        assert_eq!(broken(&|p| p.routes[0].put[0].0 = 5), Err(PatchError::Position));
        assert_eq!(broken(&|p| p.routes[0].remove = vec![3]), Err(PatchError::Position));
    }

    #[test]
    fn only_a_shared_allocation_counts_as_kept() {
        let old = snapshot("1", vec![listener("one", 80, vec![route("a", "/a"), route("b", "/b"), route("c", "/c")])]);
        // The same content in new allocations, with one change and one gone.
        let mut new = snapshot("2", vec![listener("one", 80, vec![route("a", "/a"), route("c", "/changed")])]);
        assert_eq!(Patch::between(&old, &new).unwrap().routes_carried(), 2);

        new.listeners[0].routes[0] = old.listeners[0].routes[0].clone();
        let patch = Patch::between(&old, &new).unwrap();
        assert_eq!(patch.routes_carried(), 1);
        assert_eq!(patch.apply(&old).unwrap(), new);
    }

    #[test]
    fn any_run_of_changes_patches_to_the_same_snapshot() {
        let mut dice = Dice(7);
        let mut names = 0;
        let mut fresh = |dice: &mut Dice| {
            names += 1;
            route(&format!("r{names}"), &format!("/{}", dice.below(1000)))
        };
        let mut added = 0;
        let mut current = snapshot("0", vec![listener("l0", 80, vec![])]);
        for step in 1..400 {
            let mut next = current.clone();
            next.version = step.to_string();
            for _ in 0..dice.below(4) + 1 {
                let listeners = next.listeners.len();
                match dice.below(10) {
                    0 if listeners < 5 => {
                        let at = dice.below(listeners + 1);
                        added += 1;
                        next.listeners.insert(at, listener(&format!("n{added}"), 80, vec![fresh(&mut dice)]));
                    }
                    1 if listeners > 1 => drop(next.listeners.remove(dice.below(listeners))),
                    2 => next.listeners[dice.below(listeners)].port += 1,
                    kind => {
                        let routes = &mut next.listeners[dice.below(listeners)].routes;
                        match kind {
                            3..=5 => routes.insert(dice.below(routes.len() + 1), fresh(&mut dice)),
                            6 | 7 if !routes.is_empty() => drop(routes.remove(dice.below(routes.len()))),
                            _ if !routes.is_empty() => {
                                let at = dice.below(routes.len());
                                routes[at] = fresh(&mut dice);
                            }
                            _ => {}
                        }
                    }
                }
            }
            let patch = Patch::between(&current, &next).expect("these changes fit a patch");
            assert_eq!(patch.apply(&current).unwrap(), next, "step {step}");
            patch.apply_to(&mut current).unwrap();
            assert_eq!(current, next, "step {step}, in place");
        }
    }
}
