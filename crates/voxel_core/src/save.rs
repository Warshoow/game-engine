//! Persistance disque — §3.10 (structure logique figée, backend mou).
//!
//! Un dossier par monde :
//! - `world.ron` : métadonnées (version de format, seed, résolution, taille
//!   de chunk) — ce qui est gelé à la création (§3.5) ;
//! - `registry.ron` : le registre complet (§3.1) ; pixels (en PNG) et
//!   octets des sons y sont cités par empreinte ;
//! - `blobs/<empreinte>` : ces pixels et ces octets, un fichier par contenu,
//!   nommé par son empreinte BLAKE3 (#76) ;
//! - `ambience_sounds.ron` : les sons fichiers de l'ambiance, par empreinte ;
//! - `chunks/x_y_z.bin` : un fichier par chunk **modifié**, block-entities
//!   et minuteurs compris. Un chunk absent se régénère depuis la seed ;
//! - `clock.ron` : le numéro du tick fixe courant (horloge des minuteurs) ;
//! - `player.ron` : position, regard, inventaire ;
//! - `items.ron` : les items au sol (entrée + position des pieds, en mètres) ;
//! - `mobs.ron` : les mobs (id, entrée, pieds en mètres, cap, apparu seul).
//!
//! Écritures atomiques (fichier temporaire puis renommage) : un arrêt en
//! pleine écriture laisse l'ancienne version, jamais un fichier tronqué.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::chunk::{Chunk, ChunkPos};
use crate::registry::{read_saved_sounds, ContentId, Registry, SavedSound, SoundFile};
use crate::shape::Rotation;
use crate::slots::Slot;
use crate::world::{ChunkState, Timer, VoxelWorld};

/// Version du format de save. À incrémenter à tout changement de format ;
/// une save plus récente est refusée. Format 1 : pixels et octets écrits
/// dans `registry.ron` ; 2 : rangés dans `blobs/` (#76).
pub const FORMAT_VERSION: u32 = 2;

/// Index des sons fichiers de l'ambiance.
const AMBIENCE_SOUNDS: &str = "ambience_sounds.ron";

/// En-tête d'un fichier de chunk.
const CHUNK_MAGIC: &[u8; 4] = b"VXC2";
/// Avant les cases (#87) : une liste d'items par block-entity.
const CHUNK_MAGIC_V1: &[u8; 4] = b"VXC1";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorldMeta {
    pub format: u32,
    pub seed: u64,
    pub voxels_per_meter: f32,
    pub chunk_size: u32,
}

/// Ce que la save garde du joueur.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlayerSave {
    pub feet: [f32; 3],
    pub yaw: f32,
    pub pitch: f32,
    /// Cases de l'inventaire, à leur place (#88). Le jeu les recale sur le
    /// nombre de cases et les piles maximales du moment.
    pub inventory: Vec<Slot>,
    /// Case choisie dans la barre.
    pub selected: usize,
    /// Jauges (#33), par nom ; absentes d'une save plus ancienne : à leur
    /// départ.
    #[serde(default)]
    pub gauges: Vec<(String, f32)>,
}

/// Le joueur sauvé avant #88 : une pile par entrée, sans limite, et
/// `selected == inventory.len()` pour la main vide.
#[derive(Deserialize)]
struct PlayerSaveV1 {
    feet: [f32; 3],
    yaw: f32,
    pitch: f32,
    inventory: Vec<(ContentId, u32)>,
    selected: usize,
    #[serde(default)]
    gauges: Vec<(String, f32)>,
}

/// Items au sol : entrée, position des pieds en mètres et nombre (une pile,
/// #82). La vitesse n'est pas gardée : un item sauvé en pleine chute repart
/// à l'arrêt.
pub type DroppedItems = Vec<(ContentId, [f32; 3], u32)>;

/// Entités posées (#15) : id, entrée `EntityType`, pieds en mètres, cap en
/// radians (autour de +Y, 0 : regarde vers +Z), apparu seul (#60), jauges
/// par nom (#68).
pub type Mobs = Vec<(u64, ContentId, [f32; 3], f32, bool, Vec<(String, f32)>)>;

/// Le dossier d'un monde.
#[derive(Debug, Clone)]
pub struct Save {
    dir: PathBuf,
}

impl Save {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Métadonnées du monde ; `None` s'il n'existe pas encore.
    pub fn read_meta(&self) -> Result<Option<WorldMeta>, String> {
        let Some(meta) = self.read_ron::<WorldMeta>("world.ron")? else { return Ok(None) };
        if !(1..=FORMAT_VERSION).contains(&meta.format) {
            return Err(format!("save au format {}, ce moteur lit les formats 1 à {FORMAT_VERSION}", meta.format));
        }
        Ok(Some(meta))
    }

    /// Le registre d'une save au format `format` (celui de `world.ron`).
    pub fn read_registry(&self, format: u32) -> Result<Registry, String> {
        let path = self.dir.join("registry.ron");
        let text = fs::read_to_string(&path).map_err(|e| format!("{} : {e}", path.display()))?;
        let registry = match format {
            1 => Registry::from_snapshot_v1(&text),
            _ => Registry::from_snapshot(&text, &mut |key| self.read_blob(key)),
        };
        registry.map_err(|e| format!("{} : {e}", path.display()))
    }

    /// Écrit métadonnées et registre (création du monde, ou registre fusionné
    /// au chargement).
    pub fn write_world(&self, meta: &WorldMeta, registry: &Registry) -> Result<(), String> {
        self.write_ron("world.ron", meta)?;
        self.write_registry(registry)
    }

    /// Réécrit le registre seul (contenu rechargé en cours de partie). Seuls
    /// les fichiers nouveaux sont écrits ; ceux que ni le registre ni
    /// l'ambiance ne citent plus sont effacés.
    pub fn write_registry(&self, registry: &Registry) -> Result<(), String> {
        let mut keep = HashSet::new();
        let mut failed = None;
        let text = registry.to_snapshot(&mut |bytes| match self.write_blob(bytes) {
            Ok(key) => {
                keep.insert(key.clone());
                key
            }
            Err(e) => {
                failed.get_or_insert(e);
                String::new()
            }
        });
        if let Some(e) = failed {
            return Err(e);
        }
        self.write("registry.ron", text.as_bytes())?;
        let ambience: Vec<SavedSound> = self.read_ron(AMBIENCE_SOUNDS)?.unwrap_or_default();
        keep.extend(ambience.into_iter().map(|s| s.file));
        self.prune_blobs(&keep)
    }

    /// Les sons fichiers de l'ambiance gardés par la save (§3.10).
    pub fn read_ambience_sounds(&self) -> Result<Vec<SoundFile>, String> {
        let saved: Vec<SavedSound> = self.read_ron(AMBIENCE_SOUNDS)?.unwrap_or_default();
        read_saved_sounds(saved, &mut |key| self.read_blob(key)).map_err(|e| format!("{AMBIENCE_SOUNDS} : {e}"))
    }

    pub fn write_ambience_sounds(&self, files: &[SoundFile]) -> Result<(), String> {
        let saved = files
            .iter()
            .map(|f| Ok(SavedSound { name: f.name.clone(), file: self.write_blob(&f.bytes)? }))
            .collect::<Result<Vec<_>, String>>()?;
        self.write_ron(AMBIENCE_SOUNDS, &saved)
    }

    /// Range `bytes` sous leur empreinte ; un fichier déjà là n'est pas
    /// réécrit (même empreinte, mêmes octets).
    fn write_blob(&self, bytes: &[u8]) -> Result<String, String> {
        let key = blake3::hash(bytes).to_hex().to_string();
        let name = format!("blobs/{key}");
        if !self.dir.join(&name).exists() {
            self.write(&name, bytes)?;
        }
        Ok(key)
    }

    /// Les octets rangés sous `key`, vérifiés : un fichier abîmé est refusé.
    fn read_blob(&self, key: &str) -> Result<Vec<u8>, String> {
        // La clé vient d'un fichier de la save : jamais un chemin.
        if key.len() != 64 || !key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(format!("empreinte invalide : {key:?}"));
        }
        let path = self.dir.join("blobs").join(key);
        let bytes = fs::read(&path).map_err(|e| format!("{} : {e}", path.display()))?;
        if blake3::hash(&bytes).to_hex().as_str() != key {
            return Err(format!("{} : abîmé, l'empreinte ne correspond plus", path.display()));
        }
        Ok(bytes)
    }

    /// Efface les fichiers de `blobs/` absents de `keep`.
    fn prune_blobs(&self, keep: &HashSet<String>) -> Result<(), String> {
        let dir = self.dir.join("blobs");
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("{} : {e}", dir.display())),
        };
        for entry in entries.flatten() {
            if entry.file_name().to_str().is_none_or(|name| !keep.contains(name)) {
                fs::remove_file(entry.path()).map_err(|e| format!("{} : {e}", entry.path().display()))?;
            }
        }
        Ok(())
    }

    /// Copie d'un fichier de contenu du jeu (§3.10 : `worldgen.ron`,
    /// `sky.ron`), telle qu'écrite à la création du monde ; `None` pour un
    /// monde créé avant qu'elle soit sauvée.
    pub fn read_copy(&self, name: &str) -> Result<Option<String>, String> {
        let path = self.dir.join(name);
        match fs::read_to_string(&path) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{} : {e}", path.display())),
        }
    }

    /// Gardé tel quel (commentaires compris) : c'est le fichier du jeu.
    pub fn write_copy(&self, name: &str, text: &str) -> Result<(), String> {
        self.write(name, text.as_bytes())
    }

    /// Un joueur d'avant #88 se relit : une case par pile, dans l'ordre (la
    /// main vide d'alors tombe sur la case vide qui suit).
    pub fn read_player(&self) -> Result<Option<PlayerSave>, String> {
        let e = match self.read_ron::<PlayerSave>("player.ron") {
            Ok(player) => return Ok(player),
            Err(e) => e,
        };
        let Ok(Some(old)) = self.read_ron::<PlayerSaveV1>("player.ron") else { return Err(e) };
        let inventory = old.inventory.into_iter().map(Some).collect();
        Ok(Some(PlayerSave { feet: old.feet, yaw: old.yaw, pitch: old.pitch, inventory, selected: old.selected, gauges: old.gauges }))
    }

    pub fn write_player(&self, player: &PlayerSave) -> Result<(), String> {
        self.write_ron("player.ron", player)
    }

    /// Absent (monde neuf ou sans items) : aucun item. Un fichier d'avant
    /// #82 (sans nombre) se relit, un exemplaire par item.
    pub fn read_items(&self) -> Result<DroppedItems, String> {
        let e = match self.read_ron::<DroppedItems>("items.ron") {
            Ok(items) => return Ok(items.unwrap_or_default()),
            Err(e) => e,
        };
        let Ok(Some(old)) = self.read_ron::<Vec<(ContentId, [f32; 3])>>("items.ron") else { return Err(e) };
        Ok(old.into_iter().map(|(id, feet)| (id, feet, 1)).collect())
    }

    pub fn write_items(&self, items: &DroppedItems) -> Result<(), String> {
        self.write_ron("items.ron", items)
    }

    /// Absent : aucune entité.
    pub fn read_mobs(&self) -> Result<Mobs, String> {
        let e = match self.read_ron::<Mobs>("mobs.ron") {
            Ok(mobs) => return Ok(mobs.unwrap_or_default()),
            Err(e) => e,
        };
        // Sauvés avant #68, sans jauges : à leur départ.
        if let Ok(old) = self.read_ron::<Vec<(u64, ContentId, [f32; 3], f32, bool)>>("mobs.ron") {
            return Ok(old.unwrap_or_default().into_iter().map(|(id, c, f, y, s)| (id, c, f, y, s, Vec::new())).collect());
        }
        // Sauvés avant #60, sans « apparu seul » : tous posés.
        if let Ok(old) = self.read_ron::<Vec<(u64, ContentId, [f32; 3], f32)>>("mobs.ron") {
            return Ok(old.unwrap_or_default().into_iter().map(|(id, c, f, y)| (id, c, f, y, false, Vec::new())).collect());
        }
        // Sauvés avant #32, sans id : numérotés dans l'ordre du fichier.
        self.read_ron::<Vec<(ContentId, [f32; 3], f32)>>("mobs.ron")
            .map_err(|_| e)
            .map(|old| old.unwrap_or_default().into_iter().zip(0..).map(|((c, f, y), id)| (id, c, f, y, false, Vec::new())).collect())
    }

    pub fn write_mobs(&self, mobs: &Mobs) -> Result<(), String> {
        self.write_ron("mobs.ron", mobs)
    }

    /// L'horloge du monde ; `None` pour un monde sauvé avant qu'elle existe
    /// (elle repart de 0, ses chunks n'ont aucun minuteur).
    pub fn read_clock(&self) -> Result<Option<u64>, String> {
        self.read_ron("clock.ron")
    }

    pub fn write_clock(&self, tick: u64) -> Result<(), String> {
        self.write_ron("clock.ron", &tick)
    }

    /// Le chunk `pos` s'il a été sauvé ; `None` s'il est à générer.
    pub fn read_chunk(&self, pos: ChunkPos) -> Result<Option<(Chunk, ChunkState)>, String> {
        let path = self.dir.join(chunk_file(pos));
        match fs::read(&path) {
            Ok(bytes) => decode_chunk(&bytes).map(Some).map_err(|e| format!("{} : {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{} : {e}", path.display())),
        }
    }

    /// Écrit le chunk `pos` du monde (s'il est chargé).
    pub fn write_chunk(&self, world: &VoxelWorld, pos: ChunkPos) -> Result<(), String> {
        let Some(chunk) = world.chunk(pos) else { return Ok(()) };
        self.write_chunk_bytes(pos, &encode_chunk(chunk, &world.chunk_state(pos)))
    }

    /// Écrit un chunk déjà encodé (`encode_chunk`) : l'app encode dans
    /// l'image et écrit le fichier à part (#54).
    pub fn write_chunk_bytes(&self, pos: ChunkPos, bytes: &[u8]) -> Result<(), String> {
        self.write(&chunk_file(pos), bytes)
    }

    fn read_ron<T: for<'de> Deserialize<'de>>(&self, name: &str) -> Result<Option<T>, String> {
        let path = self.dir.join(name);
        match fs::read_to_string(&path) {
            Ok(text) => ron::from_str(&text).map(Some).map_err(|e| format!("{} : {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{} : {e}", path.display())),
        }
    }

    fn write_ron<T: Serialize>(&self, name: &str, value: &T) -> Result<(), String> {
        let text = ron::ser::to_string_pretty(value, ron::ser::PrettyConfig::default())
            .map_err(|e| e.to_string())?;
        self.write(name, text.as_bytes())
    }

    /// Écriture atomique : temporaire puis renommage.
    fn write(&self, name: &str, bytes: &[u8]) -> Result<(), String> {
        let path = self.dir.join(name);
        let tmp = path.with_extension("tmp");
        let err = |e: std::io::Error| format!("{} : {e}", path.display());
        fs::create_dir_all(path.parent().expect("chemin dans le dossier du monde")).map_err(err)?;
        fs::write(&tmp, bytes).map_err(err)?;
        fs::rename(&tmp, &path).map_err(err)
    }
}

fn chunk_file(pos: ChunkPos) -> String {
    format!("chunks/{}_{}_{}.bin", pos.x, pos.y, pos.z)
}

/// Format binaire d'un chunk, entiers little-endian :
///
/// ```text
/// "VXC2" | taille u32 | n palette u32 | palette : n × ContentId u32
///        | voxels : taille³ × index u16 (layout de Chunk)
///        | n block-entities u32 | par entité : x y z u32, n cases u32,
///          par case : ContentId u32, nombre u32 (0 = vide)
///        | n minuteurs u32 | par minuteur : x y z u32, échéance u64, règle u32, retard u8
///        | n niveaux u32 | par niveau : x y z u32, niveau u8
///        | n réexamens u32 | par réexamen : x y z u32, échéance u64
///        | n rotations u32 | par rotation : x y z u32, rotation u8
/// ```
///
/// Les sections des minuteurs (#34) et des liquides (#28, niveaux et
/// réexamens) et des rotations (#14) sont optionnelles à la lecture : un chunk sauvé avant elles
/// se relit sans. Pas de `FORMAT_VERSION` à incrémenter, comme pour un
/// fichier optionnel.
///
/// Brut, sans compression : 64 Kio par chunk de 32³, et seuls les chunks
/// modifiés sont écrits.
// ponytail: pas de compression ; un RLE sur les voxels si la save grossit.
pub fn encode_chunk(chunk: &Chunk, state: &ChunkState) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + chunk.voxels().len() * 2);
    let u32_ = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_le_bytes());
    out.extend_from_slice(CHUNK_MAGIC);
    u32_(&mut out, chunk.size());
    u32_(&mut out, chunk.palette().len() as u32);
    for id in chunk.palette() {
        u32_(&mut out, id.0);
    }
    for v in chunk.voxels() {
        out.extend_from_slice(&v.to_le_bytes());
    }
    u32_(&mut out, state.entities.len() as u32);
    for (local, cases) in &state.entities {
        local.iter().for_each(|&c| u32_(&mut out, c));
        u32_(&mut out, cases.len() as u32);
        for case in cases {
            let (id, n) = case.unwrap_or((ContentId(0), 0));
            u32_(&mut out, id.0);
            u32_(&mut out, n);
        }
    }
    u32_(&mut out, state.timers.len() as u32);
    for (local, t) in &state.timers {
        local.iter().for_each(|&c| u32_(&mut out, c));
        out.extend_from_slice(&t.due.to_le_bytes());
        u32_(&mut out, t.rule);
        out.push(t.late);
    }
    u32_(&mut out, state.levels.len() as u32);
    for (local, level) in &state.levels {
        local.iter().for_each(|&c| u32_(&mut out, c));
        out.push(*level);
    }
    u32_(&mut out, state.updates.len() as u32);
    for (local, due) in &state.updates {
        local.iter().for_each(|&c| u32_(&mut out, c));
        out.extend_from_slice(&due.to_le_bytes());
    }
    u32_(&mut out, state.rotations.len() as u32);
    for (local, r) in &state.rotations {
        local.iter().for_each(|&c| u32_(&mut out, c));
        out.push(r.index());
    }
    out
}

pub fn decode_chunk(bytes: &[u8]) -> Result<(Chunk, ChunkState), String> {
    let mut r = Reader(bytes);
    let v1 = match r.take(4)? {
        m if m == CHUNK_MAGIC => false,
        m if m == CHUNK_MAGIC_V1 => true,
        _ => return Err("pas un fichier de chunk (ou autre version)".into()),
    };
    let size = r.u32()?;
    if size == 0 || size > 1024 {
        return Err(format!("taille de chunk invalide : {size}"));
    }
    let palette = (0..r.u32()?).map(|_| r.u32().map(ContentId)).collect::<Result<Vec<_>, _>>()?;
    let voxels = r
        .take((size as usize).pow(3) * 2)?
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect();
    let chunk = Chunk::from_parts(size, palette, voxels).ok_or("voxels incohérents avec la palette")?;
    let mut state = ChunkState::default();
    for _ in 0..r.u32()? {
        let local = r.local()?;
        let n = r.u32()?;
        // VXC1 : un item par case, l'établi n'en a jamais tenu plus que de
        // cases (§3.3).
        let cases = (0..n)
            .map(|_| match v1 {
                true => r.u32().map(|id| Some((ContentId(id), 1))),
                false => Ok(match (r.u32()?, r.u32()?) {
                    (_, 0) => None,
                    (id, n) => Some((ContentId(id), n)),
                }),
            })
            .collect::<Result<Vec<_>, _>>()?;
        state.entities.push((local, cases));
    }
    if !r.0.is_empty() {
        for _ in 0..r.u32()? {
            let local = r.local()?;
            let due = r.u64()?;
            let (rule, late) = (r.u32()?, r.take(1)?[0]);
            state.timers.push((local, Timer { due, rule, late }));
        }
    }
    if !r.0.is_empty() {
        for _ in 0..r.u32()? {
            state.levels.push((r.local()?, r.take(1)?[0]));
        }
        for _ in 0..r.u32()? {
            state.updates.push((r.local()?, r.u64()?));
        }
    }
    if !r.0.is_empty() {
        for _ in 0..r.u32()? {
            let local = r.local()?;
            let rotation = Rotation::from_index(r.take(1)?[0]).ok_or("rotation hors des 24")?;
            state.rotations.push((local, rotation));
        }
    }
    if !r.0.is_empty() {
        return Err("octets en trop en fin de fichier".into());
    }
    Ok((chunk, state))
}

// --- Plusieurs mondes (#42) : un dossier par monde dans `saves/`. ---

/// Les mondes du dossier `saves` : nom du dossier et ses métadonnées (ou
/// pourquoi elles sont illisibles), triés par nom. Un dossier sans
/// `world.ron` n'est pas un monde.
pub fn list_worlds(saves: &Path) -> Vec<(String, Result<WorldMeta, String>)> {
    let Ok(entries) = fs::read_dir(saves) else { return Vec::new() };
    let mut worlds: Vec<_> = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            match Save::new(e.path()).read_meta() {
                Ok(None) => None,
                Ok(Some(meta)) => Some((name, Ok(meta))),
                Err(err) => Some((name, Err(err))),
            }
        })
        .collect();
    worlds.sort_by(|a, b| a.0.cmp(&b.0));
    worlds
}

/// Le nom de dossier d'un monde nommé `name` par le joueur : lettres,
/// chiffres, `-` et `_` gardés, espaces changés en `_`, le reste retiré.
/// Il ne peut donc jamais sortir de `saves/` (`..`, `/`). Vide : « monde ».
/// Déjà pris (`taken`) : suffixe `_2`, `_3`…
pub fn world_folder(name: &str, taken: &[String]) -> String {
    let mut base: String = name
        .trim()
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('_'),
            '-' | '_' => Some(c),
            c if c.is_alphanumeric() => Some(c),
            _ => None,
        })
        .take(48)
        .collect();
    if base.is_empty() {
        base = "monde".into();
    }
    // Noms que Windows refuse pour un dossier, quelle que soit la casse.
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1",
        "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.contains(&base.to_uppercase().as_str()) {
        base.push('_');
    }
    let free = |n: &String| !taken.iter().any(|t| t.eq_ignore_ascii_case(n));
    if free(&base) {
        return base;
    }
    (2..).map(|i| format!("{base}_{i}")).find(free).expect("un suffixe libre")
}

/// La seed tapée par le joueur : un nombre est pris tel quel, un autre texte
/// donne toujours le même nombre (empreinte BLAKE3), sur toute machine.
/// Vide : `None` (au hasard, au choix de l'appelant).
pub fn seed_from_text(text: &str) -> Option<u64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    Some(text.parse().unwrap_or_else(|_| {
        let hash = blake3::hash(text.as_bytes());
        u64::from_le_bytes(hash.as_bytes()[..8].try_into().expect("8 octets"))
    }))
}

/// Lecture séquentielle avec erreur sur fichier tronqué.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.0.len() < n {
            return Err("fichier tronqué".into());
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn u32(&mut self) -> Result<u32, String> {
        self.take(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Result<u64, String> {
        self.take(8).map(|b| u64::from_le_bytes(b.try_into().expect("8 octets")))
    }

    /// Une position locale au chunk : x y z.
    fn local(&mut self) -> Result<[u32; 3], String> {
        Ok([self.u32()?, self.u32()?, self.u32()?])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::ContentEntry;

    fn world() -> (VoxelWorld, ContentId, ContentId) {
        let reg = Registry::from_ron(
            r#"[
                (identifier: "t:air", kind: Block((solid: false, color: (0.0, 0.0, 0.0)))),
                (identifier: "t:bench", kind: Block((solid: true, color: (1.0, 1.0, 1.0), storage: Some(9)))),
                (identifier: "t:stone", kind: Block((solid: true, color: (1.0, 1.0, 1.0)))),
            ]"#,
        )
        .unwrap();
        let id = |s| reg.lookup(s).unwrap();
        let (air, bench, stone) = (id("t:air"), id("t:bench"), id("t:stone"));
        let mut w = VoxelWorld::new(reg, 8, 1.0);
        w.insert_chunk(ChunkPos { x: -1, y: 0, z: 2 }, Chunk::filled(8, air));
        (w, bench, stone)
    }

    #[test]
    fn edited_chunk_round_trips_through_disk_with_block_entities() {
        let (mut w, bench, stone) = world();
        let pos = ChunkPos { x: -1, y: 0, z: 2 };
        let v = [-3, 4, 17]; // dans le chunk (-1, 0, 2)
        w.set_voxel([-8, 0, 16], stone);
        w.set_voxel(v, bench);
        w.store(v, stone);
        assert_eq!(w.take_edited(), vec![pos]);

        let dir = std::env::temp_dir().join(format!("voxel_save_test_{}", std::process::id()));
        let save = Save::new(&dir);
        save.write_chunk(&w, pos).unwrap();
        assert!(save.read_chunk(ChunkPos { x: 0, y: 0, z: 0 }).unwrap().is_none(), "jamais sauvé");

        let (chunk, state) = save.read_chunk(pos).unwrap().unwrap();
        assert!(state.timers.is_empty());
        let mut back = VoxelWorld::new(Registry::new(), 8, 1.0);
        back.insert_saved_chunk(pos, chunk, state);
        assert_eq!(back.voxel([-8, 0, 16]), Some(stone));
        assert_eq!(back.voxel(v), Some(bench));
        assert_eq!(back.stored(v).unwrap()[0], Some((stone, 1)));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupted_chunk_is_refused() {
        let mut reg = Registry::new();
        let air = reg.register(ContentEntry::new_block("t:air", false, [0.0; 3])).unwrap();
        let state = ChunkState {
            entities: vec![([0, 0, 1], vec![Some((air, 3)), None])],
            timers: vec![([1, 2, 3], Timer { due: 1 << 40, rule: 2, late: 3 })],
            levels: vec![([3, 0, 0], 2)],
            updates: vec![([0, 3, 0], 1 << 33)],
            rotations: vec![([1, 1, 1], Rotation::from_index(23).unwrap())],
        };
        let bytes = encode_chunk(&Chunk::filled(4, air), &state);
        assert_eq!(decode_chunk(&bytes).unwrap().1, state);
        // Chunk sauvé avant les rotations, les liquides, puis les minuteurs :
        // relu sans.
        let empty = encode_chunk(&Chunk::filled(4, air), &ChunkState::default());
        for cut in [4, 12, 16] {
            assert_eq!(decode_chunk(&empty[..empty.len() - cut]).unwrap().1, ChunkState::default());
        }
        let mut rotated = bytes.clone();
        *rotated.last_mut().unwrap() = 24;
        assert!(decode_chunk(&rotated).is_err(), "rotation hors des 24");
        assert!(decode_chunk(&bytes[..bytes.len() - 1]).is_err(), "tronqué");
        let mut bad = bytes.clone();
        bad[16] = 9; // premier voxel → index hors palette
        assert!(decode_chunk(&bad).is_err());
        assert!(decode_chunk(b"PNG!").is_err());
    }

    #[test]
    fn a_chunk_saved_before_slots_reads_one_item_per_slot() {
        // VXC1 : chunk de 1³ en `ContentId(5)`, un établi tenant deux items 7.
        let mut v1 = b"VXC1".to_vec();
        for n in [1u32, 1, 5] {
            v1.extend_from_slice(&n.to_le_bytes());
        }
        v1.extend_from_slice(&0u16.to_le_bytes());
        for n in [1u32, 0, 0, 0, 2, 7, 7] {
            v1.extend_from_slice(&n.to_le_bytes());
        }
        let state = decode_chunk(&v1).unwrap().1;
        assert_eq!(state.entities, vec![([0, 0, 0], vec![Some((ContentId(7), 1)); 2])]);
    }

    #[test]
    fn world_meta_and_player_round_trip() {
        let dir = std::env::temp_dir().join(format!("voxel_meta_test_{}", std::process::id()));
        let save = Save::new(&dir);
        assert_eq!(save.read_meta().unwrap(), None);
        let (w, bench, _) = world();
        let meta = WorldMeta { format: FORMAT_VERSION, seed: 42, voxels_per_meter: 1.0, chunk_size: 8 };
        save.write_world(&meta, &w.registry).unwrap();
        assert_eq!(save.read_meta().unwrap(), Some(meta));
        assert_eq!(save.read_registry(FORMAT_VERSION).unwrap().lookup("t:bench"), Some(bench));

        let player = PlayerSave { feet: [1.0, 2.0, 3.0], yaw: 0.5, pitch: -0.2, inventory: vec![Some((bench, 3)), None], selected: 1, gauges: vec![("health".into(), 7.5)] };
        save.write_player(&player).unwrap();
        assert_eq!(save.read_player().unwrap(), Some(player.clone()));
        // Avant #88 : une pile par entrée, sans case vide.
        let old = "(feet: (1.0, 2.0, 3.0), yaw: 0.5, pitch: -0.2, inventory: [((1), 300)], selected: 1, gauges: [(\"health\", 7.5)])";
        save.write("player.ron", old.as_bytes()).unwrap();
        let read = save.read_player().unwrap().unwrap();
        assert_eq!((read.inventory, read.selected), (vec![Some((ContentId(1), 300))], 1));

        assert_eq!(save.read_items().unwrap(), vec![], "pas encore de fichier");
        let items = vec![(bench, [0.5, 4.0, -2.5], 12)];
        save.write_items(&items).unwrap();
        assert_eq!(save.read_items().unwrap(), items);
        // Avant #82 : sans nombre.
        save.write("items.ron", b"[((1), (0.5, 4.0, -2.5))]").unwrap();
        assert_eq!(save.read_items().unwrap(), vec![(ContentId(1), [0.5, 4.0, -2.5], 1)]);
        assert_eq!(save.read_mobs().unwrap(), vec![]);
        let mobs = vec![(3, bench, [1.5, 4.0, 2.5], 1.25, true, vec![("health".to_string(), 4.5)])];
        save.write_mobs(&mobs).unwrap();
        assert_eq!(save.read_mobs().unwrap(), mobs);
        save.write_ron("mobs.ron", &vec![(3, bench, [1.5, 4.0, 2.5], 1.25, true)]).unwrap();
        assert_eq!(save.read_mobs().unwrap(), vec![(3, bench, [1.5, 4.0, 2.5], 1.25, true, vec![])], "avant #68 : sans jauges");
        save.write_ron("mobs.ron", &vec![(3, bench, [1.5, 4.0, 2.5], 1.25)]).unwrap();
        assert_eq!(save.read_mobs().unwrap(), vec![(3, bench, [1.5, 4.0, 2.5], 1.25, false, vec![])], "avant #60 : posés");
        // Un fichier d'avant #32, sans id, se relit.
        save.write_ron("mobs.ron", &vec![(bench, [1.5, 4.0, 2.5], 1.25), (bench, [0.0; 3], 0.0)]).unwrap();
        assert_eq!(
            save.read_mobs().unwrap(),
            vec![(0, bench, [1.5, 4.0, 2.5], 1.25, false, vec![]), (1, bench, [0.0; 3], 0.0, false, vec![])]
        );

        save.write_ron("world.ron", &WorldMeta { format: 99, seed: 0, voxels_per_meter: 1.0, chunk_size: 8 }).unwrap();
        assert!(save.read_meta().is_err(), "autre version refusée");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pixels_and_sounds_go_to_files_named_by_their_hash() {
        let dir = std::env::temp_dir().join(format!("voxel_blobs_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let save = Save::new(&dir);
        let mut reg = Registry::from_ron(
            r#"[(identifier: "t:air", kind: Block((solid: false, color: (0.0, 0.0, 0.0)))),
                (identifier: "t:stone", kind: Block((solid: true, color: (0.5, 0.5, 0.5),
                    generated_textures: [(name: "s", pattern: Plain, color: (0.5, 0.5, 0.5), noise: 0.2, seed: 1)],
                    texture: Some((side: "s")))), sounds: (step: "tap"))]"#,
        )
        .unwrap();
        let sounds = dir.join("assets");
        fs::create_dir_all(&sounds).unwrap();
        fs::write(sounds.join("tap_1.ogg"), b"same").unwrap();
        fs::write(sounds.join("tap_2.ogg"), b"same").unwrap();
        reg.load_textures(&sounds).unwrap();
        reg.load_sounds(&sounds).unwrap();
        save.write_registry(&reg).unwrap();
        let blobs = || fs::read_dir(dir.join("blobs")).unwrap().count();
        assert_eq!(blobs(), 2, "un PNG, et deux variantes identiques = un fichier");
        let text = fs::read_to_string(dir.join("registry.ron")).unwrap();
        assert!(text.len() < 2000 && !text.contains("rgba"), "le RON ne garde que les empreintes");
        let back = save.read_registry(FORMAT_VERSION).unwrap();
        assert_eq!(back.textures(), reg.textures());
        assert_eq!(back.sound_files(), reg.sound_files());

        // L'ambiance garde ses sons ; un fichier que plus rien ne cite part.
        let wind = vec![SoundFile { name: "wind".into(), bytes: b"wind".to_vec() }];
        save.write_ambience_sounds(&wind).unwrap();
        assert_eq!(save.read_ambience_sounds().unwrap(), wind);
        fs::write(dir.join("blobs/orphan"), b"x").unwrap();
        save.write_registry(&reg).unwrap();
        assert_eq!(blobs(), 3, "PNG + tap + wind, l'orphelin effacé");

        // Fichier abîmé, ou clé qui serait un chemin : refusés.
        let key = blake3::hash(b"same").to_hex().to_string();
        fs::write(dir.join("blobs").join(&key), b"changed").unwrap();
        assert!(save.read_registry(FORMAT_VERSION).unwrap_err().contains("abîmé"));
        assert!(save.read_blob("../../registry.ron").is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_world_name_never_leaves_the_saves_folder() {
        assert_eq!(world_folder("Mon monde", &[]), "Mon_monde");
        assert_eq!(world_folder("../../etc", &[]), "etc");
        assert_eq!(world_folder("a/b\\c:d", &[]), "abcd");
        assert_eq!(world_folder("  ..  ", &[]), "monde");
        assert_eq!(world_folder("nul", &[]), "nul_");
        assert_eq!(world_folder("été", &[]), "été");
        let taken = vec!["monde".to_string(), "Monde_2".to_string()];
        assert_eq!(world_folder("", &taken), "monde_3");
    }

    #[test]
    fn a_seed_is_a_number_or_the_same_hash_of_a_text() {
        assert_eq!(seed_from_text(" 42 "), Some(42));
        assert_eq!(seed_from_text(""), None);
        let a = seed_from_text("forêt").unwrap();
        assert_eq!(seed_from_text("forêt"), Some(a));
        assert_ne!(seed_from_text("forets"), Some(a));
    }

    #[test]
    fn worlds_are_the_folders_with_a_world_file() {
        let dir = std::env::temp_dir().join(format!("voxel_worlds_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let meta = WorldMeta { format: FORMAT_VERSION, seed: 7, voxels_per_meter: 1.0, chunk_size: 16 };
        Save::new(dir.join("b")).write_world(&meta, &Registry::new()).unwrap();
        Save::new(dir.join("a")).write_world(&meta, &Registry::new()).unwrap();
        fs::create_dir_all(dir.join("vide")).unwrap();
        fs::create_dir_all(dir.join("abime")).unwrap();
        fs::write(dir.join("abime/world.ron"), "pas du ron").unwrap();
        let worlds = list_worlds(&dir);
        let names: Vec<_> = worlds.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["a", "abime", "b"]);
        assert_eq!(worlds[0].1.as_ref().unwrap().seed, 7);
        assert!(worlds[1].1.is_err());
        assert!(list_worlds(&dir.join("absent")).is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }
}
