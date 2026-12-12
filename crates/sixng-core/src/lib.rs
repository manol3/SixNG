//! sixng-core: GTA VI (RPF9, Xbox Series) asset extraction core.
pub mod alembic;
pub mod anim;
pub mod animscenes;
pub mod movenet;
pub mod atomic;
pub mod fragphys;
pub mod cutscene;
pub mod cutscene_events;
pub mod audio;
pub mod audiodata;
pub mod audiometa;
pub mod speechmeta;
pub mod radio;
pub mod dialogue;
pub mod dispatch;
pub mod scriptcode;
pub mod scriptdoc;
pub mod wardrobe;
pub mod bounds;
pub mod carparks;
pub mod classify;
pub mod coverpoints;
pub mod elevators;
pub mod navmesh;
pub mod occluders;
pub mod lights;
pub mod partskin;
pub mod clothskin;
pub mod pedtint;
pub mod paths;
pub mod popzones;
pub mod probes;
pub mod pavement;
pub mod pedschedules;
pub mod outfit;
pub mod obscura;
pub mod obscura_bake; // OBSCURA patch C
pub mod peddeco;
pub mod tattooproj;
pub mod pedlook;
pub mod shops;
pub mod packparts;
pub mod pedset;
pub mod pedpose;
pub mod pedskel;
pub mod bodyshape;
pub mod headskin;
pub mod skinoverlay;
pub mod skinspec;
pub mod batches;
pub mod drawable;
pub mod export;
pub mod fabric;
pub mod furlink;
pub mod hairexport;
pub mod hairgen;
pub mod hairlight;
pub mod hairlink;
pub mod hairsets;
pub mod hairsim;
pub mod hairtables;
pub mod hairtone;
pub mod game;
pub mod gltf;
pub mod obj;
pub mod groom;
pub mod cloth;
pub mod clothsim;
pub mod text;
pub mod gamenames;
pub mod gameshapes;
pub mod texusers;
pub mod facecontrols;
pub mod facegraph;
pub mod jawkeys;
pub mod headdelta;
pub mod meta7a;
pub mod names;
pub mod material;
pub mod matlib;
pub mod gfx10;
pub mod resource;
pub mod rawtex;
pub mod texture;
pub mod ttpf;
pub mod bc1pack;
pub mod bc3pack;
pub mod bc45pack;
pub mod bc6h;
pub mod bc6pack;
pub mod bc7pack;
pub mod gaps;
pub mod lodlinks;
pub mod bink;
pub mod interiorents;
pub mod interior_export;
pub mod pso;
pub mod rbf;
pub mod uiflow;
pub mod gfx;
pub mod gfxfont;
pub mod fontmetrics;
pub mod heightmap;
pub mod ptfx;
pub mod vehexport;
pub mod vehlivery;
pub mod vehicles;
pub mod vehstickers;
pub mod vehcolour;
pub mod vehlights;
pub mod vehplates;
pub mod weapon;
pub mod weaponexport;
pub mod rpf9;
pub mod recordings;
pub mod rpf9toc;
pub mod gamecipher;
pub mod gameexe;
pub mod scan;
pub mod scenarios;
pub mod sectorgrid;
pub mod storyflow;
pub mod storylayouts;
pub mod shaderfx;
pub mod sps;
pub mod surface;
pub mod timecycle;
pub mod daylight;
pub mod water;
pub mod waterdata;
pub mod world;
pub mod world_env;

pub const INDEX_VERSION: &str = "8";

/// Per-user settings folder for SixNG: `%APPDATA%\SixNG` on Windows,
/// `~/Library/Application Support/SixNG` on macOS, `$XDG_CONFIG_HOME/SixNG`
/// (or `~/.config/SixNG`) elsewhere.
pub fn user_settings_dir() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    let env = |k| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let base = if cfg!(windows) {
        env("APPDATA")?
    } else if cfg!(target_os = "macos") {
        env("HOME")?.join("Library/Application Support")
    } else {
        env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config")))?
    };
    Some(base.join("SixNG"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn user_settings_dir_ends_in_sixng() {
        let d = super::user_settings_dir().expect("settings dir");
        assert!(d.ends_with("SixNG"), "{}", d.display());
        #[cfg(target_os = "macos")]
        assert!(d.ends_with("Library/Application Support/SixNG"), "{}", d.display());
    }
}
