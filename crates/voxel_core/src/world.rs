//! Le monde voxel — possède son contenu (§3.1) : registre + chunks + métadonnées.
//!
//! C'est la structure que la save sérialisera (§3.10) et que la physique et
//! le pose/casse interrogent. Elle parle deux langues, et la frontière est
//! nette :
//! - **coordonnées voxel monde** (`i64`) : la grille globale, pour
//!   lire/écrire des voxels ;
//! - **mètres** (`f32`) : le world-space où vivent entités et physique (§2).
//!   `voxels_per_meter` est l'unique pont entre les deux.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

use crate::chunk::{Chunk, ChunkPos};
use crate::light::{self, Light};
use crate::liquids;
use crate::registry::{ContentId, Liquid, Registry};
use crate::rules;
use crate::slots::{self, Slot};
use crate::shape::{Cuboid, Rotation};

/// Ticks fixes par seconde (§3.9). Les échéances des minuteurs sont sauvées
/// en ticks : changer ce pas change leur sens (§3.10).
pub const TICKS_PER_SECOND: u32 = 64;

/// Étapes de retard qu'une chaîne de minuteurs rattrape d'affilée avant de
/// reprendre au rythme normal : une culture (2-3 stades) rattrape tout, un
/// cycle ne tourne pas des milliers de fois au rechargement.
pub const MAX_CATCH_UP: u8 = 16;

/// Réexamens de voisinage traités au plus par tick (#28, §3.6) : borne les
/// réactions en chaîne (un lac qui se vide). Le surplus attend le tick
/// suivant.
pub const MAX_UPDATES_PER_TICK: usize = 4096;

/// Les six voisins d'un voxel : ±x, ±z, puis dessus et dessous.
pub fn neighbors(v: [i64; 3]) -> [[i64; 3]; 6] {
    let [x, y, z] = v;
    [[x + 1, y, z], [x - 1, y, z], [x, y, z + 1], [x, y, z - 1], [x, y + 1, z], [x, y - 1, z]]
}

/// L'état creux d'un chunk, à côté de ses voxels : ce que la save garde
/// avec lui (§3.10). Positions locales au chunk.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChunkState {
    /// Block-entities (§3.3).
    pub entities: Vec<([u32; 3], Vec<Slot>)>,
    /// Minuteurs (#34).
    pub timers: Vec<([u32; 3], Timer)>,
    /// Niveau des liquides qui coulent (#28).
    pub levels: Vec<([u32; 3], u8)>,
    /// Réexamens programmés : position, échéance (#28).
    pub updates: Vec<([u32; 3], u64)>,
    /// Blocs tournés (#14).
    pub rotations: Vec<([u32; 3], Rotation)>,
}

/// Minuteur d'un bloc (#34) : sa règle `After` n° `rule` se déclenche au
/// tick `due`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timer {
    pub due: u64,
    pub rule: u32,
    /// Étapes de retard rattrapées d'affilée par la chaîne qui l'a lancé.
    pub late: u8,
}

/// Nommé `VoxelWorld` (pas `World`) pour ne pas entrer en collision avec le
/// `World` de l'ECS côté app.
pub struct VoxelWorld {
    pub registry: Registry,
    chunk_size: u32,
    /// Gelé à la création (§3.5) : privé, sans setter — c'est le type qui
    /// porte l'invariant, pas la discipline. Changer la densité = autre monde.
    voxels_per_meter: f32,
    chunks: HashMap<ChunkPos, Chunk>,
    /// Block-entities (§3.3) : canal creux position voxel → cases du bloc
    /// (#87). Seuls les blocs dont l'entrée déclare `storage` y ont une
    /// ligne, créée à la pose, supprimée quand le voxel change.
    // ponytail: une map pour tout le monde, filtrée par chunk à la save
    // (scan de toute la map) ; par chunk si les établis se comptent par
    // milliers.
    block_entities: HashMap<[i64; 3], Vec<Slot>>,
    /// Chunks modifiés depuis le dernier [`Self::take_edited`] : à écrire
    /// dans la save.
    edited: HashSet<ChunkPos>,
    /// Numéro du tick fixe courant (§3.10, sauvé).
    tick: u64,
    /// Minuteurs en attente par position, supprimés quand le voxel change.
    /// Vérité ; `queue` ne sert qu'à trouver les échus sans tout parcourir.
    timers: HashMap<[i64; 3], Vec<Timer>>,
    /// (échéance, position), la plus proche en tête. Une entrée périmée (bloc
    /// changé entre-temps) est ignorée à la sortie, jamais cherchée.
    queue: BinaryHeap<Reverse<(u64, [i64; 3])>>,
    /// Niveau des liquides qui coulent (#28, §3.2) : absent = source. Un lac
    /// immobile n'y a aucune ligne.
    levels: HashMap<[i64; 3], u8>,
    /// Réexamens programmés (#28) : position → échéance la plus proche.
    /// Vérité ; `updates` ne sert qu'à trouver les échus, comme `queue`.
    pending: HashMap<[i64; 3], u64>,
    updates: BinaryHeap<Reverse<(u64, [i64; 3])>>,
    /// Blocs tournés (#14, §3.2) : absent = le modèle tel que dessiné.
    rotations: HashMap<[i64; 3], Rotation>,
    /// Lumière (#23, §3.8) : dérivée des voxels, jamais sauvée.
    light: Light,
}

impl VoxelWorld {
    pub fn new(registry: Registry, chunk_size: u32, voxels_per_meter: f32) -> Self {
        Self {
            registry,
            chunk_size,
            voxels_per_meter,
            chunks: HashMap::new(),
            block_entities: HashMap::new(),
            edited: HashSet::new(),
            tick: 0,
            timers: HashMap::new(),
            queue: BinaryHeap::new(),
            levels: HashMap::new(),
            pending: HashMap::new(),
            updates: BinaryHeap::new(),
            rotations: HashMap::new(),
            light: Light::default(),
        }
    }

    /// Insère un chunk lu dans la save, avec son état creux.
    pub fn insert_saved_chunk(&mut self, pos: ChunkPos, chunk: Chunk, state: ChunkState) {
        for (local, items) in state.entities {
            self.block_entities.insert(self.to_world(pos, local), items);
        }
        for (local, timer) in state.timers {
            self.push_timer(self.to_world(pos, local), timer);
        }
        for (local, level) in state.levels {
            self.levels.insert(self.to_world(pos, local), level);
        }
        for (local, due) in state.updates {
            self.schedule_at(self.to_world(pos, local), due);
        }
        for (local, r) in state.rotations {
            self.rotations.insert(self.to_world(pos, local), r);
        }
        self.insert_chunk(pos, chunk);
    }

    /// L'état creux du chunk `pos`, trié (fichier stable).
    pub fn chunk_state(&self, pos: ChunkPos) -> ChunkState {
        let mut entities = self.chunk_block_entities(pos);
        entities.sort_by_key(|e| e.0);
        ChunkState {
            entities,
            timers: self.chunk_timers(pos),
            levels: self.in_chunk(&self.levels, pos),
            updates: self.in_chunk(&self.pending, pos),
            rotations: self.in_chunk(&self.rotations, pos),
        }
    }

    /// Les lignes de `map` dans le chunk `pos`, en positions locales, triées.
    fn in_chunk<T: Copy + Ord>(&self, map: &HashMap<[i64; 3], T>, pos: ChunkPos) -> Vec<([u32; 3], T)> {
        let mut out: Vec<_> =
            map.iter().filter(|(v, _)| self.split(**v).0 == pos).map(|(&v, &x)| (self.split(v).1, x)).collect();
        out.sort();
        out
    }

    /// Les minuteurs du chunk `pos`, en positions locales.
    pub fn chunk_timers(&self, pos: ChunkPos) -> Vec<([u32; 3], Timer)> {
        let mut out: Vec<_> = self
            .timers
            .iter()
            .filter(|(v, _)| self.split(**v).0 == pos)
            .flat_map(|(&v, list)| list.iter().map(move |&t| (self.split(v).1, t)))
            .collect();
        out.sort_by_key(|&(l, t)| (l, t.due, t.rule)); // fichier stable
        out
    }

    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// Reprend l'horloge sauvée (chargement d'un monde).
    pub fn set_tick(&mut self, tick: u64) {
        self.tick = tick;
    }

    /// Passe au tick fixe suivant.
    pub fn advance(&mut self) {
        self.tick += 1;
    }

    /// Lance les minuteurs du bloc qui vient d'apparaître en `v` (règles
    /// `After`), comptés depuis le tick `from`. `late` : étapes de retard
    /// déjà rattrapées par la chaîne ; au-delà de [`MAX_CATCH_UP`], on repart
    /// de maintenant.
    pub fn start_timers(&mut self, v: [i64; 3], from: u64, late: u8) {
        let Some(block) = self.voxel(v) else { return };
        let (from, late) = if late > MAX_CATCH_UP { (self.tick, 0) } else { (from, late) };
        let delays: Vec<_> = rules::delays(&self.registry, block).collect();
        for (rule, secs) in delays {
            // Au moins un tick : un délai nul ne s'exécute pas deux fois
            // dans le même tick.
            let ticks = ((secs * TICKS_PER_SECOND as f32).ceil() as u64).max(1);
            self.push_timer(v, Timer { due: from + ticks, rule: rule as u32, late });
        }
    }

    /// Retire et rend les minuteurs échus, par échéance puis position
    /// (ordre stable : déterministe).
    pub fn take_due_timers(&mut self) -> Vec<([i64; 3], Timer)> {
        let mut due = Vec::new();
        while let Some(&Reverse((when, v))) = self.queue.peek() {
            if when > self.tick {
                break;
            }
            self.queue.pop();
            let Some(list) = self.timers.get_mut(&v) else { continue };
            list.retain(|t| {
                let fire = t.due == when;
                if fire {
                    due.push((v, *t));
                }
                !fire
            });
            if list.is_empty() {
                self.timers.remove(&v);
            }
        }
        due
    }

    fn push_timer(&mut self, v: [i64; 3], timer: Timer) {
        self.timers.entry(v).or_default().push(timer);
        self.queue.push(Reverse((timer.due, v)));
    }

    /// Programme un réexamen de `v` dans `ticks` ticks (#28). Déjà
    /// programmé plus tôt : rien ne change.
    pub fn schedule(&mut self, v: [i64; 3], ticks: u64) {
        if self.voxel(v).is_some() {
            self.schedule_at(v, self.tick + ticks);
        }
    }

    fn schedule_at(&mut self, v: [i64; 3], due: u64) {
        if self.pending.get(&v).is_none_or(|&d| due < d) {
            self.pending.insert(v, due);
            self.updates.push(Reverse((due, v)));
        }
    }

    /// Retire et rend au plus `max` réexamens échus, par échéance puis
    /// position (ordre stable : déterministe).
    pub fn take_due_updates(&mut self, max: usize) -> Vec<[i64; 3]> {
        let mut due = Vec::new();
        while due.len() < max
            && let Some(&Reverse((when, v))) = self.updates.peek()
            && when <= self.tick
        {
            self.updates.pop();
            // Entrée périmée : remplacée par une échéance plus proche, déjà
            // traitée.
            if self.pending.get(&v) == Some(&when) {
                self.pending.remove(&v);
                due.push(v);
            }
        }
        due
    }

    /// Les réglages de liquide du bloc `id`, s'il en est un.
    pub fn liquid(&self, id: ContentId) -> Option<Liquid> {
        self.registry.get(id)?.block()?.liquid
    }

    /// Niveau du liquide qui coule en `v` (§3.2) : `None` pour une source
    /// (ou ce qui n'est pas un liquide), `Some(0)` pour une chute, sinon la
    /// distance parcourue à plat, en voxels.
    pub fn liquid_level(&self, v: [i64; 3]) -> Option<u8> {
        self.levels.get(&v).copied()
    }

    /// Fixe le niveau de `v`, après [`Self::set_voxel`] (qui l'efface).
    pub fn set_liquid_level(&mut self, v: [i64; 3], level: Option<u8>) {
        match level {
            Some(l) => self.levels.insert(v, l),
            None => self.levels.remove(&v),
        };
        self.edited.insert(self.split(v).0);
    }

    /// La rotation du bloc en `v` (#14).
    pub fn rotation(&self, v: [i64; 3]) -> Rotation {
        self.rotations.get(&v).copied().unwrap_or_default()
    }

    /// Tourne le bloc en `v`, après [`Self::set_voxel`] (qui l'efface).
    pub fn set_rotation(&mut self, v: [i64; 3], r: Rotation) {
        if r == Rotation::IDENTITY {
            self.rotations.remove(&v);
        } else {
            self.rotations.insert(v, r);
        }
        self.edited.insert(self.split(v).0);
    }

    /// Les boîtes du voxel `v`, en coordonnées voxel monde (coins bas et
    /// haut) : sa forme tournée, la case entière pour un cube solide, rien
    /// pour le reste. `collision` : celles qui arrêtent ce qui bouge, sinon
    /// celles qu'on voit (et qu'on vise).
    pub fn boxes(&self, v: [i64; 3], collision: bool) -> Vec<[[f32; 3]; 2]> {
        let Some(b) = self.voxel(v).and_then(|id| self.registry.get(id)).and_then(|e| e.block()) else { return Vec::new() };
        if !b.solid {
            return Vec::new();
        }
        let boxes = if collision { b.collision_boxes() } else { b.shape.as_deref() };
        let r = self.rotation(v);
        let origin = v.map(|c| c as f32);
        boxes
            .unwrap_or(&[Cuboid::FULL])
            .iter()
            .map(|c| c.rotated(r).to_cells().map(|p| std::array::from_fn(|a| origin[a] + p[a])))
            .collect()
    }

    /// Les block-entities du chunk `pos`, en positions locales.
    pub fn chunk_block_entities(&self, pos: ChunkPos) -> Vec<([u32; 3], Vec<Slot>)> {
        self.block_entities
            .iter()
            .filter_map(|(&v, items)| {
                let (p, local) = self.split(v);
                (p == pos).then(|| (local, items.clone()))
            })
            .collect()
    }

    /// Positions monde des block-entities du chunk `pos`.
    pub fn block_entity_positions(&self, pos: ChunkPos) -> Vec<[i64; 3]> {
        self.block_entities.keys().copied().filter(|&v| self.split(v).0 == pos).collect()
    }

    /// Tailles des tables du monde, pour le log du build de profilage : ce
    /// qui grossit pendant une longue marche.
    pub fn table_sizes(&self) -> String {
        format!(
            "chunks {} · minuteurs {} (file {}) · niveaux de liquide {} · réexamens {} (file {}) · rotations {} · block-entities {}",
            self.chunks.len(),
            self.timers.len(),
            self.queue.len(),
            self.levels.len(),
            self.pending.len(),
            self.updates.len(),
            self.rotations.len(),
            self.block_entities.len(),
        )
    }

    /// Les chunks modifiés depuis le dernier appel, et oublie la liste.
    pub fn take_edited(&mut self) -> Vec<ChunkPos> {
        self.edited.drain().collect()
    }

    fn to_world(&self, pos: ChunkPos, local: [u32; 3]) -> [i64; 3] {
        let s = self.chunk_size as i64;
        [
            pos.x as i64 * s + local[0] as i64,
            pos.y as i64 * s + local[1] as i64,
            pos.z as i64 * s + local[2] as i64,
        ]
    }

    pub fn voxels_per_meter(&self) -> f32 {
        self.voxels_per_meter
    }

    pub fn chunk_size(&self) -> u32 {
        self.chunk_size
    }

    /// Ajoute un chunk et calcule sa lumière. Un chunk sans données
    /// au-dessus de lui est sous le ciel ouvert (§3.8) : insérer d'abord ce
    /// qui pourrait le couvrir.
    pub fn insert_chunk(&mut self, pos: ChunkPos, chunk: Chunk) {
        debug_assert_eq!(chunk.size(), self.chunk_size);
        self.chunks.insert(pos, chunk);
        // Champs empruntés un par un : `light` change, le reste est lu.
        let ctx = light::Ctx { chunks: &self.chunks, registry: &self.registry, size: self.chunk_size, vpm: self.voxels_per_meter };
        self.light.insert(&ctx, pos);
    }

    fn light_ctx(&self) -> light::Ctx<'_> {
        light::Ctx { chunks: &self.chunks, registry: &self.registry, size: self.chunk_size, vpm: self.voxels_per_meter }
    }

    /// Recalcule toute la lumière : le registre a changé (contenu
    /// rechargé), un bloc peut maintenant éclairer ou arrêter la lumière.
    /// Du haut vers le bas, comme le streaming.
    pub fn relight(&mut self) {
        self.light = Light::default();
        let mut positions: Vec<ChunkPos> = self.chunks.keys().copied().collect();
        positions.sort_by_key(|p| Reverse(p.y));
        let ctx = light::Ctx { chunks: &self.chunks, registry: &self.registry, size: self.chunk_size, vpm: self.voxels_per_meter };
        for pos in positions {
            self.light.insert(&ctx, pos);
        }
    }

    /// `[ciel, blocs]` du voxel `v` ; hors des données, le ciel ouvert.
    pub fn light_at(&self, v: [i64; 3]) -> [u8; 2] {
        self.light.levels_at(&self.light_ctx(), v).unwrap_or([self.full_light(), 0])
    }

    /// `[ciel, blocs]` du chunk `pos`, case par case.
    pub fn chunk_light(&self, pos: ChunkPos) -> Option<&[light::Channel; 2]> {
        self.light.chunk(pos)
    }

    /// Niveau du ciel ouvert : l'unité des deux lumières.
    pub fn full_light(&self) -> u8 {
        light::full_sky(self.voxels_per_meter)
    }

    /// Les chunks dont la lumière a changé depuis le dernier appel : à
    /// re-mesher.
    pub fn take_light_changed(&mut self) -> Vec<ChunkPos> {
        self.light.take_changed()
    }

    pub fn chunk(&self, pos: ChunkPos) -> Option<&Chunk> {
        self.chunks.get(&pos)
    }

    /// Coordonnée voxel monde → (chunk, coordonnée locale).
    ///
    /// Division **euclidienne** obligatoire : pour x = −1 avec des chunks de
    /// 32, on veut le chunk −1 / local 31 — la division tronquée de Rust
    /// (`/`) donnerait chunk 0 / local −1. Classique source de bugs en
    /// coordonnées négatives.
    pub fn split(&self, v: [i64; 3]) -> (ChunkPos, [u32; 3]) {
        let s = self.chunk_size as i64;
        let pos = ChunkPos {
            x: v[0].div_euclid(s) as i32,
            y: v[1].div_euclid(s) as i32,
            z: v[2].div_euclid(s) as i32,
        };
        let local = [
            v[0].rem_euclid(s) as u32,
            v[1].rem_euclid(s) as u32,
            v[2].rem_euclid(s) as u32,
        ];
        (pos, local)
    }

    /// Le voxel en coordonnées voxel monde. `None` si le chunk n'est pas chargé.
    pub fn voxel(&self, v: [i64; 3]) -> Option<ContentId> {
        let (pos, l) = self.split(v);
        self.chunks.get(&pos).map(|c| c.get(l[0], l[1], l[2]))
    }

    /// Écrit un voxel ; retourne le chunk touché (à re-mesher) ou `None`
    /// si le chunk n'est pas chargé.
    ///
    /// Cycle de vie des block-entities (§3.3) : l'état de l'ancien bloc
    /// disparaît (récupérer son contenu avant, avec [`Self::take_stored`]),
    /// un nouvel état vide est créé si le nouveau bloc déclare `storage`.
    pub fn set_voxel(&mut self, v: [i64; 3], material: ContentId) -> Option<ChunkPos> {
        let (pos, l) = self.split(v);
        let chunk = self.chunks.get_mut(&pos)?;
        let old = chunk.get(l[0], l[1], l[2]);
        chunk.set(l[0], l[1], l[2], material);
        self.block_entities.remove(&v);
        self.levels.remove(&v);
        self.rotations.remove(&v);
        // Le voxel et ses voisins sont à réexaminer (#28) : un liquide qui
        // arrive ou part les touche après son pas, le reste au tick suivant.
        let ticks = self.liquid(material).or(self.liquid(old)).map_or(1, |l| liquids::step_ticks(&l));
        self.schedule(v, ticks);
        for n in neighbors(v) {
            self.schedule(n, ticks);
        }
        // Les minuteurs de l'ancien bloc meurent avec lui ; ceux du nouveau,
        // c'est l'appelant qui les lance (`start_timers`), lui sait depuis
        // quand compter.
        self.timers.remove(&v);
        if let Some(capacity) = self.capacity(material) {
            self.block_entities.insert(v, vec![None; capacity as usize]);
        }
        self.edited.insert(pos);
        let ctx = light::Ctx { chunks: &self.chunks, registry: &self.registry, size: self.chunk_size, vpm: self.voxels_per_meter };
        self.light.update(&ctx, v, old);
        Some(pos)
    }

    fn capacity(&self, id: ContentId) -> Option<u32> {
        self.registry.get(id)?.block()?.storage
    }

    /// Les cases du bloc `v`, s'il a un état.
    pub fn stored(&self, v: [i64; 3]) -> Option<&[Slot]> {
        self.block_entities.get(&v).map(Vec::as_slice)
    }

    /// Range un item dans le bloc `v` (§3.3, #87 : sur une pile de la même
    /// entrée, sinon dans une case vide). `false` si le bloc n'a pas d'état
    /// ou s'il est plein.
    pub fn store(&mut self, v: [i64; 3], item: ContentId) -> bool {
        let Some(capacity) = self.voxel(v).and_then(|id| self.capacity(id)) else { return false };
        let pos = self.split(v).0;
        let Some(cases) = self.block_entities.get_mut(&v) else { return false };
        // Le contenu a pu agrandir `storage` depuis la pose.
        if cases.len() < capacity as usize {
            cases.resize(capacity as usize, None);
        }
        let stored = slots::add(cases, &self.registry, item, 1) == 0;
        if stored {
            self.edited.insert(pos);
        }
        stored
    }

    /// Les cases du bloc `v` à modifier (fenêtre du coffre, #82) ; son
    /// chunk est noté à sauver.
    pub fn stored_mut(&mut self, v: [i64; 3]) -> Option<&mut [Slot]> {
        let capacity = self.voxel(v).and_then(|id| self.capacity(id))?;
        let pos = self.split(v).0;
        let cases = self.block_entities.get_mut(&v)?;
        // Le contenu a pu agrandir `storage` depuis la pose.
        if cases.len() < capacity as usize {
            cases.resize(capacity as usize, None);
        }
        self.edited.insert(pos);
        Some(cases)
    }

    /// Vide le bloc `v` et rend son contenu, une pile par case (vide s'il
    /// n'a pas d'état).
    pub fn take_stored(&mut self, v: [i64; 3]) -> Vec<(ContentId, u32)> {
        let Some(cases) = self.block_entities.get_mut(&v) else { return Vec::new() };
        let stacks: Vec<_> = cases.iter_mut().filter_map(Option::take).collect();
        if !stacks.is_empty() {
            self.edited.insert(self.split(v).0);
        }
        stacks
    }

    /// Solidité d'un voxel, résolue via le registre (data-driven).
    ///
    /// Un chunk **non chargé est traité comme de l'air** : assumé pour la
    /// slice (le monde généré couvre la zone de jeu). Quand le streaming
    /// arrivera, la physique devra plutôt refuser de simuler dans du
    /// non-chargé — sinon on tombe à travers le monde.
    pub fn is_solid(&self, v: [i64; 3]) -> bool {
        self.voxel(v)
            .and_then(|id| self.registry.get(id))
            .and_then(|e| e.block())
            .is_some_and(|b| b.solid)
    }

    /// Position monde en mètres → coordonnée du voxel qui la contient.
    pub fn voxel_at_m(&self, p: [f32; 3]) -> [i64; 3] {
        [
            (p[0] * self.voxels_per_meter).floor() as i64,
            (p[1] * self.voxels_per_meter).floor() as i64,
            (p[2] * self.voxels_per_meter).floor() as i64,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::ContentEntry;

    fn world() -> (VoxelWorld, ContentId, ContentId) {
        world_with(1.0)
    }

    fn world_with(voxels_per_meter: f32) -> (VoxelWorld, ContentId, ContentId) {
        let mut reg = Registry::new();
        let air = reg
            .register(ContentEntry::new_block("core:air", false, [0.0; 3]))
            .unwrap();
        let stone = reg
            .register(ContentEntry::new_block("core:stone", true, [0.5; 3]))
            .unwrap();
        let mut w = VoxelWorld::new(reg, 8, voxels_per_meter);
        w.insert_chunk(ChunkPos { x: 0, y: 0, z: 0 }, Chunk::filled(8, air));
        (w, air, stone)
    }

    #[test]
    fn split_handles_negative_coords_euclidean() {
        let (w, _, _) = world();
        assert_eq!(w.split([-1, 0, 17]), (ChunkPos { x: -1, y: 0, z: 2 }, [7, 0, 1]));
        assert_eq!(w.split([-8, -9, 0]), (ChunkPos { x: -1, y: -2, z: 0 }, [0, 7, 0]));
    }

    #[test]
    fn set_and_read_voxel_through_world_coords() {
        let (mut w, _, stone) = world();
        let touched = w.set_voxel([3, 4, 5], stone);
        assert_eq!(touched, Some(ChunkPos { x: 0, y: 0, z: 0 }));
        assert_eq!(w.voxel([3, 4, 5]), Some(stone));
        assert!(w.is_solid([3, 4, 5]));
        assert!(!w.is_solid([3, 4, 6]));
    }

    #[test]
    fn unloaded_chunk_reads_as_air_and_rejects_writes() {
        let (mut w, _, stone) = world();
        assert_eq!(w.voxel([100, 0, 0]), None);
        assert!(!w.is_solid([100, 0, 0]));
        assert_eq!(w.set_voxel([100, 0, 0], stone), None);
    }

    #[test]
    fn timers_fire_on_time_chain_from_their_due_and_die_with_their_block() {
        let reg = Registry::from_ron(
            r#"[
                (identifier: "t:air", kind: Block((solid: false, color: (0.0, 0.0, 0.0)))),
                (identifier: "t:seed", kind: Block((solid: true, color: (1.0, 1.0, 1.0),
                    rules: [(on: After(1.0), then: [ReplaceSelf("t:plant")])]))),
                (identifier: "t:plant", kind: Block((solid: true, color: (1.0, 1.0, 1.0)))),
            ]"#,
        )
        .unwrap();
        let (air, seed) = (reg.lookup("t:air").unwrap(), reg.lookup("t:seed").unwrap());
        let mut w = VoxelWorld::new(reg, 8, 1.0);
        let pos = ChunkPos { x: 0, y: 0, z: 0 };
        w.insert_chunk(pos, Chunk::filled(8, air));
        let hz = u64::from(TICKS_PER_SECOND);

        w.set_voxel([1, 1, 1], seed);
        w.start_timers([1, 1, 1], w.tick(), 0);
        w.set_voxel([2, 2, 2], seed);
        w.start_timers([2, 2, 2], w.tick(), 0);
        w.set_voxel([2, 2, 2], air); // cassé : son minuteur meurt
        assert_eq!(w.chunk_timers(pos), vec![([1, 1, 1], Timer { due: hz, rule: 0, late: 0 })]);
        for _ in 0..hz - 1 {
            w.advance();
            assert!(w.take_due_timers().is_empty());
        }
        w.advance();
        assert_eq!(w.take_due_timers(), vec![([1, 1, 1], Timer { due: hz, rule: 0, late: 0 })]);
        assert!(w.take_due_timers().is_empty());

        // Retard : la chaîne repart de l'échéance, pas de maintenant.
        w.set_tick(100 * hz);
        w.start_timers([1, 1, 1], hz, 1);
        assert_eq!(w.take_due_timers()[0].1.due, 2 * hz);
        // Trop de retard rattrapé : on repart de maintenant.
        w.start_timers([1, 1, 1], hz, MAX_CATCH_UP + 1);
        assert!(w.take_due_timers().is_empty());
        assert_eq!(w.chunk_timers(pos)[0].1, Timer { due: 101 * hz, rule: 0, late: 0 });
    }

    #[test]
    fn meters_to_voxel_respects_resolution() {
        let (w, _, _) = world_with(2.0); // voxels de 0,5 m
        assert_eq!(w.voxel_at_m([1.6, -0.2, 0.0]), [3, -1, 0]);
    }
}

#[cfg(test)]
mod block_entity_tests {
    use super::*;
    use crate::chunk::Chunk;

    #[test]
    fn storage_lives_with_the_block() {
        let reg = Registry::from_ron(
            r#"[
                (identifier: "t:air", kind: Block((solid: false, color: (0.0, 0.0, 0.0)))),
                (identifier: "t:bench", kind: Block((solid: true, color: (1.0, 1.0, 1.0), storage: Some(2)))),
                (identifier: "t:stone", kind: Block((solid: true, color: (1.0, 1.0, 1.0)))),
            ]"#,
        )
        .unwrap();
        let id = |s| reg.lookup(s).unwrap();
        let (air, bench, stone) = (id("t:air"), id("t:bench"), id("t:stone"));
        let mut w = VoxelWorld::new(reg, 16, 1.0);
        w.insert_chunk(ChunkPos { x: 0, y: 0, z: 0 }, Chunk::filled(16, air));
        let v = [1, 2, 3];

        // Pas d'état sur un bloc sans `storage`.
        w.set_voxel(v, stone);
        assert_eq!(w.stored(v), None);
        assert!(!w.store(v, stone));

        // Établi posé : deux cases vides ; la pierre s'empile (#87).
        w.set_voxel(v, bench);
        assert_eq!(w.stored(v), Some(&[None, None][..]));
        assert!(w.store(v, stone) && w.store(v, stone));
        assert_eq!(w.stored(v), Some(&[Some((stone, 2)), None][..]));
        assert!(w.store(v, bench), "une autre entrée prend la case vide");
        assert!(!w.store(v, air), "plein");
        assert_eq!(w.take_stored(v), vec![(stone, 2), (bench, 1)]);
        assert_eq!(w.stored(v), Some(&[None, None][..]));

        // La fenêtre du coffre (#82) modifie les cases.
        w.stored_mut(v).unwrap()[1] = Some((stone, 5));
        assert_eq!(w.stored(v), Some(&[None, Some((stone, 5))][..]));
        assert_eq!(w.stored_mut([0, 0, 0]), None, "air : pas d'état");

        // Le voxel change : l'état disparaît avec l'établi.
        w.store(v, stone);
        w.set_voxel(v, air);
        assert_eq!(w.stored(v), None);
    }
}
