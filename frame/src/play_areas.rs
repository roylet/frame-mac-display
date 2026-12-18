//! The play areas SteamVR keeps (its "universes", in `chaperone_info.vrchap`), and removing
//! one: Steam has no button for that. Each removal backs the file up first, so the last one
//! can be put back.

use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use std::path::PathBuf;

/// A play area SteamVR keeps.
#[derive(Clone, Debug, PartialEq)]
pub struct Area {
    pub id: u64,
    /// Width × depth of its boundary, in metres (None: it has none).
    pub size: Option<(f32, f32)>,
    /// When it was set up, as SteamVR wrote it ("Fri Dec 18 10:44:42 2026").
    pub set_up: String,
}

impl Area {
    /// "18 Dec 10:44" (the day and time it was set up).
    pub fn when(&self) -> String {
        let p: Vec<&str> = self.set_up.split_whitespace().collect();
        match p.as_slice() {
            [_, mon, day, time, _] => format!("{day} {mon} {}", time.get(..5).unwrap_or(time)),
            _ => self.set_up.clone(),
        }
    }

    /// "2.4 × 3.1 m".
    pub fn size_text(&self) -> String {
        self.size
            .map_or("no boundary".into(), |(w, d)| format!("{w:.1} × {d:.1} m"))
    }
}

/// Where SteamVR keeps them, and where the backups go.
#[derive(Clone)]
pub struct Files {
    pub chaperone: PathBuf,
    pub backups: PathBuf,
}

impl Files {
    pub fn home() -> Option<Files> {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        Some(Files {
            chaperone: home.join(".config/openvr/config/chaperone_info.vrchap"),
            backups: home.join(".local/state/frame-mac-display/play-areas"),
        })
    }

    fn last(&self) -> PathBuf {
        self.backups.join("last")
    }

    fn read(&self) -> Result<Value> {
        let text = std::fs::read_to_string(&self.chaperone)
            .with_context(|| format!("reading {}", self.chaperone.display()))?;
        Ok(serde_json::from_str(&text)?)
    }

    /// Replace the file in one go (SteamVR reads it every minute), keeping its permissions.
    fn write(&self, v: &Value) -> Result<()> {
        let tmp = self.chaperone.with_extension("vrchap.frame-display");
        std::fs::write(&tmp, serde_json::to_string_pretty(v)? + "\n")?;
        if let Ok(m) = std::fs::metadata(&self.chaperone) {
            std::fs::set_permissions(&tmp, m.permissions())?;
        }
        std::fs::rename(&tmp, &self.chaperone)?;
        Ok(())
    }

    /// The play areas, in the order SteamVR lists them.
    pub fn list(&self) -> Vec<Area> {
        let Ok(v) = self.read() else {
            return Vec::new();
        };
        universes(&v).iter().filter_map(area).collect()
    }

    /// Remove play area `id` (backed up first: see `put_back`).
    pub fn forget(&self, id: u64) -> Result<()> {
        let mut v = self.read()?;
        let list = v
            .get_mut("universes")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| anyhow!("no play areas in the file"))?;
        let before = list.len();
        list.retain(|u| uid(u) != Some(id));
        if list.len() == before {
            return Err(anyhow!("SteamVR has no play area {id}"));
        }
        if list.is_empty() {
            return Err(anyhow!("that's the only play area"));
        }
        std::fs::create_dir_all(&self.backups)?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let backup = self.backups.join(format!("chaperone_info.vrchap.{stamp}"));
        std::fs::copy(&self.chaperone, &backup).context("backing it up")?;
        std::fs::write(self.last(), format!("{id} {}\n", backup.display()))?;
        self.write(&v)
    }

    /// The play area `put_back` would bring back.
    pub fn removed(&self) -> Option<u64> {
        self.last_removed().map(|(id, _)| id)
    }

    fn last_removed(&self) -> Option<(u64, PathBuf)> {
        let s = std::fs::read_to_string(self.last()).ok()?;
        let (id, path) = s.trim().split_once(' ')?;
        Some((id.parse().ok()?, PathBuf::from(path)))
    }

    /// Bring back the last play area removed (its entry from the backup).
    pub fn put_back(&self) -> Result<u64> {
        let (id, backup) = self.last_removed().ok_or_else(|| anyhow!("nothing to put back"))?;
        let old: Value = serde_json::from_str(&std::fs::read_to_string(&backup)?)?;
        let entry = universes(&old)
            .iter()
            .find(|u| uid(u) == Some(id))
            .cloned()
            .ok_or_else(|| anyhow!("it isn't in the backup"))?;
        let mut v = self.read()?;
        let list = v
            .get_mut("universes")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| anyhow!("no play areas in the file"))?;
        if !list.iter().any(|u| uid(u) == Some(id)) {
            list.push(entry);
            self.write(&v)?;
        }
        let _ = std::fs::remove_file(self.last());
        Ok(id)
    }
}

fn universes(v: &Value) -> &[Value] {
    v.get("universes")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn uid(u: &Value) -> Option<u64> {
    match u.get("universeID")? {
        Value::String(s) => s.parse().ok(),
        n => n.as_u64(),
    }
}

fn area(u: &Value) -> Option<Area> {
    let id = uid(u)?;
    // collision_bounds: walls, each a list of 4 corners [x, y, z]
    let pts: Vec<(f64, f64)> = u
        .get("collision_bounds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|wall| {
            let c = wall.get(0)?;
            Some((c.get(0)?.as_f64()?, c.get(2)?.as_f64()?))
        })
        .collect();
    let span = |f: fn(&(f64, f64)) -> f64| {
        let (lo, hi) = pts
            .iter()
            .map(f)
            .fold((f64::MAX, f64::MIN), |(lo, hi), x| (lo.min(x), hi.max(x)));
        (hi - lo) as f32
    };
    let size = (!pts.is_empty()).then(|| (span(|p| p.0), span(|p| p.1)));
    let set_up = u.get("time").and_then(Value::as_str).unwrap_or("").to_string();
    Some(Area { id, size, set_up })
}

/// For tests: a play area file in `dir`.
#[cfg(test)]
fn sample(dir: &std::path::Path) -> Files {
    let wall = |x: f64, z: f64| serde_json::json!([[x, 0.0, z], [x, 2.43, z], [x, 2.43, z], [x, 0.0, z]]);
    let uni = |id: &str, w: f64, time: &str| {
        serde_json::json!({
            "universeID": id,
            "time": time,
            "collision_bounds": [wall(0.0, 0.0), wall(w, 0.0), wall(w, 2.0), wall(0.0, 2.0)],
            "play_area": [w, 2.0],
            "seated": {}, "standing": {},
        })
    };
    let v = serde_json::json!({
        "jsonid": "chaperone_info", "version": 5,
        "universes": [
            uni("94309674997238778", 2.4, "Fri Dec 18 10:44:42 2026"),
            uni("8170810196524982342", 0.2, "Fri Dec 18 10:58:09 2026"),
        ],
    });
    let f = Files {
        chaperone: dir.join("chaperone_info.vrchap"),
        backups: dir.join("backups"),
    };
    std::fs::write(&f.chaperone, v.to_string()).unwrap();
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_a_play_area_and_put_it_back() {
        let dir = std::env::temp_dir().join(format!("frame-areas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = sample(&dir);
        let all = f.list();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, 94309674997238778);
        assert_eq!(all[0].when(), "18 Dec 10:44");
        assert_eq!(all[0].size_text(), "2.4 × 2.0 m");
        assert_eq!(f.removed(), None);

        f.forget(8170810196524982342).unwrap();
        assert_eq!(f.list().iter().map(|a| a.id).collect::<Vec<_>>(), [94309674997238778]);
        assert_eq!(f.removed(), Some(8170810196524982342));
        // the last one stays, and unknown ones are refused
        assert!(f.forget(94309674997238778).is_err());
        assert!(f.forget(1).is_err());
        // the rest of the file is kept
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&f.chaperone).unwrap()).unwrap();
        assert_eq!(v["version"], 5);

        assert_eq!(f.put_back().unwrap(), 8170810196524982342);
        assert_eq!(f.list(), all);
        assert_eq!(f.removed(), None);
        assert!(f.put_back().is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
