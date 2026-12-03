//! Inventaire du joueur et barre d'inventaire (jalon 1, #9 ; cases, #88).
//!
//! L'inventaire tient des `ContentId` du registre : n'importe quelle entrée
//! (un bloc s'y range lui-même, sans item « double »). Des cases en nombre
//! fixe (`inventory` de `survival.ron`), chacune vide ou une pile limitée à
//! la pile maximale de l'entrée (§3.3). Les premières forment la barre du
//! bas ; une case vide choisie est la **main vide** (règles `EmptyHand`,
//! §3.6). Plein : l'item ramassé reste au sol, le reste d'un don tombe.
//!
//! La barre est **réflexive du registre** (§3.11) : icône (calculée par le
//! moteur, #70) et nom viennent de l'entrée, l'UI ne connaît aucun bloc.

use bevy::input::mouse::MouseWheel;
use bevy::prelude::*;
use bevy::window::PrimaryWindow;

use voxel_core::crafting;
use voxel_core::registry::{ContentId, Kind, Registry};
use voxel_core::slots::{self, Slot};
use voxel_core::survival::InventorySize;

use crate::items;
use crate::player::{CursorCaptured, Player, PLAYER_HEIGHT_M};
use crate::ui;
use crate::{GameWorld, HeldBlockText};

#[derive(Resource)]
pub struct Inventory {
    slots: Vec<Slot>,
    /// Les `hotbar` premières cases forment la barre du bas.
    hotbar: usize,
    /// Dans `0..hotbar`.
    selected: usize,
    /// La pile tenue par la souris dans la fenêtre d'inventaire.
    held: Slot,
}

impl Default for Inventory {
    fn default() -> Self {
        Self::new(InventorySize::default())
    }
}

impl Inventory {
    pub fn new(size: InventorySize) -> Self {
        Self { slots: vec![None; size.slots as usize], hotbar: size.hotbar as usize, selected: 0, held: None }
    }

    /// Range `n` exemplaires de `id` ; rend ce qui n'a pas tenu.
    pub fn add(&mut self, registry: &Registry, id: ContentId, n: u32) -> u32 {
        slots::add(&mut self.slots, registry, id, n)
    }

    /// L'entrée en main ; `None` = main vide.
    pub fn selected(&self) -> Option<ContentId> {
        self.slots[self.selected].map(|(id, _)| id)
    }

    /// Retire un exemplaire de la case en main ; vidée, elle devient la
    /// main vide.
    pub fn take_selected(&mut self) {
        let slot = &mut self.slots[self.selected];
        if let Some((_, n)) = slot {
            *n -= 1;
            if *n == 0 {
                *slot = None;
            }
        }
    }

    /// Retire un exemplaire de `id`, de la dernière case qui en tient.
    pub fn remove(&mut self, id: ContentId) {
        slots::remove(&mut self.slots, id);
    }

    /// Cases et case choisie, pour la save. La pile tenue par la souris y
    /// retourne (au-delà des cases si elles sont pleines : la relecture la
    /// fera tomber).
    pub fn to_save(&self) -> (Vec<Slot>, usize) {
        let mut cases = self.slots.clone();
        if self.held.is_some() {
            match cases.iter_mut().find(|s| s.is_none()) {
                Some(free) => *free = self.held,
                None => cases.push(self.held),
            }
        }
        (cases, self.selected)
    }

    /// Inventaire relu dans une save : chaque pile à sa place si elle y
    /// tient (case existante, pile maximale respectée), sinon rangée
    /// ailleurs. Rend ce qui ne tient plus, à faire tomber.
    pub fn restore(&mut self, registry: &Registry, saved: Vec<Slot>, selected: usize) -> Vec<(ContentId, u32)> {
        self.slots.fill(None);
        self.held = None;
        self.selected = selected.min(self.hotbar - 1);
        let mut moved = Vec::new();
        for (i, slot) in saved.into_iter().enumerate() {
            let Some((id, n)) = slot else { continue };
            match self.slots.get_mut(i) {
                Some(case) if n <= registry.max_stack(id) => *case = Some((id, n)),
                _ => moved.push((id, n)),
            }
        }
        moved.into_iter().map(|(id, n)| (id, self.add(registry, id, n))).filter(|&(_, left)| left > 0).collect()
    }

    /// Vide tout l'inventaire (mort) et rend ce qu'il tenait.
    pub fn take_all(&mut self) -> Vec<(ContentId, u32)> {
        let all = self.slots.iter().chain([&self.held]).flatten().copied().collect();
        self.slots.fill(None);
        self.held = None;
        all
    }

    /// Décale la sélection, cyclique sur la barre (`step` = ±1).
    pub fn scroll(&mut self, step: isize) {
        self.selected = (self.selected as isize + step).rem_euclid(self.hotbar as isize) as usize;
    }

    /// Clic sur la case `i` de la fenêtre d'inventaire.
    fn click(&mut self, i: usize, registry: &Registry) {
        if let Some(slot) = self.slots.get_mut(i) {
            slots::click(slot, &mut self.held, registry);
        }
    }
}

/// Range `n` exemplaires de `id` ; ce qui ne tient pas tombe au sol, au
/// centre du joueur. Pour ce que le joueur reçoit (fabrication, `/give`, G).
pub fn give(commands: &mut Commands, inventory: &mut Inventory, registry: &Registry, player: &Player, id: ContentId, n: u32) {
    let left = inventory.add(registry, id, n);
    items::drop_items(commands, id, left, player_center(player));
}

pub fn player_center(player: &Player) -> Vec3 {
    player.feet() + Vec3::Y * PLAYER_HEIGHT_M / 2.0
}

/// Molette : change l'entrée en main.
pub fn scroll_selection(
    mut wheel: MessageReader<MouseWheel>,
    captured: Res<CursorCaptured>,
    mut inventory: ResMut<Inventory>,
) {
    // Somme des crans de la frame (trackpads : plusieurs petits événements).
    let scroll: f32 = wheel.read().map(|w| w.y).sum();
    if captured.0 && scroll != 0.0 {
        inventory.scroll(if scroll > 0.0 { 1 } else { -1 });
    }
}

/// Fenêtre d'inventaire (#88), touche E : toutes les cases, la barre en
/// bas. Ouverte sur un bloc (effet `Open`, coffre, #82), les cases du bloc
/// au-dessus.
#[derive(Component, Default)]
pub struct InventoryWindow {
    block: Option<[i64; 3]>,
}

/// Une case de la fenêtre : de l'inventaire, ou du bloc ouvert.
#[derive(Component, Clone, Copy)]
pub enum SlotButton {
    Player(usize),
    Block(usize),
}

/// Ouvre la fenêtre du bloc (effet `Open`, #82).
#[derive(Message)]
pub struct OpenStorage(pub [i64; 3]);

/// La pile tenue par la souris, qui suit le curseur.
#[derive(Component)]
#[require(crate::menu::InWorld)]
pub struct HeldStack;

/// Touche E : ouvre ou ferme la fenêtre d'inventaire.
pub fn toggle_inventory_window(
    mut commands: Commands,
    keys: Res<ButtonInput<KeyCode>>,
    opened: Query<Entity, With<ui::GameWindow>>,
    window: Query<Entity, With<InventoryWindow>>,
) {
    if !keys.just_pressed(KeyCode::KeyE) {
        return;
    }
    match window.single() {
        Ok(window) => commands.entity(window).despawn(),
        Err(_) => {
            let window = ui::open(&mut commands, &opened, "Inventaire");
            commands.entity(window).insert(InventoryWindow::default());
        }
    }
}

/// Ouvre la fenêtre du bloc demandé par l'effet `Open`, titrée de son
/// entrée.
pub fn open_storage_window(
    mut commands: Commands,
    mut open: MessageReader<OpenStorage>,
    game: Res<GameWorld>,
    opened: Query<Entity, With<ui::GameWindow>>,
) {
    let Some(&OpenStorage(v)) = open.read().last() else { return };
    let registry = &game.world.registry;
    let title = game.world.voxel(v).map_or("???", |id| identifier(registry, id));
    let window = ui::open(&mut commands, &opened, title);
    commands.entity(window).insert(InventoryWindow { block: Some(v) });
}

/// Remplit la fenêtre à son ouverture et quand l'inventaire ou le bloc
/// ouvert change : les cases du bloc, les cases hors barre, puis la barre,
/// par rangées de la largeur de la barre. Le bloc ouvert a disparu ou
/// changé : la fenêtre se ferme.
#[allow(clippy::too_many_arguments)]
pub fn fill_inventory_window(
    mut commands: Commands,
    game: Res<GameWorld>,
    inventory: Res<Inventory>,
    icons: Res<ui::Icons>,
    window: Query<(Entity, Ref<InventoryWindow>)>,
    grids: Query<Entity, With<SlotGrid>>,
    held: Query<Entity, With<HeldStack>>,
    // Les cases du bloc affichées : son contenu peut changer sans clic
    // (cassé, une règle), et `GameWorld` change à chaque tick.
    mut shown: Local<Vec<Slot>>,
) {
    let Ok((window, opened)) = window.single() else { return };
    let block = match opened.block {
        Some(v) => match game.world.stored(v) {
            Some(cases) => cases,
            None => return commands.entity(window).despawn(),
        },
        None => &[],
    };
    if !opened.is_added() && !inventory.is_changed() && !icons.is_changed() && *shown == block {
        return;
    }
    *shown = block.to_vec();
    grids.iter().chain(&held).for_each(|e| commands.entity(e).despawn());
    let registry = &game.world.registry;
    let row = |n| Node { display: Display::Grid, grid_template_columns: RepeatedGridTrack::px(n, 44.0), column_gap: Val::Px(4.0), row_gap: Val::Px(4.0), ..default() };
    let width = inventory.hotbar as u16;
    commands.entity(window).with_children(|w| {
        let (bar, rest) = inventory.slots.split_at(inventory.hotbar);
        // Première case de l'inventaire de chaque grille ; `None` : le bloc.
        for (cases, first) in [(block, None), (rest, Some(inventory.hotbar)), (bar, Some(0))] {
            if cases.is_empty() {
                continue;
            }
            w.spawn((SlotGrid, row(width))).with_children(|grid| {
                for (k, slot) in cases.iter().enumerate() {
                    let mut case = match *slot {
                        Some((id, n)) => grid.spawn(ui::slot(registry, &icons, id, n, Color::BLACK)),
                        None => grid.spawn(ui::empty_slot(Color::BLACK)),
                    };
                    case.insert((first.map_or(SlotButton::Block(k), |f| SlotButton::Player(f + k)), Button));
                }
            });
        }
    });
    if let Some((id, n)) = inventory.held {
        commands.spawn((HeldStack, ui::slot(registry, &icons, id, n, Color::WHITE), GlobalZIndex(10), Pickable::IGNORE));
    }
}

/// Une grille de cases de la fenêtre d'inventaire.
#[derive(Component)]
pub struct SlotGrid;

/// Clic sur une case : prend, pose, complète ou échange (`slots::click`),
/// dans l'inventaire comme dans le bloc ouvert.
pub fn click_slot(
    mut game: ResMut<GameWorld>,
    mut inventory: ResMut<Inventory>,
    mut storage: ResMut<items::StorageChanged>,
    window: Query<&InventoryWindow>,
    clicked: Query<(&Interaction, &SlotButton), Changed<Interaction>>,
) {
    for (interaction, &button) in &clicked {
        if *interaction != Interaction::Pressed {
            continue;
        }
        match button {
            SlotButton::Player(i) => inventory.click(i, &game.world.registry),
            SlotButton::Block(i) => {
                let Some(v) = window.single().ok().and_then(|w| w.block) else { continue };
                let world = &mut game.world;
                let Some(mut slot) = world.stored(v).and_then(|cases| cases.get(i).copied()) else { continue };
                slots::click(&mut slot, &mut inventory.held, &world.registry);
                if let Some(cases) = world.stored_mut(v) {
                    cases[i] = slot;
                }
                storage.0.insert(v);
            }
        }
    }
}

/// La pile tenue suit le curseur ; fenêtre fermée (E, Échap, une autre
/// fenêtre), elle retourne dans l'inventaire, et ce qui ne tient pas tombe.
pub fn follow_or_put_back_held(
    mut commands: Commands,
    game: Res<GameWorld>,
    mut inventory: ResMut<Inventory>,
    window: Query<(), With<InventoryWindow>>,
    cursor: Query<&Window, With<PrimaryWindow>>,
    mut held: Query<(Entity, &mut Node), With<HeldStack>>,
    player: Query<&Player>,
) {
    if window.is_empty() {
        if let Some((id, n)) = inventory.held.take() {
            let left = inventory.add(&game.world.registry, id, n);
            if let Ok(player) = player.single() {
                items::drop_items(&mut commands, id, left, player_center(player));
            }
        }
        held.iter().for_each(|(e, _)| commands.entity(e).despawn());
        return;
    }
    let Some(at) = cursor.single().ok().and_then(Window::cursor_position) else { return };
    for (_, mut node) in &mut held {
        node.position_type = PositionType::Absolute;
        node.left = Val::Px(at.x - 22.0);
        node.top = Val::Px(at.y - 22.0);
    }
}

/// Menu de fabrication (#46), fenêtre de `ui.rs`.
#[derive(Component)]
pub struct CraftMenu;

/// Une ligne du menu : la `n`-ième recette sans station
/// (`crafting::without_station`, ordre du registre).
#[derive(Component)]
pub struct RecipeButton(usize);

/// Touche C : ouvre ou ferme le menu de fabrication.
pub fn toggle_craft_menu(
    mut commands: Commands,
    keys: Res<ButtonInput<KeyCode>>,
    opened: Query<Entity, With<ui::GameWindow>>,
    menu: Query<Entity, With<CraftMenu>>,
) {
    if !keys.just_pressed(KeyCode::KeyC) {
        return;
    }
    match menu.single() {
        Ok(menu) => {
            commands.entity(menu).despawn();
        }
        Err(_) => {
            let window = ui::open(&mut commands, &opened, "Fabrication");
            commands.entity(window).insert(CraftMenu);
        }
    }
}

/// Remplit le menu à son ouverture et quand l'inventaire change : une
/// ligne par recette sans station, grisée si les items manquent. Tout vient
/// du registre — une recette ajoutée au contenu apparaît sans code.
pub fn fill_craft_menu(
    mut commands: Commands,
    game: Res<GameWorld>,
    inventory: Res<Inventory>,
    icons: Res<ui::Icons>,
    menu: Query<(Entity, Ref<CraftMenu>)>,
    rows: Query<Entity, With<RecipeButton>>,
) {
    let Ok((menu, added)) = menu.single() else { return };
    if !added.is_added() && !inventory.is_changed() && !icons.is_changed() {
        return;
    }
    for row in &rows {
        commands.entity(row).despawn();
    }
    let registry = &game.world.registry;
    let recipes: Vec<_> = crafting::without_station(registry).collect();
    if recipes.is_empty() {
        commands.entity(menu).with_child((RecipeButton(0), Text::new("aucune recette sans station")));
        return;
    }
    commands.entity(menu).with_children(|list| {
        for (n, (product, recipe)) in recipes.into_iter().enumerate() {
            let makeable = crafting::inputs_from(registry, recipe, &inventory.slots).is_some();
            list.spawn((
                RecipeButton(n),
                Button,
                Node { column_gap: Val::Px(6.0), padding: UiRect::all(Val::Px(4.0)), align_items: AlignItems::Center, ..default() },
                BackgroundColor(if makeable { Color::srgb(0.25, 0.35, 0.25) } else { Color::srgb(0.2, 0.2, 0.2) }),
            ))
            .with_children(|row| {
                row.spawn(ui::slot(registry, &icons, product, recipe.count, Color::BLACK));
                row.spawn(Text::new(format!("{}  ←", identifier(registry, product))));
                // Entrées groupées par entrée, dans l'ordre de la recette.
                let mut inputs: Vec<(ContentId, u32)> = Vec::new();
                for id in recipe.inputs.iter().filter_map(|s| registry.lookup(s)) {
                    match inputs.iter_mut().find(|(c, _)| *c == id) {
                        Some((_, n)) => *n += 1,
                        None => inputs.push((id, 1)),
                    }
                }
                for (id, count) in inputs {
                    row.spawn(ui::slot(registry, &icons, id, count, Color::BLACK));
                }
            });
        }
    });
}

/// Clic sur une recette faisable : consomme ses entrées, ajoute le produit
/// (ce qui ne tient pas tombe). Le menu reste ouvert (l'inventaire change →
/// il se remplit à nouveau).
pub fn click_recipe(
    mut commands: Commands,
    game: Res<GameWorld>,
    mut inventory: ResMut<Inventory>,
    player: Query<&Player>,
    clicked: Query<(&Interaction, &RecipeButton), Changed<Interaction>>,
) {
    let Ok(player) = player.single() else { return };
    for (interaction, &RecipeButton(n)) in &clicked {
        if *interaction != Interaction::Pressed {
            continue;
        }
        let registry = &game.world.registry;
        let Some((product, recipe)) = crafting::without_station(registry).nth(n) else { continue };
        let Some(used) = crafting::inputs_from(registry, recipe, &inventory.slots) else { continue };
        used.into_iter().for_each(|id| inventory.remove(id));
        give(&mut commands, &mut inventory, registry, player, product, recipe.count);
    }
}

/// Debug — touche G : un exemplaire de chaque bloc solide ou liquide et de
/// chaque entité (#15) du registre, pour
/// essayer un contenu qui n'existe pas dans le monde généré. Découvert dans
/// le registre, aucune liste en dur.
pub fn give_all_blocks(
    mut commands: Commands,
    keys: Res<ButtonInput<KeyCode>>,
    game: Res<GameWorld>,
    mut inventory: ResMut<Inventory>,
    player: Query<&Player>,
) {
    let Ok(player) = player.single() else { return };
    if !keys.just_pressed(KeyCode::KeyG) {
        return;
    }
    let registry = &game.world.registry;
    for (id, entry) in registry.iter() {
        if entry.block().is_some_and(|b| b.solid || b.liquid.is_some()) || entry.entity().is_some() {
            give(&mut commands, &mut inventory, registry, player, id, 1);
        }
    }
}

/// Racine UI de la barre d'inventaire (bas de l'écran, centrée).
#[derive(Component)]
#[require(crate::menu::InWorld)]
pub struct HotbarRoot;

pub fn spawn_hotbar(mut commands: Commands) {
    commands.spawn((
        HotbarRoot,
        Node {
            position_type: PositionType::Absolute,
            bottom: Val::Px(48.0),
            width: Val::Percent(100.0),
            justify_content: JustifyContent::Center,
            column_gap: Val::Px(6.0),
            ..default()
        },
    ));
}

/// Reconstruit la barre quand l'inventaire change (rare : ramassage, pose,
/// molette) plutôt que de la synchroniser case par case.
pub fn update_hotbar(
    mut commands: Commands,
    inventory: Res<Inventory>,
    game: Res<GameWorld>,
    icons: Res<ui::Icons>,
    root: Query<Entity, With<HotbarRoot>>,
    mut held_text: Query<&mut Text, With<HeldBlockText>>,
) {
    if !inventory.is_changed() && !icons.is_changed() {
        return;
    }
    let registry = &game.world.registry;
    if let Ok(mut text) = held_text.single_mut() {
        text.0 = match inventory.selected() {
            Some(id) => format!("en main : {}", identifier(registry, id)),
            None if inventory.slots.iter().all(Option::is_none) => "inventaire vide : casse des blocs".to_string(),
            None => "main vide".to_string(),
        };
    }
    let Ok(root) = root.single() else { return };
    commands.entity(root).despawn_children().with_children(|bar| {
        for (i, slot) in inventory.slots[..inventory.hotbar].iter().enumerate() {
            let border = if i == inventory.selected { Color::WHITE } else { Color::BLACK };
            match *slot {
                Some((id, count)) => bar.spawn(ui::slot(registry, &icons, id, count, border)),
                None => bar.spawn(ui::empty_slot(border)),
            };
        }
    });
}

fn identifier(registry: &Registry, id: ContentId) -> &str {
    registry.get(id).map_or("???", |e| e.identifier.as_str())
}

/// Couleur d'une entrée sans icône (#70) : celle du bloc, gris sinon.
pub fn color(registry: &Registry, id: ContentId) -> Color {
    match registry.get(id).map(|e| &e.kind) {
        Some(Kind::Block(b)) => Color::srgb(b.color[0], b.color[1], b.color[2]),
        _ => Color::srgb(0.5, 0.5, 0.5),
    }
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
        let (a, b) = (reg.lookup("t:stone").unwrap(), reg.lookup("t:egg").unwrap());
        (reg, a, b)
    }

    #[test]
    fn hotbar_slots_and_empty_hand() {
        let (reg, a, b) = registry();
        let mut inv = Inventory::new(InventorySize { slots: 4, hotbar: 2 });
        assert_eq!(inv.selected(), None);
        inv.take_selected(); // main vide : sans effet

        assert_eq!(inv.add(&reg, a, 1), 0);
        assert_eq!(inv.selected(), Some(a));
        assert_eq!(inv.add(&reg, b, 20), 0, "16 œufs, puis une seconde case");
        assert_eq!(inv.slots, vec![Some((a, 1)), Some((b, 16)), Some((b, 4)), None]);

        inv.scroll(1);
        assert_eq!(inv.selected(), Some(b));
        inv.scroll(1); // cyclique sur la barre seule
        assert_eq!(inv.selected(), Some(a));
        inv.take_selected(); // case vidée : main vide, la sélection reste
        assert_eq!(inv.selected(), None);
        assert_eq!(inv.add(&reg, a, 64 * 3), 64, "deux cases libres : 128 pierres");
    }

    #[test]
    fn restore_cuts_old_stacks_and_returns_what_no_longer_fits() {
        let (reg, a, b) = registry();
        let mut inv = Inventory::new(InventorySize { slots: 3, hotbar: 2 });
        // Save d'avant #88 : une pile par entrée, sans limite.
        let left = inv.restore(&reg, vec![Some((a, 100)), Some((b, 3)), None, Some((b, 30))], 5);
        assert_eq!(inv.slots, vec![Some((a, 64)), Some((b, 16)), Some((a, 36))]);
        assert_eq!(left, vec![(b, 17)], "plus de case pour le reste des œufs");
        assert_eq!(inv.selected, 1);
    }

    #[test]
    fn held_stack_is_saved_and_dropped_on_death() {
        let (reg, a, _) = registry();
        let mut inv = Inventory::new(InventorySize { slots: 2, hotbar: 1 });
        inv.add(&reg, a, 5);
        inv.click(0, &reg); // la pile passe sur la souris
        assert_eq!(inv.to_save(), (vec![Some((a, 5)), None], 0));
        assert_eq!(inv.take_all(), vec![(a, 5)]);
        assert_eq!(inv.to_save(), (vec![None, None], 0));
    }
}
