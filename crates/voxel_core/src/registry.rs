//! Registre de contenu — §3.1 du design doc.
//!
//! Un registre **unique**, **append-only**, à **kinds unifiés**, destiné à être
//! **sérialisé dans la save** (world-owned). Les IDs entiers sont stables :
//! une fois attribués, ils ne bougent jamais — c'est eux que les palettes de
//! chunk référencent.
//!
//! Append-only par *construction* : l'API n'expose ni suppression ni
//! réordonnancement. C'est le type qui porte l'invariant, pas la discipline.
//!
//! Le contenu s'écrit en donnée (RON, voir `assets/content/`) et se charge
//! par [`Registry::from_ron`] : ajouter un bloc ne demande pas de recompiler.

use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::model::{invalid_item_look, EntityData, ModelBox};
use crate::rules::Rule;
use crate::shape::{Cuboid, Orient, MAX_BOXES};
use crate::soundgen::GeneratedSound;
use crate::survival::Hit;
use crate::texgen::{self, GeneratedTexture};

/// ID entier stable d'une entrée du registre.
///
/// `u32` : la palette de chunk mappe ses indices locaux (`u16`) vers ces IDs
/// globaux, donc l'ID global peut être large sans coût mémoire per-voxel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
pub struct ContentId(pub u32);

/// Catégorie d'entrée — kinds unifiés (§3.1) : une seule table pour tout.
///
/// Chaque variante porte ses propres données : un `Block` sans `BlockData`
/// (ou un `Item` avec) est irreprésentable — c'est le type qui porte
/// l'invariant, pas la discipline de l'appelant.
// Quelques centaines d'entrées au plus : la taille d'un `Kind` ne compte pas.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub enum Kind {
    Block(BlockData),
    Item,
    /// Mob, et plus tard véhicule : son modèle et sa collision (#15).
    EntityType(EntityData),
}

/// Données spécifiques aux blocs, lues par le mesher et la physique.
///
/// Volontairement minimal pour la tranche verticale : le comportement riche
/// viendra par la couche script/data (§3.6), pas en gonflant cette struct.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct BlockData {
    /// Un bloc non-solide (air…) n'est ni meshé ni collidable.
    pub solid: bool,
    /// Couleur RGB : celle du bloc sans texture, et des items (cube au
    /// sol, barre d'inventaire).
    pub color: [f32; 3],
    /// Apparence (§3.1) : textures par nom, voir [`Registry::load_textures`].
    /// Absent : le bloc est rendu de sa couleur.
    #[serde(default)]
    pub texture: Option<Faces>,
    /// Textures calculées par le moteur (#44), citées par leur nom dans
    /// `texture` comme un PNG.
    #[serde(default)]
    pub generated_textures: Vec<GeneratedTexture>,
    /// Ce que le bloc donne quand on le casse, par identifier. Absent : le
    /// bloc lui-même ; `Some([])` : rien (verre…) ; sinon ces entrées
    /// (l'herbe donne de la terre, un minerai une gemme).
    #[serde(default)]
    pub drops: Option<Vec<String>>,
    /// Comportement en donnée (§3.6) — voir [`crate::rules`].
    #[serde(default)]
    pub rules: Vec<Rule>,
    /// Block-entity (§3.3) : le bloc garde jusqu'à N items posés sur lui
    /// (un établi). Absent : pas d'état, jamais de ligne dans le canal creux.
    #[serde(default)]
    pub storage: Option<u32>,
    /// Le contenu de `storage` est dessiné sur le dessus (l'établi). Faux :
    /// caché (un coffre, #82).
    #[serde(default = "yes")]
    pub show_storage: bool,
    /// Ce que font les pixels transparents de ses textures (#22).
    #[serde(default)]
    pub alpha: Alpha,
    /// Le bloc coule (#28, §3.6) : voir [`crate::liquids`]. Un liquide n'est
    /// jamais solide.
    #[serde(default)]
    pub liquid: Option<Liquid>,
    /// Le bloc éclaire autour de lui (#23, §3.8) : portée en mètres, la
    /// lumière baisse jusqu'à zéro à cette distance.
    #[serde(default)]
    pub emits_light: Option<f32>,
    /// Distance comptée en plus par la lumière qui traverse ce bloc, par
    /// mètre (#23) : 1,0 = un mètre de ce bloc coûte deux mètres de portée.
    /// Ce qui assombrit l'eau avec la profondeur.
    #[serde(default)]
    pub light_loss: f32,
    /// Forme (#14, §3.1) : boîtes en seizièmes de case. Absent : le cube.
    #[serde(default)]
    pub shape: Option<Vec<Cuboid>>,
    /// Ce qui arrête le joueur et les items ; absent : la forme. `[]` : on
    /// le traverse (torche).
    #[serde(default)]
    pub collision: Option<Vec<Cuboid>>,
    /// Comment il se tourne à la pose (#14).
    #[serde(default)]
    pub orient: Orient,
    /// Variations de jauges par seconde tant que le corps le touche (#33,
    /// voir [`crate::survival`]) : `[("health", -4.0)]` pour la lave.
    #[serde(default)]
    pub touching: Vec<(String, f32)>,
}

impl BlockData {
    /// Les boîtes qui arrêtent ce qui bouge ; `None` : la case entière.
    pub fn collision_boxes(&self) -> Option<&[Cuboid]> {
        self.collision.as_deref().or(self.shape.as_deref())
    }
}

/// Variations de jauges au plus dans `touching` et `eaten` réunis.
const MAX_CHANGES: usize = 16;

/// Portée maximale d'un bloc lumineux, en mètres : borne le calcul de
/// lumière quand un bloc en pose ou en retire un.
pub const MAX_LIGHT_RANGE_M: f32 = 32.0;

/// Réglages d'un liquide (#28). Tout en mètres et en secondes (§2).
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
pub struct Liquid {
    /// Distance d'écoulement à plat depuis une source, en mètres.
    pub spread: f32,
    /// Temps d'un pas d'écoulement, en secondes : la viscosité.
    pub delay: f32,
    /// Deux sources voisines posées sur du solide en créent une troisième.
    #[serde(default)]
    pub renewable: bool,
    /// Freinage de ce qui le traverse, dans [0, 1) : 0 = rien, près de 1 =
    /// presque figé.
    #[serde(default = "default_drag")]
    pub drag: f32,
}

fn default_drag() -> f32 {
    0.5
}

/// Rendu des pixels transparents d'un bloc. Append-only (§3.6) : une save
/// le cite par son nom.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize, Serialize)]
pub enum Alpha {
    /// Le bloc cache ce qu'il y a derrière.
    #[default]
    Opaque,
    /// Pixel plein ou vide (feuilles, verre) : derrière se voit par les trous.
    Mask,
    /// Semi-transparent (eau, #28), avec cette opacité dans [0, 1] : dessiné
    /// à part, après le reste.
    Blend(f32),
}

/// Les textures d'un bloc, par nom (un PNG de `assets/textures/`).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Faces {
    /// Côtés, et dessus/dessous quand ils ne sont pas précisés.
    pub side: String,
    #[serde(default)]
    pub top: Option<String>,
    #[serde(default)]
    pub bottom: Option<String>,
}

impl Faces {
    /// Les noms cités (le même peut revenir).
    fn names(&self) -> impl Iterator<Item = &String> {
        [Some(&self.side), self.top.as_ref(), self.bottom.as_ref()].into_iter().flatten()
    }
}

/// Une texture chargée : ses pixels, que la save stocke (§3.1).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Texture {
    pub name: String,
    /// Côté en pixels (carrée).
    pub size: u32,
    /// RGBA 8 bits, ligne par ligne depuis le haut.
    pub rgba: Vec<u8>,
}

/// Une façon de fabriquer l'entrée qui la porte (§3.1 : les recettes sont
/// une donnée de l'entrée produite).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Recipe {
    /// Items consommés, sans ordre (un identifier par exemplaire).
    pub inputs: Vec<String>,
    /// Exemplaires produits.
    #[serde(default = "one")]
    pub count: u32,
    /// Le bloc sur lequel la recette se fait ; absent : sans station,
    /// depuis l'inventaire.
    #[serde(default)]
    pub station: Option<String>,
}

fn yes() -> bool {
    true
}

fn one() -> u32 {
    1
}

/// Une entrée de contenu : identifier stable + kind (qui porte ses données).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct ContentEntry {
    /// Identifiant namespacé, ex. `core:air`, `core:stone`.
    pub identifier: String,
    pub kind: Kind,
    #[serde(default)]
    pub recipes: Vec<Recipe>,
    /// Variations de jauges d'un coup quand on la mange (#33, voir
    /// [`crate::survival`]) : `[("hunger", 300.0)]` pour du pain.
    #[serde(default)]
    pub eaten: Vec<(String, f32)>,
    /// Le coup porté à un mob en la tenant (#68) ; absent : celui de la
    /// main nue.
    #[serde(default)]
    pub hit: Option<Hit>,
    /// Apparence d'un item (#70) : des boîtes comme un modèle d'entité,
    /// sans parties. Vide : un cube de sa couleur. Réservé aux `Item`.
    #[serde(default)]
    pub model: Vec<ModelBox>,
    /// Textures calculées citées par `model` (#44). Réservé aux `Item`.
    #[serde(default)]
    pub generated_textures: Vec<GeneratedTexture>,
    /// Le son de chaque moment que le moteur connaît (#37).
    #[serde(default)]
    pub sounds: Sounds,
    /// Sons calculés (#37), cités par leur nom dans `sounds` de n'importe
    /// quelle entrée, l'effet `Sound` d'une règle ou l'ambiance.
    #[serde(default)]
    pub generated_sounds: Vec<GeneratedSound>,
    /// Exemplaires au plus dans une case (#87, §3.3) ; absent :
    /// [`DEFAULT_MAX_STACK`].
    #[serde(default)]
    pub max_stack: Option<u32>,
}

/// Pile maximale d'une entrée qui ne déclare pas `max_stack`.
pub const DEFAULT_MAX_STACK: u32 = 64;

/// Un nom de son par moment (#37), tous optionnels. Un nom désigne un son
/// calculé (`generated_sounds`) ou un OGG de `assets/sounds/`. Moments
/// ajoutés à la fin, comme le vocabulaire (§3.6).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct Sounds {
    /// Bloc cassé par le joueur.
    #[serde(default)]
    pub r#break: Option<String>,
    /// Bloc posé.
    #[serde(default)]
    pub place: Option<String>,
    /// Le joueur marche dessus.
    #[serde(default)]
    pub step: Option<String>,
    /// Elle frappe : un mob qui attaque, un item tenu qui touche un mob.
    #[serde(default)]
    pub hit: Option<String>,
    /// Mob touché.
    #[serde(default)]
    pub hurt: Option<String>,
    /// Mob mort.
    #[serde(default)]
    pub death: Option<String>,
    /// Mob, de temps en temps.
    #[serde(default)]
    pub idle: Option<String>,
    /// Mangée.
    #[serde(default)]
    pub eat: Option<String>,
}

impl Sounds {
    pub fn names(&self) -> impl Iterator<Item = &String> {
        [&self.r#break, &self.place, &self.step, &self.hit, &self.hurt, &self.death, &self.idle, &self.eat]
            .into_iter()
            .flatten()
    }
}

/// Un son lu dans un fichier : ses octets (OGG) tels quels, gardés dans la
/// save comme les pixels d'une texture (§3.1).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct SoundFile {
    pub name: String,
    pub bytes: Vec<u8>,
}

impl ContentEntry {
    /// Raccourci pour l'entrée la plus courante : un bloc.
    pub fn new_block(identifier: &str, solid: bool, color: [f32; 3]) -> Self {
        Self {
            identifier: identifier.to_string(),
            kind: Kind::Block(BlockData {
                solid,
                color,
                drops: None,
                rules: Vec::new(),
                storage: None,
                show_storage: true,
                texture: None,
                generated_textures: Vec::new(),
                alpha: Alpha::Opaque,
                liquid: None,
                emits_light: None,
                light_loss: 0.0,
                shape: None,
                collision: None,
                orient: Orient::Fixed,
                touching: Vec::new(),
            }),
            recipes: Vec::new(),
            eaten: Vec::new(),
            hit: None,
            model: Vec::new(),
            generated_textures: Vec::new(),
            sounds: Sounds::default(),
            generated_sounds: Vec::new(),
            max_stack: None,
        }
    }

    /// Les données de bloc, si l'entrée en est un.
    pub fn block(&self) -> Option<&BlockData> {
        match &self.kind {
            Kind::Block(data) => Some(data),
            _ => None,
        }
    }

    /// Les données d'entité, si l'entrée en est une.
    pub fn entity(&self) -> Option<&EntityData> {
        match &self.kind {
            Kind::EntityType(data) => Some(data),
            _ => None,
        }
    }
}

/// Registre append-only. L'ID d'une entrée est son index d'insertion.
#[derive(Debug, Default, Clone)]
pub struct Registry {
    entries: Vec<ContentEntry>,
    /// Textures citées par les blocs ; l'index est la couche du texture
    /// array côté rendu.
    textures: Vec<Texture>,
    /// Sons lus dans des fichiers (#37) ; les sons calculés n'y sont pas,
    /// leur définition suffit.
    sounds: Vec<SoundFile>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Construit un registre depuis une liste d'entrées en RON. L'ordre du
    /// fichier fixe les IDs (append-only : on ajoute à la fin).
    pub fn from_ron(text: &str) -> Result<Self, LoadError> {
        let entries: Vec<ContentEntry> = parse(text)?;
        let mut registry = Self::new();
        for entry in entries {
            registry.register(entry).map_err(LoadError::Registry)?;
        }
        registry.validate()?;
        Ok(registry)
    }

    /// Le registre complet tel que la save le garde (§3.10). L'ordre des
    /// entrées est celui des IDs. Pixels (en PNG) et octets des sons passent
    /// par `store`, qui les range et rend la clé citée dans le RON (#76).
    pub fn to_snapshot(&self, store: &mut dyn FnMut(&[u8]) -> String) -> String {
        let textures = self
            .textures
            .iter()
            .map(|t| SavedTexture { name: t.name.clone(), size: t.size, png: store(&encode_png(t.size, &t.rgba)) })
            .collect();
        let sounds = self.sounds.iter().map(|f| SavedSound { name: f.name.clone(), file: store(&f.bytes) }).collect();
        let snapshot = SnapshotRef { entries: &self.entries, textures, sounds };
        ron::ser::to_string(&snapshot).expect("le registre se sérialise toujours")
    }

    /// Relit un registre écrit par [`Self::to_snapshot`] ; `fetch` rend les
    /// octets d'une clé. Un élément de vocabulaire inconnu (save d'une
    /// version plus récente) est refusé.
    pub fn from_snapshot(text: &str, fetch: &mut dyn FnMut(&str) -> Result<Vec<u8>, String>) -> Result<Self, LoadError> {
        let snapshot: Snapshot = parse(text)?;
        let mut textures = Vec::with_capacity(snapshot.textures.len());
        for t in snapshot.textures {
            let fail = |reason: String| LoadError::Texture { name: t.name.clone(), reason };
            let (size, rgba) = decode_png(&fetch(&t.png).map_err(fail)?).map_err(fail)?;
            if size != t.size {
                return Err(fail(format!("{size} px au lieu de {}", t.size)));
            }
            textures.push(Texture { name: t.name, size, rgba });
        }
        let sounds = read_saved_sounds(snapshot.sounds, fetch)?;
        Self::from_parts(snapshot.entries, textures, sounds)
    }

    /// Relit un registre d'une save au format 1, octets écrits dans le RON.
    pub fn from_snapshot_v1(text: &str) -> Result<Self, LoadError> {
        let snapshot: SnapshotV1 = parse(text)?;
        Self::from_parts(snapshot.entries, snapshot.textures, snapshot.sounds)
    }

    fn from_parts(entries: Vec<ContentEntry>, textures: Vec<Texture>, sounds: Vec<SoundFile>) -> Result<Self, LoadError> {
        let mut registry = Self::new();
        for entry in entries {
            registry.register(entry).map_err(LoadError::Registry)?;
        }
        registry.textures = textures;
        registry.sounds = sounds;
        registry.validate()?;
        Ok(registry)
    }

    /// Fusionne les fichiers de contenu du jeu dans le registre d'une save
    /// (§3.10, rechargement) : les IDs existants ne bougent pas, une entrée
    /// déclarée par `content` prend sa définition, une entrée nouvelle est
    /// ajoutée, une entrée que seule la save connaît est gardée.
    pub fn merge(&mut self, content: Registry) -> Result<(), LoadError> {
        for entry in content.entries {
            match self.lookup(&entry.identifier) {
                Some(id) => self.entries[id.0 as usize] = entry,
                None => {
                    self.register(entry).map_err(LoadError::Registry)?;
                }
            }
        }
        self.validate()
    }

    /// Une référence vers une entrée inexistante, ou un réglage hors de ses
    /// bornes, est refusé au chargement, pas découvert en jeu.
    pub(crate) fn validate(&self) -> Result<(), LoadError> {
        let registry = self;
        for (_, entry) in registry.iter() {
            let block = entry.block();
            let changes = block.map_or(&[][..], |b| &b.touching).iter().chain(&entry.eaten);
            let bad_change = changes.clone().count() > MAX_CHANGES || changes.clone().any(|(_, v)| !v.is_finite());
            let bad_change = bad_change.then(|| format!("touching / eaten : {MAX_CHANGES} variations finies au plus"));
            if let Some(reason) = block
                .and_then(invalid_value)
                .or_else(|| entry.entity().and_then(EntityData::invalid))
                .or(bad_change)
                .or_else(|| entry.hit.as_ref().and_then(Hit::invalid))
                .or_else(|| invalid_item_look(entry))
                .or_else(|| entry.generated_sounds.iter().find_map(|g| g.invalid().map(|r| format!("son {} : {r}", g.name))))
            {
                return Err(LoadError::Invalid { id: entry.identifier.clone(), reason });
            }
            let drops = block.into_iter().flat_map(|b| b.drops.iter().flatten());
            let rules = block.into_iter().flat_map(|b| b.rules.iter().flat_map(Rule::references));
            let behaviors = entry.entity().into_iter().flat_map(|e| e.behaviors.iter().filter_map(|b| b.references()));
            let spawns_and_drops = entry.entity().into_iter().flat_map(|e| e.spawn.iter().flat_map(|r| &r.on).chain(&e.drops));
            let recipes = entry
                .recipes
                .iter()
                .flat_map(|r| r.inputs.iter().chain(&r.station));
            for target in drops.chain(rules).chain(behaviors).chain(spawns_and_drops).chain(recipes) {
                if registry.lookup(target).is_none() {
                    return Err(LoadError::UnknownReference {
                        from: entry.identifier.clone(),
                        to: target.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Lit dans `dir` le PNG (`<nom>.png`) de chaque texture citée par un
    /// bloc ou un modèle d'entité et garde ses pixels. Sans PNG, les pixels déjà gardés (venus
    /// d'une save) restent ; sinon erreur. Toutes doivent être carrées et
    /// de même taille (texture array). Une texture déclarée dans
    /// `generated_textures` est calculée, à la taille des autres (16 px
    /// s'il n'y en a pas).
    pub fn load_textures(&mut self, dir: &Path) -> Result<(), LoadError> {
        let mut names: Vec<String> = Vec::new();
        for (_, entry) in self.iter() {
            let block = entry.block().and_then(|b| b.texture.as_ref()).into_iter().flat_map(Faces::names);
            let item = entry.model.iter().map(|b| &b.2);
            for name in block.chain(entry.entity().into_iter().flat_map(EntityData::texture_names)).chain(item) {
                if !names.contains(name) {
                    names.push(name.clone());
                }
            }
        }
        let generated: Vec<&GeneratedTexture> = self
            .iter()
            .flat_map(|(_, e)| {
                let own = e.block().map(|b| &b.generated_textures).into_iter().chain(e.entity().map(|d| &d.generated_textures));
                own.chain([&e.generated_textures])
            })
            .flatten()
            .collect();
        let mut textures = Vec::with_capacity(names.len());
        // Calculées après les autres, quand la taille est connue : (couche, définition).
        let mut pending = Vec::new();
        for name in names {
            if let Some(def) = generated.iter().find(|g| g.name == name) {
                pending.push((textures.len(), *def));
                textures.push(Texture { name, size: 0, rgba: Vec::new() });
                continue;
            }
            let path = dir.join(format!("{name}.png"));
            let kept = self.textures.iter().find(|t| t.name == name).filter(|_| !path.exists());
            let texture = match kept {
                Some(t) => t.clone(),
                None => read_png(&path)
                    .map(|(size, rgba)| Texture { name: name.clone(), size, rgba })
                    .map_err(|reason| LoadError::Texture { name: name.clone(), reason })?,
            };
            if let Some(first) = textures.iter().find(|t| t.size != 0).filter(|t| t.size != texture.size) {
                return Err(LoadError::Texture {
                    name,
                    reason: format!("{} px, alors que {} fait {} px", texture.size, first.name, first.size),
                });
            }
            textures.push(texture);
        }
        let size = textures.iter().map(|t| t.size).find(|&s| s != 0).unwrap_or(16);
        for (layer, def) in pending {
            textures[layer] =
                texgen::paint(def, size).map_err(|reason| LoadError::Texture { name: def.name.clone(), reason })?;
        }
        self.textures = textures;
        Ok(())
    }

    /// Les noms de sons cités par une entrée (`sounds`, effet `Sound`).
    fn cited_sounds(&self) -> Vec<&String> {
        let mut names: Vec<&String> = Vec::new();
        for (_, e) in self.iter() {
            let rules = e.block().into_iter().flat_map(|b| b.rules.iter().flat_map(Rule::sounds));
            for name in e.sounds.names().chain(rules) {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        names
    }

    /// Le son calculé déclaré sous `name`, s'il y en a un.
    pub fn generated_sound(&self, name: &str) -> Option<&GeneratedSound> {
        self.iter().flat_map(|(_, e)| &e.generated_sounds).find(|g| g.name == name)
    }

    /// Lit dans `dir` l'OGG de chaque son cité qui n'est pas calculé, et
    /// garde ses octets : `<nom>.ogg`, ou ses variantes `<nom>_1.ogg`,
    /// `<nom>_2.ogg`… (le jeu en tire une au hasard). Sans fichier, les
    /// octets déjà gardés (venus d'une save) restent ; sinon erreur.
    pub fn load_sounds(&mut self, dir: &Path) -> Result<(), LoadError> {
        let mut sounds = Vec::new();
        for name in self.cited_sounds() {
            if self.generated_sound(name).is_some() {
                continue;
            }
            let found = read_sound_files(dir, name, &self.sounds);
            if found.is_empty() {
                return Err(LoadError::Sound {
                    name: name.clone(),
                    reason: format!("ni {0}.ogg ni {0}_1.ogg dans {1}", name, dir.display()),
                });
            }
            sounds.extend(found);
        }
        self.sounds = sounds;
        Ok(())
    }

    /// Les sons lus dans des fichiers ; une variante = une ligne de plus
    /// sous le même nom.
    pub fn sound_files(&self) -> &[SoundFile] {
        &self.sounds
    }

    /// Les textures chargées ; l'index est leur couche.
    pub fn textures(&self) -> &[Texture] {
        &self.textures
    }

    /// La couche de la texture `name`, si elle est chargée.
    pub fn texture_layer(&self, name: &str) -> Option<u32> {
        self.textures.iter().position(|t| t.name == name).map(|i| i as u32)
    }

    /// Ce que donne le bloc `id` quand on le casse (voir [`BlockData::drops`]),
    /// ou le mob `id` quand il meurt. Vide pour un item.
    pub fn drops(&self, id: ContentId) -> Vec<ContentId> {
        if let Some(e) = self.get(id).and_then(ContentEntry::entity) {
            return e.drops.iter().filter_map(|t| self.lookup(t)).collect();
        }
        match self.get(id).and_then(ContentEntry::block) {
            None => Vec::new(),
            Some(BlockData { drops: None, .. }) => vec![id],
            Some(BlockData { drops: Some(list), .. }) => {
                // Références validées au chargement.
                list.iter().filter_map(|t| self.lookup(t)).collect()
            }
        }
    }

    /// Ajoute une entrée et retourne son ID stable.
    ///
    /// Erreur si l'identifier existe déjà : un identifier est unique à vie
    /// (le remapper casserait les saves qui le référencent).
    pub fn register(&mut self, entry: ContentEntry) -> Result<ContentId, RegistryError> {
        if self.lookup(&entry.identifier).is_some() {
            return Err(RegistryError::DuplicateIdentifier(entry.identifier));
        }
        let id = ContentId(self.entries.len() as u32);
        self.entries.push(entry);
        Ok(id)
    }

    pub fn get(&self, id: ContentId) -> Option<&ContentEntry> {
        self.entries.get(id.0 as usize)
    }

    /// Exemplaires au plus dans une case (#87). Au moins 1 : un `Some(0)`
    /// rendrait l'entrée impossible à ranger.
    pub fn max_stack(&self, id: ContentId) -> u32 {
        self.get(id).and_then(|e| e.max_stack).unwrap_or(DEFAULT_MAX_STACK).max(1)
    }

    /// Résout un identifier vers son ID (scan linéaire : le registre est
    /// petit et le lookup par nom est rare — le hot path passe par les IDs).
    pub fn lookup(&self, identifier: &str) -> Option<ContentId> {
        self.entries
            .iter()
            .position(|e| e.identifier == identifier)
            .map(|i| ContentId(i as u32))
    }

    /// Itère les entrées avec leur ID, dans l'ordre d'insertion (= ordre des
    /// IDs, par construction append-only). Lecture seule : permet au
    /// consommateur de *découvrir* le contenu (ex. construire une hotbar de
    /// blocs solides) sans nommer quoi que ce soit en dur.
    pub fn iter(&self) -> impl Iterator<Item = (ContentId, &ContentEntry)> {
        self.entries
            .iter()
            .enumerate()
            .map(|(i, e)| (ContentId(i as u32), e))
    }
}

/// Forme du registre dans la save (format 2, #76) : pixels et octets
/// cités par clé.
#[derive(Deserialize)]
struct Snapshot {
    entries: Vec<ContentEntry>,
    textures: Vec<SavedTexture>,
    sounds: Vec<SavedSound>,
}

#[derive(Serialize)]
struct SnapshotRef<'a> {
    entries: &'a [ContentEntry],
    textures: Vec<SavedTexture>,
    sounds: Vec<SavedSound>,
}

/// Format 1 : pixels et octets écrits dans le RON, un nombre par octet.
#[derive(Deserialize)]
struct SnapshotV1 {
    entries: Vec<ContentEntry>,
    textures: Vec<Texture>,
    /// Absent dans une save d'avant #37.
    #[serde(default)]
    sounds: Vec<SoundFile>,
}

/// Une texture dans la save : ses pixels en PNG, rangés sous `png`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct SavedTexture {
    pub name: String,
    pub size: u32,
    pub png: String,
}

/// Un son fichier dans la save : ses octets rangés sous `file`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct SavedSound {
    pub name: String,
    pub file: String,
}

/// Relit les octets de sons sauvés par clé.
pub fn read_saved_sounds(
    saved: Vec<SavedSound>,
    fetch: &mut dyn FnMut(&str) -> Result<Vec<u8>, String>,
) -> Result<Vec<SoundFile>, LoadError> {
    saved
        .into_iter()
        .map(|s| match fetch(&s.file) {
            Ok(bytes) => Ok(SoundFile { name: s.name, bytes }),
            Err(reason) => Err(LoadError::Sound { name: s.name, reason }),
        })
        .collect()
}

/// Les fichiers du son `name` lus dans `dir` (`<nom>.ogg`, sinon les
/// variantes `<nom>_1.ogg`, `<nom>_2.ogg`…) ; aucun : ceux de `kept`
/// (venus d'une save). Vide si ni l'un ni l'autre.
pub fn read_sound_files(dir: &Path, name: &str, kept: &[SoundFile]) -> Vec<SoundFile> {
    let read = |file: String| std::fs::read(dir.join(file)).ok();
    let mut found: Vec<Vec<u8>> = read(format!("{name}.ogg")).into_iter().collect();
    if found.is_empty() {
        found = (1..).map_while(|i| read(format!("{name}_{i}.ogg"))).collect();
    }
    if found.is_empty() {
        return kept.iter().filter(|s| s.name == name).cloned().collect();
    }
    found.into_iter().map(|bytes| SoundFile { name: name.to_owned(), bytes }).collect()
}

#[derive(Debug, PartialEq)]
pub enum RegistryError {
    DuplicateIdentifier(String),
}

/// Échec de chargement d'un fichier de contenu.
#[derive(Debug)]
pub enum LoadError {
    /// RON invalide ou entrée mal formée (ligne:colonne dans le message).
    Parse(ron::error::SpannedError),
    Registry(RegistryError),
    /// Une entrée cite un identifier qui n'existe pas dans le registre.
    UnknownReference { from: String, to: String },
    /// PNG absent, illisible ou de mauvaise taille.
    Texture { name: String, reason: String },
    /// Son cité sans définition ni fichier.
    Sound { name: String, reason: String },
    /// Un réglage hors de ses bornes.
    Invalid { id: String, reason: String },
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Parse(err) => write!(f, "{err}"),
            Self::Registry(RegistryError::DuplicateIdentifier(id)) => {
                write!(f, "identifier en double : {id}")
            }
            Self::UnknownReference { from, to } => {
                write!(f, "{from} cite {to}, absent du registre")
            }
            Self::Texture { name, reason } => write!(f, "texture {name} : {reason}"),
            Self::Sound { name, reason } => write!(f, "son {name} : {reason}"),
            Self::Invalid { id, reason } => write!(f, "{id} : {reason}"),
        }
    }
}

/// Ce qui cloche dans les réglages d'un bloc, s'il y a quelque chose.
fn invalid_value(b: &BlockData) -> Option<String> {
    if let Alpha::Blend(o) = b.alpha
        && !(0.0..=1.0).contains(&o)
    {
        return Some(format!("opacité {o} hors de [0, 1]"));
    }
    if let Some(r) = b.emits_light
        && !(r > 0.0 && r <= MAX_LIGHT_RANGE_M)
    {
        return Some(format!("emits_light {r} hors de ]0, {MAX_LIGHT_RANGE_M}] m"));
    }
    if !(0.0..=16.0).contains(&b.light_loss) {
        return Some(format!("light_loss {} hors de [0, 16]", b.light_loss));
    }
    for (name, boxes, min) in [("shape", &b.shape, 1), ("collision", &b.collision, 0)] {
        let Some(boxes) = boxes else { continue };
        if !(min..=MAX_BOXES).contains(&boxes.len()) {
            return Some(format!("{name} : de {min} à {MAX_BOXES} boîtes, pas {}", boxes.len()));
        }
        if let Some(c) = boxes.iter().find(|c| c.invalid()) {
            return Some(format!("{name} : boîte {c:?} vide ou hors de [0, 16]"));
        }
    }
    if b.shape.is_some() && !b.solid {
        return Some("shape : un bloc à forme est solide (`collision: []` pour le traverser)".into());
    }
    let l = b.liquid?;
    if b.solid {
        Some("un liquide n'est pas solide".into())
    } else if l.spread.is_nan() || l.spread <= 0.0 || !(0.0..).contains(&l.delay) {
        Some(format!("liquide : spread {} doit être > 0 et delay {} >= 0", l.spread, l.delay))
    } else if !(0.0..1.0).contains(&l.drag) {
        Some(format!("liquide : drag {} hors de [0, 1)", l.drag))
    } else {
        None
    }
}

/// Décode le PNG carré `path` en RGBA 8 bits → (côté, pixels).
fn read_png(path: &Path) -> Result<(u32, Vec<u8>), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{} : {e}", path.display()))?;
    decode_png(&bytes)
}

/// Décode un PNG carré en RGBA 8 bits → (côté, pixels).
fn decode_png(bytes: &[u8]) -> Result<(u32, Vec<u8>), String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let mut buf = vec![0; reader.output_buffer_size().ok_or("image trop grande")?];
    let info = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    if info.width != info.height {
        return Err(format!("{} × {} px, doit être carrée", info.width, info.height));
    }
    buf.truncate(info.line_size * info.height as usize);
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => buf.chunks(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => buf.chunks(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => unreachable!("EXPAND convertit la palette en RGB(A)"),
    };
    Ok((info.width, rgba))
}

/// Encode des pixels RGBA 8 bits carrés en PNG (même entrée, mêmes octets).
fn encode_png(size: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, size, size);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().expect("en mémoire, l'écriture ne rate pas");
    writer.write_image_data(rgba).expect("pixels de la taille annoncée");
    writer.finish().expect("en mémoire, l'écriture ne rate pas");
    out
}

/// RON avec `Some` implicite : un champ optionnel s'écrit `station:
/// "core:workbench"` (comme avant qu'il soit optionnel) ou `Some(…)`.
pub(crate) fn parse<T: for<'de> Deserialize<'de>>(text: &str) -> Result<T, LoadError> {
    ron::Options::default()
        .with_default_extension(ron::extensions::Extensions::IMPLICIT_SOME)
        .from_str(text)
        .map_err(LoadError::Parse)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Écrit puis relit le registre comme la save, fichiers rangés en mémoire.
    fn roundtrip(reg: &Registry) -> Registry {
        let mut store: std::collections::HashMap<String, Vec<u8>> = std::collections::HashMap::new();
        let text = reg.to_snapshot(&mut |bytes| {
            let key = store.len().to_string();
            store.insert(key.clone(), bytes.to_vec());
            key
        });
        Registry::from_snapshot(&text, &mut |key| store.get(key).cloned().ok_or_else(|| format!("{key} absent"))).unwrap()
    }

    #[test]
    fn a_save_at_format_1_is_still_read() {
        // Octets écrits dans le RON, un nombre par octet (avant #76).
        let text = r#"(entries: [(identifier: "t:air", kind: Block((solid: false, color: (0.0, 0.0, 0.0))))],
            textures: [(name: "x", size: 1, rgba: [1, 2, 3, 255])],
            sounds: [(name: "s", bytes: [7, 8])])"#;
        let reg = Registry::from_snapshot_v1(text).unwrap();
        assert_eq!(reg.textures()[0].rgba, vec![1, 2, 3, 255]);
        assert_eq!(reg.sound_files()[0].bytes, vec![7, 8]);
        // Réécrit au format 2, il revient identique.
        let back = roundtrip(&reg);
        assert_eq!(back.textures(), reg.textures());
        assert_eq!(back.sound_files(), reg.sound_files());
    }

    #[test]
    fn shipped_content_file_loads() {
        // Le fichier livré avec le jeu : un RON cassé doit casser les tests,
        // pas le démarrage.
        let mut reg = Registry::from_ron(include_str!("../../../assets/content/core.ron")).unwrap();
        // Tous ses sons sont dans `assets/sounds/`.
        reg.load_sounds(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/sounds")).unwrap();
        assert!(reg.sound_files().len() > 30);
        let air = reg.lookup("core:air").expect("core:air");
        assert_eq!(air, ContentId(0));
        assert!(!reg.get(air).unwrap().block().unwrap().solid);
        assert!(reg.lookup("core:grass").is_some() && reg.lookup("core:stone").is_some());
    }

    #[test]
    fn sounds_are_computed_or_read_from_a_file_kept_in_the_save() {
        let ron = r#"[(identifier: "t:air", kind: Block((solid: false, color: (0.0, 0.0, 0.0)))),
            (identifier: "t:stone", kind: Block((solid: true, color: (0.5, 0.5, 0.5),
                rules: [(on: Used, then: [Sound("click")])])),
                sounds: (break: "crack", step: "tap"),
                generated_sounds: [(name: "crack", wave: Noise, from: 2000.0, duration: 0.2)])]"#;
        let mut reg = Registry::from_ron(ron).unwrap();
        let dir = std::env::temp_dir().join(format!("voxel_sounds_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // « tap » et « click » ne sont pas calculés : des fichiers manquent.
        let err = reg.load_sounds(&dir).unwrap_err();
        assert!(matches!(&err, LoadError::Sound { .. }), "{err}");
        std::fs::write(dir.join("tap.ogg"), [1, 2]).unwrap();
        // Des variantes : `click_1`, `click_2` ; `click_4` sans `click_3`
        // n'est pas lue.
        for (i, b) in [(1, 3), (2, 4), (4, 5)] {
            std::fs::write(dir.join(format!("click_{i}.ogg")), [b]).unwrap();
        }
        reg.load_sounds(&dir).unwrap();
        assert!(reg.generated_sound("crack").is_some());
        let names: Vec<_> = reg.sound_files().iter().map(|s| (s.name.as_str(), s.bytes.clone())).collect();
        assert_eq!(names, [("tap", vec![1, 2]), ("click", vec![3]), ("click", vec![4])]);
        // La save garde les octets : relue sans les fichiers, elle a ses sons.
        let mut again = roundtrip(&reg);
        std::fs::remove_dir_all(&dir).unwrap();
        again.load_sounds(&dir).unwrap();
        assert_eq!(again.sound_files(), reg.sound_files());
        // Un son calculé hors de ses bornes est refusé au chargement.
        assert!(Registry::from_ron(&ron.replace("duration: 0.2", "duration: 60.0")).is_err());
    }

    #[test]
    fn shipped_textures_load_and_get_layers() {
        let mut reg = Registry::from_ron(include_str!("../../../assets/content/core.ron")).unwrap();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/textures");
        reg.load_textures(&dir).unwrap();
        let grass = reg.get(reg.lookup("core:grass").unwrap()).unwrap().block().unwrap();
        let faces = grass.texture.as_ref().unwrap();
        let top = reg.texture_layer(faces.top.as_ref().unwrap()).unwrap();
        assert_ne!(top, reg.texture_layer(&faces.side).unwrap());
        let t = &reg.textures()[top as usize];
        assert_eq!(t.rgba.len(), (t.size * t.size * 4) as usize);
    }

    /// Les jauges d'un mob et le coup d'un item (#68) passent par la save.
    #[test]
    fn shipped_content_round_trips_through_a_snapshot_and_a_bad_hit_is_refused() {
        let reg = Registry::from_ron(include_str!("../../../assets/content/core.ron")).unwrap();
        let back = roundtrip(&reg);
        assert_eq!(back.iter().map(|(_, e)| e).collect::<Vec<_>>(), reg.iter().map(|(_, e)| e).collect::<Vec<_>>());
        let pig = back.get(back.lookup("core:pig").unwrap()).unwrap().entity().unwrap();
        assert_eq!(pig.vitals.index("health"), Some(0));
        let bad = r#"[(identifier: "a:air", kind: Block((solid: false, color: (0.0, 0.0, 0.0)))),
            (identifier: "a:sword", kind: Item, hit: (change: [("health", -1.0)], push: -2.0))]"#;
        assert!(Registry::from_ron(bad).is_err(), "recul négatif");
        let bad = r#"[(identifier: "a:air", kind: Block((solid: false, color: (0.0, 0.0, 0.0)))),
            (identifier: "a:pig", kind: EntityType((size: (0.9, 0.9), model: [(name: "b", boxes: [((0, 0, 0), (1, 1, 1), "t")])],
                drops: ["a:nothing"])))]"#;
        assert!(Registry::from_ron(bad).is_err(), "drop inconnu");
        // Apparence d'item (#70) : réservée aux Item, boîtes valides.
        let item = |kind: &str, model: &str| {
            Registry::from_ron(&format!(
                r#"[(identifier: "a:air", kind: Block((solid: false, color: (0.0, 0.0, 0.0)))),
                    (identifier: "a:x", kind: {kind}, model: [{model}])]"#
            ))
        };
        assert!(item("Item", r#"((0, 0, 0), (2, 1, 1), "t")"#).is_ok());
        assert!(item("Item", r#"((0, 0, 0), (0, 1, 1), "t")"#).is_err(), "boîte vide");
        assert!(item("Block((solid: true, color: (1.0, 1.0, 1.0)))", r#"((0, 0, 0), (2, 1, 1), "t")"#).is_err(), "bloc");
    }

    #[test]
    fn snapshot_round_trips_and_merge_keeps_save_ids() {
        // La save : a, b (b n'existe que dans la save), pixels de b gardés.
        let mut save = Registry::from_ron(
            r#"[
                (identifier: "a:air", kind: Block((solid: false, color: (0.0, 0.0, 0.0)))),
                (identifier: "a:gen", kind: Block((solid: true, color: (1.0, 1.0, 1.0), texture: Some((side: "gen"))))),
            ]"#,
        )
        .unwrap();
        save.textures.push(Texture { name: "gen".into(), size: 1, rgba: vec![1, 2, 3, 4] });
        let mut save = roundtrip(&save);
        assert_eq!(save.textures()[0].rgba, vec![1, 2, 3, 4]);

        // Le jeu a évolué : `a:stone` en tête de fichier, `a:air` redéfini.
        let content = Registry::from_ron(
            r#"[
                (identifier: "a:stone", kind: Block((solid: true, color: (0.5, 0.5, 0.5)))),
                (identifier: "a:air", kind: Block((solid: false, color: (0.1, 0.1, 0.1)))),
            ]"#,
        )
        .unwrap();
        save.merge(content).unwrap();
        assert_eq!(save.lookup("a:air"), Some(ContentId(0)), "ID de la save");
        assert_eq!(save.lookup("a:gen"), Some(ContentId(1)), "entrée de la save seule gardée");
        assert_eq!(save.lookup("a:stone"), Some(ContentId(2)), "nouvelle entrée à la fin");
        assert_eq!(save.get(ContentId(0)).unwrap().block().unwrap().color, [0.1; 3], "définition du jeu");

        // Pas de PNG pour `gen` : les pixels de la save restent.
        save.load_textures(Path::new("/nonexistent")).unwrap();
        assert_eq!(save.texture_layer("gen"), Some(0));
    }

    #[test]
    fn snapshot_with_unknown_vocabulary_is_refused() {
        let text = r#"(entries: [(identifier: "a:x", kind: Block((solid: true, color: (1.0, 1.0, 1.0),
            rules: [(on: Ticked, then: [])])))], textures: [])"#;
        assert!(Registry::from_snapshot(text, &mut |_| Err(String::new())).is_err());
    }

    #[test]
    fn missing_texture_is_refused_at_load() {
        let mut reg = Registry::from_ron(
            r#"[(identifier: "a:x", kind: Block((solid: true, color: (1.0, 1.0, 1.0), texture: Some((side: "nope")))))]"#,
        )
        .unwrap();
        let err = reg.load_textures(Path::new("/nonexistent")).unwrap_err();
        assert!(matches!(&err, LoadError::Texture { name, .. } if name == "nope"), "{err}");
    }

    #[test]
    fn drops_default_to_self_and_can_be_empty_or_other() {
        let reg = Registry::from_ron(
            r#"[
                (identifier: "a:dirt",  kind: Block((solid: true, color: (1.0, 1.0, 1.0)))),
                (identifier: "a:grass", kind: Block((solid: true, color: (1.0, 1.0, 1.0), drops: Some(["a:dirt"])))),
                (identifier: "a:glass", kind: Block((solid: true, color: (1.0, 1.0, 1.0), drops: Some([])))),
                (identifier: "a:gem",   kind: Item),
            ]"#,
        )
        .unwrap();
        let id = |s| reg.lookup(s).unwrap();
        assert_eq!(reg.drops(id("a:dirt")), vec![id("a:dirt")]);
        assert_eq!(reg.drops(id("a:grass")), vec![id("a:dirt")]);
        assert!(reg.drops(id("a:glass")).is_empty());
        assert!(reg.drops(id("a:gem")).is_empty()); // pas un bloc
    }

    #[test]
    fn ron_order_gives_ids_and_errors_are_reported() {
        let reg = Registry::from_ron(
            r#"[
                (identifier: "a:x", kind: Block((solid: true, color: (1.0, 0.0, 0.0)))),
                (identifier: "a:y", kind: Item),
            ]"#,
        )
        .unwrap();
        assert_eq!(reg.lookup("a:y"), Some(ContentId(1)));
        assert_eq!(reg.get(ContentId(0)).unwrap().block().unwrap().color, [1.0, 0.0, 0.0]);

        let dup = Registry::from_ron(r#"[(identifier: "a:x", kind: Item), (identifier: "a:x", kind: Item)]"#);
        assert!(matches!(dup, Err(LoadError::Registry(RegistryError::DuplicateIdentifier(_)))));

        let dangling = Registry::from_ron(
            r#"[(identifier: "a:x", kind: Block((solid: true, color: (1.0, 0.0, 0.0), drops: Some(["a:nope"]))))]"#,
        );
        assert!(matches!(dangling, Err(LoadError::UnknownReference { .. })));

        // Champ manquant (`solid`) : erreur de parse avec position.
        let bad = Registry::from_ron(r#"[(identifier: "a:x", kind: Block((color: (1.0, 0.0, 0.0))))]"#);
        let msg = bad.unwrap_err().to_string();
        assert!(msg.contains("solid"), "{msg}");
    }

    #[test]
    fn ids_follow_insertion_order() {
        let mut reg = Registry::new();
        let air = reg.register(ContentEntry::new_block("core:air", false, [1.0; 3])).unwrap();
        let stone = reg.register(ContentEntry::new_block("core:stone", true, [1.0; 3])).unwrap();
        assert_eq!(air, ContentId(0));
        assert_eq!(stone, ContentId(1));
    }

    #[test]
    fn ids_are_stable_after_appends() {
        let mut reg = Registry::new();
        let stone = reg.register(ContentEntry::new_block("core:stone", true, [1.0; 3])).unwrap();
        // On ajoute d'autres entrées : l'ID et la def de stone ne bougent pas.
        for i in 0..100 {
            reg.register(ContentEntry::new_block(&format!("core:gen_{i}"), true, [1.0; 3])).unwrap();
        }
        assert_eq!(reg.lookup("core:stone"), Some(stone));
        assert_eq!(reg.get(stone).unwrap().identifier, "core:stone");
    }

    #[test]
    fn duplicate_identifier_is_rejected() {
        let mut reg = Registry::new();
        reg.register(ContentEntry::new_block("core:stone", true, [1.0; 3])).unwrap();
        let err = reg.register(ContentEntry::new_block("core:stone", true, [1.0; 3])).unwrap_err();
        assert_eq!(
            err,
            RegistryError::DuplicateIdentifier("core:stone".to_string())
        );
    }

    #[test]
    fn iter_yields_ids_in_insertion_order() {
        let mut reg = Registry::new();
        let air = reg.register(ContentEntry::new_block("core:air", false, [1.0; 3])).unwrap();
        let stone = reg.register(ContentEntry::new_block("core:stone", true, [1.0; 3])).unwrap();
        let ids: Vec<ContentId> = reg.iter().map(|(id, _)| id).collect();
        assert_eq!(ids, vec![air, stone]);
        // Le cas d'usage : découvrir les blocs solides sans les nommer.
        let solids: Vec<ContentId> = reg
            .iter()
            .filter(|(_, e)| e.block().is_some_and(|b| b.solid))
            .map(|(id, _)| id)
            .collect();
        assert_eq!(solids, vec![stone]);
    }

    #[test]
    fn lookup_missing_returns_none() {
        let reg = Registry::new();
        assert_eq!(reg.lookup("core:nope"), None);
        assert_eq!(reg.get(ContentId(42)), None);
    }

    #[test]
    fn liquid_and_blend_settings_out_of_bounds_are_refused() {
        let load = |block: &str| Registry::from_ron(&format!(r#"[(identifier: "t:x", kind: Block(({block})))]"#));
        assert!(load("solid: false, color: (0.0, 0.0, 1.0), alpha: Blend(0.6), liquid: Some((spread: 7.0, delay: 0.25))").is_ok());
        for bad in [
            "solid: true, color: (0.0, 0.0, 1.0), liquid: Some((spread: 7.0, delay: 0.25))",
            "solid: false, color: (0.0, 0.0, 1.0), liquid: Some((spread: 0.0, delay: 0.25))",
            "solid: false, color: (0.0, 0.0, 1.0), liquid: Some((spread: 7.0, delay: -1.0))",
            "solid: false, color: (0.0, 0.0, 1.0), liquid: Some((spread: 7.0, delay: 0.25, drag: 1.0))",
            "solid: false, color: (0.0, 0.0, 1.0), alpha: Blend(1.5)",
        ] {
            assert!(matches!(load(bad), Err(LoadError::Invalid { .. })), "{bad}");
        }
    }
}
