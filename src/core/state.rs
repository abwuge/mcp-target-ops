use crate::{
    core::{
        activity::ActivityStore,
        config::{Config, TargetConfig},
        error::{Error, Result},
        oauth::OAuthState,
        target::{ResolvedTarget, TargetId, TargetSource},
    },
    tooling::{
        batch::BatchRegistry, download::DownloadRegistry, file_backup::FileBackupStore,
        job::JobRegistry, terminal::TerminalRegistry,
    },
    transport::ssh::SshSessionRegistry,
};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    str::FromStr,
    sync::{Arc, Mutex, OnceLock},
    time::SystemTime,
};

const MAX_TRACKED_MCP_SESSIONS: usize = 4096;

#[derive(Debug, Default)]
pub struct McpSessionRegistry {
    inner: Mutex<McpSessionStore>,
}

#[derive(Debug, Default)]
struct McpSessionStore {
    sessions: HashMap<String, (String, u64)>,
    next_seq: u64,
}

impl McpSessionRegistry {
    pub fn bind(&self, session_id: String, owner_key: String) {
        let mut store = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        store.next_seq = store.next_seq.saturating_add(1);
        let seq = store.next_seq;
        if !store.sessions.contains_key(&session_id)
            && store.sessions.len() >= MAX_TRACKED_MCP_SESSIONS
        {
            if let Some(oldest_id) = store
                .sessions
                .iter()
                .min_by_key(|(_, (_, s))| *s)
                .map(|(id, _)| id.clone())
            {
                store.sessions.remove(&oldest_id);
            }
        }
        store.sessions.insert(session_id, (owner_key, seq));
    }

    pub fn check_owner(&self, session_id: &str, owner_key: &str) -> std::result::Result<(), ()> {
        let mut store = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let next_seq = store.next_seq.saturating_add(1);
        let mut updated = false;
        if let Some((owner, seq)) = store.sessions.get_mut(session_id) {
            if owner != owner_key {
                return Err(());
            }
            *seq = next_seq;
            updated = true;
        }
        if updated {
            store.next_seq = next_seq;
        }
        Ok(())
    }

    pub fn remove_for_owner(
        &self,
        session_id: &str,
        owner_key: &str,
    ) -> std::result::Result<(), ()> {
        let mut store = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((owner, _)) = store.sessions.get(session_id) {
            if owner != owner_key {
                return Err(());
            }
            store.sessions.remove(session_id);
        }
        Ok(())
    }
}

pub struct AppState {
    pub config: Config,
    active_target: Mutex<Option<TargetId>>,
    pub ssh_sessions: SshSessionRegistry,
    pub terminals: TerminalRegistry,
    pub jobs: JobRegistry,
    pub batches: BatchRegistry,
    pub downloads: DownloadRegistry,
    pub backups: Arc<FileBackupStore>,
    pub activity: Option<ActivityStore>,
    pub oauth: Mutex<OAuthState>,
    pub mcp_sessions: McpSessionRegistry,
    // Tool descriptors and discovery instructions are fixed by the loaded config.
    // Keep them across transient HTTP client connections, not within a MCP session.
    pub(crate) mcp_discovery_cache: OnceLock<Value>,
    pub(crate) mcp_tool_catalog_cache: OnceLock<Value>,
    started_at: SystemTime,
}

#[derive(Debug, Clone, Serialize)]
pub struct TargetSummary {
    pub id: String,
    pub kind: String,
    pub config_key: String,
    pub enabled: bool,
    pub active: bool,
    pub policy: TargetPolicySummary,
}

#[derive(Debug, Clone, Serialize)]
pub struct TargetPolicySummary {
    pub allow_exec: bool,
    pub allow_terminal: bool,
    pub allow_file_read: bool,
    pub allow_file_write: bool,
    pub allow_select_active: bool,
    pub require_explicit_target_for_write: bool,
    pub allowed_roots: Vec<String>,
}

impl AppState {
    pub fn new(config: Config) -> Result<Self> {
        config.ensure_runtime_dir()?;

        let terminals =
            TerminalRegistry::new(config.server.terminal_ring_buffer_bytes, &config.runtime);
        let jobs = JobRegistry::new(config.runtime.clone());
        let batches = BatchRegistry::new();
        let downloads = DownloadRegistry::new(&config.server.runtime_dir)?;
        let backups = Arc::new(FileBackupStore::new(
            &config.server.runtime_dir,
            &config.runtime,
        )?);
        backups.start_cleanup_worker()?;
        // Observability must not take MCP operations offline when storage fails.
        let activity = if config.activity.enabled {
            match ActivityStore::open(&config.activity.database_path, &config.activity) {
                Ok(store) => Some(store),
                Err(err) => {
                    eprintln!("mcp-target-ops activity logging disabled: {err}");
                    None
                }
            }
        } else {
            None
        };

        Ok(Self {
            ssh_sessions: SshSessionRegistry::new()?,
            terminals,
            jobs,
            batches,
            downloads,
            backups,
            activity,
            oauth: Mutex::new(OAuthState::load(config.server.oauth_state_file.clone())?),
            mcp_sessions: McpSessionRegistry::default(),
            config,
            active_target: Mutex::new(None),
            mcp_discovery_cache: OnceLock::new(),
            mcp_tool_catalog_cache: OnceLock::new(),
            started_at: SystemTime::now(),
        })
    }

    pub fn started_at(&self) -> SystemTime {
        self.started_at
    }

    pub fn resolve_target(&self, requested: Option<&str>) -> Result<(TargetId, TargetSource)> {
        if let Some(target) = requested {
            if !target.trim().is_empty() {
                return Ok((TargetId::from_str(target)?, TargetSource::Explicit));
            }
        }

        if let Some(active) = self.active_target.lock().unwrap().clone() {
            return Ok((active, TargetSource::Active));
        }

        if let Some(default_target) = &self.config.server.default_target {
            return Ok((TargetId::from_str(default_target)?, TargetSource::Default));
        }

        Err(Error::Target(
            "no target specified and no active target selected".to_string(),
        ))
    }

    pub fn current_target(&self) -> Option<TargetId> {
        self.active_target.lock().unwrap().clone()
    }

    pub fn set_active_target(&self, target: TargetId) -> Option<TargetId> {
        let mut guard = self.active_target.lock().unwrap();
        guard.replace(target)
    }

    pub fn get_target_config(&self, target: &TargetId) -> Result<&TargetConfig> {
        self.config.targets.get(target.config_key()).ok_or_else(|| {
            Error::Target(format!(
                "target {target} is not configured; expected key '{}'",
                target.config_key()
            ))
        })
    }

    pub fn resolved_target_value(&self, target: TargetId, source: TargetSource) -> ResolvedTarget {
        ResolvedTarget::new(target, source)
    }

    pub fn list_targets(&self) -> Vec<TargetSummary> {
        let active = self.current_target();
        let mut summaries = Vec::new();

        for (key, config) in &self.config.targets {
            let target_id = match config {
                TargetConfig::Local(_) => TargetId::Local,
                TargetConfig::Ssh(_) => TargetId::Ssh(key.clone()),
            };
            let policy = crate::core::policy::target_policy(config);
            summaries.push(TargetSummary {
                id: target_id.to_string(),
                kind: target_id.kind().to_string(),
                config_key: key.clone(),
                enabled: crate::core::policy::target_enabled(config),
                active: active.as_ref() == Some(&target_id),
                policy: TargetPolicySummary {
                    allow_exec: policy.allow_exec,
                    allow_terminal: policy.allow_terminal,
                    allow_file_read: policy.allow_file_read,
                    allow_file_write: policy.allow_file_write,
                    allow_select_active: policy.allow_select_active,
                    require_explicit_target_for_write: policy.require_explicit_target_for_write,
                    allowed_roots: policy.allowed_roots.clone(),
                },
            });
        }

        summaries
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::{tempdir, TempDir};

    fn state_with_default_target() -> (TempDir, AppState) {
        let temp = tempdir().expect("temporary directory");
        let mut config = Config::default();
        config.server.default_target = Some("local".to_string());
        config.server.oauth_state_file = None;
        config.server.runtime_dir = temp.path().join("runtime");
        config.activity.database_path = temp.path().join("activity/calls.sqlite3");
        let state = AppState::new(config).expect("state initializes");
        (temp, state)
    }

    #[test]
    fn default_target_is_a_fallback_not_an_active_selection() {
        let (_temp, state) = state_with_default_target();
        assert_eq!(state.current_target(), None);

        let (target, source) = state.resolve_target(None).expect("default target resolves");
        assert_eq!(target, TargetId::Local);
        assert_eq!(source, TargetSource::Default);
    }

    #[test]
    fn explicit_and_active_targets_take_precedence_over_the_default() {
        let (_temp, state) = state_with_default_target();

        let (_, source) = state
            .resolve_target(Some("local"))
            .expect("explicit target resolves");
        assert_eq!(source, TargetSource::Explicit);

        state.set_active_target(TargetId::Local);
        let (_, source) = state.resolve_target(None).expect("active target resolves");
        assert_eq!(source, TargetSource::Active);
    }
}
