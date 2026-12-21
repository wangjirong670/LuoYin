use std::fmt;
use std::str::FromStr;

use gix::bstr::ByteSlice;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

use crate::error::{LedgerError, map_gix_lock_error};

/// Frozen on-disk ABI version for `luoyin-ledger`.
pub const KERNEL_ABI_VERSION: &str = "0.1.0";

/// Primary fact branch reference.
pub const MAIN_REF_NAME: &str = "refs/heads/main";

/// Frozen Git notes reference storing deterministic `VerifyReport` JSON payloads.
pub const VERIFY_NOTES_REF: &str = "refs/notes/verify";

/// Frozen directory inside `.git/` holding Ring 3 branch merge-proposal drafts.
pub const PROPOSALS_DIR_NAME: &str = "proposals";

/// Frozen `.git/config` section and keys.
pub const CONFIG_SECTION_LEDGER: &str = "ledger";
pub const CONFIG_KEY_LEDGER_ID: &str = "id";
pub const CONFIG_KEY_LAST_KNOWN_MAIN: &str = "lastKnownMain";

/// Frozen default Git commit actor identity (overridable by callers).
pub const DEFAULT_ACTOR_NAME: &str = "luoyin";
pub const DEFAULT_ACTOR_EMAIL: &str = "ledger@localhost";

/// Default lock wait timeout (ms) for Git ref files.
pub const DEFAULT_LOCK_TIMEOUT_MS: u64 = 2000;

/// Commit actor identity used when creating Git commits and reflog entries.
///
/// Defaults to `luoyin <ledger@localhost>` per the frozen ABI, and can be
/// explicitly overridden by upper layers or distributions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorIdentity {
    pub name: String,
    pub email: String,
}

impl Default for ActorIdentity {
    fn default() -> Self {
        Self {
            name: DEFAULT_ACTOR_NAME.to_string(),
            email: DEFAULT_ACTOR_EMAIL.to_string(),
        }
    }
}

impl ActorIdentity {
    pub fn new(name: impl Into<String>, email: impl Into<String>) -> Result<Self, LedgerError> {
        let name = name.into();
        let email = email.into();
        let name_t = name.trim();
        let email_t = email.trim();
        if name_t.is_empty() || name_t.chars().any(|c| c.is_control() || matches!(c, '<' | '>')) {
            return Err(LedgerError::InvalidConfig(format!(
                "Commit actor 名称 '{name}' 非法"
            )));
        }
        if email_t.is_empty() || email_t.chars().any(|c| c.is_control() || matches!(c, '<' | '>')) {
            return Err(LedgerError::InvalidConfig(format!(
                "Commit actor 邮箱 '{email}' 非法"
            )));
        }
        Ok(Self {
            name: name_t.to_string(),
            email: email_t.to_string(),
        })
    }

    pub(crate) fn to_gix_signature(&self, unix_seconds: i64) -> gix::actor::Signature {
        gix::actor::Signature {
            name: self.name.as_str().into(),
            email: self.email.as_str().into(),
            time: gix::date::Time::new(unix_seconds, 0),
        }
    }
}

/// Stable identifier for a ledger repository, stored in repo-local `.git/config`
/// under `ledger.id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LedgerId(Uuid);

impl Serialize for LedgerId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.as_hyphenated_string())
    }
}

impl<'de> Deserialize<'de> for LedgerId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        LedgerId::from_str(&s).map_err(serde::de::Error::custom)
    }
}

impl LedgerId {
    /// Generate a new random v4 ledger identifier.
    pub fn new_v4() -> Self {
        Self(Uuid::new_v4())
    }

    /// Return the underlying UUID.
    pub fn as_uuid(&self) -> Uuid {
        self.0
    }

    /// Return the canonical lowercase hyphenated UUID string.
    pub fn as_hyphenated_string(&self) -> String {
        self.0.hyphenated().to_string()
    }
}

impl fmt::Display for LedgerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.hyphenated())
    }
}

impl FromStr for LedgerId {
    type Err = uuid::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(s.trim()).map(Self)
    }
}

/// Read `ledger.id` from `.git/config` if present, or initialize and persist a new UUIDv4.
pub fn read_or_init_ledger_id(repo: &mut gix::Repository) -> Result<LedgerId, LedgerError> {
    if let Some(existing) = read_ledger_id(repo)? {
        return Ok(existing);
    }

    let ledger_id = LedgerId::new_v4();
    write_ledger_id(repo, ledger_id)?;
    repo.reload()
        .map_err(|err| LedgerError::git("重新加载账本配置以确认 ledger.id 失败", err))?;
    Ok(ledger_id)
}

/// Read `ledger.id` from the repository's local `.git/config`.
pub fn read_ledger_id(repo: &gix::Repository) -> Result<Option<LedgerId>, LedgerError> {
    let snapshot = repo.config_snapshot();
    let full_key = format!("{CONFIG_SECTION_LEDGER}.{CONFIG_KEY_LEDGER_ID}");
    let Some(raw) = snapshot.string(full_key.as_str()) else {
        return Ok(None);
    };
    let s = raw
        .to_str()
        .map_err(|_| LedgerError::InvalidConfig("ledger.id 不是合法 UTF-8".into()))?;
    let parsed = LedgerId::from_str(s)
        .map_err(|e| LedgerError::InvalidConfig(format!("ledger.id 格式非法 ({s}): {e}")))?;
    Ok(Some(parsed))
}

/// Persist `ledger.id` atomically into repo-local `.git/config`.
pub fn write_ledger_id(repo: &gix::Repository, ledger_id: LedgerId) -> Result<(), LedgerError> {
    let config_path = repo
        .config_path(gix::config::Source::Local)
        .map_err(|err| LedgerError::git("定位账本本地 .git/config 失败", err))?;
    let mut tx = repo
        .config_file_mut(&config_path)
        .map_err(|err| map_gix_lock_error("锁定本地 .git/config 写入 ledger.id", &config_path, err))?;
    let value = ledger_id.as_hyphenated_string();
    tx.set_raw_value_by(
        CONFIG_SECTION_LEDGER,
        None,
        CONFIG_KEY_LEDGER_ID,
        value.as_bytes(),
    )
    .map_err(|err| LedgerError::InvalidConfig(format!("写入 ledger.id 失败: {err}")))?;
    tx.commit()
        .map_err(|err| map_gix_lock_error("提交本地 .git/config ledger.id", &config_path, err))?;
    Ok(())
}

/// Read optional `ledger.lastKnownMain` commit OID directly from live on-disk `.git/config`
/// (never relying on potentially stale `ThreadSafeRepository` config snapshots).
pub fn read_last_known_main(repo: &gix::Repository) -> Result<Option<gix::ObjectId>, LedgerError> {
    let config_path = repo
        .config_path(gix::config::Source::Local)
        .map_err(|err| LedgerError::git("定位账本本地 .git/config 失败", err))?;
    if !config_path.is_file() {
        return Ok(None);
    }
    let file = gix::config::File::from_path_no_includes(config_path.clone(), gix::config::Source::Local)
        .map_err(|err| LedgerError::git("实时读取本地 .git/config 失败", err))?;
    let Some(raw) = file.string_by(CONFIG_SECTION_LEDGER, None, CONFIG_KEY_LAST_KNOWN_MAIN) else {
        return Ok(None);
    };
    let s = raw
        .to_str()
        .map_err(|_| LedgerError::InvalidConfig("ledger.lastKnownMain 不是合法 UTF-8".into()))?;
    let oid = gix::ObjectId::from_hex(s.trim().as_bytes()).map_err(|e| {
        LedgerError::InvalidConfig(format!("ledger.lastKnownMain 不是合法 SHA ({s}): {e}"))
    })?;
    Ok(Some(oid))
}

/// Persist `ledger.lastKnownMain` atomically into repo-local `.git/config`.
pub fn write_last_known_main(
    repo: &mut gix::Repository,
    main_oid: gix::ObjectId,
) -> Result<(), LedgerError> {
    let config_path = repo
        .config_path(gix::config::Source::Local)
        .map_err(|err| LedgerError::git("定位账本本地 .git/config 失败", err))?;
    let mut tx = repo.config_file_mut(&config_path).map_err(|err| {
        map_gix_lock_error(
            "锁定本地 .git/config 写入 ledger.lastKnownMain",
            &config_path,
            err,
        )
    })?;
    let hex = main_oid.to_string();
    tx.set_raw_value_by(
        CONFIG_SECTION_LEDGER,
        None,
        CONFIG_KEY_LAST_KNOWN_MAIN,
        hex.as_bytes(),
    )
    .map_err(|err| LedgerError::InvalidConfig(format!("写入 ledger.lastKnownMain 失败: {err}")))?;
    tx.commit().map_err(|err| {
        map_gix_lock_error(
            "提交本地 .git/config ledger.lastKnownMain",
            &config_path,
            err,
        )
    })?;
    repo.reload()
        .map_err(|err| LedgerError::git("重新加载账本配置失败", err))?;
    Ok(())
}
