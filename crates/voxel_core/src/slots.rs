//! Cases d'un conteneur (#87, §3.3) : chacune vide ou une pile, une entrée
//! et un nombre, jamais plus que la pile maximale de l'entrée. Servent à
//! l'état des blocs (établi, coffre) et à l'inventaire du joueur (#88).

use crate::registry::{ContentId, Registry};

/// Une case : `None` = vide.
pub type Slot = Option<(ContentId, u32)>;

/// Range `n` exemplaires de `id` : d'abord sur les piles de la même entrée,
/// puis dans les cases vides, dans l'ordre. Rend ce qui n'a pas tenu.
pub fn add(slots: &mut [Slot], registry: &Registry, id: ContentId, mut n: u32) -> u32 {
    let max = registry.max_stack(id);
    for slot in slots.iter_mut() {
        if let Some((c, count)) = slot
            && *c == id
            && *count < max
        {
            let put = n.min(max - *count);
            *count += put;
            n -= put;
        }
    }
    for slot in slots.iter_mut().filter(|s| s.is_none()) {
        if n == 0 {
            break;
        }
        let put = n.min(max);
        *slot = Some((id, put));
        n -= put;
    }
    n
}

/// Retire un exemplaire de `id`, de la dernière case qui en tient (la barre
/// du bas, en tête, se vide en dernier). Faux s'il n'y en a pas.
pub fn remove(slots: &mut [Slot], id: ContentId) -> bool {
    let Some(slot) = slots.iter_mut().rev().find(|s| s.is_some_and(|(c, _)| c == id)) else { return false };
    if let Some((_, n)) = slot {
        *n -= 1;
        if *n == 0 {
            *slot = None;
        }
    }
    true
}

/// Clic sur une case d'une fenêtre, `held` étant la pile tenue par la
/// souris : main vide, on prend la pile ; sur une case vide, on pose ; sur
/// la même entrée, on complète jusqu'au maximum ; sur une autre, on échange.
pub fn click(slot: &mut Slot, held: &mut Slot, registry: &Registry) {
    match (slot.as_mut(), held.as_mut()) {
        (Some((c, n)), Some((h, m))) if c == h => {
            let put = (*m).min(registry.max_stack(*c).saturating_sub(*n));
            *n += put;
            *m -= put;
            if *m == 0 {
                *held = None;
            }
        }
        _ => std::mem::swap(slot, held),
    }
}

/// Un exemplaire par item rangé, case après case (fabrication, contenu qui
/// tombe au sol).
pub fn items(slots: &[Slot]) -> impl Iterator<Item = ContentId> + '_ {
    slots.iter().flatten().flat_map(|&(id, n)| std::iter::repeat_n(id, n as usize))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> (Registry, ContentId, ContentId) {
        let reg = Registry::from_ron(
            r#"[
                (identifier: "t:stone", kind: Block((solid: true, color: (1.0, 1.0, 1.0)))),
                (identifier: "t:egg", kind: Block((solid: true, color: (1.0, 1.0, 1.0))), max_stack: Some(16)),
            ]"#,
        )
        .unwrap();
        let (stone, egg) = (reg.lookup("t:stone").unwrap(), reg.lookup("t:egg").unwrap());
        (reg, stone, egg)
    }

    #[test]
    fn a_stack_never_goes_past_its_maximum() {
        let (reg, stone, egg) = registry();
        let mut slots = vec![None; 3];
        assert_eq!(add(&mut slots, &reg, stone, 70), 0);
        assert_eq!(slots, vec![Some((stone, 64)), Some((stone, 6)), None]);
        // La pile pas pleine se complète avant d'ouvrir une case.
        assert_eq!(add(&mut slots, &reg, stone, 60), 0);
        assert_eq!(slots, vec![Some((stone, 64)), Some((stone, 64)), Some((stone, 2))]);
        // Plus de case vide : ce qui ne tient pas est rendu.
        assert_eq!(add(&mut slots, &reg, egg, 5), 5);
        slots[2] = None;
        assert_eq!(add(&mut slots, &reg, egg, 20), 4, "16 œufs au plus par case");
        assert_eq!(items(&slots).filter(|&i| i == egg).count(), 16);
        assert_eq!(items(&slots).count(), 64 + 64 + 16);
    }

    #[test]
    fn remove_takes_from_the_last_slot() {
        let (_, stone, egg) = registry();
        let mut slots = vec![Some((stone, 2)), Some((egg, 1)), Some((stone, 1))];
        assert!(remove(&mut slots, stone));
        assert_eq!(slots, vec![Some((stone, 2)), Some((egg, 1)), None]);
        assert!(remove(&mut slots, egg) && remove(&mut slots, stone));
        assert_eq!(slots, vec![Some((stone, 1)), None, None]);
        assert!(!remove(&mut slots, egg));
    }

    #[test]
    fn clicking_takes_puts_merges_and_swaps() {
        let (reg, stone, egg) = registry();
        let (mut slot, mut held) = (Some((stone, 10)), None);
        click(&mut slot, &mut held, &reg); // prendre
        assert_eq!((slot, held), (None, Some((stone, 10))));
        click(&mut slot, &mut held, &reg); // poser
        assert_eq!((slot, held), (Some((stone, 10)), None));
        let mut held = Some((stone, 60));
        click(&mut slot, &mut held, &reg); // compléter : 54 tiennent
        assert_eq!((slot, held), (Some((stone, 64)), Some((stone, 6))));
        let mut held = Some((egg, 3));
        click(&mut slot, &mut held, &reg); // autre entrée : échange
        assert_eq!((slot, held), (Some((egg, 3)), Some((stone, 64))));
    }
}
