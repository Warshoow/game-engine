//! Menu principal (#42) : choisir ou créer un monde, régler la machine, et
//! « Sauver et quitter » en jeu.
//!
//! Deux états Bevy. En `Menu`, aucun monde n'est chargé : tous les systèmes
//! du jeu attendent que [`GameWorld`] existe (`main.rs`). Entrer en `Playing`
//! charge le monde de [`WorldChoice`] (`setup_world`) ; en sortir écrit tout,
//! puis retire ce que le monde avait créé :
//! - **entités** : toute entité du monde porte [`InWorld`] (le plus souvent
//!   exigé par son composant : `Player`, `Mob`, `ChunkMesh`…) ;
//! - **ressources** : celles qui tiennent de la mémoire ou une tâche, listées
//!   dans [`leave_world`]. Les petites sont remplacées à l'entrée suivante.
//!
//! Une entité ou une ressource ajoutée au jeu doit suivre cette règle, sinon
//! elle survit d'un monde à l'autre.

use bevy::prelude::*;
use bevy::window::{CursorGrabMode, CursorOptions, PrimaryWindow};

use voxel_core::save::{list_worlds, seed_from_text, world_folder};

use crate::settings::{self, Settings};
use crate::ui::{self, Focus, GameWindow, TextField};
use crate::{base_dir, GameWorld};

#[derive(States, Default, Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum AppState {
    #[default]
    Menu,
    Playing,
}

/// Marque une entité qui appartient au monde chargé : retirée en le
/// quittant.
#[derive(Component, Default)]
pub struct InWorld;

/// Le monde à ouvrir : son dossier dans `saves/`, et la seed s'il est neuf.
#[derive(Resource, Clone)]
pub struct WorldChoice {
    pub folder: String,
    pub seed: u64,
}

/// Erreur affichée en haut du menu (save refusée…).
#[derive(Resource, Default)]
pub struct MenuMessage(pub String);

pub fn saves_dir() -> std::path::PathBuf {
    base_dir().join("saves")
}

pub struct MenuPlugin;

impl Plugin for MenuPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<MenuMessage>()
            .add_systems(OnEnter(AppState::Menu), (free_cursor, spawn_menu))
            .add_systems(Update, (menu_buttons, focus_field).run_if(in_state(AppState::Menu)))
            // Pas d'ordre avec `ui::close_on_escape` : un ordre ferait appliquer
            // les commandes entre les deux, et Échap fermerait la pause qu'il
            // vient d'ouvrir. Sans ordre, les deux voient les fenêtres d'avant.
            .add_systems(Update, (open_pause, pause_buttons).run_if(resource_exists::<GameWorld>))
            .add_systems(
                OnExit(AppState::Playing),
                (crate::save::save_edited_chunks, crate::save::save_on_leave, leave_world)
                    .chain()
                    .run_if(resource_exists::<GameWorld>),
            );
    }
}

/// Ce que fait un bouton du menu.
#[derive(Component, Clone)]
enum Action {
    Play(String),
    NewWorld,
    Create,
    Settings,
    Back,
    Quit,
    Sensitivity(f32),
    View(f32),
}

/// Racine de l'écran affiché.
#[derive(Component)]
struct Screen;

#[derive(Component)]
struct NameField;

#[derive(Component)]
struct SeedField;

#[derive(Component)]
struct SettingsText;

fn free_cursor(mut cursor: Query<&mut CursorOptions, With<PrimaryWindow>>, mut captured: ResMut<crate::player::CursorCaptured>) {
    captured.0 = false;
    if let Ok(mut options) = cursor.single_mut() {
        options.grab_mode = CursorGrabMode::None;
        options.visible = true;
    }
}

fn spawn_menu(mut commands: Commands, message: Res<MenuMessage>) {
    commands.spawn((Camera2d, DespawnOnExit(AppState::Menu)));
    main_screen(&mut commands, &message.0);
}

fn screen(commands: &mut Commands, title: &str) -> Entity {
    commands
        .spawn((
            Screen,
            DespawnOnExit(AppState::Menu),
            Node {
                width: Val::Percent(100.0),
                height: Val::Percent(100.0),
                flex_direction: FlexDirection::Column,
                align_items: AlignItems::Center,
                justify_content: JustifyContent::Center,
                row_gap: Val::Px(10.0),
                ..default()
            },
            BackgroundColor(Color::srgb(0.08, 0.09, 0.12)),
            children![(Text::new(title), TextFont::from_font_size(32.0))],
        ))
        .id()
}

fn button(label: impl Into<String>, action: Action) -> impl Bundle {
    (
        Button,
        action,
        Node { width: Val::Px(360.0), padding: UiRect::all(Val::Px(8.0)), justify_content: JustifyContent::Center, ..default() },
        BackgroundColor(Color::srgb(0.2, 0.22, 0.28)),
        children![Text::new(label)],
    )
}

fn main_screen(commands: &mut Commands, message: &str) {
    let root = screen(commands, "Moteur Voxel");
    commands.entity(root).with_children(|s| {
        if !message.is_empty() {
            s.spawn((Text::new(message), TextColor(Color::srgb(1.0, 0.5, 0.4)), Node { max_width: Val::Px(700.0), ..default() }));
        }
        let worlds = list_worlds(&saves_dir());
        if worlds.is_empty() {
            s.spawn(Text::new("Aucun monde."));
        }
        for (folder, meta) in worlds {
            match meta {
                Ok(meta) => {
                    s.spawn(button(format!("{folder}   (seed {})", meta.seed), Action::Play(folder)));
                }
                // Illisible : affiché, pas jouable (la save n'est jamais écrasée).
                Err(err) => {
                    s.spawn((Text::new(format!("{folder} : illisible ({err})")), TextColor(Color::srgb(0.7, 0.7, 0.7)), Node { max_width: Val::Px(700.0), ..default() }));
                }
            }
        }
        s.spawn(Node { height: Val::Px(12.0), ..default() });
        s.spawn(button("Nouveau monde", Action::NewWorld));
        s.spawn(button("Réglages", Action::Settings));
        s.spawn(button("Quitter", Action::Quit));
    });
}

fn field(marker: impl Component, focused: bool) -> impl Bundle {
    (
        Button,
        marker,
        TextField::default(),
        Text::new(if focused { "_" } else { "" }),
        Node { width: Val::Px(360.0), min_height: Val::Px(30.0), padding: UiRect::all(Val::Px(4.0)), ..default() },
        BackgroundColor(Color::srgb(0.15, 0.15, 0.18)),
    )
}

fn new_world_screen(commands: &mut Commands) {
    let root = screen(commands, "Nouveau monde");
    commands.entity(root).with_children(|s| {
        s.spawn(Text::new("Nom :"));
        s.spawn((field(NameField, true), Focus));
        s.spawn(Text::new("Seed (vide : au hasard) :"));
        s.spawn(field(SeedField, false));
        s.spawn(button("Créer", Action::Create));
        s.spawn(button("Retour", Action::Back));
    });
}

fn settings_line(s: &Settings) -> String {
    format!("Sensibilité de la souris : x{:.2}\nDistance de vue : {:.0} m", s.mouse_sensitivity, s.view_distance_m)
}

fn settings_screen(commands: &mut Commands, settings: &Settings) {
    let root = screen(commands, "Réglages");
    commands.entity(root).with_children(|s| {
        s.spawn((SettingsText, Text::new(settings_line(settings))));
        s.spawn(button("Sensibilité -", Action::Sensitivity(-settings::SENSITIVITY_STEP)));
        s.spawn(button("Sensibilité +", Action::Sensitivity(settings::SENSITIVITY_STEP)));
        s.spawn(button("Distance de vue -", Action::View(-settings::VIEW_STEP_M)));
        s.spawn(button("Distance de vue +", Action::View(settings::VIEW_STEP_M)));
        s.spawn(button("Retour", Action::Back));
    });
}

// Paramètres de système Bevy : c'est la forme normale (cf. `interact`).
#[allow(clippy::too_many_arguments)]
fn menu_buttons(
    mut commands: Commands,
    clicked: Query<(&Interaction, &Action), Changed<Interaction>>,
    screens: Query<Entity, With<Screen>>,
    name: Query<&TextField, With<NameField>>,
    seed: Query<&TextField, With<SeedField>>,
    mut settings: ResMut<Settings>,
    mut settings_text: Query<&mut Text, With<SettingsText>>,
    mut next: ResMut<NextState<AppState>>,
    mut message: ResMut<MenuMessage>,
    mut exit: MessageWriter<AppExit>,
) {
    let Some(action) = clicked.iter().find(|(i, _)| **i == Interaction::Pressed).map(|(_, a)| a.clone()) else { return };
    let show = |commands: &mut Commands, build: &dyn Fn(&mut Commands)| {
        screens.iter().for_each(|e| commands.entity(e).despawn());
        build(commands);
    };
    match action {
        Action::Play(folder) => {
            message.0.clear();
            // Seed ignorée : un monde existant garde la sienne.
            commands.insert_resource(WorldChoice { folder, seed: 0 });
            next.set(AppState::Playing);
        }
        Action::Create => {
            let taken: Vec<String> = list_worlds(&saves_dir()).into_iter().map(|(f, _)| f).collect();
            let folder = world_folder(name.single().map_or("", |f| f.0.as_str()), &taken);
            let seed = seed.single().ok().and_then(|f| seed_from_text(&f.0)).unwrap_or_else(random_seed);
            message.0.clear();
            commands.insert_resource(WorldChoice { folder, seed });
            next.set(AppState::Playing);
        }
        Action::NewWorld => show(&mut commands, &new_world_screen),
        Action::Settings => {
            let current = settings.clone();
            show(&mut commands, &move |c| settings_screen(c, &current));
        }
        Action::Back => {
            let text = message.0.clone();
            show(&mut commands, &move |c| main_screen(c, &text));
        }
        Action::Quit => {
            exit.write(AppExit::Success);
        }
        Action::Sensitivity(delta) | Action::View(delta) => {
            let mut changed = settings.clone();
            match action {
                Action::Sensitivity(_) => changed.mouse_sensitivity += delta,
                _ => changed.view_distance_m += delta,
            }
            *settings = changed.clamped();
            settings.save();
            if let Ok(mut text) = settings_text.single_mut() {
                text.0 = settings_line(&settings);
            }
        }
    }
}

/// Seed d'un monde neuf sans seed tapée : l'heure. Elle est sauvée avec le
/// monde, qui reste reproductible.
fn random_seed() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(42, |d| d.as_nanos() as u64)
}

/// Clic sur un champ : c'est lui qui reçoit la frappe.
fn focus_field(
    mut commands: Commands,
    clicked: Query<(Entity, &Interaction), Changed<Interaction>>,
    mut fields: Query<(Entity, &TextField, &mut Text, Has<Focus>)>,
) {
    let pressed = clicked.iter().find(|(e, i)| **i == Interaction::Pressed && fields.contains(*e));
    let Some((target, _)) = pressed else { return };
    for (entity, field, mut text, focused) in &mut fields {
        let focus = entity == target;
        if focus && !focused {
            commands.entity(entity).insert(Focus);
        } else if !focus && focused {
            commands.entity(entity).remove::<Focus>();
        }
        text.0 = if focus { format!("{}_", field.0) } else { field.0.clone() };
    }
}

/// Bouton de la fenêtre de pause.
#[derive(Component)]
enum PauseAction {
    Resume,
    Leave,
}

/// Échap sans fenêtre ouverte : la pause. (Avec une fenêtre ouverte, Échap
/// la ferme, `ui::close_on_escape`.)
fn open_pause(mut commands: Commands, keys: Res<ButtonInput<KeyCode>>, opened: Query<Entity, With<GameWindow>>) {
    if !keys.just_pressed(KeyCode::Escape) || !opened.is_empty() {
        return;
    }
    let window = ui::open(&mut commands, &opened, "Pause");
    commands.entity(window).with_children(|w| {
        w.spawn(button_pause("Reprendre", PauseAction::Resume));
        w.spawn(button_pause("Sauver et quitter vers le menu", PauseAction::Leave));
    });
}

fn button_pause(label: &str, action: PauseAction) -> impl Bundle {
    (
        Button,
        action,
        Node { padding: UiRect::all(Val::Px(8.0)), justify_content: JustifyContent::Center, ..default() },
        BackgroundColor(Color::srgb(0.2, 0.22, 0.28)),
        children![Text::new(label)],
    )
}

fn pause_buttons(
    mut commands: Commands,
    clicked: Query<(&Interaction, &PauseAction), Changed<Interaction>>,
    windows: Query<Entity, With<GameWindow>>,
    mut next: ResMut<NextState<AppState>>,
) {
    for (interaction, action) in &clicked {
        if *interaction != Interaction::Pressed {
            continue;
        }
        match action {
            PauseAction::Resume => windows.iter().for_each(|w| commands.entity(w).despawn()),
            PauseAction::Leave => next.set(AppState::Menu),
        }
    }
}

/// Quitter le monde, après son écriture (`save_on_leave`) : attend les
/// écritures de chunks, retire les entités du monde et les ressources qui
/// tiennent de la mémoire ou une tâche (chunks, meshes et générations en
/// cours, sons, génération IA).
fn leave_world(world: &mut World) {
    if let Some(mut writer) = world.remove_resource::<crate::save::ChunkWriter>() {
        writer.finish();
    }
    world.remove_resource::<GameWorld>();
    world.remove_resource::<crate::save::WorldSave>();
    world.remove_resource::<crate::Meshing>();
    world.remove_resource::<crate::streaming::Generating>();
    world.remove_resource::<crate::generate::Generation>();
    world.remove_resource::<crate::audio::Sounds>();
    world.remove_resource::<crate::ui::Icons>();
    let entities: Vec<Entity> = world.query_filtered::<Entity, With<InWorld>>().iter(world).collect();
    for entity in entities {
        // Un enfant part avec son parent : il peut déjà ne plus exister.
        if let Ok(e) = world.get_entity_mut(entity) {
            e.despawn();
        }
    }
}

