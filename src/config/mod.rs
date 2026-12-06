//! Persisted audioserver configuration (`audioserver-config.json`).

mod crc;
pub mod loxone;
mod mapping;
pub mod zone;

pub use crc::crc32_hex;
pub use loxone::*;
pub use mapping::*;
pub use zone::*;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::Notify;
use tracing::warn;

pub const CONFIG_FILENAME: &str = "audioserver-config.json";

const CONFIG_VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoxonePersist {
    pub crc32: String,
    pub state: serde_json::Value,
}

impl Default for LoxonePersist {
    fn default() -> Self {
        Self {
            crc32: crc32_hex(b"[]"),
            state: serde_json::json!([]),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AudioserverConfigFile {
    pub version: u32,
    pub loxone: LoxonePersist,
    pub audioserver: ZoneConfigBody,
}

impl Default for AudioserverConfigFile {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            loxone: LoxonePersist::default(),
            audioserver: ZoneConfigBody::default(),
        }
    }
}

/// Which device mappings on disk [`AudioserverConfigFile::update_keeping`] puts back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Keep {
    /// Restore mappings an in-memory row lost (every normal update).
    Mappings,
    /// As `Mappings`, except for these players, whose rows the edit sets exactly.
    MappingsExcept(Vec<usize>),
    /// Restore nothing: the edit replaces the file's players (factory reset).
    Nothing,
}

static CACHE: LazyLock<RwLock<AudioserverConfigFile>> =
    LazyLock::new(|| RwLock::new(AudioserverConfigFile::default()));

/// The player rows as last loaded or committed: what an update restores lost device mappings
/// from. It stands for the file, which is no longer read back on every update.
static COMMITTED_PLAYERS: Mutex<Option<Vec<PlayerMapping>>> = Mutex::new(None);

/// Set once [`AudioserverConfigFile::spawn_flusher`] runs: [`AudioserverConfigFile::update_deferred`] then only marks
/// the config changed.
static DEFERRED: AtomicBool = AtomicBool::new(false);
/// The cache holds changes not yet written.
static DIRTY: AtomicBool = AtomicBool::new(false);
static FLUSH: Notify = Notify::const_new();
/// Held from taking a snapshot of the cache until it is on disk, so writes land in the order
/// their snapshots were taken. Always taken while the cache lock is held, never the other way.
static FILE_LOCK: Mutex<()> = Mutex::new(());

/// How long a deferred change waits to be written, so a burst (volume steps, track changes) is
/// one write.
pub const FLUSH_DELAY: Duration = Duration::from_secs(2);

#[cfg(test)]
static TEST_CONFIG_PATH: LazyLock<RwLock<Option<PathBuf>>> = LazyLock::new(|| RwLock::new(None));

impl AudioserverConfigFile {
    fn disk_path() -> PathBuf {
        #[cfg(test)]
        if let Ok(guard) = TEST_CONFIG_PATH.read() {
            if let Some(path) = guard.as_ref() {
                return path.clone();
            }
        }
        Self::path()
    }

    pub fn path() -> PathBuf {
        PathBuf::from(CONFIG_FILENAME)
    }

    pub fn init() -> Result<()> {
        let cfg = if Self::disk_path().exists() {
            Self::read_from_disk()?
        } else {
            warn!(
                path = CONFIG_FILENAME,
                "audioserver config missing; using defaults"
            );
            Self::default()
        };
        Self::set_committed_players(&cfg);
        *CACHE.write().expect("config lock") = cfg;
        Ok(())
    }

    pub fn get() -> Self {
        CACHE.read().expect("config lock").clone()
    }

    /// Read the config without copying it. `f` runs under the config lock: it must not update
    /// the config.
    pub fn with<R>(f: impl FnOnce(&Self) -> R) -> R {
        f(&CACHE.read().expect("config lock"))
    }

    /// Edit the config and write it now; a failed write is returned.
    pub fn update<F, R>(f: F) -> Result<R>
    where
        F: FnOnce(&mut Self) -> Result<R>,
    {
        Self::update_keeping(Keep::Mappings, f)
    }

    /// [`Self::update`] for frequent, low-stakes changes (volume, last played): once
    /// [`Self::spawn_flusher`] runs, the file is written within [`FLUSH_DELAY`] instead of now,
    /// and a failed write is retried and logged rather than returned.
    pub fn update_deferred<F, R>(f: F) -> Result<R>
    where
        F: FnOnce(&mut Self) -> Result<R>,
    {
        Self::commit(Keep::Mappings, DEFERRED.load(Ordering::Acquire), f)
    }

    /// [`Self::update`] where `keep` says which device mappings on disk the edit may clear.
    /// A normal update restores mappings an in-memory row lost; an edit that clears a mapping
    /// on purpose (the admin page) must name the players it owns, or the clear is undone.
    pub fn update_keeping<F, R>(keep: Keep, f: F) -> Result<R>
    where
        F: FnOnce(&mut Self) -> Result<R>,
    {
        Self::commit(keep, false, f)
    }

    fn commit<F, R>(keep: Keep, deferred: bool, f: F) -> Result<R>
    where
        F: FnOnce(&mut Self) -> Result<R>,
    {
        let mut guard = CACHE.write().expect("config lock");
        let out = f(&mut guard)?;
        if keep != Keep::Nothing {
            if let Some(committed) = Self::committed_players() {
                let edited = match &keep {
                    Keep::MappingsExcept(ids) => ids.as_slice(),
                    _ => &[],
                };
                Self::apply_preserved(&mut guard, &committed, edited);
            }
        }
        Self::set_committed_players(&guard);
        if deferred {
            DIRTY.store(true, Ordering::Release);
            FLUSH.notify_one();
        } else {
            guard.save_to_disk()?;
        }
        Ok(out)
    }

    #[cfg(test)]
    pub fn save(&self) -> Result<()> {
        let committed = Self::committed_players();
        let mut guard = CACHE.write().expect("config lock");
        *guard = self.clone();
        if let Some(ref committed) = committed {
            Self::apply_preserved(&mut guard, committed, &[]);
        }
        Self::set_committed_players(&guard);
        guard.save_to_disk()
    }

    pub fn loxone_crc_hex(&self) -> &str {
        &self.loxone.crc32
    }

    pub fn loxone_state(&self) -> Option<SerialWithConfig> {
        parse_loxone_state(&self.loxone.state)
    }

    pub fn set_loxone_from_setconfig(&mut self, raw: &[u8], parsed: SerialWithConfig) {
        self.loxone.crc32 = crc32_hex(raw);
        self.loxone.state = if raw == b"[]" {
            serde_json::json!([])
        } else {
            serde_json::to_value(&parsed).expect("serialize loxone state")
        };
    }

    pub fn set_loxone_state_pretty(&mut self, parsed: &SerialWithConfig) {
        self.loxone.state = serde_json::to_value(parsed).expect("serialize loxone state");
    }

    pub fn clear_loxone(&mut self) {
        self.loxone.crc32 = crc32_hex(b"[]");
        self.loxone.state = serde_json::json!([]);
    }

    fn read_from_disk() -> Result<Self> {
        let path = Self::disk_path();
        let data =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let mut cfg: Self =
            serde_json::from_str(&data).with_context(|| format!("parse {}", path.display()))?;
        if cfg.version == 0 {
            cfg.version = CONFIG_VERSION;
        }
        Ok(cfg)
    }

    /// Write the whole config now. Called with the cache locked (`self` is the cache), so it
    /// also writes any deferred change.
    fn save_to_disk(&self) -> Result<()> {
        #[cfg(test)]
        if !Self::test_disk_redirect_active() {
            return Ok(());
        }
        let data = serde_json::to_string_pretty(self).context("serialize audioserver config")?;
        let _file = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        DIRTY.store(false, Ordering::Release);
        let result = Self::write_data(&Self::disk_path(), &data);
        if result.is_err() {
            DIRTY.store(true, Ordering::Release);
        }
        result
    }

    fn write_data(path: &Path, data: &str) -> Result<()> {
        let mut partial = path.as_os_str().to_owned();
        partial.push(".tmp");
        let partial = PathBuf::from(partial);
        std::fs::write(&partial, data).with_context(|| format!("write {}", partial.display()))?;
        std::fs::rename(&partial, path).with_context(|| format!("rename to {}", path.display()))
    }

    /// Write pending deferred changes now. Called by the flush task, at shutdown and before
    /// the file is copied; a failed write stays pending.
    pub fn flush() {
        let guard = CACHE.read().expect("config lock");
        if !DIRTY.swap(false, Ordering::AcqRel) {
            return;
        }
        let data = serde_json::to_string_pretty(&*guard);
        // Taken before the cache is released, so no later snapshot is written before this one.
        let _file = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        drop(guard);
        let result = data
            .context("serialize audioserver config")
            .and_then(|data| Self::write_data(&Self::disk_path(), &data));
        if let Err(e) = result {
            DIRTY.store(true, Ordering::Release);
            warn!(path = %CONFIG_FILENAME, error = %e, "failed to save audioserver config");
        }
    }

    /// From now on, [`Self::update_deferred`] changes are written by a task at most every
    /// [`FLUSH_DELAY`]; a failed write is tried again after the same delay.
    pub fn spawn_flusher() -> tokio::task::JoinHandle<()> {
        DEFERRED.store(true, Ordering::Release);
        tokio::spawn(async {
            loop {
                FLUSH.notified().await;
                tokio::time::sleep(FLUSH_DELAY).await;
                if let Err(e) = tokio::task::spawn_blocking(Self::flush).await {
                    warn!(error = %e, "audioserver config flush task failed");
                }
                if DIRTY.load(Ordering::Acquire) {
                    FLUSH.notify_one();
                }
            }
        })
    }

    fn committed_players() -> Option<Vec<PlayerMapping>> {
        #[cfg(test)]
        if !Self::test_disk_redirect_active() {
            return None;
        }
        COMMITTED_PLAYERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_committed_players(cfg: &Self) {
        *COMMITTED_PLAYERS.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(cfg.audioserver.players.clone());
    }

    /// When in-memory player rows lost device mappings, restore them from the last committed
    /// rows before saving. Players in `edited` keep exactly what the edit left.
    fn apply_preserved(
        file: &mut AudioserverConfigFile,
        committed: &[PlayerMapping],
        edited: &[usize],
    ) {
        if file.audioserver.players.is_empty() {
            if committed.iter().any(|p| p.has_preserved_mapping_fields()) {
                warn!(
                    players = committed.len(),
                    "restoring player rows — in-memory config omitted players on save"
                );
                file.audioserver.players = committed.to_vec();
            }
            return;
        }

        for disk_player in committed {
            if edited.contains(&disk_player.player_id) {
                continue;
            }
            if let Some(mem_player) = file
                .audioserver
                .players
                .iter_mut()
                .find(|p| p.player_id == disk_player.player_id)
            {
                if mem_player.restore_preserved_fields_from(disk_player) {
                    warn!(
                        player_id = mem_player.player_id,
                        "restoring device mapping — in-memory row omitted device ids on save"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
impl AudioserverConfigFile {
    pub fn reset_cache_for_test(config: AudioserverConfigFile) {
        Self::set_committed_players(&config);
        *CACHE.write().expect("config lock") = config;
    }

    fn test_disk_redirect_active() -> bool {
        TEST_CONFIG_PATH
            .read()
            .ok()
            .and_then(|guard| guard.as_ref().map(|_| ()))
            .is_some()
    }

    fn test_temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!(
            "loxone-config-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ))
    }

    /// Temp config file on disk + in-memory cache; never touches production `audioserver-config.json`.
    pub fn with_test_cache<R>(config: AudioserverConfigFile, f: impl FnOnce() -> R) -> R {
        Self::with_test_lock(|| {
            let dir = Self::test_temp_dir();
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("config test temp dir");
            let path = dir.join(CONFIG_FILENAME);
            Self::set_test_disk_path(Some(path));
            Self::reset_cache_for_test(config);
            let out = f();
            Self::set_test_disk_path(None);
            let _ = std::fs::remove_dir_all(&dir);
            out
        })
    }

    /// Temp config path only; caller manages cache/init (disk round-trip tests).
    pub fn with_test_disk<R>(f: impl FnOnce(PathBuf) -> R) -> R {
        Self::with_test_lock(|| {
            let dir = Self::test_temp_dir();
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("config test temp dir");
            let path = dir.join(CONFIG_FILENAME);
            Self::set_test_disk_path(Some(path.clone()));
            let out = f(path);
            Self::set_test_disk_path(None);
            let _ = std::fs::remove_dir_all(&dir);
            out
        })
    }

    pub fn with_test_lock<R>(f: impl FnOnce() -> R) -> R {
        let _guard = test_lock();
        f()
    }

    /// Guard form of [`Self::with_test_cache`] for async tests: holds the config test lock with a
    /// fresh, empty temp config until dropped.
    ///
    /// Limits:
    /// - The lock is not reentrant: calling `with_test_cache` / `with_test_disk` /
    ///   `with_test_lock` (or a second `lock_for_test`) while holding the guard deadlocks.
    /// - Holding it across `.await` is only safe on `#[tokio::test]`'s default single-threaded
    ///   runtime; a `multi_thread` test must not hold it across an `.await`.
    /// - Dropping it removes the temp file and test path but does not restore the previous
    ///   cache contents (neither does `with_test_cache`); the next locked test resets it.
    pub fn lock_for_test() -> TestConfigGuard {
        let lock = test_lock();
        let dir = Self::test_temp_dir();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("config test temp dir");
        Self::set_test_disk_path(Some(dir.join(CONFIG_FILENAME)));
        Self::reset_cache_for_test(Self::default());
        TestConfigGuard { _lock: lock, dir }
    }

    pub fn set_test_disk_path(path: Option<PathBuf>) {
        *TEST_CONFIG_PATH.write().expect("config test path lock") = path;
    }
}

/// One lock serializes every test that touches the process-wide config cache. A panicking test
/// must not poison it for all later tests, so poisoning is ignored.
#[cfg(test)]
fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static TEST_LOCK: LazyLock<std::sync::Mutex<()>> = LazyLock::new(|| std::sync::Mutex::new(()));
    TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
pub struct TestConfigGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    dir: PathBuf,
}

#[cfg(test)]
impl Drop for TestConfigGuard {
    fn drop(&mut self) {
        AudioserverConfigFile::set_test_disk_path(None);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_empty_crc_matches_empty_array() {
        let cfg = AudioserverConfigFile::default();
        assert_eq!(cfg.loxone_crc_hex(), crc32_hex(b"[]"));
        assert!(cfg.loxone_state().is_none());
    }

    #[test]
    fn setconfig_updates_crc_without_raw_storage() {
        let raw = br#"[{"504F94FF1BB3":{"master":"504F94000002","ip":"x","port":80,"language":"ENU","blinkpos":0,"autoUpdate":120,"unitTemperature":"C","name":"AS","errortts":false,"uuid":"srv","pwHash":"","players":[],"extensions":[],"groups":[]}}]"#;
        let parsed: SerialWithConfig = serde_json::from_slice(raw).unwrap();
        let mut cfg = AudioserverConfigFile::default();
        cfg.set_loxone_from_setconfig(raw, parsed);
        assert_eq!(cfg.loxone_crc_hex(), crc32_hex(raw));
        assert!(cfg.loxone_state().is_some());
    }

    #[test]
    fn round_trip_fixture() {
        let json = include_str!("../../tests/fixtures/audioserver-config-v1.json");
        let cfg: AudioserverConfigFile = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.version, 1);
        assert!(!cfg.audioserver.players.is_empty());
    }

    #[test]
    fn clear_loxone_resets_crc_and_state() {
        let mut cfg = AudioserverConfigFile::default();
        let raw = br#"[{"504F94FF1BB3":{"master":"x","ip":"x","port":80,"language":"ENU","blinkpos":0,"autoUpdate":120,"unitTemperature":"C","name":"AS","errortts":false,"uuid":"srv","pwHash":"","players":[],"extensions":[],"groups":[]}}]"#;
        let parsed: SerialWithConfig = serde_json::from_slice(raw).unwrap();
        cfg.set_loxone_from_setconfig(raw, parsed);
        cfg.clear_loxone();
        assert_eq!(cfg.loxone_crc_hex(), crc32_hex(b"[]"));
        assert_eq!(cfg.loxone.state, serde_json::json!([]));
        assert!(cfg.loxone_state().is_none());
    }

    #[test]
    fn update_without_test_disk_redirect_does_not_write_production_path() {
        AudioserverConfigFile::with_test_lock(|| {
            let prod = AudioserverConfigFile::path();
            let before = prod.exists().then(|| std::fs::read(&prod).ok()).flatten();
            AudioserverConfigFile::reset_cache_for_test(AudioserverConfigFile::default());
            AudioserverConfigFile::update(|file| {
                file.audioserver.players.push(crate::config::PlayerMapping {
                    player_id: 99,
                    loxone_uuid: None,
                    name: "test-only".into(),
                    cast_device_id: None,
                    volume_level: None,
                    ..Default::default()
                });
                Ok(())
            })
            .unwrap();
            let after = prod.exists().then(|| std::fs::read(&prod).ok()).flatten();
            assert_eq!(
                before, after,
                "cargo test must not mutate {CONFIG_FILENAME}"
            );
        });
    }

    #[test]
    fn update_restores_player_mappings_when_cache_omits_device_ids() {
        use crate::config::PlayerMapping;

        AudioserverConfigFile::with_test_disk(|path| {
            let mut disk_cfg: AudioserverConfigFile = serde_json::from_str(include_str!(
                "../../tests/fixtures/audioserver-config-v1.json"
            ))
            .unwrap();
            disk_cfg.audioserver.players = vec![PlayerMapping {
                player_id: 3,
                loxone_uuid: Some("zone-uuid-3".into()),
                name: "Bedroom".into(),
                cast_device_id: Some("c431e9d77cba7b8a3c2fde5fca5eba96".into()),
                volume_level: Some(40),
                ..Default::default()
            }];
            std::fs::write(&path, serde_json::to_string_pretty(&disk_cfg).unwrap()).unwrap();
            AudioserverConfigFile::init().unwrap();
            {
                let mut guard = CACHE.write().expect("config lock");
                guard.audioserver.players = vec![PlayerMapping {
                    player_id: 3,
                    loxone_uuid: Some("zone-uuid-3".into()),
                    name: "Zone 3".into(),
                    cast_device_id: None,
                    volume_level: Some(80),
                    ..Default::default()
                }];
            }
            AudioserverConfigFile::update(|file| {
                file.audioserver.players[0].name = "Balcony".into();
                Ok(())
            })
            .unwrap();
            let loaded = AudioserverConfigFile::get();
            let player = &loaded.audioserver.players[0];
            assert_eq!(player.name, "Balcony");
            assert_eq!(player.volume_level, Some(80));
            assert_eq!(
                player.cast_device_id.as_deref(),
                Some("c431e9d77cba7b8a3c2fde5fca5eba96")
            );
            let on_disk = std::fs::read_to_string(&path).unwrap();
            assert!(on_disk.contains("c431e9d77cba7b8a3c2fde5fca5eba96"));
        });
    }

    #[test]
    fn disk_round_trip_via_test_path() {
        AudioserverConfigFile::with_test_disk(|path| {
            let fixture = include_str!("../../tests/fixtures/audioserver-config-v1.json");
            std::fs::write(&path, fixture).unwrap();
            AudioserverConfigFile::init().unwrap();
            AudioserverConfigFile::update(|file| {
                file.audioserver.players[0].name = "Updated".into();
                Ok(())
            })
            .unwrap();
            AudioserverConfigFile::init().unwrap();
            assert_eq!(
                AudioserverConfigFile::get().audioserver.players[0].name,
                "Updated"
            );
        });
    }

    #[test]
    fn save_restores_player_rows_from_disk_when_cache_has_none() {
        use crate::config::PlayerMapping;

        AudioserverConfigFile::with_test_disk(|path| {
            let mut disk_cfg = AudioserverConfigFile::default();
            disk_cfg.audioserver.players = vec![PlayerMapping {
                player_id: 4,
                name: "Kitchen".into(),
                cast_device_id: Some("c431e9d77cba7b8a3c2fde5fca5eba96".into()),
                ..Default::default()
            }];
            std::fs::write(&path, serde_json::to_string_pretty(&disk_cfg).unwrap()).unwrap();
            AudioserverConfigFile::init().unwrap();

            let mut stale = AudioserverConfigFile::default();
            let empty: SerialWithConfig = [Default::default()];
            stale.set_loxone_from_setconfig(b"[]", empty.clone());
            assert_eq!(stale.loxone.state, serde_json::json!([]));
            stale.set_loxone_state_pretty(&empty);
            stale.save().unwrap();

            let loaded = AudioserverConfigFile::get();
            assert_eq!(loaded.audioserver.players.len(), 1);
            assert_eq!(loaded.audioserver.players[0].player_id, 4);
            let on_disk = std::fs::read_to_string(&path).unwrap();
            assert!(on_disk.contains("c431e9d77cba7b8a3c2fde5fca5eba96"));
        });
    }

    #[test]
    fn flush_writes_pending_changes_once_and_whole() {
        AudioserverConfigFile::with_test_disk(|path| {
            let mut cfg = AudioserverConfigFile::default();
            cfg.audioserver.players = vec![crate::config::PlayerMapping {
                player_id: 5,
                name: "Study".into(),
                ..Default::default()
            }];
            AudioserverConfigFile::reset_cache_for_test(cfg);
            DIRTY.store(true, Ordering::Release);
            AudioserverConfigFile::flush();
            assert!(std::fs::read_to_string(&path).unwrap().contains("Study"));
            assert!(
                !path.with_extension("json.tmp").exists(),
                "temporary file left"
            );

            // Nothing pending: no write.
            std::fs::remove_file(&path).unwrap();
            AudioserverConfigFile::flush();
            assert!(!path.exists());
        });
    }

    #[test]
    fn an_immediate_update_also_writes_deferred_changes() {
        AudioserverConfigFile::with_test_disk(|path| {
            AudioserverConfigFile::reset_cache_for_test(AudioserverConfigFile::default());
            // Without the flush task a deferred update is written at once too.
            ZoneConfig::update_deferred(|cfg| {
                cfg.ensure_player_stub(2).name = "Hall".into();
                Ok(())
            })
            .unwrap();
            assert!(std::fs::read_to_string(&path).unwrap().contains("Hall"));

            DIRTY.store(true, Ordering::Release);
            AudioserverConfigFile::update(|file| {
                file.audioserver.ensure_player_stub(2).name = "Porch".into();
                Ok(())
            })
            .unwrap();
            assert!(std::fs::read_to_string(&path).unwrap().contains("Porch"));
            assert!(
                !DIRTY.load(Ordering::Acquire),
                "the whole cache was written"
            );
        });
    }

    #[test]
    fn init_missing_file_uses_defaults() {
        AudioserverConfigFile::with_test_disk(|path| {
            assert!(!path.exists());
            AudioserverConfigFile::init().unwrap();
            let cfg = AudioserverConfigFile::get();
            assert_eq!(cfg.loxone_crc_hex(), crc32_hex(b"[]"));
        });
    }
}
