//! Sons (#37, design doc §3.1, §3.10) : lus par `bevy_audio`. Ce module ne
//! connaît aucun son par son nom : les noms viennent des entrées du
//! registre (`sounds`, effet `Sound`) et de `ambience.ron`.
//!
//! Un système qui veut un son écrit un [`PlaySound`] (par `Commands`) ;
//! [`play_sounds`] le joue, placé dans le monde : à gauche ou à droite, et
//! plus bas de loin (`bevy_audio` divise le volume par la distance au
//! carré, d'où [`SPATIAL_SCALE`]). Le son ne fait que sortir : jamais lu
//! par la simulation, son hasard (hauteur) n'a pas besoin de la graine.

use std::collections::HashMap;
use std::sync::Arc;

use bevy::audio::{AudioSinkPlayback, DefaultSpatialScale, SpatialScale, Volume};
use bevy::prelude::*;

use voxel_core::ambience::Ambience;
use voxel_core::registry::{ContentId, Registry, Sounds as EntrySounds};
use voxel_core::save::Save;
use voxel_core::soundgen;

use crate::entities::Mob;
use crate::player::{Player, EYE_HEIGHT_M};
use crate::sky::{HourShift, WorldSky};
use crate::survival::{PlayerVitals, SurvivalRules};
use crate::{assets_dir, GameWorld};

/// Mètres → unités du lecteur : à moins de 4 m, plein volume ; à 8 m, un
/// quart ; à 16 m, un seizième.
const SPATIAL_SCALE: f32 = 0.25;

/// Écart entre les deux oreilles, en mètres.
pub const EAR_GAP_M: f32 = 0.3;

/// Au-delà, aucun son n'est lancé (inaudible de toute façon).
const MAX_DISTANCE_M: f32 = 32.0;

/// Sons joués en même temps au plus : 50 mobs qui marchent saturent le son.
const MAX_PLAYING: usize = 32;

/// Le joueur fait un pas tous les tant de mètres marchés au sol.
const STEP_EVERY_M: f32 = 1.8;

/// Temps moyen entre deux cris (`idle`) d'un même mob, en secondes.
const IDLE_MEAN_S: f32 = 8.0;

/// Vitesse à laquelle une boucle d'ambiance monte ou s'efface, en volume
/// par seconde.
const FADE_PER_S: f32 = 0.5;

pub struct AudioPlugin;

impl Plugin for AudioPlugin {
    fn build(&self, app: &mut App) {
        app.add_message::<PlaySound>()
            .insert_resource(DefaultSpatialScale(SpatialScale::new(SPATIAL_SCALE)))
            // Le rechargement (touche R) retire `Sounds` sans être ordonné avec
            // ces systèmes : sans la condition, un R tombé entre `build_sounds`
            // et eux les faisait paniquer (ressource absente).
            .add_systems(
                Update,
                (
                    build_sounds,
                    (player_steps, mob_cries, play_sounds.run_if(resource_exists::<Sounds>), ambience.run_if(resource_exists::<Sounds>))
                        .after(build_sounds),
                )
                    // Pas de monde chargé (menu, #42) : rien à jouer.
                    .run_if(resource_exists::<GameWorld>),
            );
    }
}

/// Un son à jouer : son nom, et où (`None` : à l'oreille, ni gauche ni
/// droite : manger).
#[derive(Message, Clone, Debug)]
pub struct PlaySound {
    pub name: String,
    pub at: Option<Vec3>,
}

impl PlaySound {
    pub fn at(name: &str, at: Vec3) -> Self {
        Self { name: name.to_string(), at: Some(at) }
    }
}

/// Joue le son `which` de l'entrée `id` (son `break`, son `hurt`…) à `at`,
/// si elle en déclare un.
pub fn play_entry_sound(
    commands: &mut Commands,
    registry: &Registry,
    id: ContentId,
    which: fn(&EntrySounds) -> &Option<String>,
    at: Option<Vec3>,
) {
    if let Some(name) = registry.get(id).and_then(|e| which(&e.sounds).as_ref()) {
        commands.write_message(PlaySound { name: name.clone(), at });
    }
}

/// Le contenu de `ambience.ron`.
#[derive(Resource, Default)]
pub struct AmbienceRules(pub Ambience);

/// Comme les jauges : le fichier du jeu prime, la save en garde une copie.
/// Sans l'un ni l'autre : pas d'ambiance.
pub fn load_ambience(save: &Save, survival: &voxel_core::survival::Survival) -> Result<Ambience, String> {
    let path = assets_dir().join("content/ambience.ron");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => {
            save.write_copy("ambience.ron", &text)?;
            Some(text)
        }
        Err(_) => save.read_copy("ambience.ron")?,
    };
    let mut ambience = text.map_or(Ok(Ambience::default()), |t| Ambience::from_ron(&t, survival))?;
    // Ses OGG aussi : un fichier du jeu prime, sinon celui de la save (#76).
    ambience.load_sounds(&assets_dir().join("sounds"), &save.read_ambience_sounds()?);
    save.write_ambience_sounds(&ambience.files)?;
    Ok(ambience)
}

/// Les sons prêts à jouer, par nom, avec leurs variantes. Retirée au
/// rechargement du contenu (touche R) : [`build_sounds`] la refait.
#[derive(Resource, Default)]
pub struct Sounds(HashMap<String, Vec<Handle<AudioSource>>>);

/// Un son lancé par [`play_sounds`] (pour en compter le nombre).
#[derive(Component)]
#[require(crate::menu::InWorld)]
struct Playing;

/// La boucle d'ambiance n° `.0` de `ambience.ron`.
#[derive(Component)]
#[require(crate::menu::InWorld)]
struct AmbientLoop(usize);

/// Les octets de chaque son par nom, une ligne par variante : sons
/// calculés (en WAV), fichiers gardés par le registre, puis ceux de
/// l'ambiance.
fn sound_bytes(registry: &Registry, ambience: &Ambience) -> HashMap<String, Vec<Vec<u8>>> {
    let mut bytes: HashMap<String, Vec<Vec<u8>>> = HashMap::new();
    let generated = registry.iter().flat_map(|(_, e)| &e.generated_sounds).chain(&ambience.generated_sounds);
    for def in generated {
        // Bornes vérifiées au chargement : une erreur ici n'arrive pas.
        match soundgen::render(def) {
            Ok(samples) => bytes.entry(def.name.clone()).or_default().push(soundgen::wav(&samples)),
            Err(e) => warn!("son {} : {e}", def.name),
        }
    }
    for file in registry.sound_files() {
        bytes.entry(file.name.clone()).or_default().push(file.bytes.clone());
    }
    let registry_has = |name: &str| bytes.contains_key(name);
    let extra: Vec<_> = ambience.files.iter().filter(|f| !registry_has(&f.name)).collect();
    for f in extra {
        bytes.entry(f.name.clone()).or_default().push(f.bytes.clone());
    }
    for l in ambience.loops.iter().filter(|l| !bytes.contains_key(&l.sound)) {
        warn!("ambiance : son {} introuvable", l.sound);
    }
    bytes
}

/// Prépare les sons pour le lecteur.
fn build_sounds(
    mut commands: Commands,
    sounds: Option<Res<Sounds>>,
    game: Res<GameWorld>,
    ambience: Res<AmbienceRules>,
    mut assets: ResMut<Assets<AudioSource>>,
    loops: Query<Entity, With<AmbientLoop>>,
) {
    if sounds.is_some() {
        return;
    }
    let bytes = sound_bytes(&game.world.registry, &ambience.0);
    let mut add = |b: Vec<u8>| assets.add(AudioSource { bytes: Arc::from(b) });
    let map = bytes.into_iter().map(|(name, all)| (name, all.into_iter().map(&mut add).collect())).collect();
    // Les boucles tiennent les anciens sons : à refaire.
    loops.iter().for_each(|e| commands.entity(e).despawn());
    commands.insert_resource(Sounds(map));
}

/// Joue les [`PlaySound`] du tour, dans la limite de [`MAX_PLAYING`].
fn play_sounds(
    mut commands: Commands,
    mut requests: MessageReader<PlaySound>,
    sounds: Res<Sounds>,
    playing: Query<(), With<Playing>>,
    listener: Query<&GlobalTransform, With<SpatialListener>>,
    mut pitch: Local<u32>,
) {
    let ear = listener.single().map(GlobalTransform::translation).ok();
    let mut count = playing.iter().count();
    for request in requests.read() {
        if count >= MAX_PLAYING {
            break;
        }
        let Some(variants) = sounds.0.get(&request.name).filter(|v| !v.is_empty()) else { continue };
        if let (Some(at), Some(ear)) = (request.at, ear)
            && at.distance(ear) > MAX_DISTANCE_M
        {
            continue;
        }
        // Une hauteur un peu différente à chaque fois : le même pas répété
        // sonne moins mécanique. Xorshift : pas besoin d'une vraie graine.
        *pitch ^= *pitch << 13 | 1;
        *pitch ^= *pitch >> 17;
        *pitch ^= *pitch << 5;
        let speed = 0.92 + 0.16 * (*pitch % 1000) as f32 / 1000.0;
        let handle = &variants[(*pitch / 1000) as usize % variants.len()];
        let settings = PlaybackSettings::DESPAWN.with_speed(speed).with_spatial(request.at.is_some());
        commands.spawn((
            AudioPlayer(handle.clone()),
            settings,
            Playing,
            Transform::from_translation(request.at.unwrap_or_default()),
        ));
        count += 1;
    }
}

/// Un pas tous les [`STEP_EVERY_M`] marchés au sol : le son `step` du bloc
/// sous les pieds.
fn player_steps(mut commands: Commands, game: Res<GameWorld>, player: Query<&Player>, mut walked: Local<(Option<Vec3>, f32)>) {
    let Ok(player) = player.single() else { return };
    let feet = player.feet();
    let (last, distance) = &mut *walked;
    let moved = last.map_or(0.0, |l| (feet - l).with_y(0.0).length());
    *last = Some(feet);
    // Un saut de plus d'un mètre (téléport, mort) n'est pas un pas.
    if !player.body().grounded || moved > 1.0 {
        return;
    }
    *distance += moved;
    if *distance < STEP_EVERY_M {
        return;
    }
    *distance = 0.0;
    let world = &game.world;
    let below = world.voxel_at_m([feet.x, feet.y - 0.05, feet.z]);
    let step = world.voxel(below).and_then(|id| world.registry.get(id)?.sounds.step.clone());
    if let Some(name) = step {
        commands.write_message(PlaySound::at(&name, feet));
    }
}

/// De temps en temps, le cri (`idle`) de chaque mob.
fn mob_cries(mut commands: Commands, time: Res<Time>, game: Res<GameWorld>, mobs: Query<&Mob>, mut roll: Local<u32>) {
    let chance = time.delta_secs() / IDLE_MEAN_S;
    for mob in &mobs {
        *roll ^= *roll << 13 | 1;
        *roll ^= *roll >> 17;
        *roll ^= *roll << 5;
        if (*roll % 100_000) as f32 / 100_000.0 >= chance {
            continue;
        }
        let Some(entry) = game.world.registry.get(mob.content) else { continue };
        if let (Some(name), Some(data)) = (&entry.sounds.idle, entry.entity()) {
            let head = Vec3::from_array(mob.body.feet) + Vec3::Y * data.size[1];
            commands.write_message(PlaySound::at(name, head));
        }
    }
}

/// Chaque boucle d'ambiance monte vers son volume tant que ses conditions
/// tiennent pour le joueur, et s'efface sinon.
#[allow(clippy::too_many_arguments)]
fn ambience(
    mut commands: Commands,
    time: Res<Time>,
    sounds: Res<Sounds>,
    rules: Res<AmbienceRules>,
    survival: Res<SurvivalRules>,
    game: Res<GameWorld>,
    sky: Option<Res<WorldSky>>,
    shift: Res<HourShift>,
    player: Query<(&Player, &PlayerVitals)>,
    mut loops: Query<(&AmbientLoop, Option<&mut AudioSink>)>,
) {
    if loops.is_empty() {
        for (i, l) in rules.0.loops.iter().enumerate() {
            if let Some(handle) = sounds.0.get(&l.sound).and_then(|v| v.first()) {
                let settings = PlaybackSettings::LOOP.with_volume(Volume::Linear(0.0));
                commands.spawn((AudioPlayer(handle.clone()), settings, AmbientLoop(i)));
            }
        }
        return;
    }
    let Ok((player, vitals)) = player.single() else { return };
    let world = &game.world;
    let daylight = sky.map_or(1.0, |s| s.daylight(world.tick(), &shift));
    let step = FADE_PER_S * time.delta_secs();
    for (AmbientLoop(i), sink) in &mut loops {
        let (Some(mut sink), Some(l)) = (sink, rules.0.loops.get(*i)) else { continue };
        let on = vitals.0.hold(&l.when, &survival.0, world, player.body(), EYE_HEIGHT_M, daylight);
        let target = if on { l.volume } else { 0.0 };
        let now = sink.volume().to_linear();
        if now != target {
            let next = if now < target { (now + step).min(target) } else { (now - step).max(target) };
            sink.set_volume(Volume::Linear(next));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::audio::Decodable;

    #[test]
    fn every_shipped_sound_decodes_in_the_game_player() {
        // Le lecteur de Bevy décode chaque son livré (OGG des packs, WAV
        // des sons calculés) : sinon il panique au premier son joué, ce
        // qu'aucun test du cœur ne voit.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/sounds");
        let mut registry = Registry::from_ron(include_str!("../assets/content/core.ron")).unwrap();
        registry.load_sounds(&dir).unwrap();
        let survival = voxel_core::survival::Survival::from_ron(include_str!("../assets/content/survival.ron")).unwrap();
        let mut ambience = Ambience::from_ron(include_str!("../assets/content/ambience.ron"), &survival).unwrap();
        ambience.load_sounds(&dir, &[]);
        let bytes = sound_bytes(&registry, &ambience);
        for l in &ambience.loops {
            assert!(bytes.contains_key(&l.sound), "ambiance : {}", l.sound);
        }
        let mut count = 0;
        for (name, variants) in bytes {
            for b in variants {
                let source = AudioSource { bytes: Arc::from(b) };
                assert!(source.decoder().take(1000).count() == 1000, "{name}");
                count += 1;
            }
        }
        assert!(count > 40, "{count}");
    }

    #[test]
    fn a_computed_sound_decodes_to_its_samples() {
        let text = r#"(generated_sounds: [(name: "s", wave: Noise, from: 900.0, duration: 0.2)])"#;
        let ambience = Ambience::from_ron(text, &Default::default()).unwrap();
        let samples = soundgen::render(&ambience.generated_sounds[0]).unwrap();
        let source = AudioSource { bytes: Arc::from(soundgen::wav(&samples)) };
        assert_eq!(source.decoder().count(), samples.len());
    }
}
