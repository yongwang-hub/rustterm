use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::{AppError, AppResult};

const CONFIG_VERSION: u32 = 1;
const SERVICE_NAME: &str = "RustTerm";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedProfile {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    #[serde(default)]
    pub remember_secret: bool,
    #[serde(default = "default_true")]
    pub auto_reconnect: bool,
}

fn default_true() -> bool {
    true
}

impl SavedProfile {
    pub fn new_id() -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        format!("{timestamp:x}")
    }

    pub fn title(&self) -> String {
        if self.name.trim().is_empty() {
            format!("{}@{}", self.username, self.host)
        } else {
            self.name.trim().to_owned()
        }
    }

    pub fn target(&self) -> String {
        format!("{}@{}:{}", self.username, self.host, self.port)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct ConfigFile {
    version: u32,
    #[serde(default)]
    profiles: Vec<SavedProfile>,
}

#[derive(Debug, Clone)]
pub struct ConfigStore {
    path: PathBuf,
}

impl ConfigStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn default_directory() -> AppResult<PathBuf> {
        if let Some(directory) = std::env::var_os("RUSTTERM_CONFIG_DIR") {
            return Ok(PathBuf::from(directory));
        }
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .ok_or_else(|| AppError::Config("无法定位应用配置目录".into()))?;
        Ok(base.join("RustTerm"))
    }

    pub fn default_path() -> AppResult<Self> {
        Ok(Self::new(Self::default_directory()?.join("sessions.json")))
    }

    pub fn load(&self) -> AppResult<Vec<SavedProfile>> {
        let content = match std::fs::read_to_string(&self.path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let config: ConfigFile = serde_json::from_str(&content).map_err(|error| {
            AppError::Config(format!(
                "配置文件 {} 无法解析，原文件未修改：{error}",
                self.path.display()
            ))
        })?;
        if config.version != CONFIG_VERSION {
            return Err(AppError::Config(format!(
                "不支持的配置版本 {}，当前支持 {CONFIG_VERSION}",
                config.version
            )));
        }
        Ok(config.profiles)
    }

    pub fn save(&self, profiles: &[SavedProfile]) -> AppResult<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let config = ConfigFile {
            version: CONFIG_VERSION,
            profiles: profiles.to_vec(),
        };
        let content = serde_json::to_vec_pretty(&config)
            .map_err(|error| AppError::Config(format!("序列化配置失败：{error}")))?;
        let temporary = self.path.with_file_name("sessions.json.tmp");
        std::fs::write(&temporary, content)?;
        std::fs::rename(&temporary, &self.path)?;
        Ok(())
    }

    pub fn credential_key(profile_id: &str, kind: SecretKind) -> String {
        format!("{profile_id}:{}", kind.as_str())
    }
}

#[derive(Debug, Clone, Copy)]
pub enum SecretKind {
    Password,
}

impl SecretKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Password => "password",
        }
    }
}

pub struct SecretStore;

impl SecretStore {
    pub fn get(profile_id: &str, kind: SecretKind) -> AppResult<Option<String>> {
        let account = ConfigStore::credential_key(profile_id, kind);
        match keyring::Entry::new(SERVICE_NAME, &account) {
            Ok(entry) => match entry.get_password() {
                Ok(secret) => Ok(Some(secret)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(error) => Err(AppError::Config(format!("读取系统凭据失败：{error}"))),
            },
            Err(error) => Err(AppError::Config(format!("打开系统凭据库失败：{error}"))),
        }
    }

    pub fn set(profile_id: &str, kind: SecretKind, secret: &str) -> AppResult<()> {
        if secret.is_empty() {
            return Self::delete(profile_id, kind);
        }
        let account = ConfigStore::credential_key(profile_id, kind);
        let entry = keyring::Entry::new(SERVICE_NAME, &account)
            .map_err(|error| AppError::Config(format!("打开系统凭据库失败：{error}")))?;
        entry
            .set_password(secret)
            .map_err(|error| AppError::Config(format!("保存系统凭据失败：{error}")))
    }

    pub fn delete(profile_id: &str, kind: SecretKind) -> AppResult<()> {
        let account = ConfigStore::credential_key(profile_id, kind);
        let entry = keyring::Entry::new(SERVICE_NAME, &account)
            .map_err(|error| AppError::Config(format!("打开系统凭据库失败：{error}")))?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(AppError::Config(format!("删除系统凭据失败：{error}"))),
        }
    }

    pub fn delete_profile_secrets(profile_id: &str) {
        if let Err(error) = Self::delete(profile_id, SecretKind::Password) {
            log::warn!("删除会话 {profile_id} 的凭据失败：{error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(id: &str, host: &str) -> SavedProfile {
        SavedProfile {
            id: id.into(),
            name: String::new(),
            host: host.into(),
            port: 22,
            username: "root".into(),
            remember_secret: false,
            auto_reconnect: true,
        }
    }

    #[test]
    fn config_round_trip_keeps_settings_but_not_password() {
        let directory = std::env::temp_dir().join(format!(
            "rustterm-config-test-{}-{}",
            std::process::id(),
            SavedProfile::new_id()
        ));
        let path = directory.join("sessions.json");
        let store = ConfigStore::new(path.clone());
        store.save(&[profile("a", "example.test")]).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].host, "example.test");
        assert!(loaded[0].auto_reconnect);
        let json = std::fs::read_to_string(&path).unwrap();
        assert!(!json.contains("\"password\":"));
        assert!(!json.contains("\"auth\":"));
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn legacy_private_key_fields_are_ignored() {
        let directory = std::env::temp_dir().join(format!(
            "rustterm-config-test-{}-{}",
            std::process::id(),
            SavedProfile::new_id()
        ));
        let path = directory.join("sessions.json");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            &path,
            r#"{"version":1,"profiles":[{"id":"a","name":"","host":"example.test","port":22,"username":"root","auth":"private_key","private_key_path":"/tmp/id_ed25519","remember_secret":false,"auto_reconnect":true}]}"#,
        )
        .unwrap();
        let loaded = ConfigStore::new(path).load().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].host, "example.test");
        assert!(loaded[0].auto_reconnect);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn missing_config_is_empty_and_bad_json_is_not_silently_replaced() {
        let directory = std::env::temp_dir().join(format!(
            "rustterm-config-test-{}-{}",
            std::process::id(),
            SavedProfile::new_id()
        ));
        let path = directory.join("sessions.json");
        let store = ConfigStore::new(path.clone());
        assert!(store.load().unwrap().is_empty());
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(&path, "{broken").unwrap();
        assert!(store.load().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{broken");
        let _ = std::fs::remove_dir_all(directory);
    }
}
