//! Groups of a scene's layers (design "Grupo · Tela"): layers kept together, listed under their group, moved, scaled,
//! hidden and reordered as one. A group is a run of layers next to each other in the stack, each marked with the
//! group's id ([`SceneLayer::group`]); the engine never hears of groups: every layer keeps its own place in each
//! format, and moving or scaling a group changes the places of its layers in the format being laid out. One level only
//! (no group in a group).

use cast_core::{tr, Format, Place};

use crate::scenes::{canvas_of, LayerGroup, SceneDef, SceneLayer};

/// A row of the layers column: a layer, or a group's own row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Layer(usize),
    Group(u32),
}

/// The run of group `id`'s layers: (first, last) indexes, bottom to top; None when it has none.
pub fn span(s: &SceneDef, id: u32) -> Option<(usize, usize)> {
    let first = s.layers.iter().position(|l| l.group == Some(id))?;
    let last = s.layers.iter().rposition(|l| l.group == Some(id))?;
    Some((first, last))
}

/// Group `id`'s layers, bottom to top.
pub fn members(s: &SceneDef, id: u32) -> Vec<usize> {
    s.layers.iter().enumerate().filter(|(_, l)| l.group == Some(id)).map(|(i, _)| i).collect()
}

/// The run of layers a row moves as one: a layer alone (or a layer of a group, alone), or a group's whole run.
fn run_of(s: &SceneDef, i: usize) -> Option<(usize, usize)> {
    match s.layers.get(i)?.group {
        Some(g) => span(s, g),
        None => Some((i, i)),
    }
}

/// Brings the groups to what they must be (a hand-edited file, a layer added or removed): every layer's group is one
/// of the scene's, each group's layers are one run (a layer away from its group's run leaves the group: the run
/// holding its top layer stays), no group is empty, each id once, each name short and not blank. How many things were
/// put right.
pub fn normalize(s: &mut SceneDef) -> usize {
    let mut fixed = 0;
    let mut seen = std::collections::HashSet::new();
    let before = s.groups.len();
    s.groups.retain(|g| seen.insert(g.id));
    fixed += before - s.groups.len();
    for g in &mut s.groups {
        g.name = crate::scenes::short_name(&g.name);
        if g.name.trim().is_empty() {
            g.name = tr("Group").to_string();
        }
    }
    let ids: Vec<u32> = s.groups.iter().map(|g| g.id).collect();
    for l in &mut s.layers {
        if l.group.is_some_and(|g| !ids.contains(&g)) {
            l.group = None;
            fixed += 1;
        }
    }
    for id in ids {
        let Some(last) = s.layers.iter().rposition(|l| l.group == Some(id)) else { continue };
        let mut first = last;
        while first > 0 && s.layers[first - 1].group == Some(id) {
            first -= 1;
        }
        for l in s.layers[..first].iter_mut().filter(|l| l.group == Some(id)) {
            l.group = None;
            fixed += 1;
        }
    }
    let before = s.groups.len();
    let layers = &s.layers;
    s.groups.retain(|g| layers.iter().any(|l| l.group == Some(g.id)));
    fixed + before - s.groups.len()
}

/// Groups layers `which` (indexes, at least one) as a new group named `name`: they leave the groups they were in and
/// become one run, in their order, where the topmost of them was (never inside another group's run: just above it
/// then). The new group's id.
pub fn group(s: &mut SceneDef, which: &[usize], name: String) -> Option<u32> {
    let mut idx: Vec<usize> = which.iter().copied().filter(|i| *i < s.layers.len()).collect();
    idx.sort_unstable();
    idx.dedup();
    let top = *idx.last()?;
    let id = s.groups.iter().map(|g| g.id).max().map_or(1, |m| m + 1);
    let mut taken: Vec<SceneLayer> = idx.iter().rev().map(|&i| s.layers.remove(i)).collect();
    taken.reverse();
    let mut at = top + 1 - idx.len();
    while at > 0 && at < s.layers.len() && s.layers[at - 1].group.is_some() && s.layers[at - 1].group == s.layers[at].group {
        at += 1;
    }
    for l in &mut taken {
        l.group = Some(id);
    }
    s.layers.splice(at..at, taken);
    s.groups.push(LayerGroup { id, name, visible: true, collapsed: false });
    normalize(s);
    Some(id)
}

/// Ungroups `id`: its layers stay where they are, out of any group. Their indexes.
pub fn ungroup(s: &mut SceneDef, id: u32) -> Vec<usize> {
    let m = members(s, id);
    for &i in &m {
        s.layers[i].group = None;
    }
    s.groups.retain(|g| g.id != id);
    m
}

/// Removes group `id` and its layers.
pub fn remove(s: &mut SceneDef, id: u32) -> bool {
    let Some((a, b)) = span(s, id) else { return false };
    s.layers.drain(a..=b);
    s.groups.retain(|g| g.id != id);
    normalize(s);
    true
}

/// The box around group `id`'s layers in format `f` (their places, unturned); None when it has none.
pub fn bounds(s: &SceneDef, id: u32, f: Format) -> Option<Place> {
    let places: Vec<Place> = members(s, id).into_iter().map(|i| s.layers[i].place_in(f)).collect();
    union(&places)
}

/// The box around `places`.
pub fn union(places: &[Place]) -> Option<Place> {
    let x0 = places.iter().map(|r| r.x).min()?;
    let y0 = places.iter().map(|r| r.y).min()?;
    let x1 = places.iter().map(Place::right).max()?;
    let y1 = places.iter().map(Place::bottom).max()?;
    let side = |a: i64, b: i32| u32::try_from(a - i64::from(b)).unwrap_or(u32::MAX).max(1);
    Some(Place { x: x0, y: y0, width: side(x1, x0), height: side(y1, y0) })
}

/// Where `r` (a place inside the box `from`) goes when `from` becomes `to`: moved and scaled with it.
pub fn map_place(r: Place, from: Place, to: Place) -> Place {
    let kx = f64::from(to.width) / f64::from(from.width.max(1));
    let ky = f64::from(to.height) / f64::from(from.height.max(1));
    let x = f64::from(to.x) + (f64::from(r.x) - f64::from(from.x)) * kx;
    let y = f64::from(to.y) + (f64::from(r.y) - f64::from(from.y)) * ky;
    Place {
        x: x.round() as i32,
        y: y.round() as i32,
        width: (f64::from(r.width) * kx).round().max(1.0) as u32,
        height: (f64::from(r.height) * ky).round().max(1.0) as u32,
    }
}

/// Places the layers of `start` (each layer's index and its place in format `f` when the gesture began: a drag never
/// piles up rounding) so that their box `from` becomes `to`: each moved and scaled with it, kept on the canvas.
pub fn place_members(s: &mut SceneDef, f: Format, start: &[(usize, Place)], from: Place, to: Place) {
    for &(i, r) in start {
        // (a layer that stays where it is keeps a format it has no place of its own in as it was)
        if let Some(l) = s.layers.get_mut(i).filter(|l| l.place_in(f) != map_place(r, from, to)) {
            *l.place_mut(f) = map_place(r, from, to);
            crate::scenes::sanitize(l);
        }
    }
}

/// How far, at most, the layers of `start` (places in format `f`) move together by (`dx`, `dy`) canvas px: each keeps a
/// quarter of itself on the canvas, on every side alike, as moving one layer does.
pub fn clamp_shift(start: &[(usize, Place)], f: Format, dx: f64, dy: f64) -> (f64, f64) {
    let (cw, ch) = canvas_of(f);
    let axis = |d: f64, at: fn(&Place) -> (i32, u32), c: u32| {
        let keep = |l: u32| (f64::from(l) / 4.0).floor().clamp(1.0, f64::from(c));
        let lo = start.iter().map(|(_, r)| keep(at(r).1) - f64::from(at(r).1) - f64::from(at(r).0)).fold(f64::MIN, f64::max);
        let hi = start.iter().map(|(_, r)| f64::from(c) - keep(at(r).1) - f64::from(at(r).0)).fold(f64::MAX, f64::min);
        d.clamp(lo.min(hi), hi.max(lo))
    };
    (axis(dx, |r| (r.x, r.width), cw), axis(dy, |r| (r.y, r.height), ch))
}

/// Moves layer `i` one step up (`up`) or down the stack: inside its group, past its neighbour; at its group's edge, out
/// of the group (it stays where it is); a layer alone passes a whole group. Its new index.
pub fn step_layer(s: &mut SceneDef, i: usize, up: bool) -> Option<usize> {
    if let Some(g) = s.layers.get(i)?.group {
        let (a, b) = span(s, g)?;
        if (up && i == b) || (!up && i == a) {
            s.layers[i].group = None;
            normalize(s);
            return Some(i);
        }
        let j = if up { i + 1 } else { i - 1 };
        s.layers.swap(i, j);
        return Some(j);
    }
    let j = if up { i + 1 } else { i.checked_sub(1)? };
    let (a, b) = run_of(s, j)?;
    let l = s.layers.remove(i);
    let to = if up { b } else { a };
    s.layers.insert(to, l);
    Some(to)
}

/// Moves group `id`'s run one step up or down: past a layer alone, or past a whole group. Its new run.
pub fn step_group(s: &mut SceneDef, id: u32, up: bool) -> Option<(usize, usize)> {
    let (a, b) = span(s, id)?;
    let (na, nb) = if up { run_of(s, b + 1)? } else { run_of(s, a.checked_sub(1)?)? };
    Some(move_run(s, (a, b), (na, nb)))
}

/// Moves the run `from` to where the run `to` is (`to` shifts toward the place `from` left), as a dragged row does.
/// The moved run's new place.
fn move_run(s: &mut SceneDef, (a, b): (usize, usize), (ta, tb): (usize, usize)) -> (usize, usize) {
    let n = b - a + 1;
    let block: Vec<SceneLayer> = s.layers.drain(a..=b).collect();
    let at = if ta > b { tb + 1 - n } else { ta };
    s.layers.splice(at..at, block);
    (at, at + n - 1)
}

/// Drops the row `what` on the row `on` (a drag in the layers column): a group's row moves its whole run to where the
/// row it is dropped on is (a layer alone, or a whole group); a layer dropped on a layer of a group joins that group
/// there, on a layer alone it leaves its group for that place, on a group's row it joins the group at its top. What
/// is picked after it (None: nothing moved).
pub fn drop_on(s: &mut SceneDef, what: Row, on: Row) -> Option<Row> {
    let out = match (what, on) {
        (Row::Group(g), _) => {
            let from = span(s, g)?;
            let to = match on {
                Row::Group(h) => span(s, h)?,
                Row::Layer(j) => run_of(s, j)?,
            };
            if to == from || s.layers.get(to.0).and_then(|l| l.group) == Some(g) {
                return None;
            }
            move_run(s, from, to);
            Row::Group(g)
        }
        (Row::Layer(i), Row::Group(h)) => {
            if i >= s.layers.len() {
                return None;
            }
            let mut l = s.layers.remove(i);
            l.group = Some(h);
            let at = span(s, h).map_or(s.layers.len().min(i), |(_, b)| b + 1);
            s.layers.insert(at, l);
            Row::Layer(at)
        }
        (Row::Layer(i), Row::Layer(j)) => {
            if i == j || i >= s.layers.len() || j >= s.layers.len() {
                return None;
            }
            let joins = s.layers[j].group;
            let mut l = s.layers.remove(i);
            l.group = joins;
            s.layers.insert(j, l);
            Row::Layer(j)
        }
    };
    normalize(s);
    Some(out)
}

/// A new group's name: "Grupo · " and the name of its top layer.
pub fn new_name(top: &SceneLayer) -> String {
    cast_core::trf("Group · {name}", &[("name", top.title())])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenes::{full, SceneSource};

    fn scene(n: usize) -> SceneDef {
        let layers = (0..n)
            .map(|i| SceneLayer {
                name: Some(format!("L{i}")),
                place: Place { x: 100 * i as i32, y: 50 * i as i32, width: 200, height: 100 },
                ..full(SceneSource::Monitor { connector: format!("M{i}") })
            })
            .collect();
        SceneDef::new("S", layers)
    }

    fn names(s: &SceneDef) -> Vec<String> {
        s.layers.iter().map(|l| format!("{}{}", l.title(), l.group.map(|g| format!("@{g}")).unwrap_or_default())).collect()
    }

    #[test]
    fn grouping_makes_one_run_where_the_top_layer_was_and_ungrouping_keeps_the_places() {
        let mut s = scene(5);
        let g = group(&mut s, &[3, 1], "G".into()).unwrap();
        assert_eq!(names(&s), ["L0", "L2", "L1@1", "L3@1", "L4"], "one run, in their order, its top where L3 was");
        assert_eq!(span(&s, g), Some((2, 3)));
        // grouping layers of a group takes them out of it (the rest stays a group)
        let h = group(&mut s, &[3, 4], "H".into()).unwrap();
        assert_eq!(names(&s), ["L0", "L2", "L1@1", "L3@2", "L4@2"]);
        assert_eq!(s.groups.len(), 2);
        // never inside another group's run: just above it
        let mut t = scene(4);
        let g = group(&mut t, &[1, 2], "G".into()).unwrap();
        group(&mut t, &[0, 2], "H".into()).unwrap();
        assert_eq!(names(&t), ["L1@1", "L0@2", "L2@2", "L3"], "L2 left G; the new run stands above what is left of it");
        assert_eq!(span(&t, g), Some((0, 0)));
        let kept = ungroup(&mut s, h);
        assert_eq!(kept, [3, 4]);
        assert_eq!(names(&s), ["L0", "L2", "L1@1", "L3", "L4"]);
        assert!(s.group(h).is_none());
        assert!(group(&mut s, &[], "x".into()).is_none() && group(&mut s, &[9], "x".into()).is_none());
    }

    #[test]
    fn a_hand_edited_scene_is_brought_back_to_runs_of_known_groups() {
        let mut s = scene(5);
        let g = |id, name: &str| LayerGroup { id, name: name.into(), visible: true, collapsed: false };
        s.groups = vec![g(1, "A"), g(1, "dup"), g(2, &"x".repeat(80)), g(3, "  "), g(4, "empty")];
        for (i, gid) in [(0, Some(1)), (1, Some(2)), (2, Some(1)), (3, Some(1)), (4, Some(9))] {
            s.layers[i].group = gid;
        }
        s.layers.push(SceneLayer { group: Some(3), name: Some("L5".into()), ..full(SceneSource::Monitor { connector: "M5".into() }) });
        let fixed = normalize(&mut s);
        // the duplicate id, L4's unknown group, L0 away from A's run, the empty group
        assert_eq!(fixed, 4, "{s:?}");
        assert_eq!(names(&s), ["L0", "L1@2", "L2@1", "L3@1", "L4", "L5@3"]);
        assert_eq!(s.groups.iter().map(|g| g.id).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(s.groups[1].name.chars().count(), 60);
        assert_eq!(s.groups[2].name, tr("Group"));
        assert_eq!(normalize(&mut s), 0, "nothing more to put right");
    }

    #[test]
    fn a_group_moves_and_scales_its_layers_in_the_format_laid_out_only() {
        let mut s = scene(3);
        let g = group(&mut s, &[1, 2], "G".into()).unwrap();
        let b = bounds(&s, g, Format::Landscape).unwrap();
        assert_eq!(b, Place { x: 100, y: 50, width: 300, height: 150 });
        let start: Vec<(usize, Place)> = members(&s, g).into_iter().map(|i| (i, s.layers[i].place)).collect();
        // twice as big from its top-left corner, then moved
        let to = Place { x: 400, y: 300, width: 600, height: 300 };
        place_members(&mut s, Format::Landscape, &start, b, to);
        assert_eq!(s.layers[1].place, Place { x: 400, y: 300, width: 400, height: 200 });
        assert_eq!(s.layers[2].place, Place { x: 600, y: 400, width: 400, height: 200 });
        assert_eq!(bounds(&s, g, Format::Landscape), Some(to));
        assert!(s.layers.iter().all(|l| l.places.is_empty()), "9:16 and 1:1 untouched");
        // in 9:16 its own places (the fitted ones the first time), the 16:9 untouched
        let tall = bounds(&s, g, Format::Vertical).unwrap();
        let start: Vec<(usize, Place)> = members(&s, g).into_iter().map(|i| (i, s.layers[i].place_in(Format::Vertical))).collect();
        let moved = Place { y: tall.y + 500, ..tall };
        place_members(&mut s, Format::Vertical, &start, tall, moved);
        assert_eq!(bounds(&s, g, Format::Vertical), Some(moved));
        assert_eq!(s.layers[1].place, Place { x: 400, y: 300, width: 400, height: 200 }, "16:9 as it was");
        assert!(s.layers[0].places.is_empty(), "the layer outside the group untouched");
        // a move never takes one of them off the canvas: each keeps a quarter of itself on it, past every edge alike,
        // and the shift stops for the first that would go
        let start = [(1, Place { x: 10, y: 10, width: 400, height: 200 }), (2, Place { x: 1500, y: 900, width: 400, height: 200 })];
        assert_eq!(clamp_shift(&start, Format::Landscape, -50.0, 0.0), (-50.0, 0.0));
        assert_eq!(clamp_shift(&start, Format::Landscape, -5000.0, -5000.0), (-310.0, -160.0), "the first: 100 × 50 of it still on");
        assert_eq!(clamp_shift(&start, Format::Landscape, 500.0, 500.0), (320.0, 130.0), "the second: 100 × 50 of it still on");
        assert_eq!(
            map_place(
                Place { x: 0, y: 0, width: 3, height: 3 },
                Place { x: 0, y: 0, width: 3, height: 3 },
                Place { x: 0, y: 0, width: 1, height: 1 }
            )
            .width,
            1
        );
    }

    #[test]
    fn groups_reorder_as_one_and_layers_step_in_and_out() {
        let mut s = scene(5);
        let g = group(&mut s, &[1, 2], "G".into()).unwrap();
        assert_eq!(names(&s), ["L0", "L1@1", "L2@1", "L3", "L4"]);
        // the group up past L3, then down past L3 and L0
        assert_eq!(step_group(&mut s, g, true), Some((2, 3)));
        assert_eq!(names(&s), ["L0", "L3", "L1@1", "L2@1", "L4"]);
        assert_eq!(step_group(&mut s, g, false), Some((1, 2)));
        assert_eq!(step_group(&mut s, g, false), Some((0, 1)));
        assert_eq!(step_group(&mut s, g, false), None, "at the bottom");
        assert_eq!(names(&s), ["L1@1", "L2@1", "L0", "L3", "L4"]);
        // a layer alone passes the whole group
        assert_eq!(step_layer(&mut s, 2, false), Some(0));
        assert_eq!(names(&s), ["L0", "L1@1", "L2@1", "L3", "L4"]);
        assert_eq!(step_layer(&mut s, 0, true), Some(2));
        assert_eq!(names(&s), ["L1@1", "L2@1", "L0", "L3", "L4"]);
        // inside the group it passes its neighbour; at the edge it leaves the group where it is
        assert_eq!(step_layer(&mut s, 0, true), Some(1));
        assert_eq!(names(&s), ["L2@1", "L1@1", "L0", "L3", "L4"]);
        assert_eq!(step_layer(&mut s, 1, true), Some(1));
        assert_eq!(names(&s), ["L2@1", "L1", "L0", "L3", "L4"]);
        assert_eq!(step_layer(&mut s, 0, true), Some(0), "the last one leaves too");
        assert!(s.groups.is_empty(), "an empty group goes");
    }

    #[test]
    fn rows_dropped_move_groups_whole_and_layers_in_and_out_of_groups() {
        let mut s = scene(6);
        let g = group(&mut s, &[1, 2], "G".into()).unwrap();
        let h = group(&mut s, &[4, 5], "H".into()).unwrap();
        assert_eq!(names(&s), ["L0", "L1@1", "L2@1", "L3", "L4@2", "L5@2"]);
        // G dropped on H: G takes H's place, H comes down
        assert_eq!(drop_on(&mut s, Row::Group(g), Row::Group(h)), Some(Row::Group(g)));
        assert_eq!(names(&s), ["L0", "L3", "L4@2", "L5@2", "L1@1", "L2@1"]);
        // ... and on L0 (a layer alone, below): it goes under it
        drop_on(&mut s, Row::Group(g), Row::Layer(0));
        assert_eq!(names(&s), ["L1@1", "L2@1", "L0", "L3", "L4@2", "L5@2"]);
        assert_eq!(drop_on(&mut s, Row::Group(g), Row::Layer(1)), None, "on itself");
        // L3 dropped on a layer of H: it joins H there
        assert_eq!(drop_on(&mut s, Row::Layer(3), Row::Layer(4)), Some(Row::Layer(4)));
        assert_eq!(names(&s), ["L1@1", "L2@1", "L0", "L4@2", "L3@2", "L5@2"]);
        // L1 dropped on L0 (alone): it leaves G
        drop_on(&mut s, Row::Layer(0), Row::Layer(2));
        assert_eq!(names(&s), ["L2@1", "L0", "L1", "L4@2", "L3@2", "L5@2"]);
        // L0 dropped on G's row: it joins G at its top
        assert_eq!(drop_on(&mut s, Row::Layer(1), Row::Group(g)), Some(Row::Layer(1)));
        assert_eq!(names(&s), ["L2@1", "L0@1", "L1", "L4@2", "L3@2", "L5@2"]);
        for gid in [g, h] {
            let (a, b) = span(&s, gid).unwrap();
            assert!(s.layers[a..=b].iter().all(|l| l.group == Some(gid)), "every group one run");
        }
        assert!(remove(&mut s, h));
        assert_eq!(names(&s), ["L2@1", "L0@1", "L1"]);
    }
}
