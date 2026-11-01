//! Sons calculés (#37, §3.1) : une entrée déclare une forme d'onde, une
//! hauteur de départ et d'arrivée, une durée et une graine ; le moteur en
//! tire les échantillons. C'est ce qu'écrit une IA (quelques nombres, pas
//! un fichier audio), comme les textures calculées ([`crate::texgen`]).
//!
//! Déterministe : même graine → mêmes échantillons, sur toute machine
//! (hash entier, pas de générateur aléatoire de la plateforme).

use serde::{Deserialize, Serialize};

use crate::worldgen::hash64;

/// Fréquence d'échantillonnage des sons calculés, en Hz.
pub const SAMPLE_RATE: u32 = 22_050;

/// Durée maximale d'un son calculé, en secondes.
const MAX_DURATION_S: f32 = 10.0;

/// Un son calculé, cité par son `name` (dans `sounds` d'une entrée, l'effet
/// `Sound` d'une règle ou l'ambiance).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct GeneratedSound {
    pub name: String,
    pub wave: Wave,
    /// Hauteur au départ, en Hz. Pour `Noise`, la coupure du filtre : plus
    /// bas, plus sourd.
    pub from: f32,
    /// Hauteur à la fin, en Hz ; absent : `from` tout du long.
    #[serde(default)]
    pub to: Option<f32>,
    /// En secondes.
    pub duration: f32,
    /// Montée du volume au début, en secondes.
    #[serde(default)]
    pub attack: f32,
    /// Descente du volume à la fin, en secondes ; absent : tout ce qui
    /// suit l'attaque (un choc qui s'éteint). `Some(0.0)` : volume plein
    /// jusqu'au bout (un son d'ambiance qui boucle).
    #[serde(default)]
    pub release: Option<f32>,
    /// Volume du point le plus fort, dans [0, 1].
    #[serde(default = "one")]
    pub volume: f32,
    /// Hauteur qui ondule : (fois par seconde, part de la hauteur dans
    /// [0, 1]). Un grognement plutôt qu'un bip.
    #[serde(default)]
    pub vibrato: (f32, f32),
    #[serde(default)]
    pub seed: u32,
}

fn one() -> f32 {
    1.0
}

/// Les formes d'onde connues du moteur. Append-only comme le vocabulaire
/// des règles (§3.6) : une save cite une forme par son nom.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
pub enum Wave {
    /// Pure, douce.
    Sine,
    /// Creuse, façon console ancienne.
    Square,
    /// Riche, râpeuse (voix, grognement).
    Saw,
    /// Bruit filtré (casse, pas, vent).
    Noise,
}

impl GeneratedSound {
    /// La raison du refus si une valeur sort de ses bornes.
    pub fn invalid(&self) -> Option<String> {
        let hz = |f: f32| (20.0..=20_000.0).contains(&f);
        if !hz(self.from) || self.to.is_some_and(|t| !hz(t)) {
            return Some(format!("hauteur hors de [20, 20000] Hz : {} → {:?}", self.from, self.to));
        }
        if !(self.duration > 0.0 && self.duration <= MAX_DURATION_S) {
            return Some(format!("durée {} hors de ]0, {MAX_DURATION_S}] s", self.duration));
        }
        if !(0.0..=self.duration).contains(&self.attack) || self.release.is_some_and(|r| !(0.0..=self.duration).contains(&r)) {
            return Some(format!("attaque {} ou descente {:?} hors de [0, durée]", self.attack, self.release));
        }
        if !(0.0..=1.0).contains(&self.volume) {
            return Some(format!("volume {} hors de [0, 1]", self.volume));
        }
        if !(0.0..=50.0).contains(&self.vibrato.0) || !(0.0..=1.0).contains(&self.vibrato.1) {
            return Some(format!("vibrato {:?} hors de ([0, 50], [0, 1])", self.vibrato));
        }
        None
    }
}

/// Les échantillons de `def`, mono, dans [-1, 1], à [`SAMPLE_RATE`].
/// Erreur si une valeur sort de ses bornes.
pub fn render(def: &GeneratedSound) -> Result<Vec<f32>, String> {
    if let Some(reason) = def.invalid() {
        return Err(reason);
    }
    let rate = SAMPLE_RATE as f32;
    let n = (def.duration * rate).round().max(1.0) as usize;
    let seed = u64::from(def.seed);
    let noise = |i: u64| (hash64(seed.wrapping_mul(0x1_0000_01B3) ^ i) >> 40) as f32 / (1u64 << 23) as f32 - 1.0;
    let (from, to) = (def.from, def.to.unwrap_or(def.from));
    let release = def.release.unwrap_or(def.duration - def.attack);
    let mut phase = 0.0_f32;
    let mut low = 0.0_f32;
    let mut out: Vec<f32> = (0..n)
        .map(|i| {
            let t = i as f32 / rate;
            let k = t / def.duration;
            // Glissement géométrique : on entend les rapports de hauteur.
            let wobble = 1.0 + def.vibrato.1 * (std::f32::consts::TAU * def.vibrato.0 * t).sin();
            let f = (from * (to / from).powf(k) * wobble).min(rate / 2.0);
            phase = (phase + f / rate).fract();
            let raw = match def.wave {
                Wave::Sine => (std::f32::consts::TAU * phase).sin(),
                Wave::Square => if phase < 0.5 { 1.0 } else { -1.0 },
                Wave::Saw => 2.0 * phase - 1.0,
                Wave::Noise => {
                    // Filtre passe-bas à un pôle : garde le grave sous `f`.
                    let a = 1.0 - (-std::f32::consts::TAU * f / rate).exp();
                    low += a * (noise(i as u64) - low);
                    low
                }
            };
            let up = if def.attack > 0.0 { (t / def.attack).min(1.0) } else { 1.0 };
            let left = def.duration - t;
            let down = if release > 0.0 { (left / release).min(1.0).powi(2) } else { 1.0 };
            raw * up * down
        })
        .collect();
    // Le point le plus fort à `volume` : un bruit très filtré reste audible.
    let peak = out.iter().fold(0.0_f32, |m, s| m.max(s.abs()));
    if peak > 0.0 {
        out.iter_mut().for_each(|s| *s *= def.volume / peak);
    }
    Ok(out)
}

/// `samples` en fichier WAV (PCM 16 bits, mono), ce que lit le lecteur
/// audio du jeu.
pub fn wav(samples: &[f32]) -> Vec<u8> {
    let data = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // taille du bloc fmt
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes()); // octets par seconde
    out.extend_from_slice(&2u16.to_le_bytes()); // octets par échantillon
    out.extend_from_slice(&16u16.to_le_bytes()); // bits par échantillon
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&((s.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16).to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sound(wave: Wave) -> GeneratedSound {
        GeneratedSound {
            name: "s".into(),
            wave,
            from: 440.0,
            to: None,
            duration: 0.5,
            attack: 0.0,
            release: Some(0.0),
            volume: 0.5,
            vibrato: (0.0, 0.0),
            seed: 0,
        }
    }

    /// Nombre de passages par zéro en montant : la hauteur, en gros.
    fn crossings(s: &[f32]) -> usize {
        s.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count()
    }

    #[test]
    fn a_tone_has_its_pitch_length_and_volume() {
        let s = render(&sound(Wave::Sine)).unwrap();
        assert_eq!(s.len(), SAMPLE_RATE as usize / 2);
        // 440 Hz pendant 0,5 s : 220 périodes.
        assert!((219..=221).contains(&crossings(&s)), "{}", crossings(&s));
        let peak = s.iter().fold(0.0_f32, |m, v| m.max(v.abs()));
        assert!((peak - 0.5).abs() < 1e-4, "{peak}");
    }

    #[test]
    fn a_slide_goes_from_one_pitch_to_the_other_and_fades_out() {
        let mut def = sound(Wave::Square);
        def.to = Some(110.0);
        def.release = None;
        let s = render(&def).unwrap();
        let (first, last) = s.split_at(s.len() / 2);
        // 440 → 220 Hz puis 220 → 110 Hz : deux fois plus de périodes.
        assert!(2 * crossings(first) > 3 * crossings(last), "{} {}", crossings(first), crossings(last));
        assert!(s[s.len() - 1].abs() < 0.01, "s'éteint à la fin");
    }

    #[test]
    fn noise_is_the_same_for_a_seed_and_differs_between_seeds() {
        let mut def = sound(Wave::Noise);
        let a = render(&def).unwrap();
        assert_eq!(a, render(&def).unwrap());
        def.seed = 1;
        assert_ne!(a, render(&def).unwrap());
    }

    #[test]
    fn bad_values_are_refused() {
        for change in [
            (|d: &mut GeneratedSound| d.from = 5.0) as fn(&mut GeneratedSound),
            |d| d.duration = 0.0,
            |d| d.duration = 11.0,
            |d| d.attack = 1.0,
            |d| d.volume = 2.0,
            |d| d.vibrato = (5.0, 3.0),
        ] {
            let mut def = sound(Wave::Saw);
            change(&mut def);
            assert!(render(&def).is_err(), "{def:?}");
        }
    }

    #[test]
    fn wav_has_a_header_and_two_bytes_per_sample() {
        let bytes = wav(&[0.0, 1.0, -1.0]);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(bytes.len(), 44 + 6);
        assert_eq!(i16::from_le_bytes([bytes[46], bytes[47]]), i16::MAX);
    }
}
