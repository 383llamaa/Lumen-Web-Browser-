//! groups.rs: tab group model plus the ordering rule that keeps group members together.

use eframe::egui::Color32;

pub type GroupId = u64;

#[derive(Clone)]
pub struct Group {
    pub id: GroupId,
    pub name: String,
    pub color: usize, // index into PALETTE
    pub collapsed: bool,
}

impl Group {
    pub fn color32(&self) -> Color32 {
        PALETTE[self.color % PALETTE.len()].1
    }

    pub fn label(&self) -> &str {
        if self.name.is_empty() {
            "Group"
        } else {
            &self.name
        }
    }
}

pub const PALETTE: [(&str, Color32); 8] = [
    ("Blue", Color32::from_rgb(90, 150, 240)),
    ("Red", Color32::from_rgb(230, 90, 90)),
    ("Yellow", Color32::from_rgb(230, 190, 70)),
    ("Green", Color32::from_rgb(90, 200, 120)),
    ("Pink", Color32::from_rgb(235, 120, 190)),
    ("Purple", Color32::from_rgb(160, 110, 230)),
    ("Cyan", Color32::from_rgb(80, 200, 210)),
    ("Orange", Color32::from_rgb(240, 150, 70)),
];

/// Reorder `items` (stable) so that
///  1. pinned items come first, and
///  2. every group's members are contiguous, placed where the group's first member was.
/// Returns true if anything moved.
pub fn normalize<T>(
    items: &mut Vec<T>,
    pinned: impl Fn(&T) -> bool,
    group: impl Fn(&T) -> Option<GroupId>,
) -> bool {
    // Each slot is one ungrouped item or one whole group; slots keep first-appearance order.
    let mut slots: Vec<(Option<GroupId>, Vec<usize>)> = Vec::new();
    for (i, it) in items.iter().enumerate() {
        match group(it) {
            Some(g) if !pinned(it) => match slots.iter_mut().find(|(sg, _)| *sg == Some(g)) {
                Some((_, members)) => members.push(i),
                None => slots.push((Some(g), vec![i])),
            },
            _ => slots.push((None, vec![i])),
        }
    }
    let (pin, rest): (Vec<_>, Vec<_>) = slots.into_iter().partition(|(g, m)| g.is_none() && pinned(&items[m[0]]));
    let order: Vec<usize> = pin.into_iter().chain(rest).flat_map(|(_, m)| m).collect();
    if order.iter().enumerate().all(|(pos, &i)| pos == i) {
        return false;
    }
    let mut old: Vec<Option<T>> = std::mem::take(items).into_iter().map(Some).collect();
    items.extend(order.into_iter().map(|i| old[i].take().expect("each index used once")));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq)]
    struct T(u32, bool, Option<u64>); // id, pinned, group

    fn ids(v: &[T]) -> Vec<u32> {
        v.iter().map(|t| t.0).collect()
    }

    fn run(v: &mut Vec<T>) -> bool {
        normalize(v, |t| t.1, |t| t.2)
    }

    #[test]
    fn groups_become_contiguous_at_first_member() {
        let mut v = vec![T(1, false, Some(7)), T(2, false, None), T(3, false, Some(7)), T(4, false, None), T(5, false, Some(8)), T(6, false, Some(7))];
        assert!(run(&mut v));
        assert_eq!(ids(&v), vec![1, 3, 6, 2, 4, 5]);
        assert!(!run(&mut v)); // idempotent
    }

    #[test]
    fn pinned_first_and_never_grouped() {
        let mut v = vec![T(1, false, None), T(2, true, Some(7)), T(3, false, Some(7)), T(4, true, None)];
        run(&mut v);
        assert_eq!(ids(&v), vec![2, 4, 1, 3]);
    }

    #[test]
    fn ungrouped_order_preserved() {
        let mut v = vec![T(1, false, None), T(2, false, None), T(3, false, None)];
        assert!(!run(&mut v));
        assert_eq!(ids(&v), vec![1, 2, 3]);
    }

    #[test]
    fn two_groups_interleaved() {
        let mut v = vec![T(1, false, Some(1)), T(2, false, Some(2)), T(3, false, Some(1)), T(4, false, Some(2))];
        run(&mut v);
        assert_eq!(ids(&v), vec![1, 3, 2, 4]);
    }
}
