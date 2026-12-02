//! Réglages de la machine (#42) : `settings.ron` à côté de l'exécutable,
//! jamais dans la save (comme les effets, design doc §3.10). Changés dans le
//! menu principal, lus par le regard (`player`), le streaming et les effets.

use bevy::prelude::*;
use serde::{Deserialize, Serialize};

use crate::base_dir;

/// Distance de vue la plus courte : simulation et apparition des mobs en
/// dépendent (`streaming.rs`) et ne bougent pas avec un réglage, pour que le
/// monde évolue pareil sur toute machine (§2, déterminisme).
pub const VIEW_MIN_M: f32 = 96.0;
/// La plus longue : 7 fois plus de chunks qu'à 96 m. Au-delà, il faudra des
/// chunks lointains moins détaillés (#24).
pub const VIEW_MAX_M: f32 = 256.0;
pub const VIEW_STEP_M: f32 = 32.0;
pub const SENSITIVITY_MIN: f32 = 0.25;
pub const SENSITIVITY_MAX: f32 = 4.0;
pub const SENSITIVITY_STEP: f32 = 0.25;

#[derive(Resource, Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// Multiplie la sensibilité de base de la souris.
    pub mouse_sensitivity: f32,
    /// Rayon de la zone chargée et affichée, en mètres.
    pub view_distance_m: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self { mouse_sensitivity: 1.0, view_distance_m: VIEW_MIN_M }
    }
}

impl Settings {
    fn path() -> std::path::PathBuf {
        base_dir().join("settings.ron")
    }

    /// Les réglages du fichier, ramenés dans leurs bornes. Absent ou
    /// illisible : ceux par défaut (un fichier abîmé ne bloque pas le jeu).
    pub fn load() -> Self {
        let read = std::fs::read_to_string(Self::path()).map_err(|e| e.to_string());
        let settings = read.and_then(|text| ron::from_str::<Settings>(&text).map_err(|e| e.to_string()));
        match settings {
            Ok(s) => s.clamped(),
            Err(err) => {
                if Self::path().exists() {
                    warn!("{} illisible, réglages par défaut : {err}", Self::path().display());
                }
                Self::default()
            }
        }
    }

    pub fn save(&self) {
        let text = ron::ser::to_string_pretty(self, Default::default()).expect("réglages sérialisables");
        if let Err(err) = std::fs::write(Self::path(), text) {
            error!("réglages non sauvés : {err}");
        }
    }

    pub fn clamped(self) -> Self {
        let step = |v: f32, s: f32| (v / s).round() * s;
        Self {
            mouse_sensitivity: step(self.mouse_sensitivity, SENSITIVITY_STEP).clamp(SENSITIVITY_MIN, SENSITIVITY_MAX),
            view_distance_m: step(self.view_distance_m, VIEW_STEP_M).clamp(VIEW_MIN_M, VIEW_MAX_M),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_stay_in_their_bounds() {
        let s = Settings { mouse_sensitivity: 99.0, view_distance_m: 10.0 }.clamped();
        assert_eq!(s, Settings { mouse_sensitivity: SENSITIVITY_MAX, view_distance_m: VIEW_MIN_M });
        let s = Settings { mouse_sensitivity: 1.1, view_distance_m: 130.0 }.clamped();
        assert_eq!(s, Settings { mouse_sensitivity: 1.0, view_distance_m: 128.0 });
        let text = "(view_distance_m: 160.0)";
        assert_eq!(ron::from_str::<Settings>(text).unwrap().mouse_sensitivity, 1.0, "champ absent : défaut");
    }
}
