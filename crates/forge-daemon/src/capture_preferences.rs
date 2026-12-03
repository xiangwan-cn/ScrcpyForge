//! Persistent capture choices keyed by the manager's stable physical identity.
use anyhow::{bail, Context, Result};
use forge_core::session::options::CaptureProfile;
use std::{collections::BTreeMap, fs, io::Write, path::Path};

pub(crate) type Preferences = BTreeMap<String, CaptureProfile>;
const MAX_ENTRIES: usize = 1024;

pub(crate) fn load(path: &Path) -> Result<Preferences> {
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(error) => return Err(error.into()),
    };
    if data.len() > 512 * 1024 {
        bail!("capture preferences file is too large");
    }
    let preferences: Preferences =
        serde_json::from_slice(&data).context("invalid saved capture profiles")?;
    validate(&preferences)?;
    Ok(preferences)
}

fn validate(preferences: &Preferences) -> Result<()> {
    if preferences.len() > MAX_ENTRIES
        || preferences
            .keys()
            .any(|key| key.is_empty() || key.len() > 512 || key.chars().any(char::is_control))
    {
        bail!("invalid capture profile identities");
    }
    Ok(())
}

pub(crate) fn save(path: &Path, preferences: &Preferences) -> Result<()> {
    validate(preferences)?;
    let parent = path
        .parent()
        .context("capture preferences path has no parent")?;
    fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".capture-profiles-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(&serde_json::to_vec_pretty(preferences)?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capture_choices_round_trip_without_affecting_other_devices() {
        let dir = std::env::temp_dir().join(format!("sf-capture-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("capture-profiles.json");
        let outcome = (|| -> Result<()> {
            assert!(load(&path)?.is_empty());
            let mut values = Preferences::from([
                ("device-a".into(), CaptureProfile::Eco),
                ("device-b".into(), CaptureProfile::Realtime),
            ]);
            save(&path, &values)?;
            assert_eq!(load(&path)?, values);
            values.insert("device-a".into(), CaptureProfile::Balanced);
            save(&path, &values)?;
            assert_eq!(load(&path)?, values);
            Ok(())
        })();
        let _ = fs::remove_dir_all(dir);
        outcome.unwrap();
    }
}
