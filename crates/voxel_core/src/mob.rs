//! Mobs (#32, design doc §3.6, « Comportement des mobs ») : ce qu'un mob
//! décide de faire, puis le même pas de physique que le joueur.
//!
//! **Une liste ordonnée de comportements**, déclarée par l'entrée, prise
//! dans un vocabulaire append-only : le moteur code chaque comportement une
//! fois, le contenu choisit et règle. Le premier applicable gagne ; celui
//! en cours garde la main tant qu'il reste valable (avec une marge sur sa
//! portée), sauf si un comportement placé avant lui devient applicable.
//! Sans cette marge, un joueur posté au bord de la portée ferait changer
//! le mob d'avis à chaque tick.
//!
//! **Déterminisme** (§2) : le hasard d'un mob dérive de la seed, du tick,
//! de son id et de l'usage ; les mobs passent dans l'ordre de leur id
//! ([`step_all`]). Rien ici ne lit l'horloge ni un ordre de table de
//! hachage.

use serde::{Deserialize, Serialize};

use crate::model::EntityData;
use crate::path::{self, Node, Search};
use crate::physics::{Body, STEP_HEIGHT_M};
use crate::raycast::raycast;
use crate::registry::ContentId;
use crate::survival::{Condition, Hit, Vitals, MAX_PER_RULE};
use crate::world::{VoxelWorld, TICKS_PER_SECOND};
use crate::worldgen::hash64;

/// Cases qu'une recherche de chemin explore au plus.
const PATH_NODES_PER_MOB: u32 = 512;
/// Cases explorées par tick, tous mobs confondus : une case coûte quelques
/// µs (mesuré : 512 cases ≈ 2,4 ms), une longue recherche s'étale donc sur
/// plusieurs ticks ; au-delà, les mobs attendent leur tour.
const PATH_NODES_PER_TICK: u32 = 64;
/// Marge sur la portée d'un comportement en cours.
const KEEP_RANGE: f32 = 1.25;
/// `Follow` s'arrête à cette distance du joueur.
const FOLLOW_STOP_M: f32 = 2.0;
/// Le chemin de `Follow` est refait quand le joueur s'est éloigné de sa
/// fin de plus que ça.
const FOLLOW_REPATH_M: f32 = 1.5;
/// En deçà, un joueur visible se rejoint tout droit, sans chemin : sa case
/// n'a pas toujours d'appui pour ce corps (bord d'une marche, d'un trou),
/// le chemin s'arrêterait une case avant lui.
const STRAIGHT_M: f32 = 2.0;
/// Ticks sans avancer avant d'abandonner un chemin (bloc posé dessus…).
const STUCK_TICKS: u32 = 48;
/// Rotation du corps, en radians par seconde.
const TURN_RAD_S: f32 = 5.0;
/// Vitesse à partir de laquelle les pattes se balancent pleinement.
const FULL_SWING_M_S: f32 = 1.0;
/// Les yeux d'un mob, en part de sa hauteur (nage, jauges).
const EYES: f32 = 0.85;

/// Un comportement de mob. Distances en mètres, durées en secondes,
/// vitesses en m/s. **Vocabulaire append-only** (§3.6) : jamais renommé ni
/// retiré.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub enum Behavior {
    /// Errer : marche vers un point tiré au hasard à moins de `range`, puis
    /// s'arrête jusqu'à `pause` secondes. Toujours applicable.
    Wander { speed: f32, range: f32, pause: f32 },
    /// Suivre le joueur qui tient l'entrée `holding`, à moins de `range`.
    /// `keep` : un mob apparu seul qui a suivi le joueur pendant `keep`
    /// secondes en tout ne disparaît plus (élevage, #60) ; absent : jamais.
    /// Une durée, pas un drapeau : croiser un mob blé en main ne le garde pas.
    Follow {
        holding: String,
        range: f32,
        speed: f32,
        #[serde(default)]
        keep: Option<f32>,
    },
    /// S'arrêter et regarder le joueur à moins de `range`, pendant `time`
    /// secondes ; pas avant `time` secondes de nouveau après.
    LookAt { range: f32, time: f32 },
    /// Attaquer le joueur à moins de `range` (#72) : le poursuivre comme
    /// `Follow` ; à moins de `reach` du bord de sa boîte, s'arrêter et
    /// frapper toutes les `every` secondes (`hit` : variations sur les
    /// jauges du joueur, recul en m/s). Il doit le voir pour commencer et
    /// pour frapper, pas pour continuer à le poursuivre. `when` : les
    /// conditions des règles de jauges, lues sur le mob (`Daylight` : la
    /// nuit seulement) ; vide : toujours.
    Attack {
        range: f32,
        speed: f32,
        reach: f32,
        every: f32,
        hit: Hit,
        #[serde(default)]
        when: Vec<Condition>,
    },
    /// Fuir (#83) : pendant `time` secondes après un coup qui a porté,
    /// marcher à `speed` vers une case à `range` mètres à l'opposé de
    /// celui qui a frappé, et recommencer une fois arrivé.
    Flee { speed: f32, time: f32, range: f32 },
}

impl Behavior {
    /// Ce qui cloche dans les réglages, s'il y a quelque chose.
    pub(crate) fn invalid(&self) -> Option<String> {
        let ok = |v: f32, max: f32| v > 0.0 && v <= max;
        let fine = match self {
            Behavior::Wander { speed, range, pause } => ok(*speed, 20.0) && ok(*range, 64.0) && ok(*pause, 600.0),
            Behavior::Follow { range, speed, keep, .. } => {
                ok(*range, 64.0) && ok(*speed, 20.0) && keep.is_none_or(|k| (0.0..=600.0).contains(&k))
            }
            Behavior::LookAt { range, time } => ok(*range, 64.0) && ok(*time, 600.0),
            Behavior::Attack { range, speed, reach, every, hit, when } => {
                ok(*range, 64.0)
                    && ok(*speed, 20.0)
                    && ok(*reach, 8.0)
                    && ok(*every, 600.0)
                    && hit.invalid().is_none()
                    && when.len() <= MAX_PER_RULE
            }
            Behavior::Flee { speed, time, range } => ok(*speed, 20.0) && ok(*time, 600.0) && ok(*range, 64.0),
        };
        (!fine).then(|| format!("comportement {self:?} : réglage nul, négatif ou trop grand"))
    }

    /// L'identifier cité, à valider au chargement du registre.
    pub fn references(&self) -> Option<&String> {
        match self {
            Behavior::Follow { holding, .. } => Some(holding),
            _ => None,
        }
    }
}

/// Un coup porté au joueur par un mob (`Attack`), à appliquer par le jeu :
/// les variations de `hit` sur ses jauges, le recul venu de `from`.
#[derive(Debug, Clone, PartialEq)]
pub struct Strike {
    pub hit: Hit,
    pub from: [f32; 3],
    /// L'entrée du mob qui frappe (son son `hit`, #37).
    pub by: ContentId,
}

/// Ce que le mob voit du joueur.
#[derive(Debug, Clone, Copy)]
pub struct Player {
    pub feet: [f32; 3],
    pub eyes: [f32; 3],
    pub holding: Option<ContentId>,
}

/// Le comportement en cours : son rang dans la liste, et jusqu'à quel tick
/// il attend (pause de `Wander`, fin de `LookAt`).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Doing {
    index: usize,
    until: u64,
}

/// Un mob : sauvé, son id, son entrée, ses pieds et son cap ; le reste
/// repart au chargement.
#[derive(Debug, Clone)]
pub struct Mob {
    pub id: u64,
    pub content: ContentId,
    pub body: Body,
    /// Radians autour de +Y ; 0 : regarde vers +Z.
    pub yaw: f32,
    /// Les pieds au tick d'avant, pour l'affichage interpolé.
    pub prev_feet: [f32; 3],
    /// Distance parcourue à l'horizontale (m) : le balancement des pattes.
    pub walked: f32,
    /// Ampleur du balancement, de 0 (arrêté) à 1, lissée.
    pub swing: f32,
    /// Ce que regarde la tête, s'il y a une cible.
    pub look_at: Option<[f32; 3]>,
    /// Apparu seul (#60) : il disparaît loin du joueur ; posé : jamais.
    pub spawned: bool,
    doing: Option<Doing>,
    /// Pas avant ce tick pour `LookAt`.
    look_rest_until: u64,
    path: Vec<Node>,
    /// La recherche du prochain chemin, en cours.
    search: Option<Search>,
    stuck: u32,
    /// Ticks passés à suivre le joueur (`Follow::keep`) ; pas sauvé.
    followed: u64,
    /// Ses jauges (#68), remises au départ de son entrée au premier tick.
    pub vitals: Vitals,
    /// Pas de coup (`Attack`) avant ce tick ; pas sauvé.
    strike_at: u64,
    /// Le tick du dernier coup reçu qui a porté, et d'où il venait
    /// (`Flee`) ; pas sauvé.
    hurt: Option<(u64, [f32; 3])>,
    /// Sa jauge de mort est à 0 : à retirer, avec ses `drops`.
    pub dead: bool,
}

impl Mob {
    pub fn new(id: u64, content: ContentId, feet: [f32; 3], yaw: f32) -> Self {
        Self {
            id,
            content,
            body: Body::at(feet),
            yaw,
            prev_feet: feet,
            walked: 0.0,
            swing: 0.0,
            look_at: None,
            spawned: false,
            doing: None,
            look_rest_until: 0,
            path: Vec::new(),
            search: None,
            stuck: 0,
            followed: 0,
            vitals: Vitals::default(),
            strike_at: 0,
            hurt: None,
            dead: false,
        }
    }

    /// Reçoit au tick `tick` un coup venu de `from` (les pieds du joueur) :
    /// les variations de `hit` sur ses jauges, et un recul à l'opposé. Rend
    /// faux si le coup est ignoré (`immune` de ses jauges, #83).
    pub fn hit(&mut self, data: &EntityData, hit: &Hit, from: [f32; 3], tick: u64) -> bool {
        self.vitals.fit(&data.vitals);
        if !self.vitals.struck(&data.vitals, &hit.change, tick) {
            return false;
        }
        self.body.knock(from, hit.push);
        self.hurt = Some((tick, from));
        true
    }

    /// Ses yeux voient ceux du joueur : aucun bloc solide entre eux.
    fn sees(&self, world: &VoxelWorld, data: &EntityData, p: &Player) -> bool {
        let f = self.body.feet;
        let eyes = [f[0], f[1] + data.size[1] * EYES, f[2]];
        let dir = [0, 1, 2].map(|i| p.eyes[i] - eyes[i]);
        let far = dist(eyes, p.eyes);
        raycast(world, eyes, dir, far).is_none_or(|hit| hit.distance_m >= far)
    }

    /// Le joueur est à moins de `reach` du bord de sa boîte (à l'horizontale
    /// depuis son centre ; en hauteur, entre ses pieds et sa tête).
    fn reaches(&self, data: &EntityData, p: &Player, reach: f32) -> bool {
        let f = self.body.feet;
        let flat = (p.feet[0] - f[0]).hypot(p.feet[2] - f[2]);
        flat <= data.size[0] / 2.0 + reach && p.feet[1] <= f[1] + data.size[1] + reach && p.eyes[1] >= f[1] - reach
    }

    /// Vers le joueur, par un chemin refait quand il s'est éloigné de la
    /// fin du chemin (`Follow`, `Attack`).
    fn chase(&mut self, world: &VoxelWorld, data: &EntityData, p: &Player) {
        let f = self.body.feet;
        if (p.feet[0] - f[0]).hypot(p.feet[2] - f[2]) < STRAIGHT_M && self.sees(world, data, p) {
            self.path = vec![Node { cell: world.voxel_at_m(p.feet), feet_y: p.feet[1] }];
            self.search = None;
            return;
        }
        let end = self.path.last().map(|n| world_center(world, n.cell));
        if self.search.is_none() && end.is_none_or(|e| dist(e, p.feet) > FOLLOW_REPATH_M) {
            self.search = Some(self.search_to(world, data, world.voxel_at_m(p.feet)));
        }
    }

    /// Un tirage dans [0, 1), propre à ce mob, ce tick et cet usage.
    fn roll(&self, seed: u64, tick: u64, purpose: u64) -> f32 {
        let h = [tick, self.id, purpose].iter().fold(seed, |h, &v| hash64(h ^ v));
        (h >> 40) as f32 / (1u64 << 24) as f32
    }

    /// Le comportement `b` peut-il démarrer (`keep` : continuer, avec la
    /// marge de portée) ?
    #[allow(clippy::too_many_arguments)]
    fn applies(&self, b: &Behavior, data: &EntityData, player: Option<&Player>, world: &VoxelWorld, daylight: f32, tick: u64, keep: bool) -> bool {
        let near = |range: f32| {
            let reach = if keep { range * KEEP_RANGE } else { range };
            player.is_some_and(|p| dist(p.feet, self.body.feet) <= reach)
        };
        match b {
            Behavior::Wander { .. } => true,
            Behavior::Follow { holding, range, .. } => {
                near(*range) && player.and_then(|p| p.holding) == world.registry.lookup(holding)
            }
            Behavior::LookAt { range, .. } => {
                near(*range) && (if keep { tick < self.doing.map_or(0, |d| d.until) } else { tick >= self.look_rest_until })
            }
            Behavior::Attack { range, when, .. } => {
                near(*range)
                    && self.vitals.hold(when, &data.vitals, world, &self.body, data.size[1] * EYES, daylight)
                    && (keep || player.is_some_and(|p| self.sees(world, data, p)))
            }
            Behavior::Flee { time, .. } => self.hurt.is_some_and(|(at, _)| tick < at + ticks(*time)),
        }
    }

    /// Choisit le comportement du tick et ce qu'il veut : vitesse de marche
    /// et case visée ; et le coup qu'il porte au joueur, s'il frappe.
    #[allow(clippy::too_many_arguments)]
    fn think<'d>(&mut self, data: &'d EntityData, player: Option<&Player>, world: &VoxelWorld, seed: u64, daylight: f32, tick: u64) -> (f32, Option<&'d Hit>) {
        let current = self.doing.map(|d| d.index);
        let keeps = current.is_some_and(|i| self.applies(&data.behaviors[i], data, player, world, daylight, tick, true));
        // Un regard fini se repose avant de pouvoir reprendre.
        if let (false, Some(Behavior::LookAt { time, .. })) = (keeps, current.map(|i| &data.behaviors[i])) {
            self.look_rest_until = tick + ticks(*time);
        }
        let first = data.behaviors.iter().position(|b| self.applies(b, data, player, world, daylight, tick, false));
        let chosen = match (first, current) {
            (Some(f), Some(c)) if keeps && c <= f => Some(c),
            _ => first,
        };
        if chosen != current || !keeps {
            self.doing = chosen.map(|index| Doing { index, until: 0 });
            self.path.clear();
            self.search = None;
            if let Some(Behavior::LookAt { time, .. }) = chosen.map(|i| &data.behaviors[i]) {
                self.doing = chosen.map(|index| Doing { index, until: tick + ticks(*time) });
            }
        }
        let Some(doing) = self.doing else { return (0.0, None) };
        self.look_at = None;
        match &data.behaviors[doing.index] {
            Behavior::Wander { speed, range, pause } => {
                if self.path.is_empty() && self.search.is_none() && tick >= doing.until {
                    if doing.until == 0 {
                        // Arrivé (ou rien trouvé) : une pause d'abord.
                        let until = tick + 1 + ticks(pause * self.roll(seed, tick, 1));
                        self.doing = Some(Doing { until, ..doing });
                    } else {
                        self.search = self.wander_target(world, data, *range, seed, tick).map(|to| self.search_to(world, data, to));
                        self.doing = Some(Doing { until: 0, ..doing });
                    }
                }
                (*speed, None)
            }
            Behavior::Follow { speed, keep, .. } => {
                let p = player.expect("Follow ne s'applique qu'avec un joueur");
                self.followed += 1;
                if keep.is_some_and(|k| self.followed >= ticks(k)) {
                    self.spawned = false;
                }
                self.look_at = Some(p.eyes);
                if dist(p.feet, self.body.feet) <= FOLLOW_STOP_M {
                    self.path.clear();
                    self.search = None;
                    return (0.0, None);
                }
                self.chase(world, data, p);
                (*speed, None)
            }
            Behavior::LookAt { .. } => {
                self.look_at = player.map(|p| p.eyes);
                (0.0, None)
            }
            Behavior::Attack { speed, reach, every, hit, .. } => {
                let p = player.expect("Attack ne s'applique qu'avec un joueur");
                self.look_at = Some(p.eyes);
                if !self.reaches(data, p, *reach) {
                    self.chase(world, data, p);
                    return (*speed, None);
                }
                self.path.clear();
                self.search = None;
                if tick < self.strike_at || !self.sees(world, data, p) {
                    return (0.0, None);
                }
                self.strike_at = tick + ticks(*every);
                (0.0, Some(hit))
            }
            Behavior::Flee { speed, range, .. } => {
                if self.path.is_empty() && self.search.is_none()
                    && let Some((_, from)) = self.hurt
                {
                    let f = self.body.feet;
                    let away = (f[0] - from[0]).atan2(f[2] - from[2]);
                    self.search = self.spot(world, data, away, *range).map(|to| self.search_to(world, data, to));
                }
                (*speed, None)
            }
        }
    }

    fn search_to(&self, world: &VoxelWorld, data: &EntityData, to: [i64; 3]) -> Search {
        let from = Node { cell: world.voxel_at_m(self.body.feet), feet_y: self.body.feet[1] };
        Search::new(from, to, data.size, PATH_NODES_PER_MOB)
    }

    /// Une case où le corps tient, à moins de `range` à l'horizontale.
    fn wander_target(&self, world: &VoxelWorld, data: &EntityData, range: f32, seed: u64, tick: u64) -> Option<[i64; 3]> {
        let angle = self.roll(seed, tick, 2) * std::f32::consts::TAU;
        let far = range * (0.5 + 0.5 * self.roll(seed, tick, 3));
        self.spot(world, data, angle, far)
    }

    /// Une case où le corps tient, à `far` mètres dans la direction `angle`
    /// (radians autour de +Y, 0 : vers +Z).
    fn spot(&self, world: &VoxelWorld, data: &EntityData, angle: f32, far: f32) -> Option<[i64; 3]> {
        let f = self.body.feet;
        let spot = world.voxel_at_m([f[0] + angle.sin() * far, f[1], f[2] + angle.cos() * far]);
        // La case la plus proche en hauteur, à quelques mètres près.
        let reach = (3.0 * world.voxels_per_meter()).ceil() as i64;
        (0..=reach)
            .flat_map(|d| [d, -d])
            .map(|dy| [spot[0], spot[1] + dy, spot[2]])
            .find(|&c| path::stand(world, c, data.size).is_some())
    }

    /// Marche le long du chemin, à `speed`, et tourne le corps.
    fn walk(&mut self, world: &VoxelWorld, data: &EntityData, speed: f32, dt: f32) {
        let vpm = world.voxels_per_meter();
        let feet = self.body.feet;
        // Les cases déjà atteintes sortent du chemin.
        while let Some(next) = self.path.first() {
            let c = world_center(world, next.cell);
            let close = (c[0] - feet[0]).hypot(c[2] - feet[2]) < 0.35 / vpm.max(1.0);
            if close && (feet[1] - next.feet_y).abs() < 0.5 {
                self.path.remove(0);
            } else {
                break;
            }
        }
        let mut wish = [0.0, 0.0];
        let mut jump = false;
        if let Some(next) = self.path.first() {
            let c = world_center(world, next.cell);
            let (dx, dz) = (c[0] - feet[0], c[2] - feet[2]);
            let len = dx.hypot(dz).max(1e-6);
            wish = [dx / len * speed, dz / len * speed];
            // Saute seulement si la marche ne suffit pas (bloqué au tick d'avant) :
            // un escalier se monte marche par marche, même si la case est à 1 m.
            jump = self.body.grounded && self.stuck > 0 && next.feet_y - feet[1] > STEP_HEIGHT_M;
            self.turn_to(dx.atan2(dz), dt);
        } else if let Some(target) = self.look_at {
            let (dx, dz) = (target[0] - feet[0], target[2] - feet[2]);
            if dx.hypot(dz) > 0.1 {
                self.turn_to(dx.atan2(dz), dt);
            }
        }
        // Dans un liquide, le mob nage vers la surface s'il a la tête dedans
        // (il ne se noie pas) ou un chemin à suivre (vers la berge). Pas
        // sinon : tombé dans la lave, il rebondirait sur elle sans brûler.
        let eyes = data.size[1] * EYES;
        let liquid_at = |h: f32| world.voxel(world.voxel_at_m([feet[0], feet[1] + h, feet[2]])).and_then(|id| world.liquid(id));
        let swim = liquid_at(0.1).is_some() && (liquid_at(eyes).is_some() || !self.path.is_empty());
        self.body.step(world, data.size, eyes, wish, jump || swim, dt);

        let moved = (self.body.feet[0] - feet[0]).hypot(self.body.feet[2] - feet[2]);
        self.walked += moved;
        let target = (moved / dt / FULL_SWING_M_S).min(1.0);
        self.swing += (target - self.swing) * 0.2;
        // Bloqué (un bloc posé sur le chemin, un autre mob…) : on abandonne.
        if !self.path.is_empty() && moved < speed * dt * 0.25 {
            self.stuck += 1;
            if self.stuck > STUCK_TICKS {
                self.path.clear();
                self.stuck = 0;
            }
        } else {
            self.stuck = 0;
        }
    }

    fn turn_to(&mut self, yaw: f32, dt: f32) {
        let diff = (yaw - self.yaw + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU) - std::f32::consts::PI;
        self.yaw += diff.clamp(-TURN_RAD_S * dt, TURN_RAD_S * dt);
    }
}

/// Au-delà de cette distance du joueur (à l'horizontale), un mob est gelé :
/// celle où l'affichage des chunks se décharge (`streaming.rs`), donc
/// aucun mob figé en vue. Les données d'un chunk restent en mémoire : sans
/// elle, les mobs marcheraient partout où le joueur est passé (#60).
pub const SIMULATION_M: f32 = 128.0;

/// Un tick pour tous les mobs, `mobs` triés par id. `turn` : l'id après
/// lequel la recherche de chemin reprend au tick suivant (tour à tour, pour
/// qu'aucun mob n'attende toujours) ; à garder d'un tick à l'autre.
/// `daylight` : la force du jour, lue par les règles de jauges. Rend les
/// coups portés au joueur ce tick (`Attack`), dans l'ordre des mobs.
pub fn step_all(world: &VoxelWorld, mobs: &mut [&mut Mob], player: Option<&Player>, seed: u64, daylight: f32, dt: f32, turn: &mut u64) -> Vec<Strike> {
    let tick = world.tick();
    let mut speeds = vec![0.0; mobs.len()];
    let mut strikes = Vec::new();
    for (mob, speed) in mobs.iter_mut().zip(&mut speeds) {
        mob.prev_feet = mob.body.feet;
        if !active(world, mob.body.feet, player) {
            continue;
        }
        let Some(data) = world.registry.get(mob.content).and_then(|e| e.entity()) else { continue };
        mob.vitals.fit(&data.vitals);
        let (wish, hit) = mob.think(data, player, world, seed, daylight, tick);
        *speed = wish;
        if let Some(hit) = hit {
            strikes.push(Strike { hit: hit.clone(), from: mob.body.feet, by: mob.content });
        }
    }
    // Les recherches de chemin avancent tour à tour à partir de `turn`,
    // dans la limite du budget du tick.
    let start = mobs.iter().position(|m| m.id > *turn).unwrap_or(0);
    let mut budget = PATH_NODES_PER_TICK;
    for i in (start..mobs.len()).chain(0..start) {
        if budget == 0 {
            break;
        }
        let mob = &mut mobs[i];
        let Some(search) = &mut mob.search else { continue };
        let (used, found) = search.run(world, budget);
        budget -= used;
        *turn = mob.id;
        if let Some(found) = found {
            mob.path = found;
            mob.search = None;
            mob.stuck = 0;
        }
    }
    for (mob, speed) in mobs.iter_mut().zip(speeds) {
        if !active(world, mob.body.feet, player) {
            continue;
        }
        let Some(data) = world.registry.get(mob.content).and_then(|e| e.entity()) else { continue };
        mob.walk(world, data, speed, dt);
        mob.vitals.fit(&data.vitals);
        let size = data.size;
        mob.dead = mob.vitals.step(&data.vitals, world, &mob.body, size, size[1] * EYES, daylight, dt);
    }
    strikes
}

/// On ne simule pas dans un chunk absent, comme le joueur : il tomberait
/// à travers un monde pas encore chargé ; ni loin du joueur ([`SIMULATION_M`]).
fn active(world: &VoxelWorld, feet: [f32; 3], player: Option<&Player>) -> bool {
    let near = player.is_none_or(|p| (p.feet[0] - feet[0]).hypot(p.feet[2] - feet[2]) <= SIMULATION_M);
    near && world.chunk(world.split(world.voxel_at_m(feet)).0).is_some()
}

fn ticks(seconds: f32) -> u64 {
    (seconds * TICKS_PER_SECOND as f32).round() as u64
}

fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    (0..3).map(|i| (a[i] - b[i]).powi(2)).sum::<f32>().sqrt()
}

/// Le centre au sol d'une case, en mètres.
fn world_center(world: &VoxelWorld, cell: [i64; 3]) -> [f32; 3] {
    let vpm = world.voxels_per_meter();
    [(cell[0] as f32 + 0.5) / vpm, cell[1] as f32 / vpm, (cell[2] as f32 + 0.5) / vpm]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::{Chunk, ChunkPos};
    use crate::registry::Registry;

    const DT: f32 = 1.0 / TICKS_PER_SECOND as f32;

    /// Monde 32³ à 1 vox/m, sol jusqu'à y = 4, et un cochon aux
    /// comportements `behaviors`.
    fn world(behaviors: &str) -> VoxelWorld {
        world_with(behaviors, "")
    }

    /// Idem, `more` ajouté à l'entrée du cochon (`vitals`, `drops`).
    fn world_with(behaviors: &str, more: &str) -> VoxelWorld {
        let reg = Registry::from_ron(&format!(
            r#"[
                (identifier: "t:air", kind: Block((solid: false, color: (0.0, 0.0, 0.0)))),
                (identifier: "t:stone", kind: Block((solid: true, color: (0.5, 0.5, 0.5)))),
                (identifier: "t:wheat", kind: Item),
                (identifier: "t:slab", kind: Block((solid: true, color: (0.5, 0.5, 0.5),
                    shape: Some([((0, 0, 0), (16, 8, 16))])))),
                (identifier: "t:stairs", kind: Block((solid: true, color: (0.5, 0.5, 0.5),
                    shape: Some([((0, 0, 0), (16, 8, 16)), ((0, 8, 8), (16, 16, 16))])))),
                (identifier: "t:pig", kind: EntityType((size: (0.9, 0.9),
                    model: [(name: "body", boxes: [((-5, 0, -8), (5, 14, 8), "t")])],
                    behaviors: [{behaviors}]{more}))),
                (identifier: "t:lava", kind: Block((solid: false, color: (1.0, 0.4, 0.0),
                    liquid: Some((spread: 3.0, delay: 1.0)), touching: [("health", -4.0)]))),
                (identifier: "t:water", kind: Block((solid: false, color: (0.0, 0.0, 1.0),
                    liquid: Some((spread: 7.0, delay: 0.25))))),
            ]"#
        ))
        .unwrap();
        let (air, stone) = (reg.lookup("t:air").unwrap(), reg.lookup("t:stone").unwrap());
        let mut w = VoxelWorld::new(reg, 32, 1.0);
        let mut chunk = Chunk::filled(32, air);
        for (x, z) in (0..32).flat_map(|x| (0..32).map(move |z| (x, z))) {
            for y in 0..4 {
                chunk.set(x, y, z, stone);
            }
        }
        w.insert_chunk(ChunkPos { x: 0, y: 0, z: 0 }, chunk);
        w
    }

    /// `seconds` de simulation des `count` premiers cochons de [`pigs`].
    fn run(w: &mut VoxelWorld, count: usize, player: Option<Player>, seed: u64, seconds: f32) -> Vec<Mob> {
        let mobs = pigs(w)[..count].to_vec();
        resume(w, mobs, player, seed, seconds)
    }

    /// `seconds` de simulation de plus ; rend les mobs.
    fn resume(w: &mut VoxelWorld, mut mobs: Vec<Mob>, player: Option<Player>, seed: u64, seconds: f32) -> Vec<Mob> {
        let mut turn = 0;
        for _ in 0..ticks(seconds) {
            step_all(w, &mut mobs.iter_mut().collect::<Vec<_>>(), player.as_ref(), seed, 1.0, DT, &mut turn);
            w.advance();
        }
        mobs
    }

    fn pigs(w: &VoxelWorld) -> Vec<Mob> {
        let pig = w.registry.lookup("t:pig").unwrap();
        vec![Mob::new(1, pig, [10.5, 6.0, 10.5], 0.0), Mob::new(2, pig, [20.5, 4.0, 20.5], 0.0)]
    }

    #[test]
    fn a_wandering_pig_falls_then_walks_and_the_run_repeats() {
        let wander = "Wander(speed: 1.0, range: 6.0, pause: 2.0)";
        let mut w = world(wander);
        let after = run(&mut w, 2, None, 7, 30.0);
        for (mob, start) in after.iter().zip(pigs(&w)) {
            assert!((mob.body.feet[1] - 4.0).abs() < 0.01, "au sol : {:?}", mob.body.feet);
            assert!(dist(mob.body.feet, start.body.feet) > 1.0 || mob.walked > 3.0, "a erré : {}", mob.walked);
        }
        // Même seed, même monde, mêmes entrées : mêmes positions ; autre seed, autres.
        let state = |mobs: Vec<Mob>| mobs.iter().map(|m| (m.id, m.body, m.yaw, m.walked)).collect::<Vec<_>>();
        let mut again = world(wander);
        assert_eq!(state(after.clone()), state(run(&mut again, 2, None, 7, 30.0)));
        let mut other = world(wander);
        assert_ne!(state(after), state(run(&mut other, 2, None, 8, 30.0)));
    }

    #[test]
    fn a_pig_follows_only_the_player_holding_its_item() {
        let follow = r#"Follow(holding: "t:wheat", range: 16.0, speed: 2.0)"#;
        let mut w = world(follow);
        let wheat = w.registry.lookup("t:wheat");
        let player = |holding| Player { feet: [25.5, 4.0, 10.5], eyes: [25.5, 5.6, 10.5], holding };
        let pig = &run(&mut w, 1, Some(player(wheat)), 1, 15.0)[0];
        assert!(dist(pig.body.feet, [25.5, 4.0, 10.5]) < FOLLOW_STOP_M + 0.5, "{:?}", pig.body.feet);
        assert!(pig.look_at.is_some());
        let mut w = world(follow);
        let pig = &run(&mut w, 1, Some(player(None)), 1, 15.0)[0];
        assert!((pig.body.feet[0] - 10.5).abs() < 0.01, "main vide : il ne bouge pas");
    }

    #[test]
    fn a_pig_stares_for_a_while_then_rests_before_staring_again() {
        let mut w = world("LookAt(range: 8.0, time: 2.0), Wander(speed: 1.0, range: 6.0, pause: 1.0)");
        let player = Player { feet: [13.5, 4.0, 10.5], eyes: [13.5, 5.6, 10.5], holding: None };
        let mut mobs = run(&mut w, 1, Some(player), 1, 1.5);
        assert_eq!(mobs[0].look_at, Some(player.eyes), "regarde");
        assert!(mobs[0].walked < 0.01, "sans marcher");
        mobs = resume(&mut w, mobs, Some(player), 1, 1.0);
        assert_eq!(mobs[0].look_at, None, "au bout de 2 s, repos");
        mobs = resume(&mut w, mobs, Some(player), 1, 2.0);
        assert_eq!(mobs[0].look_at, Some(player.eyes), "puis regarde de nouveau");
    }

    #[test]
    fn a_pig_walks_up_a_slab_or_a_stair_and_jumps_a_full_block() {
        for (step, jumps) in [("t:slab", false), ("t:stairs", false), ("t:stone", true)] {
            let mut w = world(r#"Follow(holding: "t:wheat", range: 16.0, speed: 2.0)"#);
            let (step_id, stone) = (w.registry.lookup(step).unwrap(), w.registry.lookup("t:stone").unwrap());
            // Une marche en z = 13 sur toute la largeur, puis un plateau d'1 m.
            for x in 0..32 {
                w.set_voxel([x, 4, 13], step_id);
                for z in 14..32 {
                    w.set_voxel([x, 4, z], stone);
                }
            }
            let wheat = w.registry.lookup("t:wheat");
            let player = Player { feet: [10.5, 5.0, 20.5], eyes: [10.5, 6.6, 20.5], holding: wheat };
            let mut mobs = run(&mut w, 1, Some(player), 1, 0.0);
            let mut rise = 0.0f32;
            for _ in 0..ticks(10.0) {
                mobs = resume(&mut w, mobs, Some(player), 1, DT);
                rise = rise.max(mobs[0].body.velocity[1]);
            }
            assert!((mobs[0].body.feet[1] - 5.0).abs() < 0.01, "{step} : monté sur le plateau, {:?}", mobs[0].body.feet);
            assert_eq!(rise > 0.1, jumps, "{step} : vitesse verticale {rise}");
        }
    }

    #[test]
    fn a_pig_far_from_the_player_is_frozen() {
        let mut w = world("Wander(speed: 1.0, range: 6.0, pause: 1.0)");
        let far = Player { feet: [10.5 + SIMULATION_M + 1.0, 4.0, 10.5], eyes: [0.0; 3], holding: None };
        let pig = &run(&mut w, 1, Some(far), 1, 5.0)[0];
        assert_eq!(pig.body.feet, [10.5, 6.0, 10.5], "ni chute ni marche");
    }

    #[test]
    fn a_spawned_pig_is_kept_only_after_following_for_keep_seconds() {
        // (réglage, secondes de suivi, encore « apparu seul » ?)
        for (keep, seconds, spawned) in [("None", 5.0, true), ("Some(3.0)", 1.0, true), ("Some(3.0)", 5.0, false)] {
            let mut w = world(&format!(r#"Follow(holding: "t:wheat", range: 16.0, speed: 2.0, keep: {keep})"#));
            let wheat = w.registry.lookup("t:wheat");
            let player = Player { feet: [20.5, 4.0, 10.5], eyes: [20.5, 5.6, 10.5], holding: wheat };
            let mut mobs = pigs(&w)[..1].to_vec();
            mobs[0].spawned = true;
            let pig = &resume(&mut w, mobs, Some(player), 1, seconds)[0];
            assert_eq!(pig.spawned, spawned, "keep: {keep}, {seconds} s");
        }
    }

    const VITALS: &str = r#", vitals: (gauges: [(name: "health", max: 10.0)], death: Some((gauge: "health"))),
        drops: ["t:wheat"]"#;

    #[test]
    fn a_pig_in_lava_dies_and_one_without_gauges_does_not() {
        // Un puits de lave de 4 m dans le sol ; il tombe de 2 m avant d'y entrer. 1 de
        // vie : un quart de seconde dedans.
        let mut w = world_with("", &VITALS.replace("10.0", "1.0"));
        let lava = w.registry.lookup("t:lava").unwrap();
        for y in 1..=4 {
            w.set_voxel([10, y, 10], lava);
        }
        let pig = &run(&mut w, 1, None, 1, 0.3)[0];
        assert!(!pig.dead, "pas encore dans la lave : {:?}", pig.body.feet);
        let pig = &resume(&mut w, vec![pig.clone()], None, 1, 3.0)[0];
        assert!(pig.dead, "vie {:?}, pieds {:?}", pig.vitals.values, pig.body.feet);
        let id = w.registry.lookup("t:pig").unwrap();
        assert_eq!(w.registry.drops(id), vec![w.registry.lookup("t:wheat").unwrap()]);

        let mut w = world("");
        for y in 1..=4 {
            w.set_voxel([10, y, 10], lava);
        }
        let pig = &run(&mut w, 1, None, 1, 5.0)[0];
        assert!(!pig.dead && pig.vitals.values.is_empty(), "sans vitals : il ne meurt pas");
    }

    #[test]
    fn a_hit_takes_gauges_and_pushes_the_pig_away() {
        let mut w = world_with("", VITALS);
        let pig = w.registry.lookup("t:pig").unwrap();
        let data = w.registry.get(pig).and_then(|e| e.entity()).unwrap().clone();
        let mut mob = resume(&mut w, vec![Mob::new(1, pig, [10.5, 4.0, 10.5], 0.0)], None, 1, 0.1).remove(0);
        let hit = Hit { change: vec![("health".into(), -4.0)], push: 6.0 };
        let player = [8.5, 4.0, 10.5];
        mob.hit(&data, &hit, player, w.tick());
        mob.hit(&data, &hit, player, w.tick());
        assert_eq!(mob.vitals.values, vec![2.0]);
        let mob = resume(&mut w, vec![mob], None, 1, 1.0).remove(0);
        assert!(mob.body.feet[0] > 11.0, "repoussé à l'opposé du joueur : {:?}", mob.body.feet);
        assert!((mob.body.feet[2] - 10.5).abs() < 0.01);
        assert!(!mob.dead);
        let mut mob = mob;
        mob.hit(&data, &hit, player, w.tick());
        assert!(resume(&mut w, vec![mob], None, 1, DT)[0].dead, "à 0 : mort au tick suivant");
    }

    #[test]
    fn hits_within_immune_seconds_of_the_last_one_are_ignored() {
        let mut w = world_with("", &VITALS.replace("death:", "immune: 0.5, death:"));
        let pig = w.registry.lookup("t:pig").unwrap();
        let data = w.registry.get(pig).and_then(|e| e.entity()).unwrap().clone();
        let mut mob = resume(&mut w, vec![Mob::new(1, pig, [10.5, 4.0, 10.5], 0.0)], None, 1, 0.1).remove(0);
        let hit = Hit { change: vec![("health".into(), -1.0)], push: 0.0 };
        let player = [8.5, 4.0, 10.5];
        assert!(mob.hit(&data, &hit, player, w.tick()));
        assert!(!mob.hit(&data, &hit, player, w.tick()), "même tick : ignoré");
        let mut mob = resume(&mut w, vec![mob], None, 1, 0.4).remove(0);
        assert!(!mob.hit(&data, &hit, player, w.tick()), "0,4 s après : ignoré");
        let mut mob = resume(&mut w, vec![mob], None, 1, 0.1).remove(0);
        assert!(mob.hit(&data, &hit, player, w.tick()), "0,5 s après : porte");
        assert_eq!(mob.vitals.values, vec![8.0]);
    }

    #[test]
    fn a_pig_burns_under_the_open_sky_by_day_but_not_under_a_roof() {
        let sun = VITALS.replace(
            "death:",
            "rules: [(when: [Daylight((0.5, 1.0)), SkyLight((0.9, 1.0))], change: [(\"health\", -5.0)])], death:",
        );
        let mut w = world_with("", &sun);
        assert!(run(&mut w, 1, None, 1, 3.0)[0].dead, "sous le ciel, de jour : mort en 2 s");
        let mut w = world_with("", &sun);
        let stone = w.registry.lookup("t:stone").unwrap();
        for (x, z) in (5..16).flat_map(|x| (5..16).map(move |z| (x, z))) {
            w.set_voxel([x, 8, z], stone);
        }
        assert!(!run(&mut w, 1, None, 1, 3.0)[0].dead, "sous un toit : rien");
    }

    #[test]
    fn a_hit_pig_flees_away_from_the_player_for_time_seconds() {
        let mut w = world_with("Flee(speed: 2.0, time: 3.0, range: 6.0)", VITALS);
        let pig = w.registry.lookup("t:pig").unwrap();
        let data = w.registry.get(pig).and_then(|e| e.entity()).unwrap().clone();
        let mut mob = resume(&mut w, vec![Mob::new(1, pig, [10.5, 4.0, 10.5], 0.0)], None, 1, 0.5).remove(0);
        let calm = resume(&mut w, vec![mob.clone()], None, 1, 2.0).remove(0);
        assert!(dist(calm.body.feet, mob.body.feet) < 0.01, "pas touché : il ne fuit pas");
        let hit = Hit { change: vec![("health".into(), -1.0)], push: 0.0 };
        mob.hit(&data, &hit, [8.5, 4.0, 10.5], w.tick());
        let mob = resume(&mut w, vec![mob], None, 1, 3.0).remove(0);
        assert!(mob.body.feet[0] > 14.0 && (mob.body.feet[2] - 10.5).abs() < 1.5, "parti à l'opposé : {:?}", mob.body.feet);
        let fled = mob.body.feet;
        let mob = resume(&mut w, vec![mob], None, 1, 2.0).remove(0);
        assert!(dist(mob.body.feet, fled) < 0.6, "arrêté après `time` : {:?}", mob.body.feet);
    }

    #[test]
    fn a_pig_dropped_in_deep_water_floats_without_bouncing() {
        let mut w = world("");
        let water = w.registry.lookup("t:water").unwrap();
        for (x, y, z) in (8..13).flat_map(|x| (1..4).flat_map(move |y| (8..13).map(move |z| (x, y, z)))) {
            w.set_voxel([x, y, z], water);
        }
        let mut mobs = run(&mut w, 1, None, 1, 0.5);
        let mut top: f32 = 0.0;
        for _ in 0..10 {
            mobs = resume(&mut w, mobs, None, 1, 1.0);
            top = top.max(mobs[0].body.feet[1]);
        }
        let eyes = mobs[0].body.feet[1] + 0.9 * EYES;
        assert!((3.5..4.5).contains(&eyes), "les yeux à la surface (y = 4) : {eyes}");
        assert!(top < 4.0, "aucun bond hors de l'eau : {top}");
    }

    const ATTACK: &str = r#"Attack(range: 16.0, speed: 2.0, reach: 0.5, every: 1.0,
        hit: (change: [("health", -3.0)], push: 5.0)"#;

    /// `seconds` de simulation du premier cochon face à `player`, le jour
    /// à `daylight` ; rend le cochon et les ticks où il a frappé.
    fn strikes(w: &mut VoxelWorld, player: Player, daylight: f32, seconds: f32) -> (Mob, Vec<u64>) {
        let mut mobs = pigs(w)[..1].to_vec();
        let (mut turn, mut at) = (0, Vec::new());
        for _ in 0..ticks(seconds) {
            let hits = step_all(w, &mut mobs.iter_mut().collect::<Vec<_>>(), Some(&player), 1, daylight, DT, &mut turn);
            for s in hits {
                assert_eq!(s.hit.push, 5.0);
                at.push(w.tick());
            }
            w.advance();
        }
        (mobs.remove(0), at)
    }

    #[test]
    fn an_attacking_pig_runs_to_the_player_and_strikes_once_per_every() {
        let mut w = world(&format!("{ATTACK})"));
        let player = Player { feet: [20.5, 4.0, 10.5], eyes: [20.5, 5.6, 10.5], holding: None };
        let (pig, at) = strikes(&mut w, player, 1.0, 12.0);
        let gap = dist(pig.body.feet, player.feet);
        assert!(gap <= 0.45 + 0.5 + 0.01, "arrêté à portée : {gap}");
        assert!(at.len() >= 4, "des coups : {at:?}");
        assert!(at.windows(2).all(|t| t[1] - t[0] == ticks(1.0)), "un par seconde : {at:?}");
    }

    #[test]
    fn a_pig_does_not_attack_a_player_it_cannot_see_or_when_its_conditions_fail() {
        let player = Player { feet: [20.5, 4.0, 10.5], eyes: [20.5, 5.6, 10.5], holding: None };
        // Un mur plein entre eux.
        let mut w = world(&format!("{ATTACK})"));
        let stone = w.registry.lookup("t:stone").unwrap();
        for (y, z) in (4..32).flat_map(|y| (0..32).map(move |z| (y, z))) {
            w.set_voxel([15, y, z], stone);
        }
        let (pig, at) = strikes(&mut w, player, 1.0, 5.0);
        assert!(at.is_empty() && (pig.body.feet[0] - 10.5).abs() < 0.01, "derrière un mur : {:?}", pig.body.feet);
        // Hostile la nuit seulement, en plein jour.
        let mut w = world(&format!("{ATTACK}, when: [Daylight((0.0, 0.3))])"));
        let (pig, at) = strikes(&mut w, player, 1.0, 5.0);
        assert!(at.is_empty() && (pig.body.feet[0] - 10.5).abs() < 0.01, "le jour : {:?}", pig.body.feet);
        let mut w = world(&format!("{ATTACK}, when: [Daylight((0.0, 0.3))])"));
        assert!(!strikes(&mut w, player, 0.1, 12.0).1.is_empty(), "la nuit, il frappe");
    }

    #[test]
    fn an_attacking_pig_reaches_a_player_whose_cell_has_no_ground() {
        // Le joueur au-dessus d'un trou sans fond (debout sur le bord, en
        // z = 13,6) : sa case n'a pas d'appui, le chemin s'arrête en z = 12.
        let mut w = world(&format!("{ATTACK})"));
        let air = w.registry.lookup("t:air").unwrap();
        for (x, y) in (0..32).flat_map(|x| (0..4).map(move |y| (x, y))) {
            w.set_voxel([x, y, 13], air);
        }
        let player = Player { feet: [10.5, 4.0, 13.6], eyes: [10.5, 5.6, 13.6], holding: None };
        let (pig, at) = strikes(&mut w, player, 1.0, 8.0);
        assert!(!at.is_empty(), "il frappe : {:?}", pig.body.feet);
        assert!((pig.body.feet[1] - 4.0).abs() < 0.01, "sans tomber : {:?}", pig.body.feet);
    }
}
