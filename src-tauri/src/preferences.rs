//! User settings mirrored out of the WebView's localStorage into Application Support, so
//! they survive app updates and WebKit data resets. scripts/mac-preferences.js keeps the
//! WebView copy live and restores it from this file when it goes missing.
use crate::atomic_file::{self, Flush};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, io, path::PathBuf, sync::Mutex};

/// localStorage keys that hold settings, never sign-in data or caches.
pub const KEYS: &[&str] = &[
    "wuwatappo-settings",
    "wuwatappo-locale",
    "wuwatappo-main-pet-placement-v1",
    "wuwatappo-main-window-outer-pos",
    "role_switch_emote_confirm_skip",
    "about_startup_skip",
    "wuwatappo-mac-auto-chest-v1",
];
const MAX_VALUE_BYTES: usize = 256 * 1024;

#[derive(Default, Serialize, Deserialize)]
struct PreferenceFile {
    version: u32,
    values: BTreeMap<String, String>,
}

#[derive(Default)]
struct Preferences {
    values: BTreeMap<String, String>,
    /// The file does not hold `values` yet, also after a failed write.
    unsaved: bool,
    /// Set by the official local data reset. The app restarts with defaults, so saves
    /// from the closing WebView must not write the old settings back.
    reset: bool,
}

pub struct PreferenceStore {
    path: PathBuf,
    current: Mutex<Preferences>,
    /// Held for a whole write or reset, so an older snapshot never replaces a newer one.
    /// Always taken before `current`.
    writing: Mutex<()>,
}

fn allowed(key: &str, value: &str) -> bool {
    KEYS.contains(&key) && value.len() <= MAX_VALUE_BYTES
}

impl PreferenceStore {
    pub fn open(path: PathBuf) -> Self {
        let mut values = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<PreferenceFile>(&bytes) {
                Ok(file) => file.values,
                Err(error) => {
                    eprintln!("Saved settings are unreadable and were ignored: {error}");
                    BTreeMap::new()
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => {
                eprintln!("Saved settings could not be read: {error}");
                BTreeMap::new()
            }
        };
        values.retain(|key, value| allowed(key, value));
        Self {
            path,
            current: Mutex::new(Preferences {
                values,
                ..Preferences::default()
            }),
            writing: Mutex::new(()),
        }
    }

    pub fn initialization_script(&self) -> String {
        let values = self
            .current
            .lock()
            .ok()
            .and_then(|current| serde_json::to_string(&current.values).ok())
            .unwrap_or_else(|| "{}".into());
        format!("Object.defineProperty(window,'__WUWATAPPO_PREFERENCES__',{{value:Object.freeze({values}),writable:false,configurable:false}});")
    }

    /// Takes a value over in memory only, so windows opened from now on see it. Returns
    /// whether the file still needs a `flush`.
    pub fn stage(&self, key: &str, value: Option<String>) -> Result<bool, String> {
        if !KEYS.contains(&key) {
            return Err("preference_key_not_allowed".into());
        }
        if value.as_ref().is_some_and(|value| !allowed(key, value)) {
            return Err("preference_value_too_large".into());
        }
        let mut current = self
            .current
            .lock()
            .map_err(|_| "preference_store_poisoned")?;
        if current.reset {
            return Ok(false);
        }
        let changed = match value {
            Some(value) if current.values.get(key) == Some(&value) => false,
            Some(value) => {
                current.values.insert(key.into(), value);
                true
            }
            None => current.values.remove(key).is_some(),
        };
        current.unsaved |= changed;
        Ok(current.unsaved)
    }

    /// Writes everything staged so far. Values staged while a write runs share the next one.
    pub fn flush(&self) -> Result<(), String> {
        let _writing = self
            .writing
            .lock()
            .map_err(|_| "preference_store_poisoned")?;
        let data = {
            let mut current = self
                .current
                .lock()
                .map_err(|_| "preference_store_poisoned")?;
            if !current.unsaved || current.reset {
                return Ok(());
            }
            current.unsaved = false;
            PreferenceFile {
                version: 1,
                values: current.values.clone(),
            }
        };
        let result = serde_json::to_vec_pretty(&data)
            .map_err(|error| format!("serialize_failed: {error}"))
            .and_then(|mut encoded| {
                encoded.push(b'\n');
                atomic_file::replace(&self.path, &encoded, Flush::Ordered)
            });
        if let Err(error) = result {
            // Keep it due, so the next save or quitting the app tries again.
            if let Ok(mut current) = self.current.lock() {
                current.unsaved = true;
            }
            return Err(format!("preference_{error}"));
        }
        Ok(())
    }

    /// Forgets every saved setting until the app restarts, so the official reset is
    /// not undone by restoring this copy into the cleared WebView.
    pub fn reset_for_restart(&self) -> Result<(), String> {
        let _writing = self
            .writing
            .lock()
            .map_err(|_| "preference_store_poisoned")?;
        *self
            .current
            .lock()
            .map_err(|_| "preference_store_poisoned")? = Preferences {
            reset: true,
            ..Preferences::default()
        };
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("preference_reset_failed: {error}")),
        }
    }
}

/// Runs on the main thread, so changes are taken over in the order the windows sent them.
/// Writing them would stall the pet and happens in the background.
#[tauri::command]
pub fn save_preference(
    app: tauri::AppHandle,
    store: tauri::State<'_, PreferenceStore>,
    key: String,
    value: Option<String>,
) -> Result<(), String> {
    if store.stage(&key, value)? {
        tauri::async_runtime::spawn_blocking(move || {
            use tauri::Manager;
            if let Err(error) = app.state::<PreferenceStore>().flush() {
                eprintln!("Settings could not be saved: {error}");
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    impl PreferenceStore {
        fn save(&self, key: &str, value: Option<String>) -> Result<(), String> {
            if self.stage(key, value)? {
                self.flush()?;
            }
            Ok(())
        }
    }

    fn directory(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "wuwatappo-preferences-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn settings_survive_a_new_store_and_deletions_are_kept() {
        let path = directory("roundtrip").join("preferences.json");
        let store = PreferenceStore::open(path.clone());
        store
            .save("wuwatappo-settings", Some("{\"petScale\":125}".into()))
            .unwrap();
        store.save("about_startup_skip", Some("1".into())).unwrap();
        store.save("about_startup_skip", None).unwrap();
        let reopened = PreferenceStore::open(path.clone());
        let script = reopened.initialization_script();
        assert!(script.contains("__WUWATAPPO_PREFERENCES__"));
        assert!(script.contains(r#""wuwatappo-settings":"{\"petScale\":125}""#));
        assert!(!script.contains("about_startup_skip"));
        assert!(script.contains("configurable:false"));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn only_setting_keys_of_bounded_size_are_stored() {
        let path = directory("allowlist").join("preferences.json");
        let store = PreferenceStore::open(path.clone());
        assert!(store
            .save("__KrSDK_USER_TOKEN__", Some("secret".into()))
            .is_err());
        assert!(store
            .save("wuwatappo-locale", Some("x".repeat(MAX_VALUE_BYTES + 1)))
            .is_err());
        assert!(!path.exists(), "rejected values never create the file");
        store.save("wuwatappo-locale", Some("zh-tw".into())).unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        store.save("wuwatappo-locale", Some("zh-tw".into())).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_local_data_reset_removes_settings_and_ignores_late_saves() {
        let path = directory("reset").join("preferences.json");
        let store = PreferenceStore::open(path.clone());
        store
            .save("wuwatappo-settings", Some("{\"petScale\":125}".into()))
            .unwrap();
        assert!(path.exists());
        store.reset_for_restart().unwrap();
        assert!(!path.exists());
        // The closing WebView may still flush its settings before the restart.
        store
            .save("wuwatappo-settings", Some("{\"petScale\":125}".into()))
            .unwrap();
        assert!(!path.exists());
        assert!(!store.initialization_script().contains("petScale"));
        store.reset_for_restart().unwrap();
        let reopened = PreferenceStore::open(path.clone());
        assert!(reopened.initialization_script().contains("freeze({})"));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn damaged_or_foreign_files_fall_back_to_defaults() {
        let path = directory("damaged").join("preferences.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"{broken").unwrap();
        assert_eq!(
            PreferenceStore::open(path.clone()).initialization_script(),
            "Object.defineProperty(window,'__WUWATAPPO_PREFERENCES__',{value:Object.freeze({}),writable:false,configurable:false});"
        );
        fs::write(
            &path,
            br#"{"version":1,"values":{"__KrSDK_USER_TOKEN__":"secret","wuwatappo-locale":"en"}}"#,
        )
        .unwrap();
        let script = PreferenceStore::open(path.clone()).initialization_script();
        assert!(!script.contains("secret"));
        assert!(script.contains(r#""wuwatappo-locale":"en""#));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_failed_write_is_retried_even_for_the_same_value() {
        let directory = directory("retry");
        let path = directory.join("preferences.json");
        let store = PreferenceStore::open(path.clone());
        // A directory in its place makes the replacement fail.
        fs::create_dir_all(path.join("occupied")).unwrap();
        let locale = || Some("zh-tw".to_string());
        assert!(store.save("wuwatappo-locale", locale()).is_err());
        assert!(store.initialization_script().contains("zh-tw"));
        fs::remove_dir_all(&path).unwrap();
        assert!(store.stage("wuwatappo-locale", locale()).unwrap());
        store.flush().unwrap();
        assert!(!store.stage("wuwatappo-locale", locale()).unwrap());
        assert!(PreferenceStore::open(path)
            .initialization_script()
            .contains("zh-tw"));
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn staged_values_share_one_write_and_the_last_one_wins() {
        let directory = directory("batch");
        let path = directory.join("preferences.json");
        let store = PreferenceStore::open(path.clone());
        for scale in 100..150 {
            let value = format!("{{\"petScale\":{scale}}}");
            assert!(store.stage("wuwatappo-settings", Some(value)).unwrap());
        }
        assert!(!path.exists(), "staging alone never touches the disk");
        store.flush().unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        store.flush().unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
        let script = PreferenceStore::open(path).initialization_script();
        assert!(script.contains("149") && !script.contains("148"));
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn concurrent_saves_end_with_the_last_staged_value() {
        let directory = directory("concurrent");
        let path = directory.join("preferences.json");
        let store = PreferenceStore::open(path.clone());
        std::thread::scope(|scope| {
            for index in 0..40 {
                store
                    .stage("wuwatappo-locale", Some(format!("locale-{index}")))
                    .unwrap();
                scope.spawn(|| store.flush().unwrap());
            }
        });
        assert!(PreferenceStore::open(path)
            .initialization_script()
            .contains("locale-39"));
        let _ = fs::remove_dir_all(directory);
    }
}
