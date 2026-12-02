//! Ambiance sonore (#37, design doc §3.10) : des sons en boucle, chacun
//! joué tant que ses conditions sont vraies pour le joueur. Les conditions
//! sont celles des règles de jauges ([`crate::survival::Condition`]) : le
//! vent dehors le jour, un grondement sous terre (`SkyLight`), un bruit
//! sourd la tête sous l'eau. Rien n'est codé pour un son précis.

use serde::{Deserialize, Serialize};

use std::path::Path;

use crate::registry::{parse, read_sound_files, SoundFile};
use crate::soundgen::GeneratedSound;
use crate::survival::{Condition, Survival, MAX_PER_RULE};

/// Le contenu de `assets/content/ambience.ron`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct Ambience {
    /// Sons calculés que citent les boucles (en plus de ceux du registre).
    #[serde(default)]
    pub generated_sounds: Vec<GeneratedSound>,
    #[serde(default)]
    pub loops: Vec<Loop>,
    /// Les OGG cités par les boucles, gardés par la save (§3.10, #76) :
    /// remplis par [`Self::load_sounds`], pas écrits dans `ambience.ron`.
    #[serde(skip)]
    pub files: Vec<SoundFile>,
}

/// Un son qui boucle tant que toutes les conditions de `when` sont vraies.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Loop {
    /// Un son calculé ou un OGG de `assets/sounds/`.
    pub sound: String,
    #[serde(default)]
    pub when: Vec<Condition>,
    /// Dans [0, 1].
    #[serde(default = "one")]
    pub volume: f32,
}

fn one() -> f32 {
    1.0
}

impl Ambience {
    /// Lit `ambience.ron` ; les conditions citent les jauges de `survival`.
    pub fn from_ron(text: &str, survival: &Survival) -> Result<Self, String> {
        let a: Self = parse(text).map_err(|e| e.to_string())?;
        a.invalid(survival).map_or(Ok(a), |reason| Err(format!("ambience : {reason}")))
    }

    fn invalid(&self, survival: &Survival) -> Option<String> {
        if let Some(g) = self.generated_sounds.iter().find_map(|g| g.invalid().map(|r| format!("son {} : {r}", g.name))) {
            return Some(g);
        }
        self.loops.iter().find_map(|l| {
            if !(0.0..=1.0).contains(&l.volume) {
                Some(format!("{} : volume {} hors de [0, 1]", l.sound, l.volume))
            } else if l.when.len() > MAX_PER_RULE {
                Some(format!("{} : {MAX_PER_RULE} conditions au plus", l.sound))
            } else {
                survival.invalid_conditions(&l.when).map(|r| format!("{} : {r}", l.sound))
            }
        })
    }

    /// Lit dans `dir` les OGG cités par les boucles (hors sons calculés) ;
    /// un fichier absent du jeu est repris de `kept` (la save). Un son
    /// introuvable est laissé de côté : il peut venir du registre.
    pub fn load_sounds(&mut self, dir: &Path, kept: &[SoundFile]) {
        let mut files: Vec<SoundFile> = Vec::new();
        for l in &self.loops {
            if self.generated_sound(&l.sound).is_none() && !files.iter().any(|f| f.name == l.sound) {
                files.extend(read_sound_files(dir, &l.sound, kept));
            }
        }
        self.files = files;
    }

    /// Le son calculé déclaré ici sous `name`.
    pub fn generated_sound(&self, name: &str) -> Option<&GeneratedSound> {
        self.generated_sounds.iter().find(|g| g.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn survival() -> Survival {
        Survival::from_ron(r#"(gauges: [(name: "health", max: 20.0)], rules: [])"#).unwrap()
    }

    #[test]
    fn loops_read_their_conditions_and_bad_ones_are_refused() {
        let text = r#"(
            generated_sounds: [(name: "wind", wave: Noise, from: 400.0, duration: 4.0, release: 0.0)],
            loops: [(sound: "wind", when: [SkyLight((0.5, 1.0)), Not(Gauge("health", (0.0, 5.0)))], volume: 0.4)],
        )"#;
        let a = Ambience::from_ron(text, &survival()).unwrap();
        assert_eq!(a.loops[0].when.len(), 2);
        assert!(a.generated_sound("wind").is_some());
        assert!(Ambience::from_ron(&text.replace("health", "mana"), &survival()).is_err(), "jauge inconnue");
        assert!(Ambience::from_ron(&text.replace("0.4", "2.0"), &survival()).is_err(), "volume");
        assert!(Ambience::from_ron(&text.replace("4.0", "40.0"), &survival()).is_err(), "son trop long");
    }

    #[test]
    fn the_game_ambience_file_is_valid() {
        let s = Survival::from_ron(include_str!("../../../assets/content/survival.ron")).unwrap();
        Ambience::from_ron(include_str!("../../../assets/content/ambience.ron"), &s).unwrap();
    }
}
