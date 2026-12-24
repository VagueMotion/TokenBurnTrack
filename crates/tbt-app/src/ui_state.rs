use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::app_state::Resolution;
use crate::pages::dashboard::Metric;

const FILE: &str = "ui_state.json";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UiState {
    #[serde(default)]
    pub metric: Metric,
    #[serde(default, deserialize_with = "lenient")]
    pub resolution: Resolution,
    #[serde(default, deserialize_with = "lenient")]
    pub long_resolution: Option<Resolution>,
}

fn lenient<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + serde::de::DeserializeOwned,
{
    let value = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

pub fn path_for_db(db: &Path) -> Option<PathBuf> {
    db.parent().map(|d| d.join(FILE))
}

pub fn load(path: &Path) -> UiState {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub fn save(path: &Path, state: &UiState) -> std::io::Result<()> {
    crate::window_state::save(path, state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = path_for_db(&dir.path().join("tbt.sqlite")).unwrap();
        let state = UiState {
            metric: Metric::Tokens,
            resolution: Resolution::Min15,
            long_resolution: Some(Resolution::Hour12),
        };
        save(&path, &state).unwrap();
        assert_eq!(load(&path), state);
    }

    #[test]
    fn missing_or_corrupt_file_loads_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        assert_eq!(load(&path), UiState::default());
        std::fs::write(&path, "{nope").unwrap();
        assert_eq!(load(&path), UiState::default());
        std::fs::write(&path, r#"{"metric":"bogus"}"#).unwrap();
        assert_eq!(load(&path), UiState::default());
        std::fs::write(&path, "{}").unwrap();
        assert_eq!(load(&path), UiState::default());
        std::fs::write(
            &path,
            r#"{"metric":"tokens","resolution":"2h","long_resolution":"2h"}"#,
        )
        .unwrap();
        assert_eq!(
            load(&path),
            UiState {
                metric: Metric::Tokens,
                resolution: Resolution::Hour,
                long_resolution: None,
            }
        );
    }
}
